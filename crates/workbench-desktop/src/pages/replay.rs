//! Replay: edit a request and resend it as often as needed.
//!
//! Left, the project's sessions grouped by collection; right, the open
//! session tabs. Each session has a target bar (scheme, host, port, SNI),
//! an editable request, the response of the shown send with status, size
//! and time, a send history with previous/next navigation, and an optional
//! inspector of the request's fields. `{{variables}}` resolve from the
//! active environment when sending; references are highlighted in the
//! editor, unknown ones in red.
//!
//! All state lives in [`crate::state::replay`]; this page owns only the
//! per-session widgets and pushes state into them when it changed on its
//! own (see `sync`).

pub mod dialogs;
mod sessions;

use std::collections::HashMap;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{InputEvent, TextDecoration};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{
    ActiveTheme, ColorName, Disableable, Icon, Sizable, StyledExt, h_flex, h_resizable,
    resizable_panel, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use workbench_core::net::ParsedResponse;

use super::PageId;
use crate::state::AppState;
use crate::state::environment::{is_dynamic, variable_refs};
use crate::state::replay::{SendEntry, SendOutcome, SendSettings, SessionNotice};
use crate::widgets::inspector_panel::{InspectedMessage, InspectorEvent, InspectorPanel};
use crate::widgets::message_editor::{HttpMessage, MessageBody, MessageEditor};
use crate::widgets::target_bar::{TargetBar, TargetBarEvent};
use crate::widgets::{
    MessageKind, empty_state, format_bytes, format_time, inline_message, status_tag, text_color,
};

actions!(
    replay,
    [
        SendRequest,
        NewSession,
        CloseSession,
        ToggleInspector,
        ImportCurl
    ]
);

struct KeysBound;
impl Global for KeysBound {}

fn bind_keys(cx: &mut App) {
    if cx.has_global::<KeysBound>() {
        return;
    }
    cx.set_global(KeysBound);
    let context = Some("ReplayPage");
    cx.bind_keys([
        KeyBinding::new(crate::secondary!("enter"), SendRequest, context),
        KeyBinding::new(crate::secondary!("t"), NewSession, context),
        KeyBinding::new(crate::secondary!("w"), CloseSession, context),
        KeyBinding::new(crate::secondary!("i"), ToggleInspector, context),
        KeyBinding::new(crate::secondary!("shift-i"), ImportCurl, context),
    ]);
}

pub fn build(_: PageId, window: &mut Window, cx: &mut App) -> AnyView {
    bind_keys(cx);
    cx.new(|cx| ReplayPage::new(window, cx)).into()
}

/// Widgets of one session, created when its tab is first shown.
pub(crate) struct SessionView {
    pub(crate) request: Entity<MessageEditor>,
    pub(crate) response: Entity<MessageEditor>,
    pub(crate) target: Entity<TargetBar>,
    pub(crate) inspector: Entity<InspectorPanel>,
    /// Read-only inspector of the shown response.
    pub(crate) response_inspector: Entity<InspectorPanel>,
    /// Runtime revision last pushed into the widgets.
    revision: Option<u64>,
    /// History entry (index, seq) the response editor shows.
    response_key: Option<(usize, u64)>,
    /// Request text and environment revision the highlights were made for.
    highlight_key: Option<(String, u64)>,
    _subscriptions: Vec<Subscription>,
}

pub struct ReplayPage {
    state: Entity<AppState>,
    pub(crate) views: HashMap<String, SessionView>,
    pub(crate) inspector_open: bool,
    /// The inspector shows the response instead of the request.
    pub(crate) inspect_response: bool,
    focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl ReplayPage {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        let subscriptions = vec![cx.observe(&state, |_, state, cx| {
            if !state.read(cx).inbox.items(PageId::Replay).is_empty() {
                state.update(cx, |s, cx| s.replay_take_inbox(cx));
            }
            cx.notify();
        })];
        state.update(cx, |s, cx| s.replay_take_inbox(cx));
        let _ = window;
        Self {
            state,
            views: HashMap::new(),
            inspector_open: false,
            inspect_response: false,
            focus: cx.focus_handle(),
            _subscriptions: subscriptions,
        }
    }

    fn active_id(&self, cx: &App) -> Option<String> {
        self.state.read(cx).replay.workspace.active.clone()
    }

    /// Sends the active session.
    pub(crate) fn send_active(&mut self, cx: &mut Context<Self>) {
        if let Some(id) = self.active_id(cx) {
            self.state.update(cx, |s, cx| s.replay_send(&id, cx));
        }
    }

    pub(crate) fn toggle_inspector(&mut self, cx: &mut Context<Self>) {
        self.inspector_open = !self.inspector_open;
        cx.notify();
    }

    fn ensure_view(&mut self, id: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.views.contains_key(id) {
            return;
        }
        let request = cx.new(|cx| {
            MessageEditor::new(format!("replay-request-{id}"), "Request", true, window, cx)
        });
        let response = cx.new(|cx| {
            MessageEditor::new(
                format!("replay-response-{id}"),
                "Response",
                false,
                window,
                cx,
            )
            .empty_text(
                "No response yet",
                "Press Send (⌘↵) to send the request. Every send is kept in the history.",
            )
        });
        let target = cx.new(|cx| TargetBar::new(format!("replay-target-{id}"), window, cx));
        let inspector = cx.new(|cx| {
            InspectorPanel::new(
                format!("replay-inspector-{id}"),
                InspectedMessage::Request,
                true,
                window,
                cx,
            )
        });
        let response_inspector = cx.new(|cx| {
            InspectorPanel::new(
                format!("replay-response-inspector-{id}"),
                InspectedMessage::Response,
                false,
                window,
                cx,
            )
        });
        let raw = request.read(cx).raw_state().clone();
        let subscriptions = vec![
            {
                let (id, inspector) = (id.to_string(), inspector.clone());
                cx.subscribe_in(
                    &raw,
                    window,
                    move |this: &mut Self, raw, event: &InputEvent, window, cx| match event {
                        InputEvent::Change => {
                            let text = raw.read(cx).value().to_string();
                            inspector.update(cx, |i, cx| i.set_text(Some(&text), window, cx));
                            this.state
                                .update(cx, |s, cx| s.replay_set_request(&id, text, cx));
                        }
                        InputEvent::PressEnter {
                            secondary: true, ..
                        } => this.state.update(cx, |s, cx| s.replay_send(&id, cx)),
                        _ => {}
                    },
                )
            },
            {
                let id = id.to_string();
                cx.subscribe(
                    &target,
                    move |this, _, event: &TargetBarEvent, cx| match event {
                        TargetBarEvent::Changed(spec) => {
                            let spec = spec.clone();
                            this.state
                                .update(cx, |s, cx| s.replay_set_target(&id, spec, cx));
                        }
                        TargetBarEvent::Submit => {
                            this.state.update(cx, |s, cx| s.replay_send(&id, cx));
                        }
                    },
                )
            },
            {
                let id = id.to_string();
                cx.subscribe(&inspector, move |this, _, event: &InspectorEvent, cx| {
                    let InspectorEvent::Edited(text) = event;
                    let text = text.clone();
                    this.state
                        .update(cx, |s, cx| s.replay_replace_request(&id, text, cx));
                })
            },
        ];
        self.views.insert(
            id.to_string(),
            SessionView {
                request,
                response,
                target,
                inspector,
                response_inspector,
                revision: None,
                response_key: None,
                highlight_key: None,
                _subscriptions: subscriptions,
            },
        );
    }

    /// Pushes what changed in the state into the active session's widgets.
    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        // Forget widgets of deleted sessions.
        let live: Vec<String> = {
            let replay = &self.state.read(cx).replay;
            self.views
                .keys()
                .filter(|id| replay.session(id).is_some())
                .cloned()
                .collect()
        };
        self.views.retain(|id, _| live.contains(id));
        let Some(id) = self.active_id(cx) else {
            return;
        };
        self.ensure_view(&id, window, cx);
        let state = self.state.read(cx);
        let Some(session) = state.replay.session(&id) else {
            return;
        };
        let revision = state.replay.runtime(&id).map_or(0, |r| r.revision);
        let env_revision = state.environment.revision;
        let shown = state.replay.shown_entry(&id).map(|(ix, e)| {
            let raw = match &e.outcome {
                SendOutcome::Response { raw, .. } => {
                    Some(String::from_utf8_lossy(raw).into_owned())
                }
                SendOutcome::Failed { .. } => None,
            };
            ((ix, e.seq), (response_message(e), raw))
        });
        let request_text = session.request.clone();
        let target = session.target.clone();
        let highlights = (request_text.clone(), env_revision);
        let unknown: Vec<(std::ops::Range<usize>, bool)> = variable_refs(&request_text)
            .into_iter()
            .map(|r| {
                let known =
                    is_dynamic(&r.name) || state.environment.envs.lookup(None, &r.name).is_some();
                (r.range, known)
            })
            .collect();
        let view = self.views.get_mut(&id).expect("view exists");
        if view.revision != Some(revision) {
            view.revision = Some(revision);
            view.request
                .update(cx, |e, cx| e.set_raw_text(&request_text, window, cx));
            view.target
                .update(cx, |t, cx| t.set_target(&target, window, cx));
            view.inspector
                .update(cx, |i, cx| i.set_text(Some(&request_text), window, cx));
        }
        let key = shown.as_ref().map(|(k, _)| *k);
        if view.response_key != key {
            view.response_key = key;
            let (message, raw) = shown.map(|(_, m)| m).unwrap_or_default();
            view.response
                .update(cx, |e, cx| e.set_message(message, window, cx));
            view.response_inspector
                .update(cx, |i, cx| i.set_text(raw.as_deref(), window, cx));
        }
        if view.highlight_key.as_ref() != Some(&highlights) {
            view.highlight_key = Some(highlights);
            let decorations = highlight_decorations(&unknown, cx);
            view.request
                .update(cx, |e, cx| e.set_highlights(decorations, cx));
        }
    }

    // --- rendering ---------------------------------------------------------------

    fn render_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.state.read(cx);
        let replay = &state.replay;
        let open: Vec<(String, String, bool)> = replay
            .workspace
            .open
            .iter()
            .filter_map(|id| {
                replay
                    .session(id)
                    .map(|s| (id.clone(), s.name.clone(), replay.is_sending(id)))
            })
            .collect();
        let selected = replay
            .workspace
            .active
            .as_ref()
            .and_then(|a| open.iter().position(|(id, _, _)| id == a))
            .unwrap_or(0);
        let ids: Vec<String> = open.iter().map(|(id, _, _)| id.clone()).collect();
        let menu_ids = ids.clone();
        let page_state = self.state.clone();
        let theme = cx.theme();
        let muted_fg = theme.muted_foreground;
        h_flex()
            .flex_1()
            .min_w_0()
            .when(!open.is_empty(), |this| {
                this.child(
                    TabBar::new("replay-tabs")
                        .underline()
                        .small()
                        .flex_1()
                        .min_w_0()
                        .selected_index(selected)
                        .children(open.iter().map(|(id, name, sending)| {
                            let id = id.clone();
                            let state = self.state.clone();
                            Tab::new()
                                .label(name.clone())
                                .when(*sending, |tab| {
                                    tab.prefix(
                                        Icon::new(gpui_kit::assets::IconName::LoaderCircle)
                                            .xsmall()
                                            .text_color(muted_fg),
                                    )
                                })
                                .suffix(
                                    Button::new(SharedString::from(format!("close-tab-{id}")))
                                        .ghost()
                                        .xsmall()
                                        .icon(Icon::new(gpui_kit::assets::IconName::X).xsmall())
                                        .tooltip("Close tab (⌘W)")
                                        .on_click(move |_, _, cx| {
                                            state.update(cx, |s, cx| s.replay_close_tab(&id, cx));
                                        }),
                                )
                        }))
                        .on_click(cx.listener(move |this, ix: &usize, _, cx| {
                            if let Some(id) = ids.get(*ix) {
                                let id = id.clone();
                                this.state.update(cx, |s, cx| s.replay_activate(&id, cx));
                            }
                        }))
                        .context_menu(move |ix, menu, _, cx| {
                            let Some(id) = menu_ids.get(ix).cloned() else {
                                return menu;
                            };
                            sessions::session_menu(menu, &page_state, &id, cx)
                        }),
                )
            })
            .child(
                Button::new("new-session")
                    .ghost()
                    .small()
                    .icon(Icon::new(gpui_kit::assets::IconName::Plus))
                    .tooltip("New session (⌘T)")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state.update(cx, |s, cx| {
                            s.replay_new_session(cx);
                        });
                    })),
            )
    }

    fn render_header(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.state.read(cx);
        let open = state.project_open();
        let active = state.replay.workspace.active.clone();
        let env = &state.environment;
        let active_env = env.active_name().map(str::to_string);
        let envs = env.names();
        let page_state = self.state.clone();
        h_flex()
            .flex_shrink_0()
            .h_10()
            .pl_2()
            .pr_3()
            .gap_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(self.render_tabs(cx))
            .child(
                Button::new("env-select")
                    .small()
                    .outline()
                    .icon(Icon::new(gpui_kit::assets::IconName::Variable))
                    .label(
                        active_env
                            .clone()
                            .unwrap_or_else(|| "No environment".into()),
                    )
                    .tooltip("Active environment for {{variables}}")
                    .dropdown_caret(true)
                    .disabled(!open)
                    .dropdown_menu(move |menu, _, _| {
                        env_menu(menu, &page_state, &envs, active_env.as_deref())
                    }),
            )
            .child(
                Button::new("import-curl")
                    .small()
                    .ghost()
                    .icon(Icon::new(gpui_kit::assets::IconName::SquareTerminal))
                    .label("Import cURL")
                    .disabled(!open)
                    .on_click(|_, window, cx| dialogs::open_curl_import(window, cx)),
            )
            .child(
                Button::new("copy-curl")
                    .small()
                    .ghost()
                    .icon(Icon::new(gpui_kit::assets::IconName::Copy))
                    .label("Copy as cURL")
                    .disabled(active.is_none())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(id) = active.clone() {
                            this.state.update(cx, |s, cx| s.replay_copy_curl(&id, cx));
                        }
                    })),
            )
            .child(
                Button::new("toggle-inspector")
                    .small()
                    .ghost()
                    .toggled(self.inspector_open)
                    .icon(Icon::new(if self.inspector_open {
                        gpui_kit::assets::IconName::PanelRightClose
                    } else {
                        gpui_kit::assets::IconName::PanelRightOpen
                    }))
                    .label("Inspector")
                    .tooltip("Show or hide the inspector (⌘I)")
                    .on_click(cx.listener(|this, _, _, cx| this.toggle_inspector(cx))),
            )
    }

    fn render_toolbar(&self, id: &str, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.state.read(cx);
        let replay = &state.replay;
        let session = replay.session(id).expect("active session");
        let settings = session.settings;
        let sending = replay.is_sending(id);
        let history: Vec<HistoryItem> = session.history.iter().map(HistoryItem::of).collect();
        let shown = replay.shown_entry(id).map(|(ix, _)| ix);
        let view = &self.views[id];
        let page_state = self.state.clone();
        let sid = id.to_string();
        let options_on = [
            settings.raw,
            settings.follow_redirects,
            !settings.auto_content_length,
            settings.cookie_jar,
        ]
        .iter()
        .filter(|b| **b)
        .count();
        let len = history.len();
        let at = shown.map_or(0, |i| i + 1);
        h_flex()
            .flex_shrink_0()
            .gap_2()
            .px_3()
            .py_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(view.target.clone())
            .child(
                Button::new("send-options")
                    .small()
                    .outline()
                    .icon(Icon::new(gpui_kit::assets::IconName::Settings2))
                    .label(if options_on > 0 {
                        format!("Options · {options_on}")
                    } else {
                        "Options".into()
                    })
                    .dropdown_caret(true)
                    .dropdown_menu({
                        let (state, sid) = (page_state.clone(), sid.clone());
                        move |menu, _, _| options_menu(menu, &state, &sid, settings)
                    }),
            )
            .child(
                h_flex()
                    .gap_0p5()
                    .child(
                        Button::new("history-prev")
                            .small()
                            .ghost()
                            .icon(Icon::new(gpui_kit::assets::IconName::ChevronLeft))
                            .tooltip("Previous send")
                            .disabled(shown.is_none_or(|i| i == 0))
                            .on_click({
                                let (state, sid) = (page_state.clone(), sid.clone());
                                move |_, _, cx| {
                                    state.update(cx, |s, cx| s.replay_step(&sid, -1, cx))
                                }
                            }),
                    )
                    .child(
                        Button::new("history-menu")
                            .small()
                            .ghost()
                            .icon(Icon::new(gpui_kit::assets::IconName::Clock))
                            .label(if len == 0 {
                                "No sends".to_string()
                            } else {
                                format!("{at} / {len}")
                            })
                            .disabled(len == 0)
                            .dropdown_menu({
                                let (state, sid) = (page_state.clone(), sid.clone());
                                move |menu, _, _| history_menu(menu, &state, &sid, &history, shown)
                            }),
                    )
                    .child(
                        Button::new("history-next")
                            .small()
                            .ghost()
                            .icon(Icon::new(gpui_kit::assets::IconName::ChevronRight))
                            .tooltip("Next send")
                            .disabled(shown.is_none_or(|i| i + 1 >= len))
                            .on_click({
                                let (state, sid) = (page_state.clone(), sid.clone());
                                move |_, _, cx| state.update(cx, |s, cx| s.replay_step(&sid, 1, cx))
                            }),
                    ),
            )
            .child(if sending {
                Button::new("cancel-send")
                    .small()
                    .danger()
                    .icon(Icon::new(gpui_kit::assets::IconName::CircleStop))
                    .label("Cancel")
                    .on_click({
                        let (state, sid) = (page_state.clone(), sid.clone());
                        move |_, _, cx| state.update(cx, |s, cx| s.replay_cancel(&sid, cx))
                    })
            } else {
                Button::new("send")
                    .small()
                    .primary()
                    .icon(Icon::new(gpui_kit::assets::IconName::Send))
                    .label("Send")
                    .tooltip("Send the request (⌘↵)")
                    .on_click(cx.listener(|this, _, _, cx| this.send_active(cx)))
            })
    }

    fn render_notice(&self, id: &str, cx: &mut Context<Self>) -> Option<AnyElement> {
        let state = self.state.read(cx);
        let notice = state.replay.runtime(id)?.notice.clone()?;
        let (kind, text, open_env) = match notice {
            SessionNotice::UnknownVariables(names) => {
                let list = names
                    .iter()
                    .map(|n| format!("{{{{{n}}}}}"))
                    .collect::<Vec<_>>()
                    .join(", ");
                let env = state
                    .environment
                    .active_name()
                    .map_or("no environment is active".to_string(), |e| {
                        format!("the active environment is “{e}”")
                    });
                (
                    MessageKind::Error,
                    format!(
                        "Not sent: unknown variable{} {list} ({env}). Define {} on the Environment page.",
                        if names.len() == 1 { "" } else { "s" },
                        if names.len() == 1 { "it" } else { "them" },
                    ),
                    true,
                )
            }
            SessionNotice::Invalid(message) => {
                (MessageKind::Error, format!("Not sent: {message}"), false)
            }
            SessionNotice::Cancelled => (
                MessageKind::Info,
                "Send cancelled. The engine may still record the exchange in HTTP History.".into(),
                false,
            ),
        };
        let sid = id.to_string();
        Some(
            h_flex()
                .flex_shrink_0()
                .gap_2()
                .px_3()
                .py_1p5()
                .border_b_1()
                .border_color(cx.theme().border)
                .child(div().flex_1().child(inline_message(kind, text, cx)))
                .when(open_env, |this| {
                    this.child(
                        Button::new("open-environment")
                            .small()
                            .outline()
                            .icon(Icon::new(gpui_kit::assets::IconName::Variable))
                            .label("Environment")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state
                                    .update(cx, |s, cx| s.navigate(PageId::Environment, cx));
                            })),
                    )
                })
                .child(
                    Button::new("dismiss-notice")
                        .small()
                        .ghost()
                        .icon(Icon::new(gpui_kit::assets::IconName::X))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.state
                                .update(cx, |s, cx| s.replay_dismiss_notice(&sid, cx));
                        })),
                )
                .into_any_element(),
        )
    }

    fn render_response(&self, id: &str, cx: &mut Context<Self>) -> AnyElement {
        let state = self.state.read(cx);
        let replay = &state.replay;
        let sending = replay
            .runtime(id)
            .and_then(|r| r.sending.as_ref())
            .map(|s| s.started);
        let shown = replay.shown_entry(id).map(|(ix, e)| (ix, e.clone()));
        let theme = cx.theme();
        let (border, muted_fg, fg) = (theme.border, theme.muted_foreground, theme.foreground);
        let view = &self.views[id];
        let status_bar = |content: AnyElement| {
            h_flex()
                .flex_shrink_0()
                .h_8()
                .px_3()
                .gap_3()
                .border_b_1()
                .border_color(border)
                .text_xs()
                .text_color(muted_fg)
                .child(content)
        };
        let strip = match (&sending, &shown) {
            (Some(_), _) => Some(
                h_flex()
                    .gap_2()
                    .child(
                        Icon::new(gpui_kit::assets::IconName::LoaderCircle)
                            .xsmall()
                            .text_color(muted_fg),
                    )
                    .child("Sending…")
                    .into_any_element(),
            ),
            (None, Some((_, entry))) => Some(self.render_entry_strip(entry, cx).into_any_element()),
            (None, None) => None,
        };
        let failed = shown.as_ref().and_then(|(_, e)| match &e.outcome {
            SendOutcome::Failed { kind, message, .. } => {
                Some((kind.title(), failure_text(*kind, message)))
            }
            SendOutcome::Response { .. } => None,
        });
        let body = match failed {
            Some((title, message)) if sending.is_none() => v_flex()
                .size_full()
                .child(
                    empty_state(
                        gpui_kit::assets::IconName::TriangleAlert,
                        title,
                        message,
                        cx,
                    )
                    .text_color(fg),
                )
                .into_any_element(),
            _ => view.response.clone().into_any_element(),
        };
        v_flex()
            .size_full()
            .min_h_0()
            .when_some(strip, |this, strip| this.child(status_bar(strip)))
            .child(div().flex_1().min_h_0().child(body))
            .into_any_element()
    }

    fn render_entry_strip(&self, entry: &SendEntry, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (muted_fg, fg, danger) = (theme.muted_foreground, theme.foreground, theme.danger);
        let mono = theme.mono_font_family.clone();
        let exchange = entry.outcome.exchange_id();
        let elapsed = format_elapsed(entry.outcome.elapsed_ms());
        let mut row = h_flex().flex_1().min_w_0().gap_3();
        match &entry.outcome {
            SendOutcome::Response { raw, total, .. } => {
                let parsed = ParsedResponse::parse(raw).ok();
                let status = parsed.as_ref().map(|r| r.status);
                let reason = parsed
                    .as_ref()
                    .map(|r| r.reason.clone())
                    .unwrap_or_default();
                let body = parsed.as_ref().map_or(*total, |r| r.body.len() as u64);
                row = row
                    .child(status_tag(status))
                    .child(div().text_color(fg).child(reason))
                    .child(div().child(format_bytes(body)))
                    .child(div().child(elapsed));
            }
            SendOutcome::Failed { kind, .. } => {
                row = row
                    .child(
                        h_flex()
                            .gap_1()
                            .text_color(danger)
                            .child(Icon::new(gpui_kit::assets::IconName::TriangleAlert).xsmall())
                            .child(kind.title()),
                    )
                    .child(div().child(elapsed));
            }
        }
        if !entry.redirects.is_empty() {
            // After redirects the final URL is worth showing.
            let n = entry.redirects.len();
            row = row
                .child(
                    div()
                        .flex_shrink_0()
                        .text_color(text_color(ColorName::Sky, cx))
                        .child(format!("{n} redirect{}", if n == 1 { "" } else { "s" })),
                )
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_family(mono)
                        .child(entry.url.clone()),
                );
        } else {
            row = row.child(div().flex_1());
        }
        row = row.child(div().flex_shrink_0().child(format_time(entry.at_ms)));
        row.when_some(exchange, |this, exchange| {
            this.child(
                Button::new("reveal-exchange")
                    .xsmall()
                    .ghost()
                    .icon(Icon::new(gpui_kit::assets::IconName::ExternalLink).xsmall())
                    .label(format!("Exchange {exchange}"))
                    .tooltip("Show the recorded exchange in HTTP History")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.state
                            .update(cx, |s, cx| s.replay_reveal_exchange(exchange, cx));
                    })),
            )
        })
        .text_color(muted_fg)
    }

    fn render_session(&self, id: &str, cx: &mut Context<Self>) -> AnyElement {
        let border = cx.theme().border;
        let view = &self.views[id];
        let toolbar = self.render_toolbar(id, cx).into_any_element();
        let notice = self.render_notice(id, cx);
        let response = self.render_response(id, cx);
        let editors = h_resizable(if self.inspector_open {
            "replay-split-inspector"
        } else {
            "replay-split"
        })
        .child(resizable_panel().child(view.request.clone()))
        .child(
            resizable_panel().child(
                div()
                    .size_full()
                    .border_l_1()
                    .border_color(border)
                    .child(response),
            ),
        )
        .when(self.inspector_open, |this| {
            this.child(
                resizable_panel().size(px(320.)).child(
                    v_flex()
                        .size_full()
                        .border_l_1()
                        .border_color(border)
                        .child(
                            h_flex()
                                .flex_shrink_0()
                                .h_10()
                                .px_3()
                                .gap_2()
                                .border_b_1()
                                .border_color(border)
                                .child(
                                    div()
                                        .flex_1()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(cx.theme().muted_foreground)
                                        .child("INSPECTOR"),
                                )
                                .child(
                                    TabBar::new("inspector-target")
                                        .segmented()
                                        .xsmall()
                                        .selected_index(usize::from(self.inspect_response))
                                        .child(Tab::new().label("Request"))
                                        .child(Tab::new().label("Response"))
                                        .on_click(cx.listener(|this, ix: &usize, _, cx| {
                                            this.inspect_response = *ix == 1;
                                            cx.notify();
                                        })),
                                )
                                .child(
                                    Button::new("close-inspector")
                                        .xsmall()
                                        .ghost()
                                        .icon(Icon::new(gpui_kit::assets::IconName::X))
                                        .on_click(
                                            cx.listener(|this, _, _, cx| this.toggle_inspector(cx)),
                                        ),
                                ),
                        )
                        .child(div().flex_1().min_h_0().child(if self.inspect_response {
                            view.response_inspector.clone()
                        } else {
                            view.inspector.clone()
                        })),
                ),
            )
        });
        v_flex()
            .size_full()
            .min_w_0()
            .child(toolbar)
            .children(notice)
            .child(div().flex_1().min_h_0().child(editors))
            .into_any_element()
    }

    fn render_empty(&self, cx: &mut Context<Self>) -> AnyElement {
        let state = self.state.read(cx);
        if !state.project_open() {
            return empty_state(
                gpui_kit::assets::IconName::Repeat,
                "No project open",
                "Open or create a project to keep replay sessions. Sessions and their send history are saved in the project.",
                cx,
            )
            .into_any_element();
        }
        empty_state(
            gpui_kit::assets::IconName::Repeat,
            "No session open",
            "Send a request here from HTTP History (right-click → Send to Replay), import a curl command, or start from a blank request.",
            cx,
        )
        .child(
            h_flex()
                .gap_2()
                .pt_2()
                .child(
                    Button::new("empty-new-session")
                        .primary()
                        .small()
                        .icon(Icon::new(gpui_kit::assets::IconName::Plus))
                        .label("New session")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.update(cx, |s, cx| {
                                s.replay_new_session(cx);
                            });
                        })),
                )
                .child(
                    Button::new("empty-import-curl")
                        .outline()
                        .small()
                        .icon(Icon::new(gpui_kit::assets::IconName::SquareTerminal))
                        .label("Import cURL")
                        .on_click(|_, window, cx| dialogs::open_curl_import(window, cx)),
                ),
        )
        .into_any_element()
    }
}

