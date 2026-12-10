//! M1.2 acceptance: store generated requests/responses and metadata through the
//! normal headless core path (`WorkbenchCore`), append immutable binary and
//! partial bodies in bounded contiguous chunks, read ordered ranges and
//! completeness, support separate WAL read connections (ADR 0002), and recover
//! committed evidence, stable IDs and insertion order across reopen and abrupt
//! writer crashes.

use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use std::{env, fs, process};

use rusqlite::Connection;
use workbench_core::fixture::{self, DEFAULT_SEED};
use workbench_core::project::{LOCK_SUFFIX, is_user_private};
use workbench_core::{
    BodyCaptureLayer, BodyChunkMeta, BodyCompleteness, ConnectionState, CoreNotification,
    DEFAULT_BODY_CHUNK_SIZE, ErrorCategory, ExchangeState, FinishExchange, FinishMessage,
    HeaderFidelity, HeaderField, ListOrder, MAX_BODY_CHUNK_SIZE, MessageState, NewBody,
    NewConnection, NewRequest, NewResponse, Project, ProjectAction, ProjectError,
    RECOVERY_INTERRUPTED_REASON, RecoveryReport, TerminalOutcome, WorkbenchCore,
};

const HELPER_MODE: &str = "WORKBENCH_M12_HELPER_MODE";
const HELPER_PATH: &str = "WORKBENCH_M12_HELPER_PATH";
const READY: &str = "M12-HELPER-READY";
const HELPER_TIMEOUT: Duration = Duration::from_secs(60);

