//! Headless window tests of per-project scope labels: rules are added,
//! changed and removed through the scope panel's keys and buttons, the
//! history shows each exchange's label as text computed from loaded
//! summaries only, and labels stay bound to the project they belong to
//! across close, reopen and switching projects.

use super::super::{WorkbenchView, bind_keys};
use crate::StartupProject;
use gpui_kit::test::{TestAppContextExt, TestQueryExt, TestWindowExt};
use gpui_kit::{
    AnyWindowHandle, AppContext, Bounds, Entity, Point, Role, TestAppContext, WindowBounds,
    WindowOptions, px, size,
};
use std::path::{Path, PathBuf};
use std::time::Duration;
use workbench_core::{
    BodyCaptureLayer, FinishExchange, FinishMessage, HeaderFidelity, HeaderField, NewBody,
    NewRequest, Project, ScopeKind,
};

const WAIT: Duration = Duration::from_secs(30);

struct Fixture {
    dir: PathBuf,
    path: PathBuf,
}

impl Fixture {
    /// A project whose exchanges have these authorities and paths, oldest
    /// first. Every request carries a small body, so a body read would show
    /// in the read counters.
    fn new(name: &str, targets: &[(&str, &str)]) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "workbench-desktop-scope-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("scope.wbproj");
        let mut project = Project::create(&path).unwrap();
        for (i, (authority, target)) in targets.iter().enumerate() {
            let body = format!("scope-body-{i}");
            let started = project
                .begin_exchange(&NewRequest {
                    connection_id: None,
                    stream_id: None,
                    method: "POST".to_string(),
                    authority: (*authority).to_string(),
                    path: (*target).to_string(),
                    protocol_version: "HTTP/1.1".to_string(),
                    headers: vec![HeaderField::text("Host", *authority)],
                    fidelity: HeaderFidelity::ParsedFields,
                    started_at_ms: 1_700_000_000_000 + i as i64,
                    body: Some(NewBody {
                        capture_layer: BodyCaptureLayer::SyntheticUnframed,
                        expected_len: Some(body.len() as u64),
                        chunk_limit: None,
                    }),
                })
                .unwrap();
            project
                .append_body_bytes(started.request_body_id.unwrap(), body.as_bytes())
                .unwrap();
            project
                .finish_message(started.request_revision_id, &FinishMessage::complete())
                .unwrap();
            project
                .finish_exchange(
                    started.exchange_id,
                    &FinishExchange::complete(Some(1_700_000_000_010 + i as i64), Some(10)),
                )
                .unwrap();
        }
        project.close().unwrap();
        Self { dir, path }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn open(cx: &mut TestAppContext, project: &Path) -> (AnyWindowHandle, Entity<WorkbenchView>) {
    let project = project.to_path_buf();
    cx.update(|cx| {
        gpui_kit::init(cx);
        bind_keys(cx);
        gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(1200.), px(800.)),
                })),
                ..Default::default()
            },
            cx,
            |window, cx| {
                cx.new(|cx| {
                    WorkbenchView::new(
                        false,
                        super::super::CaptureSmoke::Off,
                        super::super::trust::TrustSmoke::Off,
                        0,
                        Some(StartupProject::Open(project)),
                        window,
                        cx,
                    )
                })
            },
        )
        .expect("open the workbench window")
    })
}

fn press(handle: AnyWindowHandle, cx: &mut TestAppContext, key: &str) {
    cx.update_window(handle, |_, window, cx| window.press(key, cx))
        .unwrap();
    cx.run_until_parked();
}

fn type_text(handle: AnyWindowHandle, cx: &mut TestAppContext, text: &str) {
    cx.update_window(handle, |_, window, cx| window.input(text, cx))
        .unwrap();
    cx.run_until_parked();
}

fn click(handle: AnyWindowHandle, cx: &mut TestAppContext, id: &'static str) {
    cx.update_window(handle, |_, window, cx| window.click(id, cx))
        .unwrap();
    cx.run_until_parked();
}

/// Waits until `path` is open and its whole history of `rows` is paged in.
async fn wait_loaded(
    handle: AnyWindowHandle,
    view: &Entity<WorkbenchView>,
    cx: &mut TestAppContext,
    path: &Path,
    rows: usize,
) {
    let path = path.to_path_buf();
    cx.wait_for(handle, WAIT, |_, cx| {
        let this = view.read(cx);
        !this.core.project_busy()
            && this
                .core
                .project_info()
                .is_some_and(|info| info.path.file_name() == path.file_name())
            && this.browse.as_ref().is_some_and(|b| {
                b.session.exhausted() && b.session.row_count() == rows && !b.session.page_loading()
            })
    })
    .await;
}

