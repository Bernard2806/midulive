//! Captura nativa: ScreenCaptureKit (pantalla, ventanas, audio del sistema) y
//! AVFoundation (cámaras y micrófonos), con un receptor de muestras seguro.

use crate::cf::{nsdict, ns};
use block2::RcBlock;
use dispatch2::{DispatchQueue, DispatchRetained};
use objc2::rc::{Retained, Weak, autoreleasepool};
use objc2::runtime::{AnyObject, Bool, NSObject, NSObjectProtocol, ProtocolObject};
use objc2::{AnyThread, DefinedClass, Message, define_class, msg_send};
use objc2_av_foundation::{
    AVAuthorizationStatus, AVCaptureAudioDataOutput, AVCaptureAudioDataOutputSampleBufferDelegate,
    AVCaptureConnection, AVCaptureDevice, AVCaptureDeviceDiscoverySession, AVCaptureDeviceInput,
    AVCaptureDevicePosition, AVCaptureDeviceTypeBuiltInWideAngleCamera, AVCaptureDeviceTypeContinuityCamera,
    AVCaptureDeviceTypeExternal, AVCaptureDeviceTypeMicrophone, AVCaptureOutput, AVCaptureSession,
    AVCaptureSessionPreset1280x720, AVCaptureVideoDataOutput, AVCaptureVideoDataOutputSampleBufferDelegate,
    AVMediaType, AVMediaTypeAudio, AVMediaTypeVideo,
};
use objc2_core_media::{CMClock, CMSampleBuffer, CMTime, CMTimeFlags};
use objc2_core_video::kCVPixelBufferPixelFormatTypeKey;
use objc2_foundation::{NSArray, NSError, NSNumber, NSString};
use objc2_screen_capture_kit::{
    SCCaptureResolutionType, SCContentFilter, SCShareableContent, SCStream, SCStreamConfiguration, SCStreamDelegate,
    SCStreamOutput, SCStreamOutputType, SCWindow,
};
use std::cell::Cell;
use std::sync::{Arc, Mutex};

/// Recibe las muestras de una captura (en la cola de la captura).
pub trait SampleHandler: Send + Sync + 'static {
    fn video(&self, sample: &CMSampleBuffer, clock: Option<&CMClock>);
    fn audio(&self, sample: &CMSampleBuffer, clock: Option<&CMClock>);
}

thread_local! {
    /// Muestras entregándose en este hilo (para no bloquear la cola desde ella).
    static IN_CALLBACK: Cell<u32> = const { Cell::new(0) };
}

/// Entrega una muestra al manejador, marcando el hilo mientras dura.
fn deliver(f: impl FnOnce()) {
    IN_CALLBACK.with(|n| n.set(n.get() + 1));
    crate::from_system(f);
    IN_CALLBACK.with(|n| n.set(n.get() - 1));
}

pub struct SinkIvars {
    handler: Arc<dyn SampleHandler>,
    /// En ScreenCaptureKit: el código con el que el sistema detuvo la captura.
    stopped: Arc<std::sync::Mutex<Option<isize>>>,
    /// Sólo en capturas de AVFoundation: su sesión (para el reloj).
    session: Option<Weak<AVCaptureSession>>,
    /// En AVFoundation, si este receptor es de vídeo (si no, de audio).
    video: bool,
}

