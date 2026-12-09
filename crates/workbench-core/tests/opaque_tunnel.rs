//! M3.2 opaque HTTPS `CONNECT` pass-through integration tests
//! (`docs/specs/capture.md`, tunnel increment).
//!
//! Every case drives the real product listener through `WorkbenchCore` with an
//! explicitly configured raw-TCP client (no system or environment proxy) and
//! an owned loopback TLS origin whose CA and leaf are generated per test. The
//! client trusts only that origin CA, so a successful handshake proves the
//! origin is authenticated end to end and no project CA or trust change is
//! involved. Synthetic markers are sent inside TLS, in the CONNECT request's
//! `Proxy-Authorization` and in the TLS SNI; the project files must contain
//! none of them and no window of the recorded ciphertext, while the tunnel
//! metadata survives reopen.

use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection};
use workbench_core::{
    CaptureConfig, ConnectionState, ErrorCategory, ExchangeState, ExchangeSummary, ListOrder,
    ListenerState, MessageState, WorkbenchCore,
};

const IO_TIMEOUT: Duration = Duration::from_secs(5);
const REBIND_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_HEAD: usize = 16 * 1024;

/// Name the origin certificate is issued for; sent only inside the tunnel (SNI).
const ORIGIN_NAME: &str = "origin.m32-tunnel.test";
const REQUEST_MARKER: &str = "m32-tunnel-request-marker-7c1e";
const RESPONSE_MARKER: &str = "m32-tunnel-response-marker-93ab";
/// `Basic` credentials for `m32-tunnel-proxy-auth`.
const PROXY_AUTH: &str = "Basic bTMyLXR1bm5lbC1wcm94eS1hdXRo";
const PROXY_AUTH_DECODED: &str = "m32-tunnel-proxy-auth";
/// Sliding window used to look for recorded ciphertext in project files.
const CIPHERTEXT_WINDOW: usize = 32;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "wb-m32-tunnel-{tag}-{}-{}",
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

/// *ring* provider for the fixture's loopback TLS. rustls 0.23.48 deprecates
/// it only for lacking post-quantum key exchange, which this synthetic origin
/// does not need; it avoids the aws-lc-rs native build toolchain.
#[allow(deprecated)]
fn fixture_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Locally generated origin CA and leaf for [`ORIGIN_NAME`].
struct OriginIdentity {
    ca_der: CertificateDer<'static>,
    leaf_der: CertificateDer<'static>,
    leaf_key_der: Vec<u8>,
}

impl OriginIdentity {
    fn generate() -> Self {
        let ca_key = KeyPair::generate().unwrap();
        let mut ca_params = CertificateParams::new(Vec::<String>::new()).unwrap();
        ca_params
            .distinguished_name
            .push(DnType::CommonName, "m32 tunnel fixture origin CA");
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let ca_cert = ca_params.self_signed(&ca_key).unwrap();
        let issuer = Issuer::new(ca_params, ca_key);

        let leaf_key = KeyPair::generate().unwrap();
        let mut leaf_params = CertificateParams::new(vec![ORIGIN_NAME.to_string()]).unwrap();
        leaf_params
            .distinguished_name
            .push(DnType::CommonName, ORIGIN_NAME);
        let leaf_cert = leaf_params.signed_by(&leaf_key, &issuer).unwrap();

        Self {
            ca_der: ca_cert.der().clone(),
            leaf_der: leaf_cert.der().clone(),
            leaf_key_der: leaf_key.serialize_der(),
        }
    }

    fn server_config(&self) -> Arc<ServerConfig> {
        let config = ServerConfig::builder_with_provider(fixture_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_no_client_auth()
            .with_single_cert(
                vec![self.leaf_der.clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.leaf_key_der.clone())),
            )
            .unwrap();
        Arc::new(config)
    }

    /// Client configuration trusting only this origin's CA.
    fn client_config(&self) -> Arc<ClientConfig> {
        let mut roots = RootCertStore::empty();
        roots.add(self.ca_der.clone()).unwrap();
        let config = ClientConfig::builder_with_provider(fixture_provider())
            .with_safe_default_protocol_versions()
            .unwrap()
            .with_root_certificates(roots)
            .with_no_client_auth();
        Arc::new(config)
    }
}

