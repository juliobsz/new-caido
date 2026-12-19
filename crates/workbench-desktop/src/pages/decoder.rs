//! Offline, byte-preserving transform chains with independent output views.
#[path = "../state/decoder.rs"]
mod adapter;
use super::PageId;
use crate::state::{AppState, ToastLevel};
use crate::widgets::utility::{caption, editor, received_text, set_text, toolbar};
use crate::widgets::{MessageKind, format_bytes, inline_message, page_header};
use adapter::{Escape, Format, Hash, Operation, Step, UrlMode};
use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Editor, EditorState, Input, InputEvent, InputState};
use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
use gpui_kit::component::{ActiveTheme, Disableable, Sizable, StyledExt, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

const PREVIEW_BYTES: usize = 64 * 1024;
const DEFAULT: Operation = Operation::Decode(Format::Base64 {
    url_safe: false,
    padded: true,
});
const FORMATS: &[(&str, Format)] = {
    use Format::*;
    &[
        (
            "Base64",
            Base64 {
                url_safe: false,
                padded: true,
            },
        ),
        (
            "Base64 · unpadded",
            Base64 {
                url_safe: false,
                padded: false,
            },
        ),
        (
            "Base64url",
            Base64 {
                url_safe: true,
                padded: true,
            },
        ),
        (
            "Base64url · unpadded",
            Base64 {
                url_safe: true,
                padded: false,
            },
        ),
        ("Base32", Base32 { padded: true }),
        ("Base32 · unpadded", Base32 { padded: false }),
        ("URL component", Url(UrlMode::Component)),
        ("Full URL", Url(UrlMode::Full)),
        ("URL · all bytes", Url(UrlMode::All)),
        ("HTML named", Html(Escape::Named)),
        ("HTML decimal", Html(Escape::Decimal)),
        ("HTML hex", Html(Escape::Hex)),
        ("Hex", Hex { separator: None }),
        (
            "Hex · spaces",
            Hex {
                separator: Some(b' '),
            },
        ),
        (
            "Hex · colons",
            Hex {
                separator: Some(b':'),
            },
        ),
        ("Byte escapes", ByteEscape),
        ("Unicode escapes", UnicodeEscape),
        ("Octal", Octal),
        ("Binary", Binary),
        ("Gzip", Gzip),
        ("Deflate", Deflate),
        ("Zlib", Zlib),
        ("Quoted-printable", QuotedPrintable),
    ]
};

fn catalog() -> Vec<(&'static str, String, Operation)> {
    use Hash::*;
    use Operation::{Decode, Encode, Hmac};
    let mut list = Vec::new();
    for &(name, format) in FORMATS {
        list.push(("Decode", format!("Decode {name}"), Decode(format)));
        list.push(("Encode", format!("Encode {name}"), Encode(format)));
    }
    for (name, hash) in [
        ("MD5", Md5),
        ("SHA-1", Sha1),
        ("SHA-224", Sha224),
        ("SHA-256", Sha256),
        ("SHA-384", Sha384),
        ("SHA-512", Sha512),
    ] {
        list.push(("Hash", name.into(), Operation::Hash(hash)));
        list.push(("HMAC", format!("HMAC {name}"), Hmac(hash)));
    }
    list.push(("Hash", "CRC32".into(), Operation::Crc32));
    for (name, op) in [
        ("ROT13", Operation::Rot13),
        ("Reverse bytes", Operation::ReverseBytes),
        ("Reverse text", Operation::ReverseText),
        ("Uppercase", Operation::Upper),
        ("Lowercase", Operation::Lower),
    ] {
        list.push(("Text", name.into(), op));
    }
    list
}

struct Layer {
    op: Operation,
    field: Entity<EditorState>,
    bytes: Option<Vec<u8>>,
    key: Entity<InputState>,
    confidence: Option<f32>,
    hex: bool,
    _watch: Subscription,
}

impl Layer {
    fn new(op: Operation, window: &mut Window, cx: &mut Context<DecoderPage>) -> Self {
        let key = cx.new(|cx| {
            InputState::new(window, cx)
                .masked(true)
                .placeholder("HMAC key")
        });
        let watch = cx.subscribe(&key, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.invalidate(cx);
            }
        });
        Self {
            op,
            field: editor("text", "Run the pipeline to view output", window, cx),
            bytes: None,
            key,
            confidence: None,
            hex: matches!(
                op,
                Operation::Hash(_) | Operation::Hmac(_) | Operation::Crc32
            ),
            _watch: watch,
        }
    }

    fn output_text(&self, preview: bool) -> String {
        let Some(bytes) = self.bytes.as_deref() else {
            return String::new();
        };
        let limit = if preview {
            PREVIEW_BYTES.min(bytes.len())
        } else {
            bytes.len()
        };
        if !self.hex {
            let text = String::from_utf8_lossy(bytes);
            return text[..text.floor_char_boundary(limit)].to_owned();
        }
        use std::fmt::Write;
        let mut text = String::with_capacity(limit * 2);
        for (i, b) in bytes[..limit].iter().enumerate() {
            if preview && i > 0 && i % 32 == 0 {
                text.push('\n');
            }
            write!(text, "{b:02x}").unwrap();
        }
        text
    }

    fn display(&self, window: &mut Window, cx: &mut App) {
        set_text(&self.field, self.output_text(true), window, cx);
    }
}