fn focused(handle: AnyWindowHandle, cx: &mut TestAppContext, id: &'static str) -> bool {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.find(id).focused() == Some(true)
    })
    .unwrap()
}

/// The scope text at the end of each history row's accessible label.
fn row_scopes(handle: AnyWindowHandle, cx: &mut TestAppContext, rows: usize) -> Vec<String> {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        (0..rows)
            .map(|row| {
                let label = window
                    .find(("history-row", row))
                    .label()
                    .expect("history row label")
                    .to_string();
                label.rsplit(", ").next().unwrap().to_string()
            })
            .collect()
    })
    .unwrap()
}

fn label(handle: AnyWindowHandle, cx: &mut TestAppContext, id: &'static str) -> Option<String> {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window
            .try_find(id)
            .and_then(|e| e.label().map(str::to_string))
    })
    .unwrap()
}

fn rule_labels(handle: AnyWindowHandle, cx: &mut TestAppContext) -> Vec<String> {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window
            .find_all_by_role(Role::ListBoxOption)
            .into_iter()
            .filter_map(|e| e.label().map(str::to_string))
            .filter(|l| l.starts_with("In scope: ") || l.starts_with("Out of scope: "))
            .collect()
    })
    .unwrap()
}

fn stored_rules(view: &Entity<WorkbenchView>, cx: &mut TestAppContext) -> Vec<(ScopeKind, String)> {
    view.read_with(cx, |this, _| {
        this.active_scope_rules()
            .map(|r| {
                r.rules()
                    .iter()
                    .map(|rule| (rule.kind, rule.pattern.to_string()))
                    .collect()
            })
            .unwrap_or_default()
    })
}

const IN: &str = "In scope";
const OUT: &str = "Out of scope";
const NONE: &str = "Unlabelled";

/// Newest first in the history: other.test:8080/, api.example.com/admin/…,
/// cdn.example.com/static/…, api.example.com/v1/users.
const TARGETS: &[(&str, &str)] = &[
    ("api.example.com", "/v1/users?page=2"),
    ("cdn.example.com", "/static/app.js"),
    ("api.example.com", "/admin/panel"),
    ("other.test:8080", "/"),
];

