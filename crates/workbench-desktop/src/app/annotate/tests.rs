//! Headless window tests of exchange annotations: keyboard editing, saving
//! through the core, injected save failures, per-exchange drafts, removal,
//! reopening the project, a save that outlives a project switch, and the
//! note's caret, selection and clipboard.

use super::super::WorkbenchView;
use super::super::tests::{Fixture, WAIT, inspect_value, open, press};
use super::AnnotationKey;
use gpui_kit::test::{TestAppContextExt, TestWindowExt};
use gpui_kit::{AnyWindowHandle, AppContext, ClipboardItem, Entity, Role, TestAppContext};
use std::path::Path;
use workbench_core::browse::{BodyPane, DetailPane, hex_copy};
use workbench_core::{Annotation, AnnotationColor, ExchangeId, ProjectId};

/// Waits until the history of the open project is fully read.
async fn wait_rows(handle: AnyWindowHandle, view: &Entity<WorkbenchView>, cx: &mut TestAppContext) {
    cx.wait_for(handle, WAIT, |_, cx| {
        view.read(cx)
            .browse
            .as_ref()
            .is_some_and(|b| b.session.complete() && b.session.row_count() > 0)
    })
    .await;
}

/// Presses `key` in the history and waits until the detail and the stored
/// annotation of the new selection are read. Returns the shown key.
async fn select(
    handle: AnyWindowHandle,
    view: &Entity<WorkbenchView>,
    cx: &mut TestAppContext,
    key: &str,
) -> AnnotationKey {
    press(handle, cx, "ctrl-1");
    press(handle, cx, key);
    cx.wait_for(handle, WAIT, |_, cx| {
        let this = view.read(cx);
        this.annotate.loading.is_none()
            && this
                .annotation_key()
                .is_some_and(|k| this.annotate.stored.contains_key(&k))
    })
    .await;
    view.read_with(cx, |this, _| this.annotation_key().unwrap())
}

async fn wait_saved(
    handle: AnyWindowHandle,
    view: &Entity<WorkbenchView>,
    cx: &mut TestAppContext,
) {
    cx.wait_for(handle, WAIT, |_, cx| {
        let this = view.read(cx);
        this.annotate.saving.is_none() && !this.core.annotation_busy()
    })
    .await;
}

async fn wait_open(
    handle: AnyWindowHandle,
    view: &Entity<WorkbenchView>,
    cx: &mut TestAppContext,
    path: &Path,
) {
    let path = path.to_path_buf();
    view.update(cx, |this, cx| this.open_project(&path, cx));
    // The core stores the canonical path, so compare the fixture directory
    // and file names.
    let tail = |p: &Path| {
        (
            p.parent().and_then(Path::file_name).map(ToOwned::to_owned),
            p.file_name().map(ToOwned::to_owned),
        )
    };
    cx.wait_for(handle, WAIT, |_, cx| {
        let this = view.read(cx);
        !this.core.project_busy()
            && this
                .core
                .project_info()
                .is_some_and(|info| tail(&info.path) == tail(&path))
            && this.browse.is_some()
    })
    .await;
    wait_rows(handle, view, cx).await;
}

async fn close(handle: AnyWindowHandle, view: &Entity<WorkbenchView>, cx: &mut TestAppContext) {
    view.update(cx, |this, cx| this.close_project(cx));
    cx.wait_for(handle, WAIT, |_, cx| {
        let this = view.read(cx);
        this.core.project_info().is_none() && !this.core.project_busy()
    })
    .await;
}

fn type_text(handle: AnyWindowHandle, cx: &mut TestAppContext, text: &str) {
    cx.update_window(handle, |_, window, cx| window.input(text, cx))
        .unwrap();
    cx.run_until_parked();
}

/// What the Annotation section shows in the last frame.
#[derive(Debug, PartialEq, Eq)]
struct Shown {
    note: String,
    color: String,
    state: Option<String>,
    error: Option<String>,
}

