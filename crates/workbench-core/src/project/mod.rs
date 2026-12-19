//! Local project storage: one SQLite database per project (ADR 0002,
//! `docs/specs/projects.md`).
//!
//! A project is a single database file plus sidecars in the same directory:
//! SQLite's `-wal` and `-shm` files and a `.lock` file that carries the
//! OS-released writer claim. All four are created user-private and persist
//! across closes; a clean close checkpoints and truncates the `-wal` to zero
//! bytes. The format is plaintext; stored captures can contain credentials and
//! other secrets.
//!
//! Opening follows a fixed order so that nothing is written to a project this
//! build does not understand:
//!
//! 1. Resolve the path and refuse a detectable network filesystem.
//! 2. Detect the format read-only from the main file and committed WAL frames,
//!    with no SQLite connection (see `inspect`).
//! 3. Take the exclusive writer lock, then repeat detection under the claim.
//! 4. Validate the project record and schema on a probe connection that never
//!    checkpoints or touches `-shm` (see `validate`). If SQLite still refuses
//!    the file, the empty `-wal` and `-shm` files this open created are
//!    removed again; the main file and existing sidecars are byte-for-byte
//!    unchanged and only the `.lock` sidecar may remain.
//! 5. If the validated project uses an older schema (v1 from M1.1, v2 from
//!    M1.2–M2.2 or v3 from M3.1–M3.2), create and verify a recoverable user-private SQLite
//!    online-backup snapshot before applying the schema migration in one
//!    transaction.
//! 6. Open the project's WAL connection read-write and recover any orphaned
//!    active capture records to `Interrupted` while leaving already-terminal
//!    records and committed bytes intact.

mod annotation;
mod exchange;
mod inspect;
mod records;
mod saved_filters;
mod scope;
mod snapshot;
mod storage;
mod tool_store;
mod websocket_store;
pub use saved_filters::{SavedFilterError, SavedHistoryFilter};

use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::config::DbConfig;
use rusqlite::{Connection, ErrorCode, OpenFlags, OptionalExtension, TransactionBehavior, params};

use crate::scope::ScopeRule;
use crate::trust::{CaIdentity, verify_certificate_der};

pub use annotation::{
    Annotation, AnnotationColor, AnnotationSaved, MAX_ANNOTATION_NOTE_BYTES, StoredAnnotation,
};
pub use exchange::{
    ActiveRecordsFinish, BodyAppendResult, BodyCaptureLayer, BodyChunkMeta, BodyCompleteness,
    BodyId, BodyMeta, BodyRange, ConnectionId, ConnectionRecord, ConnectionState,
    DEFAULT_BODY_CHUNK_SIZE, ErrorCategory, ExchangeDetail, ExchangeId, ExchangeState,
    ExchangeSummary, FinishExchange, FinishMessage, HeaderFidelity, HeaderField, ListOrder,
    MAX_BODY_CHUNK_SIZE, MessageDirection, MessageRevision, MessageState, NewBody, NewConnection,
    NewRequest, NewResponse, RECOVERY_INTERRUPTED_REASON, ReadStats, RecoveryReport, RevisionId,
    StartedExchange, StartedResponse, TerminalOutcome,
};
pub use records::{
    CompleteExchange, CompleteResponse, DerivedRevision, ExchangeOrigin, RecordedExchange,
};
pub use scope::{SCOPE_WRITE_BUSY_WAIT, ScopeError};
pub(crate) use snapshot::COMPANIONS;
pub use snapshot::restore_backup;
pub use storage::{LOCK_SUFFIX, is_user_private};
pub(crate) use storage::{create_private_new, publish_new};
pub use tool_store::{ToolDocument, ToolStore, ToolStoreError};

pub(crate) use scope::ScopeChange;

use annotation::{REQUIRED_V4_TABLES, SCHEMA_V4_EXTENSIONS};
use exchange::{HistoryBounds, REQUIRED_V2_TABLES, ReadCounters, SCHEMA_V2_EXTENSIONS};
use inspect::Verdict;
pub(crate) use inspect::sidecar;
pub(crate) use records::SCHEMA_V5_EXTENSIONS;
use storage::WriterLock;

use crate::history_filter::HistoryFilter;
#[cfg(test)]
pub(crate) use exchange::{history_query, list_exchanges_query};

/// Oldest schema version this build can open and upgrade.
pub const MIN_SUPPORTED_FORMAT_VERSION: u32 = 1;

/// Project schema version written by this build and the newest it opens.
pub const PROJECT_FORMAT_VERSION: u32 = 5;

/// SQLite `application_id` marking a workbench project. Independent of the
/// product name so a rename never requires migrating saved projects.
pub const PROJECT_APPLICATION_ID: u32 = 0x5742_504A; // "WBPJ"

/// Suggested file extension for new projects. Any file name is accepted.
pub const PROJECT_FILE_EXTENSION: &str = "wbproj";

const SCHEMA_V1: &str = "
CREATE TABLE project (
    singleton     INTEGER PRIMARY KEY CHECK (singleton = 1),
    project_id    TEXT    NOT NULL CHECK (length(project_id) = 32),
    created_at_ms INTEGER NOT NULL
) STRICT;
";

/// Tables required by schema v3 in addition to v1 and v2 tables.
const REQUIRED_V3_TABLES: [&str; 1] = ["project_ca"];

/// Schema v3 additions (M3.1): public local CA metadata and opaque credential
/// reference. Private key material is NEVER stored in SQLite.
const SCHEMA_V3_EXTENSIONS: &str = "
CREATE TABLE project_ca (
    singleton          INTEGER PRIMARY KEY CHECK (singleton = 1),
    credential_ref     TEXT    NOT NULL CHECK (length(credential_ref) > 0),
    fingerprint_sha256 TEXT    NOT NULL CHECK (length(fingerprint_sha256) = 64),
    certificate_der    BLOB    NOT NULL CHECK (length(certificate_der) > 0),
    subject_cn         TEXT    NOT NULL CHECK (length(subject_cn) > 0),
    serial_hex         TEXT    NOT NULL CHECK (length(serial_hex) > 0),
    not_before_ms      INTEGER NOT NULL,
    not_after_ms       INTEGER NOT NULL CHECK (not_after_ms > not_before_ms),
    created_at_ms      INTEGER NOT NULL,
    generation         INTEGER NOT NULL CHECK (generation >= 1)
) STRICT;
";

/// How long an annotation write waits for the main writer's transaction.
const ANNOTATION_BUSY_TIMEOUT: Duration = Duration::from_millis(5000);

/// Stable, random project identity: 128 bits as 32 lowercase hex digits.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ProjectId(String);

