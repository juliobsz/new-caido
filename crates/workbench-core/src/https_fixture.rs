//! Owned loopback HTTPS origin and explicitly proxied TLS client for
//! selected-host inspection smoke runs (M3.2).
//!
//! Everything is synthetic and local: each [`OriginPki`] generates its own
//! root, origins listen on `127.0.0.1` only, and the client trusts exactly
//! one root that the caller passes. No OS trust store, browser profile or
//! external network is involved. Reports carry only statuses, sizes and
//! booleans, never payloads or secrets, so they are safe to print.

use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpListener, TcpStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rcgen::{BasicConstraints, CertificateParams, DnType, IsCa, Issuer, KeyPair};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName};
use rustls::{ClientConfig, ClientConnection, RootCertStore, ServerConfig, ServerConnection};

use crate::trust::encode_certificate_pem;
use crate::trust::leaf::ring_provider;

const IO_TIMEOUT: Duration = Duration::from_secs(5);
/// Deterministic body every fixture origin answers with.
pub const FIXTURE_RESPONSE_BODY: &[u8] = b"m3.2 owned https origin: synthetic response body\n";
/// Synthetic credential the client sends; it must never appear in diagnostics.
pub const FIXTURE_SECRET_HEADER: &str = "Bearer m32-smoke-synthetic-secret-0c4e";

/// Which leaf an origin presents.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OriginLeaf {
    /// Valid for the requested host, issued by this PKI's root.
    Valid,
    /// Issued by this root for a different name.
    WrongHost,
    /// Issued by this root for the host, expired in 2020.
    Expired,
}

/// A synthetic root for owned test origins.
pub struct OriginPki {
    root_der: CertificateDer<'static>,
    issuer: Issuer<'static, KeyPair>,
}

impl std::fmt::Debug for OriginPki {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OriginPki").finish_non_exhaustive()
    }
}

impl OriginPki {
    pub fn generate(label: &str) -> Result<Self, String> {
        let key = KeyPair::generate().map_err(|e| e.to_string())?;
        let mut params = CertificateParams::new(Vec::<String>::new()).map_err(|e| e.to_string())?;
        params.distinguished_name.push(
            DnType::CommonName,
            format!("m3.2 fixture origin root ({label})"),
        );
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let cert = params.self_signed(&key).map_err(|e| e.to_string())?;
        Ok(Self {
            root_der: cert.der().clone(),
            issuer: Issuer::new(params, key),
        })
    }

    /// Public root certificate (PEM) to configure as the upstream roots.
    pub fn root_pem(&self) -> String {
        encode_certificate_pem(self.root_der.as_ref())
    }

    /// Public root certificate (DER) for a client that trusts this root.
    pub fn root_der(&self) -> Vec<u8> {
        self.root_der.to_vec()
    }

    /// Starts an origin on `127.0.0.1:0` presenting a leaf for `host`.
    pub fn spawn_origin(&self, host: &str, leaf: OriginLeaf) -> Result<OwnedHttpsOrigin, String> {
        self.spawn_origin_delayed(host, leaf, Duration::ZERO)
    }

    /// Like [`spawn_origin`](Self::spawn_origin), answering each request
    /// only after `delay`.
    pub fn spawn_origin_delayed(
        &self,
        host: &str,
        leaf: OriginLeaf,
        delay: Duration,
    ) -> Result<OwnedHttpsOrigin, String> {
        let key = KeyPair::generate().map_err(|e| e.to_string())?;
        let name = match leaf {
            OriginLeaf::WrongHost => "wrong-host.m32.test".to_string(),
            OriginLeaf::Valid | OriginLeaf::Expired => host.to_string(),
        };
        let mut params = CertificateParams::new(vec![name.clone()]).map_err(|e| e.to_string())?;
        params.distinguished_name.push(DnType::CommonName, name);
        if leaf == OriginLeaf::Expired {
            params.not_before = rcgen::date_time_ymd(2020, 1, 1);
            params.not_after = rcgen::date_time_ymd(2020, 1, 2);
        }
        let cert = params
            .signed_by(&key, &self.issuer)
            .map_err(|e| e.to_string())?;
        let config = ServerConfig::builder_with_provider(ring_provider())
            .with_safe_default_protocol_versions()
            .map_err(|e| e.to_string())?
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key.serialize_der())),
            )
            .map_err(|e| e.to_string())?;
        OwnedHttpsOrigin::spawn(Arc::new(config), delay)
    }
}

