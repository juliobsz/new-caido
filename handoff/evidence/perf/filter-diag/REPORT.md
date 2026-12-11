# Filter latency diagnosis on Windows under capture (main@a6d2546)

Evidence-only follow-up to release check 2. All experiments were local and reversible. No push, no PR, no branch writes.

## Verdict

The release-check figure of p95 859 ms "filter → first matching row" was an **end-to-end UIA probe number, not the indexed-query latency.** Split on the same inputs with monotonic in-app traces:

- **From submission (debounce fired) to the rendered first page,** the app meets the < 250 ms target:
  - idle: p50 13.6 ms, p95 39.6 ms;
  - under 100/s capture: p50 29.7 ms, p95 142.9 ms, max 172.3 ms.
- **The SQL is not a factor.** Every filter's page query uses its index:
  - 0.8–1.3 ms p50 in the app;
  - about 0.4–0.6 ms median in a direct read-only check;
  - identical plans on 100k and 160k rows.
- **Reader-lock contention is negligible:** 0 ms p50 and 2.8 ms p95 under capture, despite about 430 live history reads per second sharing the same reader.
- **The observed time beyond 250 ms comes from:**
  1. The probe's input method. It clears the field with 60 posted backspaces and then types the expression, about 83 keystrokes per action. The app processes each keystroke (update_filter, then a full render) in about 4.4 ms idle and 6.0 ms p50 / 26.1 ms p95 under capture. That alone accounted for 352 ms p50 idle and 481 ms p50 / 2007 ms p95 under capture.
  2. The fixed 150 ms debounce: 154 ms p50 idle and 160–199 ms under capture, after the last processed keystroke.
  3. UIA observation after render added only 8.6–10 ms p50.

**Smallest reproducible cause:** any edit sequence of N keystrokes followed by the observed result costs about N × (per-key UI cost) + 150 ms debounce + submit-to-render. With N ≈ 83 the total exceeds 250 ms even when idle. A single-key change would cost about 150 + 5 + 14 ≈ 170 ms idle. That figure is derived from the measured segments, not separately run.

**Disposition:**
- No filter-path defect was found. The indexed-filter budget, measured from submission as the spec states, holds under capture on this machine.
- No code change is warranted for filtering, so no candidate fix was tested.
- Recommended for future evidence:
  - measure filter latency from submission with in-app timestamps;
  - if the UIA end-to-end number is reported, state the keystroke count and the debounce.
- The per-keystroke cost under capture is a capture/UI-thread load effect. It is recorded under separate findings below for separate triage.

## What was run

| Run | Binary | Mode | Actions | ok | failed/timeout |
| --- | --- | --- | --- | --- | --- |
| instr-idle | traced build (below) | no capture | 48 | 47 | 1 |
| instr-load | traced build | 100/s loopback capture for 360 s, 36,000/36,000 OK, mean 100.0/s, bursty (2–193 per s) | 48 | 47 | 1 |

- **Filter sequence (12 repetitions):** `status = 404`, `host = api.fixture.test`, `status = 500`, `host = cdn.fixture.test`, with 700 ms between actions.
- **Fixture:** each run used a fresh copy of the pristine release-check fixture: 100,000 rows, seed 0x4d302e3154524941, SHA-256 e6a5d665…92e8.
- **Window:** off-screen at 1400×1000, not activated by the runner.
- **Traced build:**
  - Source: a separate copy of the `git archive a6d2546` export (the export itself is unchanged).
  - Patch: `scripts/instrument.py` adds an env-gated `WB_FILTER_TRACE` tracer (`app/filter_trace.rs`). It traces edit, debounce timer, debounce fired, submit, reload, page spawn, the history read (queue / lock wait / read), result back on the UI thread, page applied and first render. It also traces lock wait for live-refresh reads.
  - Differs from the export only by those trace lines (64 changed lines, ignoring line endings). Release, `--locked`, checkout-local target.
  - Binary SHA-256 `8a3080aad87123affa65200061946d63dedc36f61c9b67a0b62804cd648655da`, kept as `evidence/tools/workbench-desktop-filtertrace-a6d2546.exe`.
  - It is distinct from the packaged app (`4719b52b…8781`), which was not used in these runs.
- **Clock:** app trace lines carry `SystemTime` microseconds (GetSystemTimePreciseAsFileTime) and Instant-based milliseconds. The probe (`scripts/FProbe.cs`) stamps the last posted keystroke and the UIA observation with GetSystemTimePreciseAsFileTime. `scripts/join.py` joins the two on that clock, per action.

## Segment results (successful actions, n = 47 each)

