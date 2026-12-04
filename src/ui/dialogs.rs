//! Diálogos: añadir fuente, selector de pantalla/ventana/cámara, propiedades y renombrar.

use super::main_view::{Devices, MainView};
use super::{AppIcon, palette, parse_hex_color};
use crate::config::{
    BROWSER_FPS, BrowserSource, COUNTDOWN_MAX_SECS, Countdown, CountdownFont, CountdownFormat, CountdownState,
    CountdownWeight, Crop, Effects, Mask, SourceKind, now_ms,
};
use crate::engine::devices::{self, DeviceInfo, DisplayInfo};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::dialog::{DialogAction, DialogClose, DialogFooter};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::notification::Notification;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::slider::{Slider, SliderEvent, SliderState};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::{ActiveTheme as _, Disableable as _, Sizable as _, WindowExt as _, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

#[derive(Clone, Copy, PartialEq)]
pub enum NewSource {
    Display,
    Window,
    Camera,
    Image,
    Video,
    Text,
    Color,
    Countdown,
    Browser,
}

/// Una opción del selector: título, detalle y la fuente que crearía.
#[derive(Clone)]
struct Choice {
    title: String,
    detail: String,
    name: String,
    kind: SourceKind,
}

pub fn add_source(m: &mut MainView, kind: NewSource, window: &mut Window, cx: &mut Context<MainView>) {
    match kind {
        NewSource::Text => {
            let text = SourceKind::Text { text: "Texto".into(), size: 96., rgb: 0xFFFFFF };
            let id = m.add_source("Texto".into(), text, cx);
            edit_source(m, id, window, cx);
        }
        NewSource::Color => {
            let id = m.add_source("Color".into(), SourceKind::Color { rgb: 0x7C6CFF }, cx);
            edit_source(m, id, window, cx);
        }
        NewSource::Countdown => {
            let id = m.add_source("Cuenta atrás".into(), SourceKind::Countdown(Countdown::default()), cx);
            // La caja pasa de la estimación al tamaño real del texto, centrada.
            m.countdown_actual_size(id, cx);
            edit_source(m, id, window, cx);
        }
        NewSource::Browser => {
            // La página, del tamaño del lienzo que se edita.
            let (width, height) = m.canvas();
            let browser = BrowserSource { width, height, ..BrowserSource::default() };
            let id = m.add_source("Navegador".into(), SourceKind::Browser(browser), cx);
            edit_source(m, id, window, cx);
        }
        NewSource::Image => {
            let paths = cx.prompt_for_paths(PathPromptOptions {
                files: true,
                directories: false,
                multiple: false,
                prompt: Some("Añadir imagen".into()),
            });
            cx.spawn(async move |this, cx| {
                let Ok(Ok(Some(paths))) = paths.await else { return };
                let Some(path) = paths.into_iter().next() else { return };
                let name = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or("Imagen".into());
                let kind = SourceKind::Image { path: path.to_string_lossy().to_string() };
                this.update(cx, |m, cx| {
                    m.add_source(name, kind, cx);
                })
                .ok();
            })
            .detach();
        }
        NewSource::Video => {
            let paths = cx.prompt_for_paths(PathPromptOptions {
                files: true,
                directories: false,
                multiple: false,
                prompt: Some("Añadir vídeo".into()),
            });
            cx.spawn_in(window, async move |this, cx| {
                let Ok(Ok(Some(paths))) = paths.await else { return };
                let Some(path) = paths.into_iter().next() else { return };
                this.update_in(cx, |m, window, cx| {
                    if !is_supported_video(&path) {
                        window.push_notification(
                            Notification::warning("macOS sólo reproduce MP4, MOV y M4V. Convierte el archivo a uno de esos formatos.")
                                .title("Formato de vídeo no compatible"),
                            cx,
                        );
                        return;
                    }
                    let name = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or("Vídeo".into());
                    let kind = SourceKind::Video { path: path.to_string_lossy().to_string(), looping: true, muted: false };
                    m.add_source(name, kind, cx);
                })
                .ok();
            })
            .detach();
        }
        NewSource::Display | NewSource::Window | NewSource::Camera => {
            if kind != NewSource::Camera && !devices::screen_permission() {
                devices::request_screen_permission();
                window.push_notification(
                    Notification::warning(
                        "Activa Midulive en Ajustes del Sistema → Privacidad y seguridad → Grabación de pantalla y audio del sistema, y vuelve a abrir la app.",
                    )
                    .title("Falta el permiso de grabación de pantalla")
                    .autohide(false),
                    cx,
                );
                return;
            }
            if m.enumerating_devices {
                return;
            }
            m.enumerating_devices = true;
            // La enumeración puede tardar: se hace fuera del hilo de UI.
            let load = cx.background_spawn(async move { Devices::load(kind) });
            cx.spawn_in(window, async move |this, cx| {
                let found = load.await;
                this.update_in(cx, |m, window, cx| {
                    m.enumerating_devices = false;
                    pick_device(m, kind, found, window, cx);
                })
                .ok();
            })
            .detach();
        }
    }
}

/// Contenedores que AVFoundation sabe abrir.
fn is_supported_video(path: &std::path::Path) -> bool {
    let ext = path.extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    matches!(ext.as_str(), "mp4" | "m4v" | "mov" | "qt" | "3gp" | "3g2")
}

/// Una pantalla tal y como se ofrece para elegirla.
#[derive(Clone, Debug, PartialEq)]
struct ScreenOption {
    id: u32,
    title: String,
    detail: String,
}

/// Pantallas con el nombre que les da macOS. Llamar en el hilo de UI.
fn screen_options(displays: &[DisplayInfo]) -> Vec<ScreenOption> {
    label_screens(displays, &devices::display_names(), devices::main_display_id())
}

/// Sin nombre conocido se numeran; dos monitores del mismo modelo se distinguen por número.
fn label_screens(displays: &[DisplayInfo], names: &HashMap<u32, String>, main: u32) -> Vec<ScreenOption> {
    let titles: Vec<String> = displays
        .iter()
        .enumerate()
        .map(|(ix, d)| names.get(&d.id).cloned().unwrap_or_else(|| format!("Pantalla {}", ix + 1)))
        .collect();
    displays
        .iter()
        .enumerate()
        .map(|(ix, d)| {
            let title = &titles[ix];
            let title = if titles.iter().filter(|t| *t == title).count() > 1 {
                let n = titles[..ix].iter().filter(|t| *t == title).count() + 1;
                format!("{title} ({n})")
            } else {
                title.clone()
            };
            let main = if d.id == main { " · principal" } else { "" };
            ScreenOption { id: d.id, title, detail: format!("{}×{} puntos{main}", d.width, d.height) }
        })
        .collect()
}

fn pick_device(m: &mut MainView, kind: NewSource, found: Devices, window: &mut Window, cx: &mut Context<MainView>) {
    let (title, empty, choices): (&'static str, &'static str, Vec<Choice>) = match kind {
        NewSource::Display => (
            "Captura de pantalla",
            "No se encontró ninguna pantalla activa.",
            screen_options(&found.shareable.displays)
                .into_iter()
                .map(|d| Choice {
                    name: d.title.clone(),
                    title: d.title,
                    detail: d.detail,
                    kind: SourceKind::Display { display_id: d.id, show_cursor: true },
                })
                .collect(),
        ),
        NewSource::Window => (
            "Captura de ventana",
            "No hay ventanas disponibles para capturar.",
            found
                .shareable
                .windows
                .iter()
                .map(|w| Choice {
                    title: w.title.clone(),
                    detail: format!("{} · {}×{}", w.app, w.width, w.height),
                    name: format!("{} — {}", w.app, w.title),
                    kind: SourceKind::Window { window_id: w.id, title: w.title.clone() },
                })
                .collect(),
        ),
        _ => (
            "Cámara",
            "No se encontró ninguna cámara.",
            found
                .cameras
                .iter()
                .map(|c| Choice {
                    title: c.name.clone(),
                    detail: "Dispositivo de vídeo".into(),
                    name: c.name.clone(),
                    kind: SourceKind::Camera { device_id: c.id.clone() },
                })
                .collect(),
        ),
    };
    // Con una sola opción no hace falta preguntar.
    if kind == NewSource::Display && choices.len() == 1 {
        let Some(choice) = choices.into_iter().next() else { return };
        let id = m.add_source(choice.name, choice.kind, cx);
        m.fit_to_canvas(id, cx);
        return;
    }
    let main = cx.entity().downgrade();
    window.open_dialog(cx, move |dialog, _, cx| {
        let theme = cx.theme();
        let rows = choices.iter().enumerate().map(|(ix, choice)| {
            let (main, choice2) = (main.clone(), choice.clone());
            v_flex()
                .id(("choice", ix))
                .px_3()
                .py_2()
                .rounded(theme.radius)
                .cursor_pointer()
                .hover(|s| s.bg(palette::row_hover()))
                .on_click(move |_, window, cx| {
                    let choice = choice2.clone();
                    main.update(cx, |m, cx| {
                        let fit = !matches!(choice.kind, SourceKind::Camera { .. });
                        let id = m.add_source(choice.name, choice.kind, cx);
                        if fit {
                            m.fit_to_canvas(id, cx);
                        }
                    })
                    .ok();
                    window.close_dialog(cx);
                })
                .child(div().text_sm().truncate().child(choice.title.clone()))
                .child(div().text_xs().truncate().text_color(theme.muted_foreground).child(choice.detail.clone()))
        });
        dialog.title(title).w(px(520.)).child(
            v_flex()
                .max_h(px(420.))
                .gap_0p5()
                .overflow_y_scrollbar()
                .when(choices.is_empty(), |el| {
                    el.child(div().p_3().text_sm().text_color(theme.muted_foreground).child(empty))
                })
                .children(rows),
        )
    });
}

pub fn rename_scene(m: &mut MainView, window: &mut Window, cx: &mut Context<MainView>) {
    let scene_id = m.config.active_scene().id;
    let current = m.config.active_scene().name.clone();
    let input = cx.new(|cx| InputState::new(window, cx).default_value(current).placeholder("Nombre de la escena"));
    let main = cx.entity().downgrade();
    input.update(cx, |state, cx| state.focus(window, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        let (input2, main) = (input.clone(), main.clone());
        dialog
            .title("Renombrar escena")
            .w(px(420.))
            .child(Input::new(&input))
            .footer(
                DialogFooter::new()
                    .child(DialogClose::new().trigger(|b: Button| b.label("Cancelar")))
                    .child(DialogAction::new().child(Button::new("rename-ok").primary().label("Renombrar"))),
            )
            .on_ok(move |_, _, cx| {
                let name = input2.read(cx).value().to_string();
                main.update(cx, |m, cx| m.rename_scene_by_id(scene_id, name, cx)).ok();
                true
            })
    });
}

// ---------- Propiedades de una fuente ----------

struct SourceEditor {
    main: WeakEntity<MainView>,
    source_id: u64,
    name: Entity<InputState>,
    text: Option<Entity<InputState>>,
    font_size: Option<Entity<InputState>>,
    color: Option<Entity<InputState>>,
    path: Option<Entity<InputState>>,
    rect: [Entity<InputState>; 4],
    /// Izquierda, arriba, derecha, abajo (píxeles de la imagen original).
    crop: Option<[Entity<InputState>; 4]>,
    opacity: Entity<SliderState>,
    countdown: Option<CountdownFields>,
    browser: Option<BrowserFields>,
    effects: Option<EffectsFields>,
    /// Pantallas entre las que elegir (fuente de pantalla); `None` mientras se buscan.
    screens: Option<Vec<ScreenOption>>,
    _screens_task: Option<Task<()>>,
    cameras: Option<Rc<[DeviceInfo]>>,
    cameras_task: Option<Task<()>>,
    /// Repinta el editor mientras está abierto para que el tiempo restante avance.
    _ticker: Option<Task<()>>,
    _subs: Vec<Subscription>,
}

/// Campos de la fuente de navegador. Se aplican al pulsar Intro o salir del
/// campo: cada cambio recarga la página.
struct BrowserFields {
    url: Entity<InputState>,
    size: [Entity<InputState>; 2],
    css: Entity<InputState>,
}

/// Campos numéricos y de color de los efectos (el resto son interruptores).
struct EffectsFields {
    radius: Entity<InputState>,
    border_width: Entity<InputState>,
    border_color: Entity<InputState>,
}

/// Campos propios de la cuenta atrás (tamaño y color de letra usan los comunes).
struct CountdownFields {
    /// Horas, minutos y segundos.
    duration: [Entity<InputState>; 3],
    prefix: Entity<InputState>,
    end_text: Entity<InputState>,
    bg_color: Entity<InputState>,
    bg_radius: Entity<InputState>,
    bg_padding: Entity<InputState>,
    bg_opacity: Entity<SliderState>,
}

/// Valores leídos de los campos; los inválidos (`None`) no tocan el valor actual.
struct CountdownInput {
    duration: Option<u64>,
    size: Option<f32>,
    rgb: Option<u32>,
    prefix: String,
    end_text: String,
    bg_rgb: Option<u32>,
    bg_radius: Option<f32>,
    bg_padding: Option<f32>,
    bg_opacity: f32,
}

impl CountdownInput {
    fn apply_to(self, c: &mut Countdown) {
        if let Some(secs) = self.duration {
            c.duration_secs = secs;
        }
        let style = &mut c.style;
        if let Some(v) = self.size.filter(|v| (4.0..=2000.0).contains(v)) {
            style.size = v;
        }
        if let Some(v) = self.rgb {
            style.rgb = v;
        }
        style.prefix = self.prefix;
        style.end_text = self.end_text;
        if let Some(v) = self.bg_rgb {
            style.bg_rgb = v;
        }
        if let Some(v) = self.bg_radius.filter(|v| (0.0..=1000.0).contains(v)) {
            style.bg_radius = v;
        }
        if let Some(v) = self.bg_padding.filter(|v| (0.0..=1000.0).contains(v)) {
            style.bg_padding = v;
        }
        style.bg_opacity = self.bg_opacity.clamp(0., 1.);
    }
}

/// Horas, minutos y segundos (vacío = 0). `None` si algo no es un número o la
/// duración queda fuera de 1 s … 99:59:59.
fn parse_duration(fields: [String; 3]) -> Option<u64> {
    let mut total = 0u64;
    for (text, unit) in fields.iter().zip([3600u64, 60, 1]) {
        let text = text.trim();
        let value: u64 = if text.is_empty() { 0 } else { text.parse().ok()? };
        total = total.checked_add(value.checked_mul(unit)?)?;
    }
    (1..=COUNTDOWN_MAX_SECS).contains(&total).then_some(total)
}

impl SourceEditor {
    fn new(m: &MainView, id: u64, source: crate::config::Source, main: WeakEntity<MainView>, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let mut subs = Vec::new();
        // Va cacheado (ver `measured`): se rehace al cambiar la app y una vez por
        // segundo, por el tamaño nativo de la fuente que informa el motor.
        if let Some(main) = main.upgrade() {
            subs.push(cx.observe(&main, |_, _, cx| cx.notify()));
        }
        subs.push(cx.observe(&m.ticker, |_, _, cx| cx.notify()));
        let mut bg_opacity = match &source.kind {
            SourceKind::Countdown(c) => Some(c.style.bg_opacity),
            _ => None,
        }
        .map(|value| {
            let slider = cx.new(|_| SliderState::new().min(0.).max(1.).step(0.01).default_value(value));
            subs.push(cx.subscribe_in(&slider, window, |this: &mut Self, _, _: &SliderEvent, window, cx| {
                this.apply(window, cx)
            }));
            slider
        });
        let mut field = |value: String, placeholder: &'static str, cx: &mut Context<Self>| {
            let state = cx.new(|cx| InputState::new(window, cx).default_value(value).placeholder(placeholder));
            subs.push(cx.subscribe_in(&state, window, |this: &mut Self, _, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::Change) {
                    this.apply(window, cx);
                }
            }));
            state
        };
        let name = field(source.name.clone(), "Nombre", cx);
        let (mut text, mut font_size, mut color, mut path) = (None, None, None, None);
        let mut countdown = None;
        let effects = source.kind.supports_effects().then(|| {
            let fx = &source.effects;
            EffectsFields {
                radius: field(format!("{:.0}", fx.radius), "32", cx),
                border_width: field(format!("{:.0}", fx.border_width), "0", cx),
                border_color: field(format!("#{:06X}", fx.border_rgb), "#RRGGBB", cx),
            }
        });
        match &source.kind {
            SourceKind::Text { text: t, size, rgb } => {
                text = Some(field(t.clone(), "Texto", cx));
                font_size = Some(field(format!("{size:.0}"), "Tamaño", cx));
                color = Some(field(format!("#{rgb:06X}"), "#RRGGBB", cx));
            }
            SourceKind::Color { rgb } => color = Some(field(format!("#{rgb:06X}"), "#RRGGBB", cx)),
            SourceKind::Image { path: p } | SourceKind::Video { path: p, .. } => {
                path = Some(field(p.clone(), "Ruta del archivo", cx))
            }
            SourceKind::Countdown(c) => {
                let style = &c.style;
                font_size = Some(field(format!("{:.0}", style.size), "Tamaño", cx));
                color = Some(field(format!("#{:06X}", style.rgb), "#RRGGBB", cx));
                let d = c.duration_secs;
                countdown = bg_opacity.take().map(|bg_opacity| CountdownFields {
                    duration: [
                        field((d / 3600).to_string(), "0", cx),
                        field(((d / 60) % 60).to_string(), "0", cx),
                        field((d % 60).to_string(), "0", cx),
                    ],
                    prefix: field(style.prefix.clone(), "Empezamos en", cx),
                    end_text: field(style.end_text.clone(), "¡Empezamos! (vacío = se queda a cero)", cx),
                    bg_color: field(format!("#{:06X}", style.bg_rgb), "#RRGGBB", cx),
                    bg_radius: field(format!("{:.0}", style.bg_radius), "0", cx),
                    bg_padding: field(format!("{:.0}", style.bg_padding), "0", cx),
                    bg_opacity,
                });
            }
            _ => {}
        }
        let rect = [
            field(format!("{:.0}", source.x), "X", cx),
            field(format!("{:.0}", source.y), "Y", cx),
            field(format!("{:.0}", source.w), "Ancho", cx),
            field(format!("{:.0}", source.h), "Alto", cx),
        ];
        let c = source.crop;
        let crop = source.kind.supports_crop().then(|| {
            [
                field(format!("{:.0}", c.left), "Izquierda", cx),
                field(format!("{:.0}", c.top), "Arriba", cx),
                field(format!("{:.0}", c.right), "Derecha", cx),
                field(format!("{:.0}", c.bottom), "Abajo", cx),
            ]
        });
        let browser = match &source.kind {
            SourceKind::Browser(b) => {
                let mut page_field = |value: String, placeholder: &'static str, cx: &mut Context<Self>| {
                    let state = cx.new(|cx| InputState::new(window, cx).default_value(value).placeholder(placeholder));
                    subs.push(cx.subscribe_in(&state, window, |this: &mut Self, _, ev: &InputEvent, window, cx| {
                        if matches!(ev, InputEvent::PressEnter { .. } | InputEvent::Blur) {
                            this.apply_browser(window, cx);
                        }
                    }));
                    state
                };
                Some(BrowserFields {
                    url: page_field(b.url.clone(), "https://… o /ruta/al/overlay.html", cx),
                    size: [page_field(b.width.to_string(), "1920", cx), page_field(b.height.to_string(), "1080", cx)],
                    css: page_field(b.css.clone(), "CSS personalizado", cx),
                })
            }
            _ => None,
        };
        let opacity = cx.new(|_| SliderState::new().min(0.).max(1.).step(0.01).default_value(source.opacity));
        subs.push(cx.subscribe_in(&opacity, window, |this: &mut Self, _, _: &SliderEvent, window, cx| {
            this.apply(window, cx)
        }));
        let ticker = countdown.is_some().then(|| {
            cx.spawn(async move |this, cx| {
                loop {
                    cx.background_executor().timer(Duration::from_millis(250)).await;
                    let alive = this.update(cx, |this, cx| {
                        let running = this
                            .main
                            .upgrade()
                            .and_then(|m| m.read(cx).source(this.source_id))
                            .is_some_and(|s| matches!(&s.kind, SourceKind::Countdown(c) if c.is_running(now_ms())));
                        if running {
                            cx.notify();
                        }
                    });
                    if alive.is_err() {
                        break;
                    }
                }
            })
        });
        // La enumeración puede tardar: se hace fuera del hilo de UI.
        let screens_task = matches!(source.kind, SourceKind::Display { .. }).then(|| {
            let load = cx.background_spawn(async { devices::list_shareable().displays });
            cx.spawn(async move |this, cx| {
                let displays = load.await;
                this.update(cx, |this, cx| {
                    this.screens = Some(screen_options(&displays));
                    cx.notify();
                })
                .ok();
            })
        });
        Self {
            main,
            source_id: id,
            name,
            text,
            font_size,
            color,
            path,
            rect,
            crop,
            opacity,
            countdown,
            browser,
            effects,
            screens: None,
            _screens_task: screens_task,
            cameras: None,
            cameras_task: matches!(source.kind, SourceKind::Camera { .. }).then(|| Self::load_cameras(cx)),
            _ticker: ticker,
            _subs: subs,
        }
    }

    /// Vuelca los campos válidos a la fuente; los inválidos se ignoran sin tocar el valor actual.
    fn apply(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let read = |state: &Entity<InputState>, cx: &App| state.read(cx).value().to_string();
        let number = |state: &Entity<InputState>, cx: &App| {
            read(state, cx).trim().replace(',', ".").parse::<f32>().ok().filter(|v| v.is_finite())
        };
        let name = read(&self.name, cx);
        let text = self.text.as_ref().map(|s| read(s, cx));
        let font_size = self.font_size.as_ref().and_then(|s| number(s, cx));
        let color = self.color.as_ref().and_then(|s| parse_hex_color(&read(s, cx)));
        let path = self.path.as_ref().map(|s| read(s, cx));
        let rect: Vec<Option<f32>> = self.rect.iter().map(|s| number(s, cx)).collect();
        let crop: Option<Vec<Option<f32>>> = self.crop.as_ref().map(|fields| {
            fields.iter().map(|s| number(s, cx).filter(|v| (0.0..=32768.0).contains(v))).collect()
        });
        let opacity = self.opacity.read(cx).value().start();
        let effect_fields = self.effects.as_ref().map(|f| {
            (number(&f.radius, cx), number(&f.border_width, cx), parse_hex_color(&read(&f.border_color, cx)))
        });
        let countdown = self.countdown.as_ref().map(|f| CountdownInput {
            duration: parse_duration(f.duration.each_ref().map(|s| read(s, cx))),
            size: font_size,
            rgb: color,
            prefix: read(&f.prefix, cx),
            end_text: read(&f.end_text, cx),
            bg_rgb: parse_hex_color(&read(&f.bg_color, cx)),
            bg_radius: number(&f.bg_radius, cx),
            bg_padding: number(&f.bg_padding, cx),
            bg_opacity: f.bg_opacity.read(cx).value().start(),
        });
        let id = self.source_id;
        let recropped = self
            .main
            .update(cx, |m, cx| {
                // Posición y recorte del lienzo que se edita.
                let Some(current) = m.edit_source(id, |source| {
                    if !name.trim().is_empty() {
                        source.name = name.trim().to_string();
                    }
                    match &mut source.kind {
                        SourceKind::Text { text: t, size, rgb } => {
                            if let Some(text) = text {
                                *t = text;
                            }
                            if let Some(v) = font_size.filter(|v| (4.0..=2000.0).contains(v)) {
                                *size = v;
                            }
                            if let Some(c) = color {
                                *rgb = c;
                            }
                        }
                        SourceKind::Color { rgb } => {
                            if let Some(c) = color {
                                *rgb = c;
                            }
                        }
                        SourceKind::Image { path: p } | SourceKind::Video { path: p, .. } => {
                            if let Some(path) = path {
                                *p = path;
                            }
                        }
                        _ => {}
                    }
                    if let Some(v) = rect[0].filter(|v| (-32768.0..=32768.0).contains(v)) {
                        source.x = v;
                    }
                    if let Some(v) = rect[1].filter(|v| (-32768.0..=32768.0).contains(v)) {
                        source.y = v;
                    }
                    if let Some(v) = rect[2].filter(|v| (1.0..=32768.0).contains(v)) {
                        source.w = v;
                    }
                    if let Some(v) = rect[3].filter(|v| (1.0..=32768.0).contains(v)) {
                        source.h = v;
                    }
                    source.opacity = opacity.clamp(0., 1.);
                    if let Some((radius, border, border_rgb)) = effect_fields {
                        let fx = &mut source.effects;
                        if let Some(v) = radius.filter(|v| (0.0..=2000.0).contains(v)) {
                            fx.radius = v;
                        }
                        if let Some(v) = border.filter(|v| (0.0..=500.0).contains(v)) {
                            fx.border_width = v;
                        }
                        if let Some(c) = border_rgb {
                            fx.border_rgb = c;
                        }
                    }
                    source.crop
                }) else {
                    return false;
                };
                // Los campos vacíos o inválidos conservan el valor actual.
                let crop = crop.map(|v| Crop {
                    left: v[0].unwrap_or(current.left),
                    top: v[1].unwrap_or(current.top),
                    right: v[2].unwrap_or(current.right),
                    bottom: v[3].unwrap_or(current.bottom),
                });
                // Cambiar el texto de una cuenta atrás puede redimensionar su caja.
                let (countdown_changed, resized) = match countdown {
                    Some(input) => m.edit_countdown_silent(id, |c| input.apply_to(c)),
                    None => (false, false),
                };
                let recropped = match crop.filter(|c| *c != current) {
                    Some(crop) => {
                        m.set_crop(id, crop, cx);
                        true
                    }
                    None => false,
                };
                if !recropped {
                    let _ = countdown_changed;
                    m.scene_changed(cx);
                }
                recropped || resized
            })
            .unwrap_or(false);
        // Recortar (o reajustar una cuenta atrás) mueve y redimensiona la caja:
        // los campos de geometría deben reflejarlo.
        if recropped {
            self.reload_rect(window, cx);
        }
        cx.notify();
    }

    /// Vuelca URL, tamaño y CSS a la fuente de navegador (recarga la página).
    fn apply_browser(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        let Some(fields) = &self.browser else { return };
        let read = |state: &Entity<InputState>, cx: &App| state.read(cx).value().trim().to_string();
        let size = |state: &Entity<InputState>, cx: &App| read(state, cx).parse::<u32>().ok().filter(|v| (16..=4096).contains(v));
        let (url, width, height, css) =
            (read(&fields.url, cx), size(&fields.size[0], cx), size(&fields.size[1], cx), read(&fields.css, cx));
        let id = self.source_id;
        self.main
            .update(cx, |m, cx| {
                let Some(SourceKind::Browser(b)) = m.source_mut(id).map(|s| &mut s.kind) else { return };
                let before = b.clone();
                b.url = url;
                b.width = width.unwrap_or(b.width);
                b.height = height.unwrap_or(b.height);
                b.css = css;
                if *b != before {
                    m.scene_changed(cx);
                }
            })
            .ok();
        cx.notify();
    }

    fn set_browser_fps(&mut self, fps: u32, cx: &mut Context<Self>) {
        let id = self.source_id;
        self.main
            .update(cx, |m, cx| {
                if let Some(SourceKind::Browser(b)) = m.source_mut(id).map(|s| &mut s.kind)
                    && b.fps != fps
                {
                    b.fps = fps;
                    m.scene_changed(cx);
                }
            })
            .ok();
        cx.notify();
    }

    /// Interruptores y menús de los efectos (los campos van por `apply`).
    fn update_effects(&mut self, edit: impl FnOnce(&mut Effects), cx: &mut Context<Self>) {
        let id = self.source_id;
        self.main
            .update(cx, |m, cx| {
                if let Some(source) = m.source_mut(id) {
                    edit(&mut source.effects);
                    m.scene_changed(cx);
                }
            })
            .ok();
        cx.notify();
    }

    fn browser_rows(&self, browser: &BrowserSource, cx: &Context<Self>) -> Vec<Div> {
        let Some(fields) = &self.browser else { return Vec::new() };
        let app: &App = cx;
        let muted = app.theme().muted_foreground;
        let id = self.source_id;
        let editor = cx.entity().downgrade();
        let current = browser.fps;
        let fps = Button::new("browser-fps")
            .outline()
            .small()
            .label(format!("{current} fps"))
            .dropdown_caret(true)
            .dropdown_menu(move |mut menu, _, _| {
                for fps in BROWSER_FPS {
                    let editor = editor.clone();
                    menu = menu.item(PopupMenuItem::new(format!("{fps} fps")).checked(fps == current).on_click(
                        move |_, _, cx| {
                            editor.update(cx, |this, cx| this.set_browser_fps(fps, cx)).ok();
                        },
                    ));
                }
                menu
            });
        let reload = Button::new("browser-reload").small().outline().label("Recargar").on_click(cx.listener(
            move |this, _: &ClickEvent, _, cx| {
                this.main.update(cx, |m, _| m.reload_source(id)).ok();
            },
        ));
        vec![
            row("URL", h_flex().gap_2().child(div().flex_1().child(Input::new(&fields.url))).child(reload), app),
            row(
                "Página",
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(Input::new(&fields.size[0]).prefix(div().text_xs().child("An")))
                            .child(Input::new(&fields.size[1]).prefix(div().text_xs().child("Al")))
                            .child(fps),
                    )
                    .child(div().text_xs().text_color(muted).child(
                        "Sólo se carga mientras la fuente se ve y sólo se captura si hay preview o emisión. Intro aplica los cambios.",
                    )),
                app,
            ),
            row("CSS", Input::new(&fields.css), app),
        ]
    }

    fn effect_rows(&self, kind: &SourceKind, fx: &Effects, cx: &Context<Self>) -> Vec<Div> {
        let Some(fields) = &self.effects else { return Vec::new() };
        let app: &App = cx;
        let muted = app.theme().muted_foreground;
        let editor = cx.entity().downgrade();
        let current = fx.mask;
        let shape = Button::new("fx-mask")
            .outline()
            .small()
            .label(current.label())
            .dropdown_caret(true)
            .dropdown_menu(move |mut menu, _, _| {
                for mask in Mask::ALL {
                    let editor = editor.clone();
                    menu = menu.item(PopupMenuItem::new(mask.label()).checked(mask == current).on_click(
                        move |_, _, cx| {
                            editor.update(cx, |this, cx| this.update_effects(|fx| fx.mask = mask, cx)).ok();
                        },
                    ));
                }
                menu
            });
        let mut rows = vec![
            row(
                "Forma",
                h_flex().gap_2().child(shape).when(fx.mask == Mask::Rounded, |el| {
                    el.child(div().w(px(110.)).child(Input::new(&fields.radius).prefix(div().text_xs().child("Radio"))))
                }),
                app,
            ),
            row(
                "Borde",
                h_flex()
                    .gap_2()
                    .child(div().w(px(110.)).child(Input::new(&fields.border_width).prefix(div().text_xs().child("Px"))))
                    .child(div().flex_1().child(color_input(&fields.border_color, app))),
                app,
            ),
            row(
                "Sombra",
                Switch::new("fx-shadow").small().label("Sombra suave debajo").checked(fx.shadow).on_change(cx.listener(
                    |this, on: &bool, _, cx| {
                        let on = *on;
                        this.update_effects(|fx| fx.shadow = on, cx);
                    },
                )),
                app,
            ),
        ];
        if kind.supports_background_removal() {
            rows.push(row(
                "Fondo",
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_4()
                            .child(
                                Switch::new("fx-remove-bg")
                                    .small()
                                    .label("Quitar el fondo (sin croma)")
                                    .checked(fx.remove_background)
                                    .on_change(cx.listener(|this, on: &bool, _, cx| {
                                        let on = *on;
                                        this.update_effects(|fx| fx.remove_background = on, cx);
                                    })),
                            )
                            .child(
                                Switch::new("fx-fast-cutout")
                                    .small()
                                    .label("Recorte rápido")
                                    .checked(fx.fast_cutout)
                                    .disabled(!fx.remove_background)
                                    .on_change(cx.listener(|this, on: &bool, _, cx| {
                                        let on = *on;
                                        this.update_effects(|fx| fx.fast_cutout = on, cx);
                                    })),
                            ),
                    )
                    .child(div().text_xs().text_color(muted).child(
                        "Vision recorta a la persona en el Neural Engine. El recorte rápido gasta la mitad de CPU con bordes algo peores.",
                    )),
                app,
            ));
        }
        rows
    }

    /// Cambia el bucle o el silencio de un vídeo (no reinicia la reproducción).
    fn update_video(&mut self, cx: &mut Context<Self>, edit: impl FnOnce(&mut bool, &mut bool)) {
        let id = self.source_id;
        self.main
            .update(cx, |m, cx| {
                if let Some(SourceKind::Video { looping, muted, .. }) = m.source_mut(id).map(|s| &mut s.kind) {
                    edit(looping, muted);
                    m.scene_changed(cx);
                }
            })
            .ok();
        cx.notify();
    }

    /// Cambia la pantalla capturada. Si la fuente se llamaba como la pantalla
    /// anterior, pasa a llamarse como la nueva.
    fn set_screen(&mut self, screen_id: u32, window: &mut Window, cx: &mut Context<Self>) {
        let screens = self.screens.clone().unwrap_or_default();
        let title_of = |id: u32| screens.iter().find(|s| s.id == id).map(|s| s.title.clone());
        let id = self.source_id;
        let renamed = self
            .main
            .update(cx, |m, cx| {
                let source = m.source_mut(id)?;
                let SourceKind::Display { display_id, .. } = &mut source.kind else { return None };
                if *display_id == screen_id {
                    return None;
                }
                let previous = title_of(*display_id);
                *display_id = screen_id;
                let renamed = title_of(screen_id).filter(|_| previous.as_deref() == Some(source.name.as_str()));
                if let Some(name) = &renamed {
                    source.name = name.clone();
                }
                m.scene_changed(cx);
                renamed
            })
            .ok()
            .flatten();
        if let Some(name) = renamed {
            self.name.update(cx, |s, cx| s.set_value(name, window, cx));
        }
        cx.notify();
    }

    fn set_cursor(&mut self, on: bool, cx: &mut Context<Self>) {
        let id = self.source_id;
        self.main
            .update(cx, |m, cx| {
                if let Some(SourceKind::Display { show_cursor, .. }) = m.source_mut(id).map(|s| &mut s.kind) {
                    *show_cursor = on;
                    m.scene_changed(cx);
                }
            })
            .ok();
        cx.notify();
    }

    fn load_cameras(cx: &mut Context<Self>) -> Task<()> {
        let load = cx.background_spawn(async { devices::list_cameras() });
        cx.spawn(async move |this, cx| {
            let cameras = load.await;
            this.update(cx, |this, cx| {
                this.cameras = Some(cameras.into());
                cx.notify();
            }).ok();
        })
    }

    fn set_camera(&mut self, id: &str, cx: &mut Context<Self>) {
        self.main.update(cx, |m, cx| {
            if let Some(SourceKind::Camera { device_id }) = m.source_mut(self.source_id).map(|s| &mut s.kind)
                && device_id != id
            {
                id.clone_into(device_id);
                m.scene_changed(cx);
            }
        }).ok();
        cx.notify();
    }

    fn camera_row(&self, device_id: &str, cx: &Context<Self>) -> Div {
        const DEFAULT: &str = "Predeterminado del sistema";
        let cameras = self.cameras.as_deref().unwrap_or_default();
        let label = if self.cameras.is_none() {
            "Buscando dispositivos…"
        } else if device_id.is_empty() {
            DEFAULT
        } else {
            cameras.iter().find(|d| d.id == device_id).map(|d| d.name.as_str()).unwrap_or("Dispositivo desconectado")
        };
        let devices = self.cameras.clone();
        let current = device_id.to_owned();
        let editor = cx.entity().downgrade();
        let picker = Button::new("camera-picker")
            .outline()
            .small()
            .label(label.to_owned())
            .dropdown_caret(true)
            .disabled(self.cameras.is_none())
            .dropdown_menu(move |mut menu, _, _| {
                let cameras = devices.as_deref().unwrap_or_default();
                let options = std::iter::once(("", DEFAULT)).chain(cameras.iter().map(|d| (d.id.as_str(), d.name.as_str())));
                for (id, name) in options {
                    let (editor, id) = (editor.clone(), id.to_owned());
                    menu = menu.item(PopupMenuItem::new(name.to_owned()).checked(id == current).on_click(move |_, _, cx| {
                        editor.update(cx, |this, cx| this.set_camera(&id, cx)).ok();
                    }));
                }
                let editor = editor.clone();
                menu.separator().item(PopupMenuItem::new("Actualizar dispositivos").on_click(move |_, _, cx| {
                    editor.update(cx, |this, cx| {
                        this.cameras = None;
                        this.cameras_task = Some(Self::load_cameras(cx));
                        cx.notify();
                    }).ok();
                }))
            });
        row("Dispositivo de vídeo", v_flex().gap_1()
            .child(h_flex().debug_selector(|| "camera-picker".into()).child(picker))
            .when(self.cameras.is_some() && cameras.is_empty(), |el| {
                el.child(div().text_xs().text_color(cx.theme().muted_foreground).child("No se detectan cámaras ni capturadoras."))
            }), cx)
    }

    /// Selector de pantalla y cursor de una captura de pantalla.
    fn screen_row(&self, display_id: u32, cursor: bool, cx: &Context<Self>) -> Div {
        let app: &App = cx;
        let muted = app.theme().muted_foreground;
        let current = self.screens.as_ref().map(|screens| screens.iter().find(|s| s.id == display_id));
        let (label, detail): (String, Option<String>) = match current {
            None => ("Buscando pantallas…".into(), None),
            Some(Some(screen)) => (screen.title.clone(), Some(screen.detail.clone())),
            Some(None) => (
                "Pantalla no conectada".into(),
                Some("No se captura otra en su lugar: aparece en cuanto vuelva.".into()),
            ),
        };
        let options = self.screens.clone().unwrap_or_default();
        let editor = cx.entity().downgrade();
        let picker = Button::new("screen-picker")
            .outline()
            .small()
            .label(label)
            .dropdown_caret(true)
            .disabled(options.is_empty())
            .dropdown_menu(move |mut menu, _, _| {
                for screen in &options {
                    let (editor, screen_id) = (editor.clone(), screen.id);
                    let item = PopupMenuItem::new(format!("{} · {}", screen.title, screen.detail))
                        .checked(screen.id == display_id)
                        .on_click(move |_, window, cx| {
                            editor.update(cx, |this, cx| this.set_screen(screen_id, window, cx)).ok();
                        });
                    menu = menu.item(item);
                }
                menu
            });
        let cursor = Switch::new("screen-cursor")
            .small()
            .label("Mostrar cursor")
            .checked(cursor)
            .on_change(cx.listener(|this, on: &bool, _, cx| this.set_cursor(*on, cx)));
        row(
            "Monitor",
            v_flex()
                .gap_1()
                .child(h_flex().gap_4().child(picker).child(cursor))
                .when_some(detail, |el, detail| el.child(div().text_xs().text_color(muted).child(detail))),
            app,
        )
    }

    /// Quita el recorte y refleja la nueva geometría en todos los campos.
    fn reset_crop(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let id = self.source_id;
        self.main.update(cx, |m, cx| m.set_crop(id, Crop::default(), cx)).ok();
        for state in self.crop.iter().flatten() {
            state.update(cx, |s, cx| s.set_value("0", window, cx));
        }
        self.reload_rect(window, cx);
    }

    /// Tras «ajustar» o «centrar», refleja en los campos la geometría resultante.
    fn reload_rect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(main) = self.main.upgrade() else { return };
        let Some(source) = main.read(cx).source(self.source_id) else { return };
        for (state, value) in self.rect.iter().zip([source.x, source.y, source.w, source.h]) {
            state.update(cx, |s, cx| s.set_value(format!("{value:.0}"), window, cx));
        }
    }

    /// Cambios de la cuenta atrás que no pasan por un campo de texto (botones, menús).
    fn update_countdown(&mut self, edit: impl FnOnce(&mut Countdown), window: &mut Window, cx: &mut Context<Self>) {
        let id = self.source_id;
        let resized = self.main.update(cx, |m, cx| m.edit_countdown(id, edit, cx)).unwrap_or(false);
        if resized {
            self.reload_rect(window, cx);
        }
        cx.notify();
    }

    fn set_duration(&mut self, secs: u64, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(fields) = &self.countdown {
            for (state, value) in fields.duration.iter().zip([secs / 3600, (secs / 60) % 60, secs % 60]) {
                state.update(cx, |s, cx| s.set_value(value.to_string(), window, cx));
            }
        }
        self.update_countdown(move |c| c.duration_secs = secs, window, cx);
    }

    fn countdown_rows(&self, c: &Countdown, cx: &Context<Self>) -> Vec<Div> {
        let (Some(f), Some(size), Some(color)) = (&self.countdown, &self.font_size, &self.color) else {
            return Vec::new();
        };
        let app: &App = cx;
        let muted = app.theme().muted_foreground;
        let editor = cx.entity().downgrade();
        let now = now_ms();
        let clock = c.clock_text(now);
        let (status, toggle_label, toggle_icon) = match c.state {
            CountdownState::Stopped => (format!("Parada · {clock}"), "Iniciar", AppIcon::Play),
            _ if c.is_finished(now) => ("Terminada".to_string(), "Volver a empezar", AppIcon::Play),
            CountdownState::Running { .. } => (format!("En marcha · {clock}"), "Pausar", AppIcon::Pause),
            CountdownState::Paused { .. } => (format!("En pausa · {clock}"), "Reanudar", AppIcon::Play),
        };
        let stopped = c.state == CountdownState::Stopped;
        let unit = |label: &'static str| div().text_xs().text_color(muted).child(label);
        let presets = [1u64, 5, 10, 15, 30].map(|min| {
            Button::new(("countdown-preset", min as usize)).xsmall().ghost().label(format!("{min} min")).on_click(
                cx.listener(move |this, _: &ClickEvent, window, cx| this.set_duration(min * 60, window, cx)),
            )
        });
        let style = &c.style;
        vec![
            row(
                "Duración",
                v_flex()
                    .gap_1()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(Input::new(&f.duration[0]).suffix(unit("h")))
                            .child(Input::new(&f.duration[1]).suffix(unit("min")))
                            .child(Input::new(&f.duration[2]).suffix(unit("s"))),
                    )
                    .child(h_flex().gap_1().children(presets))
                    .when(!stopped, |el| {
                        el.child(div().text_xs().text_color(muted).child("La nueva duración se aplica al reiniciar."))
                    }),
                app,
            ),
            row(
                "Control",
                h_flex()
                    .gap_2()
                    .child(
                        Button::new("countdown-toggle").small().primary().icon(toggle_icon.icon()).label(toggle_label).on_click(
                            cx.listener(|this, _: &ClickEvent, window, cx| {
                                let now = now_ms();
                                this.update_countdown(move |c| c.toggle(now), window, cx);
                            }),
                        ),
                    )
                    .child(
                        Button::new("countdown-reset")
                            .small()
                            .outline()
                            .icon(AppIcon::RotateCcw.icon())
                            .label("Reiniciar")
                            .disabled(stopped)
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.update_countdown(Countdown::reset, window, cx)
                            })),
                    )
                    .child(div().flex_1().text_sm().text_right().child(status)),
                app,
            ),
            row(
                "Al mostrar",
                v_flex()
                    .gap_2()
                    .child(
                        Switch::new("countdown-auto-start")
                            .small()
                            .label("Iniciar automáticamente al mostrar")
                            .checked(c.auto_start)
                            .on_change(cx.listener(|this, on: &bool, window, cx| {
                                let on = *on;
                                this.update_countdown(move |c| c.auto_start = on, window, cx);
                            })),
                    )
                    .child(
                        Switch::new("countdown-auto-reset")
                            .small()
                            .label("Reiniciar automáticamente al mostrar")
                            .checked(c.auto_reset)
                            .on_change(cx.listener(|this, on: &bool, window, cx| {
                                let on = *on;
                                this.update_countdown(move |c| c.auto_reset = on, window, cx);
                            })),
                    ),
                app,
            ),
            row("Texto antes", Input::new(&f.prefix), app),
            row("Al terminar", Input::new(&f.end_text), app),
            row(
                "Formato",
                countdown_picker(
                    "countdown-format",
                    editor.clone(),
                    CountdownFormat::ALL.map(|v| (v.label(), v)).to_vec(),
                    style.format,
                    |c, v| c.style.format = v,
                ),
                app,
            ),
            row(
                "Letra",
                h_flex()
                    .gap_2()
                    .child(countdown_picker(
                        "countdown-font",
                        editor.clone(),
                        CountdownFont::ALL.map(|v| (v.label(), v)).to_vec(),
                        style.font,
                        |c, v| c.style.font = v,
                    ))
                    .child(countdown_picker(
                        "countdown-weight",
                        editor,
                        CountdownWeight::ALL.map(|v| (v.label(), v)).to_vec(),
                        style.weight,
                        |c, v| c.style.weight = v,
                    ))
                    .child(div().w(px(110.)).flex_none().child(Input::new(size).suffix(unit("px")))),
                app,
            ),
            color_row("Color", color, app),
            row(
                "Fondo",
                v_flex()
                    .gap_2()
                    .child(
                        h_flex()
                            .gap_2()
                            .child(Switch::new("countdown-bg").small().checked(style.background).on_change(cx.listener(
                                |this, on: &bool, window, cx| {
                                    let on = *on;
                                    this.update_countdown(move |c| c.style.background = on, window, cx);
                                },
                            )))
                            .child(div().text_xs().text_color(muted).child(if style.background {
                                "Caja redondeada detrás del texto"
                            } else {
                                "Sin fondo"
                            })),
                    )
                    .when(style.background, |el| {
                        el.child(color_input(&f.bg_color, app))
                            .child(
                                h_flex()
                                    .gap_3()
                                    .child(div().flex_1().child(Slider::new(&f.bg_opacity)))
                                    .child(div().w(px(40.)).text_xs().child(format!("{:.0} %", style.bg_opacity * 100.))),
                            )
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(Input::new(&f.bg_radius).prefix(unit("Radio")).suffix(unit("px")))
                                    .child(Input::new(&f.bg_padding).prefix(unit("Margen")).suffix(unit("px"))),
                            )
                    }),
                app,
            ),
        ]
    }
}

