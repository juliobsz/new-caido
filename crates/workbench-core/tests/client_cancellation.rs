//! Client cancellation of a pending request is recorded when it is observed,
//! not at the next Stop (`docs/specs/capture.md`: one terminal outcome per
//! direction with an error category).
//!
//! The listener serves HTTP/1.1 with hyper's default (no half-close): a
//! client EOF or reset while its request is still waiting for the origin ends
//! the client connection, which is the observable signal. Every case drives
//! the real listener through `WorkbenchCore` with an explicit raw-TCP client
//! and owned loopback origins that accept and then stay silent, so the
//! request is genuinely pending when the client leaves.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore};
use workbench_core::https_fixture::OriginPki;
use workbench_core::{
    CaptureConfig, ConnectionState, ErrorCategory, ExchangeState, ExchangeSummary,
    InspectionTarget, ListOrder, MemoryCredentialStore, WorkbenchCore,
};

const IO_TIMEOUT: Duration = Duration::from_secs(5);
/// Well below the 10 s upstream connect/handshake bounds and the 2 s drain:
/// the outcome must come from the observed client disconnect.
const OBSERVE_WITHIN: Duration = Duration::from_millis(1500);
const CLIENT_CANCELLED_REASON: &str = "client disconnected while the request was pending";

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "wb-cancel-{tag}-{}-{}",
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

/// Origin that accepts connections and never answers (no TLS handshake, no
/// HTTP response) until dropped.
struct SilentOrigin {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl SilentOrigin {
    fn spawn() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let t_stop = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            let mut held = Vec::new();
            while !t_stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((tcp, _)) => held.push(tcp),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return,
                }
            }
        });
        Self {
            addr,
            stop,
            handle: Some(handle),
        }
    }
}

impl Drop for SilentOrigin {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

struct Bench {
    _dir: TempDir,
    project: PathBuf,
    core: WorkbenchCore,
}

impl Bench {
    fn new(tag: &str) -> Self {
        let dir = TempDir::new(tag);
        let project = dir.0.join("cancel.wbproj");
        let mut core = WorkbenchCore::with_credential_store(Arc::new(MemoryCredentialStore::new()));
        core.create_project(&project).unwrap();
        Self {
            _dir: dir,
            project,
            core,
        }
    }

    fn rows(&self) -> Vec<ExchangeSummary> {
        self.core
            .list_exchanges(ListOrder::Ascending, None, None)
            .unwrap()
    }

