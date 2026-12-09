<img src="assets/icon.svg" width="64" height="64" alt="">

# HTTP inspection workbench

A desktop-first HTTP inspection workbench planned for open-source release. The repository uses a temporary name while the project is in design. See the [project naming context](CONTEXT.md). The first release is a native Rust application built with GPUI.

Start with the [implementation plan](docs/implementation-plan.md) for delivery order and release criteria. The [original feature inventory](docs/features.md) records the product vision. The [scope map](docs/scope.md) shows where each feature fits, including work beyond the first release.

The [MVP PR automation](docs/pr-automation.md) defines how Gemini or Opus builds a slice and how Grok hands its PR to a T3 review and fix thread.

## Development

The root Cargo workspace contains two crates:

- `crates/workbench-core` — headless core library (no GUI or display dependency).
- `crates/workbench-desktop` — native GPUI desktop shell pinned to `gpui-kit =0.12.0` (`gpui-pre 0.3.15`) per [ADR 0001](docs/adr/0001-desktop-first.md).

The Rust toolchain is pinned to `1.100.1` in `rust-toolchain.toml` with a committed root `Cargo.lock`. On Linux, install the X11, fontconfig and Vulkan packages listed in [`.github/workflows/ci.yml`](.github/workflows/ci.yml). On macOS, Xcode with the Metal shader compiler is required.

```sh
# Headless core tests (no display required)
cargo test -p workbench-core --locked

# Formatting, lint and workspace tests
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked

# Launch the desktop window through its normal bootstrap
cargo run --locked -p workbench-desktop

# Non-interactive window launch smoke (opens the real window, paints first frame, exits 0)
cargo run --locked -p workbench-desktop -- --smoke-launch
```

Platform limitations recorded in [ADR 0001](docs/adr/0001-desktop-first.md) remain in effect (Linux enables X11 only with Wayland unverified; Windows intermittent screen-reader focus and macOS VoiceOver focus/HiDPI remain open items). The M0.1 desktop trial under [`trial/m0-desktop`](trial/m0-desktop/REPORT.md) (measured source `0565ebf` and its separate lockfile) is excluded from the root workspace so its fixture and evidence stay reproducible for M4 release regression checks.

Created in [T3 Code](https://t3.codes).
