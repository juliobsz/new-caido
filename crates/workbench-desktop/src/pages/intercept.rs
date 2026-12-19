use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::{ActiveTheme, Disableable, Sizable, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use workbench_core::intercept::{Decision, InterceptMessage};

use super::PageId;
use crate::state::AppState;
use crate::widgets::message_editor::{HttpMessage, MessageEditor};
use crate::widgets::page_header;

pub fn build(_: PageId, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| InterceptPage::new(window, cx)).into()
}

pub struct InterceptPage {
    state: Entity<AppState>,
    filter: Entity<InputState>,
    filter_seen: String,
    editor: Entity<MessageEditor>,
    _subscriptions: Vec<Subscription>,
}

impl InterceptPage {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        let value = state.read(cx).intercept.filter.clone();
        let filter = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Filter, for example req.method = POST")
                .default_value(value.clone())
        });
        let editor =
            cx.new(|cx| MessageEditor::new("intercept-editor", "Held message", true, window, cx));
        let observe = cx.observe(&state, |_, _, cx| cx.notify());
        let subscription = cx.subscribe(&filter, |this, input, event: &InputEvent, cx| {
            if let InputEvent::Change = event {
                let value = input.read(cx).value().to_string();
                this.filter_seen = value.clone();
                this.state
                    .update(cx, |s, cx| s.set_intercept_filter(value, cx));
            }
        });
        Self {
            state,
            filter,
            filter_seen: value,
            editor,
            _subscriptions: vec![observe, subscription],
        }
    }
}

impl Render for InterceptPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.state.update(cx, |state, _| {
            let _ = state.ensure_intercept();
        });
        let state = self.state.read(cx);
        let queue = state.intercept.queue.clone();
        let items = queue.as_ref().map(|q| q.pending()).unwrap_or_default();
        let selected = state.intercept.selected;
        let response_requested = items
            .iter()
            .find(|item| Some(item.id) == selected)
            .is_some_and(|item| item.intercept_response);
        let message = items
            .iter()
            .find(|item| Some(item.id) == selected)
            .map(|item| match &item.message {
                InterceptMessage::Request(req) => {
                    HttpMessage::from_raw(&String::from_utf8_lossy(&req.to_bytes()))
                }
                InterceptMessage::Response(resp) => {
                    HttpMessage::from_raw(&String::from_utf8_lossy(&resp.to_bytes()))
                }
            });
        self.editor
            .update(cx, |editor, cx| editor.set_message(message, window, cx));
        let theme = cx.theme();
        let list = v_flex()
            .w(px(320.))
            .flex_shrink_0()
            .h_full()
            .border_r_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .px_4()
                    .py_3()
                    .child(format!("Pending ({})", items.len())),
            )
            .children(items.iter().map(|item| {
                let id = item.id;
                let label = match item.direction {
                    workbench_core::MessageDirection::Request => "REQUEST",
                    workbench_core::MessageDirection::Response => "RESPONSE",
                };
                div()
                    .id(("pending", id))
                    .mx_2()
                    .my_1()
                    .p_3()
                    .rounded_md()
                    .cursor_pointer()
                    .when(selected == Some(id), |d| d.bg(theme.accent))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(div().text_xs().child(label))
                            .child(div().flex_1())
                            .child(
                                div()
                                    .text_xs()
                                    .child(format!("#{}", item.exchange_id.as_i64())),
                            ),
                    )
                    .child(div().text_xs().child(match &item.message {
                        InterceptMessage::Request(req) => format!("{} {}", req.method, req.target),
                        InterceptMessage::Response(resp) => format!("HTTP {}", resp.status),
                    }))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.state.update(cx, |s, cx| {
                            s.intercept.selected = Some(id);
                            cx.notify();
                        })
                    }))
            }));
        let actions = h_flex()
            .gap_2()
            .px_4()
            .py_3()
            .border_b_1()
            .border_color(theme.border)
            .child(
                Button::new("forward")
                    .primary()
                    .label("Forward")
                    .disabled(selected.is_none())
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(id) = this.state.read(cx).intercept.selected {
                            this.state
                                .update(cx, |s, cx| s.decide_intercept(id, Decision::Forward, cx));
                        }
                    })),
            )
            .child(
                Button::new("forward-all")
                    .label("Forward all")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state.update(cx, |s, cx| s.forward_all_intercepts(cx))
                    })),
            )
            .child(
                Button::new("forward-edited")
                    .primary()
                    .label("Forward edited")
                    .disabled(selected.is_none())
                    .on_click(cx.listener(|this, _, _, cx| {
                        let Some(id) = this.state.read(cx).intercept.selected else {
                            return;
                        };
                        let Some(item) =
                            this.state
                                .read(cx)
                                .intercept
                                .queue
                                .as_ref()
                                .and_then(|queue| {
                                    queue.pending().into_iter().find(|item| item.id == id)
                                })
                        else {
                            return;
                        };
                        let raw = this.editor.read(cx).raw_text(cx);
                        match crate::state::AppState::edited_decision(&raw, &item) {
                            Ok(decision) => this
                                .state
                                .update(cx, |s, cx| s.decide_intercept(id, decision, cx)),
                            Err(error) => this
                                .state
                                .update(cx, |s, _cx| s.intercept.error = Some(error)),
                        }
                    })),
            )
            .child(
                Button::new("drop")
                    .danger()
                    .label("Drop")
                    .disabled(selected.is_none())
                    .on_click(cx.listener(|this, _, _, cx| {
                        if let Some(id) = this.state.read(cx).intercept.selected {
                            this.state
                                .update(cx, |s, cx| s.decide_intercept(id, Decision::Drop, cx));
                        }
                    })),
            )
            .child(
                Button::new("drop-all")
                    .danger()
                    .label("Drop all")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state.update(cx, |s, cx| s.drop_all_intercepts(cx))
                    })),
            )
            .child(div().flex_1())
            .child(
                Button::new("intercept-response")
                    .label(if response_requested {
                        "Response held"
                    } else {
                        "Also intercept response"
                    })
                    .disabled(selected.is_none())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(id) = this.state.read(cx).intercept.selected {
                            this.state.update(cx, |s, cx| {
                                s.set_intercept_response(id, !response_requested, cx)
                            });
                        }
                    })),
            )
            .child(
                Button::new("requests")
                    .label(if queue.as_ref().is_some_and(|q| q.requests_enabled()) {
                        "Requests on"
                    } else {
                        "Requests off"
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state
                            .update(cx, |s, cx| s.toggle_intercept_requests(cx))
                    })),
            )
            .child(
                Button::new("responses")
                    .label(if queue.as_ref().is_some_and(|q| q.responses_enabled()) {
                        "Responses on"
                    } else {
                        "Responses off"
                    })
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state
                            .update(cx, |s, cx| s.toggle_intercept_responses(cx))
                    })),
            );
        v_flex()
            .size_full()
            .child(page_header(
                gpui_kit::assets::IconName::Hand,
                "Intercept",
                "Pause, edit, forward or drop traffic",
                cx,
            ))
            .child(
                h_flex().flex_1().min_h_0().child(list).child(
                    v_flex()
                        .flex_1()
                        .min_w_0()
                        .h_full()
                        .child(actions)
                        .child(div().px_4().py_2().child(Input::new(&self.filter).small()))
                        .child(self.editor.clone()),
                ),
            )
            .into_any_element()
    }
}
