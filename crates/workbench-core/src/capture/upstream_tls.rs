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

use tokio::net::TcpStream;
use tokio_rustls::client::TlsStream;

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
        let _ = pem;
        todo!("upstream TLS adapter: implemented by the adapter writer")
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
        let _ = roots.store();
        todo!("upstream TLS adapter: implemented by the adapter writer")
    }

    /// Handshakes over `tcp`, verifying the origin against the configured
    /// roots and `server_name` (a DNS name or an IP literal, without port or
    /// brackets). Bounded by [`UPSTREAM_TLS_HANDSHAKE_TIMEOUT`].
    pub async fn connect(
        &self,
        tcp: TcpStream,
        server_name: &str,
    ) -> Result<TlsStream<TcpStream>, UpstreamTlsError> {
        let _ = (tcp, server_name, &self.config);
        todo!("upstream TLS adapter: implemented by the adapter writer")
    }
}

/// Upper bound on one upstream TLS handshake.
pub const UPSTREAM_TLS_HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
