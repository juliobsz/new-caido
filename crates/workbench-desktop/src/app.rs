//! GPUI workbench window backed by `workbench-core`: project lifecycle,
//! explicit loopback HTTP/1.1 capture, paged history table and request/response
//! inspector.

mod annotate;
mod backup;
mod browse;
mod capture;
mod export;
mod inspect;
mod inspect_smoke;
mod message_search;
mod saved_filters;
mod scope;
#[cfg(test)]
mod tests;
pub(crate) mod trust;

use crate::StartupProject;
use browse::{BodyView, Browse};
use gpui_kit::base::A11yDisabledExt;
use gpui_kit::{prelude::*, *};
use std::cell::Cell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use workbench_core::browse::HistoryFilter;
use workbench_core::project::PROJECT_FILE_EXTENSION;
use workbench_core::{
    CoreNotification, CredentialStore, DEFAULT_LISTEN_ADDR, ExchangeId, ProjectAction,
    ProjectState, WorkbenchCore, WorkbenchSnapshot,
};

actions!(
    workbench,
    [
        FocusFilter,
        FocusHistory,
        FocusDetail,
        FocusListenerAddr,
        CycleFocus,
        CycleFocusBack,
        ClearFilter,
        FilterBackspace,
        PasteFilter,
        FocusMessageSearch,
        FindInMessage,
        CloseMessageSearch,
        SearchBackspace,
        PasteMessageSearch,
        ToggleSavedFilters,
        SaveNamedFilter,
        SavedFilterNameBackspace,
        ListenerAddrBackspace,
        InspectBackspace,
        ToggleCapture,
        NewProject,
        OpenProject,
        CloseProject,
        BackUpProject,
        RestoreBackup,
        SelectNext,
        SelectPrev,
        PageNext,
        PagePrev,
        SelectFirst,
        SelectLast,
        ExtendNext,
        ExtendPrev,
        ToggleBodyView,
        ToggleDirection,
        NextWindow,
        PrevWindow,
        CopyBytes,
        RetryHistory,
        ToggleTrustPanel,
    ]
);

/// History rows moved by Page Up/Page Down.
const PAGE_ROWS: isize = 25;

#[cfg(target_os = "windows")]
const MONO: &str = "Consolas";
#[cfg(target_os = "macos")]
const MONO: &str = "Menlo";
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
const MONO: &str = "DejaVu Sans Mono";

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-l", FocusFilter, None),
        KeyBinding::new("ctrl-1", FocusHistory, None),
        KeyBinding::new("ctrl-2", FocusDetail, None),
        KeyBinding::new("ctrl-f", FocusMessageSearch, None),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-f", FocusMessageSearch, None),
        KeyBinding::new("enter", FindInMessage, Some("MessageSearch")),
        KeyBinding::new("escape", CloseMessageSearch, Some("MessageSearch")),
        KeyBinding::new("backspace", SearchBackspace, Some("MessageSearch")),
        KeyBinding::new("ctrl-v", PasteMessageSearch, Some("MessageSearch")),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-v", PasteMessageSearch, Some("MessageSearch")),
        KeyBinding::new("tab", CycleFocus, None),
        KeyBinding::new("shift-tab", CycleFocusBack, None),
        KeyBinding::new("escape", ClearFilter, Some("Filter")),
        KeyBinding::new("backspace", FilterBackspace, Some("Filter")),
        KeyBinding::new("ctrl-v", PasteFilter, Some("Filter")),
        KeyBinding::new("ctrl-shift-f", ToggleSavedFilters, None),
        KeyBinding::new("enter", SaveNamedFilter, Some("SavedFilterName")),
        KeyBinding::new(
            "backspace",
            SavedFilterNameBackspace,
            Some("SavedFilterName"),
        ),
        #[cfg(target_os = "macos")]
        KeyBinding::new("cmd-v", PasteFilter, Some("Filter")),
        KeyBinding::new("backspace", ListenerAddrBackspace, Some("ListenerAddr")),
        KeyBinding::new("enter", ToggleCapture, Some("ListenerAddr")),
        KeyBinding::new("backspace", InspectBackspace, Some("InspectInput")),
        KeyBinding::new("enter", ToggleCapture, Some("InspectInput")),
        KeyBinding::new("enter", ToggleCapture, Some("ListenerButton")),
        KeyBinding::new("space", ToggleCapture, Some("ListenerButton")),
        KeyBinding::new("ctrl-shift-c", ToggleCapture, None),
        KeyBinding::new("ctrl-shift-l", FocusListenerAddr, None),
        KeyBinding::new("ctrl-n", NewProject, None),
        KeyBinding::new("ctrl-o", OpenProject, None),
        KeyBinding::new("ctrl-shift-w", CloseProject, None),
        KeyBinding::new("ctrl-shift-b", BackUpProject, None),
        KeyBinding::new("ctrl-shift-r", RestoreBackup, None),
        KeyBinding::new("down", SelectNext, None),
        KeyBinding::new("up", SelectPrev, None),
        KeyBinding::new("pagedown", PageNext, None),
        KeyBinding::new("pageup", PagePrev, None),
        KeyBinding::new("home", SelectFirst, None),
        KeyBinding::new("end", SelectLast, None),
        KeyBinding::new("shift-down", ExtendNext, None),
        KeyBinding::new("shift-up", ExtendPrev, None),
        KeyBinding::new("ctrl-t", ToggleBodyView, None),
        KeyBinding::new("ctrl-r", ToggleDirection, None),
        KeyBinding::new("ctrl-pagedown", NextWindow, None),
        KeyBinding::new("ctrl-pageup", PrevWindow, None),
        KeyBinding::new("ctrl-c", CopyBytes, Some("Detail")),
        // Reads failed history pages again, from anywhere in the window; the
        // focused Retry button also takes Enter and Space.
        KeyBinding::new("f5", RetryHistory, None),
        KeyBinding::new("enter", RetryHistory, Some("RetryButton")),
        KeyBinding::new("space", RetryHistory, Some("RetryButton")),
        KeyBinding::new("ctrl-shift-t", ToggleTrustPanel, None),
    ]);
    annotate::bind_keys(cx);
    export::bind_keys(cx);
    scope::bind_keys(cx);
}

