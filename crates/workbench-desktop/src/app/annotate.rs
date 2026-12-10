//! Exchange annotations in the detail pane (M4.1): a color and a multi-line
//! note for the selected exchange.
//!
//! Drafts live in memory, keyed by project and exchange, across selection
//! and project changes: changing the selection never moves a draft to
//! another exchange, and returning to an exchange restores its unsaved
//! draft. Stored annotations are read on the detail connection off the UI
//! thread when the selection changes; results tagged with a previous
//! selection are discarded. A save is bound to the project and exchange it
//! was started for and is applied only to that key, so a save that finishes
//! after a project switch never reaches the exchange shown now. A failed save
//! keeps the draft and explains what happened in the section.
//!
//! The note is a small text editor with a caret and a selection, counted in
//! byte offsets on UTF-8 char boundaries. Copy and cut in the note only ever
//! touch the clipboard with selected note text: with an empty selection they
//! leave the clipboard unchanged, and the detail pane's body-bytes copy is
//! never reached from the focused note.

use super::{CopyBytes, MONO, SelectNext, SelectPrev, WorkbenchView, browse};
use gpui_kit::{prelude::*, *};
use std::collections::HashMap;
use std::ops::Range;
use std::rc::Rc;
use workbench_core::browse::DetailPane;
use workbench_core::{Annotation, AnnotationColor, ExchangeId, ProjectError, ProjectId};

actions!(
    annotate,
    [
        FocusAnnotationNote,
        SaveAnnotation,
        RevertAnnotation,
        RemoveAnnotation,
        NoteBackspace,
        NoteDelete,
        NoteNewline,
        NoteLeft,
        NoteRight,
        NoteUp,
        NoteDown,
        NoteHome,
        NoteEnd,
        NoteSelectLeft,
        NoteSelectRight,
        NoteSelectUp,
        NoteSelectDown,
        NoteSelectHome,
        NoteSelectEnd,
        NoteSelectAll,
        NoteCopy,
        NoteCut,
        NotePaste,
        NextColor,
        PrevColor,
    ]
);

/// The note's own key context. Its bindings are deeper than the detail
/// pane's ("Detail"), so they win while the note is focused: Ctrl+C (Cmd+C
/// on macOS) copies note text and never reaches the body-bytes copy.
const NOTE_CONTEXT: &str = "AnnotationNote";

pub fn bind_keys(cx: &mut App) {
    let note = Some(NOTE_CONTEXT);
    cx.bind_keys([
        KeyBinding::new("ctrl-3", FocusAnnotationNote, None),
        KeyBinding::new("ctrl-s", SaveAnnotation, Some("Annotation")),
        KeyBinding::new("backspace", NoteBackspace, note),
        KeyBinding::new("delete", NoteDelete, note),
        KeyBinding::new("enter", NoteNewline, note),
        KeyBinding::new("left", NoteLeft, note),
        KeyBinding::new("right", NoteRight, note),
        KeyBinding::new("up", NoteUp, note),
        KeyBinding::new("down", NoteDown, note),
        KeyBinding::new("home", NoteHome, note),
        KeyBinding::new("end", NoteEnd, note),
        KeyBinding::new("shift-left", NoteSelectLeft, note),
        KeyBinding::new("shift-right", NoteSelectRight, note),
        KeyBinding::new("shift-up", NoteSelectUp, note),
        KeyBinding::new("shift-down", NoteSelectDown, note),
        KeyBinding::new("shift-home", NoteSelectHome, note),
        KeyBinding::new("shift-end", NoteSelectEnd, note),
        KeyBinding::new("right", NextColor, Some("AnnotationColors")),
        KeyBinding::new("left", PrevColor, Some("AnnotationColors")),
        KeyBinding::new("enter", SaveAnnotation, Some("AnnotationSaveButton")),
        KeyBinding::new("space", SaveAnnotation, Some("AnnotationSaveButton")),
        KeyBinding::new("enter", RevertAnnotation, Some("AnnotationRevertButton")),
        KeyBinding::new("space", RevertAnnotation, Some("AnnotationRevertButton")),
        KeyBinding::new("enter", RemoveAnnotation, Some("AnnotationRemoveButton")),
        KeyBinding::new("space", RemoveAnnotation, Some("AnnotationRemoveButton")),
    ]);
    // `secondary` is Cmd on macOS and Ctrl on Windows and Linux; only a
    // binding loaded with the host OS resolves it.
    let note_context = KeyBindingContextPredicate::parse(NOTE_CONTEXT)
        .map(Rc::new)
        .ok();
    let clipboard_keys: [(&str, Box<dyn Action>); 4] = [
        ("secondary-a", Box::new(NoteSelectAll)),
        ("secondary-c", Box::new(NoteCopy)),
        ("secondary-x", Box::new(NoteCut)),
        ("secondary-v", Box::new(NotePaste)),
    ];
    let bindings = clipboard_keys
        .into_iter()
        .map(|(keys, action)| {
            KeyBinding::load(keys, action, note_context.clone(), false, None, cx)
                .expect("static note key binding")
        })
        .collect::<Vec<_>>();
    cx.bind_keys(bindings);
}

