//! Per-project scope labels (M4.1 "Scope", `docs/scope.md`): the scope panel
//! that sets, changes and removes in/out rules for hosts and URLs, and the
//! label of each stored exchange in the history and detail.
//!
//! Scope is offline organization only. Labels are computed from the history
//! summaries already loaded (authority and path), never from headers or
//! bodies, and they never affect capture or forwarding. Rule reads and
//! changes are small single-table operations, so they run synchronously on
//! the UI thread.

use gpui_kit::{prelude::*, *};
use workbench_core::{
    ExchangeSummary, ProjectId, ProjectState, ScopeKind, ScopeLabel, ScopeRuleId, ScopeRules,
};

use super::{MONO, SelectNext, SelectPrev, WorkbenchView};

actions!(
    scope,
    [
        ToggleScopePanel,
        ScopeBackspace,
        ScopeSubmit,
        ScopeCancel,
        ScopeActivate,
        ScopeEditRule,
        ScopeRemoveRule,
    ]
);

/// One-line pattern grammar shown under the input.
pub(super) const GRAMMAR_HINT: &str = "Patterns: example.com (any port) · example.com:8443 · *.example.com (subdomains only) · [::1]:8080 · example.com/api/ (path prefix). No http:// or https://. Out rules win over in rules. Labels organize stored history only; capture is unchanged.";

pub(super) fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-shift-s", ToggleScopePanel, None),
        KeyBinding::new("escape", ScopeCancel, Some("ScopePanel")),
        KeyBinding::new("backspace", ScopeBackspace, Some("ScopeInput")),
        KeyBinding::new("enter", ScopeSubmit, Some("ScopeInput")),
        KeyBinding::new("enter", ScopeActivate, Some("ScopeButton")),
        KeyBinding::new("space", ScopeActivate, Some("ScopeButton")),
        KeyBinding::new("enter", ScopeEditRule, Some("ScopeRules")),
        KeyBinding::new("delete", ScopeRemoveRule, Some("ScopeRules")),
    ]);
}

/// Focus targets of the scope panel, in Tab order. They share the listener
/// button's tab index, so the panel, which renders below the toolbar, sits
/// between the listener controls and the history filter.
pub(super) struct ScopeFocus {
    pub(super) input: FocusHandle,
    pub(super) kind: FocusHandle,
    pub(super) submit: FocusHandle,
    pub(super) cancel: FocusHandle,
    pub(super) rules: FocusHandle,
    pub(super) change: FocusHandle,
    pub(super) remove: FocusHandle,
    pub(super) hide: FocusHandle,
}

/// Scope state of the window.
pub(super) struct ScopeState {
    /// Rules of the project they were read from. Labels are shown only
    /// while that project is the open one.
    pub(super) rules: Option<(ProjectId, ScopeRules)>,
    /// Why the open project's rules could not be read.
    pub(super) load_error: Option<String>,
    pub(super) panel_open: bool,
    /// Pattern being typed; kept when a change is refused.
    pub(super) input: String,
    /// Kind of the rule being added or changed.
    pub(super) kind: ScopeKind,
    /// Selected rule in the panel list.
    pub(super) selected: Option<ScopeRuleId>,
    /// Rule loaded into the input by Change; Enter saves it.
    pub(super) editing: Option<ScopeRuleId>,
    /// Refusal of the last add, change or remove, shown in place.
    pub(super) error: Option<String>,
    pub(super) focus: ScopeFocus,
}

impl ScopeState {
    pub(super) fn new(cx: &mut Context<WorkbenchView>) -> Self {
        // The listener button's tab index (4); the selected-host inspection
        // fields hold 1-3, so a lower index would split that form.
        let handle = || cx.focus_handle().tab_index(4).tab_stop(true);
        let focus = ScopeFocus {
            input: handle(),
            kind: handle(),
            submit: handle(),
            cancel: handle(),
            rules: handle(),
            change: handle(),
            remove: handle(),
            hide: handle(),
        };
        Self {
            rules: None,
            load_error: None,
            panel_open: false,
            input: String::new(),
            kind: ScopeKind::In,
            selected: None,
            editing: None,
            error: None,
            focus,
        }
    }