// Opus SQLite 3.50.4 crash-boundary regression oracle payloads:
//   A@0  = 47455400ff       (5 bytes)
//   B@5  = ff00626f6479     (6 bytes; 11 committed)
//   C@11 = 00fffe5441494c00 (8 bytes; 19 total)
const ORACLE_A: &[u8] = &[0x47, 0x45, 0x54, 0x00, 0xFF];
const ORACLE_B: &[u8] = &[0xFF, 0x00, 0x62, 0x6F, 0x64, 0x79];
const ORACLE_C: &[u8] = &[0x00, 0xFF, 0xFE, 0x54, 0x41, 0x49, 0x4C, 0x00];
const ORACLE_RANGE_3_8: &[u8] = &[0x00, 0xFF, 0xFF, 0x00, 0x62];
const ORACLE_RANGE_9_13_BEFORE_C: &[u8] = &[0x64, 0x79];
const ORACLE_RANGE_9_13_AFTER_C: &[u8] = &[0x64, 0x79, 0x00, 0xFF];

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = env::temp_dir().join(format!(
            "wb-m12-{tag}-{}-{}",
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

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn sample_request(method: &str, authority: &str, path: &str, started_at_ms: i64) -> NewRequest {
    NewRequest {
        connection_id: None,
        stream_id: None,
        method: method.to_string(),
        authority: authority.to_string(),
        path: path.to_string(),
        protocol_version: "HTTP/1.1".to_string(),
        headers: vec![
            HeaderField::text("Host", authority),
            HeaderField::text("User-Agent", "m12-generator/1.0"),
        ],
        fidelity: HeaderFidelity::ParsedFields,
        started_at_ms,
        body: None,
    }
}

// --- cross-process crash-boundary helper -------------------------------------

/// Runs only when spawned by a crash-boundary test with `HELPER_MODE` set.
/// The child creates and solely owns the project before building the active
/// fixture so no intermediate reopen can prematurely interrupt it.
#[test]
fn crash_helper_process() {
    let Ok(mode) = env::var(HELPER_MODE) else {
        return;
    };
    let path = PathBuf::from(env::var(HELPER_PATH).unwrap());

    // Helper creates the project itself so it holds sole ownership from the start.
    let mut core = WorkbenchCore::new();
    core.create_project(&path)
        .expect("crash helper failed to create project");

    // Sibling connection #1: closed cleanly.
    let closed_conn = core
        .begin_connection(&NewConnection {
            listener: "127.0.0.1:8080".to_string(),
            peer: "127.0.0.1:51001".to_string(),
            negotiated_protocol: "http/1.1".to_string(),
            started_at_ms: 1_000,
        })
        .unwrap();
    core.finish_connection(closed_conn, ConnectionState::Closed, Some(1_050))
        .unwrap();

    // Sibling connection #2: stays active until crash (except terminal-commit case).
    let active_conn = core
        .begin_connection(&NewConnection {
            listener: "127.0.0.1:8080".to_string(),
            peer: "127.0.0.1:51002".to_string(),
            negotiated_protocol: "http/1.1".to_string(),
            started_at_ms: 2_000,
        })
        .unwrap();

    // Sibling Exchange #1: already completely finished with binary body.
    let mut ex1_req = sample_request("GET", "sibling.test", "/done", 1_010);
    ex1_req.connection_id = Some(closed_conn);
    ex1_req.body = Some(NewBody {
        capture_layer: BodyCaptureLayer::SyntheticUnframed,
        expected_len: Some(4),
        chunk_limit: Some(4),
    });
    let ex1 = core.begin_exchange(&ex1_req).unwrap();
    core.append_body_bytes(ex1.request_body_id.unwrap(), b"REQ1")
        .unwrap();
    core.finish_message(ex1.request_revision_id, &FinishMessage::complete())
        .unwrap();
    let ex1_resp = core
        .begin_response(
            ex1.exchange_id,
            &NewResponse {
                status_code: 200,
                reason_phrase: Some("OK".to_string()),
                protocol_version: "HTTP/1.1".to_string(),
                headers: vec![HeaderField::text(
                    "Content-Type",
                    "application/octet-stream",
                )],
                fidelity: HeaderFidelity::ParsedFields,
                recorded_at_ms: 1_020,
                body: Some(NewBody {
                    capture_layer: BodyCaptureLayer::PostTransferPreContentDecode,
                    expected_len: Some(6),
                    chunk_limit: Some(4),
                }),
            },
        )
        .unwrap();
    core.append_body_bytes(
        ex1_resp.body_id.unwrap(),
        &[0xDE, 0xAD, 0x00, 0xBE, 0xEF, 0xFF],
    )
    .unwrap();
    core.finish_message(ex1_resp.revision_id, &FinishMessage::complete())
        .unwrap();
    core.finish_exchange(
        ex1.exchange_id,
        &FinishExchange::complete(Some(1_030), Some(20)),
    )
    .unwrap();

    // Target Exchange #2:
    // - Request direction finishes Complete before crash (sibling direction invariant).
    // - Response direction streams oracle chunks A, B, and optionally C.
    let mut ex2_req = sample_request("POST", "oracle.test", "/stream", 2_010);
    ex2_req.connection_id = Some(active_conn);
    ex2_req.body = Some(NewBody {
        capture_layer: BodyCaptureLayer::PostTransferPreContentDecode,
        expected_len: Some(8),
        chunk_limit: Some(8),
    });
    let ex2 = core.begin_exchange(&ex2_req).unwrap();
    core.append_body_bytes(ex2.request_body_id.unwrap(), b"REQ2DONE")
        .unwrap();
    core.finish_message(ex2.request_revision_id, &FinishMessage::complete())
        .unwrap();

    let ex2_resp = core
        .begin_response(
            ex2.exchange_id,
            &NewResponse {
                status_code: 200,
                reason_phrase: None,
                protocol_version: "HTTP/1.1".to_string(),
                headers: vec![
                    HeaderField::text("X-Oracle", "first"),
                    HeaderField::text("X-Oracle", "second"),
                ],
                fidelity: HeaderFidelity::ParsedFields,
                recorded_at_ms: 2_020,
                body: Some(NewBody {
                    capture_layer: BodyCaptureLayer::PostTransferPreContentDecode,
                    expected_len: Some(19),
                    chunk_limit: Some(8),
                }),
            },
        )
        .unwrap();
    let resp_body = ex2_resp.body_id.unwrap();
    let a = core.append_body_bytes(resp_body, ORACLE_A).unwrap();
    assert_eq!(a.committed_len, 5);
    let b = core.append_body_bytes(resp_body, ORACLE_B).unwrap();
    assert_eq!(b.committed_len, 11);

    let ids = format!(
        "{} {} {} {} {}",
        closed_conn.as_i64(),
        active_conn.as_i64(),
        ex1.exchange_id.as_i64(),
        ex2.exchange_id.as_i64(),
        resp_body.as_i64()
    );

    match mode.as_str() {
        // Boundary 1a: abrupt exit after B committed, before C is ever committed.
        "exit-before-c" => {
            println!("\n{READY} {ids}");
            std::io::stdout().flush().unwrap();
            process::exit(1);
        }
        // Boundary 1b: C written in an uncommitted SQLite transaction, then abrupt exit
        // without COMMIT or destructors so SQLite must discard uncommitted WAL frames.
        "uncommitted-c" => {
            // Keep `core` leaked so its writer lock & WAL remain open while a raw
            // transaction stages chunk C without committing.
            let raw = Connection::open(&path).unwrap();
            raw.execute_batch(
                "PRAGMA wal_autocheckpoint = 0;
                 BEGIN IMMEDIATE;",
            )
            .unwrap();
            raw.execute(
                "INSERT INTO body_chunks (body_id, offset, end_offset, data) VALUES (?1, 11, 19, ?2)",
                rusqlite::params![resp_body.as_i64(), ORACLE_C],
            )
            .unwrap();
            raw.execute(
                "UPDATE bodies SET committed_len = 19 WHERE id = ?1",
                [resp_body.as_i64()],
            )
            .unwrap();
            println!("\n{READY} {ids}");
            std::io::stdout().flush().unwrap();
            process::exit(1);
        }
        // Boundary 1c: hold active project with A+B committed until parent kills us hard.
        "kill-before-c" => {
            println!("\n{READY} {ids}");
            std::io::stdout().flush().unwrap();
            let mut line = String::new();
            let _ = std::io::stdin().read_line(&mut line);
            // If stdin ever closes without kill, exit abruptly anyway.
            process::exit(1);
        }
        // Boundary 2: C committed while body/message/exchange remain active, then abrupt exit.
        "exit-after-c-active" => {
            let c = core.append_body_bytes(resp_body, ORACLE_C).unwrap();
            assert_eq!(c.committed_len, 19);
            println!("\n{READY} {ids}");
            std::io::stdout().flush().unwrap();
            process::exit(1);
        }
        // Boundary 3: C committed AND terminal state committed, then abrupt exit (no close).
        "exit-after-terminal" => {
            let c = core.append_body_bytes(resp_body, ORACLE_C).unwrap();
            assert_eq!(c.committed_len, 19);
            core.finish_message(ex2_resp.revision_id, &FinishMessage::complete())
                .unwrap();
            core.finish_exchange(
                ex2.exchange_id,
                &FinishExchange::complete(Some(2_050), Some(40)),
            )
            .unwrap();
            core.finish_connection(active_conn, ConnectionState::Closed, Some(2_060))
                .unwrap();
            println!("\n{READY} {ids}");
            std::io::stdout().flush().unwrap();
            process::exit(1);
        }
        other => panic!("unknown M1.2 helper mode: {other}"),
    }
}

struct RawOracleIds {
    closed_conn: i64,
    active_conn: i64,
    ex1: i64,
    ex2: i64,
    resp_body: i64,
}

struct SpawnedCrashHelper {
    child: Child,
    _stdin: Option<ChildStdin>,
    ids: RawOracleIds,
}

fn spawn_oracle_helper(mode: &str, path: &Path) -> SpawnedCrashHelper {
    let mut child = Command::new(env::current_exe().unwrap())
        .args([
            "crash_helper_process",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(HELPER_MODE, mode)
        .env(HELPER_PATH, path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if let Some(at) = line.find(READY) {
                let _ = tx.send(line[at + READY.len()..].trim().to_string());
            }
        }
    });
    let payload = rx
        .recv_timeout(HELPER_TIMEOUT)
        .expect("crash helper did not report ready");
    let nums: Vec<i64> = payload
        .split_whitespace()
        .map(|s| s.parse::<i64>().unwrap())
        .collect();
    assert_eq!(nums.len(), 5, "unexpected helper payload: {payload}");
    SpawnedCrashHelper {
        _stdin: child.stdin.take(),
        child,
        ids: RawOracleIds {
            closed_conn: nums[0],
            active_conn: nums[1],
            ex1: nums[2],
            ex2: nums[3],
            resp_body: nums[4],
        },
    }
}

fn open_core_with_retry(core: &mut WorkbenchCore, path: &Path) {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match core.open_project(path) {
            Ok(_) => return,
            Err(ProjectError::Busy { .. }) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(err) => panic!("reopen after crash helper exit failed: {err}"),
        }
    }
}

// --- normal headless core path: store, read, reopen --------------------------

#[test]
fn core_stores_binary_and_partial_exchanges_and_preserves_order_and_ids_across_reopen() {
    let dir = TempDir::new("core-roundtrip");
    let path = dir.join("roundtrip.wbproj");

    let mut core = WorkbenchCore::new();
    assert!(matches!(
        core.exchange_count(),
        Err(ProjectError::NoOpenProject)
    ));
    assert!(matches!(
        core.begin_exchange(&sample_request("GET", "a.test", "/", 1)),
        Err(ProjectError::NoOpenProject)
    ));

    let project_info = core.create_project(&path).unwrap();
    let _ = core.drain_notifications();

    let conn_id = core
        .begin_connection(&NewConnection {
            listener: "127.0.0.1:8080".to_string(),
            peer: "127.0.0.1:44123".to_string(),
            negotiated_protocol: "http/1.1".to_string(),
            started_at_ms: 1_765_000_000_000,
        })
        .unwrap();

    // Exchange 1: large binary payload (> DEFAULT_BODY_CHUNK_SIZE) with NULs & 0xFF,
    // stored with timestamp 5_000_000.
    let bin_len = DEFAULT_BODY_CHUNK_SIZE * 2 + 12_345;
    let mut bin_payload = vec![0u8; bin_len];
    fixture::binary_bytes(DEFAULT_SEED, 0, &mut bin_payload);

    let ex1 = core
        .begin_exchange(&NewRequest {
            connection_id: Some(conn_id),
            stream_id: Some(1),
            method: "GET".to_string(),
            authority: "cdn.fixture.test".to_string(),
            path: "/downloads/firmware-image.bin".to_string(),
            protocol_version: "HTTP/1.1".to_string(),
            headers: vec![
                HeaderField::text("Host", "cdn.fixture.test"),
                HeaderField::text("X-Trace", "first"),
                HeaderField::text("x-trace", "second"),
                HeaderField::new("X-Raw-Bytes", vec![0x80, 0xFF, 0x00, b'z']),
            ],
            fidelity: HeaderFidelity::ParsedFields,
            started_at_ms: 5_000_000,
            body: None,
        })
        .unwrap();
    assert_eq!(ex1.seq, 1);
    assert_eq!(core.snapshot().exchange_count, 1);
    core.finish_message(ex1.request_revision_id, &FinishMessage::complete())
        .unwrap();

    let ex1_resp = core
        .begin_response(
            ex1.exchange_id,
            &NewResponse {
                status_code: 200,
                reason_phrase: Some("OK".to_string()),
                protocol_version: "HTTP/1.1".to_string(),
                headers: vec![
                    HeaderField::text("Content-Type", "application/octet-stream"),
                    HeaderField::text("Set-Cookie", "a=1; Path=/"),
                    HeaderField::text("Set-Cookie", "b=2; HttpOnly"),
                    HeaderField::text("Content-Length", bin_len.to_string()),
                ],
                fidelity: HeaderFidelity::ParsedFields,
                recorded_at_ms: 5_000_015,
                body: Some(NewBody {
                    capture_layer: BodyCaptureLayer::PostTransferPreContentDecode,
                    expected_len: Some(bin_len as u64),
                    chunk_limit: None, // default 64 KiB
                }),
            },
        )
        .unwrap();
    let ex1_body = ex1_resp.body_id.unwrap();
    // Append in one large write (> chunk_limit) so core splits into bounded chunks.
    let append_res = core.append_body_bytes(ex1_body, &bin_payload).unwrap();
    assert_eq!(append_res.offset, 0);
    assert_eq!(append_res.bytes_written, bin_len as u64);
    assert_eq!(append_res.committed_len, bin_len as u64);
    assert_eq!(append_res.chunks_written, 3);
    core.finish_message(ex1_resp.revision_id, &FinishMessage::complete())
        .unwrap();
    core.finish_exchange(
        ex1.exchange_id,
        &FinishExchange::complete(Some(5_000_040), Some(40)),
    )
    .unwrap();

    // Exchange 2: clock jumps BACKWARDS (started_at_ms = 1_000 < 5_000_000),
    // partial/truncated body with custom small chunk limit.
    let ex2 = core
        .begin_exchange(&NewRequest {
            connection_id: Some(conn_id),
            stream_id: Some(3),
            method: "POST".to_string(),
            authority: "api.fixture.test".to_string(),
            path: "/upload".to_string(),
            protocol_version: "HTTP/2".to_string(),
            headers: vec![
                HeaderField::text(":method", "POST"),
                HeaderField::text("content-type", "application/octet-stream"),
            ],
            fidelity: HeaderFidelity::Reconstructed,
            started_at_ms: 1_000,
            body: Some(NewBody {
                capture_layer: BodyCaptureLayer::SyntheticUnframed,
                expected_len: Some(100),
                chunk_limit: Some(7),
            }),
        })
        .unwrap();
    assert_eq!(ex2.seq, 2, "monotonic seq must ignore backwards clock jump");
    let ex2_req_body = ex2.request_body_id.unwrap();
    let partial_req = b"\x00partial\xffrequest-prefix!";
    let part = core.append_body_bytes(ex2_req_body, partial_req).unwrap();
    assert_eq!(part.committed_len, partial_req.len() as u64);
    assert!(part.chunks_written >= 3);
    core.finish_message(
        ex2.request_revision_id,
        &FinishMessage {
            outcome: TerminalOutcome::Truncated,
            error_category: Some(ErrorCategory::LimitExceeded),
            reason: Some("body_limit_24_bytes".to_string()),
        },
    )
    .unwrap();
    core.finish_exchange(
        ex2.exchange_id,
        &FinishExchange {
            outcome: TerminalOutcome::Truncated,
            ended_at_ms: Some(1_050),
            duration_ms: Some(50),
            error_category: Some(ErrorCategory::LimitExceeded),
            reason: Some("request_truncated".to_string()),
        },
    )
    .unwrap();

    // Exchange 3: missing response (upstream failure before response headers).
    let ex3 = core
        .begin_exchange(&sample_request("GET", "down.invalid", "/health", 2_000))
        .unwrap();
    assert_eq!(ex3.seq, 3);
    core.finish_message(ex3.request_revision_id, &FinishMessage::complete())
        .unwrap();
    core.finish_exchange(
        ex3.exchange_id,
        &FinishExchange {
            outcome: TerminalOutcome::Failed,
            ended_at_ms: Some(2_100),
            duration_ms: Some(100),
            error_category: Some(ErrorCategory::UpstreamConnectFailed),
            reason: Some("connection refused".to_string()),
        },
    )
    .unwrap();

    core.finish_connection(conn_id, ConnectionState::Closed, Some(5_001_000))
        .unwrap();

    // Verify bounded notifications were emitted after commit.
    let batch = core.drain_notifications();
    assert!(
        batch
            .notifications
            .contains(&CoreNotification::ExchangeRecorded {
                project_id: project_info.id.clone(),
                exchange_id: ex1.exchange_id,
                seq: 1,
            })
    );
    assert!(
        batch
            .notifications
            .contains(&CoreNotification::ExchangeRecorded {
                project_id: project_info.id.clone(),
                exchange_id: ex3.exchange_id,
                seq: 3,
            })
    );

    // Close and reopen through the off-thread ProjectJob path as well.
    core.close_project().unwrap();
    let job = core
        .begin_project_job(ProjectAction::Open(path.clone()))
        .unwrap();
    let outcome = std::thread::spawn(move || job.run()).join().unwrap();
    let reopened = core.finish_project_job(outcome).unwrap().unwrap();
    assert_eq!(reopened.id, project_info.id);
    assert_eq!(core.snapshot().exchange_count, 3);
    assert_eq!(core.last_recovery_report(), Some(RecoveryReport::default()));

    // Verify monotonic insertion order survives clock jumps and reopen.
    let asc = core
        .list_exchanges(ListOrder::Ascending, None, None)
        .unwrap();
    assert_eq!(
        asc.iter().map(|s| (s.id, s.seq)).collect::<Vec<_>>(),
        vec![
            (ex1.exchange_id, 1),
            (ex2.exchange_id, 2),
            (ex3.exchange_id, 3)
        ]
    );
    let desc = core
        .list_exchanges(ListOrder::Descending, Some(2), None)
        .unwrap();
    assert_eq!(desc.iter().map(|s| s.seq).collect::<Vec<_>>(), vec![3, 2]);
    let page2 = core
        .list_exchanges(
            ListOrder::Descending,
            Some(2),
            Some(desc.last().unwrap().seq),
        )
        .unwrap();
    assert_eq!(page2.iter().map(|s| s.seq).collect::<Vec<_>>(), vec![1]);

    // Verify Exchange 1 headers, duplicates, fidelity, chunks and byte ranges.
    let d1 = core.read_exchange(ex1.exchange_id).unwrap();
    assert_eq!(d1.summary.connection_id, Some(conn_id));
    assert_eq!(d1.summary.stream_id, Some(1));
    assert_eq!(d1.summary.status_code, Some(200));
    assert!(d1.summary.has_response);
    assert_eq!(d1.request.fidelity, HeaderFidelity::ParsedFields);
    assert!(!d1.request.fidelity.is_reconstructed());
    assert_eq!(
        d1.request.headers,
        vec![
            HeaderField::text("Host", "cdn.fixture.test"),
            HeaderField::text("X-Trace", "first"),
            HeaderField::text("x-trace", "second"),
            HeaderField::new("X-Raw-Bytes", vec![0x80, 0xFF, 0x00, b'z']),
        ]
    );
    let r1 = d1.response.expect("exchange 1 has a response");
    assert_eq!(r1.status_code, Some(200));
    assert_eq!(r1.reason_phrase.as_deref(), Some("OK"));
    assert_eq!(
        r1.headers,
        vec![
            HeaderField::text("Content-Type", "application/octet-stream"),
            HeaderField::text("Set-Cookie", "a=1; Path=/"),
            HeaderField::text("Set-Cookie", "b=2; HttpOnly"),
            HeaderField::text("Content-Length", bin_len.to_string()),
        ]
    );
    let r1_body = r1.body.expect("response 1 has body metadata");
    assert_eq!(r1_body.id, ex1_body);
    assert_eq!(r1_body.committed_len, bin_len as u64);
    assert_eq!(r1_body.expected_len, Some(bin_len as u64));
    assert_eq!(r1_body.completeness, BodyCompleteness::Complete);
    assert_eq!(
        r1_body.capture_layer,
        BodyCaptureLayer::PostTransferPreContentDecode
    );
    assert!(r1_body.capture_layer.is_pre_content_decode());

    // Chunk boundaries are strictly bounded and contiguous from 0.
    let chunks = core.list_body_chunks(ex1_body).unwrap();
    assert_eq!(
        chunks,
        vec![
            BodyChunkMeta {
                offset: 0,
                len: DEFAULT_BODY_CHUNK_SIZE,
            },
            BodyChunkMeta {
                offset: DEFAULT_BODY_CHUNK_SIZE as u64,
                len: DEFAULT_BODY_CHUNK_SIZE,
            },
            BodyChunkMeta {
                offset: (DEFAULT_BODY_CHUNK_SIZE * 2) as u64,
                len: 12_345,
            },
        ]
    );

    // Cross-chunk range read, edge range reads and beyond-end range reads.
    let cross_offset = (DEFAULT_BODY_CHUNK_SIZE - 17) as u64;
    let cross_len = DEFAULT_BODY_CHUNK_SIZE + 50;
    let cross = core
        .read_body_range(ex1_body, cross_offset, cross_len)
        .unwrap();
    assert_eq!(
        cross.bytes,
        bin_payload[cross_offset as usize..cross_offset as usize + cross_len]
    );
    assert_eq!(cross.committed_len, bin_len as u64);
    assert_eq!(cross.completeness, BodyCompleteness::Complete);

    let tail = core
        .read_body_range(ex1_body, (bin_len - 10) as u64, 1_000)
        .unwrap();
    assert_eq!(tail.bytes, bin_payload[bin_len - 10..]);
    assert_eq!(tail.committed_len, bin_len as u64);

    let past = core.read_body_range(ex1_body, bin_len as u64, 64).unwrap();
    assert!(past.bytes.is_empty());
    assert_eq!(past.committed_len, bin_len as u64);

    let overflow = core
        .read_body_range(ex1_body, u64::MAX, usize::MAX)
        .unwrap();
    assert!(overflow.bytes.is_empty());
    assert_eq!(overflow.committed_len, bin_len as u64);

    // Verify Exchange 2 partial/truncated request body & reconstructed fidelity.
    let d2 = core.read_exchange(ex2.exchange_id).unwrap();
    assert_eq!(d2.summary.state, ExchangeState::Truncated);
    assert_eq!(
        d2.summary.error_category,
        Some(ErrorCategory::LimitExceeded)
    );
    assert!(d2.response.is_none());
    assert_eq!(d2.request.fidelity, HeaderFidelity::Reconstructed);
    assert!(d2.request.fidelity.is_reconstructed());
    assert_eq!(d2.request.state, MessageState::Truncated);
    let b2_chunks = core.list_body_chunks(ex2_req_body).unwrap();
    assert!(b2_chunks.iter().all(|c| c.len > 0 && c.len <= 7));
    let b2_range = core.read_body_range(ex2_req_body, 0, 100).unwrap();
    assert_eq!(b2_range.bytes, partial_req);
    assert_eq!(b2_range.committed_len, partial_req.len() as u64);
    assert_eq!(b2_range.expected_len, Some(100));
    assert_eq!(b2_range.completeness, BodyCompleteness::Truncated);
    assert!(b2_range.completeness.is_partial());
    assert_eq!(
        b2_range.terminal_reason.as_deref(),
        Some("body_limit_24_bytes")
    );

    // Verify Exchange 3 missing response stays explicitly representable.
    let d3 = core.read_exchange(ex3.exchange_id).unwrap();
    assert_eq!(d3.summary.status_code, None);
    assert!(!d3.summary.has_response);
    assert_eq!(d3.summary.state, ExchangeState::Failed);
    assert_eq!(
        d3.summary.error_category,
        Some(ErrorCategory::UpstreamConnectFailed)
    );
    assert_eq!(
        d3.summary.terminal_reason.as_deref(),
        Some("connection refused")
    );
    assert_eq!(d3.request.state, MessageState::Complete);
    assert!(d3.response.is_none());

    // Connection survived reopen cleanly.
    let conn_rec = core.read_connection(conn_id).unwrap();
    assert_eq!(conn_rec.state, ConnectionState::Closed);
    assert_eq!(conn_rec.ended_at_ms, Some(5_001_000));

    core.close_project().unwrap();
}

// --- lifecycle invariants, validation & immutability -------------------------

#[test]
fn lifecycle_guards_and_chunk_immutability_are_enforced() {
    let dir = TempDir::new("guards");
    let path = dir.join("guards.wbproj");

    let mut core = WorkbenchCore::new();
    core.create_project(&path).unwrap();

    // Invalid arguments are refused cleanly.
    assert!(matches!(
        core.begin_exchange(&sample_request("", "a.test", "/", 1)),
        Err(ProjectError::InvalidArgument { .. })
    ));
    let mut bad_chunk = sample_request("POST", "a.test", "/", 1);
    bad_chunk.body = Some(NewBody {
        capture_layer: BodyCaptureLayer::SyntheticUnframed,
        expected_len: None,
        chunk_limit: Some(0),
    });
    assert!(matches!(
        core.begin_exchange(&bad_chunk),
        Err(ProjectError::InvalidArgument { .. })
    ));
    bad_chunk.body.as_mut().unwrap().chunk_limit = Some(MAX_BODY_CHUNK_SIZE + 1);
    assert!(matches!(
        core.begin_exchange(&bad_chunk),
        Err(ProjectError::InvalidArgument { .. })
    ));

    // Start valid exchange with streaming request body.
    let mut req = sample_request("POST", "a.test", "/item", 10);
    req.body = Some(NewBody {
        capture_layer: BodyCaptureLayer::SyntheticUnframed,
        expected_len: Some(5),
        chunk_limit: Some(4),
    });
    let ex = core.begin_exchange(&req).unwrap();
    let req_body = ex.request_body_id.unwrap();

    // Invalid response status codes are refused.
    for bad_status in [0u16, 99, 1000] {
        assert!(matches!(
            core.begin_response(
                ex.exchange_id,
                &NewResponse {
                    status_code: bad_status,
                    reason_phrase: None,
                    protocol_version: "HTTP/1.1".to_string(),
                    headers: vec![],
                    fidelity: HeaderFidelity::ParsedFields,
                    recorded_at_ms: 11,
                    body: None,
                },
            ),
            Err(ProjectError::InvalidArgument { .. })
        ));
    }

    // Cannot mark exchange Complete while request message/body is still active.
    assert!(matches!(
        core.finish_exchange(ex.exchange_id, &FinishExchange::complete(Some(12), Some(2))),
        Err(ProjectError::InvalidState { .. })
    ));

    // Append empty slice to active body is a clean no-op, then append real bytes.
    let noop = core.append_body_bytes(req_body, &[]).unwrap();
    assert_eq!(noop.committed_len, 0);
    assert_eq!(noop.chunks_written, 0);
    core.append_body_bytes(req_body, b"hello").unwrap();

    // Finalizing request prevents any further appends (even empty slices) and double finalize.
    core.finish_message(ex.request_revision_id, &FinishMessage::complete())
        .unwrap();
    assert!(matches!(
        core.append_body_bytes(req_body, b"!"),
        Err(ProjectError::InvalidState { .. })
    ));
    assert!(matches!(
        core.append_body_bytes(req_body, &[]),
        Err(ProjectError::InvalidState { .. })
    ));
    assert!(matches!(
        core.finish_message(ex.request_revision_id, &FinishMessage::complete()),
        Err(ProjectError::InvalidState { .. })
    ));

    // Recording a second original response on the same exchange is refused.
    let resp = core
        .begin_response(
            ex.exchange_id,
            &NewResponse {
                status_code: 204,
                reason_phrase: Some("No Content".to_string()),
                protocol_version: "HTTP/1.1".to_string(),
                headers: vec![],
                fidelity: HeaderFidelity::ParsedFields,
                recorded_at_ms: 15,
                body: Some(NewBody::new(BodyCaptureLayer::PostTransferPreContentDecode)),
            },
        )
        .unwrap();
    assert!(matches!(
        core.begin_response(
            ex.exchange_id,
            &NewResponse {
                status_code: 200,
                reason_phrase: None,
                protocol_version: "HTTP/1.1".to_string(),
                headers: vec![],
                fidelity: HeaderFidelity::ParsedFields,
                recorded_at_ms: 16,
                body: None,
            },
        ),
        Err(ProjectError::InvalidState { .. })
    ));

    // Zero-byte body finalizes cleanly to Complete.
    let resp_body = resp.body_id.unwrap();
    core.finish_message(resp.revision_id, &FinishMessage::complete())
        .unwrap();
    let empty_range = core.read_body_range(resp_body, 0, 16).unwrap();
    assert!(empty_range.bytes.is_empty());
    assert_eq!(empty_range.committed_len, 0);
    assert_eq!(empty_range.completeness, BodyCompleteness::Complete);

    core.finish_exchange(
        ex.exchange_id,
        &FinishExchange::complete(Some(20), Some(10)),
    )
    .unwrap();
    core.close_project().unwrap();

    // Even direct SQLite UPDATE against body_chunks is blocked by the immutability trigger.
    let raw = Connection::open(&path).unwrap();
    let err = raw
        .execute(
            "UPDATE body_chunks SET data = X'00000000' WHERE body_id = ?1 AND offset = 0",
            [req_body.as_i64()],
        )
        .unwrap_err();
    assert!(
        err.to_string().contains("immutable"),
        "expected immutability trigger error, got: {err}"
    );
}

// --- separate read connections (ADR 0002) ------------------------------------

#[test]
fn separate_read_connection_reads_live_commits_while_second_writer_is_refused() {
    let dir = TempDir::new("reader");
    let path = dir.join("reader.wbproj");

    let mut core = WorkbenchCore::new();
    core.create_project(&path).unwrap();

    // A second writer is still refused while the project is open.
    assert!(matches!(
        Project::open(&path),
        Err(ProjectError::Busy { .. })
    ));

    // Separate read-only WAL connection succeeds concurrently with the sole writer.
    let reader = core.open_reader().unwrap();
    assert_eq!(reader.exchange_count().unwrap(), 0);

    let mut req = sample_request("POST", "live.test", "/chunks", 100);
    req.body = Some(NewBody {
        capture_layer: BodyCaptureLayer::PostTransferPreContentDecode,
        expected_len: Some(19),
        chunk_limit: Some(8),
    });
    let ex = core.begin_exchange(&req).unwrap();
    let body_id = ex.request_body_id.unwrap();
    core.append_body_bytes(body_id, ORACLE_A).unwrap();
    core.append_body_bytes(body_id, ORACLE_B).unwrap();

    // Reader sees committed chunks immediately while body is still InProgress.
    assert_eq!(reader.exchange_count().unwrap(), 1);
    let mid = reader.read_body_range(body_id, 3, 5).unwrap();
    assert_eq!(mid.bytes, ORACLE_RANGE_3_8);
    assert_eq!(mid.committed_len, 11);
    assert_eq!(mid.completeness, BodyCompleteness::InProgress);
    let partial_tail = reader.read_body_range(body_id, 9, 4).unwrap();
    assert_eq!(partial_tail.bytes, ORACLE_RANGE_9_13_BEFORE_C);
    assert_eq!(partial_tail.committed_len, 11);

    // Writer commits C and finalizes; reader sees the completed state.
    core.append_body_bytes(body_id, ORACLE_C).unwrap();
    core.finish_message(ex.request_revision_id, &FinishMessage::complete())
        .unwrap();
    core.finish_exchange(
        ex.exchange_id,
        &FinishExchange::complete(Some(120), Some(20)),
    )
    .unwrap();

    let after = reader.read_body_range(body_id, 9, 4).unwrap();
    assert_eq!(after.bytes, ORACLE_RANGE_9_13_AFTER_C);
    assert_eq!(after.committed_len, 19);
    assert_eq!(after.completeness, BodyCompleteness::Complete);

    // Closing the reader preserves private sidecars; closing writer checkpoints WAL to 0.
    reader.close().unwrap();
    core.close_project().unwrap();
    assert_eq!(fs::metadata(with_suffix(&path, "-wal")).unwrap().len(), 0);
    for suffix in ["", "-wal", "-shm", LOCK_SUFFIX] {
        assert!(is_user_private(&with_suffix(&path, suffix)).unwrap());
    }
}

// --- Opus crash-boundary regression oracle (cross-process) -------------------

fn verify_oracle_recovery(
    mode: &str,
    kill_child: bool,
    expected_committed_len: u64,
    expected_range_9_13: &[u8],
    expected_interrupted: bool,
) {
    let dir = TempDir::new(mode);
    let path = dir.join("oracle.wbproj");

    let mut helper = spawn_oracle_helper(mode, &path);
    if kill_child {
        // Confirm exclusive lock is held before hard termination.
        assert!(matches!(
            Project::open(&path),
            Err(ProjectError::Busy { .. })
        ));
        helper.child.kill().unwrap();
        let _ = helper.child.wait();
    } else {
        let status = helper.child.wait().unwrap();
        assert!(!status.success(), "crash helper should exit abruptly");
    }

    // Reopen through the normal headless core path (1st recovery open).
    let mut core = WorkbenchCore::new();
    open_core_with_retry(&mut core, &path);

    let report = core.last_recovery_report().unwrap();
    if expected_interrupted {
        assert_eq!(
            report,
            RecoveryReport {
                connections_interrupted: 1,
                exchanges_interrupted: 1,
                revisions_interrupted: 1,
                bodies_interrupted: 1,
            },
            "{mode}: exact orphaned active counts must be marked interrupted"
        );
    } else {
        assert_eq!(
            report,
            RecoveryReport::default(),
            "{mode}: already-terminal records must not be marked interrupted"
        );
    }

    let check_state = |core: &mut WorkbenchCore, pass: &str| {
        assert_eq!(core.snapshot().exchange_count, 2, "{mode} ({pass})");
        let list = core
            .list_exchanges(ListOrder::Ascending, None, None)
            .unwrap();
        assert_eq!(list.len(), 2, "{mode} ({pass})");
        assert_eq!(list[0].id.as_i64(), helper.ids.ex1);
        assert_eq!(list[0].seq, 1);
        assert_eq!(list[1].id.as_i64(), helper.ids.ex2);
        assert_eq!(list[1].seq, 2);

        // Already-closed sibling connection stays Closed; active sibling recovers.
        let closed_conn = core
            .read_connection(list[0].connection_id.unwrap())
            .unwrap();
        assert_eq!(closed_conn.id.as_i64(), helper.ids.closed_conn);
        assert_eq!(closed_conn.state, ConnectionState::Closed);

        let target_conn = core
            .read_connection(list[1].connection_id.unwrap())
            .unwrap();
        assert_eq!(target_conn.id.as_i64(), helper.ids.active_conn);
        assert_eq!(
            target_conn.state,
            if expected_interrupted {
                ConnectionState::Interrupted
            } else {
                ConnectionState::Closed
            },
            "{mode} ({pass}): active connection state"
        );

        // Sibling Exchange #1 remains completely intact and Complete.
        let d1 = core.read_exchange(list[0].id).unwrap();
        assert_eq!(d1.summary.state, ExchangeState::Complete);
        assert_eq!(d1.request.state, MessageState::Complete);
        let r1 = d1.response.expect("sibling exchange has response");
        assert_eq!(r1.state, MessageState::Complete);
        let r1_body = r1.body.expect("sibling response has body");
        assert_eq!(r1_body.completeness, BodyCompleteness::Complete);
        assert_eq!(
            core.read_body_range(r1_body.id, 0, 16).unwrap().bytes,
            &[0xDE, 0xAD, 0x00, 0xBE, 0xEF, 0xFF]
        );

        // Exchange #2: already-complete request direction stays Complete!
        let d2 = core.read_exchange(list[1].id).unwrap();
        assert_eq!(d2.request.state, MessageState::Complete);
        let d2_req_body = d2.request.body.expect("ex2 request body");
        assert_eq!(d2_req_body.completeness, BodyCompleteness::Complete);
        assert_eq!(
            core.read_body_range(d2_req_body.id, 0, 16).unwrap().bytes,
            b"REQ2DONE"
        );

        // Exchange #2 response & exchange state match the crash boundary oracle.
        let expected_ex_state = if expected_interrupted {
            ExchangeState::Interrupted
        } else {
            ExchangeState::Complete
        };
        let expected_msg_state = if expected_interrupted {
            MessageState::Interrupted
        } else {
            MessageState::Complete
        };
        let expected_body_state = if expected_interrupted {
            BodyCompleteness::Interrupted
        } else {
            BodyCompleteness::Complete
        };
        assert_eq!(d2.summary.state, expected_ex_state, "{mode} ({pass})");
        let r2 = d2.response.expect("ex2 has response");
        assert_eq!(r2.state, expected_msg_state, "{mode} ({pass})");
        assert_eq!(
            r2.headers,
            vec![
                HeaderField::text("X-Oracle", "first"),
                HeaderField::text("X-Oracle", "second"),
            ]
        );
        if expected_interrupted {
            assert_eq!(
                d2.summary.error_category,
                Some(ErrorCategory::CrashRecovery)
            );
            assert_eq!(
                d2.summary.terminal_reason.as_deref(),
                Some(RECOVERY_INTERRUPTED_REASON)
            );
            assert_eq!(r2.error_category, Some(ErrorCategory::CrashRecovery));
            assert_eq!(
                r2.terminal_reason.as_deref(),
                Some(RECOVERY_INTERRUPTED_REASON)
            );
        } else {
            assert_eq!(d2.summary.error_category, None);
            assert_eq!(r2.error_category, None);
        }

        let r2_body = r2.body.expect("ex2 response body");
        assert_eq!(r2_body.id.as_i64(), helper.ids.resp_body);
        assert_eq!(
            r2_body.committed_len, expected_committed_len,
            "{mode} ({pass})"
        );
        assert_eq!(r2_body.expected_len, Some(19));
        assert_eq!(r2_body.completeness, expected_body_state, "{mode} ({pass})");

        // Oracle byte ranges [3, 8) and [9, 13).
        let r_3_8 = core.read_body_range(r2_body.id, 3, 5).unwrap();
        assert_eq!(r_3_8.bytes, ORACLE_RANGE_3_8, "{mode} ({pass}): [3,8)");
        assert_eq!(r_3_8.committed_len, expected_committed_len);
        assert_eq!(r_3_8.completeness, expected_body_state);

        let r_9_13 = core.read_body_range(r2_body.id, 9, 4).unwrap();
        assert_eq!(r_9_13.bytes, expected_range_9_13, "{mode} ({pass}): [9,13)");
        assert_eq!(r_9_13.committed_len, expected_committed_len);
        assert_eq!(r_9_13.completeness, expected_body_state);

        // Appending to a recovered interrupted (or completed) body is refused.
        assert!(matches!(
            core.append_body_bytes(r2_body.id, b"late"),
            Err(ProjectError::InvalidState { .. })
        ));
    };

    check_state(&mut core, "first reopen");
    core.close_project().unwrap();

    // Second reopen: repeated recovery is a no-op and preserves every terminal
    // outcome and committed byte identically.
    core.open_project(&path).unwrap();
    assert_eq!(
        core.last_recovery_report(),
        Some(RecoveryReport::default()),
        "{mode}: second reopen must report zero newly interrupted records"
    );
    check_state(&mut core, "second reopen");

    // A fresh exchange recorded after recovery continues monotonic seq cleanly.
    let ex3 = core
        .begin_exchange(&sample_request("GET", "after-recovery.test", "/ok", 9_999))
        .unwrap();
    assert_eq!(ex3.seq, 3);
    core.finish_message(ex3.request_revision_id, &FinishMessage::complete())
        .unwrap();
    core.finish_exchange(
        ex3.exchange_id,
        &FinishExchange::complete(Some(10_005), Some(6)),
    )
    .unwrap();
    core.close_project().unwrap();

    core.open_project(&path).unwrap();
    assert_eq!(core.snapshot().exchange_count, 3);
    core.close_project().unwrap();
}

#[test]
fn crash_before_c_commit_recovers_11_bytes_and_interrupted_state() {
    verify_oracle_recovery("exit-before-c", false, 11, ORACLE_RANGE_9_13_BEFORE_C, true);
}

#[test]
fn crash_with_uncommitted_c_transaction_discards_c_and_recovers_11_bytes() {
    verify_oracle_recovery("uncommitted-c", false, 11, ORACLE_RANGE_9_13_BEFORE_C, true);
}

#[test]
fn hard_kill_before_c_commit_recovers_11_bytes_and_interrupted_state() {
    verify_oracle_recovery("kill-before-c", true, 11, ORACLE_RANGE_9_13_BEFORE_C, true);
}

#[test]
fn crash_after_c_commit_while_active_recovers_19_bytes_and_interrupted_state() {
    verify_oracle_recovery(
        "exit-after-c-active",
        false,
        19,
        ORACLE_RANGE_9_13_AFTER_C,
        true,
    );
}

#[test]
fn crash_after_terminal_commit_preserves_19_bytes_and_complete_state() {
    verify_oracle_recovery(
        "exit-after-terminal",
        false,
        19,
        ORACLE_RANGE_9_13_AFTER_C,
        false,
    );
}

// --- integrity detection on corrupted chunk contiguity -----------------------

#[test]
fn body_range_read_detects_corrupted_chunk_gap() {
    let dir = TempDir::new("gap-integrity");
    let path = dir.join("gap.wbproj");

    let mut core = WorkbenchCore::new();
    core.create_project(&path).unwrap();
    let mut req = sample_request("POST", "gap.test", "/data", 10);
    req.body = Some(NewBody {
        capture_layer: BodyCaptureLayer::SyntheticUnframed,
        expected_len: Some(11),
        chunk_limit: Some(8),
    });
    let ex = core.begin_exchange(&req).unwrap();
    let body_id = ex.request_body_id.unwrap();
    core.append_body_bytes(body_id, ORACLE_A).unwrap();
    core.append_body_bytes(body_id, ORACLE_B).unwrap();
    core.finish_message(ex.request_revision_id, &FinishMessage::complete())
        .unwrap();
    core.finish_exchange(ex.exchange_id, &FinishExchange::complete(Some(15), Some(5)))
        .unwrap();
    core.close_project().unwrap();

    // Corrupt the database directly by deleting the first chunk behind the core's back.
    {
        let raw = Connection::open(&path).unwrap();
        raw.execute(
            "DELETE FROM body_chunks WHERE body_id = ?1 AND offset = 0",
            [body_id.as_i64()],
        )
        .unwrap();
    }

    core.open_project(&path).unwrap();
    assert!(matches!(
        core.read_body_range(body_id, 0, 11),
        Err(ProjectError::Integrity { .. })
    ));
    core.close_project().unwrap();
}

#[test]
fn interrupting_active_exchange_preserves_complete_sibling_direction_and_committed_prefix() {
    let dir = TempDir::new("explicit-interrupt");
    let path = dir.join("interrupt.wbproj");

    let mut core = WorkbenchCore::new();
    core.create_project(&path).unwrap();

    let mut req = sample_request("POST", "origin.test", "/upload", 1_000);
    req.body = Some(NewBody {
        capture_layer: BodyCaptureLayer::PostTransferPreContentDecode,
        expected_len: Some(4),
        chunk_limit: Some(4),
    });
    let ex = core.begin_exchange(&req).unwrap();
    let req_body = ex.request_body_id.unwrap();
    core.append_body_bytes(req_body, b"DONE").unwrap();
    core.finish_message(ex.request_revision_id, &FinishMessage::complete())
        .unwrap();

    let resp = core
        .begin_response(
            ex.exchange_id,
            &NewResponse {
                status_code: 200,
                reason_phrase: Some("OK".to_string()),
                protocol_version: "HTTP/1.1".to_string(),
                headers: vec![HeaderField::text("Content-Length", "19")],
                fidelity: HeaderFidelity::ParsedFields,
                recorded_at_ms: 1_010,
                body: Some(NewBody {
                    capture_layer: BodyCaptureLayer::PostTransferPreContentDecode,
                    expected_len: Some(19),
                    chunk_limit: Some(8),
                }),
            },
        )
        .unwrap();
    let resp_body = resp.body_id.unwrap();
    core.append_body_bytes(resp_body, ORACLE_A).unwrap();
    core.append_body_bytes(resp_body, ORACLE_B).unwrap();

    // Interrupting the exchange atomically interrupts the still-active response
    // direction & body while keeping the already-complete request direction Complete.
    core.finish_exchange(
        ex.exchange_id,
        &FinishExchange {
            outcome: TerminalOutcome::Interrupted,
            ended_at_ms: Some(1_050),
            duration_ms: Some(50),
            error_category: Some(ErrorCategory::UpstreamDisconnected),
            reason: Some("upstream_eof".to_string()),
        },
    )
    .unwrap();

    // Re-finalizing an already-terminal exchange is refused.
    assert!(matches!(
        core.finish_exchange(
            ex.exchange_id,
            &FinishExchange::complete(Some(1_060), Some(60))
        ),
        Err(ProjectError::InvalidState { .. })
    ));

    core.close_project().unwrap();
    core.open_project(&path).unwrap();
    assert_eq!(core.last_recovery_report(), Some(RecoveryReport::default()));

    let detail = core.read_exchange(ex.exchange_id).unwrap();
    assert_eq!(detail.summary.state, ExchangeState::Interrupted);
    assert_eq!(
        detail.summary.error_category,
        Some(ErrorCategory::UpstreamDisconnected)
    );
    assert_eq!(detail.request.state, MessageState::Complete);
    assert_eq!(
        core.read_body_meta(req_body).unwrap().completeness,
        BodyCompleteness::Complete
    );
    let r = detail.response.unwrap();
    assert_eq!(r.state, MessageState::Interrupted);
    assert_eq!(r.error_category, Some(ErrorCategory::UpstreamDisconnected));
    let range = core.read_body_range(resp_body, 3, 5).unwrap();
    assert_eq!(range.bytes, ORACLE_RANGE_3_8);
    assert_eq!(range.committed_len, 11);
    assert_eq!(range.completeness, BodyCompleteness::Interrupted);
    assert_eq!(range.terminal_reason.as_deref(), Some("upstream_eof"));
    core.close_project().unwrap();
}

#[test]
fn live_backup_restores_only_committed_ranges_and_recovers_on_first_open() {
    let dir = TempDir::new("live-backup");
    let mut core = WorkbenchCore::new();
    let source = dir.join("source");
    fs::write(
        &source,
        include_bytes!("fixtures/c63b915-saved-filter-v3.wbproj"),
    )
    .unwrap();
    let id = core.open_project(&source).unwrap().id;
    let mut request = sample_request("POST", "local.test", "/stream", 123);
    request.body = Some(NewBody {
        capture_layer: BodyCaptureLayer::PostTransferPreContentDecode,
        expected_len: Some(19),
        chunk_limit: Some(4),
    });
    let exchange = core.begin_exchange(&request).unwrap();
    let body = exchange.request_body_id.unwrap();
    core.append_body_bytes(body, ORACLE_A).unwrap();
    core.append_body_bytes(body, ORACLE_B).unwrap();
    let saved = core
        .save_annotation(
            &id,
            exchange.exchange_id,
            workbench_core::Annotation {
                color: Some(workbench_core::AnnotationColor::Blue),
                note: "At the backup boundary".into(),
            },
        )
        .unwrap()
        .stored
        .unwrap();
    let backup = dir.join("backup");
    core.open_reader().unwrap().backup_to(&backup).unwrap();
    core.append_body_bytes(body, ORACLE_C).unwrap();
    core.save_annotation(
        &id,
        exchange.exchange_id,
        workbench_core::Annotation::default(),
    )
    .unwrap();
    core.remove_history_filter("IPv6 success").unwrap();

    let original = fs::read(&backup).unwrap();
    let destination = dir.join("restored");
    workbench_core::restore_backup(&backup, &destination).unwrap();
    assert!(is_user_private(&destination).unwrap());
    assert!(is_user_private(&backup).unwrap());
    assert_eq!(fs::read(&backup).unwrap(), original);

    let restored = Project::open(&destination).unwrap();
    assert_eq!(restored.info().id, core.open_reader().unwrap().info().id);
    assert_eq!(restored.recovery_report().exchanges_interrupted, 1);
    assert_eq!(
        restored.read_annotation(exchange.exchange_id).unwrap(),
        Some(saved.clone())
    );
    assert_eq!(
        restored.saved_history_filters().unwrap(),
        [workbench_core::project::SavedHistoryFilter {
            name: "IPv6 success".into(),
            query: "  HOST = [::1] And status = 200  ".into(),
            grammar_version: 1,
        }]
    );
    let history = restored
        .list_exchanges(ListOrder::Ascending, None, None)
        .unwrap();
    assert_eq!(history.len(), 2);
    assert_eq!(history[0].path, "/synthetic-v3");
    let original_body = restored
        .read_exchange(history[0].id)
        .unwrap()
        .request
        .body
        .unwrap();
    assert_eq!(
        restored
            .read_body_range(original_body.id, 0, 6)
            .unwrap()
            .bytes,
        [0, 255, 65, 128, 0, 90]
    );
    let range = restored.read_body_range(body, 3, 20).unwrap();
    assert_eq!(range.committed_len, 11);
    assert_eq!(range.bytes, [ORACLE_A, ORACLE_B].concat()[3..]);
    assert_eq!(range.completeness, BodyCompleteness::Interrupted);
    assert_eq!(
        range.terminal_reason.as_deref(),
        Some(RECOVERY_INTERRUPTED_REASON)
    );
    restored.close().unwrap();
    let reopened = Project::open(&destination).unwrap();
    assert_eq!(reopened.recovery_report(), RecoveryReport::default());
    assert_eq!(
        reopened.read_annotation(exchange.exchange_id).unwrap(),
        Some(saved)
    );
    assert!(
        core.read_annotation(exchange.exchange_id)
            .unwrap()
            .is_none()
    );
    assert!(core.saved_history_filters().unwrap().is_empty());
    let live = core.read_body_range(body, 0, 19).unwrap();
    assert_eq!(live.bytes, [ORACLE_A, ORACLE_B, ORACLE_C].concat());
    assert_eq!(live.completeness, BodyCompleteness::InProgress);
}

#[test]
fn backup_validates_chunk_boundaries_and_blob_lengths_across_bodies() {
    let dir = TempDir::new("backup-ranges");
    let source = dir.join("source");
    Project::create(&source).unwrap().close().unwrap();
    let raw = Connection::open(&source).unwrap();
    // Keep the format's columns and keys but omit the chunk CHECKs so
    // integrity_check alone cannot reject the malformed bounds or lengths.
    raw.execute_batch(
        "DROP TABLE body_chunks;
         CREATE TABLE body_chunks (
             body_id INTEGER NOT NULL REFERENCES bodies(id), offset INTEGER NOT NULL,
             end_offset INTEGER NOT NULL, data BLOB NOT NULL,
             PRIMARY KEY (body_id, offset)
         ) STRICT, WITHOUT ROWID;
         INSERT INTO bodies (id, capture_layer, committed_len, expected_len, completeness, chunk_limit)
         VALUES (3, 'synthetic_unframed', 2, 8, 'in_progress', 4),
                (5, 'synthetic_unframed', 0, 8, 'in_progress', 4),
                (7, 'synthetic_unframed', 0, 8, 'in_progress', 4),
                (9, 'synthetic_unframed', 0, 8, 'in_progress', 4);
         INSERT INTO body_chunks VALUES (3, 0, 2, x'00ff');",
    ).unwrap();
    drop(raw);
    let project = Project::open(&source).unwrap();
    let reader = project.open_reader().unwrap();
    let mut raw = Connection::open(&source).unwrap();
    let target = dir.join("backup");
    for (case, committed, chunks, valid) in [
        ("empty", 0, &[][..], true),
        ("prefix", 4, &[(0, 2, 2), (2, 4, 2)], true),
        ("missing chunks", 4, &[], false),
        ("leading gap", 4, &[(2, 4, 2)], false),
        ("interior gap", 4, &[(0, 1, 1), (2, 4, 2)], false),
        ("overlap", 4, &[(0, 3, 3), (2, 4, 2)], false),
        ("short prefix", 5, &[(0, 4, 4)], false),
        ("past committed end", 3, &[(0, 4, 4)], false),
        ("empty chunk", 0, &[(0, 0, 0)], false),
        ("reversed bounds", 2, &[(0, -1, 1), (1, 2, 1)], false),
        ("wrong blob length", 2, &[(0, 2, 1)], false),
    ] {
        let tx = raw.transaction().unwrap();
        tx.execute("DELETE FROM body_chunks WHERE body_id = 7", [])
            .unwrap();
        tx.execute(
            "UPDATE bodies SET committed_len = ?1 WHERE id = 7",
            [committed],
        )
        .unwrap();
        for &(start, end, length) in chunks {
            tx.execute(
                "INSERT INTO body_chunks VALUES (7, ?1, ?2, zeroblob(?3))",
                [start, end, length],
            )
            .unwrap();
        }
        tx.commit().unwrap();
        let result = reader.backup_to(&target);
        if valid {
            result.unwrap_or_else(|e| panic!("{case}: {e}"));
            fs::remove_file(&target).unwrap();
        } else {
            assert!(
                matches!(
                    result,
                    Err(ProjectError::NotAProject {
                        reason: "stored body chunks do not cover their committed ranges",
                        ..
                    })
                ),
                "{case}: {result:?}"
            );
            assert!(!target.exists(), "{case} was published");
        }
    }
}
