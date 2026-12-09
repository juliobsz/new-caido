//! M4.2 live backup/restore qualification fixture.
//!
//! Drives the real `workbench_core::Project` writer (schema v3, WAL, chunked
//! bodies) on an owned synthetic project and, while that writer keeps
//! committing body chunks, takes SQLite online-backup snapshots from a
//! separate read-only connection into a temporary file, validates them,
//! publishes them without clobbering, restores them to fresh destinations and
//! reopens them through `Project::open` (crash recovery). Failure cases:
//! backup process killed mid-copy, in-process abandon, destination collisions
//! (existing project, foreign file, stale `-wal`, publish race, source path).
//! An independent Python oracle (`oracle.py`, stdlib `sqlite3`) re-derives the
//! expected bytes from seeds and checks every artifact.
//!
//! This is reference/test code only. The temp-file/publish algorithm here is
//! a candidate for the M4.2 builder, not product code.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use ring::digest::{SHA256, digest};
use rusqlite::backup::{Backup, StepResult};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use workbench_core::project::is_user_private;
use workbench_core::trust::ca::generate_local_ca;
use workbench_core::MemoryCredentialStore;
use workbench_core::trust::{TrustStatus, evaluate_trust_status};
use workbench_core::{
    BodyCaptureLayer, BodyCompleteness, BodyId, ConnectionState, ExchangeId, ExchangeState, FinishExchange,
    FinishMessage, HeaderFidelity, HeaderField, ListOrder, MessageState, NewBody, NewConnection,
    NewRequest, NewResponse, PROJECT_FORMAT_VERSION, Project, ProjectError,
    RECOVERY_INTERRUPTED_REASON, RecoveryReport, RevisionId,
};

// ---------------------------------------------------------------------------
// Deterministic body stream shared with oracle.py:
//   block k = SHA-256(b"m42-body\0" || seed u64 LE || k u64 LE), 32 bytes.
// ---------------------------------------------------------------------------

fn stream_block(seed: u64, k: u64) -> [u8; 32] {
    let mut input = Vec::with_capacity(25);
    input.extend_from_slice(b"m42-body\0");
    input.extend_from_slice(&seed.to_le_bytes());
    input.extend_from_slice(&k.to_le_bytes());
    let mut out = [0u8; 32];
    out.copy_from_slice(digest(&SHA256, &input).as_ref());
    out
}

fn stream_bytes(seed: u64, start: u64, len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(len);
    let mut pos = start;
    while out.len() < len {
        let block = stream_block(seed, pos / 32);
        let at = (pos % 32) as usize;
        let take = (32 - at).min(len - out.len());
        out.extend_from_slice(&block[at..at + take]);
        pos += take as u64;
    }
    out
}

fn sha256_hex(bytes: &[u8]) -> String {
    hex(digest(&SHA256, bytes).as_ref())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().fold(String::new(), |mut s, b| {
        let _ = write!(s, "{b:02x}");
        s
    })
}

/// Commit sizes cycle through these, so chunks split at the 4096-byte
/// chunk_limit, straddle it and include single bytes.
const COMMIT_SIZES: [usize; 8] = [1, 7, 4093, 4096, 4097, 12_000, 65_536, 300];
const CHUNK_LIMIT: usize = 4096;
const TARGET_SEED: u64 = 42;
const FILLER_SEED_BASE: u64 = 1_000;
const FILLER_EXCHANGES: u64 = 160;
const FILLER_BODY_LEN: usize = 48 * 1024;
const SIBLING_REQ: &[u8] = &[0x00, 0xFF, 0x0D, 0x0A, 0x52, 0x45, 0x51, 0x00];

// ---------------------------------------------------------------------------
// Minimal JSON writer (no serde dependency).
// ---------------------------------------------------------------------------

enum J {
    Null,
    B(bool),
    N(i128),
    F(f64),
    S(String),
    A(Vec<J>),
    O(Vec<(String, J)>),
}

fn s(text: impl Into<String>) -> J {
    J::S(text.into())
}
fn n(v: impl Into<i128>) -> J {
    J::N(v.into())
}
fn o(fields: Vec<(&str, J)>) -> J {
    J::O(fields.into_iter().map(|(k, v)| (k.to_string(), v)).collect())
}
fn p(path: &Path) -> J {
    s(path.display().to_string())
}

impl J {
    fn write(&self, out: &mut String, indent: usize) {
        let pad = "  ".repeat(indent + 1);
        let end = "  ".repeat(indent);
        match self {
            J::Null => out.push_str("null"),
            J::B(b) => out.push_str(if *b { "true" } else { "false" }),
            J::N(v) => {
                let _ = write!(out, "{v}");
            }
            J::F(v) => {
                let _ = write!(out, "{v:.3}");
            }
            J::S(text) => {
                out.push('"');
                for c in text.chars() {
                    match c {
                        '"' => out.push_str("\\\""),
                        '\\' => out.push_str("\\\\"),
                        '\n' => out.push_str("\\n"),
                        '\r' => out.push_str("\\r"),
                        '\t' => out.push_str("\\t"),
                        c if (c as u32) < 0x20 => {
                            let _ = write!(out, "\\u{:04x}", c as u32);
                        }
                        c => out.push(c),
                    }
                }
                out.push('"');
            }
            J::A(items) => {
                if items.is_empty() {
                    out.push_str("[]");
                    return;
                }
                out.push_str("[\n");
                for (i, item) in items.iter().enumerate() {
                    out.push_str(&pad);
                    item.write(out, indent + 1);
                    out.push_str(if i + 1 < items.len() { ",\n" } else { "\n" });
                }
                out.push_str(&end);
                out.push(']');
            }
            J::O(fields) => {
                if fields.is_empty() {
                    out.push_str("{}");
                    return;
                }
                out.push_str("{\n");
                for (i, (k, v)) in fields.iter().enumerate() {
                    out.push_str(&pad);
                    J::S(k.clone()).write(out, indent + 1);
                    out.push_str(": ");
                    v.write(out, indent + 1);
                    out.push_str(if i + 1 < fields.len() { ",\n" } else { "\n" });
                }
                out.push_str(&end);
                out.push('}');
            }
        }
    }
    fn render(&self) -> String {
        let mut out = String::new();
        self.write(&mut out, 0);
        out.push('\n');
        out
    }
}

// ---------------------------------------------------------------------------
// Check bookkeeping
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Checks {
    items: Vec<(String, bool, String)>,
}

impl Checks {
    fn check(&mut self, name: &str, ok: bool, detail: impl Into<String>) -> bool {
        let detail = detail.into();
        println!("[{}] {name}: {detail}", if ok { "PASS" } else { "FAIL" });
        self.items.push((name.to_string(), ok, detail));
        ok
    }
    fn failed(&self) -> usize {
        self.items.iter().filter(|(_, ok, _)| !ok).count()
    }
    fn json(&self) -> J {
        J::A(
            self.items
                .iter()
                .map(|(name, ok, detail)| {
                    o(vec![
                        ("name", s(name.clone())),
                        ("pass", J::B(*ok)),
                        ("detail", s(detail.clone())),
                    ])
                })
                .collect(),
        )
    }
}

// ---------------------------------------------------------------------------
// Filesystem helpers
// ---------------------------------------------------------------------------

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

const SIDECARS: [&str; 4] = ["-wal", "-shm", "-journal", ".lock"];

/// SHA-256 of the database and each sidecar that exists, keyed by suffix.
fn file_set_hashes(path: &Path) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for suffix in std::iter::once("").chain(SIDECARS) {
        let file = with_suffix(path, suffix);
        if let Ok(bytes) = fs::read(&file) {
            map.insert(
                if suffix.is_empty() { "db".into() } else { suffix.into() },
                format!("{}:{}", bytes.len(), sha256_hex(&bytes)),
            );
        }
    }
    map
}

fn hashes_json(map: &BTreeMap<String, String>) -> J {
    J::O(map.iter().map(|(k, v)| (k.clone(), s(v.clone()))).collect())
}

