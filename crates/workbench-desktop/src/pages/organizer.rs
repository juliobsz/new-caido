//! Named collections, independent item notes and exchange detail.
use super::{
    PageId,
    history::inspect::{Results, ensure_traffic, traffic_error},
};
use crate::{
    state::AppState,
    widgets::{empty_state, page_header},
};
use gpui_kit::assets::IconName;
use gpui_kit::component::{
    ActiveTheme, Disableable, Icon, Sizable, StyledExt, WindowExt,
    button::{Button, ButtonVariants},
    h_flex,
    input::{Input, InputEvent, InputState},
    v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use workbench_core::ExchangeId;

pub fn build(_: PageId, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx: &mut Context<OrganizerPage>| {
        let state = AppState::global(cx);
        let note = cx.new(|cx| InputState::new(window, cx).placeholder("Add a collection note…"));
        let events = vec![
            cx.observe(&state, |_, _, cx| cx.notify()),
            cx.subscribe(&note, |this, _, e: &InputEvent, cx| {
                if matches!(e, InputEvent::PressEnter { .. }) {
                    this.save_note(cx);
                }
            }),
        ];
        OrganizerPage {
            _events: events,
            state,
            note,
            results: Results::new(false, window, cx),
            seen: None,
            note_key: None,
        }
    })
    .into()
}
pub struct OrganizerPage {
    state: Entity<AppState>,
    pub(crate) note: Entity<InputState>,
    pub(crate) results: Results,
    seen: Option<(u64, usize, u64, u64)>,
    note_key: Option<(usize, ExchangeId)>,
    _events: Vec<Subscription>,
}
pub(crate) fn add_dialog(id: ExchangeId, window: &mut Window, cx: &mut App) {
    collection_dialog(None, Some(id), window, cx);
}
fn collection_dialog(
    edit: Option<usize>,
    add: Option<ExchangeId>,
    window: &mut Window,
    cx: &mut App,
) {
    let state = AppState::global(cx);
    let s = state.read(cx);
    let epoch = s.project_epoch;
    let value = edit
        .and_then(|i| s.organizer.collections.get(i))
        .map(|c| c.name.clone())
        .unwrap_or_default();
    let name = cx.new(|cx| {
        InputState::new(window, cx)
            .default_value(value)
            .placeholder("Collection name")
    });
    name.update(cx, |i, cx| i.focus(window, cx));
    window.open_dialog(cx, move |dialog, _, cx| {
        let title = if edit.is_some() {
            "Rename collection"
        } else if add.is_some() {
            "Add to collection"
        } else {
            "New collection"
        };
        let mut content = v_flex().gap_3();
        if let Some(id) = add {
            let list = &state.read(cx).organizer.collections;
            if !list.is_empty() {
                content = content
                    .child(
                        v_flex()
                            .id("collections")
                            .max_h(px(240.))
                            .overflow_y_scroll()
                            .gap_1()
                            .children(list.iter().enumerate().map(|(i, c)| {
                                let state = state.clone();
                                Button::new(("collection", i))
                                    .flex_shrink_0()
                                    .outline()
                                    .label(c.name.clone())
                                    .disabled(c.items.iter().any(|it| it.id == id.as_i64()))
                                    .on_click(move |_, window, cx| {
                                        state.update(cx, |s, cx| {
                                            if epoch == s.project_epoch {
                                                s.add_to_collection(i, id, cx);
                                            }
                                        });
                                        window.close_dialog(cx);
                                    })
                            })),
                    )
                    .child(
                        div()
                            .text_xs()
                            .text_color(cx.theme().muted_foreground)
                            .child("Or create a collection"),
                    );
            }
        }
        let input = name.clone();
        let state = state.clone();
        dialog
            .title(title)
            .w(px(420.))
            .child(content.child(Input::new(&name)))
            .footer(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("cancel")
                            .ghost()
                            .label("Cancel")
                            .on_click(|_, w, cx| w.close_dialog(cx)),
                    )
                    .child(
                        Button::new("save-collection")
                            .primary()
                            .label(if edit.is_some() {
                                "Rename"
                            } else if add.is_some() {
                                "Create and add"
                            } else {
                                "Create"
                            })
                            .on_click(move |_, w, cx| {
                                let name = input.read(cx).value();
                                if state.update(cx, |s, cx| {
                                    if epoch != s.project_epoch {
                                        return true;
                                    }
                                    if !s.edit_collection(edit, &name, cx) {
                                        return false;
                                    }
                                    if let Some(id) = add {
                                        s.add_to_collection(s.organizer.selected, id, cx);
                                    }
                                    true
                                }) {
                                    w.close_dialog(cx);
                                }
                            }),
                    ),
            )
    });
}

