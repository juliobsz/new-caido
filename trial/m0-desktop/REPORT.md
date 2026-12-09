# M0.1 desktop trial report

Slice **M0.1 Desktop trial** from the [implementation plan](../../docs/implementation-plan.md), measured against the [M0 qualification](../../docs/specs/desktop.md#m0-qualification). Builder: Opus 5.5 (dispatch `m01-trial-36f6396-opus-01`), base `main@36f6396`.

**Measured code:** Every 600 s run and every interaction run below used a binary built from the M0.1 trial crate at commit `0565ebf5ecf7e9134b9ef31063c249c7cf04570f` (`trial/m0-desktop/src`, `Cargo.toml` and `Cargo.lock`, preserved in Git history at merge commit `47bee6d`). In M0.2, the throwaway trial crate, interaction scripts and `M0.1 desktop trial` / `M0.1 interaction evidence` workflows were retired; this report and [`evidence/`](evidence) remain as [ADR 0001](../../docs/adr/0001-desktop-first.md) evidence, and the deterministic synthetic fixture was carried forward into [`crates/workbench-core/src/fixture.rs`](../../crates/workbench-core/src/fixture.rs).

**Stack:** GPUI Kit `=0.12.0`, which pins GPUI as `gpui-pre =0.3.15` and `gpui_platform =0.3.15`, with AccessKit 0.25, `accesskit_windows` 0.35 and `accesskit_macos` 0.27. Rust 1.100.1. All runs use release builds.

## Summary

The evidence falls into three kinds, kept separate below:

- **Host performance.** On the physical Windows machine every proposed budget passed with a wide margin, at the full target append rate. On the hosted macOS VM, which presents through paravirtual Metal, they also pass. That run appended rows at only 63% of the 100/s target, so it is weaker evidence for the budgets under the target load. The Linux and Windows VMs render in software and miss the scroll budget there. Each figure applies only to its recorded environment and append rate.
- **Functional results.**
  - All four environments pass bounded history, body release, read-queue drain, clipboard fidelity and resize.
  - Real screen readers voiced the history-to-detail keyboard path through Orca on Linux and, in one of three runs, NVDA on Windows.
  - The real window reported scale 1.5 and 2.0 on Linux, and 1.0, 1.5 and 1.75 on Windows. At Windows 1.75 the 900×600 resize check failed: the height was clamped to 596.57 logical px.
- **Gaps.**
  - On the hosted macOS runner, VoiceOver ran but did not follow focus inside the window.
  - Windows screen-reader focus is intermittent.
  - macOS HiDPI was unavailable on the hosted runner.
  - Wayland was not exercised.

**Decision (main):** adopt pinned GPUI and GPUI Kit for the M0.2 build baseline, recorded in [ADR 0001](../../docs/adr/0001-desktop-first.md). The decision does not extend any release support claim. Revisit the renderer if the keyboard and screen-reader path cannot meet the release contract on a target desktop.

## Machines

| Label | OS and build | CPU, memory | GPU, renderer | Display |
| --- | --- | --- | --- | --- |
| Windows reference | Windows 11 Pro 10.0.26200, x86_64 | AMD Ryzen 5 5600 6C/12T, 24 GiB | AMD Radeon RX 6750 XT, driver 32.0.21045.29003, Direct3D 11 + DirectComposition | 1920×1080 at 180 Hz, scale 1.0 |
| macOS runner | GitHub `macos-15` image 20261130.0572.1, arm64 VM, Xcode 16.4 | Apple M1 (Virtual), 3 vCPU, 7 GiB | Paravirtual Metal. GPUI does not report a GPU name on macOS. | Virtual display, scale 1.0, 60 Hz |
| Linux runner | GitHub `ubuntu-24.04` image 20261129.29.1, x86_64, Xvfb X11 | AMD EPYC 9V45, 2 vCPU, 7.7 GiB | llvmpipe (Mesa 25.2.8, LLVM 20.1.2) software Vulkan. GPUI reports `software_emulated=true`. | Xvfb 1920×1080×24, scale 1.0 |
| Windows runner | GitHub `windows-2025` image (`win25-vs2026`) 20261129.326.1, x86_64 | Intel Xeon Platinum 8573C, 2 vCPU, 8.0 GiB | Microsoft Basic Render Driver (WARP, CPU). GPUI reports `software_emulated=false`. | Microsoft Hyper-V Video. The 600 s run used scale 1.0. Its screen resolution was not recorded, and the window was limited to 1024×720 logical px. The scaling run set 1920×1080 and used scale 1.0, 1.5 and 1.75. |

The runner rows come from each job's `runner.txt` and `qualification.json` in run [48163923319](https://github.com/juliobsz/new-caido/actions/runs/48163923319). Memory is total RAM: 7,516,192,768 bytes on macOS, 7.7 GiB from `free -h` on Linux and 8,584,425,472 bytes on Windows. The interaction runs used separate hosted sessions whose CPU model was not recorded.

## Ten-minute qualification

Each run uses the deterministic fixture (seed `0x4d302e3154524941`, 100,000 summaries, a 16 MiB binary body and a 4 MiB single-line text body). The driver targets 100 appended summaries per second for 600 s while it scrolls, selects, filters, switches hex/text and jumps inside large bodies. The achieved append rate differs per environment, as listed under [append load](#append-load). Fixture preparation finishes before the window opens. It is outside every interaction interval but inside cold start. The runner columns are filled from the run on the same code revision, listed under [evidence](#evidence).

Timings are in milliseconds and given as p95 (sample count). The proposed targets come from the desktop spec.

| Measure | Target | Windows reference | macOS runner | Linux runner | Windows runner |
| --- | --- | --- | --- | --- | --- |
| Selection → headers rendered | — | 5.3 (541) | 22.1 (539) | 34.2 (538) | 32.1 (539) |
| Selection → first body window rendered, all bodies | < 150 | **9.7** (541) | 23.4 (539) | 36.1 (538) | 47.8 (539) |
| … 16 MiB and 4 MiB bodies only | < 150 | **11.7** (111) | 25.5 (111) | 50.2 (111) | 48.1 (111) |
| Scroll frame interval | < 33 | **6.1** (49,384) | 19.9 (16,449) | 48.0 (5,780) | 60.8 (6,960) |
| Scroll frame CPU, render to end of paint | — | 3.7 | 6.0 | 3.4 | 2.7 |
| Filter submit → first page rendered | < 250 | **5.3** (51) | 20.1 (51) | 35.2 (51) | 32.0 (51) |
| Cold start → first render, one sample, includes fixture preparation | recorded | 121 | 2,222 | 3,146 | 273.7 |
| … of which fixture preparation: bodies + 100k-row index | recorded | 0.7 + 0.7, reused | 53.7 + 1.0, generated | 200.5 + 0.6, generated | 165.7 + 0.6, generated |
| Resident memory: start / max / after 15 s idle (MiB) | recorded | 54.7 / 66.8 / 63.4 | 53.5 / 78.8 / 78.8 | 171.9 / 201.9 / 200.2 | 50.7 / 60.7 / 31.6 |

On the Windows reference machine, the p99 values were 11.7 ms for body selection, 6.9 ms for scroll interval and 5.9 ms for filter. The worst single frame interval was 14.3 ms.

The Linux and Windows runners render in software (llvmpipe and WARP) on 2 vCPUs. Their 48–61 ms scroll intervals come from presentation: frame CPU time stays at 2.7–3.4 ms. The macOS VM presents at 60 Hz and meets the scroll target. Linux RSS includes the llvmpipe rasterizer.

Cold start runs from the start of `main` to the first rendered frame, so it includes fixture preparation (`fixture_prepare` in each report). The runners generated the two large bodies in a fresh temp directory. The reference machine reused bodies left by an earlier run. Preparation accounts for about 0.2 s or less of any sample. Cold start on the macOS and Linux VMs still took 2.2–3.1 s, a single sample each. Reference hardware should show whether that is first-launch pipeline compilation or VM overhead.

### Append load

Each run targets 100 appended summaries per second (`append_rate_per_s` in the report). The achieved count is `appended_rows`.

| Environment | Appended rows in 600 s | Effective rate | Share of target |
| --- | --- | --- | --- |
| Windows reference | 59,880 | 99.8/s | 100% |
| macOS runner | 37,890 | 63.2/s | 63% |
| Linux runner | 59,140 | 98.6/s | 99% |
| Windows runner | 54,510 | 90.9/s | 91% |

The budget results above hold at the rate each environment achieved. The reference and Linux runs ran at the target load. The Windows runner ran slightly below it. The macOS run ran well below it, so its passing budgets do not show that the macOS VM meets them at 100/s.

Every run checks the following automatically:

| Check | Windows reference | Runners |
| --- | --- | --- |
| History never holds all rows: at most 2,048 summaries resident (16 pages × 128) | pass, max 2,048 | pass on all three; max 1,152–1,664 |
| Repeated selection does not retain bodies: at most one 256 KiB window held | pass, 111 large-body selections | pass on all three, 111 large-body selections each |
| Queued read bytes return to zero at idle | pass | pass on all three |
| Clipboard fidelity: two hex rows with 16 NUL, 8 0xFF and 8 random bytes copied through the selection path, read back and parsed | pass | pass on all three |
| Resize: content size shrinks to 900×600 and restores | pass | pass on all three at scale 1.0. The separate Windows scaling run failed the shrink at 1.75. |
| Body read from disk matches the generator | pass | pass on all three |

## Keyboard, screen readers and scaling

Interaction runs happened on disposable GitHub-hosted runner sessions, so scale and accessibility settings never touched a developer desktop. The keystrokes were real OS input events sent to the real window: XTEST via `xdotool` on Linux, `SendInput` via `SendKeys` on Windows, and System Events key codes via Guidepup on macOS. They are synthetic in the sense that no physical keyboard was pressed.

Three kinds of evidence are kept distinct. **Reader output** is text a running screen reader logged as spoken. The **accessibility tree** is what the platform API reports when queried. **Not verified** means nothing observed.

| Platform | Keyboard path into the real window | Screen reader | Scaling in the real window |
| --- | --- | --- | --- |
| Linux (Ubuntu 24.04 runner, Xvfb + openbox, X11) | **Works.** Ctrl+L, typing, Enter, Tab, Down x3, Ctrl+2, Shift+Down, Ctrl+C, Ctrl+T and Shift+Tab all took effect. The clipboard received 32 hex bytes. | **Orca output, reproduced in two runs.** Its debug log records `SPEECH OUTPUT` for: the window title; "History filter entry"; each typed key; "Exchange history List with 35 items"; each selected exchange ("Exchange 15, POST ..., status 404 Not Found, 3806 bytes"); "Exchange detail document frame"; "Body hex rows"; both hex rows; "Text page tab"; the decoded text row; and the selected exchange again after Shift+Tab. | **Measured.** At `Xft.dpi` 96, 144 and 192, GPUI reported scale 1.0, 1.5 and 2.0. Screenshots are committed for 1.5 and 2.0. The window was clamped to the 1920x1080 screen, giving 1279x703 and 959x528 logical px. Resize passed at every scale. |
| Windows (Server 2025 runner, WARP) | **Works.** It is the same path as the reference machine, which also passes, and it ran unaided, under NVDA and under Narrator. | **NVDA 2026.3 output in one of three runs.** In that run NVDA logged: "Exchange history list", "History filter edit", the typed filter, "Exchange 1/3/15 ...", "Exchange detail document", "Body hex rows list", both hex rows, the decoded text, and the exchange again after Shift+Tab. In the other two runs NVDA spoke only the window title. Its debug log shows it classified `Zed::Window` as a native UIA window and received no UI Automation focus-changed events from inside the window. **Narrator** ran, but it has no transcript interface, so there is no reader output. While it ran, 5 focus events were recorded, then Ctrl+C failed to copy. | **Measured.** After raising the virtual display to 1920x1080, live DPI-override steps +0, +2 and +4 gave GPUI scale 1.0, 1.5 and 1.75 in the real window. Screenshots are committed for 1.5 and 1.75. Logical window sizes were 1400x900, 1280x672 and 1097x569. At 1.75 the shrink to 900x600 failed: the window reported 900x596.57, so the height was clamped. The script raises the resolution first because Windows limits scale choices at 1024x768. |
| Windows (reference machine) | **Works.** The keyboard smoke passes. | **Accessibility tree only.** No screen reader was run on the developer desktop. A UI Automation focus-changed listener, the same event stream NVDA and Narrator follow, recorded 9 events in order: filter, history, Exchange 1, 3, 15, two hex rows, the text row, and Exchange 15 again. | **Not verified.** Changing the scale would alter the developer desktop. The runner results stand in for it. |
| macOS (macos-15 runner, M1 VM) | **Keystrokes reach the app.** The clipboard received exchange 15's hex bytes. | **VoiceOver ran (Guidepup 0.40.0, setup 0.29.3).** It announced "application HTTP inspection workbench - M0.1 trial window Project and listener toolbar item palette has keyboard focus". After that, its cursor stayed on the toolbar for the whole path, in two runs, and also after switching to Finder and back. The macOS accessibility API reported the **window** as `AXFocusedUIElement` after every key. | **Blocked.** The VM's only display offers 12 modes, none scaled, according to displayplacer. Scale stayed 1.0. |
| Linux Wayland | **Not verified.** | **Not verified.** | **Not verified.** The trial enables only GPUI's `x11` feature. The spec does not require every Linux backend. |

## Findings

1. **AccessKit's Windows adapter does not expose selection on table rows.** The adapter source says `TODO: tables (#29)`, so a `Role::Row` with `aria_selected` was never reported as selected. The trial models history and hex rows as a listbox of options with `aria_active_descendant`. UI Automation, NVDA and Orca then report and voice the selected row. Orca says "List with 35 items" because it counts realized rows, not the virtual total.
2. **Windows screen-reader focus is intermittent.** NVDA voiced the path in one hosted runner session out of three. In the silent sessions, NVDA's debug log shows no UI Automation focus-changed events from inside the window, although polled focus was correct. The reference machine produced the events. *Hypothesis, not demonstrated:* GPUI seeds AccessKit's window-focus state once, in `a11y_init`, and later updates it only on `WM_ACTIVATE`. A race between activation and adapter creation would leave the window marked unfocused.
3. **macOS VoiceOver did not follow focus inside the window on the hosted runner.** The macOS accessibility API reported the window as the focused element at every step, before and after re-activating it. Whether GPUI's macOS integration or the VM causes this is undetermined.
4. **GPUI reports Windows WARP as `software_emulated=false`.** On the Windows runner the Microsoft Basic Render Driver ran on the CPU. A software-rendering fallback needs its own detection.
5. **Software renderers miss the frame target on 2-vCPU VMs.** This is expected behavior for the VMs. It does not reflect on GPUI.
6. **At Windows 1.75 the window could not shrink to 900×600 logical px.** It reported 900×596.57, and the restore to 1097×569 passed. The cause is not established.
7. **The trial's history columns do not fit narrow logical widths.** At 2x on a 1920 px screen (about 960 logical px), the fixed-width "Status" header wraps and long paths overlap the status and size columns. The cause is the trial's fixed column widths, not a scaling defect. Text and layout scale correctly.
8. **Status messages are not announced.** "Copied bytes ..." changes a Status element, but neither Orca nor NVDA voiced it. A live-region or notification announcement is needed.
9. **An earlier reference run at `4f80e68`** recorded one 1.13 s frame-build outlier and RSS growth to 94 MiB. Neither repeated at `0565ebf`, where the maximum frame interval was 14 ms and RSS levelled off near 64 MiB. The cause is unknown.
10. **Fixed during the trial.** Cancelled body reads did not release their queued-byte accounting. Resize checks compared outer bounds, which include the macOS title bar. The status line read process memory on every render, which cost about 8.6 ms per frame on Linux.
11. **GPUI Kit components were not exercised.** The trial uses GPUI Kit's window root and initialization with a GPUI `uniform_list` and a minimal custom filter field. That field handles neither IME nor selection.
12. **Small bodies are generated on read.** Only the 16 MiB and 4 MiB bodies are read from disk.

## Packaging blockers

| Platform | Blocker or open item |
| --- | --- |
| All | No license, dependency notice bundle or signing/distribution decision. The plan already requires these before public builds. |
| Windows | The 12.2 MiB executable is unsigned. It imports `VCRUNTIME140.dll`, so ship the VC++ redistributable or link the CRT statically. It also imports the system `icuuc.dll` (Windows 10 1903 or later) and needs Direct3D 11. There is no installer. |
| macOS | The 13.5 MiB binary is unsigned and not notarized, and there is no `.app` bundle or Info.plist. Building needs the Metal shader compiler. Xcode 16.4 on the runner includes it. Newer Xcode releases may need `xcodebuild -downloadComponent MetalToolchain`, or GPUI's `runtime_shaders` feature. |
| Linux | The binary is 270 MB with `debug = "line-tables-only"`, so strip it or split debug info. Runtime needs libxkbcommon(-x11), libxcb, fontconfig/freetype and a Vulkan loader with a driver. Wayland support is not enabled in the trial. There is no package format yet. |

## Open items

These remain open after the adoption decision. They carry into the release accessibility contract and do not gate M0.2.

- **macOS screen reader focus (Finding 3).** Attributing it needs either a run of GPUI's own `a11y` example on the same runner or a physical Mac. Both are outside what this trial can change.
- **Windows intermittent focus (Finding 2).** The cause is a hypothesis. Confirm it before choosing an upstream report or an M0.2 workaround.
- **macOS HiDPI.** The hosted VM exposes no scaled display mode. It needs a Retina display or a virtual-display tool on a host that permits one.
- **Wayland and fractional scaling on Linux.** These are optional for M0.
- **Narrator speech.** Narrator offers no transcript, so its speech is unverifiable without a listener.

## Evidence

| File | Source |
| --- | --- |
| [`evidence/windows-reference/qualification.json`](evidence/windows-reference/qualification.json) | Windows reference machine, code `0565ebf`, 600 s |
| [`evidence/windows-reference/keyboard-uia-smoke.json`](evidence/windows-reference/keyboard-uia-smoke.json) | Windows reference machine, code `0565ebf`, with the UI Automation focus-event log |
| `evidence/runners/<os>/` | GitHub Actions run [48163923319](https://github.com/juliobsz/new-caido/actions/runs/48163923319) on `0565ebf`, 600 s each |
| [`evidence/interaction/linux/`](evidence/interaction/linux) | Run [48185143039](https://github.com/juliobsz/new-caido/actions/runs/48185143039) at `c3eddc6`, code `0565ebf`: Orca speech, steps, scaled screenshots and scale reports |
| [`evidence/interaction/windows/`](evidence/interaction/windows) | The same run: NVDA speech, NVDA and Narrator smoke results, scale screenshots and reports. Also an excerpt of a silent NVDA run, [48177532941](https://github.com/juliobsz/new-caido/actions/runs/48177532941). |
| [`evidence/interaction/macos/`](evidence/interaction/macos) | Run [48188271494](https://github.com/juliobsz/new-caido/actions/runs/48188271494) at `a705aff`, code `0565ebf`: VoiceOver phrases with AX focus per step, and display modes |

The retired M0.1 trial crate, interaction scripts (`linux-orca-hidpi.sh`, `windows-nvda-hidpi.ps1`, `windows-keyboard-uia-smoke.ps1`, `macos-voiceover.mjs`, `macos-hidpi.sh`) and trial workflows remain in Git history at `47bee6d` (measured source `0565ebf`). The deterministic release fixture is maintained in [`crates/workbench-core/src/fixture.rs`](../../crates/workbench-core/src/fixture.rs).
