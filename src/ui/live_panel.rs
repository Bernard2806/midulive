//! Panel lateral, como los que abre OBS al conectar Twitch: el chat combinado
//! de Twitch y YouTube y la información del stream de Twitch.

use super::chat::{self, Chat};
use super::main_view::MainView;
use super::twitch::{LANGUAGES, Twitch, lucide};
use super::youtube::YouTube;
use super::{AppIcon, palette};
use crate::config::Platform;
use crate::twitch::api;
use crate::twitch::chat::ChatStatus;
use crate::twitch::commands;
use crate::youtube::chat::Status as YtStatus;
use gpui_kit::component::button::{Button, ButtonVariants as _};
use gpui_kit::component::input::{Escape, IndentInline, Input, InputEvent, InputState, MoveDown, MoveUp, Position};
use gpui_kit::component::menu::{DropdownMenu as _, PopupMenuItem};
use gpui_kit::component::message_scroller::MessageScroller;
use gpui_kit::component::scroll::ScrollableElement as _;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{
    ActiveTheme as _, Disableable as _, IconName, Selectable as _, Sizable as _, StyledExt as _, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use std::time::Duration;

pub const PANEL_WIDTH: f32 = 340.;

/// Botón de la barra superior que muestra u oculta el panel.
pub fn toggle_button(selected: bool) -> Button {
    Button::new("toggle-chat-panel")
        .ghost()
        .small()
        .icon(AppIcon::MessageSquare.icon())
        .selected(selected)
        .tooltip("Panel de chat e información del stream")
}

/// A qué chats se envía lo que se escribe (si están los dos conectados).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SendTarget {
    All,
    Twitch,
    YouTube,
}

impl SendTarget {
    fn label(self) -> &'static str {
        match self {
            SendTarget::All => "Twitch y YouTube",
            SendTarget::Twitch => "Sólo Twitch",
            SendTarget::YouTube => "Sólo YouTube",
        }
    }
}


pub struct LivePanel {
    main: Entity<MainView>,
    chat: Entity<Chat>,
    twitch: Entity<Twitch>,
    youtube: Entity<YouTube>,
    tab: usize,
    target: SendTarget,
    message: Entity<InputState>,
    title: Entity<InputState>,
    category: Entity<InputState>,
    tags: Entity<InputState>,
    language: String,
    /// Categoría elegida de la lista de resultados (la del canal al cargar).
    category_pick: Option<api::Category>,
    results: Vec<api::Category>,
    searching: bool,
    search_seq: u64,
    loaded_revision: u64,
    form_error: Option<String>,
    /// Sugerencia de comando seleccionada y si el usuario cerró la lista (Esc).
    suggestion_ix: usize,
    suggestions_dismissed: bool,
    /// Veces que se ha construido (para comprobar qué se repinta).
    #[cfg(test)]
    renders: usize,
    _subs: Vec<Subscription>,
}

impl LivePanel {
    pub fn new(
        main: Entity<MainView>,
        chat: Entity<Chat>,
        twitch: Entity<Twitch>,
        youtube: Entity<YouTube>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let message = cx.new(|cx| InputState::new(window, cx).placeholder("Enviar un mensaje"));
        let title = cx.new(|cx| InputState::new(window, cx).placeholder("Título del directo"));
        let category = cx.new(|cx| InputState::new(window, cx).placeholder("Busca una categoría"));
        let tags = cx.new(|cx| InputState::new(window, cx).placeholder("Español, programacion"));
        let _subs = vec![
            cx.observe(&chat, |_, _, cx| cx.notify()),
            cx.observe(&youtube, |_, _, cx| cx.notify()),
            cx.observe_in(&twitch, window, |this: &mut Self, twitch, window, cx| {
                this.sync_form(&twitch, window, cx);
                cx.notify();
            }),
            cx.subscribe_in(&message, window, |this: &mut Self, _, ev: &InputEvent, window, cx| match ev {
                InputEvent::PressEnter { .. } => this.on_enter(window, cx),
                InputEvent::Change => {
                    this.suggestion_ix = 0;
                    this.suggestions_dismissed = false;
                    cx.notify();
                }
                _ => {}
            }),
            cx.subscribe_in(&category, window, |this: &mut Self, _, ev: &InputEvent, window, cx| {
                if matches!(ev, InputEvent::Change) {
                    this.category_changed(window, cx);
                }
            }),
            cx.subscribe_in(&title, window, |_, _, ev: &InputEvent, _, cx| {
                if matches!(ev, InputEvent::Change) {
                    cx.notify();
                }
            }),
        ];
        let mut this = Self {
            main,
            chat,
            twitch: twitch.clone(),
            youtube,
            tab: 0,
            target: SendTarget::All,
            message,
            title,
            category,
            tags,
            language: "es".into(),
            category_pick: None,
            results: Vec::new(),
            searching: false,
            search_seq: 0,
            loaded_revision: 0,
            form_error: None,
            suggestion_ix: 0,
            suggestions_dismissed: false,
            #[cfg(test)]
            renders: 0,
            _subs,
        };
        this.sync_form(&twitch, window, cx);
        this
    }

