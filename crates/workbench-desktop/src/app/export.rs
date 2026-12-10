//! Export of explicitly marked exchanges with a redaction preview (M4.2,
//! `docs/specs/projects.md`).
//!
//! Marks are a set of exchange IDs separate from the cursor selection: Space
//! in the history or Ctrl+click on a row toggles one. The export panel
//! (Ctrl+Shift+E) prepares an [`ExportPlan`] off the UI thread from a fresh
//! read connection, shows exactly what it writes, and writes those bytes to a
//! file the user chooses. A plan is a fixed snapshot: changed marks, options
//! or project make it stale and disable Export until the user previews again;
//! traffic captured after the preview never reaches it.

use super::{MONO, WorkbenchView};
use gpui_kit::{prelude::*, *};
use std::collections::BTreeSet;
use std::ops::Range;
use std::path::Path;
use std::sync::Arc;
use workbench_core::browse as core_browse;
use workbench_core::{
    BodyCompleteness, BodyDisposition, ExchangeId, ExportOptions, ExportPlan, ExportReceipt,
    ExportRequest, ExportSelection, HeaderDisposition, MessageDirection, TrafficExportFormat,
};

actions!(
    workbench_export,
    [
        ToggleExportPanel,
        ToggleExportMark,
        CloseExportPanel,
        ActivateExportControl,
    ]
);

/// Bytes of the exact output the panel shows; the rest is summarized.
pub(super) const OUTPUT_PREVIEW_BYTES: usize = 64 * 1024;
/// Characters per output row; longer lines (base64 bodies) wrap.
const OUTPUT_ROW_CHARS: usize = 160;
/// Header groups and bodies listed before the panel summarizes the rest.
const LIST_LIMIT: usize = 200;
const OUTPUT_ROW_HEIGHT: f32 = 16.;

pub(super) fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-shift-e", ToggleExportPanel, None),
        KeyBinding::new("space", ToggleExportMark, Some("History")),
        KeyBinding::new("escape", CloseExportPanel, Some("ExportPanel")),
        KeyBinding::new("enter", ActivateExportControl, Some("ExportControl")),
        KeyBinding::new("space", ActivateExportControl, Some("ExportControl")),
    ]);
}

/// Focusable controls of the export panel, in Tab order.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ExportControl {
    FormatJson,
    FormatCsv,
    Bodies,
    Sensitive,
    Preview,
    Export,
    ClearMarks,
    Close,
}

/// First export tab index: after the detail pane, the saved-filter panel
/// and the annotation controls, so Tab never interleaves export with them.
const EXPORT_TAB_BASE: isize = super::annotate::END_TAB_INDEX;

impl ExportControl {
    const ALL: [Self; 8] = [
        Self::FormatJson,
        Self::FormatCsv,
        Self::Bodies,
        Self::Sensitive,
        Self::Preview,
        Self::Export,
        Self::ClearMarks,
        Self::Close,
    ];

    /// Element ID of the control.
    pub(super) const fn id(self) -> &'static str {
        match self {
            Self::FormatJson => "export-format-json",
            Self::FormatCsv => "export-format-csv",
            Self::Bodies => "export-include-bodies",
            Self::Sensitive => "export-include-sensitive",
            Self::Preview => "export-preview",
            Self::Export => "export-write",
            Self::ClearMarks => "export-clear-marks",
            Self::Close => "export-close",
        }
    }
}

/// Export marks, options and the prepared plan of the open project.
pub(super) struct ExportUi {
    /// Exchanges marked for export, by ID; independent of the cursor row.
    pub(super) marks: BTreeSet<ExchangeId>,
    pub(super) panel_open: bool,
    pub(super) options: ExportOptions,
    /// Bumped when the project changes; older preview and write results are
    /// discarded.
    epoch: u64,
    /// Bumped on every Preview; only the latest request's result is shown.
    preview_seq: u64,
    pub(super) preparing: bool,
    pub(super) plan: Option<Arc<ExportPlan>>,
    pub(super) prepare_error: Option<String>,
    /// Shown prefix of the plan's output, split into display rows.
    output_rows: Vec<SharedString>,
    output_shown: usize,
    pub(super) writing: bool,
    pub(super) receipt: Option<ExportReceipt>,
    pub(super) write_error: Option<String>,
    focus: Vec<(ExportControl, FocusHandle)>,
    output_focus: FocusHandle,
    output_scroll: UniformListScrollHandle,
    /// Makes the next write fail after this many bytes, without changing the
    /// plan the panel keeps.
    #[cfg(test)]
    pub(super) write_fault: Option<usize>,
}