/// Keyboard-only: Ctrl+Shift+S opens the panel on the pattern input; rules
/// are added with Enter, the kind switched with Space on the focused kind
/// button, a rule changed from the rule list with Enter and removed with
/// Delete. The history labels follow every change as text, computed without
/// a single body read. Labels and rules survive close and reopen of the
/// same project, and never leak into another project.
#[gpui_kit::test]
async fn scope_rules_label_history_by_keyboard_and_stay_with_their_project(
    cx: &mut TestAppContext,
) {
    let a = Fixture::new("a", TARGETS);
    // Matches the rules of project A, which must not apply here.
    let b = Fixture::new(
        "b",
        &[
            ("api.example.com", "/admin/panel"),
            ("www.example.com", "/"),
        ],
    );
    let (handle, view) = open(cx, &a.path);
    wait_loaded(handle, &view, cx, &a.path, 4).await;

    assert_eq!(row_scopes(handle, cx, 4), [NONE, NONE, NONE, NONE]);
    assert!(
        label(handle, cx, "scope-toggle")
            .unwrap()
            .starts_with("Scope rules: 0")
    );
    let reads_before = view.read_with(cx, |this, _| {
        let b = this.browse.as_ref().unwrap();
        (b.history_stats, b.detail_stats)
    });

    // Open the panel: focus lands on the pattern input.
    press(handle, cx, "ctrl-shift-s");
    assert!(focused(handle, cx, "scope-pattern"));
    assert!(
        label(handle, cx, "scope-grammar")
            .unwrap()
            .contains("*.example.com")
    );

    // Add an in rule with Enter.
    type_text(handle, cx, "*.example.com");
    press(handle, cx, "enter");
    assert_eq!(
        stored_rules(&view, cx),
        [(ScopeKind::In, "*.example.com".to_string())]
    );
    assert_eq!(view.read_with(cx, |this, _| this.scope.input.clone()), "");
    assert!(focused(handle, cx, "scope-pattern"));

    // Add an out rule: type, Tab to the kind button, Space, back, Enter.
    type_text(handle, cx, "api.example.com/admin/");
    press(handle, cx, "tab");
    assert!(focused(handle, cx, "scope-kind"));
    assert!(
        label(handle, cx, "scope-kind")
            .unwrap()
            .contains("In scope")
    );
    press(handle, cx, "space");
    assert!(
        label(handle, cx, "scope-kind")
            .unwrap()
            .starts_with("Rule kind: Out of scope")
    );
    press(handle, cx, "shift-tab");
    assert!(focused(handle, cx, "scope-pattern"));
    press(handle, cx, "enter");
    assert_eq!(
        rule_labels(handle, cx),
        [
            "In scope: *.example.com",
            "Out of scope: api.example.com/admin/"
        ]
    );
    // Out wins over in; other.test matches nothing.
    assert_eq!(row_scopes(handle, cx, 4), [NONE, OUT, IN, IN]);
    assert!(
        label(handle, cx, "scope-toggle")
            .unwrap()
            .starts_with("Scope rules: 2")
    );

    // Labelling read nothing: no history page, detail or body read.
    let reads_after = view.read_with(cx, |this, _| {
        let b = this.browse.as_ref().unwrap();
        (b.history_stats, b.detail_stats)
    });
    assert_eq!(reads_before, reads_after, "labelling read project rows");
    assert_eq!(reads_after.0.body_chunk_rows, 0);
    assert_eq!(reads_after.0.body_range_reads, 0);

    // The detail pane names the label and the deciding rule.
    view.update(cx, |this, cx| this.select_row(1, cx));
    cx.wait_for(handle, WAIT, |window, _| {
        window
            .try_find("detail-scope")
            .and_then(|e| e.label().map(|l| l.contains(OUT)))
            .unwrap_or(false)
    })
    .await;
    assert_eq!(
        label(handle, cx, "detail-scope").as_deref(),
        Some("Scope: Out of scope (decided by out rule api.example.com/admin/)")
    );
    view.update(cx, |this, cx| this.select_row(0, cx));
    cx.wait_for(handle, WAIT, |window, _| {
        window
            .try_find("detail-scope")
            .and_then(|e| e.label().map(|l| l.contains(NONE)))
            .unwrap_or(false)
    })
    .await;
    assert_eq!(
        label(handle, cx, "detail-scope").as_deref(),
        Some("Scope: Unlabelled (no rule matches)")
    );

    // Change the in rule's kind from the rule list: Tab to the list, Up to
    // the first rule, Enter loads it into the input.
    cx.update_window(handle, |_, window, cx| window.click("scope-pattern", cx))
        .unwrap();
    press(handle, cx, "tab"); // kind
    press(handle, cx, "tab"); // add
    assert!(focused(handle, cx, "scope-submit"));
    press(handle, cx, "tab"); // rule list
    assert!(focused(handle, cx, "scope-rules"));
    press(handle, cx, "up");
    press(handle, cx, "enter");
    assert!(focused(handle, cx, "scope-pattern"));
    assert_eq!(
        view.read_with(cx, |this, _| this.scope.input.clone()),
        "*.example.com"
    );
    assert!(
        label(handle, cx, "scope-submit")
            .unwrap()
            .starts_with("Save the changed")
    );
    press(handle, cx, "tab");
    press(handle, cx, "space"); // In -> Out
    press(handle, cx, "shift-tab");
    press(handle, cx, "enter");
    assert_eq!(
        rule_labels(handle, cx),
        [
            "Out of scope: *.example.com",
            "Out of scope: api.example.com/admin/"
        ]
    );
    assert_eq!(row_scopes(handle, cx, 4), [NONE, OUT, OUT, OUT]);

    // Escape cancels a change without saving it.
    press(handle, cx, "tab");
    press(handle, cx, "tab");
    press(handle, cx, "tab");
    assert!(focused(handle, cx, "scope-rules"));
    press(handle, cx, "enter");
    type_text(handle, cx, "x");
    press(handle, cx, "escape");
    assert_eq!(view.read_with(cx, |this, _| this.scope.editing), None);
    assert_eq!(view.read_with(cx, |this, _| this.scope.input.clone()), "");
    assert_eq!(stored_rules(&view, cx).len(), 2);

    // Remove the *.example.com rule with Delete in the rule list.
    press(handle, cx, "tab");
    press(handle, cx, "tab");
    press(handle, cx, "tab");
    assert!(focused(handle, cx, "scope-rules"));
    press(handle, cx, "delete");
    assert_eq!(
        stored_rules(&view, cx),
        [(ScopeKind::Out, "api.example.com/admin/".to_string())]
    );
    assert_eq!(row_scopes(handle, cx, 4), [NONE, OUT, NONE, NONE]);

    // A refused pattern shows the error in place and keeps the text.
    cx.update_window(handle, |_, window, cx| window.click("scope-pattern", cx))
        .unwrap();
    type_text(handle, cx, "http://example.com");
    press(handle, cx, "enter");
    let error = label(handle, cx, "scope-error").expect("scope error shown");
    assert!(error.contains("Invalid scope pattern"), "{error}");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(window.find("scope-error").role(), Some(Role::Alert));
        assert!(window.find("scope-error").visible());
    })
    .unwrap();
    assert_eq!(
        view.read_with(cx, |this, _| this.scope.input.clone()),
        "http://example.com"
    );
    assert_eq!(stored_rules(&view, cx).len(), 1);
    // A duplicate is refused the same way.
    for _ in 0.."http://example.com".len() {
        press(handle, cx, "backspace");
    }
    type_text(handle, cx, "api.example.com/admin/");
    press(handle, cx, "enter");
    assert!(
        label(handle, cx, "scope-error")
            .unwrap()
            .contains("already exists")
    );
    assert_eq!(
        view.read_with(cx, |this, _| this.scope.input.clone()),
        "api.example.com/admin/"
    );

    // Escape without a change in progress hides the panel and returns focus
    // to the history.
    press(handle, cx, "escape");
    assert!(label(handle, cx, "scope-panel").is_none());
    assert!(focused(handle, cx, "history"));

    // Close and reopen the same project: rules and labels are intact.
    view.update(cx, |this, cx| this.close_project(cx));
    cx.wait_for(handle, WAIT, |_, cx| {
        let this = view.read(cx);
        !this.core.project_busy() && this.core.project_info().is_none()
    })
    .await;
    assert!(view.read_with(cx, |this, _| this.scope.rules.is_none()));
    assert!(label(handle, cx, "scope-toggle").is_none());
    view.update(cx, |this, cx| this.open_project(&a.path, cx));
    wait_loaded(handle, &view, cx, &a.path, 4).await;
    assert_eq!(
        stored_rules(&view, cx),
        [(ScopeKind::Out, "api.example.com/admin/".to_string())]
    );
    assert_eq!(row_scopes(handle, cx, 4), [NONE, OUT, NONE, NONE]);

    // Switch to another project: none of A's rules or labels show.
    view.update(cx, |this, cx| this.open_project(&b.path, cx));
    wait_loaded(handle, &view, cx, &b.path, 2).await;
    assert_eq!(stored_rules(&view, cx), []);
    assert_eq!(row_scopes(handle, cx, 2), [NONE, NONE]);
    press(handle, cx, "ctrl-shift-s");
    assert_eq!(rule_labels(handle, cx), Vec::<String>::new());
    assert!(
        label(handle, cx, "scope-rules-empty")
            .unwrap()
            .starts_with("No scope rules")
    );
}

