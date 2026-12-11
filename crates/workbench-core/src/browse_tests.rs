//! Store-backed tests of [`BrowseSession`] (M1.3): paging reads no body
//! chunks at the SQL level, selection reads headers first and then one
//! bounded window, results are tagged and discarded when stale, and stored
//! bytes and partial/missing states survive reopen.
//!
//! The SQLite authorizer probe follows Gemini's `m13-page-reads-04484a9`
//! experiment: the authorizer runs when a statement is prepared, and this
//! crate prepares every statement per call (no statement cache), so each read
//! is checked.

use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::{env, fs, process};

use rusqlite::ErrorCode;
use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

use super::*;
use crate::fixture::{self, DEFAULT_SEED, StoreOptions, StoredShape};
use crate::project::{history_query, list_exchanges_query};
use crate::{
    BodyCaptureLayer, FinishExchange, FinishMessage, HeaderFidelity, HeaderField, NewBody,
    NewRequest, NewResponse, Project, ProjectReader, StartedExchange,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = env::temp_dir().join(format!(
            "wb-m13-{tag}-{}-{}",
            process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Records every table read a statement prepares on a reader connection and
/// optionally denies `body_chunks`.
#[derive(Clone, Default)]
struct ReadProbe {
    state: Arc<Mutex<ProbeLog>>,
}

#[derive(Default)]
struct ProbeLog {
    deny_body_chunks: bool,
    exchanges_reads: usize,
    headers_reads: usize,
    body_chunk_reads: usize,
}

impl ReadProbe {
    fn attach(reader: &mut ProjectReader) -> Self {
        let probe = Self::default();
        let state = Arc::clone(&probe.state);
        reader
            .connection_mut()
            .authorizer(Some(move |ctx: AuthContext<'_>| {
                if let AuthAction::Read { table_name, .. } = ctx.action {
                    let mut log = state.lock().unwrap();
                    match table_name {
                        "exchanges" => log.exchanges_reads += 1,
                        "message_headers" => log.headers_reads += 1,
                        "body_chunks" => {
                            log.body_chunk_reads += 1;
                            if log.deny_body_chunks {
                                return Authorization::Deny;
                            }
                        }
                        _ => {}
                    }
                }
                Authorization::Allow
            }))
            .unwrap();
        probe
    }

    fn deny_body_chunks(&self, deny: bool) {
        self.state.lock().unwrap().deny_body_chunks = deny;
    }

    fn counts(&self) -> (usize, usize, usize) {
        let log = self.state.lock().unwrap();
        (log.exchanges_reads, log.headers_reads, log.body_chunk_reads)
    }
}

fn is_auth_denied(err: &ProjectError) -> bool {
    matches!(
        err,
        ProjectError::Storage { source, .. }
            if source.sqlite_error_code() == Some(ErrorCode::AuthorizationForStatementDenied)
    )
}

/// Bytes of the large probe body: NUL and 0xFF runs, and a two-byte UTF-8
/// character straddling the first window boundary.
fn probe_body(len: usize) -> Vec<u8> {
    let mut body = vec![0u8; len];
    fixture::binary_bytes(DEFAULT_SEED, 0, &mut body);
    body[BODY_WINDOW_LEN - 1] = 0xC3;
    body[BODY_WINDOW_LEN] = 0xA9;
    body
}

fn store_exchange(
    project: &mut Project,
    path: &str,
    response: Option<&[u8]>,
    request_body: Option<&[u8]>,
) -> StartedExchange {
    let started = project
        .begin_exchange(&NewRequest {
            connection_id: None,
            stream_id: None,
            method: "POST".to_string(),
            authority: "probe.test".to_string(),
            path: path.to_string(),
            protocol_version: "HTTP/1.1".to_string(),
            headers: vec![
                HeaderField::text("Host", "probe.test"),
                HeaderField::text("Set-Cookie", "a=1"),
                HeaderField::text("set-cookie", "b=2"),
                HeaderField::new("X-Raw", b"\xff\x00raw".to_vec()),
            ],
            fidelity: HeaderFidelity::ParsedFields,
            started_at_ms: 1,
            body: request_body.map(|_| NewBody::new(BodyCaptureLayer::SyntheticUnframed)),
        })
        .unwrap();
    if let (Some(id), Some(bytes)) = (started.request_body_id, request_body) {
        project.append_body_bytes(id, bytes).unwrap();
    }
    project
        .finish_message(started.request_revision_id, &FinishMessage::complete())
        .unwrap();
    if let Some(bytes) = response {
        let resp = project
            .begin_response(
                started.exchange_id,
                &NewResponse {
                    status_code: 200,
                    reason_phrase: Some("OK".to_string()),
                    protocol_version: "HTTP/1.1".to_string(),
                    headers: vec![HeaderField::text(
                        "Content-Type",
                        "application/octet-stream",
                    )],
                    fidelity: HeaderFidelity::ParsedFields,
                    recorded_at_ms: 2,
                    body: Some(NewBody::new(BodyCaptureLayer::SyntheticUnframed)),
                },
            )
            .unwrap();
        if !bytes.is_empty() {
            project
                .append_body_bytes(resp.body_id.unwrap(), bytes)
                .unwrap();
        }
        project
            .finish_message(resp.revision_id, &FinishMessage::complete())
            .unwrap();
    }
    project
        .finish_exchange(
            started.exchange_id,
            &FinishExchange::complete(Some(3), Some(2)),
        )
        .unwrap();
    started
}

/// Pages the whole history through the session, letting `between_pages` run
/// after every page.
fn page_all(
    session: &mut BrowseSession,
    reader: &ProjectReader,
    mut between_pages: impl FnMut(usize),
) {
    while let Some(request) = session.next_page_request() {
        let result = request.run(reader);
        assert_eq!(session.accept_page(request, result), Accepted::Applied);
        assert!(session.page_error().is_none(), "{:?}", session.page_error());
        between_pages(session.pages_loaded());
    }
}

#[test]
fn paging_reads_no_body_chunks_and_selection_reads_one_bounded_window() {
    let dir = TempDir::new("reads");
    let mut project = Project::create(dir.0.join("reads.wbproj")).unwrap();
    let options = StoreOptions {
        seed: DEFAULT_SEED,
        rows: 300,
        large_bodies: false,
        leave_last_active: false,
    };
    fixture::store_history(&mut project, &options).unwrap();
    let body = probe_body(3 * BODY_WINDOW_LEN + 100);
    let large = store_exchange(&mut project, "/large", Some(&body), Some(b"req\0\xff"));
    let total = project.exchange_count().unwrap();

    let mut reader = project.open_reader().unwrap();
    let probe = ReadProbe::attach(&mut reader);
    probe.deny_body_chunks(true);

    // Page the whole history while the writer keeps inserting exchanges.
    let mut session = BrowseSession::with_residency(1, project.info().id.clone(), 25, usize::MAX);
    let mut inserted = Vec::new();
    page_all(&mut session, &reader, |page| {
        if page % 3 == 1 {
            inserted.push(store_exchange(&mut project, "/late", Some(b"late"), None));
        }
    });
    assert!(session.exhausted());
    assert!(session.pages_loaded() > 10);
    assert_eq!(session.row_count(), total, "no duplicates or skips");
    assert_eq!(session.high_water(), Some(large.seq));
    let seqs: Vec<i64> = (0..session.row_count())
        .filter_map(|i| session.row(i).map(|r| r.seq))
        .collect();
    assert_eq!(seqs.len(), session.resident_rows());
    assert!(seqs.windows(2).all(|w| w[0] > w[1]), "strictly descending");
    assert_eq!(seqs.last(), Some(&1));
    assert!(!inserted.is_empty());
    for late in &inserted {
        assert!(late.seq > large.seq);
        assert_eq!(session.row_of(late.exchange_id), None);
    }

    let (exchange_reads, header_reads, chunk_reads) = probe.counts();
    assert!(exchange_reads > 0, "the probe observed the paging queries");
    assert_eq!(header_reads, 0, "paging reads no header rows");
    assert_eq!(chunk_reads, 0, "paging prepared no body_chunks statement");
    let stats = reader.read_stats();
    assert_eq!(stats.summary_rows, total as u64);
    assert_eq!(stats.body_chunk_rows, 0);
    assert_eq!(stats.body_range_reads, 0);

    // Selection reads headers and body metadata, still with no body chunk.
    let detail_request = session.select(Some(large.exchange_id)).unwrap();
    let detail = detail_request.run(&reader);
    let (accepted, window_request) = session.accept_detail(detail_request, detail);
    assert_eq!(accepted, Accepted::Applied);
    let (_, header_reads, chunk_reads) = probe.counts();
    assert!(header_reads > 0);
    assert_eq!(chunk_reads, 0, "headers load before any body chunk");
    assert_eq!(reader.read_stats().body_chunk_rows, 0);
    let DetailPane::Loaded(loaded) = session.detail() else {
        panic!("detail not loaded: {:?}", session.detail());
    };
    assert_eq!(loaded.direction, MessageDirection::Response);
    let names: Vec<&str> = loaded
        .detail
        .request
        .headers
        .iter()
        .map(|h| h.name.as_str())
        .collect();
    assert_eq!(names, ["Host", "Set-Cookie", "set-cookie", "X-Raw"]);
    assert_eq!(loaded.detail.request.headers[3].value, b"\xff\x00raw");

    // The first body read is one bounded window, after the headers.
    let window_request = window_request.expect("a window is requested after the headers");
    assert_eq!(
        (window_request.offset, window_request.len),
        (0, BODY_WINDOW_LEN)
    );
    let denied = window_request.run(&reader).unwrap_err();
    assert!(is_auth_denied(&denied), "positive control: {denied}");
    probe.deny_body_chunks(false);
    let window = window_request.run(&reader);
    assert_eq!(
        session.accept_window(window_request, window),
        Accepted::Applied
    );
    let stats = reader.read_stats();
    assert_eq!(stats.body_bytes, BODY_WINDOW_LEN as u64);
    assert!(stats.body_chunk_rows > 0);
    assert!(
        stats.body_chunk_rows <= 2,
        "only the chunks under one window"
    );

    let DetailPane::Loaded(loaded) = session.detail() else {
        unreachable!()
    };
    let BodyPane::Ready(window) = &loaded.body else {
        panic!("window not ready: {:?}", loaded.body);
    };
    assert_eq!(window.bytes, &body[..BODY_WINDOW_LEN]);
    assert_eq!(window.committed_len, body.len() as u64);
    assert_eq!(window.completeness, BodyCompleteness::Complete);
    assert_eq!(window.text.trailing_incomplete, 1);
    assert!(window.hex_row(1).starts_with("00000010  "));

    // Later windows keep byte identity and absolute alignment.
    let mut rebuilt = window.bytes.clone();
    while let Some(next) = session.step_window(1) {
        let result = next.run(&reader);
        assert_eq!(session.accept_window(next, result), Accepted::Applied);
        let DetailPane::Loaded(loaded) = session.detail() else {
            unreachable!()
        };
        let BodyPane::Ready(window) = &loaded.body else {
            unreachable!()
        };
        assert_eq!(window.offset, rebuilt.len() as u64);
        if window.offset == BODY_WINDOW_LEN as u64 {
            assert_eq!(window.text.leading_continuation, 1);
        }
        rebuilt.extend_from_slice(&window.bytes);
    }
    assert_eq!(rebuilt, body);

    // The request body is a separate window of the request revision.
    let request_window = session
        .set_direction(MessageDirection::Request)
        .expect("request body window");
    let result = request_window.run(&reader);
    assert_eq!(
        session.accept_window(request_window, result),
        Accepted::Applied
    );
    let DetailPane::Loaded(loaded) = session.detail() else {
        unreachable!()
    };
    let BodyPane::Ready(window) = &loaded.body else {
        unreachable!()
    };
    assert_eq!(window.bytes, b"req\0\xff");
    assert_eq!(window.text.rows, ["req\u{2400}\u{FFFD}"]);
    assert_eq!(window.text.decode_errors, 1);
}

#[test]
fn stale_results_are_discarded_and_empty_bodies_stay_distinct() {
    let dir = TempDir::new("stale");
    let mut project = Project::create(dir.0.join("stale.wbproj")).unwrap();
    let a = store_exchange(&mut project, "/a", Some(&[1u8; 100]), None);
    let b = store_exchange(&mut project, "/b", Some(&[2u8; 200]), None);
    let empty = store_exchange(&mut project, "/empty", Some(&[]), None);
    let reader = project.open_reader().unwrap();
    let project_id = project.info().id.clone();

    let mut session = BrowseSession::new(7, project_id.clone(), 10);
    let page = session.next_page_request().unwrap();
    let result = page.run(&reader);
    session.accept_page(page, result);
    assert_eq!(session.row_count(), 3);
    assert_eq!(
        session.select(Some(a.exchange_id)),
        Some(DetailRequest {
            session: 7,
            generation: 1,
            exchange_id: a.exchange_id,
        })
    );

    // A late page from another session is ignored.
    let foreign = PageRequest {
        session: 6,
        page: 0,
        before_seq: None,
        limit: 10,
        filter: HistoryFilter::default(),
        response_watermark: None,
        epoch: 0,
    };
    let result = foreign.run(&reader);
    assert_eq!(session.accept_page(foreign, result), Accepted::Stale);
    assert_eq!(session.row_count(), 3);

    // Selecting B before A's detail arrives makes A's detail stale.
    let request_a = DetailRequest {
        session: 7,
        generation: 1,
        exchange_id: a.exchange_id,
    };
    let request_b = session.select(Some(b.exchange_id)).unwrap();
    let detail_a = request_a.run(&reader);
    assert_eq!(
        session.accept_detail(request_a, detail_a).0,
        Accepted::Stale
    );
    assert!(
        matches!(session.detail(), DetailPane::Loading { exchange_id } if *exchange_id == b.exchange_id)
    );
    let detail_b = request_b.run(&reader);
    let (accepted, window_b) = session.accept_detail(request_b, detail_b);
    assert_eq!(accepted, Accepted::Applied);
    let window_b = window_b.unwrap();

    // Switching direction makes B's response window stale; B has no request
    // body, which is shown as absent, not as loading or empty.
    assert_eq!(session.set_direction(MessageDirection::Request), None);
    let result = window_b.run(&reader);
    assert_eq!(session.accept_window(window_b, result), Accepted::Stale);
    let DetailPane::Loaded(loaded) = session.detail() else {
        unreachable!()
    };
    assert!(matches!(&loaded.body, BodyPane::Absent(text) if text == "The request has no body."));

    // A zero-length body needs no read and is shown as empty.
    let request = session.select(Some(empty.exchange_id)).unwrap();
    let detail = request.run(&reader);
    let (_, window) = session.accept_detail(request, detail);
    assert_eq!(window, None);
    let DetailPane::Loaded(loaded) = session.detail() else {
        unreachable!()
    };
    assert_eq!(loaded.body, BodyPane::Empty);

    // A window for a previous selection is stale even if it targets the same
    // body after reselecting (new generation).
    let request = session.select(Some(a.exchange_id)).unwrap();
    let detail = request.run(&reader);
    let window_old = session.accept_detail(request, detail).1.unwrap();
    session.select(None);
    let request = session.select(Some(a.exchange_id)).unwrap();
    let result = window_old.run(&reader);
    assert_eq!(session.accept_window(window_old, result), Accepted::Stale);
    let detail = request.run(&reader);
    assert_eq!(session.accept_detail(request, detail).0, Accepted::Applied);
    assert!(session.stale_discarded() >= 4);
    assert_eq!(session.selected_row(), session.row_of(a.exchange_id));
}

#[test]
fn deep_history_pages_seek_the_sequence_index() {
    let dir = TempDir::new("plan");
    let project = Project::create(dir.0.join("plan.wbproj")).unwrap();
    let mut reader = project.open_reader().unwrap();
    for (order, cursor) in [(ListOrder::Descending, true), (ListOrder::Ascending, true)] {
        let sql = format!("EXPLAIN QUERY PLAN {}", list_exchanges_query(order, cursor));
        let conn = reader.connection_mut();
        let mut stmt = conn.prepare(&sql).unwrap();
        let plan: Vec<String> = stmt
            .query_map(rusqlite::params![25, 1000], |row| row.get::<_, String>(3))
            .unwrap()
            .map(Result::unwrap)
            .collect();
        let top = plan
            .iter()
            .find(|line| line.contains(" e "))
            .unwrap_or_else(|| panic!("no exchanges step in {plan:?}"));
        assert!(
            top.starts_with("SEARCH e USING") && (top.contains("seq<?") || top.contains("seq>?")),
            "{order:?} page with cursor must seek the sequence index: {plan:?}"
        );
    }
}

#[test]
fn reopened_history_keeps_order_bytes_and_partial_states() {
    let dir = TempDir::new("reopen");
    let path = dir.0.join("reopen.wbproj");
    let options = StoreOptions {
        seed: DEFAULT_SEED,
        rows: 120,
        large_bodies: false,
        leave_last_active: true,
    };
    {
        let mut project = Project::create(&path).unwrap();
        fixture::store_history(&mut project, &options).unwrap();
        // Dropped without finishing the last exchange.
    }
    let project = Project::open(&path).unwrap();
    assert_eq!(project.recovery_report().exchanges_interrupted, 1);
    let reader = project.open_reader().unwrap();
    let mut session = BrowseSession::new(1, project.info().id.clone(), 40);
    page_all(&mut session, &reader, |_| {});
    assert_eq!(session.row_count(), 120);

    let mut seen = [false; 4];
    for row in 0..session.row_count() {
        let summary = session.row(row).unwrap().clone();
        let request = session.select(Some(summary.id)).unwrap();
        let detail = request.run(&reader);
        let (_, window_request) = session.accept_detail(request, detail);
        let DetailPane::Loaded(loaded) = session.detail() else {
            panic!("{:?}", session.detail());
        };
        let fixture_id: u64 = loaded
            .detail
            .request
            .headers
            .iter()
            .find(|h| h.name == fixture::STORED_ROW_HEADER)
            .and_then(|h| h.value_str()?.parse().ok())
            .unwrap();
        assert_eq!(fixture_id as i64, summary.seq, "insertion order kept");
        let s = fixture::summary(options.seed, fixture_id);
        let shape = fixture::stored_shape(&options, &s);
        match shape {
            StoredShape::NoResponse => {
                seen[0] = true;
                assert!(loaded.detail.response.is_none());
                assert!(!summary.has_response);
                session.set_direction(MessageDirection::Response);
                let DetailPane::Loaded(loaded) = session.detail() else {
                    unreachable!()
                };
                assert!(
                    matches!(&loaded.body, BodyPane::Absent(text) if text.contains("ended as failed")),
                    "{:?}",
                    loaded.body
                );
                continue;
            }
            StoredShape::TruncatedResponse => {
                seen[1] = true;
                let meta = loaded.body_meta().unwrap();
                assert_eq!(meta.completeness, BodyCompleteness::Truncated);
                assert!(body_completeness_label(meta).starts_with("truncated, "));
            }
            StoredShape::LeftActive => {
                seen[2] = true;
                assert_eq!(summary.state, ExchangeState::Interrupted);
                if s.status == 0 {
                    assert!(loaded.detail.response.is_none());
                    continue;
                }
                let meta = loaded.body_meta().unwrap();
                assert_eq!(meta.completeness, BodyCompleteness::Interrupted);
                assert!(body_completeness_label(meta).starts_with("interrupted, "));
            }
            StoredShape::Complete => seen[3] = true,
        }
        let committed = fixture::stored_committed_len(&options, &s);
        let window_request = if loaded.direction == MessageDirection::Response {
            window_request
        } else {
            session.set_direction(MessageDirection::Response)
        };
        let Some(window_request) = window_request else {
            assert_eq!(committed, 0);
            continue;
        };
        let result = window_request.run(&reader);
        session.accept_window(window_request, result);
        let DetailPane::Loaded(loaded) = session.detail() else {
            unreachable!()
        };
        let BodyPane::Ready(window) = &loaded.body else {
            panic!("{:?}", loaded.body);
        };
        let mut expected = vec![0u8; committed as usize];
        fixture::stored_response_bytes(&options, &s, 0, &mut expected);
        assert_eq!(window.bytes, expected, "row {fixture_id} bytes");
    }
    assert_eq!(seen, [true; 4], "every stored shape was browsed");
}

#[test]
fn scrolling_keeps_pages_bounded_and_refetches_them_below_the_high_water() {
    let dir = TempDir::new("evict");
    let mut project = Project::create(dir.0.join("evict.wbproj")).unwrap();
    let options = StoreOptions {
        seed: DEFAULT_SEED,
        rows: 500,
        large_bodies: false,
        leave_last_active: false,
    };
    fixture::store_history(&mut project, &options).unwrap();
    let mut reader = project.open_reader().unwrap();
    let probe = ReadProbe::attach(&mut reader);
    probe.deny_body_chunks(true);
    let mut session = BrowseSession::with_residency(3, project.info().id.clone(), 20, 3);

    // Scroll down 10 rows at a time, the way the table reports its viewport.
    let mut top = 0;
    let mut max_resident = 0;
    loop {
        let requests = session.show_rows(top..top + 30);
        if requests.is_empty() && session.exhausted() && top + 30 >= session.row_count() {
            break;
        }
        for request in requests {
            let result = request.run(&reader);
            assert_eq!(session.accept_page(request, result), Accepted::Applied);
        }
        max_resident = max_resident.max(session.resident_pages());
        top += 10;
    }
    assert_eq!(session.row_count(), 500);
    assert_eq!(session.pages_loaded(), 25);
    assert!(max_resident <= 3, "resident pages peaked at {max_resident}");
    assert!(session.resident_rows() <= 60);
    assert_eq!(session.row(0), None, "the top page was evicted");

    // Newer exchanges do not appear when the top page is read again.
    let late = store_exchange(&mut project, "/late", Some(b"late"), None);
    let requests = session.show_rows(0..30);
    assert_eq!(requests[0].page, 0);
    assert_eq!(requests[0].before_seq, Some(501));
    for request in requests {
        let result = request.run(&reader);
        assert_eq!(session.accept_page(request, result), Accepted::Applied);
    }
    assert!(session.page_error().is_none(), "{:?}", session.page_error());
    assert_eq!(session.row(0).map(|r| r.seq), Some(500));
    assert_eq!(session.row(25).map(|r| r.seq), Some(475));
    assert_eq!(session.row_of(late.exchange_id), None);
    assert_eq!(session.high_water(), Some(500));

    // Selection survives eviction of its page.
    let request = session.select_row(5).unwrap();
    let id = request.exchange_id;
    for top in (0..480).step_by(20) {
        for request in session.show_rows(top..top + 20) {
            let result = request.run(&reader);
            session.accept_page(request, result);
        }
    }
    assert_eq!(session.row_of(id), None);
    assert_eq!(session.selected(), Some(id));
    assert_eq!(session.selected_row(), Some(5));
    assert_eq!(
        probe.counts().2,
        0,
        "no body_chunks statement while scrolling"
    );
    assert_eq!(reader.read_stats().body_chunk_rows, 0);
}

fn read_failure(reason: &str) -> ProjectError {
    ProjectError::Integrity {
        path: PathBuf::from("history.wbproj"),
        reason: reason.to_string(),
    }
}

#[test]
fn failed_append_stays_visible_and_is_not_reissued_on_repaint() {
    let dir = TempDir::new("append-fail");
    let mut project = Project::create(dir.0.join("append-fail.wbproj")).unwrap();
    let options = StoreOptions {
        seed: DEFAULT_SEED,
        rows: 50,
        large_bodies: false,
        leave_last_active: false,
    };
    fixture::store_history(&mut project, &options).unwrap();
    let reader = project.open_reader().unwrap();
    let mut session = BrowseSession::with_residency(4, project.info().id.clone(), 20, 3);

    let first = session.next_page_request().unwrap();
    let result = first.run(&reader);
    session.accept_page(first, result);
    assert_eq!(session.row_count(), 20);

    // The table nears the end: page 1 is appended and its read fails.
    let requests = session.show_rows(5..20);
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].page, 1);
    assert_eq!(
        session.accept_page(requests[0].clone(), Err(read_failure("page 1 is corrupt"))),
        Accepted::Applied
    );
    let shown = session.append_error().map(str::to_string);
    assert!(shown.as_deref().unwrap().contains("page 1 is corrupt"));

    // Every repaint of the same rows, and of the failure row itself, keeps
    // the failure and issues no read.
    for _ in 0..5 {
        assert_eq!(session.show_rows(5..20), Vec::new());
        assert_eq!(session.show_rows(19..21), Vec::new());
        assert_eq!(session.append_error().map(str::to_string), shown);
        assert_eq!(session.page_error().map(str::to_string), shown);
        assert!(!session.page_loading());
        assert!(!session.complete());
    }
    assert_eq!(session.next_page_request(), None);
    assert_eq!(session.row_count(), 20);
    assert_eq!(session.row_error(19), None, "loaded rows are not failed");

    // An explicit retry reads the page again even with the table scrolled
    // back to the top, where showing rows would not append.
    assert_eq!(session.show_rows(0..5), Vec::new());
    let retried = session.retry_failed_pages();
    assert_eq!(retried.iter().map(|r| r.page).collect::<Vec<_>>(), [1]);
    assert_eq!(session.page_error(), None);
    assert!(session.page_loading());
    for request in retried {
        let result = request.run(&reader);
        session.accept_page(request, result);
    }
    assert_eq!(session.row_count(), 40);
    assert_eq!(
        session.retry_failed_pages(),
        Vec::new(),
        "nothing left failed"
    );
    loop {
        let requests =
            session.show_rows(session.row_count().saturating_sub(5)..session.row_count());
        if requests.is_empty() {
            break;
        }
        for request in requests {
            let result = request.run(&reader);
            session.accept_page(request, result);
        }
    }
    assert_eq!(session.row_count(), 50);
    assert!(session.complete());
    assert_eq!(session.page_error(), None);
}

