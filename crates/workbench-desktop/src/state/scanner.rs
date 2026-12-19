//! Offline policy review of already recorded messages. One paged history job
//! and one coalescing live subscriber can run per project. Neither sends HTTP.

use gpui_kit::*;
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
    time::Duration,
};
use workbench_core::{
    BodyCompleteness, EngineEvent, EngineEventRecv, EngineHandle, ExchangeId, ExchangeState,
    ListOrder, MessageRevision, ProjectError, ProjectReader,
    net::{HeaderList, ParsedRequest, ParsedResponse},
    tools::{
        findings::FindingStore,
        passive::{CustomCheck, Exchange, MAX_BODY, PassiveScanner, ScanControl, ScannerSettings},
    },
};

use super::{PageId, results::Results};
use crate::state::send_to::exchange_url;

pub(crate) const BUILTIN_CHECKS: &[(&str, &str, &str)] = &[
    (
        "header.csp",
        "Missing or permissive script policy",
        "Review script-src, default-src and nonce usage.",
    ),
    (
        "header.hsts",
        "Missing HTTPS persistence policy",
        "Require Strict-Transport-Security for HTTPS hosts.",
    ),
    (
        "header.nosniff",
        "MIME sniffing protection missing",
        "Send X-Content-Type-Options: nosniff.",
    ),
    (
        "header.frames",
        "Missing frame embedding restrictions",
        "Set CSP frame-ancestors for trusted origins.",
    ),
    (
        "header.referrer",
        "Permissive referrer policy",
        "Use a strict referrer policy.",
    ),
    (
        "cookie.flags",
        "Cookie attributes need review",
        "Set Secure, SameSite and HttpOnly where appropriate.",
    ),
    (
        "cors.credentials",
        "Credentialed CORS wildcard",
        "Allow only explicitly trusted origins.",
    ),
    (
        "cache.private",
        "Personalized content marked public",
        "Use private or no-store for personalized responses.",
    ),
    (
        "content.type",
        "Invalid or missing media type",
        "Send one valid Content-Type header.",
    ),
    (
        "privacy.url",
        "Sensitive URL field",
        "Keep credentials and sensitive parameters out of URLs.",
    ),
    (
        "privacy.email",
        "Possible personal email in response",
        "Confirm that publishing email addresses is necessary.",
    ),
    (
        "privacy.card",
        "Possible payment card data",
        "Mask payment details and review retention controls.",
    ),
    (
        "html.password-transport",
        "Password form uses cleartext",
        "Serve the page and submit the form over HTTPS.",
    ),
    (
        "html.password-autocomplete",
        "Password purpose unspecified",
        "Use autocomplete current-password or new-password.",
    ),
    (
        "html.mixed-content",
        "Cleartext subresource on HTTPS page",
        "Load resources over HTTPS.",
    ),
];

#[derive(Clone, Default, Serialize, Deserialize)]
pub(crate) struct Checks {
    pub settings: ScannerSettings,
    pub rules: BTreeMap<String, String>,
}

impl Checks {
    pub fn compile(&self) -> Result<PassiveScanner, String> {
        let mut scanner = PassiveScanner::default();
        for (id, json) in &self.rules {
            let rule = CustomCheck::from_json(json).map_err(|e| e.to_string())?;
            if id != &rule.rule().id {
                return Err(format!("Incorrect rule ID for {id}"));
            }
            scanner.register(rule)?;
        }
        scanner.settings = self.settings.clone();
        Ok(scanner)
    }

    pub fn edit(&mut self, old: Option<&str>, text: String) -> Result<String, String> {
        let check = CustomCheck::from_json(&text).map_err(|e| e.to_string())?;
        let id = check.rule().id.clone();
        if old != Some(&id) && self.rules.contains_key(&id) {
            return Err(format!("A check with ID “{id}” already exists."));
        }
        let mut updated = self.clone();
        if let Some(old) = old {
            updated.rules.remove(old);
            if updated.settings.disabled.remove(old) {
                updated.settings.disabled.insert(id.clone());
            }
        }
        updated.rules.insert(id.clone(), text);
        updated.compile()?;
        *self = updated;
        Ok(id)
    }
}

