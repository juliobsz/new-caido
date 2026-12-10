//! M2.2 interruption tests for the real HTTP/1.1 capture session
//! (`docs/specs/capture.md`): slow consumers and storage, failed writes
//! (injected and real `SQLITE_FULL`), client and origin disconnects, and
//! Stop, project close and shutdown mid-stream, followed by rebind, a fresh
//! session and reopen. Every case uses owned loopback endpoints, explicit
//! raw-TCP HTTP/1.1 clients and a disposable project directory.

use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use super::{CaptureConfig, DEFAULT_STORAGE_STALL_TIMEOUT, StopCause, StorageFaults};
use crate::project::{
    BodyCompleteness, ConnectionState, DEFAULT_BODY_CHUNK_SIZE, ErrorCategory, ExchangeDetail,
    ExchangeId, ExchangeState, ListOrder, MessageState, RECOVERY_INTERRUPTED_REASON,
};
use crate::{CoreNotification, ListenerState, WorkbenchCore};

const IO_TIMEOUT: Duration = Duration::from_secs(10);
const WAIT: Duration = Duration::from_secs(15);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "wb-m22-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn project(&self) -> PathBuf {
        self.0.join("m22.wbproj")
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Deterministic body byte at `offset`.
fn pattern(offset: usize) -> u8 {
    (offset.wrapping_mul(31).wrapping_add(offset >> 9) % 251) as u8
}

fn pattern_bytes(start: usize, len: usize) -> Vec<u8> {
    (start..start + len).map(pattern).collect()
}

fn wait_until(mut pred: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + WAIT;
    while Instant::now() < deadline {
        if pred() {
            return true;
        }
        thread::sleep(Duration::from_millis(10));
    }
    pred()
}

fn read_head(stream: &mut TcpStream) -> std::io::Result<String> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte)? == 0 {
            return Err(std::io::Error::new(ErrorKind::UnexpectedEof, "eof in head"));
        }
        buf.push(byte[0]);
        assert!(buf.len() < 16 * 1024, "head too large");
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

/// Reads until EOF or error, returning the bytes received.
fn read_to_end_lossy(stream: &mut TcpStream) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        match stream.read(&mut buf) {
            Ok(0) | Err(_) => return out,
            Ok(n) => out.extend_from_slice(&buf[..n]),
        }
    }
}

fn read_exact_len(stream: &mut TcpStream, len: usize) -> Vec<u8> {
    let mut out = vec![0u8; len];
    stream.read_exact(&mut out).unwrap();
    out
}

/// One owned loopback origin that accepts a single connection, reads the
/// request head and hands the stream to `serve`.
fn spawn_origin<F>(serve: F) -> (SocketAddr, JoinHandle<()>)
where
    F: FnOnce(TcpStream) + Send + 'static,
{
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let handle = thread::spawn(move || {
        listener.set_nonblocking(true).unwrap();
        let deadline = Instant::now() + IO_TIMEOUT;
        let mut stream = loop {
            match listener.accept() {
                Ok((s, _)) => break s,
                Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                    thread::sleep(Duration::from_millis(5));
                }
                Err(e) => panic!("origin accept: {e}"),
            }
        };
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        stream.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
        read_head(&mut stream).unwrap();
        serve(stream);
    });
    (addr, handle)
}

fn response_head(len: usize) -> String {
    format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {len}\r\nConnection: close\r\n\r\n"
    )
}

/// Origin that sends a complete `len`-byte pattern body.
fn full_body_origin(len: usize) -> (SocketAddr, JoinHandle<()>) {
    spawn_origin(move |mut s| {
        s.write_all(response_head(len).as_bytes()).unwrap();
        for start in (0..len).step_by(64 * 1024) {
            let n = (len - start).min(64 * 1024);
            if s.write_all(&pattern_bytes(start, n)).is_err() {
                return;
            }
        }
        let _ = s.flush();
    })
}

