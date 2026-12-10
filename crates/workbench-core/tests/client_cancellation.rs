//! Client cancellation of a pending request is recorded when it is observed,
//! and a client that half-closes after its request still gets its response
//! (`docs/specs/capture.md`: one terminal outcome per direction with an error
//! category).
//!
//! - A reset (RST) while a request is pending is observable: the exchange is
//!   recorded as `client_cancelled` at once, even when the origin is silent,
//!   with or without a half-close before it.
//! - A half-close after a complete request (TCP FIN, or TLS `close_notify`
//!   inside an inspected session) is legitimate: the delayed response is
//!   delivered and the exchange completes.
//! - A bare FIN from a client that closed and left is indistinguishable from
//!   a half-close, so such a request stays pending until Stop.
//!
//! Every case drives the real listener through `WorkbenchCore` with explicit
//! raw-TCP clients and owned loopback origins, checks that Stop has nothing
//! left to sweep for observed outcomes, and reopens the project.

use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore};
use workbench_core::https_fixture::{FIXTURE_RESPONSE_BODY, OriginLeaf, OriginPki};
use workbench_core::{
    CaptureConfig, ConnectionState, ErrorCategory, ExchangeState, ExchangeSummary,
    InspectionTarget, ListOrder, MemoryCredentialStore, MessageState, WorkbenchCore,
};

const IO_TIMEOUT: Duration = Duration::from_secs(5);
/// Well below the 10 s upstream connect/handshake bounds and the 2 s drain:
/// the outcome must come from the observed client reset.
const OBSERVE_WITHIN: Duration = Duration::from_millis(1500);
/// How long the delayed origins wait before answering.
const ORIGIN_DELAY: Duration = Duration::from_millis(400);
const CLIENT_CANCELLED_REASON: &str = "client disconnected while the request was pending";
const DELAYED_BODY: &str = "m3.2 delayed origin: complete response body\n";
const HOST: &str = "app.m32.test";
const HOST_PORT: &str = "app.m32.test:8443";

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

