//! The node editor canvas: pan and zoom, draggable nodes, typed ports and
//! bezier edges between them.
//!
//! Node positions are stored in graph units; the canvas maps them to the
//! screen with `origin + pan + position × zoom`. Dragging a node previews
//! the move locally and stores it on release; dragging from an output port
//! to an input port connects them.

use std::cell::Cell;
use std::rc::Rc;

use gpui_kit::component::{ActiveTheme, ColorName, StyledExt, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use workbench_core::automation::workflow::{
    Node, NodeId, NodeKind, NodeResult, PortType, Position, Workflow,
};

use super::WorkflowsPage;
use crate::state::automation::workflows::{node_detail, node_title, value_preview};

pub(crate) const NODE_W: f32 = 190.;
const HEADER_H: f32 = 30.;
const DETAIL_H: f32 = 20.;
const PORT_H: f32 = 22.;
const PAD: f32 = 8.;
const RESULT_H: f32 = 24.;
pub(crate) const MIN_ZOOM: f32 = 0.5;
pub(crate) const MAX_ZOOM: f32 = 1.6;

pub(crate) fn port_color(ty: PortType) -> ColorName {
    match ty {
        PortType::Text => ColorName::Sky,
        PortType::Bytes => ColorName::Gray,
        PortType::Request => ColorName::Emerald,
        PortType::Response => ColorName::Violet,
        PortType::Bool => ColorName::Amber,
        PortType::Number => ColorName::Pink,
        PortType::List => ColorName::Teal,
    }
}

/// Pointer interaction in progress.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Drag {
    Pan {
        start: Point<Pixels>,
        pan: Point<f32>,
    },
    Node {
        id: NodeId,
        start: Point<Pixels>,
        from: Position,
        current: Position,
    },
    Connect {
        from: NodeId,
        port: &'static str,
        ty: PortType,
        cursor: Point<Pixels>,
    },
}

/// View state of the canvas.
pub(crate) struct CanvasState {
    pub(crate) pan: Point<f32>,
    pub(crate) zoom: f32,
    pub(crate) drag: Option<Drag>,
    pub(crate) selected: Option<NodeId>,
    /// Window bounds of the canvas from the last paint.
    pub(crate) bounds: Rc<Cell<Bounds<Pixels>>>,
}

impl Default for CanvasState {
    fn default() -> Self {
        Self {
            pan: point(24., 24.),
            zoom: 1.0,
            drag: None,
            selected: None,
            bounds: Rc::new(Cell::new(Bounds::default())),
        }
    }
}

fn has_detail(kind: &NodeKind) -> bool {
    node_detail(kind).is_some()
}

fn rows(kind: &NodeKind) -> usize {
    kind.inputs().len().max(kind.outputs().len()).max(1)
}

/// Height of a node in graph units (with the result strip when shown).
pub(crate) fn node_height(kind: &NodeKind, result: bool) -> f32 {
    HEADER_H
        + if has_detail(kind) { DETAIL_H } else { 0. }
        + rows(kind) as f32 * PORT_H
        + PAD
        + if result { RESULT_H } else { 0. }
}

/// Graph-unit offset of port `index` from the node's top-left corner.
fn port_offset(kind: &NodeKind, index: usize, output: bool) -> (f32, f32) {
    let y = HEADER_H
        + if has_detail(kind) { DETAIL_H } else { 0. }
        + index as f32 * PORT_H
        + PORT_H / 2.;
    (if output { NODE_W } else { 0. }, y)
}

impl CanvasState {
    /// Screen point (relative to the canvas) of a graph position.
    pub(crate) fn to_screen(&self, p: Position) -> Point<f32> {
        point(self.pan.x + p.x * self.zoom, self.pan.y + p.y * self.zoom)
    }

    /// Graph position at the center of the visible canvas.
    pub(crate) fn visible_center(&self) -> Position {
        let size = self.bounds.get().size;
        Position {
            x: ((size.width.as_f32() / 2.) - self.pan.x) / self.zoom - NODE_W / 2.,
            y: ((size.height.as_f32() / 2.) - self.pan.y) / self.zoom - 40.,
        }
    }

    /// Effective position of a node (with a drag preview applied).
    pub(crate) fn node_position(&self, node: &Node) -> Position {
        match self.drag {
            Some(Drag::Node { id, current, .. }) if id == node.id => current,
            _ => node.position,
        }
    }

