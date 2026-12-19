//! Bounded blocking SQLite writer for active capture sessions.
//!
//! All network I/O stays on the Tokio runtime; SQLite writes run on this
//! dedicated blocking thread (ADR 0002, `docs/specs/capture.md`). Both queued
//! command count (bounded `mpsc` channel) and queued body bytes (semaphore
//! permits) are bounded so a slow disk applies backpressure rather than
//! growing memory without bound.
//!
//! Capture tasks await queue capacity while the writer makes progress. If the
//! writer completes no command for the configured stall period, or a write
//! fails, the session fails once: admission stops, affected streams are
//! cancelled and a `SessionFailed` event is raised in memory, so the failure
//! stays visible even when the database can no longer record it. When the
//! session ends, the writer finalizes every record still active (M2.2).

use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use bytes::Bytes;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};

use super::StopCause;
#[cfg(any(test, feature = "test-faults"))]
use super::faults::StorageFaults;
use crate::engine::events::{EngineEvent, EventBus};
use crate::project::{
    ActiveRecordsFinish, BodyId, CompleteExchange, ConnectionId, ConnectionState,
    DEFAULT_BODY_CHUNK_SIZE, DerivedRevision, ErrorCategory, ExchangeId, ExchangeOrigin,
    FinishExchange, FinishMessage, NewConnection, NewRequest, NewResponse, Project, ProjectError,
    ProjectId, RecordedExchange, RecoveryReport, RevisionId, StartedExchange, StartedResponse,
    TerminalOutcome,
};

/// Owner of records not created by a listener (outbound sends, direct core
/// writes).
pub(crate) const ENGINE_OWNER: u64 = 0;

/// Records-owning scope: one per listener, plus the engine scope. A scope
/// that stops cancels its own streams and finalizes only its own records.
#[derive(Debug)]
pub(crate) struct ListenerScope {
    pub(crate) id: u64,
    cancelled: AtomicBool,
    stop_cause: Mutex<StopCause>,
}

impl ListenerScope {
    pub(crate) fn new(id: u64) -> Arc<Self> {
        Arc::new(Self {
            id,
            cancelled: AtomicBool::new(false),
            stop_cause: Mutex::new(StopCause::Stop),
        })
    }

    pub(crate) fn mark_cancelled(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    /// Whether the drain period expired (or storage failed) and the scope is
    /// cancelling its remaining streams. A task that sees its stream break
    /// after this leaves the record to the scope's final sweep instead of
    /// blaming the client or origin.
    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub(crate) fn set_stop_cause(&self, cause: StopCause) {
        *self.stop_cause.lock().unwrap_or_else(|p| p.into_inner()) = cause;
    }

    pub(crate) fn stop_cause(&self) -> StopCause {
        *self.stop_cause.lock().unwrap_or_else(|p| p.into_inner())
    }
}

/// Shared, in-memory storage health of one engine, owned jointly by the
/// network tasks, the blocking writer and the engine. The first fatal error
/// survives here even if SQLite can no longer store it.
pub(crate) struct SessionHealth {
    project_id: ProjectId,
    failed: AtomicBool,
    first_error: Mutex<Option<String>>,
    events: Arc<EventBus>,
    /// Raised once storage fails; every listener stops admission.
    failed_tx: watch::Sender<bool>,
    /// Commands the writer has finished; advances while storage makes progress.
    progress: AtomicU64,
    /// Set when the drain period expired and remaining streams are cancelled.
    cancelled: AtomicBool,
    stop_cause: Mutex<StopCause>,
    queued_bytes: AtomicUsize,
    peak_queued_bytes: AtomicUsize,
}

impl SessionHealth {
    pub(crate) fn new(project_id: ProjectId, events: Arc<EventBus>) -> Arc<Self> {
        let (failed_tx, _) = watch::channel(false);
        Arc::new(Self {
            project_id,
            failed: AtomicBool::new(false),
            first_error: Mutex::new(None),
            events,
            failed_tx,
            progress: AtomicU64::new(0),
            cancelled: AtomicBool::new(false),
            stop_cause: Mutex::new(StopCause::Stop),
            queued_bytes: AtomicUsize::new(0),
            peak_queued_bytes: AtomicUsize::new(0),
        })
    }

