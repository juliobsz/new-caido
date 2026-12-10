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
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Barrier, mpsc};
use std::time::{Duration, Instant};
use std::{env, fs, process};

use rusqlite::Connection;
use workbench_core::project::{
    LOCK_SUFFIX, PROJECT_APPLICATION_ID, PROJECT_FORMAT_VERSION, is_user_private,
};
use workbench_core::{Project, ProjectAction, ProjectError, ProjectState, WorkbenchCore};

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
        // Commit a newer format into the WAL after a current-format checkpoint,
        // then exit without destructors so the WAL is never checkpointed.
        "wal-newer" => {
            let next_version = PROJECT_FORMAT_VERSION + 1;
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "PRAGMA wal_autocheckpoint = 0;
                 BEGIN;
                 PRAGMA user_version = {next_version};
                 CREATE TABLE future_sentinel (value TEXT NOT NULL);
                 INSERT INTO future_sentinel VALUES ('committed-in-wal');
                 COMMIT;"
            ))
            .unwrap();
            println!(
                "
{READY}"
            );
            std::io::stdout().flush().unwrap();
            process::exit(0);
        }
        // Commit only a newer `user_version` on page 1 into the WAL without
        // modifying multi-page `sqlite_schema` b-trees, so a test can validly
        // append page 1 back in a control WAL frame.
        "wal-newer-header" => {
            let next_version = PROJECT_FORMAT_VERSION + 1;
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "PRAGMA wal_autocheckpoint = 0;
                 BEGIN;
                 PRAGMA user_version = {next_version};
                 COMMIT;"
            ))
            .unwrap();
            println!(
                "
{READY}"
            );
            std::io::stdout().flush().unwrap();
            process::exit(0);
        }
        // Try once to open the project and report the outcome.
        "try-open" => {
            let outcome = match Project::open(&path) {
                Ok(project) => {
                    project.close().unwrap();
                    "opened".to_string()
                }
                Err(ProjectError::Busy { .. }) => "busy".to_string(),
                Err(err) => format!("error {err}"),
            };
            println!(
                "
{READY} {outcome}"
            );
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

/// What an independent process gets when it tries to open `path` once.
fn external_open(path: &Path) -> String {
    let helper = spawn_helper("try-open", path);
    let outcome = helper.ready_line[READY.len()..].trim().to_string();
    helper.wait();
    outcome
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
    assert_eq!(
        fs::read(&path).unwrap()[18..20],
        [2, 2],
        "the main header selects WAL mode"
    );
    assert_eq!(
        fs::metadata(with_suffix(&path, "-wal")).unwrap().len(),
        0,
        "close checkpoints and truncates the persistent WAL"
    );
    assert!(with_suffix(&path, "-shm").exists());
    assert!(!with_suffix(&path, "-journal").exists());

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

/// Opens `dir` to other users like a shared folder: on Windows an Everyone
/// read entry that new files inherit; on Unix mode `0777` on the directory.
fn share_directory(dir: &Path) {
    #[cfg(windows)]
    {
        let status = Command::new("icacls")
            .arg(dir)
            .args(["/grant", "*S-1-1-0:(OI)(CI)R"])
            .stdout(Stdio::null())
            .status()
            .unwrap();
        assert!(status.success(), "icacls failed: {status}");
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(dir, fs::Permissions::from_mode(0o777)).unwrap();
    }
}

fn assert_project_files_private(path: &Path, when: &str) {
    for suffix in ["", "-wal", "-shm", LOCK_SUFFIX] {
        let file = with_suffix(path, suffix);
        assert!(
            is_user_private(&file).unwrap(),
            "{} is not user-private {when}",
            file.display()
        );
    }
}

#[test]
fn project_files_are_user_private_even_in_a_shared_folder() {
    let dir = TempDir::new("perms");
    share_directory(&dir.0);
    // Control: an ordinary new file in this folder is readable by others.
    let control = dir.join("control.txt");
    fs::write(&control, b"x").unwrap();
    #[cfg(windows)]
    assert!(
        !is_user_private(&control).unwrap(),
        "the shared folder must grant inherited access for this test to mean anything"
    );

    let path = dir.join("private.wbproj");
    let project = Project::create(&path).unwrap();
    assert_project_files_private(&path, "while open after create");
    project.close().unwrap();
    assert_project_files_private(&path, "after close");

    // Sidecars removed behind the project's back are recreated private.
    for suffix in ["-wal", "-shm"] {
        fs::remove_file(with_suffix(&path, suffix)).unwrap();
    }
    let project = Project::open(&path).unwrap();
    assert_project_files_private(&path, "after reopen");
    project.close().unwrap();
    assert_project_files_private(&path, "after the second close");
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
    let newer = PROJECT_FORMAT_VERSION + 1;
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(&format!(
            "PRAGMA journal_mode = DELETE;
             PRAGMA application_id = {PROJECT_APPLICATION_ID};
             PRAGMA user_version = {newer};
             CREATE TABLE future_sentinel (value TEXT);"
        ))
        .unwrap();
    }
    let before = snapshot(&dir.0);
    assert_eq!(before.len(), 1);
    assert_unsupported(Project::open(&path), newer);
    assert_eq!(snapshot(&dir.0), before);
}

/// Gemini's M1.1 regression: a newer version committed into the WAL after a
/// checkpoint by a writer that exited without closing. The main file still
/// says the current version. Ordinary read-only SQLite would create or rewrite `-shm`.
#[test]
fn newer_format_committed_only_in_wal_is_refused_with_sidecars_preserved() {
    let source_dir = TempDir::new("wal-source");
    let source = source_dir.join("wal.wbproj");
    let newer = PROJECT_FORMAT_VERSION + 1;
    Project::create(&source).unwrap().close().unwrap();
    spawn_helper("wal-newer", &source).wait();

    let wal = with_suffix(&source, "-wal");
    let shm = with_suffix(&source, "-shm");
    assert!(
        fs::metadata(&wal).unwrap().len() > 32,
        "WAL holds the newer-version commit"
    );
    assert!(shm.exists());
    assert_eq!(
        header_u32(&source, 60),
        PROJECT_FORMAT_VERSION,
        "main file must still say the current format so the test exercises WAL detection"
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
        assert_unsupported(Project::open(&path), newer);
        assert_unsupported(Project::open(&path), newer);
        assert_eq!(
            snapshot(&dir.0),
            before,
            "main file, WAL and SHM must be byte-identical and no sidecar may appear (shm={with_shm})"
        );
    }

    // Prove the fixture: SQLite itself sees the WAL-committed newer state.
    let (_dir, probe) = copy("wal-probe", false);
    let conn = Connection::open(&probe).unwrap();
    let version: u32 = conn
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .unwrap();
    let sentinel: String = conn
        .query_row("SELECT value FROM future_sentinel", [], |r| r.get(0))
        .unwrap();
    assert_eq!((version, sentinel.as_str()), (newer, "committed-in-wal"));

    // Clean control: the same project without the WAL opens normally.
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

// --- refusals SQLite would make are made before any write ---------------------

fn be_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

fn wal_checksum(big_endian: bool, data: &[u8], (mut s0, mut s1): (u32, u32)) -> (u32, u32) {
    let word = |bytes: [u8; 4]| {
        if big_endian {
            u32::from_be_bytes(bytes)
        } else {
            u32::from_le_bytes(bytes)
        }
    };
    for &[a, b, c, d, e, f, g, h] in data.as_chunks::<8>().0 {
        s0 = s0.wrapping_add(word([a, b, c, d])).wrapping_add(s1);
        s1 = s1.wrapping_add(word([e, f, g, h])).wrapping_add(s0);
    }
    (s0, s1)
}

/// Appends a frame to WAL bytes with valid salts and a chained checksum, so
/// only its page number and commit field decide how SQLite treats it.
fn append_wal_frame(wal: &mut Vec<u8>, page_no: u32, commit_size: u32, page: &[u8]) {
    let page_size = be_u32(wal, 8) as usize;
    assert_eq!(page.len(), page_size);
    let frame_len = 24 + page_size;
    assert_eq!((wal.len() - 32) % frame_len, 0, "WAL must end on a frame");
    let sum = if wal.len() == 32 {
        (be_u32(wal, 24), be_u32(wal, 28))
    } else {
        let last = wal.len() - frame_len;
        (be_u32(wal, last + 16), be_u32(wal, last + 20))
    };
    let mut header = [0u8; 24];
    header[..4].copy_from_slice(&page_no.to_be_bytes());
    header[4..8].copy_from_slice(&commit_size.to_be_bytes());
    header[8..16].copy_from_slice(&wal[16..24]);
    let big_endian = be_u32(wal, 0) & 1 == 1;
    let sum = wal_checksum(big_endian, &header[..8], sum);
    let sum = wal_checksum(big_endian, page, sum);
    header[16..20].copy_from_slice(&sum.0.to_be_bytes());
    header[20..24].copy_from_slice(&sum.1.to_be_bytes());
    wal.extend_from_slice(&header);
    wal.extend_from_slice(page);
}

/// `user_version` as bundled SQLite sees it, read from a throwaway copy.
fn sqlite_user_version(db: &Path, wal: Option<&[u8]>) -> rusqlite::Result<u32> {
    let dir = TempDir::new("sqlite-probe");
    let probe = dir.join("probe.db");
    fs::copy(db, &probe).unwrap();
    if let Some(wal) = wal {
        fs::write(with_suffix(&probe, "-wal"), wal).unwrap();
    }
    let conn = Connection::open(&probe)?;
    conn.query_row("PRAGMA user_version", [], |r| r.get(0))
}

/// Gemini F2: preflight read past a WAL frame with page number zero, where
/// SQLite's recovery stops, and so let a newer-format project reach lock creation.
#[test]
fn wal_frames_after_a_zero_page_number_are_ignored_like_sqlite() {
    let source_dir = TempDir::new("zero-frame-source");
    let source = source_dir.join("p.wbproj");
    let newer = PROJECT_FORMAT_VERSION + 1;
    Project::create(&source).unwrap().close().unwrap();
    let main_current = fs::read(&source).unwrap();
    spawn_helper("wal-newer-header", &source).wait();
    let newer_wal = fs::read(with_suffix(&source, "-wal")).unwrap();
    let page_size = be_u32(&newer_wal, 8) as usize;
    let db_pages = be_u32(&newer_wal, newer_wal.len() - page_size - 24 + 4);
    assert_ne!(db_pages, 0, "the fixture WAL ends with a commit frame");
    let page1_current = &main_current[..page_size];
    assert_eq!(be_u32(page1_current, 60), PROJECT_FORMAT_VERSION);

    let variant = |zero_frame: bool, current_commits: bool| {
        let mut wal = newer_wal.clone();
        if zero_frame {
            append_wal_frame(&mut wal, 0, 0, &vec![0u8; page_size]);
        }
        append_wal_frame(
            &mut wal,
            1,
            if current_commits { db_pages } else { 0 },
            page1_current,
        );
        wal
    };
    let cases = [
        (
            "zero page number, then a current-version commit",
            variant(true, true),
            newer,
        ),
        (
            "uncommitted current-version tail",
            variant(false, false),
            newer,
        ),
        (
            "control: valid current-version commit",
            variant(false, true),
            PROJECT_FORMAT_VERSION,
        ),
    ];
    for (name, wal, sqlite_sees) in cases {
        assert_eq!(
            sqlite_user_version(&source, Some(&wal)).unwrap(),
            sqlite_sees,
            "bundled SQLite verdict for {name}"
        );
        let dir = TempDir::new("zero-frame");
        let path = dir.join("p.wbproj");
        fs::copy(&source, &path).unwrap();
        fs::write(with_suffix(&path, "-wal"), &wal).unwrap();
        let before = snapshot(&dir.0);
        if sqlite_sees == newer {
            assert_unsupported(Project::open(&path), newer);
            assert_eq!(snapshot(&dir.0), before, "{name}: nothing may change");
        } else {
            Project::open(&path).unwrap().close().unwrap();
        }
    }
}

/// Gemini F2: files SQLite refuses or would not open in WAL mode reached
/// lock and shared-memory creation before they were refused.
#[test]
fn damaged_and_rollback_journal_files_are_refused_before_the_lock() {
    // A v1 project record in rollback-journal mode.
    let dir = TempDir::new("rollback-v1");
    let rollback = dir.join("rollback.wbproj");
    {
        let conn = Connection::open(&rollback).unwrap();
        conn.execute_batch(&format!(
            "PRAGMA journal_mode = DELETE;
             PRAGMA application_id = {PROJECT_APPLICATION_ID};
             PRAGMA user_version = 1;
             CREATE TABLE project (singleton INTEGER PRIMARY KEY, project_id TEXT, created_at_ms INTEGER);
             INSERT INTO project VALUES (1, '0123456789abcdef0123456789abcdef', 1);"
        ))
        .unwrap();
    }
    assert_eq!(fs::read(&rollback).unwrap()[18..20], [1, 1]);
    let before = snapshot(&dir.0);
    assert_not_a_project(Project::open(&rollback));
    assert_eq!(snapshot(&dir.0), before, "no lock or sidecar may appear");

    // A closed project whose main header SQLite rejects as damaged.
    let dir = TempDir::new("damaged-header");
    let path = dir.join("damaged.wbproj");
    Project::create(&path).unwrap().close().unwrap();
    let mut bytes = fs::read(&path).unwrap();
    bytes[21] = 65; // maximum embedded payload fraction must be 64
    fs::write(&path, &bytes).unwrap();
    assert!(
        sqlite_user_version(&path, None).is_err(),
        "bundled SQLite refuses the damaged header"
    );
    let before = snapshot(&dir.0);
    assert_not_a_project(Project::open(&path));
    assert_eq!(snapshot(&dir.0), before, "the project files stay unchanged");
}

/// Keeps `-wal` and `-shm` when `conn` closes, as projects do.
fn persist_wal(conn: &Connection) {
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
    assert_eq!(rc, ffi::SQLITE_OK);
}

/// A WAL-mode project-like database with `page_size` pages, checkpointed at
/// `user_version = main_version`, then a commit setting `wal_version` that
/// stays only in the persistent `-wal` file next to `-shm`.
fn wal_fixture(path: &Path, page_size: u32, main_version: u32, wal_version: u32) {
    let conn = Connection::open(path).unwrap();
    persist_wal(&conn);
    conn.execute_batch(&format!(
        "PRAGMA page_size = {page_size};
         PRAGMA journal_mode = WAL;
         PRAGMA application_id = {PROJECT_APPLICATION_ID};
         PRAGMA user_version = {main_version};
         CREATE TABLE project (singleton INTEGER PRIMARY KEY, project_id TEXT, created_at_ms INTEGER);
         INSERT INTO project VALUES (1, '0123456789abcdef0123456789abcdef', 1);
         PRAGMA wal_checkpoint(TRUNCATE);"
    ))
    .unwrap();
    conn.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
        true,
    )
    .unwrap();
    conn.execute_batch(&format!(
        "PRAGMA wal_autocheckpoint = 0;
         PRAGMA user_version = {wal_version};
         CREATE TABLE later (x);"
    ))
    .unwrap();
}

/// Gemini B2: a newer main file next to a WAL with another page size. SQLite
/// applies that WAL anyway and reads its old page 1, so it sees an older format
/// and the open used to proceed and checkpoint into the newer file. The newer
/// version is refused and every file stays byte-identical, with no lock created.
#[test]
fn newer_main_file_with_a_mismatched_wal_is_refused_unchanged() {
    let source_dir = TempDir::new("pagesize-source");
    let small = source_dir.join("small.db");
    let newer = PROJECT_FORMAT_VERSION + 1;
    wal_fixture(&small, 1024, 1, 1);
    let small_wal = fs::read(with_suffix(&small, "-wal")).unwrap();
    assert_eq!(be_u32(&small_wal, 8), 1024);

    for main_version in [newer, PROJECT_FORMAT_VERSION] {
        let dir = TempDir::new("pagesize");
        let path = dir.join("p.wbproj");
        {
            let conn = Connection::open(&path).unwrap();
            conn.execute_batch(&format!(
                "PRAGMA page_size = 4096;
                 PRAGMA journal_mode = WAL;
                 PRAGMA application_id = {PROJECT_APPLICATION_ID};
                 PRAGMA user_version = {main_version};
                 CREATE TABLE future_sentinel (value TEXT);"
            ))
            .unwrap();
        }
        assert_eq!(header_u32(&path, 60), main_version);
        assert_eq!(snapshot(&dir.0).len(), 1, "checkpointed, no sidecars");
        assert_eq!(
            sqlite_user_version(&path, Some(&small_wal)).unwrap(),
            1,
            "bundled SQLite reads the 1024-byte-page WAL over the 4096-byte-page file"
        );
        fs::write(with_suffix(&path, "-wal"), &small_wal).unwrap();

        let before = snapshot(&dir.0);
        let result = Project::open(&path);
        if main_version == newer {
            assert_unsupported(result, newer);
        } else {
            match result {
                Err(ProjectError::NotAProject { reason, .. }) => {
                    assert!(reason.contains("page size"), "{reason}");
                }
                other => panic!("expected NotAProject, got {other:?}"),
            }
        }
        assert_eq!(
            snapshot(&dir.0),
            before,
            "main v{main_version}: nothing may change or appear"
        );
    }
}

/// Gemini B2: a truncated main file passed preflight. SQLite refuses it as
/// corrupt only after opening; the preflight now refuses it first.
#[test]
fn truncated_main_file_is_refused_before_the_lock() {
    let source_dir = TempDir::new("truncated-source");
    let source = source_dir.join("t.wbproj");
    Project::create(&source).unwrap().close().unwrap();
    {
        let conn = Connection::open(&source).unwrap();
        conn.execute_batch(
            "CREATE TABLE bulk (data BLOB);
             WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 20)
             INSERT INTO bulk SELECT randomblob(3000) FROM n;",
        )
        .unwrap();
    }
    let page_size = u64::from(u16::from_be_bytes(
        fs::read(&source).unwrap()[16..18].try_into().unwrap(),
    ));
    let full = fs::metadata(&source).unwrap().len();
    assert!(full >= 4 * page_size);

    for cut in [
        page_size / 2,
        page_size,
        page_size + page_size / 2,
        full - page_size,
    ] {
        let dir = TempDir::new("truncated");
        let path = dir.join("t.wbproj");
        fs::copy(&source, &path).unwrap();
        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(cut)
            .unwrap();
        assert!(
            sqlite_user_version(&path, None).is_err(),
            "bundled SQLite refuses the file cut to {cut} bytes"
        );
        let before = snapshot(&dir.0);
        match Project::open(&path) {
            Err(ProjectError::NotAProject { reason, .. }) => {
                assert!(reason.contains("truncated"), "{cut} bytes: {reason}");
            }
            other => panic!("{cut} bytes: expected NotAProject, got {other:?}"),
        }
        assert_eq!(snapshot(&dir.0), before, "{cut} bytes: nothing may change");
    }
}