    /// Zooms by `factor` keeping the graph point under `anchor` (canvas
    /// coordinates) fixed.
    pub(crate) fn zoom_at(&mut self, factor: f32, anchor: Point<f32>) {
        let zoom = (self.zoom * factor).clamp(MIN_ZOOM, MAX_ZOOM);
        let gx = (anchor.x - self.pan.x) / self.zoom;
        let gy = (anchor.y - self.pan.y) / self.zoom;
        self.zoom = zoom;
        self.pan = point(anchor.x - gx * zoom, anchor.y - gy * zoom);
    }

    /// Fits every node into the visible canvas.
    pub(crate) fn fit(&mut self, graph: &Workflow) {
        let size = self.bounds.get().size;
        if graph.nodes.is_empty() || size.width.as_f32() < 10. {
            self.pan = point(24., 24.);
            self.zoom = 1.0;
            return;
        }
        let (mut x0, mut y0, mut x1, mut y1) = (f32::MAX, f32::MAX, f32::MIN, f32::MIN);
        for n in &graph.nodes {
            x0 = x0.min(n.position.x);
            y0 = y0.min(n.position.y);
            x1 = x1.max(n.position.x + NODE_W);
            y1 = y1.max(n.position.y + node_height(&n.kind, true));
        }
        let margin = 48.;
        let zx = (size.width.as_f32() - margin * 2.) / (x1 - x0).max(1.);
        let zy = (size.height.as_f32() - margin * 2.) / (y1 - y0).max(1.);
        // Stay readable: a wide graph overflows to the right (pan to see it)
        // rather than shrinking below 60%.
        self.zoom = zx.min(zy).clamp(0.6, 1.2);
        let w = (x1 - x0) * self.zoom;
        let h = (y1 - y0) * self.zoom;
        self.pan = point(
            ((size.width.as_f32() - w) / 2.).max(margin / 2.) - x0 * self.zoom,
            ((size.height.as_f32() - h) / 2.).max(margin / 2.) - y0 * self.zoom,
        );
    }
}

/// Edge geometry in canvas coordinates: (from, to, type).
fn edge_segments(graph: &Workflow, view: &CanvasState) -> Vec<(Point<f32>, Point<f32>, PortType)> {
    let mut out = Vec::new();
    for edge in &graph.edges {
        let (Some(from), Some(to)) = (
            graph.nodes.iter().find(|n| n.id == edge.from),
            graph.nodes.iter().find(|n| n.id == edge.to),
        ) else {
            continue;
        };
        let outputs = from.kind.outputs();
        let inputs = to.kind.inputs();
        let (Some(oi), Some(ii)) = (
            outputs.keys().position(|k| *k == edge.output),
            inputs.keys().position(|k| *k == edge.input),
        ) else {
            continue;
        };
        let ty = outputs[edge.output.as_str()];
        let fp = view.node_position(from);
        let tp = view.node_position(to);
        let (fx, fy) = port_offset(&from.kind, oi, true);
        let (tx, ty_) = port_offset(&to.kind, ii, false);
        out.push((
            view.to_screen(Position {
                x: fp.x + fx,
                y: fp.y + fy,
            }),
            view.to_screen(Position {
                x: tp.x + tx,
                y: tp.y + ty_,
            }),
            ty,
        ));
    }
    out
}

fn bezier(from: Point<Pixels>, to: Point<Pixels>, width: Pixels) -> Option<Path> {
    let dx = ((to.x - from.x).as_f32().abs() / 2.).max(40.);
    let mut builder = PathBuilder::stroke(width);
    builder.move_to(from);
    builder.cubic_bezier_to(
        to,
        point(from.x + px(dx), from.y),
        point(to.x - px(dx), to.y),
    );
    builder.build().ok()
}

