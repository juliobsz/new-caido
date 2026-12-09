//! Baseline GPUI workbench window shell backed by `workbench-core`.

use gpui_kit::{prelude::*, *};
use std::cell::Cell;
use std::rc::Rc;
use workbench_core::{CoreNotification, WorkbenchCore, WorkbenchSnapshot};

actions!(
    workbench,
    [
        FocusFilter,
        FocusHistory,
        FocusDetail,
        CycleFocus,
        CycleFocusBack,
        ClearFilter,
        FilterBackspace,
    ]
);

#[cfg(target_os = "windows")]
const MONO: &str = "Consolas";
#[cfg(target_os = "macos")]
const MONO: &str = "Menlo";
#[cfg(not(any(target_os = "windows", target_os = "macos")))]
const MONO: &str = "DejaVu Sans Mono";

pub fn bind_keys(cx: &mut App) {
    cx.bind_keys([
        KeyBinding::new("ctrl-l", FocusFilter, None),
        KeyBinding::new("ctrl-1", FocusHistory, None),
        KeyBinding::new("ctrl-2", FocusDetail, None),
        KeyBinding::new("tab", CycleFocus, None),
        KeyBinding::new("shift-tab", CycleFocusBack, None),
        KeyBinding::new("escape", ClearFilter, Some("Filter")),
        KeyBinding::new("backspace", FilterBackspace, Some("Filter")),
    ]);
}

pub struct WorkbenchView {
    core: WorkbenchCore,
    snapshot: WorkbenchSnapshot,
    filter_focus: FocusHandle,
    history_focus: FocusHandle,
    detail_focus: FocusHandle,
    smoke_launch: bool,
    smoke_completed: Rc<Cell<bool>>,
}

impl WorkbenchView {
    pub fn new(smoke_launch: bool, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let core = WorkbenchCore::new();
        let snapshot = core.snapshot();
        let filter_focus = cx.focus_handle().tab_index(0).tab_stop(true);
        let history_focus = cx.focus_handle().tab_index(1).tab_stop(true);
        let detail_focus = cx.focus_handle().tab_index(2).tab_stop(true);
        window.focus(&history_focus, cx);

        Self {
            core,
            snapshot,
            filter_focus,
            history_focus,
            detail_focus,
            smoke_launch,
            smoke_completed: Rc::new(Cell::new(false)),
        }
    }

    fn update_filter(&mut self, query: String, cx: &mut Context<Self>) {
        self.snapshot = self.core.set_filter(query);
        self.consume_notifications();
        cx.notify();
    }

    fn clear_filter(&mut self, cx: &mut Context<Self>) {
        self.snapshot = self.core.clear_filter();
        self.consume_notifications();
        cx.notify();
    }

    fn consume_notifications(&mut self) {
        let batch = self.core.drain_notifications();
        if let Some(last) = batch.notifications.last() {
            match last {
                CoreNotification::FilterUpdated { .. } | CoreNotification::FilterCleared => {}
            }
        }
        if batch.dropped > 0 {
            self.snapshot.status_line = format!(
                "{} ({} earlier updates collapsed)",
                self.snapshot.status_line, batch.dropped
            );
        }
    }
}

