//! Top bar: page title, project, proxy status and global actions.

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::{ActiveTheme, Disableable, Icon, Sizable, StyledExt, h_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use workbench_core::{ListenerState, ProjectState};

use super::{Shell, palette, theme};
use crate::settings::ThemePreference;

/// Shortcut label of the command palette.
pub const PALETTE_SHORTCUT: &str = if cfg!(target_os = "macos") {
    "⌘K"
} else {
    "Ctrl+K"
};

pub(super) fn render(shell: &Shell, _: &mut Window, cx: &mut Context<Shell>) -> impl IntoElement {
    let state = shell.state.read(cx);
    let snapshot = state.snapshot();
    let meta = shell.active.meta();
    let theme_pref = state.settings.data.theme;
    let theme = cx.theme();
    let (border, muted, muted_fg, fg, bg) = (
        theme.border,
        theme.muted,
        theme.muted_foreground,
        theme.foreground,
        theme.title_bar,
    );
    let mono = theme.mono_font_family.clone();

    let project = match &snapshot.project {
        ProjectState::Open(info) => Some((info.display_name(), true)),
        ProjectState::Busy(activity) => Some((activity.clone(), false)),
        ProjectState::Closed => None,
    };
    // Every listener of the project: the chip counts them and its button
    // starts or stops them all.
    let count = state.running_listener_count();
    let transitioning = state.listeners_transitioning();
    let (proxy_label, proxy_color, can_toggle, running) = if transitioning {
        let label = if state.any_listener_active() && count > 0 {
            "Stopping…"
        } else {
            "Starting…"
        };
        (label.to_string(), theme.warning, false, count > 0)
    } else if matches!(snapshot.listener, ListenerState::Failed { .. }) {
        ("Proxy failed".to_string(), theme.danger, true, true)
    } else if count == 1 {
        let addr = state
            .engine_listeners()
            .first()
            .map(|l| l.bind_addr.to_string())
            .or_else(|| snapshot.listener.bind_addr().map(|a| a.to_string()))
            .unwrap_or_default();
        (format!("Listening {addr}"), theme.success, true, true)
    } else if count > 1 {
        (format!("{count} listeners"), theme.success, true, true)
    } else {
        (
            "Proxy stopped".to_string(),
            muted_fg,
            state.project_open(),
            false,
        )
    };

    h_flex()
        .id("top-bar")
        .flex_shrink_0()
        .h_12()
        .px_4()
        .gap_3()
        .border_b_1()
        .border_color(border)
        .bg(bg)
        .child(
            h_flex()
                .gap_2()
                .min_w_0()
                .child(Icon::new(meta.icon).small().text_color(muted_fg))
                .child(
                    div()
                        .text_sm()
                        .font_semibold()
                        .text_color(fg)
                        .child(meta.title),
                ),
        )
        .child(div().flex_1())
        .child(
            Button::new("palette")
                .ghost()
                .small()
                .icon(Icon::new(gpui_kit::assets::IconName::Search))
                .label(format!("Search pages and actions   {PALETTE_SHORTCUT}"))
                .on_click(|_, window, cx| palette::open(window, cx)),
        )
        .child(
            h_flex()
                .id("project-chip")
                .gap_2()
                .h_7()
                .px_2p5()
                .rounded_md()
                .bg(muted)
                .text_xs()
                .max_w(px(260.))
                .child(Icon::new(gpui_kit::assets::IconName::FolderKanban).xsmall())
                .child(
                    div()
                        .truncate()
                        .text_color(if project.is_some() { fg } else { muted_fg })
                        .child(
                            project
                                .map(|(name, _)| name)
                                .unwrap_or_else(|| "No project".to_string()),
                        ),
                ),
        )
        .child(
            h_flex()
                .id("proxy-chip")
                .gap_2()
                .h_7()
                .pl_2p5()
                .pr_1()
                .rounded_md()
                .bg(muted)
                .text_xs()
                .child(div().size(px(7.)).rounded_full().bg(proxy_color))
                .child(div().font_family(mono).text_color(fg).child(proxy_label))
                .child(
                    Button::new("proxy-toggle")
                        .xsmall()
                        .when(running, |b| b.danger())
                        .when(!running, |b| b.primary())
                        .disabled(!can_toggle)
                        .label(match (running, count > 1) {
                            (true, true) => "Stop all",
                            (true, false) => "Stop",
                            (false, _) => "Start",
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.state.update(cx, |s, cx| s.toggle_capture(cx));
                        })),
                ),
        )
        .child(
            Button::new("theme-toggle")
                .ghost()
                .small()
                .icon(Icon::new(match theme_pref {
                    ThemePreference::Dark => gpui_kit::assets::IconName::Sun,
                    ThemePreference::Light => gpui_kit::assets::IconName::Moon,
                }))
                .tooltip("Toggle light and dark theme")
                .on_click(|_, window, cx| theme::toggle(Some(window), cx)),
        )
}
