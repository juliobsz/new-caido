//! History browsing of the open project: pages, selection, detail and the
//! bounded body window.
//!
//! All reads run on the background executor through two read-only WAL
//! connections: one for history pages and one for the selected exchange's
//! detail and body window, so a body read never queues behind paging. The
//! core's [`BrowseSession`] tags every request; results that arrive after the
//! project, selection, direction or window changed are discarded.

use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use gpui_kit::*;
use workbench_core::browse::{
    self, BodyWindowRequest, BrowseSession, DEFAULT_PAGE_SIZE, DetailPane, DetailRequest,
    PageRequest,
};
use workbench_core::{ExchangeId, ExchangeSummary, ProjectReader, ReadStats};

use workbench_core::tools::query::{DEFAULT_BODY_LIMIT, ReadError, ReaderView};

use super::AppState;

/// A reader shared with background reads. Taken out (and closed) under the
/// lock before the project closes; a read that finds it gone is dropped.
pub(crate) type SharedReader = Arc<Mutex<Option<ProjectReader>>>;

fn lock(reader: &SharedReader) -> MutexGuard<'_, Option<ProjectReader>> {
    reader
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

pub(crate) fn shared(reader: ProjectReader) -> SharedReader {
    Arc::new(Mutex::new(Some(reader)))
}

/// Reuse one read connection per tool until the project closes.
pub(super) fn tool_reader(
    slot: &mut Option<SharedReader>,
    core: &workbench_core::WorkbenchCore,
) -> Result<SharedReader, workbench_core::ProjectError> {
    if let Some(reader) = slot {
        return Ok(reader.clone());
    }
    let reader = shared(core.open_reader()?);
    *slot = Some(reader.clone());
    Ok(reader)
}

/// Closes readers of a closed project. Blocks until in-flight reads end, so
/// call it off the UI thread.
pub(crate) fn close_readers(readers: Vec<SharedReader>) {
    for reader in readers {
        if let Some(reader) = lock(&reader).take() {
            let _ = reader.close();
        }
    }
}

/// Runs `read` on `reader` off the UI thread, returning `None` if the reader
/// was closed first.
pub(crate) async fn run_read<T: Send + 'static>(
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

/// Browse state of the open project.
pub(crate) struct Browse {
    pub(crate) session: BrowseSession,
    cancel: Arc<AtomicBool>,
    pub(crate) history_reader: SharedReader,
    pub(crate) detail_reader: SharedReader,
    detail_task: Option<Task<()>>,
    window_task: Option<Task<()>>,
    /// Kept even when the current filter excludes this exchange.
    pub(crate) selection: Option<ExchangeId>,
    selection_check: Option<Task<()>>,
    pub(crate) selection_note: Option<String>,
    /// Read activity of the history connection, as of the last page read.
    pub(crate) history_stats: ReadStats,
    /// Read activity of the detail connection, as of the last detail read.
    pub(crate) detail_stats: ReadStats,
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
    pub(crate) selected_at: Option<Instant>,
    pub(crate) headers_ms: Option<f64>,
    pub(crate) window_ms: Option<f64>,
}

impl Browse {
    pub fn cancel_query(&self) {
        self.cancel.store(true, Ordering::Relaxed);
    }

    pub(crate) fn readers(&self) -> Vec<SharedReader> {
        vec![self.history_reader.clone(), self.detail_reader.clone()]
    }

    fn new(session: BrowseSession, history: ProjectReader, detail: ProjectReader) -> Self {
        Self {
            session,
            cancel: Default::default(),
            history_reader: shared(history),
            detail_reader: shared(detail),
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
        }
    }
}

impl AppState {
    // --- reading ---------------------------------------------------------------

    /// Rows in the history of the open project (live plus paged).
    pub fn history_len(&self) -> usize {
        self.browse.as_ref().map_or(0, |b| b.session.row_count())
    }

    /// Summary at `row`, if its page is resident.
    pub fn history_row(&self, row: usize) -> Option<&ExchangeSummary> {
        self.browse.as_ref()?.session.row(row)
    }

    pub fn history_loading(&self) -> bool {
        self.browse
            .as_ref()
            .is_some_and(|b| b.session.page_loading() && b.session.row_count() == 0)
    }

    pub fn selected_row(&self) -> Option<usize> {
        self.browse.as_ref()?.session.selected_row()
    }

    pub fn selected_exchange(&self) -> Option<ExchangeId> {
        self.browse.as_ref()?.selection
    }

    pub fn detail(&self) -> Option<&DetailPane> {
        Some(self.browse.as_ref()?.session.detail())
    }

    // --- lifecycle ---------------------------------------------------------------

    /// Opens the read connections of the just-opened project and reads the
    /// first history page.
    pub(crate) fn start_browse(&mut self, cx: &mut Context<Self>) {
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
        self.messages.open(self.core.open_reader().ok());
        self.extras.open(self.core.open_reader().ok());
        self.next_session += 1;
        self.browse = Some(Browse::new(
            BrowseSession::new(self.next_session, info.id, DEFAULT_PAGE_SIZE),
            history,
            detail,
        ));
        self.scroll_request = Some(0);
        let first = self
            .browse
            .as_mut()
            .and_then(|b| b.session.next_page_request());
        if let Some(request) = first {
            self.spawn_page(request, cx);
        }
    }

