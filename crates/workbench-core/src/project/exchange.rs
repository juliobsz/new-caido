//! Exchange, message revision, header and bounded chunked body storage
//! (ADR 0002, ADR 0003, `docs/specs/projects.md`, `docs/specs/capture.md`).

use crate::history_filter::HistoryFilter;
use std::cell::Cell;
use std::fmt;
use std::path::Path;

use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};

use super::ProjectError;

/// Default maximum size of one stored body chunk (64 KiB).
pub const DEFAULT_BODY_CHUNK_SIZE: usize = 64 * 1024;

/// Hard upper bound on a single stored body chunk (256 KiB).
pub const MAX_BODY_CHUNK_SIZE: usize = 256 * 1024;

/// Terminal reason recorded when startup recovery interrupts an orphaned active
/// record from a prior writer that exited without finishing.
pub const RECOVERY_INTERRUPTED_REASON: &str = "writer_interrupted_on_reopen";

/// Tables required by schema v2 in addition to the v1 `project` table.
pub(crate) const REQUIRED_V2_TABLES: [&str; 7] = [
    "project_state",
    "connections",
    "bodies",
    "body_chunks",
    "exchanges",
    "message_revisions",
    "message_headers",
];

/// Schema v2 additions applied both on fresh project creation and during
/// transactional v1 → v2 migration. Uses `CREATE TABLE` (not `IF NOT EXISTS`)
/// so a conflicting or half-migrated schema fails cleanly and rolls back.
pub(crate) const SCHEMA_V2_EXTENSIONS: &str = "
CREATE TABLE project_state (
    singleton         INTEGER PRIMARY KEY CHECK (singleton = 1),
    next_exchange_seq INTEGER NOT NULL CHECK (next_exchange_seq >= 1)
) STRICT;

INSERT INTO project_state (singleton, next_exchange_seq) VALUES (1, 1);

CREATE TABLE connections (
    id                  INTEGER PRIMARY KEY AUTOINCREMENT,
    listener            TEXT    NOT NULL,
    peer                TEXT    NOT NULL,
    negotiated_protocol TEXT    NOT NULL,
    started_at_ms       INTEGER NOT NULL,
    ended_at_ms         INTEGER,
    state               TEXT    NOT NULL CHECK (state IN (
                            'active',
                            'closed',
                            'interrupted',
                            'failed'
                        ))
) STRICT;

CREATE TABLE bodies (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    capture_layer   TEXT    NOT NULL CHECK (capture_layer IN (
                        'post_transfer_pre_content_decode',
                        'synthetic_unframed',
                        'wire_framed',
                        'content_decoded'
                    )),
    committed_len   INTEGER NOT NULL DEFAULT 0 CHECK (committed_len >= 0),
    expected_len    INTEGER CHECK (expected_len IS NULL OR expected_len >= 0),
    completeness    TEXT    NOT NULL CHECK (completeness IN (
                        'in_progress',
                        'complete',
                        'interrupted',
                        'truncated',
                        'failed'
                    )),
    terminal_reason TEXT,
    chunk_limit     INTEGER NOT NULL CHECK (chunk_limit > 0)
) STRICT;

CREATE TABLE body_chunks (
    body_id    INTEGER NOT NULL REFERENCES bodies(id),
    offset     INTEGER NOT NULL CHECK (offset >= 0),
    end_offset INTEGER NOT NULL CHECK (end_offset > offset),
    data       BLOB    NOT NULL CHECK (length(data) = end_offset - offset),
    PRIMARY KEY (body_id, offset)
) STRICT, WITHOUT ROWID;

CREATE TRIGGER trg_body_chunks_immutable
BEFORE UPDATE ON body_chunks
BEGIN
    SELECT RAISE(ABORT, 'body chunks are immutable');
END;

CREATE TABLE exchanges (
    id              INTEGER PRIMARY KEY AUTOINCREMENT,
    seq             INTEGER NOT NULL UNIQUE CHECK (seq >= 1),
    connection_id   INTEGER REFERENCES connections(id),
    stream_id       INTEGER CHECK (stream_id IS NULL OR stream_id >= 0),
    method          TEXT    NOT NULL CHECK (length(method) > 0),
    authority       TEXT    NOT NULL,
    path            TEXT    NOT NULL,
    status_code     INTEGER CHECK (status_code IS NULL OR (status_code >= 100 AND status_code <= 999)),
    started_at_ms   INTEGER NOT NULL,
    ended_at_ms     INTEGER,
    duration_ms     INTEGER CHECK (duration_ms IS NULL OR duration_ms >= 0),
    state           TEXT    NOT NULL CHECK (state IN (
                        'active',
                        'complete',
                        'interrupted',
                        'truncated',
                        'failed'
                    )),
    error_category  TEXT    CHECK (error_category IS NULL OR error_category IN (
                        'client_cancelled',
                        'upstream_disconnected',
                        'upstream_connect_failed',
                        'protocol_error',
                        'limit_exceeded',
                        'storage_error',
                        'shutdown',
                        'crash_recovery',
                        'other'
                    )),
    terminal_reason TEXT
) STRICT;

CREATE TABLE message_revisions (
    id                 INTEGER PRIMARY KEY AUTOINCREMENT,
    exchange_id        INTEGER NOT NULL REFERENCES exchanges(id),
    direction          TEXT    NOT NULL CHECK (direction IN ('request', 'response')),
    source_revision_id INTEGER REFERENCES message_revisions(id),
    protocol_version   TEXT    NOT NULL,
    status_code        INTEGER CHECK (status_code IS NULL OR (status_code >= 100 AND status_code <= 999)),
    reason_phrase      TEXT,
    fidelity           TEXT    NOT NULL CHECK (fidelity IN (
                           'parsed_fields',
                           'reconstructed',
                           'wire_observed'
                       )),
    body_id            INTEGER REFERENCES bodies(id),
    state              TEXT    NOT NULL CHECK (state IN (
                           'headers_received',
                           'streaming',
                           'complete',
                           'interrupted',
                           'truncated',
                           'failed'
                       )),
    error_category     TEXT    CHECK (error_category IS NULL OR error_category IN (
                           'client_cancelled',
                           'upstream_disconnected',
                           'upstream_connect_failed',
                           'protocol_error',
                           'limit_exceeded',
                           'storage_error',
                           'shutdown',
                           'crash_recovery',
                           'other'
                       )),
    terminal_reason    TEXT,
    recorded_at_ms     INTEGER NOT NULL
) STRICT;

CREATE TABLE message_headers (
    revision_id INTEGER NOT NULL REFERENCES message_revisions(id),
    position    INTEGER NOT NULL CHECK (position >= 0),
    name        TEXT    NOT NULL,
    value       BLOB    NOT NULL,
    PRIMARY KEY (revision_id, position)
) STRICT, WITHOUT ROWID;

CREATE INDEX idx_exchanges_method_seq ON exchanges (method, seq DESC);
CREATE INDEX idx_exchanges_authority_seq ON exchanges (authority, seq DESC);
CREATE INDEX idx_exchanges_status_seq ON exchanges (status_code, seq DESC);

CREATE UNIQUE INDEX idx_message_revisions_original_dir
    ON message_revisions (exchange_id, direction)
    WHERE source_revision_id IS NULL;
CREATE INDEX idx_message_revisions_exchange
    ON message_revisions (exchange_id, direction, id);
CREATE INDEX idx_message_revisions_body
    ON message_revisions (body_id)
    WHERE body_id IS NOT NULL;

CREATE INDEX idx_connections_active
    ON connections (id)
    WHERE state = 'active';
CREATE INDEX idx_exchanges_active
    ON exchanges (id)
    WHERE state = 'active';
CREATE INDEX idx_message_revisions_active
    ON message_revisions (id)
    WHERE state IN ('headers_received', 'streaming');
CREATE INDEX idx_bodies_active
    ON bodies (id)
    WHERE completeness = 'in_progress';
";

macro_rules! define_id {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(i64);

        impl $name {
            pub const fn as_i64(self) -> i64 {
                self.0
            }

            pub(crate) const fn from_raw(raw: i64) -> Self {
                Self(raw)
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, "{}", self.0)
            }
        }
    };
}

define_id!(
    /// Stable project-local connection identifier.
    ConnectionId
);
define_id!(
    /// Stable project-local exchange identifier.
    ExchangeId
);
define_id!(
    /// Stable project-local message revision identifier.
    RevisionId
);
define_id!(
    /// Stable project-local body identifier.
    BodyId
);

/// Lifecycle state of a stored connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ConnectionState {
    Active,
    Closed,
    Interrupted,
    Failed,
}

impl ConnectionState {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Closed => "closed",
            Self::Interrupted => "interrupted",
            Self::Failed => "failed",
        }
    }

    fn parse(raw: &str, path: &Path) -> Result<Self, ProjectError> {
        match raw {
            "active" => Ok(Self::Active),
            "closed" => Ok(Self::Closed),
            "interrupted" => Ok(Self::Interrupted),
            "failed" => Ok(Self::Failed),
            other => Err(ProjectError::Integrity {
                path: path.to_path_buf(),
                reason: format!("unknown connection state '{other}'"),
            }),
        }
    }

    pub const fn is_terminal(self) -> bool {
        !matches!(self, Self::Active)
    }
}

/// Lifecycle state of an exchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ExchangeState {
    Active,
    Complete,
    Interrupted,
    Truncated,
    Failed,
}