/// Desplegable para elegir un valor de estilo de la cuenta atrás.
fn countdown_picker<T: Copy + PartialEq + 'static>(
    id: &'static str,
    editor: WeakEntity<SourceEditor>,
    options: Vec<(&'static str, T)>,
    current: T,
    set: fn(&mut Countdown, T),
) -> AnyElement {
    let label = options.iter().find(|(_, v)| *v == current).map(|(l, _)| *l).unwrap_or("—");
    Button::new(id)
        .outline()
        .small()
        .label(label)
        .dropdown_caret(true)
        .dropdown_menu(move |mut menu, _, _| {
            for (label, value) in options.iter().copied() {
                let editor = editor.clone();
                menu = menu.item(PopupMenuItem::new(label).checked(value == current).on_click(move |_, window, cx| {
                    editor.update(cx, |this, cx| this.update_countdown(|c| set(c, value), window, cx)).ok();
                }));
            }
            menu
        })
        .into_any_element()
}

/// Muestra del color + campo hexadecimal (avisa si no es válido).
fn color_input(state: &Entity<InputState>, cx: &App) -> Div {
    let valid = parse_hex_color(&state.read(cx).value());
    let swatch: Option<Hsla> = valid.map(|v| rgb(v).into());
    let theme = cx.theme();
    h_flex()
        .gap_2()
        .child(
            div()
                .size(px(28.))
                .flex_none()
                .rounded(theme.radius)
                .border_1()
                .border_color(theme.border)
                .when_some(swatch, |el, c| el.bg(c)),
        )
        .child(Input::new(state))
        .when(valid.is_none(), |el| el.child(div().text_xs().text_color(palette::warn()).child("Usa #RRGGBB")))
}

