//! Environment: named sets of variables (tokens, IDs, hosts) that Replay
//! substitutes into `{{name}}` references when it sends.
//!
//! Left, the project's environments with the active one marked; right, the
//! selected environment's variables in an editable table (name, value,
//! secret). Secret values are masked here and in the inspector of the
//! table, but stored as written in the project.

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::checkbox::Checkbox;
use gpui_kit::component::input::{Input, InputEvent, InputState};
use gpui_kit::component::menu::PopupMenuItem;
use gpui_kit::component::sidebar::{
    Sidebar, SidebarCollapsible, SidebarGroup, SidebarHeader, SidebarMenu, SidebarMenuItem,
};
use gpui_kit::component::table::{Column, DataTable, TableDelegate, TableState};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme, Disableable, Icon, Sizable, StyledExt, WindowExt, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use workbench_core::tools::env::Variable;

use super::PageId;
use super::replay::dialogs::prompt_name;
use crate::state::AppState;
use crate::widgets::{MessageKind, empty_state, inline_message, page_header};

pub fn build(_: PageId, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| EnvironmentPage::new(window, cx)).into()
}

/// Inputs of one variable row.
#[derive(Clone)]
pub(crate) struct VariableRow {
    pub(crate) name: Entity<InputState>,
    pub(crate) value: Entity<InputState>,
    secret: bool,
}

pub(crate) struct VariablesDelegate {
    env: String,
    pub(crate) rows: Vec<VariableRow>,
}

impl TableDelegate for VariablesDelegate {
    fn columns_count(&self, _: &App) -> usize {
        4
    }

    fn rows_count(&self, _: &App) -> usize {
        self.rows.len()
    }

    fn column(&self, col_ix: usize, _: &App) -> Column {
        match col_ix {
            0 => Column::new("name", "Name").width(px(220.)),
            1 => Column::new("value", "Value").width(px(540.)),
            2 => Column::new("secret", "Secret").width(px(80.)),
            _ => Column::new("actions", "").width(px(56.)),
        }
    }

    fn render_td(
        &mut self,
        row_ix: usize,
        col_ix: usize,
        _: &mut Window,
        _: &mut Context<TableState<Self>>,
    ) -> impl IntoElement {
        let Some(row) = self.rows.get(row_ix).cloned() else {
            return div().into_any_element();
        };
        let env = self.env.clone();
        match col_ix {
            0 => div()
                .w_full()
                .child(Input::new(&row.name).xsmall())
                .into_any_element(),
            1 => div()
                .w_full()
                .child(
                    Input::new(&row.value)
                        .xsmall()
                        .when(row.secret, |i| i.mask_toggle()),
                )
                .into_any_element(),
            2 => div()
                .w_full()
                .flex()
                .justify_center()
                .child(
                    Checkbox::new(("secret", row_ix))
                        .checked(row.secret)
                        .tooltip("Mask the value in the UI")
                        .on_click(move |checked, window, cx| {
                            let state = AppState::global(cx);
                            let current = state
                                .read(cx)
                                .environment
                                .get(&env)
                                .and_then(|e| e.variables.get(row_ix).cloned());
                            if let Some(mut variable) = current {
                                variable.secret = *checked;
                                row.value
                                    .update(cx, |v, cx| v.set_masked(*checked, window, cx));
                                state.update(cx, |s, cx| {
                                    s.env_set_variable(&env, row_ix, variable, cx)
                                });
                            }
                        }),
                )
                .into_any_element(),
            _ => div()
                .w_full()
                .flex()
                .justify_center()
                .child(
                    Button::new(("remove-variable", row_ix))
                        .xsmall()
                        .ghost()
                        .icon(Icon::new(gpui_kit::assets::IconName::Trash))
                        .tooltip("Remove variable")
                        .on_click(move |_, _, cx| {
                            AppState::global(cx)
                                .update(cx, |s, cx| s.env_remove_variable(&env, row_ix, cx));
                        }),
                )
                .into_any_element(),
        }
    }

    fn cell_text(&self, row_ix: usize, col_ix: usize, cx: &App) -> String {
        let Some(row) = self.rows.get(row_ix) else {
            return String::new();
        };
        match col_ix {
            0 => row.name.read(cx).value().to_string(),
            1 if row.secret => "••••".into(),
            1 => row.value.read(cx).value().to_string(),
            _ => String::new(),
        }
    }
}

pub struct EnvironmentPage {
    state: Entity<AppState>,
    pub(crate) table: Entity<TableState<VariablesDelegate>>,
    /// Environment and variable count the rows were built for.
    rows_key: Option<(String, usize)>,
    _row_subscriptions: Vec<Subscription>,
    _subscriptions: Vec<Subscription>,
}

