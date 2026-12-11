//! Headless window tests of history read failures: the workbench view opens a
//! synthetic stored project through its startup path, a damaged row fails a
//! history page, and the test retries it through the real key bindings, Tab
//! order and Retry button click after repairing the row.

use super::backup::{BackupOperation, BackupState};
use super::{WorkbenchView, bind_keys};
use crate::StartupProject;
use gpui_kit::test::{TestAppContextExt, TestQueryExt, TestWindowExt};
use gpui_kit::{
    AnyWindowHandle, AppContext, Bounds, ClipboardItem, Entity, Point, Role, ScrollStrategy,
    TestAppContext, WindowBounds, WindowOptions, px, size,
};
use std::path::{Path, PathBuf};
use std::time::Duration;
use workbench_core::Project;
use workbench_core::browse::DEFAULT_PAGE_SIZE;
use workbench_core::fixture::{self, DEFAULT_SEED, StoreOptions};

pub(super) const WAIT: Duration = Duration::from_secs(30);
const RETRY_LABEL: &str = "Retry reading history (F5)";

#[gpui_kit::test]
async fn desktop_backup_and_restore_preserve_capture_and_reopen_evidence(cx: &mut TestAppContext) {
    let fixture = Fixture::new("backup-restore", 12);
    let backup = fixture.dir.join("backup.wbproj");
    let restored = fixture.dir.join("restored.wbproj");
    let (handle, view) = open(cx, &fixture.path);
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).core.project_info().is_some()
    })
    .await;
    let active_path = view.read_with(cx, |this, _| this.core.project_info().unwrap().path.clone());

    view.update(cx, |this, cx| {
        this.listener_addr_input = "127.0.0.1:0".into();
        this.toggle_capture(cx);
    });
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).core.listener_state().is_listening()
    })
    .await;

    let (exchange_id, body_id, expected) = view.read_with(cx, |this, _| {
        let reader = this.core.open_reader().unwrap();
        reader
            .list_exchanges(workbench_core::ListOrder::Descending, None, None)
            .unwrap()
            .into_iter()
            .find_map(|summary| {
                let detail = reader.read_exchange(summary.id).unwrap();
                let body = detail.response?.body?;
                let range = reader.read_body_range(body.id, 0, 1024).unwrap();
                (!range.bytes.is_empty()).then_some((summary.id, body.id, range.bytes))
            })
            .expect("fixture contains a recorded response body")
    });

    press(handle, cx, "ctrl-shift-r");
    assert!(cx.did_prompt_for_paths());
    press(handle, cx, "ctrl-shift-w");
    view.read_with(cx, |this, _| {
        assert!(this.project_picker_open);
        assert!(!this.core.project_busy());
    });
    cx.simulate_path_prompt_response(|_| None);
    cx.wait_for(handle, WAIT, |_, cx| !view.read(cx).project_picker_open)
        .await;

    view.update(cx, |this, cx| {
        this.start_backup_operation(BackupOperation::Backup, backup.clone(), cx);
        assert!(matches!(this.backup, BackupState::Running("Backup")));
        this.open_project(&restored, cx);
        this.close_project(cx);
        assert!(!this.core.project_busy());
    });
    cx.wait_for(handle, WAIT, |_, cx| !view.read(cx).backup.busy())
        .await;
    view.update(cx, |this, cx| {
        assert!(matches!(this.backup, BackupState::Complete(_)));
        assert!(this.core.listener_state().is_listening());
        this.start_backup_operation(
            BackupOperation::Restore(backup.clone()),
            fixture.path.clone(),
            cx,
        );
    });
    cx.wait_for(handle, WAIT, |_, cx| !view.read(cx).backup.busy())
        .await;
    view.update(cx, |this, cx| {
        assert!(matches!(this.backup, BackupState::Failed(_)));
        this.start_backup_operation(BackupOperation::Restore(backup), restored.clone(), cx);
        assert!(matches!(this.backup, BackupState::Running("Restore")));
    });
    cx.wait_for(handle, WAIT, |_, cx| !view.read(cx).backup.busy())
        .await;
    view.update(cx, |this, cx| {
        assert!(matches!(this.backup, BackupState::Complete(_)));
        assert_eq!(this.core.project_info().unwrap().path, active_path);
        assert!(this.core.listener_state().is_listening());
        this.open_project(&restored, cx);
    });
    cx.wait_for(handle, WAIT, |_, cx| !view.read(cx).core.project_busy())
        .await;
    view.read_with(cx, |this, _| {
        assert_eq!(
            std::fs::canonicalize(&this.core.project_info().unwrap().path).unwrap(),
            std::fs::canonicalize(&restored).unwrap()
        );
        assert_eq!(this.core.exchange_count().unwrap(), 12);
        let detail = this.core.read_exchange(exchange_id).unwrap();
        assert_eq!(detail.response.unwrap().body.unwrap().id, body_id);
        assert_eq!(
            this.core.read_body_range(body_id, 0, 1024).unwrap().bytes,
            expected
        );
    });
    view.update(cx, |this, cx| this.close_project(cx));
    cx.wait_for(handle, WAIT, |_, cx| !view.read(cx).core.project_busy())
        .await;
}

/// A stored synthetic project in its own temporary directory.
pub(super) struct Fixture {
    dir: PathBuf,
    pub(super) path: PathBuf,
}

impl Fixture {
    pub(super) fn new(name: &str, rows: u64) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "workbench-desktop-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history.wbproj");
        let mut project = Project::create(&path).unwrap();
        fixture::store_history(
            &mut project,
            &StoreOptions {
                seed: DEFAULT_SEED,
                rows,
                large_bodies: false,
                leave_last_active: false,
            },
        )
        .unwrap();
        project.close().unwrap();
        Self { dir, path }
    }

    /// Stores a state outside the schema's set on history row `row`
    /// (0 = newest), so reading its page fails. Returns the state to restore.
    fn damage(&self, row: u64) -> String {
        let conn = connect(&self.path);
        let seq = seq_of(&conn, row);
        let state: String = conn
            .query_row("SELECT state FROM exchanges WHERE seq = ?1", [seq], |r| {
                r.get(0)
            })
            .unwrap();
        conn.pragma_update(None, "ignore_check_constraints", true)
            .unwrap();
        let changed = conn
            .execute(
                "UPDATE exchanges SET state = 'corrupt' WHERE seq = ?1",
                [seq],
            )
            .unwrap();
        assert_eq!(changed, 1);
        state
    }

    fn repair(&self, row: u64, state: &str) {
        let conn = connect(&self.path);
        let seq = seq_of(&conn, row);
        let changed = conn
            .execute(
                "UPDATE exchanges SET state = ?1 WHERE seq = ?2",
                rusqlite::params![state, seq],
            )
            .unwrap();
        assert_eq!(changed, 1);
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn connect(path: &Path) -> rusqlite::Connection {
    let conn = rusqlite::Connection::open(path).unwrap();
    conn.busy_timeout(Duration::from_secs(5)).unwrap();
    conn
}

fn seq_of(conn: &rusqlite::Connection, row: u64) -> i64 {
    conn.query_row(
        "SELECT seq FROM exchanges ORDER BY seq DESC LIMIT 1 OFFSET ?1",
        [i64::try_from(row).unwrap()],
        |r| r.get(0),
    )
    .unwrap()
}

/// Opens the workbench window at the shipped size with `project` opened
/// through the startup `--open` path and the shipped key bindings.
pub(super) fn open(
    cx: &mut TestAppContext,
    project: &Path,
) -> (AnyWindowHandle, Entity<WorkbenchView>) {
    let project = project.to_path_buf();
    cx.update(|cx| {
        gpui_kit::init(cx);
        bind_keys(cx);
        let (window, view) = gpui_kit::open_window(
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
                        super::CaptureSmoke::Off,
                        super::trust::TrustSmoke::Off,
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

fn summary_queries(view: &Entity<WorkbenchView>, cx: &mut TestAppContext) -> u64 {
    view.read_with(cx, |this, _| {
        this.browse
            .as_ref()
            .map_or(0, |b| b.history_stats.summary_queries)
    })
}

fn failure(view: &Entity<WorkbenchView>, cx: &mut TestAppContext) -> Option<String> {
    view.read_with(cx, |this, _| this.history_failure())
}

/// Repaints a few frames and lets background work settle; returns how many
/// history pages were read meanwhile.
fn repaint_reads(
    handle: AnyWindowHandle,
    view: &Entity<WorkbenchView>,
    cx: &mut TestAppContext,
) -> u64 {
    let before = summary_queries(view, cx);
    for _ in 0..5 {
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))
            .unwrap();
        cx.run_until_parked();
    }
    summary_queries(view, cx) - before
}

/// The failure banner and its Retry button, as observed in the last frame.
fn assert_banner(handle: AnyWindowHandle, cx: &mut TestAppContext, message: &str) {
    cx.update_window(handle, |_, window, _| {
        let banner = window.find("history-failure");
        assert_eq!(banner.role(), Some(Role::Alert));
        assert!(
            banner.label().is_some_and(|l| l.starts_with(message)),
            "banner label {:?} does not start with {message:?}",
            banner.label()
        );
        assert!(banner.visible());
        let button = window.find_by_label(RETRY_LABEL);
        assert_eq!(button.role(), Some(Role::Button));
        assert_eq!(button.path(), window.find("history-retry").path());
        assert!(button.visible());
    })
    .unwrap();
}

fn assert_no_banner(handle: AnyWindowHandle, cx: &mut TestAppContext) {
    cx.update_window(handle, |_, window, _| {
        assert!(window.try_find("history-failure").is_none());
        assert!(window.try_find_by_label(RETRY_LABEL).is_none());
    })
    .unwrap();
}

pub(super) fn press(handle: AnyWindowHandle, cx: &mut TestAppContext, key: &str) {
    cx.update_window(handle, |_, window, cx| window.press(key, cx))
        .unwrap();
    cx.run_until_parked();
}

#[gpui_kit::test]
async fn history_filter_keeps_last_valid_rows_and_restores_selection(cx: &mut TestAppContext) {
    let fixture = Fixture::new("history-filter", 20);
    let (handle, view) = open(cx, &fixture.path);
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.row_count() == 20)
    })
    .await;

    press(handle, cx, "ctrl-1");
    press(handle, cx, "home");
    let (selected, other_method, matching_rows) = view.read_with(cx, |this, _| {
        let session = &this.browse.as_ref().unwrap().session;
        let first = session.row(0).unwrap();
        let rows = (0..20).map(|index| session.row(index).unwrap());
        let other_method = rows
            .clone()
            .find(|row| row.method != first.method)
            .unwrap()
            .method
            .clone();
        let count = rows.filter(|row| row.method == other_method).count();
        (first.id, other_method, count)
    });

    press(handle, cx, "ctrl-l");
    cx.update(|cx| {
        cx.write_to_clipboard(ClipboardItem::new_string(format!(
            "method = {other_method}"
        )));
    });
    press(handle, cx, "ctrl-v");
    cx.wait_for(handle, WAIT, |window, cx| {
        let view = view.read(cx);
        view.browse.as_ref().unwrap().session.row_count() == matching_rows
            && window
                .try_find_by_label("The selected exchange is hidden by the history filter.")
                .is_some()
    })
    .await;
    let filtered_session = view.read_with(cx, |this, _| {
        let browse = this.browse.as_ref().unwrap();
        assert_eq!(browse.selection, Some(selected));
        assert_eq!(browse.session.selected(), None);
        browse.session.session()
    });

    cx.update(|cx| {
        cx.write_to_clipboard(ClipboardItem::new_string(
            " and host = localhost:8080".into(),
        ));
    });
    press(handle, cx, "ctrl-v");
    cx.wait_for(handle, WAIT, |window, _| {
        window.try_find("filter-error").is_some()
    })
    .await;
    view.read_with(cx, |this, _| {
        let column = format!("method = {other_method} and host = localhost").len() + 1;
        assert!(this.filter_error.as_ref().unwrap().starts_with(&format!(
            "Filter error at column {column}. Remove the port."
        )));
        let browse = this.browse.as_ref().unwrap();
        assert_eq!(browse.session.session(), filtered_session);
        assert_eq!(browse.session.row_count(), matching_rows);
        assert_eq!(browse.selection, Some(selected));
    });

    press(handle, cx, "escape");
    cx.wait_for(handle, WAIT, |window, cx| {
        let browse = view.read(cx).browse.as_ref().unwrap();
        browse.session.row_count() == 20
            && browse.session.selected() == Some(selected)
            && browse.session.selected_row() == Some(0)
            && window.try_find("filter-error").is_none()
    })
    .await;
}

/// Page zero fails: no row is shown, only the banner. Repainting reads
/// nothing. F5 reads the page again (still failing), then, after repair,
/// Shift+Tab from the history reaches the Retry button and Enter on it reads
/// the history and returns focus to the history.
#[gpui_kit::test]
async fn first_page_failure_retries_from_f5_and_the_focused_button(cx: &mut TestAppContext) {
    let fixture = Fixture::new("page0", 250);
    let state = fixture.damage(0);
    let (handle, view) = open(cx, &fixture.path);
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).history_failure().is_some()
    })
    .await;
    assert_banner(handle, cx, "Could not read the first history page: ");
    assert!(
        failure(&view, cx).unwrap().contains("corrupt"),
        "{:?}",
        failure(&view, cx)
    );
    view.read_with(cx, |this, _| {
        let session = &this.browse.as_ref().unwrap().session;
        assert_eq!(session.row_count(), 0);
        assert!(!session.page_loading());
    });
    assert_eq!(summary_queries(&view, cx), 1);
    assert_eq!(repaint_reads(handle, &view, cx), 0, "repaint read a page");
    assert!(failure(&view, cx).is_some());

    // The shortcut reads the page again; it still fails.
    press(handle, cx, "f5");
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| !b.session.page_loading())
    })
    .await;
    assert_eq!(summary_queries(&view, cx), 2, "F5 did not read the page");
    assert_banner(handle, cx, "Could not read the first history page: ");
    assert_eq!(repaint_reads(handle, &view, cx), 0, "repaint read a page");

    // Keyboard path to the button: the history has focus at startup and the
    // Retry button precedes it in the Tab order.
    fixture.repair(0, &state);
    cx.update_window(handle, |_, window, _| {
        assert_eq!(window.find("history").focused(), Some(true));
    })
    .unwrap();
    press(handle, cx, "shift-tab");
    cx.update_window(handle, |_, window, _| {
        assert_eq!(window.find("history-retry").focused(), Some(true));
    })
    .unwrap();
    press(handle, cx, "enter");
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.row(0).is_some())
    })
    .await;
    assert_eq!(failure(&view, cx), None);
    assert_no_banner(handle, cx);
    cx.update_window(handle, |_, window, _| {
        assert_eq!(window.find("history").focused(), Some(true));
    })
    .unwrap();
}

