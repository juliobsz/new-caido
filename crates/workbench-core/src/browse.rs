//! Paged history browsing and bounded exchange detail (M1.3,
//! `docs/specs/desktop.md` and `docs/specs/projects.md`).
//!
//! [`BrowseSession`] is the UI-independent state behind the history table and
//! the request/response inspector of one open project. It never performs I/O
//! itself. It hands out small request values ([`PageRequest`],
//! [`DetailRequest`], [`BodyWindowRequest`]) that a caller runs on a
//! [`ProjectReader`] off the UI thread, then accepts the results back. Every
//! request is tagged with the browse session, the selection generation and,
//! for body windows, the revision and body it targets, so a result that
//! arrives after the project, selection or view changed is discarded instead
//! of being shown.
//!
//! Read discipline:
//!
//! - History pages read `exchanges` summary rows only, newest first, through a
//!   keyset cursor below the oldest loaded sequence. The first page fixes a
//!   high-water sequence; rows inserted later have a larger sequence and are
//!   never spliced into, duplicated in or skipped by later pages. At most
//!   [`DEFAULT_RESIDENT_PAGES`] pages are held; an evicted page is read again
//!   with its recorded cursor (page 0 below the high-water mark), so its rows
//!   and their positions are the same. Arrivals above the high-water mark are
//!   read by live refreshes in ascending order and shown on top. Once a full
//!   page of them is older than the newest partial page, it is folded into
//!   the paged history above page 0 (raising the high-water mark), so live
//!   arrivals stay below one page and sustained capture holds a bounded number
//!   of summaries.
//! - Selecting an exchange first reads its metadata, ordered headers and body
//!   metadata ([`ProjectReader::read_exchange`]), with no body bytes. Only
//!   then is one bounded body window of at most [`BODY_WINDOW_LEN`] bytes read.
//!   The session holds a single window at a time.

use std::collections::{HashMap, HashSet, VecDeque};
use std::fmt::Write as _;
use std::ops::Range;

use crate::project::{
    BodyCaptureLayer, BodyCompleteness, BodyId, BodyMeta, BodyRange, ExchangeDetail, ExchangeId,
    ExchangeState, ExchangeSummary, ListOrder, MessageDirection, MessageRevision, ProjectError,
    ProjectId, ProjectReader, RevisionId,
};

/// Summary rows requested per history page.
pub const DEFAULT_PAGE_SIZE: usize = 200;
/// Upper bound on body bytes read and held for one detail view.
pub const BODY_WINDOW_LEN: usize = 64 * 1024;
/// Bytes per hex row.
pub const HEX_ROW_LEN: usize = 16;
/// Long decoded lines are split into visual rows of at most this many
/// characters so the text view can be virtualized.
pub const TEXT_ROW_CHARS: usize = 160;

pub use crate::history_filter::{FilterError, HISTORY_FILTER_GRAMMAR_VERSION, HistoryFilter};

// --- requests ----------------------------------------------------------------

/// One history page to read: up to `limit` summaries with sequence below
/// `before_seq` (all rows when `None`), newest first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PageRequest {
    pub session: u64,
    /// Page index within the session.
    pub page: usize,
    pub before_seq: Option<i64>,
    pub limit: usize,
    pub filter: HistoryFilter,
    response_watermark: Option<i64>,
    /// Paging epoch of the session; a requery discards older pages.
    epoch: u64,
}

/// A page and the response revision bound used to determine its membership.
pub struct HistoryPage {
    pub rows: Vec<ExchangeSummary>,
    response_watermark: Option<i64>,
}

impl HistoryPage {
    /// A page from an external keyset query. Membership changes are handled
    /// by the caller through BrowseSession::requery, without a v1 watermark.
    pub fn from_rows(rows: Vec<ExchangeSummary>) -> Self {
        Self {
            rows,
            response_watermark: None,
        }
    }
}

impl PageRequest {
    /// Reads the page. Touches summary and response index rows, never body chunks.
    pub fn run(&self, reader: &ProjectReader) -> Result<HistoryPage, ProjectError> {
        let response_watermark = match (self.filter.status, self.response_watermark) {
            (Some(_), None) => Some(reader.response_watermark()?),
            (_, watermark) => watermark,
        };
        let rows = reader.list_filtered_history(
            ListOrder::Descending,
            self.limit,
            self.before_seq,
            response_watermark,
            &self.filter,
        )?;
        Ok(HistoryPage {
            rows,
            response_watermark,
        })
    }
}

/// Live history refresh: fetches newly committed exchanges above `after_seq`
/// (ascending) and refreshes mutable summaries for `refresh_ids` without
/// touching headers or body chunks.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveRefreshRequest {
    pub session: u64,
    pub after_seq: Option<i64>,
    pub limit: usize,
    pub refresh_ids: Vec<ExchangeId>,
    pub filter: HistoryFilter,
    checked_response: Option<i64>,
    /// Paging epoch of the session; a requery discards older refreshes.
    epoch: u64,
}

/// Summaries returned by [`LiveRefreshRequest::run`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiveRefreshResult {
    /// New exchanges with `seq > after_seq`, ordered ascending by `seq`.
    pub arrivals: Vec<ExchangeSummary>,
    /// True when the query filled `limit` and more arrivals may follow.
    pub has_more: bool,
    /// Refreshed summaries for `refresh_ids`.
    pub updated: Vec<ExchangeSummary>,
    checked_response: Option<i64>,
    requery: bool,
}

/// Summary of changes applied by [`BrowseSession::accept_live_refresh`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LiveRefreshOutcome {
    /// New rows prepended above the previous top of history.
    pub prepended: usize,
    /// Whether the currently selected exchange's summary changed.
    pub updated_selected: bool,
    /// Whether another refresh batch should be requested immediately.
    pub has_more: bool,
    /// A response made an exchange behind the live cursor match the query.
    pub requery: bool,
}

impl LiveRefreshRequest {
    /// Runs the live refresh. Touches `exchanges` summary rows only, never
    /// headers or body chunks.
    pub fn run(&self, reader: &ProjectReader) -> Result<LiveRefreshResult, ProjectError> {
        let checked_response = self
            .checked_response
            .map(|_| reader.response_watermark())
            .transpose()?;
        let requery = match (self.checked_response, checked_response, self.after_seq) {
            (Some(previous), Some(current), Some(seq)) => {
                reader.has_late_status_match(&self.filter, previous, current, seq)?
            }
            _ => false,
        };
        let arrivals = reader.list_filtered_history(
            ListOrder::Ascending,
            self.limit,
            self.after_seq,
            checked_response,
            &self.filter,
        )?;
        let has_more = arrivals.len() >= self.limit;
        let updated = reader.read_exchange_summaries(&self.refresh_ids)?;
        Ok(LiveRefreshResult {
            arrivals,
            has_more,
            updated,
            checked_response,
            requery,
        })
    }
}

/// Metadata, headers and body metadata of the selected exchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DetailRequest {
    pub session: u64,
    pub generation: u64,
    pub exchange_id: ExchangeId,
}

impl DetailRequest {
    /// Reads the detail. Loads no body bytes.
    pub fn run(&self, reader: &ProjectReader) -> Result<ExchangeDetail, ProjectError> {
        reader.read_exchange(self.exchange_id)
    }
}

/// One bounded window of a message body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BodyWindowRequest {
    pub session: u64,
    pub generation: u64,
    pub exchange_id: ExchangeId,
    pub direction: MessageDirection,
    pub revision_id: RevisionId,
    pub body_id: BodyId,
    pub offset: u64,
    pub len: usize,
}

