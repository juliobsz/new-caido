//! Shared application state: the one adapter between the desktop UI and
//! `workbench_core`.
//!
//! [`AppState`] is a GPUI entity installed as a global when the app starts.
//! Pages read it for rendering and call its methods for every action; they
//! never hold a `WorkbenchCore` or a `ProjectReader` of their own. All
//! blocking core work (project jobs, capture start/stop, trust jobs, reads)
//! runs on the background executor from here, and results are applied back
//! on the UI thread. Every change ends in `cx.notify()`, so pages that
//! observe the entity re-render.
//!
//! The capture API of the core is touched only by this module and its
//! `capture` submodule, so a core capture refactor stays local to them.
//!
//! Submodules split the state by concern:
//!
//! - `history`: paged history browsing, selection, detail and body windows,
//!   filters and live refresh (the browse session of the open project);
//! - `message`: whole request/response bodies for the message editors;
//! - `extras`: per-row length, MIME type and annotation markers for tables;
//! - `capture`: listeners on the engine, capture events, live refresh;
//! - `inspect`: the local origin override form;
//! - `proxy_settings`: the proxy settings form (listeners, TLS, upstream,
//!   DNS, client certificates);
//! - `trust`: the project CA;
//! - `annotate`: notes and colors;
//! - `export`: export marks, preview and write;
//! - `scope`: scope rules;
//! - `filters`: saved history filters;
//! - `backup`: backup and restore;
//! - `send_to`: the "Send to" bus between pages;
//! - `automation`: scripts, workflows, plugins and their proxy hook;
//! - `files`: the wordlist file manager.

pub(crate) mod annotate;
pub(crate) mod automation;
pub(crate) mod backup;
pub(crate) mod capture;
pub(crate) mod environment;
pub(crate) mod export;
pub(crate) mod extras;
pub(crate) mod files;
pub(crate) mod filters;
pub(crate) mod history;
pub(crate) mod inspect;
pub(crate) mod intercept;
pub(crate) mod match_replace;
pub(crate) mod message;
pub(crate) mod organizer;
pub(crate) mod proxy_settings;
pub(crate) mod replay;
pub(crate) mod scope;
pub(crate) mod search;
pub(crate) mod send_to;
pub(crate) mod sitemap;
pub(crate) mod trust;
pub(crate) mod websockets;

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use gpui_kit::*;
use workbench_core::project::PROJECT_FILE_EXTENSION;
use workbench_core::tools::query::Query;
use workbench_core::{
    CoreNotification, CredentialStore, ExchangeId, ProjectAction, ProjectState, WorkbenchCore,
    WorkbenchSnapshot,
};

use crate::pages::PageId;
use crate::settings::Settings;

/// Project action requested on the command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartupProject {
    Create(PathBuf),
    Open(PathBuf),
}

/// Severity of a toast.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToastLevel {
    Info,
    Success,
    Warning,
    Error,
}

/// Events the shell reacts to. Pages observe the entity for re-rendering;
/// these carry one-off intents that need a window.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AppEvent {
    /// Show a transient notification.
    Toast(ToastLevel, SharedString),
    /// Switch the shell to a page.
    Navigate(PageId),
}

struct GlobalAppState(Entity<AppState>);

impl Global for GlobalAppState {}

