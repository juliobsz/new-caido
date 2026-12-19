//! Reusable building blocks for pages.
//!
//! - [`message_editor::MessageEditor`]: one HTTP message with Raw, Pretty,
//!   Hex and Headers tabs.
//! - [`exchange_table::ExchangeTable`]: the virtualized history table.
//! - [`kv_table::KvTable`]: a two-column name/value table.
//! - [`target_bar::TargetBar`]: scheme, host, port and SNI of a request.
//! - [`inspector_panel::InspectorPanel`]: a message's fields, decoded and
//!   editable.
//! - [`empty_state`], [`page_header`], [`section`]: page chrome.
//! - [`method_tag`], [`status_tag`] and the formatting helpers below.

pub mod exchange_table;
pub mod hex_view;
pub mod inspector_panel;
pub mod kv_table;
pub mod message_editor;
pub mod pretty;
pub mod results;
pub mod target_bar;
pub mod utility;

use gpui_kit::component::tag::Tag;
use gpui_kit::component::{ActiveTheme, ColorName, Icon, Sizable, StyledExt, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;
use workbench_core::AnnotationColor;

/// Theme-scaled color of an HTTP method.
pub fn method_color_name(method: &str) -> ColorName {
    match method {
        "GET" => ColorName::Emerald,
        "POST" => ColorName::Sky,
        "PUT" => ColorName::Amber,
        "PATCH" => ColorName::Violet,
        "DELETE" => ColorName::Rose,
        "HEAD" | "OPTIONS" => ColorName::Teal,
        "CONNECT" => ColorName::Fuchsia,
        _ => ColorName::Gray,
    }
}

/// Theme-scaled color of a status class.
pub fn status_color_name(status: Option<u16>) -> ColorName {
    match status {
        Some(100..=199) => ColorName::Gray,
        Some(200..=299) => ColorName::Emerald,
        Some(300..=399) => ColorName::Sky,
        Some(400..=499) => ColorName::Amber,
        Some(500..=599) => ColorName::Rose,
        _ => ColorName::Gray,
    }
}

/// Foreground for text colored by `name`, readable in both themes.
pub fn text_color(name: ColorName, cx: &App) -> Hsla {
    if cx.theme().is_dark() {
        name.scale(400)
    } else {
        name.scale(700)
    }
}

pub fn method_tag(method: &str) -> Tag {
    Tag::color(method_color_name(method))
        .small()
        .child(SharedString::from(method.to_string()))
}

pub fn status_tag(status: Option<u16>) -> Tag {
    Tag::color(status_color_name(status))
        .small()
        .child(status.map_or_else(|| SharedString::from("—"), |s| s.to_string().into()))
}

/// Palette color of an annotation.
pub fn annotation_color_name(color: AnnotationColor) -> ColorName {
    match color {
        AnnotationColor::Red => ColorName::Red,
        AnnotationColor::Orange => ColorName::Orange,
        AnnotationColor::Yellow => ColorName::Yellow,
        AnnotationColor::Green => ColorName::Green,
        AnnotationColor::Blue => ColorName::Blue,
        AnnotationColor::Purple => ColorName::Purple,
    }
}

pub fn annotation_swatch(color: AnnotationColor) -> Hsla {
    annotation_color_name(color).scale(500)
}

/// `1.2 KB` style size.
pub fn format_bytes(n: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = n as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit < UNITS.len() - 1 {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{n} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

/// Local wall-clock time of a capture timestamp.
pub fn format_time(ms: i64) -> String {
    let Ok(ts) = jiff::Timestamp::from_millisecond(ms) else {
        return String::new();
    };
    let zoned = ts.to_zoned_datetime(jiff::tz::TimeZone::system());
    zoned.strftime("%H:%M:%S").to_string()
}

/// Local date and time of a capture timestamp.
pub fn format_datetime(ms: i64) -> String {
    let Ok(ts) = jiff::Timestamp::from_millisecond(ms) else {
        return String::new();
    };
    let zoned = ts.to_zoned_datetime(jiff::tz::TimeZone::system());
    zoned.strftime("%Y-%m-%d %H:%M:%S").to_string()
}

/// Centered empty, loading or error state: icon, title and explanation,
/// with optional actions below.
pub fn empty_state(
    icon: impl Into<Icon>,
    title: impl Into<SharedString>,
    description: impl Into<SharedString>,
    cx: &App,
) -> Div {
    let theme = cx.theme();
    v_flex()
        .size_full()
        .items_center()
        .justify_center()
        .gap_3()
        .p_8()
        .child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .size_12()
                .rounded_xl()
                .bg(theme.muted)
                .text_color(theme.muted_foreground)
                .child(icon.into().size_6()),
        )
        .child(
            div()
                .text_base()
                .font_semibold()
                .text_color(theme.foreground)
                .child(title.into()),
        )
        .child(
            div()
                .max_w(px(440.))
                .text_sm()
                .text_center()
                .text_color(theme.muted_foreground)
                .child(description.into()),
        )
}

/// Title row of a page: icon, title, summary and right-aligned actions.
pub fn page_header(
    icon: impl Into<Icon>,
    title: impl Into<SharedString>,
    summary: impl Into<SharedString>,
    cx: &App,
) -> Div {
    let theme = cx.theme();
    h_flex()
        .w_full()
        .flex_shrink_0()
        .gap_3()
        .px_5()
        .py_3()
        .border_b_1()
        .border_color(theme.border)
        .child(
            div()
                .flex()
                .items_center()
                .justify_center()
                .size_8()
                .rounded_lg()
                .bg(theme.accent)
                .text_color(theme.accent_foreground)
                .child(icon.into().size_4()),
        )
        .child(
            v_flex()
                .flex_1()
                .min_w_0()
                .child(
                    div()
                        .text_base()
                        .font_semibold()
                        .text_color(theme.foreground)
                        .child(title.into()),
                )
                .child(
                    div()
                        .text_xs()
                        .text_color(theme.muted_foreground)
                        .truncate()
                        .child(summary.into()),
                ),
        )
}

/// A titled card section.
pub fn section(title: impl Into<SharedString>, description: Option<SharedString>, cx: &App) -> Div {
    let theme = cx.theme();
    v_flex()
        .w_full()
        .gap_3()
        .p_4()
        .rounded_lg()
        .border_1()
        .border_color(theme.border)
        .bg(theme.background)
        .child(
            v_flex()
                .gap_0p5()
                .child(
                    div()
                        .text_sm()
                        .font_semibold()
                        .text_color(theme.foreground)
                        .child(title.into()),
                )
                .when_some(description, |this, d| {
                    this.child(div().text_xs().text_color(theme.muted_foreground).child(d))
                }),
        )
}

/// A muted label above a value.
pub fn field_label(label: impl Into<SharedString>, cx: &App) -> Div {
    div()
        .text_xs()
        .font_medium()
        .text_color(cx.theme().muted_foreground)
        .child(label.into())
}

/// Inline error, warning or info text.
pub fn inline_message(kind: MessageKind, text: impl Into<SharedString>, cx: &App) -> Div {
    let theme = cx.theme();
    let (bg, fg) = match kind {
        MessageKind::Error => (theme.danger.opacity(0.12), theme.danger),
        MessageKind::Warning => (
            theme.warning.opacity(0.14),
            text_color(ColorName::Amber, cx),
        ),
        MessageKind::Info => (theme.muted, theme.muted_foreground),
        MessageKind::Success => (
            theme.success.opacity(0.12),
            text_color(ColorName::Emerald, cx),
        ),
    };
    div()
        .px_3()
        .py_2()
        .rounded_md()
        .bg(bg)
        .text_color(fg)
        .text_xs()
        .child(text.into())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageKind {
    Error,
    Warning,
    Info,
    Success,
}

#[cfg(test)]
mod tests {
    use super::format_bytes;

    #[test]
    fn sizes_use_binary_units() {
        assert_eq!(format_bytes(0), "0 B");
        assert_eq!(format_bytes(1023), "1023 B");
        assert_eq!(format_bytes(1536), "1.5 KB");
        assert_eq!(format_bytes(5 * 1024 * 1024), "5.0 MB");
    }
}
