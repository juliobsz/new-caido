"""Adds env-gated filter tracing (WB_FILTER_TRACE=1) to a copy of the a6d2546
desktop crate. Each trace line goes to stderr as

    FT <unix_us> <mono_ms> <event> <detail>

`unix_us` comes from SystemTime (GetSystemTimePreciseAsFileTime on Windows) so
an external probe can correlate; `mono_ms` is Instant-based since first trace.
With the variable unset, behaviour is unchanged apart from an env lookup."""
import pathlib, sys

root = pathlib.Path(sys.argv[1]) / "crates" / "workbench-desktop" / "src"

def patch(rel, old, new, count=1):
    p = root / rel
    s = p.read_text(encoding="utf-8")
    if s.count(old) != count:
        raise SystemExit(f"{rel}: expected {count} match(es) of {old[:60]!r}, found {s.count(old)}")
    p.write_text(s.replace(old, new), encoding="utf-8", newline="")

(root / "app" / "filter_trace.rs").write_text('''//! Local diagnostic tracing for filter latency (not part of the product).
use std::sync::OnceLock;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

static ON: OnceLock<bool> = OnceLock::new();
static START: OnceLock<Instant> = OnceLock::new();

pub(crate) fn enabled() -> bool {
    *ON.get_or_init(|| std::env::var_os("WB_FILTER_TRACE").is_some())
}

pub(crate) fn mono_ms() -> f64 {
    START.get_or_init(Instant::now).elapsed().as_secs_f64() * 1000.0
}

pub(crate) fn trace(event: &str, detail: std::fmt::Arguments<'_>) {
    if !enabled() {
        return;
    }
    let unix_us = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_micros())
        .unwrap_or(0);
    eprintln!("FT {unix_us} {:.3} {event} {detail}", mono_ms());
}
''', encoding="utf-8", newline="")

# module declaration
patch("app.rs", "mod export;\n", "mod export;\npub(crate) mod filter_trace;\n")

# edit, debounce fire, submit
patch("app.rs",
"""    fn update_filter(&mut self, query: String, cx: &mut Context<Self>) {
        self.filter_query = query;
        self.filter_error = None;
        let timer = cx.background_executor().timer(Duration::from_millis(150));
        self.filter_task = Some(cx.spawn(async move |view, cx| {
            timer.await;
            view.update(cx, |this, cx| {
                match HistoryFilter::parse(&this.filter_query) {
                    Ok(filter) => {
                        this.filter_error = None;
                        if filter != this.history_filter {
                            this.history_filter = filter;
                            this.reload_filtered_history(true, cx);
                        }""",
"""    fn update_filter(&mut self, query: String, cx: &mut Context<Self>) {
        filter_trace::trace("edit", format_args!("{query:?}"));
        self.filter_query = query;
        self.filter_error = None;
        let timer = cx.background_executor().timer(Duration::from_millis(150));
        self.filter_task = Some(cx.spawn(async move |view, cx| {
            timer.await;
            filter_trace::trace("debounce_timer_done", format_args!(""));
            view.update(cx, |this, cx| {
                filter_trace::trace("debounce_fired", format_args!("{:?}", this.filter_query));
                match HistoryFilter::parse(&this.filter_query) {
                    Ok(filter) => {
                        this.filter_error = None;
                        if filter != this.history_filter {
                            this.history_filter = filter;
                            filter_trace::trace("submit", format_args!("{:?}", this.filter_query));
                            this.reload_filtered_history(true, cx);
                        } else {
                            filter_trace::trace("submit_unchanged", format_args!("{:?}", this.filter_query));
                        }""")

# render after an applied filter page
patch("app.rs",
"""    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.restore_annotation_focus(window, cx);""",
"""    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        if let Some(session) = self.browse.as_mut().and_then(|b| b.trace_render_pending.take()) {
            filter_trace::trace("render", format_args!("session={session}"));
        }
        self.restore_annotation_focus(window, cx);""")

# browse state: pending render marker
patch("app/browse.rs",
"""    pub(super) history_reader: SharedReader,""",
"""    pub(super) history_reader: SharedReader,
    /// Diagnostic: session whose first page was applied but not yet rendered.
    pub(super) trace_render_pending: Option<u64>,""")