/// Application state shared by every page of the shell.
pub struct AppState {
    pub(crate) core: WorkbenchCore,
    snapshot: WorkbenchSnapshot,
    /// Message set by [`AppState::report`]; replaced by the core's status
    /// line on the next refresh.
    status: SharedString,
    // --- history ----------------------------------------------------------
    pub(crate) browse: Option<history::Browse>,
    pub(crate) browse_error: Option<String>,
    next_session: u64,
    pub(crate) filter_query: String,
    pub(crate) history_filter: Option<Query>,
    pub(crate) columns: filters::ColumnState,
    pub(crate) project_epoch: u64,
    pub(crate) traffic: sitemap::Traffic,
    pub(crate) target_loading: bool,
    target_write: Option<Task<()>>,
    pub(crate) filter_error: Option<String>,
    filter_task: Option<Task<()>>,
    pub(crate) saved_filters: filters::SavedFilters,
    /// Row the history table should scroll to on its next render.
    pub(crate) scroll_request: Option<usize>,
    /// First visible history row, reported by the table.
    pub(crate) history_top: usize,
    pub(crate) messages: message::Messages,
    pub(crate) extras: extras::RowExtras,
    // --- capture ----------------------------------------------------------
    capture_wake_task: Option<Task<()>>,
    live_refresh_needed: bool,
    pending_updated_ids: HashSet<ExchangeId>,
    pub(crate) listeners: capture::Listeners,
    pub(crate) proxy: proxy_settings::ProxySettingsState,
    pub(crate) automation: automation::AutomationState,
    pub(crate) files: files::FilesState,
    pub(crate) inspect_form: inspect::InspectForm,
    pub(crate) inspect_error: Option<String>,
    pub(crate) inspect_selected: Option<inspect::InspectIndicator>,
    pub(crate) inspect_resolving: bool,
    pub(crate) intercept: intercept::InterceptState,
    pub(crate) match_replace: match_replace::MatchReplaceState,
    // --- other tools ------------------------------------------------------
    pub(crate) trust_confirm_regen: bool,
    pub(crate) annotate: annotate::Annotate,
    pub(crate) export: export::ExportState,
    pub(crate) scope: scope::ScopeState,
    pub(crate) organizer: organizer::OrganizerState,
    pub(crate) search: search::SearchState,
    pub(crate) backup: backup::BackupState,
    pub(crate) inbox: send_to::Inbox,
    pub(crate) replay: replay::ReplayState,
    pub(crate) environment: environment::EnvironmentState,
    pub(crate) settings: Settings,
    // --- lifecycle --------------------------------------------------------
    startup_pending: bool,
    pub(crate) startup_failed: bool,
    pub(crate) quit_requested: bool,
    pub(crate) project_picker_open: bool,
}

impl EventEmitter<AppEvent> for AppState {}

impl AppState {
    /// Creates the state, installs it as the app global and starts the
    /// startup project action, if any.
    pub fn install(
        store: Option<Arc<dyn CredentialStore>>,
        settings: Settings,
        startup: Option<StartupProject>,
        cx: &mut App,
    ) -> Entity<Self> {
        let core = match store {
            Some(store) => WorkbenchCore::with_credential_store(store),
            None => WorkbenchCore::new(),
        };
        let state = cx.new(|cx| {
            let mut this = Self::new(core, settings);
            if let Some(startup) = startup {
                this.startup_pending = true;
                this.start_project_job(
                    match startup {
                        StartupProject::Create(path) => ProjectAction::Create(path),
                        StartupProject::Open(path) => ProjectAction::Open(path),
                    },
                    cx,
                );
            }
            this
        });
        cx.set_global(GlobalAppState(state.clone()));
        state
    }

    fn new(core: WorkbenchCore, settings: Settings) -> Self {
        let snapshot = core.snapshot();
        let status = snapshot.status_line.clone().into();
        Self {
            core,
            snapshot,
            status,
            browse: None,
            browse_error: None,
            next_session: 0,
            filter_query: String::new(),
            history_filter: None,
            columns: Default::default(),
            project_epoch: 0,
            traffic: Default::default(),
            target_loading: false,
            target_write: None,
            filter_error: None,
            filter_task: None,
            saved_filters: filters::SavedFilters::default(),
            scroll_request: None,
            history_top: 0,
            messages: message::Messages::default(),
            extras: extras::RowExtras::default(),
            capture_wake_task: None,
            live_refresh_needed: false,
            pending_updated_ids: HashSet::new(),
            listeners: capture::Listeners::default(),
            proxy: proxy_settings::ProxySettingsState::default(),
            automation: automation::AutomationState::default(),
            files: files::FilesState::default(),
            inspect_form: inspect::InspectForm::default(),
            inspect_error: None,
            inspect_selected: None,
            inspect_resolving: false,
            intercept: intercept::InterceptState::default(),
            match_replace: match_replace::MatchReplaceState::default(),
            trust_confirm_regen: false,
            annotate: annotate::Annotate::default(),
            export: export::ExportState::default(),
            scope: scope::ScopeState::default(),
            organizer: organizer::OrganizerState::default(),
            search: search::SearchState::default(),
            backup: backup::BackupState::default(),
            inbox: send_to::Inbox::default(),
            replay: replay::ReplayState::default(),
            environment: environment::EnvironmentState::default(),
            settings,
            startup_pending: false,
            startup_failed: false,
            quit_requested: false,
            project_picker_open: false,
        }
    }