/// Page one fails while page zero's rows stay usable: the banner names the
/// row after which history stops, the tail row reports it without acting as
/// a control, repainting reads nothing, and clicking Retry after repair reads
/// the rest of the history.
#[gpui_kit::test]
async fn next_page_failure_keeps_page_zero_and_retries_from_the_button(cx: &mut TestAppContext) {
    let page = DEFAULT_PAGE_SIZE as u64;
    let fixture = Fixture::new("page1", page + 50);
    let state = fixture.damage(page + 10);
    let (handle, view) = open(cx, &fixture.path);
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.row_count() > 0)
    })
    .await;
    assert_eq!(failure(&view, cx), None);

    // End in the history selects the last loaded row and reads the next page.
    press(handle, cx, "end");
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).history_failure().is_some()
    })
    .await;
    assert_banner(
        handle,
        cx,
        &format!("Could not read history after row {page}: "),
    );
    view.read_with(cx, |this, _| {
        let session = &this.browse.as_ref().unwrap().session;
        assert_eq!(session.row_count(), DEFAULT_PAGE_SIZE);
        assert!(session.append_error().is_some());
        assert!(session.row(0).is_some());
        assert_eq!(session.selected_row(), Some(DEFAULT_PAGE_SIZE - 1));
    });
    // The banner shortened the list; bring the tail row into view.
    view.update(cx, |this, cx| {
        this.list_scroll
            .scroll_to_item(DEFAULT_PAGE_SIZE, ScrollStrategy::Bottom);
        cx.notify();
    });
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let tail = window.find(("history-row", DEFAULT_PAGE_SIZE));
        assert_eq!(tail.role(), Some(Role::Status));
        assert!(
            tail.label()
                .is_some_and(|l| l.starts_with("Could not read more history: ")
                    && l.ends_with("Retry with F5.")),
            "{:?}",
            tail.label()
        );
    })
    .unwrap();
    assert_eq!(repaint_reads(handle, &view, cx), 0, "repaint read a page");

    fixture.repair(page + 10, &state);
    cx.update_window(handle, |_, window, cx| window.click("history-retry", cx))
        .unwrap();
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.complete())
    })
    .await;
    view.read_with(cx, |this, _| {
        let session = &this.browse.as_ref().unwrap().session;
        assert_eq!(session.row_count() as u64, page + 50);
        assert_eq!(session.selected_row(), Some(DEFAULT_PAGE_SIZE - 1));
    });
    assert_no_banner(handle, cx);
}

/// An evicted page fails to read again when the selection returns to it:
/// the banner reports it, its rows say so, and F5 after repair reads it and
/// completes the pending selection.
#[gpui_kit::test]
async fn evicted_page_refill_failure_retries_from_f5(cx: &mut TestAppContext) {
    let pages = workbench_core::browse::DEFAULT_RESIDENT_PAGES + 2;
    let rows = (pages * DEFAULT_PAGE_SIZE) as u64;
    let fixture = Fixture::new("refill", rows);
    let (handle, view) = open(cx, &fixture.path);
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.row_count() > 0)
    })
    .await;
    // Page through the whole history with End, evicting page zero.
    for _ in 0..pages + 2 {
        press(handle, cx, "end");
        cx.wait_for(handle, WAIT, |_, cx| {
            view.read(cx)
                .browse
                .as_ref()
                .is_some_and(|b| !b.session.page_loading())
        })
        .await;
    }
    view.read_with(cx, |this, _| {
        let session = &this.browse.as_ref().unwrap().session;
        assert!(session.complete(), "history not fully paged");
        assert_eq!(session.row_count() as u64, rows);
        assert!(session.row(0).is_none(), "page zero was not evicted");
    });
    // The list measures its row height by rendering row 0; with page zero
    // evicted that must not read it again on every frame.
    assert_eq!(repaint_reads(handle, &view, cx), 0, "repaint read a page");

    let state = fixture.damage(0);
    press(handle, cx, "home");
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).history_failure().is_some()
    })
    .await;
    assert_banner(handle, cx, "Could not read some history rows again: ");
    cx.update_window(handle, |_, window, _| {
        let row = window.find(("history-row", 0usize));
        assert_eq!(row.role(), Some(Role::ListBoxOption));
        assert!(
            row.label()
                .is_some_and(|l| l.starts_with("Row 1 not read: ") && l.ends_with("Retry with F5.")),
            "{:?}",
            row.label()
        );
    })
    .unwrap();
    assert_eq!(repaint_reads(handle, &view, cx), 0, "repaint read a page");

    fixture.repair(0, &state);
    press(handle, cx, "f5");
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.selected_row() == Some(0) && b.session.row(0).is_some())
    })
    .await;
    assert_eq!(failure(&view, cx), None);
    assert_no_banner(handle, cx);
}

/// Without a failure, F5 reads nothing and says so.
#[gpui_kit::test]
async fn f5_without_a_failure_reads_nothing(cx: &mut TestAppContext) {
    let fixture = Fixture::new("healthy", 20);
    let (handle, view) = open(cx, &fixture.path);
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.complete())
    })
    .await;
    assert_no_banner(handle, cx);
    let before = summary_queries(&view, cx);
    press(handle, cx, "f5");
    assert_eq!(summary_queries(&view, cx), before);
    view.read_with(cx, |this, _| {
        assert_eq!(
            this.snapshot.status_line,
            "No failed history read to retry."
        );
    });
}

fn status_line(view: &Entity<WorkbenchView>, cx: &mut TestAppContext) -> String {
    view.read_with(cx, |this, _| this.snapshot.status_line.clone())
}

fn wait_idle(handle: AnyWindowHandle, view: &Entity<WorkbenchView>, cx: &mut TestAppContext) {
    cx.run_until_parked();
    let view = view.clone();
    let deadline = std::time::Instant::now() + WAIT;
    while view.read_with(cx, |this, _| {
        this.browse
            .as_ref()
            .is_some_and(|b| b.session.page_loading())
    }) {
        assert!(
            std::time::Instant::now() < deadline,
            "page reads did not end"
        );
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))
            .unwrap();
        cx.run_until_parked();
    }
}

/// A failed append is retried after the table scrolled back to the top,
/// where showing rows does not append: F5 reads the page again while it is
/// still damaged and reports the failure, and after repair reads it and
/// reports success.
#[gpui_kit::test]
async fn retry_reads_a_failed_append_after_scrolling_away(cx: &mut TestAppContext) {
    let page = DEFAULT_PAGE_SIZE as u64;
    let fixture = Fixture::new("append-away", page + 50);
    let state = fixture.damage(page + 10);
    let (handle, view) = open(cx, &fixture.path);
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.row_count() > 0)
    })
    .await;
    press(handle, cx, "end");
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).history_failure().is_some()
    })
    .await;
    press(handle, cx, "home");
    wait_idle(handle, &view, cx);
    assert_eq!(repaint_reads(handle, &view, cx), 0, "repaint read a page");
    view.read_with(cx, |this, _| {
        let session = &this.browse.as_ref().unwrap().session;
        assert_eq!(session.selected_row(), Some(0));
        assert!(session.viewport().end < DEFAULT_PAGE_SIZE / 2);
    });

    // Still damaged: F5 reads the page again and reports that it failed.
    let before = summary_queries(&view, cx);
    press(handle, cx, "f5");
    wait_idle(handle, &view, cx);
    assert_eq!(
        summary_queries(&view, cx),
        before + 1,
        "F5 did not read the page"
    );
    assert!(
        status_line(&view, cx).starts_with("Retry failed: 1 of 1 history page read failed again: "),
        "{}",
        status_line(&view, cx)
    );
    assert_banner(
        handle,
        cx,
        &format!("Could not read history after row {page}: "),
    );
    assert_eq!(repaint_reads(handle, &view, cx), 0, "repaint read a page");

    // Repaired: the retry button reads it and the history completes.
    fixture.repair(page + 10, &state);
    cx.update_window(handle, |_, window, cx| window.click("history-retry", cx))
        .unwrap();
    wait_idle(handle, &view, cx);
    assert_eq!(status_line(&view, cx), "Read 1 history page again.");
    view.read_with(cx, |this, _| {
        let session = &this.browse.as_ref().unwrap().session;
        assert!(session.complete());
        assert_eq!(session.row_count() as u64, page + 50);
    });
    assert_eq!(failure(&view, cx), None);
    assert_no_banner(handle, cx);
}

/// A failed refill of an evicted page is retried while the table shows
/// other rows: F5 reads it again without scrolling back to it.
#[gpui_kit::test]
async fn retry_reads_a_failed_refill_off_screen(cx: &mut TestAppContext) {
    let pages = workbench_core::browse::DEFAULT_RESIDENT_PAGES + 2;
    let rows = (pages * DEFAULT_PAGE_SIZE) as u64;
    let fixture = Fixture::new("refill-away", rows);
    let (handle, view) = open(cx, &fixture.path);
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.row_count() > 0)
    })
    .await;
    for _ in 0..pages + 2 {
        press(handle, cx, "end");
        wait_idle(handle, &view, cx);
    }
    let state = fixture.damage(0);
    press(handle, cx, "home");
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).history_failure().is_some()
    })
    .await;
    // Scroll away from the failed page.
    press(handle, cx, "end");
    wait_idle(handle, &view, cx);
    view.read_with(cx, |this, _| {
        let session = &this.browse.as_ref().unwrap().session;
        assert_eq!(session.selected_row(), Some(rows as usize - 1));
        assert!(session.row_error(0).is_some());
        assert!(session.viewport().start > DEFAULT_PAGE_SIZE * 2);
    });
    assert_eq!(repaint_reads(handle, &view, cx), 0, "repaint read a page");

    let before = summary_queries(&view, cx);
    press(handle, cx, "f5");
    wait_idle(handle, &view, cx);
    assert_eq!(
        summary_queries(&view, cx),
        before + 1,
        "F5 did not read the page"
    );
    assert!(
        status_line(&view, cx).starts_with("Retry failed: 1 of 1 history page read failed again: "),
        "{}",
        status_line(&view, cx)
    );
    assert_banner(handle, cx, "Could not read some history rows again: ");

    fixture.repair(0, &state);
    press(handle, cx, "f5");
    wait_idle(handle, &view, cx);
    assert_eq!(
        summary_queries(&view, cx),
        before + 2,
        "F5 did not read the page"
    );
    assert_eq!(status_line(&view, cx), "Read 1 history page again.");
    assert_eq!(failure(&view, cx), None);
    assert_no_banner(handle, cx);
    view.read_with(cx, |this, _| {
        let session = &this.browse.as_ref().unwrap().session;
        assert!(session.complete());
        assert!(session.resident_pages() <= workbench_core::browse::DEFAULT_RESIDENT_PAGES);
    });
    assert_eq!(repaint_reads(handle, &view, cx), 0, "repaint read a page");
}

/// The first visible row follows the scroll offset in rows: one row down
/// is row 1, and Down with no selection after scrolling to row 50 selects
/// row 50.
#[gpui_kit::test]
async fn top_row_counts_rows_for_keyboard_selection(cx: &mut TestAppContext) {
    let fixture = Fixture::new("top-row", 250);
    let (handle, view) = open(cx, &fixture.path);
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.row_count() > 0)
    })
    .await;
    let scroll_to = |row: usize, cx: &mut TestAppContext| {
        view.update(cx, |this, cx| {
            this.list_scroll
                .scroll_to_item_strict(row, ScrollStrategy::Top);
            cx.notify();
        });
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))
            .unwrap();
        wait_idle(handle, &view, cx);
    };
    scroll_to(1, cx);
    view.read_with(cx, |this, _| {
        assert_eq!(super::browse::history_top_row(&this.list_scroll), 1);
    });
    scroll_to(50, cx);
    view.read_with(cx, |this, _| {
        assert_eq!(super::browse::history_top_row(&this.list_scroll), 50);
        assert_eq!(this.browse.as_ref().unwrap().session.selected_row(), None);
    });
    press(handle, cx, "down");
    view.read_with(cx, |this, _| {
        assert_eq!(
            this.browse.as_ref().unwrap().session.selected_row(),
            Some(50)
        );
    });
}

/// Starting the explicit loopback HTTP/1.1 listener from the desktop UI,
/// capturing a binary POST/201 exchange from an owned local origin, verifying
/// live history updates preserve the existing selection without reading body
/// chunks, calling Stop while the project stays open and verifying immediate
/// exact-port rebind, then closing and reopening the project to confirm
/// durable storage.
#[gpui_kit::test]
async fn desktop_capture_preserves_selection_stop_rebinds_and_reopens(cx: &mut TestAppContext) {
    let fixture = Fixture::new("live-capture", 3);
    let (handle, view) = open(cx, &fixture.path);
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.complete() && b.session.row_count() == 3)
    })
    .await;

    // Select row 0 (pre-existing exchange) before capture starts.
    press(handle, cx, "home");
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).browse.as_ref().is_some_and(|b| {
            matches!(
                b.session.detail(),
                workbench_core::browse::DetailPane::Loaded(_)
            )
        })
    })
    .await;
    let initial_selected = view.read_with(cx, |this, _| {
        let session = &this.browse.as_ref().unwrap().session;
        assert_eq!(session.selected_row(), Some(0));
        session.selected().expect("pre-existing row selected")
    });

    // Configure an ephemeral loopback bind address and click "Start capture".
    view.update(cx, |this, cx| {
        this.listener_addr_input = "127.0.0.1:0".to_string();
        cx.notify();
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("listener-toggle", cx);
    })
    .unwrap();
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).core.listener_state().is_listening()
    })
    .await;
    let bind_addr = view.read_with(cx, |this, _| {
        this.core
            .listener_state()
            .bind_addr()
            .expect("listening bind address")
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let status = window.find("listener-status");
        assert_eq!(status.role(), Some(Role::Status));
        assert_eq!(
            status.label(),
            Some(format!("Listening on http://{bind_addr}").as_str())
        );
    })
    .unwrap();

    // Run a real HTTP/1.1 binary POST -> 201 (256 bytes 0x00..=0xFF) exchange
    // via an owned loopback origin and explicit client (strict origin-form check).
    let exchange_thread =
        std::thread::spawn(move || super::capture::run_test_binary_exchange(bind_addr));
    let origin_addr = exchange_thread
        .join()
        .expect("exchange thread")
        .expect("owned loopback exchange via desktop listener");

    // Wait for the committed exchange to appear live at row 0 as Complete.
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).browse.as_ref().is_some_and(|b| {
            b.session.row_count() == 4
                && b.session.row(0).is_some_and(|r| {
                    r.status_code == Some(201) && r.state == workbench_core::ExchangeState::Complete
                })
        })
    })
    .await;

    // Selection must stay pinned to the pre-existing exchange (shifted from row 0 to row 1),
    // and live history refresh must have read zero body chunks.
    let captured_id = view.read_with(cx, |this, _| {
        let browse = this.browse.as_ref().unwrap();
        assert_eq!(browse.history_stats.body_chunk_rows, 0);
        assert_eq!(browse.history_stats.body_range_reads, 0);
        assert_eq!(browse.session.selected(), Some(initial_selected));
        assert_eq!(browse.session.selected_row(), Some(1));
        let top = browse.session.row(0).unwrap();
        assert_eq!(top.method, "POST");
        assert_eq!(top.authority, origin_addr.to_string());
        assert_eq!(top.path, "/m2.1/echo?case=binary");
        assert_eq!(top.status_code, Some(201));
        top.id
    });

    // Focus history via Ctrl+1, select row 0 (the newly captured exchange) via Home,
    // and confirm its 256-byte body loads.
    press(handle, cx, "ctrl-1");
    press(handle, cx, "home");
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).browse.as_ref().is_some_and(|b| {
            matches!(
                b.session.detail(),
                workbench_core::browse::DetailPane::Loaded(d)
                    if d.detail.summary.id == captured_id
                        && matches!(d.body, workbench_core::browse::BodyPane::Ready(_))
            )
        })
    })
    .await;
    view.read_with(cx, |this, _| {
        let workbench_core::browse::DetailPane::Loaded(d) =
            this.browse.as_ref().unwrap().session.detail()
        else {
            unreachable!()
        };
        let workbench_core::browse::BodyPane::Ready(w) = &d.body else {
            unreachable!()
        };
        let expected: Vec<u8> = (0..=255u8).collect();
        assert_eq!(w.bytes, expected);
    });

    // Click "Stop capture" WHILE THE PROJECT IS STILL OPEN and verify exact port rebind.
    cx.update_window(handle, |_, window, cx| {
        window.click("listener-toggle", cx);
    })
    .unwrap();
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).core.listener_state().is_stopped()
    })
    .await;
    view.read_with(cx, |this, _| {
        assert!(
            this.core.project_info().is_some(),
            "project must remain open after Stop"
        );
    });
    let rebound = super::capture::check_test_rebind(bind_addr);
    assert!(rebound.is_ok(), "port not released after Stop: {rebound:?}");

    // Close the project through the desktop view, reopen via core, and verify durability.
    view.update(cx, |this, cx| this.close_project(cx));
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).core.project_info().is_none() && !view.read(cx).core.project_busy()
    })
    .await;

    let mut reopened = workbench_core::WorkbenchCore::new();
    reopened.open_project(&fixture.path).unwrap();
    assert!(!reopened.last_recovery_report().unwrap().recovered_any());
    let detail = reopened.read_exchange(captured_id).unwrap();
    assert_eq!(detail.summary.method, "POST");
    assert_eq!(detail.summary.authority, origin_addr.to_string());
    assert_eq!(detail.summary.path, "/m2.1/echo?case=binary");
    assert_eq!(detail.summary.status_code, Some(201));
    assert_eq!(
        detail.summary.state,
        workbench_core::ExchangeState::Complete
    );
    assert!(detail.summary.duration_ms.is_some());
    let resp_body = detail.response.unwrap().body.unwrap();
    let range = reopened.read_body_range(resp_body.id, 0, 1024).unwrap();
    let expected: Vec<u8> = (0..=255u8).collect();
    assert_eq!(range.bytes, expected);
}

