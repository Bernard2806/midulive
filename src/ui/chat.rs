//! Chat combinado (Twitch + YouTube) y el mensaje que se muestra en el directo.
//! Twitch y YouTube añaden aquí sus mensajes; el panel lateral los pinta.

use super::main_view::MainView;
use super::twitch::Twitch;
use super::{AppIcon, palette};
use crate::config::{ChatHighlight, Platform};
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::message_scroller::MessageScrollerState;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, h_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use std::collections::VecDeque;

/// Mensajes que se conservan (los más antiguos se descartan).
const MAX_LINES: usize = 500;
pub(super) const EVENT_BATCH: usize = 64;

/// Los lectores de red esperan si la interfaz se retrasa; cada evento mantiene
/// su orden, también los borrados de moderación y los cambios de sesión.
pub(super) fn events<T>() -> (async_channel::Sender<T>, async_channel::Receiver<T>) {
    async_channel::bounded(MAX_LINES)
}

pub type BadgeKey = (String, String);

#[derive(Clone, Debug, PartialEq)]
pub enum Badge {
    /// Insignia de Twitch: se pinta con su imagen.
    Twitch(BadgeKey),
    Owner,
    Moderator,
    Member,
    Verified,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub platform: Platform,
    pub id: String,
    /// Login en Twitch, id de canal en YouTube: identifica al autor para borrar sus mensajes.
    pub author: String,
    pub name: String,
    pub color: Option<u32>,
    pub text: String,
    /// `/me` de Twitch: el texto va en cursiva y en el color del autor.
    pub action: bool,
    pub badges: Vec<Badge>,
    /// Super Chat de YouTube: importe ya formateado.
    pub amount: Option<String>,
}

pub enum Line {
    Message(Message),
    Notice(String),
    Error(String),
}

pub struct ChatLine {
    /// Identificador estable de la línea (para marcar la que está en el directo).
    pub key: u64,
    pub line: Line,
    pub deleted: bool,
}

pub struct Chat {
    main: WeakEntity<MainView>,
    lines: VecDeque<ChatLine>,
    next_key: u64,
    pub scroller: Entity<MessageScrollerState>,
    /// Línea que se muestra ahora en el directo.
    pub on_stream: Option<u64>,
    /// Copia de ese mensaje: en un chat con mucho movimiento la línea sale del
    /// historial enseguida, pero sigue en el directo (y moderarla debe quitarlo).
    on_stream_copy: Option<Message>,
}

impl Chat {
    pub fn new(main: WeakEntity<MainView>, cx: &mut Context<Self>) -> Self {
        Self {
            main,
            lines: VecDeque::new(),
            next_key: 1,
            scroller: cx.new(|cx| MessageScrollerState::new(0, cx)),
            on_stream: None,
            on_stream_copy: None,
        }
    }

    pub fn lines(&self) -> &VecDeque<ChatLine> {
        &self.lines
    }

    pub fn push(&mut self, line: Line, cx: &mut Context<Self>) {
        self.push_batch(std::iter::once(line), cx);
    }

    /// Añade varios mensajes en una sola operación sobre la lista virtual y un
    /// único `notify` (evita O(N) re-mediciones y notificaciones en raids).
    pub fn push_batch(&mut self, incoming: impl IntoIterator<Item = Line>, cx: &mut Context<Self>) {
        let mut added = 0usize;
        for line in incoming {
            let key = self.next_key;
            self.next_key += 1;
            self.lines.push_back(ChatLine { key, line, deleted: false });
            added += 1;
        }
        if added == 0 {
            return;
        }
        // Si entran más de `MAX_LINES` de golpe, parte de los nuevos ya caen por el principio.
        let prev_len = self.lines.len() - added;
        let total_overflow = self.lines.len().saturating_sub(MAX_LINES);
        for _ in 0..total_overflow {
            self.lines.pop_front();
        }
        let removed_from_prev = total_overflow.min(prev_len);
        let net_added = self.lines.len() - (prev_len - removed_from_prev);
        self.scroller.update(cx, |s, cx| {
            if removed_from_prev > 0 {
                s.splice(0..removed_from_prev, 0, cx);
            }
            if net_added > 0 {
                s.append(net_added, cx);
            }
        });
        cx.notify();
    }

    /// Marca como eliminados los mensajes que cumplen `matches`.
    pub fn mark_deleted(&mut self, matches: impl Fn(&Message) -> bool, cx: &mut Context<Self>) {
        let mut changed = Vec::new();
        for (ix, line) in self.lines.iter_mut().enumerate() {
            if let Line::Message(message) = &line.line
                && !line.deleted
                && matches(message)
            {
                line.deleted = true;
                changed.push((ix, line.key));
            }
        }
        // Un mensaje borrado por moderación deja de verse también en el directo.
        if changed.iter().any(|(_, key)| Some(*key) == self.on_stream) || self.on_stream_copy.as_ref().is_some_and(&matches) {
            self.hide_on_stream(cx);
        }
        self.scroller.update(cx, |s, cx| {
            for (ix, _) in changed {
                s.remeasure_items(ix..ix + 1, cx);
            }
        });
        cx.notify();
    }

