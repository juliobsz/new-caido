//! Headless core library for the HTTP inspection workbench.
//!
//! This crate owns UI-independent domain state, notifications, local project
//! storage ([`project`]), paged history browsing ([`browse`]), the shared
//! proxy engine ([`engine`], [`capture`], [`outbound`]) and the deterministic synthetic
//! release fixture ([`fixture`]), and must stay runnable in test and future
//! CLI processes with no windowing or display server.

pub mod assistant;
pub mod automation;
pub mod body_search;
pub mod browse;
pub mod capture;
pub mod engine;
pub mod export;
pub mod fixture;
pub mod https_fixture;
pub mod intercept;
pub mod net;
pub mod oast;
pub mod outbound;
pub mod project;
pub mod rules;
pub mod scope;
pub mod tools;
pub mod trust;
pub mod websocket;

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

#[cfg(any(test, feature = "test-faults"))]
pub use capture::StorageFaults;
pub use capture::{
    CaptureConfig, CaptureError, CaptureEvent, CaptureSessionInfo, CaptureStartJob,
    CaptureStartOutcome, CaptureStopJob, CaptureStopOutcome, CaptureStopReport, CaptureWake,
    DEFAULT_DRAIN_TIMEOUT, DEFAULT_LISTEN_ADDR, DEFAULT_MAX_QUEUED_BYTES,
    DEFAULT_MAX_QUEUED_MESSAGES, DEFAULT_STORAGE_STALL_TIMEOUT, INSPECTED_PROTOCOL,
    InspectionConfigError, InspectionTarget, MAX_UPSTREAM_ROOTS_FILE_BYTES, StopCause,
    UPSTREAM_TLS_HANDSHAKE_TIMEOUT, UpstreamRoots, UpstreamRootsError, UpstreamTlsConnector,
    UpstreamTlsError, UpstreamTrustCategory,
};
pub use engine::{
    Engine, EngineEvent, EngineEventRecv, EngineEvents, EngineHandle, EngineOptions,
    EngineShutdown, HookAction, HookContext, HookId, ListenerInfo, ProxyHooks, ProxySettings,
};
pub use outbound::SendMeta;
pub use project::{
    ActiveRecordsFinish, BodyAppendResult, BodyCaptureLayer, BodyChunkMeta, BodyCompleteness,
    BodyId, BodyMeta, BodyRange, ConnectionId, ConnectionRecord, ConnectionState,
    DEFAULT_BODY_CHUNK_SIZE, ErrorCategory, ExchangeDetail, ExchangeId, ExchangeState,
    ExchangeSummary, FinishExchange, FinishMessage, HeaderFidelity, HeaderField, ListOrder,
    MAX_BODY_CHUNK_SIZE, MIN_SUPPORTED_FORMAT_VERSION, MessageDirection, MessageRevision,
    MessageState, NewBody, NewConnection, NewRequest, NewResponse, PROJECT_FORMAT_VERSION, Project,
    ProjectError, ProjectId, ProjectInfo, ProjectReader, RECOVERY_INTERRUPTED_REASON, ReadStats,
    RecoveryReport, RevisionId, SCOPE_WRITE_BUSY_WAIT, ScopeError, StartedExchange,
    StartedResponse, TerminalOutcome, restore_backup,
};
pub use project::{
    Annotation, AnnotationColor, AnnotationSaved, MAX_ANNOTATION_NOTE_BYTES, StoredAnnotation,
};
pub use project::{
    CompleteExchange, CompleteResponse, DerivedRevision, ExchangeOrigin, RecordedExchange,
    ToolDocument, ToolStore, ToolStoreError,
};
pub use scope::{
    MAX_SCOPE_PATTERN_BYTES, ScopeKind, ScopeLabel, ScopeMatch, ScopePattern, ScopePatternError,
    ScopeRule, ScopeRuleId, ScopeRules,
};
pub use trust::{
    CaIdentity, CaSummary, CredentialStore, CredentialStoreError, CredentialStoreErrorKind,
    DEFAULT_CREDENTIAL_NAMESPACE, ExportFormat, ExportedCertificate, MemoryCredentialStore,
    PlatformCredentialStore, TrustAction, TrustError, TrustJob, TrustJobOutcome, TrustRefreshJob,
    TrustRefreshOutcome, TrustStatus,
};

pub use export::{
    BodyDisposition, ExportError, ExportOptions, ExportPlan, ExportPreview, ExportReceipt,
    ExportRequest, ExportSelection, HeaderDisposition, MAX_EXPORT_BODY_BYTES, MAX_EXPORT_EXCHANGES,
    TRAFFIC_EXPORT_FORMAT_ID, TRAFFIC_EXPORT_FORMAT_VERSION, TrafficExportFormat,
    is_sensitive_header, prepare_export,
};

use project::ScopeChange;

/// A project lifecycle step that blocks on disk I/O.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProjectAction {
    Create(PathBuf),
    Open(PathBuf),
    Close,
}

/// Blocking work of one project action, detached from [`WorkbenchCore`] by
/// [`WorkbenchCore::begin_project_job`] so it can run off the UI thread.
/// If a capture listener is active on the outgoing project, it is stopped,
/// drained and flushed before the project's WAL is checkpointed and closed.
#[derive(Debug)]
#[must_use = "run the job and pass its outcome to `finish_project_job`"]
pub struct ProjectJob {
    previous: Option<Project>,
    /// Running engine of the outgoing project, with the core session and
    /// engine listener IDs of the primary listener.
    engine: Option<(Engine, Option<(u64, u64)>)>,
    credential_store: Arc<dyn CredentialStore>,
    action: ProjectAction,
    /// Claim gate of the outgoing project, shut before it closes.
    claim_gate: Option<Arc<ClaimGate>>,
}

impl ProjectJob {
    /// Stops any active capture listener, closes the previously open project,
    /// then creates or opens the requested one unless that close failed.
    /// Also evaluates any recorded project CA against the configured credential
    /// store off the UI thread.
    pub fn run(self) -> ProjectJobOutcome {
        // Wait for an annotation write in flight, then refuse later ones, so
        // nothing writes to the project after its writer claim is released.
        if let Some(gate) = &self.claim_gate {
            gate.shut();
        }
        let (stopped_capture, previous) = match self.engine {
            Some((engine, primary)) => {
                let shutdown = engine.shutdown(StopCause::ProjectClosed);
                let report = primary.and_then(|(session, listener)| {
                    shutdown
                        .listener_reports
                        .iter()
                        .find(|r| r.session_id == listener)
                        .cloned()
                        .map(|mut report| {
                            report.session_id = session;
                            report
                        })
                });
                (report, Some(shutdown.project))
            }
            None => (None, self.previous),
        };
        let closed = previous.map(|project| {
            let info = project.info().clone();
            (info, project.close())
        });
        let close_failed = matches!(closed, Some((_, Err(_))));
        let opened = match &self.action {
            _ if close_failed => None,
            ProjectAction::Close => None,
            ProjectAction::Create(path) => Some(Project::create(path)),
            ProjectAction::Open(path) => Some(Project::open(path)),
        };
        let trust_status = match &opened {
            Some(Ok(project)) => {
                let identity = project.read_ca_identity().ok().flatten();
                trust::evaluate_trust_status(identity.as_ref(), self.credential_store.as_ref())
            }
            _ => TrustStatus::NoProject,
        };
        ProjectJobOutcome {
            action: self.action,
            stopped_capture,
            closed,
            opened,
            trust_status,
        }
    }
}

/// Result of [`ProjectJob::run`], applied by
/// [`WorkbenchCore::finish_project_job`].
#[derive(Debug)]
pub struct ProjectJobOutcome {
    action: ProjectAction,
    stopped_capture: Option<CaptureStopReport>,
    closed: Option<(ProjectInfo, Result<(), ProjectError>)>,
    opened: Option<Result<Project, ProjectError>>,
    trust_status: TrustStatus,
}

/// Shared between the open project and its annotation writes: open while the
/// workbench holds the project's writer claim. A [`ProjectJob`] shuts it
/// before closing the project, after any write holding it has committed.
#[derive(Debug)]
struct ClaimGate(Mutex<bool>);

impl ClaimGate {
    fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(true)))
    }

    fn shut(&self) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = false;
    }
}

/// One annotation write detached from [`WorkbenchCore`] by
/// [`WorkbenchCore::begin_save_annotation`] so it can run off the UI thread.
/// It writes through a short-lived connection of its own, so it works while
/// a capture session or trust job holds the project.
#[derive(Debug)]
#[must_use = "run the job and pass its outcome to `finish_save_annotation`"]
pub struct AnnotationJob {
    info: ProjectInfo,
    gate: Arc<ClaimGate>,
    exchange_id: ExchangeId,
    annotation: Annotation,
    fail: bool,
}

impl AnnotationJob {
    /// Commits the annotation, or reports why it could not. Blocks on disk
    /// I/O and, while the project is closing, on that close.
    pub fn run(self) -> AnnotationOutcome {
        let result = {
            let open = self.gate.0.lock().unwrap_or_else(|p| p.into_inner());
            if *open {
                Project::write_annotation_for_info(
                    &self.info,
                    self.exchange_id,
                    &self.annotation,
                    self.fail,
                )
            } else {
                Err(ProjectError::ProjectChanged {
                    expected: self.info.id.clone(),
                })
            }
        };
        AnnotationOutcome {
            project_id: self.info.id,
            exchange_id: self.exchange_id,
            requested: self.annotation,
            result,
        }
    }
}

