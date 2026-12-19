//! Severity-ordered project findings with evidence and analyst decisions.

use super::{PageId, results::Results};
use crate::{
    state::AppState,
    widgets::{empty_state, field_label, format_time, page_header, results::shell},
};
use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme, ColorName, Icon, Sizable, StyledExt,
        button::{Button, ButtonVariants},
        checkbox::Checkbox,
        h_flex,
        input::{
            Editor, EditorState, Input, InputEvent, InputState, RangeDecoration,
            RangeDecorationCollection, RangeDecorationStyle,
        },
        menu::{DropdownMenu, PopupMenuItem},
        resizable_panel,
        table::{Column, DataTable, TableDelegate, TableEvent, TableState},
        tag::Tag,
        v_flex, v_resizable,
    },
    prelude::*,
    *,
};
use workbench_core::tools::findings::{Evidence, Finding, Part, Severity, Status};

const LEVELS: [Severity; 5] = [
    Severity::Critical,
    Severity::High,
    Severity::Medium,
    Severity::Low,
    Severity::Info,
];
const STATUSES: [Status; 4] = [
    Status::New,
    Status::Confirmed,
    Status::FalsePositive,
    Status::Fixed,
];

fn status_name(status: Status) -> &'static str {
    match status {
        Status::New => "New",
        Status::Confirmed => "Confirmed",
        Status::FalsePositive => "False positive",
        Status::Fixed => "Fixed",
    }
}

fn color(level: Severity) -> ColorName {
    match level {
        Severity::Critical => ColorName::Rose,
        Severity::High => ColorName::Orange,
        Severity::Medium => ColorName::Amber,
        Severity::Low => ColorName::Sky,
        Severity::Info => ColorName::Gray,
    }
}

pub fn build(_: PageId, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| FindingsPage::new(window, cx)).into()
}

const COLUMNS: [(&str, f32); 9] = [
    ("", 38.),
    ("Severity", 91.),
    ("Title", 278.),
    ("Host", 154.),
    ("Path", 135.),
    ("Confidence", 104.),
    ("Status", 111.),
    ("Rule", 153.),
    ("Updated", 90.),
];

pub(crate) struct FindingsTable {
    results: Entity<Results>,
    pub ids: Vec<u64>,
}

impl FindingsTable {
    fn row<'a>(&self, row: usize, cx: &'a App) -> Option<&'a Finding> {
        self.results.read(cx).data.store.get(*self.ids.get(row)?)
    }
}

impl TableDelegate for FindingsTable {
    fn columns_count(&self, _: &App) -> usize {
        COLUMNS.len()
    }
    fn rows_count(&self, _: &App) -> usize {
        self.ids.len()
    }
    fn column(&self, col: usize, _: &App) -> Column {
        let (label, width) = COLUMNS[col];
        Column::new(if col == 0 { "marked" } else { label }, label).width(px(width))
    }
    fn cell_text(&self, row: usize, col: usize, cx: &App) -> String {
        let Some(f) = self.row(row, cx) else {
            return String::new();
        };
        match col {
            0 => format!("Finding {}", f.id),
            1 => format!("{:?}", f.severity),
            2 => f.title.clone(),
            3 => f.host.clone(),
            4 => f
                .url
                .split_once("://")
                .and_then(|(_, host)| host.find('/').map(|i| &host[i..]))
                .unwrap_or("/")
                .into(),
            5 => format!("{:?}", f.confidence),
            6 => status_name(f.status).into(),
            7 => f.rule_id.clone(),
            _ => format_time(f.updated_at),
        }
    }
    fn render_td(
        &mut self,
        row: usize,
        col: usize,
        _: &mut Window,
        cx: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let Some(f) = self.row(row, cx) else {
            return div().into_any_element();
        };
        let text = self.cell_text(row, col, cx);
        match col {
            0 => {
                let id = f.id;
                let results = self.results.clone();
                Checkbox::new(("mark-finding", row))
                    .small()
                    .checked(results.read(cx).data.marked.contains(&id))
                    .accessibility_label(format!("Include finding {id} in selection"))
                    .tooltip("Select for report")
                    .on_click(move |on, _, cx| {
                        results.update(cx, |s, cx| {
                            if *on {
                                s.data.marked.insert(id);
                            } else {
                                s.data.marked.remove(&id);
                            }
                            cx.notify();
                        })
                    })
                    .into_any_element()
            }
            1 => h_flex()
                .child(Tag::color(color(f.severity)).small().child(text))
                .into_any_element(),
            _ => div()
                .text_xs()
                .truncate()
                .when(col == 2, |d| d.font_medium())
                .when(matches!(col, 4 | 7 | 8), |d| {
                    d.font_family(cx.theme().mono_font_family.clone())
                        .text_color(cx.theme().muted_foreground)
                })
                .child(text)
                .into_any_element(),
        }
    }
}

