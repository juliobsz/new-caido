//! Text comparison with a single virtualized viewport for both sides.
#[path = "../state/comparer.rs"]
mod adapter;
use super::PageId;
use crate::state::AppState;
use crate::widgets::utility::{caption, editor, received_text, set_text, toolbar};
use crate::widgets::{MessageKind, empty_state, inline_message, page_header, text_color};
use adapter::{Cell, Kind, Mode, Report};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Editor, EditorState, InputEvent};
use gpui_kit::component::{
    ActiveTheme, ColorName, Disableable, Sizable, StyledExt, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;

pub fn build(_: PageId, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| ComparerPage::new(window, cx)).into()
}

pub struct ComparerPage {
    state: Entity<AppState>,
    left: Entity<EditorState>,
    right: Entity<EditorState>,
    mode: Mode,
    report: Option<Report>,
    cursor: usize,
    scroll: UniformListScrollHandle,
    task: Option<Task<()>>,
    busy: bool,
    error: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl ComparerPage {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let left = editor("text", "Paste original text", window, cx);
        let right = editor("text", "Paste revised text", window, cx);
        let mut subscriptions: Vec<_> = [&left, &right]
            .into_iter()
            .map(|field| {
                cx.subscribe(field, |this, _, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change) {
                        this.reset(cx);
                    }
                })
            })
            .collect();
        let state = AppState::global(cx);
        subscriptions.push(cx.observe(&state, |_, _, cx| cx.notify()));
        Self {
            state,
            left,
            right,
            mode: Mode::Line,
            report: None,
            cursor: 0,
            scroll: UniformListScrollHandle::new(),
            task: None,
            busy: false,
            error: None,
            _subscriptions: subscriptions,
        }
    }

    fn reset(&mut self, cx: &mut Context<Self>) {
        self.task = None;
        self.busy = false;
        self.error = None;
        self.report = None;
        self.cursor = 0;
        cx.notify();
    }

    fn compare(&mut self, cx: &mut Context<Self>) {
        self.reset(cx);
        let a = self.left.read(cx).value().to_string();
        let b = self.right.read(cx).value().to_string();
        if a.is_empty() && b.is_empty() {
            return;
        }
        self.busy = true;
        let job = self.state.read(cx).compare_text(a, b, self.mode, cx);
        self.task = Some(cx.spawn(async move |this, cx| {
            let result = job.await;
            _ = this.update(cx, |this, cx| {
                this.busy = false;
                match result {
                    Ok(report) => {
                        this.report = Some(report);
                        this.jump(0, cx);
                    }
                    Err(e) => this.error = Some(e),
                }
                cx.notify();
            });
        }));
    }

    fn jump(&mut self, delta: isize, cx: &mut Context<Self>) {
        if let Some(report) = &self.report
            && !report.changes.is_empty()
        {
            self.cursor =
                (self.cursor as isize + delta).rem_euclid(report.changes.len() as isize) as usize;
            self.scroll
                .scroll_to_item(report.changes[self.cursor], ScrollStrategy::Center);
            cx.notify();
        }
    }

    fn cell(cell: Option<&Cell>, left: bool, kind: Kind, active: bool, cx: &App) -> Div {
        let theme = cx.theme();
        let color = if left {
            ColorName::Rose
        } else {
            ColorName::Emerald
        };
        let tint = text_color(color, cx);
        let changed = kind != Kind::Equal;
        let mut view = h_flex()
            .flex_1()
            .min_w_0()
            .h_full()
            .gap_2()
            .px_2()
            .overflow_hidden()
            .when(left, |d| d.border_r_1().border_color(theme.border));
        let Some(cell) = cell else {
            return view.bg(theme.muted.opacity(0.5));
        };
        if changed {
            view = view.bg(tint.opacity(if active { 0.19 } else { 0.10 }));
        }
        let style = HighlightStyle {
            background_color: Some(tint.opacity(0.28)),
            ..Default::default()
        };
        let content = StyledText::new(cell.text.clone())
            .with_highlights(cell.highlights.iter().cloned().map(|span| (span, style)));
        view.child(
            div()
                .flex_shrink_0()
                .w(px(52.))
                .text_right()
                .text_color(theme.muted_foreground)
                .child(cell.offset.to_string()),
        )
        .child(div().w(px(12.)).text_color(tint).child(if !changed {
            ""
        } else if left {
            "−"
        } else {
            "+"
        }))
        .child(div().flex_1().min_w_0().truncate().child(content))
    }

    fn results(&self, cx: &Context<Self>) -> AnyElement {
        if let Some(err) = &self.error {
            return div()
                .p_4()
                .child(inline_message(MessageKind::Error, err.clone(), cx))
                .into_any_element();
        }
        let Some(report) = &self.report else {
            let (title, detail) = if self.busy {
                ("Comparing…", "Aligning changes across both inputs.")
            } else {
                (
                    "Compare two versions",
                    "Paste the original and revised text above, then choose Compare.",
                )
            };
            return empty_state(IconName::GitCompare, title, detail, cx).into_any_element();
        };
        if report.changes.is_empty() {
            return empty_state(
                IconName::GitCompare,
                "Inputs match",
                "There are no differences to display.",
                cx,
            )
            .into_any_element();
        }
        let weak = cx.weak_entity();
        uniform_list(
            "comparison-results",
            report.rows.len(),
            move |range, _, cx| {
                let Some(page) = weak.upgrade() else {
                    return vec![];
                };
                let page = page.read(cx);
                let Some(report) = &page.report else {
                    return vec![];
                };
                range
                    .filter_map(|index| {
                        let row = report.rows.get(index)?;
                        let active = report.changes.get(page.cursor) == Some(&index);
                        Some(
                            h_flex()
                                .h(px(26.))
                                .w_full()
                                .text_xs()
                                .font_family(cx.theme().mono_font_family.clone())
                                .child(Self::cell(row.left.as_ref(), true, row.kind, active, cx))
                                .child(Self::cell(row.right.as_ref(), false, row.kind, active, cx)),
                        )
                    })
                    .collect()
            },
        )
        .track_scroll(&self.scroll)
        .size_full()
        .into_any_element()
    }

    #[cfg(test)]
    pub(crate) fn example(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let a = "{\n  \"name\": \"Trail guide\",\n  \"edition\": 3,\n  \"language\": \"en\",\n  \"region\": \"West\",\n  \"pages\": 128,\n  \"format\": \"print\"\n}";
        let b = a
            .replace("edition\": 3", "edition\": 4")
            .replace("  \"region\": \"West\",\n", "")
            .replace("print", "digital")
            .replace("128,", "128,\n  \"maps\": 12,");
        set_text(&self.left, a, window, cx);
        set_text(&self.right, b, window, cx);
        self.compare(cx);
    }
}

