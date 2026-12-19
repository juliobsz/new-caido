use super::*;
use crate::{state::ToastLevel, widgets::exchange_table::COLUMNS};
use workbench_core::tools::query::{Column, Extract, Side};

pub(super) fn button(state: &Entity<AppState>, cx: &App) -> impl IntoElement + use<> {
    let state = state.clone();
    let disabled = !state.read(cx).project_open() || state.read(cx).target_loading;
    Button::new("columns")
        .small()
        .outline()
        .label("Columns")
        .disabled(disabled)
        .dropdown_caret(true)
        .dropdown_menu(move |menu, _, cx| {
            let layout = &state.read(cx).columns.layout;
            let mut menu = menu
                .min_w(px(210.))
                .item(
                    PopupMenuItem::new("Add custom column…")
                        .on_click(|_, window, cx| open(window, cx)),
                )
                .separator();
            for col in COLUMNS {
                let name = col.name();
                let checked = !layout.hidden.contains(name);
                menu = menu.item(
                    PopupMenuItem::new(name)
                        .checked(checked)
                        .disabled(checked && layout.hidden.len() + 1 == COLUMNS.len())
                        .on_click(move |_, _, cx| {
                            AppState::global(cx).update(cx, |s, cx| {
                                let mut layout = s.columns.layout.clone();
                                if !layout.hidden.remove(name) {
                                    layout.hidden.insert(name.into());
                                }
                                if let Err(e) = s.change_columns(layout, cx) {
                                    s.toast(ToastLevel::Error, e, cx);
                                }
                            })
                        }),
                );
            }
            if !layout.custom.is_empty() {
                menu = menu.separator();
            }
            for (i, col) in layout.custom.iter().enumerate() {
                menu = menu.item(
                    PopupMenuItem::new(format!("Remove “{}”", col.name))
                        .danger()
                        .on_click(move |_, _, cx| {
                            AppState::global(cx).update(cx, |s, cx| {
                                let mut layout = s.columns.layout.clone();
                                if i < layout.custom.len() {
                                    layout.custom.remove(i);
                                }
                                if let Err(e) = s.change_columns(layout, cx) {
                                    s.toast(ToastLevel::Error, e, cx);
                                }
                            });
                        }),
                );
            }
            menu
        })
}

pub(crate) fn open(window: &mut Window, cx: &mut App) {
    let input = |placeholder, window: &mut Window, cx: &mut App| {
        cx.new(|cx| InputState::new(window, cx).placeholder(placeholder))
    };
    let name = input("Column name", window, cx);
    let value = input("Extraction value", window, cx);
    let group = input("Group number (default 0)", window, cx);
    name.update(cx, |i, cx| i.focus(window, cx));
    let epoch = AppState::global(cx).read(cx).project_epoch;
    let editor = cx.new(|_| Editor {
        name,
        value,
        group,
        kind: 0,
        side: Side::Response,
        error: None,
        epoch,
    });
    window.open_dialog(cx, move |dialog, _, _| {
        dialog
            .title("Custom column")
            .w(px(510.))
            .child(editor.clone())
    });
}

struct Editor {
    name: Entity<InputState>,
    value: Entity<InputState>,
    group: Entity<InputState>,
    kind: usize,
    side: Side,
    error: Option<String>,
    epoch: u64,
}

const KINDS: [(&str, &str); 5] = [
    ("Header", "Header name, e.g. Content-Type"),
    ("Regex", "Pattern on the raw message, e.g. id=(\\d+)"),
    ("JSON", "JSON pointer, e.g. /user/name"),
    ("Parameter", "URL query parameter, e.g. page"),
    ("Cookie", "Cookie name, e.g. session"),
];

impl Editor {
    fn save(&self, cx: &mut Context<Self>) -> Result<(), String> {
        let state = AppState::global(cx);
        if state.read(cx).project_epoch != self.epoch {
            return Err("The project changed. Reopen this dialog.".into());
        }
        let mut layout = state.read(cx).columns.layout.clone();
        let name = self.name.read(cx).value().trim().to_string();
        let value = self.value.read(cx).value().to_string();
        if value.is_empty() || name.is_empty() {
            return Err("Enter a name and extraction value.".into());
        }
        if layout.custom.iter().any(|c| c.name == name) || COLUMNS.iter().any(|c| c.name() == name)
        {
            return Err("Choose a unique column name.".into());
        }
        let side = self.side;
        let extract = match self.kind {
            0 => Extract::Header { side, name: value },
            1 => {
                let group = self.group.read(cx).value();
                Extract::Regex {
                    side,
                    pattern: value,
                    group: if group.is_empty() {
                        0
                    } else {
                        group.parse().map_err(|_| "Enter a capture group number.")?
                    },
                }
            }
            2 => Extract::Json {
                side,
                pointer: value,
            },
            3 => Extract::QueryParam { name: value },
            _ => Extract::Cookie { side, name: value },
        };
        layout.custom.push(Column { name, extract });
        state.update(cx, |s, cx| s.change_columns(layout, cx))
    }
}
impl Render for Editor {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .gap_3()
            .child(Input::new(&self.name))
            .child(
                h_flex()
                    .gap_1()
                    .children(KINDS.iter().enumerate().map(|(i, (label, _))| {
                        Button::new(("extract", i))
                            .small()
                            .when(i != self.kind, |b| b.outline())
                            .when(i == self.kind, |b| b.primary())
                            .label(*label)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.kind = i;
                                this.error = None;
                                cx.notify();
                            }))
                    })),
            )
            .when(self.kind != 3, |this| {
                this.child(
                    h_flex().gap_1().children(
                        [Side::Request, Side::Response]
                            .into_iter()
                            .enumerate()
                            .map(|(i, side)| {
                                Button::new(("side", i))
                                    .small()
                                    .when(self.side != side, |b| b.outline())
                                    .when(self.side == side, |b| b.primary())
                                    .label(format!("{side:?}"))
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.side = side;
                                        cx.notify();
                                    }))
                            }),
                    ),
                )
            })
            .child(
                div()
                    .text_xs()
                    .text_color(cx.theme().muted_foreground)
                    .child(KINDS[self.kind].1),
            )
            .child(Input::new(&self.value))
            .when(self.kind == 1, |this| this.child(Input::new(&self.group)))
            .when_some(self.error.clone(), |this, e| {
                this.child(inline_message(MessageKind::Error, e, cx))
            })
            .child(
                h_flex()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("cancel")
                            .ghost()
                            .label("Cancel")
                            .on_click(|_, w, cx| w.close_dialog(cx)),
                    )
                    .child(
                        Button::new("add")
                            .primary()
                            .label("Add column")
                            .on_click(cx.listener(|this, _, window, cx| match this.save(cx) {
                                Ok(()) => window.close_dialog(cx),
                                Err(e) => {
                                    this.error = Some(e);
                                    cx.notify();
                                }
                            })),
                    ),
            )
    }
}