/// Gemini B2: schema formats SQLite refuses and text encodings a project is
/// never created with passed preflight and were refused only by SQLite.
#[test]
fn invalid_schema_format_or_text_encoding_is_refused_before_the_lock() {
    for (name, offset, value) in [
        ("schema format 5", 44, 5u32),
        ("schema format 0", 44, 0),
        ("UTF-16le", 56, 2),
        ("encoding 0", 56, 0),
    ] {
        let dir = TempDir::new("header-field");
        let path = dir.join("f.wbproj");
        Project::create(&path).unwrap().close().unwrap();
        fs::remove_file(with_suffix(&path, LOCK_SUFFIX)).unwrap();
        let mut bytes = fs::read(&path).unwrap();
        bytes[offset..offset + 4].copy_from_slice(&value.to_be_bytes());
        fs::write(&path, &bytes).unwrap();

        let before = snapshot(&dir.0);
        assert_not_a_project(Project::open(&path));
        assert_eq!(snapshot(&dir.0), before, "{name}: nothing may change");
    }
}

/// A file only SQLite can refuse: the header is a v1 WAL project, but the
/// project record is missing. The open is refused after the claim; the
/// sidecars it created are removed again and only the `.lock` file remains.
#[test]
fn late_refusal_removes_the_sidecars_it_created() {
    let dir = TempDir::new("late-refusal");
    let path = dir.join("hollow.wbproj");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(&format!(
            "PRAGMA journal_mode = WAL;
             PRAGMA application_id = {PROJECT_APPLICATION_ID};
             PRAGMA user_version = 1;
             CREATE TABLE unrelated (x);"
        ))
        .unwrap();
    }
    let before = snapshot(&dir.0);
    assert_eq!(before.len(), 1, "SQLite removed its sidecars on close");
    assert_not_a_project(Project::open(&path));
    let mut after = snapshot(&dir.0);
    let lock_name = format!("hollow.wbproj{LOCK_SUFFIX}");
    assert!(after.remove(&lock_name).is_some());
    assert_eq!(after, before);
}

