//! Native GPUI desktop executable for the HTTP inspection workbench.
//!
//! Launches the desktop window through its normal bootstrap path. Pass
//! `--smoke-launch` to open the real window, wait for the first painted frame,
//! print runtime diagnostics to stderr and exit cleanly. `--create <path>` and
//! `--open <path>` run the same project actions as the toolbar at startup.

mod app;

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;

use gpui_kit::*;
use workbench_core::{CredentialStore, MemoryCredentialStore, PlatformCredentialStore};

/// Project action requested on the command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartupProject {
    Create(PathBuf),
    Open(PathBuf),
}

/// Credential store selection for smoke runs (normal launches always use the
/// native OS credential store with its default namespace).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
enum SmokeTrustStore {
    #[default]
    PlatformDefault,
    PlatformNamespace(String),
    Memory,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum LaunchAction {
    Run {
        smoke_launch: bool,
        smoke_capture: crate::app::CaptureSmoke,
        smoke_trust: crate::app::trust::TrustSmoke,
        smoke_trust_store: SmokeTrustStore,
        smoke_row: usize,
        project: Option<StartupProject>,
    },
    Help,
}

fn parse_args<I, S>(args: I) -> Result<LaunchAction, String>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let mut smoke_launch = false;
    let mut smoke_capture = crate::app::CaptureSmoke::Off;
    let mut smoke_trust_mode: Option<&'static str> = None;
    let mut smoke_export: Option<PathBuf> = None;
    let mut smoke_trust_keep_creds = false;
    let mut smoke_trust_store = SmokeTrustStore::PlatformDefault;
    let mut smoke_row = 0;
    let mut project = None;
    let mut args = args.into_iter().map(Into::into);
    while let Some(arg) = args.next() {
        let flag = arg.to_string_lossy().into_owned();
        match flag.as_str() {
            "--smoke-launch" => smoke_launch = true,
            "--smoke-capture" => {
                smoke_launch = true;
                smoke_capture = crate::app::CaptureSmoke::Exchange;
            }
            "--smoke-interrupt" => {
                smoke_launch = true;
                smoke_capture = crate::app::CaptureSmoke::Interrupt;
            }
            "--smoke-inspect" => {
                smoke_launch = true;
                smoke_capture = crate::app::CaptureSmoke::Inspect;
            }
            "--smoke-trust" => {
                smoke_launch = true;
                smoke_trust_mode = Some("full");
            }
            "--smoke-trust-reopen" => {
                smoke_launch = true;
                smoke_trust_mode = Some("reopen");
            }
            "--smoke-trust-missing" => {
                smoke_launch = true;
                smoke_trust_mode = Some("missing");
            }
            "--smoke-export" => {
                let path = PathBuf::from(args.next().ok_or_else(|| {
                    "--smoke-export requires a certificate output path".to_string()
                })?);
                smoke_export = Some(path);
            }
            "--smoke-trust-namespace" => {
                let ns = args
                    .next()
                    .map(|v| v.to_string_lossy().into_owned())
                    .filter(|s| !s.trim().is_empty())
                    .ok_or_else(|| {
                        "--smoke-trust-namespace requires a non-empty namespace".to_string()
                    })?;
                smoke_trust_store = SmokeTrustStore::PlatformNamespace(ns);
            }
            "--smoke-trust-memory" => {
                smoke_trust_store = SmokeTrustStore::Memory;
            }
            "--smoke-trust-keep-creds" => {
                smoke_trust_keep_creds = true;
            }
            "--help" | "-h" => return Ok(LaunchAction::Help),
            "--smoke-row" => {
                smoke_row = args
                    .next()
                    .and_then(|v| v.to_string_lossy().parse().ok())
                    .ok_or_else(|| "--smoke-row requires a row number".to_string())?;
            }
            "--create" | "--open" => {
                if project.is_some() {
                    return Err("pass at most one of --create or --open".to_string());
                }
                let path = PathBuf::from(
                    args.next()
                        .ok_or_else(|| format!("{flag} requires a project path"))?,
                );
                project = Some(if flag == "--create" {
                    StartupProject::Create(path)
                } else {
                    StartupProject::Open(path)
                });
            }
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    let smoke_trust = match smoke_trust_mode {
        None => crate::app::trust::TrustSmoke::Off,
        Some("full") => crate::app::trust::TrustSmoke::Full {
            export_path: smoke_export,
            cleanup: !smoke_trust_keep_creds,
        },
        Some("reopen") => crate::app::trust::TrustSmoke::ReopenReady {
            cleanup: !smoke_trust_keep_creds,
        },
        Some("missing") => crate::app::trust::TrustSmoke::ReopenMissing,
        Some(_) => unreachable!(),
    };
    Ok(LaunchAction::Run {
        smoke_launch,
        smoke_capture,
        smoke_trust,
        smoke_trust_store,
        smoke_row,
        project,
    })
}

fn usage() -> &'static str {
    "Usage: workbench-desktop [--create <path> | --open <path>] [--smoke-launch [--smoke-row <n>] [--smoke-capture | --smoke-interrupt | --smoke-inspect | --smoke-trust | --smoke-trust-reopen | --smoke-trust-missing]] [--help]\n\n\
     Options:\n  \
     --create <path>           Create a new project at <path> and open it.\n  \
     --open <path>             Open the existing project at <path>.\n  \
     --smoke-launch            Open the real window, render the first frame, log window info and quit.\n                            \
     Exits 1 if a requested --create or --open failed. With a project, pages\n                            \
     the whole history, selects a row, reads its detail and logs read counts.\n  \
     --smoke-capture           With --create or --open, start an explicit loopback HTTP/1.1 listener,\n                            \
     capture one local origin/client exchange live, verify Stop releases the port, and quit.\n  \
     --smoke-interrupt         With --create or --open, Stop the listener while a local exchange is\n                            \
     streaming; verify the row turns interrupted, the unclean drain is shown and the port\n                            \
     is released, and quit.\n  \
     --smoke-inspect           With --create and --smoke-trust-memory, create the project CA, select\n                            \
     one owned local HTTPS host in the inspection form, capture it through an explicitly\n                            \
     proxied client, pass another origin through opaquely, show an unknown_issuer\n                            \
     upstream rejection, and quit. Uses only loopback origins.\n  \
     --smoke-trust             With --create or --open, create a local project CA, export and verify\n                            \
     its public PEM, regenerate explicitly, and quit.\n  \
     --smoke-trust-reopen      With --open, verify the reopened project CA loads Ready.\n  \
     --smoke-trust-missing     With --open, verify missing OS credential reports actionable rebind.\n  \
     --smoke-export <path>     With --smoke-trust, write the regenerated public CA PEM to <path>.\n  \
     --smoke-trust-namespace <ns>  Scope smoke OS credential entries to test namespace <ns>.\n  \
     --smoke-trust-memory      Use an in-memory credential store for smoke testing.\n  \
     --smoke-trust-keep-creds  Keep the active smoke credential entry for a follow-up reopen check.\n  \
     --smoke-row <n>           History row (0 = newest) the smoke launch selects.\n  \
     -h, --help                Print this help message."
}

fn main() {
    let (smoke_launch, smoke_capture, smoke_trust, smoke_trust_store, smoke_row, project) =
        match parse_args(std::env::args_os().skip(1)) {
            Ok(LaunchAction::Run {
                smoke_launch,
                smoke_capture,
                smoke_trust,
                smoke_trust_store,
                smoke_row,
                project,
            }) => (
                smoke_launch,
                smoke_capture,
                smoke_trust,
                smoke_trust_store,
                smoke_row,
                project,
            ),
            Ok(LaunchAction::Help) => {
                println!("{}", usage());
                return;
            }
            Err(err) => {
                eprintln!("{err}\n{}", usage());
                std::process::exit(2);
            }
        };

    application().run(move |cx: &mut App| {
        gpui_kit::init(cx);
        app::bind_keys(cx);
        cx.on_window_closed(|cx, _| cx.quit()).detach();

        let bounds = Bounds::centered(None, size(px(1200.), px(800.)), cx);
        gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some(workbench_core::APP_TITLE.into()),
                    ..Default::default()
                }),
                focus: true,
                ..Default::default()
            },
            cx,
            |window, cx| {
                cx.new(|cx| match smoke_trust_store {
                    SmokeTrustStore::PlatformDefault => app::WorkbenchView::new(
                        smoke_launch,
                        smoke_capture,
                        smoke_trust,
                        smoke_row,
                        project,
                        window,
                        cx,
                    ),
                    SmokeTrustStore::PlatformNamespace(ns) => {
                        let store: Arc<dyn CredentialStore> =
                            Arc::new(PlatformCredentialStore::with_namespace(ns));
                        app::WorkbenchView::new_with_store(
                            store,
                            smoke_launch,
                            smoke_capture,
                            smoke_trust,
                            smoke_row,
                            project,
                            window,
                            cx,
                        )
                    }
                    SmokeTrustStore::Memory => {
                        let store: Arc<dyn CredentialStore> =
                            Arc::new(MemoryCredentialStore::new());
                        app::WorkbenchView::new_with_store(
                            store,
                            smoke_launch,
                            smoke_capture,
                            smoke_trust,
                            smoke_row,
                            project,
                            window,
                            cx,
                        )
                    }
                })
            },
        )
        .expect("failed to open the workbench window");
        cx.activate(true);
    });
}

