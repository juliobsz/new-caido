# M4.3 release check 2: installed Windows RC on main@a6d2546, performance under live capture

This is evidence collection only. It made no branch writes, did not publish anything and did not change PR #25. All data is synthetic. Every action targeted only the test window.

## Artifact identity

| Item | Value |
| --- | --- |
| CI run | PR #25 run 48733917754, conclusion **success**, head `2379ee5`. Artifact `internal-test-package-windows-2025` (id 16496343461), the package that actually passed. |
| Archive | `artifact/workbench-desktop-0.0.0-574b32d-x86_64-pc-windows-msvc.zip`, SHA-256 `19e280063ce882b93e3a144a72e4659a6b430208649c350ac677bd5046b4cabf`. Matches the bundled `.sha256`. |
| BUILD-INFO | commit `574b32d` (the PR merge ref: `2379ee5` into `eb731f1`), source_head `2379ee5`, release, symbols stripped, unsigned, project format 4, rustc 1.100.1 |
| Relation to main | Tree `7ae546cd7c51ed2b31dbf7b103fd81f1393eafc7` is **identical** for `574b32d` and `main@a6d2546` (`git rev-parse <c>^{tree}`). |
| Installed exe | `install/workbench-desktop-0.0.0-574b32d-x86_64-pc-windows-msvc/workbench-desktop.exe`, SHA-256 `4719b52bbcc42ad2095f03f77d2d2a1d1a234cdbc84e7eabb60fd5619b288781`, 21,242,368 bytes. Installed outside every source and build tree, with `APPDATA`, `LOCALAPPDATA` and `TEMP` redirected to `profile/`. |

## Machine

- AMD Ryzen 5 5600 (6 cores, 12 threads), 23.9 GB RAM, AMD Radeon RX 6750 XT (driver 32.0.21045.29003, hardware renderer).
- Windows 11 Pro 10.0.26200 x64, pt-BR. Display scale 1.00. SSD "S3+ 240GB".
- The window was restored off-screen at 1400×1000 without activation. The machine was shared with other agent builds during the run.

## Fixture (harness data, separate from window measurements)

- **Generator:** `generate_history` from main@a6d2546. Source was exported with `git archive` (no git writes) and built `--release --locked` in a checkout-local target. Generator SHA-256 `1d674e6f1ee07491b0b418e1e726cfed09b19ad2e20945ca19c4282216072087`, kept at `evidence/tools/`.
- **Command:** `generate_history <path> --rows 100000 --large-bodies`. Seed `0x4d302e3154524941` (DEFAULT_SEED), fixture format 1.
- **Contents:** 100,000 rows, 327,182,100 body bytes. Exchange 4242 has the 16 MiB binary response (`GET cdn.fixture.test/downloads/firmware-image.bin`). Exchange 7777 has the 4 MiB single-line text (`GET docs.fixture.test/logs/export-single-line.txt`).
- **Output:** 537,681,920-byte database, SHA-256 `e6a5d665487b541dc2474704b16bcbeefb734f33a8208e1f74efffa0e78a92e8`, generated in 642.8 s. The pristine copy is in `fixture/pristine/`. Runs used copies in `runs/`.
- Free disk before generation: 23 GB; afterwards about 16 GB.

## How measurements were taken

- **Window driver:** a C# UI Automation probe (`scripts/Probe.cs`) and `scripts/run-window.ps1`.
  - Actions: UIA Select/Invoke; keys posted to the app hwnd only (keydown/char/keyup); Ctrl chords via thread-scoped `AttachThreadInput` + `SetKeyboardState`, not global input.
  - Each latency is **UIA-observed**: from issuing the action until the UIA tree reflects the result, polled about every 2 ms. It includes UIA provider and tree update time.
  - These are **not** in-app event or frame timestamps; the release binary exposes none.
- **Load:** `scripts/load.py` sends paced `GET` requests through the app's own loopback HTTP/1.1 capture listener to a local origin (`scripts/origin.py`), using 32 workers and a new connection per request. Each request is a real appended exchange written by the app's capture writer.
- **Resources:** working set, private bytes, handles, threads and CPU time of the app process, sampled every 2 s.
- **Locale:** the probe ran under pt-BR, so `probe.jsonl` and `resources.csv` use decimal commas. `scripts/analyze.py` normalises them.

## Results

### Cold open (window, `evidence/window/runner.log`)

