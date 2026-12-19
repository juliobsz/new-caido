//! The virtualized history table.
//!
//! The delegate reads rows straight from [`AppState`]'s paged browse
//! session: only resident pages have rows, and the table reports the rows
//! it shows so the state reads the pages (and row extras) they need. Row
//! selection and the context menu go back to the state; the table holds no
//! copy of the history.

use crate::state::filters::Layout;
use std::{ops::Range, sync::Arc};
use workbench_core::{ExchangeId, ExchangeSummary};

use gpui_kit::component::menu::{PopupMenu, PopupMenuItem};
use gpui_kit::component::table::{Column, DataTable, TableDelegate, TableState};
use gpui_kit::component::{ActiveTheme, Sizable, StyledExt, h_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use workbench_core::{ExchangeState, ScopeLabel};

use super::{
    annotation_swatch, format_bytes, format_time, method_color_name, status_color_name, text_color,
};
use crate::pages::PageId;
use crate::state::AppState;
use crate::state::send_to::ExchangeAction;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Col {
    Source,
    Custom(usize),
    Marker,
    Seq,
    Method,
    Host,
    Path,
    Status,
    Length,
    Mime,
    Time,
    Duration,
    Notes,
}

pub(crate) const COLUMNS: [Col; 12] = [
    Col::Marker,
    Col::Seq,
    Col::Method,
    Col::Host,
    Col::Path,
    Col::Status,
    Col::Length,
    Col::Mime,
    Col::Time,
    Col::Duration,
    Col::Notes,
    Col::Source,
];

impl Col {
    pub fn name(self) -> &'static str {
        match self {
            Self::Marker => "Markers",
            Self::Seq => "#",
            Self::Method => "Method",
            Self::Host => "Host",
            Self::Path => "Path",
            Self::Status => "Status",
            Self::Length => "Length",
            Self::Mime => "MIME",
            Self::Time => "Time",
            Self::Duration => "Duration",
            Self::Notes => "Notes",
            Self::Source => "Source",
            Self::Custom(_) => "Custom",
        }
    }
}

/// Table delegate over the open project's history.
pub struct ExchangeTable {
    state: Entity<AppState>,
    columns: Vec<Col>,
    layout: Layout,
    rows: Option<Vec<Arc<ExchangeSummary>>>,
}

impl ExchangeTable {
    pub fn new(state: Entity<AppState>) -> Self {
        Self {
            state,
            columns: COLUMNS.to_vec(),
            layout: Layout::default(),
            rows: None,
        }
    }

    pub fn sync_layout(table: &Entity<TableState<Self>>, cx: &mut App) {
        let delegate = table.read(cx).delegate();
        let layout = &delegate.state.read(cx).columns.layout;
        if *layout == delegate.layout {
            return;
        }
        let layout = layout.clone();
        let mut columns: Vec<_> = COLUMNS
            .into_iter()
            .filter(|c| !layout.hidden.contains(c.name()))
            .collect();
        let position = columns
            .iter()
            .position(|c| *c == Col::Length)
            .unwrap_or(columns.len().min(6));
        columns.splice(
            position..position,
            (0..layout.custom.len()).map(Col::Custom),
        );
        table.update(cx, |t, cx| {
            t.delegate_mut().columns = columns;
            t.delegate_mut().layout = layout;
            t.refresh(cx);
        });
    }

