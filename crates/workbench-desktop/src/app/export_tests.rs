//! Headless window tests of export marks and the export panel (M4.2): a
//! synthetic project with mixed-case sensitive headers, binary and partial
//! bodies is opened through the startup path and driven through the real key
//! bindings, clicks and accessibility snapshots.

use super::super::{CaptureSmoke, WorkbenchView, bind_keys, trust::TrustSmoke};
use super::ExportControl;
use crate::StartupProject;
use gpui_kit::test::{TestAppContextExt, TestQueryExt, TestWindowExt};
use gpui_kit::{
    AnyWindowHandle, AppContext, Bounds, ClipboardItem, ElementId, Entity, Modifiers, Point, Role,
    TestAppContext, WindowBounds, WindowOptions, px, size,
};
use std::path::{Path, PathBuf};
use std::time::Duration;
use workbench_core::{
    BodyCaptureLayer, ExchangeId, FinishExchange, FinishMessage, HeaderFidelity, HeaderField,
    NewBody, NewRequest, NewResponse, Project, TerminalOutcome,
};

const WAIT: Duration = Duration::from_secs(30);
/// Synthetic secrets that must never reach a default export.
const TOKEN: &str = "Bearer synthetic-export-token";
const COOKIE: &str = "sid=synthetic-export-cookie";

/// A synthetic project of three exchanges, oldest first:
/// 1. GET with `AuThorization`, `cOOKIE` and a `Set-COOKIE` response, text body.
/// 2. POST with a binary request body and a truncated binary response body.
/// 3. Plain GET without bodies.
struct Fixture {
    dir: PathBuf,
    path: PathBuf,
    ids: Vec<ExchangeId>,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "workbench-desktop-export-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("export.wbproj");
        let mut project = Project::create(&path).unwrap();
        let body = |len: u64| NewBody {
            capture_layer: BodyCaptureLayer::SyntheticUnframed,
            expected_len: Some(len),
            chunk_limit: None,
        };
        let request =
            |method: &str, path: &str, headers: Vec<HeaderField>, len: Option<u64>| NewRequest {
                connection_id: None,
                stream_id: None,
                method: method.to_string(),
                authority: "export.test".to_string(),
                path: path.to_string(),
                protocol_version: "HTTP/1.1".to_string(),
                headers,
                fidelity: HeaderFidelity::ParsedFields,
                started_at_ms: 1_700_000_000_000,
                body: len.map(body),
            };
        let response = |status: u16, headers: Vec<HeaderField>, len: Option<u64>| NewResponse {
            status_code: status,
            reason_phrase: Some("OK".to_string()),
            protocol_version: "HTTP/1.1".to_string(),
            headers,
            fidelity: HeaderFidelity::ParsedFields,
            recorded_at_ms: 1_700_000_000_001,
            body: len.map(body),
        };
        let mut ids = Vec::new();

        // 1: sensitive headers in mixed case.
        let started = project
            .begin_exchange(&request(
                "GET",
                "/secret",
                vec![
                    HeaderField::text("Host", "export.test"),
                    HeaderField::text("AuThorization", TOKEN),
                    HeaderField::text("cOOKIE", COOKIE),
                    HeaderField::text("X-Plain", "visible"),
                ],
                None,
            ))
            .unwrap();
        project
            .finish_message(started.request_revision_id, &FinishMessage::complete())
            .unwrap();
        let resp = project
            .begin_response(
                started.exchange_id,
                &response(
                    200,
                    vec![HeaderField::text("Set-COOKIE", "session=synthetic-set")],
                    Some(5),
                ),
            )
            .unwrap();
        project
            .append_body_bytes(resp.body_id.unwrap(), b"hello")
            .unwrap();
        project
            .finish_message(resp.revision_id, &FinishMessage::complete())
            .unwrap();
        project
            .finish_exchange(started.exchange_id, &FinishExchange::complete(None, None))
            .unwrap();
        ids.push(started.exchange_id);

        // 2: binary request body, truncated binary response body.
        let req_body = [0u8, 0xff, 0x80, 0x7f];
        let started = project
            .begin_exchange(&request(
                "POST",
                "/upload",
                vec![HeaderField::text("Host", "export.test")],
                Some(req_body.len() as u64),
            ))
            .unwrap();
        project
            .append_body_bytes(started.request_body_id.unwrap(), &req_body)
            .unwrap();
        project
            .finish_message(started.request_revision_id, &FinishMessage::complete())
            .unwrap();
        let resp = project
            .begin_response(started.exchange_id, &response(200, Vec::new(), Some(64)))
            .unwrap();
        project
            .append_body_bytes(resp.body_id.unwrap(), &[0xde, 0xad, 0x00, 0xbe, 0xef])
            .unwrap();
        project
            .finish_message(
                resp.revision_id,
                &FinishMessage {
                    outcome: TerminalOutcome::Truncated,
                    error_category: Some(workbench_core::ErrorCategory::LimitExceeded),
                    reason: Some("synthetic limit".to_string()),
                },
            )
            .unwrap();
        project
            .finish_exchange(
                started.exchange_id,
                &FinishExchange {
                    outcome: TerminalOutcome::Truncated,
                    ended_at_ms: None,
                    duration_ms: None,
                    error_category: Some(workbench_core::ErrorCategory::LimitExceeded),
                    reason: Some("synthetic limit".to_string()),
                },
            )
            .unwrap();
        ids.push(started.exchange_id);

        // 3: plain.
        let started = project
            .begin_exchange(&request(
                "GET",
                "/plain",
                vec![HeaderField::text("Host", "export.test")],
                None,
            ))
            .unwrap();
        project
            .finish_message(started.request_revision_id, &FinishMessage::complete())
            .unwrap();
        let resp = project
            .begin_response(started.exchange_id, &response(204, Vec::new(), None))
            .unwrap();
        project
            .finish_message(resp.revision_id, &FinishMessage::complete())
            .unwrap();
        project
            .finish_exchange(started.exchange_id, &FinishExchange::complete(None, None))
            .unwrap();
        ids.push(started.exchange_id);

