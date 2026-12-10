//! M4.1 scope labels: per-project in/out rules for hosts and URLs persist
//! across close and reopen, stay bound to their project when switching,
//! label summaries with out-wins precedence without reading bodies, can be
//! edited while capture holds the project writer, and never modify captured
//! evidence.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::{env, fs, process};

use rusqlite::{Connection, OpenFlags};
use workbench_core::{
    BodyCaptureLayer, CaptureConfig, CoreNotification, FinishExchange, FinishMessage,
    HeaderFidelity, HeaderField, ListOrder, NewBody, NewRequest, NewResponse,
    PROJECT_FORMAT_VERSION, ScopeError, ScopeKind, ScopeLabel, ScopeRules, WorkbenchCore,
};

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = env::temp_dir().join(format!(
            "wb-m41-scope-{tag}-{}-{}",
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

fn store(core: &mut WorkbenchCore, authority: &str, path: &str, body: &[u8]) {
    let started = core
        .begin_exchange(&NewRequest {
            connection_id: None,
            stream_id: None,
            method: "GET".to_string(),
            authority: authority.to_string(),
            path: path.to_string(),
            protocol_version: "HTTP/1.1".to_string(),
            headers: vec![HeaderField::text("Host", authority)],
            fidelity: HeaderFidelity::ParsedFields,
            started_at_ms: 1,
            body: None,
        })
        .unwrap();
    core.finish_message(started.request_revision_id, &FinishMessage::complete())
        .unwrap();
    let resp = core
        .begin_response(
            started.exchange_id,
            &NewResponse {
                status_code: 200,
                reason_phrase: Some("OK".to_string()),
                protocol_version: "HTTP/1.1".to_string(),
                headers: vec![HeaderField::text(
                    "Content-Type",
                    "application/octet-stream",
                )],
                fidelity: HeaderFidelity::ParsedFields,
                recorded_at_ms: 2,
                body: Some(NewBody::new(BodyCaptureLayer::SyntheticUnframed)),
            },
        )
        .unwrap();
    core.append_body_bytes(resp.body_id.unwrap(), body).unwrap();
    core.finish_message(resp.revision_id, &FinishMessage::complete())
        .unwrap();
    core.finish_exchange(
        started.exchange_id,
        &FinishExchange::complete(Some(3), Some(2)),
    )
    .unwrap();
}

/// Every evidence row of the project, as text, for before/after comparison.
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
        let rows = stmt
            .query_map([], |row| {
                let mut line = format!("{table}:");
                for i in 0..cols {
                    let v: rusqlite::types::Value = row.get(i)?;
                    line.push_str(&format!("{v:?}|"));
                }
                Ok(line)
            })
            .unwrap();
        let mut lines: Vec<String> = rows.map(Result::unwrap).collect();
        lines.sort();
        out.extend(lines);
    }
    out
}

fn labels(core: &WorkbenchCore, rules: &ScopeRules) -> Vec<(String, ScopeLabel)> {
    let mut summaries = core
        .list_exchanges(ListOrder::Ascending, None, None)
        .unwrap();
    summaries.sort_by_key(|s| s.seq);
    summaries
        .iter()
        .map(|s| {
            (
                format!("{}{}", s.authority, s.path),
                rules.classify_summary(s),
            )
        })
        .collect()
}