impl ExchangeState {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Complete => "complete",
            Self::Interrupted => "interrupted",
            Self::Truncated => "truncated",
            Self::Failed => "failed",
        }
    }

    fn parse(raw: &str, path: &Path) -> Result<Self, ProjectError> {
        match raw {
            "active" => Ok(Self::Active),
            "complete" => Ok(Self::Complete),
            "interrupted" => Ok(Self::Interrupted),
            "truncated" => Ok(Self::Truncated),
            "failed" => Ok(Self::Failed),
            other => Err(ProjectError::Integrity {
                path: path.to_path_buf(),
                reason: format!("unknown exchange state '{other}'"),
            }),
        }
    }

    pub const fn is_active(self) -> bool {
        matches!(self, Self::Active)
    }

    pub const fn is_terminal(self) -> bool {
        !self.is_active()
    }
}

/// Direction of a message revision within an exchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageDirection {
    Request,
    Response,
}

impl MessageDirection {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Request => "request",
            Self::Response => "response",
        }
    }

    fn parse(raw: &str, path: &Path) -> Result<Self, ProjectError> {
        match raw {
            "request" => Ok(Self::Request),
            "response" => Ok(Self::Response),
            other => Err(ProjectError::Integrity {
                path: path.to_path_buf(),
                reason: format!("unknown message direction '{other}'"),
            }),
        }
    }
}

/// Capture lifecycle state of a single message direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageState {
    HeadersReceived,
    Streaming,
    Complete,
    Interrupted,
    Truncated,
    Failed,
}

impl MessageState {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::HeadersReceived => "headers_received",
            Self::Streaming => "streaming",
            Self::Complete => "complete",
            Self::Interrupted => "interrupted",
            Self::Truncated => "truncated",
            Self::Failed => "failed",
        }
    }

    fn parse(raw: &str, path: &Path) -> Result<Self, ProjectError> {
        match raw {
            "headers_received" => Ok(Self::HeadersReceived),
            "streaming" => Ok(Self::Streaming),
            "complete" => Ok(Self::Complete),
            "interrupted" => Ok(Self::Interrupted),
            "truncated" => Ok(Self::Truncated),
            "failed" => Ok(Self::Failed),
            other => Err(ProjectError::Integrity {
                path: path.to_path_buf(),
                reason: format!("unknown message state '{other}'"),
            }),
        }
    }

    pub const fn is_active(self) -> bool {
        matches!(self, Self::HeadersReceived | Self::Streaming)
    }

    pub const fn is_terminal(self) -> bool {
        !self.is_active()
    }
}

/// Completeness and terminal state of a stored body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyCompleteness {
    InProgress,
    Complete,
    Interrupted,
    Truncated,
    Failed,
}

impl BodyCompleteness {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::InProgress => "in_progress",
            Self::Complete => "complete",
            Self::Interrupted => "interrupted",
            Self::Truncated => "truncated",
            Self::Failed => "failed",
        }
    }

    fn parse(raw: &str, path: &Path) -> Result<Self, ProjectError> {
        match raw {
            "in_progress" => Ok(Self::InProgress),
            "complete" => Ok(Self::Complete),
            "interrupted" => Ok(Self::Interrupted),
            "truncated" => Ok(Self::Truncated),
            "failed" => Ok(Self::Failed),
            other => Err(ProjectError::Integrity {
                path: path.to_path_buf(),
                reason: format!("unknown body completeness '{other}'"),
            }),
        }
    }

    pub const fn is_active(self) -> bool {
        matches!(self, Self::InProgress)
    }

    pub const fn is_complete(self) -> bool {
        matches!(self, Self::Complete)
    }

    pub const fn is_partial(self) -> bool {
        matches!(self, Self::Interrupted | Self::Truncated | Self::Failed)
    }

    pub const fn is_terminal(self) -> bool {
        !self.is_active()
    }
}

/// Terminal outcome recorded when finalizing a message or exchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TerminalOutcome {
    Complete,
    Interrupted,
    Truncated,
    Failed,
}

impl TerminalOutcome {
    const fn message_state(self) -> MessageState {
        match self {
            Self::Complete => MessageState::Complete,
            Self::Interrupted => MessageState::Interrupted,
            Self::Truncated => MessageState::Truncated,
            Self::Failed => MessageState::Failed,
        }
    }

    const fn body_completeness(self) -> BodyCompleteness {
        match self {
            Self::Complete => BodyCompleteness::Complete,
            Self::Interrupted => BodyCompleteness::Interrupted,
            Self::Truncated => BodyCompleteness::Truncated,
            Self::Failed => BodyCompleteness::Failed,
        }
    }

    const fn exchange_state(self) -> ExchangeState {
        match self {
            Self::Complete => ExchangeState::Complete,
            Self::Interrupted => ExchangeState::Interrupted,
            Self::Truncated => ExchangeState::Truncated,
            Self::Failed => ExchangeState::Failed,
        }
    }
}

/// Fidelity label declaring how stored header fields were obtained (ADR 0003).
/// Callers must never claim `WireObserved` for generated or parsed-only inputs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeaderFidelity {
    /// Ordered field list supplied by a parser or generator without raw wire bytes.
    ParsedFields,
    /// Header display reconstructed from normalized metadata (for example HTTP/2).
    Reconstructed,
    /// Header bytes/fields directly verified against raw wire framing.
    WireObserved,
}

impl HeaderFidelity {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::ParsedFields => "parsed_fields",
            Self::Reconstructed => "reconstructed",
            Self::WireObserved => "wire_observed",
        }
    }

    fn parse(raw: &str, path: &Path) -> Result<Self, ProjectError> {
        match raw {
            "parsed_fields" => Ok(Self::ParsedFields),
            "reconstructed" => Ok(Self::Reconstructed),
            "wire_observed" => Ok(Self::WireObserved),
            other => Err(ProjectError::Integrity {
                path: path.to_path_buf(),
                reason: format!("unknown header fidelity '{other}'"),
            }),
        }
    }

    pub const fn is_reconstructed(self) -> bool {
        matches!(self, Self::Reconstructed)
    }
}

/// Layer at which stored body bytes were captured (ADR 0003, `docs/specs/capture.md`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyCaptureLayer {
    /// Content bytes after HTTP transfer framing and prior to content decoding.
    PostTransferPreContentDecode,
    /// Generated or synthetic content bytes not observed over a network wire.
    SyntheticUnframed,
    /// Raw wire-framed body bytes.
    WireFramed,
    /// Decoded content bytes produced by a derived view or revision.
    ContentDecoded,
}

impl BodyCaptureLayer {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::PostTransferPreContentDecode => "post_transfer_pre_content_decode",
            Self::SyntheticUnframed => "synthetic_unframed",
            Self::WireFramed => "wire_framed",
            Self::ContentDecoded => "content_decoded",
        }
    }

    fn parse(raw: &str, path: &Path) -> Result<Self, ProjectError> {
        match raw {
            "post_transfer_pre_content_decode" => Ok(Self::PostTransferPreContentDecode),
            "synthetic_unframed" => Ok(Self::SyntheticUnframed),
            "wire_framed" => Ok(Self::WireFramed),
            "content_decoded" => Ok(Self::ContentDecoded),
            other => Err(ProjectError::Integrity {
                path: path.to_path_buf(),
                reason: format!("unknown body capture layer '{other}'"),
            }),
        }
    }

    /// Whether the stored bytes are prior to content-encoding decoding.
    pub const fn is_pre_content_decode(self) -> bool {
        !matches!(self, Self::ContentDecoded)
    }
}

/// Diagnostic error category for an interrupted, truncated or failed capture.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ErrorCategory {
    ClientCancelled,
    UpstreamDisconnected,
    UpstreamConnectFailed,
    ProtocolError,
    LimitExceeded,
    StorageError,
    Shutdown,
    CrashRecovery,
    Other,
}

impl ErrorCategory {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::ClientCancelled => "client_cancelled",
            Self::UpstreamDisconnected => "upstream_disconnected",
            Self::UpstreamConnectFailed => "upstream_connect_failed",
            Self::ProtocolError => "protocol_error",
            Self::LimitExceeded => "limit_exceeded",
            Self::StorageError => "storage_error",
            Self::Shutdown => "shutdown",
            Self::CrashRecovery => "crash_recovery",
            Self::Other => "other",
        }
    }

    fn parse(raw: &str, path: &Path) -> Result<Self, ProjectError> {
        match raw {
            "client_cancelled" => Ok(Self::ClientCancelled),
            "upstream_disconnected" => Ok(Self::UpstreamDisconnected),
            "upstream_connect_failed" => Ok(Self::UpstreamConnectFailed),
            "protocol_error" => Ok(Self::ProtocolError),
            "limit_exceeded" => Ok(Self::LimitExceeded),
            "storage_error" => Ok(Self::StorageError),
            "shutdown" => Ok(Self::Shutdown),
            "crash_recovery" => Ok(Self::CrashRecovery),
            "other" => Ok(Self::Other),
            other => Err(ProjectError::Integrity {
                path: path.to_path_buf(),
                reason: format!("unknown error category '{other}'"),
            }),
        }
    }
}

/// One ordered HTTP header field, preserving original name casing, duplicates
/// and raw value bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HeaderField {
    pub name: String,
    pub value: Vec<u8>,
}

impl HeaderField {
    pub fn new(name: impl Into<String>, value: impl Into<Vec<u8>>) -> Self {
        Self {
            name: name.into(),
            value: value.into(),
        }
    }

    pub fn text(name: impl Into<String>, value: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            value: value.into().into_bytes(),
        }
    }

    pub fn value_str(&self) -> Option<&str> {
        std::str::from_utf8(&self.value).ok()
    }
}

