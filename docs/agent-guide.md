# Agent guide

Read this before changing code. It replaces the builder/reviewer/fixer automation in `pr-automation.md`.

## Setup

```sh
source ~/.cargo/env          # Rust 1.100.1 (pinned); sccache is configured globally
export CARGO_BUILD_JOBS=4    # several agents build at once on a 16 GB machine
```

- `cargo test -p workbench-core --lib tools::<module>` runs one module's unit tests quickly; the core crate doesn't link GPUI.
- `cargo test -p workbench-desktop` builds the GUI crate (slow the first time).
- Before opening a PR, run `cargo fmt --all`, `cargo clippy --workspace --all-targets --locked -- -D warnings` and the tests for the crates you touched. Fix every warning you introduced.
- New crates: add them with `cargo add -p <crate> <dep>` and commit `Cargo.lock`. Prefer crates already in `Cargo.lock` (`grep '^name = "<crate>"' Cargo.lock`). Common ones are already dependencies of `workbench-core`: `serde`, `serde_json`, `regex`, `rand`, `sha1`, `sha2`, `md-5`, `flate2`, `url`, `base64`, `tokio`, `hyper`, `rustls`, `rcgen`.

## Ownership and conflicts

Several agents work in parallel, each in its own git worktree and branch. Stay inside the files your workstream owns (`docs/roadmap.md` lists them). Module declarations for every workstream already exist (`tools/mod.rs`, `automation/mod.rs`, `oast.rs`), so you fill in your file and may add a sibling directory for submodules (`tools/fuzz.rs` + `tools/fuzz/*.rs`). If you must touch a shared file (`lib.rs`, `Cargo.toml`, `project/mod.rs`, the desktop page registry), keep the change to the smallest number of added lines and say so in the PR.

## Shared contracts

- `workbench_core::net` holds `ParsedRequest`/`ParsedResponse`/`HeaderList` (lenient HTTP/1.x parse and serialize) and the `RequestSender` trait. Any tool that sends traffic takes `Arc<dyn RequestSender>`, so it can be tested with a fake sender before the engine exists. Don't invent another HTTP message model; extend `net::message` if something is missing (small, additive changes only).
- Tool state that must persist (rules, findings, sessions…) gets serde `Serialize`/`Deserialize` types. Storage tables are added by the engine workstream; until then, keep tools storage-agnostic.
- Keep core code UI-free. Long-running tools (attacks, scans, crawls) expose a handle with progress, pause/resume where it makes sense, and cancellation, so the desktop task panel can drive them.

## UI rules (desktop pages)

- Build every widget with `gpui_kit::component` (gpui-component 0.12): `Table`, `Input` (with `code_editor` mode for messages), `Tabs`, `Sidebar`, `Resizable`, `Dialog`, `Notification`, `Popover`/`Menu`, `Select`, `Switch`, `Checkbox`, `Tree`, `Tag`, `Badge`. Never hand-roll a text field or a table. Read the component's source in `~/.cargo/registry/src/*/gpui-component-0.12.0/src/` to learn its API.
- Use theme colors (`cx.theme()`), never hard-coded RGB. Both light and dark themes must look right.
- A page owns its state. It talks to the core through the shared app state, not through other pages.
- Empty, loading and error states are part of every page.

## Shell, pages and app state

- A page is a GPUI view in `crates/workbench-desktop/src/pages/<tool>.rs` with `pub fn build(id: PageId, window: &mut Window, cx: &mut App) -> AnyView`. Point its entry in `PAGES` (`pages/mod.rs`) at that function; most tools already have a `PageId` and a placeholder entry. The sidebar, command palette, page tests and screenshot harness all read `PAGES`. The shell builds a page the first time it is shown and keeps it, so page state survives navigation.
- Read and change everything through `AppState` (`state.rs`, an entity installed as a global: `AppState::global(cx)`). Observe it (`cx.observe(&state, |_, _, cx| cx.notify())`) to re-render, and call its methods for actions; blocking core work runs on the background executor inside those methods. New core calls go into `state.rs` or a `state/<tool>.rs` submodule, never into a page.
- `AppState::toast(level, message, cx)` shows a notification; `AppState::navigate(page, cx)` switches pages. Exchanges another page sends you arrive in `state.inbox.items(PageId::…)` (see `state/send_to.rs`); the history context menu fills it.
- Reuse `widgets/`: `MessageEditor` (raw/pretty/hex/headers, read-only or editable), `ExchangeTable`, `KvTable`, `empty_state`, `page_header`, `section`, `inline_message`, `method_tag`, `status_tag`. Inputs are gpui-component `InputState`s owned by the page; push state into them only when the state changed on its own (see `HistoryPage::sync`), never on every render, or typing races the re-render.
- Headless tests live in `src/tests.rs` (`#[gpui_kit::test]`, `TestAppContext`); `test_support::Fixture` builds stored projects with synthetic and realistic exchanges.

## Screenshots

Every page is rendered headlessly with real Metal rendering and text, which needs no screen-recording permission (macOS only):

```sh
cargo test -p workbench-desktop shots -- --ignored --test-threads=1
```

`src/shots.rs` opens the real shell at 1440×900 on a decorated fixture project (synthetic history, JSON/HTML exchanges, notes, colors and scope rules), visits every page in `PAGES` in the dark and light themes and writes `target/shots/<page-slug>-<theme>.png`, plus the command palette, the export dialog and the no-project states. A new page is captured automatically; `SHOTS_PAGES=proxy,scripts` renders only the listed page slugs. To stage content worth looking at (a selection, a sent item, a created CA), add a match arm for your `PageId` to `prepare_page` in `shots.rs`.

Before opening a PR that changes UI, render your page, open the PNGs (both themes) with your image-reading tool, and fix anything that looks broken, misaligned, clipped or ugly. Attach your judgment of each screenshot in the PR description. Don't use `use gpui_kit::*` in a test module: its `test` macro shadows `#[test]`.

## Pull requests

- Branch from the commit you were given and open one PR to `main` when your scope is done. Title: `<workstream>: <summary>`. The body lists what works, how you tested it, screenshots reviewed (for UI) and known gaps.
- Don't merge. The orchestrator reviews and merges, and may ask you to rebase.
- Don't write evidence logs, trial reports or multi-OS qualification artifacts.
