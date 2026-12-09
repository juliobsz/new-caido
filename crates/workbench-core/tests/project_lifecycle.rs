//! M1.1 acceptance: create, close and reopen a schema v1 project through the
//! same core APIs the desktop uses; cross-process writer exclusion with OS
//! release on exit; and refusal of newer or unrecognized files before any
//! write, with the main file and sidecars preserved byte-for-byte.
//!
//! Cross-process cases re-run this test binary as a helper process selected by
//! environment variables (see `helper_process`).

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};
use std::{env, fs, process};

use rusqlite::Connection;
use workbench_core::project::{LOCK_SUFFIX, PROJECT_APPLICATION_ID, PROJECT_FORMAT_VERSION};
use workbench_core::{Project, ProjectError, ProjectState, WorkbenchCore};

const HELPER_MODE: &str = "WORKBENCH_M11_HELPER_MODE";
const HELPER_PATH: &str = "WORKBENCH_M11_HELPER_PATH";
const READY: &str = "M11-HELPER-READY";
const HELPER_TIMEOUT: Duration = Duration::from_secs(60);

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = env::temp_dir().join(format!(
            "wb-m11-{tag}-{}-{}",
            process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Every file in `dir` with its exact bytes.
fn snapshot(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    fs::read_dir(dir)
        .unwrap()
        .map(|entry| {
            let entry = entry.unwrap();
            (
                entry.file_name().to_string_lossy().into_owned(),
                fs::read(entry.path()).unwrap(),
            )
        })
        .collect()
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn header_u32(path: &Path, offset: usize) -> u32 {
    let bytes = fs::read(path).unwrap();
    u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn assert_unsupported(result: Result<Project, ProjectError>, expected_found: u32) {
    match result {
        Err(ProjectError::UnsupportedVersion {
            found, supported, ..
        }) => {
            assert_eq!(found, expected_found);
            assert_eq!(supported, PROJECT_FORMAT_VERSION);
        }
        other => panic!("expected UnsupportedVersion, got {other:?}"),
    }
}

fn assert_not_a_project(result: Result<Project, ProjectError>) {
    assert!(
        matches!(result, Err(ProjectError::NotAProject { .. })),
        "expected NotAProject, got {result:?}"
    );
}

// --- helper process -------------------------------------------------------

/// Runs only when spawned by another test with `HELPER_MODE` set.
#[test]
fn helper_process() {
    let Ok(mode) = env::var(HELPER_MODE) else {
        return;
    };
    let path = PathBuf::from(env::var(HELPER_PATH).unwrap());
    match mode.as_str() {
        // Hold the project until told to close cleanly or the parent kills us.
        "hold" => {
            let project = Project::open(&path).expect("helper failed to open the project");
            println!(
                "
{READY} {}",
                project.info().id
            );
            std::io::stdout().flush().unwrap();
            let mut line = String::new();
            std::io::stdin().read_line(&mut line).unwrap();
            project.close().unwrap();
        }
        // Commit a newer format into the WAL after a v1 checkpoint, then exit
        // without destructors so the WAL is never checkpointed.
        "wal-v2" => {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(
                "PRAGMA wal_autocheckpoint = 0;
                 BEGIN;
                 PRAGMA user_version = 2;
                 CREATE TABLE future_sentinel (value TEXT NOT NULL);
                 INSERT INTO future_sentinel VALUES ('committed-in-wal');
                 COMMIT;",
            )
            .unwrap();
            println!(
                "
{READY}"
            );
            std::io::stdout().flush().unwrap();
            process::exit(0);
        }
        other => panic!("unknown helper mode {other}"),
    }
}

struct Helper {
    child: Child,
    stdin: Option<ChildStdin>,
    ready_line: String,
}

fn spawn_helper(mode: &str, path: &Path) -> Helper {
    let mut child = Command::new(env::current_exe().unwrap())
        .args([
            "helper_process",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env(HELPER_MODE, mode)
        .env(HELPER_PATH, path)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit())
        .spawn()
        .unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for line in BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            // libtest may print `test helper_process ... ` on the same line.
            if let Some(at) = line.find(READY) {
                let _ = tx.send(line[at..].to_string());
            }
        }
    });
    let ready_line = rx
        .recv_timeout(HELPER_TIMEOUT)
        .expect("helper process did not report ready");
    Helper {
        stdin: child.stdin.take(),
        child,
        ready_line,
    }
}

impl Helper {
    fn close_cleanly(mut self) {
        let mut stdin = self.stdin.take().unwrap();
        writeln!(stdin, "close").unwrap();
        drop(stdin);
        assert!(self.child.wait().unwrap().success());
    }

    fn kill(mut self) {
        self.child.kill().unwrap();
        let _ = self.child.wait();
    }

    fn wait(mut self) {
        assert!(self.child.wait().unwrap().success());
    }
}

/// The OS may take a moment to release a terminated process's locks.
fn open_with_retry(path: &Path) -> Project {
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        match Project::open(path) {
            Ok(project) => return project,
            Err(ProjectError::Busy { .. }) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(err) => panic!("reopen after holder exit failed: {err}"),
        }
    }
}

// --- create, close and reopen --------------------------------------------

#[test]
fn create_close_and_reopen_keep_identity() {
    let dir = TempDir::new("identity");
    let path = dir.join("first.wbproj");

    let created = Project::create(&path).unwrap();
    let info = created.info().clone();
    assert_eq!(info.format_version, PROJECT_FORMAT_VERSION);
    assert_eq!(info.id.as_str().len(), 32);
    assert!(info.created_at_ms > 0);
    created.close().unwrap();

    assert_eq!(header_u32(&path, 60), PROJECT_FORMAT_VERSION);
    assert_eq!(header_u32(&path, 68), PROJECT_APPLICATION_ID);
    assert!(
        !with_suffix(&path, "-wal").exists(),
        "close should checkpoint and remove the WAL"
    );

    for _ in 0..2 {
        let reopened = Project::open(&path).unwrap();
        assert_eq!(reopened.info().id, info.id);
        assert_eq!(reopened.info().created_at_ms, info.created_at_ms);
        assert_eq!(reopened.info().format_version, PROJECT_FORMAT_VERSION);
        reopened.close().unwrap();
    }

    let other = Project::create(dir.join("second.wbproj")).unwrap();
    assert_ne!(
        other.info().id,
        info.id,
        "each project gets its own identity"
    );
}

#[test]
fn workbench_core_creates_closes_and_reopens() {
    let dir = TempDir::new("core");
    let path = dir.join("core.wbproj");
    let mut core = WorkbenchCore::new();

    let created = core.create_project(&path).unwrap();
    let snap = core.snapshot();
    assert_eq!(snap.project, ProjectState::Open(created.clone()));
    assert!(snap.status_line.contains("Created project core.wbproj"));

    let closed = core.close_project().unwrap().unwrap();
    assert_eq!(closed.id, created.id);
    assert_eq!(core.snapshot().project, ProjectState::Closed);
    assert!(core.close_project().unwrap().is_none());

    let reopened = core.open_project(&path).unwrap();
    assert_eq!(reopened.id, created.id);
    assert_eq!(reopened.created_at_ms, created.created_at_ms);
    assert!(core.snapshot().status_line.contains("Opened project"));

    // Opening the same project again switches: close first, then reopen.
    let again = core.open_project(&path).unwrap();
    assert_eq!(again.id, created.id);

    let err = core.create_project(&path).unwrap_err();
    assert!(matches!(err, ProjectError::AlreadyExists { .. }));
    assert_eq!(core.snapshot().project, ProjectState::Closed);
    assert!(core.snapshot().status_line.contains("already exists"));
}

#[cfg(unix)]
#[test]
fn project_files_are_user_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = TempDir::new("perms");
    let path = dir.join("private.wbproj");
    let project = Project::create(&path).unwrap();
    for suffix in ["", "-wal", "-shm", LOCK_SUFFIX] {
        let file = with_suffix(&path, suffix);
        let mode = fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "{} has mode {mode:o}", file.display());
    }
    project.close().unwrap();
}