    pub(crate) fn is_failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    /// Records the session's first fatal error: closes admission and raises a
    /// `SessionFailed` event. Later errors are ignored.
    pub(crate) fn fail(&self, message: String) {
        {
            let mut first = self
                .first_error
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if first.is_some() {
                return;
            }
            *first = Some(message.clone());
        }
        self.failed.store(true, Ordering::Release);
        self.failed_tx.send_replace(true);
        self.events.push(EngineEvent::StorageFailed {
            project_id: self.project_id.clone(),
            message,
        });
    }

    /// Resolves to `true` once storage has failed.
    pub(crate) fn watch_failed(&self) -> watch::Receiver<bool> {
        self.failed_tx.subscribe()
    }

    pub(crate) fn first_error(&self) -> Option<String> {
        self.first_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub(crate) fn mark_cancelled(&self) {
        self.cancelled.store(true, Ordering::Release);
    }

    /// Whether the drain period expired (or storage failed) and the session is
    /// cancelling its remaining streams. A task that sees its stream break
    /// after this leaves the record to the final sweep instead of blaming the
    /// client or origin.
    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::Acquire)
    }

    pub(crate) fn set_stop_cause(&self, cause: StopCause) {
        *self
            .stop_cause
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = cause;
    }

    pub(crate) fn stop_cause(&self) -> StopCause {
        *self
            .stop_cause
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Highest number of body bytes queued for the writer at once.
    pub(crate) fn peak_queued_bytes(&self) -> usize {
        self.peak_queued_bytes.load(Ordering::Acquire)
    }

    fn add_queued(&self, bytes: usize) {
        let now = self.queued_bytes.fetch_add(bytes, Ordering::AcqRel) + bytes;
        self.peak_queued_bytes.fetch_max(now, Ordering::AcqRel);
    }

    fn sub_queued(&self, bytes: usize) {
        self.queued_bytes.fetch_sub(bytes, Ordering::AcqRel);
    }

    /// Terminal state the engine's final sweep applies to records still
    /// active.
    fn sweep_finish(&self, ended_at_ms: i64) -> ActiveRecordsFinish {
        sweep_finish(
            self.is_failed(),
            self.stop_cause(),
            self.is_cancelled(),
            ended_at_ms,
        )
    }
}

/// Terminal state a sweep applies to records still active when a listener
/// (or the engine) ends.
pub(crate) fn sweep_finish(
    storage_failed: bool,
    cause: StopCause,
    cancelled: bool,
    ended_at_ms: i64,
) -> ActiveRecordsFinish {
    {
        if storage_failed {
            return ActiveRecordsFinish {
                outcome: TerminalOutcome::Failed,
                error_category: ErrorCategory::StorageError,
                reason: "capture storage failed before the exchange finished".to_string(),
                ended_at_ms: Some(ended_at_ms),
            };
        }
        let reason = if cancelled {
            format!("{}; drain period expired", cause.reason())
        } else {
            cause.reason().to_string()
        };
        ActiveRecordsFinish {
            outcome: TerminalOutcome::Interrupted,
            error_category: ErrorCategory::Shutdown,
            reason,
            ended_at_ms: Some(ended_at_ms),
        }
    }
}

/// Body bytes held by one queued slice, released when the writer is done.
struct QueuedBytes {
    _permit: OwnedSemaphorePermit,
    len: usize,
    health: Arc<SessionHealth>,
}

impl Drop for QueuedBytes {
    fn drop(&mut self) {
        self.health.sub_queued(self.len);
    }
}

type ExecFn = Box<dyn FnOnce(&mut Project) + Send>;

enum WriterCommand {
    BeginConnection {
        owner: u64,
        spec: NewConnection,
        reply: oneshot::Sender<Result<ConnectionId, ProjectError>>,
    },
    FinishConnection {
        id: ConnectionId,
        state: ConnectionState,
        ended_at_ms: Option<i64>,
    },
    BeginExchange {
        owner: u64,
        req: NewRequest,
        origin: Option<ExchangeOrigin>,
        reply: oneshot::Sender<Result<StartedExchange, ProjectError>>,
    },
    BeginResponse {
        exchange_id: ExchangeId,
        resp: NewResponse,
        reply: oneshot::Sender<Result<StartedResponse, ProjectError>>,
    },
    AppendBody {
        body_id: BodyId,
        bytes: Bytes,
        queued: QueuedBytes,
    },
    FinishMessage {
        revision_id: RevisionId,
        finish: FinishMessage,
    },
    FinishExchange {
        exchange_id: ExchangeId,
        finish: FinishExchange,
        reply: Option<oneshot::Sender<Result<(), ProjectError>>>,
    },
    RecordComplete {
        exchange: Box<CompleteExchange>,
        reply: oneshot::Sender<Result<RecordedExchange, ProjectError>>,
    },
    RecordDerived {
        derived: Box<DerivedRevision>,
        reply: oneshot::Sender<Result<RevisionId, ProjectError>>,
    },
    /// Finalizes every record `owner` created that is still active.
    FinalizeOwner {
        owner: u64,
        finish: ActiveRecordsFinish,
        reply: oneshot::Sender<Result<RecoveryReport, ProjectError>>,
    },
    /// Runs a closure on the project (direct core API while the engine owns
    /// the project). Not subject to injected faults.
    Exec(ExecFn),
    #[cfg(any(test, feature = "test-faults"))]
    SetFaults(StorageFaults),
}

impl WriterCommand {
    #[cfg(any(test, feature = "test-faults"))]
    fn append_len(&self) -> Option<usize> {
        match self {
            Self::AppendBody { bytes, .. } => Some(bytes.len()),
            _ => None,
        }
    }
}

/// Async handle used by capture tasks and outbound sends to submit bounded
/// writes to the blocking SQLite writer thread. Each clone belongs to one
/// [`ListenerScope`], which owns the records it begins.
#[derive(Clone)]
pub(crate) struct CaptureWriter {
    tx: mpsc::Sender<WriterCommand>,
    byte_budget: Arc<Semaphore>,
    chunk_limit: usize,
    health: Arc<SessionHealth>,
    stall_timeout: Duration,
    scope: Arc<ListenerScope>,
}

impl CaptureWriter {
    pub(crate) fn is_failed(&self) -> bool {
        self.health.is_failed()
    }