#[derive(Default)]
pub(crate) struct Scanner {
    pub checks: Checks,
    pub live: bool,
    subscription: Option<Task<()>>,
    engine: Option<EngineHandle>,
    pub control: Option<ScanControl>,
    pub progress: Option<Review>,
    pub error: Option<String>,
}

impl Drop for Scanner {
    fn drop(&mut self) {
        if let Some(control) = &self.control {
            control.cancel();
        }
    }
}

impl Scanner {
    pub fn needs_subscription(&self) -> bool {
        self.engine.as_ref().is_none_or(EngineHandle::is_stopped)
    }
}

#[derive(Default, Clone, Copy)]
pub(crate) struct Review {
    pub total: usize,
    pub completed: usize,
    pub skipped: usize,
    pub incomplete: usize,
    pub cancelled: bool,
}

impl Results {
    pub fn selection(&self, cx: &App) -> BTreeSet<ExchangeId> {
        let app = self.app.read(cx);
        let sent = app.inbox.items(PageId::Scanner);
        if !sent.is_empty() {
            sent.iter().map(|item| item.exchange_id).collect()
        } else if !app.export.marks.is_empty() {
            app.export.marks.clone()
        } else {
            app.selected_exchange().into_iter().collect()
        }
    }

    pub fn enable(&mut self, id: &str, enabled: bool, cx: &mut Context<Self>) {
        let disabled = &mut self.data.scanner.checks.settings.disabled;
        if enabled {
            disabled.remove(id);
        } else {
            disabled.insert(id.into());
        }
        self.save(cx);
    }

    /// Reconcile on a worker against the latest snapshot. If triage or a
    /// concurrent review won the race, retry against its committed store.
    async fn merge(this: &WeakEntity<Self>, epoch: u64, incoming: FindingStore, cx: &mut AsyncApp) {
        if incoming.is_empty() {
            return;
        }
        let incoming = Arc::new(incoming);
        while let Ok(Some(base)) =
            this.update(cx, |s, _| (epoch == s.epoch).then(|| s.data.store.clone()))
        {
            let previous = base.clone();
            let rows = incoming.clone();
            let merged = cx
                .background_spawn(async move {
                    if previous.is_empty() {
                        return rows;
                    }
                    let mut store = (*previous).clone();
                    for f in rows.list(&Default::default(), Default::default()) {
                        store.add(f.clone());
                    }
                    Arc::new(store)
                })
                .await;
            if this
                .update(cx, |s, cx| {
                    if !Arc::ptr_eq(&s.data.store, &base) {
                        return false;
                    }
                    s.data.store = merged;
                    s.save(cx);
                    true
                })
                .ok()
                != Some(false)
            {
                break;
            }
        }
    }

