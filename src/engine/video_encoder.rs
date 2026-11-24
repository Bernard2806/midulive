//! Codificador de vídeo con VideoToolbox (H.264 / HEVC, hardware o software).

use super::flv::{self, MediaPacket};
use super::sys::{BufferPool, ColorMatrix, PixelBuffer, as_cfdict, dict, set_bool};
use crate::config::{EncoderKind, H264Profile, RateControl};
use anyhow::{Result, bail};
use objc2_core_foundation::{CFArray, CFBoolean, CFNumber, CFType};
use objc2_core_media::{CMSampleBuffer, CMTime, CMTimeFlags, kCMVideoCodecType_H264, kCMVideoCodecType_HEVC};
use objc2_core_video::kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange;
use parking_lot::Mutex;
use platform::cm::SampleBufferExt;
use platform::consts::*;
use platform::vt::CompressionSession;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::time::{Duration, Instant};

#[derive(Clone, Debug)]
pub struct VideoEncoderConfig {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub keyframe_sec: u32,
    pub kind: EncoderKind,
    pub profile: H264Profile,
    pub rate_control: RateControl,
    /// `true` en directo (baja latencia); `false` en grabación local (más margen de calidad).
    pub real_time: bool,
    /// Calidad constante (0.0..=1.0) en VideoToolbox: cuando se indica, reemplaza
    /// CBR/ABR para mantener un QP bajo constante incluso en pantallas estáticas.
    pub quality: Option<f32>,
}

pub type PacketSink = Box<dyn Fn(MediaPacket) + Send + Sync>;

/// Lo que comparte el callback de VideoToolbox con el codificador.
struct CallbackCtx {
    sink: PacketSink,
    hevc: bool,
    /// Pista de vídeo de los paquetes (Enhanced RTMP multipista; 0 normalmente).
    track: u8,
    last_config: Mutex<Vec<u8>>,
    encoded: AtomicU64,
    failed: AtomicU64,
    /// Sesión vigente: lo que entregue una sesión ya sustituida se descarta
    /// (iría detrás del keyframe de la nueva con tiempos anteriores).
    generation: AtomicU64,
    /// Errores seguidos que devuelve VideoToolbox en el callback.
    failing: AtomicU32,
}

/// La sesión de VideoToolbox en uso y lo que se averiguó al crearla.
struct Live {
    session: CompressionSession,
    /// La sesión acepta `ConstantBitRate` (si no, va por bitrate medio con límites).
    cbr: bool,
    /// VideoToolbox confirma que codifica el chip (`None`: no lo informa).
    hardware: Option<bool>,
}

pub struct VideoEncoder {
    shared: Arc<Shared>,
    cfg: VideoEncoderConfig,
    input_size: (u32, u32),
    ctx: Arc<CallbackCtx>,
    bitrate_kbps: AtomicU32,
}

/// Lo que comparte el codificador con el hilo que recrea su sesión.
struct Shared {
    live: Mutex<Live>,
    force_keyframe: AtomicBool,
    /// Envíos seguidos que VideoToolbox ha rechazado.
    rejected: AtomicU32,
    /// Hay un hilo creando la sesión de reemplazo.
    rebuilding: AtomicBool,
    last_rebuild: Mutex<Option<Instant>>,
    rebuilds: AtomicU64,
}

/// `kVTInvalidSessionErr`: la sesión ya no sirve (p. ej. el sistema reinició el Media Engine).
const INVALID_SESSION: i32 = -12903;
/// `kVTVideoEncoderMalfunctionErr`.
const ENCODER_MALFUNCTION: i32 = -12911;
/// Entre dos intentos de recrear la sesión.
const REBUILD_COOLDOWN: Duration = Duration::from_secs(2);

/// Bitrate medio con un límite duro por ventana de 1 s.
fn set_average(s: &CompressionSession, bps: i32, rate_control: RateControl, real_time: bool) -> bool {
    let ok = s.set(kVTCompressionPropertyKey_AverageBitRate(), &CFNumber::new_i32(bps)) == 0;
    let factor = match (rate_control, real_time) {
        (RateControl::Cbr, _) => 1.15,
        (RateControl::Abr, true) => 1.5,
        (RateControl::Abr, false) => 2.0,
    };
    let bytes = CFNumber::new_i32((bps as f64 * factor / 8.0) as i32);
    let secs = CFNumber::new_f64(1.0);
    let limits = CFArray::<CFType>::from_objects(&[&**bytes, &**secs]);
    s.set(kVTCompressionPropertyKey_DataRateLimits(), &limits);
    ok
}