/// Gemini B2: the same refusal with committed WAL frames and an existing
/// `-shm` file. SQLite's read-write connection used to rewrite the `-shm`
/// wal-index during the refusal. The only permitted effect of a refusal
/// that only SQLite can make is a new, empty, user-private `.lock` sidecar;
/// the main file, `-wal` and `-shm` stay byte-identical.
#[test]
fn late_refusal_leaves_existing_wal_and_shm_unchanged() {
    let dir = TempDir::new("late-refusal-shm");
    let path = dir.join("hollow.wbproj");
    {
        let conn = Connection::open(&path).unwrap();
        persist_wal(&conn);
        conn.execute_batch(&format!(
            "PRAGMA journal_mode = WAL;
             PRAGMA application_id = {PROJECT_APPLICATION_ID};
             PRAGMA user_version = 1;
             CREATE TABLE unrelated (x);
             PRAGMA wal_checkpoint(TRUNCATE);"
        ))
        .unwrap();
        conn.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )
        .unwrap();
        conn.execute_batch("PRAGMA wal_autocheckpoint = 0; INSERT INTO unrelated VALUES (1);")
            .unwrap();
    }
    let before = snapshot(&dir.0);
    let len = |suffix: &str| before[&format!("hollow.wbproj{suffix}")].len();
    assert!(len("-wal") > 32, "the WAL holds a commit");
    assert!(len("-shm") > 0, "an existing wal-index");

    for attempt in 0..2 {
        assert_not_a_project(Project::open(&path));
        let mut after = snapshot(&dir.0);
        let lock = after
            .remove(&format!("hollow.wbproj{LOCK_SUFFIX}"))
            .expect("the writer-lock sidecar");
        assert!(lock.is_empty());
        assert!(is_user_private(&with_suffix(&path, LOCK_SUFFIX)).unwrap());
        assert_eq!(
            after, before,
            "attempt {attempt}: files must be byte-identical"
        );
    }
}

// --- writer exclusion -----------------------------------------------------------

