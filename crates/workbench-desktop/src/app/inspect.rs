//! Explicit selected-host HTTPS inspection form and status indicator (M3.2,
//! `docs/specs/capture.md`, `docs/specs/desktop.md`).
//!
//! HTTPS `CONNECT` tunnels pass through opaquely unless the user fills in this
//! form before starting capture. An empty host field means no inspection; a
//! partially filled or invalid selection refuses the start with an actionable
//! error. While listening, an always-visible indicator names the inspected
//! host or states that every tunnel passes through. The indicator never shows
//! payloads or root certificate contents, only the selection itself.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use gpui_kit::{prelude::*, *};
use workbench_core::{CaptureConfig, CaptureError, InspectionConfigError, InspectionTarget};

use super::{InspectBackspace, MONO, WorkbenchView};

/// Placeholder of the host field.
pub(super) const HOST_PLACEHOLDER: &str = "app.example.test:8443";
/// Placeholder of the local origin field.
pub(super) const UPSTREAM_PLACEHOLDER: &str = "127.0.0.1:8443";
/// Placeholder of the roots path field.
pub(super) const ROOTS_PLACEHOLDER: &str = "path to origin root CA .pem";
/// Indicator text while every HTTPS tunnel passes through opaquely.
pub(super) const PASS_THROUGH_ONLY: &str = "HTTPS: pass-through only";

/// One editable field of the inspection form.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum InspectField {
    Host,
    Upstream,
    Roots,
}

impl InspectField {
    const fn id(self) -> &'static str {
        match self {
            Self::Host => "inspect-host",
            Self::Upstream => "inspect-upstream",
            Self::Roots => "inspect-roots",
        }
    }

    const fn label(self) -> &'static str {
        match self {
            Self::Host => "Inspect HTTPS host",
            Self::Upstream => "Local origin",
            Self::Roots => "Upstream root CA (PEM path)",
        }
    }

    const fn placeholder(self) -> &'static str {
        match self {
            Self::Host => HOST_PLACEHOLDER,
            Self::Upstream => UPSTREAM_PLACEHOLDER,
            Self::Roots => ROOTS_PLACEHOLDER,
        }
    }

    const fn width(self) -> f32 {
        match self {
            Self::Host => 170.,
            Self::Upstream => 120.,
            Self::Roots => 260.,
        }
    }
}

/// User-entered selection; edited only while the listener is stopped.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct InspectForm {
    pub host: String,
    pub upstream: String,
    pub roots: String,
}

/// What the form asks for when capture starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum InspectRequest {
    /// Every field is empty: pure pass-through.
    None,
    /// Every field is filled: read the roots file and build the target.
    Select {
        host: String,
        upstream: String,
        roots: PathBuf,
    },
}

impl InspectForm {
    pub(super) fn field_mut(&mut self, field: InspectField) -> &mut String {
        match field {
            InspectField::Host => &mut self.host,
            InspectField::Upstream => &mut self.upstream,
            InspectField::Roots => &mut self.roots,
        }
    }

    pub(super) fn field(&self, field: InspectField) -> &str {
        match field {
            InspectField::Host => &self.host,
            InspectField::Upstream => &self.upstream,
            InspectField::Roots => &self.roots,
        }
    }

    /// Classifies the form without touching the file system. A partially
    /// filled form is refused with the error for its first missing field, so
    /// nothing is inspected on a guess and nothing is silently ignored.
    pub(super) fn request(&self) -> Result<InspectRequest, InspectionConfigError> {
        let host = self.host.trim();
        let upstream = self.upstream.trim();
        let roots = self.roots.trim();
        if host.is_empty() && upstream.is_empty() && roots.is_empty() {
            return Ok(InspectRequest::None);
        }
        if host.is_empty() {
            return Err(InspectionConfigError::InvalidHost {
                input: String::new(),
                reason: "enter the host:port to inspect, such as app.example.test:8443, or clear the local origin and root CA fields to pass all HTTPS through".to_string(),
            });
        }
        if upstream.is_empty() {
            return Err(InspectionConfigError::InvalidUpstream {
                input: String::new(),
                reason: "enter the loopback ip:port your local origin listens on, such as 127.0.0.1:8443".to_string(),
            });
        }
        if roots.is_empty() {
            return Err(InspectionConfigError::InvalidRoots {
                reason: "enter the path of the PEM file holding the root certificate your local origin's certificate chains to".to_string(),
            });
        }
        Ok(InspectRequest::Select {
            host: host.to_string(),
            upstream: upstream.to_string(),
            roots: PathBuf::from(roots),
        })
    }
}