#[test]
fn rules_persist_reopen_and_label_summaries_without_touching_evidence() {
    let dir = TempDir::new("persist");
    let path = dir.join("scope.wbproj");
    let mut core = WorkbenchCore::new();
    let info = core.create_project(&path).unwrap();
    assert!(core.scope_rules().unwrap().is_empty());

    store(&mut core, "app.example.com", "/", b"\x00\xffone");
    store(&mut core, "app.example.com", "/logout?next=/", b"two");
    store(&mut core, "cdn.example.com:443", "/a.js", b"three");
    store(&mut core, "other.org", "/", b"four");
    let before = {
        core.close_project().unwrap();
        let rows = evidence(&path);
        core.open_project(&path).unwrap();
        rows
    };
    core.drain_notifications();

    let wild = core
        .add_scope_rule(&info.id, ScopeKind::In, " *.Example.com ")
        .unwrap();
    assert_eq!(wild.pattern.to_string(), "*.example.com");
    let logout = core
        .add_scope_rule(&info.id, ScopeKind::Out, "app.example.com/logout")
        .unwrap();
    let cdn = core
        .add_scope_rule(&info.id, ScopeKind::In, "cdn.example.com")
        .unwrap();
    let notes = core.drain_notifications().notifications;
    assert_eq!(
        notes
            .iter()
            .filter(|n| matches!(n, CoreNotification::ScopeUpdated { project_id } if *project_id == info.id))
            .count(),
        3
    );

    // Duplicate canonical pattern and invalid input are refused, nothing written.
    let dup = core
        .add_scope_rule(&info.id, ScopeKind::Out, "*.EXAMPLE.com")
        .unwrap_err();
    assert!(
        matches!(dup, ScopeError::Duplicate { existing, kind: ScopeKind::In } if existing == wild.id)
    );
    let bad = core
        .add_scope_rule(&info.id, ScopeKind::In, "https://example.com")
        .unwrap_err();
    assert!(matches!(bad, ScopeError::InvalidPattern(_)), "{bad}");
    assert!(core.drain_notifications().notifications.is_empty());
    assert_eq!(core.scope_rules().unwrap().rules().len(), 3);

    let rules = core.scope_rules().unwrap();
    assert_eq!(
        labels(&core, &rules),
        vec![
            ("app.example.com/".into(), ScopeLabel::In),
            ("app.example.com/logout?next=/".into(), ScopeLabel::Out),
            ("cdn.example.com:443/a.js".into(), ScopeLabel::In),
            ("other.org/".into(), ScopeLabel::Unlabelled),
        ]
    );

    // Change: the CDN rule becomes an exclusion; remove the logout exclusion.
    let changed = core
        .update_scope_rule(&info.id, cdn.id, ScopeKind::Out, "cdn.example.com:443")
        .unwrap();
    assert_eq!((changed.id, changed.kind), (cdn.id, ScopeKind::Out));
    assert_eq!(changed.created_at_ms, cdn.created_at_ms);
    core.remove_scope_rule(&info.id, logout.id).unwrap();
    assert!(matches!(
        core.remove_scope_rule(&info.id, logout.id).unwrap_err(),
        ScopeError::Missing(id) if id == logout.id
    ));
    assert!(matches!(
        core.update_scope_rule(&info.id, logout.id, ScopeKind::In, "x.test")
            .unwrap_err(),
        ScopeError::Missing(_)
    ));
    // Updating onto another rule's pattern is refused.
    assert!(matches!(
        core.update_scope_rule(&info.id, cdn.id, ScopeKind::Out, "*.example.com")
            .unwrap_err(),
        ScopeError::Duplicate { .. }
    ));

    // Reopen: the same rules and labels.
    core.close_project().unwrap();
    assert_eq!(
        evidence(&path),
        before,
        "scope edits must not touch evidence"
    );
    let reopened = core.open_project(&path).unwrap();
    assert_eq!(reopened.id, info.id);
    assert_eq!(reopened.format_version, PROJECT_FORMAT_VERSION);
    let rules = core.scope_rules().unwrap();
    let stored: Vec<_> = rules
        .rules()
        .iter()
        .map(|r| (r.id, r.kind, r.pattern.to_string()))
        .collect();
    assert_eq!(
        stored,
        vec![
            (wild.id, ScopeKind::In, "*.example.com".to_string()),
            (cdn.id, ScopeKind::Out, "cdn.example.com:443".to_string()),
        ]
    );
    assert_eq!(
        labels(&core, &rules),
        vec![
            ("app.example.com/".into(), ScopeLabel::In),
            ("app.example.com/logout?next=/".into(), ScopeLabel::In),
            ("cdn.example.com:443/a.js".into(), ScopeLabel::Out),
            ("other.org/".into(), ScopeLabel::Unlabelled),
        ]
    );

    // Labelling reads summaries only: no detail, body range or chunk reads.
    let reader = core.open_reader().unwrap();
    let rules = ScopeRules::new(reader.scope_rules().unwrap());
    let page = reader
        .list_exchanges(ListOrder::Descending, Some(50), None)
        .unwrap();
    let labelled: Vec<_> = page.iter().map(|s| rules.classify_summary(s)).collect();
    assert_eq!(labelled.len(), 4);
    let stats = reader.read_stats();
    assert_eq!(stats.detail_reads, 0);
    assert_eq!(stats.body_range_reads, 0);
    assert_eq!(stats.body_chunk_rows, 0);
    assert_eq!(stats.body_bytes, 0);
    drop(reader);

    core.close_project().unwrap();
    assert_eq!(evidence(&path), before, "reopen must not touch evidence");
}