    pub fn subset(
        state: Entity<AppState>,
        logger: bool,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<TableState<Self>> {
        use Col::*;
        let columns = if logger {
            vec![Seq, Time, Source, Method, Host, Path, Status, Duration]
        } else {
            vec![Seq, Method, Path, Status, Host, Source, Duration]
        };
        cx.new(|cx| {
            TableState::new(
                Self {
                    state,
                    columns,
                    layout: Layout::default(),
                    rows: Some(Vec::new()),
                },
                window,
                cx,
            )
            .sortable(false)
            .col_movable(false)
            .row_selectable(true)
        })
    }

    pub fn set_rows(
        table: &Entity<TableState<Self>>,
        rows: Vec<Arc<ExchangeSummary>>,
        selected: Option<ExchangeId>,
        cx: &mut App,
    ) {
        let ix = selected.and_then(|id| rows.iter().position(|r| r.id == id));
        table.update(cx, |t, cx| {
            t.delegate_mut().rows = Some(rows);
            if let Some(ix) = ix {
                if t.selected_row() != Some(ix) {
                    t.set_selected_row(ix, cx);
                }
            } else {
                t.clear_selection(cx);
            }
            cx.notify();
        });
    }

    pub fn row<'a>(&'a self, row: usize, cx: &'a App) -> Option<&'a ExchangeSummary> {
        if let Some(rows) = &self.rows {
            rows.get(row).map(AsRef::as_ref)
        } else {
            self.state.read(cx).history_row(row)
        }
    }

    /// The table entity for `state`.
    pub fn build(
        state: Entity<AppState>,
        window: &mut Window,
        cx: &mut App,
    ) -> Entity<TableState<ExchangeTable>> {
        cx.new(|cx| {
            TableState::new(Self::new(state), window, cx)
                .sortable(false)
                .col_movable(false)
                .row_selectable(true)
        })
    }

    pub fn render(state: &Entity<TableState<ExchangeTable>>) -> DataTable<ExchangeTable> {
        DataTable::new(state)
            .small()
            .stripe(true)
            .bordered(false)
            .accessibility_label("HTTP history")
    }
}

fn cell_text_of(table: &ExchangeTable, row: usize, col: Col, cx: &App) -> Option<String> {
    let state = table.state.read(cx);
    let summary = table.row(row, cx)?;
    let extra = state.extras.get(summary.id);
    Some(match col {
        Col::Custom(i) => state
            .columns
            .values
            .get(&summary.id)
            .and_then(|v| v.get(i))
            .cloned()
            .unwrap_or_default(),
        Col::Source => summary.source.clone(),
        Col::Marker => String::new(),
        Col::Seq => summary.seq.to_string(),
        Col::Method => summary.method.clone(),
        Col::Host => summary.authority.clone(),
        Col::Path => summary.path.clone(),
        Col::Status => summary
            .status_code
            .map_or_else(|| state_label(summary.state).to_string(), |s| s.to_string()),
        Col::Length => extra
            .and_then(|e| e.length)
            .map_or_else(String::new, format_bytes),
        Col::Mime => extra
            .and_then(|e| e.mime.clone())
            .map(|m| short_mime(&m))
            .unwrap_or_default(),
        Col::Time => format_time(summary.started_at_ms),
        Col::Duration => summary
            .duration_ms
            .map_or_else(String::new, |d| format!("{d} ms")),
        Col::Notes => extra.and_then(|e| e.note.clone()).unwrap_or_default(),
    })
}

fn state_label(state: ExchangeState) -> &'static str {
    match state {
        ExchangeState::Active => "…",
        ExchangeState::Complete => "—",
        _ => workbench_core::browse::exchange_state_label(state),
    }
}

/// `application/json` → `json`, `text/html` → `html`.
fn short_mime(mime: &str) -> String {
    let sub = mime.rsplit('/').next().unwrap_or(mime);
    let sub = sub.rsplit('+').next().unwrap_or(sub);
    sub.strip_prefix("x-").unwrap_or(sub).to_string()
}

impl TableDelegate for ExchangeTable {
    fn columns_count(&self, _: &App) -> usize {
        self.columns.len()
    }