// --- existing paths are never replaced --------------------------------------

#[test]
fn create_refuses_existing_paths_and_leftover_sidecars() {
    let dir = TempDir::new("exists");
    let path = dir.join("taken.wbproj");
    fs::write(&path, b"not a project, keep me").unwrap();
    let before = snapshot(&dir.0);
    assert!(matches!(
        Project::create(&path),
        Err(ProjectError::AlreadyExists { .. })
    ));
    assert_eq!(snapshot(&dir.0), before);

    let fresh = dir.join("fresh.wbproj");
    fs::write(with_suffix(&fresh, "-wal"), b"stale wal").unwrap();
    let before = snapshot(&dir.0);
    assert!(matches!(
        Project::create(&fresh),
        Err(ProjectError::AlreadyExists { .. })
    ));
    assert_eq!(snapshot(&dir.0), before);

    assert!(matches!(
        Project::create(dir.join("missing-dir").join("p.wbproj")),
        Err(ProjectError::NotFound { .. })
    ));
    assert!(matches!(
        Project::open(dir.join("absent.wbproj")),
        Err(ProjectError::NotFound { .. })
    ));
}

#[test]
fn unrecognized_files_are_refused_unchanged() {
    let dir = TempDir::new("foreign");

    let text = dir.join("notes.txt");
    fs::write(&text, b"plain text that is not SQLite at all, long enough to fill a header....................................")
        .unwrap();
    let empty = dir.join("empty.wbproj");
    fs::write(&empty, b"").unwrap();
    let foreign = dir.join("foreign.db");
    {
        let conn = Connection::open(&foreign).unwrap();
        conn.execute_batch("CREATE TABLE t (x); INSERT INTO t VALUES (1);")
            .unwrap();
    }

    let before = snapshot(&dir.0);
    assert_not_a_project(Project::open(&text));
    assert_not_a_project(Project::open(&empty));
    assert_not_a_project(Project::open(&foreign));
    assert_not_a_project(Project::open(&dir.0));
    assert_eq!(
        snapshot(&dir.0),
        before,
        "no file or sidecar may change or appear"
    );
}