#[test]
fn failed_refill_stays_visible_at_its_rows_and_is_not_reissued_on_repaint() {
    let dir = TempDir::new("refill-fail");
    let mut project = Project::create(dir.0.join("refill-fail.wbproj")).unwrap();
    let options = StoreOptions {
        seed: DEFAULT_SEED,
        rows: 200,
        large_bodies: false,
        leave_last_active: false,
    };
    fixture::store_history(&mut project, &options).unwrap();
    let reader = project.open_reader().unwrap();
    let mut session = BrowseSession::with_residency(5, project.info().id.clone(), 20, 3);

    // Page to the end, which evicts the top pages.
    let mut top = 0;
    while !session.complete() {
        for request in session.show_rows(top..top + 20) {
            let result = request.run(&reader);
            session.accept_page(request, result);
        }
        top += 20;
    }
    assert_eq!(session.row(0), None, "page 0 was evicted");

    // Scrolling back reads pages 0 and 1 again; page 0's read fails.
    let requests = session.show_rows(0..15);
    let pages: Vec<usize> = requests.iter().map(|r| r.page).collect();
    assert_eq!(pages, [0, 1]);
    for request in requests {
        if request.page == 0 {
            session.accept_page(request, Err(read_failure("page 0 is corrupt")));
        } else {
            let result = request.run(&reader);
            session.accept_page(request, result);
        }
    }
    let shown = session.row_error(0).map(str::to_string);
    assert!(shown.as_deref().unwrap().contains("page 0 is corrupt"));
    assert_eq!(session.row_error(19).map(str::to_string), shown);
    assert_eq!(session.row_error(20), None);
    assert_eq!(session.row(0), None);
    assert!(session.row(20).is_some());

    // Repainting the same rows keeps the failure at them and issues no read.
    for _ in 0..5 {
        assert_eq!(session.show_rows(0..15), Vec::new());
        assert_eq!(session.row_error(3).map(str::to_string), shown);
        assert_eq!(session.page_error().map(str::to_string), shown);
        assert!(!session.page_loading());
        assert!(!session.complete());
    }

    // A refill whose rows changed between reads fails the same stable way.
    let requests = session.retry_failed_pages();
    assert_eq!(requests.iter().map(|r| r.page).collect::<Vec<_>>(), [0]);
    assert_eq!(
        session.show_rows(0..15),
        Vec::new(),
        "retry already in flight"
    );
    let mut changed = requests[0].run(&reader).unwrap();
    changed.rows.pop();
    session.accept_page(requests[0].clone(), Ok(changed));
    assert!(
        session
            .row_error(0)
            .unwrap()
            .contains("changed between reads")
    );
    assert_eq!(session.show_rows(0..15), Vec::new());

    // Scrolled away from the failed page, a retry still reads it again; the
    // residency bound may evict it once read, which is not a failure.
    for request in session.show_rows(100..115) {
        let result = request.run(&reader);
        session.accept_page(request, result);
    }
    assert!(session.row_error(0).is_some());
    let requests = session.retry_failed_pages();
    assert_eq!(requests.iter().map(|r| r.page).collect::<Vec<_>>(), [0]);
    assert!(session.page_loading());
    let result = requests[0].run(&reader);
    session.accept_page(requests[0].clone(), result);
    assert_eq!(session.row_error(0), None);
    assert_eq!(session.page_error(), None);
    assert!(session.complete());
    assert!(session.resident_pages() <= 3);
    assert_eq!(session.retry_failed_pages(), Vec::new());

    // Scrolling back shows the page.
    for request in session.show_rows(0..15) {
        let result = request.run(&reader);
        session.accept_page(request, result);
    }
    assert_eq!(session.row(0).map(|r| r.seq), Some(200));
}

