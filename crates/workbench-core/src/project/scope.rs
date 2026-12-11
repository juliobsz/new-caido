//! Storage of project scope rules (see [`crate::scope`] for semantics).
//!
//! Rules live in their own additive table, created when a project is created
//! or attached under the writer claim, so the project format version is
//! unchanged and later format migrations keep the table. Adding, changing or
//! removing a rule never touches exchange, message, header or body rows.

use std::fmt;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use rusqlite::{Connection, ErrorCode, OptionalExtension, TransactionBehavior, params};

use super::{ProjectError, ProjectId};
use crate::scope::{ScopeKind, ScopePattern, ScopePatternError, ScopeRule, ScopeRuleId};

/// Longest a scope write waits for another writer's transaction (capture,
/// trust or another short-lived write) before giving up with
/// [`ScopeError::Busy`]. Scope edits run on the UI thread, so they must not
/// inherit the 5 s busy timeout the project connections use for capture.
pub const SCOPE_WRITE_BUSY_WAIT: Duration = Duration::from_millis(50);

/// Additive table; `pattern` holds the canonical text form, so one pattern
/// has exactly one kind. `AUTOINCREMENT` keeps a high-water mark in
/// `sqlite_sequence`, so a rule ID is never issued twice: a caller still
/// holding the ID of a removed rule gets [`ScopeError::Missing`] instead of
/// reaching a newer rule.
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS scope_rules (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    kind          TEXT    NOT NULL CHECK (kind IN ('in', 'out')),
    pattern       TEXT    NOT NULL UNIQUE CHECK (length(pattern) BETWEEN 1 AND 2048),
    created_at_ms INTEGER NOT NULL
) STRICT;";

/// Same columns under a temporary name, for upgrading a table created before
/// rule IDs were made non-reusable.
const REBUILD: &str = "
CREATE TABLE scope_rules_rebuild (
    id            INTEGER PRIMARY KEY AUTOINCREMENT,
    kind          TEXT    NOT NULL CHECK (kind IN ('in', 'out')),
    pattern       TEXT    NOT NULL UNIQUE CHECK (length(pattern) BETWEEN 1 AND 2048),
    created_at_ms INTEGER NOT NULL
) STRICT;
INSERT INTO scope_rules_rebuild (id, kind, pattern, created_at_ms)
    SELECT id, kind, pattern, created_at_ms FROM scope_rules ORDER BY id;";

/// Creates the table, or upgrades one from before rule IDs were made
/// non-reusable. The upgrade copies every row with its ID into an
/// `AUTOINCREMENT` table, which records the highest live ID as the
/// high-water mark, verifies the copy and swaps the tables inside one
/// savepoint; on any failure nothing changes and the open fails. IDs removed
/// before the upgrade left no record and cannot be reconstructed, so new
/// rules continue after the highest live ID.
pub(super) fn ensure_table(conn: &Connection, path: &Path) -> Result<(), ProjectError> {
    let sql = |err| ProjectError::sqlite(path, err);
    conn.execute_batch(SCHEMA).map_err(sql)?;
    let ddl: String = conn
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = 'scope_rules'",
            [],
            |row| row.get(0),
        )
        .map_err(sql)?;
    if ddl.to_ascii_uppercase().contains("AUTOINCREMENT") {
        return Ok(());
    }
    conn.execute_batch("SAVEPOINT scope_rules_upgrade;")
        .map_err(sql)?;
    let upgraded = (|| -> Result<(), ProjectError> {
        conn.execute_batch(REBUILD).map_err(sql)?;
        let count = |table: &str| -> Result<(i64, i64), ProjectError> {
            conn.query_row(
                &format!("SELECT count(*), coalesce(total(id), 0) FROM {table}"),
                [],
                |row| Ok((row.get(0)?, row.get::<_, f64>(1)? as i64)),
            )
            .map_err(sql)
        };
        if count("scope_rules")? != count("scope_rules_rebuild")? {
            return Err(ProjectError::Integrity {
                path: path.to_path_buf(),
                reason: "scope rules did not copy completely while upgrading their table".into(),
            });
        }
        conn.execute_batch(
            "DROP TABLE scope_rules;
             ALTER TABLE scope_rules_rebuild RENAME TO scope_rules;",
        )
        .map_err(sql)
    })();
    match upgraded {
        Ok(()) => conn
            .execute_batch("RELEASE scope_rules_upgrade;")
            .map_err(sql),
        Err(err) => {
            let _ =
                conn.execute_batch("ROLLBACK TO scope_rules_upgrade; RELEASE scope_rules_upgrade;");
            Err(err)
        }
    }
}