/// Lo que VideoToolbox dice que usa de verdad la sesión.
fn using_hardware(s: &CompressionSession) -> Option<bool> {
    let value = s.get(kVTCompressionPropertyKey_UsingHardwareAcceleratedVideoEncoder())?;
    value.downcast_ref::<CFBoolean>().map(|b| b.as_bool())
}

/// Crea y configura una sesión que publica con `ctx`. Pasa a ser la vigente
/// cuando se publica su generación (la devuelta) con [`install`].
fn open_session(cfg: &VideoEncoderConfig, input_size: (u32, u32), kbps: u32, ctx: &Arc<CallbackCtx>) -> Result<(Live, u64)> {
    let trace_timings = super::frame_timings_enabled();
    let start = trace_timings.then(std::time::Instant::now);
    let hevc = cfg.kind.is_hevc();
    let codec = if hevc { kCMVideoCodecType_HEVC } else { kCMVideoCodecType_H264 };
    let spec = dict();
    match cfg.kind {
        EncoderKind::H264Hardware | EncoderKind::HevcHardware => {
            set_bool(&spec, kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder(), true);
            set_bool(&spec, kVTVideoEncoderSpecification_RequireHardwareAcceleratedVideoEncoder(), true);
        }
        EncoderKind::H264Software => {
            set_bool(&spec, kVTVideoEncoderSpecification_EnableHardwareAcceleratedVideoEncoder(), false);
        }
    }
    let generation = ctx.generation.load(Ordering::Acquire) + 1;
    let callback_ctx = ctx.clone();
    let session = CompressionSession::new(
        cfg.width as i32,
        cfg.height as i32,
        codec,
        Some(as_cfdict(&spec)),
        // Los frames salen del pool NV12 del compositor con este tamaño.
        Some((input_size.0, input_size.1, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange)),
        move |sample| on_output(&callback_ctx, generation, sample),
    );
    let session = match session {
        Ok(session) => session,
        Err(status) => bail!("No se pudo crear el codificador {} (VideoToolbox {status})", cfg.kind.label()),
    };
    let s = &session;
    let bps = kbps.max(100) as i32 * 1000;
    let fps = cfg.fps.max(1) as i32;
    s.set(kVTCompressionPropertyKey_RealTime(), CFBoolean::new(cfg.real_time));
    // Evita que VideoToolbox sacrifique nitidez por velocidad o ahorro de energía.
    s.set(kVTCompressionPropertyKey_PrioritizeEncodingSpeedOverQuality(), CFBoolean::new(false));
    s.set(kVTCompressionPropertyKey_MaximizePowerEfficiency(), CFBoolean::new(false));
    s.set(kVTCompressionPropertyKey_AllowFrameReordering(), CFBoolean::new(false));
    let profile = if hevc {
        kVTProfileLevel_HEVC_Main_AutoLevel()
    } else {
        match cfg.profile {
            H264Profile::Baseline => kVTProfileLevel_H264_Baseline_AutoLevel(),
            H264Profile::Main => kVTProfileLevel_H264_Main_AutoLevel(),
            H264Profile::High => kVTProfileLevel_H264_High_AutoLevel(),
        }
    };
    s.set(kVTCompressionPropertyKey_ProfileLevel(), profile);
    if !hevc && cfg.profile != H264Profile::Baseline {
        s.set(kVTCompressionPropertyKey_H264EntropyMode(), kVTH264EntropyMode_CABAC());
    }
    s.set(kVTCompressionPropertyKey_ExpectedFrameRate(), &CFNumber::new_i32(fps));
    let key_sec = cfg.keyframe_sec.clamp(1, 10) as i32;
    s.set(kVTCompressionPropertyKey_MaxKeyFrameInterval(), &CFNumber::new_i32(fps * key_sec));
    s.set(kVTCompressionPropertyKey_MaxKeyFrameIntervalDuration(), &CFNumber::new_f64(key_sec as f64));
    s.set(kVTCompressionPropertyKey_ColorPrimaries(), kCVImageBufferColorPrimaries_ITU_R_709_2());
    // Coincide con los buffers del compositor (sRGB) para que VideoToolbox no
    // aplique una conversión de transferencia y QuickTime conserve el contraste original.
    s.set(kVTCompressionPropertyKey_TransferFunction(), kCVImageBufferTransferFunction_sRGB());
    s.set(kVTCompressionPropertyKey_YCbCrMatrix(), kCVImageBufferYCbCrMatrix_ITU_R_709_2());

    let quality_ok = cfg.quality.is_some_and(|q| {
        s.set(kVTCompressionPropertyKey_Quality(), &CFNumber::new_f32(q.clamp(0.1, 1.0))) == 0
    });
    let cbr = !quality_ok
        && cfg.rate_control == RateControl::Cbr
        && s.set(kVTCompressionPropertyKey_ConstantBitRate(), &CFNumber::new_i32(bps)) == 0;
    if !quality_ok && !cbr {
        set_average(s, bps, cfg.rate_control, cfg.real_time);
    }
    s.prepare();
    let hardware = using_hardware(s);
    if cfg.kind != EncoderKind::H264Software && hardware == Some(false) {
        log::warn!("VideoToolbox: {} no usa el codificador por hardware", cfg.kind.label());
    }
    let ready = trace_timings.then(std::time::Instant::now);
    warm_up(s, input_size, fps);
    if let (Some(start), Some(ready)) = (start, ready) {
        log::info!(
            "VideoToolbox {}×{}: preparar={:.2} ms precalentar={:.2} ms",
            cfg.width, cfg.height, (ready - start).as_secs_f64() * 1000.0, ready.elapsed().as_secs_f64() * 1000.0,
        );
    }
    Ok((Live { session, cbr, hardware }, generation))
}

