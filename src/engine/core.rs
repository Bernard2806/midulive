//! Núcleo del motor: hilo de composición, sesiones de codificación y salidas.
//!
//! Hay hasta dos lienzos: el principal y, opcionalmente, uno vertical con sus
//! propias posiciones de fuentes. Cada lienzo que se emite (o se graba) tiene
//! su codificador y su reparto a destinos; el audio se codifica una sola vez y
//! va a todos.

use super::audio::Mixer;
use super::capture::{CaptureKey, FrameSlot, MaskedSlot};
use super::compositor::{Compositor, SourceFrame, Target};
use super::enhanced::EnhancedState;
use super::flv::{self, MediaPacket, StreamInfo};
use super::gpu::{EncoderStatus, GpuSampler, GpuStats, Renderer};
use super::media::VideoControl;
use super::output::{BroadcastOptions, Broadcaster, DestState, DestStatus, Headers};
use super::recorder::Recorder;
use super::segment::Segmenter;
use super::sys::PixelBuffer;
use super::video_encoder::{VideoEncoder, VideoEncoderConfig};
use crate::config::{
    AudioSettings, Canvas, Config, CountdownState, Destination, EncoderKind, Scene, Source, SourceKind, TransitionKind,
    TransitionSettings, VideoSettings,
};
use anyhow::{Result, bail};
use parking_lot::{Mutex, RwLock};
use std::any::Any;
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};

mod enhanced_session;

/// Recibe los paquetes codificados de un lienzo y los reparte a directo y grabación.
#[derive(Default)]
struct Hub {
    headers: Mutex<Headers>,
    broadcaster: RwLock<Option<Broadcaster>>,
    recorder: RwLock<Option<Recorder>>,
}

impl Hub {
    fn push(&self, pkt: MediaPacket) {
        if pkt.header {
            self.headers.lock().update(&pkt);
        }
        if let Some(b) = self.broadcaster.read().as_ref() {
            b.push(&pkt);
        }
        if let Some(r) = self.recorder.read().as_ref() {
            r.push(&pkt);
        }
    }

    fn idle(&self) -> bool {
        self.broadcaster.read().is_none() && self.recorder.read().is_none()
    }
}

/// Reparte el audio (codificado una vez) a los lienzos que están en marcha.
#[derive(Default)]
struct AudioFanout {
    hubs: RwLock<Vec<Arc<Hub>>>,
    /// Cabecera AAC: la necesita cualquier lienzo que arranque más tarde.
    header: Mutex<Option<MediaPacket>>,
}

impl AudioFanout {
    fn push(&self, pkt: MediaPacket) {
        if pkt.header {
            *self.header.lock() = Some(pkt.clone());
        }
        for hub in self.hubs.read().iter() {
            hub.push(pkt.clone());
        }
    }

    fn add(&self, hub: &Arc<Hub>) {
        let mut hubs = self.hubs.write();
        if let Some(header) = self.header.lock().clone() {
            hub.push(header);
        }
        hubs.push(hub.clone());
    }

    fn remove(&self, hub: &Arc<Hub>) {
        self.hubs.write().retain(|h| !Arc::ptr_eq(h, hub));
    }
}

/// Codificador y reparto de un lienzo.
struct Pipeline {
    encoder: Arc<VideoEncoder>,
    kind: EncoderKind,
    hub: Arc<Hub>,
    info: SessionInfo,
    /// Bitrate dinámico (`None` si está desactivado).
    governor: Option<Mutex<Governor>>,
}

struct Session {
    /// Por lienzo: [principal, vertical].
    pipelines: [Option<Pipeline>; 2],
    /// Twitch Enhanced Broadcasting: sus calidades y su conexión.
    enhanced: Option<enhanced_session::Enhanced>,
    audio: Arc<AudioFanout>,
    started: Instant,
}

fn ix(canvas: Canvas) -> usize {
    match canvas {
        Canvas::Main => 0,
        Canvas::Vertical => 1,
    }
}

#[derive(Clone)]
struct SessionInfo {
    width: u32,
    height: u32,
    fps: u32,
    video_kbps: u32,
    audio_kbps: u32,
    hevc: bool,
}

impl SessionInfo {
    fn stream_info(&self) -> StreamInfo {
        StreamInfo {
            width: self.width,
            height: self.height,
            fps: self.fps,
            video_kbps: self.video_kbps,
            audio_kbps: self.audio_kbps,
            hevc: self.hevc,
        }
    }
}

struct CaptureEntry {
    slot: Arc<FrameSlot>,
    /// Sólo en vídeos: silencio y bucle, que se ajustan sin reiniciar.
    video: Option<Arc<VideoControl>>,
    /// Sólo mientras alguna fuente visible de esta captura quita el fondo.
    segmenter: Option<Segmenter>,
    _session: Box<dyn Any + Send>,
}

/// Cambio de escena en curso.
struct Transition {
    from: Arc<Scene>,
    start: Instant,
    duration: Duration,
    kind: TransitionKind,
}

#[derive(Clone, Debug, Default)]
pub struct DestStats {
    pub id: u64,
    pub state: Option<DestState>,
    pub kbps: u32,
    pub dropped_frames: u64,
    /// Fotogramas de vídeo que llegaron a este destino (enviados + descartados).
    pub total_frames: u64,
}

#[derive(Clone, Copy, Debug, Default)]
pub struct Levels {
    pub mic: (f32, f32),
    pub system: (f32, f32),
    pub master: (f32, f32),
    pub mic_live: bool,
    pub system_live: bool,
}

/// Bitrate de vídeo de un lienzo en marcha: el configurado y el que usa ahora
/// (menor si el bitrate dinámico lo ha bajado por congestión).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CanvasBitrate {
    pub canvas: Canvas,
    pub current: u32,
    pub target: u32,
}

#[derive(Clone, Debug, Default)]
pub struct Stats {
    pub render_fps: f32,
    pub streaming: bool,
    pub recording: bool,
    pub stream_secs: u64,
    pub record_secs: u64,
    pub frames_encoded: u64,
    pub frames_lagged: u64,
    /// Frames que el codificador no pudo procesar.
    pub frames_failed: u64,
    pub total_kbps: u32,
    pub dests: Vec<DestStats>,
    pub bitrates: Vec<CanvasBitrate>,
    pub record_bytes: u64,
    pub record_error: Option<String>,
    pub cpu_percent: f32,
    pub mem_mb: f32,
    pub gpu: GpuStats,
    /// Codificadores activos (uno por lienzo que emite o graba, más las
    /// calidades de Twitch Enhanced Broadcasting).
    pub encoders: Vec<EncoderStatus>,
    /// Twitch Enhanced Broadcasting en la emisión en curso.
    pub enhanced: Option<EnhancedState>,
}

/// Estado de la imagen de una fuente antes de emitir.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FrameHealth {
    /// Todavía no ha llegado ningún frame (permiso denegado, dispositivo ocupado…).
    Missing,
    /// La imagen es negra.
    Black,
    Ok,
}

