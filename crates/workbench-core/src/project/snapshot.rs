//! Standalone snapshots. Only the last, atomic rename exposes the chosen name.
//! All SQLite writes, validation sidecars and interrupted work stay in a new
//! owner-only directory on the destination volume.

use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rusqlite::backup::{Backup, StepResult};
use rusqlite::{Connection, OpenFlags};

use super::{
    ProjectError, ProjectInfo, ProjectReader, check_format, read_info, sidecar, storage,
    validate_schema, validation_connection,
};

const COMPANIONS: [&str; 4] = ["-wal", "-shm", "-journal", storage::LOCK_SUFFIX];

impl ProjectReader {
    /// Copy the current committed view through this independent WAL reader.
    /// The capture writer can continue committing throughout the operation.
    pub fn backup_to(&self, destination: &Path) -> Result<(), ProjectError> {
        let target = fresh_target(destination)?;
        let stage = Stage::new(&target)?;
        stage.copy_database(&self.conn, &self.info)?;
        stage.verify(&self.info.path, Some(&self.info))?;
        stage.publish(&target)
    }
}

/// Restore a standalone backup at a fresh local path. Recovery and any schema
/// upgrade run on the restored file the first time it is opened as a project.
pub fn restore_backup(source: &Path, destination: &Path) -> Result<(), ProjectError> {
    let source = storage::resolve_existing(source)?;
    storage::ensure_local(&source, &source)?;
    require_standalone(&source)?;
    let target = fresh_target(destination)?;
    let stage = Stage::new(&target)?;

    // The source may be read-only. Never open it in SQLite or create a lock
    // or sidecar beside it. A workbench writer leaves a persistent lock file,
    // so the second check also catches a project opened during the copy.
    let mut input = File::open(&source).map_err(|err| ProjectError::io(&source, "read", err))?;
    let mut output = File::options()
        .write(true)
        .open(&stage.db)
        .map_err(|err| ProjectError::io(&target, "open temporary snapshot for", err))?;
    io::copy(&mut input, &mut output)
        .map_err(|err| ProjectError::io(&target, "copy snapshot to", err))?;
    drop(output);
    require_standalone(&source)?;
    stage.verify(&source, None)?;
    stage.publish(&target)
}

fn exists(path: &Path) -> Result<bool, ProjectError> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(ProjectError::io(path, "inspect", err)),
    }
}

fn require_standalone(path: &Path) -> Result<(), ProjectError> {
    for suffix in COMPANIONS {
        if exists(&sidecar(path, suffix))? {
            return Err(ProjectError::InvalidArgument {
                reason: "restore requires a standalone backup file; use Back up on an open project",
            });
        }
    }
    Ok(())
}

fn fresh_target(display: &Path) -> Result<PathBuf, ProjectError> {
    let target = storage::resolve_new(display)?;
    storage::ensure_local(&target, display)?;
    let name = target
        .file_name()
        .expect("resolve_new requires a name")
        .as_encoded_bytes();
    if COMPANIONS.iter().any(|suffix| {
        name.len() >= suffix.len()
            && name[name.len() - suffix.len()..].eq_ignore_ascii_case(suffix.as_bytes())
    }) {
        return Err(ProjectError::InvalidArgument {
            reason: "choose a file name that is not a project sidecar",
        });
    }
    #[cfg(windows)]
    if name.contains(&b':') || name.ends_with(b".") || name.ends_with(b" ") {
        return Err(ProjectError::InvalidArgument {
            reason: "choose an unambiguous Windows file name",
        });
    }
    require_fresh(&target)?;
    Ok(target)
}

fn require_fresh(target: &Path) -> Result<(), ProjectError> {
    for suffix in ["", "-wal", "-shm", "-journal", storage::LOCK_SUFFIX] {
        let path = sidecar(target, suffix);
        if exists(&path)? {
            return Err(ProjectError::AlreadyExists { path });
        }
    }
    Ok(())
}

pub(super) struct Stage {
    dir: PathBuf,
    db: PathBuf,
}

impl Stage {
    pub(super) fn new(target: &Path) -> Result<Self, ProjectError> {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let dir = loop {
            let index = NEXT.fetch_add(1, Ordering::Relaxed);
            let path =
                target.with_file_name(format!(".wb-snapshot-{}-{index}.tmp", std::process::id()));
            // Avoid taking the requested destination itself as the private stage.
            if path == target {
                continue;
            }
            match storage::create_private_dir(&path) {
                Ok(()) => break path,
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(err) => return Err(ProjectError::io(target, "prepare snapshot for", err)),
            }
        };
        let stage = Self {
            db: dir.join("snapshot"),
            dir,
        };
        storage::create_private_file(&stage.db, target)?;
        Ok(stage)
    }

