//! The trial workbench window: history table, filter field and byte inspector.

use crate::bytes::{self, DecodedPreview, HEX_ROW};
use crate::fixture::{self, Summary};
use crate::history::{Filter, FilterError, History};
use crate::metrics::{self, Metrics, ResourceSample};
use crate::qualify::Qualifier;
use crate::store::BodyStore;
use gpui_kit::{prelude::*, *};
use std::ops::Range;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

actions!(
    workbench,
    [
        FocusFilter,
        FocusHistory,
        FocusDetail,
        CycleFocus,
        CycleFocusBack,
        SelectNext,
        SelectPrev,
        PageNext,
        PagePrev,
        SelectFirst,
        SelectLast,
        ExtendNext,
        ExtendPrev,
        ToggleBodyView,
        CopyBytes,
        SubmitFilter,
        ClearFilter,
        FilterBackspace,
    ]
);

/// Bytes read for the first visible body window and the decoded preview.
pub const BODY_WINDOW: u64 = 256 * 1024;
const FILTER_DEBOUNCE: Duration = Duration::from_millis(150);
pub const APPEND_PER_TICK: usize = 10;
pub const APPEND_TICK: Duration = Duration::from_millis(100);

#[cfg(target_os = "windows")]
const MONO: &str = "Consolas";
#[cfg(target_os = "macos")]
const MONO: &str = "Menlo";
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
const MONO: &str = "DejaVu Sans Mono";

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-l", FocusFilter, None),
        KeyBinding::new("ctrl-1", FocusHistory, None),
        KeyBinding::new("ctrl-2", FocusDetail, None),
        KeyBinding::new("tab", CycleFocus, None),
        KeyBinding::new("shift-tab", CycleFocusBack, None),
        KeyBinding::new("ctrl-t", ToggleBodyView, None),
        KeyBinding::new("down", SelectNext, None),
        KeyBinding::new("up", SelectPrev, None),
        KeyBinding::new("pagedown", PageNext, None),
        KeyBinding::new("pageup", PagePrev, None),
        KeyBinding::new("home", SelectFirst, None),
        KeyBinding::new("end", SelectLast, None),
        KeyBinding::new("shift-down", ExtendNext, None),
        KeyBinding::new("shift-up", ExtendPrev, None),
        KeyBinding::new("ctrl-c", CopyBytes, None),
        KeyBinding::new("enter", SubmitFilter, Some("Filter")),
        KeyBinding::new("escape", ClearFilter, Some("Filter")),
        KeyBinding::new("backspace", FilterBackspace, Some("Filter")),
    ]);
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum BodyView {
    Hex,
    Text,
}

/// Accounts for an in-flight body read. Dropping it without `finish` means the
/// owning task was cancelled; the queued bytes are released either way.
struct ReadTicket {
    queued: Arc<AtomicU64>,
    cancelled: Arc<AtomicU64>,
    bytes: u64,
    finished: bool,
}

impl ReadTicket {
    fn finish(mut self) {
        self.finished = true;
    }
}

impl Drop for ReadTicket {
    fn drop(&mut self) {
        self.queued.fetch_sub(self.bytes, Ordering::Relaxed);
        if !self.finished {
            self.cancelled.fetch_add(1, Ordering::Relaxed);
        }
    }
}

pub struct BodyWindowBytes {
    pub offset: u64,
    pub bytes: Rc<Vec<u8>>,
}

pub struct Detail {
    pub id: u64,
    pub summary: Summary,
    pub headers: Vec<(String, String)>,
    pub body: Option<BodyWindowBytes>,
    pub preview: Option<Rc<DecodedPreview>>,
    pub read_error: Option<String>,
}

pub enum DetailState {
    Empty,
    Loaded(Detail),
}

pub struct StartupInfo {
    pub process_start: Instant,
    pub fixture_note: String,
}

pub struct Workbench {
    pub history: History,
    store: Arc<BodyStore>,
    pub list_scroll: UniformListScrollHandle,
    pub body_scroll: UniformListScrollHandle,
    pub filter_focus: FocusHandle,
    pub history_focus: FocusHandle,
    pub detail_focus: FocusHandle,
    pub filter_text: String,
    filter_error: Option<FilterError>,
    applied_filter: String,
    filter_task: Option<Task<()>>,
    pub selected: Option<u64>,
    generation: u64,
    current_generation: Arc<AtomicU64>,
    pub queued_bytes: Arc<AtomicU64>,
    /// Reads whose task was dropped (superseded by a newer selection or window).
    pub cancelled_reads: Arc<AtomicU64>,
    pub detail: DetailState,
    detail_task: Option<Task<()>>,
    window_task: Option<Task<()>>,
    window_pending: Option<u64>,
    pub view: BodyView,
    pub hex_cursor: u64,
    hex_anchor: Option<u64>,
    pub status: String,
    pub metrics: Metrics,
    select_mark: Option<(u64, Instant, bool)>,
    filter_mark: Option<Instant>,
    pub last_render: Option<Instant>,
    pub frame_probe: Option<&'static str>,
    first_frame: Option<StartupInfo>,
    pub appending: bool,
    pub appended: u64,
    pub stale_discarded: u64,
    pub reads_skipped: u64,
    _append_task: Task<()>,
    pub qualifier: Option<Qualifier>,
    pub last_select_ms: Option<f64>,
    pub max_detail_bytes: usize,
    rss_display: u64,
    rss_read_at: Option<Instant>,
    frame_builds: Rc<std::cell::RefCell<Vec<Duration>>>,
}

