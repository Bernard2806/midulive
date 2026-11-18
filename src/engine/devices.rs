//! Captura nativa: ScreenCaptureKit (pantalla, ventanas, audio del sistema)
//! y AVFoundation (cámaras y micrófonos).

use super::audio::{AudioInput, SAMPLE_RATE};
use super::capture::FrameSlot;
use super::compositor::nsdict;
use super::sys::PixelBuffer;
use crate::config::VideoSettings;
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::Retained;
use objc2::runtime::{AnyObject, Bool, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, DefinedClass, MainThreadMarker, define_class, msg_send};
use objc2_app_kit::NSScreen;
use objc2_av_foundation::{
    AVAuthorizationStatus, AVCaptureAudioDataOutput, AVCaptureAudioDataOutputSampleBufferDelegate,
    AVCaptureConnection, AVCaptureDevice, AVCaptureDeviceDiscoverySession, AVCaptureDeviceInput,
    AVCaptureDevicePosition, AVCaptureDeviceTypeBuiltInWideAngleCamera,
    AVCaptureDeviceTypeContinuityCamera, AVCaptureDeviceTypeExternal, AVCaptureDeviceTypeMicrophone,
    AVCaptureOutput, AVCaptureSession, AVCaptureSessionPreset1280x720, AVCaptureVideoDataOutput,
    AVCaptureVideoDataOutputSampleBufferDelegate, AVMediaType, AVMediaTypeAudio, AVMediaTypeVideo,
};
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, kAudioFormatFlagIsFloat, kAudioFormatFlagIsNonInterleaved,
    kAudioFormatFlagIsSignedInteger,
};
use objc2_core_foundation::CFRetained;
use objc2_core_graphics::{CGMainDisplayID, CGPreflightScreenCaptureAccess, CGRequestScreenCaptureAccess};
use objc2_core_media::{
    CMAudioFormatDescriptionGetStreamBasicDescription, CMBlockBuffer, CMSampleBuffer, CMTime, CMTimeFlags,
};
use objc2_core_video::{
    kCVPixelBufferPixelFormatTypeKey, kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange,
};
use objc2_foundation::{NSArray, NSError, NSNumber, NSString};
use objc2_screen_capture_kit::{
    SCContentFilter, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamDelegate,
    SCStreamOutput, SCStreamOutputType, SCWindow,
};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// Envoltorio para mover objetos Objective-C thread-safe entre hilos.
struct SendPtr<T>(T);
// SAFETY: sólo se usa con objetos documentados como thread-safe
// (SCStream, AVCaptureSession, colas de dispatch).
unsafe impl<T> Send for SendPtr<T> {}
unsafe impl<T> Sync for SendPtr<T> {}

// ---------- Receptor de muestras (vídeo y audio) ----------

/// `MIDULIVE_DEBUG_CAPTURE`: traza cada muestra. Se lee una vez (consultar el
/// entorno en cada frame toma un cerrojo global y reserva memoria).
fn debug_capture() -> bool {
    static ON: std::sync::LazyLock<bool> =
        std::sync::LazyLock::new(|| std::env::var_os("MIDULIVE_DEBUG_CAPTURE").is_some());
    *ON
}

struct SinkIvars {
    slot: Option<Arc<FrameSlot>>,
    audio: Option<Arc<AudioInput>>,
}

define_class!(
    #[unsafe(super(NSObject))]
    #[name = "MiduliveSampleSink"]
    #[ivars = SinkIvars]
    struct SampleSink;

    unsafe impl NSObjectProtocol for SampleSink {}

    unsafe impl SCStreamOutput for SampleSink {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn stream_did_output(&self, _stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            if kind == SCStreamOutputType::Screen {
                self.handle_video(sample);
            } else if kind == SCStreamOutputType::Audio {
                self.handle_audio(sample);
            }
        }
    }

    unsafe impl SCStreamDelegate for SampleSink {
        #[unsafe(method(stream:didStopWithError:))]
        fn stream_did_stop(&self, _stream: &SCStream, error: &NSError) {
            log::warn!("La captura de pantalla se detuvo: {}", error.localizedDescription());
        }
    }

    unsafe impl AVCaptureVideoDataOutputSampleBufferDelegate for SampleSink {
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        fn capture_did_output(&self, _output: &AVCaptureOutput, sample: &CMSampleBuffer, _conn: &AVCaptureConnection) {
            // El mismo selector sirve para vídeo y audio; cada receptor atiende a un solo tipo.
            // (No se consulta la clase del output: AVFoundation entrega subclases KVO dinámicas.)
            if self.ivars().slot.is_some() {
                self.handle_video(sample);
            } else {
                self.handle_audio(sample);
            }
        }
    }

    unsafe impl AVCaptureAudioDataOutputSampleBufferDelegate for SampleSink {}
);