    /// The app's state entity.
    pub fn global(cx: &App) -> Entity<Self> {
        cx.global::<GlobalAppState>().0.clone()
    }

    // --- read-only views ----------------------------------------------------

    pub fn snapshot(&self) -> &WorkbenchSnapshot {
        &self.snapshot
    }

    /// The latest status message: an action's report or the core status line.
    pub fn status(&self) -> &SharedString {
        &self.status
    }

    pub fn project_open(&self) -> bool {
        matches!(self.snapshot.project, ProjectState::Open(_))
    }

    pub fn project_busy(&self) -> bool {
        self.core.project_busy()
    }

    /// The open project's engine handle, starting the engine on first use.
    /// Tool pages use it to send requests (`RequestSender`), register proxy
    /// hooks, subscribe to engine events and read or write the tool store.
    /// Returns `None` with no open project or while a project or trust job
    /// runs. A handle can go stale after CA creation or regeneration, so
    /// fetch it again when `EngineHandle::is_stopped()` is true.
    #[allow(dead_code)] // Callers arrive with the tool pages.
    pub fn engine(&mut self) -> Option<workbench_core::EngineHandle> {
        if !self.project_open() {
            return None;
        }
        self.core.engine().ok()
    }

    /// Directory offered by file dialogs: the open project's folder, else
    /// the user's home directory.
    pub(crate) fn dialog_directory(&self) -> PathBuf {
        if let ProjectState::Open(info) = &self.snapshot.project
            && let Some(parent) = info.path.parent()
        {
            return parent.to_path_buf();
        }
        dirs::home_dir()
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."))
    }

    fn project_files_busy(&self) -> bool {
        self.project_picker_open || self.backup.busy() || self.core.project_busy()
    }

    pub fn can_pick_project_file(&self) -> bool {
        !self.quit_requested && !self.project_files_busy()
    }

    // --- notifications --------------------------------------------------------

    /// Re-reads the core snapshot, applies queued core notifications and
    /// re-renders observers.
    pub(crate) fn refresh(&mut self, cx: &mut Context<Self>) {
        self.snapshot = self.core.snapshot();
        self.status = self.snapshot.status_line.clone().into();
        self.consume_notifications(cx);
        cx.notify();
    }

    /// Shows `message` in the status bar until the next refresh.
    pub(crate) fn report(&mut self, message: impl Into<SharedString>, cx: &mut Context<Self>) {
        self.status = message.into();
        cx.notify();
    }

    /// Shows a toast and the same text in the status bar.
    pub(crate) fn toast(
        &mut self,
        level: ToastLevel,
        message: impl Into<SharedString>,
        cx: &mut Context<Self>,
    ) {
        let message = message.into();
        self.status = message.clone();
        cx.emit(AppEvent::Toast(level, message));
        cx.notify();
    }

    /// Asks the shell to show `page`.
    pub fn navigate(&mut self, page: PageId, cx: &mut Context<Self>) {
        cx.emit(AppEvent::Navigate(page));
    }

    fn consume_notifications(&mut self, cx: &mut Context<Self>) {
        let batch = self.core.drain_notifications();
        let active_project = self.core.project_info().map(|info| info.id.clone());
        let mut scope_changed = false;
        let mut metadata_changed = false;
        let mut traffic_changed = false;
        for notification in &batch.notifications {
            match notification {
                CoreNotification::ExchangeRecorded { project_id, .. }
                    if active_project.as_ref() == Some(project_id) =>
                {
                    traffic_changed = true;
                    self.live_refresh_needed = true;
                }
                CoreNotification::ExchangeUpdated {
                    project_id,
                    exchange_id,
                } if active_project.as_ref() == Some(project_id) => {
                    traffic_changed = true;
                    self.live_refresh_needed = true;
                    self.pending_updated_ids.insert(*exchange_id);
                    self.columns.invalidate(*exchange_id);
                    self.extras.invalidate(*exchange_id);
                }
                CoreNotification::AnnotationUpdated {
                    project_id,
                    exchange_id,
                } if active_project.as_ref() == Some(project_id) => {
                    metadata_changed = true;
                    self.extras.invalidate(*exchange_id);
                }
                CoreNotification::ScopeUpdated { project_id }
                    if active_project.as_ref() == Some(project_id) =>
                {
                    scope_changed = true;
                }
                CoreNotification::ListenerFailed { message, .. } => {
                    cx.emit(AppEvent::Toast(
                        ToastLevel::Error,
                        format!("Capture failed: {message}").into(),
                    ));
                }
                _ => {}
            }
        }
        if traffic_changed || batch.dropped > 0 {
            self.refresh_traffic(batch.dropped > 0, cx);
        }
        if scope_changed {
            self.load_scope_rules();
        }
        if (scope_changed || metadata_changed) && self.history_filter.is_some() {
            self.live_refresh_needed = true;
            self.maybe_spawn_live_refresh(cx);
        }
        if batch.dropped > 0 {
            self.live_refresh_needed = true;
            self.status = format!(
                "{} ({} earlier updates collapsed)",
                self.status, batch.dropped
            )
            .into();
        }
    }

