# Retained memory and capture queue gauges: headless diagnosis (main@a6d2546)

Evidence only. No window sessions, no desktop focus or input, loopback only. No branch writes, no PR, nothing published. The release-check evidence in `../evidence/` and the filter diagnosis in `../filter-diag/` are unmodified.

## Starting point: installed-window samples (release check 2)

Source: `../evidence/window/resources.csv`, 399 samples every 2 s over 801 s, packaged exe `4719b52b…8781`.
- **Private bytes:** rose linearly under 100/s capture, from 51.5 MB at idle baseline to 254.7 MB after 60,000 appends.
  - Least-squares slope: 0.315 MB/s, or about **3.15 MB per 1,000 appends (about 3.3 KB per exchange)**.
  - Quartiles: 59.4, 112.7, 157.5, 211.9 and 251.9 MB, with no plateau.
- **Working set** tracked private bytes, about 5 MB above.
- **After load (128 s of idle):** private stayed at 251.6–252.6 MB. Handles fell back from 1,254 to 1,167 and CPU stopped.
- **Fresh process on the resulting 160k-row project:** 74.2 MB private / 77.6 MB working set. The retained memory belongs to the session, not to history size.
- **Queue gauges:** the packaged build exposes none.

## Code reading

`workbench-core/src/browse.rs`, `BrowseSession`:
- **Unbounded live list:** `live: VecDeque<ExchangeSummary>` with `live_seq: HashMap<ExchangeId, i64>`. Every live arrival above the paged high water is prepended (`accept_live_refresh`) and never trimmed.
  - The `max_resident_pages` bound (8 × 200 rows) applies only to paged rows.
  - `live` is cleared only when a new session starts (filter change, reopen) or on a requery (`requery` → `self.live.clear()`).
- **Refresh scan:** `live_refresh_request` iterates all of `live` each time to find active rows, so its cost is O(live).
- **Live refresh rate:** the desktop runs live refreshes back to back, one in flight at a time, on the shared history reader.
- **Capture queue:**
  - `writer.rs` uses a bounded tokio channel of `max_queued_messages` (256) plus a byte semaphore of `max_queued_bytes` (4 MiB).
  - `SessionHealth` keeps `queued_bytes` and `peak_queued_bytes` internally. Only `peak_queued_bytes` is public, in `CaptureStopReport`.
  - There is no message gauge.

## Headless harness (method)

- **Source:** a separate copy of the `git archive a6d2546` export.
  - `scripts/gauges.py` adds diagnostic-only gauges: current/peak queued messages, counted on successful enqueue and decremented on dequeue, alongside the existing byte counters. They are exposed through `WorkbenchCore::capture_queue_gauges()`. 43 changed lines.
  - `scripts/mem_harness.rs` (added as a core example) uses only core APIs. No GPUI, no window.
- **Binary:** release, `--locked`, checkout-local target. SHA-256 `7a5ba1ede9f4c86e96eec0a9cde06e347e3aa2d8af661ca6345658d69bc388c2`, kept at `evidence/tools/mem_harness.exe`. The build directory (0.31 GB) was removed.
- **Each mode** ran on a fresh copy of the pristine 100k fixture (seed 0x4d302e3154524941, SHA-256 `e6a5d665…92e8`):
  - `WorkbenchCore::open_project`, then `start_capture(CaptureConfig::loopback(0))` (ephemeral port, default queue caps) with an in-process loopback origin.
  - 16 client threads paced at 100 requests/s, each request a new connection with a 32-byte response body.
  - Phases: 40 s baseline, then 3 × (120 s load + 40 s idle), then 40 s after replacing the BrowseSession (as a filter change does), then 40 s after `stop_capture`.
  - **`browse` mode** reproduces the desktop's notification → `live_refresh_request` → `run` → `accept_live_refresh` loop with the real `BrowseSession`, page size 200, page 0 loaded first.
  - **`capture-only` mode** drains notifications without a browse session.
- **Sampling:**
  - Core gauges every 500 ms: `evidence/<mode>/gauges.csv` (1,213 and 1,202 rows).
  - Process working set, private bytes, handles, threads and CPU every 1 s from outside the process (`Get-Process` by pid): `evidence/<mode>/process.csv`, about 600 samples each.
  - `scripts/analyze-mem.py` produces `evidence/analysis.json`.
- **Volume:** each mode sent 36,000 requests, all succeeded, and capture stopped cleanly. Wall time 602 s and 600 s, run back to back on the same shared machine.

## Results

### Private bytes, working set and growth across cycles

| Phase | browse: private MB (end) | resident rows | capture-only: private MB (end) |
| --- | --- | --- | --- |
| baseline (100k rows paged, page 0 resident) | 3.2 | 200 | 3.0 |
| after load 1 / idle 1 | 12.6 / 10.7 | 12,157 / 12,200 | 6.4 / 7.5 |
| after load 2 / idle 2 | 18.2 / 17.7 | 24,171 / 24,200 | 7.7 / 7.7 |
| after load 3 / idle 3 | 25.2 / 24.5 | 36,171 / 36,200 | 8.1 / 8.1 |
| BrowseSession replaced | **8.7** | 200 | 8.1 |
| capture stopped | 8.6 | 200 | 7.9 |

- **browse mode:** resident rows grow exactly one per append, with live arrivals never trimmed. Private bytes grow about 7 MB per 12,000-append cycle (**about 0.6 KB per arrival**) with no plateau across cycles. Idle phases release only about 0.5–1.7 MB.
  - Replacing the session frees about 16 MB in that phase (24.5 → 8.7 MB). That is **growth held by a live data structure**, returned to the OS heap on release. It is not allocator capacity that never comes back.