#[test]
fn live_refresh_prepends_arrivals_preserves_selection_and_reads_no_body_chunks() {
    let dir = TempDir::new("live-refresh");
    let mut project = Project::create(dir.0.join("live.wbproj")).unwrap();
    let e1 = store_exchange(&mut project, "/one", Some(b"resp-1"), None);
    let e2 = store_exchange(&mut project, "/two", Some(b"resp-2"), None);

    let mut reader = project.open_reader().unwrap();
    let probe = ReadProbe::attach(&mut reader);
    probe.deny_body_chunks(true);

    let mut session = BrowseSession::new(9, project.info().id.clone(), 20);
    let page = session.next_page_request().unwrap();
    let page_res = page.run(&reader);
    assert_eq!(session.accept_page(page, page_res), Accepted::Applied);
    assert_eq!(session.row_count(), 2);
    assert_eq!(session.row(0).unwrap().id, e2.exchange_id);
    assert_eq!(session.row(1).unwrap().id, e1.exchange_id);

    // Select e2 (row 0) before live traffic arrives.
    let detail_req = session.select_row(0).unwrap();
    let detail_res = detail_req.run(&reader);
    assert_eq!(
        session.accept_detail(detail_req, detail_res).0,
        Accepted::Applied
    );
    assert_eq!(session.selected(), Some(e2.exchange_id));
    assert_eq!(session.selected_row(), Some(0));

    // Record an active live exchange (no response yet), then refresh live history.
    let active = project
        .begin_exchange(&NewRequest {
            connection_id: None,
            stream_id: None,
            method: "POST".to_string(),
            authority: "127.0.0.1:9999".to_string(),
            path: "/live".to_string(),
            protocol_version: "HTTP/1.1".to_string(),
            headers: vec![HeaderField::text("Host", "127.0.0.1:9999")],
            fidelity: HeaderFidelity::ParsedFields,
            started_at_ms: 100,
            body: None,
        })
        .unwrap();
    project
        .finish_message(active.request_revision_id, &FinishMessage::complete())
        .unwrap();

    let refresh1 = session.live_refresh_request(&[]).unwrap();
    let res1 = refresh1.run(&reader);
    let (acc1, out1) = session.accept_live_refresh(refresh1, res1);
    assert_eq!(acc1, Accepted::Applied);
    assert_eq!(out1.prepended, 1);
    assert!(!out1.updated_selected);
    assert_eq!(session.row_count(), 3);
    assert_eq!(session.row(0).unwrap().id, active.exchange_id);
    assert_eq!(session.row(0).unwrap().state, ExchangeState::Active);
    assert_eq!(session.row(0).unwrap().status_code, None);
    // Selection stays pinned to e2, now shifted to row 1!
    assert_eq!(session.selected(), Some(e2.exchange_id));
    assert_eq!(session.selected_row(), Some(1));
    assert_eq!(session.row_of(e2.exchange_id), Some(1));
    assert_eq!(session.row_of(e1.exchange_id), Some(2));

    // Complete the live exchange with a 201 response and body, then refresh again.
    let resp = project
        .begin_response(
            active.exchange_id,
            &NewResponse {
                status_code: 201,
                reason_phrase: Some("Created".to_string()),
                protocol_version: "HTTP/1.1".to_string(),
                headers: vec![HeaderField::text(
                    "Content-Type",
                    "application/octet-stream",
                )],
                fidelity: HeaderFidelity::ParsedFields,
                recorded_at_ms: 105,
                body: Some(NewBody::new(BodyCaptureLayer::PostTransferPreContentDecode)),
            },
        )
        .unwrap();
    project
        .append_body_bytes(resp.body_id.unwrap(), b"live-bytes")
        .unwrap();
    project
        .finish_message(resp.revision_id, &FinishMessage::complete())
        .unwrap();
    project
        .finish_exchange(
            active.exchange_id,
            &FinishExchange::complete(Some(110), Some(10)),
        )
        .unwrap();

    let refresh2 = session.live_refresh_request(&[active.exchange_id]).unwrap();
    let res2 = refresh2.run(&reader);
    let (acc2, out2) = session.accept_live_refresh(refresh2, res2);
    assert_eq!(acc2, Accepted::Applied);
    assert_eq!(out2.prepended, 0);
    assert_eq!(session.row(0).unwrap().status_code, Some(201));
    assert_eq!(session.row(0).unwrap().state, ExchangeState::Complete);
    assert_eq!(session.selected(), Some(e2.exchange_id));
    assert_eq!(session.selected_row(), Some(1));

    // Live history refresh must never touch body_chunks.
    assert_eq!(
        probe.counts().2,
        0,
        "live refresh prepared no body_chunks statement"
    );
    assert_eq!(reader.read_stats().body_chunk_rows, 0);
    assert_eq!(reader.read_stats().body_range_reads, 0);
}

