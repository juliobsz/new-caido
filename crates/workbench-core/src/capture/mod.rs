//! Explicit loopback HTTP/1.1 capture listener (M2.1, `docs/specs/capture.md`)
//! with opaque HTTPS `CONNECT` pass-through (M3.2, see `tunnel`).
//!
//! A capture session belongs to one open project. Network I/O runs on a
//! dedicated Tokio runtime with `hyper` HTTP/1.1 server/client handling, while
//! SQLite commits run off the async runtime on a dedicated blocking writer
//! thread with bounded message-count and byte budgets.
//!
//! Stop closes admission immediately by dropping the listening socket, gives
//! active streams a bounded drain period, cancels any remaining tasks, flushes
//! every queued write through the writer thread, and returns ownership of the
//! [`Project`] handle before acknowledging.
//!
//! When a session ends for any reason (Stop, project close or switch, app
//! shutdown, or a storage failure) the writer finalizes every record that is
//! still active with one truthful terminal cause, keeping committed bytes.
//! A storage write failure or a sustained writer stall fails the session:
//! admission stops at once, active streams are cancelled, and the failure is
//! held in memory so it stays visible even if the database cannot record it.

mod client;
#[cfg(any(test, feature = "test-faults"))]
mod faults;
mod http1;
mod inspect;
mod intercept;
pub(crate) mod listener;
#[cfg(test)]
mod tests;
mod tunnel;
mod upstream_tls;
pub(crate) mod writer;

use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use tokio::sync::watch;

use crate::engine::{Engine, EngineHandle, EngineShutdown, ListenerInfo, ListenerSpec};
use crate::project::ProjectId;

pub use crate::engine::events::CaptureEvent;
#[cfg(any(test, feature = "test-faults"))]
pub use faults::StorageFaults;
pub(crate) use http1::{copy_end_to_end_headers, now_ms, set_upgrade, websocket_upgrade};
pub use inspect::{InspectionConfigError, InspectionTarget, MAX_UPSTREAM_ROOTS_FILE_BYTES};
pub use intercept::INSPECTED_PROTOCOL;
pub(crate) use tunnel::CONNECT_METHOD;
pub use upstream_tls::{
    UPSTREAM_TLS_HANDSHAKE_TIMEOUT, UpstreamRoots, UpstreamRootsError, UpstreamTlsConnector,
    UpstreamTlsError, UpstreamTrustCategory,
};
pub(crate) use upstream_tls::{classify_rustls_error, classify_tls_io_error};

use crate::project::RecoveryReport;

/// Default loopback listen address offered by the desktop workbench.
pub const DEFAULT_LISTEN_ADDR: &str = "127.0.0.1:8080";
/// Default upper bound on queued commands awaiting the blocking SQLite writer.
pub const DEFAULT_MAX_QUEUED_MESSAGES: usize = 256;
/// Default upper bound on queued body bytes awaiting the blocking SQLite writer.
pub const DEFAULT_MAX_QUEUED_BYTES: usize = 4 * 1024 * 1024;
/// Default bounded drain period on listener stop before remaining tasks are cancelled.
pub const DEFAULT_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
/// Default period without writer progress after which capture storage counts
/// as stalled and the session fails.
pub const DEFAULT_STORAGE_STALL_TIMEOUT: Duration = Duration::from_secs(10);

/// Configuration for starting one explicit loopback HTTP/1.1 listener.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureConfig {
    pub bind_addr: SocketAddr,
    pub max_queued_messages: usize,
    pub max_queued_bytes: usize,
    pub drain_timeout: Duration,
    /// Period without any writer progress after which a capture task waiting
    /// for queue capacity fails the session as a storage stall.
    pub storage_stall_timeout: Duration,
    /// Explicit host → local origin overrides for interception, each with
    /// its own upstream roots. Every other `CONNECT` host is intercepted with
    /// the engine's settings (or passed through when listed or when the
    /// project has no usable CA).
    pub inspect: Vec<InspectionTarget>,
    /// Allow a bind address that is not loopback.
    pub allow_remote: bool,
    /// Serve non-proxy-aware clients (plain HTTP by `Host`, TLS by SNI).
    pub invisible: bool,
    /// Upstream port for invisible TLS clients (routed by SNI).
    pub invisible_tls_port: u16,
    /// Injected storage faults (tests only).
    #[cfg(any(test, feature = "test-faults"))]
    pub faults: Option<StorageFaults>,
}

