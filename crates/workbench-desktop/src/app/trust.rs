//! Project local CA trust UI, background actions, and normal-window M3.1
//! trust smoke (`docs/specs/capture.md`, `docs/specs/desktop.md`).

use std::path::{Path, PathBuf};
use std::time::Duration;

use gpui_kit::{prelude::*, *};
use workbench_core::trust::{decode_public_certificate_pem, verify_public_export_bytes};
use workbench_core::{ExportFormat, ProjectState, TrustStatus};

use super::{MONO, WorkbenchView};

/// Mode of the M3.1 desktop trust smoke run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrustSmoke {
    Off,
    /// Create CA #1, export public PEM, regenerate to CA #2, optionally write
    /// CA #2 public PEM to `export_path`, verify persistence, and clean up.
    Full {
        export_path: Option<PathBuf>,
        cleanup: bool,
    },
    /// Verify a reopened project's CA is `Ready` with its persisted fingerprint.
    ReopenReady {
        cleanup: bool,
    },
    /// Verify a reopened project whose credential is absent reports an
    /// actionable `MissingPrivateKey` state while preserving its fingerprint.
    ReopenMissing,
}

impl WorkbenchView {
    pub(super) fn toggle_trust_panel(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.snapshot.project, ProjectState::Open(_)) {
            return;
        }
        self.trust_panel_open = !self.trust_panel_open;
        if !self.trust_panel_open {
            self.trust_confirm_regen = false;
        }
        cx.notify();
    }

    pub(super) fn open_trust_panel(&mut self, cx: &mut Context<Self>) {
        if !matches!(self.snapshot.project, ProjectState::Open(_)) {
            return;
        }
        self.trust_panel_open = true;
        cx.notify();
    }

    pub(super) fn create_project_ca(&mut self, cx: &mut Context<Self>) {
        if self.quit_requested {
            return;
        }
        self.trust_confirm_regen = false;
        let job = self.core.begin_create_ca();
        self.refresh(cx);
        let Ok(job) = job else {
            return;
        };
        let work = cx.background_executor().spawn(async move { job.run() });
        cx.spawn(async move |this, cx| {
            let outcome = work.await;
            this.update(cx, |this, cx| {
                let _ = this.core.finish_trust_job(outcome);
                this.refresh(cx);
                this.continue_quit(cx);
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn request_regenerate_ca(&mut self, cx: &mut Context<Self>) {
        if self.quit_requested {
            return;
        }
        if matches!(self.snapshot.trust, TrustStatus::Ready { .. }) && !self.trust_confirm_regen {
            self.trust_confirm_regen = true;
            cx.notify();
            return;
        }
        self.confirm_regenerate_ca(cx);
    }

    pub(super) fn cancel_regenerate_ca(&mut self, cx: &mut Context<Self>) {
        self.trust_confirm_regen = false;
        cx.notify();
    }

    pub(super) fn confirm_regenerate_ca(&mut self, cx: &mut Context<Self>) {
        if self.quit_requested {
            return;
        }
        self.trust_confirm_regen = false;
        let job = self.core.begin_regenerate_ca();
        self.refresh(cx);
        let Ok(job) = job else {
            return;
        };
        let work = cx.background_executor().spawn(async move { job.run() });
        cx.spawn(async move |this, cx| {
            let outcome = work.await;
            this.update(cx, |this, cx| {
                let _ = this.core.finish_trust_job(outcome);
                this.refresh(cx);
                this.continue_quit(cx);
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn refresh_trust_status(&mut self, cx: &mut Context<Self>) {
        if self.quit_requested {
            return;
        }
        let job = match self.core.begin_refresh_trust() {
            Ok(job) => job,
            Err(err) => {
                self.core.record_trust_error(err.to_string());
                self.refresh(cx);
                return;
            }
        };
        let work = cx.background_executor().spawn(async move { job.run() });
        cx.spawn(async move |this, cx| {
            let outcome = work.await;
            this.update(cx, |this, cx| {
                this.finish_trust_refresh(outcome, cx);
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn finish_trust_refresh(
        &mut self,
        outcome: workbench_core::TrustRefreshOutcome,
        cx: &mut Context<Self>,
    ) {
        self.core.finish_trust_refresh(outcome);
        self.refresh(cx);
    }

    pub(super) fn prompt_export_ca_cert(&mut self, cx: &mut Context<Self>) {
        if self.quit_requested {
            return;
        }
        let suggested = match self.snapshot.trust.identity() {
            Some(id) => format!(
                "workbench-local-ca-gen{}.{}",
                id.generation,
                ExportFormat::Pem.default_extension()
            ),
            None => {
                self.core.record_trust_error(
                    "Create a local project CA before exporting its public certificate.",
                );
                self.refresh(cx);
                return;
            }
        };
        let rx = cx.prompt_for_new_path(&self.dialog_directory(), Some(&suggested));
        cx.spawn(async move |this, cx| {
            let choice = rx.await;
            this.update(cx, |this, cx| match choice {
                Ok(Ok(Some(path))) => this.export_ca_cert_to(&path, ExportFormat::Pem, cx),
                Ok(Ok(None)) | Err(_) => {}
                Ok(Err(err)) => {
                    this.core
                        .record_trust_error(format!("Could not show the export dialog: {err}"));
                    this.refresh(cx);
                }
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn export_ca_cert_to(
        &mut self,
        path: &Path,
        format: ExportFormat,
        cx: &mut Context<Self>,
    ) {
        if self.quit_requested {
            return;
        }
        let identity = match self.core.project_ca_identity() {
            Ok(Some(id)) => id,
            Ok(None) => {
                self.core.record_trust_error(
                    "This project does not have a local CA yet. Create one first.",
                );
                self.refresh(cx);
                return;
            }
            Err(err) => {
                self.core
                    .record_trust_error(format!("Could not read project CA metadata: {err}"));
                self.refresh(cx);
                return;
            }
        };
        let target = path.to_path_buf();
        let work = cx.background_executor().spawn(async move {
            workbench_core::trust::write_public_certificate(&identity, &target, format)
        });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            this.update(cx, |this, cx| match result {
                Ok(receipt) => {
                    this.core.clear_trust_error();
                    let short = workbench_core::trust::format_fingerprint_colons(
                        &receipt.fingerprint_sha256[..16],
                    );
                    this.report(
                        format!(
                            "Exported public CA certificate ({} bytes, SHA-256 {short}) to {}",
                            receipt.byte_len,
                            receipt.path.display()
                        ),
                        cx,
                    );
                }
                Err(err) => {
                    this.core.record_trust_error(err.to_string());
                    this.refresh(cx);
                }
            })
            .ok();
        })
        .detach();
    }

    pub(super) fn copy_ca_fingerprint(&mut self, cx: &mut Context<Self>) {
        let Some(identity) = self.snapshot.trust.identity() else {
            return;
        };
        let fp = identity.formatted_fingerprint.clone();
        cx.write_to_clipboard(ClipboardItem::new_string(fp.clone()));
        self.report(format!("Copied CA SHA-256 fingerprint: {fp}"), cx);
    }

    pub(super) fn render_trust_toolbar_button(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !matches!(self.snapshot.project, ProjectState::Open(_)) {
            return None;
        }
        let trust = &self.snapshot.trust;
        let badge = trust.badge_label();
        let border = if trust.needs_attention() {
            rgb(0xf9e2af)
        } else if matches!(trust, TrustStatus::Ready { .. }) {
            rgb(0xa6e3a1)
        } else {
            rgb(0x45475a)
        };
        let text_color = if trust.needs_attention() {
            rgb(0xf9e2af)
        } else if matches!(trust, TrustStatus::Ready { .. }) {
            rgb(0xa6e3a1)
        } else {
            rgb(0xcdd6f4)
        };
        Some(
            div()
                .id("trust-toggle")
                .test_support()
                .role(Role::Button)
                .aria_label(format!("Project CA trust: {badge} (Ctrl+Shift+T)"))
                .cursor_pointer()
                .px_2()
                .rounded_sm()
                .border_1()
                .border_color(border)
                .text_color(text_color)
                .when(self.trust_panel_open, |d| d.bg(rgb(0x313244)))
                .hover(|d| d.bg(rgb(0x313244)))
                .on_click(cx.listener(|this, _, _w, cx| this.toggle_trust_panel(cx)))
                .child(badge)
                .into_any_element(),
        )
    }

    /// Actionable banner displayed automatically when an open project's CA
    /// requires rebinding or credential store unlock while the panel is closed.
    pub(super) fn render_trust_alert(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if self.trust_panel_open || !matches!(self.snapshot.project, ProjectState::Open(_)) {
            return None;
        }
        let message = if self.snapshot.trust.needs_attention() {
            self.snapshot.trust.detail_message()
        } else if let Some(err) = &self.snapshot.trust_error {
            err.clone()
        } else {
            return None;
        };
        Some(
            div()
                .id("trust-alert")
                .test_support()
                .role(Role::Alert)
                .aria_label(message.clone())
                .flex()
                .items_center()
                .justify_between()
                .gap_3()
                .mx_3()
                .my_1()
                .px_2()
                .py_1()
                .rounded_sm()
                .bg(rgb(0x3a3020))
                .text_color(rgb(0xf9e2af))
                .child(div().flex_1().min_w_0().child(message))
                .child(
                    div()
                        .id("trust-open-from-alert")
                        .test_support()
                        .role(Role::Button)
                        .aria_label("Open project CA trust panel")
                        .flex_shrink_0()
                        .cursor_pointer()
                        .px_2()
                        .rounded_sm()
                        .border_1()
                        .border_color(rgb(0xf9e2af))
                        .hover(|d| d.bg(rgb(0x4a3d28)))
                        .on_click(cx.listener(|this, _, _w, cx| this.open_trust_panel(cx)))
                        .child("Manage trust"),
                )
                .into_any_element(),
        )
    }

    pub(super) fn render_trust_panel(&self, cx: &mut Context<Self>) -> Option<AnyElement> {
        if !self.trust_panel_open || !matches!(self.snapshot.project, ProjectState::Open(_)) {
            return None;
        }
        let trust = &self.snapshot.trust;
        let busy = self.snapshot.trust_busy || self.core.project_busy();
        let status_msg = trust.detail_message();
        let status_color = if trust.needs_attention() {
            rgb(0xf9e2af)
        } else if matches!(trust, TrustStatus::Ready { .. }) {
            rgb(0xa6e3a1)
        } else {
            rgb(0xcdd6f4)
        };

        let mut actions = div().flex().items_center().flex_wrap().gap_2();
        match trust {
            TrustStatus::NotConfigured => {
                actions = actions.child(action_button(
                    "trust-create",
                    "Create local project CA",
                    "Create local CA",
                    rgb(0xa6e3a1),
                    !busy,
                    cx.listener(|this, _, _w, cx| this.create_project_ca(cx)),
                ));
            }
            TrustStatus::Ready { .. } => {
                actions = actions
                    .child(action_button(
                        "trust-export",
                        "Export public CA certificate (PEM)",
                        "Export public cert…",
                        rgb(0x89b4fa),
                        true,
                        cx.listener(|this, _, _w, cx| this.prompt_export_ca_cert(cx)),
                    ))
                    .child(action_button(
                        "trust-copy-fp",
                        "Copy CA SHA-256 fingerprint",
                        "Copy fingerprint",
                        rgb(0x94e2d5),
                        true,
                        cx.listener(|this, _, _w, cx| this.copy_ca_fingerprint(cx)),
                    ));
                if self.trust_confirm_regen {
                    actions = actions
                        .child(action_button(
                            "trust-confirm-regenerate",
                            "Confirm regenerating the local project CA (changes fingerprint)",
                            "Confirm regenerate (changes fingerprint)",
                            rgb(0xf38ba8),
                            !busy,
                            cx.listener(|this, _, _w, cx| this.confirm_regenerate_ca(cx)),
                        ))
                        .child(action_button(
                            "trust-cancel-regenerate",
                            "Cancel CA regeneration",
                            "Cancel",
                            rgb(0x6c7086),
                            true,
                            cx.listener(|this, _, _w, cx| this.cancel_regenerate_ca(cx)),
                        ));
                } else {
                    actions = actions.child(action_button(
                        "trust-regenerate",
                        "Regenerate local project CA (requires confirmation)",
                        "Regenerate CA…",
                        rgb(0xf9e2af),
                        !busy,
                        cx.listener(|this, _, _w, cx| this.request_regenerate_ca(cx)),
                    ));
                }
            }
            TrustStatus::MissingPrivateKey { .. } | TrustStatus::KeyMismatch { .. } => {
                actions = actions
                    .child(action_button(
                        "trust-regenerate",
                        "Rebind and regenerate local project CA",
                        "Rebind / regenerate CA",
                        rgb(0xf9e2af),
                        !busy,
                        cx.listener(|this, _, _w, cx| this.confirm_regenerate_ca(cx)),
                    ))
                    .child(action_button(
                        "trust-export",
                        "Export recorded public CA certificate (PEM)",
                        "Export public cert…",
                        rgb(0x89b4fa),
                        true,
                        cx.listener(|this, _, _w, cx| this.prompt_export_ca_cert(cx)),
                    ))
                    .child(action_button(
                        "trust-copy-fp",
                        "Copy recorded CA SHA-256 fingerprint",
                        "Copy fingerprint",
                        rgb(0x94e2d5),
                        true,
                        cx.listener(|this, _, _w, cx| this.copy_ca_fingerprint(cx)),
                    ))
                    .child(action_button(
                        "trust-refresh",
                        "Re-check OS credential store",
                        "Re-check store",
                        rgb(0x6c7086),
                        !busy,
                        cx.listener(|this, _, _w, cx| this.refresh_trust_status(cx)),
                    ));
            }
            TrustStatus::StoreUnavailable { identity, .. } => {
                actions = actions.child(action_button(
                    "trust-refresh",
                    "Re-check OS credential store",
                    "Re-check store",
                    rgb(0xf9e2af),
                    !busy,
                    cx.listener(|this, _, _w, cx| this.refresh_trust_status(cx)),
                ));
                if identity.is_some() {
                    actions = actions
                        .child(action_button(
                            "trust-export",
                            "Export recorded public CA certificate (PEM)",
                            "Export public cert…",
                            rgb(0x89b4fa),
                            true,
                            cx.listener(|this, _, _w, cx| this.prompt_export_ca_cert(cx)),
                        ))
                        .child(action_button(
                            "trust-copy-fp",
                            "Copy recorded CA SHA-256 fingerprint",
                            "Copy fingerprint",
                            rgb(0x94e2d5),
                            true,
                            cx.listener(|this, _, _w, cx| this.copy_ca_fingerprint(cx)),
                        ));
                }
            }
            TrustStatus::NoProject => {}
        }

        let mut panel = div()
            .id("trust-panel")
            .test_support()
            .role(Role::Region)
            .aria_label("Project CA trust")
            .flex()
            .flex_col()
            .gap_1()
            .mx_3()
            .my_1()
            .p_2()
            .rounded_sm()
            .bg(rgb(0x181825))
            .border_1()
            .border_color(if trust.needs_attention() {
                rgb(0xf9e2af)
            } else {
                rgb(0x45475a)
            })
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("Local project CA trust"),
                    )
                    .child(action_button(
                        "trust-close",
                        "Hide project CA trust panel",
                        "Hide",
                        rgb(0x45475a),
                        true,
                        cx.listener(|this, _, _w, cx| this.toggle_trust_panel(cx)),
                    )),
            )
            .child(
                div()
                    .id("trust-status")
                    .test_support()
                    .role(Role::Status)
                    .aria_label(status_msg.clone())
                    .text_xs()
                    .text_color(status_color)
                    .child(status_msg),
            );

        if let Some(id) = trust.identity() {
            let fp_text = format!("SHA-256: {}", id.formatted_fingerprint);
            let meta_text = format!(
                "Subject: {} · Generation #{} · OS key ref: {}",
                id.subject_cn, id.generation, id.credential_ref
            );
            panel = panel
                .child(
                    div()
                        .id("trust-fingerprint")
                        .test_support()
                        .role(Role::Label)
                        .aria_label(fp_text.clone())
                        .font_family(MONO)
                        .text_xs()
                        .text_color(rgb(0xcdd6f4))
                        .child(fp_text),
                )
                .child(
                    div()
                        .id("trust-meta")
                        .test_support()
                        .role(Role::Label)
                        .aria_label(meta_text.clone())
                        .text_xs()
                        .text_color(rgb(0x9399b2))
                        .child(meta_text),
                );
        }

        panel = panel.child(actions);

        if let Some(err) = &self.snapshot.trust_error {
            panel = panel.child(
                div()
                    .id("trust-error")
                    .test_support()
                    .role(Role::Alert)
                    .aria_label(err.clone())
                    .px_2()
                    .py_1()
                    .rounded_sm()
                    .bg(rgb(0x3b2030))
                    .text_color(rgb(0xf38ba8))
                    .text_xs()
                    .child(err.clone()),
            );
        }

        panel = panel.child(
            div()
                .id("trust-guide-hint")
                .text_xs()
                .text_color(rgb(0x9399b2))
                .child(
                    "Disposable browser trust: export the public .crt and import it only into a disposable Firefox profile (Settings → Privacy & Security → Certificates → Authorities → Import). Remove via Delete or Distrust and confirm website trust is cleared. See docs/trust-setup.md.",
                ),
        );

        Some(panel.into_any_element())
    }
}

fn action_button(
    id: &'static str,
    label: &'static str,
    text: &'static str,
    border: Rgba,
    enabled: bool,
    on_click: impl Fn(&ClickEvent, &mut Window, &mut App) + 'static,
) -> AnyElement {
    div()
        .id(id)
        .test_support()
        .role(Role::Button)
        .aria_label(label)
        .cursor_pointer()
        .px_2()
        .py_0p5()
        .rounded_sm()
        .border_1()
        .border_color(border)
        .text_xs()
        .hover(|d| d.bg(rgb(0x313244)))
        .when(enabled, |d| d.on_click(on_click))
        .child(text)
        .into_any_element()
}

// --- M3.1 normal-window desktop trust smoke ---------------------------------

pub(super) async fn smoke_trust(
    view: WeakEntity<WorkbenchView>,
    mode: TrustSmoke,
    cx: &mut AsyncApp,
) -> (Vec<String>, bool) {
    let limit = Duration::from_secs(20);
    let mut lines = Vec::new();
    match mode {
        TrustSmoke::Off => (lines, true),
        TrustSmoke::Full {
            export_path,
            cleanup,
        } => {
            let mut created_refs: Vec<String> = Vec::new();
            let _ = view.update(cx, |this, cx| {
                this.open_trust_panel(cx);
                this.create_project_ca(cx);
            });
            if !super::browse::wait_until(&view, cx, limit, |this| !this.core.trust_busy()).await {
                lines.push("CHECK FAILED: create CA job timed out".into());
                return (lines, false);
            }
            let first = view
                .read_with(cx, |this, _| {
                    (
                        this.core.trust_status().clone(),
                        this.core.trust_error().map(str::to_string),
                    )
                })
                .ok();
            let (fp1, ref1) = match first {
                Some((TrustStatus::Ready { identity, backend }, _)) => {
                    lines.push(format!(
                        "trust: created gen={} backend={} ref={} sha256={}",
                        identity.generation,
                        backend,
                        identity.credential_ref,
                        identity.formatted_fingerprint
                    ));
                    created_refs.push(identity.credential_ref.clone());
                    (identity.fingerprint_sha256, identity.credential_ref)
                }
                other => {
                    lines.push(format!(
                        "CHECK FAILED: create CA did not become Ready: {other:?}"
                    ));
                    return (lines, false);
                }
            };

            // Export public cert for gen 1 into a temp file and verify contents.
            let gen1_path =
                std::env::temp_dir().join(format!("wb-smoke-ca-gen1-{}.crt", std::process::id()));
            let export1 = view
                .read_with(cx, |this, _| {
                    this.core
                        .export_project_ca_certificate(&gen1_path, ExportFormat::Pem)
                })
                .ok();
            match export1 {
                Some(Ok(receipt)) => {
                    let bytes = std::fs::read(&gen1_path).unwrap_or_default();
                    let _ = std::fs::remove_file(&gen1_path);
                    if let Err(err) = verify_public_export_bytes(&bytes, ExportFormat::Pem, &fp1) {
                        lines.push(format!(
                            "CHECK FAILED: gen1 export verification failed: {err}"
                        ));
                        cleanup_smoke_refs(&view, cx, &created_refs, cleanup);
                        return (lines, false);
                    }
                    if decode_public_certificate_pem(&bytes).is_err() {
                        lines.push("CHECK FAILED: gen1 export PEM decode failed".into());
                        cleanup_smoke_refs(&view, cx, &created_refs, cleanup);
                        return (lines, false);
                    }
                    lines.push(format!(
                        "trust: exported gen=1 public PEM ({} bytes, verified no private key)",
                        receipt.byte_len
                    ));
                }
                other => {
                    let _ = std::fs::remove_file(&gen1_path);
                    lines.push(format!("CHECK FAILED: gen1 export failed: {other:?}"));
                    cleanup_smoke_refs(&view, cx, &created_refs, cleanup);
                    return (lines, false);
                }
            }

            // Explicit two-step regeneration in the desktop view.
            let _ = view.update(cx, |this, cx| this.request_regenerate_ca(cx));
            let awaiting_confirm = view
                .read_with(cx, |this, _| this.trust_confirm_regen)
                .unwrap_or(false);
            if !awaiting_confirm {
                lines.push(
                    "CHECK FAILED: Regenerate CA did not require explicit confirmation".into(),
                );
                cleanup_smoke_refs(&view, cx, &created_refs, cleanup);
                return (lines, false);
            }
            let _ = view.update(cx, |this, cx| this.confirm_regenerate_ca(cx));
            if !super::browse::wait_until(&view, cx, limit, |this| !this.core.trust_busy()).await {
                lines.push("CHECK FAILED: regenerate CA job timed out".into());
                cleanup_smoke_refs(&view, cx, &created_refs, cleanup);
                return (lines, false);
            }
            let second = view
                .read_with(cx, |this, _| {
                    (
                        this.core.trust_status().clone(),
                        this.core.trust_error().map(str::to_string),
                    )
                })
                .ok();
            let (fp2, ref2) = match second {
                Some((TrustStatus::Ready { identity, backend }, _)) => {
                    if identity.generation != 2
                        || identity.fingerprint_sha256 == fp1
                        || identity.credential_ref == ref1
                    {
                        lines.push(format!(
                            "CHECK FAILED: regenerate did not produce distinct gen=2 CA: {identity:?}"
                        ));
                        cleanup_smoke_refs(&view, cx, &created_refs, cleanup);
                        return (lines, false);
                    }
                    lines.push(format!(
                        "trust: regenerated gen={} backend={} ref={} sha256={}",
                        identity.generation,
                        backend,
                        identity.credential_ref,
                        identity.formatted_fingerprint
                    ));
                    created_refs.push(identity.credential_ref.clone());
                    (identity.fingerprint_sha256, identity.credential_ref)
                }
                other => {
                    lines.push(format!(
                        "CHECK FAILED: regenerate CA did not become Ready: {other:?}"
                    ));
                    cleanup_smoke_refs(&view, cx, &created_refs, cleanup);
                    return (lines, false);
                }
            };

            // Verify prior ref1 is still present in the store (copy-safety invariant).
            let ref1_preserved = view
                .read_with(cx, |this, _| {
                    this.core.credential_store().get(&ref1).is_ok()
                })
                .unwrap_or(false);
            if !ref1_preserved {
                lines.push(
                    "CHECK FAILED: regenerating deleted previous credential reference".into(),
                );
                cleanup_smoke_refs(&view, cx, &created_refs, cleanup);
                return (lines, false);
            }
            lines.push(format!(
                "trust: check: previous credential ref {ref1} preserved alongside {ref2}"
            ));
            // `ref1` has already been verified preserved; always delete `ref1`
            // from the smoke namespace so a `--smoke-trust-keep-creds` run
            // leaves only the active `ref2` for `--smoke-trust-reopen` to verify
            // and clean up.
            cleanup_smoke_refs(&view, cx, std::slice::from_ref(&ref1), true);
            created_refs.retain(|r| r != &ref1);

            if let Some(out_path) = export_path {
                let res = view
                    .read_with(cx, |this, _| {
                        this.core
                            .export_project_ca_certificate(&out_path, ExportFormat::Pem)
                    })
                    .ok();
                match res {
                    Some(Ok(receipt)) => {
                        let bytes = std::fs::read(&out_path).unwrap_or_default();
                        if let Err(err) =
                            verify_public_export_bytes(&bytes, ExportFormat::Pem, &fp2)
                        {
                            lines.push(format!(
                                "CHECK FAILED: gen2 export verification failed: {err}"
                            ));
                            cleanup_smoke_refs(&view, cx, &created_refs, cleanup);
                            return (lines, false);
                        }
                        lines.push(format!(
                            "trust: exported gen=2 public PEM to {} ({} bytes)",
                            receipt.path.display(),
                            receipt.byte_len
                        ));
                    }
                    other => {
                        lines.push(format!("CHECK FAILED: gen2 export failed: {other:?}"));
                        cleanup_smoke_refs(&view, cx, &created_refs, cleanup);
                        return (lines, false);
                    }
                }
            }

            cleanup_smoke_refs(&view, cx, &created_refs, cleanup);
            (lines, true)
        }
        TrustSmoke::ReopenReady { cleanup } => {
            let status = view
                .read_with(cx, |this, _| this.core.trust_status().clone())
                .ok();
            match status {
                Some(TrustStatus::Ready { identity, backend }) => {
                    lines.push(format!(
                        "trust: reopen ready gen={} backend={} ref={} sha256={}",
                        identity.generation,
                        backend,
                        identity.credential_ref,
                        identity.formatted_fingerprint
                    ));
                    let refs = vec![identity.credential_ref];
                    cleanup_smoke_refs(&view, cx, &refs, cleanup);
                    (lines, true)
                }
                other => {
                    lines.push(format!(
                        "CHECK FAILED: reopened project CA was not Ready: {other:?}"
                    ));
                    (lines, false)
                }
            }
        }
        TrustSmoke::ReopenMissing => {
            let status = view
                .read_with(cx, |this, _| this.core.trust_status().clone())
                .ok();
            match status {
                Some(TrustStatus::MissingPrivateKey {
                    identity,
                    backend,
                    message,
                }) => {
                    lines.push(format!(
                        "trust: reopen missing-key actionable gen={} backend={} sha256={} msg={message}",
                        identity.generation, backend, identity.formatted_fingerprint
                    ));
                    (lines, true)
                }
                other => {
                    lines.push(format!(
                        "CHECK FAILED: expected MissingPrivateKey on empty store, got: {other:?}"
                    ));
                    (lines, false)
                }
            }
        }
    }
}

fn cleanup_smoke_refs(
    view: &WeakEntity<WorkbenchView>,
    cx: &mut AsyncApp,
    refs: &[String],
    cleanup: bool,
) {
    if !cleanup {
        return;
    }
    let _ = view.read_with(cx, |this, _| {
        for r in refs {
            let _ = this.core.credential_store().delete(r);
        }
    });
}
