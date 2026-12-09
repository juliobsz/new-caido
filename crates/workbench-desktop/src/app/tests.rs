//! Headless window tests of history read failures: the workbench view opens a
//! synthetic stored project through its startup path, a damaged row fails a
//! history page, and the test retries it through the real key bindings, Tab
//! order and Retry button click after repairing the row.

use super::{WorkbenchView, bind_keys};
use crate::StartupProject;
use gpui_kit::test::{TestAppContextExt, TestQueryExt, TestWindowExt};
use gpui_kit::{
    AnyWindowHandle, AppContext, Bounds, Entity, Point, Role, ScrollStrategy, TestAppContext,
    WindowBounds, WindowOptions, px, size,
};
use std::path::{Path, PathBuf};
use std::time::Duration;
use workbench_core::Project;
use workbench_core::browse::DEFAULT_PAGE_SIZE;
use workbench_core::fixture::{self, DEFAULT_SEED, StoreOptions};

const WAIT: Duration = Duration::from_secs(30);
const RETRY_LABEL: &str = "Retry reading history (F5)";

/// A stored synthetic project in its own temporary directory.
struct Fixture {
    dir: PathBuf,
    path: PathBuf,
}

impl Fixture {
    fn new(name: &str, rows: u64) -> Self {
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
fn open(cx: &mut TestAppContext, project: &Path) -> (AnyWindowHandle, Entity<WorkbenchView>) {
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
                    WorkbenchView::new(false, 0, Some(StartupProject::Open(project)), window, cx)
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

fn press(handle: AnyWindowHandle, cx: &mut TestAppContext, key: &str) {
    cx.update_window(handle, |_, window, cx| window.press(key, cx))
        .unwrap();
    cx.run_until_parked();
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