#[test]
fn rules_stay_bound_to_their_project_when_switching() {
    let dir = TempDir::new("switch");
    let a_path = dir.join("a.wbproj");
    let b_path = dir.join("b.wbproj");
    let mut core = WorkbenchCore::new();
    let b = core.create_project(&b_path).unwrap();
    let a = core.create_project(&a_path).unwrap();
    core.add_scope_rule(&a.id, ScopeKind::In, "a.test").unwrap();

    // Switch to B: A's rules are not visible, and a change bound to A is refused.
    core.open_project(&b_path).unwrap();
    assert!(core.scope_rules().unwrap().is_empty());
    let err = core
        .add_scope_rule(&a.id, ScopeKind::Out, "late.test")
        .unwrap_err();
    assert!(
        matches!(&err, ScopeError::ProjectChanged { expected } if *expected == a.id),
        "{err}"
    );
    assert!(core.scope_rules().unwrap().is_empty());
    core.add_scope_rule(&b.id, ScopeKind::Out, "b.test")
        .unwrap();

    // No project open: refused, nothing to read.
    core.close_project().unwrap();
    assert!(matches!(
        core.add_scope_rule(&b.id, ScopeKind::In, "x.test")
            .unwrap_err(),
        ScopeError::ProjectChanged { .. }
    ));
    assert!(core.scope_rules().is_err());

    core.open_project(&a_path).unwrap();
    let rules = core.scope_rules().unwrap();
    assert_eq!(rules.rules().len(), 1);
    assert_eq!(rules.rules()[0].pattern.to_string(), "a.test");
    assert_eq!(rules.classify("b.test", "/"), ScopeLabel::Unlabelled);
    core.open_project(&b_path).unwrap();
    let rules = core.scope_rules().unwrap();
    assert_eq!(rules.classify("b.test", "/"), ScopeLabel::Out);
    assert_eq!(rules.classify("a.test", "/"), ScopeLabel::Unlabelled);
    core.close_project().unwrap();
}

#[test]
fn rules_can_be_edited_while_capture_holds_the_project() {
    let dir = TempDir::new("capture");
    let path = dir.join("live.wbproj");
    let mut core = WorkbenchCore::new();
    let info = core.create_project(&path).unwrap();
    core.start_capture(CaptureConfig::loopback(0)).unwrap();

    let rule = core
        .add_scope_rule(&info.id, ScopeKind::In, "live.test:8080/api/")
        .unwrap();
    assert_eq!(core.scope_rules().unwrap().rules().len(), 1);
    core.update_scope_rule(&info.id, rule.id, ScopeKind::Out, "live.test")
        .unwrap();

    core.stop_capture().unwrap();
    let rules = core.scope_rules().unwrap();
    assert_eq!(rules.rules().len(), 1);
    assert_eq!(rules.rules()[0].kind, ScopeKind::Out);
    core.close_project().unwrap();
    core.open_project(&path).unwrap();
    assert_eq!(
        core.scope_rules().unwrap().classify("live.test:1", "/"),
        ScopeLabel::Out
    );
    core.close_project().unwrap();
}

