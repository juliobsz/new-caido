//! M3.2 selected-host HTTPS inspection integration tests
//! (`docs/specs/capture.md`).
//!
//! Every case drives the real product listener through `WorkbenchCore` with
//! an explicitly configured raw-TCP client and owned loopback TLS origins
//! whose CAs and leaves are generated per test. No external network, no OS
//! trust store and no browser profile are touched: the client trusts only
//! the project CA (as a disposable test browser profile would after M3.1
//! setup), and the product trusts only the roots configured for the host.
//!
//! Covered: explicit inspection with keep-alive, upstream validation
//! (unknown issuer, hostname mismatch, expired), pass-through of every other
//! host while a selection is active, a client that does not trust the
//! project CA, a refused start without a ready CA, strict selection
//! validation, stop mid-session with same-port rebind, and privacy of key
//! material, secrets and payloads in diagnostics.

use std::collections::BTreeSet;
use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection};
use workbench_core::{
    CaptureConfig, CaptureError, ConnectionState, CredentialStore as _, ErrorCategory,
    ExchangeState, ExchangeSummary, INSPECTED_PROTOCOL, InspectionConfigError, InspectionTarget,
    ListOrder, ListenerState, MemoryCredentialStore, WorkbenchCore,
};

const IO_TIMEOUT: Duration = Duration::from_secs(5);
const REBIND_TIMEOUT: Duration = Duration::from_secs(2);

/// Host the test browser opens; never resolved (the selection maps it to the
/// loopback origin).
const HOST: &str = "app.m32.test";
const HOST_PORT: u16 = 8443;
fn authority() -> String {
    format!("{HOST}:{HOST_PORT}")
}

const REQUEST_SECRET: &str = "Bearer m32-inspect-secret-token-5d1f";
const REQUEST_BODY: &str = "m32-inspect-request-body-a9";
const RESPONSE_BODY: &str = "m32-inspect-response-body-71";

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "wb-m32-inspect-{tag}-{}-{}",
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

#[allow(deprecated)]
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

// --- Owned origin PKI ---------------------------------------------------------

struct Ca {
    der: CertificateDer<'static>,
    issuer: Issuer<'static, KeyPair>,
}

impl Ca {
    fn generate(name: &str) -> Self {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(Vec::<String>::new()).unwrap();
        params.distinguished_name.push(DnType::CommonName, name);
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let cert = params.self_signed(&key).unwrap();
        Self {
            der: cert.der().clone(),
            issuer: Issuer::new(params, key),
        }
    }

    fn pem(&self) -> String {
        use base64::Engine as _;
        let b64 = base64::engine::general_purpose::STANDARD.encode(self.der.as_ref());
        let mut out = String::from("-----BEGIN CERTIFICATE-----\n");
        for chunk in b64.as_bytes().chunks(64) {
            out.push_str(std::str::from_utf8(chunk).unwrap());
            out.push('\n');
        }
        out.push_str("-----END CERTIFICATE-----\n");
        out
    }

    fn leaf(&self, names: &[&str], expired: bool) -> (Vec<CertificateDer<'static>>, Vec<u8>) {
        let key = KeyPair::generate().unwrap();
        let mut params =
            CertificateParams::new(names.iter().map(|s| s.to_string()).collect::<Vec<_>>())
                .unwrap();
        params.distinguished_name.push(DnType::CommonName, names[0]);
        if expired {
            params.not_before = rcgen::date_time_ymd(2020, 1, 1);
            params.not_after = rcgen::date_time_ymd(2020, 1, 2);
        }
        let cert = params.signed_by(&key, &self.issuer).unwrap();
        (vec![cert.der().clone()], key.serialize_der())
    }
}

#[derive(Default)]
struct OriginStats {
    handshakes_ok: AtomicUsize,
    handshakes_failed: AtomicUsize,
    requests: AtomicUsize,
    request_heads: Mutex<Vec<String>>,
}

