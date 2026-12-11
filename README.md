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
- **Files.** Next to `name.wbproj` you will see SQLite's `name.wbproj-wal` and `name.wbproj-shm` and the writer lock `name.wbproj.lock`. All of them persist; a clean close checkpoints the `-wal` file and truncates it to zero bytes. Keep them together; never copy or delete a non-empty `-wal` file, because it can hold committed data.
- **One writer.** Opening takes an exclusive OS lock on the `.lock` file for as long as the project is open (a POSIX record lock on Linux and macOS, which child processes never inherit). A second window or process gets a "project is already open" error, also when it uses another name for the same files, such as a different letter case on a case-insensitive volume. A project file with more than one hard link is refused, because each name would get its own lock and WAL. The OS releases the lock when the project closes or the process exits, including after a crash.
- **Refused files stay unchanged.** A project written by a newer format version is refused before any write. The check reads the database header and committed WAL frames directly, applying SQLite's own header and WAL recovery rules, so the file and its sidecars stay byte-for-byte unchanged and no lock file is created. Unrecognized, damaged and rollback-journal files are refused the same way, and creating a project never replaces an existing path. A WAL whose page size differs from the database, a truncated database and an invalid schema format or text encoding are also refused before the claim. A file whose damage only SQLite can detect is refused after the claim, on a validation connection that keeps SQLite's WAL index in memory; the empty `.lock` file is then left behind, but the database, `-wal` and `-shm` files stay byte-for-byte unchanged.
- **Local disks only.** Projects on detectable network filesystems are refused: UNC paths and mapped network drives on Windows; NFS, SMB/CIFS and similar mounts on Linux; on macOS any mount the kernel does not mark local (`MNT_LOCAL`), and SMB, NFS, AFP and WebDAV mounts.
- **Permissions.** The project, its `-wal` and `-shm` files and the lock file are created owner-only: mode `0600` on Linux and macOS, and on Windows a protected ACL that grants only your account access, whatever the folder's own ACL. SQLite keeps temporary tables and indices in memory, so it writes no temporary files elsewhere.
- **Responsiveness.** The desktop runs New, Open and Close in the background; opening or closing a project with a large WAL can take seconds, and the window stays responsive while the status bar reports progress. Closing the window while a project is open or an action is running waits for the action to finish and closes the project in the background before the app exits.

### Back up and restore

Use **Back up…** (Ctrl+Shift+B) on the open project and choose a new filename on a local disk. Capture can continue while the backup runs. The standalone file contains the project's committed bytes at one point in time, including evidence still in the WAL. It contains plaintext capture data. CA private keys and other OS-held credentials stay in the operating system's credential store.

Use **Restore…** (Ctrl+Shift+R), choose the backup, then choose a fresh project filename. The status shows when the restored file is ready. Open it with **Open…** (Ctrl+O). The first open marks any active exchanges interrupted and preserves their committed body prefixes. Restoring on another machine may require rebinding credentials or setting up trust again.

If the app exits during a copy, check the chosen destination. A file published there has already passed validation. If the destination is absent, you can retry immediately using the same name.

A hard exit can leave a private `.wb-snapshot-<pid>-<number>.tmp` folder beside the chosen destination. It can contain a partial or complete plaintext capture. Retry uses a new folder. The app leaves earlier folders alone because it cannot establish which process owns them after a restart.

For manual cleanup, first close every workbench instance using that destination folder and let any backup or restore jobs finish. Inspect the particular staging folder from the interrupted operation. Its expected files are `snapshot` and, optionally, `snapshot-wal`, `snapshot-shm`, or `snapshot-journal`. Remove only that folder after confirming its origin and contents. If its origin is uncertain, leave it in place. An empty folder or a matching name alone cannot identify an abandoned copy.

### Browsing stored history

Opening a project pages its exchanges newest first into a virtualized history table (200 summaries per page, at most 8 pages held; pages scrolled far away are read again by their cursor). Up/Down, Page Up/Down, Home and End move the selection; selecting an exchange reads its request and response headers first, then one body window of at most 64 KiB. In the detail pane (Ctrl+2) Ctrl+R switches between request and response body, Ctrl+T between hex and decoded UTF-8 text, Ctrl+PgUp/PgDn moves to the previous or next window, Shift+Up/Down selects hex rows and Ctrl+C copies their exact bytes as hex pairs. Missing responses, empty bodies and truncated, interrupted or still-streaming bodies are labelled with their committed length. If a history page cannot be read, a banner above the table says why; F5, or its Retry button (reachable with Shift+Tab from the history), reads the failed pages again. Field filters arrive in M4.1; the filter field does not filter yet.

