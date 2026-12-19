//! Standard upstream TLS client adapter for selected-host inspection (M3.2,
//! `docs/specs/capture.md`).
//!
//! The listener terminates the client's TLS for an explicitly selected host
//! and opens its own TLS connection to the configured local origin. That
//! upstream connection is authenticated against **only** the roots the user
//! configured for the host (never the platform store, never a bypass) and the
//! selected host name. A rejected origin yields a typed
//! [`UpstreamTrustCategory`]; the listener records the category and ends the
//! inspected connection with a clear diagnostic.
//!
//! Nothing here logs, and error details never include certificate bytes,
//! keys, request content or secrets.
//!
//! INTERFACE CONTRACT (agreed for parallel implementation; keep signatures):
//! - [`UpstreamRoots::from_pem`] parses one or more `CERTIFICATE` PEM blocks.
//! - [`UpstreamTlsConnector::new`] builds a rustls `ClientConfig` (ring
//!   provider, TLS 1.2 + 1.3, ALPN `http/1.1` only) trusting only those roots.
//! - [`UpstreamTlsConnector::connect`] performs the handshake over an already
//!   connected `TcpStream` with SNI/verification name `server_name` (DNS name
//!   or IP literal) and classifies failures.

use std::fmt;
use std::sync::Arc;

use rustls::pki_types::pem::{PemObject, SectionKind};
use rustls::pki_types::{CertificateDer, ServerName};
use rustls::{CertificateError, ClientConfig, RootCertStore};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use crate::trust::ca::sha256_hex;

/// Trust decision for one upstream TLS handshake. Stored as its stable
/// [`as_str`](Self::as_str) value in terminal reasons and diagnostics.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum UpstreamTrustCategory {
    /// The origin chained to a configured root and matched the host name.
    Verified,
    /// The origin's chain does not end at a configured root.
    UnknownIssuer,
    /// The certificate is not valid for the selected host name or IP.
    HostnameMismatch,
    /// The certificate (or a chain element) has expired.
    Expired,
    /// The certificate (or a chain element) is not yet valid.
    NotYetValid,
    /// Any other certificate rejection (bad signature, bad encoding, wrong
    /// usage, unsupported algorithm, revoked, ...).
    InvalidCertificate,
    /// The TLS handshake failed for a non-certificate reason (protocol
    /// mismatch, alert from the origin, peer closed, I/O error, timeout).
    HandshakeFailed,
}

impl UpstreamTrustCategory {
    /// Stable machine-readable value.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::UnknownIssuer => "unknown_issuer",
            Self::HostnameMismatch => "hostname_mismatch",
            Self::Expired => "expired",
            Self::NotYetValid => "not_yet_valid",
            Self::InvalidCertificate => "invalid_certificate",
            Self::HandshakeFailed => "handshake_failed",
        }
    }

    /// Parses a value produced by [`as_str`](Self::as_str).
    pub fn parse(raw: &str) -> Option<Self> {
        Some(match raw {
            "verified" => Self::Verified,
            "unknown_issuer" => Self::UnknownIssuer,
            "hostname_mismatch" => Self::HostnameMismatch,
            "expired" => Self::Expired,
            "not_yet_valid" => Self::NotYetValid,
            "invalid_certificate" => Self::InvalidCertificate,
            "handshake_failed" => Self::HandshakeFailed,
            _ => return None,
        })
    }

    /// One-sentence user-facing explanation.
    pub const fn describe(self) -> &'static str {
        match self {
            Self::Verified => {
                "the origin certificate chains to a configured root and matches the host"
            }
            Self::UnknownIssuer => {
                "the origin certificate was not issued by any configured upstream root"
            }
            Self::HostnameMismatch => {
                "the origin certificate is not valid for the selected host name"
            }
            Self::Expired => "the origin certificate has expired",
            Self::NotYetValid => "the origin certificate is not valid yet",
            Self::InvalidCertificate => "the origin certificate is invalid",
            Self::HandshakeFailed => "the TLS handshake with the origin failed",
        }
    }
}

