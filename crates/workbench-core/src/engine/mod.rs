//! The shared proxy engine of one open project.
//!
//! An [`Engine`] owns one Tokio runtime, one long-lived project writer thread
//! (which owns the [`Project`]) and one event bus. Every network feature runs
//! on it: any number of proxy listeners, outbound sends from Replay, the
//! fuzzer or scanners ([`crate::net::RequestSender`] is implemented on
//! [`EngineHandle`]), and the hooks intercept and match & replace build on.
//!
//! [`WorkbenchCore`](crate::WorkbenchCore) starts the engine lazily on first
//! network use and stops it when the project closes. Tools receive a
//! cloneable [`EngineHandle`]; its async methods return futures that need no
//! Tokio context, so GPUI can await them. Each tool may add its own
//! `impl EngineHandle` block in its own module.

pub mod dialer;
pub mod events;
pub mod hooks;
pub mod settings;
pub(crate) mod tls;

use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use tokio::runtime::{Builder as RuntimeBuilder, Handle, Runtime};
use tokio::sync::oneshot;
use tokio::task::JoinHandle;

use crate::capture::listener::{self, ListenerEntry};
use crate::capture::writer::{CaptureWriter, SessionHealth, WriterSettings, WriterThread};
use crate::capture::{
    CaptureConfig, CaptureError, CaptureStopReport, CaptureWake, DEFAULT_MAX_QUEUED_BYTES,
    DEFAULT_MAX_QUEUED_MESSAGES, DEFAULT_STORAGE_STALL_TIMEOUT, StopCause,
};
use crate::project::{
    Project, ProjectError, ProjectId, ProjectInfo, ProjectReader, RecoveryReport, ToolStore,
};
use crate::trust::leaf::LeafIssuer;
use crate::trust::{CredentialStore, TrustStatus, evaluate_trust_status};

pub use events::{CaptureEvent, EngineEvent, EngineEventRecv, EngineEvents};
pub use hooks::{HOOK_BODY_LIMIT, HookAction, HookContext, HookFuture, HookId, ProxyHooks};
pub use settings::{
    ClientCertificate, DnsOverride, HostPattern, ListenerSpec, ProxySettings, SETTINGS_COLLECTION,
    SETTINGS_DOCUMENT, SettingsError, TlsOptions, UpstreamProxy, UpstreamProxyKind,
};

use events::EventBus;
use hooks::HookList;
use settings::RuntimeConfig;
use tls::Mitm;

/// Capacity of the core's coalescing event queue.
const EVENT_BUS_CAPACITY: usize = 256;
/// How long an unusable project CA is remembered before retrying.
const MITM_RETRY_AFTER: Duration = Duration::from_secs(5);

/// Writer and runtime tuning for a new engine.
#[derive(Clone, Debug)]
pub struct EngineOptions {
    pub max_queued_messages: usize,
    pub max_queued_bytes: usize,
    /// Period without writer progress after which storage counts as stalled.
    pub storage_stall_timeout: Duration,
    pub worker_threads: usize,
    #[cfg(any(test, feature = "test-faults"))]
    pub faults: Option<crate::capture::StorageFaults>,
}

impl Default for EngineOptions {
    fn default() -> Self {
        Self {
            max_queued_messages: DEFAULT_MAX_QUEUED_MESSAGES,
            max_queued_bytes: DEFAULT_MAX_QUEUED_BYTES,
            storage_stall_timeout: DEFAULT_STORAGE_STALL_TIMEOUT,
            worker_threads: 4,
            #[cfg(any(test, feature = "test-faults"))]
            faults: None,
        }
    }
}

impl EngineOptions {
    /// Writer settings taken from a listener config (the first listener
    /// that starts the engine decides them).
    pub fn from_capture(config: &CaptureConfig) -> Self {
        Self {
            max_queued_messages: config.max_queued_messages,
            max_queued_bytes: config.max_queued_bytes,
            storage_stall_timeout: config.storage_stall_timeout,
            worker_threads: 4,
            #[cfg(any(test, feature = "test-faults"))]
            faults: config.faults.clone(),
        }
    }
}

/// State of the project CA used for interception.
enum MitmState {
    Unknown,
    Loaded(Arc<Mitm>),
    Unavailable { since: Instant, reason: String },
}