struct Inner {
    scene: Mutex<Arc<Scene>>,
    scene_version: AtomicU64,
    video: Mutex<VideoSettings>,
    /// Tamaño del lienzo vertical (`None`: desactivado).
    vertical: Mutex<Option<(u32, u32)>>,
    transition: Mutex<TransitionSettings>,
    active_transition: Mutex<Option<Transition>>,
    /// Lienzos que muestra el preview (por índice de lienzo).
    preview_canvases: Mutex<[bool; 2]>,
    /// Alguien usa los frames (preview visible, emisión o grabación).
    consuming: Arc<AtomicBool>,
    captures: Mutex<HashMap<CaptureKey, CaptureEntry>>,
    audio_sessions: Mutex<AudioSessions>,
    /// Último preview de cada lienzo.
    preview: Mutex<[Option<PixelBuffer>; 2]>,
    /// Tamaño en pantalla del preview de cada lienzo.
    preview_size: Mutex<[(u32, u32); 2]>,
    /// Mensaje del chat que muestran las fuentes «Mensaje del chat».
    chat_highlight: Mutex<Option<crate::config::ChatHighlight>>,
    /// Última vez (ns) que la UI pintó el preview; si deja de pintarse (ventana
    /// oculta, pantalla bloqueada) el motor deja de renderizarlo.
    preview_seen_ns: AtomicU64,
    preview_tx: async_channel::Sender<()>,
    native_sizes: Mutex<HashMap<u64, (f32, f32)>>,
    mixer: Arc<Mixer>,
    session: Mutex<Option<Session>>,
    stream_started: Mutex<Option<Instant>>,
    record_started: Mutex<Option<Instant>>,
    last_record_path: Mutex<Option<PathBuf>>,
    render_fps_x100: AtomicU32,
    frames_lagged: AtomicU64,
    running: AtomicBool,
    cpu: Mutex<CpuSampler>,
    gpu: Mutex<GpuSampler>,
    /// Con qué compone el compositor (lo actualiza su hilo).
    renderer: Mutex<Renderer>,
    enhanced: enhanced_session::Shared,
}

#[derive(Default)]
struct AudioSessions {
    mic: Option<(Option<String>, Box<dyn Any + Send>)>,
    system: Option<Box<dyn Any + Send>>,
}

#[derive(Clone)]
pub struct Engine {
    inner: Arc<Inner>,
}

/// ¿Se ve la fuente en algún lienzo activo?
fn shown(source: &Source, vertical: bool) -> bool {
    source.visible || (vertical && source.layout(Canvas::Vertical).visible)
}

impl Inner {
    /// Arranca las capturas que necesitan la escena (y la saliente, durante una
    /// transición) y suelta las demás. Lo mismo con la segmentación de personas.
    fn sync_captures(&self) {
        let scene = self.scene.lock().clone();
        let from = self.active_transition.lock().as_ref().map(|t| t.from.clone());
        let video = self.video.lock().clone();
        let vertical = self.vertical.lock().is_some();
        let sources: Vec<&Source> = scene
            .sources
            .iter()
            .chain(from.iter().flat_map(|s| s.sources.iter()))
            .filter(|s| shown(s, vertical))
            .collect();
        let needed: Vec<CaptureKey> = sources.iter().filter_map(|s| CaptureKey::for_source(&s.kind)).collect();
        // Captura → calidad del recorte (rápida sólo si todas sus fuentes la piden).
        let mut segmented: HashMap<CaptureKey, bool> = HashMap::new();
        for source in sources.iter().filter(|s| s.effects.remove_background && s.kind.supports_background_removal()) {
            if let Some(key) = CaptureKey::for_source(&source.kind) {
                let fast = segmented.entry(key).or_insert(true);
                *fast &= source.effects.fast_cutout;
            }
        }
        let mut captures = self.captures.lock();
        let unused: Vec<CaptureKey> = captures.keys().filter(|key| !needed.contains(key)).cloned().collect();
        let removed: Vec<CaptureEntry> = unused.iter().filter_map(|key| captures.remove(key)).collect();
        if !removed.is_empty() {
            // Cerrar una cámara o una captura puede tardar: nunca en el hilo de
            // composición (al acabar una transición) ni en el de la interfaz.
            std::thread::spawn(move || drop(removed));
        }
        for key in needed {
            if captures.contains_key(&key) {
                continue;
            }
            let slot = Arc::new(FrameSlot::default());
            let control = matches!(key, CaptureKey::Video(_)).then(|| {
                let control = Arc::new(VideoControl::default());
                self.mixer.add_input(&control.audio);
                control
            });
            let session = super::start_capture(&key, slot.clone(), &video, control.clone(), &self.consuming);
            captures.insert(key, CaptureEntry { slot, video: control, segmenter: None, _session: session });
        }
        for (key, entry) in captures.iter_mut() {
            let wanted = segmented.get(key).copied();
            if entry.segmenter.as_ref().map(|s| s.fast) != wanted {
                entry.segmenter = wanted.map(|fast| Segmenter::start(entry.slot.clone(), fast, self.consuming.clone()));
            }
        }
        // Varias fuentes pueden compartir un vídeo: suena si alguna no está
        // silenciada y se repite si alguna lo pide.
        for (key, entry) in captures.iter() {
            let (CaptureKey::Video(path), Some(control)) = (key, &entry.video) else { continue };
            let (mut muted, mut looping) = (true, false);
            for source in &sources {
                if let SourceKind::Video { path: p, looping: l, muted: m } = &source.kind
                    && p == path
                {
                    muted &= *m;
                    looping |= *l;
                }
            }
            control.audio.set_muted(muted);
            control.looping.store(looping, Ordering::Relaxed);
        }
    }

    /// Progreso de la transición en curso. Si acaba de terminar, la quita y
    /// devuelve `ended = true`.
    fn transition_progress(&self) -> (Option<(Arc<Scene>, f32, TransitionKind)>, bool) {
        let mut active = self.active_transition.lock();
        let Some(transition) = active.as_ref() else { return (None, false) };
        let t = transition.start.elapsed().as_secs_f32() / transition.duration.as_secs_f32().max(0.001);
        if t >= 1.0 {
            *active = None;
            return (None, true);
        }
        (Some((transition.from.clone(), t, transition.kind)), false)
    }
}