impl fmt::Display for UpstreamTrustCategory {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Failure to authenticate or handshake with the upstream origin.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpstreamTlsError {
    /// Never [`UpstreamTrustCategory::Verified`].
    pub category: UpstreamTrustCategory,
    /// Short secret-free detail (rustls error kind, alert name or I/O kind).
    pub detail: String,
}

impl fmt::Display for UpstreamTlsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "upstream TLS rejected ({}): {}; {}",
            self.category,
            self.category.describe(),
            self.detail
        )
    }
}

impl std::error::Error for UpstreamTlsError {}

/// Error loading configured upstream roots.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UpstreamRootsError {
    pub reason: String,
}

impl fmt::Display for UpstreamRootsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.reason)
    }
}

impl std::error::Error for UpstreamRootsError {}

/// Explicitly configured trust anchors for one inspected origin.
#[derive(Clone)]
pub struct UpstreamRoots {
    roots: Arc<rustls::RootCertStore>,
    /// SHA-256 hex fingerprints of the accepted root certificates, in input order.
    fingerprints: Vec<String>,
}

impl fmt::Debug for UpstreamRoots {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpstreamRoots")
            .field("fingerprints", &self.fingerprints)
            .finish()
    }
}

impl PartialEq for UpstreamRoots {
    fn eq(&self, other: &Self) -> bool {
        self.fingerprints == other.fingerprints
    }
}

impl Eq for UpstreamRoots {}

impl UpstreamRoots {
    /// Parses PEM text holding one or more `CERTIFICATE` blocks. Rejects
    /// input without certificates, private key blocks, or certificates
    /// rustls cannot use as trust anchors. Never echoes input bytes.
    pub fn from_pem(pem: &[u8]) -> Result<Self, UpstreamRootsError> {
        // The PEM section iterator silently skips labels it does not know
        // (for example `ENCRYPTED PRIVATE KEY`), so any private key label is
        // refused before parsing.
        if contains_private_key_label(pem) {
            return Err(roots_error(PRIVATE_KEY_REFUSED));
        }
        let mut store = RootCertStore::empty();
        let mut fingerprints = Vec::new();
        for (index, section) in PemSection::pem_slice_iter(pem).enumerate() {
            let block = index + 1;
            let PemSection(kind, der) = section.map_err(|_| {
                roots_error(&format!("upstream roots PEM block {block} is malformed"))
            })?;
            match kind {
                SectionKind::Certificate => {}
                SectionKind::PrivateKey
                | SectionKind::RsaPrivateKey
                | SectionKind::EcPrivateKey => {
                    return Err(roots_error(PRIVATE_KEY_REFUSED));
                }
                _ => {
                    return Err(roots_error(&format!(
                        "upstream roots PEM block {block} is not a CERTIFICATE"
                    )));
                }
            }
            store
                .add(CertificateDer::from(der.as_slice()))
                .map_err(|_| {
                    roots_error(&format!(
                        "upstream roots certificate {block} cannot be used as a trust anchor"
                    ))
                })?;
            fingerprints.push(sha256_hex(&der));
        }
        if fingerprints.is_empty() {
            return Err(roots_error(
                "upstream roots contain no PEM CERTIFICATE block",
            ));
        }
        Ok(Self {
            roots: Arc::new(store),
            fingerprints,
        })
    }

    /// Number of configured roots (at least one).
    pub fn len(&self) -> usize {
        self.fingerprints.len()
    }

    /// Always false for a successfully parsed set.
    pub fn is_empty(&self) -> bool {
        self.fingerprints.is_empty()
    }

    /// SHA-256 hex fingerprints of the configured roots.
    pub fn fingerprints(&self) -> &[String] {
        &self.fingerprints
    }

    pub(crate) fn store(&self) -> Arc<rustls::RootCertStore> {
        Arc::clone(&self.roots)
    }

