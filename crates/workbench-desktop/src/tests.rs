//! Headless window tests of the shell: real key bindings, the real pages and
//! the app state against stored fixture projects and a live local origin.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use gpui_kit::component::ActiveTheme as _;
use gpui_kit::component::WindowExt as _;
use gpui_kit::test::{TestAppContextExt, TestWindowExt};
use gpui_kit::{
    AnyWindowHandle, AppContext, Bounds, Entity, Focusable, Point, TestAppContext, WindowBounds,
    WindowOptions, px, size,
};
use workbench_core::{ExchangeState, MemoryCredentialStore, Project};

use crate::pages::PageId;
use crate::pages::history::HistoryPage;
use crate::pages::placeholder::PlaceholderPage;
use crate::settings::{Settings, ThemePreference};
use crate::shell::Shell;
use crate::state::backup::{BackupOperation, BackupState};
use crate::state::send_to::ExchangeAction;
use crate::state::{AppState, StartupProject};
use crate::test_support::Fixture;

mod proxy_automation;
pub(crate) mod replay;

const WAIT: Duration = Duration::from_secs(30);

/// Number of hand-written demo exchanges each fixture adds.
const DEMO_ROWS: usize = 5;

struct Ui {
    window: AnyWindowHandle,
    shell: Entity<Shell>,
    state: Entity<AppState>,
}

/// Opens the shell at 1440×900 with the shipped key bindings, opening or
/// creating `startup` through the startup path.
fn open(cx: &mut TestAppContext, startup: Option<StartupProject>) -> Ui {
    cx.update(|cx| {
        let settings = Settings::ephemeral();
        crate::init_app(&settings, cx);
        let state = AppState::install(
            Some(Arc::new(MemoryCredentialStore::new())),
            settings,
            startup,
            cx,
        );
        let (window, shell) = gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(Bounds {
                    origin: Point::default(),
                    size: size(px(1440.), px(900.)),
                })),
                ..Default::default()
            },
            cx,
            |window, cx| cx.new(|cx| Shell::new(window, cx)),
        )
        .expect("open the shell window");
        Ui {
            window,
            shell,
            state,
        }
    })
}

async fn open_fixture(cx: &mut TestAppContext, fixture: &Fixture, rows: usize) -> Ui {
    let ui = open(cx, Some(StartupProject::Open(fixture.path.clone())));
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        let s = state.read(cx);
        s.project_open() && !s.target_loading && s.history_len() == rows && !s.history_loading()
    })
    .await;
    ui
}

fn press(ui: &Ui, cx: &mut TestAppContext, key: &str) {
    cx.update_window(ui.window, |_, window, cx| window.press(key, cx))
        .unwrap();
    cx.run_until_parked();
}

fn show(ui: &Ui, cx: &mut TestAppContext, page: PageId) {
    let shell = ui.shell.clone();
    cx.update_window(ui.window, |_, window, cx| {
        shell.update(cx, |shell, cx| shell.show(page, window, cx));
        window.render_frame(cx);
    })
    .unwrap();
    cx.run_until_parked();
}

fn history_page(ui: &Ui, cx: &mut TestAppContext) -> Entity<HistoryPage> {
    show(ui, cx, PageId::History);
    ui.shell.read_with(cx, |shell, _| {
        shell
            .page_view(PageId::History)
            .expect("history page built")
            .clone()
            .downcast::<HistoryPage>()
            .expect("history page view")
    })
}

fn render(ui: &Ui, cx: &mut TestAppContext) {
    cx.update_window(ui.window, |_, window, cx| window.render_frame(cx))
        .unwrap();
    cx.run_until_parked();
}