impl SampleSink {
    fn new(slot: Option<Arc<FrameSlot>>, audio: Option<Arc<AudioInput>>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(SinkIvars { slot, audio });
        unsafe { msg_send![super(this), init] }
    }

    fn handle_video(&self, sample: &CMSampleBuffer) {
        let Some(slot) = &self.ivars().slot else { return };
        // Los frames "idle" de ScreenCaptureKit no traen imagen: se ignoran.
        let image = unsafe { sample.image_buffer() };
        if debug_capture() {
            eprintln!("[captura] muestra de vídeo, con imagen: {}", image.is_some());
        }
        if let Some(image) = image {
            slot.publish(PixelBuffer(image));
        }
    }

    fn handle_audio(&self, sample: &CMSampleBuffer) {
        if let Some(input) = &self.ivars().audio {
            if debug_capture() {
                eprintln!("[captura] muestra de audio");
            }
            unsafe { push_audio_sample(sample, input) };
        }
    }
}

#[repr(C)]
struct StereoBufferList {
    count: u32,
    buffers: [AudioBuffer; 8],
}

/// Avisa una sola vez si no se puede leer el audio (si no, el fallo pasaría
/// desapercibido: llegan muestras pero el vúmetro sigue a cero).
fn warn_audio_once(status: i32, needed: usize) {
    static WARNED: AtomicBool = AtomicBool::new(false);
    if !WARNED.swap(true, Ordering::Relaxed) {
        log::warn!("No se pudo leer el audio capturado (CoreMedia {status}, lista de {needed} bytes)");
    }
}

/// Convierte un CMSampleBuffer PCM (float32 o int16, intercalado o planar) y lo
/// envía al mezclador.
unsafe fn push_audio_sample(sample: &CMSampleBuffer, input: &AudioInput) {
    unsafe {
        let Some(format) = sample.format_description() else { return };
        let asbd = CMAudioFormatDescriptionGetStreamBasicDescription(&format);
        let Some(asbd) = asbd.as_ref() else { return };
        let frames = sample.num_samples() as usize;
        if frames == 0 {
            return;
        }
        let channels = asbd.mChannelsPerFrame as usize;
        let is_float = asbd.mFormatFlags & kAudioFormatFlagIsFloat != 0;
        let is_int = asbd.mFormatFlags & kAudioFormatFlagIsSignedInteger != 0;
        let planar = asbd.mFormatFlags & kAudioFormatFlagIsNonInterleaved != 0;
        let bits = asbd.mBitsPerChannel;
        let rate = asbd.mSampleRate as u32;

        // CoreMedia exige que el tamaño indicado sea exactamente el que necesita la
        // lista (con uno mayor devuelve kCMSampleBufferError_ArrayTooSmall, -12737):
        // se consulta primero y se usa ese.
        let mut needed = 0usize;
        let status = sample.audio_buffer_list_with_retained_block_buffer(
            &mut needed,
            std::ptr::null_mut(),
            0,
            None,
            None,
            0,
            std::ptr::null_mut(),
        );
        if status != 0 || needed == 0 || needed > std::mem::size_of::<StereoBufferList>() {
            warn_audio_once(status, needed);
            return;
        }
        let mut list: StereoBufferList = std::mem::zeroed();
        let mut block: *mut CMBlockBuffer = std::ptr::null_mut();
        let status = sample.audio_buffer_list_with_retained_block_buffer(
            std::ptr::null_mut(),
            &mut list as *mut StereoBufferList as *mut AudioBufferList,
            needed,
            None,
            None,
            0,
            &mut block,
        );
        if status != 0 {
            warn_audio_once(status, needed);
            return;
        }
        // Mantiene vivos los datos hasta terminar de copiarlos.
        let _keep = std::ptr::NonNull::new(block).map(|b| CFRetained::from_raw(b));
        let buffers = &list.buffers[..(list.count as usize).min(8)];
        let Some(first) = buffers.first() else { return };
        if first.mData.is_null() {
            return;
        }
        let same_rate = rate == SAMPLE_RATE || rate == 0;

        if is_float && bits == 32 {
            if planar && buffers.len() >= 2 && !buffers[1].mData.is_null() {
                let left = std::slice::from_raw_parts(first.mData as *const f32, frames);
                let right = std::slice::from_raw_parts(buffers[1].mData as *const f32, frames);
                if same_rate {
                    input.push_planar(left, right);
                } else {
                    let (l, r) = (resample(left, rate), resample(right, rate));
                    input.push_planar(&l, &r);
                }
            } else {
                let ch = if planar { 1 } else { channels.max(1) };
                let data = std::slice::from_raw_parts(first.mData as *const f32, frames * ch);
                if same_rate {
                    input.push_interleaved(data, ch);
                } else {
                    let left: Vec<f32> = data.iter().step_by(ch).copied().collect();
                    let right: Vec<f32> = data.iter().skip(ch.min(2) - 1).step_by(ch).copied().collect();
                    let (l, r) = (resample(&left, rate), resample(&right, rate));
                    input.push_planar(&l, &r);
                }
            }
        } else if is_int && bits == 16 {
            let ch = if planar { 1 } else { channels.max(1) };
            let data = std::slice::from_raw_parts(first.mData as *const i16, frames * ch);
            if same_rate {
                input.push_i16_interleaved(data, ch);
            } else {
                let to_f = |v: &i16| *v as f32 / 32768.0;
                let left: Vec<f32> = data.iter().step_by(ch).map(to_f).collect();
                let right: Vec<f32> = data.iter().skip(ch.min(2) - 1).step_by(ch).map(to_f).collect();
                let (l, r) = (resample(&left, rate), resample(&right, rate));
                input.push_planar(&l, &r);
            }
        }
    }
}

