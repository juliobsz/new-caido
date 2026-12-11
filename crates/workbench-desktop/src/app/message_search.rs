use gpui_kit::base::Button;
use gpui_kit::{prelude::*, *};
use std::ops::Range;
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};
use workbench_core::{
    BodyCompleteness,
    body_search::{BodySearchHit, BodySearchQuery, MAX_SEARCH_QUERY_BYTES, SearchPosition},
    browse::{BodyWindow, DetailPane, HEX_ROW_LEN, LoadedDetail, direction_label, parse_hex_copy},
};

use super::{
    CloseMessageSearch, FindInMessage, PasteMessageSearch, SearchBackspace, WorkbenchView,
    browse::{BodyView, run_read},
};

pub(super) struct MessageSearch {
    focus: FocusHandle,
    open: bool,
    query: String,
    notice: String,
    hit: Option<BodySearchHit>,
    next: Option<SearchPosition>,
    committed: Option<(u64, BodyCompleteness)>,
    cancel: Option<Arc<AtomicBool>>,
}

impl MessageSearch {
    /// The input shares the search buttons' Tab index and precedes them in
    /// render order, so Tab runs annotation Remove, input, Find next, Close.
    pub(super) fn new(cx: &mut Context<WorkbenchView>) -> Self {
        Self {
            focus: cx.focus_handle().tab_index(TAB_INDEX).tab_stop(true),
            open: false,
            query: String::new(),
            notice: String::new(),
            hit: None,
            next: None,
            committed: None,
            cancel: None,
        }
    }

    pub(super) fn invalidate(&mut self) {
        if let Some(cancel) = self.cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        self.hit = None;
        self.next = None;
        self.committed = None;
        self.notice.clear();
    }

    pub(super) fn close(&mut self) {
        self.invalidate();
        self.open = false;
        self.query.clear();
    }

    pub(super) fn match_rows(&self, window: &BodyWindow) -> Option<Range<usize>> {
        match self.hit.as_ref()? {
            BodySearchHit::Hex(hit) => {
                let start = hit.start.max(window.offset);
                let end = hit.end.min(window.end());
                (start < end).then(|| {
                    (start - window.offset) as usize / HEX_ROW_LEN
                        ..((end - window.offset) as usize).div_ceil(HEX_ROW_LEN)
                })
            }
            BodySearchHit::Text {
                window: offset,
                rows,
            } if *offset == window.offset => Some(rows.clone()),
            BodySearchHit::Text { .. } => None,
        }
    }
}

