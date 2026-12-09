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

use super::{MONO, SelectFirst, SelectLast, SelectNext, SelectPrev, WorkbenchView, browse};
use gpui_kit::{prelude::*, *};
use std::collections::HashMap;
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
        NoteNewline,
        NextColor,
        PrevColor,
    ]
);

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-3", FocusAnnotationNote, None),
        KeyBinding::new("ctrl-s", SaveAnnotation, Some("Annotation")),
        KeyBinding::new("backspace", NoteBackspace, Some("AnnotationNote")),
        KeyBinding::new("enter", NoteNewline, Some("AnnotationNote")),
        KeyBinding::new("right", NextColor, Some("AnnotationColors")),
        KeyBinding::new("left", PrevColor, Some("AnnotationColors")),
        KeyBinding::new("enter", SaveAnnotation, Some("AnnotationSaveButton")),
        KeyBinding::new("space", SaveAnnotation, Some("AnnotationSaveButton")),
        KeyBinding::new("enter", RevertAnnotation, Some("AnnotationRevertButton")),
        KeyBinding::new("space", RevertAnnotation, Some("AnnotationRevertButton")),
        KeyBinding::new("enter", RemoveAnnotation, Some("AnnotationRemoveButton")),
        KeyBinding::new("space", RemoveAnnotation, Some("AnnotationRemoveButton")),
    ]);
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
}

impl Annotate {
    /// Focus targets follow the detail pane (tab index 5) in the Tab order:
    /// color choices, note, Save, Revert, Remove.
    pub(super) fn new(cx: &mut Context<WorkbenchView>) -> Self {
        Self {
            colors_focus: cx.focus_handle().tab_index(6).tab_stop(true),
            note_focus: cx.focus_handle().tab_index(7).tab_stop(true),
            save_focus: cx.focus_handle().tab_index(8).tab_stop(true),
            revert_focus: cx.focus_handle().tab_index(9).tab_stop(true),
            remove_focus: cx.focus_handle().tab_index(10).tab_stop(true),
            drafts: HashMap::new(),
            stored: HashMap::new(),
            load_errors: HashMap::new(),
            save_errors: HashMap::new(),
            loading: None,
            load_task: None,
            save_epoch: 0,
            saving: None,
        }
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
    fn edit_annotation(&mut self, edit: impl FnOnce(&mut Annotation), cx: &mut Context<Self>) {
        let Some(key) = self.annotation_key() else {
            return;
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
                return;
            }
        };
        let mut draft = state.drafts.remove(&key).unwrap_or_else(|| base.clone());
        edit(&mut draft);
        if draft != base || !state.stored.contains_key(&key) {
            state.drafts.insert(key, draft);
        }
        cx.notify();
    }

    fn set_annotation_color(&mut self, color: Option<AnnotationColor>, cx: &mut Context<Self>) {
        self.edit_annotation(|draft| draft.color = color, cx);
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

        let mut lines: Vec<String> = annotation.note.split('\n').map(str::to_string).collect();
        let placeholder = annotation.note.is_empty() && !note_focused;
        if placeholder {
            lines = vec!["Add a note (Ctrl+3)".to_string()];
        } else if note_focused && let Some(last) = lines.last_mut() {
            last.push('▏');
        }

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
                    .key_context("AnnotationNote")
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
                            this.edit_annotation(|draft| draft.note.push_str(&ch), cx);
                            cx.stop_propagation();
                        }
                    }))
                    .on_action(cx.listener(|this, _: &NoteBackspace, _w, cx| {
                        this.edit_annotation(
                            |draft| {
                                draft.note.pop();
                            },
                            cx,
                        )
                    }))
                    .on_action(cx.listener(|this, _: &NoteNewline, _w, cx| {
                        this.edit_annotation(|draft| draft.note.push('\n'), cx)
                    }))
                    // Navigation keys of the detail pane do nothing here.
                    .on_action(cx.listener(|_, _: &SelectNext, _w, _cx| {}))
                    .on_action(cx.listener(|_, _: &SelectPrev, _w, _cx| {}))
                    .on_action(cx.listener(|_, _: &SelectFirst, _w, _cx| {}))
                    .on_action(cx.listener(|_, _: &SelectLast, _w, _cx| {}))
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
                    .children(
                        lines
                            .into_iter()
                            .map(|line| div().min_h(px(14.)).whitespace_nowrap().child(line)),
                    ),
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