impl Engine {
    /// Crea el motor y arranca el hilo de composición. Devuelve también el canal
    /// que avisa a la UI de que hay un frame de preview nuevo.
    pub fn new(config: &Config) -> (Self, async_channel::Receiver<()>) {
        let (preview_tx, preview_rx) = async_channel::bounded(1);
        let vertical = config.vertical.enabled.then_some((config.vertical.width, config.vertical.height));
        let inner = Arc::new(Inner {
            scene: Mutex::new(Arc::new(config.active_scene().clone())),
            scene_version: AtomicU64::new(1),
            video: Mutex::new(config.video.clone()),
            vertical: Mutex::new(vertical),
            transition: Mutex::new(config.transition),
            active_transition: Mutex::new(None),
            preview_canvases: Mutex::new([true, false]),
            consuming: Arc::new(AtomicBool::new(true)),
            captures: Mutex::new(HashMap::new()),
            audio_sessions: Mutex::new(AudioSessions::default()),
            preview: Mutex::new([None, None]),
            preview_size: Mutex::new([(960, 540), (540, 960)]),
            chat_highlight: Mutex::new(None),
            preview_seen_ns: AtomicU64::new(super::sys::now_ns()),
            preview_tx,
            native_sizes: Mutex::new(HashMap::new()),
            mixer: Mixer::start(),
            session: Mutex::new(None),
            stream_started: Mutex::new(None),
            record_started: Mutex::new(None),
            last_record_path: Mutex::new(None),
            render_fps_x100: AtomicU32::new(0),
            frames_lagged: AtomicU64::new(0),
            running: AtomicBool::new(true),
            cpu: Mutex::new(CpuSampler::default()),
            gpu: Mutex::new(GpuSampler::default()),
            renderer: Mutex::new(Renderer::Pending),
            enhanced: enhanced_session::Shared::default(),
        });
        let weak = Arc::downgrade(&inner);
        std::thread::Builder::new()
            .name("midulive-compositor".into())
            .spawn(move || compositor_loop(weak))
            .expect("spawn compositor thread");
        let engine = Self { inner };
        engine.inner.sync_captures();
        engine.apply_audio(&config.audio);
        (engine, preview_rx)
    }

    pub fn mixer(&self) -> &Arc<Mixer> {
        &self.inner.mixer
    }

    // ----- escena y captura -----

    /// Muestra (o quita) un mensaje del chat en las fuentes «Mensaje del chat».
    pub fn set_chat_highlight(&self, chat: Option<crate::config::ChatHighlight>) {
        *self.inner.chat_highlight.lock() = chat;
        self.inner.scene_version.fetch_add(1, Ordering::Release);
    }

    /// Cambia la escena. Si es otra escena (no una edición de la misma), el
    /// cambio se hace con la transición configurada.
    pub fn set_scene(&self, scene: &Scene) {
        let next = Arc::new(scene.clone());
        {
            let mut current = self.inner.scene.lock();
            if current.id != next.id {
                let settings = *self.inner.transition.lock();
                let duration = settings.duration();
                *self.inner.active_transition.lock() = (!duration.is_zero()).then(|| Transition {
                    from: current.clone(),
                    start: Instant::now(),
                    duration,
                    kind: settings.kind,
                });
            }
            *current = next;
        }
        self.inner.scene_version.fetch_add(1, Ordering::Release);
        self.inner.sync_captures();
    }

    pub fn set_transition(&self, transition: TransitionSettings) {
        *self.inner.transition.lock() = transition;
    }

    /// ¿Hay una transición en curso? (Para pruebas e interfaz.)
    pub fn in_transition(&self) -> bool {
        self.inner.active_transition.lock().is_some()
    }

    /// Cambia resolución/fps. Se ignora el tamaño mientras hay una sesión activa.
    pub fn set_video(&self, video: &VideoSettings) {
        let live = self.inner.session.lock().is_some();
        let mut current = self.inner.video.lock();
        let mut next = video.clone();
        if live {
            next.width = current.width;
            next.height = current.height;
            next.fps = current.fps;
        }
        let restart_captures = (current.width, current.height, current.fps) != (next.width, next.height, next.fps);
        *current = next;
        drop(current);
        self.inner.scene_version.fetch_add(1, Ordering::Release);
        if restart_captures {
            self.inner.captures.lock().clear();
            self.inner.sync_captures();
        }
    }

    /// Activa (con su tamaño) o desactiva el lienzo vertical. Mientras se emite
    /// en vertical, el tamaño no cambia.
    pub fn set_vertical(&self, size: Option<(u32, u32)>) {
        let vertical_live = self.inner.session.lock().as_ref().is_some_and(|s| s.pipelines[1].is_some());
        if vertical_live {
            return;
        }
        let mut current = self.inner.vertical.lock();
        if *current != size {
            *current = size;
            drop(current);
            self.inner.scene_version.fetch_add(1, Ordering::Release);
            self.inner.sync_captures();
        }
    }

    /// Lienzos que se ven en el preview (al menos uno; sin ninguno, el principal).
    pub fn set_preview_canvases(&self, canvases: &[Canvas]) {
        let mut wanted = [false; 2];
        for canvas in canvases {
            wanted[ix(*canvas)] = true;
        }
        if wanted == [false; 2] {
            wanted[ix(Canvas::Main)] = true;
        }
        let mut current = self.inner.preview_canvases.lock();
        if *current != wanted {
            *current = wanted;
            self.inner.scene_version.fetch_add(1, Ordering::Release);
        }
    }

    /// Cierra y vuelve a abrir la captura de una fuente (recargar una página).
    pub fn restart_capture(&self, kind: &SourceKind) {
        if let Some(key) = CaptureKey::for_source(kind) {
            let removed = self.inner.captures.lock().remove(&key);
            drop(removed);
            self.inner.sync_captures();
        }
    }

    pub fn apply_audio(&self, audio: &AudioSettings) {
        let mixer = &self.inner.mixer;
        mixer.mic.set_volume(audio.mic_volume);
        mixer.mic.set_muted(audio.mic_muted);
        mixer.system.set_volume(audio.system_volume);
        mixer.system.set_muted(audio.system_muted);
        let mut sessions = self.inner.audio_sessions.lock();
        // Micrófono
        let want_mic = audio.mic_enabled.then(|| audio.mic_device.clone());
        let have_mic = sessions.mic.as_ref().map(|(device, _)| device.clone());
        if want_mic != have_mic {
            sessions.mic = None;
            mixer.mic.clear();
            if let Some(device) = want_mic {
                if let Some(session) = super::start_mic(device.as_deref(), mixer.mic.clone()) {
                    sessions.mic = Some((device, session));
                }
            }
        }
        // Audio del sistema
        if audio.system_enabled != sessions.system.is_some() {
            sessions.system = None;
            mixer.system.clear();
            if audio.system_enabled {
                sessions.system = super::start_system_audio(mixer.system.clone());
            }
        }
    }

    /// Reabre el micrófono cuando su dispositivo deja de ser el adecuado (ver
    /// `AvCapture::needs_restart`): así sigue al micro elegido cuando se enchufa
    /// y vuelve al predeterminado si se desenchufa. Barato; llamar ~1 vez por segundo.
    pub fn check_audio_devices(&self) {
        let mixer = &self.inner.mixer;
        let mut sessions = self.inner.audio_sessions.lock();
        let Some((device, session)) = sessions.mic.as_ref() else { return };
        if !session.downcast_ref::<super::devices::AvCapture>().is_some_and(|c| c.needs_restart()) {
            return;
        }
        let device = device.clone();
        log::info!("Reabriendo el micrófono ({})", device.as_deref().unwrap_or("predeterminado del sistema"));
        sessions.mic = None;
        mixer.mic.clear();
        if let Some(session) = super::start_mic(device.as_deref(), mixer.mic.clone()) {
            sessions.mic = Some((device, session));
        }
    }