    pub(crate) fn health(&self) -> &Arc<SessionHealth> {
        &self.health
    }

    pub(crate) fn scope(&self) -> &Arc<ListenerScope> {
        &self.scope
    }

    /// A writer whose records belong to `scope`.
    pub(crate) fn with_scope(&self, scope: Arc<ListenerScope>) -> Self {
        Self {
            scope,
            ..self.clone()
        }
    }

    /// Awaits `fut` while the writer keeps making progress. If the writer
    /// completes no command for a whole stall period, storage fails with a
    /// stall and the wait is abandoned.
    async fn await_progress<F: Future>(&self, fut: F) -> Result<F::Output, String> {
        let mut fut = std::pin::pin!(fut);
        loop {
            let seen = self.health.progress.load(Ordering::Acquire);
            match tokio::time::timeout(self.stall_timeout, fut.as_mut()).await {
                Ok(out) => return Ok(out),
                Err(_) if self.health.is_failed() => {
                    return Err("capture storage writer failed".to_string());
                }
                Err(_) if self.health.progress.load(Ordering::Acquire) == seen => {
                    self.health.fail(format!(
                        "Capture storage stalled: the project writer made no progress for {} ms. \
                         The listener stopped accepting connections and cancelled active streams; \
                         committed bytes are kept.",
                        self.stall_timeout.as_millis()
                    ));
                    return Err("capture storage stalled".to_string());
                }
                Err(_) => {}
            }
        }
    }

    async fn send(&self, cmd: WriterCommand) -> Result<(), String> {
        self.await_progress(self.tx.send(cmd))
            .await?
            .map_err(|_| "capture writer stopped".to_string())
    }

    async fn request<T>(
        &self,
        cmd: WriterCommand,
        rx: oneshot::Receiver<Result<T, ProjectError>>,
    ) -> Result<T, String> {
        self.send(cmd).await?;
        self.await_progress(rx)
            .await?
            .map_err(|_| "capture writer dropped before responding".to_string())?
            .map_err(|err| err.to_string())
    }