fn list_dir(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(|e| e.ok())
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

fn sqlite_uri(path: &Path, query: &str) -> String {
    let mut text = path.display().to_string().replace('\\', "/");
    if !text.starts_with('/') {
        text.insert(0, '/');
    }
    let mut enc = String::new();
    for c in text.chars() {
        match c {
            '%' => enc.push_str("%25"),
            '?' => enc.push_str("%3f"),
            '#' => enc.push_str("%23"),
            ' ' => enc.push_str("%20"),
            c => enc.push(c),
        }
    }
    format!("file://{enc}?{query}")
}

/// Read-only connection to a live project, like `Project::open_reader`.
fn open_live_reader(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_EXRESCODE,
    )?;
    conn.execute_batch("PRAGMA query_only = ON; PRAGMA busy_timeout = 5000;")?;
    Ok(conn)
}

/// Read-only, lock-free connection to a standalone (non-live) file.
fn open_immutable(path: &Path) -> rusqlite::Result<Connection> {
    Connection::open_with_flags(
        sqlite_uri(path, "immutable=1"),
        OpenFlags::SQLITE_OPEN_READ_ONLY
            | OpenFlags::SQLITE_OPEN_NO_MUTEX
            | OpenFlags::SQLITE_OPEN_URI
            | OpenFlags::SQLITE_OPEN_EXRESCODE,
    )
}

// ---------------------------------------------------------------------------
// Candidate snapshot/publish algorithm (reference for the M4.2 builder)
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug)]
enum Mode {
    /// `sqlite3_backup_step(-1)`: one read transaction, one consistent snapshot.
    SingleStep,
    /// `step(pages)` with a sleep between steps; restarts when another
    /// connection writes the source between steps.
    Stepwise {
        pages: i32,
        sleep_ms: u64,
        max_wall_ms: u64,
        abandon_after_steps: Option<u32>,
    },
}

#[derive(Debug)]
enum SnapshotError {
    Collision(String),
    Abandoned(String),
    TimedOut(String),
    Validation(String),
    Io(String),
}

impl std::fmt::Display for SnapshotError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SnapshotError::Collision(m) => write!(f, "collision: {m}"),
            SnapshotError::Abandoned(m) => write!(f, "abandoned: {m}"),
            SnapshotError::TimedOut(m) => write!(f, "timed out: {m}"),
            SnapshotError::Validation(m) => write!(f, "validation: {m}"),
            SnapshotError::Io(m) => write!(f, "io: {m}"),
        }
    }
}

impl SnapshotError {
    fn kind(&self) -> &'static str {
        match self {
            SnapshotError::Collision(_) => "collision",
            SnapshotError::Abandoned(_) => "abandoned",
            SnapshotError::TimedOut(_) => "timed_out",
            SnapshotError::Validation(_) => "validation",
            SnapshotError::Io(_) => "io",
        }
    }
}

struct SnapshotReport {
    dest: PathBuf,
    steps: u32,
    restarts: u32,
    busy_or_locked: u32,
    pages: i32,
    elapsed_ms: f64,
    started: Instant,
    header_write_read: (u8, u8),
    validation: Validation,
    user_private: Option<bool>,
}

#[derive(Clone, Debug)]
struct Validation {
    integrity: String,
    foreign_keys_violations: i64,
    application_id: i64,
    user_version: i64,
    project_id: String,
    tables_ok: bool,
    exchange_count: i64,
    target_committed_len: Option<i64>,
    target_completeness: Option<String>,
}

static NEXT_TMP: AtomicU64 = AtomicU64::new(0);

fn tmp_name_for(dest: &Path) -> PathBuf {
    let name = dest.file_name().unwrap().to_string_lossy();
    dest.with_file_name(format!(
        ".{name}.m42-tmp.{}.{}",
        std::process::id(),
        NEXT_TMP.fetch_add(1, Ordering::Relaxed)
    ))
}

fn preflight_dest(dest: &Path) -> Result<(), SnapshotError> {
    for suffix in std::iter::once("").chain(SIDECARS) {
        let file = with_suffix(dest, suffix);
        if fs::symlink_metadata(&file).is_ok() {
            return Err(SnapshotError::Collision(format!(
                "{} already exists",
                file.display()
            )));
        }
    }
    match dest.parent() {
        Some(parent) if parent.is_dir() => Ok(()),
        _ => Err(SnapshotError::Io("destination folder does not exist".into())),
    }
}

/// Validates a standalone snapshot file without creating sidecars.
fn validate_file(path: &Path, target_body: Option<i64>) -> Result<Validation, String> {
    let conn = open_immutable(path).map_err(|e| format!("open: {e}"))?;
    let q = |sql: &str| -> Result<i64, String> {
        conn.query_row(sql, [], |r| r.get(0))
            .map_err(|e| format!("{sql}: {e}"))
    };
    let integrity: String = conn
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .map_err(|e| format!("integrity_check: {e}"))?;
    let fk: i64 = {
        let mut stmt = conn
            .prepare("PRAGMA foreign_key_check")
            .map_err(|e| e.to_string())?;
        let mut rows = stmt.query([]).map_err(|e| e.to_string())?;
        let mut count = 0;
        while rows.next().map_err(|e| e.to_string())?.is_some() {
            count += 1;
        }
        count
    };
    let application_id = q("PRAGMA application_id")?;
    let user_version = q("PRAGMA user_version")?;
    let mut tables_ok = true;
    for table in [
        "project",
        "project_state",
        "connections",
        "bodies",
        "body_chunks",
        "exchanges",
        "message_revisions",
        "message_headers",
        "project_ca",
    ] {
        let exists: bool = conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type='table' AND name=?1)",
                [table],
                |r| r.get(0),
            )
            .map_err(|e| e.to_string())?;
        tables_ok &= exists;
    }
    let project_id: String = conn
        .query_row("SELECT project_id FROM project WHERE singleton=1", [], |r| {
            r.get(0)
        })
        .map_err(|e| format!("project row: {e}"))?;
    let exchange_count = q("SELECT count(*) FROM exchanges")?;
    let (target_committed_len, target_completeness) = match target_body {
        Some(id) => conn
            .query_row(
                "SELECT committed_len, completeness FROM bodies WHERE id=?1",
                [id],
                |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
            )
            .optional()
            .map_err(|e| e.to_string())?
            .map_or((None, None), |(l, c)| (Some(l), Some(c))),
        None => (None, None),
    };
    Ok(Validation {
        integrity,
        foreign_keys_violations: fk,
        application_id,
        user_version,
        project_id,
        tables_ok,
        exchange_count,
        target_committed_len,
        target_completeness,
    })
}

fn remove_with_sidecars(path: &Path) {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let _ = fs::remove_file(with_suffix(path, suffix));
    }
}