    /// Rellena el formulario cuando llega información del canal nueva.
    fn sync_form(&mut self, twitch: &Entity<Twitch>, window: &mut Window, cx: &mut Context<Self>) {
        let t = twitch.read(cx);
        if t.channel_revision == self.loaded_revision {
            return;
        }
        self.loaded_revision = t.channel_revision;
        let Some(info) = t.channel.clone() else { return };
        self.title.update(cx, |s, cx| s.set_value(info.title.clone(), window, cx));
        self.category.update(cx, |s, cx| s.set_value(info.game_name.clone(), window, cx));
        self.tags.update(cx, |s, cx| s.set_value(info.tags.join(", "), window, cx));
        self.language = if info.broadcaster_language.is_empty() { "other".into() } else { info.broadcaster_language };
        self.category_pick =
            (!info.game_id.is_empty()).then(|| api::Category { id: info.game_id, name: info.game_name });
        self.results.clear();
        self.searching = false;
        self.form_error = None;
    }

    /// (Twitch, YouTube): chats conectados a los que se puede escribir.
    fn available(&self, cx: &App) -> (bool, bool) {
        let t = self.twitch.read(cx);
        let y = self.youtube.read(cx);
        (t.user.is_some() && !t.expired, y.channel.is_some() && !y.expired)
    }

    /// (Twitch, YouTube): a dónde va el próximo mensaje según el selector.
    fn targets(&self, cx: &App) -> (bool, bool) {
        let (twitch, youtube) = self.available(cx);
        match self.target {
            SendTarget::All => (twitch, youtube),
            SendTarget::Twitch if twitch => (true, false),
            SendTarget::YouTube if youtube => (false, true),
            // El elegido ya no está conectado: se usa el que quede.
            _ => (twitch, youtube),
        }
    }

    fn send(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.message.read(cx).value().to_string();
        if text.trim().is_empty() {
            return;
        }
        let (to_twitch, to_youtube) = self.targets(cx);
        let command = text.trim_start().starts_with('/');
        let mut sent = false;
        if to_twitch {
            sent |= self.twitch.update(cx, |t, cx| t.send_chat(&text, cx));
        } else if command {
            self.chat.update(cx, |c, cx| c.push(chat::Line::Error("Los comandos sólo funcionan en el chat de Twitch".into()), cx));
        }
        if to_youtube && !command {
            sent |= self.youtube.update(cx, |y, cx| y.send_message(&text, cx));
        }
        if !to_twitch && !to_youtube {
            self.chat.update(cx, |c, cx| c.push(chat::Line::Error("Conecta Twitch o YouTube para escribir en el chat".into()), cx));
        }
        if sent {
            self.message.update(cx, |s, cx| s.set_value("", window, cx));
        }
    }