    pub(crate) async fn begin_connection(
        &self,
        spec: NewConnection,
    ) -> Result<ConnectionId, String> {
        let (tx, rx) = oneshot::channel();
        self.request(
            WriterCommand::BeginConnection {
                owner: self.scope.id,
                spec,
                reply: tx,
            },
            rx,
        )
        .await
    }

    pub(crate) async fn finish_connection(
        &self,
        id: ConnectionId,
        state: ConnectionState,
        ended_at_ms: Option<i64>,
    ) {
        let _ = self
            .send(WriterCommand::FinishConnection {
                id,
                state,
                ended_at_ms,
            })
            .await;
    }

    pub(crate) async fn begin_exchange_with_origin(
        &self,
        req: NewRequest,
        origin: Option<ExchangeOrigin>,
    ) -> Result<StartedExchange, String> {
        let (tx, rx) = oneshot::channel();
        self.request(
            WriterCommand::BeginExchange {
                owner: self.scope.id,
                req,
                origin,
                reply: tx,
            },
            rx,
        )
        .await
    }

    pub(crate) async fn begin_response(
        &self,
        exchange_id: ExchangeId,
        resp: NewResponse,
    ) -> Result<StartedResponse, String> {
        let (tx, rx) = oneshot::channel();
        self.request(
            WriterCommand::BeginResponse {
                exchange_id,
                resp,
                reply: tx,
            },
            rx,
        )
        .await
    }

    /// Splits `bytes` into slices no larger than the storage chunk limit,
    /// acquires bounded byte permits for each slice, and submits them in order.
    pub(crate) async fn append_body(
        &self,
        body_id: BodyId,
        mut bytes: Bytes,
    ) -> Result<(), String> {
        while !bytes.is_empty() {
            if self.is_failed() {
                return Err("capture storage writer failed".to_string());
            }
            let take = bytes.len().min(self.chunk_limit);
            let piece = bytes.split_to(take);
            let permits = u32::try_from(piece.len()).unwrap_or(u32::MAX);
            let permit = self
                .await_progress(self.byte_budget.clone().acquire_many_owned(permits))
                .await?
                .map_err(|_| "capture writer byte budget closed".to_string())?;
            self.health.add_queued(piece.len());
            let queued = QueuedBytes {
                _permit: permit,
                len: piece.len(),
                health: Arc::clone(&self.health),
            };
            self.send(WriterCommand::AppendBody {
                body_id,
                bytes: piece,
                queued,
            })
            .await?;
        }
        Ok(())
    }

    pub(crate) async fn finish_message(&self, revision_id: RevisionId, finish: FinishMessage) {
        let _ = self
            .send(WriterCommand::FinishMessage {
                revision_id,
                finish,
            })
            .await;
    }

    pub(crate) async fn finish_exchange(
        &self,
        exchange_id: ExchangeId,
        finish: FinishExchange,
        wait_for_commit: bool,
    ) -> Result<(), String> {
        if wait_for_commit {
            let (tx, rx) = oneshot::channel();
            self.request(
                WriterCommand::FinishExchange {
                    exchange_id,
                    finish,
                    reply: Some(tx),
                },
                rx,
            )
            .await
        } else {
            self.send(WriterCommand::FinishExchange {
                exchange_id,
                finish,
                reply: None,
            })
            .await
        }
    }

    pub(crate) async fn record_complete(
        &self,
        exchange: CompleteExchange,
    ) -> Result<RecordedExchange, String> {
        let (tx, rx) = oneshot::channel();
        self.request(
            WriterCommand::RecordComplete {
                exchange: Box::new(exchange),
                reply: tx,
            },
            rx,
        )
        .await
    }

    pub(crate) async fn record_derived(
        &self,
        derived: DerivedRevision,
    ) -> Result<RevisionId, String> {
        let (tx, rx) = oneshot::channel();
        self.request(
            WriterCommand::RecordDerived {
                derived: Box::new(derived),
                reply: tx,
            },
            rx,
        )
        .await
    }

    /// Finalizes the records of `owner` still active. Not bounded by the
    /// stall timeout: it runs once a listener has stopped.
    pub(crate) async fn finalize_owner(
        &self,
        owner: u64,
        finish: ActiveRecordsFinish,
    ) -> Result<RecoveryReport, String> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(WriterCommand::FinalizeOwner {
                owner,
                finish,
                reply: tx,
            })
            .await
            .map_err(|_| "capture writer stopped".to_string())?;
        rx.await
            .map_err(|_| "capture writer dropped before responding".to_string())?
            .map_err(|err| err.to_string())
    }