#[test]
fn filtered_history_pages_and_live_arrivals_do_not_read_bodies() {
    let dir = TempDir::new("filtered-history");
    let path = dir.0.join("history.wbproj");
    let mut project = Project::create(&path).unwrap();
    let first = store_exchange(&mut project, "/first", Some(b"first"), None);
    store_exchange(&mut project, "/no-status", None, None);
    let second = store_exchange(&mut project, "/second", Some(b"second"), None);
    let mut reader = project.open_reader().unwrap();
    let probe = ReadProbe::attach(&mut reader);
    probe.deny_body_chunks(true);
    let filter =
        HistoryFilter::parse("method = POST AND host = PROBE.test and status=200").unwrap();
    let mut browse = BrowseSession::with_filter(1, project.info().id.clone(), 1, filter);
    let page = browse.next_page_request().unwrap();
    let rows = page.run(&reader);
    assert_eq!(browse.accept_page(page, rows), Accepted::Applied);
    assert_eq!(browse.row(0).unwrap().id, second.exchange_id);
    let _ = browse.select(Some(second.exchange_id));
    let third = store_exchange(&mut project, "/third", Some(b"third"), None);
    store_exchange(&mut project, "/still-no-status", None, None);
    page_all(&mut browse, &reader, |_| {});
    assert_eq!(browse.row_count(), 2);
    assert_eq!(browse.row(1).unwrap().id, first.exchange_id);

    let refresh = browse.live_refresh_request(&[]).unwrap();
    let rows = refresh.run(&reader);
    assert_eq!(browse.accept_live_refresh(refresh, rows).1.prepended, 1);
    assert_eq!(browse.row(0).unwrap().id, third.exchange_id);
    assert_eq!(browse.selected(), Some(second.exchange_id));
    assert_eq!(browse.selected_row(), Some(1));
    assert_eq!(probe.counts().1, 0);
    assert_eq!(probe.counts().2, 0);
    assert_eq!(reader.read_stats().body_range_reads, 0);
}

