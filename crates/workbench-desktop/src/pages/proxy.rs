//! Proxy: listeners, TLS interception, upstream proxy, DNS overrides,
//! client certificates, a local origin override and the project CA.
//!
//! Everything except the CA is bound to the project's `ProxySettings`
//! draft in `AppState::proxy`; Save persists it through the engine and
//! Revert discards it. Listeners start and stop right away (with the row as
//! currently typed), so a listener can be tried before saving.

mod ca;
mod listeners;
mod network;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{InputEvent, InputState, TextareaState};
use gpui_kit::component::{ActiveTheme, Disableable, Icon, Sizable, StyledExt, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::PageId;
use crate::state::AppState;
use crate::state::proxy_settings::{DEFAULT_BIND, SettingsDraft};
use crate::widgets::{MessageKind, inline_message, page_header};

/// Writes one text field into the settings draft.
type DraftSetter = fn(&mut SettingsDraft, String);

pub fn build(_: PageId, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| ProxyPage::new(window, cx)).into()
}

/// The listener add/edit form.
pub(crate) struct ListenerForm {
    pub(crate) open: bool,
    /// Row being edited; `None` adds a row.
    pub(crate) editing: Option<u64>,
    pub(crate) allow_remote: bool,
    pub(crate) invisible: bool,
    pub(crate) auto_start: bool,
    pub(crate) error: Option<String>,
}

/// A PEM file picked for a client certificate.
#[derive(Clone)]
pub(crate) struct PickedPem {
    pub(crate) name: String,
    pub(crate) pem: String,
}

pub struct ProxyPage {
    state: Entity<AppState>,
    // Listener form.
    pub(crate) l_bind: Entity<InputState>,
    l_tls_port: Entity<InputState>,
    pub(crate) l_form: ListenerForm,
    // TLS.
    pt_input: Entity<InputState>,
    pt_error: Option<String>,
    extra_roots: Entity<TextareaState>,
    // Upstream proxy.
    up_host: Entity<InputState>,
    up_port: Entity<InputState>,
    up_user: Entity<InputState>,
    up_pass: Entity<InputState>,
    up_bypass: Entity<InputState>,
    // DNS overrides.
    dns_host: Entity<InputState>,
    dns_addr: Entity<InputState>,
    dns_error: Option<String>,
    // Client certificates.
    cc_host: Entity<InputState>,
    cc_cert: Option<PickedPem>,
    cc_key: Option<PickedPem>,
    cc_error: Option<String>,
    // Local origin override.
    host: Entity<InputState>,
    upstream: Entity<InputState>,
    roots: Entity<InputState>,
    /// Draft revision last pushed into the bound inputs.
    seen_revision: u64,
    _subscriptions: Vec<Subscription>,
}

fn text_input(
    window: &mut Window,
    cx: &mut Context<ProxyPage>,
    placeholder: &'static str,
    value: String,
) -> Entity<InputState> {
    cx.new(|cx| {
        InputState::new(window, cx)
            .placeholder(placeholder)
            .default_value(value)
    })
}

