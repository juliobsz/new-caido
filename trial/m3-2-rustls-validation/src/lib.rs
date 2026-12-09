//! Trial-only M3.2 evidence client: an ordinary rustls HTTPS/1.1 client that
//! validates origins against an explicitly supplied root set only.
//!
//! * Trust: a `RootCertStore` built from caller-supplied PEM roots. No OS/native
//!   roots, no bundled web roots, no custom `ServerCertVerifier`: rustls' default
//!   `WebPkiServerVerifier` (rustls-webpki) does all chain, name and time checks.
//! * Ordering: the HTTP request bytes are handed to rustls only after the TLS
//!   handshake completes, so a rejected certificate means zero HTTP bytes leave
//!   the client (`http_bytes_written == 0`).
//! * Bounds: socket connect/read/write timeouts plus an overall per-probe deadline.
//! * Privacy: [`Category`] and [`ProbeError::category`] are fixed, payload-free
//!   strings; they never carry host names, IPs, ports, certificate bytes or bodies.

use std::fmt;
use std::io::{self, Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{CertificateError, ClientConfig, ClientConnection, RootCertStore};

pub use rustls;

/// Privacy-safe validation outcome taxonomy shared with the Python fixture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Category {
    Trusted,
    UnknownIssuer,
    WrongName,
    Expired,
    OtherCertificate,
    OtherTls,
    Transport,
    Timeout,
}

impl Category {
    pub const fn as_str(self) -> &'static str {
        match self {
            Category::Trusted => "trusted",
            Category::UnknownIssuer => "unknown_issuer",
            Category::WrongName => "wrong_name",
            Category::Expired => "expired",
            Category::OtherCertificate => "other_certificate",
            Category::OtherTls => "other_tls",
            Category::Transport => "transport",
            Category::Timeout => "timeout",
        }
    }
}

impl fmt::Display for Category {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Typed probe failure. `Tls` keeps the exact `rustls::Error` for typed assertions;
/// use [`ProbeError::category`] (not `Debug`) for anything that may be logged.
#[derive(Debug)]
pub enum ProbeError {
    Tls(rustls::Error),
    Io(io::ErrorKind),
    Deadline,
    Http,
}

impl ProbeError {
    pub fn category(&self) -> Category {
        match self {
            ProbeError::Tls(rustls::Error::InvalidCertificate(c)) => match c {
                CertificateError::UnknownIssuer => Category::UnknownIssuer,
                CertificateError::NotValidForName
                | CertificateError::NotValidForNameContext { .. } => Category::WrongName,
                CertificateError::Expired | CertificateError::ExpiredContext { .. } => {
                    Category::Expired
                }
                _ => Category::OtherCertificate,
            },
            ProbeError::Tls(_) => Category::OtherTls,
            ProbeError::Io(io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock)
            | ProbeError::Deadline => Category::Timeout,
            ProbeError::Io(_) | ProbeError::Http => Category::Transport,
        }
    }
}

/// Privacy-safe display: category only.
impl fmt::Display for ProbeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "https probe rejected: {}", self.category())
    }
}

impl std::error::Error for ProbeError {}

#[derive(Debug)]
pub struct ProbeOk {
    pub status: u16,
    pub body: Vec<u8>,
    pub peer_leaf_der: Vec<u8>,
    pub protocol: Option<rustls::ProtocolVersion>,
}

#[derive(Debug)]
pub struct ProbeReport {
    pub result: Result<ProbeOk, ProbeError>,
    /// Plaintext HTTP bytes handed to the TLS layer. Zero for every handshake failure.
    pub http_bytes_written: usize,
    pub elapsed: Duration,
}

#[derive(Debug, Clone, Copy)]
pub struct Bounds {
    pub connect: Duration,
    pub io: Duration,
    pub overall: Duration,
}

impl Default for Bounds {
    fn default() -> Self {
        Self {
            connect: Duration::from_secs(3),
            io: Duration::from_secs(3),
            overall: Duration::from_secs(8),
        }
    }
}

/// Build a root store containing exactly the certificates in `pem`.
pub fn explicit_roots(pem: &[u8]) -> Result<RootCertStore, String> {
    let mut roots = RootCertStore::empty();
    for cert in CertificateDer::pem_slice_iter(pem) {
        let cert = cert.map_err(|_| "invalid PEM root".to_string())?;
        roots
            .add(cert)
            .map_err(|_| "unusable root certificate".to_string())?;
    }
    Ok(roots)
}

