//! Tipos comunes de captura de vídeo.

use super::sys::PixelBuffer;
use crate::config::{BrowserSource, SourceKind};
use parking_lot::{Condvar, Mutex};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

/// Identifica una sesión de captura; varias fuentes pueden compartir la misma.
#[derive(Clone, PartialEq, Eq, Hash, Debug)]
pub enum CaptureKey {
    Display { id: u32, cursor: bool },
    Window(u32),
    Camera(String),
    /// Archivo de vídeo (las fuentes con la misma ruta comparten reproducción).
    Video(String),
    /// Página web: las fuentes con la misma URL, tamaño, fps y CSS comparten página.
    Browser(BrowserSource),
}

impl CaptureKey {
    pub fn for_source(kind: &SourceKind) -> Option<Self> {
        match kind {
            SourceKind::Display { display_id, show_cursor } => {
                Some(CaptureKey::Display { id: *display_id, cursor: *show_cursor })
            }
            SourceKind::Window { window_id, .. } => Some(CaptureKey::Window(*window_id)),
            SourceKind::Camera { device_id } => Some(CaptureKey::Camera(device_id.clone())),
            SourceKind::Video { path, .. } => Some(CaptureKey::Video(path.clone())),
            SourceKind::Browser(browser) => Some(CaptureKey::Browser(browser.clone())),
            _ => None,
        }
    }
}

/// Último frame de una captura. La generación permite saltarse la
/// composición cuando nada ha cambiado.
#[derive(Default)]
pub struct FrameSlot {
    frame: Mutex<Option<PixelBuffer>>,
    generation: AtomicU64,
    fresh: Condvar,
}

impl FrameSlot {
    pub fn publish(&self, frame: PixelBuffer) {
        *self.frame.lock() = Some(frame);
        self.generation.fetch_add(1, Ordering::Release);
        self.fresh.notify_all();
    }

    pub fn get(&self) -> Option<PixelBuffer> {
        self.frame.lock().clone()
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }

    /// Espera (como mucho `timeout`) a un frame posterior a la generación `after`.
    /// Devuelve el frame y su generación.
    pub fn wait_newer(&self, after: u64, timeout: Duration) -> Option<(PixelBuffer, u64)> {
        let mut frame = self.frame.lock();
        if self.generation() == after {
            self.fresh.wait_for(&mut frame, timeout);
        }
        let generation = self.generation();
        if generation == after {
            return None;
        }
        frame.clone().map(|f| (f, generation))
    }
}

/// Frame con la máscara de la persona calculada sobre él (quitar el fondo).
#[derive(Default)]
pub struct MaskedSlot {
    pair: Mutex<Option<(PixelBuffer, PixelBuffer)>>,
    generation: AtomicU64,
}

impl MaskedSlot {
    pub fn publish(&self, frame: PixelBuffer, mask: PixelBuffer) {
        *self.pair.lock() = Some((frame, mask));
        self.generation.fetch_add(1, Ordering::Release);
    }

    pub fn get(&self) -> Option<(PixelBuffer, PixelBuffer)> {
        self.pair.lock().clone()
    }

    pub fn generation(&self) -> u64 {
        self.generation.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_newer_times_out_without_frames() {
        let slot = FrameSlot::default();
        assert!(slot.wait_newer(0, Duration::from_millis(5)).is_none());
    }
}