/// Entry of the history dropdown.
#[derive(Clone)]
struct HistoryItem {
    label: String,
}

impl HistoryItem {
    fn of(entry: &SendEntry) -> Self {
        let summary = match &entry.outcome {
            SendOutcome::Response { raw, total, .. } => {
                let parsed = ParsedResponse::parse(raw).ok();
                format!(
                    "{}  ·  {}",
                    parsed
                        .as_ref()
                        .map_or_else(|| "?".to_string(), |r| r.status.to_string()),
                    format_bytes(parsed.map_or(*total, |r| r.body.len() as u64)),
                )
            }
            SendOutcome::Failed { kind, .. } => kind.title().to_string(),
        };
        let exchange = entry
            .outcome
            .exchange_id()
            .map_or_else(String::new, |id| format!("  ·  exchange {id}"));
        Self {
            label: format!(
                "#{}  {}  ·  {}  ·  {}{exchange}",
                entry.seq,
                format_time(entry.at_ms),
                summary,
                format_elapsed(entry.outcome.elapsed_ms()),
            ),
        }
    }
}

fn history_menu(
    menu: gpui_kit::component::menu::PopupMenu,
    state: &Entity<AppState>,
    id: &str,
    history: &[HistoryItem],
    shown: Option<usize>,
) -> gpui_kit::component::menu::PopupMenu {
    let mut menu = menu.min_w(px(360.)).max_h(px(420.)).scrollable(true);
    for (ix, item) in history.iter().enumerate().rev() {
        let (state, id) = (state.clone(), id.to_string());
        menu = menu.item(
            PopupMenuItem::new(item.label.clone())
                .checked(shown == Some(ix))
                .on_click(move |_, _, cx| {
                    state.update(cx, |s, cx| s.replay_show_entry(&id, ix, cx))
                }),
        );
    }
    menu
}