impl Default for CaptureConfig {
    fn default() -> Self {
        Self::loopback(8080)
    }
}

impl CaptureConfig {
    /// Creates a loopback HTTP/1.1 listener config bound to `127.0.0.1:<port>`.
    /// Pass `0` to ask the OS for an ephemeral loopback port.
    pub const fn loopback(port: u16) -> Self {
        Self {
            bind_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port),
            max_queued_messages: DEFAULT_MAX_QUEUED_MESSAGES,
            max_queued_bytes: DEFAULT_MAX_QUEUED_BYTES,
            drain_timeout: DEFAULT_DRAIN_TIMEOUT,
            storage_stall_timeout: DEFAULT_STORAGE_STALL_TIMEOUT,
            inspect: Vec::new(),
            allow_remote: false,
            invisible: false,
            invisible_tls_port: 443,
            #[cfg(any(test, feature = "test-faults"))]
            faults: None,
        }
    }

    /// Runtime config for a persisted listener spec.
    pub fn from_spec(spec: &ListenerSpec) -> Self {
        Self {
            bind_addr: spec.bind,
            allow_remote: spec.allow_remote,
            invisible: spec.invisible,
            invisible_tls_port: spec.invisible_tls_port,
            ..Self::default()
        }
    }

    /// Creates a config for an explicit socket address after verifying it is
    /// loopback (`127.0.0.0/8` or `::1`).
    pub fn from_loopback_addr(addr: SocketAddr) -> Result<Self, CaptureError> {
        if !addr.ip().is_loopback() {
            return Err(CaptureError::NonLoopbackAddress { addr });
        }
        Ok(Self {
            bind_addr: addr,
            ..Self::default()
        })
    }

    /// Parses a user-entered loopback address (`127.0.0.1:8080`, `[::1]:8080`,
    /// or `localhost:8080`) and rejects non-loopback targets with an actionable
    /// error.
    pub fn parse_loopback(input: &str) -> Result<Self, CaptureError> {
        let trimmed = input.trim();
        if trimmed.is_empty() {
            return Err(CaptureError::InvalidAddress {
                input: input.to_string(),
                reason: "enter a loopback address such as 127.0.0.1:8080".to_string(),
            });
        }
        let addr: SocketAddr = if let Some(port_str) = trimmed
            .strip_prefix("localhost:")
            .or_else(|| trimmed.strip_prefix("LOCALHOST:"))
            .or_else(|| {
                trimmed.len().checked_sub("localhost:".len()).and_then(|_| {
                    trimmed
                        .get(.."localhost:".len())
                        .filter(|p| p.eq_ignore_ascii_case("localhost:"))
                        .map(|_| &trimmed["localhost:".len()..])
                })
            }) {
            let port: u16 = port_str.parse().map_err(|_| CaptureError::InvalidAddress {
                input: trimmed.to_string(),
                reason: "port must be a number between 0 and 65535".to_string(),
            })?;
            SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
        } else {
            trimmed.parse().map_err(|_| CaptureError::InvalidAddress {
                input: trimmed.to_string(),
                reason: "use host:port such as 127.0.0.1:8080 or [::1]:8080".to_string(),
            })?
        };
        Self::from_loopback_addr(addr)
    }

    pub fn validate(&self) -> Result<(), CaptureError> {
        if !self.bind_addr.ip().is_loopback() && !self.allow_remote {
            return Err(CaptureError::NonLoopbackAddress {
                addr: self.bind_addr,
            });
        }
        inspect::validate_selection(&self.inspect).map_err(CaptureError::Inspection)?;
        if let Some(target) = self
            .inspect
            .iter()
            .find(|t| self.bind_addr.port() != 0 && t.upstream_addr() == self.bind_addr)
        {
            return Err(CaptureError::Inspection(
                InspectionConfigError::InvalidUpstream {
                    input: target.upstream_addr().to_string(),
                    reason: "the upstream origin cannot be the capture listener itself".to_string(),
                },
            ));
        }
        Ok(())
    }
}

/// Identity and bound socket address of a running capture session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureSessionInfo {
    pub session_id: u64,
    pub project_id: ProjectId,
    pub bind_addr: SocketAddr,
    /// `host:port` of each HTTPS host selected for inspection, in selection
    /// order. Empty when every tunnel passes through opaquely.
    pub inspected_hosts: Vec<String>,
}