    pub(crate) async fn write_websocket<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut Project) -> Result<T, ProjectError> + Send + 'static,
    ) -> Result<T, String> {
        let (tx, rx) = oneshot::channel();
        let job = WriterCommand::Exec(Box::new(move |project| {
            let _ = tx.send(f(project));
        }));
        self.request(job, rx)
            .await
            .inspect_err(|error| self.health.fail(error.clone()))
    }

    /// Runs `f` on the project on the writer thread and returns its result.
    pub(crate) fn exec_blocking<R, F>(&self, f: F) -> Result<R, ProjectError>
    where
        F: FnOnce(&mut Project) -> R + Send + 'static,
        R: Send + 'static,
    {
        let (tx, rx) = std::sync::mpsc::channel();
        let job: ExecFn = Box::new(move |project| {
            let _ = tx.send(f(project));
        });
        self.tx
            .blocking_send(WriterCommand::Exec(job))
            .map_err(|_| ProjectError::InvalidState {
                reason: "the engine writer has stopped",
            })?;
        rx.recv().map_err(|_| ProjectError::InvalidState {
            reason: "the engine writer stopped before running the request",
        })
    }

    #[cfg(any(test, feature = "test-faults"))]
    pub(crate) fn set_faults_blocking(&self, faults: StorageFaults) {
        let _ = self.tx.blocking_send(WriterCommand::SetFaults(faults));
    }
}

/// What the writer thread hands back when the engine ends.
pub(crate) struct WriterExit {
    pub(crate) project: Project,
    /// First fatal error, plus any failure to record the final sweep.
    pub(crate) write_error: Option<String>,
    /// Records the final sweep finalized because they were still active.
    pub(crate) swept: RecoveryReport,
}

/// Settings for the engine's blocking writer.
pub(crate) struct WriterSettings {
    pub(crate) max_queued_messages: usize,
    pub(crate) max_queued_bytes: usize,
    pub(crate) stall_timeout: Duration,
    #[cfg(any(test, feature = "test-faults"))]
    pub(crate) faults: Option<StorageFaults>,
}

pub(crate) struct WriterThread {
    handle: JoinHandle<WriterExit>,
}

impl WriterThread {
    pub(crate) fn spawn(
        project: Project,
        settings: WriterSettings,
        health: Arc<SessionHealth>,
    ) -> Result<(CaptureWriter, Self), Box<(Project, std::io::Error)>> {
        let chunk_limit = DEFAULT_BODY_CHUNK_SIZE;
        let msg_cap = settings.max_queued_messages.max(8);
        let byte_cap = settings.max_queued_bytes.max(chunk_limit);
        let (tx, rx) = mpsc::channel::<WriterCommand>(msg_cap);
        let byte_budget = Arc::new(Semaphore::new(byte_cap));
        let project_slot = Arc::new(Mutex::new(Some(project)));
        let thread_project = Arc::clone(&project_slot);
        let thread_health = Arc::clone(&health);
        #[cfg(any(test, feature = "test-faults"))]
        let faults = settings.faults.clone();

        let handle = match thread::Builder::new()
            .name("wb-engine-writer".to_string())
            .spawn(move || {
                let project = thread_project
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take()
                    .expect("project slot populated before spawn");
                run_writer(
                    project,
                    rx,
                    &thread_health,
                    #[cfg(any(test, feature = "test-faults"))]
                    faults,
                )
            }) {
            Ok(handle) => handle,
            Err(err) => {
                let project = project_slot
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take()
                    .expect("project not consumed when spawn fails");
                return Err(Box::new((project, err)));
            }
        };

        let writer = CaptureWriter {
            tx,
            byte_budget,
            chunk_limit,
            health,
            stall_timeout: settings.stall_timeout,
            scope: ListenerScope::new(ENGINE_OWNER),
        };
        Ok((writer, Self { handle }))
    }

    pub(crate) fn join(self) -> WriterExit {
        self.handle
            .join()
            .expect("engine writer thread panicked unexpectedly")
    }
}

