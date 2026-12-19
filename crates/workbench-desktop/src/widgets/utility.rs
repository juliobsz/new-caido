//! Shared chrome for the local data tools.
use gpui_kit::component::input::EditorState;
use gpui_kit::component::{ActiveTheme, h_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

pub fn editor(
    language: &'static str,
    hint: &'static str,
    window: &mut Window,
    cx: &mut App,
) -> Entity<EditorState> {
    cx.new(|cx| {
        EditorState::new(window, cx)
            .language(language)
            .line_number(true)
            .soft_wrap(true)
            .searchable(true)
            .placeholder(hint)
    })
}

pub fn set_text(
    field: &Entity<EditorState>,
    text: impl Into<String>,
    window: &mut Window,
    cx: &mut App,
) {
    field.update(cx, |input, cx| input.set_value(text.into(), window, cx));
}

pub fn toolbar(cx: &App) -> Div {
    h_flex()
        .flex_shrink_0()
        .gap_2()
        .px_4()
        .py_2()
        .border_b_1()
        .border_color(cx.theme().border)
        .text_sm()
        .text_color(cx.theme().foreground)
}

pub fn caption(text: impl Into<SharedString>, cx: &App) -> Div {
    div()
        .text_xs()
        .text_color(cx.theme().muted_foreground)
        .child(text.into())
}

#[cfg(test)]
pub(crate) fn test_page<T: Render>(
    id: crate::pages::PageId,
    cx: &mut TestAppContext,
) -> (AnyWindowHandle, Entity<T>) {
    use crate::{settings::Settings, shell::Shell, state::AppState};
    cx.update(|cx| {
        let settings = Settings::ephemeral();
        crate::init_app(&settings, cx);
        AppState::install(None, settings, None, cx);
        let (window, shell) = gpui_kit::open_window(WindowOptions::default(), cx, |window, cx| {
            cx.new(|cx| Shell::new(window, cx))
        })
        .unwrap();
        let view = window
            .update(cx, |_, window, cx| {
                shell.update(cx, |shell, cx| {
                    shell.show(id, window, cx);
                    shell
                        .page_view(id)
                        .unwrap()
                        .clone()
                        .downcast::<T>()
                        .unwrap()
                })
            })
            .unwrap();
        (window, view)
    })
}

/// Only replace an editor on explicit selection. An incoming item must never
/// discard a working draft or trigger a transform on its own.
pub fn received_text<F: Fn(&str, &mut Window, &mut App) + Clone + 'static>(
    id: &'static str,
    items: &[std::sync::Arc<crate::state::send_to::SentItem>],
    select: F,
) -> impl IntoElement + use<F> {
    use gpui_kit::component::Sizable;
    use gpui_kit::component::button::{Button, ButtonVariants};
    use gpui_kit::component::menu::{DropdownMenu, PopupMenuItem};
    let items = items.to_vec();
    Button::new(id)
        .ghost()
        .small()
        .label(format!("From History ({})", items.len()))
        .dropdown_caret(true)
        .dropdown_menu(move |mut menu, window, cx| {
            for (ix, item) in items.iter().enumerate().rev() {
                let item = item.clone();
                let select = select.clone();
                let url: String = item.url.chars().take(50).collect();
                menu = menu.submenu(
                    format!("{}  {}  {url}", ix + 1, item.method),
                    window,
                    cx,
                    move |mut menu, _, _| {
                        for (label, response, body) in [
                            ("Request", false, false),
                            ("Request body", false, true),
                            ("Response", true, false),
                            ("Response body", true, true),
                        ] {
                            let item = item.clone();
                            if message_text(&item, response, body).is_some_and(|s| !s.is_empty()) {
                                let select = select.clone();
                                menu = menu.item(PopupMenuItem::new(label).on_click(
                                    move |_, window, cx| {
                                        if let Some(text) = message_text(&item, response, body) {
                                            select(text, window, cx);
                                        }
                                    },
                                ));
                            }
                        }
                        menu
                    },
                );
            }
            menu.scrollable(true)
        })
}

fn message_text(
    item: &crate::state::send_to::SentItem,
    response: bool,
    body: bool,
) -> Option<&str> {
    let source = if response {
        item.response.as_deref()?
    } else {
        &item.request
    };
    if body {
        source
            .split_once("\r\n\r\n")
            .or_else(|| source.split_once("\n\n"))
            .map(|(_, value)| value)
    } else {
        Some(source)
    }
}