/// Annotation key: the project and the exchange in it.
pub(super) type AnnotationKey = (ProjectId, ExchangeId);

/// Color choices in display order: no color, then every color.
const CHOICES: [Option<AnnotationColor>; 7] = [
    None,
    Some(AnnotationColor::Red),
    Some(AnnotationColor::Orange),
    Some(AnnotationColor::Yellow),
    Some(AnnotationColor::Green),
    Some(AnnotationColor::Blue),
    Some(AnnotationColor::Purple),
];

fn choice_label(color: Option<AnnotationColor>) -> &'static str {
    color.map_or("No color", AnnotationColor::label)
}

fn swatch(color: AnnotationColor) -> Rgba {
    match color {
        AnnotationColor::Red => rgb(0xf38ba8),
        AnnotationColor::Orange => rgb(0xfab387),
        AnnotationColor::Yellow => rgb(0xf9e2af),
        AnnotationColor::Green => rgb(0xa6e3a1),
        AnnotationColor::Blue => rgb(0x89b4fa),
        AnnotationColor::Purple => rgb(0xcba6f7),
    }
}

/// The save in flight; the core runs one at a time.
struct Saving {
    key: AnnotationKey,
    removing: bool,
}

/// Annotation state of the workbench: drafts, stored values, reads and saves.
pub(super) struct Annotate {
    colors_focus: FocusHandle,
    note_focus: FocusHandle,
    save_focus: FocusHandle,
    revert_focus: FocusHandle,
    remove_focus: FocusHandle,
    /// Unsaved edits. A draft equal to the stored annotation is dropped.
    drafts: HashMap<AnnotationKey, Annotation>,
    /// Committed annotations of the open project read or saved since it
    /// opened; an empty annotation means none is stored.
    stored: HashMap<AnnotationKey, Annotation>,
    /// Why a stored annotation could not be read.
    load_errors: HashMap<AnnotationKey, String>,
    /// Why the last save of a draft failed; the draft is kept.
    save_errors: HashMap<AnnotationKey, String>,
    /// The selection whose stored annotation is being read.
    loading: Option<AnnotationKey>,
    load_task: Option<Task<()>>,
    /// Counts finished saves; a read that started before a save finished
    /// does not replace what that save stored.
    save_epoch: u64,
    saving: Option<Saving>,
    /// Caret and selection of the note of one exchange; any other exchange
    /// starts with the caret at the end of its note.
    caret: Option<NoteCaret>,
}

/// Caret of the note editor. `anchor == cursor` means no selection. Offsets
/// are clamped to the shown note and its char boundaries before use, since
/// the note can change underneath (a read, a save, Revert or Remove).
struct NoteCaret {
    key: AnnotationKey,
    anchor: usize,
    cursor: usize,
}

/// A caret movement in the note.
#[derive(Clone, Copy)]
enum Motion {
    Left,
    Right,
    Up,
    Down,
    LineStart,
    LineEnd,
}

/// `at` clamped into `text` and moved back onto a char boundary.
fn clamp_offset(text: &str, at: usize) -> usize {
    text.floor_char_boundary(at.min(text.len()))
}

fn line_start(text: &str, at: usize) -> usize {
    text[..at].rfind('\n').map_or(0, |i| i + 1)
}

fn line_end(text: &str, at: usize) -> usize {
    text[at..].find('\n').map_or(text.len(), |i| at + i)
}

/// The offset `column` chars into the line starting at `start`, or its end.
fn column_offset(text: &str, start: usize, column: usize) -> usize {
    let end = line_end(text, start);
    text[start..end]
        .char_indices()
        .nth(column)
        .map_or(end, |(i, _)| start + i)
}

/// Where `motion` moves the caret at `at` in `text`.
fn moved(text: &str, at: usize, motion: Motion) -> usize {
    match motion {
        Motion::Left => text[..at]
            .chars()
            .next_back()
            .map_or(0, |c| at - c.len_utf8()),
        Motion::Right => text[at..].chars().next().map_or(at, |c| at + c.len_utf8()),
        Motion::LineStart => line_start(text, at),
        Motion::LineEnd => line_end(text, at),
        Motion::Up => {
            let start = line_start(text, at);
            if start == 0 {
                return 0;
            }
            let column = text[start..at].chars().count();
            column_offset(text, line_start(text, start - 1), column)
        }
        Motion::Down => {
            let end = line_end(text, at);
            if end == text.len() {
                return end;
            }
            let column = text[line_start(text, at)..at].chars().count();
            column_offset(text, end + 1, column)
        }
    }
}

