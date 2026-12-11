//! Standalone snapshots. Only the last, atomic rename exposes the chosen name.
//! All SQLite writes, validation sidecars and interrupted work stay in a new
//! owner-only directory on the destination volume.

use std::collections::BTreeSet;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use rusqlite::backup::{Backup, StepResult};
use rusqlite::{Connection, OpenFlags};

use super::{
    PROJECT_FORMAT_VERSION, ProjectError, ProjectInfo, ProjectReader, SCHEMA_V1,
    SCHEMA_V2_EXTENSIONS, SCHEMA_V3_EXTENSIONS, SCHEMA_V4_EXTENSIONS, check_format, read_info,
    sidecar, storage, validate_schema, validation_connection,
};

/// Companion files a project keeps beside its database. File names are
/// compared with them case-insensitively.
pub(crate) const COMPANIONS: [&str; 4] = ["-wal", "-shm", "-journal", storage::LOCK_SUFFIX];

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
        verify_columns(&conn, info.format_version, display)?;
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
        if info.format_version >= 2 && !body_ranges_valid(&conn).map_err(sql)? {
            return Err(ProjectError::NotAProject {
                path: display.into(),
                reason: "stored body chunks do not cover their committed ranges",
            });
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

/// A table can pass SQLite integrity checks after a required column has been
/// renamed or removed. Derive the required columns from the shipped DDL so a
/// structurally sound but unusable project never becomes a published copy.
fn verify_columns(conn: &Connection, version: u32, display: &Path) -> Result<(), ProjectError> {
    let sql = |err| ProjectError::sqlite(display, err);
    let reference = Connection::open_in_memory().map_err(sql)?;
    // A format bump must also supply the corresponding snapshot reference.
    const DDL: [&str; PROJECT_FORMAT_VERSION as usize] = [
        SCHEMA_V1,
        SCHEMA_V2_EXTENSIONS,
        SCHEMA_V3_EXTENSIONS,
        SCHEMA_V4_EXTENSIONS,
    ];
    for ddl in DDL.iter().take(version as usize) {
        reference.execute_batch(ddl).map_err(sql)?;
    }
    let columns = |db: &Connection| -> rusqlite::Result<BTreeSet<(String, String, String, i64)>> {
        db.prepare(
            "SELECT t.name, c.name, upper(c.type), c.pk
             FROM sqlite_schema t, pragma_table_info(t.name) c
             WHERE t.type = 'table' AND t.name NOT GLOB 'sqlite_*'",
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))?
        .collect()
    };
    if !columns(&reference)
        .map_err(sql)?
        .is_subset(&columns(conn).map_err(sql)?)
    {
        return Err(ProjectError::NotAProject {
            path: display.into(),
            reason: "the snapshot is missing required project columns or keys",
        });
    }
    Ok(())
}

/// Walk both primary keys in order. Seeking the preceding chunk in the
/// WITHOUT ROWID table revisits keys with potentially large overflow pages.
/// Each cursor here advances once per row and keeps no history. SQLite
/// evaluates length(BLOB) from the record header.
fn body_ranges_valid(conn: &Connection) -> rusqlite::Result<bool> {
    let mut bodies = conn.prepare("SELECT id, committed_len FROM bodies ORDER BY id")?;
    let mut chunks = conn.prepare(
        "SELECT body_id, offset, end_offset, length(data)
         FROM body_chunks ORDER BY body_id, offset",
    )?;
    let mut bodies = bodies.query([])?;
    let mut chunks = chunks.query([])?;
    let mut chunk = chunks.next()?;
    while let Some(body) = bodies.next()? {
        let id: i64 = body.get(0)?;
        let mut next_offset = 0;
        while let Some(row) = chunk {
            if row.get::<_, i64>(0)? != id {
                break;
            }
            let start: i64 = row.get(1)?;
            let end: i64 = row.get(2)?;
            let length: i64 = row.get(3)?;
            if start != next_offset || end <= start || end - start != length {
                return Ok(false);
            }
            next_offset = end;
            chunk = chunks.next()?;
        }
        if next_offset != body.get::<_, i64>(1)? {
            return Ok(false);
        }
    }
    Ok(chunk.is_none())
}
