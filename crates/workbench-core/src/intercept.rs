//! Request and response interception queues.
//!
//! The queue is deliberately independent of a UI executor. A page owns an
//! `Arc<InterceptQueue>`, observes its broadcast events, and makes decisions
//! with `decide`. The proxy hook waits on a one-shot decision for each item.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::{Notify, broadcast, oneshot};

use crate::engine::{HookAction, HookContext, HookFuture, ProxyHooks};
use crate::net::{ParsedRequest, ParsedResponse};
use crate::project::{ExchangeId, MessageDirection};
use crate::tools::query::Query;

const EVENT_CAPACITY: usize = 128;

/// A message paused by the interceptor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum InterceptMessage {
    Request(ParsedRequest),
    Response(ParsedResponse),
}

impl InterceptMessage {
    pub fn direction(&self) -> MessageDirection {
        match self {
            Self::Request(_) => MessageDirection::Request,
            Self::Response(_) => MessageDirection::Response,
        }
    }
}

/// An item visible to the workbench while it is pending.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingItem {
    pub id: u64,
    pub exchange_id: ExchangeId,
    pub direction: MessageDirection,
    pub context: HookContext,
    pub message: InterceptMessage,
    /// Request items can opt in to holding the corresponding response too.
    pub intercept_response: bool,
}

/// A user's decision for a pending item.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    Forward,
    ForwardEdited(InterceptMessage),
    Drop,
}

/// What happens when the pending queue reaches its bound.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FullBehavior {
    PassThrough,
    Wait,
}

/// Changes emitted after a pending item is added, decided or released.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PendingEvent {
    Changed { pending: usize },
}

#[derive(Debug)]
struct Entry {
    item: PendingItem,
    tx: oneshot::Sender<Decision>,
}

#[derive(Debug)]
struct State {
    requests: bool,
    responses: bool,
    filter: Option<String>,
    max_pending: usize,
    full_behavior: FullBehavior,
    timeout: Option<Duration>,
    next_id: u64,
    pending: HashMap<u64, Entry>,
    response_for: HashSet<ExchangeId>,
}

/// A bounded, independently toggleable intercept queue.
pub struct InterceptQueue {
    state: Mutex<State>,
    changed: broadcast::Sender<PendingEvent>,
    capacity: Notify,
}

impl std::fmt::Debug for InterceptQueue {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("InterceptQueue")
            .field("pending", &self.pending().len())
            .finish()
    }
}

impl Default for InterceptQueue {
    fn default() -> Self {
        Self::new(64)
    }
}

impl InterceptQueue {
    pub fn new(max_pending: usize) -> Self {
        let (changed, _) = broadcast::channel(EVENT_CAPACITY);
        Self {
            state: Mutex::new(State {
                requests: false,
                responses: false,
                filter: None,
                max_pending: max_pending.max(1),
                full_behavior: FullBehavior::PassThrough,
                timeout: None,
                next_id: 1,
                pending: HashMap::new(),
                response_for: HashSet::new(),
            }),
            changed,
            capacity: Notify::new(),
        }
    }