/// What the origin does after answering the first request.
#[derive(Clone, Copy, PartialEq, Eq)]
enum OriginMode {
    /// Send close_notify and FIN, then wait for the client to close.
    CloseAfterResponse,
    /// Keep the TLS session open until the peer goes away.
    HoldOpen,
}

/// Plaintext request the origin decrypted.
struct OriginReport {
    request: Vec<u8>,
}

fn spawn_origin(
    identity: &OriginIdentity,
    mode: OriginMode,
) -> (SocketAddr, JoinHandle<OriginReport>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let config = identity.server_config();
    let handle = thread::spawn(move || {
        let tcp = accept_bounded(&listener).expect("origin accept");
        let mut tls = rustls::StreamOwned::new(ServerConnection::new(config).unwrap(), tcp);
        let request = read_until(&mut tls, b"\r\n\r\n").expect("origin read request");
        let body = format!("{RESPONSE_MARKER}: decrypted only by the client\n");
        let connection = match mode {
            OriginMode::CloseAfterResponse => "close",
            OriginMode::HoldOpen => "keep-alive",
        };
        write!(
            tls,
            "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: {connection}\r\n\r\n{body}",
            body.len()
        )
        .unwrap();
        tls.flush().unwrap();
        if mode == OriginMode::CloseAfterResponse {
            tls.conn.send_close_notify();
            tls.flush().unwrap();
            tls.sock.shutdown(Shutdown::Write).unwrap();
        }
        // Wait for the client's close_notify, EOF or reset.
        let mut sink = Vec::new();
        let _ = tls.read_to_end(&mut sink);
        OriginReport { request }
    });
    (addr, handle)
}

/// Raw TCP stream that records every byte sent and received through it.
struct Wire {
    tcp: TcpStream,
    sent: Vec<u8>,
    received: Vec<u8>,
}

impl Read for Wire {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.tcp.read(buf)?;
        self.received.extend_from_slice(&buf[..n]);
        Ok(n)
    }
}

impl Write for Wire {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.tcp.write(buf)?;
        self.sent.extend_from_slice(&buf[..n]);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.tcp.flush()
    }
}

type TlsClient = rustls::StreamOwned<ClientConnection, Wire>;

fn read_until(stream: &mut impl Read, terminator: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(terminator) {
        if buf.len() >= MAX_HEAD {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "head too large",
            ));
        }
        if stream.read(&mut byte)? == 0 {
            return Err(std::io::Error::new(ErrorKind::UnexpectedEof, "eof in head"));
        }
        buf.push(byte[0]);
    }
    Ok(buf)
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

fn connect_bounded(addr: SocketAddr) -> TcpStream {
    let stream = TcpStream::connect_timeout(&addr, IO_TIMEOUT).unwrap();
    stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
    stream.set_write_timeout(Some(IO_TIMEOUT)).unwrap();
    stream
}

/// Sends `CONNECT target` through the listener and returns the response head.
fn send_connect(listener: SocketAddr, target: &str) -> (TcpStream, String) {
    let mut tcp = connect_bounded(listener);
    write!(
        tcp,
        "CONNECT {target} HTTP/1.1\r\nHost: {target}\r\nProxy-Authorization: {PROXY_AUTH}\r\nUser-Agent: m32-tunnel-fixture\r\n\r\n"
    )
    .unwrap();
    let head = read_until(&mut tcp, b"\r\n\r\n").expect("CONNECT response head");
    (tcp, String::from_utf8(head).unwrap())
}