    /// Cómo está la imagen de cada fuente con captura de `scene` que se ve
    /// (para avisar antes de emitir).
    pub fn frame_health(&self, scene: &Scene) -> Vec<(u64, FrameHealth)> {
        let vertical = self.inner.vertical.lock().is_some();
        let captures = self.inner.captures.lock();
        scene
            .sources
            .iter()
            .filter(|s| shown(s, vertical))
            .filter_map(|source| {
                let key = CaptureKey::for_source(&source.kind)?;
                let health = match captures.get(&key).and_then(|entry| entry.slot.get()) {
                    None => FrameHealth::Missing,
                    // Una página puede ser transparente a propósito.
                    Some(_) if matches!(source.kind, SourceKind::Browser(_)) => FrameHealth::Ok,
                    Some(frame) if super::sys::is_black(&frame) => FrameHealth::Black,
                    Some(_) => FrameHealth::Ok,
                };
                Some((source.id, health))
            })
            .collect()
    }

    // ----- preview -----

    pub fn preview_frame(&self, canvas: Canvas) -> Option<PixelBuffer> {
        self.inner.preview.lock()[ix(canvas)].clone()
    }

    pub fn set_preview_size(&self, canvas: Canvas, width: u32, height: u32) {
        let size = (width.clamp(64, 3840), height.clamp(64, 3840));
        let mut current = self.inner.preview_size.lock();
        if current[ix(canvas)] != size {
            current[ix(canvas)] = size;
            self.inner.scene_version.fetch_add(1, Ordering::Release);
        }
    }

    /// La UI lo llama cada vez que dibuja el preview.
    pub fn preview_seen(&self) {
        self.inner.preview_seen_ns.store(super::sys::now_ns(), Ordering::Relaxed);
    }

    /// ¿Se está pintando el preview (ventana visible)?
    pub fn preview_visible(&self) -> bool {
        super::sys::now_ns().saturating_sub(self.inner.preview_seen_ns.load(Ordering::Relaxed)) < PREVIEW_STALE_NS
    }

    pub fn native_size(&self, source_id: u64) -> Option<(f32, f32)> {
        self.inner.native_sizes.lock().get(&source_id).copied()
    }

    // ----- sesión -----