impl EnvironmentPage {
    fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        let table = cx.new(|cx| {
            TableState::new(
                VariablesDelegate {
                    env: String::new(),
                    rows: Vec::new(),
                },
                window,
                cx,
            )
            .sortable(false)
            .col_movable(false)
            .row_selectable(false)
        });
        Self {
            _subscriptions: vec![cx.observe(&state, |_, _, cx| cx.notify())],
            state,
            table,
            rows_key: None,
            _row_subscriptions: Vec::new(),
        }
    }

    /// Builds the variable rows when the selected environment or its size
    /// changed, and pushes values the state changed itself into them.
    fn sync(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let state = self.state.read(cx);
        let selected = state.environment.selected.clone();
        let variables: Vec<Variable> = selected
            .as_deref()
            .and_then(|s| state.environment.get(s))
            .map(|e| e.variables.clone())
            .unwrap_or_default();
        let key = selected.clone().map(|s| (s, variables.len()));
        if key != self.rows_key {
            self.rows_key = key;
            let env = selected.clone().unwrap_or_default();
            let mut subscriptions = Vec::new();
            let rows: Vec<VariableRow> = variables
                .iter()
                .enumerate()
                .map(|(ix, v)| {
                    let name = cx.new(|cx| {
                        InputState::new(window, cx)
                            .placeholder("name")
                            .default_value(v.name.clone())
                    });
                    let value = cx.new(|cx| {
                        InputState::new(window, cx)
                            .placeholder("value")
                            .masked(v.secret)
                            .default_value(v.value.clone())
                    });
                    for input in [&name, &value] {
                        let (env, name, value) = (env.clone(), name.clone(), value.clone());
                        subscriptions.push(cx.subscribe(
                            input,
                            move |this: &mut Self, _, event: &InputEvent, cx| {
                                if matches!(event, InputEvent::Change) {
                                    this.commit_row(&env, ix, &name, &value, cx);
                                }
                            },
                        ));
                    }
                    VariableRow {
                        name,
                        value,
                        secret: v.secret,
                    }
                })
                .collect();
            self._row_subscriptions = subscriptions;
            self.table.update(cx, |table, cx| {
                table.delegate_mut().env = env;
                table.delegate_mut().rows = rows;
                table.refresh(cx);
                cx.notify();
            });
            return;
        }
        let rows = self.table.read(cx).delegate().rows.clone();
        let mut changed = false;
        for (row, variable) in rows.iter().zip(&variables) {
            for (input, text) in [(&row.name, &variable.name), (&row.value, &variable.value)] {
                let focused = input.read(cx).focus_handle(cx).is_focused(window);
                if !focused && input.read(cx).value().as_ref() != text.as_str() {
                    let text = text.clone();
                    input.update(cx, |i, cx| i.set_value(text, window, cx));
                }
            }
            if row.secret != variable.secret {
                changed = true;
            }
        }
        if changed {
            self.table.update(cx, |table, cx| {
                for (row, variable) in table.delegate_mut().rows.iter_mut().zip(&variables) {
                    row.secret = variable.secret;
                }
                cx.notify();
            });
        }
    }

    fn commit_row(
        &mut self,
        env: &str,
        ix: usize,
        name: &Entity<InputState>,
        value: &Entity<InputState>,
        cx: &mut Context<Self>,
    ) {
        let secret = self
            .state
            .read(cx)
            .environment
            .get(env)
            .and_then(|e| e.variables.get(ix))
            .is_some_and(|v| v.secret);
        let variable = Variable {
            name: name.read(cx).value().trim().to_string(),
            value: value.read(cx).value().to_string(),
            secret,
        };
        self.state
            .update(cx, |s, cx| s.env_set_variable(env, ix, variable, cx));
    }

    fn render_list(&self, cx: &mut Context<Self>) -> AnyElement {
        let state = self.state.read(cx);
        let env = &state.environment;
        let names = env.names();
        let active = env.active_name().map(str::to_string);
        let selected = env.selected.clone();
        let open = state.project_open();
        let theme = cx.theme();
        let header = SidebarHeader::new().child(
            h_flex()
                .w_full()
                .child(
                    div()
                        .flex_1()
                        .text_xs()
                        .font_semibold()
                        .text_color(theme.muted_foreground)
                        .child(format!("ENVIRONMENTS  {}", names.len())),
                )
                .child(
                    Button::new("env-list-add")
                        .xsmall()
                        .ghost()
                        .icon(Icon::new(gpui_kit::assets::IconName::Plus))
                        .tooltip("New environment")
                        .disabled(!open)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.update(cx, |s, cx| {
                                s.env_add("Environment", cx);
                            });
                        })),
                ),
        );
        let items = names.iter().map(|name| {
            let is_active = active.as_deref() == Some(name.as_str());
            let (state_click, state_menu) = (self.state.clone(), self.state.clone());
            let (click, menu_name) = (name.clone(), name.clone());
            SidebarMenuItem::new(name.clone())
                .icon(Icon::new(gpui_kit::assets::IconName::Variable))
                .active(selected.as_deref() == Some(name.as_str()))
                .when(is_active, |item| {
                    item.suffix(|_, _| Tag::success().xsmall().child("active"))
                })
                .on_click(move |_, _, cx| state_click.update(cx, |s, cx| s.env_select(&click, cx)))
                .context_menu(move |menu, _, _| {
                    let (a, r, d) = (state_menu.clone(), state_menu.clone(), state_menu.clone());
                    let (n1, n2, n3) = (menu_name.clone(), menu_name.clone(), menu_name.clone());
                    menu.item(PopupMenuItem::new("Set active").on_click(move |_, _, cx| {
                        a.update(cx, |s, cx| s.env_set_active(Some(&n1), cx))
                    }))
                    .item(
                        PopupMenuItem::new("Rename…")
                            .on_click(move |_, window, cx| rename_env(&r, &n2, window, cx)),
                    )
                    .separator()
                    .item(
                        PopupMenuItem::new("Delete")
                            .danger()
                            .on_click(move |_, _, cx| d.update(cx, |s, cx| s.env_delete(&n3, cx))),
                    )
                })
        });
        Sidebar::new("environments")
            .collapsible(SidebarCollapsible::None)
            .w(px(240.))
            .flex_shrink_0()
            .header(header)
            .child(SidebarGroup::new("This project").child(SidebarMenu::new().children(items)))
            .into_any_element()
    }

    fn render_detail(&self, cx: &mut Context<Self>) -> AnyElement {
        let state = self.state.read(cx);
        if !state.project_open() {
            return empty_state(
                gpui_kit::assets::IconName::Variable,
                "No project open",
                "Environments are saved in the project. Open or create one to define variables.",
                cx,
            )
            .into_any_element();
        }
        let env = &state.environment;
        let Some(name) = env.selected.clone().filter(|n| env.get(n).is_some()) else {
            return empty_state(
                gpui_kit::assets::IconName::Variable,
                "No environments yet",
                "Create an environment for each target or account (dev, staging, admin…), add variables, then reference them in Replay as {{name}}.",
                cx,
            )
            .child(
                Button::new("env-empty-add")
                    .primary()
                    .small()
                    .icon(Icon::new(gpui_kit::assets::IconName::Plus))
                    .label("New environment")
                    .on_click(cx.listener(|this, _, _, cx| {
                        this.state.update(cx, |s, cx| {
                            s.env_add("Development", cx);
                        });
                    })),
            )
            .into_any_element();
        };
        let is_active = env.active_name() == Some(name.as_str());
        let count = env.get(&name).map_or(0, |e| e.variables.len());
        let secrets = env
            .get(&name)
            .map_or(0, |e| e.variables.iter().filter(|v| v.secret).count());
        let duplicates = env.get(&name).map_or(Vec::new(), |e| {
            let mut seen = std::collections::HashSet::new();
            e.variables
                .iter()
                .filter(|v| !v.name.is_empty() && !seen.insert(v.name.clone()))
                .map(|v| v.name.clone())
                .collect()
        });
        let theme = cx.theme();
        let (border, muted_fg, fg) = (theme.border, theme.muted_foreground, theme.foreground);
        let (rename_name, delete_name, active_name) = (name.clone(), name.clone(), name.clone());
        v_flex()
            .size_full()
            .min_w_0()
            .child(
                h_flex()
                    .flex_shrink_0()
                    .gap_3()
                    .px_5()
                    .py_3()
                    .border_b_1()
                    .border_color(border)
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
                                            .text_color(fg)
                                            .child(name.clone()),
                                    )
                                    .when(is_active, |this| {
                                        this.child(Tag::success().small().child("Active"))
                                    }),
                            )
                            .child(div().text_xs().text_color(muted_fg).child(format!(
                                "{count} variable{} · {secrets} secret",
                                if count == 1 { "" } else { "s" }
                            ))),
                    )
                    .child(if is_active {
                        Button::new("env-deactivate")
                            .small()
                            .outline()
                            .label("Deactivate")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.env_set_active(None, cx));
                            }))
                    } else {
                        Button::new("env-activate")
                            .small()
                            .primary()
                            .icon(Icon::new(gpui_kit::assets::IconName::CircleCheck))
                            .label("Set active")
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.state
                                    .update(cx, |s, cx| s.env_set_active(Some(&active_name), cx));
                            }))
                    })
                    .child(
                        Button::new("env-rename")
                            .small()
                            .ghost()
                            .label("Rename…")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                rename_env(&this.state, &rename_name, window, cx)
                            })),
                    )
                    .child(
                        Button::new("env-delete")
                            .small()
                            .ghost()
                            .icon(Icon::new(gpui_kit::assets::IconName::Trash))
                            .tooltip("Delete environment")
                            .on_click(cx.listener(move |this, _, window, cx| {
                                let (state, name) = (this.state.clone(), delete_name.clone());
                                window.open_alert_dialog(cx, move |dialog, _, _| {
                                    let (state, name) = (state.clone(), name.clone());
                                    dialog
                                        .title(format!("Delete “{name}”?"))
                                        .description("Its variables are removed from the project. Requests that use them stop resolving.")
                                        .ok_text("Delete")
                                        .on_ok(move |_, _, cx| {
                                            state.update(cx, |s, cx| s.env_delete(&name, cx));
                                            true
                                        })
                                });
                            })),
                    ),
            )
            .child(
                v_flex()
                    .flex_1()
                    .min_h_0()
                    .gap_3()
                    .p_5()
                    .when(!duplicates.is_empty(), |this| {
                        this.child(inline_message(
                            MessageKind::Warning,
                            format!(
                                "Duplicate names: {}. The first one wins.",
                                duplicates.join(", ")
                            ),
                            cx,
                        ))
                    })
                    .child(
                        div()
                            // Header plus rows; long lists scroll.
                            .h(px(if count == 0 { 220. } else { 33. + 30. * count as f32 + 2. }))
                            .max_h_full()
                            .flex_shrink(1.)
                            .min_h(px(120.))
                            .rounded_lg()
                            .border_1()
                            .border_color(border)
                            .overflow_hidden()
                            .child(if count == 0 {
                                empty_state(
                                    gpui_kit::assets::IconName::Variable,
                                    "No variables",
                                    "Add a variable, then use it in a request as {{name}}.",
                                    cx,
                                )
                                .into_any_element()
                            } else {
                                DataTable::new(&self.table)
                                    .small()
                                    .bordered(false)
                                    .into_any_element()
                            }),
                    )
                    .child(
                        h_flex()
                            .gap_3()
                            .child(
                                Button::new("env-add-variable")
                                    .small()
                                    .outline()
                                    .icon(Icon::new(gpui_kit::assets::IconName::Plus))
                                    .label("Add variable")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let env = this.state.read(cx).environment.selected.clone();
                                        if let Some(env) = env {
                                            this.state
                                                .update(cx, |s, cx| s.env_add_variable(&env, cx));
                                        }
                                    })),
                            )
                            .child(
                                div()
                                    .flex_1()
                                    .text_xs()
                                    .text_color(muted_fg)
                                    .child("Use a variable as {{name}} in a request, host or port. Built-in helpers: {{$uuid}}, {{$timestamp}}, {{$randomInt}}. Write \\{{name}} for literal braces."),
                            ),
                    ),
            )
            .into_any_element()
    }
}