pub(crate) struct FindingsPage {
    results: Entity<Results>,
    pub table: Entity<TableState<FindingsTable>>,
    host: Entity<InputState>,
    pub notes: Entity<InputState>,
    note_for: Option<u64>,
    epoch: u64,
    request: Entity<EditorState>,
    response: Entity<EditorState>,
    showing: Option<Evidence>,
    highlight: Option<RangeDecorationCollection>,
    _subscriptions: Vec<Subscription>,
}

impl FindingsPage {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let results = AppState::results(cx);
        let table = cx.new(|cx| {
            TableState::new(
                FindingsTable {
                    results: results.clone(),
                    ids: vec![],
                },
                window,
                cx,
            )
            .sortable(false)
            .col_movable(false)
            .row_selectable(true)
        });
        let host = cx.new(|cx| InputState::new(window, cx).placeholder("Filter by host"));
        let notes = cx.new(|cx| InputState::new(window, cx).placeholder("Add a triage note…"));
        let mut editor = || {
            cx.new(|cx| {
                EditorState::new(window, cx)
                    .language("text")
                    .soft_wrap(true)
                    .line_number(true)
                    .searchable(true)
            })
        };
        let request = editor();
        let response = editor();
        let subscriptions = vec![
            cx.observe(&results, |_, _, cx| cx.notify()),
            cx.subscribe(&table, |this, table, event: &TableEvent, cx| {
                if let TableEvent::SelectRow(row) = event
                    && let Some(&id) = table.read(cx).delegate().ids.get(*row)
                    && this.results.read(cx).data.selected != Some(id)
                {
                    this.results.update(cx, |s, cx| s.select(Some(id), cx));
                }
            }),
            cx.subscribe(&host, |this, input, event: &InputEvent, cx| {
                if matches!(event, InputEvent::Change) {
                    let host = input.read(cx).value().to_string();
                    this.results.update(cx, |s, cx| {
                        s.data.filter.host = host;
                        cx.notify();
                    });
                }
            }),
            cx.subscribe(&notes, |this, _, event: &InputEvent, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.save(None, cx);
                }
            }),
        ];
        Self {
            results,
            table,
            host,
            notes,
            note_for: None,
            epoch: 0,
            request,
            response,
            showing: None,
            highlight: None,
            _subscriptions: subscriptions,
        }
    }

    pub fn save(&mut self, status: Option<Status>, cx: &mut Context<Self>) {
        let Some(id) = self.note_for else { return };
        let notes = self.notes.read(cx).value().to_string();
        self.results.update(cx, |s, cx| {
            if let Some(f) = s.data.store.get(id) {
                s.triage(id, status.unwrap_or(f.status), notes, cx);
            }
        });
    }

    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = self.results.read(cx);
        if state.epoch != self.epoch {
            self.epoch = state.epoch;
            self.note_for = None;
            self.host
                .update(cx, |input, cx| input.set_value("", window, cx));
        }
        let data = &self.results.read(cx).data;
        let ids = data
            .rows()
            .into_iter()
            .filter(|f| data.filter.matches(f))
            .map(|f| f.id)
            .collect::<Vec<_>>();
        let row = data
            .selected
            .and_then(|id| ids.iter().position(|&n| n == id));
        if data.selected.is_some() && row.is_none() {
            self.results.update(cx, |s, cx| s.select(None, cx));
        }
        self.table.update(cx, |table, cx| {
            if table.delegate().ids != ids {
                table.delegate_mut().ids = ids;
                table.refresh(cx);
            }
            if table.selected_row() != row {
                if let Some(row) = row {
                    table.set_selected_row(row, cx)
                } else {
                    table.clear_selection(cx)
                }
            }
        });
        let data = &self.results.read(cx).data;
        if self.note_for != data.selected {
            self.note_for = data.selected;
            let notes = data
                .selected
                .and_then(|id| data.store.get(id))
                .map(|f| f.notes.clone())
                .unwrap_or_default();
            self.notes
                .update(cx, |input, cx| input.set_value(notes, window, cx));
        }
        let data = &self.results.read(cx).data;
        if data.evidence.is_none() {
            self.showing = None;
        }
        if let (Some(item), Some(Ok((request, response)))) = (&data.evidence, &data.messages)
            && self.showing.as_ref() != Some(item)
        {
            self.showing = Some(item.clone());
            let item = item.clone();
            let pair = [
                (&self.request, request.clone(), true),
                (&self.response, response.clone(), false),
            ];
            if let Some(old) = self.highlight.take() {
                old.dispose(cx);
            }
            for (editor, text, request) in pair {
                let highlight = evidence_range(&item, request, &text);
                let text = text.replace("\r\n", "\n");
                editor.update(cx, |e, cx| {
                    e.set_value(text, window, cx);
                    if let Some(range) = highlight {
                        e.set_selected_range(range.clone(), cx);
                        let color = ColorName::Amber.scale(500);
                        let fill = RangeDecoration::new(range.clone())
                            .with_style(RangeDecorationStyle::Fill)
                            .with_color(color.opacity(0.30));
                        let frame = RangeDecoration::new(range).with_color(color);
                        let marks = e.create_range_decorations_collection(vec![fill, frame], cx);
                        self.highlight = Some(marks);
                    }
                });
            }
        }
    }

    fn filters(&self, cx: &Context<Self>) -> Div {
        let results = self.results.clone();
        let state = results.read(cx);
        let filter = &state.data.filter;
        let status = filter.status.map_or("All statuses", status_name);
        let severity = filter
            .severity
            .map_or_else(|| "All severities".to_owned(), |v| format!("{v:?}"));
        let app = state.app.clone();
        let marks = state.data.marked.len();
        let count = self.table.read(cx).delegate().ids.len();
        let total = state.data.store.len();
        let for_menu = results.clone();
        h_flex()
            .gap_2()
            .px_4()
            .py_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                div().w(px(250.)).child(
                    Input::new(&self.host)
                        .small()
                        .prefix(Icon::new(IconName::ListFilter).small())
                        .cleanable(true),
                ),
            )
            .child(
                Button::new("severity")
                    .small()
                    .outline()
                    .label(severity)
                    .dropdown_caret(true)
                    .dropdown_menu(move |mut menu, _, _| {
                        for level in std::iter::once(None).chain(LEVELS.map(Some)) {
                            let results = for_menu.clone();
                            menu = menu.item(
                                PopupMenuItem::new(level.map_or_else(
                                    || "All severities".to_owned(),
                                    |v| format!("{v:?}"),
                                ))
                                .on_click(move |_, _, cx| {
                                    results.update(cx, |s, cx| {
                                        s.data.filter.severity = level;
                                        cx.notify();
                                    })
                                }),
                            );
                        }
                        menu
                    }),
            )
            .child(
                Button::new("status")
                    .small()
                    .outline()
                    .label(status)
                    .dropdown_caret(true)
                    .dropdown_menu(move |mut menu, _, _| {
                        for status in std::iter::once(None).chain(STATUSES.map(Some)) {
                            let results = results.clone();
                            menu = menu.item(
                                PopupMenuItem::new(status.map_or("All statuses", status_name))
                                    .on_click(move |_, _, cx| {
                                        results.update(cx, |s, cx| {
                                            s.data.filter.status = status;
                                            cx.notify();
                                        })
                                    }),
                            );
                        }
                        menu
                    }),
            )
            .child(
                div()
                    .flex_1()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(format!("{count} of {total}")),
            )
            .when(marks > 0, |row| {
                row.child(
                    Button::new("clear")
                        .ghost()
                        .small()
                        .label(format!("Clear {marks} marked"))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.results.update(cx, |s, cx| {
                                s.data.marked.clear();
                                cx.notify();
                            })
                        })),
                )
            })
            .child(
                Button::new("reports")
                    .small()
                    .outline()
                    .icon(Icon::new(IconName::FileText))
                    .label("Reports")
                    .on_click(move |_, _, cx| {
                        app.update(cx, |s, cx| s.navigate(PageId::Reports, cx))
                    }),
            )
    }

    fn detail(&self, f: &Finding, cx: &Context<Self>) -> Div {
        let data = &self.results.read(cx).data;
        let theme = cx.theme();
        let id = f.id;
        let top = h_flex()
            .flex_shrink_0()
            .gap_2()
            .px_4()
            .py_2()
            .border_b_1()
            .border_color(theme.border)
            .child(
                Tag::color(color(f.severity))
                    .small()
                    .child(format!("{:?}", f.severity)),
            )
            .child(
                div()
                    .flex_1()
                    .truncate()
                    .text_sm()
                    .font_semibold()
                    .child(format!("#{id}  {}", f.title)),
            )
            .when(data.evidence.is_some(), |bar| {
                bar.child(
                    Button::new("back")
                        .small()
                        .outline()
                        .label("Back to finding")
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.results.update(cx, |s, cx| s.select(Some(id), cx))
                        })),
                )
            })
            .child(
                Button::new("close")
                    .small()
                    .ghost()
                    .icon(Icon::new(IconName::X))
                    .tooltip("Close detail")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.results.update(cx, |s, cx| s.select(None, cx))
                    })),
            );
        let pane = v_flex()
            .size_full()
            .border_t_1()
            .border_color(theme.border)
            .child(top);
        if let Some(item) = &data.evidence {
            let body = match &data.messages {
                None => {
                    empty_state(IconName::Clock, "Loading exchange…", "", cx).into_any_element()
                }
                Some(Err(e)) => empty_state(
                    IconName::TriangleAlert,
                    "Could not load exchange",
                    e.clone(),
                    cx,
                )
                .into_any_element(),
                Some(Ok(_)) => h_flex()
                    .items_stretch()
                    .flex_1()
                    .min_h_0()
                    .children(
                        [("Request", &self.request), ("Response", &self.response)].map(
                            |(label, editor)| {
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .border_r_1()
                                    .border_color(theme.border)
                                    .child(div().px_3().py_1().child(field_label(label, cx)))
                                    .child(
                                        Editor::new(editor)
                                            .appearance(false)
                                            .small()
                                            .readonly(true)
                                            .h_full(),
                                    )
                            },
                        ),
                    )
                    .into_any_element(),
            };
            return pane
                .child(
                    div()
                        .px_4()
                        .py_2()
                        .bg(theme.muted)
                        .text_xs()
                        .child(evidence_label(item)),
                )
                .child(body);
        }
        let info = v_flex()
            .id("finding-info")
            .flex_1()
            .min_w_0()
            .p_4()
            .gap_2()
            .overflow_y_scroll()
            .text_sm()
            .child(field_label("Resource", cx))
            .child(
                div()
                    .text_xs()
                    .font_family(theme.mono_font_family.clone())
                    .child(f.url.clone()),
            )
            .child(field_label("Description", cx))
            .child(or_dash(&f.description))
            .child(field_label("Remediation", cx))
            .child(or_dash(&f.remediation))
            .child(field_label("References", cx))
            .when_some(f.cwe, |d, cwe| d.child(format!("CWE-{cwe}")))
            .children(f.references.iter().cloned())
            .when(f.references.is_empty() && f.cwe.is_none(), |d| d.child("—"));
        let evidence = v_flex()
            .id("evidence")
            .flex_1()
            .min_w_0()
            .border_l_1()
            .border_color(theme.border)
            .p_4()
            .gap_2()
            .overflow_y_scroll()
            .child(field_label(format!("Evidence · {}", f.evidence.len()), cx))
            .when(f.evidence.is_empty(), |d| d.child("No linked exchanges"))
            .children(f.evidence.iter().cloned().enumerate().map(|(i, item)| {
                let label = evidence_label(&item);
                v_flex()
                    .gap_1()
                    .items_start()
                    .child(
                        Button::new(("evidence", i))
                            .small()
                            .outline()
                            .label(format!("Exchange #{}", item.exchange_id))
                            .tooltip(label.clone())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.results
                                    .update(cx, |s, cx| s.open_evidence(item.clone(), cx))
                            })),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(label),
                    )
            }));
        let view = cx.weak_entity();
        let triage = v_flex()
            .id("triage-pane")
            .overflow_y_scroll()
            .w(px(310.))
            .p_4()
            .gap_2()
            .border_l_1()
            .border_color(theme.border)
            .child(field_label("Status", cx))
            .child(
                Button::new("triage")
                    .small()
                    .outline()
                    .label(status_name(f.status))
                    .dropdown_caret(true)
                    .dropdown_menu(move |mut menu, _, _| {
                        for status in STATUSES {
                            let view = view.clone();
                            menu = menu.item(PopupMenuItem::new(status_name(status)).on_click(
                                move |_, _, cx| {
                                    view.update(cx, |this, cx| this.save(Some(status), cx)).ok();
                                },
                            ));
                        }
                        menu
                    }),
            )
            .child(field_label("Notes", cx))
            .child(Input::new(&self.notes).small())
            .child(
                Button::new("save-note")
                    .small()
                    .primary()
                    .label(if data.saving {
                        "Saving…"
                    } else {
                        "Save note"
                    })
                    .on_click(cx.listener(|this, _, _, cx| this.save(None, cx))),
            )
            .child(field_label(
                format!("Updated {}", crate::widgets::format_datetime(f.updated_at)),
                cx,
            ))
            .child(field_label(
                format!("{} · v{}", f.rule_id, f.rule_version),
                cx,
            ));
        pane.child(
            h_flex()
                .items_stretch()
                .flex_1()
                .min_h_0()
                .child(info)
                .child(evidence)
                .child(triage),
        )
    }
}