impl ProxyPage {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        let (draft, revision, form) = {
            let s = state.read(cx);
            (
                s.proxy.draft.clone(),
                s.proxy.revision,
                s.inspect_form.clone(),
            )
        };
        let l_bind = text_input(window, cx, DEFAULT_BIND, DEFAULT_BIND.into());
        let l_tls_port = text_input(window, cx, "443", "443".into());
        let pt_input = text_input(
            window,
            cx,
            "bank.example.com or *.example.com",
            String::new(),
        );
        let extra_roots = cx.new(|cx| {
            TextareaState::new(window, cx)
                .rows(4)
                .placeholder("-----BEGIN CERTIFICATE-----\n…\n-----END CERTIFICATE-----")
                .default_value(draft.extra_roots_pem.clone())
        });
        let up_host = text_input(window, cx, "proxy.example.com", draft.upstream_host.clone());
        let up_port = text_input(window, cx, "3128", draft.upstream_port.clone());
        let up_user = text_input(window, cx, "optional", draft.upstream_username.clone());
        let up_pass = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("optional")
                .masked(true)
                .default_value(draft.upstream_password.clone())
        });
        let up_bypass = text_input(
            window,
            cx,
            "localhost, *.internal.example",
            draft.upstream_bypass.clone(),
        );
        let dns_host = text_input(window, cx, "api.example.com", String::new());
        let dns_addr = text_input(window, cx, "127.0.0.1", String::new());
        let cc_host = text_input(window, cx, "mtls.example.com", String::new());
        let host = text_input(
            window,
            cx,
            crate::state::inspect::HOST_PLACEHOLDER,
            form.host,
        );
        let upstream = text_input(
            window,
            cx,
            crate::state::inspect::UPSTREAM_PLACEHOLDER,
            form.upstream,
        );
        let roots = text_input(
            window,
            cx,
            crate::state::inspect::ROOTS_PLACEHOLDER,
            form.roots,
        );

        let mut subscriptions = vec![cx.observe(&state, |_, _, cx| cx.notify())];
        // Draft-bound text fields.
        let bound: [(&Entity<InputState>, DraftSetter); 5] = [
            (&up_host, |d, v| d.upstream_host = v),
            (&up_port, |d, v| d.upstream_port = v),
            (&up_user, |d, v| d.upstream_username = v),
            (&up_pass, |d, v| d.upstream_password = v),
            (&up_bypass, |d, v| d.upstream_bypass = v),
        ];
        for (input, set) in bound {
            subscriptions.push(
                cx.subscribe(input, move |this, input, event: &InputEvent, cx| {
                    if let InputEvent::Change = event {
                        let value = input.read(cx).value().to_string();
                        this.state.update(cx, |s, cx| {
                            s.edit_proxy_draft(cx, |d| set(d, value));
                        });
                    }
                }),
            );
        }
        subscriptions.push(
            cx.subscribe(&extra_roots, |this, input, event: &InputEvent, cx| {
                if let InputEvent::Change = event {
                    let value = input.read(cx).value().to_string();
                    this.state.update(cx, |s, cx| {
                        s.edit_proxy_draft(cx, |d| d.extra_roots_pem = value);
                    });
                }
            }),
        );
        // Enter submits the small add forms.
        subscriptions.push(cx.subscribe_in(
            &pt_input,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.add_pass_through(window, cx);
                }
            },
        ));
        for input in [&dns_host, &dns_addr] {
            subscriptions.push(cx.subscribe_in(
                input,
                window,
                |this, _, event: &InputEvent, window, cx| {
                    if let InputEvent::PressEnter { .. } = event {
                        this.add_dns(window, cx);
                    }
                },
            ));
        }
        for input in [&l_bind, &l_tls_port] {
            subscriptions.push(cx.subscribe_in(
                input,
                window,
                |this, _, event: &InputEvent, window, cx| {
                    if let InputEvent::PressEnter { .. } = event {
                        this.submit_listener(window, cx);
                    }
                },
            ));
        }
        for (input, field) in [(&host, 0usize), (&upstream, 1), (&roots, 2)] {
            subscriptions.push(
                cx.subscribe(input, move |this, input, event: &InputEvent, cx| {
                    if let InputEvent::Change = event {
                        let value = input.read(cx).value().to_string();
                        this.state.update(cx, |s, cx| {
                            if s.inspect_editable() {
                                let form = &mut s.inspect_form;
                                match field {
                                    0 => form.host = value,
                                    1 => form.upstream = value,
                                    _ => form.roots = value,
                                }
                                s.inspect_error = None;
                                cx.notify();
                            }
                        });
                    }
                }),
            );
        }
        Self {
            state,
            l_bind,
            l_tls_port,
            l_form: ListenerForm {
                open: false,
                editing: None,
                allow_remote: false,
                invisible: false,
                auto_start: false,
                error: None,
            },
            pt_input,
            pt_error: None,
            extra_roots,
            up_host,
            up_port,
            up_user,
            up_pass,
            up_bypass,
            dns_host,
            dns_addr,
            dns_error: None,
            cc_host,
            cc_cert: None,
            cc_key: None,
            cc_error: None,
            host,
            upstream,
            roots,
            seen_revision: revision,
            _subscriptions: subscriptions,
        }
    }

    /// Pushes the draft into the bound inputs after it changed on its own
    /// (project opened, settings reloaded or reverted).
    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (revision, draft) = {
            let s = self.state.read(cx);
            (s.proxy.revision, s.proxy.draft.clone())
        };
        if revision == self.seen_revision {
            return;
        }
        self.seen_revision = revision;
        let pairs = [
            (&self.up_host, draft.upstream_host),
            (&self.up_port, draft.upstream_port),
            (&self.up_user, draft.upstream_username),
            (&self.up_pass, draft.upstream_password),
            (&self.up_bypass, draft.upstream_bypass),
        ];
        for (input, value) in pairs {
            if input.read(cx).value().as_ref() != value {
                input.update(cx, |input, cx| input.set_value(value, window, cx));
            }
        }
        if self.extra_roots.read(cx).value().as_ref() != draft.extra_roots_pem {
            self.extra_roots.update(cx, |input, cx| {
                input.set_value(draft.extra_roots_pem, window, cx)
            });
        }
        self.l_form.open = false;
        self.l_form.editing = None;
    }

    fn render_save_bar(&self, cx: &mut Context<Self>) -> Option<Div> {
        let state = self.state.read(cx);
        if !state.project_open() {
            return None;
        }
        let dirty = state.proxy.dirty();
        let saving = state.proxy.saving;
        let errors = state.proxy.errors.len();
        let load_error = state.proxy.load_error.clone();
        let theme = cx.theme();
        let (text, color) = if errors > 0 {
            (
                format!(
                    "{errors} field{} need{} attention",
                    if errors == 1 { "" } else { "s" },
                    if errors == 1 { "s" } else { "" }
                ),
                theme.danger,
            )
        } else if dirty {
            ("Unsaved changes".to_string(), theme.warning)
        } else {
            ("All changes saved".to_string(), theme.muted_foreground)
        };
        Some(
            v_flex()
                .gap_2()
                .when_some(load_error, |this, e| {
                    this.child(inline_message(MessageKind::Error, e, cx))
                })
                .child(
                    h_flex()
                        .gap_2()
                        .px_4()
                        .py_2()
                        .rounded_lg()
                        .border_1()
                        .border_color(if dirty || errors > 0 {
                            color.opacity(0.5)
                        } else {
                            theme.border
                        })
                        .bg(if dirty || errors > 0 {
                            color.opacity(0.08)
                        } else {
                            theme.secondary
                        })
                        .child(div().size(px(7.)).rounded_full().bg(color))
                        .child(
                            div()
                                .flex_1()
                                .text_sm()
                                .font_medium()
                                .text_color(theme.foreground)
                                .child(text),
                        )
                        .child(
                            Button::new("proxy-revert")
                                .ghost()
                                .small()
                                .label("Revert")
                                .disabled(!dirty || saving)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.state.update(cx, |s, cx| s.revert_proxy_settings(cx));
                                })),
                        )
                        .child(
                            Button::new("proxy-save")
                                .primary()
                                .small()
                                .icon(Icon::new(gpui_kit::assets::IconName::Save))
                                .label("Save settings")
                                .loading(saving)
                                .disabled(!dirty || saving)
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.state.update(cx, |s, cx| s.save_proxy_settings(cx));
                                })),
                        ),
                ),
        )
    }
}

impl Render for ProxyPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync(window, cx);
        let meta = PageId::Proxy.meta();
        let open = self.state.read(cx).project_open();
        let save_bar = self.render_save_bar(cx);
        let mut body = v_flex().w_full().max_w(px(1040.)).p_5().gap_4();
        if let Some(bar) = save_bar {
            body = body.child(bar);
        }
        body = body.child(self.render_listeners(window, cx));
        if open {
            body = body
                .child(self.render_tls(cx))
                .child(self.render_upstream(cx))
                .child(
                    h_flex()
                        .w_full()
                        .items_start()
                        .gap_4()
                        .child(div().flex_1().min_w_0().child(self.render_dns(cx)))
                        .child(div().flex_1().min_w_0().child(self.render_client_certs(cx))),
                )
                .child(self.render_override(cx));
        }
        body = body.child(self.render_ca(window, cx));
        v_flex()
            .size_full()
            .child(page_header(meta.icon, meta.title, meta.summary, cx))
            .child(
                div()
                    .id("proxy-scroll")
                    .flex_1()
                    .overflow_y_scroll()
                    .child(h_flex().w_full().justify_center().child(body)),
            )
    }
}
