//! TLS interception of `CONNECT` tunnels and invisible TLS clients.
//!
//! A `CONNECT` to any host not on the pass-through list is answered with
//! `200`. If the client then starts TLS, the listener completes it with a
//! leaf issued by the project CA for the requested host (or the SNI name when
//! the client connected to an IP literal) and serves HTTP/1.1 and HTTP/2 requests
//! inside through the normal capture path. Plain HTTP inside a tunnel is
//! served the same way without TLS. Upstream connections go to the `CONNECT`
//! authority through the engine's dialer and are validated with the engine's
//! TLS settings (OS and extra roots, or ignore-errors mode); an explicit
//! [`InspectionTarget`](super::InspectionTarget) instead routes a host to a
//! local origin validated against only its own roots.
//!
//! An invisible listener serves clients that do not know they are proxied:
//! a connection that starts with a TLS record is routed by its SNI name to
//! port 443 and served the same way.
//!
//! The `CONNECT` row records the host, the project CA generation and the
//! client and upstream trust decisions. Inner exchanges are attached to their
//! own connection record whose protocol is [`INSPECTED_PROTOCOL`]. No key
//! material or TLS secrets are recorded.

use std::convert::Infallible;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use http::{Request, Response, StatusCode, Version};
use hyper::body::Incoming;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper::upgrade::OnUpgrade;
use hyper_util::rt::TokioIo;
use hyper_util::server::conn::auto;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio_rustls::LazyConfigAcceptor;

use crate::engine::tls::Mitm;
use crate::project::{
    ConnectionId, ConnectionState, ErrorCategory, ExchangeId, ExchangeOrigin, FinishExchange,
    FinishMessage, HeaderFidelity, NewConnection, NewRequest, TerminalOutcome,
};

use super::client::{ClientConn, HalfCloseIo, PendingExchange, SharedTcp};
use super::http1::{
    CaptureBody, ConnInfo, Route, ServerContext, Target, TlsRoute, UpstreamPool, elapsed_ms,
    format_http_version, forward_exchange, now_ms, plain_response, serve_request,
};
use super::tunnel::{CONNECT_METHOD, record_established, wait_for_shutdown};
use super::upstream_tls::UpstreamTlsConnector;

/// Protocol recorded on the connection record of an intercepted TLS session.
pub const INSPECTED_PROTOCOL: &str = "http/1.1 over tls (inspected)";
/// Protocol of an invisible client's TLS connection.
pub const INVISIBLE_TLS_PROTOCOL: &str = "http/1.1 over tls (invisible)";
/// Protocol of plain HTTP served inside a `CONNECT` tunnel.
pub const TUNNELED_HTTP_PROTOCOL: &str = "http/1.1 (in tunnel)";
/// Upper bound on the client-side TLS handshake (and on its first byte).
const CLIENT_TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Where an intercepted session's requests go.
struct SessionTarget {
    /// Authority recorded on inner exchanges.
    authority: String,
    connect_host: String,
    connect_port: u16,
    /// Explicit override connector, if the host has one.
    explicit: Option<UpstreamTlsConnector>,
}

fn session_target(
    ctx: &ServerContext,
    host: &str,
    port: u16,
    explicit: Option<usize>,
) -> SessionTarget {
    match explicit.and_then(|i| ctx.overrides.get(i)) {
        Some(target) => SessionTarget {
            authority: target.authority(),
            connect_host: target.upstream_addr().ip().to_string(),
            connect_port: target.upstream_addr().port(),
            explicit: Some(UpstreamTlsConnector::new(target.roots())),
        },
        None => SessionTarget {
            authority: display_authority(host, port, 443),
            connect_host: host.to_string(),
            connect_port: port,
            explicit: None,
        },
    }
}

fn display_authority(host: &str, port: u16, default_port: u16) -> String {
    let host = if host.contains(':') {
        format!("[{host}]")
    } else {
        host.to_string()
    };
    if port == default_port {
        host
    } else {
        format!("{host}:{port}")
    }
}