fn options_menu(
    menu: gpui_kit::component::menu::PopupMenu,
    state: &Entity<AppState>,
    id: &str,
    settings: SendSettings,
) -> gpui_kit::component::menu::PopupMenu {
    let toggle = |label: &'static str, on: bool, f: fn(&mut SendSettings)| {
        let (state, id) = (state.clone(), id.to_string());
        PopupMenuItem::new(label)
            .checked(on)
            .on_click(move |_, _, cx| {
                let mut next = settings;
                f(&mut next);
                state.update(cx, |s, cx| s.replay_set_settings(&id, next, cx));
            })
    };
    menu.min_w(px(260.))
        .item(toggle(
            "Raw: send bytes exactly as written",
            settings.raw,
            |s| s.raw = !s.raw,
        ))
        .item(toggle(
            "Update Content-Length",
            settings.auto_content_length && !settings.raw,
            |s| s.auto_content_length = !s.auto_content_length,
        ))
        .item(toggle("Follow redirects", settings.follow_redirects, |s| {
            s.follow_redirects = !s.follow_redirects
        }))
        .item(toggle("Use cookie jar", settings.cookie_jar, |s| {
            s.cookie_jar = !s.cookie_jar
        }))
}

fn env_menu(
    menu: gpui_kit::component::menu::PopupMenu,
    state: &Entity<AppState>,
    envs: &[String],
    active: Option<&str>,
) -> gpui_kit::component::menu::PopupMenu {
    let mut menu = menu.min_w(px(220.));
    {
        let state = state.clone();
        menu = menu.item(
            PopupMenuItem::new("No environment")
                .checked(active.is_none())
                .on_click(move |_, _, cx| state.update(cx, |s, cx| s.env_set_active(None, cx))),
        );
    }
    for name in envs {
        let (state, name2) = (state.clone(), name.clone());
        menu = menu.item(
            PopupMenuItem::new(name.clone())
                .checked(active == Some(name.as_str()))
                .on_click(move |_, _, cx| {
                    state.update(cx, |s, cx| s.env_set_active(Some(&name2), cx))
                }),
        );
    }
    let state = state.clone();
    menu.separator().item(
        PopupMenuItem::new("Manage environments…")
            .icon(Icon::new(gpui_kit::assets::IconName::Variable))
            .on_click(move |_, _, cx| {
                state.update(cx, |s, cx| s.navigate(PageId::Environment, cx))
            }),
    )
}

