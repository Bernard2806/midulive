//! Chat combinado (Twitch + YouTube) y el mensaje que se muestra en el directo.
//! Twitch y YouTube añaden aquí sus mensajes; el panel lateral los pinta.

use super::main_view::MainView;
use super::twitch::Twitch;
use super::{AppIcon, palette};
use crate::config::{ChatHighlight, ChatMessage, Platform, UiSettings};
use crate::engine::Engine;
use crate::i18n::tr;
use gpui_kit::component::message_scroller::MessageScrollerState;
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme as _, Icon, Sizable as _, h_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use std::collections::{HashMap, VecDeque};
use std::ops::Range;
use std::sync::Arc;
use std::time::Duration;

mod twitch_alerts;

/// Mensajes que se conservan (los más antiguos se descartan).
const MAX_LINES: usize = 500;
pub(super) const EVENT_BATCH: usize = 64;
/// Mensajes de cada plataforma que reciben las fuentes «Chat»: más de los que caben.
const FEED_LINES: usize = 50;

/// Cuando este moderador menciona al canal, quiere avisar de algo: su mensaje se
/// destaca y queda fijado si deja de verse.
const MODERATOR: &str = "pheralb";
const MENTION: &str = "@midudev";
/// Lo que tarda en quitarse solo un aviso fijado, desde que llega.
pub const ALERT_TIME: Duration = Duration::from_secs(120);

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

/// Emoji con imagen dentro del texto de un mensaje.
#[derive(Clone, Debug, PartialEq)]
pub struct Emote {
    /// Qué parte del texto sustituye, en bytes.
    pub range: Range<usize>,
    pub url: String,
}

/// Cabecera de un aviso: suscripción, raid, anuncio…
#[derive(Clone, Debug, PartialEq)]
pub struct Label {
    pub icon: AppIcon,
    pub text: String,
    pub color: u32,
}

#[derive(Clone, Debug, PartialEq)]
pub struct SuperChat {
    /// Importe ya formateado («5,00 €»).
    pub amount: String,
    pub background: u32,
    /// El del texto sobre ese fondo.
    pub color: u32,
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
    pub label: Option<Label>,
    pub super_chat: Option<SuperChat>,
    /// En orden y sin solaparse.
    pub emotes: Vec<Emote>,
    /// URL de la foto del autor (la de Twitch se pide al mostrar el mensaje).
    pub avatar: Option<String>,
}

impl Message {
    /// Aviso del moderador al canal.
    pub fn is_alert(&self) -> bool {
        self.name.trim_start_matches('@').eq_ignore_ascii_case(MODERATOR)
            && self
                .text
                .split(|c: char| !(c.is_alphanumeric() || c == '@' || c == '_'))
                .any(|word| word.eq_ignore_ascii_case(MENTION))
    }
}

/// Imagen de un emoji.
enum Picture {
    Loading,
    /// La del panel y el archivo, para la tarjeta del directo.
    Ready(Arc<Image>, Arc<[u8]>),
    Failed,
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
    engine: Engine,
    lines: VecDeque<ChatLine>,
    next_key: u64,
    pub scroller: Entity<MessageScrollerState>,
    /// Línea que se muestra ahora en el directo.
    pub on_stream: Option<u64>,
    /// Copia de ese mensaje: en un chat con mucho movimiento la línea sale del
    /// historial enseguida, pero sigue en el directo (y moderarla debe quitarlo).
    on_stream_copy: Option<Message>,
    /// Emojis por URL.
    pictures: HashMap<String, Picture>,
    /// Fotos de los autores que han salido en el directo, por `Message::author`.
    avatars: HashMap<String, Arc<[u8]>>,
    /// Avisos del moderador sin descartar, con la clave de su línea.
    alerts: Vec<(u64, Message)>,
    /// Ver `UiSettings::chat_zoom` y `UiSettings::twitch_badges`.
    zoom: i32,
    twitch_badges: bool,
    /// Alertas para las fuentes «Alertas de Twitch».
    twitch_alerts: twitch_alerts::AlertQueue,
}

