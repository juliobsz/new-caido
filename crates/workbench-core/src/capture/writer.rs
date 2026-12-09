//! Bounded blocking SQLite writer for active capture sessions.
//!
//! All network I/O stays on the Tokio runtime; SQLite writes run on this
//! dedicated blocking thread (ADR 0002, `docs/specs/capture.md`). Both queued
//! command count (bounded `mpsc` channel) and queued body bytes (semaphore
//! permits) are bounded so a slow disk applies backpressure rather than
//! growing memory without bound.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};

use bytes::Bytes;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch};

use crate::project::{
    BodyId, ConnectionId, ConnectionState, DEFAULT_BODY_CHUNK_SIZE, ExchangeId, FinishExchange,
    FinishMessage, NewConnection, NewRequest, NewResponse, Project, ProjectError, ProjectId,
    RevisionId, StartedExchange, StartedResponse,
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
                queue.pop_front();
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
        _permit: OwnedSemaphorePermit,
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

/// Async handle used by capture tasks to submit bounded writes to the blocking
/// SQLite writer thread.
#[derive(Clone)]
pub(crate) struct CaptureWriter {
    tx: mpsc::Sender<WriterCommand>,
    byte_budget: Arc<Semaphore>,
    chunk_limit: usize,
    failed: Arc<AtomicBool>,
}

impl CaptureWriter {
    pub(crate) fn is_failed(&self) -> bool {
        self.failed.load(Ordering::Acquire)
    }

    pub(crate) async fn begin_connection(
        &self,
        spec: NewConnection,
    ) -> Result<ConnectionId, String> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(WriterCommand::BeginConnection { spec, reply: tx })
            .await
            .map_err(|_| "capture writer stopped".to_string())?;
        rx.await
            .map_err(|_| "capture writer dropped before responding".to_string())?
            .map_err(|err| err.to_string())
    }

    pub(crate) async fn finish_connection(
        &self,
        id: ConnectionId,
        state: ConnectionState,
        ended_at_ms: Option<i64>,
    ) {
        let _ = self
            .tx
            .send(WriterCommand::FinishConnection {
                id,
                state,
                ended_at_ms,
            })
            .await;
    }

    pub(crate) async fn begin_exchange(&self, req: NewRequest) -> Result<StartedExchange, String> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(WriterCommand::BeginExchange { req, reply: tx })
            .await
            .map_err(|_| "capture writer stopped".to_string())?;
        rx.await
            .map_err(|_| "capture writer dropped before responding".to_string())?
            .map_err(|err| err.to_string())
    }

    pub(crate) async fn begin_response(
        &self,
        exchange_id: ExchangeId,
        resp: NewResponse,
    ) -> Result<StartedResponse, String> {
        let (tx, rx) = oneshot::channel();
        self.tx
            .send(WriterCommand::BeginResponse {
                exchange_id,
                resp,
                reply: tx,
            })
            .await
            .map_err(|_| "capture writer stopped".to_string())?;
        rx.await
            .map_err(|_| "capture writer dropped before responding".to_string())?
            .map_err(|err| err.to_string())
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
                .byte_budget
                .clone()
                .acquire_many_owned(permits)
                .await
                .map_err(|_| "capture writer byte budget closed".to_string())?;
            self.tx
                .send(WriterCommand::AppendBody {
                    body_id,
                    bytes: piece,
                    _permit: permit,
                })
                .await
                .map_err(|_| "capture writer stopped".to_string())?;
        }
        Ok(())
    }

    pub(crate) async fn finish_message(&self, revision_id: RevisionId, finish: FinishMessage) {
        let _ = self
            .tx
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
            self.tx
                .send(WriterCommand::FinishExchange {
                    exchange_id,
                    finish,
                    reply: Some(tx),
                })
                .await
                .map_err(|_| "capture writer stopped".to_string())?;
            rx.await
                .map_err(|_| "capture writer dropped before commit".to_string())?
                .map_err(|err| err.to_string())
        } else {
            let _ = self
                .tx
                .send(WriterCommand::FinishExchange {
                    exchange_id,
                    finish,
                    reply: None,
                })
                .await;
            Ok(())
        }
    }
}

pub(crate) struct WriterThread {
    handle: JoinHandle<(Project, Option<String>)>,
}