fn shown(handle: AnyWindowHandle, cx: &mut TestAppContext) -> Shown {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        let note = window.find("annotation-note");
        assert_eq!(note.role(), Some(Role::MultilineTextInput));
        assert_eq!(note.label(), Some("Annotation note"));
        let colors = window.find("annotation-colors");
        assert_eq!(colors.role(), Some(Role::RadioGroup));
        let color = colors.value().unwrap().to_string();
        // Exactly the chip named by the group's value is checked.
        for i in 0..super::CHOICES.len() {
            let chip = window.find(("annotation-color", i));
            assert_eq!(chip.role(), Some(Role::RadioButton));
            assert_eq!(chip.checked(), Some(chip.label() == Some(color.as_str())));
        }
        let error = window.try_find("annotation-error").map(|e| {
            assert_eq!(e.role(), Some(Role::Alert));
            e.label().unwrap().to_string()
        });
        Shown {
            note: note.value().unwrap_or_default().to_string(),
            color,
            state: window
                .try_find("annotation-state")
                .map(|s| s.label().unwrap().to_string()),
            error,
        }
    })
    .unwrap()
}

fn core_annotation(
    view: &Entity<WorkbenchView>,
    cx: &mut TestAppContext,
    id: ExchangeId,
) -> Option<Annotation> {
    view.read_with(cx, |this, _| {
        this.core
            .read_annotation(id)
            .unwrap()
            .map(|stored| stored.annotation)
    })
}

fn focused(handle: AnyWindowHandle, cx: &mut TestAppContext, id: &'static str) -> bool {
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        window.find(id).focused() == Some(true)
    })
    .unwrap()
}

fn project_id(view: &Entity<WorkbenchView>, cx: &mut TestAppContext) -> ProjectId {
    view.read_with(cx, |this, _| this.core.project_info().unwrap().id.clone())
}

/// A note typed with a new line and a color picked with the arrow keys are
/// saved with Ctrl+S and shown again after closing and reopening the project.
#[gpui_kit::test]
async fn keyboard_note_and_color_survive_reopen(cx: &mut TestAppContext) {
    let fixture = Fixture::new("annotate-reopen", 3);
    let (handle, view) = open(cx, &fixture.path);
    wait_rows(handle, &view, cx).await;
    let key = select(handle, &view, cx, "home").await;
    assert_eq!(
        shown(handle, cx),
        Shown {
            note: String::new(),
            color: "No color".into(),
            state: None,
            error: None
        }
    );

    press(handle, cx, "ctrl-3");
    assert!(focused(handle, cx, "annotation-note"));
    type_text(handle, cx, "first");
    press(handle, cx, "enter");
    type_text(handle, cx, "second!");
    press(handle, cx, "backspace");
    // The color choices precede the note in the Tab order.
    press(handle, cx, "shift-tab");
    assert!(focused(handle, cx, "annotation-colors"));
    press(handle, cx, "right");
    press(handle, cx, "right");
    let draft = shown(handle, cx);
    assert_eq!(draft.note, "first\nsecond");
    assert_eq!(draft.color, "Orange");
    assert_eq!(draft.state.as_deref(), Some("Unsaved changes"));
    assert_eq!(core_annotation(&view, cx, key.1), None);

    press(handle, cx, "ctrl-s");
    wait_saved(handle, &view, cx).await;
    let saved = Annotation {
        color: Some(AnnotationColor::Orange),
        note: "first\nsecond".into(),
    };
    assert_eq!(core_annotation(&view, cx, key.1), Some(saved));
    assert_eq!(
        shown(handle, cx),
        Shown {
            note: "first\nsecond".into(),
            color: "Orange".into(),
            state: None,
            error: None
        }
    );

    close(handle, &view, cx).await;
    wait_open(handle, &view, cx, &fixture.path).await;
    let reopened = select(handle, &view, cx, "home").await;
    assert_eq!(reopened, key);
    assert_eq!(
        shown(handle, cx),
        Shown {
            note: "first\nsecond".into(),
            color: "Orange".into(),
            state: None,
            error: None
        }
    );
}