        project.close().unwrap();
        Self { dir, path, ids }
    }

    /// History row of exchange `n` (1-based, oldest first); row 0 is newest.
    fn row(&self, n: usize) -> usize {
        self.ids.len() - n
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
        let (window, view) = gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(1200.), px(900.)),
                })),
                ..Default::default()
            },
            cx,
            |window, cx| {
                cx.new(|cx| {
                    WorkbenchView::new(
                        false,
                        CaptureSmoke::Off,
                        TrustSmoke::Off,
                        0,
                        Some(StartupProject::Open(project)),
                        window,
                        cx,
                    )
                })
            },
        )
        .expect("open the workbench window");
        (window, view)
    })
}

/// Opens `fixture` and waits for its whole history.
async fn open_loaded(
    cx: &mut TestAppContext,
    fixture: &Fixture,
) -> (AnyWindowHandle, Entity<WorkbenchView>) {
    let (handle, view) = open(cx, &fixture.path);
    let rows = fixture.ids.len();
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.complete() && b.session.row_count() == rows)
    })
    .await;
    render(handle, cx);
    (handle, view)
}

fn render(handle: AnyWindowHandle, cx: &mut TestAppContext) {
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    cx.run_until_parked();
}

fn press(handle: AnyWindowHandle, cx: &mut TestAppContext, key: &str) {
    cx.update_window(handle, |_, window, cx| window.press(key, cx))
        .unwrap();
    cx.run_until_parked();
    render(handle, cx);
}

fn click(handle: AnyWindowHandle, cx: &mut TestAppContext, id: impl Into<ElementId>) {
    let id = id.into();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click(id, cx);
    })
    .unwrap();
    cx.run_until_parked();
    render(handle, cx);
}

fn ctrl_click_row(handle: AnyWindowHandle, cx: &mut TestAppContext, row: usize) {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click_with_modifiers(("history-row", row), Modifiers::control(), cx);
    })
    .unwrap();
    cx.run_until_parked();
    render(handle, cx);
}

fn label(handle: AnyWindowHandle, cx: &mut TestAppContext, id: &'static str) -> String {
    cx.update_window(handle, |_, window, _| {
        window
            .find(id)
            .label()
            .map(str::to_string)
            .unwrap_or_default()
    })
    .unwrap()
}

fn present(handle: AnyWindowHandle, cx: &mut TestAppContext, id: &'static str) -> bool {
    cx.update_window(handle, |_, window, _| window.try_find(id).is_some())
        .unwrap()
}

fn marks(view: &Entity<WorkbenchView>, cx: &mut TestAppContext) -> Vec<ExchangeId> {
    view.read_with(cx, |this, _| this.export.marks.iter().copied().collect())
}

/// Clicks Preview and waits for the plan.
async fn preview(handle: AnyWindowHandle, view: &Entity<WorkbenchView>, cx: &mut TestAppContext) {
    click(handle, cx, ExportControl::Preview.id());
    cx.wait_for(handle, WAIT, |_, cx| {
        let ui = &view.read(cx).export;
        !ui.preparing && (ui.plan.is_some() || ui.prepare_error.is_some())
    })
    .await;
    render(handle, cx);
    view.read_with(cx, |this, _| {
        assert_eq!(this.export.prepare_error, None);
        assert!(this.export_plan_current());
    });
}

async fn wait_written(
    handle: AnyWindowHandle,
    view: &Entity<WorkbenchView>,
    cx: &mut TestAppContext,
) {
    cx.wait_for(handle, WAIT, |_, cx| !view.read(cx).export.writing)
        .await;
    render(handle, cx);
}