/// Snapshot `source` into a temporary file next to `dest`, validate it and
/// publish it with a no-clobber hard link. `live` selects a WAL reader on a
/// project another process/thread may be writing; otherwise the source is a
/// standalone published backup opened immutable. `before_publish` lets a
/// scenario inject a racing destination.
fn snapshot(
    source: &Path,
    live: bool,
    dest: &Path,
    mode: Mode,
    expected_project_id: &str,
    target_body: Option<i64>,
    on_step: &mut dyn FnMut(u32),
    before_publish: &mut dyn FnMut(),
) -> Result<SnapshotReport, SnapshotError> {
    preflight_dest(dest)?;
    let tmp = tmp_name_for(dest);
    // `create_new` refuses an existing name. NOTE: the product must create
    // this file user-private (storage::create_private_file); this trial file
    // inherits the folder ACL and the report records `user_private`.
    File::options()
        .write(true)
        .create_new(true)
        .open(&tmp)
        .map_err(|e| SnapshotError::Io(format!("create temp: {e}")))?;

    let result = (|| -> Result<SnapshotReport, SnapshotError> {
        let src = if live {
            open_live_reader(source)
        } else {
            open_immutable(source)
        }
        .map_err(|e| SnapshotError::Io(format!("open source: {e}")))?;
        let mut dst = Connection::open_with_flags(
            &tmp,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_EXRESCODE,
        )
        .map_err(|e| SnapshotError::Io(format!("open temp: {e}")))?;
        dst.execute_batch("PRAGMA journal_mode = MEMORY; PRAGMA temp_store = MEMORY;")
            .map_err(|e| SnapshotError::Io(format!("configure temp: {e}")))?;

        let started = Instant::now();
        let (mut steps, mut restarts, mut busy) = (0u32, 0u32, 0u32);
        let mut pages;
        {
            let backup = Backup::new(&src, &mut dst)
                .map_err(|e| SnapshotError::Io(format!("backup init: {e}")))?;
            let mut prev_remaining = i32::MAX;
            loop {
                let n_pages = match mode {
                    Mode::SingleStep => -1,
                    Mode::Stepwise { pages, .. } => pages,
                };
                let r = backup
                    .step(n_pages)
                    .map_err(|e| SnapshotError::Io(format!("backup step: {e}")))?;
                steps += 1;
                on_step(steps);
                let progress = backup.progress();
                pages = progress.pagecount;
                if progress.remaining > prev_remaining {
                    restarts += 1;
                }
                prev_remaining = progress.remaining;
                match r {
                    StepResult::Done => break,
                    StepResult::More => {}
                    _ => busy += 1,
                }
                if let Mode::Stepwise {
                    sleep_ms,
                    max_wall_ms,
                    abandon_after_steps,
                    ..
                } = mode
                {
                    if abandon_after_steps.is_some_and(|limit| steps >= limit) {
                        return Err(SnapshotError::Abandoned(format!(
                            "caller abandoned after {steps} steps ({} of {} pages left)",
                            progress.remaining, progress.pagecount
                        )));
                    }
                    if started.elapsed() > Duration::from_millis(max_wall_ms) {
                        return Err(SnapshotError::TimedOut(format!(
                            "no completed copy after {steps} steps / {restarts} restarts in {max_wall_ms} ms"
                        )));
                    }
                    thread::sleep(Duration::from_millis(sleep_ms));
                }
            }
        }
        let finished = Instant::now();
        drop(src);
        dst.close()
            .map_err(|(_, e)| SnapshotError::Io(format!("close temp: {e}")))?;
        File::options()
            .read(true)
            .write(true)
            .open(&tmp)
            .and_then(|f| f.sync_all())
            .map_err(|e| SnapshotError::Io(format!("sync temp: {e}")))?;

        let header = fs::read(&tmp).map_err(|e| SnapshotError::Io(e.to_string()))?;
        let header_write_read = (header[18], header[19]);
        let validation =
            validate_file(&tmp, target_body).map_err(SnapshotError::Validation)?;
        if !validation.integrity.eq_ignore_ascii_case("ok")
            || validation.foreign_keys_violations != 0
            || validation.application_id != 0x5742_504A
            || validation.user_version != i64::from(PROJECT_FORMAT_VERSION)
            || !validation.tables_ok
            || validation.project_id != expected_project_id
        {
            return Err(SnapshotError::Validation(format!("{validation:?}")));
        }
        let user_private = is_user_private(&tmp).ok();

        before_publish();
        // Re-check sidecars at publish time; the no-clobber link is the
        // authoritative check for the database name itself.
        for suffix in SIDECARS {
            if fs::symlink_metadata(with_suffix(dest, suffix)).is_ok() {
                return Err(SnapshotError::Collision(format!(
                    "{} appeared before publish",
                    with_suffix(dest, suffix).display()
                )));
            }
        }
        match fs::hard_link(&tmp, dest) {
            Ok(()) => {}
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
                return Err(SnapshotError::Collision(format!(
                    "{} appeared before publish (no-clobber link refused)",
                    dest.display()
                )));
            }
            Err(e) => return Err(SnapshotError::Io(format!("publish: {e}"))),
        }
        fs::remove_file(&tmp).map_err(|e| SnapshotError::Io(format!("remove temp: {e}")))?;
        Ok(SnapshotReport {
            dest: dest.to_path_buf(),
            steps,
            restarts,
            busy_or_locked: busy,
            pages,
            elapsed_ms: finished.duration_since(started).as_secs_f64() * 1000.0,
            started,
            header_write_read,
            validation,
            user_private,
        })
    })();
    if result.is_err() {
        remove_with_sidecars(&tmp);
    }
    result
}

// ---------------------------------------------------------------------------
// Live writer
// ---------------------------------------------------------------------------

#[derive(Default)]
struct WriterShared {
    stop: AtomicBool,
    acks: Mutex<Vec<(u64, Instant)>>,
    error: Mutex<Option<String>>,
}

impl WriterShared {
    fn last_ack_before(&self, t: Instant) -> u64 {
        self.acks
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, at)| *at <= t)
            .map(|(len, _)| *len)
            .max()
            .unwrap_or(0)
    }
    fn ack_count(&self) -> usize {
        self.acks.lock().unwrap().len()
    }
    fn acked(&self, len: u64) -> bool {
        self.acks.lock().unwrap().iter().any(|(l, _)| *l == len)
    }
    fn latest(&self) -> u64 {
        self.acks.lock().unwrap().last().map_or(0, |(l, _)| *l)
    }
}

struct SourceIds {
    project_id: String,
    credential_ref: String,
    ca_fingerprint: String,
    sibling_exchange: ExchangeId,
    target_exchange: ExchangeId,
    target_body: BodyId,
    target_rev: RevisionId,
    filler_bodies: Vec<(i64, u64, usize)>,
    sibling_bodies: Vec<(i64, Vec<u8>)>,
}

fn request(method: &str, authority: &str, path: &str, at: i64) -> NewRequest {
    NewRequest {
        connection_id: None,
        stream_id: None,
        method: method.into(),
        authority: authority.into(),
        path: path.into(),
        protocol_version: "HTTP/1.1".into(),
        headers: vec![
            HeaderField::text("Host", authority),
            // Synthetic credential-shaped header: captures may hold secrets,
            // and backups must preserve capture contents.
            HeaderField::text("Authorization", "Bearer m42-synthetic-not-a-secret"),
        ],
        fidelity: HeaderFidelity::ParsedFields,
        started_at_ms: at,
        body: None,
    }
}

fn response(at: i64, body: Option<NewBody>) -> NewResponse {
    NewResponse {
        status_code: 200,
        reason_phrase: Some("OK".into()),
        protocol_version: "HTTP/1.1".into(),
        headers: vec![HeaderField::text("Content-Type", "application/octet-stream")],
        fidelity: HeaderFidelity::ParsedFields,
        recorded_at_ms: at,
        body,
    }
}

fn body(expected: Option<u64>) -> NewBody {
    NewBody {
        capture_layer: BodyCaptureLayer::PostTransferPreContentDecode,
        expected_len: expected,
        chunk_limit: Some(CHUNK_LIMIT),
    }
}