fn delete_dialog(index: usize, window: &mut Window, cx: &mut App) {
    let state = AppState::global(cx);
    let epoch = state.read(cx).project_epoch;
    let name = state.read(cx).organizer.collections[index].name.clone();
    window.open_dialog(cx, move |dialog, _, _| {
        let state = state.clone();
        dialog
            .title("Delete collection?")
            .child(format!(
                "“{name}” and its notes will be deleted. The exchanges stay in History."
            ))
            .footer(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("cancel")
                            .ghost()
                            .label("Cancel")
                            .on_click(|_, w, cx| w.close_dialog(cx)),
                    )
                    .child(
                        Button::new("delete")
                            .danger()
                            .label("Delete collection")
                            .on_click(move |_, w, cx| {
                                state.update(cx, |s, cx| {
                                    if s.project_epoch == epoch
                                        && index < s.organizer.collections.len()
                                    {
                                        s.organizer.collections.remove(index);
                                        s.organizer.selected = index
                                            .min(s.organizer.collections.len().saturating_sub(1));
                                        s.save_organizer(cx);
                                    }
                                });
                                w.close_dialog(cx);
                            }),
                    ),
            )
    });
}
impl OrganizerPage {
    pub(crate) fn save_note(&self, cx: &mut Context<Self>) {
        let Some((i, id)) = self.note_key else { return };
        let text = self.note.read(cx).value().to_string();
        self.state.update(cx, |s, cx| {
            if let Some(item) = s
                .organizer
                .collections
                .get_mut(i)
                .and_then(|c| c.items.iter_mut().find(|it| it.id == id.as_i64()))
            {
                item.note = text;
                s.save_organizer(cx);
                s.toast(
                    crate::state::ToastLevel::Success,
                    "Collection note saved.",
                    cx,
                );
            }
        });
    }
}
impl Render for OrganizerPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        ensure_traffic(&self.state, cx);
        let state = self.state.read(cx);
        let i = state.organizer.selected;
        let key = (
            state.project_epoch,
            i,
            state.organizer.revision,
            state.traffic.revision,
        );
        if self.seen != Some(key) {
            let reset = self.seen.is_none_or(|old| old.0 != key.0 || old.1 != i);
            if reset {
                self.note_key = None;
            }
            self.seen = Some(key);
            let mut rows = Vec::new();
            if let Some(c) = state.organizer.collections.get(i) {
                let lookup: std::collections::HashMap<_, _> = state
                    .traffic
                    .rows
                    .iter()
                    .map(|r| (r.id.as_i64(), r))
                    .collect();
                rows = c
                    .items
                    .iter()
                    .filter_map(|it| lookup.get(&it.id).map(|r| (*r).clone()))
                    .collect();
            }
            self.results.set(rows, reset, cx);
        }
        let selected = self.results.inspector.id(cx).map(|id| (i, id));
        if self.note_key != selected {
            self.note_key = selected;
            let value = selected
                .and_then(|(_, id)| {
                    self.state
                        .read(cx)
                        .organizer
                        .collections
                        .get(i)?
                        .items
                        .iter()
                        .find(|it| it.id == id.as_i64())
                })
                .map(|it| it.note.clone())
                .unwrap_or_default();
            self.note
                .update(cx, |input, cx| input.set_value(value, window, cx));
        }
        let state = self.state.read(cx);
        let meta = PageId::Organizer.meta();
        let border = cx.theme().border;
        let muted = cx.theme().muted_foreground;
        let page = v_flex()
            .size_full()
            .bg(cx.theme().background)
            .child(
                page_header(meta.icon, meta.title, meta.summary, cx).child(
                    Button::new("new")
                        .small()
                        .primary()
                        .label("New collection")
                        .disabled(!state.project_open() || state.target_loading)
                        .on_click(|_, window, cx| collection_dialog(None, None, window, cx)),
                ),
            )
            .children(traffic_error(&self.state, cx));
        let list = &state.organizer.collections;
        let Some(current) = list.get(i) else {
            let (title, hint) = if !state.project_open() {
                ("No project open", "Open a project to see its collections.")
            } else if state.target_loading {
                ("Loading collections…", "Reading project notes.")
            } else {
                (
                    "No collections yet",
                    "Right-click an exchange in History or Sitemap and choose “Add to collection…” to save it here.",
                )
            };
            return page.child(
                div()
                    .flex_1()
                    .child(empty_state(meta.icon, title, hint, cx)),
            );
        };
        let sidebar = v_flex()
            .id("collection-list")
            .w(px(216.))
            .h_full()
            .p_2()
            .gap_1()
            .border_r_1()
            .border_color(border)
            .overflow_y_scroll()
            .children(list.iter().enumerate().map(|(ix, c)| {
                h_flex()
                    .id(("folder", ix))
                    .flex_shrink_0()
                    .px_2()
                    .h_8()
                    .gap_2()
                    .rounded_md()
                    .cursor_pointer()
                    .text_sm()
                    .when(ix == i, |d| d.bg(cx.theme().accent))
                    .hover(|d| d.bg(cx.theme().accent))
                    .child(Icon::new(IconName::FolderOpen).small())
                    .child(div().flex_1().truncate().child(c.name.clone()))
                    .child(
                        div()
                            .text_xs()
                            .text_color(muted)
                            .child(c.items.len().to_string()),
                    )
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.state.update(cx, |s, cx| {
                            s.organizer.selected = ix;
                            cx.notify();
                        })
                    }))
            }));
        let panel = v_flex().flex_1().min_w_0().h_full().child(
            h_flex()
                .h_10()
                .px_3()
                .gap_2()
                .border_b_1()
                .border_color(border)
                .child(
                    div()
                        .flex_1()
                        .truncate()
                        .font_semibold()
                        .text_sm()
                        .child(current.name.clone()),
                )
                .child(
                    Button::new("rename")
                        .small()
                        .ghost()
                        .label("Rename")
                        .on_click(move |_, w, cx| collection_dialog(Some(i), None, w, cx)),
                )
                .child(
                    Button::new("remove")
                        .small()
                        .ghost()
                        .icon(Icon::new(IconName::Trash))
                        .tooltip("Delete collection")
                        .on_click(move |_, w, cx| delete_dialog(i, w, cx)),
                ),
        );
        let panel = if current.items.is_empty() {
            panel.child(div().flex_1().child(empty_state(
                meta.icon,
                "Empty collection",
                "Right-click an exchange and choose “Add to collection…” to save it here.",
                cx,
            )))
        } else {
            panel
                .child(
                    h_flex()
                        .gap_2()
                        .px_3()
                        .py_2()
                        .child(
                            div()
                                .flex_1()
                                .child(Input::new(&self.note).small().disabled(selected.is_none())),
                        )
                        .child(
                            Button::new("save-note")
                                .small()
                                .outline()
                                .label("Save note")
                                .disabled(selected.is_none())
                                .on_click(cx.listener(|this, _, _, cx| this.save_note(cx))),
                        )
                        .child(
                            Button::new("remove-item")
                                .small()
                                .ghost()
                                .label("Remove item")
                                .disabled(selected.is_none())
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    if let Some((_, id)) = selected {
                                        this.state.update(cx, |s, cx| {
                                            s.organizer.collections[i]
                                                .items
                                                .retain(|it| it.id != id.as_i64());
                                            s.save_organizer(cx);
                                        });
                                    }
                                })),
                        ),
                )
                .child(self.results.render(window, cx))
        };
        page.child(h_flex().flex_1().min_h_0().child(sidebar).child(panel))
    }
}