patch("app/browse.rs",
"""            history_reader: Arc::new(Mutex::new(Some(history))),""",
"""            history_reader: Arc::new(Mutex::new(Some(history))),
            trace_render_pending: None,""")

# traced read helper
patch("app/browse.rs",
"""impl WorkbenchView {
    /// Opens the read connections of the just-opened project and reads the
    /// first history page.""",
"""/// `run_read` with lock-wait and read-duration tracing (diagnostic).
pub(super) async fn run_read_traced<T: Send + 'static>(
    label: String,
    executor: BackgroundExecutor,
    reader: SharedReader,
    read: impl FnOnce(&ProjectReader) -> T + Send + 'static,
) -> Option<(T, ReadStats)> {
    let queued = super::filter_trace::mono_ms();
    executor
        .spawn(async move {
            let started = super::filter_trace::mono_ms();
            let guard = lock(&reader);
            let locked = super::filter_trace::mono_ms();
            let reader = guard.as_ref()?;
            let result = read(reader);
            let done = super::filter_trace::mono_ms();
            super::filter_trace::trace(
                "read",
                format_args!(
                    "{label} queue_ms={:.3} lock_wait_ms={:.3} read_ms={:.3}",
                    started - queued,
                    locked - started,
                    done - locked
                ),
            );
            Some((result, reader.read_stats()))
        })
        .await
}

impl WorkbenchView {
    /// Opens the read connections of the just-opened project and reads the
    /// first history page.""")

# reload + requery markers
patch("app/browse.rs",
"""        let Some(browse) = self.browse.as_mut() else {
            return;
        };
        self.next_session += 1;
        browse.session = BrowseSession::with_filter(""",
"""        let Some(browse) = self.browse.as_mut() else {
            return;
        };
        self.next_session += 1;
        super::filter_trace::trace("reload", format_args!("session={}", self.next_session));
        browse.session = BrowseSession::with_filter(""")
patch("app/browse.rs",
"""        let anchor = browse.scroll_anchor.map(|(id, _)| id);
        browse.session.requery(anchor);""",
"""        let anchor = browse.scroll_anchor.map(|(id, _)| id);
        super::filter_trace::trace("requery", format_args!("session={}", browse.session.session()));
        browse.session.requery(anchor);""")

# page spawn / apply
patch("app/browse.rs",
"""        let reader = browse.history_reader.clone();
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
                }""",
"""        let reader = browse.history_reader.clone();
        let executor = cx.background_executor().clone();
        let read_request = request.clone();
        let label = format!("page session={} page={}", request.session, request.page);
        super::filter_trace::trace("page_spawn", format_args!("{label}"));
        cx.spawn(async move |this, cx| {
            let Some((result, stats)) =
                run_read_traced(label.clone(), executor, reader, move |r| read_request.run(r)).await
            else {
                return;
            };
            super::filter_trace::trace("page_result_on_ui", format_args!("{label}"));
            this.update(cx, |this, cx| {
                let Some(browse) = this.browse.as_mut() else {
                    return;
                };
                if browse.session.session() != request.session {
                    super::filter_trace::trace("page_stale", format_args!("{label}"));
                    return;
                }""")
patch("app/browse.rs",
"""                if browse.session.accept_page(request, result) == browse::Accepted::Applied {""",
"""                let accepted = browse.session.accept_page(request, result);
                super::filter_trace::trace(
                    "page_applied",
                    format_args!("{label} accepted={:?} rows={}", accepted, browse.session.row_count()),
                );
                if page == 0 {
                    browse.trace_render_pending = Some(browse.session.session());
                }
                if accepted == browse::Accepted::Applied {""")

# live refresh read
patch("app/capture.rs",
"""            let req_for_read = request.clone();
            let Some((result, stats)) =
                super::browse::run_read(executor, reader, move |r| req_for_read.run(r)).await""",
"""            let req_for_read = request.clone();
            let label = format!("live session={}", request.session);
            let Some((result, stats)) =
                super::browse::run_read_traced(label, executor, reader, move |r| req_for_read.run(r)).await""")
print("patched")