/// Hace vigente la sesión `live`: desde aquí se descarta lo que entregue la anterior.
fn install(shared: &Shared, ctx: &CallbackCtx, (live, generation): (Live, u64)) -> Live {
    let mut current = shared.live.lock();
    ctx.failing.store(0, Ordering::Relaxed);
    ctx.generation.store(generation, Ordering::Release);
    shared.rejected.store(0, Ordering::Relaxed);
    shared.force_keyframe.store(true, Ordering::Relaxed);
    std::mem::replace(&mut *current, live)
}

impl VideoEncoder {
    pub fn new(cfg: &VideoEncoderConfig, sink: PacketSink) -> Result<Self> {
        Self::new_track(cfg, 0, (cfg.width, cfg.height), sink)
    }

    /// Codificador cuyos paquetes van a la pista `track` de una conexión
    /// multipista. Acepta frames de cualquier tamaño: VideoToolbox los escala
    /// al de la sesión (así cada calidad sale del mismo frame compuesto).
    pub fn new_track(cfg: &VideoEncoderConfig, track: u8, input_size: (u32, u32), sink: PacketSink) -> Result<Self> {
        let ctx = Arc::new(CallbackCtx {
            sink,
            hevc: cfg.kind.is_hevc(),
            track,
            last_config: Mutex::new(Vec::new()),
            encoded: AtomicU64::new(0),
            failed: AtomicU64::new(0),
            generation: AtomicU64::new(0),
            failing: AtomicU32::new(0),
        });
        let kbps = cfg.bitrate_kbps.max(100);
        let (live, generation) = open_session(cfg, input_size, kbps, &ctx)?;
        ctx.generation.store(generation, Ordering::Release);
        Ok(Self {
            shared: Arc::new(Shared {
                live: Mutex::new(live),
                force_keyframe: AtomicBool::new(true),
                rejected: AtomicU32::new(0),
                rebuilding: AtomicBool::new(false),
                last_rebuild: Mutex::new(None),
                rebuilds: AtomicU64::new(0),
            }),
            cfg: cfg.clone(),
            input_size,
            ctx,
            bitrate_kbps: AtomicU32::new(kbps),
        })
    }

    /// ¿Codifica el chip? (`None`: VideoToolbox no lo informa).
    pub fn hardware(&self) -> Option<bool> {
        self.shared.live.lock().hardware
    }

    /// Bitrate de vídeo actual (kbps).
    pub fn bitrate_kbps(&self) -> u32 {
        self.bitrate_kbps.load(Ordering::Relaxed)
    }