    // --- filtering ---------------------------------------------------------------

    /// Applies a typed filter after a short debounce. Invalid text keeps the
    /// previous results and shows the parse error.
    pub fn set_filter_text(&mut self, query: String, cx: &mut Context<Self>) {
        if query == self.filter_query {
            return;
        }
        self.filter_query = query;
        self.filter_error = None;
        let timer = cx.background_executor().timer(Duration::from_millis(150));
        self.filter_task = Some(cx.spawn(async move |this, cx| {
            timer.await;
            this.update(cx, |this, cx| this.apply_filter_text(cx)).ok();
        }));
        cx.notify();
    }

    /// Applies the current filter text now.
    pub(crate) fn apply_filter_text(&mut self, cx: &mut Context<Self>) {
        self.filter_task = None;
        let result = (!self.filter_query.trim().is_empty())
            .then(|| self.saved_filters.compile(&self.filter_query))
            .transpose();
        match result {
            Ok(filter) => {
                self.filter_error = None;
                self.saved_filters.span = None;
                if self.history_filter.as_ref().map(|q| q.expression())
                    != filter.as_ref().map(|q| q.expression())
                {
                    self.history_filter = filter;
                    self.reload_filtered_history(true, cx);
                }
            }
            Err(error) => {
                let column = self.filter_query
                    [..self.filter_query.floor_char_boundary(error.span.start)]
                    .chars()
                    .count()
                    + 1;
                self.saved_filters.span = Some(error.span);
                self.filter_error = Some(format!(
                    "{} at column {column}. Previous results remain visible.",
                    error.message
                ));
            }
        }
        cx.notify();
    }