impl ExportUi {
    /// Panel controls follow the detail pane, saved filters and annotation
    /// controls in Tab order, in
    /// [`ExportControl::ALL`] order, then the output list.
    pub(super) fn new(cx: &mut App) -> Self {
        let focus = ExportControl::ALL
            .iter()
            .enumerate()
            .map(|(i, &c)| {
                (
                    c,
                    cx.focus_handle()
                        .tab_index(EXPORT_TAB_BASE + i as isize)
                        .tab_stop(true),
                )
            })
            .collect();
        let output_focus = cx
            .focus_handle()
            .tab_index(EXPORT_TAB_BASE + ExportControl::ALL.len() as isize)
            .tab_stop(true);
        Self {
            marks: BTreeSet::new(),
            panel_open: false,
            options: ExportOptions::default(),
            epoch: 0,
            preview_seq: 0,
            preparing: false,
            plan: None,
            prepare_error: None,
            output_rows: Vec::new(),
            output_shown: 0,
            writing: false,
            receipt: None,
            write_error: None,
            focus,
            output_focus,
            output_scroll: UniformListScrollHandle::new(),
            #[cfg(test)]
            write_fault: None,
        }
    }

    pub(super) fn focus_handle(&self, control: ExportControl) -> &FocusHandle {
        &self
            .focus
            .iter()
            .find(|(c, _)| *c == control)
            .expect("every control has a focus handle")
            .1
    }

    fn any_focused(&self, window: &Window) -> bool {
        self.output_focus.is_focused(window) || self.focus.iter().any(|(_, h)| h.is_focused(window))
    }

    /// Drops marks, plan and results; closes the panel. Results still in
    /// flight are discarded.
    fn reset(&mut self) {
        self.marks.clear();
        self.panel_open = false;
        self.options = ExportOptions::default();
        self.epoch += 1;
        self.preparing = false;
        self.plan = None;
        self.prepare_error = None;
        self.output_rows.clear();
        self.output_shown = 0;
        self.writing = false;
        self.receipt = None;
        self.write_error = None;
    }

    fn set_plan(&mut self, plan: ExportPlan) {
        let (rows, shown) = output_rows(plan.text(), OUTPUT_PREVIEW_BYTES, OUTPUT_ROW_CHARS);
        self.output_rows = rows;
        self.output_shown = shown;
        self.output_scroll.scroll_to_item(0, ScrollStrategy::Top);
        self.plan = Some(Arc::new(plan));
    }
}

/// Splits the first `cap` bytes of `text` (at a character boundary) into
/// display rows of at most `width` characters. Returns the rows and the
/// number of bytes they show.
pub(super) fn output_rows(text: &str, cap: usize, width: usize) -> (Vec<SharedString>, usize) {
    let mut shown = text.len().min(cap);
    while !text.is_char_boundary(shown) {
        shown -= 1;
    }
    let mut rows = Vec::new();
    for line in text[..shown].split('\n') {
        let line = line.strip_suffix('\r').unwrap_or(line);
        if line.is_empty() {
            rows.push(SharedString::default());
            continue;
        }
        let mut chars = line.char_indices().peekable();
        while let Some(&(start, _)) = chars.peek() {
            let end = chars
                .by_ref()
                .take(width)
                .last()
                .map_or(start, |(i, c)| i + c.len_utf8());
            rows.push(SharedString::from(line[start..end].to_string()));
        }
    }
    if text[..shown].ends_with('\n') {
        rows.pop();
    }
    (rows, shown)
}

/// Whether a click on a history row toggles its export mark instead of
/// moving the cursor.
pub(super) fn is_mark_click(event: &ClickEvent) -> bool {
    let m = event.modifiers();
    m.control || m.platform
}

const fn direction_name(direction: MessageDirection) -> &'static str {
    match direction {
        MessageDirection::Request => "request",
        MessageDirection::Response => "response",
    }
}

/// Sensitive header names grouped by exchange and direction, in output order.
fn group_headers<'a>(
    headers: impl Iterator<Item = &'a HeaderDisposition>,
) -> Vec<(ExchangeId, MessageDirection, Vec<&'a str>)> {
    let mut groups: Vec<(ExchangeId, MessageDirection, Vec<&str>)> = Vec::new();
    for h in headers {
        match groups.last_mut() {
            Some((id, dir, names)) if *id == h.exchange_id && *dir == h.direction => {
                names.push(&h.name);
            }
            _ => groups.push((h.exchange_id, h.direction, vec![&h.name])),
        }
    }
    groups
}

