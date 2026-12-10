//! Project scope labels: in-scope and out-of-scope rules for hosts and URLs
//! (`docs/scope.md`, M4.1 "Scope").
//!
//! Scope is offline organization of stored traffic. It labels exchange
//! summaries for display and never controls capture, forwarding or any
//! other traffic decision. Matching reads only the summary's authority and
//! path, never headers or bodies, and labelling never changes stored
//! evidence.
//!
//! # Pattern grammar
//!
//! A pattern is a host rule or a URL rule. Surrounding whitespace is ignored.
//!
//! | Pattern | Matches |
//! | --- | --- |
//! | `example.com` | the host `example.com` on any port |
//! | `example.com:8443` | the host `example.com` with the explicit port `8443` |
//! | `*.example.com` | any subdomain of `example.com`, such as `a.example.com` or `a.b.example.com`, but not `example.com` itself |
//! | `[::1]:8080` | an IPv6 literal, with or without a port |
//! | `example.com/api/` | the host `example.com` on any port when the stored path starts with `/api/` |
//!
//! - Hosts compare case-insensitively. Paths compare case-sensitively as a
//!   plain string prefix of the stored request target, query included, so
//!   `/api` also matches `/apix`. End a prefix with `/` to match one folder.
//! - A port in the pattern must equal the port written in the stored
//!   authority. Scope never infers a default port from a scheme, so
//!   `example.com:80` does not match a stored `example.com`.
//! - The scheme is not part of a pattern. `http://` and `https://` are
//!   refused with an explanation instead of being dropped silently.
//! - `*` is accepted only as the whole first label of a host (`*.` prefix).
//!
//! # Precedence
//!
//! An exchange is **out of scope** when any out rule matches, otherwise
//! **in scope** when any in rule matches, otherwise **unlabelled**. Out rules
//! always win, independent of rule order or specificity, so excluding a
//! subtree of an in-scope host is always one extra rule.

use std::fmt;

use crate::project::ExchangeSummary;

/// Largest accepted pattern, in bytes.
pub const MAX_SCOPE_PATTERN_BYTES: usize = 2048;

/// Whether a rule puts matching traffic in or out of scope.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScopeKind {
    In,
    Out,
}

impl ScopeKind {
    /// Both kinds, in display order.
    pub const ALL: [Self; 2] = [Self::In, Self::Out];

    /// Stable stored identifier.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::In => "in",
            Self::Out => "out",
        }
    }

    /// Human-readable rule kind.
    pub const fn label(self) -> &'static str {
        match self {
            Self::In => "In scope",
            Self::Out => "Out of scope",
        }
    }

    /// The other kind.
    pub const fn toggled(self) -> Self {
        match self {
            Self::In => Self::Out,
            Self::Out => Self::In,
        }
    }

    /// Parses a stored identifier.
    pub fn from_stored(raw: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|kind| kind.as_str() == raw)
    }
}

impl fmt::Display for ScopeKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// The scope label of one exchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum ScopeLabel {
    In,
    Out,
    /// No rule matches.
    Unlabelled,
}

impl ScopeLabel {
    /// Text label, also the text alternative of any visual marker.
    pub const fn label(self) -> &'static str {
        match self {
            Self::In => "In scope",
            Self::Out => "Out of scope",
            Self::Unlabelled => "Unlabelled",
        }
    }

    /// Short text for narrow table columns.
    pub const fn short(self) -> &'static str {
        match self {
            Self::In => "In",
            Self::Out => "Out",
            Self::Unlabelled => "—",
        }
    }
}

impl From<ScopeKind> for ScopeLabel {
    fn from(kind: ScopeKind) -> Self {
        match kind {
            ScopeKind::In => Self::In,
            ScopeKind::Out => Self::Out,
        }
    }
}

impl fmt::Display for ScopeLabel {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.label())
    }
}

/// Project-local identifier of a stored scope rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ScopeRuleId(pub(crate) i64);

impl ScopeRuleId {
    pub const fn as_i64(self) -> i64 {
        self.0
    }
}