    /// Quita los mensajes de una plataforma (al desconectarla).
    pub fn remove_platform(&mut self, platform: Platform, cx: &mut Context<Self>) {
        let before = self.lines.len();
        self.lines.retain(|line| !matches!(&line.line, Line::Message(m) if m.platform == platform));
        if self.lines.len() != before {
            if self.on_stream_copy.as_ref().is_some_and(|m| m.platform == platform) {
                self.hide_on_stream(cx);
            }
            let count = self.lines.len();
            self.scroller.update(cx, |s, cx| s.reset(count, cx));
            cx.notify();
        }
    }

    /// Muestra la línea en el directo, o la quita si ya estaba.
    pub fn toggle_on_stream(&mut self, key: u64, cx: &mut Context<Self>) {
        if self.on_stream == Some(key) {
            self.hide_on_stream(cx);
            return;
        }
        let Some(Line::Message(message)) = self.lines.iter().find(|l| l.key == key && !l.deleted).map(|l| &l.line) else {
            return;
        };
        let highlight = ChatHighlight { name: message.name.clone(), color: rgb_of(name_color(message)), text: message.text.clone() };
        self.on_stream = Some(key);
        self.on_stream_copy = Some(message.clone());
        if let Some(main) = self.main.upgrade() {
            main.update(cx, |m, cx| m.show_chat_highlight(Some(highlight), cx));
        }
        cx.notify();
    }

    pub fn hide_on_stream(&mut self, cx: &mut Context<Self>) {
        self.on_stream_copy = None;
        if self.on_stream.take().is_some()
            && let Some(main) = self.main.upgrade()
        {
            main.update(cx, |m, cx| m.show_chat_highlight(None, cx));
        }
        cx.notify();
    }

    pub fn on_stream_message(&self) -> Option<&Message> {
        self.on_stream_copy.as_ref()
    }
}

fn rgb_of(color: Hsla) -> u32 {
    let c = color.to_rgb();
    let channel = |v: f32| (v.clamp(0.0, 1.0) * 255.0).round() as u32;
    channel(c.r) << 16 | channel(c.g) << 8 | channel(c.b)
}

/// Color del nombre: el elegido en Twitch o el del rango en YouTube; si no, uno
/// estable por autor. Se aclara para que se lea sobre el fondo oscuro.
pub fn name_color(message: &Message) -> Hsla {
    const DEFAULTS: [u32; 8] = [0xFF4A80, 0x8A5CFF, 0x1E90FF, 0x2EC4B6, 0x9ACD32, 0xFF7F50, 0xDAA520, 0xFF69B4];
    let role = || {
        message.badges.iter().find_map(|b| match b {
            Badge::Owner => Some(0xFFD600),
            Badge::Moderator => Some(0x5E84F1),
            Badge::Member => Some(0x2BA640),
            _ => None,
        })
    };
    let rgb_value = message.color.or_else(role).unwrap_or_else(|| {
        let hash = message.author.bytes().fold(0u32, |h, b| h.wrapping_mul(31).wrapping_add(b as u32));
        DEFAULTS[hash as usize % DEFAULTS.len()]
    });
    let mut color: Hsla = rgb(rgb_value).into();
    color.l = color.l.max(0.62);
    color
}

fn badge_box(id: usize, tip: String) -> Stateful<Div> {
    div()
        .id(("chat-badge", id))
        .flex()
        .flex_none()
        .mt(px(1.))
        .size(px(18.))
        .items_center()
        .justify_center()
        .when(!tip.is_empty(), |el| el.tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx)))
}

fn role_badge(id: usize, icon: Icon, color: u32, tip: &str) -> AnyElement {
    badge_box(id, tip.into())
        .rounded(px(4.))
        .bg(rgb(color))
        .child(icon.with_size(px(12.)).text_color(gpui_kit::white()))
        .into_any_element()
}

fn badge_element(id: usize, badge: &Badge, twitch: &Twitch) -> Option<AnyElement> {
    Some(match badge {
        Badge::Twitch(key) => {
            let (image, title) = twitch.badge(key)?;
            badge_box(id, title).when_some(image, |el, image| el.child(img(image).size_full())).into_any_element()
        }
        Badge::Owner => role_badge(id, AppIcon::Radio.icon(), 0xCC0000, "Propietario del canal"),
        Badge::Moderator => role_badge(id, AppIcon::Wrench.icon(), 0x5E84F1, "Moderador"),
        Badge::Member => role_badge(id, Icon::new(gpui_kit::component::IconName::Star), 0x2BA640, "Miembro"),
        Badge::Verified => role_badge(id, AppIcon::BadgeCheck.icon(), 0x606060, "Verificado"),
    })
}

