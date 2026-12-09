# 0001. Ship a native desktop application first

**Status** — Accepted. After the M0 desktop trial, pinned GPUI and GPUI Kit are adopted for the M0.2 build baseline.

**M0 decision.** Pin GPUI Kit `=0.12.0`, which pins GPUI as `gpui-pre =0.3.15`, and keep the lockfile. The [trial report](../../trial/m0-desktop/REPORT.md) records the evidence:
- **Physical Windows machine:** every proposed budget passed.
- **Hosted macOS VM:** the budgets passed, but the run appended rows at 63% of the 100/s target load.
- **Software-rendered Linux and Windows VMs:** these missed the scroll budget. Those timings apply only to the environments measured.

Keyboard and screen-reader results:
- On Linux, Orca voiced the history-to-detail keyboard path.
- On Windows, screen-reader focus was intermittent. NVDA voiced the path in one of three hosted runs.
- On the hosted macOS runner, VoiceOver did not follow focus inside the window.
- macOS HiDPI could not be tested because the runner offered no scaled display mode.

The suspected causes in the report remain hypotheses. This decision does not extend any release support claim. Revisit the renderer if the keyboard and screen-reader path cannot meet the release contract on a target desktop.

The everyday interaction is selecting traffic in a live history and inspecting bytes, often with two views open. A browser client at launch would give the team a second interaction environment to qualify before this workflow is proven.

Ship one Rust executable. Use GPUI with GPUI Kit for windows, focus, tables and docking. Start with a Cargo workspace containing a headless library (`workbench-core`) and the executable (`workbench-desktop`). The desktop owns the GPUI event loop. The library owns project operations and capture on Tokio. Communicate through typed Rust calls, bounded notifications and cancellable reads. Use ordinary modules inside each crate until an independent build target needs its own crate.

A Tauri shell around a shared web client would be attractive if full browser parity became a launch requirement. A daemon from day one would support independent lifetimes but would also require service installation, reconnect handling and API compatibility for the first local session.

The library must support opening a project, reading history and exporting data in a test process with no window. A future CLI can call those operations directly. Revisit a service only for unattended capture or multiple clients. Revisit the renderer if the M0 trial fails on a target desktop or a shared web interface becomes a release requirement. Keep UI types out of project files and public extension contributions.

GPUI currently documents breaking changes before 1.0. Pin compatible GPUI and kit revisions together and keep the workspace lockfile. [Upstream GPUI](https://github.com/zed-industries/zed/blob/main/crates/gpui/README.md) · [GPUI Kit](https://github.com/longbridge/gpui-kit)
