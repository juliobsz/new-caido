//! Listener rows: status, start/stop, add/edit/remove.

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::Input;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme, ColorName, Disableable, Icon, Sizable, StyledExt, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::ProxyPage;
use crate::state::capture::RowRun;
use crate::state::proxy_settings::{DEFAULT_BIND, ListenerDraft};
use crate::widgets::{MessageKind, field_label, inline_message, section};

impl ProxyPage {
    pub(crate) fn open_listener_form(
        &mut self,
        row: Option<ListenerDraft>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (bind, port) = match &row {
            Some(row) => (row.bind.clone(), row.invisible_tls_port.clone()),
            None => (self.suggest_bind(cx), "443".to_string()),
        };
        self.l_bind
            .update(cx, |input, cx| input.set_value(bind, window, cx));
        self.l_tls_port
            .update(cx, |input, cx| input.set_value(port, window, cx));
        self.l_form.allow_remote = row.as_ref().is_some_and(|r| r.allow_remote);
        self.l_form.invisible = row.as_ref().is_some_and(|r| r.invisible);
        self.l_form.auto_start = row.as_ref().is_some_and(|r| r.auto_start);
        self.l_form.editing = row.map(|r| r.key);
        self.l_form.error = None;
        self.l_form.open = true;
        cx.notify();
    }

    /// Next free loopback port after the existing rows.
    fn suggest_bind(&self, cx: &App) -> String {
        let rows = &self.state.read(cx).proxy.draft.listeners;
        let mut port = 8080u16;
        while rows.iter().any(|r| r.bind == format!("127.0.0.1:{port}")) && port < u16::MAX {
            port += 1;
        }
        if rows.is_empty() {
            DEFAULT_BIND.to_string()
        } else {
            format!("127.0.0.1:{port}")
        }
    }

    pub(super) fn submit_listener(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        if !self.l_form.open {
            return;
        }
        let key = match self.l_form.editing {
            Some(key) => key,
            None => self.state.update(cx, |s, _| s.proxy.next_key()),
        };
        let row = ListenerDraft {
            key,
            bind: self.l_bind.read(cx).value().trim().to_string(),
            allow_remote: self.l_form.allow_remote,
            invisible: self.l_form.invisible,
            invisible_tls_port: self.l_tls_port.read(cx).value().trim().to_string(),
            auto_start: self.l_form.auto_start,
        };
        let state = self.state.read(cx);
        let index = state
            .proxy
            .draft
            .listeners
            .iter()
            .position(|r| r.key == key)
            .unwrap_or(state.proxy.draft.listeners.len());
        if let Err(errors) = row.spec(index) {
            self.l_form.error = Some(
                errors
                    .into_iter()
                    .map(|(_, m)| m)
                    .collect::<Vec<_>>()
                    .join("; "),
            );
            cx.notify();
            return;
        }
        let duplicate = state
            .proxy
            .draft
            .listeners
            .iter()
            .any(|r| r.key != key && r.bind == row.bind && !row.bind.ends_with(":0"));
        if duplicate {
            self.l_form.error = Some(format!("{} is used by another listener", row.bind));
            cx.notify();
            return;
        }
        self.state.update(cx, |s, cx| {
            s.edit_proxy_draft(cx, |d| {
                match d.listeners.iter_mut().find(|r| r.key == key) {
                    Some(existing) => *existing = row,
                    None => d.listeners.push(row),
                }
            });
            s.proxy.errors.retain(|k, _| !k.starts_with("listeners["));
        });
        self.l_form.open = false;
        self.l_form.editing = None;
        cx.notify();
    }

    fn remove_listener(&mut self, key: u64, cx: &mut Context<Self>) {
        self.state.update(cx, |s, cx| {
            s.edit_proxy_draft(cx, |d| d.listeners.retain(|r| r.key != key));
            s.proxy.errors.retain(|k, _| !k.starts_with("listeners["));
            s.listeners.errors.remove(&key);
        });
        if self.l_form.editing == Some(key) {
            self.l_form.open = false;
            self.l_form.editing = None;
        }
    }

