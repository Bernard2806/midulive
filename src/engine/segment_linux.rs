//! Recorte de fondo en Linux.
//!
//! En macOS utiliza Vision en el Neural Engine. En Linux mantiene la interfaz
//! del `Segmenter` y avisa una sola vez sin interrumpir la captura de cámara.

use super::capture::{FrameSlot, MaskedSlot};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

pub struct Segmenter {
    pub output: Arc<MaskedSlot>,
    pub fast: bool,
    stop: Arc<AtomicBool>,
}

impl Segmenter {
    pub fn start(_input: Arc<FrameSlot>, fast: bool, _active: Arc<AtomicBool>) -> Self {
        log::info!("Recorte de fondo sin croma: no disponible sin Apple Vision en Linux (se usa la cámara original)");
        Self {
            output: Arc::new(MaskedSlot::default()),
            fast,
            stop: Arc::new(AtomicBool::new(false)),
        }
    }
}

impl Drop for Segmenter {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}