fn or_dash(value: &str) -> String {
    if value.is_empty() {
        "—".into()
    } else {
        value.into()
    }
}

fn evidence_label(item: &Evidence) -> String {
    let part = match &item.part {
        Part::RequestUrl => "Request URL".to_owned(),
        Part::ResponseStatus => "Response status".into(),
        Part::RequestHeader { name, .. } => format!("Request · {name}"),
        Part::ResponseHeader { name, .. } => format!("Response · {name}"),
        Part::RequestBody => "Request body".into(),
        Part::ResponseBody => "Response body".into(),
        Part::MissingHeader(name) => format!("Missing {name}"),
    };
    format!("{part} · {}", item.snippet)
}

fn evidence_range(item: &Evidence, request: bool, text: &str) -> Option<std::ops::Range<usize>> {
    let (head, body) = text.split_once("\r\n\r\n")?;
    let (base, part) = match &item.part {
        Part::ResponseBody if !request => (head.len() + 4, body),
        Part::RequestBody if request => (head.len() + 4, body),
        Part::RequestHeader { name, index } | Part::ResponseHeader { name, index }
            if request == matches!(item.part, Part::RequestHeader { .. }) =>
        {
            let line = head.lines().nth(index.checked_add(1)?)?;
            let (key, value) = line.split_once(": ")?;
            if !key.eq_ignore_ascii_case(name) {
                return None;
            }
            let offset = head
                .split("\r\n")
                .take(index + 1)
                .map(|s| s.len() + 2)
                .sum::<usize>();
            (offset + key.len() + 2, value)
        }
        Part::ResponseStatus if !request => {
            let (_, rest) = head.lines().next()?.split_once(' ')?;
            (
                head.len() - head.split_once(' ')?.1.len(),
                rest.split_whitespace().next()?,
            )
        }
        _ => return None,
    };
    let range = item.range.clone().unwrap_or(0..part.len());
    part.get(range.clone())?;
    // GPUI shows LF line endings. Count removed bytes only after validating
    // the original byte offsets, and skip locations after lossy decoding.
    let start = base + range.start;
    let end = base + range.end;
    if text[..end].contains(char::REPLACEMENT_CHARACTER) {
        return None;
    }
    let normalized = |offset| offset - text[..offset].matches("\r\n").count();
    Some(normalized(start)..normalized(end))
}