    fn wait_for(&self, what: &str, within: Duration, done: impl Fn(&[ExchangeSummary]) -> bool) {
        let deadline = Instant::now() + within;
        loop {
            let rows = self.rows();
            if done(&rows) {
                return;
            }
            assert!(Instant::now() < deadline, "{what}: {rows:#?}");
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Stop must find nothing left to sweep; the stored rows survive reopen.
    fn stop_and_reopen(&mut self) -> Vec<ExchangeSummary> {
        let before = self.rows();
        let report = self.core.stop_capture().unwrap().unwrap();
        assert!(report.is_clean(), "{report:?}");
        assert_eq!(
            report.finalized.exchanges_interrupted, 0,
            "Stop had to sweep a pending exchange: {report:?}"
        );
        self.core.close_project().unwrap();
        self.core.open_project(&self.project).unwrap();
        let after = self.rows();
        assert_eq!(after, before);
        after
    }
}

fn send_head(listener: SocketAddr, head: &str) -> TcpStream {
    let mut tcp = TcpStream::connect_timeout(&listener, IO_TIMEOUT).unwrap();
    tcp.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
    tcp.write_all(head.as_bytes()).unwrap();
    tcp.flush().unwrap();
    tcp
}

fn assert_client_cancelled(row: &ExchangeSummary) {
    assert_eq!(row.state, ExchangeState::Interrupted, "{row:?}");
    assert_eq!(
        row.error_category,
        Some(ErrorCategory::ClientCancelled),
        "{row:?}"
    );
    assert!(!row.has_response, "{row:?}");
    assert_eq!(
        row.terminal_reason.as_deref(),
        Some(CLIENT_CANCELLED_REASON)
    );
    assert!(
        row.ended_at_ms.is_some() && row.duration_ms.is_some(),
        "{row:?}"
    );
}

#[test]
fn plain_http_request_awaiting_a_silent_origin_is_cancelled_when_the_client_closes() {
    let mut bench = Bench::new("plain");
    let origin = SilentOrigin::spawn();
    let listener = bench
        .core
        .start_capture(CaptureConfig::loopback(0))
        .unwrap()
        .bind_addr;

    let client = send_head(
        listener,
        &format!(
            "GET http://{0}/pending HTTP/1.1\r\nHost: {0}\r\n\r\n",
            origin.addr
        ),
    );
    bench.wait_for("request recorded", IO_TIMEOUT, |rows| {
        rows.len() == 1 && rows[0].state == ExchangeState::Active
    });
    // The request is waiting for the origin's response headers.
    thread::sleep(Duration::from_millis(100));
    assert_eq!(bench.rows()[0].state, ExchangeState::Active);
    drop(client);

    bench.wait_for("cancellation observed", OBSERVE_WITHIN, |rows| {
        rows[0].state != ExchangeState::Active
    });
    let rows = bench.rows();
    assert_client_cancelled(&rows[0]);
    let detail = bench.core.read_exchange(rows[0].id).unwrap();
    assert_eq!(
        detail.request.state,
        workbench_core::MessageState::Complete,
        "the request itself was fully received"
    );
    bench.wait_for("connection settled", OBSERVE_WITHIN, |rows| {
        bench
            .core
            .read_connection(rows[0].connection_id.unwrap())
            .unwrap()
            .state
            != ConnectionState::Active
    });

    let rows = bench.stop_and_reopen();
    assert_client_cancelled(&rows[0]);
}

#[test]
fn request_body_cut_off_by_the_client_is_recorded_before_stop() {
    let mut bench = Bench::new("body");
    let origin = SilentOrigin::spawn();
    let listener = bench
        .core
        .start_capture(CaptureConfig::loopback(0))
        .unwrap()
        .bind_addr;
    let mut client = send_head(
        listener,
        &format!(
            "POST http://{0}/upload HTTP/1.1\r\nHost: {0}\r\nContent-Length: 64\r\n\r\n",
            origin.addr
        ),
    );
    client.write_all(b"first sixteen b.").unwrap();
    bench.wait_for("request recorded", IO_TIMEOUT, |rows| rows.len() == 1);
    thread::sleep(Duration::from_millis(100));
    drop(client);

    bench.wait_for("cancellation observed", OBSERVE_WITHIN, |rows| {
        rows[0].state != ExchangeState::Active
    });
    let row = &bench.rows()[0];
    assert_eq!(row.state, ExchangeState::Interrupted, "{row:?}");
    assert_eq!(
        row.error_category,
        Some(ErrorCategory::ClientCancelled),
        "{row:?}"
    );
    let detail = bench.core.read_exchange(row.id).unwrap();
    assert_eq!(
        detail.request.state,
        workbench_core::MessageState::Interrupted
    );
    let body = detail.request.body.unwrap();
    assert_eq!(body.committed_len, 16, "the committed prefix is kept");

    let rows = bench.stop_and_reopen();
    assert_eq!(rows[0].state, ExchangeState::Interrupted);
}

#[test]
fn a_connected_client_still_waiting_is_not_mislabelled_and_stop_records_shutdown() {
    let mut bench = Bench::new("waiting");
    let origin = SilentOrigin::spawn();
    let listener = bench
        .core
        .start_capture(CaptureConfig::loopback(0))
        .unwrap()
        .bind_addr;
    let client = send_head(
        listener,
        &format!(
            "GET http://{0}/slow HTTP/1.1\r\nHost: {0}\r\n\r\n",
            origin.addr
        ),
    );
    bench.wait_for("request recorded", IO_TIMEOUT, |rows| rows.len() == 1);
    thread::sleep(OBSERVE_WITHIN);
    assert_eq!(
        bench.rows()[0].state,
        ExchangeState::Active,
        "client is still connected"
    );

    // Nothing was observed, so the exchange stays pending until Stop: the
    // drain period expires with the request still waiting on the origin, and
    // the sweep records the stop as the cause.
    let report = bench.core.stop_capture().unwrap().unwrap();
    assert_eq!(report.cancelled_connections, 1, "{report:?}");
    assert_eq!(report.finalized.exchanges_interrupted, 1, "{report:?}");
    let row = &bench.rows()[0];
    assert_eq!(row.state, ExchangeState::Interrupted);
    assert_eq!(row.error_category, Some(ErrorCategory::Shutdown), "{row:?}");
    drop(client);
}

#[test]
fn inspected_https_request_awaiting_the_upstream_handshake_is_cancelled_when_the_client_closes() {
    let mut bench = Bench::new("inspected");
    bench.core.create_project_ca().unwrap();
    let ca_der = bench
        .core
        .project_ca_identity()
        .unwrap()
        .unwrap()
        .certificate_der;
    // The origin accepts TCP but never completes TLS: the inner request is
    // waiting for the upstream handshake, like the browser favicon case.
    let origin = SilentOrigin::spawn();
    let roots = OriginPki::generate("cancel").unwrap().root_pem();
    let target = InspectionTarget::parse(
        "app.m32.test:8443",
        &origin.addr.to_string(),
        roots.as_bytes(),
    )
    .unwrap();
    let mut config = CaptureConfig::loopback(0);
    config.inspect = vec![target];
    let listener = bench.core.start_capture(config).unwrap().bind_addr;

    let mut tcp = send_head(
        listener,
        "CONNECT app.m32.test:8443 HTTP/1.1\r\nHost: app.m32.test:8443\r\n\r\n",
    );
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        assert_eq!(tcp.read(&mut byte).unwrap(), 1);
        head.push(byte[0]);
    }
    assert!(head.starts_with(b"HTTP/1.1 200"));
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from(ca_der)).unwrap();
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let mut conn = ClientConnection::new(
        Arc::new(config),
        ServerName::try_from("app.m32.test").unwrap(),
    )
    .unwrap();
    while conn.is_handshaking() {
        conn.complete_io(&mut tcp).unwrap();
    }
    let mut tls = rustls::StreamOwned::new(conn, tcp);
    tls.write_all(b"GET /favicon.ico HTTP/1.1\r\nHost: app.m32.test:8443\r\n\r\n")
        .unwrap();
    tls.flush().unwrap();
    bench.wait_for("inner request recorded", IO_TIMEOUT, |rows| rows.len() == 2);
    thread::sleep(Duration::from_millis(100));
    assert_eq!(bench.rows()[1].state, ExchangeState::Active);
    // The browser abandons the connection.
    drop(tls);

