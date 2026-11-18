//! Fuente de navegador: una página web (WKWebView) en una ventana fuera de
//! pantalla de la que se toman instantáneas a los fps de la fuente.
//!
//! Sólo existe mientras alguna escena que se ve la usa (la sesión de captura se
//! crea y se suelta como las demás) y sólo se capturan instantáneas mientras
//! algo consume frames: el preview está visible o hay emisión o grabación.
//! WebKit sólo se puede usar en el hilo principal: todo lo que toca la página
//! pasa por la cola principal de GCD.

use super::capture::FrameSlot;
use super::sys::{BufferPool, ColorMatrix, PixelBuffer};
use crate::config::BrowserSource;
use block2::RcBlock;
use dispatch2::DispatchQueue;
use objc2::rc::Retained;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSBackingStoreType, NSColor, NSImage, NSWindow, NSWindowCollectionBehavior, NSWindowSharingType, NSWindowStyleMask,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::{CGBitmapContextCreate, CGBlendMode, CGColorSpace, CGContext};
use objc2_core_video::{
    CVPixelBufferGetBaseAddress, CVPixelBufferGetBytesPerRow, CVPixelBufferLockBaseAddress, CVPixelBufferLockFlags,
    CVPixelBufferUnlockBaseAddress, kCVPixelFormatType_32BGRA,
};
use objc2_foundation::{NSError, NSNumber, NSObjectNSKeyValueCoding, NSString, NSURL, NSURLRequest, ns_string};
use objc2_web_kit::{
    WKAudiovisualMediaTypes, WKInactiveSchedulingPolicy, WKSnapshotConfiguration, WKUserScript,
    WKUserScriptInjectionTime, WKWebView, WKWebViewConfiguration,
};
use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Página cargada. Vive en el hilo principal.
struct Page {
    window: Retained<NSWindow>,
    view: Retained<WKWebView>,
    snapshot: Retained<WKSnapshotConfiguration>,
    size: (usize, usize),
    slot: Arc<FrameSlot>,
    pool: Rc<Option<BufferPool>>,
}

thread_local! {
    /// Páginas abiertas, por id. Sólo se toca desde el hilo principal.
    static PAGES: RefCell<HashMap<u64, Page>> = RefCell::new(HashMap::new());
}

/// Sesión de captura de una página. Al soltarla se cierra la página.
pub struct BrowserCapture {
    id: u64,
    stop: Arc<AtomicBool>,
}

impl BrowserCapture {
    /// `active`: hay alguien consumiendo frames (preview visible o emisión).
    pub fn start(source: &BrowserSource, slot: Arc<FrameSlot>, active: Arc<AtomicBool>) -> Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let stop = Arc::new(AtomicBool::new(false));
        let page_source = source.clone();
        DispatchQueue::main().exec_async(move || open_page(id, &page_source, slot));

        let fps = source.fps.clamp(1, 60) as u64;
        let interval = Duration::from_nanos(1_000_000_000 / fps);
        let (stop_ticker, busy) = (stop.clone(), Arc::new(AtomicBool::new(false)));
        let spawned = std::thread::Builder::new().name("midulive-browser".into()).spawn(move || {
            let mut next = Instant::now();
            let mut awake = true;
            while !stop_ticker.load(Ordering::Relaxed) {
                next += interval;
                let now = Instant::now();
                if next > now {
                    std::thread::sleep(next - now);
                } else {
                    next = now;
                }
                // Sin consumidores (ventana oculta y sin emisión) la página se duerme.
                let consuming = active.load(Ordering::Relaxed);
                if consuming != awake {
                    awake = consuming;
                    DispatchQueue::main().exec_async(move || set_page_awake(id, consuming));
                }
                // Una instantánea en curso como mucho; sin consumidores, ninguna.
                if !consuming || busy.swap(true, Ordering::AcqRel) {
                    continue;
                }
                let busy = busy.clone();
                DispatchQueue::main().exec_async(move || snapshot(id, busy));
            }
        });
        if let Err(e) = spawned {
            log::warn!("No se pudo crear el hilo de la fuente de navegador: {e}");
        }
        Self { id, stop }
    }
}

impl Drop for BrowserCapture {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let id = self.id;
        DispatchQueue::main().exec_async(move || close_page(id));
    }
}

