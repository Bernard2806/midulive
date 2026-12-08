//! Chat de YouTube. La API sólo ofrece sondeo por HTTP (`liveChatMessages.list`,
//! 5 unidades de cuota por llamada), así que el intervalo se adapta: rápido con
//! el chat activo y más lento cuando está en calma, para no agotar la cuota diaria.
//!
//! Puede haber varios directos a la vez (horizontal y vertical, con claves
//! distintas): se siguen todos sus chats en el mismo panel y los espectadores
//! se suman.

use super::api::{self, Client};
use crate::i18n::tr;
use crossbeam_channel::{Receiver, Sender};
use serde_json::Value;
use std::collections::{HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

/// Cada cuánto se busca un directo activo (1 unidad de cuota)…
const FIND_EVERY: Duration = Duration::from_secs(20);
/// …tras un rato esperando, más despacio: la app puede pasar horas abierta
/// antes de emitir y la cuota es la misma del día.
const FIND_IDLE_AFTER: Duration = Duration::from_secs(10 * 60);
const FIND_IDLE: Duration = Duration::from_secs(60);
const FAST: Duration = Duration::from_secs(4);
const SLOW: Duration = Duration::from_secs(12);
/// Mensajes antiguos que se muestran al entrar en un chat.
const HISTORY: usize = 20;
/// Cada cuánto se leen los espectadores del directo (1 unidad de cuota).
const VIEWERS_EVERY: Duration = Duration::from_secs(60);
/// Mientras se sigue un directo, cada cuánto se buscan otros (el vertical suele
/// arrancar unos segundos después que el horizontal; 1 unidad de cuota)…
const REFIND_EVERY: Duration = Duration::from_secs(30);
/// …durante los primeros minutos; después, de vez en cuando.
const REFIND_WINDOW: Duration = Duration::from_secs(5 * 60);
const REFIND_LATER: Duration = Duration::from_secs(5 * 60);

/// Cuota diaria por defecto de un proyecto de la API de YouTube (unidades).
/// Leer el chat cuesta 5; sondear cada 4 s la agotaría en unas 2 horas y el
/// chat dejaría de funcionar el resto del día.
const DAILY_QUOTA: f64 = 10_000.0;
/// Horas de directo con conversación seguida que debe cubrir esa cuota.
const COVER_HOURS: f64 = 6.0;
/// Saldo para ráfagas (unos 8 minutos sondeando rápido un chat animado).
const BURST_UNITS: f64 = 600.0;
const READ_COST: f64 = 5.0;
/// Enviar un mensaje (`liveChatMessages.insert`).
const SEND_COST: f64 = 50.0;
/// Lo que gastan por hora, aparte de leer, los espectadores (60) y las
/// búsquedas de otros directos (12), con margen.
const OVERHEAD_PER_HOUR: f64 = 100.0;

/// Presupuesto de cuota: un saldo que se repone al ritmo que permite cubrir
/// `COVER_HOURS` con `DAILY_QUOTA`. Mientras hay saldo se sondea al ritmo de la
/// conversación; sin él, al que se repone.
struct Quota {
    units: f64,
    at: Instant,
    per_sec: f64,
}

impl Quota {
    fn new(now: Instant) -> Self {
        // El saldo inicial y el resto de llamadas salen de la misma cuota.
        let per_hour = (DAILY_QUOTA - BURST_UNITS) / COVER_HOURS - OVERHEAD_PER_HOUR;
        Self { units: BURST_UNITS, at: now, per_sec: per_hour / 3600.0 }
    }

    fn refill(&mut self, now: Instant) {
        let elapsed = now.saturating_duration_since(self.at).as_secs_f64();
        self.units = (self.units + elapsed * self.per_sec).min(BURST_UNITS);
        self.at = now;
    }

    fn spend(&mut self, units: f64, now: Instant) {
        self.refill(now);
        self.units -= units;
    }

    /// Cuándo habrá saldo para gastar `units`.
    fn ready_at(&mut self, units: f64, now: Instant) -> Instant {
        self.refill(now);
        let missing = units - self.units;
        if missing <= 0.0 || self.per_sec <= 0.0 {
            now
        } else {
            now + Duration::try_from_secs_f64((missing / self.per_sec).max(0.0)).unwrap_or(SLOW)
        }
    }
}
/// Los chats que se suman después (el del directo vertical) se sondean, como
/// mínimo, a este ritmo: suelen tener menos conversación y cuestan cuota igual.
const SECONDARY_FAST: Duration = Duration::from_secs(8);

#[derive(Clone, Debug, PartialEq)]
pub enum Status {
    /// Sin directo activo en el canal.
    Waiting,
    Live { title: String },
    Error(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Message {
    pub id: String,
    pub channel_id: String,
    pub name: String,
    pub text: String,
    /// Super Chat / Super Sticker: importe ya formateado («5,00 €»).
    pub amount: Option<String>,
    /// Nivel del importe (de 1 a 11): decide su color.
    pub tier: u64,
    pub owner: bool,
    pub moderator: bool,
    pub member: bool,
    pub verified: bool,
    /// URL de la foto del autor.
    pub avatar: String,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Status(Status),
    Message(Message),
    Notice(String),
    /// Un usuario ha sido baneado: se borran sus mensajes.
    Banned(String),
    /// Error al enviar un mensaje.
    SendFailed(String),
    Expired,
    /// Espectadores del directo (`None`: sin directo o sin dato).
    Viewers(Option<u64>),
}

pub struct ChatHandle {
    outgoing: Sender<String>,
    stop: Arc<AtomicBool>,
    look_now: Arc<AtomicBool>,
}

impl ChatHandle {
    pub fn send(&self, text: String) -> bool {
        self.outgoing.try_send(text).is_ok()
    }

    /// Acaba de empezar una emisión: se busca el directo ya, sin esperar al
    /// ritmo lento de cuando lleva mucho rato sin haber ninguno.
    pub fn look_now(&self) {
        self.look_now.store(true, Ordering::Relaxed);
    }
}

impl Drop for ChatHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

pub fn connect(client: Arc<Client>, events: async_channel::Sender<Event>) -> ChatHandle {
    let (outgoing, rx) = crossbeam_channel::bounded(32);
    let stop = Arc::new(AtomicBool::new(false));
    let look_now = Arc::new(AtomicBool::new(false));
    let handle = ChatHandle { outgoing, stop: stop.clone(), look_now: look_now.clone() };
    let report = events.clone();
    let spawned = std::thread::Builder::new()
        .name("youtube-chat".into())
        .spawn(move || {
            let quota = Quota::new(Instant::now());
            Poller { client, events, outgoing: rx, stop, look_now, seen: Seen::default(), errored: false, quota }.run()
        });
    if let Err(e) = spawned {
        log::error!("Chat de YouTube: no se pudo crear su hilo: {e}");
        let _ = report.try_send(Event::Status(Status::Error(trf!("sin hilo para el chat: {e}", "could not start the chat thread: {e}"))));
    }
    handle
}

/// Ids ya mostrados (los propios llegan también en el siguiente sondeo).
#[derive(Default)]
struct Seen {
    set: HashSet<String>,
    order: VecDeque<String>,
}

impl Seen {
    fn insert(&mut self, id: &str) -> bool {
        if id.is_empty() || !self.set.insert(id.to_string()) {
            return id.is_empty();
        }
        self.order.push_back(id.to_string());
        if self.order.len() > 2000
            && let Some(old) = self.order.pop_front()
        {
            self.set.remove(&old);
        }
        true
    }
}

struct Poller {
    client: Arc<Client>,
    events: async_channel::Sender<Event>,
    outgoing: Receiver<String>,
    stop: Arc<AtomicBool>,
    seen: Seen,
    /// Se informó de un error: el siguiente sondeo que funcione vuelve a
    /// anunciar el directo (si no, la interfaz seguiría sin dejar escribir).
    errored: bool,
    quota: Quota,
    look_now: Arc<AtomicBool>,
}

enum Wait {
    Elapsed,
    /// Se pidió buscar el directo ya (empezó una emisión).
    Nudged,
    Stop,
}

/// Un chat que se está siguiendo.
struct Followed {
    broadcast: api::Broadcast,
    page_token: Option<String>,
    first: bool,
    /// Ritmo mínimo de sondeo con conversación.
    fast: Duration,
    interval: Duration,
    next: Instant,
}

enum Poll {
    Continue,
    /// Funcionó tras un error: hay que volver a anunciar el directo.
    Recovered,
    /// El chat terminó: se deja de seguir.
    Ended,
    /// Hay que salir del todo (sesión caducada o poller detenido).
    Stop,
}

impl Poller {
    fn emit(&self, event: Event) {
        let _ = self.events.send_blocking(event);
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed) || self.events.is_closed()
    }

    /// Espera `duration` atendiendo los envíos (a todos los chats de `live_chat_ids`).
    fn wait(&mut self, duration: Duration, live_chat_ids: &[String]) -> Wait {
        self.wait_inner(duration, live_chat_ids, true)
    }

    fn wait_inner(&mut self, duration: Duration, live_chat_ids: &[String], honor_nudge: bool) -> Wait {
        let until = Instant::now() + duration;
        loop {
            if self.stopped() {
                return Wait::Stop;
            }
            if honor_nudge && self.look_now.swap(false, Ordering::Relaxed) {
                return Wait::Nudged;
            }
            while let Ok(text) = self.outgoing.try_recv() {
                self.send(live_chat_ids, &text);
            }
            let left = until.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Wait::Elapsed;
            }
            // Duerme hasta el siguiente envío (o hasta que se suelte el ChatHandle);
            // como mucho un segundo, para notar también que la UI cerró los eventos.
            match self.outgoing.recv_timeout(left.min(Duration::from_secs(1))) {
                Ok(text) => self.send(live_chat_ids, &text),
                Err(crossbeam_channel::RecvTimeoutError::Timeout) => {}
                Err(crossbeam_channel::RecvTimeoutError::Disconnected) => return Wait::Stop,
            }
        }
    }

    /// Envía a todos los chats; el mensaje propio se muestra una sola vez.
    fn send(&mut self, live_chat_ids: &[String], text: &str) {
        if live_chat_ids.is_empty() {
            self.emit(Event::SendFailed(tr("No hay ningún directo activo en YouTube", "There is no active stream on YouTube").into()));
            return;
        }
        let mut shown = false;
        for live_chat_id in live_chat_ids {
            self.quota.spend(SEND_COST, Instant::now());
            match self.client.send_message(live_chat_id, text) {
                Ok(item) => {
                    // Se marca como visto aunque no se muestre: así no vuelve en el siguiente sondeo.
                    let fresh = self.seen.insert(item["id"].as_str().unwrap_or_default());
                    if fresh
                        && !shown
                        && let Some(event) = parse_item(&item)
                    {
                        shown = true;
                        self.emit(event);
                    }
                }
                Err(e) => self.emit(Event::SendFailed(format!("YouTube: {e:#}"))),
            }
        }
    }

    /// Error de la API: `false` si hay que dejar de intentarlo.
    fn handle_error(&mut self, error: &anyhow::Error) -> bool {
        if api::needs_login(error) {
            self.emit(Event::Expired);
            return false;
        }
        log::warn!("Chat de YouTube: {error:#}");
        self.emit(Event::Status(Status::Error(format!("{error:#}"))));
        self.errored = true;
        let (pause, honor_nudge) = match api::api_reason(error) {
            Some("quotaExceeded" | "dailyLimitExceeded") => (Duration::from_secs(15 * 60), false),
            _ => (Duration::from_secs(30), true),
        };
        !matches!(self.wait_inner(pause, &[], honor_nudge), Wait::Stop)
    }

    fn run(mut self) {
        let mut waiting_reported = false;
        let mut waiting_since = Instant::now();
        loop {
            if self.stopped() {
                return;
            }
            self.quota.spend(1.0, Instant::now());
            let broadcasts = match self.client.active_broadcasts() {
                Ok(broadcasts) => broadcasts,
                Err(e) => {
                    if !self.handle_error(&e) {
                        return;
                    }
                    // Tras el error, «esperando un directo» se vuelve a anunciar.
                    waiting_reported = false;
                    continue;
                }
            };
            if broadcasts.is_empty() {
                if !waiting_reported {
                    self.emit(Event::Status(Status::Waiting));
                    waiting_reported = true;
                }
                let every = if waiting_since.elapsed() < FIND_IDLE_AFTER { FIND_EVERY } else { FIND_IDLE };
                match self.wait(every, &[]) {
                    Wait::Stop => return,
                    Wait::Nudged => waiting_since = Instant::now(),
                    Wait::Elapsed => {}
                }
                continue;
            }
            waiting_reported = false;
            let keep_going = self.follow(broadcasts);
            waiting_since = Instant::now();
            self.emit(Event::Viewers(None));
            if !keep_going {
                return;
            }
        }
    }

    /// Sigue los chats hasta que terminan todos. `false` si hay que salir del todo.
    fn follow(&mut self, broadcasts: Vec<api::Broadcast>) -> bool {
        let mut chats = Vec::new();
        add_chats(&mut chats, broadcasts);
        self.emit_status(&chats);
        let mut viewers_at: Option<Instant> = None;
        let mut found_at = Instant::now();
        let following_since = Instant::now();
        loop {
            if chats.is_empty() {
                return true;
            }
            if viewers_at.is_none_or(|t| t.elapsed() >= VIEWERS_EVERY) {
                viewers_at = Some(Instant::now());
                let ids: Vec<&str> = chats.iter().map(|c| c.broadcast.id.as_str()).filter(|id| !id.is_empty()).collect();
                if !ids.is_empty() {
                    self.quota.spend(1.0, Instant::now());
                    match self.client.concurrent_viewers(&ids) {
                        Ok(viewers) => self.emit(Event::Viewers(viewers)),
                        Err(e) => log::warn!("YouTube: no se pudieron leer los espectadores: {e:#}"),
                    }
                }
            }
            let refind = if following_since.elapsed() < REFIND_WINDOW { REFIND_EVERY } else { REFIND_LATER };
            if found_at.elapsed() >= refind {
                found_at = Instant::now();
                self.quota.spend(1.0, found_at);
                match self.client.active_broadcasts() {
                    Ok(broadcasts) => {
                        if add_chats(&mut chats, broadcasts) {
                            self.emit_status(&chats);
                            viewers_at = None;
                        }
                    }
                    // Fallo puntual: se sigue con los chats que ya hay.
                    Err(e) if api::needs_login(&e) => {
                        self.emit(Event::Expired);
                        return false;
                    }
                    Err(e) => log::warn!("YouTube: no se pudieron buscar más directos: {e:#}"),
                }
            }
            let mut ix = 0;
            let mut ended = false;
            while ix < chats.len() {
                let now = Instant::now();
                if chats[ix].next > now {
                    ix += 1;
                    continue;
                }
                // Sin saldo, el sondeo espera a que se reponga.
                let ready = self.quota.ready_at(READ_COST, now);
                if ready > now {
                    chats[ix].next = ready;
                    ix += 1;
                    continue;
                }
                self.quota.spend(READ_COST, now);
                match self.poll(&mut chats[ix]) {
                    Poll::Continue => ix += 1,
                    Poll::Recovered => {
                        ix += 1;
                        ended = true;
                    }
                    Poll::Ended => {
                        chats.remove(ix);
                        ended = true;
                    }
                    Poll::Stop => return false,
                }
            }
            // Cambió la lista de chats o se recuperó de un error: estado de nuevo.
            if ended && !chats.is_empty() {
                self.emit_status(&chats);
                viewers_at = None;
            }
            let next = chats.iter().map(|c| c.next).min().unwrap_or_else(Instant::now);
            let ids: Vec<String> = chats.iter().map(|c| c.broadcast.live_chat_id.clone()).collect();
            if matches!(self.wait(next.saturating_duration_since(Instant::now()), &ids), Wait::Stop) {
                return false;
            }
        }
    }

    /// Lee la página siguiente de un chat y programa el próximo sondeo.
    fn poll(&mut self, chat: &mut Followed) -> Poll {
        let page = match self.client.chat_messages(&chat.broadcast.live_chat_id, chat.page_token.as_deref()) {
            Ok(page) => page,
            Err(e) => {
                // El chat terminó o desapareció.
                if matches!(api::api_reason(&e), Some("liveChatEnded" | "liveChatNotFound" | "liveChatDisabled")) {
                    return Poll::Ended;
                }
                if !self.handle_error(&e) {
                    return Poll::Stop;
                }
                chat.next = Instant::now();
                return Poll::Continue;
            }
        };
        let skip = if chat.first { page.items.len().saturating_sub(HISTORY) } else { 0 };
        chat.first = false;
        let mut fresh = 0;
        for item in page.items.iter().skip(skip) {
            if !self.seen.insert(item["id"].as_str().unwrap_or_default()) {
                continue;
            }
            if let Some(event) = parse_item(item) {
                fresh += 1;
                self.emit(event);
            }
        }
        if page.offline {
            self.emit(Event::Notice(tr("El directo de YouTube ha terminado", "The YouTube stream has ended").into()));
            return Poll::Ended;
        }
        chat.page_token = page.next_page_token.or(chat.page_token.take());
        // Rápido si hay conversación; si no, cada vez más despacio hasta SLOW.
        chat.interval = if fresh > 0 { chat.fast } else { (chat.interval * 3 / 2).min(SLOW) };
        chat.next = Instant::now() + chat.interval.max(page.polling_interval);
        if std::mem::take(&mut self.errored) { Poll::Recovered } else { Poll::Continue }
    }

    fn emit_status(&self, chats: &[Followed]) {
        let Some(first) = chats.first() else { return };
        let title = match chats.len() {
            1 => first.broadcast.title.clone(),
            2 => trf!("{} (+1 directo)", "{} (+1 stream)", first.broadcast.title),
            n => trf!("{} (+{} directos)", "{} (+{} streams)", first.broadcast.title, n - 1),
        };
        self.emit(Event::Status(Status::Live { title }));
    }
}

/// Añade los directos que aún no se siguen. `true` si hay alguno nuevo.
fn add_chats(chats: &mut Vec<Followed>, broadcasts: Vec<api::Broadcast>) -> bool {
    let mut added = false;
    for broadcast in broadcasts {
        if chats.iter().any(|c| c.broadcast.live_chat_id == broadcast.live_chat_id) {
            continue;
        }
        let fast = if chats.is_empty() { FAST } else { SECONDARY_FAST };
        chats.push(Followed { broadcast, page_token: None, first: true, fast, interval: fast, next: Instant::now() });
        added = true;
    }
    added
}

fn text(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_string()
}

/// Convierte un `liveChatMessage` de la API en un evento del chat.
pub fn parse_item(item: &Value) -> Option<Event> {
    let snippet = &item["snippet"];
    let author = &item["authorDetails"];
    let name = text(&author["displayName"]);
    let display = text(&snippet["displayMessage"]);
    let paid = |details: &Value| Some((text(&details["amountDisplayString"]), details["tier"].as_u64().unwrap_or(1)));
    let message = |text: String, paid: Option<(String, u64)>| {
        let (amount, tier) = paid.unzip();
        Event::Message(Message {
            id: self::text(&item["id"]),
            channel_id: self::text(&author["channelId"]),
            name: name.clone(),
            text,
            amount,
            tier: tier.unwrap_or(0),
            owner: author["isChatOwner"].as_bool().unwrap_or(false),
            moderator: author["isChatModerator"].as_bool().unwrap_or(false),
            member: author["isChatSponsor"].as_bool().unwrap_or(false),
            verified: author["isVerified"].as_bool().unwrap_or(false),
            avatar: self::text(&author["profileImageUrl"]),
        })
    };
    match snippet["type"].as_str()? {
        "textMessageEvent" => {
            let body = snippet["textMessageDetails"]["messageText"].as_str().map(str::to_string).unwrap_or(display);
            Some(message(body, None))
        }
        "superChatEvent" => {
            let details = &snippet["superChatDetails"];
            Some(message(text(&details["userComment"]), paid(details)))
        }
        "superStickerEvent" => {
            let details = &snippet["superStickerDetails"];
            let alt = text(&details["superStickerMetadata"]["altText"]);
            Some(message(alt, paid(details)))
        }
        "memberMilestoneChatEvent" => {
            let comment = text(&snippet["memberMilestoneChatDetails"]["userComment"]);
            if comment.is_empty() { Some(Event::Notice(format!("{name}: {display}"))) } else { Some(message(comment, None)) }
        }
        "newSponsorEvent" | "membershipGiftingEvent" | "giftMembershipReceivedEvent" => {
            (!display.is_empty()).then(|| Event::Notice(format!("{name}: {display}")))
        }
        "userBannedEvent" => {
            let banned = text(&snippet["userBannedDetails"]["bannedUserDetails"]["channelId"]);
            (!banned.is_empty()).then_some(Event::Banned(banned))
        }
        "chatEndedEvent" => Some(Event::Notice(tr("El chat de YouTube ha terminado", "The YouTube chat has ended").into())),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn quota_allows_bursts_and_then_lasts_the_whole_stream() {
        let start = Instant::now();
        let mut quota = Quota::new(start);
        // Con saldo, un chat animado se lee cada 4 s durante unos minutos.
        let mut now = start;
        let mut reads = 0;
        while quota.ready_at(READ_COST, now) <= now {
            quota.spend(READ_COST, now);
            reads += 1;
            now += FAST;
        }
        assert!(reads >= 100, "{reads} lecturas rápidas");
        // Después, al ritmo que la cuota diaria aguanta COVER_HOURS seguidas.
        let mut spent = 0.0;
        let end = now + Duration::from_secs_f64(COVER_HOURS * 3600.0);
        while now < end {
            now = quota.ready_at(READ_COST, now).max(now + FAST);
            quota.spend(READ_COST, now);
            spent += READ_COST;
        }
        let total = spent + BURST_UNITS + OVERHEAD_PER_HOUR * COVER_HOURS;
        assert!(total <= DAILY_QUOTA * 1.005, "{total} unidades en {COVER_HOURS} h");
        let gap = READ_COST / quota.per_sec;
        assert!((11.0..14.0).contains(&gap), "una lectura cada {gap:.1} s sin saldo");
    }

    fn author(owner: bool) -> Value {
        json!({ "channelId": "UC1", "displayName": "midudev", "isChatOwner": owner, "isChatModerator": false,
                "isChatSponsor": true, "isVerified": false })
    }

    #[test]
    fn parses_messages() {
        let item = json!({ "id": "m1", "snippet": { "type": "textMessageEvent", "displayMessage": "hola",
            "textMessageDetails": { "messageText": "hola" } }, "authorDetails": author(true) });
        let Some(Event::Message(m)) = parse_item(&item) else { panic!() };
        assert_eq!((m.id.as_str(), m.text.as_str(), m.owner, m.member), ("m1", "hola", true, true));

        let item = json!({ "id": "m2", "snippet": { "type": "superChatEvent", "displayMessage": "",
            "superChatDetails": { "amountDisplayString": "5,00 €", "userComment": "¡Gracias!", "tier": 3 } }, "authorDetails": author(false) });
        let Some(Event::Message(m)) = parse_item(&item) else { panic!() };
        assert_eq!((m.amount.as_deref(), m.tier, m.text.as_str()), (Some("5,00 €"), 3, "¡Gracias!"));

        let item = json!({ "snippet": { "type": "userBannedEvent", "userBannedDetails": { "bannedUserDetails": { "channelId": "UCtroll" } } },
            "authorDetails": author(true) });
        assert_eq!(parse_item(&item), Some(Event::Banned("UCtroll".into())));
        assert_eq!(parse_item(&json!({ "snippet": { "type": "tombstone" } })), None);
    }

    #[test]
    fn follows_every_broadcast_once() {
        let broadcast = |id: &str| api::Broadcast { id: id.into(), title: id.into(), live_chat_id: format!("chat-{id}") };
        let mut chats = Vec::new();
        assert!(add_chats(&mut chats, vec![broadcast("h")]));
        // El vertical aparece más tarde; el horizontal ya se seguía.
        assert!(add_chats(&mut chats, vec![broadcast("h"), broadcast("v")]));
        assert!(!add_chats(&mut chats, vec![broadcast("v")]));
        let followed: Vec<_> = chats.iter().map(|c| (c.broadcast.id.as_str(), c.fast)).collect();
        assert_eq!(followed, [("h", FAST), ("v", SECONDARY_FAST)]);
    }

    #[test]
    fn dedupes_ids() {
        let mut seen = Seen::default();
        assert!(seen.insert("a"));
        assert!(!seen.insert("a"));
        assert!(seen.insert(""));
    }
}