    fn category_changed(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.category.read(cx).value().trim().to_string();
        if self.category_pick.as_ref().is_some_and(|c| c.name == query) {
            return;
        }
        // Al escribir, la categoría anterior deja de estar elegida.
        self.category_pick = None;
        self.search_seq += 1;
        let seq = self.search_seq;
        self.searching = !query.is_empty();
        if query.is_empty() {
            self.results.clear();
            cx.notify();
            return;
        }
        let twitch = self.twitch.clone();
        cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(Duration::from_millis(300)).await;
            let search = this
                .update(cx, |this, cx| {
                    if this.search_seq != seq {
                        return None;
                    }
                    twitch.read(cx).search_categories(query)
                })
                .ok()
                .flatten();
            let Some(search) = search else { return };
            let result = search.await;
            this.update(cx, |this, cx| {
                if this.search_seq != seq {
                    return;
                }
                this.searching = false;
                this.results = result.unwrap_or_else(|e| {
                    log::warn!("Búsqueda de categorías: {e:#}");
                    Vec::new()
                });
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    fn pick(&mut self, category: api::Category, window: &mut Window, cx: &mut Context<Self>) {
        self.search_seq += 1;
        self.searching = false;
        self.results.clear();
        let name = category.name.clone();
        self.category_pick = Some(category);
        self.category.update(cx, |s, cx| s.set_value(name, window, cx));
        cx.notify();
    }

    fn save(&mut self, cx: &mut Context<Self>) {
        match self.form_info(cx) {
            Ok(info) => {
                self.form_error = None;
                self.twitch.update(cx, |t, cx| t.save_channel(info, cx));
            }
            Err(error) => self.form_error = Some(error),
        }
        cx.notify();
    }

    fn form_info(&self, cx: &App) -> Result<api::ChannelInfo, String> {
        let title = self.title.read(cx).value().trim().to_string();
        if title.is_empty() {
            return Err("El título no puede estar vacío".into());
        }
        if title.chars().count() > 140 {
            return Err("El título admite como máximo 140 caracteres".into());
        }
        let category_text = self.category.read(cx).value().trim().to_string();
        let (game_id, game_name) = match &self.category_pick {
            Some(c) => (c.id.clone(), c.name.clone()),
            None if category_text.is_empty() => (String::new(), String::new()),
            None => return Err("Elige la categoría de la lista de resultados".into()),
        };
        let tags = api::parse_tags(&self.tags.read(cx).value())?;
        Ok(api::ChannelInfo { title, game_id, game_name, broadcaster_language: self.language.clone(), tags })
    }

    fn close(&mut self, cx: &mut Context<Self>) {
        self.main.update(cx, |m, cx| {
            m.config.ui.twitch_panel = false;
            m.settings_changed(cx);
        });
    }
}

impl LivePanel {
    /// Avisos de estado de cada chat (conectando, sin directo, sesión caducada…).
    fn chat_statuses(&self, cx: &App) -> Vec<(Platform, String, Hsla)> {
        let muted = cx.theme().muted_foreground;
        let mut statuses = Vec::new();
        let t = self.twitch.read(cx);
        if t.user.is_some() {
            match &t.chat_status {
                _ if t.expired => statuses.push((Platform::Twitch, "Sesión caducada: vuelve a conectar en Ajustes → Emisión".into(), palette::warn())),
                ChatStatus::Connected => {}
                ChatStatus::Connecting => statuses.push((Platform::Twitch, "Conectando al chat…".into(), muted)),
                ChatStatus::Disconnected(error) => {
                    statuses.push((Platform::Twitch, format!("Chat desconectado, reintentando… ({error})"), palette::warn()))
                }
            }
        }
        let y = self.youtube.read(cx);
        if y.channel.is_some() {
            match &y.status {
                _ if y.expired => statuses.push((Platform::YouTube, "Sesión caducada: vuelve a conectar en Ajustes → Emisión".into(), palette::warn())),
                YtStatus::Live { .. } => {}
                YtStatus::Waiting => statuses.push((Platform::YouTube, "El chat aparecerá cuando empiece el directo".into(), muted)),
                YtStatus::Error(error) => statuses.push((Platform::YouTube, error.clone(), palette::warn())),
            }
        }
        statuses
    }

    fn chat_tab(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme().clone();
        let statuses = self.chat_statuses(cx);
        let c = self.chat.read(cx);
        let empty = c.lines().is_empty();
        let on_stream = c.on_stream_message().map(|m| format!("{}: {}", m.name, m.text));
        let scroller_state = c.scroller.clone();
        let (twitch_ok, youtube_ok) = self.available(cx);
        let writable = (twitch_ok && self.twitch.read(cx).chat_status == ChatStatus::Connected)
            || (youtube_ok && self.youtube.read(cx).is_live());
        let (weak_chat, weak_twitch) = (self.chat.downgrade(), self.twitch.downgrade());
        let scroller = MessageScroller::new("live-chat", scroller_state, move |ix, _, cx| {
            let (Some(chat), Some(twitch)) = (weak_chat.upgrade(), weak_twitch.upgrade()) else {
                return div().into_any_element();
            };
            let c = chat.read(cx);
            match c.lines().get(ix) {
                Some(line) => {
                    let on_stream = c.on_stream == Some(line.key);
                    chat::chat_line(ix, line, on_stream, twitch.read(cx), chat.downgrade(), cx)
                }
                None => div().into_any_element(),
            }
        })
        .with_jump_button_label("Ir a lo último")
        .with_row_style(StyleRefinement::default().px_2().pb(px(2.)))
        .size_full();
        let send = Button::new("chat-send")
            .primary()
            .icon(AppIcon::Send.icon())
            .tooltip("Enviar (Intro)")
            .disabled(!writable)
            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| this.send(window, cx)));
        v_flex()
            .flex_1()
            .min_h_0()
            .children(statuses.into_iter().map(|(platform, text, color)| {
                h_flex()
                    .flex_none()
                    .gap_1p5()
                    .px_3()
                    .py_1()
                    .text_xs()
                    .text_color(color)
                    .child(super::platform_logo_sized(platform, 12., theme.muted_foreground))
                    .child(div().flex_1().min_w_0().truncate().child(text))
            }))
            .when_some(on_stream, |el, text| {
                el.child(
                    h_flex()
                        .flex_none()
                        .gap_2()
                        .mx_2()
                        .mt_1()
                        .pl_2()
                        .pr_1()
                        .py_1()
                        .rounded(theme.radius)
                        .bg(palette::accent().opacity(0.16))
                        .child(AppIcon::MonitorUp.icon().small().text_color(palette::accent()))
                        .child(div().flex_1().min_w_0().text_xs().truncate().child(format!("En el directo · {text}")))
                        .child(
                            Button::new("chat-hide-on-stream")
                                .ghost()
                                .xsmall()
                                .label("Quitar")
                                .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                    this.chat.update(cx, |c, cx| c.hide_on_stream(cx));
                                })),
                        ),
                )
            })
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    // Si el panel es muy bajo, el aviso de chat vacío no se sale por debajo.
                    .overflow_hidden()
                    .debug_selector(|| "chat-messages".into())
                    .child(scroller)
                    .when(empty, |el| {
                        el.child(
                            // Sin `top_0`/`left_0` el bloque absoluto queda en su posición
                            // estática, debajo del scroller: fuera del panel, encima del dock.
                            v_flex()
                                .absolute()
                                .top_0()
                                .left_0()
                                .size_full()
                                .debug_selector(|| "chat-empty".into())
                                .items_center()
                                .justify_center()
                                .gap_1()
                                .text_color(theme.muted_foreground)
                                .child(AppIcon::MessageSquare.icon().with_size(px(24.)))
                                .child(div().text_sm().child("Bienvenido al chat"))
                                .child(
                                    div()
                                        .text_xs()
                                        .child("Pasa el ratón por un mensaje para mostrarlo en el directo"),
                                ),
                        )
                    }),
            )
            .child(
                h_flex()
                    .flex_none()
                    .gap_2()
                    .p_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .relative()
                    .when_some(self.target_selector(cx), |el, selector| el.child(selector))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .capture_action(cx.listener(|this, _: &MoveUp, _, cx| this.move_suggestion(-1, cx)))
                            .capture_action(cx.listener(|this, _: &MoveDown, _, cx| this.move_suggestion(1, cx)))
                            .capture_action(cx.listener(|this, _: &IndentInline, window, cx| {
                                if let Some(command) = this.selected_suggestion(cx) {
                                    this.complete(command, window, cx);
                                    cx.stop_propagation();
                                }
                            }))
                            .capture_action(cx.listener(|this, _: &Escape, _, cx| {
                                if !this.suggestions(cx).is_empty() {
                                    this.suggestions_dismissed = true;
                                    cx.stop_propagation();
                                    cx.notify();
                                }
                            }))
                            .child(Input::new(&self.message).disabled(!writable)),
                    )
                    .child(send)
                    .when_some(self.command_popup(cx), |el, popup| el.child(popup)),
            )
    }

    /// Selector de destino del mensaje, sólo con Twitch y YouTube conectados a la vez.
    fn target_selector(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let (twitch, youtube) = self.available(cx);
        if !(twitch && youtube) {
            return None;
        }
        let muted = cx.theme().muted_foreground;
        let logos = h_flex()
            .gap_0p5()
            .when(self.target != SendTarget::YouTube, |el| el.child(super::platform_logo_sized(Platform::Twitch, 14., muted)))
            .when(self.target != SendTarget::Twitch, |el| el.child(super::platform_logo_sized(Platform::YouTube, 14., muted)));
        let weak = cx.entity().downgrade();
        let current = self.target;
        Some(
            Button::new("chat-target")
                .ghost()
                .small()
                .child(logos)
                .tooltip(format!("Enviar a: {}", current.label()))
                .dropdown_menu(move |mut menu, _, _| {
                    for target in [SendTarget::All, SendTarget::Twitch, SendTarget::YouTube] {
                        let weak = weak.clone();
                        menu = menu.item(PopupMenuItem::new(target.label()).checked(target == current).on_click(move |_, _, cx| {
                            weak.update(cx, |this, cx| {
                                this.target = target;
                                cx.notify();
                            })
                            .ok();
                        }));
                    }
                    menu
                })
                .into_any_element(),
        )
    }

    /// Comandos que encajan con lo escrito (vacío si no se está escribiendo uno).
    fn suggestions(&self, cx: &App) -> Vec<&'static commands::CommandInfo> {
        if self.suggestions_dismissed {
            return Vec::new();
        }
        commands::suggestions(&self.message.read(cx).value())
    }

    fn selected_suggestion(&self, cx: &App) -> Option<&'static commands::CommandInfo> {
        let suggestions = self.suggestions(cx);
        suggestions.get(self.suggestion_ix.min(suggestions.len().saturating_sub(1))).copied()
    }

    fn move_suggestion(&mut self, delta: isize, cx: &mut Context<Self>) {
        let count = self.suggestions(cx).len();
        if count == 0 {
            return;
        }
        let ix = self.suggestion_ix.min(count - 1) as isize + delta;
        self.suggestion_ix = ix.rem_euclid(count as isize) as usize;
        cx.stop_propagation();
        cx.notify();
    }

    /// Escribe «/comando » en el campo, con el cursor al final.
    fn complete(&mut self, command: &commands::CommandInfo, window: &mut Window, cx: &mut Context<Self>) {
        let text = format!("/{} ", command.name);
        let end = text.len() as u32;
        self.message.update(cx, |s, cx| {
            s.set_value(text, window, cx);
            s.set_cursor_position(Position::new(0, end), window, cx);
        });
        self.suggestion_ix = 0;
        cx.notify();
    }

    /// Intro: si hay sugerencias, completa el comando; si ya está completo y
    /// no necesita argumentos, lo ejecuta.
    fn on_enter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(command) = self.selected_suggestion(cx) {
            let typed = self.message.read(cx).value().trim().to_lowercase();
            let exact = typed == format!("/{}", command.name);
            if !exact || command.args.starts_with('<') {
                self.complete(command, window, cx);
                return;
            }
        }
        self.send(window, cx);
    }

    /// Lista de comandos sobre el campo de mensaje, o la ayuda del comando que se está escribiendo.
    fn command_popup(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        let theme = cx.theme().clone();
        let suggestions = self.suggestions(cx);
        let popup = || {
            v_flex()
                .absolute()
                .bottom_full()
                .left_2()
                .right_2()
                .mb_1()
                .p_1()
                .rounded(theme.radius)
                .border_1()
                .border_color(theme.border)
                .bg(theme.popover)
                .shadow_lg()
        };
        if suggestions.is_empty() {
            // Ya escrito el comando: recuerda sus argumentos.
            let text = self.message.read(cx).value();
            let name = text.strip_prefix('/')?.split_whitespace().next()?.to_lowercase();
            let command = commands::COMMANDS.iter().find(|c| c.name == name && !c.args.is_empty())?;
            return Some(
                popup()
                    .px_2()
                    .child(
                        h_flex()
                            .gap_1()
                            .text_xs()
                            .child(div().font_semibold().child(format!("/{}", command.name)))
                            .child(div().text_color(theme.muted_foreground).child(command.args)),
                    )
                    .into_any_element(),
            );
        }
        // Ventana de 8 sugerencias que contiene la seleccionada.
        const VISIBLE: usize = 8;
        let selected = self.suggestion_ix.min(suggestions.len() - 1);
        let first = selected.saturating_sub(VISIBLE - 1);
        let rows = suggestions.iter().enumerate().skip(first).take(VISIBLE).map(|(ix, command)| {
            let command: &'static commands::CommandInfo = command;
            v_flex()
                .id(("twitch-command", ix))
                .px_2()
                .py_1()
                .rounded(theme.radius)
                .cursor_pointer()
                .when(ix == selected, |el| el.bg(palette::row_selected()))
                .hover(|s| s.bg(palette::row_hover()))
                .child(
                    h_flex()
                        .gap_1()
                        .text_sm()
                        .child(div().font_semibold().child(format!("/{}", command.name)))
                        .child(div().text_xs().text_color(theme.muted_foreground).child(command.args)),
                )
                .child(div().text_xs().text_color(theme.muted_foreground).child(command.help))
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                    this.complete(command, window, cx);
                    this.message.update(cx, |s, cx| s.focus(window, cx));
                }))
        });
        Some(
            popup()
                .children(rows)
                .child(
                    div()
                        .px_2()
                        .pt_1()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("↑↓ elegir · Tab o Intro completar · Esc cerrar"),
                )
                .into_any_element(),
        )
    }

    fn info_tab(&self, cx: &mut Context<Self>) -> Div {
        let t = self.twitch.read(cx);
        let busy = t.channel_busy;
        let error = self.form_error.clone().or_else(|| t.channel_error.clone());
        let loaded = t.channel.is_some();
        // El mismo editor que OBS integra en su panel «Información del stream».
        let notification_url = t.user.as_ref().map(|u| {
            format!("https://dashboard.twitch.tv/popout/u/{}/stream-manager/edit-stream-info", u.login)
        });
        let theme = cx.theme();
        let muted = theme.muted_foreground;
        let label = |text: &'static str| div().text_xs().font_semibold().text_color(muted).child(text);
        let title_len = self.title.read(cx).value().chars().count();

        let mut languages: Vec<(String, String)> =
            LANGUAGES.iter().map(|(code, name)| (code.to_string(), name.to_string())).collect();
        if !languages.iter().any(|(code, _)| *code == self.language) {
            languages.push((self.language.clone(), self.language.to_uppercase()));
        }
        let current = languages.iter().find(|(code, _)| *code == self.language).map(|(_, n)| n.clone()).unwrap_or_default();
        let weak = cx.entity().downgrade();
        let selected = self.language.clone();
        let language = Button::new("twitch-language").outline().small().label(current).dropdown_caret(true).dropdown_menu(
            move |mut menu, _, _| {
                for (code, name) in languages.iter().cloned() {
                    let weak = weak.clone();
                    let checked = code == selected;
                    menu = menu.item(PopupMenuItem::new(name).checked(checked).on_click(move |_, _, cx| {
                        weak.update(cx, |this, cx| {
                            this.language = code.clone();
                            cx.notify();
                        })
                        .ok();
                    }));
                }
                menu
            },
        );

        let results = self.results.iter().enumerate().map(|(ix, category)| {
            let category = category.clone();
            div()
                .id(("twitch-category", ix))
                .px_2()
                .py_1p5()
                .rounded(theme.radius)
                .text_sm()
                .cursor_pointer()
                .hover(|s| s.bg(palette::row_hover()))
                .child(category.name.clone())
                .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| this.pick(category.clone(), window, cx)))
        });
        let no_results = !self.searching && self.results.is_empty() && self.category_pick.is_none() && {
            !self.category.read(cx).value().trim().is_empty()
        };
        let body = v_flex()
            .gap_4()
            .p_3()
            .child(
                v_flex()
                    .gap_1p5()
                    .child(h_flex().justify_between().child(label("TÍTULO")).child(
                        div().text_xs().text_color(if title_len > 140 { palette::live() } else { muted }).child(format!("{title_len}/140")),
                    ))
                    .child(Input::new(&self.title).small()),
            )
            .child(
                v_flex()
                    .gap_1p5()
                    .child(label("CATEGORÍA"))
                    .child(Input::new(&self.category).small().prefix(lucide("search").small().text_color(muted)))
                    .when(self.searching, |el| el.child(div().text_xs().text_color(muted).child("Buscando…")))
                    .when(no_results, |el| el.child(div().text_xs().text_color(muted).child("Sin resultados")))
                    .when(!self.results.is_empty(), |el| {
                        el.child(
                            v_flex()
                                .p_1()
                                .rounded(theme.radius)
                                .border_1()
                                .border_color(theme.border)
                                .bg(theme.popover)
                                .children(results),
                        )
                    }),
            )
            .child(
                v_flex()
                    .gap_1p5()
                    .child(label("ETIQUETAS"))
                    .child(Input::new(&self.tags).small())
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child("Separadas por comas. Hasta 10, sólo letras y números (máx. 25 caracteres)."),
                    ),
            )
            .child(v_flex().gap_1p5().child(label("IDIOMA")).child(h_flex().child(language)))
            .when_some(notification_url, |el, url| {
                el.child(
                    v_flex()
                        .gap_1p5()
                        .child(label("NOTIFICACIÓN DE DIRECTO"))
                        .child(div().text_xs().text_color(muted).child(
                            "Twitch no deja cambiarla desde aplicaciones externas: se edita en su panel, junto al resto de la información.",
                        ))
                        .child(
                            h_flex().child(
                                Button::new("twitch-notification")
                                    .outline()
                                    .small()
                                    .icon(lucide("external-link"))
                                    .label("Editar en Twitch")
                                    .on_click(move |_, _, cx| cx.open_url(&url)),
                            ),
                        ),
                )
            })
            .when_some(error, |el, error| {
                el.child(
                    div()
                        .px_3()
                        .py_2()
                        .rounded(theme.radius)
                        .bg(palette::live().opacity(0.12))
                        .text_color(palette::live())
                        .text_xs()
                        .child(error),
                )
            });
        v_flex()
            .flex_1()
            .min_h_0()
            .child(div().flex_1().min_h_0().child(v_flex().size_full().overflow_y_scrollbar().child(body)))
            .child(
                h_flex()
                    .flex_none()
                    .gap_2()
                    .p_2()
                    .border_t_1()
                    .border_color(theme.border)
                    .child(
                        Button::new("twitch-reload")
                            .ghost()
                            .small()
                            .icon(lucide("refresh-cw"))
                            .tooltip("Volver a cargar desde Twitch")
                            .disabled(busy)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| {
                                this.twitch.update(cx, |t, cx| t.load_channel(cx));
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("twitch-save")
                            .primary()
                            .small()
                            .label("Actualizar")
                            .loading(busy)
                            .disabled(busy || !loaded)
                            .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.save(cx))),
                    ),
            )
    }
}