/// A save that SQLite refuses keeps the draft and explains the failure in
/// the section; saving again succeeds and clears the error.
#[gpui_kit::test]
async fn failed_save_keeps_the_note_and_retry_succeeds(cx: &mut TestAppContext) {
    let fixture = Fixture::new("annotate-fail", 3);
    let (handle, view) = open(cx, &fixture.path);
    wait_rows(handle, &view, cx).await;
    let key = select(handle, &view, cx, "home").await;
    press(handle, cx, "ctrl-3");
    type_text(handle, cx, "keep-me");
    view.update(cx, |this, _| this.core.fail_next_annotation_save_for_test());
    press(handle, cx, "ctrl-s");
    wait_saved(handle, &view, cx).await;

    let failed = shown(handle, cx);
    assert_eq!(failed.note, "keep-me");
    assert_eq!(failed.state.as_deref(), Some("Unsaved changes"));
    let error = failed.error.expect("inline save error");
    assert!(error.starts_with("Could not save: "), "{error}");
    assert!(
        error.ends_with("Your note is kept; try Save again."),
        "{error}"
    );
    assert_eq!(core_annotation(&view, cx, key.1), None);
    assert!(focused(handle, cx, "annotation-note"));

    press(handle, cx, "ctrl-s");
    wait_saved(handle, &view, cx).await;
    assert_eq!(
        shown(handle, cx),
        Shown {
            note: "keep-me".into(),
            color: "No color".into(),
            state: None,
            error: None
        }
    );
    assert_eq!(
        core_annotation(&view, cx, key.1),
        Some(Annotation {
            color: None,
            note: "keep-me".into()
        })
    );
}

/// A draft belongs to its exchange: the next exchange shows its own empty
/// annotation, saving there stores nothing, and the draft returns when the
/// first exchange is selected again.
#[gpui_kit::test]
async fn drafts_stay_with_their_exchange(cx: &mut TestAppContext) {
    let fixture = Fixture::new("annotate-drafts", 3);
    let (handle, view) = open(cx, &fixture.path);
    wait_rows(handle, &view, cx).await;
    let first = select(handle, &view, cx, "home").await;
    press(handle, cx, "ctrl-3");
    type_text(handle, cx, "alpha");
    assert_eq!(shown(handle, cx).state.as_deref(), Some("Unsaved changes"));

    let second = select(handle, &view, cx, "down").await;
    assert_ne!(first, second);
    assert_eq!(
        shown(handle, cx),
        Shown {
            note: String::new(),
            color: "No color".into(),
            state: None,
            error: None
        }
    );
    press(handle, cx, "ctrl-3");
    press(handle, cx, "ctrl-s");
    wait_saved(handle, &view, cx).await;
    assert_eq!(core_annotation(&view, cx, second.1), None);
    assert_eq!(core_annotation(&view, cx, first.1), None);

    // A second draft on this exchange stays separate.
    type_text(handle, cx, "beta");
    let back = select(handle, &view, cx, "up").await;
    assert_eq!(back, first);
    let restored = shown(handle, cx);
    assert_eq!(restored.note, "alpha");
    assert_eq!(restored.state.as_deref(), Some("Unsaved changes"));
    let again = select(handle, &view, cx, "down").await;
    assert_eq!(again, second);
    assert_eq!(shown(handle, cx).note, "beta");
    assert_eq!(core_annotation(&view, cx, first.1), None);
    assert_eq!(core_annotation(&view, cx, second.1), None);
}

