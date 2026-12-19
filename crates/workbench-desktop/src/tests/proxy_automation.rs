//! Headless tests of the proxy settings, listeners, scripts, workflows,
//! plugins and files pages.

use std::path::PathBuf;

use gpui_kit::test::TestAppContextExt;
use gpui_kit::{AppContext, Entity, TestAppContext};
use workbench_core::ExchangeState;
use workbench_core::automation::script::ScriptKind;
use workbench_core::automation::workflow::{
    Codec, NodeKind, PortType, Position, Value, WorkflowKind,
};
use workbench_core::tools::files::FileId;

use gpui_kit::test::TestWindowExt;

use super::{Ui, WAIT, open, render, show};
use crate::pages::PageId;
use crate::pages::scripts::ScriptsPage;
use crate::state::automation::Target;
use crate::state::{AppState, StartupProject};
use crate::test_support::Fixture;

async fn create(cx: &mut TestAppContext, name: &str) -> (Ui, Fixture) {
    let fixture = Fixture::empty(name);
    let ui = open(cx, Some(StartupProject::Create(fixture.path.clone())));
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| {
        let s = state.read(cx);
        s.project_open() && !s.project_busy()
    })
    .await;
    (ui, fixture)
}

#[track_caller]
fn wait(
    ui: &Ui,
    cx: &mut TestAppContext,
    f: impl Fn(&AppState) -> bool + 'static,
) -> impl std::future::Future<Output = ()> {
    eprintln!("waiting at {}", std::panic::Location::caller());
    wait_inner(ui, cx, f)
}

async fn wait_inner(ui: &Ui, cx: &mut TestAppContext, f: impl Fn(&AppState) -> bool + 'static) {
    let state = ui.state.clone();
    cx.wait_for(ui.window, WAIT, move |_, cx| f(state.read(cx)))
        .await;
}

fn update<R>(
    state: &Entity<AppState>,
    cx: &mut TestAppContext,
    f: impl FnOnce(&mut AppState, &mut gpui_kit::Context<AppState>) -> R,
) -> R {
    state.update(cx, f)
}

#[gpui_kit::test]
async fn two_listeners_start_capture_and_stop_independently(cx: &mut TestAppContext) {
    let (ui, _fixture) = create(cx, "two-listeners").await;
    show(&ui, cx, PageId::Proxy);
    update(&ui.state, cx, |s, cx| {
        s.set_first_listener_bind("127.0.0.1:0");
        let key = s.proxy.next_key();
        s.edit_proxy_draft(cx, |d| {
            d.listeners
                .push(crate::state::proxy_settings::ListenerDraft {
                    key,
                    bind: "127.0.0.1:0".into(),
                    allow_remote: false,
                    invisible: false,
                    invisible_tls_port: "443".into(),
                    auto_start: false,
                })
        });
        s.toggle_capture(cx);
    });
    wait(&ui, cx, |s| {
        s.running_listener_count() == 2 && !s.listeners_transitioning()
    })
    .await;
    render(&ui, cx);
    let (addrs, keys) = ui.state.read_with(cx, |s, _| {
        let keys: Vec<u64> = s.proxy.draft.listeners.iter().map(|r| r.key).collect();
        (
            s.engine_listeners()
                .into_iter()
                .map(|l| l.bind_addr)
                .collect::<Vec<_>>(),
            keys,
        )
    });
    assert_eq!(addrs.len(), 2);
    assert_ne!(addrs[0], addrs[1]);
    for (i, addr) in addrs.iter().enumerate() {
        let addr = *addr;
        let exchange =
            std::thread::spawn(move || crate::smoke::capture::run_test_binary_exchange(addr));
        exchange
            .join()
            .expect("exchange thread")
            .expect("exchange through the proxy");
        let rows = i + 1;
        wait(&ui, cx, move |s| {
            s.history_len() == rows
                && (0..rows).all(|r| {
                    s.history_row(r)
                        .is_some_and(|row| row.state == ExchangeState::Complete)
                })
        })
        .await;
    }
    // Both rows report running; stopping the second leaves the first up.
    ui.state.read_with(cx, |s, _| {
        for key in &keys {
            assert!(matches!(
                s.row_run(*key),
                crate::state::capture::RowRun::Running(_)
            ));
        }
    });
    let second = keys[1];
    update(&ui.state, cx, |s, cx| s.stop_listener(second, cx));
    wait(&ui, cx, |s| {
        s.running_listener_count() == 1 && !s.listeners_transitioning()
    })
    .await;
    ui.state.read_with(cx, |s, _| {
        assert!(s.core.listener_state().is_listening());
        assert_eq!(s.row_run(second), crate::state::capture::RowRun::Stopped);
    });
    update(&ui.state, cx, |s, cx| s.toggle_capture(cx));
    wait(&ui, cx, |s| !s.any_listener_active()).await;
    for addr in addrs {
        crate::smoke::capture::check_test_rebind(addr).expect("port released");
    }
}