    fn rows_count(&self, cx: &App) -> usize {
        self.rows
            .as_ref()
            .map_or_else(|| self.state.read(cx).history_len(), Vec::len)
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        match self.columns[col_ix] {
            Col::Custom(i) => {
                Column::new(format!("custom-{i}"), self.layout.custom[i].name.clone())
                    .width(px(155.))
            }
            Col::Source => Column::new("source", "Source").width(px(100.)),
            Col::Marker => Column::new("marker", "")
                .width(px(28.))
                .resizable(false)
                .p_0(),
            Col::Seq => Column::new("seq", "#").width(px(56.)).text_right(),
            Col::Method => Column::new("method", "Method").width(px(76.)),
            Col::Host => Column::new("host", "Host").width(px(190.)),
            Col::Path => Column::new("path", "Path").width(px(320.)),
            Col::Status => Column::new("status", "Status").width(px(64.)),
            Col::Length => Column::new("length", "Length").width(px(76.)).text_right(),
            Col::Mime => Column::new("mime", "MIME").width(px(92.)),
            Col::Time => Column::new("time", "Time").width(px(72.)),
            Col::Duration => Column::new("duration", "Duration")
                .width(px(76.))
                .text_right(),
            Col::Notes => Column::new("notes", "Notes").width(px(240.)),
        }
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let col = self.columns[col_ix];
        let state = self.state.read(cx);
        let theme = cx.theme();
        let font = theme.mono_font_family.clone();
        let Some(summary) = self.row(row_ix, cx) else {
            return h_flex()
                .w_full()
                .text_xs()
                .text_color(theme.muted_foreground)
                .when(col == Col::Path, |this| this.child("Loading…"));
        };
        let extra = state.extras.get(summary.id).cloned();
        let out_of_scope = state.scope_label(summary) == Some(ScopeLabel::Out);
        let marked = state.is_export_marked(summary.id);
        let fg = if out_of_scope {
            theme.muted_foreground
        } else {
            theme.foreground
        };
        let base = h_flex().w_full().min_w_0().text_xs().text_color(fg);
        match col {
            Col::Marker => base
                .h_full()
                .gap_1()
                .child(
                    div()
                        .w(px(3.))
                        .h(px(16.))
                        .rounded_sm()
                        .when_some(extra.as_ref().and_then(|e| e.color), |this, color| {
                            this.bg(annotation_swatch(color))
                        }),
                )
                .when(marked, |this| {
                    this.child(
                        div()
                            .size(px(7.))
                            .rounded_full()
                            .bg(theme.primary)
                            .id("mark")
                            .tooltip(|window, cx| {
                                gpui_kit::component::tooltip::Tooltip::new("Marked for export")
                                    .build(window, cx)
                            }),
                    )
                }),
            Col::Seq => base
                .justify_end()
                .font_family(font)
                .text_color(theme.muted_foreground)
                .child(summary.seq.to_string()),
            Col::Method => base
                .font_family(font)
                .font_semibold()
                .text_color(if out_of_scope {
                    theme.muted_foreground
                } else {
                    text_color(method_color_name(&summary.method), cx)
                })
                .child(summary.method.clone()),
            Col::Host => base
                .font_family(font)
                .truncate()
                .child(summary.authority.clone()),
            Col::Path => base
                .font_family(font)
                .truncate()
                .child(summary.path.clone()),
            Col::Status => {
                let label = cell_text_of(self, row_ix, col, cx).unwrap_or_default();
                let color = if summary.status_code.is_some() {
                    text_color(status_color_name(summary.status_code), cx)
                } else if matches!(
                    summary.state,
                    ExchangeState::Failed | ExchangeState::Interrupted
                ) {
                    theme.danger
                } else {
                    theme.muted_foreground
                };
                base.font_family(font)
                    .font_semibold()
                    .text_color(color)
                    .child(label)
            }
            Col::Length | Col::Duration => base
                .justify_end()
                .font_family(font)
                .text_color(theme.muted_foreground)
                .child(cell_text_of(self, row_ix, col, cx).unwrap_or_default()),
            Col::Mime | Col::Time | Col::Source | Col::Custom(_) => base
                .text_color(theme.muted_foreground)
                .truncate()
                .child(cell_text_of(self, row_ix, col, cx).unwrap_or_default()),
            Col::Notes => base
                .text_color(theme.muted_foreground)
                .truncate()
                .children(extra.and_then(|e| e.note)),
        }
    }

    fn cell_label(&self, row_ix: usize, col_ix: usize, cx: &App) -> Option<SharedString> {
        cell_text_of(self, row_ix, self.columns[col_ix], cx).map(Into::into)
    }

    fn cell_text(&self, row_ix: usize, col_ix: usize, cx: &App) -> String {
        cell_text_of(self, row_ix, self.columns[col_ix], cx).unwrap_or_default()
    }

