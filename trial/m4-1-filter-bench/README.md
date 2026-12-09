# M4.1 field-filter qualification on 100,000 history rows

These are early qualification measurements, not release claims. Companion task `m41-index-a8b67ed-opus-01`, based on `main@a8b67ed`. No product files are changed. Both harnesses are standalone Cargo packages with their own `[workspace]` and link `workbench-core` by path.

| Harness | Core under test | What it measures |
| --- | --- | --- |
| `src/` (`m41-filter-bench`) | `main@a8b67ed` | **SQL-only.** It runs candidate filter SQL for `method`, `host` (raw authority) and numeric `status`, with equality and conjunction, across four index variants. It checks the high-water cursor with inserts, the `body_chunks`/`bodies` authorizer probe and the negative controls. |
| `pr15-check/` (`m41-pr15-check`) | PR #15 head `bab6d5891a266adea1e69c833de0fb5af79ea60a` | **Product path.** It runs `browse::HistoryFilter::parse`, `BrowseSession::with_filter`, `PageRequest::run`, live refresh and `ReadStats` on the same 100k dataset. It also installs the host index on an existing project. |

## Dataset

- `workbench_core::fixture` v1, seed `0x4d302e3154524941` (`DEFAULT_SEED`), 100,000 rows, large bodies off.
- Rows are stored through `fixture::store_history`, the product write path at a8b67ed.
- The project is 510,951,424 bytes with 306,226,964 body bytes. Generation took 763 s.
- The pristine copy used by `pr15-check` has sha256 `cfdfb4409c71f4a8a33074a446ea0ff77a3daa74c8e79917a52b74a8dbb86c81`. It was copied while the project was closed and the WAL was empty.
- Two oracles never touch an index or the SQL under test:
  1. `fixture::summary(seed, id)`, extended with a model of every row the harness inserts.
  2. A `NOT INDEXED` full scan, compared row for row with oracle 1.
- Temp storage is bounded. Each run uses its own `m41-*-<pid>` directory under `--work-dir` and enforces a `--max-disk-mib` cap, 2048 by default. The directory is deleted on exit unless `--keep` or `--generate-only` is given.

## Machine and conditions

- Windows 11 Pro 10.0.26200, x86_64.
- AMD Ryzen 5 5600, 6 cores / 12 threads, 24 GB RAM.
- Project on a Kingston NV3 NVMe SSD (NTFS). Power plan "Atlas" (custom).
- rustc 1.100.1, release profile, `debug_assertions=false`. SQLite 3.54.1 bundled by rusqlite 0.43.0.
- Cache conditions:
  - **warm**: same connection, after three discarded runs.
  - **fresh**: a new read-only connection per rep, so the SQLite page cache is empty but the OS file cache is warm.
  - A true cold OS cache was not measured; it needs admin rights or a reboot.
- 31 reps per first-page measurement and 11 per full drain. The page size is 200, the same as `DEFAULT_PAGE_SIZE`.
- Statements are prepared on each call, as the product does. Each page runs inside `SAVEPOINT wb_read`.

## Reproduce

```sh
# Worktree-local build dirs (see the build-dir note below).
export CARGO_TARGET_DIR=$PWD/target-local CARGO_BUILD_BUILD_DIR=$PWD/target-local/build-dir
cargo build --release --offline
./target-local/release/m41-filter-bench --work-dir <tmp> --rows 100000 --reps 31 \
    --insert-burst 5 --max-disk-mib 2048 --out evidence/windows-runN.json
# Pristine dataset for pr15-check:
./target-local/release/m41-filter-bench --work-dir <tmp> --rows 100000 --generate-only

# Product check against PR #15 (read-only extracted source).
cd pr15-check
mkdir .src-bab6d58 && git archive bab6d5891a266adea1e69c833de0fb5af79ea60a \
    Cargo.toml Cargo.lock rust-toolchain.toml crates | tar -x -C .src-bab6d58
export CARGO_TARGET_DIR=$PWD/target CARGO_BUILD_BUILD_DIR=$PWD/target/build-dir
cargo build --release --offline
./target/release/m41-pr15-check --dataset <pristine.wbproj> --work-dir <tmp> --reps 31 \
    --out ../evidence/pr15-bab6d58-windows-run1.json
```

