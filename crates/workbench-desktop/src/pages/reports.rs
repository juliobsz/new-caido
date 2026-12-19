//! Read-only source previews. A save dialog always exports the precise
//! snapshot that was visible when the dialog opened.

use super::{
    PageId,
    results::{Report, Results, Scope},
};
use crate::{
    state::AppState,
    widgets::{empty_state, field_label, format_bytes, page_header, results::shell},
};
use gpui_kit::{
    assets::IconName,
    component::{
        ActiveTheme, Disableable, Icon, Sizable, StyledExt,
        button::{Button, ButtonVariants},
        h_flex,
        input::{Editor, EditorState},
        switch::Switch,
        v_flex,
    },
    prelude::*,
    *,
};
use std::sync::Arc;
use workbench_core::tools::findings::{FindingStore, ReportFormat};

pub fn build(_: PageId, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| ReportsPage::new(window, cx)).into()
}

const FORMATS: [(ReportFormat, &str, &str); 4] = [
    (ReportFormat::Html, "HTML", "html"),
    (ReportFormat::Markdown, "Markdown", "md"),
    (ReportFormat::Xml, "XML", "xml"),
    (ReportFormat::Json, "JSON", "json"),
];

pub(crate) struct ReportsPage {
    results: Entity<Results>,
    pub output: Entity<EditorState>,
    format: usize,
    scope: usize,
    evidence: bool,
    redact: bool,
    epoch: u64,
    request: Option<(Report, Arc<FindingStore>)>,
    pending: Option<Task<()>>,
    pub preview: Option<Result<(usize, Arc<str>), String>>,
    displayed: bool,
    _observe: Subscription,
}

impl ReportsPage {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let results = AppState::results(cx);
        let output = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("text")
                .line_number(true)
                .soft_wrap(true)
                .searchable(true)
        });
        Self {
            output,
            format: 1,
            scope: 0,
            evidence: true,
            redact: true,
            epoch: 0,
            request: None,
            pending: None,
            preview: None,
            displayed: false,
            _observe: cx.observe(&results, |_, _, cx| cx.notify()),
            results,
        }
    }

    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = self.results.read(cx);
        let data = &state.data;
        if state.epoch != self.epoch {
            self.epoch = state.epoch;
            self.pending = None;
            self.preview = None;
            self.request = None;
            self.redact = true;
            self.scope = 0;
        }
        if data.store.is_empty() || !data.ready() {
            return;
        }
        let options = Report {
            format: FORMATS[self.format].0,
            evidence: self.evidence,
            redact: self.redact,
            scope: match self.scope {
                1 => Scope::Filtered(data.filter.clone()),
                2 => Scope::Selected(data.selection()),
                _ => Scope::All,
            },
        };
        if !self
            .request
            .as_ref()
            .is_some_and(|(old, store)| *old == options && Arc::ptr_eq(store, &data.store))
        {
            let store = data.store.clone();
            self.request = Some((options.clone(), store.clone()));
            self.preview = None;
            self.displayed = false;
            let work = cx
                .background_executor()
                .spawn(async move { options.render(&store) });
            self.pending = Some(cx.spawn(async move |this, cx| {
                let result = work.await;
                this.update(cx, |this, cx| {
                    this.preview = Some(result);
                    cx.notify();
                })
                .ok();
            }));
        }
        if let Some(Ok((_, text))) = &self.preview
            && !self.displayed
        {
            self.displayed = true;
            let language = match FORMATS[self.format].0 {
                ReportFormat::Html => "html",
                ReportFormat::Json => "json",
                _ => "text",
            };
            self.output.update(cx, |e, cx| {
                e.set_highlighter(language, cx);
                e.set_value(text.to_string(), window, cx);
            });
        }
    }
}

