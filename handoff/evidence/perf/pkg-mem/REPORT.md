# Packaged Windows process memory after #26: isolated-desktop qualification

Evidence only. I made no branch, PR or code changes and published nothing. All data is synthetic, and all traffic stayed on loopback. Date: 2026-12-11.

## Verdict

- **Fixed package (main@417f558 tree):** private bytes stay bounded across three load/idle cycles of 12,000 appends each, 36,000 in total.
  - Idle retention after each cycle was **52.6, 52.7 and 52.6 MB**.
  - It was **52.1 MB** after the listener stopped.
  - Load-phase peaks were ≤59.7 MB.
  - Throughput held at 95–100 req/s in every cycle.
- **Prior package (main@a6d2546 tree):** the same run shows step growth.
  - Idle retention was **56.1, 60.1 and 67.2 MB**, then 66.8 MB after stop.
  - Throughput degraded to 99.99, 67.2 and then 57.4 req/s achieved.
- Both packages:
  - stopped cleanly;
  - exited on close;
  - released ports 8080 and 18767;
  - reopened in a fresh process at about 49–50 MB private, showing the newest row "Exchange 136000 … /append/11999".

## Artifacts and hashes

| | Fixed | Prior |
|---|---|---|
| Source | CI run 48827161855 (success, head edef44b), artifact `internal-test-package-windows-2025` id 16545722608 | Local package from the PR #25 merge ref 574b32d, whose tree equals main@a6d2546 (release check 2) |
| Zip | `workbench-desktop-0.0.0-7caf170-x86_64-pc-windows-msvc.zip`, SHA-256 `8b5574d1f4efa7455d29effad113cf5abbc6ce82f3e6a8b332d8a92d7712f7db` (matches the bundled `.sha256`) | SHA-256 `19e280063ce882b93e3a144a72e4659a6b430208649c350ac677bd5046b4cabf` |
| BUILD-INFO | commit 7caf170dfefafd40d901025f941f7ba0ac0109fb, source_head edef44b9c8378a95269b346da42a7a728fddd04c, source_tree_modified no, release (stripped), unsigned, binary_bytes 21254144, rustc 1.100.1 | n/a |
| Tree check | tree of 7caf170 = `f617b6b21db4550e9b5900ff80d563dd5fddd35d` = tree of main@417f5589e6b6aaa76b7d04f6fe53b62332a7bcce | |
| Exe SHA-256 | `8226bd0ba45822b0189f86772b77bc6fded60ddde685a2a60a3140bd17d75416` | `4719b52bbcc42ad2095f03f77d2d2a1d1a234cdbc84e7eabb60fd5619b288781` |

**Fixture:** `..\fixture\pristine\history-100k.wbproj`.
- 100k rows, seed 0x4d302e3154524941, 537,681,920 bytes.
- SHA-256 `E6A5D665487B541DC2474704B16BCBEEFB734F33A8208E1F74EFFFA0E78A92E8`, re-verified unchanged after the runs.
- Each run used a disposable copy at `runs\<tag>.wbproj`, deleted at the end.

## Isolation method

`scripts\Iso.cs` handles the isolation:
- `CreateDesktop("wbqa")` in WinSta0.
- Every test process starts through `CreateProcess` with `STARTUPINFO.lpDesktop = "WinSta0\wbqa"`, `CREATE_NO_WINDOW` and file-redirected stdio. This covers the app and each UIA helper.

The UIA helper (`scripts\helper.ps1`):
- Runs **on wbqa itself**, and logs `helper_desktop=wbqa` for every action.
- Finds the target `Zed::Window` by PID.
- Invokes exactly one named control per run, and nothing else:
  - `Start HTTP/1.1 loopback capture`;
  - `Stop HTTP/1.1 capture listener`;
  - `Close project` followed by WM_CLOSE;
  - read the first history ListItem name.

No UIA client attached from the user's desktop. No keyboard, mouse or focus input went anywhere.

At every phase boundary (13 per run), the runner logged:
- the current input desktop (`OpenInputDesktop`);
- the foreground PID.

All 26 boundaries show `input_desktop=Default` and `foreground_is_test=False`. The foreground PIDs were the user's own processes and never a test PID. Only PIDs are recorded, not window titles.

A preflight on wbqa confirmed the method before the full runs:
- `--smoke-launch` logged "first_frame_painted=true" on the real GPU (software=false).
- A tiny-project start, stop and close behaved correctly.