impl Render for LivePanel {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        #[cfg(test)]
        {
            self.renders += 1;
        }
        let theme = cx.theme().clone();
        let (twitch_on, youtube_on) = (self.twitch.read(cx).user.is_some(), self.youtube.read(cx).channel.is_some());
        let dot = |ok: bool, expired: bool| if expired { palette::warn() } else if ok { palette::ok() } else { theme.muted_foreground };
        let t = self.twitch.read(cx);
        let twitch_dot = dot(t.chat_status == ChatStatus::Connected, t.expired);
        let y = self.youtube.read(cx);
        let youtube_dot = dot(y.is_live(), y.expired);
        let platform = |platform: Platform, color: Hsla| {
            h_flex()
                .gap_1()
                .child(super::platform_logo_sized(platform, 16., theme.muted_foreground))
                .child(div().size(px(6.)).rounded_full().bg(color))
        };
        let header = h_flex()
            .flex_none()
            .h(px(36.))
            .pl_3()
            .pr_1()
            .gap_3()
            .border_b_1()
            .border_color(theme.border)
            .child(div().flex_1().min_w_0().text_sm().font_semibold().child("Chat"))
            .when(twitch_on, |el| el.child(platform(Platform::Twitch, twitch_dot)))
            .when(youtube_on, |el| el.child(platform(Platform::YouTube, youtube_dot)))
            .child(
                Button::new("chat-panel-close")
                    .ghost()
                    .xsmall()
                    .icon(IconName::Close)
                    .tooltip("Ocultar el panel")
                    .on_click(cx.listener(|this, _: &ClickEvent, _, cx| this.close(cx))),
            );
        // La información del stream es de Twitch: sin Twitch sólo queda el chat.
        if !twitch_on {
            self.tab = 0;
        }
        let labels: &[&str] = if twitch_on { &["Chat", "Información del stream"] } else { &["Chat"] };
        let tabs = TabBar::new("chat-panel-tabs")
            .underline()
            .small()
            .px_2()
            .selected_index(self.tab)
            .children(labels.iter().map(|label| Tab::new().label(*label)))
            .on_click(cx.listener(|this, ix: &usize, _, cx| {
                this.tab = *ix;
                cx.notify();
            }));
        let body = if self.tab == 0 { self.chat_tab(cx) } else { self.info_tab(cx) };
        v_flex()
            .w(px(PANEL_WIDTH))
            .flex_none()
            .h_full()
            .min_h_0()
            .bg(palette::panel())
            .border_l_1()
            .border_color(cx.theme().border)
            .child(header)
            .child(div().flex_none().child(tabs))
            .child(body)
    }
}