pub fn build(_: PageId, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| DecoderPage::new(window, cx)).into()
}

pub struct DecoderPage {
    state: Entity<AppState>,
    input: Entity<EditorState>,
    layers: Vec<Layer>,
    error: Option<String>,
    task: Option<Task<()>>,
    busy: bool,
    _watch: Subscription,
    _inbox: Subscription,
}

impl DecoderPage {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let input = editor("text", "Paste text or encoded data", window, cx);
        let watch = cx.subscribe(&input, |this, _, event: &InputEvent, cx| {
            if matches!(event, InputEvent::Change) {
                this.invalidate(cx);
            }
        });
        let state = AppState::global(cx);
        Self {
            _inbox: cx.observe(&state, |_, _, cx| cx.notify()),
            state,
            input,
            layers: vec![Layer::new(DEFAULT, window, cx)],
            error: None,
            task: None,
            busy: false,
            _watch: watch,
        }
    }

    fn invalidate(&mut self, cx: &mut Context<Self>) {
        self.task = None;
        self.busy = false;
        self.error = None;
        for layer in &mut self.layers {
            layer.bytes = None;
            layer.confidence = None;
        }
        cx.notify();
    }

    fn run(&mut self, smart: bool, window: &mut Window, cx: &mut Context<Self>) {
        self.invalidate(cx);
        let input = self.input.read(cx).value().to_string();
        if input.is_empty() {
            self.error = Some("Enter some data first.".into());
            return;
        }
        let ops = (!smart).then(|| {
            self.layers
                .iter()
                .map(|l| (l.op, l.key.read(cx).value().to_string()))
                .collect()
        });
        let job = self.state.read(cx).transform(input, ops, cx);
        self.busy = true;
        self.task = Some(cx.spawn_in(window, async move |this, cx| {
            let result = job.await;
            _ = this.update_in(cx, |this, window, cx| {
                this.busy = false;
                match result {
                    Ok(steps) => this.finish(steps, smart, window, cx),
                    Err(message) => this.error = Some(message),
                }
                cx.notify();
            });
        }));
    }

    fn finish(
        &mut self,
        steps: Vec<Step>,
        smart: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if smart {
            self.layers = steps.iter().map(|s| Layer::new(s.op, window, cx)).collect();
        }
        for (i, (layer, step)) in self.layers.iter_mut().zip(steps).enumerate() {
            layer.confidence = step.confidence;
            match step.output {
                Ok(bytes) => {
                    layer.hex |= std::str::from_utf8(&bytes).is_err() || bytes.contains(&0);
                    layer.bytes = Some(bytes);
                    layer.display(window, cx);
                }
                Err(err) => self.error = Some(format!("Layer {} failed. {err}", i + 1)),
            }
        }
    }

    fn operation_menu(&self, i: usize, cx: &Context<Self>) -> impl IntoElement + use<> {
        let weak = cx.weak_entity();
        let op = self.layers[i].op;
        let label = catalog().into_iter().find(|entry| entry.2 == op).unwrap().1;
        Button::new(("decoder-op", i))
            .outline()
            .small()
            .label(label)
            .dropdown_caret(true)
            .dropdown_menu(move |mut menu, window, cx| {
                for group in ["Decode", "Encode", "Text", "Hash", "HMAC"] {
                    let weak = weak.clone();
                    menu = menu.submenu(group, window, cx, move |mut menu, _, _| {
                        for (_, label, choice) in
                            catalog().into_iter().filter(|item| item.0 == group)
                        {
                            let weak = weak.clone();
                            menu = menu.item(
                                PopupMenuItem::new(label).checked(op == choice).on_click(
                                    move |_, window, cx| {
                                        _ = weak.update(cx, |this, cx| {
                                            if i < this.layers.len() {
                                                this.layers[i] = Layer::new(choice, window, cx);
                                                this.run(false, window, cx);
                                            }
                                        });
                                    },
                                ),
                            );
                        }
                        menu.scrollable(true)
                    });
                }
                menu
            })
    }

    fn block(&self, i: usize, cx: &Context<Self>) -> Div {
        let layer = &self.layers[i];
        let available = layer.bytes.is_some();
        let binary = layer
            .bytes
            .as_ref()
            .is_some_and(|b| std::str::from_utf8(b).is_err());
        let mut row = toolbar(cx)
            .flex_wrap()
            .px_3()
            .child(
                div()
                    .text_sm()
                    .font_semibold()
                    .child(format!("Layer {}", i + 1)),
            )
            .child(self.operation_menu(i, cx))
            .when_some(layer.confidence, |row, c| {
                row.child(caption(format!("{:.0}% confidence", c * 100.), cx))
            })
            .when(matches!(layer.op, Operation::Hmac(_)), |row| {
                row.child(div().w(px(160.)).child(Input::new(&layer.key).small()))
            })
            .child(div().flex_1())
            .when_some(layer.bytes.as_ref(), |row, b| {
                let size = format_bytes(b.len() as u64);
                row.child(caption(
                    if b.len() > PREVIEW_BYTES {
                        format!("64 KB preview of {size}")
                    } else {
                        size
                    },
                    cx,
                ))
            });
        for (hex, label) in [(false, "Text"), (true, "Hex")] {
            row = row.child(
                Button::new((label, i))
                    .xsmall()
                    .ghost()
                    .when(hex == layer.hex, |b| b.secondary())
                    .label(label)
                    .disabled(!hex && binary)
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.layers[i].hex = hex;
                        this.layers[i].display(window, cx);
                        cx.notify();
                    })),
            );
        }
        row = row.child(
            Button::new(("copy-output", i))
                .small()
                .ghost()
                .icon(IconName::Copy)
                .tooltip("Copy output")
                .disabled(!available)
                .on_click(cx.listener(move |this, _, _, cx| {
                    let layer = &this.layers[i];
                    let text = layer.output_text(false);
                    cx.write_to_clipboard(ClipboardItem::new_string(text));
                    this.state.update(cx, |s, cx| {
                        s.toast(ToastLevel::Success, "Output copied.", cx)
                    });
                })),
        );
        for (id, icon, label, target) in [
            ("up", IconName::ArrowUp, "Move up", i.checked_sub(1)),
            (
                "down",
                IconName::ArrowDown,
                "Move down",
                (i + 1 < self.layers.len()).then_some(i + 1),
            ),
        ] {
            row = row.child(
                Button::new((id, i))
                    .ghost()
                    .small()
                    .icon(icon)
                    .tooltip(label)
                    .disabled(target.is_none())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        if let Some(target) = target {
                            this.layers.swap(i, target);
                            this.run(false, window, cx);
                        }
                    })),
            );
        }
        row = row.child(
            Button::new(("remove", i))
                .ghost()
                .small()
                .icon(IconName::Trash)
                .tooltip("Remove layer")
                .disabled(self.layers.len() == 1)
                .on_click(cx.listener(move |this, _, window, cx| {
                    this.layers.remove(i);
                    this.run(false, window, cx);
                })),
        );
        v_flex()
            .flex_shrink_0()
            .border_1()
            .border_color(cx.theme().border)
            .rounded_lg()
            .overflow_hidden()
            .child(row)
            .when(available, |panel| {
                panel.child(
                    Editor::new(&layer.field)
                        .h(px(106.))
                        .readonly(true)
                        .bordered(false)
                        .aria_label(format!("Layer {} output", i + 1)),
                )
            })
            .when(!available, |panel| {
                panel.child(div().p_4().child(caption(
                    if self.busy {
                        "Transforming…"
                    } else {
                        "Run the pipeline to see this output."
                    },
                    cx,
                )))
            })
    }

    #[cfg(test)]
    pub(crate) fn example(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        set_text(&self.input, "SGVsbG8lMjB3b3JsZCE=", window, cx);
        self.run(true, window, cx);
    }
}