/// Parameters for creating a new connection record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewConnection {
    pub listener: String,
    pub peer: String,
    pub negotiated_protocol: String,
    pub started_at_ms: i64,
}

/// Parameters for opening a new streaming body record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewBody {
    pub capture_layer: BodyCaptureLayer,
    pub expected_len: Option<u64>,
    /// Maximum size of each stored chunk in bytes. `None` uses
    /// [`DEFAULT_BODY_CHUNK_SIZE`].
    pub chunk_limit: Option<usize>,
}

impl NewBody {
    pub const fn new(capture_layer: BodyCaptureLayer) -> Self {
        Self {
            capture_layer,
            expected_len: None,
            chunk_limit: None,
        }
    }
}

/// Parameters for starting a new exchange with its request metadata and headers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewRequest {
    pub connection_id: Option<ConnectionId>,
    pub stream_id: Option<u64>,
    pub method: String,
    pub authority: String,
    pub path: String,
    pub protocol_version: String,
    pub headers: Vec<HeaderField>,
    pub fidelity: HeaderFidelity,
    pub started_at_ms: i64,
    pub body: Option<NewBody>,
}

/// Parameters for recording a response's metadata and headers on an active exchange.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewResponse {
    pub status_code: u16,
    pub reason_phrase: Option<String>,
    pub protocol_version: String,
    pub headers: Vec<HeaderField>,
    pub fidelity: HeaderFidelity,
    pub recorded_at_ms: i64,
    pub body: Option<NewBody>,
}

/// Parameters for finalizing a message direction (and its active body, if any).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FinishMessage {
    pub outcome: TerminalOutcome,
    pub error_category: Option<ErrorCategory>,
    pub reason: Option<String>,
}

impl FinishMessage {
    pub const fn complete() -> Self {
        Self {
            outcome: TerminalOutcome::Complete,
            error_category: None,
            reason: None,
        }
    }
}

/// Parameters for finalizing an exchange.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FinishExchange {
    pub outcome: TerminalOutcome,
    pub ended_at_ms: Option<i64>,
    pub duration_ms: Option<u64>,
    pub error_category: Option<ErrorCategory>,
    pub reason: Option<String>,
}

impl FinishExchange {
    pub const fn complete(ended_at_ms: Option<i64>, duration_ms: Option<u64>) -> Self {
        Self {
            outcome: TerminalOutcome::Complete,
            ended_at_ms,
            duration_ms,
            error_category: None,
            reason: None,
        }
    }
}

/// Stable identifiers allocated when starting an exchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StartedExchange {
    pub exchange_id: ExchangeId,
    pub seq: i64,
    pub request_revision_id: RevisionId,
    pub request_body_id: Option<BodyId>,
}

/// Stable identifiers allocated when recording a response on an exchange.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StartedResponse {
    pub revision_id: RevisionId,
    pub body_id: Option<BodyId>,
}

/// Result of atomically appending bytes to an active body.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BodyAppendResult {
    pub body_id: BodyId,
    pub offset: u64,
    pub bytes_written: u64,
    pub committed_len: u64,
    pub chunks_written: usize,
}

/// Stored connection record.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConnectionRecord {
    pub id: ConnectionId,
    pub listener: String,
    pub peer: String,
    pub negotiated_protocol: String,
    pub started_at_ms: i64,
    pub ended_at_ms: Option<i64>,
    pub state: ConnectionState,
}

/// Indexed summary of an exchange, read independently of headers and bodies.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExchangeSummary {
    pub id: ExchangeId,
    pub seq: i64,
    pub connection_id: Option<ConnectionId>,
    pub stream_id: Option<u64>,
    pub method: String,
    pub authority: String,
    pub path: String,
    pub status_code: Option<u16>,
    pub started_at_ms: i64,
    pub ended_at_ms: Option<i64>,
    pub duration_ms: Option<u64>,
    pub state: ExchangeState,
    pub error_category: Option<ErrorCategory>,
    pub terminal_reason: Option<String>,
    pub has_response: bool,
}

/// Metadata of a stored body, read independently of its chunk bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BodyMeta {
    pub id: BodyId,
    pub capture_layer: BodyCaptureLayer,
    pub committed_len: u64,
    pub expected_len: Option<u64>,
    pub completeness: BodyCompleteness,
    pub terminal_reason: Option<String>,
    pub chunk_limit: usize,
}

/// Offset and byte length of one stored body chunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BodyChunkMeta {
    pub offset: u64,
    pub len: usize,
}

/// Stored request or response revision with ordered header fields and body metadata.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MessageRevision {
    pub id: RevisionId,
    pub exchange_id: ExchangeId,
    pub direction: MessageDirection,
    pub source_revision_id: Option<RevisionId>,
    pub protocol_version: String,
    pub status_code: Option<u16>,
    pub reason_phrase: Option<String>,
    pub fidelity: HeaderFidelity,
    pub headers: Vec<HeaderField>,
    pub body: Option<BodyMeta>,
    pub state: MessageState,
    pub error_category: Option<ErrorCategory>,
    pub terminal_reason: Option<String>,
    pub recorded_at_ms: i64,
}

/// Full exchange metadata and original request/response revisions, read without
/// loading body bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExchangeDetail {
    pub summary: ExchangeSummary,
    pub request: MessageRevision,
    pub response: Option<MessageRevision>,
}

/// Ordered byte range read from a body alongside its committed length and completeness.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BodyRange {
    pub body_id: BodyId,
    pub requested_offset: u64,
    pub requested_len: usize,
    pub bytes: Vec<u8>,
    pub committed_len: u64,
    pub expected_len: Option<u64>,
    pub completeness: BodyCompleteness,
    pub terminal_reason: Option<String>,
    pub capture_layer: BodyCaptureLayer,
}

/// Sort order for listing exchanges by monotonic insertion sequence.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListOrder {
    Ascending,
    Descending,
}

/// Counts of orphaned active records marked interrupted when acquiring exclusive
/// writer ownership on project open.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RecoveryReport {
    pub connections_interrupted: usize,
    pub exchanges_interrupted: usize,
    pub revisions_interrupted: usize,
    pub bodies_interrupted: usize,
}

impl RecoveryReport {
    pub const fn recovered_any(self) -> bool {
        self.connections_interrupted > 0
            || self.exchanges_interrupted > 0
            || self.revisions_interrupted > 0
            || self.bodies_interrupted > 0
    }
}

/// Cumulative read activity of one project connection, as counted by the read
/// functions themselves.
///
/// `body_chunk_rows` counts `body_chunks` rows whose `data` BLOB was fetched;
/// it is the only query in this crate that loads body bytes. A history page
/// reads `exchanges` rows only, so paging leaves it unchanged; the first body
/// window read after selecting an exchange advances it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct ReadStats {
    /// `list_exchanges` calls.
    pub summary_queries: u64,
    /// Exchange summary rows returned by `list_exchanges`.
    pub summary_rows: u64,
    /// `read_exchange` calls (metadata, headers and body metadata).
    pub detail_reads: u64,
    /// `read_body_range` calls.
    pub body_range_reads: u64,
    /// `body_chunks` rows whose data bytes were fetched.
    pub body_chunk_rows: u64,
    /// Body bytes returned to callers.
    pub body_bytes: u64,
}

/// Interior-mutable counters behind [`ReadStats`], owned by one connection.
#[derive(Debug, Default)]
pub(crate) struct ReadCounters {
    summary_queries: Cell<u64>,
    summary_rows: Cell<u64>,
    detail_reads: Cell<u64>,
    body_range_reads: Cell<u64>,
    body_chunk_rows: Cell<u64>,
    body_bytes: Cell<u64>,
}

impl ReadCounters {
    pub(crate) fn snapshot(&self) -> ReadStats {
        ReadStats {
            summary_queries: self.summary_queries.get(),
            summary_rows: self.summary_rows.get(),
            detail_reads: self.detail_reads.get(),
            body_range_reads: self.body_range_reads.get(),
            body_chunk_rows: self.body_chunk_rows.get(),
            body_bytes: self.body_bytes.get(),
        }
    }
}

fn bump(cell: &Cell<u64>, by: u64) {
    cell.set(cell.get().saturating_add(by));
}

// --- internal helpers --------------------------------------------------------

fn to_sql_i64(value: u64, reason: &'static str) -> Result<i64, ProjectError> {
    i64::try_from(value).map_err(|_| ProjectError::InvalidArgument { reason })
}

fn from_sql_u64(value: i64, field: &str, path: &Path) -> Result<u64, ProjectError> {
    u64::try_from(value).map_err(|_| ProjectError::Integrity {
        path: path.to_path_buf(),
        reason: format!("negative value in {field}: {value}"),
    })
}

fn validate_chunk_limit(limit: Option<usize>) -> Result<usize, ProjectError> {
    let limit = limit.unwrap_or(DEFAULT_BODY_CHUNK_SIZE);
    if limit == 0 || limit > MAX_BODY_CHUNK_SIZE {
        return Err(ProjectError::InvalidArgument {
            reason: "body chunk limit must be between 1 and MAX_BODY_CHUNK_SIZE bytes",
        });
    }
    Ok(limit)
}

fn insert_body(
    tx: &rusqlite::Transaction<'_>,
    body: &NewBody,
    path: &Path,
) -> Result<BodyId, ProjectError> {
    let chunk_limit = validate_chunk_limit(body.chunk_limit)?;
    let expected_len = body
        .expected_len
        .map(|n| to_sql_i64(n, "expected body length exceeds SQLite integer range"))
        .transpose()?;
    tx.execute(
        "INSERT INTO bodies (capture_layer, committed_len, expected_len, completeness, terminal_reason, chunk_limit)
         VALUES (?1, 0, ?2, 'in_progress', NULL, ?3)",
        params![body.capture_layer.as_str(), expected_len, chunk_limit as i64],
    )
    .map_err(|err| ProjectError::sqlite(path, err))?;
    Ok(BodyId::from_raw(tx.last_insert_rowid()))
}