#[gpui_kit::test]
async fn opening_a_project_fills_history_and_selection_shows_both_messages(
    cx: &mut TestAppContext,
) {
    let fixture = Fixture::new("open-select", 20);
    let ui = open_fixture(cx, &fixture, 20 + DEMO_ROWS).await;
    let page = history_page(&ui, cx);

    // Selecting row 1 in the table (the JSON login exchange) reads its
    // detail and both bodies into the side-by-side editors.
    let table = page.read_with(cx, |page, _| page.table.clone());
    table.update(cx, |table, cx| table.set_selected_row(1, cx));
    let state = ui.state.clone();
    let probe = page.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        let editor = probe.read(cx).response.read(cx);
        state.read(cx).selected_row() == Some(1)
            && editor.message().is_some_and(|m| {
                matches!(
                    m.body,
                    crate::widgets::message_editor::MessageBody::Bytes { .. }
                )
            })
    })
    .await;
    render(&ui, cx);
    page.read_with(cx, |page, cx| {
        let request = page.request.read(cx).message().cloned().unwrap();
        assert_eq!(request.start_line, "POST /api/login HTTP/1.1");
        assert_eq!(request.header("content-type"), Some("application/json"));
        let response = page.response.read(cx);
        assert_eq!(response.message().unwrap().start_line, "HTTP/1.1 200 OK");
        assert_eq!(
            response.content_kind(),
            crate::widgets::pretty::ContentKind::Json
        );
        let pretty = response.pretty_text(cx);
        assert!(pretty.starts_with("{\n  \"user\": {"), "{pretty}");
        assert!(
            response
                .raw_text(cx)
                .contains("Set-Cookie: session=7f3a9c2e")
        );
    });
}

#[gpui_kit::test]
async fn typing_a_filter_narrows_rows_and_an_invalid_filter_keeps_them(cx: &mut TestAppContext) {
    let fixture = Fixture::new("filter", 60);
    let ui = open_fixture(cx, &fixture, 60 + DEMO_ROWS).await;
    let page = history_page(&ui, cx);
    press(&ui, cx, crate::secondary!("l"));
    render(&ui, cx);
    let focused = cx
        .update_window(ui.window, |_, window, cx| {
            page.read(cx)
                .filter
                .read(cx)
                .focus_handle(cx)
                .is_focused(window)
        })
        .unwrap();
    assert!(focused, "secondary-l focuses the filter");
    cx.update_window(ui.window, |_, window, cx| window.input("method = POST", cx))
        .unwrap();
    cx.executor().advance_clock(Duration::from_millis(400));
    cx.run_until_parked();
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        let s = state.read(cx);
        s.history_filter.is_some() && !s.history_loading() && s.history_len() > 0
    })
    .await;
    let filtered = ui.state.read_with(cx, |s, _| {
        assert_eq!(s.filter_query, "method = POST");
        let len = s.history_len();
        assert!(len < 60 + DEMO_ROWS, "filter must drop rows ({len})");
        for row in 0..len {
            assert_eq!(s.history_row(row).unwrap().method, "POST");
        }
        len
    });

    // A parse error keeps the previous rows and explains itself.
    cx.update_window(ui.window, |_, window, cx| window.input(" and", cx))
        .unwrap();
    cx.executor().advance_clock(Duration::from_millis(400));
    cx.run_until_parked();
    ui.state.read_with(cx, |s, _| {
        assert!(
            s.filter_error
                .as_deref()
                .is_some_and(|e| e.contains("column"))
        );
        assert_eq!(s.history_len(), filtered);
    });
}

#[gpui_kit::test]
async fn query_language_filter_accepts_qualified_fields(cx: &mut TestAppContext) {
    let fixture = Fixture::new("query-language", 24);
    let ui = open_fixture(cx, &fixture, 24 + DEMO_ROWS).await;
    show(&ui, cx, PageId::History);
    press(&ui, cx, crate::secondary!("l"));
    cx.update_window(ui.window, |_, window, cx| {
        window.input("req.method = POST", cx)
    })
    .unwrap();
    cx.executor().advance_clock(Duration::from_millis(400));
    cx.run_until_parked();
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        let state = state.read(cx);
        !state.history_loading()
            && state.filter_error.is_none()
            && state.history_row(0).is_some_and(|r| r.method == "POST")
    })
    .await;
    ui.state.read_with(cx, |state, _| {
        assert_eq!(state.filter_query, "req.method = POST");
        assert!(state.history_row(0).is_some_and(|row| row.method == "POST"));
    });
}

