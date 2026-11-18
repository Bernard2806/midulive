//! Chat de Twitch por IRC sobre TLS (irc.chat.twitch.tv:6697). Un hilo por
//! conexión que lee y escribe; se reconecta solo con espera creciente.

use super::api::Client;
use anyhow::{Result, anyhow, bail};
use crossbeam_channel::{Receiver, Sender};
use std::io::{ErrorKind, Read, Write};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const HOST: &str = "irc.chat.twitch.tv";
const PORT: u16 = 6697;
/// Cada cuánto se atienden los mensajes salientes y la orden de parar.
const POLL: Duration = Duration::from_millis(150);
/// Twitch manda PING cada ~5 min: sin datos en este tiempo, la conexión está muerta.
const SILENCE_LIMIT: Duration = Duration::from_secs(6 * 60);

#[derive(Clone, Debug, PartialEq)]
pub enum ChatStatus {
    Connecting,
    Connected,
    Disconnected(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct ChatMessage {
    pub id: String,
    pub login: String,
    pub display_name: String,
    pub color: Option<u32>,
    pub text: String,
    /// `/me`: se pinta en el color del usuario.
    pub action: bool,
    /// Insignias en orden: (set_id, versión), p. ej. ("subscriber", "12").
    pub badges: Vec<(String, String)>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ChatEvent {
    Status(ChatStatus),
    Message(ChatMessage),
    /// Avisos del canal o del sistema (suscripciones, raids, «modo lento»…).
    Notice(String),
    /// CLEARCHAT: mensajes de un usuario borrados (baneo o timeout); `None` = todo el chat.
    Clear(Option<String>),
    /// CLEARMSG: un mensaje concreto borrado.
    Delete(String),
    /// Nombre y color propios (GLOBALUSERSTATE/USERSTATE), para pintar lo que enviamos.
    Me { display_name: String, color: Option<u32>, badges: Vec<(String, String)> },
    /// La sesión de Twitch ya no vale: el chat deja de reintentar.
    Expired,
}

/// Conexión activa. Al soltarla se cierra.
pub struct ChatHandle {
    outgoing: Sender<String>,
    stop: Arc<AtomicBool>,
}

impl ChatHandle {
    pub fn send(&self, text: String) {
        let _ = self.outgoing.send(text);
    }
}

impl Drop for ChatHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

pub fn connect(client: Arc<Client>, login: String, events: async_channel::Sender<ChatEvent>) -> ChatHandle {
    let (outgoing, rx) = crossbeam_channel::unbounded();
    let stop = Arc::new(AtomicBool::new(false));
    let handle = ChatHandle { outgoing, stop: stop.clone() };
    let channel = login.to_lowercase();
    std::thread::Builder::new()
        .name("twitch-chat".into())
        .spawn(move || {
            let mut backoff = Duration::from_secs(1);
            while !stop.load(Ordering::Relaxed) {
                let _ = events.send_blocking(ChatEvent::Status(ChatStatus::Connecting));
                let started = Instant::now();
                match session(&client, &channel, &rx, &events, &stop) {
                    // RECONNECT del servidor o parada pedida.
                    Ok(()) => backoff = Duration::from_secs(1),
                    Err(e) => {
                        if stop.load(Ordering::Relaxed) || events.is_closed() {
                            break;
                        }
                        if super::api::needs_login(&e) {
                            let _ = events.send_blocking(ChatEvent::Expired);
                            break;
                        }
                        log::warn!("Chat de Twitch: {e:#}");
                        let _ = events.send_blocking(ChatEvent::Status(ChatStatus::Disconnected(format!("{e:#}"))));
                        if started.elapsed() > Duration::from_secs(60) {
                            backoff = Duration::from_secs(1);
                        }
                        let until = Instant::now() + backoff;
                        while Instant::now() < until && !stop.load(Ordering::Relaxed) {
                            std::thread::sleep(POLL);
                        }
                        backoff = (backoff * 2).min(Duration::from_secs(30));
                    }
                }
            }
        })
        .expect("hilo del chat");
    handle
}

fn session(
    client: &Client,
    channel: &str,
    outgoing: &Receiver<String>,
    events: &async_channel::Sender<ChatEvent>,
    stop: &AtomicBool,
) -> Result<()> {
    let (token, generation) = client.access_token();
    let mut stream = super::http::tls_connect(HOST, PORT, Duration::from_secs(10))?;
    let login = format!(
        "CAP REQ :twitch.tv/tags twitch.tv/commands\r\nPASS oauth:{token}\r\nNICK {channel}\r\nJOIN #{channel}\r\n"
    );
    stream.write_all(login.as_bytes())?;
    stream.flush()?;
    stream.sock.set_read_timeout(Some(POLL))?;

    let mut pending = Vec::<u8>::new();
    let mut buf = [0u8; 16 * 1024];
    let mut last_data = Instant::now();
    loop {
        if stop.load(Ordering::Relaxed) || events.is_closed() {
            let _ = stream.write_all(b"QUIT\r\n");
            return Ok(());
        }
        for text in outgoing.try_iter() {
            let line = format!("PRIVMSG #{channel} :{}\r\n", outgoing_text(&text));
            stream.write_all(line.as_bytes())?;
            stream.flush()?;
        }
        match stream.read(&mut buf) {
            Ok(0) => bail!("El servidor de chat cerró la conexión"),
            Ok(n) => {
                last_data = Instant::now();
                pending.extend_from_slice(&buf[..n]);
            }
            Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted) => {
                if last_data.elapsed() > SILENCE_LIMIT {
                    bail!("El chat dejó de responder");
                }
                continue;
            }
            Err(e) => return Err(anyhow!(e).context("Conexión del chat perdida")),
        }
        while let Some(end) = pending.windows(2).position(|w| w == b"\r\n") {
            let line = String::from_utf8_lossy(&pending[..end]).into_owned();
            pending.drain(..end + 2);
            let Some(msg) = parse(&line) else { continue };
            match msg.command.as_str() {
                "PING" => {
                    let pong = format!("PONG :{}\r\n", msg.trailing.as_deref().unwrap_or("tmi.twitch.tv"));
                    stream.write_all(pong.as_bytes())?;
                    stream.flush()?;
                }
                "RECONNECT" => return Ok(()),
                "NOTICE" if msg.params.first().is_some_and(|p| p == "*") => {
                    // «Login authentication failed» / «Improperly formatted auth»: token caducado.
                    let text = msg.trailing.unwrap_or_default();
                    if text.to_lowercase().contains("auth") {
                        client.refresh(generation)?;
                        bail!("Autenticación del chat rechazada; se reintenta con un token nuevo");
                    }
                    let _ = events.send_blocking(ChatEvent::Notice(text));
                }
                _ => {
                    if let Some(event) = to_event(&msg, channel) {
                        let _ = events.send_blocking(event);
                    }
                }
            }
        }
    }
}

/// Texto a enviar: una sola línea; `/me` se convierte en ACTION.
fn outgoing_text(text: &str) -> String {
    let line: String = text.chars().map(|c| if c == '\r' || c == '\n' { ' ' } else { c }).collect();
    match line.strip_prefix("/me ") {
        Some(action) => format!("\u{1}ACTION {action}\u{1}"),
        None => line,
    }
}

#[derive(Debug, Default, PartialEq)]
pub struct IrcMessage {
    pub tags: Vec<(String, String)>,
    /// Nick del prefijo (`nick!user@host`).
    pub nick: Option<String>,
    pub command: String,
    pub params: Vec<String>,
    pub trailing: Option<String>,
}

impl IrcMessage {
    pub fn tag(&self, name: &str) -> Option<&str> {
        self.tags.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str()).filter(|v| !v.is_empty())
    }
}

fn unescape_tag(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    let mut chars = value.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('s') => out.push(' '),
            Some(':') => out.push(';'),
            Some('r') => out.push('\r'),
            Some('n') => out.push('\n'),
            Some(other) => out.push(other),
            None => {}
        }
    }
    out
}