fn temp_dir(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "workbench-desktop-export-out-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// Space marks the cursor row, Ctrl+click marks another without moving the
/// cursor, the count and per-row indicators follow, Clear empties the set,
/// and closing the project drops the marks.
#[gpui_kit::test]
async fn marks_toggle_by_space_and_ctrl_click_count_and_clear(cx: &mut TestAppContext) {
    let fixture = Fixture::new("marks");
    let (handle, view) = open_loaded(cx, &fixture).await;
    assert_eq!(
        label(handle, cx, "export-mark-count"),
        "0 exchanges marked for export"
    );

    press(handle, cx, "ctrl-1");
    press(handle, cx, "home");
    press(handle, cx, "space");
    assert_eq!(marks(&view, cx), vec![fixture.ids[2]]);
    assert_eq!(
        label(handle, cx, "export-mark-count"),
        "1 exchange marked for export"
    );
    cx.update_window(handle, |_, window, _| {
        let mark = window.find(("export-mark", 0usize));
        assert_eq!(mark.role(), Some(Role::CheckBox));
        assert_eq!(mark.checked(), Some(true));
        assert_eq!(mark.label(), Some("Mark exchange 3 for export"));
        assert!(
            window
                .find(("history-row", 0usize))
                .label()
                .is_some_and(|l| l.ends_with(", marked for export"))
        );
        assert_eq!(window.find(("export-mark", 1usize)).checked(), Some(false));
    })
    .unwrap();

    // Ctrl+click marks the oldest row and leaves the cursor on row 0.
    ctrl_click_row(handle, cx, fixture.row(1));
    assert_eq!(marks(&view, cx), vec![fixture.ids[0], fixture.ids[2]]);
    view.read_with(cx, |this, _| {
        assert_eq!(
            this.browse.as_ref().unwrap().session.selected_row(),
            Some(0)
        );
    });
    assert_eq!(
        label(handle, cx, "export-mark-count"),
        "2 exchanges marked for export"
    );

    // Space again unmarks the cursor row; a plain click only moves the cursor.
    press(handle, cx, "space");
    assert_eq!(marks(&view, cx), vec![fixture.ids[0]]);
    click(handle, cx, ("history-row", 1usize));
    assert_eq!(marks(&view, cx), vec![fixture.ids[0]]);
    view.read_with(cx, |this, _| {
        assert_eq!(
            this.browse.as_ref().unwrap().session.selected_row(),
            Some(1)
        );
    });

    click(handle, cx, "export-clear-marks-bar");
    assert!(marks(&view, cx).is_empty());
    assert!(!present(handle, cx, "export-clear-marks-bar"));

    ctrl_click_row(handle, cx, 0);
    assert_eq!(marks(&view, cx).len(), 1);
    press(handle, cx, "ctrl-shift-e");
    view.update(cx, |this, cx| this.close_project(cx));
    cx.wait_for(handle, WAIT, |_, cx| {
        let this = view.read(cx);
        this.core.project_info().is_none() && !this.core.project_busy()
    })
    .await;
    render(handle, cx);
    view.read_with(cx, |this, _| {
        assert!(this.export.marks.is_empty());
        assert!(!this.export.panel_open);
        assert!(this.export.plan.is_none());
    });
    assert!(!present(handle, cx, "export-panel"));
    assert!(!present(handle, cx, "export-mark-count"));
}

/// Ctrl+Shift+E opens the panel focused on its first control with both
/// opt-ins off; the preview lists the omitted mixed-case sensitive headers per
/// exchange and direction, the bodies with their ranges and completeness,
/// size and digest, and the exact output; Escape closes it and returns focus
/// to the history.
#[gpui_kit::test]
async fn default_preview_lists_omitted_sensitive_headers_and_bodies(cx: &mut TestAppContext) {
    let fixture = Fixture::new("defaults");
    let (handle, view) = open_loaded(cx, &fixture).await;
    ctrl_click_row(handle, cx, fixture.row(1));
    ctrl_click_row(handle, cx, fixture.row(2));

    press(handle, cx, "ctrl-shift-e");
    cx.update_window(handle, |_, window, _| {
        let panel = window.find("export-panel");
        assert_eq!(panel.label(), Some("Export marked exchanges"));
        let json = window.find(ExportControl::FormatJson.id());
        assert_eq!(json.role(), Some(Role::RadioButton));
        assert_eq!(json.checked(), Some(true));
        assert_eq!(json.focused(), Some(true));
        for control in [ExportControl::Bodies, ExportControl::Sensitive] {
            let el = window.find(control.id());
            assert_eq!(el.role(), Some(Role::CheckBox));
            assert_eq!(el.checked(), Some(false), "{control:?} defaults off");
        }
        assert!(window.try_find("export-bodies-warning").is_none());
        assert!(window.try_find("export-sensitive-warning").is_none());
        // Export is unavailable before a preview.
        assert_eq!(
            window.find(ExportControl::Export.id()).description(),
            Some("Unavailable: Preview the export first.")
        );
    })
    .unwrap();

    // Tab walks the panel's controls in order and Shift+Tab walks back;
    // Enter on Preview activates it.
    let assert_focused = |cx: &mut TestAppContext, control: ExportControl| {
        cx.update_window(handle, |_, window, _| {
            assert_eq!(
                window.find(control.id()).focused(),
                Some(true),
                "{control:?} focused"
            );
        })
        .unwrap();
    };
    let forward = [
        ExportControl::FormatCsv,
        ExportControl::Bodies,
        ExportControl::Sensitive,
        ExportControl::Preview,
    ];
    for control in forward {
        press(handle, cx, "tab");
        assert_focused(cx, control);
    }
    for control in [
        ExportControl::Sensitive,
        ExportControl::Bodies,
        ExportControl::FormatCsv,
        ExportControl::FormatJson,
    ] {
        press(handle, cx, "shift-tab");
        assert_focused(cx, control);
    }
    for control in forward {
        press(handle, cx, "tab");
        assert_focused(cx, control);
    }
    press(handle, cx, "enter");
    cx.wait_for(handle, WAIT, |_, cx| view.read(cx).export.plan.is_some())
        .await;
    render(handle, cx);

    let (text, sha, len) = view.read_with(cx, |this, _| {
        let plan = this.export.plan.as_ref().unwrap();
        let p = plan.preview();
        assert_eq!(p.exchange_ids, vec![fixture.ids[0], fixture.ids[1]]);
        (plan.text().to_string(), p.sha256.clone(), p.byte_len)
    });
    assert!(!text.contains("synthetic-export-token"));
    assert!(!text.contains("synthetic-export-cookie"));
    assert!(!text.contains("synthetic-set"));

    let (a, b) = (fixture.ids[0], fixture.ids[1]);
    let summary = label(handle, cx, "export-summary");
    assert_eq!(
        summary,
        format!("JSON · 2 exchanges: #{a}, #{b} · {len} bytes · SHA-256 {sha}")
    );
    assert!(label(handle, cx, "export-fields").starts_with("Fields: "));
    cx.update_window(handle, |_, window, _| {
        let omitted = window.find("export-omitted-headers");
        assert_eq!(omitted.role(), Some(Role::List));
        assert_eq!(omitted.label(), Some("Omitted sensitive headers: 3 values"));
        let items: Vec<String> = window
            .find_all_by_role(Role::ListItem)
            .iter()
            .filter_map(|e| e.label().map(str::to_string))
            .collect();
        assert!(
            items.contains(&format!(
                "#{a} request: AuThorization, cOOKIE (value omitted)"
            )),
            "{items:?}"
        );
        assert!(items.contains(&format!("#{a} response: Set-COOKIE (value omitted)")));
        assert!(window.try_find("export-included-headers").is_none());
        assert_eq!(
            window.find("export-bodies").label(),
            Some("Bodies: 3 stored, 1 partial, 0 bytes included")
        );
        assert!(items.iter().any(|l| l.starts_with(&format!(
            "#{b} response body: committed 0..5, expected 64, truncated"
        )) && l.contains("content omitted")
            && l.ends_with("PARTIAL: only the committed prefix exists")));
        assert!(items.iter().any(|l| l.starts_with(&format!(
            "#{b} request body: committed 0..4, expected 4, complete"
        ))));
        assert_eq!(
            window.find("export-output-note").label(),
            Some(format!("Exact output: all {len} bytes shown.").as_str())
        );
        assert!(window.find("export-output").visible());
        assert!(window.try_find("export-stale").is_none());
        assert!(window.find("export-snapshot-note").visible());
        assert_eq!(
            window.find(ExportControl::Export.id()).description(),
            None,
            "Export is available after a preview"
        );
    })
    .unwrap();

    press(handle, cx, "escape");
    view.read_with(cx, |this, _| assert!(!this.export.panel_open));
    assert!(!present(handle, cx, "export-panel"));
    cx.update_window(handle, |_, window, _| {
        assert_eq!(window.find("history").focused(), Some(true));
    })
    .unwrap();
}

/// Turning an opt-in on warns and makes the preview stale; Export does
/// nothing until the next preview. Changing marks does the same.
#[gpui_kit::test]
async fn option_or_mark_changes_make_the_preview_stale(cx: &mut TestAppContext) {
    let fixture = Fixture::new("stale");
    let (handle, view) = open_loaded(cx, &fixture).await;
    ctrl_click_row(handle, cx, fixture.row(1));
    press(handle, cx, "ctrl-shift-e");
    preview(handle, &view, cx).await;
    let out = temp_dir("stale");

    for (control, warning) in [
        (ExportControl::Bodies, "export-bodies-warning"),
        (ExportControl::Sensitive, "export-sensitive-warning"),
    ] {
        click(handle, cx, control.id());
        assert!(present(handle, cx, warning));
        assert!(present(handle, cx, "export-stale"));
        view.read_with(cx, |this, _| {
            assert!(!this.export_plan_current());
            assert!(this.export_blocked_reason().is_some());
        });
        cx.update_window(handle, |_, window, _| {
            assert_eq!(
                window.find(ExportControl::Export.id()).description(),
                Some(
                    "Unavailable: The marks or options changed since the preview. Preview again before exporting."
                )
            );
        })
        .unwrap();
        let target = out.join("stale.json");
        view.update(cx, |this, cx| this.export_traffic_to(&target, cx));
        cx.run_until_parked();
        assert!(!target.exists(), "a stale plan is never written");
        // Turning it back off describes the previewed choice again.
        click(handle, cx, control.id());
        assert!(!present(handle, cx, "export-stale"));
        assert!(!present(handle, cx, warning));
    }

    ctrl_click_row(handle, cx, fixture.row(3));
    assert!(present(handle, cx, "export-stale"));
    view.read_with(cx, |this, _| assert!(!this.export_plan_current()));
    preview(handle, &view, cx).await;
    assert!(!present(handle, cx, "export-stale"));
    view.read_with(cx, |this, _| {
        let plan = this.export.plan.as_ref().unwrap();
        assert_eq!(
            plan.preview().exchange_ids,
            vec![fixture.ids[0], fixture.ids[2]]
        );
    });
    let _ = std::fs::remove_dir_all(out);
}

/// Live capture after a preview adds a history row but leaves the plan's
/// exchanges, bytes and currency unchanged.
#[gpui_kit::test]
async fn live_append_after_preview_keeps_the_plan(cx: &mut TestAppContext) {
    let fixture = Fixture::new("live");
    let (handle, view) = open_loaded(cx, &fixture).await;
    ctrl_click_row(handle, cx, fixture.row(1));
    press(handle, cx, "ctrl-shift-e");
    preview(handle, &view, cx).await;
    let (ids, sha) = view.read_with(cx, |this, _| {
        let p = this.export.plan.as_ref().unwrap().preview();
        (p.exchange_ids.clone(), p.sha256.clone())
    });

    view.update(cx, |this, cx| {
        this.listener_addr_input = "127.0.0.1:0".to_string();
        this.toggle_capture(cx);
    });
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).core.listener_state().is_listening()
    })
    .await;
    let bind_addr = view.read_with(cx, |this, _| {
        this.core.listener_state().bind_addr().expect("listening")
    });
    std::thread::spawn(move || super::super::capture::run_test_binary_exchange(bind_addr))
        .join()
        .expect("exchange thread")
        .expect("loopback exchange through the listener");
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.row_count() == 4)
    })
    .await;
    render(handle, cx);

    view.read_with(cx, |this, _| {
        assert!(this.core.listener_state().is_listening());
        assert!(this.export_plan_current());
        let p = this.export.plan.as_ref().unwrap().preview();
        assert_eq!(p.exchange_ids, ids);
        assert_eq!(p.sha256, sha);
        assert_eq!(this.export.marks.len(), 1);
    });
    assert!(!present(handle, cx, "export-stale"));

    view.update(cx, |this, cx| this.toggle_capture(cx));
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).core.listener_state().is_stopped()
    })
    .await;
}