impl BodyWindowRequest {
    /// Reads the window and prepares its decoded text off the UI thread.
    pub fn run(&self, reader: &ProjectReader) -> Result<BodyWindow, ProjectError> {
        let range = reader.read_body_range(self.body_id, self.offset, self.len)?;
        Ok(BodyWindow::from_range(range))
    }
}

// --- detail state ------------------------------------------------------------

/// A loaded body window: the exact stored bytes of `[offset, offset + len)`
/// with the body's committed state at read time, plus its decoded preview.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BodyWindow {
    pub offset: u64,
    pub bytes: Vec<u8>,
    pub committed_len: u64,
    pub expected_len: Option<u64>,
    pub completeness: BodyCompleteness,
    pub terminal_reason: Option<String>,
    pub capture_layer: BodyCaptureLayer,
    pub text: TextPreview,
}

impl BodyWindow {
    pub fn from_range(range: BodyRange) -> Self {
        let end = range.requested_offset + range.bytes.len() as u64;
        let more_follows = end < range.committed_len;
        let text = decode_text_window(&range.bytes, range.requested_offset, more_follows);
        Self {
            offset: range.requested_offset,
            bytes: range.bytes,
            committed_len: range.committed_len,
            expected_len: range.expected_len,
            completeness: range.completeness,
            terminal_reason: range.terminal_reason,
            capture_layer: range.capture_layer,
            text,
        }
    }

    /// Absolute end offset of the window.
    pub fn end(&self) -> u64 {
        self.offset + self.bytes.len() as u64
    }

    /// Number of hex rows in the window.
    pub fn hex_row_count(&self) -> usize {
        self.bytes.len().div_ceil(HEX_ROW_LEN)
    }

    /// Bytes of hex row `row` within the window.
    pub fn hex_row_bytes(&self, row: usize) -> &[u8] {
        let start = (row * HEX_ROW_LEN).min(self.bytes.len());
        let end = (start + HEX_ROW_LEN).min(self.bytes.len());
        &self.bytes[start..end]
    }

    /// Formatted hex row `row`, labelled with its absolute byte offset.
    pub fn hex_row(&self, row: usize) -> String {
        hex_row(
            self.offset + (row * HEX_ROW_LEN) as u64,
            self.hex_row_bytes(row),
        )
    }

    /// Exact bytes of hex rows `first..=last` (clamped), for copying.
    pub fn hex_rows_bytes(&self, first: usize, last: usize) -> (u64, &[u8]) {
        let (a, b) = (first.min(last), first.max(last));
        let start = (a * HEX_ROW_LEN).min(self.bytes.len());
        let end = ((b + 1) * HEX_ROW_LEN).min(self.bytes.len());
        (self.offset + start as u64, &self.bytes[start..end])
    }
}

/// What the body area of the detail view shows.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BodyPane {
    /// The selected direction has no message or no body; the text explains.
    Absent(String),
    /// Body has no committed bytes; nothing needs to be read.
    Empty,
    /// A window read is in flight.
    Loading {
        offset: u64,
    },
    Ready(Box<BodyWindow>),
    Failed(String),
}

/// A loaded exchange detail and the body window of the selected direction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LoadedDetail {
    pub detail: ExchangeDetail,
    pub direction: MessageDirection,
    pub body: BodyPane,
}

impl LoadedDetail {
    /// Revision whose body is shown, if that message exists.
    pub fn revision(&self) -> Option<&MessageRevision> {
        match self.direction {
            MessageDirection::Request => Some(&self.detail.request),
            MessageDirection::Response => self.detail.response.as_ref(),
        }
    }

    /// Body metadata of the shown direction, if it has a body.
    pub fn body_meta(&self) -> Option<&BodyMeta> {
        self.revision().and_then(|r| r.body.as_ref())
    }
}

/// Visible state of the request/response inspector.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DetailPane {
    /// Nothing selected.
    Empty,
    /// Headers are being read for the selected exchange.
    Loading {
        exchange_id: ExchangeId,
    },
    Failed {
        exchange_id: ExchangeId,
        message: String,
    },
    Loaded(Box<LoadedDetail>),
}

/// Whether an accepted result was applied.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Accepted {
    Applied,
    /// Tagged with a previous session, selection, revision or window and
    /// discarded.
    Stale,
}

/// Pages kept in memory by default. Pages scrolled far away are evicted and
/// read again by their recorded cursor when they come back into view, so the
/// table never holds a whole large history.
pub const DEFAULT_RESIDENT_PAGES: usize = 8;

/// One history page: its keyset cursor, size and rows when resident.
#[derive(Debug)]
struct PageSlot {
    /// Cursor the page is read with. Page 0 is read below `high_water + 1`
    /// after the first load, so a refetch never includes later arrivals.
    before_seq: Option<i64>,
    len: usize,
    last_seq: i64,
    rows: Option<Vec<ExchangeSummary>>,
    /// Why the last refill of this evicted page failed. A failed page is not
    /// read again until [`BrowseSession::retry_failed_pages`].
    error: Option<String>,
}

/// History and detail browsing state of one open project.
#[derive(Debug)]
pub struct BrowseSession {
    session: u64,
    project_id: ProjectId,
    page_size: usize,
    max_resident_pages: usize,
    filter: HistoryFilter,
    /// Live arrivals above the paged `high_water`, newest first (strictly descending `seq`).
    live: VecDeque<ExchangeSummary>,
    /// Sequence number of each live arrival, for O(log n) lookup in `live`.
    live_seq: HashMap<ExchangeId, i64>,
    /// Highest sequence seen across `live` and `pages`.
    live_high_water: Option<i64>,
    live_in_flight: Option<LiveRefreshRequest>,
    pages: Vec<PageSlot>,
    paged_row_count: usize,
    /// 0-based row index within `pages` of every resident paged exchange.
    paged_index: HashMap<ExchangeId, usize>,
    high_water: Option<i64>,
    response_watermark: Option<i64>,
    checked_response: Option<i64>,
    /// Incremented by [`BrowseSession::requery`] so page and live results
    /// read before it are discarded while detail reads stay current.
    page_epoch: u64,
    /// Exchange to locate after a requery, and the row it was found at.
    anchor: Option<ExchangeId>,
    anchor_row: Option<usize>,
    exhausted: bool,
    appending: Option<PageRequest>,
    refilling: Vec<PageRequest>,
    /// Why the last append failed. No further page is appended until
    /// [`BrowseSession::retry_failed_pages`].
    append_error: Option<String>,
    viewport: Range<usize>,
    selected: Option<ExchangeId>,
    selected_row: Option<usize>,
    generation: u64,
    detail: DetailPane,
    detail_in_flight: Option<DetailRequest>,
    window_in_flight: Option<BodyWindowRequest>,
    stale_discarded: u64,
}

impl BrowseSession {
    /// Starts browsing a project. `session` must differ from every earlier
    /// session of the same process, including a reopen of the same project,
    /// so late results of an old session are recognized.
    pub fn new(session: u64, project_id: ProjectId, page_size: usize) -> Self {
        Self::with_residency(session, project_id, page_size, DEFAULT_RESIDENT_PAGES)
    }

    pub fn with_filter(
        session: u64,
        project_id: ProjectId,
        page_size: usize,
        filter: HistoryFilter,
    ) -> Self {
        let mut browse = Self::new(session, project_id, page_size);
        browse.filter = filter;
        browse
    }

