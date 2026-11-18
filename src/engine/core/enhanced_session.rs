//! Twitch Enhanced Broadcasting dentro de la sesión de emisión: la
//! configuración se pide a Twitch en segundo plano, se crea un codificador por
//! calidad (todos leen la salida ya compuesta de su lienzo; VideoToolbox
//! escala) y una única conexión multipista. Si algo falla, Twitch emite como
//! cualquier otro destino.

use super::{Engine, Governor, Hub, Inner, QueueSample, Session, ix};
use crate::config::{Canvas, Config, Destination, EncoderKind, RateControl};
use crate::engine::enhanced::{self, CanvasInfo, EnhancedState, Interleaver, Plan};
use crate::engine::flv::{self, StreamInfo};
use crate::engine::gpu::EncoderStatus;
use crate::engine::output::{BroadcastOptions, Broadcaster, DestState};
use crate::engine::video_encoder::{VideoEncoder, VideoEncoderConfig};
use crate::engine::{DestStats, Stats};
use anyhow::{Context, Result};
use parking_lot::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::Instant;

/// Las calidades de Twitch y su conexión.
pub(super) struct Enhanced {
    dest_id: u64,
    tracks: Vec<Track>,
    hub: Arc<Hub>,
    /// Tamaño de los lienzos que usa (los compone aunque no tengan codificador propio).
    canvases: [Option<(u32, u32)>; 2],
    governor: Option<Mutex<Governor>>,
}

struct Track {
    canvas: Canvas,
    encoder: Arc<VideoEncoder>,
    kind: EncoderKind,
    width: u32,
    height: u32,
    kbps: u32,
    divisor: u32,
}

/// Estado compartido con el hilo que pide la configuración.
#[derive(Default)]
pub(super) struct Shared {
    /// Destino de Twitch que espera su configuración.
    pending: Mutex<Option<u64>>,
    state: Mutex<Option<EnhancedState>>,
    /// Cambia al detener la emisión: invalida las configuraciones en vuelo.
    generation: AtomicU64,
}

/// Codificadores que alimenta cada lienzo, con cada cuántos frames, y el
/// tamaño al que se compone.
pub(super) type CanvasEncoders = [Option<(Vec<(Arc<VideoEncoder>, u32)>, (u32, u32))>; 2];

impl Session {
    /// No queda nada que codificar.
    pub(super) fn is_empty(&self) -> bool {
        self.pipelines.iter().all(Option::is_none) && self.enhanced.is_none()
    }

    pub(super) fn canvas_encoders(&self) -> CanvasEncoders {
        [0, 1].map(|i| {
            let pipeline = self.pipelines[i].as_ref();
            let tracks: Vec<_> = self
                .enhanced
                .iter()
                .flat_map(|e| e.tracks.iter())
                .filter(|t| ix(t.canvas) == i)
                .map(|t| (t.encoder.clone(), t.divisor))
                .collect();
            let size = pipeline
                .map(|p| (p.info.width, p.info.height))
                .or_else(|| self.enhanced.as_ref().and_then(|e| e.canvases[i]))?;
            if pipeline.is_none() && tracks.is_empty() {
                return None;
            }
            let encoders = pipeline.map(|p| (p.encoder.clone(), 1)).into_iter().chain(tracks).collect();
            Some((encoders, size))
        })
    }

    /// Para la conexión multipista y suelta sus codificadores.
    pub(super) fn stop_enhanced(&mut self) {
        if let Some(e) = self.enhanced.take() {
            if let Some(b) = e.hub.broadcaster.write().take() {
                b.stop();
            }
            self.audio.remove(&e.hub);
        }
    }
}

impl Shared {
    /// Si `id` seguía esperando su configuración en la emisión `generation`,
    /// deja de esperar y devuelve `true`.
    fn take_pending(&self, id: u64, generation: u64) -> bool {
        let mut pending = self.pending.lock();
        if *pending == Some(id) && self.generation.load(Ordering::Acquire) == generation {
            *pending = None;
            true
        } else {
            false
        }
    }

    /// Al detener la emisión.
    pub(super) fn reset(&self) {
        self.generation.fetch_add(1, Ordering::AcqRel);
        *self.pending.lock() = None;
        *self.state.lock() = None;
    }