/// An occupied port surfaces an actionable bind error alert while returning
/// the listener to Stopped and keeping the project usable.
#[gpui_kit::test]
async fn desktop_bind_error_shows_actionable_alert_and_stays_visible(cx: &mut TestAppContext) {
    let fixture = Fixture::new("bind-err", 1);
    let (handle, view) = open(cx, &fixture.path);
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.complete())
    })
    .await;

    let occupied = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let occupied_addr = occupied.local_addr().unwrap();

    view.update(cx, |this, cx| {
        this.listener_addr_input = occupied_addr.to_string();
        cx.notify();
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("listener-toggle", cx);
    })
    .unwrap();
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).core.listener_error().is_some()
            && view.read(cx).core.listener_state().is_stopped()
    })
    .await;

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let alert = window.find("listener-error");
        assert_eq!(alert.role(), Some(Role::Alert));
        assert!(
            alert.label().is_some_and(|l| l.contains("already in use")),
            "{:?}",
            alert.label()
        );
        let status = window.find("listener-status");
        assert_eq!(status.label(), Some("Listener stopped"));
    })
    .unwrap();

    drop(occupied);
}

// --- M2.2 interruption: visible terminal states in the desktop ---------------

/// Origin that sends a head and `sent` pattern bytes of a `declared`-byte
/// body, then holds the connection until `release` fires or a timeout.
fn m22_stalled_origin(
    declared: usize,
    sent: usize,
) -> (
    std::net::SocketAddr,
    std::thread::JoinHandle<()>,
    std::sync::mpsc::Sender<()>,
) {
    use std::io::{Read, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let handle = std::thread::spawn(move || {
        let (mut s, _) = listener.accept().unwrap();
        s.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        let mut head = Vec::new();
        let mut byte = [0u8; 1];
        while !head.ends_with(b"\r\n\r\n") {
            if s.read(&mut byte).unwrap() == 0 {
                return;
            }
            head.push(byte[0]);
        }
        let _ = write!(
            s,
            "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {declared}\r\nConnection: close\r\n\r\n"
        );
        let body: Vec<u8> = (0..sent).map(|i| (i % 251) as u8).collect();
        let _ = s.write_all(&body);
        let _ = s.flush();
        let _ = release_rx.recv_timeout(Duration::from_secs(10));
    });
    (addr, handle, release_tx)
}

/// Sends a GET through the listener and reads `want` body bytes, keeping the
/// connection open.
fn m22_client(
    listener: std::net::SocketAddr,
    origin: std::net::SocketAddr,
    want: usize,
) -> std::net::TcpStream {
    use std::io::{Read, Write};
    let mut c = std::net::TcpStream::connect(listener).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(
        c,
        "GET http://{origin}/m2.2 HTTP/1.1\r\nHost: {origin}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        assert_ne!(c.read(&mut byte).unwrap(), 0, "eof in response head");
        head.push(byte[0]);
    }
    let mut body = vec![0u8; want];
    c.read_exact(&mut body).unwrap();
    c
}

/// Sends a GET through the listener and drains until the listener closes or
/// resets the connection (used when storage failure is expected to abort the
/// stream before a fixed byte count is delivered).
fn m22_client_drain_until_abort(
    listener: std::net::SocketAddr,
    origin: std::net::SocketAddr,
) -> Vec<u8> {
    use std::io::{ErrorKind, Read, Write};
    let mut c = std::net::TcpStream::connect(listener).unwrap();
    c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
    c.set_write_timeout(Some(Duration::from_secs(10))).unwrap();
    write!(
        c,
        "GET http://{origin}/m2.2 HTTP/1.1\r\nHost: {origin}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    c.flush().unwrap();
    let mut received = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        match c.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => received.extend_from_slice(&buf[..n]),
            Err(err) if err.kind() == ErrorKind::Interrupted => continue,
            Err(err)
                if matches!(
                    err.kind(),
                    ErrorKind::ConnectionReset
                        | ErrorKind::ConnectionAborted
                        | ErrorKind::BrokenPipe
                        | ErrorKind::UnexpectedEof
                ) =>
            {
                break;
            }
            Err(err) => panic!("client read failed unexpectedly: {err}"),
        }
    }
    received
}

async fn m22_start(
    cx: &mut TestAppContext,
    handle: AnyWindowHandle,
    view: &Entity<WorkbenchView>,
    config: workbench_core::CaptureConfig,
) -> std::net::SocketAddr {
    view.update(cx, |this, cx| this.start_capture_with(config, cx));
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).core.listener_state().is_listening()
    })
    .await;
    view.read_with(cx, |this, _| {
        this.core.listener_state().bind_addr().unwrap()
    })
}

fn m22_alert(handle: AnyWindowHandle, cx: &mut TestAppContext) -> (String, String) {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let alert = window.find("listener-error");
        assert_eq!(alert.role(), Some(Role::Alert));
        let status = window.find("listener-status");
        (
            alert.label().unwrap_or_default().to_string(),
            status.label().unwrap_or_default().to_string(),
        )
    })
    .unwrap()
}

/// M2.1 follow-up: Stop during a stream showed no sign of the unclean drain.
/// The alert now explains the cancellation, and the live history row turns
/// Interrupted without reopening the project.
#[gpui_kit::test]
async fn desktop_stop_mid_stream_shows_unclean_drain_and_interrupted_row(cx: &mut TestAppContext) {
    let fixture = Fixture::new("m22-drain", 1);
    let (handle, view) = open(cx, &fixture.path);
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.complete())
    })
    .await;

    let mut config = workbench_core::CaptureConfig::loopback(0);
    config.drain_timeout = Duration::from_millis(200);
    let listener = m22_start(cx, handle, &view, config).await;
    let (origin, origin_thread, release) = m22_stalled_origin(1 << 20, 4096);
    let client = m22_client(listener, origin, 4096);
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).browse.as_ref().is_some_and(|b| {
            b.session
                .row(0)
                .is_some_and(|r| r.path == "/m2.2" && r.state.is_active())
        })
    })
    .await;

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("listener-toggle", cx);
    })
    .unwrap();
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).core.listener_state().is_stopped()
    })
    .await;
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).browse.as_ref().is_some_and(|b| {
            b.session.row(0).is_some_and(|r| {
                r.path == "/m2.2" && r.state == workbench_core::ExchangeState::Interrupted
            })
        })
    })
    .await;
    view.read_with(cx, |this, _| {
        let row = this.browse.as_ref().unwrap().session.row(0).unwrap();
        assert_eq!(
            row.error_category,
            Some(workbench_core::ErrorCategory::Shutdown)
        );
        assert!(this.core.project_info().is_some());
    });
    let (alert, status) = m22_alert(handle, cx);
    assert!(alert.contains("without a clean drain"), "{alert}");
    assert!(
        alert.contains("1 unfinished exchange(s) marked interrupted"),
        "{alert}"
    );
    assert_eq!(status, "Listener stopped");
    let rebound = super::capture::check_test_rebind(listener);
    assert!(rebound.is_ok(), "{rebound:?}");

    let _ = release.send(());
    origin_thread.join().unwrap();
    drop(client);
}

/// M2.1 follow-up: a storage failure left the listener labelled Listening.
/// With every later write failing (the database cannot even record the
/// failure), the desktop finishes the failed session on its own, stops
/// showing Listening, and keeps the in-memory failure visible.
#[gpui_kit::test]
async fn desktop_storage_failure_stops_listener_and_stays_visible(cx: &mut TestAppContext) {
    let fixture = Fixture::new("m22-storage", 1);
    let (handle, view) = open(cx, &fixture.path);
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.complete())
    })
    .await;

    let faults = workbench_core::StorageFaults::new();
    faults.fail_all_writes_after_bytes(8 * 1024);
    let mut config = workbench_core::CaptureConfig::loopback(0);
    config.faults = Some(faults.clone());
    let listener = m22_start(cx, handle, &view, config).await;
    let (origin, origin_thread, release) = m22_stalled_origin(1 << 20, 64 * 1024);
    // Storage fails after 8 KiB, which immediately aborts active connections,
    // so drain until EOF/reset rather than demanding more bytes than the fault
    // budget allows.
    let received = m22_client_drain_until_abort(listener, origin);
    assert!(
        received.len() < (1 << 20),
        "client must not receive a complete body after storage failure"
    );

    cx.wait_for(handle, WAIT, |_, cx| {
        let this = view.read(cx);
        this.core.listener_state().is_stopped() && this.core.listener_error().is_some()
    })
    .await;
    assert!(faults.commands_failed() > 0);
    let (alert, status) = m22_alert(handle, cx);
    assert!(alert.contains("storage failure"), "{alert}");
    assert!(alert.contains("Capture persistence error"), "{alert}");
    assert!(
        alert.contains("Could not record the final state"),
        "{alert}"
    );
    assert_eq!(status, "Listener stopped");
    view.read_with(cx, |this, _| assert!(this.core.project_info().is_some()));
    let rebound = super::capture::check_test_rebind(listener);
    assert!(rebound.is_ok(), "{rebound:?}");

    let _ = release.send(());
    origin_thread.join().unwrap();

    // The next open honestly marks the unrecordable exchange interrupted.
    view.update(cx, |this, cx| this.close_project(cx));
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).core.project_info().is_none() && !view.read(cx).core.project_busy()
    })
    .await;
    let mut reopened = workbench_core::WorkbenchCore::new();
    reopened.open_project(&fixture.path).unwrap();
    assert_eq!(
        reopened
            .last_recovery_report()
            .unwrap()
            .exchanges_interrupted,
        1
    );
}

// --- M3.1 Desktop local CA trust UI tests -----------------------------------