    pub(crate) fn reload_filtered_history(&mut self, reset_scroll: bool, cx: &mut Context<Self>) {
        let Some(browse) = self.browse.as_mut() else {
            return;
        };
        self.next_session += 1;
        browse.cancel_query();
        browse.cancel = Default::default();
        browse.session = BrowseSession::new(
            self.next_session,
            browse.session.project_id().clone(),
            DEFAULT_PAGE_SIZE,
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
            self.scroll_request = Some(0);
        }
        // An old refresh may already have consumed capture notifications.
        self.live_refresh_needed = self.history_filter.is_none();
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
    /// rows match, keeping the selection and the row at the top of the view.
    pub(crate) fn requery_filtered_history(&mut self, cx: &mut Context<Self>) {
        let top = self.history_top;
        let Some(browse) = self.browse.as_mut() else {
            return;
        };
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
        self.live_refresh_needed = self.history_filter.is_none();
        if let Some(request) = self
            .browse
            .as_mut()
            .and_then(|b| b.session.next_page_request())
        {
            self.spawn_page(request, cx);
        }
        self.check_filtered_selection(cx);
    }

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
            self.scroll_request = Some(row);
        } else if !session.anchor_pending()
            || session.exhausted()
            || session.append_error().is_some()
        {
            session.clear_anchor();
            browse.scroll_anchor = None;
            let count = session.row_count();
            if count > 0 {
                self.scroll_request = Some(fallback.min(count - 1));
            }
        } else if let Some(request) = session.next_page_request() {
            self.spawn_page(request, cx);
        }
    }

    pub(crate) fn check_filtered_selection(&mut self, cx: &mut Context<Self>) {
        let Some(browse) = self.browse.as_mut() else {
            return;
        };
        let Some(id) = browse.selection else {
            return;
        };
        let Some(filter) = self.history_filter.clone() else {
            let request = browse.session.select(Some(id));
            if let Some(request) = request {
                self.load_selection(request, cx);
            }
            return;
        };
        let reader = browse.history_reader.clone();
        let cancel = browse.cancel.clone();
        let session = browse.session.session();
        let executor = cx.background_executor().clone();
        browse.selection_check = Some(cx.spawn(async move |this, cx| {
            let Some((result, _)) = run_read(executor, reader, move |reader| {
                let rows = reader.read_exchange_summaries(&[id])?;
                let Some(row) = rows.first() else {
                    return Ok(false);
                };
                let scopes = workbench_core::ScopeRules::new(reader.scope_rules()?);
                filter.matches(
                    &mut ReaderView::new(reader, row, &scopes, Some(&row.source)),
                    DEFAULT_BODY_LIMIT,
                    &cancel,
                )
            })
            .await
            else {
                return;
            };
            this.update(cx, |this, cx| {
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
                    this.messages.clear();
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

    /// Reports the rows the table shows; reads the pages they need and the
    /// row extras (length, MIME type, markers) of resident rows.
    pub fn show_history_rows(&mut self, rows: Range<usize>, cx: &mut Context<Self>) {
        let Some(browse) = self.browse.as_mut() else {
            return;
        };
        self.history_top = rows.start;
        for request in browse.session.show_rows(rows.clone()) {
            self.spawn_page(request, cx);
        }
        self.columns.visible = rows.clone();
        self.load_columns(cx);
        self.load_row_extras(rows, cx);
    }

    /// Why the history cannot show every row, if a read failed.
    pub fn history_failure(&self) -> Option<String> {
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

    /// Reads the failed history again, or reopens the history readers.
    pub fn retry_history(&mut self, cx: &mut Context<Self>) {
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

    fn spawn_page(&mut self, request: PageRequest, cx: &mut Context<Self>) {
        let Some(browse) = self.browse.as_ref() else {
            return;
        };
        let reader = browse.history_reader.clone();
        let executor = cx.background_executor().clone();
        let read_request = request.clone();
        let query = self.history_filter.clone();
        let cancel = browse.cancel.clone();
        cx.spawn(async move |this, cx| {
            let Some((result, stats)) = run_read(executor, reader, move |r| match query {
                None => read_request.run(r),
                Some(query) => query
                    .page(
                        r,
                        read_request.before_seq,
                        read_request.limit,
                        DEFAULT_BODY_LIMIT,
                        &cancel,
                    )
                    .map(|p| browse::HistoryPage::from_rows(p.rows))
                    .map_err(|e| match e {
                        ReadError::Project(e) => e,
                        ReadError::Cancelled => workbench_core::ProjectError::InvalidState {
                            reason: "query cancelled",
                        },
                    }),
            })
            .await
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
                this.load_columns(cx);
                this.load_row_extras(this.columns.visible.clone(), cx);
                this.maybe_spawn_live_refresh(cx);
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    // --- selection ---------------------------------------------------------------

    /// Selects the history row `row` and starts reading its detail.
    pub fn select_row(&mut self, row: usize, cx: &mut Context<Self>) {
        let Some(browse) = self.browse.as_mut() else {
            return;
        };
        let count = browse.session.row_count();
        if count == 0 {
            return;
        }
        let row = row.min(count - 1);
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

    fn load_selection(&mut self, request: DetailRequest, cx: &mut Context<Self>) {
        let Some(browse) = self.browse.as_mut() else {
            return;
        };
        browse.selected_at = Some(Instant::now());
        browse.headers_ms = None;
        browse.window_ms = None;
        // Dropping the previous tasks cancels reads not yet started; results
        // of started ones are discarded by the session's tags.
        browse.window_task = None;
        self.messages.clear();
        self.spawn_detail(request, cx);
        self.load_annotation(cx);
    }

    pub(crate) fn spawn_detail(&mut self, request: DetailRequest, cx: &mut Context<Self>) {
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
                    this.load_messages(cx);
                }
                if let Some(window) = window {
                    this.spawn_window(window, cx);
                }
                cx.notify();
            })
            .ok();
        }));
    }

    pub(crate) fn spawn_window(&mut self, request: BodyWindowRequest, cx: &mut Context<Self>) {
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
                if browse.session.accept_window(request, result) == browse::Accepted::Applied
                    && browse.window_ms.is_none()
                {
                    browse.window_ms = browse.selected_at.map(|t| t.elapsed().as_secs_f64() * 1e3);
                }
                cx.notify();
            })
            .ok();
        }));
    }
}

/// Auxiliary tables have independent selections. Opening one must never
/// replace History's selection, filter, annotation draft or scroll position.
#[derive(Default)]
pub(crate) struct Inspection {
    pub id: Option<ExchangeId>,
    pub detail: Option<(
        workbench_core::ExchangeDetail,
        super::message::BodyLoad,
        super::message::BodyLoad,
    )>,
    pub error: Option<String>,
    pub revision: u64,
    task: Option<Task<()>>,
}
impl Inspection {
    pub fn show(&mut self, id: Option<ExchangeId>, cx: &mut Context<Self>) {
        self.id = id;
        self.task = None;
        self.error = None;
        self.detail = None;
        self.revision += 1;
        cx.notify();
        let Some(id) = id else { return };
        let Some(reader) = AppState::global(cx).read(cx).messages.reader() else {
            return;
        };
        let executor = cx.background_executor().clone();
        self.task = Some(cx.spawn(async move |this, cx| {
            let Some((result, _)) = run_read(executor, reader, move |r| {
                use super::message::{BodyLoad, read_body};
                let detail = r.read_exchange(id)?;
                let load = |revision| match read_body(r, revision) {
                    Ok(Some(body)) => BodyLoad::Ready(Arc::new(body)),
                    Ok(None) => BodyLoad::None,
                    Err(e) => BodyLoad::Failed(e.to_string()),
                };
                let request = load(Some(&detail.request));
                let response = load(detail.response.as_ref());
                Ok::<_, workbench_core::ProjectError>((detail, request, response))
            })
            .await
            else {
                return;
            };
            this.update(cx, |s, cx| {
                match result {
                    Ok(detail) => s.detail = Some(detail),
                    Err(e) => s.error = Some(e.to_string()),
                }
                s.revision += 1;
                cx.notify();
            })
            .ok();
        }));
    }
}