```sh
# Generate a project from the deterministic fixture through the core write path
cargo run --locked -p workbench-core --example generate_history -- /tmp/history.wbproj --rows 10000 --large-bodies --leave-last-active

# Open it, page the whole history, select row N and log read counters (exits 1 if paging read body data)
cargo run --locked -p workbench-desktop -- --smoke-launch --open /tmp/history.wbproj --smoke-row 0
```

### Exporting selected traffic

Mark exchanges for export with Space in the history or Ctrl+click. Marks are kept by exchange ID, separately from the cursor, and they survive live updates; closing or switching the project clears them. Ctrl+Shift+E opens the export panel. Choose versioned JSON (`workbench.traffic-export` v1) or CSV metadata, then select **Preview**. The preview reads the marked exchanges from one consistent snapshot and shows:

- the exchange IDs and fields that will be emitted;
- every sensitive header that will be omitted or included;
- each body's committed byte range, expected length and completeness;
- the exact output text, its size and its SHA-256.

**Export…** writes exactly those bytes. Traffic captured after the preview is not added. If you change the marks or options, preview again before exporting.

- **Redaction defaults.** Bodies and sensitive header values are omitted unless you turn on **Include bodies** or **Include sensitive headers**. Sensitive names are matched without regard to case or to `-`, `_`, `.` and spaces, so `X-Api-Key`, `apikey`, `api_key` and `X-API_KEY` are all treated alike. They include `Cookie`, `Set-Cookie`, `Authorization`, `Proxy-Authorization` and API-key headers, plus any name containing `auth`, `token`, `secret`, `session`, `cookie`, `password`, `credential` or `apikey`. URL paths and query strings are exported as captured, so check them in the preview.
- **JSON.** Each header value is labelled `utf8` or `base64`. An included body is base64 of its committed range `[0, committed_len)`. Every body records its capture layer, expected length and completeness, so a partial or interrupted body is labelled as such.
- **CSV.** One row of metadata per exchange, never headers or bodies. Captured text fields are always quoted. A value starting with `=`, `+`, `-`, `@`, a tab or a line break gets a leading `'`, so a spreadsheet does not evaluate it as a formula.
- **Files.** The output is written to a private temporary file next to the destination, then published. The project itself is only read. If the write fails, an existing file is left unchanged.
- **Refused destinations.** An export never overwrites any of these:
  - a workbench project or backup;
  - a file named like a project companion (`-wal`, `-shm`, `-journal` or `.lock`, in any letter case);
  - a name that already has such companion files next to it, such as a crashed project whose data is still only in its WAL, or a project held open elsewhere.
- **Publishing.**
  - If nothing existed at the destination when it was checked, the file is published with the same no-replace rename that backup and restore use. Anything created there in the meantime keeps the name, and the export reports the conflict.
  - An existing ordinary file you choose to replace is checked again just before it is replaced. A small window remains between that check and the rename.
- **Limits.** One export holds at most 10,000 exchanges and 64 MiB of included body bytes.

Platform limitations recorded in [ADR 0001](docs/adr/0001-desktop-first.md) remain in effect (Linux enables X11 only with Wayland unverified; Windows intermittent screen-reader focus and macOS VoiceOver focus/HiDPI remain open items). The M0.1 trial report and raw evidence remain under [`trial/m0-desktop/REPORT.md`](trial/m0-desktop/REPORT.md) and [`trial/m0-desktop/evidence/`](trial/m0-desktop/evidence) for [ADR 0001](docs/adr/0001-desktop-first.md); the throwaway M0.1 trial crate, scripts and workflows were retired in M0.2, while the deterministic synthetic release fixture (100,000 summaries, 16 MiB binary body and 4 MiB single-line text body) was carried forward into [`crates/workbench-core/src/fixture.rs`](crates/workbench-core/src/fixture.rs).

Created in [T3 Code](https://t3.codes).