    /// Forgets everything bound to the previous project.
    pub(super) fn reset(&mut self) {
        self.rules = None;
        self.load_error = None;
        self.panel_open = false;
        self.input.clear();
        self.kind = ScopeKind::In;
        self.selected = None;
        self.editing = None;
        self.error = None;
    }

    fn panel_focused(&self, window: &Window) -> bool {
        let f = &self.focus;
        [
            &f.input, &f.kind, &f.submit, &f.cancel, &f.rules, &f.change, &f.remove, &f.hide,
        ]
        .iter()
        .any(|h| h.is_focused(window))
    }
}

impl WorkbenchView {
    /// Rules of the open project, if they were read for it.
    pub(super) fn active_scope_rules(&self) -> Option<&ScopeRules> {
        let open = self.core.project_info()?;
        match &self.scope.rules {
            Some((id, rules)) if *id == open.id => Some(rules),
            _ => None,
        }
    }

    /// Label of a loaded history summary, or `None` while the open
    /// project's rules are not available.
    pub(super) fn scope_label(&self, summary: &ExchangeSummary) -> Option<ScopeLabel> {
        self.active_scope_rules()
            .map(|rules| rules.classify_summary(summary))
    }

    /// Reads the open project's rules, or clears them when none is open.
    /// Reads only the scope table.
    pub(super) fn load_scope_rules(&mut self) {
        let Some(id) = self.core.project_info().map(|info| info.id.clone()) else {
            self.scope.rules = None;
            self.scope.load_error = None;
            return;
        };
        match self.core.scope_rules() {
            Ok(rules) => {
                let ids: Vec<ScopeRuleId> = rules.rules().iter().map(|r| r.id).collect();
                let selected = self.scope.selected.filter(|id| ids.contains(id));
                self.scope.selected = selected.or_else(|| ids.first().copied());
                if self.scope.editing.is_some_and(|id| !ids.contains(&id)) {
                    self.scope.editing = None;
                }
                self.scope.rules = Some((id, rules));
                self.scope.load_error = None;
            }
            Err(err) => {
                self.scope.rules = None;
                self.scope.load_error = Some(format!("Could not read scope rules: {err}"));
            }
        }
    }

    fn scope_rule_ids(&self) -> Vec<ScopeRuleId> {
        self.active_scope_rules()
            .map(|rules| rules.rules().iter().map(|r| r.id).collect())
            .unwrap_or_default()
    }

