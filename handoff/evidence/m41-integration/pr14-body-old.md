feat(m4.2): back up live captures and restore to a fresh project
A live capture may have committed bytes only in its WAL. Back up now takes a pinned SQLite read snapshot while the writer continues. Back up and Restore verify the private staged database, its schema, foreign keys, and contiguous body ranges before an atomic no-overwrite rename. Restore leaves the backup intact and publishes a fresh project. First open runs normal recovery on that copy.

The native window provides Back up… (Ctrl+Shift+B) and Restore… (Ctrl+Shift+R), progress and retry feedback. The active capture stays open through both actions. The headless entry points are `WorkbenchCore::open_reader()?.backup_to(destination)` and `workbench_core::restore_backup(source, destination)`. Migration backups share the staging and publication code. The file format is unchanged.

At `71b32e3f87920f1f57578e7f3300bc32853ccd58`, Windows passed `cargo fmt --all -- --check`, all 125 locked workspace tests, workspace Clippy across all targets with warnings denied, and the locked workspace build. The native `--smoke-launch` painted its first frame and exited successfully. Both artifacts and intermediates were isolated under this worktree’s `target`. Tests cover post-snapshot commits, first-open interruption and binary prefixes, malformed inputs, sidecar and publisher collisions, private permissions, and native actions with an active listener.

### Range validation and full backup timings

The previous query sought the preceding row in the `WITHOUT ROWID` chunk table for every chunk. Its primary-key seeks revisited large records. The current verifier walks the body and chunk primary keys once in order, compares scalar bounds, and asks SQLite for the length of each BLOB. Both plans are plain scans. The SQLite bytecode sets the length-only flag when reading the data column. Snapshot-operation tests exercise gaps, overlaps, malformed bounds and lengths, uncovered committed tails, empty bodies, and valid active prefixes.

Windows x64, Rust debug build, bundled SQLite 3.54.1. The inputs were identical private copies of two retained schema-v3 captures with 4 KiB chunks. Range-check medians below use 36 runs per method with rotating execution order. Whole-operation medians use eight `ProjectReader::backup_to` calls per head and file, in old/new/new/old process order.

| Retained file | Chunks | Correlated range check | Window with all predicates | Two forward scans | Full backup, 2011450 | Full backup, 71b32e3 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| p1-0 (9.48 MB) | 2,000 | 134.07 ms | 34.35 ms | 1.82 ms | 746.46 ms | 224.53 ms |
| p1-5 (14.49 MB) | 3,273 | 238.76 ms | 49.08 ms | 2.77 ms | 312.97 ms | 199.98 ms |

Whole-copy timings varied under shared machine load. The earlier interleaved 16f364c/2011450 comparison did not establish an overall regression. Independently, a **Python equivalent** of the new loop on SQLite 3.53.4 measured 3.6 and 3.2 ms, respectively (best of three).

### Qualification and recovery

At `71b32e3`, the independent fixture passed 50/50 checks and its Python oracle accepted eight artifacts (fixture commit `f1399e4`). Six live backups took 95–202 ms; each captured an acknowledged commit boundary, with 20–57 writer commits during each backup. Restore took 63 ms and first open recovered the exact prefix. Fourteen collision cases preserved the existing files, racing publication kept the winner's bytes, and every forced-kill retry succeeded.

Hard termination left owner-only plaintext stages in 8/10 trials on 2011450 and 10/10 on 71b32e3. All published destinations were complete. A stage has no durable ownership or liveness marker that establishes safe automatic deletion. The README describes how to identify a known interrupted copy after closing workbench instances, remove just that folder, and leave uncertain entries in place.

Keep draft until integration with M4.1. The PR owner commissions the independent Opus review after sequencing. Selected-traffic export is tracked separately under #1.

Created with GPT-6.2 Astra and GPT-6.2 Sol in T3 Code.
