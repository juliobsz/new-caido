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

use std::collections::{HashMap, HashSet, VecDeque};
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
use crate::project::{
    ActiveRecordsFinish, BodyId, ConnectionId, ConnectionState, DEFAULT_BODY_CHUNK_SIZE,
    ErrorCategory, ExchangeId, FinishExchange, FinishMessage, NewConnection, NewRequest,
    NewResponse, Project, ProjectError, ProjectId, RecoveryReport, RevisionId, StartedExchange,
    StartedResponse, TerminalOutcome,
};

/// Committed state changes emitted by a capture session.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CaptureEvent {
    ExchangeRecorded {
        session_id: u64,
        project_id: ProjectId,
        exchange_id: ExchangeId,
        seq: i64,
    },
    ExchangeUpdated {
        session_id: u64,
        project_id: ProjectId,
        exchange_id: ExchangeId,
    },
    SessionFailed {
        session_id: u64,
        project_id: ProjectId,
        message: String,
    },
}

/// Shared bounded event queue from a capture session to `WorkbenchCore` and the
/// UI, paired with a coalescing `watch` wakeup channel.
#[derive(Debug)]
pub struct CaptureEventBus {
    capacity: usize,
    events: Mutex<VecDeque<CaptureEvent>>,
    dropped: Mutex<usize>,
    wake_tx: watch::Sender<u64>,
}

impl CaptureEventBus {
    pub fn new(capacity: usize) -> (Arc<Self>, watch::Receiver<u64>) {
        let (wake_tx, wake_rx) = watch::channel(0u64);
        let bus = Arc::new(Self {
            capacity: capacity.max(1),
            events: Mutex::new(VecDeque::with_capacity(capacity.max(1))),
            dropped: Mutex::new(0),
            wake_tx,
        });
        (bus, wake_rx)
    }

    pub fn push(&self, event: CaptureEvent) {
        {
            let mut queue = self
                .events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if queue.len() == self.capacity {
                // Never evict a session failure: it must stay visible.
                let victim = queue
                    .iter()
                    .position(|e| !matches!(e, CaptureEvent::SessionFailed { .. }));
                match victim {
                    Some(index) => {
                        queue.remove(index);
                    }
                    None => {
                        queue.pop_front();
                    }
                }
                let mut dropped = self
                    .dropped
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                *dropped = dropped.saturating_add(1);
            }
            queue.push_back(event);
        }
        self.wake_tx.send_modify(|seq| *seq = seq.wrapping_add(1));
    }

    pub fn drain(&self) -> (Vec<CaptureEvent>, usize) {
        let events = {
            let mut queue = self
                .events
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            queue.drain(..).collect()
        };
        let dropped = {
            let mut d = self
                .dropped
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut *d)
        };
        (events, dropped)
    }
}

/// Shared, in-memory health of one capture session, owned jointly by the
/// network tasks, the blocking writer and `ActiveCapture`. The first fatal
/// error survives here even if SQLite can no longer store it.
pub(crate) struct SessionHealth {
    session_id: u64,
    project_id: ProjectId,
    failed: AtomicBool,
    first_error: Mutex<Option<String>>,
    events: Arc<CaptureEventBus>,
    shutdown: watch::Sender<bool>,
    /// Commands the writer has finished; advances while storage makes progress.
    progress: AtomicU64,
    /// Set when the drain period expired and remaining streams are cancelled.
    cancelled: AtomicBool,
    stop_cause: Mutex<StopCause>,
    queued_bytes: AtomicUsize,
    peak_queued_bytes: AtomicUsize,
}

