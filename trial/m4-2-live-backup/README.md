# M4.2 preflight: live backup and restore

Task `m42-backup-a8b67ed-opus-01`, base `main@a8b67ed`. This is a reusable qualification fixture for the M4.2 "Back up and export" slice. It contains trial code only: it adds no product implementation, and the product workspace and CI do not build it.

- `src/main.rs` is the Rust harness. It drives the real `workbench_core::Project` writer: schema v3, WAL, 4096-byte chunk limit, append-and-commit in one transaction. An owned synthetic project gets about 8.5 MiB of committed captures, an ephemeral CA record and a response body that a writer thread keeps streaming. The harness snapshots, validates, publishes and restores that project while the writer commits.
- `oracle.py` is an independent stdlib verifier. It uses Python's own SQLite (3.53.4), not the Rust-bundled build (3.54.1). It opens every artifact `immutable=1`, re-derives each body byte from seeds, and checks chunk contiguity, `committed_len`, completeness, terminal reason, `integrity_check`, `foreign_key_check`, `application_id`, `user_version`, project ID, sequence monotonicity, the chunk-immutability trigger and the `project_ca` column set and fingerprint.
- `evidence/windows-run.{json,log}` holds the results of the run described below.

## Run

```sh
cd trial/m4-2-live-backup
cargo build --release
./target/release/m42-live-backup --json evidence/<platform>-run.json [--keep] [--python python3]
```

Exit code 0 means every check passed, including the oracle. The harness works in `$TMP/m42-live-backup-<pid>` and deletes it unless you pass `--keep`. It never touches the OS credential store. The `Cargo.lock` is a copy from `main@a8b67ed`. Body stream: block *k* = `SHA-256("m42-body\0" ‖ seed u64le ‖ k u64le)`. The target seed is 42 and the filler seeds are 1000–1159.

## Reference algorithm in the fixture

1. Preflight: refuse if the destination or any of `-wal`, `-shm`, `-journal` or `.lock` exists, or if the parent folder is missing.
2. Create `.<name>.m42-tmp.<pid>.<n>` with `create_new` next to the destination.
3. Open a read-only source connection, like `open_reader`, and set the destination to `journal_mode=MEMORY`.
4. Run `Backup::step(-1)`: one read transaction, so the copy is one consistent commit boundary.
5. Close, then `sync_all`.
6. Validate the temp file through an `immutable=1` connection: full `integrity_check`, `foreign_key_check`, application ID, `user_version=3`, the required tables and the source project ID.
7. Re-check the sidecars, then publish with a no-clobber `hard_link(tmp, dest)` and remove the temp file. On any failure, remove the temp file and its sidecars.

A restore runs the same steps with the published backup as an immutable source, followed by `Project::open(dest)`, which runs the product's crash recovery.

## Results (Windows 11 Pro 10.0.26200, x86_64, rustc 1.100.1, rusqlite 0.43 / SQLite 3.54.1, Python 3.13.15 / SQLite 3.53.4)

37/37 checks pass and the oracle accepts all 3 artifacts. The writer made 3,698 commits, ending at a 41,640,068-byte body.

| # | Scenario | Observed |
|---|---|---|
| S1 | `step(-1)` backup during writer commits | Done in 1 step, about 114 ms for 2,315 pages, with no Busy result. The snapshot body is `in_progress` with `committed_len` = 270,391, exactly one of the writer's acknowledged commit boundaries and not older than the last ack before the backup started. The writer kept committing. Header bytes 18/19 = 2/2 (WAL). |
| S1b | `VACUUM INTO` comparison | **Refused on a read-only reader** ("attempt to write a readonly database"). Works from a read-write connection (about 147 ms). It writes the destination directly with no temp file or no-clobber publish, so the fixture does not recommend it. |
| S2 | Stepwise `step(64)` with 5 ms sleeps during writer commits | **Never finishes:** 2,675 steps and 1,449 restarts in 15 s. Each writer commit from another connection restarts the copy. The fixture publishes nothing and removes the temp file. |
| S3 | Backup child process killed after 5 one-page steps | The destination is absent and `Project::open(dest)` returns `NotFound`. A **stale 0-byte temp file** `.killed.wbproj.m42-tmp.<pid>.0` remains. A copy of it is refused ("file is empty"). The writer was unaffected. A retry to the same destination succeeds (about 261 ms, 12,407 pages). The harness then deletes the stale temp file by pattern. |
| S4 | In-process abandon after 3 steps | No destination and no temp file are left. A retry succeeds. |
| S5a/b | Destination is an existing project or a foreign file | Refused, and every file hash is unchanged. The existing project still opens with its 1 exchange. |
| S5c | Stale foreign `-wal` at the destination | Refused before the temp file is created, and the `-wal` is untouched. S5c2 shows the hazard of not checking: a naive copy beside a foreign `-wal` makes `Project::open` refuse with "database file is truncated". The `-wal` from a smaller database is applied to this one. |
| S5d | Destination created between validation and publish | The no-clobber link refuses, the racer's bytes are preserved and the temp file is removed. |
| S5e/f/g | Restore onto the live source path; missing folder; retry to a fresh name | Refused; refused; succeeds. |
| S6 | Restore to a fresh path, then `Project::open` | The `RecoveryReport` marks 1 connection, 1 exchange, 1 revision and 1 body interrupted. The body keeps the exact committed prefix: `interrupted`, `writer_interrupted_on_reopen`, and a read beyond it returns empty. The request stays `Complete` and the sibling stays `Complete`. A fresh exchange records at seq 163. The published backup is unchanged by the restore, and a second restore onto the same destination is refused. |
| S6 | Identity and credentials after restore | The restored project keeps the **same project ID** and the same `credential_ref` and fingerprint as the source. `evaluate_trust_status` against an empty store returns `MissingPrivateKey` ("CA: rebind needed"). |
| S7 | Private-key boundary | All 23 files in the work tree (source DB and sidecars, backups, temp files, restored copies) were scanned for the ephemeral PKCS#8 DER, the raw P-256 scalar and `PRIVATE KEY`, with 0 hits. |
| — | Source preserved | After the writer finishes and closes, the source reopens with an empty `RecoveryReport`, and the target body is `Complete` with the full 41,640,068 bytes matching the seed stream. |