impl ProjectId {
    /// Fixed identity for unit tests that need one without a project file.
    #[cfg(test)]
    pub(crate) fn for_tests(hex32: &str) -> Self {
        Self(hex32.to_string())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// Short prefix for status messages.
    pub fn short(&self) -> &str {
        &self.0[..8]
    }
}

impl fmt::Display for ProjectId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Durable identity of an open project.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProjectInfo {
    pub id: ProjectId,
    pub format_version: u32,
    /// Creation time in milliseconds since the Unix epoch.
    pub created_at_ms: i64,
    /// Resolved path of the project database.
    pub path: PathBuf,
}

impl ProjectInfo {
    /// File name for display, falling back to the full path.
    pub fn display_name(&self) -> String {
        self.path
            .file_name()
            .unwrap_or(self.path.as_os_str())
            .to_string_lossy()
            .into_owned()
    }
}

/// Typed failures of project lifecycle, migration and exchange storage.
#[derive(Debug)]
pub enum ProjectError {
    /// Create refused because the path or a SQLite sidecar already exists.
    AlreadyExists { path: PathBuf },
    /// The project file, or the directory for a new project, does not exist.
    NotFound { path: PathBuf },
    /// Another writer, in this or another process, holds the project.
    Busy { path: PathBuf, lock_path: PathBuf },
    /// A previous project action of this workbench is still running;
    /// `running` describes it, for example `Opening a.wbproj…`.
    ActionInProgress { running: String },
    /// An exchange or body operation was called while no project is open.
    NoOpenProject,
    /// The project was written by a newer format. Nothing was written.
    UnsupportedVersion {
        path: PathBuf,
        found: u32,
        supported: u32,
    },
    /// Upgrading an older project format failed; any transaction rolled back
    /// and `backup_path` points to the recoverable pre-upgrade snapshot if one
    /// was created.
    MigrationFailed {
        path: PathBuf,
        from: u32,
        to: u32,
        backup_path: Option<PathBuf>,
        reason: String,
    },
    /// The path is not a complete project. Nothing was written.
    NotAProject { path: PathBuf, reason: &'static str },
    /// The project is on a network filesystem that cannot hold a project.
    NetworkFilesystem { path: PathBuf, filesystem: String },
    /// A project-bound edit names a project that is no longer the open one,
    /// or whose writer claim was released before the write. Nothing was
    /// written.
    ProjectChanged { expected: ProjectId },
    /// Referenced project-local record does not exist.
    RecordNotFound { kind: &'static str, id: i64 },
    /// Caller supplied an out-of-range or invalid parameter.
    InvalidArgument { reason: &'static str },
    /// Requested state transition violates capture lifecycle invariants.
    InvalidState { reason: &'static str },
    /// Stored project rows violated structural or contiguity invariants.
    Integrity { path: PathBuf, reason: String },
    /// A filesystem operation failed.
    Io {
        path: PathBuf,
        operation: &'static str,
        source: io::Error,
    },
    /// SQLite reported an error.
    Storage {
        path: PathBuf,
        source: rusqlite::Error,
    },
}

impl ProjectError {
    pub(crate) fn io(path: &Path, operation: &'static str, source: io::Error) -> Self {
        Self::Io {
            path: path.to_path_buf(),
            operation,
            source,
        }
    }

    pub(crate) fn sqlite(path: &Path, source: rusqlite::Error) -> Self {
        let reason = match source.sqlite_error_code() {
            Some(ErrorCode::NotADatabase) => Some("it is not a SQLite database"),
            Some(ErrorCode::DatabaseCorrupt) => Some("the database is damaged"),
            _ => None,
        };
        match reason {
            Some(reason) => Self::NotAProject {
                path: path.to_path_buf(),
                reason,
            },
            None => Self::Storage {
                path: path.to_path_buf(),
                source,
            },
        }
    }

    /// The path the failure refers to, if it concerns one project path.
    pub fn path(&self) -> Option<&Path> {
        match self {
            Self::AlreadyExists { path }
            | Self::NotFound { path }
            | Self::Busy { path, .. }
            | Self::UnsupportedVersion { path, .. }
            | Self::MigrationFailed { path, .. }
            | Self::NotAProject { path, .. }
            | Self::NetworkFilesystem { path, .. }
            | Self::Integrity { path, .. }
            | Self::Io { path, .. }
            | Self::Storage { path, .. } => Some(path),
            Self::ActionInProgress { .. }
            | Self::NoOpenProject
            | Self::ProjectChanged { .. }
            | Self::RecordNotFound { .. }
            | Self::InvalidArgument { .. }
            | Self::InvalidState { .. } => None,
        }
    }
}

impl fmt::Display for ProjectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AlreadyExists { path } => write!(
                f,
                "{} already exists. Choose a new file name, or use Open for an existing project.",
                path.display()
            ),
            Self::NotFound { path } => write!(f, "{} does not exist.", path.display()),
            Self::Busy { path, lock_path } => write!(
                f,
                "{} is already open in another workbench window or process. Close it there, \
                 then try again. (Writer lock: {})",
                path.display(),
                lock_path.display()
            ),
            Self::ActionInProgress { running } => write!(
                f,
                "Another project action is still running ({running}). \
                 Try again when it finishes."
            ),
            Self::NoOpenProject => write!(f, "No project is currently open."),
            Self::UnsupportedVersion {
                path,
                found,
                supported,
            } => write!(
                f,
                "{} uses project format v{found}, but this build opens up to v{supported}. \
                 Open it with a newer workbench. The project was not changed.",
                path.display()
            ),
            Self::MigrationFailed {
                path,
                from,
                to,
                backup_path,
                reason,
            } => match backup_path {
                Some(backup) => write!(
                    f,
                    "Failed to upgrade {} from format v{from} to v{to}: {reason}. \
                     A recoverable snapshot was saved at {}.",
                    path.display(),
                    backup.display()
                ),
                None => write!(
                    f,
                    "Failed to upgrade {} from format v{from} to v{to}: {reason}. \
                     The project was not changed.",
                    path.display()
                ),
            },
            Self::NotAProject { path, reason } => write!(
                f,
                "{} cannot be opened as a project because {reason}. The file was not changed.",
                path.display()
            ),
            Self::NetworkFilesystem { path, filesystem } => write!(
                f,
                "{} is on a {filesystem}. Projects must be stored on a local disk; \
                 move it to a local folder.",
                path.display()
            ),
            Self::ProjectChanged { expected } => write!(
                f,
                "Project {} is no longer open, so the change was not saved to it.",
                expected.short()
            ),
            Self::RecordNotFound { kind, id } => {
                write!(f, "No {kind} with ID {id} exists in this project.")
            }
            Self::InvalidArgument { reason } => write!(f, "Invalid argument: {reason}."),
            Self::InvalidState { reason } => write!(f, "Invalid state transition: {reason}."),
            Self::Integrity { path, reason } => {
                write!(f, "Project integrity error in {}: {reason}", path.display())
            }
            Self::Io {
                path,
                operation,
                source,
            } => write!(f, "Could not {operation} {}: {source}", path.display()),
            Self::Storage { path, source } => {
                write!(f, "Storage error in {}: {source}", path.display())
            }
        }
    }
}

impl std::error::Error for ProjectError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Storage { source, .. } => Some(source),
            _ => None,
        }
    }
}

/// Separate read-only SQLite WAL connection to an open project (ADR 0002).
///
/// Supports concurrent snapshot reads while the project's sole writer commits
/// new exchanges or body chunks, without acquiring or interfering with the
/// application writer lock or checkpointing on close.
pub struct ProjectReader {
    conn: Connection,
    info: ProjectInfo,
    counters: ReadCounters,
}

impl fmt::Debug for ProjectReader {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ProjectReader")
            .field("info", &self.info)
            .finish()
    }
}

impl ProjectReader {
    pub fn info(&self) -> &ProjectInfo {
        &self.info
    }

    /// Exchanges produced by one tool (`source`), ordered by sequence.
    pub fn list_exchanges_by_source(
        &self,
        source: &str,
        order: ListOrder,
        limit: Option<usize>,
        cursor_seq: Option<i64>,
    ) -> Result<Vec<ExchangeSummary>, ProjectError> {
        records::list_exchanges_by_source(
            &self.conn,
            &self.info.path,
            source,
            order,
            limit,
            cursor_seq,
            &self.counters,
        )
    }

    /// Every revision of an exchange: originals and derived edits.
    pub fn list_revisions(
        &self,
        exchange_id: ExchangeId,
    ) -> Result<Vec<MessageRevision>, ProjectError> {
        exchange::list_revisions(&self.conn, &self.info.path, exchange_id)
    }

    /// Provenance of one exchange.
    pub fn read_exchange_origin(
        &self,
        exchange_id: ExchangeId,
    ) -> Result<ExchangeOrigin, ProjectError> {
        records::read_exchange_origin(&self.conn, &self.info.path, exchange_id)
    }

    pub fn exchange_count(&self) -> Result<usize, ProjectError> {
        exchange::exchange_count(&self.conn, &self.info.path)
    }

    pub fn read_connection(&self, id: ConnectionId) -> Result<ConnectionRecord, ProjectError> {
        exchange::read_connection(&self.conn, &self.info.path, id)
    }

    pub fn list_exchanges(
        &self,
        order: ListOrder,
        limit: Option<usize>,
        cursor_seq: Option<i64>,
    ) -> Result<Vec<ExchangeSummary>, ProjectError> {
        exchange::list_exchanges(
            &self.conn,
            &self.info.path,
            order,
            limit,
            HistoryBounds {
                seq: cursor_seq,
                response: None,
            },
            &HistoryFilter::default(),
            &self.counters,
        )
    }

    pub(crate) fn list_filtered_history(
        &self,
        order: ListOrder,
        limit: usize,
        seq: Option<i64>,
        response: Option<i64>,
        filter: &HistoryFilter,
    ) -> Result<Vec<ExchangeSummary>, ProjectError> {
        exchange::list_exchanges(
            &self.conn,
            &self.info.path,
            order,
            Some(limit),
            HistoryBounds { seq, response },
            filter,
            &self.counters,
        )
    }