#[gpui_kit::test]
async fn command_palette_navigates_to_a_page(cx: &mut TestAppContext) {
    let ui = open(cx, None);
    cx.run_until_parked();
    assert_eq!(ui.shell.read_with(cx, |s, _| s.active()), PageId::Dashboard);
    press(&ui, cx, crate::secondary!("k"));
    render(&ui, cx);
    assert!(
        cx.update_window(ui.window, |_, window, cx| window.has_active_dialog(cx))
            .unwrap()
    );
    cx.update_window(ui.window, |_, window, cx| window.input("Go to Scope", cx))
        .unwrap();
    render(&ui, cx);
    press(&ui, cx, "enter");
    render(&ui, cx);
    assert_eq!(ui.shell.read_with(cx, |s, _| s.active()), PageId::Scope);
    assert!(
        !cx.update_window(ui.window, |_, window, cx| window.has_active_dialog(cx))
            .unwrap()
    );
}

#[gpui_kit::test]
async fn every_registered_page_builds_and_keeps_its_state(cx: &mut TestAppContext) {
    let ui = open(cx, None);
    for page in PageId::all() {
        show(&ui, cx, page);
        assert_eq!(ui.shell.read_with(cx, |s, _| s.active()), page);
    }
    let built = ui
        .shell
        .read_with(cx, |s, _| PageId::all().filter(|p| s.is_built(*p)).count());
    assert_eq!(built, PageId::all().count());
    // Switching back returns the same view.
    let before = ui
        .shell
        .read_with(cx, |s, _| s.page_view(PageId::Scope).unwrap().entity_id());
    show(&ui, cx, PageId::Dashboard);
    show(&ui, cx, PageId::Scope);
    let after = ui
        .shell
        .read_with(cx, |s, _| s.page_view(PageId::Scope).unwrap().entity_id());
    assert_eq!(before, after);
}

#[gpui_kit::test]
async fn theme_toggle_switches_modes_and_remembers_the_choice(cx: &mut TestAppContext) {
    let ui = open(cx, None);
    cx.run_until_parked();
    assert!(cx.update(|cx| cx.theme().is_dark()));
    cx.update_window(ui.window, |_, window, cx| {
        window.dispatch_action(Box::new(crate::shell::ToggleTheme), cx);
    })
    .unwrap();
    cx.run_until_parked();
    assert!(!cx.update(|cx| cx.theme().is_dark()));
    assert_eq!(
        ui.state.read_with(cx, |s, _| s.settings.data.theme),
        ThemePreference::Light
    );
    let run = crate::shell::palette::groups()
        .iter()
        .flat_map(|g| g.entries.iter())
        .find(|e| e.label.contains("theme"))
        .map(|e| e.run.clone())
        .expect("a palette entry toggles the theme");
    cx.update_window(ui.window, |_, window, cx| run(window, cx))
        .unwrap();
    cx.run_until_parked();
    assert!(cx.update(|cx| cx.theme().is_dark()));
}

