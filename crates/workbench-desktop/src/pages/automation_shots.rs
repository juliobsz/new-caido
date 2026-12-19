//! Screenshot staging for the proxy, scripts, workflows, plugins and files
//! pages (used by `shots.rs`).

use std::path::PathBuf;
use std::time::Duration;

use gpui_kit::{AnyWindowHandle, Entity, HeadlessAppContext};
use workbench_core::automation::script::ScriptKind;
use workbench_core::automation::workflow::{
    Codec, Edge, Node, NodeKind, PortType, Position, WorkflowKind,
};

use super::PageId;
use crate::shell::Shell;
use crate::state::AppState;
use crate::state::automation::Target;

type Step = fn(&Entity<AppState>, &Entity<Shell>, AnyWindowHandle, &mut HeadlessAppContext);

/// Runs background work and lets the toasts it raised expire.
pub(crate) fn settle(cx: &mut HeadlessAppContext) {
    for _ in 0..40 {
        cx.run_until_parked();
        cx.advance_clock(Duration::from_millis(250));
    }
}

pub(crate) fn examples_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../workbench-core/src/automation/plugin/examples")
}

pub(crate) fn stage_scripts(state: &Entity<AppState>, cx: &mut HeadlessAppContext) {
    cx.update(|cx| {
        state.update(cx, |s, cx| {
            s.add_script(ScriptKind::Filter, cx);
            s.edit_script(cx, |sc| sc.name = "Only API posts".into());
            s.add_script(ScriptKind::Analyze, cx);
            s.edit_script(cx, |sc| {
                sc.name = "Flag missing auth".into();
                sc.enabled = false;
            });
            s.add_script(ScriptKind::Transform, cx);
            s.edit_script(cx, |sc| {
                sc.name = "Tag requests".into();
                sc.source = "// Tag every request and drop tracking cookies.\nrequest.set_header(\"X-Pentest\", \"workbench\");\nif request.header(\"Cookie\") != \"\" {\n    log(\"cookie seen: \" + request.header(\"Cookie\"));\n}\nrequest.remove_header(\"X-API-Key\");\n".into();
            });
            s.run_selected_script(Target::sample(), cx);
        })
    });
    settle(cx);
}

pub(crate) fn stage_workflows(state: &Entity<AppState>, cx: &mut HeadlessAppContext) {
    cx.update(|cx| {
        state.update(cx, |s, cx| {
            s.add_workflow(WorkflowKind::Passive, cx);
            s.add_workflow(WorkflowKind::Manual, cx);
            s.edit_workflow(false, cx, |w| {
                let g = &mut w.workflow;
                g.name = "Extract session token".into();
                let node = |id, x, y, kind| Node {
                    id,
                    position: Position { x, y },
                    kind,
                };
                g.nodes = vec![
                    node(1, 0., 80., NodeKind::Input(PortType::Text)),
                    node(2, 215., 20., NodeKind::Decode(Codec::Base64)),
                    node(
                        3,
                        430.,
                        60.,
                        NodeKind::Script {
                            source: "utf8(input)".into(),
                            input: PortType::Bytes,
                            output: PortType::Text,
                        },
                    ),
                    node(
                        4,
                        645.,
                        0.,
                        NodeKind::RegexExtract {
                            pattern: "token=([a-z0-9]+)".into(),
                            group: 1,
                        },
                    ),
                    node(
                        5,
                        645.,
                        190.,
                        NodeKind::SetVariable {
                            name: "decoded".into(),
                            ty: PortType::Text,
                        },
                    ),
                    node(6, 860., 20., NodeKind::Output(PortType::List)),
                ];
                let edge = |from, output: &str, to, input: &str| Edge {
                    from,
                    output: output.into(),
                    to,
                    input: input.into(),
                };
                g.edges = vec![
                    edge(1, "out", 2, "in"),
                    edge(2, "out", 3, "in"),
                    edge(3, "out", 4, "in"),
                    edge(3, "out", 5, "in"),
                    edge(4, "out", 6, "in"),
                ];
            });
            s.run_selected_workflow("dG9rZW49YWJjMTIz".into(), Target::sample(), cx);
        })
    });
    settle(cx);
}