fn open_with_store(
    cx: &mut TestAppContext,
    project: &Path,
    store: std::sync::Arc<dyn workbench_core::CredentialStore>,
) -> (AnyWindowHandle, Entity<WorkbenchView>) {
    let project = project.to_path_buf();
    cx.update(|cx| {
        gpui_kit::init(cx);
        bind_keys(cx);
        let (window, view) = gpui_kit::open_window(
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
                    WorkbenchView::new_with_store(
                        store,
                        false,
                        super::CaptureSmoke::Off,
                        super::trust::TrustSmoke::Off,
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

/// Exercises M3.1 trust management through the real GPUI window:
/// Ctrl+Shift+T opens the Trust panel, Create local CA creates gen #1,
/// fingerprint is displayed and copyable, public PEM export writes only the
/// matching public cert, Regenerate CA requires explicit two-step confirmation
/// and produces gen #2 with a new fingerprint, and reopening with an empty
/// store surfaces an actionable rebind alert while preserving the recorded
/// fingerprint until explicitly rebound.
#[gpui_kit::test]
async fn desktop_trust_panel_create_export_confirm_regenerate_and_rebind(cx: &mut TestAppContext) {
    let fixture = Fixture::new("m31-trust", 2);
    let store = std::sync::Arc::new(workbench_core::MemoryCredentialStore::with_backend_name(
        "Test desktop store",
    ));
    let (handle, view) = open_with_store(cx, &fixture.path, store.clone());
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).core.project_info().is_some() && !view.read(cx).core.project_busy()
    })
    .await;

    // Toolbar badge shows CA not created; Ctrl+Shift+T opens the Trust panel.
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let btn = window.find("trust-toggle");
        assert!(btn.label().is_some_and(|l| l.contains("CA: not created")));
        assert!(window.try_find("trust-panel").is_none());
    })
    .unwrap();
    press(handle, cx, "ctrl-shift-t");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("trust-panel").visible());
        assert!(window.find("trust-create").visible());
    })
    .unwrap();

    // Create local CA via real UI button click.
    cx.update_window(handle, |_, window, cx| window.click("trust-create", cx))
        .unwrap();
    cx.wait_for(handle, WAIT, |_, cx| {
        matches!(
            view.read(cx).core.trust_status(),
            workbench_core::TrustStatus::Ready { .. }
        ) && !view.read(cx).core.trust_busy()
    })
    .await;

    let (fp1_hex, fp1_fmt) = view.read_with(cx, |this, _| {
        let id = this.core.trust_status().identity().unwrap();
        (
            id.fingerprint_sha256.clone(),
            id.formatted_fingerprint.clone(),
        )
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let fp_el = window.find("trust-fingerprint");
        assert!(
            fp_el.label().is_some_and(|l| l.contains(&fp1_fmt)),
            "fingerprint element should display full SHA-256: {:?}",
            fp_el.label()
        );
    })
    .unwrap();

    // Copy fingerprint to clipboard via UI button.
    cx.update_window(handle, |_, window, cx| window.click("trust-copy-fp", cx))
        .unwrap();
    cx.run_until_parked();
    let copied = cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(copied.as_deref(), Some(fp1_fmt.as_str()));

    // Export public certificate PEM off the UI thread and verify zero private material.
    let export_path = fixture.dir.join("desktop-ca.crt");
    view.update(cx, |this, cx| {
        this.export_ca_cert_to(&export_path, workbench_core::ExportFormat::Pem, cx);
    });
    cx.wait_for(handle, WAIT, |_, _| export_path.exists()).await;
    let exported_bytes = std::fs::read(&export_path).unwrap();
    workbench_core::trust::verify_public_export_bytes(
        &exported_bytes,
        workbench_core::ExportFormat::Pem,
        &fp1_hex,
    )
    .unwrap();

    // First click on Regenerate CA enters explicit confirmation without changing the CA.
    cx.update_window(handle, |_, window, cx| window.click("trust-regenerate", cx))
        .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.find("trust-confirm-regenerate").visible());
        assert!(window.find("trust-cancel-regenerate").visible());
    })
    .unwrap();
    assert_eq!(
        view.read_with(cx, |this, _| this
            .core
            .trust_status()
            .identity()
            .unwrap()
            .fingerprint_sha256
            .clone()),
        fp1_hex,
        "first click must not regenerate before confirmation"
    );

    // Confirm regenerate -> gen #2 with a new SHA-256 fingerprint.
    cx.update_window(handle, |_, window, cx| {
        window.click("trust-confirm-regenerate", cx)
    })
    .unwrap();
    cx.wait_for(handle, WAIT, |_, cx| {
        let this = view.read(cx);
        !this.core.trust_busy()
            && this
                .core
                .trust_status()
                .identity()
                .is_some_and(|id| id.generation == 2)
    })
    .await;
    let fp2_fmt = view.read_with(cx, |this, _| {
        this.core
            .trust_status()
            .identity()
            .unwrap()
            .formatted_fingerprint
            .clone()
    });
    assert_ne!(fp2_fmt, fp1_fmt);

    // Close cleanly before reopening with an empty store (simulating another machine).
    view.update(cx, |this, cx| this.close_project(cx));
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).core.project_info().is_none() && !view.read(cx).core.project_busy()
    })
    .await;

    let empty_store = std::sync::Arc::new(
        workbench_core::MemoryCredentialStore::with_backend_name("Empty target machine store"),
    );
    let (handle2, view2) = open_with_store(cx, &fixture.path, empty_store.clone());
    cx.wait_for(handle2, WAIT, |_, cx| {
        view2.read(cx).core.project_info().is_some() && !view2.read(cx).core.project_busy()
    })
    .await;

    // Actionable alert banner appears automatically while panel is collapsed!
    cx.update_window(handle2, |_, window, cx| {
        window.render_frame(cx);
        let alert = window.find("trust-alert");
        assert_eq!(alert.role(), Some(Role::Alert));
        assert!(alert.visible());
        assert!(window.find("trust-open-from-alert").visible());
    })
    .unwrap();

    // Open Trust panel from alert -> recorded gen #2 fingerprint is preserved!
    cx.update_window(handle2, |_, window, cx| {
        window.click("trust-open-from-alert", cx)
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle2, |_, window, cx| {
        window.render_frame(cx);
        let fp_el = window.find("trust-fingerprint");
        assert!(
            fp_el.label().is_some_and(|l| l.contains(&fp2_fmt)),
            "recorded fingerprint must remain visible while missing private key"
        );
        assert!(window.find("trust-regenerate").visible());
    })
    .unwrap();

    // Click Rebind / regenerate CA -> gen #3 Ready in the new store!
    cx.update_window(handle2, |_, window, cx| {
        window.click("trust-regenerate", cx)
    })
    .unwrap();
    cx.wait_for(handle2, WAIT, |_, cx| {
        let this = view2.read(cx);
        !this.core.trust_busy()
            && matches!(
                this.core.trust_status(),
                workbench_core::TrustStatus::Ready { identity, .. } if identity.generation == 3
            )
    })
    .await;
    assert_eq!(empty_store.len(), 1);
}

/// Regression for B2: a store refresh begun before CA regeneration that finishes
/// after generation #2 is Ready must be discarded so the Trust panel UI, Copy
/// fingerprint action, and exported public certificate all stay on generation #2
/// (and similarly when rebinding from MissingPrivateKey to generation #3).
#[gpui_kit::test]
async fn desktop_stale_trust_refresh_after_regenerate_preserves_displayed_copied_and_exported_fingerprint(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::new("m31-stale-refresh", 1);
    let store = std::sync::Arc::new(workbench_core::MemoryCredentialStore::with_backend_name(
        "Test desktop store",
    ));
    let (handle, view) = open_with_store(cx, &fixture.path, store.clone());
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).core.project_info().is_some() && !view.read(cx).core.project_busy()
    })
    .await;

    // Open Trust panel and create generation #1.
    press(handle, cx, "ctrl-shift-t");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("trust-create", cx);
    })
    .unwrap();
    cx.wait_for(handle, WAIT, |_, cx| {
        matches!(
            view.read(cx).core.trust_status(),
            workbench_core::TrustStatus::Ready { .. }
        ) && !view.read(cx).core.trust_busy()
    })
    .await;
    let (fp1_fmt, ref1) = view.read_with(cx, |this, _| {
        let id = this.core.trust_status().identity().unwrap();
        (id.formatted_fingerprint.clone(), id.credential_ref.clone())
    });

    // Begin a store refresh against generation #1 before regeneration starts.
    let stale_refresh_gen1 = view.read_with(cx, |this, _| {
        this.core
            .begin_refresh_trust()
            .expect("begin refresh on gen #1")
    });

    // Regenerate to generation #2 through the real two-step UI flow.
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("trust-regenerate", cx);
    })
    .unwrap();
    cx.run_until_parked();
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("trust-confirm-regenerate", cx);
    })
    .unwrap();
    cx.wait_for(handle, WAIT, |_, cx| {
        let this = view.read(cx);
        !this.core.trust_busy()
            && matches!(
                this.core.trust_status(),
                workbench_core::TrustStatus::Ready { identity, .. } if identity.generation == 2
            )
    })
    .await;
    let (fp2_hex, fp2_fmt, ref2) = view.read_with(cx, |this, _| {
        let id = this.core.trust_status().identity().unwrap();
        (
            id.fingerprint_sha256.clone(),
            id.formatted_fingerprint.clone(),
            id.credential_ref.clone(),
        )
    });
    assert_ne!(fp2_fmt, fp1_fmt);
    assert!(
        store.contains(&ref1) && store.contains(&ref2),
        "copy isolation must preserve gen #1 ref alongside gen #2 ref"
    );

    // Complete the stale generation #1 refresh AFTER generation #2 is Ready.
    let stale_outcome_gen1 = stale_refresh_gen1.run();
    view.update(cx, |this, cx| {
        this.finish_trust_refresh(stale_outcome_gen1, cx);
    });
    cx.run_until_parked();

    // Displayed UI, copied clipboard fingerprint, and exported public PEM must
    // all still match generation #2 (never reverted to generation #1).
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let fp_el = window.find("trust-fingerprint");
        assert!(
            fp_el.label().is_some_and(|l| l.contains(&fp2_fmt)),
            "displayed fingerprint must stay on gen #2 after stale refresh: {:?}",
            fp_el.label()
        );
        let meta_el = window.find("trust-meta");
        assert!(
            meta_el.label().is_some_and(|l| l.contains("Generation #2")),
            "displayed metadata must stay on Generation #2: {:?}",
            meta_el.label()
        );
        window.click("trust-copy-fp", cx);
    })
    .unwrap();
    cx.run_until_parked();
    let copied = cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(
        copied.as_deref(),
        Some(fp2_fmt.as_str()),
        "copied fingerprint must match active gen #2 after stale refresh"
    );

    let export_gen2 = fixture.dir.join("stale-refresh-gen2.crt");
    view.update(cx, |this, cx| {
        this.export_ca_cert_to(&export_gen2, workbench_core::ExportFormat::Pem, cx);
    });
    cx.wait_for(handle, WAIT, |_, _| export_gen2.exists()).await;
    let exported_gen2 = std::fs::read(&export_gen2).unwrap();
    workbench_core::trust::verify_public_export_bytes(
        &exported_gen2,
        workbench_core::ExportFormat::Pem,
        &fp2_hex,
    )
    .unwrap();

    // Close and reopen with an empty store (MissingPrivateKey for gen #2), start
    // a refresh, rebind to gen #3, and verify completing the stale MissingPrivateKey
    // refresh keeps UI, clipboard copy, and export on gen #3 Ready.
    view.update(cx, |this, cx| this.close_project(cx));
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).core.project_info().is_none() && !view.read(cx).core.project_busy()
    })
    .await;

    let empty_store = std::sync::Arc::new(
        workbench_core::MemoryCredentialStore::with_backend_name("Empty target store"),
    );
    let (handle2, view2) = open_with_store(cx, &fixture.path, empty_store.clone());
    cx.wait_for(handle2, WAIT, |_, cx| {
        view2.read(cx).core.project_info().is_some() && !view2.read(cx).core.project_busy()
    })
    .await;
    cx.update_window(handle2, |_, window, cx| {
        window.render_frame(cx);
        window.click("trust-open-from-alert", cx);
    })
    .unwrap();
    cx.run_until_parked();

    let stale_missing_refresh = view2.read_with(cx, |this, _| {
        assert!(matches!(
            this.core.trust_status(),
            workbench_core::TrustStatus::MissingPrivateKey { identity, .. }
                if identity.generation == 2
        ));
        this.core
            .begin_refresh_trust()
            .expect("begin refresh while MissingPrivateKey")
    });
    let stale_missing_outcome = stale_missing_refresh.run();

    cx.update_window(handle2, |_, window, cx| {
        window.render_frame(cx);
        window.click("trust-regenerate", cx);
    })
    .unwrap();
    cx.wait_for(handle2, WAIT, |_, cx| {
        let this = view2.read(cx);
        !this.core.trust_busy()
            && matches!(
                this.core.trust_status(),
                workbench_core::TrustStatus::Ready { identity, .. } if identity.generation == 3
            )
    })
    .await;
    let (fp3_hex, fp3_fmt) = view2.read_with(cx, |this, _| {
        let id = this.core.trust_status().identity().unwrap();
        (
            id.fingerprint_sha256.clone(),
            id.formatted_fingerprint.clone(),
        )
    });

    view2.update(cx, |this, cx| {
        this.finish_trust_refresh(stale_missing_outcome, cx);
    });
    cx.run_until_parked();

    cx.update_window(handle2, |_, window, cx| {
        window.render_frame(cx);
        let fp_el = window.find("trust-fingerprint");
        assert!(
            fp_el.label().is_some_and(|l| l.contains(&fp3_fmt)),
            "displayed fingerprint must stay on gen #3 after stale missing-key refresh: {:?}",
            fp_el.label()
        );
        let status_el = window.find("trust-status");
        assert!(
            status_el.label().is_some_and(|l| l.contains("ready")),
            "status must stay ready on gen #3: {:?}",
            status_el.label()
        );
        window.click("trust-copy-fp", cx);
    })
    .unwrap();
    cx.run_until_parked();
    let copied3 = cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()));
    assert_eq!(copied3.as_deref(), Some(fp3_fmt.as_str()));

    let export_gen3 = fixture.dir.join("stale-refresh-gen3.crt");
    view2.update(cx, |this, cx| {
        this.export_ca_cert_to(&export_gen3, workbench_core::ExportFormat::Pem, cx);
    });
    cx.wait_for(handle2, WAIT, |_, _| export_gen3.exists())
        .await;
    let exported_gen3 = std::fs::read(&export_gen3).unwrap();
    workbench_core::trust::verify_public_export_bytes(
        &exported_gen3,
        workbench_core::ExportFormat::Pem,
        &fp3_hex,
    )
    .unwrap();
}

// --- Diagnostic privacy regression (docs/specs/capture.md) -------------------

fn empty_project(name: &str) -> Fixture {
    let dir = std::env::temp_dir().join(format!(
        "workbench-desktop-{name}-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos()
    ));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("privacy.wbproj");
    let project = Project::create(&path).unwrap();
    project.close().unwrap();
    Fixture { dir, path }
}

/// Runs a smoke coroutine inside the headless desktop window while pumping
/// frames and background tasks until it finishes.
async fn run_smoke<F, Fut>(
    cx: &mut TestAppContext,
    handle: AnyWindowHandle,
    view: &Entity<WorkbenchView>,
    f: F,
) -> (Vec<String>, bool)
where
    F: FnOnce(gpui_kit::WeakEntity<WorkbenchView>, gpui_kit::AsyncApp) -> Fut + 'static,
    Fut: std::future::Future<Output = (Vec<String>, bool)> + 'static,
{
    let result = std::rc::Rc::new(std::cell::RefCell::new(None));
    let out = result.clone();
    let weak = view.downgrade();
    cx.spawn(async move |cx| {
        let res = f(weak, cx.clone()).await;
        *out.borrow_mut() = Some(res);
    })
    .detach();
    cx.wait_for(handle, WAIT, |_, _| result.borrow().is_some())
        .await;
    result.borrow_mut().take().expect("smoke result")
}

