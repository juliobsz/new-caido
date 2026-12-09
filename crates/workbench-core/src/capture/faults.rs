//! Deterministic, bounded storage fault injection for capture tests (M2.2).
//!
//! Compiled only for this crate's tests and for the `test-faults` feature,
//! which the desktop crate enables for its own tests. Production builds have
//! no fault hooks. Faults act on the capture writer thread, before a command
//! reaches SQLite, so a test can slow, stall or fail storage without filling a
//! disk:
//!
//! - [`pause_writer`](StorageFaults::pause_writer) holds the writer before its
//!   next command until [`resume_writer`](StorageFaults::resume_writer), or
//!   for at most [`MAX_WRITER_HOLD`], so a test that fails while storage is
//!   paused cannot leave the writer (and the session's Drop) blocked forever.
//! - [`fail_body_appends_after_bytes`](StorageFaults::fail_body_appends_after_bytes)
//!   lets body appends commit up to a byte budget and fails every append that
//!   would exceed it with an I/O error, while small terminal-state updates
//!   still commit.
//! - [`fail_all_writes_after_bytes`](StorageFaults::fail_all_writes_after_bytes)
//!   also fails every write after the budget is exceeded, including
//!   terminal-state updates and the final sweep, so the database cannot
//!   record the failure at all.
//! - [`cap_database_pages`](StorageFaults::cap_database_pages) applies a
//!   connection-local `max_page_count` relative to the project's current size
//!   when the writer starts, so growth beyond it fails with a real
//!   `SQLITE_FULL` from SQLite.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use rusqlite::ffi;

use crate::project::{Project, ProjectError};

const UNSET: usize = usize::MAX;

/// Longest a paused writer is held before the pause lapses on its own. Far
/// longer than any intended pause or stall timeout in the tests; it only
/// bounds a test that panicked without resuming storage.
pub const MAX_WRITER_HOLD: Duration = Duration::from_secs(60);

#[derive(Debug, Default)]
struct FaultState {
    paused: Mutex<bool>,
    resumed: Condvar,
    /// Whether the writer is currently held by `pause_writer`.
    holding: AtomicBool,
    appends_seen: AtomicUsize,
    /// Body bytes the writer has let through to SQLite.
    bytes_passed: AtomicUsize,
    fail_appends_after: AtomicUsize,
    fail_all_after: AtomicUsize,
    /// Set once the all-writes budget has been exceeded.
    all_tripped: AtomicBool,
    page_headroom: Mutex<Option<u64>>,
    commands_failed: AtomicUsize,
}

/// Shared handle to injected storage faults for one capture session.
#[derive(Clone, Debug)]
pub struct StorageFaults {
    state: Arc<FaultState>,
}

impl Default for StorageFaults {
    fn default() -> Self {
        Self::new()
    }
}

impl PartialEq for StorageFaults {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.state, &other.state)
    }
}

impl Eq for StorageFaults {}

impl StorageFaults {
    pub fn new() -> Self {
        let state = FaultState::default();
        state.fail_appends_after.store(UNSET, Ordering::Release);
        state.fail_all_after.store(UNSET, Ordering::Release);
        Self {
            state: Arc::new(state),
        }
    }

    /// Holds the writer thread before its next command until resumed.
    pub fn pause_writer(&self) {
        *self.lock_paused() = true;
    }

    /// Releases a paused writer.
    pub fn resume_writer(&self) {
        *self.lock_paused() = false;
        self.state.resumed.notify_all();
    }

    /// Whether the writer is currently held before a command.
    pub fn writer_held(&self) -> bool {
        self.state.holding.load(Ordering::Acquire)
    }

    /// Lets body appends through while their total stays within `bytes`;
    /// fails every append that would exceed it. Other writes still commit.
    pub fn fail_body_appends_after_bytes(&self, bytes: usize) {
        self.state
            .fail_appends_after
            .store(bytes, Ordering::Release);
    }

    /// Like [`fail_body_appends_after_bytes`](Self::fail_body_appends_after_bytes),
    /// but once the budget is exceeded every later write of any kind fails too,
    /// including terminal-state updates and the final sweep.
    pub fn fail_all_writes_after_bytes(&self, bytes: usize) {
        self.state.fail_all_after.store(bytes, Ordering::Release);
    }

    /// Body bytes the writer let through to SQLite.
    pub fn bytes_passed(&self) -> usize {
        self.state.bytes_passed.load(Ordering::Acquire)
    }

    /// Caps the database at its current page count plus `pages` when the
    /// capture writer starts.
    pub fn cap_database_pages(&self, pages: u64) {
        *self
            .state
            .page_headroom
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(pages);
    }

    /// Number of body appends the writer has received.
    pub fn appends_seen(&self) -> usize {
        self.state.appends_seen.load(Ordering::Acquire)
    }

    /// Number of commands that failed by injection.
    pub fn commands_failed(&self) -> usize {
        self.state.commands_failed.load(Ordering::Acquire)
    }

    fn lock_paused(&self) -> std::sync::MutexGuard<'_, bool> {
        self.state.paused.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn on_writer_start(&self, project: &mut Project) {
        let headroom = *self
            .state
            .page_headroom
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(pages) = headroom {
            project.cap_pages_for_test(pages);
        }
    }

    /// Runs before each writer command (and once before the final sweep with
    /// `append_len == None`). Blocks while paused; returns an injected error
    /// if the command must fail.
    pub(crate) fn before_command(
        &self,
        append_len: Option<usize>,
        project: &Project,
    ) -> Option<ProjectError> {
        {
            let mut paused = self.lock_paused();
            let held_since = Instant::now();
            while *paused {
                if held_since.elapsed() >= MAX_WRITER_HOLD {
                    *paused = false;
                    break;
                }
                self.state.holding.store(true, Ordering::Release);
                paused = self
                    .state
                    .resumed
                    .wait_timeout(paused, Duration::from_millis(50))
                    .map(|(guard, _)| guard)
                    .unwrap_or_else(|p| p.into_inner().0);
            }
            self.state.holding.store(false, Ordering::Release);
        }
        let fail_all = self.state.fail_all_after.load(Ordering::Acquire);
        let fail_appends = self.state.fail_appends_after.load(Ordering::Acquire);
        let fails = match append_len {
            Some(len) => {
                self.state.appends_seen.fetch_add(1, Ordering::AcqRel);
                let passed = self.state.bytes_passed.load(Ordering::Acquire);
                let total = passed.saturating_add(len);
                let over_all = fail_all != UNSET && total > fail_all;
                if over_all {
                    self.state.all_tripped.store(true, Ordering::Release);
                }
                let fails = self.state.all_tripped.load(Ordering::Acquire)
                    || over_all
                    || (fail_appends != UNSET && total > fail_appends);
                if !fails {
                    self.state.bytes_passed.store(total, Ordering::Release);
                }
                fails
            }
            None => self.state.all_tripped.load(Ordering::Acquire),
        };
        if !fails {
            return None;
        }
        self.state.commands_failed.fetch_add(1, Ordering::AcqRel);
        Some(ProjectError::Storage {
            path: project.info().path.clone(),
            source: rusqlite::Error::SqliteFailure(
                ffi::Error::new(ffi::SQLITE_IOERR),
                Some("injected test storage fault".to_string()),
            ),
        })
    }
}
