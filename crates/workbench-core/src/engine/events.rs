//! Engine event bus.
//!
//! Every committed exchange change, listener transition and storage failure
//! is published twice: into a bounded coalescing queue drained by
//! [`WorkbenchCore`](crate::WorkbenchCore) (with an executor-agnostic wake),
//! and on a broadcast channel any page or tool can subscribe to with
//! [`EngineHandle::subscribe`](super::EngineHandle::subscribe).

use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use tokio::sync::{broadcast, watch};

use crate::project::{ExchangeId, ProjectId};

/// Capacity of the broadcast channel; slow subscribers see `lagged`.
const BROADCAST_CAPACITY: usize = 1024;

/// A committed state change in the engine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EngineEvent {
    /// A new exchange row was committed.
    ExchangeRecorded {
        project_id: ProjectId,
        exchange_id: ExchangeId,
        seq: i64,
        /// Listener that captured it; `None` for outbound sends.
        listener_id: Option<u64>,
        /// Producing tool (`proxy`, `replay`, …).
        source: String,
    },
    /// A response, body bytes, terminal state or derived revision of an
    /// exchange was committed.
    ExchangeUpdated {
        project_id: ProjectId,
        exchange_id: ExchangeId,
    },
    WebSocketConnected {
        exchange_id: ExchangeId,
    },
    WebSocketMessage {
        exchange_id: ExchangeId,
        message_id: i64,
    },
    WebSocketClosed {
        exchange_id: ExchangeId,
    },
    ListenerStarted {
        listener_id: u64,
        bind_addr: SocketAddr,
    },
    ListenerStopped {
        listener_id: u64,
        bind_addr: SocketAddr,
    },
    /// Storage failed: every listener stopped admission. The engine must be
    /// stopped and restarted (closing the project does this).
    StorageFailed {
        project_id: ProjectId,
        message: String,
    },
    /// A non-fatal engine error worth showing (for example a settings file
    /// that could not be loaded).
    Error {
        message: String,
    },
}

/// Legacy name used by the capture API.
pub type CaptureEvent = EngineEvent;

/// Bounded queue of events for the core plus a broadcast for subscribers.
#[derive(Debug)]
pub struct EventBus {
    capacity: usize,
    events: Mutex<VecDeque<EngineEvent>>,
    dropped: Mutex<usize>,
    wake_tx: watch::Sender<u64>,
    broadcast: broadcast::Sender<EngineEvent>,
}

impl EventBus {
    pub(crate) fn new(capacity: usize) -> (Arc<Self>, watch::Receiver<u64>) {
        let (wake_tx, wake_rx) = watch::channel(0u64);
        let (broadcast, _) = broadcast::channel(BROADCAST_CAPACITY);
        let bus = Arc::new(Self {
            capacity: capacity.max(1),
            events: Mutex::new(VecDeque::with_capacity(capacity.max(1))),
            dropped: Mutex::new(0),
            wake_tx,
            broadcast,
        });
        (bus, wake_rx)
    }

    pub(crate) fn push(&self, event: EngineEvent) {
        let _ = self.broadcast.send(event.clone());
        {
            let mut queue = self.events.lock().unwrap_or_else(|p| p.into_inner());
            if queue.len() == self.capacity {
                // Never evict a storage failure: it must stay visible.
                let victim = queue
                    .iter()
                    .position(|e| !matches!(e, EngineEvent::StorageFailed { .. }));
                match victim {
                    Some(index) => {
                        queue.remove(index);
                    }
                    None => {
                        queue.pop_front();
                    }
                }
                let mut dropped = self.dropped.lock().unwrap_or_else(|p| p.into_inner());
                *dropped = dropped.saturating_add(1);
            }
            queue.push_back(event);
        }
        self.wake_tx.send_modify(|seq| *seq = seq.wrapping_add(1));
    }

    /// Takes queued events and the number evicted since the last drain.
    pub(crate) fn drain(&self) -> (Vec<EngineEvent>, usize) {
        let events = {
            let mut queue = self.events.lock().unwrap_or_else(|p| p.into_inner());
            queue.drain(..).collect()
        };
        let dropped = std::mem::take(&mut *self.dropped.lock().unwrap_or_else(|p| p.into_inner()));
        (events, dropped)
    }

    pub(crate) fn wake(&self) -> watch::Receiver<u64> {
        self.wake_tx.subscribe()
    }

    pub(crate) fn subscribe(&self) -> EngineEvents {
        EngineEvents {
            rx: self.broadcast.subscribe(),
        }
    }
}

/// A subscription to engine events. Works on any executor.
#[derive(Debug)]
pub struct EngineEvents {
    rx: broadcast::Receiver<EngineEvent>,
}

/// Result of [`EngineEvents::recv`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum EngineEventRecv {
    Event(EngineEvent),
    /// The subscriber fell behind and missed this many events; re-read state.
    Lagged(u64),
    /// The engine stopped.
    Closed,
}

impl EngineEvents {
    /// Waits for the next event.
    pub async fn recv(&mut self) -> EngineEventRecv {
        match self.rx.recv().await {
            Ok(event) => EngineEventRecv::Event(event),
            Err(broadcast::error::RecvError::Lagged(n)) => EngineEventRecv::Lagged(n),
            Err(broadcast::error::RecvError::Closed) => EngineEventRecv::Closed,
        }
    }

    /// Returns the next queued event without waiting.
    pub fn try_recv(&mut self) -> Option<EngineEventRecv> {
        match self.rx.try_recv() {
            Ok(event) => Some(EngineEventRecv::Event(event)),
            Err(broadcast::error::TryRecvError::Lagged(n)) => Some(EngineEventRecv::Lagged(n)),
            Err(broadcast::error::TryRecvError::Closed) => Some(EngineEventRecv::Closed),
            Err(broadcast::error::TryRecvError::Empty) => None,
        }
    }
}
