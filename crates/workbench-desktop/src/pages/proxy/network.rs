//! TLS, upstream proxy, DNS overrides, client certificates and the local
//! origin override.

use std::net::IpAddr;

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, Textarea};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{ActiveTheme, Icon, Sizable, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use workbench_core::engine::HostPattern;

use super::{PickedPem, ProxyPage};
use crate::state::inspect::indicator_text;
use crate::state::proxy_settings::{CertDraft, UpstreamChoice};
use crate::widgets::{MessageKind, field_label, inline_message, section};

/// Largest PEM file the client certificate pickers read.
const MAX_PEM_BYTES: u64 = 1024 * 1024;

/// A labeled field taking the remaining width.
fn field(label: &'static str, input: impl IntoElement, cx: &App) -> Div {
    v_flex()
        .gap_1()
        .flex_1()
        .min_w_0()
        .child(field_label(label, cx))
        .child(input)
}

/// Error text under a field.
fn field_error(error: Option<String>, cx: &App) -> Option<Div> {
    error.map(|e| div().text_xs().text_color(cx.theme().danger).child(e))
}

/// One removable entry of a small list.
fn entry_row(
    id: impl Into<ElementId>,
    primary: String,
    secondary: Option<String>,
    error: Option<String>,
    on_remove: impl Fn(&mut ProxyPage, &mut Context<ProxyPage>) + 'static,
    cx: &mut Context<ProxyPage>,
) -> AnyElement {
    let theme = cx.theme();
    let id = id.into();
    v_flex()
        .w_full()
        .gap_1()
        .child(
            h_flex()
                .w_full()
                .gap_2()
                .pl_3()
                .pr_1()
                .py_1()
                .rounded_md()
                .border_1()
                .border_color(if error.is_some() {
                    theme.danger.opacity(0.6)
                } else {
                    theme.border
                })
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_family(theme.mono_font_family.clone())
                        .text_xs()
                        .text_color(theme.foreground)
                        .child(primary),
                )
                .when_some(secondary, |this, s| {
                    this.child(
                        div()
                            .flex_shrink_0()
                            .font_family(theme.mono_font_family.clone())
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(s),
                    )
                })
                .child(
                    Button::new(id)
                        .ghost()
                        .xsmall()
                        .icon(Icon::new(IconName::X))
                        .tooltip("Remove")
                        .on_click(cx.listener(move |this, _, _, cx| on_remove(this, cx))),
                ),
        )
        .when_some(error, |this, e| {
            this.child(inline_message(MessageKind::Error, e, cx))
        })
        .into_any_element()
}

impl ProxyPage {
    // --- TLS -------------------------------------------------------------------

    pub(super) fn add_pass_through(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let value = self.pt_input.read(cx).value().trim().to_string();
        if let Err(reason) = HostPattern::parse(&value) {
            self.pt_error = Some(reason);
            cx.notify();
            return;
        }
        let duplicate = self
            .state
            .read(cx)
            .proxy
            .draft
            .pass_through
            .iter()
            .any(|p| p.eq_ignore_ascii_case(&value));
        if !duplicate {
            self.state.update(cx, |s, cx| {
                s.edit_proxy_draft(cx, |d| d.pass_through.push(value));
            });
        }
        self.pt_error = None;
        self.pt_input
            .update(cx, |input, cx| input.set_value("", window, cx));
        cx.notify();
    }