define_class!(
    // SAFETY: NSObject no tiene requisitos de subclase y no se implementa Drop.
    #[unsafe(super(NSObject))]
    #[name = "MiduliveSampleSink"]
    #[ivars = SinkIvars]
    struct SampleSink;

    // SAFETY: NSObjectProtocol no tiene requisitos adicionales.
    unsafe impl NSObjectProtocol for SampleSink {}

    // SAFETY: firma idéntica a la del protocolo.
    unsafe impl SCStreamOutput for SampleSink {
        #[unsafe(method(stream:didOutputSampleBuffer:ofType:))]
        fn stream_did_output(&self, stream: &SCStream, sample: &CMSampleBuffer, kind: SCStreamOutputType) {
            // SAFETY: flujo válido durante la llamada; sólo lee su reloj.
            let clock = unsafe { stream.synchronizationClock() };
            let handler = &self.ivars().handler;
            deliver(|| {
                if kind == SCStreamOutputType::Screen {
                    handler.video(sample, clock.as_deref());
                } else if kind == SCStreamOutputType::Audio {
                    handler.audio(sample, clock.as_deref());
                }
            });
        }
    }

    // SAFETY: firma idéntica a la del protocolo.
    unsafe impl SCStreamDelegate for SampleSink {
        #[unsafe(method(stream:didStopWithError:))]
        fn stream_did_stop(&self, _stream: &SCStream, error: &NSError) {
            log::warn!("La captura de pantalla se detuvo ({}): {}", error.code(), error.localizedDescription());
            *self.ivars().stopped.lock().unwrap_or_else(|e| e.into_inner()) = Some(error.code());
        }
    }

    // SAFETY: firma idéntica a la del protocolo.
    unsafe impl AVCaptureVideoDataOutputSampleBufferDelegate for SampleSink {
        #[unsafe(method(captureOutput:didOutputSampleBuffer:fromConnection:))]
        fn capture_did_output(&self, _output: &AVCaptureOutput, sample: &CMSampleBuffer, _conn: &AVCaptureConnection) {
            // El mismo selector sirve para vídeo y audio; cada receptor atiende a un solo tipo.
            // (No se consulta la clase del output: AVFoundation entrega subclases KVO dinámicas.)
            let ivars = self.ivars();
            // SAFETY: sesión viva (recién cargada del Weak); sólo lee su reloj.
            let clock = ivars.session.as_ref().and_then(Weak::load).and_then(|s| unsafe { s.synchronizationClock() });
            deliver(|| {
                if ivars.video {
                    ivars.handler.video(sample, clock.as_deref());
                } else {
                    ivars.handler.audio(sample, clock.as_deref());
                }
            });
        }
    }

    // SAFETY: el protocolo de audio comparte el método de arriba.
    unsafe impl AVCaptureAudioDataOutputSampleBufferDelegate for SampleSink {}
);

impl SampleSink {
    fn new(handler: Arc<dyn SampleHandler>, session: Option<Weak<AVCaptureSession>>, video: bool) -> Retained<Self> {
        let this = Self::alloc().set_ivars(SinkIvars { handler, stopped: Default::default(), session, video });
        // SAFETY: `init` de NSObject sobre una instancia recién reservada.
        unsafe { msg_send![super(this), init] }
    }
}

// ---------- ScreenCaptureKit ----------

/// Pantalla capturable.
#[derive(Clone, Debug, PartialEq)]
pub struct Display {
    pub id: u32,
    pub width: u32,
    pub height: u32,
}

/// Ventana capturable, con lo necesario para filtrarla.
#[derive(Clone, Debug, PartialEq)]
pub struct Window {
    pub id: u32,
    pub title: String,
    /// Nombre y PID de la aplicación (si se conoce).
    pub app: Option<(String, i32)>,
    pub layer: isize,
    pub width: f64,
    pub height: f64,
}

/// Contenido capturable (respuesta de ScreenCaptureKit).
pub struct Shareable(Retained<SCShareableContent>);

impl Shareable {
    pub fn displays(&self) -> Vec<Display> {
        // SAFETY: contenido válido; sólo lee sus propiedades.
        unsafe {
            self.0
                .displays()
                .iter()
                .map(|d| Display { id: d.displayID(), width: d.width() as u32, height: d.height() as u32 })
                .collect()
        }
    }

    pub fn windows(&self) -> Vec<Window> {
        // SAFETY: contenido válido; sólo lee sus propiedades.
        unsafe {
            self.0
                .windows()
                .iter()
                .map(|w| {
                    let frame = w.frame();
                    Window {
                        id: w.windowID(),
                        title: w.title().map(|t| t.to_string()).unwrap_or_default(),
                        app: w.owningApplication().map(|app| (app.applicationName().to_string(), app.processID())),
                        layer: w.windowLayer(),
                        width: frame.size.width,
                        height: frame.size.height,
                    }
                })
                .collect()
        }
    }
}