impl Workbench {
    pub fn new(
        history: History,
        store: BodyStore,
        startup: StartupInfo,
        qualifier: Option<Qualifier>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let append_task = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(APPEND_TICK).await;
                let Ok(()) = this.update(cx, |this, cx| this.append_tick(cx)) else {
                    break;
                };
            }
        });
        let history_focus = cx.focus_handle().tab_index(1).tab_stop(true);
        window.focus(&history_focus, cx);
        let mut this = Self {
            history,
            store: Arc::new(store),
            list_scroll: UniformListScrollHandle::new(),
            body_scroll: UniformListScrollHandle::new(),
            filter_focus: cx.focus_handle().tab_index(0).tab_stop(true),
            history_focus,
            detail_focus: cx.focus_handle().tab_index(2).tab_stop(true),
            filter_text: String::new(),
            filter_error: None,
            applied_filter: String::new(),
            filter_task: None,
            selected: None,
            generation: 0,
            current_generation: Arc::new(AtomicU64::new(0)),
            queued_bytes: Arc::new(AtomicU64::new(0)),
            cancelled_reads: Arc::new(AtomicU64::new(0)),
            detail: DetailState::Empty,
            detail_task: None,
            window_task: None,
            window_pending: None,
            view: BodyView::Hex,
            hex_cursor: 0,
            hex_anchor: None,
            status: "Ready. Ctrl+L filter, Ctrl+1 history, Ctrl+2 detail, Ctrl+T hex/text.".into(),
            metrics: Metrics::default(),
            select_mark: None,
            filter_mark: None,
            last_render: None,
            frame_probe: None,
            first_frame: Some(startup),
            appending: true,
            appended: 0,
            stale_discarded: 0,
            reads_skipped: 0,
            _append_task: append_task,
            qualifier: None,
            last_select_ms: None,
            max_detail_bytes: 0,
            rss_display: 0,
            rss_read_at: None,
            frame_builds: Rc::default(),
        };
        if let Some(q) = qualifier {
            this.qualifier = Some(q);
            Qualifier::start(window, cx);
        }
        this
    }

    fn append_tick(&mut self, cx: &mut Context<Self>) {
        // Reading process memory is costly on some platforms (Linux parses
        // /proc/self/smaps), so the status line uses a value refreshed once per second.
        if self
            .rss_read_at
            .is_none_or(|t| t.elapsed() >= Duration::from_secs(1))
        {
            self.rss_read_at = Some(Instant::now());
            self.rss_display = metrics::rss_bytes();
        }
        if !self.appending {
            return;
        }
        self.history.append(APPEND_PER_TICK);
        self.appended += APPEND_PER_TICK as u64;
        cx.notify();
    }

    pub fn resource_sample(&self, t_s: f64, phase: &'static str) -> ResourceSample {
        ResourceSample {
            t_s,
            phase,
            rss_bytes: metrics::rss_bytes(),
            queued_bytes: self.queued_bytes.load(Ordering::Relaxed),
            resident_summaries: self.history.resident(),
            total_rows: self.history.total(),
            detail_bytes: self.detail_bytes(),
        }
    }

    pub fn read_body_prefix(&self, id: u64, len: u64) -> Option<Vec<u8>> {
        self.store.read(&self.history.summary(id), 0, len).ok()
    }

    pub fn detail_bytes(&self) -> usize {
        match &self.detail {
            DetailState::Loaded(d) => d.body.as_ref().map_or(0, |b| b.bytes.len()),
            DetailState::Empty => 0,
        }
    }

    // ----- selection and detail loading -------------------------------------------------

    pub fn selected_row(&self) -> Option<usize> {
        self.selected.and_then(|id| self.history.row_of(id))
    }

    pub fn select_id(&mut self, id: Option<u64>, cx: &mut Context<Self>) {
        if self.selected == id {
            return;
        }
        self.selected = id;
        self.generation += 1;
        let generation = self.generation;
        self.current_generation.store(generation, Ordering::SeqCst);
        self.window_task = None;
        self.window_pending = None;
        self.hex_cursor = 0;
        self.hex_anchor = None;
        self.body_scroll.scroll_to_item(0, ScrollStrategy::Top);
        let Some(id) = id else {
            self.detail = DetailState::Empty;
            self.detail_task = None;
            cx.notify();
            return;
        };
        self.select_mark = Some((generation, Instant::now(), false));
        let summary = self.history.summary(id);
        let headers = fixture::headers(self.history.seed(), &summary);
        self.detail = DetailState::Loaded(Detail {
            id,
            summary: summary.clone(),
            headers,
            body: None,
            preview: None,
            read_error: None,
        });
        let store = self.store.clone();
        let current = self.current_generation.clone();
        let ticket = self.read_ticket(summary.response_len.min(BODY_WINDOW));
        let want = ticket.bytes;
        // Dropping the previous task cancels it; the generation check below also
        // skips a read that a background thread has not started yet.
        self.detail_task = Some(cx.spawn(async move |this, cx| {
            let result = cx
                .background_executor()
                .spawn(async move {
                    if current.load(Ordering::SeqCst) != generation {
                        return None;
                    }
                    let read = store.read(&summary, 0, want);
                    let preview = read
                        .as_ref()
                        .ok()
                        .map(|b| bytes::decode_preview(b, summary.response_len));
                    Some((read, preview))
                })
                .await;
            ticket.finish();
            let _ = this.update(cx, |this, cx| {
                let Some((read, preview)) = result else {
                    this.reads_skipped += 1;
                    return;
                };
                if this.generation != generation {
                    this.stale_discarded += 1;
                    return;
                }
                if let DetailState::Loaded(d) = &mut this.detail {
                    match read {
                        Ok(b) => {
                            d.body = Some(BodyWindowBytes {
                                offset: 0,
                                bytes: Rc::new(b),
                            });
                            d.preview = preview.map(Rc::new);
                            this.max_detail_bytes = this.max_detail_bytes.max(this.detail_bytes());
                        }
                        Err(e) => d.read_error = Some(e.to_string()),
                    }
                }
                cx.notify();
            });
        }));
        cx.notify();
    }

    fn read_ticket(&self, bytes: u64) -> ReadTicket {
        self.queued_bytes.fetch_add(bytes, Ordering::Relaxed);
        ReadTicket {
            queued: self.queued_bytes.clone(),
            cancelled: self.cancelled_reads.clone(),
            bytes,
            finished: false,
        }
    }

    fn select_row(&mut self, row: usize, cx: &mut Context<Self>) {
        let count = self.history.row_count();
        if count == 0 {
            return;
        }
        let row = row.min(count - 1);
        self.list_scroll
            .scroll_to_item(row, ScrollStrategy::Nearest);
        self.select_id(self.history.id_at(row), cx);
    }

    fn move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let count = self.history.row_count();
        if count == 0 {
            return;
        }
        let current = self
            .selected_row()
            .unwrap_or_else(|| top_row(&self.list_scroll));
        let next = if self.selected_row().is_none() {
            current
        } else {
            (current as isize + delta).clamp(0, count as isize - 1) as usize
        };
        self.select_row(next, cx);
    }

    /// Ensure the hex rows around `offset` are loaded, replacing the current window.
    fn request_window(&mut self, offset: u64, cx: &mut Context<Self>) {
        let DetailState::Loaded(d) = &self.detail else {
            return;
        };
        let aligned = offset / BODY_WINDOW * BODY_WINDOW;
        if self.window_pending == Some(aligned)
            || d.body.as_ref().is_some_and(|b| b.offset == aligned)
        {
            return;
        }
        self.window_pending = Some(aligned);
        let summary = d.summary.clone();
        let store = self.store.clone();
        let generation = self.generation;
        let current = self.current_generation.clone();
        let ticket = self.read_ticket((summary.response_len - aligned).min(BODY_WINDOW));
        let want = ticket.bytes;
        self.window_task = Some(cx.spawn(async move |this, cx| {
            let read = cx
                .background_executor()
                .spawn(async move {
                    (current.load(Ordering::SeqCst) == generation)
                        .then(|| store.read(&summary, aligned, want))
                })
                .await;
            ticket.finish();
            let _ = this.update(cx, |this, cx| {
                if this.generation != generation || this.window_pending != Some(aligned) {
                    this.stale_discarded += 1;
                    return;
                }
                this.window_pending = None;
                if let (DetailState::Loaded(d), Some(Ok(b))) = (&mut this.detail, read) {
                    d.body = Some(BodyWindowBytes {
                        offset: aligned,
                        bytes: Rc::new(b),
                    });
                }
                this.max_detail_bytes = this.max_detail_bytes.max(this.detail_bytes());
                cx.notify();
            });
        }));
    }

    // ----- filter -----------------------------------------------------------------------

    fn edit_filter(&mut self, text: String, window: &mut Window, cx: &mut Context<Self>) {
        self.filter_text = text;
        self.filter_task = Some(cx.spawn_in(window, async move |this, cx| {
            cx.background_executor().timer(FILTER_DEBOUNCE).await;
            let _ = this.update(cx, |this, cx| this.submit_filter(cx));
        }));
        cx.notify();
    }

    pub fn set_filter_text(&mut self, text: &str, cx: &mut Context<Self>) {
        self.filter_text = text.to_string();
        self.submit_filter(cx);
    }

    pub fn submit_filter(&mut self, cx: &mut Context<Self>) {
        self.filter_task = None;
        if self.filter_text == self.applied_filter && self.filter_error.is_none() {
            return;
        }
        let started = Instant::now();
        match Filter::parse(&self.filter_text) {
            Err(e) => self.filter_error = Some(e),
            Ok(f) => {
                self.filter_error = None;
                self.applied_filter = self.filter_text.clone();
                self.history.set_filter(f);
                self.filter_mark = Some(started);
                match self.selected_row() {
                    Some(row) => self.list_scroll.scroll_to_item(row, ScrollStrategy::Center),
                    None => self.list_scroll.scroll_to_item(0, ScrollStrategy::Top),
                }
            }
        }
        cx.notify();
    }

    // ----- clipboard --------------------------------------------------------------------

    /// Selected hex byte range, if it lies inside the loaded window.
    pub fn selected_bytes(&self) -> Option<(Range<u64>, Vec<u8>)> {
        let DetailState::Loaded(d) = &self.detail else {
            return None;
        };
        let body = d.body.as_ref()?;
        let anchor = self.hex_anchor.unwrap_or(self.hex_cursor);
        let (a, b) = (anchor.min(self.hex_cursor), anchor.max(self.hex_cursor));
        let start = a * HEX_ROW as u64;
        let end = ((b + 1) * HEX_ROW as u64).min(d.summary.response_len);
        let w_end = body.offset + body.bytes.len() as u64;
        if start < body.offset || end > w_end || start >= end {
            return None;
        }
        let bytes =
            body.bytes[(start - body.offset) as usize..(end - body.offset) as usize].to_vec();
        Some((start..end, bytes))
    }

    pub fn copy_selected_bytes(&mut self, cx: &mut Context<Self>) -> Option<Vec<u8>> {
        match self.selected_bytes() {
            Some((range, bytes)) => {
                cx.write_to_clipboard(ClipboardItem::new_string(bytes::hex_copy(&bytes)));
                self.status = format!(
                    "Copied bytes {:#x}..{:#x} ({} bytes) as hex.",
                    range.start,
                    range.end,
                    bytes.len()
                );
                cx.notify();
                Some(bytes)
            }
            None => {
                self.status = "Nothing to copy: move to loaded hex rows first.".into();
                cx.notify();
                None
            }
        }
    }

    pub fn set_hex_selection(&mut self, anchor: u64, cursor: u64) {
        self.hex_anchor = Some(anchor);
        self.hex_cursor = cursor;
    }

    fn move_hex(&mut self, delta: i64, extend: bool, cx: &mut Context<Self>) {
        let DetailState::Loaded(d) = &self.detail else {
            return;
        };
        let rows = self.body_row_count(d);
        if rows == 0 {
            return;
        }
        if extend {
            self.hex_anchor.get_or_insert(self.hex_cursor);
        } else {
            self.hex_anchor = None;
        }
        self.hex_cursor = (self.hex_cursor as i64 + delta).clamp(0, rows as i64 - 1) as u64;
        self.body_scroll
            .scroll_to_item(self.hex_cursor as usize, ScrollStrategy::Nearest);
        cx.notify();
    }

    fn body_row_count(&self, d: &Detail) -> u64 {
        match self.view {
            BodyView::Hex => d.summary.response_len.div_ceil(HEX_ROW as u64),
            BodyView::Text => d.preview.as_ref().map_or(0, |p| p.rows.len() as u64),
        }
    }

    pub fn toggle_view(&mut self, cx: &mut Context<Self>) {
        self.view = match self.view {
            BodyView::Hex => BodyView::Text,
            BodyView::Text => BodyView::Hex,
        };
        self.hex_cursor = 0;
        self.hex_anchor = None;
        self.body_scroll.scroll_to_item(0, ScrollStrategy::Top);
        cx.notify();
    }

    // ----- measurement hooks ------------------------------------------------------------

    fn on_frame(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let now = Instant::now();
        if let Some(startup) = self.first_frame.take() {
            self.metrics
                .record("cold_start_to_first_render", now - startup.process_start);
            self.metrics.note("fixture_prepare", startup.fixture_note);
        }
        if let (Some(probe), Some(last)) = (self.frame_probe, self.last_render) {
            self.metrics.record(probe, now - last);
        }
        self.last_render = Some(now);
        if let Some((generation, t0, headers_seen)) = self.select_mark {
            if generation == self.generation {
                if !headers_seen {
                    self.metrics.record("select_to_headers_render", now - t0);
                    let ms = (now - t0).as_secs_f64() * 1000.0;
                    self.last_select_ms = Some(ms);
                    self.select_mark = Some((generation, t0, true));
                }
                if let DetailState::Loaded(d) = &self.detail
                    && (d.body.is_some() || d.summary.response_len == 0)
                {
                    self.metrics
                        .record("select_to_body_window_render", now - t0);
                    if d.summary.response_len > 1 << 20 {
                        self.metrics
                            .record("select_to_body_window_render_large", now - t0);
                    }
                    self.select_mark = None;
                }
            } else {
                self.select_mark = None;
            }
        }
        let builds: Vec<Duration> = self.frame_builds.borrow_mut().drain(..).collect();
        for b in builds {
            self.metrics.record("frame_build_cpu", b);
            if self.frame_probe == Some("scroll_frame_interval") {
                self.metrics.record("scroll_frame_build_cpu", b);
            }
        }
        if let Some(t0) = self.filter_mark.take() {
            self.metrics
                .record("filter_submit_to_first_page_render", now - t0);
        }
        if self.qualifier.is_some() {
            Qualifier::on_frame(self, window, cx);
        }
    }

    // ----- rendering ----------------------------------------------------------------------

    fn render_history_row(&self, row: usize, s: &Summary) -> Stateful<Div> {
        let selected = self.selected == Some(s.id);
        let status = if s.status == 0 {
            "—".to_string()
        } else {
            s.status.to_string()
        };
        let status_color = match s.status {
            0 => rgb(0x9399b2),
            200..=299 => rgb(0xa6e3a1),
            300..=399 => rgb(0x89b4fa),
            400..=499 => rgb(0xf9e2af),
            _ => rgb(0xf38ba8),
        };
        let label = format!(
            "Exchange {}, {} {}{}, status {} {}, {} bytes",
            s.id,
            s.method,
            s.host,
            s.path,
            status,
            fixture::status_text(s.status),
            s.response_len
        );
        let cell = |w: f32| {
            div()
                .w(px(w))
                .flex_shrink_0()
                .overflow_hidden()
                .whitespace_nowrap()
        };
        div()
            .id(("row", s.id))
            // AccessKit's Windows adapter does not expose selection on table
            // rows yet (accesskit#29), so the history is a listbox of options.
            .role(Role::ListBoxOption)
            .aria_label(label)
            .aria_selected(selected)
            .aria_position_in_set(row + 1)
            .aria_size_of_set(self.history.row_count())
            .when(selected, |d| d.aria_active_descendant())
            .h(px(22.))
            .flex()
            .items_center()
            .px_2()
            .gap_2()
            .font_family(MONO)
            .text_xs()
            .when(selected, |d| d.bg(rgb(0x45475a)))
            .when(!selected && row % 2 == 1, |d| d.bg(rgb(0x1f1f2e)))
            .child(cell(60.).child(s.id.to_string()))
            .child(cell(60.).child(s.method))
            .child(cell(170.).child(s.host))
            .child(
                div()
                    .flex_1()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .child(s.path.clone()),
            )
            .child(cell(40.).text_color(status_color).child(status))
            .child(cell(80.).child(human_size(s.response_len)))
    }

    fn render_body_rows(
        &mut self,
        range: Range<usize>,
        cx: &mut Context<Self>,
    ) -> Vec<Stateful<Div>> {
        let DetailState::Loaded(d) = &self.detail else {
            return Vec::new();
        };
        let mut need_window = None;
        let anchor = self.hex_anchor.unwrap_or(self.hex_cursor);
        let (sel_a, sel_b) = (anchor.min(self.hex_cursor), anchor.max(self.hex_cursor));
        let focused_cursor = self.hex_cursor;
        let rows = match self.view {
            BodyView::Hex => range
                .map(|row| {
                    let off = row as u64 * HEX_ROW as u64;
                    let line = d.body.as_ref().and_then(|b| {
                        let end = b.offset + b.bytes.len() as u64;
                        (off >= b.offset && off < end).then(|| {
                            let s = (off - b.offset) as usize;
                            let e = (s + HEX_ROW).min(b.bytes.len());
                            bytes::hex_row(off, &b.bytes[s..e])
                        })
                    });
                    let line = line.unwrap_or_else(|| {
                        need_window.get_or_insert(off);
                        format!("{off:08x}  (loading window)")
                    });
                    let in_sel = (row as u64) >= sel_a && (row as u64) <= sel_b;
                    div()
                        .id(("hex", row))
                        .role(Role::ListBoxOption)
                        .aria_label(line.clone())
                        .aria_selected(in_sel)
                        .when(row as u64 == focused_cursor, |d| d.aria_active_descendant())
                        .h(px(18.))
                        .px_2()
                        .whitespace_nowrap()
                        .when(in_sel, |d| d.bg(rgb(0x313244)))
                        .when(row as u64 == focused_cursor, |d| {
                            d.border_l_2().border_color(rgb(0xf5c2e7))
                        })
                        .child(line)
                })
                .collect(),
            BodyView::Text => {
                let preview = d.preview.clone();
                range
                    .map(|row| {
                        let line = preview
                            .as_ref()
                            .and_then(|p| p.rows.get(row).cloned())
                            .unwrap_or_default();
                        div()
                            .id(("text", row))
                            .role(Role::ListBoxOption)
                            .aria_label(line.clone())
                            .aria_selected(row as u64 == focused_cursor)
                            .when(row as u64 == focused_cursor, |d| d.aria_active_descendant())
                            .h(px(18.))
                            .px_2()
                            .whitespace_nowrap()
                            .when(row as u64 == focused_cursor, |d| d.bg(rgb(0x313244)))
                            .child(line)
                    })
                    .collect()
            }
        };
        if let Some(off) = need_window {
            self.request_window(off, cx);
        }
        rows
    }

    fn render_detail(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let hidden_note = match (self.selected, self.selected_row()) {
            (Some(id), None) => Some(format!(
                "Exchange {id} is selected but hidden by the current filter. Clear the filter (Escape in the filter field) to show its row."
            )),
            _ => None,
        };
        let focused = self.detail_focus.is_focused(window);
        let DetailState::Loaded(d) = &self.detail else {
            let msg = if self.history.row_count() == 0 {
                if self.history.is_filtered() {
                    "No exchanges match the filter."
                } else {
                    "No capture yet."
                }
            } else {
                "Select an exchange to inspect its headers and body."
            };
            return div()
                .id("detail-empty")
                .role(Role::Status)
                .aria_label(msg)
                .p_4()
                .text_color(rgb(0x9399b2))
                .child(msg)
                .into_any_element();
        };
        let body_state = if d.summary.status == 0 {
            "No response recorded for this exchange.".to_string()
        } else if d.summary.response_len == 0 {
            "Response has an empty body.".to_string()
        } else if let Some(e) = &d.read_error {
            format!("Body read failed: {e}")
        } else if d.body.is_none() {
            "Loading body window…".to_string()
        } else {
            match (self.view, &d.preview) {
                (BodyView::Hex, _) => format!(
                    "Hex, byte offsets. {} bytes total; window {:#x}..{:#x} loaded. Shift+Up/Down selects rows, Ctrl+C copies as hex.",
                    d.summary.response_len,
                    d.body.as_ref().map_or(0, |b| b.offset),
                    d.body
                        .as_ref()
                        .map_or(0, |b| b.offset + b.bytes.len() as u64)
                ),
                (BodyView::Text, Some(p)) => format!(
                    "Decoded as {} (preview of first {} of {} bytes{}). {} decode error{}{}. NUL shown as ␀, invalid sequences as �; source bytes unchanged.",
                    p.encoding,
                    human_size(BODY_WINDOW.min(p.source_len)),
                    p.source_len,
                    if p.truncated { ", truncated" } else { "" },
                    p.decode_errors,
                    if p.decode_errors == 1 { "" } else { "s" },
                    p.first_error_offset
                        .map_or(String::new(), |o| format!(", first at byte {o:#x}"))
                ),
                (BodyView::Text, None) => "No decoded preview.".into(),
            }
        };
        let rows = self.body_row_count(d) as usize;
        let header_rows = d.headers.iter().enumerate().map(|(i, (k, v))| {
            div()
                .id(("hdr", i))
                .role(Role::Row)
                .aria_label(format!("{k}: {v}"))
                .flex()
                .gap_2()
                .child(
                    div()
                        .w(px(110.))
                        .flex_shrink_0()
                        .text_color(rgb(0x89b4fa))
                        .child(k.clone()),
                )
                .child(div().overflow_hidden().whitespace_nowrap().child(v.clone()))
        });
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
            .child(
                div()
                    .id("headers")
                    .role(Role::Table)
                    .aria_label(format!("Headers of exchange {}", d.id))
                    .p_2()
                    .font_family(MONO)
                    .text_xs()
                    .flex()
                    .flex_col()
                    .children(header_rows),
            )
            .when_some(hidden_note, |el, n| {
                el.child(
                    div()
                        .id("hidden-note")
                        .role(Role::Status)
                        .aria_label(n.clone())
                        .px_2()
                        .text_color(rgb(0xf9e2af))
                        .child(n),
                )
            })
            .child(
                div()
                    .id("tabs")
                    .role(Role::TabList)
                    .aria_label("Body view")
                    .flex()
                    .gap_2()
                    .px_2()
                    .text_sm()
                    .child(tab("tab-hex", "Hex", self.view == BodyView::Hex))
                    .child(tab("tab-text", "Text", self.view == BodyView::Text))
                    .child(
                        div()
                            .text_color(rgb(0x9399b2))
                            .text_xs()
                            .child("Ctrl+T toggles"),
                    ),
            )
            .child(
                div()
                    .id("body-state")
                    .role(Role::Status)
                    .aria_label(body_state.clone())
                    .px_2()
                    .text_xs()
                    .text_color(rgb(0xbac2de))
                    .child(body_state),
            )
            .child(
                div()
                    .id("body")
                    .role(Role::ListBox)
                    .aria_label(match self.view {
                        BodyView::Hex => "Body hex rows",
                        BodyView::Text => "Body decoded text rows",
                    })
                    .flex_1()
                    .font_family(MONO)
                    .text_xs()
                    .when(focused, |d| d.border_1().border_color(rgb(0xf5c2e7)))
                    .child(
                        uniform_list(
                            "body-rows",
                            rows,
                            cx.processor(|this, range: Range<usize>, _w, cx| {
                                this.render_body_rows(range, cx)
                            }),
                        )
                        .size_full()
                        .track_scroll(&self.body_scroll),
                    ),
            )
            .into_any_element()
    }
}

