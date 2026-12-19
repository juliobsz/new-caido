use super::*;
use crate::state::history::Inspection;
use std::sync::Arc;
use workbench_core::{ExchangeId, ExchangeSummary};

/// Independent request/response pane reused below the Target and Logger tables.
pub(crate) struct Inspector {
    pub selection: Entity<Inspection>,
    request: Entity<MessageEditor>,
    response: Entity<MessageEditor>,
    revision: u64,
    _observe: Subscription,
}
impl Inspector {
    pub fn new<T: 'static>(window: &mut Window, cx: &mut Context<T>) -> Self {
        let selection = cx.new(|_| Inspection::default());
        let mut editor = |id, title| cx.new(|cx| MessageEditor::new(id, title, false, window, cx));
        Self {
            request: editor("inspect-req", "Request"),
            response: editor("inspect-resp", "Response"),
            revision: 0,
            _observe: cx.observe(&selection, |_, _, cx| cx.notify()),
            selection,
        }
    }
    pub fn show(&self, id: Option<ExchangeId>, cx: &mut App) {
        self.selection.update(cx, |s, cx| s.show(id, cx));
    }
    pub fn id(&self, cx: &App) -> Option<ExchangeId> {
        self.selection.read(cx).id
    }

    pub fn render(&mut self, window: &mut Window, cx: &mut App) -> Div {
        let s = self.selection.read(cx);
        if self.revision != s.revision {
            self.revision = s.revision;
            let req = s
                .detail
                .as_ref()
                .map(|(d, body, _)| message_of(d, &d.request, body));
            let resp = s
                .detail
                .as_ref()
                .and_then(|(d, _, body)| d.response.as_ref().map(|r| message_of(d, r, body)));
            self.request
                .update(cx, |e, cx| e.set_message(req, window, cx));
            self.response
                .update(cx, |e, cx| e.set_message(resp, window, cx));
        }
        let s = self.selection.read(cx);
        let theme = cx.theme();
        let bar = h_flex()
            .h_9()
            .px_3()
            .gap_2()
            .text_xs()
            .border_b_1()
            .border_color(theme.border)
            .text_color(theme.muted_foreground);
        let bar = if let Some((detail, _, _)) = &s.detail {
            let row = &detail.summary;
            bar.child(method_tag(&row.method))
                .child(status_tag(row.status_code))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .font_family(theme.mono_font_family.clone())
                        .text_color(theme.foreground)
                        .child(format!("{}{}", row.authority, row.path)),
                )
                .child(format!("{}  ·  #{}", row.source, row.seq))
        } else if let Some(e) = &s.error {
            bar.text_color(theme.danger).child(e.clone())
        } else {
            bar.child(if s.id.is_some() {
                "Loading exchange…"
            } else {
                "Select an exchange to inspect its messages."
            })
        };
        v_flex()
            .size_full()
            .border_t_1()
            .border_color(theme.border)
            .child(bar)
            .child(
                h_resizable("inspect-messages")
                    .child(resizable_panel().child(self.request.clone()))
                    .child(
                        resizable_panel().child(
                            div()
                                .size_full()
                                .border_l_1()
                                .border_color(theme.border)
                                .child(self.response.clone()),
                        ),
                    ),
            )
    }
}

pub(crate) struct Results {
    pub table: Entity<TableState<ExchangeTable>>,
    pub inspector: Inspector,
    _events: Subscription,
}
impl Results {
    pub fn new<T: 'static>(logger: bool, window: &mut Window, cx: &mut Context<T>) -> Self {
        let table = ExchangeTable::subset(AppState::global(cx), logger, window, cx);
        let inspector = Inspector::new(window, cx);
        let selection = inspector.selection.clone();
        let events = cx.subscribe(&table, move |_, table, event: &TableEvent, cx| {
            if let TableEvent::SelectRow(row) = event
                && let Some(id) = table.read(cx).delegate().row(*row, cx).map(|r| r.id)
                && selection.read(cx).id != Some(id)
            {
                selection.update(cx, |s, cx| s.show(Some(id), cx));
            }
        });
        Self {
            table,
            inspector,
            _events: events,
        }
    }
    pub fn set(&self, rows: Vec<Arc<ExchangeSummary>>, reset: bool, cx: &mut App) {
        let selected = self.inspector.id(cx);
        let id = selected
            .filter(|id| !reset && rows.iter().any(|r| r.id == *id))
            .or_else(|| rows.first().map(|r| r.id));
        if id != selected
            || reset
            || self
                .inspector
                .selection
                .read(cx)
                .detail
                .as_ref()
                .is_some_and(|(d, _, _)| d.summary.state == workbench_core::ExchangeState::Active)
        {
            self.inspector.show(id, cx);
        }
        ExchangeTable::set_rows(&self.table, rows, id, cx);
        if reset {
            self.table.update(cx, |t, cx| t.scroll_to_row(0, cx));
        }
    }
    pub fn render(&mut self, window: &mut Window, cx: &mut App) -> impl IntoElement + use<> {
        v_resizable("traffic-split")
            .child(
                resizable_panel()
                    .size(px(310.))
                    .child(ExchangeTable::render(&self.table)),
            )
            .child(resizable_panel().child(self.inspector.render(window, cx)))
    }
}

pub fn ensure_traffic(state: &Entity<AppState>, cx: &mut App) {
    state.update(cx, |s, cx| s.ensure_traffic(cx));
}

pub fn traffic_error(state: &Entity<AppState>, cx: &App) -> Option<Div> {
    let error = state.read(cx).traffic.error.clone()?;
    let state = state.clone();
    Some(
        h_flex()
            .px_3()
            .gap_2()
            .child(inline_message(MessageKind::Error, error, cx))
            .child(
                Button::new("retry")
                    .small()
                    .label("Retry")
                    .on_click(move |_, _, cx| {
                        state.update(cx, |s, cx| s.refresh_traffic(true, cx))
                    }),
            ),
    )
}