/// Opens a tunnel to `origin`, completes TLS trusting only the origin CA,
/// sends one request and reads the response head and body.
fn open_tls_tunnel(
    listener: SocketAddr,
    origin: SocketAddr,
    identity: &OriginIdentity,
) -> (TlsClient, Vec<u8>) {
    let (tcp, head) = send_connect(listener, &origin.to_string());
    assert!(
        head.starts_with("HTTP/1.1 200 Connection Established\r\n"),
        "unexpected CONNECT response: {head:?}"
    );
    let lower = head.to_ascii_lowercase();
    assert!(
        !lower.contains("content-length") && !lower.contains("transfer-encoding"),
        "a successful CONNECT response must not frame a body: {head:?}"
    );

    let wire = Wire {
        tcp,
        sent: Vec::new(),
        received: Vec::new(),
    };
    let server_name = ServerName::try_from(ORIGIN_NAME).unwrap();
    let conn = ClientConnection::new(identity.client_config(), server_name).unwrap();
    let mut tls = rustls::StreamOwned::new(conn, wire);
    write!(
        tls,
        "GET /{REQUEST_MARKER} HTTP/1.1\r\nHost: {ORIGIN_NAME}\r\nX-Marker: {REQUEST_MARKER}\r\n\r\n"
    )
    .unwrap();
    tls.flush().unwrap();

    // The client authenticated exactly the origin's own certificate.
    let peer = tls
        .conn
        .peer_certificates()
        .expect("handshake completed with peer certificates");
    assert_eq!(peer.len(), 1);
    assert_eq!(peer[0].as_ref(), identity.leaf_der.as_ref());

    let resp_head = read_until(&mut tls, b"\r\n\r\n").expect("TLS response head");
    let resp_head = String::from_utf8(resp_head).unwrap();
    assert!(
        resp_head.starts_with("HTTP/1.1 200 OK\r\n"),
        "{resp_head:?}"
    );
    let len: usize = resp_head
        .lines()
        .find_map(|l| l.strip_prefix("Content-Length: "))
        .unwrap()
        .trim()
        .parse()
        .unwrap();
    let mut body = vec![0u8; len];
    tls.read_exact(&mut body).unwrap();
    assert!(String::from_utf8_lossy(&body).contains(RESPONSE_MARKER));
    (tls, body)
}

/// Closes the client side cleanly after the origin closed, and waits for the
/// listener to close the tunnel.
fn close_tls_tunnel(tls: &mut TlsClient) {
    let mut rest = Vec::new();
    tls.read_to_end(&mut rest)
        .expect("origin close_notify passes through the tunnel");
    assert!(rest.is_empty());
    tls.conn.send_close_notify();
    tls.flush().unwrap();
    tls.sock.tcp.shutdown(Shutdown::Write).unwrap();
    let mut tail = [0u8; 64];
    assert_eq!(
        tls.sock.read(&mut tail).unwrap(),
        0,
        "listener closes the tunnel after both directions end"
    );
}

/// Waits until every recorded exchange has left `Active`. A client socket
/// already half-closed by the relay reads EOF at once, so it cannot tell the
/// test when the relay task has recorded the end; Stop sent before that would
/// interrupt the still-open tunnel instead.
fn wait_for_settled_exchanges(core: &WorkbenchCore, expected: usize) {
    let deadline = Instant::now() + IO_TIMEOUT;
    loop {
        let rows = core
            .list_exchanges(ListOrder::Ascending, Some(expected + 1), None)
            .unwrap();
        if rows.len() == expected && rows.iter().all(|r| r.state != ExchangeState::Active) {
            return;
        }
        assert!(
            Instant::now() < deadline,
            "exchanges did not settle: {rows:?}"
        );
        thread::sleep(Duration::from_millis(10));
    }
}

fn assert_rebinds(addr: SocketAddr) {
    let start = Instant::now();
    loop {
        match TcpListener::bind(addr) {
            Ok(l) => {
                drop(l);
                return;
            }
            Err(_) if start.elapsed() < REBIND_TIMEOUT => {
                thread::sleep(Duration::from_millis(25));
            }
            Err(e) => panic!("{addr} not rebindable within {REBIND_TIMEOUT:?}: {e}"),
        }
    }
}

fn tunnel_reason(sent: usize, received: usize) -> String {
    format!(
        "opaque tunnel closed: {sent} bytes client->origin, {received} bytes origin->client; tunneled content was not captured"
    )
}

/// Asserts the metadata-only shape shared by every opened tunnel record.
fn assert_tunnel_metadata(core: &WorkbenchCore, row: &ExchangeSummary, origin: SocketAddr) {
    assert_eq!(row.method, "CONNECT");
    assert_eq!(row.authority, origin.to_string());
    assert_eq!(row.path, "");
    assert_eq!(row.status_code, Some(200));
    assert!(row.has_response);
    assert!(row.duration_ms.is_some());
    assert!(row.ended_at_ms.is_some_and(|end| end >= row.started_at_ms));

    let detail = core.read_exchange(row.id).unwrap();
    assert_eq!(detail.request.protocol_version, "HTTP/1.1");
    assert_eq!(detail.request.state, MessageState::Complete);
    assert!(
        detail.request.headers.is_empty(),
        "CONNECT request fields are not stored"
    );
    assert!(detail.request.body.is_none());
    let response = detail.response.expect("tunnel response recorded");
    assert_eq!(response.status_code, Some(200));
    assert_eq!(
        response.reason_phrase.as_deref(),
        Some("Connection Established")
    );
    assert!(response.headers.is_empty());
    assert!(
        response.body.is_none(),
        "tunneled bytes have no body record"
    );
}