    pub(crate) fn response_watermark(&self) -> Result<i64, ProjectError> {
        exchange::response_watermark(&self.conn, &self.info.path)
    }

    pub(crate) fn has_late_status_match(
        &self,
        filter: &HistoryFilter,
        after_revision: i64,
        through_revision: i64,
        through_seq: i64,
    ) -> Result<bool, ProjectError> {
        exchange::has_late_status_match(
            &self.conn,
            &self.info.path,
            filter,
            after_revision,
            through_revision,
            through_seq,
        )
    }

    /// Checks whether the selected exchange is visible using its summary only.
    pub fn history_selection_matches(
        &self,
        id: ExchangeId,
        filter: &HistoryFilter,
    ) -> Result<bool, ProjectError> {
        Ok(self
            .read_exchange_summaries(&[id])?
            .first()
            .is_some_and(|summary| filter.matches_summary(summary)))
    }

    /// Reads summaries for specific exchange IDs without loading headers or
    /// body chunks.
    pub fn read_exchange_summaries(
        &self,
        ids: &[ExchangeId],
    ) -> Result<Vec<ExchangeSummary>, ProjectError> {
        exchange::read_exchange_summaries(&self.conn, &self.info.path, ids, &self.counters)
    }

    pub fn read_exchange(&self, exchange_id: ExchangeId) -> Result<ExchangeDetail, ProjectError> {
        exchange::read_exchange(&self.conn, &self.info.path, exchange_id, &self.counters)
    }

    /// Reads the project's scope rules in creation order. Reads no exchange
    /// rows.
    pub fn scope_rules(&self) -> Result<Vec<ScopeRule>, ProjectError> {
        scope::read_rules(&self.conn, &self.info.path)
    }

    pub fn read_body_meta(&self, body_id: BodyId) -> Result<BodyMeta, ProjectError> {
        exchange::read_body_meta(&self.conn, &self.info.path, body_id)
    }

    pub fn list_body_chunks(&self, body_id: BodyId) -> Result<Vec<BodyChunkMeta>, ProjectError> {
        exchange::list_body_chunks(&self.conn, &self.info.path, body_id)
    }

    pub fn read_body_range(
        &self,
        body_id: BodyId,
        offset: u64,
        len: usize,
    ) -> Result<BodyRange, ProjectError> {
        exchange::read_body_range(
            &self.conn,
            &self.info.path,
            body_id,
            offset,
            len,
            &self.counters,
        )
    }

    /// Reads the project's public local CA metadata, if configured.
    pub fn read_ca_identity(&self) -> Result<Option<CaIdentity>, ProjectError> {
        read_ca_identity_from_conn(&self.conn, &self.info.path)
    }

    /// Reads the committed annotation of one exchange, if it has one.
    pub fn read_annotation(
        &self,
        exchange_id: ExchangeId,
    ) -> Result<Option<StoredAnnotation>, ProjectError> {
        annotation::read_annotation(&self.conn, &self.info.path, exchange_id)
    }

    /// Cumulative read activity on this connection since it was opened.
    pub fn read_stats(&self) -> ReadStats {
        self.counters.snapshot()
    }

    /// Runs `read` inside one SQLite read transaction, so every read it makes
    /// on this reader observes the same committed state even while the
    /// project's writer keeps committing. The individual read operations nest
    /// their own savepoints inside it.
    pub fn read_consistent<T, E>(&self, read: impl FnOnce(&Self) -> Result<T, E>) -> Result<T, E>
    where
        E: From<ProjectError>,
    {
        let path = &self.info.path;
        self.conn
            .execute_batch("SAVEPOINT wb_consistent;")
            .map_err(|err| E::from(ProjectError::sqlite(path, err)))?;
        let result = read(self);
        let end = if result.is_ok() {
            "RELEASE SAVEPOINT wb_consistent;"
        } else {
            "ROLLBACK TO SAVEPOINT wb_consistent; RELEASE SAVEPOINT wb_consistent;"
        };
        let ended = self
            .conn
            .execute_batch(end)
            .map_err(|err| E::from(ProjectError::sqlite(path, err)));
        let value = result?;
        ended?;
        Ok(value)
    }

    pub fn close(self) -> Result<(), ProjectError> {
        let Self {
            conn,
            info,
            counters: _,
        } = self;
        conn.close()
            .map_err(|(_, err)| ProjectError::sqlite(&info.path, err))
    }
}

#[cfg(test)]
impl ProjectReader {
    /// The reader's SQLite connection, for test probes such as an authorizer.
    pub(crate) fn connection_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }
}

/// An open project with its exclusive writer claim.
///
/// Dropping the handle closes the database and releases the claim; [`close`]
/// does the same and reports SQLite close errors.
///
/// [`close`]: Project::close
pub struct Project {
    // Field order matters: the connection closes before the lock is released.
    conn: Connection,
    _lock: WriterLock,
    info: ProjectInfo,
    recovery_report: RecoveryReport,
    pre_upgrade_backup: Option<PathBuf>,
    counters: ReadCounters,
    #[cfg(any(test, feature = "test-faults"))]
    fail_next_ca_store: bool,
}

impl fmt::Debug for Project {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Project")
            .field("info", &self.info)
            .field("recovery_report", &self.recovery_report)
            .field("pre_upgrade_backup", &self.pre_upgrade_backup)
            .finish()
    }
}

impl Project {
    /// Creates a current-format project at a path that must not exist yet.
    pub fn create(path: impl AsRef<Path>) -> Result<Self, ProjectError> {
        let display = path.as_ref();
        let target = storage::resolve_new(display)?;
        for suffix in ["-wal", "-shm", "-journal"] {
            // A leftover sidecar would be replayed into the new database.
            let leftover = sidecar(&target, suffix);
            if fs::symlink_metadata(&leftover).is_ok() {
                return Err(ProjectError::AlreadyExists { path: leftover });
            }
        }
        storage::ensure_local(&target, display)?;
        let lock = WriterLock::acquire(&target, display)?;
        drop(storage::create_private_file(&target, display)?);

        match initialize(&target, display) {
            Ok((conn, info)) => Ok(Self {
                conn,
                _lock: lock,
                info,
                recovery_report: RecoveryReport::default(),
                pre_upgrade_backup: None,
                counters: ReadCounters::default(),
                #[cfg(any(test, feature = "test-faults"))]
                fail_next_ca_store: false,
            }),
            Err(err) => {
                // The file and sidecars were created by this call under the
                // claim, so removing them leaves the destination as it was.
                for suffix in ["", "-wal", "-shm", "-journal"] {
                    let _ = fs::remove_file(sidecar(&target, suffix));
                }
                Err(err)
            }
        }
    }

    /// Opens an existing project, refusing newer or unrecognized formats
    /// before any write access, upgrading validated v1 projects after creating
    /// a recoverable snapshot, and marking orphaned active records interrupted.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, ProjectError> {
        let display = path.as_ref();
        let target = storage::resolve_existing(display)?;
        storage::ensure_local(&target, display)?;
        check_format(&target, display)?;
        let lock = WriterLock::acquire(&target, display)?;
        // Re-check under the claim: a writer that held it may have changed
        // the format since the unlocked check.
        check_format(&target, display)?;