/// Pasted text without control characters other than new lines and tabs;
/// Windows line endings become `\n`.
fn paste_text(text: &str) -> String {
    text.replace("\r\n", "\n")
        .chars()
        .filter(|&c| c == '\n' || c == '\t' || !c.is_control())
        .collect()
}

/// First annotation Tab index: after the detail pane and the saved-filter
/// panel that follows it.
const FIRST_TAB_INDEX: isize = super::saved_filters::TAB_INDEX + 1;

/// Tab index after the five annotation controls; later panels start here.
pub(super) const END_TAB_INDEX: isize = FIRST_TAB_INDEX + 5;

impl Annotate {
    /// Focus targets come after the detail pane and the saved-filter panel
    /// that follows it in the Tab order: color choices, note, Save, Revert,
    /// Remove.
    pub(super) fn new(cx: &mut Context<WorkbenchView>) -> Self {
        let first = FIRST_TAB_INDEX;
        Self {
            colors_focus: cx.focus_handle().tab_index(first).tab_stop(true),
            note_focus: cx.focus_handle().tab_index(first + 1).tab_stop(true),
            save_focus: cx.focus_handle().tab_index(first + 2).tab_stop(true),
            revert_focus: cx.focus_handle().tab_index(first + 3).tab_stop(true),
            remove_focus: cx.focus_handle().tab_index(first + 4).tab_stop(true),
            drafts: HashMap::new(),
            stored: HashMap::new(),
            load_errors: HashMap::new(),
            save_errors: HashMap::new(),
            loading: None,
            load_task: None,
            save_epoch: 0,
            saving: None,
            caret: None,
        }
    }

    /// Anchor and cursor of the note caret for `key` in `note`.
    fn note_caret(&self, key: &AnnotationKey, note: &str) -> (usize, usize) {
        match &self.caret {
            Some(caret) if caret.key == *key => (
                clamp_offset(note, caret.anchor),
                clamp_offset(note, caret.cursor),
            ),
            _ => (note.len(), note.len()),
        }
    }

    /// The selected byte range of the note (empty at the caret).
    fn note_selection(&self, key: &AnnotationKey, note: &str) -> Range<usize> {
        let (anchor, cursor) = self.note_caret(key, note);
        anchor.min(cursor)..anchor.max(cursor)
    }

    fn set_caret(&mut self, key: AnnotationKey, anchor: usize, cursor: usize) {
        self.caret = Some(NoteCaret {
            key,
            anchor,
            cursor,
        });
    }

    /// Forgets stored annotations and reads in flight when a project action
    /// starts; they are read again from the next open project. Drafts, and
    /// a save in flight, are kept: both stay bound to their own project.
    pub(super) fn forget_stored(&mut self) {
        self.stored.clear();
        self.load_errors.clear();
        self.loading = None;
        self.load_task = None;
    }

    /// The draft if there is one, else the stored annotation, if known.
    fn shown(&self, key: &AnnotationKey) -> Option<&Annotation> {
        self.drafts.get(key).or_else(|| self.stored.get(key))
    }

    /// Whether the draft of `key` differs from its stored annotation.
    fn unsaved(&self, key: &AnnotationKey) -> bool {
        self.drafts
            .get(key)
            .is_some_and(|draft| self.stored.get(key) != Some(draft))
    }
}

impl WorkbenchView {
    /// The exchange the detail pane shows, in the open browse session.
    pub(super) fn annotation_key(&self) -> Option<AnnotationKey> {
        let session = &self.browse.as_ref()?.session;
        let DetailPane::Loaded(loaded) = session.detail() else {
            return None;
        };
        Some((session.project_id().clone(), loaded.detail.summary.id))
    }

    /// Reads the stored annotation of the selected exchange on the detail
    /// connection. Called when the selection changes.
    pub(super) fn load_annotation(&mut self, cx: &mut Context<Self>) {
        let Some(browse) = self.browse.as_ref() else {
            return;
        };
        let Some(exchange_id) = browse.session.selected() else {
            return;
        };
        let key = (browse.session.project_id().clone(), exchange_id);
        let reader = browse.detail_reader.clone();
        let executor = cx.background_executor().clone();
        let epoch = self.annotate.save_epoch;
        self.annotate.loading = Some(key.clone());
        self.annotate.load_task = Some(cx.spawn(async move |this, cx| {
            let read = browse::run_read(executor, reader, move |r| r.read_annotation(exchange_id));
            let Some((result, _stats)) = read.await else {
                return;
            };
            this.update(cx, |this, cx| {
                let state = &mut this.annotate;
                if state.loading.as_ref() != Some(&key) {
                    return;
                }
                state.loading = None;
                match result {
                    // A save that finished meanwhile stored a newer value.
                    Ok(_) if state.save_epoch != epoch && state.stored.contains_key(&key) => {}
                    Ok(stored) => {
                        state.load_errors.remove(&key);
                        let stored = stored.map(|s| s.annotation).unwrap_or_default();
                        if state.drafts.get(&key) == Some(&stored) {
                            state.drafts.remove(&key);
                        }
                        state.stored.insert(key, stored);
                    }
                    Err(err) => {
                        state.load_errors.insert(key, err.to_string());
                    }
                }
                cx.notify();
            })
            .ok();
        }));
    }