#[test]
fn an_existing_project_gains_the_scope_table_without_a_format_change() {
    let dir = TempDir::new("existing");
    let path = dir.join("old.wbproj");
    let mut core = WorkbenchCore::new();
    core.create_project(&path).unwrap();
    core.close_project().unwrap();
    // Simulate a project written before scope labels existed.
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch("DROP TABLE scope_rules;").unwrap();
    }
    let info = core.open_project(&path).unwrap();
    assert_eq!(info.format_version, PROJECT_FORMAT_VERSION);
    assert!(core.scope_rules().unwrap().is_empty());
    core.add_scope_rule(&info.id, ScopeKind::In, "x.test")
        .unwrap();
    core.close_project().unwrap();
    core.open_project(&path).unwrap();
    assert_eq!(core.scope_rules().unwrap().rules().len(), 1);
    core.close_project().unwrap();
}

fn rule_rows(core: &WorkbenchCore) -> Vec<(i64, ScopeKind, String, i64)> {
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

/// A caller holding the ID of a removed rule must not reach a newer rule:
/// IDs are never issued twice, so a stale change or removal reports the rule
/// as missing and leaves its replacement untouched, across reopen too.
#[test]
fn removed_rule_ids_are_never_reissued_and_stale_edits_report_missing() {
    let dir = TempDir::new("stable-ids");
    let path = dir.join("ids.wbproj");
    let mut core = WorkbenchCore::new();
    let info = core.create_project(&path).unwrap();
    let a = core
        .add_scope_rule(&info.id, ScopeKind::In, "a.test")
        .unwrap();
    let held = core
        .add_scope_rule(&info.id, ScopeKind::Out, "b.test")
        .unwrap();
    // Remove the highest-numbered rule, then add a different one.
    core.remove_scope_rule(&info.id, held.id).unwrap();
    let replacement = core
        .add_scope_rule(&info.id, ScopeKind::In, "c.test/api/")
        .unwrap();
    assert_ne!(
        replacement.id, held.id,
        "a removed rule ID was issued again"
    );
    assert!(replacement.id > held.id);

    // Stale edit and removal through the held ID.
    assert!(matches!(
        core.update_scope_rule(&info.id, held.id, ScopeKind::Out, "b.test")
            .unwrap_err(),
        ScopeError::Missing(id) if id == held.id
    ));
    assert!(matches!(
        core.remove_scope_rule(&info.id, held.id).unwrap_err(),
        ScopeError::Missing(id) if id == held.id
    ));
    let expected = vec![
        (
            a.id.as_i64(),
            ScopeKind::In,
            "a.test".to_string(),
            a.created_at_ms,
        ),
        (
            replacement.id.as_i64(),
            ScopeKind::In,
            "c.test/api/".to_string(),
            replacement.created_at_ms,
        ),
    ];
    assert_eq!(rule_rows(&core), expected);

    // Across reopen: live IDs and data stay, and the high-water mark too.
    core.close_project().unwrap();
    core.open_project(&path).unwrap();
    assert_eq!(rule_rows(&core), expected);
    core.remove_scope_rule(&info.id, replacement.id).unwrap();
    core.close_project().unwrap();
    core.open_project(&path).unwrap();
    let next = core
        .add_scope_rule(&info.id, ScopeKind::Out, "d.test")
        .unwrap();
    assert!(next.id > replacement.id, "{} reused after reopen", next.id);
    assert!(matches!(
        core.remove_scope_rule(&info.id, replacement.id)
            .unwrap_err(),
        ScopeError::Missing(_)
    ));
    core.close_project().unwrap();
}

/// The scope table as #22 created it before IDs were made non-reusable.
const PRE_FIX_SCOPE_TABLE: &str = "
CREATE TABLE scope_rules (
    id            INTEGER PRIMARY KEY,
    kind          TEXT    NOT NULL CHECK (kind IN ('in', 'out')),
    pattern       TEXT    NOT NULL UNIQUE CHECK (length(pattern) BETWEEN 1 AND 2048),
    created_at_ms INTEGER NOT NULL
) STRICT;";

/// A project whose scope table predates the fix keeps every live rule with
/// its ID, kind, pattern and creation time when reopened, and from then on
/// never issues an ID twice. IDs removed before the fix leave no record, so
/// the first new rule continues after the highest live ID.
#[test]
fn pre_fix_scope_table_keeps_live_rules_and_stops_reusing_ids() {
    let dir = TempDir::new("pre-fix");
    let path = dir.join("pre-fix.wbproj");
    let mut core = WorkbenchCore::new();
    let info = core.create_project(&path).unwrap();
    store(&mut core, "a.test", "/", b"\x00\xff");
    core.close_project().unwrap();
    let before = evidence(&path);
    {
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(&format!(
            "DROP TABLE scope_rules;
             {PRE_FIX_SCOPE_TABLE}
             INSERT INTO scope_rules (id, kind, pattern, created_at_ms) VALUES
                 (1, 'in', '*.a.test', 11),
                 (2, 'out', 'a.test/logout', 22),
                 (4, 'in', '[::1]:8443/api/', 44);"
        ))
        .unwrap();
    }
    let live = vec![
        (1, ScopeKind::In, "*.a.test".to_string(), 11),
        (2, ScopeKind::Out, "a.test/logout".to_string(), 22),
        (4, ScopeKind::In, "[::1]:8443/api/".to_string(), 44),
    ];

    core.open_project(&path).unwrap();
    assert_eq!(rule_rows(&core), live);
    let first = core
        .add_scope_rule(&info.id, ScopeKind::Out, "b.test")
        .unwrap();
    assert_eq!(first.id.as_i64(), 5, "continues after the highest live ID");
    core.remove_scope_rule(&info.id, first.id).unwrap();
    let second = core
        .add_scope_rule(&info.id, ScopeKind::In, "c.test")
        .unwrap();
    assert_eq!(second.id.as_i64(), 6, "the removed rule 5 is not reissued");
    core.close_project().unwrap();
    assert_eq!(evidence(&path), before);

    core.open_project(&path).unwrap();
    let mut expected = live.clone();
    expected.push((6, ScopeKind::In, "c.test".to_string(), second.created_at_ms));
    assert_eq!(rule_rows(&core), expected);
    core.close_project().unwrap();
}

/// Scope labels apply to the rows an indexed history filter returns, exactly
/// as to unfiltered rows: paging a filtered history and labelling it reads no
/// details or bodies, scope edits work while that reader is open, and the
/// project's writer claim still refuses a second workbench.
#[test]
fn labels_follow_filtered_history_without_reading_bodies() {
    use workbench_core::browse::{Accepted, BrowseSession, HistoryFilter};

    let dir = TempDir::new("filtered");
    let path = dir.join("filtered.wbproj");
    let mut core = WorkbenchCore::new();
    let info = core.create_project(&path).unwrap();
    store(&mut core, "app.example.com", "/", b"\x00\xffone");
    store(&mut core, "app.example.com:8443", "/logout", b"two");
    store(&mut core, "cdn.example.com", "/a.js", b"three");
    store(&mut core, "other.org", "/", b"four");
    store(&mut core, "APP.example.com", "/api/", b"five");
    core.add_scope_rule(&info.id, ScopeKind::In, "*.example.com")
        .unwrap();
    core.add_scope_rule(&info.id, ScopeKind::Out, "app.example.com/logout")
        .unwrap();

    let page_labels = |core: &WorkbenchCore, query: &str| {
        let rules = core.scope_rules().unwrap();
        let reader = core.open_reader().unwrap();
        let filter = HistoryFilter::parse(query).unwrap();
        let mut session = BrowseSession::with_filter(1, info.id.clone(), 2, filter);
        while let Some(request) = session.next_page_request() {
            let result = request.run(&reader);
            assert_eq!(session.accept_page(request, result), Accepted::Applied);
        }
        let labels: Vec<(String, ScopeLabel)> = (0..session.row_count())
            .map(|i| {
                let s = session.row(i).unwrap();
                (
                    format!("{}{}", s.authority, s.path),
                    rules.classify_summary(s),
                )
            })
            .collect();
        let stats = reader.read_stats();
        assert_eq!(
            (
                stats.detail_reads,
                stats.body_range_reads,
                stats.body_chunk_rows,
                stats.body_bytes
            ),
            (0, 0, 0, 0)
        );
        labels
    };

    // Newest first; the host filter ignores ports and case.
    assert_eq!(
        page_labels(&core, "host = app.example.com"),
        vec![
            ("APP.example.com/api/".into(), ScopeLabel::In),
            ("app.example.com:8443/logout".into(), ScopeLabel::Out),
            ("app.example.com/".into(), ScopeLabel::In),
        ]
    );
    assert_eq!(
        page_labels(&core, "host = other.org and status = 200"),
        vec![("other.org/".into(), ScopeLabel::Unlabelled)]
    );
    assert!(page_labels(&core, "status = 404").is_empty());

    // Writer claim and scope edits while a reader is open.
    let reader = core.open_reader().unwrap();
    let mut second = WorkbenchCore::new();
    assert!(matches!(
        second.open_project(&path).unwrap_err(),
        workbench_core::ProjectError::Busy { .. }
    ));
    core.add_scope_rule(&info.id, ScopeKind::Out, "cdn.example.com")
        .unwrap();
    drop(reader);
    assert_eq!(
        page_labels(&core, "host = cdn.example.com"),
        vec![("cdn.example.com/a.js".into(), ScopeLabel::Out)]
    );
    core.close_project().unwrap();
}

/// Saved history filters and scope rules live side by side: applying a saved
/// filter's text labels exactly the rows it keeps, rule IDs stay stable and
/// are not reissued while filters are saved and removed, and both survive
/// reopen unchanged.
#[test]
fn saved_filters_and_scope_rules_coexist_across_reopen() {
    use workbench_core::browse::{Accepted, BrowseSession, HistoryFilter};

    let dir = TempDir::new("saved-filters");
    let path = dir.join("saved.wbproj");
    let mut core = WorkbenchCore::new();
    let info = core.create_project(&path).unwrap();
    store(&mut core, "app.example.com", "/", b"\x00one");
    store(&mut core, "app.example.com", "/logout", b"two");
    store(&mut core, "other.org", "/", b"three");
    let wide = core
        .add_scope_rule(&info.id, ScopeKind::In, "*.example.com")
        .unwrap();
    let removed = core
        .add_scope_rule(&info.id, ScopeKind::Out, "other.org")
        .unwrap();
    let saved = core
        .save_history_filter("App host", " host = app.example.com ")
        .unwrap();
    core.remove_scope_rule(&info.id, removed.id).unwrap();
    let logout = core
        .add_scope_rule(&info.id, ScopeKind::Out, "app.example.com/logout")
        .unwrap();
    assert!(logout.id > removed.id, "a removed rule ID was issued again");
    core.save_history_filter("Other", "host = other.org")
        .unwrap();
    core.remove_history_filter("Other").unwrap();

    let labels_for = |core: &WorkbenchCore, query: &str| -> Vec<(String, ScopeLabel)> {
        let rules = core.scope_rules().unwrap();
        let reader = core.open_reader().unwrap();
        let mut session = BrowseSession::with_filter(
            1,
            info.id.clone(),
            10,
            HistoryFilter::parse(query).unwrap(),
        );
        while let Some(request) = session.next_page_request() {
            let result = request.run(&reader);
            assert_eq!(session.accept_page(request, result), Accepted::Applied);
        }
        assert_eq!(reader.read_stats().body_chunk_rows, 0);
        (0..session.row_count())
            .map(|i| {
                let s = session.row(i).unwrap();
                (
                    format!("{}{}", s.authority, s.path),
                    rules.classify_summary(s),
                )
            })
            .collect()
    };
    let expected = vec![
        ("app.example.com/logout".to_string(), ScopeLabel::Out),
        ("app.example.com/".to_string(), ScopeLabel::In),
    ];
    assert_eq!(labels_for(&core, &saved.query), expected);
    let rows = rule_rows(&core);
    core.close_project().unwrap();

    core.open_project(&path).unwrap();
    assert_eq!(
        core.saved_history_filters().unwrap(),
        std::slice::from_ref(&saved)
    );
    assert_eq!(rule_rows(&core), rows);
    assert_eq!(
        rows.iter().map(|r| r.0).collect::<Vec<_>>(),
        [wide.id.as_i64(), logout.id.as_i64()]
    );
    assert_eq!(labels_for(&core, &saved.query), expected);
    core.close_project().unwrap();
}