        let created = storage::create_private_sidecars(&target, display)?;
        match validate(&target, display).and_then(|validated| attach(&target, display, validated)) {
            Ok((conn, info, recovery_report, pre_upgrade_backup)) => Ok(Self {
                conn,
                _lock: lock,
                info,
                recovery_report,
                pre_upgrade_backup,
                counters: ReadCounters::default(),
                #[cfg(any(test, feature = "test-faults"))]
                fail_next_ca_store: false,
            }),
            Err(err) => {
                // SQLite refused what the preflight accepted (or migration
                // rolled back). Removing the empty sidecars this call created
                // restores every file except the writer-lock sidecar, which is
                // never deleted, and any recoverable pre-upgrade backup.
                storage::remove_files(&created);
                Err(err)
            }
        }
    }

    pub fn info(&self) -> &ProjectInfo {
        &self.info
    }

    /// Summary of orphaned active records marked interrupted when this handle
    /// acquired exclusive writer ownership.
    pub const fn recovery_report(&self) -> RecoveryReport {
        self.recovery_report
    }

    /// Path of the recoverable pre-upgrade snapshot if opening this project
    /// upgraded it from an earlier format version.
    pub fn pre_upgrade_backup(&self) -> Option<&Path> {
        self.pre_upgrade_backup.as_deref()
    }

    /// Opens a separate read-only SQLite WAL connection to this project for
    /// concurrent snapshot reads (ADR 0002). Drop readers before [`close`] so
    /// the final WAL checkpoint can truncate the log.
    ///
    /// [`close`]: Self::close
    pub fn open_reader(&self) -> Result<ProjectReader, ProjectError> {
        Self::open_reader_for_info(&self.info)
    }

    pub(crate) fn open_reader_for_info(info: &ProjectInfo) -> Result<ProjectReader, ProjectError> {
        let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_EXRESCODE;
        let conn = Connection::open_with_flags(&info.path, flags)
            .map_err(|err| ProjectError::sqlite(&info.path, err))?;
        persist_wal(&conn, &info.path)?;
        set_checkpoint_on_close(&conn, false, &info.path)?;
        conn.execute_batch(
            "PRAGMA query_only = ON;
             PRAGMA temp_store = MEMORY;
             PRAGMA busy_timeout = 5000;",
        )
        .map_err(|err| ProjectError::sqlite(&info.path, err))?;
        Ok(ProjectReader {
            conn,
            info: info.clone(),
            counters: ReadCounters::default(),
        })
    }

    /// Starts a new active connection record.
    pub fn begin_connection(&mut self, spec: &NewConnection) -> Result<ConnectionId, ProjectError> {
        exchange::begin_connection(&mut self.conn, &self.info.path, spec)
    }

    /// Finalizes an active connection record with a terminal state.
    pub fn finish_connection(
        &mut self,
        id: ConnectionId,
        state: ConnectionState,
        ended_at_ms: Option<i64>,
    ) -> Result<(), ProjectError> {
        exchange::finish_connection(&mut self.conn, &self.info.path, id, state, ended_at_ms)
    }

    /// Starts a new exchange with its request metadata, ordered headers and
    /// optional streaming request body. Recorded with source `proxy` and a
    /// scheme derived from its connection.
    pub fn begin_exchange(&mut self, req: &NewRequest) -> Result<StartedExchange, ProjectError> {
        exchange::begin_exchange(&mut self.conn, &self.info.path, req, None)
    }

    /// Like [`begin_exchange`](Self::begin_exchange) with explicit provenance.
    pub fn begin_exchange_with_origin(
        &mut self,
        req: &NewRequest,
        origin: &ExchangeOrigin,
    ) -> Result<StartedExchange, ProjectError> {
        exchange::begin_exchange(&mut self.conn, &self.info.path, req, Some(origin))
    }

    /// Stores a fully buffered exchange (request, optional response, bodies
    /// and terminal state) in one transaction.
    pub fn record_complete_exchange(
        &mut self,
        exchange: &CompleteExchange,
    ) -> Result<RecordedExchange, ProjectError> {
        records::record_complete_exchange(&mut self.conn, &self.info.path, exchange)
    }

    /// Stores an edited request or response as a derived revision. The
    /// original revision stays unchanged as captured evidence.
    pub fn record_derived_revision(
        &mut self,
        derived: &DerivedRevision,
    ) -> Result<RevisionId, ProjectError> {
        records::record_derived_revision(&mut self.conn, &self.info.path, derived)
    }

    /// Every revision of an exchange: originals and derived edits.
    pub fn list_revisions(
        &self,
        exchange_id: ExchangeId,
    ) -> Result<Vec<MessageRevision>, ProjectError> {
        exchange::list_revisions(&self.conn, &self.info.path, exchange_id)
    }

    /// Exchanges produced by one tool (`source`), ordered by sequence.
    pub fn list_exchanges_by_source(
        &self,
        source: &str,
        order: ListOrder,
        limit: Option<usize>,
        cursor_seq: Option<i64>,
    ) -> Result<Vec<ExchangeSummary>, ProjectError> {
        records::list_exchanges_by_source(
            &self.conn,
            &self.info.path,
            source,
            order,
            limit,
            cursor_seq,
            &self.counters,
        )
    }

    /// Provenance of one exchange.
    pub fn read_exchange_origin(
        &self,
        exchange_id: ExchangeId,
    ) -> Result<ExchangeOrigin, ProjectError> {
        records::read_exchange_origin(&self.conn, &self.info.path, exchange_id)
    }

    /// Typed JSON document store for tool state.
    pub fn tool_store(&self) -> ToolStore {
        ToolStore::for_info(&self.info)
    }

    /// Finalizes the given exchanges (with their messages and bodies) and
    /// connections if they are still active, in one transaction.
    pub fn finalize_records(
        &mut self,
        exchanges: &[ExchangeId],
        connections: &[ConnectionId],
        finish: &ActiveRecordsFinish,
    ) -> Result<RecoveryReport, ProjectError> {
        exchange::finalize_records(
            &mut self.conn,
            &self.info.path,
            exchanges,
            connections,
            finish,
        )
    }

    /// Records response metadata, ordered headers and optional streaming
    /// response body on an active exchange.
    pub fn begin_response(
        &mut self,
        exchange_id: ExchangeId,
        resp: &NewResponse,
    ) -> Result<StartedResponse, ProjectError> {
        exchange::begin_response(&mut self.conn, &self.info.path, exchange_id, resp)
    }

    /// Atomically appends immutable body bytes in bounded contiguous chunks and
    /// advances the body's committed length in one transaction.
    pub fn append_body_bytes(
        &mut self,
        body_id: BodyId,
        bytes: &[u8],
    ) -> Result<BodyAppendResult, ProjectError> {
        exchange::append_body_bytes(&mut self.conn, &self.info.path, body_id, bytes)
            .map(|(result, _)| result)
    }

    pub(crate) fn append_body_bytes_with_exchange(
        &mut self,
        body_id: BodyId,
        bytes: &[u8],
    ) -> Result<(BodyAppendResult, Option<ExchangeId>), ProjectError> {
        exchange::append_body_bytes(&mut self.conn, &self.info.path, body_id, bytes)
    }

    /// Finalizes an active message revision and its active body (if any) with a
    /// terminal outcome.
    pub fn finish_message(
        &mut self,
        revision_id: RevisionId,
        finish: &FinishMessage,
    ) -> Result<ExchangeId, ProjectError> {
        exchange::finish_message(&mut self.conn, &self.info.path, revision_id, finish)
    }

    /// Finalizes an active exchange with a terminal outcome.
    pub fn finish_exchange(
        &mut self,
        exchange_id: ExchangeId,
        finish: &FinishExchange,
    ) -> Result<(), ProjectError> {
        exchange::finish_exchange(&mut self.conn, &self.info.path, exchange_id, finish)
    }

    /// Finalizes every connection, exchange, message and body that is still
    /// active with one truthful terminal cause, in one transaction. Committed
    /// body bytes and records that already reached a terminal state are left
    /// untouched. A capture session calls this when it ends so a stream cut
    /// off by Stop, project close, shutdown or storage failure is not left
    /// active until the next open.
    pub fn finalize_active_records(
        &mut self,
        finish: &ActiveRecordsFinish,
    ) -> Result<RecoveryReport, ProjectError> {
        exchange::finalize_active_records(&mut self.conn, &self.info.path, finish)
    }

    /// Caps the writer connection's database size relative to its current
    /// page count, so a later write that needs `headroom_pages` more pages
    /// fails with a real `SQLITE_FULL`. Test-only bounded storage exhaustion.
    #[cfg(any(test, feature = "test-faults"))]
    pub(crate) fn cap_pages_for_test(&mut self, headroom_pages: u64) -> i64 {
        let current: i64 = self
            .conn
            .query_row("PRAGMA page_count", [], |row| row.get(0))
            .expect("page_count");
        let cap = current + i64::try_from(headroom_pages).expect("headroom fits i64");
        let applied: i64 = self
            .conn
            .query_row(&format!("PRAGMA max_page_count = {cap}"), [], |row| {
                row.get(0)
            })
            .expect("max_page_count");
        applied
    }

    /// Returns the total number of stored exchanges.
    pub fn exchange_count(&self) -> Result<usize, ProjectError> {
        exchange::exchange_count(&self.conn, &self.info.path)
    }

    /// Reads one connection record by ID.
    pub fn read_connection(&self, id: ConnectionId) -> Result<ConnectionRecord, ProjectError> {
        exchange::read_connection(&self.conn, &self.info.path, id)
    }

    /// Lists exchange summaries ordered by monotonic insertion sequence without
    /// reading header rows or body chunks.
    pub fn list_exchanges(
        &self,
        order: ListOrder,
        limit: Option<usize>,
        cursor_seq: Option<i64>,
    ) -> Result<Vec<ExchangeSummary>, ProjectError> {
        exchange::list_exchanges(
            &self.conn,
            &self.info.path,
            order,
            limit,
            HistoryBounds {
                seq: cursor_seq,
                response: None,
            },
            &HistoryFilter::default(),
            &self.counters,
        )
    }

    /// Reads summaries for specific exchange IDs without loading headers or
    /// body chunks.
    pub fn read_exchange_summaries(
        &self,
        ids: &[ExchangeId],
    ) -> Result<Vec<ExchangeSummary>, ProjectError> {
        exchange::read_exchange_summaries(&self.conn, &self.info.path, ids, &self.counters)
    }

    /// Reads exchange metadata, request revision and optional response revision
    /// (with ordered headers and body metadata) without loading body chunk bytes.
    pub fn read_exchange(&self, exchange_id: ExchangeId) -> Result<ExchangeDetail, ProjectError> {
        exchange::read_exchange(&self.conn, &self.info.path, exchange_id, &self.counters)
    }

    /// Reads the project's scope rules in creation order. Reads no exchange
    /// rows.
    pub fn scope_rules(&self) -> Result<Vec<ScopeRule>, ProjectError> {
        scope::read_rules(&self.conn, &self.info.path)
    }

    /// Reads body metadata independently of its chunk bytes.
    pub fn read_body_meta(&self, body_id: BodyId) -> Result<BodyMeta, ProjectError> {
        exchange::read_body_meta(&self.conn, &self.info.path, body_id)
    }

    /// Lists chunk offsets and lengths for a body without reading chunk bytes.
    pub fn list_body_chunks(&self, body_id: BodyId) -> Result<Vec<BodyChunkMeta>, ProjectError> {
        exchange::list_body_chunks(&self.conn, &self.info.path, body_id)
    }

    /// Reads an ordered byte range `[offset, offset + len)` clamped to the
    /// committed length, returning available length and completeness metadata.
    pub fn read_body_range(
        &self,
        body_id: BodyId,
        offset: u64,
        len: usize,
    ) -> Result<BodyRange, ProjectError> {
        exchange::read_body_range(
            &self.conn,
            &self.info.path,
            body_id,
            offset,
            len,
            &self.counters,
        )
    }

    /// Adds, changes or removes one scope rule in its own transaction and
    /// returns the stored rule (`None` after a removal). Capture evidence is
    /// never modified.
    pub(crate) fn apply_scope_change(
        &mut self,
        change: &ScopeChange,
    ) -> Result<Option<ScopeRule>, ScopeError> {
        // Wait at most SCOPE_WRITE_BUSY_WAIT for this write only, then put
        // the connection's own busy timeout back for capture and trust.
        let sql = |err| ScopeError::Project(ProjectError::sqlite(&self.info.path, err));
        let previous_ms: i64 = self
            .conn
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .map_err(sql)?;
        self.conn
            .busy_timeout(scope::SCOPE_WRITE_BUSY_WAIT)
            .map_err(sql)?;
        let result = scope::apply_change(&mut self.conn, &self.info.path, &self.info.id, change);
        let restored = self
            .conn
            .busy_timeout(Duration::from_millis(previous_ms.max(0).unsigned_abs()))
            .map_err(sql);
        let stored = result?;
        restored?;
        Ok(stored)
    }

    /// Applies a scope change through a short-lived connection of its own,
    /// for when a capture session or trust job holds the project's main
    /// connection. The caller must hold the project's writer claim for the
    /// whole call; SQLite serializes this write with the main connection,
    /// waiting at most [`SCOPE_WRITE_BUSY_WAIT`] before [`ScopeError::Busy`].
    pub(crate) fn apply_scope_change_for_info(
        info: &ProjectInfo,
        change: &ScopeChange,
    ) -> Result<Option<ScopeRule>, ScopeError> {
        let mut conn = connect(&info.path, &info.path)?;
        set_checkpoint_on_close(&conn, false, &info.path)?;
        configure(&conn, &info.path)?;
        conn.busy_timeout(SCOPE_WRITE_BUSY_WAIT)
            .map_err(|err| ProjectError::sqlite(&info.path, err))?;
        let result = scope::apply_change(&mut conn, &info.path, &info.id, change);
        let closed = conn
            .close()
            .map_err(|(_, err)| ProjectError::sqlite(&info.path, err));
        let stored = result?;
        closed?;
        Ok(stored)
    }

    /// Reads the project's public local CA metadata, if configured.
    pub fn read_ca_identity(&self) -> Result<Option<CaIdentity>, ProjectError> {
        read_ca_identity_from_conn(&self.conn, &self.info.path)
    }

    /// Reads the committed annotation of one exchange, if it has one.
    pub fn read_annotation(
        &self,
        exchange_id: ExchangeId,
    ) -> Result<Option<StoredAnnotation>, ProjectError> {
        annotation::read_annotation(&self.conn, &self.info.path, exchange_id)
    }

    /// Replaces the note and color of a stored exchange, or removes them when
    /// `annotation` is empty, and returns what is stored after commit.
    /// Capture evidence is never modified.
    pub fn write_annotation(
        &mut self,
        exchange_id: ExchangeId,
        annotation: &Annotation,
    ) -> Result<Option<StoredAnnotation>, ProjectError> {
        annotation::write_annotation(
            &mut self.conn,
            &self.info.path,
            None,
            exchange_id,
            annotation,
        )
    }

    /// Opens the short-lived read-write connection of one annotation write.
    /// It never checkpoints on close. Its busy timeout matches the
    /// 5000 ms that rusqlite gives every connection on open, including the
    /// main writer, so either side waits out the other's brief transaction
    /// instead of failing with `SQLITE_BUSY`. It is set explicitly here so
    /// a rusqlite default change cannot shorten it.
    fn open_annotation_connection(info: &ProjectInfo) -> Result<Connection, ProjectError> {
        let conn = connect(&info.path, &info.path)?;
        set_checkpoint_on_close(&conn, false, &info.path)?;
        configure(&conn, &info.path)?;
        conn.busy_timeout(ANNOTATION_BUSY_TIMEOUT)
            .map_err(|err| ProjectError::sqlite(&info.path, err))?;
        Ok(conn)
    }

    /// Writes an annotation through a short-lived connection of its own, so
    /// a note can be saved while a capture session or trust job holds the
    /// project's main connection. The caller must hold the project's writer
    /// claim for the whole call; SQLite serializes this write with the main
    /// connection's transactions. `fail` makes SQLite refuse the write.
    pub(crate) fn write_annotation_for_info(
        info: &ProjectInfo,
        exchange_id: ExchangeId,
        annotation: &Annotation,
        fail: bool,
    ) -> Result<Option<StoredAnnotation>, ProjectError> {
        let mut conn = Self::open_annotation_connection(info)?;
        if fail {
            // A genuine SQLite refusal (SQLITE_READONLY) for failure tests.
            conn.execute_batch("PRAGMA query_only = ON;")
                .map_err(|err| ProjectError::sqlite(&info.path, err))?;
        }
        let result = annotation::write_annotation(
            &mut conn,
            &info.path,
            Some(&info.id),
            exchange_id,
            annotation,
        );
        let closed = conn
            .close()
            .map_err(|(_, err)| ProjectError::sqlite(&info.path, err));
        let stored = result?;
        closed?;
        Ok(stored)
    }

    /// Persists the project's public local CA metadata (reference, fingerprint,
    /// public certificate DER, subject, validity and generation) in one
    /// transaction. Private key material is never accepted or written here.
    pub fn store_ca_identity(&mut self, identity: &CaIdentity) -> Result<(), ProjectError> {
        #[cfg(any(test, feature = "test-faults"))]
        if std::mem::take(&mut self.fail_next_ca_store) {
            return Err(ProjectError::Integrity {
                path: self.info.path.clone(),
                reason: "injected test failure while saving project_ca metadata".to_string(),
            });
        }
        if identity.credential_ref.is_empty()
            || identity.subject_cn.is_empty()
            || identity.serial_hex.is_empty()
            || identity.generation < 1
            || identity.not_after_ms <= identity.not_before_ms
        {
            return Err(ProjectError::InvalidArgument {
                reason: "CA identity fields must be non-empty with valid generation and validity",
            });
        }
        verify_certificate_der(&identity.certificate_der, &identity.fingerprint_sha256).map_err(
            |err| ProjectError::Integrity {
                path: self.info.path.clone(),
                reason: format!("refused to persist invalid CA certificate metadata: {err}"),
            },
        )?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(|err| ProjectError::sqlite(&self.info.path, err))?;
        tx.execute(
            "INSERT INTO project_ca (
                 singleton,
                 credential_ref,
                 fingerprint_sha256,
                 certificate_der,
                 subject_cn,
                 serial_hex,
                 not_before_ms,
                 not_after_ms,
                 created_at_ms,
                 generation
             ) VALUES (1, ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(singleton) DO UPDATE SET
                 credential_ref = excluded.credential_ref,
                 fingerprint_sha256 = excluded.fingerprint_sha256,
                 certificate_der = excluded.certificate_der,
                 subject_cn = excluded.subject_cn,
                 serial_hex = excluded.serial_hex,
                 not_before_ms = excluded.not_before_ms,
                 not_after_ms = excluded.not_after_ms,
                 created_at_ms = excluded.created_at_ms,
                 generation = excluded.generation",
            params![
                identity.credential_ref,
                identity.fingerprint_sha256,
                identity.certificate_der,
                identity.subject_cn,
                identity.serial_hex,
                identity.not_before_ms,
                identity.not_after_ms,
                identity.created_at_ms,
                i64::from(identity.generation),
            ],
        )
        .map_err(|err| ProjectError::sqlite(&self.info.path, err))?;
        tx.commit()
            .map_err(|err| ProjectError::sqlite(&self.info.path, err))?;
        Ok(())
    }

    /// Causes the next [`store_ca_identity`](Self::store_ca_identity) call to
    /// fail before writing SQLite, for deterministic partial-failure testing.
    #[cfg(any(test, feature = "test-faults"))]
    pub fn fail_next_ca_store_for_test(&mut self) {
        self.fail_next_ca_store = true;
    }

    /// Cumulative read activity on the writer connection since open.
    pub fn read_stats(&self) -> ReadStats {
        self.counters.snapshot()
    }

    /// Closes the database, checkpointing the WAL, then releases the claim.
    pub fn close(self) -> Result<(), ProjectError> {
        let Self {
            conn,
            _lock,
            info,
            recovery_report: _,
            pre_upgrade_backup: _,
            counters: _,
            #[cfg(any(test, feature = "test-faults"))]
                fail_next_ca_store: _,
        } = self;
        conn.close()
            .map_err(|(_, err)| ProjectError::sqlite(&info.path, err))
    }
}