impl WorkbenchView {
    pub(super) fn focus_message_search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self
            .browse
            .as_ref()
            .is_some_and(|b| matches!(b.session.detail(), DetailPane::Loaded(_)))
        {
            self.message_search.open = true;
            window.focus(&self.message_search.focus, cx);
            cx.notify();
        }
    }

    fn edit_message_query(&mut self, query: String, cx: &mut Context<Self>) {
        self.message_search.invalidate();
        if query.len() <= MAX_SEARCH_QUERY_BYTES * 3 {
            self.message_search.query = query;
        } else {
            self.message_search.notice = "Search query is too long.".into();
        }
        cx.notify();
    }

    fn find_in_message(&mut self, cx: &mut Context<Self>) {
        if self.message_search.cancel.is_some() {
            return;
        }
        let Some(browse) = self.browse.as_ref() else {
            return;
        };
        let DetailPane::Loaded(loaded) = browse.session.detail() else {
            return;
        };
        let direction = direction_label(loaded.direction);
        let Some(meta) = loaded.body_meta() else {
            self.message_search.notice = format!("No {direction} body is stored.");
            cx.notify();
            return;
        };
        let input = &self.message_search.query;
        let query = match self.body_view {
            BodyView::Hex => parse_hex_copy(input)
                .filter(|bytes| {
                    !bytes.is_empty()
                        && bytes.len() <= MAX_SEARCH_QUERY_BYTES
                        && input.split_ascii_whitespace().all(|part| part.len() == 2)
                })
                .map(BodySearchQuery::Hex),
            BodyView::Text if !input.is_empty() && input.len() <= MAX_SEARCH_QUERY_BYTES => {
                Some(BodySearchQuery::Text(input.clone()))
            }
            BodyView::Text => None,
        };
        let Some(query) = query else {
            self.message_search.notice = match self.body_view {
                BodyView::Hex => "Enter up to 1024 hex pairs separated by spaces, such as 48 69.",
                BodyView::Text => "Enter text up to 1024 UTF-8 bytes.",
            }
            .into();
            cx.notify();
            return;
        };

        let reader = browse.detail_reader.clone();
        let executor = cx.background_executor().clone();
        let (committed, completeness) = *self
            .message_search
            .committed
            .get_or_insert((meta.committed_len, meta.completeness));
        let body = meta.id;
        let session = browse.session.session();
        let selected = browse.session.selected();
        let selected_direction = loaded.direction;
        let selected_view = self.body_view;
        let from = self.message_search.next;
        let view = view_label(self.body_view);
        let token = Arc::new(AtomicBool::new(false));
        let worker = Arc::clone(&token);
        self.message_search.cancel = Some(Arc::clone(&token));
        self.message_search.notice =
            format!("Searching {direction} {view} in the committed prefix…");
        cx.spawn(async move |entity, cx| {
            let result = run_read(executor, reader, move |reader| {
                query.search(reader, body, committed, from, &worker)
            }).await;
            entity.update(cx, |this, cx| {
                if this.message_search.cancel.as_ref().is_none_or(|active| !Arc::ptr_eq(active, &token)) {
                    return;
                }
                this.message_search.cancel = None;
                let still_selected = this.browse.as_ref().is_some_and(|browse| {
                    browse.session.session() == session
                        && browse.session.selected() == selected
                        && matches!(browse.session.detail(), DetailPane::Loaded(loaded)
                            if loaded.direction == selected_direction
                                && loaded.body_meta().is_some_and(|meta| meta.id == body))
                });
                if !still_selected || this.body_view != selected_view {
                    this.message_search.invalidate();
                    cx.notify();
                    return;
                }
                let Some((Ok(Some(result)), stats)) = result else {
                    this.message_search.notice = format!("Could not search the stored {direction} body.");
                    cx.notify();
                    return;
                };
                if let Some(browse) = this.browse.as_mut() {
                    browse.detail_stats = stats;
                }
                let outcome = match &result.hit {
                    Some(BodySearchHit::Hex(hit)) => format!("Match at bytes {:#x}..{:#x}.", hit.start, hit.end),
                    Some(BodySearchHit::Text { rows, .. }) => format!("Match on decoded row {} in the shown window.", rows.start + 1),
                    None => "No further matches. Find next starts a new search.".into(),
                };
                let suffix = match completeness {
                    BodyCompleteness::Complete => "",
                    BodyCompleteness::InProgress => " Uncommitted data was excluded.",
                    _ => " Content beyond the stored prefix was unavailable.",
                };
                this.message_search.notice = format!(
                    "{direction} {view}. Searched stored bytes {:#x}..{:#x} of committed prefix {committed:#x}. {outcome}{suffix}",
                    result.searched.start, result.searched.end,
                );
                let target = match &result.hit {
                    Some(BodySearchHit::Hex(range)) => Some(range.start),
                    Some(BodySearchHit::Text { window, .. }) => Some(*window),
                    None => None,
                };
                this.message_search.hit = result.hit;
                this.message_search.next = result.next;
                if result.next.is_none() {
                    this.message_search.committed = None;
                }
                if let Some(offset) = target {
                    this.show_message_hit(offset, cx);
                }
                cx.notify();
            }).ok();
        }).detach();
        cx.notify();
    }

    fn show_message_hit(&mut self, offset: u64, cx: &mut Context<Self>) {
        if self
            .ready_window()
            .is_some_and(|w| (w.offset..w.end()).contains(&offset))
        {
            self.reveal_message_hit();
            return;
        }
        if let Some(request) = self
            .browse
            .as_mut()
            .and_then(|b| b.session.request_window(offset))
        {
            self.reset_body_cursor();
            self.spawn_window(request, cx);
        }
    }

    pub(super) fn reveal_message_hit(&mut self) {
        if let Some(rows) = self
            .ready_window()
            .and_then(|w| self.message_search.match_rows(w))
        {
            self.body_scroll
                .scroll_to_item(rows.start, ScrollStrategy::Nearest);
        }
    }

    pub(super) fn render_message_search(
        &self,
        loaded: &LoadedDetail,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let direction = direction_label(loaded.direction);
        let view = view_label(self.body_view);
        let prompt = match self.body_view {
            BodyView::Hex => "Hex pairs, e.g. 48 69",
            BodyView::Text => "Text (within decoded windows)",
        };
        let focused = self.message_search.focus.is_focused(window);
        let text = if focused {
            format!("{}▏", self.message_search.query)
        } else if self.message_search.query.is_empty() {
            prompt.into()
        } else {
            self.message_search.query.clone()
        };
        let notice = self.message_search.notice.clone();
        let panel = div().id("message-search").test_support().px_2().text_xs();
        if !self.message_search.open {
            return panel
                .child(
                    search_button("message-search-open", "Find in body").on_click(cx.listener(
                        |this, _, window, cx| {
                            this.focus_message_search(window, cx);
                            cx.stop_propagation();
                        },
                    )),
                )
                .into_any_element();
        }
        panel
            .child(
                div()
                    .flex()
                    .gap_1()
                    .items_center()
                    .child(div().child(format!("Find in {direction} {view}")))
                    .child(
                        div()
                            .id("message-search-input")
                            .test_support()
                            .role(Role::SearchInput)
                            .aria_label(format!("Find in {direction} {view}"))
                            .aria_placeholder(prompt)
                            .aria_value(self.message_search.query.clone())
                            .key_context("MessageSearch")
                            .track_focus(&self.message_search.focus)
                            .flex_1()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .px_2()
                            .border_1()
                            .border_color(if focused {
                                rgb(0xf5c2e7)
                            } else {
                                rgb(0x45475a)
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.focus_message_search(window, cx);
                                cx.stop_propagation();
                            }))
                            .on_key_down(cx.listener(|this, event: &KeyDownEvent, _, cx| {
                                if let Some(text) = &event.keystroke.key_char
                                    && !text.chars().any(char::is_control)
                                {
                                    this.edit_message_query(
                                        format!("{}{text}", this.message_search.query),
                                        cx,
                                    );
                                    cx.stop_propagation();
                                }
                            }))
                            .on_action(cx.listener(|this, _: &SearchBackspace, _, cx| {
                                let mut query = this.message_search.query.clone();
                                query.pop();
                                this.edit_message_query(query, cx);
                            }))
                            .on_action(cx.listener(|this, _: &PasteMessageSearch, _, cx| {
                                if let Some(text) =
                                    cx.read_from_clipboard().and_then(|item| item.text())
                                {
                                    this.edit_message_query(
                                        format!("{}{text}", this.message_search.query),
                                        cx,
                                    );
                                }
                            }))
                            .on_action(cx.listener(|this, _: &FindInMessage, _, cx| {
                                this.find_in_message(cx)
                            }))
                            .on_action(cx.listener(|this, _: &CloseMessageSearch, window, cx| {
                                this.message_search.close();
                                window.focus(&this.detail_focus, cx);
                                cx.notify();
                            }))
                            .child(text),
                    )
                    .child(
                        search_button("message-search-next", "Find next")
                            .disabled(self.message_search.cancel.is_some())
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.find_in_message(cx);
                                cx.stop_propagation();
                            })),
                    )
                    .child(
                        search_button("message-search-close", "Close").on_click(cx.listener(
                            |this, _, window, cx| {
                                this.message_search.close();
                                window.focus(&this.detail_focus, cx);
                                cx.notify();
                                cx.stop_propagation();
                            },
                        )),
                    ),
            )
            .when(self.body_view == BodyView::Text, |panel| {
                panel.child("Text matches stay within each decoded window.")
            })
            .when(!notice.is_empty(), |panel| {
                panel.child(
                    div()
                        .id("message-search-result")
                        .test_support()
                        .role(Role::Status)
                        .aria_label(notice.clone())
                        .child(notice),
                )
            })
            .into_any_element()
    }
}

/// After the annotation controls above the body (9-13), so Tab follows the
/// detail pane top to bottom.
const TAB_INDEX: isize = super::saved_filters::TAB_INDEX + 5;

fn search_button(id: &'static str, text: &'static str) -> Button {
    Button::new(id)
        .tab_index(TAB_INDEX)
        .accessibility_label(text)
        .px_1()
        .border_1()
        .border_color(rgb(0x45475a))
        .rounded_sm()
        .child(text)
}

fn view_label(view: BodyView) -> &'static str {
    match view {
        BodyView::Hex => "hex",
        BodyView::Text => "decoded UTF-8",
    }
}
