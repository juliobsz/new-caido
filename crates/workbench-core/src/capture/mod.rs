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
#[cfg(test)]
mod tests;
mod tunnel;
mod upstream_tls;
mod writer;

use std::fmt;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::runtime::{Builder as RuntimeBuilder, Runtime};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;

use crate::project::{Project, ProjectId};
use crate::trust::{CredentialStore, TrustStatus, evaluate_trust_status};

#[cfg(any(test, feature = "test-faults"))]
pub use faults::StorageFaults;
pub use inspect::{InspectionConfigError, InspectionTarget, MAX_UPSTREAM_ROOTS_FILE_BYTES};
pub use intercept::INSPECTED_PROTOCOL;
pub(crate) use tunnel::CONNECT_METHOD;
pub use upstream_tls::{
    UPSTREAM_TLS_HANDSHAKE_TIMEOUT, UpstreamRoots, UpstreamRootsError, UpstreamTlsConnector,
    UpstreamTlsError, UpstreamTrustCategory,
};
pub use writer::CaptureEvent;
use writer::{CaptureEventBus, SessionHealth, WriterSettings, WriterThread};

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
/// Default capacity of the bounded session-to-core event queue.
const EVENT_BUS_CAPACITY: usize = 256;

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
    /// HTTPS hosts explicitly selected for inspection. Every other `CONNECT`
    /// tunnel passes through opaquely. Empty by default.
    pub inspect: Vec<InspectionTarget>,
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
            #[cfg(any(test, feature = "test-faults"))]
            faults: None,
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
        if !self.bind_addr.ip().is_loopback() {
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
                "Cannot bind {addr}: M2.1 capture only allows explicit loopback addresses such as 127.0.0.1:8080 or [::1]:8080."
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
                "Cannot inspect the selected HTTPS host: {reason}. Clear the selection to pass all HTTPS through opaquely."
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

/// Coalescing async wake handle signaled whenever the active capture session
/// commits an exchange change or reports a fatal session error.
///
/// Executor-agnostic: can be awaited on GPUI's foreground executor or any async
/// runtime without pulling `tokio` into UI crates.
#[derive(Debug)]
pub struct CaptureWake {
    rx: watch::Receiver<u64>,
}

impl CaptureWake {
    /// Waits until new capture events have been committed. Returns `false` once
    /// the capture session has stopped and no more events will arrive.
    pub async fn changed(&mut self) -> bool {
        self.rx.changed().await.is_ok()
    }
}

/// Running capture session owned by [`WorkbenchCore`](crate::WorkbenchCore).
pub(crate) struct ActiveCapture {
    session_id: u64,
    project_id: ProjectId,
    bind_addr: SocketAddr,
    inspected_hosts: Vec<String>,
    drain_timeout: Duration,
    shutdown_tx: watch::Sender<bool>,
    events: Arc<CaptureEventBus>,
    health: Arc<SessionHealth>,
    wake_rx: Option<watch::Receiver<u64>>,
    runtime: Option<Runtime>,
    accept_handle: Option<JoinHandle<http1::DrainOutcome>>,
    writer_thread: Option<WriterThread>,
}

impl fmt::Debug for ActiveCapture {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ActiveCapture")
            .field("session_id", &self.session_id)
            .field("project_id", &self.project_id)
            .field("bind_addr", &self.bind_addr)
            .finish()
    }
}

impl ActiveCapture {
    pub(crate) fn info(&self) -> CaptureSessionInfo {
        CaptureSessionInfo {
            session_id: self.session_id,
            project_id: self.project_id.clone(),
            bind_addr: self.bind_addr,
            inspected_hosts: self.inspected_hosts.clone(),
        }
    }

    pub(crate) fn take_wake(&mut self) -> Option<CaptureWake> {
        self.wake_rx.take().map(|rx| CaptureWake { rx })
    }

    pub(crate) fn drain_events(&self) -> (Vec<CaptureEvent>, usize) {
        self.events.drain()
    }

    /// Whether the session already failed (storage error or stall) and
    /// stopped admission on its own.
    pub(crate) fn is_failed(&self) -> bool {
        self.health.is_failed()
    }