/// Builds the owned synthetic project: ephemeral CA metadata (public half
/// only), ~7.5 MiB of complete filler exchanges, one complete binary sibling
/// and the target exchange whose response body stays streaming.
fn build_source(
    path: &Path,
) -> Result<(Project, SourceIds, zeroize_like::Secret, workbench_core::ConnectionId), String> {
    let e = |e: ProjectError| e.to_string();
    let mut project = Project::create(path).map_err(e)?;
    let info = project.info().clone();

    // Ephemeral CA: the private key stays in this process memory only and is
    // never handed to any credential store. Only public metadata + opaque
    // reference reach SQLite (store_ca_identity refuses private material).
    let (identity, key_der) =
        generate_local_ca(&info.id, 1).map_err(|err| format!("generate CA: {err}"))?;
    project.store_ca_identity(&identity).map_err(e)?;
    let secret = zeroize_like::Secret::from_pkcs8(&key_der);

    let filler_conn = project
        .begin_connection(&NewConnection {
            listener: "127.0.0.1:8080".into(),
            peer: "127.0.0.1:50000".into(),
            negotiated_protocol: "http/1.1".into(),
            started_at_ms: 1_000,
        })
        .map_err(e)?;
    let mut filler_bodies = Vec::new();
    for i in 0..FILLER_EXCHANGES {
        let mut req = request("GET", "filler.test", &format!("/f/{i}"), 1_000 + i as i64);
        req.connection_id = Some(filler_conn);
        let ex = project.begin_exchange(&req).map_err(e)?;
        project
            .finish_message(ex.request_revision_id, &FinishMessage::complete())
            .map_err(e)?;
        let resp = project
            .begin_response(
                ex.exchange_id,
                &response(1_000 + i as i64, Some(body(Some(FILLER_BODY_LEN as u64)))),
            )
            .map_err(e)?;
        let seed = FILLER_SEED_BASE + i;
        let bytes = stream_bytes(seed, 0, FILLER_BODY_LEN);
        let bid = resp.body_id.unwrap();
        for part in bytes.chunks(16 * 1024) {
            project.append_body_bytes(bid, part).map_err(e)?;
        }
        project
            .finish_message(resp.revision_id, &FinishMessage::complete())
            .map_err(e)?;
        project
            .finish_exchange(ex.exchange_id, &FinishExchange::complete(Some(2_000), Some(1)))
            .map_err(e)?;
        filler_bodies.push((bid.as_i64(), seed, FILLER_BODY_LEN));
    }
    project
        .finish_connection(filler_conn, ConnectionState::Closed, Some(3_000))
        .map_err(e)?;

    let live_conn = project
        .begin_connection(&NewConnection {
            listener: "127.0.0.1:8080".into(),
            peer: "127.0.0.1:50001".into(),
            negotiated_protocol: "http/1.1".into(),
            started_at_ms: 4_000,
        })
        .map_err(e)?;

    // Complete sibling with a binary request body.
    let mut sreq = request("POST", "sibling.test", "/done", 4_010);
    sreq.connection_id = Some(live_conn);
    sreq.body = Some(body(Some(SIBLING_REQ.len() as u64)));
    let sib = project.begin_exchange(&sreq).map_err(e)?;
    let sib_req_body = sib.request_body_id.unwrap();
    project.append_body_bytes(sib_req_body, SIBLING_REQ).map_err(e)?;
    project
        .finish_message(sib.request_revision_id, &FinishMessage::complete())
        .map_err(e)?;
    let sresp = project
        .begin_response(sib.exchange_id, &response(4_020, None))
        .map_err(e)?;
    project
        .finish_message(sresp.revision_id, &FinishMessage::complete())
        .map_err(e)?;
    project
        .finish_exchange(sib.exchange_id, &FinishExchange::complete(Some(4_030), Some(20)))
        .map_err(e)?;

    // Target: request complete, response body streamed by the writer thread.
    let mut treq = request("GET", "stream.test", "/live", 5_000);
    treq.connection_id = Some(live_conn);
    let target = project.begin_exchange(&treq).map_err(e)?;
    project
        .finish_message(target.request_revision_id, &FinishMessage::complete())
        .map_err(e)?;
    let tresp = project
        .begin_response(target.exchange_id, &response(5_010, Some(body(None))))
        .map_err(e)?;

    let ids = SourceIds {
        project_id: info.id.as_str().to_string(),
        credential_ref: identity.credential_ref.clone(),
        ca_fingerprint: identity.fingerprint_sha256.clone(),
        sibling_exchange: sib.exchange_id,
        target_exchange: target.exchange_id,
        target_body: tresp.body_id.unwrap(),
        target_rev: tresp.revision_id,
        filler_bodies,
        sibling_bodies: vec![(sib_req_body.as_i64(), SIBLING_REQ.to_vec())],
    };
    Ok((project, ids, secret, live_conn))
}


/// Private-key scan material. Holds the PKCS#8 DER and the raw P-256 scalar
/// in memory only; never written anywhere.
mod zeroize_like {
    pub struct Secret {
        pub pkcs8: Vec<u8>,
        pub scalar: Option<Vec<u8>>,
    }
    impl Secret {
        pub fn from_pkcs8(der: &[u8]) -> Self {
            // ECPrivateKey inside PKCS#8: INTEGER 1 (02 01 01) then OCTET STRING(32) (04 20).
            let scalar = der
                .windows(5)
                .position(|w| w == [0x02, 0x01, 0x01, 0x04, 0x20])
                .and_then(|at| der.get(at + 5..at + 37))
                .map(<[u8]>::to_vec);
            Self {
                pkcs8: der.to_vec(),
                scalar,
            }
        }
    }
    impl Drop for Secret {
        fn drop(&mut self) {
            self.pkcs8.iter_mut().for_each(|b| *b = 0);
            if let Some(s) = self.scalar.as_mut() {
                s.iter_mut().for_each(|b| *b = 0);
            }
        }
    }
}

fn contains(hay: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty() && hay.windows(needle.len()).any(|w| w == needle)
}

/// Scans every file in `dir` (recursively) for private-key material.
fn scan_for_key(dir: &Path, secret: &zeroize_like::Secret) -> (usize, Vec<String>) {
    let mut scanned = 0;
    let mut hits = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        for entry in fs::read_dir(&d).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
                continue;
            }
            let Ok(bytes) = fs::read(&path) else { continue };
            scanned += 1;
            let name = path.display().to_string();
            if contains(&bytes, &secret.pkcs8) {
                hits.push(format!("{name}: pkcs8 DER"));
            }
            if let Some(scalar) = &secret.scalar
                && contains(&bytes, scalar)
            {
                hits.push(format!("{name}: raw EC scalar"));
            }
            if contains(&bytes, b"PRIVATE KEY") {
                hits.push(format!("{name}: PEM private key marker"));
            }
        }
    }
    (scanned, hits)
}

// ---------------------------------------------------------------------------
// Child process: stepwise backup that the parent kills mid-copy.
// ---------------------------------------------------------------------------

fn child_backup(source: &Path, dest: &Path, project_id: &str) -> ! {
    let mut on_step = |step: u32| {
        println!("M42-STEP {step}");
        let _ = io::stdout().flush();
    };
    let result = snapshot(
        source,
        true,
        dest,
        Mode::Stepwise {
            pages: 1,
            sleep_ms: 50,
            max_wall_ms: 120_000,
            abandon_after_steps: None,
        },
        project_id,
        None,
        &mut on_step,
        &mut || {},
    );
    println!("M42-CHILD-RESULT {}", result.is_ok());
    std::process::exit(0);
}

// ---------------------------------------------------------------------------
// Scenarios
// ---------------------------------------------------------------------------

struct Ctx {
    work: PathBuf,
    checks: Checks,
    results: Vec<(String, J)>,
    oracle_artifacts: Vec<J>,
}

impl Ctx {
    fn record(&mut self, key: &str, value: J) {
        self.results.push((key.to_string(), value));
    }
}

fn snapshot_json(r: &SnapshotReport) -> J {
    o(vec![
        ("dest", p(&r.dest)),
        ("steps", n(r.steps)),
        ("restarts", n(r.restarts)),
        ("busy_or_locked", n(r.busy_or_locked)),
        ("pages", n(r.pages)),
        ("elapsed_ms", J::F(r.elapsed_ms)),
        (
            "header_bytes_18_19",
            J::A(vec![n(r.header_write_read.0), n(r.header_write_read.1)]),
        ),
        ("integrity_check", s(r.validation.integrity.clone())),
        ("foreign_key_violations", n(r.validation.foreign_keys_violations)),
        ("user_version", n(r.validation.user_version)),
        ("exchange_count", n(r.validation.exchange_count)),
        (
            "target_committed_len",
            r.validation.target_committed_len.map_or(J::Null, n),
        ),
        (
            "target_completeness",
            r.validation
                .target_completeness
                .clone()
                .map_or(J::Null, s),
        ),
        ("temp_user_private", r.user_private.map_or(J::Null, J::B)),
    ])
}

fn bodies_manifest(ids: &SourceIds) -> J {
    let mut items: Vec<J> = ids
        .filler_bodies
        .iter()
        .map(|(id, seed, len)| {
            o(vec![
                ("id", n(*id)),
                ("seed", n(*seed)),
                ("len", n(*len as u64)),
                ("completeness", s("complete")),
            ])
        })
        .collect();
    for (id, bytes) in &ids.sibling_bodies {
        items.push(o(vec![
            ("id", n(*id)),
            ("hex", s(hex(bytes))),
            ("completeness", s("complete")),
        ]));
    }
    J::A(items)
}

/// Checks a published snapshot against the writer's acknowledgements.
fn check_snapshot_boundary(
    ctx: &mut Ctx,
    label: &str,
    r: &SnapshotReport,
    writer: &WriterShared,
) -> Option<u64> {
    let len = r.validation.target_committed_len? as u64;
    let floor = writer.last_ack_before(r.started);
    ctx.checks.check(
        &format!("{label}: snapshot length is an acknowledged commit boundary"),
        len == 0 || writer.acked(len),
        format!("committed_len={len}"),
    );
    ctx.checks.check(
        &format!("{label}: snapshot not older than last ack before backup start"),
        len >= floor,
        format!("committed_len={len} >= floor={floor}"),
    );
    ctx.checks.check(
        &format!("{label}: in-progress body captured as in_progress"),
        r.validation.target_completeness.as_deref() == Some("in_progress"),
        format!("{:?}", r.validation.target_completeness),
    );
    Some(len)
}