/// JavaScript que añade `css` a la página como hoja de estilos.
fn css_script(css: &str) -> String {
    let literal = serde_json::to_string(css).unwrap_or_else(|_| "\"\"".into());
    format!(
        "(function(){{var s=document.createElement('style');s.textContent={literal};\
         (document.head||document.documentElement).appendChild(s);}})();"
    )
}

fn open_page(id: u64, source: &BrowserSource, slot: Arc<FrameSlot>) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let Some(url) = source.resolved_url() else { return };
    let (w, h) = (source.width.clamp(16, 4096) as f64, source.height.clamp(16, 4096) as f64);
    let rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(w, h));
    unsafe {
        let config = WKWebViewConfiguration::new(mtm);
        // Fuera de pantalla WebKit pararía los temporizadores y las animaciones.
        config.preferences().setInactiveSchedulingPolicy(WKInactiveSchedulingPolicy::None);
        config.setMediaTypesRequiringUserActionForPlayback(WKAudiovisualMediaTypes::None);
        if !source.css.trim().is_empty() {
            let script = WKUserScript::initWithSource_injectionTime_forMainFrameOnly(
                WKUserScript::alloc(mtm),
                &NSString::from_str(&css_script(&source.css)),
                WKUserScriptInjectionTime::AtDocumentEnd,
                true,
            );
            config.userContentController().addUserScript(&script);
        }
        let view = WKWebView::initWithFrame_configuration(WKWebView::alloc(mtm), rect, &config);
        // Fondo transparente: los overlays se componen sobre la escena.
        view.setValue_forKey(Some(&NSNumber::new_bool(false)), ns_string!("drawsBackground"));
        set_awake(&view, true);

        // Ventana sin bordes muy lejos de cualquier pantalla: no se ve, no recibe
        // clics, no sale en capturas de pantalla ni en ⌘Tab.
        let frame = CGRect::new(CGPoint::new(-30000.0 - w, -30000.0 - h), CGSize::new(w, h));
        let window = NSWindow::initWithContentRect_styleMask_backing_defer(
            NSWindow::alloc(mtm),
            frame,
            NSWindowStyleMask::Borderless,
            NSBackingStoreType::Buffered,
            false,
        );
        window.setReleasedWhenClosed(false);
        window.setOpaque(false);
        window.setBackgroundColor(Some(&NSColor::clearColor()));
        window.setHasShadow(false);
        window.setIgnoresMouseEvents(true);
        window.setExcludedFromWindowsMenu(true);
        window.setSharingType(NSWindowSharingType::None);
        // En todos los escritorios: nunca queda «en otro Space» (y pausada).
        window.setCollectionBehavior(
            NSWindowCollectionBehavior::Transient
                | NSWindowCollectionBehavior::IgnoresCycle
                | NSWindowCollectionBehavior::CanJoinAllSpaces,
        );
        window.setContentView(Some(&view));
        window.setFrame_display(frame, false);
        window.orderBack(None);

        if let Some(path) = url.strip_prefix("file://") {
            let file = NSURL::fileURLWithPath(&NSString::from_str(path));
            let dir = std::path::Path::new(path).parent().map(|p| p.to_string_lossy().to_string()).unwrap_or("/".into());
            let dir = NSURL::fileURLWithPath(&NSString::from_str(&dir));
            view.loadFileURL_allowingReadAccessToURL(&file, &dir);
        } else if let Some(nsurl) = NSURL::URLWithString(&NSString::from_str(&url)) {
            view.loadRequest(&NSURLRequest::requestWithURL(&nsurl));
        } else {
            log::warn!("URL no válida en una fuente de navegador: {url}");
        }

        // Instantáneas a 1×: el ancho se da en puntos y la pantalla puede ser Retina.
        let scale = window.backingScaleFactor().max(1.0);
        let snapshot = WKSnapshotConfiguration::new(mtm);
        snapshot.setRect(rect);
        snapshot.setAfterScreenUpdates(false);
        snapshot.setSnapshotWidth(Some(&NSNumber::new_f64(w / scale)));

        let size = (w as usize, h as usize);
        let pool = Rc::new(BufferPool::new(size.0 as u32, size.1 as u32, kCVPixelFormatType_32BGRA, ColorMatrix::Bt709));
        PAGES.with(|pages| pages.borrow_mut().insert(id, Page { window, view, snapshot, size, slot, pool }));
    }
}

