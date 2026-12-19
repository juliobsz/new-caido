//! Replay dialogs: name prompts (rename a session, a collection or an
//! environment) and cURL import.

use std::rc::Rc;

use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{
    Editor, EditorState, Input, InputEvent, InputState, TextDecoration,
};
use gpui_kit::component::{ActiveTheme, WindowExt, h_flex, v_flex};
use gpui_kit::prelude::*;
use gpui_kit::*;

use crate::state::AppState;
use crate::state::replay::CurlImportError;
use crate::widgets::{MessageKind, inline_message};

type SaveName = dyn Fn(String, &mut Window, &mut App) -> bool;

/// Asks for a name. `save` returns whether the dialog may close.
pub fn prompt_name(
    window: &mut Window,
    cx: &mut App,
    title: impl Into<SharedString>,
    initial: &str,
    action: &'static str,
    save: impl Fn(String, &mut Window, &mut App) -> bool + 'static,
) {
    let title: SharedString = title.into();
    let initial = initial.to_string();
    let input = cx.new(|cx| InputState::new(window, cx).default_value(initial));
    input.update(cx, |input, cx| {
        input.focus(window, cx);
        input.select_all(window, cx);
    });
    let save: Rc<SaveName> = Rc::new(save);
    let submit = {
        let (input, save) = (input.clone(), save.clone());
        move |window: &mut Window, cx: &mut App| {
            let text = input.read(cx).value().to_string();
            if save(text, window, cx) {
                window.close_dialog(cx);
            }
        }
    };
    let on_enter = submit.clone();
    let subscription = window.subscribe(&input, cx, move |_, event: &InputEvent, window, cx| {
        if matches!(event, InputEvent::PressEnter { .. }) {
            on_enter(window, cx);
        }
    });
    let subscription = Rc::new(subscription);
    window.open_dialog(cx, move |dialog, _, _| {
        let _keep = subscription.clone();
        let submit = submit.clone();
        dialog
            .title(title.clone())
            .w(px(420.))
            .child(Input::new(&input))
            .footer(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("cancel-name")
                            .ghost()
                            .label("Cancel")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("confirm-name")
                            .primary()
                            .label(action)
                            .on_click(move |_, window, cx| submit(window, cx)),
                    ),
            )
    });
}

/// The "Import cURL" dialog: paste a command, see parse errors in place.
pub fn open_curl_import(window: &mut Window, cx: &mut App) {
    let state = AppState::global(cx);
    let editor = cx.new(|cx| {
        EditorState::new(window, cx)
            .language("text")
            .soft_wrap(true)
            .line_number(false)
    });
    editor.update(cx, |e, cx| e.focus(window, cx));
    let error = cx.new(|_| None::<CurlImportError>);
    let decorations = editor.update(cx, |e, cx| e.create_decorations_collection(Vec::new(), cx));
    let import = {
        let (editor, error) = (editor.clone(), error.clone());
        move |window: &mut Window, cx: &mut App| {
            let text = editor.read(cx).value().to_string();
            let result = state.update(cx, |s, cx| s.replay_import_curl(&text, cx));
            match result {
                Ok(_) => window.close_dialog(cx),
                Err(err) => {
                    let danger = cx.theme().danger;
                    decorations.set(
                        err.range
                            .clone()
                            .map(|range| {
                                vec![TextDecoration::new(
                                    range,
                                    HighlightStyle {
                                        color: Some(danger),
                                        background_color: Some(danger.opacity(0.18)),
                                        ..Default::default()
                                    },
                                )]
                            })
                            .unwrap_or_default(),
                        cx,
                    );
                    error.update(cx, |e, cx| {
                        *e = Some(err);
                        cx.notify();
                    });
                }
            }
        }
    };
    window.open_dialog(cx, move |dialog, _, cx| {
        let import = import.clone();
        let message = error.read(cx).clone();
        let theme = cx.theme();
        dialog
            .title("Import cURL")
            .w(px(680.))
            .child(
                v_flex()
                    .gap_3()
                    .child(
                        div()
                            .text_xs()
                            .text_color(theme.muted_foreground)
                            .child("Paste a curl command line. It is parsed, never run; the request opens as a new session."),
                    )
                    .child(
                        div()
                            .h(px(200.))
                            .rounded_md()
                            .border_1()
                            .border_color(if message.is_some() {
                                theme.danger
                            } else {
                                theme.border
                            })
                            .font_family(theme.mono_font_family.clone())
                            .child(Editor::new(&editor).appearance(false).h_full()),
                    )
                    .when_some(message, |this, err| {
                        this.child(inline_message(MessageKind::Error, err.message, cx))
                    }),
            )
            .footer(
                h_flex()
                    .w_full()
                    .justify_end()
                    .gap_2()
                    .child(
                        Button::new("cancel-curl")
                            .ghost()
                            .label("Cancel")
                            .on_click(|_, window, cx| window.close_dialog(cx)),
                    )
                    .child(
                        Button::new("confirm-curl")
                            .primary()
                            .label("Import")
                            .on_click(move |_, window, cx| import(window, cx)),
                    ),
            )
    });
}