impl Chat {
    pub fn new(main: WeakEntity<MainView>, engine: Engine, ui: &UiSettings, cx: &mut Context<Self>) -> Self {
        Self {
            main,
            engine,
            lines: VecDeque::new(),
            next_key: 1,
            scroller: cx.new(|cx| MessageScrollerState::new(0, cx)),
            on_stream: None,
            on_stream_copy: None,
            pictures: HashMap::new(),
            avatars: HashMap::new(),
            alerts: Vec::new(),
            zoom: ui.chat_zoom,
            twitch_badges: ui.twitch_badges,
            twitch_alerts: Default::default(),
        }
    }

    pub fn set_look(&mut self, ui: &UiSettings, cx: &mut Context<Self>) {
        self.zoom = ui.chat_zoom;
        self.twitch_badges = ui.twitch_badges;
        self.scroller.update(cx, |s, cx| s.remeasure(cx));
        cx.notify();
    }

    /// Por cuánto se multiplican los tamaños del chat.
    fn scale(&self) -> f32 {
        1. + self.zoom as f32 * 0.1
    }

    pub fn alerts(&self) -> &[(u64, Message)] {
        &self.alerts
    }

    pub fn dismiss_alert(&mut self, key: u64, cx: &mut Context<Self>) {
        self.alerts.retain(|(k, _)| *k != key);
        cx.notify();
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
            if let Line::Message(message) = &line {
                for emote in &message.emotes {
                    self.load_picture(&emote.url, cx);
                }
            }
            let key = self.next_key;
            self.next_key += 1;
            if let Line::Message(message) = &line
                && message.is_alert()
            {
                self.alerts.push((key, message.clone()));
                cx.spawn(async move |this, cx| {
                    cx.background_executor().timer(ALERT_TIME).await;
                    this.update(cx, |this, cx| this.dismiss_alert(key, cx)).ok();
                })
                .detach();
            }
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
        self.update_feeds();
        cx.notify();
    }

    /// Pasa los últimos mensajes a las fuentes «Chat» (que sólo trabajan si se ven).
    fn update_feeds(&self) {
        let mut left = [(Platform::Twitch, FEED_LINES), (Platform::YouTube, FEED_LINES)];
        let mut messages = Vec::new();
        for line in self.lines.iter().rev().filter(|line| !line.deleted) {
            let Line::Message(message) = &line.line else { continue };
            let Some((_, left)) = left.iter_mut().find(|(p, left)| *p == message.platform && *left > 0) else { continue };
            if message.super_chat.is_some() || !message.text.trim().is_empty() {
                *left -= 1;
                messages.push(ChatMessage { platform: message.platform, content: self.highlight(line.key, message) });
            }
        }
        messages.reverse();
        self.engine.set_chat_messages(messages);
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
        self.alerts.retain(|(_, message)| !matches(message));
        // Un mensaje borrado por moderación deja de verse también en el directo.
        if changed.iter().any(|(_, key)| Some(*key) == self.on_stream) || self.on_stream_copy.as_ref().is_some_and(&matches) {
            self.hide_on_stream(cx);
        }
        self.scroller.update(cx, |s, cx| {
            for (ix, _) in changed {
                s.remeasure_items(ix..ix + 1, cx);
            }
        });
        self.update_feeds();
        cx.notify();
    }

