//! Scripts: the project's Rhai filter, transform and analyze scripts with a
//! code editor, compile errors marked on their line, an enable switch
//! (enabled transform scripts rewrite proxied traffic) and manual runs on an
//! exchange.

use gpui_kit::assets::IconName;
use gpui_kit::base::input::{Diagnostic, DiagnosticSeverity, Position};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Editor, EditorState, Input, InputEvent, InputState};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme, ColorName, Disableable, Icon, Sizable, StyledExt, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use workbench_core::automation::script::{ScriptError, ScriptKind};

use super::PageId;
use crate::state::AppState;
use crate::state::automation::scripts::{KINDS, kind_label};
use crate::widgets::{MessageKind, empty_state, field_label, inline_message, page_header};

pub fn build(_: PageId, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| ScriptsPage::new(window, cx)).into()
}

/// A Rhai message without its trailing "(line N, position M)".
pub(crate) fn short_message(message: &str) -> &str {
    match message.rfind(" (line ") {
        Some(i) if message.ends_with(')') => &message[..i],
        _ => message,
    }
}

pub(crate) fn kind_color(kind: ScriptKind) -> ColorName {
    match kind {
        ScriptKind::Filter => ColorName::Sky,
        ScriptKind::Transform => ColorName::Amber,
        ScriptKind::Analyze => ColorName::Violet,
    }
}

pub struct ScriptsPage {
    state: Entity<AppState>,
    pub(crate) name: Entity<InputState>,
    pub(crate) editor: Entity<EditorState>,
    output: Entity<EditorState>,
    /// Send-to item the run uses (index into the page's inbox).
    sent: Option<usize>,
    seen_revision: u64,
    /// Compile result last pushed into the editor's diagnostics.
    seen_compile: Option<Result<(), ScriptError>>,
    seen_output: Option<String>,
    _subscriptions: Vec<Subscription>,
}