fn run(args: &[String]) -> i32 {
    let mut evidence: Option<PathBuf> = None;
    let mut keep = false;
    let mut python = "python".to_string();
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--json" => {
                evidence = Some(PathBuf::from(&args[i + 1]));
                i += 1;
            }
            "--keep" => keep = true,
            "--python" => {
                python = args[i + 1].clone();
                i += 1;
            }
            other => {
                eprintln!("unknown argument {other}");
                return 2;
            }
        }
        i += 1;
    }

    let work = std::env::temp_dir().join(format!("m42-live-backup-{}", std::process::id()));
    let _ = fs::remove_dir_all(&work);
    fs::create_dir_all(work.join("src")).unwrap();
    fs::create_dir_all(work.join("backups")).unwrap();
    fs::create_dir_all(work.join("restored")).unwrap();
    fs::create_dir_all(work.join("collide")).unwrap();
    let mut ctx = Ctx {
        work: work.clone(),
        checks: Checks::default(),
        results: Vec::new(),
        oracle_artifacts: Vec::new(),
    };
    println!("work dir: {}", work.display());

    // ---------------- Source + live writer ----------------
    let src = work.join("src").join("live.wbproj");
    let t0 = Instant::now();
    let (mut project, ids, secret, live_conn) = match build_source(&src) {
        Ok(v) => v,
        Err(err) => {
            eprintln!("could not build source project: {err}");
            return 1;
        }
    };
    ctx.record(
        "source",
        o(vec![
            ("path", p(&src)),
            ("project_id", s(ids.project_id.clone())),
            ("build_ms", J::F(t0.elapsed().as_secs_f64() * 1000.0)),
            ("db_bytes_before_stream", n(fs::metadata(&src).map(|m| m.len()).unwrap_or(0))),
            (
                "wal_bytes_before_stream",
                n(fs::metadata(with_suffix(&src, "-wal")).map(|m| m.len()).unwrap_or(0)),
            ),
            ("target_body_id", n(ids.target_body.as_i64())),
            ("filler_exchanges", n(FILLER_EXCHANGES)),
            ("filler_body_len", n(FILLER_BODY_LEN as u64)),
            ("chunk_limit", n(CHUNK_LIMIT as u64)),
        ]),
    );
    ctx.checks.check(
        "second writer on live source is refused (Busy)",
        matches!(Project::open(&src), Err(ProjectError::Busy { .. })),
        "Project::open while writer holds the lock",
    );

    let writer = Arc::new(WriterShared::default());
    let target_body = ids.target_body;
    let w = Arc::clone(&writer);
    let writer_thread = thread::spawn(move || -> Result<(u64, Project), String> {
        let mut offset = 0u64;
        let mut k = 0usize;
        while !w.stop.load(Ordering::Relaxed) {
            let size = COMMIT_SIZES[k % COMMIT_SIZES.len()];
            k += 1;
            let bytes = stream_bytes(TARGET_SEED, offset, size);
            match project.append_body_bytes(target_body, &bytes) {
                Ok(r) => {
                    offset = r.committed_len;
                    w.acks.lock().unwrap().push((offset, Instant::now()));
                }
                Err(err) => {
                    *w.error.lock().unwrap() = Some(err.to_string());
                    return Err(err.to_string());
                }
            }
            thread::sleep(Duration::from_millis(2));
        }
        Ok((offset, project))
    });
    // Let the writer get going.
    while writer.ack_count() < 20 {
        thread::sleep(Duration::from_millis(5));
    }

    let pid = ids.project_id.clone();
    let tb = Some(ids.target_body.as_i64());

    // ---------------- S1: single-step online backup under live writer ----------------
    let b1 = work.join("backups").join("single-step.wbproj");
    let acks_before = writer.ack_count();
    let r1 = snapshot(&src, true, &b1, Mode::SingleStep, &pid, tb, &mut |_| {}, &mut || {});
    let acks_after = writer.ack_count();
    let mut single_len = None;
    match &r1 {
        Ok(r) => {
            ctx.checks
                .check("S1 single-step backup completes under live writer", true, format!("{} ms, {} pages", r.elapsed_ms, r.pages));
            single_len = check_snapshot_boundary(&mut ctx, "S1", r, &writer);
            ctx.record("s1_single_step", snapshot_json(r));
        }
        Err(e) => {
            ctx.checks
                .check("S1 single-step backup completes under live writer", false, e.to_string());
        }
    }
    ctx.checks.check(
        "S1 writer kept committing during backup",
        writer.error.lock().unwrap().is_none(),
        format!("acks {acks_before} -> {acks_after}"),
    );

    // ---------------- S1b: VACUUM INTO comparison ----------------
    {
        // (a) from the product-style read-only reader: expected to fail,
        // because VACUUM INTO writes through the source connection.
        let ro_dest = work.join("backups").join("vacuum-into-ro.wbproj");
        let ro = open_live_reader(&src)
            .and_then(|c| c.execute("VACUUM INTO ?1", [ro_dest.display().to_string()]).map(drop))
            .map_err(|e| e.to_string());
        remove_with_sidecars(&ro_dest);
        // (b) from a read-write connection that never writes or checkpoints.
        let vdest = work.join("backups").join("vacuum-into.wbproj");
        let t = Instant::now();
        let rw = Connection::open_with_flags(
            &src,
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_EXRESCODE,
        )
        .and_then(|c| {
            c.set_db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE, true)?;
            c.execute_batch("PRAGMA busy_timeout = 5000;")?;
            c.execute("VACUUM INTO ?1", [vdest.display().to_string()]).map(drop)
        })
        .map_err(|e| e.to_string());
        let ms = t.elapsed().as_secs_f64() * 1000.0;
        let validated = rw.clone().and_then(|()| validate_file(&vdest, tb));
        let floor = writer.last_ack_before(t);
        ctx.checks.check(
            "S1b VACUUM INTO: refused on read-only reader, valid from read-write connection",
            ro.is_err()
                && validated.as_ref().is_ok_and(|v| {
                    v.integrity == "ok"
                        && v.tables_ok
                        && v.target_committed_len.is_some_and(|l| writer.acked(l as u64) && l as u64 >= floor)
                }),
            format!(
                "read-only: {:?}; read-write: {ms:.1} ms, {:?}",
                ro.as_ref().err(),
                validated.as_ref().map(|v| v.target_committed_len)
            ),
        );
        ctx.record(
            "s1b_vacuum_into",
            o(vec![
                ("read_only_reader", ro.as_ref().map_or_else(|e| s(e.clone()), |()| s("ok"))),
                ("read_write_elapsed_ms", J::F(ms)),
                ("read_write_bytes", n(fs::metadata(&vdest).map(|m| m.len()).unwrap_or(0))),
                (
                    "read_write_target_committed_len",
                    validated.as_ref().ok().and_then(|v| v.target_committed_len).map_or(J::Null, n),
                ),
                ("note", s("comparison only: needs a writable source connection and writes the destination directly (no temp/no-clobber publish); backup API step(-1) is the recommended path")),
            ]),
        );
        remove_with_sidecars(&vdest);
    }

    // ---------------- S2: stepwise backup under live writer (restart behaviour) ----------------
    let b2 = work.join("backups").join("stepwise.wbproj");
    let r2 = snapshot(
        &src,
        true,
        &b2,
        Mode::Stepwise {
            pages: 64,
            sleep_ms: 5,
            max_wall_ms: 15_000,
            abandon_after_steps: None,
        },
        &pid,
        tb,
        &mut |_| {},
        &mut || {},
    );
    match &r2 {
        Ok(r) => {
            ctx.checks.check(
                "S2 stepwise (64 pages, 5 ms sleep) backup under live writer",
                true,
                format!("completed: steps={} restarts={}", r.steps, r.restarts),
            );
            check_snapshot_boundary(&mut ctx, "S2", r, &writer);
            ctx.record("s2_stepwise", snapshot_json(r));
        }
        Err(e) => {
            // Expected finding: a stepwise copy restarts after every source
            // commit from another connection and can livelock.
            ctx.checks.check(
                "S2 stepwise backup does not publish a partial copy",
                !b2.exists() && list_dir(&work.join("backups")).iter().all(|n| !n.contains("m42-tmp")),
                format!("{} ({}); dest absent, temp removed", e, e.kind()),
            );
            ctx.record(
                "s2_stepwise",
                o(vec![("outcome", s(e.kind())), ("detail", s(e.to_string()))]),
            );
        }
    }

    // ---------------- S3: backup process killed mid-copy ----------------
    let b3 = work.join("backups").join("killed.wbproj");
    {
        let exe = std::env::current_exe().unwrap();
        let mut child = Command::new(exe)
            .args(["child-backup"])
            .arg(&src)
            .arg(&b3)
            .arg(&pid)
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdout = child.stdout.take().unwrap();
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        let mut steps_seen = 0;
        let deadline = Instant::now() + Duration::from_secs(60);
        while Instant::now() < deadline {
            line.clear();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                break;
            }
            if let Some(rest) = line.trim().strip_prefix("M42-STEP ") {
                steps_seen = rest.parse().unwrap_or(0);
                if steps_seen >= 5 {
                    break;
                }
            }
        }
        let acks_at_kill = writer.ack_count();
        child.kill().unwrap();
        let status = child.wait().unwrap();
        let backups = list_dir(&work.join("backups"));
        let stale: Vec<String> = backups
            .iter()
            .filter(|n| n.contains(".killed.wbproj.m42-tmp."))
            .cloned()
            .collect();
        let stale_path = stale.first().map(|n| work.join("backups").join(n));
        let stale_len = stale_path
            .as_ref()
            .and_then(|p| fs::metadata(p).ok())
            .map_or(0, |m| m.len());
        ctx.checks.check(
            "S3 killed backup publishes nothing at the destination",
            !b3.exists(),
            format!("child killed after {steps_seen} steps ({status}); dest exists={}", b3.exists()),
        );
        let open_dest = Project::open(&b3);
        ctx.checks.check(
            "S3 destination not openable as a project after kill",
            matches!(open_dest, Err(ProjectError::NotFound { .. })),
            format!("{:?}", open_dest.as_ref().map(|_| ()).map_err(|e| e.to_string())),
        );
        drop(open_dest);
        // What a partial temp looks like if something did try to open it.
        let stale_open = stale_path.as_ref().map(|path| {
            let copy = work.join("collide").join("stale-copy.wbproj");
            let _ = fs::copy(path, &copy);
            let outcome = match Project::open(&copy) {
                Ok(p) => {
                    let _ = p.close();
                    "OPENED (partial copy accepted!)".to_string()
                }
                Err(e) => format!("refused: {e}"),
            };
            remove_with_sidecars(&copy);
            let _ = fs::remove_file(with_suffix(&copy, ".lock"));
            outcome
        });
        thread::sleep(Duration::from_millis(100));
        let acks_after_kill = writer.ack_count();
        ctx.checks.check(
            "S3 live writer unaffected by killed backup reader",
            writer.error.lock().unwrap().is_none() && acks_after_kill > acks_at_kill,
            format!("acks {acks_at_kill} -> {acks_after_kill}"),
        );
        // Retry to the same destination succeeds (the stale temp has a
        // different, pid-qualified name and does not collide).
        let retry = snapshot(&src, true, &b3, Mode::SingleStep, &pid, tb, &mut |_| {}, &mut || {});
        let retry_ok = match &retry {
            Ok(r) => {
                check_snapshot_boundary(&mut ctx, "S3 retry", r, &writer);
                true
            }
            Err(_) => false,
        };
        ctx.checks.check(
            "S3 retry after killed backup succeeds at the same destination",
            retry_ok,
            retry.as_ref().map_or_else(|e| e.to_string(), |r| format!("{} ms", r.elapsed_ms)),
        );
        ctx.record(
            "s3_killed_backup",
            o(vec![
                ("steps_before_kill", n(steps_seen)),
                ("exit_status", s(status.to_string())),
                ("stale_temp_files", J::A(stale.iter().cloned().map(s).collect())),
                ("stale_temp_bytes", n(stale_len)),
                ("stale_temp_open_outcome", stale_open.map_or(J::Null, s)),
                ("retry", retry.as_ref().map_or_else(|e| s(e.to_string()), snapshot_json)),
            ]),
        );
        // Cleanup policy candidate: remove our own stale temps by pattern.
        for name in &stale {
            remove_with_sidecars(&work.join("backups").join(name));
        }
    }

    // ---------------- S4: in-process abandoned backup ----------------
    {
        let b4 = work.join("backups").join("abandoned.wbproj");
        let r4 = snapshot(
            &src,
            true,
            &b4,
            Mode::Stepwise {
                pages: 8,
                sleep_ms: 1,
                max_wall_ms: 30_000,
                abandon_after_steps: Some(3),
            },
            &pid,
            tb,
            &mut |_| {},
            &mut || {},
        );
        let leftovers: Vec<String> = list_dir(&work.join("backups"))
            .into_iter()
            .filter(|n| n.contains(".abandoned.wbproj"))
            .collect();
        ctx.checks.check(
            "S4 abandoned backup leaves neither destination nor temp",
            matches!(r4, Err(SnapshotError::Abandoned(_))) && !b4.exists() && leftovers.is_empty(),
            format!("{:?}; leftovers={leftovers:?}", r4.as_ref().err().map(|e| e.to_string())),
        );
        let retry = snapshot(&src, true, &b4, Mode::SingleStep, &pid, tb, &mut |_| {}, &mut || {});
        ctx.checks.check(
            "S4 retry after abandon succeeds",
            retry.is_ok(),
            retry.as_ref().map_or_else(|e| e.to_string(), |r| format!("{} ms", r.elapsed_ms)),
        );
        if retry.is_ok() {
            remove_with_sidecars(&b4);
        }
    }

    // ---------------- S5: destination collisions ----------------
    {
        let collide = work.join("collide");
        // a) existing valid project at destination
        let other = collide.join("existing.wbproj");
        {
            let mut op = Project::create(&other).unwrap();
            let ex = op.begin_exchange(&request("GET", "other.test", "/keep", 1)).unwrap();
            op.finish_message(ex.request_revision_id, &FinishMessage::complete()).unwrap();
            op.finish_exchange(ex.exchange_id, &FinishExchange::complete(Some(2), Some(1)))
                .unwrap();
            op.close().unwrap();
        }
        let before = file_set_hashes(&other);
        let ra = snapshot(&src, true, &other, Mode::SingleStep, &pid, tb, &mut |_| {}, &mut || {});
        let after = file_set_hashes(&other);
        let reopened = Project::open(&other).map(|p| {
            let c = p.exchange_count().unwrap_or(0);
            let _ = p.close();
            c
        });
        ctx.checks.check(
            "S5a existing project destination refused and byte-identical",
            matches!(ra, Err(SnapshotError::Collision(_))) && before == after,
            format!("{:?}; reopen exchange_count={:?}", ra.as_ref().err().map(|e| e.to_string()), reopened.as_ref().map_err(|e| e.to_string())),
        );
        // b) existing foreign file
        let foreign = collide.join("notes.txt");
        fs::write(&foreign, b"user file that must survive").unwrap();
        let fb = file_set_hashes(&foreign);
        let rb = snapshot(&src, true, &foreign, Mode::SingleStep, &pid, tb, &mut |_| {}, &mut || {});
        ctx.checks.check(
            "S5b foreign file destination refused and unchanged",
            matches!(rb, Err(SnapshotError::Collision(_))) && fb == file_set_hashes(&foreign),
            format!("{:?}", rb.as_ref().err().map(|e| e.to_string())),
        );
        // c) stale -wal from another project at a fresh destination name
        let stale_dest = collide.join("stale-wal.wbproj");
        let foreign_wal = make_foreign_wal(&collide);
        fs::copy(&foreign_wal, with_suffix(&stale_dest, "-wal")).unwrap();
        let wal_before = file_set_hashes(&stale_dest);
        let rc = snapshot(&src, true, &stale_dest, Mode::SingleStep, &pid, tb, &mut |_| {}, &mut || {});
        ctx.checks.check(
            "S5c stale -wal at destination refused and left untouched",
            matches!(rc, Err(SnapshotError::Collision(_)))
                && !stale_dest.exists()
                && wal_before == file_set_hashes(&stale_dest),
            format!("{:?}", rc.as_ref().err().map(|e| e.to_string())),
        );
        // c2) hazard demonstration: what a naive publish next to that -wal does.
        let hazard = naive_publish_hazard(&collide, &b1, &foreign_wal, &pid);
        ctx.record("s5c_naive_publish_next_to_stale_wal", s(hazard.clone()));
        ctx.checks.check(
            "S5c2 hazard recorded: naive publish beside a foreign -wal",
            true,
            hazard,
        );
        // d) destination appears between preflight and publish
        let racy = collide.join("racy.wbproj");
        let racer = racy.clone();
        let rd = snapshot(&src, true, &racy, Mode::SingleStep, &pid, tb, &mut |_| {}, &mut || {
            fs::write(&racer, b"racing writer got here first").unwrap();
        });
        let racy_bytes = fs::read(&racy).unwrap_or_default();
        let leftovers: Vec<String> = list_dir(&collide)
            .into_iter()
            .filter(|n| n.contains("racy.wbproj.m42-tmp"))
            .collect();
        ctx.checks.check(
            "S5d publish race refused by no-clobber link, racer preserved, temp removed",
            matches!(rd, Err(SnapshotError::Collision(_)))
                && racy_bytes == b"racing writer got here first"
                && leftovers.is_empty(),
            format!("{:?}", rd.as_ref().err().map(|e| e.to_string())),
        );
        // e) restoring onto the live source path itself
        let re = snapshot(&b1, false, &src, Mode::SingleStep, &pid, tb, &mut |_| {}, &mut || {});
        ctx.checks.check(
            "S5e restore onto the live source path refused",
            matches!(re, Err(SnapshotError::Collision(_))),
            format!("{:?}", re.as_ref().err().map(|e| e.to_string())),
        );
        // f) missing destination folder
        let rf = snapshot(&src, true, &collide.join("missing").join("x.wbproj"), Mode::SingleStep, &pid, tb, &mut |_| {}, &mut || {});
        ctx.checks.check(
            "S5f missing destination folder refused",
            matches!(rf, Err(SnapshotError::Io(_))),
            format!("{:?}", rf.as_ref().err().map(|e| e.to_string())),
        );
        // Retry to a fresh name after collisions.
        let fresh = collide.join("fresh-after-collision.wbproj");
        let rg = snapshot(&src, true, &fresh, Mode::SingleStep, &pid, tb, &mut |_| {}, &mut || {});
        ctx.checks.check(
            "S5g retry to a fresh destination after collisions succeeds",
            rg.is_ok(),
            rg.as_ref().map_or_else(|e| e.to_string(), |r| format!("{} ms", r.elapsed_ms)),
        );
        ctx.record(
            "s5_collisions",
            o(vec![
                ("existing_project_hashes", hashes_json(&before)),
                ("foreign_file_hashes", hashes_json(&fb)),
                ("stale_wal_hashes", hashes_json(&wal_before)),
            ]),
        );
    }

    // ---------------- Stop writer, finish target, close source ----------------
    writer.stop.store(true, Ordering::Relaxed);
    let (final_len, mut project) = match writer_thread.join().unwrap() {
        Ok(v) => v,
        Err(err) => {
            eprintln!("writer failed: {err}");
            return 1;
        }
    };
    let rev = ids.target_rev;
    project.finish_message(rev, &FinishMessage::complete()).unwrap();
    project
        .finish_exchange(
            ids.target_exchange,
            &FinishExchange::complete(Some(9_000), Some(4_000)),
        )
        .unwrap();
    project
        .finish_connection(live_conn, ConnectionState::Closed, Some(9_001))
        .unwrap();
    project.close().unwrap();
    let total_acks = writer.ack_count();
    ctx.record(
        "writer",
        o(vec![
            ("commits", n(total_acks as u64)),
            ("final_committed_len", n(final_len)),
            ("final_prefix_sha256", s(sha256_hex(&stream_bytes(TARGET_SEED, 0, final_len as usize)))),
        ]),
    );

    // Source preserved: reopens cleanly, nothing marked interrupted, full body intact.
    {
        let p = Project::open(&src).unwrap();
        let report = p.recovery_report();
        let meta = p.read_body_meta(target_body).unwrap();
        let bytes = p.read_body_range(target_body, 0, final_len as usize + 10).unwrap();
        ctx.checks.check(
            "source preserved: reopens with no recovery and complete full-length body",
            report == RecoveryReport::default()
                && meta.completeness == BodyCompleteness::Complete
                && meta.committed_len == final_len
                && bytes.bytes == stream_bytes(TARGET_SEED, 0, final_len as usize),
            format!("{report:?}, committed_len={}, latest_ack={}", meta.committed_len, writer.latest()),
        );
        p.close().unwrap();
        ctx.oracle_artifacts.push(o(vec![
            ("label", s("source-final")),
            ("path", p_(&src)),
            ("target_body_id", n(ids.target_body.as_i64())),
            ("target_len", n(final_len)),
            ("target_completeness", s("complete")),
            ("target_terminal_reason", J::Null),
        ]));
    }

    // ---------------- S6: restore published backup to a fresh destination ----------------
    if let (Ok(r1), Some(l1)) = (&r1, single_len) {
        ctx.oracle_artifacts.push(o(vec![
            ("label", s("published-backup-single-step")),
            ("path", p_(&r1.dest)),
            ("target_body_id", n(ids.target_body.as_i64())),
            ("target_len", n(l1)),
            ("target_completeness", s("in_progress")),
            ("target_terminal_reason", J::Null),
        ]));
        let backup_hashes_before = file_set_hashes(&r1.dest);
        let restored = work.join("restored").join("restored.wbproj");
        let rr = snapshot(&r1.dest, false, &restored, Mode::SingleStep, &pid, tb, &mut |_| {}, &mut || {});
        ctx.checks.check(
            "S6 restore copy to fresh destination validates and publishes",
            rr.is_ok(),
            rr.as_ref().map_or_else(|e| e.to_string(), |r| format!("{} ms", r.elapsed_ms)),
        );
        ctx.checks.check(
            "S6 published backup unchanged by restore",
            backup_hashes_before == file_set_hashes(&r1.dest),
            format!("{:?}", hashes_json(&backup_hashes_before).render().len()),
        );
        match Project::open(&restored) {
            Ok(mut rp) => {
                let report = rp.recovery_report();
                let meta = rp.read_body_meta(target_body).unwrap();
                let prefix = rp.read_body_range(target_body, 0, l1 as usize + 4096).unwrap();
                let beyond = rp.read_body_range(target_body, l1, 100).unwrap();
                let detail = rp
                    .read_exchange(ids.target_exchange)
                    .unwrap();
                let sib = rp
                    .read_exchange(ids.sibling_exchange)
                    .unwrap();
                ctx.checks.check(
                    "S6 first open of restored project marks in-progress records interrupted",
                    report
                        == RecoveryReport {
                            connections_interrupted: 1,
                            exchanges_interrupted: 1,
                            revisions_interrupted: 1,
                            bodies_interrupted: 1,
                        },
                    format!("{report:?}"),
                );
                ctx.checks.check(
                    "S6 restored body keeps exact committed prefix",
                    meta.committed_len == l1
                        && meta.completeness == BodyCompleteness::Interrupted
                        && meta.terminal_reason.as_deref() == Some(RECOVERY_INTERRUPTED_REASON)
                        && prefix.bytes == stream_bytes(TARGET_SEED, 0, l1 as usize)
                        && beyond.bytes.is_empty(),
                    format!(
                        "len={} completeness={:?} sha256={}",
                        meta.committed_len,
                        meta.completeness,
                        sha256_hex(&prefix.bytes)
                    ),
                );
                ctx.checks.check(
                    "S6 restored exchange/request/sibling states",
                    detail.summary.state == ExchangeState::Interrupted
                        && detail.request.state == MessageState::Complete
                        && detail.response.as_ref().map(|r| r.state) == Some(MessageState::Interrupted)
                        && sib.summary.state == ExchangeState::Complete,
                    format!(
                        "target={:?} req={:?} resp={:?} sibling={:?}",
                        detail.summary.state,
                        detail.request.state,
                        detail.response.as_ref().map(|r| r.state),
                        sib.summary.state
                    ),
                );
                // Identity and credential boundary on the restored copy.
                let ca = rp.read_ca_identity().unwrap();
                let restored_id = rp.info().id.as_str().to_string();
                ctx.checks.check(
                    "S6 restored project keeps source project ID and credential reference",
                    restored_id == ids.project_id
                        && ca.as_ref().map(|c| c.credential_ref.as_str()) == Some(ids.credential_ref.as_str())
                        && ca.as_ref().map(|c| c.fingerprint_sha256.as_str()) == Some(ids.ca_fingerprint.as_str()),
                    format!("id={restored_id} (same as source: duplicate identity on disk)"),
                );
                let empty_store = MemoryCredentialStore::with_backend_name("m42 empty restore-machine store");
                let status = evaluate_trust_status(ca.as_ref(), &empty_store);
                ctx.checks.check(
                    "S6 restored project on a machine without the key reports MissingPrivateKey",
                    matches!(status, TrustStatus::MissingPrivateKey { .. }),
                    format!("{}", status.badge_label()),
                );
                // Fresh capture after restore.
                let before_count = rp.exchange_count().unwrap();
                let ex = rp
                    .begin_exchange(&request("GET", "after-restore.test", "/fresh", 10_000))
                    .unwrap();
                rp.finish_message(ex.request_revision_id, &FinishMessage::complete()).unwrap();
                rp.finish_exchange(ex.exchange_id, &FinishExchange::complete(Some(10_001), Some(1)))
                    .unwrap();
                let list = rp.list_exchanges(ListOrder::Descending, Some(1), None).unwrap();
                ctx.checks.check(
                    "S6 fresh exchange records after restore with next sequence",
                    rp.exchange_count().unwrap() == before_count + 1
                        && list.first().map(|e| e.id) == Some(ex.exchange_id)
                        && ex.seq as usize == before_count + 1,
                    format!("seq={} count={}", ex.seq, before_count + 1),
                );
                rp.close().unwrap();
                ctx.oracle_artifacts.push(o(vec![
                    ("label", s("restored-after-recovery")),
                    ("path", p_(&restored)),
                    ("target_body_id", n(ids.target_body.as_i64())),
                    ("target_len", n(l1)),
                    ("target_completeness", s("interrupted")),
                    ("target_terminal_reason", s(RECOVERY_INTERRUPTED_REASON)),
                ]));
            }
            Err(e) => {
                ctx.checks.check("S6 restored project opens", false, e.to_string());
            }
        }
        // Restore onto an existing restored project is refused and preserves it.
        let restored_hashes = file_set_hashes(&restored);
        let again = snapshot(&r1.dest, false, &restored, Mode::SingleStep, &pid, tb, &mut |_| {}, &mut || {});
        ctx.checks.check(
            "S6 second restore onto the same destination refused, existing restore unchanged",
            matches!(again, Err(SnapshotError::Collision(_))) && restored_hashes == file_set_hashes(&restored),
            format!("{:?}", again.as_ref().err().map(|e| e.to_string())),
        );
    }

    // ---------------- S7: credential/private-key boundary scan ----------------
    {
        let (scanned, hits) = scan_for_key(&work, &secret);
        ctx.checks.check(
            "S7 no private-key material in any project, backup, temp or restored file",
            hits.is_empty() && secret.scalar.is_some(),
            format!("scanned {scanned} files; hits={hits:?}; scalar_extracted={}", secret.scalar.is_some()),
        );
        ctx.record(
            "s7_credential_boundary",
            o(vec![
                ("files_scanned", n(scanned as u64)),
                ("hits", J::A(hits.into_iter().map(s).collect())),
                ("credential_ref", s(ids.credential_ref.clone())),
                ("ca_fingerprint_sha256", s(ids.ca_fingerprint.clone())),
                ("os_credential_store_touched", J::B(false)),
            ]),
        );
    }
    drop(secret);

    // ---------------- Independent oracle ----------------
    let manifest = o(vec![
        ("target_seed", n(TARGET_SEED)),
        ("project_id", s(ids.project_id.clone())),
        ("credential_ref", s(ids.credential_ref.clone())),
        ("ca_fingerprint_sha256", s(ids.ca_fingerprint.clone())),
        ("bodies", bodies_manifest(&ids)),
        ("artifacts", J::A(std::mem::take(&mut ctx.oracle_artifacts))),
    ]);
    let manifest_path = work.join("oracle-manifest.json");
    fs::write(&manifest_path, manifest.render()).unwrap();
    let oracle_script = Path::new(env!("CARGO_MANIFEST_DIR")).join("oracle.py");
    let oracle_out = work.join("oracle-result.json");
    let status = Command::new(&python)
        .arg("-I")
        .arg(&oracle_script)
        .arg(&manifest_path)
        .arg(&oracle_out)
        .status();
    let oracle_json = fs::read_to_string(&oracle_out).unwrap_or_default();
    ctx.checks.check(
        "independent Python oracle accepts every artifact",
        status.as_ref().is_ok_and(|s| s.success()),
        format!("{status:?}"),
    );

    // ---------------- Report ----------------
    let report = o(vec![
        ("fixture", s("m42-backup-a8b67ed-opus-01")),
        ("base", s("main@a8b67ed")),
        (
            "platform",
            o(vec![
                ("os", s(std::env::consts::OS)),
                ("arch", s(std::env::consts::ARCH)),
                ("sqlite_rust_bundled", s(rusqlite::version())),
                ("project_format_version", n(PROJECT_FORMAT_VERSION)),
            ]),
        ),
        ("results", J::O(std::mem::take(&mut ctx.results))),
        ("checks", ctx.checks.json()),
        ("failed", n(ctx.checks.failed() as u64)),
        ("oracle_raw", s(oracle_json)),
    ]);
    if let Some(path) = &evidence {
        fs::write(path, report.render()).unwrap();
        println!("wrote {}", path.display());
    }
    println!(
        "\n{} checks, {} failed",
        ctx.checks.items.len(),
        ctx.checks.failed()
    );
    if !keep {
        let _ = fs::remove_dir_all(&ctx.work);
    } else {
        println!("kept {}", ctx.work.display());
    }
    i32::from(ctx.checks.failed() != 0)
}

