//! One HTTP message (request or response) in four views:
//!
//! - **Raw**: start line, headers and body as text in a code editor;
//!   editable when the editor is created editable (replay, intercept).
//! - **Pretty**: the body alone, re-indented for JSON, XML and HTML and
//!   syntax highlighted (JSON, HTML, JavaScript, CSS).
//! - **Hex**: a virtualized hex dump of the body bytes.
//! - **Headers**: a name/value table.
//!
//! The editor owns no data source. Its page builds an [`HttpMessage`] from
//! the app state and calls [`MessageEditor::set_message`] when it changes.
//! An editable page that owns the request text (replay) uses
//! [`MessageEditor::set_raw_text`] instead, which keeps the text verbatim
//! and rebuilds the other tabs from it, and reads edits through
//! [`MessageEditor::raw_state`].

use std::sync::Arc;

use gpui_kit::component::input::{
    Editor, EditorState, InputEvent, TextDecoration, TextDecorationCollection,
};
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::{ActiveTheme, Sizable, StyledExt, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::hex_view::HexView;
use super::kv_table::KvTable;
use super::pretty::{self, ContentKind};
use super::{empty_state, format_bytes};

/// A message to show.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HttpMessage {
    /// `GET /path HTTP/1.1` or `HTTP/1.1 200 OK`.
    pub start_line: String,
    pub headers: Vec<(String, String)>,
    pub body: MessageBody,
    /// Extra state shown in the footer, e.g. "interrupted after 4 KB".
    pub note: Option<String>,
}

/// Body of a message.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum MessageBody {
    /// The message has no body.
    #[default]
    None,
    Loading,
    Failed(String),
    /// The first `bytes.len()` bytes of a `total`-byte body.
    Bytes {
        bytes: Arc<Vec<u8>>,
        total: u64,
    },
}

impl HttpMessage {
    /// Value of the first header named `name`.
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    /// Parses raw HTTP/1.x text (CRLF or LF line ends) leniently.
    pub fn from_raw(raw: &str) -> Self {
        let (head, body) = raw
            .split_once("\r\n\r\n")
            .or_else(|| raw.split_once("\n\n"))
            .unwrap_or((raw, ""));
        let mut lines = head.lines();
        let start_line = lines.next().unwrap_or_default().to_string();
        let headers = lines
            .filter_map(|line| {
                let (name, value) = line.split_once(':')?;
                Some((name.trim().to_string(), value.trim().to_string()))
            })
            .collect();
        let body = if body.is_empty() {
            MessageBody::None
        } else {
            MessageBody::Bytes {
                total: body.len() as u64,
                bytes: Arc::new(body.as_bytes().to_vec()),
            }
        };
        Self {
            start_line,
            headers,
            body,
            note: None,
        }
    }

    fn body_bytes(&self) -> &[u8] {
        match &self.body {
            MessageBody::Bytes { bytes, .. } => bytes,
            _ => &[],
        }
    }