/// Answers a `CONNECT` that is intercepted: records the tunnel row, returns
/// `200`, and serves the session in a listener task.
#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_intercepted_connect(
    mut req: Request<Incoming>,
    conn: &Arc<ConnInfo>,
    tunneled: &AtomicBool,
    ctx: Arc<ServerContext>,
    mitm: Arc<Mitm>,
    host: String,
    port: u16,
    explicit: Option<usize>,
) -> Response<CaptureBody> {
    let authority = match explicit.and_then(|i| ctx.overrides.get(i)) {
        Some(target) => target.authority(),
        None => req
            .uri()
            .authority()
            .map_or_else(|| format!("{host}:{port}"), |a| a.as_str().to_string()),
    };
    let started_instant = Instant::now();
    let Some((started, pending)) = PendingExchange::begin(
        &ctx,
        NewRequest {
            connection_id: Some(conn.conn_id),
            stream_id: None,
            method: CONNECT_METHOD.to_string(),
            authority,
            path: String::new(),
            protocol_version: format_http_version(req.version()),
            headers: Vec::new(),
            fidelity: HeaderFidelity::ParsedFields,
            started_at_ms: now_ms(),
            body: None,
        },
        Some(ExchangeOrigin::new("proxy").with_scheme("https")),
        started_instant,
    )
    .await
    else {
        return plain_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "Capture storage failed; listener stopped accepting traffic.\n",
        );
    };
    ctx.writer
        .finish_message(started.request_revision_id, FinishMessage::complete())
        .await;
    // From here the session task owns finishing the exchange.
    pending.disarm();

    let on_upgrade = hyper::upgrade::on(&mut req);
    tunneled.store(true, Ordering::Release);
    let task_ctx = Arc::clone(&ctx);
    let session = Session {
        outer_conn: conn.conn_id,
        exchange_id: started.exchange_id,
        started_instant,
        peer: conn.peer,
        host,
        port,
        explicit,
        client: conn.client.nested(),
    };
    ctx.spawn(async move {
        run_session(on_upgrade, session, mitm, task_ctx).await;
    });

    let mut resp = Response::new(CaptureBody::empty());
    *resp.status_mut() = StatusCode::OK;
    *resp.version_mut() = Version::HTTP_11;
    resp.extensions_mut()
        .insert(hyper::ext::ReasonPhrase::from_static(
            b"Connection Established",
        ));
    resp
}

struct Session {
    outer_conn: ConnectionId,
    exchange_id: ExchangeId,
    started_instant: Instant,
    peer: SocketAddr,
    host: String,
    port: u16,
    explicit: Option<usize>,
    /// Request state of the session served inside this connection.
    client: Arc<ClientConn>,
}

/// How an intercepted session ended.
enum SessionEnd {
    /// The client closed the session cleanly.
    Closed,
    /// The client connection failed mid-session.
    Broken,
    /// The listener stopped.
    Stopped,
    /// The client connection ended before it was handed over.
    NotOpened,
    /// The client did not complete TLS with the interception certificate.
    ClientTlsFailed(String),
    /// Storage could not record the session.
    RecordFailed,
}

/// Bytes already read from a stream, replayed before the rest of it.
pub(super) struct Prefixed<T> {
    prefix: Vec<u8>,
    pos: usize,
    inner: T,
}

impl<T> Prefixed<T> {
    pub(super) fn new(prefix: Vec<u8>, inner: T) -> Self {
        Self {
            prefix,
            pos: 0,
            inner,
        }
    }
}

impl<T: AsyncRead + Unpin> AsyncRead for Prefixed<T> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let this = self.get_mut();
        if this.pos < this.prefix.len() {
            let n = (this.prefix.len() - this.pos).min(buf.remaining());
            buf.put_slice(&this.prefix[this.pos..this.pos + n]);
            this.pos += n;
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut this.inner).poll_read(cx, buf)
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for Prefixed<T> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.get_mut().inner).poll_write(cx, buf)
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.get_mut().inner).poll_shutdown(cx)
    }
}