/// Result of [`AnnotationJob::run`], applied by
/// [`WorkbenchCore::finish_save_annotation`].
#[derive(Debug)]
pub struct AnnotationOutcome {
    project_id: ProjectId,
    exchange_id: ExchangeId,
    requested: Annotation,
    result: Result<Option<StoredAnnotation>, ProjectError>,
}

impl AnnotationOutcome {
    /// The project the save was bound to.
    pub fn project_id(&self) -> &ProjectId {
        &self.project_id
    }

    pub const fn exchange_id(&self) -> ExchangeId {
        self.exchange_id
    }

    /// The annotation the save tried to store.
    pub fn requested(&self) -> &Annotation {
        &self.requested
    }
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .unwrap_or(path.as_os_str())
        .to_string_lossy()
        .into_owned()
}

/// Product working title, kept independent of repository slug per `CONTEXT.md`.
pub const APP_TITLE: &str = "HTTP inspection workbench";

/// Default upper bound on queued notifications awaiting UI consumption.
pub const DEFAULT_NOTIFICATION_CAPACITY: usize = 64;

/// Lifecycle state of the active project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProjectState {
    Closed,
    Open(ProjectInfo),
    /// A project job is running; the text describes it.
    Busy(String),
}

impl ProjectState {
    pub fn label(&self) -> String {
        match self {
            Self::Closed => "No project open".to_string(),
            Self::Open(info) => format!("{} (v{})", info.display_name(), info.format_version),
            Self::Busy(activity) => activity.clone(),
        }
    }
}

/// Lifecycle state of the local capture listener.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ListenerState {
    Stopped,
    Starting {
        session_id: u64,
        requested_addr: SocketAddr,
    },
    Listening {
        session_id: u64,
        bind_addr: SocketAddr,
    },
    Stopping {
        session_id: u64,
        bind_addr: SocketAddr,
    },
    /// The session failed on its own (storage error or stall): admission is
    /// closed and the port released, but the session still owns the project
    /// until it is stopped and its unfinished records are finalized.
    Failed {
        session_id: u64,
        bind_addr: SocketAddr,
    },
}

impl ListenerState {
    pub fn label(&self) -> String {
        match self {
            Self::Stopped => "Listener stopped".to_string(),
            Self::Starting { requested_addr, .. } => {
                format!("Starting listener on {requested_addr}…")
            }
            Self::Listening { bind_addr, .. } => format!("Listening on http://{bind_addr}"),
            Self::Stopping { bind_addr, .. } => format!("Stopping listener on {bind_addr}…"),
            Self::Failed { bind_addr, .. } => {
                format!("Listener failed; no longer accepting on {bind_addr}")
            }
        }
    }

    /// Whether the session failed and must still be stopped to finalize it.
    pub const fn is_failed(&self) -> bool {
        matches!(self, Self::Failed { .. })
    }

    pub const fn is_stopped(&self) -> bool {
        matches!(self, Self::Stopped)
    }

    pub const fn is_listening(&self) -> bool {
        matches!(self, Self::Listening { .. })
    }

    pub const fn is_transitioning(&self) -> bool {
        matches!(self, Self::Starting { .. } | Self::Stopping { .. })
    }

    pub const fn bind_addr(&self) -> Option<SocketAddr> {
        match self {
            Self::Listening { bind_addr, .. } | Self::Stopping { bind_addr, .. } => {
                Some(*bind_addr)
            }
            Self::Failed { .. } => None,
            Self::Stopped | Self::Starting { .. } => None,
        }
    }

    pub const fn session_id(&self) -> Option<u64> {
        match self {
            Self::Stopped => None,
            Self::Starting { session_id, .. }
            | Self::Listening { session_id, .. }
            | Self::Stopping { session_id, .. }
            | Self::Failed { session_id, .. } => Some(*session_id),
        }
    }
}

/// Reason the history table has no visible rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EmptyHistoryReason {
    NoCapture,
    NoMatches,
}

impl EmptyHistoryReason {
    pub const fn message(self) -> &'static str {
        match self {
            Self::NoCapture => "No capture yet.",
            Self::NoMatches => "No exchanges match the filter.",
        }
    }
}

/// Visible state of the request/response detail surface.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DetailStatus {
    Empty(EmptyHistoryReason),
}

impl DetailStatus {
    pub const fn message(self) -> &'static str {
        match self {
            Self::Empty(EmptyHistoryReason::NoCapture) => {
                "No capture yet. Recorded exchanges will appear here."
            }
            Self::Empty(EmptyHistoryReason::NoMatches) => {
                "No exchanges match the filter. Clear the filter to return to all exchanges."
            }
        }
    }
}

/// Bounded notifications emitted by the core when workbench state changes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CoreNotification {
    FilterUpdated {
        query: String,
    },
    FilterCleared,
    ProjectOpened {
        id: ProjectId,
    },
    ProjectClosed {
        id: ProjectId,
    },
    ExchangeRecorded {
        project_id: ProjectId,
        exchange_id: ExchangeId,
        seq: i64,
    },
    ExchangeUpdated {
        project_id: ProjectId,
        exchange_id: ExchangeId,
    },
    /// An exchange's note or color was committed or removed.
    AnnotationUpdated {
        project_id: ProjectId,
        exchange_id: ExchangeId,
    },
    ListenerStarted {
        session_id: u64,
        bind_addr: SocketAddr,
    },
    ListenerStopped {
        session_id: u64,
        bind_addr: SocketAddr,
    },
    ListenerFailed {
        session_id: u64,
        message: String,
    },
    TrustUpdated {
        project_id: ProjectId,
        status: TrustStatus,
    },
    /// A scope rule of the project was added, changed or removed. Re-read
    /// the rules and relabel visible summaries.
    ScopeUpdated {
        project_id: ProjectId,
    },
}

/// Result of draining queued notifications from the core.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct NotificationBatch {
    pub notifications: Vec<CoreNotification>,
    pub dropped: usize,
}

/// Immutable snapshot of baseline workbench state consumed by a UI shell.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WorkbenchSnapshot {
    pub window_title: &'static str,
    pub project: ProjectState,
    pub listener: ListenerState,
    pub listener_error: Option<String>,
    pub trust: TrustStatus,
    pub trust_busy: bool,
    pub trust_error: Option<String>,
    pub filter_query: String,
    pub exchange_count: usize,
    pub empty_history: EmptyHistoryReason,
    pub detail: DetailStatus,
    pub status_line: String,
}

/// Headless workbench core state machine.
#[derive(Debug)]
pub struct WorkbenchCore {
    project: Option<Project>,
    /// Identity of the open project, retained while `project` is loaned to an
    /// active capture session, trust mutation, or start/stop transition.
    open_project_info: Option<ProjectInfo>,
    last_recovery_report: Option<RecoveryReport>,
    pre_upgrade_backup: Option<PathBuf>,
    /// Activity of the project job in flight, if any.
    project_job: Option<String>,
    /// Claim gate of the open project, shared with its annotation writes.
    claim_gate: Option<Arc<ClaimGate>>,
    /// Activity of the annotation save in flight, if any.
    annotation_save: Option<String>,
    /// Makes the next annotation save fail inside SQLite (test faults).
    fail_next_annotation_save: bool,
    /// OS credential store used for local project CA private material.
    credential_store: Arc<dyn CredentialStore>,
    /// Current trust state of the open project's local CA.
    trust: TrustStatus,
    /// Monotonic epoch bumped whenever project or CA mutation state transitions,
    /// invalidating in-flight read-only trust refreshes started before it.
    trust_epoch: u64,
    /// Monotonic identifier of the most recently started trust refresh job so
    /// out-of-order refresh completions cannot overwrite a newer check.
    latest_trust_refresh: AtomicU64,
    /// Activity of the trust mutation job in flight, if any.
    trust_job: Option<String>,
    /// Latest actionable trust operation error, kept visible until cleared.
    trust_error: Option<String>,
    listener: ListenerState,
    /// Latest capture listener bind or runtime failure, kept visible after stop.
    listener_error: Option<String>,
    next_capture_session: u64,
    /// The shared engine, started on first network use; it owns the project
    /// while it runs.
    engine: Option<Engine>,
    /// Core session and engine listener IDs of the primary listener.
    primary: Option<(u64, u64)>,
    /// Session whose failure was already announced, so Stop does not repeat it.
    failure_reported: Option<u64>,
    /// Report of the most recently stopped capture session.
    last_stop: Option<CaptureStopReport>,
    filter_query: String,
    exchange_count: usize,
    status_line: String,
    notification_capacity: usize,
    notifications: VecDeque<CoreNotification>,
    dropped_notifications: usize,
}

impl Drop for WorkbenchCore {
    fn drop(&mut self) {
        // The project closes when its fields drop; wait for an annotation
        // write in flight and refuse later ones first.
        if let Some(gate) = &self.claim_gate {
            gate.shut();
        }
    }
}

impl Default for WorkbenchCore {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkbenchCore {
    /// Creates a new headless workbench core with default bounded notification
    /// capacity and the native OS credential store.
    pub fn new() -> Self {
        Self::with_notification_capacity_and_store(
            DEFAULT_NOTIFICATION_CAPACITY,
            Arc::new(PlatformCredentialStore::new()),
        )
    }

    /// Creates a new headless workbench core with a custom [`CredentialStore`]
    /// (for isolated test namespaces or deterministic simulated stores).
    pub fn with_credential_store(credential_store: Arc<dyn CredentialStore>) -> Self {
        Self::with_notification_capacity_and_store(DEFAULT_NOTIFICATION_CAPACITY, credential_store)
    }

