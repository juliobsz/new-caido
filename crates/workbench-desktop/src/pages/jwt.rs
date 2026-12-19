//! Read-only local JWT inspection. Decoding never selects a verification algorithm.
#[path = "../state/jwt.rs"]
mod adapter;
use adapter::{Algorithm, Times};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Editor, EditorState, Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::{ActiveTheme, Disableable, Sizable, StyledExt, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::PageId;
use crate::state::AppState;
use crate::widgets::utility::{caption, editor, set_text, toolbar};
use crate::widgets::{MessageKind, inline_message, page_header};

pub fn build(_: PageId, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| JwtPage::new(window, cx)).into()
}

pub struct JwtPage {
    state: Entity<AppState>,
    source: Entity<EditorState>,
    header: Entity<EditorState>,
    payload: Entity<EditorState>,
    secret: Entity<InputState>,
    public_key: Entity<EditorState>,
    algorithm: Algorithm,
    times: Option<Times>,
    unsigned: bool,
    status: Option<(MessageKind, String)>,
    _subscriptions: Vec<Subscription>,
}

impl JwtPage {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let source = editor("text", "Paste a compact JWT", window, cx);
        let secret = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("Shared secret")
        });
        let public_key = editor("text", "Paste a PEM public key", window, cx);
        let mut subscriptions = vec![cx.subscribe_in(
            &source,
            window,
            |this, _, event: &InputEvent, window, cx| {
                if matches!(event, InputEvent::Change) {
                    this.inspect(window, cx);
                }
            },
        )];

        subscriptions.push(cx.subscribe(&secret, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.reset_verification(cx);
            }
        }));
        subscriptions.push(
            cx.subscribe(&public_key, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    this.reset_verification(cx);
                }
            }),
        );
        Self {
            state: AppState::global(cx),
            source,
            secret,
            public_key,
            header: editor("json", "Protected header", window, cx),
            payload: editor("json", "Claims", window, cx),
            algorithm: Algorithm::HS256,
            times: None,
            unsigned: false,
            status: None,
            _subscriptions: subscriptions,
        }
    }

    fn reset_verification(&mut self, cx: &mut Context<Self>) {
        if self.times.is_some() {
            self.status = Some(if self.unsigned {
                (
                    MessageKind::Warning,
                    "Unsigned token. The claims are untrusted.".into(),
                )
            } else {
                (MessageKind::Info, "Signature unchecked. Choose the algorithm you expect and supply its verification key.".into())
            });
        }
        cx.notify();
    }

    fn inspect(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let source = self.source.read(cx).value();
        self.times = None;
        self.unsigned = false;
        self.status = None;
        match self.state.read(cx).inspect_token(&source) {
            Ok(view) => {
                set_text(&self.header, view.header, window, cx);
                set_text(&self.payload, view.payload, window, cx);
                self.times = Some(view.times);
                self.unsigned = view.unsigned;
            }
            Err(err) => {
                set_text(&self.header, "", window, cx);
                set_text(&self.payload, "", window, cx);
                if !source.trim().is_empty() {
                    self.status = Some((MessageKind::Error, err.to_string()));
                }
            }
        }
        self.reset_verification(cx);
    }

    fn symmetric(&self) -> bool {
        matches!(
            self.algorithm,
            Algorithm::HS256 | Algorithm::HS384 | Algorithm::HS512
        )
    }

    fn verify(&mut self, cx: &mut Context<Self>) {
        let key = if self.symmetric() {
            self.secret.read(cx).value()
        } else {
            self.public_key.read(cx).value()
        };
        let result = self.state.read(cx).verify_signature(
            &self.source.read(cx).value(),
            self.algorithm,
            &key,
        );
        self.status = Some(match result {
            Ok(()) => (
                MessageKind::Success,
                format!(
                    "{} signature verified. Issuer, audience and time constraints remain unchecked.",
                    self.algorithm.name()
                ),
            ),
            Err(err) => (MessageKind::Error, format!("Verification failed. {err}")),
        });
        cx.notify();
    }

    #[cfg(test)]
    pub(crate) fn example(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        set_text(
            &self.source,
            "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIiwibmFtZSI6IkpvaG4gRG9lIiwiaWF0IjoxNTE2MjM5MDIyfQ.SflKxwRJSMeKKF2QT4fwpMeJf36POk6yJV_adQssw5c",
            window,
            cx,
        );
        self.inspect(window, cx);
        self.secret
            .update(cx, |s, cx| s.set_value("your-256-bit-secret", window, cx));
        self.verify(cx);
    }
}