impl Render for Workbench {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let render_start = Instant::now();
        self.on_frame(window, cx);
        let filter_focused = self.filter_focus.is_focused(window);
        let history_focused = self.history_focus.is_focused(window);
        let count = self.history.row_count();
        let filter_label = if self.filter_text.is_empty() && !filter_focused {
            "method:GET status:4xx host:api …".to_string()
        } else if filter_focused {
            format!("{}▏", self.filter_text)
        } else {
            self.filter_text.clone()
        };
        let summary_line = format!(
            "{} of {} exchanges{} · +{} live (100/s) · {} summaries resident · RSS {} · last select→detail {}",
            count,
            self.history.total(),
            if self.history.is_filtered() {
                " (filtered)"
            } else {
                ""
            },
            self.appended,
            self.history.resident(),
            human_size(self.rss_display),
            self.last_select_ms
                .map_or("—".into(), |ms| format!("{ms:.1} ms"))
        );
        let detail = self.render_detail(window, cx);
        let el = div()
            .id("workbench")
            .role(Role::Application)
            .aria_label("HTTP inspection workbench (M0.1 desktop trial)")
            .key_context("Workbench")
            .on_action(cx.listener(|this, _: &FocusFilter, w, cx| w.focus(&this.filter_focus, cx)))
            .on_action(
                cx.listener(|this, _: &FocusHistory, w, cx| w.focus(&this.history_focus, cx)),
            )
            .on_action(cx.listener(|this, _: &FocusDetail, w, cx| w.focus(&this.detail_focus, cx)))
            .on_action(cx.listener(|_, _: &CycleFocus, w, cx| w.focus_next(cx)))
            .on_action(cx.listener(|_, _: &CycleFocusBack, w, cx| w.focus_prev(cx)))
            .on_action(cx.listener(|this, _: &ToggleBodyView, _, cx| this.toggle_view(cx)))
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(0x1e1e2e))
            .text_color(rgb(0xcdd6f4))
            .text_sm()
            .child(
                div()
                    .id("toolbar")
                    .role(Role::Toolbar)
                    .aria_label("Project and listener")
                    .flex()
                    .gap_4()
                    .px_3()
                    .py_1()
                    .bg(rgb(0x181825))
                    .child(
                        div()
                            .id("project")
                            .role(Role::Label)
                            .aria_label("Project: synthetic fixture, offline")
                            .child("Project: synthetic fixture (offline)"),
                    )
                    .child(
                        div()
                            .id("listener")
                            .role(Role::Status)
                            .aria_label("Listener stopped. Offline fixture; appends are synthetic.")
                            .child("Listener: stopped · synthetic appends"),
                    )
                    .child(div().text_color(rgb(0x9399b2)).child(summary_line)),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_1()
                    .child(div().child("Filter"))
                    .child(
                        div()
                            .id("filter")
                            .role(Role::SearchInput)
                            .aria_label("History filter")
                            .aria_value(self.filter_text.clone())
                            .aria_placeholder("method:GET status:4xx host:api")
                            .key_context("Filter")
                            .track_focus(&self.filter_focus)
                            .on_key_down(cx.listener(|this, e: &KeyDownEvent, w, cx| {
                                let m = &e.keystroke.modifiers;
                                if m.control || m.alt || m.platform {
                                    return;
                                }
                                if let Some(ch) = &e.keystroke.key_char
                                    && !ch.chars().any(char::is_control)
                                {
                                    let t = format!("{}{}", this.filter_text, ch);
                                    this.edit_filter(t, w, cx);
                                    cx.stop_propagation();
                                }
                            }))
                            .on_action(cx.listener(|this, _: &FilterBackspace, w, cx| {
                                let mut t = this.filter_text.clone();
                                t.pop();
                                this.edit_filter(t, w, cx);
                            }))
                            .on_action(
                                cx.listener(|this, _: &SubmitFilter, _, cx| this.submit_filter(cx)),
                            )
                            .on_action(cx.listener(|this, _: &ClearFilter, _, cx| {
                                this.set_filter_text("", cx)
                            }))
                            .on_click(cx.listener(|this, _, w, cx| w.focus(&this.filter_focus, cx)))
                            .flex_1()
                            .px_2()
                            .py_0p5()
                            .rounded_sm()
                            .font_family(MONO)
                            .bg(rgb(0x11111b))
                            .border_1()
                            .border_color(if filter_focused {
                                rgb(0xf5c2e7)
                            } else {
                                rgb(0x45475a)
                            })
                            .when(self.filter_text.is_empty() && !filter_focused, |d| {
                                d.text_color(rgb(0x6c7086))
                            })
                            .child(filter_label),
                    )
                    .when_some(self.filter_error.clone(), |el, e| {
                        let msg = format!("Filter error at column {}: {}", e.at + 1, e.message);
                        el.child(
                            div()
                                .id("filter-error")
                                .role(Role::Alert)
                                .aria_label(msg.clone())
                                .text_color(rgb(0xf38ba8))
                                .child(msg),
                        )
                    }),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .id("history")
                            .role(Role::ListBox)
                            .aria_label("Exchange history")
                            .key_context("History")
                            .track_focus(&self.history_focus)
                            .on_action(
                                cx.listener(|this, _: &SelectNext, _, cx| {
                                    this.move_selection(1, cx)
                                }),
                            )
                            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| {
                                this.move_selection(-1, cx)
                            }))
                            .on_action(
                                cx.listener(|this, _: &PageNext, _, cx| {
                                    this.move_selection(25, cx)
                                }),
                            )
                            .on_action(
                                cx.listener(|this, _: &PagePrev, _, cx| {
                                    this.move_selection(-25, cx)
                                }),
                            )
                            .on_action(
                                cx.listener(|this, _: &SelectFirst, _, cx| this.select_row(0, cx)),
                            )
                            .on_action(cx.listener(|this, _: &SelectLast, _, cx| {
                                let n = this.history.row_count();
                                this.select_row(n.saturating_sub(1), cx)
                            }))
                            .w(relative(0.55))
                            .flex()
                            .flex_col()
                            .border_r_1()
                            .border_color(if history_focused {
                                rgb(0xf5c2e7)
                            } else {
                                rgb(0x313244)
                            })
                            .when(history_focused, |d| d.border_1())
                            .child(
                                div()
                                    .flex()
                                    .gap_2()
                                    .px_2()
                                    .font_family(MONO)
                                    .text_xs()
                                    .text_color(rgb(0x9399b2))
                                    .child(div().w(px(60.)).child("#"))
                                    .child(div().w(px(60.)).child("Method"))
                                    .child(div().w(px(170.)).child("Host"))
                                    .child(div().flex_1().child("Path"))
                                    .child(div().w(px(40.)).child("Status"))
                                    .child(div().w(px(80.)).child("Size")),
                            )
                            .child(
                                uniform_list(
                                    "history-rows",
                                    count,
                                    cx.processor(|this, range: Range<usize>, _w, cx| {
                                        let start = range.start;
                                        let rows = this.history.rows(range);
                                        let entity = cx.entity().downgrade();
                                        rows.iter()
                                            .enumerate()
                                            .map(|(i, s)| {
                                                let id = s.id;
                                                let entity = entity.clone();
                                                this.render_history_row(start + i, s).on_click(
                                                    move |_, w, cx| {
                                                        let _ = entity.update(cx, |this, cx| {
                                                            w.focus(&this.history_focus, cx);
                                                            this.select_id(Some(id), cx);
                                                        });
                                                    },
                                                )
                                            })
                                            .collect::<Vec<_>>()
                                    }),
                                )
                                .flex_1()
                                .track_scroll(&self.list_scroll),
                            )
                            .when(count == 0, |d| {
                                let msg = if self.history.is_filtered() {
                                    "No exchanges match the filter."
                                } else {
                                    "No capture yet."
                                };
                                d.child(
                                    div()
                                        .id("history-empty")
                                        .role(Role::Status)
                                        .aria_label(msg)
                                        .p_4()
                                        .child(msg),
                                )
                            }),
                    )
                    .child(
                        div()
                            .id("detail")
                            .role(Role::Document)
                            .aria_label("Exchange detail")
                            .key_context("Detail")
                            .track_focus(&self.detail_focus)
                            .on_action(cx.listener(|this, _: &SelectNext, _, cx| {
                                this.move_hex(1, false, cx)
                            }))
                            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| {
                                this.move_hex(-1, false, cx)
                            }))
                            .on_action(
                                cx.listener(|this, _: &PageNext, _, cx| {
                                    this.move_hex(32, false, cx)
                                }),
                            )
                            .on_action(cx.listener(|this, _: &PagePrev, _, cx| {
                                this.move_hex(-32, false, cx)
                            }))
                            .on_action(
                                cx.listener(|this, _: &ExtendNext, _, cx| {
                                    this.move_hex(1, true, cx)
                                }),
                            )
                            .on_action(cx.listener(|this, _: &ExtendPrev, _, cx| {
                                this.move_hex(-1, true, cx)
                            }))
                            .on_action(cx.listener(|this, _: &CopyBytes, _, cx| {
                                this.copy_selected_bytes(cx);
                            }))
                            .flex_1()
                            .min_w_0()
                            .child(detail),
                    ),
            )
            .child(
                div()
                    .id("statusbar")
                    .role(Role::Status)
                    .aria_label(self.status.clone())
                    .px_3()
                    .py_0p5()
                    .bg(rgb(0x181825))
                    .text_xs()
                    .child(self.status.clone()),
            );
        self.metrics.record("render_fn_cpu", render_start.elapsed());
        // Paint hook: render start to end of paint, excluding GPU present.
        let builds = self.frame_builds.clone();
        el.child(
            canvas(
                |_, _, _| (),
                move |_, _, _, _| builds.borrow_mut().push(render_start.elapsed()),
            )
            .absolute()
            .size_0(),
        )
    }
}