    /// La sesión de codificación (audio incluido), creándola si hace falta.
    fn ensure_session<'a>(&self, guard: &'a mut Option<Session>, config: &Config) -> Result<&'a mut Session> {
        if guard.is_none() {
            let audio = Arc::new(AudioFanout::default());
            let sink = audio.clone();
            self.inner.mixer.start_encoding(config.output.audio_bitrate_kbps, Box::new(move |pkt| sink.push(pkt)))?;
            *guard = Some(Session { pipelines: [None, None], enhanced: None, audio, started: Instant::now() });
        }
        Ok(guard.as_mut().expect("sesión creada"))
    }

    /// Codificador y reparto del lienzo `canvas`, creándolos si hace falta.
    fn ensure_pipeline(&self, canvas: Canvas, config: &Config) -> Result<Arc<Hub>> {
        let mut guard = self.inner.session.lock();
        let session = self.ensure_session(&mut guard, config)?;
        if let Some(pipeline) = &session.pipelines[ix(canvas)] {
            return Ok(pipeline.hub.clone());
        }
        let video = self.inner.video.lock().clone();
        let out = &config.output;
        let (width, height) = match canvas {
            Canvas::Main => (video.width, video.height),
            Canvas::Vertical => {
                let size = (config.vertical.width, config.vertical.height);
                *self.inner.vertical.lock() = Some(size);
                size
            }
        };
        // Las plataformas verticales no aceptan HEVC: el vertical va siempre en H.264.
        let kind = match canvas {
            Canvas::Vertical if out.encoder.is_hevc() => EncoderKind::H264Hardware,
            _ => out.encoder,
        };
        let video_kbps = config.canvas_bitrate(canvas);
        let info = SessionInfo {
            width,
            height,
            fps: video.fps,
            video_kbps,
            audio_kbps: out.audio_bitrate_kbps,
            hevc: kind.is_hevc(),
        };
        let hub = Arc::new(Hub::default());
        hub.push(flv::metadata_packet(&info.stream_info()));
        let encoder_cfg = VideoEncoderConfig {
            width,
            height,
            fps: video.fps,
            bitrate_kbps: video_kbps,
            keyframe_sec: out.keyframe_interval_sec,
            kind,
            profile: out.profile,
            rate_control: out.rate_control,
        };
        let sink_hub = hub.clone();
        let encoder = match VideoEncoder::new(&encoder_cfg, Box::new(move |pkt| sink_hub.push(pkt))) {
            Ok(encoder) => Arc::new(encoder),
            Err(e) => {
                if session.is_empty() {
                    self.inner.mixer.stop_encoding();
                    *guard = None;
                }
                return Err(e);
            }
        };
        session.audio.add(&hub);
        let governor = out.dynamic_bitrate.then(|| Mutex::new(Governor::new(video_kbps)));
        session.pipelines[ix(canvas)] = Some(Pipeline { encoder, kind, hub: hub.clone(), info, governor });
        // Fuerza recomposición a resolución completa en el siguiente tick.
        self.inner.scene_version.fetch_add(1, Ordering::Release);
        Ok(hub)
    }

    /// Suelta los lienzos que ya no emiten ni graban (y la sesión si no queda ninguno).
    fn end_idle_pipelines(&self) {
        let mut guard = self.inner.session.lock();
        let Some(session) = guard.as_mut() else { return };
        for slot in session.pipelines.iter_mut() {
            if slot.as_ref().is_some_and(|p| p.hub.idle()) {
                if let Some(pipeline) = slot.take() {
                    session.audio.remove(&pipeline.hub);
                }
            }
        }
        if session.is_empty() {
            self.inner.mixer.stop_encoding();
            *guard = None;
        }
        self.inner.scene_version.fetch_add(1, Ordering::Release);
    }

    fn keyframe_requester(&self, canvas: Canvas) -> Arc<dyn Fn() + Send + Sync> {
        let weak: Weak<Inner> = Arc::downgrade(&self.inner);
        Arc::new(move || {
            if let Some(inner) = weak.upgrade() {
                if let Some(pipeline) = inner.session.lock().as_ref().and_then(|s| s.pipelines[ix(canvas)].as_ref()) {
                    pipeline.encoder.request_keyframe();
                }
            }
        })
    }

    fn hub(&self, canvas: Canvas) -> Option<Arc<Hub>> {
        self.inner.session.lock().as_ref().and_then(|s| s.pipelines[ix(canvas)].as_ref()).map(|p| p.hub.clone())
    }

    pub fn is_streaming(&self) -> bool {
        self.inner.stream_started.lock().is_some()
    }

    pub fn is_recording(&self) -> bool {
        self.inner.record_started.lock().is_some()
    }

    pub fn start_stream(&self, config: &Config) -> Result<()> {
        if self.is_streaming() {
            return Ok(());
        }
        let destinations: Vec<_> =
            config.destinations.iter().filter(|d| d.enabled && d.is_configured()).map(Destination::for_stream).collect();
        if destinations.is_empty() {
            bail!("No hay destinos activos con servidor y clave. Configúralos en Ajustes → Emisión.");
        }
        // Twitch con Enhanced Broadcasting va por su cuenta (su servidor lo da Twitch).
        let (enhanced, destinations): (Vec<_>, Vec<_>) =
            destinations.into_iter().partition(|d| d.uses_enhanced(config));
        for dest in &destinations {
            super::rtmp::parse_url(&dest.server).map_err(|e| anyhow::anyhow!("{}: {e}", dest.name))?;
        }
        let groups: Vec<(Canvas, Vec<_>)> = Canvas::ALL
            .into_iter()
            .map(|canvas| (canvas, destinations.iter().filter(|d| config.dest_canvas(d) == canvas).cloned().collect::<Vec<_>>()))
            .filter(|(_, dests)| !dests.is_empty())
            .collect();
        let mut hubs = Vec::with_capacity(groups.len());
        for (canvas, _) in &groups {
            match self.ensure_pipeline(*canvas, config) {
                Ok(hub) => hubs.push(hub),
                Err(e) => {
                    self.end_idle_pipelines();
                    return Err(e);
                }
            }
        }
        for ((canvas, dests), hub) in groups.iter().zip(hubs) {
            let headers = hub.headers.lock().clone();
            let broadcaster =
                Broadcaster::start(dests, self.broadcast_options(*canvas, config), headers, self.keyframe_requester(*canvas));
            *hub.broadcaster.write() = Some(broadcaster);
        }
        *self.inner.stream_started.lock() = Some(Instant::now());
        if let Some(dest) = enhanced.first() {
            self.start_enhanced(dest, config);
        }
        Ok(())
    }

    fn broadcast_options(&self, canvas: Canvas, config: &Config) -> BroadcastOptions {
        let hevc = self
            .inner
            .session
            .lock()
            .as_ref()
            .and_then(|s| s.pipelines[ix(canvas)].as_ref())
            .is_some_and(|p| p.info.hevc);
        BroadcastOptions {
            hevc,
            auto_reconnect: config.output.auto_reconnect,
            max_reconnect_attempts: config.output.max_reconnect_attempts,
        }
    }

    /// Suma un destino a la emisión en curso. Si es el primero de su lienzo,
    /// arranca el codificador de ese lienzo.
    pub fn add_destination(&self, dest: &Destination, config: &Config) -> Result<()> {
        if !self.is_streaming() {
            return Ok(());
        }
        if !dest.is_configured() {
            bail!("{}: falta el servidor o la clave", dest.name);
        }
        let dest = &dest.for_stream();
        if dest.uses_enhanced(config) {
            self.start_enhanced(dest, config);
            return Ok(());
        }
        self.add_regular_destination(dest, config)
    }

    /// Como [`Self::add_destination`], sin Enhanced Broadcasting.
    fn add_regular_destination(&self, dest: &Destination, config: &Config) -> Result<()> {
        if !self.is_streaming() {
            return Ok(());
        }
        super::rtmp::parse_url(&dest.server).map_err(|e| anyhow::anyhow!("{}: {e}", dest.name))?;
        let canvas = config.dest_canvas(dest);
        let hub = self.ensure_pipeline(canvas, config)?;
        let options = self.broadcast_options(canvas, config);
        let requester = self.keyframe_requester(canvas);
        let mut broadcaster = hub.broadcaster.write();
        match broadcaster.as_mut() {
            Some(b) => b.add(dest),
            None => {
                let headers = hub.headers.lock().clone();
                *broadcaster = Some(Broadcaster::start(std::slice::from_ref(dest), options, headers, requester));
            }
        }
        Ok(())
    }

    /// Quita un destino de la emisión en curso. Si su lienzo se queda sin
    /// destinos (y no se graba), se para su codificador.
    pub fn remove_destination(&self, id: u64) {
        if self.remove_enhanced(id) {
            self.end_idle_pipelines();
            return;
        }
        let mut emptied = false;
        for canvas in Canvas::ALL {
            let Some(hub) = self.hub(canvas) else { continue };
            let mut slot = hub.broadcaster.write();
            if let Some(b) = slot.as_mut()
                && b.remove(id)
                && b.is_empty()
            {
                slot.take();
                emptied = true;
            }
        }
        if emptied {
            self.end_idle_pipelines();
        }
    }

    pub fn stop_stream(&self) {
        self.inner.enhanced.reset();
        if let Some(session) = self.inner.session.lock().as_mut() {
            session.stop_enhanced();
        }
        for canvas in Canvas::ALL {
            if let Some(hub) = self.hub(canvas)
                && let Some(b) = hub.broadcaster.write().take()
            {
                b.stop();
            }
        }
        *self.inner.stream_started.lock() = None;
        self.end_idle_pipelines();
    }

    /// Graba el lienzo principal.
    pub fn start_record(&self, config: &Config) -> Result<PathBuf> {
        if let Some(path) = self.inner.last_record_path.lock().clone().filter(|_| self.is_recording()) {
            return Ok(path);
        }
        let hub = self.ensure_pipeline(Canvas::Main, config)?;
        let info = self.inner.session.lock().as_ref().and_then(|s| s.pipelines[0].as_ref()).map(|p| p.info.stream_info());
        let Some(info) = info else { bail!("No hay sesión de codificación") };
        let headers = hub.headers.lock().clone();
        let requester = self.keyframe_requester(Canvas::Main);
        let result =
            Recorder::start(&config.output.record_dir, config.output.record_format, info, headers, || {});
        match result {
            Ok(recorder) => {
                let path = recorder.path.clone();
                *hub.recorder.write() = Some(recorder);
                requester();
                *self.inner.record_started.lock() = Some(Instant::now());
                *self.inner.last_record_path.lock() = Some(path.clone());
                Ok(path)
            }
            Err(e) => {
                self.end_idle_pipelines();
                Err(e)
            }
        }
    }

    pub fn stop_record(&self) -> Option<PathBuf> {
        let mut path = None;
        if let Some(hub) = self.hub(Canvas::Main)
            && let Some(r) = hub.recorder.write().take()
        {
            path = Some(r.path.clone());
            r.stop();
        }
        *self.inner.record_started.lock() = None;
        self.end_idle_pipelines();
        path
    }

    /// Picos de audio desde la última lectura (para los vúmetros).
    pub fn levels(&self) -> Levels {
        let mixer = &self.inner.mixer;
        Levels {
            mic: mixer.mic.take_peak(),
            system: mixer.system.take_peak(),
            master: mixer.take_master_peak(),
            mic_live: mixer.mic.is_live(),
            system_live: mixer.system.is_live(),
        }
    }

    pub fn stats(&self) -> Stats {
        let inner = &self.inner;
        // Cada lock en su propia sentencia: los temporales de un literal de struct
        // viven hasta el final de la expresión y se bloquearían entre sí.
        let stream_started = *inner.stream_started.lock();
        let record_started = *inner.record_started.lock();
        let mut stats = Stats {
            render_fps: inner.render_fps_x100.load(Ordering::Relaxed) as f32 / 100.0,
            frames_lagged: inner.frames_lagged.load(Ordering::Relaxed),
            stream_secs: stream_started.map(|t| t.elapsed().as_secs()).unwrap_or(0),
            record_secs: record_started.map(|t| t.elapsed().as_secs()).unwrap_or(0),
            streaming: stream_started.is_some(),
            recording: record_started.is_some(),
            ..Stats::default()
        };
        let session = inner.session.lock();
        self.enhanced_stats(session.as_ref(), &mut stats);
        if let Some(session) = session.as_ref() {
            for (canvas, pipeline) in Canvas::ALL.into_iter().zip(&session.pipelines) {
                let Some(pipeline) = pipeline else { continue };
                stats.frames_encoded += pipeline.encoder.frames_encoded();
                stats.frames_failed += pipeline.encoder.frames_failed();
                stats.encoders.push(EncoderStatus {
                    canvas,
                    kind: pipeline.kind,
                    hardware: pipeline.encoder.hardware(),
                    detail: None,
                });
                stats.bitrates.push(CanvasBitrate {
                    canvas,
                    current: pipeline.encoder.bitrate_kbps(),
                    target: pipeline.info.video_kbps,
                });
                if let Some(b) = pipeline.hub.broadcaster.read().as_ref() {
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
                if let Some(r) = pipeline.hub.recorder.read().as_ref() {
                    stats.record_bytes = r.bytes.load(Ordering::Relaxed);
                    stats.record_error = r.error.lock().clone();
                }
            }
        }
        drop(session);
        let (cpu, mem) = inner.cpu.lock().sample();
        stats.cpu_percent = cpu;
        stats.mem_mb = mem;
        let renderer = inner.renderer.lock().clone();
        stats.gpu = inner.gpu.lock().sample(&renderer);
        stats
    }

    pub fn shutdown(&self) {
        self.stop_stream();
        self.stop_record();
        self.inner.running.store(false, Ordering::Relaxed);
        self.inner.mixer.shutdown();
        self.inner.captures.lock().clear();
        *self.inner.audio_sessions.lock() = AudioSessions::default();
    }
}

