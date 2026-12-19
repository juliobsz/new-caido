//! The project's local CA certificate.

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::description_list::DescriptionList;
use gpui_kit::component::{ActiveTheme, Disableable, Icon, Sizable, StyledExt, WindowExt, h_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use workbench_core::TrustStatus;

use super::ProxyPage;
use crate::widgets::{MessageKind, format_datetime, inline_message, section};

impl ProxyPage {
    fn confirm_regenerate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.state.update(cx, |s, cx| s.request_regenerate_ca(cx));
        if !self.state.read(cx).trust_confirm_regen {
            return;
        }
        let state = self.state.clone();
        let cancel_state = self.state.clone();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let state = state.clone();
            let cancel_state = cancel_state.clone();
            alert
                .title("Regenerate the project CA?")
                .description(
                    "Browsers that trust the current certificate will reject inspected HTTPS until you install the new one. The previous key stays in the OS credential store.",
                )
                .show_cancel(true)
                .ok_text("Regenerate")
                .ok_variant(gpui_kit::component::button::ButtonVariant::Danger)
                .cancel_text("Cancel")
                .on_ok(move |_, _, cx| {
                    state.update(cx, |s, cx| s.confirm_regenerate_ca(cx));
                    true
                })
                .on_cancel(move |_, _, cx| {
                    cancel_state.update(cx, |s, cx| s.cancel_regenerate_ca(cx));
                    true
                })
        });
    }

    pub(super) fn render_ca(&self, _: &mut Window, cx: &mut Context<Self>) -> Div {
        let state = self.state.read(cx);
        let snapshot = state.snapshot();
        let trust = snapshot.trust.clone();
        let busy = snapshot.trust_busy;
        let error = snapshot.trust_error.clone();
        let open = state.project_open();
        let identity = trust.identity().cloned();
        let theme = cx.theme();
        let (badge_bg, badge_fg) = match &trust {
            TrustStatus::Ready { .. } => (theme.success.opacity(0.15), theme.success),
            t if t.needs_attention() => (theme.warning.opacity(0.15), theme.warning),
            _ => (theme.muted, theme.muted_foreground),
        };
        let mono = theme.mono_font_family.clone();
        let fg = theme.foreground;
        let mut card = section(
            "CA certificate",
            Some("The project's local certificate authority signs leaf certificates for inspected hosts. Its private key stays in the OS credential store.".into()),
            cx,
        )
        .child(
            h_flex()
                .gap_3()
                .child(
                    div()
                        .px_2()
                        .py_0p5()
                        .rounded_md()
                        .text_xs()
                        .font_medium()
                        .bg(badge_bg)
                        .text_color(badge_fg)
                        .child(trust.badge_label()),
                )
                .child(
                    div()
                        .flex_1()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(trust.detail_message()),
                ),
        );
        if let Some(identity) = &identity {
            card = card.child(
                div().text_sm().child(
                    DescriptionList::new()
                        .columns(1)
                        .label_width(px(140.))
                        .item("Subject", identity.subject_cn.clone(), 1)
                        .item("Generation", format!("#{}", identity.generation), 1)
                        .item(
                            "SHA-256",
                            div()
                                .font_family(mono)
                                .text_xs()
                                .text_color(fg)
                                .child(identity.formatted_fingerprint.clone())
                                .into_any_element(),
                            1,
                        )
                        .item(
                            "Valid",
                            format!(
                                "{} → {}",
                                format_datetime(identity.not_before_ms),
                                format_datetime(identity.not_after_ms)
                            ),
                            1,
                        ),
                ),
            );
        }
        card.when_some(error, |this, error| {
            this.child(inline_message(MessageKind::Error, error, cx))
        })
        .child(
            h_flex()
                .gap_2()
                .when(identity.is_none(), |this| {
                    this.child(
                        Button::new("ca-create")
                            .primary()
                            .small()
                            .label("Create CA")
                            .loading(busy)
                            .disabled(!open || busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.create_project_ca(cx));
                            })),
                    )
                })
                .when(identity.is_some(), |this| {
                    this.child(
                        Button::new("ca-export")
                            .primary()
                            .small()
                            .icon(Icon::new(gpui_kit::assets::IconName::FileDown))
                            .label("Export certificate…")
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.prompt_export_ca_cert(cx));
                            })),
                    )
                    .child(
                        Button::new("ca-copy")
                            .outline()
                            .small()
                            .icon(Icon::new(gpui_kit::assets::IconName::Copy))
                            .label("Copy fingerprint")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.copy_ca_fingerprint(cx));
                            })),
                    )
                    .child(
                        Button::new("ca-regenerate")
                            .outline()
                            .small()
                            .icon(Icon::new(gpui_kit::assets::IconName::RefreshCw))
                            .label("Regenerate…")
                            .loading(busy)
                            .disabled(busy)
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.confirm_regenerate(window, cx)
                            })),
                    )
                })
                .child(
                    Button::new("ca-refresh")
                        .ghost()
                        .small()
                        .label("Check trust status")
                        .disabled(!open || busy)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.update(cx, |s, cx| s.refresh_trust_status(cx));
                        })),
                ),
        )
    }
}
