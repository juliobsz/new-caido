//! Inspector: a message's path segments, query and body parameters, JSON
//! leaves, cookies and headers as fields with decoded values
//! (`workbench_core::tools::inspector`).
//!
//! An editable panel (Replay) re-encodes an edited value with the field's
//! encoding chain, splices it into the request (fixing `Content-Length`)
//! and emits [`InspectorEvent::Edited`] with the new request text, which the
//! page writes back into its editor. A read-only panel shows a request or a
//! response. Fields are keyed by kind, name and occurrence, so an input
//! keeps focus and cursor while the request around it changes.

use std::collections::{HashMap, HashSet};

use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::scroll::ScrollableElement;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{ActiveTheme, Icon, Sizable, StyledExt, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use workbench_core::net::ParsedResponse;
use workbench_core::tools::inspector::{self, Encoding, Field, FieldKind};

use super::{MessageKind, empty_state, inline_message};

/// A field's identity across edits: kind, name and occurrence.
type FieldKey = (u8, String, usize);

fn kind_key(kind: FieldKind) -> u8 {
    match kind {
        FieldKind::Path => 0,
        FieldKind::Query => 1,
        FieldKind::Header => 2,
        FieldKind::Cookie => 3,
        FieldKind::Form => 4,
        FieldKind::Json => 5,
        FieldKind::Multipart => 6,
        FieldKind::SetCookie => 7,
    }
}

pub enum InspectorEvent {
    /// The request text after an edit.
    Edited(String),
}

/// What the panel inspects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InspectedMessage {
    Request,
    Response,
}

struct Row {
    key: FieldKey,
    field: Field,
    input: Entity<InputState>,
    /// Value last pushed into or taken from the input.
    seen: String,
    error: Option<String>,
}

/// Sections in display order.
const GROUPS: [(&str, &[FieldKind]); 6] = [
    ("Path", &[FieldKind::Path]),
    ("Query parameters", &[FieldKind::Query]),
    ("Body parameters", &[FieldKind::Form, FieldKind::Multipart]),
    ("JSON", &[FieldKind::Json]),
    ("Cookies", &[FieldKind::Cookie, FieldKind::SetCookie]),
    ("Headers", &[FieldKind::Header]),
];

pub struct InspectorPanel {
    id: SharedString,
    editable: bool,
    kind: InspectedMessage,
    text: Option<String>,
    rows: Vec<Row>,
    error: Option<String>,
    collapsed: HashSet<&'static str>,
    _subscriptions: HashMap<FieldKey, Subscription>,
}

impl EventEmitter<InspectorEvent> for InspectorPanel {}

fn encoding_label(encoding: &Encoding) -> &'static str {
    match encoding {
        Encoding::Url { .. } => "URL",
        Encoding::Base64 { .. } => "Base64",
        Encoding::Jwt { .. } => "JWT",
        Encoding::Html => "HTML",
        Encoding::JsonString => "JSON string",
        Encoding::JsonScalar => "JSON",
    }
}