/// Owned loopback HTTPS origin answering each request with a fixed body, one
/// request per connection (the listener forwards with `Connection: close`).
struct Origin {
    addr: SocketAddr,
    stats: Arc<OriginStats>,
    stop: Arc<std::sync::atomic::AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl Origin {
    fn spawn(chain: Vec<CertificateDer<'static>>, key: Vec<u8>) -> Self {
        let config = Arc::new(
            ServerConfig::builder_with_provider(provider())
                .with_safe_default_protocol_versions()
                .unwrap()
                .with_no_client_auth()
                .with_single_cert(chain, PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key)))
                .unwrap(),
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let addr = listener.local_addr().unwrap();
        let stats = Arc::new(OriginStats::default());
        let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (t_stats, t_stop) = (Arc::clone(&stats), Arc::clone(&stop));
        let handle = thread::spawn(move || {
            while !t_stop.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((tcp, _)) => {
                        tcp.set_nonblocking(false).unwrap();
                        tcp.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
                        serve_one(tcp, Arc::clone(&config), &t_stats);
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return,
                }
            }
        });
        Self {
            addr,
            stats,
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

fn serve_one(tcp: TcpStream, config: Arc<ServerConfig>, stats: &OriginStats) {
    let mut conn = ServerConnection::new(config).unwrap();
    let mut tcp = tcp;
    while conn.is_handshaking() {
        if conn.complete_io(&mut tcp).is_err() {
            stats.handshakes_failed.fetch_add(1, Ordering::AcqRel);
            return;
        }
    }
    stats.handshakes_ok.fetch_add(1, Ordering::AcqRel);
    let mut tls = rustls::StreamOwned::new(conn, tcp);
    let Ok(head) = read_until(&mut tls, b"\r\n\r\n") else {
        return;
    };
    let head = String::from_utf8_lossy(&head).into_owned();
    let len = header_value(&head, "content-length").map_or(0, |v| v.parse::<usize>().unwrap());
    let mut body = vec![0u8; len];
    if tls.read_exact(&mut body).is_err() {
        return;
    }
    stats.requests.fetch_add(1, Ordering::AcqRel);
    stats.request_heads.lock().unwrap().push(head);
    let _ = write!(
        tls,
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nX-Origin: m32\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{RESPONSE_BODY}",
        RESPONSE_BODY.len()
    );
    let _ = tls.flush();
    tls.conn.send_close_notify();
    let _ = tls.flush();
}

// --- Client side ----------------------------------------------------------------

fn read_until(stream: &mut impl Read, terminator: &[u8]) -> std::io::Result<Vec<u8>> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(terminator) {
        if stream.read(&mut byte)? == 0 {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        buf.push(byte[0]);
        if buf.len() > 64 * 1024 {
            return Err(ErrorKind::InvalidData.into());
        }
    }
    Ok(buf)
}

fn header_value<'a>(head: &'a str, name: &str) -> Option<&'a str> {
    head.lines().find_map(|line| {
        let (n, v) = line.split_once(':')?;
        n.trim().eq_ignore_ascii_case(name).then(|| v.trim())
    })
}

fn send_connect(listener: SocketAddr, target: &str) -> (TcpStream, String) {
    let mut tcp = TcpStream::connect_timeout(&listener, IO_TIMEOUT).unwrap();
    tcp.set_read_timeout(Some(IO_TIMEOUT)).unwrap();
    write!(tcp, "CONNECT {target} HTTP/1.1\r\nHost: {target}\r\n\r\n").unwrap();
    let head = read_until(&mut tcp, b"\r\n\r\n").unwrap();
    (tcp, String::from_utf8(head).unwrap())
}

fn client_config(root: &CertificateDer<'static>) -> Arc<ClientConfig> {
    let mut roots = RootCertStore::empty();
    roots.add(root.clone()).unwrap();
    let mut config = ClientConfig::builder_with_provider(provider())
        .with_safe_default_protocol_versions()
        .unwrap()
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Arc::new(config)
}

type Tls = rustls::StreamOwned<ClientConnection, TcpStream>;

fn open_tls(tcp: TcpStream, root: &CertificateDer<'static>, sni: &str) -> std::io::Result<Tls> {
    let mut conn = ClientConnection::new(
        client_config(root),
        ServerName::try_from(sni.to_string()).unwrap(),
    )
    .unwrap();
    let mut tcp = tcp;
    while conn.is_handshaking() {
        conn.complete_io(&mut tcp)?;
    }
    Ok(rustls::StreamOwned::new(conn, tcp))
}

/// Ends a TLS session the way a browser closes an idle connection: TLS
/// close_notify, TCP half-close, then drain to EOF before releasing the socket
/// (an unread byte at close would turn into a TCP reset on Windows).
fn close_politely(mut tls: Tls) {
    tls.conn.send_close_notify();
    let _ = tls.flush();
    let _ = tls.sock.shutdown(std::net::Shutdown::Write);
    let mut rest = Vec::new();
    let _ = tls.sock.read_to_end(&mut rest);
}

