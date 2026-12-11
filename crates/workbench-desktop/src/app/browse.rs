//! History table and request/response inspector of the open project (M1.3).
//!
//! All reads run on the background executor through two read-only WAL
//! connections: one for history pages and one for the selected exchange's
//! detail and body window, so a body read never queues behind paging. The
//! [`BrowseSession`] tags every request; results that arrive after the
//! project, selection, direction or window changed are discarded.

use super::{MONO, WorkbenchView, scope};
use gpui_kit::{prelude::*, *};
use std::ops::Range;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};
use workbench_core::browse::{
    self, BodyPane, BodyWindow, BodyWindowRequest, BrowseSession, DEFAULT_PAGE_SIZE, DetailPane,
    DetailRequest, HistoryFilter, LoadedDetail, PageRequest,
};
use workbench_core::{
    BodyCompleteness, ExchangeId, ExchangeState, ExchangeSummary, HeaderFidelity, MessageDirection,
    MessageRevision, ProjectReader, ReadStats,
};

/// Height of one history row. The table lays every row out at this height,
/// so a scroll offset divided by it is the first visible row.
pub(super) const HISTORY_ROW_HEIGHT: f32 = 22.;

/// A reader shared with background reads. Taken out (and closed) under the
/// lock before the project closes; a read that finds it gone is dropped.
pub(super) type SharedReader = Arc<Mutex<Option<ProjectReader>>>;