fn project_file_bytes(dir: &Path) -> Vec<(PathBuf, Vec<u8>)> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|p| p.is_file())
        .map(|p| {
            let bytes = std::fs::read(&p).unwrap();
            (p, bytes)
        })
        .collect()
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && haystack.windows(needle.len()).any(|w| w == needle)
}

/// Asserts project files hold none of the plaintext markers and no window of
/// the recorded tunnel ciphertext, with a positive control proving the scan
/// reads the stored tunnel metadata.
fn assert_no_tunneled_content(dir: &Path, wires: &[(&[u8], &[u8])], authority: &str) {
    let files = project_file_bytes(dir);
    assert!(
        files.iter().any(|(_, b)| contains(b, authority.as_bytes())),
        "positive control: stored tunnel authority must be visible to the scan"
    );
    for (path, bytes) in &files {
        for marker in [
            REQUEST_MARKER,
            RESPONSE_MARKER,
            PROXY_AUTH,
            PROXY_AUTH_DECODED,
            ORIGIN_NAME,
            "m32-tunnel-fixture",
        ] {
            assert!(
                !contains(bytes, marker.as_bytes()),
                "{} contains tunneled or CONNECT-field marker {marker:?}",
                path.display()
            );
        }
        for (sent, received) in wires {
            for stream in [*sent, *received] {
                assert!(stream.len() >= CIPHERTEXT_WINDOW);
                for window in stream
                    .windows(CIPHERTEXT_WINDOW)
                    .step_by(CIPHERTEXT_WINDOW / 2)
                {
                    assert!(
                        !contains(bytes, window),
                        "{} contains a window of tunneled ciphertext",
                        path.display()
                    );
                }
            }
        }
    }

    let db = rusqlite::Connection::open(
        files
            .iter()
            .map(|(p, _)| p)
            .find(|p| p.extension().is_some_and(|e| e == "wbproj"))
            .unwrap(),
    )
    .unwrap();
    for table in ["bodies", "body_chunks", "message_headers"] {
        let rows: i64 = db
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 0, "{table} must stay empty for tunnel-only sessions");
    }
}

#[test]
fn opaque_tunnel_passes_tls_end_to_end_and_keeps_metadata_only_after_reopen() {
    let dir = TempDir::new("pass");
    let path = dir.0.join("tunnel.wbproj");
    let identity = OriginIdentity::generate();

    let mut core = WorkbenchCore::new();
    core.create_project(&path).unwrap();
    assert!(
        core.project_ca_identity().unwrap().is_none(),
        "pass-through needs no project CA identity"
    );
    let listener = core
        .start_capture(CaptureConfig::loopback(0))
        .unwrap()
        .bind_addr;

    let (origin, origin_thread) = spawn_origin(&identity, OriginMode::CloseAfterResponse);
    let (mut tls, _) = open_tls_tunnel(listener, origin, &identity);
    close_tls_tunnel(&mut tls);
    let report = origin_thread.join().unwrap();
    let origin_request = String::from_utf8(report.request).unwrap();
    assert!(origin_request.starts_with(&format!("GET /{REQUEST_MARKER} HTTP/1.1\r\n")));

    let (sent, received) = (tls.sock.sent.clone(), tls.sock.received.clone());
    wait_for_settled_exchanges(&core, 1);
    let stop = core.stop_capture().unwrap().expect("listener was running");
    assert!(stop.is_clean(), "{stop:?}");
    assert_eq!(stop.notice(), None);
    assert_eq!(stop.finalized.exchanges_interrupted, 0);
    assert_eq!(core.listener_state(), &ListenerState::Stopped);
    assert_rebinds(listener);

    let rows = core
        .list_exchanges(ListOrder::Ascending, Some(10), None)
        .unwrap();
    assert_eq!(rows.len(), 1);
    let id = rows[0].id;
    let project_id = core.project_info().unwrap().id.clone();
    core.close_project().unwrap();
    drop(core);

    // Metadata-only history survives reopen.
    let mut reopened = WorkbenchCore::new();
    assert_eq!(reopened.open_project(&path).unwrap().id, project_id);
    assert!(!reopened.last_recovery_report().unwrap().recovered_any());
    let rows = reopened
        .list_exchanges(ListOrder::Ascending, Some(10), None)
        .unwrap();
    assert_eq!(rows.len(), 1);
    let row = &rows[0];
    assert_eq!(row.id, id);
    assert_tunnel_metadata(&reopened, row, origin);
    assert_eq!(row.state, ExchangeState::Complete);
    assert_eq!(row.error_category, None);
    assert_eq!(
        row.terminal_reason.as_deref(),
        Some(tunnel_reason(sent.len(), received.len()).as_str())
    );
    let conn = reopened
        .read_connection(row.connection_id.unwrap())
        .unwrap();
    assert_eq!(conn.listener, listener.to_string());
    assert_eq!(conn.state, ConnectionState::Closed);
    assert!(conn.ended_at_ms.is_some());
    reopened.close_project().unwrap();
    drop(reopened);

    assert_no_tunneled_content(&dir.0, &[(&sent, &received)], &origin.to_string());
}