    pub fn set_requests(&self, enabled: bool) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .requests = enabled;
        if !enabled {
            self.release_direction(MessageDirection::Request);
        }
    }

    pub fn set_responses(&self, enabled: bool) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .responses = enabled;
        if !enabled {
            self.release_direction(MessageDirection::Response);
        }
    }

    pub fn requests_enabled(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .requests
    }

    pub fn request_enabled(&self) -> bool {
        self.requests_enabled()
    }
    pub fn response_enabled(&self) -> bool {
        self.responses_enabled()
    }
    pub fn set_request_enabled(&self, enabled: bool) {
        self.set_requests(enabled);
    }
    pub fn set_response_enabled(&self, enabled: bool) {
        self.set_responses(enabled);
    }

    pub fn responses_enabled(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .responses
    }

    pub fn set_max_pending(&self, max_pending: usize) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .max_pending = max_pending.max(1);
        self.capacity.notify_waiters();
    }

    pub fn set_full_behavior(&self, behavior: FullBehavior) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .full_behavior = behavior;
        self.capacity.notify_waiters();
    }

    pub fn set_auto_forward_timeout(&self, timeout: Option<Duration>) {
        self.state.lock().unwrap_or_else(|p| p.into_inner()).timeout = timeout;
    }

    /// Compiles and stores a query-language filter. Empty input clears it.
    pub fn set_filter(
        &self,
        expression: impl Into<String>,
    ) -> Result<(), crate::tools::query::QueryError> {
        let expression = expression.into();
        if !expression.trim().is_empty() {
            Query::compile(&expression)?;
        }
        self.state.lock().unwrap_or_else(|p| p.into_inner()).filter =
            (!expression.trim().is_empty()).then_some(expression);
        Ok(())
    }

    pub fn filter(&self) -> Option<String> {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .filter
            .clone()
    }

    pub fn subscribe(&self) -> broadcast::Receiver<PendingEvent> {
        self.changed.subscribe()
    }

    pub fn pending(&self) -> Vec<PendingItem> {
        let mut items: Vec<_> = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .pending
            .values()
            .map(|e| e.item.clone())
            .collect();
        items.sort_by_key(|item| item.id);
        items
    }

    pub fn pending_items(&self) -> Vec<PendingItem> {
        self.pending()
    }

    pub fn set_intercept_response(&self, id: u64, enabled: bool) -> Result<(), String> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let item = state
            .pending
            .get_mut(&id)
            .ok_or_else(|| "pending item is no longer available".to_string())?;
        if item.item.direction != MessageDirection::Request {
            return Err("only request items can intercept their response".into());
        }
        item.item.intercept_response = enabled;
        Ok(())
    }

    pub fn decide(&self, id: u64, decision: Decision) -> Result<(), String> {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let direction = state
            .pending
            .get(&id)
            .ok_or_else(|| "pending item was already decided or is unknown".to_string())?
            .item
            .direction;
        if let Decision::ForwardEdited(message) = &decision
            && message.direction() != direction
        {
            return Err("edited message direction does not match pending item".into());
        }
        let entry = state.pending.remove(&id).expect("entry checked above");
        drop(state);
        if entry.item.direction == MessageDirection::Request && entry.item.intercept_response {
            self.state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .response_for
                .insert(entry.item.exchange_id);
        }
        let _ = entry.tx.send(decision);
        self.emit_changed();
        self.capacity.notify_one();
        Ok(())
    }

    pub fn forward_all(&self) {
        self.release_direction_any(Decision::Forward, None);
    }
    pub fn drop_all(&self) {
        self.release_direction_any(Decision::Drop, None);
    }

    fn release_direction(&self, direction: MessageDirection) {
        self.release_direction_any(Decision::Forward, Some(direction));
    }

    fn release_direction_any(&self, decision: Decision, direction: Option<MessageDirection>) {
        let entries = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let ids: Vec<_> = state
                .pending
                .iter()
                .filter(|(_, entry)| direction.is_none_or(|d| entry.item.direction == d))
                .map(|(id, _)| *id)
                .collect();
            ids.into_iter()
                .filter_map(|id| state.pending.remove(&id))
                .collect::<Vec<_>>()
        };
        for entry in entries {
            let _ = entry.tx.send(decision.clone());
        }
        self.emit_changed();
        self.capacity.notify_waiters();
    }

    fn emit_changed(&self) {
        let _ = self.changed.send(PendingEvent::Changed {
            pending: self.pending().len(),
        });
    }

    fn filter_matches(&self, ctx: &HookContext, message: &InterceptMessage) -> bool {
        let expression = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .filter
            .clone();
        let Some(expression) = expression else {
            return true;
        };
        // Query::compile above provides syntax validation. This small evaluator
        // handles live messages without requiring a project reader snapshot.
        let raw = match message {
            InterceptMessage::Request(req) => String::from_utf8_lossy(&req.to_bytes()).into_owned(),
            InterceptMessage::Response(resp) => {
                String::from_utf8_lossy(&resp.to_bytes()).into_owned()
            }
        };
        let lower = raw.to_ascii_lowercase();
        expression.split(" or ").any(|group| {
            group.split(" and ").all(|term| {
                let t = term.trim().trim_matches(['(', ')']);
                if t.eq_ignore_ascii_case("or") {
                    return true;
                }
                let parts: Vec<_> = t
                    .splitn(3, char::is_whitespace)
                    .filter(|x| !x.is_empty())
                    .collect();
                if parts.len() >= 3 {
                    let field = parts[0].to_ascii_lowercase();
                    let value = parts[2].trim_matches(['\'', '"']).to_ascii_lowercase();
                    let actual = match (message, field.as_str()) {
                        (InterceptMessage::Request(req), "req.method") => {
                            req.method.to_ascii_lowercase()
                        }
                        (InterceptMessage::Request(req), "req.host") => {
                            req.host().unwrap_or(&ctx.host).to_ascii_lowercase()
                        }
                        (InterceptMessage::Request(req), "req.path") => {
                            req.path().to_ascii_lowercase()
                        }
                        (InterceptMessage::Request(req), "req.body") => {
                            String::from_utf8_lossy(&req.body).to_ascii_lowercase()
                        }
                        (InterceptMessage::Response(resp), "resp.status") => {
                            resp.status.to_string()
                        }
                        (InterceptMessage::Response(resp), "resp.body") => {
                            String::from_utf8_lossy(&resp.body).to_ascii_lowercase()
                        }
                        _ => raw.to_ascii_lowercase(),
                    };
                    match parts[1].to_ascii_lowercase().as_str() {
                        "=" | "eq" => actual == value,
                        "!=" | "ne" => actual != value,
                        "contains" | "cont" | "~" => actual.contains(&value),
                        _ => false,
                    }
                } else {
                    lower.contains(&t.to_ascii_lowercase())
                }
            })
        })
    }

    async fn pause(&self, ctx: &HookContext, message: InterceptMessage) -> Option<Decision> {
        if !self.filter_matches(ctx, &message) {
            return None;
        }
        let rx = loop {
            let (enabled, full, receiver) = {
                let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                let enabled = match message.direction() {
                    MessageDirection::Request => state.requests,
                    MessageDirection::Response => state.responses,
                };
                if !enabled {
                    return None;
                }
                if state.pending.len() < state.max_pending {
                    let id = state.next_id;
                    state.next_id += 1;
                    let (tx, rx) = oneshot::channel();
                    state.pending.insert(
                        id,
                        Entry {
                            item: PendingItem {
                                id,
                                exchange_id: ctx.exchange_id,
                                direction: message.direction(),
                                context: ctx.clone(),
                                message: message.clone(),
                                intercept_response: false,
                            },
                            tx,
                        },
                    );
                    (true, state.full_behavior, Some(rx))
                } else {
                    (true, state.full_behavior, None)
                }
            };
            if !enabled {
                return None;
            }
            if receiver.is_some() {
                self.emit_changed();
                break receiver;
            }
            if full == FullBehavior::PassThrough {
                return None;
            }
            self.capacity.notified().await;
        };
        let rx = rx?;
        let timeout = self.state.lock().unwrap_or_else(|p| p.into_inner()).timeout;
        let decision = match timeout {
            Some(duration) => tokio::time::timeout(duration, rx)
                .await
                .ok()
                .and_then(Result::ok),
            None => rx.await.ok(),
        };
        decision.or(Some(Decision::Forward))
    }

    fn response_requested(&self, exchange_id: ExchangeId) -> bool {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .response_for
            .remove(&exchange_id)
    }
}