/// Ordinary rustls client config: ring provider, explicit roots, default webpki verifier.
/// rustls 0.23.48 deprecates `ring::default_provider` (no post-quantum kx); PR #13's
/// fixture uses it the same way, so this trial matches its provider exactly.
#[allow(deprecated)]
pub fn client_config(
    roots: RootCertStore,
    versions: &[&'static rustls::SupportedProtocolVersion],
) -> Arc<ClientConfig> {
    let config =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_protocol_versions(versions)
            .expect("supported protocol versions")
            .with_root_certificates(roots)
            .with_no_client_auth();
    Arc::new(config)
}

/// One `GET path` over HTTPS/1.1 to `addr`, validating the peer as `server_name`.
pub fn probe(
    config: Arc<ClientConfig>,
    addr: SocketAddr,
    server_name: ServerName<'static>,
    host_header: &str,
    path: &str,
    bounds: Bounds,
) -> ProbeReport {
    let start = Instant::now();
    let mut written = 0usize;
    let result = run(
        config,
        addr,
        server_name,
        host_header,
        path,
        bounds,
        start,
        &mut written,
    );
    ProbeReport {
        result,
        http_bytes_written: written,
        elapsed: start.elapsed(),
    }
}

#[allow(clippy::too_many_arguments)]
fn run(
    config: Arc<ClientConfig>,
    addr: SocketAddr,
    server_name: ServerName<'static>,
    host_header: &str,
    path: &str,
    bounds: Bounds,
    start: Instant,
    written: &mut usize,
) -> Result<ProbeOk, ProbeError> {
    let deadline = start + bounds.overall;
    let mut sock = TcpStream::connect_timeout(&addr, bounds.connect).map_err(io_err)?;
    sock.set_read_timeout(Some(bounds.io)).map_err(io_err)?;
    sock.set_write_timeout(Some(bounds.io)).map_err(io_err)?;
    sock.set_nodelay(true).map_err(io_err)?;

    let mut conn = ClientConnection::new(config, server_name).map_err(ProbeError::Tls)?;

    // Handshake first; no application data is queued until it succeeds.
    while conn.is_handshaking() {
        if Instant::now() >= deadline {
            return Err(ProbeError::Deadline);
        }
        conn.complete_io(&mut sock).map_err(io_err)?;
    }
    let peer_leaf_der = conn
        .peer_certificates()
        .and_then(|c| c.first())
        .map(|c| c.as_ref().to_vec())
        .unwrap_or_default();
    let protocol = conn.protocol_version();

    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {host_header}\r\nConnection: close\r\nAccept: */*\r\n\r\n"
    );
    let mut tls = rustls::Stream::new(&mut conn, &mut sock);
    tls.write_all(request.as_bytes()).map_err(io_err)?;
    *written += request.len();
    tls.flush().map_err(io_err)?;

    let mut raw = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        if Instant::now() >= deadline {
            return Err(ProbeError::Deadline);
        }
        match tls.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => raw.extend_from_slice(&buf[..n]),
            // Python's ssl server may close without close_notify after Connection: close.
            Err(e) if e.kind() == io::ErrorKind::UnexpectedEof && !raw.is_empty() => break,
            Err(e) => return Err(io_err(e)),
        }
        if raw.len() > 1 << 20 {
            return Err(ProbeError::Http);
        }
    }
    let (status, body) = parse_http(&raw).ok_or(ProbeError::Http)?;
    Ok(ProbeOk {
        status,
        body,
        peer_leaf_der,
        protocol,
    })
}

fn io_err(e: io::Error) -> ProbeError {
    match e
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<rustls::Error>())
    {
        Some(tls) => ProbeError::Tls(tls.clone()),
        None => ProbeError::Io(e.kind()),
    }
}

fn parse_http(raw: &[u8]) -> Option<(u16, Vec<u8>)> {
    let split = raw.windows(4).position(|w| w == b"\r\n\r\n")?;
    let head = std::str::from_utf8(&raw[..split]).ok()?;
    let status_line = head.lines().next()?;
    let mut parts = status_line.splitn(3, ' ');
    if !parts.next()?.starts_with("HTTP/1.") {
        return None;
    }
    let status = parts.next()?.parse().ok()?;
    let mut body = raw[split + 4..].to_vec();
    if let Some(len) = head.lines().skip(1).find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim()
            .eq_ignore_ascii_case("content-length")
            .then(|| v.trim().parse::<usize>().ok())?
    }) {
        if body.len() < len {
            return None;
        }
        body.truncate(len);
    }
    Some((status, body))
}