/// Normal-entry browse smoke regression: diagnostic output must omit captured
/// request targets (authority, path, query), headers and first-16-byte body
/// previews (ASCII and hex) while keeping IDs, sizes, state and read counters.
/// Both the stored project evidence and the interactive inspection view must
/// continue showing the original content unchanged.
#[gpui_kit::test]
async fn smoke_browse_omits_targets_and_body_preview_but_preserves_evidence_and_view(
    cx: &mut TestAppContext,
) {
    use workbench_core::{
        BodyCaptureLayer, ErrorCategory, FinishExchange, FinishMessage, HeaderFidelity,
        HeaderField, NewBody, NewRequest, NewResponse, TerminalOutcome,
    };

    const SYNTH_AUTHORITY: &str = "synth-target-9182.invalid:8443";
    const SYNTH_QUERY_MARKER: &str = "SYNTH_QUERY_MARKER_4821";
    const SYNTH_PATH: &str = "/v1/synthetic/items?token=SYNTH_QUERY_MARKER_4821&view=raw";
    const SYNTH_REQ_HEADER: &str = "Bearer SYNTH_REQ_HDR_7319";
    const SYNTH_RESP_HEADER: &str = "SYNTH_RESP_HDR_6042";
    const SYNTH_BODY_HEAD_16: &[u8; 16] = b"SYNTH_BODY_16B!!";
    const SYNTH_BODY_TAIL: &[u8] = b"\x00\x01\xfftrailing-body-marker-9910";

    let mut full_body = Vec::with_capacity(SYNTH_BODY_HEAD_16.len() + SYNTH_BODY_TAIL.len());
    full_body.extend_from_slice(SYNTH_BODY_HEAD_16);
    full_body.extend_from_slice(SYNTH_BODY_TAIL);

    let fixture = empty_project("diag-privacy-browse");
    let mut project = Project::open(&fixture.path).unwrap();
    let started = project
        .begin_exchange(&NewRequest {
            connection_id: None,
            stream_id: None,
            method: "POST".to_string(),
            authority: SYNTH_AUTHORITY.to_string(),
            path: SYNTH_PATH.to_string(),
            protocol_version: "HTTP/1.1".to_string(),
            headers: vec![
                HeaderField::text("Host", SYNTH_AUTHORITY),
                HeaderField::text("Authorization", SYNTH_REQ_HEADER),
            ],
            fidelity: HeaderFidelity::WireObserved,
            started_at_ms: 1_700_000_000_000,
            body: None,
        })
        .unwrap();
    project
        .finish_message(started.request_revision_id, &FinishMessage::complete())
        .unwrap();
    let resp = project
        .begin_response(
            started.exchange_id,
            &NewResponse {
                status_code: 200,
                reason_phrase: Some("OK".to_string()),
                protocol_version: "HTTP/1.1".to_string(),
                headers: vec![
                    HeaderField::text("Content-Type", "application/octet-stream"),
                    HeaderField::text("X-Synth-Session", SYNTH_RESP_HEADER),
                ],
                fidelity: HeaderFidelity::WireObserved,
                recorded_at_ms: 1_700_000_000_050,
                body: Some(NewBody {
                    capture_layer: BodyCaptureLayer::PostTransferPreContentDecode,
                    expected_len: Some(4096),
                    chunk_limit: None,
                }),
            },
        )
        .unwrap();
    project
        .append_body_bytes(resp.body_id.unwrap(), &full_body)
        .unwrap();
    project
        .finish_message(
            resp.revision_id,
            &FinishMessage {
                outcome: TerminalOutcome::Interrupted,
                error_category: Some(ErrorCategory::UpstreamDisconnected),
                reason: Some(format!(
                    "upstream closed while streaming {SYNTH_AUTHORITY}{SYNTH_PATH}"
                )),
            },
        )
        .unwrap();
    project
        .finish_exchange(
            started.exchange_id,
            &FinishExchange {
                outcome: TerminalOutcome::Interrupted,
                ended_at_ms: Some(1_700_000_000_100),
                duration_ms: Some(100),
                error_category: Some(ErrorCategory::UpstreamDisconnected),
                reason: Some(format!(
                    "upstream closed while streaming {SYNTH_AUTHORITY}{SYNTH_PATH}"
                )),
            },
        )
        .unwrap();
    project.close().unwrap();

    // Open through the normal desktop startup path and run the normal browse smoke.
    let (handle, view) = open(cx, &fixture.path);
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).core.project_info().is_some() && !view.read(cx).core.project_busy()
    })
    .await;

    let (smoke_lines, ok) = run_smoke(cx, handle, &view, |weak, mut cx| async move {
        super::browse::smoke_browse(weak, 0, &mut cx).await
    })
    .await;
    assert!(ok, "smoke_browse failed:\n{}", smoke_lines.join("\n"));

    let mut all_diag = view.read_with(cx, |this, _| {
        let mut lines = vec![
            super::smoke_project_line(&this.snapshot.project),
            format!("status: {}", this.snapshot.status_line),
        ];
        if let Some(alert) = this.snapshot.listener_error.as_ref() {
            lines.push(format!("alert: {alert}"));
        }
        lines
    });
    all_diag.extend(smoke_lines.clone());
    let diag = all_diag.join("\n");
    let diag_lower = diag.to_ascii_lowercase();

    // Useful diagnostic metadata remains present.
    assert!(
        diag.contains(&format!(
            "selected row=0 seq=1 exchange={} method=POST authority_bytes={} path_bytes={} status=200 state=interrupted",
            started.exchange_id,
            SYNTH_AUTHORITY.len(),
            SYNTH_PATH.len()
        )),
        "missing expected selected metadata in:\n{diag}"
    );
    assert!(
        diag.contains("detail: request_headers=2 response_headers=2 "),
        "missing header counts in:\n{diag}"
    );
    assert!(
        diag.contains(&format!(
            "body: direction=response body_id={} completeness=interrupted committed_len={} expected_len=4096 ",
            resp.body_id.unwrap(),
            full_body.len()
        )),
        "missing body metadata in:\n{diag}"
    );
    assert!(
        diag.contains(&format!(
            "body window: offset=0x0 len={} (bound {}) hex_rows=3 ",
            full_body.len(),
            workbench_core::browse::BODY_WINDOW_LEN
        )),
        "missing body window metadata in:\n{diag}"
    );
    assert!(
        diag.contains("check: paging read 0 body chunks; selection read headers, then 1 bounded body window(s)"),
        "missing read-counter check in:\n{diag}"
    );

    // Build exact hex encodings of the first 16 body bytes to verify none leak.
    let head_hex_spaced: String = SYNTH_BODY_HEAD_16
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ");
    let head_hex_first_8: String = SYNTH_BODY_HEAD_16[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ");
    let head_hex_second_8: String = SYNTH_BODY_HEAD_16[8..]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<Vec<_>>()
        .join(" ");
    let head_hex_compact: String = SYNTH_BODY_HEAD_16
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();
    let head_ascii = std::str::from_utf8(SYNTH_BODY_HEAD_16).unwrap();

    for forbidden in [
        SYNTH_AUTHORITY,
        "/v1/synthetic/items",
        SYNTH_QUERY_MARKER,
        SYNTH_REQ_HEADER,
        SYNTH_RESP_HEADER,
        head_ascii,
        "trailing-body-marker-9910",
        head_hex_spaced.as_str(),
        head_hex_first_8.as_str(),
        head_hex_second_8.as_str(),
        head_hex_compact.as_str(),
        "first hex row",
    ] {
        assert!(
            !diag_lower.contains(&forbidden.to_ascii_lowercase()),
            "diagnostic output leaked forbidden marker {forbidden:?}:\n{diag}"
        );
    }

    // Intended interactive inspection view STILL displays the original target,
    // headers and body bytes (hex and decoded text).
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let row_label = window
            .find(("history-row", 0usize))
            .label()
            .expect("history row label")
            .to_string();
        assert!(
            row_label.contains(SYNTH_AUTHORITY) && row_label.contains(SYNTH_PATH),
            "history row missing original target: {row_label:?}"
        );
        let title_label = window
            .find("detail-title")
            .label()
            .expect("detail title label")
            .to_string();
        assert!(
            title_label.contains(SYNTH_AUTHORITY) && title_label.contains(SYNTH_PATH),
            "detail title missing original target: {title_label:?}"
        );
        let hex_row_label = window
            .find(("body-row", 0usize))
            .label()
            .expect("body hex row 0 label")
            .to_string();
        assert!(
            hex_row_label.contains(&head_hex_first_8)
                && hex_row_label.contains(&head_hex_second_8)
                && hex_row_label.contains(head_ascii),
            "body hex row 0 missing original bytes: {hex_row_label:?}"
        );
    })
    .unwrap();

    // Switch body view to Text (Ctrl+T) and confirm decoded text shows original bytes.
    press(handle, cx, "ctrl-t");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let text_row_label = window
            .find(("body-row", 0usize))
            .label()
            .expect("body text row 0 label")
            .to_string();
        assert!(
            text_row_label.contains(head_ascii),
            "body text row 0 missing original content: {text_row_label:?}"
        );
    })
    .unwrap();

    view.read_with(cx, |this, _| {
        let workbench_core::browse::DetailPane::Loaded(loaded) =
            this.browse.as_ref().unwrap().session.detail()
        else {
            panic!("detail should be loaded");
        };
        assert!(
            loaded
                .detail
                .request
                .headers
                .iter()
                .any(|h| h.name == "Authorization" && h.value == SYNTH_REQ_HEADER.as_bytes())
        );
        assert!(
            loaded
                .detail
                .response
                .as_ref()
                .unwrap()
                .headers
                .iter()
                .any(|h| h.name == "X-Synth-Session" && h.value == SYNTH_RESP_HEADER.as_bytes())
        );
    });

    // Close and reopen through core to confirm stored project evidence is intact.
    view.update(cx, |this, cx| this.close_project(cx));
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).core.project_info().is_none() && !view.read(cx).core.project_busy()
    })
    .await;

    let mut reopened = workbench_core::WorkbenchCore::new();
    reopened.open_project(&fixture.path).unwrap();
    let stored = reopened.read_exchange(started.exchange_id).unwrap();
    assert_eq!(stored.summary.authority, SYNTH_AUTHORITY);
    assert_eq!(stored.summary.path, SYNTH_PATH);
    assert_eq!(
        stored.summary.state,
        workbench_core::ExchangeState::Interrupted
    );
    let stored_body = stored.response.unwrap().body.unwrap();
    let range = reopened
        .read_body_range(stored_body.id, 0, full_body.len())
        .unwrap();
    assert_eq!(range.bytes, full_body);
}

/// Adjacent capture smokes (`--smoke-capture` and `--smoke-interrupt`) must
/// omit captured request targets and body previews while keeping listener,
/// exchange IDs, sizes, status/state and port-rebind diagnostics useful.
#[gpui_kit::test]
async fn smoke_capture_and_interrupt_omit_request_targets_and_body_previews(
    cx: &mut TestAppContext,
) {
    // 1. Complete capture smoke.
    let cap_fixture = empty_project("diag-privacy-capture");
    let (handle, view) = open(cx, &cap_fixture.path);
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).core.project_info().is_some() && !view.read(cx).core.project_busy()
    })
    .await;
    let (cap_lines, cap_ok) = run_smoke(cx, handle, &view, |weak, mut cx| async move {
        super::capture::smoke_capture(weak, &mut cx).await
    })
    .await;
    assert!(cap_ok, "smoke_capture failed:\n{}", cap_lines.join("\n"));
    let cap_diag = cap_lines.join("\n");
    let cap_lower = cap_diag.to_ascii_lowercase();
    assert!(cap_diag.contains("capture: listening on http://127.0.0.1:"));
    assert!(cap_diag.contains("capture: live history row=0 seq=1 id="));
    assert!(cap_diag.contains("method=POST authority_bytes="));
    assert!(cap_diag.contains("status=201 "));
    assert!(cap_diag.contains("bytes=256 history_body_chunks=0"));
    assert!(cap_diag.contains("capture: check: Stop while project open released 127.0.0.1:"));
    for forbidden in [
        "/m2.1/echo",
        "case=binary",
        "x-fixture-request",
        "x-fixture-origin",
        "x-not-a-header",
        "00 01 02 03 04 05 06 07",
        "6d 32 2e 31",
        "first hex row",
    ] {
        assert!(
            !cap_lower.contains(forbidden),
            "smoke_capture leaked {forbidden:?}:\n{cap_diag}"
        );
    }
    view.update(cx, |this, cx| this.close_project(cx));
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).core.project_info().is_none() && !view.read(cx).core.project_busy()
    })
    .await;

    // 2. Interruption capture smoke.
    let int_fixture = empty_project("diag-privacy-interrupt");
    let (handle, view) = open(cx, &int_fixture.path);
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).core.project_info().is_some() && !view.read(cx).core.project_busy()
    })
    .await;
    let (int_lines, int_ok) = run_smoke(cx, handle, &view, |weak, mut cx| async move {
        super::capture::smoke_interrupt(weak, &mut cx).await
    })
    .await;
    assert!(int_ok, "smoke_interrupt failed:\n{}", int_lines.join("\n"));
    let int_diag = int_lines.join("\n");
    let int_lower = int_diag.to_ascii_lowercase();
    assert!(int_diag.contains("interrupt: listening on http://127.0.0.1:"));
    assert!(int_diag.contains(
        "interrupt: streaming exchange active method=GET committed=4096 declared=1048576"
    ));
    assert!(int_diag.contains(
        "interrupt: stopped mid-stream: row=0 state=interrupted category=shutdown committed=4096 seq=1 id="
    ));
    assert!(
        int_diag
            .contains("interrupt: alert: Listener stopped without a clean drain: 1 connection(s)")
    );
    assert!(int_diag.contains("interrupt: check: Stop mid-stream released 127.0.0.1:"));
    for forbidden in ["/m2.2/stream", "00 01 02 03 04 05 06 07", "first hex row"] {
        assert!(
            !int_lower.contains(forbidden),
            "smoke_interrupt leaked {forbidden:?}:\n{int_diag}"
        );
    }
    view.update(cx, |this, cx| this.close_project(cx));
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).core.project_info().is_none() && !view.read(cx).core.project_busy()
    })
    .await;
}

// --- Opaque CONNECT tunnel (M3.2) ---------------------------------------------

/// Relays opaque bytes through `CONNECT` on the desktop listener to an owned
/// loopback origin. Returns the origin address after both sides saw the
/// other's bytes unchanged and the tunnel closed.
fn run_opaque_tunnel(listener: std::net::SocketAddr) -> std::net::SocketAddr {
    use std::io::{Read, Write};
    use std::net::{Shutdown, TcpListener, TcpStream};

    let origin = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin_addr = origin.local_addr().unwrap();
    let origin_thread = std::thread::spawn(move || {
        let (mut stream, _) = origin.accept().unwrap();
        stream.set_read_timeout(Some(WAIT)).unwrap();
        let mut got = Vec::new();
        stream.read_to_end(&mut got).unwrap();
        assert_eq!(got, TUNNEL_CLIENT_BYTES);
        stream.write_all(TUNNEL_ORIGIN_BYTES).unwrap();
        stream.shutdown(Shutdown::Write).unwrap();
    });

    let mut client = TcpStream::connect(listener).unwrap();
    client.set_read_timeout(Some(WAIT)).unwrap();
    write!(
        client,
        "CONNECT {origin_addr} HTTP/1.1\r\nHost: {origin_addr}\r\n\r\n"
    )
    .unwrap();
    let mut head = Vec::new();
    let mut byte = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        assert_eq!(client.read(&mut byte).unwrap(), 1, "eof in CONNECT head");
        head.push(byte[0]);
    }
    assert!(head.starts_with(b"HTTP/1.1 200 "), "{head:?}");
    client.write_all(TUNNEL_CLIENT_BYTES).unwrap();
    client.shutdown(Shutdown::Write).unwrap();
    let mut got = Vec::new();
    client.read_to_end(&mut got).unwrap();
    assert_eq!(got, TUNNEL_ORIGIN_BYTES);
    origin_thread.join().unwrap();
    origin_addr
}

const TUNNEL_CLIENT_BYTES: &[u8] = b"\x16\x03\x01m32-desktop-tunnel-client-marker\x00\xff";
const TUNNEL_ORIGIN_BYTES: &[u8] = b"\x16\x03\x03m32-desktop-tunnel-origin-marker\x80\x7f";