/// Marks are explicit IDs, independent of the history filter: a marked row
/// the filter hides stays marked, a row marked while filtered joins it, and a
/// late capture that matches the filter is shown but never exported unless
/// marked. Preview and the written file name exactly the marked IDs, with
/// default redactions, and clearing the filter changes neither.
#[gpui_kit::test]
async fn filtered_history_exports_only_marked_ids(cx: &mut TestAppContext) {
    let fixture = Fixture::new("filter");
    let (handle, view) = open_loaded(cx, &fixture).await;
    let (secret_get, upload_post, plain_get) = (fixture.ids[0], fixture.ids[1], fixture.ids[2]);
    let rows = |view: &Entity<WorkbenchView>, cx: &mut TestAppContext| {
        view.read_with(cx, |this, _| {
            let session = &this.browse.as_ref().unwrap().session;
            (0..session.row_count())
                .map(|i| session.row(i).unwrap().id)
                .collect::<Vec<_>>()
        })
    };

    // Mark the GET with sensitive headers, then filter it out of view.
    ctrl_click_row(handle, cx, fixture.row(1));
    assert_eq!(marks(&view, cx), vec![secret_get]);
    press(handle, cx, "ctrl-l");
    cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string("method = POST".into())));
    press(handle, cx, "ctrl-v");
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.complete() && b.session.row_count() == 1)
    })
    .await;
    render(handle, cx);
    assert_eq!(rows(&view, cx), vec![upload_post]);
    assert_eq!(marks(&view, cx), vec![secret_get], "hidden mark kept");

    // Space marks the cursor row of the filtered history.
    press(handle, cx, "ctrl-1");
    press(handle, cx, "home");
    press(handle, cx, "space");
    assert_eq!(marks(&view, cx), vec![secret_get, upload_post]);
    assert!(label(handle, cx, "export-mark-count").contains('2'));

    // A late capture that matches the filter appears but is not marked.
    view.update(cx, |this, cx| {
        this.listener_addr_input = "127.0.0.1:0".to_string();
        this.toggle_capture(cx);
    });
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).core.listener_state().is_listening()
    })
    .await;
    let bind_addr = view.read_with(cx, |this, _| {
        this.core.listener_state().bind_addr().expect("listening")
    });
    std::thread::spawn(move || super::super::capture::run_test_binary_exchange(bind_addr))
        .join()
        .expect("exchange thread")
        .expect("loopback exchange through the listener");
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.row_count() == 2)
    })
    .await;
    render(handle, cx);
    let visible = rows(&view, cx);
    let late = visible[0];
    assert_eq!(visible, vec![late, upload_post]);
    assert!(![secret_get, upload_post, plain_get].contains(&late));
    assert_eq!(marks(&view, cx), vec![secret_get, upload_post]);

    // Preview and export name exactly the marked IDs with default redaction.
    press(handle, cx, "ctrl-shift-e");
    preview(handle, &view, cx).await;
    let text = view.read_with(cx, |this, _| {
        let plan = this.export.plan.as_ref().unwrap();
        let p = plan.preview();
        assert_eq!(p.exchange_ids, vec![secret_get, upload_post]);
        assert!(!p.effective.include_bodies && !p.effective.include_sensitive_headers);
        let omitted: Vec<_> = p
            .omitted_sensitive_headers()
            .map(|h| (h.exchange_id, h.name.as_str()))
            .collect();
        assert_eq!(
            omitted,
            vec![
                (secret_get, "AuThorization"),
                (secret_get, "cOOKIE"),
                (secret_get, "Set-COOKIE"),
            ]
        );
        assert!(p.bodies.iter().all(|b| b.emitted.is_none()));
        plan.text().to_string()
    });
    assert!(!text.contains(TOKEN) && !text.contains(COOKIE));
    assert!(!text.contains("/plain") && !text.contains("/m2.1/echo"));
    assert_eq!(text.matches("\"seq\":").count(), 2);

    let dir = temp_dir("filter");
    let out = dir.join("filtered.json");
    view.update(cx, |this, cx| this.export_traffic_to(&out, cx));
    wait_written(handle, &view, cx).await;
    view.read_with(cx, |this, _| {
        assert_eq!(this.export.write_error, None);
        assert_eq!(this.export.receipt.as_ref().unwrap().exchange_count, 2);
    });
    assert_eq!(std::fs::read_to_string(&out).unwrap(), text);

    // Clearing the filter shows every row; marks and the plan stay as they are.
    press(handle, cx, "ctrl-l");
    press(handle, cx, "escape");
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.row_count() == 4)
    })
    .await;
    render(handle, cx);
    assert_eq!(marks(&view, cx), vec![secret_get, upload_post]);
    view.read_with(cx, |this, _| assert!(this.export_plan_current()));
    assert!(!present(handle, cx, "export-stale"));

    view.update(cx, |this, cx| this.toggle_capture(cx));
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).core.listener_state().is_stopped()
    })
    .await;
    let _ = std::fs::remove_dir_all(&dir);
}