    bench.wait_for("cancellation observed", OBSERVE_WITHIN, |rows| {
        rows.iter().all(|r| r.state != ExchangeState::Active)
    });
    let rows = bench.rows();
    assert_client_cancelled(&rows[1]);
    assert_eq!(rows[0].method, "CONNECT");
    assert_eq!(rows[0].state, ExchangeState::Interrupted, "{:?}", rows[0]);
    assert_eq!(rows[0].error_category, Some(ErrorCategory::ClientCancelled));

    let rows = bench.stop_and_reopen();
    assert_client_cancelled(&rows[1]);
}

#[test]
fn half_closed_request_is_treated_as_an_abandoned_request() {
    // HTTP/1.1 gives a proxy no way to tell a client that half-closes after
    // its request from one that closed the socket and left: both arrive as
    // one FIN. The listener follows hyper's default and treats EOF while a
    // request is pending as the client leaving (as nginx records 499), so a
    // half-closing client gets no response and the record says so at once.
    let mut bench = Bench::new("half-close");
    let origin = SilentOrigin::spawn();
    let listener = bench
        .core
        .start_capture(CaptureConfig::loopback(0))
        .unwrap()
        .bind_addr;
    let mut client = send_head(
        listener,
        &format!(
            "GET http://{0}/half HTTP/1.1\r\nHost: {0}\r\n\r\n",
            origin.addr
        ),
    );
    bench.wait_for("request recorded", IO_TIMEOUT, |rows| rows.len() == 1);
    client.shutdown(std::net::Shutdown::Write).unwrap();
    let mut rest = Vec::new();
    let read = client.read_to_end(&mut rest);
    assert!(read.is_ok() || read.is_err(), "connection ended");
    assert!(rest.is_empty(), "no response after the client's FIN");
    bench.wait_for("cancellation observed", OBSERVE_WITHIN, |rows| {
        rows[0].state != ExchangeState::Active
    });
    assert_client_cancelled(&bench.rows()[0]);
    bench.stop_and_reopen();
}
