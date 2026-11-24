//! WebKit: página web en una ventana fuera de pantalla con instantáneas.
//! Todo en el hilo principal (los tipos de AppKit/WebKit no son `Send`).

use block2::RcBlock;
use objc2::rc::Retained;
use objc2::{MainThreadMarker, MainThreadOnly};
use objc2_app_kit::{
    NSBackingStoreType, NSColor, NSImage, NSWindow, NSWindowCollectionBehavior, NSWindowSharingType, NSWindowStyleMask,
};
use objc2_core_foundation::{CGPoint, CGRect, CGSize};
use objc2_core_graphics::CGImage;
use objc2_foundation::{NSError, NSNumber, NSObjectNSKeyValueCoding, NSString, NSURL, NSURLRequest, ns_string};
use objc2_web_kit::{
    WKAudiovisualMediaTypes, WKInactiveSchedulingPolicy, WKSnapshotConfiguration, WKUserScript,
    WKUserScriptInjectionTime, WKWebView, WKWebViewConfiguration,
};

/// Página cargada en una ventana sin bordes fuera de pantalla.
pub struct WebPage {
    window: Retained<NSWindow>,
    view: Retained<WKWebView>,
    snapshot: Retained<WKSnapshotConfiguration>,
    completion: RcBlock<dyn Fn(*mut NSImage, *mut NSError)>,
}

/// Activa o desactiva la detección de oclusión (método privado, si existe).
/// Fuera de pantalla la ventana cuenta como tapada y WebKit pausa animaciones,
/// vídeos y requestAnimationFrame.
fn set_awake(view: &WKWebView, awake: bool) {
    let selector = objc2::sel!(_setWindowOcclusionDetectionEnabled:);
    // SAFETY: respondsToSelector: es de NSObject; el método privado sólo se
    // llama si existe, con su firma (BOOL) → void.
    unsafe {
        let responds: bool = objc2::msg_send![view, respondsToSelector: selector];
        if responds {
            let _: () = objc2::msg_send![view, _setWindowOcclusionDetectionEnabled: !awake];
        }
    }
}

impl WebPage {
    /// Crea la página (sin cargar nada) de `size` puntos. `user_script` se
    /// inyecta al final de cada documento. `on_snapshot` recibe cada instantánea
    /// (en el hilo principal), o `None` si falla.
    pub fn open(
        mtm: MainThreadMarker,
        (w, h): (f64, f64),
        user_script: Option<&str>,
        on_snapshot: impl Fn(Option<Retained<CGImage>>) + 'static,
    ) -> Self {
        let rect = CGRect::new(CGPoint::new(0.0, 0.0), CGSize::new(w, h));
        // SAFETY: objetos de AppKit/WebKit creados y usados en el hilo principal
        // (`mtm`); los métodos privados sólo se llaman si existen, con su firma.
        unsafe {
            let config = WKWebViewConfiguration::new(mtm);
            // Fuera de pantalla WebKit pararía los temporizadores y las animaciones.
            config.preferences().setInactiveSchedulingPolicy(WKInactiveSchedulingPolicy::None);
            config.setMediaTypesRequiringUserActionForPlayback(WKAudiovisualMediaTypes::None);
            if let Some(source) = user_script {
                let script = WKUserScript::initWithSource_injectionTime_forMainFrameOnly(
                    WKUserScript::alloc(mtm),
                    &NSString::from_str(source),
                    WKUserScriptInjectionTime::AtDocumentEnd,
                    true,
                );
                config.userContentController().addUserScript(&script);
            }
            let view = WKWebView::initWithFrame_configuration(WKWebView::alloc(mtm), rect, &config);
            // Fondo transparente: los overlays se componen sobre la escena.
            view.setValue_forKey(Some(&NSNumber::new_bool(false)), ns_string!("drawsBackground"));
            // La instantánea es a 1× (un píxel por punto): sin esto WebKit mantiene la
            // página a la escala de la pantalla (Retina 2×), con el cuádruple de
            // píxeles en memoria y en cada repintado para dar la misma imagen.
            let one_x = objc2::sel!(_setOverrideDeviceScaleFactor:);
            let overridden: bool = objc2::msg_send![&*view, respondsToSelector: one_x];
            if overridden {
                let _: () = objc2::msg_send![&*view, _setOverrideDeviceScaleFactor: 1.0f64];
            }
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

            // Instantáneas a 1×: el ancho se da en puntos y la pantalla puede ser Retina
            // (con la escala forzada a 1×, la página ya no lo es).
            let scale = if overridden { 1.0 } else { window.backingScaleFactor().max(1.0) };
            let snapshot = WKSnapshotConfiguration::new(mtm);
            snapshot.setRect(rect);
            snapshot.setAfterScreenUpdates(false);
            snapshot.setSnapshotWidth(Some(&NSNumber::new_f64(w / scale)));

            // WebKit conserva el bloque hasta terminar la instantánea, incluso si se cierra la página.
            let completion = RcBlock::new(move |image: *mut NSImage, _error: *mut NSError| {
                crate::from_system(|| {
                    // SAFETY: WebKit pasa una imagen válida durante la llamada (o
                    // nula); el rectángulo propuesto puede ser nulo (toda la imagen).
                    let cg = image.as_ref().and_then(|image| image.CGImageForProposedRect_context_hints(std::ptr::null_mut(), None, None));
                    on_snapshot(cg);
                })
            });
            Self { window, view, snapshot, completion }
        }
    }

    /// Carga `url` (`file://` da acceso de lectura a su carpeta). `false` si no es válida.
    pub fn load(&self, url: &str) -> bool {
        // SAFETY: vista válida en el hilo principal (los tipos no son Send).
        unsafe {
            if let Some(path) = url.strip_prefix("file://") {
                let file = NSURL::fileURLWithPath(&NSString::from_str(path));
                let dir = std::path::Path::new(path).parent().map(|p| p.to_string_lossy().to_string()).unwrap_or("/".into());
                let dir = NSURL::fileURLWithPath(&NSString::from_str(&dir));
                self.view.loadFileURL_allowingReadAccessToURL(&file, &dir);
                true
            } else if let Some(nsurl) = NSURL::URLWithString(&NSString::from_str(url)) {
                self.view.loadRequest(&NSURLRequest::requestWithURL(&nsurl));
                true
            } else {
                false
            }
        }
    }

    /// Despierta o duerme la página: dormida, WebKit la pausa del todo
    /// (temporizadores, animaciones, render) y no consume.
    pub fn set_awake(&self, awake: bool) {
        set_awake(&self.view, awake);
        // Fuera de pantalla la ventana no siempre cuenta como tapada: retirada,
        // WebKit pausa la página del todo.
        if awake {
            self.window.orderBack(None);
        } else {
            self.window.orderOut(None);
        }
    }

    /// Pide una instantánea; llega a `on_snapshot`.
    pub fn snapshot(&self) {
        // SAFETY: vista, configuración y bloque válidos; el bloque tiene la firma
        // que espera WebKit, que lo llama en el hilo principal.
        unsafe { self.view.takeSnapshotWithConfiguration_completionHandler(Some(&self.snapshot), &self.completion) };
    }

    /// Detiene la carga y cierra la ventana (lo mismo que soltarla).
    pub fn close(self) {}
}

impl Drop for WebPage {
    fn drop(&mut self) {
        // SAFETY: vista válida en el hilo principal (WebPage no es Send).
        unsafe { self.view.stopLoading() };
        self.window.setContentView(None);
        self.window.orderOut(None);
        self.window.close();
    }
}