fn color_row(label: &'static str, state: &Entity<InputState>, cx: &App) -> Div {
    row(label, color_input(state, cx), cx)
}

fn row(label: &'static str, control: impl IntoElement, cx: &App) -> Div {
    h_flex()
        .gap_3()
        .child(div().w(px(96.)).flex_none().text_sm().text_color(cx.theme().muted_foreground).child(label))
        .child(div().flex_1().min_w_0().child(control))
}

impl Render for SourceEditor {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let opacity = self.opacity.read(cx).value().start();
        let id = self.source_id;
        // Una sola copia de la fuente por render (la ventana puede rehacer este
        // diálogo con cada frame del preview).
        let main = self.main.upgrade();
        let current = main.as_ref().and_then(|main| main.read(cx).source(id));
        // Tamaño original y recorte actual, para orientar al usuario.
        let native = main.as_ref().and_then(|main| main.read(cx).engine.native_size(id));
        let crop = current.as_ref().map(|s| s.crop).unwrap_or_default();
        let cropped = !crop.is_empty();
        let crop_hint = match native {
            Some(n) => {
                let (vw, vh) = crop.visible(n);
                format!("Original {:.0}×{:.0} · visible {vw:.0}×{vh:.0}", n.0, n.1)
            }
            None => "Esperando la primera imagen de la fuente…".to_string(),
        };
        let kind = current.as_ref().map(|s| &s.kind);
        // La cuenta atrás tiene su propia sección (incluye tamaño y color de letra).
        let countdown = match kind {
            Some(SourceKind::Countdown(c)) if self.countdown.is_some() => Some(c),
            _ => None,
        };
        let is_countdown = countdown.is_some();
        let video = match kind {
            Some(SourceKind::Video { looping, muted, .. }) => Some((*looping, *muted)),
            _ => None,
        };
        let countdown_rows = countdown.map(|c| self.countdown_rows(c, cx)).unwrap_or_default();
        let browser_rows = match kind {
            Some(SourceKind::Browser(b)) => self.browser_rows(b, cx),
            _ => Vec::new(),
        };
        let effect_rows = current.as_ref().map(|s| self.effect_rows(&s.kind, &s.effects, cx)).unwrap_or_default();
        let device_row = match kind {
            Some(SourceKind::Camera { device_id }) => Some(self.camera_row(device_id, cx)),
            Some(SourceKind::Display { display_id, show_cursor }) => Some(self.screen_row(*display_id, *show_cursor, cx)),
            _ => None,
        };
        let app: &App = cx;
        v_flex()
            .gap_3()
            .child(row("Nombre", Input::new(&self.name), app))
            .children(device_row)
            .children(countdown_rows)
            .when_some(self.text.as_ref(), |el, text| el.child(row("Texto", Input::new(text), app)))
            .when(!is_countdown, |el| {
                el.when_some(self.font_size.as_ref(), |el, size| el.child(row("Tamaño (px)", Input::new(size), app)))
                    .when_some(self.color.as_ref(), |el, color| el.child(color_row("Color", color, app)))
            })
            .when_some(self.path.as_ref(), |el, path| el.child(row("Archivo", Input::new(path), app)))
            .children(browser_rows)
            .when_some(video, |el, (looping, muted)| {
                el.child(row(
                    "Reproducción",
                    h_flex()
                        .gap_4()
                        .child(Switch::new("video-loop").small().label("Repetir en bucle").checked(looping).on_change(
                            cx.listener(move |this, on: &bool, _, cx| {
                                let on = *on;
                                this.update_video(cx, |looping, _| *looping = on);
                            }),
                        ))
                        .child(Switch::new("video-mute").small().label("Silenciar audio").checked(muted).on_change(
                            cx.listener(move |this, on: &bool, _, cx| {
                                let on = *on;
                                this.update_video(cx, |_, muted| *muted = on);
                            }),
                        )),
                    app,
                ))
            })
            .child(row(
                "Posición",
                h_flex().gap_2().child(Input::new(&self.rect[0]).prefix(div().text_xs().child("X"))).child(
                    Input::new(&self.rect[1]).prefix(div().text_xs().child("Y")),
                ),
                app,
            ))
            .child(row(
                "Tamaño",
                h_flex().gap_2().child(Input::new(&self.rect[2]).prefix(div().text_xs().child("An"))).child(
                    Input::new(&self.rect[3]).prefix(div().text_xs().child("Al")),
                ),
                app,
            ))
            .when_some(self.crop.as_ref(), |el, [left, top, right, bottom]| {
                let muted = app.theme().muted_foreground;
                el.child(row(
                    "Recorte (px)",
                    v_flex()
                        .gap_1()
                        .child(
                            h_flex()
                                .gap_2()
                                .child(Input::new(left).prefix(div().text_xs().child("Izq")))
                                .child(Input::new(top).prefix(div().text_xs().child("Arr")))
                                .child(Input::new(right).prefix(div().text_xs().child("Der")))
                                .child(Input::new(bottom).prefix(div().text_xs().child("Abj"))),
                        )
                        .child(div().text_xs().text_color(muted).child(crop_hint))
                        .child(
                            div()
                                .text_xs()
                                .text_color(muted)
                                .child("En el preview: arrastra los tiradores laterales, o ⌥ + esquina."),
                        ),
                    app,
                ))
            })
            .child(row(
                "Opacidad",
                h_flex()
                    .gap_3()
                    .child(div().flex_1().child(Slider::new(&self.opacity)))
                    .child(div().w(px(40.)).text_xs().child(format!("{:.0} %", opacity * 100.))),
                app,
            ))
            .children(effect_rows)
            .child(row(
                "Ajuste",
                h_flex()
                    .gap_2()
                    .child(Button::new("fit").small().outline().label("Ajustar al lienzo").on_click(cx.listener(
                        move |this, _: &ClickEvent, window, cx| {
                            this.main.update(cx, |m, cx| m.fit_to_canvas(id, cx)).ok();
                            this.reload_rect(window, cx);
                        },
                    )))
                    .child(Button::new("center").small().outline().label("Centrar").on_click(cx.listener(
                        move |this, _: &ClickEvent, window, cx| {
                            this.main.update(cx, |m, cx| m.center_source(id, cx)).ok();
                            this.reload_rect(window, cx);
                        },
                    )))
                    .when(is_countdown, |el| {
                        el.child(
                            Button::new("actual-size")
                                .small()
                                .outline()
                                .label("Tamaño real")
                                .tooltip("Caja al tamaño de la letra (1:1), sin escalar")
                                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                                    this.main.update(cx, |m, cx| m.countdown_actual_size(id, cx)).ok();
                                    this.reload_rect(window, cx);
                                })),
                        )
                    })
                    .when(self.crop.is_some(), |el| {
                        el.child(
                            Button::new("reset-crop")
                                .small()
                                .outline()
                                .label("Quitar recorte")
                                .disabled(!cropped)
                                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.reset_crop(window, cx))),
                        )
                    }),
                app,
            ))
    }
}