/// Remove, reached with Tab and activated with Enter, clears the note and
/// color at once and they stay cleared after reopening.
#[gpui_kit::test]
async fn remove_clears_the_annotation_durably(cx: &mut TestAppContext) {
    let fixture = Fixture::new("annotate-remove", 3);
    let (handle, view) = open(cx, &fixture.path);
    wait_rows(handle, &view, cx).await;
    let key = select(handle, &view, cx, "home").await;
    press(handle, cx, "ctrl-3");
    type_text(handle, cx, "gone");
    press(handle, cx, "shift-tab");
    press(handle, cx, "left");
    assert_eq!(shown(handle, cx).color, "Purple");
    press(handle, cx, "ctrl-s");
    wait_saved(handle, &view, cx).await;
    assert!(core_annotation(&view, cx, key.1).is_some());

    press(handle, cx, "ctrl-3");
    for id in ["annotation-save", "annotation-revert", "annotation-remove"] {
        press(handle, cx, "tab");
        assert!(focused(handle, cx, id), "Tab did not reach {id}");
    }
    press(handle, cx, "enter");
    wait_saved(handle, &view, cx).await;
    let cleared = Shown {
        note: String::new(),
        color: "No color".into(),
        state: None,
        error: None,
    };
    assert_eq!(shown(handle, cx), cleared);
    assert_eq!(core_annotation(&view, cx, key.1), None);

    close(handle, &view, cx).await;
    wait_open(handle, &view, cx, &fixture.path).await;
    assert_eq!(select(handle, &view, cx, "home").await, key);
    assert_eq!(shown(handle, cx), cleared);
}

/// A save still running when another project opens is bound to the project
/// it started in: the same exchange ID in the new project shows and stores
/// nothing, and the note is back (stored or as a draft) in the first project.
#[gpui_kit::test]
async fn save_in_flight_never_lands_on_the_next_project(cx: &mut TestAppContext) {
    let first = Fixture::new("annotate-switch-a", 3);
    let second = Fixture::new("annotate-switch-b", 3);
    let (handle, view) = open(cx, &first.path);
    wait_rows(handle, &view, cx).await;
    let key_a = select(handle, &view, cx, "home").await;
    press(handle, cx, "ctrl-3");
    type_text(handle, cx, "pending");

    // Save and switch projects before the save's background work runs.
    let path_b = second.path.clone();
    cx.update_window(handle, |_, window, cx| {
        window.press("ctrl-s", cx);
        view.update(cx, |this, cx| {
            assert!(this.core.annotation_busy(), "the save did not start");
            this.open_project(&path_b, cx);
        });
    })
    .unwrap();
    cx.wait_for(handle, WAIT, |_, cx| {
        let this = view.read(cx);
        !this.core.project_busy() && !this.core.annotation_busy() && this.annotate.saving.is_none()
    })
    .await;
    wait_rows(handle, &view, cx).await;
    let id_b = project_id(&view, cx);
    assert_ne!(id_b, key_a.0);

    let key_b = select(handle, &view, cx, "home").await;
    assert_eq!(key_b, (id_b, key_a.1), "fixtures share exchange IDs");
    assert_eq!(
        shown(handle, cx),
        Shown {
            note: String::new(),
            color: "No color".into(),
            state: None,
            error: None
        }
    );
    assert_eq!(core_annotation(&view, cx, key_b.1), None);
    view.read_with(cx, |this, _| {
        assert!(!this.annotate.drafts.contains_key(&key_b));
        assert!(!this.annotate.save_errors.contains_key(&key_b));
    });

    wait_open(handle, &view, cx, &first.path).await;
    assert_eq!(select(handle, &view, cx, "home").await, key_a);
    let back = shown(handle, cx);
    assert_eq!(back.note, "pending");
    match core_annotation(&view, cx, key_a.1) {
        // The save committed to the first project before it closed.
        Some(stored) => {
            assert_eq!(stored.note, "pending");
            assert_eq!(back.state, None);
        }
        // The close refused it: the draft and the explanation are kept.
        None => {
            assert_eq!(back.state.as_deref(), Some("Unsaved changes"));
            assert!(back.error.is_some_and(|e| e.contains("no longer open")));
        }
    }
}

/// The platform's copy/cut/paste/select-all modifier, as `secondary-`
/// resolves it: Cmd on macOS, Ctrl elsewhere.
fn secondary(key: &str) -> String {
    let modifier = if cfg!(target_os = "macos") {
        "cmd"
    } else {
        "ctrl"
    };
    format!("{modifier}-{key}")
}

fn clipboard(cx: &mut TestAppContext) -> Option<String> {
    cx.update(|cx| cx.read_from_clipboard().and_then(|item| item.text()))
}

