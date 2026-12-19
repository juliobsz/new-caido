//! Files: built-in and imported wordlists shared by every project, with
//! import, rename, delete and a preview with the line count.

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants};
use gpui_kit::component::input::{Editor, EditorState, Input, InputEvent, InputState};
use gpui_kit::component::list::ListItem;
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme, Disableable, Icon, Sizable, StyledExt, WindowExt, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use workbench_core::tools::files::FileId;

use super::PageId;
use crate::state::AppState;
use crate::state::files::{PREVIEW_BYTES, file_name};
use crate::widgets::{MessageKind, empty_state, format_bytes, inline_message, page_header};

pub fn build(_: PageId, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| FilesPage::new(window, cx)).into()
}

pub struct FilesPage {
    state: Entity<AppState>,
    preview: Entity<EditorState>,
    pub(crate) rename: Entity<InputState>,
    renaming: bool,
    seen_preview: Option<(FileId, usize)>,
    _subscriptions: Vec<Subscription>,
}

impl FilesPage {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        state.update(cx, |s, cx| s.ensure_files_loaded(cx));
        let preview = cx.new(|cx| {
            EditorState::new(window, cx)
                .language("text")
                .line_number(true)
                .soft_wrap(false)
        });
        let rename = cx.new(|cx| InputState::new(window, cx).placeholder("new-name.txt"));
        let subscriptions = vec![
            cx.observe(&state, |_, _, cx| cx.notify()),
            cx.subscribe_in(&rename, window, |this, _, event: &InputEvent, _, cx| {
                if let InputEvent::PressEnter { .. } = event {
                    this.submit_rename(cx);
                }
            }),
        ];
        Self {
            state,
            preview,
            rename,
            renaming: false,
            seen_preview: None,
            _subscriptions: subscriptions,
        }
    }

    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let preview = self.state.read(cx).files.preview.clone();
        let key = preview.as_ref().map(|p| (p.id.clone(), p.text.len()));
        if key != self.seen_preview {
            self.seen_preview = key;
            let text = preview.map(|p| p.text).unwrap_or_default();
            self.preview
                .update(cx, |input, cx| input.set_value(text, window, cx));
        }
    }

    fn start_rename(&mut self, id: &FileId, window: &mut Window, cx: &mut Context<Self>) {
        let name = file_name(id);
        self.rename
            .update(cx, |input, cx| input.set_value(name, window, cx));
        self.renaming = true;
        cx.notify();
    }

    fn submit_rename(&mut self, cx: &mut Context<Self>) {
        let Some(id) = self.state.read(cx).files.selected.clone() else {
            return;
        };
        let name = self.rename.read(cx).value().to_string();
        self.renaming = false;
        self.state.update(cx, |s, cx| s.rename_file(&id, &name, cx));
    }

    fn confirm_delete(&self, id: FileId, window: &mut Window, cx: &mut Context<Self>) {
        let state = self.state.clone();
        let name = file_name(&id);
        window.open_alert_dialog(cx, move |alert, _, _| {
            let state = state.clone();
            let id = id.clone();
            alert
                .title(format!("Delete {name}?"))
                .description(
                    "The imported copy is removed. The original file you imported is not touched.",
                )
                .show_cancel(true)
                .ok_text("Delete")
                .ok_variant(ButtonVariant::Danger)
                .cancel_text("Cancel")
                .on_ok(move |_, _, cx| {
                    state.update(cx, |s, cx| s.delete_file(&id, cx));
                    true
                })
        });
    }

    fn render_list(&self, cx: &mut Context<Self>) -> Div {
        let state = self.state.read(cx);
        let files = state.files.files.clone();
        let selected = state.files.selected.clone();
        let loading = state.files.loading;
        let picking = state.files.picking;
        let theme = cx.theme();
        let mut builtins = v_flex().gap_0p5();
        let mut imported = v_flex().gap_0p5();
        let mut imported_count = 0;
        for (i, info) in files.iter().enumerate() {
            let id = info.id.clone();
            let builtin = matches!(id, FileId::Builtin(_));
            let row = ListItem::new(("file-row", i))
                .selected(selected.as_ref() == Some(&id))
                .child(
                    h_flex()
                        .gap_2()
                        .child(
                            Icon::new(if builtin {
                                IconName::Hash
                            } else {
                                IconName::FileText
                            })
                            .small()
                            .text_color(theme.muted_foreground),
                        )
                        .child(
                            v_flex()
                                .flex_1()
                                .min_w_0()
                                .child(div().text_sm().truncate().child(file_name(&id)))
                                .child(div().text_xs().text_color(theme.muted_foreground).child(
                                    format!("{} lines · {}", info.lines, format_bytes(info.size)),
                                )),
                        ),
                )
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.renaming = false;
                    let id = id.clone();
                    this.state.update(cx, |s, cx| s.select_file(id, cx));
                }));
            if builtin {
                builtins = builtins.child(row);
            } else {
                imported_count += 1;
                imported = imported.child(row);
            }
        }
        let heading = |label: &'static str| {
            div()
                .px_2()
                .pt_3()
                .pb_1()
                .text_xs()
                .font_medium()
                .text_color(cx.theme().muted_foreground)
                .child(label)
        };
        v_flex()
            .w(px(300.))
            .h_full()
            .flex_shrink_0()
            .border_r_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .child(
                h_flex()
                    .gap_2()
                    .p_3()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        Button::new("files-import")
                            .primary()
                            .small()
                            .flex_1()
                            .icon(Icon::new(IconName::FileUp))
                            .label("Import files…")
                            .disabled(picking)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.prompt_import_file(cx));
                            })),
                    )
                    .child(
                        Button::new("files-reload")
                            .ghost()
                            .small()
                            .icon(Icon::new(IconName::RefreshCw))
                            .tooltip("Rescan the wordlists folder")
                            .loading(loading)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.load_files(cx));
                            })),
                    ),
            )
            .child(
                div()
                    .id("files-list")
                    .flex_1()
                    .overflow_y_scroll()
                    .px_2()
                    .pb_2()
                    .child(heading("Built-in"))
                    .child(builtins)
                    .child(heading("Imported"))
                    .when(imported_count == 0, |this| {
                        this.child(
                            div()
                                .px_2()
                                .text_xs()
                                .text_color(theme.muted_foreground)
                                .child("No imported files. Import wordlists to use them in the fuzzer and discovery tools."),
                        )
                    })
                    .child(imported),
            )
    }

    fn render_detail(&self, cx: &mut Context<Self>) -> AnyElement {
        let state = self.state.read(cx);
        let Some(id) = state.files.selected.clone() else {
            return empty_state(
                IconName::FolderOpen,
                "No file selected",
                "Pick a wordlist on the left to preview it.",
                cx,
            )
            .into_any_element();
        };
        let info = state.files.files.iter().find(|f| f.id == id).cloned();
        let preview = state.files.preview.clone();
        let builtin = matches!(id, FileId::Builtin(_));
        let theme = cx.theme();
        let id_rename = id.clone();
        let id_delete = id.clone();
        v_flex()
            .size_full()
            .min_w_0()
            .child(
                h_flex()
                    .gap_3()
                    .px_4()
                    .py_3()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(
                                        div()
                                            .text_base()
                                            .font_semibold()
                                            .truncate()
                                            .child(file_name(&id)),
                                    )
                                    .child(if builtin {
                                        Tag::secondary().xsmall().child("Built-in · read-only")
                                    } else {
                                        Tag::info().xsmall().child("Imported")
                                    }),
                            )
                            .when_some(info, |this, info| {
                                this.child(
                                    div().text_xs().text_color(theme.muted_foreground).child(
                                        format!(
                                            "{} lines · {}",
                                            info.lines,
                                            format_bytes(info.size)
                                        ),
                                    ),
                                )
                            }),
                    )
                    .when(self.renaming, |this| {
                        this.child(div().w(px(220.)).child(Input::new(&self.rename).small()))
                            .child(
                                Button::new("file-rename-save")
                                    .primary()
                                    .small()
                                    .label("Rename")
                                    .on_click(cx.listener(|this, _, _, cx| this.submit_rename(cx))),
                            )
                            .child(
                                Button::new("file-rename-cancel")
                                    .ghost()
                                    .small()
                                    .label("Cancel")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.renaming = false;
                                        cx.notify();
                                    })),
                            )
                    })
                    .when(!self.renaming, |this| {
                        this.child(
                            Button::new("file-rename")
                                .outline()
                                .small()
                                .icon(Icon::new(IconName::Pencil))
                                .label("Rename")
                                .disabled(builtin)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.start_rename(&id_rename, window, cx)
                                })),
                        )
                        .child(
                            Button::new("file-delete")
                                .outline()
                                .small()
                                .icon(Icon::new(IconName::Trash))
                                .label("Delete")
                                .disabled(builtin)
                                .on_click(cx.listener(move |this, _, window, cx| {
                                    this.confirm_delete(id_delete.clone(), window, cx)
                                })),
                        )
                    }),
            )
            .child(match preview {
                Some(p) => v_flex()
                    .flex_1()
                    .min_h_0()
                    .child(
                        div().flex_1().min_h_0().child(
                            Editor::new(&self.preview)
                                .h_full()
                                .readonly(true)
                                .bordered(false),
                        ),
                    )
                    .when(p.truncated, |this| {
                        this.child(div().p_2().child(inline_message(
                            MessageKind::Info,
                            format!(
                                "Showing the first {} of the file.",
                                format_bytes(PREVIEW_BYTES)
                            ),
                            cx,
                        )))
                    })
                    .into_any_element(),
                None => div()
                    .flex_1()
                    .child(empty_state(IconName::FileText, "Loading preview…", "", cx))
                    .into_any_element(),
            })
            .into_any_element()
    }
}

impl Render for FilesPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync(window, cx);
        let meta = PageId::Files.meta();
        let error = self.state.read(cx).files.error.clone();
        v_flex()
            .size_full()
            .child(page_header(meta.icon, meta.title, meta.summary, cx))
            .when_some(error, |this, e| {
                this.child(div().p_2().child(inline_message(MessageKind::Error, e, cx)))
            })
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(self.render_list(cx))
                    .child(
                        div()
                            .flex_1()
                            .h_full()
                            .min_w_0()
                            .child(self.render_detail(cx)),
                    ),
            )
    }
}
