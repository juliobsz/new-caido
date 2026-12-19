//! HTTP History: filter bar, virtualized exchange table, and the selected
//! exchange's request and response side by side, with its note and color.

pub(crate) mod columns;
mod completion;
pub mod export;
pub(crate) mod inspect;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::table::{TableEvent, TableState};
use gpui_kit::component::{
    ActiveTheme, Disableable, Icon, Sizable, WindowExt, h_flex, h_resizable, resizable_panel,
    v_flex, v_resizable,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use workbench_core::browse::DetailPane;
use workbench_core::{BodyCompleteness, ExchangeDetail, MessageRevision};

use super::PageId;
use crate::state::AppState;
use crate::state::annotate::COLOR_CHOICES;
use crate::state::message::BodyLoad;
use crate::state::send_to::start_line;
use crate::widgets::exchange_table::ExchangeTable;
use crate::widgets::message_editor::{HttpMessage, MessageBody, MessageEditor};
use crate::widgets::{
    MessageKind, annotation_swatch, format_bytes, inline_message, method_tag, status_tag,
};

actions!(history, [ToggleMark, FocusFilter, OpenExport]);

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("space", ToggleMark, Some("HistoryTable")),
        KeyBinding::new(crate::secondary!("l"), FocusFilter, None),
        KeyBinding::new(crate::secondary!("shift-e"), OpenExport, None),
    ]);
}

pub fn build(_: PageId, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| HistoryPage::new(window, cx)).into()
}

pub struct HistoryPage {
    state: Entity<AppState>,
    pub(crate) table: Entity<TableState<ExchangeTable>>,
    pub(crate) filter: Entity<InputState>,
    note: Entity<InputState>,
    pub(crate) request: Entity<MessageEditor>,
    pub(crate) response: Entity<MessageEditor>,
    /// Exchange whose note the note input shows.
    note_for: Option<workbench_core::ExchangeId>,
    /// Note text last pushed into or taken from the note field.
    note_seen: String,
    /// Filter text of the state last pushed into or taken from the field.
    filter_seen: String,
    /// What the editors were last filled from.
    editors_key: Option<EditorsKey>,
    complete: bool,
    focus: FocusHandle,
    _subscriptions: Vec<Subscription>,
}