    /// Reads the same filter's history again from the newest row, keeping
    /// the selection, its loaded detail and body window, and any detail or
    /// window read in flight. Used when an older exchange's late response
    /// changes which rows match. Page and live results read before the
    /// requery are discarded. Request the first page with
    /// [`next_page_request`](Self::next_page_request).
    ///
    /// `anchor` is the exchange to keep in view. Each appended page is
    /// checked for it before old pages are evicted; once found, its row is
    /// reported by [`take_anchor_row`](Self::take_anchor_row) and the pages
    /// around it stay resident, so it can be restored beyond the resident
    /// page limit without reading the rest of the history.
    pub fn requery(&mut self, anchor: Option<ExchangeId>) {
        self.page_epoch += 1;
        self.anchor = anchor;
        self.anchor_row = None;
        self.live.clear();
        self.live_seq.clear();
        self.live_high_water = None;
        self.live_in_flight = None;
        self.pages.clear();
        self.paged_row_count = 0;
        self.paged_index.clear();
        self.high_water = None;
        self.response_watermark = None;
        self.checked_response = None;
        self.exhausted = false;
        self.appending = None;
        self.refilling.clear();
        self.append_error = None;
        self.viewport = 0..0;
        // Found again when its page is read.
        self.selected_row = None;
    }

    /// Like [`new`](Self::new) with an explicit bound on resident pages
    /// (at least 2).
    pub fn with_residency(
        session: u64,
        project_id: ProjectId,
        page_size: usize,
        max_resident_pages: usize,
    ) -> Self {
        Self {
            session,
            project_id,
            page_size: page_size.max(1),
            max_resident_pages: max_resident_pages.max(2),
            filter: HistoryFilter::default(),
            live: VecDeque::new(),
            live_seq: HashMap::new(),
            live_high_water: None,
            live_in_flight: None,
            pages: Vec::new(),
            paged_row_count: 0,
            paged_index: HashMap::new(),
            high_water: None,
            response_watermark: None,
            checked_response: None,
            page_epoch: 0,
            anchor: None,
            anchor_row: None,
            exhausted: false,
            appending: None,
            refilling: Vec::new(),
            append_error: None,
            viewport: 0..0,
            selected: None,
            selected_row: None,
            generation: 0,
            detail: DetailPane::Empty,
            detail_in_flight: None,
            window_in_flight: None,
            stale_discarded: 0,
        }
    }

    pub const fn session(&self) -> u64 {
        self.session
    }

    pub fn project_id(&self) -> &ProjectId {
        &self.project_id
    }

    pub const fn page_size(&self) -> usize {
        self.page_size
    }

    // --- history ---------------------------------------------------------

    /// Next page to append below the oldest loaded row, or `None` when the
    /// history is exhausted, an append is in flight or the last append
    /// failed. Pass the result to [`accept_page`](Self::accept_page).
    pub fn next_page_request(&mut self) -> Option<PageRequest> {
        if self.exhausted || self.appending.is_some() || self.append_error.is_some() {
            return None;
        }
        let request = PageRequest {
            session: self.session,
            page: self.pages.len(),
            before_seq: self.pages.last().map(|p| p.last_seq),
            limit: self.page_size,
            filter: self.filter.clone(),
            response_watermark: self.response_watermark,
            epoch: self.page_epoch,
        };
        self.appending = Some(request.clone());
        Some(request)
    }

    /// Records the rows the table shows and returns the page reads they need:
    /// evicted pages under or next to the viewport, and the next page once
    /// the viewport nears the end of the loaded history. A page whose read
    /// failed is not requested again: the failure stays shown at its rows
    /// until [`retry_failed_pages`](Self::retry_failed_pages), so repainting
    /// the same rows issues no reads.
    pub fn show_rows(&mut self, rows: Range<usize>) -> Vec<PageRequest> {
        self.viewport = rows.clone();
        let mut requests = Vec::new();
        let live_len = self.live.len();
        let paged_start = rows.start.saturating_sub(live_len);
        let paged_end = rows.end.saturating_sub(live_len);
        if !self.pages.is_empty() && paged_end > paged_start {
            let first = (paged_start / self.page_size).saturating_sub(1);
            let last = (paged_end / self.page_size + 1).min(self.pages.len() - 1);
            for page in first..=last {
                let slot = &self.pages[page];
                if slot.rows.is_none()
                    && slot.error.is_none()
                    && !self.refilling.iter().any(|r| r.page == page)
                {
                    let request = PageRequest {
                        session: self.session,
                        page,
                        before_seq: slot.before_seq,
                        limit: self.page_size,
                        filter: self.filter.clone(),
                        response_watermark: self.response_watermark,
                        epoch: self.page_epoch,
                    };
                    self.refilling.push(request.clone());
                    requests.push(request);
                }
            }
        }
        if rows.end + self.page_size / 2 >= self.row_count()
            && let Some(request) = self.next_page_request()
        {
            requests.push(request);
        }
        requests
    }

    /// Rows last reported by [`show_rows`](Self::show_rows).
    pub fn viewport(&self) -> Range<usize> {
        self.viewport.clone()
    }

    /// Reads every failed page again, wherever the viewport is: each failed
    /// refill and the failed append. Clears a failure only when its read is
    /// returned, so an empty result means nothing was failed. Pass each
    /// result to [`accept_page`](Self::accept_page); a page read that fails
    /// again records its failure again.
    pub fn retry_failed_pages(&mut self) -> Vec<PageRequest> {
        let mut requests = Vec::new();
        for page in 0..self.pages.len() {
            let slot = &mut self.pages[page];
            if slot.error.is_none() || self.refilling.iter().any(|r| r.page == page) {
                continue;
            }
            slot.error = None;
            if slot.rows.is_some() {
                continue;
            }
            let request = PageRequest {
                session: self.session,
                page,
                before_seq: slot.before_seq,
                limit: self.page_size,
                filter: self.filter.clone(),
                response_watermark: self.response_watermark,
                epoch: self.page_epoch,
            };
            self.refilling.push(request.clone());
            requests.push(request);
        }
        if self.append_error.take().is_some()
            && let Some(request) = self.next_page_request()
        {
            requests.push(request);
        }
        requests
    }

    fn fail_page(&mut self, request: PageRequest, appended: bool, error: String) {
        if appended {
            self.append_error = Some(error);
        } else {
            self.pages[request.page].error = Some(error);
        }
    }

