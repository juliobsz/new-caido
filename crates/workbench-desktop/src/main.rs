//! Native GPUI desktop executable for the HTTP inspection workbench.
//!
//! Launches the desktop window through its normal bootstrap path. Pass
//! `--smoke-launch` to open the real window, wait for the first painted frame,
//! print runtime diagnostics to stderr and exit cleanly. `--create <path>` and
//! `--open <path>` run the same project actions as the toolbar at startup.

mod app;

use std::ffi::OsString;
use std::path::PathBuf;

use gpui_kit::*;

/// Project action requested on the command line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum StartupProject {
    Create(PathBuf),
    Open(PathBuf),
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum LaunchAction {
    Run {
        smoke_launch: bool,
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
    let mut project = None;
    let mut args = args.into_iter().map(Into::into);
    while let Some(arg) = args.next() {
        let flag = arg.to_string_lossy().into_owned();
        match flag.as_str() {
            "--smoke-launch" => smoke_launch = true,
            "--help" | "-h" => return Ok(LaunchAction::Help),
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
    Ok(LaunchAction::Run {
        smoke_launch,
        project,
    })
}

fn usage() -> &'static str {
    "Usage: workbench-desktop [--create <path> | --open <path>] [--smoke-launch] [--help]\n\n\
     Options:\n  \
     --create <path>  Create a new project at <path> and open it.\n  \
     --open <path>    Open the existing project at <path>.\n  \
     --smoke-launch   Open the real window, render the first frame, log window info and quit.\n                   \
     Exits 1 if a requested --create or --open failed.\n  \
     -h, --help       Print this help message."
}

fn main() {
    let (smoke_launch, project) = match parse_args(std::env::args_os().skip(1)) {
        Ok(LaunchAction::Run {
            smoke_launch,
            project,
        }) => (smoke_launch, project),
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
            |window, cx| cx.new(|cx| app::WorkbenchView::new(smoke_launch, project, window, cx)),
        )
        .expect("failed to open the workbench window");
        cx.activate(true);
    });
}

#[cfg(test)]
mod tests {
    use super::{LaunchAction, StartupProject, parse_args};
    use std::path::PathBuf;

    #[test]
    fn parse_args_defaults_to_interactive_run() {
        assert_eq!(
            parse_args(Vec::<&str>::new()),
            Ok(LaunchAction::Run {
                smoke_launch: false,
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
                project: Some(StartupProject::Create(PathBuf::from("a.wbproj"))),
            })
        );
        assert_eq!(
            parse_args(["--open", "b.wbproj"]),
            Ok(LaunchAction::Run {
                smoke_launch: false,
                project: Some(StartupProject::Open(PathBuf::from("b.wbproj"))),
            })
        );
        assert!(parse_args(["--open"]).is_err());
        assert!(parse_args(["--open", "a", "--create", "b"]).is_err());
    }

    #[test]
    fn parse_args_rejects_unknown_flags() {
        let err = parse_args(["--unknown"]).unwrap_err();
        assert!(err.contains("--unknown"));
    }
}
