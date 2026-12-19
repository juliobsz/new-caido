//! Shared outbound-request contracts used by every active tool.
//!
//! Replay, the fuzzer, the scanners, authorization testing and the crawler
//! all build raw HTTP requests and need them sent somewhere. They depend only
//! on [`RequestSender`], so each tool can be written and unit-tested with a
//! fake sender before the proxy engine provides the real one, which captures
//! every send into the open project.
//!
//! [`message`] holds a lenient HTTP/1.x parser and serializer that keeps the
//! original bytes, so tools can edit structured fields or send raw bytes
//! exactly as written.

pub mod message;

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

pub use message::{HeaderList, ParseError, ParsedRequest, ParsedResponse};

/// Where an outbound request is sent.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Target {
    pub host: String,
    pub port: u16,
    pub tls: bool,
    /// SNI and certificate name override; `None` uses `host`.
    pub sni: Option<String>,
}

impl Target {
    pub fn new(host: impl Into<String>, port: u16, tls: bool) -> Self {
        Self {
            host: host.into(),
            port,
            tls,
            sni: None,
        }
    }

    /// `https://host[:port]` style origin, omitting default ports.
    pub fn origin(&self) -> String {
        let scheme = if self.tls { "https" } else { "http" };
        let default = if self.tls { 443 } else { 80 };
        if self.port == default {
            format!("{scheme}://{}", self.host)
        } else {
            format!("{scheme}://{}:{}", self.host, self.port)
        }
    }
}

/// Which tool produced a request; stored with the resulting exchange so
/// history can be filtered by source.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum RequestSource {
    Proxy,
    Replay,
    Fuzzer,
    Scanner,
    Crawler,
    Discovery,
    Authorization,
    Sequencer,
    Macro,
    Plugin,
    Workflow,
    Other,
}

impl RequestSource {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Proxy => "proxy",
            Self::Replay => "replay",
            Self::Fuzzer => "fuzzer",
            Self::Scanner => "scanner",
            Self::Crawler => "crawler",
            Self::Discovery => "discovery",
            Self::Authorization => "authorization",
            Self::Sequencer => "sequencer",
            Self::Macro => "macro",
            Self::Plugin => "plugin",
            Self::Workflow => "workflow",
            Self::Other => "other",
        }
    }
}

/// Per-request transport options.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SendOptions {
    /// Whole-exchange timeout.
    pub timeout: Duration,
    /// Send `raw` byte for byte, without fixing `Content-Length`, line
    /// endings or the `Host` header. When false the sender may normalize.
    pub raw: bool,
    /// Send a normalized HTTP/2 request. Requires h2 ALPN for TLS,
    /// uses prior knowledge on cleartext. Incompatible with raw mode.
    pub http2: bool,
    /// Record the exchange in the open project.
    pub record: bool,
    /// Skip upstream certificate validation (on by default for testing tools).
    pub ignore_tls_errors: bool,
    /// Maximum response body bytes kept in [`OutboundResponse::raw`].
    pub max_response_bytes: usize,
}

impl Default for SendOptions {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(30),
            raw: false,
            http2: false,
            record: true,
            ignore_tls_errors: true,
            max_response_bytes: 32 * 1024 * 1024,
        }
    }
}

/// One request to send.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutboundRequest {
    pub target: Target,
    /// Complete HTTP/1.x request bytes (request line, headers, body).
    pub raw: Vec<u8>,
    pub source: RequestSource,
    pub options: SendOptions,
}

/// The response to an [`OutboundRequest`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutboundResponse {
    /// Complete response bytes as received (status line, headers, body after
    /// transfer decoding), truncated to `max_response_bytes`.
    pub raw: Vec<u8>,
    /// Time from the first request byte written to the last response byte.
    pub elapsed: Duration,
    /// Exchange recorded in the project, when `record` was set and a project
    /// is open.
    pub exchange_id: Option<i64>,
}

impl OutboundResponse {
    /// Parses [`Self::raw`]. Returns `None` for unparseable responses.
    pub fn parsed(&self) -> Option<ParsedResponse> {
        ParsedResponse::parse(&self.raw).ok()
    }
}

/// Why a send failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SendError {
    Connect(String),
    Tls(String),
    Timeout,
    Io(String),
    Protocol(String),
    Cancelled,
}

impl fmt::Display for SendError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Connect(e) => write!(f, "connection failed: {e}"),
            Self::Tls(e) => write!(f, "TLS failed: {e}"),
            Self::Timeout => write!(f, "timed out"),
            Self::Io(e) => write!(f, "I/O error: {e}"),
            Self::Protocol(e) => write!(f, "protocol error: {e}"),
            Self::Cancelled => write!(f, "cancelled"),
        }
    }
}

impl std::error::Error for SendError {}

pub type SendFuture<'a> =
    Pin<Box<dyn Future<Output = Result<OutboundResponse, SendError>> + Send + 'a>>;

/// Sends requests. The proxy engine provides the real implementation; tools
/// take `Arc<dyn RequestSender>` and tests pass a fake.
pub trait RequestSender: Send + Sync {
    fn send(&self, request: OutboundRequest) -> SendFuture<'_>;
}