    /// Cambia el bitrate sin reiniciar la sesión (bitrate dinámico).
    pub fn set_bitrate(&self, kbps: u32) -> bool {
        let kbps = kbps.max(100);
        let bps = kbps as i32 * 1000;
        let live = self.shared.live.lock();
        let s = &live.session;
        let ok = if live.cbr {
            s.set(kVTCompressionPropertyKey_ConstantBitRate(), &CFNumber::new_i32(bps)) == 0
        } else {
            set_average(s, bps, self.cfg.rate_control, self.cfg.real_time)
        };
        if ok {
            self.bitrate_kbps.store(kbps, Ordering::Relaxed);
        }
        ok
    }

    /// Fuerza que el siguiente frame sea un keyframe (p. ej. al reconectar un destino).
    pub fn request_keyframe(&self) {
        self.shared.force_keyframe.store(true, Ordering::Relaxed);
    }

    pub fn encode(&self, frame: &PixelBuffer, pts_ms: u64, duration_ms: u64) -> bool {
        let pts = CMTime { value: pts_ms as i64, timescale: 1000, flags: CMTimeFlags::Valid, epoch: 0 };
        let duration =
            CMTime { value: duration_ms as i64, timescale: 1000, flags: CMTimeFlags::Valid, epoch: 0 };
        let shared = &self.shared;
        let keyframe = shared.force_keyframe.swap(false, Ordering::Relaxed);
        let props = keyframe.then(|| {
            let d = dict();
            set_bool(&d, kVTEncodeFrameOptionKey_ForceKeyFrame(), true);
            d
        });
        let status = shared.live.lock().session.encode(&frame.0, pts, duration, props.as_ref().map(as_cfdict));
        let rejected = if status == 0 {
            shared.rejected.store(0, Ordering::Relaxed);
            0
        } else {
            if keyframe {
                shared.force_keyframe.store(true, Ordering::Relaxed);
            }
            self.ctx.failed.fetch_add(1, Ordering::Relaxed);
            shared.rejected.fetch_add(1, Ordering::Relaxed) + 1
        };
        if let Some(reason) = self.lost(status, rejected) {
            self.recover(reason);
        }
        status == 0
    }

    /// Si la sesión ya no codifica, por qué.
    fn lost(&self, status: i32, rejected: u32) -> Option<String> {
        if matches!(status, INVALID_SESSION | ENCODER_MALFUNCTION) {
            return Some(format!("VideoToolbox {status}"));
        }
        // Un segundo de frames (mínimo 10) seguidos con error. Un chip sólo
        // saturado responde tarde, pero responde: no es motivo para recrearla.
        let limit = self.cfg.fps.max(10);
        if rejected >= limit {
            return Some(format!("{rejected} envíos rechazados (VideoToolbox {status})"));
        }
        let failing = self.ctx.failing.load(Ordering::Relaxed);
        (failing >= limit).then(|| format!("{failing} frames seguidos con error"))
    }

    /// Sustituye la sesión por otra igual, creada en otro hilo: crearla y
    /// precalentarla no debe parar el hilo de composición (ni los demás
    /// lienzos y calidades). Quien usa este codificador no nota el cambio.
    fn recover(&self, reason: String) {
        let shared = &self.shared;
        let now = Instant::now();
        {
            let mut last = shared.last_rebuild.lock();
            if last.is_some_and(|t| now.duration_since(t) < REBUILD_COOLDOWN) {
                return;
            }
            if shared.rebuilding.swap(true, Ordering::AcqRel) {
                return;
            }
            *last = Some(now);
        }
        let (w, h) = (self.cfg.width, self.cfg.height);
        log::warn!("Codificador {} {w}×{h} sin respuesta ({reason}): se recrea la sesión", self.cfg.kind.label());
        let (shared, ctx, cfg, input_size) = (self.shared.clone(), self.ctx.clone(), self.cfg.clone(), self.input_size);
        let kbps = self.bitrate_kbps();
        let rebuild = move || {
            platform::process::set_thread_qos(platform::process::ThreadQos::UserInitiated);
            let opened = objc2::rc::autoreleasepool(|_| open_session(&cfg, input_size, kbps, &ctx));
            match opened {
                Ok(opened) => {
                    let old = install(&shared, &ctx, opened);
                    shared.rebuilds.fetch_add(1, Ordering::Relaxed);
                    log::info!("Codificador {w}×{h} recreado");
                    // Drenar la sesión anterior (quizá colgada) fuera del cerrojo.
                    drop(old);
                }
                Err(e) => log::error!("No se pudo recrear el codificador {w}×{h}: {e:#}"),
            }
            *shared.last_rebuild.lock() = Some(Instant::now());
            shared.rebuilding.store(false, Ordering::Release);
        };
        if let Err(e) = std::thread::Builder::new().name("midulive-vt-rebuild".into()).spawn(rebuild) {
            log::error!("No se pudo lanzar la recreación del codificador: {e}");
            self.shared.rebuilding.store(false, Ordering::Release);
        }
    }

