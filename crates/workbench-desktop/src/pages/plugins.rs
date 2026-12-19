//! Plugins: installed plugins with their capabilities and commands,
//! install from a folder or zip, the local catalog with checksum-verified
//! installs and updates, rollback and safe mode.

use gpui_kit::assets::IconName;
use gpui_kit::component::button::{Button, ButtonVariant, ButtonVariants};
use gpui_kit::component::switch::Switch;
use gpui_kit::component::tab::{Tab, TabBar};
use gpui_kit::component::tag::Tag;
use gpui_kit::component::{
    ActiveTheme, ColorName, Disableable, Icon, Sizable, StyledExt, WindowExt, h_flex, v_flex,
};
use gpui_kit::prelude::*;
use gpui_kit::*;
use workbench_core::automation::plugin::ActionKind;

use super::PageId;
use crate::state::AppState;
use crate::state::automation::plugins::{InstalledPlugin, capability_list};
use crate::state::automation::scripts::kind_label;
use crate::widgets::{MessageKind, empty_state, inline_message, page_header, section};

pub fn build(_: PageId, window: &mut Window, cx: &mut App) -> AnyView {
    cx.new(|cx| PluginsPage::new(window, cx)).into()
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum PluginsTab {
    Installed,
    Catalog,
}

pub struct PluginsPage {
    state: Entity<AppState>,
    pub(crate) tab: PluginsTab,
    _subscriptions: Vec<Subscription>,
}

impl PluginsPage {
    fn new(_: &mut Window, cx: &mut Context<Self>) -> Self {
        let state = AppState::global(cx);
        let subscriptions = vec![cx.observe(&state, |_, _, cx| cx.notify())];
        Self {
            state,
            tab: PluginsTab::Installed,
            _subscriptions: subscriptions,
        }
    }

    fn confirm_enable(
        &self,
        plugin: &InstalledPlugin,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let state = self.state.clone();
        let id = plugin.manifest.id.clone();
        let name = plugin.manifest.name.clone();
        let caps = capability_list(&plugin.manifest.capabilities).join(", ");
        window.open_alert_dialog(cx, move |alert, _, _| {
            let state = state.clone();
            let id = id.clone();
            alert
                .title(format!("Enable {name}?"))
                .description(format!(
                    "It will be granted: {}. You can disable it at any time; disabling revokes every grant.",
                    if caps.is_empty() { "no capabilities".to_string() } else { caps.clone() }
                ))
                .show_cancel(true)
                .ok_text("Enable and grant")
                .cancel_text("Cancel")
                .on_ok(move |_, _, cx| {
                    state.update(cx, |s, cx| {
                        s.enable_plugin(&id, cx);
                    });
                    true
                })
        });
    }

    fn confirm_uninstall(
        &self,
        plugin: &InstalledPlugin,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let state = self.state.clone();
        let id = plugin.manifest.id.clone();
        let name = plugin.manifest.name.clone();
        window.open_alert_dialog(cx, move |alert, _, _| {
            let state = state.clone();
            let id = id.clone();
            alert
                .title(format!("Uninstall {name}?"))
                .description("Its code, grants and stored data are removed from this project.")
                .show_cancel(true)
                .ok_text("Uninstall")
                .ok_variant(ButtonVariant::Danger)
                .cancel_text("Cancel")
                .on_ok(move |_, _, cx| {
                    state.update(cx, |s, cx| {
                        s.uninstall_plugin(&id, cx);
                    });
                    true
                })
        });
    }

    fn render_plugin(
        &self,
        index: usize,
        plugin: &InstalledPlugin,
        safe: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let theme = cx.theme();
        let m = &plugin.manifest;
        let enabled = plugin.enabled;
        let running = enabled && !safe;
        let (status, status_color) = match (enabled, safe) {
            (true, false) => ("Enabled", ColorName::Emerald),
            (true, true) => ("Enabled · paused by safe mode", ColorName::Amber),
            (false, _) => ("Disabled", ColorName::Gray),
        };
        let plugin_for_enable = plugin.clone();
        let plugin_for_remove = plugin.clone();
        let id = m.id.clone();
        let id_update = m.id.clone();
        let id_rollback = m.id.clone();
        let id_disable = m.id.clone();
        let commands: Vec<(String, ActionKind, String)> = plugin
            .actions
            .iter()
            .map(|(name, kind, sk)| (name.clone(), *kind, kind_label(*sk).to_string()))
            .collect();
        v_flex()
            .id(("plugin-card", index))
            .w_full()
            .gap_3()
            .p_4()
            .rounded_lg()
            .border_1()
            .border_color(theme.border)
            .bg(theme.background)
            .child(
                h_flex()
                    .gap_3()
                    .items_start()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_center()
                            .size_9()
                            .rounded_lg()
                            .bg(if running { theme.accent } else { theme.muted })
                            .text_color(if running {
                                theme.accent_foreground
                            } else {
                                theme.muted_foreground
                            })
                            .child(Icon::new(IconName::Puzzle).size_4()),
                    )
                    .child(
                        v_flex()
                            .flex_1()
                            .min_w_0()
                            .gap_0p5()
                            .child(
                                h_flex()
                                    .gap_2()
                                    .child(div().text_sm().font_semibold().child(m.name.clone()))
                                    .child(
                                        Tag::secondary().xsmall().child(format!("v{}", m.version)),
                                    )
                                    .child(Tag::color(status_color).xsmall().child(status)),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.muted_foreground)
                                    .child(format!("{} · by {}", m.id, m.author)),
                            )
                            .child(
                                div()
                                    .text_xs()
                                    .text_color(theme.foreground)
                                    .child(m.description.clone()),
                            ),
                    )
                    .child(
                        h_flex()
                            .gap_1()
                            .when(!enabled, |this| {
                                this.child(
                                    Button::new(("plugin-enable", index))
                                        .primary()
                                        .small()
                                        .label("Enable…")
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.confirm_enable(&plugin_for_enable, window, cx)
                                        })),
                                )
                            })
                            .when(enabled, |this| {
                                this.child(
                                    Button::new(("plugin-disable", index))
                                        .outline()
                                        .small()
                                        .label("Disable")
                                        .on_click(cx.listener(move |this, _, _, cx| {
                                            let id = id_disable.clone();
                                            this.state.update(cx, |s, cx| {
                                                s.disable_plugin(&id, cx);
                                            });
                                        })),
                                )
                            })
                            .child(
                                Button::new(("plugin-update", index))
                                    .ghost()
                                    .small()
                                    .icon(Icon::new(IconName::Upload))
                                    .tooltip("Update from a newer package…")
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let id = id_update.clone();
                                        this.state.update(cx, |s, cx| {
                                            s.prompt_install_plugin(Some(id), cx)
                                        });
                                    })),
                            )
                            .child(
                                Button::new(("plugin-rollback", index))
                                    .ghost()
                                    .small()
                                    .icon(Icon::new(IconName::Undo2))
                                    .tooltip("Roll back to the previous version")
                                    .disabled(!plugin.can_roll_back)
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        let id = id_rollback.clone();
                                        this.state.update(cx, |s, cx| {
                                            s.rollback_plugin(&id, cx);
                                        });
                                    })),
                            )
                            .child(
                                Button::new(("plugin-uninstall", index))
                                    .ghost()
                                    .small()
                                    .icon(Icon::new(IconName::Trash))
                                    .tooltip("Uninstall")
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.confirm_uninstall(&plugin_for_remove, window, cx)
                                    })),
                            ),
                    ),
            )
            .child(
                h_flex()
                    .gap_1()
                    .flex_wrap()
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .mr_1()
                            .child("Capabilities"),
                    )
                    .children(
                        capability_list(&m.capabilities)
                            .into_iter()
                            .map(|c| Tag::color(ColorName::Sky).xsmall().child(c)),
                    ),
            )
            .when(!commands.is_empty(), |this| {
                this.child(
                    v_flex()
                        .gap_1()
                        .pt_2()
                        .border_t_1()
                        .border_color(theme.border)
                        .children(commands.into_iter().enumerate().map(
                            |(ci, (name, kind, sk))| {
                                let id = id.clone();
                                let action = name.clone();
                                h_flex()
                                    .gap_2()
                                    .text_xs()
                                    .child(
                                        Icon::new(if kind == ActionKind::Command {
                                            IconName::SquareTerminal
                                        } else {
                                            IconName::Zap
                                        })
                                        .xsmall(),
                                    )
                                    .child(div().font_medium().child(name))
                                    .child(div().text_color(cx.theme().muted_foreground).child(
                                        match kind {
                                            ActionKind::Command => format!("command · {sk}"),
                                            ActionKind::Hook => format!("proxy hook · {sk}"),
                                        },
                                    ))
                                    .child(div().flex_1())
                                    .when(kind == ActionKind::Command, |this| {
                                        this.child(
                                            Button::new(SharedString::from(format!(
                                                "plugin-cmd-{index}-{ci}"
                                            )))
                                            .outline()
                                            .xsmall()
                                            .icon(Icon::new(IconName::Play))
                                            .label("Run on exchange")
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                let (id, action) = (id.clone(), action.clone());
                                                this.state.update(cx, |s, cx| {
                                                    s.run_plugin_command(&id, &action, cx)
                                                });
                                            })),
                                        )
                                    })
                            },
                        )),
                )
            })
            .into_any_element()
    }

    fn render_installed(&self, cx: &mut Context<Self>) -> Div {
        let state = self.state.read(cx);
        let plugins = state.automation.plugins.installed.clone();
        let safe = state.plugin_safe_mode();
        let output = state.automation.plugins.output.clone();
        let mut col = v_flex().gap_3();
        if let Some(out) = output {
            let theme = cx.theme();
            col = col.child(
                section(
                    out.title.clone(),
                    Some(format!("Ran on {}", out.target).into()),
                    cx,
                )
                .child(v_flex().gap_1().children(out.lines.into_iter().map(|l| {
                    div()
                        .text_xs()
                        .font_family(theme.mono_font_family.clone())
                        .text_color(if out.failed {
                            theme.danger
                        } else {
                            theme.foreground
                        })
                        .child(l)
                }))),
            );
        }
        if plugins.is_empty() {
            return col.child(
                div().h(px(320.)).child(empty_state(
                    IconName::Puzzle,
                    "No plugins installed",
                    "Install a plugin folder or .zip, or pick one from the catalog. Plugins install disabled; enabling grants the capabilities they request.",
                    cx,
                )),
            );
        }
        for (i, p) in plugins.iter().enumerate() {
            col = col.child(self.render_plugin(i, p, safe, cx));
        }
        col
    }

    fn render_catalog(&self, cx: &mut Context<Self>) -> Div {
        let state = self.state.read(cx);
        let path = state.catalog_path();
        let bundled = state.settings.data.plugin_catalog.is_none();
        let items = state.catalog_items();
        let error = state.automation.plugins.catalog_error.clone();
        let theme = cx.theme();
        let mut list = v_flex().gap_2();
        for item in &items {
            let index = item.index;
            let (status, color, action): (String, ColorName, Option<&'static str>) =
                match &item.installed {
                    _ if item.remote => (
                        "Download required (not supported offline)".into(),
                        ColorName::Gray,
                        None,
                    ),
                    None => ("Not installed".into(), ColorName::Gray, Some("Install")),
                    Some(v) if *v < item.version => (
                        format!("Installed v{v} · update available"),
                        ColorName::Amber,
                        Some("Update"),
                    ),
                    Some(v) => (format!("Installed v{v}"), ColorName::Emerald, None),
                };
            list = list.child(
                h_flex()
                    .gap_3()
                    .px_3()
                    .py_2()
                    .rounded_md()
                    .border_1()
                    .border_color(theme.border)
                    .child(
                        Icon::new(IconName::Package)
                            .small()
                            .text_color(theme.muted_foreground),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .text_sm()
                            .font_medium()
                            .truncate()
                            .child(item.id.clone()),
                    )
                    .child(
                        Tag::secondary()
                            .xsmall()
                            .child(format!("v{}", item.version)),
                    )
                    .child(Tag::color(color).xsmall().child(status))
                    .child(match action {
                        Some(label) => Button::new(("catalog-install", index))
                            .primary()
                            .small()
                            .icon(Icon::new(IconName::Download))
                            .label(label)
                            .on_click(cx.listener(move |this, _, _, cx| {
                                this.state.update(cx, |s, cx| {
                                    s.install_catalog_entry(index, cx);
                                });
                            }))
                            .into_any_element(),
                        None => div().w(px(90.)).into_any_element(),
                    }),
            );
        }
        if items.is_empty() && error.is_none() {
            list = list.child(inline_message(
                MessageKind::Info,
                "The catalog lists no packages.",
                cx,
            ));
        }
        section(
            "Local catalog",
            Some("Packages listed in a catalog.json with their SHA-256. A package is verified against its checksum before it is installed or updated.".into()),
            cx,
        )
        .child(
            h_flex()
                .gap_2()
                .child(
                    div()
                        .flex_1()
                        .min_w_0()
                        .truncate()
                        .text_xs()
                        .font_family(theme.mono_font_family.clone())
                        .text_color(theme.muted_foreground)
                        .child(path.display().to_string()),
                )
                .when(bundled, |this| {
                    this.child(Tag::info().xsmall().child("Bundled examples"))
                })
                .child(
                    Button::new("catalog-choose")
                        .outline()
                        .small()
                        .icon(Icon::new(IconName::FolderOpen))
                        .label("Choose catalog…")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.update(cx, |s, cx| s.prompt_catalog_path(cx));
                        })),
                )
                .when(!bundled, |this| {
                    this.child(
                        Button::new("catalog-bundled")
                            .ghost()
                            .small()
                            .label("Use bundled examples")
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.set_catalog_path(None, cx));
                            })),
                    )
                })
                .child(
                    Button::new("catalog-reload")
                        .ghost()
                        .small()
                        .icon(Icon::new(IconName::RefreshCw))
                        .tooltip("Reload the catalog")
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.update(cx, |s, cx| s.load_catalog(cx));
                        })),
                ),
        )
        .when_some(error, |this, e| this.child(inline_message(MessageKind::Error, e, cx)))
        .child(list)
    }
}