impl HistoryPage {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        let table = ExchangeTable::build(state.clone(), window, cx);
        let filter = cx.new(|cx| {
            InputState::new(window, cx)
                .placeholder("Filter traffic   ·   req.method eq POST and resp.status >= 400")
        });
        let note = cx.new(|cx| InputState::new(window, cx).placeholder("Add a note…"));
        let request = cx.new(|cx| {
            MessageEditor::new("request", "Request", false, window, cx).empty_text(
                "No exchange selected",
                "Select a row in the table to see its request.",
            )
        });
        let response = cx.new(|cx| {
            MessageEditor::new("response", "Response", false, window, cx).empty_text(
                "No exchange selected",
                "Select a row in the table to see its response.",
            )
        });
        let subscriptions = vec![
            cx.observe(&state, |_, _, cx| cx.notify()),
            cx.subscribe(&table, |this, _, event: &TableEvent, cx| {
                if let TableEvent::SelectRow(row) = event {
                    let row = *row;
                    this.state.update(cx, |s, cx| s.select_row(row, cx));
                }
            }),
            cx.subscribe(&filter, |this, input, event: &InputEvent, cx| match event {
                InputEvent::Change => {
                    let text = input.read(cx).value().to_string();
                    this.complete = true;
                    this.filter_seen = text.clone();
                    this.state.update(cx, |s, cx| s.set_filter_text(text, cx));
                }
                InputEvent::PressEnter { .. } => {
                    this.complete = false;
                    this.state.update(cx, |s, cx| s.apply_filter_text(cx));
                }
                InputEvent::Blur => {
                    this.complete = false;
                    cx.notify();
                }
                InputEvent::Focus => {
                    this.complete = true;
                    cx.notify();
                }
            }),
            cx.subscribe(&note, |this, input, event: &InputEvent, cx| match event {
                InputEvent::Change => {
                    let text = input.read(cx).value().to_string();
                    this.note_seen = text.clone();
                    this.state
                        .update(cx, |s, cx| s.set_annotation_note(text, cx));
                }
                InputEvent::PressEnter { .. } => {
                    this.state.update(cx, |s, cx| s.save_annotation(cx));
                }
                _ => {}
            }),
        ];
        Self {
            state,
            table,
            filter,
            note,
            request,
            response,
            note_for: None,
            editors_key: None,
            filter_seen: String::new(),
            note_seen: String::new(),
            complete: false,
            focus: cx.focus_handle(),
            _subscriptions: subscriptions,
        }
    }

    /// Applies state changes the widgets do not observe themselves: scroll
    /// requests, the selected row, the editors' messages and the note.
    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        ExchangeTable::sync_layout(&self.table, cx);
        let (scroll, selected, filter_text) = {
            let state = self.state.read(cx);
            (
                state.scroll_request,
                state.selected_row(),
                state.filter_query.clone(),
            )
        };
        if let Some(row) = scroll {
            self.state.update(cx, |s, _| s.scroll_request = None);
            self.table.update(cx, |t, cx| t.scroll_to_row(row, cx));
        }
        let table_selected = self.table.read(cx).selected_row();
        if let Some(row) = selected
            && table_selected != Some(row)
        {
            self.table.update(cx, |t, cx| t.set_selected_row(row, cx));
        } else if selected.is_none() && table_selected.is_some() {
            self.table.update(cx, |t, cx| t.clear_selection(cx));
        }
        // Push filter text the state changed itself (a saved filter, a
        // project switch) into the field; typing updates the state.
        if filter_text != self.filter_seen {
            self.filter_seen = filter_text.clone();
            if self.filter.read(cx).value().as_ref() != filter_text {
                self.filter
                    .update(cx, |input, cx| input.set_value(filter_text, window, cx));
            }
        }

        let key = editors_key(self.state.read(cx));
        if key != self.editors_key {
            self.editors_key = key;
            let (request, response) = self.messages(cx);
            self.request
                .update(cx, |e, cx| e.set_message(request, window, cx));
            self.response
                .update(cx, |e, cx| e.set_message(response, window, cx));
        }

        // Same for the note: show what the state holds for the shown
        // exchange (a read, a save, a revert), never undo typing.
        let state = self.state.read(cx);
        let key = state.annotation_key();
        let shown_id = key.as_ref().map(|k| k.1);
        let shown_note = key
            .as_ref()
            .and_then(|k| state.annotate.shown(k))
            .map(|a| a.note.clone())
            .unwrap_or_default();
        if shown_id != self.note_for || shown_note != self.note_seen {
            self.note_for = shown_id;
            self.note_seen = shown_note.clone();
            if self.note.read(cx).value().as_ref() != shown_note {
                self.note
                    .update(cx, |input, cx| input.set_value(shown_note, window, cx));
            }
        }
    }

    /// Messages for the editors from the selected exchange's detail.
    fn messages(&self, cx: &App) -> (Option<HttpMessage>, Option<HttpMessage>) {
        let state = self.state.read(cx);
        let Some(detail) = state.loaded_detail() else {
            return (None, None);
        };
        let request = message_of(detail, &detail.request, &state.messages.request);
        let response = detail
            .response
            .as_ref()
            .map(|r| message_of(detail, r, &state.messages.response));
        (Some(request), response)
    }

    /// Moves keyboard focus to the filter field.
    pub fn focus_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.filter.update(cx, |input, cx| input.focus(window, cx));
        self.complete = true;
        cx.notify();
    }

    fn open_export(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        export::open(window, cx);
    }

    fn open_save_filter(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("Filter name"));
        name.update(cx, |input, cx| input.focus(window, cx));
        let state = self.state.clone();
        window.open_dialog(cx, move |dialog, _, cx| {
            let query = state.read(cx).filter_query.clone();
            let save = {
                let (state, name) = (state.clone(), name.clone());
                move |window: &mut Window, cx: &mut App| {
                    let text = name.read(cx).value().to_string();
                    let saved = state.update(cx, |s, cx| s.save_named_filter(&text, cx));
                    if saved {
                        window.close_dialog(cx);
                    }
                }
            };
            let save2 = save.clone();
            let error = state
                .read(cx)
                .saved_filters
                .error
                .clone()
                .or_else(|| state.read(cx).filter_error.clone());
            dialog
                .title("Save filter")
                .w(px(440.))
                .child(
                    v_flex()
                        .gap_3()
                        .child(
                            div()
                                .text_xs()
                                .text_color(cx.theme().muted_foreground)
                                .font_family(cx.theme().mono_font_family.clone())
                                .child(if query.trim().is_empty() {
                                    "Enter a filter first.".to_string()
                                } else {
                                    query
                                }),
                        )
                        .child(Input::new(&name))
                        .when_some(error, |this, e| {
                            this.child(inline_message(MessageKind::Error, e, cx))
                        }),
                )
                .footer(
                    h_flex()
                        .w_full()
                        .justify_end()
                        .gap_2()
                        .child(
                            Button::new("cancel-save-filter")
                                .ghost()
                                .label("Cancel")
                                .on_click(|_, window, cx| window.close_dialog(cx)),
                        )
                        .child(
                            Button::new("confirm-save-filter")
                                .primary()
                                .label("Save")
                                .on_click(move |_, window, cx| save2(window, cx)),
                        ),
                )
        });
    }

    fn render_filter_bar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let state = self.state.read(cx);
        let marks = state.export.marks.len();
        let saved: Vec<(usize, String, String)> = state
            .saved_filters
            .entries
            .iter()
            .enumerate()
            .map(|(i, e)| (i, e.name.clone(), e.query.clone()))
            .collect();
        let open = state.project_open() && !state.target_loading;
        let failure = state.history_failure();
        let page_state = self.state.clone();
        h_flex()
            .flex_shrink_0()
            .gap_2()
            .px_4()
            .py_2()
            .border_b_1()
            .border_color(cx.theme().border)
            .child(
                div().flex_1().min_w_0().child(
                    Input::new(&self.filter)
                        .small()
                        .prefix(Icon::new(gpui_kit::assets::IconName::ListFilter).small())
                        .cleanable(true)
                        .disabled(!open),
                ),
            )
            .child(
                Button::new("saved-filters")
                    .small()
                    .outline()
                    .icon(Icon::new(gpui_kit::assets::IconName::Save))
                    .label("Saved")
                    .disabled(!open)
                    .dropdown_caret(true)
                    .dropdown_menu(move |menu, _, _| {
                        let mut menu = menu.min_w(px(260.));
                        if saved.is_empty() {
                            menu = menu.item(PopupMenuItem::label("No saved filters yet"));
                        }
                        for (ix, name, query) in saved.iter().cloned() {
                            let state = page_state.clone();
                            menu = menu.item(
                                PopupMenuItem::new(format!("{name}  ·  {query}")).on_click(
                                    move |_, _, cx| {
                                        state.update(cx, |s, cx| {
                                            s.apply_saved_filter(ix, cx);
                                        });
                                    },
                                ),
                            );
                        }
                        if !saved.is_empty() {
                            menu = menu.separator();
                            for (ix, name, _) in saved.iter().cloned() {
                                let state = page_state.clone();
                                menu = menu.item(
                                    PopupMenuItem::new(format!("Remove “{name}”"))
                                        .danger()
                                        .on_click(move |_, _, cx| {
                                            state.update(cx, |s, cx| s.remove_saved_filter(ix, cx));
                                        }),
                                );
                            }
                        }
                        menu
                    }),
            )
            .child(
                Button::new("save-filter")
                    .small()
                    .ghost()
                    .label("Save filter…")
                    .disabled(!open)
                    .on_click(cx.listener(|this, _, window, cx| this.open_save_filter(window, cx))),
            )
            .child(columns::button(&self.state, cx))
            .when_some(failure, |this, _| {
                this.child(
                    Button::new("retry-history")
                        .small()
                        .warning()
                        .icon(Icon::new(gpui_kit::assets::IconName::RefreshCw))
                        .label("Retry")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.update(cx, |s, cx| s.retry_history(cx));
                        })),
                )
            })
            .child(
                Button::new("export")
                    .small()
                    .when(marks > 0, |b| b.primary())
                    .when(marks == 0, |b| b.outline())
                    .icon(Icon::new(gpui_kit::assets::IconName::FileDown))
                    .label(if marks > 0 {
                        format!("Export {marks} marked")
                    } else {
                        "Export…".to_string()
                    })
                    .disabled(!open)
                    .on_click(cx.listener(|this, _, window, cx| this.open_export(window, cx))),
            )
    }

    fn render_detail_bar(&self, cx: &mut Context<Self>) -> AnyElement {
        let state = self.state.read(cx);
        let theme = cx.theme();
        let Some(detail) = state.loaded_detail() else {
            let note = state
                .browse
                .as_ref()
                .and_then(|b| b.selection_note.clone())
                .or_else(|| match state.detail() {
                    Some(DetailPane::Failed { message, .. }) => {
                        Some(format!("Could not read the exchange: {message}"))
                    }
                    Some(DetailPane::Loading { .. }) => Some("Loading exchange…".into()),
                    _ => None,
                });
            return h_flex()
                .h_10()
                .px_4()
                .border_b_1()
                .border_color(theme.border)
                .text_xs()
                .text_color(theme.muted_foreground)
                .child(note.unwrap_or_else(|| "Select an exchange to inspect it.".into()))
                .into_any_element();
        };
        let summary = &detail.summary;
        let key = state.annotation_key();
        let shown = key.as_ref().and_then(|k| state.annotate.shown(k)).cloned();
        let unsaved = key.as_ref().is_some_and(|k| state.annotate.unsaved(k));
        let error = key
            .as_ref()
            .and_then(|k| state.annotate.error(k))
            .map(str::to_string);
        let current_color = shown.as_ref().and_then(|a| a.color);
        let marked = state.is_export_marked(summary.id);
        let scope = state.scope_label(summary);
        let mono = theme.mono_font_family.clone();
        let url = crate::state::send_to::exchange_url(&summary.authority, &summary.path);
        let id = summary.id;
        let derived_count = state
            .core
            .list_revisions(id)
            .map(|revisions| {
                revisions
                    .iter()
                    .filter(|revision| revision.source_revision_id.is_some())
                    .count()
            })
            .unwrap_or_default();
        let swatches = h_flex()
            .gap_1()
            .children(COLOR_CHOICES.iter().enumerate().map(|(ix, choice)| {
                let selected = *choice == current_color;
                let choice = *choice;
                div()
                    .id(("color", ix))
                    .size(px(16.))
                    .rounded_full()
                    .cursor_pointer()
                    .border_2()
                    .border_color(if selected {
                        theme.foreground
                    } else {
                        theme.border
                    })
                    .map(|this| match choice {
                        Some(color) => this.bg(annotation_swatch(color)),
                        None => this.bg(theme.background),
                    })
                    .tooltip(move |window, cx| {
                        gpui_kit::component::tooltip::Tooltip::new(
                            choice.map_or("No color", |c| c.label()),
                        )
                        .build(window, cx)
                    })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.state
                            .update(cx, |s, cx| s.set_annotation_color(choice, cx));
                    }))
            }));
        v_flex()
            .flex_shrink_0()
            .border_b_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .h_10()
                    .px_4()
                    .gap_3()
                    .child(method_tag(&summary.method))
                    .child(status_tag(summary.status_code))
                    .when(derived_count > 0, |row| {
                        row.child(
                            div()
                                .px_2()
                                .py_1()
                                .rounded_full()
                                .bg(theme.accent)
                                .text_xs()
                                .child(format!("{} modified", derived_count)),
                        )
                    })
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(mono)
                            .text_xs()
                            .text_color(theme.foreground)
                            .child(url),
                    )
                    .when_some(scope, |this, label| {
                        this.child(div().text_xs().text_color(theme.muted_foreground).child(
                            match label {
                                workbench_core::ScopeLabel::In => "In scope",
                                workbench_core::ScopeLabel::Out => "Out of scope",
                                _ => "Unscoped",
                            },
                        ))
                    })
                    .child(swatches)
                    .child(div().w(px(260.)).child(Input::new(&self.note).small()))
                    .child(
                        Button::new("save-note")
                            .small()
                            .when(unsaved, |b| b.primary())
                            .when(!unsaved, |b| b.ghost())
                            .disabled(!unsaved)
                            .label("Save")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.save_annotation(cx));
                            })),
                    )
                    .when(unsaved, |this| {
                        this.child(
                            Button::new("revert-note")
                                .small()
                                .ghost()
                                .label("Revert")
                                .on_click(cx.listener(|this, _, _, cx| {
                                    this.state.update(cx, |s, cx| s.revert_annotation(cx));
                                })),
                        )
                    })
                    .child(
                        Button::new("mark-export")
                            .small()
                            .ghost()
                            .when(marked, |b| b.toggled(true))
                            .icon(Icon::new(gpui_kit::assets::IconName::FileDown))
                            .tooltip(if marked {
                                "Unmark for export (Space)"
                            } else {
                                "Mark for export (Space)"
                            })
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.toggle_export_mark(id, cx));
                            })),
                    ),
            )
            .when_some(error, |this, error| {
                this.child(
                    div()
                        .px_4()
                        .pb_2()
                        .child(inline_message(MessageKind::Error, error, cx)),
                )
            })
            .into_any_element()
    }
}