/// Why a capture session is ending; recorded on every exchange it cuts off.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum StopCause {
    /// The user stopped the listener while the project stays open.
    #[default]
    Stop,
    /// The project was closed or switched.
    ProjectClosed,
    /// The workbench shut down without an orderly stop.
    Shutdown,
}

impl StopCause {
    /// Terminal reason stored on records this stop cut off.
    pub const fn reason(self) -> &'static str {
        match self {
            Self::Stop => "capture stopped while the exchange was streaming",
            Self::ProjectClosed => "project closed while the exchange was streaming",
            Self::Shutdown => "workbench shut down while the exchange was streaming",
        }
    }
}

/// Summary reported after a capture listener stops and flushes persistence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureStopReport {
    pub session_id: u64,
    pub bind_addr: SocketAddr,
    pub cause: StopCause,
    /// Whether every stream finished within the drain period.
    pub drained_cleanly: bool,
    /// Connections still open when the drain period expired, then cancelled.
    pub cancelled_connections: usize,
    pub drain_timeout: Duration,
    /// First fatal storage error, plus any failure to record the final state
    /// of unfinished exchanges. Held in memory: it does not depend on SQLite.
    pub write_error: Option<String>,
    /// Records still active at the end of the session that the writer
    /// finalized as interrupted (or failed after a storage error).
    pub finalized: RecoveryReport,
    /// Highest number of body bytes queued for the writer at once.
    pub peak_queued_bytes: usize,
}

impl CaptureStopReport {
    /// Whether the session ended without a storage error or forced cancellation.
    pub const fn is_clean(&self) -> bool {
        self.drained_cleanly && self.write_error.is_none()
    }

    /// User-visible explanation of an unclean stop, or `None` after a clean one.
    pub fn notice(&self) -> Option<String> {
        if let Some(err) = &self.write_error {
            return Some(format!(
                "Listener stopped after a storage failure. {err} Unfinished exchanges finalized at stop: {}.",
                self.finalized.exchanges_interrupted
            ));
        }
        if !self.drained_cleanly {
            return Some(format!(
                "Listener stopped without a clean drain: {} connection(s) were still streaming after {} ms and were cancelled; {} unfinished exchange(s) marked interrupted.",
                self.cancelled_connections,
                self.drain_timeout.as_millis(),
                self.finalized.exchanges_interrupted
            ));
        }
        None
    }
}

/// Typed errors for capture listener lifecycle and configuration.
#[derive(Debug)]
pub enum CaptureError {
    NoOpenProject,
    ProjectActionInProgress {
        running: String,
    },
    AlreadyRunning {
        bind_addr: SocketAddr,
    },
    TransitionInProgress {
        state: &'static str,
    },
    InvalidAddress {
        input: String,
        reason: String,
    },
    NonLoopbackAddress {
        addr: SocketAddr,
    },
    BindFailed {
        addr: SocketAddr,
        kind: io::ErrorKind,
        source: io::Error,
    },
    RuntimeInit {
        source: io::Error,
    },
    /// The HTTPS inspection selection is invalid.
    Inspection(InspectionConfigError),
    /// Inspection was selected but the project CA cannot issue certificates.
    InspectionCaUnavailable {
        reason: String,
    },
}

impl fmt::Display for CaptureError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoOpenProject => {
                write!(f, "Open or create a project before starting the listener.")
            }
            Self::ProjectActionInProgress { running } => write!(
                f,
                "Cannot change listener state while a project action is running ({running})."
            ),
            Self::AlreadyRunning { bind_addr } => write!(
                f,
                "The capture listener is already listening on http://{bind_addr}."
            ),
            Self::TransitionInProgress { state } => write!(
                f,
                "The capture listener is already {state}. Wait for it to finish."
            ),
            Self::InvalidAddress { input, reason } => {
                if input.trim().is_empty() {
                    write!(f, "Invalid listener address: {reason}.")
                } else {
                    write!(f, "Invalid listener address '{input}': {reason}.")
                }
            }
            Self::NonLoopbackAddress { addr } => write!(
                f,
                "Cannot bind {addr}: binding a non-loopback address exposes the proxy to other machines; enable remote access for this listener or use 127.0.0.1:8080 or [::1]:8080."
            ),
            Self::BindFailed { addr, kind, source } => match kind {
                io::ErrorKind::AddrInUse => write!(
                    f,
                    "Could not bind {addr}: port is already in use. Stop the other process or choose a different loopback port."
                ),
                io::ErrorKind::PermissionDenied => write!(
                    f,
                    "Could not bind {addr}: permission denied. Choose an unprivileged loopback port (for example 1024–65535)."
                ),
                io::ErrorKind::AddrNotAvailable => write!(
                    f,
                    "Could not bind {addr}: address is not available on this host. Use 127.0.0.1:<port> or [::1]:<port>."
                ),
                _ => write!(f, "Could not bind {addr}: {source}."),
            },
            Self::RuntimeInit { source } => {
                write!(f, "Could not start the capture runtime: {source}.")
            }
            Self::Inspection(err) => write!(f, "{err}"),
            Self::InspectionCaUnavailable { reason } => write!(
                f,
                "Cannot intercept the selected HTTPS host: {reason}. Clear the selection to pass all HTTPS through opaquely."
            ),
        }
    }
}