impl ProxyHooks for InterceptQueue {
    fn name(&self) -> &str {
        "intercept"
    }
    fn wants_requests(&self) -> bool {
        self.requests_enabled()
    }
    fn wants_responses(&self) -> bool {
        self.responses_enabled()
    }

    fn on_request<'a>(
        &'a self,
        ctx: &'a HookContext,
        request: &'a mut ParsedRequest,
    ) -> HookFuture<'a> {
        Box::pin(async move {
            let Some(decision) = self
                .pause(ctx, InterceptMessage::Request(request.clone()))
                .await
            else {
                return HookAction::Continue;
            };
            match decision {
                Decision::Forward => HookAction::Continue,
                Decision::Drop => HookAction::Drop,
                Decision::ForwardEdited(InterceptMessage::Request(edited)) => {
                    *request = edited;
                    HookAction::Continue
                }
                Decision::ForwardEdited(_) => HookAction::Drop,
            }
        })
    }

    fn on_response<'a>(
        &'a self,
        ctx: &'a HookContext,
        _request: &'a ParsedRequest,
        response: &'a mut ParsedResponse,
    ) -> HookFuture<'a> {
        Box::pin(async move {
            if !self.response_requested(ctx.exchange_id) && !self.responses_enabled() {
                return HookAction::Continue;
            }
            let Some(decision) = self
                .pause(ctx, InterceptMessage::Response(response.clone()))
                .await
            else {
                return HookAction::Continue;
            };
            match decision {
                Decision::Forward => HookAction::Continue,
                Decision::Drop => HookAction::Drop,
                Decision::ForwardEdited(InterceptMessage::Response(edited)) => {
                    *response = edited;
                    HookAction::Continue
                }
                Decision::ForwardEdited(_) => HookAction::Drop,
            }
        })
    }
}