// =====================================================================
// Bitrate dinámico
// =====================================================================

/// Muestra por segundo de un destino: id, en directo, llenado de la cola y
/// frames descartados acumulados.
type QueueSample = (u64, bool, f32, u64);

/// Ajusta el bitrate de un lienzo según la congestión de sus destinos: baja
/// rápido (un 25 % cada 2 s) cuando alguna cola crece o se descartan frames y
/// sube despacio (un 10 % cada 5 s) tras 10 s de calma, hasta el configurado.
struct Governor {
    target: u32,
    since_change: u32,
    calm: u32,
    dropped: HashMap<u64, u64>,
}

impl Governor {
    fn new(target: u32) -> Self {
        Self { target, since_change: u32::MAX / 2, calm: 0, dropped: HashMap::new() }
    }

    /// Un paso por segundo. Devuelve el bitrate nuevo, si hay que cambiarlo.
    fn step(&mut self, samples: &[QueueSample], current: u32) -> Option<u32> {
        self.since_change = self.since_change.saturating_add(1);
        let (mut congested, mut calm) = (false, true);
        for &(id, live, fill, dropped) in samples {
            let before = self.dropped.insert(id, dropped).unwrap_or(dropped);
            if !live {
                continue;
            }
            congested |= fill > 0.25 || dropped > before;
            calm &= fill <= 0.05;
        }
        let floor = (self.target / 4).max(300).min(self.target);
        if congested {
            self.calm = 0;
            if self.since_change >= 2 && current > floor {
                self.since_change = 0;
                return Some(((current as f32 * 0.75) as u32).max(floor));
            }
            return None;
        }
        self.calm = if calm { self.calm + 1 } else { 0 };
        if current < self.target && self.calm >= 10 && self.since_change >= 5 {
            self.since_change = 0;
            return Some((current + (self.target / 10).max(100)).min(self.target));
        }
        None
    }
}

fn adapt_bitrate(inner: &Inner) {
    let session = inner.session.lock();
    let Some(session) = session.as_ref() else { return };
    enhanced_session::adapt_enhanced(session);
    for pipeline in session.pipelines.iter().flatten() {
        let Some(governor) = &pipeline.governor else { continue };
        let broadcaster = pipeline.hub.broadcaster.read();
        let Some(broadcaster) = broadcaster.as_ref() else { continue };
        let samples: Vec<QueueSample> = broadcaster
            .queue_fill()
            .iter()
            .map(|(status, fill): &(Arc<DestStatus>, f32)| {
                let live = status.state() == DestState::Live;
                (status.id, live, *fill, status.dropped_frames.load(Ordering::Relaxed))
            })
            .collect();
        let current = pipeline.encoder.bitrate_kbps();
        if let Some(kbps) = governor.lock().step(&samples, current)
            && pipeline.encoder.set_bitrate(kbps)
        {
            log::info!("Bitrate dinámico: {current} → {kbps} kbps ({}×{})", pipeline.info.width, pipeline.info.height);
        }
    }
}

// =====================================================================
// Hilo de composición
// =====================================================================

const PREVIEW_STALE_NS: u64 = 1_500_000_000;
const PREVIEW_POKE_NS: u64 = 700_000_000;

