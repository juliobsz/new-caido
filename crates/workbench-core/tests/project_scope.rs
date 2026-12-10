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