fn check_format(target: &Path, display: &Path) -> Result<u32, ProjectError> {
    match inspect::inspect(target).map_err(|err| ProjectError::io(display, "read", err))? {
        Verdict::Supported { version } => Ok(version),
        Verdict::Newer { found } => Err(ProjectError::UnsupportedVersion {
            path: display.to_path_buf(),
            found,
            supported: PROJECT_FORMAT_VERSION,
        }),
        Verdict::NotAProject(reason) => Err(ProjectError::NotAProject {
            path: display.to_path_buf(),
            reason,
        }),
    }
}

/// Reads and validates the project record and schema on a probe connection that
/// writes nothing, whether or not the project is accepted.
///
/// Exclusive locking mode, set before the first read, makes SQLite keep the
/// WAL index in heap memory instead of the `-shm` file, so an existing
/// `-shm` is never mapped or rewritten. Closing skips the checkpoint, and
/// with the WAL persistent it neither truncates nor deletes the `-wal`.
/// The caller opens the project's real connection only after this succeeds.
fn validate(target: &Path, display: &Path) -> Result<ProjectInfo, ProjectError> {
    let conn = validation_connection(target, display)?;
    let info = validate_schema(&conn, target, display)?;
    if info.format_version <= 2 {
        verify_integrity(&conn, display)?;
    }
    Ok(info)
}