#[gpui_kit::test]
async fn proxy_settings_validate_save_and_reload(cx: &mut TestAppContext) {
    let (ui, fixture) = create(cx, "proxy-settings").await;
    show(&ui, cx, PageId::Proxy);
    // Invalid: upstream port out of range and a bad DNS address.
    update(&ui.state, cx, |s, cx| {
        s.edit_proxy_draft(cx, |d| {
            d.upstream = crate::state::proxy_settings::UpstreamChoice::Http;
            d.upstream_host = "proxy.corp.test".into();
            d.upstream_port = "70000".into();
            d.dns = vec![("api.test".into(), "999.1.1.1".into())];
        });
        s.save_proxy_settings(cx);
    });
    render(&ui, cx);
    ui.state.read_with(cx, |s, _| {
        assert!(s.proxy.errors.contains_key("upstream_proxy.port"));
        assert!(s.proxy.errors.contains_key("dns_overrides[0].address"));
        assert!(s.proxy.dirty());
        assert!(s.proxy.saved.upstream_proxy.is_none());
    });
    // PEM the engine refuses is reported on its field.
    update(&ui.state, cx, |s, cx| {
        s.edit_proxy_draft(cx, |d| {
            d.upstream_port = "3128".into();
            d.dns = vec![("api.test".into(), "127.0.0.1".into())];
            d.extra_roots_pem =
                "-----BEGIN CERTIFICATE-----\nbm90IGEgY2VydA==\n-----END CERTIFICATE-----".into();
        });
        s.save_proxy_settings(cx);
    });
    wait(&ui, cx, |s| !s.proxy.saving).await;
    ui.state.read_with(cx, |s, _| {
        assert!(
            s.proxy.errors.contains_key("tls.extra_roots_pem"),
            "{:?}",
            s.proxy.errors
        );
    });
    // Valid: saves, then survives a reopen.
    update(&ui.state, cx, |s, cx| {
        s.edit_proxy_draft(cx, |d| {
            d.extra_roots_pem.clear();
            d.pass_through = vec!["*.bank.test".into()];
            d.ignore_upstream_errors = true;
            d.listeners[0].auto_start = true;
            d.listeners[0].bind = "127.0.0.1:0".into();
        });
        s.save_proxy_settings(cx);
    });
    wait(&ui, cx, |s| !s.proxy.saving && !s.proxy.dirty()).await;
    ui.state
        .read_with(cx, |s, _| assert!(s.proxy.errors.is_empty()));
    update(&ui.state, cx, |s, cx| s.close_project(cx));
    wait(&ui, cx, |s| !s.project_open() && !s.project_busy()).await;
    let path = fixture.path.clone();
    update(&ui.state, cx, |s, cx| s.open_project(&path, cx));
    wait(&ui, cx, |s| s.project_open() && !s.project_busy()).await;
    // The auto-start listener comes up with the project.
    wait(&ui, cx, |s| {
        s.running_listener_count() == 1 && !s.listeners_transitioning()
    })
    .await;
    ui.state.read_with(cx, |s, _| {
        let saved = &s.proxy.saved;
        assert_eq!(saved.pass_through, vec!["*.bank.test".to_string()]);
        assert!(saved.tls.ignore_upstream_errors);
        let proxy = saved.upstream_proxy.as_ref().expect("upstream proxy");
        assert_eq!((proxy.host.as_str(), proxy.port), ("proxy.corp.test", 3128));
        assert_eq!(saved.dns_overrides[0].address.to_string(), "127.0.0.1");
        assert_eq!(s.proxy.draft.upstream_port, "3128");
        assert!(!s.proxy.dirty());
        let engine = s.core.engine_handle().expect("engine");
        assert_eq!(engine.settings(), *saved);
    });
    render(&ui, cx);
    update(&ui.state, cx, |s, cx| s.toggle_capture(cx));
    wait(&ui, cx, |s| !s.any_listener_active()).await;
}