/// Suavizado de las transiciones (entra y sale despacio).
fn ease(t: f32) -> f32 {
    let t = t.clamp(0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

/// Escenas ya convertidas al lienzo vertical. Convertir clona la escena entera
/// y, con vídeo o cámara, se recompone en cada frame: se reutiliza mientras la
/// escena no cambie (cada cambio crea un `Arc` nuevo).
#[derive(Default)]
struct VerticalScenes(Vec<(Arc<Scene>, Arc<Scene>)>);

impl VerticalScenes {
    /// La escena tal como se ve en `canvas`.
    fn get(&mut self, scene: &Arc<Scene>, canvas: Canvas) -> Arc<Scene> {
        if canvas == Canvas::Main {
            return scene.clone();
        }
        if let Some((_, vertical)) = self.0.iter().find(|(source, _)| Arc::ptr_eq(source, scene)) {
            return vertical.clone();
        }
        let vertical = Arc::new(scene.for_canvas(canvas));
        // Basta con la escena actual y la saliente de una transición.
        if self.0.len() >= 2 {
            self.0.remove(0);
        }
        self.0.push((scene.clone(), vertical.clone()));
        vertical
    }
}

/// Renderiza una escena o, durante una transición, la mezcla de la saliente
/// (`from`) y la entrante.
fn render_scene(
    comp: &mut Compositor,
    scene: &Scene,
    from: Option<(Arc<Scene>, f32, TransitionKind)>,
    target: Target,
    frame_for: &dyn Fn(&Source) -> Option<SourceFrame>,
) -> Option<PixelBuffer> {
    let Some((from, t, kind)) = from else {
        let layers = comp.compose(scene, frame_for);
        return comp.render(&layers, target);
    };
    match kind {
        TransitionKind::FadeToBlack => {
            // Primera mitad: la saliente se apaga; segunda: la entrante aparece.
            let (shown, opacity) = if t < 0.5 { (&*from, 1.0 - ease(t * 2.0)) } else { (scene, ease(t * 2.0 - 1.0)) };
            let layers = comp.compose(shown, frame_for);
            let buffer = comp.render(&layers, target)?;
            let layer = comp.full_layer(buffer, opacity);
            comp.render(&[layer], target)
        }
        TransitionKind::Fade | TransitionKind::Cut => {
            // Cada escena es opaca (fondo negro): la entrante encima con opacidad t
            // da exactamente el fundido cruzado.
            let layers = comp.compose(&from, frame_for);
            let outgoing = comp.render(&layers, target)?;
            let layers = comp.compose(scene, frame_for);
            let incoming = comp.render(&layers, target)?;
            let layers = [comp.full_layer(outgoing, 1.0), comp.full_layer(incoming, ease(t))];
            comp.render(&layers, target)
        }
    }
}

fn compositor_loop(weak: Weak<Inner>) {
    let mut comps: [Option<Compositor>; 2] = [None, None];
    let mut outputs: [Option<PixelBuffer>; 2] = [None, None];
    let mut next = Instant::now();
    let mut last_version = 0u64;
    let mut last_generations: u64 = u64::MAX;
    let mut was_live = [false; 2];
    let mut was_preview = [true, false];
    let mut last_poke_ns = 0u64;
    let mut fps_window = Instant::now();
    let mut fps_frames = 0u32;
    let mut vertical_scenes = VerticalScenes::default();

    loop {
        let Some(inner) = weak.upgrade() else { break };
        if !inner.running.load(Ordering::Relaxed) {
            break;
        }
        let video = inner.video.lock().clone();
        let vertical = *inner.vertical.lock();
        let (live, started) = {
            let session = inner.session.lock();
            match session.as_ref() {
                Some(s) => (s.canvas_encoders(), Some(s.started)),
                None => ([None, None], None),
            }
        };
        let any_live = live.iter().any(Option::is_some);
        let now_ns = super::sys::now_ns();
        let preview_enabled =
            now_ns.saturating_sub(inner.preview_seen_ns.load(Ordering::Relaxed)) < PREVIEW_STALE_NS;
        if !preview_enabled && now_ns.saturating_sub(last_poke_ns) >= PREVIEW_POKE_NS {
            // Nadie está pintando el preview. Se avisa de vez en cuando: si la ventana
            // vuelve a ser visible, pintará, marcará `preview_seen` y se reanuda.
            last_poke_ns = now_ns;
            let _ = inner.preview_tx.try_send(());
        }
        inner.consuming.store(any_live || preview_enabled, Ordering::Relaxed);

        if !any_live && !preview_enabled {
            // Nada que renderizar: ventana oculta y sin emisión.
            was_preview = [false; 2];
            drop(inner);
            std::thread::sleep(Duration::from_millis(100));
            next = Instant::now();
            continue;
        }

        let fps = if any_live || !video.eco_preview { video.fps } else { video.fps.min(30) }.max(1);
        let interval = Duration::from_nanos(1_000_000_000 / fps as u64);
        let now = Instant::now();
        if next > now {
            drop(inner);
            std::thread::sleep(next - now);
            continue;
        }
        let tick = next;
        let behind = now.saturating_duration_since(next);
        if behind > interval * 2 {
            let skipped = (behind.as_nanos() / interval.as_nanos()) as u32;
            inner.frames_lagged.fetch_add(skipped as u64, Ordering::Relaxed);
            next += interval * skipped;
        }
        next += interval;

        let (transition, transition_ended) = inner.transition_progress();
        if transition_ended {
            // Ya no hacen falta las capturas de la escena saliente.
            inner.sync_captures();
        }
        let scene = inner.scene.lock().clone();
        let version = inner.scene_version.load(Ordering::Acquire);
        let slots: HashMap<CaptureKey, (Arc<FrameSlot>, Option<Arc<MaskedSlot>>)> = inner
            .captures
            .lock()
            .iter()
            .map(|(k, e)| (k.clone(), (e.slot.clone(), e.segmenter.as_ref().map(|s| s.output.clone()))))
            .collect();
        let generations = slots.values().fold(0u64, |acc, (slot, masked)| {
            let acc = acc.wrapping_mul(31).wrapping_add(slot.generation());
            acc.wrapping_mul(31).wrapping_add(masked.as_ref().map_or(0, |m| m.generation()))
        });
        // Las cuentas atrás en marcha cambian de texto cada segundo sin tocar la escena.
        let generations = generations.wrapping_mul(31).wrapping_add(countdown_clock(&scene));
        let generations = match &transition {
            Some((from, _, _)) => generations.wrapping_mul(31).wrapping_add(countdown_clock(from)),
            None => generations,
        };
        // El vertical sólo se puede ver si existe; si no queda ninguno, el principal.
        let mut preview_target = *inner.preview_canvases.lock();
        preview_target[ix(Canvas::Vertical)] &= vertical.is_some() || live[1].is_some();
        if preview_target == [false; 2] {
            preview_target[ix(Canvas::Main)] = true;
        }
        let preview_target = preview_target.map(|wanted| wanted && preview_enabled);
        let is_live = live.each_ref().map(Option::is_some);
        let changed = version != last_version
            || generations != last_generations
            || is_live != was_live
            || preview_target != was_preview
            || transition.is_some()
            || transition_ended;
        was_preview = preview_target;
        last_version = version;
        last_generations = generations;
        was_live = is_live;

        let frame_for = |source: &Source| -> Option<SourceFrame> {
            let (slot, masked) = slots.get(&CaptureKey::for_source(&source.kind)?)?;
            if source.effects.remove_background
                && let Some((frame, mask)) = masked.as_ref().and_then(|m| m.get())
            {
                return Some(SourceFrame { frame, person: Some(mask) });
            }
            slot.get().map(|frame| SourceFrame { frame, person: None })
        };
        let preview_size = *inner.preview_size.lock();
        let chat = inner.chat_highlight.lock().clone();
        let keep: HashSet<u64> = scene
            .sources
            .iter()
            .chain(transition.iter().flat_map(|(from, _, _)| from.sources.iter()))
            .map(|s| s.id)
            .collect();
        let mut new_preview: [Option<PixelBuffer>; 2] = [None, None];

        // Sin este pool, los objetos autoliberados de CoreImage (y con ellos los
        // frames que referencian) se acumularían para siempre en este hilo.
        objc2::rc::autoreleasepool(|_| {
            for canvas in Canvas::ALL {
                let i = ix(canvas);
                let encoder = live[i].clone();
                let wants_preview = preview_target[i];
                if encoder.is_none() && !wants_preview {
                    outputs[i] = None;
                    continue;
                }
                let size = match (&encoder, canvas) {
                    (Some((_, size)), _) => *size,
                    (None, Canvas::Main) => (video.width, video.height),
                    (None, Canvas::Vertical) => match vertical {
                        Some(size) => size,
                        None => continue,
                    },
                };
                if comps[i].is_none() {
                    comps[i] = Compositor::new(size.0, size.1);
                    *inner.renderer.lock() = comps[i].as_ref().map_or(Renderer::Failed, Compositor::renderer);
                }
                let Some(comp) = comps[i].as_mut() else { continue };
                comp.set_canvas(size.0, size.1);
                comp.chat = chat.clone();
                let rerender = changed || (encoder.is_some() && outputs[i].is_none());
                if rerender {
                    comp.retain_sources(&keep);
                    let shown = vertical_scenes.get(&scene, canvas);
                    let from = transition.as_ref().map(|(from, t, kind)| (vertical_scenes.get(from, canvas), *t, *kind));
                    if encoder.is_some() {
                        outputs[i] = render_scene(comp, &shown, from, Target::Program, &frame_for);
                        if wants_preview && let Some(out) = &outputs[i] {
                            // El preview se obtiene reescalando la salida ya renderizada.
                            let (w, h) = preview_size[i];
                            new_preview[i] = comp.render_preview_from_output(out, w, h);
                        }
                    } else {
                        outputs[i] = None;
                        let target = Target::Preview(preview_size[i].0, preview_size[i].1);
                        new_preview[i] = render_scene(comp, &shown, from, target, &frame_for);
                    }
                }
                if let (Some((encoders, _)), Some(out), Some(started)) = (&encoder, &outputs[i], started) {
                    let pts = tick.saturating_duration_since(started).as_millis() as u64;
                    // Cada codificador a su ritmo (p. ej. una calidad a 30 fps de un lienzo a 60).
                    let frame = (pts * fps as u64 + 500) / 1000;
                    for (encoder, divisor) in encoders {
                        let divisor = (*divisor).max(1) as u64;
                        if frame % divisor == 0 {
                            encoder.encode(out, pts, 1000 * divisor / fps as u64);
                        }
                    }
                }
            }
        });

        if changed {
            let mut merged: HashMap<u64, (f32, f32)> = HashMap::new();
            for comp in comps.iter().rev().flatten() {
                merged.extend(comp.native_sizes.iter().map(|(k, v)| (*k, *v)));
            }
            let mut sizes = inner.native_sizes.lock();
            if *sizes != merged {
                *sizes = merged;
            }
        }
        if new_preview.iter().any(Option::is_some) {
            let mut stored = inner.preview.lock();
            for (slot, preview) in stored.iter_mut().zip(new_preview) {
                if preview.is_some() {
                    *slot = preview;
                }
            }
            drop(stored);
            let _ = inner.preview_tx.try_send(());
        }

        fps_frames += 1;
        let elapsed = fps_window.elapsed();
        if elapsed >= Duration::from_secs(1) {
            let fps_now = fps_frames as f32 / elapsed.as_secs_f32();
            inner.render_fps_x100.store((fps_now * 100.0) as u32, Ordering::Relaxed);
            fps_window = Instant::now();
            fps_frames = 0;
            adapt_bitrate(&inner);
        }
    }
}

/// Huella de los segundos que muestran las cuentas atrás en marcha.
fn countdown_clock(scene: &Scene) -> u64 {
    let now = crate::config::now_ms();
    scene.sources.iter().filter(|s| s.visible).fold(0u64, |acc, source| match &source.kind {
        SourceKind::Countdown(c) if matches!(c.state, CountdownState::Running { .. }) => {
            acc.wrapping_mul(31).wrapping_add(source.id ^ c.remaining_secs(now))
        }
        _ => acc,
    })
}

#[cfg(test)]
mod governor_tests {
    use super::Governor;

    #[test]
    fn lowers_on_congestion_and_recovers_slowly() {
        let mut g = Governor::new(6000);
        let calm = [(1, true, 0.0, 0)];
        assert_eq!(g.step(&calm, 6000), None, "sin congestión no cambia");
        // Cola al 50 %: baja un 25 %.
        assert_eq!(g.step(&[(1, true, 0.5, 0)], 6000), Some(4500));
        // Sigue congestionado: espera 2 s entre bajadas.
        assert_eq!(g.step(&[(1, true, 0.5, 0)], 4500), None);
        assert_eq!(g.step(&[(1, true, 0.5, 0)], 4500), Some(3375));
        // Frames descartados también cuentan como congestión.
        g.step(&calm, 3375);
        assert_eq!(g.step(&[(1, true, 0.1, 5)], 3375), Some(2531));
        // Calma: sube 600 kbps (10 %) tras 10 s seguidos y luego cada 5 s.
        let mut current = 2531;
        let mut raises = Vec::new();
        for _ in 0..40 {
            if let Some(next) = g.step(&[(1, true, 0.0, 5)], current) {
                raises.push(next);
                current = next;
            }
        }
        assert_eq!(raises.first(), Some(&3131));
        assert_eq!(current, 6000, "vuelve al bitrate configurado");
        assert!(raises.windows(2).all(|w| w[1] > w[0]));
    }

    #[test]
    fn never_goes_below_the_floor_and_ignores_offline_destinations() {
        let mut g = Governor::new(2000);
        assert_eq!(g.step(&[(1, false, 1.0, 100)], 2000), None, "un destino caído no es congestión");
        let mut current = 2000;
        for _ in 0..30 {
            if let Some(next) = g.step(&[(1, true, 0.9, 0)], current) {
                current = next;
            }
        }
        assert_eq!(current, 500, "un cuarto del configurado");
    }
}

/// Uso de CPU (porcentaje de un núcleo) y memoria física del proceso.
#[derive(Default)]
struct CpuSampler {
    last: Option<(Instant, f64)>,
    cpu: f32,
    mem: f32,
}

impl CpuSampler {
    fn sample(&mut self) -> (f32, f32) {
        let now = Instant::now();
        if self.last.is_some_and(|(t, _)| now.duration_since(t) < Duration::from_millis(900)) {
            return (self.cpu, self.mem);
        }
        // SAFETY: llamadas libc con estructuras inicializadas a cero.
        unsafe {
            let mut usage: libc::rusage = std::mem::zeroed();
            libc::getrusage(libc::RUSAGE_SELF, &mut usage);
            let secs = |tv: libc::timeval| tv.tv_sec as f64 + tv.tv_usec as f64 / 1e6;
            let total = secs(usage.ru_utime) + secs(usage.ru_stime);
            if let Some((t, prev)) = self.last {
                let dt = now.duration_since(t).as_secs_f64();
                if dt > 0.0 {
                    self.cpu = (((total - prev) / dt) * 100.0) as f32;
                }
            }
            self.last = Some((now, total));
            let mut info: libc::rusage_info_v2 = std::mem::zeroed();
            let rc = libc::proc_pid_rusage(
                libc::getpid(),
                libc::RUSAGE_INFO_V2,
                &mut info as *mut _ as *mut libc::rusage_info_t,
            );
            if rc == 0 {
                self.mem = info.ri_phys_footprint as f32 / (1024.0 * 1024.0);
            }
        }
        (self.cpu, self.mem)
    }
}