/// Engine internals shared by every handle, listener and send.
pub(crate) struct EngineCore {
    pub(crate) project_info: ProjectInfo,
    pub(crate) runtime: Handle,
    writer: Mutex<Option<CaptureWriter>>,
    pub(crate) health: Arc<SessionHealth>,
    pub(crate) events: Arc<EventBus>,
    config: RwLock<Arc<RuntimeConfig>>,
    hooks: RwLock<HookList>,
    pub(crate) next_hook: AtomicU64,
    pub(crate) websocket_hooks: RwLock<crate::websocket::HookList>,
    mitm: Mutex<MitmState>,
    credential_store: Arc<dyn CredentialStore>,
    pub(crate) listeners: Mutex<BTreeMap<u64, ListenerEntry>>,
    next_listener: AtomicU64,
    stopped: AtomicBool,
}

impl fmt::Debug for EngineCore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EngineCore")
            .field("project", &self.project_info.id)
            .finish_non_exhaustive()
    }
}

impl EngineCore {
    /// The engine-scope writer, or `None` once the engine stopped.
    pub(crate) fn writer(&self) -> Option<CaptureWriter> {
        self.writer
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub(crate) fn config(&self) -> Arc<RuntimeConfig> {
        Arc::clone(&self.config.read().unwrap_or_else(|p| p.into_inner()))
    }

    pub(crate) fn hooks(&self) -> HookList {
        Arc::clone(&self.hooks.read().unwrap_or_else(|p| p.into_inner()))
    }

    pub(crate) fn is_stopped(&self) -> bool {
        self.stopped.load(Ordering::Acquire)
    }

    pub(crate) fn next_listener_id(&self) -> u64 {
        self.next_listener.fetch_add(1, Ordering::AcqRel)
    }

    /// The interception CA, loading the key from the credential store on
    /// first use. An unusable CA is remembered briefly, so tunnels pass
    /// through instead of retrying the store on every `CONNECT`.
    pub(crate) fn mitm(&self) -> Result<Arc<Mitm>, String> {
        let mut state = self.mitm.lock().unwrap_or_else(|p| p.into_inner());
        match &*state {
            MitmState::Loaded(mitm) => return Ok(Arc::clone(mitm)),
            MitmState::Unavailable { since, reason } if since.elapsed() < MITM_RETRY_AFTER => {
                return Err(reason.clone());
            }
            _ => {}
        }
        match self.load_mitm() {
            Ok(mitm) => {
                let mitm = Arc::new(mitm);
                *state = MitmState::Loaded(Arc::clone(&mitm));
                Ok(mitm)
            }
            Err(reason) => {
                *state = MitmState::Unavailable {
                    since: Instant::now(),
                    reason: reason.clone(),
                };
                Err(reason)
            }
        }
    }

    fn load_mitm(&self) -> Result<Mitm, String> {
        let identity = Project::open_reader_for_info(&self.project_info)
            .and_then(|reader| reader.read_ca_identity())
            .map_err(|_| "the project CA record could not be read".to_string())?
            .ok_or_else(|| {
                "this project has no local CA yet; create it in the Trust panel and trust it in the test browser".to_string()
            })?;
        match evaluate_trust_status(Some(&identity), self.credential_store.as_ref()) {
            TrustStatus::Ready { .. } => {}
            other => return Err(other.detail_message()),
        }
        let key = self
            .credential_store
            .get(&identity.credential_ref)
            .map_err(|err| format!("the project CA private key is unavailable ({:?})", err.kind))?;
        let issuer = LeafIssuer::new(&identity, &key).map_err(|e| e.to_string())?;
        Ok(Mitm::new(issuer))
    }

    /// Forgets a loaded CA so the next interception reloads it.
    pub(crate) fn reset_mitm(&self) {
        *self.mitm.lock().unwrap_or_else(|p| p.into_inner()) = MitmState::Unknown;
    }
}

/// Cloneable handle to a running engine.
#[derive(Clone)]
pub struct EngineHandle {
    pub(crate) core: Arc<EngineCore>,
}

impl fmt::Debug for EngineHandle {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("EngineHandle")
            .field("project", &self.core.project_info.id)
            .finish()
    }
}

/// Identity and address of a running listener.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ListenerInfo {
    pub listener_id: u64,
    pub bind_addr: SocketAddr,
    pub invisible: bool,
    /// `host:port` of explicit inspection overrides, in order.
    pub inspected_hosts: Vec<String>,
    /// Whether the listener stopped admitting connections on its own after a
    /// storage failure.
    pub failed: bool,
}