impl crate::engine::EngineHandle {
    pub fn register_intercept(&self, queue: Arc<InterceptQueue>) -> crate::engine::HookId {
        self.register_hook(queue)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::engine::ProxyHooks;
    use std::net::{IpAddr, Ipv4Addr, SocketAddr};

    fn context() -> HookContext {
        HookContext {
            listener_id: 1,
            exchange_id: ExchangeId::from_raw(1),
            client_addr: SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1234),
            scheme: "http",
            host: "example.test".into(),
            port: 80,
        }
    }

    #[tokio::test]
    async fn pause_edit_forward_and_second_decision_fails() {
        let queue = Arc::new(InterceptQueue::new(2));
        queue.set_requests(true);
        let ctx = context();
        let request =
            ParsedRequest::parse(b"GET / HTTP/1.1\r\nHost: example.test\r\n\r\n").unwrap();
        let queue_task = queue.clone();
        let future = tokio::spawn(async move {
            let mut request = request;
            let result = queue_task.on_request(&ctx, &mut request).await;
            (result, request)
        });
        tokio::task::yield_now().await;
        let item = queue.pending().pop().unwrap();
        let edited =
            ParsedRequest::parse(b"GET /changed HTTP/1.1\r\nHost: example.test\r\n\r\n").unwrap();
        queue
            .decide(
                item.id,
                Decision::ForwardEdited(InterceptMessage::Request(edited)),
            )
            .unwrap();
        assert!(queue.decide(item.id, Decision::Forward).is_err());
        let (action, request) = future.await.unwrap();
        assert_eq!(action, HookAction::Continue);
        assert_eq!(request.target, "/changed");
    }

    #[tokio::test]
    async fn disabling_requests_releases_pending() {
        let queue = Arc::new(InterceptQueue::new(1));
        queue.set_requests(true);
        let ctx = context();
        let request = ParsedRequest::parse(b"GET / HTTP/1.1\r\n\r\n").unwrap();
        let queue_task = queue.clone();
        let future = tokio::spawn(async move {
            let mut request = request;
            queue_task.on_request(&ctx, &mut request).await
        });
        tokio::task::yield_now().await;
        assert_eq!(queue.pending().len(), 1);
        queue.set_requests(false);
        assert_eq!(future.await.unwrap(), HookAction::Continue);
    }
}