fn seed_clipboard(cx: &mut TestAppContext, text: &str) {
    cx.update(|cx| cx.write_to_clipboard(ClipboardItem::new_string(text.to_string())));
}

/// Waits until the shown exchange's body window is read; returns its bytes.
async fn wait_body(
    handle: AnyWindowHandle,
    view: &Entity<WorkbenchView>,
    cx: &mut TestAppContext,
) -> Vec<u8> {
    cx.wait_for(handle, WAIT, |_, cx| body_bytes(view.read(cx)).is_some())
        .await;
    view.read_with(cx, |this, _| body_bytes(this).unwrap())
}

fn body_bytes(this: &WorkbenchView) -> Option<Vec<u8>> {
    let DetailPane::Loaded(loaded) = this.browse.as_ref()?.session.detail() else {
        return None;
    };
    match &loaded.body {
        BodyPane::Ready(window) => Some(window.bytes.clone()),
        _ => None,
    }
}

/// The hex a body copy of the current hex selection must yield.
fn expected_body_copy(view: &Entity<WorkbenchView>, cx: &mut TestAppContext) -> String {
    view.read_with(cx, |this, _| {
        let DetailPane::Loaded(loaded) = this.browse.as_ref().unwrap().session.detail() else {
            panic!("detail should be loaded");
        };
        let BodyPane::Ready(window) = &loaded.body else {
            panic!("body should be ready");
        };
        let anchor = this.body_anchor.unwrap_or(this.body_cursor);
        hex_copy(window.hex_rows_bytes(anchor, this.body_cursor).1)
    })
}

/// Copy in the focused note never copies captured body bytes: with no
/// selection the clipboard is left as it was, with a selection it holds
/// exactly the selected note text. Copy from the focused detail pane still
/// copies the selected body bytes as hex.
#[gpui_kit::test]
async fn note_copy_never_copies_body_bytes(cx: &mut TestAppContext) {
    let fixture = Fixture::new("annotate-copy", 3);
    let (handle, view) = open(cx, &fixture.path);
    wait_rows(handle, &view, cx).await;
    select(handle, &view, cx, "home").await;
    let mut bytes = wait_body(handle, &view, cx).await;
    press(handle, cx, "ctrl-2");
    if bytes.is_empty() {
        // Show the direction that has a body.
        press(handle, cx, "ctrl-r");
        bytes = wait_body(handle, &view, cx).await;
    }
    assert!(!bytes.is_empty(), "the fixture exchange has no body bytes");

    // Body copy from the detail pane is unchanged.
    press(handle, cx, "shift-down");
    let body_copy = expected_body_copy(&view, cx);
    assert!(!body_copy.is_empty());
    seed_clipboard(cx, "sentinel");
    press(handle, cx, "ctrl-c");
    assert_eq!(clipboard(cx).as_deref(), Some(body_copy.as_str()));

    // In the note, copy without a selection leaves the clipboard alone.
    seed_clipboard(cx, "sentinel");
    press(handle, cx, "ctrl-3");
    assert!(focused(handle, cx, "annotation-note"));
    press(handle, cx, &secondary("c"));
    assert_eq!(clipboard(cx).as_deref(), Some("sentinel"));
    type_text(handle, cx, "héllo");
    press(handle, cx, "enter");
    type_text(handle, cx, "wörld");
    for key in [secondary("c"), "ctrl-c".to_string(), secondary("x")] {
        press(handle, cx, &key);
        assert_eq!(clipboard(cx).as_deref(), Some("sentinel"), "{key}");
    }
    assert_eq!(shown(handle, cx).note, "héllo\nwörld");

    // With a selection, exactly the selected note text is copied.
    for _ in 0..4 {
        press(handle, cx, "shift-left");
    }
    press(handle, cx, &secondary("c"));
    assert_eq!(clipboard(cx).as_deref(), Some("örld"));
    press(handle, cx, "shift-up");
    press(handle, cx, &secondary("c"));
    assert_eq!(clipboard(cx).as_deref(), Some("éllo\nwörld"));
    press(handle, cx, &secondary("a"));
    press(handle, cx, &secondary("c"));
    assert_eq!(clipboard(cx).as_deref(), Some("héllo\nwörld"));
    // Ctrl+C, even where it is not the copy key (macOS), never reaches the
    // body copy from the note.
    seed_clipboard(cx, "sentinel");
    press(handle, cx, "ctrl-c");
    let after = clipboard(cx).unwrap();
    assert_ne!(after, body_copy);
    assert!(after == "sentinel" || after == "héllo\nwörld", "{after}");
    assert!(focused(handle, cx, "annotation-note"));
}