/// Gemini F1 / Ubuntu CI: a close followed by an immediate reopen returned
/// `Busy` while another thread spawned a process. With `flock`, the child
/// briefly held a duplicate of the lock's open file description between
/// `fork` and `exec`. Spawns run continuously here; every reopen must
/// succeed, and a second writer must still be refused each time.
#[test]
fn reopen_is_not_blocked_by_concurrent_process_spawns() {
    let dir = TempDir::new("spawn-race");
    let path = dir.join("race.wbproj");
    Project::create(&path).unwrap().close().unwrap();

    let stop = Arc::new(AtomicBool::new(false));
    let spawner = {
        let stop = Arc::clone(&stop);
        std::thread::spawn(move || {
            let exe = env::current_exe().unwrap();
            let mut spawned = 0u32;
            while !stop.load(Ordering::Relaxed) {
                Command::new(&exe)
                    .args(["--list", "--exact", "no_such_test"])
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .status()
                    .unwrap();
                spawned += 1;
            }
            spawned
        })
    };
    for round in 0..300 {
        let project =
            Project::open(&path).unwrap_or_else(|err| panic!("reopen {round} failed: {err:?}"));
        assert!(
            matches!(Project::open(&path), Err(ProjectError::Busy { .. })),
            "round {round}: a second writer must be refused"
        );
        project.close().unwrap();
    }
    stop.store(true, Ordering::Relaxed);
    assert!(spawner.join().unwrap() > 0, "spawns overlapped the reopens");
}

/// Threads of one process racing to open the same project: exactly one wins.
#[test]
fn concurrent_opens_in_one_process_admit_one_writer() {
    let dir = TempDir::new("thread-race");
    let path = Arc::new(dir.join("race.wbproj"));
    Project::create(&*path).unwrap().close().unwrap();
    const THREADS: usize = 8;
    for round in 0..50 {
        let attempted = Arc::new(Barrier::new(THREADS));
        let start = Arc::new(Barrier::new(THREADS));
        let workers: Vec<_> = (0..THREADS)
            .map(|_| {
                let (path, start, attempted) = (
                    Arc::clone(&path),
                    Arc::clone(&start),
                    Arc::clone(&attempted),
                );
                std::thread::spawn(move || {
                    start.wait();
                    let result = Project::open(&*path);
                    // Hold any claim until every thread has tried.
                    attempted.wait();
                    match result {
                        Ok(project) => {
                            project.close().unwrap();
                            true
                        }
                        Err(ProjectError::Busy { .. }) => false,
                        Err(err) => panic!("unexpected error: {err:?}"),
                    }
                })
            })
            .collect();
        let winners = workers
            .into_iter()
            .map(|w| w.join().unwrap())
            .filter(|&won| won)
            .count();
        assert_eq!(winners, 1, "round {round}");
    }
}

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

/// Gemini B1: POSIX record locks belong to the process and the inode, and
/// closing *any* descriptor of that inode drops them. A second name for a
/// held lock file used to pass the path-keyed registry; the alias open then
/// either "succeeded" as a second writer or, on closing, silently released
/// the first writer's claim. Every alias must be refused, and an
/// independent process must still find the project busy afterwards.
#[test]
fn aliases_of_a_held_lock_file_are_refused_and_keep_the_claim() {
    let dir = TempDir::new("lock-alias");
    let path = dir.join("held.wbproj");
    Project::create(&path).unwrap().close().unwrap();
    // A separate, valid project file whose lock sidecar is a second name
    // for the held project's lock file.
    let alias = dir.join("alias.wbproj");
    fs::copy(&path, &alias).unwrap();
    fs::hard_link(
        with_suffix(&path, LOCK_SUFFIX),
        with_suffix(&alias, LOCK_SUFFIX),
    )
    .unwrap();

    let holder = Project::open(&path).unwrap();
    for attempt in 0..3 {
        let result = Project::open(&alias);
        assert!(
            matches!(result, Err(ProjectError::Busy { .. })),
            "attempt {attempt}: an alias of a held lock file must be busy, got {result:?}"
        );
        drop(result);
        assert_eq!(
            external_open(&path),
            "busy",
            "attempt {attempt}: the alias attempt must not release the holder's claim"
        );
    }

    // Another letter case names the same files on a case-insensitive volume
    // (the Windows and macOS defaults).
    let upper = dir.join("HELD.WBPROJ");
    if upper.exists() {
        let result = Project::open(&upper);
        assert!(
            matches!(result, Err(ProjectError::Busy { .. })),
            "a case variant must be busy, got {result:?}"
        );
        drop(result);
        assert_eq!(external_open(&path), "busy");
    }

    holder.close().unwrap();
    assert_eq!(external_open(&path), "opened");
    Project::open(&alias).unwrap().close().unwrap();
}

/// A hard link to the database itself would give one database two lock
/// files and two WAL files. Both names are refused before any claim.
#[test]
fn hard_linked_database_is_refused_unchanged() {
    let dir = TempDir::new("db-alias");
    let path = dir.join("linked.wbproj");
    Project::create(&path).unwrap().close().unwrap();
    fs::remove_file(with_suffix(&path, LOCK_SUFFIX)).unwrap();
    let link = dir.join("other-name.wbproj");
    fs::hard_link(&path, &link).unwrap();

    let before = snapshot(&dir.0);
    for name in [&path, &link] {
        match Project::open(name) {
            Err(ProjectError::NotAProject { reason, .. }) => {
                assert!(reason.contains("hard link"), "{reason}");
            }
            other => panic!("expected NotAProject, got {other:?}"),
        }
    }
    assert_eq!(snapshot(&dir.0), before, "no lock or sidecar may appear");

    fs::remove_file(&link).unwrap();
    Project::open(&path).unwrap().close().unwrap();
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

// --- project jobs run off the owning (UI) thread --------------------------------

/// Leaves `rows` MiB of committed data in the project's WAL, uncheckpointed.
fn grow_wal(path: &Path, mib: usize) {
    let conn = Connection::open(path).unwrap();
    conn.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
        true,
    )
    .unwrap();
    conn.execute_batch(&format!(
        "PRAGMA wal_autocheckpoint = 0;
         CREATE TABLE bulk (data BLOB NOT NULL);
         WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < {mib})
         INSERT INTO bulk SELECT randomblob(1048576) FROM n;"
    ))
    .unwrap();
}