/// Pide a ScreenCaptureKit el contenido capturable; `then` se llama una vez
/// (en una cola del sistema) con el resultado, o `None` si falla.
pub fn fetch_shareable(then: impl Fn(Option<&Shareable>) + Send + 'static) {
    let block = RcBlock::new(move |content: *mut SCShareableContent, error: *mut NSError| {
        crate::from_system(|| {
            // SAFETY: ScreenCaptureKit pasa objetos válidos durante la llamada (o nulos).
            if let Some(error) = unsafe { error.as_ref() } {
                log::warn!("ScreenCaptureKit: {}", error.localizedDescription());
            }
            // SAFETY: ver arriba; se retiene para envolverlo.
            let content = unsafe { content.as_ref() }.map(|c| Shareable(c.retain()));
            then(content.as_ref());
        })
    });
    // SAFETY: el bloque tiene la firma que espera la API y su cierre es Send
    // (se llama en otra cola).
    unsafe {
        SCShareableContent::getShareableContentExcludingDesktopWindows_onScreenWindowsOnly_completionHandler(
            true, true, &block,
        );
    }
}

/// Qué capturar.
#[derive(Clone, Debug)]
pub enum StreamTarget {
    Display { id: u32, cursor: bool },
    Window(u32),
    /// Sólo audio del sistema (vídeo mínimo descartado).
    SystemAudio,
}

/// Ajustes de una captura de ScreenCaptureKit.
#[derive(Clone, Copy, Debug)]
pub struct StreamOptions {
    /// Tamaño del lienzo: la captura nunca es mayor.
    pub canvas: (f64, f64),
    /// Intervalo mínimo entre frames.
    pub interval: CMTime,
    pub pixel_format: u32,
    /// Con audio: frecuencia de muestreo (estéreo).
    pub audio_rate: Option<u32>,
    /// Sólo la pantalla pedida: sin ella no se captura otra (al reabrir una
    /// captura en directo, cambiar de pantalla podría enseñar otra cosa).
    pub exact_display: bool,
}

/// `SCStreamErrorUserStopped`: el usuario paró la captura desde la barra de menús.
pub const USER_STOPPED: isize = -3817;

/// Captura de ScreenCaptureKit configurada. Se detiene con `stop` o al soltarla.
pub struct ScreenStream {
    stream: Retained<SCStream>,
    /// La configuración con la que arrancó (para cambiarle los fps en marcha).
    config: Mutex<Retained<SCStreamConfiguration>>,
    sink: Retained<SampleSink>,
    queue: DispatchRetained<DispatchQueue>,
    stopped: std::sync::atomic::AtomicBool,
    /// Pantalla que captura de verdad (puede no ser la pedida: ver `exact_display`).
    display_id: Option<u32>,
}

/// El receptor y su cola, retenidos hasta que el sistema ya no puede llamarlo.
struct KeepAlive {
    _sink: Retained<SampleSink>,
    queue: DispatchRetained<DispatchQueue>,
}

// SAFETY: retain/release de NSObject son thread-safe y el estado del receptor
// (`SinkIvars`) es Send + Sync; la cola de dispatch es thread-safe.
unsafe impl Send for KeepAlive {}

// SAFETY: SCStream admite arrancar, parar y reconfigurarse desde cualquier
// hilo (sus métodos son asíncronos); la configuración, que no es thread-safe,
// sólo se toca bajo el Mutex; el receptor sólo lo usa ScreenCaptureKit en su
// cola y la cola de dispatch es thread-safe.
unsafe impl Send for ScreenStream {}
// SAFETY: ver `Send`.
unsafe impl Sync for ScreenStream {}