/// The panel's buttons work by click too, a created project starts with no
/// rules, and a change is refused when the rules shown belong to a project
/// that is no longer open.
#[gpui_kit::test]
async fn scope_buttons_new_project_and_stale_project_binding(cx: &mut TestAppContext) {
    let a = Fixture::new("buttons", TARGETS);
    let (handle, view) = open(cx, &a.path);
    wait_loaded(handle, &view, cx, &a.path, 4).await;

    click(handle, cx, "scope-toggle");
    assert!(label(handle, cx, "scope-panel").is_some());
    click(handle, cx, "scope-pattern");
    type_text(handle, cx, "cdn.example.com");
    click(handle, cx, "scope-kind");
    click(handle, cx, "scope-submit");
    assert_eq!(
        stored_rules(&view, cx),
        [(ScopeKind::Out, "cdn.example.com".to_string())]
    );
    assert_eq!(row_scopes(handle, cx, 4), [NONE, NONE, OUT, NONE]);

    // Change by button, then cancel by button.
    click(handle, cx, "scope-change");
    assert_eq!(
        view.read_with(cx, |this, _| this.scope.input.clone()),
        "cdn.example.com"
    );
    click(handle, cx, "scope-cancel");
    assert_eq!(view.read_with(cx, |this, _| this.scope.editing), None);

    // Change the pattern by button.
    click(handle, cx, "scope-change");
    for _ in 0.."cdn.example.com".len() {
        press(handle, cx, "backspace");
    }
    type_text(handle, cx, "api.example.com");
    click(handle, cx, "scope-submit");
    assert_eq!(
        stored_rules(&view, cx),
        [(ScopeKind::Out, "api.example.com".to_string())]
    );
    assert_eq!(row_scopes(handle, cx, 4), [NONE, OUT, NONE, OUT]);

    // A change bound to a project that is no longer the open one is refused.
    let stale = workbench_core::ScopeRules::default();
    let other_id = {
        let other = Fixture::new("other", &[]);
        let project = Project::open(&other.path).unwrap();
        let id = project.info().id.clone();
        project.close().unwrap();
        id
    };
    view.update(cx, |this, cx| {
        this.scope.rules = Some((other_id, stale));
        this.scope.input = "example.org".to_string();
        this.scope_submit(cx);
    });
    let error = view.read_with(cx, |this, _| this.scope.error.clone().unwrap());
    assert!(error.contains("no longer open"), "{error}");
    assert_eq!(
        view.read_with(cx, |this, _| this.scope.input.clone()),
        "example.org"
    );
    // Labels are hidden while the rules do not belong to the open project.
    assert_eq!(row_scopes(handle, cx, 4), ["scope unknown"; 4]);
    view.update(cx, |this, _| this.load_scope_rules());
    assert_eq!(stored_rules(&view, cx).len(), 1);

    // Remove by button.
    click(handle, cx, "scope-remove");
    assert_eq!(stored_rules(&view, cx), []);
    assert_eq!(row_scopes(handle, cx, 4), [NONE; 4]);

    // A created project starts with no rules.
    let new_path = a.dir.join("created.wbproj");
    view.update(cx, |this, cx| this.create_project(&new_path, cx));
    cx.wait_for(handle, WAIT, |_, cx| {
        let this = view.read(cx);
        !this.core.project_busy()
            && this
                .core
                .project_info()
                .is_some_and(|info| info.path.ends_with("created.wbproj"))
    })
    .await;
    assert!(view.read_with(cx, |this, _| this.active_scope_rules().is_some()));
    assert_eq!(stored_rules(&view, cx), []);
    assert!(label(handle, cx, "scope-panel").is_none());
}

