//! All recorded tools, with independent filtering and a frozen view when paused.
use super::{
    PageId,
    history::inspect::{Results, ensure_traffic, traffic_error},
};
use crate::{
    state::AppState,
    widgets::{empty_state, page_header},
};
use gpui_kit::component::{
    ActiveTheme, Disableable, Sizable,
    button::{Button, ButtonVariants},
    h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use std::{collections::BTreeMap, sync::Arc};
use workbench_core::ExchangeSummary;

pub fn build(_: PageId, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| {
        let state = AppState::global(cx);
        LoggerPage {
            _observe: cx.observe(&state, |_, _, cx| cx.notify()),
            state,
            results: Results::new(true, window, cx),
            source: None,
            paused: None,
            epoch: 0,
            version: None,
            counts: BTreeMap::new(),
        }
    })
    .into()
}
pub struct LoggerPage {
    state: Entity<AppState>,
    pub(crate) results: Results,
    source: Option<String>,
    paused: Option<Vec<Arc<ExchangeSummary>>>,
    epoch: u64,
    version: Option<u64>,
    counts: BTreeMap<String, usize>,
    _observe: Subscription,
}
impl LoggerPage {
    pub(crate) fn filter(&mut self, source: Option<String>, cx: &mut Context<Self>) {
        self.source = source;
        self.version = None;
        cx.notify();
    }
    pub(crate) fn toggle_tail(&mut self, cx: &mut Context<Self>) {
        self.paused = if self.paused.is_some() {
            None
        } else {
            Some(self.state.read(cx).traffic.rows.clone())
        };
        self.version = None;
        cx.notify();
    }
}
impl Render for LoggerPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        ensure_traffic(&self.state, cx);
        let s = self.state.read(cx);
        if self.epoch != s.project_epoch {
            self.source = None;
            self.paused = None;
            self.epoch = s.project_epoch;
            self.version = None;
        }
        let live = self.paused.is_none();
        let open = s.project_open();
        let all = self.paused.as_ref().unwrap_or(&s.traffic.rows);
        let total = all.len();
        if self.version.is_none() || live && self.version != Some(s.traffic.revision) {
            self.counts.clear();
            for row in all {
                *self.counts.entry(row.source.clone()).or_default() += 1;
            }
            let rows = all
                .iter()
                .filter(|r| self.source.as_ref().is_none_or(|v| *v == r.source))
                .cloned()
                .collect();
            let reset = self.version.is_none();
            self.version = Some(s.traffic.revision);
            self.results.set(rows, reset, cx);
            if live {
                self.results
                    .table
                    .update(cx, |t, cx| t.scroll_to_row(0, cx));
            }
        }
        let meta = PageId::Logger.meta();
        if !open {
            return v_flex()
                .size_full()
                .bg(cx.theme().background)
                .child(page_header(meta.icon, meta.title, meta.summary, cx))
                .child(div().flex_1().child(empty_state(
                    meta.icon,
                    "No project open",
                    "Open a project to view recorded traffic.",
                    cx,
                )));
        }
        let chip = |i, label: String, source: Option<String>| {
            Button::new(("source", i))
                .small()
                .label(label)
                .when(self.source == source, |b| b.primary())
                .when(self.source != source, |b| b.outline())
                .on_click(cx.listener(move |this, _, _, cx| this.filter(source.clone(), cx)))
        };
        v_flex()
            .size_full()
            .bg(cx.theme().background)
            .child(
                page_header(
                    meta.icon,
                    meta.title,
                    if live {
                        "Newest exchanges first, across all tools"
                    } else {
                        "Updates paused. Recording continues."
                    },
                    cx,
                )
                .child(
                    Button::new("tail")
                        .small()
                        .outline()
                        .disabled(!open)
                        .label(if live {
                            "Pause live tail"
                        } else {
                            "Resume live tail"
                        })
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_tail(cx))),
                ),
            )
            .children(traffic_error(&self.state, cx))
            .when(open, |d| {
                d.child(
                    h_flex()
                        .px_4()
                        .py_2()
                        .flex_wrap()
                        .gap_2()
                        .border_b_1()
                        .border_color(cx.theme().border)
                        .child(chip(0usize, format!("All  {total}"), None))
                        .children(self.counts.iter().enumerate().map(|(i, (source, count))| {
                            chip(i + 1, format!("{source}  {count}"), Some(source.clone()))
                        })),
                )
            })
            .child(self.results.render(window, cx))
    }
}
