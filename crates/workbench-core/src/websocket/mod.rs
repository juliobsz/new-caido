//! WebSocket capture, message interception and replay. Each session is
//! identified by the exchange that switched protocols.
mod frame;
mod hooks;
mod replay;

pub use frame::{MAX_MESSAGE_BYTES, Opcode, WsMessage};
pub(crate) use hooks::HookList;
pub use hooks::{PendingMessage, WebSocketHooks, WsInterceptQueue};
pub use replay::{WsReplay, WsRequest, WsSender};

use crate::capture::{now_ms, writer::CaptureWriter};
use crate::engine::{EngineCore, EngineEvent, HookAction};
use crate::project::ExchangeId;
use hyper::upgrade::OnUpgrade;
use hyper_util::rt::TokioIo;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::watch;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WsContext {
    pub exchange_id: ExchangeId,
    pub authority: String,
    pub path: String,
    pub tls: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Direction {
    ToServer,
    ToClient,
}

#[derive(Clone, Debug)]
pub struct WsConnection {
    pub context: WsContext,
    pub status: u16,
    pub source: String,
    pub opened_ms: i64,
    pub closed_ms: Option<i64>,
    pub message_count: usize,
}

#[derive(Clone, Debug)]
pub struct StoredMessage {
    pub id: i64,
    pub exchange_id: ExchangeId,
    pub at_ms: i64,
    pub direction: Direction,
    pub message: WsMessage,
    pub original: Option<WsMessage>,
    pub dropped: bool,
}
impl StoredMessage {
    pub fn edited(&self) -> bool {
        self.original.is_some()
    }
}

struct Session {
    core: Arc<EngineCore>,
    ctx: WsContext,
    writer: CaptureWriter,
}

impl Session {
    async fn start(core: Arc<EngineCore>, ctx: WsContext) -> Result<Self, String> {
        let writer = core.writer().ok_or("Engine stopped")?;
        let exchange_id = ctx.exchange_id;
        let info = ctx.clone();
        writer
            .write_websocket(move |project| project.begin_websocket(&info, now_ms()))
            .await?;
        core.events
            .push(EngineEvent::WebSocketConnected { exchange_id });
        Ok(Self { core, ctx, writer })
    }

    async fn record(
        &self,
        direction: Direction,
        message: &WsMessage,
        original: Option<WsMessage>,
        dropped: bool,
        at_ms: i64,
    ) -> Result<(), String> {
        let exchange_id = self.ctx.exchange_id;
        let row = StoredMessage {
            id: 0,
            exchange_id,
            at_ms,
            direction,
            message: message.clone(),
            original,
            dropped,
        };
        let message_id = self
            .writer
            .write_websocket(move |project| project.append_websocket(row))
            .await?;
        self.core.events.push(EngineEvent::WebSocketMessage {
            exchange_id,
            message_id,
        });
        Ok(())
    }

    async fn end(self) {
        let exchange_id = self.ctx.exchange_id;
        if self
            .writer
            .write_websocket(move |project| project.end_websocket(exchange_id, now_ms()))
            .await
            .is_ok()
        {
            self.core
                .events
                .push(EngineEvent::WebSocketClosed { exchange_id });
        }
    }

    async fn pipe(
        &self,
        input: impl AsyncRead + Unpin,
        mut output: impl AsyncWrite + Unpin,
        direction: Direction,
    ) -> Result<(), String> {
        let masked = direction == Direction::ToServer;
        let mut decoder = frame::Decoder::new(input, masked);
        loop {
            let mut msg = decoder.next().await.map_err(|e| e.to_string())?;
            let at = now_ms();
            let hooks = self.core.websocket_hooks.read().unwrap().clone();
            let original = (!hooks.is_empty()).then(|| msg.clone());
            let mut dropped = false;
            for (_, hook) in hooks {
                if hook.on_message(&self.ctx, direction, &mut msg).await == HookAction::Drop {
                    dropped = true;
                    break;
                }
            }
            msg.validate().map_err(|e| e.to_string())?;
            self.record(direction, &msg, original.filter(|m| m != &msg), dropped, at)
                .await?;
            if !dropped {
                frame::write(&mut output, &msg, masked)
                    .await
                    .map_err(|e| e.to_string())?;
                if msg.opcode == Opcode::Close {
                    return Ok(());
                }
            }
        }
    }
}

pub(crate) async fn relay(
    core: Arc<EngineCore>,
    ctx: WsContext,
    client: OnUpgrade,
    origin: OnUpgrade,
    mut shutdown: watch::Receiver<bool>,
) {
    let Ok((client, origin)) = tokio::try_join!(client, origin) else {
        return;
    };
    let Ok(session) = Session::start(core, ctx).await else {
        return;
    };
    let (cr, cw) = tokio::io::split(TokioIo::new(client));
    let (sr, sw) = tokio::io::split(TokioIo::new(origin));
    {
        let outbound = session.pipe(cr, sw, Direction::ToServer);
        let inbound = session.pipe(sr, cw, Direction::ToClient);
        tokio::pin!(outbound, inbound);
        // Keep the reverse half alive for the peer's close acknowledgement.
        let drain = async {
            let remaining = tokio::select! {
                result=&mut outbound=>{result?;inbound},
                result=&mut inbound=>{result?;outbound},
            };
            tokio::time::timeout(Duration::from_secs(5), remaining)
                .await
                .map_err(|_| "Close timed out".to_string())?
        };
        tokio::select! {
            _=shutdown.wait_for(|stopped|*stopped)=>{},
            result=drain=>if let Err(message)=result { session.core.events.push(EngineEvent::Error{message:format!("WebSocket: {message}")}); },
        }
    }
    session.end().await;
}