| Segment (ms) | Idle p50 | Idle p95 | Capture p50 | Capture p95 | Capture max |
| --- | --- | --- | --- | --- | --- |
| UIA total (keys posted → matching first row) | 533.0 | 738.2 | 677.7 | 2425.1 | 2748.6 |
| Input: keys posted → last edit processed (~83 keys) | 352.1 | 506.7 | 481.3 | 2007.2 | 2398.7 |
| Debounce: last edit → debounce fired | 153.6 | 172.9 | 160.0 | 199.0 | 233.1 |
| **Submit → rendered first page** | **13.6** | **39.6** | **29.7** | **142.9** | **172.3** |
| ├ reload: fired → page spawn | 4.6 | 25.4 | 9.9 | 61.4 | 68.1 |
| ├ queue to background thread | 0.02 | 0.03 | 0.02 | 0.09 | 0.14 |
| ├ history reader lock wait | 0.0 | 0.0 | 0.0 | 2.8 | 8.1 |
| ├ SQL page read (200 rows) | 0.8 | 1.5 | 1.3 | 3.6 | 11.2 |
| ├ result → UI thread | 2.7 | 6.5 | 7.2 | 51.5 | 59.6 |
| ├ apply page | 1.3 | 2.0 | 3.3 | 24.7 | 27.2 |
| └ first render after apply | 2.3 | 4.4 | 4.5 | 30.3 | 51.1 |
| UIA observation after render | 8.6 | 14.3 | 10.0 | 13.5 | 34.7 |
| Per-keystroke processing (input / edits) | 4.41 | | 6.04 | 26.09 | |

- There were no requeries and no stale pages in either run.
- Live history reads per action window: about 1 idle and about 555 under capture (about 430 per second).

**Direct SQL check** (`evidence/sql-plans-python.json`; Python's SQLite 3.53.4, not the app's bundled 3.54.1):

| Filter | Plan |
| --- | --- |
| `status = 404` | `SEARCH e USING INDEX idx_exchanges_status_seq` |
| `host = …` | `SEARCH e USING INDEX idx_exchanges_host_seq (<expr>=?)` |
| `host = cdn.fixture.test and status = 200` | the host expression index |

- LIMIT 200 page reads took 0.39–0.60 ms median on 100k and 160k rows.

## Failures and timeouts (counted separately)

**Both failures are probe/environment failures, not app filter failures.** Each was `status = 500` immediately after `host = api.fixture.test`.

- **idle seq 3:**
  - The app processed the probe's 60 backspaces and `status = 500` normally.
  - Then four more characters, [unexpected input omitted], arrived at 128–152 ms intervals and produced `status = 500[unexpected input omitted]`, which is an invalid filter.
  - The probe never sends these characters. They were most likely real keystrokes from the desktop user, delivered to the test window because the probe's UIA `SetFocus` gave it keyboard focus.
- **load seq 11:** none of the action's keystrokes were processed until the next action started 15.7 s later, so the probe timed out. The cause is not determined; it may be the same focus contention. The app's filter chain is complete for every action whose keys were processed.

**Methodology incident:** UIA `SetFocus` on an off-screen test window can still take keyboard focus from the desktop session. Future window probes should use a dedicated desktop or session, or avoid `SetFocus`.

## Separate findings (outside filter scope, for separate triage)

1. **Live-refresh churn under capture:**
   - With 100 appends/s the app ran about 430 history live-refresh reads per second. Coalescing is one-in-flight, so refreshes run back to back.
   - The UI thread applies each one. That is consistent with about one core of app CPU in the release check, and with the per-keystroke cost rising from 4.4 ms to 6.0 / 26.1 ms (p50 / p95) under capture.
   - A minimum refresh interval would be the candidate. It is a capture/UI change and was not tested here.
2. **Every filter keystroke re-renders the whole window** (about 4.4 ms idle). That is harmless at human typing speed and only significant for bulk edits.
3. **Load pacing:** the load generator stayed at a 100.0/s mean, but schedule lag reached 17.6 s p95 because proxy round-trips slowed (p50 177 ms, p95 652 ms).

## Files

- `scripts/instrument.py`: the trace patch; applying it to the a6d2546 export reproduces the traced build.
- `scripts/FProbe.cs`, `scripts/run-filter.ps1`, `scripts/join.py`, `scripts/plan.py`.
- `evidence/instr-idle/`, `evidence/instr-load/`: probe.tsv, app-stderr.log with FT trace lines, join.json, runner.log, and for the load run load.json and load-summary.json.
- `evidence/sql-plans-python.json`, `evidence/instr-exe.sha256`, `evidence/tools/`.
- The release-check evidence in `../evidence/` is unmodified.

## Cleanup

- No app, origin or load process remains. Ports 8080 and 18767 are free.
- The per-run fixture copies were deleted.
- The instrumented build directory (1.49 GB) was removed; the traced binary is kept.
- The pristine fixture and the unmodified a6d2546 export are preserved.