    /// Applies a history page read for `request`.
    pub fn accept_page(
        &mut self,
        request: PageRequest,
        result: Result<HistoryPage, ProjectError>,
    ) -> Accepted {
        let appended = self.appending.as_ref() == Some(&request);
        let refill = self.refilling.iter().position(|r| r == &request);
        if request.session != self.session || (!appended && refill.is_none()) {
            self.stale_discarded += 1;
            return Accepted::Stale;
        }
        if appended {
            self.appending = None;
        }
        if let Some(position) = refill {
            self.refilling.swap_remove(position);
        }
        let HistoryPage {
            rows: page,
            response_watermark,
        } = match result {
            Ok(page) => page,
            Err(err) => {
                self.fail_page(request, appended, err.to_string());
                return Accepted::Applied;
            }
        };
        let mut bound = request.before_seq;
        for row in &page {
            if bound.is_some_and(|b| row.seq >= b) {
                let error = format!(
                    "history page out of order at sequence {} (expected below {})",
                    row.seq,
                    bound.unwrap_or_default()
                );
                self.fail_page(request, appended, error);
                return Accepted::Applied;
            }
            bound = Some(row.seq);
        }
        if appended {
            if request.page == 0 {
                self.response_watermark = response_watermark;
                self.checked_response = response_watermark;
                self.high_water = page.first().map(|r| r.seq);
                if let Some(hw) = self.high_water {
                    self.live_high_water = Some(self.live_high_water.map_or(hw, |cur| cur.max(hw)));
                }
            }
            self.exhausted = page.len() < request.limit;
            let Some(last) = page.last() else {
                return Accepted::Applied;
            };
            let before_seq = if request.page == 0 {
                self.high_water.map(|h| h + 1)
            } else {
                request.before_seq
            };
            let start = self.paged_row_count;
            self.paged_row_count += page.len();
            self.pages.push(PageSlot {
                before_seq,
                len: page.len(),
                last_seq: last.seq,
                rows: None,
                error: None,
            });
            self.fill(request.page, start, page);
        } else {
            let slot = &self.pages[request.page];
            if slot.rows.is_some() {
                return Accepted::Applied;
            }
            if page.len() != slot.len || page.last().map(|r| r.seq) != Some(slot.last_seq) {
                let error = format!(
                    "history page {} changed between reads ({} rows ending at sequence {:?}, expected {} ending at {})",
                    request.page,
                    page.len(),
                    page.last().map(|r| r.seq),
                    slot.len,
                    slot.last_seq
                );
                self.fail_page(request, false, error);
                return Accepted::Applied;
            }
            self.fill(request.page, request.page * self.page_size, page);
        }
        if let Some(anchor) = self.anchor
            && let Some(row) = self.row_of(anchor)
        {
            // Keep the anchor's pages while older ones are evicted.
            self.anchor = None;
            self.anchor_row = Some(row);
            self.viewport = row..row + 1;
        }
        self.evict();
        self.fold_live_pages();
        Accepted::Applied
    }

    /// Whether a requery is still reading pages to find its anchor.
    pub const fn anchor_pending(&self) -> bool {
        self.anchor.is_some()
    }

    /// The row the requery anchor was found at, once.
    pub fn take_anchor_row(&mut self) -> Option<usize> {
        self.anchor_row.take()
    }

    /// Stops looking for the requery anchor (for example when the history
    /// ended without it).
    pub fn clear_anchor(&mut self) {
        self.anchor = None;
        self.anchor_row = None;
    }

    /// Requests newly committed exchanges above the session's current high
    /// water plus updated summaries for `updated_ids` and any resident active
    /// rows. Returns `None` while page 0 is still loading or a live refresh is
    /// already in flight.
    pub fn live_refresh_request(
        &mut self,
        updated_ids: &[ExchangeId],
    ) -> Option<LiveRefreshRequest> {
        if self.live_in_flight.is_some() || (self.pages.is_empty() && !self.exhausted) {
            return None;
        }
        let mut seen = HashSet::new();
        let mut refresh_ids = Vec::new();
        for &id in updated_ids {
            if (self.live_seq.contains_key(&id) || self.paged_index.contains_key(&id))
                && seen.insert(id)
            {
                refresh_ids.push(id);
            }
        }
        // Live rows plus resident pages, which hold folded live rows: both
        // are bounded, so the scan does not grow with the session.
        let resident = self.pages.iter().filter_map(|p| p.rows.as_ref()).flatten();
        for row in self.live.iter().chain(resident) {
            if row.state.is_active() && seen.insert(row.id) {
                refresh_ids.push(row.id);
            }
        }
        if let Some(selected) = self.selected
            && seen.insert(selected)
            && self
                .row_of(selected)
                .and_then(|r| self.row(r))
                .is_some_and(|s| s.state.is_active())
        {
            refresh_ids.push(selected);
        }
        refresh_ids.truncate(self.page_size);
        let request = LiveRefreshRequest {
            session: self.session,
            after_seq: self.live_high_water,
            limit: self.page_size,
            filter: self.filter.clone(),
            refresh_ids,
            checked_response: self.checked_response,
            epoch: self.page_epoch,
        };
        self.live_in_flight = Some(request.clone());
        Some(request)
    }

    /// Applies a [`LiveRefreshRequest`] result: prepends newly committed
    /// exchanges above the high water (shifting `selected_row` so the selected
    /// [`ExchangeId`] is preserved) and updates resident summaries in place.
    pub fn accept_live_refresh(
        &mut self,
        request: LiveRefreshRequest,
        result: Result<LiveRefreshResult, ProjectError>,
    ) -> (Accepted, LiveRefreshOutcome) {
        if request.session != self.session || self.live_in_flight.as_ref() != Some(&request) {
            self.stale_discarded += 1;
            return (Accepted::Stale, LiveRefreshOutcome::default());
        }
        self.live_in_flight = None;
        let Ok(res) = result else {
            return (Accepted::Applied, LiveRefreshOutcome::default());
        };
        self.checked_response = res.checked_response;
        if res.requery {
            return (
                Accepted::Applied,
                LiveRefreshOutcome {
                    requery: true,
                    ..LiveRefreshOutcome::default()
                },
            );
        }
        let mut prepended = 0usize;
        for row in res.arrivals {
            if self.live_high_water.is_some_and(|hw| row.seq <= hw)
                || self.live_seq.contains_key(&row.id)
                || self.paged_index.contains_key(&row.id)
            {
                continue;
            }
            self.live_high_water = Some(row.seq);
            self.live_seq.insert(row.id, row.seq);
            self.live.push_front(row);
            prepended += 1;
        }
        if prepended > 0 {
            if let Some(row) = &mut self.selected_row {
                *row += prepended;
            } else if let Some(selected) = self.selected {
                self.selected_row = self.row_of(selected);
            }
        }
        let mut updated_selected = false;
        for summary in res.updated {
            let changed = self.replace_resident_summary(summary.clone());
            if changed && self.selected == Some(summary.id) {
                updated_selected = true;
            }
        }
        self.fold_live_pages();
        (
            Accepted::Applied,
            LiveRefreshOutcome {
                prepended,
                updated_selected,
                has_more: res.has_more,
                requery: false,
            },
        )
    }