fn validation_connection(target: &Path, display: &Path) -> Result<Connection, ProjectError> {
    let conn = connect(target, display)?;
    set_checkpoint_on_close(&conn, false, display)?;
    let mode: String = conn
        .query_row("PRAGMA locking_mode = EXCLUSIVE", [], |row| row.get(0))
        .map_err(|err| ProjectError::sqlite(display, err))?;
    if !mode.eq_ignore_ascii_case("exclusive") {
        return Err(ProjectError::NotAProject {
            path: display.to_path_buf(),
            reason: "SQLite refused exclusive access for validation",
        });
    }
    Ok(conn)
}

fn validate_schema(
    conn: &Connection,
    target: &Path,
    display: &Path,
) -> Result<ProjectInfo, ProjectError> {
    let info = read_info(conn, target, display)?;
    if info.format_version >= 2 {
        verify_v2_schema(conn, display)?;
    }
    if info.format_version >= 3 {
        verify_v3_schema(conn, display)?;
    }
    if info.format_version >= 4 {
        verify_v4_schema(conn, display)?;
    }
    Ok(info)
}

fn verify_integrity(conn: &Connection, display: &Path) -> Result<(), ProjectError> {
    let check: String = conn
        .query_row("PRAGMA quick_check(1)", [], |row| row.get(0))
        .map_err(|err| ProjectError::sqlite(display, err))?;
    if !check.eq_ignore_ascii_case("ok") {
        return Err(ProjectError::NotAProject {
            path: display.to_path_buf(),
            reason: "the database failed integrity verification",
        });
    }
    Ok(())
}

fn verify_v2_schema(conn: &Connection, display: &Path) -> Result<(), ProjectError> {
    let sql = |err| ProjectError::sqlite(display, err);
    for table in REQUIRED_V2_TABLES {
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1)",
                [table],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if !exists {
            return Err(ProjectError::NotAProject {
                path: display.to_path_buf(),
                reason: "its schema v2 tables are incomplete",
            });
        }
    }
    let next_seq: i64 = conn
        .query_row(
            "SELECT next_exchange_seq FROM project_state WHERE singleton = 1",
            [],
            |row| row.get(0),
        )
        .map_err(|err| match err {
            rusqlite::Error::QueryReturnedNoRows => ProjectError::NotAProject {
                path: display.to_path_buf(),
                reason: "its project sequence record is missing",
            },
            other => sql(other),
        })?;
    if next_seq < 1 {
        return Err(ProjectError::NotAProject {
            path: display.to_path_buf(),
            reason: "its project sequence record is malformed",
        });
    }
    Ok(())
}

fn verify_v3_schema(conn: &Connection, display: &Path) -> Result<(), ProjectError> {
    let sql = |err| ProjectError::sqlite(display, err);
    for table in REQUIRED_V3_TABLES {
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1)",
                [table],
                |row| row.get(0),
            )
            .map_err(sql)?;
        if !exists {
            return Err(ProjectError::NotAProject {
                path: display.to_path_buf(),
                reason: "its schema v3 tables are incomplete",
            });
        }
    }
    // Validate structural integrity of any recorded `project_ca` row.
    if let Some(identity) = read_ca_identity_from_conn(conn, display)? {
        let valid_fp = identity.fingerprint_sha256.len() == 64
            && identity
                .fingerprint_sha256
                .bytes()
                .all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'));
        if !valid_fp
            || identity.credential_ref.is_empty()
            || identity.certificate_der.is_empty()
            || identity.subject_cn.is_empty()
            || identity.serial_hex.is_empty()
            || identity.generation < 1
            || identity.not_after_ms <= identity.not_before_ms
        {
            return Err(ProjectError::NotAProject {
                path: display.to_path_buf(),
                reason: "its project CA record is malformed",
            });
        }
    }
    Ok(())
}

fn verify_v4_schema(conn: &Connection, display: &Path) -> Result<(), ProjectError> {
    for table in REQUIRED_V4_TABLES {
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = ?1)",
                [table],
                |row| row.get(0),
            )
            .map_err(|err| ProjectError::sqlite(display, err))?;
        if !exists {
            return Err(ProjectError::NotAProject {
                path: display.to_path_buf(),
                reason: "its schema v4 tables are incomplete",
            });
        }
    }
    Ok(())
}