## Findings for the M4.2 builder

1. Use a single-step online backup (`step(-1)`) or one held read transaction. With a concurrent writer, an incremental step loop restarts on every commit and can livelock. If the product needs progress or cancellation, copy in one step on a worker thread and cancel by discarding the temp file.
2. Validate and publish through a temp file and a no-clobber link or rename, never by writing to the destination directly. Refuse leftover `-wal`, `-shm`, `-journal` or `.lock` sidecars at the destination, as `Project::create` does.
3. A killed backup leaves a stale, unpublished temp file. Decide on a cleanup policy, for example removing `.<name>.*-tmp.*` on the next attempt, and never treat the temp file as a project.
4. The fixture's temp file inherits the folder ACL (`temp_user_private=false`). The product must create it user-private (`storage::create_private_file`).
5. A restored project duplicates the source project ID and `credential_ref`. Decide whether restore assigns a new ID. The CA key is not in the backup, so a restore on another machine needs a rebind (`MissingPrivateKey`). Keep the "backups preserve capture contents (plaintext secrets)" warning. The fixture stores a synthetic `Authorization` header in the backup.

## Product API mode: draft #14 @ `16f364c`

`--features product-api` adds `src/product.rs`. It runs the same writer, seed stream and oracle against `ProjectReader::backup_to(&Path)` and `workbench_core::restore_backup(source, dest)`. Build it only in a checkout that contains those functions:

```sh
git worktree add --detach ../m42-pr14-test 16f364c63ca369e1626eb6d3544d9297218847b1
cp -r trial/m4-2-live-backup ../m42-pr14-test/trial/   # fixture not on that branch
cd ../m42-pr14-test/trial/m4-2-live-backup
cargo build --release --features product-api
./target/release/m42-live-backup product --json evidence/<platform>-product-pr14-<sha>.json
```

Check names are tagged `[api]` when the observation comes from the public product API only, and `[fault]` when it involves fixture-only fault injection (a killed child process or a racing file creator). The kill scenarios run the writer and `backup_to` in a child process, because only the writer-lock holder can open a `ProjectReader`. Evidence: `evidence/windows-product-pr14-16f364c.{json,log}`. 50/50 checks pass, and the oracle accepts all 8 artifacts (6 backups, 1 restore, the final source).

| # | Source | Observed on #14 |
|---|---|---|
| P1 | api | Six `backup_to` calls during writer commits each took 76–135 ms for 9.5–17 MB. Every snapshot is `in_progress` at exactly one acknowledged commit boundary, at or after the floor. 18–41 writer commits landed during each backup, and the longest writer gap was ≤ 11 ms, so the pinned read transaction neither restarts nor blocks the writer. The published files are user-private, and no stage directory is left. |
| P3 | api | `backup_to` and `restore_backup` both refuse every case: an existing project, a foreign file, a stale `-wal` only or a stale `.lock` only (all `AlreadyExists`), the live source path (`AlreadyExists`), a sidecar-like name (`InvalidArgument`) and a missing folder (`NotFound`). The destination folder listing and file hashes are unchanged, and the existing project still opens. |
| P4 | api | `restore_backup` from the live project path, or from a backup with a `-shm` beside it, is refused with `InvalidArgument` ("requires a standalone backup file"). |
| P2 | api | `restore_backup` to a fresh path takes about 76 ms. The backup file is byte-identical afterwards, with no sidecar or lock created, and the restored file is user-private. On first `Project::open`, recovery marks 1/1/1/1 records interrupted, and the exact prefix of 270,390 bytes is kept (oracle-verified). A fresh exchange gets seq 163. Restoring again onto the same path is refused with `AlreadyExists`. The restore keeps the same project ID and `credential_ref`, and an empty store reports `MissingPrivateKey`. |
| P5 | fault | A file created at the destination +5, +30 or +80 ms into a `backup_to` call (about 180–210 ms long) is refused with `AlreadyExists` by the no-replace publish. The racer's bytes are preserved and no stage directory is left. |
| P6 | fault | The app process (writer plus `backup_to` loop) was killed 0, 15, 40, 90 and 160 ms into backup #1. Every published `bN.wbproj` is complete and valid, and an unfinished backup never appears under its name. After restart, the source recovers and a retry to the interrupted name succeeds; when backup #1 had already finished, the retry is correctly `AlreadyExists`. **A stale `.wb-snapshot-<pid>-<n>.tmp/` remains in 4 of 5 kills**, holding `snapshot` and sometimes `snapshot-wal` and `snapshot-shm`. |
| P7 | fault | `restore_backup` of a 17 MB backup was killed 0–20 ms in. Only complete restores are published, the source backup is unchanged, and retries to a fresh name and to the interrupted name succeed. **The stale stage directory keeps a partial plaintext copy** (287 KB – 9 MB) in 4 of 5 kills. |
| P8 | api | 85 files scanned, including stage leftovers: no private-key material found. |