    /// Creates a new headless workbench core with a bounded notification queue
    /// and the native OS credential store. A requested capacity of `0` is
    /// clamped to `1`.
    pub fn with_notification_capacity(capacity: usize) -> Self {
        Self::with_notification_capacity_and_store(
            capacity,
            Arc::new(PlatformCredentialStore::new()),
        )
    }

    /// Creates a new headless workbench core with a bounded notification queue
    /// and an explicit [`CredentialStore`].
    pub fn with_notification_capacity_and_store(
        capacity: usize,
        credential_store: Arc<dyn CredentialStore>,
    ) -> Self {
        let notification_capacity = capacity.max(1);
        Self {
            project: None,
            open_project_info: None,
            last_recovery_report: None,
            pre_upgrade_backup: None,
            project_job: None,
            claim_gate: None,
            annotation_save: None,
            fail_next_annotation_save: false,
            credential_store,
            trust: TrustStatus::NoProject,
            trust_epoch: 0,
            latest_trust_refresh: AtomicU64::new(0),
            trust_job: None,
            trust_error: None,
            listener: ListenerState::Stopped,
            listener_error: None,
            next_capture_session: 0,
            engine: None,
            primary: None,
            failure_reported: None,
            last_stop: None,
            filter_query: String::new(),
            exchange_count: 0,
            status_line: "Ready. No project open; listener stopped.".to_string(),
            notification_capacity,
            notifications: VecDeque::with_capacity(notification_capacity),
            dropped_notifications: 0,
        }
    }

    /// Returns the configured notification queue capacity.
    pub const fn notification_capacity(&self) -> usize {
        self.notification_capacity
    }

    /// Returns a point-in-time snapshot of workbench state for rendering.
    pub fn snapshot(&self) -> WorkbenchSnapshot {
        let empty_history = if self.filter_query.trim().is_empty() {
            EmptyHistoryReason::NoCapture
        } else {
            EmptyHistoryReason::NoMatches
        };
        WorkbenchSnapshot {
            window_title: APP_TITLE,
            project: self.project_state(),
            listener: self.listener.clone(),
            listener_error: self.listener_error.clone(),
            trust: self.trust.clone(),
            trust_busy: self.trust_job.is_some(),
            trust_error: self.trust_error.clone(),
            filter_query: self.filter_query.clone(),
            exchange_count: self.exchange_count,
            empty_history,
            detail: DetailStatus::Empty(empty_history),
            status_line: self.status_line.clone(),
        }
    }

    /// Returns the open project's identity, if any.
    pub fn project_info(&self) -> Option<&ProjectInfo> {
        self.open_project_info.as_ref()
    }

    /// Returns the current capture listener state.
    pub fn listener_state(&self) -> &ListenerState {
        &self.listener
    }

    /// Returns the latest listener bind or runtime failure, if any. Stays
    /// visible after the listener stops until cleared by a successful start or
    /// project close.
    pub fn listener_error(&self) -> Option<&str> {
        self.listener_error.as_deref()
    }

    /// Records a listener configuration or bind error so it stays visible in
    /// the snapshot and status line.
    pub fn record_listener_error(&mut self, err: &CaptureError) {
        let msg = err.to_string();
        self.listener_error = Some(msg.clone());
        self.status_line = msg;
    }

    /// `host:port` of each HTTPS host the running session inspects; empty
    /// when no session runs or every tunnel passes through opaquely.
    pub fn inspected_hosts(&self) -> Vec<String> {
        let (Some(engine), Some((_, listener))) = (&self.engine, self.primary) else {
            return Vec::new();
        };
        engine
            .handle()
            .listeners()
            .into_iter()
            .find(|l| l.listener_id == listener)
            .map(|l| l.inspected_hosts)
            .unwrap_or_default()
    }

    /// The running engine, if one was started for the open project.
    pub fn engine_handle(&self) -> Option<EngineHandle> {
        self.engine.as_ref().map(Engine::handle)
    }

    /// The open project's engine, starting it on first use. The engine then
    /// owns the project until it closes; core APIs keep working through it.
    pub fn engine(&mut self) -> Result<EngineHandle, ProjectError> {
        self.ensure_engine(EngineOptions::default())
    }

    fn ensure_engine(&mut self, options: EngineOptions) -> Result<EngineHandle, ProjectError> {
        if let Some(running) = self.project_job.as_ref().or(self.trust_job.as_ref()) {
            return Err(ProjectError::ActionInProgress {
                running: running.clone(),
            });
        }
        if let Some(engine) = &self.engine {
            #[cfg(any(test, feature = "test-faults"))]
            if let Some(faults) = options.faults.clone() {
                engine.set_faults(faults);
            }
            return Ok(engine.handle());
        }
        let project = self.project.take().ok_or(ProjectError::NoOpenProject)?;
        match Engine::start(project, options, Arc::clone(&self.credential_store)) {
            Ok(engine) => {
                let handle = engine.handle();
                self.engine = Some(engine);
                Ok(handle)
            }
            Err((project, err)) => {
                let path = project.info().path.clone();
                self.project = Some(project);
                Err(ProjectError::io(&path, "start the engine for", err))
            }
        }
    }

    /// Stops an engine without running listeners and takes the project back.
    fn retire_idle_engine(&mut self) -> bool {
        let Some(engine) = &self.engine else {
            return true;
        };
        if !engine.handle().listeners().is_empty() {
            return false;
        }
        let engine = self.engine.take().expect("checked above");
        let shutdown = engine.shutdown(StopCause::Stop);
        self.project = Some(shutdown.project);
        true
    }

    /// Runs `f` on the open project: directly, or on the engine's writer
    /// thread while the engine owns it.
    fn with_project<R, F>(&mut self, f: F) -> Result<R, ProjectError>
    where
        F: FnOnce(&mut Project) -> R + Send + 'static,
        R: Send + 'static,
    {
        if let Some(running) = &self.project_job {
            return Err(ProjectError::ActionInProgress {
                running: running.clone(),
            });
        }
        if let Some(running) = &self.trust_job {
            return Err(ProjectError::ActionInProgress {
                running: running.clone(),
            });
        }
        if let Some(project) = self.project.as_mut() {
            return Ok(f(project));
        }
        match &self.engine {
            Some(engine) => engine.handle().exec_blocking(f),
            None => Err(ProjectError::NoOpenProject),
        }
    }

    /// Exchanges produced by one tool (`proxy`, `replay`, …).
    pub fn list_exchanges_by_source(
        &self,
        source: &str,
        order: ListOrder,
        limit: Option<usize>,
        cursor_seq: Option<i64>,
    ) -> Result<Vec<ExchangeSummary>, ProjectError> {
        match &self.project {
            Some(project) if self.project_job.is_none() => {
                project.list_exchanges_by_source(source, order, limit, cursor_seq)
            }
            _ => self
                .open_reader()?
                .list_exchanges_by_source(source, order, limit, cursor_seq),
        }
    }

    /// Every revision (original and derived) of one exchange.
    pub fn list_revisions(
        &self,
        exchange_id: ExchangeId,
    ) -> Result<Vec<MessageRevision>, ProjectError> {
        match &self.project {
            Some(project) if self.project_job.is_none() => project.list_revisions(exchange_id),
            _ => self.open_reader()?.list_revisions(exchange_id),
        }
    }

    /// Typed JSON document store of the open project, for tool state.
    pub fn tool_store(&self) -> Result<ToolStore, ProjectError> {
        if let Some(running) = &self.project_job {
            return Err(ProjectError::ActionInProgress {
                running: running.clone(),
            });
        }
        self.open_project_info
            .as_ref()
            .map(ToolStore::for_info)
            .ok_or(ProjectError::NoOpenProject)
    }

    /// Report of the most recently stopped capture session, if any.
    pub fn last_stop_report(&self) -> Option<&CaptureStopReport> {
        self.last_stop.as_ref()
    }

    /// Whether the listener is currently starting or stopping.
    pub const fn listener_busy(&self) -> bool {
        self.listener.is_transitioning()
    }

    /// Returns the startup recovery report of the currently open project, if any.
    pub fn last_recovery_report(&self) -> Option<RecoveryReport> {
        self.last_recovery_report
    }

    /// Returns the pre-upgrade recoverable backup path if opening the current
    /// project upgraded it from an earlier format version.
    pub fn pre_upgrade_backup(&self) -> Option<&Path> {
        self.pre_upgrade_backup.as_deref()
    }

    fn project_state(&self) -> ProjectState {
        if let Some(activity) = &self.project_job {
            return ProjectState::Busy(activity.clone());
        }
        self.project_info()
            .cloned()
            .map_or(ProjectState::Closed, ProjectState::Open)
    }

    /// Whether a project job started with [`begin_project_job`] is still
    /// running.
    ///
    /// [`begin_project_job`]: Self::begin_project_job
    pub fn project_busy(&self) -> bool {
        self.project_job.is_some()
    }

    /// Whether a trust mutation job is currently running.
    pub fn trust_busy(&self) -> bool {
        self.trust_job.is_some()
    }

    /// Current local CA trust status of the open project.
    pub fn trust_status(&self) -> &TrustStatus {
        &self.trust
    }

    /// Latest actionable trust operation error, if any.
    pub fn trust_error(&self) -> Option<&str> {
        self.trust_error.as_deref()
    }

    /// Records a trust UI/export error so it remains visible in the snapshot.
    pub fn record_trust_error(&mut self, message: impl Into<String>) {
        let msg = message.into();
        self.trust_error = Some(msg.clone());
        self.status_line = msg;
    }