    /// Al quitar el destino de la emisión. `true` si estaba esperando.
    pub(super) fn cancel(&self, id: u64) -> bool {
        let mut pending = self.pending.lock();
        if *pending == Some(id) {
            *pending = None;
            *self.state.lock() = None;
            true
        } else {
            false
        }
    }
}

/// Lienzos que se ofrecen a Twitch: el principal y, con Dual Format, el vertical.
fn canvases(dest: &Destination, config: &Config, fps: u32) -> Vec<CanvasInfo> {
    let video = &config.video;
    let mut canvases = vec![CanvasInfo { canvas: Canvas::Main, width: video.width, height: video.height, fps }];
    if dest.enhanced_vertical && config.vertical.enabled {
        canvases.push(CanvasInfo {
            canvas: Canvas::Vertical,
            width: config.vertical.width,
            height: config.vertical.height,
            fps,
        });
    }
    canvases
}

impl Engine {
    /// Empieza a emitir a `dest` con Enhanced Broadcasting. La configuración se
    /// pide en otro hilo; mientras, el destino aparece como «conectando».
    pub(super) fn start_enhanced(&self, dest: &Destination, config: &Config) {
        let shared = &self.inner.enhanced;
        *shared.pending.lock() = Some(dest.id);
        *shared.state.lock() = Some(EnhancedState::Preparing);
        let generation = shared.generation.load(Ordering::Acquire);
        let id = dest.id;
        let (engine, dest, config) = (self.clone(), dest.clone(), config.clone());
        let spawned = std::thread::Builder::new().name("midulive-twitch-enhanced".into()).spawn(move || {
            let fps = engine.inner.video.lock().fps.max(1);
            let plan = enhanced::request(dest.key.trim(), &canvases(&dest, &config, fps));
            engine.install_enhanced(&dest, &config, plan, generation);
        });
        if let Err(e) = spawned {
            log::warn!("No se pudo lanzar Enhanced Broadcasting: {e}");
            self.inner.enhanced.cancel(id);
        }
    }

    fn install_enhanced(&self, dest: &Destination, config: &Config, plan: Result<Plan>, generation: u64) {
        let error = {
            let mut guard = self.inner.session.lock();
            // Se detuvo la emisión o se quitó el destino mientras tanto.
            if !self.inner.enhanced.take_pending(dest.id, generation) {
                return;
            }
            let built = plan.and_then(|plan| {
                self.build_enhanced(&mut guard, dest, config, &plan)?;
                Ok(plan)
            });
            match built {
                Ok(plan) => {
                    log::info!("Twitch Enhanced Broadcasting: {}", plan.summary());
                    *self.inner.enhanced.state.lock() =
                        Some(EnhancedState::Active { summary: plan.summary(), warning: plan.warning });
                    return;
                }
                Err(error) => {
                    if guard.as_ref().is_some_and(Session::is_empty) {
                        self.inner.mixer.stop_encoding();
                        *guard = None;
                    }
                    error
                }
            }
        };
        // Sin Enhanced Broadcasting, Twitch emite como cualquier otro destino.
        let reason = format!("{error:#}");
        log::warn!("Twitch Enhanced Broadcasting no disponible: {reason}");
        *self.inner.enhanced.state.lock() = Some(EnhancedState::Fallback(reason));
        if let Err(e) = self.add_regular_destination(dest, config) {
            log::warn!("{}: {e:#}", dest.name);
        }
        // Si la emisión se detuvo justo ahora, no se deja nada en marcha.
        if self.inner.enhanced.generation.load(Ordering::Acquire) != generation {
            self.remove_destination(dest.id);
        }
    }