    fn render_listener_row(
        &self,
        index: usize,
        row: &ListenerDraft,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let state = self.state.read(cx);
        let run = state.row_run(row.key);
        let error = state
            .listeners
            .errors
            .get(&row.key)
            .cloned()
            .or_else(|| state.proxy.error(&format!("listeners[{index}]")));
        let theme = cx.theme();
        let (dot, status) = match run {
            RowRun::Stopped => (theme.muted_foreground, "Stopped".to_string()),
            RowRun::Starting => (theme.warning, "Starting…".to_string()),
            RowRun::Running(addr) => (theme.success, format!("Listening on {addr}")),
            RowRun::Stopping => (theme.warning, "Stopping…".to_string()),
            RowRun::Failed => (theme.danger, "Failed".to_string()),
        };
        let busy = matches!(run, RowRun::Starting | RowRun::Stopping);
        let active = run.is_active();
        let key = row.key;
        let edit_row = row.clone();
        let mono = theme.mono_font_family.clone();
        let editing = self.l_form.open && self.l_form.editing == Some(key);
        v_flex()
            .id(("listener-row", key))
            .w_full()
            .gap_1()
            .px_3()
            .py_2()
            .rounded_md()
            .border_1()
            .border_color(if editing { theme.ring } else { theme.border })
            .bg(if active {
                theme.success.opacity(0.06)
            } else {
                theme.background
            })
            .child(
                h_flex()
                    .w_full()
                    .gap_3()
                    .child(div().size(px(8.)).rounded_full().bg(dot))
                    .child(
                        div()
                            .w(px(190.))
                            .font_family(mono)
                            .text_sm()
                            .text_color(theme.foreground)
                            .truncate()
                            .child(row.bind.clone()),
                    )
                    .child(
                        h_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_1()
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .mr_1()
                                    .child(status),
                            )
                            .when(row.allow_remote, |this| {
                                this.child(Tag::color(ColorName::Amber).small().child("Remote"))
                            })
                            .when(row.invisible, |this| {
                                this.child(
                                    Tag::color(ColorName::Violet).small().child(format!(
                                        "Invisible · TLS {}",
                                        row.invisible_tls_port
                                    )),
                                )
                            })
                            .when(row.auto_start, |this| {
                                this.child(Tag::secondary().small().child("Auto-start"))
                            }),
                    )
                    .child(
                        Button::new(("listener-toggle", key))
                            .small()
                            .when(active, |b| b.danger())
                            .when(!active, |b| b.primary())
                            .icon(Icon::new(if active {
                                IconName::CircleStop
                            } else {
                                IconName::Play
                            }))
                            .label(if active { "Stop" } else { "Start" })
                            .loading(busy)
                            .disabled(busy)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.state.update(cx, |s, cx| {
                                    if s.row_run(key).is_active() {
                                        s.stop_listener(key, cx);
                                    } else {
                                        s.start_listener(key, cx);
                                    }
                                });
                            })),
                    )
                    .child(
                        Button::new(("listener-edit", key))
                            .ghost()
                            .small()
                            .icon(Icon::new(IconName::Pencil))
                            .tooltip("Edit listener")
                            .disabled(active)
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_listener_form(Some(edit_row.clone()), window, cx);
                            })),
                    )
                    .child(
                        Button::new(("listener-remove", key))
                            .ghost()
                            .small()
                            .icon(Icon::new(IconName::Trash))
                            .tooltip("Remove listener")
                            .disabled(active)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.remove_listener(key, cx);
                            })),
                    ),
            )
            .when_some(error, |this, error| {
                this.child(inline_message(MessageKind::Error, error, cx))
            })
            .into_any_element()
    }

    fn render_listener_form(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let form = &self.l_form;
        let adding = form.editing.is_none();
        v_flex()
            .w_full()
            .gap_3()
            .p_3()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .bg(theme.secondary)
            .child(
                div()
                    .text_xs()
                    .font_semibold()
                    .text_color(theme.foreground)
                    .child(if adding { "New listener" } else { "Edit listener" }),
            )
            .child(
                h_flex()
                    .gap_3()
                    .items_end()
                    .child(
                        v_flex()
                            .gap_1()
                            .w(px(240.))
                            .child(field_label("Bind address", cx))
                            .child(Input::new(&self.l_bind).small()),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .w(px(120.))
                            .child(field_label("Invisible TLS port", cx))
                            .child(
                                Input::new(&self.l_tls_port)
                                    .small()
                                    .disabled(!form.invisible),
                            ),
                    )
                    .child(div().flex_1())
                    .child(
                        Button::new("listener-form-cancel")
                            .ghost()
                            .small()
                            .label("Cancel")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.l_form.open = false;
                                this.l_form.editing = None;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("listener-form-submit")
                            .primary()
                            .small()
                            .label(if adding { "Add listener" } else { "Update" })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.submit_listener(window, cx)
                            })),
                    ),
            )
            .child(
                h_flex()
                    .gap_5()
                    .child(
                        Checkbox::new("listener-allow-remote")
                            .label("Allow remote clients")
                            .checked(form.allow_remote)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.l_form.allow_remote = *checked;
                                cx.notify();
                            })),
                    )
                    .child(
                        Checkbox::new("listener-invisible")
                            .label("Invisible mode (non-proxy-aware clients)")
                            .checked(form.invisible)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.l_form.invisible = *checked;
                                cx.notify();
                            })),
                    )
                    .child(
                        Checkbox::new("listener-auto-start")
                            .label("Start with the project")
                            .checked(form.auto_start)
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                this.l_form.auto_start = *checked;
                                cx.notify();
                            })),
                    ),
            )
            .when(form.allow_remote, |this| {
                this.child(inline_message(
                    MessageKind::Warning,
                    "Any host that can reach this address can use the proxy and read what it captures. Bind to a trusted interface only.",
                    cx,
                ))
            })
            .when_some(form.error.clone(), |this, error| {
                this.child(inline_message(MessageKind::Error, error, cx))
            })
    }

    pub(super) fn render_listeners(&self, _: &mut Window, cx: &mut Context<Self>) -> Div {
        let state = self.state.read(cx);
        let open = state.project_open();
        let rows = state.proxy.draft.listeners.clone();
        let others = state.other_listeners();
        let active = state.any_listener_active();
        let busy = state.listeners_transitioning();
        let core_error = state.snapshot().listener_error.clone();
        let count = state.running_listener_count();
        let theme = cx.theme();
        let summary = if count == 0 {
            "No listener running".to_string()
        } else {
            format!(
                "{count} listener{} running",
                if count == 1 { "" } else { "s" }
            )
        };
        let mut card = section(
            "Listeners",
            Some("HTTP proxies browsers and clients connect to. Several can run at once; each stores what it captures in this project.".into()),
            cx,
        )
        .child(
            h_flex()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(summary),
                )
                .child(
                    Button::new("listener-add")
                        .outline()
                        .small()
                        .icon(Icon::new(IconName::Plus))
                        .label("Add listener")
                        .disabled(!open)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_listener_form(None, window, cx)
                        })),
                )
                .child(
                    Button::new("listener-toggle-all")
                        .small()
                        .when(active, |b| b.danger())
                        .when(!active, |b| b.primary())
                        .icon(Icon::new(if active {
                            IconName::CircleStop
                        } else {
                            IconName::Play
                        }))
                        .label(if active { "Stop all" } else { "Start all" })
                        .loading(busy)
                        .disabled(!open || busy || (rows.is_empty() && !active))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.update(cx, |s, cx| s.toggle_capture(cx));
                        })),
                ),
        );
        if !open {
            return card.child(inline_message(
                MessageKind::Info,
                "Open a project first: captured traffic is stored in the open project.",
                cx,
            ));
        }
        let mut list = v_flex().w_full().gap_2();
        for (index, row) in rows.iter().enumerate() {
            list = list.child(self.render_listener_row(index, row, cx));
        }
        if rows.is_empty() {
            list = list.child(inline_message(
                MessageKind::Info,
                "No listeners. Add one to start capturing.",
                cx,
            ));
        }
        for info in others {
            let id = info.listener_id;
            let theme = cx.theme();
            list = list.child(
                h_flex()
                    .w_full()
                    .gap_3()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border)
                    .child(div().size(px(8.)).rounded_full().bg(theme.success))
                    .child(
                        div()
                            .flex_1()
                            .text_sm()
                            .font_family(theme.mono_font_family.clone())
                            .child(format!("{} (not in settings)", info.bind_addr)),
                    )
                    .child(
                        Button::new(("other-listener-stop", id))
                            .danger()
                            .small()
                            .icon(Icon::new(IconName::CircleStop))
                            .label("Stop")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.stop_other_listener(id, cx));
                            })),
                    ),
            );
        }
        card = card.child(list);
        if self.l_form.open {
            card = card.child(self.render_listener_form(cx));
        }
        card.when_some(core_error, |this, error| {
            this.child(inline_message(MessageKind::Error, error, cx))
        })
    }
}