impl Render for ReportsPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync(window, cx);
        let base = match shell(PageId::Reports, &self.results, cx) {
            Ok(v) => v,
            Err(blank) => return blank,
        };
        let state = self.results.read(cx);
        let data = &state.data;
        let meta = PageId::Reports.meta();
        let app = state.app.clone();
        let theme = cx.theme();
        let mut header = page_header(
            meta.icon,
            meta.title,
            "Build a report from project findings and review the exact output before saving.",
            cx,
        );
        if data.store.is_empty() {
            return base
                .child(header)
                .child(
                    empty_state(
                        meta.icon,
                        "No findings to report",
                        "Run a scan to collect findings for this project.",
                        cx,
                    )
                    .child(
                        Button::new("scanner")
                            .small()
                            .primary()
                            .label("Open scanner")
                            .on_click(move |_, _, cx| {
                                app.update(cx, |s, cx| s.navigate(PageId::Scanner, cx))
                            }),
                    ),
                )
                .into_any_element();
        }
        let ready = matches!(self.preview, Some(Ok((n, _))) if n > 0);
        let (_, label, ext) = FORMATS[self.format];
        header = header.child(
            Button::new("export-report")
                .small()
                .primary()
                .icon(Icon::new(IconName::FileDown))
                .label(if data.writing {
                    "Saving…"
                } else {
                    "Export report…"
                })
                .disabled(!ready || data.writing)
                .on_click(cx.listener(move |this, _, _, cx| {
                    if let Some(Ok((_, text))) = &this.preview {
                        this.results
                            .update(cx, |s, cx| s.prompt_report(text.clone(), ext, cx));
                    }
                })),
        );
        let total = data.store.len();
        let filtered = data
            .rows()
            .into_iter()
            .filter(|f| data.filter.matches(f))
            .count();
        let marked = data.selection().len();
        let selection_hint = "Use Findings to change filters or mark rows. With no marks, selection uses the open finding.";
        let redaction_hint = "Redaction covers header evidence only. Review notes, URLs and body excerpts before sharing.";
        let scopes = [
            ("All findings", total),
            ("Filtered", filtered),
            ("Selection", marked),
        ];
        let options = v_flex()
            .id("options")
            .w(px(288.))
            .flex_shrink_0()
            .p_5()
            .gap_3()
            .border_r_1()
            .border_color(theme.border)
            .overflow_y_scroll()
            .child(div().text_sm().font_semibold().child("Findings"))
            .children(scopes.into_iter().enumerate().map(|(i, (name, n))| {
                Button::new(("scope", i))
                    .small()
                    .w_full()
                    .label(format!("{name}  ·  {n}"))
                    .when(i == self.scope, |b| b.primary())
                    .when(i != self.scope, |b| b.outline())
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.scope = i;
                        cx.notify();
                    }))
            }))
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(selection_hint),
            )
            .child(
                Button::new("choose")
                    .small()
                    .ghost()
                    .icon(Icon::new(IconName::ListFilter))
                    .label("Choose findings")
                    .on_click(move |_, _, cx| {
                        app.update(cx, |s, cx| s.navigate(PageId::Findings, cx))
                    }),
            )
            .child(
                div()
                    .pt_4()
                    .border_t_1()
                    .border_color(theme.border)
                    .text_sm()
                    .font_semibold()
                    .child("Format"),
            )
            .child(
                h_flex()
                    .flex_wrap()
                    .gap_2()
                    .children(FORMATS.iter().enumerate().map(|(i, (_, name, _))| {
                        Button::new(("format", i))
                            .small()
                            .w(px(114.))
                            .label(*name)
                            .when(i == self.format, |b| b.primary())
                            .when(i != self.format, |b| b.outline())
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.format = i;
                                cx.notify();
                            }))
                    })),
            )
            .child(
                div()
                    .mt_2()
                    .pt_4()
                    .border_t_1()
                    .border_color(theme.border)
                    .text_sm()
                    .font_semibold()
                    .child("Evidence"),
            )
            .child(
                Switch::new("evidence")
                    .small()
                    .label("Include evidence")
                    .checked(self.evidence)
                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                        this.evidence = *on;
                        cx.notify();
                    })),
            )
            .child(
                Switch::new("redact")
                    .small()
                    .label("Redact sensitive headers")
                    .checked(self.redact)
                    .disabled(!self.evidence)
                    .on_click(cx.listener(|this, on: &bool, _, cx| {
                        this.redact = *on;
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(redaction_hint),
            );
        let mut bar = h_flex()
            .gap_2()
            .justify_between()
            .px_4()
            .py_2()
            .border_b_1()
            .border_color(theme.border)
            .child(div().text_sm().font_medium().child(if self.format == 0 {
                "HTML source · preview".to_string()
            } else {
                format!("{label} preview")
            }));
        let body = match &self.preview {
            None => empty_state(IconName::Clock, "Preparing preview…", "", cx).into_any_element(),
            Some(Err(e)) => empty_state(
                IconName::TriangleAlert,
                "Could not prepare report",
                e.clone(),
                cx,
            )
            .into_any_element(),
            Some(Ok((0, _))) => empty_state(
                IconName::ListFilter,
                "No findings selected",
                "Choose a different set or mark rows in Findings.",
                cx,
            )
            .into_any_element(),
            Some(Ok((n, text))) => {
                bar = bar.child(field_label(
                    format!("{n} findings  ·  {}", format_bytes(text.len() as u64)),
                    cx,
                ));
                Editor::new(&self.output)
                    .aria_label("Report source preview")
                    .appearance(false)
                    .readonly(true)
                    .small()
                    .h_full()
                    .into_any_element()
            }
        };
        base.child(header)
            .child(
                h_flex()
                    .items_stretch()
                    .flex_1()
                    .min_h_0()
                    .child(options)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .child(bar)
                            .child(div().flex_1().min_h_0().child(body)),
                    ),
            )
            .into_any_element()
    }
}
