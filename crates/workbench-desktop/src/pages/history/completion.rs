use super::*;
use gpui_kit::base::TestSupportExt as _;

const FIELDS: &[&str] = &[
    "req.method",
    "req.host",
    "req.path",
    "resp.status",
    "resp.mime",
    "resp.len",
    "req.body",
    "resp.body",
    "source",
    "scope",
    "color",
    "note",
    "state",
    "row.id",
    "req.port",
    "req.ext",
    "req.query",
    "req.headers",
    "req.header[\"Host\"]",
    "resp.header[\"Content-Type\"]",
    "req.len",
    "req.raw",
    "resp.time",
    "resp.raw",
];

impl HistoryPage {
    pub(super) fn suggestions(&self, window: &Window, cx: &Context<Self>) -> Option<AnyElement> {
        let input = self.filter.read(cx);
        if !self.complete || !input.focus_handle(cx).is_focused(window) {
            return None;
        }
        let text = input.value();
        let prefix = &text[..input.cursor()];
        let start = prefix
            .rfind(|c: char| c.is_whitespace() || c == '(')
            .map_or(0, |i| i + prefix[i..].chars().next().unwrap().len_utf8());
        let partial = prefix[start..].to_ascii_lowercase();
        let before = prefix[..start]
            .split_whitespace()
            .next_back()
            .unwrap_or("")
            .trim_start_matches('(');
        let options: &[&str] = if before.is_empty()
            || matches!(before.to_ascii_lowercase().as_str(), "and" | "or" | "not")
        {
            FIELDS
        } else if matches!(
            before,
            "resp.status" | "resp.len" | "resp.time" | "req.len" | "req.port" | "row.id"
        ) {
            &["eq", "ne", "gt", "gte", "lt", "lte"]
        } else if FIELDS.contains(&before) || before.ends_with(']') {
            &[
                "eq", "ne", "cont", "ncont", "like", "nlike", "regex", "nregex",
            ]
        } else {
            return None;
        };
        let items: Vec<_> = options
            .iter()
            .filter(|v| v.starts_with(&partial) && **v != partial)
            .collect();
        if items.is_empty() {
            return None;
        }
        let end = prefix.len();
        let height = px(8. + items.len().min(8) as f32 * 26.);
        let list = v_flex()
            .id("auto-list")
            .p_1()
            .size_full()
            .overflow_y_scroll()
            .children(items.into_iter().enumerate().map(|(i, &word)| {
                div()
                    .id(("suggest", i))
                    .test_support()
                    .flex_shrink_0()
                    .h(px(26.))
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .cursor_pointer()
                    .text_xs()
                    .font_family(cx.theme().mono_font_family.clone())
                    .hover(|d| d.bg(cx.theme().accent))
                    .child(word)
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, window, cx| {
                            cx.stop_propagation();
                            this.filter.update(cx, |input, cx| {
                                input.set_selected_range(start..end, cx);
                                input.replace(format!("{word} "), window, cx);
                                input.focus(window, cx);
                            });
                            let value = this.filter.read(cx).value().to_string();
                            this.filter_seen = value.clone();
                            this.state.update(cx, |s, cx| s.set_filter_text(value, cx));
                            cx.notify();
                        }),
                    )
            }));
        Some(
            div()
                .id("suggestions")
                .h(height + px(2.))
                .absolute()
                .occlude()
                .top(px(34.))
                .left(px(16.))
                .w(px(258.))
                .bg(cx.theme().popover)
                .border_1()
                .border_color(cx.theme().border)
                .rounded_md()
                .shadow_md()
                .child(list)
                .into_any_element(),
        )
    }

    pub(super) fn diagnostic(&self, error: String, cx: &App) -> Div {
        let state = self.state.read(cx);
        let span = state.saved_filters.span.clone().unwrap_or_default();
        let text = &state.filter_query;
        let token = text.get(span).filter(|s| !s.is_empty()).unwrap_or("▏");
        h_flex()
            .px_4()
            .py_1()
            .gap_2()
            .child(inline_message(MessageKind::Error, error, cx))
            .child(
                div()
                    .text_xs()
                    .font_family(cx.theme().mono_font_family.clone())
                    .text_color(cx.theme().danger)
                    .underline()
                    .truncate()
                    .child(token.to_string()),
            )
    }
}
