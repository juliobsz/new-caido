//! Capture listeners on the shared engine, committed capture events and live
//! history refresh. This is the only place the desktop starts or stops
//! listeners.
//!
//! The project's listeners are the rows of the proxy settings draft
//! (`state/proxy_settings.rs`). Any number of them run at once on the open
//! project's engine. The first one started while the core's listener is
//! stopped becomes the core's *primary* listener (`WorkbenchCore` tracks
//! its state, storage failures and engine retirement); the others are
//! started and stopped directly on the [`EngineHandle`]. Their live state is
//! read back from `EngineHandle::listeners()` whenever the engine signals an
//! event, so a listener that stops on its own disappears from the page.

use std::collections::BTreeMap;
use std::net::SocketAddr;
#[cfg(test)]
use std::time::Duration;

use gpui_kit::*;
use workbench_core::browse::{self, LiveRefreshRequest};
use workbench_core::{CaptureConfig, InspectionTarget, ListenerInfo, ListenerState, StopCause};

use super::history::run_read;
use super::{AppState, ToastLevel};

/// A listener the desktop started for a settings row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RunningListener {
    pub listener_id: u64,
    pub bind_addr: SocketAddr,
}

/// A start or stop in flight for a row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Pending {
    Starting,
    Stopping,
}

/// What a listener row shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RowRun {
    Stopped,
    Starting,
    Running(SocketAddr),
    Stopping,
    /// Storage failed: admission closed until it is stopped.
    Failed,
}

impl RowRun {
    pub(crate) const fn is_active(self) -> bool {
        !matches!(self, Self::Stopped)
    }
}

/// Runtime state of the listener rows of the open project.
#[derive(Default)]
pub(crate) struct Listeners {
    /// Non-primary listeners started for a row (keyed by row key).
    running: BTreeMap<u64, RunningListener>,
    pending: BTreeMap<u64, Pending>,
    /// Last start or stop failure of a row.
    pub(crate) errors: BTreeMap<u64, String>,
    /// Row whose listener is the core's primary listener.
    primary_row: Option<u64>,
    /// Set while stopping everything after a storage failure.
    failure_stop: bool,
}

impl Listeners {
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }
}

impl AppState {
    // --- queries -------------------------------------------------------------

    /// Listeners running on the engine, in start order.
    pub(crate) fn engine_listeners(&self) -> Vec<ListenerInfo> {
        self.core
            .engine_handle()
            .filter(|engine| !engine.is_stopped())
            .map(|engine| engine.listeners())
            .unwrap_or_default()
    }

    /// Number of listeners accepting (or failed and awaiting stop).
    pub fn running_listener_count(&self) -> usize {
        let engine = self.engine_listeners().len();
        if engine == 0 && !self.core.listener_state().is_stopped() {
            1
        } else {
            engine
        }
    }

    /// Whether any listener runs or is starting or stopping.
    pub fn any_listener_active(&self) -> bool {
        !self.core.listener_state().is_stopped()
            || !self.listeners.pending.is_empty()
            || !self.engine_listeners().is_empty()
    }

    /// Whether a start or stop is in flight.
    pub fn listeners_transitioning(&self) -> bool {
        self.core.listener_state().is_transitioning()
            || !self.listeners.pending.is_empty()
            || self.inspect_resolving
    }

    /// State of the listener row `key`.
    pub(crate) fn row_run(&self, key: u64) -> RowRun {
        if self.listeners.primary_row == Some(key) {
            return match self.core.listener_state() {
                ListenerState::Stopped => RowRun::Stopped,
                ListenerState::Starting { .. } => RowRun::Starting,
                ListenerState::Listening { bind_addr, .. } => RowRun::Running(*bind_addr),
                ListenerState::Stopping { .. } => RowRun::Stopping,
                ListenerState::Failed { .. } => RowRun::Failed,
            };
        }
        match self.listeners.pending.get(&key) {
            Some(Pending::Starting) => return RowRun::Starting,
            Some(Pending::Stopping) => return RowRun::Stopping,
            None => {}
        }
        let Some(run) = self.listeners.running.get(&key) else {
            return RowRun::Stopped;
        };
        match self
            .engine_listeners()
            .into_iter()
            .find(|l| l.listener_id == run.listener_id)
        {
            Some(info) if info.failed => RowRun::Failed,
            Some(info) => RowRun::Running(info.bind_addr),
            None => RowRun::Stopped,
        }
    }