#[test]
fn filtered_history_queries_seek_field_indexes() {
    use rusqlite::types::Value;
    let dir = TempDir::new("filter-plans");
    let project = Project::create(dir.0.join("history.wbproj")).unwrap();
    let mut reader = project.open_reader().unwrap();
    for (text, expected, terms) in [
        (
            "method=POST",
            Some("idx_exchanges_method_seq"),
            vec![Value::Text("POST".into())],
        ),
        (
            "host=probe.test",
            Some("idx_exchanges_host_seq"),
            vec![Value::Text("probe.test".into())],
        ),
        (
            "status=200",
            Some("idx_exchanges_status_seq"),
            vec![Value::Integer(200), Value::Integer(80)],
        ),
        (
            "method=POST and host=probe.test and status=200",
            None,
            vec![
                Value::Text("POST".into()),
                Value::Text("probe.test".into()),
                Value::Integer(200),
                Value::Integer(80),
            ],
        ),
    ] {
        let filter = HistoryFilter::parse(text).unwrap();
        for cursor in [false, true] {
            let sql = format!(
                "EXPLAIN QUERY PLAN {}",
                history_query(
                    ListOrder::Descending,
                    cursor,
                    &filter,
                    filter.status.is_some()
                )
            );
            let mut stmt = reader.connection_mut().prepare(&sql).unwrap();
            let mut values = vec![Value::Integer(25)];
            if cursor {
                values.push(Value::Integer(1000));
            }
            values.extend(terms.iter().cloned());
            let plan: Vec<String> = stmt
                .query_map(rusqlite::params_from_iter(values), |row| row.get(3))
                .unwrap()
                .map(Result::unwrap)
                .collect();
            assert!(
                plan.iter().any(
                    |step| step.starts_with("SEARCH e USING INDEX idx_exchanges_")
                        && expected.is_none_or(|index| step.contains(index))
                        && (!cursor || step.contains("seq<?"))
                ),
                "{plan:?}"
            );
            assert!(
                !plan.iter().any(|step| step.contains("TEMP B-TREE")),
                "{plan:?}"
            );
        }
    }
}

#[test]
fn status_membership_stays_pinned_until_live_requery() {
    let dir = TempDir::new("late-status");
    let mut project = Project::create(dir.0.join("history.wbproj")).unwrap();
    let oldest = store_exchange(&mut project, "/oldest", Some(b"old"), None);
    let pending = project
        .begin_exchange(&NewRequest {
            connection_id: None,
            stream_id: None,
            method: "POST".into(),
            authority: "Probe.TEST:8443".into(),
            path: "/pending".into(),
            protocol_version: "HTTP/1.1".into(),
            headers: Vec::new(),
            fidelity: HeaderFidelity::ParsedFields,
            started_at_ms: 1,
            body: None,
        })
        .unwrap();
    let newest = store_exchange(&mut project, "/newest", Some(b"new"), None);
    let mut reader = project.open_reader().unwrap();
    let probe = ReadProbe::attach(&mut reader);
    probe.deny_body_chunks(true);
    let filter = HistoryFilter::parse("host=probe.test and status=200").unwrap();
    let mut browse = BrowseSession::with_filter(1, project.info().id.clone(), 1, filter.clone());
    let first_page = browse.next_page_request().unwrap();
    let rows = first_page.run(&reader);
    browse.accept_page(first_page, rows);
    assert_eq!(browse.row(0).unwrap().id, newest.exchange_id);

    project
        .begin_response(
            pending.exchange_id,
            &NewResponse {
                status_code: 200,
                reason_phrase: None,
                protocol_version: "HTTP/1.1".into(),
                headers: Vec::new(),
                fidelity: HeaderFidelity::ParsedFields,
                recorded_at_ms: 2,
                body: None,
            },
        )
        .unwrap();

    page_all(&mut browse, &reader, |_| {});
    assert_eq!(browse.row_count(), 2);
    assert_eq!(browse.row(1).unwrap().id, oldest.exchange_id);
    let refresh = browse.live_refresh_request(&[]).unwrap();
    let changes = refresh.run(&reader);
    assert!(browse.accept_live_refresh(refresh, changes).1.requery);

    let mut fresh = BrowseSession::with_filter(2, project.info().id.clone(), 1, filter);
    page_all(&mut fresh, &reader, |_| {});
    assert_eq!(fresh.row_count(), 3);
    assert_eq!(fresh.row(1).unwrap().id, pending.exchange_id);
    assert_eq!(probe.counts().2, 0);
}