#[cfg(test)]
mod tests {
    use super::{LaunchAction, SmokeTrustStore, StartupProject, parse_args};
    use crate::app::trust::TrustSmoke;
    use std::path::PathBuf;

    #[test]
    fn parse_args_defaults_to_interactive_run() {
        assert_eq!(
            parse_args(Vec::<&str>::new()),
            Ok(LaunchAction::Run {
                smoke_launch: false,
                smoke_capture: crate::app::CaptureSmoke::Off,
                smoke_trust: TrustSmoke::Off,
                smoke_trust_store: SmokeTrustStore::PlatformDefault,
                smoke_row: 0,
                project: None,
            })
        );
    }

    #[test]
    fn parse_args_accepts_smoke_launch_and_help() {
        assert_eq!(
            parse_args(["--smoke-launch"]),
            Ok(LaunchAction::Run {
                smoke_launch: true,
                smoke_capture: crate::app::CaptureSmoke::Off,
                smoke_trust: TrustSmoke::Off,
                smoke_trust_store: SmokeTrustStore::PlatformDefault,
                smoke_row: 0,
                project: None,
            })
        );
        assert_eq!(
            parse_args(["--smoke-capture"]),
            Ok(LaunchAction::Run {
                smoke_launch: true,
                smoke_capture: crate::app::CaptureSmoke::Exchange,
                smoke_trust: TrustSmoke::Off,
                smoke_trust_store: SmokeTrustStore::PlatformDefault,
                smoke_row: 0,
                project: None,
            })
        );
        assert_eq!(
            parse_args([
                "--smoke-trust",
                "--smoke-export",
                "ca.crt",
                "--smoke-trust-namespace",
                "workbench.test",
                "--smoke-trust-keep-creds",
            ]),
            Ok(LaunchAction::Run {
                smoke_launch: true,
                smoke_capture: crate::app::CaptureSmoke::Off,
                smoke_trust: TrustSmoke::Full {
                    export_path: Some(PathBuf::from("ca.crt")),
                    cleanup: false,
                },
                smoke_trust_store: SmokeTrustStore::PlatformNamespace("workbench.test".into()),
                smoke_row: 0,
                project: None,
            })
        );
        assert_eq!(parse_args(["--help"]), Ok(LaunchAction::Help));
        assert_eq!(parse_args(["-h"]), Ok(LaunchAction::Help));
    }

