use std::sync::Arc;

use gpui_kit::*;
use workbench_core::intercept::{Decision, InterceptMessage, InterceptQueue, PendingItem};
use workbench_core::{EngineHandle, HookId};

use super::AppState;

#[derive(Default)]
pub(crate) struct InterceptState {
    pub queue: Option<Arc<InterceptQueue>>,
    pub hook: Option<HookId>,
    pub selected: Option<u64>,
    pub filter: String,
    pub error: Option<String>,
}

impl AppState {
    pub(crate) fn ensure_intercept(&mut self) -> Option<Arc<InterceptQueue>> {
        if self.intercept.queue.is_none() {
            let queue = Arc::new(InterceptQueue::default());
            let engine: EngineHandle = self.engine()?;
            self.intercept.hook = Some(engine.register_intercept(queue.clone()));
            self.intercept.queue = Some(queue);
        }
        self.intercept.queue.clone()
    }

    #[allow(dead_code)]
    pub(crate) fn intercept_items(&mut self) -> Vec<PendingItem> {
        self.ensure_intercept()
            .map(|q| q.pending())
            .unwrap_or_default()
    }

    pub(crate) fn toggle_intercept_requests(&mut self, cx: &mut Context<Self>) {
        if let Some(queue) = self.ensure_intercept() {
            queue.set_requests(!queue.requests_enabled());
            cx.notify();
        }
    }

    pub(crate) fn toggle_intercept_responses(&mut self, cx: &mut Context<Self>) {
        if let Some(queue) = self.ensure_intercept() {
            queue.set_responses(!queue.responses_enabled());
            cx.notify();
        }
    }

    pub(crate) fn set_intercept_filter(&mut self, value: String, cx: &mut Context<Self>) {
        self.intercept.filter = value.clone();
        if let Some(queue) = self.ensure_intercept() {
            self.intercept.error = queue.set_filter(value).err().map(|e| e.to_string());
        }
        cx.notify();
    }

    pub(crate) fn decide_intercept(&mut self, id: u64, decision: Decision, cx: &mut Context<Self>) {
        if let Some(queue) = self.ensure_intercept() {
            if let Err(error) = queue.decide(id, decision) {
                self.intercept.error = Some(error);
            } else {
                self.intercept.error = None;
                self.intercept.selected = None;
            }
            cx.notify();
        }
    }

    pub(crate) fn forward_all_intercepts(&mut self, cx: &mut Context<Self>) {
        if let Some(queue) = self.ensure_intercept() {
            queue.forward_all();
        }
        self.intercept.selected = None;
        cx.notify();
    }

    pub(crate) fn drop_all_intercepts(&mut self, cx: &mut Context<Self>) {
        if let Some(queue) = self.ensure_intercept() {
            queue.drop_all();
        }
        self.intercept.selected = None;
        cx.notify();
    }

    #[allow(dead_code)]
    pub(crate) fn selected_intercept(&mut self) -> Option<PendingItem> {
        let selected = self.intercept.selected;
        self.intercept_items()
            .into_iter()
            .find(|item| Some(item.id) == selected)
    }

    #[allow(dead_code)]
    pub(crate) fn set_intercept_response(
        &mut self,
        id: u64,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        if let Some(queue) = self.ensure_intercept() {
            let _ = queue.set_intercept_response(id, enabled);
        }
        cx.notify();
    }

    #[allow(dead_code)]
    pub(crate) fn edited_decision(raw: &str, item: &PendingItem) -> Result<Decision, String> {
        let message = match &item.message {
            InterceptMessage::Request(_) => InterceptMessage::Request(
                workbench_core::net::ParsedRequest::parse(raw.as_bytes())
                    .map_err(|e| e.to_string())?,
            ),
            InterceptMessage::Response(_) => InterceptMessage::Response(
                workbench_core::net::ParsedResponse::parse(raw.as_bytes())
                    .map_err(|e| e.to_string())?,
            ),
        };
        Ok(Decision::ForwardEdited(message))
    }
}