/// A membership requery rereads pages but keeps the selection, its loaded
/// detail and body window, and detail reads already in flight. Pages and
/// live refreshes requested before the requery are discarded.
#[test]
fn requery_keeps_selection_detail_and_body_window() {
    let dir = TempDir::new("requery-keeps-selection");
    let mut project = Project::create(dir.0.join("history.wbproj")).unwrap();
    let oldest = store_exchange(&mut project, "/oldest", Some(b"old"), None);
    let pending = project
        .begin_exchange(&NewRequest {
            connection_id: None,
            stream_id: None,
            method: "POST".into(),
            authority: "probe.test".into(),
            path: "/pending".into(),
            protocol_version: "HTTP/1.1".into(),
            headers: Vec::new(),
            fidelity: HeaderFidelity::ParsedFields,
            started_at_ms: 1,
            body: None,
        })
        .unwrap();
    let newest = store_exchange(&mut project, "/newest", Some(b"new"), None);
    let reader = project.open_reader().unwrap();
    let filter = HistoryFilter::parse("host=probe.test and status=200").unwrap();
    let mut browse = BrowseSession::with_filter(1, project.info().id.clone(), 1, filter);
    page_all(&mut browse, &reader, |_| {});
    assert_eq!(browse.row_count(), 2);

    // Select the older match and load its detail and body window.
    let detail = browse.select(Some(oldest.exchange_id)).unwrap();
    let result = detail.run(&reader);
    let (_, window) = browse.accept_detail(detail, result);
    let window = window.unwrap();
    let result = window.run(&reader);
    assert_eq!(browse.accept_window(window, result), Accepted::Applied);
    let shown = |browse: &BrowseSession| match browse.detail() {
        DetailPane::Loaded(loaded) => match &loaded.body {
            BodyPane::Ready(window) => Some((loaded.detail.summary.id, window.offset)),
            _ => None,
        },
        _ => None,
    };
    assert_eq!(shown(&browse), Some((oldest.exchange_id, 0)));

    // A late response makes the pending exchange match.
    project
        .begin_response(
            pending.exchange_id,
            &NewResponse {
                status_code: 200,
                reason_phrase: None,
                protocol_version: "HTTP/1.1".into(),
                headers: Vec::new(),
                fidelity: HeaderFidelity::ParsedFields,
                recorded_at_ms: 2,
                body: None,
            },
        )
        .unwrap();
    let stale_live = browse.live_refresh_request(&[]).unwrap();
    let refresh_detail = browse.refresh_selected_detail().unwrap();
    let session = browse.session();

    browse.requery(None);
    assert_eq!(browse.page_epoch(), 1);
    assert_eq!(browse.session(), session);
    assert_eq!(browse.selected(), Some(oldest.exchange_id));
    assert_eq!(
        browse.selected_row(),
        None,
        "its row is found again by paging"
    );
    assert_eq!(shown(&browse), Some((oldest.exchange_id, 0)));
    let changes = stale_live.run(&reader);
    assert_eq!(
        browse.accept_live_refresh(stale_live, changes).0,
        Accepted::Stale
    );
    // The detail read issued before the requery is still current.
    let result = refresh_detail.run(&reader);
    assert_eq!(
        browse.accept_detail(refresh_detail, result).0,
        Accepted::Applied
    );
    assert_eq!(shown(&browse), Some((oldest.exchange_id, 0)));

    // A page requested before the requery is discarded; new pages include the
    // late match and locate the selection.
    let mut before = BrowseSession::with_filter(
        session,
        project.info().id.clone(),
        1,
        HistoryFilter::parse("host=probe.test and status=200").unwrap(),
    );
    let old_page = before.next_page_request().unwrap();
    let result = old_page.run(&reader);
    assert_eq!(browse.accept_page(old_page, result), Accepted::Stale);
    page_all(&mut browse, &reader, |_| {});
    let ids: Vec<_> = (0..browse.row_count())
        .map(|row| browse.row(row).unwrap().id)
        .collect();
    assert_eq!(
        ids,
        vec![newest.exchange_id, pending.exchange_id, oldest.exchange_id]
    );
    assert_eq!(browse.selected_row(), Some(2));
    assert_eq!(shown(&browse), Some((oldest.exchange_id, 0)));
}

/// A requery anchor deeper than the resident page limit is found before the
/// page holding it is evicted, keeps its pages resident, and stops paging
/// there instead of reading to the end of the history.
#[test]
fn requery_finds_an_anchor_beyond_the_resident_page_limit() {
    let dir = TempDir::new("requery-deep-anchor");
    let mut project = Project::create(dir.0.join("history.wbproj")).unwrap();
    let ids: Vec<_> = (0..24)
        .map(|n| {
            store_exchange(&mut project, &format!("/row/{n}"), Some(b"body"), None).exchange_id
        })
        .collect();
    let reader = project.open_reader().unwrap();
    let filter = HistoryFilter::parse("status=200").unwrap();
    // Two rows per page and at most two resident pages.
    let mut browse = BrowseSession::with_residency(1, project.info().id.clone(), 2, 2);
    browse.filter = filter;
    page_all(&mut browse, &reader, |_| {});
    assert_eq!(browse.row_count(), 24);
    // Newest first: row 17 is page 8, far beyond the two resident pages.
    let anchor = ids[24 - 1 - 17];
    assert_eq!(browse.row_of(anchor), None, "the anchor's page was evicted");

    browse.requery(Some(anchor));
    assert!(browse.anchor_pending());
    let mut pages = 0;
    let row = loop {
        let request = browse
            .next_page_request()
            .expect("the anchor is found first");
        let result = request.run(&reader);
        assert_eq!(browse.accept_page(request, result), Accepted::Applied);
        pages += 1;
        if let Some(row) = browse.take_anchor_row() {
            break row;
        }
    };
    assert_eq!(row, 17);
    assert_eq!(pages, 9, "paging stops at the anchor's page");
    assert!(!browse.anchor_pending());
    assert!(!browse.exhausted());
    assert_eq!(
        browse.row_of(anchor),
        Some(17),
        "the anchor's page stays resident"
    );
    assert_eq!(browse.take_anchor_row(), None, "reported once");
}

#[test]
fn opening_existing_project_installs_host_index_without_format_change() {
    let dir = TempDir::new("existing-host-index");
    let path = dir.0.join("history.wbproj");
    let mut project = Project::create(&path).unwrap();
    let existing = store_exchange(&mut project, "/stored", None, None);
    let format = project.info().format_version;
    project.close().unwrap();
    let raw = rusqlite::Connection::open(&path).unwrap();
    raw.execute_batch("DROP INDEX idx_exchanges_host_seq")
        .unwrap();
    drop(raw);

    let project = Project::open(&path).unwrap();
    assert_eq!(project.info().format_version, format);
    let mut reader = project.open_reader().unwrap();
    let index_exists: bool = reader
        .connection_mut()
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE name = 'idx_exchanges_host_seq')",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert!(index_exists);
    let filter = HistoryFilter::parse("host=PROBE.TEST").unwrap();
    let mut browse = BrowseSession::with_filter(1, project.info().id.clone(), 25, filter);
    page_all(&mut browse, &reader, |_| {});
    assert_eq!(browse.row(0).unwrap().id, existing.exchange_id);
}

fn begin_connect(project: &mut Project, authority: &str) -> StartedExchange {
    let started = project
        .begin_exchange(&NewRequest {
            connection_id: None,
            stream_id: None,
            method: "CONNECT".to_string(),
            authority: authority.to_string(),
            path: String::new(),
            protocol_version: "HTTP/1.1".to_string(),
            headers: Vec::new(),
            fidelity: HeaderFidelity::ParsedFields,
            started_at_ms: 1,
            body: None,
        })
        .unwrap();
    project
        .finish_message(started.request_revision_id, &FinishMessage::complete())
        .unwrap();
    started
}

fn select_and_load(session: &mut BrowseSession, reader: &ProjectReader, id: ExchangeId) -> String {
    let request = session.select(Some(id)).unwrap();
    let detail = request.run(reader);
    let (accepted, window) = session.accept_detail(request, detail);
    assert_eq!(accepted, Accepted::Applied);
    assert!(window.is_none(), "a tunnel has no body range to read");
    absent_note(session)
}

fn absent_note(session: &BrowseSession) -> String {
    match session.detail() {
        DetailPane::Loaded(d) => match &d.body {
            BodyPane::Absent(note) => note.clone(),
            other => panic!("expected an absent body pane, got {other:?}"),
        },
        other => panic!("expected loaded detail, got {other:?}"),
    }
}

/// A CONNECT that never opened is not described as an opened tunnel, and its
/// note never echoes the stored target or the raw connect error. A selected
/// open tunnel that settles refreshes its outcome and byte counts in place,
/// without a body range read or reselection.
#[test]
fn tunnel_notes_distinguish_unopened_and_refresh_when_a_selected_tunnel_settles() {
    const TARGET: &str = "m32-unopened-target.test:443";
    let dir = TempDir::new("tunnel-note");
    let mut project = Project::create(dir.0.join("tunnel.wbproj")).unwrap();

    let failed = begin_connect(&mut project, TARGET);
    project
        .finish_exchange(
            failed.exchange_id,
            &FinishExchange {
                outcome: crate::TerminalOutcome::Failed,
                ended_at_ms: Some(2),
                duration_ms: Some(1),
                error_category: Some(crate::ErrorCategory::UpstreamConnectFailed),
                reason: Some(format!(
                    "could not open tunnel to {TARGET}: m32-raw-os-error-text"
                )),
            },
        )
        .unwrap();

    let open = begin_connect(&mut project, "127.0.0.1:443");
    let resp = project
        .begin_response(
            open.exchange_id,
            &NewResponse {
                status_code: 200,
                reason_phrase: Some("Connection Established".to_string()),
                protocol_version: "HTTP/1.1".to_string(),
                headers: Vec::new(),
                fidelity: HeaderFidelity::ParsedFields,
                recorded_at_ms: 2,
                body: None,
            },
        )
        .unwrap();

    let reader = project.open_reader().unwrap();
    let filter = HistoryFilter::parse("method=CONNECT and host=127.0.0.1 and status=200").unwrap();
    let mut filtered = BrowseSession::with_filter(4, project.info().id.clone(), 20, filter);
    page_all(&mut filtered, &reader, |_| {});
    assert_eq!(filtered.row_count(), 1);
    assert_eq!(filtered.row(0).unwrap().id, open.exchange_id);

    let mut session = BrowseSession::new(3, project.info().id.clone(), 20);
    let page = session.next_page_request().unwrap();
    let page_res = page.run(&reader);
    assert_eq!(session.accept_page(page, page_res), Accepted::Applied);

    let note = select_and_load(&mut session, &reader, failed.exchange_id);
    assert_eq!(
        note,
        "Opaque tunnel not opened: the CONNECT ended as failed; no bytes were relayed."
    );
    assert!(!note.contains("m32-unopened-target") && !note.contains("m32-raw-os-error"));
    assert!(!note.contains("pass through"), "{note}");

    let note = select_and_load(&mut session, &reader, open.exchange_id);
    assert!(note.ends_with(" Tunnel open."), "{note}");
    let generation = session.generation;

    // The selected tunnel settles; the refresh updates the note in place.
    project
        .finish_message(resp.revision_id, &FinishMessage::complete())
        .unwrap();
    project
        .finish_exchange(
            open.exchange_id,
            &FinishExchange {
                reason: Some(
                    "opaque tunnel closed: 12 bytes client->origin, 34 bytes origin->client; tunneled content was not captured"
                        .to_string(),
                ),
                ..FinishExchange::complete(Some(5), Some(4))
            },
        )
        .unwrap();
    let refresh = session.refresh_selected_detail().unwrap();
    let detail = refresh.run(&reader);
    let (accepted, window) = session.accept_detail(refresh, detail);
    assert_eq!(accepted, Accepted::Applied);
    assert!(window.is_none());
    assert_eq!(session.generation, generation, "no reselection");
    assert_eq!(session.selected(), Some(open.exchange_id));
    assert_eq!(
        absent_note(&session),
        "Opaque tunnel: tunneled bytes pass through without being captured; only connection metadata is stored. Tunnel complete: 12 bytes client->origin, 34 bytes origin->client."
    );
    assert_eq!(reader.read_stats().body_range_reads, 0);
    assert_eq!(reader.read_stats().body_chunk_rows, 0);
}