#[gpui_kit::test]
async fn capture_through_a_local_origin_adds_a_live_row(cx: &mut TestAppContext) {
    let fixture = Fixture::empty("capture");
    let ui = open(cx, Some(StartupProject::Create(fixture.path.clone())));
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| state.read(cx).project_open())
        .await;
    show(&ui, cx, PageId::Proxy);
    ui.state.update(cx, |s, cx| {
        s.set_first_listener_bind("127.0.0.1:0");
        s.toggle_capture(cx);
    });
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        state.read(cx).core.listener_state().is_listening()
    })
    .await;
    let bind_addr = ui.state.read_with(cx, |s, _| {
        s.core.listener_state().bind_addr().expect("bound address")
    });
    let exchange =
        std::thread::spawn(move || crate::smoke::capture::run_test_binary_exchange(bind_addr));
    let origin = exchange
        .join()
        .expect("exchange thread")
        .expect("exchange through the proxy");
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        state
            .read(cx)
            .history_row(0)
            .is_some_and(|r| r.status_code == Some(201) && r.state == ExchangeState::Complete)
    })
    .await;
    ui.state.read_with(cx, |s, _| {
        let row = s.history_row(0).unwrap();
        assert_eq!(row.method, "POST");
        assert_eq!(row.authority, origin.to_string());
        assert_eq!(s.snapshot().exchange_count, 1);
    });
    ui.state.update(cx, |s, cx| s.stop_capture(cx));
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        state.read(cx).core.listener_state().is_stopped()
    })
    .await;
    crate::smoke::capture::check_test_rebind(bind_addr).expect("port released");
}

#[gpui_kit::test]
async fn marked_rows_preview_and_export_exactly_the_previewed_bytes(cx: &mut TestAppContext) {
    let fixture = Fixture::new("export", 10);
    let ui = open_fixture(cx, &fixture, 10 + DEMO_ROWS).await;
    let _page = history_page(&ui, cx);
    // Space marks the selected row; the context menu action marks another.
    ui.state.update(cx, |s, cx| s.select_row(0, cx));
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        state.read(cx).loaded_detail().is_some()
    })
    .await;
    ui.state.update(cx, |s, cx| {
        s.toggle_selected_export_mark(cx);
        let second = s.history_row(3).unwrap().id;
        s.toggle_export_mark(second, cx);
    });
    press(&ui, cx, crate::secondary!("shift-e"));
    render(&ui, cx);
    assert!(
        cx.update_window(ui.window, |_, window, cx| window.has_active_dialog(cx))
            .unwrap()
    );
    ui.state.update(cx, |s, cx| s.preview_export(cx));
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        state.read(cx).export.plan.is_some()
    })
    .await;
    let (text, ids) = ui.state.read_with(cx, |s, _| {
        assert!(s.export_plan_current());
        assert_eq!(s.export_blocked_reason(), None);
        let (text, more) = s.export.preview_text().unwrap();
        assert!(!more);
        (text.to_string(), s.export.marks.clone())
    });
    assert_eq!(ids.len(), 2);
    assert!(text.contains("\"exchanges\""), "{text}");
    let target = fixture.dir.join("export.json");
    ui.state
        .update(cx, |s, cx| s.export_traffic_to(&target, cx));
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        state.read(cx).export.receipt.is_some()
    })
    .await;
    assert_eq!(std::fs::read_to_string(&target).unwrap(), text);
    // Changing the marks invalidates the preview.
    ui.state.update(cx, |s, cx| s.clear_export_marks(cx));
    ui.state
        .read_with(cx, |s, _| assert!(!s.export_plan_current()));
}

#[gpui_kit::test]
async fn backup_writes_a_standalone_copy(cx: &mut TestAppContext) {
    let fixture = Fixture::new("backup", 12);
    let ui = open_fixture(cx, &fixture, 12 + DEMO_ROWS).await;
    let backup: PathBuf = fixture.dir.join("backup.wbproj");
    ui.state.update(cx, |s, cx| {
        s.start_backup_operation(BackupOperation::Backup, backup.clone(), cx);
        assert!(s.backup.busy());
    });
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| !state.read(cx).backup.busy())
        .await;
    ui.state.read_with(cx, |s, _| {
        assert!(
            matches!(s.backup, BackupState::Complete(_)),
            "{:?}",
            s.backup
        )
    });
    let copy = Project::open(&backup).expect("backup opens as a project");
    assert_eq!(copy.exchange_count().unwrap(), 12 + DEMO_ROWS);
    copy.close().unwrap();
    // A second backup to the same path is refused and reported.
    ui.state.update(cx, |s, cx| {
        s.start_backup_operation(BackupOperation::Backup, backup.clone(), cx)
    });
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| !state.read(cx).backup.busy())
        .await;
    ui.state.read_with(cx, |s, _| {
        assert!(matches!(s.backup, BackupState::Failed(_)))
    });
}