/// While another writer holds the project's SQLite write lock (as a long
/// capture or trust transaction would), adding, changing or removing a rule
/// from the panel's keys returns at once with an in-place "busy" message,
/// keeps the typed pattern and the selected rule, and leaves the window
/// interactive. Once the other writer finishes, pressing Enter again saves.
#[gpui_kit::test]
async fn scope_edits_stay_responsive_and_retry_under_writer_contention(cx: &mut TestAppContext) {
    let a = Fixture::new("busy", TARGETS);
    let (handle, view) = open(cx, &a.path);
    wait_loaded(handle, &view, cx, &a.path, 4).await;

    press(handle, cx, "ctrl-shift-s");
    type_text(handle, cx, "cdn.example.com");
    press(handle, cx, "enter");
    assert_eq!(
        stored_rules(&view, cx),
        [(ScopeKind::In, "cdn.example.com".to_string())]
    );

    let lock = rusqlite::Connection::open(&a.path).unwrap();
    lock.execute_batch("BEGIN IMMEDIATE;").unwrap();

    // Add under contention: prompt, refused in place, text kept.
    type_text(handle, cx, "api.example.com");
    let started = std::time::Instant::now();
    press(handle, cx, "enter");
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(1),
        "Enter blocked for {elapsed:?}"
    );
    let error = view.read_with(cx, |this, _| this.scope.error.clone().unwrap());
    assert!(
        error.contains("busy") && error.contains("try again"),
        "{error}"
    );
    assert_eq!(
        view.read_with(cx, |this, _| this.scope.input.clone()),
        "api.example.com"
    );
    assert_eq!(stored_rules(&view, cx).len(), 1);

    // The window stays interactive: focus moves and the input still edits.
    assert!(focused(handle, cx, "scope-pattern"));
    press(handle, cx, "tab");
    assert!(focused(handle, cx, "scope-kind"));
    press(handle, cx, "shift-tab");
    assert!(focused(handle, cx, "scope-pattern"));
    type_text(handle, cx, "x");
    press(handle, cx, "backspace");
    assert_eq!(
        view.read_with(cx, |this, _| this.scope.input.clone()),
        "api.example.com"
    );

    // Remove under contention: refused, the rule and its selection stay.
    let selected = view.read_with(cx, |this, _| this.scope.selected);
    let started = std::time::Instant::now();
    view.update(cx, |this, cx| this.scope_remove_selected(cx));
    assert!(started.elapsed() < Duration::from_secs(1));
    assert_eq!(stored_rules(&view, cx).len(), 1);
    assert_eq!(view.read_with(cx, |this, _| this.scope.selected), selected);
    assert_eq!(row_scopes(handle, cx, 4), [NONE, NONE, IN, NONE]);

    // The other writer finishes; retrying the same Enter saves the edit.
    lock.execute_batch("ROLLBACK;").unwrap();
    drop(lock);
    press(handle, cx, "enter");
    assert_eq!(view.read_with(cx, |this, _| this.scope.error.clone()), None);
    assert_eq!(view.read_with(cx, |this, _| this.scope.input.clone()), "");
    assert_eq!(
        stored_rules(&view, cx),
        [
            (ScopeKind::In, "cdn.example.com".to_string()),
            (ScopeKind::In, "api.example.com".to_string()),
        ]
    );
    assert_eq!(row_scopes(handle, cx, 4), [NONE, IN, IN, IN]);
}

