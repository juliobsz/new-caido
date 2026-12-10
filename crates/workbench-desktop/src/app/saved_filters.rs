use gpui_kit::base::Button;
use gpui_kit::prelude::*;
use gpui_kit::{AnyElement, Context, FocusHandle, Role, TestSupportExt, Window, div, rgb};
use workbench_core::browse::HISTORY_FILTER_GRAMMAR_VERSION;
use workbench_core::project::{SavedFilterError, SavedHistoryFilter};

use super::{SaveNamedFilter, SavedFilterNameBackspace, WorkbenchView};

/// Tab position of the saved-filter panel controls: after the detail pane
/// (8), so the listener, inspection, filter, retry, history and detail order
/// stays unchanged.
pub(super) const TAB_INDEX: isize = 9;

pub(super) struct SavedFilters {
    focus: FocusHandle,
    open: bool,
    name: String,
    entries: Vec<SavedHistoryFilter>,
    error: Option<String>,
}

impl SavedFilters {
    pub(super) fn new(focus: FocusHandle) -> Self {
        Self {
            focus,
            open: false,
            name: String::new(),
            entries: Vec::new(),
            error: None,
        }
    }

    pub(super) fn reset(&mut self) {
        self.open = false;
        self.name.clear();
        self.entries.clear();
        self.error = None;
    }
}

impl WorkbenchView {
    pub(super) fn load_saved_filters(&mut self) {
        match self.core.saved_history_filters() {
            Ok(entries) => self.saved_filters.entries = entries,
            Err(err) => {
                self.saved_filters.error = Some(format!("Could not load saved filters. {err}"))
            }
        }
    }

    pub(super) fn toggle_saved_filters(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.core.project_info().is_none() || self.core.project_busy() {
            return;
        }
        self.saved_filters.open = !self.saved_filters.open;
        let focus = if self.saved_filters.open {
            &self.saved_filters.focus
        } else {
            &self.filter_focus
        };
        window.focus(focus, cx);
        cx.notify();
    }

    fn save_named_filter(&mut self, cx: &mut Context<Self>) {
        self.saved_filters.error = None;
        match self
            .core
            .save_history_filter(&self.saved_filters.name, &self.filter_query)
        {
            Ok(entry) => {
                self.saved_filters.entries.push(entry);
                self.saved_filters
                    .entries
                    .sort_by(|a, b| a.name.cmp(&b.name));
                self.saved_filters.name.clear();
            }
            Err(SavedFilterError::InvalidQuery(error)) => self.show_filter_error(&error),
            Err(error) => self.saved_filters.error = Some(error.to_string()),
        }
        cx.notify();
    }

    fn apply_saved_filter(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(entry) = self.saved_filters.entries.get(index) else {
            return;
        };
        if entry.grammar_version == HISTORY_FILTER_GRAMMAR_VERSION {
            self.saved_filters.error = None;
            self.update_filter(entry.query.clone(), cx);
        } else {
            self.saved_filters.error = Some(format!(
                "This saved filter uses grammar version {}. Open it with a compatible version of the workbench.",
                entry.grammar_version,
            ));
            cx.notify();
        }
    }

    fn remove_saved_filter(&mut self, index: usize, cx: &mut Context<Self>) {
        let Some(entry) = self.saved_filters.entries.get(index) else {
            return;
        };
        self.saved_filters.error = None;
        match self.core.remove_history_filter(&entry.name) {
            Ok(()) => {
                self.saved_filters.entries.remove(index);
            }
            Err(error) => self.saved_filters.error = Some(error.to_string()),
        }
        cx.notify();
    }

    pub(super) fn render_saved_filter_button(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        self.core.project_info()?;
        Some(
            button("saved-filters", "Saved filters", "Saved filters")
                .tab_stop(false)
                .on_click(cx.listener(|this, _, window, cx| this.toggle_saved_filters(window, cx)))
                .into_any_element(),
        )
    }