fn scripts_page(ui: &Ui, cx: &mut TestAppContext) -> Entity<ScriptsPage> {
    show(ui, cx, PageId::Scripts);
    ui.shell.read_with(cx, |shell, _| {
        shell
            .page_view(PageId::Scripts)
            .expect("scripts page")
            .clone()
            .downcast::<ScriptsPage>()
            .expect("scripts view")
    })
}

#[gpui_kit::test]
async fn script_compile_error_is_marked_and_a_filter_runs(cx: &mut TestAppContext) {
    let (ui, _fixture) = create(cx, "scripts").await;
    let page = scripts_page(&ui, cx);
    update(&ui.state, cx, |s, cx| s.add_script(ScriptKind::Filter, cx));
    render(&ui, cx);
    // Typing a broken script in the editor marks its line.
    cx.update_window(ui.window, |_, window, cx| {
        let editor = page.read(cx).editor.clone();
        editor.update(cx, |e, cx| e.set_value("", window, cx));
        let handle = gpui_kit::Focusable::focus_handle(editor.read(cx), cx);
        window.focus(&handle, cx);
        window.input("let ok = request.method == == 1", cx);
    })
    .unwrap();
    render(&ui, cx);
    let (compile, source) = ui.state.read_with(cx, |s, _| {
        let sc = &s.automation.scripts;
        (
            sc.compile.clone(),
            sc.selected_script().unwrap().source.clone(),
        )
    });
    assert!(source.contains("== =="), "{source:?}");
    let err = compile.expect("checked").expect_err("does not compile");
    assert!(err.line >= 1, "{err:?}");
    let marked = page.read_with(cx, |p, cx| {
        p.editor
            .read(cx)
            .diagnostics()
            .map(|d| d.len())
            .unwrap_or_default()
    });
    assert_eq!(marked, 1);
    // A working filter runs on an exchange.
    cx.update_window(ui.window, |_, window, cx| {
        let editor = page.read(cx).editor.clone();
        editor.update(cx, |e, cx| e.set_value("", window, cx));
        let handle = gpui_kit::Focusable::focus_handle(editor.read(cx), cx);
        window.focus(&handle, cx);
        window.input(
            "request.method == \"POST\" && request.header(\"X-API-Key\") != \"\"",
            cx,
        );
    })
    .unwrap();
    render(&ui, cx);
    ui.state.read_with(cx, |s, _| {
        assert_eq!(s.automation.scripts.compile, Some(Ok(())));
    });
    let marked = page.read_with(cx, |p, cx| {
        p.editor
            .read(cx)
            .diagnostics()
            .map(|d| d.len())
            .unwrap_or_default()
    });
    assert_eq!(marked, 0);
    update(&ui.state, cx, |s, cx| {
        s.run_selected_script(Target::sample(), cx)
    });
    wait(&ui, cx, |s| s.automation.scripts.run.is_some()).await;
    ui.state.read_with(cx, |s, _| {
        let run = s.automation.scripts.run.as_ref().unwrap();
        assert_eq!(run.result.as_ref().unwrap().summary, "Filter matched: true");
    });
    // The library persists in the project.
    cx.executor()
        .advance_clock(std::time::Duration::from_secs(1));
    render(&ui, cx);
    let stored = ui.state.read_with(cx, |s, _| {
        s.core
            .tool_store()
            .unwrap()
            .get::<workbench_core::automation::script::ScriptStore>(
                crate::state::automation::scripts::COLLECTION,
                crate::state::automation::scripts::DOCUMENT,
            )
            .unwrap()
            .unwrap()
    });
    assert_eq!(stored.scripts.len(), 1);
    assert!(stored.scripts[0].source.contains("X-API-Key"));
}