    fn build_enhanced(
        &self,
        guard: &mut Option<Session>,
        dest: &Destination,
        config: &Config,
        plan: &Plan,
    ) -> Result<()> {
        let session = self.ensure_session(guard, config)?;
        let fps = self.inner.video.lock().fps.max(1);
        let out = &config.output;
        let first = plan.tracks.first().context("Twitch no ha devuelto calidades")?;
        let hub = Arc::new(Hub::default());
        hub.push(flv::metadata_packet(&StreamInfo {
            width: first.width,
            height: first.height,
            fps: fps / first.divisor,
            video_kbps: first.kbps,
            audio_kbps: out.audio_bitrate_kbps,
            hevc: first.kind.is_hevc(),
        }));
        // Cada codificador entrega en su hilo: se ordena por tiempo antes de enviar.
        let interleaver = Arc::new(Mutex::new(Interleaver::new(plan.tracks.len())));
        let mut tracks = Vec::with_capacity(plan.tracks.len());
        let mut sizes: [Option<(u32, u32)>; 2] = [None, None];
        for (track, t) in plan.tracks.iter().enumerate() {
            let cfg = VideoEncoderConfig {
                width: t.width,
                height: t.height,
                fps: fps / t.divisor,
                bitrate_kbps: t.kbps,
                keyframe_sec: t.keyint_sec,
                kind: t.kind,
                profile: t.profile,
                rate_control: RateControl::Cbr,
            };
            let (sink_hub, interleaver) = (hub.clone(), interleaver.clone());
            let encoder = VideoEncoder::new_track(
                &cfg,
                track as u8,
                Box::new(move |pkt| {
                    // Se envía con el cerrojo tomado: así no se adelantan entre hilos.
                    let mut interleaver = interleaver.lock();
                    for pkt in interleaver.push(pkt, Instant::now()) {
                        sink_hub.push(pkt);
                    }
                }),
            )
            .with_context(|| format!("No se pudo crear el codificador de {}×{}", t.width, t.height))?;
            sizes[ix(t.canvas)] = Some(match t.canvas {
                Canvas::Main => (config.video.width, config.video.height),
                Canvas::Vertical => (config.vertical.width, config.vertical.height),
            });
            tracks.push(Track {
                canvas: t.canvas,
                encoder: Arc::new(encoder),
                kind: t.kind,
                width: t.width,
                height: t.height,
                kbps: t.kbps,
                divisor: t.divisor,
            });
        }
        let target = Destination { server: plan.server.clone(), key: plan.key.clone(), ..dest.clone() };
        let options = BroadcastOptions {
            // Como OBS: sin `fourCcList`; cada paquete lleva su códec.
            hevc: false,
            auto_reconnect: out.auto_reconnect,
            max_reconnect_attempts: out.max_reconnect_attempts,
        };
        let headers = hub.headers.lock().clone();
        let broadcaster = Broadcaster::start(&[target], options, headers, keyframe_requester(&self.inner));
        *hub.broadcaster.write() = Some(broadcaster);
        session.audio.add(&hub);
        let governor = out.dynamic_bitrate.then(|| Mutex::new(Governor::new(plan.total_kbps())));
        session.enhanced = Some(Enhanced { dest_id: dest.id, tracks, hub, canvases: sizes, governor });
        self.inner.scene_version.fetch_add(1, Ordering::Release);
        Ok(())
    }

    /// Quita Twitch con Enhanced Broadcasting si es `id`. `true` si lo era.
    pub(super) fn remove_enhanced(&self, id: u64) -> bool {
        if self.inner.enhanced.cancel(id) {
            return true;
        }
        let mut guard = self.inner.session.lock();
        let Some(session) = guard.as_mut() else { return false };
        if session.enhanced.as_ref().is_none_or(|e| e.dest_id != id) {
            return false;
        }
        session.stop_enhanced();
        *self.inner.enhanced.state.lock() = None;
        true
    }

    /// Destinos, codificadores y estado de Enhanced Broadcasting para las estadísticas.
    pub(super) fn enhanced_stats(&self, session: Option<&Session>, stats: &mut Stats) {
        if let Some(e) = session.and_then(|s| s.enhanced.as_ref()) {
            for t in &e.tracks {
                stats.frames_failed += t.encoder.frames_failed();
                stats.encoders.push(EncoderStatus {
                    canvas: t.canvas,
                    kind: t.kind,
                    hardware: t.encoder.hardware(),
                    detail: Some(format!("Twitch {}×{}", t.width, t.height)),
                });
            }
            if let Some(b) = e.hub.broadcaster.read().as_ref() {
                for status in b.statuses() {
                    let kbps = status.kbps.load(Ordering::Relaxed);
                    stats.total_kbps += kbps;
                    stats.dests.push(DestStats {
                        id: status.id,
                        state: Some(status.state()),
                        kbps,
                        dropped_frames: status.dropped_frames.load(Ordering::Relaxed),
                        total_frames: status.total_frames.load(Ordering::Relaxed),
                    });
                }
            }
        }
        if let Some(id) = *self.inner.enhanced.pending.lock() {
            stats.dests.push(DestStats {
                id,
                state: Some(DestState::Connecting),
                kbps: 0,
                dropped_frames: 0,
                total_frames: 0,
            });
        }
        stats.enhanced = self.inner.enhanced.state.lock().clone();
    }
}

