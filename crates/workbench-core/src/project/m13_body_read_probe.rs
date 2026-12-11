//! Independent M1.3 acceptance probe for SQL-level `body_chunks` isolation,
//! multi-page cursor pagination under concurrent WAL insertion, and query-plan
//! measurement on the real merged `workbench-core` path (`Project`,
//! `ProjectReader`, and `WorkbenchCore`).
//!
//! Scope boundary: this module verifies SQL-level table/column access on the
//! actual querying SQLite connections via `sqlite3_set_authorizer` (using
//! `rusqlite`'s dev-only `hooks` feature). It does **not** test desktop UI
//! behavior (virtualized scrolling, cancellation, or whether a UI layer avoids
//! calling `read_body_range` per visible row).

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use std::{env, fs, process, thread};

use rusqlite::hooks::{AuthAction, AuthContext, Authorization};
use rusqlite::{Connection, ErrorCode};

use crate::fixture::{self, DEFAULT_SEED};
use crate::{
    BodyCaptureLayer, BodyCompleteness, BodyId, ExchangeId, FinishExchange, FinishMessage,
    HeaderFidelity, HeaderField, ListOrder, NewBody, NewRequest, NewResponse, Project,
    ProjectError, ProjectReader, TerminalOutcome, WorkbenchCore,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = env::temp_dir().join(format!(
            "wb-m13-probe-{tag}-{}-{}",
            process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Enforcement policy for the SQLite authorizer attached to a querying connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum BodyChunkPolicy {
    /// Reject any SQL statement that references any column of `body_chunks`.
    DenyAnyBodyChunkColumn,
    /// Reject SQL statements that reference `body_chunks.data`, while allowing
    /// non-payload index metadata columns (`body_id`, `offset`, `end_offset`).
    DenyBodyChunkDataOnly,
    /// Allow all SQL reads while recording every table and column access.
    AllowAndAudit,
}

#[derive(Clone, Debug, Default)]
struct AuthLog {
    policy: Option<BodyChunkPolicy>,
    total_reads: usize,
    reads_by_table: BTreeMap<String, usize>,
    body_chunk_columns: Vec<String>,
    denied_attempts: Vec<(String, String)>,
}

impl AuthLog {
    fn count(&self, table: &str) -> usize {
        self.reads_by_table.get(table).copied().unwrap_or(0)
    }

    fn body_chunk_data_reads(&self) -> usize {
        self.body_chunk_columns
            .iter()
            .filter(|col| col.as_str() == "data")
            .count()
    }
}

/// Reusable SQLite authorizer guard attached directly to a querying connection
/// (`ProjectReader.conn` or `Project.conn`).
///
/// Important SQLite detail: `sqlite3_set_authorizer` fires during statement
/// compilation (`sqlite3_prepare_v2`), not execution. `workbench-core` builds
/// `rusqlite` with `default-features = false` (no statement cache) and prepares
/// statements fresh per call. Any future prepared-statement cache would require
/// installing the authorizer before first preparation or pairing with an
/// execution-time hook.
#[derive(Clone)]
struct BodyReadGuard {
    state: Arc<Mutex<AuthLog>>,
}

impl BodyReadGuard {
    fn attach_to_conn(conn: &mut Connection, policy: BodyChunkPolicy) -> Self {
        let state = Arc::new(Mutex::new(AuthLog {
            policy: Some(policy),
            ..AuthLog::default()
        }));
        let hook_state = Arc::clone(&state);
        conn.authorizer(Some(move |ctx: AuthContext<'_>| {
            if let AuthAction::Read {
                table_name,
                column_name,
            } = ctx.action
            {
                let mut log = hook_state.lock().unwrap();
                log.total_reads += 1;
                *log.reads_by_table
                    .entry(table_name.to_string())
                    .or_insert(0) += 1;
                if table_name == "body_chunks" {
                    log.body_chunk_columns.push(column_name.to_string());
                    let deny = match log.policy.unwrap_or(BodyChunkPolicy::AllowAndAudit) {
                        BodyChunkPolicy::DenyAnyBodyChunkColumn => true,
                        BodyChunkPolicy::DenyBodyChunkDataOnly => column_name == "data",
                        BodyChunkPolicy::AllowAndAudit => false,
                    };
                    if deny {
                        log.denied_attempts
                            .push((table_name.to_string(), column_name.to_string()));
                        return Authorization::Deny;
                    }
                }
            }
            Authorization::Allow
        }))
        .expect("failed to attach SQLite authorizer");
        Self { state }
    }

    fn attach_to_reader(reader: &mut ProjectReader, policy: BodyChunkPolicy) -> Self {
        Self::attach_to_conn(&mut reader.conn, policy)
    }

    fn attach_to_project(project: &mut Project, policy: BodyChunkPolicy) -> Self {
        Self::attach_to_conn(&mut project.conn, policy)
    }

    fn set_policy(&self, policy: BodyChunkPolicy) {
        self.state.lock().unwrap().policy = Some(policy);
    }

    fn reset_counts(&self) {
        let mut log = self.state.lock().unwrap();
        let policy = log.policy;
        *log = AuthLog {
            policy,
            ..AuthLog::default()
        };
    }

    fn snapshot(&self) -> AuthLog {
        self.state.lock().unwrap().clone()
    }
}

fn assert_auth_denied<T: std::fmt::Debug>(result: Result<T, ProjectError>, context: &str) {
    match result {
        Err(ProjectError::Storage { source, .. }) => {
            assert_eq!(
                source.sqlite_error_code(),
                Some(ErrorCode::AuthorizationForStatementDenied),
                "{context}: expected SQLITE_AUTH, got {source}"
            );
        }
        other => panic!("{context}: expected SQLITE_AUTH denial, got {other:?}"),
    }
}

fn record_generated_exchange(
    core: &mut WorkbenchCore,
    idx: u64,
    override_response_body: Option<&[u8]>,
    leave_interrupted: bool,
    omit_response: bool,
) -> (ExchangeId, Option<BodyId>) {
    let s = fixture::summary(DEFAULT_SEED, idx);
    let req = NewRequest {
        connection_id: None,
        stream_id: None,
        method: s.method.to_string(),
        authority: s.host.to_string(),
        path: s.path.clone(),
        protocol_version: "HTTP/1.1".to_string(),
        headers: vec![
            HeaderField::text("Host", s.host),
            HeaderField::text("X-Mixed-Case", format!("req-{idx}")),
            HeaderField::text("X-Dup", "first"),
            HeaderField::text("X-Dup", "second"),
        ],
        fidelity: HeaderFidelity::ParsedFields,
        started_at_ms: s.started_ms as i64,
        body: None,
    };
    let started = core.begin_exchange(&req).unwrap();
    core.finish_message(started.request_revision_id, &FinishMessage::complete())
        .unwrap();

    if omit_response {
        core.finish_exchange(
            started.exchange_id,
            &FinishExchange {
                outcome: TerminalOutcome::Interrupted,
                ended_at_ms: Some(s.started_ms as i64 + 10),
                duration_ms: Some(10),
                error_category: Some(crate::ErrorCategory::UpstreamDisconnected),
                reason: Some("no_response_received".to_string()),
            },
        )
        .unwrap();
        return (started.exchange_id, None);
    }

    let body_bytes: Vec<u8> = match override_response_body {
        Some(bytes) => bytes.to_vec(),
        None => {
            // Deterministic non-empty payload for every response so every row has chunks.
            let mut v = fixture::small_body(DEFAULT_SEED, &s);
            if v.is_empty() {
                v = format!("synthetic-body-{idx}").into_bytes();
            }
            v
        }
    };
    let expected_len = if leave_interrupted {
        Some(body_bytes.len() as u64 + 4096)
    } else {
        Some(body_bytes.len() as u64)
    };
    let status = if s.status == 0 { 200 } else { s.status };
    let resp = core
        .begin_response(
            started.exchange_id,
            &NewResponse {
                status_code: status,
                reason_phrase: Some(fixture::status_text(status).to_string()),
                protocol_version: "HTTP/1.1".to_string(),
                headers: vec![
                    HeaderField::text(
                        "Content-Type",
                        if s.content_type.is_empty() {
                            "application/octet-stream"
                        } else {
                            s.content_type
                        },
                    ),
                    HeaderField::text("Content-Length", expected_len.unwrap().to_string()),
                ],
                fidelity: HeaderFidelity::ParsedFields,
                recorded_at_ms: s.started_ms as i64 + 5,
                body: Some(NewBody {
                    capture_layer: BodyCaptureLayer::SyntheticUnframed,
                    expected_len,
                    chunk_limit: None, // DEFAULT_BODY_CHUNK_SIZE (64 KiB)
                }),
            },
        )
        .unwrap();
    let body_id = resp.body_id.unwrap();
    core.append_body_bytes(body_id, &body_bytes).unwrap();

    if leave_interrupted {
        core.finish_exchange(
            started.exchange_id,
            &FinishExchange {
                outcome: TerminalOutcome::Interrupted,
                ended_at_ms: Some(s.started_ms as i64 + 25),
                duration_ms: Some(25),
                error_category: Some(crate::ErrorCategory::UpstreamDisconnected),
                reason: Some("truncated_mid_stream".to_string()),
            },
        )
        .unwrap();
    } else {
        core.finish_message(resp.revision_id, &FinishMessage::complete())
            .unwrap();
        core.finish_exchange(
            started.exchange_id,
            &FinishExchange::complete(
                Some(s.started_ms as i64 + i64::from(s.duration_ms)),
                Some(u64::from(s.duration_ms)),
            ),
        )
        .unwrap();
    }

    (started.exchange_id, Some(body_id))
}

#[test]
fn authorizer_positive_controls_and_body_isolation() {
    let dir = TempDir::new("auth-controls");
    let path = dir.join("probe.wbproj");

    let mut core = WorkbenchCore::new();
    core.create_project(&path).unwrap();

    // Populate a disposable project containing:
    // - 2 MiB binary body (32 x 64 KiB chunks, NUL runs + 0xFF)
    // - 512 KiB single-line text body (8 x 64 KiB chunks, invalid UTF-8 + NUL)
    // - Interrupted partial body (committed_len < expected_len)
    // - Missing-response exchange
    // - 30 normal exchanges
    let mut binary_payload = vec![0u8; 2 * 1024 * 1024];
    fixture::binary_bytes(DEFAULT_SEED, 0, &mut binary_payload);
    let mut text_payload = vec![0u8; 512 * 1024];
    fixture::text_bytes(DEFAULT_SEED, 0, &mut text_payload);
    let partial_payload = b"PARTIAL\x00\xFFBODY-PREFIX".to_vec();

    let (bin_ex, bin_body) =
        record_generated_exchange(&mut core, 1, Some(&binary_payload), false, false);
    let (txt_ex, txt_body) =
        record_generated_exchange(&mut core, 2, Some(&text_payload), false, false);
    let (partial_ex, partial_body) =
        record_generated_exchange(&mut core, 3, Some(&partial_payload), true, false);
    let (no_resp_ex, no_resp_body) = record_generated_exchange(&mut core, 4, None, false, true);
    assert!(no_resp_body.is_none());
    for i in 5..=34 {
        record_generated_exchange(&mut core, i, None, false, false);
    }

    let bin_body = bin_body.unwrap();
    let txt_body = txt_body.unwrap();
    let partial_body = partial_body.unwrap();

    // 1) Test the separate concurrent WAL ProjectReader connection (ADR 0002).
    let mut reader = core.open_reader().unwrap();
    let reader_guard =
        BodyReadGuard::attach_to_reader(&mut reader, BodyChunkPolicy::DenyAnyBodyChunkColumn);

    // Count + multi-page history pagination (Descending & Ascending) under hard deny.
    assert_eq!(reader.exchange_count().unwrap(), 34);
    let mut walked = Vec::new();
    let mut cursor = None;
    loop {
        let page = reader
            .list_exchanges(ListOrder::Descending, Some(10), cursor)
            .unwrap();
        if page.is_empty() {
            break;
        }
        cursor = Some(page.last().unwrap().seq);
        walked.extend(page);
    }
    assert_eq!(walked.len(), 34);

    let log_after_list = reader_guard.snapshot();
    assert!(
        log_after_list.count("exchanges") > 0,
        "anti-vacuous check: authorizer must observe exchanges reads"
    );
    assert!(
        log_after_list.count("message_revisions") > 0,
        "list_exchanges checks has_response via message_revisions"
    );
    assert_eq!(
        log_after_list.count("message_headers"),
        0,
        "list_exchanges must not read message_headers"
    );
    assert_eq!(
        log_after_list.count("bodies"),
        0,
        "list_exchanges must not read bodies"
    );
    assert_eq!(
        log_after_list.count("body_chunks"),
        0,
        "list_exchanges must not touch body_chunks"
    );
    assert!(log_after_list.denied_attempts.is_empty());

    // Selecting an exchange loads headers and body metadata without touching body_chunks.
    reader_guard.reset_counts();
    let detail_bin = reader.read_exchange(bin_ex).unwrap();
    assert_eq!(detail_bin.request.headers.len(), 4);
    assert_eq!(
        detail_bin
            .response
            .as_ref()
            .unwrap()
            .body
            .as_ref()
            .unwrap()
            .committed_len,
        binary_payload.len() as u64
    );
    let detail_no_resp = reader.read_exchange(no_resp_ex).unwrap();
    assert!(detail_no_resp.response.is_none());
    let meta_txt = reader.read_body_meta(txt_body).unwrap();
    assert_eq!(meta_txt.committed_len, text_payload.len() as u64);

    // Zero-length and past-EOF range requests short-circuit after reading `bodies`.
    let zero_len = reader.read_body_range(bin_body, 0, 0).unwrap();
    assert!(zero_len.bytes.is_empty());
    let past_eof = reader
        .read_body_range(partial_body, partial_payload.len() as u64, 128)
        .unwrap();
    assert!(past_eof.bytes.is_empty());
    assert_eq!(past_eof.completeness, BodyCompleteness::Interrupted);

    let log_after_detail = reader_guard.snapshot();
    assert!(log_after_detail.count("message_headers") > 0);
    assert!(log_after_detail.count("bodies") > 0);
    assert_eq!(
        log_after_detail.count("body_chunks"),
        0,
        "read_exchange / read_body_meta / clamped empty range must not touch body_chunks"
    );

    // POSITIVE CONTROL A: under DenyAnyBodyChunkColumn, non-empty read_body_range MUST be blocked.
    reader_guard.reset_counts();
    assert_auth_denied(
        reader.read_body_range(bin_body, 0, 64),
        "positive control A: read_body_range under DenyAnyBodyChunkColumn",
    );
    let log_ctrl_a = reader_guard.snapshot();
    assert!(
        !log_ctrl_a.denied_attempts.is_empty(),
        "positive control A must record denied body_chunks access"
    );
    assert!(
        log_ctrl_a
            .denied_attempts
            .iter()
            .all(|(tbl, _)| tbl == "body_chunks")
    );

    // POSITIVE CONTROL B: under DenyAnyBodyChunkColumn, list_body_chunks is also blocked
    // (because it reads body_chunks.offset / end_offset).
    reader_guard.reset_counts();
    assert_auth_denied(
        reader.list_body_chunks(bin_body),
        "positive control B: list_body_chunks under DenyAnyBodyChunkColumn",
    );

    // POSITIVE CONTROL C: under DenyBodyChunkDataOnly, list_body_chunks SUCCEEDS (no `data`
    // column read), while read_body_range FAILS specifically on `body_chunks.data`.
    reader_guard.set_policy(BodyChunkPolicy::DenyBodyChunkDataOnly);
    reader_guard.reset_counts();
    let chunks = reader.list_body_chunks(bin_body).unwrap();
    assert_eq!(chunks.len(), 32, "2 MiB / 64 KiB = 32 chunks");
    let log_chunk_meta = reader_guard.snapshot();
    assert!(log_chunk_meta.count("body_chunks") > 0);
    assert_eq!(
        log_chunk_meta.body_chunk_data_reads(),
        0,
        "list_body_chunks must not read body_chunks.data"
    );

    reader_guard.reset_counts();
    assert_auth_denied(
        reader.read_body_range(bin_body, 0, 64),
        "positive control C: read_body_range under DenyBodyChunkDataOnly",
    );
    let log_ctrl_c = reader_guard.snapshot();
    assert!(
        log_ctrl_c
            .denied_attempts
            .iter()
            .any(|(tbl, col)| tbl == "body_chunks" && col == "data"),
        "positive control C must specifically deny body_chunks.data; got {:?}",
        log_ctrl_c.denied_attempts
    );

    // POSITIVE CONTROL D: under AllowAndAudit, selected range reads SUCCEED and record `body_chunks.data`.
    reader_guard.set_policy(BodyChunkPolicy::AllowAndAudit);
    reader_guard.reset_counts();
    let bin_window = reader.read_body_range(bin_body, 65_500, 128).unwrap();
    assert_eq!(bin_window.bytes, &binary_payload[65_500..65_628]);
    let after_1 = reader_guard.snapshot();
    assert!(
        after_1.body_chunk_data_reads() >= 1,
        "first range read must read body_chunks.data; got {:?}",
        after_1.body_chunk_columns
    );

    let txt_window = reader.read_body_range(txt_body, 65_536 + 990, 32).unwrap();
    assert_eq!(txt_window.bytes, &text_payload[65_536 + 990..65_536 + 1022]);
    let after_2 = reader_guard.snapshot();
    assert!(
        after_2.body_chunk_data_reads() > after_1.body_chunk_data_reads(),
        "second range read must increment body_chunks.data reads"
    );

    let partial_window = reader.read_body_range(partial_body, 4, 128).unwrap();
    assert_eq!(partial_window.bytes, &partial_payload[4..]);
    assert_eq!(partial_window.committed_len, partial_payload.len() as u64);
    assert_eq!(
        partial_window.expected_len,
        Some(partial_payload.len() as u64 + 4096)
    );
    assert_eq!(partial_window.completeness, BodyCompleteness::Interrupted);

    let log_ctrl_d = reader_guard.snapshot();
    println!(
        "[M1.3-CTRL-D] after_1_data={} after_2_data={} after_3_data={} cols={:?}",
        after_1.body_chunk_data_reads(),
        after_2.body_chunk_data_reads(),
        log_ctrl_d.body_chunk_data_reads(),
        log_ctrl_d.body_chunk_columns,
    );
    assert!(
        log_ctrl_d.body_chunk_data_reads() > after_2.body_chunk_data_reads(),
        "third range read must increment body_chunks.data reads"
    );

    // 2) Also verify the direct WorkbenchCore -> Project.conn path with the same guard.
    let core_guard = BodyReadGuard::attach_to_project(
        core.project_mut_for_test().unwrap(),
        BodyChunkPolicy::DenyAnyBodyChunkColumn,
    );
    let p1 = core
        .list_exchanges(ListOrder::Descending, Some(15), None)
        .unwrap();
    assert_eq!(p1.len(), 15);
    let _ = core.read_exchange(txt_ex).unwrap();
    let _ = core.read_exchange(partial_ex).unwrap();
    let core_log = core_guard.snapshot();
    assert!(core_log.count("exchanges") > 0);
    assert_eq!(core_log.count("body_chunks"), 0);
    assert_auth_denied(
        core.read_body_range(txt_body, 0, 16),
        "positive control on WorkbenchCore's direct connection",
    );

    reader.close().unwrap();
    core.close_project().unwrap();
}

#[test]
fn multipage_pagination_under_concurrent_insertion_reads_no_body_chunks() {
    let dir = TempDir::new("concurrent-paging");
    let path = dir.join("paging.wbproj");

    let mut core = WorkbenchCore::new();
    core.create_project(&path).unwrap();

    // Seed 263 exchanges (10 full pages of 25 + 1 partial final page of 13).
    const INITIAL_COUNT: u64 = 263;
    const PAGE_SIZE: usize = 25;
    for i in 1..=INITIAL_COUNT {
        record_generated_exchange(&mut core, i, None, false, false);
    }

    let mut reader = core.open_reader().unwrap();
    let guard =
        BodyReadGuard::attach_to_reader(&mut reader, BodyChunkPolicy::DenyAnyBodyChunkColumn);

    // --- Phase 1: Interleaved deterministic inserts between every descending page ---
    let mut seen_seqs = Vec::new();
    let mut seen_ids = HashSet::new();
    let mut cursor = None;
    let mut pages_fetched = 0usize;
    let mut next_insert_idx = INITIAL_COUNT + 1;
    let mut high_water_seq: Option<i64> = None;

    loop {
        let page = reader
            .list_exchanges(ListOrder::Descending, Some(PAGE_SIZE), cursor)
            .unwrap();
        if page.is_empty() {
            break;
        }
        pages_fetched += 1;
        if high_water_seq.is_none() {
            high_water_seq = Some(page[0].seq);
        }
        for row in &page {
            assert!(
                seen_ids.insert(row.id),
                "duplicate exchange id {} on page {pages_fetched}",
                row.id
            );
            seen_seqs.push(row.seq);
        }
        cursor = Some(page.last().unwrap().seq);

        // Concurrently insert 2 new exchanges (each with response body chunks) between pages.
        for _ in 0..2 {
            record_generated_exchange(&mut core, next_insert_idx, None, false, false);
            next_insert_idx += 1;
        }
    }

    let high_water = high_water_seq.unwrap();
    assert_eq!(high_water, INITIAL_COUNT as i64);
    assert_eq!(pages_fetched, 11, "263 rows / 25 per page = 11 pages");
    let expected_desc: Vec<i64> = (1..=INITIAL_COUNT as i64).rev().collect();
    assert_eq!(
        seen_seqs, expected_desc,
        "descending cursor walk must visit every anchored seq exactly once with no skips or duplicates"
    );

    // Confirm live exchange_count grew while the anchored descending walk stayed pinned to <= 263.
    let expected_live_total = (next_insert_idx - 1) as usize;
    assert_eq!(reader.exchange_count().unwrap(), expected_live_total);
    assert!(expected_live_total > INITIAL_COUNT as usize);

    // Catch up on newly arrived rows using Ascending order with cursor = Some(high_water).
    let mut arrived = Vec::new();
    let mut asc_cursor = Some(high_water);
    loop {
        let page = reader
            .list_exchanges(ListOrder::Ascending, Some(10), asc_cursor)
            .unwrap();
        if page.is_empty() {
            break;
        }
        asc_cursor = Some(page.last().unwrap().seq);
        arrived.extend(page.into_iter().map(|s| s.seq));
    }
    let expected_arrived: Vec<i64> = ((high_water + 1)..=(expected_live_total as i64)).collect();
    assert_eq!(arrived, expected_arrived);

    // Document & verify Ascending pagination behavior during concurrent insertion:
    // Because shipped `list_exchanges` has no `high_water_seq` upper bound, new rows
    // inserted mid-walk append at the tail (zero duplicates/skips of existing rows,
    // but not bounded by an initial high-water snapshot).
    let pre_asc_total = reader.exchange_count().unwrap() as i64;
    let first_asc_page = reader
        .list_exchanges(ListOrder::Ascending, Some(100), None)
        .unwrap();
    assert_eq!(first_asc_page.len(), 100);
    record_generated_exchange(&mut core, next_insert_idx, None, false, false);
    next_insert_idx += 1;
    let mut asc_all: Vec<i64> = first_asc_page.into_iter().map(|s| s.seq).collect();
    let mut c = Some(*asc_all.last().unwrap());
    loop {
        let page = reader
            .list_exchanges(ListOrder::Ascending, Some(100), c)
            .unwrap();
        if page.is_empty() {
            break;
        }
        c = Some(page.last().unwrap().seq);
        asc_all.extend(page.into_iter().map(|s| s.seq));
    }
    assert_eq!(
        asc_all.len() as i64,
        pre_asc_total + 1,
        "ascending walk without an upper bound includes the concurrently inserted tail row"
    );

    let phase1_log = guard.snapshot();
    assert!(phase1_log.count("exchanges") > 0);
    assert_eq!(phase1_log.count("body_chunks"), 0);
    assert!(phase1_log.denied_attempts.is_empty());

    // --- Phase 2: True multi-threaded concurrent WAL writer + guarded reader ---
    guard.reset_counts();
    let writer_done = Arc::new(AtomicBool::new(false));
    let writer_done_flag = Arc::clone(&writer_done);
    let writer_start_idx = next_insert_idx;
    const THREAD_INSERTS: u64 = 60;

    let writer_handle = thread::spawn(move || {
        for offset in 0..THREAD_INSERTS {
            record_generated_exchange(&mut core, writer_start_idx + offset, None, false, false);
            thread::sleep(Duration::from_millis(1));
        }
        writer_done_flag.store(true, Ordering::Release);
        core
    });

    let mut sweeps = 0usize;
    let mut observed_growth = false;
    let mut first_sweep_high_water: Option<i64> = None;

    while !writer_done.load(Ordering::Acquire) || sweeps < 3 {
        let mut sweep_seqs = Vec::new();
        let mut sweep_cursor = None;
        loop {
            let page = reader
                .list_exchanges(ListOrder::Descending, Some(PAGE_SIZE), sweep_cursor)
                .unwrap();
            if page.is_empty() {
                break;
            }
            sweep_cursor = Some(page.last().unwrap().seq);
            sweep_seqs.extend(page.into_iter().map(|s| s.seq));
        }
        assert!(!sweep_seqs.is_empty());
        let hw = sweep_seqs[0];
        if let Some(first_hw) = first_sweep_high_water {
            if hw > first_hw {
                observed_growth = true;
            }
        } else {
            first_sweep_high_water = Some(hw);
        }
        let expected: Vec<i64> = (1..=hw).rev().collect();
        assert_eq!(
            sweep_seqs, expected,
            "concurrent reader sweep {sweeps} must see exact contiguous [hw..=1] without duplicates or skips"
        );
        sweeps += 1;
        if writer_done.load(Ordering::Acquire) && sweeps >= 3 {
            break;
        }
    }

    let mut core = writer_handle.join().unwrap();
    let final_count = reader.exchange_count().unwrap();
    assert_eq!(final_count as u64, writer_start_idx + THREAD_INSERTS - 1);
    assert!(
        observed_growth || final_count as i64 > first_sweep_high_water.unwrap(),
        "writer thread must have advanced exchange_count concurrently"
    );

    let phase2_log = guard.snapshot();
    assert!(phase2_log.count("exchanges") > 0);
    assert_eq!(
        phase2_log.count("body_chunks"),
        0,
        "concurrent multi-threaded pagination must read zero body_chunks"
    );
    assert!(phase2_log.denied_attempts.is_empty());

    println!(
        "[M1.3-CONCURRENT] initial={} interleaved_live={} final_count={} mt_sweeps={} exchanges_reads={} body_chunks_reads={}",
        INITIAL_COUNT,
        expected_live_total,
        final_count,
        sweeps,
        phase2_log.count("exchanges"),
        phase2_log.count("body_chunks"),
    );

    reader.close().unwrap();
    core.close_project().unwrap();
}

fn explain_plan<P: rusqlite::Params>(conn: &Connection, sql: &str, params: P) -> Vec<String> {
    let mut stmt = conn
        .prepare(&format!("EXPLAIN QUERY PLAN {sql}"))
        .expect("EXPLAIN QUERY PLAN failed");
    let rows = stmt
        .query_map(params, |row| row.get::<_, String>(3))
        .expect("EXPLAIN QUERY PLAN query failed");
    rows.map(|r| r.unwrap()).collect()
}

#[test]
fn query_plan_and_pagination_timing_probe() {
    let dir = TempDir::new("perf-plan");
    let path = dir.join("perf.wbproj");

    let mut core = WorkbenchCore::new();
    core.create_project(&path).unwrap();

    // Generate 1,000 exchanges including a 4 MiB binary body (64 chunks) and
    // a 1 MiB single-line text body (16 chunks) so body_chunks holds >5 MiB.
    const TOTAL_ROWS: u64 = 1_000;
    const PAGE_SIZE: usize = 25;
    let mut large_bin = vec![0u8; 4 * 1024 * 1024];
    fixture::binary_bytes(DEFAULT_SEED, 0, &mut large_bin);
    let mut large_txt = vec![0u8; 1024 * 1024];
    fixture::text_bytes(DEFAULT_SEED, 0, &mut large_txt);

    let t_seed = Instant::now();
    let (bin_ex, bin_body) =
        record_generated_exchange(&mut core, 1, Some(&large_bin), false, false);
    let (_txt_ex, _txt_body) =
        record_generated_exchange(&mut core, 2, Some(&large_txt), false, false);
    for i in 3..=TOTAL_ROWS {
        record_generated_exchange(&mut core, i, None, false, false);
    }
    let seed_elapsed = t_seed.elapsed();
    let bin_body = bin_body.unwrap();

    // Inspect database body_chunks footprint directly before attaching the deny guard.
    let mut reader = core.open_reader().unwrap();
    let (chunk_count, total_chunk_bytes): (i64, i64) = reader
        .conn
        .query_row(
            "SELECT COUNT(*), COALESCE(SUM(length(data)), 0) FROM body_chunks",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();

    // Compare EXPLAIN QUERY PLAN for shipped M1.2 query vs split cursor query.
    let shipped_desc_sql = "SELECT
         e.id, e.seq, e.connection_id, e.stream_id, e.method, e.authority, e.path,
         e.status_code, e.started_at_ms, e.ended_at_ms, e.duration_ms,
         e.state, e.error_category, e.terminal_reason,
         EXISTS (
             SELECT 1 FROM message_revisions r
             WHERE r.exchange_id = e.id AND r.direction = 'response' AND r.source_revision_id IS NULL
         ) AS has_response
     FROM exchanges e
     WHERE (?1 IS NULL OR e.seq < ?1)
     ORDER BY e.seq DESC
     LIMIT ?2";
    let split_desc_sql = "SELECT
         e.id, e.seq, e.connection_id, e.stream_id, e.method, e.authority, e.path,
         e.status_code, e.started_at_ms, e.ended_at_ms, e.duration_ms,
         e.state, e.error_category, e.terminal_reason,
         EXISTS (
             SELECT 1 FROM message_revisions r
             WHERE r.exchange_id = e.id AND r.direction = 'response' AND r.source_revision_id IS NULL
         ) AS has_response
     FROM exchanges e
     WHERE e.seq < ?1
     ORDER BY e.seq DESC
     LIMIT ?2";

    let shipped_plan_none = explain_plan(
        &reader.conn,
        shipped_desc_sql,
        rusqlite::params![Option::<i64>::None, PAGE_SIZE as i64],
    );
    let shipped_plan_cursor = explain_plan(
        &reader.conn,
        shipped_desc_sql,
        rusqlite::params![Some(500i64), PAGE_SIZE as i64],
    );
    let split_plan_cursor = explain_plan(
        &reader.conn,
        split_desc_sql,
        rusqlite::params![500i64, PAGE_SIZE as i64],
    );

    // Arm hard deny on body_chunks and measure all 40 pages (1,000 rows / 25 per page).
    let guard =
        BodyReadGuard::attach_to_reader(&mut reader, BodyChunkPolicy::DenyAnyBodyChunkColumn);

    let mut page_durations = Vec::new();
    let mut cursor = None;
    let t_walk = Instant::now();
    let mut rows_seen = 0usize;
    loop {
        let t_page = Instant::now();
        let page = reader
            .list_exchanges(ListOrder::Descending, Some(PAGE_SIZE), cursor)
            .unwrap();
        let dt = t_page.elapsed();
        if page.is_empty() {
            break;
        }
        page_durations.push(dt);
        rows_seen += page.len();
        cursor = Some(page.last().unwrap().seq);
    }
    let walk_elapsed = t_walk.elapsed();
    assert_eq!(rows_seen, TOTAL_ROWS as usize);
    assert_eq!(page_durations.len(), 40);

    let t_detail = Instant::now();
    let detail = reader.read_exchange(bin_ex).unwrap();
    let detail_elapsed = t_detail.elapsed();
    assert_eq!(
        detail.response.unwrap().body.unwrap().committed_len,
        large_bin.len() as u64
    );

    let log_before_body = guard.snapshot();
    assert_eq!(log_before_body.count("body_chunks"), 0);

    // Now allow and measure a 64 KiB selected body range read from the 4 MiB body.
    guard.set_policy(BodyChunkPolicy::AllowAndAudit);
    guard.reset_counts();
    let t_range = Instant::now();
    let range = reader
        .read_body_range(bin_body, 2 * 1024 * 1024 + 123, 64 * 1024)
        .unwrap();
    let range_elapsed = t_range.elapsed();
    assert_eq!(range.bytes.len(), 64 * 1024);
    assert_eq!(
        range.bytes,
        &large_bin[2 * 1024 * 1024 + 123..2 * 1024 * 1024 + 123 + 64 * 1024]
    );
    let log_after_body = guard.snapshot();
    assert!(
        log_after_body.body_chunk_data_reads() >= 1,
        "expected body_chunks.data read on read_body_range; got {:?}",
        log_after_body.body_chunk_columns
    );

    let p1_us = page_durations[0].as_micros();
    let p20_us = page_durations[19].as_micros();
    let p40_us = page_durations[39].as_micros();
    let max_us = page_durations
        .iter()
        .map(Duration::as_micros)
        .max()
        .unwrap();

    println!(
        "[M1.3-MEASURE] rows={} chunk_rows={} chunk_bytes={} seed_ms={:.1}",
        TOTAL_ROWS,
        chunk_count,
        total_chunk_bytes,
        seed_elapsed.as_secs_f64() * 1000.0
    );
    println!(
        "[M1.3-TIMING] 40_page_walk_ms={:.2} p1_us={} p20_us={} p40_us={} max_page_us={} read_exchange_us={} read_body_range_64k_us={}",
        walk_elapsed.as_secs_f64() * 1000.0,
        p1_us,
        p20_us,
        p40_us,
        max_us,
        detail_elapsed.as_micros(),
        range_elapsed.as_micros(),
    );
    println!(
        "[M1.3-AUTH-PRE-BODY] reads_by_table={:?}",
        log_before_body.reads_by_table
    );
    println!(
        "[M1.3-AUTH-POST-BODY] reads_by_table={:?} body_chunk_columns={:?}",
        log_after_body.reads_by_table, log_after_body.body_chunk_columns
    );
    println!("[M1.3-PLAN-SHIPPED-NONE] {:?}", shipped_plan_none);
    println!("[M1.3-PLAN-SHIPPED-CURSOR] {:?}", shipped_plan_cursor);
    println!("[M1.3-PLAN-SPLIT-CURSOR] {:?}", split_plan_cursor);

    reader.close().unwrap();
    core.close_project().unwrap();
}