#[cfg(test)]
impl LivePanel {
    pub fn set_tab(&mut self, tab: usize, cx: &mut Context<Self>) {
        self.tab = tab;
        cx.notify();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    // `gpui_kit::*` también exporta un `test`: el atributo que genera `gpui_kit::test` debe ser el de Rust.
    use crate::config::{Config, SourceKind, TwitchAccount, YouTubeAccount};
    use crate::ui::chat::Line;
    use crate::ui::main_view::Shell;
    use crate::ui::settings;
    use core::prelude::v1::test;
    use gpui_kit::component::WindowExt as _;

    fn frame(window: &mut Window, cx: &mut App) {
        window.refresh();
        let _ = window.draw(cx);
    }

    fn config_with_accounts() -> Config {
        let dir = std::env::temp_dir().join(format!("midulive-chat-test-{}", std::process::id()));
        crate::config::use_test_dir(dir);
        let mut config = Config::default();
        config.audio.mic_enabled = false;
        config.audio.system_enabled = false;
        config.ui.twitch_panel = true;
        config.twitch = Some(TwitchAccount {
            user_id: "1".into(),
            login: "midudev".into(),
            display_name: "midudev".into(),
            access_token: "a".into(),
            refresh_token: "r".into(),
        });
        config.youtube = Some(YouTubeAccount {
            channel_id: "UC1".into(),
            title: "midudev".into(),
            access_token: "a".into(),
            refresh_token: "r".into(),
        });
        config
    }

    /// El panel está cacheado: los frames del preview (30-60 por segundo) no lo
    /// reconstruyen, pero un mensaje nuevo sí se ve.
    #[gpui_kit::test]
    fn chat_panel_is_rebuilt_only_when_it_changes(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let config = config_with_accounts();
        let (handle, shell) = cx
            .update(|cx| {
                gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                    cx.new(|cx| Shell::new(config, window, cx))
                })
            })
            .expect("open window");
        let draw = |cx: &mut TestAppContext| {
            cx.update_window(handle, |_, window, cx| {
                let _ = window.draw(cx);
            })
            .unwrap()
        };
        cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
        draw(cx);
        let (main, panel) = shell.read_with(cx, |s, _| (s.main().clone(), s.chat_panel().cloned()));
        let panel = panel.expect("el panel se muestra con una cuenta conectada");
        let chat = main.read_with(cx, |m, _| m.chat.clone());
        let renders = |cx: &mut TestAppContext| panel.read_with(cx, |p, _| p.renders);
        let start = renders(cx);
        for _ in 0..3 {
            shell.update(cx, |s, cx| s.notify_preview(cx));
            draw(cx);
        }
        assert_eq!(renders(cx), start, "los frames del preview no reconstruyen el chat");
        chat.update(cx, |c, cx| c.push(chat::Line::Notice("Hola desde el test".into()), cx));
        draw(cx);
        assert_eq!(renders(cx), start + 1, "un mensaje nuevo repinta el chat");
        main.update(cx, |m, _| m.engine.shutdown());
    }

    #[gpui_kit::test]
    #[cfg_attr(not(debug_assertions), ignore = "los selectores de depuración sólo existen en debug")]
    fn empty_chat_notice_stays_inside_the_panel(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let config = config_with_accounts();
        let options = WindowOptions {
            window_bounds: Some(WindowBounds::Windowed(Bounds {
                origin: point(px(0.), px(0.)),
                size: size(px(1320.), px(860.)),
            })),
            ..WindowOptions::default()
        };
        let (handle, shell) = cx
            .update(|cx| gpui_kit::open_window(options, cx, |window, cx| cx.new(|cx| Shell::new(config, window, cx))))
            .expect("open window");
        cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
        let main = shell.read_with(cx, |s, _| s.main().clone());
        let mut cx = VisualTestContext::from_window(handle, cx);
        let area = cx.debug_bounds("chat-messages").expect("zona de mensajes del chat");
        let notice = cx.debug_bounds("chat-empty").expect("aviso de chat vacío");
        // Antes quedaba justo debajo de la zona de mensajes, pintado encima del dock.
        assert_eq!(notice, area, "el aviso ocupa la zona de mensajes: {notice:?} vs {area:?}");
        main.update(&mut cx, |m, _| m.engine.shutdown());
    }

    #[gpui_kit::test]
    fn on_stream_button_is_centered_on_its_line(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let config = config_with_accounts();
        let (handle, shell) = cx
            .update(|cx| {
                gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                    cx.new(|cx| Shell::new(config, window, cx))
                })
            })
            .expect("open window");
        let main = shell.read_with(cx, |s, _| s.main().clone());
        let (twitch, chat) = main.read_with(cx, |m, _| (m.twitch.clone(), m.chat.clone()));
        twitch.update(cx, |t, cx| t.fake_session(cx));
        let key = chat.read_with(cx, |c, _| c.lines()[1].key);
        chat.update(cx, |c, cx| c.toggle_on_stream(key, cx));
        cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
        let mut cx = VisualTestContext::from_window(handle, cx);
        let line = cx.debug_bounds("chat-line-on-stream").expect("línea en el directo");
        let button = cx.debug_bounds("chat-on-stream-button").expect("botón de la línea");
        assert_eq!(button.size.height, line.size.height, "la caja del botón ocupa la altura de la línea");
        assert!(button.right() <= line.right() && button.top() >= line.top(), "{button:?} dentro de {line:?}");
        main.update(&mut cx, |m, _| m.engine.shutdown());
    }

    #[gpui_kit::test]
    fn combined_chat_info_on_stream_and_settings(cx: &mut TestAppContext) {
        cx.update(|cx| {
            gpui_kit::init(cx);
            cx.set_reduce_motion(true);
        });
        let config = config_with_accounts();
        let (handle, shell) = cx
            .update(|cx| {
                gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
                    cx.new(|cx| Shell::new(config, window, cx))
                })
            })
            .expect("open window");
        cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
        let (main, panel) = shell.read_with(cx, |s, _| (s.main().clone(), s.chat_panel().cloned()));
        let panel = panel.expect("el panel se muestra con una cuenta conectada");
        let (twitch, youtube, chat) = main.read_with(cx, |m, _| (m.twitch.clone(), m.youtube.clone(), m.chat.clone()));
        // Sin Client ID (tests) las sesiones guardadas quedan caducadas, sin red.
        assert!(twitch.read_with(cx, |t, _| t.expired && t.user.is_some()));
        assert!(youtube.read_with(cx, |y, _| y.expired && y.channel.is_some()));

        twitch.update(cx, |t, cx| t.fake_session(cx));
        youtube.update(cx, |y, cx| y.fake_session(cx));
        cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
        chat.read_with(cx, |c, _| {
            assert_eq!(c.lines().len(), 6, "4 líneas de Twitch y 2 de YouTube en el mismo chat");
            // El mensaje del usuario baneado queda marcado como eliminado.
            assert!(c.lines()[2].deleted);
        });
        // Los dos conectados: aparece el selector de destino.
        assert!(panel.read_with(cx, |p, cx| p.available(cx) == (true, true)));

        // Mostrar un mensaje en el directo añade la fuente «Mensaje del chat» a la escena.
        let key = chat.read_with(cx, |c, _| c.lines()[1].key);
        chat.update(cx, |c, cx| c.toggle_on_stream(key, cx));
        cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
        main.read_with(cx, |m, _| {
            let sources = &m.config.active_scene().sources;
            assert_eq!(sources.iter().filter(|s| matches!(s.kind, SourceKind::Chat(_))).count(), 1);
            assert_eq!(m.chat_highlight.as_ref().map(|h| h.name.as_str()), Some("viewer"));
        });
        // Otro mensaje lo sustituye sin duplicar la fuente; repetir lo quita.
        let other = chat.read_with(cx, |c, _| c.lines()[4].key);
        chat.update(cx, |c, cx| c.toggle_on_stream(other, cx));
        chat.update(cx, |c, cx| c.toggle_on_stream(other, cx));
        main.read_with(cx, |m, _| {
            assert_eq!(m.config.active_scene().sources.iter().filter(|s| matches!(s.kind, SourceKind::Chat(_))).count(), 1);
            assert!(m.chat_highlight.is_none());
        });
        // Con mucho chat la línea sale del historial, pero sigue en el directo:
        // el aviso la muestra y moderar a su autor la quita.
        chat.update(cx, |c, cx| c.toggle_on_stream(key, cx));
        let author = chat.read_with(cx, |c, _| c.on_stream_message().map(|m| m.author.clone())).unwrap();
        chat.update(cx, |c, cx| {
            for i in 0..600 {
                c.push(super::chat::Line::Notice(format!("línea {i}")), cx);
            }
        });
        assert!(chat.read_with(cx, |c, _| c.lines().iter().all(|l| l.key != key)));
        assert!(chat.read_with(cx, |c, _| c.on_stream_message().is_some()));
        chat.update(cx, |c, cx| c.mark_deleted(|m| m.author == author, cx));
        assert!(chat.read_with(cx, |c, _| c.on_stream.is_none() && c.on_stream_message().is_none()));
        assert!(main.read_with(cx, |m, _| m.chat_highlight.is_none()));
        cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();

        // El formulario se rellena con la información del canal de Twitch.
        panel.read_with(cx, |p, cx| {
            assert_eq!(p.title.read(cx).value().as_ref(), "Programando Midulive");
            assert_eq!(p.tags.read(cx).value().as_ref(), "Español, programacion");
            assert_eq!(p.category_pick.as_ref().map(|c| c.id.as_str()), Some("1469308723"));
        });
        panel.update(cx, |p, cx| p.set_tab(1, cx));
        cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
        let info = panel.read_with(cx, |p, cx| p.form_info(cx)).unwrap();
        assert_eq!(info.tags, ["Español", "programacion"]);

        // Ajustes → Emisión con las dos cuentas vinculadas.
        cx.update_window(handle, |_, window, cx| {
            main.update(cx, |m, cx| settings::open_tab(m, 0, window, cx));
            frame(window, cx);
            assert!(window.has_active_dialog(cx));
            window.close_dialog(cx);
        })
        .unwrap();

        // Autocompletado de comandos: «/ba» sugiere /ban; Tab/Intro lo completa.
        panel.update(cx, |p, cx| p.set_tab(0, cx));
        cx.update_window(handle, |_, window, cx| {
            panel.update(cx, |p, cx| {
                p.message.update(cx, |s, cx| s.set_value("/ba", window, cx));
                let names: Vec<_> = p.suggestions(cx).iter().map(|c| c.name).collect();
                assert_eq!(names, ["ban"]);
                p.on_enter(window, cx);
                assert_eq!(p.message.read(cx).value().as_ref(), "/ban ");
                assert!(p.suggestions(cx).is_empty());
            });
            frame(window, cx);
            // Un comando incompleto no se envía: avisa en el chat.
            panel.update(cx, |p, cx| p.on_enter(window, cx));
            frame(window, cx);
        })
        .unwrap();
        chat.read_with(cx, |c, _| {
            assert!(matches!(&c.lines().back().unwrap().line, Line::Error(e) if e.starts_with("Uso: /ban")));
        });

        // Ocultar el panel lo quita de la ventana.
        main.update(cx, |m, cx| m.toggle_chat_panel(cx));
        cx.update_window(handle, |_, window, cx| frame(window, cx)).unwrap();
        assert!(shell.read_with(cx, |s, _| s.chat_panel().is_none()));
    }
}