#[gpui_kit::test]
async fn send_to_a_placeholder_page_delivers_the_exchange(cx: &mut TestAppContext) {
    let fixture = Fixture::new("send-to", 4);
    let ui = open_fixture(cx, &fixture, 4 + DEMO_ROWS).await;
    let id = ui.state.read_with(cx, |s, _| s.history_row(1).unwrap().id);
    ui.state.update(cx, |s, cx| {
        s.run_exchange_action(id, ExchangeAction::SendTo(PageId::Automate), cx)
    });
    let shell = ui.shell.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        shell.read(cx).active() == PageId::Automate
    })
    .await;
    render(&ui, cx);
    let page = ui.shell.read_with(cx, |s, _| {
        s.page_view(PageId::Automate)
            .unwrap()
            .clone()
            .downcast::<PlaceholderPage>()
            .unwrap()
    });
    ui.state.read_with(cx, |s, _| {
        let items = s.inbox.items(PageId::Automate);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].url, "https://shop.example.test/api/login");
        assert!(items[0].request.starts_with("POST /api/login HTTP/1.1\r\n"));
    });
    page.read_with(cx, |page, cx| {
        let editor = page.editor.read(cx);
        assert_eq!(
            editor.message().unwrap().start_line,
            "POST /api/login HTTP/1.1"
        );
        // Automate's editor is editable and opens on the raw message.
        assert_eq!(editor.tab(), crate::widgets::message_editor::EditorTab::Raw);
    });
}

#[gpui_kit::test]
async fn notes_and_colors_save_and_show_in_the_table(cx: &mut TestAppContext) {
    let fixture = Fixture::new("annotate", 3);
    let ui = open_fixture(cx, &fixture, 3 + DEMO_ROWS).await;
    let _page = history_page(&ui, cx);
    ui.state.update(cx, |s, cx| s.select_row(2, cx));
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        let s = state.read(cx);
        s.annotation_key()
            .is_some_and(|k| s.annotate.stored(&k).is_some())
    })
    .await;
    ui.state.update(cx, |s, cx| {
        s.set_annotation_note("needs a closer look".into(), cx);
        s.set_annotation_color(Some(workbench_core::AnnotationColor::Blue), cx);
        let key = s.annotation_key().unwrap();
        assert!(s.annotate.unsaved(&key));
        s.save_annotation(cx);
    });
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        let s = state.read(cx);
        s.annotation_key().is_some_and(|k| !s.annotate.unsaved(&k))
    })
    .await;
    ui.state.update(cx, |s, cx| s.show_history_rows(0..8, cx));
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        let s = state.read(cx);
        let id = s.history_row(2).unwrap().id;
        s.extras.get(id).is_some_and(|e| e.note.is_some())
    })
    .await;
    ui.state.read_with(cx, |s, _| {
        let id = s.history_row(2).unwrap().id;
        let extra = s.extras.get(id).unwrap();
        assert_eq!(extra.note.as_deref(), Some("needs a closer look"));
        assert_eq!(extra.color, Some(workbench_core::AnnotationColor::Blue));
    });
}