impl fmt::Display for ScopeRuleId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Host part of a pattern.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum HostMatch {
    /// Lowercase host, or bracketed lowercase IPv6 literal.
    Exact(String),
    /// Lowercase parent domain of a `*.` wildcard, without the leading dot.
    Subdomains(String),
}

/// A parsed, normalized scope pattern.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ScopePattern {
    host: HostMatch,
    port: Option<u16>,
    /// Path prefix starting with `/`, for URL rules.
    path_prefix: Option<String>,
}

impl ScopePattern {
    /// Parses a pattern with the grammar described in the module docs.
    pub fn parse(input: &str) -> Result<Self, ScopePatternError> {
        let lead = input.len() - input.trim_start().len();
        let text = input.trim();
        let err = |offset: usize, message: &'static str| ScopePatternError {
            offset: lead + offset,
            message,
        };
        if text.is_empty() {
            return Err(err(
                0,
                "Enter a host such as example.com or a URL prefix such as example.com/api/.",
            ));
        }
        if text.len() > MAX_SCOPE_PATTERN_BYTES {
            return Err(err(0, "The pattern is longer than 2048 bytes."));
        }
        if let Some(pos) = text.find("://") {
            return Err(err(
                pos,
                "Leave out the scheme. Scope matches the host and path of any captured request, for example example.com/api/.",
            ));
        }
        if let Some(pos) = text.find(|c: char| c.is_whitespace() || c.is_control()) {
            return Err(err(
                pos,
                "Patterns cannot contain spaces or control characters.",
            ));
        }
        let (authority, path_prefix) = match text.find('/') {
            Some(slash) => (&text[..slash], Some(text[slash..].to_string())),
            None => (text, None),
        };
        if let Some(pos) = authority.find('@') {
            return Err(err(pos, "Patterns cannot contain user information (@)."));
        }
        let (host_text, port) =
            split_pattern_port(authority).map_err(|(off, msg)| err(off, msg))?;
        if host_text.is_empty() {
            return Err(err(0, "Enter a host before the port or path."));
        }
        let host = if let Some(rest) = host_text.strip_prefix("*.") {
            validate_hostname(rest).map_err(|(off, msg)| err(2 + off, msg))?;
            if rest.contains('*') {
                return Err(err(
                    2 + rest.find('*').unwrap_or(0),
                    "Use * only as the first label, as in *.example.com.",
                ));
            }
            HostMatch::Subdomains(rest.to_ascii_lowercase())
        } else if host_text.starts_with('[') {
            validate_ipv6(host_text).map_err(|(off, msg)| err(off, msg))?;
            HostMatch::Exact(host_text.to_ascii_lowercase())
        } else {
            if let Some(pos) = host_text.find('*') {
                return Err(err(
                    pos,
                    "Use * only as the first label, as in *.example.com.",
                ));
            }
            validate_hostname(host_text).map_err(|(off, msg)| err(off, msg))?;
            HostMatch::Exact(host_text.to_ascii_lowercase())
        };
        Ok(Self {
            host,
            port,
            path_prefix,
        })
    }

    /// Whether this is a URL rule (it has a path prefix).
    pub fn is_url(&self) -> bool {
        self.path_prefix.is_some()
    }

    /// Whether the pattern matches a stored authority and request target.
    pub fn matches(&self, authority: &str, path: &str) -> bool {
        let Some((host, port)) = split_stored_authority(authority) else {
            return false;
        };
        let host_ok = match &self.host {
            HostMatch::Exact(expected) => host.eq_ignore_ascii_case(expected),
            HostMatch::Subdomains(parent) => {
                host.len() > parent.len() + 1
                    && host.as_bytes()[host.len() - parent.len() - 1] == b'.'
                    && host[host.len() - parent.len()..].eq_ignore_ascii_case(parent)
            }
        };
        if !host_ok {
            return false;
        }
        if let Some(expected) = self.port
            && port != Some(expected)
        {
            return false;
        }
        match &self.path_prefix {
            Some(prefix) => path.starts_with(prefix.as_str()),
            None => true,
        }
    }
}