/// Active records begun by each owner, removed as they finish.
#[derive(Default)]
struct Owners {
    exchanges: HashMap<ExchangeId, u64>,
    connections: HashMap<ConnectionId, u64>,
}

impl Owners {
    fn take(&mut self, owner: u64) -> (Vec<ExchangeId>, Vec<ConnectionId>) {
        let exchanges: Vec<_> = self
            .exchanges
            .iter()
            .filter(|(_, o)| **o == owner)
            .map(|(id, _)| *id)
            .collect();
        let connections: Vec<_> = self
            .connections
            .iter()
            .filter(|(_, o)| **o == owner)
            .map(|(id, _)| *id)
            .collect();
        for id in &exchanges {
            self.exchanges.remove(id);
        }
        for id in &connections {
            self.connections.remove(id);
        }
        (exchanges, connections)
    }
}

/// Reason stored when a queued success finalization follows a failed append.
const FAILED_APPEND_REASON: &str =
    "capture storage failed during the body; only the committed prefix was kept";

/// Writer-local bookkeeping of which bodies lost an append in this session.
#[derive(Default)]
struct BodyTracker {
    /// Message revisions still open: owning exchange and body, if any.
    revisions: HashMap<RevisionId, (ExchangeId, Option<BodyId>)>,
    failed_bodies: HashSet<BodyId>,
    failed_exchanges: HashSet<ExchangeId>,
    body_exchange: HashMap<BodyId, ExchangeId>,
}

impl BodyTracker {
    fn revision_started(
        &mut self,
        exchange: ExchangeId,
        revision: RevisionId,
        body: Option<BodyId>,
    ) {
        self.revisions.insert(revision, (exchange, body));
        if let Some(body) = body {
            self.body_exchange.insert(body, exchange);
        }
    }

    fn body_failed(&self, body: BodyId) -> bool {
        self.failed_bodies.contains(&body)
    }

    fn mark_body_failed(&mut self, body: BodyId) {
        self.failed_bodies.insert(body);
        if let Some(exchange) = self.body_exchange.get(&body) {
            self.failed_exchanges.insert(*exchange);
        }
    }

    /// Downgrades a success finalization of a message whose body lost bytes.
    fn finish_message(&mut self, revision: RevisionId, finish: FinishMessage) -> FinishMessage {
        let Some((_, body)) = self.revisions.remove(&revision) else {
            return finish;
        };
        let Some(body) = body else {
            return finish;
        };
        self.body_exchange.remove(&body);
        if self.failed_bodies.remove(&body) && finish.outcome == TerminalOutcome::Complete {
            return FinishMessage {
                outcome: TerminalOutcome::Failed,
                error_category: Some(ErrorCategory::StorageError),
                reason: Some(FAILED_APPEND_REASON.to_string()),
            };
        }
        finish
    }

    /// Downgrades a success finalization of an exchange that lost body bytes.
    fn finish_exchange(&mut self, exchange: ExchangeId, finish: FinishExchange) -> FinishExchange {
        self.revisions.retain(|_, (owner, _)| *owner != exchange);
        self.body_exchange.retain(|_, owner| *owner != exchange);
        if self.failed_exchanges.remove(&exchange) && finish.outcome == TerminalOutcome::Complete {
            return FinishExchange {
                outcome: TerminalOutcome::Failed,
                error_category: Some(ErrorCategory::StorageError),
                reason: Some(FAILED_APPEND_REASON.to_string()),
                ..finish
            };
        }
        finish
    }
}

fn persistence_message(err: &ProjectError) -> String {
    format!(
        "Capture persistence error: {err}. The listener stopped accepting connections \
         and cancelled active streams; committed bytes are kept."
    )
}