    pub(super) fn render_tls(&self, cx: &mut Context<Self>) -> Div {
        let state = self.state.read(cx);
        let draft = state.proxy.draft.clone();
        let roots_error = state.proxy.error("tls.extra_roots_pem");
        let pt_section_error = state
            .proxy
            .errors
            .get("pass_through")
            .cloned()
            .or_else(|| self.pt_error.clone());
        let errors = state.proxy.errors.clone();
        let muted = cx.theme().muted_foreground;
        let toggle = |id: &'static str,
                      label: &'static str,
                      hint: &'static str,
                      checked: bool,
                      set: fn(&mut crate::state::proxy_settings::SettingsDraft, bool),
                      cx: &mut Context<Self>| {
            v_flex()
                .gap_0p5()
                .flex_1()
                .min_w_0()
                .child(
                    Switch::new(id)
                        .checked(checked)
                        .label(label)
                        .on_click(cx.listener(move |this, checked: &bool, _, cx| {
                            let checked = *checked;
                            this.state.update(cx, |s, cx| {
                                s.edit_proxy_draft(cx, |d| set(d, checked));
                            });
                        })),
                )
                .child(
                    div()
                        .pl(px(40.))
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child(hint),
                )
        };
        let mut patterns = v_flex().w_full().gap_1();
        for (i, pattern) in draft.pass_through.iter().enumerate() {
            patterns = patterns.child(entry_row(
                ("pt-remove", i),
                pattern.clone(),
                None,
                errors.get(&format!("pass_through[{i}]")).cloned(),
                move |this, cx| {
                    this.state.update(cx, |s, cx| {
                        s.edit_proxy_draft(cx, |d| {
                            if i < d.pass_through.len() {
                                d.pass_through.remove(i);
                            }
                        });
                        s.proxy.errors.retain(|k, _| !k.starts_with("pass_through"));
                    });
                },
                cx,
            ));
        }
        if draft.pass_through.is_empty() {
            patterns = patterns.child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child("Every HTTPS host is decrypted. Add hosts that must stay end-to-end encrypted, such as pinned apps."),
            );
        }
        section(
            "TLS",
            Some("HTTPS through the proxy is decrypted with the project CA and re-encrypted towards the origin.".into()),
            cx,
        )
        .child(
            h_flex()
                .w_full()
                .items_start()
                .gap_4()
                .child(toggle(
                    "tls-intercept",
                    "Intercept HTTPS",
                    "Off relays every tunnel without decrypting it.",
                    draft.intercept,
                    |d, v| d.intercept = v,
                    cx,
                ))
                .child(toggle(
                    "tls-native-roots",
                    "Trust system roots",
                    "Validate origins against the OS trust store.",
                    draft.trust_native_roots,
                    |d, v| d.trust_native_roots = v,
                    cx,
                ))
                .child(toggle(
                    "tls-ignore-errors",
                    "Ignore upstream errors",
                    "Accept invalid origin certificates and record why.",
                    draft.ignore_upstream_errors,
                    |d, v| d.ignore_upstream_errors = v,
                    cx,
                )),
        )
        .child(
            h_flex()
                .w_full()
                .items_start()
                .gap_4()
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_2()
                        .child(field_label("Pass-through hosts", cx))
                        .child(
                            h_flex()
                                .gap_2()
                                .child(div().flex_1().child(Input::new(&self.pt_input).small()))
                                .child(
                                    Button::new("pt-add")
                                        .outline()
                                        .small()
                                        .icon(Icon::new(IconName::Plus))
                                        .label("Add")
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.add_pass_through(window, cx)
                                        })),
                                ),
                        )
                        .when_some(pt_section_error, |this, e| {
                            this.child(inline_message(MessageKind::Error, e, cx))
                        })
                        .child(patterns),
                )
                .child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .gap_2()
                        .child(field_label("Extra trusted roots (PEM)", cx))
                        .child(Textarea::new(&self.extra_roots).h(px(112.)))
                        .when_some(roots_error, |this, e| {
                            this.child(inline_message(MessageKind::Error, e, cx))
                        }),
                ),
        )
    }

    // --- upstream proxy ---------------------------------------------------------

    pub(super) fn render_upstream(&self, cx: &mut Context<Self>) -> Div {
        let state = self.state.read(cx);
        let choice = state.proxy.draft.upstream;
        let error = |key: &str| state.proxy.errors.get(key).cloned();
        let host_error = error("upstream_proxy.host");
        let port_error = error("upstream_proxy.port");
        let user_error = error("upstream_proxy.username");
        let bypass_error = error("upstream_proxy.bypass");
        let enabled = choice != UpstreamChoice::None;
        let selected = UpstreamChoice::ALL
            .iter()
            .position(|c| *c == choice)
            .unwrap_or(0);

        section(
            "Upstream proxy",
            Some("Send every upstream connection (proxied traffic, tunnels and tool sends) through another proxy.".into()),
            cx,
        )
        .child(
            h_flex().child(
                TabBar::new("upstream-kind")
                    .segmented()
                    .small()
                    .selected_index(selected)
                    .children(UpstreamChoice::ALL.iter().map(|c| Tab::new().label(c.label())))
                    .on_click(cx.listener(|this, ix: &usize, _, cx| {
                        let choice = UpstreamChoice::ALL[*ix];
                        this.state.update(cx, |s, cx| {
                            s.edit_proxy_draft(cx, |d| d.upstream = choice);
                            s.proxy.errors.retain(|k, _| !k.starts_with("upstream_proxy"));
                        });
                    })),
            ),
        )
        .when(enabled, |this| {
            this.child(
                h_flex()
                    .w_full()
                    .gap_3()
                    .items_start()
                    .child(
                        field("Host", Input::new(&self.up_host).small(), cx)
                            .children(field_error(host_error, cx)),
                    )
                    .child(
                        v_flex()
                            .gap_1()
                            .w(px(150.))
                            .child(field_label("Port", cx))
                            .child(Input::new(&self.up_port).small())
                            .children(field_error(port_error, cx)),
                    )
                    .child(
                        field("Username", Input::new(&self.up_user).small(), cx)
                            .children(field_error(user_error, cx)),
                    )
                    .child(field("Password", Input::new(&self.up_pass).small(), cx)),
            )
            .child(
                field(
                    "Bypass hosts (comma separated)",
                    Input::new(&self.up_bypass).small(),
                    cx,
                )
                .children(field_error(bypass_error, cx)),
            )
            .when(choice == UpstreamChoice::Http, |this| {
                this.child(inline_message(
                    MessageKind::Info,
                    "HTTP proxies are always used with CONNECT, with basic authentication when a username is set.",
                    cx,
                ))
            })
        })
    }

    // --- DNS overrides ------------------------------------------------------------

    pub(super) fn add_dns(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let host = self.dns_host.read(cx).value().trim().to_string();
        let addr = self.dns_addr.read(cx).value().trim().to_string();
        if let Err(reason) = HostPattern::parse(&host) {
            self.dns_error = Some(reason);
            cx.notify();
            return;
        }
        if addr.parse::<IpAddr>().is_err() {
            self.dns_error = Some(format!("'{addr}' is not an IPv4 or IPv6 address"));
            cx.notify();
            return;
        }
        self.state.update(cx, |s, cx| {
            s.edit_proxy_draft(cx, |d| {
                d.dns.retain(|(h, _)| !h.eq_ignore_ascii_case(&host));
                d.dns.push((host, addr));
            });
            s.proxy
                .errors
                .retain(|k, _| !k.starts_with("dns_overrides"));
        });
        self.dns_error = None;
        self.dns_host
            .update(cx, |input, cx| input.set_value("", window, cx));
        self.dns_addr
            .update(cx, |input, cx| input.set_value("", window, cx));
        cx.notify();
    }

    pub(super) fn render_dns(&self, cx: &mut Context<Self>) -> Div {
        let state = self.state.read(cx);
        let rows = state.proxy.draft.dns.clone();
        let errors = state.proxy.errors.clone();
        let muted = cx.theme().muted_foreground;
        let mut list = v_flex().w_full().gap_1();
        for (i, (host, addr)) in rows.iter().enumerate() {
            let error = errors
                .iter()
                .find(|(k, _)| k.starts_with(&format!("dns_overrides[{i}]")))
                .map(|(_, v)| v.clone());
            list = list.child(entry_row(
                ("dns-remove", i),
                host.clone(),
                Some(format!("→ {addr}")),
                error,
                move |this, cx| {
                    this.state.update(cx, |s, cx| {
                        s.edit_proxy_draft(cx, |d| {
                            if i < d.dns.len() {
                                d.dns.remove(i);
                            }
                        });
                        s.proxy
                            .errors
                            .retain(|k, _| !k.starts_with("dns_overrides"));
                    });
                },
                cx,
            ));
        }
        if rows.is_empty() {
            list = list.child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child("Hosts resolve through the system resolver."),
            );
        }
        section(
            "DNS overrides",
            Some("Resolve a host (or *.domain) to a fixed IP before connecting.".into()),
            cx,
        )
        .child(
            h_flex()
                .w_full()
                .gap_2()
                .items_end()
                .child(field(
                    "Host pattern",
                    Input::new(&self.dns_host).small(),
                    cx,
                ))
                .child(
                    v_flex()
                        .gap_1()
                        .w(px(130.))
                        .child(field_label("Address", cx))
                        .child(Input::new(&self.dns_addr).small()),
                )
                .child(
                    Button::new("dns-add")
                        .outline()
                        .small()
                        .icon(Icon::new(IconName::Plus))
                        .tooltip("Add override")
                        .on_click(cx.listener(|this, _, window, cx| this.add_dns(window, cx))),
                ),
        )
        .when_some(self.dns_error.clone(), |this, e| {
            this.child(inline_message(MessageKind::Error, e, cx))
        })
        .child(list)
    }

    // --- client certificates ----------------------------------------------------

    fn pick_pem(&mut self, key: bool, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some(if key {
                "Choose private key".into()
            } else {
                "Choose certificate".into()
            }),
        });
        cx.spawn(async move |this, cx| {
            let Ok(Ok(Some(paths))) = rx.await else {
                return;
            };
            let Some(path) = paths.into_iter().next() else {
                return;
            };
            let read = cx
                .background_executor()
                .spawn(async move {
                    let len = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                    if len > MAX_PEM_BYTES {
                        return Err("the file is larger than 1 MB".to_string());
                    }
                    let pem = std::fs::read_to_string(&path).map_err(|e| e.to_string())?;
                    if !pem.contains("-----BEGIN") {
                        return Err("the file is not PEM".to_string());
                    }
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    Ok(PickedPem { name, pem })
                })
                .await;
            this.update(cx, |this, cx| {
                match read {
                    Ok(picked) if key => this.cc_key = Some(picked),
                    Ok(picked) => this.cc_cert = Some(picked),
                    Err(e) => this.cc_error = Some(e),
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn add_client_cert(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let host = self.cc_host.read(cx).value().trim().to_string();
        if let Err(reason) = HostPattern::parse(&host) {
            self.cc_error = Some(reason);
            cx.notify();
            return;
        }
        let (Some(cert), Some(key)) = (self.cc_cert.clone(), self.cc_key.clone()) else {
            self.cc_error = Some("choose both a certificate and a private key file".into());
            cx.notify();
            return;
        };
        self.state.update(cx, |s, cx| {
            s.edit_proxy_draft(cx, |d| {
                d.client_certs.push(CertDraft {
                    host,
                    cert_pem: cert.pem,
                    key_pem: key.pem,
                    cert_file: Some(cert.name),
                    key_file: Some(key.name),
                })
            });
            s.proxy
                .errors
                .retain(|k, _| !k.starts_with("client_certificates"));
        });
        self.cc_cert = None;
        self.cc_key = None;
        self.cc_error = None;
        self.cc_host
            .update(cx, |input, cx| input.set_value("", window, cx));
        cx.notify();
    }

    pub(super) fn render_client_certs(&self, cx: &mut Context<Self>) -> Div {
        let state = self.state.read(cx);
        let rows = state.proxy.draft.client_certs.clone();
        let errors = state.proxy.errors.clone();
        let muted = cx.theme().muted_foreground;
        let mut list = v_flex().w_full().gap_1();
        for (i, cert) in rows.iter().enumerate() {
            let error = errors
                .iter()
                .find(|(k, _)| k.starts_with(&format!("client_certificates[{i}]")))
                .map(|(_, v)| v.clone());
            let files = match (&cert.cert_file, &cert.key_file) {
                (Some(c), Some(k)) => format!("{c} + {k}"),
                _ => "certificate + key".to_string(),
            };
            list = list.child(entry_row(
                ("cc-remove", i),
                cert.host.clone(),
                Some(files),
                error,
                move |this, cx| {
                    this.state.update(cx, |s, cx| {
                        s.edit_proxy_draft(cx, |d| {
                            if i < d.client_certs.len() {
                                d.client_certs.remove(i);
                            }
                        });
                        s.proxy
                            .errors
                            .retain(|k, _| !k.starts_with("client_certificates"));
                    });
                },
                cx,
            ));
        }
        if rows.is_empty() {
            list = list.child(
                div()
                    .text_xs()
                    .text_color(muted)
                    .child("No client certificates. Origins that ask for one get none."),
            );
        }
        let picked = |p: &Option<PickedPem>, empty: &'static str| {
            p.as_ref()
                .map_or_else(|| SharedString::from(empty), |p| p.name.clone().into())
        };
        section(
            "Client certificates",
            Some("Present a certificate to origins that require mutual TLS.".into()),
            cx,
        )
        .child(
            h_flex()
                .w_full()
                .gap_2()
                .items_end()
                .child(field("Host pattern", Input::new(&self.cc_host).small(), cx))
                .child(
                    Button::new("cc-pick-cert")
                        .outline()
                        .small()
                        .icon(Icon::new(IconName::FileText))
                        .label(picked(&self.cc_cert, "Certificate…"))
                        .on_click(cx.listener(|this, _, _, cx| this.pick_pem(false, cx))),
                )
                .child(
                    Button::new("cc-pick-key")
                        .outline()
                        .small()
                        .icon(Icon::new(IconName::KeyRound))
                        .label(picked(&self.cc_key, "Key…"))
                        .on_click(cx.listener(|this, _, _, cx| this.pick_pem(true, cx))),
                )
                .child(
                    Button::new("cc-add")
                        .outline()
                        .small()
                        .icon(Icon::new(IconName::Plus))
                        .tooltip("Add certificate")
                        .on_click(
                            cx.listener(|this, _, window, cx| this.add_client_cert(window, cx)),
                        ),
                ),
        )
        .when_some(self.cc_error.clone(), |this, e| {
            this.child(inline_message(MessageKind::Error, e, cx))
        })
        .child(list)
    }

    // --- local origin override --------------------------------------------------

    pub(super) fn render_override(&self, cx: &mut Context<Self>) -> Div {
        let state = self.state.read(cx);
        let editable = state.inspect_editable() && state.project_open();
        let hosts = state.core.inspected_hosts();
        let indicator = indicator_text(&hosts, state.inspect_selected.as_ref());
        let error = state.inspect_error.clone();
        let active = !hosts.is_empty();
        section(
            "Local origin override",
            Some("Optional: route one HTTPS host to a local origin and verify it against your own root, for staging servers with private certificates. Applies to listeners started afterwards.".into()),
            cx,
        )
        .child(
            h_flex()
                .gap_3()
                .child(field(
                    "Host",
                    Input::new(&self.host).small().disabled(!editable),
                    cx,
                ))
                .child(field(
                    "Local origin",
                    Input::new(&self.upstream).small().disabled(!editable),
                    cx,
                ))
                .child(field(
                    "Origin root CA (PEM path)",
                    Input::new(&self.roots).small().disabled(!editable),
                    cx,
                )),
        )
        .child(inline_message(
            if active {
                MessageKind::Success
            } else {
                MessageKind::Info
            },
            indicator,
            cx,
        ))
        .when_some(error, |this, error| {
            this.child(inline_message(MessageKind::Error, error, cx))
        })
    }
}