    /// An empty set for selection-matching unit tests only.
    #[cfg(test)]
    pub(crate) fn empty_for_tests() -> Self {
        Self {
            roots: Arc::new(rustls::RootCertStore::empty()),
            fingerprints: Vec::new(),
        }
    }
}

/// Upstream TLS client trusting only one host's configured roots.
#[derive(Clone)]
pub struct UpstreamTlsConnector {
    config: Arc<rustls::ClientConfig>,
}

impl fmt::Debug for UpstreamTlsConnector {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("UpstreamTlsConnector")
            .finish_non_exhaustive()
    }
}

impl UpstreamTlsConnector {
    pub fn new(roots: &UpstreamRoots) -> Self {
        // Only the configured anchors: no platform or bundled roots, and
        // rustls' default WebPKI verifier performs the chain, name and time
        // checks.
        let mut config = ClientConfig::builder_with_provider(ring_provider())
            .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
            .expect("the ring provider supports TLS 1.2 and TLS 1.3")
            .with_root_certificates(roots.store())
            .with_no_client_auth();
        config.alpn_protocols = vec![b"http/1.1".to_vec()];
        Self {
            config: Arc::new(config),
        }
    }

    /// Handshakes over `tcp`, verifying the origin against the configured
    /// roots and `server_name` (a DNS name or an IP literal, without port or
    /// brackets). Bounded by [`UPSTREAM_TLS_HANDSHAKE_TIMEOUT`].
    pub async fn connect(
        &self,
        tcp: TcpStream,
        server_name: &str,
    ) -> Result<TlsStream<TcpStream>, UpstreamTlsError> {
        self.connect_with_alpn(tcp, server_name, false).await
    }

    pub(super) async fn connect_with_alpn(
        &self,
        tcp: TcpStream,
        server_name: &str,
        offer_h2: bool,
    ) -> Result<TlsStream<TcpStream>, UpstreamTlsError> {
        let name = ServerName::try_from(server_name)
            .map_err(|_| handshake_failed("invalid server name"))?
            .to_owned();
        let mut config = self.config.clone();
        if offer_h2 {
            Arc::make_mut(&mut config)
                .alpn_protocols
                .insert(0, b"h2".to_vec());
        }
        let connector = TlsConnector::from(config);
        match tokio::time::timeout(UPSTREAM_TLS_HANDSHAKE_TIMEOUT, connector.connect(name, tcp))
            .await
        {
            Ok(Ok(stream)) => Ok(stream),
            Ok(Err(err)) => Err(classify_tls_io_error(&err)),
            Err(_elapsed) => Err(handshake_failed("timeout")),
        }
    }
}

const PRIVATE_KEY_REFUSED: &str =
    "upstream roots must not contain a private key; supply only CERTIFICATE blocks";

/// The ring crypto provider. rustls 0.23.48 deprecates
/// `ring::default_provider` only because it lacks post-quantum key exchange;
/// its classical suites are what local origins negotiate.
#[allow(deprecated)]
fn ring_provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Any recognised PEM section, so non-certificate blocks are refused rather
/// than skipped.
struct PemSection(SectionKind, Vec<u8>);

impl PemObject for PemSection {
    fn from_pem(kind: SectionKind, der: Vec<u8>) -> Option<Self> {
        Some(Self(kind, der))
    }
}

/// True when any `-----BEGIN <label>-----` line names a private key.
fn contains_private_key_label(pem: &[u8]) -> bool {
    const BEGIN: &[u8] = b"-----BEGIN ";
    let mut rest = pem;
    while let Some(start) = find(rest, BEGIN) {
        rest = &rest[start + BEGIN.len()..];
        let label_end = find(rest, b"-----").unwrap_or(rest.len());
        let label = &rest[..label_end];
        if !label.contains(&b'\n') && find(label, b"PRIVATE KEY").is_some() {
            return true;
        }
    }
    false
}