## Results: SQL-only (`evidence/windows-run1.*`, `windows-run2.*`)

**Correctness.** Every filter under every index variant drained to exactly the oracle IDs. As a negative control, removing the last predicate from 4 conjunctions was caught each time.

**Cursor stability.** The test committed 3,465 rows through the product writer between pages, with half of each burst matching the filter. It found no duplicates and no skips, and the live query above the high water returned exactly the new matches. As a negative control, unanchored `OFFSET` paging under the same bursts re-served 20 rows, and the test caught it.

**Zero body reads.** The authorizer recorded 0 `body_chunks`, `bodies` and `message_headers` reads across all filter and cursor queries. As a positive control, reading `body_chunks` recorded 2 reads and returned 38 bytes. Product `ReadStats` after a page showed `body_chunk_rows` 0, and the control showed 1.

**Run1, first page, warm p50 / p95 in ms (noisy; see run2 below).**

| Filter | rows | seq_only | shipped | shipped + composites | shipped + ANALYZE |
| --- | ---: | --- | --- | --- | --- |
| unfiltered | 100000 | 0.50 / 1.20 | 0.43 / 0.48 | 0.49 / 0.51 | 0.52 / 0.96 |
| method=GET | 16660 | 0.82 / 1.03 | 0.42 / 0.53 | 0.50 / 0.52 | 0.58 / 0.59 |
| host=api… | 6221 | 1.19 / 1.43 | 0.25 / 0.27 | 0.48 / 0.59 | 0.58 / 0.80 |
| status=404 | 8486 | 0.96 / 1.36 | 0.37 / 0.41 | 0.48 / 0.77 | 0.54 / 0.73 |
| POST ∧ 500 | 1414 | 10.7 / 32.9 | 2.03 / 3.56 | 0.50 / 0.62 | 6.37 / 22.3 |
| GET ∧ cdn | 1121 | 18.5 / 51.5 | 2.34 / 3.44 | 0.55 / 1.44 | 6.68 / 19.3 |
| DELETE ∧ admin ∧ 401 | 85 | 71.4 / 189 | 44.3 / 107 | 0.31 / 0.68 | 35.5 / 60.7 |
| GET ∧ localhost:8080 ∧ 200 | 250 | 63.2 / 122 | 35.0 / 60.3 | 0.54 / 1.75 | 62.1 / 141 |
| method=TRACE (none) | 0 | 90.0 / 161 | 0.08 / 0.13 | 0.08 / 0.12 | 0.09 / 0.11 |
| absent host ∧ 200 (none) | 0 | 68.5 / 113 | 37.8 / 71.5 | 0.08 / 0.10 | 0.11 / 0.29 |

**Run2** is the primary timing source. It was built with isolated worktree-local target and build dirs and ran with no other harness running. Its correctness and controls match run1 exactly: oracle match, 4/4 dropped-predicate cases caught, `OFFSET` paging re-serving 20 rows caught, 0 body reads.

First page, warm p50 / p95 in ms:

| Filter | seq_only | shipped | shipped + composites | shipped + ANALYZE |
| --- | --- | --- | --- | --- |
| single field (F1–F3) | 0.41–0.67 / ≤0.8 | 0.24 / ≤0.3 | 0.24–0.48 / ≤0.5 | 0.28–0.29 / 0.3 |
| two-field (F4, F5) | 4.3–5.7 / ≤8.2 | 2.0–2.4 / ≤2.5 | 0.26–0.44 / 0.5 | 2.6–3.0 / ≤3.5 |
| triple (F6, F7) | 29.4–30.8 / ≤41.7 | 11.0–12.2 / ≤13.3 | 0.26–0.47 / ≤0.6 | 10.3–12.3 / ≤12.7 |
| no match (F8, F9) | 27.3–27.4 / ≤41.8 | 0.04–14.2 / ≤15.2 | 0.08–0.10 / 0.1 | 0.05–0.10 / 0.1 |

Run1's p95 values are 3–7× higher than run2's for the same plans and VM step counts. Other agents' builds were sharing the machine at the time, so treat run1 timings as noisy. The plans and correctness results agree between the two runs.

