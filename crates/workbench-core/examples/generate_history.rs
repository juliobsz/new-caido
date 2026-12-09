//! Generates a stored project from the deterministic release fixture, for
//! opening in the desktop app.
//!
//! ```text
//! cargo run -p workbench-core --example generate_history -- <new.wbproj> \
//!     [--rows N] [--seed S] [--large-bodies] [--leave-last-active] \
//!     [--corrupt-row R]
//! ```
//!
//! Rows are stored through the core write path (`fixture::store_history`):
//! complete exchanges, missing responses, truncated bodies, binary and text
//! bodies and, with `--leave-last-active`, an exchange left streaming that the
//! next open recovers as interrupted. `--large-bodies` stores the 16 MiB
//! binary and 4 MiB single-line text bodies when `--rows` reaches their rows.
//! `--corrupt-row R` then damages history row `R` (0 = newest) so reading its
//! summary fails, for checking that a failed history page fails the browse
//! smoke.

use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::Instant;

use workbench_core::Project;
use workbench_core::fixture::{self, DEFAULT_SEED, StoreOptions};

fn parse() -> Result<(PathBuf, StoreOptions, Option<u64>), String> {
    let mut args = std::env::args_os().skip(1);
    let mut path = None;
    let mut corrupt_row = None;
    let mut options = StoreOptions {
        seed: DEFAULT_SEED,
        rows: 10_000,
        large_bodies: false,
        leave_last_active: false,
    };
    while let Some(arg) = args.next() {
        match arg.to_string_lossy().as_ref() {
            "--rows" => {
                options.rows = args
                    .next()
                    .and_then(|v| v.to_string_lossy().parse().ok())
                    .ok_or("--rows needs a number")?;
            }
            "--seed" => {
                let v = args.next().ok_or("--seed needs a value")?;
                let v = v.to_string_lossy();
                options.seed = match v.strip_prefix("0x") {
                    Some(hex) => u64::from_str_radix(hex, 16),
                    None => v.parse(),
                }
                .map_err(|_| "--seed needs a decimal or 0x-prefixed number")?;
            }
            "--corrupt-row" => {
                corrupt_row = Some(
                    args.next()
                        .and_then(|v| v.to_string_lossy().parse().ok())
                        .ok_or("--corrupt-row needs a row number")?,
                );
            }
            "--large-bodies" => options.large_bodies = true,
            "--leave-last-active" => options.leave_last_active = true,
            other if other.starts_with("--") => return Err(format!("unknown flag {other}")),
            _ if path.is_none() => path = Some(PathBuf::from(arg)),
            other => return Err(format!("unexpected argument {other}")),
        }
    }
    Ok((path.ok_or("missing project path")?, options, corrupt_row))
}

/// Stores a state outside the schema's set on history row `row` (0 = newest)
/// of the closed project, bypassing the CHECK constraint, so reading that
/// row's summary fails.
fn corrupt_row(path: &Path, row: u64) -> Result<(), String> {
    let conn = rusqlite::Connection::open(path).map_err(|e| e.to_string())?;
    conn.pragma_update(None, "ignore_check_constraints", true)
        .map_err(|e| e.to_string())?;
    let changed = conn
        .execute(
            "UPDATE exchanges SET state = 'corrupt' WHERE seq =
                 (SELECT seq FROM exchanges ORDER BY seq DESC LIMIT 1 OFFSET ?1)",
            [i64::try_from(row).map_err(|e| e.to_string())?],
        )
        .map_err(|e| e.to_string())?;
    if changed != 1 {
        return Err(format!("no history row {row}"));
    }
    conn.close().map_err(|(_, e)| e.to_string())
}

fn main() -> ExitCode {
    let (path, options, corrupt) = match parse() {
        Ok(parsed) => parsed,
        Err(err) => {
            eprintln!(
                "{err}\nusage: generate_history <new.wbproj> [--rows N] [--seed S] [--large-bodies] [--leave-last-active] [--corrupt-row R]"
            );
            return ExitCode::from(2);
        }
    };
    let start = Instant::now();
    let result = Project::create(&path).and_then(|mut project| {
        let report = fixture::store_history(&mut project, &options)?;
        let id = project.info().id.clone();
        project.close()?;
        Ok((id, report))
    });
    let result = match (result, corrupt) {
        (Ok(done), Some(row)) => match corrupt_row(&path, row) {
            Ok(()) => {
                println!("corrupted history row={row}");
                Ok(done)
            }
            Err(err) => {
                eprintln!("could not corrupt row {row} of {}: {err}", path.display());
                return ExitCode::FAILURE;
            }
        },
        (result, _) => result,
    };
    match result {
        Ok((id, report)) => {
            println!(
                "generated project={} id={id} rows={} body_bytes={} seed={:#x} large_bodies={} leave_last_active={} elapsed_ms={}",
                path.display(),
                report.exchanges,
                report.body_bytes,
                options.seed,
                options.large_bodies,
                options.leave_last_active,
                start.elapsed().as_millis()
            );
            ExitCode::SUCCESS
        }
        Err(err) => {
            eprintln!("could not generate {}: {err}", path.display());
            ExitCode::FAILURE
        }
    }
}