/// Gemini F4: open and close of a project with a large WAL take seconds, so
/// the desktop runs them as jobs. The core stays usable on its own thread
/// while a job runs elsewhere, reports the job, and refuses overlapping
/// project actions.
#[test]
fn project_jobs_run_on_another_thread_while_the_core_stays_usable() {
    fn assert_send<T: Send + 'static>() {}
    assert_send::<workbench_core::ProjectJob>();
    assert_send::<workbench_core::ProjectJobOutcome>();

    let dir = TempDir::new("jobs");
    let path = dir.join("big.wbproj");
    let id = {
        let project = Project::create(&path).unwrap();
        let id = project.info().id.clone();
        project.close().unwrap();
        id
    };
    grow_wal(&path, 32);
    let wal = with_suffix(&path, "-wal");
    assert!(fs::metadata(&wal).unwrap().len() > 32 << 20);

    let mut core = WorkbenchCore::new();
    let job = core
        .begin_project_job(ProjectAction::Open(path.clone()))
        .unwrap();
    assert_eq!(
        core.snapshot().project,
        ProjectState::Busy("Opening big.wbproj…".to_string())
    );
    assert!(core.project_busy());
    assert!(matches!(
        core.begin_project_job(ProjectAction::Close),
        Err(ProjectError::ActionInProgress { .. })
    ));
    // Gemini B3: the refusal names the running action, never a stale or
    // empty path.
    let status = core.snapshot().status_line;
    assert!(status.contains("still running"), "{status}");
    assert!(status.contains("(Opening big.wbproj…)"), "{status}");
    let err = core
        .begin_project_job(ProjectAction::Open(dir.join("other.wbproj")))
        .unwrap_err();
    assert!(err.path().is_none());
    assert!(
        err.to_string().contains("Opening big.wbproj") && !err.to_string().contains("other.wbproj"),
        "{err}"
    );

    let run_elsewhere = |core: &mut WorkbenchCore, job: workbench_core::ProjectJob| {
        let started = Instant::now();
        let worker = std::thread::spawn(move || job.run());
        let mut owner_steps = 0u32;
        while !worker.is_finished() {
            // The owner thread keeps serving the UI state in the meantime.
            core.set_filter(format!("step {owner_steps}"));
            owner_steps += 1;
            std::thread::yield_now();
        }
        let outcome = worker.join().unwrap();
        eprintln!(
            "job took {:?}; owner thread made {owner_steps} core updates meanwhile",
            started.elapsed()
        );
        core.finish_project_job(outcome)
    };

    let opened = run_elsewhere(&mut core, job).unwrap().unwrap();
    assert_eq!(opened.id, id);
    assert_eq!(core.snapshot().project, ProjectState::Open(opened.clone()));
    assert!(!core.project_busy());

    let job = core.begin_project_job(ProjectAction::Close).unwrap();
    assert_eq!(
        core.snapshot().project,
        ProjectState::Busy("Closing big.wbproj…".to_string())
    );
    let closed = run_elsewhere(&mut core, job).unwrap().unwrap();
    assert_eq!(closed.id, id);
    assert_eq!(core.snapshot().project, ProjectState::Closed);
    assert_eq!(fs::metadata(&wal).unwrap().len(), 0, "close checkpointed");
    let batch = core.drain_notifications();
    assert!(batch.notifications.iter().any(|n| matches!(
        n,
        workbench_core::CoreNotification::ProjectClosed { id: closed } if *closed == id
    )));
}

// --- M1.1 schema v1 upgrade fixtures & migration safety ----------------------

/// Creates a genuine M1.1 schema v1 project fixture (only the `project` table
/// and `user_version = 1` in WAL mode).
fn create_m11_v1_fixture(path: &Path, project_id: &str, created_at_ms: i64) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(&format!(
        "PRAGMA application_id = {PROJECT_APPLICATION_ID};
         PRAGMA user_version = 1;
         CREATE TABLE project (
             singleton     INTEGER PRIMARY KEY CHECK (singleton = 1),
             project_id    TEXT    NOT NULL CHECK (length(project_id) = 32),
             created_at_ms INTEGER NOT NULL
         ) STRICT;
         INSERT INTO project (singleton, project_id, created_at_ms)
         VALUES (1, '{project_id}', {created_at_ms});
         PRAGMA journal_mode = WAL;
         PRAGMA wal_checkpoint(TRUNCATE);"
    ))
    .unwrap();
}

#[test]
fn m11_schema_v1_fixture_upgrades_with_recoverable_private_snapshot() {
    let dir = TempDir::new("v1-upgrade");
    share_directory(&dir.0);
    let path = dir.join("legacy-m11.wbproj");
    let v1_id = "a1b2c3d4e5f60718293a4b5c6d7e8f90";
    let created_at_ms = 1_765_000_123_456i64;
    create_m11_v1_fixture(&path, v1_id, created_at_ms);
    assert_eq!(header_u32(&path, 60), 1, "fixture starts at schema v1");

    let mut core = WorkbenchCore::new();
    let opened = core.open_project(&path).unwrap();
    assert_eq!(opened.id.as_str(), v1_id);
    assert_eq!(opened.created_at_ms, created_at_ms);
    assert_eq!(opened.format_version, PROJECT_FORMAT_VERSION);
    assert_eq!(core.exchange_count().unwrap(), 0);

    let backup_path = core
        .pre_upgrade_backup()
        .expect("v1 → v2 upgrade must produce a recoverable snapshot")
        .to_path_buf();
    assert!(backup_path.exists());
    assert!(
        is_user_private(&backup_path).unwrap(),
        "pre-upgrade snapshot must stay user-private even in a shared folder"
    );
    // No stray WAL/SHM/journal sidecars may remain next to the snapshot.
    for suffix in ["-wal", "-shm", "-journal"] {
        assert!(
            !with_suffix(&backup_path, suffix).exists(),
            "unexpected backup sidecar {suffix}"
        );
    }
    assert_eq!(
        header_u32(&backup_path, 60),
        1,
        "recoverable snapshot remains a valid schema v1 database"
    );

    // The upgraded project works normally for storing exchanges.
    let started = core
        .begin_exchange(&workbench_core::NewRequest {
            connection_id: None,
            stream_id: None,
            method: "GET".to_string(),
            authority: "legacy.test".to_string(),
            path: "/migrated".to_string(),
            protocol_version: "HTTP/1.1".to_string(),
            headers: vec![workbench_core::HeaderField::text("Host", "legacy.test")],
            fidelity: workbench_core::HeaderFidelity::ParsedFields,
            started_at_ms: 1_765_000_200_000,
            body: None,
        })
        .unwrap();
    core.finish_message(
        started.request_revision_id,
        &workbench_core::FinishMessage::complete(),
    )
    .unwrap();
    core.finish_exchange(
        started.exchange_id,
        &workbench_core::FinishExchange::complete(Some(1_765_000_200_010), Some(10)),
    )
    .unwrap();
    core.close_project().unwrap();

    // Reopening the upgraded v2 project does not re-upgrade or write another backup.
    let reopened = core.open_project(&path).unwrap();
    assert_eq!(reopened.id.as_str(), v1_id);
    assert_eq!(reopened.format_version, PROJECT_FORMAT_VERSION);
    assert!(core.pre_upgrade_backup().is_none());
    assert_eq!(core.exchange_count().unwrap(), 1);
    core.close_project().unwrap();

    // Prove the snapshot itself is recoverable: copying it into a fresh directory
    // yields an openable v1 project with the original identity.
    let restore_dir = TempDir::new("v1-restore");
    let restored_path = restore_dir.join("restored.wbproj");
    fs::copy(&backup_path, &restored_path).unwrap();
    let restored = Project::open(&restored_path).unwrap();
    assert_eq!(restored.info().id.as_str(), v1_id);
    assert_eq!(restored.info().created_at_ms, created_at_ms);
    assert_eq!(restored.info().format_version, PROJECT_FORMAT_VERSION);
    restored.close().unwrap();
}

#[test]
fn m11_schema_v1_with_uncheckpointed_wal_upgrades_cleanly() {
    let dir = TempDir::new("v1-wal-upgrade");
    let path = dir.join("uncheckpointed-v1.wbproj");
    let initial_id = "00000000000000000000000000000001";
    let updated_id = "fedcba9876543210fedcba9876543210";
    create_m11_v1_fixture(&path, initial_id, 100);
    {
        let conn = Connection::open(&path).unwrap();
        persist_wal(&conn);
        conn.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )
        .unwrap();
        conn.execute_batch(&format!(
            "PRAGMA wal_autocheckpoint = 0;
             UPDATE project SET project_id = '{updated_id}', created_at_ms = 999 WHERE singleton = 1;"
        ))
        .unwrap();
    }
    assert!(fs::metadata(with_suffix(&path, "-wal")).unwrap().len() > 32);

    let project = Project::open(&path).unwrap();
    assert_eq!(project.info().id.as_str(), updated_id);
    assert_eq!(project.info().created_at_ms, 999);
    assert_eq!(project.info().format_version, PROJECT_FORMAT_VERSION);
    let backup = project.pre_upgrade_backup().unwrap().to_path_buf();
    project.close().unwrap();

    // Backup captured the WAL-committed state as well.
    let conn = Connection::open(&backup).unwrap();
    let (id, ts): (String, i64) = conn
        .query_row(
            "SELECT project_id, created_at_ms FROM project WHERE singleton = 1",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert_eq!((id.as_str(), ts), (updated_id, 999));
}