    #[test]
    fn parse_args_accepts_one_project_action() {
        assert_eq!(
            parse_args(["--create", "a.wbproj", "--smoke-launch"]),
            Ok(LaunchAction::Run {
                smoke_launch: true,
                smoke_capture: crate::app::CaptureSmoke::Off,
                smoke_trust: TrustSmoke::Off,
                smoke_trust_store: SmokeTrustStore::PlatformDefault,
                smoke_row: 0,
                project: Some(StartupProject::Create(PathBuf::from("a.wbproj"))),
            })
        );
        assert_eq!(
            parse_args(["--open", "b.wbproj"]),
            Ok(LaunchAction::Run {
                smoke_launch: false,
                smoke_capture: crate::app::CaptureSmoke::Off,
                smoke_trust: TrustSmoke::Off,
                smoke_trust_store: SmokeTrustStore::PlatformDefault,
                smoke_row: 0,
                project: Some(StartupProject::Open(PathBuf::from("b.wbproj"))),
            })
        );
        assert_eq!(
            parse_args(["--open", "c.wbproj", "--smoke-launch", "--smoke-row", "7"]),
            Ok(LaunchAction::Run {
                smoke_launch: true,
                smoke_capture: crate::app::CaptureSmoke::Off,
                smoke_trust: TrustSmoke::Off,
                smoke_trust_store: SmokeTrustStore::PlatformDefault,
                smoke_row: 7,
                project: Some(StartupProject::Open(PathBuf::from("c.wbproj"))),
            })
        );
        assert!(parse_args(["--smoke-row", "x"]).is_err());
        assert!(parse_args(["--open"]).is_err());
        assert!(parse_args(["--open", "a", "--create", "b"]).is_err());
    }

    #[test]
    fn parse_args_rejects_unknown_flags() {
        let err = parse_args(["--unknown"]).unwrap_err();
        assert!(err.contains("--unknown"));
    }
}