pub fn human_size(n: u64) -> String {
    match n {
        0..1024 => format!("{n} B"),
        1024..1_048_576 => format!("{:.1} KiB", n as f64 / 1024.0),
        _ => format!("{:.1} MiB", n as f64 / 1_048_576.0),
    }
}

/// Index of the first visible row of a uniform list, from its scroll offset.
pub fn top_row(handle: &UniformListScrollHandle) -> usize {
    let state = handle.0.borrow();
    let Some(size) = state.last_item_size else {
        return 0;
    };
    let item_h = size.item.height.as_f32();
    if item_h <= 0.0 {
        return 0;
    }
    (-state.base_handle.offset().y.as_f32() / item_h).max(0.0) as usize
}

#[cfg(test)]
mod tests {
    use super::ReadTicket;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicU64, Ordering};

    #[test]
    fn read_ticket_releases_bytes_and_counts_cancellation() {
        let queued = Arc::new(AtomicU64::new(0));
        let cancelled = Arc::new(AtomicU64::new(0));
        let ticket = |bytes| {
            queued.fetch_add(bytes, Ordering::Relaxed);
            ReadTicket {
                queued: queued.clone(),
                cancelled: cancelled.clone(),
                bytes,
                finished: false,
            }
        };
        let a = ticket(100);
        let b = ticket(50);
        assert_eq!(queued.load(Ordering::Relaxed), 150);
        a.finish();
        drop(b); // task dropped before its read completed
        assert_eq!(queued.load(Ordering::Relaxed), 0);
        assert_eq!(cancelled.load(Ordering::Relaxed), 1);
    }
}