/// Scope labels follow the rows the history filter keeps: a host filter
/// typed into the normal filter field shows only matching exchanges, each
/// with the label of its own rule, and labelling the filtered page reads no
/// detail or body.
#[gpui_kit::test]
async fn scope_labels_follow_the_filtered_history(cx: &mut TestAppContext) {
    let a = Fixture::new("filtered", TARGETS);
    let (handle, view) = open(cx, &a.path);
    wait_loaded(handle, &view, cx, &a.path, 4).await;

    press(handle, cx, "ctrl-shift-s");
    type_text(handle, cx, "*.example.com");
    press(handle, cx, "enter");
    type_text(handle, cx, "api.example.com/admin/");
    press(handle, cx, "tab");
    press(handle, cx, "space");
    press(handle, cx, "shift-tab");
    press(handle, cx, "enter");
    assert_eq!(stored_rules(&view, cx).len(), 2);
    press(handle, cx, "escape");

    press(handle, cx, "ctrl-l");
    cx.update(|cx| {
        cx.write_to_clipboard(gpui_kit::ClipboardItem::new_string(
            "host = api.example.com".into(),
        ))
    });
    press(handle, cx, "ctrl-v");
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).browse.as_ref().is_some_and(|b| {
            b.session.exhausted() && b.session.row_count() == 2 && !b.session.page_loading()
        })
    })
    .await;
    // Newest first: api.example.com/admin/panel, api.example.com/v1/users.
    assert_eq!(row_scopes(handle, cx, 2), [OUT, IN]);
    let reads = view.read_with(cx, |this, _| {
        let b = this.browse.as_ref().unwrap();
        (b.history_stats, b.detail_stats)
    });
    assert_eq!(reads.0.body_chunk_rows, 0);
    assert_eq!(reads.0.body_range_reads, 0);
    assert_eq!(reads.0.detail_reads, 0);
}

/// Focus targets around the scope panel, by element ID; the detail pane,
/// which registers no test element, is named from its focus handle.
const TAB_IDS: &[&str] = &[
    "listener-addr",
    "inspect-host",
    "inspect-upstream",
    "inspect-roots",
    "listener-toggle",
    "scope-hide",
    "scope-pattern",
    "scope-kind",
    "scope-submit",
    "scope-cancel",
    "scope-rules",
    "scope-change",
    "scope-remove",
    "filter",
    "history-retry",
    "history",
];

fn focused_stop(
    handle: AnyWindowHandle,
    view: &Entity<WorkbenchView>,
    cx: &mut TestAppContext,
) -> String {
    let detail = view.read_with(cx, |this, _| this.detail_focus.clone());
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        if detail.is_focused(window) {
            return "detail".to_string();
        }
        let hits: Vec<&str> = TAB_IDS
            .iter()
            .copied()
            .filter(|id| {
                window
                    .try_find(*id)
                    .is_some_and(|e| e.focused() == Some(true))
            })
            .collect();
        match hits.as_slice() {
            [one] => (*one).to_string(),
            other => format!("{other:?}"),
        }
    })
    .unwrap()
}

/// Presses `key` until focus returns to where it started, recording every
/// stop on the way.
fn tab_stops(
    handle: AnyWindowHandle,
    view: &Entity<WorkbenchView>,
    cx: &mut TestAppContext,
    key: &str,
) -> Vec<String> {
    let mut stops = vec![focused_stop(handle, view, cx)];
    for _ in 0..40 {
        press(handle, cx, key);
        let stop = focused_stop(handle, view, cx);
        if stop == stops[0] {
            return stops;
        }
        stops.push(stop);
    }
    panic!("Tab never returned to {}: {stops:?}", stops[0]);
}