    pub(super) fn copy_database(
        &self,
        source: &Connection,
        expected: &ProjectInfo,
    ) -> Result<(), ProjectError> {
        let sql = |err| ProjectError::sqlite(&expected.path, err);
        let tx = source.unchecked_transaction().map_err(sql)?;
        // The read fixes the WAL end mark before the first backup step. A busy
        // writer cannot repeatedly restart the backup or splice in later pages.
        let info = read_info(&tx, &expected.path, &expected.path)?;
        if &info != expected {
            return Err(ProjectError::InvalidState {
                reason: "the open project identity changed",
            });
        }
        let mut dst = Connection::open_with_flags(&self.db, OpenFlags::SQLITE_OPEN_READ_WRITE)
            .map_err(sql)?;
        dst.execute_batch("PRAGMA journal_mode = MEMORY; PRAGMA temp_store = MEMORY;")
            .map_err(sql)?;
        let backup = Backup::new(&tx, &mut dst).map_err(sql)?;
        loop {
            match backup.step(128).map_err(sql)? {
                StepResult::Done => break,
                StepResult::More => continue,
                // The source view is pinned and the destination belongs only to
                // us. Do not spin indefinitely on unexpected SQLite contention.
                _ => {
                    return Err(ProjectError::InvalidState {
                        reason: "SQLite could not finish the snapshot; retry the backup",
                    });
                }
            }
        }
        drop(backup);
        dst.close().map_err(|(_, err)| sql(err))?;
        tx.commit().map_err(sql)
    }

    pub(super) fn verify(
        &self,
        display: &Path,
        expected: Option<&ProjectInfo>,
    ) -> Result<(), ProjectError> {
        File::options()
            .write(true)
            .open(&self.db)
            .and_then(|file| file.sync_all())
            .map_err(|err| ProjectError::io(display, "sync temporary snapshot for", err))?;
        check_format(&self.db, display)?;
        storage::create_private_sidecars(&self.db, display)?;
        let conn = validation_connection(&self.db, display)?;
        let sql = |err| ProjectError::sqlite(display, err);
        conn.execute_batch(
            "PRAGMA temp_store = MEMORY; PRAGMA trusted_schema = OFF; PRAGMA query_only = ON;",
        )
        .map_err(sql)?;
        let info = validate_schema(&conn, &self.db, display)?;
        if expected.is_some_and(|e| {
            e.id != info.id
                || e.created_at_ms != info.created_at_ms
                || e.format_version != info.format_version
        }) {
            return Err(ProjectError::InvalidState {
                reason: "snapshot identity differs from the source",
            });
        }
        let check: String = conn
            .query_row("PRAGMA integrity_check(1)", [], |row| row.get(0))
            .map_err(sql)?;
        let refs_ok = !conn
            .prepare("PRAGMA foreign_key_check")
            .map_err(sql)?
            .exists([])
            .map_err(sql)?;
        if check != "ok" || !refs_ok {
            return Err(ProjectError::NotAProject {
                path: display.into(),
                reason: "the snapshot failed integrity verification",
            });
        }
        if info.format_version >= 2 {
            verify_body_ranges(&conn, display)?;
        }
        Ok(())
    }

    pub(super) fn publish(&self, target: &Path) -> Result<(), ProjectError> {
        require_fresh(target)?;
        storage::publish_new(&self.db, target).map_err(|err| match err.kind() {
            io::ErrorKind::AlreadyExists => ProjectError::AlreadyExists {
                path: target.into(),
            },
            _ => ProjectError::io(target, "publish snapshot to", err),
        })
    }
}

impl Drop for Stage {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let _ = fs::remove_file(sidecar(&self.db, suffix));
        }
        let _ = fs::remove_dir(&self.dir);
    }
}

fn verify_body_ranges(conn: &Connection, path: &Path) -> Result<(), ProjectError> {
    // The index orders chunks by body and offset. Every body must start at
    // zero, have adjacent ranges, and end exactly at the published length.
    let invalid: bool = conn.query_row(
        "SELECT EXISTS (
             SELECT 1 FROM (
                 SELECT offset, lag(end_offset, 1, 0) OVER (PARTITION BY body_id ORDER BY offset) AS previous_end
                 FROM body_chunks
             ) WHERE offset != previous_end
         ) OR EXISTS (
             SELECT 1 FROM bodies b WHERE b.committed_len != COALESCE((
                 SELECT c.end_offset FROM body_chunks c WHERE c.body_id = b.id ORDER BY c.offset DESC LIMIT 1
             ), 0)
         )", [], |row| row.get(0))
        .map_err(|err| ProjectError::sqlite(path, err))?;
    if invalid {
        return Err(ProjectError::NotAProject {
            path: path.into(),
            reason: "stored body chunks do not cover their committed ranges",
        });
    }
    Ok(())
}