/// A tunnel through the window's listener appears live as one `CONNECT` row
/// whose inspector shows metadata only: no stored fields, no body, and an
/// explanation that tunneled bytes were not captured.
#[gpui_kit::test]
async fn desktop_opaque_tunnel_shows_connection_metadata_only(cx: &mut TestAppContext) {
    let fixture = empty_project("tunnel");
    let (handle, view) = open(cx, &fixture.path);
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.complete())
    })
    .await;

    view.update(cx, |this, cx| {
        this.listener_addr_input = "127.0.0.1:0".to_string();
        cx.notify();
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("listener-toggle", cx);
    })
    .unwrap();
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).core.listener_state().is_listening()
    })
    .await;
    let bind_addr = view.read_with(cx, |this, _| {
        this.core.listener_state().bind_addr().unwrap()
    });

    let origin_addr = std::thread::spawn(move || run_opaque_tunnel(bind_addr))
        .join()
        .expect("opaque tunnel through the desktop listener");

    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).browse.as_ref().is_some_and(|b| {
            b.session.row(0).is_some_and(|r| {
                r.method == "CONNECT" && r.state == workbench_core::ExchangeState::Complete
            })
        })
    })
    .await;
    press(handle, cx, "ctrl-1");
    press(handle, cx, "home");
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).browse.as_ref().is_some_and(|b| {
            matches!(
                b.session.detail(),
                workbench_core::browse::DetailPane::Loaded(d)
                    if matches!(d.body, workbench_core::browse::BodyPane::Absent(_))
            )
        })
    })
    .await;

    let expected_note = format!(
        "Opaque tunnel: tunneled bytes pass through without being captured; only connection metadata is stored. Tunnel complete: {} bytes client->origin, {} bytes origin->client.",
        TUNNEL_CLIENT_BYTES.len(),
        TUNNEL_ORIGIN_BYTES.len()
    );
    view.read_with(cx, |this, _| {
        let browse = this.browse.as_ref().unwrap();
        assert_eq!(browse.history_stats.body_chunk_rows, 0);
        assert_eq!(browse.history_stats.body_range_reads, 0);
        let workbench_core::browse::DetailPane::Loaded(d) = browse.session.detail() else {
            unreachable!()
        };
        let s = &d.detail.summary;
        assert_eq!(s.authority, origin_addr.to_string());
        assert_eq!(s.path, "");
        assert_eq!(s.status_code, Some(200));
        assert!(d.detail.request.headers.is_empty());
        assert!(d.detail.request.body.is_none());
        let response = d.detail.response.as_ref().unwrap();
        assert!(response.headers.is_empty());
        assert!(response.body.is_none());
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert_eq!(
            window.find("detail-title").label(),
            Some(format!("Exchange 1 · CONNECT {origin_addr} · complete").as_str())
        );
        assert_eq!(
            window.find("body-state").label(),
            Some(expected_note.as_str())
        );
    })
    .unwrap();

    cx.update_window(handle, |_, window, cx| window.click("listener-toggle", cx))
        .unwrap();
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).core.listener_state().is_stopped()
    })
    .await;
    assert!(super::capture::check_test_rebind(bind_addr).is_ok());
    view.update(cx, |this, cx| this.close_project(cx));
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).core.project_info().is_none() && !view.read(cx).core.project_busy()
    })
    .await;

    // The project holds the tunnel metadata but none of the tunneled bytes.
    for entry in std::fs::read_dir(&fixture.dir).unwrap() {
        let bytes = std::fs::read(entry.unwrap().path()).unwrap();
        for marker in [
            &b"m32-desktop-tunnel-client-marker"[..],
            &b"m32-desktop-tunnel-origin-marker"[..],
        ] {
            assert!(!bytes.windows(marker.len()).any(|w| w == marker));
        }
    }
}

#[gpui_kit::test]
async fn message_search_navigates_raw_and_decoded_body_matches(cx: &mut TestAppContext) {
    use gpui_kit::ClipboardItem;
    use workbench_core::browse::BODY_WINDOW_LEN;
    use workbench_core::{
        BodyCaptureLayer, FinishExchange, FinishMessage, HeaderFidelity, NewBody, NewRequest,
    };

    let fixture = Fixture::new("message-search", 0);
    let mut project = Project::open(&fixture.path).unwrap();
    let exchange = project
        .begin_exchange(&NewRequest {
            connection_id: None,
            stream_id: None,
            method: "POST".into(),
            authority: "search.fixture.test".into(),
            path: "/".into(),
            protocol_version: "HTTP/1.1".into(),
            headers: Vec::new(),
            fidelity: HeaderFidelity::ParsedFields,
            started_at_ms: 1,
            body: Some(NewBody::new(BodyCaptureLayer::SyntheticUnframed)),
        })
        .unwrap();
    let boundary = BODY_WINDOW_LEN * 2;
    let mut body = vec![b'_'; boundary + 400];
    body[boundary - 2..boundary + 2].copy_from_slice(b"edge");
    body[boundary + 158..boundary + 163].copy_from_slice("café".as_bytes());
    project
        .append_body_bytes(exchange.request_body_id.unwrap(), &body)
        .unwrap();
    project
        .finish_message(exchange.request_revision_id, &FinishMessage::complete())
        .unwrap();
    project
        .finish_exchange(
            exchange.exchange_id,
            &FinishExchange::complete(Some(2), Some(1)),
        )
        .unwrap();
    project.close().unwrap();

    let (handle, view) = open(cx, &fixture.path);
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.row_count() == 1)
    })
    .await;
    press(handle, cx, "ctrl-1");
    press(handle, cx, "home");
    cx.wait_for(handle, WAIT, |_, cx| view.read(cx).ready_window().is_some())
        .await;
    press(handle, cx, "ctrl-f");
    cx.update_window(handle, |_, window, cx| window.input("65 64 67 65", cx))
        .unwrap();
    press(handle, cx, "enter");
    cx.wait_for(handle, WAIT, |window, cx| {
        let this = view.read(cx);
        this.ready_window()
            .is_some_and(|w| w.offset == BODY_WINDOW_LEN as u64)
            && window
                .try_find("message-search-result")
                .is_some_and(|result| {
                    result
                        .label()
                        .is_some_and(|label| label.contains("Match at bytes 0x1fffe..0x20002"))
                })
    })
    .await;

    press(handle, cx, "enter");
    cx.wait_for(handle, WAIT, |window, _| {
        window
            .try_find("message-search-result")
            .is_some_and(|result| {
                result
                    .label()
                    .is_some_and(|label| label.contains("No further matches"))
            })
    })
    .await;
    press(handle, cx, "escape");
    press(handle, cx, "ctrl-t");
    press(handle, cx, "ctrl-f");
    cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string("café".into())));
    press(handle, cx, "ctrl-v");
    press(handle, cx, "enter");
    cx.wait_for(handle, WAIT, |window, cx| {
        view.read(cx)
            .ready_window()
            .is_some_and(|w| w.offset == boundary as u64)
            && window.try_find(("body-row", 0usize)).is_some_and(|row| {
                row.label()
                    .is_some_and(|label| label.starts_with("Search match."))
            })
            && window
                .try_find("message-search-result")
                .is_some_and(|result| {
                    result.label().is_some_and(|label| {
                        label.contains("decoded UTF-8") && label.contains("Match on decoded row 1")
                    })
                })
    })
    .await;
    press(handle, cx, "ctrl-r");
    cx.wait_for(handle, WAIT, |window, _| {
        window.try_find("message-search-result").is_none()
    })
    .await;
    view.read_with(cx, |this, _| {
        assert_eq!(
            this.browse.as_ref().unwrap().history_stats.body_range_reads,
            0
        );
    });

    let other = Fixture::new("message-search-switch", 0);
    press(handle, cx, "ctrl-r");
    cx.update_window(handle, |_, window, cx| {
        window.press("enter", cx);
        view.update(cx, |this, cx| this.open_project(&other.path, cx));
    })
    .unwrap();
    cx.wait_for(handle, WAIT, |window, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.exhausted() && b.session.row_count() == 0)
            && window.try_find("message-search-result").is_none()
    })
    .await;
}

/// A history filter that hides the selected exchange drops its finished or
/// still-running message search: the cleared detail shows no result, and
/// neither a different later selection nor the reselected exchange shows a
/// stale match. A new search afterwards runs normally.
#[gpui_kit::test]
async fn hidden_selection_drops_finished_and_pending_message_search(cx: &mut TestAppContext) {
    use gpui_kit::ClipboardItem;
    use workbench_core::{
        BodyCaptureLayer, ExchangeId, FinishExchange, FinishMessage, HeaderFidelity, NewBody,
        NewRequest,
    };

    const NEEDLE_AT: usize = 0x40;
    const HIDE_SEARCHED: &str = "method = GET";
    const HIDDEN_NOTE: &str = "The selected exchange is hidden by the history filter.";
    let fixture = Fixture::new("message-search-hidden", 0);
    let mut project = Project::open(&fixture.path).unwrap();
    // Same-length request bodies, so a stale match range would land inside
    // the other exchange's window; only the POST body holds the needle.
    let mut store = |method: &str, needle: bool| {
        let started = project
            .begin_exchange(&NewRequest {
                connection_id: None,
                stream_id: None,
                method: method.into(),
                authority: "search.fixture.test".into(),
                path: "/".into(),
                protocol_version: "HTTP/1.1".into(),
                headers: Vec::new(),
                fidelity: HeaderFidelity::ParsedFields,
                started_at_ms: 1,
                body: Some(NewBody::new(BodyCaptureLayer::SyntheticUnframed)),
            })
            .unwrap();
        let mut body = vec![b'_'; 0x100];
        if needle {
            body[NEEDLE_AT..NEEDLE_AT + 6].copy_from_slice(b"needle");
        }
        project
            .append_body_bytes(started.request_body_id.unwrap(), &body)
            .unwrap();
        project
            .finish_message(started.request_revision_id, &FinishMessage::complete())
            .unwrap();
        project
            .finish_exchange(
                started.exchange_id,
                &FinishExchange::complete(Some(2), Some(1)),
            )
            .unwrap();
        started.exchange_id
    };
    let searched = store("POST", true);
    let other = store("GET", false);
    project.close().unwrap();

    let (handle, view) = open(cx, &fixture.path);
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.exhausted() && b.session.row_count() == 2)
    })
    .await;

    let select = |cx: &mut TestAppContext, id: ExchangeId| {
        view.update(cx, |this, cx| {
            let row = this.browse.as_ref().unwrap().session.row_of(id).unwrap();
            this.select_row(row, cx);
        });
    };
    let ready = async |cx: &mut TestAppContext, id: ExchangeId| {
        cx.wait_for(handle, WAIT, |_, cx| {
            let this = view.read(cx);
            this.browse
                .as_ref()
                .is_some_and(|b| b.session.selected() == Some(id))
                && this.ready_window().is_some()
        })
        .await;
    };
    let assert_no_stale_search = |cx: &mut TestAppContext, stage: &str| {
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            assert!(
                window.try_find("message-search-result").is_none(),
                "{stage}: a search result is shown"
            );
            let mut row = 0usize;
            while let Some(found) = window.try_find(("body-row", row)) {
                assert!(
                    !found
                        .label()
                        .is_some_and(|label| label.starts_with("Search match.")),
                    "{stage}: body row {row} is marked as a match"
                );
                row += 1;
            }
        })
        .unwrap();
    };
    let hide_searched = |cx: &mut TestAppContext| {
        cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string(HIDE_SEARCHED.into())));
    };
    let wait_hidden = async |cx: &mut TestAppContext| {
        cx.wait_for(handle, WAIT, |window, cx| {
            view.read(cx)
                .browse
                .as_ref()
                .is_some_and(|b| b.session.row_count() == 1 && b.session.selected().is_none())
                && window.try_find_by_label(HIDDEN_NOTE).is_some()
        })
        .await;
    };
    let clear_filter = async |cx: &mut TestAppContext| {
        press(handle, cx, "ctrl-l");
        press(handle, cx, "escape");
        cx.wait_for(handle, WAIT, |_, cx| {
            view.read(cx)
                .browse
                .as_ref()
                .is_some_and(|b| b.session.exhausted() && b.session.row_count() == 2)
        })
        .await;
    };

    // A finished search, then a filter that hides its exchange.
    select(cx, searched);
    ready(cx, searched).await;
    press(handle, cx, "ctrl-f");
    cx.update_window(handle, |_, window, cx| {
        window.input("6e 65 65 64 6c 65", cx);
    })
    .unwrap();
    press(handle, cx, "enter");
    cx.wait_for(handle, WAIT, |window, _| {
        window.try_find("message-search-result").is_some_and(|r| {
            r.label()
                .is_some_and(|l| l.contains("Match at bytes 0x40..0x46"))
        }) && window.try_find(("body-row", 4usize)).is_some_and(|row| {
            row.label()
                .is_some_and(|label| label.starts_with("Search match."))
        })
    })
    .await;
    hide_searched(cx);
    press(handle, cx, "ctrl-l");
    press(handle, cx, "ctrl-v");
    wait_hidden(cx).await;
    assert_no_stale_search(cx, "finished search, cleared detail");
    select(cx, other);
    ready(cx, other).await;
    assert_no_stale_search(cx, "finished search, later selection");

    // A search still running when the filter hides its exchange: Enter starts
    // it and the filter is applied before any task runs.
    clear_filter(cx).await;
    select(cx, searched);
    ready(cx, searched).await;
    assert_no_stale_search(cx, "reselected exchange");
    hide_searched(cx);
    press(handle, cx, "ctrl-f");
    cx.update_window(handle, |_, window, cx| {
        window.press("enter", cx);
        window.render_frame(cx);
        assert!(
            window
                .find("message-search-result")
                .label()
                .is_some_and(|label| label.starts_with("Searching request hex")),
            "the search must still be running when the filter is applied"
        );
        window.press("ctrl-l", cx);
        window.press("ctrl-v", cx);
    })
    .unwrap();
    wait_hidden(cx).await;
    cx.run_until_parked();
    assert_no_stale_search(cx, "pending search, cleared detail");
    select(cx, other);
    ready(cx, other).await;
    assert_no_stale_search(cx, "pending search, later selection");

    // Nothing stale blocks a new search on the reselected exchange.
    clear_filter(cx).await;
    select(cx, searched);
    ready(cx, searched).await;
    assert_no_stale_search(cx, "pending search, reselected exchange");
    press(handle, cx, "ctrl-f");
    press(handle, cx, "enter");
    cx.wait_for(handle, WAIT, |window, _| {
        window.try_find("message-search-result").is_some_and(|r| {
            r.label()
                .is_some_and(|l| l.contains("Match at bytes 0x40..0x46"))
        })
    })
    .await;
}