#[test]
fn failed_tunnels_return_errors_and_leave_diagnosable_metadata() {
    let dir = TempDir::new("fail");
    let path = dir.0.join("fail.wbproj");
    let mut core = WorkbenchCore::new();
    core.create_project(&path).unwrap();
    let listener = core
        .start_capture(CaptureConfig::loopback(0))
        .unwrap()
        .bind_addr;

    let closed = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    let (_tcp, head) = send_connect(listener, &closed.to_string());
    assert!(head.starts_with("HTTP/1.1 502 "), "{head:?}");

    // Targets that cannot open a tunnel are refused before any record.
    let (_tcp, head) = send_connect(listener, "127.0.0.1");
    assert!(head.starts_with("HTTP/1.1 400 "), "missing port: {head:?}");
    let (_tcp, head) = send_connect(listener, &listener.to_string());
    assert!(head.starts_with("HTTP/1.1 502 "), "self loop: {head:?}");

    // An origin that resets right after accepting: the client sees the tunnel end.
    let abrupt = TcpListener::bind("127.0.0.1:0").unwrap();
    let abrupt_addr = abrupt.local_addr().unwrap();
    let abrupt_thread = thread::spawn(move || {
        let stream = accept_bounded(&abrupt).unwrap();
        drop(stream);
    });
    let (mut tcp, head) = send_connect(listener, &abrupt_addr.to_string());
    assert!(head.starts_with("HTTP/1.1 200 "), "{head:?}");
    abrupt_thread.join().unwrap();
    let mut buf = [0u8; 16];
    assert!(matches!(tcp.read(&mut buf), Ok(0) | Err(_)));
    drop(tcp);
    wait_for_settled_exchanges(&core, 2);

    let stop = core.stop_capture().unwrap().unwrap();
    assert!(stop.is_clean(), "{stop:?}");
    let rows = core
        .list_exchanges(ListOrder::Ascending, Some(10), None)
        .unwrap();
    assert_eq!(
        rows.len(),
        2,
        "only targets that reached a connect attempt are recorded"
    );

    let failed = &rows[0];
    assert_eq!(failed.method, "CONNECT");
    assert_eq!(failed.authority, closed.to_string());
    assert_eq!(failed.state, ExchangeState::Failed);
    assert_eq!(
        failed.error_category,
        Some(ErrorCategory::UpstreamConnectFailed)
    );
    assert!(!failed.has_response);
    assert_eq!(failed.status_code, None);
    assert!(
        failed
            .terminal_reason
            .as_deref()
            .is_some_and(|r| r.starts_with(&format!("could not open tunnel to {closed}")))
    );
    let detail = core.read_exchange(failed.id).unwrap();
    assert!(detail.request.headers.is_empty());
    assert!(detail.request.body.is_none());

    let ended = &rows[1];
    assert_eq!(ended.authority, abrupt_addr.to_string());
    assert_eq!(ended.status_code, Some(200));
    // The origin's FIN or reset both end the tunnel without capturing bytes.
    assert!(
        matches!(
            (ended.state, ended.error_category),
            (ExchangeState::Complete, None)
                | (
                    ExchangeState::Interrupted,
                    Some(ErrorCategory::UpstreamDisconnected | ErrorCategory::ClientCancelled)
                )
        ),
        "{ended:?}"
    );
    let detail = core.read_exchange(ended.id).unwrap();
    assert!(detail.response.unwrap().body.is_none());
}