// --- newer formats ------------------------------------------------------------

/// A newer project checkpointed into the main file.
#[test]
fn newer_format_in_main_file_is_refused_unchanged() {
    let dir = TempDir::new("newer-main");
    let path = dir.join("future.wbproj");
    Project::create(&path).unwrap().close().unwrap();
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "PRAGMA user_version = 7;
             CREATE TABLE future_sentinel (value TEXT);
             INSERT INTO future_sentinel VALUES ('v7');",
        )
        .unwrap();
    }
    assert_eq!(header_u32(&path, 60), 7);

    let before = snapshot(&dir.0);
    assert_unsupported(Project::open(&path), 7);
    let mut core = WorkbenchCore::new();
    let err = core.open_project(&path).unwrap_err();
    assert!(err.to_string().contains("v7"), "{err}");
    assert!(core.snapshot().status_line.contains("newer workbench"));
    assert_eq!(snapshot(&dir.0), before);
}

/// A newer project in rollback-journal mode. Activating WAL before the
/// version check would rewrite header bytes 18-19 and create `-wal`.
#[test]
fn newer_rollback_journal_project_is_not_switched_to_wal() {
    let dir = TempDir::new("newer-rollback");
    let path = dir.join("rollback.wbproj");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(&format!(
            "PRAGMA journal_mode = DELETE;
             PRAGMA application_id = {PROJECT_APPLICATION_ID};
             PRAGMA user_version = 2;
             CREATE TABLE future_sentinel (value TEXT);"
        ))
        .unwrap();
    }
    let before = snapshot(&dir.0);
    assert_eq!(before.len(), 1);
    assert_unsupported(Project::open(&path), 2);
    assert_eq!(snapshot(&dir.0), before);
}