/// Remuestreo lineal a 48 kHz (sólo como respaldo para dispositivos que no lo den nativo).
fn resample(samples: &[f32], from_rate: u32) -> Vec<f32> {
    if samples.is_empty() || from_rate == 0 {
        return Vec::new();
    }
    let ratio = from_rate as f64 / SAMPLE_RATE as f64;
    let out_len = (samples.len() as f64 / ratio).round() as usize;
    (0..out_len)
        .map(|i| {
            let pos = i as f64 * ratio;
            let idx = pos as usize;
            let frac = (pos - idx as f64) as f32;
            let a = samples[idx.min(samples.len() - 1)];
            let b = samples[(idx + 1).min(samples.len() - 1)];
            a + (b - a) * frac
        })
        .collect()
}

// ---------- Permisos ----------

pub fn screen_permission() -> bool {
    CGPreflightScreenCaptureAccess()
}

/// Muestra el diálogo del sistema (sólo la primera vez).
pub fn request_screen_permission() -> bool {
    CGRequestScreenCaptureAccess()
}

fn media_type(video: bool) -> Option<&'static AVMediaType> {
    unsafe { if video { AVMediaTypeVideo } else { AVMediaTypeAudio } }
}

/// Ejecuta `then(true)` cuando hay permiso de cámara/micrófono (pidiéndolo si hace falta).
fn with_av_permission(video: bool, then: impl Fn(bool) + Send + 'static) {
    let Some(media) = media_type(video) else { return then(false) };
    let status = unsafe { AVCaptureDevice::authorizationStatusForMediaType(media) };
    if status == AVAuthorizationStatus::Authorized {
        then(true);
    } else if status == AVAuthorizationStatus::NotDetermined {
        log::info!(
            "Solicitando permiso de {} (responde al diálogo de macOS)",
            if video { "cámara" } else { "micrófono" }
        );
        let block = RcBlock::new(move |granted: Bool| then(granted.as_bool()));
        unsafe { AVCaptureDevice::requestAccessForMediaType_completionHandler(media, &block) };
    } else {
        then(false);
    }
}

// ---------- Enumeración ----------

#[derive(Clone, Debug, PartialEq)]
pub struct DisplayInfo {
    pub id: u32,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct WindowInfo {
    pub id: u32,
    pub title: String,
    pub app: String,
    pub width: u32,
    pub height: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct DeviceInfo {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct ShareableContent {
    pub displays: Vec<DisplayInfo>,
    pub windows: Vec<WindowInfo>,
}

fn fetch_shareable(then: impl Fn(Option<&SCShareableContent>) + 'static) {
    let block = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
        if let Some(error) = unsafe { error.as_ref() } {
            log::warn!("ScreenCaptureKit: {}", error.localizedDescription());
        }
        then(unsafe { content.as_ref() });
    });
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            true, true, &block,
        );
    }
}

/// Lista pantallas y ventanas capturables. Bloquea como mucho ~3 s; llamar fuera del hilo de UI.
pub fn list_shareable() -> ShareableContent {
    let (tx, rx) = crossbeam_channel::bounded(1);
    fetch_shareable(move |content| {
        let mut out = ShareableContent::default();
        if let Some(content) = content {
            unsafe {
                for display in content.displays().iter() {
                    out.displays.push(DisplayInfo {
                        id: display.displayID(),
                        width: display.width() as u32,
                        height: display.height() as u32,
                    });
                }
                let own_pid = std::process::id() as i32;
                for window in content.windows().iter() {
                    let frame = window.frame();
                    let title = window.title().map(|t| t.to_string()).unwrap_or_default();
                    let Some(app) = window.owningApplication() else { continue };
                    if window.windowLayer() != 0
                        || title.is_empty()
                        || frame.size.width < 120.0
                        || frame.size.height < 80.0
                        || app.processID() == own_pid
                    {
                        continue;
                    }
                    out.windows.push(WindowInfo {
                        id: window.windowID(),
                        title,
                        app: app.applicationName().to_string(),
                        width: frame.size.width as u32,
                        height: frame.size.height as u32,
                    });
                }
            }
        }
        let _ = tx.try_send(out);
    });
    rx.recv_timeout(Duration::from_secs(3)).unwrap_or_default()
}