    // --- projects -------------------------------------------------------------

    pub fn prompt_new_project(&mut self, cx: &mut Context<Self>) {
        if !self.can_pick_project_file() {
            return;
        }
        self.project_picker_open = true;
        cx.notify();
        let suggested = format!("project.{PROJECT_FILE_EXTENSION}");
        let rx = cx.prompt_for_new_path(&self.dialog_directory(), Some(&suggested));
        cx.spawn(async move |this, cx| {
            let choice = rx.await;
            this.update(cx, |this, cx| {
                this.project_picker_open = false;
                match choice {
                    Ok(Ok(Some(path))) => this.create_project(&path, cx),
                    Ok(Ok(None)) | Err(_) => {}
                    Ok(Err(err)) => {
                        this.toast(
                            ToastLevel::Error,
                            format!("Could not show the file dialog: {err}"),
                            cx,
                        );
                    }
                }
                cx.notify();
                this.continue_quit(cx);
            })
            .ok();
        })
        .detach();
    }

    pub fn prompt_open_project(&mut self, cx: &mut Context<Self>) {
        if !self.can_pick_project_file() {
            return;
        }
        self.project_picker_open = true;
        cx.notify();
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Open project".into()),
        });
        cx.spawn(async move |this, cx| {
            let choice = rx.await;
            this.update(cx, |this, cx| {
                this.project_picker_open = false;
                match choice {
                    Ok(Ok(Some(paths))) => {
                        if let Some(path) = paths.first() {
                            this.open_project(path, cx);
                        }
                    }
                    Ok(Ok(None)) | Err(_) => {}
                    Ok(Err(err)) => {
                        this.toast(
                            ToastLevel::Error,
                            format!("Could not show the file dialog: {err}"),
                            cx,
                        );
                    }
                }
                cx.notify();
                this.continue_quit(cx);
            })
            .ok();
        })
        .detach();
    }

    pub fn create_project(&mut self, path: &Path, cx: &mut Context<Self>) {
        if !self.quit_requested {
            self.start_project_job(ProjectAction::Create(path.to_path_buf()), cx);
        }
    }

    pub fn open_project(&mut self, path: &Path, cx: &mut Context<Self>) {
        if !self.quit_requested {
            self.start_project_job(ProjectAction::Open(path.to_path_buf()), cx);
        }
    }

    pub fn close_project(&mut self, cx: &mut Context<Self>) {
        if !self.quit_requested {
            self.start_project_job(ProjectAction::Close, cx);
        }
    }

    /// Handles a request to close the window, returning whether it may close
    /// now. With nothing open and no project action running it may.
    /// Otherwise a running action finishes, the open project is closed
    /// (checkpointing its WAL and releasing the writer claim) on the
    /// background executor, and then the app quits.
    pub fn request_quit(&mut self, cx: &mut Context<Self>) -> bool {
        if !self.project_files_busy()
            && !self.core.listener_busy()
            && !self.core.trust_busy()
            && self.core.project_info().is_none()
        {
            return true;
        }
        if !self.quit_requested {
            self.quit_requested = true;
            self.continue_quit(cx);
        }
        false
    }

    /// Advances a deferred quit after a picker or background action ends.
    pub(crate) fn continue_quit(&mut self, cx: &mut Context<Self>) {
        if !self.quit_requested {
            return;
        }
        if self.project_files_busy() || self.core.listener_busy() || self.core.trust_busy() {
            self.report(
                "Closing the window after the current operation finishes…",
                cx,
            );
        } else if self.core.project_info().is_some() {
            self.start_project_job(ProjectAction::Close, cx);
        } else {
            cx.quit();
        }
    }

    /// Runs a project action on the background executor. Any active capture
    /// listener is stopped and flushed by the job before the project closes;
    /// the read connections of the previous project are closed first, on
    /// the same background task, after any read in flight ends.
    pub(crate) fn start_project_job(&mut self, action: ProjectAction, cx: &mut Context<Self>) {
        if self.project_picker_open || self.backup.busy() {
            return;
        }
        // Tool state writes through the project file, so save it first.
        self.reset_replay();
        self.reset_environments();
        let previous_project = self.core.project_info().map(|info| info.id.clone());
        let requested_path = match &action {
            ProjectAction::Create(path) | ProjectAction::Open(path) => Some(path.clone()),
            ProjectAction::Close => None,
        };
        let job = self.core.begin_project_job(action);
        self.refresh(cx);
        let job = match job {
            Ok(job) => job,
            Err(err) => {
                self.toast(ToastLevel::Error, err.to_string(), cx);
                return;
            }
        };
        self.backup = backup::BackupState::default();
        self.capture_wake_task = None;
        self.live_refresh_needed = false;
        self.pending_updated_ids.clear();
        self.trust_confirm_regen = false;
        self.export.reset();
        self.annotate.forget_stored();
        self.filter_task = None;
        self.project_epoch += 1;
        self.saved_filters = Default::default();
        let traffic_reader = self.traffic.reader.take();
        let search_reader = self.search.reader.take();
        self.traffic = Default::default();
        self.columns = Default::default();
        self.target_loading = false;
        if let Some(b) = &self.browse {
            b.cancel_query();
        }
        self.scope.reset();
        self.organizer = Default::default();
        self.search = search::SearchState::default();
        self.messages.reset();
        self.extras.reset();
        self.inbox.clear();
        self.reset_project_tools();
        let mut readers = self.browse.take().map(|b| b.readers()).unwrap_or_default();
        readers.extend(traffic_reader);
        readers.extend(search_reader);
        readers.extend(self.messages.take_reader());
        readers.extend(self.extras.take_reader());
        self.browse_error = None;
        let writes = self.target_write.take();
        cx.spawn(async move |this, cx| {
            if let Some(writes) = writes {
                writes.await;
            }
            let outcome = cx
                .background_executor()
                .spawn(async move {
                    history::close_readers(readers);
                    job.run()
                })
                .await;
            this.update(cx, |this, cx| {
                let result = this.core.finish_project_job(outcome);
                let current_project = this.core.project_info().map(|info| info.id.clone());
                if current_project != previous_project || result.is_ok() {
                    this.filter_query.clear();
                    this.filter_error = None;
                    this.history_filter = None;
                }
                this.load_scope_rules();
                this.project_tools_changed(cx);
                if this.core.project_info().is_some() && !this.quit_requested {
                    this.load_saved_filters(cx);
                    this.load_environments();
                    this.load_replay();
                    this.start_browse(cx);
                    if let Some(info) = this.core.project_info() {
                        let path = info.path.clone();
                        this.settings.remember_project(&path);
                        this.settings.save();
                    }
                }
                let startup = std::mem::take(&mut this.startup_pending);
                if startup {
                    this.startup_failed = result.is_err();
                }
                this.refresh(cx);
                match &result {
                    Ok(Some(info)) if requested_path.is_some() => {
                        let message = this.status.clone();
                        let _ = info;
                        cx.emit(AppEvent::Toast(ToastLevel::Success, message));
                    }
                    Ok(_) => {}
                    Err(_) => {
                        let message = this.status.clone();
                        cx.emit(AppEvent::Toast(ToastLevel::Error, message));
                    }
                }
                if this.quit_requested && result.is_err() {
                    // The window is about to go away with this message.
                    eprintln!("workbench-desktop: {}", this.snapshot.status_line);
                }
                this.continue_quit(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Forgets a recent project entry.
    pub fn forget_recent(&mut self, path: &Path, cx: &mut Context<Self>) {
        self.settings.forget_project(path);
        self.settings.save();
        cx.notify();
    }
}
