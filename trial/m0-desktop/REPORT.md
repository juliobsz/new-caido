# M0.1 desktop trial report

Slice **M0.1 Desktop trial** from the [implementation plan](../../docs/implementation-plan.md), measured against the [M0 qualification](../../docs/specs/desktop.md#m0-qualification). Builder: Opus 5.5 (dispatch `m01-trial-36f6396-opus-01`), base `main@36f6396`.

**Code revision measured:** `0565ebf5ecf7e9134b9ef31063c249c7cf04570f`. Commits after it add only this report and evidence files.

**Stack:** GPUI Kit `=0.12.0`, which pins GPUI as `gpui-pre =0.3.15` and `gpui_platform =0.3.15`, with AccessKit 0.25 and `accesskit_windows` 0.35. Rust 1.100.1. All runs use release builds.

## Recommendation

**Adopt GPUI for M0.2 on Windows. On macOS and Linux, adoption depends on reference-hardware runs that are still missing.** On a physical Windows machine every proposed target passed with a large margin. On hosted macOS and Linux VMs the same binary built, opened its window through the normal entry point and passed every functional check. Those VMs are not reference machines, so the measured timings say nothing about real macOS or Linux hardware. Nothing measured so far calls for a renderer revisit. The maintainer makes the adopt/revisit decision in [ADR 0001](../../docs/adr/0001-desktop-first.md).

## Machines

| Label | OS and build | CPU, memory | GPU, renderer | Display |
| --- | --- | --- | --- | --- |
| Windows reference | Windows 11 Pro 10.0.26200, x86_64 | AMD Ryzen 5 5600 6C/12T, 24 GiB | AMD Radeon RX 6750 XT, driver 32.0.21045.29003, Direct3D 11 + DirectComposition | 1920×1080 at 180 Hz, scale 1.0 |
| macOS runner | GitHub `macos-15` image 20261130.0572.1, arm64 VM, Xcode 16.4 | Apple M1 (Virtual), 3 vCPU, 7 GiB | Paravirtual Metal. GPUI does not report a GPU name on macOS. | Virtual display, scale 1.0, 60 Hz |
| Linux runner | GitHub `ubuntu-24.04` image 20261129.29.1, x86_64, Xvfb X11 | AMD EPYC 7763, 2 vCPU, 7.7 GiB | llvmpipe (Mesa 25.2.8, LLVM 20.1.2) software Vulkan. GPUI reports `software_emulated=true`. | Xvfb 1920×1080×24, scale 1.0 |
| Windows runner | GitHub `windows-2025` image 20261129.326.1, x86_64 | AMD EPYC 9V45, 2 vCPU, 8 GiB | Microsoft Basic Render Driver (WARP, CPU). GPUI reports `software_emulated=false`. | Hyper-V virtual display, scale 1.0 |

## Ten-minute qualification

Each run uses the deterministic fixture (seed `0x4d302e3154524941`, 100,000 summaries, a 16 MiB binary body and a 4 MiB single-line text body). It appends 100 summaries per second for 600 s while the driver scrolls, selects, filters, switches hex/text and jumps inside large bodies. Fixture generation finishes before the window opens. The runner columns are filled from the run on the same code revision, listed under [evidence](#evidence).

Timings are in milliseconds and given as p95 (sample count). The proposed targets come from the desktop spec.

| Measure | Target | Windows reference | macOS runner | Linux runner | Windows runner |
| --- | --- | --- | --- | --- | --- |
| Selection → headers rendered | — | 5.3 (541) | 22.1 (539) | 34.2 (538) | 32.1 (539) |
| Selection → first body window rendered, all bodies | < 150 | **9.7** (541) | 23.4 (539) | 36.1 (538) | 47.8 (539) |
| … 16 MiB and 4 MiB bodies only | < 150 | **11.7** (111) | 25.5 (111) | 50.2 (111) | 48.1 (111) |
| Scroll frame interval | < 33 | **6.1** (49,384) | 19.9 (16,449) | 48.0 (5,780) | 60.8 (6,960) |
| Scroll frame CPU, render to end of paint | — | 3.7 | 6.0 | 3.4 | 2.7 |
| Filter submit → first page rendered | < 250 | **5.3** (51) | 20.1 (51) | 35.2 (51) | 32.0 (51) |
| Cold start → first render, one sample | recorded | 121 | 2,222 | 3,146 | 273.7 |
| Resident memory: start / max / after 15 s idle (MiB) | recorded | 54.7 / 66.8 / 63.4 | 53.5 / 78.8 / 78.8 | 171.9 / 201.9 / 200.2 | 50.7 / 60.7 / 31.6 |

On the Windows reference machine, the p99 values were 11.7 ms for body selection, 6.9 ms for scroll interval and 5.9 ms for filter. The worst single frame interval was 14.3 ms.

The Linux and Windows runners render in software (llvmpipe and WARP) on 2 vCPUs. Their 48–61 ms scroll intervals come from presentation: frame CPU time stays at 2.7–3.4 ms. The macOS VM presents at 60 Hz and meets the scroll target. Cold start on the macOS and Linux VMs took 2.2–3.1 s, a single sample each. Reference hardware should show whether that is first-launch pipeline compilation or VM overhead. Linux RSS includes the llvmpipe rasterizer.

Every run checks the following automatically:

| Check | Windows reference | Runners |
| --- | --- | --- |
| History never holds all rows: at most 2,048 summaries resident (16 pages × 128) | pass, max 2,048 | pass on all three; max 1,152–1,664 |
| Repeated selection does not retain bodies: at most one 256 KiB window held | pass, 111 large-body selections | pass on all three, 111 large-body selections each |
| Queued read bytes return to zero at idle | pass | pass on all three |
| Clipboard fidelity: two hex rows with 16 NUL, 8 0xFF and 8 random bytes copied through the selection path, read back and parsed | pass | pass on all three |
| Resize: content size shrinks to 900×600 and restores | pass | pass on all three |
| Body read from disk matches the generator | pass | pass on all three |

## Keyboard, screen reader, HiDPI

| Item | Status |
| --- | --- |
| Keyboard-only history → detail path (Windows) | **Measured.** [`windows-keyboard-uia-smoke.ps1`](scripts/windows-keyboard-uia-smoke.ps1) sends real keystrokes. Ctrl+L focuses the filter, typing and Enter apply `status:404`, and an invalid term shows an in-place error. Tab moves to history, arrow keys select, Ctrl+2 moves to the detail, Shift+Down and Ctrl+C copy 32 bytes as hex, Ctrl+T switches to text, and Shift+Tab returns focus to the selected row. This passed on the reference machine and the Windows runner. |
| Windows accessibility tree (UI Automation) | **Measured.** The window exposes named roles: Edit for the filter with its value, List for history and ListItem rows with full exchange labels, a Status for the filter error, and Document for the detail. The selected exchange is reported as both selected and focused, and the hex cursor row is the focused item. |
| Narrator speech | **Not verified.** UI Automation is the interface Narrator reads, but no one listened to Narrator announcements. |
| macOS VoiceOver, Linux Orca/AT-SPI | **Not verified.** AccessKit adapters are compiled in, but no screen reader was run. |
| Keyboard-only on macOS and Linux | **Partly verified.** The same actions ran through the automated driver. Real keystrokes were not injected. |
| HiDPI | **Not verified.** Every run used scale 1.0. Running at 150% on Windows, Retina on macOS and fractional scaling on Wayland is still required. |
| Wayland | **Not verified.** The trial enables the `x11` feature only, and Linux ran under Xvfb. |

## Findings

1. **AccessKit's Windows adapter does not expose selection on table rows.** The adapter source says `TODO: tables (#29)`, so a `Role::Row` with `aria_selected` was never reported as selected. The trial models history and hex rows as a listbox of options with `aria_active_descendant`, and UI Automation then reports the selected row correctly. M0.2 should keep that model until AccessKit supports grids.
2. **GPUI reports Windows WARP as `software_emulated=false`.** On the Windows runner the Microsoft Basic Render Driver ran on the CPU. A software-rendering fallback needs its own detection.
3. **Software renderers miss the frame target on 2-vCPU VMs.** This is expected behavior for the VMs. It does not reflect on GPUI.
4. **An earlier reference run at `4f80e68`** recorded one 1.13 s frame-build outlier and RSS growth to 94 MiB. Neither repeated at `0565ebf`, where the maximum frame interval was 14 ms and RSS levelled off near 64 MiB. The cause is unknown. The per-frame timeline needed to attribute it belongs in M0.2 regression tooling.
5. **Fixed during the trial.** Cancelled body reads did not release their queued-byte accounting, which caused a false non-zero idle queue. Resize checks compared outer bounds, which include the 28 px macOS title bar. The status line read process memory on every render, which on Linux added about 8.6 ms per frame by parsing `/proc/self/smaps`.
6. **GPUI Kit components were not exercised.** The trial uses GPUI Kit's window root and initialization with a GPUI `uniform_list` and a minimal custom filter field. That field handles neither IME nor selection. Kit Table, Input and Dock remain unqualified for M0.2.
7. **Small bodies are generated on read.** Only the 16 MiB and 4 MiB bodies are read from disk. The large-body timings above are disk-backed.

## Packaging blockers

| Platform | Blocker or open item |
| --- | --- |
| All | No license, dependency notice bundle or signing/distribution decision. The plan already requires these before public builds. |
| Windows | The 12.2 MiB executable is unsigned. It imports `VCRUNTIME140.dll`, so ship the VC++ redistributable or link the CRT statically. It also imports the system `icuuc.dll` (Windows 10 1903 or later) and needs Direct3D 11. There is no installer. |
| macOS | The 13.5 MiB binary is unsigned and not notarized, and there is no `.app` bundle or Info.plist. Building needs the Metal shader compiler. Xcode 16.4 on the runner includes it. Newer Xcode releases may need `xcodebuild -downloadComponent MetalToolchain`, or GPUI's `runtime_shaders` feature. |
| Linux | The binary is 270 MB with `debug = "line-tables-only"`, so strip it or split debug info. Runtime needs libxkbcommon(-x11), libxcb, fontconfig/freetype and a Vulkan loader with a driver. Wayland support is not enabled in the trial. There is no package format yet. |

## Remaining M0.1 acceptance items

- Ten-minute runs on recorded **reference hardware for macOS and Linux**. Runner VMs only qualify build and launch.
- Screen reader use on each OS: Narrator, VoiceOver, Orca.
- HiDPI and fractional scaling on each OS, plus a Wayland session on Linux.
- The maintainer's adopt/revisit decision recorded in ADR 0001.

## Evidence

| File | Source |
| --- | --- |
| [`evidence/windows-reference/qualification.json`](evidence/windows-reference/qualification.json) | Windows reference machine, revision `0565ebf`, 600 s |
| [`evidence/windows-reference/keyboard-uia-smoke.json`](evidence/windows-reference/keyboard-uia-smoke.json) | Windows reference machine, revision `0565ebf` |
| `evidence/runners/<os>/` | GitHub Actions run [48163923319](https://github.com/juliobsz/new-caido/actions/runs/48163923319) on `0565ebf`, 600 s each |

Reproduce with the commands in the [README](README.md).