/// Nombre que macOS da a cada pantalla («Pantalla integrada», «DELL U2723QE»…) por
/// `CGDirectDisplayID`. AppKit sólo se consulta en el hilo principal; fuera de él, vacío.
pub fn display_names() -> HashMap<u32, String> {
    let Some(mtm) = MainThreadMarker::new() else { return HashMap::new() };
    let key = NSString::from_str("NSScreenNumber");
    NSScreen::screens(mtm)
        .iter()
        .filter_map(|screen| {
            let number = screen.deviceDescription().objectForKey(&key)?.downcast::<NSNumber>().ok()?;
            Some((number.unsignedIntValue(), screen.localizedName().to_string()))
        })
        .collect()
}

/// Pantalla principal (la de la barra de menús).
pub fn main_display_id() -> u32 {
    CGMainDisplayID()
}

fn list_av_devices(video: bool) -> Vec<DeviceInfo> {
    let Some(media) = media_type(video) else { return Vec::new() };
    unsafe {
        let types = if video {
            NSArray::from_slice(&[
                AVCaptureDeviceTypeBuiltInWideAngleCamera,
                AVCaptureDeviceTypeExternal,
                AVCaptureDeviceTypeContinuityCamera,
            ])
        } else {
            NSArray::from_slice(&[AVCaptureDeviceTypeMicrophone, AVCaptureDeviceTypeExternal])
        };
        let session = AVCaptureDeviceDiscoverySession::discoverySessionWithDeviceTypes_mediaType_position(
            &types,
            Some(media),
            AVCaptureDevicePosition::Unspecified,
        );
        session
            .devices()
            .iter()
            .map(|d| DeviceInfo { id: d.uniqueID().to_string(), name: d.localizedName().to_string() })
            .collect()
    }
}

pub fn list_cameras() -> Vec<DeviceInfo> {
    list_av_devices(true)
}

pub fn list_microphones() -> Vec<DeviceInfo> {
    list_av_devices(false)
}

/// Micrófono que usa el sistema por defecto (el de Ajustes del Sistema → Sonido).
pub fn default_microphone() -> Option<DeviceInfo> {
    let media = media_type(false)?;
    unsafe {
        let device = AVCaptureDevice::defaultDeviceWithMediaType(media)?;
        Some(DeviceInfo { id: device.uniqueID().to_string(), name: device.localizedName().to_string() })
    }
}

/// Nombre aproximado de un dispositivo que no está conectado, sacado de su uniqueID
/// (los USB de CoreAudio son «AppleUSBAudioEngine:Fabricante:Producto:Serie:Canales»).
pub fn name_from_unique_id(id: &str) -> Option<String> {
    let mut parts = id.split(':');
    if parts.next()? != "AppleUSBAudioEngine" {
        return None;
    }
    let product = parts.nth(1)?.trim();
    (!product.is_empty()).then(|| product.to_string())
}

// ---------- Captura de pantalla / ventana / audio del sistema ----------

#[derive(Clone, Debug)]
pub enum ScreenTarget {
    Display { id: u32, cursor: bool },
    Window(u32),
    /// Sólo audio del sistema (vídeo mínimo descartado).
    SystemAudio,
}

struct RunningStream {
    stream: SendPtr<Retained<SCStream>>,
    /// La configuración con la que arrancó (para cambiarle los fps en marcha).
    config: SendPtr<Retained<SCStreamConfiguration>>,
    _sink: SendPtr<Retained<SampleSink>>,
    _queue: SendPtr<DispatchRetained<DispatchQueue>>,
}

/// Intervalo entre frames de una captura de vídeo: el del lienzo o, mientras
/// nadie usa los frames (ventana oculta y sin emisión ni grabación), 1 por
/// segundo. Así no se capturan 30-60 frames por segundo para nada, y al volver
/// a usarse hay una imagen reciente desde el primer momento.
fn frame_interval(fps: u32, active: bool) -> CMTime {
    let (value, timescale) = if active { (1, fps.max(1) as i32) } else { (1, 1) };
    CMTime { value, timescale, flags: CMTimeFlags::Valid, epoch: 0 }
}

pub struct ScreenCapture {
    running: Arc<Mutex<Option<RunningStream>>>,
    cancelled: Arc<AtomicBool>,
}