fn insert_headers(
    tx: &rusqlite::Transaction<'_>,
    revision_id: RevisionId,
    headers: &[HeaderField],
    path: &Path,
) -> Result<(), ProjectError> {
    let mut stmt = tx
        .prepare(
            "INSERT INTO message_headers (revision_id, position, name, value)
             VALUES (?1, ?2, ?3, ?4)",
        )
        .map_err(|err| ProjectError::sqlite(path, err))?;
    for (position, header) in headers.iter().enumerate() {
        stmt.execute(params![
            revision_id.as_i64(),
            position as i64,
            &header.name,
            &header.value,
        ])
        .map_err(|err| ProjectError::sqlite(path, err))?;
    }
    Ok(())
}

/// Scoped read savepoint giving multi-query WAL snapshot isolation on `&Connection`.
struct ReadSnapshot<'a> {
    conn: &'a Connection,
    active: bool,
}

impl<'a> ReadSnapshot<'a> {
    fn begin(conn: &'a Connection, path: &Path) -> Result<Self, ProjectError> {
        conn.execute_batch("SAVEPOINT wb_read;")
            .map_err(|err| ProjectError::sqlite(path, err))?;
        Ok(Self { conn, active: true })
    }

    fn finish(mut self, path: &Path) -> Result<(), ProjectError> {
        self.active = false;
        self.conn
            .execute_batch("RELEASE SAVEPOINT wb_read;")
            .map_err(|err| ProjectError::sqlite(path, err))
    }
}

impl Drop for ReadSnapshot<'_> {
    fn drop(&mut self) {
        if self.active {
            let _ = self
                .conn
                .execute_batch("ROLLBACK TO SAVEPOINT wb_read; RELEASE SAVEPOINT wb_read;");
        }
    }
}

// --- startup recovery --------------------------------------------------------

/// Marks any orphaned active connections, exchanges, message revisions and
/// bodies as interrupted under exclusive writer ownership. Already-terminal
/// records and committed body bytes stay untouched. Performs no writes when
/// nothing needs recovery.
pub(crate) fn recover_orphaned_records(
    conn: &mut Connection,
    path: &Path,
) -> Result<RecoveryReport, ProjectError> {
    finalize_active_records(
        conn,
        path,
        &ActiveRecordsFinish {
            outcome: TerminalOutcome::Interrupted,
            error_category: ErrorCategory::CrashRecovery,
            reason: RECOVERY_INTERRUPTED_REASON.to_string(),
            ended_at_ms: None,
        },
    )
}

/// Terminal state applied to every record still active when a capture session
/// ends (Stop, project close, app shutdown or storage failure).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ActiveRecordsFinish {
    /// `Interrupted` or `Failed`; `Complete` is never a truthful sweep result.
    pub outcome: TerminalOutcome,
    pub error_category: ErrorCategory,
    pub reason: String,
    /// End time stamped on swept exchanges and connections that lack one.
    pub ended_at_ms: Option<i64>,
}

/// Finalizes every active connection, exchange, message revision and body in
/// one transaction. Already-terminal records keep their own terminal cause,
/// and committed body bytes and lengths are never touched. Performs no writes
/// when nothing is active.
pub(crate) fn finalize_active_records(
    conn: &mut Connection,
    path: &Path,
    finish: &ActiveRecordsFinish,
) -> Result<RecoveryReport, ProjectError> {
    if finish.outcome == TerminalOutcome::Complete {
        return Err(ProjectError::InvalidArgument {
            reason: "active records cannot be swept as complete",
        });
    }
    let sql = |err| ProjectError::sqlite(path, err);
    let (has_conn, has_ex, has_rev, has_body): (bool, bool, bool, bool) = conn
        .query_row(
            "SELECT
                EXISTS (SELECT 1 FROM connections WHERE state = 'active'),
                EXISTS (SELECT 1 FROM exchanges WHERE state = 'active'),
                EXISTS (SELECT 1 FROM message_revisions WHERE state IN ('headers_received', 'streaming')),
                EXISTS (SELECT 1 FROM bodies WHERE completeness = 'in_progress')",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .map_err(sql)?;
    if !has_conn && !has_ex && !has_rev && !has_body {
        return Ok(RecoveryReport::default());
    }

    let category = finish.error_category.as_str();
    let reason = finish.reason.as_str();
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql)?;
    let bodies_interrupted = tx
        .execute(
            "UPDATE bodies
             SET completeness = ?1,
                 terminal_reason = COALESCE(terminal_reason, ?2)
             WHERE completeness = 'in_progress'",
            params![finish.outcome.body_completeness().as_str(), reason],
        )
        .map_err(sql)?;
    let revisions_interrupted = tx
        .execute(
            "UPDATE message_revisions
             SET state = ?1,
                 error_category = COALESCE(error_category, ?2),
                 terminal_reason = COALESCE(terminal_reason, ?3)
             WHERE state IN ('headers_received', 'streaming')",
            params![finish.outcome.message_state().as_str(), category, reason],
        )
        .map_err(sql)?;
    let exchanges_interrupted = tx
        .execute(
            "UPDATE exchanges
             SET state = ?1,
                 error_category = COALESCE(error_category, ?2),
                 terminal_reason = COALESCE(terminal_reason, ?3),
                 ended_at_ms = COALESCE(ended_at_ms, ?4),
                 duration_ms = COALESCE(duration_ms, CASE
                     WHEN ?4 IS NULL THEN NULL
                     ELSE MAX(0, ?4 - started_at_ms)
                 END)
             WHERE state = 'active'",
            params![
                finish.outcome.exchange_state().as_str(),
                category,
                reason,
                finish.ended_at_ms,
            ],
        )
        .map_err(sql)?;
    let connection_state = match finish.outcome {
        TerminalOutcome::Failed => ConnectionState::Failed,
        _ => ConnectionState::Interrupted,
    };
    let connections_interrupted = tx
        .execute(
            "UPDATE connections
             SET state = ?1,
                 ended_at_ms = COALESCE(ended_at_ms, ?2)
             WHERE state = 'active'",
            params![connection_state.as_str(), finish.ended_at_ms],
        )
        .map_err(sql)?;
    tx.commit().map_err(sql)?;

    Ok(RecoveryReport {
        connections_interrupted,
        exchanges_interrupted,
        revisions_interrupted,
        bodies_interrupted,
    })
}

// --- write operations --------------------------------------------------------

pub(crate) fn begin_connection(
    conn: &mut Connection,
    path: &Path,
    spec: &NewConnection,
) -> Result<ConnectionId, ProjectError> {
    let sql = |err| ProjectError::sqlite(path, err);
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql)?;
    tx.execute(
        "INSERT INTO connections (listener, peer, negotiated_protocol, started_at_ms, ended_at_ms, state)
         VALUES (?1, ?2, ?3, ?4, NULL, 'active')",
        params![
            &spec.listener,
            &spec.peer,
            &spec.negotiated_protocol,
            spec.started_at_ms,
        ],
    )
    .map_err(sql)?;
    let id = ConnectionId::from_raw(tx.last_insert_rowid());
    tx.commit().map_err(sql)?;
    Ok(id)
}

pub(crate) fn finish_connection(
    conn: &mut Connection,
    path: &Path,
    id: ConnectionId,
    state: ConnectionState,
    ended_at_ms: Option<i64>,
) -> Result<(), ProjectError> {
    if !state.is_terminal() {
        return Err(ProjectError::InvalidArgument {
            reason: "connection finish state must be terminal",
        });
    }
    let sql = |err| ProjectError::sqlite(path, err);
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql)?;
    let current: Option<String> = tx
        .query_row(
            "SELECT state FROM connections WHERE id = ?1",
            [id.as_i64()],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql)?;
    let Some(current) = current else {
        return Err(ProjectError::RecordNotFound {
            kind: "connection",
            id: id.as_i64(),
        });
    };
    if ConnectionState::parse(&current, path)?.is_terminal() {
        return Err(ProjectError::InvalidState {
            reason: "connection is already in a terminal state",
        });
    }
    tx.execute(
        "UPDATE connections SET state = ?1, ended_at_ms = ?2 WHERE id = ?3",
        params![state.as_str(), ended_at_ms, id.as_i64()],
    )
    .map_err(sql)?;
    tx.commit().map_err(sql)?;
    Ok(())
}

