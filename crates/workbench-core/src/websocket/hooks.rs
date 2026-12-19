//! Ordered message hooks and a cancellation-safe intercept queue.
use crate::engine::{EngineHandle, HookAction, HookFuture, HookId};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, atomic::Ordering};
use tokio::sync::{oneshot, watch};

use super::{Direction, WsContext, WsMessage};

pub trait WebSocketHooks: Send + Sync {
    fn on_message<'a>(
        &'a self,
        ctx: &'a WsContext,
        direction: Direction,
        message: &'a mut WsMessage,
    ) -> HookFuture<'a>;
}

pub(crate) type HookList = Vec<(HookId, Arc<dyn WebSocketHooks>)>;

impl EngineHandle {
    pub fn register_websocket_hook(&self, hook: Arc<dyn WebSocketHooks>) -> HookId {
        let id = HookId(self.core.next_hook.fetch_add(1, Ordering::Relaxed));
        self.core.websocket_hooks.write().unwrap().push((id, hook));
        id
    }
    pub fn unregister_websocket_hook(&self, id: HookId) -> bool {
        let mut hooks = self.core.websocket_hooks.write().unwrap();
        let before = hooks.len();
        hooks.retain(|(key, _)| *key != id);
        hooks.len() != before
    }
}

#[derive(Clone, Debug)]
pub struct PendingMessage {
    pub id: u64,
    pub context: WsContext,
    pub direction: Direction,
    pub message: WsMessage,
}

type Decision = Option<WsMessage>;
#[derive(Default)]
struct State {
    next: u64,
    enabled: bool,
    pending: BTreeMap<u64, (PendingMessage, oneshot::Sender<Decision>)>,
}

/// The switch and pending set share a lock so disabling cannot strand an
/// item. A decision removes its sender atomically. Dropping a paused hook
/// (listener shutdown, connection failure) also removes its pending entry.
pub struct WsInterceptQueue {
    state: Mutex<State>,
    changes: watch::Sender<u64>,
}

impl Default for WsInterceptQueue {
    fn default() -> Self {
        Self {
            state: Default::default(),
            changes: watch::channel(0).0,
        }
    }
}

impl WsInterceptQueue {
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }
    fn notify(&self) {
        self.changes.send_modify(|n| *n = n.wrapping_add(1));
    }
    pub fn enabled(&self) -> bool {
        self.state.lock().unwrap().enabled
    }
    pub fn set_enabled(&self, enabled: bool) {
        let mut state = self.state.lock().unwrap();
        state.enabled = enabled;
        if !enabled {
            for (_, (item, tx)) in std::mem::take(&mut state.pending) {
                let _ = tx.send(Some(item.message));
            }
        }
        drop(state);
        self.notify();
    }
    pub fn pending(&self) -> Vec<PendingMessage> {
        self.state
            .lock()
            .unwrap()
            .pending
            .values()
            .map(|(item, _)| item.clone())
            .collect()
    }
    fn decide(&self, id: u64, decision: impl FnOnce(WsMessage) -> Decision) -> bool {
        let item = self.state.lock().unwrap().pending.remove(&id);
        let Some((item, tx)) = item else {
            return false;
        };
        self.notify();
        tx.send(decision(item.message)).is_ok()
    }
    pub fn forward(&self, id: u64) -> bool {
        self.decide(id, Some)
    }
    pub fn edit(&self, id: u64, msg: WsMessage) -> bool {
        msg.validate().is_ok() && !msg.opcode.is_control() && self.decide(id, |_| Some(msg))
    }
    pub fn drop_message(&self, id: u64) -> bool {
        self.decide(id, |_| None)
    }
}

struct Waiting<'a>(&'a WsInterceptQueue, u64);
impl Drop for Waiting<'_> {
    fn drop(&mut self) {
        if self
            .0
            .state
            .lock()
            .unwrap()
            .pending
            .remove(&self.1)
            .is_some()
        {
            self.0.notify();
        }
    }
}

impl WebSocketHooks for WsInterceptQueue {
    fn on_message<'a>(
        &'a self,
        ctx: &'a WsContext,
        direction: Direction,
        message: &'a mut WsMessage,
    ) -> HookFuture<'a> {
        Box::pin(async move {
            let (tx, rx) = oneshot::channel();
            let id = {
                let mut state = self.state.lock().unwrap();
                // Do not block heartbeat or closing handshakes behind UI input.
                if !state.enabled || message.opcode.is_control() {
                    return HookAction::Continue;
                }
                state.next += 1;
                let id = state.next;
                state.pending.insert(
                    id,
                    (
                        PendingMessage {
                            id,
                            context: ctx.clone(),
                            direction,
                            message: message.clone(),
                        },
                        tx,
                    ),
                );
                id
            };
            let _waiting = Waiting(self, id);
            self.notify();
            match rx.await {
                Ok(Some(edited)) => {
                    *message = edited;
                    HookAction::Continue
                }
                _ => HookAction::Drop,
            }
        })
    }
}