/// Identity of what the editors show: the loaded detail and body reads.
#[derive(Clone, Debug, PartialEq, Eq)]
struct EditorsKey {
    generation: u64,
    summary: workbench_core::ExchangeSummary,
    request_body: Option<workbench_core::BodyMeta>,
    response_body: Option<Option<workbench_core::BodyMeta>>,
}

fn editors_key(state: &AppState) -> Option<EditorsKey> {
    let detail = state.loaded_detail()?;
    Some(EditorsKey {
        generation: state.messages.generation,
        summary: detail.summary.clone(),
        request_body: detail.request.body.clone(),
        response_body: detail.response.as_ref().map(|r| r.body.clone()),
    })
}

/// Builds an editor message from a stored revision and its loaded body.
fn message_of(detail: &ExchangeDetail, revision: &MessageRevision, body: &BodyLoad) -> HttpMessage {
    let headers = revision
        .headers
        .iter()
        .map(|h| {
            (
                h.name.clone(),
                String::from_utf8_lossy(&h.value).into_owned(),
            )
        })
        .collect();
    let body_meta = revision.body.as_ref();
    let body = match body {
        BodyLoad::None => match body_meta {
            Some(_) => MessageBody::Loading,
            None => MessageBody::None,
        },
        BodyLoad::Loading => MessageBody::Loading,
        BodyLoad::Failed(err) => MessageBody::Failed(err.clone()),
        BodyLoad::Ready(loaded) => MessageBody::Bytes {
            bytes: loaded.bytes.clone(),
            total: loaded.committed_len,
        },
    };
    let note = body_meta.and_then(|meta| {
        let state = match meta.completeness {
            BodyCompleteness::Complete => return None,
            BodyCompleteness::InProgress => "still streaming",
            BodyCompleteness::Interrupted => "interrupted",
            BodyCompleteness::Truncated => "truncated",
            BodyCompleteness::Failed => "failed",
        };
        Some(format!("{state} at {}", format_bytes(meta.committed_len)))
    });
    HttpMessage {
        start_line: start_line(detail, revision),
        headers,
        body,
        note,
    }
}