    pub(super) fn toggle_scope_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !matches!(self.snapshot.project, ProjectState::Open(_)) {
            return;
        }
        if self.scope.panel_open {
            self.close_scope_panel(window, cx);
        } else {
            self.scope.panel_open = true;
            window.focus(&self.scope.focus.input, cx);
            cx.notify();
        }
    }

    fn close_scope_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let had_focus = self.scope.panel_focused(window);
        self.scope.panel_open = false;
        self.scope.editing = None;
        self.scope.error = None;
        if had_focus {
            window.focus(&self.history_focus, cx);
        }
        cx.notify();
    }

    pub(super) fn scope_type(&mut self, text: &str, cx: &mut Context<Self>) {
        self.scope.input.push_str(text);
        self.scope.error = None;
        cx.notify();
    }

    pub(super) fn scope_backspace(&mut self, cx: &mut Context<Self>) {
        self.scope.input.pop();
        self.scope.error = None;
        cx.notify();
    }

    pub(super) fn scope_toggle_kind(&mut self, cx: &mut Context<Self>) {
        self.scope.kind = self.scope.kind.toggled();
        cx.notify();
    }

    /// Adds the typed rule, or saves the rule loaded by Change. A refusal
    /// is shown in place and the typed text is kept.
    pub(super) fn scope_submit(&mut self, cx: &mut Context<Self>) {
        let Some(project_id) = self.scope.rules.as_ref().map(|(id, _)| id.clone()) else {
            self.scope.error = Some(
                self.scope
                    .load_error
                    .clone()
                    .unwrap_or_else(|| "Open a project to set scope rules.".to_string()),
            );
            cx.notify();
            return;
        };
        let kind = self.scope.kind;
        let result = match self.scope.editing {
            Some(id) => self
                .core
                .update_scope_rule(&project_id, id, kind, &self.scope.input),
            None => self
                .core
                .add_scope_rule(&project_id, kind, &self.scope.input),
        };
        match result {
            Ok(rule) => {
                self.scope.input.clear();
                self.scope.editing = None;
                self.scope.error = None;
                self.scope.selected = Some(rule.id);
            }
            Err(err) => self.scope.error = Some(err.to_string()),
        }
        self.refresh(cx);
    }

    /// Loads the selected rule into the input; Enter saves the change.
    pub(super) fn scope_edit_selected(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(rule) = self.scope.selected.and_then(|id| {
            self.active_scope_rules()
                .and_then(|rules| rules.rules().iter().find(|r| r.id == id).cloned())
        }) else {
            self.scope.error = Some("Select a scope rule to change.".to_string());
            cx.notify();
            return;
        };
        self.scope.input = rule.pattern.to_string();
        self.scope.kind = rule.kind;
        self.scope.editing = Some(rule.id);
        self.scope.error = None;
        window.focus(&self.scope.focus.input, cx);
        cx.notify();
    }

    /// Cancels a change in progress; without one, hides the panel.
    pub(super) fn scope_cancel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.scope.editing.take().is_some() {
            self.scope.input.clear();
            self.scope.error = None;
            window.focus(&self.scope.focus.input, cx);
            cx.notify();
        } else {
            self.close_scope_panel(window, cx);
        }
    }

    pub(super) fn scope_remove_selected(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.scope.selected else {
            self.scope.error = Some("Select a scope rule to remove.".to_string());
            cx.notify();
            return;
        };
        let Some(project_id) = self.scope.rules.as_ref().map(|(p, _)| p.clone()) else {
            return;
        };
        let ids = self.scope_rule_ids();
        match self.core.remove_scope_rule(&project_id, id) {
            Ok(()) => {
                // Select the next rule, else the previous one.
                let pos = ids.iter().position(|r| *r == id).unwrap_or(0);
                self.scope.selected = ids
                    .get(pos + 1)
                    .or_else(|| pos.checked_sub(1).and_then(|p| ids.get(p)))
                    .copied();
                if self.scope.editing == Some(id) {
                    self.scope.editing = None;
                    self.scope.input.clear();
                }
                self.scope.error = None;
            }
            Err(err) => self.scope.error = Some(err.to_string()),
        }
        self.refresh(cx);
    }

    pub(super) fn scope_move_selection(&mut self, delta: isize, cx: &mut Context<Self>) {
        let ids = self.scope_rule_ids();
        if ids.is_empty() {
            return;
        }
        let current = self
            .scope
            .selected
            .and_then(|id| ids.iter().position(|r| *r == id));
        let next = match current {
            Some(pos) => pos.saturating_add_signed(delta).min(ids.len() - 1),
            None => 0,
        };
        self.scope.selected = Some(ids[next]);
        cx.notify();
    }

    // --- rendering -------------------------------------------------------------

    pub(super) fn render_scope_toolbar_button(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !matches!(self.snapshot.project, ProjectState::Open(_)) {
            return None;
        }
        let count = self.active_scope_rules().map_or(0, |r| r.rules().len());
        let text = format!("Scope ({count})");
        Some(
            div()
                .id("scope-toggle")
                .test_support()
                .role(Role::Button)
                .aria_label(format!(
                    "Scope rules: {count} (Ctrl+Shift+S {} the scope panel)",
                    if self.scope.panel_open {
                        "hides"
                    } else {
                        "shows"
                    }
                ))
                .cursor_pointer()
                .px_2()
                .rounded_sm()
                .border_1()
                .border_color(rgb(0x45475a))
                .when(self.scope.panel_open, |d| d.bg(rgb(0x313244)))
                .hover(|d| d.bg(rgb(0x313244)))
                .on_click(cx.listener(|this, _, w, cx| this.toggle_scope_panel(w, cx)))
                .child(text)
                .into_any_element(),
        )
    }

    pub(super) fn render_scope_panel(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.scope.panel_open || !matches!(self.snapshot.project, ProjectState::Open(_)) {
            return None;
        }
        let f = &self.scope.focus;
        let input_focused = f.input.is_focused(window);
        let editing = self.scope.editing.is_some();
        let kind = self.scope.kind;
        let input_display = if input_focused {
            format!("{}▏", self.scope.input)
        } else if self.scope.input.is_empty() {
            "example.com, *.example.com or example.com/api/".to_string()
        } else {
            self.scope.input.clone()
        };
        let input_label = if editing {
            "Change scope rule pattern (Enter saves, Escape cancels)"
        } else {
            "New scope rule pattern (Enter adds, Escape hides the panel)"
        };

        let input = div()
            .id("scope-pattern")
            .test_support()
            .role(Role::TextInput)
            .aria_label(input_label)
            .aria_value(self.scope.input.clone())
            .aria_placeholder("example.com")
            .key_context("ScopeInput")
            .track_focus(&f.input)
            .on_key_down(cx.listener(|this, e: &KeyDownEvent, _w, cx| {
                let m = &e.keystroke.modifiers;
                if m.control || m.alt || m.platform {
                    return;
                }
                if let Some(ch) = &e.keystroke.key_char
                    && !ch.chars().any(char::is_control)
                {
                    this.scope_type(ch, cx);
                    cx.stop_propagation();
                }
            }))
            .on_action(cx.listener(|this, _: &ScopeBackspace, _w, cx| this.scope_backspace(cx)))
            .on_action(cx.listener(|this, _: &ScopeSubmit, _w, cx| this.scope_submit(cx)))
            .on_click(cx.listener(|this, _, w, cx| w.focus(&this.scope.focus.input, cx)))
            .flex_1()
            .min_w(px(200.))
            .px_2()
            .py_0p5()
            .rounded_sm()
            .font_family(MONO)
            .text_xs()
            .bg(rgb(0x11111b))
            .border_1()
            .border_color(focus_border(input_focused))
            .when(self.scope.input.is_empty() && !input_focused, |d| {
                d.text_color(rgb(0x6c7086))
            })
            .child(input_display);

        let kind_text = format!("Kind: {}", kind.label());
        let kind_button = scope_button(
            "scope-kind",
            format!(
                "Rule kind: {} (Enter or Space switches to {})",
                kind.label(),
                kind.toggled().label()
            ),
            kind_text,
            &f.kind,
            window,
            kind_color(kind),
            cx.listener(|this, _, _w, cx| this.scope_toggle_kind(cx)),
            cx.listener(|this, _: &ScopeActivate, _w, cx| this.scope_toggle_kind(cx)),
        );
        let (submit_text, submit_label) = if editing {
            ("Save change", "Save the changed scope rule (Enter)")
        } else {
            ("Add rule", "Add the scope rule (Enter)")
        };
        let submit_button = scope_button(
            "scope-submit",
            submit_label.to_string(),
            submit_text.to_string(),
            &f.submit,
            window,
            rgb(0x89b4fa),
            cx.listener(|this, _, _w, cx| this.scope_submit(cx)),
            cx.listener(|this, _: &ScopeActivate, _w, cx| this.scope_submit(cx)),
        );
        let cancel_button = editing.then(|| {
            scope_button(
                "scope-cancel",
                "Cancel changing the scope rule (Escape)".to_string(),
                "Cancel".to_string(),
                &f.cancel,
                window,
                rgb(0x6c7086),
                cx.listener(|this, _, w, cx| this.scope_cancel(w, cx)),
                cx.listener(|this, _: &ScopeActivate, w, cx| this.scope_cancel(w, cx)),
            )
        });

        let editor = div()
            .flex()
            .items_center()
            .gap_2()
            .child(input)
            .child(kind_button)
            .child(submit_button)
            .children(cancel_button);

        let rules = self.active_scope_rules();
        let rule_list: AnyElement = match rules {
            Some(rules) if !rules.is_empty() => {
                let list_focused = f.rules.is_focused(window);
                let total = rules.rules().len();
                let mut list =
                    div()
                        .id("scope-rules")
                        .test_support()
                        .role(Role::ListBox)
                        .aria_label("Scope rules (Up/Down select, Enter changes, Delete removes)")
                        .key_context("ScopeRules")
                        .track_focus(&f.rules)
                        .on_action(cx.listener(|this, _: &SelectNext, _w, cx| {
                            this.scope_move_selection(1, cx)
                        }))
                        .on_action(cx.listener(|this, _: &SelectPrev, _w, cx| {
                            this.scope_move_selection(-1, cx)
                        }))
                        .on_action(cx.listener(|this, _: &ScopeEditRule, w, cx| {
                            this.scope_edit_selected(w, cx)
                        }))
                        .on_action(cx.listener(|this, _: &ScopeRemoveRule, _w, cx| {
                            this.scope_remove_selected(cx)
                        }))
                        .flex()
                        .flex_col()
                        .max_h(px(140.))
                        .overflow_y_scroll()
                        .rounded_sm()
                        .border_1()
                        .border_color(focus_border(list_focused))
                        .font_family(MONO)
                        .text_xs();
                for (index, rule) in rules.rules().iter().enumerate() {
                    let selected = self.scope.selected == Some(rule.id);
                    let being_changed = self.scope.editing == Some(rule.id);
                    let label = format!(
                        "{}: {}{}",
                        rule.kind.label(),
                        rule.pattern,
                        if being_changed {
                            " (being changed)"
                        } else {
                            ""
                        }
                    );
                    let id = rule.id;
                    list = list.child(
                        div()
                            .id(("scope-rule", index))
                            .test_support()
                            .role(Role::ListBoxOption)
                            .aria_label(label)
                            .aria_selected(selected)
                            .aria_position_in_set(index + 1)
                            .aria_size_of_set(total)
                            .when(selected, |d| d.aria_active_descendant())
                            .flex()
                            .gap_2()
                            .px_2()
                            .cursor_pointer()
                            .when(selected, |d| d.bg(rgb(0x45475a)))
                            .on_click(cx.listener(move |this, _, w, cx| {
                                this.scope.selected = Some(id);
                                w.focus(&this.scope.focus.rules, cx);
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .w(px(96.))
                                    .flex_shrink_0()
                                    .text_color(kind_color(rule.kind))
                                    .child(rule.kind.label()),
                            )
                            .child(div().flex_1().min_w_0().child(rule.pattern.to_string()))
                            .when(being_changed, |d| {
                                d.child(div().text_color(rgb(0xf9e2af)).child("being changed"))
                            }),
                    );
                }
                let actions = div()
                    .flex()
                    .gap_2()
                    .child(scope_button(
                        "scope-change",
                        "Change the selected scope rule (Enter in the rule list)".to_string(),
                        "Change".to_string(),
                        &f.change,
                        window,
                        rgb(0x94e2d5),
                        cx.listener(|this, _, w, cx| this.scope_edit_selected(w, cx)),
                        cx.listener(|this, _: &ScopeActivate, w, cx| {
                            this.scope_edit_selected(w, cx)
                        }),
                    ))
                    .child(scope_button(
                        "scope-remove",
                        "Remove the selected scope rule (Delete in the rule list)".to_string(),
                        "Remove".to_string(),
                        &f.remove,
                        window,
                        rgb(0xf38ba8),
                        cx.listener(|this, _, _w, cx| this.scope_remove_selected(cx)),
                        cx.listener(|this, _: &ScopeActivate, _w, cx| {
                            this.scope_remove_selected(cx)
                        }),
                    ));
                div()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .child(list)
                    .child(actions)
                    .into_any_element()
            }
            Some(_) => scope_note(
                "scope-rules-empty",
                "No scope rules. Every exchange is unlabelled.".to_string(),
            ),
            None => scope_note(
                "scope-rules-empty",
                self.scope
                    .load_error
                    .clone()
                    .unwrap_or_else(|| "Reading scope rules…".to_string()),
            ),
        };

        let error = self.scope.error.clone().map(|err| {
            div()
                .id("scope-error")
                .test_support()
                .role(Role::Alert)
                .aria_label(err.clone())
                .px_2()
                .py_1()
                .rounded_sm()
                .bg(rgb(0x3b2030))
                .text_color(rgb(0xf38ba8))
                .text_xs()
                .child(err)
        });

        let panel = div()
            .id("scope-panel")
            .test_support()
            .role(Role::Region)
            .aria_label("Project scope rules")
            .key_context("ScopePanel")
            .on_action(cx.listener(|this, _: &ScopeCancel, w, cx| this.scope_cancel(w, cx)))
            .flex()
            .flex_col()
            .gap_1()
            .mx_3()
            .my_1()
            .p_2()
            .rounded_sm()
            .bg(rgb(0x181825))
            .border_1()
            .border_color(rgb(0x45475a))
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Scope rules (Ctrl+Shift+S)"),
                    )
                    .child(scope_button(
                        "scope-hide",
                        "Hide the scope panel (Ctrl+Shift+S)".to_string(),
                        "Hide".to_string(),
                        &f.hide,
                        window,
                        rgb(0x45475a),
                        cx.listener(|this, _, w, cx| this.close_scope_panel(w, cx)),
                        cx.listener(|this, _: &ScopeActivate, w, cx| this.close_scope_panel(w, cx)),
                    )),
            )
            .child(editor)
            .children(error)
            .child(
                div()
                    .id("scope-grammar")
                    .test_support()
                    .role(Role::Label)
                    .aria_label(GRAMMAR_HINT)
                    .text_xs()
                    .text_color(rgb(0x9399b2))
                    .child(GRAMMAR_HINT),
            )
            .child(rule_list);
        Some(panel.into_any_element())
    }

    /// Scope line of the detail pane: the label and the deciding rule.
    pub(super) fn render_detail_scope(&self, summary: &ExchangeSummary) -> AnyElement {
        let (text, color) = match self.active_scope_rules() {
            Some(rules) => {
                let found = rules.explain_summary(summary);
                let text = match found.rule {
                    Some(rule) => format!(
                        "Scope: {} (decided by {} rule {})",
                        found.label.label(),
                        rule.kind.as_str(),
                        rule.pattern
                    ),
                    None => format!("Scope: {} (no rule matches)", found.label.label()),
                };
                (text, label_color(found.label))
            }
            None => (
                self.scope
                    .load_error
                    .clone()
                    .unwrap_or_else(|| "Scope: rules not read".to_string()),
                rgb(0x9399b2),
            ),
        };
        div()
            .id("detail-scope")
            .test_support()
            .role(Role::Label)
            .aria_label(text.clone())
            .px_2()
            .text_xs()
            .text_color(color)
            .child(text)
            .into_any_element()
    }
}

