//! The session list: every session of the project grouped by collection,
//! with menus to rename, duplicate, move and delete.

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::menu::{DropdownMenu, PopupMenu, PopupMenuItem};
use gpui_kit::component::sidebar::{
    Sidebar, SidebarCollapsible, SidebarGroup, SidebarHeader, SidebarMenu, SidebarMenuItem,
};
use gpui_kit::component::{ActiveTheme, Disableable, Icon, Sizable, StyledExt, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::ReplayPage;
use super::dialogs::prompt_name;
use crate::state::AppState;
use crate::widgets::{status_color_name, text_color};

/// Items acting on session `id`, appended to `menu`.
pub(super) fn session_menu(
    menu: PopupMenu,
    state: &Entity<AppState>,
    id: &str,
    cx: &App,
) -> PopupMenu {
    let s = facts(state.read(cx), id);
    let mut menu = menu
        .item({
            let (state, id, name) = (state.clone(), id.to_string(), s.name.clone());
            PopupMenuItem::new("Rename…").on_click(move |_, window, cx| {
                let (state, id) = (state.clone(), id.clone());
                prompt_name(
                    window,
                    cx,
                    "Rename session",
                    &name,
                    "Rename",
                    move |text, _, cx| {
                        state.update(cx, |s, cx| s.replay_rename(&id, &text, cx));
                        !text.trim().is_empty()
                    },
                );
            })
        })
        .item({
            let (state, id) = (state.clone(), id.to_string());
            PopupMenuItem::new("Duplicate").on_click(move |_, _, cx| {
                state.update(cx, |s, cx| {
                    s.replay_duplicate(&id, cx);
                });
            })
        })
        .item({
            let (state, id) = (state.clone(), id.to_string());
            PopupMenuItem::new("Copy as cURL")
                .on_click(move |_, _, cx| state.update(cx, |s, cx| s.replay_copy_curl(&id, cx)))
        });
    if s.open {
        let (state, id) = (state.clone(), id.to_string());
        menu = menu.item(
            PopupMenuItem::new("Close tab")
                .on_click(move |_, _, cx| state.update(cx, |s, cx| s.replay_close_tab(&id, cx))),
        );
    }
    menu = menu.separator().label("Move to");
    for (cid, cname) in std::iter::once((None, "Unsorted".to_string())).chain(
        s.collections
            .iter()
            .map(|(i, n)| (Some(i.clone()), n.clone())),
    ) {
        let (state, id) = (state.clone(), id.to_string());
        let checked = s.collection == cid;
        menu = menu.item(
            PopupMenuItem::new(cname)
                .checked(checked)
                .on_click(move |_, _, cx| {
                    state.update(cx, |s, cx| {
                        s.replay_move_to_collection(&id, cid.as_deref(), cx)
                    })
                }),
        );
    }
    {
        let state = state.clone();
        let id = id.to_string();
        menu = menu.item(
            PopupMenuItem::new("New collection…").on_click(move |_, window, cx| {
                let (state, id) = (state.clone(), id.clone());
                prompt_name(
                    window,
                    cx,
                    "New collection",
                    "",
                    "Create",
                    move |text, _, cx| {
                        state.update(cx, |s, cx| {
                            let c = s.replay_new_collection(&text, cx);
                            s.replay_move_to_collection(&id, Some(&c), cx);
                        });
                        true
                    },
                );
            }),
        );
    }
    let (state, id) = (state.clone(), id.to_string());
    menu.separator().item(
        PopupMenuItem::new("Delete session")
            .danger()
            .on_click(move |_, _, cx| state.update(cx, |s, cx| s.replay_delete(&id, cx))),
    )
}

/// What a session menu needs, read up front.
struct MenuFacts {
    name: String,
    open: bool,
    collection: Option<String>,
    collections: Vec<(String, String)>,
}

fn facts(state: &AppState, id: &str) -> MenuFacts {
    let replay = &state.replay;
    let session = replay.session(id);
    MenuFacts {
        name: session.map(|s| s.name.clone()).unwrap_or_default(),
        open: replay.workspace.open.iter().any(|o| o == id),
        collection: session.and_then(|s| s.collection.clone()),
        collections: replay
            .workspace
            .collections
            .iter()
            .map(|c| (c.id.clone(), c.name.clone()))
            .collect(),
    }
}

fn collection_menu(menu: PopupMenu, state: &Entity<AppState>, id: &str, name: &str) -> PopupMenu {
    let rename = {
        let (state, id, name) = (state.clone(), id.to_string(), name.to_string());
        PopupMenuItem::new("Rename collection…").on_click(move |_, window, cx| {
            let (state, id) = (state.clone(), id.clone());
            prompt_name(
                window,
                cx,
                "Rename collection",
                &name,
                "Rename",
                move |text, _, cx| {
                    state.update(cx, |s, cx| s.replay_rename_collection(&id, &text, cx));
                    !text.trim().is_empty()
                },
            );
        })
    };
    let (state, id) = (state.clone(), id.to_string());
    menu.item(rename).item(
        PopupMenuItem::new("Delete collection (keeps sessions)")
            .danger()
            .on_click(move |_, _, cx| {
                state.update(cx, |s, cx| s.replay_delete_collection(&id, cx))
            }),
    )
}

/// A collection (`None`: unsorted) and its session items.
type Group = (Option<(String, String)>, Vec<SidebarMenuItem>);

pub(super) fn render_list(state: &Entity<AppState>, cx: &mut Context<ReplayPage>) -> AnyElement {
    let app = state.read(cx);
    let replay = &app.replay;
    let active = replay.workspace.active.clone();
    let open = app.project_open();
    let theme = cx.theme();
    let muted_fg = theme.muted_foreground;
    let mut groups: Vec<Group> = Vec::new();
    let collections: Vec<Option<(String, String)>> = std::iter::once(None)
        .chain(
            replay
                .workspace
                .collections
                .iter()
                .map(|c| Some((c.id.clone(), c.name.clone()))),
        )
        .collect();
    for collection in collections {
        let cid = collection.as_ref().map(|(id, _)| id.clone());
        let items: Vec<SidebarMenuItem> = replay
            .sessions
            .iter()
            .filter(|s| s.collection == cid)
            .map(|s| {
                let id = s.id.clone();
                let status = s.history.last().and_then(|e| e.outcome.status());
                let failed = s
                    .history
                    .last()
                    .is_some_and(|e| e.outcome.status().is_none());
                let sending = replay.is_sending(&s.id);
                let (state_click, state_menu, id_click, id_menu) =
                    (state.clone(), state.clone(), id.clone(), id.clone());
                SidebarMenuItem::new(s.name.clone())
                    .active(active.as_deref() == Some(id.as_str()))
                    .when(sending || status.is_some() || failed, |item| {
                        item.suffix(move |_, cx| {
                            let (label, color) = if sending {
                                ("…".to_string(), cx.theme().muted_foreground)
                            } else if let Some(status) = status {
                                (
                                    status.to_string(),
                                    text_color(status_color_name(Some(status)), cx),
                                )
                            } else {
                                ("ERR".to_string(), cx.theme().danger)
                            };
                            div()
                                .text_xs()
                                .font_family(cx.theme().mono_font_family.clone())
                                .text_color(color)
                                .child(label)
                        })
                    })
                    .on_click(move |_, _, cx| {
                        state_click.update(cx, |s, cx| s.replay_activate(&id_click, cx))
                    })
                    .context_menu(move |menu, _, cx| session_menu(menu, &state_menu, &id_menu, cx))
            })
            .collect();
        if cid.is_none() && items.is_empty() && !replay.workspace.collections.is_empty() {
            continue;
        }
        groups.push((collection, items));
    }
    let total = replay.sessions.len();
    let header = SidebarHeader::new().child(
        h_flex()
            .w_full()
            .gap_1()
            .child(
                div()
                    .flex_1()
                    .text_xs()
                    .font_semibold()
                    .text_color(muted_fg)
                    .child(format!("SESSIONS  {total}")),
            )
            .child(
                Button::new("list-new-collection")
                    .xsmall()
                    .ghost()
                    .icon(Icon::new(gpui_kit::assets::IconName::FolderOpen))
                    .tooltip("New collection")
                    .disabled(!open)
                    .on_click({
                        let state = state.clone();
                        move |_, window, cx| {
                            let state = state.clone();
                            prompt_name(
                                window,
                                cx,
                                "New collection",
                                "",
                                "Create",
                                move |text, _, cx| {
                                    state.update(cx, |s, cx| {
                                        s.replay_new_collection(&text, cx);
                                    });
                                    true
                                },
                            );
                        }
                    }),
            )
            .child(
                Button::new("list-new-session")
                    .xsmall()
                    .ghost()
                    .icon(Icon::new(gpui_kit::assets::IconName::Plus))
                    .tooltip("New session")
                    .disabled(!open)
                    .on_click({
                        let state = state.clone();
                        move |_, _, cx| {
                            state.update(cx, |s, cx| {
                                s.replay_new_session(cx);
                            });
                        }
                    }),
            ),
    );
    if total == 0 && replay.workspace.collections.is_empty() {
        return v_flex()
            .w(px(232.))
            .flex_shrink_0()
            .h_full()
            .border_r_1()
            .border_color(theme.border)
            .bg(theme.sidebar)
            .child(div().px_2().pt(px(6.)).child(header))
            .child(
                div()
                    .px_4()
                    .py_2()
                    .text_xs()
                    .text_color(muted_fg)
                    .child(if open {
                        "Sessions you create, import or send from HTTP History are listed here."
                    } else {
                        "Open a project to see its sessions."
                    }),
            )
            .into_any_element();
    }
    Sidebar::new("replay-sessions")
        .collapsible(SidebarCollapsible::None)
        .w(px(232.))
        .flex_shrink_0()
        .header(header)
        .children(groups.into_iter().map(|(collection, items)| {
            let label = collection
                .as_ref()
                .map_or("Unsorted".to_string(), |(_, n)| n.clone());
            let count = items.len();
            let mut group = SidebarGroup::new(label);
            if let Some((cid, name)) = collection {
                let state = state.clone();
                group = group.suffix(move |_, _| {
                    let (state, cid, name) = (state.clone(), cid.clone(), name.clone());
                    Button::new(SharedString::from(format!("collection-menu-{cid}")))
                        .xsmall()
                        .ghost()
                        .icon(Icon::new(gpui_kit::assets::IconName::Ellipsis))
                        .dropdown_menu(move |menu, _, _| collection_menu(menu, &state, &cid, &name))
                });
            } else if count == 0 {
                group = group.suffix(|_, cx| {
                    div()
                        .text_xs()
                        .text_color(cx.theme().muted_foreground)
                        .child("empty")
                });
            }
            group.child(SidebarMenu::new().children(items))
        }))
        .into_any_element()
}