/// Gemini's M1.1 regression: v2 committed into the WAL after a v1
/// checkpoint by a writer that exited without closing. The main file still
/// says v1. Ordinary read-only SQLite would create or rewrite `-shm`.
#[test]
fn newer_format_committed_only_in_wal_is_refused_with_sidecars_preserved() {
    let source_dir = TempDir::new("wal-source");
    let source = source_dir.join("wal.wbproj");
    Project::create(&source).unwrap().close().unwrap();
    spawn_helper("wal-v2", &source).wait();

    let wal = with_suffix(&source, "-wal");
    let shm = with_suffix(&source, "-shm");
    assert!(
        fs::metadata(&wal).unwrap().len() > 32,
        "WAL holds the v2 commit"
    );
    assert!(shm.exists());
    assert_eq!(
        header_u32(&source, 60),
        PROJECT_FORMAT_VERSION,
        "main file must still say v1 so the test exercises WAL detection"
    );

    let copy = |tag: &str, with_shm: bool| {
        let dir = TempDir::new(tag);
        let path = dir.join("wal.wbproj");
        fs::copy(&source, &path).unwrap();
        fs::copy(&wal, with_suffix(&path, "-wal")).unwrap();
        if with_shm {
            fs::copy(&shm, with_suffix(&path, "-shm")).unwrap();
        }
        (dir, path)
    };

    for with_shm in [false, true] {
        let (dir, path) = copy(if with_shm { "wal-shm" } else { "wal-noshm" }, with_shm);
        let before = snapshot(&dir.0);
        assert_eq!(before.len(), if with_shm { 3 } else { 2 });
        assert_unsupported(Project::open(&path), 2);
        assert_unsupported(Project::open(&path), 2);
        assert_eq!(
            snapshot(&dir.0),
            before,
            "main file, WAL and SHM must be byte-identical and no sidecar may appear (shm={with_shm})"
        );
    }

    // Prove the fixture: SQLite itself sees the WAL-committed v2 state.
    let (_dir, probe) = copy("wal-probe", false);
    let conn = Connection::open(&probe).unwrap();
    let version: u32 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    let sentinel: String = conn
        .query_row("SELECT value FROM future_sentinel", [], |r| r.get(0))
        .unwrap();
    assert_eq!((version, sentinel.as_str()), (2, "committed-in-wal"));

    // Clean control: the same v1 project without the WAL opens normally.
    let control_dir = TempDir::new("wal-control");
    let control = control_dir.join("control.wbproj");
    let id = {
        let project = Project::create(&control).unwrap();
        let id = project.info().id.clone();
        project.close().unwrap();
        id
    };
    let reopened = Project::open(&control).unwrap();
    assert_eq!(reopened.info().id, id);
}

// --- writer exclusion -----------------------------------------------------------

#[test]
fn second_writer_in_same_process_gets_busy() {
    let dir = TempDir::new("busy-local");
    let path = dir.join("busy.wbproj");
    let holder = Project::create(&path).unwrap();
    match Project::open(&path) {
        Err(ProjectError::Busy { path: p, lock_path }) => {
            assert_eq!(p, path);
            assert_eq!(
                lock_path.file_name().unwrap().to_string_lossy(),
                format!("busy.wbproj{LOCK_SUFFIX}")
            );
        }
        other => panic!("expected Busy, got {other:?}"),
    }
    holder.close().unwrap();
    Project::open(&path).unwrap();
}

#[test]
fn independent_process_holding_project_gets_actionable_busy_error() {
    let dir = TempDir::new("busy-process");
    let path = dir.join("shared.wbproj");
    let id = {
        let project = Project::create(&path).unwrap();
        let id = project.info().id.clone();
        project.close().unwrap();
        id
    };

    // Clean close by the holder releases the claim.
    let holder = spawn_helper("hold", &path);
    assert!(holder.ready_line.ends_with(id.as_str()));
    let mut core = WorkbenchCore::new();
    let err = core.open_project(&path).unwrap_err();
    assert!(matches!(err, ProjectError::Busy { .. }), "{err:?}");
    let message = err.to_string();
    assert!(message.contains("shared.wbproj"), "{message}");
    assert!(message.contains("already open"), "{message}");
    assert!(message.contains("Close it there"), "{message}");
    assert!(core.snapshot().status_line.contains("already open"));
    assert_eq!(core.snapshot().project, ProjectState::Closed);
    holder.close_cleanly();
    assert_eq!(core.open_project(&path).unwrap().id, id);
    core.close_project().unwrap();

    // A forced exit (no destructors, no unlock) also releases the claim.
    let holder = spawn_helper("hold", &path);
    assert!(matches!(
        Project::open(&path),
        Err(ProjectError::Busy { .. })
    ));
    holder.kill();
    let reopened = open_with_retry(&path);
    assert_eq!(reopened.info().id, id);
}