fn read_ca_identity_from_conn(
    conn: &Connection,
    display: &Path,
) -> Result<Option<CaIdentity>, ProjectError> {
    let row = conn
        .query_row(
            "SELECT
                 credential_ref,
                 fingerprint_sha256,
                 certificate_der,
                 subject_cn,
                 serial_hex,
                 not_before_ms,
                 not_after_ms,
                 created_at_ms,
                 generation
             FROM project_ca
             WHERE singleton = 1",
            [],
            |row| {
                let generation_i64: i64 = row.get(8)?;
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Vec<u8>>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, i64>(5)?,
                    row.get::<_, i64>(6)?,
                    row.get::<_, i64>(7)?,
                    generation_i64,
                ))
            },
        )
        .optional()
        .map_err(|err| ProjectError::sqlite(display, err))?;

    let Some((
        credential_ref,
        fingerprint_sha256,
        certificate_der,
        subject_cn,
        serial_hex,
        not_before_ms,
        not_after_ms,
        created_at_ms,
        generation_i64,
    )) = row
    else {
        return Ok(None);
    };

    let generation = u32::try_from(generation_i64).map_err(|_| ProjectError::Integrity {
        path: display.to_path_buf(),
        reason: format!("invalid project_ca generation value: {generation_i64}"),
    })?;
    Ok(Some(CaIdentity {
        credential_ref,
        fingerprint_sha256,
        certificate_der,
        subject_cn,
        serial_hex,
        not_before_ms,
        not_after_ms,
        created_at_ms,
        generation,
    }))
}

/// Opens the project's connection after [`validate`] accepted it. Reading
/// the record again opens SQLite's WAL on this connection, which its close
/// needs in order to checkpoint; until the open succeeds, closing must not
/// checkpoint.
fn attach(
    target: &Path,
    display: &Path,
    validated: ProjectInfo,
) -> Result<(Connection, ProjectInfo, RecoveryReport, Option<PathBuf>), ProjectError> {
    let mut conn = connect(target, display)?;
    set_checkpoint_on_close(&conn, false, display)?;
    let mut info = read_info(&conn, target, display)?;
    configure(&conn, display)?;

    let mut pre_upgrade_backup = None;
    if info.format_version < PROJECT_FORMAT_VERSION {
        let from_version = info.format_version;
        let backup = create_pre_upgrade_backup(&conn, target, display, &validated)?;
        migrate_to_current(&mut conn, display, from_version, &backup)?;
        info = read_info(&conn, target, display)?;
        verify_v2_schema(&conn, display)?;
        verify_v3_schema(&conn, display)?;
        verify_v4_schema(&conn, display)?;
        pre_upgrade_backup = Some(backup);
    }

    // This optional index can be rebuilt from existing summaries. Install it
    // under the writer claim without changing the project format.
    exchange::ensure_history_host_index(&conn, display)?;
    saved_filters::ensure_table(&conn, display)?;
    tool_store::ensure_table(&conn, display)?;
    websocket_store::ensure_table(&conn, display)?;
    // Additive organization table; created under the writer claim without
    // changing the project format.
    scope::ensure_table(&conn, display)?;
    let recovery_report = exchange::recover_orphaned_records(&mut conn, display)?;
    set_checkpoint_on_close(&conn, true, display)?;
    Ok((conn, info, recovery_report, pre_upgrade_backup))
}

/// Creates, syncs, validates and atomically publishes a user-private SQLite
/// online-backup snapshot of a validated older-format project before migrating it.
fn create_pre_upgrade_backup(
    src_conn: &Connection,
    target: &Path,
    display: &Path,
    expected: &ProjectInfo,
) -> Result<PathBuf, ProjectError> {
    let from_version = expected.format_version;
    let backup = || {
        let stage = snapshot::Stage::new(target)?;
        stage.copy_database(src_conn, expected)?;
        stage.verify(display, Some(expected))?;
        for index in 0u32.. {
            let suffix = if index == 0 {
                format!(".v{from_version}.backup")
            } else {
                format!(".v{from_version}.backup.{index}")
            };
            let path = sidecar(target, &suffix);
            match stage.publish(&path) {
                Ok(()) => return Ok(path),
                Err(ProjectError::AlreadyExists { .. }) => continue,
                Err(err) => return Err(err),
            }
        }
        Err(ProjectError::InvalidState {
            reason: "too many pre-upgrade backups",
        })
    };
    backup().map_err(|err| ProjectError::MigrationFailed {
        path: display.to_path_buf(),
        from: from_version,
        to: PROJECT_FORMAT_VERSION,
        backup_path: None,
        reason: err.to_string(),
    })
}

/// Applies the transactional schema migration from `from_version` to
/// [`PROJECT_FORMAT_VERSION`] in one SQLite `IMMEDIATE` transaction.
fn migrate_to_current(
    conn: &mut Connection,
    display: &Path,
    from_version: u32,
    backup_path: &Path,
) -> Result<(), ProjectError> {
    let fail = |reason: String| ProjectError::MigrationFailed {
        path: display.to_path_buf(),
        from: from_version,
        to: PROJECT_FORMAT_VERSION,
        backup_path: Some(backup_path.to_path_buf()),
        reason,
    };
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|err| fail(err.to_string()))?;
    match from_version {
        1 => {
            tx.execute_batch(&format!(
                "{SCHEMA_V2_EXTENSIONS}
                 {SCHEMA_V3_EXTENSIONS}
                 {SCHEMA_V4_EXTENSIONS}
                 {SCHEMA_V5_EXTENSIONS}
                 PRAGMA user_version = {PROJECT_FORMAT_VERSION};"
            ))
            .map_err(|err| fail(err.to_string()))?;
        }
        2 => {
            tx.execute_batch(&format!(
                "{SCHEMA_V3_EXTENSIONS}
                 {SCHEMA_V4_EXTENSIONS}
                 {SCHEMA_V5_EXTENSIONS}
                 PRAGMA user_version = {PROJECT_FORMAT_VERSION};"
            ))
            .map_err(|err| fail(err.to_string()))?;
        }
        3 => {
            tx.execute_batch(&format!(
                "{SCHEMA_V4_EXTENSIONS}
                 {SCHEMA_V5_EXTENSIONS}
                 PRAGMA user_version = {PROJECT_FORMAT_VERSION};"
            ))
            .map_err(|err| fail(err.to_string()))?;
        }
        4 => {
            tx.execute_batch(&format!(
                "{SCHEMA_V5_EXTENSIONS}
                 PRAGMA user_version = {PROJECT_FORMAT_VERSION};"
            ))
            .map_err(|err| fail(err.to_string()))?;
        }
        other => {
            return Err(fail(format!("unsupported migration source v{other}")));
        }
    }
    tx.commit().map_err(|err| fail(err.to_string()))?;
    Ok(())
}

fn connect(target: &Path, display: &Path) -> Result<Connection, ProjectError> {
    // No SQLITE_OPEN_CREATE: the file must already exist.
    let flags = OpenFlags::SQLITE_OPEN_READ_WRITE
        | OpenFlags::SQLITE_OPEN_NO_MUTEX
        | OpenFlags::SQLITE_OPEN_EXRESCODE;
    let conn = Connection::open_with_flags(target, flags)
        .map_err(|err| ProjectError::sqlite(display, err))?;
    persist_wal(&conn, display)?;
    Ok(conn)
}

/// Keeps the `-wal` and `-shm` files on close, so SQLite never recreates them
/// with the folder's inherited access. With a `journal_size_limit` set (see
/// `configure`), a clean close still truncates the WAL to zero bytes.
pub(crate) fn persist_wal(conn: &Connection, display: &Path) -> Result<(), ProjectError> {
    use rusqlite::ffi;
    let mut enabled: std::ffi::c_int = 1;
    // SAFETY: `conn` owns a live handle and `enabled` outlives the call.
    let rc = unsafe {
        ffi::sqlite3_file_control(
            conn.handle(),
            c"main".as_ptr(),
            ffi::SQLITE_FCNTL_PERSIST_WAL,
            (&raw mut enabled).cast(),
        )
    };
    if rc == ffi::SQLITE_OK {
        Ok(())
    } else {
        Err(ProjectError::sqlite(
            display,
            rusqlite::Error::SqliteFailure(ffi::Error::new(rc), None),
        ))
    }
}