    /// Clears the latest trust operation error notice.
    pub fn clear_trust_error(&mut self) {
        self.trust_error = None;
    }

    /// Returns a handle to the configured credential store.
    pub fn credential_store(&self) -> &Arc<dyn CredentialStore> {
        &self.credential_store
    }

    /// Reads the open project's public local CA metadata, if configured.
    /// Works even while a capture listener is active via a read-only WAL
    /// connection.
    pub fn project_ca_identity(&self) -> Result<Option<CaIdentity>, ProjectError> {
        match &self.project {
            Some(project) if self.project_job.is_none() && self.trust_job.is_none() => {
                project.read_ca_identity()
            }
            _ => self.open_reader()?.read_ca_identity(),
        }
    }

    /// Creates a new per-project local CA identity synchronously. Refuses if
    /// the project already has a CA (use [`regenerate_project_ca`] instead).
    ///
    /// [`regenerate_project_ca`]: Self::regenerate_project_ca
    pub fn create_project_ca(&mut self) -> Result<CaIdentity, TrustError> {
        let job = self.begin_create_ca()?;
        self.finish_trust_job(job.run())
    }

    /// Explicitly regenerates (or rebinds) the open project's local CA
    /// identity synchronously. Changes the SHA-256 fingerprint and allocates a
    /// fresh OS credential reference without deleting prior references.
    pub fn regenerate_project_ca(&mut self) -> Result<CaIdentity, TrustError> {
        let job = self.begin_regenerate_ca()?;
        self.finish_trust_job(job.run())
    }

    /// Re-evaluates the open project's CA trust status against the OS
    /// credential store synchronously.
    pub fn refresh_trust_status(&mut self) -> Result<TrustStatus, TrustError> {
        let job = self.begin_refresh_trust()?;
        Ok(self.finish_trust_refresh(job.run()))
    }

    /// Begins creating the open project's local CA off the UI thread.
    pub fn begin_create_ca(&mut self) -> Result<TrustJob, TrustError> {
        self.begin_trust_job(TrustAction::Create)
    }

    /// Begins explicitly regenerating/rebinding the open project's local CA
    /// off the UI thread.
    pub fn begin_regenerate_ca(&mut self) -> Result<TrustJob, TrustError> {
        self.begin_trust_job(TrustAction::Regenerate)
    }

    fn begin_trust_job(&mut self, action: TrustAction) -> Result<TrustJob, TrustError> {
        if let Some(running) = &self.project_job {
            let err = TrustError::ActionInProgress {
                running: running.clone(),
            };
            self.trust_error = Some(err.to_string());
            self.status_line = err.to_string();
            return Err(err);
        }
        if let Some(running) = &self.trust_job {
            let err = TrustError::ActionInProgress {
                running: running.clone(),
            };
            self.trust_error = Some(err.to_string());
            self.status_line = err.to_string();
            return Err(err);
        }
        if self.listener != ListenerState::Stopped || !self.retire_idle_engine() {
            let label = if self.listener == ListenerState::Stopped {
                "A listener is running".to_string()
            } else {
                self.listener.label()
            };
            let err = TrustError::ActionInProgress {
                running: format!("{label} (stop capture first)"),
            };
            self.trust_error = Some(err.to_string());
            self.status_line = err.to_string();
            return Err(err);
        }
        let project = self.project.take().ok_or_else(|| {
            let err = TrustError::NoOpenProject;
            self.trust_error = Some(err.to_string());
            self.status_line = err.to_string();
            err
        })?;
        let activity = match action {
            TrustAction::Create => "Creating local project CA…".to_string(),
            TrustAction::Regenerate => "Regenerating local project CA…".to_string(),
        };
        self.trust_epoch = self.trust_epoch.wrapping_add(1);
        self.trust_job = Some(activity.clone());
        self.status_line = activity;
        Ok(TrustJob {
            project,
            store: Arc::clone(&self.credential_store),
            action,
        })
    }

    /// Applies the outcome of a [`TrustJob`] run off the UI thread.
    pub fn finish_trust_job(&mut self, outcome: TrustJobOutcome) -> Result<CaIdentity, TrustError> {
        self.trust_job = None;
        self.trust_epoch = self.trust_epoch.wrapping_add(1);
        let project_id = outcome.project.info().id.clone();
        self.project = Some(outcome.project);
        self.trust = outcome.status.clone();
        match outcome.result {
            Ok(identity) => {
                self.trust_error = None;
                self.status_line = match outcome.action {
                    TrustAction::Create => format!(
                        "Created local project CA #{} · SHA-256 {}. Export the public certificate to trust it in a disposable browser profile.",
                        identity.generation,
                        identity.short_fingerprint()
                    ),
                    TrustAction::Regenerate => format!(
                        "Regenerated local project CA #{} · new SHA-256 {}. Export the new public certificate and update trust in your disposable browser profile.",
                        identity.generation,
                        identity.short_fingerprint()
                    ),
                };
                self.push_notification(CoreNotification::TrustUpdated {
                    project_id,
                    status: self.trust.clone(),
                });
                Ok(identity)
            }
            Err(err) => {
                let msg = err.to_string();
                self.trust_error = Some(msg.clone());
                self.status_line = msg;
                self.push_notification(CoreNotification::TrustUpdated {
                    project_id,
                    status: self.trust.clone(),
                });
                Err(err)
            }
        }
    }

    /// Begins a read-only credential-store status check off the UI thread.
    pub fn begin_refresh_trust(&self) -> Result<TrustRefreshJob, TrustError> {
        if let Some(running) = &self.project_job {
            return Err(TrustError::ActionInProgress {
                running: running.clone(),
            });
        }
        if let Some(running) = &self.trust_job {
            return Err(TrustError::ActionInProgress {
                running: running.clone(),
            });
        }
        let info = self
            .open_project_info
            .as_ref()
            .ok_or(TrustError::NoOpenProject)?;
        let identity = self
            .project_ca_identity()
            .map_err(|source| TrustError::Storage {
                source: Box::new(source),
                credential_cleanup_error: None,
            })?;
        let refresh_id = self
            .latest_trust_refresh
            .fetch_add(1, Ordering::AcqRel)
            .wrapping_add(1);
        Ok(TrustRefreshJob {
            project_id: info.id.clone(),
            trust_epoch: self.trust_epoch,
            refresh_id,
            identity,
            store: Arc::clone(&self.credential_store),
        })
    }

    /// Applies the outcome of a [`TrustRefreshJob`], discarding stale results
    /// from an earlier project, a superseded refresh, or a trust state that has
    /// since changed (for example due to CA creation or regeneration).
    pub fn finish_trust_refresh(&mut self, outcome: TrustRefreshOutcome) -> TrustStatus {
        if self.project_job.is_some()
            || self.trust_job.is_some()
            || self.open_project_info.as_ref().map(|i| &i.id) != Some(&outcome.project_id)
            || outcome.trust_epoch != self.trust_epoch
            || outcome.refresh_id != self.latest_trust_refresh.load(Ordering::Acquire)
        {
            return self.trust.clone();
        }
        self.trust = outcome.status.clone();
        if matches!(
            self.trust,
            TrustStatus::Ready { .. } | TrustStatus::NotConfigured
        ) {
            self.trust_error = None;
        }
        self.status_line = self.trust.detail_message();
        self.push_notification(CoreNotification::TrustUpdated {
            project_id: outcome.project_id,
            status: self.trust.clone(),
        });
        self.trust.clone()
    }

    /// Exports ONLY the open project's public CA certificate to `path`.
    /// Never touches or reads private key material.
    pub fn export_project_ca_certificate(
        &self,
        path: impl AsRef<Path>,
        format: ExportFormat,
    ) -> Result<ExportedCertificate, TrustError> {
        if let Some(running) = &self.project_job {
            return Err(TrustError::ActionInProgress {
                running: running.clone(),
            });
        }
        if self.open_project_info.is_none() {
            return Err(TrustError::NoOpenProject);
        }
        let identity = self
            .project_ca_identity()
            .map_err(|source| TrustError::Storage {
                source: Box::new(source),
                credential_cleanup_error: None,
            })?;
        trust::export_ca_certificate(identity.as_ref(), path, format)
    }

    /// Causes the next SQLite `project_ca` write to fail before commit, for
    /// deterministic partial-failure rollback tests.
    #[cfg(any(test, feature = "test-faults"))]
    pub fn fail_next_ca_store_for_test(&mut self) -> Result<(), ProjectError> {
        self.with_project(|p| p.fail_next_ca_store_for_test())
    }

    /// Starts one explicit loopback HTTP/1.1 capture listener for the open
    /// project. Blocks on socket bind and runtime init; a UI runs the same
    /// steps through [`begin_start_capture`](Self::begin_start_capture).
    pub fn start_capture(
        &mut self,
        config: CaptureConfig,
    ) -> Result<CaptureSessionInfo, CaptureError> {
        let job = self.begin_start_capture(config)?;
        self.finish_start_capture(job.run())
    }

    /// Stops the active capture listener, drains/cancels active streams,
    /// flushes committed writes, and releases the bound port while keeping the
    /// project open. Returns `None` if the listener was already stopped.
    pub fn stop_capture(&mut self) -> Result<Option<CaptureStopReport>, CaptureError> {
        let Some(job) = self.begin_stop_capture()? else {
            return Ok(None);
        };
        Ok(Some(self.finish_stop_capture(job.run())))
    }