/// Why a scope change was not saved. Nothing was written.
#[derive(Debug)]
pub enum ScopeError {
    Project(ProjectError),
    InvalidPattern(ScopePatternError),
    /// Another rule already has this pattern.
    Duplicate {
        existing: ScopeRuleId,
        kind: ScopeKind,
    },
    /// The rule no longer exists.
    Missing(ScopeRuleId),
    /// The change names a project that is no longer the open one.
    ProjectChanged {
        expected: ProjectId,
    },
    /// Another write held the project for longer than
    /// [`SCOPE_WRITE_BUSY_WAIT`]. Nothing was written; retrying the same
    /// change is safe.
    Busy,
}

impl fmt::Display for ScopeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Project(err) => err.fmt(f),
            Self::InvalidPattern(err) => write!(f, "Invalid scope pattern: {err}"),
            Self::Duplicate { kind, .. } => write!(
                f,
                "A rule for that pattern already exists ({}). Change that rule instead.",
                kind.label()
            ),
            Self::Missing(_) => f.write_str("That scope rule no longer exists."),
            Self::Busy => f.write_str(
                "The project is busy saving other changes, so the scope change was not saved. \
                 Your input is kept; try again.",
            ),
            Self::ProjectChanged { expected } => write!(
                f,
                "Project {} is no longer open, so the scope change was not saved to it.",
                expected.short()
            ),
        }
    }
}

impl std::error::Error for ScopeError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Project(err) => Some(err),
            Self::InvalidPattern(err) => Some(err),
            _ => None,
        }
    }
}

impl From<ProjectError> for ScopeError {
    fn from(err: ProjectError) -> Self {
        Self::Project(err)
    }
}

/// One requested scope change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ScopeChange {
    Add {
        kind: ScopeKind,
        pattern: String,
    },
    Update {
        id: ScopeRuleId,
        kind: ScopeKind,
        pattern: String,
    },
    Remove {
        id: ScopeRuleId,
    },
}

pub(crate) fn read_rules(conn: &Connection, path: &Path) -> Result<Vec<ScopeRule>, ProjectError> {
    let sql = |err| ProjectError::sqlite(path, err);
    let mut stmt = conn
        .prepare("SELECT id, kind, pattern, created_at_ms FROM scope_rules ORDER BY id")
        .map_err(sql)?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i64>(3)?,
            ))
        })
        .map_err(sql)?;
    let mut rules = Vec::new();
    for row in rows {
        let (id, kind, pattern, created_at_ms) = row.map_err(sql)?;
        let integrity = |reason: String| ProjectError::Integrity {
            path: path.to_path_buf(),
            reason,
        };
        let kind = ScopeKind::from_stored(&kind)
            .ok_or_else(|| integrity(format!("unknown scope rule kind {kind:?}")))?;
        let pattern = ScopePattern::parse(&pattern)
            .map_err(|err| integrity(format!("unreadable scope pattern {pattern:?}: {err}")))?;
        rules.push(ScopeRule {
            id: ScopeRuleId(id),
            kind,
            pattern,
            created_at_ms,
        });
    }
    Ok(rules)
}