pub(crate) fn set_checkpoint_on_close(
    conn: &Connection,
    enabled: bool,
    display: &Path,
) -> Result<(), ProjectError> {
    conn.set_db_config(DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, !enabled)
        .map(drop)
        .map_err(|err| ProjectError::sqlite(display, err))
}

/// Per-connection settings. Temporary tables and indices stay in memory, so
/// SQLite writes no temporary files outside the private project files. Any
/// non-negative `journal_size_limit` makes a clean close truncate the
/// persistent WAL to zero bytes; this one also caps a reset WAL at 64 MiB.
fn configure(conn: &Connection, display: &Path) -> Result<(), ProjectError> {
    conn.execute_batch(
        "PRAGMA foreign_keys = ON;
         PRAGMA temp_store = MEMORY;
         PRAGMA journal_size_limit = 67108864;",
    )
    .map_err(|err| ProjectError::sqlite(display, err))
}

fn initialize(target: &Path, display: &Path) -> Result<(Connection, ProjectInfo), ProjectError> {
    let sql = |err| ProjectError::sqlite(display, err);
    let mut conn = connect(target, display)?;
    // Write the first transaction with an in-memory rollback journal, so no
    // `-journal` file is created, and give the database its first pages.
    // SQLite deletes a `-wal` file next to an empty database, so the private
    // sidecars can only be created after this commit.
    let mode: String = conn
        .query_row("PRAGMA journal_mode = MEMORY", [], |row| row.get(0))
        .map_err(sql)?;
    if !mode.eq_ignore_ascii_case("memory") {
        return Err(ProjectError::NotAProject {
            path: display.to_path_buf(),
            reason: "SQLite refused an in-memory journal for project creation",
        });
    }
    configure(&conn, display)?;

    let created_at_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX));
    let tx = conn.transaction().map_err(sql)?;
    tx.execute_batch(&format!(
        "PRAGMA application_id = {PROJECT_APPLICATION_ID};
         PRAGMA user_version = {PROJECT_FORMAT_VERSION};
         {SCHEMA_V1}
         {SCHEMA_V2_EXTENSIONS}
         {SCHEMA_V3_EXTENSIONS}
         {SCHEMA_V4_EXTENSIONS}
         {SCHEMA_V5_EXTENSIONS}"
    ))
    .map_err(sql)?;
    tool_store::ensure_table(&tx, display)?;
    websocket_store::ensure_table(&tx, display)?;
    scope::ensure_table(&tx, display)?;
    tx.execute(
        "INSERT INTO project (singleton, project_id, created_at_ms)
         VALUES (1, lower(hex(randomblob(16))), ?1)",
        [created_at_ms],
    )
    .map_err(sql)?;
    exchange::ensure_history_host_index(&tx, display)?;
    saved_filters::ensure_table(&tx, display)?;
    tx.commit().map_err(sql)?;

    storage::create_private_sidecars(target, display)?;
    let mode: String = conn
        .query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))
        .map_err(sql)?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(ProjectError::NotAProject {
            path: display.to_path_buf(),
            reason: "the storage location does not support SQLite WAL mode",
        });
    }

    let info = read_info(&conn, target, display)?;
    Ok((conn, info))
}

fn read_info(
    conn: &Connection,
    target: &Path,
    display: &Path,
) -> Result<ProjectInfo, ProjectError> {
    let sql = |err| ProjectError::sqlite(display, err);
    let not_a_project = |reason| ProjectError::NotAProject {
        path: display.to_path_buf(),
        reason,
    };
    let pragma = |name: &str| -> Result<i64, ProjectError> {
        conn.query_row(&format!("PRAGMA {name}"), [], |row| row.get(0))
            .map_err(sql)
    };

    if pragma("application_id")? != i64::from(PROJECT_APPLICATION_ID) {
        return Err(not_a_project(
            "it is a SQLite database from another application",
        ));
    }
    let format_version = match u32::try_from(pragma("user_version")?) {
        Ok(version)
            if (MIN_SUPPORTED_FORMAT_VERSION..=PROJECT_FORMAT_VERSION).contains(&version) =>
        {
            version
        }
        Ok(found) if found > PROJECT_FORMAT_VERSION => {
            return Err(ProjectError::UnsupportedVersion {
                path: display.to_path_buf(),
                found,
                supported: PROJECT_FORMAT_VERSION,
            });
        }
        _ => return Err(not_a_project("project creation did not finish")),
    };
    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .map_err(sql)?;
    if !mode.eq_ignore_ascii_case("wal") {
        return Err(not_a_project("it is not in WAL journal mode"));
    }

    let has_table: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'project')",
            [],
            |row| row.get(0),
        )
        .map_err(sql)?;
    if !has_table {
        return Err(not_a_project("its project record is missing"));
    }
    let (id, created_at_ms): (String, i64) = conn
        .query_row(
            "SELECT project_id, created_at_ms FROM project WHERE singleton = 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(|err| match err {
            rusqlite::Error::QueryReturnedNoRows => not_a_project("its project record is missing"),
            other => sql(other),
        })?;
    if id.len() != 32 || !id.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')) {
        return Err(not_a_project("its project identifier is malformed"));
    }

    Ok(ProjectInfo {
        id: ProjectId(id),
        format_version,
        created_at_ms,
        path: target.to_path_buf(),
    })
}

#[cfg(test)]
mod busy_timeout_tests {
    use super::*;
    use std::sync::mpsc;
    use std::thread;
    use std::time::Instant;

    fn busy_timeout(conn: &Connection) -> i64 {
        conn.query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .unwrap()
    }

    fn temp_project(tag: &str) -> (PathBuf, Project) {
        let dir = std::env::temp_dir().join(format!(
            "wb-busy-{tag}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&dir).unwrap();
        let project = Project::create(dir.join("busy.wbproj")).unwrap();
        (dir, project)
    }

    fn one_exchange(project: &mut Project) -> ExchangeId {
        project
            .begin_exchange(&NewRequest {
                connection_id: None,
                stream_id: None,
                method: "GET".into(),
                authority: "example.test".into(),
                path: "/".into(),
                protocol_version: "HTTP/1.1".into(),
                started_at_ms: 0,
                fidelity: HeaderFidelity::ParsedFields,
                headers: Vec::new(),
                body: None,
            })
            .unwrap()
            .exchange_id
    }

    /// The main writer keeps rusqlite's open-time 5000 ms busy timeout
    /// (unchanged from M3.2), and the annotation connection matches it.
    #[test]
    fn writer_reader_and_annotation_connections_wait_5000_ms() {
        let (dir, project) = temp_project("values");
        assert_eq!(busy_timeout(&project.conn), 5000, "main writer");
        let reader = project.open_reader().unwrap();
        assert_eq!(busy_timeout(&reader.conn), 5000, "reader");
        let annotation = Project::open_annotation_connection(project.info()).unwrap();
        assert_eq!(busy_timeout(&annotation), 5000, "annotation write");
        drop(annotation);
        reader.close().unwrap();
        project.close().unwrap();
        let _ = fs::remove_dir_all(dir);
    }

    /// An annotation write that meets the writer's open transaction waits
    /// for its commit instead of failing, and commits afterwards.
    #[test]
    fn annotation_write_waits_for_the_writer_transaction() {
        let (dir, mut project) = temp_project("contention");
        let exchange = one_exchange(&mut project);
        project.conn.execute_batch("BEGIN IMMEDIATE;").unwrap();

        let info = project.info().clone();
        let (started_tx, started_rx) = mpsc::channel();
        let writer = thread::spawn(move || {
            started_tx.send(()).unwrap();
            let start = Instant::now();
            let result = Project::write_annotation_for_info(
                &info,
                exchange,
                &Annotation {
                    color: None,
                    note: "after commit".into(),
                },
                false,
            );
            (result, start.elapsed())
        });
        started_rx.recv().unwrap();
        thread::sleep(Duration::from_millis(300));
        project.conn.execute_batch("COMMIT;").unwrap();

        let (result, waited) = writer.join().unwrap();
        assert!(result.unwrap().is_some());
        assert!(
            waited >= Duration::from_millis(200),
            "the write waited for the commit: {waited:?}"
        );
        assert_eq!(
            project
                .read_annotation(exchange)
                .unwrap()
                .unwrap()
                .annotation
                .note,
            "after commit"
        );
        project.close().unwrap();
        let _ = fs::remove_dir_all(dir);
    }
}
