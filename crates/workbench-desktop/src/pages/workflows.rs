//! Workflows: a visual node editor over `automation::workflow`.
//!
//! Left: the project's workflows and the node palette. Center: the canvas
//! (pan with drag or scroll, zoom with ⌘/Ctrl+scroll or the buttons, drag
//! nodes by their header, drag from an output port to an input port to
//! connect). Right: the inspector for the selected node or the workflow.
//! Bottom: manual runs on a text input and the target exchange, with each
//! node's result shown on the node; passive workflows list their activity.

mod canvas;

use gpui_kit::assets::IconName;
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
use workbench_core::automation::workflow::{
    Codec, NodeId, NodeKind, NodeResult, PortType, WorkflowKind,
};

use super::PageId;
use crate::state::AppState;
use crate::state::automation::workflows::{
    PORT_TYPES, codec_label, node_title, palette, port_label, value_preview,
};
use crate::widgets::{MessageKind, empty_state, field_label, inline_message, page_header};
use canvas::{CanvasState, port_color};

pub fn build(_: PageId, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| WorkflowsPage::new(window, cx)).into()
}

pub struct WorkflowsPage {
    state: Entity<AppState>,
    pub(crate) canvas: CanvasState,
    name: Entity<InputState>,
    /// Pattern, origin or variable name of the selected node.
    field: Entity<InputState>,
    group: Entity<InputState>,
    script: Entity<EditorState>,
    pub(crate) run_input: Entity<InputState>,
    seen_revision: u64,
    /// Node whose configuration was last pushed into the inspector inputs.
    seen_node: Option<NodeId>,
    /// Fit the graph once the canvas has been laid out.
    pending_fit: bool,
    _subscriptions: Vec<Subscription>,
}