    /// Stops admission, drains or cancels active streams within the configured
    /// timeout, flushes all queued SQLite writes, finalizes every record still
    /// active with `cause`, and returns the [`Project`].
    pub(crate) fn stop(mut self, cause: StopCause) -> (Project, CaptureStopReport) {
        let (exit, drain) = self.shut_down(cause);
        let report = CaptureStopReport {
            session_id: self.session_id,
            bind_addr: self.bind_addr,
            cause,
            drained_cleanly: drain.clean,
            cancelled_connections: drain.cancelled_connections,
            drain_timeout: self.drain_timeout,
            write_error: exit.write_error,
            finalized: exit.swept,
            peak_queued_bytes: self.health.peak_queued_bytes(),
        };
        (exit.project, report)
    }

    fn shut_down(&mut self, cause: StopCause) -> (writer::WriterExit, http1::DrainOutcome) {
        self.health.set_stop_cause(cause);
        let _ = self.shutdown_tx.send(true);
        let drain = match (self.runtime.as_ref(), self.accept_handle.take()) {
            (Some(rt), Some(handle)) => rt.block_on(handle).unwrap_or(http1::DrainOutcome {
                clean: false,
                cancelled_connections: 0,
            }),
            _ => http1::DrainOutcome {
                clean: true,
                cancelled_connections: 0,
            },
        };
        // Shut down the Tokio runtime so every spawned task (including any
        // detached body pump) drops its `CaptureWriter` sender before we join
        // the blocking writer thread, which then finalizes what is left.
        if let Some(rt) = self.runtime.take() {
            self.health.mark_cancelled();
            rt.shutdown_timeout(Duration::from_secs(1));
        }
        let exit = self
            .writer_thread
            .take()
            .expect("active capture owns its writer thread")
            .join();
        (exit, drain)
    }
}

impl Drop for ActiveCapture {
    fn drop(&mut self) {
        if self.writer_thread.is_some() {
            let (exit, _) = self.shut_down(StopCause::Shutdown);
            let _ = exit.project.close();
        }
    }
}

/// Blocking work of starting a capture listener, detached from
/// [`WorkbenchCore`](crate::WorkbenchCore) so UI shells can run it off the UI
/// thread.
#[derive(Debug)]
#[must_use = "run the job and pass its outcome to `finish_start_capture`"]
pub struct CaptureStartJob {
    pub(crate) session_id: u64,
    pub(crate) config: CaptureConfig,
    pub(crate) project: Project,
    /// Source of the project CA private key when hosts are selected.
    pub(crate) credential_store: Arc<dyn CredentialStore>,
}

impl CaptureStartJob {
    pub fn run(self) -> CaptureStartOutcome {
        let Self {
            session_id,
            config,
            project,
            credential_store,
        } = self;
        let project_id = project.info().id.clone();

        if let Err(err) = config.validate() {
            return CaptureStartOutcome {
                session_id,
                result: Err((project, err)),
            };
        }

        let inspection = if config.inspect.is_empty() {
            None
        } else {
            match prepare_inspection(&project, &config, credential_store.as_ref()) {
                Ok(inspection) => Some(Arc::new(inspection)),
                Err(reason) => {
                    return CaptureStartOutcome {
                        session_id,
                        result: Err((project, CaptureError::InspectionCaUnavailable { reason })),
                    };
                }
            }
        };

        let runtime = match RuntimeBuilder::new_multi_thread()
            .worker_threads(2)
            .thread_name(format!("wb-capture-net-{session_id}"))
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(source) => {
                return CaptureStartOutcome {
                    session_id,
                    result: Err((project, CaptureError::RuntimeInit { source })),
                };
            }
        };

        let listener = match runtime.block_on(TcpListener::bind(config.bind_addr)) {
            Ok(listener) => listener,
            Err(source) => {
                let kind = source.kind();
                drop(runtime);
                return CaptureStartOutcome {
                    session_id,
                    result: Err((
                        project,
                        CaptureError::BindFailed {
                            addr: config.bind_addr,
                            kind,
                            source,
                        },
                    )),
                };
            }
        };

        let bind_addr = match listener.local_addr() {
            Ok(addr) => addr,
            Err(source) => {
                let kind = source.kind();
                drop(listener);
                drop(runtime);
                return CaptureStartOutcome {
                    session_id,
                    result: Err((
                        project,
                        CaptureError::BindFailed {
                            addr: config.bind_addr,
                            kind,
                            source,
                        },
                    )),
                };
            }
        };