    pub fn frames_encoded(&self) -> u64 {
        self.ctx.encoded.load(Ordering::Relaxed)
    }

    pub fn frames_failed(&self) -> u64 {
        self.ctx.failed.load(Ordering::Relaxed)
    }

    /// Veces que se ha recreado la sesión de VideoToolbox.
    #[cfg(test)]
    fn rebuilds(&self) -> u64 {
        self.shared.rebuilds.load(Ordering::Relaxed)
    }

    /// Simula que el sistema pierde la sesión.
    #[cfg(test)]
    fn invalidate_session(&self) {
        self.shared.live.lock().session.invalidate();
    }
}

/// El primer envío puede inicializar el Media Engine incluso después de
/// PrepareToEncodeFrames. Lo hacemos antes de publicar la sesión al compositor.
fn warm_up(session: &CompressionSession, (w, h): (u32, u32), fps: i32) {
    let frame = BufferPool::new(w, h, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, ColorMatrix::Bt709)
        .and_then(|pool| pool.next());
    let Some(frame) = frame else {
        log::warn!("No se pudo reservar el frame de precalentamiento de VideoToolbox");
        return;
    };
    // Precede a cualquier PTS real; su salida no llega al callback. El primer
    // envío real seguirá forzando un keyframe.
    let pts = CMTime { value: -1, timescale: fps, flags: CMTimeFlags::Valid, epoch: 0 };
    let duration = CMTime { value: 1, ..pts };
    let status = session.warm_up(&frame.0, pts, duration);
    if status != 0 {
        log::warn!("VideoToolbox no pudo precalentar el codificador ({status})");
    }
}

/// Cada muestra codificada (o fallida) de VideoToolbox.
fn on_output(ctx: &CallbackCtx, generation: u64, sample: Result<&CMSampleBuffer, i32>) {
    if ctx.generation.load(Ordering::Acquire) != generation {
        return;
    }
    let sample = match sample {
        Ok(sample) => sample,
        Err(status) => {
            ctx.failed.fetch_add(1, Ordering::Relaxed);
            // Estado 0 sin muestra: VideoToolbox descartó el frame (no es un fallo de la sesión).
            if status != 0 {
                ctx.failing.fetch_add(1, Ordering::Relaxed);
            }
            return;
        }
    };
    ctx.failing.store(0, Ordering::Relaxed);
    let keyframe = sample.is_keyframe();
    if keyframe
        && let Some(config) = sample.format_atom(if ctx.hevc { "hvcC" } else { "avcC" })
    {
        let mut last = ctx.last_config.lock();
        if *last != config {
            (ctx.sink)(flv::video_sequence_header_track(&config, ctx.hevc, ctx.track));
            *last = config;
        }
    }
    let len = sample.data_len();
    if len == 0 {
        return;
    }
    let pts_ms = time_ms(sample.pts());
    let dts = sample.dts();
    let dts_ms = if dts.flags.contains(CMTimeFlags::Valid) { time_ms(dts) } else { pts_ms };
    let cts = (pts_ms - dts_ms).clamp(0, 10_000) as i32;
    let packet = flv::video_frame_track(len, keyframe, dts_ms.max(0) as u32, cts, ctx.hevc, ctx.track, |body| {
        sample.append_data(body, len)
    });
    if let Some(packet) = packet {
        ctx.encoded.fetch_add(1, Ordering::Relaxed);
        (ctx.sink)(packet);
    }
}

fn time_ms(t: CMTime) -> i64 {
    if t.timescale == 0 {
        return 0;
    }
    (t.value as i128 * 1000 / t.timescale as i128) as i64
}