That evidence is in `evidence\probe\`.

## Procedure

Script: `scripts\run-pkg.ps1`, with tags old and then fixed.
- It runs with a dedicated APPDATA, LOCALAPPDATA and TEMP under `profile\`.
- It launches the app with `--open <copy>`, using the documented app entry point. The listener is started through the app's own Start control.

Sampling:
- `Get-Process -Id <app pid>` every ~1 s, plus about every 0.5 s while a helper runs.
- Recorded fields: working set, private bytes, cumulative CPU, handles and threads.
- Output goes to `evidence\<tag>\process.csv`: 818 samples for old, 675 for fixed.

Phases:
1. baseline, 60 s.
2. start-capture. Then the synthetic origin (`..\scripts\origin.py`) starts on 127.0.0.1:18767.
3. Three cycles of:
   - `load<c>`: `..\scripts\load.py` sends 100 req/s for 120 s through the listener at 127.0.0.1:8080, 12,000 requests;
   - `idle<c>`: 40 s.
4. stop-capture, then the origin is killed.
5. idle-after-stop, 60 s.
6. close, then the process exit and both ports are checked.
7. A fresh process reopens the grown copy:
   - reopen-idle, 30 s;
   - rows read;
   - close.

To reproduce, run `powershell -File scripts\run-pkg.ps1 [-Tags old,fixed]`, then `python -I scripts\analyse.py .`. The second command writes `evidence\phase-summary.json`.

## Results

Private and working-set columns are start / end / max of the phase, in MB. CPU is CPU-seconds consumed during the phase.

### Fixed (PID 24456, reopen PID 20024)

| phase | n | private | working set | CPU s | handles end/max | threads end/max |
|---|---|---|---|---|---|---|
| baseline | 60 | 0.8 / 48.9 / 50.4 | 2.6 / 64.2 / 65.2 | 1.41 | 1304/1311 | 26/28 |
| start-capture | 8 | 48.9 / 50.0 / 50.9 | 64.2 / 66.2 / 67.1 | 0.12 | 1317/1317 | 25/25 |
| load1 | 124 | 51.2 / 58.0 / 59.7 | 68.1 / 75.9 / 77.6 | 132.42 | 1375/1377 | 29/30 |
| idle1 | 40 | 53.5 / **52.6** / 53.5 | 71.4 / 70.5 / 71.4 | 0.62 | 1341/1341 | 29/29 |
| load2 | 123 | 52.6 / 58.8 / 58.9 | 70.5 / 77.0 / 77.1 | 132.38 | 1375/1388 | 29/29 |
| idle2 | 40 | 58.6 / **52.7** / 58.6 | 76.8 / 71.0 / 76.8 | 0.57 | 1341/1341 | 29/29 |
| load3 | 121 | 52.7 / 54.7 / 59.4 | 71.0 / 73.0 / 77.7 | 145.32 | 1342/1378 | 29/29 |
| idle3 | 40 | 52.8 / **52.6** / 52.8 | 71.1 / 70.9 / 71.1 | 0.64 | 1341/1341 | 29/29 |
| stop-capture | 6 | 52.6 / 53.2 / 53.2 | 70.9 / 71.6 / 71.6 | 0.03 | 1329/1345 | 26/29 |
| idle-after-stop | 60 | 53.2 / **52.1** / 53.2 | 71.6 / 70.6 / 71.6 | 0.75 | 1329/1329 | 27/27 |
| close | 11 | 52.1 / 48.5 / 52.4 | 70.6 / 67.0 / 70.9 | 0.03 | 1325/1333 | 27/27 |
| reopen-idle | 31 | 0.8 / 49.3 / 50.5 | 2.6 / 64.6 / 65.4 | 0.67 | 1311/1314 | 27/28 |
| reopen-close | 11 | 51.3 / 47.9 / 51.3 | 67.4 / 64.2 / 67.4 | 0.11 | 1322/1332 | 29/29 |

### Prior (PID 19400, reopen PID 19152)

| phase | n | private | working set | CPU s | handles end/max | threads end/max |
|---|---|---|---|---|---|---|
| baseline | 60 | 0.8 / 48.9 / 49.2 | 2.6 / 64.2 / 64.2 | 1.29 | 1309/1312 | 27/28 |
| start-capture | 6 | 48.8 / 49.9 / 50.9 | 64.2 / 66.2 / 67.1 | 0.06 | 1318/1318 | 25/25 |
| load1 | 121 | 50.9 / 58.8 / 62.1 | 67.8 / 76.4 / 79.2 | 135.02 | 1340/1389 | 29/30 |
| idle1 | 40 | 56.5 / **56.1** / 56.5 | 74.1 / 73.7 / 74.1 | 0.53 | 1340/1340 | 29/29 |
| load2 | 177 | 56.1 / 64.7 / 67.9 | 73.7 / 81.4 / 83.8 | 142.27 | 1371/1406 | 29/29 |
| idle2 | 40 | 60.5 / **60.1** / 60.5 | 77.2 / 76.8 / 77.2 | 0.84 | 1338/1338 | 29/29 |
| load3 | 208 | 60.1 / 74.3 / 77.8 | 76.8 / 89.1 / 92.0 | 158.04 | 1371/1376 | 30/30 |
| idle3 | 40 | 68.8 / **67.2** / 68.8 | 83.7 / 82.1 / 83.7 | 0.69 | 1334/1338 | 28/30 |
| stop-capture | 6 | 67.2 / 68.1 / 68.1 | 82.1 / 83.1 / 83.1 | 0.05 | 1326/1338 | 25/28 |
| idle-after-stop | 60 | 66.9 / **66.8** / 66.9 | 82.0 / 81.8 / 82.0 | 1.42 | 1322/1322 | 25/25 |
| close | 11 | 66.8 / 48.8 / 66.9 | 81.8 / 67.2 / 82.0 | 0.15 | 1316/1326 | 25/25 |
| reopen-idle | 32 | 0.7 / 49.5 / 50.9 | 1.9 / 64.8 / 65.6 | 0.83 | 1316/1319 | 27/28 |
| reopen-close | 17 | 50.5 / 48.1 / 50.6 | 66.5 / 64.3 / 66.7 | 0.15 | 1327/1337 | 29/29 |

### Derived comparison

| | Prior | Fixed |
|---|---|---|
| Idle-private growth, start-capture end → idle3 end, over 36,000 appends | +17.3 MB (**≈0.48 MB / 1,000 appends**), monotonic | +2.6 MB (**≈0.07 MB / 1,000**), all in cycle 1; cycles 2–3 add 0.0 |
| Retained after stop | 66.8 MB | 52.1 MB |
| Load-phase private peak | 62.1 → 67.9 → 77.8 | 59.7 → 58.9 → 59.4 |
| Achieved rate per cycle, req/s | 99.99 / 67.18 / 57.37 | 95.19 / 97.80 / 100.00 |
| Load span, s | 120.0 / 178.6 / 209.2 | 126.1 / 122.7 / 120.0 |
| Round-trip p95, ms | 568 / 1572 / 2337 | 581 / 601 / 403 |
| Schedule-lag p95, s | 7.2 / 57.4 / 92.7 | 7.2 / 8.4 / 8.3 |
| CPU per 12k appends, s | 135 / 142 / 158 | 132 / 132 / 145 |
| Handles / threads | flat (~1,320–1,400 / 25–30) | flat (same range) |
| Fresh reopen, private end | 49.5 MB | 49.3 MB |

Every load run reported 12,000 OK and 0 errors. Both sessions exited on close, with close_wait of 2 ms for prior and 0 ms for fixed. Ports 8080 and 18767 were not listening after close in both runs.

## Differences from the release-check-2 benchmark (`..\evidence\`)

| | Release check 2 | This run |
|---|---|---|
| Result | ≈3.15 MB / 1,000 appends, private 51.5 → 254.7 MB, retained at idle | see the comparison above |
| Desktop | Window on the user's default desktop, off-screen | Window on separate desktop `wbqa` |
| UIA | A UIA probe attached from the default desktop, polling continuously and interacting (filter, select, scroll) | A helper on wbqa only, one invoke per action (Start, Stop, Close, read first row); no tree polling during load or idle |
| Sampling | Probe-driven | Passive `Get-Process` by PID |

So the absolute growth rates are **not comparable**. Under the same no-UIA conditions, the prior package grows about 0.48 MB per 1,000 appends, against about 3.15 under constant UIA polling. That suggests most of the release-check slope came from accessibility-tree work driven by the probe on top of the unbounded live list. The 0.48 → 0.07 drop under identical conditions is attributable to the #26 change.

## Limits

- **Sample size.** One machine (AMD RX 6750 XT, Windows 11 Pro 26200) and one run per package. There are no repeats, so no variance estimate.
- **Shared load generator.** The load generator and origin share the machine. Schedule-lag p95 of about 7–8 s even in good cycles shows that load.py pacing (Python, one process) is itself a bottleneck. The "100 req/s" figure is the target, not a guarantee.
- **Prior-package degradation.** The prior package's throughput drop is consistent with UI-thread cost growing with the live list. I did not profile it, so it is not proven. The fixed package under identical conditions did not degrade.
- **No user interaction exercised.** There was no scroll, filter, select or detail view. AccessKit tree size under a real screen reader or UIA client was not measured in isolation.
- **Not exercised:**
  - more than 3 cycles or more than 36k appends;
  - HTTPS or larger bodies;
  - a minimised or restored window;
  - DPI changes.
- **Process scope.** Private bytes are `PrivateMemorySize64` (commit charge). GPU and driver memory outside the process is not captured.

## Remaining findings

1. **CPU cost per append is high in both builds.** About 11–12 ms of CPU per proxied request at 100 req/s, which is roughly 1.1 cores busy during load. #26 did not change this, and it is not explained here. It is the likely limit on sustained throughput and deserves a profile (render or repaint per arrival versus proxy and store work).
2. **Small first-cycle step in the fixed build.** About +2.6 MB idle-private after the first 12k appends, flat afterwards. This is consistent with allocator high-water or caches warming. It is bounded across cycles 2–3, but a longer soak (≥10 cycles) would confirm a plateau.
3. **UIA-driven growth path.** The release-check slope (≈3.15 MB/1k) was measured with a polling UIA client. The fixed build has not been re-measured under equivalent accessibility load in isolation. If accessibility clients are in scope for the MVP budget, that is a separate qualification.

## Cleanup verified

- No `workbench-desktop`, helper PowerShell or origin/load Python processes remain.
- Ports 8080 and 18767 are free.
- `runs\` is empty, and the pristine fixture hash is unchanged.
- Free disk is 10.8 GB.
- Desktop `wbqa` was only held by the runner process, which has exited.
- Original evidence directories were not modified: `..\evidence`, `..\filter-diag`, `..\mem-diag`, `..\fixture`.

## File hashes (SHA-256)

```
fdad04218a5a36817e6da9fe048a69d5c6951179d1295939fe6f478ee7909cfd scripts/Iso.cs
420a7be9f7af0fa5f255854a2ad7f9102bc2654108a8f0d3a8cb38a6d59b5095 scripts/helper.ps1
2b9c8deb100f665c2f9e0b06f98fb62f3f38056379169b36585f0ab8769aaffd scripts/run-pkg.ps1
2b688e1d87b890755af4ea7583121521eb42d893f08619f45688b71a1f62315a scripts/analyse.py
3a8bd4f589e30b9451202624b92d1fb3e737ee49940b047798c7e43b60fe77ab ../scripts/origin.py
9d7cbde666204461ac86020988f68fa734f3984628978d889fe989acb502eb10 ../scripts/load.py
a58d1e2954501fdcbaa2f4565c1c1e4224c3002796b8fb61870a3eb2935bc46f evidence/fixed/process.csv
0faf19e247ce54cccec687d1ec5e6313e662c8d047dfdebd5128d1caef80e6f0 evidence/old/process.csv
988ead605c414aaa98a981a15f7bf4f75cb3a9623d9d6f7a4f161682629633db evidence/fixed/load1.json
b3403e91993e46faae2d1c166a1f47be5622ed414a5d9988b169977f1aff23c2 evidence/fixed/load2.json
07329a14b09a20738c895ac4e4145307d015103bcb69dfaeb63d950d5e176449 evidence/fixed/load3.json
4850bee344b49ba818e39f04427438f9de2a9a34211e879dae2669e6eb6969a1 evidence/old/load1.json
dacceb652fb2cce53e70df799958e1cd3dff8115d163a6b45fe4e5c9c2a01797 evidence/old/load2.json
ffb168880435754be6cbb0df1b947bc4a5bf59c7d10af60e5bb757e7c3e47c78 evidence/old/load3.json
```
