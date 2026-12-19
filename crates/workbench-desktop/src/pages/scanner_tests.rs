//! Exercise the real shell, project lifecycle, table and native save dialog.

use super::ScannerPage;
use crate::{
    pages::{PageId, findings::FindingsPage, reports::ReportsPage, results::Results},
    settings::Settings,
    shell::Shell,
    state::{AppState, StartupProject},
    test_support::Fixture,
};
use gpui_kit::{
    AnyWindowHandle, AppContext, Bounds, Entity, Point, TestAppContext, WindowBounds,
    WindowOptions, px, size,
    test::{TestAppContextExt, TestWindowExt},
};
use std::{sync::Arc, time::Duration};
use workbench_core::{MemoryCredentialStore, tools::findings::Status};

const WAIT: Duration = Duration::from_secs(30);

struct Ui {
    app: Entity<AppState>,
    shell: Entity<Shell>,
    window: AnyWindowHandle,
    results: Entity<Results>,
}

impl Ui {
    async fn open(cx: &mut TestAppContext, fixture: &Fixture) -> Self {
        let ui = cx.update(|cx| {
            let settings = Settings::ephemeral();
            crate::init_app(&settings, cx);
            let app = AppState::install(
                Some(Arc::new(MemoryCredentialStore::new())),
                settings,
                Some(StartupProject::Open(fixture.path.clone())),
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
            .unwrap();
            Self {
                app,
                shell,
                window,
                results: AppState::results(cx),
            }
        });
        ui.ready(cx).await;
        ui
    }

    async fn ready(&self, cx: &mut TestAppContext) {
        let app = self.app.clone();
        let results = self.results.clone();
        cx.wait_for(self.window, WAIT, move |_, cx| {
            app.read(cx).project_open()
                && !app.read(cx).history_loading()
                && results.read(cx).data.ready()
        })
        .await;
    }

    fn show<T: 'static>(&self, page: PageId, cx: &mut TestAppContext) -> Entity<T> {
        let entity = cx
            .update_window(self.window, |_, window, cx| {
                self.shell
                    .update(cx, |shell, cx| shell.show(page, window, cx));
                window.render_frame(cx);
                self.shell
                    .read(cx)
                    .page_view(page)
                    .unwrap()
                    .clone()
                    .downcast::<T>()
                    .unwrap()
            })
            .unwrap();
        cx.run_until_parked();
        entity
    }

    fn click(&self, id: &'static str, cx: &mut TestAppContext) {
        cx.update_window(self.window, |_, w, cx| {
            w.render_frame(cx);
            w.click(id, cx);
        })
        .unwrap();
        cx.run_until_parked();
    }

    async fn saved(&self, cx: &mut TestAppContext) {
        let results = self.results.clone();
        cx.wait_for(self.window, WAIT, move |_, cx| {
            let d = &results.read(cx).data;
            !d.saving && d.scanner.control.is_none()
        })
        .await;
        self.results.read_with(cx, |s, _| {
            assert_eq!(s.data.error, None);
            assert_eq!(s.data.scanner.error, None);
        });
    }

    async fn scan(&self, cx: &mut TestAppContext) {
        self.show::<ScannerPage>(PageId::Scanner, cx);
        self.click("scan-history", cx);
        self.saved(cx).await;
        self.results.read_with(cx, |s, _| {
            let p = s.data.scanner.progress.unwrap();
            assert_eq!(p.completed, p.total);
            assert!(!s.data.store.is_empty());
        });
    }
}

#[gpui_kit::test]
async fn scan_table_triage_rescan_and_reopen(cx: &mut TestAppContext) {
    let fixture = Fixture::new("results-triage", 72);
    let ui = Ui::open(cx, &fixture).await;
    ui.scan(cx).await;
    let page = ui.show::<FindingsPage>(PageId::Findings, cx);
    let table = page.read_with(cx, |p, _| p.table.clone());
    let (id, n) = table.read_with(cx, |t, cx| {
        let ids = &t.delegate().ids;
        assert_eq!(ids.len(), ui.results.read(cx).data.store.len());
        (ids[0], ids.len())
    });
    table.update(cx, |t, cx| t.set_selected_row(0, cx));
    cx.run_until_parked();
    cx.update_window(ui.window, |_, w, cx| {
        w.render_frame(cx);
        page.update(cx, |p, cx| {
            p.notes
                .update(cx, |input, cx| input.set_value("Review complete", w, cx));
            p.save(Some(Status::Confirmed), cx);
        });
    })
    .unwrap();
    ui.saved(cx).await;
    ui.scan(cx).await;
    ui.app.update(cx, |s, cx| s.close_project(cx));
    let app = ui.app.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        !app.read(cx).project_busy() && !app.read(cx).project_open()
    })
    .await;
    ui.results
        .read_with(cx, |s, _| assert!(s.data.store.is_empty()));
    ui.app.update(cx, |s, cx| s.open_project(&fixture.path, cx));
    ui.ready(cx).await;
    ui.results.read_with(cx, |s, _| {
        assert_eq!(s.data.store.len(), n);
        let f = s.data.store.get(id).unwrap();
        assert_eq!(f.status, Status::Confirmed);
        assert_eq!(f.notes, "Review complete");
    });
}

