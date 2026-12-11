### Integration with M4.1 (format v4, scope labels, notes, saved filters, message search)

Head `__HEAD__`, a normal merge of `main@618cc610b62b80f43875076ca959a6a01363fc82` (all of M4.1) on top of `087566b`, which merged `main@8bca0b3`.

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

### Evidence at `__HEAD__`

Windows x64, checkout-local `CARGO_TARGET_DIR` and `CARGO_BUILD_BUILD_DIR`, shared sccache.

- `cargo metadata --locked`, `cargo fmt --all --check`, `git diff --check` and `cargo check --workspace --all-targets --locked`: clean.
- `cargo test --workspace --locked --no-fail-fast`: __WS__
- `cargo test -p workbench-core --locked`: default features __CORE_DEFAULT__; `--features test-faults` __CORE_FAULTS__.
- `cargo clippy --workspace --all-targets --locked -- -D warnings`: clean.
- **Desktop browse smoke, run like CI:** __SMOKE__

Remaining limits: no CI smoke step drives Back up/Restore in the native window; `app::tests::desktop_backup_and_restore_preserve_capture_and_reopen_evidence` covers them headlessly. Native macOS and Linux runs are left to hosted CI. The earlier timing and hard-termination stage findings below are unchanged.