impl Render for WorkbenchView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let filter_focused = self.filter_focus.is_focused(window);
        let history_focused = self.history_focus.is_focused(window);
        let detail_focused = self.detail_focus.is_focused(window);

        let filter_display = if self.snapshot.filter_query.is_empty() && !filter_focused {
            "Filter history (Ctrl+L)".to_string()
        } else if filter_focused {
            format!("{}▏", self.snapshot.filter_query)
        } else {
            self.snapshot.filter_query.clone()
        };

        let status_text = format!(
            "{} · Ctrl+L filter · Ctrl+1 history · Ctrl+2 detail · Tab cycle",
            self.snapshot.status_line
        );

        let el = div()
            .id("workbench")
            .role(Role::Application)
            .aria_label(self.snapshot.window_title)
            .key_context("Workbench")
            .on_action(cx.listener(|this, _: &FocusFilter, w, cx| w.focus(&this.filter_focus, cx)))
            .on_action(
                cx.listener(|this, _: &FocusHistory, w, cx| w.focus(&this.history_focus, cx)),
            )
            .on_action(cx.listener(|this, _: &FocusDetail, w, cx| w.focus(&this.detail_focus, cx)))
            .on_action(cx.listener(|_, _: &CycleFocus, w, cx| w.focus_next(cx)))
            .on_action(cx.listener(|_, _: &CycleFocusBack, w, cx| w.focus_prev(cx)))
            .size_full()
            .flex()
            .flex_col()
            .bg(rgb(0x1e1e2e))
            .text_color(rgb(0xcdd6f4))
            .text_sm()
            .child(
                div()
                    .id("toolbar")
                    .role(Role::Toolbar)
                    .aria_label("Project and listener")
                    .flex()
                    .gap_4()
                    .px_3()
                    .py_1()
                    .bg(rgb(0x181825))
                    .child(
                        div()
                            .id("project-status")
                            .role(Role::Label)
                            .aria_label(self.snapshot.project.label())
                            .child(format!("Project: {}", self.snapshot.project.label())),
                    )
                    .child(
                        div()
                            .id("listener-status")
                            .role(Role::Status)
                            .aria_label(self.snapshot.listener.label())
                            .child(self.snapshot.listener.label()),
                    )
                    .child(
                        div()
                            .text_color(rgb(0x9399b2))
                            .child(format!("{} exchanges", self.snapshot.exchange_count)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .py_1()
                    .child(div().child("Filter"))
                    .child(
                        div()
                            .id("filter")
                            .role(Role::SearchInput)
                            .aria_label("History filter")
                            .aria_value(self.snapshot.filter_query.clone())
                            .aria_placeholder("Filter history")
                            .key_context("Filter")
                            .track_focus(&self.filter_focus)
                            .on_key_down(cx.listener(|this, e: &KeyDownEvent, _w, cx| {
                                let m = &e.keystroke.modifiers;
                                if m.control || m.alt || m.platform {
                                    return;
                                }
                                if let Some(ch) = &e.keystroke.key_char
                                    && !ch.chars().any(char::is_control)
                                {
                                    let next = format!("{}{}", this.snapshot.filter_query, ch);
                                    this.update_filter(next, cx);
                                    cx.stop_propagation();
                                }
                            }))
                            .on_action(cx.listener(|this, _: &FilterBackspace, _w, cx| {
                                let mut next = this.snapshot.filter_query.clone();
                                next.pop();
                                this.update_filter(next, cx);
                            }))
                            .on_action(cx.listener(|this, _: &ClearFilter, _w, cx| {
                                this.clear_filter(cx);
                            }))
                            .on_click(cx.listener(|this, _, w, cx| w.focus(&this.filter_focus, cx)))
                            .flex_1()
                            .px_2()
                            .py_0p5()
                            .rounded_sm()
                            .font_family(MONO)
                            .bg(rgb(0x11111b))
                            .border_1()
                            .border_color(if filter_focused {
                                rgb(0xf5c2e7)
                            } else {
                                rgb(0x45475a)
                            })
                            .when(
                                self.snapshot.filter_query.is_empty() && !filter_focused,
                                |d| d.text_color(rgb(0x6c7086)),
                            )
                            .child(filter_display),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div()
                            .id("history")
                            .role(Role::ListBox)
                            .aria_label("Exchange history")
                            .key_context("History")
                            .track_focus(&self.history_focus)
                            .on_click(
                                cx.listener(|this, _, w, cx| w.focus(&this.history_focus, cx)),
                            )
                            .w(relative(0.55))
                            .flex()
                            .flex_col()
                            .border_r_1()
                            .border_color(if history_focused {
                                rgb(0xf5c2e7)
                            } else {
                                rgb(0x313244)
                            })
                            .when(history_focused, |d| d.border_1())
                            .child(
                                div()
                                    .flex()
                                    .gap_2()
                                    .px_2()
                                    .py_1()
                                    .font_family(MONO)
                                    .text_xs()
                                    .text_color(rgb(0x9399b2))
                                    .child(div().w(px(48.)).child("#"))
                                    .child(div().w(px(64.)).child("Method"))
                                    .child(div().w(px(140.)).child("Host"))
                                    .child(div().flex_1().child("Path"))
                                    .child(div().w(px(52.)).child("Status"))
                                    .child(div().w(px(72.)).child("Size")),
                            )
                            .child(
                                div()
                                    .id("history-empty")
                                    .role(Role::Status)
                                    .aria_label(self.snapshot.empty_history.message())
                                    .p_4()
                                    .text_color(rgb(0x9399b2))
                                    .child(self.snapshot.empty_history.message()),
                            ),
                    )
                    .child(
                        div()
                            .id("detail")
                            .role(Role::Document)
                            .aria_label("Exchange detail")
                            .key_context("Detail")
                            .track_focus(&self.detail_focus)
                            .on_click(cx.listener(|this, _, w, cx| w.focus(&this.detail_focus, cx)))
                            .flex_1()
                            .min_w_0()
                            .when(detail_focused, |d| d.border_1().border_color(rgb(0xf5c2e7)))
                            .child(
                                div()
                                    .id("detail-empty")
                                    .role(Role::Status)
                                    .aria_label(self.snapshot.detail.message())
                                    .p_4()
                                    .text_color(rgb(0x9399b2))
                                    .child(self.snapshot.detail.message()),
                            ),
                    ),
            )
            .child(
                div()
                    .id("statusbar")
                    .role(Role::Status)
                    .aria_label(status_text.clone())
                    .px_3()
                    .py_0p5()
                    .bg(rgb(0x181825))
                    .text_xs()
                    .child(status_text),
            );

        if self.smoke_launch && !self.smoke_completed.get() {
            let done = self.smoke_completed.clone();
            el.child(
                canvas(
                    |_, _, _| (),
                    move |_, _, window, cx| {
                        if !done.replace(true) {
                            let scale = window.scale_factor();
                            let viewport = window.viewport_size();
                            let gpu = window.gpu_specs().map_or_else(
                                || "unknown".to_string(),
                                |g| format!("{} (software={})", g.device_name, g.is_software_emulated),
                            );
                            eprintln!(
                                "workbench-desktop: window ready (os={}, arch={}, scale={scale:.2}, viewport={:.0}x{:.0}, gpu={gpu}, first_frame_painted=true)",
                                std::env::consts::OS,
                                std::env::consts::ARCH,
                                viewport.width.as_f32(),
                                viewport.height.as_f32(),
                            );
                            // Quit from a foreground task rather than `cx.defer`: `open_window`
                            // paints the first frame synchronously inside `on_finish_launching`,
                            // before Linux's `calloop::EventLoop::run` starts and clears its
                            // `stop` flag. A foreground task runs once the event loop is active
                            // on every platform.
                            cx.spawn(async move |cx| {
                                cx.update(|cx| cx.quit());
                            })
                            .detach();
                        }
                    },
                )
                .absolute()
                .size_0(),
            )
        } else {
            el
        }
    }
}