    /// The message as raw HTTP/1.1 text, body decoded lossily.
    #[allow(dead_code)]
    pub fn raw_text(&self) -> String {
        let mut out = self.start_line.clone();
        out.push('\n');
        for (name, value) in &self.headers {
            out.push_str(name);
            out.push_str(": ");
            out.push_str(value);
            out.push('\n');
        }
        out.push('\n');
        out.push_str(&String::from_utf8_lossy(self.body_bytes()));
        out
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditorTab {
    Raw,
    Pretty,
    Hex,
    Headers,
}

impl EditorTab {
    const ALL: [EditorTab; 4] = [Self::Raw, Self::Pretty, Self::Hex, Self::Headers];

    fn label(self) -> &'static str {
        match self {
            Self::Raw => "Raw",
            Self::Pretty => "Pretty",
            Self::Hex => "Hex",
            Self::Headers => "Headers",
        }
    }
}

/// The editor view.
pub struct MessageEditor {
    id: SharedString,
    title: SharedString,
    editable: bool,
    tab: EditorTab,
    message: Option<HttpMessage>,
    kind: ContentKind,
    raw: Entity<EditorState>,
    pretty: Entity<EditorState>,
    headers: KvTable,
    empty_title: SharedString,
    empty_description: SharedString,
    /// Decorations a page set on the Raw text (variables, errors).
    highlights: Option<TextDecorationCollection>,
    _subscriptions: Vec<Subscription>,
}

impl MessageEditor {
    pub fn new(
        id: impl Into<SharedString>,
        title: impl Into<SharedString>,
        editable: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let raw = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("text")
                .line_number(true)
                .soft_wrap(true)
                .searchable(true)
        });
        let pretty = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("json")
                .line_number(true)
                .soft_wrap(true)
                .searchable(true)
        });
        // An editable editor keeps its start line current while typing.
        let subscriptions = if editable {
            vec![
                cx.subscribe(&raw, |this: &mut Self, raw, event: &InputEvent, cx| {
                    if matches!(event, InputEvent::Change)
                        && let Some(message) = &mut this.message
                    {
                        let text = raw.read(cx).value();
                        let line = text.lines().next().unwrap_or_default();
                        if message.start_line != line {
                            message.start_line = line.to_string();
                            cx.notify();
                        }
                    }
                }),
            ]
        } else {
            Vec::new()
        };
        Self {
            id: id.into(),
            title: title.into(),
            editable,
            tab: if editable {
                EditorTab::Raw
            } else {
                EditorTab::Pretty
            },
            message: None,
            kind: ContentKind::Empty,
            raw,
            pretty,
            headers: KvTable::new("Name", "Value", window, cx),
            empty_title: "Nothing selected".into(),
            empty_description: "Select an exchange to see its message.".into(),
            highlights: None,
            _subscriptions: subscriptions,
        }
    }

    /// The Raw editor's state, for pages that react to edits (`Change`,
    /// `PressEnter { secondary: true }` for Cmd/Ctrl+Enter).
    pub fn raw_state(&self) -> &Entity<EditorState> {
        &self.raw
    }

    /// Shows `text` verbatim in the Raw tab and rebuilds the Pretty, Hex
    /// and Headers tabs from it. Does nothing when the Raw text is already
    /// `text`, so the cursor survives.
    pub fn set_raw_text(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.message.is_some() && self.raw.read(cx).value().as_ref() == text {
            return;
        }
        let text = text.to_string();
        self.raw
            .update(cx, |state, cx| state.set_value(text.clone(), window, cx));
        self.views_from_raw(&text, window, cx);
    }

    /// Rebuilds the Pretty, Hex and Headers tabs from the Raw text.
    fn views_from_raw(&mut self, text: &str, window: &mut Window, cx: &mut Context<Self>) {
        let message = HttpMessage::from_raw(text);
        let kind = pretty::detect(message.header("content-type"), message.body_bytes());
        let body = String::from_utf8_lossy(message.body_bytes());
        let pretty_text = match kind {
            ContentKind::Binary => "Binary body: see the Hex tab.".to_string(),
            ContentKind::Empty => String::new(),
            kind => pretty::pretty(kind, &body),
        };
        self.pretty.update(cx, |state, cx| {
            state.set_highlighter(kind.language(), cx);
            state.set_value(pretty_text, window, cx);
        });
        self.headers.set_rows(
            message
                .headers
                .iter()
                .map(|(n, v)| (n.clone().into(), v.clone().into()))
                .collect(),
            cx,
        );
        self.kind = kind;
        self.message = Some(message);
        cx.notify();
    }

    /// Replaces the decorations of the Raw text (UTF-8 byte ranges).
    pub fn set_highlights(&mut self, decorations: Vec<TextDecoration>, cx: &mut Context<Self>) {
        match &self.highlights {
            Some(collection) => collection.set(decorations, cx),
            None if decorations.is_empty() => {}
            None => {
                let collection = self.raw.update(cx, |state, cx| {
                    state.create_decorations_collection(decorations, cx)
                });
                self.highlights = Some(collection);
            }
        }
    }

    /// Text shown when there is no message.
    pub fn empty_text(
        mut self,
        title: impl Into<SharedString>,
        description: impl Into<SharedString>,
    ) -> Self {
        self.empty_title = title.into();
        self.empty_description = description.into();
        self
    }

    // Accessors for pages that read or edit the message (replay, intercept).
    #[allow(dead_code)]
    pub fn tab(&self) -> EditorTab {
        self.tab
    }

    pub fn set_tab(&mut self, tab: EditorTab, cx: &mut Context<Self>) {
        self.tab = tab;
        cx.notify();
    }

    #[allow(dead_code)]
    pub fn message(&self) -> Option<&HttpMessage> {
        self.message.as_ref()
    }

    #[allow(dead_code)]
    pub fn content_kind(&self) -> ContentKind {
        self.kind
    }

    /// The Raw editor's current text (with the user's edits).
    #[allow(dead_code)]
    pub fn raw_text(&self, cx: &App) -> String {
        self.raw.read(cx).value().to_string()
    }

    /// The Pretty editor's current text.
    #[allow(dead_code)]
    pub fn pretty_text(&self, cx: &App) -> String {
        self.pretty.read(cx).value().to_string()
    }

    /// Shows `message`, or the empty state for `None`. Does nothing when
    /// the message is unchanged, so edits and scroll positions survive
    /// re-renders.
    pub fn set_message(
        &mut self,
        message: Option<HttpMessage>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.message == message {
            return;
        }
        let (raw, pretty_text, kind, headers) = match &message {
            Some(m) => {
                let kind = pretty::detect(m.header("content-type"), m.body_bytes());
                let text = String::from_utf8_lossy(m.body_bytes());
                let pretty_text = match kind {
                    ContentKind::Binary => "Binary body: see the Hex tab.".to_string(),
                    ContentKind::Empty => String::new(),
                    kind => pretty::pretty(kind, &text),
                };
                let headers = m
                    .headers
                    .iter()
                    .map(|(n, v)| (n.clone().into(), v.clone().into()))
                    .collect();
                (m.raw_text(), pretty_text, kind, headers)
            }
            None => (String::new(), String::new(), ContentKind::Empty, Vec::new()),
        };
        // A different message (not a refresh of the same one) picks the
        // most useful tab again; clearing keeps the tab.
        let switching_message = message.as_ref().is_some_and(|new| {
            self.message
                .as_ref()
                .is_none_or(|old| old.start_line != new.start_line)
        });
        self.raw
            .update(cx, |state, cx| state.set_value(raw, window, cx));
        self.pretty.update(cx, |state, cx| {
            state.set_highlighter(kind.language(), cx);
            state.set_value(pretty_text, window, cx);
        });
        self.headers.set_rows(headers, cx);
        if switching_message
            && self.tab == EditorTab::Pretty
            && (kind == ContentKind::Empty || self.editable)
        {
            // Nothing to pretty-print: show the message itself.
            self.tab = EditorTab::Raw;
        } else if switching_message
            && self.tab == EditorTab::Raw
            && !self.editable
            && kind != ContentKind::Empty
        {
            self.tab = EditorTab::Pretty;
        }
        self.kind = kind;
        self.message = message;
        cx.notify();
    }

    fn render_tabs(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let selected = EditorTab::ALL
            .iter()
            .position(|t| *t == self.tab)
            .unwrap_or(0);
        TabBar::new(SharedString::from(format!("{}-tabs", self.id)))
            .segmented()
            .small()
            .selected_index(selected)
            .children(
                EditorTab::ALL
                    .iter()
                    .map(|tab| Tab::new().label(tab.label())),
            )
            .on_click(cx.listener(|this, ix: &usize, window, cx| {
                let tab = EditorTab::ALL[*ix];
                if this.editable && tab != EditorTab::Raw && this.message.is_some() {
                    // Show the edited text in the other tabs.
                    let text = this.raw.read(cx).value().to_string();
                    this.views_from_raw(&text, window, cx);
                }
                this.set_tab(tab, cx);
            }))
    }

    fn footer_text(&self) -> Option<String> {
        let message = self.message.as_ref()?;
        let mut parts = Vec::new();
        match &message.body {
            MessageBody::None => parts.push("No body".to_string()),
            MessageBody::Loading => parts.push("Loading body…".to_string()),
            MessageBody::Failed(err) => parts.push(format!("Body unreadable: {err}")),
            MessageBody::Bytes { bytes, total } => {
                parts.push(format!("{} · {}", self.kind.label(), format_bytes(*total)));
                if (bytes.len() as u64) < *total {
                    parts.push(format!(
                        "showing first {}",
                        format_bytes(bytes.len() as u64)
                    ));
                }
            }
        }
        parts.push(format!("{} headers", message.headers.len()));
        if let Some(note) = &message.note {
            parts.push(note.clone());
        }
        Some(parts.join("  ·  "))
    }

    fn render_body(&self, cx: &mut Context<Self>) -> AnyElement {
        let Some(message) = &self.message else {
            return empty_state(
                gpui_kit::assets::IconName::Inbox,
                self.empty_title.clone(),
                self.empty_description.clone(),
                cx,
            )
            .into_any_element();
        };
        match self.tab {
            EditorTab::Raw => Editor::new(&self.raw)
                .appearance(false)
                .readonly(!self.editable)
                .small()
                .h_full()
                .into_any_element(),
            EditorTab::Pretty => match &message.body {
                MessageBody::Loading => {
                    empty_state(gpui_kit::assets::IconName::Clock, "Loading body…", "", cx)
                        .into_any_element()
                }
                MessageBody::Failed(err) => empty_state(
                    gpui_kit::assets::IconName::TriangleAlert,
                    "Could not read the body",
                    err.clone(),
                    cx,
                )
                .into_any_element(),
                MessageBody::None => empty_state(
                    gpui_kit::assets::IconName::FileText,
                    "No body",
                    "This message has no body. The Raw tab shows its start line and headers.",
                    cx,
                )
                .into_any_element(),
                MessageBody::Bytes { .. } if self.kind == ContentKind::Empty => empty_state(
                    gpui_kit::assets::IconName::FileText,
                    "Empty body",
                    "The body has no bytes.",
                    cx,
                )
                .into_any_element(),
                MessageBody::Bytes { .. } => Editor::new(&self.pretty)
                    .appearance(false)
                    .readonly(true)
                    .small()
                    .h_full()
                    .into_any_element(),
            },
            EditorTab::Hex => match &message.body {
                MessageBody::Bytes { bytes, .. } if !bytes.is_empty() => HexView::new(
                    SharedString::from(format!("{}-hex", self.id)),
                    bytes.clone(),
                )
                .into_any_element(),
                _ => empty_state(
                    gpui_kit::assets::IconName::Binary,
                    "No body bytes",
                    "The hex view shows body bytes; this message has none loaded.",
                    cx,
                )
                .into_any_element(),
            },
            EditorTab::Headers => {
                if message.headers.is_empty() {
                    empty_state(
                        gpui_kit::assets::IconName::Rows3,
                        "No headers",
                        "This message has no header fields.",
                        cx,
                    )
                    .into_any_element()
                } else {
                    self.headers.render().into_any_element()
                }
            }
        }
    }
}