impl Render for JwtPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let meta = PageId::Jwt.meta();
        let weak = cx.weak_entity();
        let current = self.algorithm;
        let selector = Button::new("jwt-algorithm")
            .outline()
            .small()
            .label(current.name())
            .dropdown_caret(true)
            .dropdown_menu(move |mut menu, _, _| {
                use Algorithm::*;
                for alg in [
                    HS256, HS384, HS512, RS256, RS384, RS512, PS256, ES256, ES384,
                ] {
                    let weak = weak.clone();
                    menu = menu.item(
                        PopupMenuItem::new(alg.name())
                            .checked(alg == current)
                            .on_click(move |_, _, cx| {
                                _ = weak.update(cx, |this, cx| {
                                    this.algorithm = alg;
                                    this.reset_verification(cx);
                                });
                            }),
                    );
                }
                menu
            });
        let panel = |title: &'static str, field: &Entity<EditorState>| {
            v_flex()
                .flex_1()
                .min_w_0()
                .gap_2()
                .child(div().text_sm().font_semibold().child(title))
                .child(
                    Editor::new(field)
                        .readonly(true)
                        .h(px(230.))
                        .aria_label(title),
                )
        };
        v_flex()
            .size_full()
            .child(
                page_header(meta.icon, meta.title, meta.summary, cx).child(
                    Button::new("jwt-clear")
                        .small()
                        .outline()
                        .label("Clear")
                        .on_click(cx.listener(|this, _, window, cx| {
                            for field in [&this.source, &this.public_key] {
                                set_text(field, "", window, cx);
                            }
                            this.secret.update(cx, |s, cx| s.set_value("", window, cx));
                            this.inspect(window, cx);
                        })),
                ),
            )
            .child(
                v_flex()
                    .id("jwt-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(
                        v_flex()
                            .flex_shrink_0()
                            .p_4()
                            .gap_3()
                            .child(div().text_sm().font_semibold().child("Compact token"))
                            .child(
                                Editor::new(&self.source)
                                    .h(px(92.))
                                    .aria_label("Compact token"),
                            )
                            .child(
                                h_flex()
                                    .gap_4()
                                    .child(panel("Protected header", &self.header))
                                    .child(panel("Payload", &self.payload)),
                            )
                            .when_some(self.times.as_ref(), |this, t| {
                                this.child(
                                    h_flex().gap_4().flex_wrap().children(
                                        [
                                            ("Issued", &t.iat),
                                            ("Valid from", &t.nbf),
                                            ("Expires", &t.exp),
                                        ]
                                        .into_iter()
                                        .map(
                                            |(name, value)| {
                                                h_flex().gap_2().child(caption(name, cx)).child(
                                                    div()
                                                        .font_family(
                                                            cx.theme().mono_font_family.clone(),
                                                        )
                                                        .text_xs()
                                                        .child(
                                                            value
                                                                .as_deref()
                                                                .unwrap_or("—")
                                                                .to_owned(),
                                                        ),
                                                )
                                            },
                                        ),
                                    ),
                                )
                            })
                            .child(
                                toolbar(cx)
                                    .px_0()
                                    .border_t_1()
                                    .border_b_0()
                                    .child(div().font_semibold().child("Signature"))
                                    .child(selector)
                                    .child(div().flex_1().min_w_0().child(if self.symmetric() {
                                        Input::new(&self.secret).small().into_any_element()
                                    } else {
                                        Editor::new(&self.public_key).h(px(90.)).into_any_element()
                                    }))
                                    .child(
                                        Button::new("jwt-verify")
                                            .small()
                                            .primary()
                                            .label("Verify signature")
                                            .disabled(self.times.is_none() || self.unsigned)
                                            .on_click(
                                                cx.listener(|this, _, _, cx| this.verify(cx)),
                                            ),
                                    ),
                            )
                            .when_some(self.status.clone(), |this, (kind, msg)| {
                                this.child(inline_message(kind, msg, cx))
                            }),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{Algorithm, JwtPage, MessageKind, PageId};
    use gpui_kit::{AppContext, TestAppContext};
    #[gpui_kit::test]
    async fn signature_verification_pins_algorithm(cx: &mut TestAppContext) {
        let (win, page) = crate::widgets::utility::test_page::<JwtPage>(PageId::Jwt, cx);
        cx.update_window(win, |_, window, cx| {
            page.update(cx, |p, cx| {
                p.example(window, cx);
                assert_eq!(p.status.as_ref().unwrap().0, MessageKind::Success);
                assert_eq!(
                    p.times.as_ref().unwrap().iat.as_deref(),
                    Some("2018-01-18T01:30:22Z")
                );
                p.algorithm = Algorithm::HS512;
                p.reset_verification(cx);
                assert_eq!(p.status.as_ref().unwrap().0, MessageKind::Info);
                p.verify(cx);
                assert_eq!(p.status.as_ref().unwrap().0, MessageKind::Error);
                super::set_text(&p.source, "malformed", window, cx);
                p.inspect(window, cx);
                assert!(p.payload.read(cx).value().is_empty());
                assert!(p.times.is_none());
            })
        })
        .unwrap();
    }
}
