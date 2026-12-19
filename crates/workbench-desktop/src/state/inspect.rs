//! Explicit selected-host HTTPS inspection form and status indicator (M3.2,
//! `docs/specs/capture.md`, `docs/specs/desktop.md`).
//!
//! The engine intercepts every HTTPS `CONNECT` host with the project CA
//! (unless it is on the pass-through list). This form adds an optional
//! override: one host routed to a local origin and verified against the
//! roots the user gives. An empty form means no override; a partially
//! filled or invalid one refuses the start with an actionable error. The
//! indicator never shows payloads or root certificate contents, only the
//! selection itself.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use gpui_kit::*;
use workbench_core::{CaptureConfig, CaptureError, InspectionConfigError, InspectionTarget};

use super::AppState;

/// Placeholder of the host field.
pub(crate) const HOST_PLACEHOLDER: &str = "app.example.test:8443";
/// Placeholder of the local origin field.
pub(crate) const UPSTREAM_PLACEHOLDER: &str = "127.0.0.1:8443";
/// Placeholder of the roots path field.
pub(crate) const ROOTS_PLACEHOLDER: &str = "path to origin root CA .pem";
/// Indicator text without a local origin override.
pub(crate) const PASS_THROUGH_ONLY: &str = "No local origin override";

/// User-entered selection; edited only while the listener is stopped.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct InspectForm {
    pub host: String,
    pub upstream: String,
    pub roots: String,
}

/// What the form asks for when capture starts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum InspectRequest {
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
    /// Classifies the form without touching the file system. A partially
    /// filled form is refused with the error for its first missing field, so
    /// nothing is inspected on a guess and nothing is silently ignored.
    pub(crate) fn request(&self) -> Result<InspectRequest, InspectionConfigError> {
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
pub(crate) struct InspectIndicator {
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
pub(crate) fn indicator_text(hosts: &[String], selected: Option<&InspectIndicator>) -> String {
    if hosts.is_empty() {
        return PASS_THROUGH_ONLY.to_string();
    }
    match selected {
        Some(sel) if hosts.len() == 1 && hosts[0] == sel.authority => format!(
            "Routing {} → {} (origin verified with {})",
            sel.authority, sel.upstream, sel.roots_file
        ),
        _ => format!("Routing {} to a local origin", hosts.join(", ")),
    }
}

impl AppState {
    /// Whether the form may be edited: only while no listener runs.
    pub(crate) fn inspect_editable(&self) -> bool {
        !self.any_listener_active() && !self.inspect_resolving
    }

    /// Refuses a start because of an invalid selection: the reason appears in
    /// the listener alert and inline under the form; the listener stays
    /// stopped and no port is bound.
    pub(crate) fn refuse_inspection(&mut self, err: InspectionConfigError, cx: &mut Context<Self>) {
        self.inspect_error = Some(err.to_string());
        self.core
            .record_listener_error(&CaptureError::Inspection(err));
        self.refresh(cx);
    }

    /// Resolves the form into inspection overrides (reading the roots file
    /// off the UI thread) and passes them to `then`. A selection that fails
    /// validation refuses the start and `then` is not called.
    pub(crate) fn with_inspection(
        &mut self,
        cx: &mut Context<Self>,
        then: impl FnOnce(&mut Self, Vec<InspectionTarget>, &mut Context<Self>) + 'static,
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
            return then(self, Vec::new(), cx);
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
                if this.quit_requested {
                    this.refresh(cx);
                    return;
                }
                match target {
                    Ok(target) => {
                        this.inspect_selected = Some(InspectIndicator::new(&target, &roots));
                        this.inspect_error = None;
                        then(this, vec![target], cx);
                    }
                    Err(err) => this.refuse_inspection(err, cx),
                }
            })
            .ok();
        })
        .detach();
    }

    /// Applies the form to a validated listener config and starts it as the
    /// primary listener.
    #[allow(dead_code)]
    pub(crate) fn start_capture_with_selection(
        &mut self,
        mut config: CaptureConfig,
        cx: &mut Context<Self>,
    ) {
        self.with_inspection(cx, move |this, targets, cx| {
            config.inspect = targets;
            this.start_capture_with(config, cx);
        });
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
            "Routing app.m32.test:8443 → 127.0.0.1:8443 (origin verified with roots.pem)"
        );
        assert_eq!(
            indicator_text(&["other.test:1".into()], Some(&sel)),
            "Routing other.test:1 to a local origin"
        );
    }
}