#[test]
fn failed_v1_migration_rolls_back_and_preserves_recoverable_snapshot() {
    let dir = TempDir::new("v1-migration-fail");
    let path = dir.join("conflict-v1.wbproj");
    let v1_id = "11223344556677889900aabbccddeeff";
    create_m11_v1_fixture(&path, v1_id, 4242);
    // Inject a conflicting table so the v1 → v2 DDL fails mid-transaction.
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE exchanges (legacy_col TEXT NOT NULL);
             INSERT INTO exchanges VALUES ('preserve-me');
             PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .unwrap();
    }

    let err = Project::open(&path).unwrap_err();
    let backup_path = match err {
        ProjectError::MigrationFailed {
            from,
            to,
            backup_path: Some(backup),
            ..
        } => {
            assert_eq!(from, 1);
            assert_eq!(to, PROJECT_FORMAT_VERSION);
            backup
        }
        other => panic!("expected MigrationFailed with backup_path, got {other:?}"),
    };
    assert!(backup_path.exists());
    assert!(is_user_private(&backup_path).unwrap());

    // Source database rolled back completely and stays at v1 with original data intact.
    assert_eq!(sqlite_user_version(&path, None).unwrap(), 1);
    let conn = Connection::open(&path).unwrap();
    let legacy: String = conn
        .query_row("SELECT legacy_col FROM exchanges", [], |r| r.get(0))
        .unwrap();
    assert_eq!(legacy, "preserve-me");
    let has_v2_state: bool = conn
        .query_row(
            "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE type = 'table' AND name = 'project_state')",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        !has_v2_state,
        "rolled-back migration must not leave partial v2 tables"
    );
}

#[test]
fn hollow_v2_database_missing_exchange_tables_is_refused_before_write() {
    let dir = TempDir::new("hollow-v2");
    let path = dir.join("hollow-v2.wbproj");
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(&format!(
            "PRAGMA journal_mode = WAL;
             PRAGMA application_id = {PROJECT_APPLICATION_ID};
             PRAGMA user_version = {PROJECT_FORMAT_VERSION};
             CREATE TABLE project (singleton INTEGER PRIMARY KEY, project_id TEXT, created_at_ms INTEGER);
             INSERT INTO project VALUES (1, '0123456789abcdef0123456789abcdef', 1);
             PRAGMA wal_checkpoint(TRUNCATE);"
        ))
        .unwrap();
    }
    let before = snapshot(&dir.0);
    assert_not_a_project(Project::open(&path));
    let mut after = snapshot(&dir.0);
    assert!(
        after
            .remove(&format!("hollow-v2.wbproj{LOCK_SUFFIX}"))
            .is_some()
    );
    assert_eq!(after, before);
}

// --- M1.2–M2.2 schema v2 upgrade fixtures & schema v3 validation ------------

/// Builds a genuine schema v2 project (from M1.2–M2.2, before `project_ca`)
/// with one stored exchange so v2 → v3 migration preserves existing evidence.
fn create_v2_fixture_with_exchange(path: &Path) -> String {
    let mut project = Project::create(path).unwrap();
    let started = project
        .begin_exchange(&workbench_core::NewRequest {
            connection_id: None,
            stream_id: None,
            method: "GET".into(),
            authority: "127.0.0.1:8080".into(),
            path: "/v2-preserved".into(),
            protocol_version: "HTTP/1.1".into(),
            started_at_ms: 1_700_000_000_000,
            fidelity: workbench_core::HeaderFidelity::ParsedFields,
            headers: vec![workbench_core::HeaderField {
                name: "X-Fixture".into(),
                value: "v2-record".into(),
            }],
            body: None,
        })
        .unwrap();
    project
        .finish_message(
            started.request_revision_id,
            &workbench_core::FinishMessage {
                outcome: workbench_core::TerminalOutcome::Complete,
                error_category: None,
                reason: None,
            },
        )
        .unwrap();
    project
        .finish_exchange(
            started.exchange_id,
            &workbench_core::FinishExchange {
                ended_at_ms: Some(1_700_000_000_010),
                duration_ms: Some(10),
                outcome: workbench_core::TerminalOutcome::Complete,
                error_category: None,
                reason: None,
            },
        )
        .unwrap();
    let id = project.info().id.as_str().to_string();
    project.close().unwrap();

    // Downgrade the freshly created database back to genuine schema v2 by
    // dropping `exchange_annotations` and `project_ca` and setting
    // `user_version = 2`.
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "DROP TABLE exchange_annotations;
         DROP TABLE project_ca;
         PRAGMA user_version = 2;
         PRAGMA wal_checkpoint(TRUNCATE);",
    )
    .unwrap();
    id
}

#[test]
fn schema_v2_fixture_upgrades_to_v3_with_recoverable_snapshot_and_preserves_exchanges() {
    let dir = TempDir::new("v2-upgrade");
    let path = dir.join("legacy-v2.wbproj");
    let v2_id = create_v2_fixture_with_exchange(&path);
    assert_eq!(header_u32(&path, 60), 2, "fixture starts at schema v2");

    let store = std::sync::Arc::new(workbench_core::MemoryCredentialStore::new());
    let mut core = WorkbenchCore::with_credential_store(store);
    let opened = core.open_project(&path).unwrap();
    assert_eq!(opened.id.as_str(), v2_id);
    assert_eq!(opened.format_version, PROJECT_FORMAT_VERSION);
    assert_eq!(core.exchange_count().unwrap(), 1);
    assert_eq!(
        core.trust_status(),
        &workbench_core::TrustStatus::NotConfigured
    );

    let backup = core
        .pre_upgrade_backup()
        .expect("v2 → v3 upgrade must create a recoverable snapshot")
        .to_path_buf();
    assert!(backup.exists());
    assert!(backup.to_string_lossy().ends_with(".v2.backup"));
    assert!(is_user_private(&backup).unwrap());
    assert_eq!(
        header_u32(&backup, 60),
        2,
        "recoverable snapshot remains a valid schema v2 database"
    );

    // Creating a local CA on the upgraded v3 project works immediately while
    // keeping stored exchanges intact.
    let ca = core.create_project_ca().unwrap();
    assert_eq!(ca.generation, 1);
    assert_eq!(core.exchange_count().unwrap(), 1);
    core.close_project().unwrap();

    // Restoring the v2 backup to a new destination yields a valid upgradeable project.
    let restore_dir = TempDir::new("v2-restore");
    let restored_path = restore_dir.join("restored.wbproj");
    fs::copy(&backup, &restored_path).unwrap();
    let restored = Project::open(&restored_path).unwrap();
    assert_eq!(restored.info().id.as_str(), v2_id);
    assert_eq!(restored.info().format_version, PROJECT_FORMAT_VERSION);
    assert_eq!(restored.exchange_count().unwrap(), 1);
    assert_eq!(restored.read_ca_identity().unwrap(), None);
}

#[test]
fn failed_v2_migration_rolls_back_and_preserves_recoverable_snapshot() {
    let dir = TempDir::new("v2-migration-fail");
    let path = dir.join("conflict-v2.wbproj");
    let _v2_id = create_v2_fixture_with_exchange(&path);

    // Inject a conflicting `project_ca` table so the v2 → v3 DDL fails atomically.
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE project_ca (legacy_marker TEXT NOT NULL);
             INSERT INTO project_ca VALUES ('keep-me');
             PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .unwrap();
    }

    let err = Project::open(&path).unwrap_err();
    let backup = match err {
        ProjectError::MigrationFailed {
            from,
            to,
            backup_path: Some(backup),
            ..
        } => {
            assert_eq!(from, 2);
            assert_eq!(to, PROJECT_FORMAT_VERSION);
            backup
        }
        other => panic!("expected MigrationFailed from v2, got {other:?}"),
    };
    assert!(backup.exists());
    assert!(is_user_private(&backup).unwrap());
    assert_eq!(sqlite_user_version(&path, None).unwrap(), 2);
}

