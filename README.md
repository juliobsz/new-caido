<img src="assets/icon.svg" width="64" height="64" alt="">

# HTTP inspection workbench

A desktop-first HTTP inspection workbench planned for open-source release. The repository uses a temporary name while the project is in design. See the [project naming context](CONTEXT.md). The first release is a native Rust application built with GPUI.

Start with the [implementation plan](docs/implementation-plan.md) for delivery order and release criteria. The [original feature inventory](docs/features.md) records the product vision. The [scope map](docs/scope.md) shows where each feature fits, including work beyond the first release.

The [MVP PR automation](docs/pr-automation.md) defines how Gemini or Opus builds a slice and how Grok hands its PR to a T3 review and fix thread.

## Development

The root Cargo workspace contains two crates:

- `crates/workbench-core` — headless core library (no GUI or display dependency), including the deterministic synthetic release fixture (`workbench_core::fixture`) carried forward from M0.1 for release regression checks.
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

# Create, then reopen, a project through the desktop path (exits 1 if the action fails)
cargo run --locked -p workbench-desktop -- --smoke-launch --create /tmp/demo.wbproj
cargo run --locked -p workbench-desktop -- --smoke-launch --open /tmp/demo.wbproj
```

### Local projects

A project is one SQLite database (schema v1, see [ADR 0002](docs/adr/0002-local-projects.md) and the [projects spec](docs/specs/projects.md)). In the desktop window use **New…** (Ctrl+N), **Open…** (Ctrl+O) and **Close** (Ctrl+Shift+W); the status bar reports the result or the reason for a refusal.

- **Plaintext.** The project file is not encrypted. Captures stored in later releases can include credentials, cookies and other secrets, so treat project files and their backups as sensitive.
- **Files.** Next to `name.wbproj` you may see SQLite's `name.wbproj-wal` and `name.wbproj-shm` while it is open, and a persistent `name.wbproj.lock`. Keep them together; never copy or delete the `-wal` file of a project that is open or was not closed cleanly, because it can hold committed data.
- **One writer.** Opening takes an exclusive OS lock on the `.lock` file for as long as the project is open. A second window or process gets a "project is already open" error. The OS releases the lock when the process exits, including after a crash.
- **Newer formats.** A project written by a newer format version is refused before any write. The check reads the database header and committed WAL frames directly, so the file and its sidecars stay byte-for-byte unchanged. Unrecognized files are refused the same way, and creating a project never replaces an existing path.
- **Local disks only.** Projects on detectable network filesystems are refused (UNC paths and mapped network drives on Windows; NFS, SMB/CIFS and similar mounts on Linux). Detection is not implemented on macOS, so do not place projects on network volumes there.
- **Permissions.** On Linux and macOS the project, its SQLite sidecars and the lock file are created owner-only (`0600`). On Windows they inherit the folder's ACL; the default folders under your user profile are private to your account.

Platform limitations recorded in [ADR 0001](docs/adr/0001-desktop-first.md) remain in effect (Linux enables X11 only with Wayland unverified; Windows intermittent screen-reader focus and macOS VoiceOver focus/HiDPI remain open items). The M0.1 trial report and raw evidence remain under [`trial/m0-desktop/REPORT.md`](trial/m0-desktop/REPORT.md) and [`trial/m0-desktop/evidence/`](trial/m0-desktop/evidence) for [ADR 0001](docs/adr/0001-desktop-first.md); the throwaway M0.1 trial crate, scripts and workflows were retired in M0.2, while the deterministic synthetic release fixture (100,000 summaries, 16 MiB binary body and 4 MiB single-line text body) was carried forward into [`crates/workbench-core/src/fixture.rs`](crates/workbench-core/src/fixture.rs).

Created in [T3 Code](https://t3.codes).
