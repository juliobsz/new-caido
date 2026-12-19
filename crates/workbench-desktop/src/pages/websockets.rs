//! WebSocket History with live connection and message inspection.
use super::PageId;
use crate::state::AppState;
use crate::widgets::{format_bytes, format_time, page_header};
use gpui_kit::component::button::Button;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::{ActiveTheme, Sizable, StyledExt, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use workbench_core::websocket::{Direction, Opcode, StoredMessage, WsConnection};
use workbench_core::{EngineEvent, EngineEventRecv, ExchangeId};

pub fn build(_: PageId, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| WebSocketsPage::new(window, cx)).into()
}

#[derive(Default)]
struct WsData {
    connections: Vec<WsConnection>,
    messages: Vec<StoredMessage>,
    selected: Option<ExchangeId>,
    filter: String,
    error: Option<String>,
}

pub struct WebSocketsPage {
    state: Entity<AppState>,
    data: WsData,
    filter: Entity<InputState>,
    _task: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}
impl WebSocketsPage {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        let filter = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Filter host, path, source, opcode…")
        });
        let mut page = Self {
            state: state.clone(),
            data: Default::default(),
            filter: filter.clone(),
            _task: None,
            _subscriptions: vec![
                cx.observe(&state, |_, _, cx| cx.notify()),
                cx.subscribe(&filter, |this, input, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.data.filter = input.read(cx).value().to_string();
                        this.reload(cx);
                    }
                }),
            ],
        };
        page.reload(cx);
        page._task = Some(cx.spawn(async move |this, cx| {
            let Some(engine) = this
                .update(cx, |p, cx| p.state.update(cx, |s, _| s.engine()))
                .ok()
                .flatten()
            else {
                return;
            };
            let mut events = engine.subscribe();
            loop {
                match events.recv().await {
                    EngineEventRecv::Event(
                        EngineEvent::WebSocketConnected { .. }
                        | EngineEvent::WebSocketMessage { .. }
                        | EngineEvent::WebSocketClosed { .. },
                    ) => {
                        let _ = this.update(cx, |p, cx| p.reload(cx));
                    }
                    EngineEventRecv::Closed => break,
                    _ => {}
                }
            }
        }));
        page
    }
    fn reload(&mut self, cx: &mut Context<Self>) {
        let Some(engine) = self.state.update(cx, |s, _| s.engine()) else {
            return;
        };
        let filter = self.data.filter.clone();
        let selected = self.data.selected;
        let exec = cx.background_executor().clone();
        self._task = Some(cx.spawn(async move |this, cx| {
            let result = exec
                .spawn(async move {
                    let reader = engine.open_reader().map_err(|e| e.to_string())?;
                    let mut connections = reader
                        .websocket_connections(None, 200)
                        .map_err(|e| e.to_string())?;
                    connections.retain(|c| {
                        filter.is_empty()
                            || format!("{} {} {}", c.context.authority, c.context.path, c.source)
                                .to_lowercase()
                                .contains(&filter.to_lowercase())
                    });
                    let selected =
                        selected.or_else(|| connections.first().map(|c| c.context.exchange_id));
                    let messages = if let Some(id) = selected {
                        reader
                            .websocket_messages(id, None, 500)
                            .map_err(|e| e.to_string())?
                    } else {
                        vec![]
                    };
                    Ok::<_, String>((connections, messages, selected))
                })
                .await;
            let _ = this.update(cx, |p, cx| {
                match result {
                    Ok((c, m, s)) => {
                        p.data.connections = c;
                        p.data.messages = m;
                        p.data.selected = s;
                        p.data.error = None;
                    }
                    Err(e) => p.data.error = Some(e),
                }
                cx.notify();
            });
        }));
    }
    fn row(&self, c: &WsConnection, cx: &mut Context<Self>) -> impl IntoElement {
        let selected = self.data.selected == Some(c.context.exchange_id);
        let theme = cx.theme();
        let id = c.context.exchange_id;
        h_flex()
            .id(("ws-connection", id.as_i64() as u64))
            .gap_3()
            .px_3()
            .py_2()
            .cursor_pointer()
            .border_b_1()
            .border_color(theme.border)
            .when(selected, |x| x.bg(theme.accent.opacity(0.12)))
            .child(
                div()
                    .w(px(180.))
                    .truncate()
                    .text_xs()
                    .font_family(theme.mono_font_family.clone())
                    .child(c.context.authority.clone()),
            )
            .child(
                div()
                    .flex_1()
                    .truncate()
                    .text_xs()
                    .child(c.context.path.clone()),
            )
            .child(
                div()
                    .w(px(54.))
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(c.status.to_string()),
            )
            .child(
                div()
                    .w(px(62.))
                    .text_right()
                    .text_xs()
                    .child(c.message_count.to_string()),
            )
            .child(
                div()
                    .w(px(74.))
                    .text_right()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format_time(c.opened_ms)),
            )
            .child(
                div()
                    .w(px(62.))
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(c.source.clone()),
            )
            .on_click(cx.listener(move |this, _, _, cx| {
                this.data.selected = Some(id);
                this.reload(cx);
            }))
    }
}
impl Render for WebSocketsPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let rows: Vec<_> = {
            let connections = self.data.connections.clone();
            connections
                .iter()
                .map(|c| self.row(c, cx).into_any_element())
                .collect()
        };
        let theme = cx.theme();
        let meta = PageId::WebSockets.meta();
        let header = page_header(
            meta.icon,
            meta.title,
            "Captured upgrade connections with ordered messages",
            cx,
        )
        .child(
            Button::new("ws-reload")
                .small()
                .outline()
                .label("Refresh")
                .on_click(cx.listener(|this, _, _, cx| this.reload(cx))),
        );
        let search = h_flex()
            .gap_2()
            .px_4()
            .py_2()
            .border_b_1()
            .border_color(theme.border)
            .child(Input::new(&self.filter).small().flex_1());
        let connections = v_flex()
            .w(px(650.))
            .min_w_0()
            .h_full()
            .border_r_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_3()
                    .px_3()
                    .py_2()
                    .text_xs()
                    .font_semibold()
                    .text_color(theme.muted_foreground)
                    .child(div().w(px(180.)).child("HOST"))
                    .child(div().flex_1().child("PATH"))
                    .child(div().w(px(54.)).text_right().child("STATUS"))
                    .child(div().w(px(62.)).text_right().child("MESSAGES"))
                    .child(div().w(px(74.)).text_right().child("TIME"))
                    .child(div().w(px(62.)).child("SOURCE")),
            )
            .children(rows);
        let selected = self
            .data
            .connections
            .iter()
            .find(|c| Some(c.context.exchange_id) == self.data.selected);
        let detail = v_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .child(
                h_flex()
                    .px_4()
                    .py_2()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        div().flex_1().font_semibold().text_sm().child(
                            selected
                                .map(|c| format!("{}{}", c.context.authority, c.context.path))
                                .unwrap_or_else(|| "Select a WebSocket connection".into()),
                        ),
                    )
                    .child(
                        Button::new("ws-intercept")
                            .small()
                            .outline()
                            .label("Intercept"),
                    ),
            )
            .child(v_flex().flex_1().min_h_0().overflow_y_scrollbar().children(
                self.data.messages.iter().map(|m| {
                    let arrow = if m.direction == Direction::ToServer {
                        "↑"
                    } else {
                        "↓"
                    };
                    let op = match m.message.opcode {
                        Opcode::Text => "TEXT",
                        Opcode::Binary => "BINARY",
                        Opcode::Close => "CLOSE",
                        Opcode::Ping => "PING",
                        Opcode::Pong => "PONG",
                    };
                    h_flex()
                        .gap_3()
                        .px_4()
                        .py_2()
                        .border_b_1()
                        .border_color(theme.border)
                        .child(
                            div()
                                .w(px(18.))
                                .text_color(if m.direction == Direction::ToServer {
                                    theme.info
                                } else {
                                    theme.success
                                })
                                .child(arrow),
                        )
                        .child(div().w(px(54.)).text_xs().font_semibold().child(op))
                        .child(
                            div()
                                .w(px(60.))
                                .text_right()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(format_bytes(m.message.payload.len() as u64)),
                        )
                        .child(
                            div()
                                .w(px(72.))
                                .text_right()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(format_time(m.at_ms)),
                        )
                        .child(
                            div()
                                .flex_1()
                                .truncate()
                                .font_family(theme.mono_font_family.clone())
                                .text_xs()
                                .child(String::from_utf8_lossy(&m.message.payload).to_string()),
                        )
                        .when(m.edited(), |x| {
                            x.child(div().text_xs().text_color(theme.warning).child("edited"))
                        })
                }),
            ));
        v_flex().size_full().child(header).child(search).child(
            h_flex()
                .flex_1()
                .min_h_0()
                .children([connections.into_any_element(), detail.into_any_element()]),
        )
    }
}