pub fn edit_source(m: &mut MainView, id: u64, window: &mut Window, cx: &mut Context<MainView>) {
    let main = cx.entity().downgrade();
    let Some(source) = m.source(id) else { return };
    let title = format!("{} · {}", source.kind.type_label(), source.name);
    let entity = cx.new(|cx| SourceEditor::new(m, id, source, main, window, cx));
    // Cacheado: la capa de diálogos se rehace con cada frame del preview.
    let body = cx.new(|_| super::measured::Measured::new(entity));
    window.open_dialog(cx, move |dialog, _, cx| {
        dialog
            .title(title.clone())
            .w(px(520.))
            .child(div().max_h(px(560.)).overflow_y_scrollbar().child(super::measured::Measured::element(&body, cx)))
            .footer(DialogFooter::new().child(DialogClose::new().trigger(|b: Button| b.primary().label("Hecho"))))
    });
}

#[cfg(test)]
mod tests {
    use super::{DisplayInfo, HashMap, label_screens};

    fn display(id: u32, width: u32, height: u32) -> DisplayInfo {
        DisplayInfo { id, width, height }
    }

    #[test]
    fn screens_take_macos_names_and_number_duplicates() {
        let displays = [display(34, 1024, 600), display(4, 1920, 1080), display(5, 1920, 1080), display(9, 800, 600)];
        let names = HashMap::from([(34, "Elgato Prompter".to_string()), (4, "DELL P2419H".into()), (5, "DELL P2419H".into())]);
        let screens = label_screens(&displays, &names, 4);
        let titles: Vec<&str> = screens.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(titles, ["Elgato Prompter", "DELL P2419H (1)", "DELL P2419H (2)", "Pantalla 4"]);
        assert_eq!(screens[1].detail, "1920×1080 puntos · principal");
        assert_eq!(screens[0].detail, "1024×600 puntos");
    }
}