#[test]
fn hollow_v3_database_missing_project_ca_is_refused_before_write() {
    let dir = TempDir::new("hollow-v3");
    let path = dir.join("hollow-v3.wbproj");
    let _id = create_v2_fixture_with_exchange(&path);
    // Bump user_version to 3 without creating `project_ca`.
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(&format!(
            "PRAGMA user_version = {PROJECT_FORMAT_VERSION};
             PRAGMA wal_checkpoint(TRUNCATE);"
        ))
        .unwrap();
    }
    let before = snapshot(&dir.0);
    assert_not_a_project(Project::open(&path));
    let after = snapshot(&dir.0);
    assert_eq!(after, before);
}

#[test]
fn restore_is_no_clobber_for_competing_publishers_sidecars_and_invalid_input() {
    let dir = TempDir::new("restore-race");
    share_directory(&dir.0);
    let project = Project::create(dir.join("source")).unwrap();
    let backup = dir.join("backup");
    project.open_reader().unwrap().backup_to(&backup).unwrap();
    let id = project.info().id.clone();
    project.close().unwrap();
    let target = dir.join("restored");
    let bad = dir.join("incomplete");
    fs::write(&bad, b"partial backup").unwrap();
    let before = snapshot(&dir.0);
    assert!(workbench_core::restore_backup(&bad, &target).is_err());
    assert_eq!(snapshot(&dir.0), before);

    for suffix in ["-wal", "-shm", "-journal", LOCK_SUFFIX] {
        let sentinel = with_suffix(&target, suffix);
        fs::write(&sentinel, b"keep").unwrap();
        let before = snapshot(&dir.0);
        assert!(matches!(
            workbench_core::restore_backup(&backup, &target),
            Err(ProjectError::AlreadyExists { .. })
        ));
        assert_eq!(snapshot(&dir.0), before);
        fs::remove_file(sentinel).unwrap();
    }

    let barrier = Barrier::new(2);
    std::thread::scope(|scope| {
        let run = || {
            barrier.wait();
            workbench_core::restore_backup(&backup, &target)
        };
        let other = scope.spawn(run);
        let a = run();
        let b = other.join().unwrap();
        assert!(matches!(
            (a, b),
            (Ok(()), Err(ProjectError::AlreadyExists { .. }))
                | (Err(ProjectError::AlreadyExists { .. }), Ok(()))
        ));
    });
    assert_eq!(fs::read(&backup).unwrap(), fs::read(&target).unwrap());
    assert!(is_user_private(&backup).unwrap());
    assert!(is_user_private(&target).unwrap());
    assert_eq!(Project::open(&target).unwrap().info().id, id);
}

#[test]
fn restore_rejects_a_sqlite_valid_file_with_an_unusable_project_schema() {
    let dir = TempDir::new("snapshot-schema");
    let project = Project::create(dir.join("source")).unwrap();
    let backup = dir.join("backup");
    project.open_reader().unwrap().backup_to(&backup).unwrap();
    let raw = Connection::open(&backup).unwrap();
    raw.execute_batch("ALTER TABLE connections RENAME COLUMN peer TO removed_peer")
        .unwrap();
    assert_eq!(
        raw.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
            .unwrap(),
        "ok"
    );
    drop(raw);
    let before = fs::read(&backup).unwrap();
    let target = dir.join("restored");
    assert!(matches!(
        workbench_core::restore_backup(&backup, &target),
        Err(ProjectError::NotAProject { .. })
    ));
    assert_eq!(fs::read(&backup).unwrap(), before);
    assert!(!target.exists());
}

// --- M3.1–M3.2 schema v3 upgrade fixtures (M4.1 adds annotations) ------------

/// Builds a genuine schema v3 project (from M3.1–M3.2, before
/// `exchange_annotations`) with one stored exchange.
fn create_v3_fixture_with_exchange(path: &Path) -> String {
    let id = create_v2_fixture_with_exchange(path);
    // Re-create the v3 `project_ca` table exactly as v3 builds wrote it.
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE project_ca (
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
         PRAGMA user_version = 3;
         PRAGMA wal_checkpoint(TRUNCATE);",
    )
    .unwrap();
    id
}

#[test]
fn schema_v3_fixture_upgrades_to_v4_with_recoverable_snapshot_and_takes_annotations() {
    let dir = TempDir::new("v3-upgrade");
    let path = dir.join("legacy-v3.wbproj");
    let v3_id = create_v3_fixture_with_exchange(&path);
    // An optional additive table installed by another v3-era feature (for
    // example saved history filters) must survive the upgrade unchanged.
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE additive_feature_marker (name TEXT NOT NULL) STRICT;
             INSERT INTO additive_feature_marker VALUES ('kept');
             PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .unwrap();
    }
    assert_eq!(header_u32(&path, 60), 3, "fixture starts at schema v3");

    let store = std::sync::Arc::new(workbench_core::MemoryCredentialStore::new());
    let mut core = WorkbenchCore::with_credential_store(store);
    let opened = core.open_project(&path).unwrap();
    assert_eq!(opened.id.as_str(), v3_id);
    assert_eq!(opened.format_version, PROJECT_FORMAT_VERSION);
    let backup = core
        .pre_upgrade_backup()
        .expect("v3 → v4 upgrade must create a recoverable snapshot")
        .to_path_buf();
    assert!(backup.to_string_lossy().ends_with(".v3.backup"));
    assert!(is_user_private(&backup).unwrap());
    assert_eq!(header_u32(&backup, 60), 3);

    let rows = core
        .list_exchanges(workbench_core::ListOrder::Ascending, None, None)
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].path, "/v2-preserved");
    let exchange = rows[0].id;
    assert_eq!(core.read_annotation(exchange).unwrap(), None);
    core.save_annotation(
        &opened.id,
        exchange,
        workbench_core::Annotation {
            color: Some(workbench_core::AnnotationColor::Yellow),
            note: "upgraded".into(),
        },
    )
    .unwrap();
    core.close_project().unwrap();

    // Reopening the upgraded project neither re-upgrades nor loses the note.
    let reopened = core.open_project(&path).unwrap();
    assert_eq!(reopened.format_version, PROJECT_FORMAT_VERSION);
    assert!(core.pre_upgrade_backup().is_none());
    assert_eq!(
        core.read_annotation(exchange)
            .unwrap()
            .unwrap()
            .annotation
            .note,
        "upgraded"
    );
    let detail = core.read_exchange(exchange).unwrap();
    assert_eq!(detail.request.headers.len(), 1);
    core.close_project().unwrap();

    let conn = Connection::open(&path).unwrap();
    let marker: String = conn
        .query_row("SELECT name FROM additive_feature_marker", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(marker, "kept", "additive tables survive v3 → v4");
}

#[test]
fn failed_v3_migration_rolls_back_and_preserves_recoverable_snapshot() {
    let dir = TempDir::new("v3-migration-fail");
    let path = dir.join("conflict-v3.wbproj");
    let _id = create_v3_fixture_with_exchange(&path);
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE exchange_annotations (legacy_marker TEXT NOT NULL);
             PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .unwrap();
    }
    match Project::open(&path).unwrap_err() {
        ProjectError::MigrationFailed {
            from,
            to,
            backup_path: Some(backup),
            ..
        } => {
            assert_eq!(from, 3);
            assert_eq!(to, PROJECT_FORMAT_VERSION);
            assert!(backup.exists());
        }
        other => panic!("expected MigrationFailed from v3, got {other:?}"),
    }
    assert_eq!(sqlite_user_version(&path, None).unwrap(), 3);
}

