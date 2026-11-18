//! Fuente de vídeo: decodifica un archivo con AVAssetReader (VideoToolbox por
//! hardware) en su propio hilo y publica cada fotograma a su hora. El audio
//! entra en el mezclador como una entrada más, al mismo reloj que la imagen.

use super::audio::{AudioInput, SAMPLE_RATE};
use super::capture::FrameSlot;
use super::compositor::nsdict;
use super::sys::PixelBuffer;
use objc2::rc::{Retained, autoreleasepool};
use objc2::runtime::AnyObject;
use objc2_av_foundation::{
    AVAsset, AVAssetReader, AVAssetReaderAudioMixOutput, AVAssetReaderOutput, AVAssetReaderStatus,
    AVAssetReaderTrackOutput, AVAssetReaderVideoCompositionOutput, AVMediaTypeAudio, AVMediaTypeVideo, AVURLAsset,
    AVVideoComposition,
};
use objc2_core_media::{CMSampleBuffer, CMTime, CMTimeFlags, CMTimeRange, kCMTimePositiveInfinity};
use objc2_core_video::{
    kCVPixelBufferIOSurfacePropertiesKey, kCVPixelBufferMetalCompatibilityKey, kCVPixelBufferPixelFormatTypeKey,
    kCVPixelFormatType_32BGRA, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_foundation::{NSDictionary, NSNumber, NSString, NSURL};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Audio que se entrega al mezclador por delante del reloj. Es lo que queda en
/// su búfer, así que la muestra que suena es la que corresponde a «ahora».
const AUDIO_LEAD: Duration = Duration::from_millis(60);
/// Espera máxima entre vueltas del bucle (para atender a la cancelación).
const MAX_WAIT: Duration = Duration::from_millis(20);
const CHANNELS: usize = 2;

/// Ajustes que cambian sin reiniciar la reproducción.
pub struct VideoControl {
    pub audio: Arc<AudioInput>,
    pub looping: AtomicBool,
}

impl Default for VideoControl {
    fn default() -> Self {
        Self { audio: Arc::new(AudioInput::default()), looping: AtomicBool::new(true) }
    }
}

/// Reproduce mientras existe; al soltarlo se detiene.
pub struct VideoPlayer {
    cancelled: Arc<AtomicBool>,
    control: Arc<VideoControl>,
}

impl VideoPlayer {
    /// `active`: si alguien usa los frames. Mientras no (ventana oculta y sin
    /// emisión ni grabación) el reloj y el audio siguen, pero no se decodifica la
    /// imagen; al volver, se retoma en el punto en que va la reproducción.
    pub fn start(path: &str, slot: Arc<FrameSlot>, control: Arc<VideoControl>, active: Arc<AtomicBool>) -> Self {
        let cancelled = Arc::new(AtomicBool::new(false));
        let (path, stop, ctl) = (path.to_string(), cancelled.clone(), control.clone());
        let spawned = std::thread::Builder::new()
            .name("midulive-video".into())
            .spawn(move || play(&path, &slot, &ctl, &stop, &active));
        if let Err(e) = spawned {
            log::warn!("No se pudo arrancar el hilo de vídeo: {e}");
        }
        Self { cancelled, control }
    }
}

impl Drop for VideoPlayer {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        self.control.audio.clear();
    }
}

/// Una pasada por el archivo (cada vuelta del bucle crea un lector nuevo).
struct Pass {
    reader: Retained<AVAssetReader>,
    video: Option<Retained<AVAssetReaderOutput>>,
    audio: Option<Retained<AVAssetReaderOutput>>,
}

/// Cómo acabó (un tramo de) una pasada.
enum PassEnd {
    /// Llegó al final del archivo. `produced`: salió imagen o audio.
    Finished { produced: bool },
    /// Cambió si se usan los frames: la pasada sigue en `at` (posición en el
    /// archivo) con o sin imagen. `audio_at`: hasta dónde ya se entregó el audio.
    Switch { at: Duration, audio_at: Duration },
}