impl std::error::Error for CaptureError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::BindFailed { source, .. } | Self::RuntimeInit { source } => Some(source),
            _ => None,
        }
    }
}

/// Coalescing async wake handle signaled whenever the engine queues an
/// event for the core (committed exchange changes, listener transitions,
/// storage failures).
///
/// Executor-agnostic: can be awaited on GPUI's foreground executor or any async
/// runtime without pulling `tokio` into UI crates.
#[derive(Debug)]
pub struct CaptureWake {
    pub(crate) rx: watch::Receiver<u64>,
}

impl CaptureWake {
    /// Waits until new events have been queued. Returns `false` once the
    /// engine has stopped and no more events will arrive.
    pub async fn changed(&mut self) -> bool {
        self.rx.changed().await.is_ok()
    }
}

/// Blocking work of starting a capture listener, detached from
/// [`WorkbenchCore`](crate::WorkbenchCore) so UI shells can run it off the UI
/// thread.
#[derive(Debug)]
#[must_use = "run the job and pass its outcome to `finish_start_capture`"]
pub struct CaptureStartJob {
    pub(crate) engine: EngineHandle,
    pub(crate) config: CaptureConfig,
}

impl CaptureStartJob {
    pub fn run(self) -> CaptureStartOutcome {
        CaptureStartOutcome {
            project_id: self.engine.project_id().clone(),
            result: self.engine.start_listener_blocking(self.config),
        }
    }
}

/// Result of [`CaptureStartJob::run`], applied by
/// [`WorkbenchCore::finish_start_capture`](crate::WorkbenchCore::finish_start_capture).
#[derive(Debug)]
pub struct CaptureStartOutcome {
    pub(crate) project_id: ProjectId,
    pub(crate) result: Result<ListenerInfo, CaptureError>,
}

/// Blocking work of stopping a capture listener and finalizing its records,
/// detached from [`WorkbenchCore`](crate::WorkbenchCore) so UI shells can run
/// it off the UI thread.
#[derive(Debug)]
#[must_use = "run the job and pass its outcome to `finish_stop_capture`"]
pub struct CaptureStopJob {
    pub(crate) engine: EngineHandle,
    pub(crate) listener_id: u64,
    pub(crate) bind_addr: SocketAddr,
    /// After a storage failure the whole engine is retired with the listener
    /// so the next start begins with a fresh writer.
    pub(crate) retire: Option<Engine>,
}

impl CaptureStopJob {
    pub fn run(self) -> CaptureStopOutcome {
        let report = self
            .engine
            .stop_listener_blocking(self.listener_id, StopCause::Stop)
            .unwrap_or_else(|| CaptureStopReport {
                session_id: self.listener_id,
                bind_addr: self.bind_addr,
                cause: StopCause::Stop,
                drained_cleanly: true,
                cancelled_connections: 0,
                drain_timeout: Duration::ZERO,
                write_error: self.engine.core.health.first_error(),
                finalized: RecoveryReport::default(),
                peak_queued_bytes: 0,
            });
        let retired = self.retire.map(|engine| engine.shutdown(StopCause::Stop));
        CaptureStopOutcome { report, retired }
    }
}

/// Result of [`CaptureStopJob::run`], applied by
/// [`WorkbenchCore::finish_stop_capture`](crate::WorkbenchCore::finish_stop_capture).
#[derive(Debug)]
pub struct CaptureStopOutcome {
    pub(crate) report: CaptureStopReport,
    pub(crate) retired: Option<EngineShutdown>,
}