#[cfg(test)]
#[test]
fn warmup_never_publishes_a_sample_or_consumes_the_first_keyframe() {
    let cfg = VideoEncoderConfig {
        width: 640, height: 360, fps: 60, bitrate_kbps: 2500, keyframe_sec: 2,
        kind: EncoderKind::H264Hardware, profile: H264Profile::High, rate_control: RateControl::Cbr,
        real_time: true, quality: None,
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let encoder = VideoEncoder::new(&cfg, Box::new(move |pkt| tx.send(pkt).unwrap())).unwrap();
    assert_eq!((encoder.frames_encoded(), encoder.frames_failed()), (0, 0));
    assert!(rx.try_recv().is_err());

    let pool = BufferPool::new(640, 360, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, ColorMatrix::Bt709).unwrap();
    assert!(encoder.encode(&pool.next().unwrap(), 123, 17));
    drop(encoder); // drena los callbacks pendientes
    let packets: Vec<_> = rx.into_iter().collect();
    assert_eq!(packets.len(), 2);
    assert!(packets[0].header);
    assert!(packets[1].keyframe && !packets[1].header);
    assert_eq!(packets[1].ts_ms, 123);
}

#[cfg(test)]
#[test]
fn encoders_emit_periodic_keyframes_in_media_time() {
    let pool = BufferPool::new(320, 180, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, ColorMatrix::Bt709).unwrap();
    let frame = pool.next().unwrap();
    for kind in [EncoderKind::H264Hardware, EncoderKind::HevcHardware] {
        let cfg = VideoEncoderConfig {
            width: 320, height: 180, fps: 4, bitrate_kbps: 400, keyframe_sec: 1,
            kind, profile: H264Profile::High, rate_control: RateControl::Cbr,
            real_time: true, quality: None,
        };
        let (tx, rx) = std::sync::mpsc::channel();
        let encoder = VideoEncoder::new(&cfg, Box::new(move |pkt| tx.send(pkt).unwrap())).unwrap();
        for pts in [0, 250, 500, 750, 1000] {
            assert!(encoder.encode(&frame, pts, 250));
        }
        drop(encoder);
        let keyframes: Vec<_> = rx.into_iter().filter(|p| !p.header && p.keyframe).map(|p| p.ts_ms).collect();
        assert!(keyframes.starts_with(&[0]) && keyframes.len() >= 2, "{kind:?}: {keyframes:?}");
    }
}

#[cfg(test)]
#[test]
fn a_lost_session_is_recreated_and_resumes_with_a_keyframe() {
    let cfg = VideoEncoderConfig {
        width: 320, height: 180, fps: 30, bitrate_kbps: 800, keyframe_sec: 2,
        kind: EncoderKind::H264Hardware, profile: H264Profile::High, rate_control: RateControl::Cbr,
        real_time: true, quality: None,
    };
    let (tx, rx) = std::sync::mpsc::channel();
    let encoder = VideoEncoder::new(&cfg, Box::new(move |pkt| tx.send(pkt).unwrap())).unwrap();
    let pool = BufferPool::new(320, 180, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange, ColorMatrix::Bt709).unwrap();
    let frame = pool.next().unwrap();
    for i in 0..5 {
        assert!(encoder.encode(&frame, i * 33, 33));
    }
    encoder.invalidate_session();
    // El primer envío tras perder la sesión falla y la recrea en otro hilo.
    assert!(!encoder.encode(&frame, 5 * 33, 33));
    let deadline = Instant::now() + Duration::from_secs(5);
    while encoder.rebuilds() == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert_eq!(encoder.rebuilds(), 1);
    for i in 6..12 {
        assert!(encoder.encode(&frame, i * 33, 33));
    }
    drop(encoder);
    let frames: Vec<_> = rx.into_iter().filter(|p| !p.header).collect();
    let times: Vec<_> = frames.iter().map(|p| p.ts_ms).collect();
    assert!(times.windows(2).all(|w| w[0] < w[1]), "{times:?}");
    let resumed = frames.iter().position(|p| p.ts_ms >= 6 * 33).unwrap();
    assert!(frames[resumed].keyframe, "{times:?}");
    assert_eq!(frames.len(), 11);
}