impl ScreenStream {
    pub fn build(
        content: &Shareable,
        target: &StreamTarget,
        options: StreamOptions,
        handler: Arc<dyn SampleHandler>,
    ) -> Option<Self> {
        let content = &content.0;
        let audio_only = matches!(target, StreamTarget::SystemAudio);
        // SAFETY: objetos de ScreenCaptureKit válidos y recién creados; el
        // receptor implementa los protocolos con sus firmas exactas.
        unsafe {
            let config = SCStreamConfiguration::new();
            let displays = content.displays();
            let mut display_id = None;
            let filter = match target {
                StreamTarget::Display { id, cursor } => {
                    let exact = displays.iter().find(|d| d.displayID() == *id);
                    let display = if options.exact_display { exact? } else { exact.or_else(|| displays.iter().next())? };
                    display_id = Some(display.displayID());
                    config.setShowsCursor(*cursor);
                    let empty = NSArray::<SCWindow>::new();
                    SCContentFilter::initWithDisplay_excludingWindows(SCContentFilter::alloc(), &display, &empty)
                }
                StreamTarget::Window(id) => {
                    let windows = content.windows();
                    let window = windows.iter().find(|w| w.windowID() == *id)?;
                    config.setShowsCursor(false);
                    SCContentFilter::initWithDesktopIndependentWindow(SCContentFilter::alloc(), &window)
                }
                StreamTarget::SystemAudio => {
                    let display = displays.iter().next()?;
                    let empty = NSArray::<SCWindow>::new();
                    SCContentFilter::initWithDisplay_excludingWindows(SCContentFilter::alloc(), &display, &empty)
                }
            };
            if audio_only {
                // Vídeo mínimo: 1 frame cada 10 s a 2×2 px; sólo interesa el audio.
                config.setWidth(2);
                config.setHeight(2);
                config.setMinimumFrameInterval(CMTime { value: 10, timescale: 1, flags: CMTimeFlags::Valid, epoch: 0 });
            } else {
                // Captura a resolución Retina nativa (hasta 4K, 3840×2160) para que el
                // compositor Metal reduzca con filtro Lanczos y los recortes no pierdan nitidez.
                let rect = filter.contentRect();
                let scale = filter.pointPixelScale() as f64;
                let (pw, ph) = (rect.size.width * scale, rect.size.height * scale);
                let (max_w, max_h) = (options.canvas.0.max(3840.0), options.canvas.1.max(2160.0));
                let fit = (max_w / pw).min(max_h / ph).min(1.0);
                config.setCaptureResolution(SCCaptureResolutionType::Best);
                config.setWidth(((pw * fit).round() as usize).max(2) & !1);
                config.setHeight(((ph * fit).round() as usize).max(2) & !1);
                config.setMinimumFrameInterval(options.interval);
            }
            config.setPixelFormat(options.pixel_format);
            if !audio_only {
                // Convierte pantallas con gama amplia (Display P3 / OLED) a sRGB
                // (= primarios BT.709): evita colores lavados o desaturados.
                config.setColorSpaceName(crate::consts::kCGColorSpaceSRGB());
                if options.pixel_format != objc2_core_video::kCVPixelFormatType_32BGRA {
                    config.setColorMatrix(crate::consts::kCGDisplayStreamYCbCrMatrix_ITU_R_709_2());
                }
            }
            // A 60 fps el margen de presentación retiene hasta tres superficies.
            let large = !audio_only && config.width() > 2048;
            config.setQueueDepth(if audio_only { 3 } else if large { 4 } else { 6 });
            if let Some(rate) = options.audio_rate {
                config.setCapturesAudio(true);
                config.setSampleRate(rate as isize);
                config.setChannelCount(2);
                config.setExcludesCurrentProcessAudio(true);
            }

            let sink = SampleSink::new(handler, None, false);
            let delegate: &ProtocolObject<dyn SCStreamDelegate> = ProtocolObject::from_ref(&*sink);
            let stream = SCStream::initWithFilter_configuration_delegate(SCStream::alloc(), &filter, &config, Some(delegate));
            let queue = DispatchQueue::new("dev.midu.midulive.capture", None);
            let output: &ProtocolObject<dyn SCStreamOutput> = ProtocolObject::from_ref(&*sink);
            if let Err(e) =
                stream.addStreamOutput_type_sampleHandlerQueue_error(output, SCStreamOutputType::Screen, Some(&queue))
            {
                log::warn!("addStreamOutput(screen): {}", e.localizedDescription());
                return None;
            }
            if options.audio_rate.is_some()
                && let Err(e) =
                    stream.addStreamOutput_type_sampleHandlerQueue_error(output, SCStreamOutputType::Audio, Some(&queue))
            {
                log::warn!("addStreamOutput(audio): {}", e.localizedDescription());
            }
            Some(Self { stream, config: Mutex::new(config), sink, queue, stopped: Default::default(), display_id })
        }
    }