/// Applies one change in a single `IMMEDIATE` transaction and returns the
/// stored rule (`None` after a removal). The change is refused with
/// [`ScopeError::ProjectChanged`] unless the database is `expected_project`.
pub(crate) fn apply_change(
    conn: &mut Connection,
    path: &Path,
    expected_project: &ProjectId,
    change: &ScopeChange,
) -> Result<Option<ScopeRule>, ScopeError> {
    let parsed = match change {
        ScopeChange::Add { pattern, .. } | ScopeChange::Update { pattern, .. } => {
            Some(ScopePattern::parse(pattern).map_err(ScopeError::InvalidPattern)?)
        }
        ScopeChange::Remove { .. } => None,
    };
    let sql = |err: rusqlite::Error| {
        if err.sqlite_error_code() == Some(ErrorCode::DatabaseBusy) {
            ScopeError::Busy
        } else {
            ScopeError::Project(ProjectError::sqlite(path, err))
        }
    };
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(sql)?;
    let found: String = tx
        .query_row(
            "SELECT project_id FROM project WHERE singleton = 1",
            [],
            |row| row.get(0),
        )
        .map_err(sql)?;
    if found != expected_project.as_str() {
        return Err(ScopeError::ProjectChanged {
            expected: expected_project.clone(),
        });
    }
    let duplicate = |tx: &rusqlite::Transaction<'_>, canonical: &str, except: Option<i64>| {
        tx.query_row(
            "SELECT id, kind FROM scope_rules WHERE pattern = ?1 AND id IS NOT ?2",
            params![canonical, except],
            |row| Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?)),
        )
        .optional()
    };
    let stored = match (change, parsed) {
        (ScopeChange::Add { kind, .. }, Some(pattern)) => {
            let canonical = pattern.to_string();
            if let Some((id, existing)) = duplicate(&tx, &canonical, None).map_err(sql)? {
                return Err(duplicate_error(id, &existing));
            }
            let created_at_ms = now_ms();
            tx.execute(
                "INSERT INTO scope_rules (kind, pattern, created_at_ms) VALUES (?1, ?2, ?3)",
                params![kind.as_str(), canonical, created_at_ms],
            )
            .map_err(sql)?;
            Some(ScopeRule {
                id: ScopeRuleId(tx.last_insert_rowid()),
                kind: *kind,
                pattern,
                created_at_ms,
            })
        }
        (ScopeChange::Update { id, kind, .. }, Some(pattern)) => {
            let created_at_ms: i64 = tx
                .query_row(
                    "SELECT created_at_ms FROM scope_rules WHERE id = ?1",
                    [id.0],
                    |row| row.get(0),
                )
                .optional()
                .map_err(sql)?
                .ok_or(ScopeError::Missing(*id))?;
            let canonical = pattern.to_string();
            if let Some((other, existing)) = duplicate(&tx, &canonical, Some(id.0)).map_err(sql)? {
                return Err(duplicate_error(other, &existing));
            }
            tx.execute(
                "UPDATE scope_rules SET kind = ?1, pattern = ?2 WHERE id = ?3",
                params![kind.as_str(), canonical, id.0],
            )
            .map_err(sql)?;
            Some(ScopeRule {
                id: *id,
                kind: *kind,
                pattern,
                created_at_ms,
            })
        }
        (ScopeChange::Remove { id }, _) => {
            let removed = tx
                .execute("DELETE FROM scope_rules WHERE id = ?1", [id.0])
                .map_err(sql)?;
            if removed == 0 {
                return Err(ScopeError::Missing(*id));
            }
            None
        }
        _ => unreachable!("add and update always carry a parsed pattern"),
    };
    tx.commit().map_err(sql)?;
    Ok(stored)
}