#[test]
fn message_search_bounds_reads_and_the_committed_prefix() {
    use crate::body_search::{BodySearchHit, BodySearchQuery};
    use std::sync::atomic::AtomicBool;

    let dir = TempDir::new("message-search");
    let mut project = Project::create(dir.0.join("message.wbproj")).unwrap();
    let split = BODY_WINDOW_LEN;
    let mut body = vec![b'_'; split * 2 + 100];
    body[split - 2..split + 2].copy_from_slice(b"edge");
    let text_offset = split + 158;
    let text = "café";
    body[text_offset..text_offset + text.len()].copy_from_slice(text.as_bytes());
    let exchange = store_exchange(&mut project, "/search", None, Some(&body));
    let body_id = exchange.request_body_id.unwrap();
    let reader = project.open_reader().unwrap();
    let committed = body.len() as u64;
    let cancel = AtomicBool::new(false);
    let hex = BodySearchQuery::Hex(b"edge".to_vec());

    let found = hex
        .search(&reader, body_id, committed, None, &cancel)
        .unwrap()
        .unwrap();
    assert_eq!(
        found.hit,
        Some(BodySearchHit::Hex((split - 2) as u64..(split + 2) as u64))
    );
    assert_eq!(found.searched, 0..(2 * split) as u64);
    assert_eq!(reader.read_stats().body_range_reads, 2);
    assert!(
        hex.search(&reader, body_id, split as u64, None, &cancel)
            .unwrap()
            .unwrap()
            .hit
            .is_none()
    );

    let text_found = BodySearchQuery::Text(text.into())
        .search(&reader, body_id, committed, None, &cancel)
        .unwrap()
        .unwrap();
    assert_eq!(
        text_found.hit,
        Some(BodySearchHit::Text {
            window: split as u64,
            rows: 0..2
        })
    );
    let reads = reader.read_stats().body_range_reads;
    cancel.store(true, Ordering::Relaxed);
    assert!(
        hex.search(&reader, body_id, committed, None, &cancel)
            .unwrap()
            .is_none()
    );
    assert_eq!(reader.read_stats().body_range_reads, reads);
    assert_eq!(reader.read_stats().summary_queries, 0);
}

// --- bounded live history (M4.3) -------------------------------------------

/// Runs live refreshes until no more arrivals are pending, as the desktop
/// does while `has_more` is set, and returns the combined outcome.
fn live_refresh(
    session: &mut BrowseSession,
    reader: &ProjectReader,
    updated: &[ExchangeId],
) -> LiveRefreshOutcome {
    let mut total = LiveRefreshOutcome::default();
    let mut updated = updated;
    loop {
        let request = session.live_refresh_request(updated).unwrap();
        updated = &[];
        let result = request.run(reader);
        let (accepted, outcome) = session.accept_live_refresh(request, result);
        assert_eq!(accepted, Accepted::Applied);
        total.prepended += outcome.prepended;
        total.updated_selected |= outcome.updated_selected;
        total.requery |= outcome.requery;
        if !outcome.has_more || outcome.requery {
            return total;
        }
    }
}

/// Scrolls the whole history from the top, refilling evicted pages, and
/// returns every row's sequence in display order.
fn scroll_all(session: &mut BrowseSession, reader: &ProjectReader, height: usize) -> Vec<i64> {
    let mut seqs = Vec::new();
    let mut top = 0;
    loop {
        for request in session.show_rows(top..top + height) {
            let result = request.run(reader);
            assert_eq!(session.accept_page(request, result), Accepted::Applied);
        }
        assert!(session.page_error().is_none(), "{:?}", session.page_error());
        let end = (top + height).min(session.row_count());
        for row in top..end {
            let summary = session
                .row(row)
                .unwrap_or_else(|| panic!("row {row} not resident after show_rows"));
            seqs.push(summary.seq);
        }
        top = end;
        if end == session.row_count() && session.exhausted() && !session.page_loading() {
            break;
        }
    }
    seqs
}

/// Sustained capture: hundreds of arrivals across many page boundaries keep
/// the live arrivals below one page and the held summaries bounded, while
/// every stored row stays reachable by paging, in order and exactly once,
/// the selection keeps its exchange and row, and no body chunk is read.
#[test]
fn sustained_live_arrivals_fold_into_pages_and_stay_bounded() {
    let dir = TempDir::new("live-bound");
    let mut project = Project::create(dir.0.join("live.wbproj")).unwrap();
    let options = StoreOptions {
        seed: DEFAULT_SEED,
        rows: 25,
        large_bodies: false,
        leave_last_active: false,
    };
    fixture::store_history(&mut project, &options).unwrap();
    let mut reader = project.open_reader().unwrap();
    let probe = ReadProbe::attach(&mut reader);
    probe.deny_body_chunks(true);
    const PAGE: usize = 10;
    const RESIDENT: usize = 3;
    let mut session = BrowseSession::with_residency(31, project.info().id.clone(), PAGE, RESIDENT);
    page_all(&mut session, &reader, |_| {});
    for request in session.show_rows(0..12) {
        let result = request.run(&reader);
        session.accept_page(request, result);
    }
    let selected_req = session.select_row(4).unwrap();
    let selected = selected_req.exchange_id;
    let result = selected_req.run(&reader);
    assert_eq!(
        session.accept_detail(selected_req, result).0,
        Accepted::Applied
    );
    let selected_seq = session.row(4).unwrap().seq;

    let mut stored = 25usize;
    let mut max_live = 0;
    let mut max_resident_rows = 0;
    let mut max_resident_pages = 0;
    for batch in 0..71 {
        // 7 arrivals per refresh, so page boundaries fall inside batches.
        for i in 0..7 {
            store_exchange(
                &mut project,
                &format!("/live/{batch}/{i}"),
                Some(b"r"),
                None,
            );
            stored += 1;
        }
        let outcome = live_refresh(&mut session, &reader, &[]);
        assert_eq!(outcome.prepended, 7);
        // The table shows the top rows while traffic arrives.
        for request in session.show_rows(0..12) {
            let result = request.run(&reader);
            session.accept_page(request, result);
        }
        max_live = max_live.max(session.live_rows());
        max_resident_rows = max_resident_rows.max(session.resident_rows());
        max_resident_pages = max_resident_pages.max(session.resident_pages());
        assert_eq!(session.row_count(), stored);
        // The selected exchange keeps its identity and moves down by the arrivals.
        assert_eq!(session.selected(), Some(selected));
        let row = session.selected_row().unwrap();
        assert_eq!(row, 4 + stored - 25);
        if let Some(summary) = session.row(row) {
            assert_eq!(summary.id, selected);
        }
        assert_eq!(session.row(0).unwrap().seq, stored as i64);
    }
    assert_eq!(stored, 522);
    assert!(max_live < PAGE, "live arrivals peaked at {max_live}");
    assert!(
        max_resident_pages <= RESIDENT,
        "resident pages peaked at {max_resident_pages}"
    );
    assert!(
        max_resident_rows < PAGE + RESIDENT * PAGE,
        "held summaries peaked at {max_resident_rows}"
    );
    assert!(
        session.pages_loaded() >= 50,
        "{} pages",
        session.pages_loaded()
    );
    assert_eq!(
        session.high_water(),
        Some((stored - session.live_rows()) as i64)
    );

    // Every stored row is reachable, newest first, exactly once.
    let seqs = scroll_all(&mut session, &reader, 9);
    let expected: Vec<i64> = (1..=stored as i64).rev().collect();
    assert_eq!(seqs, expected);
    let selected_row = session.selected_row().unwrap();
    for request in session.show_rows(selected_row..selected_row + 1) {
        let result = request.run(&reader);
        session.accept_page(request, result);
    }
    assert_eq!(session.row(selected_row).unwrap().id, selected);
    assert_eq!(session.row(selected_row).unwrap().seq, selected_seq);
    assert_eq!(session.row_of(selected), Some(selected_row));
    assert!(session.resident_pages() <= RESIDENT);
    assert_eq!(probe.counts().2, 0, "no body_chunks statement");
    assert_eq!(reader.read_stats().body_chunk_rows, 0);
}