    /// Begins starting an explicit loopback HTTP/1.1 listener off the UI
    /// thread. Run the returned job in the background and apply its outcome
    /// with [`finish_start_capture`](Self::finish_start_capture).
    pub fn begin_start_capture(
        &mut self,
        config: CaptureConfig,
    ) -> Result<CaptureStartJob, CaptureError> {
        if let Some(running) = &self.project_job {
            return Err(CaptureError::ProjectActionInProgress {
                running: running.clone(),
            });
        }
        if let Some(running) = &self.trust_job {
            return Err(CaptureError::ProjectActionInProgress {
                running: running.clone(),
            });
        }
        if self.open_project_info.is_none() {
            let err = CaptureError::NoOpenProject;
            self.listener_error = Some(err.to_string());
            self.status_line = err.to_string();
            return Err(err);
        }
        match &self.listener {
            ListenerState::Listening { bind_addr, .. } => {
                return Err(CaptureError::AlreadyRunning {
                    bind_addr: *bind_addr,
                });
            }
            ListenerState::Starting { .. } => {
                return Err(CaptureError::TransitionInProgress { state: "starting" });
            }
            ListenerState::Stopping { .. } => {
                return Err(CaptureError::TransitionInProgress { state: "stopping" });
            }
            ListenerState::Failed { .. } => {
                return Err(CaptureError::TransitionInProgress {
                    state: "failed; stop it first",
                });
            }
            ListenerState::Stopped => {}
        }
        if let Err(err) = config.validate() {
            let msg = err.to_string();
            self.listener_error = Some(msg.clone());
            self.status_line = msg;
            return Err(err);
        }
        let engine = self
            .ensure_engine(EngineOptions::from_capture(&config))
            .map_err(|err| match err {
                ProjectError::NoOpenProject => CaptureError::NoOpenProject,
                ProjectError::ActionInProgress { running } => {
                    CaptureError::ProjectActionInProgress { running }
                }
                other => CaptureError::RuntimeInit {
                    source: std::io::Error::other(other.to_string()),
                },
            })?;
        self.next_capture_session = self.next_capture_session.saturating_add(1);
        let session_id = self.next_capture_session;
        self.listener = ListenerState::Starting {
            session_id,
            requested_addr: config.bind_addr,
        };
        self.status_line = format!("Starting HTTP/1.1 listener on {}…", config.bind_addr);
        Ok(CaptureStartJob { engine, config })
    }

    /// Applies the outcome of a [`CaptureStartJob`]. On bind failure, restores
    /// project ownership, returns the listener to [`ListenerState::Stopped`],
    /// and retains the actionable error in [`listener_error`](Self::listener_error).
    pub fn finish_start_capture(
        &mut self,
        outcome: CaptureStartOutcome,
    ) -> Result<CaptureSessionInfo, CaptureError> {
        let session_id = self
            .listener
            .session_id()
            .unwrap_or(self.next_capture_session);
        match outcome.result {
            Ok(listener) => {
                let info = CaptureSessionInfo {
                    session_id,
                    project_id: outcome.project_id,
                    bind_addr: listener.bind_addr,
                    inspected_hosts: listener.inspected_hosts,
                };
                self.primary = Some((session_id, listener.listener_id));
                self.listener = ListenerState::Listening {
                    session_id,
                    bind_addr: info.bind_addr,
                };
                self.listener_error = None;
                self.status_line = format!(
                    "Listening on http://{} (HTTP/1.1 loopback proxy).",
                    info.bind_addr
                );
                self.push_notification(CoreNotification::ListenerStarted {
                    session_id: info.session_id,
                    bind_addr: info.bind_addr,
                });
                Ok(info)
            }
            Err(err) => {
                self.listener = ListenerState::Stopped;
                let msg = err.to_string();
                self.listener_error = Some(msg.clone());
                self.status_line = msg.clone();
                self.push_notification(CoreNotification::ListenerFailed {
                    session_id,
                    message: msg,
                });
                Err(err)
            }
        }
    }

    /// Begins stopping the active capture listener off the UI thread. Returns
    /// `Ok(None)` if the listener is already stopped.
    pub fn begin_stop_capture(&mut self) -> Result<Option<CaptureStopJob>, CaptureError> {
        if let Some(running) = &self.project_job {
            return Err(CaptureError::ProjectActionInProgress {
                running: running.clone(),
            });
        }
        if let Some(running) = &self.trust_job {
            return Err(CaptureError::ProjectActionInProgress {
                running: running.clone(),
            });
        }
        match &self.listener {
            ListenerState::Stopped => Ok(None),
            ListenerState::Starting { .. } => {
                Err(CaptureError::TransitionInProgress { state: "starting" })
            }
            ListenerState::Stopping { .. } => {
                Err(CaptureError::TransitionInProgress { state: "stopping" })
            }
            ListenerState::Listening {
                session_id,
                bind_addr,
            }
            | ListenerState::Failed {
                session_id,
                bind_addr,
            } => {
                let session_id = *session_id;
                let bind_addr = *bind_addr;
                let _ = self.poll_capture_events();
                let (_, listener_id) = self
                    .primary
                    .take()
                    .expect("listening or failed state has a primary listener");
                let engine = self
                    .engine
                    .as_ref()
                    .expect("a listening core owns an engine")
                    .handle();
                // After a storage failure the engine is retired with the
                // listener; the next start gets a fresh writer.
                let retire = if engine.storage_failed() {
                    self.engine.take()
                } else {
                    None
                };
                self.listener = ListenerState::Stopping {
                    session_id,
                    bind_addr,
                };
                self.status_line = format!("Stopping HTTP/1.1 listener on {bind_addr}…");
                Ok(Some(CaptureStopJob {
                    engine,
                    listener_id,
                    bind_addr,
                    retire,
                }))
            }
        }
    }

    /// Applies the outcome of a [`CaptureStopJob`], restoring direct project
    /// ownership, refreshing the exchange count, and keeping any write error
    /// visible.
    pub fn finish_stop_capture(&mut self, outcome: CaptureStopOutcome) -> CaptureStopReport {
        let CaptureStopOutcome {
            mut report,
            retired,
        } = outcome;
        if let Some(session_id) = self.listener.session_id() {
            report.session_id = session_id;
        }
        if let Some(retired) = retired {
            if report.write_error.is_none() {
                report.write_error = retired.write_error.clone();
            }
            self.project = Some(retired.project);
        }
        if let Ok(count) = self.exchange_count() {
            self.exchange_count = count;
        }
        self.listener = ListenerState::Stopped;
        self.apply_stop_report(&report);
        self.status_line = match report.notice() {
            Some(notice) => notice,
            None => format!("Stopped listener on http://{}.", report.bind_addr),
        };
        report
    }

    /// Records a finished session: keeps an unclean-stop notice visible,
    /// announces a storage failure once, and emits `ListenerStopped`.
    fn apply_stop_report(&mut self, report: &CaptureStopReport) {
        if let Some(notice) = report.notice() {
            self.listener_error = Some(notice);
        }
        if let Some(err) = &report.write_error
            && self.failure_reported != Some(report.session_id)
        {
            self.push_notification(CoreNotification::ListenerFailed {
                session_id: report.session_id,
                message: err.clone(),
            });
        }
        self.failure_reported = None;
        self.push_notification(CoreNotification::ListenerStopped {
            session_id: report.session_id,
            bind_addr: report.bind_addr,
        });
        self.last_stop = Some(report.clone());
    }

    /// Takes the coalescing wake handle for the currently active capture
    /// session so a UI can wait for committed updates without polling.
    pub fn take_capture_wake(&mut self) -> Option<CaptureWake> {
        self.engine.as_ref().map(|engine| engine.handle().wake())
    }

    /// Drains committed capture events from the active session into core
    /// notifications, ignoring any late event from a previous session or
    /// project. Returns whether any events arrived.
    pub fn poll_capture_events(&mut self) -> bool {
        let Some(engine) = self.engine.as_ref().map(Engine::handle) else {
            return false;
        };
        let expected_project = engine.project_id().clone();
        let storage_failed = engine.storage_failed();
        let (events, dropped) = engine.drain_events();
        let primary_session = self.primary.map(|(session, _)| session);
        if storage_failed
            && let ListenerState::Listening {
                session_id,
                bind_addr,
            } = self.listener
        {
            self.listener = ListenerState::Failed {
                session_id,
                bind_addr,
            };
        }
        if events.is_empty() && dropped == 0 {
            return storage_failed
                && primary_session.is_some()
                && self.failure_reported != primary_session;
        }
        let mut saw_recorded = false;
        for event in events {
            match event {
                EngineEvent::ExchangeRecorded {
                    project_id,
                    exchange_id,
                    seq,
                    ..
                } if project_id == expected_project => {
                    saw_recorded = true;
                    self.exchange_count = self.exchange_count.saturating_add(1);
                    self.push_notification(CoreNotification::ExchangeRecorded {
                        project_id,
                        exchange_id,
                        seq,
                    });
                }
                EngineEvent::ExchangeUpdated {
                    project_id,
                    exchange_id,
                } if project_id == expected_project => {
                    self.push_notification(CoreNotification::ExchangeUpdated {
                        project_id,
                        exchange_id,
                    });
                }
                EngineEvent::StorageFailed {
                    project_id,
                    message,
                } if project_id == expected_project => {
                    self.listener_error = Some(message.clone());
                    self.status_line = message.clone();
                    if let Some(session_id) = primary_session
                        && self.failure_reported != Some(session_id)
                    {
                        self.failure_reported = Some(session_id);
                        self.push_notification(CoreNotification::ListenerFailed {
                            session_id,
                            message,
                        });
                    }
                }
                _ => {
                    // Listener transitions of non-primary listeners and late
                    // events are not core notifications.
                }
            }
        }
        if dropped > 0 {
            self.dropped_notifications = self.dropped_notifications.saturating_add(dropped);
            if !saw_recorded && let Ok(count) = self.exchange_count() {
                self.exchange_count = count;
            }
        }
        true
    }