#[test]
fn stop_during_tunnel_closes_it_promptly_and_the_same_port_serves_a_new_tunnel() {
    let dir = TempDir::new("stop");
    let path = dir.0.join("stop.wbproj");
    let identity = OriginIdentity::generate();
    let mut core = WorkbenchCore::new();
    core.create_project(&path).unwrap();
    let listener = core
        .start_capture(CaptureConfig::loopback(0))
        .unwrap()
        .bind_addr;

    // Open a tunnel and leave it idle mid-session.
    let (held_origin, held_thread) = spawn_origin(&identity, OriginMode::HoldOpen);
    let (mut held, _) = open_tls_tunnel(listener, held_origin, &identity);

    let started = Instant::now();
    let stop = core.stop_capture().unwrap().expect("listener was running");
    let took = started.elapsed();
    assert!(stop.is_clean(), "{stop:?}");
    assert_eq!(stop.notice(), None);
    assert!(
        took < stop.drain_timeout,
        "Stop must close an open tunnel instead of waiting out the drain period ({took:?})"
    );
    assert_rebinds(listener);

    // The client and origin both observe the tunnel ending.
    let mut buf = [0u8; 64];
    assert!(matches!(held.sock.tcp.read(&mut buf), Ok(0) | Err(_)));
    held_thread.join().unwrap();
    let held_wire = (held.sock.sent.clone(), held.sock.received.clone());
    drop(held);

    // Restart on the exact same port; a fresh tunnel works end to end.
    let session = core
        .start_capture(CaptureConfig::from_loopback_addr(listener).unwrap())
        .unwrap();
    assert_eq!(session.bind_addr, listener);
    assert_eq!(session.session_id, 2);
    let (origin, origin_thread) = spawn_origin(&identity, OriginMode::CloseAfterResponse);
    let (mut tls, _) = open_tls_tunnel(listener, origin, &identity);
    close_tls_tunnel(&mut tls);
    origin_thread.join().unwrap();
    let fresh_wire = (tls.sock.sent.clone(), tls.sock.received.clone());
    wait_for_settled_exchanges(&core, 2);
    let stop = core.stop_capture().unwrap().unwrap();
    assert!(stop.is_clean(), "{stop:?}");
    assert_rebinds(listener);

    core.close_project().unwrap();
    let mut reopened = WorkbenchCore::new();
    reopened.open_project(&path).unwrap();
    assert!(!reopened.last_recovery_report().unwrap().recovered_any());
    let rows = reopened
        .list_exchanges(ListOrder::Ascending, Some(10), None)
        .unwrap();
    assert_eq!(rows.len(), 2);

    let stopped = &rows[0];
    assert_tunnel_metadata(&reopened, stopped, held_origin);
    assert_eq!(stopped.state, ExchangeState::Interrupted);
    assert_eq!(stopped.error_category, Some(ErrorCategory::Shutdown));
    assert_eq!(
        stopped.terminal_reason.as_deref(),
        Some(
            format!(
                "capture stopped while the exchange was streaming (opaque tunnel): {} bytes client->origin, {} bytes origin->client; tunneled content was not captured",
                held_wire.0.len(),
                held_wire.1.len()
            )
            .as_str()
        )
    );
    let conn = reopened
        .read_connection(stopped.connection_id.unwrap())
        .unwrap();
    assert_eq!(conn.state, ConnectionState::Interrupted);

    let fresh = &rows[1];
    assert_tunnel_metadata(&reopened, fresh, origin);
    assert_eq!(fresh.state, ExchangeState::Complete);
    assert_eq!(
        fresh.terminal_reason.as_deref(),
        Some(tunnel_reason(fresh_wire.0.len(), fresh_wire.1.len()).as_str())
    );
    reopened.close_project().unwrap();
    drop(reopened);

    assert_no_tunneled_content(
        &dir.0,
        &[(&held_wire.0, &held_wire.1), (&fresh_wire.0, &fresh_wire.1)],
        &origin.to_string(),
    );
}

