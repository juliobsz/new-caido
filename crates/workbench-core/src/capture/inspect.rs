//! Explicitly selected HTTPS inspection targets (M3.2, `docs/specs/capture.md`).
//!
//! HTTPS `CONNECT` tunnels pass through opaquely by default. The user can
//! select a local development origin for inspection: the listener then
//! terminates the client's TLS with a leaf issued by the project CA and opens
//! its own TLS connection to the configured loopback origin, validated against
//! only the roots configured for that host.
//!
//! Selection is strict so inspection can only ever reach an owned local
//! origin:
//! - the selected host must be `localhost`, a name under the reserved
//!   `.localhost` or `.test` suffixes (RFC 6761), or a loopback IP literal;
//! - the port is explicit;
//! - the upstream is a loopback socket address (no DNS, no external traffic);
//! - at least one upstream root certificate is configured (no platform store,
//!   no validation bypass).

use std::fmt;
use std::net::{IpAddr, SocketAddr};
use std::path::Path;

use super::upstream_tls::{UpstreamRoots, UpstreamRootsError};

/// Largest accepted upstream root PEM file.
pub const MAX_UPSTREAM_ROOTS_FILE_BYTES: u64 = 1024 * 1024;

/// Name suffixes reserved for local testing that may be selected.
const LOCAL_SUFFIXES: [&str; 2] = [".localhost", ".test"];

/// One explicitly selected HTTPS host and the local origin it is served from.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InspectionTarget {
    host: String,
    port: u16,
    upstream_addr: SocketAddr,
    roots: UpstreamRoots,
}

/// Why an inspection selection was rejected.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InspectionConfigError {
    /// The `host:port` to inspect is malformed or not a local development name.
    InvalidHost { input: String, reason: String },
    /// The upstream origin address is malformed or not loopback.
    InvalidUpstream { input: String, reason: String },
    /// The upstream root certificate file could not be read or parsed.
    InvalidRoots { reason: String },
    /// The same host:port was selected twice.
    Duplicate { authority: String },
}

impl fmt::Display for InspectionConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidHost { input, reason } => {
                write!(f, "Cannot inspect '{input}': {reason}.")
            }
            Self::InvalidUpstream { input, reason } => {
                write!(f, "Invalid upstream origin '{input}': {reason}.")
            }
            Self::InvalidRoots { reason } => {
                write!(f, "Invalid upstream root certificates: {reason}.")
            }
            Self::Duplicate { authority } => {
                write!(f, "{authority} is selected for inspection more than once.")
            }
        }
    }
}

impl std::error::Error for InspectionConfigError {}

impl From<UpstreamRootsError> for InspectionConfigError {
    fn from(err: UpstreamRootsError) -> Self {
        Self::InvalidRoots { reason: err.reason }
    }
}

impl InspectionTarget {
    /// Validates a selection from user input: the `host:port` the browser
    /// will `CONNECT` to, the loopback `ip:port` of the origin that serves it,
    /// and the PEM roots the origin must chain to.
    pub fn parse(
        host_port: &str,
        upstream: &str,
        roots_pem: &[u8],
    ) -> Result<Self, InspectionConfigError> {
        let (host, port) = parse_selected_host(host_port)?;
        let upstream_addr = parse_upstream(upstream)?;
        let roots = UpstreamRoots::from_pem(roots_pem)?;
        Ok(Self {
            host,
            port,
            upstream_addr,
            roots,
        })
    }

    /// Like [`parse`](Self::parse), reading the roots from a PEM file.
    pub fn from_roots_file(
        host_port: &str,
        upstream: &str,
        roots_path: &Path,
    ) -> Result<Self, InspectionConfigError> {
        // Validate the cheap fields first so the user sees those errors even
        // before choosing a roots file.
        parse_selected_host(host_port)?;
        parse_upstream(upstream)?;
        let pem = read_roots_file(roots_path)?;
        Self::parse(host_port, upstream, &pem)
    }

    /// Normalized host (lowercase DNS name or IP literal without brackets).
    pub fn host(&self) -> &str {
        &self.host
    }

    pub const fn port(&self) -> u16 {
        self.port
    }

    /// `host:port` as the browser addresses it (IPv6 in brackets).
    pub fn authority(&self) -> String {
        if self.host.contains(':') {
            format!("[{}]:{}", self.host, self.port)
        } else {
            format!("{}:{}", self.host, self.port)
        }
    }