    /// Creates a schema v1 project at `path` and makes it the open project.
    /// An already open project is closed first. Blocks on disk I/O; a UI runs
    /// the same steps through [`begin_project_job`](Self::begin_project_job).
    pub fn create_project(&mut self, path: impl AsRef<Path>) -> Result<ProjectInfo, ProjectError> {
        self.run_project_job(ProjectAction::Create(path.as_ref().to_path_buf()))
            .map(|info| info.expect("a successful create opens a project"))
    }

    /// Opens an existing project at `path` and makes it the open project.
    /// An already open project is closed first. Blocks on disk I/O.
    pub fn open_project(&mut self, path: impl AsRef<Path>) -> Result<ProjectInfo, ProjectError> {
        self.run_project_job(ProjectAction::Open(path.as_ref().to_path_buf()))
            .map(|info| info.expect("a successful open opens a project"))
    }

    /// Closes the open project and releases its writer claim. Returns the
    /// closed project's identity, or `None` when no project was open. Blocks
    /// on disk I/O: closing checkpoints the WAL.
    pub fn close_project(&mut self) -> Result<Option<ProjectInfo>, ProjectError> {
        self.run_project_job(ProjectAction::Close)
    }

    fn run_project_job(
        &mut self,
        action: ProjectAction,
    ) -> Result<Option<ProjectInfo>, ProjectError> {
        let job = self.begin_project_job(action)?;
        self.finish_project_job(job.run())
    }

    /// Starts a project action without blocking. The returned job owns the
    /// open project (and any active capture listener, which it stops and
    /// flushes before closing); run it on a background thread and pass its
    /// outcome to [`finish_project_job`](Self::finish_project_job). Until
    /// then the snapshot reports [`ProjectState::Busy`] and further project
    /// actions are refused with [`ProjectError::ActionInProgress`].
    pub fn begin_project_job(&mut self, action: ProjectAction) -> Result<ProjectJob, ProjectError> {
        if let Some(running) = &self.project_job {
            let err = ProjectError::ActionInProgress {
                running: running.clone(),
            };
            self.status_line = err.to_string();
            return Err(err);
        }
        if let Some(running) = &self.trust_job {
            let err = ProjectError::ActionInProgress {
                running: running.clone(),
            };
            self.status_line = err.to_string();
            return Err(err);
        }
        if self.listener.is_transitioning() {
            let err = ProjectError::ActionInProgress {
                running: self.listener.label(),
            };
            self.status_line = err.to_string();
            return Err(err);
        }
        let open = self.project_info();
        let activity = match &action {
            ProjectAction::Create(path) => format!("Creating {}…", file_name(path)),
            ProjectAction::Open(path) => format!("Opening {}…", file_name(path)),
            ProjectAction::Close => match open {
                Some(info) => format!("Closing {}…", info.display_name()),
                None => "Closing…".to_string(),
            },
        };
        if self.open_project_info.is_some() || !matches!(action, ProjectAction::Close) {
            self.status_line = activity.clone();
        }
        let primary = self.primary.take();
        if let (Some(_), Some(session_id), Some(bind_addr)) = (
            primary,
            self.listener.session_id(),
            self.listener.bind_addr(),
        ) {
            self.listener = ListenerState::Stopping {
                session_id,
                bind_addr,
            };
        }
        let engine = self.engine.take().map(|engine| (engine, primary));
        self.project_job = Some(activity);
        self.open_project_info = None;
        self.last_recovery_report = None;
        self.pre_upgrade_backup = None;
        self.trust = TrustStatus::NoProject;
        self.trust_epoch = self.trust_epoch.wrapping_add(1);
        self.trust_error = None;
        self.exchange_count = 0;
        Ok(ProjectJob {
            previous: self.project.take(),
            engine,
            credential_store: Arc::clone(&self.credential_store),
            action,
            claim_gate: self.claim_gate.take(),
        })
    }

    /// Applies the outcome of a job from [`begin_project_job`]. Returns the
    /// identity of the opened project, or for [`ProjectAction::Close`] of the
    /// closed one (`None` if nothing was open).
    ///
    /// [`begin_project_job`]: Self::begin_project_job
    pub fn finish_project_job(
        &mut self,
        outcome: ProjectJobOutcome,
    ) -> Result<Option<ProjectInfo>, ProjectError> {
        self.project_job = None;
        self.trust_epoch = self.trust_epoch.wrapping_add(1);
        let ProjectJobOutcome {
            action,
            stopped_capture,
            closed,
            opened,
            trust_status,
        } = outcome;
        // An unclean stop of the outgoing session stays visible after the
        // project closes or switches; anything older is cleared.
        let mut stop_notice = None;
        if let Some(report) = stopped_capture {
            self.listener = ListenerState::Stopped;
            self.listener_error = None;
            self.apply_stop_report(&report);
            stop_notice = report.notice();
        } else if closed.is_some() {
            self.listener_error = None;
        }
        let mut closed_info = None;
        if let Some((info, result)) = closed {
            self.push_notification(CoreNotification::ProjectClosed {
                id: info.id.clone(),
            });
            if let Err(err) = result {
                self.status_line = format!(
                    "Closed project {} with an error: {err}",
                    info.display_name()
                );
                return Err(err);
            }
            self.status_line = match &stop_notice {
                Some(notice) => format!("Closed project {}. {notice}", info.display_name()),
                None => format!("Closed project {}.", info.display_name()),
            };
            closed_info = Some(info);
        }
        let verb = match action {
            ProjectAction::Close => return Ok(closed_info),
            ProjectAction::Create(_) => "create",
            ProjectAction::Open(_) => "open",
        };
        match opened.expect("create and open jobs report a result") {
            Ok(project) => {
                let info = project.info().clone();
                let count = project.exchange_count().unwrap_or(0);
                let recovery = project.recovery_report();
                let backup = project.pre_upgrade_backup().map(Path::to_path_buf);
                self.status_line = if recovery.recovered_any() {
                    format!(
                        "{} project {} · ID {} · format v{} · recovered {} interrupted exchange(s)",
                        if verb == "create" {
                            "Created"
                        } else {
                            "Opened"
                        },
                        info.display_name(),
                        info.id.short(),
                        info.format_version,
                        recovery.exchanges_interrupted,
                    )
                } else {
                    format!(
                        "{} project {} · ID {} · format v{}",
                        if verb == "create" {
                            "Created"
                        } else {
                            "Opened"
                        },
                        info.display_name(),
                        info.id.short(),
                        info.format_version,
                    )
                };
                self.push_notification(CoreNotification::ProjectOpened {
                    id: info.id.clone(),
                });
                self.push_notification(CoreNotification::TrustUpdated {
                    project_id: info.id.clone(),
                    status: trust_status.clone(),
                });
                self.exchange_count = count;
                self.open_project_info = Some(info.clone());
                self.last_recovery_report = Some(recovery);
                self.pre_upgrade_backup = backup;
                self.trust = trust_status;
                self.trust_error = None;
                self.listener_error = stop_notice;
                self.project = Some(project);
                self.claim_gate = Some(ClaimGate::new());
                Ok(Some(info))
            }
            Err(err) => {
                self.exchange_count = 0;
                self.status_line = format!("Could not {verb} project: {err}");
                Err(err)
            }
        }
    }

    /// Opens a separate read-only WAL connection to the active project for
    /// concurrent snapshot reads (ADR 0002). Works even while capture owns the
    /// project writer.
    pub fn open_reader(&self) -> Result<ProjectReader, ProjectError> {
        if let Some(running) = &self.project_job {
            return Err(ProjectError::ActionInProgress {
                running: running.clone(),
            });
        }
        let info = self
            .open_project_info
            .as_ref()
            .ok_or(ProjectError::NoOpenProject)?;
        Project::open_reader_for_info(info)
    }

    /// Starts a new active connection record in the open project.
    pub fn begin_connection(&mut self, spec: &NewConnection) -> Result<ConnectionId, ProjectError> {
        let spec = spec.clone();
        self.with_project(move |p| p.begin_connection(&spec))?
    }

    /// Finalizes an active connection record in the open project.
    pub fn finish_connection(
        &mut self,
        id: ConnectionId,
        state: ConnectionState,
        ended_at_ms: Option<i64>,
    ) -> Result<(), ProjectError> {
        self.with_project(move |p| p.finish_connection(id, state, ended_at_ms))?
    }

    /// Starts a new exchange with its request metadata, ordered headers and
    /// optional streaming request body, emitting a bounded notification after commit.
    pub fn begin_exchange(&mut self, req: &NewRequest) -> Result<StartedExchange, ProjectError> {
        let req = req.clone();
        let (project_id, started) =
            self.with_project(move |p| (p.info().id.clone(), p.begin_exchange(&req)))?;
        let started = started?;
        self.exchange_count = self.exchange_count.saturating_add(1);
        self.push_notification(CoreNotification::ExchangeRecorded {
            project_id,
            exchange_id: started.exchange_id,
            seq: started.seq,
        });
        Ok(started)
    }