/// Bitrate dinámico de las calidades de Twitch: todas a la vez, en proporción.
pub(super) fn adapt_enhanced(session: &Session) {
    let Some(e) = &session.enhanced else { return };
    let Some(governor) = &e.governor else { return };
    let broadcaster = e.hub.broadcaster.read();
    let Some(broadcaster) = broadcaster.as_ref() else { return };
    let samples: Vec<QueueSample> = broadcaster
        .queue_fill()
        .iter()
        .map(|(status, fill)| {
            (status.id, status.state() == DestState::Live, *fill, status.dropped_frames.load(Ordering::Relaxed))
        })
        .collect();
    let target: u32 = e.tracks.iter().map(|t| t.kbps).sum();
    let current: u32 = e.tracks.iter().map(|t| t.encoder.bitrate_kbps()).sum();
    if let Some(total) = governor.lock().step(&samples, current) {
        let ratio = total as f32 / target.max(1) as f32;
        for t in &e.tracks {
            t.encoder.set_bitrate((t.kbps as f32 * ratio) as u32);
        }
        log::info!("Bitrate dinámico (Twitch, {} calidades): {current} → {total} kbps", e.tracks.len());
    }
}

/// Al (re)conectar, todas las calidades empiezan con un keyframe.
fn keyframe_requester(inner: &Arc<Inner>) -> Arc<dyn Fn() + Send + Sync> {
    let weak: Weak<Inner> = Arc::downgrade(inner);
    Arc::new(move || {
        let Some(inner) = weak.upgrade() else { return };
        if let Some(e) = inner.session.lock().as_ref().and_then(|s| s.enhanced.as_ref()) {
            for t in &e.tracks {
                t.encoder.request_keyframe();
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{H264Profile, Platform};
    use crate::engine::enhanced::TrackPlan;
    use crate::engine::flv::Amf;
    use crate::engine::rtmp::{ChunkReader, Message, write_chunks};
    use std::io::{Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::time::Duration;

    /// Servidor RTMP mínimo: acepta la publicación y reenvía lo que recibe.
    fn fake_server() -> (u16, mpsc::Receiver<Message>) {
        let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
        let port = listener.local_addr().unwrap().port();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let (mut sock, _) = listener.accept().unwrap();
            sock.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
            let mut c0c1 = [0u8; 1537];
            sock.read_exact(&mut c0c1).unwrap();
            let mut s = vec![3u8];
            s.extend_from_slice(&[0u8; 1536]);
            s.extend_from_slice(&c0c1[1..]);
            sock.write_all(&s).unwrap();
            let mut c2 = [0u8; 1536];
            sock.read_exact(&mut c2).unwrap();
            let mut reader = ChunkReader::default();
            let mut buf = [0u8; 64 * 1024];
            let reply = |sock: &mut std::net::TcpStream, values: &[Amf]| {
                let mut body = Vec::new();
                values.iter().for_each(|v| v.encode(&mut body));
                let mut out = Vec::new();
                write_chunks(&mut out, 3, 20, 0, 0, &body, 128);
                sock.write_all(&out).unwrap();
            };
            loop {
                let n = match sock.read(&mut buf) {
                    Ok(0) | Err(_) => return,
                    Ok(n) => n,
                };
                for msg in reader.feed(&buf[..n]).unwrap() {
                    if msg.type_id == 20 {
                        let cmd = crate::engine::flv::amf_decode_all(&msg.payload);
                        let name = cmd.first().and_then(Amf::as_str).unwrap_or_default().to_string();
                        let txn = cmd.get(1).and_then(Amf::as_f64).unwrap_or(0.0);
                        match name.as_str() {
                            "connect" => reply(&mut sock, &[Amf::str("_result"), Amf::Number(txn), Amf::Null, Amf::Null]),
                            "createStream" => {
                                reply(&mut sock, &[Amf::str("_result"), Amf::Number(txn), Amf::Null, Amf::Number(1.0)])
                            }
                            "publish" => {
                                let key = cmd.get(3).and_then(Amf::as_str).unwrap_or_default().to_string();
                                tx.send(Message { type_id: 0, stream_id: 0, timestamp: 0, payload: key.into_bytes() })
                                    .ok();
                                reply(
                                    &mut sock,
                                    &[
                                        Amf::str("onStatus"),
                                        Amf::Number(0.0),
                                        Amf::Null,
                                        Amf::Object(vec![
                                            ("level".into(), Amf::str("status")),
                                            ("code".into(), Amf::str("NetStream.Publish.Start")),
                                        ]),
                                    ],
                                );
                            }
                            _ => {}
                        }
                    } else if matches!(msg.type_id, 8 | 9 | 18) && tx.send(msg).is_err() {
                        return;
                    }
                }
            }
        });
        (port, rx)
    }

    /// Pista y tipo de un mensaje de vídeo: (pista, cabecera, keyframe, FourCC).
    fn parse_video(data: &[u8]) -> (u8, bool, bool, [u8; 4]) {
        let keyframe = data[0] >> 4 & 0x7 == 1;
        if data[0] & 0x80 == 0 {
            return (0, data[1] == 0, keyframe, *b"avc1");
        }
        let packet = data[0] & 0x0F;
        if packet == 6 {
            let fourcc = data[2..6].try_into().unwrap();
            (data[6], data[1] & 0x0F == 0, keyframe, fourcc)
        } else {
            (0, packet == 0, keyframe, data[1..5].try_into().unwrap())
        }
    }

    /// De punta a punta: motor real (compositor + VideoToolbox) enviando tres
    /// calidades por una conexión multipista a un servidor RTMP local.
    #[test]
    fn multitrack_end_to_end() {
        let mut config = Config::default();
        config.audio.mic_enabled = false;
        config.audio.system_enabled = false;
        config.video.fps = 30;
        let (engine, _preview) = Engine::new(&config);
        let (port, rx) = fake_server();
        let mut dest = Destination::new(Platform::Twitch);
        dest.key = "live_test".into();
        dest.enhanced = true;
        let track = |width, height, kind, kbps| TrackPlan {
            canvas: Canvas::Main,
            width,
            height,
            kind,
            profile: H264Profile::High,
            kbps,
            keyint_sec: 1,
            divisor: 1,
        };
        let plan = Plan {
            server: format!("rtmp://127.0.0.1:{port}/app"),
            key: "live_test?clientConfigId=abc".into(),
            tracks: vec![
                track(1920, 1080, EncoderKind::H264Hardware, 6000),
                track(640, 360, EncoderKind::H264Hardware, 800),
                track(1080, 1920, EncoderKind::HevcHardware, 3000),
            ],
            warning: None,
        };
        *engine.inner.stream_started.lock() = Some(Instant::now());
        *engine.inner.enhanced.pending.lock() = Some(dest.id);
        let generation = engine.inner.enhanced.generation.load(Ordering::Acquire);
        engine.install_enhanced(&dest, &config, Ok(plan), generation);
        assert!(matches!(engine.stats().enhanced, Some(EnhancedState::Active { .. })));

        let publish = rx.recv_timeout(Duration::from_secs(10)).expect("publish");
        assert_eq!(String::from_utf8(publish.payload).unwrap(), "live_test?clientConfigId=abc");
        let mut seen_header = [false; 3];
        let mut keyframes = [0u32; 3];
        let mut last_ts = [0u32; 3];
        let mut last_frame_ts = 0u32;
        let mut metadata = false;
        let deadline = Instant::now() + Duration::from_secs(15);
        while keyframes.iter().any(|&k| k < 2) && Instant::now() < deadline {
            let Ok(msg) = rx.recv_timeout(Duration::from_secs(5)) else { break };
            match msg.type_id {
                18 => metadata = true,
                9 => {
                    let (track, header, keyframe, fourcc) = parse_video(&msg.payload);
                    let t = track as usize;
                    assert!(t < 3, "pista {t}");
                    assert_eq!(&fourcc, if t == 2 { b"hvc1" } else { b"avc1" }, "códec de la pista {t}");
                    if header {
                        seen_header[t] = true;
                        continue;
                    }
                    assert!(metadata, "onMetaData antes que el vídeo");
                    assert!(seen_header[t], "cabecera de la pista {t} antes que sus frames");
                    if keyframes[t] == 0 {
                        assert!(keyframe, "la pista {t} empieza en keyframe");
                    }
                    keyframes[t] += keyframe as u32;
                    assert!(msg.timestamp >= last_ts[t], "pista {t} en orden");
                    last_ts[t] = msg.timestamp;
                    assert!(msg.timestamp >= last_frame_ts, "pistas intercaladas por tiempo");
                    last_frame_ts = msg.timestamp;
                }
                _ => {}
            }
        }
        assert_eq!(keyframes.map(|k| k >= 2), [true; 3], "keyframes por pista: {keyframes:?}");

        let stats = engine.stats();
        let twitch: Vec<_> = stats.dests.iter().filter(|d| d.id == dest.id).collect();
        assert_eq!(twitch.len(), 1);
        assert_eq!(twitch[0].state, Some(DestState::Live));
        let details: Vec<_> = stats.encoders.iter().filter_map(|e| e.detail.clone()).collect();
        assert_eq!(details, ["Twitch 1920×1080", "Twitch 640×360", "Twitch 1080×1920"]);
        assert!(stats.encoders.iter().all(|e| e.hardware == Some(true)));

        engine.stop_stream();
        assert!(engine.inner.session.lock().is_none(), "sin emisión no queda sesión");
        assert_eq!(engine.stats().enhanced, None);
        engine.shutdown();
    }

    /// Si Twitch no da configuración, Twitch emite como cualquier otro destino.
    #[test]
    fn fallback_to_regular_stream() {
        let mut config = Config::default();
        config.audio.mic_enabled = false;
        config.audio.system_enabled = false;
        let (engine, _preview) = Engine::new(&config);
        let (port, rx) = fake_server();
        let mut dest = Destination::new(Platform::Twitch);
        dest.server = format!("rtmp://127.0.0.1:{port}/app");
        dest.key = "live_plain".into();
        dest.enhanced = true;
        *engine.inner.stream_started.lock() = Some(Instant::now());
        *engine.inner.enhanced.pending.lock() = Some(dest.id);
        let generation = engine.inner.enhanced.generation.load(Ordering::Acquire);
        engine.install_enhanced(&dest, &config, Err(anyhow::anyhow!("GPU no soportada")), generation);
        assert_eq!(engine.stats().enhanced, Some(EnhancedState::Fallback("GPU no soportada".into())));
        let publish = rx.recv_timeout(Duration::from_secs(10)).expect("publish");
        assert_eq!(String::from_utf8(publish.payload).unwrap(), "live_plain");
        engine.stop_stream();
        engine.shutdown();
    }

    /// Detener la emisión mientras se pide la configuración no deja nada en marcha.
    #[test]
    fn stop_while_preparing() {
        let config = Config::default();
        let (engine, _preview) = Engine::new(&config);
        let mut dest = Destination::new(Platform::Twitch);
        dest.key = "k".into();
        *engine.inner.stream_started.lock() = Some(Instant::now());
        *engine.inner.enhanced.pending.lock() = Some(dest.id);
        let generation = engine.inner.enhanced.generation.load(Ordering::Acquire);
        assert!(engine.stats().dests.iter().any(|d| d.id == dest.id && d.state == Some(DestState::Connecting)));
        engine.stop_stream();
        engine.install_enhanced(&dest, &config, Err(anyhow::anyhow!("tarde")), generation);
        assert!(engine.inner.session.lock().is_none());
        assert!(engine.stats().dests.is_empty());
        engine.shutdown();
    }

    /// En modo prueba, Twitch recibe la clave con `bandwidthtest=true`.
    #[test]
    fn test_mode_key_reaches_server() {
        let mut config = Config::default();
        config.audio.mic_enabled = false;
        config.audio.system_enabled = false;
        let (port, rx) = fake_server();
        let twitch = config.destinations.iter_mut().find(|d| d.platform == Platform::Twitch).unwrap();
        twitch.server = format!("rtmp://127.0.0.1:{port}/app");
        twitch.key = "live_test".into();
        twitch.enabled = true;
        twitch.bandwidth_test = true;
        for d in config.destinations.iter_mut().filter(|d| d.platform != Platform::Twitch) {
            d.enabled = false;
        }
        let (engine, _preview) = Engine::new(&config);
        engine.start_stream(&config).unwrap();
        let publish = rx.recv_timeout(Duration::from_secs(10)).expect("publish");
        assert_eq!(String::from_utf8(publish.payload).unwrap(), "live_test?bandwidthtest=true");
        engine.stop_stream();
        engine.shutdown();
    }
}