impl WorkflowsPage {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        let name = cx.new(|cx| InputState::new(window, cx).placeholder("Workflow name"));
        let field = cx.new(|cx| InputState::new(window, cx));
        let group = cx.new(|cx| InputState::new(window, cx).placeholder("1"));
        let script = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("javascript")
                .line_number(false)
                .soft_wrap(true)
        });
        let run_input = cx.new(|cx| {
            InputState::new(window, cx).placeholder("Text input (e.g. dG9rZW49YWJjMTIz)")
        });
        let subscriptions = vec![
            cx.observe(&state, |_, _, cx| cx.notify()),
            cx.subscribe(&name, |this, input, event: &InputEvent, cx| {
                if let InputEvent::Change = event {
                    let value = input.read(cx).value().to_string();
                    this.state.update(cx, |s, cx| {
                        s.edit_workflow(true, cx, |w| w.workflow.name = value)
                    });
                }
            }),
            cx.subscribe(&field, |this, input, event: &InputEvent, cx| {
                if let InputEvent::Change = event {
                    let value = input.read(cx).value().to_string();
                    this.edit_selected_kind(cx, |kind| match kind {
                        NodeKind::RegexExtract { pattern, .. } => *pattern = value,
                        NodeKind::SendRequest { origin } => *origin = value,
                        NodeKind::SetVariable { name, .. } => *name = value,
                        _ => {}
                    });
                }
            }),
            cx.subscribe(&group, |this, input, event: &InputEvent, cx| {
                if let InputEvent::Change = event
                    && let Ok(n) = input.read(cx).value().trim().parse::<usize>()
                {
                    this.edit_selected_kind(cx, |kind| {
                        if let NodeKind::RegexExtract { group, .. } = kind {
                            *group = n;
                        }
                    });
                }
            }),
            cx.subscribe(&script, |this, input, event: &InputEvent, cx| {
                if let InputEvent::Change = event {
                    let value = input.read(cx).value().to_string();
                    this.edit_selected_kind(cx, |kind| {
                        if let NodeKind::Script { source, .. } = kind {
                            *source = value;
                        }
                    });
                }
            }),
            cx.subscribe_in(&run_input, window, |this, _, event: &InputEvent, _, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.run(cx);
                }
            }),
        ];
        Self {
            state,
            canvas: CanvasState::default(),
            name,
            field,
            group,
            script,
            run_input,
            seen_revision: u64::MAX,
            seen_node: None,
            pending_fit: false,
            _subscriptions: subscriptions,
        }
    }

    fn selected_node_kind(&self, cx: &App) -> Option<NodeKind> {
        let id = self.canvas.selected?;
        self.state
            .read(cx)
            .automation
            .workflows
            .selected_entry()?
            .stored
            .workflow
            .nodes
            .iter()
            .find(|n| n.id == id)
            .map(|n| n.kind.clone())
    }

    fn edit_selected_kind(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&mut NodeKind)) {
        let (Some(id), Some(mut kind)) = (self.canvas.selected, self.selected_node_kind(cx)) else {
            return;
        };
        let before = kind.clone();
        f(&mut kind);
        if kind != before {
            self.state
                .update(cx, |s, cx| s.set_workflow_node_kind(id, kind, true, cx));
        }
    }

    fn set_selected_kind(&mut self, kind: NodeKind, cx: &mut Context<Self>) {
        if let Some(id) = self.canvas.selected {
            self.state
                .update(cx, |s, cx| s.set_workflow_node_kind(id, kind, false, cx));
        }
    }

    fn run(&mut self, cx: &mut Context<Self>) {
        let text = self.run_input.read(cx).value().to_string();
        let target = self.state.read(cx).run_target(PageId::Workflows, None);
        self.state
            .update(cx, |s, cx| s.run_selected_workflow(text, target, cx));
    }

    /// Pushes state into inputs after the selection changed.
    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let (revision, name, nodes) = {
            let wf = &self.state.read(cx).automation.workflows;
            (
                wf.revision,
                wf.selected_entry().map(|e| e.stored.workflow.name.clone()),
                wf.selected_entry()
                    .map(|e| {
                        e.stored
                            .workflow
                            .nodes
                            .iter()
                            .map(|n| n.id)
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default(),
            )
        };
        if revision != self.seen_revision {
            self.seen_revision = revision;
            let name = name.unwrap_or_default();
            self.name
                .update(cx, |input, cx| input.set_value(name, window, cx));
            self.canvas.selected = None;
            self.canvas.drag = None;
            self.seen_node = None;
            let graph = self
                .state
                .read(cx)
                .automation
                .workflows
                .selected_entry()
                .map(|e| e.stored.workflow.clone());
            if graph.is_some() {
                self.pending_fit = true;
            }
        }
        if self.pending_fit {
            let graph = self
                .state
                .read(cx)
                .automation
                .workflows
                .selected_entry()
                .map(|e| e.stored.workflow.clone());
            match graph {
                Some(graph) if self.canvas.bounds.get().size.width.as_f32() > 10. => {
                    self.canvas.fit(&graph);
                    self.pending_fit = false;
                }
                Some(_) => window.request_animation_frame(),
                None => self.pending_fit = false,
            }
        }
        if let Some(id) = self.canvas.selected
            && !nodes.contains(&id)
        {
            self.canvas.selected = None;
        }
        if self.canvas.selected != self.seen_node {
            self.seen_node = self.canvas.selected;
            let kind = self.selected_node_kind(cx);
            let (field, placeholder, group, source) = match &kind {
                Some(NodeKind::RegexExtract { pattern, group }) => (
                    pattern.clone(),
                    "token=([a-z0-9]+)",
                    group.to_string(),
                    String::new(),
                ),
                Some(NodeKind::SendRequest { origin }) => (
                    origin.clone(),
                    "https://api.example.com",
                    String::new(),
                    String::new(),
                ),
                Some(NodeKind::SetVariable { name, .. }) => {
                    (name.clone(), "variable", String::new(), String::new())
                }
                Some(NodeKind::Script { source, .. }) => {
                    (String::new(), "", String::new(), source.clone())
                }
                _ => (String::new(), "", String::new(), String::new()),
            };
            self.field.update(cx, |input, cx| {
                input.set_placeholder(placeholder, window, cx);
                input.set_value(field, window, cx);
            });
            self.group
                .update(cx, |input, cx| input.set_value(group, window, cx));
            self.script
                .update(cx, |input, cx| input.set_value(source, window, cx));
        }
    }

    // --- left column -----------------------------------------------------------

    fn render_sidebar(&self, cx: &mut Context<Self>) -> Div {
        let state = self.state.read(cx);
        let wf = &state.automation.workflows;
        let entries: Vec<_> = wf
            .entries
            .iter()
            .map(|e| {
                (
                    e.stored.workflow.name.clone(),
                    e.stored.workflow.kind,
                    e.stored.passive_enabled,
                    e.errors.len(),
                )
            })
            .collect();
        let selected = wf.selected;
        let has_graph = wf.selected_entry().is_some();
        let theme = cx.theme();
        let mut list = v_flex().gap_0p5();
        for (i, (name, kind, passive_on, errors)) in entries.into_iter().enumerate() {
            let muted = theme.muted_foreground;
            let status = match (kind, passive_on, errors) {
                (_, _, n) if n > 0 => format!("{n} problem{}", if n == 1 { "" } else { "s" }),
                (WorkflowKind::Passive, true, _) => "Passive · running".into(),
                (WorkflowKind::Passive, false, _) => "Passive · off".into(),
                (WorkflowKind::Manual, _, _) => "Manual".into(),
            };
            let status_color = if errors > 0 { theme.danger } else { muted };
            list = list.child(
                ListItem::new(("workflow-row", i))
                    .selected(selected == Some(i))
                    .child(
                        h_flex()
                            .gap_2()
                            .child(Icon::new(IconName::Workflow).small().text_color(muted))
                            .child(
                                v_flex()
                                    .flex_1()
                                    .min_w_0()
                                    .child(div().text_sm().truncate().child(name))
                                    .child(div().text_xs().text_color(status_color).child(status)),
                            ),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.state.update(cx, |s, cx| s.select_workflow(i, cx));
                    })),
            );
        }
        let mut palette_col = v_flex().gap_1();
        let mut last_group = "";
        for (index, (group, kind)) in palette().into_iter().enumerate() {
            if group != last_group {
                last_group = group;
                palette_col = palette_col.child(
                    div()
                        .pt_2()
                        .text_xs()
                        .font_medium()
                        .text_color(theme.muted_foreground)
                        .child(group),
                );
            }
            let color = palette_color(&kind);
            let dark = theme.is_dark();
            let dot = if dark {
                color.scale(400)
            } else {
                color.scale(600)
            };
            let hover = theme.list_hover;
            let fg = if has_graph {
                theme.foreground
            } else {
                theme.muted_foreground
            };
            palette_col = palette_col.child(
                h_flex()
                    .id(("palette", index))
                    .gap_2()
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .text_xs()
                    .text_color(fg)
                    .when(has_graph, |this| {
                        this.cursor_pointer().hover(|s| s.bg(hover))
                    })
                    .child(div().size(px(7.)).rounded_full().bg(dot))
                    .child(node_title(&kind))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if this
                            .state
                            .read(cx)
                            .automation
                            .workflows
                            .selected_entry()
                            .is_none()
                        {
                            return;
                        }
                        let at = this.canvas.visible_center();
                        let kind = kind.clone();
                        let id = this
                            .state
                            .update(cx, |s, cx| s.add_workflow_node(kind, at, cx));
                        this.canvas.selected = id;
                        cx.notify();
                    })),
            );
        }
        v_flex()
            .w(px(230.))
            .h_full()
            .flex_shrink_0()
            .border_r_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .child(
                h_flex()
                    .gap_1()
                    .p_2()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        Button::new("wf-new-manual")
                            .outline()
                            .xsmall()
                            .flex_1()
                            .icon(Icon::new(IconName::Plus))
                            .label("Manual")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state
                                    .update(cx, |s, cx| s.add_workflow(WorkflowKind::Manual, cx));
                            })),
                    )
                    .child(
                        Button::new("wf-new-passive")
                            .outline()
                            .xsmall()
                            .flex_1()
                            .icon(Icon::new(IconName::Plus))
                            .label("Passive")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state
                                    .update(cx, |s, cx| s.add_workflow(WorkflowKind::Passive, cx));
                            })),
                    ),
            )
            .child(
                div()
                    .id("wf-list")
                    .max_h(px(220.))
                    .overflow_y_scroll()
                    .p_2()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(list),
            )
            .child(
                div()
                    .px_3()
                    .pt_2()
                    .text_xs()
                    .font_semibold()
                    .text_color(theme.foreground)
                    .child("Add node"),
            )
            .child(
                div()
                    .id("wf-palette")
                    .flex_1()
                    .overflow_y_scroll()
                    .px_2()
                    .pb_2()
                    .child(palette_col),
            )
    }

    // --- inspector ---------------------------------------------------------------

    fn type_picker(
        &self,
        id: &'static str,
        current: PortType,
        allowed: &[PortType],
        apply: impl Fn(&mut NodeKind, PortType) + 'static,
        cx: &mut Context<Self>,
    ) -> Div {
        let make = std::rc::Rc::new(apply);
        h_flex()
            .flex_wrap()
            .gap_1()
            .children(allowed.iter().map(|ty| {
                let ty = *ty;
                let make = make.clone();
                Button::new(SharedString::from(format!("{id}-{}", port_label(ty))))
                    .xsmall()
                    .when(ty == current, |b| b.primary())
                    .when(ty != current, |b| b.outline())
                    .label(port_label(ty))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if let Some(mut kind) = this.selected_node_kind(cx) {
                            make(&mut kind, ty);
                            this.set_selected_kind(kind, cx);
                        }
                    }))
            }))
    }

    fn render_node_inspector(&self, id: NodeId, kind: NodeKind, cx: &mut Context<Self>) -> Div {
        let state = self.state.read(cx);
        let entry = state.automation.workflows.selected_entry();
        let errors: Vec<String> = entry
            .map(|e| e.node_errors(id).into_iter().map(String::from).collect())
            .unwrap_or_default();
        let connections: Vec<(usize, String)> = entry
            .map(|e| {
                let g = &e.stored.workflow;
                g.edges
                    .iter()
                    .enumerate()
                    .filter(|(_, edge)| edge.from == id || edge.to == id)
                    .map(|(i, edge)| {
                        let title = |n: NodeId| {
                            g.nodes
                                .iter()
                                .find(|x| x.id == n)
                                .map(|x| node_title(&x.kind))
                                .unwrap_or_default()
                        };
                        let text = if edge.from == id {
                            format!(
                                "{} → {} #{}.{}",
                                edge.output,
                                title(edge.to),
                                edge.to,
                                edge.input
                            )
                        } else {
                            format!(
                                "{} #{}.{} → {}",
                                title(edge.from),
                                edge.from,
                                edge.output,
                                edge.input
                            )
                        };
                        (i, text)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let mut body = v_flex().gap_3();
        match kind.clone() {
            NodeKind::Input(ty) => {
                let passive =
                    entry.is_some_and(|e| e.stored.workflow.kind == WorkflowKind::Passive);
                let allowed: &[PortType] = if passive {
                    &[PortType::Request, PortType::Response]
                } else {
                    &[
                        PortType::Text,
                        PortType::Bytes,
                        PortType::Number,
                        PortType::Request,
                        PortType::Response,
                    ]
                };
                body = body
                    .child(field_label("Value type", cx))
                    .child(self.type_picker(
                        "input-ty",
                        ty,
                        allowed,
                        |k, t| *k = NodeKind::Input(t),
                        cx,
                    ));
            }
            NodeKind::Output(ty) => {
                body = body
                    .child(field_label("Value type", cx))
                    .child(self.type_picker(
                        "output-ty",
                        ty,
                        &PORT_TYPES,
                        |k, t| *k = NodeKind::Output(t),
                        cx,
                    ));
            }
            NodeKind::Condition(ty) => {
                body = body
                    .child(field_label("Routed value type", cx))
                    .child(self.type_picker(
                        "cond-ty",
                        ty,
                        &PORT_TYPES,
                        |k, t| *k = NodeKind::Condition(t),
                        cx,
                    ))
                    .child(inline_message(
                        MessageKind::Info,
                        "Routes `in` to `true` or `false` by the Bool on `test`.",
                        cx,
                    ));
            }
            NodeKind::Encode(codec) | NodeKind::Decode(codec) => {
                let encode = matches!(kind, NodeKind::Encode(_));
                let codecs = [Codec::Base64, Codec::Url, Codec::Hex, Codec::Json];
                let selected = codecs.iter().position(|c| *c == codec).unwrap_or(0);
                body = body
                    .child(field_label("Codec", cx))
                    .child(
                        TabBar::new("codec")
                            .segmented()
                            .small()
                            .selected_index(selected)
                            .children(codecs.iter().map(|c| Tab::new().label(codec_label(*c))))
                            .on_click(cx.listener(move |this, ix: &usize, _, cx| {
                                let c = codecs[*ix];
                                let kind = if encode {
                                    NodeKind::Encode(c)
                                } else {
                                    NodeKind::Decode(c)
                                };
                                this.set_selected_kind(kind, cx);
                            })),
                    )
                    .child(
                        TabBar::new("codec-dir")
                            .segmented()
                            .small()
                            .selected_index(if encode { 0 } else { 1 })
                            .child(Tab::new().label("Encode"))
                            .child(Tab::new().label("Decode"))
                            .on_click(cx.listener(move |this, ix: &usize, _, cx| {
                                let kind = if *ix == 0 {
                                    NodeKind::Encode(codec)
                                } else {
                                    NodeKind::Decode(codec)
                                };
                                this.set_selected_kind(kind, cx);
                            })),
                    );
            }
            NodeKind::RegexExtract { .. } => {
                body = body
                    .child(field_label("Pattern", cx))
                    .child(Input::new(&self.field).small())
                    .child(field_label("Capture group", cx))
                    .child(div().w(px(80.)).child(Input::new(&self.group).small()));
            }
            NodeKind::Script { input, output, .. } => {
                body = body
                    .child(field_label("Input type", cx))
                    .child(self.type_picker(
                        "script-in",
                        input,
                        &PORT_TYPES,
                        |k, t| {
                            if let NodeKind::Script { input, .. } = k {
                                *input = t;
                            }
                        },
                        cx,
                    ))
                    .child(field_label("Output type", cx))
                    .child(self.type_picker(
                        "script-out",
                        output,
                        &PORT_TYPES,
                        |k, t| {
                            if let NodeKind::Script { output, .. } = k {
                                *output = t;
                            }
                        },
                        cx,
                    ))
                    .child(field_label("Source (Rhai; binds `input`)", cx))
                    .child(div().h(px(140.)).child(Editor::new(&self.script).h_full()));
            }
            NodeKind::SendRequest { .. } => {
                body = body
                    .child(field_label("Origin", cx))
                    .child(Input::new(&self.field).small())
                    .child(inline_message(
                        MessageKind::Info,
                        "The request goes to this origin only, never to its Host header.",
                        cx,
                    ));
            }
            NodeKind::SetVariable { ty, .. } => {
                body = body
                    .child(field_label("Name", cx))
                    .child(Input::new(&self.field).small())
                    .child(field_label("Value type", cx))
                    .child(self.type_picker(
                        "var-ty",
                        ty,
                        &PORT_TYPES,
                        |k, t| {
                            if let NodeKind::SetVariable { ty, .. } = k {
                                *ty = t;
                            }
                        },
                        cx,
                    ));
            }
            NodeKind::Notify => {
                body = body.child(inline_message(
                    MessageKind::Info,
                    "Shows its Text input as a notification.",
                    cx,
                ));
            }
        }
        let theme = cx.theme();
        v_flex()
            .gap_3()
            .child(
                h_flex()
                    .gap_2()
                    .child(
                        div()
                            .flex_1()
                            .text_sm()
                            .font_semibold()
                            .child(format!("{} · #{id}", node_title(&kind))),
                    )
                    .child(
                        Button::new("wf-node-delete")
                            .ghost()
                            .xsmall()
                            .icon(Icon::new(IconName::Trash))
                            .tooltip("Delete node")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.canvas.selected = None;
                                this.state
                                    .update(cx, |s, cx| s.remove_workflow_node(id, cx));
                            })),
                    ),
            )
            .children(
                errors
                    .into_iter()
                    .map(|e| inline_message(MessageKind::Error, e, cx)),
            )
            .child(body)
            .child(field_label("Connections", cx))
            .when(connections.is_empty(), |this| {
                this.child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child("Drag from an output port to an input port to connect."),
                )
            })
            .children(connections.into_iter().map(|(i, text)| {
                h_flex()
                    .gap_1()
                    .text_xs()
                    .child(div().flex_1().truncate().child(text))
                    .child(
                        Button::new(("edge-remove", i))
                            .ghost()
                            .xsmall()
                            .icon(Icon::new(IconName::X))
                            .tooltip("Disconnect")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.remove_workflow_edge(i, cx));
                            })),
                    )
            }))
    }

    fn render_workflow_inspector(&self, cx: &mut Context<Self>) -> Div {
        let state = self.state.read(cx);
        let wf = &state.automation.workflows;
        let Some(entry) = wf.selected_entry() else {
            return v_flex();
        };
        let index = wf.selected.unwrap_or(0);
        let kind = entry.stored.workflow.kind;
        let passive_on = entry.stored.passive_enabled;
        let errors = entry.errors.clone();
        let nodes = entry.stored.workflow.nodes.len();
        let edges = entry.stored.workflow.edges.len();
        let theme = cx.theme();
        v_flex()
            .gap_3()
            .child(div().text_sm().font_semibold().child("Workflow"))
            .child(field_label("Name", cx))
            .child(Input::new(&self.name).small())
            .child(field_label("Trigger", cx))
            .child(
                TabBar::new("wf-kind")
                    .segmented()
                    .small()
                    .selected_index(if kind == WorkflowKind::Manual { 0 } else { 1 })
                    .child(Tab::new().label("Manual"))
                    .child(Tab::new().label("Passive"))
                    .on_click(cx.listener(|this, ix: &usize, _, cx| {
                        let kind = if *ix == 0 {
                            WorkflowKind::Manual
                        } else {
                            WorkflowKind::Passive
                        };
                        this.state.update(cx, |s, cx| {
                            s.edit_workflow(false, cx, |w| w.workflow.kind = kind)
                        });
                    })),
            )
            .when(kind == WorkflowKind::Passive, |this| {
                this.child(
                    Switch::new("wf-passive")
                        .checked(passive_on)
                        .label("Run on new proxy exchanges")
                        .on_click(cx.listener(|this, checked: &bool, _, cx| {
                            let on = *checked;
                            this.state.update(cx, |s, cx| {
                                s.edit_workflow(false, cx, |w| w.passive_enabled = on)
                            });
                        })),
                )
            })
            .child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!("{nodes} nodes · {edges} connections")),
            )
            .child(if errors.is_empty() {
                inline_message(MessageKind::Success, "The graph is valid.", cx)
            } else {
                inline_message(
                    MessageKind::Error,
                    format!(
                        "{} problem{}: {}",
                        errors.len(),
                        if errors.len() == 1 { "" } else { "s" },
                        errors
                            .iter()
                            .map(|e| match e.node {
                                Some(n) => format!("#{n} {}", e.message),
                                None => e.message.clone(),
                            })
                            .collect::<Vec<_>>()
                            .join("; ")
                    ),
                    cx,
                )
            })
            .child(
                div().text_xs().text_color(theme.muted_foreground).child(
                    "Select a node to edit it. Drag empty space to pan; ⌘/Ctrl+scroll zooms.",
                ),
            )
            .child(
                Button::new("wf-delete")
                    .danger()
                    .small()
                    .icon(Icon::new(IconName::Trash))
                    .label("Delete workflow")
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.state.update(cx, |s, cx| s.delete_workflow(index, cx));
                    })),
            )
    }

    fn render_inspector(&self, cx: &mut Context<Self>) -> Div {
        let content = match (self.canvas.selected, self.selected_node_kind(cx)) {
            (Some(id), Some(kind)) => self.render_node_inspector(id, kind, cx),
            _ => self.render_workflow_inspector(cx),
        };
        let theme = cx.theme();
        v_flex()
            .w(px(300.))
            .h_full()
            .flex_shrink_0()
            .border_l_1()
            .border_color(theme.border)
            .child(
                div()
                    .id("wf-inspector")
                    .flex_1()
                    .overflow_y_scroll()
                    .p_3()
                    .child(content),
            )
    }

    // --- run panel ---------------------------------------------------------------

    fn render_run_panel(&self, cx: &mut Context<Self>) -> Div {
        let state = self.state.read(cx);
        let wf = &state.automation.workflows;
        let Some(entry) = wf.selected_entry() else {
            return v_flex();
        };
        let kind = entry.stored.workflow.kind;
        let running = wf.running;
        let valid = entry.errors.is_empty();
        let target = state.run_target(PageId::Workflows, None);
        let run = wf
            .run
            .as_ref()
            .filter(|r| r.workflow_id == entry.id)
            .cloned();
        let log: Vec<String> = wf.passive_log.iter().take(8).cloned().collect();
        let nodes: Vec<(NodeId, String)> = entry
            .stored
            .workflow
            .nodes
            .iter()
            .map(|n| (n.id, node_title(&n.kind)))
            .collect();
        let theme = cx.theme();
        let mut panel = v_flex()
            .h(px(190.))
            .flex_shrink_0()
            .border_t_1()
            .border_color(theme.border);
        if kind == WorkflowKind::Passive {
            panel = panel
                .child(
                    h_flex()
                        .gap_2()
                        .px_3()
                        .py_2()
                        .border_b_1()
                        .border_color(theme.border)
                        .child(div().text_sm().font_semibold().child("Passive activity"))
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("Runs on each finished proxy exchange while switched on."),
                        ),
                )
                .child(
                    v_flex()
                        .id("wf-passive-log")
                        .flex_1()
                        .overflow_y_scroll()
                        .p_3()
                        .gap_1()
                        .when(log.is_empty(), |this| {
                            this.child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child("No passive runs yet."),
                            )
                        })
                        .children(log.into_iter().map(|line| {
                            div()
                                .text_xs()
                                .font_family(theme.mono_font_family.clone())
                                .child(line)
                        })),
                );
            return panel;
        }
        panel = panel.child(
            h_flex()
                .gap_2()
                .px_3()
                .py_2()
                .border_b_1()
                .border_color(theme.border)
                .child(div().text_sm().font_semibold().child("Run"))
                .child(div().w(px(320.)).child(Input::new(&self.run_input).small()))
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .child(format!("Request/response inputs: {}", target.label)),
                )
                .child(
                    Button::new("wf-run")
                        .primary()
                        .small()
                        .icon(Icon::new(IconName::Play))
                        .label("Run workflow")
                        .loading(running)
                        .disabled(running || !valid)
                        .on_click(cx.listener(|this, _, _, cx| this.run(cx))),
                ),
        );
        let body = match run {
            None => v_flex().p_3().child(
                div()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(if valid {
                        "Each input node takes the value of its type: the text above, or the request and response of the exchange sent here (Send to Workflows) or selected in HTTP history."
                    } else {
                        "Fix the problems marked on the nodes to run the workflow."
                    }),
            ),
            Some(run) => match run.result {
                Err(errors) => v_flex().p_3().child(inline_message(
                    MessageKind::Error,
                    errors
                        .iter()
                        .map(|e| e.message.clone())
                        .collect::<Vec<_>>()
                        .join("; "),
                    cx,
                )),
                Ok(result) => {
                    let mut grid = v_flex().gap_1();
                    for (id, title) in &nodes {
                        let Some(r) = result.results.get(id) else {
                            continue;
                        };
                        let (color, text) = match r {
                            NodeResult::Value { port, value } => {
                                (theme.success, format!("{port} = {}", value_preview(value, 120)))
                            }
                            NodeResult::Skipped => (theme.muted_foreground, "skipped".into()),
                            NodeResult::Failed(e) => (theme.danger, format!("failed: {e}")),
                            NodeResult::Cancelled => (theme.warning, "cancelled".into()),
                        };
                        grid = grid.child(
                            h_flex()
                                .gap_2()
                                .text_xs()
                                .child(div().w(px(170.)).truncate().child(format!("#{id} {title}")))
                                .child(
                                    div()
                                        .flex_1()
                                        .truncate()
                                        .font_family(theme.mono_font_family.clone())
                                        .text_color(color)
                                        .child(text),
                                ),
                        );
                    }
                    for (name, value) in &result.variables {
                        grid = grid.child(
                            div()
                                .text_xs()
                                .font_family(theme.mono_font_family.clone())
                                .child(format!("${name} = {}", value_preview(value, 120))),
                        );
                    }
                    for n in &result.notifications {
                        grid = grid.child(
                            h_flex()
                                .gap_1()
                                .text_xs()
                                .child(Icon::new(IconName::Info).xsmall())
                                .child(n.clone()),
                        );
                    }
                    v_flex()
                        .p_3()
                        .gap_1()
                        .child(
                            div()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child(format!("Ran on {}", run.input)),
                        )
                        .child(grid)
                }
            },
        };
        let body = div()
            .id("wf-results")
            .flex_1()
            .min_h_0()
            .overflow_y_scroll()
            .child(body);
        panel.child(body)
    }

    fn render_toolbar(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let zoom = self.canvas.zoom;
        h_flex()
            .absolute()
            .top_3()
            .right_3()
            .gap_1()
            .p_1()
            .rounded_md()
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .shadow_sm()
            .child(
                Button::new("zoom-out")
                    .ghost()
                    .xsmall()
                    .icon(Icon::new(IconName::ZoomOut))
                    .tooltip("Zoom out")
                    .on_click(cx.listener(|this, _, _, cx| {
                        let c = this.canvas.bounds.get().size;
                        this.canvas
                            .zoom_at(0.85, point(c.width.as_f32() / 2., c.height.as_f32() / 2.));
                        cx.notify();
                    })),
            )
            .child(
                div()
                    .w(px(42.))
                    .text_center()
                    .text_xs()
                    .text_color(theme.muted_foreground)
                    .child(format!("{:.0}%", zoom * 100.)),
            )
            .child(
                Button::new("zoom-in")
                    .ghost()
                    .xsmall()
                    .icon(Icon::new(IconName::ZoomIn))
                    .tooltip("Zoom in")
                    .on_click(cx.listener(|this, _, _, cx| {
                        let c = this.canvas.bounds.get().size;
                        this.canvas
                            .zoom_at(1.18, point(c.width.as_f32() / 2., c.height.as_f32() / 2.));
                        cx.notify();
                    })),
            )
            .child(
                Button::new("zoom-fit")
                    .ghost()
                    .xsmall()
                    .icon(Icon::new(IconName::LocateFixed))
                    .tooltip("Fit to view")
                    .on_click(cx.listener(|this, _, _, cx| {
                        let graph = this
                            .state
                            .read(cx)
                            .automation
                            .workflows
                            .selected_entry()
                            .map(|e| e.stored.workflow.clone());
                        if let Some(graph) = graph {
                            this.canvas.fit(&graph);
                        }
                        cx.notify();
                    })),
            )
    }
}