    pub fn scan(&mut self, selection: bool, cx: &mut Context<Self>) {
        if self.data.scanner.control.is_some() || !self.data.ready() {
            return;
        }
        let ids = selection.then(|| self.selection(cx).into_iter().collect::<Vec<_>>());
        let Some(engine) = self.app.update(cx, |s, _| s.engine()) else {
            self.data.scanner.error = Some("The project engine is busy. Try again shortly.".into());
            cx.notify();
            return;
        };
        let state = &mut self.data.scanner;
        let control = ScanControl::default();
        state.control = Some(control.clone());
        state.error = None;
        let checks = state.checks.clone();
        let total = ids
            .as_ref()
            .map_or_else(|| self.app.read(cx).snapshot().exchange_count, Vec::len);
        let mut progress = Review {
            total,
            ..Default::default()
        };
        state.progress = Some(progress);
        let epoch = self.epoch;
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let mut cursor = None;
            let mut batch = executor
                .spawn(async move {
                    let reader = engine.open_reader().map_err(|e| e.to_string())?;
                    if !selection {
                        progress.total = reader.exchange_count().map_err(|e| e.to_string())?;
                    }
                    Ok::<_, String>((reader, checks.compile()?, FindingStore::default(), progress))
                })
                .await;
            while let Ok((reader, scanner, mut findings, mut p)) = batch {
                if p.completed >= p.total || control.cancelled() {
                    p.cancelled = control.cancelled();
                    batch = Ok((reader, scanner, findings, p));
                    break;
                }
                let cancel = control.clone();
                let selected = ids
                    .as_ref()
                    .map(|v| v[p.completed..v.len().min(p.completed + 64)].to_vec());
                let page = executor
                    .spawn(async move {
                        let ids = if let Some(ids) = selected {
                            ids
                        } else {
                            let rows =
                                reader.list_exchanges(ListOrder::Descending, Some(64), cursor)?;
                            cursor = rows.last().map(|r| r.seq);
                            rows.into_iter().map(|row| row.id).collect()
                        };
                        if ids.is_empty() {
                            p.total = p.completed;
                        }
                        for id in ids {
                            if cancel.cancelled() {
                                break;
                            }
                            review(&reader, id, &scanner, &mut findings, &cancel, &mut p)?;
                        }
                        Ok::<_, ProjectError>((reader, scanner, findings, p, cursor))
                    })
                    .await;
                match page {
                    Ok((reader, scanner, findings, p, next)) => {
                        cursor = next;
                        batch = Ok((reader, scanner, findings, p));
                        if this
                            .update(cx, |this, cx| {
                                if this.epoch != epoch {
                                    return false;
                                }
                                this.data.scanner.progress = Some(p);
                                this.app.update(cx, |s, cx| {
                                    s.report(
                                        format!(
                                            "Passive scan · {} of {} exchanges",
                                            p.completed, p.total
                                        ),
                                        cx,
                                    )
                                });
                                cx.notify();
                                true
                            })
                            .ok()
                            != Some(true)
                        {
                            return;
                        }
                    }
                    Err(e) => {
                        batch = Err(e.to_string());
                        break;
                    }
                }
            }
            let mut completed = batch.map(|(_, _, store, p)| (store, p));
            if let Ok((store, _)) = &mut completed {
                Self::merge(&this, epoch, std::mem::take(store), cx).await;
            }
            this.update(cx, |this, cx| {
                if this.epoch != epoch {
                    return;
                }
                this.data.scanner.control = None;
                let message = match completed {
                    Ok((_, p)) => {
                        this.data.scanner.progress = Some(p);

                        format!(
                            "Scan {} · {} checked · {} skipped · {} incomplete checks",
                            if p.cancelled { "cancelled" } else { "complete" },
                            p.completed - p.skipped,
                            p.skipped,
                            p.incomplete
                        )
                    }
                    Err(e) => {
                        this.data.scanner.error = Some(e.clone());
                        format!("Scan failed. {e}")
                    }
                };
                this.app.update(cx, |s, cx| s.report(message, cx));
                cx.notify();
            })
            .ok();
        })
        .detach();
        cx.notify();
    }

    pub fn set_live(&mut self, live: bool, cx: &mut Context<Self>) {
        let state = &mut self.data.scanner;
        state.subscription = None;
        state.engine = None;
        state.live = live;
        cx.notify();
        if !live {
            return;
        }
        let Some(engine) = self.app.update(cx, |s, _| s.engine()) else {
            state.error = Some("Waiting for the project engine.".into());
            return;
        };
        state.engine = Some(engine.clone());
        state.error = None;
        let mut events = engine.subscribe();
        let epoch = self.epoch;
        let executor = cx.background_executor().clone();
        state.subscription = Some(cx.spawn(async move |this, cx| {
            loop {
                let first = events.recv().await;
                if engine.is_stopped() {
                    break;
                }
                executor.timer(Duration::from_millis(100)).await;
                let mut ids = BTreeSet::new();
                let mut lost = 0;
                for event in std::iter::once(first)
                    .chain(std::iter::from_fn(|| events.try_recv()))
                    .take(256)
                {
                    match event {
                        EngineEventRecv::Event(
                            EngineEvent::ExchangeRecorded { exchange_id, .. }
                            | EngineEvent::ExchangeUpdated { exchange_id, .. },
                        ) => {
                            ids.insert(exchange_id);
                        }
                        EngineEventRecv::Lagged(n) => lost += n,
                        EngineEventRecv::Closed => return,
                        _ => {}
                    }
                }
                if ids.is_empty() && lost == 0 {
                    continue;
                }
                let Ok(checks) = this.update(cx, |this, _| this.data.scanner.checks.clone()) else {
                    return;
                };
                let handle = engine.clone();
                let result = executor
                    .spawn(async move {
                        let reader = handle.open_reader().map_err(|e| e.to_string())?;
                        let scanner = checks.compile()?;
                        let mut store = FindingStore::default();
                        for id in ids {
                            review(
                                &reader,
                                id,
                                &scanner,
                                &mut store,
                                &ScanControl::default(),
                                &mut Review::default(),
                            )
                            .map_err(|e| e.to_string())?;
                        }
                        Ok::<_, String>(store)
                    })
                    .await;
                let error = match result {
                    Ok(store) => {
                        Self::merge(&this, epoch, store, cx).await;
                        None
                    }
                    Err(e) => Some(e),
                };
                if this
                    .update(cx, |this, cx| {
                        if lost > 0 {
                            this.data.scanner.error = Some(format!(
                                "Missed {lost} traffic updates. Scan all history to recover them."
                            ));
                        }
                        if let Some(e) = error {
                            this.data.scanner.error = Some(e);
                        }
                        cx.notify();
                    })
                    .is_err()
                {
                    break;
                }
            }
        }));
    }
}

