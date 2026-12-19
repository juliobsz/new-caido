//! M3.2 normal-window selected-host inspection smoke (`--smoke-inspect`).
//!
//! Runs through the real window and its normal controls, against owned
//! loopback origins only:
//!
//! 1. create the project CA through the Trust action (protected key);
//! 2. fill the inspection form (host, loopback origin, roots PEM path) and
//!    start capture with the toolbar toggle;
//! 3. an explicitly proxied client trusting only the project CA fetches the
//!    selected host: the exchange is captured with status and body, and the
//!    upstream is verified against the configured root;
//! 4. a second, unselected origin passes through opaquely (metadata only);
//! 5. Stop releases the port; capture restarts with a roots file the origin
//!    does not chain to, and the upstream is rejected as `unknown_issuer`
//!    with no HTTP request reaching the origin.
//!
//! Output lines carry statuses, sizes, categories and booleans only.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use gpui_kit::{AsyncApp, WeakEntity};
use workbench_core::browse::{BodyPane, DetailPane};
use workbench_core::https_fixture::{
    FIXTURE_RESPONSE_BODY, FIXTURE_SECRET_HEADER, OriginLeaf, OriginPki, https_via_proxy,
};
use workbench_core::{ErrorCategory, ExchangeState, ListOrder, TrustStatus};

use super::wait_until;
use crate::state::AppState;
use crate::state::inspect::{InspectForm, indicator_text};

/// Host the smoke's explicitly configured client opens.
const SMOKE_HOST: &str = "app.m32.test";
const SMOKE_HOST_PORT: &str = "app.m32.test:8443";

fn fill_and_start(view: &WeakEntity<AppState>, cx: &mut AsyncApp, upstream: String, roots: &Path) {
    let roots = roots.to_string_lossy().into_owned();
    let _ = view.update(cx, |this, cx| {
        this.inspect_form = InspectForm {
            host: SMOKE_HOST_PORT.into(),
            upstream,
            roots,
        };
        this.set_first_listener_bind("127.0.0.1:0");
        // Every other HTTPS host is intercepted by default; the unselected
        // loopback origin stays opaque through the pass-through list.
        if let Some(engine) = this.engine() {
            let mut settings = engine.settings();
            settings.pass_through = vec!["127.0.0.1".into()];
            let _ = engine.apply_settings(settings);
        }
        this.toggle_capture(cx);
    });
}