fn palette_color(kind: &NodeKind) -> ColorName {
    match kind {
        NodeKind::Input(ty) | NodeKind::Output(ty) => port_color(*ty),
        NodeKind::Condition(_) => ColorName::Amber,
        NodeKind::SendRequest { .. } => ColorName::Rose,
        NodeKind::Script { .. } => ColorName::Orange,
        NodeKind::Notify | NodeKind::SetVariable { .. } => ColorName::Violet,
        _ => ColorName::Sky,
    }
}

impl Render for WorkflowsPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync(window, cx);
        let meta = PageId::Workflows.meta();
        let state = self.state.read(cx);
        let open = state.project_open();
        let graph = state
            .automation
            .workflows
            .selected_entry()
            .map(|e| e.stored.workflow.clone());
        let error = state.automation.workflows.error.clone();
        let center = match graph {
            Some(graph) => {
                let passive_tag = (graph.kind == WorkflowKind::Passive).then(|| {
                    Tag::color(ColorName::Violet).small().child("Passive")
                });
                v_flex()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(
                        div()
                            .relative()
                            .flex_1()
                            .min_h_0()
                            .child(self.render_canvas(&graph, cx))
                            .child(self.render_toolbar(cx))
                            .when_some(passive_tag, |this, tag| {
                                this.child(div().absolute().top_3().left_3().child(tag))
                            }),
                    )
                    .child(self.render_run_panel(cx))
                    .into_any_element()
            }
            None => div()
                .flex_1()
                .h_full()
                .child(empty_state(
                    IconName::Workflow,
                    "No workflow selected",
                    "Create a manual workflow to transform values on demand, or a passive one that runs on every new proxy exchange.",
                    cx,
                ))
                .into_any_element(),
        };
        v_flex()
            .size_full()
            .child(page_header(meta.icon, meta.title, meta.summary, cx))
            .when_some(error, |this, e| {
                this.child(div().p_2().child(inline_message(MessageKind::Error, e, cx)))
            })
            .child(if open {
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(self.render_sidebar(cx))
                    .child(center)
                    .child(self.render_inspector(cx))
                    .into_any_element()
            } else {
                empty_state(
                    IconName::Workflow,
                    "No project open",
                    "Workflows are stored with the project. Open or create one to build workflows.",
                    cx,
                )
                .into_any_element()
            })
    }
}