/// TLS accepted with a leaf for the SNI name (or `fallback_host`).
async fn accept_tls<IO>(
    io: IO,
    mitm: &Mitm,
    fallback_host: &str,
    prefer_sni: bool,
) -> Result<(tokio_rustls::server::TlsStream<IO>, Option<String>), String>
where
    IO: AsyncRead + AsyncWrite + Unpin,
{
    let start = tokio::time::timeout(
        CLIENT_TLS_HANDSHAKE_TIMEOUT,
        LazyConfigAcceptor::new(rustls::server::Acceptor::default(), io),
    )
    .await
    .map_err(|_| "the client did not complete the TLS handshake in time".to_string())?
    .map_err(|err| describe_client_tls_failure(&err, mitm.generation()))?;
    let sni = start.client_hello().server_name().map(str::to_string);
    let leaf_host = match &sni {
        Some(name) if prefer_sni => name.clone(),
        _ => fallback_host.to_string(),
    };
    let config = mitm.server_config(&leaf_host)?;
    let tls = tokio::time::timeout(CLIENT_TLS_HANDSHAKE_TIMEOUT, start.into_stream(config))
        .await
        .map_err(|_| "the client did not complete the TLS handshake in time".to_string())?
        .map_err(|err| describe_client_tls_failure(&err, mitm.generation()))?;
    Ok((tls, sni))
}

