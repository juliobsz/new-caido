//! Explicit loopback HTTP/1.1 capture listener (M2.1, `docs/specs/capture.md`).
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

mod http1;
#[cfg(test)]
mod storage_failure_probe;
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

pub use writer::CaptureEvent;
use writer::{CaptureEventBus, WriterThread};

/// Default loopback listen address offered by the desktop workbench.
pub const DEFAULT_LISTEN_ADDR: &str = "127.0.0.1:8080";
/// Default upper bound on queued commands awaiting the blocking SQLite writer.
pub const DEFAULT_MAX_QUEUED_MESSAGES: usize = 256;
/// Default upper bound on queued body bytes awaiting the blocking SQLite writer.
pub const DEFAULT_MAX_QUEUED_BYTES: usize = 4 * 1024 * 1024;
/// Default bounded drain period on listener stop before remaining tasks are cancelled.
pub const DEFAULT_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
/// Default capacity of the bounded session-to-core event queue.
const EVENT_BUS_CAPACITY: usize = 256;

/// Configuration for starting one explicit loopback HTTP/1.1 listener.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureConfig {
    pub bind_addr: SocketAddr,
    pub max_queued_messages: usize,
    pub max_queued_bytes: usize,
    pub drain_timeout: Duration,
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
        Ok(())
    }
}

/// Identity and bound socket address of a running capture session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureSessionInfo {
    pub session_id: u64,
    pub project_id: ProjectId,
    pub bind_addr: SocketAddr,
}

/// Summary reported after a capture listener stops and flushes persistence.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaptureStopReport {
    pub session_id: u64,
    pub bind_addr: SocketAddr,
    pub drained_cleanly: bool,
    pub write_error: Option<String>,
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
    shutdown_tx: watch::Sender<bool>,
    events: Arc<CaptureEventBus>,
    wake_rx: Option<watch::Receiver<u64>>,
    runtime: Option<Runtime>,
    accept_handle: Option<JoinHandle<bool>>,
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
        }
    }

    pub(crate) fn take_wake(&mut self) -> Option<CaptureWake> {
        self.wake_rx.take().map(|rx| CaptureWake { rx })
    }

    pub(crate) fn drain_events(&self) -> (Vec<CaptureEvent>, usize) {
        self.events.drain()
    }

    /// Stops admission, drains or cancels active streams within the configured
    /// timeout, flushes all queued SQLite writes, and returns the [`Project`].
    pub(crate) fn stop(mut self) -> (Project, CaptureStopReport) {
        let _ = self.shutdown_tx.send(true);
        let drained_cleanly = match (self.runtime.as_ref(), self.accept_handle.take()) {
            (Some(rt), Some(handle)) => rt.block_on(handle).unwrap_or(false),
            _ => true,
        };
        // Shut down the Tokio runtime so every spawned task drops its
        // `CaptureWriter` sender before we join the blocking writer thread.
        if let Some(rt) = self.runtime.take() {
            rt.shutdown_timeout(Duration::from_secs(1));
        }
        let (project, write_error) = self
            .writer_thread
            .take()
            .expect("active capture owns its writer thread")
            .join();
        let report = CaptureStopReport {
            session_id: self.session_id,
            bind_addr: self.bind_addr,
            drained_cleanly,
            write_error,
        };
        (project, report)
    }
}

impl Drop for ActiveCapture {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
        if let (Some(rt), Some(handle)) = (self.runtime.as_ref(), self.accept_handle.take()) {
            let _ = rt.block_on(handle);
        }
        if let Some(rt) = self.runtime.take() {
            rt.shutdown_timeout(Duration::from_secs(1));
        }
        if let Some(writer) = self.writer_thread.take() {
            let (project, _) = writer.join();
            let _ = project.close();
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
}

impl CaptureStartJob {
    pub fn run(self) -> CaptureStartOutcome {
        let Self {
            session_id,
            config,
            project,
        } = self;
        let project_id = project.info().id.clone();

        if let Err(err) = config.validate() {
            return CaptureStartOutcome {
                session_id,
                result: Err((project, err)),
            };
        }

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
        let (writer, writer_thread) = match WriterThread::spawn(
            session_id,
            project,
            config.max_queued_messages,
            config.max_queued_bytes,
            Arc::clone(&events),
            shutdown_tx.clone(),
        ) {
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
                shutdown_tx,
                events,
                wake_rx: Some(wake_rx),
                runtime: Some(runtime),
                accept_handle: Some(accept_handle),
                writer_thread: Some(writer_thread),
            }),
        }
    }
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
        let (project, report) = self.capture.stop();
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
