//! HTTP/1.1 WebSocket client. A fresh key is used for every handshake.
use super::{Direction, Opcode, Session, WsContext, WsMessage, frame};
use crate::capture::{copy_end_to_end_headers, now_ms, set_upgrade, websocket_upgrade};
use crate::engine::{EngineCore, EngineEvent, EngineHandle};
use crate::project::{
    CompleteExchange, CompleteResponse, ExchangeId, ExchangeOrigin, FinishExchange, HeaderFidelity,
    HeaderField, ProjectReader,
};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use bytes::Bytes;
use http::{HeaderMap, Request};
use http_body_util::Empty;
use hyper::upgrade::Upgraded;
use hyper_util::rt::TokioIo;
use sha1::{Digest, Sha1};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::sync::{mpsc, oneshot};

pub struct WsRequest {
    pub url: String,
    pub headers: Vec<HeaderField>,
    pub origin: Option<ExchangeId>,
}
impl WsRequest {
    pub fn new(url: impl Into<String>) -> Self {
        Self {
            url: url.into(),
            headers: vec![],
            origin: None,
        }
    }
}

impl ProjectReader {
    pub fn websocket_request(&self, ctx: &WsContext) -> Result<WsRequest, crate::ProjectError> {
        let detail = self.read_exchange(ctx.exchange_id)?;
        let scheme = if ctx.tls { "wss" } else { "ws" };
        Ok(WsRequest {
            url: format!("{scheme}://{}{}", ctx.authority, ctx.path),
            headers: detail.request.headers,
            origin: Some(ctx.exchange_id),
        })
    }
}

type Command = (WsMessage, oneshot::Sender<Result<(), String>>);

#[derive(Clone)]
pub struct WsSender(mpsc::Sender<Command>);
impl WsSender {
    pub async fn send(&self, msg: WsMessage) -> Result<(), String> {
        msg.validate().map_err(|e| e.to_string())?;
        let (tx, rx) = oneshot::channel();
        self.0
            .send((msg, tx))
            .await
            .map_err(|_| "WebSocket is closed")?;
        rx.await.map_err(|_| "WebSocket is closed")?
    }
    pub async fn close(&self) -> Result<(), String> {
        self.send(WsMessage {
            opcode: Opcode::Close,
            payload: 1000u16.to_be_bytes().to_vec(),
        })
        .await
    }
}

pub struct WsReplay {
    pub context: WsContext,
    pub sender: WsSender,
    received: mpsc::Receiver<WsMessage>,
}

impl WsReplay {
    pub async fn recv(&mut self) -> Option<WsMessage> {
        self.received.recv().await
    }
}

impl EngineHandle {
    /// May be awaited without a Tokio runtime.
    pub async fn replay_websocket(&self, request: WsRequest) -> Result<WsReplay, String> {
        let core = self.core.clone();
        self.spawn(async move {
            tokio::time::timeout(Duration::from_secs(30), open(core, request))
                .await
                .map_err(|_| "WebSocket handshake timed out")?
        })
        .await
        .map_err(|_| "Engine stopped")?
    }
}

fn fields(headers: &HeaderMap) -> Vec<HeaderField> {
    headers
        .iter()
        .map(|(name, val)| HeaderField::new(name.as_str(), val.as_bytes()))
        .collect()
}