/// Tab index of the detail pane, the last main-window stop. The saved-filter
/// panel, the annotation controls, message search and the export panel
/// follow it, in that order.
pub(super) const DETAIL_TAB_INDEX: isize = 8;

pub struct WorkbenchView {
    core: WorkbenchCore,
    snapshot: WorkbenchSnapshot,
    listener_addr_focus: FocusHandle,
    listener_btn_focus: FocusHandle,
    /// HTTPS inspection selection inputs, between the listener address and
    /// the Start button in the Tab order.
    inspect_host_focus: FocusHandle,
    inspect_upstream_focus: FocusHandle,
    inspect_roots_focus: FocusHandle,
    filter_focus: FocusHandle,
    filter_query: String,
    history_filter: HistoryFilter,
    filter_error: Option<String>,
    filter_task: Option<Task<()>>,
    saved_filters: saved_filters::SavedFilters,
    /// Retry button of the history failure banner, between the filter and
    /// the history in the Tab order while a page read has failed.
    retry_focus: FocusHandle,
    history_focus: FocusHandle,
    detail_focus: FocusHandle,
    /// Editable loopback bind address (`127.0.0.1:8080`, `[::1]:8080`, etc.).
    listener_addr_input: String,
    /// Explicit HTTPS host selection applied at the next start.
    inspect_form: inspect::InspectForm,
    /// Why the last start was refused because of the selection.
    inspect_error: Option<String>,
    /// Selection the running session was started with.
    inspect_selected: Option<inspect::InspectIndicator>,
    /// The roots file is being read before a start.
    inspect_resolving: bool,
    /// Foreground watcher waking on committed capture events.
    capture_wake_task: Option<Task<()>>,
    /// Coalesced live history refresh state.
    live_refresh_needed: bool,
    pending_updated_ids: HashSet<ExchangeId>,
    /// History and detail of the open project.
    browse: Option<Browse>,
    /// Why the open project's history cannot be read, if it cannot.
    browse_error: Option<String>,
    /// Last browse session number; every open gets a new one.
    next_session: u64,
    list_scroll: UniformListScrollHandle,
    body_scroll: UniformListScrollHandle,
    body_view: BodyView,
    message_search: message_search::MessageSearch,
    /// Focused body row and, while extending a hex selection, its anchor.
    body_cursor: usize,
    body_anchor: Option<usize>,
    smoke_launch: bool,
    smoke_capture: CaptureSmoke,
    smoke_trust: trust::TrustSmoke,
    /// History row the smoke launch selects after paging the history.
    smoke_row: usize,
    smoke_completed: Rc<Cell<bool>>,
    /// Notes and colors of exchanges: drafts, stored values and saves.
    annotate: annotate::Annotate,
    /// Whether the project CA trust panel is expanded.
    trust_panel_open: bool,
    /// Whether explicit two-step CA regeneration confirmation is active.
    trust_confirm_regen: bool,
    /// Export marks, options and prepared plan (M4.2).
    export: export::ExportUi,
    /// Per-project scope rules, labels and the scope panel.
    scope: scope::ScopeState,
    /// The running project job is the startup `--create`/`--open`.
    startup_pending: bool,
    /// Startup `--create`/`--open` failed; a smoke launch then exits 1.
    startup_failed: bool,
    /// The window was asked to close while a project was open or a project
    /// action was running; the app quits once the project is closed.
    quit_requested: bool,
    project_picker_open: bool,
    backup: backup::BackupState,
}

/// Capture smoke run by a `--smoke-launch` with a project.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CaptureSmoke {
    /// Browse the stored history only.
    #[default]
    Off,
    /// `--smoke-capture`: record one complete exchange (M2.1).
    Exchange,
    /// `--smoke-interrupt`: Stop the listener mid-stream (M2.2).
    Interrupt,
    /// `--smoke-inspect`: inspect an explicitly selected local HTTPS host (M3.2).
    Inspect,
}