/// The caret moves by chars across lines of multibyte text; typing inserts
/// at the caret, a Shift selection is replaced by typed text, Delete and
/// Backspace remove one char at the caret.
#[gpui_kit::test]
async fn note_caret_edits_multibyte_lines(cx: &mut TestAppContext) {
    let fixture = Fixture::new("annotate-caret", 3);
    let (handle, view) = open(cx, &fixture.path);
    wait_rows(handle, &view, cx).await;
    let key = select(handle, &view, cx, "home").await;
    press(handle, cx, "ctrl-3");
    type_text(handle, cx, "añb");
    press(handle, cx, "enter");
    type_text(handle, cx, "çd€");

    press(handle, cx, "home");
    press(handle, cx, "right");
    press(handle, cx, "up");
    type_text(handle, cx, "X");
    assert_eq!(shown(handle, cx).note, "aXñb\nçd€");
    press(handle, cx, "right");
    type_text(handle, cx, "Y");
    assert_eq!(shown(handle, cx).note, "aXñYb\nçd€");
    // Down keeps the column, clamped to the shorter line's end.
    press(handle, cx, "down");
    type_text(handle, cx, "Z");
    assert_eq!(shown(handle, cx).note, "aXñYb\nçd€Z");
    press(handle, cx, "left");
    press(handle, cx, "left");
    press(handle, cx, "shift-left");
    type_text(handle, cx, "é");
    assert_eq!(shown(handle, cx).note, "aXñYb\nçé€Z");
    press(handle, cx, "delete");
    press(handle, cx, "backspace");
    assert_eq!(shown(handle, cx).note, "aXñYb\nçZ");
    // A selection across the line break is replaced as a whole.
    press(handle, cx, "end");
    press(handle, cx, "shift-up");
    press(handle, cx, "shift-home");
    type_text(handle, cx, "—");
    assert_eq!(shown(handle, cx).note, "—");
    press(handle, cx, "ctrl-s");
    wait_saved(handle, &view, cx).await;
    assert_eq!(
        core_annotation(&view, cx, key.1).map(|a| a.note),
        Some("—".to_string())
    );
}

/// Cut puts the selected note text on the clipboard and removes it; paste
/// inserts it at the caret, replacing a selection.
#[gpui_kit::test]
async fn note_cut_and_paste_round_trip(cx: &mut TestAppContext) {
    let fixture = Fixture::new("annotate-cut", 3);
    let (handle, view) = open(cx, &fixture.path);
    wait_rows(handle, &view, cx).await;
    select(handle, &view, cx, "home").await;
    press(handle, cx, "ctrl-3");
    type_text(handle, cx, "one twö");
    for _ in 0..3 {
        press(handle, cx, "shift-left");
    }
    press(handle, cx, &secondary("x"));
    assert_eq!(clipboard(cx).as_deref(), Some("twö"));
    assert_eq!(shown(handle, cx).note, "one ");
    press(handle, cx, "home");
    press(handle, cx, &secondary("v"));
    assert_eq!(shown(handle, cx).note, "twöone ");
    // Paste replaces the selection and drops carriage returns.
    seed_clipboard(cx, "a\r\nb");
    press(handle, cx, "shift-end");
    press(handle, cx, &secondary("v"));
    assert_eq!(shown(handle, cx).note, "twöa\nb");
    press(handle, cx, &secondary("a"));
    press(handle, cx, &secondary("x"));
    assert_eq!(clipboard(cx).as_deref(), Some("twöa\nb"));
    assert_eq!(shown(handle, cx).note, "");
}