    /// Moves focus to the detail pane when it is on an annotation control
    /// that is no longer shown (the project closed or the detail is being
    /// read), so the window's shortcuts keep working. Called before render.
    pub(super) fn restore_annotation_focus(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = &self.annotate;
        let focused = [
            &state.colors_focus,
            &state.note_focus,
            &state.save_focus,
            &state.revert_focus,
            &state.remove_focus,
        ]
        .into_iter()
        .any(|handle| handle.is_focused(window));
        if focused && self.annotation_key().is_none() {
            window.focus(&self.detail_focus, cx);
        }
    }

    /// Ctrl+3: focuses the note of the shown exchange.
    pub(super) fn focus_annotation_note(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.annotation_key().is_some() {
            window.focus(&self.annotate.note_focus, cx);
        } else {
            self.report(
                "Select an exchange and wait for its detail to annotate it.".to_string(),
                cx,
            );
        }
    }

    /// Applies `edit` to the draft of the shown exchange, starting it from
    /// the stored annotation. Refused while that annotation is being read.
    /// Returns whether the edit was applied.
    fn edit_annotation(
        &mut self,
        edit: impl FnOnce(&mut Annotation),
        cx: &mut Context<Self>,
    ) -> bool {
        let Some(key) = self.annotation_key() else {
            return false;
        };
        let state = &mut self.annotate;
        let base = match state.stored.get(&key) {
            Some(stored) => stored.clone(),
            None if state.load_errors.contains_key(&key) => Annotation::default(),
            None => {
                self.report(
                    "The annotation is still being read; try again in a moment.".to_string(),
                    cx,
                );
                return false;
            }
        };
        let mut draft = state.drafts.remove(&key).unwrap_or_else(|| base.clone());
        edit(&mut draft);
        if draft != base || !state.stored.contains_key(&key) {
            state.drafts.insert(key, draft);
        }
        cx.notify();
        true
    }

    fn set_annotation_color(&mut self, color: Option<AnnotationColor>, cx: &mut Context<Self>) {
        self.edit_annotation(|draft| draft.color = color, cx);
    }

    /// The shown exchange and the note shown for it (empty while unknown).
    fn shown_note(&self) -> Option<(AnnotationKey, String)> {
        let key = self.annotation_key()?;
        let note = self
            .annotate
            .shown(&key)
            .map(|a| a.note.clone())
            .unwrap_or_default();
        Some((key, note))
    }

    /// Replaces the range `pick` chooses from the note's selection (and
    /// caret) with `text`, then puts the caret after the inserted text.
    fn replace_note(
        &mut self,
        pick: impl FnOnce(&str, Range<usize>, usize) -> Range<usize>,
        text: &str,
        cx: &mut Context<Self>,
    ) {
        let Some((key, note)) = self.shown_note() else {
            return;
        };
        let (_, cursor) = self.annotate.note_caret(&key, &note);
        let range = pick(&note, self.annotate.note_selection(&key, &note), cursor);
        if range.is_empty() && text.is_empty() {
            return;
        }
        let at = range.start + text.len();
        let applied = self.edit_annotation(
            |draft| {
                // The draft starts from the shown note, so `range` fits it.
                draft.note.replace_range(range, text);
            },
            cx,
        );
        if applied {
            self.annotate.set_caret(key, at, at);
        }
    }

    /// Inserts `text` at the caret, replacing the selection.
    fn insert_note_text(&mut self, text: &str, cx: &mut Context<Self>) {
        self.replace_note(|_, selection, _| selection, text, cx);
    }

    /// Deletes the selection, or the char before (`forward == false`) or
    /// after the caret.
    fn delete_note_char(&mut self, forward: bool, cx: &mut Context<Self>) {
        self.replace_note(
            |note, selection, cursor| {
                if !selection.is_empty() {
                    selection
                } else if forward {
                    cursor..moved(note, cursor, Motion::Right)
                } else {
                    moved(note, cursor, Motion::Left)..cursor
                }
            },
            "",
            cx,
        );
    }

    /// Moves the caret; with `extend`, the selection grows from its anchor.
    /// Without it, Left and Right collapse a selection to its edge.
    fn move_note_caret(&mut self, motion: Motion, extend: bool, cx: &mut Context<Self>) {
        let Some((key, note)) = self.shown_note() else {
            return;
        };
        let (anchor, cursor) = self.annotate.note_caret(&key, &note);
        let selection = anchor.min(cursor)..anchor.max(cursor);
        let (anchor, cursor) = match motion {
            _ if extend => (anchor, moved(&note, cursor, motion)),
            Motion::Left if !selection.is_empty() => (selection.start, selection.start),
            Motion::Right if !selection.is_empty() => (selection.end, selection.end),
            _ => {
                let at = moved(&note, cursor, motion);
                (at, at)
            }
        };
        self.annotate.set_caret(key, anchor, cursor);
        cx.notify();
    }