pub(crate) fn begin_exchange(
    conn: &mut Connection,
    path: &Path,
    req: &NewRequest,
) -> Result<StartedExchange, ProjectError> {
    if req.method.is_empty() {
        return Err(ProjectError::InvalidArgument {
            reason: "request method must not be empty",
        });
    }
    let stream_id = req
        .stream_id
        .map(|s| to_sql_i64(s, "stream_id exceeds SQLite integer range"))
        .transpose()?;
    if let Some(body) = &req.body {
        let _ = validate_chunk_limit(body.chunk_limit)?;
        if let Some(expected) = body.expected_len {
            let _ = to_sql_i64(
                expected,
                "expected body length exceeds SQLite integer range",
            )?;
        }
    }

    let sql = |err| ProjectError::sqlite(path, err);
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql)?;

    if let Some(connection_id) = req.connection_id {
        let exists: bool = tx
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM connections WHERE id = ?1)",
                [connection_id.as_i64()],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if !exists {
            return Err(ProjectError::RecordNotFound {
                kind: "connection",
                id: connection_id.as_i64(),
            });
        }
    }

    let seq: i64 = tx
        .query_row(
            "UPDATE project_state
             SET next_exchange_seq = next_exchange_seq + 1
             WHERE singleton = 1
             RETURNING next_exchange_seq - 1",
            [],
            |row| row.get(0),
        )
        .map_err(sql)?;

    tx.execute(
        "INSERT INTO exchanges (
             seq, connection_id, stream_id, method, authority, path,
             status_code, started_at_ms, ended_at_ms, duration_ms,
             state, error_category, terminal_reason
         )
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL, ?7, NULL, NULL, 'active', NULL, NULL)",
        params![
            seq,
            req.connection_id.map(ConnectionId::as_i64),
            stream_id,
            &req.method,
            &req.authority,
            &req.path,
            req.started_at_ms,
        ],
    )
    .map_err(sql)?;
    let exchange_id = ExchangeId::from_raw(tx.last_insert_rowid());

    let request_body_id = req
        .body
        .as_ref()
        .map(|body| insert_body(&tx, body, path))
        .transpose()?;

    tx.execute(
        "INSERT INTO message_revisions (
             exchange_id, direction, source_revision_id, protocol_version,
             status_code, reason_phrase, fidelity, body_id,
             state, error_category, terminal_reason, recorded_at_ms
         )
         VALUES (?1, 'request', NULL, ?2, NULL, NULL, ?3, ?4, 'headers_received', NULL, NULL, ?5)",
        params![
            exchange_id.as_i64(),
            &req.protocol_version,
            req.fidelity.as_str(),
            request_body_id.map(BodyId::as_i64),
            req.started_at_ms,
        ],
    )
    .map_err(sql)?;
    let request_revision_id = RevisionId::from_raw(tx.last_insert_rowid());

    insert_headers(&tx, request_revision_id, &req.headers, path)?;
    tx.commit().map_err(sql)?;

    Ok(StartedExchange {
        exchange_id,
        seq,
        request_revision_id,
        request_body_id,
    })
}

pub(crate) fn begin_response(
    conn: &mut Connection,
    path: &Path,
    exchange_id: ExchangeId,
    resp: &NewResponse,
) -> Result<StartedResponse, ProjectError> {
    if !(100..=999).contains(&resp.status_code) {
        return Err(ProjectError::InvalidArgument {
            reason: "response status code must be between 100 and 999",
        });
    }
    if let Some(body) = &resp.body {
        let _ = validate_chunk_limit(body.chunk_limit)?;
        if let Some(expected) = body.expected_len {
            let _ = to_sql_i64(
                expected,
                "expected body length exceeds SQLite integer range",
            )?;
        }
    }

    let sql = |err| ProjectError::sqlite(path, err);
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql)?;

    let exchange_state: Option<String> = tx
        .query_row(
            "SELECT state FROM exchanges WHERE id = ?1",
            [exchange_id.as_i64()],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql)?;
    let Some(exchange_state) = exchange_state else {
        return Err(ProjectError::RecordNotFound {
            kind: "exchange",
            id: exchange_id.as_i64(),
        });
    };
    if ExchangeState::parse(&exchange_state, path)?.is_terminal() {
        return Err(ProjectError::InvalidState {
            reason: "cannot record a response on a finalized exchange",
        });
    }

    let has_response: bool = tx
        .query_row(
            "SELECT EXISTS (
                 SELECT 1 FROM message_revisions
                 WHERE exchange_id = ?1 AND direction = 'response' AND source_revision_id IS NULL
             )",
            [exchange_id.as_i64()],
            |row| row.get(0),
        )
        .map_err(sql)?;
    if has_response {
        return Err(ProjectError::InvalidState {
            reason: "exchange already has a recorded response",
        });
    }

    let body_id = resp
        .body
        .as_ref()
        .map(|body| insert_body(&tx, body, path))
        .transpose()?;

    tx.execute(
        "INSERT INTO message_revisions (
             exchange_id, direction, source_revision_id, protocol_version,
             status_code, reason_phrase, fidelity, body_id,
             state, error_category, terminal_reason, recorded_at_ms
         )
         VALUES (?1, 'response', NULL, ?2, ?3, ?4, ?5, ?6, 'headers_received', NULL, NULL, ?7)",
        params![
            exchange_id.as_i64(),
            &resp.protocol_version,
            i64::from(resp.status_code),
            resp.reason_phrase.as_deref(),
            resp.fidelity.as_str(),
            body_id.map(BodyId::as_i64),
            resp.recorded_at_ms,
        ],
    )
    .map_err(sql)?;
    let revision_id = RevisionId::from_raw(tx.last_insert_rowid());

    insert_headers(&tx, revision_id, &resp.headers, path)?;

    tx.execute(
        "UPDATE exchanges SET status_code = ?1 WHERE id = ?2",
        params![i64::from(resp.status_code), exchange_id.as_i64()],
    )
    .map_err(sql)?;

    tx.commit().map_err(sql)?;

    Ok(StartedResponse {
        revision_id,
        body_id,
    })
}