/// Runs `fut` on the engine runtime and returns a receiver for its output
/// that any executor can await.
fn spawn_reply<T, F>(runtime: &Handle, fut: F) -> oneshot::Receiver<T>
where
    T: Send + 'static,
    F: Future<Output = T> + Send + 'static,
{
    let (tx, rx) = oneshot::channel();
    runtime.spawn(async move {
        let _ = tx.send(fut.await);
    });
    rx
}

impl EngineHandle {
    pub fn project_id(&self) -> &ProjectId {
        &self.core.project_info.id
    }

    pub fn project_info(&self) -> &ProjectInfo {
        &self.core.project_info
    }

    /// Whether the engine has stopped (project closed); every call then
    /// fails.
    pub fn is_stopped(&self) -> bool {
        self.core.is_stopped()
    }

    /// Whether storage failed; listeners stopped admission and the engine
    /// must be restarted.
    pub fn storage_failed(&self) -> bool {
        self.core.health.is_failed()
    }

    /// A new read-only snapshot connection to the project.
    pub fn open_reader(&self) -> Result<ProjectReader, ProjectError> {
        Project::open_reader_for_info(&self.core.project_info)
    }

    /// Typed JSON document store for tool state.
    pub fn tool_store(&self) -> ToolStore {
        ToolStore::for_info(&self.core.project_info)
    }

    /// Subscribes to engine events.
    pub fn subscribe(&self) -> EngineEvents {
        self.core.events.subscribe()
    }

    /// Coalescing wake signalled whenever an event is queued for the core.
    pub fn wake(&self) -> CaptureWake {
        CaptureWake {
            rx: self.core.events.wake(),
        }
    }

    /// The current settings.
    pub fn settings(&self) -> ProxySettings {
        self.core.config().settings.clone()
    }

    /// Validates, persists (tool store) and applies settings. Connections
    /// and sends that start afterwards use them; listeners already bound are
    /// not rebound.
    pub fn set_settings(&self, settings: ProxySettings) -> Result<(), SettingsError> {
        let compiled = RuntimeConfig::compile(settings)?;
        self.tool_store()
            .put(SETTINGS_COLLECTION, SETTINGS_DOCUMENT, &compiled.settings)
            .map_err(|e| settings::settings_error("store", e.to_string()))?;
        *self.core.config.write().unwrap_or_else(|p| p.into_inner()) = Arc::new(compiled);
        Ok(())
    }

    /// Applies settings without persisting them.
    pub fn apply_settings(&self, settings: ProxySettings) -> Result<(), SettingsError> {
        let compiled = RuntimeConfig::compile(settings)?;
        *self.core.config.write().unwrap_or_else(|p| p.into_inner()) = Arc::new(compiled);
        Ok(())
    }

    /// Adds a hook after those already registered.
    pub fn register_hook(&self, hook: Arc<dyn ProxyHooks>) -> HookId {
        let id = HookId(self.core.next_hook.fetch_add(1, Ordering::AcqRel));
        let mut guard = self.core.hooks.write().unwrap_or_else(|p| p.into_inner());
        let mut list: Vec<_> = guard.iter().cloned().collect();
        list.push((id, hook));
        *guard = Arc::new(list);
        id
    }

    /// Removes a hook; exchanges already running keep their snapshot.
    pub fn unregister_hook(&self, id: HookId) -> bool {
        let mut guard = self.core.hooks.write().unwrap_or_else(|p| p.into_inner());
        let before = guard.len();
        let list: Vec<_> = guard.iter().filter(|(h, _)| *h != id).cloned().collect();
        let removed = list.len() != before;
        *guard = Arc::new(list);
        removed
    }

    /// Starts a listener. The returned receiver resolves once it is bound.
    pub fn start_listener(
        &self,
        config: CaptureConfig,
    ) -> oneshot::Receiver<Result<ListenerInfo, CaptureError>> {
        let core = Arc::clone(&self.core);
        spawn_reply(&self.core.runtime, async move {
            listener::start(core, config).await
        })
    }