    /// Bounds the live arrivals: moves every complete page of the oldest live
    /// rows into the paged history above page 0, where it is evicted and read
    /// again by cursor like any other page. Rows keep their indices, order and
    /// IDs, so the selection, viewport and scroll positions are unchanged; only
    /// page numbers grow by the number of folded pages. Runs only while no page
    /// read or requery anchor is pending, so no outstanding [`PageRequest`]
    /// carries a page number from before the fold; a deferred fold runs after
    /// the next accepted page or live refresh.
    fn fold_live_pages(&mut self) {
        let folds = self.live.len() / self.page_size;
        if folds == 0
            || self.appending.is_some()
            || !self.refilling.is_empty()
            || self.anchor.is_some()
        {
            return;
        }
        let fold_len = folds * self.page_size;
        let keep = self.live.len() - fold_len;
        // `live` is newest first, so the folded rows are its tail, still
        // newest first, and sit directly above the old page 0.
        let folded: Vec<ExchangeSummary> = self.live.drain(keep..).collect();
        let mut slots = Vec::with_capacity(folds);
        let mut before_seq = Some(folded[0].seq + 1);
        for chunk in folded.chunks(self.page_size) {
            for row in chunk {
                self.live_seq.remove(&row.id);
            }
            let last_seq = chunk[chunk.len() - 1].seq;
            slots.push(PageSlot {
                before_seq,
                len: chunk.len(),
                last_seq,
                rows: Some(chunk.to_vec()),
                error: None,
            });
            before_seq = Some(last_seq);
        }
        // Page 0 is now the newest folded page; refetching it never includes
        // later arrivals.
        self.high_water = Some(folded[0].seq);
        // Live rows matched with the newer response watermark, and any row
        // behind the live cursor whose membership changed since would have
        // requested a requery, so pages read with it keep the same rows.
        if self.filter.status.is_some() {
            self.response_watermark = self.checked_response;
        }
        self.pages.splice(0..0, slots);
        self.paged_row_count += fold_len;
        self.paged_index.clear();
        for (page, slot) in self.pages.iter().enumerate() {
            if let Some(rows) = &slot.rows {
                for (offset, row) in rows.iter().enumerate() {
                    self.paged_index
                        .insert(row.id, page * self.page_size + offset);
                }
            }
        }
        self.evict();
    }

    fn live_index_of(&self, id: ExchangeId) -> Option<usize> {
        let seq = *self.live_seq.get(&id)?;
        // `self.live` is strictly descending by `seq`.
        self.live
            .binary_search_by(|row| seq.cmp(&row.seq))
            .ok()
            .filter(|&idx| self.live.get(idx).is_some_and(|r| r.id == id))
    }

    fn replace_resident_summary(&mut self, summary: ExchangeSummary) -> bool {
        if let Some(idx) = self.live_index_of(summary.id) {
            let changed = self.live[idx] != summary;
            self.live[idx] = summary;
            return changed;
        }
        if let Some(&paged_row) = self.paged_index.get(&summary.id)
            && let Some(rows) = self
                .pages
                .get_mut(paged_row / self.page_size)
                .and_then(|slot| slot.rows.as_mut())
            && let Some(slot_row) = rows.get_mut(paged_row % self.page_size)
        {
            let changed = *slot_row != summary;
            *slot_row = summary;
            return changed;
        }
        false
    }

    fn fill(&mut self, page: usize, start: usize, rows: Vec<ExchangeSummary>) {
        for (offset, row) in rows.iter().enumerate() {
            self.paged_index.insert(row.id, start + offset);
        }
        if let Some(selected) = self.selected
            && let Some(&paged_row) = self.paged_index.get(&selected)
        {
            self.selected_row = Some(self.live.len() + paged_row);
        }
        self.pages[page].rows = Some(rows);
    }

    /// Drops the resident pages farthest from the viewport beyond the
    /// residency bound. Pages under the viewport stay.
    fn evict(&mut self) {
        let live_len = self.live.len();
        let paged_start = self.viewport.start.saturating_sub(live_len);
        let paged_end = self.viewport.end.saturating_sub(live_len);
        let center = (paged_start + paged_end) / 2 / self.page_size;
        let keep = paged_start / self.page_size..=paged_end / self.page_size;
        loop {
            let resident: Vec<usize> = (0..self.pages.len())
                .filter(|&p| self.pages[p].rows.is_some())
                .collect();
            if resident.len() <= self.max_resident_pages {
                return;
            }
            let Some(victim) = resident
                .into_iter()
                .filter(|p| !keep.contains(p))
                .max_by_key(|&p| p.abs_diff(center))
            else {
                return;
            };
            if let Some(rows) = self.pages[victim].rows.take() {
                for row in rows {
                    self.paged_index.remove(&row.id);
                }
            }
        }
    }

    /// Highest sequence covered by the paged history: set by the first page
    /// and raised only when live arrivals are folded into pages. Exchanges
    /// stored later have a larger sequence; they are not part of this
    /// session's pages, including refetches of page 0.
    pub const fn high_water(&self) -> Option<i64> {
        self.high_water
    }

    /// Number of [`requery`](Self::requery) calls in this session.
    pub const fn page_epoch(&self) -> u64 {
        self.page_epoch
    }

    /// Highest sequence seen across paged history and live arrivals.
    pub const fn live_high_water(&self) -> Option<i64> {
        self.live_high_water
    }

    pub const fn exhausted(&self) -> bool {
        self.exhausted
    }

    pub fn page_loading(&self) -> bool {
        self.appending.is_some() || !self.refilling.is_empty()
    }

    /// Whether a live history refresh read is currently in flight.
    pub fn live_loading(&self) -> bool {
        self.live_in_flight.is_some()
    }

    /// Pages appended so far.
    pub fn pages_loaded(&self) -> usize {
        self.pages.len()
    }

    /// Pages whose rows are currently held.
    pub fn resident_pages(&self) -> usize {
        self.pages.iter().filter(|p| p.rows.is_some()).count()
    }

    /// Summary rows currently held (live arrivals plus resident paged rows).
    pub fn resident_rows(&self) -> usize {
        self.live.len() + self.paged_index.len()
    }

    /// Live arrivals not yet folded into pages: fewer than one page after any
    /// live refresh or page read accepted while no other page read was pending.
    pub fn live_rows(&self) -> usize {
        self.live.len()
    }

    /// Why the last append failed: no further page is read below the
    /// loaded rows until [`retry_failed_pages`](Self::retry_failed_pages).
    pub fn append_error(&self) -> Option<&str> {
        self.append_error.as_deref()
    }

    /// Why the evicted page holding row `index` could not be read again.
    pub fn row_error(&self, index: usize) -> Option<&str> {
        let paged_idx = index.checked_sub(self.live.len())?;
        self.pages.get(paged_idx / self.page_size)?.error.as_deref()
    }

    /// First paging failure, if any: the append failure, else the failure of
    /// the lowest failed page.
    pub fn page_error(&self) -> Option<&str> {
        self.append_error
            .as_deref()
            .or_else(|| self.pages.iter().find_map(|p| p.error.as_deref()))
    }

    /// Whether every page of the history was read: the end was reached and
    /// no page read is failed.
    pub fn complete(&self) -> bool {
        self.exhausted && self.page_error().is_none()
    }

    /// Total rows in the history (live arrivals plus paged rows, resident or not).
    pub fn row_count(&self) -> usize {
        self.live.len() + self.paged_row_count
    }

    /// Summary at `index`, if live or its page is resident.
    pub fn row(&self, index: usize) -> Option<&ExchangeSummary> {
        if let Some(live_row) = self.live.get(index) {
            return Some(live_row);
        }
        let paged_idx = index - self.live.len();
        self.pages
            .get(paged_idx / self.page_size)?
            .rows
            .as_ref()?
            .get(paged_idx % self.page_size)
    }

    /// Row index of a resident exchange (live or paged).
    pub fn row_of(&self, id: ExchangeId) -> Option<usize> {
        if let Some(idx) = self.live_index_of(id) {
            return Some(idx);
        }
        self.paged_index.get(&id).map(|&p| self.live.len() + p)
    }

    /// Results discarded because they arrived for an outdated request.
    pub const fn stale_discarded(&self) -> u64 {
        self.stale_discarded
    }

    // --- selection and detail -------------------------------------------

    pub const fn selected(&self) -> Option<ExchangeId> {
        self.selected
    }

    /// Row of the selection. Stays pinned to the selected exchange ID when
    /// live traffic arrives above it or while its page is evicted.
    pub const fn selected_row(&self) -> Option<usize> {
        self.selected_row
    }