pub(crate) fn append_body_bytes(
    conn: &mut Connection,
    path: &Path,
    body_id: BodyId,
    bytes: &[u8],
) -> Result<(BodyAppendResult, Option<ExchangeId>), ProjectError> {
    let sql = |err| ProjectError::sqlite(path, err);
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql)?;

    let row: Option<(i64, String, i64)> = tx
        .query_row(
            "SELECT committed_len, completeness, chunk_limit FROM bodies WHERE id = ?1",
            [body_id.as_i64()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(sql)?;
    let Some((committed_raw, completeness_raw, chunk_limit_raw)) = row else {
        return Err(ProjectError::RecordNotFound {
            kind: "body",
            id: body_id.as_i64(),
        });
    };
    let completeness = BodyCompleteness::parse(&completeness_raw, path)?;
    if !completeness.is_active() {
        return Err(ProjectError::InvalidState {
            reason: "cannot append bytes to a finalized body",
        });
    }
    let start_offset = from_sql_u64(committed_raw, "bodies.committed_len", path)?;
    let chunk_limit = usize::try_from(chunk_limit_raw).map_err(|_| ProjectError::Integrity {
        path: path.to_path_buf(),
        reason: format!("invalid bodies.chunk_limit: {chunk_limit_raw}"),
    })?;
    if chunk_limit == 0 {
        return Err(ProjectError::Integrity {
            path: path.to_path_buf(),
            reason: "bodies.chunk_limit must be positive".to_string(),
        });
    }

    let bytes_len = bytes.len() as u64;
    let final_offset =
        start_offset
            .checked_add(bytes_len)
            .ok_or(ProjectError::InvalidArgument {
                reason: "body length overflow",
            })?;
    let final_offset_sql = to_sql_i64(final_offset, "body length exceeds SQLite integer range")?;

    let mut cursor = start_offset;
    let mut chunks_written = 0usize;
    if !bytes.is_empty() {
        let mut stmt = tx
            .prepare(
                "INSERT INTO body_chunks (body_id, offset, end_offset, data)
                 VALUES (?1, ?2, ?3, ?4)",
            )
            .map_err(sql)?;
        for slice in bytes.chunks(chunk_limit) {
            let end_offset = cursor + slice.len() as u64;
            stmt.execute(params![
                body_id.as_i64(),
                cursor as i64,
                end_offset as i64,
                slice,
            ])
            .map_err(sql)?;
            cursor = end_offset;
            chunks_written += 1;
        }
        drop(stmt);

        tx.execute(
            "UPDATE bodies SET committed_len = ?1 WHERE id = ?2",
            params![final_offset_sql, body_id.as_i64()],
        )
        .map_err(sql)?;
        tx.execute(
            "UPDATE message_revisions
             SET state = 'streaming'
             WHERE body_id = ?1 AND state = 'headers_received'",
            [body_id.as_i64()],
        )
        .map_err(sql)?;
    }

    let exchange_id: Option<i64> = tx
        .query_row(
            "SELECT exchange_id FROM message_revisions WHERE body_id = ?1 LIMIT 1",
            [body_id.as_i64()],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql)?;

    tx.commit().map_err(sql)?;

    Ok((
        BodyAppendResult {
            body_id,
            offset: start_offset,
            bytes_written: bytes_len,
            committed_len: cursor,
            chunks_written,
        },
        exchange_id.map(ExchangeId::from_raw),
    ))
}

pub(crate) fn finish_message(
    conn: &mut Connection,
    path: &Path,
    revision_id: RevisionId,
    finish: &FinishMessage,
) -> Result<ExchangeId, ProjectError> {
    let sql = |err| ProjectError::sqlite(path, err);
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql)?;

    let row: Option<(i64, String, Option<i64>)> = tx
        .query_row(
            "SELECT exchange_id, state, body_id FROM message_revisions WHERE id = ?1",
            [revision_id.as_i64()],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .optional()
        .map_err(sql)?;
    let Some((exchange_raw, state_raw, body_raw)) = row else {
        return Err(ProjectError::RecordNotFound {
            kind: "message revision",
            id: revision_id.as_i64(),
        });
    };
    if MessageState::parse(&state_raw, path)?.is_terminal() {
        return Err(ProjectError::InvalidState {
            reason: "message revision is already in a terminal state",
        });
    }

    let next_state = finish.outcome.message_state();
    tx.execute(
        "UPDATE message_revisions
         SET state = ?1, error_category = ?2, terminal_reason = ?3
         WHERE id = ?4",
        params![
            next_state.as_str(),
            finish.error_category.map(ErrorCategory::as_str),
            finish.reason.as_deref(),
            revision_id.as_i64(),
        ],
    )
    .map_err(sql)?;

    if let Some(body_id) = body_raw {
        let next_body = finish.outcome.body_completeness();
        tx.execute(
            "UPDATE bodies
             SET completeness = ?1,
                 terminal_reason = COALESCE(terminal_reason, ?2)
             WHERE id = ?3 AND completeness = 'in_progress'",
            params![next_body.as_str(), finish.reason.as_deref(), body_id],
        )
        .map_err(sql)?;
    }

    tx.commit().map_err(sql)?;
    Ok(ExchangeId::from_raw(exchange_raw))
}

pub(crate) fn finish_exchange(
    conn: &mut Connection,
    path: &Path,
    exchange_id: ExchangeId,
    finish: &FinishExchange,
) -> Result<(), ProjectError> {
    let duration_ms = finish
        .duration_ms
        .map(|d| to_sql_i64(d, "duration_ms exceeds SQLite integer range"))
        .transpose()?;

    let sql = |err| ProjectError::sqlite(path, err);
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql)?;

    let current: Option<String> = tx
        .query_row(
            "SELECT state FROM exchanges WHERE id = ?1",
            [exchange_id.as_i64()],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql)?;
    let Some(current) = current else {
        return Err(ProjectError::RecordNotFound {
            kind: "exchange",
            id: exchange_id.as_i64(),
        });
    };
    if ExchangeState::parse(&current, path)?.is_terminal() {
        return Err(ProjectError::InvalidState {
            reason: "exchange is already in a terminal state",
        });
    }

    if finish.outcome == TerminalOutcome::Complete {
        let has_active_child: bool = tx
            .query_row(
                "SELECT
                    EXISTS (
                        SELECT 1 FROM message_revisions
                        WHERE exchange_id = ?1 AND state IN ('headers_received', 'streaming')
                    ) OR EXISTS (
                        SELECT 1 FROM bodies b
                        JOIN message_revisions r ON r.body_id = b.id
                        WHERE r.exchange_id = ?1 AND b.completeness = 'in_progress'
                    )",
                [exchange_id.as_i64()],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if has_active_child {
            return Err(ProjectError::InvalidState {
                reason: "cannot complete an exchange while a message or body is still active",
            });
        }
    } else {
        let body_state = finish.outcome.body_completeness();
        let msg_state = finish.outcome.message_state();
        tx.execute(
            "UPDATE bodies
             SET completeness = ?1,
                 terminal_reason = COALESCE(terminal_reason, ?2)
             WHERE completeness = 'in_progress'
               AND id IN (
                   SELECT body_id FROM message_revisions
                   WHERE exchange_id = ?3 AND body_id IS NOT NULL
               )",
            params![
                body_state.as_str(),
                finish.reason.as_deref(),
                exchange_id.as_i64(),
            ],
        )
        .map_err(sql)?;
        tx.execute(
            "UPDATE message_revisions
             SET state = ?1,
                 error_category = COALESCE(error_category, ?2),
                 terminal_reason = COALESCE(terminal_reason, ?3)
             WHERE exchange_id = ?4 AND state IN ('headers_received', 'streaming')",
            params![
                msg_state.as_str(),
                finish.error_category.map(ErrorCategory::as_str),
                finish.reason.as_deref(),
                exchange_id.as_i64(),
            ],
        )
        .map_err(sql)?;
    }

    tx.execute(
        "UPDATE exchanges
         SET state = ?1,
             ended_at_ms = ?2,
             duration_ms = ?3,
             error_category = ?4,
             terminal_reason = ?5
         WHERE id = ?6",
        params![
            finish.outcome.exchange_state().as_str(),
            finish.ended_at_ms,
            duration_ms,
            finish.error_category.map(ErrorCategory::as_str),
            finish.reason.as_deref(),
            exchange_id.as_i64(),
        ],
    )
    .map_err(sql)?;

    tx.commit().map_err(sql)?;
    Ok(())
}

// --- read operations ---------------------------------------------------------

pub(crate) fn exchange_count(conn: &Connection, path: &Path) -> Result<usize, ProjectError> {
    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM exchanges", [], |row| row.get(0))
        .map_err(|err| ProjectError::sqlite(path, err))?;
    usize::try_from(count).map_err(|_| ProjectError::Integrity {
        path: path.to_path_buf(),
        reason: format!("invalid exchange count: {count}"),
    })
}

pub(crate) fn read_connection(
    conn: &Connection,
    path: &Path,
    id: ConnectionId,
) -> Result<ConnectionRecord, ProjectError> {
    let sql = |err| ProjectError::sqlite(path, err);
    type ConnectionRow = (i64, String, String, String, i64, Option<i64>, String);
    let row: Option<ConnectionRow> = conn
        .query_row(
            "SELECT id, listener, peer, negotiated_protocol, started_at_ms, ended_at_ms, state
             FROM connections
             WHERE id = ?1",
            [id.as_i64()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .optional()
        .map_err(sql)?;
    let Some((id, listener, peer, negotiated_protocol, started_at_ms, ended_at_ms, state)) = row
    else {
        return Err(ProjectError::RecordNotFound {
            kind: "connection",
            id: id.as_i64(),
        });
    };
    Ok(ConnectionRecord {
        id: ConnectionId::from_raw(id),
        listener,
        peer,
        negotiated_protocol,
        started_at_ms,
        ended_at_ms,
        state: ConnectionState::parse(&state, path)?,
    })
}

fn parse_exchange_summary_row(
    row: &rusqlite::Row<'_>,
    path: &Path,
) -> Result<ExchangeSummary, ProjectError> {
    let sql = |err| ProjectError::sqlite(path, err);
    let id: i64 = row.get(0).map_err(sql)?;
    let seq: i64 = row.get(1).map_err(sql)?;
    let connection_id: Option<i64> = row.get(2).map_err(sql)?;
    let stream_id: Option<i64> = row.get(3).map_err(sql)?;
    let method: String = row.get(4).map_err(sql)?;
    let authority: String = row.get(5).map_err(sql)?;
    let path_col: String = row.get(6).map_err(sql)?;
    let status_code: Option<i64> = row.get(7).map_err(sql)?;
    let started_at_ms: i64 = row.get(8).map_err(sql)?;
    let ended_at_ms: Option<i64> = row.get(9).map_err(sql)?;
    let duration_ms: Option<i64> = row.get(10).map_err(sql)?;
    let state: String = row.get(11).map_err(sql)?;
    let error_category: Option<String> = row.get(12).map_err(sql)?;
    let terminal_reason: Option<String> = row.get(13).map_err(sql)?;
    let has_response: bool = row.get(14).map_err(sql)?;

    let stream_id = stream_id
        .map(|s| from_sql_u64(s, "exchanges.stream_id", path))
        .transpose()?;
    let status_code = status_code
        .map(|s| {
            u16::try_from(s).map_err(|_| ProjectError::Integrity {
                path: path.to_path_buf(),
                reason: format!("invalid exchanges.status_code: {s}"),
            })
        })
        .transpose()?;
    let duration_ms = duration_ms
        .map(|d| from_sql_u64(d, "exchanges.duration_ms", path))
        .transpose()?;
    let error_category = error_category
        .as_deref()
        .map(|raw| ErrorCategory::parse(raw, path))
        .transpose()?;

    Ok(ExchangeSummary {
        id: ExchangeId::from_raw(id),
        seq,
        connection_id: connection_id.map(ConnectionId::from_raw),
        stream_id,
        method,
        authority,
        path: path_col,
        status_code,
        started_at_ms,
        ended_at_ms,
        duration_ms,
        state: ExchangeState::parse(&state, path)?,
        error_category,
        terminal_reason,
        has_response,
    })
}

// Keep the expression identical in the query and index so SQLite can seek
// by host while retaining sequence order. Bracketed IPv6 hosts keep brackets.
const HISTORY_HOST: &str = "CASE
    WHEN substr(authority, 1, 1) = '[' AND instr(authority, ']') > 0
        THEN substr(authority, 1, instr(authority, ']'))
    WHEN instr(authority, ':') > 0 THEN substr(authority, 1, instr(authority, ':') - 1)
    ELSE authority END COLLATE NOCASE";

pub(crate) fn ensure_history_host_index(
    conn: &Connection,
    path: &Path,
) -> Result<(), ProjectError> {
    conn.execute_batch(&format!(
        "CREATE INDEX IF NOT EXISTS idx_exchanges_host_seq
         ON exchanges ({HISTORY_HOST}, seq DESC)"
    ))
    .map_err(|err| ProjectError::sqlite(path, err))
}

#[cfg(test)]
pub(crate) fn list_exchanges_query(order: ListOrder, with_cursor: bool) -> String {
    history_query(order, with_cursor, &HistoryFilter::default(), false)
}

pub(crate) fn history_query(
    order: ListOrder,
    with_cursor: bool,
    filter: &HistoryFilter,
    bounded_status: bool,
) -> String {
    const COLUMNS: &str = "SELECT
             e.id, e.seq, e.connection_id, e.stream_id, e.method, e.authority, e.path,
             e.status_code, e.started_at_ms, e.ended_at_ms, e.duration_ms,
             e.state, e.error_category, e.terminal_reason,
             EXISTS (
                 SELECT 1 FROM message_revisions r
                 WHERE r.exchange_id = e.id AND r.direction = 'response' AND r.source_revision_id IS NULL
             ) AS has_response
         FROM exchanges e";
    let (direction, comparison) = match order {
        ListOrder::Ascending => ("ASC", ">"),
        ListOrder::Descending => ("DESC", "<"),
    };
    let mut predicates = Vec::new();
    let mut bind = |left: &str| {
        let position = predicates.len() + 2;
        predicates.push(format!("{left} ?{position}"));
    };
    if with_cursor {
        bind(&format!("e.seq {comparison}"));
    }
    if filter.method.is_some() {
        bind("e.method =");
    }
    if filter.host.is_some() {
        bind(&format!("({HISTORY_HOST}) ="));
    }
    if filter.status.is_some() {
        bind("e.status_code =");
    }
    if bounded_status {
        bind(
            "EXISTS (SELECT 1 FROM message_revisions original
            WHERE original.exchange_id = e.id AND original.direction = 'response'
                AND original.source_revision_id IS NULL AND original.id <=",
        );
        predicates.last_mut().unwrap().push(')');
    }
    if filter.impossible {
        predicates.push("0".into());
    }
    let condition = if predicates.is_empty() {
        String::new()
    } else {
        format!(" WHERE {}", predicates.join(" AND "))
    };
    format!("{COLUMNS}{condition} ORDER BY e.seq {direction} LIMIT ?1")
}

#[derive(Clone, Copy, Default)]
pub(crate) struct HistoryBounds {
    pub seq: Option<i64>,
    pub response: Option<i64>,
}

pub(crate) fn list_exchanges(
    conn: &Connection,
    path: &Path,
    order: ListOrder,
    limit: Option<usize>,
    bounds: HistoryBounds,
    filter: &HistoryFilter,
    counters: &ReadCounters,
) -> Result<Vec<ExchangeSummary>, ProjectError> {
    let sql = |err| ProjectError::sqlite(path, err);
    bump(&counters.summary_queries, 1);
    let snapshot = ReadSnapshot::begin(conn, path)?;
    let limit_sql = match limit {
        Some(n) => i64::try_from(n).unwrap_or(i64::MAX),
        None => -1,
    };
    use rusqlite::ToSql;
    let mut values: Vec<&dyn ToSql> = vec![&limit_sql];
    if let Some(ref cursor) = bounds.seq {
        values.push(cursor);
    }
    if let Some(ref method) = filter.method {
        values.push(method);
    }
    if let Some(ref host) = filter.host {
        values.push(host);
    }
    if let Some(ref status) = filter.status {
        values.push(status);
    }
    if let Some(ref response) = bounds.response {
        values.push(response);
    }
    let query = history_query(
        order,
        bounds.seq.is_some(),
        filter,
        bounds.response.is_some(),
    );
    let mut stmt = conn.prepare(&query).map_err(sql)?;
    let mut rows = stmt
        .query(rusqlite::params_from_iter(values))
        .map_err(sql)?;
    let mut summaries = Vec::new();
    while let Some(row) = rows.next().map_err(sql)? {
        summaries.push(parse_exchange_summary_row(row, path)?);
    }
    drop(rows);
    drop(stmt);
    snapshot.finish(path)?;
    bump(&counters.summary_rows, summaries.len() as u64);
    Ok(summaries)
}

/// Revision IDs are assigned in the same write transaction as response status.
pub(crate) fn response_watermark(conn: &Connection, path: &Path) -> Result<i64, ProjectError> {
    conn.query_row(
        "SELECT coalesce(max(id), 0) FROM message_revisions",
        [],
        |row| row.get(0),
    )
    .map_err(|err| ProjectError::sqlite(path, err))
}

/// Finds a newly eligible status match older than the part of history already
/// presented. The revision range bounds the scan to changes since the last poll.
pub(crate) fn has_late_status_match(
    conn: &Connection,
    path: &Path,
    filter: &HistoryFilter,
    after_revision: i64,
    through_revision: i64,
    through_seq: i64,
) -> Result<bool, ProjectError> {
    if filter.impossible || after_revision >= through_revision {
        return Ok(false);
    }
    let query = format!(
        "SELECT EXISTS (
            SELECT 1 FROM message_revisions r CROSS JOIN exchanges e ON e.id = r.exchange_id
            WHERE r.id > ?1 AND r.id <= ?2 AND r.direction = 'response'
              AND r.source_revision_id IS NULL AND e.seq <= ?3
              AND r.status_code = ?4 AND (?5 IS NULL OR e.method = ?5)
              AND (?6 IS NULL OR ({HISTORY_HOST}) = ?6)
         )"
    );
    conn.query_row(
        &query,
        params![
            after_revision,
            through_revision,
            through_seq,
            filter.status,
            filter.method,
            filter.host
        ],
        |row| row.get(0),
    )
    .map_err(|err| ProjectError::sqlite(path, err))
}

/// Reads exchange summary rows for specific exchange IDs without touching
/// headers or body chunks. Used to refresh live mutable summaries (for example
/// status code and terminal state) while keeping body reads zero.
pub(crate) fn read_exchange_summaries(
    conn: &Connection,
    path: &Path,
    ids: &[ExchangeId],
    counters: &ReadCounters,
) -> Result<Vec<ExchangeSummary>, ProjectError> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let sql = |err| ProjectError::sqlite(path, err);
    bump(&counters.summary_queries, 1);
    let snapshot = ReadSnapshot::begin(conn, path)?;
    let mut stmt = conn
        .prepare(
            "SELECT
                 e.id, e.seq, e.connection_id, e.stream_id, e.method, e.authority, e.path,
                 e.status_code, e.started_at_ms, e.ended_at_ms, e.duration_ms,
                 e.state, e.error_category, e.terminal_reason,
                 EXISTS (
                     SELECT 1 FROM message_revisions r
                     WHERE r.exchange_id = e.id AND r.direction = 'response' AND r.source_revision_id IS NULL
                 ) AS has_response
             FROM exchanges e
             WHERE e.id = ?1",
        )
        .map_err(sql)?;
    let mut summaries = Vec::with_capacity(ids.len());
    for id in ids {
        if let Some(summary) = stmt
            .query_row([id.as_i64()], |row| {
                Ok(parse_exchange_summary_row(row, path))
            })
            .optional()
            .map_err(sql)?
            .transpose()?
        {
            summaries.push(summary);
        }
    }
    drop(stmt);
    snapshot.finish(path)?;
    bump(&counters.summary_rows, summaries.len() as u64);
    Ok(summaries)
}

fn read_body_meta_inner(
    conn: &Connection,
    path: &Path,
    body_id: BodyId,
) -> Result<BodyMeta, ProjectError> {
    let sql = |err| ProjectError::sqlite(path, err);
    type BodyMetaRow = (i64, String, i64, Option<i64>, String, Option<String>, i64);
    let row: Option<BodyMetaRow> = conn
        .query_row(
            "SELECT id, capture_layer, committed_len, expected_len, completeness, terminal_reason, chunk_limit
             FROM bodies
             WHERE id = ?1",
            [body_id.as_i64()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                ))
            },
        )
        .optional()
        .map_err(sql)?;
    let Some((id, layer, committed, expected, completeness, terminal_reason, chunk_limit)) = row
    else {
        return Err(ProjectError::RecordNotFound {
            kind: "body",
            id: body_id.as_i64(),
        });
    };
    let committed_len = from_sql_u64(committed, "bodies.committed_len", path)?;
    let expected_len = expected
        .map(|n| from_sql_u64(n, "bodies.expected_len", path))
        .transpose()?;
    let chunk_limit = usize::try_from(chunk_limit).map_err(|_| ProjectError::Integrity {
        path: path.to_path_buf(),
        reason: format!("invalid bodies.chunk_limit: {chunk_limit}"),
    })?;
    Ok(BodyMeta {
        id: BodyId::from_raw(id),
        capture_layer: BodyCaptureLayer::parse(&layer, path)?,
        committed_len,
        expected_len,
        completeness: BodyCompleteness::parse(&completeness, path)?,
        terminal_reason,
        chunk_limit,
    })
}