fn run_writer(
    mut project: Project,
    mut rx: mpsc::Receiver<WriterCommand>,
    health: &Arc<SessionHealth>,
    #[cfg(any(test, feature = "test-faults"))] mut faults: Option<StorageFaults>,
) -> WriterExit {
    let project_id = project.info().id.clone();
    let events = Arc::clone(&health.events);
    let record_error = |err: &ProjectError| health.fail(persistence_message(err));
    // A failed append leaves a gap after the committed prefix. Later appends
    // to that body are dropped (they would commit bytes after the gap) and a
    // queued success finalization of its message or exchange is downgraded to
    // a storage failure. Entries are removed as records finish.
    let mut tracker = BodyTracker::default();
    let mut owners = Owners::default();
    let updated = |exchange_id| EngineEvent::ExchangeUpdated {
        project_id: project_id.clone(),
        exchange_id,
    };

    #[cfg(any(test, feature = "test-faults"))]
    if let Some(faults) = &faults {
        faults.on_writer_start(&mut project);
    }

    while let Some(cmd) = rx.blocking_recv() {
        #[cfg(any(test, feature = "test-faults"))]
        let injected = match &cmd {
            WriterCommand::Exec(_) | WriterCommand::SetFaults(_) => None,
            _ => faults
                .as_ref()
                .and_then(|f| f.before_command(cmd.append_len(), &project)),
        };
        #[cfg(not(any(test, feature = "test-faults")))]
        let injected: Option<ProjectError> = None;

        match cmd {
            WriterCommand::BeginConnection { owner, spec, reply } => {
                let res = match injected {
                    Some(err) => Err(err),
                    None => project.begin_connection(&spec),
                };
                match &res {
                    Ok(id) => {
                        owners.connections.insert(*id, owner);
                    }
                    Err(err) => record_error(err),
                }
                let _ = reply.send(res);
            }
            WriterCommand::FinishConnection {
                id,
                state,
                ended_at_ms,
            } => {
                owners.connections.remove(&id);
                let res = match injected {
                    Some(err) => Err(err),
                    None => project.finish_connection(id, state, ended_at_ms),
                };
                // Ignore benign already-terminal races during shutdown.
                if let Err(err) = res
                    && !matches!(err, ProjectError::InvalidState { .. })
                {
                    record_error(&err);
                }
            }
            WriterCommand::BeginExchange {
                owner,
                req,
                origin,
                reply,
            } => {
                let res = match injected {
                    Some(err) => Err(err),
                    None => match &origin {
                        Some(origin) => project.begin_exchange_with_origin(&req, origin),
                        None => project.begin_exchange(&req),
                    },
                };
                match &res {
                    Ok(started) => {
                        owners.exchanges.insert(started.exchange_id, owner);
                        tracker.revision_started(
                            started.exchange_id,
                            started.request_revision_id,
                            started.request_body_id,
                        );
                        events.push(EngineEvent::ExchangeRecorded {
                            project_id: project_id.clone(),
                            exchange_id: started.exchange_id,
                            seq: started.seq,
                            listener_id: (owner != ENGINE_OWNER).then_some(owner),
                            source: origin.map_or_else(|| "proxy".to_string(), |o| o.source),
                        });
                    }
                    Err(err) => record_error(err),
                }
                let _ = reply.send(res);
            }
            WriterCommand::BeginResponse {
                exchange_id,
                resp,
                reply,
            } => {
                let res = match injected {
                    Some(err) => Err(err),
                    None => project.begin_response(exchange_id, &resp),
                };
                match &res {
                    Ok(started) => {
                        tracker.revision_started(exchange_id, started.revision_id, started.body_id);
                        events.push(updated(exchange_id));
                    }
                    Err(err) => record_error(err),
                }
                let _ = reply.send(res);
            }
            WriterCommand::AppendBody {
                body_id,
                bytes,
                queued,
            } => {
                if tracker.body_failed(body_id) {
                    drop(queued);
                    health.progress.fetch_add(1, Ordering::AcqRel);
                    continue;
                }
                let res = match injected {
                    Some(err) => Err(err),
                    None => project.append_body_bytes_with_exchange(body_id, &bytes),
                };
                if matches!(&res, Err(err) if !matches!(err, ProjectError::InvalidState { .. })) {
                    tracker.mark_body_failed(body_id);
                }
                match res {
                    Ok((_, Some(exchange_id))) => events.push(updated(exchange_id)),
                    Ok((_, None)) => {}
                    Err(err) => {
                        if !matches!(err, ProjectError::InvalidState { .. }) {
                            record_error(&err);
                        }
                    }
                }
                drop(queued);
            }
            WriterCommand::FinishMessage {
                revision_id,
                finish,
            } => {
                let finish = tracker.finish_message(revision_id, finish);
                let res = match injected {
                    Some(err) => Err(err),
                    None => project.finish_message(revision_id, &finish),
                };
                match res {
                    Ok(exchange_id) => events.push(updated(exchange_id)),
                    Err(err) => {
                        if !matches!(err, ProjectError::InvalidState { .. }) {
                            record_error(&err);
                        }
                    }
                }
            }
            WriterCommand::FinishExchange {
                exchange_id,
                finish,
                reply,
            } => {
                owners.exchanges.remove(&exchange_id);
                let finish = tracker.finish_exchange(exchange_id, finish);
                let res = match injected {
                    Some(err) => Err(err),
                    None => project.finish_exchange(exchange_id, &finish),
                };
                match &res {
                    Ok(()) => events.push(updated(exchange_id)),
                    Err(err) => {
                        if !matches!(err, ProjectError::InvalidState { .. }) {
                            record_error(err);
                        }
                    }
                }
                if let Some(reply) = reply {
                    let _ = reply.send(res);
                }
            }
            WriterCommand::RecordComplete { exchange, reply } => {
                let res = match injected {
                    Some(err) => Err(err),
                    None => project.record_complete_exchange(&exchange),
                };
                match &res {
                    Ok(recorded) => events.push(EngineEvent::ExchangeRecorded {
                        project_id: project_id.clone(),
                        exchange_id: recorded.exchange_id,
                        seq: recorded.seq,
                        listener_id: None,
                        source: exchange.origin.source.clone(),
                    }),
                    // Invalid input is the caller's error, not a storage failure.
                    Err(ProjectError::InvalidArgument { .. }) => {}
                    Err(err) => record_error(err),
                }
                let _ = reply.send(res);
            }
            WriterCommand::RecordDerived { derived, reply } => {
                let res = match injected {
                    Some(err) => Err(err),
                    None => project.record_derived_revision(&derived),
                };
                match &res {
                    Ok(_) => events.push(updated(derived.exchange_id)),
                    Err(
                        ProjectError::InvalidArgument { .. } | ProjectError::RecordNotFound { .. },
                    ) => {}
                    Err(err) => record_error(err),
                }
                let _ = reply.send(res);
            }
            WriterCommand::FinalizeOwner {
                owner,
                finish,
                reply,
            } => {
                let (exchanges, connections) = owners.take(owner);
                for id in &exchanges {
                    let _ = tracker.finish_exchange(*id, FinishExchange::complete(None, None));
                }
                let res = match injected {
                    Some(err) => Err(err),
                    None => project.finalize_records(&exchanges, &connections, &finish),
                };
                if matches!(&res, Ok(report) if report.exchanges_interrupted > 0) {
                    for id in &exchanges {
                        events.push(updated(*id));
                    }
                }
                let _ = reply.send(res);
            }
            WriterCommand::Exec(job) => job(&mut project),
            #[cfg(any(test, feature = "test-faults"))]
            WriterCommand::SetFaults(new_faults) => {
                new_faults.on_writer_start(&mut project);
                faults = Some(new_faults);
            }
        }
        health.progress.fetch_add(1, Ordering::AcqRel);
    }

    // Every sender is gone: the network runtime has shut down, so no task can
    // still write. Finalize whatever the engine left active.
    let finish = health.sweep_finish(super::http1::now_ms());
    #[cfg(any(test, feature = "test-faults"))]
    let injected = faults
        .as_ref()
        .and_then(|f| f.before_command(None, &project));
    #[cfg(not(any(test, feature = "test-faults")))]
    let injected: Option<ProjectError> = None;
    let sweep = match injected {
        Some(err) => Err(err),
        None => project.finalize_active_records(&finish),
    };
    let mut write_error = health.first_error();
    let swept = match sweep {
        Ok(report) => report,
        Err(err) => {
            let message = format!(
                "Could not record the final state of unfinished exchanges: {err}. \
                 They will be marked interrupted when the project is next opened."
            );
            write_error = Some(match write_error {
                Some(first) => format!("{first} {message}"),
                None => message,
            });
            RecoveryReport::default()
        }
    };
    WriterExit {
        project,
        write_error,
        swept,
    }
}