impl WorkflowsPage {
    /// The canvas for `graph`.
    pub(super) fn render_canvas(&self, graph: &Workflow, cx: &mut Context<Self>) -> AnyElement {
        let view = &self.canvas;
        let theme = cx.theme();
        let dark = theme.is_dark();
        let shade = |c: ColorName| if dark { c.scale(400) } else { c.scale(600) };
        let edges: Vec<(Point<f32>, Point<f32>, Hsla)> = edge_segments(graph, view)
            .into_iter()
            .map(|(a, b, ty)| (a, b, shade(port_color(ty))))
            .collect();
        let pending = match view.drag {
            Some(Drag::Connect {
                from,
                port,
                ty,
                cursor,
            }) => graph.nodes.iter().find(|n| n.id == from).and_then(|node| {
                let index = node.kind.outputs().keys().position(|k| *k == port)?;
                let p = view.node_position(node);
                let (ox, oy) = port_offset(&node.kind, index, true);
                let start = view.to_screen(Position {
                    x: p.x + ox,
                    y: p.y + oy,
                });
                Some((start, cursor, shade(port_color(ty))))
            }),
            _ => None,
        };
        let bounds_cell = view.bounds.clone();
        let zoom = view.zoom;
        let grid = theme.border.opacity(0.5);
        let pan = view.pan;
        let edge_layer = canvas(
            move |bounds, _, _| {
                bounds_cell.set(bounds);
                bounds
            },
            move |bounds, _, window, _| {
                // Dot grid.
                let step = 24. * zoom;
                if step >= 8. {
                    let ox = pan.x.rem_euclid(step);
                    let oy = pan.y.rem_euclid(step);
                    let mut y = oy;
                    while y < bounds.size.height.as_f32() {
                        let mut x = ox;
                        while x < bounds.size.width.as_f32() {
                            window.paint_quad(fill(
                                Bounds::new(
                                    point(bounds.origin.x + px(x), bounds.origin.y + px(y)),
                                    size(px(1.5), px(1.5)),
                                ),
                                grid,
                            ));
                            x += step;
                        }
                        y += step;
                    }
                }
                let at =
                    |p: Point<f32>| point(bounds.origin.x + px(p.x), bounds.origin.y + px(p.y));
                for (a, b, color) in &edges {
                    if let Some(path) = bezier(at(*a), at(*b), px(2.)) {
                        window.paint_path(path, *color);
                    }
                }
                if let Some((a, cursor, color)) = pending
                    && let Some(path) = bezier(at(a), cursor, px(2.))
                {
                    window.paint_path(path, color.opacity(0.7));
                }
            },
        )
        .absolute()
        .top_0()
        .left_0()
        .size_full();

        let mut root = div()
            .id("wf-canvas")
            .relative()
            .size_full()
            .overflow_hidden()
            .bg(theme.secondary.opacity(0.6))
            .child(edge_layer)
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, e: &MouseDownEvent, _, cx| {
                    this.canvas.drag = Some(Drag::Pan {
                        start: e.position,
                        pan: this.canvas.pan,
                    });
                    this.canvas.selected = None;
                    this.seen_node = None;
                    cx.notify();
                }),
            )
            .on_mouse_move(cx.listener(|this, e: &MouseMoveEvent, _, cx| {
                this.drag_to(e.position, cx);
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, cx| this.end_drag(cx)),
            )
            .on_mouse_up_out(
                MouseButton::Left,
                cx.listener(|this, _: &MouseUpEvent, _, cx| this.end_drag(cx)),
            )
            .on_scroll(cx.listener(|this, e: &ScrollEvent, _, cx| {
                let delta = e.delta.pixel_delta(px(16.));
                if e.modifiers.platform || e.modifiers.control {
                    let origin = this.canvas.bounds.get().origin;
                    let anchor = point(
                        (e.position.x - origin.x).as_f32(),
                        (e.position.y - origin.y).as_f32(),
                    );
                    let factor = (1.0 + delta.y.as_f32() / 300.).clamp(0.8, 1.25);
                    this.canvas.zoom_at(factor, anchor);
                } else {
                    this.canvas.pan.x += delta.x.as_f32();
                    this.canvas.pan.y += delta.y.as_f32();
                }
                cx.notify();
            }));
        for node in &graph.nodes {
            root = root.child(self.render_node(node, cx));
        }
        root.into_any_element()
    }

    fn drag_to(&mut self, position: Point<Pixels>, cx: &mut Context<Self>) {
        let zoom = self.canvas.zoom;
        match self.canvas.drag.as_mut() {
            Some(Drag::Pan { start, pan }) => {
                self.canvas.pan = point(
                    pan.x + (position.x - start.x).as_f32(),
                    pan.y + (position.y - start.y).as_f32(),
                );
            }
            Some(Drag::Node {
                start,
                from,
                current,
                ..
            }) => {
                *current = Position {
                    x: (from.x + (position.x - start.x).as_f32() / zoom).round(),
                    y: (from.y + (position.y - start.y).as_f32() / zoom).round(),
                };
            }
            Some(Drag::Connect { cursor, .. }) => *cursor = position,
            None => return,
        }
        cx.notify();
    }

    fn end_drag(&mut self, cx: &mut Context<Self>) {
        let Some(drag) = self.canvas.drag.take() else {
            return;
        };
        if let Drag::Node {
            id, from, current, ..
        } = drag
            && (from.x != current.x || from.y != current.y)
        {
            self.state
                .update(cx, |s, cx| s.move_workflow_node(id, current, cx));
        }
        cx.notify();
    }

    fn render_node(&self, node: &Node, cx: &mut Context<Self>) -> AnyElement {
        let view = &self.canvas;
        let z = view.zoom;
        let pos = view.to_screen(view.node_position(node));
        let state = self.state.read(cx);
        let wf = &state.automation.workflows;
        let entry = wf.selected_entry();
        let errors: Vec<String> = entry
            .map(|e| {
                e.node_errors(node.id)
                    .into_iter()
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default();
        let result = wf
            .run
            .as_ref()
            .filter(|r| entry.is_some_and(|e| e.id == r.workflow_id))
            .and_then(|r| r.result.as_ref().ok())
            .and_then(|run| run.results.get(&node.id).cloned());
        let selected = view.selected == Some(node.id);
        let theme = cx.theme();
        let dark = theme.is_dark();
        let shade = |c: ColorName| if dark { c.scale(400) } else { c.scale(600) };
        let id = node.id;
        let kind = node.kind.clone();
        let title = node_title(&kind);
        let detail = node_detail(&kind);
        let inputs: Vec<(&'static str, PortType)> = kind.inputs().into_iter().collect();
        let outputs: Vec<(&'static str, PortType)> = kind.outputs().into_iter().collect();
        let accent = match &kind {
            NodeKind::Input(_) => ColorName::Emerald,
            NodeKind::Output(_) | NodeKind::Notify | NodeKind::SetVariable { .. } => {
                ColorName::Violet
            }
            NodeKind::Condition(_) => ColorName::Amber,
            NodeKind::SendRequest { .. } => ColorName::Rose,
            NodeKind::Script { .. } => ColorName::Orange,
            _ => ColorName::Sky,
        };
        let border = if !errors.is_empty() {
            theme.danger
        } else if selected {
            theme.ring
        } else {
            theme.border
        };
        let s = |v: f32| px(v * z);
        let text = |v: f32| px((v * z).max(8.));
        let connecting = matches!(view.drag, Some(Drag::Connect { .. }));
        let rows = rows(&kind);
        let mut ports = v_flex().w_full();
        for row in 0..rows {
            let left = inputs.get(row).copied();
            let right = outputs.get(row).copied();
            let mut line = h_flex().h(s(PORT_H)).w_full().justify_between();
            line = line.child(match left {
                Some((port, ty)) => h_flex()
                    .id(SharedString::from(format!("wf-in-{id}-{port}")))
                    .gap(s(6.))
                    .ml(s(-6.))
                    .child(
                        div()
                            .size(s(12.))
                            .rounded_full()
                            .border_2()
                            .border_color(shade(port_color(ty)))
                            .bg(if connecting {
                                shade(port_color(ty)).opacity(0.4)
                            } else {
                                theme.background
                            }),
                    )
                    .child(
                        div()
                            .text_size(text(11.))
                            .text_color(theme.muted_foreground)
                            .child(format!(
                                "{port} · {}",
                                crate::state::automation::workflows::port_label(ty)
                            )),
                    )
                    .on_mouse_up(
                        MouseButton::Left,
                        cx.listener(move |this, _: &MouseUpEvent, _, cx| {
                            if let Some(Drag::Connect {
                                from, port: out, ..
                            }) = this.canvas.drag
                            {
                                this.canvas.drag = None;
                                this.state.update(cx, |s, cx| {
                                    s.connect_workflow_ports(from, out, id, port, cx)
                                });
                            }
                        }),
                    )
                    .test_support()
                    .into_any_element(),
                None => div().into_any_element(),
            });
            line = line.child(match right {
                Some((port, ty)) => h_flex()
                    .id(SharedString::from(format!("wf-out-{id}-{port}")))
                    .gap(s(6.))
                    .mr(s(-6.))
                    .child(
                        div()
                            .text_size(text(11.))
                            .text_color(theme.muted_foreground)
                            .child(format!(
                                "{} · {port}",
                                crate::state::automation::workflows::port_label(ty)
                            )),
                    )
                    .child(div().size(s(12.)).rounded_full().bg(shade(port_color(ty))))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                            cx.stop_propagation();
                            this.canvas.drag = Some(Drag::Connect {
                                from: id,
                                port,
                                ty,
                                cursor: e.position,
                            });
                            cx.notify();
                        }),
                    )
                    .test_support()
                    .into_any_element(),
                None => div().into_any_element(),
            });
            ports = ports.child(line);
        }
        let result_strip = result.map(|r| {
            let (color, label) = match r {
                NodeResult::Value { port, value } => (
                    theme.success,
                    format!("{port}: {}", value_preview(&value, 48)),
                ),
                NodeResult::Skipped => (theme.muted_foreground, "skipped".to_string()),
                NodeResult::Failed(e) => (theme.danger, e),
                NodeResult::Cancelled => (theme.warning, "cancelled".to_string()),
            };
            div()
                .h(s(RESULT_H))
                .px(s(8.))
                .flex()
                .items_center()
                .border_t_1()
                .border_color(theme.border)
                .bg(color.opacity(0.1))
                .text_size(text(11.))
                .text_color(color)
                .font_family(theme.mono_font_family.clone())
                .rounded_b(s(8.))
                .truncate()
                .child(label)
        });
        let error = errors.first().cloned();
        v_flex()
            .id(("wf-node", id))
            .absolute()
            .left(px(pos.x))
            .top(px(pos.y))
            .w(s(NODE_W))
            .child(
                v_flex()
                    .w_full()
                    .rounded(s(8.))
                    .border_1()
                    .border_color(border)
                    .bg(theme.background)
                    .shadow_md()
                    .when(selected, |this| this.border_2())
                    .child(
                        h_flex()
                            .h(s(HEADER_H))
                            .px(s(10.))
                            .gap(s(6.))
                            .rounded_t(s(8.))
                            .border_b_1()
                            .border_color(theme.border)
                            .bg(shade(accent).opacity(0.12))
                            .cursor_grab()
                            .child(div().size(s(8.)).rounded_full().bg(shade(accent)))
                            .child(
                                div()
                                    .flex_1()
                                    .truncate()
                                    .text_size(text(12.))
                                    .font_semibold()
                                    .text_color(theme.foreground)
                                    .child(title),
                            )
                            .child(
                                div()
                                    .text_size(text(10.))
                                    .text_color(theme.muted_foreground)
                                    .child(format!("#{id}")),
                            )
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, e: &MouseDownEvent, _, cx| {
                                    cx.stop_propagation();
                                    let from = this
                                        .state
                                        .read(cx)
                                        .automation
                                        .workflows
                                        .selected_entry()
                                        .and_then(|e| {
                                            e.stored.workflow.nodes.iter().find(|n| n.id == id)
                                        })
                                        .map(|n| n.position)
                                        .unwrap_or_default();
                                    this.canvas.drag = Some(Drag::Node {
                                        id,
                                        start: e.position,
                                        from,
                                        current: from,
                                    });
                                    this.canvas.selected = Some(id);
                                    cx.notify();
                                }),
                            ),
                    )
                    .when_some(detail, |this, d| {
                        this.child(
                            div()
                                .h(s(DETAIL_H))
                                .px(s(10.))
                                .flex()
                                .items_center()
                                .text_size(text(10.5))
                                .font_family(theme.mono_font_family.clone())
                                .text_color(theme.muted_foreground)
                                .truncate()
                                .child(d),
                        )
                    })
                    .child(div().px(s(0.)).pb(s(PAD)).child(ports))
                    .children(result_strip),
            )
            .when_some(error, |this, e| {
                this.child(
                    div()
                        .mt(s(4.))
                        .px(s(8.))
                        .py(s(3.))
                        .rounded(s(6.))
                        .bg(theme.danger.opacity(0.12))
                        .text_size(text(10.5))
                        .text_color(theme.danger)
                        .child(e),
                )
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _: &MouseDownEvent, _, cx| {
                    cx.stop_propagation();
                    this.canvas.selected = Some(id);
                    cx.notify();
                }),
            )
            .into_any_element()
    }
}