    /// Quita los mensajes de una plataforma (al desconectarla).
    pub fn remove_platform(&mut self, platform: Platform, cx: &mut Context<Self>) {
        if platform == Platform::Twitch {
            self.clear_twitch_alerts();
        }
        let before = self.lines.len();
        self.lines.retain(|line| !matches!(&line.line, Line::Message(m) if m.platform == platform));
        if self.lines.len() != before {
            self.alerts.retain(|(_, m)| m.platform != platform);
            if self.on_stream_copy.as_ref().is_some_and(|m| m.platform == platform) {
                self.hide_on_stream(cx);
            }
            let count = self.lines.len();
            self.scroller.update(cx, |s, cx| s.reset(count, cx));
            self.update_feeds();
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
        let message = message.clone();
        self.load_avatar(&message, cx);
        self.on_stream = Some(key);
        self.on_stream_copy = Some(message);
        self.update_on_stream(cx);
        cx.notify();
    }

    /// Pasa al directo el mensaje elegido con las imágenes que ya han llegado.
    fn update_on_stream(&mut self, cx: &mut Context<Self>) {
        let (Some(key), Some(message), Some(main)) = (self.on_stream, &self.on_stream_copy, self.main.upgrade()) else {
            return;
        };
        let avatar = self.avatars.get(&message.author).cloned();
        let highlight = ChatHighlight { avatar, ..self.highlight(key, message) };
        main.update(cx, |m, cx| m.show_chat_highlight(Some(highlight), cx));
    }

    /// El mensaje tal como se pinta en el directo, sin la foto de su autor.
    fn highlight(&self, key: u64, message: &Message) -> ChatHighlight {
        let paid = message.super_chat.as_ref();
        ChatHighlight {
            key,
            name: paid.map_or_else(|| message.name.clone(), |paid| format!("{} · {}", message.name, paid.amount)),
            color: paid.map_or_else(|| rgb_of(name_color(message)), |paid| paid.color),
            background: paid.map(|paid| paid.background),
            text: message.text.clone(),
            avatar: None,
            emotes: message
                .emotes
                .iter()
                .filter_map(|emote| match self.pictures.get(&emote.url)? {
                    Picture::Ready(_, file) => Some((emote.range.clone(), file.clone())),
                    // Sin bytes: se deja el hueco.
                    Picture::Loading => Some((emote.range.clone(), Arc::default())),
                    Picture::Failed => None,
                })
                .collect(),
        }
    }

    /// Descarga la imagen de un emoji la primera vez que aparece.
    fn load_picture(&mut self, url: &str, cx: &mut Context<Self>) {
        if self.pictures.contains_key(url) {
            return;
        }
        self.pictures.insert(url.to_string(), Picture::Loading);
        let url = url.to_string();
        cx.spawn(async move |this, cx| {
            let file = super::twitch::download_image(url.clone()).await;
            this.update(cx, |this, cx| {
                let picture = file.and_then(|file| {
                    let format = image_format(&file).ok_or_else(|| anyhow::anyhow!("formato desconocido"))?;
                    Ok(Picture::Ready(Arc::new(Image::from_bytes(format, file.clone())), file.into()))
                });
                let picture = picture.unwrap_or_else(|e| {
                    log::warn!("Emoji del chat: {e:#}");
                    // Se queda su texto, que ocupa otro ancho.
                    this.scroller.update(cx, |s, cx| s.remeasure(cx));
                    Picture::Failed
                });
                this.pictures.insert(url.clone(), picture);
                if this.on_stream_copy.as_ref().is_some_and(|m| m.emotes.iter().any(|e| e.url == url)) {
                    this.update_on_stream(cx);
                }
                this.refresh_twitch_alert(|_, emotes| emotes.iter().any(|e| e.url == url));
                this.update_feeds();
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    /// Descarga la foto del autor del mensaje que se va a mostrar en el directo.
    fn load_avatar(&mut self, message: &Message, cx: &mut Context<Self>) {
        if self.avatars.contains_key(&message.author) {
            return;
        }
        let twitch = match message.platform {
            Platform::Twitch => self.main.upgrade().and_then(|m| m.read(cx).twitch.read(cx).client()),
            _ => None,
        };
        let (url, author) = (message.avatar.clone(), message.author.clone());
        if url.is_none() && twitch.is_none() {
            return;
        }
        cx.spawn(async move |this, cx| {
            let login = author.clone();
            let file = async {
                let url = match (url, twitch) {
                    (Some(url), _) => url,
                    (None, Some(client)) => super::twitch::blocking(move || client.avatar(&login)).await?,
                    (None, None) => anyhow::bail!("sin foto"),
                };
                super::twitch::download_image(url).await
            };
            match file.await {
                Ok(file) => {
                    this.update(cx, |this, cx| {
                        this.avatars.insert(author.clone(), file.into());
                        if this.on_stream_copy.as_ref().is_some_and(|m| m.author == author) {
                            this.update_on_stream(cx);
                        }
                        this.refresh_twitch_alert(|login, _| login == author);
                    })
                    .ok();
                }
                Err(e) => log::warn!("Avatar del chat: {e:#}"),
            }
        })
        .detach();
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
}

fn image_format(file: &[u8]) -> Option<ImageFormat> {
    Some(match file {
        [0x89, b'P', b'N', b'G', ..] => ImageFormat::Png,
        [0xFF, 0xD8, ..] => ImageFormat::Jpeg,
        [b'G', b'I', b'F', ..] => ImageFormat::Gif,
        [b'R', b'I', b'F', b'F', _, _, _, _, b'W', b'E', b'B', b'P', ..] => ImageFormat::Webp,
        _ => return None,
    })
}

/// Las palabras de `text`, como intervalos en bytes.
pub fn words(text: &str) -> impl Iterator<Item = Range<usize>> {
    text.split_whitespace().map(|word| {
        let start = word.as_ptr() as usize - text.as_ptr() as usize;
        start..start + word.len()
    })
}

/// Terminaciones que cuentan como enlace aunque no lleven `https://`.
const LINK_ENDINGS: [&str; 18] = [
    "com", "net", "org", "dev", "io", "es", "tv", "gg", "app", "ai", "co", "me", "be", "ly", "sh", "xyz", "info", "eu",
];

/// Enlace dentro de una palabra: qué parte ocupa (sin la puntuación que lo
/// rodea) y la dirección que abre.
fn find_link(word: &str) -> Option<(Range<usize>, String)> {
    let start = word.len() - word.trim_start_matches(['(', '[', '<', '"', '\'', '«', '¡', '¿']).len();
    let mut label = word[start..].trim_end_matches(['.', ',', ';', ':', '!', '?', ']', '>', '"', '\'', '»']);
    if !label.contains('(') {
        label = label.trim_end_matches([')', '.', ',']);
    }
    let lower = label.to_ascii_lowercase();
    let (rest, url) = match lower.strip_prefix("https://").or_else(|| lower.strip_prefix("http://")) {
        Some(rest) => (rest, label.to_string()),
        None => (lower.as_str(), format!("https://{label}")),
    };
    let host = rest.split(['/', '?', '#']).next()?;
    let (name, ending) = host.split(':').next()?.rsplit_once('.')?;
    let valid = |part: &str| !part.is_empty() && part.chars().all(|c| c.is_alphanumeric() || c == '-');
    let explicit = rest.len() != lower.len() || host.starts_with("www.");
    (name.split('.').all(valid) && valid(ending) && (explicit || LINK_ENDINGS.contains(&ending)))
        .then(|| (start..start + label.len(), url))
}

/// Trozo de un mensaje con enlaces o emojis: cada uno se pinta por separado.
#[derive(Debug, PartialEq)]
enum Piece<'a> {
    Text(&'a str),
    Link(&'a str, String),
    /// Con el texto al que sustituye.
    Emote(&'a str, &'a str),
}

/// Los trozos de un texto, cada uno con si le sigue un espacio. Las palabras
/// van sueltas para que el texto se parta en líneas.
fn pieces<'a>(text: &'a str, emotes: &'a [Emote]) -> Vec<(Piece<'a>, bool)> {
    fn add_text<'a>(out: &mut Vec<(Piece<'a>, bool)>, part: &'a str) {
        if part.starts_with(char::is_whitespace)
            && let Some(last) = out.last_mut()
        {
            last.1 = true;
        }
        for word in part.split_whitespace() {
            match find_link(word) {
                Some((at, url)) => {
                    let around = [Piece::Text(&word[..at.start]), Piece::Link(&word[at.clone()], url), Piece::Text(&word[at.end..])];
                    out.extend(around.into_iter().filter(|p| *p != Piece::Text("")).map(|p| (p, false)));
                }
                None => out.push((Piece::Text(word), false)),
            }
            if let Some(last) = out.last_mut() {
                last.1 = true;
            }
        }
        if !part.ends_with(char::is_whitespace)
            && let Some(last) = out.last_mut()
        {
            last.1 = false;
        }
    }
    let mut out = Vec::new();
    let mut at = 0;
    for emote in emotes {
        let Some(code) = text.get(emote.range.clone()).filter(|_| emote.range.start >= at) else { continue };
        if emote.range.start > at {
            add_text(&mut out, &text[at..emote.range.start]);
        }
        out.push((Piece::Emote(code, &emote.url), false));
        at = emote.range.end;
    }
    if at < text.len() {
        add_text(&mut out, &text[at..]);
    }
    out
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

fn badge_box(id: usize, tip: String, scale: f32) -> Stateful<Div> {
    div()
        .id(("chat-badge", id))
        .flex()
        .flex_none()
        // Más alta que la línea: centrada con ella.
        .mt(px(-scale))
        .size(px(18. * scale))
        .items_center()
        .justify_center()
        .when(!tip.is_empty(), |el| el.tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx)))
}

fn badge_element(id: usize, badge: &Badge, twitch: &Twitch, scale: f32) -> Option<AnyElement> {
    let role = |icon: Icon, color: u32, tip: &str| {
        badge_box(id, tip.into(), scale)
            .rounded(px(4.))
            .bg(rgb(color))
            .child(icon.with_size(px(12. * scale)).text_color(gpui_kit::white()))
            .into_any_element()
    };
    Some(match badge {
        Badge::Twitch(key) => {
            let (image, title) = twitch.badge(key)?;
            badge_box(id, title, scale).when_some(image, |el, image| el.child(img(image).size_full())).into_any_element()
        }
        Badge::Owner => role(AppIcon::Radio.icon(), 0xCC0000, tr("Propietario del canal", "Channel owner")),
        Badge::Moderator => role(AppIcon::Wrench.icon(), 0x5E84F1, tr("Moderador", "Moderator")),
        Badge::Member => role(Icon::new(gpui_kit::component::IconName::Star), 0x2BA640, tr("Miembro", "Member")),
        Badge::Verified => role(AppIcon::BadgeCheck.icon(), 0x606060, tr("Verificado", "Verified")),
    })
}

/// Tamaños de letra del chat: el de los mensajes y el de avisos y cabeceras.
fn text_size(scale: f32) -> Rems {
    rems(0.875 * scale)
}

fn small_text_size(scale: f32) -> Rems {
    rems(0.75 * scale)
}

/// Interlineado del chat. El de GPUI (1,618) separa las líneas de un mensaje casi tanto como
/// los mensajes entre sí.
fn line_height() -> DefiniteLength {
    relative(1.4)
}

fn notice(chat: &Chat, key: u64, text: &str, color: Hsla, bg: Hsla) -> AnyElement {
    let pieces = pieces(text, &[]);
    let links = pieces.iter().any(|(piece, _)| matches!(piece, Piece::Link(..)));
    div()
        .id(("chat-notice", key as usize))
        .px_2()
        .py_1()
        .rounded(px(4.))
        .bg(bg)
        .text_size(small_text_size(chat.scale()))
        .line_height(line_height())
        .text_color(color)
        .map(|el| if links { el.child(rich_text(chat, None, pieces, None, palette::accent())) } else { el.child(text.to_string()) })
        .into_any_element()
}

/// Lo que ocupa un espacio con el tamaño de letra del chat.
const SPACE: f32 = 3.2;

/// Texto con enlaces o emojis, detrás de `name`. Con `action` (`/me`), en cursiva y de ese color.
fn rich_text(chat: &Chat, name: Option<Div>, pieces: Vec<(Piece<'_>, bool)>, action: Option<Hsla>, link: Hsla) -> Div {
    let scale = chat.scale();
    let space_width = px(SPACE * scale);
    let emote_size = px(22. * scale);
    let word = |text: &str| div().max_w_full().child(text.to_string());
    h_flex().flex_wrap().children(name).children(pieces.into_iter().enumerate().map(|(ix, (piece, space))| {
        let el = match piece {
            Piece::Text(text) => word(text).when_some(action, |el, color| el.text_color(color).italic()).into_any_element(),
            Piece::Link(label, url) => word(label)
                .id(("chat-link", ix))
                .debug_selector(|| "chat-link".into())
                .text_color(link)
                .underline()
                .cursor_pointer()
                .on_click(move |_, _, cx| {
                    // El clic es del enlace: no pone el mensaje en el directo.
                    cx.stop_propagation();
                    cx.open_url(&url);
                })
                .into_any_element(),
            Piece::Emote(code, url) => match chat.pictures.get(url) {
                Some(Picture::Ready(image, _)) => {
                    img(image.clone()).size(emote_size).object_fit(ObjectFit::Contain).into_any_element()
                }
                Some(Picture::Loading) => div().size(emote_size).into_any_element(),
                Some(Picture::Failed) | None => word(code).into_any_element(),
            },
        };
        div().max_w_full().when(space, |d| d.mr(space_width)).child(el)
    }))
}

/// Nombre del autor y texto de un mensaje.
fn message_text(chat: &Chat, message: &Message, deleted: bool, muted: Hsla) -> AnyElement {
    // Sobre el fondo de un Super Chat todo va de su color.
    let paid: Option<Hsla> = message.super_chat.as_ref().filter(|_| !deleted).map(|paid| rgb(paid.color).into());
    let color = paid.unwrap_or_else(|| name_color(message));
    let body = if deleted { tr("mensaje eliminado", "message deleted") } else { message.text.as_str() };
    let separator = match message.action {
        _ if body.is_empty() => "",
        true => " ",
        false => ": ",
    };
    // Con enlaces o emojis, cada trozo es un elemento; el resto, un solo texto.
    let pieces = if deleted { Vec::new() } else { pieces(body, &message.emotes) };
    if pieces.iter().any(|(piece, _)| !matches!(piece, Piece::Text(_))) {
        let name = format!("{}{}", message.name, separator.trim_end());
        let name = div().max_w_full().mr(px(SPACE * chat.scale())).text_color(color).font_weight(FontWeight::BOLD).child(name);
        let link = paid.unwrap_or(palette::accent());
        return rich_text(chat, Some(name), pieces, message.action.then_some(color), link).into_any_element();
    }
    let text = format!("{}{separator}{body}", message.name);
    let name_end = message.name.len();
    let body_range = name_end + separator.len()..text.len();
    let mut highlights =
        vec![(0..name_end, HighlightStyle { color: Some(color), font_weight: Some(FontWeight::BOLD), ..Default::default() })];
    if deleted || message.action {
        let color = if deleted { muted } else { color };
        highlights.push((body_range, HighlightStyle { color: Some(color), font_style: Some(FontStyle::Italic), ..Default::default() }));
    }
    StyledText::new(text).with_highlights(highlights).into_any_element()
}

/// Fila del chat. Un clic en cualquier punto del mensaje lo muestra en el directo (u otro lo quita).
pub fn chat_line(chat: &Chat, line: &ChatLine, twitch: &Twitch, handle: WeakEntity<Chat>, cx: &App) -> AnyElement {
    let on_stream = chat.on_stream == Some(line.key);
    let scale = chat.scale();
    let muted = cx.theme().muted_foreground;
    let message = match &line.line {
        Line::Error(text) => return notice(chat, line.key, text, palette::live(), palette::live().opacity(0.12)),
        Line::Notice(text) => return notice(chat, line.key, text, muted, palette::accent().opacity(0.1)),
        Line::Message(message) => message,
    };
    let label = message.label.as_ref().filter(|_| !line.deleted);
    let paid = message.super_chat.as_ref().filter(|_| !line.deleted);
    // Los avisos del moderador y los mensajes especiales van sobre un fondo de su color.
    let tint: Option<Hsla> = match label {
        _ if !line.deleted && message.is_alert() => Some(palette::warn()),
        label => label.map(|label| rgb(label.color).into()),
    };
    let key = line.key;
    let can_show = !line.deleted && (paid.is_some() || !message.text.trim().is_empty());
    let row = h_flex()
        .id(("chat-line", key as usize))
        .group("chat-line")
        .relative()
        .items_start()
        .gap_1()
        .px_1()
        .py_1()
        .rounded(px(4.))
        .line_height(line_height())
        .when_some(tint, |el, color| el.border_l_2().border_color(color).bg(color.opacity(0.14)))
        .when(on_stream, |el| el.bg(palette::accent().opacity(0.18)).debug_selector(|| "chat-line-on-stream".into()))
        // Un Super Chat conserva su color también en el directo.
        .when_some(paid, |el, paid| el.my_0p5().px_2().py_1p5().bg(rgb(paid.background)).text_color(rgb(paid.color)))
        .hover(|s| {
            s.bg(match (paid, tint) {
                (Some(paid), _) => Hsla::from(rgb(paid.background)).opacity(0.9),
                (None, Some(color)) => color.opacity(0.22),
                (None, None) => palette::row_hover(),
            })
        })
        .child(div().flex_none().mt(px(scale)).child(super::platform_logo_sized(message.platform, 14. * scale, muted)))
        .children(message.badges.iter().enumerate().filter_map(|(n, badge)| {
            if matches!(badge, Badge::Twitch(_)) && !chat.twitch_badges {
                return None;
            }
            badge_element((key as usize).wrapping_mul(16).wrapping_add(n), badge, twitch, scale)
        }))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_size(text_size(scale))
                .when_some(paid, |el, paid| {
                    el.child(div().text_size(text_size(scale * 1.25)).font_weight(FontWeight::BOLD).child(paid.amount.clone()))
                })
                .when_some(label, |el, label| {
                    let color: Hsla = rgb(label.color).into();
                    el.child(
                        h_flex()
                            .items_start()
                            .gap_1()
                            .text_size(small_text_size(scale))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(color)
                            .child(label.icon.icon().with_size(px(12. * scale)).mt(px(scale)).text_color(color))
                            .child(div().flex_1().min_w_0().child(label.text.clone())),
                    )
                })
                .child(message_text(chat, message, line.deleted, muted)),
        );
    if !can_show {
        return row.into_any_element();
    }
    row.pr(px(22.))
        .cursor_pointer()
        .on_click(move |_, _, cx| {
            handle.update(cx, |c, cx| c.toggle_on_stream(key, cx)).ok();
        })
        .child(
            // Sólo indica qué hace el clic. Centrado en vertical sobre la fila, sea
            // de una línea o de varias, en el hueco que deja el texto a la derecha.
            h_flex()
                .absolute()
                .top_0()
                .bottom_0()
                .right(px(4.))
                .items_center()
                .when(!on_stream, |el| el.invisible().group_hover("chat-line", |s| s.visible()))
                .when(on_stream, |el| el.debug_selector(|| "chat-on-stream-icon".into()))
                .child(
                    AppIcon::MonitorUp
                        .icon()
                        .with_size(px(14.))
                        .text_color(match paid {
                            Some(paid) => rgb(paid.color).into(),
                            None if on_stream => palette::accent(),
                            None => muted,
                        }),
                ),
        )
        .into_any_element()
}

/// Aviso del moderador fijado sobre el chat. Un clic en cualquier punto lo descarta.
pub fn pinned_alert(chat: &Chat, key: u64, message: &Message, handle: WeakEntity<Chat>, cx: &App) -> AnyElement {
    let muted = cx.theme().muted_foreground;
    div()
        .w_full()
        .px_2()
        .pt_1()
        .child(
            h_flex()
                .id(("chat-alert", key as usize))
                .debug_selector(|| "chat-alert".into())
                .occlude()
                .items_start()
                .gap_2()
                .p_2()
                .rounded(px(6.))
                .border_1()
                .border_color(palette::warn().opacity(0.6))
                .bg(palette::panel().blend(palette::warn().opacity(0.2)))
                .shadow_md()
                .cursor_pointer()
                .on_click(move |_, _, cx| {
                    handle.update(cx, |c, cx| c.dismiss_alert(key, cx)).ok();
                })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .text_size(text_size(chat.scale()))
                        .line_height(line_height())
                        .text_color(cx.theme().foreground)
                        .child(message_text(chat, message, false, muted)),
                )
                .child(Icon::new(gpui_kit::component::IconName::Close).with_size(px(14.)).text_color(muted)),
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
            label: None,
            super_chat: None,
            emotes: Vec::new(),
            avatar: None,
        }
    }

    #[test]
    fn finds_links_without_their_punctuation() {
        let link = |word: &str| find_link(word).map(|(at, url)| (word[at].to_string(), url));
        let found = |label: &str, url: &str| Some((label.to_string(), url.to_string()));
        assert_eq!(link("https://midu.dev/a?b=1#c"), found("https://midu.dev/a?b=1#c", "https://midu.dev/a?b=1#c"));
        assert_eq!(link("(midu.dev)."), found("midu.dev", "https://midu.dev"));
        assert_eq!(link("¡www.Ejemplo.cat/Ñ!"), found("www.Ejemplo.cat/Ñ", "https://www.Ejemplo.cat/Ñ"));
        assert_eq!(link("https://es.wikipedia.org/wiki/Go_(lenguaje)"), found("https://es.wikipedia.org/wiki/Go_(lenguaje)", "https://es.wikipedia.org/wiki/Go_(lenguaje)"));
        for word in ["hola", "hola...", "3.5", "main.rs", "ana@midu.dev", "https://", ".com", "a..com", "javascript:alert(1)", "file:///etc/hosts"] {
            assert_eq!(link(word), None, "{word}");
        }
    }

    #[test]
    fn splits_messages_with_links_and_emotes() {
        let mut m = message(vec![], None);
        m.text = "Mira :a::b: (midu.dev) ya :a:!".into();
        m.emotes = [5..8, 8..11, 26..29].map(|range| Emote { range, url: "u".into() }).into();
        let text = |t| Piece::Text(t);
        assert_eq!(
            pieces(&m.text, &m.emotes),
            [
                (text("Mira"), true),
                (Piece::Emote(":a:", "u"), false),
                (Piece::Emote(":b:", "u"), true),
                (text("("), false),
                (Piece::Link("midu.dev", "https://midu.dev".into()), false),
                (text(")"), true),
                (text("ya"), true),
                (Piece::Emote(":a:", "u"), false),
                (text("!"), false),
            ]
        );
        assert_eq!(words(" a  ñu ").map(|r| &" a  ñu "[r]).collect::<Vec<_>>(), ["a", "ñu"]);
    }

    #[test]
    fn alerts_are_mentions_from_the_moderator() {
        let alert = |name: &str, text: &str| {
            Message { name: name.into(), text: text.into(), ..message(vec![], None) }.is_alert()
        };
        assert!(alert("pheralb", "@midudev no se te oye"));
        assert!(alert("@Pheralb", "oye, @MiduDev: el micro"));
        assert!(!alert("pheralb", "hola midudev"));
        assert!(!alert("pheralb", "mirad @midudev_fan"));
        assert!(!alert("otro", "@midudev hola"));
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
