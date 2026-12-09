//! Headless core library for the HTTP inspection workbench.
//!
//! This crate owns UI-independent domain state, notifications and the
//! deterministic synthetic release fixture ([`fixture`]), and must stay
//! runnable in test and future CLI processes with no windowing or display
//! server. Local projects live in [`project`]; HTTP/HTTPS capture is added in
//! later slices.

pub mod fixture;
pub mod project;

use std::collections::VecDeque;
use std::path::{Path, PathBuf};

pub use project::{Project, ProjectError, ProjectId, ProjectInfo};

/// A project lifecycle step that blocks on disk I/O.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProjectAction {
    Create(PathBuf),
    Open(PathBuf),
    Close,
}

/// Blocking work of one project action, detached from [`WorkbenchCore`] by
/// [`WorkbenchCore::begin_project_job`] so it can run off the UI thread.
/// Closing checkpoints the WAL into the database and opening may replay a
/// large WAL, so either can take seconds.
#[derive(Debug)]
#[must_use = "run the job and pass its outcome to `finish_project_job`"]
pub struct ProjectJob {
    previous: Option<Project>,
    action: ProjectAction,
}

impl ProjectJob {
    /// Closes the previously open project, if any, then creates or opens the
    /// requested one unless that close failed.
    pub fn run(self) -> ProjectJobOutcome {
        let closed = self.previous.map(|project| {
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
        ProjectJobOutcome {
            action: self.action,
            closed,
            opened,
        }
    }
}

/// Result of [`ProjectJob::run`], applied by
/// [`WorkbenchCore::finish_project_job`].
#[derive(Debug)]
pub struct ProjectJobOutcome {
    action: ProjectAction,
    closed: Option<(ProjectInfo, Result<(), ProjectError>)>,
    opened: Option<Result<Project, ProjectError>>,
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
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListenerState {
    Stopped,
}

impl ListenerState {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Stopped => "Listener stopped",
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
    FilterUpdated { query: String },
    FilterCleared,
    ProjectOpened { id: ProjectId },
    ProjectClosed { id: ProjectId },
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
    pub filter_query: String,
    pub exchange_count: usize,
    pub empty_history: EmptyHistoryReason,
    pub detail: DetailStatus,
    pub status_line: String,
}

/// Headless workbench core state machine for the M0.2 build baseline.
#[derive(Debug)]
pub struct WorkbenchCore {
    project: Option<Project>,
    /// Path and activity of the project job in flight, if any.
    project_job: Option<(PathBuf, String)>,
    listener: ListenerState,
    filter_query: String,
    status_line: String,
    notification_capacity: usize,
    notifications: VecDeque<CoreNotification>,
    dropped_notifications: usize,
}

impl Default for WorkbenchCore {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkbenchCore {
    /// Creates a new headless workbench core with default bounded notification
    /// capacity.
    pub fn new() -> Self {
        Self::with_notification_capacity(DEFAULT_NOTIFICATION_CAPACITY)
    }

    /// Creates a new headless workbench core with a bounded notification queue.
    /// A requested capacity of `0` is clamped to `1`.
    pub fn with_notification_capacity(capacity: usize) -> Self {
        let notification_capacity = capacity.max(1);
        Self {
            project: None,
            project_job: None,
            listener: ListenerState::Stopped,
            filter_query: String::new(),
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
            listener: self.listener,
            filter_query: self.filter_query.clone(),
            exchange_count: 0,
            empty_history,
            detail: DetailStatus::Empty(empty_history),
            status_line: self.status_line.clone(),
        }
    }

    /// Returns the open project's identity, if any.
    pub fn project_info(&self) -> Option<&ProjectInfo> {
        self.project.as_ref().map(Project::info)
    }

    fn project_state(&self) -> ProjectState {
        if let Some((_, activity)) = &self.project_job {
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
    /// open project, if any; run it on a background thread and pass its
    /// outcome to [`finish_project_job`](Self::finish_project_job). Until
    /// then the snapshot reports [`ProjectState::Busy`] and further project
    /// actions are refused with [`ProjectError::ActionInProgress`].
    pub fn begin_project_job(&mut self, action: ProjectAction) -> Result<ProjectJob, ProjectError> {
        if let Some((path, _)) = &self.project_job {
            let err = ProjectError::ActionInProgress { path: path.clone() };
            self.status_line = err.to_string();
            return Err(err);
        }
        let open = self.project_info();
        let (path, activity) = match &action {
            ProjectAction::Create(path) => (path.clone(), format!("Creating {}…", file_name(path))),
            ProjectAction::Open(path) => (path.clone(), format!("Opening {}…", file_name(path))),
            ProjectAction::Close => match open {
                Some(info) => (
                    info.path.clone(),
                    format!("Closing {}…", info.display_name()),
                ),
                None => (PathBuf::new(), "Closing…".to_string()),
            },
        };
        if self.project.is_some() || !matches!(action, ProjectAction::Close) {
            self.status_line = activity.clone();
        }
        self.project_job = Some((path, activity));
        Ok(ProjectJob {
            previous: self.project.take(),
            action,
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
        let ProjectJobOutcome {
            action,
            closed,
            opened,
        } = outcome;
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
            self.status_line = format!("Closed project {}.", info.display_name());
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
                self.status_line = format!(
                    "{} project {} · ID {} · format v{}",
                    if verb == "create" {
                        "Created"
                    } else {
                        "Opened"
                    },
                    info.display_name(),
                    info.id.short(),
                    info.format_version,
                );
                self.push_notification(CoreNotification::ProjectOpened {
                    id: info.id.clone(),
                });
                self.project = Some(project);
                Ok(Some(info))
            }
            Err(err) => {
                self.status_line = format!("Could not {verb} project: {err}");
                Err(err)
            }
        }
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
