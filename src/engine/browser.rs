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
use dispatch2::{DispatchQoS, DispatchQueue, GlobalQueueIdentifier};
use objc2::MainThreadMarker;
use objc2_core_graphics::CGImage;
use objc2_core_video::kCVPixelFormatType_32BGRA;
use platform::web::WebPage;
use std::cell::RefCell;
use std::collections::HashMap;
use parking_lot::Mutex;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

/// Página cargada. Vive en el hilo principal.
type Page = WebPage;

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
        let busy = Arc::new(AtomicBool::new(false));
        let done = busy.clone();
        DispatchQueue::main().exec_async(move || open_page(id, &page_source, slot, done));

        let fps = source.fps.clamp(1, 60) as u64;
        let interval = Duration::from_nanos(1_000_000_000 / fps);
        let stop_ticker = stop.clone();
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

fn open_page(id: u64, source: &BrowserSource, slot: Arc<FrameSlot>, busy: Arc<AtomicBool>) {
    let Some(mtm) = MainThreadMarker::new() else { return };
    let Some(url) = source.resolved_url() else { return };
    let (w, h) = (source.width.clamp(16, 4096) as f64, source.height.clamp(16, 4096) as f64);
    let size = (w as usize, h as usize);
    let pool = BufferPool::new(size.0 as u32, size.1 as u32, kCVPixelFormatType_32BGRA, ColorMatrix::Bt709).map(Arc::new);
    let last = Arc::new(Mutex::new(None::<PixelBuffer>));
    let script = (!source.css.trim().is_empty()).then(|| css_script(&source.css));
    // WebKit conserva el bloque hasta terminar la instantánea, incluso si se cierra la página.
    let page = WebPage::open(mtm, (w, h), script.as_deref(), move |cg| {
        let (Some(cg), Some(pool)) = (cg, pool.clone()) else {
            busy.store(false, Ordering::Release);
            return;
        };
        // Volcar y comparar la imagen, fuera del hilo principal (el de la interfaz).
        let (slot, last, busy) = (slot.clone(), last.clone(), busy.clone());
        DispatchQueue::global_queue(GlobalQueueIdentifier::QualityOfService(DispatchQoS::UserInitiated))
            .exec_async(move || {
                if let Some(frame) = draw(&cg, &pool) {
                    // Una página quieta da la misma imagen: no se publica y el
                    // compositor no recompone ni repinta el preview por ella.
                    let mut last = last.lock();
                    if !last.as_ref().is_some_and(|previous| same_pixels(previous, &frame, size)) {
                        *last = Some(frame.clone());
                        slot.publish(frame);
                    }
                }
                busy.store(false, Ordering::Release);
            });
    });
    if !page.load(&url) {
        log::warn!("URL no válida en una fuente de navegador: {url}");
    }
    PAGES.with(|pages| pages.borrow_mut().insert(id, page));
}

fn set_page_awake(id: u64, awake: bool) {
    PAGES.with(|pages| {
        if let Some(page) = pages.borrow().get(&id) {
            page.set_awake(awake);
        }
    });
}

fn close_page(id: u64) {
    let page = PAGES.with(|pages| pages.borrow_mut().remove(&id));
    if let Some(page) = page {
        page.close();
    }
}

fn snapshot(id: u64, busy: Arc<AtomicBool>) {
    PAGES.with(|pages| {
        let pages = pages.borrow();
        let Some(page) = pages.get(&id) else {
            busy.store(false, Ordering::Release);
            return;
        };
        page.snapshot();
    });
}

/// Vuelca la instantánea en un buffer BGRA premultiplicado con IOSurface.
fn draw(cg: &CGImage, pool: &BufferPool) -> Option<PixelBuffer> {
    let mut buffer = pool.next_mut()?;
    // WebKit entrega sRGB: en un contexto sRGB se copia sin convertir el color
    // (con DeviceRGB, CoreGraphics convertía cada píxel para dar lo mismo).
    // Copia (sin mezclar): la instantánea cubre todo el buffer, así que no
    // hace falta borrar antes lo que quedara del frame anterior del pool.
    let color_space = platform::cg::srgb()?;
    buffer.draw_image(cg, &color_space).then(|| buffer.into_shared())
}

/// ¿Los dos buffers (BGRA del mismo pool) tienen los mismos píxeles?
fn same_pixels(a: &PixelBuffer, b: &PixelBuffer, (w, h): (usize, usize)) -> bool {
    if a == b {
        return true;
    }
    let (Some(lock_a), Some(lock_b)) = (a.lock_read(), b.lock_read()) else { return false };
    let (Some(pa), Some(pb)) = (lock_a.plane(0), lock_b.plane(0)) else { return false };
    let row = w * 4;
    pa.stride >= row
        && pb.stride >= row
        && (0..h).all(|y| {
            let (ra, rb) = (pa.row(y, row), pb.row(y, row));
            ra.len() == row && ra == rb
        })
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