- Launch with `--open` on the 100k fixture copy: app window present at **178.5 ms**, first history row visible through UIA at **290.3 ms**.
- The process was cold. The OS file cache was warm because the copy had just been written and opened by earlier runs. A cold-cache open was not measured.

### Appends at 100/s for 10 minutes (harness, `evidence/window/load-summary.json` and `load.json`)

- **Totals:** 60,000 requests, 60,000 × HTTP 200, 0 errors.
- **Average rate:** 100.0 exchanges/s over 599.998 s. History grew from 100,000 to 160,000 rows.
- **Pacing was not steady:**
  - per-second completions ranged from 1 to 187;
  - schedule lag p95 6.83 s, max 11.5 s;
  - proxy round-trip p50 126 ms, p95 406 ms, max 10.1 s.
- **App CPU:** 616 CPU-s over 606 s, about one full core during load (`resources.under_load`).

### Interaction latency under load (window, UIA-observed, `evidence/window/analysis.json`)

| Interaction | n (ok/total) | p50 | p95 | max | Spec target |
| --- | --- | --- | --- | --- | --- |
| Selection → detail header names the row (UIA select or keyboard) | 43/57 | 11.7 ms | 30.9 ms | 50.9 ms | p95 < 150 ms |
| Filter edit → first matching row (includes 150 ms debounce) | 26/28 | 343.6 ms | 859.5 ms | 1262.7 ms | first page < 250 ms after submission |
| Same, minus the 150 ms debounce | | ≈194 ms | ≈709 ms | ≈1113 ms | |
| Scroll step (PageDown/Home → first visible row changes) | 32 valid | 9.8 ms | 24.8 ms | 128.5 ms | scroll frame p95 < 33 ms (not the same metric) |

Notes on the probe records:
- **Filter per expression (p50/p95):** `status = 404` 315/1263 ms; `host = api.fixture.test` 386/524 ms; host+status conjunctions 353–363 ms; clearing the filter 310/859 ms.
- **Selection failures (14):** these were in the unfiltered history while rows were appended at the top. The UIA-selected item and the shown exchange differed, consistent with index-based selection while the list shifts. This is a *possible* accessibility finding and is not confirmed as an app defect.
- **Two filter failures:** the expected rows did not appear within 15 s (at 375 s and 641 s), possibly because posted keystrokes were lost. Not resolved.
- **Scroll "down" probes (Down key):** these move the cursor, not the viewport. They are excluded as invalid scroll samples.
- **Body view switching through UIA TabItem Select had no effect**, so the under-load view-switch metric is **unmeasured**. The probe's "ok" entries for it are already-selected tabs only.

### Idle after load (window)

- Filter: 2 samples, 11.6 and 286 ms. Selection: 3 samples, p95 11.8 ms.
- Capture Stop took 33.9 ms from Invoke until the Start button reappeared (UIA-observed).

### Large bodies (window, supplementary idle pass after the load run, `evidence/large-bodies-2/`)

- **4 MiB single-line text (exchange 7777):** reached via filter `host = docs.fixture.test and status = 200`, repeated End (each press loads the next resident window of rows, about 12k exchanges here), then Up.
  - Selection arriving on the row: p50 28.1, p95 29.4 ms (n=5). Body status: "Hex, bytes 0x0..0x10000 of 4194304", a **64 KiB bounded window**.
  - Ctrl+T hex↔text on the response body: 3 samples, 3.4–12.2 ms. Text view: "Decoded as UTF-8, bytes 0x0..0x10000 … 1 decode error" (visible decode error at the window edge).
  - Ctrl+R request↔response: 6 samples, p50 3.7, p95 8.1 ms. The other three Ctrl+T presses hit the request side, which has no body; no change is expected there.
- **16 MiB binary (exchange 4242): not reached in the window.** The End sequence stopped at exchange 25876 when my 1.5 s per-press wait expired, and 400 Up steps did not reach it. Window coverage for this row is **missing**. See the CLI corroboration below.
- **Keyboard Up-step selection latency** on 100k–160k histories, a byproduct of the walk: p50 12.2–26.6 ms, p95 27.7–43.6 ms (several hundred samples).

### Memory and return to idle (window, `evidence/window/resources.csv`)

| Phase | Working set (MB) | Private (MB) | Handles max | Threads max | CPU used |
| --- | --- | --- | --- | --- | --- |
| Idle baseline, 60 s, 100k rows | 57.4–59.4 | ≤56.5 | 1174 | 24 | 1.5 s |
| Under load, 606 s | 64.3 → **259.7** | ≤254.7 | 1254 | 27 | 616 s |
| Idle after, 128 s | 256.9–261.9 | 252.6 last | 1175 | 23 | 2.0 s |