/// Sends `GET http://origin/path` through the listener and returns the stream
/// positioned after the response head.
fn client_get(listener: SocketAddr, origin: SocketAddr, path: &str) -> (TcpStream, String) {
    let mut c = TcpStream::connect_timeout(&listener, IO_TIMEOUT).unwrap();
    c.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
    c.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
    write!(
        c,
        "GET http://{origin}{path} HTTP/1.1\r\nHost: {origin}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    c.flush().unwrap();
    let head = read_head(&mut c).unwrap();
    (c, head)
}

fn start(core: &mut WorkbenchCore, config: CaptureConfig) -> SocketAddr {
    core.start_capture(config).unwrap().bind_addr
}

fn newest(core: &WorkbenchCore) -> ExchangeDetail {
    let page = core
        .list_exchanges(ListOrder::Descending, Some(1), None)
        .unwrap();
    core.read_exchange(page[0].id).unwrap()
}

fn detail_by_path(core: &WorkbenchCore, path: &str) -> ExchangeDetail {
    let page = core
        .list_exchanges(ListOrder::Ascending, Some(100), None)
        .unwrap();
    let row = page
        .iter()
        .find(|r| r.path == path)
        .unwrap_or_else(|| panic!("no exchange with path {path}"));
    core.read_exchange(row.id).unwrap()
}

/// Reads an exchange through a separate WAL reader while capture owns the writer.
fn read_live(core: &WorkbenchCore, id: ExchangeId) -> ExchangeDetail {
    core.open_reader().unwrap().read_exchange(id).unwrap()
}

fn wait_for_terminal(core: &WorkbenchCore, path: &str) -> ExchangeDetail {
    let mut last = None;
    let done = wait_until(|| {
        let reader = core.open_reader().unwrap();
        let page = reader
            .list_exchanges(ListOrder::Ascending, Some(100), None)
            .unwrap();
        match page.iter().find(|r| r.path == path) {
            Some(row) if row.state.is_terminal() => {
                last = Some(reader.read_exchange(row.id).unwrap());
                true
            }
            _ => false,
        }
    });
    assert!(done, "exchange {path} never reached a terminal state");
    last.unwrap()
}

/// Margin for scheduling and socket delays on top of the watchdog's bound.
const WATCHDOG_MARGIN: Duration = Duration::from_secs(5);

/// How long a test fixture waits for an exchange's storage, and so its
/// delivery, to make progress before it reports a stall. The capture
/// session's watchdog (`CaptureWriter::await_progress`) checks successive
/// [`DEFAULT_STORAGE_STALL_TIMEOUT`] windows and fails only after a whole
/// window without progress. One commit early in a window therefore buys
/// nearly another full window, so a healthy session can pause delivery for
/// just under two windows. Waiting two windows plus a margin lets the
/// product declare a genuine stall first; the test then fails on the
/// truncated delivery or terminal state, not on its own clock.
const STORAGE_PROGRESS_WAIT: Duration =
    Duration::from_secs(2 * DEFAULT_STORAGE_STALL_TIMEOUT.as_secs() + WATCHDOG_MARGIN.as_secs());
const _: () = assert!(
    STORAGE_PROGRESS_WAIT.as_millis()
        >= 2 * DEFAULT_STORAGE_STALL_TIMEOUT.as_millis() + WATCHDOG_MARGIN.as_millis()
);

/// Upper bound on a whole progress wait, so storage that keeps creeping
/// forward cannot hold a test indefinitely.
const STORAGE_PROGRESS_CAP: Duration = Duration::from_secs(180);

/// Durable progress of one exchange: committed response body bytes, then
/// whether its terminal state is recorded. Both only ever move forward.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
struct StorageProgress {
    committed: u64,
    terminal: bool,
}

/// Polls `poll` until it yields a value. Fails if the reported progress ever
/// goes backwards, stops advancing for `stall`, or the whole wait exceeds
/// `cap`. Slow storage that keeps committing never trips the stall bound.
fn wait_while_progressing<T>(
    stall: Duration,
    cap: Duration,
    mut poll: impl FnMut() -> (StorageProgress, Option<T>),
) -> Result<T, String> {
    let start = Instant::now();
    let mut best = StorageProgress::default();
    let mut since = Instant::now();
    loop {
        let (now, done) = poll();
        if now < best {
            return Err(format!(
                "storage progress went backwards: {best:?} -> {now:?}"
            ));
        }
        if let Some(value) = done {
            return Ok(value);
        }
        if now > best {
            best = now;
            since = Instant::now();
        }
        if since.elapsed() >= stall {
            return Err(format!(
                "storage made no progress for {stall:?} (last {best:?}, waited {:?})",
                start.elapsed()
            ));
        }
        if start.elapsed() >= cap {
            return Err(format!(
                "storage still progressing after the {cap:?} cap (last {best:?})"
            ));
        }
        thread::sleep(Duration::from_millis(10));
    }
}

/// Waits for the exchange at `path` to reach a terminal state for as long as
/// its committed response bytes or state keep advancing (see
/// [`wait_while_progressing`]).
fn wait_for_terminal_while_progressing(
    core: &WorkbenchCore,
    path: &str,
    stall: Duration,
) -> Result<ExchangeDetail, String> {
    wait_while_progressing(stall, STORAGE_PROGRESS_CAP, || {
        let reader = core.open_reader().unwrap();
        let page = reader
            .list_exchanges(ListOrder::Ascending, Some(100), None)
            .unwrap();
        let Some(row) = page.iter().find(|r| r.path == path) else {
            return (StorageProgress::default(), None);
        };
        let detail = reader.read_exchange(row.id).unwrap();
        let progress = StorageProgress {
            committed: detail
                .response
                .as_ref()
                .and_then(|r| r.body.as_ref())
                .map_or(0, |b| b.committed_len),
            terminal: row.state.is_terminal(),
        };
        let done = progress.terminal.then_some(detail);
        (progress, done)
    })
}

/// How a client's read loop ended.
#[derive(Debug, PartialEq, Eq)]
enum ReadEnd {
    /// The peer closed the stream.
    Eof,
    /// No byte arrived within the socket read timeout.
    TimedOut,
    /// Any other I/O error, such as a reset.
    Failed(ErrorKind),
}

/// Reads until the stream ends and reports how it ended, so a client read
/// timeout is never mistaken for the end of the body.
fn read_to_end_checked(stream: &mut TcpStream) -> (Vec<u8>, ReadEnd) {
    let mut out = Vec::new();
    let mut buf = [0u8; 16 * 1024];
    loop {
        match stream.read(&mut buf) {
            Ok(0) => return (out, ReadEnd::Eof),
            Ok(n) => out.extend_from_slice(&buf[..n]),
            Err(err) if err.kind() == ErrorKind::Interrupted => {}
            Err(err) if matches!(err.kind(), ErrorKind::TimedOut | ErrorKind::WouldBlock) => {
                return (out, ReadEnd::TimedOut);
            }
            Err(err) => return (out, ReadEnd::Failed(err.kind())),
        }
    }
}

fn committed_bytes(core: &WorkbenchCore, detail: &ExchangeDetail) -> Vec<u8> {
    let body = detail.response.as_ref().unwrap().body.as_ref().unwrap();
    let reader = core.open_reader().unwrap();
    let mut out = Vec::new();
    while (out.len() as u64) < body.committed_len {
        let range = reader
            .read_body_range(body.id, out.len() as u64, DEFAULT_BODY_CHUNK_SIZE)
            .unwrap();
        assert!(!range.bytes.is_empty());
        out.extend_from_slice(&range.bytes);
    }
    out
}

fn assert_rebinds(addr: SocketAddr) {
    assert!(
        wait_until(|| TcpListener::bind(addr).is_ok()),
        "{addr} was not released"
    );
}

fn listener_failures(core: &mut WorkbenchCore) -> usize {
    core.drain_notifications()
        .notifications
        .iter()
        .filter(|n| matches!(n, CoreNotification::ListenerFailed { .. }))
        .count()
}

// --- storage failures ---------------------------------------------------------

/// Regression for the merged M2.1 defect Gemini reproduced: the final body
/// append failed while the queued end-of-body finalization still committed,
/// labelling a short body Complete. A healthy sibling must stay Complete, and
/// the failed exchange must read Failed/StorageError with its exact committed
/// prefix before Stop, after Stop and after reopen.
#[test]
fn failed_final_append_is_never_finalized_complete() {
    let dir = TempDir::new("final-append");
    let mut core = WorkbenchCore::new();
    core.create_project(dir.project()).unwrap();

    const HEALTHY: usize = 4096;
    const STREAMED: usize = 2 * 64 * 1024;
    let faults = StorageFaults::new();
    // The healthy control and the first 64 KiB of the second body fit.
    faults.fail_body_appends_after_bytes(HEALTHY + 64 * 1024);
    let mut config = CaptureConfig::loopback(0);
    config.faults = Some(faults.clone());
    let listener = start(&mut core, config);

    // Positive control: a complete healthy exchange first.
    let (origin, o) = full_body_origin(HEALTHY);
    let (mut c, head) = client_get(listener, origin, "/healthy");
    assert!(head.starts_with("HTTP/1.1 200"));
    assert_eq!(read_exact_len(&mut c, HEALTHY), pattern_bytes(0, HEALTHY));
    o.join().unwrap();
    let healthy = wait_for_terminal(&core, "/healthy");
    assert_eq!(healthy.summary.state, ExchangeState::Complete);

    // The second body's final append fails after the client got every byte.
    let (origin, o) = full_body_origin(STREAMED);
    let (mut c, head) = client_get(listener, origin, "/final-append");
    assert!(head.starts_with("HTTP/1.1 200"));
    let received = read_to_end_lossy(&mut c);
    o.join().unwrap();

    let check = |core: &WorkbenchCore, detail: &ExchangeDetail, stage: &str| {
        assert_eq!(detail.summary.state, ExchangeState::Failed, "{stage}");
        assert_eq!(
            detail.summary.error_category,
            Some(ErrorCategory::StorageError),
            "{stage}"
        );
        let resp = detail.response.as_ref().unwrap();
        assert_eq!(resp.state, MessageState::Failed, "{stage}");
        let body = resp.body.as_ref().unwrap();
        assert_eq!(body.completeness, BodyCompleteness::Failed, "{stage}");
        assert!(body.committed_len > 0, "{stage}");
        assert!(body.committed_len <= 64 * 1024, "{stage}");
        assert!((body.committed_len as usize) < STREAMED, "{stage}");
        let bytes = committed_bytes(core, detail);
        assert_eq!(
            bytes,
            pattern_bytes(0, bytes.len()),
            "{stage}: exact prefix"
        );
    };

    // Before Stop.
    let failed = wait_for_terminal(&core, "/final-append");
    assert!(faults.commands_failed() > 0, "no append failed");
    check(&core, &failed, "before stop");
    assert!(received.len() <= STREAMED);
    assert!(core.poll_capture_events());
    assert!(matches!(
        core.listener_state(),
        ListenerState::Failed { .. }
    ));
    assert!(
        core.listener_error()
            .is_some_and(|e| e.contains("Capture persistence error"))
    );
    assert_eq!(listener_failures(&mut core), 1);
    assert_rebinds(listener);
    assert_eq!(
        read_live(&core, healthy.summary.id).summary.state,
        ExchangeState::Complete
    );

    // After Stop: the failure is announced once and stays visible.
    let report = core.stop_capture().unwrap().unwrap();
    assert!(report.write_error.is_some());
    assert!(!report.is_clean());
    assert_eq!(core.listener_state(), &ListenerState::Stopped);
    assert!(
        core.listener_error()
            .is_some_and(|e| e.contains("storage failure"))
    );
    assert_eq!(listener_failures(&mut core), 0, "failure announced twice");
    check(&core, &detail_by_path(&core, "/final-append"), "after stop");
    assert_eq!(
        detail_by_path(&core, "/healthy").summary.state,
        ExchangeState::Complete
    );

    // After reopen: nothing needed recovery.
    core.close_project().unwrap();
    let mut reopened = WorkbenchCore::new();
    reopened.open_project(dir.project()).unwrap();
    assert!(!reopened.last_recovery_report().unwrap().recovered_any());
    check(
        &reopened,
        &detail_by_path(&reopened, "/final-append"),
        "after reopen",
    );
    let healthy = detail_by_path(&reopened, "/healthy");
    assert_eq!(healthy.summary.state, ExchangeState::Complete);
    assert_eq!(
        committed_bytes(&reopened, &healthy),
        pattern_bytes(0, HEALTHY)
    );
}

/// A real `SQLITE_FULL` from a connection-local page cap fails the session,
/// keeps an exact committed prefix, releases the port, and leaves a project
/// that records a fresh exchange after reopen.
#[test]
fn real_sqlite_full_fails_session_and_project_recovers() {
    let dir = TempDir::new("sqlite-full");
    let mut core = WorkbenchCore::new();
    core.create_project(dir.project()).unwrap();

    const LEN: usize = 1024 * 1024;
    let faults = StorageFaults::new();
    faults.cap_database_pages(48);
    let mut config = CaptureConfig::loopback(0);
    // A queue smaller than the body: the stream must stop soon after the
    // first failed append instead of being fully queued ahead of it.
    config.max_queued_bytes = 128 * 1024;
    config.faults = Some(faults);
    let listener = start(&mut core, config);

    let (origin, o) = full_body_origin(LEN);
    let (mut c, _) = client_get(listener, origin, "/full");
    let received = read_to_end_lossy(&mut c);
    o.join().unwrap();
    assert!(received.len() < LEN, "client must not see a complete body");

    let failed = wait_for_terminal(&core, "/full");
    assert_eq!(failed.summary.state, ExchangeState::Failed);
    assert_eq!(
        failed.summary.error_category,
        Some(ErrorCategory::StorageError)
    );
    let prefix = committed_bytes(&core, &failed);
    assert!(!prefix.is_empty() && prefix.len() < LEN);
    assert_eq!(prefix, pattern_bytes(0, prefix.len()));
    assert!(core.poll_capture_events());
    assert!(
        core.listener_error()
            .is_some_and(|e| e.to_ascii_lowercase().contains("full")),
        "{:?}",
        core.listener_error()
    );
    assert_rebinds(listener);

    let report = core.stop_capture().unwrap().unwrap();
    assert!(report.write_error.is_some());
    core.close_project().unwrap();

    // The cap was connection-local: a reopened project records again.
    let mut reopened = WorkbenchCore::new();
    reopened.open_project(dir.project()).unwrap();
    assert!(!reopened.last_recovery_report().unwrap().recovered_any());
    let listener = start(&mut reopened, CaptureConfig::loopback(0));
    let (origin, o) = full_body_origin(128 * 1024);
    let (mut c, _) = client_get(listener, origin, "/after-full");
    assert_eq!(
        read_exact_len(&mut c, 128 * 1024),
        pattern_bytes(0, 128 * 1024)
    );
    o.join().unwrap();
    let fresh = wait_for_terminal(&reopened, "/after-full");
    assert_eq!(fresh.summary.state, ExchangeState::Complete);
    let report = reopened.stop_capture().unwrap().unwrap();
    assert!(report.is_clean(), "{report:?}");
    assert_eq!(
        detail_by_path(&reopened, "/full").summary.state,
        ExchangeState::Failed
    );
}

/// When even terminal metadata cannot be written, the failure is still
/// visible from memory, the port is released, Stop reports that the final
/// state could not be recorded, and the next open honestly marks the records
/// interrupted by crash recovery while keeping the committed prefix.
#[test]
fn unrecordable_terminal_state_stays_visible_and_reopen_recovers_honestly() {
    let dir = TempDir::new("unrecordable");
    let mut core = WorkbenchCore::new();
    core.create_project(dir.project()).unwrap();

    const BUDGET: usize = 64 * 1024;
    let faults = StorageFaults::new();
    faults.fail_all_writes_after_bytes(BUDGET);
    let mut config = CaptureConfig::loopback(0);
    config.faults = Some(faults.clone());
    let listener = start(&mut core, config);

    let (origin, o) = full_body_origin(512 * 1024);
    let (mut c, _) = client_get(listener, origin, "/unrecordable");
    let _ = read_to_end_lossy(&mut c);
    o.join().unwrap();

    assert!(wait_until(|| {
        core.poll_capture_events();
        core.listener_state().is_failed()
    }));
    assert!(core.listener_error().is_some());
    assert_rebinds(listener);

    // The database could not record any terminal state.
    let live = newest_live(&core);
    assert_eq!(live.summary.state, ExchangeState::Active);

    let report = core.stop_capture().unwrap().unwrap();
    let err = report.write_error.clone().unwrap();
    assert!(err.contains("Could not record the final state"), "{err}");
    assert!(
        core.listener_error()
            .is_some_and(|e| e.contains("Could not record the final state"))
    );
    core.close_project().unwrap();

    let mut reopened = WorkbenchCore::new();
    reopened.open_project(dir.project()).unwrap();
    let recovery = reopened.last_recovery_report().unwrap();
    assert_eq!(recovery.exchanges_interrupted, 1);
    let detail = newest(&reopened);
    assert_eq!(detail.summary.state, ExchangeState::Interrupted);
    assert_eq!(
        detail.summary.error_category,
        Some(ErrorCategory::CrashRecovery)
    );
    assert_eq!(
        detail.summary.terminal_reason.as_deref(),
        Some(RECOVERY_INTERRUPTED_REASON)
    );
    let prefix = committed_bytes(&reopened, &detail);
    assert_eq!(prefix.len(), faults.bytes_passed());
    assert_eq!(prefix, pattern_bytes(0, prefix.len()));
}

fn newest_live(core: &WorkbenchCore) -> ExchangeDetail {
    let reader = core.open_reader().unwrap();
    let page = reader
        .list_exchanges(ListOrder::Descending, Some(1), None)
        .unwrap();
    reader.read_exchange(page[0].id).unwrap()
}

/// A writer that makes no progress for the stall period fails the session:
/// admission stops and the port is released while storage is still stuck.
/// Once storage resumes, Stop finalizes what the session left behind.
#[test]
fn storage_stall_fails_session_and_releases_port() {
    let dir = TempDir::new("stall");
    let mut core = WorkbenchCore::new();
    core.create_project(dir.project()).unwrap();

    let faults = StorageFaults::new();
    let mut config = CaptureConfig::loopback(0);
    config.faults = Some(faults.clone());
    config.storage_stall_timeout = Duration::from_millis(300);
    let listener = start(&mut core, config);
    let _resume = ResumeOnDrop(faults.clone());
    faults.pause_writer();

    // The connection record cannot be written: the client gets no response.
    let mut c = TcpStream::connect_timeout(&listener, IO_TIMEOUT).unwrap();
    c.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
    write!(
        c,
        "GET http://127.0.0.1:9/stall HTTP/1.1\r\nHost: 127.0.0.1:9\r\n\r\n"
    )
    .unwrap();
    assert!(wait_until(|| {
        core.poll_capture_events();
        core.listener_state().is_failed()
    }));
    assert!(faults.writer_held(), "storage must still be stuck");
    assert!(core.listener_error().is_some_and(|e| e.contains("stalled")));
    assert_rebinds(listener);
    assert!(read_to_end_lossy(&mut c).is_empty());

    faults.resume_writer();
    let report = core.stop_capture().unwrap().unwrap();
    assert!(report.write_error.unwrap().contains("stalled"));
    assert_eq!(core.listener_state(), &ListenerState::Stopped);
    core.close_project().unwrap();
    let mut reopened = WorkbenchCore::new();
    reopened.open_project(dir.project()).unwrap();
    assert!(!reopened.last_recovery_report().unwrap().recovered_any());
}

// --- slow consumers -----------------------------------------------------------

/// Resumes a paused writer when dropped, so a failing assertion cannot leave
/// storage paused while unwinding drops the capture session and joins its
/// writer. Declare it after the core so it drops first.
struct ResumeOnDrop(StorageFaults);

impl Drop for ResumeOnDrop {
    fn drop(&mut self) {
        self.0.resume_writer();
    }
}

/// Origin that sends the head, then a `len`-byte pattern body in `phases`
/// equal segments, each only after the test releases it through `gate`.
fn gated_origin(
    len: usize,
    phases: usize,
    gate: mpsc::Receiver<()>,
) -> (SocketAddr, JoinHandle<()>) {
    spawn_origin(move |mut s| {
        s.write_all(response_head(len).as_bytes()).unwrap();
        s.flush().unwrap();
        let segment = len / phases;
        for phase in 0..phases {
            if gate.recv_timeout(WAIT).is_err() {
                return;
            }
            let end = if phase + 1 == phases {
                len
            } else {
                (phase + 1) * segment
            };
            for start in (phase * segment..end).step_by(64 * 1024) {
                let n = (end - start).min(64 * 1024);
                if s.write_all(&pattern_bytes(start, n)).is_err() {
                    return;
                }
            }
            let _ = s.flush();
        }
    })
}

/// A paused writer bounds queued body bytes; streaming resumes when storage
/// makes progress again and the exchange completes byte for byte.
///
/// The origin releases the body in phases, each larger than the queue, and
/// storage is paused before a phase is released. The paused writer therefore
/// always has that phase's appends to hold on, however fast the host is.
#[test]
fn slow_storage_bounds_queued_bytes_and_completes() {
    let dir = TempDir::new("slow-storage");
    let mut core = WorkbenchCore::new();
    core.create_project(dir.project()).unwrap();

    const LEN: usize = 4 * 1024 * 1024;
    const QUEUE: usize = 256 * 1024;
    const PHASES: usize = 4;
    const PAUSED_PHASES: usize = 3;
    const _: () = assert!(LEN / PHASES > 2 * QUEUE);
    let faults = StorageFaults::new();
    let _resume = ResumeOnDrop(faults.clone());
    let mut config = CaptureConfig::loopback(0);
    config.max_queued_bytes = QUEUE;
    config.faults = Some(faults.clone());
    let listener = start(&mut core, config);

    let (gate, gated) = mpsc::channel();
    let (origin, o) = gated_origin(LEN, PHASES, gated);
    let (mut c, head) = client_get(listener, origin, "/slow-storage");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let reader = thread::spawn(move || read_to_end_lossy(&mut c));

    // Pause storage before each of the first phases, then let it catch up.
    for phase in 0..PHASES {
        let paused = phase < PAUSED_PHASES;
        if paused {
            faults.pause_writer();
        }
        gate.send(()).unwrap();
        if paused {
            assert!(
                wait_until(|| faults.writer_held()),
                "storage never held phase {phase}"
            );
            thread::sleep(Duration::from_millis(200));
            faults.resume_writer();
        }
    }
    let received = reader.join().unwrap();
    o.join().unwrap();
    assert_eq!(received.len(), LEN);
    assert!(received == pattern_bytes(0, LEN), "body bytes differ");

    let done = wait_for_terminal(&core, "/slow-storage");
    assert_eq!(done.summary.state, ExchangeState::Complete);
    assert!(committed_bytes(&core, &done) == pattern_bytes(0, LEN));
    let report = core.stop_capture().unwrap().unwrap();
    assert!(report.is_clean(), "{report:?}");
    assert!(report.peak_queued_bytes > 0);
    assert!(
        report.peak_queued_bytes <= QUEUE.max(DEFAULT_BODY_CHUNK_SIZE),
        "queued {} bytes",
        report.peak_queued_bytes
    );
}

/// A client that stops reading backpressures the origin instead of buffering
/// the whole body; once it reads, the exchange completes byte for byte.
#[test]
fn slow_client_backpressures_origin() {
    let dir = TempDir::new("slow-client");
    let mut core = WorkbenchCore::new();
    core.create_project(dir.project()).unwrap();
    let listener = start(&mut core, CaptureConfig::loopback(0));

    const LEN: usize = 16 * 1024 * 1024;
    let written = Arc::new(AtomicUsize::new(0));
    let origin_written = Arc::clone(&written);
    let (origin, o) = spawn_origin(move |mut s| {
        // Backpressure from slow storage blocks the origin's writes as long
        // as it delays the client, so the origin, like the client, waits
        // longer than the session's stall watchdog before giving up.
        s.set_write_timeout(Some(STORAGE_PROGRESS_WAIT)).unwrap();
        s.write_all(response_head(LEN).as_bytes()).unwrap();
        for start in (0..LEN).step_by(16 * 1024) {
            let n = (LEN - start).min(16 * 1024);
            s.write_all(&pattern_bytes(start, n)).unwrap();
            origin_written.fetch_add(n, Ordering::AcqRel);
        }
    });
    let (mut c, _) = client_get(listener, origin, "/slow-client");
    // Storage may be slow (one durable commit per body chunk). A gap in
    // delivery only means failure once the session's own stall watchdog
    // would have fired, so the client waits longer than that.
    c.set_read_timeout(Some(STORAGE_PROGRESS_WAIT)).unwrap();

    // Let the origin write until backpressure stops it.
    let mut last = 0;
    let mut stable_since = Instant::now();
    while stable_since.elapsed() < Duration::from_millis(750) {
        let now = written.load(Ordering::Acquire);
        if now != last {
            last = now;
            stable_since = Instant::now();
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(
        last < LEN,
        "origin wrote the whole {LEN}-byte body to a client that read nothing"
    );

    let (received, end) = read_to_end_checked(&mut c);
    assert_eq!(
        end,
        ReadEnd::Eof,
        "client read ended after {} of {LEN} bytes",
        received.len()
    );
    o.join().unwrap();
    assert_eq!(received.len(), LEN);
    assert!(received == pattern_bytes(0, LEN));
    // Up to the queued-bytes budget may still be committing after delivery.
    let done = wait_for_terminal_while_progressing(&core, "/slow-client", STORAGE_PROGRESS_WAIT)
        .unwrap_or_else(|err| panic!("/slow-client: {err}"));
    assert_eq!(done.summary.state, ExchangeState::Complete);
    assert_eq!(
        done.response.unwrap().body.unwrap().committed_len,
        LEN as u64
    );
    eprintln!("slow client: origin blocked after {last} of {LEN} bytes");
    core.stop_capture().unwrap();
}

/// The progress wait succeeds for storage that is slow overall but keeps
/// advancing, and fails promptly once it stops or regresses. Synthetic
/// progress makes the timing deterministic.
#[test]
fn progress_wait_tolerates_slow_progress_and_reports_stalls() {
    let stall = Duration::from_millis(300);
    let step = Duration::from_millis(100);

    // Advances every 100 ms for 1.2 s, four times the stall bound.
    let start = Instant::now();
    let slow = wait_while_progressing(stall, Duration::from_secs(10), || {
        let steps = (start.elapsed().as_millis() / step.as_millis()) as u64;
        let progress = StorageProgress {
            committed: steps.min(12),
            terminal: steps >= 12,
        };
        (progress, progress.terminal.then_some(progress.committed))
    });
    assert_eq!(slow, Ok(12));
    assert!(start.elapsed() > 3 * stall, "{:?}", start.elapsed());

    // Advances to 5, then never again: reported once the stall bound passes.
    let start = Instant::now();
    let stalled = wait_while_progressing::<()>(stall, Duration::from_secs(10), || {
        let steps = (start.elapsed().as_millis() / step.as_millis()) as u64;
        let progress = StorageProgress {
            committed: steps.min(5),
            terminal: false,
        };
        (progress, None)
    });
    let err = stalled.unwrap_err();
    assert!(err.contains("no progress"), "{err}");
    let waited = start.elapsed();
    assert!(
        waited >= 5 * step + stall && waited < 5 * step + 4 * stall,
        "{waited:?}"
    );

    // Progress that goes backwards is an error, not a stall.
    let mut calls = 0u64;
    let regressed = wait_while_progressing::<()>(stall, Duration::from_secs(10), || {
        calls += 1;
        let committed = if calls < 3 { 10 } else { 4 };
        let progress = StorageProgress {
            committed,
            terminal: false,
        };
        (progress, None)
    });
    assert!(regressed.unwrap_err().contains("backwards"));

    // The cap bounds storage that creeps forward forever.
    let mut n = 0u64;
    let capped = wait_while_progressing::<()>(stall, Duration::from_millis(200), || {
        n += 1;
        let progress = StorageProgress {
            committed: n,
            terminal: false,
        };
        (progress, None)
    });
    assert!(capped.unwrap_err().contains("cap"));
}

/// Real capture whose writer stops mid-body: the terminal wait reports the
/// stall instead of hanging, and the client read times out rather than
/// treating the half-delivered body as complete.
#[test]
fn stalled_storage_fails_the_progress_wait_and_times_out_the_client() {
    let dir = TempDir::new("stalled-progress");
    let mut core = WorkbenchCore::new();
    core.create_project(dir.project()).unwrap();
    const LEN: usize = 1024 * 1024;
    const QUEUE: usize = 64 * 1024;
    let faults = StorageFaults::new();
    let _resume = ResumeOnDrop(faults.clone());
    let mut config = CaptureConfig::loopback(0);
    config.max_queued_bytes = QUEUE;
    // The test's stall bound must fire before the product's watchdog here.
    config.storage_stall_timeout = Duration::from_secs(60);
    config.faults = Some(faults.clone());
    let listener = start(&mut core, config);

    // The origin sends the first half, then waits for the gate before the
    // second. The writer is let drain the whole first half and go idle (the
    // fast-storage ordering), then paused, and only then is the second half
    // released. A pause applies to the writer's next command, so the second
    // half's first append is what it holds on; an idle writer reports held
    // only once such a command arrives.
    let (gate, gated) = mpsc::channel();
    let (origin, o) = gated_origin(LEN, 2, gated);
    let (mut c, head) = client_get(listener, origin, "/stalled-progress");
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    gate.send(()).unwrap();
    assert!(
        wait_until(|| faults.bytes_passed() >= LEN / 2),
        "storage passed only {} bytes of the first half",
        faults.bytes_passed()
    );
    faults.pause_writer();
    gate.send(())
        .expect("origin still waiting for the second half");
    assert!(
        wait_until(|| faults.writer_held()),
        "storage never held the second half"
    );

    // The relay forwards a frame only after every piece of it is queued for
    // storage, and the held command keeps its queue permits. So the client
    // gets at most one queue budget (`max(max_queued_bytes,
    // DEFAULT_BODY_CHUNK_SIZE)`, as the writer sizes it) beyond the bytes
    // storage has let through, which stay at exactly the first half.
    let budget = QUEUE.max(DEFAULT_BODY_CHUNK_SIZE);
    c.set_read_timeout(Some(Duration::from_millis(500)))
        .unwrap();
    let (partial, end) = read_to_end_checked(&mut c);
    assert_eq!(end, ReadEnd::TimedOut, "after {} bytes", partial.len());
    let passed = faults.bytes_passed();
    assert_eq!(
        passed,
        LEN / 2,
        "a held writer let second-half bytes through"
    );
    assert!(
        partial.len() >= passed && partial.len() <= passed + budget,
        "{} bytes reached the client with {passed} passed to storage",
        partial.len()
    );
    assert!(partial == pattern_bytes(0, partial.len()));

    let stall = Duration::from_millis(700);
    let start = Instant::now();
    let err = wait_for_terminal_while_progressing(&core, "/stalled-progress", stall).unwrap_err();
    assert!(err.contains("no progress"), "{err}");
    assert!(
        start.elapsed() < stall + Duration::from_secs(5),
        "{:?}",
        start.elapsed()
    );

    faults.resume_writer();
    drop(c);
    core.stop_capture().unwrap();
    let _ = o.join();
}

/// An origin that closes before its announced length truncates the body:
/// the client sees the stream end short of that length, and the exchange
/// reaches a terminal state that is not `Complete`.
#[test]
fn truncated_body_is_reported_as_short_end_and_not_complete() {
    let dir = TempDir::new("truncated-progress");
    let mut core = WorkbenchCore::new();
    core.create_project(dir.project()).unwrap();
    let listener = start(&mut core, CaptureConfig::loopback(0));

    const LEN: usize = 256 * 1024;
    const SENT: usize = 100 * 1024;
    let (origin, o) = spawn_origin(move |mut s| {
        s.write_all(response_head(LEN).as_bytes()).unwrap();
        s.write_all(&pattern_bytes(0, SENT)).unwrap();
        s.flush().unwrap();
        let _ = s.shutdown(Shutdown::Both);
    });
    let (mut c, _) = client_get(listener, origin, "/truncated-progress");
    c.set_read_timeout(Some(STORAGE_PROGRESS_WAIT)).unwrap();
    let (received, end) = read_to_end_checked(&mut c);
    o.join().unwrap();
    assert!(
        matches!(end, ReadEnd::Eof | ReadEnd::Failed(_)),
        "a closed origin ends the client stream, not a timeout: {end:?}"
    );
    assert!(received.len() < LEN, "{} of {LEN}", received.len());
    assert!(received == pattern_bytes(0, received.len()));

    let done =
        wait_for_terminal_while_progressing(&core, "/truncated-progress", STORAGE_PROGRESS_WAIT)
            .unwrap();
    assert_ne!(done.summary.state, ExchangeState::Complete);
    let body = done.response.unwrap().body.unwrap();
    assert!(body.committed_len <= SENT as u64);
    assert!(!body.completeness.is_complete());
    core.stop_capture().unwrap();
}

// --- disconnects --------------------------------------------------------------

/// Origin that sends `head` and `body`, then holds its connection open (as a
/// keep-alive origin would) until `release` fires or times out.
fn holding_origin(head: String, body: Vec<u8>) -> (SocketAddr, JoinHandle<()>, mpsc::Sender<()>) {
    let (release, released) = mpsc::channel::<()>();
    let (addr, handle) = spawn_origin(move |mut s| {
        s.write_all(head.as_bytes()).unwrap();
        s.write_all(&body).unwrap();
        s.flush().unwrap();
        let _ = released.recv_timeout(WAIT);
    });
    (addr, handle, release)
}

/// Keep-alive `GET` through the listener; returns the stream after the head.
fn client_get_keep_alive(
    listener: SocketAddr,
    origin: SocketAddr,
    path: &str,
) -> (TcpStream, String) {
    let mut c = TcpStream::connect_timeout(&listener, IO_TIMEOUT).unwrap();
    c.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
    c.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
    write!(
        c,
        "GET http://{origin}{path} HTTP/1.1\r\nHost: {origin}\r\n\r\n"
    )
    .unwrap();
    c.flush().unwrap();
    let head = read_head(&mut c).unwrap();
    (c, head)
}

fn assert_complete_body(detail: &ExchangeDetail, len: u64) {
    assert_eq!(detail.summary.state, ExchangeState::Complete, "{detail:?}");
    assert_eq!(detail.summary.error_category, None, "{detail:?}");
    assert_eq!(detail.request.state, MessageState::Complete);
    let resp = detail.response.as_ref().unwrap();
    assert_eq!(resp.state, MessageState::Complete, "{detail:?}");
    let body = resp.body.as_ref().unwrap();
    assert_eq!(body.completeness, BodyCompleteness::Complete, "{detail:?}");
    assert_eq!(body.committed_len, len);
}

/// Regression for Gemini's B1 on M2.2: hyper drops a `Content-Length: 0`
/// response body without polling it, which the response pump read as a client
/// cancellation. A keep-alive client receiving a healthy empty 200 or 302 must
/// leave the exchange, the response and its body Complete with zero bytes.
#[test]
fn empty_fixed_length_responses_are_complete_not_cancelled() {
    let dir = TempDir::new("empty-ok");
    let mut core = WorkbenchCore::new();
    core.create_project(dir.project()).unwrap();
    let listener = start(&mut core, CaptureConfig::loopback(0));

    const TRIALS: usize = 10;
    for (status, extra) in [("200 OK", ""), ("302 Found", "Location: /next\r\n")] {
        for trial in 0..TRIALS {
            let path = format!("/empty-{}-{trial}", &status[..3]);
            let head = format!("HTTP/1.1 {status}\r\n{extra}Content-Length: 0\r\n\r\n");
            let (origin, o, release) = holding_origin(head, Vec::new());
            let (c, head) = client_get_keep_alive(listener, origin, &path);
            assert!(head.starts_with(&format!("HTTP/1.1 {status}")), "{head}");
            let detail = wait_for_terminal(&core, &path);
            assert_complete_body(&detail, 0);
            drop(c);
            let _ = release.send(());
            o.join().unwrap();
        }
    }
    let report = core.stop_capture().unwrap().unwrap();
    assert!(report.is_clean(), "{report:?}");
}

/// The analogous last-byte race: hyper drops a fixed-length body as soon as it
/// has taken the final byte, possibly before the origin's end-of-stream reaches
/// the pump. A client that received every byte must not be recorded as gone.
#[test]
fn fully_delivered_fixed_length_response_is_complete_not_cancelled() {
    let dir = TempDir::new("last-byte");
    let mut core = WorkbenchCore::new();
    core.create_project(dir.project()).unwrap();
    let listener = start(&mut core, CaptureConfig::loopback(0));

    const TRIALS: usize = 10;
    const LEN: usize = 3 * 1024;
    for trial in 0..TRIALS {
        let path = format!("/last-byte-{trial}");
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {LEN}\r\n\r\n");
        let (origin, o, release) = holding_origin(head, pattern_bytes(0, LEN));
        let (mut c, _) = client_get_keep_alive(listener, origin, &path);
        assert_eq!(read_exact_len(&mut c, LEN), pattern_bytes(0, LEN));
        let detail = wait_for_terminal(&core, &path);
        assert_complete_body(&detail, LEN as u64);
        assert_eq!(committed_bytes(&core, &detail), pattern_bytes(0, LEN));
        drop(c);
        let _ = release.send(());
        o.join().unwrap();
    }
    let report = core.stop_capture().unwrap().unwrap();
    assert!(report.is_clean(), "{report:?}");
}

/// A client that leaves while an idle origin still owes fixed-length bytes is
/// recorded as a client cancellation promptly, without waiting for the origin.
#[test]
fn client_leaving_idle_fixed_length_body_is_cancelled_promptly() {
    let dir = TempDir::new("idle-gone");
    let mut core = WorkbenchCore::new();
    core.create_project(dir.project()).unwrap();
    let listener = start(&mut core, CaptureConfig::loopback(0));

    const DECLARED: usize = 10_000;
    const SENT: usize = 4_000;
    let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {DECLARED}\r\n\r\n");
    let (origin, o, release) = holding_origin(head, pattern_bytes(0, SENT));
    let (mut c, _) = client_get_keep_alive(listener, origin, "/idle-gone");
    assert_eq!(read_exact_len(&mut c, SENT), pattern_bytes(0, SENT));
    c.shutdown(Shutdown::Both).unwrap();
    drop(c);

    // The origin is still holding the connection open with bytes owed.
    let detail = wait_for_terminal(&core, "/idle-gone");
    assert!(!o.is_finished(), "origin released before the verdict");
    assert_eq!(detail.summary.state, ExchangeState::Interrupted);
    assert_eq!(
        detail.summary.error_category,
        Some(ErrorCategory::ClientCancelled)
    );
    let resp = detail.response.as_ref().unwrap();
    assert_eq!(resp.state, MessageState::Interrupted);
    let body = resp.body.as_ref().unwrap();
    assert_eq!(body.completeness, BodyCompleteness::Interrupted);
    assert_eq!(committed_bytes(&core, &detail), pattern_bytes(0, SENT));
    let _ = release.send(());
    o.join().unwrap();
    let report = core.stop_capture().unwrap().unwrap();
    assert!(report.is_clean(), "{report:?}");
}

/// A client that goes away mid-response is recorded as a client cancellation
/// with every byte the origin delivered before it noticed.
#[test]
fn client_disconnect_mid_body_records_client_cancelled() {
    let dir = TempDir::new("client-gone");
    let mut core = WorkbenchCore::new();
    core.create_project(dir.project()).unwrap();
    let listener = start(&mut core, CaptureConfig::loopback(0));

    const LEN: usize = 8 * 1024 * 1024;
    let (origin, o) = spawn_origin(move |mut s| {
        s.write_all(response_head(LEN).as_bytes()).unwrap();
        for start in (0..LEN).step_by(16 * 1024) {
            let n = (LEN - start).min(16 * 1024);
            if s.write_all(&pattern_bytes(start, n)).is_err() {
                return;
            }
            thread::sleep(Duration::from_millis(5));
        }
    });
    let (mut c, _) = client_get(listener, origin, "/client-gone");
    let got = read_exact_len(&mut c, 32 * 1024);
    assert_eq!(got, pattern_bytes(0, got.len()));
    c.shutdown(Shutdown::Both).unwrap();
    drop(c);
    o.join().unwrap();

    let detail = wait_for_terminal(&core, "/client-gone");
    assert_eq!(detail.summary.state, ExchangeState::Interrupted);
    assert_eq!(
        detail.summary.error_category,
        Some(ErrorCategory::ClientCancelled)
    );
    assert_eq!(detail.request.state, MessageState::Complete);
    let resp = detail.response.as_ref().unwrap();
    assert_eq!(resp.state, MessageState::Interrupted);
    let body = resp.body.as_ref().unwrap();
    assert_eq!(body.completeness, BodyCompleteness::Interrupted);
    let prefix = committed_bytes(&core, &detail);
    assert!(prefix.len() >= 32 * 1024 && prefix.len() < LEN);
    assert_eq!(prefix, pattern_bytes(0, prefix.len()));
    let report = core.stop_capture().unwrap().unwrap();
    assert!(report.is_clean(), "{report:?}");
}

/// An origin that disappears halfway through a body is recorded as an
/// upstream disconnect with exactly the bytes it sent.
#[test]
fn origin_disappearing_mid_body_records_upstream_disconnected() {
    let dir = TempDir::new("origin-gone");
    let mut core = WorkbenchCore::new();
    core.create_project(dir.project()).unwrap();
    let listener = start(&mut core, CaptureConfig::loopback(0));

    const DECLARED: usize = 100_000;
    const SENT: usize = 30_000;
    let (origin, o) = spawn_origin(move |mut s| {
        s.write_all(response_head(DECLARED).as_bytes()).unwrap();
        s.write_all(&pattern_bytes(0, SENT)).unwrap();
        s.flush().unwrap();
        thread::sleep(Duration::from_millis(100));
        // Dropping the stream closes the origin mid-body.
    });
    let (mut c, head) = client_get(listener, origin, "/origin-gone");
    assert!(
        head.to_ascii_lowercase().contains("content-length: 100000"),
        "{head}"
    );
    let received = read_to_end_lossy(&mut c);
    o.join().unwrap();
    assert_eq!(
        received,
        pattern_bytes(0, SENT),
        "client sees the cut-off body"
    );

    let detail = wait_for_terminal(&core, "/origin-gone");
    assert_eq!(detail.summary.state, ExchangeState::Interrupted);
    assert_eq!(
        detail.summary.error_category,
        Some(ErrorCategory::UpstreamDisconnected)
    );
    let body = detail.response.as_ref().unwrap().body.as_ref().unwrap();
    assert_eq!(body.completeness, BodyCompleteness::Interrupted);
    assert_eq!(body.expected_len, Some(DECLARED as u64));
    assert_eq!(committed_bytes(&core, &detail), pattern_bytes(0, SENT));
    core.stop_capture().unwrap();
}

// --- stop, close and shutdown while streaming ---------------------------------

/// Origin that sends a head and `sent` body bytes of a longer body, then
/// holds the connection open until `release` fires.
fn stalled_origin(declared: usize, sent: usize) -> (SocketAddr, JoinHandle<()>, mpsc::Sender<()>) {
    let (release_tx, release_rx) = mpsc::channel::<()>();
    let (addr, handle) = spawn_origin(move |mut s| {
        s.write_all(response_head(declared).as_bytes()).unwrap();
        s.write_all(&pattern_bytes(0, sent)).unwrap();
        s.flush().unwrap();
        let _ = release_rx.recv_timeout(IO_TIMEOUT);
    });
    (addr, handle, release_tx)
}

/// Starts a stream whose first `sent` bytes are committed and that will not
/// finish on its own. Returns the client stream and origin controls.
fn begin_stalled_stream(
    core: &WorkbenchCore,
    listener: SocketAddr,
    path: &'static str,
    sent: usize,
) -> (TcpStream, JoinHandle<()>, mpsc::Sender<()>, ExchangeId) {
    let (origin, o, release) = stalled_origin(1024 * 1024, sent);
    let (mut c, _) = client_get(listener, origin, path);
    assert_eq!(read_exact_len(&mut c, sent), pattern_bytes(0, sent));
    let mut id = None;
    assert!(wait_until(|| {
        let reader = core.open_reader().unwrap();
        let page = reader
            .list_exchanges(ListOrder::Ascending, Some(100), None)
            .unwrap();
        let Some(row) = page.iter().find(|r| r.path == path) else {
            return false;
        };
        id = Some(row.id);
        let detail = reader.read_exchange(row.id).unwrap();
        detail
            .response
            .and_then(|r| r.body)
            .is_some_and(|b| b.committed_len == sent as u64)
    }));
    (c, o, release, id.unwrap())
}

fn assert_cut_off(detail: &ExchangeDetail, reason_part: &str, sent: usize) {
    assert_eq!(detail.summary.state, ExchangeState::Interrupted);
    assert_eq!(detail.summary.error_category, Some(ErrorCategory::Shutdown));
    let reason = detail
        .summary
        .terminal_reason
        .as_deref()
        .unwrap_or_default();
    assert!(reason.contains(reason_part), "{reason}");
    assert!(detail.summary.ended_at_ms.is_some());
    assert!(detail.summary.duration_ms.is_some());
    let resp = detail.response.as_ref().unwrap();
    assert_eq!(resp.state, MessageState::Interrupted);
    let body = resp.body.as_ref().unwrap();
    assert_eq!(body.completeness, BodyCompleteness::Interrupted);
    assert_eq!(body.committed_len, sent as u64);
}

/// M2.1 follow-up: Stop during a stream used to leave it Active until reopen
/// and hid the unclean drain. Now the exchange is finalized at Stop with a
/// shutdown cause and its committed prefix, the report and the listener
/// alert explain the forced cancellation, the exact port rebinds, a fresh
/// session sees none of the old session's events, and reopen needs no
/// recovery.
#[test]
fn stop_mid_stream_finalizes_reports_rebinds_and_starts_fresh_session() {
    let dir = TempDir::new("stop-mid");
    let mut core = WorkbenchCore::new();
    core.create_project(dir.project()).unwrap();

    const SENT: usize = 48 * 1024;
    let mut config = CaptureConfig::loopback(0);
    config.drain_timeout = Duration::from_millis(200);
    let first = core.start_capture(config.clone()).unwrap();
    let mut old_wake = core.take_capture_wake().unwrap();
    let (mut c, o, release, id) = begin_stalled_stream(&core, first.bind_addr, "/stop-mid", SENT);
    assert!(read_live(&core, id).summary.state.is_active());
    core.poll_capture_events();
    let _ = core.drain_notifications();

    let report = core.stop_capture().unwrap().unwrap();
    assert_eq!(report.cause, StopCause::Stop);
    assert!(!report.drained_cleanly);
    assert_eq!(report.cancelled_connections, 1);
    assert_eq!(report.finalized.exchanges_interrupted, 1);
    assert_eq!(report.write_error, None);
    let notice = report.notice().unwrap();
    assert!(notice.contains("without a clean drain"), "{notice}");
    assert_eq!(core.listener_error(), Some(notice.as_str()));
    assert_eq!(core.listener_state(), &ListenerState::Stopped);

    // Finalized at Stop, before any reopen.
    let detail = core.read_exchange(id).unwrap();
    assert_cut_off(&detail, "capture stopped", SENT);
    assert!(
        detail
            .summary
            .terminal_reason
            .as_deref()
            .unwrap()
            .contains("drain period expired")
    );
    let conn = core
        .read_connection(detail.summary.connection_id.unwrap())
        .unwrap();
    assert_eq!(conn.state, ConnectionState::Interrupted);
    assert!(conn.ended_at_ms.is_some());
    assert_eq!(committed_bytes(&core, &detail), pattern_bytes(0, SENT));
    let _ = release.send(());
    o.join().unwrap();
    let rest = read_to_end_lossy(&mut c);
    assert!(rest.len() < 1024 * 1024 - SENT, "client saw a cut-off body");

    // The old session's wake ends; the exact port rebinds for a new session.
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    // Already-queued wakes may still be observed; then the channel closes.
    let closed = rt.block_on(async {
        tokio::time::timeout(IO_TIMEOUT, async { while old_wake.changed().await {} })
            .await
            .is_ok()
    });
    assert!(closed, "old session wake never closed");
    let mut again = config.clone();
    again.bind_addr = first.bind_addr;
    let second = core.start_capture(again).unwrap();
    assert!(second.session_id > first.session_id);
    assert_eq!(second.bind_addr, first.bind_addr);
    assert_eq!(core.listener_error(), None);
    let _ = core.drain_notifications();

    let (origin, o) = full_body_origin(2048);
    let (mut c, _) = client_get(second.bind_addr, origin, "/fresh");
    assert_eq!(read_exact_len(&mut c, 2048), pattern_bytes(0, 2048));
    o.join().unwrap();
    let fresh = wait_for_terminal(&core, "/fresh");
    assert!(wait_until(|| {
        core.poll_capture_events();
        core.drain_notifications().notifications.iter().any(|n| {
            matches!(n, CoreNotification::ExchangeUpdated { exchange_id, .. } if *exchange_id == fresh.summary.id)
        })
    }));
    // No event of the old session reaches the new one.
    core.poll_capture_events();
    for n in core.drain_notifications().notifications {
        if let CoreNotification::ExchangeUpdated { exchange_id, .. }
        | CoreNotification::ExchangeRecorded { exchange_id, .. } = n
        {
            assert_ne!(exchange_id, id, "stale event from the stopped session");
        }
    }
    let report = core.stop_capture().unwrap().unwrap();
    assert!(report.is_clean());
    assert_eq!(report.finalized.exchanges_interrupted, 0);

    core.close_project().unwrap();
    let mut reopened = WorkbenchCore::new();
    reopened.open_project(dir.project()).unwrap();
    assert!(!reopened.last_recovery_report().unwrap().recovered_any());
    assert_cut_off(
        &reopened.read_exchange(id).unwrap(),
        "capture stopped",
        SENT,
    );
    assert_eq!(
        detail_by_path(&reopened, "/fresh").summary.state,
        ExchangeState::Complete
    );
}

/// Closing the project mid-stream runs the same stop path with its own cause.
#[test]
fn project_close_mid_stream_finalizes_with_close_cause() {
    let dir = TempDir::new("close-mid");
    let mut core = WorkbenchCore::new();
    core.create_project(dir.project()).unwrap();
    let mut config = CaptureConfig::loopback(0);
    config.drain_timeout = Duration::from_millis(200);
    let listener = start(&mut core, config);
    const SENT: usize = 20_000;
    let (_c, o, release, id) = begin_stalled_stream(&core, listener, "/close-mid", SENT);

    core.close_project().unwrap();
    assert_eq!(core.listener_state(), &ListenerState::Stopped);
    let report = core.last_stop_report().unwrap();
    assert_eq!(report.cause, StopCause::ProjectClosed);
    assert_eq!(report.finalized.exchanges_interrupted, 1);
    assert!(
        core.listener_error()
            .is_some_and(|e| e.contains("without a clean drain"))
    );
    assert_rebinds(listener);
    let _ = release.send(());
    o.join().unwrap();

    let mut reopened = WorkbenchCore::new();
    reopened.open_project(dir.project()).unwrap();
    assert!(!reopened.last_recovery_report().unwrap().recovered_any());
    assert_cut_off(&reopened.read_exchange(id).unwrap(), "project closed", SENT);
}

/// Dropping the workbench mid-stream (app shutdown without an orderly stop)
/// still finalizes the stream with a shutdown cause and releases the port.
#[test]
fn shutdown_mid_stream_finalizes_with_shutdown_cause() {
    let dir = TempDir::new("shutdown-mid");
    let mut core = WorkbenchCore::new();
    core.create_project(dir.project()).unwrap();
    let mut config = CaptureConfig::loopback(0);
    config.drain_timeout = Duration::from_millis(200);
    let listener = start(&mut core, config);
    const SENT: usize = 10_000;
    let (_c, o, release, id) = begin_stalled_stream(&core, listener, "/shutdown-mid", SENT);

    let dropped = Arc::new(AtomicBool::new(false));
    let flag = Arc::clone(&dropped);
    let worker = thread::spawn(move || {
        drop(core);
        flag.store(true, Ordering::Release);
    });
    assert!(
        wait_until(|| dropped.load(Ordering::Acquire)),
        "shutdown hung"
    );
    worker.join().unwrap();
    assert_rebinds(listener);
    let _ = release.send(());
    o.join().unwrap();

    let mut reopened = WorkbenchCore::new();
    reopened.open_project(dir.project()).unwrap();
    assert!(!reopened.last_recovery_report().unwrap().recovered_any());
    assert_cut_off(
        &reopened.read_exchange(id).unwrap(),
        "workbench shut down",
        SENT,
    );
}

// --- opaque tunnels (M3.2) ------------------------------------------------------

/// A sibling stream's storage failure ends an open tunnel through the session
/// shutdown signal. The tunnel must read Failed/StorageError with its byte
/// counts and a failed connection, not a user Stop, before Stop, after Stop
/// and after reopen.
#[test]
fn sibling_storage_failure_records_open_tunnel_as_storage_failure() {
    const TO_ORIGIN: &[u8] = b"m32-storage-tunnel-to-origin";
    const TO_CLIENT: &[u8] = b"m32-storage-tunnel-to-client!";
    let dir = TempDir::new("tunnel-storage");
    let mut core = WorkbenchCore::new();
    core.create_project(dir.project()).unwrap();
    let faults = StorageFaults::new();
    // Tunnels store no body bytes; the sibling's first body append fails.
    faults.fail_body_appends_after_bytes(0);
    let mut config = CaptureConfig::loopback(0);
    config.faults = Some(faults.clone());
    let listener = start(&mut core, config);

    // An origin that answers once, then holds the tunnel open until it ends.
    let tunnel_origin = TcpListener::bind("127.0.0.1:0").unwrap();
    let tunnel_addr = tunnel_origin.local_addr().unwrap();
    let origin_thread = thread::spawn(move || {
        let (mut s, _) = tunnel_origin.accept().unwrap();
        s.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        let mut got = vec![0u8; TO_ORIGIN.len()];
        s.read_exact(&mut got).unwrap();
        assert_eq!(got, TO_ORIGIN);
        s.write_all(TO_CLIENT).unwrap();
        let _ = read_to_end_lossy(&mut s);
    });
    let mut tunnel = TcpStream::connect_timeout(&listener, IO_TIMEOUT).unwrap();
    tunnel.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
    write!(
        tunnel,
        "CONNECT {tunnel_addr} HTTP/1.1\r\nHost: {tunnel_addr}\r\n\r\n"
    )
    .unwrap();
    let head = read_head(&mut tunnel).unwrap();
    assert!(head.starts_with("HTTP/1.1 200 "), "{head:?}");
    tunnel.write_all(TO_ORIGIN).unwrap();
    assert_eq!(read_exact_len(&mut tunnel, TO_CLIENT.len()), TO_CLIENT);

    // The sibling's body append fails and fails the session.
    let (origin, o) = full_body_origin(4096);
    let (mut c, _) = client_get(listener, origin, "/sibling");
    let _ = read_to_end_lossy(&mut c);
    o.join().unwrap();
    let _ = read_to_end_lossy(&mut tunnel);
    origin_thread.join().unwrap();

    let reason = format!(
        "capture storage failed while the tunnel was open: {} bytes client->origin, {} bytes origin->client; tunneled content was not captured",
        TO_ORIGIN.len(),
        TO_CLIENT.len()
    );
    let tunnel_row = |reader: &crate::project::ProjectReader| {
        reader
            .list_exchanges(ListOrder::Ascending, Some(10), None)
            .unwrap()
            .into_iter()
            .find(|r| r.method == "CONNECT")
            .unwrap()
    };
    let check = |reader: &crate::project::ProjectReader, stage: &str| {
        let row = tunnel_row(reader);
        assert_eq!(row.state, ExchangeState::Failed, "{stage}: {row:?}");
        assert_eq!(
            row.error_category,
            Some(ErrorCategory::StorageError),
            "{stage}"
        );
        assert_eq!(
            row.terminal_reason.as_deref(),
            Some(reason.as_str()),
            "{stage}"
        );
        assert_eq!(row.status_code, Some(200), "{stage}");
        let conn = reader.read_connection(row.connection_id.unwrap()).unwrap();
        assert_eq!(conn.state, ConnectionState::Failed, "{stage}");
    };

    // Before Stop. The relay commits the exchange's end and then its
    // connection's end as two writer commands, so a reader can see the first
    // without the second. Wait for both before checking either.
    assert!(
        wait_until(|| {
            let reader = core.open_reader().unwrap();
            let row = tunnel_row(&reader);
            row.state.is_terminal()
                && reader
                    .read_connection(row.connection_id.unwrap())
                    .unwrap()
                    .state
                    .is_terminal()
        }),
        "the tunnel records never settled"
    );
    assert!(faults.commands_failed() > 0, "no append failed");
    check(&core.open_reader().unwrap(), "before stop");

    // After Stop.
    let report = core.stop_capture().unwrap().unwrap();
    assert!(report.write_error.is_some());
    check(&core.open_reader().unwrap(), "after stop");

    // After reopen.
    core.close_project().unwrap();
    let mut reopened = WorkbenchCore::new();
    reopened.open_project(dir.project()).unwrap();
    assert!(!reopened.last_recovery_report().unwrap().recovered_any());
    check(&reopened.open_reader().unwrap(), "after reopen");
}

// --- Client cancellation while storage is backpressured -----------------------

/// A client that resets its connection while its exchange's
/// `begin_exchange` is still waiting on paused storage is recorded as a
/// client cancellation once the begin commits, on both begin paths (plain
/// HTTP forwarding, which inspected HTTPS requests share, and `CONNECT`),
/// without waiting for Stop; the outcome survives reopen.
#[test]
fn reset_during_backpressured_begin_is_recorded_once_storage_resumes() {
    let dir = TempDir::new("begin-reset");
    let mut core = WorkbenchCore::new();
    core.create_project(dir.project()).unwrap();
    let faults = StorageFaults::new();
    let _resume = ResumeOnDrop(faults.clone());
    let mut config = CaptureConfig::loopback(0);
    config.faults = Some(faults.clone());
    let listener = start(&mut core, config);
    // Accepts and never answers; nothing should reach it anyway.
    let silent = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = silent.local_addr().unwrap();

    let heads = [
        format!("GET http://{origin}/begin-reset HTTP/1.1\r\nHost: {origin}\r\n\r\n"),
        format!("CONNECT {origin} HTTP/1.1\r\nHost: {origin}\r\n\r\n"),
    ];
    for (i, head) in heads.iter().enumerate() {
        let mut client = TcpStream::connect(listener).unwrap();
        // Let the connection record commit before storage is paused.
        thread::sleep(Duration::from_millis(300));
        faults.pause_writer();
        client.write_all(head.as_bytes()).unwrap();
        assert!(
            wait_until(|| faults.writer_held()),
            "begin_exchange never reached storage"
        );
        thread::sleep(Duration::from_millis(100));
        socket2::SockRef::from(&client)
            .set_linger(Some(Duration::ZERO))
            .unwrap();
        drop(client);
        // The listener observes the reset while the begin is still queued.
        thread::sleep(Duration::from_millis(300));
        faults.resume_writer();

        let deadline = Instant::now() + Duration::from_millis(1500);
        let row = loop {
            let rows = core
                .list_exchanges(ListOrder::Ascending, None, None)
                .unwrap();
            if let Some(row) = rows.get(i).filter(|r| r.state != ExchangeState::Active) {
                break row.clone();
            }
            assert!(
                Instant::now() < deadline,
                "case {i} stayed pending: {rows:#?}"
            );
            thread::sleep(Duration::from_millis(10));
        };
        assert_eq!(row.state, ExchangeState::Interrupted, "{row:?}");
        assert_eq!(
            row.error_category,
            Some(ErrorCategory::ClientCancelled),
            "{row:?}"
        );
        assert_eq!(
            row.terminal_reason.as_deref(),
            Some(super::client::CLIENT_GONE_REASON),
            "{row:?}"
        );
    }

    let report = core.stop_capture().unwrap().unwrap();
    assert!(report.is_clean(), "{report:?}");
    assert_eq!(report.finalized.exchanges_interrupted, 0, "{report:?}");
    let before = core
        .list_exchanges(ListOrder::Ascending, None, None)
        .unwrap();
    core.close_project().unwrap();
    core.open_project(dir.project()).unwrap();
    assert_eq!(
        core.list_exchanges(ListOrder::Ascending, None, None)
            .unwrap(),
        before
    );
    assert_eq!(before.len(), 2);
    drop(silent);
}