/// Applying a saved filter changes only what the history shows: marks stay
/// as explicit IDs, the preview names exactly them with default redaction,
/// and with both panels open the export controls follow the saved-filter
/// panel in Tab order.
#[gpui_kit::test]
async fn saved_filter_application_keeps_marks_and_tab_order(cx: &mut TestAppContext) {
    let fixture = Fixture::new("saved-filter");
    let (handle, view) = open_loaded(cx, &fixture).await;
    let (secret_get, upload_post, plain_get) = (fixture.ids[0], fixture.ids[1], fixture.ids[2]);
    let row_count = |view: &Entity<WorkbenchView>, cx: &mut TestAppContext| {
        view.read_with(cx, |this, _| {
            this.browse.as_ref().unwrap().session.row_count()
        })
    };
    ctrl_click_row(handle, cx, fixture.row(1));
    ctrl_click_row(handle, cx, fixture.row(3));
    assert_eq!(marks(&view, cx), vec![secret_get, plain_get]);

    // Save `method = POST` as a named filter, then clear the live filter.
    press(handle, cx, "ctrl-l");
    cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string("method = POST".into())));
    press(handle, cx, "ctrl-v");
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.complete() && b.session.row_count() == 1)
    })
    .await;
    press(handle, cx, "ctrl-shift-f");
    cx.update_window(handle, |_, window, cx| window.input("Uploads", cx))
        .unwrap();
    press(handle, cx, "enter");
    cx.wait_for(handle, WAIT, |window, _| {
        window.try_find_by_label("Apply Uploads").is_some()
    })
    .await;
    press(handle, cx, "ctrl-l");
    press(handle, cx, "escape");
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.row_count() == 3)
    })
    .await;

    // Applying it hides both marked rows; the marks remain.
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click(("saved-filter-apply", 0usize), cx)
    })
    .unwrap();
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.complete() && b.session.row_count() == 1)
    })
    .await;
    render(handle, cx);
    assert_eq!(row_count(&view, cx), 1);
    view.read_with(cx, |this, _| {
        assert_eq!(
            this.browse.as_ref().unwrap().session.row(0).unwrap().id,
            upload_post
        );
    });
    assert_eq!(marks(&view, cx), vec![secret_get, plain_get]);

    // With both panels open, export follows the saved-filter panel.
    press(handle, cx, "ctrl-shift-e");
    let export_focus = |cx: &mut TestAppContext| {
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert!(window.try_find("saved-filter-panel").is_some());
            [
                ExportControl::FormatJson,
                ExportControl::FormatCsv,
                ExportControl::Bodies,
                ExportControl::Sensitive,
                ExportControl::Preview,
                ExportControl::Export,
                ExportControl::ClearMarks,
                ExportControl::Close,
            ]
            .into_iter()
            .find(|c| window.find(c.id()).focused() == Some(true))
        })
        .unwrap()
    };
    assert_eq!(export_focus(cx), Some(ExportControl::FormatJson));
    press(handle, cx, "shift-tab");
    assert_eq!(
        export_focus(cx),
        None,
        "saved-filter control precedes export"
    );
    let left_detail = cx
        .update_window(handle, |_, window, cx| {
            !view.read(cx).detail_focus.is_focused(window)
        })
        .unwrap();
    assert!(
        left_detail,
        "a saved-filter control sits between detail and export"
    );
    press(handle, cx, "tab");
    assert_eq!(export_focus(cx), Some(ExportControl::FormatJson));
    press(handle, cx, "tab");
    assert_eq!(export_focus(cx), Some(ExportControl::FormatCsv));

    // Preview and export name exactly the marked IDs with default redaction.
    preview(handle, &view, cx).await;
    let text = view.read_with(cx, |this, _| {
        let plan = this.export.plan.as_ref().unwrap();
        let p = plan.preview();
        assert_eq!(p.exchange_ids, vec![secret_get, plain_get]);
        assert!(!p.effective.include_bodies && !p.effective.include_sensitive_headers);
        assert_eq!(p.omitted_sensitive_headers().count(), 3);
        plan.text().to_string()
    });
    assert!(!text.contains(TOKEN) && !text.contains(COOKIE));
    assert!(!text.contains("/upload"));
    let dir = temp_dir("saved-filter");
    let out = dir.join("saved.json");
    view.update(cx, |this, cx| this.export_traffic_to(&out, cx));
    wait_written(handle, &view, cx).await;
    assert_eq!(std::fs::read_to_string(&out).unwrap(), text);
    let _ = std::fs::remove_dir_all(&dir);
}