    /// Starts a listener and waits until it is bound. Must not be called
    /// from the engine runtime.
    pub fn start_listener_blocking(
        &self,
        config: CaptureConfig,
    ) -> Result<ListenerInfo, CaptureError> {
        if self.core.is_stopped() {
            return Err(CaptureError::NoOpenProject);
        }
        let core = Arc::clone(&self.core);
        self.core
            .runtime
            .block_on(async move { listener::start(core, config).await })
    }

    /// Stops a listener: closes admission, drains or cancels its streams and
    /// finalizes only the records it created.
    pub fn stop_listener(
        &self,
        listener_id: u64,
        cause: StopCause,
    ) -> oneshot::Receiver<Option<CaptureStopReport>> {
        let core = Arc::clone(&self.core);
        spawn_reply(&self.core.runtime, async move {
            listener::stop(&core, listener_id, cause).await
        })
    }

    /// Blocking form of [`stop_listener`](Self::stop_listener).
    pub fn stop_listener_blocking(
        &self,
        listener_id: u64,
        cause: StopCause,
    ) -> Option<CaptureStopReport> {
        if self.core.is_stopped() {
            return None;
        }
        let core = Arc::clone(&self.core);
        self.core
            .runtime
            .block_on(async move { listener::stop(&core, listener_id, cause).await })
    }

    /// Running listeners in start order.
    pub fn listeners(&self) -> Vec<ListenerInfo> {
        let failed = self.core.health.is_failed();
        self.core
            .listeners
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .values()
            .map(|entry| ListenerInfo {
                failed,
                ..entry.info.clone()
            })
            .collect()
    }

    /// Records an edited message as a derived revision through the writer.
    pub fn record_derived_revision(
        &self,
        derived: crate::project::DerivedRevision,
    ) -> oneshot::Receiver<Result<crate::project::RevisionId, String>> {
        let writer = self.core.writer();
        spawn_reply(&self.core.runtime, async move {
            match writer {
                Some(writer) => writer.record_derived(derived).await,
                None => Err("the engine has stopped".to_string()),
            }
        })
    }

    /// Runs `f` on the project's writer connection and waits for its result.
    /// For direct writes while the engine owns the project; must not be
    /// called from the engine runtime.
    pub(crate) fn exec_blocking<R, F>(&self, f: F) -> Result<R, ProjectError>
    where
        F: FnOnce(&mut Project) -> R + Send + 'static,
        R: Send + 'static,
    {
        match self.core.writer() {
            Some(writer) => writer.exec_blocking(f),
            None => Err(ProjectError::InvalidState {
                reason: "the engine has stopped",
            }),
        }
    }

    /// Drains queued events for the core.
    pub(crate) fn drain_events(&self) -> (Vec<EngineEvent>, usize) {
        self.core.events.drain()
    }

    /// Forgets the loaded interception CA (after it changed).
    pub fn reload_ca(&self) {
        self.core.reset_mitm();
    }

    pub(crate) fn spawn<F>(&self, fut: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        self.core.runtime.spawn(fut)
    }
}

/// Everything returned when an engine stops.
#[derive(Debug)]
pub struct EngineShutdown {
    pub project: Project,
    /// One report per listener that was still running.
    pub listener_reports: Vec<CaptureStopReport>,
    /// First fatal storage error and any failure of the final sweep.
    pub write_error: Option<String>,
    /// Records the final sweep finalized (outbound sends cut off).
    pub swept: RecoveryReport,
}

/// A running engine, owned by [`WorkbenchCore`](crate::WorkbenchCore).
pub struct Engine {
    handle: EngineHandle,
    runtime: Option<Runtime>,
    writer_thread: Option<WriterThread>,
}

impl fmt::Debug for Engine {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Engine")
            .field("project", &self.handle.core.project_info.id)
            .finish()
    }
}