    /// Records response metadata, ordered headers and optional streaming
    /// response body on an active exchange in the open project.
    pub fn begin_response(
        &mut self,
        exchange_id: ExchangeId,
        resp: &NewResponse,
    ) -> Result<StartedResponse, ProjectError> {
        let resp = resp.clone();
        let (project_id, started) = self
            .with_project(move |p| (p.info().id.clone(), p.begin_response(exchange_id, &resp)))?;
        let started = started?;
        self.push_notification(CoreNotification::ExchangeUpdated {
            project_id,
            exchange_id,
        });
        Ok(started)
    }

    /// Atomically appends immutable body bytes in bounded contiguous chunks and
    /// advances the committed length in one transaction.
    pub fn append_body_bytes(
        &mut self,
        body_id: BodyId,
        bytes: &[u8],
    ) -> Result<BodyAppendResult, ProjectError> {
        let bytes = bytes.to_vec();
        let (project_id, appended) = self.with_project(move |p| {
            (
                p.info().id.clone(),
                p.append_body_bytes_with_exchange(body_id, &bytes),
            )
        })?;
        let (result, exchange_id) = appended?;
        if let Some(exchange_id) = exchange_id {
            self.push_notification(CoreNotification::ExchangeUpdated {
                project_id,
                exchange_id,
            });
        }
        Ok(result)
    }

    /// Finalizes an active message revision and its active body (if any) with a
    /// terminal outcome.
    pub fn finish_message(
        &mut self,
        revision_id: RevisionId,
        finish: &FinishMessage,
    ) -> Result<ExchangeId, ProjectError> {
        let finish = finish.clone();
        let (project_id, finished) = self
            .with_project(move |p| (p.info().id.clone(), p.finish_message(revision_id, &finish)))?;
        let exchange_id = finished?;
        self.push_notification(CoreNotification::ExchangeUpdated {
            project_id,
            exchange_id,
        });
        Ok(exchange_id)
    }

    /// Finalizes an active exchange with a terminal outcome.
    pub fn finish_exchange(
        &mut self,
        exchange_id: ExchangeId,
        finish: &FinishExchange,
    ) -> Result<(), ProjectError> {
        let finish = finish.clone();
        let (project_id, finished) = self.with_project(move |p| {
            (p.info().id.clone(), p.finish_exchange(exchange_id, &finish))
        })?;
        finished?;
        self.push_notification(CoreNotification::ExchangeUpdated {
            project_id,
            exchange_id,
        });
        Ok(())
    }

    /// Returns the number of exchanges stored in the open project.
    pub fn exchange_count(&self) -> Result<usize, ProjectError> {
        match &self.project {
            Some(project) if self.project_job.is_none() => project.exchange_count(),
            _ => self.open_reader()?.exchange_count(),
        }
    }

    /// Reads one connection record from the open project.
    pub fn read_connection(&self, id: ConnectionId) -> Result<ConnectionRecord, ProjectError> {
        match &self.project {
            Some(project) if self.project_job.is_none() => project.read_connection(id),
            _ => self.open_reader()?.read_connection(id),
        }
    }

    /// Lists exchange summaries ordered by monotonic insertion sequence.
    pub fn list_exchanges(
        &self,
        order: ListOrder,
        limit: Option<usize>,
        cursor_seq: Option<i64>,
    ) -> Result<Vec<ExchangeSummary>, ProjectError> {
        match &self.project {
            Some(project) if self.project_job.is_none() => {
                project.list_exchanges(order, limit, cursor_seq)
            }
            _ => self.open_reader()?.list_exchanges(order, limit, cursor_seq),
        }
    }

    /// Reads exchange metadata, request revision and optional response revision
    /// without loading body chunk bytes.
    pub fn read_exchange(&self, exchange_id: ExchangeId) -> Result<ExchangeDetail, ProjectError> {
        match &self.project {
            Some(project) if self.project_job.is_none() => project.read_exchange(exchange_id),
            _ => self.open_reader()?.read_exchange(exchange_id),
        }
    }

    /// Reads body metadata independently of its chunk bytes.
    pub fn read_body_meta(&self, body_id: BodyId) -> Result<BodyMeta, ProjectError> {
        match &self.project {
            Some(project) if self.project_job.is_none() => project.read_body_meta(body_id),
            _ => self.open_reader()?.read_body_meta(body_id),
        }
    }

    /// Lists chunk offsets and lengths for a body without reading chunk bytes.
    pub fn list_body_chunks(&self, body_id: BodyId) -> Result<Vec<BodyChunkMeta>, ProjectError> {
        match &self.project {
            Some(project) if self.project_job.is_none() => project.list_body_chunks(body_id),
            _ => self.open_reader()?.list_body_chunks(body_id),
        }
    }

    /// Reads an ordered byte range `[offset, offset + len)` clamped to the
    /// committed length, reporting available length and completeness.
    pub fn read_body_range(
        &self,
        body_id: BodyId,
        offset: u64,
        len: usize,
    ) -> Result<BodyRange, ProjectError> {
        match &self.project {
            Some(project) if self.project_job.is_none() => {
                project.read_body_range(body_id, offset, len)
            }
            _ => self.open_reader()?.read_body_range(body_id, offset, len),
        }
    }

    /// Reads the committed annotation of one exchange in the open project.
    pub fn read_annotation(
        &self,
        exchange_id: ExchangeId,
    ) -> Result<Option<StoredAnnotation>, ProjectError> {
        match &self.project {
            Some(project) if self.project_job.is_none() => project.read_annotation(exchange_id),
            _ => self.open_reader()?.read_annotation(exchange_id),
        }
    }

    /// Whether an annotation save is in flight.
    pub const fn annotation_busy(&self) -> bool {
        self.annotation_save.is_some()
    }

    /// Starts saving the note and color of an exchange without blocking; an
    /// empty annotation removes the stored one. The save is bound to
    /// `project_id`: it is refused with [`ProjectError::ProjectChanged`]
    /// unless that project is open now, and the job writes nothing if the
    /// project closes before it runs. One save runs at a time; another is
    /// refused with [`ProjectError::ActionInProgress`]. Works while a capture
    /// listener or trust job holds the project. Run the job on a background
    /// thread and pass its outcome to
    /// [`finish_save_annotation`](Self::finish_save_annotation).
    pub fn begin_save_annotation(
        &mut self,
        project_id: &ProjectId,
        exchange_id: ExchangeId,
        annotation: Annotation,
    ) -> Result<AnnotationJob, ProjectError> {
        let (Some(info), Some(gate)) = (&self.open_project_info, &self.claim_gate) else {
            return Err(ProjectError::ProjectChanged {
                expected: project_id.clone(),
            });
        };
        if &info.id != project_id || self.project_job.is_some() {
            return Err(ProjectError::ProjectChanged {
                expected: project_id.clone(),
            });
        }
        if let Some(running) = &self.annotation_save {
            return Err(ProjectError::ActionInProgress {
                running: running.clone(),
            });
        }
        if annotation.note.len() > MAX_ANNOTATION_NOTE_BYTES {
            return Err(ProjectError::InvalidArgument {
                reason: "the note is longer than 64 KiB",
            });
        }
        self.annotation_save = Some(format!("Saving the annotation of exchange {exchange_id}…"));
        Ok(AnnotationJob {
            info: info.clone(),
            gate: Arc::clone(gate),
            exchange_id,
            annotation,
            fail: std::mem::take(&mut self.fail_next_annotation_save),
        })
    }

    /// Applies the outcome of a job from
    /// [`begin_save_annotation`](Self::begin_save_annotation). `Ok` means the
    /// write committed to the project named in the acknowledgement, which may
    /// have closed since. An error means nothing was written.
    pub fn finish_save_annotation(
        &mut self,
        outcome: AnnotationOutcome,
    ) -> Result<AnnotationSaved, ProjectError> {
        self.annotation_save = None;
        let AnnotationOutcome {
            project_id,
            exchange_id,
            requested: _,
            result,
        } = outcome;
        match result {
            Ok(stored) => {
                self.status_line = if stored.is_some() {
                    format!("Saved the annotation of exchange {exchange_id}.")
                } else {
                    format!("Removed the annotation of exchange {exchange_id}.")
                };
                self.push_notification(CoreNotification::AnnotationUpdated {
                    project_id: project_id.clone(),
                    exchange_id,
                });
                Ok(AnnotationSaved {
                    project_id,
                    exchange_id,
                    stored,
                })
            }
            Err(err) => {
                self.status_line =
                    format!("Could not save the annotation of exchange {exchange_id}: {err}");
                Err(err)
            }
        }
    }

    /// Saves an annotation and waits for the commit. Blocks on disk I/O; a UI
    /// runs the same steps through
    /// [`begin_save_annotation`](Self::begin_save_annotation).
    pub fn save_annotation(
        &mut self,
        project_id: &ProjectId,
        exchange_id: ExchangeId,
        annotation: Annotation,
    ) -> Result<AnnotationSaved, ProjectError> {
        let job = self.begin_save_annotation(project_id, exchange_id, annotation)?;
        self.finish_save_annotation(job.run())
    }

    /// Makes SQLite refuse the next annotation save, for failure tests.
    #[cfg(any(test, feature = "test-faults"))]
    pub fn fail_next_annotation_save_for_test(&mut self) {
        self.fail_next_annotation_save = true;
    }

    pub fn saved_history_filters(
        &mut self,
    ) -> Result<Vec<project::SavedHistoryFilter>, ProjectError> {
        self.with_project(|p| p.saved_history_filters())?
    }

    pub fn save_history_filter(
        &mut self,
        name: &str,
        query: &str,
    ) -> Result<project::SavedHistoryFilter, project::SavedFilterError> {
        let (name, query) = (name.to_string(), query.to_string());
        self.with_project(move |p| p.save_history_filter(&name, &query))?
    }