/// With an exchange shown and the saved-filter panel open, Tab runs from the
/// detail pane through the saved-filter name to the annotation controls and
/// Shift+Tab back. Switching projects carries neither panel's unsaved text to
/// the other project; the annotation draft returns with its own project.
#[gpui_kit::test]
async fn saved_filter_and_annotation_panels_share_tab_order_and_stay_per_project(
    cx: &mut TestAppContext,
) {
    let first = Fixture::new("annotate-panels-a", 3);
    let second = Fixture::new("annotate-panels-b", 3);
    let (handle, view) = open(cx, &first.path);
    wait_rows(handle, &view, cx).await;
    let key_a = select(handle, &view, cx, "home").await;
    press(handle, cx, "ctrl-3");
    type_text(handle, cx, "draft for A");

    let detail_focused = |cx: &mut TestAppContext| {
        cx.update_window(handle, |_, window, cx| {
            window.render_frame(cx);
            view.read(cx).detail_focus.is_focused(window)
        })
        .unwrap()
    };
    press(handle, cx, "ctrl-shift-f");
    assert!(focused(handle, cx, "saved-filter-name"));
    type_text(handle, cx, "nm");
    press(handle, cx, "shift-tab");
    assert!(
        detail_focused(cx),
        "Shift+Tab from the name reaches the detail pane"
    );
    press(handle, cx, "tab");
    assert!(focused(handle, cx, "saved-filter-name"));
    // The panel's buttons share its Tab index, so Tab passes through them
    // before the annotation controls, never skipping back to the detail pane.
    let mut panel_stops = 0;
    loop {
        press(handle, cx, "tab");
        if focused(handle, cx, "annotation-colors") {
            break;
        }
        assert!(!detail_focused(cx), "Tab wrapped back to the detail pane");
        assert!(!focused(handle, cx, "annotation-note"));
        panel_stops += 1;
        assert!(panel_stops < 8, "Tab never reached the annotation colors");
    }
    press(handle, cx, "tab");
    assert!(focused(handle, cx, "annotation-note"));
    press(handle, cx, "shift-tab");
    assert!(focused(handle, cx, "annotation-colors"));
    // Shift+Tab walks back through the panel to the name field.
    for _ in 0..=panel_stops {
        press(handle, cx, "shift-tab");
    }
    assert!(focused(handle, cx, "saved-filter-name"));
    assert_eq!(inspect_value(handle, cx, "saved-filter-name"), "nm");
    view.read_with(cx, |this, _| {
        assert_eq!(
            this.annotate.drafts.get(&key_a).map(|d| d.note.as_str()),
            Some("draft for A")
        );
    });

    wait_open(handle, &view, cx, &second.path).await;
    let key_b = select(handle, &view, cx, "home").await;
    assert_ne!(key_b.0, key_a.0);
    assert_eq!(key_b.1, key_a.1, "fixtures share exchange IDs");
    assert_eq!(shown(handle, cx).note, "", "A's draft is not shown for B");
    view.read_with(cx, |this, _| {
        assert!(!this.annotate.drafts.contains_key(&key_b));
    });
    cx.update_window(handle, |_, window, cx| {
        window.render_frame(cx);
        assert!(window.try_find("saved-filter-panel").is_none());
    })
    .unwrap();
    press(handle, cx, "ctrl-shift-f");
    assert!(focused(handle, cx, "saved-filter-name"));
    assert_eq!(
        inspect_value(handle, cx, "saved-filter-name"),
        "",
        "A's unsaved filter name is not shown for B"
    );
    press(handle, cx, "ctrl-shift-f");
    assert_eq!(core_annotation(&view, cx, key_b.1), None);

    wait_open(handle, &view, cx, &first.path).await;
    assert_eq!(select(handle, &view, cx, "home").await, key_a);
    assert_eq!(shown(handle, cx).note, "draft for A");
    assert_eq!(
        core_annotation(&view, cx, key_a.1),
        None,
        "nothing was saved"
    );
}