impl Render for ComparerPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let meta = PageId::Comparer.meta();
        let mut modes = h_flex().gap_1();
        for (mode, label) in [
            (Mode::Line, "Lines"),
            (Mode::Word, "Words"),
            (Mode::Byte, "Bytes"),
        ] {
            modes = modes.child(
                Button::new(label)
                    .small()
                    .ghost()
                    .when(mode == self.mode, |b| b.secondary())
                    .label(label)
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.mode = mode;
                        this.compare(cx);
                    })),
            );
        }
        let mut summary = toolbar(cx).flex_wrap().border_t_1().child(modes);
        let mut count = 0;
        if let Some(report) = &self.report {
            count = report.changes.len();
            let s = report.summary;
            summary = summary
                .child(
                    div()
                        .text_xs()
                        .text_color(text_color(ColorName::Rose, cx))
                        .child(format!("−{} removed", s.removed)),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(text_color(ColorName::Emerald, cx))
                        .child(format!("+{} added", s.added)),
                )
                .child(caption(format!("{} unchanged", s.unchanged), cx))
                .when(report.mode != self.mode, |bar| {
                    bar.child(caption("Binary input · byte offsets", cx))
                });
        }
        summary = summary.child(div().flex_1()).when(count > 0, |bar| {
            bar.child(caption(
                format!("Change {} of {count}", self.cursor + 1),
                cx,
            ))
        });
        for (delta, id, icon) in [
            (-1, "Previous difference", IconName::ArrowUp),
            (1, "Next difference", IconName::ArrowDown),
        ] {
            summary = summary.child(
                Button::new(id)
                    .small()
                    .outline()
                    .icon(icon)
                    .tooltip(id)
                    .disabled(count < 2)
                    .on_click(cx.listener(move |this, _, _, cx| this.jump(delta, cx))),
            );
        }
        let items = self.state.read(cx).inbox.items(PageId::Comparer);
        let panel = |label: &'static str, field: &Entity<EditorState>| {
            let weak = cx.weak_entity();
            let target = field.clone();
            v_flex()
                .min_w_0()
                .flex_1()
                .gap_2()
                .child(
                    h_flex()
                        .gap_3()
                        .child(div().text_sm().font_semibold().child(label))
                        .when(!items.is_empty(), |row| {
                            row.child(received_text(label, items, move |text, window, cx| {
                                _ = weak.update(cx, |page, cx| {
                                    set_text(&target, text, window, cx);
                                    page.reset(cx);
                                });
                            }))
                        }),
                )
                .child(Editor::new(field).aria_label(label).h(px(202.)))
        };
        v_flex()
            .size_full()
            .child(
                page_header(meta.icon, meta.title, meta.summary, cx)
                    .child(
                        Button::new("compare-swap")
                            .small()
                            .outline()
                            .label("Swap")
                            .on_click(cx.listener(|this, _, _, cx| {
                                std::mem::swap(&mut this.left, &mut this.right);
                                this.compare(cx);
                            })),
                    )
                    .child(
                        Button::new("compare-run")
                            .small()
                            .primary()
                            .label("Compare")
                            .disabled(self.busy)
                            .on_click(cx.listener(|this, _, _, cx| this.compare(cx))),
                    ),
            )
            .child(
                h_flex()
                    .flex_shrink_0()
                    .gap_4()
                    .p_4()
                    .child(panel("Original", &self.left))
                    .child(panel("Revised", &self.right)),
            )
            .child(summary)
            .child(div().flex_1().min_h_0().child(self.results(cx)))
    }
}