/// With rules in the panel, Tab runs from the listener address through the
/// whole selected-host inspection form and the listener button, then
/// through every scope control (rules list, Change and Remove included, and
/// Cancel while a rule is being changed), then to the history filter.
/// Shift+Tab visits the same stops in reverse.
#[gpui_kit::test]
async fn scope_panel_tab_order_follows_the_listener_controls(cx: &mut TestAppContext) {
    let a = Fixture::new("tab-order", TARGETS);
    let (handle, view) = open(cx, &a.path);
    wait_loaded(handle, &view, cx, &a.path, 4).await;

    press(handle, cx, "ctrl-shift-s");
    type_text(handle, cx, "*.example.com");
    press(handle, cx, "enter");
    type_text(handle, cx, "other.test");
    press(handle, cx, "enter");
    assert_eq!(stored_rules(&view, cx).len(), 2);

    let check = |view: &Entity<WorkbenchView>, cx: &mut TestAppContext, scope: &[&str]| {
        press(handle, cx, "ctrl-shift-l");
        let mut expected = vec![
            "listener-addr",
            "inspect-host",
            "inspect-upstream",
            "inspect-roots",
            "listener-toggle",
        ];
        expected.extend_from_slice(scope);
        expected.extend_from_slice(&["filter", "history", "detail"]);
        let forward = tab_stops(handle, view, cx, "tab");
        assert_eq!(forward, expected, "Tab order");
        let mut backward = tab_stops(handle, view, cx, "shift-tab");
        backward[1..].reverse();
        assert_eq!(backward, expected, "Shift+Tab is not the reverse of Tab");
    };

    check(
        &view,
        cx,
        &[
            "scope-hide",
            "scope-pattern",
            "scope-kind",
            "scope-submit",
            "scope-rules",
            "scope-change",
            "scope-remove",
        ],
    );

    // Change the selected rule from the keyboard: Cancel joins the order.
    cx.update_window(handle, |_, window, cx| window.click("scope-rules", cx))
        .unwrap();
    cx.run_until_parked();
    press(handle, cx, "enter");
    assert!(view.read_with(cx, |this, _| this.scope.editing.is_some()));
    check(
        &view,
        cx,
        &[
            "scope-hide",
            "scope-pattern",
            "scope-kind",
            "scope-submit",
            "scope-cancel",
            "scope-rules",
            "scope-change",
            "scope-remove",
        ],
    );
}

/// Every keyboard focus target of the M4.1 panels, by element ID.
const FOCUS_IDS: &[&str] = &[
    "listener-addr",
    "inspect-host",
    "inspect-upstream",
    "inspect-roots",
    "listener-toggle",
    "scope-pattern",
    "scope-kind",
    "scope-submit",
    "scope-cancel",
    "scope-rules",
    "scope-change",
    "scope-remove",
    "scope-hide",
    "filter",
    "history-retry",
    "history",
    "detail",
    "saved-filter-name",
    "annotation-colors",
    "annotation-note",
    "annotation-save",
    "annotation-revert",
    "annotation-remove",
    "message-search-input",
];

fn focused_id(handle: AnyWindowHandle, cx: &mut TestAppContext) -> String {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let hits: Vec<&str> = FOCUS_IDS
            .iter()
            .copied()
            .filter(|id| {
                window
                    .try_find(*id)
                    .is_some_and(|e| e.focused() == Some(true))
            })
            .collect();
        match hits.as_slice() {
            [] => {
                let other: Vec<String> = gpui_kit::base::test_support::snapshots(window)
                    .into_iter()
                    .filter(|e| e.focused() == Some(true))
                    .map(|e| format!("{:?}", e.path().last()))
                    .collect();
                if other.is_empty() {
                    "<unobserved>".to_string()
                } else {
                    format!("<{}>", other.join("|"))
                }
            }
            [one] => (*one).to_string(),
            many => many.join("+"),
        }
    })
    .unwrap()
}

fn value_of(handle: AnyWindowHandle, cx: &mut TestAppContext, id: &'static str) -> String {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window
            .try_find(id)
            .and_then(|e| e.value().map(str::to_string))
            .unwrap_or_else(|| "<absent>".to_string())
    })
    .unwrap()
}

/// Every focus target in the window, by element ID; the detail pane, which
/// registers no test element, is named from its focus handle.
fn focused_target(
    handle: AnyWindowHandle,
    view: &Entity<WorkbenchView>,
    cx: &mut TestAppContext,
) -> String {
    let detail = view.read_with(cx, |this, _| this.detail_focus.clone());
    let named = focused_id(handle, cx);
    let is_detail = cx
        .update_window(handle, |_, window, _| detail.is_focused(window))
        .unwrap();
    if is_detail {
        "detail".to_string()
    } else {
        named
    }
}

fn tab_cycle(
    handle: AnyWindowHandle,
    view: &Entity<WorkbenchView>,
    cx: &mut TestAppContext,
    key: &str,
) -> Vec<String> {
    let mut seen = vec![focused_target(handle, view, cx)];
    for _ in 0..40 {
        press(handle, cx, key);
        let id = focused_target(handle, view, cx);
        if id == seen[0] {
            return seen;
        }
        seen.push(id);
    }
    panic!("Tab never returned to {}: {seen:?}", seen[0]);
}