pub(crate) fn stage_plugins(state: &Entity<AppState>, cx: &mut HeadlessAppContext) {
    let dir = examples_dir();
    cx.update(|cx| {
        state.update(cx, |s, cx| {
            s.install_plugin_from(&dir.join("highlight-api-keys"), cx);
            s.enable_plugin("highlight-api-keys", cx);
            s.run_plugin_command_on(
                "highlight-api-keys",
                "Check for API key",
                Target::sample(),
                cx,
            );
        })
    });
    settle(cx);
}

pub(crate) fn stage_files(state: &Entity<AppState>, cx: &mut HeadlessAppContext) {
    let dir = std::env::temp_dir().join(format!("wb-shots-files-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("api-endpoints.txt");
    let words: Vec<String> = [
        "admin",
        "api",
        "api/v1",
        "api/v2",
        "auth",
        "backup",
        "config",
        "console",
        "debug",
        "graphql",
        "health",
        "internal",
        "login",
        "logout",
        "metrics",
        "oauth",
        "private",
        "register",
        "reset-password",
        "search",
        "server-status",
        "swagger.json",
        "upload",
        "users",
        "v1/users",
        "wp-admin",
        ".env",
        ".git/config",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let _ = std::fs::write(&path, words.join("\n") + "\n");
    cx.update(|cx| state.update(cx, |s, cx| s.ensure_files_loaded(cx)));
    settle(cx);
    let id = workbench_core::tools::files::FileId::Imported("api-endpoints.txt".into());
    cx.update(|cx| {
        state.update(cx, |s, cx| {
            if s.files.files.iter().any(|f| f.id == id) {
                s.select_file(id.clone(), cx);
            } else {
                s.import_file(&path, None, cx);
            }
        })
    });
    settle(cx);
}

/// Additional states captured after a page's main screenshot.
pub(crate) fn extra_states(page: PageId) -> Vec<(&'static str, Step)> {
    match page {
        PageId::Proxy => vec![("listener-form", |_, shell, window, cx| {
            let view = cx.update(|cx| shell.read(cx).page_view(PageId::Proxy).cloned());
            if let Some(view) = view.and_then(|v| v.downcast::<super::proxy::ProxyPage>().ok()) {
                let _ = cx.update_window(window, |_, window, cx| {
                    view.update(cx, |page, cx| page.open_listener_form(None, window, cx))
                });
            }
        })],
        PageId::Scripts => vec![("compile-error", |state, _, _, cx| {
            cx.update(|cx| {
                state.update(cx, |s, cx| {
                    s.select_script(0, cx);
                    s.edit_script(cx, |sc| {
                        sc.source = "// Return true for exchanges that match.\nlet api = request.path.contains(\"/api/\");\nrequest.method == == \"POST\" && api\n".into()
                    });
                })
            });
        })],
        PageId::Workflows => vec![("invalid", |state, _, _, cx| {
            cx.update(|cx| {
                state.update(cx, |s, cx| {
                    s.add_workflow_node(
                        NodeKind::Condition(PortType::Text),
                        Position { x: 230., y: 200. },
                        cx,
                    );
                })
            });
        })],
        PageId::Plugins => vec![("catalog", |_, shell, _, cx| {
            let view = cx.update(|cx| shell.read(cx).page_view(PageId::Plugins).cloned());
            if let Some(view) = view.and_then(|v| v.downcast::<super::plugins::PluginsPage>().ok())
            {
                cx.update(|cx| {
                    view.update(cx, |page, cx| {
                        page.tab = super::plugins::PluginsTab::Catalog;
                        cx.notify();
                    })
                });
            }
        })],
        _ => Vec::new(),
    }
}