impl WorkbenchView {
    pub fn new(
        smoke_launch: bool,
        smoke_capture: CaptureSmoke,
        smoke_trust: trust::TrustSmoke,
        smoke_row: usize,
        startup: Option<StartupProject>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_with_core(
            WorkbenchCore::new(),
            smoke_launch,
            smoke_capture,
            smoke_trust,
            smoke_row,
            startup,
            window,
            cx,
        )
    }

    #[allow(clippy::too_many_arguments)]
    pub fn new_with_store(
        store: Arc<dyn CredentialStore>,
        smoke_launch: bool,
        smoke_capture: CaptureSmoke,
        smoke_trust: trust::TrustSmoke,
        smoke_row: usize,
        startup: Option<StartupProject>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        Self::new_with_core(
            WorkbenchCore::with_credential_store(store),
            smoke_launch,
            smoke_capture,
            smoke_trust,
            smoke_row,
            startup,
            window,
            cx,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new_with_core(
        core: WorkbenchCore,
        smoke_launch: bool,
        smoke_capture: CaptureSmoke,
        smoke_trust: trust::TrustSmoke,
        smoke_row: usize,
        startup: Option<StartupProject>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let snapshot = core.snapshot();
        // Keep `retry_focus` immediately before `history_focus` in Tab order.
        let listener_addr_focus = cx.focus_handle().tab_index(0).tab_stop(true);
        let inspect_host_focus = cx.focus_handle().tab_index(1).tab_stop(true);
        let inspect_upstream_focus = cx.focus_handle().tab_index(2).tab_stop(true);
        let inspect_roots_focus = cx.focus_handle().tab_index(3).tab_stop(true);
        let listener_btn_focus = cx.focus_handle().tab_index(4).tab_stop(true);
        let filter_focus = cx.focus_handle().tab_index(5).tab_stop(true);
        let retry_focus = cx.focus_handle().tab_index(6).tab_stop(true);
        let history_focus = cx.focus_handle().tab_index(7).tab_stop(true);
        let detail_focus = cx.focus_handle().tab_index(DETAIL_TAB_INDEX).tab_stop(true);
        window.focus(&history_focus, cx);
        let scope = scope::ScopeState::new(cx);

        let mut this = Self {
            core,
            snapshot,
            listener_addr_focus,
            listener_btn_focus,
            inspect_host_focus,
            inspect_upstream_focus,
            inspect_roots_focus,
            filter_focus,
            filter_query: String::new(),
            history_filter: HistoryFilter::default(),
            filter_error: None,
            filter_task: None,
            saved_filters: saved_filters::SavedFilters::new(
                cx.focus_handle()
                    .tab_index(saved_filters::TAB_INDEX)
                    .tab_stop(true),
            ),
            retry_focus,
            history_focus,
            detail_focus,
            listener_addr_input: DEFAULT_LISTEN_ADDR.to_string(),
            inspect_form: inspect::InspectForm::default(),
            inspect_error: None,
            inspect_selected: None,
            inspect_resolving: false,
            capture_wake_task: None,
            live_refresh_needed: false,
            pending_updated_ids: HashSet::new(),
            browse: None,
            browse_error: None,
            next_session: 0,
            list_scroll: UniformListScrollHandle::new(),
            body_scroll: UniformListScrollHandle::new(),
            body_view: BodyView::Hex,
            message_search: message_search::MessageSearch::new(cx),
            body_cursor: 0,
            body_anchor: None,
            smoke_launch,
            smoke_capture,
            smoke_trust,
            smoke_row,
            smoke_completed: Rc::new(Cell::new(false)),
            annotate: annotate::Annotate::new(cx),
            trust_panel_open: false,
            trust_confirm_regen: false,
            export: export::ExportUi::new(cx),
            scope,
            startup_pending: false,
            startup_failed: false,
            quit_requested: false,
            project_picker_open: false,
            backup: backup::BackupState::default(),
        };
        let view = cx.entity().downgrade();
        window.on_window_should_close(cx, move |_window, cx| {
            view.update(cx, |this, cx| this.request_quit(cx))
                .unwrap_or(true)
        });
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
    }

    /// Directory offered by project dialogs: the open project's folder, else
    /// the user's home directory.
    fn dialog_directory(&self) -> PathBuf {
        if let ProjectState::Open(info) = &self.snapshot.project
            && let Some(parent) = info.path.parent()
        {
            return parent.to_path_buf();
        }
        std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
            .map(PathBuf::from)
            .or_else(|| std::env::current_dir().ok())
            .unwrap_or_else(|| PathBuf::from("."))
    }

    fn project_files_busy(&self) -> bool {
        self.project_picker_open || self.backup.busy() || self.core.project_busy()
    }

    fn can_pick_project_file(&self) -> bool {
        !self.quit_requested && !self.project_files_busy()
    }

    fn prompt_new_project(&mut self, cx: &mut Context<Self>) {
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
                        this.report(format!("Could not show the file dialog: {err}"), cx)
                    }
                }
                cx.notify();
                this.continue_quit(cx);
            })
            .ok();
        })
        .detach();
    }

    fn prompt_open_project(&mut self, cx: &mut Context<Self>) {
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
                        this.report(format!("Could not show the file dialog: {err}"), cx)
                    }
                }
                cx.notify();
                this.continue_quit(cx);
            })
            .ok();
        })
        .detach();
    }

    // The core reports progress, success and failure in the status line.
    // Once the window is closing, no new project action starts.
    fn create_project(&mut self, path: &Path, cx: &mut Context<Self>) {
        if !self.quit_requested {
            self.start_project_job(ProjectAction::Create(path.to_path_buf()), cx);
        }
    }

    fn open_project(&mut self, path: &Path, cx: &mut Context<Self>) {
        if !self.quit_requested {
            self.start_project_job(ProjectAction::Open(path.to_path_buf()), cx);
        }
    }

    fn close_project(&mut self, cx: &mut Context<Self>) {
        if !self.quit_requested {
            self.start_project_job(ProjectAction::Close, cx);
        }
    }

    /// Handles a request to close the window, returning whether it may close
    /// now. With nothing open and no project action running it may. Otherwise
    /// the window stays up: a running action finishes, the open project is
    /// closed (checkpointing its WAL and releasing the writer claim) on the
    /// background executor, and then the app quits. A failed close still
    /// quits; dropping the handle has released the claim by then.
    fn request_quit(&mut self, cx: &mut Context<Self>) -> bool {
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

    /// Advances a deferred quit after a picker or background action finishes.
    pub(super) fn continue_quit(&mut self, cx: &mut Context<Self>) {
        if !self.quit_requested {
            return;
        }
        if self.project_files_busy() || self.core.listener_busy() || self.core.trust_busy() {
            self.report(
                "Closing the window after the current operation finishes…".to_string(),
                cx,
            );
        } else if self.core.project_info().is_some() {
            self.start_project_job(ProjectAction::Close, cx);
        } else {
            cx.quit();
        }
    }

    /// Runs a project action on the background executor; opening or closing a
    /// project with a large WAL can take seconds. The core refuses another
    /// project action until this one finishes, while the window keeps
    /// rendering and handling input.
    ///
    /// Any active capture listener is stopped and flushed by `ProjectJob::run`
    /// before closing the project. The history and detail readers of the
    /// previous project are closed first, on the same background task, after
    /// any read in flight ends.
    fn start_project_job(&mut self, action: ProjectAction, cx: &mut Context<Self>) {
        if self.project_picker_open || self.backup.busy() {
            return;
        }
        let previous_project = self.core.project_info().map(|info| info.id.clone());
        let job = self.core.begin_project_job(action);
        self.refresh(cx);
        let Ok(job) = job else {
            return;
        };
        self.backup = backup::BackupState::default();
        self.capture_wake_task = None;
        self.live_refresh_needed = false;
        self.pending_updated_ids.clear();
        self.trust_panel_open = false;
        self.trust_confirm_regen = false;
        self.reset_export();
        self.message_search.close();
        self.annotate.forget_stored();
        self.filter_task = None;
        self.saved_filters.reset();
        self.scope.reset();
        let readers = self.browse.take().map(|b| b.readers()).unwrap_or_default();
        self.browse_error = None;
        let work = cx.background_executor().spawn(async move {
            browse::close_readers(readers);
            job.run()
        });
        cx.spawn(async move |this, cx| {
            let outcome = work.await;
            this.update(cx, |this, cx| {
                let result = this.core.finish_project_job(outcome);
                let current_project = this.core.project_info().map(|info| info.id.clone());
                if current_project != previous_project || result.is_ok() {
                    this.filter_query.clear();
                    this.filter_error = None;
                    this.history_filter = HistoryFilter::default();
                }
                this.load_scope_rules();
                if this.core.project_info().is_some() && !this.quit_requested {
                    this.load_saved_filters();
                    this.start_browse(cx);
                }
                if std::mem::take(&mut this.startup_pending) {
                    this.startup_failed = result.is_err();
                }
                this.refresh(cx);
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

    pub(super) fn refresh(&mut self, cx: &mut Context<Self>) {
        self.snapshot = self.core.snapshot();
        self.consume_notifications();
        cx.notify();
    }

    fn report(&mut self, message: String, cx: &mut Context<Self>) {
        self.snapshot.status_line = message;
        cx.notify();
    }

    fn update_filter(&mut self, query: String, cx: &mut Context<Self>) {
        self.filter_query = query;
        self.filter_error = None;
        let timer = cx.background_executor().timer(Duration::from_millis(150));
        self.filter_task = Some(cx.spawn(async move |view, cx| {
            timer.await;
            view.update(cx, |this, cx| {
                match HistoryFilter::parse(&this.filter_query) {
                    Ok(filter) => {
                        this.filter_error = None;
                        if filter != this.history_filter {
                            this.history_filter = filter;
                            this.reload_filtered_history(true, cx);
                        }
                    }
                    Err(error) => {
                        this.show_filter_error(&error);
                    }
                }
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    fn show_filter_error(&mut self, error: &workbench_core::browse::FilterError) {
        let offset = self.filter_query.floor_char_boundary(error.offset);
        let column = self.filter_query[..offset].chars().count() + 1;
        self.filter_error = Some(format!(
            "Filter error at column {column}. {error}. Previous results remain visible."
        ));
    }

    fn consume_notifications(&mut self) {
        let batch = self.core.drain_notifications();
        let active_project = self.core.project_info().map(|info| info.id.clone());
        let mut scope_changed = false;
        for notification in &batch.notifications {
            match notification {
                CoreNotification::ExchangeRecorded { project_id, .. }
                    if active_project.as_ref() == Some(project_id) =>
                {
                    self.live_refresh_needed = true;
                }
                CoreNotification::ExchangeUpdated {
                    project_id,
                    exchange_id,
                } if active_project.as_ref() == Some(project_id) => {
                    self.live_refresh_needed = true;
                    self.pending_updated_ids.insert(*exchange_id);
                }
                CoreNotification::ScopeUpdated { project_id }
                    if active_project.as_ref() == Some(project_id) =>
                {
                    scope_changed = true;
                }
                CoreNotification::FilterUpdated { .. }
                | CoreNotification::FilterCleared
                | CoreNotification::ProjectOpened { .. }
                | CoreNotification::ProjectClosed { .. }
                | CoreNotification::ExchangeRecorded { .. }
                | CoreNotification::ExchangeUpdated { .. }
                | CoreNotification::AnnotationUpdated { .. }
                | CoreNotification::ListenerStarted { .. }
                | CoreNotification::ListenerStopped { .. }
                | CoreNotification::ListenerFailed { .. }
                | CoreNotification::TrustUpdated { .. }
                | CoreNotification::ScopeUpdated { .. } => {}
            }
        }
        if scope_changed {
            self.load_scope_rules();
        }
        if batch.dropped > 0 {
            self.live_refresh_needed = true;
            self.snapshot.status_line = format!(
                "{} ({} earlier updates collapsed)",
                self.snapshot.status_line, batch.dropped
            );
        }
    }
}

impl Render for WorkbenchView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.restore_annotation_focus(window, cx);
        let filter_focused = self.filter_focus.is_focused(window);
        let history_focused = self.history_focus.is_focused(window);
        let detail_focused = self.detail_focus.is_focused(window);

        let filter_display = if self.filter_query.is_empty() && !filter_focused {
            "method = GET and host = example.test and status = 200".to_string()
        } else if filter_focused {
            format!("{}▏", self.filter_query)
        } else {
            self.filter_query.clone()
        };

        let retry_hint = if self.history_failure().is_some() {
            " · F5 retry history"
        } else {
            ""
        };
        let status_text = format!(
            "{}{retry_hint} · Ctrl+Shift+E export · Ctrl+Shift+T trust · Ctrl+Shift+S scope · Ctrl+Shift+C capture · Ctrl+N new · Ctrl+O open · Ctrl+Shift+W close · Ctrl+L filter · Ctrl+1 history · Ctrl+2 detail · Ctrl+3 note · Ctrl+S save note · Tab cycle · Up/Down select",
            self.snapshot.status_line
        );
        let listener_controls = self.render_listener_controls(window, cx);
        let inspect_controls = self.render_inspect_controls(window, cx);
        let listener_error = self.render_listener_error();
        let trust_button = self.render_trust_toolbar_button(cx);
        let trust_alert = self.render_trust_alert(cx);
        let trust_panel = self.render_trust_panel(cx);
        let export_bar = self.render_export_bar(cx);
        let export_panel = self.render_export_panel(window, cx);
        let backup_controls = self.render_backup_controls(cx);
        let project_file_actions_available = self.can_pick_project_file();
        let scope_button = self.render_scope_toolbar_button(cx);
        let scope_panel = self.render_scope_panel(window, cx);
        let history_failure = self.render_history_failure(window, cx);
        let project_open = matches!(self.snapshot.project, ProjectState::Open(_));
        let project_label = self.snapshot.project.label();
        let history = self.render_history(cx);
        let detail = self.render_detail(window, cx);
        let saved_filters = self.render_saved_filters(window, cx);
        let filter_error = self.filter_error.clone();

        let el = div()
            .id("workbench")
            .role(Role::Application)
            .aria_label(self.snapshot.window_title)
            .key_context("Workbench")
            .on_action(cx.listener(|this, _: &FocusFilter, w, cx| w.focus(&this.filter_focus, cx)))
            .on_action(
                cx.listener(|this, _: &FocusHistory, w, cx| w.focus(&this.history_focus, cx)),
            )
            .on_action(cx.listener(|this, _: &FocusDetail, w, cx| w.focus(&this.detail_focus, cx)))
            .on_action(
                cx.listener(|this, _: &FocusMessageSearch, w, cx| this.focus_message_search(w, cx)),
            )
            .on_action(
                cx.listener(|this, _: &annotate::FocusAnnotationNote, w, cx| {
                    this.focus_annotation_note(w, cx)
                }),
            )
            .on_action(cx.listener(|this, _: &FocusListenerAddr, w, cx| {
                w.focus(&this.listener_addr_focus, cx)
            }))
            .on_action(cx.listener(|this, _: &ListenerAddrBackspace, _w, cx| {
                this.listener_addr_backspace(cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleCapture, _w, cx| this.toggle_capture(cx)))
            .on_action(cx.listener(|_, _: &CycleFocus, w, cx| w.focus_next(cx)))
            .on_action(cx.listener(|_, _: &CycleFocusBack, w, cx| w.focus_prev(cx)))
            .on_action(cx.listener(|this, _: &NewProject, _w, cx| this.prompt_new_project(cx)))
            .on_action(cx.listener(|this, _: &OpenProject, _w, cx| this.prompt_open_project(cx)))
            .on_action(cx.listener(|this, _: &CloseProject, _w, cx| this.close_project(cx)))
            .on_action(cx.listener(|this, _: &BackUpProject, _w, cx| this.prompt_backup(cx)))
            .on_action(cx.listener(|this, _: &RestoreBackup, _w, cx| this.prompt_restore(cx)))
            .on_action(cx.listener(|this, _: &ToggleBodyView, _w, cx| this.toggle_body_view(cx)))
            .on_action(cx.listener(|this, _: &ToggleDirection, _w, cx| this.toggle_direction(cx)))
            .on_action(cx.listener(|this, _: &NextWindow, _w, cx| this.step_window(1, cx)))
            .on_action(cx.listener(|this, _: &PrevWindow, _w, cx| this.step_window(-1, cx)))
            .on_action(cx.listener(|this, _: &RetryHistory, w, cx| this.retry_history(w, cx)))
            .on_action(cx.listener(|this, _: &ToggleSavedFilters, w, cx| {
                this.toggle_saved_filters(w, cx);
            }))
            .on_action(
                cx.listener(|this, _: &ToggleTrustPanel, _w, cx| this.toggle_trust_panel(cx)),
            )
            .map(|el| self.on_export_actions(el, cx))
            .on_action(cx.listener(|this, _: &scope::ToggleScopePanel, w, cx| {
                this.toggle_scope_panel(w, cx)
            }))
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(0x1e1e2e))
            .text_color(rgb(0xcdd6f4))
            .text_sm()
            .child(
                div()
                    .id("toolbar")
                    .role(Role::Toolbar)
                    .aria_label("Project and listener")
                    .flex()
                    .items_center()
                    .gap_3()
                    .px_3()
                    .py_1()
                    .bg(rgb(0x181825))
                    .child(
                        div()
                            .id("project-status")
                            .role(Role::Label)
                            .aria_label(project_label.clone())
                            .child(format!("Project: {project_label}")),
                    )
                    .child(toolbar_button(
                        "new-project",
                        "New project… (Ctrl+N)",
                        "New…",
                        project_file_actions_available,
                        cx.listener(|this, _, _w, cx| this.prompt_new_project(cx)),
                    ))
                    .child(toolbar_button(
                        "open-project",
                        "Open project… (Ctrl+O)",
                        "Open…",
                        project_file_actions_available,
                        cx.listener(|this, _, _w, cx| this.prompt_open_project(cx)),
                    ))
                    .when(project_open, |d| {
                        d.child(toolbar_button(
                            "close-project",
                            "Close project (Ctrl+Shift+W)",
                            "Close",
                            project_file_actions_available,
                            cx.listener(|this, _, _w, cx| this.close_project(cx)),
                        ))
                    })
                    .children(trust_button)
                    .children(scope_button)
                    .child(listener_controls)
                    .child(div().text_color(rgb(0x9399b2)).child(match &self.browse {
                        Some(b) if !b.session.exhausted() => format!(
                            "{} exchanges · {} paged",
                            self.snapshot.exchange_count,
                            b.session.row_count()
                        ),
                        _ => format!("{} exchanges", self.snapshot.exchange_count),
                    })),
            )
            .child(inspect_controls)
            .children(listener_error)
            .children(trust_alert)
            .children(trust_panel)
            .children(scope_panel)
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_1()
                    .child(div().child("Filter"))
                    .child(
                        div()
                            .id("filter")
                            .test_support()
                            .role(Role::SearchInput)
                            .aria_label("History filter")
                            .aria_value(self.filter_query.clone())
                            .aria_placeholder("Filter history")
                            .key_context("Filter")
                            .track_focus(&self.filter_focus)
                            .on_key_down(cx.listener(|this, e: &KeyDownEvent, _w, cx| {
                                let m = &e.keystroke.modifiers;
                                if m.control || m.alt || m.platform {
                                    return;
                                }
                                if let Some(ch) = &e.keystroke.key_char
                                    && !ch.chars().any(char::is_control)
                                {
                                    let next = format!("{}{}", this.filter_query, ch);
                                    this.update_filter(next, cx);
                                    cx.stop_propagation();
                                }
                            }))
                            .on_action(cx.listener(|this, _: &FilterBackspace, _w, cx| {
                                let mut next = this.filter_query.clone();
                                next.pop();
                                this.update_filter(next, cx);
                            }))
                            .on_action(cx.listener(|this, _: &ClearFilter, _w, cx| {
                                this.update_filter(String::new(), cx);
                            }))
                            .on_action(cx.listener(|this, _: &PasteFilter, _w, cx| {
                                if let Some(text) =
                                    cx.read_from_clipboard().and_then(|item| item.text())
                                {
                                    let text = text.replace(['\r', '\n', '\t'], " ");
                                    this.update_filter(format!("{}{text}", this.filter_query), cx);
                                }
                            }))
                            .on_click(cx.listener(|this, _, w, cx| w.focus(&this.filter_focus, cx)))
                            .flex_1()
                            .px_2()
                            .py_0p5()
                            .rounded_sm()
                            .font_family(MONO)
                            .bg(rgb(0x11111b))
                            .border_1()
                            .border_color(if filter_focused {
                                rgb(0xf5c2e7)
                            } else {
                                rgb(0x45475a)
                            })
                            .when(self.filter_query.is_empty() && !filter_focused, |d| {
                                d.text_color(rgb(0x6c7086))
                            })
                            .child(filter_display),
                    )
                    .children(self.render_saved_filter_button(cx)),
            )
            .when_some(filter_error, |d, error| {
                d.child(
                    div()
                        .id("filter-error")
                        .test_support()
                        .role(Role::Alert)
                        .aria_label(error.clone())
                        .px_3()
                        .text_xs()
                        .text_color(rgb(0xf9e2af))
                        .child(error),
                )
            })
            .children(saved_filters)
            .child(backup_controls)
            // Outside the history listbox, so its Retry button is not read
            // as part of the list.
            .children(history_failure)
            .children(export_bar)
            .children(export_panel)
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .id("history")
                            .test_support()
                            .role(Role::ListBox)
                            .aria_label("Exchange history")
                            .key_context("History")
                            .track_focus(&self.history_focus)
                            .on_action(
                                cx.listener(|this, _: &SelectNext, _, cx| {
                                    this.move_selection(1, cx)
                                }),
                            )
                            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| {
                                this.move_selection(-1, cx)
                            }))
                            .on_action(cx.listener(|this, _: &PageNext, _, cx| {
                                this.move_selection(PAGE_ROWS, cx)
                            }))
                            .on_action(cx.listener(|this, _: &PagePrev, _, cx| {
                                this.move_selection(-PAGE_ROWS, cx)
                            }))
                            .on_action(
                                cx.listener(|this, _: &SelectFirst, _, cx| this.select_row(0, cx)),
                            )
                            .on_action(
                                cx.listener(|this, _: &SelectLast, _, cx| this.select_last(cx)),
                            )
                            .map(|el| self.on_history_export_actions(el, cx))
                            .on_click(
                                cx.listener(|this, _, w, cx| w.focus(&this.history_focus, cx)),
                            )
                            .w(relative(0.5))
                            .flex()
                            .flex_col()
                            .border_r_1()
                            .border_color(if history_focused {
                                rgb(0xf5c2e7)
                            } else {
                                rgb(0x313244)
                            })
                            .when(history_focused, |d| d.border_1())
                            .child(
                                div()
                                    .flex()
                                    .gap_2()
                                    .px_2()
                                    .py_1()
                                    .font_family(MONO)
                                    .text_xs()
                                    .text_color(rgb(0x9399b2))
                                    .child(div().w(px(16.)).child("✓"))
                                    .child(div().w(px(56.)).child("#"))
                                    .child(div().w(px(40.)).child("Scope"))
                                    .child(div().w(px(64.)).child("Method"))
                                    .child(div().w(px(150.)).child("Host"))
                                    .child(div().flex_1().child("Path"))
                                    .child(div().w(px(44.)).child("Status"))
                                    .child(div().w(px(136.)).child("State")),
                            )
                            .child(history),
                    )
                    .child(
                        div()
                            .id("detail")
                            .role(Role::Document)
                            .aria_label("Exchange detail")
                            .key_context("Detail")
                            .track_focus(&self.detail_focus)
                            .on_action(cx.listener(|this, _: &SelectNext, _, cx| {
                                this.move_body_cursor(1, false, cx)
                            }))
                            .on_action(cx.listener(|this, _: &SelectPrev, _, cx| {
                                this.move_body_cursor(-1, false, cx)
                            }))
                            .on_action(cx.listener(|this, _: &ExtendNext, _, cx| {
                                this.move_body_cursor(1, true, cx)
                            }))
                            .on_action(cx.listener(|this, _: &ExtendPrev, _, cx| {
                                this.move_body_cursor(-1, true, cx)
                            }))
                            .on_action(cx.listener(|this, _: &PageNext, _, cx| {
                                this.move_body_cursor(PAGE_ROWS, false, cx)
                            }))
                            .on_action(cx.listener(|this, _: &PagePrev, _, cx| {
                                this.move_body_cursor(-PAGE_ROWS, false, cx)
                            }))
                            .on_action(
                                cx.listener(|this, _: &CopyBytes, _, cx| this.copy_body_bytes(cx)),
                            )
                            .on_click(cx.listener(|this, _, w, cx| w.focus(&this.detail_focus, cx)))
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .when(detail_focused, |d| d.border_1().border_color(rgb(0xf5c2e7)))
                            .child(detail),
                    ),
            )
            .child(
                div()
                    .id("statusbar")
                    .role(Role::Status)
                    .aria_label(status_text.clone())
                    .px_3()
                    .py_0p5()
                    .bg(rgb(0x181825))
                    .text_xs()
                    .child(status_text),
            );

        if self.smoke_launch && !self.smoke_completed.get() {
            let done = self.smoke_completed.clone();
            let view = cx.entity().downgrade();
            el.child(
                canvas(
                    |_, _, _| (),
                    move |_, _, window, cx| {
                        if !done.replace(true) {
                            let scale = window.scale_factor();
                            let viewport = window.viewport_size();
                            let gpu = window.gpu_specs().map_or_else(
                                || "unknown".to_string(),
                                |g| format!("{} (software={})", g.device_name, g.is_software_emulated),
                            );
                            eprintln!(
                                "workbench-desktop: window ready (os={}, arch={}, scale={scale:.2}, viewport={:.0}x{:.0}, gpu={gpu}, first_frame_painted=true)",
                                std::env::consts::OS,
                                std::env::consts::ARCH,
                                viewport.width.as_f32(),
                                viewport.height.as_f32(),
                            );
                            // Quit from a foreground task rather than `cx.defer`: `open_window`
                            // paints the first frame synchronously inside `on_finish_launching`,
                            // before Linux's `calloop::EventLoop::run` starts and clears its
                            // `stop` flag. A foreground task runs once the event loop is active
                            // on every platform.
                            cx.spawn(async move |cx| {
                                // Count foreground timer wake-ups while the
                                // startup project job runs in the background.
                                let mut ticks = 0u32;
                                while view
                                    .read_with(cx, |this, _| this.core.project_busy())
                                    .unwrap_or(false)
                                {
                                    cx.background_executor()
                                        .timer(Duration::from_millis(5))
                                        .await;
                                    ticks += 1;
                                }
                                let Ok((project_line, status_line, failed)) =
                                    view.read_with(cx, |this, _| {
                                        let snapshot = this.core.snapshot();
                                        (
                                            smoke_project_line(&snapshot.project),
                                            snapshot.status_line,
                                            this.startup_failed,
                                        )
                                    })
                                else {
                                    return;
                                };
                                eprintln!("workbench-desktop: {project_line}");
                                eprintln!("workbench-desktop: status: {status_line}");
                                eprintln!(
                                    "workbench-desktop: foreground ticks during startup project job: {ticks}"
                                );
                                if failed {
                                    // A failed startup action leaves nothing open.
                                    std::process::exit(1);
                                }
                                let smoke_mode = view
                                    .read_with(cx, |this, _| {
                                        this.core.project_info().map(|_| {
                                            (
                                                this.smoke_capture,
                                                this.smoke_trust.clone(),
                                                this.smoke_row,
                                            )
                                        })
                                    })
                                    .ok()
                                    .flatten();
                                if let Some((do_capture, do_trust, row)) = smoke_mode {
                                    let (lines, ok) = if do_trust != trust::TrustSmoke::Off {
                                        trust::smoke_trust(view.clone(), do_trust, cx).await
                                    } else {
                                        match do_capture {
                                            CaptureSmoke::Exchange => {
                                                capture::smoke_capture(view.clone(), cx).await
                                            }
                                            CaptureSmoke::Interrupt => {
                                                capture::smoke_interrupt(view.clone(), cx).await
                                            }
                                            CaptureSmoke::Inspect => {
                                                inspect_smoke::smoke_inspect(view.clone(), cx)
                                                    .await
                                            }
                                            CaptureSmoke::Off => {
                                                browse::smoke_browse(view.clone(), row, cx).await
                                            }
                                        }
                                    };
                                    for line in lines {
                                        eprintln!("workbench-desktop: {line}");
                                    }
                                    if !ok {
                                        std::process::exit(1);
                                    }
                                }
                                // Quit through the window-close path: an open
                                // project is closed (checkpoint and writer
                                // claim release) off the UI thread first.
                                let close_now = view
                                    .update(cx, |this, cx| this.request_quit(cx))
                                    .unwrap_or(true);
                                if close_now {
                                    cx.update(|cx| cx.quit());
                                }
                            })
                            .detach();
                        }
                    },
                )
                .absolute()
                .size_0(),
            )
        } else {
            el
        }
    }
}

fn smoke_project_line(project: &ProjectState) -> String {
    match project {
        ProjectState::Open(info) => format!(
            "project=open id={} format=v{} path={}",
            info.id,
            info.format_version,
            info.path.display()
        ),
        ProjectState::Closed => "project=closed".to_string(),
        ProjectState::Busy(activity) => format!("project=busy ({activity})"),
    }
}

fn toolbar_button(
    id: &'static str,
    label: &'static str,
    text: &'static str,
    enabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> impl IntoElement {
    div()
        .id(id)
        .role(Role::Button)
        .aria_label(label)
        .px_2()
        .rounded_sm()
        .border_1()
        .border_color(rgb(0x45475a))
        .when(enabled, |d| {
            d.cursor_pointer()
                .hover(|d| d.bg(rgb(0x313244)))
                .on_click(on_click)
        })
        .when(!enabled, |d| d.text_color(rgb(0x9399b2)))
        .child(text)
        .a11y_disabled(!enabled)
}