async fn run_session(
    on_upgrade: OnUpgrade,
    session: Session,
    mitm: Arc<Mitm>,
    ctx: Arc<ServerContext>,
) {
    let target = session_target(&ctx, &session.host, session.port, session.explicit);
    let mut shutdown_rx = ctx.shutdown_rx.clone();
    let mut response_revision = None;
    let mut inner_conn = None;
    let mut route_summary = None;
    let host_is_ip = session.host.parse::<std::net::IpAddr>().is_ok();

    let end = tokio::select! {
        biased;
        () = wait_for_shutdown(&mut shutdown_rx) => SessionEnd::Stopped,
        upgraded = on_upgrade => match upgraded {
            Err(_) => SessionEnd::NotOpened,
            Ok(upgraded) => match record_established(&ctx, session.exchange_id).await {
                None => SessionEnd::RecordFailed,
                Some(revision_id) => {
                    response_revision = Some(revision_id);
                    let mut io = TokioIo::new(upgraded);
                    let mut first = [0u8; 1];
                    let read = tokio::select! {
                        biased;
                        () = wait_for_shutdown(&mut shutdown_rx) => Err(SessionEnd::Stopped),
                        read = tokio::time::timeout(CLIENT_TLS_HANDSHAKE_TIMEOUT, io.read(&mut first)) => match read {
                            Ok(Ok(0)) => Err(SessionEnd::Closed),
                            Ok(Ok(_)) => Ok(first[0]),
                            Ok(Err(_)) => Err(SessionEnd::Broken),
                            Err(_) => Err(SessionEnd::ClientTlsFailed(
                                "the client sent nothing through the tunnel in time".to_string(),
                            )),
                        },
                    };
                    match read {
                        Err(end) => end,
                        Ok(byte) => {
                            let io = Prefixed::new(vec![byte], io);
                            if byte == 0x16 {
                                let accepted = tokio::select! {
                                    biased;
                                    () = wait_for_shutdown(&mut shutdown_rx) => Err(SessionEnd::Stopped),
                                    result = accept_tls(io, &mitm, &session.host, host_is_ip && target.explicit.is_none()) => {
                                        result.map_err(SessionEnd::ClientTlsFailed)
                                    }
                                };
                                match accepted {
                                    Err(end) => end,
                                    Ok((tls, sni)) => {
                                        let server_name = match (&target.explicit, sni) {
                                            (Some(_), _) => session.host.clone(),
                                            (None, Some(sni)) if host_is_ip => sni,
                                            _ => session.host.clone(),
                                        };
                                        let route = Arc::new(match &target.explicit {
                                            Some(connector) => TlsRoute::explicit(connector.clone(), server_name),
                                            None => TlsRoute::engine(server_name),
                                        });
                                        route_summary = Some(Arc::clone(&route));
                                        let h2 = tls.get_ref().1.alpn_protocol()==Some(b"h2");
                                        let protocol = if h2 {"h2 over tls (inspected)"} else {INSPECTED_PROTOCOL};
                                        match begin_inner(&ctx, session.peer, protocol).await {
                                            None => SessionEnd::RecordFailed,
                                            Some(id) => {
                                                inner_conn = Some(id);
                                                serve_inner(tls, h2,id, session.peer, &target, "https", Some(route), &ctx, &session.client).await
                                            }
                                        }
                                    }
                                }
                            } else {
                                match begin_inner(&ctx, session.peer, TUNNELED_HTTP_PROTOCOL).await {
                                    None => SessionEnd::RecordFailed,
                                    Some(id) => {
                                        inner_conn = Some(id);
                                        let plain_target = SessionTarget {
                                            authority: display_authority(&session.host, session.port, 80),
                                            connect_host: session.host.clone(),
                                            connect_port: session.port,
                                            explicit: None,
                                        };
                                        serve_inner(io, false,id, session.peer, &plain_target, "http", None, &ctx, &session.client).await
                                    }
                                }
                            }
                        }
                    }
                }
            },
        },
    };

    let health = ctx.writer.health();
    let scope = ctx.writer.scope();
    let storage_failed = health.is_failed() || matches!(end, SessionEnd::RecordFailed);
    if !storage_failed && scope.is_cancelled() {
        // The drain period expired; the listener's sweep records the stop.
        return;
    }
    let generation = mitm.generation();
    let label = format!(
        "inspected TLS session (leaf from project CA #{generation}); {}",
        route_summary.as_ref().map_or_else(
            || "upstream trust: not attempted".to_string(),
            |r| r.summary()
        )
    );
    let ended = Some(now_ms());
    let duration = Some(elapsed_ms(&session.started_instant));
    let finish = |outcome, category: Option<ErrorCategory>, reason: String| FinishExchange {
        outcome,
        ended_at_ms: ended,
        duration_ms: duration,
        error_category: category,
        reason: Some(reason),
    };
    let (exchange_finish, inner_state, outer_state) = match end {
        _ if storage_failed => (
            finish(
                TerminalOutcome::Failed,
                Some(ErrorCategory::StorageError),
                format!("capture storage failed during the {label}"),
            ),
            ConnectionState::Failed,
            ConnectionState::Failed,
        ),
        SessionEnd::Closed => {
            if let Some(revision_id) = response_revision {
                ctx.writer
                    .finish_message(revision_id, FinishMessage::complete())
                    .await;
            }
            (
                finish(
                    TerminalOutcome::Complete,
                    None,
                    format!("{label}; client trust: accepted"),
                ),
                ConnectionState::Closed,
                ConnectionState::Closed,
            )
        }
        SessionEnd::Broken => (
            finish(
                TerminalOutcome::Interrupted,
                Some(ErrorCategory::ClientCancelled),
                format!("client ended the {label} abruptly"),
            ),
            ConnectionState::Interrupted,
            ConnectionState::Interrupted,
        ),
        SessionEnd::Stopped => (
            finish(
                TerminalOutcome::Interrupted,
                Some(ErrorCategory::Shutdown),
                format!("{} ({label})", scope.stop_cause().reason()),
            ),
            ConnectionState::Interrupted,
            ConnectionState::Interrupted,
        ),
        SessionEnd::NotOpened | SessionEnd::RecordFailed => (
            finish(
                TerminalOutcome::Interrupted,
                Some(ErrorCategory::ClientCancelled),
                "client connection ended before the inspected TLS session opened".to_string(),
            ),
            ConnectionState::Failed,
            ConnectionState::Failed,
        ),
        SessionEnd::ClientTlsFailed(why) => (
            finish(
                TerminalOutcome::Failed,
                Some(ErrorCategory::ProtocolError),
                format!("client trust: rejected; {why}"),
            ),
            ConnectionState::Failed,
            ConnectionState::Failed,
        ),
    };
    let _ = ctx
        .writer
        .finish_exchange(session.exchange_id, exchange_finish, true)
        .await;
    if let Some(id) = inner_conn {
        ctx.writer.finish_connection(id, inner_state, ended).await;
    }
    ctx.writer
        .finish_connection(session.outer_conn, outer_state, ended)
        .await;
}