#[test]
fn hollow_v4_database_missing_annotations_is_refused_before_write() {
    let dir = TempDir::new("hollow-v4");
    let path = dir.join("hollow-v4.wbproj");
    let _id = create_v3_fixture_with_exchange(&path);
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "PRAGMA user_version = 4;
             PRAGMA wal_checkpoint(TRUNCATE);",
        )
        .unwrap();
    }
    let before = snapshot(&dir.0);
    assert_not_a_project(Project::open(&path));
    assert_eq!(snapshot(&dir.0), before);
}

// Written and cleanly closed by Project at c63b915 (schema v3, the first
// saved-filter commit of #19), before annotation storage existed. The source
// filter deliberately includes mixed case and outer spaces. The request has
// two three-byte binary chunks. Shared with the M4.1 qualification commit
// 0739b7a.
const SAVED_FILTER_V3: &[u8] = include_bytes!("fixtures/c63b915-saved-filter-v3.wbproj");

#[test]
fn v3_saved_filter_and_binary_request_survive_v4_upgrade() {
    let dir = TempDir::new("v3-saved-filter-upgrade");
    let path = dir.join("original.wbproj");
    fs::write(&path, SAVED_FILTER_V3).unwrap();
    assert_eq!(header_u32(&path, 60), 3);

    let mut project = Project::open(&path).unwrap();
    assert_eq!(project.info().format_version, PROJECT_FORMAT_VERSION);
    let pre_upgrade = project.pre_upgrade_backup().unwrap().to_path_buf();
    assert_eq!(header_u32(&pre_upgrade, 60), 3);
    let expected = workbench_core::project::SavedHistoryFilter {
        name: "IPv6 success".into(),
        query: "  HOST = [::1] And status = 200  ".into(),
        grammar_version: 1,
    };
    assert_eq!(
        project.saved_history_filters().unwrap(),
        std::slice::from_ref(&expected)
    );
    let exchange = project
        .list_exchanges(workbench_core::ListOrder::Ascending, None, None)
        .unwrap();
    assert_eq!(exchange.len(), 1);
    let detail = project.read_exchange(exchange[0].id).unwrap();
    assert_eq!(detail.summary.path, "/synthetic-v3");
    let body = detail.request.body.as_ref().unwrap().id;
    const BINARY: [u8; 6] = [0, 255, 65, 128, 0, 90];
    assert_eq!(project.read_body_range(body, 0, 64).unwrap().bytes, BINARY);

    // The upgraded exchange takes a note and color without touching either.
    let note = workbench_core::Annotation {
        color: Some(workbench_core::AnnotationColor::Blue),
        note: "binary request from the v3 core".into(),
    };
    project
        .write_annotation(detail.summary.id, &note)
        .unwrap()
        .expect("a non-empty annotation is stored");
    project.close().unwrap();

    let reopened = Project::open(&path).unwrap();
    assert!(reopened.pre_upgrade_backup().is_none());
    assert_eq!(reopened.saved_history_filters().unwrap(), [expected]);
    assert_eq!(reopened.read_exchange(detail.summary.id).unwrap(), detail);
    assert_eq!(reopened.read_body_range(body, 0, 64).unwrap().bytes, BINARY);
    assert_eq!(
        reopened
            .read_annotation(detail.summary.id)
            .unwrap()
            .unwrap()
            .annotation,
        note
    );
}

#[test]
fn saved_filters_persist_original_text_and_version_after_reopen() {
    use workbench_core::browse::HISTORY_FILTER_GRAMMAR_VERSION;
    use workbench_core::project::SavedFilterError;

    let dir = TempDir::new("saved-filter-reopen");
    let path = dir.join("saved.wbproj");
    let project = Project::create(&path).unwrap();
    let version = project.info().format_version;
    project.close().unwrap();
    let raw = rusqlite::Connection::open(&path).unwrap();
    raw.execute_batch("DROP TABLE saved_history_filters")
        .unwrap();
    drop(raw);

    let mut project = Project::open(&path).unwrap();
    assert_eq!(project.info().format_version, version);
    assert!(project.saved_history_filters().unwrap().is_empty());
    assert!(matches!(
        project.save_history_filter(" ", "method=GET"),
        Err(SavedFilterError::EmptyName)
    ));
    assert!(matches!(
        project.save_history_filter("empty", " "),
        Err(SavedFilterError::EmptyQuery)
    ));
    assert!(
        matches!(project.save_history_filter("invalid", "host=localhost:80"), Err(SavedFilterError::InvalidQuery(error)) if error.offset == 14)
    );
    let text = "  HOST = [::1] And status = 200  ";
    let entry = project
        .save_history_filter("  IPv6 success  ", text)
        .unwrap();
    assert_eq!(entry.name, "IPv6 success");
    assert_eq!(entry.query, text);
    assert_eq!(entry.grammar_version, HISTORY_FILTER_GRAMMAR_VERSION);
    assert!(matches!(
        project.save_history_filter("IPv6 success", "status=500"),
        Err(SavedFilterError::DuplicateName)
    ));
    project.close().unwrap();

    let mut project = Project::open(&path).unwrap();
    assert_eq!(project.saved_history_filters().unwrap(), [entry]);
    project.remove_history_filter("IPv6 success").unwrap();
    assert!(matches!(
        project.remove_history_filter("IPv6 success"),
        Err(SavedFilterError::Missing)
    ));
    project.close().unwrap();
    assert!(
        Project::open(path)
            .unwrap()
            .saved_history_filters()
            .unwrap()
            .is_empty()
    );
}

#[test]
fn v4_backup_and_restore_refuse_missing_or_malformed_annotation_tables() {
    for (case, damage) in [
        ("missing", "DROP TABLE exchange_annotations"),
        (
            "renamed-note",
            "ALTER TABLE exchange_annotations RENAME COLUMN note TO lost_note",
        ),
        (
            "missing-key",
            "ALTER TABLE exchange_annotations RENAME TO old_annotations;
                         CREATE TABLE exchange_annotations (exchange_id INTEGER, color TEXT,
                             note TEXT NOT NULL, updated_at_ms INTEGER NOT NULL) STRICT;
                         DROP TABLE old_annotations",
        ),
    ] {
        let dir = TempDir::new(case);
        let source = dir.join("source");
        let project = Project::create(&source).unwrap();
        let standalone = dir.join("standalone");
        let reader = project.open_reader().unwrap();
        reader.backup_to(&standalone).unwrap();

        // Both files remain physically valid SQLite databases. One source
        // stays open in WAL mode; the other is a standalone restore input.
        for path in [&source, &standalone] {
            let db = Connection::open(path).unwrap();
            db.execute_batch(damage).unwrap();
            assert_eq!(
                db.query_row("PRAGMA integrity_check", [], |r| r.get::<_, String>(0))
                    .unwrap(),
                "ok"
            );
        }
        let new_backup = dir.join("new-backup");
        let restored = dir.join("restored");
        let before = fs::read(&standalone).unwrap();
        let backup_result = reader.backup_to(&new_backup);
        let restore_result = workbench_core::restore_backup(&standalone, &restored);
        assert!(
            matches!(backup_result, Err(ProjectError::NotAProject { .. })),
            "{case}: {backup_result:?}"
        );
        assert!(
            matches!(restore_result, Err(ProjectError::NotAProject { .. })),
            "{case}: {restore_result:?}"
        );
        assert!(
            !new_backup.exists() && !restored.exists(),
            "{case} was published"
        );
        assert_eq!(fs::read(&standalone).unwrap(), before);
    }
}
