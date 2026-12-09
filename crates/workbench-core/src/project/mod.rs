//! Local project storage: one SQLite database per project (ADR 0002,
//! `docs/specs/projects.md`).
//!
//! A project is a single database file plus sidecars in the same directory:
//! SQLite's `-wal` and `-shm` files and a `.lock` file that carries the
//! OS-released writer claim. All four are created user-private and persist
//! across closes; a clean close checkpoints and truncates the `-wal` to zero
//! bytes. The format is plaintext; captures stored in later slices can
//! contain credentials and other secrets.
//!
//! Opening follows a fixed order so that nothing is written to a project this
//! build does not understand:
//!
//! 1. Resolve the path and refuse a detectable network filesystem.
//! 2. Detect the format read-only from the main file and committed WAL frames,
//!    with no SQLite connection (see `inspect`).
//! 3. Take the exclusive writer lock, then repeat detection under the claim.
//! 4. Only then let SQLite validate the project record, on a probe connection
//!    that never checkpoints or touches `-shm` (see `validate`). If SQLite
//!    still refuses the file, the empty `-wal` and `-shm` files this open
//!    created are removed again; the main file and existing sidecars are
//!    byte-for-byte unchanged and only the `.lock` sidecar may remain.
//! 5. Open the project's connection read-write.

mod inspect;
mod storage;

use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::config::DbConfig;
use rusqlite::{Connection, ErrorCode, OpenFlags};

pub use storage::{LOCK_SUFFIX, is_user_private};

use inspect::{Verdict, sidecar};
use storage::WriterLock;

/// Project schema version written by this build and the newest it opens.
pub const PROJECT_FORMAT_VERSION: u32 = 1;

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

/// Stable, random project identity: 128 bits as 32 lowercase hex digits.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct ProjectId(String);

impl ProjectId {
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

/// Typed failures of project open, create and close.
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
    /// The project was written by a newer format. Nothing was written.
    UnsupportedVersion {
        path: PathBuf,
        found: u32,
        supported: u32,
    },
    /// The path is not a complete project. Nothing was written.
    NotAProject { path: PathBuf, reason: &'static str },
    /// The project is on a network filesystem that cannot hold a project.
    NetworkFilesystem { path: PathBuf, filesystem: String },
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
    fn io(path: &Path, operation: &'static str, source: io::Error) -> Self {
        Self::Io {
            path: path.to_path_buf(),
            operation,
            source,
        }
    }

    fn sqlite(path: &Path, source: rusqlite::Error) -> Self {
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
            | Self::NotAProject { path, .. }
            | Self::NetworkFilesystem { path, .. }
            | Self::Io { path, .. }
            | Self::Storage { path, .. } => Some(path),
            Self::ActionInProgress { .. } => None,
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
}

impl fmt::Debug for Project {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Project").field("info", &self.info).finish()
    }
}

impl Project {
    /// Creates a schema v1 project at a path that must not exist yet.
    pub fn create(path: impl AsRef<Path>) -> Result<Self, ProjectError> {
        let display = path.as_ref();
        let target = storage::resolve_new(display)?;
        for suffix in ["-wal", "-shm", "-journal"] {
            // A leftover sidecar would be replayed into the new database.
            let leftover = sidecar(&target, suffix);
            if std::fs::symlink_metadata(&leftover).is_ok() {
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
            }),
            Err(err) => {
                // The file and sidecars were created by this call under the
                // claim, so removing them leaves the destination as it was.
                for suffix in ["", "-wal", "-shm", "-journal"] {
                    let _ = std::fs::remove_file(sidecar(&target, suffix));
                }
                Err(err)
            }
        }
    }

    /// Opens an existing project, refusing newer or unrecognized formats
    /// before any write access.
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
        match validate(&target, display).and_then(|_| attach(&target, display)) {
            Ok((conn, info)) => Ok(Self {
                conn,
                _lock: lock,
                info,
            }),
            Err(err) => {
                // SQLite refused what the preflight accepted. Validation
                // wrote nothing (see `validate`), so removing the empty
                // sidecars this call created restores every file except the
                // writer-lock sidecar, which is never deleted.
                storage::remove_files(&created);
                Err(err)
            }
        }
    }

    pub fn info(&self) -> &ProjectInfo {
        &self.info
    }

    /// Closes the database, checkpointing the WAL, then releases the claim.
    pub fn close(self) -> Result<(), ProjectError> {
        let Self { conn, _lock, info } = self;
        conn.close()
            .map_err(|(_, err)| ProjectError::sqlite(&info.path, err))
    }
}

fn check_format(target: &Path, display: &Path) -> Result<(), ProjectError> {
    match inspect::inspect(target).map_err(|err| ProjectError::io(display, "read", err))? {
        Verdict::Supported => Ok(()),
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

/// Reads and validates the project record on a probe connection that
/// writes nothing, whether or not the project is accepted.
///
/// Exclusive locking mode, set before the first read, makes SQLite keep the
/// WAL index in heap memory instead of the `-shm` file, so an existing
/// `-shm` is never mapped or rewritten. Closing skips the checkpoint, and
/// with the WAL persistent it neither truncates nor deletes the `-wal`.
/// The caller opens the project's real connection only after this succeeds.
fn validate(target: &Path, display: &Path) -> Result<ProjectInfo, ProjectError> {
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
    read_info(&conn, target, display)
}

/// Opens the project's connection after [`validate`] accepted it. Reading
/// the record again opens SQLite's WAL on this connection, which its close
/// needs in order to checkpoint; until the read succeeds, closing must not
/// checkpoint.
fn attach(target: &Path, display: &Path) -> Result<(Connection, ProjectInfo), ProjectError> {
    let conn = connect(target, display)?;
    set_checkpoint_on_close(&conn, false, display)?;
    let info = read_info(&conn, target, display)?;
    set_checkpoint_on_close(&conn, true, display)?;
    configure(&conn, display)?;
    Ok((conn, info))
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
fn persist_wal(conn: &Connection, display: &Path) -> Result<(), ProjectError> {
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

fn set_checkpoint_on_close(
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
         {SCHEMA_V1}"
    ))
    .map_err(sql)?;
    tx.execute(
        "INSERT INTO project (singleton, project_id, created_at_ms)
         VALUES (1, lower(hex(randomblob(16))), ?1)",
        [created_at_ms],
    )
    .map_err(sql)?;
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
    match u32::try_from(pragma("user_version")?) {
        Ok(PROJECT_FORMAT_VERSION) => {}
        Ok(found) if found > PROJECT_FORMAT_VERSION => {
            return Err(ProjectError::UnsupportedVersion {
                path: display.to_path_buf(),
                found,
                supported: PROJECT_FORMAT_VERSION,
            });
        }
        _ => return Err(not_a_project("project creation did not finish")),
    }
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
        format_version: PROJECT_FORMAT_VERSION,
        created_at_ms,
        path: target.to_path_buf(),
    })
}