/// History cell text for a label; `?` while the rules are not available.
pub(super) fn scope_cell_text(label: Option<ScopeLabel>) -> &'static str {
    label.map_or("?", ScopeLabel::short)
}

/// Accessible scope text of a history row.
pub(super) fn scope_row_label(label: Option<ScopeLabel>) -> &'static str {
    label.map_or("scope unknown", ScopeLabel::label)
}

pub(super) fn label_color(label: ScopeLabel) -> Rgba {
    match label {
        ScopeLabel::In => rgb(0xa6e3a1),
        ScopeLabel::Out => rgb(0xf38ba8),
        ScopeLabel::Unlabelled => rgb(0x9399b2),
    }
}

pub(super) fn scope_cell_color(label: Option<ScopeLabel>) -> Rgba {
    label.map_or(rgb(0x9399b2), label_color)
}

fn kind_color(kind: ScopeKind) -> Rgba {
    label_color(kind.into())
}

fn focus_border(focused: bool) -> Rgba {
    if focused {
        rgb(0xf5c2e7)
    } else {
        rgb(0x45475a)
    }
}

fn scope_note(id: &'static str, message: String) -> AnyElement {
    div()
        .id(id)
        .test_support()
        .role(Role::Status)
        .aria_label(message.clone())
        .text_xs()
        .text_color(rgb(0x9399b2))
        .child(message)
        .into_any_element()
}

/// A focusable panel button: Enter or Space runs `on_activate`.
#[allow(clippy::too_many_arguments)]
fn scope_button(
    id: &'static str,
    label: String,
    text: String,
    focus: &FocusHandle,
    window: &Window,
    border: Rgba,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
    on_activate: impl Fn(&ScopeActivate, &mut Window, &mut App) + 'static,
) -> AnyElement {
    let focused = focus.is_focused(window);
    div()
        .id(id)
        .test_support()
        .role(Role::Button)
        .aria_label(label)
        .key_context("ScopeButton")
        .track_focus(focus)
        .on_action(on_activate)
        .on_click(on_click)
        .cursor_pointer()
        .flex_shrink_0()
        .px_2()
        .py_0p5()
        .rounded_sm()
        .border_1()
        .border_color(if focused { rgb(0xf5c2e7) } else { border })
        .when(focused, |d| d.bg(rgb(0x313244)))
        .text_xs()
        .hover(|d| d.bg(rgb(0x313244)))
        .child(text)
        .into_any_element()
}

#[cfg(test)]
mod tests;