impl Render for DecoderPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let meta = PageId::Decoder.meta();
        let items = self.state.read(cx).inbox.items(PageId::Decoder);
        let weak = cx.weak_entity();
        v_flex()
            .size_full()
            .child(
                page_header(meta.icon, meta.title, meta.summary, cx)
                    .child(
                        Button::new("decoder-smart")
                            .small()
                            .outline()
                            .icon(IconName::Sparkles)
                            .label("Smart decode")
                            .disabled(self.busy)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.run(true, window, cx)),
                            ),
                    )
                    .child(
                        Button::new("decoder-run")
                            .small()
                            .primary()
                            .icon(IconName::Play)
                            .label("Run pipeline")
                            .disabled(self.busy)
                            .on_click(
                                cx.listener(|this, _, window, cx| this.run(false, window, cx)),
                            ),
                    ),
            )
            .child(
                v_flex()
                    .id("decoder-scroll")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .child(
                        v_flex()
                            .flex_shrink_0()
                            .gap_3()
                            .p_4()
                            .child(
                                h_flex()
                                    .child(div().text_sm().font_semibold().child("Input"))
                                    .when(!items.is_empty(), |r| {
                                        r.child(received_text(
                                            "decoder-source",
                                            items,
                                            move |text, window, cx| {
                                                _ = weak.update(cx, |page, cx| {
                                                    set_text(&page.input, text, window, cx);
                                                    page.invalidate(cx);
                                                });
                                            },
                                        ))
                                    })
                                    .child(div().flex_1())
                                    .child(
                                        Button::new("decoder-use-selection")
                                            .ghost()
                                            .small()
                                            .label("Use selection")
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                let selected = this.input.read(cx).selected_value();
                                                if !selected.is_empty() {
                                                    set_text(
                                                        &this.input,
                                                        selected.to_string(),
                                                        window,
                                                        cx,
                                                    );
                                                    this.run(false, window, cx);
                                                } else {
                                                    this.error = Some(
                                                        "Select text in the input editor first."
                                                            .into(),
                                                    );
                                                    cx.notify();
                                                }
                                            })),
                                    ),
                            )
                            .child(Editor::new(&self.input).h(px(126.)).aria_label("Input"))
                            .when_some(self.error.clone(), |p, e| {
                                p.child(inline_message(MessageKind::Error, e, cx))
                            })
                            .children((0..self.layers.len()).map(|i| self.block(i, cx)))
                            .child(
                                h_flex().child(
                                    Button::new("decoder-add")
                                        .outline()
                                        .small()
                                        .icon(IconName::Plus)
                                        .label("Add layer")
                                        .disabled(self.layers.len() >= 16)
                                        .on_click(cx.listener(|this, _, window, cx| {
                                            this.layers.push(Layer::new(
                                                Operation::Encode(Format::Hex { separator: None }),
                                                window,
                                                cx,
                                            ));
                                            this.run(false, window, cx);
                                        })),
                                ),
                            ),
                    ),
            )
    }
}

