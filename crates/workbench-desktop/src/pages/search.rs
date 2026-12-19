//! Full-project literal and regex search, with virtualized streaming hits.
use super::{PageId, history::inspect::Inspector};
use crate::{
    state::AppState,
    widgets::{MessageKind, empty_state, format_bytes, inline_message, page_header},
};
use gpui_kit::component::{
    ActiveTheme, Disableable, Sizable,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputEvent, InputState},
    menu::{DropdownMenu, PopupMenuItem},
    resizable_panel,
    table::{Column, DataTable, TableDelegate, TableEvent, TableState},
    v_flex, v_resizable,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use workbench_core::tools::query::{Part, SearchOptions, Side};

pub fn build(_: PageId, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| SearchPage::new(window, cx)).into()
}
pub(crate) struct Hits(Entity<AppState>);
impl TableDelegate for Hits {
    fn columns_count(&self, _: &App) -> usize {
        5
    }
    fn rows_count(&self, cx: &App) -> usize {
        self.0.read(cx).search.hits.len()
    }
    fn column(&self, col: usize, _: &App) -> Column {
        let (label, width) = [
            ("#", 64.),
            ("Request", 315.),
            ("Location", 150.),
            ("Offset", 76.),
            ("Match", 580.),
        ][col];
        Column::new(label, label).width(px(width))
    }
    fn cell_text(&self, row: usize, col: usize, cx: &App) -> String {
        let Some(m) = self.0.read(cx).search.hits.get(row) else {
            return String::new();
        };
        match col {
            0 => m.row.seq.to_string(),
            1 => format!("{} {}{}", m.row.method, m.row.authority, m.row.path),
            2 => format!("{:?} · {:?}", m.hit.side, m.hit.part),
            3 => m.hit.offset.to_string(),
            _ => m.hit.snippet.replace(['\n', '\r', '\t'], " "),
        }
    }
    fn render_td(
        &mut self,
        row: usize,
        col: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let text = self.cell_text(row, col, cx);
        let theme = cx.theme();
        let base = div()
            .text_xs()
            .truncate()
            .font_family(theme.mono_font_family.clone());
        if col == 4
            && let Some(m) = self.0.read(cx).search.hits.get(row)
        {
            let style = HighlightStyle {
                background_color: Some(theme.warning.opacity(0.35)),
                color: Some(theme.foreground),
                ..Default::default()
            };
            return base
                .child(StyledText::new(text).with_highlights([(m.hit.highlight.clone(), style)]));
        }
        base.when(col != 1, |d| d.text_color(theme.muted_foreground))
            .child(text)
    }
    fn render_empty(
        &mut self,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let search = &self.0.read(cx).search;
        let (title, hint) = if search.running {
            ("Searching…", "Results appear as messages are read.")
        } else if search.cancelled {
            (
                "Search cancelled",
                "Run the search again to scan all exchanges.",
            )
        } else {
            ("No matches", "Try another phrase or broaden the search.")
        };
        empty_state(PageId::Search.meta().icon, title, hint, cx)
    }
}