/// With an exchange shown, the detail pane's annotation controls and the
/// export panel are both reachable: Tab walks the annotation controls, then
/// every export control in order, and Shift+Tab walks back, without the two
/// interleaving.
#[gpui_kit::test]
async fn export_controls_follow_annotation_controls_in_tab_order(cx: &mut TestAppContext) {
    let fixture = Fixture::new("annotate-tabs");
    let (handle, view) = open_loaded(cx, &fixture).await;
    press(handle, cx, "ctrl-1");
    press(handle, cx, "home");
    cx.wait_for(handle, WAIT, |window, _| {
        window.try_find("annotation-colors").is_some()
    })
    .await;
    press(handle, cx, "ctrl-shift-e");
    let stops: Vec<&'static str> = ExportControl::ALL.iter().map(|c| c.id()).collect();
    let annotation = [
        "annotation-colors",
        "annotation-note",
        "annotation-save",
        "annotation-revert",
        "annotation-remove",
    ];
    let search = [
        "message-search-open",
        "message-search-input",
        "message-search-next",
        "message-search-close",
    ];
    let current = |cx: &mut TestAppContext| -> Option<&'static str> {
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            annotation
                .iter()
                .chain(search.iter())
                .chain(stops.iter())
                .copied()
                .find(|id| {
                    window
                        .try_find(*id)
                        .is_some_and(|e| e.focused() == Some(true))
                })
        })
        .unwrap()
    };
    assert_eq!(current(cx), Some(ExportControl::FormatJson.id()));
    let mut forward = vec![current(cx)];
    for _ in 1..stops.len() {
        press(handle, cx, "tab");
        forward.push(current(cx));
    }
    let expected: Vec<Option<&'static str>> = stops.iter().copied().map(Some).collect();
    assert_eq!(forward, expected, "Tab walks the export controls in order");

    // Back from JSON, Shift+Tab leaves export for the closed message
    // search's "Find in body" button, which follows the annotation controls.
    press(handle, cx, "ctrl-shift-e");
    press(handle, cx, "ctrl-shift-e");
    assert_eq!(current(cx), Some(ExportControl::FormatJson.id()));
    press(handle, cx, "shift-tab");
    assert_eq!(current(cx), Some("message-search-open"));
    press(handle, cx, "shift-tab");
    let before = current(cx);
    assert!(
        before.is_some_and(|id| annotation.contains(&id)),
        "Shift+Tab before the search button reached {before:?}"
    );
    press(handle, cx, "tab");
    press(handle, cx, "tab");
    assert_eq!(current(cx), Some(ExportControl::FormatJson.id()));

    // Open search: the input, Next and Close sit between the annotation
    // controls and export in both directions.
    press(handle, cx, "ctrl-f");
    assert_eq!(current(cx), Some("message-search-input"));
    let open_search = [
        Some("message-search-input"),
        Some("message-search-next"),
        Some("message-search-close"),
        Some(ExportControl::FormatJson.id()),
        Some(ExportControl::FormatCsv.id()),
    ];
    let mut walked_forward = vec![current(cx)];
    for _ in 1..open_search.len() {
        press(handle, cx, "tab");
        walked_forward.push(current(cx));
    }
    assert_eq!(walked_forward, open_search);
    let mut walked_back = vec![current(cx)];
    for _ in 1..open_search.len() {
        press(handle, cx, "shift-tab");
        walked_back.push(current(cx));
    }
    let mut reversed = open_search;
    reversed.reverse();
    assert_eq!(walked_back, reversed);

    // From the annotation colors, Tab walks the annotation and search
    // controls before reaching export.
    press(handle, cx, "ctrl-3");
    press(handle, cx, "shift-tab");
    assert_eq!(current(cx), Some("annotation-colors"));
    let mut walked = Vec::new();
    loop {
        press(handle, cx, "tab");
        let id = current(cx);
        if id == Some(ExportControl::FormatJson.id()) {
            break;
        }
        assert!(
            id.is_some_and(|id| annotation.contains(&id) || search.contains(&id)),
            "Tab from the annotation colors reached {id:?} before export"
        );
        walked.push(id);
        assert!(walked.len() < 12, "Tab never reached export");
    }
    assert_eq!(walked.first(), Some(&Some("annotation-note")));
    assert_eq!(walked.last(), Some(&Some("message-search-close")));

    // A saved note is annotation data, not capture evidence: export schema
    // v1 carries no annotation fields, so the note never reaches the output.
    let shown = view.read_with(cx, |this, _| {
        this.browse.as_ref().unwrap().session.selected().unwrap()
    });
    const NOTE: &str = "synthetic-annotation-note";
    press(handle, cx, "ctrl-3");
    cx.update_window(handle, |_, window, cx| window.input(NOTE, cx))
        .unwrap();
    press(handle, cx, "ctrl-s");
    cx.wait_for(handle, WAIT, |_, cx| {
        let core = &view.read(cx).core;
        !core.annotation_busy()
            && core
                .read_annotation(shown)
                .ok()
                .flatten()
                .is_some_and(|a| a.annotation.note == NOTE)
    })
    .await;
    press(handle, cx, "ctrl-1");
    press(handle, cx, "space");
    assert_eq!(marks(&view, cx), vec![shown]);
    preview(handle, &view, cx).await;
    view.read_with(cx, |this, _| {
        let plan = this.export.plan.as_ref().unwrap();
        assert_eq!(plan.preview().exchange_ids, vec![shown]);
        assert!(!plan.text().contains(NOTE));
        assert!(!plan.text().contains("annotation"));
    });
}

