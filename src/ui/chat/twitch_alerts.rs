//! Cola de las alertas de Twitch (suscripciones y regalos) que muestran las
//! fuentes «Alertas de Twitch». Se ven de una en una, el tiempo que diga la
//! fuente; las que llegan mientras tanto esperan su turno.

use super::*;
use crate::config::{SourceKind, TwitchAlert, TwitchAlertEvent, TwitchAlertStyle};
use crate::i18n::tr;
use std::collections::VecDeque;

/// Más en cola no tiene sentido: con un aluvión, las últimas se pierden.
const MAX_QUEUED: usize = 30;

/// Alerta pendiente o a la vista, con lo necesario para completar sus imágenes.
#[derive(Clone)]
struct Queued {
    alert: TwitchAlert,
    /// `Message::author`, para su foto.
    author: String,
    emotes: Vec<Emote>,
}

#[derive(Default)]
pub(super) struct AlertQueue {
    pending: VecDeque<Queued>,
    current: Option<Queued>,
    next_key: u64,
    /// Quita la que se ve al cumplir su tiempo.
    _timer: Option<Task<()>>,
}

impl Chat {
    /// Encola las alertas que alguna fuente de la escena activa vaya a mostrar.
    pub fn queue_twitch_alerts(&mut self, alerts: Vec<(TwitchAlertEvent, Message)>, cx: &mut Context<Self>) {
        let styles = self.alert_styles(cx);
        for (event, message) in alerts {
            if !styles.iter().any(|style| style.shows(event)) {
                continue;
            }
            if self.twitch_alerts.pending.len() >= MAX_QUEUED {
                break;
            }
            let queued = self.queued(event, &message, false);
            self.load_avatar_later(message, cx);
            self.twitch_alerts.pending.push_back(queued);
        }
        if self.twitch_alerts.current.is_none() {
            self.next_twitch_alert(cx);
        }
    }

    /// Alerta de prueba (desde el editor de la fuente): se ve enseguida en el
    /// preview, pero no se emite.
    pub fn test_twitch_alert(&mut self, cx: &mut Context<Self>) {
        let user = self.main.upgrade().and_then(|m| m.read(cx).twitch.read(cx).user.clone());
        let (author, name) = user.map_or_else(|| (String::new(), "midudev".to_string()), |u| (u.login, u.display_name));
        let message = Message {
            platform: Platform::Twitch,
            id: String::new(),
            author,
            name,
            color: Some(0xBF94FF),
            text: tr(
                "¡Esto es una alerta de prueba! Sólo se ve aquí, no en el directo.",
                "This is a test alert! It only shows here, not on stream.",
            )
            .into(),
            action: false,
            badges: Vec::new(),
            label: Some(Label {
                icon: AppIcon::Star,
                text: tr("Suscripción de nivel 1 · 12 meses", "Tier 1 subscription · 12 months").into(),
                color: 0xBF94FF,
            }),
            super_chat: None,
            emotes: Vec::new(),
            avatar: None,
        };
        let queued = self.queued(TwitchAlertEvent::Resubscription, &message, true);
        if !message.author.is_empty() {
            self.load_avatar_later(message, cx);
        }
        self.twitch_alerts.pending.push_front(queued);
        // Una prueba no espera: sustituye a la prueba anterior (no a una de verdad).
        if self.twitch_alerts.current.as_ref().is_none_or(|q| q.alert.test) {
            self.next_twitch_alert(cx);
        }
    }

    /// Quita la alerta a la vista y vacía la cola (al desconectar Twitch).
    pub(super) fn clear_twitch_alerts(&mut self) {
        let queue = &mut self.twitch_alerts;
        queue.pending.clear();
        queue._timer = None;
        if queue.current.take().is_some() {
            self.engine.set_twitch_alert(None);
        }
    }

    /// La alerta a la vista, con las imágenes que ya han llegado.
    #[cfg(test)]
    pub fn shown_twitch_alert(&self) -> Option<TwitchAlert> {
        self.twitch_alerts.current.as_ref().map(|q| self.with_images(q))
    }

    #[cfg(test)]
    pub fn queued_twitch_alerts(&self) -> usize {
        self.twitch_alerts.pending.len()
    }

    /// Ha llegado una imagen: si es de la alerta a la vista, se vuelve a pasar
    /// (con la misma clave: no se anima otra vez).
    pub(super) fn refresh_twitch_alert(&mut self, uses: impl Fn(&str, &[Emote]) -> bool) {
        if let Some(current) = &self.twitch_alerts.current
            && uses(&current.author, &current.emotes)
        {
            self.engine.set_twitch_alert(Some(self.with_images(current)));
        }
    }

    /// Pide la foto en cuanto termine lo que se está haciendo: las alertas
    /// llegan desde `Twitch` en plena actualización, y `load_avatar` lo lee.
    fn load_avatar_later(&self, message: Message, cx: &mut Context<Self>) {
        let this = cx.entity().downgrade();
        cx.defer(move |cx| {
            this.update(cx, |chat, cx| chat.load_avatar(&message, cx)).ok();
        });
    }

    fn queued(&mut self, event: TwitchAlertEvent, message: &Message, test: bool) -> Queued {
        self.twitch_alerts.next_key += 1;
        Queued {
            alert: TwitchAlert {
                key: self.twitch_alerts.next_key,
                event,
                name: message.name.clone(),
                color: rgb_of(name_color(message)),
                title: message.label.as_ref().map(|l| l.text.clone()).unwrap_or_default(),
                text: message.text.trim().to_string(),
                avatar: None,
                emotes: Vec::new(),
                test,
            },
            author: message.author.clone(),
            emotes: message.emotes.clone(),
        }
    }

    fn with_images(&self, queued: &Queued) -> TwitchAlert {
        let emotes = queued
            .emotes
            .iter()
            .filter_map(|emote| match self.pictures.get(&emote.url)? {
                Picture::Ready(_, file) => Some((emote.range.clone(), file.clone())),
                // Sin bytes: se deja el hueco.
                Picture::Loading => Some((emote.range.clone(), Arc::default())),
                Picture::Failed => None,
            })
            .collect();
        TwitchAlert { avatar: self.avatars.get(&queued.author).cloned(), emotes, ..queued.alert.clone() }
    }

    /// Pasa a la siguiente alerta de la cola, o quita la que se ve si no quedan.
    fn next_twitch_alert(&mut self, cx: &mut Context<Self>) {
        let next = self.twitch_alerts.pending.pop_front();
        self.engine.set_twitch_alert(next.as_ref().map(|q| self.with_images(q)));
        self.twitch_alerts._timer = next.as_ref().map(|_| {
            let secs = self.alert_styles(cx).first().map_or(TwitchAlertStyle::default().duration_secs, |s| s.duration_secs);
            cx.spawn(async move |this, cx| {
                cx.background_executor().timer(Duration::from_secs(secs.into())).await;
                this.update(cx, |this, cx| this.next_twitch_alert(cx)).ok();
            })
        });
        self.twitch_alerts.current = next;
    }

    /// Estilos de las fuentes «Alertas de Twitch» de la escena activa.
    fn alert_styles(&self, cx: &App) -> Vec<TwitchAlertStyle> {
        let Some(main) = self.main.upgrade() else { return Vec::new() };
        let sources = &main.read(cx).config.active_scene().sources;
        sources
            .iter()
            .filter_map(|s| match &s.kind {
                SourceKind::TwitchAlerts(style) => Some(style.clone()),
                _ => None,
            })
            .collect()
    }
}