impl Render for HistoryPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync(window, cx);
        let border = cx.theme().border;
        let background = cx.theme().background;
        let filter_bar = div()
            .relative()
            .flex_shrink_0()
            .child(self.render_filter_bar(cx));
        let detail_bar = self.render_detail_bar(cx);
        let filter_error = self.state.read(cx).filter_error.clone();
        let failure = self.state.read(cx).history_failure();
        v_flex()
            .id("history-page")
            .key_context("HistoryPage")
            .track_focus(&self.focus)
            .size_full()
            .bg(background)
            .child(filter_bar)
            .when_some(filter_error, |this, error| {
                this.child(self.diagnostic(error, cx))
            })
            .when_some(failure, |this, failure| {
                this.child(div().px_4().py_1().child(inline_message(
                    MessageKind::Warning,
                    failure,
                    cx,
                )))
            })
            .child(
                v_resizable("history-split")
                    .child(
                        resizable_panel().size(px(340.)).child(
                            div()
                                .id("history-table")
                                .key_context("HistoryTable")
                                .size_full()
                                .on_action(cx.listener(|this, _: &ToggleMark, _, cx| {
                                    this.state
                                        .update(cx, |s, cx| s.toggle_selected_export_mark(cx));
                                }))
                                .child(ExchangeTable::render(&self.table)),
                        ),
                    )
                    .child(
                        resizable_panel().child(
                            v_flex()
                                .size_full()
                                .border_t_1()
                                .border_color(border)
                                .child(detail_bar)
                                .child(
                                    h_resizable("message-split")
                                        .child(resizable_panel().child(self.request.clone()))
                                        .child(
                                            resizable_panel().child(
                                                div()
                                                    .size_full()
                                                    .border_l_1()
                                                    .border_color(border)
                                                    .child(self.response.clone()),
                                            ),
                                        ),
                                ),
                        ),
                    ),
            )
            .children(self.suggestions(window, cx))
    }
}