    /// Arranca la captura. Si falla, se registra y [`Self::stopped_by_system`] lo indica.
    pub fn start(&self) {
        let stopped = self.sink.ivars().stopped.clone();
        let block = RcBlock::new(move |error: *mut NSError| {
            // SAFETY: ScreenCaptureKit pasa un error válido durante la llamada (o nulo).
            if let Some(error) = unsafe { error.as_ref() } {
                log::warn!("No se pudo iniciar la captura ({}): {}", error.code(), error.localizedDescription());
                *stopped.lock().unwrap_or_else(|e| e.into_inner()) = Some(error.code());
            }
        });
        // SAFETY: flujo válido; el bloque tiene la firma esperada y no captura nada.
        autoreleasepool(|_| unsafe { self.stream.startCaptureWithCompletionHandler(Some(&block)) });
    }

    /// Pantalla que se captura (en capturas de pantalla).
    pub fn display_id(&self) -> Option<u32> {
        self.display_id
    }

    /// Código de error si la captura se detuvo sin pedirlo (o no llegó a arrancar).
    pub fn stopped_by_system(&self) -> Option<isize> {
        *self.sink.ivars().stopped.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Detiene la captura. El receptor sigue vivo hasta que el sistema confirma
    /// la parada y se entregan las muestras que quedaran en su cola.
    pub fn stop(&self) {
        if self.stopped.swap(true, std::sync::atomic::Ordering::AcqRel) {
            return;
        }
        let keep = Mutex::new(Some(KeepAlive { _sink: self.sink.clone(), queue: self.queue.clone() }));
        let block = RcBlock::new(move |_error: *mut NSError| {
            let keep = keep.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(keep) = keep {
                // La cola es serie: el receptor se suelta detrás de lo pendiente.
                let queue = keep.queue.clone();
                queue.exec_async(move || drop(keep));
            }
        });
        // SAFETY: flujo válido; el bloque tiene la firma esperada y su cierre es
        // Send (ScreenCaptureKit lo llama en otra cola).
        autoreleasepool(|_| unsafe { self.stream.stopCaptureWithCompletionHandler(Some(&block)) });
    }

    /// Cambia el intervalo mínimo entre frames sin reiniciar la captura.
    pub fn set_frame_interval(&self, interval: CMTime) {
        let config = self.config.lock().unwrap_or_else(|e| e.into_inner());
        // SAFETY: configuración y flujo válidos; la configuración sólo se toca
        // con el cerrojo tomado.
        autoreleasepool(|_| unsafe {
            config.setMinimumFrameInterval(interval);
            self.stream.updateConfiguration_completionHandler(&config, None);
        });
    }
}

impl Drop for ScreenStream {
    fn drop(&mut self) {
        self.stop();
    }
}

// ---------- AVFoundation ----------

fn media_type(video: bool) -> Option<&'static AVMediaType> {
    // SAFETY: constantes inmutables del framework.
    unsafe { if video { AVMediaTypeVideo } else { AVMediaTypeAudio } }
}

/// Permiso de cámara (`video`) o micrófono.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Permission {
    Authorized,
    NotDetermined,
    Denied,
}

pub fn permission(video: bool) -> Permission {
    let Some(media) = media_type(video) else { return Permission::Denied };
    // SAFETY: tipo de medio válido.
    let status = unsafe { AVCaptureDevice::authorizationStatusForMediaType(media) };
    if status == AVAuthorizationStatus::Authorized {
        Permission::Authorized
    } else if status == AVAuthorizationStatus::NotDetermined {
        Permission::NotDetermined
    } else {
        Permission::Denied
    }
}

/// Muestra el diálogo del sistema; `then` recibe la respuesta (en otra cola).
pub fn request_permission(video: bool, then: impl Fn(bool) + Send + 'static) {
    let Some(media) = media_type(video) else { return then(false) };
    let block = RcBlock::new(move |granted: Bool| crate::from_system(|| then(granted.as_bool())));
    // SAFETY: tipo de medio válido; el bloque tiene la firma esperada y su
    // cierre es Send (AVFoundation lo llama en otra cola).
    unsafe { AVCaptureDevice::requestAccessForMediaType_completionHandler(media, &block) };
}

/// Dispositivo de captura.
#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub id: String,
    pub name: String,
}

fn describe(device: &AVCaptureDevice) -> Device {
    // SAFETY: dispositivo válido; sólo lee sus propiedades.
    unsafe { Device { id: device.uniqueID().to_string(), name: device.localizedName().to_string() } }
}