impl InspectorPanel {
    pub fn new(
        id: impl Into<SharedString>,
        kind: InspectedMessage,
        editable: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Self {
        Self {
            id: id.into(),
            editable: editable && kind == InspectedMessage::Request,
            kind,
            text: None,
            rows: Vec::new(),
            error: None,
            // Headers are long and rarely what one edits first.
            collapsed: HashSet::from(["Headers"]),
            _subscriptions: HashMap::new(),
        }
    }

    /// Fields shown, in order.
    #[cfg(test)]
    pub fn fields(&self) -> impl Iterator<Item = &Field> {
        self.rows.iter().map(|r| &r.field)
    }

    /// The input of the first field named `name`.
    #[cfg(test)]
    pub fn input_for(&self, name: &str) -> Option<Entity<InputState>> {
        self.rows
            .iter()
            .find(|r| r.field.name == name)
            .map(|r| r.input.clone())
    }

    /// Inspects `text` (`None` clears the panel). Unchanged text is a no-op.
    pub fn set_text(&mut self, text: Option<&str>, window: &mut Window, cx: &mut Context<Self>) {
        if self.text.as_deref() == text {
            return;
        }
        self.text = text.map(str::to_string);
        self.refresh(window, cx);
    }

    fn inspect(&self) -> Result<Vec<Field>, String> {
        let Some(text) = &self.text else {
            return Ok(Vec::new());
        };
        match self.kind {
            InspectedMessage::Request => inspector::inspect_raw(text.as_bytes()).map_err(|_| {
                "The request can't be inspected: it is not a valid HTTP request.".into()
            }),
            InspectedMessage::Response => ParsedResponse::parse(text.as_bytes())
                .map(|r| inspector::inspect_response(&r))
                .map_err(|_| "The response can't be inspected.".into()),
        }
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let fields = match self.inspect() {
            Ok(fields) => {
                self.error = None;
                fields
            }
            Err(err) => {
                // Keep the last good fields visible under the error.
                self.error = Some(err);
                cx.notify();
                return;
            }
        };
        let mut counts: HashMap<(u8, String), usize> = HashMap::new();
        let mut old: HashMap<FieldKey, Row> =
            self.rows.drain(..).map(|r| (r.key.clone(), r)).collect();
        let mut rows = Vec::with_capacity(fields.len());
        for field in fields {
            let n = counts
                .entry((kind_key(field.kind), field.name.clone()))
                .or_default();
            let key = (kind_key(field.kind), field.name.clone(), *n);
            *n += 1;
            let row = match old.remove(&key) {
                Some(mut row) => {
                    if row.field.value != field.value && row.seen != field.value {
                        let focused = row.input.read(cx).focus_handle(cx).is_focused(window);
                        if !focused {
                            let value = field.value.clone();
                            row.input
                                .update(cx, |input, cx| input.set_value(value, window, cx));
                            row.seen = field.value.clone();
                            row.error = None;
                        }
                    }
                    row.field = field;
                    row
                }
                None => {
                    let value = field.value.clone();
                    let input = cx.new(|cx| InputState::new(window, cx).default_value(value));
                    let sub_key = key.clone();
                    let sub = cx.subscribe_in(
                        &input,
                        window,
                        move |this: &mut Self, input, event: &InputEvent, window, cx| {
                            if matches!(event, InputEvent::Change) {
                                let value = input.read(cx).value().to_string();
                                this.edit(&sub_key, value, window, cx);
                            }
                        },
                    );
                    self._subscriptions.insert(key.clone(), sub);
                    Row {
                        key,
                        seen: field.value.clone(),
                        field,
                        input,
                        error: None,
                    }
                }
            };
            rows.push(row);
        }
        for key in old.keys() {
            self._subscriptions.remove(key);
        }
        self.rows = rows;
        cx.notify();
    }

    fn edit(&mut self, key: &FieldKey, value: String, window: &mut Window, cx: &mut Context<Self>) {
        if !self.editable {
            return;
        }
        let Some(ix) = self.rows.iter().position(|r| &r.key == key) else {
            return;
        };
        if self.rows[ix].seen == value {
            return;
        }
        let Some(text) = self.text.clone() else {
            return;
        };
        self.rows[ix].seen = value.clone();
        match inspector::apply_raw_edit(text.as_bytes(), &self.rows[ix].field, &value) {
            Ok(bytes) => {
                self.rows[ix].error = None;
                let new_text = String::from_utf8_lossy(&bytes).into_owned();
                self.text = Some(new_text.clone());
                self.refresh(window, cx);
                cx.emit(InspectorEvent::Edited(new_text));
            }
            Err(err) => {
                self.rows[ix].error = Some(format!("Not applied: {err}."));
                cx.notify();
            }
        }
    }

    fn render_row(&self, row: &Row, cx: &App) -> impl IntoElement {
        let theme = cx.theme();
        let read_only = !self.editable || row.field.read_only;
        let name = match row.field.kind {
            FieldKind::Path => format!("segment {}", row.field.name),
            _ => row.field.name.clone(),
        };
        v_flex()
            .gap_1()
            .px_3()
            .py_1p5()
            .child(
                h_flex()
                    .gap_1p5()
                    .min_w_0()
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(theme.mono_font_family.clone())
                            .text_xs()
                            .font_medium()
                            .text_color(theme.foreground)
                            .child(name),
                    )
                    .children(
                        row.field
                            .chain
                            .iter()
                            .map(|e| Tag::secondary().xsmall().child(encoding_label(e))),
                    ),
            )
            .child(
                Input::new(&row.input)
                    .xsmall()
                    .disabled(false)
                    .readonly(read_only),
            )
            .when_some(row.error.clone(), |this, err| {
                this.child(inline_message(MessageKind::Error, err, cx))
            })
    }