/// What the running-session indicator shows about a started selection.
/// Holds only the selection, never certificate contents.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct InspectIndicator {
    pub authority: String,
    pub upstream: SocketAddr,
    pub roots_file: String,
}

impl InspectIndicator {
    fn new(target: &InspectionTarget, roots: &Path) -> Self {
        Self {
            authority: target.authority(),
            upstream: target.upstream_addr(),
            roots_file: roots
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default(),
        }
    }
}

/// Indicator text for the running session's inspected hosts.
pub(super) fn indicator_text(hosts: &[String], selected: Option<&InspectIndicator>) -> String {
    if hosts.is_empty() {
        return PASS_THROUGH_ONLY.to_string();
    }
    match selected {
        Some(sel) if hosts.len() == 1 && hosts[0] == sel.authority => format!(
            "Inspecting HTTPS: {} → {} · all other HTTPS passes through",
            sel.authority, sel.upstream
        ),
        _ => format!(
            "Inspecting HTTPS: {} · all other HTTPS passes through",
            hosts.join(", ")
        ),
    }
}

impl WorkbenchView {
    /// Whether the form may be edited: only while stopped and not resolving.
    pub(super) fn inspect_editable(&self) -> bool {
        self.core.listener_state().is_stopped() && !self.inspect_resolving
    }

    fn inspect_type(&mut self, field: InspectField, text: &str, cx: &mut Context<Self>) {
        if !self.inspect_editable() {
            return;
        }
        self.inspect_form.field_mut(field).push_str(text);
        self.inspect_error = None;
        cx.notify();
    }

    pub(super) fn inspect_backspace(&mut self, field: InspectField, cx: &mut Context<Self>) {
        if !self.inspect_editable() {
            return;
        }
        self.inspect_form.field_mut(field).pop();
        self.inspect_error = None;
        cx.notify();
    }

    /// Refuses a start because of an invalid selection: the reason appears in
    /// the listener alert and inline under the form; the listener stays
    /// stopped and no port is bound.
    fn refuse_inspection(&mut self, err: InspectionConfigError, cx: &mut Context<Self>) {
        self.inspect_error = Some(err.to_string());
        self.core
            .record_listener_error(&CaptureError::Inspection(err));
        self.refresh(cx);
    }

    /// Applies the form to a validated listener config and starts capture.
    /// The roots file is read off the UI thread; a selection that fails
    /// validation refuses the start.
    pub(super) fn start_capture_with_selection(
        &mut self,
        mut config: CaptureConfig,
        cx: &mut Context<Self>,
    ) {
        let request = match self.inspect_form.request() {
            Ok(request) => request,
            Err(err) => return self.refuse_inspection(err, cx),
        };
        let InspectRequest::Select {
            host,
            upstream,
            roots,
        } = request
        else {
            self.inspect_selected = None;
            self.inspect_error = None;
            return self.start_capture_with(config, cx);
        };
        self.inspect_resolving = true;
        cx.notify();
        let work = cx.background_executor().spawn(async move {
            let target = InspectionTarget::from_roots_file(&host, &upstream, &roots);
            (target, roots)
        });
        cx.spawn(async move |this, cx| {
            let (target, roots) = work.await;
            this.update(cx, |this, cx| {
                this.inspect_resolving = false;
                if this.quit_requested || !this.core.listener_state().is_stopped() {
                    this.refresh(cx);
                    return;
                }
                match target {
                    Ok(target) => {
                        this.inspect_selected = Some(InspectIndicator::new(&target, &roots));
                        this.inspect_error = None;
                        config.inspect = vec![target];
                        this.start_capture_with(config, cx);
                    }
                    Err(err) => this.refuse_inspection(err, cx),
                }
            })
            .ok();
        })
        .detach();
    }