/// Cámaras (`video`) o micrófonos disponibles.
pub fn list_devices(video: bool) -> Vec<Device> {
    let Some(media) = media_type(video) else { return Vec::new() };
    // SAFETY: constantes del framework y tipo de medio válido.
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
        session.devices().iter().map(|d| describe(&d)).collect()
    }
}

/// Dispositivo predeterminado del sistema.
pub fn default_device(video: bool) -> Option<Device> {
    let media = media_type(video)?;
    // SAFETY: tipo de medio válido.
    let device = unsafe { AVCaptureDevice::defaultDeviceWithMediaType(media) }?;
    Some(describe(&device))
}

fn find_device(video: bool, id: Option<&str>) -> Option<Retained<AVCaptureDevice>> {
    // SAFETY: cadena y tipo de medio válidos.
    unsafe {
        match id {
            Some(id) => AVCaptureDevice::deviceWithUniqueID(&NSString::from_str(id)),
            None => AVCaptureDevice::defaultDeviceWithMediaType(media_type(video)?),
        }
    }
}

/// uniqueID del dispositivo `id` (o del predeterminado) si está conectado.
pub fn connected_device_id(video: bool, id: Option<&str>) -> Option<String> {
    let device = find_device(video, id)?;
    // SAFETY: dispositivo válido; sólo lee sus propiedades.
    unsafe { device.isConnected().then(|| device.uniqueID().to_string()) }
}

/// Sesión de captura de AVFoundation configurada.
pub struct CaptureSession {
    session: Retained<AVCaptureSession>,
    /// Dispositivo abierto de verdad (puede ser el predeterminado si el pedido no estaba).
    device: Retained<AVCaptureDevice>,
    output: DataOutput,
    sink: Retained<SampleSink>,
    queue: DispatchRetained<DispatchQueue>,
}

/// Salida de datos de la sesión (a la que se ata el receptor).
#[derive(Clone)]
enum DataOutput {
    Video(Retained<AVCaptureVideoDataOutput>),
    Audio(Retained<AVCaptureAudioDataOutput>),
}

// SAFETY: AVCaptureSession admite startRunning/stopRunning/isRunning desde
// cualquier hilo (Apple recomienda llamarlos fuera del principal) y las
// propiedades leídas del dispositivo son thread-safe; el receptor sólo lo usa
// AVFoundation en su cola y la cola de dispatch es thread-safe.
unsafe impl Send for CaptureSession {}
// SAFETY: ver `Send`.
unsafe impl Sync for CaptureSession {}