/// Relays a few raw bytes through `CONNECT target` to a plain TCP origin on
/// `origin` and returns once both directions closed.
fn relay_plain(listener: SocketAddr, origin: TcpListener, target: &str) {
    let origin_thread = thread::spawn(move || {
        let mut stream = accept_bounded(&origin).unwrap();
        stream.set_nonblocking(false).unwrap();
        stream.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
        let mut got = Vec::new();
        stream.read_to_end(&mut got).unwrap();
        assert_eq!(got, b"m32-ipv6-client");
        stream.write_all(b"m32-ipv6-origin").unwrap();
    });
    let (mut tcp, head) = send_connect(listener, target);
    assert!(head.starts_with("HTTP/1.1 200 "), "{target}: {head:?}");
    tcp.write_all(b"m32-ipv6-client").unwrap();
    tcp.shutdown(Shutdown::Write).unwrap();
    let mut got = Vec::new();
    tcp.read_to_end(&mut got).unwrap();
    assert_eq!(got, b"m32-ipv6-origin");
    origin_thread.join().unwrap();
}

/// A CONNECT target carrying `user:password@` is refused with 400 before any
/// origin connection or record, and the credentials reach no project file.
/// Valid targets, including bracketed IPv6 literals, still open tunnels.
#[test]
fn connect_target_with_userinfo_is_refused_before_network_or_storage() {
    const USER: &str = "m32-userinfo-user";
    const PASSWORD: &str = "m32-userinfo-secret";
    let dir = TempDir::new("userinfo");
    let path = dir.0.join("userinfo.wbproj");
    let mut core = WorkbenchCore::new();
    core.create_project(&path).unwrap();
    let listener = core
        .start_capture(CaptureConfig::loopback(0))
        .unwrap()
        .bind_addr;

    let origin = TcpListener::bind("127.0.0.1:0").unwrap();
    origin.set_nonblocking(true).unwrap();
    let origin_addr = origin.local_addr().unwrap();
    for target in [
        format!("{USER}:{PASSWORD}@{origin_addr}"),
        format!("{USER}@{origin_addr}"),
    ] {
        let (_tcp, head) = send_connect(listener, &target);
        assert!(head.starts_with("HTTP/1.1 400 "), "{target}: {head:?}");
        assert!(!head.contains(USER) && !head.contains(PASSWORD), "{head:?}");
    }
    assert!(
        matches!(origin.accept(), Err(e) if e.kind() == ErrorKind::WouldBlock),
        "the origin must not be contacted"
    );
    assert!(
        core.list_exchanges(ListOrder::Ascending, Some(10), None)
            .unwrap()
            .is_empty(),
        "a refused target leaves no exchange record"
    );

    // Valid host:port targets still tunnel: IPv4 and, where the host has an
    // IPv6 loopback, a bracketed IPv6 literal.
    relay_plain(listener, origin, &origin_addr.to_string());
    let mut expected = 1;
    match TcpListener::bind("[::1]:0") {
        Ok(v6) => {
            v6.set_nonblocking(true).unwrap();
            let v6_addr = v6.local_addr().unwrap();
            relay_plain(listener, v6, &v6_addr.to_string());
            expected += 1;
        }
        Err(e) => eprintln!("skipping IPv6 tunnel: no IPv6 loopback ({e})"),
    }
    wait_for_settled_exchanges(&core, expected);
    let rows = core
        .list_exchanges(ListOrder::Ascending, Some(10), None)
        .unwrap();
    assert_eq!(rows.len(), expected);
    assert!(
        rows.iter().all(|r| r.state == ExchangeState::Complete),
        "{rows:?}"
    );
    assert_eq!(rows[0].authority, origin_addr.to_string());
    if expected == 2 {
        assert!(
            rows[1].authority.starts_with("[::1]:"),
            "{:?}",
            rows[1].authority
        );
    }

    let stop = core.stop_capture().unwrap().unwrap();
    assert!(stop.is_clean(), "{stop:?}");
    core.close_project().unwrap();
    drop(core);
    for (file, bytes) in project_file_bytes(&dir.0) {
        for secret in [USER, PASSWORD] {
            assert!(
                !contains(&bytes, secret.as_bytes()),
                "{} contains CONNECT userinfo {secret:?}",
                file.display()
            );
        }
    }
}