pub(crate) fn read_body_meta(
    conn: &Connection,
    path: &Path,
    body_id: BodyId,
) -> Result<BodyMeta, ProjectError> {
    let snapshot = ReadSnapshot::begin(conn, path)?;
    let meta = read_body_meta_inner(conn, path, body_id)?;
    snapshot.finish(path)?;
    Ok(meta)
}

pub(crate) fn list_body_chunks(
    conn: &Connection,
    path: &Path,
    body_id: BodyId,
) -> Result<Vec<BodyChunkMeta>, ProjectError> {
    let sql = |err| ProjectError::sqlite(path, err);
    let snapshot = ReadSnapshot::begin(conn, path)?;
    let _ = read_body_meta_inner(conn, path, body_id)?;
    let mut stmt = conn
        .prepare(
            "SELECT offset, end_offset - offset
             FROM body_chunks
             WHERE body_id = ?1
             ORDER BY offset ASC",
        )
        .map_err(sql)?;
    let mut rows = stmt.query([body_id.as_i64()]).map_err(sql)?;
    let mut chunks = Vec::new();
    while let Some(row) = rows.next().map_err(sql)? {
        let offset_raw: i64 = row.get(0).map_err(sql)?;
        let len_raw: i64 = row.get(1).map_err(sql)?;
        let offset = from_sql_u64(offset_raw, "body_chunks.offset", path)?;
        let len = usize::try_from(len_raw).map_err(|_| ProjectError::Integrity {
            path: path.to_path_buf(),
            reason: format!("invalid chunk length: {len_raw}"),
        })?;
        chunks.push(BodyChunkMeta { offset, len });
    }
    drop(rows);
    drop(stmt);
    snapshot.finish(path)?;
    Ok(chunks)
}