fn rename_env(state: &Entity<AppState>, name: &str, window: &mut Window, cx: &mut App) {
    let (state, old) = (state.clone(), name.to_string());
    prompt_name(
        window,
        cx,
        "Rename environment",
        name,
        "Rename",
        move |text, _, cx| state.update(cx, |s, cx| s.env_rename(&old, &text, cx)),
    );
}

impl Render for EnvironmentPage {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync(window, cx);
        let state = self.state.read(cx);
        let error = state.environment.error.clone();
        let active = state.environment.active_name().map(str::to_string);
        let header = page_header(
            gpui_kit::assets::IconName::Variable,
            "Environment",
            match &active {
                Some(a) => format!("Variables for {{{{name}}}} references in Replay. Active: {a}"),
                None => {
                    "Variables for {{name}} references in Replay. No environment is active.".into()
                }
            },
            cx,
        );
        let list = self.render_list(cx);
        let detail = self.render_detail(cx);
        v_flex()
            .id("environment-page")
            .size_full()
            .bg(cx.theme().background)
            .child(header)
            .when_some(error, |this, error| {
                this.child(
                    div()
                        .px_5()
                        .py_2()
                        .child(inline_message(MessageKind::Error, error, cx)),
                )
            })
            .child(
                h_flex()
                    .flex_1()
                    .min_h_0()
                    .child(list)
                    .child(div().flex_1().min_w_0().h_full().child(detail)),
            )
    }
}