    fn render_empty(
        &mut self,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let state = self.state.read(cx);
        let (title, description) = if !state.project_open() {
            (
                "No project open",
                "Create or open a project from the Projects page to see its history.",
            )
        } else if self.rows.is_some() {
            if state.traffic.loading {
                ("Reading traffic…", "Loading project exchanges.")
            } else {
                (
                    "No exchanges",
                    "Select a different group or capture more traffic.",
                )
            }
        } else if state.history_loading() {
            ("Loading history…", "Reading the newest exchanges.")
        } else if !state.filter_query.trim().is_empty() {
            (
                "No exchanges match the filter",
                "Clear or change the filter to see more exchanges.",
            )
        } else {
            (
                "No traffic yet",
                "Start the proxy on the Proxy page and point a browser or client at it.",
            )
        };
        super::empty_state(gpui_kit::assets::IconName::Inbox, title, description, cx)
    }

    fn visible_rows_changed(
        &mut self,
        visible_range: Range<usize>,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) {
        if self.rows.is_some() {
            return;
        }
        let state = self.state.clone();
        cx.defer(move |cx| {
            state.update(cx, |state, cx| state.show_history_rows(visible_range, cx));
        });
    }

    fn context_menu(
        &mut self,
        row_ix: usize,
        menu: PopupMenu,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> PopupMenu {
        let Some(summary) = self.row(row_ix, cx) else {
            return menu;
        };
        let id = summary.id;
        let marked = self.state.read(cx).is_export_marked(id);
        let item = |label: &'static str, action: ExchangeAction, state: &Entity<AppState>| {
            let state = state.clone();
            PopupMenuItem::new(label).on_click(move |_, _, cx| {
                state.update(cx, |state, cx| state.run_exchange_action(id, action, cx));
            })
        };
        let state = self.state.clone();
        let menu = collection_menu(menu, id, cx);
        if self.rows.is_some() {
            return menu.item(item("Copy URL", ExchangeAction::CopyUrl, &self.state));
        }
        menu.item(item(
            "Send to Replay",
            ExchangeAction::SendTo(PageId::Replay),
            &self.state,
        ))
        .item(item(
            "Send to Automate",
            ExchangeAction::SendTo(PageId::Automate),
            &self.state,
        ))
        .item(item(
            "Send to Comparer",
            ExchangeAction::SendTo(PageId::Comparer),
            &self.state,
        ))
        .item(item(
            "Send to Decoder",
            ExchangeAction::SendTo(PageId::Decoder),
            &self.state,
        ))
        .item(item(
            "Send to Scripts",
            ExchangeAction::SendTo(PageId::Scripts),
            &self.state,
        ))
        .item(item(
            "Send to Workflows",
            ExchangeAction::SendTo(PageId::Workflows),
            &self.state,
        ))
        .separator()
        .item(item("Copy URL", ExchangeAction::CopyUrl, &self.state))
        .item(item("Copy as cURL", ExchangeAction::CopyCurl, &self.state))
        .item(item(
            "Copy request",
            ExchangeAction::CopyRequest,
            &self.state,
        ))
        .item(item(
            "Copy response",
            ExchangeAction::CopyResponse,
            &self.state,
        ))
        .separator()
        .item(
            PopupMenuItem::new(if marked {
                "Unmark for export"
            } else {
                "Mark for export"
            })
            .on_click(move |_, _, cx| {
                state.update(cx, |state, cx| state.toggle_export_mark(id, cx));
            }),
        )
    }
}

pub(crate) fn collection_menu(menu: PopupMenu, id: ExchangeId, cx: &App) -> PopupMenu {
    let state = AppState::global(cx);
    let epoch = state.read(cx).project_epoch;
    menu.item(
        PopupMenuItem::new("Add to collection…")
            .disabled(state.read(cx).target_loading)
            .on_click(move |_, window, cx| {
                if state.read(cx).project_epoch == epoch {
                    crate::pages::organizer::add_dialog(id, window, cx);
                }
            }),
    )
    .separator()
}

#[cfg(test)]
mod tests {
    use super::short_mime;

    #[test]
    fn mime_types_are_shortened() {
        assert_eq!(short_mime("application/json"), "json");
        assert_eq!(short_mime("application/vnd.api+json"), "json");
        assert_eq!(
            short_mime("application/x-www-form-urlencoded"),
            "www-form-urlencoded"
        );
        assert_eq!(short_mime("text/html"), "html");
    }
}