/// Plain HTTP origin: silent (accepts and never answers) or delayed (reads
/// the request head and answers after [`ORIGIN_DELAY`]).
struct Origin {
    addr: SocketAddr,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Origin {
    fn silent() -> Self {
        Self::spawn(false)
    }

    fn delayed() -> Self {
        Self::spawn(true)
    }

    fn spawn(answer: bool) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let t_stop = Arc::clone(&stop);
        let handle = thread::spawn(move || {
            let mut held = Vec::new();
            while !t_stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((mut tcp, _)) if answer => {
                        tcp.set_nonblocking(false).unwrap();
                        tcp.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
                        thread::spawn(move || {
                            let head = read_head(&mut tcp).unwrap_or_default();
                            let len = content_length(&head);
                            let mut body = vec![0u8; len];
                            let _ = tcp.read_exact(&mut body);
                            thread::sleep(ORIGIN_DELAY);
                            let _ = write!(
                                tcp,
                                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n{DELAYED_BODY}",
                                DELAYED_BODY.len()
                            );
                            let _ = tcp.flush();
                            thread::sleep(Duration::from_millis(200));
                        });
                    }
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

impl Drop for Origin {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn read_head(stream: &mut impl Read) -> std::io::Result<String> {
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte)? == 0 {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        head.push(byte[0]);
    }
    Ok(String::from_utf8_lossy(&head).into_owned())
}

fn content_length(head: &str) -> usize {
    head.lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            name.trim()
                .eq_ignore_ascii_case("content-length")
                .then(|| value.trim().parse().ok())
                .flatten()
        })
        .unwrap_or(0)
}

/// Reads one response (head plus `Content-Length` body).
fn read_response(stream: &mut impl Read) -> (String, Vec<u8>) {
    let head = read_head(stream).expect("response head");
    let mut body = vec![0u8; content_length(&head)];
    stream.read_exact(&mut body).expect("response body");
    (head, body)
}

/// Aborts a connection with a TCP reset (RST) instead of a FIN.
fn reset(tcp: TcpStream) {
    socket2::SockRef::from(&tcp)
        .set_linger(Some(Duration::ZERO))
        .unwrap();
    drop(tcp);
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

    fn start(&mut self) -> SocketAddr {
        self.core
            .start_capture(CaptureConfig::loopback(0))
            .unwrap()
            .bind_addr
    }

    /// Starts with `app.m32.test:8443` selected for inspection, served by
    /// `upstream` and trusting `roots_pem`. Returns the listener and the
    /// project CA certificate the client trusts.
    fn start_inspecting(&mut self, upstream: SocketAddr, roots_pem: &str) -> (SocketAddr, Vec<u8>) {
        self.core.create_project_ca().unwrap();
        let ca = self
            .core
            .project_ca_identity()
            .unwrap()
            .unwrap()
            .certificate_der;
        let target =
            InspectionTarget::parse(HOST_PORT, &upstream.to_string(), roots_pem.as_bytes())
                .unwrap();
        let mut config = CaptureConfig::loopback(0);
        config.inspect = vec![target];
        (self.core.start_capture(config).unwrap().bind_addr, ca)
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
        let report = self.core.stop_capture().unwrap().unwrap();
        assert!(report.is_clean(), "{report:?}");
        assert_eq!(
            report.finalized.exchanges_interrupted, 0,
            "Stop had to sweep a pending exchange: {report:?}"
        );
        let before = self.rows();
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

fn get(origin: SocketAddr, path: &str) -> String {
    format!("GET http://{origin}{path} HTTP/1.1\r\nHost: {origin}\r\n\r\n")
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

fn assert_complete_with_body(bench: &Bench, row: &ExchangeSummary, body: &[u8]) {
    assert_eq!(row.state, ExchangeState::Complete, "{row:?}");
    assert_eq!(row.status_code, Some(200));
    let detail = bench.core.read_exchange(row.id).unwrap();
    let resp = detail.response.unwrap();
    let meta = resp.body.unwrap();
    let range = bench.core.read_body_range(meta.id, 0, 4096).unwrap();
    assert_eq!(range.bytes, body);
}

/// Opens `CONNECT app.m32.test:8443` and completes TLS trusting only `ca`.
fn open_inspected(
    listener: SocketAddr,
    ca: &[u8],
) -> rustls::StreamOwned<ClientConnection, TcpStream> {
    let mut tcp = send_head(
        listener,
        &format!("CONNECT {HOST_PORT} HTTP/1.1\r\nHost: {HOST_PORT}\r\n\r\n"),
    );
    let head = read_head(&mut tcp).unwrap();
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let mut roots = RootCertStore::empty();
    roots.add(CertificateDer::from(ca.to_vec())).unwrap();
    #[allow(deprecated)]
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = ClientConfig::builder_with_provider(provider)
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    let mut conn =
        ClientConnection::new(Arc::new(config), ServerName::try_from(HOST).unwrap()).unwrap();
    while conn.is_handshaking() {
        conn.complete_io(&mut tcp).unwrap();
    }
    rustls::StreamOwned::new(conn, tcp)
}

// --- Observable resets -------------------------------------------------------------

#[test]
fn plain_http_reset_while_waiting_on_a_silent_origin_is_recorded_promptly() {
    let mut bench = Bench::new("plain-reset");
    let origin = Origin::silent();
    let listener = bench.start();
    let client = send_head(listener, &get(origin.addr, "/pending"));
    bench.wait_for("request recorded", IO_TIMEOUT, |rows| {
        rows.len() == 1 && rows[0].state == ExchangeState::Active
    });
    thread::sleep(Duration::from_millis(100));
    assert_eq!(bench.rows()[0].state, ExchangeState::Active);
    reset(client);

    bench.wait_for("reset observed", OBSERVE_WITHIN, |rows| {
        rows[0].state != ExchangeState::Active
    });
    let rows = bench.rows();
    assert_client_cancelled(&rows[0]);
    let detail = bench.core.read_exchange(rows[0].id).unwrap();
    assert_eq!(
        detail.request.state,
        MessageState::Complete,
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
fn reset_after_a_half_close_is_still_recorded_promptly() {
    let mut bench = Bench::new("half-then-reset");
    let origin = Origin::silent();
    let listener = bench.start();
    let client = send_head(listener, &get(origin.addr, "/half-then-reset"));
    bench.wait_for("request recorded", IO_TIMEOUT, |rows| rows.len() == 1);
    client.shutdown(Shutdown::Write).unwrap();
    // The half-close alone does not cancel the request.
    thread::sleep(Duration::from_millis(300));
    assert_eq!(bench.rows()[0].state, ExchangeState::Active);
    reset(client);

    if cfg!(windows) {
        // Windows keeps reporting the earlier FIN and sets no socket error
        // or lost peer for a reset that follows it; it surfaces only when a
        // write fails (and a first short write still succeeds). With a silent
        // origin nothing is written, so the request stays pending and Stop
        // records the stop as its cause.
        thread::sleep(OBSERVE_WITHIN);
        assert_eq!(bench.rows()[0].state, ExchangeState::Active);
        let report = bench.core.stop_capture().unwrap().unwrap();
        assert_eq!(report.finalized.exchanges_interrupted, 1, "{report:?}");
        let row = &bench.rows()[0];
        assert_eq!(row.error_category, Some(ErrorCategory::Shutdown), "{row:?}");
        return;
    }
    bench.wait_for("reset observed", OBSERVE_WITHIN, |rows| {
        rows[0].state != ExchangeState::Active
    });
    assert_client_cancelled(&bench.rows()[0]);
    let rows = bench.stop_and_reopen();
    assert_client_cancelled(&rows[0]);
}

#[test]
fn request_body_cut_off_by_the_client_is_recorded_before_stop() {
    let mut bench = Bench::new("body");
    let origin = Origin::silent();
    let listener = bench.start();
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
    // A FIN before the declared body length is a truncated request, not a
    // half-close.
    drop(client);

    bench.wait_for("truncation observed", OBSERVE_WITHIN, |rows| {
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
    assert_eq!(detail.request.state, MessageState::Interrupted);
    let body = detail.request.body.unwrap();
    assert_eq!(body.committed_len, 16, "the committed prefix is kept");
    let rows = bench.stop_and_reopen();
    assert_eq!(rows[0].state, ExchangeState::Interrupted);
}

#[test]
fn inspected_https_reset_while_awaiting_the_upstream_handshake_is_recorded_promptly() {
    let mut bench = Bench::new("inspected-reset");
    // The origin accepts TCP but never completes TLS: the inner request is
    // waiting for the upstream handshake, like the browser favicon case.
    let origin = Origin::silent();
    let roots = OriginPki::generate("cancel").unwrap().root_pem();
    let (listener, ca) = bench.start_inspecting(origin.addr, &roots);
    let mut tls = open_inspected(listener, &ca);
    tls.write_all(format!("GET /favicon.ico HTTP/1.1\r\nHost: {HOST_PORT}\r\n\r\n").as_bytes())
        .unwrap();
    tls.flush().unwrap();
    bench.wait_for("inner request recorded", IO_TIMEOUT, |rows| rows.len() == 2);
    thread::sleep(Duration::from_millis(100));
    assert_eq!(bench.rows()[1].state, ExchangeState::Active);
    reset(tls.sock);

    bench.wait_for("reset observed", OBSERVE_WITHIN, |rows| {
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
fn inspected_https_reset_after_close_notify_is_recorded_promptly() {
    let mut bench = Bench::new("inspected-notify-reset");
    let origin = Origin::silent();
    let roots = OriginPki::generate("cancel").unwrap().root_pem();
    let (listener, ca) = bench.start_inspecting(origin.addr, &roots);
    let mut tls = open_inspected(listener, &ca);
    tls.write_all(format!("GET /pending HTTP/1.1\r\nHost: {HOST_PORT}\r\n\r\n").as_bytes())
        .unwrap();
    tls.flush().unwrap();
    bench.wait_for("inner request recorded", IO_TIMEOUT, |rows| rows.len() == 2);
    tls.conn.send_close_notify();
    tls.flush().unwrap();
    thread::sleep(Duration::from_millis(300));
    assert_eq!(
        bench.rows()[1].state,
        ExchangeState::Active,
        "close_notify alone"
    );
    reset(tls.sock);

    bench.wait_for("reset observed", OBSERVE_WITHIN, |rows| {
        rows.iter().all(|r| r.state != ExchangeState::Active)
    });
    assert_client_cancelled(&bench.rows()[1]);
    let rows = bench.stop_and_reopen();
    assert_client_cancelled(&rows[1]);
}

// --- Legitimate half-close ------------------------------------------------------

#[test]
fn half_closed_plain_request_gets_its_delayed_response() {
    let mut bench = Bench::new("half-close");
    let origin = Origin::delayed();
    let listener = bench.start();

    // GET, then FIN, then keep reading.
    let mut client = send_head(listener, &get(origin.addr, "/half"));
    client.shutdown(Shutdown::Write).unwrap();
    let started = Instant::now();
    let (head, body) = read_response(&mut client);
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(started.elapsed() >= ORIGIN_DELAY - Duration::from_millis(50));
    assert_eq!(body, DELAYED_BODY.as_bytes());
    assert!(
        head.to_ascii_lowercase().contains("connection: close"),
        "{head}"
    );
    let mut rest = Vec::new();
    let _ = client.read_to_end(&mut rest);
    assert!(rest.is_empty(), "the listener closes after the response");

    // POST with a complete body, FIN right after the last body byte.
    let mut client = send_head(
        listener,
        &format!(
            "POST http://{0}/half-post HTTP/1.1\r\nHost: {0}\r\nContent-Length: 11\r\n\r\nhello world",
            origin.addr
        ),
    );
    client.shutdown(Shutdown::Write).unwrap();
    let (head, body) = read_response(&mut client);
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(body, DELAYED_BODY.as_bytes());

    // Control: a client that does not half-close.
    let mut control = send_head(listener, &get(origin.addr, "/control"));
    let (head, body) = read_response(&mut control);
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert_eq!(body, DELAYED_BODY.as_bytes());
    drop(control);

    bench.wait_for("exchanges settled", IO_TIMEOUT, |rows| {
        rows.len() == 3 && rows.iter().all(|r| r.state != ExchangeState::Active)
    });
    let rows = bench.stop_and_reopen();
    for row in &rows {
        assert_complete_with_body(&bench, row, DELAYED_BODY.as_bytes());
    }
    let post = bench.core.read_exchange(rows[1].id).unwrap();
    assert_eq!(post.request.state, MessageState::Complete);
    assert_eq!(post.request.body.unwrap().committed_len, 11);
}

#[test]
fn inspected_https_close_notify_then_reading_gets_the_delayed_response() {
    let mut bench = Bench::new("inspected-half-close");
    let pki = OriginPki::generate("delayed").unwrap();
    let origin = pki
        .spawn_origin_delayed(HOST, OriginLeaf::Valid, ORIGIN_DELAY)
        .unwrap();
    let (listener, ca) = bench.start_inspecting(origin.addr(), &pki.root_pem());
    let mut tls = open_inspected(listener, &ca);
    tls.write_all(format!("GET /notify HTTP/1.1\r\nHost: {HOST_PORT}\r\n\r\n").as_bytes())
        .unwrap();
    tls.flush().unwrap();
    // TLS close_notify (our write side is done), then keep reading.
    tls.conn.send_close_notify();
    tls.flush().unwrap();
    let started = Instant::now();
    let (head, body) = read_response(&mut tls);
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    assert!(started.elapsed() >= ORIGIN_DELAY - Duration::from_millis(50));
    assert_eq!(body, FIXTURE_RESPONSE_BODY);
    assert_eq!(origin.requests(), 1);
    let mut rest = Vec::new();
    let _ = tls.read_to_end(&mut rest);
    drop(tls);

    bench.wait_for("session settled", IO_TIMEOUT, |rows| {
        rows.len() == 2 && rows.iter().all(|r| r.state != ExchangeState::Active)
    });
    let rows = bench.stop_and_reopen();
    assert_complete_with_body(&bench, &rows[1], FIXTURE_RESPONSE_BODY);
    assert_eq!(rows[0].method, "CONNECT");
    assert_ne!(rows[0].state, ExchangeState::Active);
}

// --- Not observable ---------------------------------------------------------------

#[test]
fn a_waiting_client_and_a_bare_fin_stay_pending_until_stop() {
    let mut bench = Bench::new("waiting");
    let origin = Origin::silent();
    let listener = bench.start();
    // One client stays connected; the other closes with a FIN and leaves,
    // which looks exactly like a half-close.
    let waiting = send_head(listener, &get(origin.addr, "/slow"));
    let gone = send_head(listener, &get(origin.addr, "/gone"));
    bench.wait_for("requests recorded", IO_TIMEOUT, |rows| rows.len() == 2);
    drop(gone);
    thread::sleep(OBSERVE_WITHIN);
    assert!(
        bench
            .rows()
            .iter()
            .all(|r| r.state == ExchangeState::Active),
        "neither is observably cancelled"
    );

    // The drain period expires with both still waiting on the origin; the
    // sweep records the stop as their cause.
    let report = bench.core.stop_capture().unwrap().unwrap();
    assert_eq!(report.finalized.exchanges_interrupted, 2, "{report:?}");
    for row in bench.rows() {
        assert_eq!(row.state, ExchangeState::Interrupted);
        assert_eq!(row.error_category, Some(ErrorCategory::Shutdown), "{row:?}");
    }
    drop(waiting);
}