/// Canonical text form; parsing it again yields the same pattern.
impl fmt::Display for ScopePattern {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.host {
            HostMatch::Exact(host) => f.write_str(host)?,
            HostMatch::Subdomains(parent) => write!(f, "*.{parent}")?,
        }
        if let Some(port) = self.port {
            write!(f, ":{port}")?;
        }
        if let Some(prefix) = &self.path_prefix {
            f.write_str(prefix)?;
        }
        Ok(())
    }
}

/// Why a pattern was refused, with the byte offset in the original input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopePatternError {
    pub offset: usize,
    pub message: &'static str,
}

impl fmt::Display for ScopePatternError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} (at byte {})", self.message, self.offset)
    }
}

impl std::error::Error for ScopePatternError {}

type PartError = (usize, &'static str);

fn split_pattern_port(authority: &str) -> Result<(&str, Option<u16>), PartError> {
    let port_start = if authority.starts_with('[') {
        match authority.find(']') {
            Some(close) if close + 1 == authority.len() => return Ok((authority, None)),
            Some(close) if authority.as_bytes()[close + 1] == b':' => close + 1,
            Some(close) => {
                return Err((close + 1, "Expected : and a port after the IPv6 address."));
            }
            None => return Err((0, "Close the IPv6 address with ].")),
        }
    } else {
        match authority.rfind(':') {
            Some(colon) => colon,
            None => return Ok((authority, None)),
        }
    };
    let digits = &authority[port_start + 1..];
    if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
        return Err((
            port_start + 1,
            "Enter a port number from 1 to 65535 after :.",
        ));
    }
    match digits.parse::<u16>() {
        Ok(port) if port > 0 => Ok((&authority[..port_start], Some(port))),
        _ => Err((
            port_start + 1,
            "Enter a port number from 1 to 65535 after :.",
        )),
    }
}

fn validate_hostname(host: &str) -> Result<(), PartError> {
    if host.is_empty() {
        return Err((0, "Enter a domain after *."));
    }
    for (offset, b) in host.bytes().enumerate() {
        if !(b.is_ascii_alphanumeric() || b == b'.' || b == b'-' || b == b'_' || b == b'*') {
            return Err((
                offset,
                "Hosts may contain only letters, digits, '.', '-' and '_'.",
            ));
        }
    }
    let mut offset = 0;
    for label in host.split('.') {
        if label.is_empty() {
            return Err((offset, "Host labels cannot be empty."));
        }
        offset += label.len() + 1;
    }
    Ok(())
}

fn validate_ipv6(host: &str) -> Result<(), PartError> {
    let inner = &host[1..host.len() - 1];
    if inner.is_empty() || inner.parse::<std::net::Ipv6Addr>().is_err() {
        return Err((1, "Enter a valid IPv6 address between [ and ]."));
    }
    Ok(())
}

/// Splits a stored authority into its host and explicit port. Userinfo, if a
/// client sent any, is ignored. Returns `None` for an unparseable authority.
fn split_stored_authority(authority: &str) -> Option<(&str, Option<u16>)> {
    let authority = authority
        .rsplit_once('@')
        .map_or(authority, |(_, rest)| rest);
    if authority.starts_with('[') {
        let close = authority.find(']')?;
        let host = &authority[..=close];
        let rest = &authority[close + 1..];
        if rest.is_empty() {
            return Some((host, None));
        }
        let port = rest.strip_prefix(':')?.parse().ok()?;
        return Some((host, Some(port)));
    }
    match authority.rsplit_once(':') {
        Some((host, port)) => Some((host, Some(port.parse().ok()?))),
        None => Some((authority, None)),
    }
}

/// A stored scope rule.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ScopeRule {
    pub id: ScopeRuleId,
    pub kind: ScopeKind,
    pub pattern: ScopePattern,
    /// Creation time in milliseconds since the Unix epoch.
    pub created_at_ms: i64,
}