    /// Engine listener ID of the core's primary listener, if it runs.
    fn primary_listener_id(&self) -> Option<u64> {
        let bind = self.core.listener_state().bind_addr()?;
        self.engine_listeners()
            .into_iter()
            .find(|l| l.bind_addr == bind)
            .map(|l| l.listener_id)
    }

    /// Running listeners that belong to no row (started by a smoke run or
    /// an earlier row that was removed).
    pub(crate) fn other_listeners(&self) -> Vec<ListenerInfo> {
        let primary = self.primary_listener_id();
        let rows: Vec<u64> = self
            .proxy
            .draft
            .listeners
            .iter()
            .filter_map(|row| self.listeners.running.get(&row.key))
            .map(|r| r.listener_id)
            .collect();
        let primary_has_row = self
            .listeners
            .primary_row
            .is_some_and(|key| self.proxy.draft.listeners.iter().any(|r| r.key == key));
        self.engine_listeners()
            .into_iter()
            .filter(|l| !rows.contains(&l.listener_id))
            .filter(|l| !(primary_has_row && Some(l.listener_id) == primary))
            .collect()
    }

    /// Forgets rows whose listener is gone.
    fn prune_listeners(&mut self) {
        let live: Vec<u64> = self
            .engine_listeners()
            .into_iter()
            .map(|l| l.listener_id)
            .collect();
        let pending = &self.listeners.pending;
        self.listeners
            .running
            .retain(|key, run| pending.contains_key(key) || live.contains(&run.listener_id));
        if self.core.listener_state().is_stopped() {
            self.listeners.primary_row = None;
        }
    }

    // --- starting ------------------------------------------------------------

    /// Starts every stopped listener row.
    pub fn start_all_listeners(&mut self, cx: &mut Context<Self>) {
        let keys: Vec<u64> = self
            .proxy
            .draft
            .listeners
            .iter()
            .map(|row| row.key)
            .filter(|key| !self.row_run(*key).is_active())
            .collect();
        self.start_rows(keys, cx);
    }

    /// Starts the listener of one row.
    pub fn start_listener(&mut self, key: u64, cx: &mut Context<Self>) {
        if !self.row_run(key).is_active() {
            self.start_rows(vec![key], cx);
        }
    }

    /// Starts the rows marked "start with the project".
    pub(crate) fn auto_start_listeners(&mut self, cx: &mut Context<Self>) {
        let keys: Vec<u64> = self
            .proxy
            .draft
            .listeners
            .iter()
            .filter(|row| row.auto_start)
            .map(|row| row.key)
            .collect();
        if !keys.is_empty() {
            self.start_rows(keys, cx);
        }
    }

    fn start_rows(&mut self, keys: Vec<u64>, cx: &mut Context<Self>) {
        if self.quit_requested || self.inspect_resolving || keys.is_empty() {
            return;
        }
        // The core, not the snapshot: auto-start runs before the snapshot
        // of a just-opened project is refreshed.
        if self.core.project_info().is_none() {
            self.toast(
                ToastLevel::Error,
                "Open a project first: captured traffic is stored in the open project.",
                cx,
            );
            return;
        }
        self.with_inspection(cx, move |this, targets, cx| {
            for key in keys {
                this.start_row(key, targets.clone(), cx);
            }
        });
    }

    fn start_row(&mut self, key: u64, targets: Vec<InspectionTarget>, cx: &mut Context<Self>) {
        let Some((index, row)) = self
            .proxy
            .draft
            .listeners
            .iter()
            .enumerate()
            .find(|(_, row)| row.key == key)
        else {
            return;
        };
        let spec = match row.spec(index) {
            Ok(spec) => spec,
            Err(errors) => {
                let message = errors
                    .into_iter()
                    .map(|(_, msg)| msg)
                    .collect::<Vec<_>>()
                    .join("; ");
                self.listeners.errors.insert(key, message.clone());
                self.toast(
                    ToastLevel::Error,
                    format!("Could not start the listener: {message}"),
                    cx,
                );
                return;
            }
        };
        let mut config = CaptureConfig::from_spec(&spec);
        config.inspect = targets;
        self.listeners.errors.remove(&key);
        if self.core.listener_state().is_stopped() && self.listeners.primary_row.is_none() {
            self.listeners.primary_row = Some(key);
            self.start_primary(config, Some(key), cx);
        } else {
            self.start_secondary(key, config, cx);
        }
    }

