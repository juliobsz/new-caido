//! Scope rules written by the #22 core into a schema v3 project keep their
//! IDs, kinds, patterns, creation times and labels through the v4 upgrade
//! and reopen, next to notes and saved filters, with capture evidence
//! unchanged. A v3 project from before scope rules gains an empty table the
//! same way. Backup and restore are covered with the snapshot feature.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::{env, fs, process};

use rusqlite::{Connection, OpenFlags};
use workbench_core::browse::{Accepted, BrowseSession, HistoryFilter};
use workbench_core::project::SavedHistoryFilter;
use workbench_core::{
    Annotation, AnnotationColor, ListOrder, PROJECT_FORMAT_VERSION, Project, ScopeError, ScopeKind,
    ScopeLabel, WorkbenchCore,
};

// Written and cleanly closed by WorkbenchCore at #22 head 6a29587 (schema v3),
// before rule IDs were made non-reusable: its `scope_rules` table has no
// AUTOINCREMENT. Five exchanges with binary request and response bodies
// (request bodies in three-byte chunks) and scope rules added, changed and
// removed, so rule 3 changed kind and pattern and rule 5 was removed. That
// removal left no record in this pre-fix file and cannot be reconstructed;
// the test only requires that no ID is reissued after the upgrade.
const SCOPE_RULES_V3: &[u8] = include_bytes!("fixtures/6a29587-scope-rules-v3.wbproj");
const SCOPE_PROJECT_ID: &str = "f405ed79c0ca2d9d2de81fc4a0894e02";