    pub fn remove_history_filter(&mut self, name: &str) -> Result<(), project::SavedFilterError> {
        let name = name.to_string();
        self.with_project(move |p| p.remove_history_filter(&name))?
    }

    /// Updates the history filter text and returns the resulting snapshot.
    pub fn set_filter(&mut self, query: impl Into<String>) -> WorkbenchSnapshot {
        let query = query.into();
        if query == self.filter_query {
            return self.snapshot();
        }
        self.filter_query = query;
        let trimmed = self.filter_query.trim();
        if trimmed.is_empty() {
            self.status_line = "Filter cleared. No capture yet.".to_string();
            self.push_notification(CoreNotification::FilterCleared);
        } else {
            self.status_line = format!("Filter active: {trimmed} (0 matching exchanges)");
            self.push_notification(CoreNotification::FilterUpdated {
                query: trimmed.to_string(),
            });
        }
        self.snapshot()
    }

    /// Clears the history filter and returns the resulting snapshot.
    pub fn clear_filter(&mut self) -> WorkbenchSnapshot {
        self.set_filter("")
    }

    /// Reads the open project's scope rules, compiled for labelling
    /// summaries. Works while capture holds the project writer. Reads no
    /// exchange rows or bodies.
    pub fn scope_rules(&self) -> Result<ScopeRules, ProjectError> {
        let rules = match &self.project {
            Some(project) if self.project_job.is_none() => project.scope_rules()?,
            _ => self.open_reader()?.scope_rules()?,
        };
        Ok(ScopeRules::new(rules))
    }

    /// Adds a scope rule to `project_id`, which must be the open project.
    /// Refused with [`ScopeError::Duplicate`] when a rule already has the
    /// same canonical pattern. Works while capture holds the project writer.
    ///
    /// Scope edits are synchronous and meant for the UI thread: when another
    /// writer holds the project for longer than [`SCOPE_WRITE_BUSY_WAIT`],
    /// they return [`ScopeError::Busy`] instead of blocking, write nothing,
    /// and can be retried unchanged. The same applies to
    /// [`update_scope_rule`](Self::update_scope_rule) and
    /// [`remove_scope_rule`](Self::remove_scope_rule).
    pub fn add_scope_rule(
        &mut self,
        project_id: &ProjectId,
        kind: ScopeKind,
        pattern: &str,
    ) -> Result<ScopeRule, ScopeError> {
        let change = ScopeChange::Add {
            kind,
            pattern: pattern.to_string(),
        };
        let rule = self
            .apply_scope_change(project_id, &change)?
            .expect("an added rule is stored");
        self.status_line = format!(
            "Added {} rule {}.",
            kind.label().to_lowercase(),
            rule.pattern
        );
        Ok(rule)
    }

    /// Changes the kind and pattern of an existing scope rule.
    pub fn update_scope_rule(
        &mut self,
        project_id: &ProjectId,
        id: ScopeRuleId,
        kind: ScopeKind,
        pattern: &str,
    ) -> Result<ScopeRule, ScopeError> {
        let change = ScopeChange::Update {
            id,
            kind,
            pattern: pattern.to_string(),
        };
        let rule = self
            .apply_scope_change(project_id, &change)?
            .expect("an updated rule is stored");
        self.status_line = format!(
            "Changed scope rule to {} {}.",
            kind.label().to_lowercase(),
            rule.pattern
        );
        Ok(rule)
    }

    /// Removes a scope rule. Exchanges it labelled become unlabelled unless
    /// another rule matches them.
    pub fn remove_scope_rule(
        &mut self,
        project_id: &ProjectId,
        id: ScopeRuleId,
    ) -> Result<(), ScopeError> {
        self.apply_scope_change(project_id, &ScopeChange::Remove { id })?;
        self.status_line = "Removed scope rule.".to_string();
        Ok(())
    }

    fn apply_scope_change(
        &mut self,
        project_id: &ProjectId,
        change: &ScopeChange,
    ) -> Result<Option<ScopeRule>, ScopeError> {
        let changed = || ScopeError::ProjectChanged {
            expected: project_id.clone(),
        };
        if self.project_job.is_some() {
            return Err(changed());
        }
        let info = match &self.open_project_info {
            Some(info) if &info.id == project_id => info.clone(),
            _ => return Err(changed()),
        };
        // The open project's writer claim is held either here or by the job
        // that borrowed the project (capture, trust, listener transition).
        let result = match self.project.as_mut() {
            Some(project) => project.apply_scope_change(change),
            None => Project::apply_scope_change_for_info(&info, change),
        };
        match result {
            Ok(stored) => {
                self.push_notification(CoreNotification::ScopeUpdated {
                    project_id: info.id,
                });
                Ok(stored)
            }
            Err(err) => {
                self.status_line = format!("Scope not saved: {err}");
                Err(err)
            }
        }
    }

    /// Drains pending notifications and returns the count of any older events
    /// evicted while the bounded queue was full.
    pub fn drain_notifications(&mut self) -> NotificationBatch {
        let notifications = self.notifications.drain(..).collect();
        let dropped = std::mem::take(&mut self.dropped_notifications);
        NotificationBatch {
            notifications,
            dropped,
        }
    }

    fn push_notification(&mut self, notification: CoreNotification) {
        if self.notifications.len() == self.notification_capacity {
            self.notifications.pop_front();
            self.dropped_notifications += 1;
        }
        self.notifications.push_back(notification);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn initial_snapshot_reports_idle_headless_baseline() {
        let mut core = WorkbenchCore::new();
        let snap = core.snapshot();

        assert_eq!(snap.window_title, APP_TITLE);
        assert_eq!(snap.project, ProjectState::Closed);
        assert_eq!(snap.project.label(), "No project open");
        assert_eq!(snap.listener, ListenerState::Stopped);
        assert_eq!(snap.listener.label(), "Listener stopped");
        assert!(snap.filter_query.is_empty());
        assert_eq!(snap.exchange_count, 0);
        assert_eq!(snap.empty_history, EmptyHistoryReason::NoCapture);
        assert_eq!(snap.empty_history.message(), "No capture yet.");
        assert_eq!(
            snap.detail,
            DetailStatus::Empty(EmptyHistoryReason::NoCapture)
        );
        assert!(!snap.status_line.is_empty());

        let batch = core.drain_notifications();
        assert!(batch.notifications.is_empty());
        assert_eq!(batch.dropped, 0);
    }

    #[test]
    fn filter_transitions_distinguish_no_capture_from_no_matches() {
        let mut core = WorkbenchCore::new();

        let filtered = core.set_filter("method:GET status:200");
        assert_eq!(filtered.filter_query, "method:GET status:200");
        assert_eq!(filtered.empty_history, EmptyHistoryReason::NoMatches);
        assert_eq!(
            filtered.empty_history.message(),
            "No exchanges match the filter."
        );
        assert_eq!(
            filtered.detail,
            DetailStatus::Empty(EmptyHistoryReason::NoMatches)
        );
        assert!(filtered.status_line.contains("method:GET status:200"));

        let whitespace = core.set_filter("   ");
        assert_eq!(whitespace.empty_history, EmptyHistoryReason::NoCapture);
        assert_eq!(
            whitespace.detail,
            DetailStatus::Empty(EmptyHistoryReason::NoCapture)
        );

        let cleared = core.clear_filter();
        assert!(cleared.filter_query.is_empty());
        assert_eq!(cleared.empty_history, EmptyHistoryReason::NoCapture);

        let batch = core.drain_notifications();
        assert_eq!(batch.dropped, 0);
        assert_eq!(
            batch.notifications,
            vec![
                CoreNotification::FilterUpdated {
                    query: "method:GET status:200".to_string(),
                },
                CoreNotification::FilterCleared,
                CoreNotification::FilterCleared,
            ]
        );
    }

    #[test]
    fn duplicate_filter_update_emits_no_extra_notification() {
        let mut core = WorkbenchCore::new();
        core.set_filter("host:localhost");
        let _ = core.drain_notifications();

        let snap = core.set_filter("host:localhost");
        assert_eq!(snap.filter_query, "host:localhost");
        assert!(core.drain_notifications().notifications.is_empty());
    }

    #[test]
    fn notification_queue_is_bounded_and_tracks_dropped_events() {
        let mut core = WorkbenchCore::with_notification_capacity(2);
        assert_eq!(core.notification_capacity(), 2);

        core.set_filter("one");
        core.set_filter("two");
        core.set_filter("three");
        core.set_filter("four");

        let batch = core.drain_notifications();
        assert_eq!(batch.dropped, 2);
        assert_eq!(
            batch.notifications,
            vec![
                CoreNotification::FilterUpdated {
                    query: "three".to_string(),
                },
                CoreNotification::FilterUpdated {
                    query: "four".to_string(),
                },
            ]
        );

        let empty = core.drain_notifications();
        assert!(empty.notifications.is_empty());
        assert_eq!(empty.dropped, 0);
    }

    #[test]
    fn zero_notification_capacity_clamps_to_at_least_one() {
        let mut core = WorkbenchCore::with_notification_capacity(0);
        assert_eq!(core.notification_capacity(), 1);
        core.set_filter("alpha");
        core.set_filter("beta");

        let batch = core.drain_notifications();
        assert_eq!(batch.dropped, 1);
        assert_eq!(
            batch.notifications,
            vec![CoreNotification::FilterUpdated {
                query: "beta".to_string(),
            }]
        );
    }
}

mod history_filter;