- **capture-only:** private bytes rise from 3.0 MB to a steady state of about 7.5–8.1 MB (writer and SQLite page caches, runtime) and stay flat across all three cycles. The capture/writer path shows **no per-exchange growth**.
- **Working set** stayed about 5–7 MB above private in both modes: 28.7 MB peak in browse, 14.6 MB in capture-only.
- **Handles** returned to baseline after each load (browse 214 → 135; capture-only 189 → 125).

### Capture queue gauges

| Mode | queued bytes, max during load / at idle | peak bytes | queued messages, max during load / at idle | peak messages | caps |
| --- | --- | --- | --- | --- | --- |
| browse | 320 / 0 | 480 | 59 / 0 | 75 | 4 MiB, 256 messages |
| capture-only | 288 / 0 | 448 | 58 / 0 | 65 | 4 MiB, 256 messages |

- The queue drains to zero in every idle phase and after stop. The stop reports agree: `peak_queued_bytes` 480 and 448.
- Byte figures are small because the response bodies were 32 bytes. They bound the queue state only for small-body traffic like the release-check load.
- Message depth peaked at 25–29% of the 256-message cap.
- Notification bus: in browse mode, 16 core notifications were collapsed (`dropped`) during load 2. The app handles that by forcing a live refresh. None were collapsed in capture-only mode.

### Live-refresh cost (browse mode)

| Load cycle | refreshes | per second | mean ms per refresh | harness CPU-s |
| --- | --- | --- | --- | --- |
| 1 | 52,971 | 441 | 0.259 | 64.0 |
| 2 | 50,605 | 423 | 0.392 | 68.8 |
| 3 | 53,114 | 444 | 0.305 | 75.4 |

- About 430–440 back-to-back live refreshes per second, matching the 430/s observed in the window.
- Mean refresh cost did not grow clearly with 36k live rows, but CPU per cycle rose by about 18%. The O(live) scan is cheap per row at this size.

## What the headless run establishes, and what remains open for the installed window

**Established (core, a6d2546 code):**
1. Unbounded growth in `BrowseSession.live` under capture:
   - about 0.6 KB per arrival, linear across repeated cycles;
   - not released at idle;
   - released when the session is replaced (filter change, requery, reopen).
   This is a structural cause, not cache or allocator steady state.
2. Capture, writer and queue do not retain: about an 8 MB plateau, and the queue returns to 0 bytes / 0 messages at idle with the peak far below the caps.
3. The refresh rate is about 440/s back to back under 100/s appends, independent of GPUI.

**Open for the installed window:**
1. **Most of the window's growth is not in core.** The window grew about 3.3 KB per exchange, while core live rows account for about 0.6 KB. The remaining roughly 2.7 KB per exchange (about 160 MB over 60k appends) must come from the desktop or GPUI side.
   - Candidates, unverified: per-row element, layout or text caches, or accessibility tree state that scales with the row count. A UIA client was attached during the window run.
   - Note that `uniform_list` itself renders only visible rows.
2. **Whether a filter change or requery in the window releases the retained memory.** Headless shows that the core part is released.
3. **The window's peak and idle queue depth with real browsers or larger bodies.** It needs the gauges exposed, or a log, in the desktop build.
4. **Working set versus private under GPU memory pressure**, which only the window shows.

Measuring these needs a window run, preferably one built from this source with periodic logging of `resident_rows`, the queue gauges and allocator statistics. It should not rely on a UIA client, so it does not take keyboard focus (see the filter-diagnosis methodology incident). An alternative is ETW heap or VMMap snapshots of the installed process at load end and idle.

## Disposition

- **Actionable defect candidate (core):** bound `BrowseSession.live`. For example, page live arrivals into the resident-page window, or evict the oldest live rows beyond the residency limit, and re-read them by cursor like other evicted pages. A fix should be validated with this harness: repeat cycles should plateau, and resident rows should stay at or below max_resident_pages × page size plus a small live margin.
- **Investigate separately (desktop):** the remaining roughly 2.7 KB per exchange in the window. Not attributable headlessly.
- **No queue action:** capture queue bytes and messages are bounded and return to zero. The release-check "queue unmeasured" item is now covered for core under small-body load.

## Limits

- One machine, shared with other work. One run per mode, sequential, so CPU figures are indicative.
- Small 32-byte bodies only; queue byte figures don't represent large-body traffic.
- The harness emulates only the desktop's live-refresh loop. It does not include the GPUI rendering, accessibility or detail reads that run in the window.
- The gauge counters are a local patch. Message counts are incremented after a successful send, so they can briefly lag a blocked sender. Byte counters are the product's own.
- External memory sampling at 1 s; process private bytes come from `Process.PrivateMemorySize64`.

## Reproduce

1. Export the source: `git archive a6d2546 | tar -x`.
2. Patch it: `python -I scripts/gauges.py <copy>`. Copy `scripts/mem_harness.rs` to `crates/workbench-core/examples/`.
3. Build: `cargo build --release --locked -p workbench-core --example mem_harness`.
4. Run and analyse: `powershell -File scripts/run-mem.ps1`, then `python -I scripts/analyze-mem.py evidence`.

## Cleanup

- No harness or app processes remain. The harness used ephemeral loopback ports, all released.
- The fixture copies were deleted.
- The build directory was removed; the harness binary is kept.
- The pristine fixture and the unmodified export are preserved.