/// Scope labels classify the history but do not select export rows: with an
/// in rule, an out rule and an unlabelled exchange, only the marked IDs are
/// exported, with default redaction, and schema v1 carries no scope data.
/// Opening the scope panel, which sits before the history in Tab order,
/// neither moves focus into export nor makes the preview stale.
#[gpui_kit::test]
async fn scoped_and_unlabelled_rows_export_only_marked_ids(cx: &mut TestAppContext) {
    use workbench_core::ScopeLabel;

    let fixture = Fixture::new("scope");
    let (handle, view) = open_loaded(cx, &fixture).await;
    let (secret_get, upload_post, plain_get) = (fixture.ids[0], fixture.ids[1], fixture.ids[2]);
    let input = |cx: &mut TestAppContext, text: &str| {
        cx.update_window(handle, |_, window, cx| window.input(text, cx))
            .unwrap();
        cx.run_until_parked();
    };

    // Add an in rule and an out rule from the keyboard.
    press(handle, cx, "ctrl-shift-s");
    input(cx, "export.test/secret");
    press(handle, cx, "enter");
    input(cx, "export.test/upload");
    press(handle, cx, "tab");
    press(handle, cx, "space");
    press(handle, cx, "shift-tab");
    press(handle, cx, "enter");
    render(handle, cx);
    let labels = view.read_with(cx, |this, _| {
        let session = &this.browse.as_ref().unwrap().session;
        [secret_get, upload_post, plain_get].map(|id| {
            let row = session.row_of(id).unwrap();
            this.scope_label(session.row(row).unwrap())
        })
    });
    assert_eq!(
        labels,
        [
            Some(ScopeLabel::In),
            Some(ScopeLabel::Out),
            Some(ScopeLabel::Unlabelled)
        ]
    );
    press(handle, cx, "escape");

    // Mark the in-scope and the unlabelled exchange, not the out-of-scope one.
    ctrl_click_row(handle, cx, fixture.row(1));
    ctrl_click_row(handle, cx, fixture.row(3));
    assert_eq!(marks(&view, cx), vec![secret_get, plain_get]);

    press(handle, cx, "ctrl-shift-e");
    preview(handle, &view, cx).await;
    let text = view.read_with(cx, |this, _| {
        let plan = this.export.plan.as_ref().unwrap();
        let p = plan.preview();
        assert_eq!(p.exchange_ids, vec![secret_get, plain_get]);
        assert!(!p.effective.include_bodies && !p.effective.include_sensitive_headers);
        assert_eq!(p.omitted_sensitive_headers().count(), 3);
        plan.text().to_string()
    });
    assert!(!text.contains(TOKEN) && !text.contains(COOKIE));
    assert!(!text.contains("/upload"));
    assert!(!text.contains("scope"), "schema v1 has no scope fields");

    // The scope panel precedes the history in Tab order: opening it takes
    // focus from export without staling the plan, Tab from its pattern input
    // stays out of the export panel, and the shortcut returns to export.
    press(handle, cx, "ctrl-shift-s");
    let export_focused = |cx: &mut TestAppContext| {
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            ExportControl::ALL
                .iter()
                .any(|c| window.find(c.id()).focused() == Some(true))
        })
        .unwrap()
    };
    assert!(!export_focused(cx));
    for _ in 0..4 {
        press(handle, cx, "tab");
        assert!(
            !export_focused(cx),
            "Tab from the scope panel reached export"
        );
    }
    press(handle, cx, "ctrl-shift-s");
    press(handle, cx, "ctrl-shift-e");
    press(handle, cx, "ctrl-shift-e");
    cx.update_window(handle, |_, window, _| {
        assert_eq!(
            window.find(ExportControl::FormatJson.id()).focused(),
            Some(true)
        );
    })
    .unwrap();
    view.read_with(cx, |this, _| assert!(this.export_plan_current()));

    let dir = temp_dir("scope");
    let out = dir.join("scoped.json");
    view.update(cx, |this, cx| this.export_traffic_to(&out, cx));
    wait_written(handle, &view, cx).await;
    view.read_with(cx, |this, _| {
        assert_eq!(this.export.write_error, None);
        assert_eq!(this.export.receipt.as_ref().unwrap().exchange_count, 2);
    });
    assert_eq!(std::fs::read_to_string(&out).unwrap(), text);
    let _ = std::fs::remove_dir_all(&dir);
}

/// Backup and restore run beside export: marks and the preview stay with the
/// project they were made in, so opening the restored copy starts with none.
/// A redacted export from the restored project names exactly its marked IDs,
/// writes the previewed bytes, and refuses to overwrite the restored project
/// or the backup it came from.
#[gpui_kit::test]
async fn export_after_backup_restore_and_project_switch_is_guarded(cx: &mut TestAppContext) {
    use super::super::backup::{BackupOperation, BackupState};

    let fixture = Fixture::new("backup");
    let backup = fixture.dir.join("backup.wbproj");
    let restored = fixture.dir.join("restored.wbproj");
    let (handle, view) = open_loaded(cx, &fixture).await;
    let (secret_get, upload_post) = (fixture.ids[0], fixture.ids[1]);

    // Marks and a preview in the source project.
    ctrl_click_row(handle, cx, fixture.row(3));
    press(handle, cx, "ctrl-shift-e");
    preview(handle, &view, cx).await;

    view.update(cx, |this, cx| {
        this.start_backup_operation(BackupOperation::Backup, backup.clone(), cx)
    });
    cx.wait_for(handle, WAIT, |_, cx| !view.read(cx).backup.busy())
        .await;
    view.update(cx, |this, cx| {
        assert!(matches!(this.backup, BackupState::Complete(_)));
        // Backing up neither changes marks nor stales the preview.
        assert!(this.export_plan_current());
        this.start_backup_operation(
            BackupOperation::Restore(backup.clone()),
            restored.clone(),
            cx,
        )
    });
    cx.wait_for(handle, WAIT, |_, cx| !view.read(cx).backup.busy())
        .await;
    view.update(cx, |this, cx| {
        assert!(matches!(this.backup, BackupState::Complete(_)));
        this.open_project(&restored, cx);
    });
    cx.wait_for(handle, WAIT, |_, cx| {
        let this = view.read(cx);
        !this.core.project_busy()
            && this
                .browse
                .as_ref()
                .is_some_and(|b| b.session.complete() && b.session.row_count() == 3)
    })
    .await;
    render(handle, cx);
    view.read_with(cx, |this, _| {
        assert!(
            this.export.marks.is_empty(),
            "marks stay with their project"
        );
        assert!(this.export.plan.is_none());
        assert!(!this.export.panel_open);
    });

    // Redacted export from the restored project.
    ctrl_click_row(handle, cx, fixture.row(1));
    ctrl_click_row(handle, cx, fixture.row(2));
    assert_eq!(marks(&view, cx), vec![secret_get, upload_post]);
    press(handle, cx, "ctrl-shift-e");
    preview(handle, &view, cx).await;
    let text = view.read_with(cx, |this, _| {
        let plan = this.export.plan.as_ref().unwrap();
        let p = plan.preview();
        assert_eq!(p.exchange_ids, vec![secret_get, upload_post]);
        assert!(!p.effective.include_bodies && !p.effective.include_sensitive_headers);
        assert_eq!(p.omitted_sensitive_headers().count(), 3);
        plan.text().to_string()
    });
    assert!(!text.contains(TOKEN) && !text.contains(COOKIE));
    assert!(!text.contains("/plain"));

    // Neither the restored project nor the backup can be overwritten.
    for target in [&restored, &backup] {
        let before = std::fs::read(target).unwrap();
        view.update(cx, |this, cx| this.export_traffic_to(target, cx));
        wait_written(handle, &view, cx).await;
        view.read_with(cx, |this, _| {
            let error = this.export.write_error.as_deref().unwrap_or_default();
            assert!(error.contains("choose a different name"), "{error}");
            assert!(
                this.export.plan.is_some(),
                "the preview is kept for a retry"
            );
        });
        assert_eq!(std::fs::read(target).unwrap(), before);
    }

    let out = fixture.dir.join("restored-export.json");
    view.update(cx, |this, cx| this.export_traffic_to(&out, cx));
    wait_written(handle, &view, cx).await;
    view.read_with(cx, |this, _| {
        assert_eq!(this.export.write_error, None);
        assert_eq!(this.export.receipt.as_ref().unwrap().exchange_count, 2);
    });
    assert_eq!(std::fs::read_to_string(&out).unwrap(), text);

    view.update(cx, |this, cx| this.close_project(cx));
    cx.wait_for(handle, WAIT, |_, cx| !view.read(cx).core.project_busy())
        .await;
}