/// Loopback HTTPS origin answering one request per connection.
pub struct OwnedHttpsOrigin {
    addr: SocketAddr,
    handshakes_ok: Arc<AtomicUsize>,
    requests: Arc<AtomicUsize>,
    stop: Arc<AtomicBool>,
    handle: Option<JoinHandle<()>>,
}

impl std::fmt::Debug for OwnedHttpsOrigin {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OwnedHttpsOrigin")
            .field("addr", &self.addr)
            .finish_non_exhaustive()
    }
}

impl OwnedHttpsOrigin {
    fn spawn(config: Arc<ServerConfig>, delay: Duration) -> Result<Self, String> {
        let listener = TcpListener::bind("127.0.0.1:0").map_err(|e| e.to_string())?;
        listener.set_nonblocking(true).map_err(|e| e.to_string())?;
        let addr = listener.local_addr().map_err(|e| e.to_string())?;
        let handshakes_ok = Arc::new(AtomicUsize::new(0));
        let requests = Arc::new(AtomicUsize::new(0));
        let stop = Arc::new(AtomicBool::new(false));
        let (h, r, s) = (
            Arc::clone(&handshakes_ok),
            Arc::clone(&requests),
            Arc::clone(&stop),
        );
        let handle = thread::spawn(move || {
            while !s.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((tcp, _)) => serve_one(tcp, Arc::clone(&config), &h, &r, delay),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => return,
                }
            }
        });
        Ok(Self {
            addr,
            handshakes_ok,
            requests,
            stop,
            handle: Some(handle),
        })
    }

    pub const fn addr(&self) -> SocketAddr {
        self.addr
    }

    /// TLS handshakes the origin completed.
    pub fn handshakes_ok(&self) -> usize {
        self.handshakes_ok.load(Ordering::Acquire)
    }

    /// Complete HTTP requests the origin received.
    pub fn requests(&self) -> usize {
        self.requests.load(Ordering::Acquire)
    }
}