#[cfg(test)]
mod tests {
    use super::{ComparerPage, Mode, PageId};
    use gpui_kit::{AppContext, TestAppContext};
    #[gpui_kit::test]
    async fn comparison_counts_and_navigation(cx: &mut TestAppContext) {
        let (win, page) = crate::widgets::utility::test_page::<ComparerPage>(PageId::Comparer, cx);
        cx.update_window(win, |_, window, cx| {
            page.update(cx, |p, cx| p.example(window, cx))
        })
        .unwrap();
        cx.run_until_parked();
        page.update(cx, |p, cx| {
            let report = p.report.as_ref().unwrap();
            let s = report.summary;
            assert_eq!((s.removed, s.added, s.unchanged), (3, 3, 5));
            assert_eq!(report.changes.len(), 3);
            assert_eq!(report.rows[2].left.as_ref().unwrap().highlights.len(), 1);
            p.jump(-1, cx);
            assert_eq!(p.cursor, 2);
            p.mode = Mode::Byte;
            p.compare(cx);
        });
        cx.run_until_parked();
        page.read_with(cx, |p, _| {
            assert_eq!(p.report.as_ref().unwrap().mode, Mode::Byte)
        });
    }

    #[gpui_kit::test]
    async fn long_unicode_changes_remain_visible(cx: &mut TestAppContext) {
        let (win, page) = crate::widgets::utility::test_page::<ComparerPage>(PageId::Comparer, cx);
        let prefix = "☀".repeat(30);
        cx.update_window(win, |_, window, cx| {
            page.update(cx, |p, cx| {
                super::set_text(&p.left, format!("{prefix}old"), window, cx);
                super::set_text(&p.right, format!("{prefix}new"), window, cx);
                p.compare(cx);
            })
        })
        .unwrap();
        cx.run_until_parked();
        page.update(cx, |p, cx| {
            let report = p.report.as_ref().unwrap();
            let index = report.changes[0];
            assert!(index > 0);
            let cell = report.rows[index].right.as_ref().unwrap();
            assert_eq!(&cell.text[cell.highlights[0].clone()], "new");
            p.mode = Mode::Word;
            p.compare(cx);
        });
        cx.run_until_parked();
        page.read_with(cx, |p, _| {
            let s = p.report.as_ref().unwrap().summary;
            assert_eq!((s.removed, s.added), (1, 1));
        });
    }
}