    pub fn detail(&self) -> &DetailPane {
        &self.detail
    }

    /// Selects the exchange at a resident row.
    pub fn select_row(&mut self, row: usize) -> Option<DetailRequest> {
        let id = self.row(row)?.id;
        self.select(Some(id))
    }

    /// Changes the selection. Returns the detail read to run, or `None` when
    /// the selection did not change or was cleared. Any detail or window read
    /// for the previous selection becomes stale.
    pub fn select(&mut self, id: Option<ExchangeId>) -> Option<DetailRequest> {
        if self.selected == id {
            return None;
        }
        self.selected = id;
        self.selected_row = id.and_then(|id| self.row_of(id));
        self.generation += 1;
        self.detail_in_flight = None;
        self.window_in_flight = None;
        let Some(exchange_id) = id else {
            self.detail = DetailPane::Empty;
            return None;
        };
        self.detail = DetailPane::Loading { exchange_id };
        let req = DetailRequest {
            session: self.session,
            generation: self.generation,
            exchange_id,
        };
        self.detail_in_flight = Some(req);
        Some(req)
    }

    /// Re-reads detail metadata for the currently selected exchange without
    /// discarding what is already shown (for example when a live exchange
    /// receives its response or finishes streaming).
    pub fn refresh_selected_detail(&mut self) -> Option<DetailRequest> {
        let exchange_id = self.selected?;
        if self.detail_in_flight.is_some() {
            return None;
        }
        let req = DetailRequest {
            session: self.session,
            generation: self.generation,
            exchange_id,
        };
        self.detail_in_flight = Some(req);
        Some(req)
    }

    /// Applies a detail read. On success, returns the body window to read
    /// (first window on initial selection, or updated window when refreshing
    /// an already-loaded exchange whose shown body changed).
    pub fn accept_detail(
        &mut self,
        request: DetailRequest,
        result: Result<ExchangeDetail, ProjectError>,
    ) -> (Accepted, Option<BodyWindowRequest>) {
        if !self.is_current(request.session, request.generation, request.exchange_id)
            || self.detail_in_flight != Some(request)
        {
            self.stale_discarded += 1;
            return (Accepted::Stale, None);
        }
        self.detail_in_flight = None;
        let detail = match result {
            Ok(detail) if detail.summary.id == request.exchange_id => detail,
            Ok(detail) => {
                self.detail = DetailPane::Failed {
                    exchange_id: request.exchange_id,
                    message: format!(
                        "read returned exchange {} instead of {}",
                        detail.summary.id, request.exchange_id
                    ),
                };
                return (Accepted::Applied, None);
            }
            Err(err) => {
                self.detail = DetailPane::Failed {
                    exchange_id: request.exchange_id,
                    message: err.to_string(),
                };
                return (Accepted::Applied, None);
            }
        };
        let default_direction = if detail
            .response
            .as_ref()
            .is_some_and(|r| r.body.as_ref().is_some_and(|b| b.committed_len > 0))
            || detail
                .request
                .body
                .as_ref()
                .is_none_or(|b| b.committed_len == 0)
                && detail.response.is_some()
        {
            MessageDirection::Response
        } else {
            MessageDirection::Request
        };
        if let DetailPane::Loaded(prev) = &mut self.detail
            && prev.detail.summary.id == request.exchange_id
        {
            let had_response = prev.detail.response.is_some();
            let prev_offset = match &prev.body {
                BodyPane::Ready(w) => w.offset,
                BodyPane::Loading { offset } => *offset,
                _ => 0,
            };
            let prev_meta = prev.body_meta().cloned();
            let prev_ready = matches!(prev.body, BodyPane::Ready(_));
            if prev.direction == MessageDirection::Request
                && !had_response
                && detail.response.is_some()
                && detail
                    .request
                    .body
                    .as_ref()
                    .is_none_or(|b| b.committed_len == 0)
            {
                prev.direction = MessageDirection::Response;
            }
            prev.detail = detail;
            let next_meta = prev.body_meta().cloned();
            let body_changed = prev_meta != next_meta || (!prev_ready && next_meta.is_some());
            // A message without a body has no range to read, but its absent
            // pane explains the exchange's state (for example a tunnel's
            // outcome and byte counts), so recompute it on every refresh.
            let window = if body_changed || next_meta.is_none() {
                self.request_window(prev_offset)
            } else {
                None
            };
            return (Accepted::Applied, window);
        }
        self.detail = DetailPane::Loaded(Box::new(LoadedDetail {
            detail,
            direction: default_direction,
            body: BodyPane::Empty,
        }));
        let window = self.request_window(0);
        (Accepted::Applied, window)
    }

    /// Switches the body view to the other message direction and returns the
    /// window to read, if any.
    pub fn set_direction(&mut self, direction: MessageDirection) -> Option<BodyWindowRequest> {
        let DetailPane::Loaded(loaded) = &mut self.detail else {
            return None;
        };
        if loaded.direction == direction {
            return None;
        }
        loaded.direction = direction;
        self.window_in_flight = None;
        self.request_window(0)
    }

    /// Moves the body window by `delta` windows within the committed body.
    pub fn step_window(&mut self, delta: i64) -> Option<BodyWindowRequest> {
        let DetailPane::Loaded(loaded) = &self.detail else {
            return None;
        };
        let BodyPane::Ready(window) = &loaded.body else {
            return None;
        };
        let len = BODY_WINDOW_LEN as u64;
        let last_start = window.committed_len.saturating_sub(1) / len * len;
        let target = if delta >= 0 {
            window
                .offset
                .saturating_add(delta.unsigned_abs().saturating_mul(len))
                .min(last_start)
        } else {
            window
                .offset
                .saturating_sub(delta.unsigned_abs().saturating_mul(len))
        };
        if target == window.offset {
            return None;
        }
        self.request_window(target)
    }

    /// Requests the window containing absolute `offset` of the shown body.
    /// The window start is aligned to [`BODY_WINDOW_LEN`], so hex rows keep
    /// absolute 16-byte alignment.
    pub fn request_window(&mut self, offset: u64) -> Option<BodyWindowRequest> {
        let session = self.session;
        let generation = self.generation;
        let DetailPane::Loaded(loaded) = &mut self.detail else {
            return None;
        };
        let exchange_id = loaded.detail.summary.id;
        let direction = loaded.direction;
        let Some(revision) = loaded.revision() else {
            loaded.body = BodyPane::Absent(match loaded.detail.summary.state {
                ExchangeState::Active => "No response recorded yet.".to_string(),
                state => format!(
                    "No response was recorded; the exchange ended as {}.",
                    exchange_state_label(state)
                ),
            });
            self.window_in_flight = None;
            return None;
        };
        let revision_id = revision.id;
        let Some(meta) = revision.body.as_ref() else {
            loaded.body = BodyPane::Absent(if is_opaque_tunnel(&loaded.detail.summary) {
                opaque_tunnel_note(&loaded.detail.summary)
            } else if is_inspected_tunnel(&loaded.detail.summary) {
                "Inspected tunnel: the requests inside it are recorded as separate exchanges."
                    .to_string()
            } else {
                format!("The {} has no body.", direction_label(direction))
            });
            self.window_in_flight = None;
            return None;
        };
        if meta.committed_len == 0 {
            loaded.body = BodyPane::Empty;
            self.window_in_flight = None;
            return None;
        }
        let len = BODY_WINDOW_LEN as u64;
        let aligned = offset.min(meta.committed_len - 1) / len * len;
        let request = BodyWindowRequest {
            session,
            generation,
            exchange_id,
            direction,
            revision_id,
            body_id: meta.id,
            offset: aligned,
            len: BODY_WINDOW_LEN,
        };
        loaded.body = BodyPane::Loading { offset: aligned };
        self.window_in_flight = Some(request);
        Some(request)
    }