#[gpui_kit::test]
async fn workflow_built_from_nodes_validates_and_runs(cx: &mut TestAppContext) {
    let (ui, _fixture) = create(cx, "workflows").await;
    show(&ui, cx, PageId::Workflows);
    let (decode, encode) = update(&ui.state, cx, |s, cx| {
        s.add_workflow(WorkflowKind::Manual, cx);
        s.remove_workflow_edge(0, cx);
        let decode = s
            .add_workflow_node(
                NodeKind::Decode(Codec::Base64),
                Position { x: 250., y: 0. },
                cx,
            )
            .unwrap();
        let encode = s
            .add_workflow_node(
                NodeKind::Encode(Codec::Hex),
                Position { x: 500., y: 0. },
                cx,
            )
            .unwrap();
        s.connect_workflow_ports(1, "out", decode, "in", cx);
        s.connect_workflow_ports(decode, "out", encode, "in", cx);
        (decode, encode)
    });
    render(&ui, cx);
    // The output node has no input yet: the graph is invalid on that node.
    ui.state.read_with(cx, |s, _| {
        let entry = s.automation.workflows.selected_entry().unwrap();
        assert!(!entry.node_errors(2).is_empty(), "{:?}", entry.errors);
    });
    // Connect the last edge by dragging from the output port to the input.
    render(&ui, cx);
    cx.update_window(ui.window, |_, window, cx| {
        window.drag_to(
            gpui_kit::SharedString::from(format!("wf-out-{encode}-out")),
            gpui_kit::SharedString::from("wf-in-2-in"),
            cx,
        );
    })
    .unwrap();
    update(&ui.state, cx, |s, cx| {
        s.move_workflow_node(decode, Position { x: 260., y: 40. }, cx);
    });
    render(&ui, cx);
    ui.state.read_with(cx, |s, _| {
        let entry = s.automation.workflows.selected_entry().unwrap();
        assert!(entry.errors.is_empty(), "{:?}", entry.errors);
        assert_eq!(entry.stored.workflow.edges.len(), 3);
    });
    update(&ui.state, cx, |s, cx| {
        s.run_selected_workflow("aGk=".into(), Target::sample(), cx)
    });
    wait(&ui, cx, |s| {
        s.automation.workflows.run.is_some() && !s.automation.workflows.running
    })
    .await;
    render(&ui, cx);
    ui.state.read_with(cx, |s, _| {
        let run = s.automation.workflows.run.as_ref().unwrap();
        let result = run.result.as_ref().expect("ran");
        assert_eq!(result.outputs.get(&2), Some(&Value::Text("6869".into())));
        assert_eq!(result.results.len(), 4);
    });
    // A passive workflow only takes request or response inputs.
    update(&ui.state, cx, |s, cx| {
        s.add_workflow(WorkflowKind::Passive, cx);
        s.set_workflow_node_kind(1, NodeKind::Input(PortType::Text), false, cx);
    });
    ui.state.read_with(cx, |s, _| {
        let entry = s.automation.workflows.selected_entry().unwrap();
        assert!(!entry.node_errors(1).is_empty());
    });
}

fn examples() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../workbench-core/src/automation/plugin/examples")
}