// Written by Project at c63b915 (schema v3) before scope rules existed.
const SAVED_FILTER_V3: &[u8] = include_bytes!("fixtures/c63b915-saved-filter-v3.wbproj");

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = env::temp_dir().join(format!(
            "wb-scope-v4-{tag}-{}-{}",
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

fn header_u32(path: &Path, offset: usize) -> u32 {
    let bytes = fs::read(path).unwrap();
    u32::from_be_bytes(bytes[offset..offset + 4].try_into().unwrap())
}

/// Whether the stored scope table issues IDs with a high-water mark.
fn scope_ids_are_non_reusable(path: &Path) -> bool {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let ddl: String = conn
        .query_row(
            "SELECT sql FROM sqlite_schema WHERE type = 'table' AND name = 'scope_rules'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    ddl.to_ascii_uppercase().contains("AUTOINCREMENT")
}

/// Every capture evidence row, sorted, for before/after comparison.
fn evidence(path: &Path) -> Vec<String> {
    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let mut out = Vec::new();
    for table in [
        "project",
        "connections",
        "exchanges",
        "message_revisions",
        "message_headers",
        "bodies",
        "body_chunks",
    ] {
        let mut stmt = conn.prepare(&format!("SELECT * FROM {table}")).unwrap();
        let cols = stmt.column_count();
        let mut rows: Vec<String> = stmt
            .query_map([], |row| {
                let mut line = format!("{table}:");
                for i in 0..cols {
                    let v: rusqlite::types::Value = row.get(i)?;
                    line.push_str(&format!("{v:?}|"));
                }
                Ok(line)
            })
            .unwrap()
            .map(Result::unwrap)
            .collect();
        rows.sort();
        out.extend(rows);
    }
    out
}

type RuleRow = (i64, ScopeKind, String, i64);

/// The rules exactly as #22 reported them when it wrote the fixture.
fn fixture_rules() -> Vec<RuleRow> {
    vec![
        (1, ScopeKind::In, "*.example.test".into(), 1_796_906_638_420),
        (
            2,
            ScopeKind::Out,
            "app.example.test/logout".into(),
            1_796_906_638_421,
        ),
        (
            3,
            ScopeKind::Out,
            "cdn.example.test:443".into(),
            1_796_906_638_422,
        ),
        (
            4,
            ScopeKind::In,
            "[::1]:8443/api/".into(),
            1_796_906_638_422,
        ),
    ]
}

fn rules(core: &WorkbenchCore) -> Vec<RuleRow> {
    core.scope_rules()
        .unwrap()
        .rules()
        .iter()
        .map(|r| {
            (
                r.id.as_i64(),
                r.kind,
                r.pattern.to_string(),
                r.created_at_ms,
            )
        })
        .collect()
}

/// Labels of the rows a history filter keeps, newest first, from summaries
/// only.
fn labels(core: &WorkbenchCore, query: &str) -> Vec<(String, ScopeLabel)> {
    let rules = core.scope_rules().unwrap();
    let reader = core.open_reader().unwrap();
    let id = core.project_info().unwrap().id.clone();
    let mut session = BrowseSession::with_filter(1, id, 10, HistoryFilter::parse(query).unwrap());
    while let Some(request) = session.next_page_request() {
        let result = request.run(&reader);
        assert_eq!(session.accept_page(request, result), Accepted::Applied);
    }
    let stats = reader.read_stats();
    assert_eq!(
        (
            stats.detail_reads,
            stats.body_range_reads,
            stats.body_chunk_rows,
            stats.body_bytes
        ),
        (0, 0, 0, 0),
        "labelling must not read details or bodies"
    );
    (0..session.row_count())
        .map(|i| {
            let s = session.row(i).unwrap();
            (
                format!("{}{}", s.authority, s.path),
                rules.classify_summary(s),
            )
        })
        .collect()
}

/// Every fixture exchange, newest first.
fn fixture_labels() -> Vec<(String, ScopeLabel)> {
    vec![
        ("other.test/".into(), ScopeLabel::Unlabelled),
        ("[::1]:8443/api/v1?q=1".into(), ScopeLabel::In),
        ("cdn.example.test:443/a.js".into(), ScopeLabel::Out),
        (
            "app.example.test:8080/logout?next=/".into(),
            ScopeLabel::Out,
        ),
        ("app.example.test/home".into(), ScopeLabel::In),
    ]
}

/// The oldest exchange's binary request and response bodies.
fn first_bodies(project: &Project) -> (Vec<u8>, Vec<u8>) {
    let first = project
        .list_exchanges(ListOrder::Ascending, Some(1), None)
        .unwrap()
        .remove(0);
    let detail = project.read_exchange(first.id).unwrap();
    let read = |id| project.read_body_range(id, 0, 64).unwrap().bytes;
    (
        read(detail.request.body.unwrap().id),
        read(detail.response.unwrap().body.unwrap().id),
    )
}

#[test]
fn v3_scope_rules_survive_v4_upgrade_and_reopen_with_notes_and_saved_filters() {
    let dir = TempDir::new("rules");
    let original = dir.join("original.wbproj");
    fs::write(&original, SCOPE_RULES_V3).unwrap();
    assert_eq!(header_u32(&original, 60), 3);
    let baseline_copy = dir.join("baseline.wbproj");
    fs::write(&baseline_copy, SCOPE_RULES_V3).unwrap();
    assert!(!scope_ids_are_non_reusable(&baseline_copy), "pre-fix input");
    let baseline = evidence(&baseline_copy);
    assert!(baseline.iter().any(|row| row.starts_with("body_chunks:")));

    // The v4 upgrade keeps the scope table and every rule unchanged, and
    // rebuilds the table so IDs are never reissued.
    let mut core = WorkbenchCore::new();
    let info = core.open_project(&original).unwrap();
    assert_eq!(info.format_version, PROJECT_FORMAT_VERSION);
    assert_eq!(info.format_version, 4);
    assert_eq!(info.id.as_str(), SCOPE_PROJECT_ID);
    let pre_upgrade = core.pre_upgrade_backup().unwrap().to_path_buf();
    assert_eq!(header_u32(&pre_upgrade, 60), 3);
    assert_eq!(rules(&core), fixture_rules());
    assert_eq!(labels(&core, "method = POST"), fixture_labels());
    core.close_project().unwrap();
    assert_eq!(evidence(&original), baseline, "upgrade changed evidence");
    assert!(scope_ids_are_non_reusable(&original));

    // Notes and a saved filter next to the rules, written by the v4 core.
    let mut project = Project::open(&original).unwrap();
    assert!(project.pre_upgrade_backup().is_none());
    assert_eq!(
        first_bodies(&project),
        (vec![0, 255, 65, 128, 0, 90], vec![1, 0, 254])
    );
    let first = project
        .list_exchanges(ListOrder::Ascending, Some(1), None)
        .unwrap()
        .remove(0)
        .id;
    let note = Annotation {
        color: Some(AnnotationColor::Purple),
        note: "binary login probe".into(),
    };
    project.write_annotation(first, &note).unwrap();
    let filter = project
        .save_history_filter("Example app", " host = app.example.test ")
        .unwrap();
    project.close().unwrap();

    // After the upgrade, a removed rule's ID is never issued again and a
    // stale change through it reports the rule as missing.
    let info = core.open_project(&original).unwrap();
    let removed = core
        .add_scope_rule(&info.id, ScopeKind::In, "removed.test")
        .unwrap();
    assert!(
        removed.id.as_i64() > 4,
        "new rules follow the highest live ID"
    );
    core.remove_scope_rule(&info.id, removed.id).unwrap();
    let late = core
        .add_scope_rule(&info.id, ScopeKind::Out, "other.test")
        .unwrap();
    assert!(late.id > removed.id, "a removed rule ID was issued again");
    assert!(matches!(
        core.update_scope_rule(&info.id, removed.id, ScopeKind::In, "x.test")
            .unwrap_err(),
        ScopeError::Missing(id) if id == removed.id
    ));
    core.close_project().unwrap();

    // Reopen: rules, labels under the saved filter, the note and the
    // evidence are all intact.
    for _ in 0..2 {
        core.open_project(&original).unwrap();
        assert!(core.pre_upgrade_backup().is_none());
        let stored = rules(&core);
        assert_eq!(stored[..4], fixture_rules()[..]);
        assert_eq!(
            stored.get(4).map(|r| (r.0, r.1, r.2.as_str())),
            Some((late.id.as_i64(), ScopeKind::Out, "other.test"))
        );
        assert_eq!(
            core.saved_history_filters().unwrap(),
            std::slice::from_ref(&filter)
        );
        // The host filter ignores the port; out wins on the logout path.
        assert_eq!(
            labels(&core, &filter.query),
            vec![
                (
                    "app.example.test:8080/logout?next=/".into(),
                    ScopeLabel::Out
                ),
                ("app.example.test/home".into(), ScopeLabel::In),
            ]
        );
        assert_eq!(labels(&core, "host = other.test")[0].1, ScopeLabel::Out);
        assert_eq!(
            core.read_annotation(first).unwrap().unwrap().annotation,
            note
        );
        core.close_project().unwrap();
        assert_eq!(evidence(&original), baseline, "reopen changed evidence");
    }
}

#[test]
fn v3_project_without_scope_table_gains_it_through_the_v4_upgrade() {
    let dir = TempDir::new("no-table");
    let original = dir.join("original.wbproj");
    fs::write(&original, SAVED_FILTER_V3).unwrap();
    assert_eq!(header_u32(&original, 60), 3);
    let baseline_copy = dir.join("baseline.wbproj");
    fs::write(&baseline_copy, SAVED_FILTER_V3).unwrap();
    {
        let conn =
            Connection::open_with_flags(&baseline_copy, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let has: bool = conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE name = 'scope_rules')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!has, "the c63b915 fixture predates scope rules");
    }
    let baseline = evidence(&baseline_copy);
    let expected_filter = SavedHistoryFilter {
        name: "IPv6 success".into(),
        query: "  HOST = [::1] And status = 200  ".into(),
        grammar_version: 1,
    };

    let mut core = WorkbenchCore::new();
    let info = core.open_project(&original).unwrap();
    assert_eq!(info.format_version, 4);
    assert!(core.scope_rules().unwrap().is_empty());
    assert_eq!(
        core.saved_history_filters().unwrap(),
        std::slice::from_ref(&expected_filter)
    );
    let rule = core
        .add_scope_rule(&info.id, ScopeKind::In, "[::1]")
        .unwrap();
    // The fixture's one exchange (POST [::1]/synthetic-v3) has no response,
    // so the saved status = 200 filter keeps no rows; label it by host.
    let labelled: Vec<_> = labels(&core, "host = [::1]")
        .into_iter()
        .map(|(_, l)| l)
        .collect();
    assert_eq!(labelled, [ScopeLabel::In]);
    core.close_project().unwrap();
    assert!(scope_ids_are_non_reusable(&original));
    assert_eq!(evidence(&original), baseline);

    core.open_project(&original).unwrap();
    let stored = core.scope_rules().unwrap();
    assert_eq!(stored.rules().len(), 1);
    assert_eq!(
        (stored.rules()[0].id, stored.rules()[0].kind),
        (rule.id, ScopeKind::In)
    );
    assert_eq!(
        core.saved_history_filters().unwrap(),
        std::slice::from_ref(&expected_filter)
    );
    core.close_project().unwrap();
}