    pub(super) fn render_saved_filters(
        &self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.saved_filters.open {
            if self.saved_filters.focus.is_focused(window) {
                window.focus(&self.filter_focus, cx);
            }
            return None;
        }
        let name_focused = self.saved_filters.focus.is_focused(window);
        let name = if name_focused {
            format!("{}▏", self.saved_filters.name)
        } else if self.saved_filters.name.is_empty() {
            "Filter name".into()
        } else {
            self.saved_filters.name.clone()
        };
        let rows = self
            .saved_filters
            .entries
            .iter()
            .enumerate()
            .map(|(index, entry)| {
                div()
                    .flex()
                    .gap_2()
                    .items_center()
                    .child(div().flex_1().overflow_hidden().child(entry.name.clone()))
                    .child(
                        button(
                            ("saved-filter-apply", index),
                            format!("Apply {}", entry.name),
                            "Apply",
                        )
                        .on_click(
                            cx.listener(move |this, _, _, cx| this.apply_saved_filter(index, cx)),
                        ),
                    )
                    .child(
                        button(
                            ("saved-filter-remove", index),
                            format!("Remove {}", entry.name),
                            "Remove",
                        )
                        .on_click(cx.listener(
                            move |this, _, window, cx| {
                                this.remove_saved_filter(index, cx);
                                window.focus(&this.saved_filters.focus, cx);
                            },
                        )),
                    )
            })
            .collect::<Vec<_>>();

        Some(
            div()
                .id("saved-filter-panel")
                .test_support()
                .flex()
                .flex_col()
                .gap_1()
                .px_3()
                .py_1()
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap_2()
                        .child(
                            div()
                                .id("saved-filter-name")
                                .test_support()
                                .role(Role::TextInput)
                                .aria_label("Saved filter name")
                                .aria_value(self.saved_filters.name.clone())
                                .track_focus(&self.saved_filters.focus)
                                .key_context("SavedFilterName")
                                .on_click(cx.listener(|this, _, window, cx| {
                                    window.focus(&this.saved_filters.focus, cx)
                                }))
                                .on_key_down(cx.listener(
                                    |this, event: &gpui_kit::KeyDownEvent, _, cx| {
                                        if let Some(text) = &event.keystroke.key_char
                                            && !text.chars().any(char::is_control)
                                        {
                                            this.saved_filters.name.push_str(text);
                                            cx.notify();
                                            cx.stop_propagation();
                                        }
                                    },
                                ))
                                .on_action(cx.listener(
                                    |this, _: &SavedFilterNameBackspace, _, cx| {
                                        this.saved_filters.name.pop();
                                        cx.notify();
                                    },
                                ))
                                .on_action(cx.listener(|this, _: &SaveNamedFilter, _, cx| {
                                    this.save_named_filter(cx)
                                }))
                                .flex_1()
                                .px_2()
                                .border_1()
                                .border_color(if name_focused {
                                    rgb(0xf5c2e7)
                                } else {
                                    rgb(0x45475a)
                                })
                                .child(name),
                        )
                        .child(
                            button(
                                "saved-filter-save",
                                "Save current filter",
                                "Save current filter",
                            )
                            .on_click(cx.listener(|this, _, _, cx| this.save_named_filter(cx))),
                        ),
                )
                .when_some(self.saved_filters.error.clone(), |panel, error| {
                    panel.child(
                        div()
                            .id("saved-filter-error")
                            .test_support()
                            .role(Role::Alert)
                            .aria_label(error.clone())
                            .text_color(rgb(0xf9e2af))
                            .child(error),
                    )
                })
                .when(!rows.is_empty(), |panel| {
                    panel.child(
                        div()
                            .id("saved-filter-list")
                            .max_h(gpui_kit::px(112.))
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .gap_1()
                            .children(rows),
                    )
                })
                .into_any_element(),
        )
    }
}

fn button(
    id: impl Into<gpui_kit::ElementId>,
    label: impl Into<gpui_kit::SharedString>,
    text: &'static str,
) -> Button {
    Button::new(id)
        .accessibility_label(label)
        .tab_index(TAB_INDEX)
        .cursor_pointer()
        .px_2()
        .border_1()
        .border_color(rgb(0x45475a))
        .rounded_sm()
        .hover(|d| d.bg(rgb(0x313244)))
        .child(text)
}