#[cfg(test)]
mod tests {
    use super::{DecoderPage, PageId};
    use gpui_kit::{AppContext, TestAppContext};
    #[gpui_kit::test]
    async fn smart_chain_decodes_in_order(cx: &mut TestAppContext) {
        let (win, page) = crate::widgets::utility::test_page::<DecoderPage>(PageId::Decoder, cx);
        cx.update_window(win, |_, window, cx| {
            page.update(cx, |p, cx| p.example(window, cx))
        })
        .unwrap();
        cx.run_until_parked();
        page.read_with(cx, |p, cx| {
            assert_eq!(p.layers.len(), 2);
            assert_eq!(
                p.layers[0].field.read(cx).value().as_ref(),
                "Hello%20world!"
            );
            assert_eq!(p.layers[1].field.read(cx).value().as_ref(), "Hello world!");
            assert!(p.layers.iter().all(|l| l.confidence.is_some()));
        });
    }

    #[gpui_kit::test]
    async fn binary_output_survives_view_changes_and_invalid_input(cx: &mut TestAppContext) {
        use super::{Format, Layer, Operation, set_text};
        use gpui_kit::test::TestWindowExt;
        let (win, page) = crate::widgets::utility::test_page::<DecoderPage>(PageId::Decoder, cx);
        cx.update_window(win, |_, window, cx| {
            page.update(cx, |p, cx| {
                set_text(&p.input, "/wA=", window, cx);
                p.layers.push(Layer::new(
                    Operation::Encode(Format::Hex { separator: None }),
                    window,
                    cx,
                ));
                p.run(false, window, cx);
            });
        })
        .unwrap();
        cx.run_until_parked();
        page.read_with(cx, |p, cx| {
            assert!(p.layers[0].hex);
            assert_eq!(p.layers[0].output_text(false), "ff00");
            assert_eq!(
                p.layers[1].field.read(cx).value().to_ascii_lowercase(),
                "ff00"
            );
        });
        cx.update_window(win, |_, window, cx| {
            let input = page.read(cx).input.clone();
            input.update(cx, |input, cx| input.focus(window, cx));
            window.render_frame(cx);
            window.input("!", cx);
        })
        .unwrap();
        cx.run_until_parked();
        cx.update_window(win, |_, window, cx| {
            page.update(cx, |p, cx| {
                assert!(p.layers.iter().all(|l| l.bytes.is_none()));
                p.run(false, window, cx);
            })
        })
        .unwrap();
        cx.run_until_parked();
        page.read_with(cx, |p, _| {
            assert!(p.error.as_deref().is_some_and(|s| s.contains("Layer 1")))
        });
    }
}