        let (events, wake_rx) = CaptureEventBus::new(EVENT_BUS_CAPACITY);
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let health = SessionHealth::new(
            session_id,
            project_id.clone(),
            Arc::clone(&events),
            shutdown_tx.clone(),
        );
        let settings = WriterSettings {
            max_queued_messages: config.max_queued_messages,
            max_queued_bytes: config.max_queued_bytes,
            stall_timeout: config.storage_stall_timeout,
            #[cfg(any(test, feature = "test-faults"))]
            faults: config.faults.clone(),
        };
        let (writer, writer_thread) =
            match WriterThread::spawn(project, settings, Arc::clone(&health)) {
                Ok(pair) => pair,
                Err(boxed) => {
                    let (project, source) = *boxed;
                    drop(listener);
                    drop(runtime);
                    return CaptureStartOutcome {
                        session_id,
                        result: Err((project, CaptureError::RuntimeInit { source })),
                    };
                }
            };

        let (drain_guard, drain_rx) = mpsc::channel::<()>(1);
        let ctx = Arc::new(http1::ServerContext {
            listener_addr: bind_addr,
            writer,
            shutdown_rx,
            drain_guard,
            inspection,
        });
        let accept_handle = runtime.spawn(http1::run_accept_loop(
            listener,
            ctx,
            config.drain_timeout,
            drain_rx,
        ));

        CaptureStartOutcome {
            session_id,
            result: Ok(ActiveCapture {
                session_id,
                project_id,
                bind_addr,
                inspected_hosts: config
                    .inspect
                    .iter()
                    .map(InspectionTarget::authority)
                    .collect(),
                drain_timeout: config.drain_timeout,
                shutdown_tx,
                events,
                health,
                wake_rx: Some(wake_rx),
                runtime: Some(runtime),
                accept_handle: Some(accept_handle),
                writer_thread: Some(writer_thread),
            }),
        }
    }
}

/// Loads the project CA and its protected private key and issues the
/// session's inspection leaves. The key is held only for issuance.
fn prepare_inspection(
    project: &Project,
    config: &CaptureConfig,
    store: &dyn CredentialStore,
) -> Result<intercept::Inspection, String> {
    let identity = project
        .read_ca_identity()
        .map_err(|_| "the project CA record could not be read".to_string())?
        .ok_or_else(|| {
            "this project has no local CA yet; create it in the Trust panel and trust it in the disposable test browser profile".to_string()
        })?;
    match evaluate_trust_status(Some(&identity), store) {
        TrustStatus::Ready { .. } => {}
        other => return Err(other.detail_message()),
    }
    let key = store
        .get(&identity.credential_ref)
        .map_err(|err| format!("the project CA private key is unavailable ({:?})", err.kind))?;
    intercept::Inspection::prepare(&config.inspect, &identity, &key)
}

/// Result of [`CaptureStartJob::run`], applied by
/// [`WorkbenchCore::finish_start_capture`](crate::WorkbenchCore::finish_start_capture).
#[derive(Debug)]
pub struct CaptureStartOutcome {
    pub(crate) session_id: u64,
    pub(crate) result: Result<ActiveCapture, (Project, CaptureError)>,
}

/// Blocking work of stopping a capture listener and flushing persistence,
/// detached from [`WorkbenchCore`](crate::WorkbenchCore) so UI shells can run
/// it off the UI thread.
#[derive(Debug)]
#[must_use = "run the job and pass its outcome to `finish_stop_capture`"]
pub struct CaptureStopJob {
    pub(crate) capture: ActiveCapture,
}

impl CaptureStopJob {
    pub fn run(self) -> CaptureStopOutcome {
        let (project, report) = self.capture.stop(StopCause::Stop);
        CaptureStopOutcome { project, report }
    }
}

/// Result of [`CaptureStopJob::run`], applied by
/// [`WorkbenchCore::finish_stop_capture`](crate::WorkbenchCore::finish_stop_capture).
#[derive(Debug)]
pub struct CaptureStopOutcome {
    pub(crate) project: Project,
    pub(crate) report: CaptureStopReport,
}