#[gpui_kit::test]
async fn scope_rules_are_added_from_the_scope_page(cx: &mut TestAppContext) {
    let fixture = Fixture::new("scope", 3);
    let ui = open_fixture(cx, &fixture, 3 + DEMO_ROWS).await;
    show(&ui, cx, PageId::Scope);
    let added = ui.state.update(cx, |s, cx| {
        s.add_scope_rule(workbench_core::ScopeKind::In, "shop.example.test", cx)
    });
    assert!(added);
    let refused = ui.state.update(cx, |s, cx| {
        s.add_scope_rule(workbench_core::ScopeKind::In, "https://bad", cx)
    });
    assert!(!refused);
    ui.state.read_with(cx, |s, _| {
        assert_eq!(s.scope_rule_list().len(), 1);
        assert!(s.scope.error.is_some());
        let row = s.history_row(0).unwrap();
        assert_eq!(s.scope_label(row), Some(workbench_core::ScopeLabel::In));
    });
}

fn tool_page<T: 'static>(ui: &Ui, cx: &mut TestAppContext, id: PageId) -> Entity<T> {
    show(ui, cx, id);
    ui.shell.read_with(cx, |shell, _| {
        shell
            .page_view(id)
            .unwrap()
            .clone()
            .downcast::<T>()
            .unwrap()
    })
}

#[gpui_kit::test]
async fn filtered_history_pages_do_not_skip_or_duplicate_rows(cx: &mut TestAppContext) {
    use workbench_core::browse::DEFAULT_PAGE_SIZE;
    let count = DEFAULT_PAGE_SIZE + 12;
    let fixture = Fixture::new("filtered-paging", count as u64);
    let ui = open_fixture(cx, &fixture, DEFAULT_PAGE_SIZE).await;
    ui.state.update(cx, |s, cx| {
        s.set_filter_text("row.id gt 1 and req.method regex .+".into(), cx);
        s.apply_filter_text(cx);
    });
    cx.run_until_parked();
    ui.state.update(cx, |s, cx| {
        assert_eq!(s.history_len(), DEFAULT_PAGE_SIZE);
        assert!(s.filter_error.is_none(), "{:?}", s.filter_error);
        s.show_history_rows(DEFAULT_PAGE_SIZE - 10..DEFAULT_PAGE_SIZE, cx);
    });
    cx.run_until_parked();
    ui.state.read_with(cx, |s, _| {
        let total = count + DEMO_ROWS - 1;
        assert_eq!(s.history_len(), total);
        for i in 0..total {
            assert_eq!(s.history_row(i).unwrap().seq, (total + 1 - i) as i64);
        }
    });
}

#[gpui_kit::test]
async fn history_autocomplete_inserts_field_and_operator(cx: &mut TestAppContext) {
    let fixture = Fixture::new("autocomplete", 3);
    let ui = open_fixture(cx, &fixture, 3 + DEMO_ROWS).await;
    let page = history_page(&ui, cx);
    press(&ui, cx, crate::secondary!("l"));
    cx.update_window(ui.window, |_, w, cx| w.input("req.m", cx))
        .unwrap();
    for expected in ["req.method ", "req.method eq "] {
        render(&ui, cx);
        cx.update_window(ui.window, |_, w, cx| w.click(("suggest", 0usize), cx))
            .unwrap();
        cx.run_until_parked();
        page.read_with(cx, |p, cx| {
            assert_eq!(p.filter.read(cx).value().as_ref(), expected)
        });
    }
}