#[gpui_kit::test]
async fn plugins_install_enable_run_and_uninstall(cx: &mut TestAppContext) {
    let (ui, _fixture) = create(cx, "plugins").await;
    show(&ui, cx, PageId::Plugins);
    update(&ui.state, cx, |s, cx| {
        assert!(s.install_plugin_from(&examples().join("highlight-api-keys"), cx));
    });
    ui.state.read_with(cx, |s, _| {
        let p = &s.automation.plugins.installed[0];
        assert!(!p.enabled);
        assert!(s.plugin_commands().is_empty());
    });
    update(&ui.state, cx, |s, cx| {
        assert!(s.enable_plugin("highlight-api-keys", cx))
    });
    let commands = ui.state.read_with(cx, |s, _| s.plugin_commands());
    assert_eq!(commands.len(), 1);
    let palette = cx.update(|cx| crate::shell::palette::dynamic_groups(cx));
    assert!(palette[0].entries[0].label.contains("Check for API key"));
    update(&ui.state, cx, |s, cx| {
        s.run_plugin_command_on(
            "highlight-api-keys",
            "Check for API key",
            Target::sample(),
            cx,
        )
    });
    ui.state.read_with(cx, |s, _| {
        let out = s.automation.plugins.output.as_ref().unwrap();
        assert!(!out.failed);
        assert!(
            out.lines[0].contains("Request contains an API key"),
            "{:?}",
            out.lines
        );
    });
    // Safe mode suspends commands.
    update(&ui.state, cx, |s, cx| s.set_plugin_safe_mode(true, cx));
    ui.state
        .read_with(cx, |s, _| assert!(s.plugin_commands().is_empty()));
    update(&ui.state, cx, |s, cx| s.set_plugin_safe_mode(false, cx));
    ui.state
        .read_with(cx, |s, _| assert_eq!(s.plugin_commands().len(), 1));
    // The bundled catalog installs the other example after its checksum.
    wait(&ui, cx, |s| s.automation.plugins.catalog.is_some()).await;
    let index = ui.state.read_with(cx, |s, _| {
        s.catalog_items()
            .into_iter()
            .find(|i| i.id == "add-request-id-header")
            .expect("catalog entry")
            .index
    });
    update(&ui.state, cx, |s, cx| {
        assert!(s.install_catalog_entry(index, cx))
    });
    ui.state.read_with(cx, |s, _| {
        assert_eq!(s.automation.plugins.installed.len(), 2)
    });
    // The hook plugin rewrites proxied requests once enabled (registered on
    // the engine).
    update(&ui.state, cx, |s, cx| {
        assert!(s.enable_plugin("add-request-id-header", cx));
        let _ = s.engine();
        s.sync_automation_hook();
    });
    ui.state
        .read_with(cx, |s, _| assert!(s.automation_hook_active()));
    update(&ui.state, cx, |s, cx| {
        assert!(s.uninstall_plugin("highlight-api-keys", cx));
        assert!(s.uninstall_plugin("add-request-id-header", cx));
    });
    render(&ui, cx);
    ui.state.read_with(cx, |s, _| {
        assert!(s.automation.plugins.installed.is_empty());
        assert!(!s.automation_hook_active());
    });
    // Persisted: nothing installed after a reload.
    render(&ui, cx);
    update(&ui.state, cx, |s, cx| s.load_plugins(cx));
    ui.state.read_with(cx, |s, _| {
        assert!(s.automation.plugins.installed.is_empty())
    });
}

#[gpui_kit::test]
async fn file_import_preview_rename_and_delete(cx: &mut TestAppContext) {
    let fixture = Fixture::empty("files");
    let ui = open(cx, None);
    let root = fixture.dir.join("appdata");
    let source = fixture.dir.join("users.txt");
    std::fs::write(&source, "alice\nbob\ncarol\r\n\ndave").unwrap();
    update(&ui.state, cx, |s, _| s.files.root = Some(root.clone()));
    show(&ui, cx, PageId::Files);
    wait(&ui, cx, |s| s.files.loaded && s.files.files.len() == 3).await;
    let imported = FileId::Imported("users.txt".into());
    update(&ui.state, cx, |s, cx| s.import_file(&source, None, cx));
    let id = imported.clone();
    wait(&ui, cx, move |s| {
        s.files.files.iter().any(|f| f.id == id)
            && s.files.preview.as_ref().is_some_and(|p| p.id == id)
    })
    .await;
    render(&ui, cx);
    ui.state.read_with(cx, |s, _| {
        let info = s.files.files.iter().find(|f| f.id == imported).unwrap();
        assert_eq!(info.lines, 5);
        assert!(
            s.files
                .preview
                .as_ref()
                .unwrap()
                .text
                .starts_with("alice\nbob")
        );
    });
    update(&ui.state, cx, |s, cx| {
        s.rename_file(&imported, "people.txt", cx)
    });
    let renamed = FileId::Imported("people.txt".into());
    let id = renamed.clone();
    wait(&ui, cx, move |s| s.files.files.iter().any(|f| f.id == id)).await;
    update(&ui.state, cx, |s, cx| s.delete_file(&renamed, cx));
    wait(&ui, cx, |s| s.files.files.len() == 3).await;
    // Built-ins are read-only.
    update(&ui.state, cx, |s, cx| {
        s.delete_file(
            &FileId::Builtin(workbench_core::tools::files::Builtin::CalendarDates),
            cx,
        )
    });
    wait(&ui, cx, |s| s.files.files.len() == 3 && !s.files.loading).await;
}