fn read_headers_inner(
    conn: &Connection,
    path: &Path,
    revision_id: RevisionId,
) -> Result<Vec<HeaderField>, ProjectError> {
    let sql = |err| ProjectError::sqlite(path, err);
    let mut stmt = conn
        .prepare(
            "SELECT name, value
             FROM message_headers
             WHERE revision_id = ?1
             ORDER BY position ASC",
        )
        .map_err(sql)?;
    let mut rows = stmt.query([revision_id.as_i64()]).map_err(sql)?;
    let mut headers = Vec::new();
    while let Some(row) = rows.next().map_err(sql)? {
        let name: String = row.get(0).map_err(sql)?;
        let value: Vec<u8> = row.get(1).map_err(sql)?;
        headers.push(HeaderField { name, value });
    }
    Ok(headers)
}

fn read_original_revision_inner(
    conn: &Connection,
    path: &Path,
    exchange_id: ExchangeId,
    direction: MessageDirection,
) -> Result<Option<MessageRevision>, ProjectError> {
    let sql = |err| ProjectError::sqlite(path, err);
    type RevisionRow = (
        i64,
        i64,
        String,
        Option<i64>,
        String,
        Option<i64>,
        Option<String>,
        String,
        Option<i64>,
        String,
        Option<String>,
        Option<String>,
        i64,
    );
    let row: Option<RevisionRow> = conn
        .query_row(
            "SELECT
                 id, exchange_id, direction, source_revision_id, protocol_version,
                 status_code, reason_phrase, fidelity, body_id,
                 state, error_category, terminal_reason, recorded_at_ms
             FROM message_revisions
             WHERE exchange_id = ?1 AND direction = ?2 AND source_revision_id IS NULL",
            params![exchange_id.as_i64(), direction.as_str()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                    row.get(6)?,
                    row.get(7)?,
                    row.get(8)?,
                    row.get(9)?,
                    row.get(10)?,
                    row.get(11)?,
                    row.get(12)?,
                ))
            },
        )
        .optional()
        .map_err(sql)?;
    let Some((
        id,
        ex_id,
        dir,
        source_rev,
        protocol_version,
        status_code,
        reason_phrase,
        fidelity,
        body_id,
        state,
        error_category,
        terminal_reason,
        recorded_at_ms,
    )) = row
    else {
        return Ok(None);
    };

    let revision_id = RevisionId::from_raw(id);
    let headers = read_headers_inner(conn, path, revision_id)?;
    let body = body_id
        .map(|bid| read_body_meta_inner(conn, path, BodyId::from_raw(bid)))
        .transpose()?;
    let status_code = status_code
        .map(|s| {
            u16::try_from(s).map_err(|_| ProjectError::Integrity {
                path: path.to_path_buf(),
                reason: format!("invalid message_revisions.status_code: {s}"),
            })
        })
        .transpose()?;
    let error_category = error_category
        .as_deref()
        .map(|raw| ErrorCategory::parse(raw, path))
        .transpose()?;

    Ok(Some(MessageRevision {
        id: revision_id,
        exchange_id: ExchangeId::from_raw(ex_id),
        direction: MessageDirection::parse(&dir, path)?,
        source_revision_id: source_rev.map(RevisionId::from_raw),
        protocol_version,
        status_code,
        reason_phrase,
        fidelity: HeaderFidelity::parse(&fidelity, path)?,
        headers,
        body,
        state: MessageState::parse(&state, path)?,
        error_category,
        terminal_reason,
        recorded_at_ms,
    }))
}

pub(crate) fn read_exchange(
    conn: &Connection,
    path: &Path,
    exchange_id: ExchangeId,
    counters: &ReadCounters,
) -> Result<ExchangeDetail, ProjectError> {
    let sql = |err| ProjectError::sqlite(path, err);
    bump(&counters.detail_reads, 1);
    let snapshot = ReadSnapshot::begin(conn, path)?;

    let summary = {
        let mut stmt = conn
            .prepare(
                "SELECT
                     e.id, e.seq, e.connection_id, e.stream_id, e.method, e.authority, e.path,
                     e.status_code, e.started_at_ms, e.ended_at_ms, e.duration_ms,
                     e.state, e.error_category, e.terminal_reason,
                     EXISTS (
                         SELECT 1 FROM message_revisions r
                         WHERE r.exchange_id = e.id AND r.direction = 'response' AND r.source_revision_id IS NULL
                     ) AS has_response
                 FROM exchanges e
                 WHERE e.id = ?1",
            )
            .map_err(sql)?;
        let mut rows = stmt.query([exchange_id.as_i64()]).map_err(sql)?;
        match rows.next().map_err(sql)? {
            Some(row) => parse_exchange_summary_row(row, path)?,
            None => {
                return Err(ProjectError::RecordNotFound {
                    kind: "exchange",
                    id: exchange_id.as_i64(),
                });
            }
        }
    };

    let request = read_original_revision_inner(conn, path, exchange_id, MessageDirection::Request)?
        .ok_or_else(|| ProjectError::Integrity {
            path: path.to_path_buf(),
            reason: format!("exchange {} is missing its request revision", exchange_id),
        })?;
    let response =
        read_original_revision_inner(conn, path, exchange_id, MessageDirection::Response)?;

    snapshot.finish(path)?;
    Ok(ExchangeDetail {
        summary,
        request,
        response,
    })
}

pub(crate) fn read_body_range(
    conn: &Connection,
    path: &Path,
    body_id: BodyId,
    offset: u64,
    len: usize,
    counters: &ReadCounters,
) -> Result<BodyRange, ProjectError> {
    let sql = |err| ProjectError::sqlite(path, err);
    bump(&counters.body_range_reads, 1);
    let snapshot = ReadSnapshot::begin(conn, path)?;
    let meta = read_body_meta_inner(conn, path, body_id)?;

    let requested_end = offset.saturating_add(len as u64);
    let read_end = requested_end.min(meta.committed_len);

    if offset >= read_end {
        snapshot.finish(path)?;
        return Ok(BodyRange {
            body_id: meta.id,
            requested_offset: offset,
            requested_len: len,
            bytes: Vec::new(),
            committed_len: meta.committed_len,
            expected_len: meta.expected_len,
            completeness: meta.completeness,
            terminal_reason: meta.terminal_reason,
            capture_layer: meta.capture_layer,
        });
    }

    let offset_sql = to_sql_i64(offset, "body range offset exceeds SQLite integer range")?;
    let read_end_sql = to_sql_i64(read_end, "body range end exceeds SQLite integer range")?;

    let first_chunk_offset: Option<i64> = conn
        .query_row(
            "SELECT offset FROM body_chunks
             WHERE body_id = ?1 AND offset <= ?2
             ORDER BY offset DESC
             LIMIT 1",
            params![body_id.as_i64(), offset_sql],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql)?;
    let Some(first_chunk_offset) = first_chunk_offset else {
        return Err(ProjectError::Integrity {
            path: path.to_path_buf(),
            reason: format!("body {} has no chunk covering offset {offset}", body_id),
        });
    };

    let mut stmt = conn
        .prepare(
            "SELECT offset, end_offset, data
             FROM body_chunks
             WHERE body_id = ?1 AND offset >= ?2 AND offset < ?3
             ORDER BY offset ASC",
        )
        .map_err(sql)?;
    let mut rows = stmt
        .query(params![body_id.as_i64(), first_chunk_offset, read_end_sql])
        .map_err(sql)?;

    let mut bytes = Vec::with_capacity((read_end - offset) as usize);
    let mut expected_cursor = offset;
    while let Some(row) = rows.next().map_err(sql)? {
        let chunk_start = from_sql_u64(row.get(0).map_err(sql)?, "body_chunks.offset", path)?;
        let chunk_end = from_sql_u64(row.get(1).map_err(sql)?, "body_chunks.end_offset", path)?;
        let data: Vec<u8> = row.get(2).map_err(sql)?;
        bump(&counters.body_chunk_rows, 1);

        if chunk_end <= chunk_start || data.len() as u64 != chunk_end - chunk_start {
            return Err(ProjectError::Integrity {
                path: path.to_path_buf(),
                reason: format!(
                    "body {} chunk [{chunk_start}, {chunk_end}) length mismatch (data={})",
                    body_id,
                    data.len()
                ),
            });
        }
        if chunk_start > expected_cursor || chunk_end <= expected_cursor {
            return Err(ProjectError::Integrity {
                path: path.to_path_buf(),
                reason: format!(
                    "body {} chunk [{chunk_start}, {chunk_end}) is not contiguous at offset {expected_cursor}",
                    body_id
                ),
            });
        }

        let take_end = read_end.min(chunk_end);
        let slice_start = (expected_cursor - chunk_start) as usize;
        let slice_end = (take_end - chunk_start) as usize;
        bytes.extend_from_slice(&data[slice_start..slice_end]);
        expected_cursor = take_end;
        if expected_cursor == read_end {
            break;
        }
    }
    drop(rows);
    drop(stmt);

    if expected_cursor != read_end {
        return Err(ProjectError::Integrity {
            path: path.to_path_buf(),
            reason: format!(
                "body {} chunks ended at {expected_cursor} before committed range end {read_end}",
                body_id
            ),
        });
    }

    snapshot.finish(path)?;
    bump(&counters.body_bytes, bytes.len() as u64);
    Ok(BodyRange {
        body_id: meta.id,
        requested_offset: offset,
        requested_len: len,
        bytes,
        committed_len: meta.committed_len,
        expected_len: meta.expected_len,
        completeness: meta.completeness,
        terminal_reason: meta.terminal_reason,
        capture_layer: meta.capture_layer,
    })
}