impl Drop for OwnedHttpsOrigin {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

fn serve_one(
    tcp: TcpStream,
    config: Arc<ServerConfig>,
    handshakes: &AtomicUsize,
    requests: &AtomicUsize,
    delay: Duration,
) {
    let mut tcp = tcp;
    if tcp.set_nonblocking(false).is_err() || tcp.set_read_timeout(Some(IO_TIMEOUT)).is_err() {
        return;
    }
    let Ok(mut conn) = ServerConnection::new(config) else {
        return;
    };
    while conn.is_handshaking() {
        if conn.complete_io(&mut tcp).is_err() {
            return;
        }
    }
    handshakes.fetch_add(1, Ordering::AcqRel);
    let mut tls = rustls::StreamOwned::new(conn, tcp);
    let Ok(head) = read_head(&mut tls) else {
        return;
    };
    let len = content_length(&head).unwrap_or(0);
    let mut body = vec![0u8; len];
    if tls.read_exact(&mut body).is_err() {
        return;
    }
    requests.fetch_add(1, Ordering::AcqRel);
    thread::sleep(delay);
    let _ = write!(
        tls,
        "HTTP/1.1 200 OK\r\nContent-Type: text/plain\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        FIXTURE_RESPONSE_BODY.len()
    );
    let _ = tls.write_all(FIXTURE_RESPONSE_BODY);
    let _ = tls.flush();
    tls.conn.send_close_notify();
    let _ = tls.flush();
}

fn read_head(stream: &mut impl Read) -> std::io::Result<String> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        if stream.read(&mut byte)? == 0 {
            return Err(ErrorKind::UnexpectedEof.into());
        }
        buf.push(byte[0]);
        if buf.len() > 64 * 1024 {
            return Err(ErrorKind::InvalidData.into());
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

fn content_length(head: &str) -> Option<usize> {
    head.lines().find_map(|line| {
        let (name, value) = line.split_once(':')?;
        name.trim()
            .eq_ignore_ascii_case("content-length")
            .then(|| value.trim().parse().ok())
            .flatten()
    })
}

/// Sanitized result of one proxied HTTPS request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProxiedReply {
    /// Status of the listener's answer to `CONNECT`.
    pub connect_status: u16,
    /// Status of the HTTPS response.
    pub status: u16,
    pub body_len: usize,
    /// Whether the body equals [`FIXTURE_RESPONSE_BODY`].
    pub body_matches_origin: bool,
    /// For a rejected upstream, the trust category the diagnostic names.
    pub rejected_category: Option<String>,
    /// Number of certificates the server presented to the client.
    pub presented_chain_len: usize,
}

/// Sends `CONNECT connect_authority` to the loopback `listener`, completes
/// TLS with SNI `sni` trusting only `trusted_root_der`, and sends one `GET`
/// for `path` with `Host: host_header` and a synthetic secret header. The
/// session is closed politely afterwards.
pub fn https_via_proxy(
    listener: SocketAddr,
    connect_authority: &str,
    sni: &str,
    host_header: &str,
    trusted_root_der: &[u8],
    path: &str,
) -> Result<ProxiedReply, String> {
    let mut tcp = TcpStream::connect_timeout(&listener, IO_TIMEOUT).map_err(|e| e.to_string())?;
    tcp.set_read_timeout(Some(IO_TIMEOUT))
        .map_err(|e| e.to_string())?;
    write!(
        tcp,
        "CONNECT {connect_authority} HTTP/1.1\r\nHost: {connect_authority}\r\n\r\n"
    )
    .map_err(|e| e.to_string())?;
    let head = read_head(&mut tcp).map_err(|e| format!("CONNECT reply: {e}"))?;
    let connect_status = parse_status(&head)?;
    if connect_status != 200 {
        return Err(format!("CONNECT answered {connect_status}"));
    }

    let mut roots = RootCertStore::empty();
    roots
        .add(CertificateDer::from(trusted_root_der.to_vec()))
        .map_err(|e| e.to_string())?;
    let mut config = ClientConfig::builder_with_provider(ring_provider())
        .with_safe_default_protocol_versions()
        .map_err(|e| e.to_string())?
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    let name = ServerName::try_from(sni.to_string()).map_err(|e| e.to_string())?;
    let mut conn = ClientConnection::new(Arc::new(config), name).map_err(|e| e.to_string())?;
    while conn.is_handshaking() {
        conn.complete_io(&mut tcp)
            .map_err(|e| format!("client TLS handshake: {e}"))?;
    }
    let presented_chain_len = conn.peer_certificates().map_or(0, <[_]>::len);
    let mut tls = rustls::StreamOwned::new(conn, tcp);
    write!(
        tls,
        "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nAuthorization: {FIXTURE_SECRET_HEADER}\r\n\r\n"
    )
    .map_err(|e| e.to_string())?;
    tls.flush().map_err(|e| e.to_string())?;
    let head = read_head(&mut tls).map_err(|e| format!("response head: {e}"))?;
    let status = parse_status(&head)?;
    let len = content_length(&head).unwrap_or(0);
    let mut body = vec![0u8; len];
    tls.read_exact(&mut body).map_err(|e| e.to_string())?;
    let rejected_category = (status == 502)
        .then(|| {
            let text = String::from_utf8_lossy(&body);
            let start = text.find("rejected (")? + "rejected (".len();
            let end = text[start..].find(')')? + start;
            Some(text[start..end].to_string())
        })
        .flatten();
    tls.conn.send_close_notify();
    let _ = tls.flush();
    let _ = tls.sock.shutdown(Shutdown::Write);
    let mut rest = Vec::new();
    let _ = tls.sock.read_to_end(&mut rest);
    Ok(ProxiedReply {
        connect_status,
        status,
        body_len: body.len(),
        body_matches_origin: body == FIXTURE_RESPONSE_BODY,
        rejected_category,
        presented_chain_len,
    })
}

fn parse_status(head: &str) -> Result<u16, String> {
    head.get(9..12)
        .and_then(|s| s.parse().ok())
        .ok_or_else(|| "malformed status line".to_string())
}
