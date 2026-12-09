# M0.1 desktop trial

A throwaway qualification build for [ADR 0001](../../docs/adr/0001-desktop-first.md). It opens one GPUI window over a deterministic, offline history fixture and a byte inspector, and measures the [M0 qualification](../../docs/specs/desktop.md#m0-qualification) targets. It is not product code. M0.2 keeps only what the product uses.

Results, hardware and the renderer recommendation are in [REPORT.md](REPORT.md). Raw reports are in [evidence](evidence).

## What it contains

| Module | Role |
| --- | --- |
| `fixture.rs` | Summaries are a pure function of `(seed, id)`. Exchange 4242 carries a 16 MiB binary body with NUL and 0xFF runs. Exchange 7777 carries a 4 MiB single-line text body with periodic invalid UTF-8 and NUL bytes. |
| `store.rs` | Writes the two large bodies once to a fixture directory and reads them back by byte range. Small bodies are generated on read. |
| `history.rs` | Four-byte-per-row field index (method, status, host), filter parsing with in-place errors, and a 16-page × 128-row summary cache. |
| `bytes.rs` | Hex rows with byte offsets, lossless hex clipboard format, bounded UTF-8 preview with visible decode errors and NUL. |
| `app.rs` | The window: filter field, virtualized history list, detail with headers, hex and decoded-text views, keyboard actions and accessibility roles. |
| `qualify.rs` | Drives the same window for a fixed duration and writes `qualification.json`. |

## Run it

Requires Rust 1.100.1 or later. On Linux install the X11/Wayland, fontconfig and Vulkan development packages listed in the [trial workflow](../../.github/workflows/m0-desktop-trial.yml).

```sh
cd trial/m0-desktop
cargo test --release --locked
cargo build --release --locked

# Manual use: keyboard, clipboard and screen reader checks.
./target/release/workbench-desktop-trial

# Ten-minute qualification through the same window entry point.
M01_REVISION=$(git rev-parse HEAD) M01_MACHINE="describe the machine" \
  ./target/release/workbench-desktop-trial --qualify 600 --out evidence/<platform>
```

The fixture directory defaults to the system temp directory. Preparation writes the two large bodies on first use and reuses them on later runs. It runs before the window opens, so it is outside every interaction interval. It is inside **cold_start_to_first_render**, which starts at `main`. Each report records the preparation time and whether the bodies were generated or reused in `notes.fixture_prepare`. Options: `--rows N`, `--seed HEX`, `--fixture-dir DIR`.

On Windows, `scripts/windows-keyboard-uia-smoke.ps1` drives the window with real keystrokes only and reads the result through UI Automation, the interface Narrator uses.

The [interaction workflow](../../.github/workflows/m0-desktop-interaction.yml) runs Orca, NVDA, Narrator and VoiceOver against the window on disposable runners, along with display-scaling checks. Its scripts change system scale and accessibility settings, so run them only on a disposable session.

## Keys

| Key | Action |
| --- | --- |
| Ctrl+L, Ctrl+1, Ctrl+2 | Focus filter, history, detail |
| Tab, Shift+Tab | Cycle filter → history → detail |
| Up, Down, PageUp, PageDown, Home, End | Move the history selection, or the hex/text cursor in the detail |
| Shift+Up, Shift+Down | Extend the hex row selection |
| Ctrl+C | Copy the selected hex rows as space-separated hex pairs |
| Ctrl+T | Switch between hex and decoded text |
| Enter, Escape, Backspace | Submit, clear and edit the filter. Edits also apply after 150 ms. |

Filter terms are `method:GET`, `status:404`, `status:4xx`, `status:none` and `host:<substring>`, joined by spaces.

## What the measurements mean

- **select_to_headers_render** and **select_to_body_window_render** run from the selection event to the render pass that contains the headers or the first 256 KiB body window. Presentation adds at most one display refresh.
- **scroll_frame_interval** is the time between consecutive frames while the list scrolls continuously at 20–100 px per frame. **scroll_frame_build_cpu** is render through paint for those frames, excluding GPU present.
- **filter_submit_to_first_page_render** runs from submission to the render pass showing the first filtered page. The index scan is part of it.
- **cold_start_to_first_render** runs from the start of `main` to the first rendered frame. It includes fixture preparation and the history index build.
- **append_rate_per_s** is the target, 100 summaries per second. **appended_rows** is what the run achieved. Divide it by the run duration for the effective rate.
- **resources** samples resident memory, queued read bytes, resident summaries and held body bytes every five seconds, then once after fifteen idle seconds.