    /// Applies a body window read.
    pub fn accept_window(
        &mut self,
        request: BodyWindowRequest,
        result: Result<BodyWindow, ProjectError>,
    ) -> Accepted {
        if !self.is_current(request.session, request.generation, request.exchange_id)
            || self.window_in_flight != Some(request)
        {
            self.stale_discarded += 1;
            return Accepted::Stale;
        }
        let DetailPane::Loaded(loaded) = &mut self.detail else {
            self.stale_discarded += 1;
            return Accepted::Stale;
        };
        let current = loaded
            .revision()
            .and_then(|r| r.body.as_ref().map(|b| (r.id, b.id)));
        if loaded.direction != request.direction
            || current != Some((request.revision_id, request.body_id))
        {
            self.stale_discarded += 1;
            return Accepted::Stale;
        }
        self.window_in_flight = None;
        loaded.body = match result {
            Ok(window) if window.offset == request.offset => BodyPane::Ready(Box::new(window)),
            Ok(window) => BodyPane::Failed(format!(
                "read returned offset {} instead of {}",
                window.offset, request.offset
            )),
            Err(err) => BodyPane::Failed(err.to_string()),
        };
        Accepted::Applied
    }

    fn is_current(&self, session: u64, generation: u64, exchange_id: ExchangeId) -> bool {
        session == self.session
            && generation == self.generation
            && self.selected == Some(exchange_id)
    }
}

// --- presentation helpers ----------------------------------------------------

/// `00000010  48 65 6c 6c 6f 00 ff ..  |Hello..|`
pub fn hex_row(offset: u64, bytes: &[u8]) -> String {
    let mut s = String::with_capacity(80);
    let _ = write!(s, "{offset:08x}  ");
    for i in 0..HEX_ROW_LEN {
        match bytes.get(i) {
            Some(b) => {
                let _ = write!(s, "{b:02x} ");
            }
            None => s.push_str("   "),
        }
        if i == 7 {
            s.push(' ');
        }
    }
    s.push_str(" |");
    for &b in bytes {
        s.push(if b.is_ascii_graphic() || b == b' ' {
            b as char
        } else {
            '.'
        });
    }
    s.push('|');
    s
}

/// Clipboard form of a byte range: lowercase hex pairs separated by spaces.
/// Lossless for every byte value, including NUL and invalid UTF-8.
pub fn hex_copy(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 3);
    for (i, b) in bytes.iter().enumerate() {
        if i > 0 {
            s.push(' ');
        }
        let _ = write!(s, "{b:02x}");
    }
    s
}

/// Inverse of [`hex_copy`].
pub fn parse_hex_copy(text: &str) -> Option<Vec<u8>> {
    text.split_ascii_whitespace()
        .map(|p| u8::from_str_radix(p, 16).ok())
        .collect()
}

/// Unambiguous display of a raw header value: valid UTF-8 text is shown as
/// is, while control bytes, backslashes and invalid UTF-8 are escaped as
/// `\xNN` (`\\` for a backslash), so distinct stored values never render the
/// same.
pub fn escape_header_value(value: &[u8]) -> String {
    let mut out = String::with_capacity(value.len());
    for chunk in value.utf8_chunks() {
        for c in chunk.valid().chars() {
            match c {
                '\\' => out.push_str("\\\\"),
                c if c.is_control() && (c as u32) < 0x100 => {
                    let _ = write!(out, "\\x{:02x}", c as u32);
                }
                c => out.push(c),
            }
        }
        for b in chunk.invalid() {
            let _ = write!(out, "\\x{b:02x}");
        }
    }
    out
}

/// Decoded text of one body window.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TextPreview {
    /// Encoding the bytes were decoded with.
    pub encoding: &'static str,
    /// Visual rows, each at most [`TEXT_ROW_CHARS`] characters. NUL and other
    /// C0 controls are shown as Unicode control pictures, invalid sequences
    /// as U+FFFD. The source bytes are unchanged.
    pub rows: Vec<String>,
    /// Invalid UTF-8 sequences inside the window.
    pub decode_errors: usize,
    /// Absolute byte offset of the first invalid sequence.
    pub first_error_offset: Option<u64>,
    /// Continuation bytes at the window start that belong to a character
    /// begun in the previous window.
    pub leading_continuation: usize,
    /// Bytes at the window end that begin a character completed in the next
    /// window.
    pub trailing_incomplete: usize,
}

/// Decodes a body window as UTF-8. `offset` is the window's absolute start;
/// `more_follows` says whether committed bytes continue after it, so a
/// character split across the window edge is not reported as an error.
pub fn decode_text_window(bytes: &[u8], offset: u64, more_follows: bool) -> TextPreview {
    let (text, mut preview) = decode_text(bytes, offset, more_follows);
    for line in text.split('\n') {
        let mut chars = line.chars().peekable();
        if chars.peek().is_none() {
            preview.rows.push(String::new());
        }
        while chars.peek().is_some() {
            preview
                .rows
                .push(chars.by_ref().take(TEXT_ROW_CHARS).collect());
        }
    }
    preview
}

pub(crate) fn decode_text(bytes: &[u8], offset: u64, more_follows: bool) -> (String, TextPreview) {
    let mut leading = 0;
    if offset > 0 {
        while leading < 3 && bytes.get(leading).is_some_and(|b| b & 0xC0 == 0x80) {
            leading += 1;
        }
    }
    let mut text = String::with_capacity(bytes.len());
    for _ in 0..leading {
        text.push('\u{FFFD}');
    }
    let mut errors = 0;
    let mut first_error = None;
    let mut trailing = 0;
    let mut pos = leading;
    let mut rest = &bytes[leading..];
    loop {
        match std::str::from_utf8(rest) {
            Ok(s) => {
                push_visible(&mut text, s);
                break;
            }
            Err(e) => {
                let good = e.valid_up_to();
                // `valid_up_to` guarantees this prefix is UTF-8.
                push_visible(
                    &mut text,
                    std::str::from_utf8(&rest[..good]).unwrap_or_default(),
                );
                let bad = match e.error_len() {
                    Some(bad) => bad,
                    None if more_follows => {
                        trailing = rest.len() - good;
                        break;
                    }
                    // Incomplete sequence at the committed end of the body.
                    None => rest.len() - good,
                };
                errors += 1;
                first_error.get_or_insert(offset + (pos + good) as u64);
                text.push('\u{FFFD}');
                pos += good + bad;
                rest = &rest[good + bad..];
                if rest.is_empty() {
                    break;
                }
            }
        }
    }
    let preview = TextPreview {
        encoding: "UTF-8",
        rows: Vec::new(),
        decode_errors: errors,
        first_error_offset: first_error,
        leading_continuation: leading,
        trailing_incomplete: trailing,
    };
    (text, preview)
}