#[gpui_kit::test]
async fn history_queries_residuals_preserve_selection_and_mark_errors(cx: &mut TestAppContext) {
    let fixture = Fixture::new("residual", 12);
    let mut project = Project::open(&fixture.path).unwrap();
    project
        .save_history_filter("post", "method = POST")
        .unwrap();
    project.close().unwrap();
    let ui = open_fixture(cx, &fixture, 12 + DEMO_ROWS).await;
    let page = history_page(&ui, cx);
    let login = ui.state.update(cx, |s, cx| {
        assert_eq!(s.saved_filters.entries[0].query, "req.method eq \"POST\"");
        s.select_row(1, cx);
        s.selected_exchange().unwrap()
    });
    press(&ui, cx, crate::secondary!("l"));
    cx.update_window(ui.window, |_, w, cx| {
        w.input("preset:post and resp.body cont Alice", cx)
    })
    .unwrap();
    cx.executor().advance_clock(Duration::from_millis(400));
    cx.run_until_parked();
    render(&ui, cx);
    ui.state.update(cx, |s, cx| {
        assert_eq!(s.history_len(), 1, "{:?}", s.filter_error);
        assert_eq!(s.history_row(0).unwrap().id, login);
        assert_eq!(s.selected_row(), Some(0));
        assert!(s.save_named_filter("Alice", cx));
        s.set_filter_text("resp.status eq foo".into(), cx);
        s.apply_filter_text(cx);
        assert_eq!(s.saved_filters.span, Some(15..18));
        assert_eq!(s.history_len(), 1);
    });
    render(&ui, cx);
    page.read_with(cx, |p, cx| {
        assert_eq!(p.filter.read(cx).value().as_ref(), "resp.status eq foo")
    });
}

#[gpui_kit::test]
async fn custom_columns_and_collection_notes_survive_reopen(cx: &mut TestAppContext) {
    use gpui_kit::component::table::TableDelegate;
    use workbench_core::tools::query::{Column, Extract, Side};
    let fixture = Fixture::new("collection-columns", 4);
    let ui = open_fixture(cx, &fixture, 4 + DEMO_ROWS).await;
    let page = history_page(&ui, cx);
    let login = ui.state.update(cx, |s, cx| {
        let mut layout = s.columns.layout.clone();
        layout.hidden.insert("MIME".into());
        layout.custom.push(Column {
            name: "User".into(),
            extract: Extract::Json {
                side: Side::Response,
                pointer: "/user/name".into(),
            },
        });
        s.change_columns(layout, cx).unwrap();
        s.show_history_rows(0..5, cx);
        s.history_row(1).unwrap().id
    });
    cx.run_until_parked();
    render(&ui, cx);
    page.read_with(cx, |p, cx| {
        let table = p.table.read(cx).delegate();
        assert_eq!(table.cell_text(1, 6, cx), "Alice");
    });
    ui.state.update(cx, |s, cx| {
        assert!(s.edit_collection(None, "Session", cx));
        s.add_to_collection(0, login, cx);
        s.add_to_collection(0, login, cx);
        assert!(s.edit_collection(Some(0), "Sessions", cx));
    });
    let organizer = tool_page::<crate::pages::organizer::OrganizerPage>(&ui, cx, PageId::Organizer);
    render(&ui, cx);
    cx.update_window(ui.window, |_, window, cx| {
        organizer.update(cx, |p, cx| {
            assert_eq!(p.results.inspector.id(cx), Some(login));
            p.note
                .update(cx, |i, cx| i.set_value("Check expiry", window, cx));
            p.save_note(cx);
        })
    })
    .unwrap();
    ui.state.update(cx, |s, cx| s.close_project(cx));
    cx.run_until_parked();
    ui.state
        .update(cx, |s, cx| s.open_project(&fixture.path, cx));
    cx.run_until_parked();
    render(&ui, cx);
    ui.state.read_with(cx, |s, _| {
        let c = &s.organizer.collections[0];
        assert_eq!(c.name, "Sessions");
        assert_eq!(c.items.len(), 1);
        assert_eq!(c.items[0].note, "Check expiry");
        assert_eq!(s.columns.layout.custom[0].name, "User");
        assert!(s.columns.layout.hidden.contains("MIME"));
    });
}