pub(crate) async fn smoke_inspect(
    view: WeakEntity<AppState>,
    browser_dir: Option<PathBuf>,
    cx: &mut AsyncApp,
) -> (Vec<String>, bool) {
    let limit = Duration::from_secs(15);
    let mut lines = Vec::new();
    macro_rules! fail {
        ($($arg:tt)*) => {{
            lines.push(format!("CHECK FAILED: {}", format!($($arg)*)));
            return (lines, false);
        }};
    }

    let Ok(Some(project_path)) = view.read_with(cx, |this, _| {
        this.core.project_info().map(|p| p.path.clone())
    }) else {
        fail!("no open project");
    };
    let work_dir = if let Some(dir) = &browser_dir {
        if std::fs::create_dir(dir).is_err() {
            fail!("browser smoke needs a new control directory");
        }
        dir.clone()
    } else {
        project_path
            .parent()
            .map_or_else(std::env::temp_dir, Path::to_path_buf)
    };

    // 1. Project CA through the Trust action.
    let _ = view.update(cx, |this, cx| this.create_project_ca(cx));
    if !wait_until(&view, cx, limit, |this| {
        matches!(this.core.trust_status(), TrustStatus::Ready { .. }) && !this.core.trust_busy()
    })
    .await
    {
        fail!("project CA did not become Ready");
    }
    let Ok(Ok(Some(identity))) = view.read_with(cx, |this, _| this.core.project_ca_identity())
    else {
        fail!("project CA identity unavailable");
    };
    lines.push(format!(
        "inspect: project CA #{} ready (fingerprint {})",
        identity.generation,
        identity.short_fingerprint()
    ));

    // Owned origins: the selected host and an unselected pass-through origin.
    let (pki, other_pki) = match (
        OriginPki::generate("selected"),
        OriginPki::generate("unselected"),
    ) {
        (Ok(a), Ok(b)) => (a, b),
        _ => fail!("origin PKI generation failed"),
    };
    let (origin, other) = match (
        pki.spawn_origin(SMOKE_HOST, OriginLeaf::Valid),
        other_pki.spawn_origin("127.0.0.1", OriginLeaf::Valid),
    ) {
        (Ok(a), Ok(b)) => (a, b),
        _ => fail!("owned origins failed to start"),
    };
    let roots_path = work_dir.join("m32-smoke-origin-root.pem");
    let unknown_roots_path = work_dir.join("m32-smoke-unrelated-root.pem");
    if std::fs::write(&roots_path, pki.root_pem()).is_err()
        || std::fs::write(&unknown_roots_path, other_pki.root_pem()).is_err()
    {
        fail!("could not write the public roots files");
    }

    // The engine inspects every CONNECT host by default; the unselected
    // origin is put on the pass-through list so it stays opaque.
    let pass_through = view.update(cx, |this, _| {
        let engine = this.core.engine().ok()?;
        let mut settings = engine.settings();
        settings.pass_through = vec!["127.0.0.1".to_string()];
        engine.apply_settings(settings).ok()
    });
    if !matches!(pass_through, Ok(Some(()))) {
        fail!("could not configure the pass-through host");
    }

    // 2. Fill the form and start with the toolbar toggle.
    fill_and_start(&view, cx, origin.addr().to_string(), &roots_path);
    if !wait_until(&view, cx, limit, |this| {
        this.core.listener_state().is_listening() || this.core.listener_error().is_some()
    })
    .await
    {
        fail!("listener did not start");
    }
    let Ok((listener, hosts, indicator, error)) = view.read_with(cx, |this, _| {
        let hosts = this.core.inspected_hosts();
        (
            this.core.listener_state().bind_addr(),
            hosts.clone(),
            indicator_text(&hosts, this.inspect_selected.as_ref()),
            this.core.listener_error().map(str::to_string),
        )
    }) else {
        fail!("view closed");
    };
    if let Some(error) = error {
        fail!("listener error: {error}");
    }
    let Some(listener) = listener else {
        fail!("listener has no address");
    };
    if hosts != [SMOKE_HOST_PORT.to_string()] {
        fail!("inspected hosts {hosts:?}");
    }
    lines.push(format!(
        "inspect: listening on http://{listener}; indicator: {indicator}"
    ));

    if let Some(dir) = browser_dir {
        let published = std::fs::write(dir.join("ca.der"), &identity.certificate_der)
            .and_then(|_| std::fs::write(dir.join("pending"), listener.to_string()))
            .and_then(|_| std::fs::rename(dir.join("pending"), dir.join("ready")));
        let deadline = Instant::now() + Duration::from_secs(180);
        let done = dir.join("done");
        while published.is_ok() && Instant::now() < deadline && !done.is_file() {
            if !view
                .read_with(cx, |this, _| this.core.listener_state().is_listening())
                .unwrap_or(false)
            {
                break;
            }
            cx.background_executor()
                .timer(Duration::from_millis(100))
                .await;
        }
        let completed = published.is_ok() && done.is_file();
        let _ = view.update(cx, |this, cx| this.stop_capture(cx));
        if !wait_until(&view, cx, limit, |this| {
            this.core.listener_state().is_stopped()
        })
        .await
        {
            fail!("browser listener did not stop");
        }
        if !completed {
            fail!("browser handshake failed or timed out");
        }
        let saved = view.update(cx, |this, _| {
            if this.core.listener_error().is_some() {
                return None;
            }
            let rows = this
                .core
                .list_exchanges(ListOrder::Ascending, None, None)
                .ok()?;
            let project = this.core.project_info()?.id.clone();
            for path in ["/m43/http", "/m43/https"] {
                let row = rows.iter().find(|row| {
                    row.path == path
                        && row.method == "GET"
                        && row.status_code == Some(200)
                        && row.state == ExchangeState::Complete
                        && if path == "/m43/https" {
                            row.authority == SMOKE_HOST_PORT
                        } else {
                            row.authority.starts_with("127.0.0.1:")
                        }
                })?;
                let annotation = workbench_core::Annotation {
                    color: None,
                    note: format!("fixture {path}"),
                };
                this.core
                    .save_annotation(&project, row.id, annotation)
                    .ok()?
                    .stored?;
            }
            Some(())
        });
        if !matches!(saved, Ok(Some(()))) {
            fail!("browser capture or annotation verification failed");
        }
        lines.push("browser: both fixture GETs complete and annotated".into());
        return (lines, true);
    }

    // 3 + 4. Explicitly proxied client: the selected host, then an unselected one.
    let project_ca_der = identity.certificate_der.clone();
    let other_root = other_pki.root_der();
    let other_addr = other.addr().to_string();
    let other_for_client = other_addr.clone();
    let (inspected, opaque) = cx
        .background_executor()
        .spawn(async move {
            let inspected = https_via_proxy(
                listener,
                SMOKE_HOST_PORT,
                SMOKE_HOST,
                SMOKE_HOST_PORT,
                &project_ca_der,
                "/m3.2/inspect?case=smoke",
            );
            let opaque = https_via_proxy(
                listener,
                &other_for_client,
                "127.0.0.1",
                &other_for_client,
                &other_root,
                "/m3.2/opaque",
            );
            (inspected, opaque)
        })
        .await;
    let (inspected, opaque) = match (inspected, opaque) {
        (Ok(a), Ok(b)) => (a, b),
        (a, b) => fail!("proxied clients: {a:?} / {b:?}"),
    };
    if inspected.status != 200
        || !inspected.body_matches_origin
        || inspected.presented_chain_len != 2
    {
        fail!("inspected reply {inspected:?}");
    }
    lines.push(format!(
        "inspect: client trusting only the project CA got status={} body_bytes={} body_matches_origin=true chain_len=2",
        inspected.status, inspected.body_len
    ));
    if opaque.status != 200 || !opaque.body_matches_origin {
        fail!("pass-through reply {opaque:?}");
    }
    lines.push(format!(
        "inspect: unselected origin passed through end to end status={} (client trusted only that origin's root)",
        opaque.status
    ));

    // Live history: inspected CONNECT, the captured GET, the opaque CONNECT.
    if !wait_until(&view, cx, limit, |this| {
        this.core
            .list_exchanges(ListOrder::Ascending, None, None)
            .is_ok_and(|rows| {
                rows.len() == 3 && rows.iter().all(|r| r.state != ExchangeState::Active)
            })
            && this
                .browse
                .as_ref()
                .is_some_and(|b| b.session.row_count() == 3)
    })
    .await
    {
        fail!("three settled rows did not appear in live history");
    }
    let Ok(Ok(rows)) = view.read_with(cx, |this, _| {
        this.core.list_exchanges(ListOrder::Ascending, None, None)
    }) else {
        fail!("history unavailable");
    };
    let (connect, get, tunnel) = (&rows[0], &rows[1], &rows[2]);
    let connect_reason = connect.terminal_reason.clone().unwrap_or_default();
    let rows_ok = connect.method == "CONNECT"
        && connect.authority == SMOKE_HOST_PORT
        && connect.state == ExchangeState::Complete
        && connect_reason.contains("upstream trust: verified")
        && connect_reason.contains("client trust: accepted")
        && get.method == "GET"
        && get.authority == SMOKE_HOST_PORT
        && get.path == "/m3.2/inspect?case=smoke"
        && get.status_code == Some(200)
        && get.state == ExchangeState::Complete
        && tunnel.method == "CONNECT"
        && tunnel.authority == other_addr
        && tunnel
            .terminal_reason
            .as_deref()
            .is_some_and(|r| r.contains("tunneled content was not captured"));
    if !rows_ok {
        fail!("history rows mismatch: {rows:?}");
    }
    lines.push(format!(
        "inspect: history seq={} CONNECT {} complete [{connect_reason}]",
        connect.seq, connect.authority
    ));
    lines.push(format!(
        "inspect: history seq={} GET {} status=200 complete (captured inside the inspected session)",
        get.seq, get.authority
    ));
    lines.push(format!(
        "inspect: history seq={} CONNECT <unselected origin> opaque, metadata only",
        tunnel.seq
    ));

    // Inspector: select the captured GET (row 1 counting from the newest).
    let get_id = get.id;
    let _ = view.update(cx, |this, cx| this.select_row(1, cx));
    if !wait_until(&view, cx, limit, |this| {
        this.browse.as_ref().is_some_and(|b| {
            matches!(b.session.detail(), DetailPane::Loaded(d)
                if d.detail.summary.id == get_id
                    && matches!(&d.body, BodyPane::Ready(w) if w.bytes == FIXTURE_RESPONSE_BODY))
        })
    })
    .await
    {
        fail!("inspector did not show the captured response body");
    }
    lines.push(format!(
        "inspect: inspector shows the captured response body ({} bytes)",
        FIXTURE_RESPONSE_BODY.len()
    ));
    let origin_requests_before = origin.requests();

    // 5. Stop, then restart with roots the origin does not chain to.
    let _ = view.update(cx, |this, cx| this.toggle_capture(cx));
    if !wait_until(&view, cx, limit, |this| {
        this.core.listener_state().is_stopped()
    })
    .await
    {
        fail!("listener did not stop");
    }
    if std::net::TcpListener::bind(listener).is_err() {
        fail!("{listener} not released after Stop");
    }
    lines.push(format!("inspect: Stop released {listener}"));
    fill_and_start(&view, cx, origin.addr().to_string(), &unknown_roots_path);
    if !wait_until(&view, cx, limit, |this| {
        this.core.listener_state().is_listening() || this.core.listener_error().is_some()
    })
    .await
    {
        fail!("listener did not restart");
    }
    let Ok(Some(listener)) = view.read_with(cx, |this, _| this.core.listener_state().bind_addr())
    else {
        fail!("listener failed to restart");
    };
    let project_ca_der = identity.certificate_der.clone();
    let rejected = cx
        .background_executor()
        .spawn(async move {
            https_via_proxy(
                listener,
                SMOKE_HOST_PORT,
                SMOKE_HOST,
                SMOKE_HOST_PORT,
                &project_ca_der,
                "/m3.2/inspect?case=rejected",
            )
        })
        .await;
    let rejected = match rejected {
        Ok(r) => r,
        Err(e) => fail!("rejected-case client: {e}"),
    };
    if rejected.status != 502 || rejected.rejected_category.as_deref() != Some("unknown_issuer") {
        fail!("rejected reply {rejected:?}");
    }
    if origin.requests() != origin_requests_before {
        fail!("an HTTP request reached the origin after a rejected upstream");
    }
    if !wait_until(&view, cx, limit, |this| {
        this.core
            .list_exchanges(ListOrder::Ascending, None, None)
            .is_ok_and(|rows| {
                rows.len() == 5 && rows.iter().all(|r| r.state != ExchangeState::Active)
            })
    })
    .await
    {
        fail!("rejected exchange did not settle");
    }
    let Ok(Ok(rows)) = view.read_with(cx, |this, _| {
        this.core.list_exchanges(ListOrder::Ascending, None, None)
    }) else {
        fail!("history unavailable");
    };
    let failed = &rows[4];
    let reason = failed.terminal_reason.clone().unwrap_or_default();
    if failed.state != ExchangeState::Failed
        || failed.error_category != Some(ErrorCategory::UpstreamConnectFailed)
        || !reason.contains("(unknown_issuer)")
    {
        fail!("rejected row {failed:?}");
    }
    lines.push(format!(
        "inspect: unrelated roots -> client got 502 category=unknown_issuer; origin HTTP requests unchanged ({origin_requests_before}); history seq={} failed [{reason}]",
        failed.seq
    ));

    // Diagnostics stay free of payloads, secrets and key material.
    let Ok(diagnostics) = view.read_with(cx, |this, _| {
        format!(
            "{} {:?} {}",
            this.core.snapshot().status_line,
            this.core.listener_error(),
            rows.iter()
                .filter_map(|r| r.terminal_reason.clone())
                .collect::<Vec<_>>()
                .join(" ")
        )
    }) else {
        fail!("view closed");
    };
    let body_text = String::from_utf8_lossy(FIXTURE_RESPONSE_BODY);
    if diagnostics.contains(FIXTURE_SECRET_HEADER)
        || diagnostics.contains(body_text.trim())
        || diagnostics.contains("PRIVATE KEY")
    {
        fail!("diagnostics carry payload or secret material");
    }
    lines
        .push("inspect: check: diagnostics carry no payload, secret header or key material".into());

    let _ = view.update(cx, |this, cx| this.toggle_capture(cx));
    if !wait_until(&view, cx, limit, |this| {
        this.core.listener_state().is_stopped()
    })
    .await
    {
        fail!("listener did not stop at the end");
    }
    let _ = std::fs::remove_file(&roots_path);
    let _ = std::fs::remove_file(&unknown_roots_path);
    drop(other);
    drop(origin);
    (lines, true)
}