    fn render_inspect_input(
        &self,
        field: InspectField,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let focus = match field {
            InspectField::Host => &self.inspect_host_focus,
            InspectField::Upstream => &self.inspect_upstream_focus,
            InspectField::Roots => &self.inspect_roots_focus,
        };
        let focused = focus.is_focused(window);
        let editable = self.inspect_editable();
        let value = self.inspect_form.field(field).to_string();
        let display = if focused && editable {
            format!("{value}▏")
        } else if value.is_empty() {
            field.placeholder().to_string()
        } else {
            value.clone()
        };
        let label = if editable {
            field.label().to_string()
        } else {
            format!("{} (read-only while capture runs)", field.label())
        };
        let focus_for_click = focus.clone();
        div()
            .flex()
            .items_center()
            .gap_1()
            .child(
                div()
                    .text_xs()
                    .text_color(rgb(0x9399b2))
                    .child(field.label()),
            )
            .child(
                div()
                    .id(field.id())
                    .test_support()
                    .role(Role::TextInput)
                    .aria_label(label)
                    .aria_value(value.clone())
                    .aria_placeholder(field.placeholder())
                    .key_context("InspectInput")
                    .track_focus(focus)
                    .on_key_down(cx.listener(move |this, e: &KeyDownEvent, _w, cx| {
                        let m = &e.keystroke.modifiers;
                        if m.control || m.alt || m.platform {
                            return;
                        }
                        if let Some(ch) = &e.keystroke.key_char
                            && !ch.chars().any(char::is_control)
                        {
                            this.inspect_type(field, ch, cx);
                            cx.stop_propagation();
                        }
                    }))
                    .on_action(cx.listener(move |this, _: &InspectBackspace, _w, cx| {
                        this.inspect_backspace(field, cx);
                    }))
                    .on_click(cx.listener(move |_, _, w, cx| w.focus(&focus_for_click, cx)))
                    .w(px(field.width()))
                    .px_2()
                    .py_0p5()
                    .rounded_sm()
                    .font_family(MONO)
                    .text_xs()
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .bg(rgb(0x11111b))
                    .border_1()
                    .border_color(if focused {
                        rgb(0xf5c2e7)
                    } else {
                        rgb(0x45475a)
                    })
                    .when(!editable || value.is_empty(), |d| {
                        d.text_color(rgb(0x6c7086))
                    })
                    .when(!editable && !value.is_empty(), |d| {
                        d.text_color(rgb(0x9399b2))
                    })
                    .child(display),
            )
            .into_any_element()
    }