impl Render for MessageEditor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let font = theme.mono_font_family.clone();
        let start_line = self.message.as_ref().map(|m| m.start_line.clone());
        let footer = self.footer_text();
        let (border, muted, muted_fg, fg, bg) = (
            theme.border,
            theme.muted,
            theme.muted_foreground,
            theme.foreground,
            theme.background,
        );
        v_flex()
            .id(self.id.clone())
            .size_full()
            .min_h_0()
            .bg(bg)
            .child(
                h_flex()
                    .flex_shrink_0()
                    .h_10()
                    .px_3()
                    .gap_3()
                    .border_b_1()
                    .border_color(border)
                    .child(
                        div()
                            .text_xs()
                            .font_semibold()
                            .text_color(muted_fg)
                            .child(self.title.to_uppercase()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .truncate()
                            .font_family(font)
                            .text_xs()
                            .text_color(fg)
                            .children(start_line),
                    )
                    .child(self.render_tabs(cx)),
            )
            .child(div().flex_1().min_h_0().child(self.render_body(cx)))
            .when_some(footer, |this, footer| {
                this.child(
                    h_flex()
                        .flex_shrink_0()
                        .h_6()
                        .px_3()
                        .border_t_1()
                        .border_color(border)
                        .bg(muted)
                        .text_xs()
                        .text_color(muted_fg)
                        .child(div().truncate().child(footer)),
                )
            })
    }
}