/// An unfinished exchange folded into a page is still refreshed when it
/// completes, even if its update notification was collapsed, while its page
/// is resident; once evicted, a refill reads its current state.
#[test]
fn folded_unfinished_rows_keep_live_updates() {
    let dir = TempDir::new("live-fold-active");
    let mut project = Project::create(dir.0.join("live.wbproj")).unwrap();
    store_exchange(&mut project, "/seed", Some(b"s"), None);
    let mut reader = project.open_reader().unwrap();
    let probe = ReadProbe::attach(&mut reader);
    probe.deny_body_chunks(true);
    let mut session = BrowseSession::with_residency(32, project.info().id.clone(), 4, 2);
    let first = session.next_page_request().unwrap();
    let result = first.run(&reader);
    session.accept_page(first, result);
    session.show_rows(0..3);

    let active = begin_connect(&mut project, "active.test:443");
    for i in 0..6 {
        store_exchange(&mut project, &format!("/after/{i}"), Some(b"a"), None);
    }
    live_refresh(&mut session, &reader, &[]);
    // 7 arrivals with 4-row pages: one page folded, holding the active row.
    assert_eq!(session.live_rows(), 3);
    assert_eq!(session.high_water(), Some(5));
    let row = session.row_of(active.exchange_id).unwrap();
    assert_eq!(row, 6);
    assert_eq!(session.row(row).unwrap().state, ExchangeState::Active);

    project
        .finish_exchange(
            active.exchange_id,
            &FinishExchange::complete(Some(9), Some(8)),
        )
        .unwrap();
    // No update notification: the resident-row scan still asks for it.
    let request = session.live_refresh_request(&[]).unwrap();
    assert!(request.refresh_ids.contains(&active.exchange_id));
    let result = request.run(&reader);
    session.accept_live_refresh(request, result);
    assert_eq!(session.row(row).unwrap().state, ExchangeState::Complete);

    // An unfinished row whose page is evicted reads its current state on refill.
    let late = begin_connect(&mut project, "late.test:443");
    for i in 0..12 {
        store_exchange(&mut project, &format!("/more/{i}"), Some(b"m"), None);
    }
    live_refresh(&mut session, &reader, &[]);
    project
        .finish_exchange(
            late.exchange_id,
            &FinishExchange::complete(Some(9), Some(8)),
        )
        .unwrap();
    let seqs = scroll_all(&mut session, &reader, 3);
    assert_eq!(seqs.len(), session.row_count());
    assert_eq!(seqs, (1..=21).rev().collect::<Vec<i64>>());
    let late_row = 21 - 9; // sequence 9 counted from the newest row
    for request in session.show_rows(late_row..late_row + 1) {
        let result = request.run(&reader);
        session.accept_page(request, result);
    }
    let late_summary = session.row(late_row).unwrap();
    assert_eq!(late_summary.id, late.exchange_id);
    assert_eq!(late_summary.state, ExchangeState::Complete);
    assert_eq!(probe.counts().2, 0);
}

/// A fold waits while a page read is in flight, so the read's page number
/// stays valid; the fold then runs when that page is accepted.
#[test]
fn folding_waits_for_pending_page_reads() {
    let dir = TempDir::new("live-fold-defer");
    let mut project = Project::create(dir.0.join("live.wbproj")).unwrap();
    for i in 0..12 {
        store_exchange(&mut project, &format!("/base/{i}"), Some(b"b"), None);
    }
    let reader = project.open_reader().unwrap();
    let mut session = BrowseSession::with_residency(33, project.info().id.clone(), 4, 2);
    let seqs = scroll_all(&mut session, &reader, 4);
    assert_eq!(seqs.len(), 12);
    // The top page was evicted while scrolling; show it again and keep the read pending.
    let pending = session.show_rows(0..4);
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].page, 0);

    for i in 0..9 {
        store_exchange(&mut project, &format!("/new/{i}"), Some(b"n"), None);
    }
    live_refresh(&mut session, &reader, &[]);
    assert_eq!(
        session.live_rows(),
        9,
        "fold deferred while page 0 is being read"
    );
    assert_eq!(session.high_water(), Some(12));

    let request = pending.into_iter().next().unwrap();
    let result = request.run(&reader);
    assert_eq!(session.accept_page(request, result), Accepted::Applied);
    assert!(session.page_error().is_none(), "{:?}", session.page_error());
    assert_eq!(session.live_rows(), 1);
    assert_eq!(session.high_water(), Some(20));
    let seqs = scroll_all(&mut session, &reader, 5);
    assert_eq!(seqs, (1..=21).rev().collect::<Vec<i64>>());
}

/// Folding keeps a filtered session's membership: only matching arrivals
/// are held and paged, folded pages refill with the same rows, and a late
/// status match behind the live cursor still requests a requery.
#[test]
fn filtered_folds_keep_membership_and_requery() {
    let dir = TempDir::new("live-fold-filter");
    let mut project = Project::create(dir.0.join("live.wbproj")).unwrap();
    store_exchange(&mut project, "/seed", Some(b"s"), None);
    let mut reader = project.open_reader().unwrap();
    let probe = ReadProbe::attach(&mut reader);
    probe.deny_body_chunks(true);
    let filter = HistoryFilter::parse("host=probe.test and status=200").unwrap();
    let mut session = BrowseSession::with_filter(34, project.info().id.clone(), 3, filter);
    let first = session.next_page_request().unwrap();
    let result = first.run(&reader);
    session.accept_page(first, result);

    let mut matching = vec![1i64];
    let mut seq = 1i64;
    for i in 0..20 {
        // A non-matching exchange between matching ones.
        begin_connect(&mut project, "other.test:443");
        seq += 1;
        store_exchange(&mut project, &format!("/m/{i}"), Some(b"m"), None);
        seq += 1;
        matching.push(seq);
        live_refresh(&mut session, &reader, &[]);
        assert!(session.live_rows() < 3);
    }
    matching.reverse();
    let seqs = scroll_all(&mut session, &reader, 2);
    assert_eq!(seqs, matching);

    // A pending exchange behind the live cursor that later gets a 200
    // response joins the query: the session asks for a requery.
    let pending = project
        .begin_exchange(&NewRequest {
            connection_id: None,
            stream_id: None,
            method: "GET".into(),
            authority: "probe.test".into(),
            path: "/pending".into(),
            protocol_version: "HTTP/1.1".into(),
            headers: Vec::new(),
            fidelity: HeaderFidelity::ParsedFields,
            started_at_ms: 1,
            body: None,
        })
        .unwrap();
    for i in 0..4 {
        store_exchange(&mut project, &format!("/after/{i}"), Some(b"a"), None);
    }
    let outcome = live_refresh(&mut session, &reader, &[]);
    assert!(!outcome.requery);
    project
        .begin_response(
            pending.exchange_id,
            &NewResponse {
                status_code: 200,
                reason_phrase: None,
                protocol_version: "HTTP/1.1".into(),
                headers: Vec::new(),
                fidelity: HeaderFidelity::ParsedFields,
                recorded_at_ms: 2,
                body: None,
            },
        )
        .unwrap();
    let outcome = live_refresh(&mut session, &reader, &[]);
    assert!(outcome.requery);
    assert_eq!(probe.counts().2, 0);
}