fn format_elapsed(ms: u64) -> String {
    if ms == 0 {
        "<1 ms".into()
    } else if ms < 1000 {
        format!("{ms} ms")
    } else {
        format!("{:.2} s", ms as f64 / 1000.0)
    }
}

/// A failure's message, capitalized, with a hint at what to check.
fn failure_text(kind: crate::state::replay::FailureKind, message: &str) -> String {
    use crate::state::replay::FailureKind;
    let mut chars = message.trim().chars();
    let message = match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()),
        None => String::new(),
    };
    let message = if message.ends_with('.') {
        message
    } else {
        format!("{message}.")
    };
    let hint = match kind {
        FailureKind::Connect => {
            " Check the host and port, DNS overrides and the upstream proxy in Proxy settings."
        }
        FailureKind::Tls => " Check the scheme, the SNI override and client certificates.",
        FailureKind::Timeout => {
            " The server may be slow or waiting for more request bytes (check Content-Length)."
        }
        _ => "",
    };
    format!("{message}{hint}")
}

/// The response of a send as an editor message (`None` for failures).
fn response_message(entry: &SendEntry) -> Option<HttpMessage> {
    let SendOutcome::Response { raw, total, .. } = &entry.outcome else {
        return None;
    };
    let kept = raw.len() as u64;
    let mut message = match ParsedResponse::parse(raw) {
        Ok(r) => HttpMessage {
            start_line: format!("{} {} {}", r.version, r.status, r.reason)
                .trim_end()
                .to_string(),
            headers: r.headers.0.clone(),
            body: if r.body.is_empty() {
                MessageBody::None
            } else {
                MessageBody::Bytes {
                    total: r.body.len() as u64,
                    bytes: std::sync::Arc::new(r.body),
                }
            },
            note: None,
        },
        Err(_) => HttpMessage {
            start_line: String::from_utf8_lossy(raw.split(|b| *b == b'\n').next().unwrap_or(b""))
                .trim_end()
                .to_string(),
            headers: Vec::new(),
            body: MessageBody::Bytes {
                total: kept,
                bytes: std::sync::Arc::new(raw.clone()),
            },
            note: Some("unparseable response".into()),
        },
    };
    if kept < *total {
        message.note = Some(format!(
            "kept the first {} of {}",
            format_bytes(kept),
            format_bytes(*total)
        ));
    }
    Some(message)
}