impl ScreenCapture {
    /// `active`: si alguien usa los frames; sin él (sólo audio) no se regula.
    pub fn start(
        target: ScreenTarget,
        slot: Option<Arc<FrameSlot>>,
        audio: Option<Arc<AudioInput>>,
        video: &VideoSettings,
        active: Option<Arc<AtomicBool>>,
    ) -> Self {
        let running = Arc::new(Mutex::new(None));
        let cancelled = Arc::new(AtomicBool::new(false));
        let (running2, cancelled2) = (running.clone(), cancelled.clone());
        let (canvas_w, canvas_h, fps) = (video.width as f64, video.height as f64, video.fps.max(1));
        // Si el origen aún no existe (pantallas dormidas, ventana cerrada…) se reintenta
        // cada pocos segundos hasta que aparezca o se cancele la captura.
        std::thread::Builder::new()
            .name("midulive-capture".into())
            .spawn(move || {
                let mut warned = false;
                let mut asked = false;
                while !cancelled2.load(Ordering::Relaxed) {
                    if !screen_permission() {
                        // Sin permiso no hay nada que capturar: se pide una vez y se espera.
                        if !asked {
                            asked = true;
                            request_screen_permission();
                            log::warn!("Falta el permiso de grabación de pantalla para {target:?}");
                        }
                        std::thread::sleep(Duration::from_millis(500));
                        continue;
                    }
                    let (tx, rx) = crossbeam_channel::bounded(1);
                    let (target2, slot2, audio2) = (target.clone(), slot.clone(), audio.clone());
                    let mut was_active = active.as_ref().is_none_or(|a| a.load(Ordering::Relaxed));
                    let interval = frame_interval(fps, was_active);
                    fetch_shareable(move |content| {
                        let stream = content.and_then(|content| unsafe {
                            build_stream(content, &target2, slot2.clone(), audio2.clone(), canvas_w, canvas_h, interval)
                        });
                        let _ = tx.try_send(stream);
                    });
                    if let Ok(Some(stream)) = rx.recv_timeout(Duration::from_secs(5)) {
                        let start_block = RcBlock::new(|error: *mut NSError| {
                            if let Some(error) = unsafe { error.as_ref() } {
                                log::warn!("No se pudo iniciar la captura: {}", error.localizedDescription());
                            }
                        });
                        unsafe { stream.stream.0.startCaptureWithCompletionHandler(Some(&start_block)) };
                        {
                            let mut guard = running2.lock();
                            if cancelled2.load(Ordering::Relaxed) {
                                unsafe { stream.stream.0.stopCaptureWithCompletionHandler(None) };
                                return;
                            }
                            *guard = Some(stream);
                        }
                        // Sigue a los consumidores: a los fps del lienzo mientras se
                        // usan los frames y a 1 fps mientras no.
                        let Some(active) = &active else { return };
                        while !cancelled2.load(Ordering::Relaxed) {
                            std::thread::sleep(Duration::from_millis(100));
                            let now_active = active.load(Ordering::Relaxed);
                            if now_active == was_active {
                                continue;
                            }
                            was_active = now_active;
                            if let Some(running) = running2.lock().as_ref() {
                                let config = &running.config.0;
                                unsafe {
                                    config.setMinimumFrameInterval(frame_interval(fps, now_active));
                                    running.stream.0.updateConfiguration_completionHandler(config, None);
                                }
                            }
                        }
                        return;
                    }
                    if !warned {
                        warned = true;
                        log::warn!("Origen de captura no disponible todavía ({target:?}); se reintentará");
                    }
                    for _ in 0..30 {
                        if cancelled2.load(Ordering::Relaxed) {
                            return;
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            })
            .expect("spawn capture thread");
        Self { running, cancelled }
    }
}

impl Drop for ScreenCapture {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        if let Some(running) = self.running.lock().take() {
            unsafe { running.stream.0.stopCaptureWithCompletionHandler(None) };
        }
    }
}

unsafe fn build_stream(
    content: &SCShareableContent,
    target: &ScreenTarget,
    slot: Option<Arc<FrameSlot>>,
    audio: Option<Arc<AudioInput>>,
    canvas_w: f64,
    canvas_h: f64,
    interval: CMTime,
) -> Option<RunningStream> {
    unsafe {
        let config = SCStreamConfiguration::new();
        let displays = content.displays();
        let filter = match target {
            ScreenTarget::Display { id, cursor } => {
                let display = displays.iter().find(|d| d.displayID() == *id).or_else(|| displays.iter().next())?;
                config.setShowsCursor(*cursor);
                let empty = NSArray::<SCWindow>::new();
                SCContentFilter::initWithDisplay_excludingWindows(SCContentFilter::alloc(), &display, &empty)
            }
            ScreenTarget::Window(id) => {
                let windows = content.windows();
                let window = windows.iter().find(|w| w.windowID() == *id)?;
                config.setShowsCursor(false);
                SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &window)
            }
            ScreenTarget::SystemAudio => {
                let display = displays.iter().next()?;
                let empty = NSArray::<SCWindow>::new();
                SCContentFilter::initWithDisplay_excludingWindows(SCContentFilter::alloc(), &display, &empty)
            }
        };
        let audio_only = matches!(target, ScreenTarget::SystemAudio);
        if audio_only {
            // Vídeo mínimo: 1 frame cada 10 s a 2×2 px; sólo interesa el audio.
            config.setWidth(2);
            config.setHeight(2);
            config.setMinimumFrameInterval(CMTime { value: 10, timescale: 1, flags: CMTimeFlags::Valid, epoch: 0 });
        } else {
            // Captura a la resolución nativa, pero nunca mayor que el lienzo:
            // el reescalado lo hace el sistema y ahorra GPU y memoria.
            let rect = filter.contentRect();
            let scale = filter.pointPixelScale() as f64;
            let (pw, ph) = (rect.size.width * scale, rect.size.height * scale);
            let fit = (canvas_w / pw).min(canvas_h / ph).min(1.0);
            config.setWidth(((pw * fit).round() as usize).max(2) & !1);
            config.setHeight(((ph * fit).round() as usize).max(2) & !1);
            config.setMinimumFrameInterval(interval);
        }
        config.setPixelFormat(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
        config.setQueueDepth(3);
        if audio.is_some() {
            config.setCapturesAudio(true);
            config.setSampleRate(SAMPLE_RATE as isize);
            config.setChannelCount(2);
            config.setExcludesCurrentProcessAudio(true);
        }

        let sink = SampleSink::new(if audio_only { None } else { slot }, audio.clone());
        let delegate: &ProtocolObject<dyn SCStreamDelegate> = ProtocolObject::from_ref(&*sink);
        let stream = SCStream::initWithFilter_configuration_delegate(
            SCStream::alloc(),
            &filter,
            &config,
            Some(delegate),
        );
        let queue = DispatchQueue::new("dev.midu.midulive.capture", None);
        let output: &ProtocolObject<dyn SCStreamOutput> = ProtocolObject::from_ref(&*sink);
        if let Err(e) =
            stream.addStreamOutput_type_sampleHandlerQueue_error(output, SCStreamOutputType::Screen, Some(&queue))
        {
            log::warn!("addStreamOutput(screen): {}", e.localizedDescription());
            return None;
        }
        if audio.is_some() {
            if let Err(e) = stream.addStreamOutput_type_sampleHandlerQueue_error(
                output,
                SCStreamOutputType::Audio,
                Some(&queue),
            ) {
                log::warn!("addStreamOutput(audio): {}", e.localizedDescription());
            }
        }
        Some(RunningStream {
            stream: SendPtr(stream),
            config: SendPtr(config),
            _sink: SendPtr(sink),
            _queue: SendPtr(queue),
        })
    }
}

// ---------- Cámara y micrófono ----------

struct RunningSession {
    session: SendPtr<Retained<AVCaptureSession>>,
    /// Dispositivo abierto de verdad (puede ser el predeterminado si el pedido no estaba).
    device: SendPtr<Retained<AVCaptureDevice>>,
    _sink: SendPtr<Retained<SampleSink>>,
    _queue: SendPtr<DispatchRetained<DispatchQueue>>,
}

pub struct AvCapture {
    running: Arc<Mutex<Option<RunningSession>>>,
    cancelled: Arc<AtomicBool>,
    /// Serializa los arranques y paradas de la sesión (ver `CAMERA_IDLE_STOP`).
    switching: Arc<Mutex<()>>,
    /// uniqueID pedido; None = predeterminado del sistema.
    wanted: Option<String>,
    video: bool,
}

impl AvCapture {
    /// `active`: si alguien usa los frames (ver `CAMERA_IDLE_STOP`).
    pub fn camera(device_id: &str, slot: Arc<FrameSlot>, canvas_height: u32, active: Arc<AtomicBool>) -> Self {
        let device = Some(device_id.to_string()).filter(|s| !s.is_empty());
        Self::start(true, canvas_height <= 720, device, Some(slot), None, Some(active))
    }

    pub fn microphone(device_id: Option<&str>, input: Arc<AudioInput>) -> Self {
        Self::start(false, false, device_id.map(str::to_string), None, Some(input), None)
    }

    fn start(
        video: bool,
        low_res: bool,
        device_id: Option<String>,
        slot: Option<Arc<FrameSlot>>,
        audio: Option<Arc<AudioInput>>,
        active: Option<Arc<AtomicBool>>,
    ) -> Self {
        let running = Arc::new(Mutex::new(None));
        let cancelled = Arc::new(AtomicBool::new(false));
        let switching = Arc::new(Mutex::new(()));
        let (running2, cancelled2, switching2) = (running.clone(), cancelled.clone(), switching.clone());
        let wanted = device_id.clone();
        with_av_permission(video, move |granted| {
            if !granted {
                log::warn!("Permiso de {} denegado", if video { "cámara" } else { "micrófono" });
                return;
            }
            let (running, cancelled, switching) = (running2.clone(), cancelled2.clone(), switching2.clone());
            let (device_id, slot, audio, active) = (device_id.clone(), slot.clone(), audio.clone(), active.clone());
            // startRunning bloquea: fuera del hilo que llama.
            std::thread::spawn(move || {
                if cancelled.load(Ordering::Relaxed) {
                    return;
                }
                let Some(session) = (unsafe { build_session(video, low_res, device_id.as_deref(), slot, audio) }) else {
                    log::warn!("No se pudo preparar la captura de {}", if video { "cámara" } else { "micrófono" });
                    return;
                };
                unsafe { session.session.0.startRunning() };
                log::info!(
                    "Captura de {} iniciada (running={})",
                    if video { "cámara" } else { "micrófono" },
                    unsafe { session.session.0.isRunning() }
                );
                {
                    let mut guard = running.lock();
                    if cancelled.load(Ordering::Relaxed) {
                        unsafe { session.session.0.stopRunning() };
                        return;
                    }
                    *guard = Some(session);
                }
                // Sigue a los consumidores: tras `CAMERA_IDLE_STOP` sin ellos se para
                // la sesión y, en cuanto vuelven, se reanuda.
                let Some(active) = active else { return };
                let (mut idle_since, mut stopped) = (None::<std::time::Instant>, false);
                while !cancelled.load(Ordering::Relaxed) {
                    std::thread::sleep(Duration::from_millis(100));
                    let in_use = active.load(Ordering::Relaxed);
                    if in_use {
                        idle_since = None;
                    }
                    let since = *idle_since.get_or_insert_with(std::time::Instant::now);
                    let stop = !in_use && !stopped && since.elapsed() >= CAMERA_IDLE_STOP;
                    if !(stop || (in_use && stopped)) {
                        continue;
                    }
                    // Fuera del cerrojo de `running`: arrancar o parar bloquea un rato.
                    let Some(session) = running.lock().as_ref().map(|r| SendPtr(r.session.0.clone())) else { break };
                    let _switching = switching.lock();
                    if cancelled.load(Ordering::Relaxed) {
                        break;
                    }
                    unsafe {
                        if stop {
                            session.0.stopRunning();
                        } else {
                            session.0.startRunning();
                        }
                    }
                    stopped = stop;
                    log::info!("Cámara {}", if stop { "detenida: nadie usa sus frames" } else { "reanudada" });
                }
            });
        });
        Self { running, cancelled, switching, wanted, video }
    }

    /// Hay que reabrir la captura porque el dispositivo abierto ya no es el que
    /// toca: se desconectó, el pedido no estaba al arrancar (se usó el
    /// predeterminado) y ya está conectado, o cambió el predeterminado del sistema.
    pub fn needs_restart(&self) -> bool {
        let guard = self.running.lock();
        // Aún arrancando, sin permiso o sin dispositivo: no hay nada que reabrir.
        let Some(running) = guard.as_ref() else { return false };
        unsafe {
            let device = &running.device.0;
            if !device.isConnected() {
                return true;
            }
            let opened = device.uniqueID().to_string();
            let preferred = match &self.wanted {
                Some(id) => AVCaptureDevice::deviceWithUniqueID(&NSString::from_str(id)),
                None => media_type(self.video).and_then(|media| AVCaptureDevice::defaultDeviceWithMediaType(media)),
            };
            preferred.is_some_and(|d| d.isConnected() && d.uniqueID().to_string() != opened)
        }
    }
}

impl Drop for AvCapture {
    fn drop(&mut self) {
        self.cancelled.store(true, Ordering::Relaxed);
        if let Some(running) = self.running.lock().take() {
            // stopRunning bloquea; se hace en segundo plano (tras una posible
            // reanudación en curso, para que no quede encendida).
            let switching = self.switching.clone();
            std::thread::spawn(move || {
                // Captura la estructura completa (no sus campos) para conservar el envoltorio Send.
                let running = running;
                let _switching = switching.lock();
                unsafe { running.session.0.stopRunning() };
            });
        }
    }
}

/// Tiempo seguido sin nadie que use los frames (ventana oculta y sin emisión
/// ni grabación) tras el que se detiene la cámara. Cambiar de app un momento no
/// la toca; con la app mucho rato en segundo plano deja de consumir (y se apaga
/// su piloto). Al volver a usarse se reanuda sola.
const CAMERA_IDLE_STOP: Duration = Duration::from_secs(30);

unsafe fn build_session(
    video: bool,
    low_res: bool,
    device_id: Option<&str>,
    slot: Option<Arc<FrameSlot>>,
    audio: Option<Arc<AudioInput>>,
) -> Option<RunningSession> {
    unsafe {
        let media = media_type(video)?;
        let device = device_id
            .and_then(|id| AVCaptureDevice::deviceWithUniqueID(&NSString::from_str(id)))
            .or_else(|| AVCaptureDevice::defaultDeviceWithMediaType(media))?;
        let input = match AVCaptureDeviceInput::deviceInputWithDevice_error(&device) {
            Ok(input) => input,
            Err(e) => {
                log::warn!("No se pudo abrir {}: {}", device.localizedName(), e.localizedDescription());
                return None;
            }
        };
        let session = AVCaptureSession::new();
        session.beginConfiguration();
        // Con lienzos de hasta 720p basta capturar a 720p; por encima se usa la
        // resolución nativa de la cámara para no perder nitidez a pantalla completa.
        if video && low_res && session.canSetSessionPreset(AVCaptureSessionPreset1280x720) {
            session.setSessionPreset(AVCaptureSessionPreset1280x720);
        }
        if !session.canAddInput(&input) {
            return None;
        }
        session.addInput(&input);
        let sink = SampleSink::new(slot, audio);
        let queue = DispatchQueue::new("dev.midu.midulive.avcapture", None);
        if video {
            let output = AVCaptureVideoDataOutput::new();
            // NV12: es el formato nativo de casi todas las cámaras (sin conversión) y,
            // cuando no lo es, ocupa menos de la mitad de memoria que BGRA.
            let format = NSNumber::new_u32(kCVPixelFormatType_420YpCbCr8BiPlanarVideoRange);
            let key: &NSString = &*(kCVPixelBufferPixelFormatTypeKey as *const _ as *const NSString);
            let settings = nsdict(&[(key, &format)]);
            output.setVideoSettings(Some(&settings));
            output.setAlwaysDiscardsLateVideoFrames(true);
            let delegate: &ProtocolObject<dyn AVCaptureVideoDataOutputSampleBufferDelegate> =
                ProtocolObject::from_ref(&*sink);
            output.setSampleBufferDelegate_queue(Some(delegate), Some(&queue));
            session.addOutput(&output);
        } else {
            let output = AVCaptureAudioDataOutput::new();
            // PCM float32 intercalado a 48 kHz estéreo: el formato nativo del mezclador.
            let settings = nsdict(&[
                (&NSString::from_str("AVFormatIDKey"), &NSNumber::new_u32(u32::from_be_bytes(*b"lpcm")) as &AnyObject),
                (&NSString::from_str("AVSampleRateKey"), &NSNumber::new_f64(SAMPLE_RATE as f64)),
                (&NSString::from_str("AVNumberOfChannelsKey"), &NSNumber::new_u32(2)),
                (&NSString::from_str("AVLinearPCMBitDepthKey"), &NSNumber::new_u32(32)),
                (&NSString::from_str("AVLinearPCMIsFloatKey"), &NSNumber::new_bool(true)),
                (&NSString::from_str("AVLinearPCMIsNonInterleaved"), &NSNumber::new_bool(false)),
                (&NSString::from_str("AVLinearPCMIsBigEndianKey"), &NSNumber::new_bool(false)),
            ]);
            output.setAudioSettings(Some(&settings));
            let delegate: &ProtocolObject<dyn AVCaptureAudioDataOutputSampleBufferDelegate> =
                ProtocolObject::from_ref(&*sink);
            output.setSampleBufferDelegate_queue(Some(delegate), Some(&queue));
            session.addOutput(&output);
        }
        session.commitConfiguration();
        if debug_capture() {
            let responds: bool = msg_send![&*sink, respondsToSelector: objc2::sel!(captureOutput:didOutputSampleBuffer:fromConnection:)];
            eprintln!(
                "[captura] {} responde={} entradas={} salidas={} conexiones={}",
                device.localizedName(),
                responds,
                session.inputs().len(),
                session.outputs().len(),
                session.connections().len()
            );
        }
        Some(RunningSession {
            session: SendPtr(session),
            device: SendPtr(device),
            _sink: SendPtr(sink),
            _queue: SendPtr(queue),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_disconnected_usb_devices() {
        let id = "AppleUSBAudioEngine:Focusrite:Vocaster One USB:V1RC92G2804E4D:1,2";
        assert_eq!(name_from_unique_id(id).as_deref(), Some("Vocaster One USB"));
        assert_eq!(name_from_unique_id("BuiltInMicrophoneDevice"), None);
        assert_eq!(name_from_unique_id("AppleUSBAudioEngine:Focusrite"), None);
    }

    #[test]
    fn resample_changes_length_and_keeps_shape() {
        let input: Vec<f32> = (0..441).map(|i| i as f32 / 441.0).collect();
        let out = resample(&input, 44_100);
        assert_eq!(out.len(), 480);
        assert!(out.windows(2).all(|w| w[1] >= w[0]), "debe seguir siendo monótona");
        assert!((out[240] - 0.5).abs() < 0.01);
        assert!(resample(&[], 44_100).is_empty());
    }
}