    fn start_secondary(&mut self, key: u64, config: CaptureConfig, cx: &mut Context<Self>) {
        let Some(engine) = self.engine() else {
            self.listeners
                .errors
                .insert(key, "The project is busy; try again.".into());
            cx.notify();
            return;
        };
        self.listeners.pending.insert(key, Pending::Starting);
        cx.notify();
        let work = cx
            .background_executor()
            .spawn(async move { engine.start_listener_blocking(config) });
        cx.spawn(async move |this, cx| {
            let result = work.await;
            this.update(cx, |this, cx| {
                this.listeners.pending.remove(&key);
                match result {
                    Ok(info) => {
                        this.listeners.running.insert(
                            key,
                            RunningListener {
                                listener_id: info.listener_id,
                                bind_addr: info.bind_addr,
                            },
                        );
                        this.start_capture_watcher(cx);
                        this.sync_automation_hook();
                        this.toast(
                            ToastLevel::Success,
                            format!("Proxy listening on http://{}", info.bind_addr),
                            cx,
                        );
                    }
                    Err(err) => {
                        this.listeners.errors.insert(key, err.to_string());
                        this.toast(
                            ToastLevel::Error,
                            format!("Could not start the listener: {err}"),
                            cx,
                        );
                    }
                }
                this.refresh(cx);
                this.continue_quit(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Starts the core's primary listener with an explicit [`CaptureConfig`]
    /// (no settings row). Used by the smoke runs.
    pub fn start_capture_with(&mut self, config: CaptureConfig, cx: &mut Context<Self>) {
        self.start_primary(config, None, cx);
    }

    fn start_primary(&mut self, config: CaptureConfig, row: Option<u64>, cx: &mut Context<Self>) {
        if self.quit_requested {
            return;
        }
        let job = self.core.begin_start_capture(config);
        self.refresh(cx);
        let Ok(job) = job else {
            if let Some(key) = row {
                self.listeners.primary_row = None;
                if let Some(err) = self.core.listener_error() {
                    self.listeners.errors.insert(key, err.to_string());
                }
            }
            return;
        };
        let work = cx.background_executor().spawn(async move { job.run() });
        cx.spawn(async move |this, cx| {
            let outcome = work.await;
            this.update(cx, |this, cx| {
                let result = this.core.finish_start_capture(outcome);
                if result.is_ok() {
                    this.start_capture_watcher(cx);
                    this.sync_automation_hook();
                }
                this.refresh(cx);
                match result {
                    Ok(info) => this.toast(
                        ToastLevel::Success,
                        format!("Proxy listening on http://{}", info.bind_addr),
                        cx,
                    ),
                    Err(err) => {
                        if let Some(key) = row {
                            this.listeners.errors.insert(key, err.to_string());
                            if this.listeners.primary_row == Some(key) {
                                this.listeners.primary_row = None;
                            }
                        }
                        this.toast(
                            ToastLevel::Error,
                            format!("Could not start the proxy: {err}"),
                            cx,
                        )
                    }
                }
                this.continue_quit(cx);
            })
            .ok();
        })
        .detach();
    }

    // --- stopping ------------------------------------------------------------

    /// Stops the listener of one row.
    pub fn stop_listener(&mut self, key: u64, cx: &mut Context<Self>) {
        if self.listeners.primary_row == Some(key) {
            self.stop_capture(cx);
            return;
        }
        if self.listeners.pending.contains_key(&key) {
            return;
        }
        if let Some(run) = self.listeners.running.get(&key).copied() {
            self.stop_engine_listener(Some(key), run.listener_id, cx);
        }
    }

    /// Stops a running listener that has no row.
    pub fn stop_other_listener(&mut self, listener_id: u64, cx: &mut Context<Self>) {
        if Some(listener_id) == self.primary_listener_id() {
            self.stop_capture(cx);
        } else {
            self.stop_engine_listener(None, listener_id, cx);
        }
    }

    /// Stops every running listener.
    pub fn stop_all_listeners(&mut self, cx: &mut Context<Self>) {
        let primary = self.primary_listener_id();
        let rows: Vec<(u64, u64)> = self
            .listeners
            .running
            .iter()
            .filter(|(key, _)| !self.listeners.pending.contains_key(key))
            .map(|(key, run)| (*key, run.listener_id))
            .collect();
        let others: Vec<u64> = self
            .engine_listeners()
            .into_iter()
            .map(|l| l.listener_id)
            .filter(|id| Some(*id) != primary && !rows.iter().any(|(_, r)| r == id))
            .collect();
        for (key, id) in rows {
            self.stop_engine_listener(Some(key), id, cx);
        }
        for id in others {
            self.stop_engine_listener(None, id, cx);
        }
        if matches!(
            self.core.listener_state(),
            ListenerState::Listening { .. } | ListenerState::Failed { .. }
        ) {
            self.stop_capture(cx);
        }
    }

    fn stop_engine_listener(&mut self, row: Option<u64>, listener_id: u64, cx: &mut Context<Self>) {
        let Some(engine) = self.core.engine_handle() else {
            return;
        };
        if let Some(key) = row {
            self.listeners.pending.insert(key, Pending::Stopping);
        }
        cx.notify();
        let work = cx
            .background_executor()
            .spawn(async move { engine.stop_listener_blocking(listener_id, StopCause::Stop) });
        cx.spawn(async move |this, cx| {
            let report = work.await;
            this.update(cx, |this, cx| {
                if let Some(key) = row {
                    this.listeners.pending.remove(&key);
                    this.listeners.running.remove(&key);
                }
                this.live_refresh_needed = true;
                this.prune_listeners();
                this.refresh(cx);
                match report.and_then(|r| r.notice()) {
                    Some(notice) => this.toast(ToastLevel::Warning, notice, cx),
                    None => this.toast(ToastLevel::Info, "Listener stopped.", cx),
                }
                this.maybe_spawn_live_refresh(cx);
                this.continue_quit(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Stops the core's primary listener off the UI thread, flushing
    /// committed evidence and releasing the port while keeping the project
    /// open. Other listeners keep running unless storage failed.
    pub fn stop_capture(&mut self, cx: &mut Context<Self>) {
        let job = self.core.begin_stop_capture();
        self.refresh(cx);
        let Ok(Some(job)) = job else {
            return;
        };
        let work = cx.background_executor().spawn(async move { job.run() });
        cx.spawn(async move |this, cx| {
            let outcome = work.await;
            this.update(cx, |this, cx| {
                let report = this.core.finish_stop_capture(outcome);
                this.listeners.primary_row = None;
                this.live_refresh_needed = true;
                this.prune_listeners();
                if !this.any_listener_active() {
                    this.listeners.failure_stop = false;
                }
                this.refresh(cx);
                match report.notice() {
                    Some(notice) => this.toast(ToastLevel::Warning, notice, cx),
                    None => this.toast(ToastLevel::Info, "Proxy stopped.", cx),
                }
                this.maybe_spawn_live_refresh(cx);
                this.continue_quit(cx);
            })
            .ok();
        })
        .detach();
    }

    /// Starts every listener row, or stops every running listener. The top
    /// bar, palette and shortcut use this.
    pub fn toggle_capture(&mut self, cx: &mut Context<Self>) {
        if self.listeners_transitioning() {
            return;
        }
        if self.any_listener_active() {
            self.stop_all_listeners(cx);
        } else {
            self.start_all_listeners(cx);
        }
    }

    /// Points the first listener row at `bind` (smoke runs and tests use an
    /// ephemeral port).
    pub(crate) fn set_first_listener_bind(&mut self, bind: &str) {
        if let Some(row) = self.proxy.draft.listeners.first_mut() {
            row.bind = bind.to_string();
        }
        self.proxy.revision += 1;
    }

    // --- events --------------------------------------------------------------

    /// Applies committed capture events. After a storage failure every
    /// listener is stopped so their unfinished exchanges are finalized.
    pub(crate) fn on_capture_wake(&mut self, cx: &mut Context<Self>) {
        let had_events = self.core.poll_capture_events();
        let failed = self
            .core
            .engine_handle()
            .is_some_and(|engine| engine.storage_failed());
        self.prune_listeners();
        self.ensure_automation_hook();
        self.poll_passive_workflows(cx);
        if had_events {
            self.refresh(cx);
            self.maybe_spawn_live_refresh(cx);
        } else {
            cx.notify();
        }
        if self.core.project_busy() {
            return;
        }
        if failed && !self.listeners.failure_stop && self.any_listener_active() {
            self.listeners.failure_stop = true;
            self.stop_all_listeners(cx);
        } else if self.core.listener_state().is_failed() && !self.listeners.failure_stop {
            self.stop_capture(cx);
        }
    }

    /// Spawns (or replaces) a foreground watcher on the engine so newly
    /// committed traffic and listener transitions update the pages without
    /// busy-polling.
    ///
    /// Under the single-threaded test scheduler, OS threads may not wake a
    /// scheduler task, so test builds drive the same path with GPUI timers.
    #[cfg(not(test))]
    fn start_capture_watcher(&mut self, cx: &mut Context<Self>) {
        let Some(mut wake) = self.core.take_capture_wake() else {
            return;
        };
        self.capture_wake_task = Some(cx.spawn(async move |this, cx| {
            while wake.changed().await {
                let updated = this.update(cx, |this, cx| this.on_capture_wake(cx)).is_ok();
                if !updated {
                    break;
                }
            }
        }));
    }

    #[cfg(test)]
    fn start_capture_watcher(&mut self, cx: &mut Context<Self>) {
        self.capture_wake_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(10))
                    .await;
                let keep_going = this
                    .update(cx, |this, cx| {
                        this.on_capture_wake(cx);
                        this.any_listener_active()
                    })
                    .unwrap_or(false);
                if !keep_going {
                    break;
                }
            }
        }));
    }

    /// Issues a coalesced live history refresh when capture commits have
    /// arrived and no refresh is in flight.
    pub(crate) fn maybe_spawn_live_refresh(&mut self, cx: &mut Context<Self>) {
        if !self.live_refresh_needed {
            return;
        }
        let Some(browse) = self.browse.as_mut() else {
            return;
        };
        if self.history_filter.is_some() {
            // Any response, annotation or committed body window can change
            // membership. Coalesce arrivals during a page / anchor read.
            if !browse.session.page_loading() && !browse.session.anchor_pending() {
                self.live_refresh_needed = false;
                self.pending_updated_ids.clear();
                self.requery_filtered_history(cx);
            }
            return;
        }
        let updated_ids: Vec<_> = self.pending_updated_ids.iter().copied().collect();
        let Some(request) = browse.session.live_refresh_request(&updated_ids) else {
            return;
        };
        self.live_refresh_needed = false;
        self.pending_updated_ids.clear();
        self.spawn_live_refresh(request, cx);
    }

    fn spawn_live_refresh(&mut self, request: LiveRefreshRequest, cx: &mut Context<Self>) {
        let Some(browse) = self.browse.as_ref() else {
            return;
        };
        let reader = browse.history_reader.clone();
        let executor = cx.background_executor().clone();
        cx.spawn(async move |this, cx| {
            let req_for_read = request.clone();
            let Some((result, stats)) =
                run_read(executor, reader, move |r| req_for_read.run(r)).await
            else {
                return;
            };
            this.update(cx, |this, cx| {
                let Some(browse) = this.browse.as_mut() else {
                    return;
                };
                if browse.session.session() != request.session {
                    return;
                }
                browse.history_stats = stats;
                let prev_top = this.history_top;
                let (accepted, outcome) = browse.session.accept_live_refresh(request, result);
                if accepted == browse::Accepted::Applied {
                    if outcome.requery {
                        this.requery_filtered_history(cx);
                        cx.notify();
                        return;
                    }
                    if outcome.prepended > 0 && prev_top > 0 {
                        // Keep a user who scrolled away anchored on the same rows.
                        this.scroll_request = Some(prev_top + outcome.prepended);
                    }
                    if outcome.updated_selected
                        && let Some(detail_req) = browse.session.refresh_selected_detail()
                    {
                        this.spawn_detail(detail_req, cx);
                    }
                    if outcome.has_more {
                        this.live_refresh_needed = true;
                    }
                }
                this.refresh(cx);
                this.load_columns(cx);
                this.maybe_spawn_live_refresh(cx);
            })
            .ok();
        })
        .detach();
    }
}