async fn open(core: Arc<EngineCore>, request: WsRequest) -> Result<WsReplay, String> {
    let uri = request
        .url
        .parse::<http::Uri>()
        .map_err(|e| e.to_string())?;
    let tls = match uri.scheme_str() {
        Some("ws") => false,
        Some("wss") => true,
        _ => return Err("Use a ws:// or wss:// URL".into()),
    };
    let authority = uri.authority().ok_or("Missing authority")?;
    if authority.as_str().contains('@') {
        return Err("Credentials in URL are unsupported".into());
    }
    let host = authority.host().trim_matches(['[', ']']);
    let port = authority.port_u16().unwrap_or(if tls { 443 } else { 80 });
    let path = uri.path_and_query().map_or("/", |v| v.as_str()).to_string();
    let mut builder = Request::get(&path);
    for header in request.headers {
        builder = builder.header(header.name, header.value);
    }
    let mut req = builder
        .body(Empty::<Bytes>::new())
        .map_err(|e| e.to_string())?;
    let mut headers = copy_end_to_end_headers(req.headers(), true);
    set_upgrade(&mut headers);
    let key = STANDARD.encode(rand::random::<[u8; 16]>());
    headers.insert(
        "host",
        authority.as_str().parse().map_err(|_| "Invalid host")?,
    );
    headers.insert("sec-websocket-version", "13".parse().unwrap());
    headers.insert("sec-websocket-key", key.parse().unwrap());
    let request_headers = fields(&headers);
    *req.headers_mut() = headers;
    let start = now_ms();
    let config = core.config();
    let tcp = config
        .dialer
        .connect(host, port)
        .await
        .map_err(|e| e.to_string())?;
    let mut resp = if tls {
        let io = config
            .upstream_tls()?
            .connect(tcp, host, config.settings.tls.ignore_upstream_errors, false)
            .await
            .map_err(|e| e.to_string())?;
        handshake(io.stream, req).await?
    } else {
        handshake(tcp, req).await?
    };
    let accept = STANDARD.encode(Sha1::digest(
        format!("{key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11").as_bytes(),
    ));
    if resp.status() != 101
        || !websocket_upgrade(resp.headers())
        || resp.headers().contains_key("sec-websocket-extensions")
        || resp
            .headers()
            .get("sec-websocket-accept")
            .is_none_or(|v| v.as_bytes() != accept.as_bytes())
    {
        return Err(format!("Invalid WebSocket handshake ({})", resp.status()));
    }
    let io = hyper::upgrade::on(&mut resp)
        .await
        .map_err(|e| e.to_string())?;
    let end = now_ms();
    let mut origin = ExchangeOrigin::new("replay").with_scheme(if tls { "https" } else { "http" });
    origin.origin_exchange_id = request.origin;
    let exchange = CompleteExchange {
        origin,
        connection_id: None,
        method: "GET".into(),
        authority: authority.to_string(),
        path: path.clone(),
        protocol_version: "HTTP/1.1".into(),
        request_headers,
        request_body: None,
        fidelity: HeaderFidelity::ParsedFields,
        started_at_ms: start,
        response: Some(CompleteResponse {
            status_code: 101,
            reason_phrase: Some("Switching Protocols".into()),
            protocol_version: "HTTP/1.1".into(),
            headers: fields(resp.headers()),
            body: None,
            recorded_at_ms: end,
        }),
        finish: FinishExchange::complete(Some(end), Some(end.saturating_sub(start).max(0) as u64)),
    };
    let exchange_id = core
        .writer()
        .ok_or("Engine stopped")?
        .record_complete(exchange)
        .await?
        .exchange_id;
    let context = WsContext {
        exchange_id,
        authority: authority.to_string(),
        path,
        tls,
    };
    let session = Session::start(core, context.clone()).await?;
    let (tx, commands) = mpsc::channel(8);
    let (messages, received) = mpsc::channel(8);
    tokio::spawn(async move {
        if let Err(message) = run(&session, io, commands, messages).await {
            session.core.events.push(EngineEvent::Error { message });
        }
        session.end().await;
    });
    Ok(WsReplay {
        context,
        sender: WsSender(tx),
        received,
    })
}

async fn handshake(
    io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    request: Request<Empty<Bytes>>,
) -> Result<http::Response<hyper::body::Incoming>, String> {
    let (mut client, conn) = hyper::client::conn::http1::handshake(TokioIo::new(io))
        .await
        .map_err(|e| e.to_string())?;
    tokio::spawn(async move {
        let _ = conn.with_upgrades().await;
    });
    client
        .send_request(request)
        .await
        .map_err(|e| e.to_string())
}

async fn run(
    session: &Session,
    io: Upgraded,
    mut commands: mpsc::Receiver<Command>,
    messages: mpsc::Sender<WsMessage>,
) -> Result<(), String> {
    let (read, mut write) = tokio::io::split(TokioIo::new(io));
    let mut decoder = frame::Decoder::new(read, false);
    let mut closing = None;
    loop {
        // Keep the read future alive across sends: read_exact may already
        // have consumed part of a frame when a command arrives.
        let read = decoder.next();
        tokio::pin!(read);
        let incoming = loop {
            tokio::select! {
                _=messages.closed()=>return Ok(()),
                _=async{if let Some(deadline)=closing {tokio::time::sleep_until(deadline).await}},if closing.is_some()=>return Ok(()),
                msg=&mut read=>break msg.map_err(|e|e.to_string())?,
                command=commands.recv(),if closing.is_none()=>{
                    let Some((msg,reply))=command else{return Ok(());};
                    let result=send(session,&mut write,&msg).await;
                    let _=reply.send(result.clone());
                    result?;
                    if msg.opcode==Opcode::Close {closing=Some(tokio::time::Instant::now()+Duration::from_secs(5));}
                }
            }
        };
        session
            .record(Direction::ToClient, &incoming, None, false, now_ms())
            .await?;
        let close = incoming.opcode == Opcode::Close;
        if closing.is_none() && (close || incoming.opcode == Opcode::Ping) {
            let response = WsMessage {
                opcode: if close { Opcode::Close } else { Opcode::Pong },
                payload: incoming.payload.clone(),
            };
            send(session, &mut write, &response).await?;
        }
        if messages.send(incoming).await.is_err() || close {
            return Ok(());
        }
    }
}

async fn send(
    session: &Session,
    output: &mut (impl AsyncWrite + Unpin),
    msg: &WsMessage,
) -> Result<(), String> {
    frame::write(output, msg, true)
        .await
        .map_err(|e| e.to_string())?;
    session
        .record(Direction::ToServer, msg, None, false, now_ms())
        .await
}
