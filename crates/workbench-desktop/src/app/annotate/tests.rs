//! Headless window tests of exchange annotations: keyboard editing, saving
//! through the core, injected save failures, per-exchange drafts, removal,
//! reopening the project and a save that outlives a project switch.

use super::super::WorkbenchView;
use super::super::tests::{Fixture, WAIT, open, press};
use super::AnnotationKey;
use gpui_kit::test::{TestAppContextExt, TestWindowExt};
use gpui_kit::{AnyWindowHandle, AppContext, Entity, Role, TestAppContext};
use std::path::Path;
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