pub struct SearchPage {
    state: Entity<AppState>,
    pub(crate) input: Entity<InputState>,
    pub(crate) options: SearchOptions,
    pub(crate) table: Entity<TableState<Hits>>,
    pub(crate) inspector: Inspector,
    epoch: u64,
    _subscriptions: Vec<Subscription>,
}
impl SearchPage {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        let input = cx
            .new(|cx| InputState::new(window, cx).placeholder("Find text in headers and bodies…"));
        let table = cx.new(|cx| {
            TableState::new(Hits(state.clone()), window, cx)
                .sortable(false)
                .col_movable(false)
                .row_selectable(true)
        });
        let subscriptions = vec![
            cx.observe(&state, |this, _, cx| {
                this.table.update(cx, |_, cx| cx.notify());
                cx.notify();
            }),
            cx.subscribe(&input, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.run(cx);
                }
            }),
            cx.subscribe(&table, |this, _, event: &TableEvent, cx| {
                if let TableEvent::SelectRow(row) = event
                    && let Some(m) = this.state.read(cx).search.hits.get(*row)
                {
                    this.inspector.show(Some(m.hit.exchange_id), cx);
                }
            }),
        ];
        Self {
            epoch: state.read(cx).project_epoch,
            state,
            input,
            table,
            options: Default::default(),
            inspector: Inspector::new(window, cx),
            _subscriptions: subscriptions,
        }
    }
    pub(crate) fn run(&mut self, cx: &mut Context<Self>) {
        let text = self.input.read(cx).value().to_string();
        self.table.update(cx, |t, cx| {
            t.clear_selection(cx);
            t.scroll_to_row(0, cx);
        });
        self.inspector.show(None, cx);
        self.state
            .update(cx, |s, cx| s.start_global_search(text, self.options, cx));
    }
}
impl Render for SearchPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if self.epoch != self.state.read(cx).project_epoch {
            self.epoch = self.state.read(cx).project_epoch;
            self.options = SearchOptions::default();
            self.input.update(cx, |i, cx| i.set_value("", window, cx));
            self.inspector.show(None, cx);
        }
        let s = self.state.read(cx);
        let search = &s.search;
        let meta = PageId::Search.meta();
        let open = s.project_open();
        let side = match self.options.side {
            None => 0,
            Some(Side::Request) => 1,
            Some(Side::Response) => 2,
        };
        let part = match self.options.part {
            None => 0,
            Some(Part::Headers) => 1,
            Some(Part::Body) => 2,
        };
        let menu = |id,
                    labels: [&'static str; 3],
                    current: usize,
                    apply: fn(&mut SearchOptions, usize)| {
            let page = cx.entity();
            Button::new(id)
                .small()
                .outline()
                .dropdown_caret(true)
                .label(labels[current])
                .disabled(!open || search.running)
                .dropdown_menu(move |mut menu, _, _| {
                    for (i, label) in labels.into_iter().enumerate() {
                        let page = page.clone();
                        menu = menu.item(PopupMenuItem::new(label).checked(i == current).on_click(
                            move |_, _, cx| {
                                page.update(cx, |p, cx| {
                                    apply(&mut p.options, i);
                                    cx.notify();
                                })
                            },
                        ));
                    }
                    menu
                })
        };
        let mut page = v_flex()
            .size_full()
            .bg(cx.theme().background)
            .child(page_header(meta.icon, "Global Search", meta.summary, cx))
            .child(
                h_flex()
                    .px_4()
                    .py_2()
                    .gap_2()
                    .border_b_1()
                    .border_color(cx.theme().border)
                    .child(
                        div().flex_1().min_w_0().child(
                            Input::new(&self.input)
                                .small()
                                .cleanable(true)
                                .disabled(!open || search.running),
                        ),
                    )
                    .child(
                        Button::new("case")
                            .small()
                            .when(!self.options.case_sensitive, |b| b.outline())
                            .label("Match case")
                            .when(self.options.case_sensitive, |b| b.primary())
                            .disabled(!open || search.running)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.options.case_sensitive ^= true;
                                cx.notify();
                            })),
                    )
                    .child(
                        Button::new("regex")
                            .small()
                            .when(!self.options.regex, |b| b.outline())
                            .label("Regex")
                            .when(self.options.regex, |b| b.primary())
                            .disabled(!open || search.running)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.options.regex ^= true;
                                cx.notify();
                            })),
                    )
                    .child(menu(
                        "side",
                        ["Both directions", "Request", "Response"],
                        side,
                        |o, i| o.side = [None, Some(Side::Request), Some(Side::Response)][i],
                    ))
                    .child(menu(
                        "part",
                        ["Headers + body", "Headers", "Body"],
                        part,
                        |o, i| o.part = [None, Some(Part::Headers), Some(Part::Body)][i],
                    ))
                    .child(
                        Button::new("search")
                            .small()
                            .primary()
                            .disabled(!open)
                            .label(if search.running { "Cancel" } else { "Search" })
                            .on_click(cx.listener(|this, _, _, cx| {
                                if this.state.read(cx).search.running {
                                    this.state.update(cx, |s, cx| s.cancel_search(cx));
                                } else {
                                    this.run(cx);
                                }
                            })),
                    ),
            );
        if let Some(error) = &search.error {
            page = page.child(div().p_3().child(inline_message(
                MessageKind::Error,
                error.clone(),
                cx,
            )));
        }
        if !open || !search.started || search.error.is_some() {
            let (title, hint) = if open {
                (
                    "Search project traffic",
                    "Enter text or a regular expression, then press Enter to search all recorded messages.",
                )
            } else {
                ("No project open", "Open a project to search its traffic.")
            };
            return page.child(
                div()
                    .flex_1()
                    .child(empty_state(meta.icon, title, hint, cx)),
            );
        }
        let p = search.progress;
        let status = if search.cancelled {
            "Cancelled"
        } else if search.running {
            "Searching…"
        } else {
            "Complete"
        };
        page.child(
            h_flex()
                .px_4()
                .py_2()
                .text_xs()
                .text_color(cx.theme().muted_foreground)
                .child(format!(
                    "{status}   ·   {} matches   ·   {} / {} exchanges   ·   {} scanned in bodies",
                    search.hits.len(),
                    p.scanned,
                    p.total,
                    format_bytes(p.body_bytes)
                )),
        )
        .child(
            v_resizable("search-split")
                .child(
                    resizable_panel().size(px(275.)).child(
                        DataTable::new(&self.table)
                            .small()
                            .stripe(true)
                            .bordered(false),
                    ),
                )
                .child(resizable_panel().child(self.inspector.render(window, cx))),
        )
    }
}