pub fn parse(line: &str) -> Option<IrcMessage> {
    let mut rest = line.trim_end_matches(['\r', '\n']);
    let mut msg = IrcMessage::default();
    if let Some(tags) = rest.strip_prefix('@') {
        let (tags, tail) = tags.split_once(' ')?;
        msg.tags = tags
            .split(';')
            .map(|kv| match kv.split_once('=') {
                Some((k, v)) => (k.to_string(), unescape_tag(v)),
                None => (kv.to_string(), String::new()),
            })
            .collect();
        rest = tail.trim_start();
    }
    if let Some(prefix) = rest.strip_prefix(':') {
        let (prefix, tail) = prefix.split_once(' ')?;
        msg.nick = Some(prefix.split('!').next().unwrap_or(prefix).to_string());
        rest = tail.trim_start();
    }
    let (head, trailing) = match rest.split_once(" :") {
        Some((head, trailing)) => (head, Some(trailing.to_string())),
        None => (rest, None),
    };
    let mut parts = head.split_whitespace();
    msg.command = parts.next()?.to_string();
    msg.params = parts.map(str::to_string).collect();
    msg.trailing = trailing;
    Some(msg)
}

fn parse_color(tag: Option<&str>) -> Option<u32> {
    u32::from_str_radix(tag?.strip_prefix('#')?, 16).ok()
}