fn highlight_decorations(refs: &[(std::ops::Range<usize>, bool)], cx: &App) -> Vec<TextDecoration> {
    let theme = cx.theme();
    let known = text_color(ColorName::Sky, cx);
    refs.iter()
        .map(|(range, ok)| {
            let style = if *ok {
                HighlightStyle {
                    color: Some(known),
                    background_color: Some(known.opacity(0.12)),
                    ..Default::default()
                }
            } else {
                HighlightStyle {
                    color: Some(theme.danger),
                    background_color: Some(theme.danger.opacity(0.16)),
                    underline: Some(UnderlineStyle {
                        thickness: px(1.),
                        color: Some(theme.danger),
                        wavy: true,
                    }),
                    ..Default::default()
                }
            };
            TextDecoration::new(range.clone(), style)
        })
        .collect()
}

impl Render for ReplayPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync(window, cx);
        let active = self.active_id(cx);
        let header = self.render_header(cx).into_any_element();
        let error = self.state.read(cx).replay.error.clone();
        let list = sessions::render_list(&self.state, cx);
        let content = match active {
            Some(id) if self.views.contains_key(&id) => self.render_session(&id, cx),
            _ => self.render_empty(cx),
        };
        h_flex()
            .id("replay-page")
            .key_context("ReplayPage")
            .track_focus(&self.focus)
            .size_full()
            .bg(cx.theme().background)
            .on_action(cx.listener(|this, _: &SendRequest, _, cx| this.send_active(cx)))
            .on_action(cx.listener(|this, _: &NewSession, _, cx| {
                this.state.update(cx, |s, cx| {
                    s.replay_new_session(cx);
                });
            }))
            .on_action(cx.listener(|this, _: &CloseSession, _, cx| {
                if let Some(id) = this.active_id(cx) {
                    this.state.update(cx, |s, cx| s.replay_close_tab(&id, cx));
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleInspector, _, cx| this.toggle_inspector(cx)))
            .on_action(
                cx.listener(|_, _: &ImportCurl, window, cx| dialogs::open_curl_import(window, cx)),
            )
            .child(list)
            .child(
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(header)
                    .when_some(error, |this, error| {
                        this.child(div().px_3().py_1().child(inline_message(
                            MessageKind::Warning,
                            error,
                            cx,
                        )))
                    })
                    .child(div().flex_1().min_h_0().child(content)),
            )
    }
}