### Current head `2011450`

Built in a separate detached checkout (`m42-pr14-2011450`) with worktree-local `CARGO_TARGET_DIR`, `CARGO_BUILD_BUILD_DIR` = `trial/m4-2-live-backup/target-iso{,/build-dir}`. Evidence: `evidence/windows-product-pr14-2011450.{json,log}`. All 50 checks pass, and the oracle accepts every artifact. The `16f364c` evidence above was re-run with the same isolated build and the fixed P6 check, and also passes 50/50. Its first run used the shared build directory, which main ruled inconclusive.

The behaviour matches `16f364c` in every scenario. Kills still leave `.wb-snapshot-*.tmp/` in 4 of 5 trials for P6 and 4 of 5 for P7, so finding 1 is unchanged.

Performance: `evidence/ab-16f364c-vs-2011450/` holds two interleaved full runs per head. `backup_to` times overlap: 113–851 ms at `16f364c` and 183–377 ms at `2011450` for 9.5–20 MB. The machine was shared with other agents' builds, so these numbers show no end-to-end regression, and they are not budgets. In isolation, `range_check_timing.py BACKUP` shows the new correlated `verify_body_ranges` query costs 10–17× the old window query on real 4 KiB-chunk backups: 53 ms against 5.5 ms for 1,999 chunks (9.5 MB), and 141 ms against 8.1 ms for 3,715 chunks (16 MB), on Python's SQLite 3.53.4. Most of that cost is reading the records, not `length()`. On synthetic 1-byte chunks, `range_check_scaling.py` shows a linear primary-key seek plan (`evidence/range-check-scaling.txt`).

Harness fix: P6 originally decided whether backup #1 had finished from the child's `DONE` line. A kill can land after the product's atomic publish but before that line is printed (seen once at +90 ms), so the check now treats the destination on disk as authoritative.

### Candidate `71b32e3` (two forward scans)

Built in a separate detached checkout (`m42-pr14-71b32e3`) with worktree-local target and build directories. Evidence: `evidence/windows-product-pr14-71b32e3.{json,log}`. All 50 checks pass, and the oracle accepts all 8 artifacts.

- **P1:** each `backup_to` takes 95–202 ms for 9.4–17.4 MB, with 20–57 writer commits during the copy and a longest writer gap of ≤ 15 ms.
- **P2:** a restore takes 63 ms.
- **P5:** the racer was refused once the backup published first (+80 ms), which is also correct.

Same-file range check (`range_check_timing.py` on the retained 2011450 backups, Python SQLite 3.53.4, best of 3):

| File | Chunks | `16f364c` window | `2011450` correlated | `71b32e3` two scans |
|---|---|---|---|---|
| 9.5 MB | 2,000 | 11.9 ms | 103.6 ms | 3.6 ms |
| 14.5 MB | 3,273 | 11.6 ms | 173.9 ms | 3.2 ms |

The two-scan check is a Python port of the Rust loop. Stale stage leftovers still appear in 10 of 10 kills, so finding 1 is unchanged.

**Product findings on #14:**
1. A crash or kill leaves `.wb-snapshot-<pid>-<n>.tmp/` next to the destination, holding a partial or complete plaintext copy of the captures, and nothing removes it later. The directory is owner-only and never published, but it is never cleaned up either, and on Windows the dot prefix does not hide it. Suggested fix: sweep stage directories whose PID is not alive (or that are older than N) on the next `backup_to` or `restore_backup` into that folder, and document the name.
2. A restore keeps the source project ID and `credential_ref`, as on main. Decide whether that is intended, and keep the user-facing rebind guidance.

## Limitations

- Only Windows 11 x86_64 on NTFS (local temp) was run. macOS and Linux have not been run.
- Interruption was tested by killing the backup process and by abandoning in-process. Power loss, disk-full and sync failures were not injected.
- `stale_temp_bytes` = 0 is specific to the kill timing (the dst pager had not flushed yet). A later kill can leave a partial file.
- Timings are from a single run on one developer machine and are not budgets.