/// Despierta o duerme la página. Fuera de pantalla la ventana cuenta como
/// tapada y WebKit pausa animaciones, vídeos y requestAnimationFrame: despierta,
/// se desactiva esa detección; dormida, vuelve a pausarse y no consume.
fn set_awake(view: &WKWebView, awake: bool) {
    let selector = objc2::sel!(_setWindowOcclusionDetectionEnabled:);
    let responds: bool = unsafe { objc2::msg_send![view, respondsToSelector: selector] };
    if responds {
        let _: () = unsafe { objc2::msg_send![view, _setWindowOcclusionDetectionEnabled: !awake] };
    }
}

fn set_page_awake(id: u64, awake: bool) {
    PAGES.with(|pages| {
        if let Some(page) = pages.borrow().get(&id) {
            set_awake(&page.view, awake);
            // Fuera de pantalla la ventana no siempre cuenta como tapada: retirada,
            // WebKit pausa la página del todo (temporizadores, animaciones, render).
            if awake {
                page.window.orderBack(None);
            } else {
                page.window.orderOut(None);
            }
        }
    });
}

fn close_page(id: u64) {
    let page = PAGES.with(|pages| pages.borrow_mut().remove(&id));
    if let Some(page) = page {
        unsafe { page.view.stopLoading() };
        page.window.setContentView(None);
        page.window.orderOut(None);
        page.window.close();
    }
}

fn snapshot(id: u64, busy: Arc<AtomicBool>) {
    PAGES.with(|pages| {
        let pages = pages.borrow();
        let Some(page) = pages.get(&id) else {
            busy.store(false, Ordering::Release);
            return;
        };
        let (slot, pool, size) = (page.slot.clone(), page.pool.clone(), page.size);
        let done = busy.clone();
        let handler = RcBlock::new(move |image: *mut NSImage, _error: *mut NSError| {
            // SAFETY: WebKit pasa una imagen válida (o nula) durante la llamada.
            if let Some(image) = unsafe { image.as_ref() }
                && let Some(frame) = draw(image, size, (*pool).as_ref())
            {
                slot.publish(frame);
            }
            done.store(false, Ordering::Release);
        });
        unsafe { page.view.takeSnapshotWithConfiguration_completionHandler(Some(&page.snapshot), &handler) };
    });
}

/// Vuelca la instantánea en un buffer BGRA premultiplicado con IOSurface.
fn draw(image: &NSImage, (w, h): (usize, usize), pool: Option<&BufferPool>) -> Option<PixelBuffer> {
    let cg = unsafe { image.CGImageForProposedRect_context_hints(std::ptr::null_mut(), None, None) }?;
    let buffer = pool?.next()?;
    let color_space = CGColorSpace::new_device_rgb()?;
    unsafe {
        CVPixelBufferLockBaseAddress(&buffer.0, CVPixelBufferLockFlags(0));
        let data = CVPixelBufferGetBaseAddress(&buffer.0);
        let stride = CVPixelBufferGetBytesPerRow(&buffer.0);
        // kCGImageAlphaPremultipliedFirst | kCGBitmapByteOrder32Little = BGRA premultiplicado.
        let context = CGBitmapContextCreate(data, w, h, 8, stride, Some(&color_space), 2 | (2 << 12));
        if let Some(context) = &context {
            // Copia (sin mezclar): la instantánea cubre todo el buffer, así que no
            // hace falta borrar antes lo que quedara del frame anterior del pool.
            let rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(w as f64, h as f64));
            CGContext::set_blend_mode(Some(context), CGBlendMode::Copy);
            CGContext::draw_image(Some(context), rect, Some(&cg));
        }
        CVPixelBufferUnlockBaseAddress(&buffer.0, CVPixelBufferLockFlags(0));
        context.map(|_| buffer)
    }
}

#[cfg(test)]
mod tests {
    use super::css_script;

    #[test]
    fn css_is_escaped_as_a_js_string() {
        let js = css_script("body { content: \"</style>\" }\n");
        assert!(js.contains(r#"s.textContent="body { content: \"</style>\" }\n""#), "{js}");
    }
}
