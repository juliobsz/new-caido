//! M0.1 desktop trial: one GPUI window over a synthetic, offline history.
//!
//! Usage:
//!   workbench-desktop-trial [--rows N] [--seed HEX] [--fixture-dir DIR]
//!                           [--qualify SECONDS --out DIR]
//!
//! Without `--qualify` the window stays open for manual keyboard, clipboard
//! and screen reader checks. With it, the same window runs the automated
//! qualification scenario and exits after writing `qualification.json`.

mod app;
mod bytes;
mod fixture;
mod history;
mod metrics;
mod qualify;
mod store;

use gpui_kit::*;
use std::path::PathBuf;
use std::time::{Duration, Instant};

struct Args {
    rows: u64,
    seed: u64,
    fixture_dir: PathBuf,
    qualify: Option<Duration>,
    out: PathBuf,
}

fn parse_args() -> Result<Args, String> {
    let mut a = Args {
        rows: fixture::INITIAL_ROWS,
        seed: fixture::DEFAULT_SEED,
        fixture_dir: std::env::temp_dir().join("workbench-m01-fixture"),
        qualify: None,
        out: PathBuf::from("m01-evidence"),
    };
    let mut it = std::env::args().skip(1);
    while let Some(flag) = it.next() {
        let mut val = || it.next().ok_or(format!("{flag} needs a value"));
        match flag.as_str() {
            "--rows" => a.rows = val()?.parse().map_err(|e| format!("--rows: {e}"))?,
            "--seed" => {
                let v = val()?;
                a.seed = u64::from_str_radix(v.trim_start_matches("0x"), 16)
                    .map_err(|e| format!("--seed: {e}"))?
            }
            "--fixture-dir" => a.fixture_dir = val()?.into(),
            "--qualify" => {
                a.qualify = Some(Duration::from_secs(
                    val()?.parse().map_err(|e| format!("--qualify: {e}"))?,
                ))
            }
            "--out" => a.out = val()?.into(),
            other => return Err(format!("unknown argument {other}")),
        }
    }
    Ok(a)
}

fn main() {
    let process_start = Instant::now();
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            std::process::exit(2);
        }
    };

    // Fixture preparation happens before the window opens, outside every
    // measured interaction interval. It is reported separately.
    let (store, report) = match store::BodyStore::prepare(&args.fixture_dir, args.seed) {
        Ok(r) => r,
        Err(e) => {
            eprintln!(
                "cannot prepare fixture in {}: {e}",
                args.fixture_dir.display()
            );
            std::process::exit(1);
        }
    };
    let index_start = Instant::now();
    let history = history::History::new(args.seed, args.rows);
    let fixture_note = format!(
        "{} bodies in {:.1} ms at {}; indexed {} rows in {:.1} ms",
        if report.generated {
            "generated"
        } else {
            "reused"
        },
        report.elapsed.as_secs_f64() * 1000.0,
        report.dir.display(),
        args.rows,
        index_start.elapsed().as_secs_f64() * 1000.0
    );
    eprintln!("fixture: {fixture_note}");

    let qualifier = args.qualify.map(|d| {
        let notes = vec![
            ("os".into(), std::env::consts::OS.into()),
            ("arch".into(), std::env::consts::ARCH.into()),
            (
                "logical_cpus".into(),
                std::thread::available_parallelism().map_or("?".into(), |n| n.to_string()),
            ),
            (
                "build_profile".into(),
                if cfg!(debug_assertions) {
                    "debug"
                } else {
                    "release"
                }
                .into(),
            ),
            (
                "revision".into(),
                std::env::var("M01_REVISION").unwrap_or_else(|_| "unset".into()),
            ),
            (
                "machine".into(),
                std::env::var("M01_MACHINE").unwrap_or_else(|_| "unset".into()),
            ),
            (
                "fixture_version".into(),
                fixture::FIXTURE_VERSION.to_string(),
            ),
            ("seed".into(), format!("{:#x}", args.seed)),
            ("initial_rows".into(), args.rows.to_string()),
            ("append_rate_per_s".into(), "100".into()),
        ];
        qualify::Qualifier::new(d, args.out.clone(), notes)
    });

    application().run(move |cx: &mut App| {
        gpui_kit::init(cx);
        app::bind_keys(cx);
        cx.on_window_closed(|cx, _| cx.quit()).detach();
        let bounds = Bounds::centered(None, size(px(1400.), px(900.)), cx);
        let startup = app::StartupInfo {
            process_start,
            fixture_note,
        };
        let mut store = Some(store);
        let mut history = Some(history);
        let mut qualifier = qualifier;
        gpui_kit::open_window(
            WindowOptions {
                window_bounds: Some(WindowBounds::Windowed(bounds)),
                titlebar: Some(TitlebarOptions {
                    title: Some("HTTP inspection workbench — M0.1 trial".into()),
                    ..Default::default()
                }),
                focus: true,
                ..Default::default()
            },
            cx,
            |window, cx| {
                cx.new(|cx| {
                    app::Workbench::new(
                        history.take().unwrap(),
                        store.take().unwrap(),
                        startup,
                        qualifier.take(),
                        window,
                        cx,
                    )
                })
            },
        )
        .expect("failed to open the workbench window");
        cx.activate(true);
    });
}