#[gpui_kit::test]
async fn saved_filters_follow_project_and_keep_original_text(cx: &mut TestAppContext) {
    let first = Fixture::new("saved-filter-first", 20);
    let second = Fixture::new("saved-filter-second", 12);
    connect(&second.path)
        .execute(
            "INSERT INTO saved_history_filters (name, query, grammar_version) VALUES (?1, ?2, ?3)",
            ("Future filter", "method=GET", 2),
        )
        .unwrap();
    let (handle, view) = open(cx, &first.path);
    let (method, matches) = {
        cx.wait_for(handle, WAIT, |_, cx| {
            view.read(cx)
                .browse
                .as_ref()
                .is_some_and(|b| b.session.row_count() == 20)
        })
        .await;
        view.read_with(cx, |this, _| {
            let session = &this.browse.as_ref().unwrap().session;
            let method = session.row(0).unwrap().method.clone();
            let matches = (0..20)
                .filter(|&index| session.row(index).unwrap().method == method)
                .count();
            (method, matches)
        })
    };
    let query = format!("  METHOD = {method}  ");
    press(handle, cx, "ctrl-l");
    cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string(query.clone())));
    press(handle, cx, "ctrl-v");
    press(handle, cx, "ctrl-shift-f");
    press(handle, cx, "enter");
    cx.wait_for(handle, WAIT, |window, _| {
        window
            .try_find_by_label("Enter a name for the saved filter.")
            .is_some()
    })
    .await;
    cx.update_window(handle, |_, window, cx| window.input("First filter", cx))
        .unwrap();
    press(handle, cx, "enter");
    cx.wait_for(handle, WAIT, |window, _| {
        window.try_find_by_label("Apply First filter").is_some()
    })
    .await;
    cx.update_window(handle, |_, window, cx| window.input("First filter", cx))
        .unwrap();
    press(handle, cx, "enter");
    cx.wait_for(handle, WAIT, |window, _| {
        window
            .try_find_by_label("A saved filter already has that name. Choose another name.")
            .is_some()
    })
    .await;

    view.update(cx, |this, cx| this.open_project(&second.path, cx));
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.row_count() == 12)
    })
    .await;
    press(handle, cx, "ctrl-shift-f");
    cx.update_window(handle, |_, window, _| {
        assert!(window.try_find_by_label("Apply First filter").is_none());
    })
    .unwrap();
    cx.update_window(handle, |_, window, cx| {
        window.click(("saved-filter-apply", 0usize), cx)
    })
    .unwrap();
    cx.wait_for(handle, WAIT, |window, _| {
        window
            .try_find("saved-filter-error")
            .is_some_and(|element| {
                element
                    .label()
                    .is_some_and(|label| label.contains("grammar version 2"))
            })
    })
    .await;
    view.read_with(cx, |this, _| assert!(this.filter_query.is_empty()));

    view.update(cx, |this, cx| this.open_project(&first.path, cx));
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.row_count() == 20)
    })
    .await;
    cx.update_window(handle, |_, window, cx| window.click("saved-filters", cx))
        .unwrap();
    cx.wait_for(handle, WAIT, |window, _| {
        window.try_find_by_label("Apply First filter").is_some()
    })
    .await;
    cx.update_window(handle, |_, window, cx| {
        window.click(("saved-filter-apply", 0usize), cx)
    })
    .unwrap();
    cx.wait_for(handle, WAIT, |_, cx| {
        let this = view.read(cx);
        this.filter_query == query && this.browse.as_ref().unwrap().session.row_count() == matches
    })
    .await;
    cx.update_window(handle, |_, window, cx| {
        window.click(("saved-filter-remove", 0usize), cx)
    })
    .unwrap();
    cx.wait_for(handle, WAIT, |window, _| {
        window.try_find_by_label("Apply First filter").is_none()
    })
    .await;
    view.update(cx, |this, cx| this.close_project(cx));
    cx.wait_for(handle, WAIT, |_, cx| {
        let this = view.read(cx);
        !this.core.project_busy() && this.core.project_info().is_none()
    })
    .await;
    assert!(
        Project::open(&first.path)
            .unwrap()
            .saved_history_filters()
            .unwrap()
            .is_empty()
    );
}

/// The saved-filter panel follows the detail pane in the Tab order, so the
/// listener, inspection, filter, retry, history and detail order of the
/// merged parent is unchanged, and Ctrl+Shift+F moves focus in and out.
#[gpui_kit::test]
async fn saved_filter_panel_follows_detail_in_tab_order(cx: &mut TestAppContext) {
    let fixture = Fixture::new("saved-filter-tabs", 5);
    let (handle, view) = open(cx, &fixture.path);
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.row_count() == 5)
    })
    .await;
    let focused = |cx: &mut TestAppContext, id: &'static str| {
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.find(id).focused() == Some(true)
        })
        .unwrap()
    };
    // The detail pane has no test id; read its focus handle.
    let detail_focused = |cx: &mut TestAppContext| {
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            view.read(cx).detail_focus.is_focused(window)
        })
        .unwrap()
    };

    // Closed panel: the filter field is followed by the history.
    press(handle, cx, "ctrl-l");
    assert!(focused(cx, "filter"));
    press(handle, cx, "tab");
    assert!(focused(cx, "history"));
    press(handle, cx, "tab");
    assert!(detail_focused(cx));

    // Open panel: the shortcut focuses the name field, which sits after the
    // detail pane in both directions.
    press(handle, cx, "ctrl-shift-f");
    assert!(focused(cx, "saved-filter-name"));
    press(handle, cx, "n");
    press(handle, cx, "shift-tab");
    assert!(detail_focused(cx));
    press(handle, cx, "tab");
    assert!(focused(cx, "saved-filter-name"));
    press(handle, cx, "m");
    assert_eq!(inspect_value(handle, cx, "saved-filter-name"), "nm");

    // From the filter field the history still comes next with the panel open.
    press(handle, cx, "ctrl-l");
    press(handle, cx, "tab");
    assert!(focused(cx, "history"));

    // Closing the open panel returns focus to the filter field.
    press(handle, cx, "ctrl-shift-f");
    assert!(focused(cx, "filter"));
    cx.update_window(handle, |_, window, _| {
        assert!(window.try_find("saved-filter-panel").is_none());
    })
    .unwrap();
}

/// With a selected exchange and the saved-filter panel open, Tab runs from
/// the detail pane to the saved-filter name field and then to the message
/// search button, in both directions. Ctrl+F and Ctrl+Shift+F each reach
/// their own panel from the other.
#[gpui_kit::test]
async fn message_search_follows_saved_filters_in_tab_order(cx: &mut TestAppContext) {
    let fixture = Fixture::new("search-saved-filter-tabs", 5);
    let (handle, view) = open(cx, &fixture.path);
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.row_count() == 5)
    })
    .await;
    press(handle, cx, "ctrl-1");
    press(handle, cx, "home");
    cx.wait_for(handle, WAIT, |_, cx| view.read(cx).ready_window().is_some())
        .await;
    let focused = |cx: &mut TestAppContext, id: &'static str| {
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.try_find(id).and_then(|e| e.focused()) == Some(true)
        })
        .unwrap()
    };
    let detail_focused = |cx: &mut TestAppContext| {
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            view.read(cx).detail_focus.is_focused(window)
        })
        .unwrap()
    };

    // With annotations (#17) present, the annotation controls above the
    // body come between the detail pane and the search button below it.
    const ANNOTATION: [&str; 5] = [
        "annotation-colors",
        "annotation-note",
        "annotation-save",
        "annotation-revert",
        "annotation-remove",
    ];
    let through_annotation = |cx: &mut TestAppContext, key: &str, order: &[&'static str]| {
        for id in order {
            press(handle, cx, key);
            assert!(focused(cx, id), "{key} should reach {id}");
        }
    };
    let mut reversed = ANNOTATION;
    reversed.reverse();

    // Panel closed: detail, the annotation controls, then the search button.
    press(handle, cx, "ctrl-2");
    assert!(detail_focused(cx));
    through_annotation(cx, "tab", &ANNOTATION);
    press(handle, cx, "tab");
    assert!(focused(cx, "message-search-open"));
    through_annotation(cx, "shift-tab", &reversed);
    press(handle, cx, "shift-tab");
    assert!(detail_focused(cx));

    // Panel open: detail, saved-filter name and Save, then the search button.
    press(handle, cx, "ctrl-shift-f");
    assert!(focused(cx, "saved-filter-name"));
    press(handle, cx, "shift-tab");
    assert!(detail_focused(cx));
    press(handle, cx, "tab");
    assert!(focused(cx, "saved-filter-name"));
    press(handle, cx, "tab");
    assert!(focused(cx, "saved-filter-save"));
    through_annotation(cx, "tab", &ANNOTATION);
    press(handle, cx, "tab");
    assert!(focused(cx, "message-search-open"));
    through_annotation(cx, "shift-tab", &reversed);
    press(handle, cx, "shift-tab");
    assert!(focused(cx, "saved-filter-save"));
    press(handle, cx, "shift-tab");
    assert!(focused(cx, "saved-filter-name"));

    // Ctrl+F leaves the name field for the search input; Escape closes the
    // search and Ctrl+Shift+F then reaches the saved-filter name again.
    press(handle, cx, "ctrl-f");
    assert!(focused(cx, "message-search-input"));
    press(handle, cx, "escape");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("message-search-input").is_none());
        assert!(window.try_find("saved-filter-panel").is_some());
    })
    .unwrap();
    press(handle, cx, "ctrl-shift-f");
    press(handle, cx, "ctrl-shift-f");
    assert!(focused(cx, "saved-filter-name"));
}

/// With a selected exchange, the saved-filter panel and the annotation
/// controls present, the search input opened by Ctrl+F sits between the
/// annotation Remove button and Find next in both Tab directions, rather
/// than jumping to the listener or inspection fields at the top.
#[gpui_kit::test]
async fn open_message_search_input_follows_annotation_in_tab_order(cx: &mut TestAppContext) {
    let fixture = Fixture::new("search-input-tabs", 5);
    let (handle, view) = open(cx, &fixture.path);
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.row_count() == 5)
    })
    .await;
    press(handle, cx, "ctrl-1");
    press(handle, cx, "home");
    cx.wait_for(handle, WAIT, |_, cx| view.read(cx).ready_window().is_some())
        .await;
    let focused = |cx: &mut TestAppContext, id: &'static str| {
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.try_find(id).and_then(|e| e.focused()) == Some(true)
        })
        .unwrap()
    };

    press(handle, cx, "ctrl-shift-f");
    assert!(focused(cx, "saved-filter-name"));
    press(handle, cx, "ctrl-f");
    assert!(focused(cx, "message-search-input"));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("saved-filter-panel").is_some());
        assert!(window.try_find("annotation-remove").is_some());
    })
    .unwrap();

    // Forward: input, Find next, Close.
    press(handle, cx, "tab");
    assert!(focused(cx, "message-search-next"), "tab from the input");
    press(handle, cx, "tab");
    assert!(focused(cx, "message-search-close"));
    // Backward: Find next, input, annotation Remove.
    press(handle, cx, "shift-tab");
    assert!(focused(cx, "message-search-next"));
    press(handle, cx, "shift-tab");
    assert!(
        focused(cx, "message-search-input"),
        "shift-tab from Find next"
    );
    press(handle, cx, "shift-tab");
    assert!(focused(cx, "annotation-remove"), "shift-tab from the input");
    // And forward again from Remove into the input, then Find next.
    press(handle, cx, "tab");
    assert!(
        focused(cx, "message-search-input"),
        "tab from annotation Remove"
    );
    press(handle, cx, "tab");
    assert!(focused(cx, "message-search-next"));
}

// --- Selected-host HTTPS inspection form (M3.2) -------------------------------

/// A loopback port that was free a moment ago.
fn free_loopback_addr() -> std::net::SocketAddr {
    let probe = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    probe.local_addr().unwrap()
}

async fn open_settled(
    cx: &mut TestAppContext,
    fixture: &Fixture,
) -> (AnyWindowHandle, Entity<WorkbenchView>) {
    let (handle, view) = open(cx, &fixture.path);
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.complete())
    })
    .await;
    (handle, view)
}

pub(super) fn inspect_value(
    handle: AnyWindowHandle,
    cx: &mut TestAppContext,
    id: &'static str,
) -> String {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let input = window.find(id);
        assert_eq!(input.role(), Some(Role::TextInput));
        input.value().unwrap_or_default().to_string()
    })
    .unwrap()
}

/// With no selection the running listener states that every HTTPS tunnel
/// passes through, the session inspects nothing, and the selection inputs
/// accept typing only while the listener is stopped.
#[gpui_kit::test]
async fn desktop_inspect_default_passes_all_https_through_and_locks_inputs(
    cx: &mut TestAppContext,
) {
    let fixture = empty_project("inspect-default");
    let (handle, view) = open_settled(cx, &fixture).await;

    // Stopped: the three labelled inputs are visible and editable by keyboard.
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        for (id, label, placeholder) in [
            (
                "inspect-host",
                "Inspect HTTPS host",
                "app.example.test:8443",
            ),
            ("inspect-upstream", "Local origin", "127.0.0.1:8443"),
            (
                "inspect-roots",
                "Upstream root CA (PEM path)",
                super::inspect::ROOTS_PLACEHOLDER,
            ),
        ] {
            let input = window.find(id);
            assert_eq!(input.role(), Some(Role::TextInput));
            assert_eq!(input.label(), Some(label));
            assert_eq!(input.placeholder(), Some(placeholder));
            assert!(input.visible());
        }
        assert!(window.try_find("inspect-status").is_none());
        window.click("inspect-host", cx);
    })
    .unwrap();
    for key in ["a", "p", "p", "x"] {
        press(handle, cx, key);
    }
    press(handle, cx, "backspace");
    assert_eq!(inspect_value(handle, cx, "inspect-host"), "app");
    // Tab moves on to the local origin field, then the roots field.
    press(handle, cx, "tab");
    press(handle, cx, "q");
    press(handle, cx, "tab");
    press(handle, cx, "r");
    assert_eq!(inspect_value(handle, cx, "inspect-upstream"), "q");
    assert_eq!(inspect_value(handle, cx, "inspect-roots"), "r");
    view.update(cx, |this, cx| {
        this.inspect_form = super::inspect::InspectForm::default();
        this.listener_addr_input = "127.0.0.1:0".to_string();
        cx.notify();
    });

    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("listener-toggle", cx);
    })
    .unwrap();
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).core.listener_state().is_listening()
    })
    .await;
    assert!(view.read_with(cx, |this, _| this.core.inspected_hosts().is_empty()));
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let status = window.find("inspect-status");
        assert_eq!(status.role(), Some(Role::Status));
        assert_eq!(status.label(), Some("HTTPS: pass-through only"));
        assert!(status.visible());
        assert!(window.try_find("inspect-roots-file").is_none());
        assert!(
            window
                .find("inspect-host")
                .label()
                .is_some_and(|l| l.contains("read-only"))
        );
        window.click("inspect-host", cx);
    })
    .unwrap();

    // Listening: typing and Backspace leave every field unchanged.
    press(handle, cx, "z");
    press(handle, cx, "backspace");
    assert_eq!(inspect_value(handle, cx, "inspect-host"), "");
    press(handle, cx, "tab");
    press(handle, cx, "z");
    assert_eq!(inspect_value(handle, cx, "inspect-upstream"), "");
    assert_eq!(
        view.read_with(cx, |this, _| this.inspect_form.clone()),
        super::inspect::InspectForm::default()
    );

    let bind_addr = view.read_with(cx, |this, _| {
        this.core.listener_state().bind_addr().unwrap()
    });
    cx.update_window(handle, |_, window, cx| window.click("listener-toggle", cx))
        .unwrap();
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).core.listener_state().is_stopped()
    })
    .await;
    assert!(super::capture::check_test_rebind(bind_addr).is_ok());
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("inspect-status").is_none());
    })
    .unwrap();
    // Stopped again: Ctrl+Shift+L then Tab reaches the host field, which is
    // editable once more.
    press(handle, cx, "ctrl-shift-l");
    press(handle, cx, "tab");
    press(handle, cx, "m");
    assert_eq!(inspect_value(handle, cx, "inspect-host"), "m");
}