impl WriterThread {
    pub(crate) fn spawn(
        session_id: u64,
        project: Project,
        max_queued_messages: usize,
        max_queued_bytes: usize,
        events: Arc<CaptureEventBus>,
        fatal_shutdown: watch::Sender<bool>,
    ) -> Result<(CaptureWriter, Self), Box<(Project, std::io::Error)>> {
        let chunk_limit = DEFAULT_BODY_CHUNK_SIZE;
        let msg_cap = max_queued_messages.max(8);
        let byte_cap = max_queued_bytes.max(chunk_limit);
        let (tx, mut rx) = mpsc::channel::<WriterCommand>(msg_cap);
        let byte_budget = Arc::new(Semaphore::new(byte_cap));
        let failed = Arc::new(AtomicBool::new(false));
        let failed_thread = failed.clone();
        let project_slot = Arc::new(Mutex::new(Some(project)));
        let thread_project = Arc::clone(&project_slot);

        let handle = match thread::Builder::new()
            .name(format!("wb-capture-writer-{session_id}"))
            .spawn(move || {
                let mut project = thread_project
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .take()
                    .expect("project slot populated before spawn");
                let project_id = project.info().id.clone();
                let mut first_error: Option<String> = None;

                let record_error =
                    |err: &ProjectError,
                     failed_flag: &AtomicBool,
                     first_error: &mut Option<String>| {
                        if first_error.is_none() {
                            let message = format!("Capture persistence error: {err}");
                            *first_error = Some(message.clone());
                            failed_flag.store(true, Ordering::Release);
                            let _ = fatal_shutdown.send(true);
                            events.push(CaptureEvent::SessionFailed {
                                session_id,
                                project_id: project_id.clone(),
                                message,
                            });
                        }
                    };

                while let Some(cmd) = rx.blocking_recv() {
                    match cmd {
                        WriterCommand::BeginConnection { spec, reply } => {
                            let res = project.begin_connection(&spec);
                            if let Err(err) = &res {
                                record_error(err, &failed_thread, &mut first_error);
                            }
                            let _ = reply.send(res);
                        }
                        WriterCommand::FinishConnection {
                            id,
                            state,
                            ended_at_ms,
                        } => {
                            if let Err(err) = project.finish_connection(id, state, ended_at_ms) {
                                // Ignore benign already-terminal races during shutdown.
                                if !matches!(err, ProjectError::InvalidState { .. }) {
                                    record_error(&err, &failed_thread, &mut first_error);
                                }
                            }
                        }
                        WriterCommand::BeginExchange { req, reply } => {
                            let res = project.begin_exchange(&req);
                            match &res {
                                Ok(started) => events.push(CaptureEvent::ExchangeRecorded {
                                    session_id,
                                    project_id: project_id.clone(),
                                    exchange_id: started.exchange_id,
                                    seq: started.seq,
                                }),
                                Err(err) => record_error(err, &failed_thread, &mut first_error),
                            }
                            let _ = reply.send(res);
                        }
                        WriterCommand::BeginResponse {
                            exchange_id,
                            resp,
                            reply,
                        } => {
                            let res = project.begin_response(exchange_id, &resp);
                            match &res {
                                Ok(_) => events.push(CaptureEvent::ExchangeUpdated {
                                    session_id,
                                    project_id: project_id.clone(),
                                    exchange_id,
                                }),
                                Err(err) => record_error(err, &failed_thread, &mut first_error),
                            }
                            let _ = reply.send(res);
                        }
                        WriterCommand::AppendBody {
                            body_id,
                            bytes,
                            _permit,
                        } => {
                            match project.append_body_bytes_with_exchange(body_id, &bytes) {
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
                                        record_error(&err, &failed_thread, &mut first_error);
                                    }
                                }
                            }
                            drop(_permit);
                        }
                        WriterCommand::FinishMessage {
                            revision_id,
                            finish,
                        } => match project.finish_message(revision_id, &finish) {
                            Ok(exchange_id) => {
                                events.push(CaptureEvent::ExchangeUpdated {
                                    session_id,
                                    project_id: project_id.clone(),
                                    exchange_id,
                                });
                            }
                            Err(err) => {
                                if !matches!(err, ProjectError::InvalidState { .. }) {
                                    record_error(&err, &failed_thread, &mut first_error);
                                }
                            }
                        },
                        WriterCommand::FinishExchange {
                            exchange_id,
                            finish,
                            reply,
                        } => {
                            let res = project.finish_exchange(exchange_id, &finish);
                            match &res {
                                Ok(()) => events.push(CaptureEvent::ExchangeUpdated {
                                    session_id,
                                    project_id: project_id.clone(),
                                    exchange_id,
                                }),
                                Err(err) => {
                                    if !matches!(err, ProjectError::InvalidState { .. }) {
                                        record_error(err, &failed_thread, &mut first_error);
                                    }
                                }
                            }
                            if let Some(reply) = reply {
                                let _ = reply.send(res);
                            }
                        }
                    }
                }

                (project, first_error)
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
            failed,
        };
        Ok((writer, Self { handle }))
    }

    pub(crate) fn join(self) -> (Project, Option<String>) {
        self.handle
            .join()
            .expect("capture writer thread panicked unexpectedly")
    }
}