impl ScriptsPage {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("Script name"));
        let editor = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("javascript")
                .line_number(true)
                .soft_wrap(false)
                .searchable(true)
        });
        let output = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("text")
                .line_number(false)
                .soft_wrap(true)
        });
        let subscriptions = vec![
            cx.observe(&state, |_, _, cx| cx.notify()),
            cx.subscribe(&name, |this, input, event: &InputEvent, cx| {
                if let InputEvent::Change = event {
                    let value = input.read(cx).value().to_string();
                    this.state
                        .update(cx, |s, cx| s.edit_script(cx, |script| script.name = value));
                }
            }),
            cx.subscribe(&editor, |this, input, event: &InputEvent, cx| {
                if let InputEvent::Change = event {
                    let value = input.read(cx).value().to_string();
                    this.state.update(cx, |s, cx| {
                        s.edit_script(cx, |script| script.source = value)
                    });
                }
            }),
        ];
        let mut this = Self {
            state,
            name,
            editor,
            output,
            sent: None,
            seen_revision: u64::MAX,
            seen_compile: None,
            seen_output: None,
            _subscriptions: subscriptions,
        };
        this.sync(window, cx);
        this
    }

    /// Pushes the selected script into the inputs when the selection
    /// changed, and compile errors into the editor's diagnostics.
    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (revision, script, compile, output) = {
            let s = &self.state.read(cx).automation.scripts;
            (
                s.revision,
                s.selected_script().cloned(),
                s.compile.clone(),
                s.run
                    .as_ref()
                    .and_then(|r| r.result.as_ref().ok())
                    .and_then(|o| o.edited.clone()),
            )
        };
        if revision != self.seen_revision {
            self.seen_revision = revision;
            let (name, source) = script.map(|s| (s.name, s.source)).unwrap_or_default();
            self.name
                .update(cx, |input, cx| input.set_value(name, window, cx));
            self.editor
                .update(cx, |input, cx| input.set_value(source, window, cx));
            self.seen_compile = None;
        }
        if compile != self.seen_compile {
            self.seen_compile = compile.clone();
            self.editor.update(cx, |editor, cx| {
                if let Some(diagnostics) = editor.diagnostics_mut() {
                    diagnostics.clear();
                    if let Some(Err(err)) = &compile
                        && err.line > 0
                    {
                        let line = (err.line - 1) as u32;
                        let col = err.column.saturating_sub(1) as u32;
                        diagnostics.push(
                            Diagnostic::new(
                                Position::new(line, col)..Position::new(line, col + 1),
                                short_message(&err.message).to_string(),
                            )
                            .with_severity(DiagnosticSeverity::Error)
                            .with_source("rhai"),
                        );
                    }
                }
                cx.notify();
            });
        }
        if output != self.seen_output {
            self.seen_output = output.clone();
            self.output.update(cx, |input, cx| {
                input.set_value(output.unwrap_or_default(), window, cx)
            });
        }
    }

    fn render_list(&self, cx: &mut Context<Self>) -> Div {
        let state = self.state.read(cx);
        let scripts = state.automation.scripts.store.scripts.clone();
        let selected = state.automation.scripts.selected;
        let open = state.project_open();
        let hooked = state.automation_hook_active();
        let theme = cx.theme();
        let mut list = v_flex().gap_0p5();
        for (i, script) in scripts.iter().enumerate() {
            let muted = theme.muted_foreground;
            list = list.child(
                ListItem::new(("script-row", i))
                    .selected(selected == Some(i))
                    .child(
                        h_flex()
                            .w_full()
                            .gap_2()
                            .child(div().size(px(7.)).rounded_full().flex_shrink_0().bg(
                                if script.enabled {
                                    theme.success
                                } else {
                                    theme.muted_foreground.opacity(0.4)
                                },
                            ))
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .child(div().text_sm().truncate().child(script.name.clone()))
                                    .child(div().text_xs().text_color(muted).child(
                                        if script.enabled {
                                            "Enabled"
                                        } else {
                                            "Disabled"
                                        },
                                    )),
                            )
                            .child(
                                Tag::color(kind_color(script.kind))
                                    .xsmall()
                                    .child(kind_label(script.kind)),
                            ),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.sent = None;
                        this.state.update(cx, |s, cx| s.select_script(i, cx));
                    })),
            );
        }
        let theme = cx.theme();
        v_flex()
            .w(px(280.))
            .h_full()
            .flex_shrink_0()
            .border_r_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .child(
                v_flex()
                    .gap_2()
                    .p_3()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(field_label("New script", cx))
                    .child(
                        h_flex().gap_1().children(KINDS.iter().map(|kind| {
                            let kind = *kind;
                            Button::new(SharedString::from(format!("new-{}", kind_label(kind))))
                                .outline()
                                .xsmall()
                                .flex_1()
                                .icon(Icon::new(IconName::Plus))
                                .label(kind_label(kind))
                                .disabled(!open)
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.state.update(cx, |s, cx| s.add_script(kind, cx));
                                }))
                        })),
                    )
                    .when(hooked, |this| {
                        this.child(inline_message(
                            MessageKind::Success,
                            "Enabled transform scripts are rewriting proxied traffic.",
                            cx,
                        ))
                    }),
            )
            .child(
                div()
                    .id("scripts-list")
                    .flex_1()
                    .overflow_y_scroll()
                    .p_2()
                    .when(scripts.is_empty(), |this| {
                        this.child(
                            div()
                                .p_3()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(if open {
                                    "No scripts yet. Create a filter, transform or analyze script above."
                                } else {
                                    "Open a project to keep scripts with it."
                                }),
                        )
                    })
                    .child(list),
            )
    }

    fn render_compile_bar(&self, cx: &mut Context<Self>) -> Div {
        let state = &self.state.read(cx).automation.scripts;
        let theme = cx.theme();
        let (color, text) = match &state.compile {
            Some(Ok(())) => (theme.success, "Compiles".to_string()),
            Some(Err(err)) if err.line > 0 => (
                theme.danger,
                format!(
                    "Line {}, column {}: {}",
                    err.line,
                    err.column,
                    short_message(&err.message)
                ),
            ),
            Some(Err(err)) => (theme.danger, err.message.clone()),
            None => (theme.muted_foreground, String::new()),
        };
        h_flex()
            .gap_2()
            .px_3()
            .h_7()
            .border_t_1()
            .border_color(theme.border)
            .bg(theme.secondary)
            .text_xs()
            .child(
                Icon::new(if matches!(state.compile, Some(Err(_))) {
                    IconName::CircleX
                } else {
                    IconName::CircleCheck
                })
                .xsmall()
                .text_color(color),
            )
            .child(div().flex_1().truncate().text_color(color).child(text))
            .child(
                div()
                    .text_color(theme.muted_foreground)
                    .child("Rhai · request, response, log(), regex_match(), sha256() …"),
            )
    }

    fn render_run_panel(&self, cx: &mut Context<Self>) -> Div {
        let state = self.state.read(cx);
        let scripts = &state.automation.scripts;
        let running = scripts.running;
        let run = scripts.run.clone();
        let sent: Vec<String> = state
            .inbox
            .items(PageId::Scripts)
            .iter()
            .map(|i| format!("{} {}", i.method, i.url))
            .collect();
        let target = state.run_target(PageId::Scripts, self.sent);
        let can_run = scripts.selected_script().is_some() && !running;
        let theme = cx.theme();
        let mut panel = v_flex()
            .h(px(260.))
            .flex_shrink_0()
            .border_t_1()
            .border_color(theme.border)
            .child(
                h_flex()
                    .gap_2()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(div().text_sm().font_semibold().child("Run"))
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child(format!("on {}", target.label)),
                    )
                    .children(sent.iter().enumerate().rev().take(4).map(|(i, label)| {
                        let selected =
                            self.sent == Some(i) || (self.sent.is_none() && i + 1 == sent.len());
                        Button::new(("sent-target", i))
                            .xsmall()
                            .when(selected, |b| b.primary())
                            .when(!selected, |b| b.ghost())
                            .label(format!("#{}", i + 1))
                            .tooltip(SharedString::from(label.clone()))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.sent = Some(i);
                                cx.notify();
                            }))
                    }))
                    .child(
                        Button::new("script-run")
                            .primary()
                            .small()
                            .icon(Icon::new(IconName::Play))
                            .label("Run on exchange")
                            .loading(running)
                            .disabled(!can_run)
                            .on_click(cx.listener(|this, _, _, cx| {
                                let target =
                                    this.state.read(cx).run_target(PageId::Scripts, this.sent);
                                this.state
                                    .update(cx, |s, cx| s.run_selected_script(target, cx));
                            })),
                    ),
            );
        let body = match run {
            None => v_flex().flex_1().child(
                div()
                    .p_4()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child("Run the script on the newest exchange sent here from HTTP history (right-click a row → Send to Scripts), the history selection, or a sample request."),
            ),
            Some(run) => match run.result {
                Err(err) => v_flex().flex_1().p_3().gap_2().child(inline_message(
                    MessageKind::Error,
                    if err.line > 0 {
                        format!(
                            "{} failed at line {}: {}",
                            run.script,
                            err.line,
                            short_message(&err.message)
                        )
                    } else {
                        format!("{} failed: {}", run.script, err.message)
                    },
                    cx,
                )),
                Ok(out) => {
                    let success = !out.summary.ends_with("false");
                    let mut col = v_flex().flex_1().min_h_0().p_3().gap_2().child(
                        inline_message(
                            if success {
                                MessageKind::Success
                            } else {
                                MessageKind::Info
                            },
                            out.summary.clone(),
                            cx,
                        ),
                    );
                    for note in &out.notes {
                        col = col.child(
                            h_flex()
                                .gap_2()
                                .text_xs()
                                .child(Icon::new(IconName::Info).xsmall())
                                .child(note.clone()),
                        );
                    }
                    for line in &out.log {
                        col = col.child(
                            div()
                                .text_xs()
                                .font_family(theme.mono_font_family.clone())
                                .text_color(theme.muted_foreground)
                                .child(format!("log: {line}")),
                        );
                    }
                    if out.edited.is_some() {
                        col = col.child(
                            div()
                                .flex_1()
                                .min_h(px(80.))
                                .child(Editor::new(&self.output).h_full().readonly(true)),
                        );
                    }
                    col
                }
            },
        };
        panel = panel.child(body);
        panel
    }

    fn render_editor(&self, cx: &mut Context<Self>) -> AnyElement {
        let state = self.state.read(cx);
        let scripts = &state.automation.scripts;
        let Some(script) = scripts.selected_script().cloned() else {
            return empty_state(
                IconName::FileCode,
                "No script selected",
                "Scripts filter, transform and analyze traffic. Enabled transform scripts rewrite proxied requests and responses.",
                cx,
            )
            .into_any_element();
        };
        let index = scripts.selected.unwrap_or(0);
        let selected_kind = KINDS.iter().position(|k| *k == script.kind).unwrap_or(0);
        let error = scripts.error.clone();
        let theme = cx.theme();
        v_flex()
            .size_full()
            .min_w_0()
            .child(
                h_flex()
                    .gap_3()
                    .px_3()
                    .py_2()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(div().w(px(260.)).child(Input::new(&self.name).small()))
                    .child(
                        TabBar::new("script-kind")
                            .segmented()
                            .small()
                            .selected_index(selected_kind)
                            .children(KINDS.iter().map(|k| Tab::new().label(kind_label(*k))))
                            .on_click(cx.listener(|this, ix: &usize, _, cx| {
                                let kind = KINDS[*ix];
                                this.state
                                    .update(cx, |s, cx| s.edit_script(cx, |sc| sc.kind = kind));
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        Switch::new("script-enabled")
                            .checked(script.enabled)
                            .label("Enabled")
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                let checked = *checked;
                                this.state.update(cx, |s, cx| {
                                    s.edit_script(cx, |sc| sc.enabled = checked)
                                });
                            })),
                    )
                    .child(
                        Button::new("script-delete")
                            .ghost()
                            .small()
                            .icon(Icon::new(IconName::Trash))
                            .tooltip("Delete script")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.delete_script(index, cx));
                            })),
                    ),
            )
            .when_some(error, |this, e| {
                this.child(div().p_2().child(inline_message(MessageKind::Error, e, cx)))
            })
            .child(
                div()
                    .flex_1()
                    .min_h_0()
                    .child(Editor::new(&self.editor).h_full().bordered(false)),
            )
            .child(self.render_compile_bar(cx))
            .child(self.render_run_panel(cx))
            .into_any_element()
    }
}

impl Render for ScriptsPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync(window, cx);
        let meta = PageId::Scripts.meta();
        let open = self.state.read(cx).project_open();
        v_flex()
            .size_full()
            .child(page_header(meta.icon, meta.title, meta.summary, cx))
            .child(if open {
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .items_start()
                    .child(self.render_list(cx))
                    .child(
                        div()
                            .flex_1()
                            .h_full()
                            .min_w_0()
                            .child(self.render_editor(cx)),
                    )
                    .into_any_element()
            } else {
                empty_state(
                    IconName::FileCode,
                    "No project open",
                    "Scripts are stored with the project. Open or create one to write scripts.",
                    cx,
                )
                .into_any_element()
            })
    }
}
