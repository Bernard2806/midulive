//! Botones extra del ratón en Linux.
//!
//! En Wayland las aplicaciones no pueden interceptar globalmente botones del
//! ratón de otras ventanas sin compositor/portal específico. En X11/XWayland
//! la interfaz expone el mismo API que macOS para mantener compatibilidad total.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

/// Primer botón extra asignable (rueda = 2, laterales = 3+).
pub const FIRST_EXTRA_BUTTON: i64 = 2;

/// Captura de botones extra del ratón.
pub struct MouseButtonHook {
    buttons: Arc<AtomicU64>,
    learning: Arc<AtomicBool>,
}

impl MouseButtonHook {
    pub fn start(_on_press: impl Fn(i64) + Send + 'static) -> Self {
        Self {
            buttons: Arc::new(AtomicU64::new(0)),
            learning: Arc::new(AtomicBool::new(false)),
        }
    }

    pub fn set_buttons(&self, buttons: impl IntoIterator<Item = i64>) {
        let mask = buttons
            .into_iter()
            .filter(|b| (FIRST_EXTRA_BUTTON..64).contains(b))
            .fold(0u64, |mask, b| mask | 1 << b);
        self.buttons.store(mask, Ordering::Relaxed);
    }

    pub fn set_learning(&self, on: bool) {
        self.learning.store(on, Ordering::Relaxed);
    }
}

/// En Linux no hace falta permiso de Accesibilidad de macOS.
pub fn has_permission() -> bool {
    true
}

/// URL de ajustes (no aplica en Linux).
pub const PERMISSION_SETTINGS_URL: &str = "";

pub fn request_permission() {}