impl SessionHealth {
    pub(crate) fn new(
        session_id: u64,
        project_id: ProjectId,
        events: Arc<CaptureEventBus>,
        shutdown: watch::Sender<bool>,
    ) -> Arc<Self> {
        Arc::new(Self {
            session_id,
            project_id,
            failed: AtomicBool::new(false),
            first_error: Mutex::new(None),
            events,
            shutdown,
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
        let _ = self.shutdown.send(true);
        self.events.push(CaptureEvent::SessionFailed {
            session_id: self.session_id,
            project_id: self.project_id.clone(),
            message,
        });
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

    /// Terminal state the final sweep applies to records still active.
    fn sweep_finish(&self, ended_at_ms: i64) -> ActiveRecordsFinish {
        if self.is_failed() {
            return ActiveRecordsFinish {
                outcome: TerminalOutcome::Failed,
                error_category: ErrorCategory::StorageError,
                reason: "capture storage failed before the exchange finished".to_string(),
                ended_at_ms: Some(ended_at_ms),
            };
        }
        let cause = self.stop_cause();
        let reason = if self.is_cancelled() {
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

enum WriterCommand {
    BeginConnection {
        spec: NewConnection,
        reply: oneshot::Sender<Result<ConnectionId, ProjectError>>,
    },
    FinishConnection {
        id: ConnectionId,
        state: ConnectionState,
        ended_at_ms: Option<i64>,
    },
    BeginExchange {
        req: NewRequest,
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

/// Async handle used by capture tasks to submit bounded writes to the blocking
/// SQLite writer thread.
#[derive(Clone)]
pub(crate) struct CaptureWriter {
    tx: mpsc::Sender<WriterCommand>,
    byte_budget: Arc<Semaphore>,
    chunk_limit: usize,
    health: Arc<SessionHealth>,
    stall_timeout: Duration,
}

impl CaptureWriter {
    pub(crate) fn is_failed(&self) -> bool {
        self.health.is_failed()
    }

    pub(crate) fn health(&self) -> &Arc<SessionHealth> {
        &self.health
    }

    /// Awaits `fut` while the writer keeps making progress. If the writer
    /// completes no command for a whole stall period, the session fails with
    /// a storage stall and the wait is abandoned.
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
        self.request(WriterCommand::BeginConnection { spec, reply: tx }, rx)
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

    pub(crate) async fn begin_exchange(&self, req: NewRequest) -> Result<StartedExchange, String> {
        let (tx, rx) = oneshot::channel();
        self.request(WriterCommand::BeginExchange { req, reply: tx }, rx)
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
}

/// What the writer thread hands back when its session ends.
pub(crate) struct WriterExit {
    pub(crate) project: Project,
    /// First fatal session error, plus any failure to record the final sweep.
    pub(crate) write_error: Option<String>,
    /// Records the final sweep finalized because they were still active.
    pub(crate) swept: RecoveryReport,
}

/// Settings for one capture session's blocking writer.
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
        let session_id = health.session_id;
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
            .name(format!("wb-capture-writer-{session_id}"))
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
        };
        Ok((writer, Self { handle }))
    }

    pub(crate) fn join(self) -> WriterExit {
        self.handle
            .join()
            .expect("capture writer thread panicked unexpectedly")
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
    #[cfg(any(test, feature = "test-faults"))] faults: Option<StorageFaults>,
) -> WriterExit {
    let session_id = health.session_id;
    let project_id = project.info().id.clone();
    let events = Arc::clone(&health.events);
    let record_error = |err: &ProjectError| health.fail(persistence_message(err));
    // A failed append leaves a gap after the committed prefix. Later appends
    // to that body are dropped (they would commit bytes after the gap) and a
    // queued success finalization of its message or exchange is downgraded to
    // a storage failure. Entries are removed as records finish.
    let mut tracker = BodyTracker::default();

    #[cfg(any(test, feature = "test-faults"))]
    if let Some(faults) = &faults {
        faults.on_writer_start(&mut project);
    }

    while let Some(cmd) = rx.blocking_recv() {
        #[cfg(any(test, feature = "test-faults"))]
        let injected = faults
            .as_ref()
            .and_then(|f| f.before_command(cmd.append_len(), &project));
        #[cfg(not(any(test, feature = "test-faults")))]
        let injected: Option<ProjectError> = None;

        match cmd {
            WriterCommand::BeginConnection { spec, reply } => {
                let res = match injected {
                    Some(err) => Err(err),
                    None => project.begin_connection(&spec),
                };
                if let Err(err) = &res {
                    record_error(err);
                }
                let _ = reply.send(res);
            }
            WriterCommand::FinishConnection {
                id,
                state,
                ended_at_ms,
            } => {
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
            WriterCommand::BeginExchange { req, reply } => {
                let res = match injected {
                    Some(err) => Err(err),
                    None => project.begin_exchange(&req),
                };
                match &res {
                    Ok(started) => {
                        tracker.revision_started(
                            started.exchange_id,
                            started.request_revision_id,
                            started.request_body_id,
                        );
                        events.push(CaptureEvent::ExchangeRecorded {
                            session_id,
                            project_id: project_id.clone(),
                            exchange_id: started.exchange_id,
                            seq: started.seq,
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
                        events.push(CaptureEvent::ExchangeUpdated {
                            session_id,
                            project_id: project_id.clone(),
                            exchange_id,
                        });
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
                    Ok((_, Some(exchange_id))) => {
                        events.push(CaptureEvent::ExchangeUpdated {
                            session_id,
                            project_id: project_id.clone(),
                            exchange_id,
                        });
                    }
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
                    Ok(exchange_id) => events.push(CaptureEvent::ExchangeUpdated {
                        session_id,
                        project_id: project_id.clone(),
                        exchange_id,
                    }),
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
                let finish = tracker.finish_exchange(exchange_id, finish);
                let res = match injected {
                    Some(err) => Err(err),
                    None => project.finish_exchange(exchange_id, &finish),
                };
                match &res {
                    Ok(()) => events.push(CaptureEvent::ExchangeUpdated {
                        session_id,
                        project_id: project_id.clone(),
                        exchange_id,
                    }),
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
        }
        health.progress.fetch_add(1, Ordering::AcqRel);
    }

    // Every sender is gone: the network runtime has shut down, so no task can
    // still write. Finalize whatever this session left active.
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