#[gpui_kit::test]
async fn sitemap_selects_all_descendants_independently_of_history(cx: &mut TestAppContext) {
    use gpui_kit::component::table::TableDelegate;
    let fixture = Fixture::new("sitemap", 4).with_sources();
    let ui = open_fixture(cx, &fixture, 4 + DEMO_ROWS).await;
    ui.state.update(cx, |s, cx| {
        s.set_filter_text("source eq plugin".into(), cx);
        s.apply_filter_text(cx);
    });
    let page = tool_page::<crate::pages::sitemap::SitemapPage>(&ui, cx, PageId::Sitemap);
    render(&ui, cx);
    cx.update_window(ui.window, |_, w, cx| {
        page.read(cx).filter.clone().update(cx, |input, cx| {
            input.set_value("shop.example.test:443/api", w, cx)
        });
    })
    .unwrap();
    render(&ui, cx);
    page.read_with(cx, |p, cx| {
        assert_eq!(p.results.table.read(cx).delegate().rows_count(cx), 2)
    });
    let tree = page.read_with(cx, |p, _| p.tree.clone());
    tree.update(cx, |t, cx| {
        let ix = t.index_of(&"shop.example.test:443/api".into()).unwrap();
        t.set_selected_index(Some(ix), cx);
    });
    render(&ui, cx);
    page.read_with(cx, |p, cx| {
        let table = p.results.table.read(cx).delegate();
        assert_eq!(table.rows_count(cx), 2);
        assert_eq!(table.row(1, cx).unwrap().path, "/api/login");
    });
    ui.state
        .read_with(cx, |s, _| assert_eq!(s.history_len(), 1));
}

#[gpui_kit::test]
async fn search_streams_a_response_body_and_opens_its_exchange(cx: &mut TestAppContext) {
    use workbench_core::tools::query::{Part, Side};
    let fixture = Fixture::new("body-search", 12);
    let ui = open_fixture(cx, &fixture, 12 + DEMO_ROWS).await;
    let page = tool_page::<crate::pages::search::SearchPage>(&ui, cx, PageId::Search);
    cx.update_window(ui.window, |_, w, cx| {
        page.update(cx, |p, cx| {
            p.options.side = Some(Side::Response);
            p.options.part = Some(Part::Body);
            p.options.regex = true;
            p.input.update(cx, |i, cx| i.set_value("Al.ce", w, cx));
            p.run(cx);
        })
    })
    .unwrap();
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(100));
    cx.run_until_parked();
    render(&ui, cx);
    let id = ui.state.read_with(cx, |s, _| {
        assert!(!s.search.running);
        assert_eq!(s.search.progress.scanned, 12 + DEMO_ROWS);
        assert_eq!(s.search.hits.len(), 1);
        let hit = &s.search.hits[0].hit;
        assert_eq!(&hit.snippet[hit.highlight.clone()], "Alice");
        hit.exchange_id
    });
    page.read_with(cx, |p, _| p.table.clone())
        .update(cx, |t, cx| t.set_selected_row(0, cx));
    cx.run_until_parked();
    page.read_with(cx, |p, cx| {
        assert_eq!(
            p.inspector
                .selection
                .read(cx)
                .detail
                .as_ref()
                .unwrap()
                .0
                .summary
                .id,
            id
        )
    });
}

#[gpui_kit::test]
async fn logger_filters_by_source_independently_of_history(cx: &mut TestAppContext) {
    use gpui_kit::component::table::TableDelegate;
    let fixture = Fixture::new("logger", 5).with_sources();
    let ui = open_fixture(cx, &fixture, 5 + DEMO_ROWS).await;
    let page = tool_page::<crate::pages::logger::LoggerPage>(&ui, cx, PageId::Logger);
    render(&ui, cx);
    page.update(cx, |p, cx| {
        p.filter(Some("replay".into()), cx);
        p.toggle_tail(cx);
    });
    render(&ui, cx);
    page.read_with(cx, |p, cx| {
        let table = p.results.table.read(cx).delegate();
        assert_eq!(table.rows_count(cx), 1);
        assert_eq!(table.cell_text(0, 2, cx), "replay");
        assert_eq!(table.row(0, cx).unwrap().path, "/api/login");
    });
    assert_eq!(
        ui.state.read_with(cx, |s, _| s.history_len()),
        5 + DEMO_ROWS
    );
}