fn play(path: &str, slot: &FrameSlot, control: &VideoControl, cancelled: &AtomicBool, active: &AtomicBool) {
    if path.is_empty() || !std::path::Path::new(path).is_file() {
        log::warn!("Vídeo no encontrado: {path}");
        return;
    }
    let asset = unsafe { AVURLAsset::URLAssetWithURL_options(&NSURL::fileURLWithPath(&NSString::from_str(path)), None) };
    let duration = unsafe { asset.duration().seconds() };
    let duration = Duration::from_secs_f64(if duration.is_finite() && duration > 0.0 { duration } else { 0.0 });
    #[allow(deprecated)] // La variante asíncrona no aporta nada en un hilo propio.
    let has_audio = unsafe { AVMediaTypeAudio.is_some_and(|audio| asset.tracksWithMediaType(audio).count() > 0) };
    let mut origin = Instant::now();
    let mut failures = 0;
    // Dónde sigue la pasada en curso tras un cambio (posición y audio entregado).
    let mut resume: Option<(Duration, Duration)> = None;
    while !cancelled.load(Ordering::Relaxed) {
        // Con duración desconocida no se puede retomar a mitad: siempre con imagen.
        let with_video = duration.is_zero() || active.load(Ordering::Relaxed);
        let (start, audio_from) = resume.take().unwrap_or_default();
        let end = if !start.is_zero() && start >= duration {
            PassEnd::Finished { produced: true }
        } else if !with_video && !has_audio {
            wait_inactive(origin, duration, active, cancelled)
        } else {
            autoreleasepool(|_| match open(&asset, start, with_video) {
                Some(pass) => run_pass(&pass, origin, audio_from, slot, control, cancelled, active, with_video),
                None => PassEnd::Finished { produced: false },
            })
        };
        if cancelled.load(Ordering::Relaxed) {
            break;
        }
        match end {
            PassEnd::Switch { at, audio_at } => {
                let now = if active.load(Ordering::Relaxed) { "se retoma" } else { "deja de decodificarse" };
                log::info!("Vídeo: la imagen {now} en {:.2} s", at.as_secs_f64());
                resume = Some((at, audio_at));
                continue;
            }
            // Retomada a mitad, puede no quedar nada que leer: no es un fallo.
            PassEnd::Finished { produced: false } if start.is_zero() => {
                failures += 1;
                if failures >= 3 {
                    log::warn!("No se pudo reproducir el vídeo {path}");
                    return;
                }
            }
            PassEnd::Finished { .. } => failures = 0,
        }
        // Sin bucle: se queda el último fotograma hasta que se active o se quite la fuente.
        while !control.looping.load(Ordering::Relaxed) {
            if cancelled.load(Ordering::Relaxed) {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
            origin = Instant::now();
        }
        // La vuelta empieza justo donde acaba la anterior; si ya vamos tarde, desde ahora.
        let next = origin + duration;
        let now = Instant::now();
        origin = if duration.is_zero() || now.saturating_duration_since(next) > Duration::from_millis(250) {
            now
        } else {
            next
        };
    }
}

/// Sin imagen que decodificar ni audio: sólo corre el reloj hasta el final de
/// la pasada o hasta que vuelvan a usarse los frames.
fn wait_inactive(origin: Instant, duration: Duration, active: &AtomicBool, cancelled: &AtomicBool) -> PassEnd {
    while !cancelled.load(Ordering::Relaxed) {
        let elapsed = origin.elapsed();
        if active.load(Ordering::Relaxed) {
            return PassEnd::Switch { at: elapsed, audio_at: elapsed };
        }
        if elapsed >= duration {
            break;
        }
        std::thread::sleep(MAX_WAIT);
    }
    PassEnd::Finished { produced: true }
}

fn cm_time(d: Duration) -> CMTime {
    CMTime { value: d.as_micros() as i64, timescale: 1_000_000, flags: CMTimeFlags::Valid, epoch: 0 }
}

/// Lector desde `start` (posición en el archivo), con imagen sólo si `with_video`.
fn open(asset: &AVAsset, start: Duration, with_video: bool) -> Option<Pass> {
    unsafe {
        let reader = match AVAssetReader::assetReaderWithAsset_error(asset) {
            Ok(reader) => reader,
            Err(e) => {
                log::warn!("AVAssetReader: {}", e.localizedDescription());
                return None;
            }
        };
        if !start.is_zero() {
            reader.setTimeRange(CMTimeRange { start: cm_time(start), duration: kCMTimePositiveInfinity });
        }
        #[allow(deprecated)] // La variante asíncrona no aporta nada en un hilo propio.
        let video_tracks = asset.tracksWithMediaType(AVMediaTypeVideo?);
        #[allow(deprecated)]
        let audio_tracks = asset.tracksWithMediaType(AVMediaTypeAudio?);

        let video = video_tracks.firstObject().filter(|_| with_video).map(|track| -> Retained<AVAssetReaderOutput> {
            let surface = NSDictionary::<NSString, AnyObject>::new();
            let key = |k: &objc2_core_foundation::CFString| &*(k as *const _ as *const NSString);
            let settings = |format: u32| {
                nsdict(&[
                    (key(kCVPixelBufferPixelFormatTypeKey), &NSNumber::new_u32(format)),
                    (key(kCVPixelBufferIOSurfacePropertiesKey), &surface),
                    (key(kCVPixelBufferMetalCompatibilityKey), &NSNumber::new_bool(true)),
                ])
            };
            let t = track.preferredTransform();
            let rotated = (t.a, t.b, t.c, t.d) != (1.0, 0.0, 0.0, 1.0);
            if rotated {
                // Vídeo girado (móvil en vertical): la composición aplica la
                // orientación. Sale en BGRA, el formato que admite sin sorpresas.
                let output = AVAssetReaderVideoCompositionOutput::assetReaderVideoCompositionOutputWithVideoTracks_videoSettings(
                    &video_tracks,
                    Some(&settings(kCVPixelFormatType_32BGRA)),
                );
                #[allow(deprecated)]
                output.setVideoComposition(Some(&AVVideoComposition::videoCompositionWithPropertiesOfAsset(asset)));
                output.setAlwaysCopiesSampleData(false);
                Retained::into_super(output)
            } else {
                // NV12 directo del decodificador: el compositor lo lee sin conversiones.
                let output = AVAssetReaderTrackOutput::assetReaderTrackOutputWithTrack_outputSettings(
                    &track,
                    Some(&settings(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange)),
                );
                output.setAlwaysCopiesSampleData(false);
                Retained::into_super(output)
            }
        });
        let audio = (audio_tracks.count() > 0).then(|| -> Retained<AVAssetReaderOutput> {
            // PCM float32 intercalado a 48 kHz estéreo: el formato del mezclador.
            let settings = nsdict(&[
                (&NSString::from_str("AVFormatIDKey"), &NSNumber::new_u32(u32::from_be_bytes(*b"lpcm")) as &AnyObject),
                (&NSString::from_str("AVSampleRateKey"), &NSNumber::new_f64(SAMPLE_RATE as f64)),
                (&NSString::from_str("AVNumberOfChannelsKey"), &NSNumber::new_u32(CHANNELS as u32)),
                (&NSString::from_str("AVLinearPCMBitDepthKey"), &NSNumber::new_u32(32)),
                (&NSString::from_str("AVLinearPCMIsFloatKey"), &NSNumber::new_bool(true)),
                (&NSString::from_str("AVLinearPCMIsNonInterleaved"), &NSNumber::new_bool(false)),
                (&NSString::from_str("AVLinearPCMIsBigEndianKey"), &NSNumber::new_bool(false)),
            ]);
            let output =
                AVAssetReaderAudioMixOutput::assetReaderAudioMixOutputWithAudioTracks_audioSettings(&audio_tracks, Some(&settings));
            output.setAlwaysCopiesSampleData(false);
            Retained::into_super(output)
        });
        if video.is_none() && audio.is_none() {
            log::warn!("El archivo no tiene pistas de vídeo ni de audio");
            return None;
        }
        for output in video.iter().chain(audio.iter()) {
            if !reader.canAddOutput(output) {
                log::warn!("AVAssetReader no admite la salida de {}", output.mediaType());
                return None;
            }
            reader.addOutput(output);
        }
        if !reader.startReading() {
            let error = reader.error().map(|e| e.localizedDescription().to_string()).unwrap_or_default();
            log::warn!("No se pudo leer el vídeo: {error}");
            return None;
        }
        Some(Pass { reader, video, audio })
    }
}

fn next_sample(output: &Option<Retained<AVAssetReaderOutput>>) -> Option<Retained<CMSampleBuffer>> {
    output.as_ref().and_then(|o| unsafe { o.copyNextSampleBuffer() })
}

/// Segundos de presentación de una muestra (0 si no lo trae).
fn pts(sample: &CMSampleBuffer) -> Duration {
    let secs = unsafe { sample.presentation_time_stamp().seconds() };
    Duration::from_secs_f64(if secs.is_finite() && secs > 0.0 { secs } else { 0.0 })
}

/// PCM float32 intercalado de una muestra de audio, en `data` (se reutiliza
/// su memoria de una muestra a la siguiente).
fn pcm_into(sample: &CMSampleBuffer, data: &mut Vec<f32>) {
    data.clear();
    unsafe {
        let Some(block) = sample.data_buffer() else { return };
        let bytes = block.data_length();
        data.resize(bytes / 4, 0.0);
        if data.is_empty() {
            return;
        }
        let dest = NonNull::new(data.as_mut_ptr() as *mut c_void).expect("vec no nulo");
        if block.copy_data_bytes(0, data.len() * 4, dest) != 0 {
            data.clear();
        }
    }
}

/// Reproduce (lo que queda de) una pasada con el reloj empezando en `origin`.
/// El audio anterior a `audio_from` ya se entregó y se salta. Si cambia si se
/// usan los frames (`active` distinto de `with_video`), se para para seguir en
/// otro lector (ver `PassEnd::Switch`).
#[allow(clippy::too_many_arguments)]
fn run_pass(
    pass: &Pass,
    origin: Instant,
    audio_from: Duration,
    slot: &FrameSlot,
    control: &VideoControl,
    cancelled: &AtomicBool,
    active: &AtomicBool,
    with_video: bool,
) -> PassEnd {
    let mut next_frame = next_sample(&pass.video);
    let mut audio: Vec<f32> = Vec::new();
    let mut audio_pos = 0usize; // muestras (no fotogramas) ya entregadas de `audio`
    let mut audio_at = audio_from; // instante del primer fotograma pendiente de `audio`
    let mut audio_done = pass.audio.is_none();
    let mut produced = false;
    let frame_secs = 1.0 / SAMPLE_RATE as f64;
    while !cancelled.load(Ordering::Relaxed) {
        if active.load(Ordering::Relaxed) != with_video {
            let at = origin.elapsed();
            return PassEnd::Switch { at, audio_at: audio_at.max(at) };
        }
        // Un pool por vuelta: lo que AVFoundation autolibera al leer muestras se
        // suelta enseguida y no se acumula durante toda la pasada (vídeos largos).
        let Some(wake) = autoreleasepool(|_| {
            let elapsed = origin.elapsed();
            // Imagen: se publica el fotograma más reciente cuya hora ya ha llegado.
            let mut due = None;
            while let Some(sample) = next_frame.take() {
                if pts(&sample) > elapsed {
                    next_frame = Some(sample);
                    break;
                }
                due = Some(sample);
                next_frame = next_sample(&pass.video);
            }
            if let Some(image) = due.and_then(|s| unsafe { s.image_buffer() }) {
                slot.publish(PixelBuffer(image));
                produced = true;
            }
            // Audio: se entrega lo que cae antes de `elapsed + AUDIO_LEAD`.
            let horizon = elapsed + AUDIO_LEAD;
            while !audio_done {
                if audio_pos >= audio.len() {
                    match next_sample(&pass.audio) {
                        Some(sample) => {
                            pcm_into(&sample, &mut audio);
                            audio_pos = 0;
                            audio_at = pts(&sample);
                            // Tras retomar, lo que ya sonó con el lector anterior se salta.
                            if audio_at < audio_from {
                                let frames = ((audio_from - audio_at).as_secs_f64() / frame_secs) as usize;
                                audio_pos = (frames * CHANNELS).min(audio.len()) & !1;
                                audio_at += Duration::from_secs_f64((audio_pos / CHANNELS) as f64 * frame_secs);
                            }
                            continue;
                        }
                        None => {
                            audio_done = true;
                            break;
                        }
                    }
                }
                if audio_at >= horizon {
                    break;
                }
                let frames_due = ((horizon - audio_at).as_secs_f64() / frame_secs).ceil() as usize;
                let take = (frames_due * CHANNELS).min(audio.len() - audio_pos) & !1;
                if take == 0 {
                    break;
                }
                control.audio.push_interleaved(&audio[audio_pos..audio_pos + take], CHANNELS);
                audio_pos += take;
                audio_at += Duration::from_secs_f64((take / CHANNELS) as f64 * frame_secs);
                produced = true;
            }
            if next_frame.is_none() && audio_done {
                return None;
            }
            // Duerme hasta lo siguiente que toque (fotograma o bloque de audio).
            let mut wake = MAX_WAIT;
            if let Some(sample) = &next_frame {
                wake = wake.min(pts(sample).saturating_sub(elapsed));
            }
            if !audio_done {
                wake = wake.min(Duration::from_millis(10));
            }
            Some(wake)
        }) else {
            break;
        };
        std::thread::sleep(wake.max(Duration::from_millis(1)));
    }
    let status = unsafe { pass.reader.status() };
    if status == AVAssetReaderStatus::Failed {
        let error = unsafe { pass.reader.error() }.map(|e| e.localizedDescription().to_string()).unwrap_or_default();
        log::warn!("Error leyendo el vídeo: {error}");
    }
    if status == AVAssetReaderStatus::Reading {
        unsafe { pass.reader.cancelReading() };
    }
    PassEnd::Finished { produced }
}