fn notice(text: &str, color: Hsla, bg: Hsla) -> AnyElement {
    div().px_2().py_1().rounded(px(4.)).bg(bg).text_xs().text_color(color).child(text.to_string()).into_any_element()
}

/// Fila del chat. Al pasar el ratón por un mensaje aparece el botón para mostrarlo en el directo.
pub fn chat_line(_ix: usize, line: &ChatLine, on_stream: bool, twitch: &Twitch, chat: WeakEntity<Chat>, cx: &App) -> AnyElement {
    let muted = cx.theme().muted_foreground;
    let message = match &line.line {
        Line::Error(text) => return notice(text, palette::live(), palette::live().opacity(0.12)),
        Line::Notice(text) => return notice(text, muted, palette::accent().opacity(0.1)),
        Line::Message(message) => message,
    };
    let color = name_color(message);
    let separator = if message.action { " " } else { ": " };
    let body = if line.deleted { "mensaje eliminado" } else { message.text.as_str() };
    let text = format!("{}{separator}{body}", message.name);
    let name_end = message.name.len();
    let body_range = name_end + separator.len()..text.len();
    let mut highlights =
        vec![(0..name_end, HighlightStyle { color: Some(color), font_weight: Some(FontWeight::BOLD), ..Default::default() })];
    if line.deleted {
        highlights.push((body_range, HighlightStyle { color: Some(muted), font_style: Some(FontStyle::Italic), ..Default::default() }));
    } else if message.action {
        highlights.push((body_range, HighlightStyle { color: Some(color), font_style: Some(FontStyle::Italic), ..Default::default() }));
    }
    let key = line.key;
    let can_show = !line.deleted && !message.text.trim().is_empty();
    let row = h_flex()
        .id(("chat-line", key as usize))
        .group("chat-line")
        .relative()
        .items_start()
        .gap_1()
        .px_1()
        .py_0p5()
        .rounded(px(4.))
        .when(on_stream, |el| el.bg(palette::accent().opacity(0.18)).debug_selector(|| "chat-line-on-stream".into()))
        .hover(|s| s.bg(palette::row_hover()))
        .child(div().flex_none().mt(px(2.)).child(super::platform_logo_sized(message.platform, 14., muted)))
        .children(message.badges.iter().enumerate().filter_map(|(n, badge)| {
            badge_element((key as usize).wrapping_mul(16).wrapping_add(n), badge, twitch)
        }))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_sm()
                .when_some(message.amount.clone(), |el, amount| {
                    el.child(
                        div()
                            .mb_0p5()
                            .px_1p5()
                            .rounded(px(4.))
                            .bg(rgb(0x1E88E5))
                            .text_xs()
                            .font_weight(FontWeight::BOLD)
                            .text_color(gpui_kit::white())
                            .child(format!("Super Chat · {amount}")),
                    )
                })
                .child(StyledText::new(text).with_highlights(highlights)),
        );
    if !can_show {
        return row.into_any_element();
    }
    row.child(
        // Centrado en vertical sobre la fila, sea de una línea o de varias.
        h_flex()
            .absolute()
            .top_0()
            .bottom_0()
            .right(px(2.))
            .items_center()
            .when(!on_stream, |el| el.invisible().group_hover("chat-line", |s| s.visible()))
            .when(on_stream, |el| el.debug_selector(|| "chat-on-stream-button".into()))
            .child(
                Button::new(("chat-on-stream", key as usize))
                    .with_size(px(22.))
                    .map(|b| if on_stream { b.primary() } else { b.outline() })
                    .icon(AppIcon::MonitorUp.icon())
                    .tooltip(if on_stream { "Quitar del directo" } else { "Mostrar en el directo" })
                    .on_click(move |_, _, cx| {
                        chat.update(cx, |c, cx| c.toggle_on_stream(key, cx)).ok();
                    }),
            ),
    )
    .into_any_element()
}

#[cfg(test)]
mod tests {
    use super::*;
    // `gpui_kit::*` también exporta un `test`.
    use core::prelude::v1::test;

    fn message(badges: Vec<Badge>, color: Option<u32>) -> Message {
        Message {
            platform: Platform::YouTube,
            id: "1".into(),
            author: "UC1".into(),
            name: "Ana".into(),
            color,
            text: "hola".into(),
            action: false,
            badges,
            amount: None,
        }
    }

    #[test]
    fn name_colors() {
        // El color propio manda; si no, el del rango; y siempre legible sobre oscuro.
        assert!(name_color(&message(vec![], Some(0x000080))).l >= 0.62);
        let owner = name_color(&message(vec![Badge::Owner], None));
        let member = name_color(&message(vec![Badge::Member], None));
        assert_ne!(rgb_of(owner), rgb_of(member));
        assert_eq!(rgb_of(name_color(&message(vec![], None))), rgb_of(name_color(&message(vec![], None))));
    }
}
