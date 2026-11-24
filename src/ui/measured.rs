//! Vista cacheada de alto variable.
//!
//! La capa de diálogos se reconstruye con cada frame de la ventana (el preview
//! pinta 30-60 por segundo). GPUI sólo reutiliza vistas cacheadas de tamaño
//! fijo, así que un diálogo cuyo alto depende del contenido (el editor de una
//! fuente, el panel de GPU) se rehacía entero en cada frame.
//!
//! `Measured` envuelve el contenido y mide su alto natural cada vez que se
//! pinta de verdad; el diálogo lo reserva con ese alto y GPUI reutiliza el
//! contenido mientras no cambie. Si el contenido cambia de alto, se mide de
//! nuevo y el frame siguiente ya usa el alto nuevo.

use gpui_kit::*;
use std::cell::Cell;
use std::rc::Rc;

pub struct Measured {
    inner: AnyView,
    /// Alto natural del último pintado del contenido.
    height: Rc<Cell<Option<Pixels>>>,
}

/// Veces que se ha construido un contenido medido en este hilo.
#[cfg(test)]
pub fn renders() -> usize {
    RENDERS.with(Cell::get)
}

/// Último alto medido en este hilo.
#[cfg(test)]
pub fn last_height() -> Option<Pixels> {
    LAST_HEIGHT.with(Cell::get)
}

#[cfg(test)]
thread_local! {
    static RENDERS: Cell<usize> = const { Cell::new(0) };
    static LAST_HEIGHT: Cell<Option<Pixels>> = const { Cell::new(None) };
}

impl Measured {
    pub fn new(inner: impl Into<AnyView>) -> Self {
        Self { inner: inner.into(), height: Rc::default() }
    }

    /// El elemento que se pone en el diálogo: cacheado en cuanto se conoce su alto.
    pub fn element(view: &Entity<Self>, cx: &App) -> AnyElement {
        match view.read(cx).height.get() {
            Some(height) => {
                AnyView::from(view.clone()).cached(StyleRefinement::default().w_full().h(height)).into_any_element()
            }
            // El primer frame se pinta sin caché para medirlo.
            None => view.clone().into_any_element(),
        }
    }
}

impl Render for Measured {
    fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        RENDERS.with(|n| n.set(n.get() + 1));
        let height = self.height.clone();
        div().relative().w_full().child(self.inner.clone()).child(
            canvas(
                move |bounds, window, _| {
                    #[cfg(test)]
                    LAST_HEIGHT.with(|h| h.set(Some(bounds.size.height)));
                    // Aun dentro del hueco cacheado, el contenido toma su alto natural.
                    if height.get() != Some(bounds.size.height) {
                        height.set(Some(bounds.size.height));
                        window.request_animation_frame();
                    }
                },
                |_, _, _, _| {},
            )
            .absolute()
            .top_0()
            .left_0()
            .size_full(),
        )
    }
}