async fn begin_inner(
    ctx: &ServerContext,
    peer: SocketAddr,
    protocol: &str,
) -> Option<ConnectionId> {
    ctx.writer
        .begin_connection(NewConnection {
            listener: ctx.listener_addr.to_string(),
            peer: peer.to_string(),
            negotiated_protocol: protocol.to_string(),
            started_at_ms: now_ms(),
        })
        .await
        .ok()
}

#[allow(clippy::too_many_arguments)]
async fn serve_inner_h1<IO>(
    io: IO,
    inner_conn: ConnectionId,
    peer: SocketAddr,
    target: &SessionTarget,
    scheme: &'static str,
    route: Option<Arc<TlsRoute>>,
    ctx: &Arc<ServerContext>,
    client: &Arc<ClientConn>,
) -> SessionEnd
where
    IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let conn = Arc::new(ConnInfo {
        conn_id: inner_conn,
        ordinal: Default::default(),
        relay: Default::default(),
        peer,
        client: Arc::clone(client),
        pool: Arc::new(UpstreamPool::default()),
    });
    let authority = target.authority.clone();
    let connect_host = target.connect_host.clone();
    let connect_port = target.connect_port;
    let svc_ctx = Arc::clone(ctx);
    let svc_client = Arc::clone(client);
    let service = service_fn(move |req: Request<Incoming>| {
        let ctx = Arc::clone(&svc_ctx);
        let conn = Arc::clone(&conn);
        let route = route.clone();
        let method = req.method().clone();
        let forward_target = Target {
            authority_display: authority.clone(),
            connect_host: connect_host.clone(),
            connect_port,
            origin_path_and_query: req
                .uri()
                .path_and_query()
                .map_or_else(|| "/".to_string(), |pq| pq.as_str().to_string()),
            scheme,
        };
        let served = serve_request(&svc_client, &method, async move {
            if *ctx.shutdown_rx.borrow() || ctx.writer.is_failed() {
                return plain_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Capture listener is stopping or storage failed.\n",
                );
            }
            let route = match &route {
                Some(tls) => Route::Tls(tls),
                None => Route::Plain,
            };
            forward_exchange(req, forward_target, route, ctx, &conn).await
        });
        async move { Ok::<_, Infallible>(served.await) }
    });
    let mut server = Box::pin(
        server_http1::Builder::new()
            .keep_alive(true)
            .preserve_header_case(true)
            .serve_connection(
                TokioIo::new(HalfCloseIo::new(io, Arc::clone(client))),
                service,
            )
            .with_upgrades(),
    );
    let mut shutdown_rx = ctx.shutdown_rx.clone();
    let mut graceful = false;
    let result = loop {
        if !graceful && *shutdown_rx.borrow() {
            server.as_mut().graceful_shutdown();
            graceful = true;
        }
        if graceful {
            break server.as_mut().await;
        }
        tokio::select! {
            biased;
            res = server.as_mut() => break res,
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    server.as_mut().graceful_shutdown();
                    graceful = true;
                }
            }
        }
    };
    match result {
        _ if graceful || *ctx.shutdown_rx.borrow() => SessionEnd::Stopped,
        Ok(()) => SessionEnd::Closed,
        Err(_) => SessionEnd::Broken,
    }
}

