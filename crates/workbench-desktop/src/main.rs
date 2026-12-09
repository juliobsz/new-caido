//! Native GPUI desktop executable for the HTTP inspection workbench.
//!
//! Launches the desktop window through its normal bootstrap path. Pass
//! `--smoke-launch` to open the real window, wait for the first painted frame,
//! print runtime diagnostics to stderr and exit cleanly.

mod app;

use gpui_kit::*;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum LaunchAction {
    Run { smoke_launch: bool },
    Help,
}

fn parse_args<I, S>(args: I) -> Result<LaunchAction, String>
where
    I: IntoIterator<Item = S>,
    S: AsRef<str>,
{
    let mut smoke_launch = false;
    for arg in args {
        match arg.as_ref() {
            "--smoke-launch" => smoke_launch = true,
            "--help" | "-h" => return Ok(LaunchAction::Help),
            other => return Err(format!("unknown argument: {other}")),
        }
    }
    Ok(LaunchAction::Run { smoke_launch })
}

fn usage() -> &'static str {
    "Usage: workbench-desktop [--smoke-launch] [--help]\n\n\
     Options:\n  \
     --smoke-launch  Open the real window, render the first frame, log window info and quit.\n  \
     -h, --help      Print this help message."
}

fn main() {
    let smoke_launch = match parse_args(std::env::args().skip(1)) {
        Ok(LaunchAction::Run { smoke_launch }) => smoke_launch,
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
            |window, cx| cx.new(|cx| app::WorkbenchView::new(smoke_launch, window, cx)),
        )
        .expect("failed to open the workbench window");
        cx.activate(true);
    });
}

#[cfg(test)]
mod tests {
    use super::{LaunchAction, parse_args};

    #[test]
    fn parse_args_defaults_to_interactive_run() {
        assert_eq!(
            parse_args(Vec::<&str>::new()),
            Ok(LaunchAction::Run {
                smoke_launch: false
            })
        );
    }

    #[test]
    fn parse_args_accepts_smoke_launch_and_help() {
        assert_eq!(
            parse_args(["--smoke-launch"]),
            Ok(LaunchAction::Run { smoke_launch: true })
        );
        assert_eq!(parse_args(["--help"]), Ok(LaunchAction::Help));
        assert_eq!(parse_args(["-h"]), Ok(LaunchAction::Help));
    }

    #[test]
    fn parse_args_rejects_unknown_flags() {
        let err = parse_args(["--unknown"]).unwrap_err();
        assert!(err.contains("--unknown"));
    }
}
