//! Shared project, loading and storage states for the results pages.

use crate::{
    pages::{PageId, results::Results},
    widgets::{MessageKind, empty_state, inline_message, page_header},
};
use gpui_kit::{
    component::{
        Sizable,
        button::{Button, ButtonVariants},
        h_flex, v_flex,
    },
    prelude::*,
    *,
};

pub(crate) fn shell(page: PageId, results: &Entity<Results>, cx: &App) -> Result<Div, AnyElement> {
    let state = results.read(cx);
    let meta = page.meta();
    let app = state.app.clone();
    let data = &state.data;
    let base = v_flex().size_full();
    let blank = if !app.read(cx).project_open() || app.read(cx).project_busy() {
        Some(
            empty_state(
                meta.icon,
                "No project open",
                "Open a project to work with its traffic and findings.",
                cx,
            )
            .child(
                Button::new("projects")
                    .small()
                    .primary()
                    .label("Open projects")
                    .on_click(move |_, _, cx| {
                        app.update(cx, |s, cx| s.navigate(PageId::Projects, cx))
                    }),
            ),
        )
    } else if data.loading {
        Some(empty_state(
            meta.icon,
            "Loading project…",
            "Reading checks and findings.",
            cx,
        ))
    } else if let Some(error) = &data.load_error {
        let results = results.clone();
        Some(
            empty_state(
                meta.icon,
                "Could not load project results",
                error.clone(),
                cx,
            )
            .child(
                Button::new("reload")
                    .small()
                    .outline()
                    .label("Try again")
                    .on_click(move |_, _, cx| results.update(cx, |s, cx| s.load(cx))),
            ),
        )
    } else {
        None
    };
    if let Some(blank) = blank {
        return Err(base
            .child(page_header(meta.icon, meta.title, meta.summary, cx))
            .child(blank)
            .into_any_element());
    }
    let results = results.clone();
    Ok(base.when_some(data.error.clone(), |base, e| {
        base.child(
            h_flex()
                .p_2()
                .gap_2()
                .child(inline_message(MessageKind::Error, e, cx))
                .child(
                    Button::new("retry")
                        .small()
                        .outline()
                        .label("Retry save")
                        .on_click(move |_, _, cx| results.update(cx, |s, cx| s.save(cx))),
                ),
        )
    }))
}