struct Reply {
    status: u16,
    head: String,
    body: String,
}

fn request(tls: &mut Tls, method: &str, path: &str, host: &str, body: &str) -> Reply {
    write!(
        tls,
        "{method} {path} HTTP/1.1\r\nHost: {host}\r\nAuthorization: {REQUEST_SECRET}\r\nContent-Type: text/plain\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .unwrap();
    tls.flush().unwrap();
    let head = String::from_utf8(read_until(tls, b"\r\n\r\n").unwrap()).unwrap();
    let status = head[9..12].parse().unwrap();
    let len: usize = header_value(&head, "content-length")
        .unwrap()
        .parse()
        .unwrap();
    let mut body = vec![0u8; len];
    tls.read_exact(&mut body).unwrap();
    Reply {
        status,
        head,
        body: String::from_utf8(body).unwrap(),
    }
}

// --- Product setup ----------------------------------------------------------------

struct Bench {
    _dir: TempDir,
    project: PathBuf,
    store: Arc<MemoryCredentialStore>,
    core: WorkbenchCore,
    project_ca: CertificateDer<'static>,
    roots_path: PathBuf,
    origin_root: Ca,
}

impl Bench {
    fn new(tag: &str) -> Self {
        let dir = TempDir::new(tag);
        let project = dir.0.join("inspect.wbproj");
        let store = Arc::new(MemoryCredentialStore::new());
        let mut core = WorkbenchCore::with_credential_store(store.clone());
        core.create_project(&project).unwrap();
        let identity = core.create_project_ca().unwrap();
        let origin_root = Ca::generate("m32 inspect origin root");
        let roots_path = dir.0.join("origin-root.pem");
        std::fs::write(&roots_path, origin_root.pem()).unwrap();
        Self {
            project,
            store,
            core,
            project_ca: CertificateDer::from(identity.certificate_der),
            roots_path,
            origin_root,
            _dir: dir,
        }
    }

    fn target(&self, upstream: SocketAddr) -> InspectionTarget {
        InspectionTarget::from_roots_file(
            &format!("{HOST}:{HOST_PORT}"),
            &upstream.to_string(),
            &self.roots_path,
        )
        .unwrap()
    }

    fn start(&mut self, targets: Vec<InspectionTarget>) -> SocketAddr {
        self.start_on(0, targets)
    }

    fn start_on(&mut self, port: u16, targets: Vec<InspectionTarget>) -> SocketAddr {
        let mut config = CaptureConfig::loopback(port);
        config.inspect = targets;
        self.core.start_capture(config).unwrap().bind_addr
    }

    fn rows(&self) -> Vec<ExchangeSummary> {
        self.core
            .list_exchanges(ListOrder::Ascending, None, None)
            .unwrap()
    }

    fn wait_settled(&self, expected: usize) -> Vec<ExchangeSummary> {
        let deadline = Instant::now() + IO_TIMEOUT;
        loop {
            let rows = self.rows();
            if rows.len() == expected && rows.iter().all(|r| r.state != ExchangeState::Active) {
                return rows;
            }
            assert!(
                Instant::now() < deadline,
                "exchanges did not settle: {rows:#?}"
            );
            thread::sleep(Duration::from_millis(10));
        }
    }

    /// Every byte of the project's files (db, wal, shm and any sidecars).
    fn project_bytes(&self) -> Vec<u8> {
        let mut all = Vec::new();
        let parent = self.project.parent().unwrap();
        for entry in std::fs::read_dir(parent).unwrap() {
            let path = entry.unwrap().path();
            if path
                .file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with("inspect.wbproj")
            {
                all.extend(std::fs::read(&path).unwrap());
            }
        }
        all
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

fn assert_rebinds(addr: SocketAddr) {
    let start = Instant::now();
    loop {
        match TcpListener::bind(addr) {
            Ok(l) => {
                drop(l);
                return;
            }
            Err(_) if start.elapsed() < REBIND_TIMEOUT => thread::sleep(Duration::from_millis(25)),
            Err(e) => panic!("{addr} not rebindable within {REBIND_TIMEOUT:?}: {e}"),
        }
    }
}

// --- Tests ------------------------------------------------------------------------

#[test]
fn selected_host_is_inspected_with_a_project_ca_leaf_and_a_validated_upstream() {
    let mut bench = Bench::new("happy");
    let (chain, key) = bench.origin_root.leaf(&[HOST], false);
    let origin = Origin::spawn(chain, key);
    let target = bench.target(origin.addr);
    let listener = bench.start(vec![target]);
    assert_eq!(
        bench.core.inspected_hosts(),
        vec![format!("{HOST}:{HOST_PORT}")]
    );

    let (tcp, head) = send_connect(listener, &format!("{HOST}:{HOST_PORT}"));
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    // The client trusts only the project CA, as the disposable test profile.
    let mut tls =
        open_tls(tcp, &bench.project_ca, HOST).expect("client trusts the project CA leaf");
    let presented = tls.conn.peer_certificates().unwrap().to_vec();
    assert_eq!(
        presented.last().unwrap(),
        &bench.project_ca,
        "chain ends at the project CA"
    );
    assert_eq!(tls.conn.alpn_protocol(), Some(&b"http/1.1"[..]));

    // Keep-alive: two exchanges in one inspected TLS session.
    let first = request(&mut tls, "GET", "/m32/inspect?case=one", &authority(), "");
    assert_eq!(first.status, 200);
    assert_eq!(first.body, RESPONSE_BODY);
    assert_eq!(header_value(&first.head, "x-origin"), Some("m32"));
    let second = request(
        &mut tls,
        "POST",
        "/m32/inspect?case=two",
        &format!("{HOST}:{HOST_PORT}"),
        REQUEST_BODY,
    );
    assert_eq!(second.status, 200);

    // A request for another host (or the default port) inside the session is
    // refused, not forwarded.
    for host in ["other.m32.test:8443", HOST] {
        let misdirected = request(&mut tls, "GET", "/", host, "");
        assert_eq!(misdirected.status, 421, "{host}");
    }

    close_politely(tls);
    let rows = bench.wait_settled(3);
    assert_eq!(origin.stats.requests.load(Ordering::Acquire), 2);
    {
        let heads = origin.stats.request_heads.lock().unwrap();
        assert!(heads[0].starts_with("GET /m32/inspect?case=one HTTP/1.1"));
        assert!(
            heads[1].contains(REQUEST_SECRET),
            "request headers reach the origin unchanged"
        );
    }

    let report = bench.core.stop_capture().unwrap().unwrap();
    assert!(report.is_clean(), "{report:?}");
    assert_rebinds(listener);

    // Reopen: the evidence survives without recovery.
    bench.core.close_project().unwrap();
    bench.core.open_project(&bench.project).unwrap();
    assert!(
        bench
            .core
            .last_recovery_report()
            .is_none_or(|r| r.exchanges_interrupted == 0)
    );
    let rows_after = bench.rows();
    assert_eq!(rows_after, rows);

    let connect = &rows[0];
    assert_eq!(connect.method, "CONNECT");
    assert_eq!(connect.state, ExchangeState::Complete, "{connect:?}");
    assert_eq!(connect.authority, format!("{HOST}:{HOST_PORT}"));
    assert_eq!(connect.status_code, Some(200));
    let reason = connect.terminal_reason.as_deref().unwrap();
    assert!(reason.contains("inspected TLS session"), "{reason}");
    assert!(reason.contains("project CA #1"), "{reason}");
    assert!(
        reason.contains("upstream trust: verified for 2 connection(s)"),
        "{reason}"
    );
    assert!(reason.contains("client trust: accepted"), "{reason}");

    for (row, method, path) in [
        (&rows[1], "GET", "/m32/inspect?case=one"),
        (&rows[2], "POST", "/m32/inspect?case=two"),
    ] {
        assert_eq!(row.method, method);
        assert_eq!(row.path, path);
        assert_eq!(row.authority, format!("{HOST}:{HOST_PORT}"));
        assert_eq!(row.state, ExchangeState::Complete);
        assert_eq!(row.status_code, Some(200));
        let conn = bench
            .core
            .read_connection(row.connection_id.unwrap())
            .unwrap();
        assert_eq!(conn.negotiated_protocol, INSPECTED_PROTOCOL);
        assert_eq!(conn.state, ConnectionState::Closed);
        let detail = bench.core.read_exchange(row.id).unwrap();
        let resp = detail.response.unwrap();
        let body = resp.body.unwrap();
        let range = bench.core.read_body_range(body.id, 0, 1024).unwrap();
        assert_eq!(range.bytes, RESPONSE_BODY.as_bytes());
    }
    let post = bench.core.read_exchange(rows[2].id).unwrap();
    let req_body = post.request.body.unwrap();
    assert_eq!(
        bench
            .core
            .read_body_range(req_body.id, 0, 1024)
            .unwrap()
            .bytes,
        REQUEST_BODY.as_bytes()
    );
    let outer = bench
        .core
        .read_connection(connect.connection_id.unwrap())
        .unwrap();
    assert_eq!(outer.negotiated_protocol, "http/1.1");
    assert_eq!(outer.state, ConnectionState::Closed);

    // Payloads are kept in the project (that is the capture), but no key
    // material is: neither the project CA private key nor any PEM key block.
    let identity = bench.core.project_ca_identity().unwrap().unwrap();
    let ca_key = bench.store.get(&identity.credential_ref).unwrap();
    let status_line = bench.core.snapshot().status_line;
    bench.core.close_project().unwrap();
    let files = bench.project_bytes();
    assert!(
        contains(&files, RESPONSE_BODY.as_bytes()),
        "positive control"
    );
    // The private scalar is the 32-byte OCTET STRING (`04 20`) in the PKCS#8;
    // the trailing public key is legitimately in the certificate.
    let at = ca_key.windows(2).position(|w| w == [0x04, 0x20]).unwrap() + 2;
    let scalar = &ca_key[at..at + 32];
    assert!(!contains(&files, scalar), "CA private key in project");
    assert!(!contains(&files, b"PRIVATE KEY"));

    // Diagnostics (status line, notices, terminal reasons) carry no payload
    // or secret.
    let diagnostics = format!(
        "{} {:?} {:?} {}",
        status_line,
        bench.core.listener_error(),
        report.notice(),
        rows.iter()
            .filter_map(|r| r.terminal_reason.clone())
            .collect::<Vec<_>>()
            .join(" ")
    );
    for secret in [
        REQUEST_SECRET,
        REQUEST_BODY,
        RESPONSE_BODY,
        "m32-inspect-secret",
    ] {
        assert!(
            !diagnostics.contains(secret),
            "{secret} leaked into diagnostics"
        );
    }
}

#[test]
fn invalid_upstream_certificates_end_the_inspected_connection_with_a_category() {
    let mut bench = Bench::new("reject");
    let unknown_ca = Ca::generate("m32 unknown origin root");
    let cases = [
        ("unknown_issuer", unknown_ca.leaf(&[HOST], false)),
        (
            "hostname_mismatch",
            bench.origin_root.leaf(&["wrong-host.m32.test"], false),
        ),
        ("expired", bench.origin_root.leaf(&[HOST], true)),
    ];
    for (category, (chain, key)) in cases {
        let origin = Origin::spawn(chain, key);
        let listener = bench.start(vec![bench.target(origin.addr)]);
        let (tcp, head) = send_connect(listener, &format!("{HOST}:{HOST_PORT}"));
        assert!(head.starts_with("HTTP/1.1 200"), "{head}");
        let mut tls = open_tls(tcp, &bench.project_ca, HOST).unwrap();
        let reply = request(&mut tls, "GET", "/m32/rejected", &authority(), "");
        assert_eq!(reply.status, 502, "{category}");
        assert!(
            reply
                .body
                .contains(&format!("Upstream certificate rejected ({category})")),
            "{category}: {}",
            reply.body
        );
        assert_eq!(header_value(&reply.head, "connection"), Some("close"));
        // The listener ends the inspected connection after the diagnostic.
        let mut rest = Vec::new();
        let _ = tls.read_to_end(&mut rest);
        assert!(
            rest.is_empty(),
            "{category}: no further bytes after the diagnostic"
        );

        let rows = bench.wait_settled(2);
        assert_eq!(
            origin.stats.handshakes_ok.load(Ordering::Acquire),
            0,
            "{category}"
        );
        assert_eq!(
            origin.stats.requests.load(Ordering::Acquire),
            0,
            "{category}: zero HTTP bytes"
        );
        let exchange = &rows[1];
        assert_eq!(exchange.state, ExchangeState::Failed, "{category}");
        assert_eq!(
            exchange.error_category,
            Some(ErrorCategory::UpstreamConnectFailed)
        );
        assert!(!exchange.has_response, "{category}: no response recorded");
        let reason = exchange.terminal_reason.as_deref().unwrap();
        assert!(reason.contains(&format!("({category})")), "{reason}");
        assert!(
            !reason.contains("wrong-host"),
            "certificate names stay out: {reason}"
        );
        let connect_reason = rows[0].terminal_reason.as_deref().unwrap();
        assert!(
            connect_reason.contains(&format!("upstream trust: {category}")),
            "{connect_reason}"
        );

        let report = bench.core.stop_capture().unwrap().unwrap();
        assert!(report.is_clean(), "{report:?}");
        // Fresh project rows per case.
        bench.core.close_project().unwrap();
        std::fs::remove_file(&bench.project).ok();
        for suffix in ["-wal", "-shm"] {
            let mut p = bench.project.clone().into_os_string();
            p.push(suffix);
            std::fs::remove_file(PathBuf::from(p)).ok();
        }
        bench.core.create_project(&bench.project).unwrap();
        let identity = bench.core.create_project_ca().unwrap();
        bench.project_ca = CertificateDer::from(identity.certificate_der);
    }
}

#[test]
fn other_hosts_pass_through_opaquely_while_a_host_is_selected() {
    let mut bench = Bench::new("passthrough");
    let (chain, key) = bench.origin_root.leaf(&[HOST], false);
    let selected = Origin::spawn(chain, key);
    // A second origin with its own identity, not selected.
    let other_root = Ca::generate("m32 unselected origin root");
    let (chain, key) = other_root.leaf(&["127.0.0.1"], false);
    let other = Origin::spawn(chain, key);
    let listener = bench.start(vec![bench.target(selected.addr)]);

    let (tcp, head) = send_connect(listener, &other.addr.to_string());
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    // End to end with the origin: the client sees the origin's own chain and
    // would reject the project CA.
    let mut tls =
        open_tls(tcp, &other_root.der, "127.0.0.1").expect("origin authenticated end to end");
    let reply = request(&mut tls, "GET", "/opaque", "127.0.0.1", "");
    assert_eq!(reply.status, 200);
    drop(tls);
    let rows = bench.wait_settled(1);
    assert_eq!(rows[0].method, "CONNECT");
    assert_eq!(rows[0].authority, other.addr.to_string());
    let reason = rows[0].terminal_reason.as_deref().unwrap();
    assert!(
        reason.contains("tunneled content was not captured"),
        "{reason}"
    );
    let detail = bench.core.read_exchange(rows[0].id).unwrap();
    assert!(detail.request.headers.is_empty() && detail.request.body.is_none());
    assert_eq!(selected.stats.handshakes_ok.load(Ordering::Acquire), 0);
    bench.core.stop_capture().unwrap();
}

#[test]
fn a_client_that_does_not_trust_the_project_ca_gets_a_clear_trust_failure() {
    let mut bench = Bench::new("client-trust");
    let (chain, key) = bench.origin_root.leaf(&[HOST], false);
    let origin = Origin::spawn(chain, key);
    let listener = bench.start(vec![bench.target(origin.addr)]);
    let (tcp, _) = send_connect(listener, &format!("{HOST}:{HOST_PORT}"));
    // This client only trusts the origin root (like a browser without the
    // project CA imported), so it refuses the inspection leaf.
    let other_root = bench.origin_root.der.clone();
    let Err(err) = open_tls(tcp, &other_root, HOST) else {
        panic!("client must reject the inspection leaf");
    };
    assert!(
        err.to_string().contains("UnknownIssuer") || err.kind() == ErrorKind::InvalidData,
        "{err}"
    );
    let rows = bench.wait_settled(1);
    assert_eq!(rows[0].state, ExchangeState::Failed);
    assert_eq!(rows[0].error_category, Some(ErrorCategory::ProtocolError));
    let reason = rows[0].terminal_reason.as_deref().unwrap();
    assert!(reason.contains("client trust: rejected"), "{reason}");
    assert!(reason.contains("project CA generation #1"), "{reason}");
    assert_eq!(origin.stats.handshakes_ok.load(Ordering::Acquire), 0);
    bench.core.stop_capture().unwrap();
}

#[test]
fn inspection_needs_a_ready_project_ca_and_a_strict_selection() {
    let dir = TempDir::new("no-ca");
    let mut core = WorkbenchCore::with_credential_store(Arc::new(MemoryCredentialStore::new()));
    core.create_project(dir.0.join("p.wbproj")).unwrap();
    let root = Ca::generate("m32 root");
    let target = InspectionTarget::parse(
        &format!("{HOST}:{HOST_PORT}"),
        "127.0.0.1:9",
        root.pem().as_bytes(),
    )
    .unwrap();
    let mut config = CaptureConfig::loopback(0);
    config.inspect = vec![target.clone()];
    let err = core.start_capture(config).unwrap_err();
    assert!(
        matches!(err, CaptureError::InspectionCaUnavailable { .. }),
        "{err}"
    );
    assert!(err.to_string().contains("no local CA"), "{err}");
    assert_eq!(*core.listener_state(), ListenerState::Stopped);
    assert!(core.listener_error().is_some());

    // Duplicate selections are refused before anything binds.
    let mut config = CaptureConfig::loopback(0);
    config.inspect = vec![target.clone(), target];
    assert!(matches!(
        core.start_capture(config),
        Err(CaptureError::Inspection(
            InspectionConfigError::Duplicate { .. }
        ))
    ));

    // Non-local hosts, non-loopback origins and bad roots never validate.
    let pem = root.pem();
    for (host, upstream, roots) in [
        ("example.com:443", "127.0.0.1:8443", pem.as_bytes()),
        ("app.m32.test", "127.0.0.1:8443", pem.as_bytes()),
        ("app.m32.test:443", "10.1.2.3:443", pem.as_bytes()),
        (
            "app.m32.test:443",
            "127.0.0.1:8443",
            b"not a certificate".as_slice(),
        ),
    ] {
        assert!(
            InspectionTarget::parse(host, upstream, roots).is_err(),
            "{host} {upstream}"
        );
    }

    // With no selection nothing changes: the listener starts as before.
    let info = core.start_capture(CaptureConfig::loopback(0)).unwrap();
    assert!(info.inspected_hosts.is_empty());
    assert!(core.inspected_hosts().is_empty());
    core.stop_capture().unwrap();
}

#[test]
fn stop_during_an_inspected_session_is_prompt_and_the_port_serves_again() {
    let mut bench = Bench::new("stop");
    let (chain, key) = bench.origin_root.leaf(&[HOST], false);
    let origin = Origin::spawn(chain, key);
    let listener = bench.start(vec![bench.target(origin.addr)]);
    let (tcp, _) = send_connect(listener, &format!("{HOST}:{HOST_PORT}"));
    let mut tls = open_tls(tcp, &bench.project_ca, HOST).unwrap();
    assert_eq!(
        request(&mut tls, "GET", "/before-stop", &authority(), "").status,
        200
    );
    // Wait for the inner exchange to settle; the session itself stays open.
    let deadline = Instant::now() + IO_TIMEOUT;
    while bench
        .rows()
        .iter()
        .filter(|r| r.state == ExchangeState::Complete)
        .count()
        < 1
    {
        assert!(Instant::now() < deadline);
        thread::sleep(Duration::from_millis(10));
    }
    let started = Instant::now();
    let report = bench.core.stop_capture().unwrap().unwrap();
    assert!(started.elapsed() < Duration::from_secs(2) + Duration::from_millis(500));
    assert!(report.is_clean(), "{report:?}");
    assert_rebinds(listener);
    let mut rest = Vec::new();
    let _ = tls.read_to_end(&mut rest);

    let rows = bench.rows();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0].state, ExchangeState::Interrupted);
    assert_eq!(rows[0].error_category, Some(ErrorCategory::Shutdown));
    assert_eq!(rows[1].state, ExchangeState::Complete);

    // The same port serves a new inspected session.
    let again = bench.start_on(listener.port(), vec![bench.target(origin.addr)]);
    assert_eq!(again, listener);
    let (tcp, _) = send_connect(listener, &format!("{HOST}:{HOST_PORT}"));
    let mut tls = open_tls(tcp, &bench.project_ca, HOST).unwrap();
    assert_eq!(
        request(&mut tls, "GET", "/after-restart", &authority(), "").status,
        200
    );
    close_politely(tls);
    let rows = bench.wait_settled(4);
    let ids: BTreeSet<_> = rows.iter().map(|r| r.id).collect();
    assert_eq!(ids.len(), 4);
    bench.core.stop_capture().unwrap();
}

/// M4.1 history filters over M3.2 traffic: inspected exchanges, the inspected
/// `CONNECT` and an opaque pass-through `CONNECT` are filtered and paged by
/// summary metadata alone. Paging one row at a time reads no body bytes and
/// no detail, and selection membership follows the filter.
#[test]
fn history_filters_page_inspected_and_opaque_traffic_by_metadata_only() {
    use workbench_core::browse::{Accepted, BrowseSession, HistoryFilter};

    let mut bench = Bench::new("filters");
    let (chain, key) = bench.origin_root.leaf(&[HOST], false);
    let selected = Origin::spawn(chain, key);
    let other_root = Ca::generate("m41 opaque origin root");
    let (chain, key) = other_root.leaf(&["127.0.0.1"], false);
    let other = Origin::spawn(chain, key);
    let listener = bench.start(vec![bench.target(selected.addr)]);

    let (tcp, head) = send_connect(listener, &format!("{HOST}:{HOST_PORT}"));
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let mut tls = open_tls(tcp, &bench.project_ca, HOST).unwrap();
    assert_eq!(
        request(&mut tls, "GET", "/m41/one", &authority(), "").status,
        200
    );
    assert_eq!(
        request(&mut tls, "POST", "/m41/two", &authority(), REQUEST_BODY).status,
        200
    );
    close_politely(tls);
    bench.wait_settled(3);
    let (tcp, head) = send_connect(listener, &other.addr.to_string());
    assert!(head.starts_with("HTTP/1.1 200"), "{head}");
    let mut tls = open_tls(tcp, &other_root.der, "127.0.0.1").unwrap();
    assert_eq!(
        request(&mut tls, "GET", "/opaque", "127.0.0.1", "").status,
        200
    );
    drop(tls);
    let rows = bench.wait_settled(4);
    bench.core.stop_capture().unwrap();

    let id = |i: usize| rows[i].id;
    let (inspected_connect, get, post, opaque) = (id(0), id(1), id(2), id(3));
    assert_eq!(rows[0].method, "CONNECT");
    assert_eq!(rows[3].method, "CONNECT");
    assert_eq!(rows[3].authority, other.addr.to_string());

    let project_id = bench.core.project_info().unwrap().id.clone();
    let reader = bench.core.open_reader().unwrap();
    let cases = [
        ("", vec![opaque, post, get, inspected_connect]),
        ("host = app.m32.test", vec![post, get, inspected_connect]),
        ("method = CONNECT", vec![opaque, inspected_connect]),
        ("method = CONNECT and host = 127.0.0.1", vec![opaque]),
        (
            "method = GET and host = APP.M32.TEST and status = 200",
            vec![get],
        ),
        ("status = 200", vec![opaque, post, get, inspected_connect]),
        ("method = PUT", vec![]),
    ];
    for (session, (text, expected)) in (1u64..).zip(cases) {
        let filter = HistoryFilter::parse(text).unwrap();
        // One row per page exercises the anchored cursor across pages.
        let mut browse = BrowseSession::with_filter(session, project_id.clone(), 1, filter.clone());
        let mut got = Vec::new();
        while let Some(page) = browse.next_page_request() {
            let result = page.run(&reader).unwrap();
            got.extend(result.rows.iter().map(|r| r.id));
            assert_eq!(browse.accept_page(page, Ok(result)), Accepted::Applied);
        }
        assert_eq!(got, expected, "{text:?}");
        for row in &rows {
            assert_eq!(
                reader.history_selection_matches(row.id, &filter).unwrap(),
                expected.contains(&row.id),
                "selection membership of {:?} under {text:?}",
                row.method
            );
        }
        // A selected row stays selected while it remains in the result.
        if let Some(&first) = expected.first() {
            browse.select(Some(first));
            assert_eq!(browse.selected(), Some(first));
            assert_eq!(browse.row_of(first), Some(0));
        }
    }
    // A host with a port is a parse error at the port, not a silent miss.
    let err = HistoryFilter::parse(&format!("host = {HOST}:{HOST_PORT}")).unwrap_err();
    assert_eq!(err.offset, "host = ".len() + HOST.len());

    let stats = reader.read_stats();
    assert!(stats.summary_queries > 0);
    assert_eq!(
        (
            stats.detail_reads,
            stats.body_range_reads,
            stats.body_chunk_rows,
            stats.body_bytes
        ),
        (0, 0, 0, 0),
        "filtered paging read only summaries"
    );
    // Positive control: the same reader does count a body read.
    let body = reader
        .read_exchange(get)
        .unwrap()
        .response
        .unwrap()
        .body
        .unwrap();
    assert_eq!(
        reader.read_body_range(body.id, 0, 1024).unwrap().bytes,
        RESPONSE_BODY.as_bytes()
    );
    assert!(reader.read_stats().body_chunk_rows > 0);
}