/// A failed write shows the error and keeps the plan and panel; a folder as
/// destination is refused; a retry writes exactly the planned bytes and
/// reports path, size, digest and count.
#[gpui_kit::test]
async fn write_failure_keeps_the_plan_and_retry_writes_exact_bytes(cx: &mut TestAppContext) {
    let fixture = Fixture::new("write");
    let (handle, view) = open_loaded(cx, &fixture).await;
    ctrl_click_row(handle, cx, fixture.row(1));
    ctrl_click_row(handle, cx, fixture.row(2));
    press(handle, cx, "ctrl-shift-e");
    click(handle, cx, ExportControl::Bodies.id());
    preview(handle, &view, cx).await;
    let out = temp_dir("write");
    let target = out.join("exchanges.json");

    view.update(cx, |this, cx| {
        this.export.write_fault = Some(10);
        this.export_traffic_to(&target, cx);
    });
    wait_written(handle, &view, cx).await;
    assert!(!target.exists());
    let error = label(handle, cx, "export-error");
    assert!(
        error.starts_with("Export failed: could not write")
            && error.contains("injected export write failure")
            && error.ends_with("choose another destination and export again."),
        "{error}"
    );
    view.read_with(cx, |this, _| {
        assert!(this.export.panel_open);
        assert!(this.export_plan_current());
        assert!(this.export.receipt.is_none());
    });

    // A folder is not a valid destination.
    view.update(cx, |this, cx| this.export_traffic_to(&out, cx));
    wait_written(handle, &view, cx).await;
    assert!(label(handle, cx, "export-error").contains("a folder already has this name"));

    view.update(cx, |this, cx| this.export_traffic_to(&target, cx));
    wait_written(handle, &view, cx).await;
    assert!(!present(handle, cx, "export-error"));
    let (text, sha, name) = view.read_with(cx, |this, _| {
        let plan = this.export.plan.as_ref().unwrap();
        (
            plan.text().to_string(),
            plan.preview().sha256.clone(),
            plan.suggested_file_name(),
        )
    });
    assert_eq!(name, "exchanges-2.json");
    assert_eq!(std::fs::read(&target).unwrap(), text.as_bytes());
    let result = label(handle, cx, "export-result");
    assert_eq!(
        result,
        format!(
            "Exported 2 exchanges (JSON, {} bytes, SHA-256 {sha}) to {}",
            text.len(),
            target.display()
        )
    );
    let receipt = view.read_with(cx, |this, _| this.export.receipt.clone().unwrap());
    assert_eq!(receipt.exchange_count, 2);
    assert_eq!(receipt.byte_len, text.len());
    let _ = std::fs::remove_dir_all(out);
}

/// CSV turns both opt-ins off and makes them unavailable with a note; its
/// preview carries metadata only.
#[gpui_kit::test]
async fn csv_disables_the_opt_ins(cx: &mut TestAppContext) {
    let fixture = Fixture::new("csv");
    let (handle, view) = open_loaded(cx, &fixture).await;
    ctrl_click_row(handle, cx, fixture.row(1));
    press(handle, cx, "ctrl-shift-e");
    click(handle, cx, ExportControl::Bodies.id());
    click(handle, cx, ExportControl::Sensitive.id());
    view.read_with(cx, |this, _| {
        assert!(this.export.options.include_bodies);
        assert!(this.export.options.include_sensitive_headers);
    });

    click(handle, cx, ExportControl::FormatCsv.id());
    assert!(present(handle, cx, "export-csv-note"));
    for control in [ExportControl::Bodies, ExportControl::Sensitive] {
        click(handle, cx, control.id());
        cx.update_window(handle, |_, window, _| {
            let el = window.find(control.id());
            assert_eq!(el.checked(), Some(false));
            assert_eq!(
                el.description(),
                Some("Unavailable: CSV metadata never contains headers or bodies")
            );
        })
        .unwrap();
    }
    view.read_with(cx, |this, _| {
        assert!(!this.export.options.include_bodies);
        assert!(!this.export.options.include_sensitive_headers);
    });
    assert!(!present(handle, cx, "export-bodies-warning"));
    assert!(!present(handle, cx, "export-sensitive-warning"));

    preview(handle, &view, cx).await;
    assert!(label(handle, cx, "export-summary").starts_with("CSV metadata · 1 exchange"));
    assert!(present(handle, cx, "export-csv-contents"));
    assert!(!present(handle, cx, "export-omitted-headers"));
    view.read_with(cx, |this, _| {
        let plan = this.export.plan.as_ref().unwrap();
        assert!(!plan.text().contains("AuThorization"));
        assert!(!plan.text().contains("synthetic-export"));
        assert_eq!(plan.suggested_file_name(), "exchanges-1.csv");
    });
}
