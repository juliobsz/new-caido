//! Bounded M2.2 baseline verification probe for failed body append through
//! `WorkbenchCore` + `WriterThread` using connection-local `PRAGMA max_page_count`.
//!
//! Exercises the real product HTTP/1.1 capture session on `main@3594b2d`, a
//! disposable SQLite project in `temp_dir`, and a single owned loopback origin.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc as std_mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::{
    BodyCompleteness, CaptureConfig, CaptureError, ConnectionState, CoreNotification,
    DEFAULT_BODY_CHUNK_SIZE, ErrorCategory, ExchangeState, ListOrder, ListenerState, MessageState,
    WorkbenchCore,
};

const IO_TIMEOUT: Duration = Duration::from_secs(5);
const WAIT_TIMEOUT: Duration = Duration::from_secs(5);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "wb-m22-probe-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn deterministic_chunk(seed: u8, len: usize) -> Vec<u8> {
    (0..len)
        .map(|i| seed.wrapping_add(((i * 31 + 7) & 0xff) as u8))
        .collect()
}

fn read_http_head(stream: &mut TcpStream) -> std::io::Result<(String, Vec<(String, String)>)> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        if buf.len() >= 16 * 1024 {
            return Err(std::io::Error::new(ErrorKind::InvalidData, "head too large"));
        }
        if stream.read(&mut byte)? == 0 {
            return Err(std::io::Error::new(ErrorKind::UnexpectedEof, "eof in head"));
        }
        buf.push(byte[0]);
    }
    let head = String::from_utf8(buf).map_err(|e| std::io::Error::new(ErrorKind::InvalidData, e))?;
    let mut lines = head.trim_end_matches("\r\n").split("\r\n");
    let start_line = lines.next().unwrap_or_default().to_owned();
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(n, v)| (n.trim().to_owned(), v.trim().to_owned()))
        .collect();
    Ok((start_line, headers))
}

fn accept_bounded(listener: &TcpListener) -> std::io::Result<TcpStream> {
    listener.set_nonblocking(true)?;
    let deadline = Instant::now() + IO_TIMEOUT;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false)?;
                stream.set_read_timeout(Some(IO_TIMEOUT))?;
                stream.set_write_timeout(Some(IO_TIMEOUT))?;
                return Ok(stream);
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(e),
        }
    }
}

fn connect_bounded(addr: SocketAddr) -> std::io::Result<TcpStream> {
    let stream = TcpStream::connect_timeout(&addr, IO_TIMEOUT)?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    Ok(stream)
}

fn wait_for_port_release(addr: SocketAddr, timeout: Duration) -> Option<Duration> {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if let Ok(listener) = TcpListener::bind(addr) {
            drop(listener);
            return Some(start.elapsed());
        }
        thread::sleep(Duration::from_millis(10));
    }
    None
}

fn wait_until<F: FnMut() -> bool>(timeout: Duration, mut pred: F) -> bool {
    let start = Instant::now();
    while start.elapsed() < timeout {
        if pred() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    pred()
}

fn read_all_body_bytes(core: &WorkbenchCore, body_id: crate::BodyId) -> Vec<u8> {
    let meta = core.read_body_meta(body_id).unwrap();
    let mut out = Vec::with_capacity(meta.committed_len as usize);
    let mut offset = 0u64;
    while offset < meta.committed_len {
        let range = core
            .read_body_range(body_id, offset, DEFAULT_BODY_CHUNK_SIZE)
            .unwrap();
        assert!(!range.bytes.is_empty());
        offset += range.bytes.len() as u64;
        out.extend_from_slice(&range.bytes);
    }
    out
}

fn sqlite_page_metrics(conn: &rusqlite::Connection) -> (String, i64, i64, i64, i64) {
    let version: String = conn
        .query_row("SELECT sqlite_version()", [], |r| r.get(0))
        .unwrap();
    let page_size: i64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0)).unwrap();
    let page_count: i64 = conn
        .query_row("PRAGMA page_count", [], |r| r.get(0))
        .unwrap();
    let freelist_count: i64 = conn
        .query_row("PRAGMA freelist_count", [], |r| r.get(0))
        .unwrap();
    let max_page_count: i64 = conn
        .query_row("PRAGMA max_page_count", [], |r| r.get(0))
        .unwrap();
    (
        version,
        page_size,
        page_count,
        freelist_count,
        max_page_count,
    )
}

