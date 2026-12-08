# 0001. Ship a native desktop application first

**Status** — Desktop-first direction agreed. GPUI adoption is subject to the M0 desktop trial.

The everyday interaction is selecting traffic in a live history and inspecting bytes, often with two views open. A browser client at launch would give the team a second interaction environment to qualify before this workflow is proven.

Ship one Rust executable. Use GPUI with GPUI Kit for windows, focus, tables and docking. Start with a Cargo workspace containing a headless library (`workbench-core`) and the executable (`workbench-desktop`). The desktop owns the GPUI event loop. The library owns project operations and capture on Tokio. Communicate through typed Rust calls, bounded notifications and cancellable reads. Use ordinary modules inside each crate until an independent build target needs its own crate.

A Tauri shell around a shared web client would be attractive if full browser parity became a launch requirement. A daemon from day one would support independent lifetimes but would also require service installation, reconnect handling and API compatibility for the first local session.

The library must support opening a project, reading history and exporting data in a test process with no window. A future CLI can call those operations directly. Revisit a service only for unattended capture or multiple clients. Revisit the renderer if the M0 trial fails on a target desktop or a shared web interface becomes a release requirement. Keep UI types out of project files and public extension contributions.

GPUI currently documents breaking changes before 1.0. Pin compatible GPUI and kit revisions together and keep the workspace lockfile. [Upstream GPUI](https://github.com/zed-industries/zed/blob/main/crates/gpui/README.md) · [GPUI Kit](https://github.com/longbridge/gpui-kit)