impl CaptureSession {
    /// Abre `device_id` (o el predeterminado). Vídeo en NV12 (`pixel_format`); audio
    /// en PCM float32 intercalado estéreo a `audio_rate`. `low_res`: 720p como mucho.
    pub fn build(
        video: bool,
        low_res: bool,
        device_id: Option<&str>,
        pixel_format: u32,
        audio_rate: u32,
        handler: Arc<dyn SampleHandler>,
        debug: bool,
    ) -> Option<Self> {
        // Una cámara concreta: nunca otra en su lugar (se espera a que se conecte).
        // Un micro concreto que falta: el predeterminado, para no quedarse sin audio.
        let device = match device_id {
            Some(id) if video => find_device(true, Some(id))?,
            Some(id) => find_device(false, Some(id)).or_else(|| find_device(false, None))?,
            None => find_device(video, None)?,
        };
        // SAFETY: objetos de AVFoundation válidos y recién creados; el receptor
        // implementa los protocolos con sus firmas exactas; las claves de los
        // ajustes son las documentadas.
        unsafe {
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
            let sink = SampleSink::new(handler, Some(Weak::from_retained(&session)), video);
            let queue = DispatchQueue::new("dev.midu.midulive.avcapture", None);
            let data_output = if video {
                let output = AVCaptureVideoDataOutput::new();
                let format = NSNumber::new_u32(pixel_format);
                let settings = nsdict(&[(ns(kCVPixelBufferPixelFormatTypeKey), &format)]);
                output.setVideoSettings(Some(&settings));
                output.setAlwaysDiscardsLateVideoFrames(true);
                let delegate: &ProtocolObject<dyn AVCaptureVideoDataOutputSampleBufferDelegate> =
                    ProtocolObject::from_ref(&*sink);
                output.setSampleBufferDelegate_queue(Some(delegate), Some(&queue));
                session.addOutput(&output);
                DataOutput::Video(output)
            } else {
                let output = AVCaptureAudioDataOutput::new();
                output.setAudioSettings(Some(&pcm_settings(audio_rate, 2)));
                let delegate: &ProtocolObject<dyn AVCaptureAudioDataOutputSampleBufferDelegate> =
                    ProtocolObject::from_ref(&*sink);
                output.setSampleBufferDelegate_queue(Some(delegate), Some(&queue));
                session.addOutput(&output);
                DataOutput::Audio(output)
            };
            session.commitConfiguration();
            if debug {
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
            Some(Self { session, device, output: data_output, sink, queue })
        }
    }

    /// Arranca la sesión (bloquea un rato).
    pub fn start(&self) {
        // SAFETY: sesión válida.
        autoreleasepool(|_| unsafe { self.session.startRunning() });
    }

    /// Para la sesión (bloquea un rato).
    pub fn stop(&self) {
        // SAFETY: sesión válida.
        autoreleasepool(|_| unsafe { self.session.stopRunning() });
    }

    pub fn is_running(&self) -> bool {
        // SAFETY: sesión válida.
        unsafe { self.session.isRunning() }
    }

    /// ¿Sigue conectado el dispositivo abierto?
    pub fn device_connected(&self) -> bool {
        // SAFETY: dispositivo válido.
        unsafe { self.device.isConnected() }
    }

    /// uniqueID del dispositivo abierto.
    pub fn device_id(&self) -> String {
        // SAFETY: dispositivo válido.
        unsafe { self.device.uniqueID().to_string() }
    }
}

/// Cierre de una sesión de AVFoundation (bloquea un rato).
struct SessionTeardown {
    session: Retained<AVCaptureSession>,
    output: DataOutput,
    _sink: Retained<SampleSink>,
    queue: DispatchRetained<DispatchQueue>,
}

// SAFETY: ver `CaptureSession` (mismo contenido); las salidas de datos admiten
// cambiar su delegado desde cualquier hilo.
unsafe impl Send for SessionTeardown {}

impl SessionTeardown {
    fn run(self) {
        // SAFETY: sesión y salida válidas; sin delegado no se encolan más
        // muestras y `exec_sync` espera a las que ya estaban en la cola. Después,
        // nadie puede llamar al receptor y se suelta.
        autoreleasepool(|_| unsafe {
            self.session.stopRunning();
            match &self.output {
                DataOutput::Video(output) => output.setSampleBufferDelegate_queue(None, None),
                DataOutput::Audio(output) => output.setSampleBufferDelegate_queue(None, None),
            }
        });
        self.queue.exec_sync(|| {});
    }
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        let teardown = SessionTeardown {
            session: self.session.clone(),
            output: self.output.clone(),
            _sink: self.sink.clone(),
            queue: self.queue.clone(),
        };
        if IN_CALLBACK.with(Cell::get) == 0 {
            teardown.run();
        } else {
            // Soltada desde una muestra: esperar a la cola desde ella la bloquearía.
            std::thread::spawn(move || teardown.run());
        }
    }
}

/// Ajustes de PCM float32 intercalado (formato nativo del mezclador).
pub fn pcm_settings(rate: u32, channels: u32) -> Retained<objc2_foundation::NSDictionary<NSString, AnyObject>> {
    nsdict(&[
        (&NSString::from_str("AVFormatIDKey"), &NSNumber::new_u32(u32::from_be_bytes(*b"lpcm")) as &AnyObject),
        (&NSString::from_str("AVSampleRateKey"), &NSNumber::new_f64(rate as f64)),
        (&NSString::from_str("AVNumberOfChannelsKey"), &NSNumber::new_u32(channels)),
        (&NSString::from_str("AVLinearPCMBitDepthKey"), &NSNumber::new_u32(32)),
        (&NSString::from_str("AVLinearPCMIsFloatKey"), &NSNumber::new_bool(true)),
        (&NSString::from_str("AVLinearPCMIsNonInterleaved"), &NSNumber::new_bool(false)),
        (&NSString::from_str("AVLinearPCMIsBigEndianKey"), &NSNumber::new_bool(false)),
    ])
}