- No plan used a full scan or a temp B-tree for `ORDER BY`. The per-variant `EXPLAIN QUERY PLAN` output, VM steps, fresh-connection and full-drain timings are in the JSON.
- With the shipped single-column `(field, seq DESC)` indexes, the planner (no `sqlite_stat1`) uses one index and filters the rest. A rare or empty conjunction therefore walks the whole run of the chosen index: 46k–126k VM steps, which takes 11–14 ms p50 in run2 on this machine (run1: 35–44 ms under load). The cost grows with the size of that run, not the result size. The composite indexes cost +7.1 MB at 100k and remove this. ANALYZE did not consistently help.
- Every case stays below the proposed 250 ms first-page target. Per the spec ("measure before adding an index"), this is data for that decision, not a recommendation to ship composites.
- Run1 caveat: a 3k-row smoke run overlapped the start of the `seq_only` measurements. The run1 binary was also built before the shared `build.build-dir` was removed from the inherited config. Run2 was built with worktree-local target and build dirs and ran alone.

## Results: product path, PR #15 at bab6d58 (`evidence/pr15-bab6d58-windows-run1.*`)

- **Host index on an existing project.** The index was absent before. The first `Project::open` built `idx_exchanges_host_seq` in 366 ms and the second open took 5 ms. `user_version` stayed at 3 and `quick_check` returned ok.
- **Exact IDs.** All 15 filter texts drained through `BrowseSession` match the oracle. The oracle uses the PR's semantics: method is matched exactly, the host has its port stripped and is compared case-insensitively, and status means the original response's status.
- **First page timings (warm p50 / p95 in ms).**
  - Single field: 0.37–0.56 / ≤0.85.
  - Two-field conjunctions: 3.2–4.4 / ≤5.2.
  - Triple conjunctions: 12.8–14.6 / ≤19.4, with fresh-reader p95 up to 40.4.
  - No-match filters: ≤0.26.
- **Cursor stability.** For four filters, the test committed 40–420 rows between pages. Pages matched the oracle at the high water with no duplicates or skips. Live refresh prepended exactly the new matches and returned `requery=false`.
- **Status paging while original responses arrive.** 12 exchanges below the high water had no response yet: 6 above the page-1 cursor and 6 below it. After page 1 they received responses (6×404, 6×200), and 2 new 404 rows were added per page.
  - The bounded pages (46 pages, 9015 rows) equal the oracle bounded by the page-0 response watermark. No late row leaked in, with no duplicates and no skips.
  - Live refresh returned `requery=true`, and a fresh session returned 9113 rows including all 6 late 404s.
- **Zero body reads.** Product `ReadStats` show `detail_reads`, `body_range_reads`, `body_chunk_rows` and `body_bytes` all at 0, over 1519 summary queries and 262,205 rows. As a positive control, `read_body_range` recorded 1 chunk row and returned 64 bytes.
- **SQL-only add-on.** A reconstructed copy of the PR's `history_query` (it is crate-private) plans with `idx_exchanges_host_seq (<expr>=?)` and `idx_exchanges_status_seq` plus an `EXISTS` on `idx_message_revisions_original_dir (… rowid<?)`. The authorizer recorded 0 body reads, and the control recorded 1.
- **Finding.** `host = localhost:8080` parses and always returns 0 rows: the filter value keeps its port while the authority is compared without it. The history table shows authorities with ports, so a user who copies one gets an empty result with no parse error. `method = get` → 0 rows (case-sensitive).

## Limits

- The machine was shared with other agents' builds, and their load was neither controlled nor recorded. Run1 and run2 differ by up to 7× at p95.
- PR #15 product timings come from a single run (`pr15-bab6d58-windows-run1`), so run-to-run variance is not measured for the product path.
- One Windows machine only; Linux and macOS are unverified. No cold OS cache, no CPU frequency pinning, and timings are noisy at p95.
- The dataset has 16 authorities and 6 methods, uniformly distributed. Real traffic skew can change plan choice and run lengths.
- The bench's candidate SQL is not the PR's SQL. The product path is measured only through `pr15-check`.
- `ReadStats` counts only body reads that go through the reader API. The authorizer probe covers SQL statements prepared on the harness's own connection, and the product's `ProjectReader` connection is not reachable from outside the crate.