#[gpui_kit::test]
async fn custom_check_validation_and_edit(cx: &mut TestAppContext) {
    let fixture = Fixture::new("results-check", 0);
    let ui = Ui::open(cx, &fixture).await;
    let page = ui.show::<ScannerPage>(PageId::Scanner, cx);
    let editor = page.read_with(cx, |p, _| p.editor.clone());
    cx.update_window(ui.window, |_, w, cx| {
        editor.update(cx, |e, cx| e.set_value("{", w, cx))
    })
    .unwrap();
    ui.click("save-check", cx);
    page.read_with(cx, |p, _| {
        assert!(p.error.as_ref().unwrap().contains("invalid policy JSON"))
    });
    cx.update_window(ui.window, |_, w, cx| {
        w.render_frame(cx);
        assert!(w.try_find("rule-error").is_some());
        page.update(cx, |p, cx| p.edit(None, w, cx));
    })
    .unwrap();
    ui.click("save-check", cx);
    ui.saved(cx).await;
    ui.scan(cx).await;
    ui.results.read_with(cx, |s, _| {
        assert!(s.data.rows().iter().any(|f| f.rule_id == "project.cache"))
    });
    ui.click("delete", cx);
    ui.saved(cx).await;
    ui.results
        .read_with(cx, |s, _| assert!(s.data.scanner.checks.rules.is_empty()));
}

#[gpui_kit::test]
async fn exported_report_matches_visible_preview(cx: &mut TestAppContext) {
    let fixture = Fixture::new("results-report", 0);
    let ui = Ui::open(cx, &fixture).await;
    ui.scan(cx).await;
    let page = ui.show::<ReportsPage>(PageId::Reports, cx);
    let probe = page.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        probe.read(cx).preview.is_some()
    })
    .await;
    cx.update_window(ui.window, |_, w, cx| w.render_frame(cx))
        .unwrap();
    let preview = page.read_with(cx, |p, cx| p.output.read(cx).value().to_string());
    assert!(preview.starts_with("# Findings report"));
    ui.click("export-report", cx);
    assert!(cx.did_prompt_for_new_path());
    let path = fixture.dir.join("report.md");
    cx.simulate_new_path_selection(|_| Some(path.clone()));
    cx.run_until_parked();
    let results = ui.results.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| !results.read(cx).data.writing)
        .await;
    assert_eq!(std::fs::read_to_string(path).unwrap(), preview);
}

#[gpui_kit::test]
async fn live_policy_review_follows_proxy_events(cx: &mut TestAppContext) {
    let fixture = Fixture::new("results-live", 0);
    let ui = Ui::open(cx, &fixture).await;
    ui.show::<ScannerPage>(PageId::Scanner, cx);
    ui.results.update(cx, |s, cx| s.set_live(true, cx));
    ui.app.update(cx, |app, cx| {
        app.set_first_listener_bind("127.0.0.1:0");
        app.toggle_capture(cx);
    });
    let app = ui.app.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        app.read(cx).core.listener_state().is_listening()
    })
    .await;
    let addr = ui
        .app
        .read_with(cx, |s, _| s.core.listener_state().bind_addr().unwrap());
    std::thread::spawn(move || crate::smoke::capture::run_test_binary_exchange(addr))
        .join()
        .unwrap()
        .unwrap();
    cx.run_until_parked();
    cx.executor().advance_clock(Duration::from_millis(300));
    cx.run_until_parked();
    ui.saved(cx).await;
    ui.results
        .read_with(cx, |s, _| assert!(!s.data.store.is_empty()));
    ui.results.update(cx, |s, cx| s.set_live(false, cx));
    ui.app.update(cx, |s, cx| s.stop_capture(cx));
    let app = ui.app.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        app.read(cx).core.listener_state().is_stopped()
    })
    .await;
}

#[gpui_kit::test]
async fn cancel_then_review_only_the_selected_exchange(cx: &mut TestAppContext) {
    let fixture = Fixture::new("results-cancel", 66);
    let ui = Ui::open(cx, &fixture).await;
    ui.show::<ScannerPage>(PageId::Scanner, cx);
    ui.results.update(cx, |s, cx| {
        s.scan(false, cx);
        s.data.scanner.control.as_ref().unwrap().cancel();
    });
    ui.saved(cx).await;
    ui.results.read_with(cx, |s, _| {
        assert!(s.data.scanner.progress.unwrap().cancelled);
        assert!(s.data.store.is_empty());
    });
    let selected = ui.app.update(cx, |app, cx| {
        app.select_row(4, cx);
        app.history_row(4).unwrap().id
    });
    ui.click("selection", cx);
    ui.saved(cx).await;
    ui.results.read_with(cx, |s, _| {
        assert_eq!(s.data.scanner.progress.unwrap().total, 1);
        assert!(!s.data.store.is_empty());
        for f in s.data.rows() {
            assert_eq!(f.evidence[0].exchange_id, selected.as_i64());
        }
    });
}

#[test]
fn catalog_matches_registered_checks() {
    let checks = workbench_core::tools::passive::PassiveScanner::default();
    let mut ids = super::BUILTIN_CHECKS
        .iter()
        .map(|(id, _, _)| *id)
        .collect::<Vec<_>>();
    ids.sort_unstable();
    assert_eq!(ids, checks.ids().collect::<Vec<_>>());
}