    /// Loopback address of the origin serving this host.
    pub const fn upstream_addr(&self) -> SocketAddr {
        self.upstream_addr
    }

    pub fn roots(&self) -> &UpstreamRoots {
        &self.roots
    }

    /// One-line description for status displays.
    pub fn summary(&self) -> String {
        let n = self.roots.len();
        format!(
            "{} → {} ({n} configured upstream root{})",
            self.authority(),
            self.upstream_addr,
            if n == 1 { "" } else { "s" }
        )
    }

    /// Whether a `CONNECT` target selects this host.
    pub fn matches(&self, host: &str, port: u16) -> bool {
        port == self.port && normalize_host(host).as_deref() == Some(self.host.as_str())
    }
}

/// Checks a list of selections for duplicates.
pub fn validate_selection(targets: &[InspectionTarget]) -> Result<(), InspectionConfigError> {
    for (i, target) in targets.iter().enumerate() {
        if targets[..i]
            .iter()
            .any(|earlier| earlier.host == target.host && earlier.port == target.port)
        {
            return Err(InspectionConfigError::Duplicate {
                authority: target.authority(),
            });
        }
    }
    Ok(())
}

fn read_roots_file(path: &Path) -> Result<Vec<u8>, InspectionConfigError> {
    let display = path.file_name().map_or_else(
        || path.display().to_string(),
        |n| n.to_string_lossy().into_owned(),
    );
    let meta = std::fs::metadata(path).map_err(|err| InspectionConfigError::InvalidRoots {
        reason: format!("cannot read '{display}': {}", err.kind()),
    })?;
    if !meta.is_file() {
        return Err(InspectionConfigError::InvalidRoots {
            reason: format!("'{display}' is not a file"),
        });
    }
    if meta.len() > MAX_UPSTREAM_ROOTS_FILE_BYTES {
        return Err(InspectionConfigError::InvalidRoots {
            reason: format!(
                "'{display}' is larger than {MAX_UPSTREAM_ROOTS_FILE_BYTES} bytes; select a PEM file of root certificates"
            ),
        });
    }
    std::fs::read(path).map_err(|err| InspectionConfigError::InvalidRoots {
        reason: format!("cannot read '{display}': {}", err.kind()),
    })
}

/// Lowercases a DNS name or unwraps an IP literal; `None` if neither.
fn normalize_host(raw: &str) -> Option<String> {
    let unbracketed = raw
        .strip_prefix('[')
        .and_then(|r| r.strip_suffix(']'))
        .unwrap_or(raw);
    if let Ok(ip) = unbracketed.parse::<IpAddr>() {
        return Some(ip.to_string());
    }
    if unbracketed.len() != raw.len() {
        return None;
    }
    let lower = raw.to_ascii_lowercase();
    is_dns_name(&lower).then_some(lower)
}

fn is_dns_name(name: &str) -> bool {
    if name.is_empty() || name.len() > 253 || name.ends_with('.') {
        return false;
    }
    name.split('.').all(|label| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    })
}

fn parse_selected_host(input: &str) -> Result<(String, u16), InspectionConfigError> {
    let trimmed = input.trim();
    let invalid = |reason: &str| InspectionConfigError::InvalidHost {
        input: trimmed.to_string(),
        reason: reason.to_string(),
    };
    if trimmed.is_empty() {
        return Err(invalid(
            "enter the host and port your test browser opens, such as app.example.test:8443",
        ));
    }
    if trimmed.contains("://") || trimmed.contains('/') || trimmed.contains('@') {
        return Err(invalid(
            "enter only host:port, without a scheme, path or credentials",
        ));
    }
    let (host_raw, port_raw) = trimmed
        .rsplit_once(':')
        .filter(|(h, _)| !h.is_empty())
        .ok_or_else(|| invalid("an explicit port is required, such as app.example.test:8443"))?;
    if host_raw.contains(':') && !(host_raw.starts_with('[') && host_raw.ends_with(']')) {
        return Err(invalid(
            "put an IPv6 address in brackets, such as [::1]:8443",
        ));
    }
    let port: u16 = port_raw
        .parse()
        .ok()
        .filter(|&p| p != 0)
        .ok_or_else(|| invalid("the port must be a number between 1 and 65535"))?;
    if host_raw.contains('*') {
        return Err(invalid("wildcards are not allowed; select one exact host"));
    }
    let host = normalize_host(host_raw)
        .ok_or_else(|| invalid("the host is not a valid DNS name or IP address"))?;
    if let Ok(ip) = host.parse::<IpAddr>() {
        if !ip.is_loopback() {
            return Err(invalid(
                "only loopback IP addresses can be inspected; use a local development name under .test or .localhost",
            ));
        }
    } else if host != "localhost" && !LOCAL_SUFFIXES.iter().any(|s| host.ends_with(s)) {
        return Err(invalid(
            "only local development hosts can be inspected: localhost, *.localhost, *.test or a loopback IP",
        ));
    }
    Ok((host, port))
}