/// Serves a client that opened TLS directly on an invisible listener: the
#[allow(clippy::too_many_arguments)]
async fn serve_inner<IO>(
    io: IO,
    h2: bool,
    inner_conn: ConnectionId,
    peer: SocketAddr,
    target: &SessionTarget,
    scheme: &'static str,
    route: Option<Arc<TlsRoute>>,
    ctx: &Arc<ServerContext>,
    client: &Arc<ClientConn>,
) -> SessionEnd
where
    IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    if h2 {
        serve_inner_h2(io, h2, inner_conn, peer, target, scheme, route, ctx, client).await
    } else {
        serve_inner_h1(io, inner_conn, peer, target, scheme, route, ctx, client).await
    }
}

#[derive(Clone)]
struct StreamExecutor(Arc<ServerContext>);

impl<F: std::future::Future<Output = ()> + Send + 'static> hyper::rt::Executor<F>
    for StreamExecutor
{
    fn execute(&self, future: F) {
        self.0.spawn(future);
    }
}

/// Serves HTTP/1.1 or HTTP/2 inside an intercepted session until it closes or the
/// listener stops.
#[allow(clippy::too_many_arguments)]
async fn serve_inner_h2<IO>(
    io: IO,
    h2: bool,
    inner_conn: ConnectionId,
    peer: SocketAddr,
    target: &SessionTarget,
    scheme: &'static str,
    route: Option<Arc<TlsRoute>>,
    ctx: &Arc<ServerContext>,
    client: &Arc<ClientConn>,
) -> SessionEnd
where
    IO: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let conn = Arc::new(ConnInfo {
        conn_id: inner_conn,
        ordinal: Default::default(),
        relay: Default::default(),
        peer,
        client: Arc::clone(client),
        pool: Arc::new(UpstreamPool::default()),
    });
    let authority = target.authority.clone();
    let connect_host = target.connect_host.clone();
    let connect_port = target.connect_port;
    let svc_ctx = Arc::clone(ctx);
    let svc_client = Arc::clone(client);
    let session_conn = conn.clone();
    let service = service_fn(move |req: Request<Incoming>| {
        let ctx = Arc::clone(&svc_ctx);
        let conn = Arc::clone(&conn);
        let route = route.clone();
        let method = req.method().clone();
        let forward_target = Target {
            authority_display: authority.clone(),
            connect_host: connect_host.clone(),
            connect_port,
            origin_path_and_query: req
                .uri()
                .path_and_query()
                .map_or_else(|| "/".to_string(), |pq| pq.as_str().to_string()),
            scheme,
        };
        let client = svc_client.clone();
        let forward = async move {
            if *ctx.shutdown_rx.borrow() || ctx.writer.is_failed() {
                return plain_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Capture listener is stopping or storage failed.\n",
                );
            }
            let route = match &route {
                Some(tls) => Route::Tls(tls),
                None => Route::Plain,
            };
            forward_exchange(req, forward_target, route, ctx, &conn).await
        };
        async move {
            let response = if h2 {
                forward.await
            } else {
                serve_request(&client, &method, forward).await
            };
            Ok::<_, Infallible>(response)
        }
    });
    // HTTP/2 manages cancellation per stream. The HTTP/1 EOF shim has
    // only one in-flight request slot, so keep it off the multiplexed path.
    trait Transport: AsyncRead + AsyncWrite + Unpin + Send {}
    impl<T: AsyncRead + AsyncWrite + Unpin + Send> Transport for T {}
    let io: Box<dyn Transport> = if h2 {
        Box::new(io)
    } else {
        Box::new(HalfCloseIo::new(io, client.clone()))
    };
    let mut builder = auto::Builder::new(StreamExecutor(ctx.clone()));
    builder.http1().keep_alive(true).preserve_header_case(true);
    let mut server = Box::pin(builder.serve_connection_with_upgrades(TokioIo::new(io), service));
    let mut shutdown_rx = ctx.shutdown_rx.clone();
    let mut graceful = false;
    let result = loop {
        if !graceful && *shutdown_rx.borrow() {
            server.as_mut().graceful_shutdown();
            graceful = true;
        }
        if graceful {
            break server.as_mut().await;
        }
        tokio::select! {
            biased;
            res = server.as_mut() => break res,
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    server.as_mut().graceful_shutdown();
                    graceful = true;
                }
            }
        }
    };
    session_conn.wait_for_relay().await;
    match result {
        _ if graceful || *ctx.shutdown_rx.borrow() => SessionEnd::Stopped,
        Ok(()) => SessionEnd::Closed,
        Err(_) => SessionEnd::Broken,
    }
}