fn find(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn roots_error(reason: &str) -> UpstreamRootsError {
    UpstreamRootsError {
        reason: reason.to_owned(),
    }
}

fn handshake_failed(detail: &str) -> UpstreamTlsError {
    UpstreamTlsError {
        category: UpstreamTrustCategory::HandshakeFailed,
        detail: detail.to_owned(),
    }
}

/// Classifies a tokio-rustls handshake error. rustls errors arrive wrapped
/// in an `io::Error`; anything else is an I/O failure.
pub(crate) fn classify_tls_io_error(err: &std::io::Error) -> UpstreamTlsError {
    match err
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<rustls::Error>())
    {
        Some(tls) => classify_rustls_error(tls),
        None => handshake_failed(&format!("io: {:?}", err.kind())),
    }
}

/// Maps a rustls error to a trust category and a fixed, secret-free label.
/// The contextual variants carry presented names and validity times; only
/// the variant name is kept.
pub(crate) fn classify_rustls_error(err: &rustls::Error) -> UpstreamTlsError {
    use UpstreamTrustCategory as C;
    let (category, label): (C, &str) = match err {
        rustls::Error::InvalidCertificate(cert) => match cert {
            CertificateError::UnknownIssuer => (C::UnknownIssuer, "UnknownIssuer"),
            CertificateError::NotValidForName | CertificateError::NotValidForNameContext { .. } => {
                (C::HostnameMismatch, "NotValidForName")
            }
            CertificateError::Expired | CertificateError::ExpiredContext { .. } => {
                (C::Expired, "Expired")
            }
            CertificateError::NotValidYet | CertificateError::NotValidYetContext { .. } => {
                (C::NotYetValid, "NotValidYet")
            }
            CertificateError::BadEncoding => (C::InvalidCertificate, "BadEncoding"),
            CertificateError::BadSignature => (C::InvalidCertificate, "BadSignature"),
            CertificateError::Revoked => (C::InvalidCertificate, "Revoked"),
            CertificateError::InvalidPurpose | CertificateError::InvalidPurposeContext { .. } => {
                (C::InvalidCertificate, "InvalidPurpose")
            }
            CertificateError::UnhandledCriticalExtension => {
                (C::InvalidCertificate, "UnhandledCriticalExtension")
            }
            // The unit variant is deprecated in favour of the context variants but
            // still part of the enum; classify it the same way.
            #[allow(deprecated)]
            CertificateError::UnsupportedSignatureAlgorithm
            | CertificateError::UnsupportedSignatureAlgorithmContext { .. }
            | CertificateError::UnsupportedSignatureAlgorithmForPublicKeyContext { .. } => {
                (C::InvalidCertificate, "UnsupportedSignatureAlgorithm")
            }
            _ => (C::InvalidCertificate, "InvalidCertificate"),
        },
        rustls::Error::AlertReceived(alert) => {
            return handshake_failed(&format!("rustls: AlertReceived({alert:?})"));
        }
        rustls::Error::NoApplicationProtocol => (C::HandshakeFailed, "NoApplicationProtocol"),
        rustls::Error::PeerIncompatible(_) => (C::HandshakeFailed, "PeerIncompatible"),
        rustls::Error::PeerMisbehaved(_) => (C::HandshakeFailed, "PeerMisbehaved"),
        rustls::Error::InappropriateMessage { .. } => (C::HandshakeFailed, "InappropriateMessage"),
        rustls::Error::InappropriateHandshakeMessage { .. } => {
            (C::HandshakeFailed, "InappropriateHandshakeMessage")
        }
        rustls::Error::InvalidMessage(_) => (C::HandshakeFailed, "InvalidMessage"),
        rustls::Error::DecryptError => (C::HandshakeFailed, "DecryptError"),
        _ => (C::HandshakeFailed, "TlsError"),
    };
    UpstreamTlsError {
        category,
        detail: format!("rustls: {label}"),
    }
}

/// Upper bound on one upstream TLS handshake.
pub const UPSTREAM_TLS_HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