/// Computes and sets a dynamic `PRAGMA max_page_count` cap on the open
/// project's writer connection so one 64 KiB body chunk commits and the next
/// 64 KiB body chunk fails with `SQLITE_FULL` (13).
fn configure_one_chunk_page_cap(core: &mut WorkbenchCore) -> (i64, i64, i64) {
    let conn = core
        .project_connection_mut()
        .expect("project writer connection available before capture");
    let (version, page_size, base_pages, freelist, default_max) = sqlite_page_metrics(conn);
    let usable_per_overflow = (page_size - 4) as usize;
    let pages_per_chunk = DEFAULT_BODY_CHUNK_SIZE.div_ceil(usable_per_overflow) as i64;
    // Allow 1 full 64 KiB chunk plus small headroom for metadata/index pages,
    // while strictly preventing a 2nd 64 KiB chunk (~pages_per_chunk more pages).
    let target_cap = base_pages + pages_per_chunk + 4;
    let applied_cap: i64 = conn
        .query_row(&format!("PRAGMA max_page_count = {target_cap}"), [], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(applied_cap, target_cap);
    eprintln!(
        "[probe] sqlite={version} page_size={page_size} base_pages={base_pages} freelist={freelist} default_max={default_max} pages_per_64k={pages_per_chunk} applied_max_page_count={applied_cap}"
    );
    (page_size, base_pages, applied_cap)
}

/// Primary M2.2 baseline probe (3 x 64 KiB stream):
/// - Chunk 1 (64 KiB) commits cleanly.
/// - Chunk 2 (64 KiB) hits `SQLITE_FULL` in `WriterThread::AppendBody`.
/// - Chunk 3 (64 KiB) arrives after `failed = true`, so `pump_response_body`
///   observes `append_body` returning `Err` and writes terminal `Failed / StorageError`.
///
/// Captures concrete state BEFORE Stop (both before and after `poll_capture_events`),
/// AFTER explicit Stop (still open), AFTER close + reopen, and AFTER starting a
/// fresh capture session on the reopened project.
#[test]
fn probe_max_page_count_mid_stream_failure_before_and_after_stop_reopen() {
    let dir = TempDir::new("mid-stream-3chunks");
    let path = dir.0.join("probe.wbproj");

    let mut core = WorkbenchCore::new();
    core.create_project(&path).unwrap();
    let (_page_size, _base_pages, applied_cap) = configure_one_chunk_page_cap(&mut core);

    let session = core.start_capture(CaptureConfig::loopback(0)).unwrap();
    let listener_addr = session.bind_addr;
    let _ = core.drain_notifications();
    eprintln!(
        "[probe:3chunk] started session={} addr={listener_addr}",
        session.session_id
    );

    let chunk1 = deterministic_chunk(0x10, DEFAULT_BODY_CHUNK_SIZE);
    let chunk2 = deterministic_chunk(0x50, DEFAULT_BODY_CHUNK_SIZE);
    let chunk3 = deterministic_chunk(0x90, DEFAULT_BODY_CHUNK_SIZE);
    let total_len = chunk1.len() + chunk2.len() + chunk3.len();

    let (send_chunk2_tx, send_chunk2_rx) = std_mpsc::channel::<()>();
    let (send_chunk3_tx, send_chunk3_rx) = std_mpsc::channel::<()>();

    let origin_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin_addr = origin_listener.local_addr().unwrap();
    let c1_origin = chunk1.clone();
    let c2_origin = chunk2.clone();
    let c3_origin = chunk3.clone();

    let origin_thread = thread::spawn(move || -> (bool, String) {
        let mut stream = accept_bounded(&origin_listener).expect("origin accept");
        let (start_line, _headers) = read_http_head(&mut stream).expect("origin read req");
        assert!(start_line.starts_with("GET /stream-3 HTTP/1.1"));

        let head = format!(
            "HTTP/1.1 200 OK\r\n\
             Content-Type: application/octet-stream\r\n\
             Content-Length: {total_len}\r\n\
             Connection: close\r\n\r\n"
        );
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(&c1_origin).unwrap();
        stream.flush().unwrap();

        send_chunk2_rx.recv_timeout(WAIT_TIMEOUT).unwrap();
        stream.write_all(&c2_origin).unwrap();
        stream.flush().unwrap();

        send_chunk3_rx.recv_timeout(WAIT_TIMEOUT).unwrap();
        let c3_res = stream.write_all(&c3_origin).and_then(|()| stream.flush());
        match c3_res {
            Ok(()) => (true, "chunk3 write ok".to_string()),
            Err(e) => (false, format!("chunk3 write err: {e}")),
        }
    });

    let client_thread = thread::spawn(move || -> (String, Vec<u8>, Option<String>) {
        let mut client = connect_bounded(listener_addr).expect("client connect");
        write!(
            client,
            "GET http://{origin_addr}/stream-3 HTTP/1.1\r\nHost: {origin_addr}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        client.flush().unwrap();
        let (status_line, _headers) = read_http_head(&mut client).expect("client read head");
        let mut body = Vec::new();
        let mut buf = [0u8; 16384];
        let mut read_err = None;
        loop {
            match client.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => body.extend_from_slice(&buf[..n]),
                Err(e) => {
                    read_err = Some(format!("{:?}: {e}", e.kind()));
                    break;
                }
            }
        }
        (status_line, body, read_err)
    });

    // Wait until Chunk 1 (64 KiB) is durably committed in SQLite.
    assert!(
        wait_until(WAIT_TIMEOUT, || {
            let Ok(reader) = core.open_reader() else {
                return false;
            };
            let Ok(rows) = reader.list_exchanges(ListOrder::Descending, Some(5), None) else {
                return false;
            };
            let Some(first) = rows.first() else {
                return false;
            };
            let Ok(detail) = reader.read_exchange(first.id) else {
                return false;
            };
            detail
                .response
                .and_then(|r| r.body)
                .is_some_and(|b| b.committed_len == DEFAULT_BODY_CHUNK_SIZE as u64)
        }),
        "chunk 1 did not commit within timeout"
    );

    let pages_after_c1: i64 = core
        .open_reader()
        .unwrap()
        .connection_mut()
        .query_row("PRAGMA page_count", [], |r| r.get(0))
        .unwrap();
    eprintln!(
        "[probe:3chunk] after chunk1 commit: page_count={pages_after_c1} (cap={applied_cap})"
    );

    // Trigger Chunk 2 -> hits SQLITE_FULL in WriterThread -> triggers fatal_shutdown.
    send_chunk2_tx.send(()).unwrap();

    // Wait for the OS listening socket to actually be released by run_accept_loop's
    // fatal_shutdown path — BEFORE calling core.poll_capture_events().
    let released_in = wait_for_port_release(listener_addr, WAIT_TIMEOUT)
        .expect("listener socket should be dropped immediately by fatal_shutdown");

    // STATE A: After SQLITE_FULL & TCP listener drop, BEFORE poll_capture_events().
    let snap_before_poll = core.snapshot();
    eprintln!(
        "[probe:3chunk][STATE A before poll_capture_events] port_rebindable_in={released_in:?} listener={:?} listener_error={:?} status_line={:?}",
        snap_before_poll.listener,
        snap_before_poll.listener_error,
        snap_before_poll.status_line
    );
    assert!(matches!(
        snap_before_poll.listener,
        ListenerState::Listening {
            session_id: 1,
            bind_addr
        } if bind_addr == listener_addr
    ));
    assert_eq!(snap_before_poll.listener_error, None);

    // STATE B: Call poll_capture_events() (what desktop's CaptureWake watcher calls).
    let had_events = core.poll_capture_events();
    let snap_after_poll = core.snapshot();
    let notes_after_poll = core.drain_notifications();
    let start_while_failed = core.start_capture(CaptureConfig::loopback(0));
    eprintln!(
        "[probe:3chunk][STATE B after poll_capture_events] had_events={had_events} listener={:?} listener_error={:?} status_line={:?} notifications={:?} start_capture_err={:?}",
        snap_after_poll.listener,
        snap_after_poll.listener_error,
        snap_after_poll.status_line,
        notes_after_poll.notifications,
        start_while_failed.as_ref().err()
    );
    assert!(had_events);
    // KEY BASELINE FINDING: listener_state() STILL reports Listening even though
    // the TCP socket is already closed/rebindable and SessionFailed was received!
    assert!(matches!(
        snap_after_poll.listener,
        ListenerState::Listening {
            session_id: 1,
            bind_addr
        } if bind_addr == listener_addr
    ));
    assert!(
        snap_after_poll
            .listener_error
            .as_deref()
            .is_some_and(|m| m.contains("Capture persistence error:") && m.contains("full"))
    );
    assert!(matches!(
        start_while_failed,
        Err(CaptureError::AlreadyRunning { bind_addr }) if bind_addr == listener_addr
    ));
    assert!(notes_after_poll.notifications.iter().any(|n| matches!(
        n,
        CoreNotification::ListenerFailed { session_id: 1, message } if message.contains("full")
    )));

    // Inspect DB before Chunk 3 arrives (stream still open while drain_timeout hasn't expired).
    let db_mid = {
        let reader = core.open_reader().unwrap();
        let rows = reader.list_exchanges(ListOrder::Descending, Some(5), None).unwrap();
        let ex = &rows[0];
        let detail = reader.read_exchange(ex.id).unwrap();
        let conn = reader.read_connection(ex.connection_id.unwrap()).unwrap();
        (ex.clone(), detail, conn)
    };
    eprintln!(
        "[probe:3chunk][STATE B DB before chunk3] ex.state={:?} ex.cat={:?} resp.state={:?} body={:?} conn.state={:?}",
        db_mid.0.state,
        db_mid.0.error_category,
        db_mid.1.response.as_ref().map(|r| r.state),
        db_mid.1.response.as_ref().and_then(|r| r.body.as_ref()),
        db_mid.2.state
    );

    // Send Chunk 3 so pump_response_body observes writer.is_failed() == true.
    send_chunk3_tx.send(()).unwrap();
    let origin_res = origin_thread.join().unwrap();
    let (client_status, client_body, client_err) = client_thread.join().unwrap();
    eprintln!(
        "[probe:3chunk] origin={origin_res:?} client_status={client_status:?} client_body_len={} client_read_err={client_err:?}",
        client_body.len()
    );

    // Wait briefly for finish_exchange + finish_connection commits to land on WriterThread.
    assert!(wait_until(WAIT_TIMEOUT, || {
        core.poll_capture_events();
        let Ok(reader) = core.open_reader() else {
            return false;
        };
        let Ok(rows) = reader.list_exchanges(ListOrder::Descending, Some(5), None) else {
            return false;
        };
        rows.first().is_some_and(|r| r.state.is_terminal())
    }));

    // STATE C: After Chunk 3 failure path committed, STILL BEFORE explicit stop_capture().
    let connect_after_drop = TcpStream::connect_timeout(&listener_addr, Duration::from_secs(3));
    assert!(connect_after_drop.is_err());
    let snap_before_stop = core.snapshot();
    let (ex_before_stop, detail_before_stop, conn_before_stop, pages_before_stop) = {
        let mut reader = core.open_reader().unwrap();
        let rows = reader.list_exchanges(ListOrder::Descending, Some(5), None).unwrap();
        let ex = rows[0].clone();
        let detail = reader.read_exchange(ex.id).unwrap();
        let conn = reader.read_connection(ex.connection_id.unwrap()).unwrap();
        let pages: i64 = reader
            .connection_mut()
            .query_row("PRAGMA page_count", [], |r| r.get(0))
            .unwrap();
        (ex, detail, conn, pages)
    };
    eprintln!(
        "[probe:3chunk][STATE C before explicit Stop] connect_after_drop={:?} listener={:?} listener_error={:?} ex.state={:?} ex.cat={:?} ex.reason={:?} req.state={:?} resp.state={:?} resp.cat={:?} resp.reason={:?} body={:?} conn.state={:?} page_count={pages_before_stop}",
        connect_after_drop.as_ref().err().map(|e| e.kind()),
        snap_before_stop.listener,
        snap_before_stop.listener_error,
        ex_before_stop.state,
        ex_before_stop.error_category,
        ex_before_stop.terminal_reason,
        detail_before_stop.request.state,
        detail_before_stop.response.as_ref().map(|r| r.state),
        detail_before_stop.response.as_ref().and_then(|r| r.error_category),
        detail_before_stop.response.as_ref().and_then(|r| r.terminal_reason.as_deref()),
        detail_before_stop.response.as_ref().and_then(|r| r.body.as_ref()),
        conn_before_stop.state,
    );
    assert!(matches!(
        snap_before_stop.listener,
        ListenerState::Listening { session_id: 1, .. }
    ));
    assert_eq!(ex_before_stop.state, ExchangeState::Failed);
    assert_eq!(ex_before_stop.error_category, Some(ErrorCategory::StorageError));
    let resp_before_stop = detail_before_stop.response.as_ref().unwrap();
    assert_eq!(resp_before_stop.state, MessageState::Failed);
    assert_eq!(resp_before_stop.error_category, Some(ErrorCategory::StorageError));
    let body_before_stop = resp_before_stop.body.as_ref().unwrap();
    assert_eq!(body_before_stop.completeness, BodyCompleteness::Failed);
    assert_eq!(body_before_stop.committed_len, DEFAULT_BODY_CHUNK_SIZE as u64);
    assert_eq!(body_before_stop.expected_len, Some(total_len as u64));

    // STATE D: Explicit Stop (project stays open).
    let _ = core.drain_notifications();
    let stop_report = core.stop_capture().unwrap().expect("listener was running");
    let snap_after_stop = core.snapshot();
    let notes_after_stop = core.drain_notifications();
    let cap_after_stop: i64 = core
        .project_connection_mut()
        .unwrap()
        .query_row("PRAGMA max_page_count", [], |r| r.get(0))
        .unwrap();
    eprintln!(
        "[probe:3chunk][STATE D after explicit Stop] stop_report={stop_report:?} listener={:?} listener_error={:?} status_line={:?} notifications={:?} max_page_count_still={cap_after_stop}",
        snap_after_stop.listener,
        snap_after_stop.listener_error,
        snap_after_stop.status_line,
        notes_after_stop.notifications,
    );
    assert_eq!(stop_report.session_id, 1);
    assert_eq!(stop_report.bind_addr, listener_addr);
    assert!(stop_report.write_error.as_deref().is_some_and(|e| e.contains("full")));
    assert_eq!(snap_after_stop.listener, ListenerState::Stopped);
    assert!(snap_after_stop.listener_error.is_some());
    assert_eq!(cap_after_stop, applied_cap);
    // Note: finish_stop_capture emits ListenerFailed a second time alongside ListenerStopped.
    assert!(notes_after_stop.notifications.iter().any(|n| matches!(
        n,
        CoreNotification::ListenerFailed { session_id: 1, .. }
    )));
    assert!(notes_after_stop.notifications.iter().any(|n| matches!(
        n,
        CoreNotification::ListenerStopped { session_id: 1, .. }
    )));

    // Verify exact committed prefix before close.
    let prefix_before_close = read_all_body_bytes(&core, body_before_stop.id);
    assert_eq!(prefix_before_close, chunk1);

    // STATE E: Close and reopen in a fresh WorkbenchCore.
    let close_res = core.close_project();
    eprintln!("[probe:3chunk][STATE E close_project] result={close_res:?}");
    close_res.expect("close_project should succeed despite max_page_count cap");
    drop(core);

    let mut reopened = WorkbenchCore::new();
    reopened.open_project(&path).unwrap();
    let recovery = reopened.last_recovery_report().unwrap();
    let reopened_max_pages: i64 = reopened
        .project_connection_mut()
        .unwrap()
        .query_row("PRAGMA max_page_count", [], |r| r.get(0))
        .unwrap();
    let rows_reopened = reopened
        .list_exchanges(ListOrder::Ascending, Some(10), None)
        .unwrap();
    assert_eq!(rows_reopened.len(), 1);
    let ex_reopened = &rows_reopened[0];
    let detail_reopened = reopened.read_exchange(ex_reopened.id).unwrap();
    let conn_reopened = reopened
        .read_connection(ex_reopened.connection_id.unwrap())
        .unwrap();
    let resp_reopened = detail_reopened.response.as_ref().unwrap();
    let body_reopened = resp_reopened.body.as_ref().unwrap();
    let chunks_reopened = reopened.list_body_chunks(body_reopened.id).unwrap();
    let prefix_reopened = read_all_body_bytes(&reopened, body_reopened.id);
    eprintln!(
        "[probe:3chunk][STATE E after reopen] recovery={recovery:?} reopened_max_page_count={reopened_max_pages} ex.state={:?} ex.cat={:?} ex.reason={:?} resp.state={:?} body={:?} chunks={chunks_reopened:?} conn.state={:?} prefix_matches={}",
        ex_reopened.state,
        ex_reopened.error_category,
        ex_reopened.terminal_reason,
        resp_reopened.state,
        body_reopened,
        conn_reopened.state,
        prefix_reopened == chunk1
    );
    assert_eq!(ex_reopened.state, ExchangeState::Failed);
    assert_eq!(ex_reopened.error_category, Some(ErrorCategory::StorageError));
    assert_eq!(resp_reopened.state, MessageState::Failed);
    assert_eq!(body_reopened.completeness, BodyCompleteness::Failed);
    assert_eq!(body_reopened.committed_len, DEFAULT_BODY_CHUNK_SIZE as u64);
    assert!(!chunks_reopened.is_empty());
    assert!(
        chunks_reopened
            .iter()
            .all(|c| c.len <= DEFAULT_BODY_CHUNK_SIZE)
    );
    assert_eq!(
        chunks_reopened.iter().map(|c| c.len as u64).sum::<u64>(),
        DEFAULT_BODY_CHUNK_SIZE as u64
    );
    assert_eq!(prefix_reopened, chunk1);
    assert!(reopened_max_pages > applied_cap);

    // STATE F: Start a new capture session after recovery and record a 128 KiB exchange.
    let session2 = reopened.start_capture(CaptureConfig::loopback(0)).unwrap();
    let addr2 = session2.bind_addr;
    let recovery_payload = deterministic_chunk(0xCC, DEFAULT_BODY_CHUNK_SIZE * 2);
    let payload_for_origin = recovery_payload.clone();
    let origin2 = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin2_addr = origin2.local_addr().unwrap();
    let origin2_thread = thread::spawn(move || {
        let mut s = accept_bounded(&origin2).unwrap();
        let _ = read_http_head(&mut s).unwrap();
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
            payload_for_origin.len()
        );
        s.write_all(head.as_bytes()).unwrap();
        s.write_all(&payload_for_origin).unwrap();
        s.flush().unwrap();
    });

    let mut client2 = connect_bounded(addr2).unwrap();
    write!(
        client2,
        "GET http://{origin2_addr}/after-recovery HTTP/1.1\r\nHost: {origin2_addr}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    client2.flush().unwrap();
    let (status2, _h2) = read_http_head(&mut client2).unwrap();
    let mut got2 = Vec::new();
    client2.read_to_end(&mut got2).unwrap();
    origin2_thread.join().unwrap();
    assert_eq!(status2, "HTTP/1.1 200 OK");
    assert_eq!(got2, recovery_payload);

    let stop2 = reopened.stop_capture().unwrap().unwrap();
    eprintln!("[probe:3chunk][STATE F new session after recovery] stop2={stop2:?}");
    assert!(stop2.drained_cleanly);
    assert_eq!(stop2.write_error, None);

    let rows_final = reopened
        .list_exchanges(ListOrder::Ascending, Some(10), None)
        .unwrap();
    assert_eq!(rows_final.len(), 2);
    assert_eq!(rows_final[1].seq, 2);
    assert_eq!(rows_final[1].path, "/after-recovery");
    assert_eq!(rows_final[1].state, ExchangeState::Complete);
    let detail2 = reopened.read_exchange(rows_final[1].id).unwrap();
    let body2 = detail2.response.unwrap().body.unwrap();
    assert_eq!(body2.completeness, BodyCompleteness::Complete);
    assert_eq!(body2.committed_len, recovery_payload.len() as u64);
    assert_eq!(read_all_body_bytes(&reopened, body2.id), recovery_payload);
}

/// Secondary M2.2 baseline probe (2 x 64 KiB stream where the FINAL chunk fails):
/// - Chunk 1 (64 KiB) commits cleanly.
/// - Chunk 2 (64 KiB) is the LAST chunk before origin EOF and fails in
///   `WriterThread::AppendBody` with `SQLITE_FULL` (13).
/// - Because `CaptureWriter::append_body` is fire-and-forget (only checks
///   `self.is_failed()` BEFORE enqueuing and does not await commit),
///   `pump_response_body` sees `Ok(())`, sees origin EOF, and enqueues
///   `FinishMessage(Complete)` + `FinishExchange(Complete)` right behind the
///   failing `AppendBody`!
#[test]
fn probe_max_page_count_final_chunk_failure_behavior() {
    let dir = TempDir::new("final-chunk-2chunks");
    let path = dir.0.join("probe-final.wbproj");

    let mut core = WorkbenchCore::new();
    core.create_project(&path).unwrap();
    let (_page_size, _base_pages, _applied_cap) = configure_one_chunk_page_cap(&mut core);

    let session = core.start_capture(CaptureConfig::loopback(0)).unwrap();
    let listener_addr = session.bind_addr;

    let chunk1 = deterministic_chunk(0x21, DEFAULT_BODY_CHUNK_SIZE);
    let chunk2 = deterministic_chunk(0x62, DEFAULT_BODY_CHUNK_SIZE);
    let total_len = chunk1.len() + chunk2.len();

    let (send_chunk2_tx, send_chunk2_rx) = std_mpsc::channel::<()>();
    let origin_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin_addr = origin_listener.local_addr().unwrap();
    let c1_origin = chunk1.clone();
    let c2_origin = chunk2.clone();

    let origin_thread = thread::spawn(move || {
        let mut stream = accept_bounded(&origin_listener).unwrap();
        let _ = read_http_head(&mut stream).unwrap();
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {total_len}\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(&c1_origin).unwrap();
        stream.flush().unwrap();

        send_chunk2_rx.recv_timeout(WAIT_TIMEOUT).unwrap();
        stream.write_all(&c2_origin).unwrap();
        stream.flush().unwrap();
    });

    let client_thread = thread::spawn(move || -> (String, Vec<u8>, Option<String>) {
        let mut client = connect_bounded(listener_addr).unwrap();
        write!(
            client,
            "GET http://{origin_addr}/stream-2 HTTP/1.1\r\nHost: {origin_addr}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        client.flush().unwrap();
        let (status_line, _headers) = read_http_head(&mut client).unwrap();
        let mut body = Vec::new();
        let mut read_err = None;
        if let Err(e) = client.read_to_end(&mut body) {
            read_err = Some(format!("{:?}: {e}", e.kind()));
        }
        (status_line, body, read_err)
    });

    // Wait for Chunk 1 commit.
    assert!(wait_until(WAIT_TIMEOUT, || {
        let Ok(reader) = core.open_reader() else {
            return false;
        };
        let Ok(rows) = reader.list_exchanges(ListOrder::Descending, Some(5), None) else {
            return false;
        };
        let Some(first) = rows.first() else {
            return false;
        };
        reader
            .read_exchange(first.id)
            .ok()
            .and_then(|d| d.response)
            .and_then(|r| r.body)
            .is_some_and(|b| b.committed_len == DEFAULT_BODY_CHUNK_SIZE as u64)
    }));

    // Send final Chunk 2 and let origin close cleanly.
    send_chunk2_tx.send(()).unwrap();
    origin_thread.join().unwrap();
    let (client_status, client_body, client_err) = client_thread.join().unwrap();

    // Wait for port drop & terminal exchange state before Stop.
    let released_in = wait_for_port_release(listener_addr, WAIT_TIMEOUT);
    assert!(wait_until(WAIT_TIMEOUT, || {
        core.poll_capture_events();
        core.listener_error().is_some()
    }));
    let snap_before_stop = core.snapshot();
    let (ex_before_stop, detail_before_stop) = {
        let reader = core.open_reader().unwrap();
        let rows = reader.list_exchanges(ListOrder::Descending, Some(5), None).unwrap();
        let ex = rows[0].clone();
        let detail = reader.read_exchange(ex.id).unwrap();
        (ex, detail)
    };
    eprintln!(
        "[probe:2chunk][BEFORE STOP] port_released_in={released_in:?} client_status={client_status:?} client_len={} client_err={client_err:?} listener={:?} listener_error={:?} ex.state={:?} ex.cat={:?} resp.state={:?} body={:?}",
        client_body.len(),
        snap_before_stop.listener,
        snap_before_stop.listener_error,
        ex_before_stop.state,
        ex_before_stop.error_category,
        detail_before_stop.response.as_ref().map(|r| r.state),
        detail_before_stop.response.as_ref().and_then(|r| r.body.as_ref()),
    );

    let stop_report = core.stop_capture().unwrap().unwrap();
    let rows_after_stop = core
        .list_exchanges(ListOrder::Descending, Some(5), None)
        .unwrap();
    let detail_after_stop = core.read_exchange(rows_after_stop[0].id).unwrap();
    let body_after_stop = detail_after_stop.response.as_ref().unwrap().body.as_ref().unwrap();
    eprintln!(
        "[probe:2chunk][AFTER STOP] stop_report={stop_report:?} ex.state={:?} ex.cat={:?} resp.state={:?} body={body_after_stop:?}",
        rows_after_stop[0].state,
        rows_after_stop[0].error_category,
        detail_after_stop.response.as_ref().map(|r| r.state),
    );

    // Close & reopen to verify what survives on disk.
    core.close_project().unwrap();
    drop(core);

    let mut reopened = WorkbenchCore::new();
    reopened.open_project(&path).unwrap();
    let recovery = reopened.last_recovery_report().unwrap();
    let rows_reopened = reopened
        .list_exchanges(ListOrder::Descending, Some(5), None)
        .unwrap();
    let detail_reopened = reopened.read_exchange(rows_reopened[0].id).unwrap();
    let body_reopened = detail_reopened.response.as_ref().unwrap().body.as_ref().unwrap();
    let prefix = read_all_body_bytes(&reopened, body_reopened.id);
    eprintln!(
        "[probe:2chunk][AFTER REOPEN] recovery={recovery:?} ex.state={:?} resp.state={:?} body={body_reopened:?} prefix_len={} matches_chunk1={}",
        rows_reopened[0].state,
        detail_reopened.response.as_ref().map(|r| r.state),
        prefix.len(),
        prefix == chunk1
    );

    // Document observed baseline behavior:
    // SessionFailed + write_error DID fire with SQLITE_FULL, yet committed_len
    // is 65536 while expected_len is 131072!
    assert!(stop_report.write_error.as_deref().is_some_and(|e| e.contains("full")));
    assert_eq!(body_reopened.committed_len, DEFAULT_BODY_CHUNK_SIZE as u64);
    assert_eq!(body_reopened.expected_len, Some(total_len as u64));
    assert_eq!(prefix, chunk1);
}

/// Contrast probe:
/// 1) Starting a 2nd session after Stop WITHOUT reopening still carries the
///    connection-local `max_page_count` cap, so another 64 KiB append fails again.
/// 2) Setting `PRAGMA query_only = ON` models total write unavailability (even
///    initial metadata / terminal updates fail with SQLITE_READONLY), contrasting
///    with `max_page_count` where small terminal-state UPDATEs still succeed.
#[test]
fn probe_stop_without_reopen_and_query_only_total_write_contrast() {
    // Part 1: Stop without reopen retains connection-local max_page_count.
    {
        let dir = TempDir::new("no-reopen");
        let path = dir.0.join("no-reopen.wbproj");
        let mut core = WorkbenchCore::new();
        core.create_project(&path).unwrap();
        let (_ps, _bp, cap) = configure_one_chunk_page_cap(&mut core);

        let s1 = core.start_capture(CaptureConfig::loopback(0)).unwrap();
        let payload_2x = deterministic_chunk(0x44, DEFAULT_BODY_CHUNK_SIZE * 2);
        let p_origin = payload_2x.clone();
        let origin1 = TcpListener::bind("127.0.0.1:0").unwrap();
        let o1_addr = origin1.local_addr().unwrap();
        let t1 = thread::spawn(move || {
            let mut s = accept_bounded(&origin1).unwrap();
            let _ = read_http_head(&mut s).unwrap();
            write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                p_origin.len()
            )
            .unwrap();
            s.write_all(&p_origin).unwrap();
            s.flush().unwrap();
        });
        let mut c1 = connect_bounded(s1.bind_addr).unwrap();
        write!(
            c1,
            "GET http://{o1_addr}/s1 HTTP/1.1\r\nHost: {o1_addr}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        c1.flush().unwrap();
        let mut sink = Vec::new();
        let _ = c1.read_to_end(&mut sink);
        t1.join().unwrap();
        let r1 = core.stop_capture().unwrap().unwrap();
        assert!(r1.write_error.as_deref().is_some_and(|e| e.contains("full")));

        // Start session 2 WITHOUT reopening: same SQLite Connection still has cap.
        let s2 = core.start_capture(CaptureConfig::loopback(0)).unwrap();
        assert_eq!(s2.session_id, 2);
        assert_eq!(core.listener_error(), None); // Cleared by start_capture!
        let payload_1x = deterministic_chunk(0x77, DEFAULT_BODY_CHUNK_SIZE);
        let p2_origin = payload_1x.clone();
        let origin2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let o2_addr = origin2.local_addr().unwrap();
        let t2 = thread::spawn(move || {
            let mut s = accept_bounded(&origin2).unwrap();
            let _ = read_http_head(&mut s).unwrap();
            write!(
                s,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                p2_origin.len()
            )
            .unwrap();
            s.write_all(&p2_origin).unwrap();
            s.flush().unwrap();
        });
        let mut c2 = connect_bounded(s2.bind_addr).unwrap();
        write!(
            c2,
            "GET http://{o2_addr}/s2 HTTP/1.1\r\nHost: {o2_addr}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        c2.flush().unwrap();
        let mut sink2 = Vec::new();
        let _ = c2.read_to_end(&mut sink2);
        t2.join().unwrap();
        let r2 = core.stop_capture().unwrap().unwrap();
        let cap_still: i64 = core
            .project_connection_mut()
            .unwrap()
            .query_row("PRAGMA max_page_count", [], |r| r.get(0))
            .unwrap();
        eprintln!(
            "[probe:no-reopen] session2 without reopen: stop_report={r2:?} cap_still={cap_still} (initial cap={cap})"
        );
        assert_eq!(cap_still, cap);
        assert!(r2.write_error.as_deref().is_some_and(|e| e.contains("full")));
    }

    // Part 2: Total write unavailability contrast (`PRAGMA query_only = ON`).
    {
        let dir = TempDir::new("query-only");
        let path = dir.0.join("query-only.wbproj");
        let mut core = WorkbenchCore::new();
        core.create_project(&path).unwrap();
        core.project_connection_mut()
            .unwrap()
            .execute_batch("PRAGMA query_only = ON;")
            .unwrap();

        let s = core.start_capture(CaptureConfig::loopback(0)).unwrap();
        let mut client = connect_bounded(s.bind_addr).unwrap();
        let _ = write!(
            client,
            "GET http://127.0.0.1:9/ro HTTP/1.1\r\nHost: 127.0.0.1:9\r\nConnection: close\r\n\r\n"
        );
        let _ = client.flush();
        let mut buf = Vec::new();
        let _ = client.read_to_end(&mut buf);

        let released_in = wait_for_port_release(s.bind_addr, WAIT_TIMEOUT);
        assert!(wait_until(WAIT_TIMEOUT, || {
            core.poll_capture_events();
            core.listener_error().is_some()
        }));
        let snap_before_stop = core.snapshot();
        let stop_report = core.stop_capture().unwrap().unwrap();
        let count = core.exchange_count().unwrap();
        eprintln!(
            "[probe:query-only] port_released_in={released_in:?} client_bytes={} before_stop.listener={:?} before_stop.err={:?} stop_report={stop_report:?} exchanges={count}",
            buf.len(),
            snap_before_stop.listener,
            snap_before_stop.listener_error,
        );
        assert!(matches!(
            snap_before_stop.listener,
            ListenerState::Listening { session_id: 1, .. }
        ));
        assert!(
            snap_before_stop
                .listener_error
                .as_deref()
                .is_some_and(|e| e.contains("readonly"))
        );
        assert_eq!(count, 0);

        // Close still succeeds (check what close_project does under query_only=ON!).
        let close_res = core.close_project();
        eprintln!("[probe:query-only] close_project under query_only=ON: {close_res:?}");
    }
}

/// Stalled-stream probe: Chunk 1 (64 KiB) commits, Chunk 2 (64 KiB) fails with
/// `SQLITE_FULL`, and origin stalls (never sends Chunk 3) past `drain_timeout`
/// and explicit `stop_capture()`. Verifies whether the orphaned exchange,
/// response, body, and connection remain `Active`/`Streaming`/`InProgress`
/// across Stop until reopen recovery.
#[test]
fn probe_max_page_count_stalled_stream_before_and_after_stop_reopen() {
    let dir = TempDir::new("stalled-after-fail");
    let path = dir.0.join("probe-stalled.wbproj");

    let mut core = WorkbenchCore::new();
    core.create_project(&path).unwrap();
    let (_page_size, _base_pages, _applied_cap) = configure_one_chunk_page_cap(&mut core);

    let config = CaptureConfig {
        drain_timeout: Duration::from_millis(200),
        ..CaptureConfig::loopback(0)
    };
    let session = core.start_capture(config).unwrap();
    let listener_addr = session.bind_addr;

    let chunk1 = deterministic_chunk(0x31, DEFAULT_BODY_CHUNK_SIZE);
    let chunk2 = deterministic_chunk(0x72, DEFAULT_BODY_CHUNK_SIZE);
    let total_len = DEFAULT_BODY_CHUNK_SIZE * 3;

    let (send_chunk2_tx, send_chunk2_rx) = std_mpsc::channel::<()>();
    let (release_origin_tx, release_origin_rx) = std_mpsc::channel::<()>();
    let origin_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin_addr = origin_listener.local_addr().unwrap();
    let c1_origin = chunk1.clone();
    let c2_origin = chunk2.clone();

    let origin_thread = thread::spawn(move || {
        let mut stream = accept_bounded(&origin_listener).unwrap();
        let _ = read_http_head(&mut stream).unwrap();
        let head = format!(
            "HTTP/1.1 200 OK\r\nContent-Length: {total_len}\r\nConnection: close\r\n\r\n"
        );
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(&c1_origin).unwrap();
        stream.flush().unwrap();

        send_chunk2_rx.recv_timeout(WAIT_TIMEOUT).unwrap();
        stream.write_all(&c2_origin).unwrap();
        stream.flush().unwrap();

        // Hold upstream socket open without sending Chunk 3 until test finishes Stop.
        let _ = release_origin_rx.recv_timeout(WAIT_TIMEOUT);
    });

    let client_thread = thread::spawn(move || -> (String, usize, Option<String>) {
        let mut client = connect_bounded(listener_addr).unwrap();
        write!(
            client,
            "GET http://{origin_addr}/stalled HTTP/1.1\r\nHost: {origin_addr}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        client.flush().unwrap();
        let (status_line, _headers) = read_http_head(&mut client).unwrap();
        let mut body = Vec::new();
        let mut read_err = None;
        if let Err(e) = client.read_to_end(&mut body) {
            read_err = Some(format!("{:?}: {e}", e.kind()));
        }
        (status_line, body.len(), read_err)
    });

    assert!(wait_until(WAIT_TIMEOUT, || {
        let Ok(reader) = core.open_reader() else {
            return false;
        };
        let Ok(rows) = reader.list_exchanges(ListOrder::Descending, Some(5), None) else {
            return false;
        };
        rows.first()
            .and_then(|r| reader.read_exchange(r.id).ok())
            .and_then(|d| d.response)
            .and_then(|r| r.body)
            .is_some_and(|b| b.committed_len == DEFAULT_BODY_CHUNK_SIZE as u64)
    }));

    send_chunk2_tx.send(()).unwrap();
    let released_in = wait_for_port_release(listener_addr, WAIT_TIMEOUT);
    assert!(wait_until(WAIT_TIMEOUT, || {
        core.poll_capture_events();
        core.listener_error().is_some()
    }));

    // Wait past drain_timeout (200ms) while origin is still stalled, then call explicit Stop.
    thread::sleep(Duration::from_millis(350));
    let snap_before_stop = core.snapshot();
    let stop_report = core.stop_capture().unwrap().unwrap();
    let _ = release_origin_tx.send(());
    origin_thread.join().unwrap();
    let client_res = client_thread.join().unwrap();

    let rows_after_stop = core
        .list_exchanges(ListOrder::Descending, Some(5), None)
        .unwrap();
    let ex_after_stop = &rows_after_stop[0];
    let detail_after_stop = core.read_exchange(ex_after_stop.id).unwrap();
    let conn_after_stop = core
        .read_connection(ex_after_stop.connection_id.unwrap())
        .unwrap();
    let body_after_stop = detail_after_stop.response.as_ref().unwrap().body.as_ref().unwrap();
    eprintln!(
        "[probe:stalled][AFTER STOP] port_released_in={released_in:?} client={client_res:?} before_stop.listener={:?} stop_report={stop_report:?} ex.state={:?} ex.cat={:?} resp.state={:?} body={body_after_stop:?} conn.state={:?}",
        snap_before_stop.listener,
        ex_after_stop.state,
        ex_after_stop.error_category,
        detail_after_stop.response.as_ref().map(|r| r.state),
        conn_after_stop.state,
    );
    assert!(!stop_report.drained_cleanly);
    assert!(stop_report.write_error.as_deref().is_some_and(|e| e.contains("full")));
    assert_eq!(ex_after_stop.state, ExchangeState::Active);
    assert_eq!(detail_after_stop.response.as_ref().unwrap().state, MessageState::Streaming);
    assert_eq!(body_after_stop.completeness, BodyCompleteness::InProgress);
    assert_eq!(body_after_stop.committed_len, DEFAULT_BODY_CHUNK_SIZE as u64);
    assert_eq!(conn_after_stop.state, ConnectionState::Active);

    // Close and reopen -> startup recovery converts Active/Streaming/InProgress to Interrupted.
    core.close_project().unwrap();
    drop(core);

    let mut reopened = WorkbenchCore::new();
    reopened.open_project(&path).unwrap();
    let recovery = reopened.last_recovery_report().unwrap();
    let rows_reopened = reopened
        .list_exchanges(ListOrder::Descending, Some(5), None)
        .unwrap();
    let ex_reopened = &rows_reopened[0];
    let detail_reopened = reopened.read_exchange(ex_reopened.id).unwrap();
    let conn_reopened = reopened
        .read_connection(ex_reopened.connection_id.unwrap())
        .unwrap();
    let body_reopened = detail_reopened.response.as_ref().unwrap().body.as_ref().unwrap();
    let prefix = read_all_body_bytes(&reopened, body_reopened.id);
    eprintln!(
        "[probe:stalled][AFTER REOPEN] recovery={recovery:?} ex.state={:?} ex.cat={:?} ex.reason={:?} resp.state={:?} body={body_reopened:?} conn.state={:?} prefix_matches={}",
        ex_reopened.state,
        ex_reopened.error_category,
        ex_reopened.terminal_reason,
        detail_reopened.response.as_ref().map(|r| r.state),
        conn_reopened.state,
        prefix == chunk1,
    );
    assert_eq!(recovery.connections_interrupted, 1);
    assert_eq!(recovery.exchanges_interrupted, 1);
    assert_eq!(recovery.revisions_interrupted, 1);
    assert_eq!(recovery.bodies_interrupted, 1);
    assert_eq!(ex_reopened.state, ExchangeState::Interrupted);
    assert_eq!(ex_reopened.error_category, Some(ErrorCategory::CrashRecovery));
    assert_eq!(
        ex_reopened.terminal_reason.as_deref(),
        Some(crate::RECOVERY_INTERRUPTED_REASON)
    );
    assert_eq!(body_reopened.completeness, BodyCompleteness::Interrupted);
    assert_eq!(conn_reopened.state, ConnectionState::Interrupted);
    assert_eq!(prefix, chunk1);
}
