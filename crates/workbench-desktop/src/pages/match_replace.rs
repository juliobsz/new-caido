use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::{ActiveTheme, Sizable, StyledExt, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use workbench_core::rules::{Matcher, RuleOperation};

use super::PageId;
use crate::state::AppState;
use crate::widgets::page_header;

pub fn build(_: PageId, _window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(MatchReplacePage::new).into()
}

pub struct MatchReplacePage {
    state: Entity<AppState>,
    _observe: Subscription,
}

impl MatchReplacePage {
    fn new(cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        state.update(cx, |s, _| {
            let _ = s.ensure_match_replace();
        });
        Self {
            _observe: cx.observe(&state, |_, _, cx| cx.notify()),
            state,
        }
    }
}

impl Render for MatchReplacePage {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.state.update(cx, |state, _| {
            let _ = state.ensure_match_replace();
        });
        let state = self.state.read(cx);
        let theme = cx.theme();
        let rows = v_flex()
            .gap_1()
            .children(
                state
                    .match_replace
                    .set
                    .rules
                    .iter()
                    .enumerate()
                    .map(|(index, rule)| {
                        let matcher = match &rule.matcher {
                            Matcher::Literal(value) => format!("literal {value}"),
                            Matcher::Regex(value) => format!("regex {value}"),
                        };
                        let replacement = match &rule.operation {
                            RuleOperation::Replace(value) => value.clone(),
                            RuleOperation::AddHeader { name, value } => {
                                format!("add {name}: {value}")
                            }
                            RuleOperation::RemoveHeader { name } => format!("remove {name}"),
                            RuleOperation::Script(_) => "script".into(),
                        };
                        let id = index;
                        h_flex()
                            .id(("rule", id))
                            .gap_3()
                            .px_3()
                            .py_2()
                            .rounded_md()
                            .border_1()
                            .border_color(theme.border)
                            .child(
                                Button::new(format!("enabled-{id}"))
                                    .ghost()
                                    .small()
                                    .label(if rule.enabled { "ON" } else { "OFF" })
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.state.update(cx, |s, cx| s.toggle_match_rule(id, cx))
                                    })),
                            )
                            .child(div().w(px(180.)).text_sm().child(rule.name.clone()))
                            .child(
                                div()
                                    .w(px(170.))
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(format!("{:?}", rule.part)),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .font_family(theme.mono_font_family.clone())
                                    .text_xs()
                                    .child(matcher),
                            )
                            .child(
                                div()
                                    .w(px(180.))
                                    .font_family(theme.mono_font_family.clone())
                                    .text_xs()
                                    .child(replacement),
                            )
                            .child(
                                Button::new(format!("delete-{id}"))
                                    .ghost()
                                    .small()
                                    .label("Delete")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.state.update(cx, |s, cx| s.delete_match_rule(id, cx))
                                    })),
                            )
                    }),
            );
        let preview = div().mt_4().p_4().rounded_lg().border_1().border_color(theme.border).child(div().text_sm().font_semibold().child("Live preview")).child(div().mt_2().text_xs().text_color(theme.muted_foreground).child("Paste a sample HTTP message in the editor to inspect the transformed result."));
        let add = Button::new("add-rule")
            .primary()
            .label("Add rule")
            .on_click(
                cx.listener(|this, _, _, cx| this.state.update(cx, |s, cx| s.add_match_rule(cx))),
            );
        let presets = Button::new("presets")
            .ghost()
            .label("Load presets")
            .on_click(cx.listener(|this, _, _, cx| {
                this.state.update(cx, |s, cx| s.load_match_presets(cx))
            }));
        let toolbar = h_flex().justify_end().gap_2().child(presets).child(add);
        let content = v_flex()
            .flex_1()
            .p_4()
            .gap_3()
            .child(toolbar)
            .child(rows)
            .child(preview);
        v_flex()
            .size_full()
            .child(page_header(
                gpui_kit::assets::IconName::Replace,
                "Match & Replace",
                "Rewrite traffic in registration order",
                cx,
            ))
            .child(content)
            .into_any_element()
    }
}