/// Serves a client that opened TLS directly on an invisible listener: the
/// SNI name picks the host, the upstream is that host on port 443.
pub(super) async fn serve_invisible_tls(
    stream: TcpStream,
    peer: SocketAddr,
    ctx: Arc<ServerContext>,
) {
    let Ok(mitm) = ctx.engine.mitm() else {
        // Without a CA there is nothing to present; the client sees a close.
        return;
    };
    let (shared, tcp) = SharedTcp::new(stream);
    let client = ClientConn::new(tcp);
    let started = Instant::now();
    let mut shutdown_rx = ctx.shutdown_rx.clone();
    let accepted = tokio::select! {
        biased;
        () = wait_for_shutdown(&mut shutdown_rx) => None,
        result = accept_tls(shared, &mitm, "", true) => result.ok(),
    };
    let h2 = accepted
        .as_ref()
        .is_some_and(|(tls, _)| tls.get_ref().1.alpn_protocol() == Some(b"h2"));
    let protocol = if h2 {
        "h2 over tls (invisible)"
    } else {
        INVISIBLE_TLS_PROTOCOL
    };
    let Some(conn_id) = begin_inner(&ctx, peer, protocol).await else {
        return;
    };
    let state = match accepted {
        Some((tls, Some(sni))) if !ctx.engine.config().is_pass_through(&sni) => {
            let port = ctx.invisible_tls_port;
            let target = SessionTarget {
                authority: display_authority(&sni, port, 443),
                connect_host: sni.clone(),
                connect_port: port,
                explicit: None,
            };
            let route = Arc::new(TlsRoute::engine(sni));
            match serve_inner(
                tls,
                h2,
                conn_id,
                peer,
                &target,
                "https",
                Some(route),
                &ctx,
                &client,
            )
            .await
            {
                SessionEnd::Closed => ConnectionState::Closed,
                SessionEnd::Stopped => ConnectionState::Interrupted,
                _ => ConnectionState::Failed,
            }
        }
        _ => ConnectionState::Failed,
    };
    if !ctx.writer.scope().is_cancelled() {
        ctx.writer
            .finish_connection(conn_id, state, Some(now_ms()))
            .await;
    }
    let _ = started;
}

/// Explains a failed client handshake without recording SNI or certificate
/// details.
fn describe_client_tls_failure(err: &std::io::Error, generation: u32) -> String {
    use rustls::AlertDescription as A;
    let rustls_err = err
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<rustls::Error>());
    match rustls_err {
        Some(rustls::Error::AlertReceived(
            alert @ (A::UnknownCA | A::BadCertificate | A::CertificateUnknown | A::AccessDenied),
        )) => format!(
            "the client refused the inspection certificate (TLS alert {alert:?}); trust project CA generation #{generation} in the test browser profile, or add the host to the pass-through list"
        ),
        Some(rustls::Error::AlertReceived(alert)) => {
            format!("the client aborted the TLS handshake (TLS alert {alert:?})")
        }
        Some(rustls::Error::NoApplicationProtocol) => {
            "the client offered no supported application protocol (http/1.1)".to_string()
        }
        Some(rustls::Error::PeerIncompatible(_)) => {
            "the client TLS configuration is incompatible".to_string()
        }
        Some(_) => "the client TLS handshake failed".to_string(),
        None => format!(
            "the client connection ended during the TLS handshake ({:?})",
            err.kind()
        ),
    }
}
