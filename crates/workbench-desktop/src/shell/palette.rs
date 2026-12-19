//! Command palette (Cmd/Ctrl+K): every page and every global action.

use std::rc::Rc;

use gpui_kit::component::command::{Command, CommandGroup, CommandItem, CommandState};
use gpui_kit::component::{Icon, IndexPath, Sizable, WindowExt};
use gpui_kit::prelude::*;
use gpui_kit::*;

use super::theme;
use crate::pages::PAGES;
use crate::state::AppState;

type Run = Rc<dyn Fn(&mut Window, &mut App)>;

/// One palette command.
pub struct Entry {
    pub label: SharedString,
    pub icon: gpui_kit::assets::IconName,
    pub keywords: Vec<SharedString>,
    pub run: Run,
}

/// A titled list of commands.
pub struct Group {
    pub label: &'static str,
    pub entries: Vec<Entry>,
}

fn action(
    label: &'static str,
    icon: gpui_kit::assets::IconName,
    keywords: &[&'static str],
    run: impl Fn(&mut AppState, &mut Context<AppState>) + 'static,
) -> Entry {
    Entry {
        label: label.into(),
        icon,
        keywords: keywords.iter().map(|k| SharedString::from(*k)).collect(),
        run: Rc::new(move |_, cx| {
            AppState::global(cx).update(cx, |state, cx| run(state, cx));
        }),
    }
}

/// The palette's commands, in display order.
pub fn groups() -> Vec<Group> {
    use gpui_kit::assets::IconName;
    let pages = PAGES
        .iter()
        .map(|meta| {
            let id = meta.id;
            Entry {
                label: format!("Go to {}", meta.title).into(),
                icon: meta.icon,
                keywords: vec![meta.summary.into(), meta.group.label().into()],
                run: Rc::new(move |_, cx| {
                    AppState::global(cx).update(cx, |state, cx| state.navigate(id, cx));
                }),
            }
        })
        .collect();
    let actions = vec![
        action("New project…", IconName::Plus, &["create"], |s, cx| {
            s.prompt_new_project(cx)
        }),
        action(
            "Open project…",
            IconName::FolderOpen,
            &["load"],
            |s, cx| s.prompt_open_project(cx),
        ),
        action("Close project", IconName::X, &[], |s, cx| {
            s.close_project(cx)
        }),
        action(
            "Back up project…",
            IconName::Archive,
            &["backup", "copy"],
            |s, cx| s.prompt_backup(cx),
        ),
        action(
            "Restore backup…",
            IconName::ArchiveRestore,
            &["restore"],
            |s, cx| s.prompt_restore(cx),
        ),
        action(
            "Start or stop the proxy",
            IconName::Radio,
            &["capture", "listener", "toggle"],
            |s, cx| s.toggle_capture(cx),
        ),
        Entry {
            label: "Export marked exchanges…".into(),
            icon: IconName::FileDown,
            keywords: vec!["export".into(), "json".into(), "csv".into()],
            run: Rc::new(|window, cx| {
                window.dispatch_action(Box::new(crate::pages::history::OpenExport), cx);
            }),
        },
        Entry {
            label: "Filter HTTP history".into(),
            icon: IconName::ListFilter,
            keywords: vec!["search".into(), "query".into()],
            run: Rc::new(|window, cx| {
                window.dispatch_action(Box::new(crate::pages::history::FocusFilter), cx);
            }),
        },
        Entry {
            label: "Toggle light and dark theme".into(),
            icon: IconName::Palette,
            keywords: vec!["appearance".into(), "dark".into(), "light".into()],
            run: Rc::new(|window, cx| theme::toggle(Some(window), cx)),
        },
        Entry {
            label: "Toggle sidebar".into(),
            icon: IconName::PanelLeft,
            keywords: vec!["collapse".into(), "navigation".into()],
            run: Rc::new(|window, cx| {
                window.dispatch_action(Box::new(super::ToggleSidebar), cx);
            }),
        },
    ];
    vec![
        Group {
            label: "Actions",
            entries: actions,
        },
        Group {
            label: "Pages",
            entries: pages,
        },
    ]
}

/// Commands contributed at runtime: one per command of an enabled plugin.
pub fn dynamic_groups(cx: &App) -> Vec<Group> {
    let commands = AppState::global(cx).read(cx).plugin_commands();
    if commands.is_empty() {
        return Vec::new();
    }
    let entries = commands
        .into_iter()
        .map(|(id, plugin, action)| Entry {
            label: format!("{plugin}: {action}").into(),
            icon: gpui_kit::assets::IconName::Puzzle,
            keywords: vec!["plugin".into(), id.clone().into()],
            run: Rc::new(move |_, cx| {
                let (id, action) = (id.clone(), action.clone());
                AppState::global(cx)
                    .update(cx, |state, cx| state.run_plugin_command(&id, &action, cx));
            }),
        })
        .collect();
    vec![Group {
        label: "Plugins",
        entries,
    }]
}

/// Runs the entry at `path`.
pub fn run(groups: &[Group], path: IndexPath, window: &mut Window, cx: &mut App) {
    if let Some(entry) = groups
        .get(path.section)
        .and_then(|group| group.entries.get(path.row))
    {
        (entry.run)(window, cx);
    }
}

/// Opens the palette in a dialog.
pub fn open(window: &mut Window, cx: &mut App) {
    if window.has_active_dialog(cx) {
        return;
    }
    let state = cx.new(|cx| CommandState::new(window, cx));
    let mut all = groups();
    all.extend(dynamic_groups(cx));
    let groups = Rc::new(all);
    state.update(cx, |state, cx| state.focus(window, cx));
    window.open_dialog(cx, move |dialog, _, _| {
        let groups = groups.clone();
        let mut command = Command::new(&state)
            .large()
            .bordered(false)
            .max_h(px(420.))
            .placeholder("Search pages and actions…");
        for group in groups.iter() {
            command = command.group(CommandGroup::new().label(group.label).items(
                group.entries.iter().map(|e| {
                    CommandItem::new()
                        .label(e.label.clone())
                        .icon(Icon::new(e.icon))
                        .keywords(e.keywords.clone())
                }),
            ));
        }
        let confirm_groups = groups.clone();
        dialog
            .w(px(560.))
            .p_0()
            .close_button(false)
            .child(command.on_confirm(move |path, window, cx| {
                window.close_dialog(cx);
                run(&confirm_groups, path, window, cx);
            }))
    });
}