fn lock(reader: &SharedReader) -> MutexGuard<'_, Option<ProjectReader>> {
    reader
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Closes both readers of a closed browse. Blocks until in-flight reads end,
/// so call it off the UI thread.
pub(super) fn close_readers(readers: Vec<SharedReader>) {
    for reader in readers {
        if let Some(reader) = lock(&reader).take() {
            let _ = reader.close();
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum BodyView {
    Hex,
    Text,
}

/// Browse state of the open project.
pub(super) struct Browse {
    pub(super) session: BrowseSession,
    pub(super) history_reader: SharedReader,
    pub(super) detail_reader: SharedReader,
    detail_task: Option<Task<()>>,
    window_task: Option<Task<()>>,
    /// Kept even when the current filter excludes this exchange.
    pub(super) selection: Option<ExchangeId>,
    selection_check: Option<Task<()>>,
    selection_note: Option<String>,
    /// Read activity of the history connection, as of the last page read.
    pub(super) history_stats: ReadStats,
    /// Read activity of the detail connection, as of the last detail read.
    pub(super) detail_stats: ReadStats,
    /// Row to select once its page is read again.
    pending_row: Option<usize>,
    /// Exchange at the top of the viewport before a membership requery, and
    /// its row then; scrolled back to once its page is read again.
    scroll_anchor: Option<(ExchangeId, usize)>,
    /// Pages an explicit retry is reading, and the failures among those
    /// already read; the status line reports the outcome once all are read.
    retry_pages: Vec<usize>,
    retry_failures: Vec<String>,
    retry_total: usize,
    pub(super) selected_at: Option<Instant>,
    pub(super) headers_ms: Option<f64>,
    pub(super) window_ms: Option<f64>,
}

impl Browse {
    pub(super) fn readers(&self) -> Vec<SharedReader> {
        vec![self.history_reader.clone(), self.detail_reader.clone()]
    }
}

/// Runs `read` on `reader` off the UI thread, returning `None` if the reader
/// was closed first.
pub(super) async fn run_read<T: Send + 'static>(
    executor: BackgroundExecutor,
    reader: SharedReader,
    read: impl FnOnce(&ProjectReader) -> T + Send + 'static,
) -> Option<(T, ReadStats)> {
    executor
        .spawn(async move {
            let guard = lock(&reader);
            let reader = guard.as_ref()?;
            let result = read(reader);
            Some((result, reader.read_stats()))
        })
        .await
}

impl WorkbenchView {
    /// Opens the read connections of the just-opened project and reads the
    /// first history page.
    pub(super) fn start_browse(&mut self, cx: &mut Context<Self>) {
        self.browse = None;
        self.browse_error = None;
        let Some(info) = self.core.project_info().cloned() else {
            return;
        };
        let readers = self
            .core
            .open_reader()
            .and_then(|history| self.core.open_reader().map(|detail| (history, detail)));
        let (history, detail) = match readers {
            Ok(readers) => readers,
            Err(err) => {
                self.browse_error = Some(format!("Could not read the project history: {err}"));
                return;
            }
        };
        self.next_session += 1;
        self.browse = Some(Browse {
            session: BrowseSession::with_filter(
                self.next_session,
                info.id,
                DEFAULT_PAGE_SIZE,
                self.history_filter.clone(),
            ),
            history_reader: Arc::new(Mutex::new(Some(history))),
            detail_reader: Arc::new(Mutex::new(Some(detail))),
            detail_task: None,
            window_task: None,
            selection: None,
            selection_check: None,
            selection_note: None,
            history_stats: ReadStats::default(),
            detail_stats: ReadStats::default(),
            pending_row: None,
            scroll_anchor: None,
            retry_pages: Vec::new(),
            retry_failures: Vec::new(),
            retry_total: 0,
            selected_at: None,
            headers_ms: None,
            window_ms: None,
        });
        self.list_scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.reset_body_cursor();
        let first = self
            .browse
            .as_mut()
            .and_then(|b| b.session.next_page_request());
        if let Some(request) = first {
            self.spawn_page(request, cx);
        }
    }

    pub(super) fn reload_filtered_history(&mut self, reset_scroll: bool, cx: &mut Context<Self>) {
        let Some(browse) = self.browse.as_mut() else {
            return;
        };
        self.next_session += 1;
        browse.session = BrowseSession::with_filter(
            self.next_session,
            browse.session.project_id().clone(),
            DEFAULT_PAGE_SIZE,
            self.history_filter.clone(),
        );
        browse.pending_row = None;
        browse.scroll_anchor = None;
        browse.retry_pages.clear();
        browse.retry_failures.clear();
        browse.detail_task = None;
        browse.window_task = None;
        browse.selection_check = None;
        browse.selection_note = None;
        browse.selected_at = None;
        browse.headers_ms = None;
        browse.window_ms = None;
        if reset_scroll {
            self.list_scroll.scroll_to_item(0, ScrollStrategy::Top);
        }
        self.reset_body_cursor();
        // An old refresh may already have consumed capture notifications.
        self.live_refresh_needed = true;
        if let Some(request) = self
            .browse
            .as_mut()
            .and_then(|b| b.session.next_page_request())
        {
            self.spawn_page(request, cx);
        }
        self.check_filtered_selection(cx);
    }

    /// Reads the filtered history again after a late response changed which
    /// rows match. Unlike a filter change, the selection, its detail and body
    /// window (with any read in flight), the body cursor and the exchange at
    /// the top of the viewport are kept; pages are read down to that exchange
    /// to restore the scroll position.
    pub(super) fn requery_filtered_history(&mut self, cx: &mut Context<Self>) {
        let top = history_top_row(&self.list_scroll);
        let Some(browse) = self.browse.as_mut() else {
            return;
        };
        // While an earlier requery is still restoring, the list is short and
        // its scroll offset clamped, so keep the anchor the user last saw.
        if browse.scroll_anchor.is_none() {
            browse.scroll_anchor = (top > 0)
                .then(|| browse.session.row(top).map(|row| (row.id, top)))
                .flatten();
        }
        let anchor = browse.scroll_anchor.map(|(id, _)| id);
        browse.session.requery(anchor);
        browse.pending_row = None;
        browse.retry_pages.clear();
        browse.retry_failures.clear();
        browse.retry_total = 0;
        // An old refresh may already have consumed capture notifications.
        self.live_refresh_needed = true;
        if let Some(request) = self
            .browse
            .as_mut()
            .and_then(|b| b.session.next_page_request())
        {
            self.spawn_page(request, cx);
        }
        self.check_filtered_selection(cx);
    }

    /// Scrolls back to the requery anchor once the session finds its row,
    /// reading the next page while it is still below the loaded rows. The
    /// session reports the row before evicting pages, so an anchor beyond the
    /// resident page limit is restored without reading further.
    fn restore_scroll_anchor(&mut self, cx: &mut Context<Self>) {
        let Some(browse) = self.browse.as_mut() else {
            return;
        };
        let Some((_, fallback)) = browse.scroll_anchor else {
            return;
        };
        let session = &mut browse.session;
        if let Some(row) = session.take_anchor_row() {
            browse.scroll_anchor = None;
            self.list_scroll
                .scroll_to_item_strict(row, ScrollStrategy::Top);
        } else if !session.anchor_pending()
            || session.exhausted()
            || session.append_error().is_some()
        {
            // The anchor no longer matches; keep the same depth instead.
            session.clear_anchor();
            browse.scroll_anchor = None;
            let count = session.row_count();
            if count > 0 {
                self.list_scroll
                    .scroll_to_item_strict(fallback.min(count - 1), ScrollStrategy::Top);
            }
        } else if let Some(request) = session.next_page_request() {
            self.spawn_page(request, cx);
        }
    }

    pub(super) fn check_filtered_selection(&mut self, cx: &mut Context<Self>) {
        let Some(browse) = self.browse.as_mut() else {
            return;
        };
        let Some(id) = browse.selection else {
            return;
        };
        if self.history_filter == HistoryFilter::default() {
            let request = browse.session.select(Some(id));
            if let Some(request) = request {
                self.load_selection(request, cx);
            }
            return;
        }
        let reader = browse.history_reader.clone();
        let filter = self.history_filter.clone();
        let session = browse.session.session();
        let executor = cx.background_executor().clone();
        browse.selection_check = Some(cx.spawn(async move |view, cx| {
            let Some((result, _)) = run_read(executor, reader, move |reader| {
                reader.history_selection_matches(id, &filter)
            })
            .await
            else {
                return;
            };
            view.update(cx, |this, cx| {
                let Some(browse) = this.browse.as_mut() else {
                    return;
                };
                if browse.session.session() != session || browse.selection != Some(id) {
                    return;
                }
                browse.selection_note = match result {
                    Ok(true) => None,
                    Ok(false) => {
                        Some("The selected exchange is hidden by the history filter.".into())
                    }
                    Err(error) => Some(format!(
                        "Could not check the selected exchange against the history filter. {error}"
                    )),
                };
                if browse.selection_note.is_some() {
                    browse.session.select(None);
                    browse.detail_task = None;
                    browse.window_task = None;
                    this.message_search.invalidate();
                    this.reset_body_cursor();
                } else if let Some(request) = browse.session.select(Some(id)) {
                    this.load_selection(request, cx);
                } else if let Some(request) = browse.session.refresh_selected_detail() {
                    this.spawn_detail(request, cx);
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Reports the rows the table shows; reads the pages they need. The
    /// table calls this for its visible range while rendering.
    pub(super) fn show_history_rows(&mut self, rows: Range<usize>, cx: &mut Context<Self>) {
        let Some(browse) = self.browse.as_mut() else {
            return;
        };
        for request in browse.session.show_rows(rows) {
            self.spawn_page(request, cx);
        }
    }

    /// Why the history cannot show every row, if a read failed: the history
    /// readers could not be opened, or a page read failed. Stays until
    /// [`retry_history`](Self::retry_history); repainting reads nothing.
    pub(super) fn history_failure(&self) -> Option<String> {
        let Some(browse) = self.browse.as_ref() else {
            return self.browse_error.clone();
        };
        let session = &browse.session;
        let error = session.page_error()?;
        Some(if session.row_count() == 0 {
            format!("Could not read the first history page: {error}")
        } else if session.append_error().is_some() {
            format!(
                "Could not read history after row {}: {error}",
                session.row_count()
            )
        } else {
            format!("Could not read some history rows again: {error}")
        })
    }

    /// Reads the failed history again: every failed page, whether or not
    /// the table shows its rows (the first page, the next page, evicted
    /// pages), or reopens the history readers. Runs from F5 and the Retry
    /// button. The status line says what was retried and, once every read
    /// ends, whether it succeeded. A focused Retry button goes away while
    /// the read runs, so focus moves to the history first.
    pub(super) fn retry_history(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.retry_focus.is_focused(window) {
            window.focus(&self.history_focus, cx);
        }
        let message = match self.browse.as_mut() {
            None if self.browse_error.is_some() && self.core.project_info().is_some() => {
                self.start_browse(cx);
                match (&self.browse_error, self.browse.as_mut()) {
                    (Some(err), _) => format!("Retry failed. {err}"),
                    (None, Some(browse)) if browse.session.page_loading() => {
                        browse.retry_pages = vec![0];
                        browse.retry_failures.clear();
                        browse.retry_total = 1;
                        "Reading the history again…".to_string()
                    }
                    (None, _) => "Reopened the history readers.".to_string(),
                }
            }
            None => "No failed history read to retry.".to_string(),
            Some(browse) => {
                let requests = browse.session.retry_failed_pages();
                if requests.is_empty() {
                    "No failed history read to retry.".to_string()
                } else {
                    if browse.retry_pages.is_empty() {
                        browse.retry_failures.clear();
                        browse.retry_total = 0;
                    }
                    browse.retry_pages.extend(requests.iter().map(|r| r.page));
                    browse.retry_total += requests.len();
                    let count = requests.len();
                    for request in requests {
                        self.spawn_page(request, cx);
                    }
                    format!(
                        "Reading {count} failed history page{} again…",
                        if count == 1 { "" } else { "s" }
                    )
                }
            }
        };
        self.report(message, cx);
    }

    /// Records the outcome of a page read an explicit retry issued and
    /// reports the retry once its last read ends.
    fn finish_retried_page(&mut self, page: usize, error: Option<String>, cx: &mut Context<Self>) {
        let Some(browse) = self.browse.as_mut() else {
            return;
        };
        let Some(position) = browse.retry_pages.iter().position(|&p| p == page) else {
            return;
        };
        browse.retry_pages.swap_remove(position);
        browse.retry_failures.extend(error);
        if !browse.retry_pages.is_empty() {
            return;
        }
        let total = browse.retry_total;
        let message = match browse.retry_failures.first() {
            None => format!(
                "Read {total} history page{} again.",
                if total == 1 { "" } else { "s" }
            ),
            Some(err) => format!(
                "Retry failed: {} of {total} history page read{} failed again: {err}",
                browse.retry_failures.len(),
                if total == 1 { "" } else { "s" }
            ),
        };
        self.report(message, cx);
    }

    /// Failure banner above the history with a Retry button, while
    /// [`history_failure`](Self::history_failure) holds.
    pub(super) fn render_history_failure(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        let message = self.history_failure()?;
        let focused = self.retry_focus.is_focused(window);
        Some(
            div()
                .id("history-failure")
                .test_support()
                .role(Role::Alert)
                .aria_label(message.clone())
                .flex()
                .items_center()
                .gap_3()
                .mx_3()
                .my_1()
                .px_2()
                .py_1()
                .rounded_sm()
                .bg(rgb(0x3b2030))
                .text_color(rgb(0xf38ba8))
                .child(div().flex_1().min_w_0().child(message))
                .child(
                    div()
                        .id("history-retry")
                        .test_support()
                        .role(Role::Button)
                        .aria_label("Retry reading history (F5)")
                        .key_context("RetryButton")
                        .track_focus(&self.retry_focus)
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.retry_history(window, cx);
                        }))
                        .cursor_pointer()
                        .flex_shrink_0()
                        .px_2()
                        .rounded_sm()
                        .border_1()
                        .border_color(if focused {
                            rgb(0xf5c2e7)
                        } else {
                            rgb(0xf38ba8)
                        })
                        .when(focused, |d| d.bg(rgb(0x45475a)))
                        .hover(|d| d.bg(rgb(0x45475a)))
                        .text_color(rgb(0xcdd6f4))
                        .child("Retry (F5)"),
                )
                .into_any_element(),
        )
    }

    fn spawn_page(&mut self, request: PageRequest, cx: &mut Context<Self>) {
        let Some(browse) = self.browse.as_ref() else {
            return;
        };
        let reader = browse.history_reader.clone();
        let executor = cx.background_executor().clone();
        let read_request = request.clone();
        cx.spawn(async move |this, cx| {
            let Some((result, stats)) =
                run_read(executor, reader, move |r| read_request.run(r)).await
            else {
                return;
            };
            this.update(cx, |this, cx| {
                let Some(browse) = this.browse.as_mut() else {
                    return;
                };
                if browse.session.session() != request.session {
                    return;
                }
                browse.history_stats = stats;
                let appended = request.page >= browse.session.pages_loaded();
                let page = request.page;
                if browse.session.accept_page(request, result) == browse::Accepted::Applied {
                    let session = &browse.session;
                    let error = if appended {
                        session.append_error()
                    } else {
                        session.row_error(page * session.page_size())
                    };
                    let error = error.map(str::to_string);
                    this.finish_retried_page(page, error, cx);
                }
                let Some(browse) = this.browse.as_mut() else {
                    return;
                };
                if let Some(row) = browse.pending_row
                    && browse.session.row(row).is_some()
                {
                    browse.pending_row = None;
                    this.select_row(row, cx);
                }
                this.restore_scroll_anchor(cx);
                if page == 0 {
                    this.maybe_spawn_live_refresh(cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    // --- selection ---------------------------------------------------------

    /// Selects the history row `row` and starts reading its detail.
    pub(super) fn select_row(&mut self, row: usize, cx: &mut Context<Self>) {
        let Some(browse) = self.browse.as_mut() else {
            return;
        };
        let count = browse.session.row_count();
        if count == 0 {
            return;
        }
        let row = row.min(count - 1);
        self.list_scroll
            .scroll_to_item(row, ScrollStrategy::Nearest);
        if browse.session.row(row).is_none() {
            // Its page was evicted; select once it is read again.
            browse.pending_row = Some(row);
            self.show_history_rows(row..row + 1, cx);
            cx.notify();
            return;
        }
        browse.pending_row = None;
        browse.selection = browse.session.row(row).map(|summary| summary.id);
        browse.selection_note = None;
        browse.selection_check = None;
        let Some(request) = browse.session.select_row(row) else {
            return;
        };
        self.load_selection(request, cx);
        cx.notify();
    }

    /// Starts reading a newly selected exchange. Any search result belongs to
    /// the previous detail, so it is discarded.
    fn load_selection(&mut self, request: DetailRequest, cx: &mut Context<Self>) {
        self.message_search.invalidate();
        let Some(browse) = self.browse.as_mut() else {
            return;
        };
        browse.selected_at = Some(Instant::now());
        browse.headers_ms = None;
        browse.window_ms = None;
        // Dropping the previous tasks cancels reads not yet started; results
        // of started ones are discarded by the session's tags.
        browse.window_task = None;
        self.reset_body_cursor();
        self.spawn_detail(request, cx);
        self.load_annotation(cx);
    }

    pub(super) fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(browse) = self.browse.as_ref() else {
            return;
        };
        let count = browse.session.row_count();
        if count == 0 {
            return;
        }
        let next = match browse.session.selected_row() {
            Some(row) => (row as isize + delta).clamp(0, count as isize - 1) as usize,
            None => history_top_row(&self.list_scroll).min(count - 1),
        };
        self.select_row(next, cx);
    }

    pub(super) fn select_last(&mut self, cx: &mut Context<Self>) {
        let count = self.browse.as_ref().map_or(0, |b| b.session.row_count());
        if count > 0 {
            self.select_row(count - 1, cx);
            // Reaching the end reads the next page, if any.
            self.show_history_rows(count - 1..count, cx);
        }
    }

    pub(super) fn spawn_detail(&mut self, request: DetailRequest, cx: &mut Context<Self>) {
        let Some(browse) = self.browse.as_mut() else {
            return;
        };
        let reader = browse.detail_reader.clone();
        let executor = cx.background_executor().clone();
        browse.detail_task = Some(cx.spawn(async move |this, cx| {
            let Some((result, stats)) = run_read(executor, reader, move |r| request.run(r)).await
            else {
                return;
            };
            this.update(cx, |this, cx| {
                let Some(browse) = this.browse.as_mut() else {
                    return;
                };
                if browse.session.session() != request.session {
                    return;
                }
                browse.detail_stats = stats;
                let (accepted, window) = browse.session.accept_detail(request, result);
                if accepted == browse::Accepted::Applied {
                    browse.headers_ms = browse.selected_at.map(|t| t.elapsed().as_secs_f64() * 1e3);
                }
                if let Some(window) = window {
                    this.spawn_window(window, cx);
                }
                cx.notify();
            })
            .ok();
        }));
    }

    pub(super) fn spawn_window(&mut self, request: BodyWindowRequest, cx: &mut Context<Self>) {
        let Some(browse) = self.browse.as_mut() else {
            return;
        };
        let reader = browse.detail_reader.clone();
        let executor = cx.background_executor().clone();
        browse.window_task = Some(cx.spawn(async move |this, cx| {
            let Some((result, stats)) = run_read(executor, reader, move |r| request.run(r)).await
            else {
                return;
            };
            this.update(cx, |this, cx| {
                let Some(browse) = this.browse.as_mut() else {
                    return;
                };
                if browse.session.session() != request.session {
                    return;
                }
                browse.detail_stats = stats;
                if browse.session.accept_window(request, result) == browse::Accepted::Applied {
                    if browse.window_ms.is_none() {
                        browse.window_ms =
                            browse.selected_at.map(|t| t.elapsed().as_secs_f64() * 1e3);
                    }
                    this.reveal_message_hit();
                }
                cx.notify();
            })
            .ok();
        }));
    }

    // --- body view -----------------------------------------------------------

    pub(super) fn reset_body_cursor(&mut self) {
        self.body_cursor = 0;
        self.body_anchor = None;
        self.body_scroll.scroll_to_item(0, ScrollStrategy::Top);
    }

    pub(super) fn toggle_body_view(&mut self, cx: &mut Context<Self>) {
        self.message_search.invalidate();
        self.body_view = match self.body_view {
            BodyView::Hex => BodyView::Text,
            BodyView::Text => BodyView::Hex,
        };
        self.reset_body_cursor();
        cx.notify();
    }

    pub(super) fn toggle_direction(&mut self, cx: &mut Context<Self>) {
        let Some(browse) = self.browse.as_mut() else {
            return;
        };
        let DetailPane::Loaded(loaded) = browse.session.detail() else {
            return;
        };
        let next = match loaded.direction {
            MessageDirection::Request => MessageDirection::Response,
            MessageDirection::Response => MessageDirection::Request,
        };
        self.message_search.invalidate();
        browse.window_task = None;
        let request = browse.session.set_direction(next);
        self.reset_body_cursor();
        if let Some(request) = request {
            self.spawn_window(request, cx);
        }
        cx.notify();
    }

    pub(super) fn step_window(&mut self, delta: i64, cx: &mut Context<Self>) {
        let Some(browse) = self.browse.as_mut() else {
            return;
        };
        let Some(request) = browse.session.step_window(delta) else {
            return;
        };
        browse.window_task = None;
        self.reset_body_cursor();
        self.spawn_window(request, cx);
        cx.notify();
    }

    pub(super) fn ready_window(&self) -> Option<&BodyWindow> {
        let DetailPane::Loaded(loaded) = self.browse.as_ref()?.session.detail() else {
            return None;
        };
        match &loaded.body {
            BodyPane::Ready(window) => Some(window),
            _ => None,
        }
    }

    fn body_row_count(&self) -> usize {
        self.ready_window().map_or(0, |w| match self.body_view {
            BodyView::Hex => w.hex_row_count(),
            BodyView::Text => w.text.rows.len(),
        })
    }

    pub(super) fn move_body_cursor(&mut self, delta: isize, extend: bool, cx: &mut Context<Self>) {
        let rows = self.body_row_count();
        if rows == 0 {
            return;
        }
        if extend && self.body_view == BodyView::Hex {
            self.body_anchor.get_or_insert(self.body_cursor);
        } else {
            self.body_anchor = None;
        }
        self.body_cursor = (self.body_cursor as isize + delta).clamp(0, rows as isize - 1) as usize;
        self.body_scroll
            .scroll_to_item(self.body_cursor, ScrollStrategy::Nearest);
        cx.notify();
    }

    /// Copies the selected hex rows' exact bytes as hex pairs.
    pub(super) fn copy_body_bytes(&mut self, cx: &mut Context<Self>) {
        let copied = match (self.body_view, self.ready_window()) {
            (BodyView::Hex, Some(window)) => {
                let anchor = self.body_anchor.unwrap_or(self.body_cursor);
                let (start, bytes) = window.hex_rows_bytes(anchor, self.body_cursor);
                Some((start, bytes.len(), browse::hex_copy(bytes)))
            }
            _ => None,
        };
        match copied {
            Some((start, len, text)) => {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
                self.report(
                    format!(
                        "Copied bytes {start:#x}..{:#x} ({len} bytes) as hex.",
                        start + len as u64
                    ),
                    cx,
                );
            }
            None => self.report(
                "Nothing to copy: select hex rows of a loaded body window (Ctrl+T switches to hex).".to_string(),
                cx,
            ),
        }
    }

    // --- rendering -------------------------------------------------------------

    /// History table body: virtualized rows, or the reason there are none.
    pub(super) fn render_history(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let Some(browse) = self.browse.as_ref() else {
            let message =
                self.browse_error
                    .clone()
                    .unwrap_or_else(|| match self.core.project_info() {
                        Some(_) => "Reading history…".to_string(),
                        None => "No project open. Open a project with Ctrl+O.".to_string(),
                    });
            return status_note("history-empty", message);
        };
        let session = &browse.session;
        if session.row_count() == 0 {
            let message = match (session.page_error(), session.exhausted()) {
                // The failure and its Retry button are in the banner above.
                (Some(_), _) => "No history rows were read.".to_string(),
                (None, true) if self.history_filter != HistoryFilter::default() => {
                    "No exchanges match the history filter.".to_string()
                }
                (None, true) => "No capture yet.".to_string(),
                (None, false) => "Reading history…".to_string(),
            };
            return status_note("history-empty", message);
        }
        let tail = usize::from(!session.exhausted());
        let count = session.row_count() + tail;
        uniform_list(
            "history-rows",
            count,
            cx.processor(|this, range: Range<usize>, _window, cx| {
                // The list also renders row 0 alone to measure the row
                // height. Away from the top that is not the visible range:
                // reading for it would re-read an evicted page zero, which the
                // next page read evicts again, on every frame.
                let measuring = range == (0..1) && history_top_row(&this.list_scroll) > 0;
                if !measuring {
                    this.show_history_rows(range.clone(), cx);
                }
                range
                    .map(|row| this.render_history_row(row, cx))
                    .collect::<Vec<_>>()
            }),
        )
        .flex_1()
        .track_scroll(&self.list_scroll)
        .into_any_element()
    }

    fn render_history_row(&self, row: usize, cx: &mut Context<Self>) -> AnyElement {
        let Some(browse) = self.browse.as_ref() else {
            return div().id(("history-row", row)).into_any_element();
        };
        let session = &browse.session;
        let base = div()
            .id(("history-row", row))
            .test_support()
            .w_full()
            .overflow_hidden()
            .h(px(HISTORY_ROW_HEIGHT))
            .flex()
            .items_center()
            .px_2()
            .gap_2()
            .font_family(MONO)
            .text_xs();
        // A failure stays until retried with F5 or the banner's Retry
        // button; repainting does not read the page again. These rows only
        // report it: they are not controls.
        if row >= session.row_count() {
            let failed = session.append_error();
            let text = match failed {
                Some(err) => format!("Could not read more history: {err}. Retry with F5."),
                None => "Reading more history…".to_string(),
            };
            return base
                .role(Role::Status)
                .aria_label(text.clone())
                .text_color(if failed.is_some() {
                    rgb(0xf38ba8)
                } else {
                    rgb(0x9399b2)
                })
                .child(text)
                .into_any_element();
        }
        if let Some(err) = session.row_error(row) {
            let text = format!("Row {} not read: {err}. Retry with F5.", row + 1);
            return base
                .role(Role::ListBoxOption)
                .aria_label(text.clone())
                .aria_position_in_set(row + 1)
                .aria_size_of_set(session.row_count())
                .text_color(rgb(0xf38ba8))
                .child(text)
                .into_any_element();
        }
        let Some(summary) = session.row(row) else {
            return base
                .role(Role::ListBoxOption)
                .aria_label(format!("Row {} loading", row + 1))
                .text_color(rgb(0x6c7086))
                .child("…")
                .into_any_element();
        };
        let selected = session.selected() == Some(summary.id);
        let status = summary
            .status_code
            .map_or_else(|| "—".to_string(), |s| s.to_string());
        let status_color = match summary.status_code {
            None => rgb(0x9399b2),
            Some(200..=299) => rgb(0xa6e3a1),
            Some(300..=399) => rgb(0x89b4fa),
            Some(400..=499) => rgb(0xf9e2af),
            Some(_) => rgb(0xf38ba8),
        };
        let state = state_text(summary);
        let marked = self.is_export_marked(summary.id);
        // From the loaded summary only: labelling reads no detail or body.
        let scope_label = self.scope_label(summary);
        let label = format!(
            "Exchange {}, {} {}{}, status {}, {}, {}{}",
            summary.seq,
            summary.method,
            summary.authority,
            summary.path,
            summary
                .status_code
                .map_or_else(|| "none".to_string(), |s| s.to_string()),
            state,
            scope::scope_row_label(scope_label),
            if marked { ", marked for export" } else { "" }
        );
        let cell = |w: f32| {
            div()
                .w(px(w))
                .flex_shrink_0()
                .overflow_hidden()
                .whitespace_nowrap()
        };
        base
            // AccessKit's Windows adapter does not expose selection on table
            // rows (M0.1 finding 1), so the history is a listbox of options.
            .role(Role::ListBoxOption)
            .aria_label(label)
            .aria_selected(selected)
            .aria_position_in_set(row + 1)
            .aria_size_of_set(session.row_count())
            .when(selected, |d| d.aria_active_descendant())
            .cursor_pointer()
            .when(selected, |d| d.bg(rgb(0x45475a)))
            .when(!selected && row % 2 == 1, |d| d.bg(rgb(0x1f1f2e)))
            .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                window.focus(&this.history_focus, cx);
                if super::export::is_mark_click(event) {
                    this.toggle_export_mark_at_row(row, cx);
                } else {
                    this.select_row(row, cx);
                }
            }))
            .child(self.render_export_mark(row, summary.id, summary.seq, cx))
            .child(cell(56.).child(summary.seq.to_string()))
            .child(
                cell(40.)
                    .text_color(scope::scope_cell_color(scope_label))
                    .child(scope::scope_cell_text(scope_label)),
            )
            .child(cell(64.).child(summary.method.clone()))
            .child(cell(150.).child(summary.authority.clone()))
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .child(summary.path.clone()),
            )
            .child(cell(44.).text_color(status_color).child(status))
            .child(
                cell(136.)
                    .text_color(state_color(summary.state))
                    .child(state),
            )
            .into_any_element()
    }

    /// Request/response inspector.
    pub(super) fn render_detail(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(browse) = self.browse.as_ref() else {
            let message = if self.core.project_info().is_some() {
                "Reading history…"
            } else {
                "No project open."
            };
            return status_note("detail-empty", message.to_string());
        };
        if let Some(note) = &browse.selection_note {
            return status_note("detail-empty", note.clone());
        }
        let message = match browse.session.detail() {
            DetailPane::Empty if browse.selection.is_some() => {
                "Checking the selected exchange against the history filter…".to_string()
            }
            DetailPane::Empty
                if self.history_filter != HistoryFilter::default()
                    && browse.session.row_count() == 0
                    && browse.session.exhausted() =>
            {
                "No exchanges match the history filter.".to_string()
            }
            DetailPane::Empty if browse.session.row_count() == 0 && browse.session.exhausted() => {
                "No capture yet. Recorded exchanges will appear here.".to_string()
            }
            DetailPane::Empty => {
                "Select an exchange (Up/Down in the history) to inspect its headers and body."
                    .to_string()
            }
            DetailPane::Loading { exchange_id } => {
                format!("Reading headers of exchange {exchange_id}…")
            }
            DetailPane::Failed {
                exchange_id,
                message,
            } => format!("Could not read exchange {exchange_id}: {message}"),
            DetailPane::Loaded(_) => String::new(),
        };
        if !message.is_empty() {
            return status_note("detail-empty", message);
        }
        let DetailPane::Loaded(loaded) = browse.session.detail() else {
            unreachable!("handled above");
        };
        let loaded: &LoadedDetail = loaded;
        let summary = &loaded.detail.summary;
        let title = format!(
            "Exchange {} · {} {}{} · {}",
            summary.seq,
            summary.method,
            summary.authority,
            summary.path,
            state_text(summary)
        );
        let request = header_block("request-headers", &loaded.detail.request);
        let response = match &loaded.detail.response {
            Some(revision) => header_block("response-headers", revision),
            None => status_note(
                "response-missing",
                format!(
                    "No response recorded. The exchange is {}.",
                    browse::exchange_state_label(summary.state)
                ),
            ),
        };
        let body_state = body_state_text(loaded, self.body_view);
        let rows = self.body_row_count();
        let focused = self.detail_focus.is_focused(window);
        let tab = |id: &'static str, label: &'static str, active: bool| {
            div()
                .id(id)
                .role(Role::Tab)
                .aria_label(label)
                .aria_selected(active)
                .px_2()
                .rounded_sm()
                .when(active, |d| d.bg(rgb(0x45475a)))
                .child(label)
        };
        div()
            .id("detail-content")
            .flex()
            .flex_col()
            .size_full()
            .min_h_0()
            .child(
                div()
                    .id("detail-title")
                    .test_support()
                    .role(Role::Heading)
                    .aria_label(title.clone())
                    .px_2()
                    .py_1()
                    .text_color(rgb(0xf5e0dc))
                    .child(title),
            )
            .child(self.render_detail_scope(summary))
            .child(self.render_annotation(summary.id, window, cx))
            .child(
                div()
                    .id("headers")
                    .flex()
                    .flex_col()
                    .gap_1()
                    .max_h(relative(0.45))
                    .overflow_y_scroll()
                    .px_2()
                    .child(request)
                    .child(response),
            )
            .child(
                div()
                    .id("body-tabs")
                    .role(Role::TabList)
                    .aria_label("Body view")
                    .flex()
                    .gap_2()
                    .px_2()
                    .pt_1()
                    .child(tab(
                        "tab-request",
                        "Request body",
                        loaded.direction == MessageDirection::Request,
                    ))
                    .child(tab(
                        "tab-response",
                        "Response body",
                        loaded.direction == MessageDirection::Response,
                    ))
                    .child(div().w(px(12.)))
                    .child(tab("tab-hex", "Hex", self.body_view == BodyView::Hex))
                    .child(tab("tab-text", "Text", self.body_view == BodyView::Text))
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_xs()
                            .text_color(rgb(0x9399b2))
                            .child(
                                "Ctrl+R request/response · Ctrl+T hex/text · Ctrl+PgUp/PgDn window",
                            ),
                    ),
            )
            .child(
                div()
                    .id("body-state")
                    .test_support()
                    .role(Role::Status)
                    .aria_label(body_state.clone())
                    .px_2()
                    .text_xs()
                    .text_color(rgb(0xbac2de))
                    .child(body_state),
            )
            .child(self.render_message_search(loaded, window, cx))
            .child(
                div()
                    .id("body")
                    .role(Role::ListBox)
                    .aria_label(match self.body_view {
                        BodyView::Hex => "Body hex rows",
                        BodyView::Text => "Body decoded text rows",
                    })
                    .flex_1()
                    .min_h_0()
                    .font_family(MONO)
                    .text_xs()
                    .when(focused, |d| d.border_1().border_color(rgb(0xf5c2e7)))
                    .child(
                        uniform_list(
                            "body-rows",
                            rows,
                            cx.processor(|this, range: Range<usize>, _window, _cx| {
                                this.render_body_rows(range)
                            }),
                        )
                        .size_full()
                        .track_scroll(&self.body_scroll),
                    ),
            )
            .into_any_element()
    }

    fn render_body_rows(&self, range: Range<usize>) -> Vec<AnyElement> {
        let Some(window) = self.ready_window() else {
            return Vec::new();
        };
        let anchor = self.body_anchor.unwrap_or(self.body_cursor);
        let (first, last) = (anchor.min(self.body_cursor), anchor.max(self.body_cursor));
        let search_rows = self.message_search.match_rows(window);
        range
            .map(|row| {
                let line = match self.body_view {
                    BodyView::Hex => window.hex_row(row),
                    BodyView::Text => window.text.rows.get(row).cloned().unwrap_or_default(),
                };
                let in_selection = row >= first && row <= last;
                let cursor = row == self.body_cursor;
                let search_match = search_rows.as_ref().is_some_and(|rows| rows.contains(&row));
                div()
                    .id(("body-row", row))
                    .test_support()
                    .role(Role::ListBoxOption)
                    .aria_label(if search_match {
                        format!("Search match. {line}")
                    } else {
                        line.clone()
                    })
                    .aria_selected(in_selection)
                    .when(cursor, |d| d.aria_active_descendant())
                    .h(px(18.))
                    .px_2()
                    .whitespace_nowrap()
                    .when(in_selection, |d| d.bg(rgb(0x313244)))
                    .when(search_match, |d| d.bg(rgb(0x594b39)))
                    .when(cursor, |d| d.border_l_2().border_color(rgb(0xf5c2e7)))
                    .child(line)
                    .into_any_element()
            })
            .collect()
    }
}

fn status_note(id: &'static str, message: String) -> AnyElement {
    div()
        .id(id)
        .test_support()
        .role(Role::Status)
        .aria_label(message.clone())
        .p_4()
        .text_color(rgb(0x9399b2))
        .child(message)
        .into_any_element()
}

fn state_text(summary: &ExchangeSummary) -> String {
    match (summary.state, summary.has_response) {
        (ExchangeState::Complete, _) => "complete".to_string(),
        (ExchangeState::Active, _) => "in progress".to_string(),
        (state, false) => format!("{}, no response", browse::exchange_state_label(state)),
        (state, true) => browse::exchange_state_label(state).to_string(),
    }
}

fn state_color(state: ExchangeState) -> Rgba {
    match state {
        ExchangeState::Complete => rgb(0x9399b2),
        ExchangeState::Active => rgb(0x89b4fa),
        _ => rgb(0xf9e2af),
    }
}

const fn fidelity_label(fidelity: HeaderFidelity) -> &'static str {
    match fidelity {
        HeaderFidelity::ParsedFields => "parsed fields",
        HeaderFidelity::Reconstructed => "reconstructed",
        HeaderFidelity::WireObserved => "observed on the wire",
    }
}

/// Start line and ordered header fields of one message, as stored.
fn header_block(id: &'static str, revision: &MessageRevision) -> AnyElement {
    let (start_line, heading) = match revision.direction {
        MessageDirection::Request => (
            format!("{} request", revision.protocol_version),
            "Request headers",
        ),
        MessageDirection::Response => (
            format!(
                "{} {} {}",
                revision.protocol_version,
                revision
                    .status_code
                    .map_or_else(String::new, |s| s.to_string()),
                revision.reason_phrase.as_deref().unwrap_or("")
            ),
            "Response headers",
        ),
    };
    let summary = format!(
        "{heading} · {start_line} · {} field{} ({})",
        revision.headers.len(),
        if revision.headers.len() == 1 { "" } else { "s" },
        fidelity_label(revision.fidelity)
    );
    let rows = revision.headers.iter().enumerate().map(|(i, field)| {
        let value = browse::escape_header_value(&field.value);
        div()
            .id(("header", i))
            .role(Role::Row)
            .aria_label(format!("{}: {value}", field.name))
            .flex()
            .gap_2()
            .child(
                div()
                    .w(px(160.))
                    .flex_shrink_0()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_color(rgb(0x89b4fa))
                    .child(field.name.clone()),
            )
            .child(div().min_w_0().overflow_hidden().child(value))
    });
    div()
        .id(id)
        .role(Role::Table)
        .aria_label(summary.clone())
        .flex()
        .flex_col()
        .font_family(MONO)
        .text_xs()
        .child(div().text_color(rgb(0xa6adc8)).child(summary))
        .children(rows)
        .into_any_element()
}

/// One line explaining what the body area shows: completeness, capture layer
/// and window, or why there is no body.
fn body_state_text(loaded: &LoadedDetail, view: BodyView) -> String {
    let direction = browse::direction_label(loaded.direction);
    match &loaded.body {
        BodyPane::Absent(reason) => reason.clone(),
        BodyPane::Empty => {
            let state = loaded
                .body_meta()
                .map_or_else(String::new, browse::body_completeness_label);
            format!("The {direction} body is empty ({state}).")
        }
        BodyPane::Loading { offset } => {
            format!("Reading the {direction} body window at byte {offset:#x}…")
        }
        BodyPane::Failed(err) => format!("Could not read the {direction} body: {err}"),
        BodyPane::Ready(window) => {
            let state = browse::body_state_text(
                window.committed_len,
                window.expected_len,
                window.completeness,
                window.terminal_reason.as_deref(),
            );
            let range = format!(
                "bytes {:#x}..{:#x} of {}",
                window.offset,
                window.end(),
                window.committed_len
            );
            let layer = browse::capture_layer_label(window.capture_layer);
            match view {
                BodyView::Hex => format!(
                    "{direction} body: {state}; {layer}. Hex, {range}. Shift+Up/Down selects rows, Ctrl+C copies them as hex."
                ),
                BodyView::Text => {
                    let t = &window.text;
                    let mut notes = format!(
                        "{} decode error{}",
                        t.decode_errors,
                        if t.decode_errors == 1 { "" } else { "s" }
                    );
                    if let Some(at) = t.first_error_offset {
                        notes.push_str(&format!(", first at byte {at:#x}"));
                    }
                    if t.leading_continuation > 0 {
                        notes.push_str(&format!(
                            "; {} byte(s) continue a character from the previous window",
                            t.leading_continuation
                        ));
                    }
                    if t.trailing_incomplete > 0 {
                        notes.push_str(&format!(
                            "; {} byte(s) start a character completed in the next window",
                            t.trailing_incomplete
                        ));
                    }
                    format!(
                        "{direction} body: {state}; {layer}. Decoded as {}, {range}. {notes}. NUL shows as ␀, invalid bytes as �; stored bytes are unchanged.",
                        t.encoding
                    )
                }
            }
        }
    }
}

/// Index of the first visible history row, from the table's scroll offset.
/// The list's recorded item size is its viewport, not a row, so the row
/// height comes from the layout constant.
pub(super) fn history_top_row(handle: &UniformListScrollHandle) -> usize {
    let offset = -handle.0.borrow().base_handle.offset().y.as_f32();
    (offset / HISTORY_ROW_HEIGHT).max(0.0) as usize
}

// --- smoke evidence ------------------------------------------------------------

/// Polls `view` every few milliseconds until `done` holds or `limit` passes.
pub(super) async fn wait_until(
    view: &WeakEntity<WorkbenchView>,
    cx: &mut AsyncApp,
    limit: Duration,
    done: impl Fn(&WorkbenchView) -> bool,
) -> bool {
    let start = Instant::now();
    loop {
        match view.read_with(cx, |this, _| done(this)) {
            Ok(true) => return true,
            Ok(false) if start.elapsed() < limit => {}
            _ => return false,
        }
        cx.background_executor()
            .timer(Duration::from_millis(2))
            .await;
    }
}

const fn completeness_tag(completeness: BodyCompleteness) -> &'static str {
    match completeness {
        BodyCompleteness::InProgress => "in_progress",
        BodyCompleteness::Complete => "complete",
        BodyCompleteness::Interrupted => "interrupted",
        BodyCompleteness::Truncated => "truncated",
        BodyCompleteness::Failed => "failed",
    }
}

/// One diagnostic line for the selected body's metadata, without body bytes or
/// raw terminal reasons that could include request targets.
fn smoke_body_line(loaded: &LoadedDetail) -> String {
    let direction = browse::direction_label(loaded.direction);
    match &loaded.body {
        BodyPane::Absent(reason) => format!("direction={direction} state=absent ({reason})"),
        BodyPane::Empty => {
            let completeness = loaded
                .body_meta()
                .map_or("unknown", |meta| completeness_tag(meta.completeness));
            format!("direction={direction} state=empty completeness={completeness}")
        }
        BodyPane::Loading { offset } => {
            format!("direction={direction} state=loading offset={offset:#x}")
        }
        BodyPane::Failed(err) => format!("direction={direction} state=failed error={err}"),
        BodyPane::Ready(window) => {
            let body_id = loaded
                .body_meta()
                .map_or_else(|| "none".to_string(), |meta| meta.id.to_string());
            let completeness = completeness_tag(window.completeness);
            let layer = browse::capture_layer_label(window.capture_layer);
            let expected = window
                .expected_len
                .map_or_else(|| "unknown".to_string(), |n| n.to_string());
            format!(
                "direction={direction} body_id={body_id} completeness={completeness} committed_len={} expected_len={expected} layer={layer:?}",
                window.committed_len
            )
        }
    }
}

fn stats_text(stats: &ReadStats) -> String {
    format!(
        "summary_queries={} summary_rows={} detail_reads={} body_range_reads={} body_chunk_rows={} body_bytes={}",
        stats.summary_queries,
        stats.summary_rows,
        stats.detail_reads,
        stats.body_range_reads,
        stats.body_chunk_rows,
        stats.body_bytes
    )
}

/// Smoke-launch evidence for M1.3 through the same controller calls the
/// table and keyboard use: pages the whole history by asking for the row
/// after the last paged one, selects `row`, waits for its headers and first
/// body window, and checks the read counters. Returns the log lines and
/// whether every check held.
pub(super) async fn smoke_browse(
    view: WeakEntity<WorkbenchView>,
    row: usize,
    cx: &mut AsyncApp,
) -> (Vec<String>, bool) {
    let limit = Duration::from_secs(300);
    let mut lines = Vec::new();
    let mut ok = true;
    if !wait_until(&view, cx, limit, |this| {
        this.browse_error.is_some()
            || this
                .browse
                .as_ref()
                .is_some_and(|b| !b.session.page_loading())
    })
    .await
    {
        return (vec!["browse: history did not load".to_string()], false);
    }
    let start = Instant::now();
    loop {
        let state = view.read_with(cx, |this, _| {
            this.browse.as_ref().map(|b| {
                (
                    b.session.row_count(),
                    b.session.exhausted() || b.session.page_error().is_some(),
                    b.session.page_loading(),
                )
                // A failed page is never read again without a retry, so a
                // failure ends paging; it fails the smoke below.
            })
        });
        let Ok(Some((rows, done, loading))) = state else {
            let error = view
                .read_with(cx, |this, _| this.browse_error.clone())
                .ok()
                .flatten();
            return (
                vec![format!(
                    "browse: no history ({})",
                    error.unwrap_or_default()
                )],
                false,
            );
        };
        if done && !loading {
            break;
        }
        if start.elapsed() > limit {
            return (vec!["browse: paging timed out".to_string()], false);
        }
        if !loading {
            view.update(cx, |this, cx| this.show_history_rows(rows..rows + 1, cx))
                .ok();
        }
        cx.background_executor()
            .timer(Duration::from_millis(1))
            .await;
    }
    let paged_ms = start.elapsed().as_secs_f64() * 1e3;
    let Ok(Some(history)) = view.read_with(cx, |this, _| {
        this.browse.as_ref().map(|b| {
            (
                b.session.pages_loaded(),
                b.session.row_count(),
                b.session.resident_pages(),
                b.session.resident_rows(),
                b.session.high_water(),
                b.session.page_error().map(str::to_string),
                b.history_stats,
                b.detail_stats,
            )
        })
    }) else {
        return (vec!["browse: closed while paging".to_string()], false);
    };
    let (pages, rows, resident_pages, resident_rows, high_water, page_error, hist, det) = history;
    lines.push(format!(
        "history paged: pages={pages} rows={rows} resident_pages={resident_pages} resident_rows={resident_rows} high_water={} elapsed_ms={paged_ms:.1}{}",
        high_water.map_or_else(|| "none".to_string(), |h| h.to_string()),
        page_error.map_or_else(String::new, |e| format!(" error={e}"))
    ));
    lines.push(format!(
        "history connection after paging: {}",
        stats_text(&hist)
    ));
    lines.push(format!(
        "detail connection before selection: {}",
        stats_text(&det)
    ));
    if hist.body_chunk_rows != 0 || hist.body_range_reads != 0 || det != ReadStats::default() {
        lines.push("CHECK FAILED: paging read body data or touched the detail connection".into());
        ok = false;
    }
    let complete = view
        .read_with(cx, |this, _| {
            this.browse.as_ref().is_some_and(|b| b.session.complete())
        })
        .unwrap_or(false);
    if !complete {
        lines.push(
            "CHECK FAILED: paging did not read the whole history (a page failed or the end was not reached)"
                .into(),
        );
        return (lines, false);
    }
    if rows == 0 {
        lines.push("no exchanges to select".to_string());
        return (lines, ok);
    }

    view.update(cx, |this, cx| {
        this.list_scroll.scroll_to_item(row, ScrollStrategy::Top);
        this.select_row(row, cx);
    })
    .ok();
    let settled = wait_until(&view, cx, limit, |this| {
        this.browse
            .as_ref()
            .is_some_and(|b| match b.session.detail() {
                DetailPane::Loaded(d) => !matches!(d.body, BodyPane::Loading { .. }),
                DetailPane::Failed { .. } => true,
                // The row's evicted page failed to read again.
                _ => b.session.row_error(row).is_some(),
            })
    })
    .await;
    if !settled {
        lines.push("CHECK FAILED: the selected detail did not load".into());
        return (lines, false);
    }
    let report = view.read_with(cx, |this, _| {
        let b = this.browse.as_ref()?;
        let DetailPane::Loaded(d) = b.session.detail() else {
            return Some(vec![format!("detail failed: {:?}", b.session.detail())]);
        };
        let s = &d.detail.summary;
        let mut out = vec![
            format!(
                "selected row={row} seq={} exchange={} method={} authority_bytes={} path_bytes={} status={} state={}",
                s.seq,
                s.id,
                s.method,
                s.authority.len(),
                s.path.len(),
                s.status_code.map_or_else(|| "none".to_string(), |c| c.to_string()),
                state_text(s)
            ),
            format!(
                "detail: request_headers={} response_headers={} headers_ms={:.1}",
                d.detail.request.headers.len(),
                d.detail
                    .response
                    .as_ref()
                    .map_or_else(|| "none".to_string(), |r| r.headers.len().to_string()),
                b.headers_ms.unwrap_or(f64::NAN)
            ),
            format!("body: {}", smoke_body_line(d)),
        ];
        if let BodyPane::Ready(w) = &d.body {
            out.push(format!(
                "body window: offset={:#x} len={} (bound {}) hex_rows={} window_ms={:.1}",
                w.offset,
                w.bytes.len(),
                browse::BODY_WINDOW_LEN,
                w.hex_row_count(),
                b.window_ms.unwrap_or(f64::NAN),
            ));
        }
        out.push(format!(
            "history connection after selection: {}",
            stats_text(&b.history_stats)
        ));
        out.push(format!(
            "detail connection after selection: {}",
            stats_text(&b.detail_stats)
        ));
        let expect_window = matches!(d.body, BodyPane::Ready(_));
        let det = b.detail_stats;
        let hist = b.history_stats;
        let pass = hist.body_chunk_rows == 0
            && det.detail_reads == 1
            && det.body_range_reads == u64::from(expect_window)
            && (det.body_chunk_rows > 0) == expect_window
            && det.body_bytes <= browse::BODY_WINDOW_LEN as u64;
        out.push(if pass {
            format!(
                "check: paging read 0 body chunks; selection read headers, then {} bounded body window(s)",
                det.body_range_reads
            )
        } else {
            "CHECK FAILED: unexpected body reads around selection".to_string()
        });
        Some(out)
    });
    match report {
        Ok(Some(more)) => {
            ok &= !more
                .iter()
                .any(|l| l.starts_with("CHECK FAILED") || l.starts_with("detail failed"));
            lines.extend(more);
        }
        _ => {
            lines.push("browse closed before the report".to_string());
            ok = false;
        }
    }
    (lines, ok)
}