/// The rules of one project, compiled for classification.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ScopeRules {
    rules: Vec<ScopeRule>,
}

/// The label of an exchange and the rule that decided it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ScopeMatch<'a> {
    pub label: ScopeLabel,
    /// The first rule, in stored order, of the winning kind; `None` when
    /// unlabelled.
    pub rule: Option<&'a ScopeRule>,
}

impl ScopeRules {
    pub fn new(rules: Vec<ScopeRule>) -> Self {
        Self { rules }
    }

    pub fn rules(&self) -> &[ScopeRule] {
        &self.rules
    }

    pub fn is_empty(&self) -> bool {
        self.rules.is_empty()
    }

    /// Classifies an authority and request target with out-wins precedence.
    pub fn explain(&self, authority: &str, path: &str) -> ScopeMatch<'_> {
        let mut first_in = None;
        for rule in &self.rules {
            if rule.pattern.matches(authority, path) {
                match rule.kind {
                    ScopeKind::Out => {
                        return ScopeMatch {
                            label: ScopeLabel::Out,
                            rule: Some(rule),
                        };
                    }
                    ScopeKind::In => {
                        first_in.get_or_insert(rule);
                    }
                }
            }
        }
        match first_in {
            Some(rule) => ScopeMatch {
                label: ScopeLabel::In,
                rule: Some(rule),
            },
            None => ScopeMatch {
                label: ScopeLabel::Unlabelled,
                rule: None,
            },
        }
    }

    pub fn classify(&self, authority: &str, path: &str) -> ScopeLabel {
        self.explain(authority, path).label
    }

    /// Classifies a history summary. Reads only its authority and path.
    pub fn classify_summary(&self, summary: &ExchangeSummary) -> ScopeLabel {
        self.classify(&summary.authority, &summary.path)
    }

    /// Like [`classify_summary`](Self::classify_summary), with the deciding rule.
    pub fn explain_summary(&self, summary: &ExchangeSummary) -> ScopeMatch<'_> {
        self.explain(&summary.authority, &summary.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(text: &str) -> ScopePattern {
        ScopePattern::parse(text).unwrap_or_else(|e| panic!("{text}: {e}"))
    }

    fn rules(list: &[(ScopeKind, &str)]) -> ScopeRules {
        ScopeRules::new(
            list.iter()
                .enumerate()
                .map(|(i, (kind, text))| ScopeRule {
                    id: ScopeRuleId(i as i64 + 1),
                    kind: *kind,
                    pattern: p(text),
                    created_at_ms: 0,
                })
                .collect(),
        )
    }

    #[test]
    fn exact_host_matches_any_port_case_insensitively() {
        let pat = p("Example.COM");
        assert_eq!(pat.to_string(), "example.com");
        assert!(pat.matches("example.com", "/"));
        assert!(pat.matches("EXAMPLE.com:8080", "/x"));
        assert!(pat.matches("example.com:443", ""));
        assert!(!pat.matches("a.example.com", "/"));
        assert!(!pat.matches("example.com.evil", "/"));
        assert!(!pat.matches("notexample.com", "/"));
    }

    #[test]
    fn port_must_be_explicit_and_equal() {
        let pat = p("example.com:8443");
        assert!(pat.matches("example.com:8443", "/"));
        assert!(!pat.matches("example.com", "/"));
        assert!(!pat.matches("example.com:443", "/"));
        assert!(!p("example.com:80").matches("example.com", "/"));
    }

    #[test]
    fn wildcard_matches_subdomains_only() {
        let pat = p("*.Example.com");
        assert_eq!(pat.to_string(), "*.example.com");
        assert!(pat.matches("a.example.com", "/"));
        assert!(pat.matches("a.b.EXAMPLE.com:1", "/"));
        assert!(!pat.matches("example.com", "/"));
        assert!(!pat.matches("badexample.com", "/"));
        assert!(!pat.matches(".example.com", "/"));
    }

    #[test]
    fn url_prefix_is_case_sensitive_string_prefix() {
        let pat = p("example.com/api/");
        assert!(pat.is_url());
        assert!(pat.matches("example.com", "/api/users?x=1"));
        assert!(pat.matches("example.com:9000", "/api/"));
        assert!(!pat.matches("example.com", "/API/users"));
        assert!(!pat.matches("example.com", "/api"));
        assert!(!pat.matches("other.com", "/api/"));
        assert!(p("example.com/api").matches("example.com", "/apix"));
        assert!(p("example.com:8080/a?b").matches("example.com:8080", "/a?b=1"));
    }

    #[test]
    fn ipv6_literals() {
        let pat = p("[::1]:8080");
        assert!(pat.matches("[::1]:8080", "/"));
        assert!(!pat.matches("[::1]", "/"));
        assert!(p("[::1]").matches("[::1]:9", "/"));
        assert!(ScopePattern::parse("[::1").is_err());
        assert!(ScopePattern::parse("[zz]").is_err());
    }

    #[test]
    fn userinfo_in_stored_authority_is_ignored() {
        assert!(p("example.com").matches("user:pw@example.com:80", "/"));
        assert!(!p("pw").matches("user:pw@example.com", "/"));
    }

    #[test]
    fn rejects_bad_patterns_with_offsets() {
        let e = ScopePattern::parse("  https://example.com").unwrap_err();
        assert_eq!(e.offset, 7);
        assert!(ScopePattern::parse("").is_err());
        assert!(ScopePattern::parse("   ").is_err());
        assert_eq!(ScopePattern::parse("a*.b.com").unwrap_err().offset, 1);
        assert!(ScopePattern::parse("*.").is_err());
        assert!(ScopePattern::parse("*.a.*.b").is_err());
        assert!(ScopePattern::parse("a b").is_err());
        assert!(ScopePattern::parse("a..b").is_err());
        assert!(ScopePattern::parse("example.com:0").is_err());
        assert!(ScopePattern::parse("example.com:70000").is_err());
        assert!(ScopePattern::parse("example.com:").is_err());
        assert!(ScopePattern::parse(":80").is_err());
        assert!(ScopePattern::parse("/api").is_err());
        assert!(ScopePattern::parse("u@example.com").is_err());
        assert!(ScopePattern::parse(&"a".repeat(MAX_SCOPE_PATTERN_BYTES + 1)).is_err());
    }

    #[test]
    fn canonical_form_round_trips() {
        for text in ["example.com", "*.a.b:99/x/y?z", "[::1]:1/", "host_1"] {
            let pat = p(text);
            assert_eq!(p(&pat.to_string()), pat);
        }
    }

    #[test]
    fn out_wins_and_unlabelled_is_distinct() {
        use ScopeKind::{In, Out};
        let set = rules(&[
            (In, "*.example.com"),
            (In, "example.com"),
            (Out, "example.com/logout"),
            (Out, "cdn.example.com"),
        ]);
        assert_eq!(set.classify("example.com", "/"), ScopeLabel::In);
        assert_eq!(set.classify("example.com", "/logout?x"), ScopeLabel::Out);
        assert_eq!(set.classify("cdn.example.com:443", "/"), ScopeLabel::Out);
        assert_eq!(set.classify("api.example.com", "/"), ScopeLabel::In);
        assert_eq!(set.classify("other.org", "/"), ScopeLabel::Unlabelled);
        let m = set.explain("example.com", "/logout");
        assert_eq!(m.rule.map(|r| r.id), Some(ScopeRuleId(3)));
        let m = set.explain("api.example.com", "/");
        assert_eq!(m.rule.map(|r| r.id), Some(ScopeRuleId(1)));
        assert_eq!(
            ScopeRules::default().classify("a", "/"),
            ScopeLabel::Unlabelled
        );
        // Order does not change precedence.
        let reversed = rules(&[(Out, "example.com/logout"), (In, "example.com")]);
        assert_eq!(reversed.classify("example.com", "/logout"), ScopeLabel::Out);
    }
}