/// One line describing what the export does with a stored body.
pub(super) fn body_line(body: &BodyDisposition) -> String {
    let state = core_browse::body_state_text(
        body.committed_len,
        body.expected_len,
        body.completeness,
        body.terminal_reason.as_deref(),
    );
    let expected = body
        .expected_len
        .map_or_else(|| "unknown".to_string(), |n| n.to_string());
    let content = match &body.emitted {
        Some(range) => format!(
            "included: bytes {}..{} as base64 (raw bytes, may be binary)",
            range.start, range.end
        ),
        None => "content omitted".to_string(),
    };
    let partial = if body.completeness == BodyCompleteness::Complete {
        ""
    } else {
        "; PARTIAL: only the committed prefix exists"
    };
    format!(
        "#{} {} body: committed 0..{}, expected {expected}, {state}; {}; {content}{partial}",
        body.exchange_id,
        direction_name(body.direction),
        body.committed_len,
        core_browse::capture_layer_label(body.capture_layer),
    )
}

fn plural(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

impl WorkbenchView {
    // --- marks ---------------------------------------------------------------

    /// The current marks as an export selection of the open project.
    pub(super) fn export_selection(&self) -> Option<ExportSelection> {
        let info = self.core.project_info()?;
        Some(ExportSelection::new(
            info.id.clone(),
            self.export.marks.iter().copied(),
        ))
    }

    /// Whether the prepared plan still describes the current marks and
    /// options of the open project.
    pub(super) fn export_plan_current(&self) -> bool {
        match (&self.export.plan, self.export_selection()) {
            (Some(plan), Some(selection)) => plan.matches(&selection, self.export.options),
            _ => false,
        }
    }

    /// Clears marks and export state when a project closes or another opens.
    pub(super) fn reset_export(&mut self) {
        self.export.reset();
    }

    pub(super) fn is_export_marked(&self, id: ExchangeId) -> bool {
        self.export.marks.contains(&id)
    }

    pub(super) fn toggle_export_mark(&mut self, id: ExchangeId, cx: &mut Context<Self>) {
        if !self.export.marks.remove(&id) {
            self.export.marks.insert(id);
        }
        self.export.receipt = None;
        cx.notify();
    }

    /// Toggles the mark of a stored history row; rows not read yet or
    /// failed to read cannot be marked.
    pub(super) fn toggle_export_mark_at_row(&mut self, row: usize, cx: &mut Context<Self>) {
        let id = self
            .browse
            .as_ref()
            .and_then(|b| b.session.row(row))
            .map(|s| s.id);
        if let Some(id) = id {
            self.toggle_export_mark(id, cx);
        }
    }

    /// Space in the history: toggles the mark of the cursor row.
    fn toggle_export_mark_focused(&mut self, cx: &mut Context<Self>) {
        let row = self.browse.as_ref().and_then(|b| b.session.selected_row());
        match row {
            Some(row) => self.toggle_export_mark_at_row(row, cx),
            None => self.report(
                "Select a history row (Up/Down) before marking it for export.".to_string(),
                cx,
            ),
        }
    }

    pub(super) fn clear_export_marks(&mut self, cx: &mut Context<Self>) {
        self.export.marks.clear();
        self.export.receipt = None;
        cx.notify();
    }

    // --- panel ---------------------------------------------------------------

    pub(super) fn toggle_export_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.export.panel_open {
            self.close_export_panel(window, cx);
        } else if self.core.project_info().is_some() {
            self.export.panel_open = true;
            window.focus(self.export.focus_handle(ExportControl::FormatJson), cx);
            cx.notify();
        } else {
            self.report("Open a project to export exchanges.".to_string(), cx);
        }
    }

    /// Closes the panel and returns focus to the history.
    pub(super) fn close_export_panel(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        self.export.panel_open = false;
        window.focus(&self.history_focus, cx);
        cx.notify();
    }

    pub(super) fn set_export_format(
        &mut self,
        format: TrafficExportFormat,
        cx: &mut Context<Self>,
    ) {
        if self.export.options.format == format {
            return;
        }
        // Opt-ins stay explicit: switching format starts with both off.
        self.export.options = ExportOptions {
            format,
            ..ExportOptions::default()
        };
        cx.notify();
    }

    pub(super) fn toggle_export_bodies(&mut self, cx: &mut Context<Self>) {
        if self.export.options.format.carries_messages() {
            self.export.options.include_bodies = !self.export.options.include_bodies;
            cx.notify();
        }
    }

    pub(super) fn toggle_export_sensitive(&mut self, cx: &mut Context<Self>) {
        if self.export.options.format.carries_messages() {
            self.export.options.include_sensitive_headers =
                !self.export.options.include_sensitive_headers;
            cx.notify();
        }
    }

    fn activate_export_control(
        &mut self,
        control: ExportControl,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match control {
            ExportControl::FormatJson => self.set_export_format(TrafficExportFormat::Json, cx),
            ExportControl::FormatCsv => {
                self.set_export_format(TrafficExportFormat::MetadataCsv, cx);
            }
            ExportControl::Bodies => self.toggle_export_bodies(cx),
            ExportControl::Sensitive => self.toggle_export_sensitive(cx),
            ExportControl::Preview => self.preview_export(cx),
            ExportControl::Export => self.prompt_export_traffic(cx),
            ExportControl::ClearMarks => self.clear_export_marks(cx),
            ExportControl::Close => self.close_export_panel(window, cx),
        }
    }

    // --- preview and write -----------------------------------------------------

    /// Prepares a plan for the current marks and options on the background
    /// executor through a fresh read connection.
    pub(super) fn preview_export(&mut self, cx: &mut Context<Self>) {
        let Some(selection) = self.export_selection() else {
            self.report("Open a project to export exchanges.".to_string(), cx);
            return;
        };
        if selection.is_empty() {
            self.export.prepare_error = Some(
                "Mark at least one exchange first: Space or Ctrl+click in the history.".into(),
            );
            cx.notify();
            return;
        }
        let reader = match self.core.open_reader() {
            Ok(reader) => reader,
            Err(err) => {
                self.export.prepare_error = Some(format!("Could not read the project: {err}"));
                cx.notify();
                return;
            }
        };
        self.export.preview_seq += 1;
        let (epoch, seq) = (self.export.epoch, self.export.preview_seq);
        self.export.preparing = true;
        self.export.prepare_error = None;
        let request = ExportRequest {
            selection,
            options: self.export.options,
        };
        let work = cx.background_executor().spawn(async move {
            let result = request.run(&reader);
            let _ = reader.close();
            result
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            this.update(cx, |this, cx| {
                let ui = &mut this.export;
                if ui.epoch != epoch || ui.preview_seq != seq {
                    return;
                }
                ui.preparing = false;
                ui.receipt = None;
                ui.write_error = None;
                match result {
                    Ok(plan) => {
                        ui.prepare_error = None;
                        ui.set_plan(plan);
                    }
                    Err(err) => {
                        ui.plan = None;
                        ui.output_rows.clear();
                        ui.output_shown = 0;
                        ui.prepare_error = Some(format!("Could not prepare the export: {err}"));
                    }
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    /// Why Export is unavailable, if it is.
    pub(super) fn export_blocked_reason(&self) -> Option<&'static str> {
        if self.export.writing {
            Some("An export is being written.")
        } else if self.export.preparing {
            Some("The preview is being prepared.")
        } else if self.export.plan.is_none() {
            Some("Preview the export first.")
        } else if !self.export_plan_current() {
            Some("The marks or options changed since the preview. Preview again before exporting.")
        } else {
            None
        }
    }

    pub(super) fn prompt_export_traffic(&mut self, cx: &mut Context<Self>) {
        if self.quit_requested {
            return;
        }
        if let Some(reason) = self.export_blocked_reason() {
            self.report(format!("Export is not available: {reason}"), cx);
            return;
        }
        let Some(plan) = self.export.plan.clone() else {
            return;
        };
        let rx =
            cx.prompt_for_new_path(&self.dialog_directory(), Some(&plan.suggested_file_name()));
        cx.spawn(async move |this, cx| {
            let choice = rx.await;
            this.update(cx, |this, cx| match choice {
                Ok(Ok(Some(path))) => this.export_traffic_to(&path, cx),
                Ok(Ok(None)) | Err(_) => {}
                Ok(Err(err)) => {
                    this.export.write_error =
                        Some(format!("Could not show the save dialog: {err}"));
                    cx.notify();
                }
            })
            .ok();
        })
        .detach();
    }

    /// Writes the current plan to `path` on the background executor. Called
    /// with the path the save dialog returns, and directly by tests.
    pub(super) fn export_traffic_to(&mut self, path: &Path, cx: &mut Context<Self>) {
        if let Some(reason) = self.export_blocked_reason() {
            self.report(format!("Export is not available: {reason}"), cx);
            return;
        }
        let Some(plan) = self.export.plan.clone() else {
            return;
        };
        #[cfg(test)]
        let plan = match self.export.write_fault.take() {
            Some(after) => {
                let mut faulty = (*plan).clone();
                faulty.fail_write_after_for_test(after);
                Arc::new(faulty)
            }
            None => plan,
        };
        let epoch = self.export.epoch;
        self.export.writing = true;
        self.export.receipt = None;
        self.export.write_error = None;
        let target = path.to_path_buf();
        let work = cx
            .background_executor()
            .spawn(async move { plan.write_to(&target) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            this.update(cx, |this, cx| {
                if this.export.epoch != epoch {
                    return;
                }
                this.export.writing = false;
                match result {
                    Ok(receipt) => {
                        let message = receipt_text(&receipt);
                        this.export.receipt = Some(receipt);
                        this.report(message, cx);
                    }
                    Err(err) => {
                        let message = format!(
                            "Export failed: {err}. The preview is kept; choose another destination and export again."
                        );
                        this.export.write_error = Some(message.clone());
                        this.report(message, cx);
                    }
                }
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    // --- rendering -------------------------------------------------------------

    /// Registers the export actions on the workbench root.
    pub(super) fn on_export_actions<E: InteractiveElement>(
        &self,
        el: E,
        cx: &mut Context<Self>,
    ) -> E {
        el.on_action(cx.listener(|this, _: &ToggleExportPanel, window, cx| {
            this.toggle_export_panel(window, cx)
        }))
    }

    /// Registers Space-to-mark on the history list.
    pub(super) fn on_history_export_actions<E: InteractiveElement>(
        &self,
        el: E,
        cx: &mut Context<Self>,
    ) -> E {
        el.on_action(cx.listener(|this, _: &ToggleExportMark, _window, cx| {
            this.toggle_export_mark_focused(cx)
        }))
    }

    /// The mark indicator cell of a history row.
    pub(super) fn render_export_mark(
        &self,
        row: usize,
        id: ExchangeId,
        seq: impl std::fmt::Display,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let marked = self.is_export_marked(id);
        div()
            .id(("export-mark", row))
            .test_support()
            .role(Role::CheckBox)
            .aria_label(format!("Mark exchange {seq} for export"))
            .aria_toggled(if marked {
                Toggled::True
            } else {
                Toggled::False
            })
            .w(px(16.))
            .flex_shrink_0()
            .text_color(if marked { rgb(0xf5c2e7) } else { rgb(0x585b70) })
            .on_click(cx.listener(move |this, _, window, cx| {
                cx.stop_propagation();
                window.focus(&this.history_focus, cx);
                this.toggle_export_mark_at_row(row, cx);
            }))
            .child(if marked { "■" } else { "□" })
            .into_any_element()
    }

    /// Mark count, hints and Clear above the history while a project is open.
    pub(super) fn render_export_bar(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        self.core.project_info()?;
        let count = self.export.marks.len();
        let text = format!(
            "{} marked for export",
            plural(count, "exchange", "exchanges")
        );
        Some(
            div()
                .id("export-bar")
                .flex()
                .items_center()
                .gap_3()
                .px_3()
                .text_xs()
                .child(
                    div()
                        .id("export-mark-count")
                        .test_support()
                        .role(Role::Status)
                        .aria_label(text.clone())
                        .text_color(if count > 0 {
                            rgb(0xf5c2e7)
                        } else {
                            rgb(0x9399b2)
                        })
                        .child(text),
                )
                .when(count > 0, |d| {
                    d.child(
                        div()
                            .id("export-clear-marks-bar")
                            .test_support()
                            .role(Role::Button)
                            .aria_label("Clear all export marks")
                            .cursor_pointer()
                            .px_2()
                            .rounded_sm()
                            .border_1()
                            .border_color(rgb(0x45475a))
                            .hover(|d| d.bg(rgb(0x313244)))
                            .on_click(cx.listener(|this, _, _w, cx| this.clear_export_marks(cx)))
                            .child("Clear marks"),
                    )
                })
                .child(
                    div()
                        .text_color(rgb(0x6c7086))
                        .child("Space or Ctrl+click marks a row · Ctrl+Shift+E export"),
                )
                .into_any_element(),
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn export_control(
        &self,
        control: ExportControl,
        role: Role,
        label: String,
        text: String,
        toggled: Option<bool>,
        enabled: bool,
        disabled_reason: Option<&str>,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let handle = self.export.focus_handle(control);
        let focused = handle.is_focused(window);
        div()
            .id(control.id())
            .test_support()
            .role(role)
            .aria_label(label)
            .when_some(toggled, |d, on| {
                d.aria_toggled(if on { Toggled::True } else { Toggled::False })
            })
            .when_some(disabled_reason.filter(|_| !enabled), |d, reason| {
                d.aria_description(format!("Unavailable: {reason}"))
            })
            .key_context("ExportControl")
            .track_focus(handle)
            .on_action(
                cx.listener(move |this, _: &ActivateExportControl, window, cx| {
                    this.activate_export_control(control, window, cx)
                }),
            )
            .on_click(cx.listener(move |this, _, window, cx| {
                window.focus(this.export.focus_handle(control), cx);
                this.activate_export_control(control, window, cx);
            }))
            .cursor_pointer()
            .px_2()
            .py_0p5()
            .rounded_sm()
            .border_1()
            .border_color(if focused {
                rgb(0xf5c2e7)
            } else {
                rgb(0x45475a)
            })
            .when(focused, |d| d.bg(rgb(0x313244)))
            .when(!enabled, |d| d.text_color(rgb(0x6c7086)))
            .hover(|d| d.bg(rgb(0x313244)))
            .child(text)
            .into_any_element()
    }

    /// The export panel, while open with a project.
    pub(super) fn render_export_panel(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Option<AnyElement> {
        if !self.export.panel_open {
            return None;
        }
        self.core.project_info()?;
        let ui = &self.export;
        let options = ui.options;
        let json = options.format == TrafficExportFormat::Json;
        let count = ui.marks.len();
        let check = |on: bool| if on { "[x]" } else { "[ ]" };
        let radio = |on: bool| if on { "(•)" } else { "( )" };
        let csv_reason = "CSV metadata never contains headers or bodies";
        let blocked = self.export_blocked_reason();
        let current = self.export_plan_current();

        let controls = div()
            .flex()
            .flex_wrap()
            .items_center()
            .gap_2()
            .child(self.export_control(
                ExportControl::FormatJson,
                Role::RadioButton,
                "Format: JSON".into(),
                format!("{} JSON", radio(json)),
                Some(json),
                true,
                None,
                window,
                cx,
            ))
            .child(self.export_control(
                ExportControl::FormatCsv,
                Role::RadioButton,
                "Format: CSV metadata".into(),
                format!("{} CSV metadata", radio(!json)),
                Some(!json),
                true,
                None,
                window,
                cx,
            ))
            .child(self.export_control(
                ExportControl::Bodies,
                Role::CheckBox,
                "Include bodies".into(),
                format!("{} Include bodies", check(options.include_bodies)),
                Some(options.include_bodies),
                json,
                Some(csv_reason),
                window,
                cx,
            ))
            .child(self.export_control(
                ExportControl::Sensitive,
                Role::CheckBox,
                "Include sensitive headers".into(),
                format!(
                    "{} Include sensitive headers",
                    check(options.include_sensitive_headers)
                ),
                Some(options.include_sensitive_headers),
                json,
                Some(csv_reason),
                window,
                cx,
            ))
            .child(self.export_control(
                ExportControl::Preview,
                Role::Button,
                format!(
                    "Preview export of {}",
                    plural(count, "exchange", "exchanges")
                ),
                if ui.preparing {
                    "Preparing…".into()
                } else {
                    "Preview".into()
                },
                None,
                count > 0 && !ui.preparing,
                Some(if ui.preparing {
                    "The preview is being prepared."
                } else {
                    "Mark at least one exchange first."
                }),
                window,
                cx,
            ))
            .child(self.export_control(
                ExportControl::Export,
                Role::Button,
                "Export…".into(),
                if ui.writing {
                    "Writing…".into()
                } else {
                    "Export…".into()
                },
                None,
                blocked.is_none(),
                blocked,
                window,
                cx,
            ))
            .child(self.export_control(
                ExportControl::ClearMarks,
                Role::Button,
                "Clear all export marks".into(),
                "Clear marks".into(),
                None,
                count > 0,
                Some("No exchanges are marked."),
                window,
                cx,
            ))
            .child(self.export_control(
                ExportControl::Close,
                Role::Button,
                "Close export panel (Escape)".into(),
                "Close".into(),
                None,
                true,
                None,
                window,
                cx,
            ));

        let mut notes: Vec<AnyElement> = Vec::new();
        let note = |id: &'static str, role: Role, color: u32, text: String| {
            div()
                .id(id)
                .test_support()
                .role(role)
                .aria_label(text.clone())
                .text_color(rgb(color))
                .child(text)
                .into_any_element()
        };
        if !json {
            notes.push(note(
                "export-csv-note",
                Role::Status,
                0x9399b2,
                "CSV metadata never contains headers or bodies, so both opt-ins are off and unavailable."
                    .into(),
            ));
        }
        if options.include_bodies && json {
            notes.push(note(
                "export-bodies-warning",
                Role::Alert,
                0xf9e2af,
                "Warning: bodies will be written as base64. They can contain credentials, personal data and binary content."
                    .into(),
            ));
        }
        if options.include_sensitive_headers && json {
            notes.push(note(
                "export-sensitive-warning",
                Role::Alert,
                0xf38ba8,
                "Warning: sensitive header values (cookies, authorization, tokens) will be written in clear text."
                    .into(),
            ));
        }
        if let Some(err) = &ui.prepare_error {
            notes.push(note(
                "export-prepare-error",
                Role::Alert,
                0xf38ba8,
                err.clone(),
            ));
        }
        if ui.preparing {
            notes.push(note(
                "export-preparing",
                Role::Status,
                0x89b4fa,
                "Preparing the preview from a read-only snapshot…".into(),
            ));
        }
        if let Some(err) = &ui.write_error {
            notes.push(note("export-error", Role::Alert, 0xf38ba8, err.clone()));
        }
        if let Some(receipt) = &ui.receipt {
            notes.push(note(
                "export-result",
                Role::Status,
                0xa6e3a1,
                receipt_text(receipt),
            ));
        }

        let preview = ui.plan.as_ref().map(|plan| {
            let mut section = div().flex().flex_col().gap_1();
            if !current {
                section = section.child(note(
                    "export-stale",
                    Role::Alert,
                    0xf9e2af,
                    "Preview is out of date: the marked exchanges, options or project changed. Export is disabled until you preview again."
                        .into(),
                ));
            }
            section = section.child(note(
                "export-snapshot-note",
                Role::Note,
                0x9399b2,
                "The preview is a fixed snapshot: traffic captured after it was prepared is not included."
                    .into(),
            ));
            section
                .children(self.render_plan_details(plan))
                .child(self.render_output(plan, window, cx))
        });

        let panel = div()
            .id("export-panel")
            .test_support()
            .role(Role::Region)
            .aria_label("Export marked exchanges")
            .key_context("ExportPanel")
            .on_action(cx.listener(|this, _: &CloseExportPanel, window, cx| {
                this.close_export_panel(window, cx)
            }))
            .flex()
            .flex_col()
            .gap_1()
            .mx_3()
            .my_1()
            .px_2()
            .py_1()
            .max_h(relative(0.55))
            .overflow_y_scroll()
            .rounded_sm()
            .border_1()
            .border_color(if ui.any_focused(window) {
                rgb(0xf5c2e7)
            } else {
                rgb(0x45475a)
            })
            .bg(rgb(0x181825))
            .text_xs()
            .child(div().text_color(rgb(0xf5e0dc)).child(format!(
                "Export {} · Ctrl+Shift+E or Escape closes",
                plural(count, "marked exchange", "marked exchanges")
            )))
            .child(controls)
            .children(notes)
            .children(preview);
        Some(panel.into_any_element())
    }

    fn render_plan_details(&self, plan: &ExportPlan) -> Vec<AnyElement> {
        let p = plan.preview();
        let line = |id: &'static str, text: String| {
            div()
                .id(id)
                .test_support()
                .role(Role::Label)
                .aria_label(text.clone())
                .child(text)
                .into_any_element()
        };
        let ids = p
            .exchange_ids
            .iter()
            .map(|id| format!("#{id}"))
            .collect::<Vec<_>>()
            .join(", ");
        let mut out = vec![
            line(
                "export-summary",
                format!(
                    "{} · {}: {ids} · {} bytes · SHA-256 {}",
                    p.effective.format.label(),
                    plural(p.exchange_ids.len(), "exchange", "exchanges"),
                    p.byte_len,
                    p.sha256
                ),
            ),
            line("export-fields", format!("Fields: {}", p.fields.join(", "))),
        ];

        let list = |id: &'static str, item: &'static str, heading: String, items: Vec<String>| {
            let total = items.len();
            let shown = items
                .into_iter()
                .take(LIST_LIMIT)
                .enumerate()
                .map(|(i, text)| {
                    div()
                        .id((item, i))
                        .test_support()
                        .role(Role::ListItem)
                        .aria_label(text.clone())
                        .pl_2()
                        .font_family(MONO)
                        .child(text)
                });
            div()
                .id(id)
                .test_support()
                .role(Role::List)
                .aria_label(heading.clone())
                .flex()
                .flex_col()
                .child(div().text_color(rgb(0xa6adc8)).child(heading))
                .children(shown)
                .when(total > LIST_LIMIT, |d| {
                    d.child(
                        div()
                            .pl_2()
                            .child(format!("…and {} more", total - LIST_LIMIT)),
                    )
                })
                .into_any_element()
        };

        if p.effective.format.carries_messages() {
            let omitted: Vec<String> = group_headers(p.omitted_sensitive_headers())
                .into_iter()
                .map(|(id, dir, names)| {
                    format!(
                        "#{id} {}: {} (value omitted)",
                        direction_name(dir),
                        names.join(", ")
                    )
                })
                .collect();
            let count = p.omitted_sensitive_headers().count();
            out.push(list(
                "export-omitted-headers",
                "export-omitted-header",
                format!(
                    "Omitted sensitive headers: {}",
                    plural(count, "value", "values")
                ),
                omitted,
            ));
            let included: Vec<String> = group_headers(p.included_sensitive_headers())
                .into_iter()
                .map(|(id, dir, names)| {
                    format!(
                        "#{id} {}: {} (SENSITIVE, value included in clear text)",
                        direction_name(dir),
                        names.join(", ")
                    )
                })
                .collect();
            if !included.is_empty() {
                let count = p.included_sensitive_headers().count();
                out.push(list(
                    "export-included-headers",
                    "export-included-header",
                    format!(
                        "Included sensitive headers: {}",
                        plural(count, "value", "values")
                    ),
                    included,
                ));
            }
        } else {
            out.push(line(
                "export-csv-contents",
                "CSV metadata: no headers or body bytes are written.".into(),
            ));
        }

        let partial = p.partial_bodies().count();
        let bodies: Vec<String> = p.bodies.iter().map(body_line).collect();
        out.push(list(
            "export-bodies",
            "export-body",
            format!(
                "Bodies: {} stored, {} partial, {} bytes included",
                p.bodies.len(),
                partial,
                p.emitted_body_bytes()
            ),
            bodies,
        ));
        out
    }

    fn render_output(
        &self,
        plan: &ExportPlan,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let ui = &self.export;
        let total = plan.text().len();
        let hidden = total - ui.output_shown;
        let note = if hidden == 0 {
            format!("Exact output: all {total} bytes shown.")
        } else {
            format!(
                "Exact output: first {} of {total} bytes shown; {hidden} bytes are not shown here but are written.",
                ui.output_shown
            )
        };
        div()
            .flex()
            .flex_col()
            .child(
                div()
                    .id("export-output-note")
                    .test_support()
                    .role(Role::Status)
                    .aria_label(note.clone())
                    .text_color(rgb(0xa6adc8))
                    .child(note),
            )
            .child(
                div()
                    .id("export-output")
                    .test_support()
                    .role(Role::Document)
                    .aria_label("Exact export output")
                    .track_focus(&ui.output_focus)
                    .h(px(OUTPUT_ROW_HEIGHT * 10.))
                    .font_family(MONO)
                    .bg(rgb(0x11111b))
                    .border_1()
                    .border_color(if ui.output_focus.is_focused(window) {
                        rgb(0xf5c2e7)
                    } else {
                        rgb(0x313244)
                    })
                    .child(
                        uniform_list(
                            "export-output-rows",
                            ui.output_rows.len(),
                            cx.processor(|this, range: Range<usize>, _window, _cx| {
                                this.render_output_rows(range)
                            }),
                        )
                        .size_full()
                        .track_scroll(&ui.output_scroll),
                    ),
            )
            .into_any_element()
    }

    fn render_output_rows(&self, range: Range<usize>) -> Vec<AnyElement> {
        range
            .map(|i| {
                let text = self.export.output_rows.get(i).cloned().unwrap_or_default();
                div()
                    .id(("export-output-row", i))
                    .h(px(OUTPUT_ROW_HEIGHT))
                    .px_1()
                    .whitespace_nowrap()
                    .child(text)
                    .into_any_element()
            })
            .collect()
    }
}

pub(super) fn receipt_text(receipt: &ExportReceipt) -> String {
    format!(
        "Exported {} ({}, {} bytes, SHA-256 {}) to {}",
        plural(receipt.exchange_count, "exchange", "exchanges"),
        receipt.format.label(),
        receipt.byte_len,
        receipt.sha256,
        receipt.path.display()
    )
}

#[cfg(test)]
#[path = "export_tests.rs"]
mod tests;

#[cfg(test)]
mod unit {
    use super::output_rows;

    #[test]
    fn output_rows_cap_at_a_char_boundary_and_wrap_long_lines() {
        let text = "ab\n\ncdefg\né";
        let (rows, shown) = output_rows(text, text.len() - 1, 3);
        assert_eq!(shown, text.len() - 2);
        let rows: Vec<&str> = rows.iter().map(|r| r.as_ref()).collect();
        assert_eq!(rows, ["ab", "", "cde", "fg"]);
        let (rows, shown) = output_rows("x\n", 100, 3);
        assert_eq!(shown, 2);
        assert_eq!(rows.len(), 1);
    }
}