    fn select_all_note(&mut self, cx: &mut Context<Self>) {
        let Some((key, note)) = self.shown_note() else {
            return;
        };
        self.annotate.set_caret(key, 0, note.len());
        cx.notify();
    }

    /// The selected note text, if any.
    fn selected_note_text(&self) -> Option<String> {
        let (key, note) = self.shown_note()?;
        let selection = self.annotate.note_selection(&key, &note);
        (!selection.is_empty()).then(|| note[selection].to_string())
    }

    /// Copies the selected note text. With no selection the clipboard is
    /// left unchanged: nothing else, least of all body bytes, is copied.
    fn copy_note(&mut self, cx: &mut Context<Self>) {
        match self.selected_note_text() {
            Some(text) => cx.write_to_clipboard(ClipboardItem::new_string(text)),
            None => self.report(
                "Nothing to copy: select note text first (Shift+arrows).".to_string(),
                cx,
            ),
        }
    }

    /// Cuts the selected note text; does nothing without a selection.
    fn cut_note(&mut self, cx: &mut Context<Self>) {
        let Some(text) = self.selected_note_text() else {
            return;
        };
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.insert_note_text("", cx);
    }

    /// Pastes clipboard text at the caret, replacing the selection.
    fn paste_note(&mut self, cx: &mut Context<Self>) {
        let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) else {
            return;
        };
        self.insert_note_text(&paste_text(&text), cx);
    }

    fn step_annotation_color(&mut self, delta: isize, cx: &mut Context<Self>) {
        let Some(key) = self.annotation_key() else {
            return;
        };
        let current = self.annotate.shown(&key).and_then(|a| a.color);
        let index = CHOICES.iter().position(|c| *c == current).unwrap_or(0) as isize;
        let next = (index + delta).rem_euclid(CHOICES.len() as isize) as usize;
        self.set_annotation_color(CHOICES[next], cx);
    }

    /// Saves the draft of the shown exchange.
    fn save_annotation(&mut self, cx: &mut Context<Self>) {
        let Some(key) = self.annotation_key() else {
            return;
        };
        if !self.annotate.unsaved(&key) {
            self.report("The annotation has no unsaved changes.".to_string(), cx);
            return;
        }
        let requested = self.annotate.drafts[&key].clone();
        self.start_annotation_save(key, requested, false, cx);
    }

    /// Discards the draft of the shown exchange.
    fn revert_annotation(&mut self, cx: &mut Context<Self>) {
        let Some(key) = self.annotation_key() else {
            return;
        };
        let had_draft = self.annotate.drafts.remove(&key).is_some();
        self.annotate.save_errors.remove(&key);
        self.report(
            if had_draft {
                "Discarded the unsaved annotation changes."
            } else {
                "The annotation has no unsaved changes."
            }
            .to_string(),
            cx,
        );
    }

    /// Clears the note and color of the shown exchange and saves at once.
    fn remove_annotation(&mut self, cx: &mut Context<Self>) {
        let Some(key) = self.annotation_key() else {
            return;
        };
        let stored_empty = self
            .annotate
            .stored
            .get(&key)
            .is_some_and(Annotation::is_empty);
        if stored_empty
            && self
                .annotate
                .drafts
                .get(&key)
                .is_none_or(Annotation::is_empty)
        {
            self.annotate.drafts.remove(&key);
            self.report("The exchange has no annotation to remove.".to_string(), cx);
            return;
        }
        self.annotate
            .drafts
            .insert(key.clone(), Annotation::default());
        self.start_annotation_save(key, Annotation::default(), true, cx);
    }

    /// Starts a save bound to `key` on the background executor.
    fn start_annotation_save(
        &mut self,
        key: AnnotationKey,
        requested: Annotation,
        removing: bool,
        cx: &mut Context<Self>,
    ) {
        let job = match self.core.begin_save_annotation(&key.0, key.1, requested) {
            Ok(job) => job,
            Err(err) => {
                self.annotate
                    .save_errors
                    .insert(key, save_error_text(&err, removing));
                self.refresh(cx);
                return;
            }
        };
        self.annotate.save_errors.remove(&key);
        self.annotate.saving = Some(Saving { key, removing });
        let work = cx.background_executor().spawn(async move { job.run() });
        // Detached: the core must see every outcome, even after the
        // selection or the project changed.
        cx.spawn(async move |this, cx| {
            let outcome = work.await;
            this.update(cx, |this, cx| {
                let key = (outcome.project_id().clone(), outcome.exchange_id());
                let requested = outcome.requested().clone();
                let removing = this
                    .annotate
                    .saving
                    .take()
                    .is_some_and(|s| s.key == key && s.removing);
                let result = this.core.finish_save_annotation(outcome);
                let state = &mut this.annotate;
                state.save_epoch += 1;
                match result {
                    Ok(saved) => {
                        let key = (saved.project_id, saved.exchange_id);
                        let now = saved.stored.map(|s| s.annotation).unwrap_or_default();
                        // Text typed while the save ran stays a draft.
                        if state
                            .drafts
                            .get(&key)
                            .is_some_and(|d| *d == requested || *d == now)
                        {
                            state.drafts.remove(&key);
                        }
                        state.save_errors.remove(&key);
                        state.load_errors.remove(&key);
                        state.stored.insert(key, now);
                    }
                    Err(err) => {
                        state
                            .save_errors
                            .insert(key, save_error_text(&err, removing));
                    }
                }
                this.refresh(cx);
            })
            .ok();
        })
        .detach();
        self.refresh(cx);
    }

    /// The Annotation section of the shown exchange.
    pub(super) fn render_annotation(
        &self,
        exchange_id: ExchangeId,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(project_id) = self.browse.as_ref().map(|b| b.session.project_id().clone()) else {
            return div().into_any_element();
        };
        let key = (project_id, exchange_id);
        let state = &self.annotate;
        let shown = state.shown(&key).cloned();
        let reading = shown.is_none() && !state.load_errors.contains_key(&key);
        let annotation = shown.unwrap_or_default();
        let unsaved = state.unsaved(&key);
        let saving = state.saving.as_ref().is_some_and(|s| s.key == key);
        let error = state.save_errors.get(&key).cloned().or_else(|| {
            state.load_errors.get(&key).map(|err| {
                format!("Could not read the stored annotation: {err}. Saving replaces it.")
            })
        });

        let colors_focused = state.colors_focus.is_focused(window);
        let note_focused = state.note_focus.is_focused(window);
        let focus_border = |focused: bool| {
            if focused {
                rgb(0xf5c2e7)
            } else {
                rgb(0x45475a)
            }
        };

        let state_text = if saving {
            Some("Saving…")
        } else if reading {
            Some("Reading annotation…")
        } else if unsaved {
            Some("Unsaved")
        } else {
            None
        };

        let chips = CHOICES.iter().enumerate().map(|(i, &choice)| {
            let checked = annotation.color == choice;
            div()
                .id(("annotation-color", i))
                .test_support()
                .role(Role::RadioButton)
                .aria_label(choice_label(choice))
                .aria_toggled(if checked {
                    accesskit::Toggled::True
                } else {
                    accesskit::Toggled::False
                })
                .aria_position_in_set(i + 1)
                .aria_size_of_set(CHOICES.len())
                .cursor_pointer()
                .flex()
                .items_center()
                .gap_1()
                .px_1()
                .rounded_sm()
                .border_1()
                .border_color(if checked {
                    rgb(0xcdd6f4)
                } else {
                    rgb(0x313244)
                })
                .when(checked, |d| d.bg(rgb(0x45475a)))
                .on_click(cx.listener(move |this, _, window, cx| {
                    window.focus(&this.annotate.colors_focus, cx);
                    this.set_annotation_color(choice, cx);
                }))
                .child(match choice {
                    Some(color) => div().size(px(10.)).rounded_sm().bg(swatch(color)),
                    None => div()
                        .size(px(10.))
                        .rounded_sm()
                        .border_1()
                        .border_color(rgb(0x9399b2)),
                })
                .child(choice_label(choice))
        });

        let placeholder = annotation.note.is_empty() && !note_focused;
        let lines: Vec<AnyElement> = if placeholder {
            vec![note_line(vec!["Add a note (Ctrl+3)".into_any_element()])]
        } else {
            let note = annotation.note.as_str();
            let (_, cursor) = state.note_caret(&key, note);
            let selection = state.note_selection(&key, note);
            let mut start = 0;
            note.split('\n')
                .map(|line| {
                    let end = start + line.len();
                    let line_selection =
                        selection.start.clamp(start, end)..selection.end.clamp(start, end);
                    let caret = (note_focused && (start..=end).contains(&cursor)).then_some(cursor);
                    // Cut the line at the selection edges and the caret.
                    let mut cuts = vec![start, line_selection.start, line_selection.end, end];
                    cuts.extend(caret);
                    cuts.sort_unstable();
                    cuts.dedup();
                    let mut parts: Vec<AnyElement> = Vec::new();
                    for pair in cuts.windows(2) {
                        if caret == Some(pair[0]) {
                            parts.push(caret_mark());
                        }
                        let text = note[pair[0]..pair[1]].to_string();
                        let selected =
                            line_selection.start <= pair[0] && pair[1] <= line_selection.end;
                        parts.push(
                            div()
                                .when(selected, |d| d.bg(rgb(0x585b70)))
                                .child(text)
                                .into_any_element(),
                        );
                    }
                    if caret == Some(end) {
                        parts.push(caret_mark());
                    }
                    start = end + 1;
                    note_line(parts)
                })
                .collect()
        };

        let button = |id: &'static str,
                      context: &'static str,
                      label: &'static str,
                      text: &'static str,
                      focus: &FocusHandle| {
            let focused = focus.is_focused(window);
            div()
                .id(id)
                .test_support()
                .role(Role::Button)
                .aria_label(label)
                .key_context(context)
                .track_focus(focus)
                .cursor_pointer()
                .px_2()
                .rounded_sm()
                .border_1()
                .border_color(focus_border(focused))
                .when(focused, |d| d.bg(rgb(0x45475a)))
                .hover(|d| d.bg(rgb(0x313244)))
                .child(text)
        };

        div()
            .id("annotation")
            .test_support()
            .role(Role::Group)
            .aria_label("Annotation")
            .key_context("Annotation")
            .on_action(cx.listener(|this, _: &SaveAnnotation, _w, cx| this.save_annotation(cx)))
            .on_action(cx.listener(|this, _: &RevertAnnotation, _w, cx| this.revert_annotation(cx)))
            .on_action(cx.listener(|this, _: &RemoveAnnotation, _w, cx| this.remove_annotation(cx)))
            .flex()
            .flex_col()
            .gap_1()
            .mx_2()
            .mb_1()
            .p_1()
            .rounded_sm()
            .border_1()
            .border_color(rgb(0x313244))
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .child(div().text_color(rgb(0xf5e0dc)).child("Annotation"))
                    .when_some(state_text, |d, text| {
                        d.child(
                            div()
                                .id("annotation-state")
                                .test_support()
                                .role(Role::Status)
                                .aria_label(if text == "Unsaved" {
                                    "Unsaved changes"
                                } else {
                                    text
                                })
                                .text_xs()
                                .text_color(if text == "Unsaved" {
                                    rgb(0xf9e2af)
                                } else {
                                    rgb(0x9399b2)
                                })
                                .child(text),
                        )
                    })
                    .child(
                        div()
                            .min_w_0()
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .text_xs()
                            .text_color(rgb(0x9399b2))
                            .child("Ctrl+3 note · Enter new line · Ctrl+S save · Left/Right color"),
                    ),
            )
            .child(
                div()
                    .id("annotation-colors")
                    .test_support()
                    .role(Role::RadioGroup)
                    .aria_label("Annotation color")
                    .aria_value(choice_label(annotation.color))
                    .key_context("AnnotationColors")
                    .track_focus(&state.colors_focus)
                    .on_action(
                        cx.listener(|this, _: &NextColor, _w, cx| {
                            this.step_annotation_color(1, cx)
                        }),
                    )
                    .on_action(
                        cx.listener(|this, _: &PrevColor, _w, cx| {
                            this.step_annotation_color(-1, cx)
                        }),
                    )
                    // Up/Down step the colors too, instead of moving the
                    // body cursor of the enclosing detail pane.
                    .on_action(
                        cx.listener(|this, _: &SelectNext, _w, cx| {
                            this.step_annotation_color(1, cx)
                        }),
                    )
                    .on_action(cx.listener(|this, _: &SelectPrev, _w, cx| {
                        this.step_annotation_color(-1, cx)
                    }))
                    .flex()
                    .flex_wrap()
                    .gap_1()
                    .p_0p5()
                    .rounded_sm()
                    .border_1()
                    .border_color(if colors_focused {
                        rgb(0xf5c2e7)
                    } else {
                        rgb(0x1e1e2e)
                    })
                    .text_xs()
                    .children(chips),
            )
            .child(
                div()
                    .id("annotation-note")
                    .test_support()
                    .role(Role::MultilineTextInput)
                    .aria_label("Annotation note")
                    .aria_value(annotation.note.clone())
                    .aria_placeholder("Add a note")
                    .key_context(NOTE_CONTEXT)
                    .track_focus(&state.note_focus)
                    .on_key_down(cx.listener(|this, e: &KeyDownEvent, _w, cx| {
                        let m = &e.keystroke.modifiers;
                        if m.control || m.alt || m.platform {
                            return;
                        }
                        if let Some(ch) = &e.keystroke.key_char
                            && !ch.chars().any(char::is_control)
                        {
                            let ch = ch.clone();
                            this.insert_note_text(&ch, cx);
                            cx.stop_propagation();
                        }
                    }))
                    .on_action(cx.listener(|this, _: &NoteBackspace, _w, cx| {
                        this.delete_note_char(false, cx)
                    }))
                    .on_action(
                        cx.listener(|this, _: &NoteDelete, _w, cx| this.delete_note_char(true, cx)),
                    )
                    .on_action(
                        cx.listener(|this, _: &NoteNewline, _w, cx| {
                            this.insert_note_text("\n", cx)
                        }),
                    )
                    .on_action(note_motion::<NoteLeft>(Motion::Left, false, cx))
                    .on_action(note_motion::<NoteRight>(Motion::Right, false, cx))
                    .on_action(note_motion::<NoteUp>(Motion::Up, false, cx))
                    .on_action(note_motion::<NoteDown>(Motion::Down, false, cx))
                    .on_action(note_motion::<NoteHome>(Motion::LineStart, false, cx))
                    .on_action(note_motion::<NoteEnd>(Motion::LineEnd, false, cx))
                    .on_action(note_motion::<NoteSelectLeft>(Motion::Left, true, cx))
                    .on_action(note_motion::<NoteSelectRight>(Motion::Right, true, cx))
                    .on_action(note_motion::<NoteSelectUp>(Motion::Up, true, cx))
                    .on_action(note_motion::<NoteSelectDown>(Motion::Down, true, cx))
                    .on_action(note_motion::<NoteSelectHome>(Motion::LineStart, true, cx))
                    .on_action(note_motion::<NoteSelectEnd>(Motion::LineEnd, true, cx))
                    .on_action(
                        cx.listener(|this, _: &NoteSelectAll, _w, cx| this.select_all_note(cx)),
                    )
                    .on_action(cx.listener(|this, _: &NoteCopy, _w, cx| this.copy_note(cx)))
                    .on_action(cx.listener(|this, _: &NoteCut, _w, cx| this.cut_note(cx)))
                    .on_action(cx.listener(|this, _: &NotePaste, _w, cx| this.paste_note(cx)))
                    // A body-bytes copy bound to another key (Ctrl+C on
                    // macOS) stops here and copies nothing.
                    .on_action(cx.listener(|_, _: &CopyBytes, _w, _cx| {}))
                    .on_click(cx.listener(|this, _, w, cx| w.focus(&this.annotate.note_focus, cx)))
                    .min_h(px(40.))
                    .max_h(px(96.))
                    .overflow_y_scroll()
                    .px_2()
                    .py_0p5()
                    .rounded_sm()
                    .font_family(MONO)
                    .text_xs()
                    .bg(rgb(0x11111b))
                    .border_1()
                    .border_color(focus_border(note_focused))
                    .when(placeholder, |d| d.text_color(rgb(0x6c7086)))
                    .children(lines),
            )
            .child(
                div()
                    .flex()
                    .gap_2()
                    .text_xs()
                    .child(
                        button(
                            "annotation-save",
                            "AnnotationSaveButton",
                            "Save annotation (Ctrl+S)",
                            if saving { "Saving…" } else { "Save" },
                            &state.save_focus,
                        )
                        .on_click(cx.listener(|this, _, _w, cx| this.save_annotation(cx))),
                    )
                    .child(
                        button(
                            "annotation-revert",
                            "AnnotationRevertButton",
                            "Revert unsaved annotation changes",
                            "Revert",
                            &state.revert_focus,
                        )
                        .on_click(cx.listener(|this, _, _w, cx| this.revert_annotation(cx))),
                    )
                    .child(
                        button(
                            "annotation-remove",
                            "AnnotationRemoveButton",
                            "Remove annotation (clears note and color)",
                            "Remove",
                            &state.remove_focus,
                        )
                        .on_click(cx.listener(|this, _, _w, cx| this.remove_annotation(cx))),
                    ),
            )
            .when_some(error, |d, error| {
                d.child(
                    div()
                        .id("annotation-error")
                        .test_support()
                        .role(Role::Alert)
                        .aria_label(error.clone())
                        .px_1()
                        .rounded_sm()
                        .bg(rgb(0x3b2030))
                        .text_xs()
                        .text_color(rgb(0xf38ba8))
                        .child(error),
                )
            })
            .into_any_element()
    }
}

/// Handler moving the note caret by `motion` for the action `A`.
fn note_motion<A: Action>(
    motion: Motion,
    extend: bool,
    cx: &mut Context<WorkbenchView>,
) -> impl Fn(&A, &mut Window, &mut App) + 'static {
    cx.listener(move |this, _: &A, _w, cx| this.move_note_caret(motion, extend, cx))
}

/// One line of the note, made of text parts and the caret.
fn note_line(parts: Vec<AnyElement>) -> AnyElement {
    div()
        .flex()
        .min_h(px(14.))
        .whitespace_nowrap()
        .children(parts)
        .into_any_element()
}

fn caret_mark() -> AnyElement {
    div()
        .w(px(1.))
        .h(px(14.))
        .bg(rgb(0xf5e0dc))
        .into_any_element()
}

/// Inline explanation of a failed save; the draft is always kept.
fn save_error_text(err: &ProjectError, removing: bool) -> String {
    if removing {
        format!(
            "Could not remove the annotation: {err}. The stored annotation is unchanged; Revert shows it again, or try Remove again."
        )
    } else {
        format!("Could not save: {err}. Your note is kept; try Save again.")
    }
}

#[cfg(test)]
mod tests;