/// With the scope, saved-filter, annotation and message-search controls all
/// shown together, Tab and Shift+Tab follow the window top to bottom: the
/// scope panel sits between the listener controls and the filter without
/// splitting the inspection form, and the open message search (input, then
/// Find next and Close) below the body follows the annotation controls above
/// it. Typing reaches only the
/// focused input, and leaving a panel with Escape returns focus predictably.
#[gpui_kit::test]
async fn m41_panels_keep_visual_tab_order_and_route_typing(cx: &mut TestAppContext) {
    let a = Fixture::new("keyboard", TARGETS);
    let (handle, view) = open(cx, &a.path);
    wait_loaded(handle, &view, cx, &a.path, 4).await;

    // Select the newest exchange and open every panel.
    press(handle, cx, "ctrl-1");
    press(handle, cx, "home");
    press(handle, cx, "ctrl-f");
    assert_eq!(focused_target(handle, &view, cx), "message-search-input");
    press(handle, cx, "ctrl-shift-f");
    assert_eq!(focused_target(handle, &view, cx), "saved-filter-name");
    press(handle, cx, "ctrl-shift-s");
    assert_eq!(focused_target(handle, &view, cx), "scope-pattern");
    press(handle, cx, "ctrl-3");
    assert_eq!(focused_target(handle, &view, cx), "annotation-note");

    press(handle, cx, "ctrl-shift-l");
    let forward = tab_cycle(handle, &view, cx, "tab");
    let named = |list: &[String]| -> Vec<String> {
        list.iter()
            .map(|id| match id.as_str() {
                "<Some(Name(\"saved-filter-save\"))>" => "saved-filter-save".into(),
                "<Some(Name(\"message-search-next\"))>" => "message-search-next".into(),
                "<Some(Name(\"message-search-close\"))>" => "message-search-close".into(),
                other => other.to_string(),
            })
            .collect()
    };
    let expected = [
        "listener-addr",
        "inspect-host",
        "inspect-upstream",
        "inspect-roots",
        "listener-toggle",
        "scope-hide",
        "scope-pattern",
        "scope-kind",
        "scope-submit",
        "filter",
        "history",
        "detail",
        "saved-filter-name",
        "saved-filter-save",
        "annotation-colors",
        "annotation-note",
        "annotation-save",
        "annotation-revert",
        "annotation-remove",
        "message-search-input",
        "message-search-next",
        "message-search-close",
    ];
    assert_eq!(named(&forward), expected);
    let mut backward = named(&tab_cycle(handle, &view, cx, "shift-tab"));
    backward[1..].reverse();
    assert_eq!(backward, expected, "Shift+Tab is not the reverse of Tab");

    // Typing reaches only the focused input.
    for (key, id) in [
        ("ctrl-l", "filter"),
        ("ctrl-f", "message-search-input"),
        ("ctrl-3", "annotation-note"),
    ] {
        press(handle, cx, key);
        assert_eq!(focused_target(handle, &view, cx), id);
        let before: Vec<String> = FOCUS_IDS.iter().map(|i| value_of(handle, cx, i)).collect();
        type_text(handle, cx, "z");
        let after: Vec<String> = FOCUS_IDS.iter().map(|i| value_of(handle, cx, i)).collect();
        let changed: Vec<&str> = FOCUS_IDS
            .iter()
            .zip(before.iter().zip(&after))
            .filter(|(_, (b, a))| b != a)
            .map(|(i, _)| *i)
            .collect();
        assert_eq!(changed, [id], "typing after {key}");
    }
    for id in ["scope-pattern", "saved-filter-name"] {
        cx.update_window(handle, |_, window, cx| window.click(id, cx))
            .unwrap();
        cx.run_until_parked();
        assert_eq!(focused_target(handle, &view, cx), id);
        let before: Vec<String> = FOCUS_IDS.iter().map(|i| value_of(handle, cx, i)).collect();
        type_text(handle, cx, "q");
        let after: Vec<String> = FOCUS_IDS.iter().map(|i| value_of(handle, cx, i)).collect();
        let changed: Vec<&str> = FOCUS_IDS
            .iter()
            .zip(before.iter().zip(&after))
            .filter(|(_, (b, a))| b != a)
            .map(|(i, _)| *i)
            .collect();
        assert_eq!(changed, [id], "typing after clicking {id}");
    }

    // Escape: message search returns to the detail pane; the scope panel,
    // with no change in progress, hides and returns to the history.
    press(handle, cx, "ctrl-f");
    press(handle, cx, "escape");
    assert_eq!(focused_target(handle, &view, cx), "detail");
    cx.update_window(handle, |_, window, cx| window.click("scope-pattern", cx))
        .unwrap();
    cx.run_until_parked();
    press(handle, cx, "escape");
    assert_eq!(focused_target(handle, &view, cx), "history");
    assert!(label(handle, cx, "scope-panel").is_none());
}