fn duplicate_error(id: i64, kind: &str) -> ScopeError {
    ScopeError::Duplicate {
        existing: ScopeRuleId(id),
        kind: ScopeKind::from_stored(kind).unwrap_or(ScopeKind::In),
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}

#[cfg(test)]
mod tests {
    use std::sync::{Arc, Mutex};
    use std::{env, fs, process};

    use rusqlite::hooks::{AuthAction, AuthContext, Authorization};

    use std::time::{Duration, Instant};

    use rusqlite::Connection;

    use super::ScopeError;
    use crate::scope::ScopeKind;
    use crate::{CaptureConfig, WorkbenchCore};

    /// Well under the 5 s busy timeout a scope write used to inherit.
    const RESPONSIVE: Duration = Duration::from_secs(1);

    /// Holds the project's SQLite write lock from another connection, as a
    /// long capture or trust transaction would.
    fn hold_writer(path: &std::path::Path) -> Connection {
        let conn = Connection::open(path).unwrap();
        conn.execute_batch("BEGIN IMMEDIATE;").unwrap();
        conn
    }

    fn assert_busy<T: std::fmt::Debug>(result: Result<T, ScopeError>, started: Instant) {
        let elapsed = started.elapsed();
        assert!(matches!(result, Err(ScopeError::Busy)), "{result:?}");
        assert!(elapsed < RESPONSIVE, "scope write blocked for {elapsed:?}");
    }

    /// A scope edit under writer contention returns `Busy` promptly,
    /// writes nothing, leaves the main connection's busy timeout unchanged
    /// and succeeds when retried after the other writer finishes, both on
    /// the project's main connection and while capture holds the project.
    #[test]
    fn contended_scope_writes_return_busy_promptly_and_retry_cleanly() {
        let dir = env::temp_dir().join(format!("wb-m41-scope-busy-{}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("p.wbproj");
        let mut core = WorkbenchCore::new();
        let info = core.create_project(&path).unwrap();
        let rule = core
            .add_scope_rule(&info.id, ScopeKind::In, "a.test")
            .unwrap();
        core.drain_notifications();

        // Main connection path.
        let lock = hold_writer(&path);
        let started = Instant::now();
        assert_busy(
            core.add_scope_rule(&info.id, ScopeKind::Out, "b.test"),
            started,
        );
        let started = Instant::now();
        assert_busy(
            core.update_scope_rule(&info.id, rule.id, ScopeKind::Out, "a.test"),
            started,
        );
        let started = Instant::now();
        assert_busy(core.remove_scope_rule(&info.id, rule.id), started);
        assert!(
            core.status_line.contains("try again"),
            "{}",
            core.status_line
        );
        assert!(core.drain_notifications().notifications.is_empty());
        let main_timeout: i64 = core
            .project
            .as_ref()
            .unwrap()
            .conn
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .unwrap();
        assert_eq!(main_timeout, 5000, "capture busy policy must be unchanged");
        lock.execute_batch("ROLLBACK;").unwrap();
        core.add_scope_rule(&info.id, ScopeKind::Out, "b.test")
            .unwrap();
        assert_eq!(core.scope_rules().unwrap().rules().len(), 2);

        // Short-lived connection path while capture holds the project.
        core.start_capture(CaptureConfig::loopback(0)).unwrap();
        let lock = hold_writer(&path);
        let started = Instant::now();
        assert_busy(
            core.add_scope_rule(&info.id, ScopeKind::In, "c.test"),
            started,
        );
        lock.execute_batch("ROLLBACK;").unwrap();
        drop(lock);
        core.add_scope_rule(&info.id, ScopeKind::In, "c.test")
            .unwrap();
        core.stop_capture().unwrap();
        assert_eq!(core.scope_rules().unwrap().rules().len(), 3);
        core.close_project().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }

    /// Reading the rules touches only `scope_rules`, never exchanges,
    /// headers, bodies or chunks (checked by SQLite's authorizer).
    #[test]
    fn reading_rules_touches_only_the_scope_table() {
        let dir = env::temp_dir().join(format!("wb-m41-scope-auth-{}", process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let mut core = WorkbenchCore::new();
        let info = core.create_project(dir.join("p.wbproj")).unwrap();
        core.add_scope_rule(&info.id, ScopeKind::In, "a.test")
            .unwrap();

        let mut reader = core.open_reader().unwrap();
        let tables = Arc::new(Mutex::new(Vec::<String>::new()));
        let log = Arc::clone(&tables);
        reader
            .connection_mut()
            .authorizer(Some(move |ctx: AuthContext<'_>| {
                if let AuthAction::Read { table_name, .. } = ctx.action {
                    log.lock().unwrap().push(table_name.to_string());
                    if table_name != "scope_rules" {
                        return Authorization::Deny;
                    }
                }
                Authorization::Allow
            }))
            .unwrap();
        assert_eq!(reader.scope_rules().unwrap().len(), 1);
        let read = tables.lock().unwrap().clone();
        assert!(!read.is_empty());
        assert!(read.iter().all(|t| t == "scope_rules"), "{read:?}");
        drop(reader);
        core.close_project().unwrap();
        let _ = fs::remove_dir_all(&dir);
    }
}