fn p_(path: &Path) -> J {
    p(path)
}

/// Produces a `-wal` file holding committed frames of a different project.
fn make_foreign_wal(dir: &Path) -> PathBuf {
    let other = dir.join("foreign-source.wbproj");
    let mut op = Project::create(&other).unwrap();
    let ex = op
        .begin_exchange(&request("DELETE", "foreign.test", "/from-another-project", 7))
        .unwrap();
    op.finish_message(ex.request_revision_id, &FinishMessage::complete()).unwrap();
    op.finish_exchange(ex.exchange_id, &FinishExchange::complete(Some(8), Some(1)))
        .unwrap();
    // Copy the WAL while the writer still holds it (frames not yet checkpointed).
    let out = dir.join("foreign.wal.bin");
    fs::copy(with_suffix(&other, "-wal"), &out).unwrap();
    op.close().unwrap();
    out
}

/// Publishes a valid backup next to a stale foreign `-wal` WITHOUT the
/// sidecar check, then reports what `Project::open` sees.
fn naive_publish_hazard(dir: &Path, backup: &Path, foreign_wal: &Path, expected_id: &str) -> String {
    let dest = dir.join("naive.wbproj");
    if fs::copy(backup, &dest).is_err() {
        return "backup unavailable".into();
    }
    fs::copy(foreign_wal, with_suffix(&dest, "-wal")).unwrap();
    let wal_len = fs::metadata(with_suffix(&dest, "-wal")).map_or(0, |m| m.len());
    let out = match Project::open(&dest) {
        Ok(p) => {
            let id = p.info().id.as_str().to_string();
            let count = p.exchange_count().map_or(-1, |c| c as i64);
            let _ = p.close();
            format!(
                "Project::open succeeded; project_id {} source ({id}); exchange_count={count}; foreign wal {wal_len} bytes",
                if id == expected_id { "MATCHES" } else { "DIFFERS FROM" }
            )
        }
        Err(e) => format!("Project::open refused: {e}; foreign wal {wal_len} bytes"),
    };
    remove_with_sidecars(&dest);
    let _ = fs::remove_file(with_suffix(&dest, ".lock"));
    out
}

#[cfg(feature = "product-api")]
mod product;

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(feature = "product-api")]
    match args.first().map(String::as_str) {
        Some("product") => std::process::exit(product::run_product(&args[1..])),
        Some("product-child-backup") => {
            product::child_backup_loop(Path::new(&args[1]), Path::new(&args[2]))
        }
        Some("product-child-restore") => {
            product::child_restore_loop(Path::new(&args[1]), Path::new(&args[2]))
        }
        _ => {}
    }
    if args.first().map(String::as_str) == Some("child-backup") {
        child_backup(Path::new(&args[1]), Path::new(&args[2]), &args[3]);
    }
    let code = run(&args);
    std::process::exit(code);
}