    /// Renders the selection form, its inline error and, while listening,
    /// the explicit inspection indicator.
    pub(super) fn render_inspect_controls(
        &self,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let host = self.render_inspect_input(InspectField::Host, window, cx);
        let upstream = self.render_inspect_input(InspectField::Upstream, window, cx);
        let roots = self.render_inspect_input(InspectField::Roots, window, cx);
        let listener = &self.snapshot.listener;
        let indicator = listener.is_listening().then(|| {
            let hosts = self.core.inspected_hosts();
            let text = indicator_text(&hosts, self.inspect_selected.as_ref());
            let color = if hosts.is_empty() {
                rgb(0xa6adc8)
            } else {
                rgb(0xf9e2af)
            };
            div()
                .id("inspect-status")
                .test_support()
                .role(Role::Status)
                .aria_label(text.clone())
                .px_2()
                .rounded_sm()
                .border_1()
                .border_color(color)
                .text_xs()
                .text_color(color)
                .child(text)
        });
        // Names the roots file only, never its contents.
        let roots_note = listener
            .is_listening()
            .then_some(self.inspect_selected.as_ref())
            .flatten()
            .filter(|sel| self.core.inspected_hosts().contains(&sel.authority))
            .map(|sel| {
                let text = format!("Upstream roots: {}", sel.roots_file);
                div()
                    .id("inspect-roots-file")
                    .test_support()
                    .role(Role::Label)
                    .aria_label(text.clone())
                    .text_xs()
                    .text_color(rgb(0x9399b2))
                    .child(text)
            });
        let hint = (!listener.is_listening()).then(|| {
            let text = if self.inspect_resolving {
                "Reading the upstream root CA file…"
            } else {
                "Leave the host empty to pass all HTTPS through"
            };
            div()
                .id("inspect-hint")
                .text_xs()
                .text_color(rgb(0x6c7086))
                .child(text)
        });
        let error = self.inspect_error.clone().map(|message| {
            div()
                .id("inspect-error")
                .test_support()
                .role(Role::Alert)
                .aria_label(message.clone())
                .px_3()
                .text_xs()
                .text_color(rgb(0xf38ba8))
                .child(message)
        });
        div()
            .id("inspect-controls")
            .role(Role::Group)
            .aria_label("HTTPS inspection selection")
            .flex()
            .flex_col()
            .bg(rgb(0x181825))
            .pb_1()
            .child(
                div()
                    .flex()
                    .flex_wrap()
                    .items_center()
                    .gap_2()
                    .px_3()
                    .child(host)
                    .child(upstream)
                    .child(roots)
                    .children(indicator)
                    .children(roots_note)
                    .children(hint),
            )
            .children(error)
            .into_any_element()
    }
}

#[cfg(test)]
mod tests {
    use super::{
        InspectForm, InspectIndicator, InspectRequest, InspectionConfigError, PASS_THROUGH_ONLY,
        indicator_text,
    };
    use std::path::PathBuf;

    fn form(host: &str, upstream: &str, roots: &str) -> InspectForm {
        InspectForm {
            host: host.into(),
            upstream: upstream.into(),
            roots: roots.into(),
        }
    }

    #[test]
    fn empty_form_requests_pass_through_only() {
        assert_eq!(form("", " ", "").request(), Ok(InspectRequest::None));
    }

    #[test]
    fn partially_filled_form_is_refused_for_its_first_missing_field() {
        assert!(matches!(
            form("", "127.0.0.1:8443", "").request(),
            Err(InspectionConfigError::InvalidHost { .. })
        ));
        assert!(matches!(
            form("app.m32.test:8443", "", "roots.pem").request(),
            Err(InspectionConfigError::InvalidUpstream { .. })
        ));
        assert!(matches!(
            form("app.m32.test:8443", "127.0.0.1:8443", "").request(),
            Err(InspectionConfigError::InvalidRoots { .. })
        ));
        assert_eq!(
            form(" app.m32.test:8443 ", "127.0.0.1:8443", "c:/r.pem").request(),
            Ok(InspectRequest::Select {
                host: "app.m32.test:8443".into(),
                upstream: "127.0.0.1:8443".into(),
                roots: PathBuf::from("c:/r.pem"),
            })
        );
    }

    #[test]
    fn indicator_names_the_selection_or_pass_through() {
        assert_eq!(indicator_text(&[], None), PASS_THROUGH_ONLY);
        let sel = InspectIndicator {
            authority: "app.m32.test:8443".into(),
            upstream: "127.0.0.1:8443".parse().unwrap(),
            roots_file: "roots.pem".into(),
        };
        assert_eq!(
            indicator_text(&["app.m32.test:8443".into()], Some(&sel)),
            "Inspecting HTTPS: app.m32.test:8443 → 127.0.0.1:8443 · all other HTTPS passes through"
        );
        assert_eq!(
            indicator_text(&["other.test:1".into()], Some(&sel)),
            "Inspecting HTTPS: other.test:1 · all other HTTPS passes through"
        );
    }
}
