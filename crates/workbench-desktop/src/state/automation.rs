//! Scripts, workflows and plugins of the open project
//! (`workbench_core::automation`).
//!
//! - `scripts`: the Rhai script library, compile checks and manual runs;
//! - `workflows`: workflow graphs, validation, manual and passive runs;
//! - `plugins`: installed plugins, the local catalog and plugin commands.
//!
//! Everything persists in the project's tool store. Manual runs work on a
//! [`Target`]: the newest exchange sent to the page, the HTTP history
//! selection, or a built-in sample request.

pub(crate) mod hook;
pub(crate) mod plugins;
pub(crate) mod scripts;
pub(crate) mod workflows;

use std::sync::{Arc, OnceLock};

use gpui_kit::*;
use workbench_core::net::{ParsedRequest, ParsedResponse};

use super::AppState;
use super::message::BodyLoad;
use super::send_to::raw_message;
use crate::pages::PageId;

/// Request used when nothing was sent to a page and nothing is selected.
pub(crate) const SAMPLE_REQUEST: &str = "POST /api/login?next=%2Fhome HTTP/1.1\r\nHost: app.example.com\r\nContent-Type: application/json\r\nX-API-Key: demo-key-123\r\nCookie: session=abc123\r\n\r\n{\"user\":\"alice\",\"password\":\"hunter2\"}";
pub(crate) const SAMPLE_RESPONSE: &str = "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nCache-Control: no-store\r\n\r\n{\"ok\":true,\"token\":\"eyJhbGciOiJIUzI1NiJ9.e30.sig\"}";

/// An exchange a script, workflow or plugin command runs on.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    /// Where it came from, for the run panel.
    pub label: String,
    pub request: String,
    pub response: Option<String>,
}

impl Target {
    pub(crate) fn sample() -> Self {
        Self {
            label: "Sample request".into(),
            request: SAMPLE_REQUEST.into(),
            response: Some(SAMPLE_RESPONSE.into()),
        }
    }

    pub(crate) fn parsed(&self) -> Result<(ParsedRequest, Option<ParsedResponse>), String> {
        let request = ParsedRequest::parse(self.request.as_bytes())
            .map_err(|e| format!("the request does not parse: {e}"))?;
        let response = match &self.response {
            Some(raw) => Some(
                ParsedResponse::parse(raw.as_bytes())
                    .map_err(|e| format!("the response does not parse: {e}"))?,
            ),
            None => None,
        };
        Ok((request, response))
    }
}

/// Shared Tokio runtime for workflow executors (they spawn blocking script
/// evaluation and need a Tokio context). Sends still run on the engine.
pub(crate) fn runtime() -> &'static tokio::runtime::Runtime {
    static RUNTIME: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RUNTIME.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .max_blocking_threads(2)
            .thread_name("wb-automation")
            .build()
            .expect("start the automation runtime")
    })
}

/// Per-project automation state.
#[derive(Default)]
pub(crate) struct AutomationState {
    pub(crate) scripts: scripts::ScriptsState,
    pub(crate) workflows: workflows::WorkflowsState,
    pub(crate) plugins: plugins::PluginsState,
    pub(crate) hook: hook::HookSlot,
}

impl AutomationState {
    /// `Some(stopped)` while the hook is registered.
    fn hook_registration(&self) -> Option<bool> {
        self.hook.registration_stopped()
    }
}

impl AppState {
    /// What a manual run on `page` works on: the chosen Send-to item, else
    /// the HTTP history selection (once its bodies loaded), else a sample.
    pub(crate) fn run_target(&self, page: PageId, sent_index: Option<usize>) -> Target {
        let items = self.inbox.items(page);
        if let Some(item) = sent_index
            .and_then(|i| items.get(i))
            .or_else(|| items.last())
        {
            return Target {
                label: format!("{} {} (sent from history)", item.method, item.url),
                request: item.request.clone(),
                response: item.response.clone(),
            };
        }
        if let Some(target) = self.selected_target() {
            return target;
        }
        Target::sample()
    }

    /// The selected history exchange with both bodies, if loaded.
    pub(crate) fn selected_target(&self) -> Option<Target> {
        let detail = self.loaded_detail()?;
        let body = |load: &BodyLoad| match load {
            BodyLoad::Ready(body) => Some(body.clone()),
            _ => None,
        };
        let request_body = body(&self.messages.request);
        let response_body = body(&self.messages.response);
        let request = raw_message(detail, &detail.request, request_body.as_deref());
        let response = detail
            .response
            .as_ref()
            .map(|r| raw_message(detail, r, response_body.as_deref()));
        Some(Target {
            label: format!(
                "{} {}{} (history selection)",
                detail.summary.method, detail.summary.authority, detail.summary.path
            ),
            request,
            response,
        })
    }

    /// Loads scripts, workflows and plugins of the open project.
    pub(crate) fn load_automation(&mut self, cx: &mut Context<Self>) {
        self.automation = AutomationState::default();
        if self.core.project_info().is_none() {
            return;
        }
        self.load_scripts();
        self.load_workflows();
        self.load_plugins(cx);
        self.sync_automation_hook();
    }

    /// Re-registers the automation hook after the engine changed.
    pub(crate) fn ensure_automation_hook(&mut self) {
        let stale = match &self.automation.hook_registration() {
            Some(stopped) => *stopped,
            None => true,
        };
        if stale {
            self.sync_automation_hook();
        }
    }

    /// The engine as a request sender for workflow send nodes and plugins.
    pub(crate) fn request_sender(&mut self) -> Option<Arc<dyn workbench_core::net::RequestSender>> {
        self.engine()
            .map(|engine| Arc::new(engine) as Arc<dyn workbench_core::net::RequestSender>)
    }
}

/// Doc id that sorts by creation time and never repeats in a process.
pub(crate) fn new_doc_id(prefix: &str) -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or_default();
    format!("{prefix}-{ms:x}-{}", NEXT.fetch_add(1, Ordering::Relaxed))
}

/// Writes a tool-store document off the UI thread so that the newest value
/// always lands last, however the background writes interleave.
#[derive(Clone, Default)]
pub(crate) struct LatestWriter {
    latest: Arc<std::sync::Mutex<Option<String>>>,
    lock: Arc<std::sync::Mutex<()>>,
}

impl LatestWriter {
    pub(crate) fn write<T: serde::Serialize, V: 'static>(
        &self,
        store: workbench_core::ToolStore,
        collection: &'static str,
        id: &'static str,
        value: &T,
        cx: &mut Context<V>,
    ) {
        let Ok(json) = serde_json::to_string(value) else {
            return;
        };
        *self.latest.lock().unwrap_or_else(|p| p.into_inner()) = Some(json);
        let this = self.clone();
        cx.background_executor()
            .spawn(async move {
                let _guard = this.lock.lock().unwrap_or_else(|p| p.into_inner());
                let next = this.latest.lock().unwrap_or_else(|p| p.into_inner()).take();
                if let Some(json) = next {
                    let _ = store.put_raw(collection, id, &json);
                }
            })
            .detach();
    }
}