impl Engine {
    /// Starts the runtime and the writer thread, which takes ownership of
    /// `project`. Loads persisted settings from the tool store (invalid ones
    /// are reported as an [`EngineEvent::Error`] and replaced by defaults).
    #[allow(clippy::result_large_err)]
    pub fn start(
        project: Project,
        options: EngineOptions,
        credential_store: Arc<dyn CredentialStore>,
    ) -> Result<Self, (Project, std::io::Error)> {
        let project_info = project.info().clone();
        let runtime = match RuntimeBuilder::new_multi_thread()
            .worker_threads(options.worker_threads.max(1))
            .thread_name("wb-engine-net")
            .enable_all()
            .build()
        {
            Ok(rt) => rt,
            Err(err) => return Err((project, err)),
        };
        let (events, _wake) = EventBus::new(EVENT_BUS_CAPACITY);
        let health = SessionHealth::new(project_info.id.clone(), Arc::clone(&events));
        let settings = WriterSettings {
            max_queued_messages: options.max_queued_messages,
            max_queued_bytes: options.max_queued_bytes,
            stall_timeout: options.storage_stall_timeout,
            #[cfg(any(test, feature = "test-faults"))]
            faults: options.faults.clone(),
        };
        let (writer, writer_thread) =
            WriterThread::spawn(project, settings, Arc::clone(&health)).map_err(|b| *b)?;

        let stored = ToolStore::for_info(&project_info)
            .get::<ProxySettings>(SETTINGS_COLLECTION, SETTINGS_DOCUMENT);
        let config = match stored {
            Ok(Some(settings)) => match RuntimeConfig::compile(settings) {
                Ok(config) => config,
                Err(err) => {
                    events.push(EngineEvent::Error {
                        message: format!("Stored proxy settings were ignored: {err}"),
                    });
                    RuntimeConfig::compile(ProxySettings::default()).expect("defaults compile")
                }
            },
            Ok(None) => RuntimeConfig::compile(ProxySettings::default()).expect("defaults compile"),
            Err(err) => {
                events.push(EngineEvent::Error {
                    message: format!("Stored proxy settings could not be read: {err}"),
                });
                RuntimeConfig::compile(ProxySettings::default()).expect("defaults compile")
            }
        };

        let core = Arc::new(EngineCore {
            project_info,
            runtime: runtime.handle().clone(),
            writer: Mutex::new(Some(writer)),
            health,
            events,
            config: RwLock::new(Arc::new(config)),
            hooks: RwLock::new(Arc::new(Vec::new())),
            next_hook: AtomicU64::new(1),
            websocket_hooks: Default::default(),
            mitm: Mutex::new(MitmState::Unknown),
            credential_store,
            listeners: Mutex::new(BTreeMap::new()),
            next_listener: AtomicU64::new(1),
            stopped: AtomicBool::new(false),
        });
        Ok(Self {
            handle: EngineHandle { core },
            runtime: Some(runtime),
            writer_thread: Some(writer_thread),
        })
    }

    pub fn handle(&self) -> EngineHandle {
        self.handle.clone()
    }

    /// Injects storage faults into the running writer (tests only).
    #[cfg(any(test, feature = "test-faults"))]
    pub(crate) fn set_faults(&self, faults: crate::capture::StorageFaults) {
        if let Some(writer) = self.handle.core.writer() {
            writer.set_faults_blocking(faults);
        }
    }

    /// Stops every listener with `cause`, cancels outbound sends, flushes
    /// the writer, finalizes anything still active and returns the project.
    /// Handles keep working only as far as reporting that the engine stopped.
    pub fn shutdown(mut self, cause: StopCause) -> EngineShutdown {
        self.shut_down(cause).expect("engine shuts down once")
    }

    fn shut_down(&mut self, cause: StopCause) -> Option<EngineShutdown> {
        let runtime = self.runtime.take()?;
        let core = Arc::clone(&self.handle.core);
        let ids: Vec<u64> = core
            .listeners
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .keys()
            .copied()
            .collect();
        let mut listener_reports = Vec::new();
        for id in ids {
            let core = Arc::clone(&core);
            if let Some(report) =
                runtime.block_on(async move { listener::stop(&core, id, cause).await })
            {
                listener_reports.push(report);
            }
        }
        core.stopped.store(true, Ordering::Release);
        core.health.set_stop_cause(cause);
        core.health.mark_cancelled();
        runtime.shutdown_timeout(Duration::from_secs(1));
        // Dropping the last writer sender lets the writer thread sweep and exit.
        core.writer.lock().unwrap_or_else(|p| p.into_inner()).take();
        let exit = self
            .writer_thread
            .take()
            .expect("a running engine owns its writer thread")
            .join();
        Some(EngineShutdown {
            project: exit.project,
            listener_reports,
            write_error: exit.write_error,
            swept: exit.swept,
        })
    }
}

impl Drop for Engine {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shut_down(StopCause::Shutdown) {
            let _ = shutdown.project.close();
        }
    }
}