    fn toggle_group(&mut self, group: &'static str, cx: &mut Context<Self>) {
        if !self.collapsed.remove(group) {
            self.collapsed.insert(group);
        }
        cx.notify();
    }
}

impl Render for InspectorPanel {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let (border, muted, muted_fg, fg) = (
            theme.border,
            theme.muted,
            theme.muted_foreground,
            theme.foreground,
        );
        let body = if self.text.is_none() {
            empty_state(
                gpui_kit::assets::IconName::Inspector,
                "Nothing to inspect",
                match self.kind {
                    InspectedMessage::Request => "Select or write a request to see its fields.",
                    InspectedMessage::Response => "Send the request to inspect its response.",
                },
                cx,
            )
            .into_any_element()
        } else if self.rows.is_empty() && self.error.is_none() {
            empty_state(
                gpui_kit::assets::IconName::Inspector,
                "No fields",
                "This message has no parameters, cookies or headers.",
                cx,
            )
            .into_any_element()
        } else {
            let groups = GROUPS.iter().filter_map(|(label, kinds)| {
                let rows: Vec<&Row> = self
                    .rows
                    .iter()
                    .filter(|r| kinds.contains(&r.field.kind))
                    .collect();
                if rows.is_empty() {
                    return None;
                }
                let label = *label;
                let collapsed = self.collapsed.contains(label);
                Some(
                    v_flex()
                        .border_b_1()
                        .border_color(border)
                        .child(
                            h_flex()
                                .id(SharedString::from(format!("{}-{label}", self.id)))
                                .h_8()
                                .px_3()
                                .gap_1p5()
                                .cursor_pointer()
                                .hover(|s| s.bg(muted))
                                .on_click(
                                    cx.listener(move |this, _, _, cx| this.toggle_group(label, cx)),
                                )
                                .child(
                                    Icon::new(if collapsed {
                                        gpui_kit::assets::IconName::ChevronRight
                                    } else {
                                        gpui_kit::assets::IconName::ChevronDown
                                    })
                                    .xsmall()
                                    .text_color(muted_fg),
                                )
                                .child(
                                    div()
                                        .flex_1()
                                        .text_xs()
                                        .font_semibold()
                                        .text_color(fg)
                                        .child(label),
                                )
                                .child(
                                    div()
                                        .text_xs()
                                        .text_color(muted_fg)
                                        .child(rows.len().to_string()),
                                ),
                        )
                        .when(!collapsed, |this| {
                            this.child(
                                v_flex()
                                    .pb_1p5()
                                    .children(rows.into_iter().map(|r| self.render_row(r, cx))),
                            )
                        }),
                )
            });
            v_flex()
                .id(SharedString::from(format!("{}-scroll", self.id)))
                .size_full()
                .overflow_y_scrollbar()
                .when_some(self.error.clone(), |this, err| {
                    this.child(
                        div()
                            .p_2()
                            .child(inline_message(MessageKind::Warning, err, cx)),
                    )
                })
                .children(groups)
                .into_any_element()
        };
        v_flex()
            .id(self.id.clone())
            .size_full()
            .min_h_0()
            .bg(theme.background)
            .child(div().flex_1().min_h_0().child(body))
    }
}