/// An invalid or partially filled selection refuses the start: the reason is
/// in the listener alert and inline under the form, the listener stays
/// stopped, and the port is never bound.
#[gpui_kit::test]
async fn desktop_inspect_invalid_selection_refuses_start_without_binding(cx: &mut TestAppContext) {
    let fixture = empty_project("inspect-invalid");
    let (handle, view) = open_settled(cx, &fixture).await;
    let missing_roots = fixture
        .dir
        .join("missing-roots.pem")
        .to_string_lossy()
        .into_owned();

    for (host, upstream, roots, expected) in [
        (
            "example.com:443",
            "127.0.0.1:8443",
            missing_roots.as_str(),
            "only local development hosts can be inspected",
        ),
        (
            "app.m32.test",
            "127.0.0.1:8443",
            missing_roots.as_str(),
            "an explicit port is required",
        ),
        (
            "app.m32.test:8443",
            "192.168.1.2:8443",
            missing_roots.as_str(),
            "the origin must listen on a loopback address",
        ),
        (
            "app.m32.test:8443",
            "",
            "",
            "enter the loopback ip:port your local origin listens on",
        ),
        ("", "127.0.0.1:8443", "", "enter the host:port to inspect"),
        (
            "app.m32.test:8443",
            "127.0.0.1:8443",
            "",
            "enter the path of the PEM file",
        ),
        (
            "app.m32.test:8443",
            "127.0.0.1:8443",
            missing_roots.as_str(),
            "cannot read 'missing-roots.pem'",
        ),
    ] {
        let addr = free_loopback_addr();
        view.update(cx, |this, cx| {
            this.inspect_form = super::inspect::InspectForm {
                host: host.into(),
                upstream: upstream.into(),
                roots: roots.into(),
            };
            this.inspect_error = None;
            this.listener_addr_input = addr.to_string();
            cx.notify();
        });
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            window.click("listener-toggle", cx);
        })
        .unwrap();
        cx.wait_for(handle, WAIT, |_, cx| {
            let this = view.read(cx);
            !this.inspect_resolving && this.inspect_error.is_some()
        })
        .await;
        cx.run_until_parked();

        assert!(view.read_with(cx, |this, _| this.core.listener_state().is_stopped()));
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            let alert = window.find("listener-error");
            assert_eq!(alert.role(), Some(Role::Alert));
            assert!(
                alert.label().is_some_and(|l| l.contains(expected)),
                "{host:?}/{upstream:?}: {:?}",
                alert.label()
            );
            let inline = window.find("inspect-error");
            assert_eq!(inline.role(), Some(Role::Alert));
            assert!(inline.label().is_some_and(|l| l.contains(expected)));
            assert_eq!(
                window.find("listener-status").label(),
                Some("Listener stopped")
            );
            assert!(window.try_find("inspect-status").is_none());
        })
        .unwrap();
        std::net::TcpListener::bind(addr)
            .unwrap_or_else(|e| panic!("{addr} must stay unbound after a refused start: {e}"));
    }

    // Editing the selection clears the inline error; clearing every field
    // starts plain pass-through capture and clears the alert.
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("inspect-roots", cx);
    })
    .unwrap();
    press(handle, cx, "backspace");
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("inspect-error").is_none());
    })
    .unwrap();
    view.update(cx, |this, cx| {
        this.inspect_form = super::inspect::InspectForm::default();
        this.listener_addr_input = "127.0.0.1:0".to_string();
        cx.notify();
    });
    press(handle, cx, "ctrl-shift-c");
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).core.listener_state().is_listening()
    })
    .await;
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("listener-error").is_none());
        assert_eq!(
            window.find("inspect-status").label(),
            Some("HTTPS: pass-through only")
        );
    })
    .unwrap();
    press(handle, cx, "ctrl-shift-c");
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).core.listener_state().is_stopped()
    })
    .await;
}

/// A complete, valid selection starts an inspecting session whose indicator
/// names the selected host, its local origin and the roots file name (never
/// its contents), and the running session reports the same inspected host.
///
/// Uses the project CA exported through the trust panel as the upstream roots file.
#[gpui_kit::test]
async fn desktop_inspect_valid_selection_shows_inspecting_indicator(cx: &mut TestAppContext) {
    let fixture = empty_project("inspect-valid");
    let store = std::sync::Arc::new(workbench_core::MemoryCredentialStore::with_backend_name(
        "Test desktop store",
    ));
    let (handle, view) = open_with_store(cx, &fixture.path, store);
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).core.project_info().is_some() && !view.read(cx).core.project_busy()
    })
    .await;

    // Inspection needs a Ready project CA; its public certificate doubles as
    // a well-formed upstream root for this selection.
    press(handle, cx, "ctrl-shift-t");
    cx.update_window(handle, |_, window, cx| window.click("trust-create", cx))
        .unwrap();
    cx.wait_for(handle, WAIT, |_, cx| {
        matches!(
            view.read(cx).core.trust_status(),
            workbench_core::TrustStatus::Ready { .. }
        ) && !view.read(cx).core.trust_busy()
    })
    .await;
    let roots_path = fixture.dir.join("origin-roots.pem");
    view.update(cx, |this, cx| {
        this.export_ca_cert_to(&roots_path, workbench_core::ExportFormat::Pem, cx);
    });
    cx.wait_for(handle, WAIT, |_, _| roots_path.exists()).await;
    let roots_pem = std::fs::read_to_string(&roots_path).unwrap();

    view.update(cx, |this, cx| {
        this.inspect_form = super::inspect::InspectForm {
            host: "App.M32.Test:8443".into(),
            upstream: "127.0.0.1:8443".into(),
            roots: roots_path.to_string_lossy().into_owned(),
        };
        this.listener_addr_input = "127.0.0.1:0".to_string();
        cx.notify();
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.click("listener-toggle", cx);
    })
    .unwrap();
    cx.wait_for(handle, WAIT, |_, cx| {
        let this = view.read(cx);
        this.core.listener_state().is_listening() || this.core.listener_error().is_some()
    })
    .await;
    assert_eq!(
        view.read_with(cx, |this, _| this.core.listener_error().map(str::to_string)),
        None
    );
    assert_eq!(
        view.read_with(cx, |this, _| this.core.inspected_hosts()),
        vec!["app.m32.test:8443".to_string()]
    );
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let status = window.find("inspect-status");
        assert_eq!(status.role(), Some(Role::Status));
        assert_eq!(
            status.label(),
            Some(
                "Inspecting HTTPS: app.m32.test:8443 → 127.0.0.1:8443 · all other HTTPS passes through"
            )
        );
        let roots = window.find("inspect-roots-file");
        assert_eq!(roots.label(), Some("Upstream roots: origin-roots.pem"));
        let pem_body_line = roots_pem.lines().nth(1).unwrap_or_default();
        for id in ["inspect-status", "inspect-roots-file"] {
            let label = window.find(id).label().unwrap_or_default().to_string();
            assert!(!label.contains("BEGIN CERTIFICATE"));
            assert!(pem_body_line.is_empty() || !label.contains(pem_body_line));
        }
        assert!(
            window
                .find("inspect-host")
                .label()
                .is_some_and(|l| l.contains("read-only"))
        );
    })
    .unwrap();

    cx.update_window(handle, |_, window, cx| window.click("listener-toggle", cx))
        .unwrap();
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).core.listener_state().is_stopped()
    })
    .await;
    assert!(view.read_with(cx, |this, _| this.core.inspected_hosts().is_empty()));
}

/// Review blockers on #15: pending exchanges answered with 200 in reverse
/// order make older rows match `status = 200`, so live refresh requeries the
/// filtered history. With the view scrolled beyond the resident page limit,
/// every requery must put the exchange the user actually saw back at the top,
/// read only the pages down to it, and keep the selection, its loaded detail
/// and body window and the body cursor, with no transient deselection.
#[gpui_kit::test]
async fn late_status_requery_keeps_selection_body_and_scroll_position(cx: &mut TestAppContext) {
    use workbench_core::browse::{BodyPane, DetailPane, HistoryFilter};
    use workbench_core::{FinishExchange, FinishMessage, HeaderFidelity, NewRequest, NewResponse};

    const PENDING: usize = 6;
    // Deeper than the eight resident pages of 200 rows.
    const TOP: usize = 2019;
    const SELECT: usize = 2046;
    let fixture = Fixture::new("late-status-requery", 9_000);
    let (handle, view) = open(cx, &fixture.path);
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.row_count() > 0 && !b.session.page_loading())
    })
    .await;

    // Exchanges newer than every stored row, still waiting for a response.
    let pending = view.update(cx, |this, cx| {
        let ids = (0..PENDING)
            .map(|n| {
                let started = this
                    .core
                    .begin_exchange(&NewRequest {
                        connection_id: None,
                        stream_id: None,
                        method: "GET".into(),
                        authority: "late.test".into(),
                        path: format!("/late/{n}"),
                        protocol_version: "HTTP/1.1".into(),
                        headers: Vec::new(),
                        fidelity: HeaderFidelity::ParsedFields,
                        started_at_ms: 1_800_000_000_000 + n as i64,
                        body: None,
                    })
                    .unwrap();
                this.core
                    .finish_message(started.request_revision_id, &FinishMessage::complete())
                    .unwrap();
                started.exchange_id
            })
            .collect::<Vec<_>>();
        this.refresh(cx);
        this.maybe_spawn_live_refresh(cx);
        ids
    });

    view.update(cx, |this, cx| this.update_filter("status = 200".into(), cx));
    let filter = HistoryFilter::parse("status = 200").unwrap();
    cx.wait_for(handle, WAIT, |_, cx| {
        let this = view.read(cx);
        this.history_filter == filter
            && this
                .browse
                .as_ref()
                .is_some_and(|b| b.session.row_count() > 0 && !b.session.page_loading())
    })
    .await;
    // Read down past the resident page limit, then scroll there.
    loop {
        let count = view.read_with(cx, |this, _| {
            this.browse.as_ref().unwrap().session.row_count()
        });
        if count > SELECT + 60 {
            break;
        }
        view.update(cx, |this, cx| {
            this.show_history_rows(count.saturating_sub(30)..count, cx)
        });
        cx.wait_for(handle, WAIT, |_, cx| {
            view.read(cx)
                .browse
                .as_ref()
                .is_some_and(|b| !b.session.page_loading())
        })
        .await;
        let grown = view.read_with(cx, |this, _| {
            this.browse.as_ref().unwrap().session.row_count()
        });
        assert!(
            grown > count,
            "fixture has too few status 200 rows ({grown})"
        );
    }
    view.update(cx, |this, cx| {
        this.list_scroll
            .scroll_to_item_strict(TOP, ScrollStrategy::Top);
        cx.notify();
    });
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    view.update(cx, |this, cx| this.select_row(SELECT, cx));
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx).browse.as_ref().is_some_and(|b| {
            matches!(b.session.detail(), DetailPane::Loaded(l) if matches!(l.body, BodyPane::Ready(_)))
        })
    })
    .await;
    view.update(cx, |this, _| this.body_cursor = 2);
    cx.update_window(handle, |_, window, cx| window.render_frame(cx))
        .unwrap();
    let visible_top = |cx: &mut TestAppContext| {
        cx.update_window(handle, |_, window, cx| window.render_frame(cx))
            .unwrap();
        view.read_with(cx, |this, _| {
            let session = &this.browse.as_ref().unwrap().session;
            let top = super::browse::history_top_row(&this.list_scroll);
            (top, session.row(top).map(|row| row.id))
        })
    };
    let (top, anchor) = visible_top(cx);
    assert!(
        top > 8 * DEFAULT_PAGE_SIZE,
        "viewport top {top} is within the resident page limit"
    );
    let anchor = anchor.expect("the visible top row is resident");
    let selected = view.read_with(cx, |this, _| {
        let session = &this.browse.as_ref().unwrap().session;
        assert_eq!(session.selected_row(), Some(SELECT));
        session.selected().unwrap()
    });
    let shown = |this: &WorkbenchView| {
        let browse = this.browse.as_ref().unwrap();
        match browse.session.detail() {
            DetailPane::Loaded(loaded) => match &loaded.body {
                BodyPane::Ready(window) => Some((loaded.detail.summary.id, window.offset)),
                _ => None,
            },
            _ => None,
        }
    };

    // Answer the pending exchanges newest first.
    for (done, &id) in pending.iter().rev().enumerate() {
        view.update(cx, |this, cx| {
            let response = this
                .core
                .begin_response(
                    id,
                    &NewResponse {
                        status_code: 200,
                        reason_phrase: Some("OK".into()),
                        protocol_version: "HTTP/1.1".into(),
                        headers: Vec::new(),
                        fidelity: HeaderFidelity::ParsedFields,
                        recorded_at_ms: 1_800_000_001_000,
                        body: None,
                    },
                )
                .unwrap();
            this.core
                .finish_message(response.revision_id, &FinishMessage::complete())
                .unwrap();
            this.core
                .finish_exchange(id, &FinishExchange::complete(None, None))
                .unwrap();
            this.refresh(cx);
            this.maybe_spawn_live_refresh(cx);
        });
        cx.wait_for(handle, WAIT, |_, cx| {
            let this = view.read(cx);
            let browse = this.browse.as_ref().unwrap();
            // Never deselected, never reloaded, cursor kept, while settling.
            assert_eq!(browse.selection, Some(selected));
            assert_eq!(browse.session.selected(), Some(selected));
            assert_eq!(shown(this), Some((selected, 0)));
            assert_eq!(this.body_cursor, 2);
            !this.live_refresh_needed
                && !browse.session.page_loading()
                && !browse.session.live_loading()
                && !browse.session.anchor_pending()
                && browse.session.row_of(anchor).is_some()
        })
        .await;
        let (top_after, top_id) = visible_top(cx);
        assert_eq!(
            top_id,
            Some(anchor),
            "completion {done}: the visible exchange moved (top row {top_after})"
        );
        // Each completion adds one matching row above the anchor.
        assert_eq!(top_after, top + done + 1, "completion {done}");
        view.read_with(cx, |this, _| {
            let session = &this.browse.as_ref().unwrap().session;
            assert_eq!(session.selected_row(), Some(SELECT + done + 1));
            assert!(!session.exhausted(), "completion {done} read to the end");
        });
        // Bounded paging: a requery appends pages only down to the anchor's
        // page (one more may be read ahead while rendering), never to the end.
        view.read_with(cx, |this, _| {
            let session = &this.browse.as_ref().unwrap().session;
            let anchor_page = top_after / DEFAULT_PAGE_SIZE;
            assert!(
                session.pages_loaded() <= anchor_page + 2,
                "completion {done} read {} pages for an anchor on page {anchor_page}",
                session.pages_loaded()
            );
        });
    }

    view.read_with(cx, |this, _| {
        let session = &this.browse.as_ref().unwrap().session;
        // The first completion arrives above the high water; each older one
        // is a late match behind it and requeries.
        assert_eq!(session.page_epoch(), (PENDING - 1) as u64);
    });
}