impl Render for FindingsPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync(window, cx);
        let base = match shell(PageId::Findings, &self.results, cx) {
            Ok(v) => v,
            Err(blank) => return blank,
        };
        let state = self.results.read(cx);
        let data = &state.data;
        let meta = PageId::Findings.meta();
        let mut counts = [0; 5];
        for f in data.rows() {
            counts[f.severity as usize] += 1;
        }
        let header =
            page_header(meta.icon, meta.title, meta.summary, cx).children(LEVELS.map(|level| {
                Tag::color(color(level))
                    .small()
                    .child(format!("{level:?}  {}", counts[level as usize]))
            }));
        let app = state.app.clone();
        let base = base.child(header);
        if data.store.is_empty() {
            return base
                .child(
                    empty_state(
                        meta.icon,
                        "No findings yet",
                        "Run a passive scan to review the traffic in this project.",
                        cx,
                    )
                    .child(
                        Button::new("scanner")
                            .small()
                            .primary()
                            .label("Open scanner")
                            .on_click(move |_, _, cx| {
                                app.update(cx, |s, cx| s.navigate(PageId::Scanner, cx))
                            }),
                    ),
                )
                .into_any_element();
        }
        let base = base.child(self.filters(cx));
        if self.table.read(cx).delegate().ids.is_empty() {
            return base
                .child(empty_state(
                    IconName::ListFilter,
                    "No matches",
                    "Change the host, severity or status filter.",
                    cx,
                ))
                .into_any_element();
        }
        let table = DataTable::new(&self.table)
            .small()
            .stripe(true)
            .bordered(false)
            .accessibility_label("Project findings");
        if let Some(f) = data.selected.and_then(|id| data.store.get(id)) {
            base.child(
                v_resizable("findings-split")
                    .child(resizable_panel().size(px(335.)).child(table))
                    .child(resizable_panel().child(self.detail(f, cx))),
            )
            .into_any_element()
        } else {
            base.child(div().flex_1().min_h_0().child(table))
                .into_any_element()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{Evidence, Part, evidence_range};
    #[test]
    fn evidence_highlights_exact_bytes_after_line_ending_conversion() {
        let raw = "HTTP/1.1 200 OK\r\nX-Test: one\r\nX-Test: two\r\n\r\nline one\r\nline two";
        let display = raw.replace("\r\n", "\n");
        let mut item = Evidence {
            exchange_id: 1,
            part: Part::ResponseStatus,
            range: None,
            snippet: String::new(),
        };
        assert_eq!(&display[evidence_range(&item, false, raw).unwrap()], "200");
        item.part = Part::ResponseHeader {
            name: "x-test".into(),
            index: 1,
        };
        assert_eq!(&display[evidence_range(&item, false, raw).unwrap()], "two");
        item.part = Part::ResponseBody;
        item.range = Some(10..18);
        assert_eq!(
            &display[evidence_range(&item, false, raw).unwrap()],
            "line two"
        );
        assert!(evidence_range(&item, true, raw).is_none());
        item.range = Some(10..19);
        assert!(evidence_range(&item, false, raw).is_none());
    }
}