fn badges(tag: Option<&str>) -> Vec<(String, String)> {
    tag.unwrap_or_default()
        .split(',')
        .filter_map(|b| b.split_once('/'))
        .map(|(set, version)| (set.to_string(), version.to_string()))
        .collect()
}

fn to_event(msg: &IrcMessage, channel: &str) -> Option<ChatEvent> {
    let display_name = |msg: &IrcMessage| {
        msg.tag("display-name").map(str::to_string).or_else(|| msg.nick.clone()).unwrap_or_default()
    };
    match msg.command.as_str() {
        "JOIN" if msg.nick.as_deref() == Some(channel) => Some(ChatEvent::Status(ChatStatus::Connected)),
        "PRIVMSG" => {
            let raw = msg.trailing.clone().unwrap_or_default();
            let (text, action) = match raw.strip_prefix("\u{1}ACTION ") {
                Some(rest) => (rest.trim_end_matches('\u{1}').to_string(), true),
                None => (raw, false),
            };
            Some(ChatEvent::Message(ChatMessage {
                id: msg.tag("id").unwrap_or_default().to_string(),
                login: msg.nick.clone().unwrap_or_default(),
                display_name: display_name(msg),
                color: parse_color(msg.tag("color")),
                text,
                action,
                badges: badges(msg.tag("badges")),
            }))
        }
        // Suscripciones, regalos, raids, anuncios…
        "USERNOTICE" => {
            let system = msg.tag("system-msg").unwrap_or_default().to_string();
            let text = match msg.trailing.as_deref() {
                Some(user_text) if !system.is_empty() => format!("{system} — {user_text}"),
                Some(user_text) => format!("{}: {user_text}", display_name(msg)),
                None => system,
            };
            (!text.is_empty()).then_some(ChatEvent::Notice(text))
        }
        "NOTICE" => msg.trailing.clone().map(ChatEvent::Notice),
        "CLEARCHAT" => Some(ChatEvent::Clear(msg.trailing.clone())),
        "CLEARMSG" => msg.tag("target-msg-id").map(|id| ChatEvent::Delete(id.to_string())),
        "GLOBALUSERSTATE" | "USERSTATE" => Some(ChatEvent::Me {
            display_name: msg.tag("display-name").unwrap_or(channel).to_string(),
            color: parse_color(msg.tag("color")),
            badges: badges(msg.tag("badges")),
        }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_privmsg_with_tags() {
        let line = "@badge-info=;badges=broadcaster/1,premium/1;color=#FF4500;display-name=Midu\\sDev;id=abc-1 \
                    :midudev!midudev@midudev.tmi.twitch.tv PRIVMSG #midudev :hola: qué tal";
        let msg = parse(line).unwrap();
        assert_eq!(msg.command, "PRIVMSG");
        assert_eq!(msg.params, ["#midudev"]);
        assert_eq!(msg.trailing.as_deref(), Some("hola: qué tal"));
        let Some(ChatEvent::Message(m)) = to_event(&msg, "midudev") else { panic!() };
        assert_eq!(m.display_name, "Midu Dev");
        assert_eq!(m.color, Some(0xFF4500));
        assert_eq!(m.badges, [("broadcaster".into(), "1".into()), ("premium".into(), "1".into())]);
        assert_eq!(m.id, "abc-1");
        assert!(!m.action);
    }

    #[test]
    fn parses_action_and_ping() {
        let msg = parse(":viewer!viewer@viewer.tmi.twitch.tv PRIVMSG #midudev :\u{1}ACTION saluda\u{1}").unwrap();
        let Some(ChatEvent::Message(m)) = to_event(&msg, "midudev") else { panic!() };
        assert_eq!((m.display_name.as_str(), m.text.as_str(), m.action), ("viewer", "saluda", true));
        let ping = parse("PING :tmi.twitch.tv").unwrap();
        assert_eq!((ping.command.as_str(), ping.trailing.as_deref()), ("PING", Some("tmi.twitch.tv")));
    }

    #[test]
    fn moderation_events() {
        let clear = parse("@room-id=1 :tmi.twitch.tv CLEARCHAT #midudev :troll").unwrap();
        assert_eq!(to_event(&clear, "midudev"), Some(ChatEvent::Clear(Some("troll".into()))));
        let all = parse(":tmi.twitch.tv CLEARCHAT #midudev").unwrap();
        assert_eq!(to_event(&all, "midudev"), Some(ChatEvent::Clear(None)));
        let del = parse("@login=troll;target-msg-id=xyz :tmi.twitch.tv CLEARMSG #midudev :spam").unwrap();
        assert_eq!(to_event(&del, "midudev"), Some(ChatEvent::Delete("xyz".into())));
        let join = parse(":midudev!midudev@midudev.tmi.twitch.tv JOIN #midudev").unwrap();
        assert_eq!(to_event(&join, "midudev"), Some(ChatEvent::Status(ChatStatus::Connected)));
    }

    #[test]
    fn usernotice() {
        let line = "@display-name=Fan;system-msg=Fan\\ssubscribed\\sat\\sTier\\s1. :tmi.twitch.tv USERNOTICE #midudev :gracias!";
        let msg = parse(line).unwrap();
        assert_eq!(to_event(&msg, "midudev"), Some(ChatEvent::Notice("Fan subscribed at Tier 1. — gracias!".into())));
    }

    #[test]
    fn outgoing() {
        assert_eq!(outgoing_text("hola\r\nmundo"), "hola  mundo");
        assert_eq!(outgoing_text("/me saluda"), "\u{1}ACTION saluda\u{1}");
    }
}

#[cfg(test)]
mod network_tests {
    use super::*;

    /// `cargo test -- --ignored anonymous_irc` (necesita red): login anónimo de sólo lectura.
    #[test]
    #[ignore]
    fn anonymous_irc() {
        let mut stream = crate::twitch::http::tls_connect(HOST, PORT, Duration::from_secs(10)).unwrap();
        stream
            .write_all(b"CAP REQ :twitch.tv/tags twitch.tv/commands\r\nPASS SCHMOOPIIE\r\nNICK justinfan48213\r\nJOIN #twitch\r\n")
            .unwrap();
        stream.sock.set_read_timeout(Some(POLL)).unwrap();
        let (mut pending, mut buf, mut timeouts, mut joined) = (Vec::new(), [0u8; 4096], 0, false);
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(8) && !joined {
            match stream.read(&mut buf) {
                Ok(n) => pending.extend_from_slice(&buf[..n]),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => timeouts += 1,
                Err(e) => panic!("{e}"),
            }
            while let Some(end) = pending.windows(2).position(|w| w == b"\r\n") {
                let line = String::from_utf8_lossy(&pending[..end]).into_owned();
                pending.drain(..end + 2);
                println!("< {line}");
                let msg = parse(&line).unwrap();
                joined |= msg.command == "ROOMSTATE";
            }
        }
        println!("timeouts: {timeouts}");
        assert!(joined);
    }
}
