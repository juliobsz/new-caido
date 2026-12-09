//! M4.1 acceptance: exchange notes and colors are written through project-bound
//! core operations acknowledged after SQLite commit, survive close and reopen,
//! leave capture evidence untouched, report failures without being written,
//! and are never attributed to a project that is no longer open.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::{env, fs, process};

use rusqlite::Connection;
use workbench_core::{
    Annotation, AnnotationColor, CaptureConfig, CoreNotification, ExchangeId, FinishExchange,
    FinishMessage, HeaderFidelity, HeaderField, MAX_ANNOTATION_NOTE_BYTES, MemoryCredentialStore,
    NewBody, NewRequest, PROJECT_FORMAT_VERSION, Project, ProjectAction, ProjectError,
    WorkbenchCore,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = env::temp_dir().join(format!(
            "wb-m41-annot-{tag}-{}-{}",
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

fn new_core() -> WorkbenchCore {
    WorkbenchCore::with_credential_store(Arc::new(MemoryCredentialStore::new()))
}

/// Records one complete exchange with a small binary request body.
fn record_exchange(core: &mut WorkbenchCore, path: &str) -> ExchangeId {
    let started = core
        .begin_exchange(&NewRequest {
            connection_id: None,
            stream_id: None,
            method: "POST".into(),
            authority: "example.test".into(),
            path: path.into(),
            protocol_version: "HTTP/1.1".into(),
            started_at_ms: 1_700_000_000_000,
            fidelity: HeaderFidelity::ParsedFields,
            headers: vec![HeaderField::text("X-Evidence", "keep")],
            body: Some(NewBody::new(
                workbench_core::BodyCaptureLayer::PostTransferPreContentDecode,
            )),
        })
        .unwrap();
    core.append_body_bytes(started.request_body_id.unwrap(), &[0x00, 0xff, 0x41, 0x00])
        .unwrap();
    core.finish_message(started.request_revision_id, &FinishMessage::complete())
        .unwrap();
    core.finish_exchange(
        started.exchange_id,
        &FinishExchange::complete(Some(1_700_000_000_005), Some(5)),
    )
    .unwrap();
    started.exchange_id
}

/// Every evidence row, in a stable order, for byte-for-byte comparison.
fn evidence_dump(path: &Path) -> Vec<String> {
    let conn = Connection::open(path).unwrap();
    let mut out = Vec::new();
    for (table, order) in [
        ("connections", "id"),
        ("exchanges", "id"),
        ("message_revisions", "id"),
        ("message_headers", "revision_id, position"),
        ("bodies", "id"),
        ("body_chunks", "body_id, offset"),
        ("project", "singleton"),
        ("project_state", "singleton"),
    ] {
        let mut stmt = conn
            .prepare(&format!("SELECT * FROM {table} ORDER BY {order}"))
            .unwrap();
        let columns = stmt.column_count();
        let mut rows = stmt.query([]).unwrap();
        while let Some(row) = rows.next().unwrap() {
            let mut line = format!("{table}:");
            for i in 0..columns {
                let value: rusqlite::types::Value = row.get(i).unwrap();
                line.push_str(&format!(" {value:?}"));
            }
            out.push(line);
        }
    }
    out
}

fn annotation(color: Option<AnnotationColor>, note: &str) -> Annotation {
    Annotation {
        color,
        note: note.to_string(),
    }
}

#[test]
fn notes_and_colors_survive_close_and_reopen_without_touching_evidence() {
    let dir = TempDir::new("reopen");
    let path = dir.join("annotated.wbproj");
    let mut core = new_core();
    let info = core.create_project(&path).unwrap();
    assert_eq!(info.format_version, PROJECT_FORMAT_VERSION);
    let first = record_exchange(&mut core, "/first");
    let second = record_exchange(&mut core, "/second");
    core.close_project().unwrap();
    let evidence_before = evidence_dump(&path);

    core.open_project(&path).unwrap();
    core.drain_notifications();
    let note = "Login form posts the token here.\nSecond line · ünïcode";
    let saved = core
        .save_annotation(
            &info.id,
            first,
            annotation(Some(AnnotationColor::Orange), note),
        )
        .unwrap();
    assert_eq!(saved.project_id, info.id);
    assert_eq!(saved.exchange_id, first);
    let stored = saved.stored.expect("a non-empty annotation is stored");
    assert_eq!(stored.annotation.note, note);
    assert!(core.drain_notifications().notifications.contains(
        &CoreNotification::AnnotationUpdated {
            project_id: info.id.clone(),
            exchange_id: first,
        }
    ));

    // Edit replaces; a color alone is a valid annotation.
    core.save_annotation(
        &info.id,
        first,
        annotation(Some(AnnotationColor::Green), "edited"),
    )
    .unwrap();
    core.save_annotation(
        &info.id,
        second,
        annotation(Some(AnnotationColor::Blue), ""),
    )
    .unwrap();
    // The acknowledgement means the commit is visible to a separate reader.
    let reader = core.open_reader().unwrap();
    assert_eq!(
        reader.read_annotation(first).unwrap().unwrap().annotation,
        annotation(Some(AnnotationColor::Green), "edited")
    );
    reader.close().unwrap();
    core.close_project().unwrap();

    assert_eq!(
        evidence_dump(&path),
        evidence_before,
        "annotations never change captured evidence"
    );

    let mut reopened = new_core();
    reopened.open_project(&path).unwrap();
    assert_eq!(
        reopened.read_annotation(first).unwrap().unwrap().annotation,
        annotation(Some(AnnotationColor::Green), "edited")
    );
    assert_eq!(
        reopened
            .read_annotation(second)
            .unwrap()
            .unwrap()
            .annotation,
        annotation(Some(AnnotationColor::Blue), "")
    );
    reopened.close_project().unwrap();

    let project = Project::open(&path).unwrap();
    assert_eq!(
        project
            .read_annotation(second)
            .unwrap()
            .unwrap()
            .annotation
            .color,
        Some(AnnotationColor::Blue)
    );
}

#[test]
fn removing_an_annotation_persists_after_reopen() {
    let dir = TempDir::new("remove");
    let path = dir.join("remove.wbproj");
    let mut core = new_core();
    let info = core.create_project(&path).unwrap();
    let id = record_exchange(&mut core, "/remove");
    core.save_annotation(&info.id, id, annotation(Some(AnnotationColor::Red), "temp"))
        .unwrap();
    // Whitespace with no color counts as empty and removes the row.
    let removed = core
        .save_annotation(&info.id, id, annotation(None, "  \n\t"))
        .unwrap();
    assert_eq!(removed.stored, None);
    assert_eq!(core.read_annotation(id).unwrap(), None);
    core.close_project().unwrap();

    core.open_project(&path).unwrap();
    assert_eq!(core.read_annotation(id).unwrap(), None);
    // Removing again is a committed no-op.
    assert_eq!(
        core.save_annotation(&info.id, id, Annotation::default())
            .unwrap()
            .stored,
        None
    );
}

// The fault hook exists only with `test-faults`; the workspace test run
// enables it through the desktop crate's dev-dependency.
#[cfg(feature = "test-faults")]
#[test]
fn failed_save_reports_the_error_and_writes_nothing_then_retry_succeeds() {
    let dir = TempDir::new("failure");
    let path = dir.join("failure.wbproj");
    let mut core = new_core();
    let info = core.create_project(&path).unwrap();
    let id = record_exchange(&mut core, "/fail");
    core.save_annotation(&info.id, id, annotation(None, "committed"))
        .unwrap();

    core.fail_next_annotation_save_for_test();
    let err = core
        .save_annotation(
            &info.id,
            id,
            annotation(Some(AnnotationColor::Red), "draft"),
        )
        .unwrap_err();
    assert!(
        matches!(err, ProjectError::Storage { .. }),
        "a genuine SQLite refusal: {err:?}"
    );
    let status = core.snapshot().status_line;
    assert!(
        status.contains("Could not save the annotation"),
        "status explains the failure: {status}"
    );
    assert_eq!(
        core.read_annotation(id).unwrap().unwrap().annotation,
        annotation(None, "committed"),
        "a failed save leaves the committed annotation"
    );
    assert!(!core.annotation_busy());

    core.save_annotation(
        &info.id,
        id,
        annotation(Some(AnnotationColor::Red), "draft"),
    )
    .unwrap();
    core.close_project().unwrap();
    core.open_project(&path).unwrap();
    assert_eq!(
        core.read_annotation(id).unwrap().unwrap().annotation,
        annotation(Some(AnnotationColor::Red), "draft")
    );
}

#[test]
fn invalid_targets_are_refused_before_writing() {
    let dir = TempDir::new("invalid");
    let path = dir.join("invalid.wbproj");
    let mut core = new_core();
    let info = core.create_project(&path).unwrap();
    let id = record_exchange(&mut core, "/valid");

    // An ID that exists in another project names no exchange here.
    let other_path = dir.join("other.wbproj");
    let mut other = core_with_exchanges(&other_path, 3);
    let foreign = other.pop().unwrap();
    assert!(foreign.as_i64() > id.as_i64());
    let err = core
        .save_annotation(&info.id, foreign, annotation(None, "nowhere"))
        .unwrap_err();
    assert!(
        matches!(
            err,
            ProjectError::RecordNotFound {
                kind: "exchange",
                ..
            }
        ),
        "{err:?}"
    );

    let too_long = "x".repeat(MAX_ANNOTATION_NOTE_BYTES + 1);
    let err = core
        .save_annotation(&info.id, id, annotation(None, &too_long))
        .unwrap_err();
    assert!(
        matches!(err, ProjectError::InvalidArgument { .. }),
        "{err:?}"
    );
    // Exactly at the limit is accepted.
    core.save_annotation(
        &info.id,
        id,
        annotation(None, &"y".repeat(MAX_ANNOTATION_NOTE_BYTES)),
    )
    .unwrap();
}

/// Creates a closed project holding `count` exchanges and returns their IDs.
fn core_with_exchanges(path: &Path, count: usize) -> Vec<ExchangeId> {
    let mut core = new_core();
    core.create_project(path).unwrap();
    let ids = (0..count)
        .map(|i| record_exchange(&mut core, &format!("/other/{i}")))
        .collect();
    core.close_project().unwrap();
    ids
}

#[test]
fn saves_are_bound_to_the_open_project() {
    let dir = TempDir::new("bound");
    let path_a = dir.join("a.wbproj");
    let path_b = dir.join("b.wbproj");
    let mut core = new_core();
    let a = core.create_project(&path_a).unwrap();
    let a_exchange = record_exchange(&mut core, "/a");

    // A job begun for A whose project closes before it runs writes nothing.
    let job = core
        .begin_save_annotation(&a.id, a_exchange, annotation(None, "late for A"))
        .unwrap();
    let project_job = core
        .begin_project_job(ProjectAction::Create(path_b.clone()))
        .unwrap();
    // The A-bound save is refused while the switch is running.
    assert!(matches!(
        core.begin_save_annotation(&a.id, a_exchange, annotation(None, "again")),
        Err(ProjectError::ProjectChanged { .. })
    ));
    let switched = project_job.run();
    let outcome = job.run();
    assert_eq!(outcome.project_id(), &a.id);
    let b = core.finish_project_job(switched).unwrap().unwrap();
    let err = core.finish_save_annotation(outcome).unwrap_err();
    assert!(
        matches!(&err, ProjectError::ProjectChanged { expected } if *expected == a.id),
        "{err:?}"
    );

    // B's first exchange has the same project-local ID as A's.
    let b_exchange = record_exchange(&mut core, "/b");
    assert_eq!(b_exchange, a_exchange);
    assert_eq!(core.read_annotation(b_exchange).unwrap(), None);
    // A save naming A is never applied to B.
    assert!(matches!(
        core.save_annotation(&a.id, b_exchange, annotation(None, "for A")),
        Err(ProjectError::ProjectChanged { .. })
    ));
    assert_eq!(core.read_annotation(b_exchange).unwrap(), None);
    core.save_annotation(&b.id, b_exchange, annotation(None, "for B"))
        .unwrap();
    core.close_project().unwrap();

    assert!(matches!(
        core.save_annotation(&b.id, b_exchange, annotation(None, "closed")),
        Err(ProjectError::ProjectChanged { .. })
    ));

    let project_a = Project::open(&path_a).unwrap();
    assert_eq!(project_a.read_annotation(a_exchange).unwrap(), None);
    project_a.close().unwrap();
    let project_b = Project::open(&path_b).unwrap();
    assert_eq!(
        project_b
            .read_annotation(b_exchange)
            .unwrap()
            .unwrap()
            .annotation
            .note,
        "for B"
    );
}

#[test]
fn one_save_runs_at_a_time() {
    let dir = TempDir::new("serial");
    let path = dir.join("serial.wbproj");
    let mut core = new_core();
    let info = core.create_project(&path).unwrap();
    let id = record_exchange(&mut core, "/serial");
    let job = core
        .begin_save_annotation(&info.id, id, annotation(None, "first"))
        .unwrap();
    assert!(core.annotation_busy());
    assert!(matches!(
        core.begin_save_annotation(&info.id, id, annotation(None, "second")),
        Err(ProjectError::ActionInProgress { .. })
    ));
    core.finish_save_annotation(job.run()).unwrap();
    core.save_annotation(&info.id, id, annotation(None, "second"))
        .unwrap();
    assert_eq!(
        core.read_annotation(id).unwrap().unwrap().annotation.note,
        "second"
    );
}

#[test]
fn notes_save_while_capture_is_listening() {
    let dir = TempDir::new("capture");
    let path = dir.join("capture.wbproj");
    let mut core = new_core();
    let info = core.create_project(&path).unwrap();
    let id = record_exchange(&mut core, "/before-capture");
    core.start_capture(CaptureConfig::loopback(0)).unwrap();

    let saved = core
        .save_annotation(
            &info.id,
            id,
            annotation(Some(AnnotationColor::Purple), "live"),
        )
        .unwrap();
    assert!(saved.stored.is_some());
    assert_eq!(
        core.read_annotation(id).unwrap().unwrap().annotation.note,
        "live"
    );

    let report = core.stop_capture().unwrap().unwrap();
    assert!(report.is_clean(), "{report:?}");
    core.close_project().unwrap();
    core.open_project(&path).unwrap();
    assert_eq!(
        core.read_annotation(id).unwrap().unwrap().annotation,
        annotation(Some(AnnotationColor::Purple), "live")
    );
}
