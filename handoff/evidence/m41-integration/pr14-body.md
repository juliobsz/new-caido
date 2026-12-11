A live capture may have committed bytes only in its WAL. Back up now takes a pinned SQLite read snapshot while the writer continues. Back up and Restore verify the private staged database, its schema, foreign keys, and contiguous body ranges before an atomic no-overwrite rename. Restore leaves the backup intact and publishes a fresh project. First open runs normal recovery on that copy.

The native window provides Back up… (Ctrl+Shift+B) and Restore… (Ctrl+Shift+R), progress and retry feedback. The active capture stays open through both actions. The headless entry points are `WorkbenchCore::open_reader()?.backup_to(destination)` and `workbench_core::restore_backup(source, destination)`. Migration backups share the staging and publication code. The file format is unchanged.

At `71b32e3f87920f1f57578e7f3300bc32853ccd58`, Windows passed `cargo fmt --all -- --check`, all 125 locked workspace tests, workspace Clippy across all targets with warnings denied, and the locked workspace build. The native `--smoke-launch` painted its first frame and exited successfully. Both artifacts and intermediates were isolated under this worktree’s `target`. Tests cover post-snapshot commits, first-open interruption and binary prefixes, malformed inputs, sidecar and publisher collisions, private permissions, and native actions with an active listener.

### Integration with M4.1 (format v4, scope labels, notes, saved filters, message search)

Head `1a31a1c935a308f4d08a32e821bd1e7f473ecbfc`, a normal merge of `main@618cc610b62b80f43875076ca959a6a01363fc82` (all of M4.1) on top of `087566b`, which merged `main@8bca0b3`.

- **Schema:** the shared `validate_schema` hook also checks the v4 annotations table, for opening, backups and restores alike. Snapshot column validation compares against `SCHEMA_V1` through the shipped `SCHEMA_V4_EXTENSIONS`, through a reference list sized by `PROJECT_FORMAT_VERSION`, so a future format bump must supply its reference. The optional `saved_history_filters` and `scope_rules` tables and the host index are copied with the snapshot. Like every other table, they are not part of the column reference.
- **Refusal:** `v4_backup_and_restore_refuse_missing_or_malformed_annotation_tables` covers a missing annotations table, a renamed `note` column and a missing key. Each is refused with `NotAProject` for both backup and restore, nothing is published, and the restore input is unchanged. With the column reference limited to v3, the renamed-note backup was published, which shows the check is what refuses it.
- **Notes, saved filters and binary evidence:** `live_backup_restores_only_committed_ranges_and_recovers_on_first_open` starts from #17's shipped `c63b915-saved-filter-v3.wbproj`. At the snapshot boundary it checks the committed binary range, a note and color, the v3 binary bytes `00 ff 41 80 00 5a` and the saved filter. Later commits, a cleared note and a removed filter stay on the source only. First open of the restored copy recovers the interrupted exchange; the second open needs no recovery.
- **Scope rules:** these tests use #22's shipped `6a29587-scope-rules-v3.wbproj` and `scope_v4_upgrade.rs` helpers, with no duplicate fixture.
  - `v3_scope_rules_survive_live_backup_restore_and_reopen_with_notes_and_saved_filters`:
    - A rule is added and removed before a live backup.
    - After a restore to a fresh path and two reopens, the four original rules keep their IDs, kinds, patterns and creation times. Scope labels are unchanged for full and `host = app.example.test` filtered history, and are read from summaries only. Notes and colors, the saved filter, the captured binary request and response bodies and every evidence row are also unchanged.
    - The restored copy never reissues the rule ID removed before the backup: the deleted-ID high-water mark travels with the snapshot.
    - A late rule, a cleared note and a removed filter written after the backup stay on the original.
    - Restoring onto the existing destination, or onto the original, is refused, and the backup, destination and original bytes are unchanged.
  - `v3_project_without_scope_table_carries_new_rules_through_snapshots` covers a pre-scope v3 project that gains the table during the upgrade and carries a new rule through backup and restore.
  - The shipped `scope_ids_are_non_reusable` helper now probes a copy, as in local qualification `9f3cad4`. A read-only open of a WAL project leaves `-wal`/`-shm` beside a standalone backup, which restore correctly refuses.
- **Desktop:** on current main the Back up… and Restore… entry points sit alongside the scope panel, saved filters, annotations and message search. The backup busy guard still runs before the saved-filter project capture.
- **Lineage:** `snapshot.rs`, `storage.rs`, the project `scope.rs` and `saved_filters.rs`, and the desktop `backup.rs` are byte-identical to the local qualification line `qual/m41-scope-v4-local` (`9f3cad4`). Against `main@618cc61` the diff is limited to #14's own files.

### Evidence at `1a31a1c935a308f4d08a32e821bd1e7f473ecbfc`

Windows x64, checkout-local `CARGO_TARGET_DIR` and `CARGO_BUILD_BUILD_DIR`, shared sccache.

- `cargo metadata --locked`, `cargo fmt --all --check`, `git diff --check` and `cargo check --workspace --all-targets --locked`: clean.
- `cargo test --workspace --locked --no-fail-fast`: all pass. Core lib 80, client_cancellation 8, exchange_annotations 7, exchange_storage 13, http1_capture 4, opaque_tunnel 4, project_lifecycle 38, project_scope 8, scope_v4_upgrade 4, selected_host_inspection 7, trust_management 9, upstream_tls_matrix 5, desktop 50 (including `desktop_backup_and_restore_preserve_capture_and_reopen_evidence`).
- `cargo test -p workbench-core --locked`: default features all pass; `--features test-faults` all pass (adds the fault-injected annotation and trust tests).
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: clean.
- **Desktop browse smoke, run like CI:** a generated 1200-row project with `--smoke-launch --open --smoke-row 0` and `1090`. Both exit 0 and open as format v4, with `pages=6 rows=1200`, paging with `body_range_reads=0 body_chunk_rows=0`, the selected-row line and `paging read 0 body chunks`, and no hex preview.

Remaining limits: no CI smoke step drives Back up/Restore in the native window; `app::tests::desktop_backup_and_restore_preserve_capture_and_reopen_evidence` covers them headlessly. Native macOS and Linux runs are left to hosted CI. The earlier timing and hard-termination stage findings below are unchanged.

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

Integrated with all of M4.1 and ready for the registered independent review. Selected-traffic export is tracked separately under #1.

Created with GPT-6.2 Astra and GPT-6.2 Sol in T3 Code. M4.1 integration by Claude Opus 5.5.