- CPU, handles and threads returned to baseline.
- **Working set and private bytes did not return toward the baseline** within 128 s of idle. Reopening the resulting 160k-row project in a fresh process measured 77.6 MB working set / 74.2 MB private at the end of the supplementary pass. So the retained ~250 MB belongs to the long-running session, not to the history size.
- **Capture queue bytes/messages: unmeasured.** The release binary does not export queue occupancy.

### Bounded history/body reads (installed binary, CLI smoke, corroboration only)

`--smoke-launch --open <copy> --smoke-row N`; logs in `evidence/smoke-row-*.log`:

| Row selected | Paging | Resident | Selection reads |
| --- | --- | --- | --- |
| 0 (exchange 100000) | 500 pages / 100k rows in 716.6 ms, **0 body chunks** | 8 pages / 1,600 rows | headers 1.1 ms; 1 body window of 3,962 B (bound 65,536) in 1.4 ms |
| 95758 (exchange 4242, 16 MiB binary) | 726.9 ms, 0 body chunks | 8 / 1,600 | headers 1.2 ms; **1 window of 65,536 B** in 9.6 ms; body_bytes=65,536 |
| 92223 (exchange 7777, 4 MiB text) | 764.2 ms, 0 body chunks | 8 / 1,600 | headers 1.3 ms; 1 window of 65,536 B in 2.3 ms |

Each run reports "check: paging read 0 body chunks; selection read headers, then 1 bounded body window(s)".

## Unmeasured, and the instrumentation needed

- **Scroll frame time p95:** needs in-app frame timing (per-frame duration histogram or ETW/PresentMon frame events for the GPUI swapchain). The UIA scroll-step latency above is not a frame metric.
- **In-app selection-to-first-visible-detail and filter submission-to-first-page timestamps:** need app event timestamps, for example an opt-in timing log. The UIA figures above are upper-bound approximations.
- **Capture queue bytes/messages and their return to idle:** needs the capture writer's queue gauges logged periodically.
- **View switching under load, and on the 16 MiB row in the window:** needs a working UIA tab action, or a probe that waits longer per End press.
- **Cold-cache open:** needs a standby-list flush or a reboot before launch.

## Limits

- **Single Windows machine,** shared with concurrent agent builds. No repeat runs. Only 9 probe cycles completed during the 10-minute load, because UIA queries slowed under load.
- **Load pacing:** the generator averaged 100/s but was bursty, because the proxy round-trip slowed under app load. Per-second rates were not held at 100.
- **Input:** posted keys follow the pt-BR layout and drop Shift and AltGr, so filters used only lowercase host and status expressions; `method = GET` was not exercised.
- **Off-screen window:** rendering conditions may differ from an on-screen, focused window.
- **Fixture tool:** the `a9de329` filter benchmark targets an older core and was not rerun. The fixture came from main's own generator.

## Reproduce

1. Download the artifact: `gh run download 48733917754 -n internal-test-package-windows-2025`. Verify the SHA-256 and extract.
2. Export main's source: `git archive a6d2546 | tar -x`. Build the generator: `cargo build --release --locked -p workbench-core --example generate_history`.
3. Generate the fixture: `generate_history history-100k.wbproj --rows 100000 --large-bodies`.
4. Run the smoke checks: `workbench-desktop.exe --smoke-launch --open <copy> --smoke-row {0,95758,92223}`.
5. Run the window session: `powershell -File scripts/run-window.ps1`, then `python -I scripts/analyze.py evidence/window`.
6. Run the large-body pass: `powershell -File scripts/run-large-bodies-2.ps1`.

Raw data is in `evidence/window/` (probe.jsonl, resources.csv, load.json, load-summary.json, runner.log, analysis.json), `evidence/large-bodies*/` and `evidence/smoke-*`. `evidence/window-attempt1-stalled/` is a stalled first attempt: the runner bound to the console window instead of the app window. It was fixed by locating the `Zed::Window` by pid.

## Cleanup

- The app, the origins (including the origin's child interpreter) and all listeners were stopped. Ports 8080 and 18767 are free.
- The disposable build directory `src-a6d2546/target` (306 MB) was removed. The generator binary was kept.
- Earlier QA evidence in `m43-qa-8c287c08` is untouched.