impl Render for PluginsPage {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let meta = PageId::Plugins.meta();
        let state = self.state.read(cx);
        let open = state.project_open();
        let safe = state.plugin_safe_mode();
        let error = state.automation.plugins.error.clone();
        let installed = state.automation.plugins.installed.len();
        let picking = state.automation.plugins.picking;
        if !open {
            return v_flex()
                .size_full()
                .child(page_header(meta.icon, meta.title, meta.summary, cx))
                .child(empty_state(
                    IconName::Puzzle,
                    "No project open",
                    "Plugins are installed per project. Open or create one to manage plugins.",
                    cx,
                ));
        }
        let body = match self.tab {
            PluginsTab::Installed => self.render_installed(cx),
            PluginsTab::Catalog => self.render_catalog(cx),
        };
        let theme = cx.theme();
        v_flex()
            .size_full()
            .child(page_header(meta.icon, meta.title, meta.summary, cx))
            .child(
                h_flex()
                    .gap_3()
                    .px_5()
                    .py_2()
                    .border_b_1()
                    .border_color(theme.border)
                    .child(
                        TabBar::new("plugins-tabs")
                            .underline()
                            .small()
                            .selected_index(if self.tab == PluginsTab::Installed { 0 } else { 1 })
                            .child(Tab::new().label(format!("Installed ({installed})")))
                            .child(Tab::new().label("Catalog"))
                            .on_click(cx.listener(|this, ix: &usize, _, cx| {
                                this.tab = if *ix == 0 {
                                    PluginsTab::Installed
                                } else {
                                    PluginsTab::Catalog
                                };
                                cx.notify();
                            })),
                    )
                    .child(div().flex_1())
                    .child(
                        Switch::new("plugins-safe-mode")
                            .checked(safe)
                            .label("Safe mode")
                            .tooltip("Plugins neither register nor run; disable and uninstall still work.")
                            .on_click(cx.listener(|this, checked: &bool, _, cx| {
                                let on = *checked;
                                this.state.update(cx, |s, cx| s.set_plugin_safe_mode(on, cx));
                            })),
                    )
                    .child(
                        Button::new("plugins-install")
                            .primary()
                            .small()
                            .icon(Icon::new(IconName::PackagePlus))
                            .label("Install from folder or zip…")
                            .disabled(picking)
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.state.update(cx, |s, cx| s.prompt_install_plugin(None, cx));
                            })),
                    ),
            )
            .child(
                div().id("plugins-scroll").flex_1().overflow_y_scroll().child(
                    h_flex().w_full().justify_center().child(
                        v_flex()
                            .w_full()
                            .max_w(px(1040.))
                            .p_5()
                            .gap_3()
                            .when(safe, |this| {
                                this.child(inline_message(
                                    MessageKind::Warning,
                                    "Safe mode is on: no plugin registers commands or hooks. Turn it off to run enabled plugins.",
                                    cx,
                                ))
                            })
                            .when_some(error, |this, e| {
                                this.child(inline_message(MessageKind::Error, e, cx))
                            })
                            .child(body),
                    ),
                ),
            )
    }
}