fn headers(revision: &MessageRevision) -> HeaderList {
    HeaderList(
        revision
            .headers
            .iter()
            .map(|h| {
                (
                    h.name.clone(),
                    String::from_utf8_lossy(&h.value).into_owned(),
                )
            })
            .collect(),
    )
}

fn review(
    reader: &ProjectReader,
    id: ExchangeId,
    scanner: &PassiveScanner,
    store: &mut FindingStore,
    control: &ScanControl,
    progress: &mut Review,
) -> Result<(), ProjectError> {
    let detail = reader.read_exchange(id)?;
    let row = &detail.summary;
    progress.completed += 1;
    progress.skipped += 1;
    let Some(response) = detail.response else {
        return Ok(());
    };
    if row.state == ExchangeState::Active || row.method.eq_ignore_ascii_case("CONNECT") {
        return Ok(());
    }
    let Some(status) = response.status_code else {
        return Ok(());
    };
    let url = match &row.scheme {
        Some(scheme) => format!("{scheme}://{}{}", row.authority, row.path),
        None => exchange_url(&row.authority, &row.path),
    };
    let Ok(url) = url.parse() else { return Ok(()) };
    let request = ParsedRequest {
        method: row.method.clone(),
        target: row.path.clone(),
        version: detail.request.protocol_version.clone(),
        headers: headers(&detail.request),
        body: vec![],
    };
    let mut partial = false;
    let body = if let Some(meta) = &response.body {
        partial =
            meta.completeness != BodyCompleteness::Complete || meta.committed_len > MAX_BODY as u64;
        reader.read_body_range(meta.id, 0, MAX_BODY)?.bytes
    } else {
        vec![]
    };
    let response = ParsedResponse {
        version: response.protocol_version.clone(),
        status,
        reason: response.reason_phrase.clone().unwrap_or_default(),
        headers: headers(&response),
        body,
    };
    let Ok(mut exchange) = Exchange::new(id.as_i64(), row.started_at_ms, &url, &request, &response)
    else {
        return Ok(());
    };
    if partial {
        exchange = exchange.with_partial_body();
    }
    let p = scanner.scan_batch(&[exchange], store, control, |_| {});
    progress.skipped -= p.completed;
    progress.incomplete += p.incomplete_checks;
    Ok(())
}