fn push_visible(out: &mut String, s: &str) {
    for c in s.chars() {
        match c {
            '\n' => out.push('\n'),
            c if (c as u32) < 0x20 => {
                out.push(char::from_u32(0x2400 + c as u32).unwrap_or('\u{FFFD}'))
            }
            '\u{7f}' => out.push('\u{2421}'),
            c if c.is_control() => out.push('\u{FFFD}'),
            c => out.push(c),
        }
    }
}

/// Whether `summary` records an opaque `CONNECT` tunnel (metadata only).
/// An intercepted tunnel carries the scheme of the traffic inside it.
pub fn is_opaque_tunnel(summary: &ExchangeSummary) -> bool {
    summary.method == crate::capture::CONNECT_METHOD && summary.scheme.is_none()
}

/// Whether `summary` records an intercepted `CONNECT` tunnel, whose inner
/// requests are separate exchanges.
pub fn is_inspected_tunnel(summary: &ExchangeSummary) -> bool {
    summary.method == crate::capture::CONNECT_METHOD && summary.scheme.is_some()
}

/// Body-pane explanation for a `CONNECT` exchange, built only from its state
/// and relayed byte counts. The raw terminal reason is never echoed: for a
/// tunnel that failed to open it can hold the target or an OS error text.
fn opaque_tunnel_note(summary: &ExchangeSummary) -> String {
    let state = exchange_state_label(summary.state);
    // A tunnel's `200` is recorded only once the client connection was
    // handed to the relay, so a CONNECT without a response never opened.
    if !summary.has_response {
        return if summary.state == ExchangeState::Active {
            "Opaque tunnel not opened yet: no bytes have been relayed.".to_string()
        } else {
            format!(
                "Opaque tunnel not opened: the CONNECT ended as {state}; no bytes were relayed."
            )
        };
    }
    let base = "Opaque tunnel: tunneled bytes pass through without being captured; only connection metadata is stored.";
    if summary.state == ExchangeState::Active {
        return format!("{base} Tunnel open.");
    }
    match summary
        .terminal_reason
        .as_deref()
        .and_then(tunnel_byte_counts)
    {
        Some((to_origin, to_client)) => format!(
            "{base} Tunnel {state}: {to_origin} bytes client->origin, {to_client} bytes origin->client."
        ),
        None => format!("{base} Tunnel {state}."),
    }
}

/// Parses the relayed byte counts the tunnel relay stores at the end of its
/// terminal reason (`...: N bytes client->origin, M bytes origin->client...`).
fn tunnel_byte_counts(reason: &str) -> Option<(u64, u64)> {
    let (_, counts) = reason.rsplit_once(": ")?;
    let (to_origin, rest) = counts.split_once(" bytes client->origin, ")?;
    let (to_client, _) = rest.split_once(" bytes origin->client")?;
    Some((to_origin.parse().ok()?, to_client.parse().ok()?))
}

pub const fn direction_label(direction: MessageDirection) -> &'static str {
    match direction {
        MessageDirection::Request => "request",
        MessageDirection::Response => "response",
    }
}

pub const fn exchange_state_label(state: ExchangeState) -> &'static str {
    match state {
        ExchangeState::Active => "in progress",
        ExchangeState::Complete => "complete",
        ExchangeState::Failed => "failed",
        ExchangeState::Truncated => "truncated",
        ExchangeState::Interrupted => "interrupted",
    }
}

pub const fn capture_layer_label(layer: BodyCaptureLayer) -> &'static str {
    match layer {
        BodyCaptureLayer::PostTransferPreContentDecode => {
            "after transfer framing, before content decoding"
        }
        BodyCaptureLayer::SyntheticUnframed => "synthetic, not observed on a wire",
        BodyCaptureLayer::WireFramed => "raw wire-framed bytes",
        BodyCaptureLayer::ContentDecoded => "content-decoded bytes",
    }
}

/// Completeness of a body: complete, still streaming, or the committed prefix
/// of a body that ended early, with its reason.
pub fn body_completeness_label(meta: &BodyMeta) -> String {
    body_state_text(
        meta.committed_len,
        meta.expected_len,
        meta.completeness,
        meta.terminal_reason.as_deref(),
    )
}

pub fn body_state_text(
    committed_len: u64,
    expected_len: Option<u64>,
    completeness: BodyCompleteness,
    terminal_reason: Option<&str>,
) -> String {
    let of = expected_len.map_or(String::new(), |e| format!(" of {e} expected"));
    let reason = terminal_reason.map_or(String::new(), |r| format!(" ({r})"));
    match completeness {
        BodyCompleteness::Complete => format!("complete, {committed_len} bytes"),
        BodyCompleteness::InProgress => {
            format!("still streaming, {committed_len}{of} bytes committed so far")
        }
        BodyCompleteness::Truncated => {
            format!("truncated, {committed_len}{of} bytes committed{reason}")
        }
        BodyCompleteness::Interrupted => {
            format!("interrupted, {committed_len}{of} bytes committed{reason}")
        }
        BodyCompleteness::Failed => {
            format!("failed, {committed_len}{of} bytes committed{reason}")
        }
    }
}

#[cfg(test)]
#[path = "browse_tests.rs"]
mod store_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_copy_round_trips_every_byte() {
        let all: Vec<u8> = (0..=255u8).chain([0, 0, 0xff, 0xc3, 0x28]).collect();
        assert_eq!(parse_hex_copy(&hex_copy(&all)).unwrap(), all);
    }

    #[test]
    fn hex_row_layout_uses_absolute_offsets() {
        let row = hex_row(0x10010, b"Hello\0\xff");
        assert!(row.starts_with("00010010  48 65 6c 6c 6f 00 ff"));
        assert!(row.ends_with("|Hello..|"));
    }

    #[test]
    fn header_escape_is_unambiguous() {
        assert_eq!(escape_header_value(b"text/html"), "text/html");
        assert_eq!(escape_header_value(b"a\xffb"), "a\\xffb");
        assert_eq!(escape_header_value(b"a\\xffb"), "a\\\\xffb");
        assert_eq!(escape_header_value(b"\0\t"), "\\x00\\x09");
        assert_eq!(escape_header_value("café".as_bytes()), "café");
    }

    #[test]
    fn decode_reports_errors_nul_and_offsets() {
        let p = decode_text_window(b"ab\xc3(cd\0e", 100, false);
        assert_eq!(p.decode_errors, 1);
        assert_eq!(p.first_error_offset, Some(102));
        assert_eq!(p.rows, vec!["ab\u{FFFD}(cd\u{2400}e".to_string()]);
    }

    #[test]
    fn split_character_at_window_edges_is_not_an_error() {
        let s = "aé".as_bytes(); // 61 c3 a9
        let head = decode_text_window(&s[..2], 0, true);
        assert_eq!(head.decode_errors, 0);
        assert_eq!(head.trailing_incomplete, 1);
        let tail = decode_text_window(&s[2..], 2, false);
        assert_eq!(tail.decode_errors, 0);
        assert_eq!(tail.leading_continuation, 1);
        // At the committed end the incomplete sequence is an error.
        let end = decode_text_window(&s[..2], 0, false);
        assert_eq!(end.decode_errors, 1);
        assert_eq!(end.first_error_offset, Some(1));
    }

    #[test]
    fn long_line_is_split_into_bounded_rows() {
        let big = vec![b'x'; TEXT_ROW_CHARS * 3 + 1];
        let p = decode_text_window(&big, 0, false);
        assert_eq!(p.rows.len(), 4);
        assert!(p.rows.iter().all(|r| r.chars().count() <= TEXT_ROW_CHARS));
    }
}