fn parse_upstream(input: &str) -> Result<SocketAddr, InspectionConfigError> {
    let trimmed = input.trim();
    let invalid = |reason: &str| InspectionConfigError::InvalidUpstream {
        input: trimmed.to_string(),
        reason: reason.to_string(),
    };
    let addr: SocketAddr = trimmed.parse().map_err(|_| {
        invalid("enter the loopback ip:port your local origin listens on, such as 127.0.0.1:8443")
    })?;
    if !addr.ip().is_loopback() {
        return Err(invalid(
            "the origin must listen on a loopback address (127.0.0.0/8 or [::1])",
        ));
    }
    if addr.port() == 0 {
        return Err(invalid("the port must be a number between 1 and 65535"));
    }
    Ok(addr)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn host(input: &str) -> Result<(String, u16), InspectionConfigError> {
        parse_selected_host(input)
    }

    #[test]
    fn accepts_only_local_development_hosts_with_explicit_ports() {
        assert_eq!(
            host("App.M32.Test:8443").unwrap(),
            ("app.m32.test".into(), 8443)
        );
        assert_eq!(host("localhost:443").unwrap(), ("localhost".into(), 443));
        assert_eq!(
            host("api.dev.localhost:9443").unwrap(),
            ("api.dev.localhost".into(), 9443)
        );
        assert_eq!(host("127.0.0.1:8443").unwrap(), ("127.0.0.1".into(), 8443));
        assert_eq!(host("[::1]:8443").unwrap(), ("::1".into(), 8443));
        for bad in [
            "",
            "app.m32.test",
            "app.m32.test:0",
            "app.m32.test:70000",
            "example.com:443",
            "test:443",
            "evil.test.com:443",
            "*.m32.test:443",
            "https://app.m32.test:443",
            "app.m32.test:443/path",
            "user@app.m32.test:443",
            "10.0.0.5:443",
            "[2001:db8::1]:443",
            "::1:443",
            "app_m32.test:443",
            "app.m32.test.:443",
            "-app.test:443",
        ] {
            assert!(
                matches!(host(bad), Err(InspectionConfigError::InvalidHost { .. })),
                "{bad:?} must be rejected"
            );
        }
    }

    #[test]
    fn upstream_must_be_an_explicit_loopback_socket() {
        assert_eq!(
            parse_upstream("127.0.0.1:8443").unwrap(),
            "127.0.0.1:8443".parse().unwrap()
        );
        assert_eq!(
            parse_upstream("[::1]:1").unwrap(),
            "[::1]:1".parse().unwrap()
        );
        for bad in [
            "",
            "localhost:8443",
            "192.168.1.2:443",
            "127.0.0.1",
            "127.0.0.1:0",
            "0.0.0.0:443",
        ] {
            assert!(
                matches!(
                    parse_upstream(bad),
                    Err(InspectionConfigError::InvalidUpstream { .. })
                ),
                "{bad:?} must be rejected"
            );
        }
    }

    #[test]
    fn connect_targets_match_case_insensitively_and_by_exact_port() {
        let (h, p) = host("app.m32.test:8443").unwrap();
        let target = InspectionTarget {
            host: h,
            port: p,
            upstream_addr: "127.0.0.1:1".parse().unwrap(),
            roots: UpstreamRoots::empty_for_tests(),
        };
        assert!(target.matches("APP.m32.test", 8443));
        assert!(!target.matches("app.m32.test", 443));
        assert!(!target.matches("other.m32.test", 8443));
        assert!(!target.matches("app.m32.test.", 8443));
        assert_eq!(target.authority(), "app.m32.test:8443");
    }
}
