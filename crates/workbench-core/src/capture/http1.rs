//! Tokio + hyper HTTP/1.1 proxy listener on the shared engine.
//!
//! Uses standard HTTP/1.1 handling via `hyper`, preserves observed headers
//! (duplicates and raw value bytes), streams request and response bodies in
//! bounded chunks to the engine's SQLite writer thread, strips hop-by-hop
//! fields per RFC 9110 §7.6.1, and supports clean graceful drain and port
//! release on stop. `CONNECT` requests are intercepted or passed through in
//! [`super::tunnel`] and [`super::intercept`].
//!
//! Upstream sockets come from the engine's dialer (DNS overrides, upstream
//! proxy). One upstream connection is kept per client connection and reused
//! for the next bodiless request to the same origin. Registered
//! [`ProxyHooks`](crate::engine::ProxyHooks) see each request before it is
//! sent and each response before it is forwarded (see `engine::hooks`).

use std::collections::{HashSet, VecDeque};
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http::header::{CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, HOST, HeaderName, HeaderValue};
use http::{HeaderMap, Method, Request, Response, StatusCode, Uri, Version};
use http_body::{Body, Frame, SizeHint};
use http_body_util::BodyExt as _;
use hyper::body::Incoming;
use hyper::client::conn::{http1 as client_http1, http2 as client_http2};
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::task::{JoinHandle, JoinSet};

use crate::engine::EngineCore;
use crate::engine::hooks::{
    HOOK_BODY_LIMIT, HookAction, HookContext, HookList, run_request_hooks, run_response_hooks,
};
use crate::net::{HeaderList, ParsedRequest, ParsedResponse};
use crate::project::{
    BodyCaptureLayer, BodyId, ConnectionId, ConnectionState, DerivedRevision, ErrorCategory,
    ExchangeId, ExchangeOrigin, FinishExchange, FinishMessage, HeaderFidelity, HeaderField,
    MessageDirection, NewBody, NewConnection, NewRequest, NewResponse, RevisionId, StartedExchange,
    TerminalOutcome,
};

use super::client::{ClientConn, HalfCloseIo, PendingExchange, SharedTcp};
use super::inspect::InspectionTarget;
use super::listener::{TaskRegistry, await_cancelled};
use super::upstream_tls::{UpstreamTlsConnector, UpstreamTrustCategory};
use super::writer::CaptureWriter;

pub(super) const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const BODY_CHANNEL_CAPACITY: usize = 8;
/// How long a pooled upstream connection may take to become ready again.
const POOL_READY_TIMEOUT: Duration = Duration::from_secs(2);
/// How long an invisible listener waits for a client's first byte.
const FIRST_BYTE_TIMEOUT: Duration = Duration::from_secs(10);

/// Standard RFC 9110 §7.6.1 hop-by-hop header names (plus `proxy-connection`).
const HOP_BY_HOP_HEADERS: [&str; 9] = [
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "proxy-connection",
    "te",
    "trailers",
    "transfer-encoding",
    "upgrade",
];

/// Bounded streaming HTTP body passed to hyper on client and server hops.
pub(super) struct CaptureBody {
    /// Frames already read (and recorded) that are yielded first.
    prefix: VecDeque<Bytes>,
    rx: Option<mpsc::Receiver<Result<Frame<Bytes>, io::Error>>>,
    remaining_exact: Option<u64>,
    /// Set once hyper has taken every byte of a fixed-length body. Hyper drops
    /// such a body as soon as its length is satisfied, so the producer must not
    /// read that drop as the peer going away.
    delivered: Option<Arc<AtomicBool>>,
}

impl CaptureBody {
    pub(super) fn empty() -> Self {
        Self {
            prefix: VecDeque::new(),
            rx: None,
            remaining_exact: Some(0),
            delivered: None,
        }
    }

    fn full_text(text: &'static str) -> Self {
        Self::full_bytes(Bytes::from_static(text.as_bytes()))
    }

    pub(super) fn full_bytes(bytes: Bytes) -> Self {
        let len = bytes.len() as u64;
        let mut prefix = VecDeque::new();
        if !bytes.is_empty() {
            prefix.push_back(bytes);
        }
        Self {
            prefix,
            rx: None,
            remaining_exact: Some(len),
            delivered: None,
        }
    }

    fn streaming(
        rx: mpsc::Receiver<Result<Frame<Bytes>, io::Error>>,
        exact_len: Option<u64>,
    ) -> Self {
        Self::prefixed(Vec::new(), rx, exact_len)
    }

    /// Yields `prefix` and then the frames of `rx`; `exact_len` covers both.
    fn prefixed(
        prefix: Vec<Bytes>,
        rx: mpsc::Receiver<Result<Frame<Bytes>, io::Error>>,
        exact_len: Option<u64>,
    ) -> Self {
        Self {
            prefix: prefix.into(),
            rx: Some(rx),
            remaining_exact: exact_len,
            delivered: None,
        }
    }

    /// Like [`Self::prefixed`], and `delivered` reports when a fixed-length
    /// body has been fully taken. A zero-length body is delivered up front
    /// because hyper never polls it.
    fn streaming_tracked(
        prefix: Vec<Bytes>,
        rx: mpsc::Receiver<Result<Frame<Bytes>, io::Error>>,
        exact_len: Option<u64>,
        delivered: Arc<AtomicBool>,
    ) -> Self {
        if exact_len == Some(0) {
            delivered.store(true, Ordering::Release);
        }
        Self {
            prefix: prefix.into(),
            rx: Some(rx),
            remaining_exact: exact_len,
            delivered: Some(delivered),
        }
    }

    fn take_data(&mut self, len: usize) {
        if let Some(rem) = self.remaining_exact.as_mut() {
            *rem = rem.saturating_sub(len as u64);
            if *rem == 0
                && let Some(delivered) = &self.delivered
            {
                delivered.store(true, Ordering::Release);
            }
        }
    }
}

impl Body for CaptureBody {
    type Data = Bytes;
    type Error = io::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        if let Some(bytes) = self.prefix.pop_front() {
            self.take_data(bytes.len());
            return Poll::Ready(Some(Ok(Frame::data(bytes))));
        }
        let Some(rx) = self.rx.as_mut() else {
            self.remaining_exact = Some(0);
            return Poll::Ready(None);
        };
        match rx.poll_recv(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(Ok(frame))) => {
                if let Some(data) = frame.data_ref() {
                    let len = data.len();
                    self.take_data(len);
                }
                Poll::Ready(Some(Ok(frame)))
            }
            Poll::Ready(Some(Err(err))) => {
                self.rx = None;
                self.remaining_exact = Some(0);
                Poll::Ready(Some(Err(err)))
            }
            Poll::Ready(None) => {
                self.rx = None;
                self.remaining_exact = Some(0);
                Poll::Ready(None)
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        self.rx.is_none() && self.prefix.is_empty()
    }

    fn size_hint(&self) -> SizeHint {
        if self.is_end_stream() {
            return SizeHint::with_exact(0);
        }
        match self.remaining_exact {
            Some(exact) => SizeHint::with_exact(exact),
            None => SizeHint::default(),
        }
    }
}

/// How the accept loop's drain ended.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct DrainOutcome {
    /// Every stream finished within the drain period.
    pub(crate) clean: bool,
    /// Connections still open when the drain ended, then cancelled.
    pub(crate) cancelled_connections: usize,
}

/// Everything a listener's connections share.
pub(crate) struct ServerContext {
    pub(crate) listener_id: u64,
    pub(crate) listener_addr: SocketAddr,
    /// Serve non-proxy-aware clients (TLS routed by SNI).
    pub(crate) invisible: bool,
    /// Upstream port of invisible TLS clients.
    pub(crate) invisible_tls_port: u16,
    /// Writer scoped to this listener: it owns the records it begins.
    pub(crate) writer: CaptureWriter,
    pub(crate) shutdown_rx: watch::Receiver<bool>,
    pub(crate) drain_guard: mpsc::Sender<()>,
    pub(crate) tasks: Arc<TaskRegistry>,
    pub(crate) engine: Arc<EngineCore>,
    /// Explicit host → local origin interception overrides.
    pub(crate) overrides: Arc<Vec<InspectionTarget>>,
}

impl ServerContext {
    /// Spawns a task the listener can cancel on stop; it holds the drain
    /// guard so an orderly stop waits for it.
    pub(crate) fn spawn<F>(&self, fut: F) -> JoinHandle<F::Output>
    where
        F: Future + Send + 'static,
        F::Output: Send + 'static,
    {
        let guard = self.drain_guard.clone();
        let handle = tokio::spawn(async move {
            let _guard = guard;
            fut.await
        });
        self.tasks.register(handle.abort_handle());
        handle
    }
}

/// Runs the TCP accept loop until `shutdown_rx` signals `true`. Drops the
/// `TcpListener` immediately on exit so the port stops admitting connections.
/// On an orderly stop, active streams get `drain_timeout` to finish; after a
/// storage failure they are cancelled at once because nothing more of them
/// can be stored. Cancelled records are finalized by the listener's sweep.
pub(crate) async fn run_accept_loop(
    listener: TcpListener,
    ctx: Arc<ServerContext>,
    drain_timeout: Duration,
    mut drain_rx: mpsc::Receiver<()>,
    tasks: Arc<TaskRegistry>,
) -> DrainOutcome {
    let mut shutdown_rx = ctx.shutdown_rx.clone();
    let mut conn_tasks = JoinSet::new();

    loop {
        if *shutdown_rx.borrow() {
            break;
        }
        tokio::select! {
            biased;
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                match accepted {
                    Ok((stream, peer_addr)) => {
                        let _ = stream.set_nodelay(true);
                        let conn_ctx = Arc::clone(&ctx);
                        conn_tasks.spawn(async move {
                            accept_client(stream, peer_addr, conn_ctx).await;
                        });
                    }
                    Err(err) => {
                        if matches!(
                            err.kind(),
                            io::ErrorKind::ConnectionAborted
                                | io::ErrorKind::ConnectionReset
                                | io::ErrorKind::Interrupted
                        ) {
                            continue;
                        }
                        // Brief backoff on transient resource exhaustion (EMFILE/ENFILE).
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                }
            }
            // Reap finished connection tasks so JoinSet does not accumulate handles.
            Some(_) = conn_tasks.join_next(), if !conn_tasks.is_empty() => {}
        }
    }

    // Stop accepting immediately and release the listening socket before draining.
    drop(listener);
    let health = Arc::clone(ctx.writer.health());
    let scope = Arc::clone(ctx.writer.scope());
    // Drop our own copy of ServerContext (and its drain_guard) so drain_rx ends
    // as soon as every spawned connection and task finishes.
    drop(ctx);

    let wait = if health.is_failed() {
        Duration::ZERO
    } else {
        drain_timeout
    };
    let drained = tokio::time::timeout(wait, async {
        while conn_tasks.join_next().await.is_some() {}
        while drain_rx.recv().await.is_some() {}
    })
    .await
    .is_ok();

    let mut cancelled_connections = 0;
    if !drained {
        // Mark cancellation before aborting so a pump that sees its client
        // body drop does not record the stop as a client cancellation.
        scope.mark_cancelled();
        cancelled_connections = conn_tasks.len();
        conn_tasks.abort_all();
        while conn_tasks.join_next().await.is_some() {}
        // Detached tasks (tunnels, body pumps) see the stop and record their
        // own end; whatever is still running after a grace period is aborted
        // and left to the listener's sweep.
        if !await_cancelled(&mut drain_rx).await {
            tasks.abort_all();
            await_cancelled(&mut drain_rx).await;
        }
    }

    DrainOutcome {
        clean: drained && !health.is_failed(),
        cancelled_connections,
    }
}

/// Per client connection state shared by its requests.
pub(super) struct ConnInfo {
    pub(super) ordinal: AtomicU64,
    pub(super) relay: Mutex<Option<JoinHandle<()>>>,
    pub(super) conn_id: ConnectionId,
    pub(super) peer: SocketAddr,
    pub(super) client: Arc<ClientConn>,
    pub(super) pool: Arc<UpstreamPool>,
}

impl ConnInfo {
    pub(super) async fn wait_for_relay(&self) {
        let handle = self.relay.lock().unwrap().take();
        if let Some(task) = handle {
            let _ = task.await;
        }
    }
}

/// Dispatches an accepted socket: invisible TLS by SNI, else HTTP/1.1.
async fn accept_client(stream: TcpStream, peer_addr: SocketAddr, ctx: Arc<ServerContext>) {
    if ctx.invisible {
        let mut first = [0u8; 1];
        match tokio::time::timeout(FIRST_BYTE_TIMEOUT, stream.peek(&mut first)).await {
            Ok(Ok(1)) if first[0] == 0x16 => {
                super::intercept::serve_invisible_tls(stream, peer_addr, ctx).await;
                return;
            }
            Ok(Ok(_)) => {}
            _ => return,
        }
    }
    handle_client_connection(stream, peer_addr, ctx).await;
}

async fn handle_client_connection(
    stream: TcpStream,
    peer_addr: SocketAddr,
    ctx: Arc<ServerContext>,
) {
    let conn_id = match ctx
        .writer
        .begin_connection(NewConnection {
            listener: ctx.listener_addr.to_string(),
            peer: peer_addr.to_string(),
            negotiated_protocol: "http/1.1".to_string(),
            started_at_ms: now_ms(),
        })
        .await
    {
        Ok(id) => id,
        Err(_) => return,
    };

    let (shared, tcp) = SharedTcp::new(stream);
    let client = ClientConn::new(tcp);
    let io = TokioIo::new(HalfCloseIo::new(shared, Arc::clone(&client)));
    // Set once a CONNECT hands this connection to a tunnel, which then owns
    // finishing the connection record.
    let tunneled = Arc::new(AtomicBool::new(false));
    let conn = Arc::new(ConnInfo {
        conn_id,
        ordinal: Default::default(),
        relay: Default::default(),
        peer: peer_addr,
        client: Arc::clone(&client),
        pool: Arc::new(UpstreamPool::default()),
    });
    let svc_ctx = Arc::clone(&ctx);
    let session_conn = conn.clone();
    let svc_tunneled = Arc::clone(&tunneled);
    let service = service_fn(move |req: Request<Incoming>| {
        let req_ctx = Arc::clone(&svc_ctx);
        let req_tunneled = Arc::clone(&svc_tunneled);
        let req_conn = Arc::clone(&conn);
        let method = req.method().clone();
        let served = serve_request(&client, &method, async move {
            handle_request(req, &req_tunneled, req_ctx, &req_conn).await
        });
        async move { Ok::<_, std::convert::Infallible>(served.await) }
    });

    let mut server = Box::pin(
        server_http1::Builder::new()
            .keep_alive(true)
            .preserve_header_case(true)
            .serve_connection(io, service)
            .with_upgrades(),
    );

    let mut shutdown_rx = ctx.shutdown_rx.clone();
    let mut graceful_signaled = false;
    let conn_result = loop {
        if !graceful_signaled && *shutdown_rx.borrow() {
            server.as_mut().graceful_shutdown();
            graceful_signaled = true;
        }
        if graceful_signaled {
            break server.as_mut().await;
        }
        tokio::select! {
            biased;
            res = server.as_mut() => break res,
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    server.as_mut().graceful_shutdown();
                    graceful_signaled = true;
                }
            }
        }
    };

    session_conn.wait_for_relay().await;
    if tunneled.load(Ordering::Acquire) {
        return;
    }
    let conn_state = match conn_result {
        Ok(()) => ConnectionState::Closed,
        Err(_) if graceful_signaled || *ctx.shutdown_rx.borrow() => ConnectionState::Interrupted,
        Err(_) => ConnectionState::Failed,
    };
    ctx.writer
        .finish_connection(conn_id, conn_state, Some(now_ms()))
        .await;
}

pub(super) struct Target {
    pub(super) authority_display: String,
    pub(super) connect_host: String,
    pub(super) connect_port: u16,
    pub(super) origin_path_and_query: String,
    /// `http` or `https`.
    pub(super) scheme: &'static str,
}

/// TLS route of an intercepted session: how the upstream is authenticated
/// and the trust decisions observed so far.
pub(crate) struct TlsRoute {
    /// Explicit override connector (its own roots, direct loopback dial).
    explicit: Option<UpstreamTlsConnector>,
    /// SNI and verification name.
    pub(crate) server_name: String,
    verified: AtomicU64,
    accepted_invalid: Mutex<Option<UpstreamTrustCategory>>,
    rejected: Mutex<Option<UpstreamTrustCategory>>,
}

impl TlsRoute {
    pub(crate) fn engine(server_name: String) -> Self {
        Self {
            explicit: None,
            server_name,
            verified: AtomicU64::new(0),
            accepted_invalid: Mutex::new(None),
            rejected: Mutex::new(None),
        }
    }

    pub(crate) fn explicit(connector: UpstreamTlsConnector, server_name: String) -> Self {
        Self {
            explicit: Some(connector),
            ..Self::engine(server_name)
        }
    }

    pub(crate) fn summary(&self) -> String {
        let verified = self.verified.load(Ordering::Acquire);
        let rejected = *self.rejected.lock().unwrap_or_else(|p| p.into_inner());
        let accepted = *self
            .accepted_invalid
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        match (rejected, accepted) {
            (Some(category), _) => format!(
                "upstream trust: {category} ({}); verified connections before rejection: {verified}",
                category.describe()
            ),
            (None, Some(category)) => format!(
                "upstream trust: {category} accepted (ignore upstream TLS errors); connections: {verified}"
            ),
            (None, None) if verified == 0 => "upstream trust: not attempted".to_string(),
            (None, None) => format!(
                "upstream trust: {} for {verified} connection(s)",
                UpstreamTrustCategory::Verified
            ),
        }
    }
}

/// How an exchange reaches its origin.
pub(super) enum Route<'a> {
    /// Plain HTTP/1.1 over TCP to the target.
    Plain,
    /// TLS to the target (intercepted session).
    Tls(&'a TlsRoute),
}

/// Upstream byte stream: plain TCP or TLS.
pub(super) enum UpstreamIo {
    Plain(TcpStream),
    Tls(Box<tokio_rustls::client::TlsStream<TcpStream>>),
}

impl tokio::io::AsyncRead for UpstreamIo {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_read(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_read(cx, buf),
        }
    }
}

impl tokio::io::AsyncWrite for UpstreamIo {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_write(cx, buf),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_flush(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            Self::Plain(s) => Pin::new(s).poll_shutdown(cx),
            Self::Tls(s) => Pin::new(s.as_mut()).poll_shutdown(cx),
        }
    }
}

enum Sender {
    H1(client_http1::SendRequest<CaptureBody>),
    H2(client_http2::SendRequest<CaptureBody>),
}

impl Sender {
    async fn send_request(
        &mut self,
        mut req: Request<CaptureBody>,
        authority: &str,
    ) -> Result<Response<Incoming>, hyper::Error> {
        match self {
            Self::H1(sender) => sender.send_request(req).await,
            Self::H2(sender) => {
                *req.version_mut() = Version::HTTP_2;
                let host = req.headers_mut().remove(HOST);
                let authority = host
                    .as_ref()
                    .and_then(|v| v.to_str().ok())
                    .filter(|v| v.parse::<http::uri::Authority>().is_ok())
                    .unwrap_or(authority);
                if let Ok(uri) = Uri::builder()
                    .scheme("https")
                    .authority(authority)
                    .path_and_query(req.uri().path_and_query().map_or("/", |p| p.as_str()))
                    .build()
                {
                    *req.uri_mut() = uri;
                }
                sender.send_request(req).await
            }
        }
    }
}

/// One idle HTTP/1 and one multiplexed HTTP/2 connection per client.
#[derive(Default)]
pub(crate) struct UpstreamPool {
    h2: tokio::sync::Mutex<Option<(String, client_http2::SendRequest<CaptureBody>)>>,
    slot: tokio::sync::Mutex<Option<(String, client_http1::SendRequest<CaptureBody>)>>,
}

impl UpstreamPool {
    async fn checkout(&self, key: &str) -> Option<client_http1::SendRequest<CaptureBody>> {
        let (pooled_key, mut sender) = self.slot.lock().await.take()?;
        if pooled_key != key || sender.is_closed() {
            return None;
        }
        match tokio::time::timeout(POOL_READY_TIMEOUT, sender.ready()).await {
            Ok(Ok(())) => Some(sender),
            _ => None,
        }
    }

    async fn checkin(&self, key: String, sender: client_http1::SendRequest<CaptureBody>) {
        *self.slot.lock().await = Some((key, sender));
    }
}

enum TargetError {
    NotImplemented(&'static str),
    BadRequest(&'static str),
    BadGateway(&'static str),
}

fn resolve_target(
    method: &Method,
    uri: &Uri,
    headers: &HeaderMap,
    listener_addr: SocketAddr,
) -> Result<Target, TargetError> {
    if let Some(scheme) = uri.scheme_str() {
        if !scheme.eq_ignore_ascii_case("http")
            && !(scheme.eq_ignore_ascii_case("ws") && websocket_upgrade(headers))
        {
            return Err(TargetError::NotImplemented(
                "Only http:// requests are supported in absolute form; use CONNECT for https.\n",
            ));
        }
        let authority = uri.authority().ok_or(TargetError::BadRequest(
            "HTTP proxy request is missing a target authority.\n",
        ))?;
        let connect_host = authority.host().to_string();
        let connect_port = authority.port_u16().unwrap_or(80);
        if is_self_target(&connect_host, connect_port, listener_addr) {
            return Err(TargetError::BadGateway(
                "Refused proxy loop back to the capture listener itself.\n",
            ));
        }
        let origin_path_and_query = origin_target(method, uri);
        return Ok(Target {
            authority_display: authority.as_str().to_string(),
            connect_host,
            connect_port,
            origin_path_and_query,
            scheme: "http",
        });
    }

    // Origin-form: route by Host (invisible proxying of plain HTTP).
    let host_raw = headers
        .get(HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(TargetError::BadRequest(
            "This is an HTTP proxy. Configure your HTTP client to use it as an HTTP proxy.\n",
        ))?;
    let authority: http::uri::Authority = host_raw
        .parse()
        .map_err(|_| TargetError::BadRequest("Invalid Host header on HTTP/1.1 request.\n"))?;
    let connect_host = authority.host().to_string();
    let connect_port = authority.port_u16().unwrap_or(80);
    if is_self_target(&connect_host, connect_port, listener_addr) {
        return Err(TargetError::BadRequest(
            "Direct request to the capture listener itself. Configure your HTTP client to use this address as an HTTP proxy.\n",
        ));
    }
    Ok(Target {
        authority_display: authority.as_str().to_string(),
        connect_host,
        connect_port,
        origin_path_and_query: origin_target(method, uri),
        scheme: "http",
    })
}

fn origin_target(method: &Method, uri: &Uri) -> String {
    if *method == Method::OPTIONS && uri == "*" {
        return "*".to_string();
    }
    uri.path_and_query()
        .map(|pq| pq.as_str().to_string())
        .unwrap_or_else(|| "/".to_string())
}

/// Whether `host:port` addresses the listener itself. A wildcard bind
/// (`0.0.0.0`, `::`) matches loopback and wildcard addresses.
pub(super) fn is_self_target(host: &str, port: u16, listener_addr: SocketAddr) -> bool {
    if port != listener_addr.port() {
        return false;
    }
    let normalized = host.trim_matches(|c| c == '[' || c == ']');
    let wildcard = listener_addr.ip().is_unspecified();
    if normalized.eq_ignore_ascii_case("localhost") {
        return listener_addr.ip().is_loopback() || wildcard;
    }
    match normalized.parse::<IpAddr>() {
        Ok(ip) => {
            ip == listener_addr.ip() || (wildcard && (ip.is_loopback() || ip.is_unspecified()))
        }
        Err(_) => false,
    }
}

async fn handle_request(
    req: Request<Incoming>,
    tunneled: &AtomicBool,
    ctx: Arc<ServerContext>,
    conn: &Arc<ConnInfo>,
) -> Response<CaptureBody> {
    if *ctx.shutdown_rx.borrow() || ctx.writer.is_failed() {
        return plain_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "Capture listener is stopping or storage failed.\n",
        );
    }

    if *req.method() == Method::CONNECT {
        return super::tunnel::handle_connect(req, conn, tunneled, ctx).await;
    }

    let target = match resolve_target(req.method(), req.uri(), req.headers(), ctx.listener_addr) {
        Ok(t) => t,
        Err(TargetError::NotImplemented(msg)) => {
            return plain_response(StatusCode::NOT_IMPLEMENTED, msg);
        }
        Err(TargetError::BadRequest(msg)) => {
            return plain_response(StatusCode::BAD_REQUEST, msg);
        }
        Err(TargetError::BadGateway(msg)) => {
            return plain_response(StatusCode::BAD_GATEWAY, msg);
        }
    };
    forward_exchange(req, target, Route::Plain, ctx, conn).await
}

/// Records one exchange and forwards it to its origin over `route`,
/// streaming both bodies through the capture writer.
pub(super) async fn forward_exchange(
    req: Request<Incoming>,
    target: Target,
    route: Route<'_>,
    ctx: Arc<ServerContext>,
    conn: &Arc<ConnInfo>,
) -> Response<CaptureBody> {
    let started_instant = Instant::now();
    let started_at_ms = now_ms();
    let method = req.method().clone();
    let req_version = req.version();
    let req_headers_raw = extract_headers(req.headers());
    let req_has_te = has_header(req.headers(), "transfer-encoding");
    let req_content_length = if req_has_te {
        None
    } else {
        parse_content_length(req.headers())
    };
    let req_has_body = !req.body().is_end_stream() || req_content_length.is_some();

    let request = NewRequest {
        connection_id: Some(conn.conn_id),
        stream_id: (req_version == Version::HTTP_2)
            .then(|| conn.ordinal.fetch_add(1, Ordering::Relaxed) + 1),
        method: method.as_str().to_string(),
        authority: target.authority_display.clone(),
        path: target.origin_path_and_query.clone(),
        protocol_version: format_http_version(req_version),
        headers: req_headers_raw,
        fidelity: HeaderFidelity::ParsedFields,
        started_at_ms,
        body: req_has_body.then_some(NewBody {
            capture_layer: BodyCaptureLayer::PostTransferPreContentDecode,
            expected_len: req_content_length,
            chunk_limit: None,
        }),
    };
    let origin = ExchangeOrigin::new("proxy").with_scheme(target.scheme);

    let work = async {
        // From the begin on, an exchange whose serving future is dropped
        // (hyper observed the client end the connection) is recorded as a
        // client cancellation, even while storage is backpressured.
        let Some((started, pending)) =
            PendingExchange::begin(&ctx, request, Some(origin), started_instant).await
        else {
            return plain_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "Capture storage failed; listener stopped accepting traffic.\n",
            );
        };
        let response = forward_started(
            req,
            started,
            target,
            route,
            Arc::clone(&ctx),
            started_instant,
            method,
            req_has_te,
            req_content_length,
            conn,
        )
        .await;
        pending.disarm();
        response
    };
    tokio::select! {
        biased;
        response = work => response,
        // Dropping `work` above records the cancellation.
        () = conn.client.reset_after_half_close() => {
            plain_response(StatusCode::BAD_REQUEST, "Client connection reset.\n")
        }
    }
}

/// Serves one request of a client connection. The request is marked in
/// service before hyper polls its future (hyper may read the client's next
/// bytes, or its EOF, first); a client that half-closed while it was served
/// gets its response with `Connection: close`. `CONNECT` is excluded: its
/// connection becomes a tunnel that must see the client's EOF.
pub(super) fn serve_request<F>(
    client: &Arc<ClientConn>,
    method: &Method,
    serve: F,
) -> impl Future<Output = Response<CaptureBody>> + use<F>
where
    F: Future<Output = Response<CaptureBody>>,
{
    let in_service = (*method != Method::CONNECT).then(|| client.begin_request());
    let client = Arc::clone(client);
    async move {
        let mut response = serve.await;
        drop(in_service);
        if client.half_closed() {
            response
                .headers_mut()
                .insert(CONNECTION, HeaderValue::from_static("close"));
        }
        response
    }
}

/// Outcome of waiting on hooks.
enum HookWait<T> {
    Done(T),
    /// The listener is stopping; its sweep records the exchange.
    Shutdown,
    /// The client went away while the hook held the message.
    ClientGone,
}

/// Awaits hooks, abandoning them (dropping their futures) when the client
/// leaves or the listener stops, so a paused hook never blocks either.
async fn await_hooks<F: Future>(
    fut: F,
    ctx: &ServerContext,
    client: &ClientConn,
) -> HookWait<F::Output> {
    let mut shutdown = ctx.shutdown_rx.clone();
    tokio::select! {
        biased;
        () = super::tunnel::wait_for_shutdown(&mut shutdown) => HookWait::Shutdown,
        () = client.eof_held() => HookWait::ClientGone,
        () = client.reset_after_half_close() => HookWait::ClientGone,
        out = fut => HookWait::Done(out),
    }
}

/// Reads body frames from a pump channel until it ends or exceeds `limit`.
enum Buffered {
    Complete(Vec<Bytes>),
    Overflow(Vec<Bytes>, mpsc::Receiver<Result<Frame<Bytes>, io::Error>>),
    Failed,
}

async fn buffer_channel(
    mut rx: mpsc::Receiver<Result<Frame<Bytes>, io::Error>>,
    limit: usize,
) -> Buffered {
    let mut chunks = Vec::new();
    let mut total = 0usize;
    while let Some(frame) = rx.recv().await {
        match frame {
            Ok(frame) => {
                if let Ok(data) = frame.into_data()
                    && !data.is_empty()
                {
                    total += data.len();
                    chunks.push(data);
                    if total > limit {
                        return Buffered::Overflow(chunks, rx);
                    }
                }
            }
            Err(_) => return Buffered::Failed,
        }
    }
    Buffered::Complete(chunks)
}

fn concat(chunks: &[Bytes]) -> Vec<u8> {
    let mut out = Vec::with_capacity(chunks.iter().map(Bytes::len).sum());
    for chunk in chunks {
        out.extend_from_slice(chunk);
    }
    out
}

fn header_list(map: &HeaderMap) -> HeaderList {
    HeaderList(
        map.iter()
            .map(|(n, v)| {
                (
                    n.as_str().to_string(),
                    String::from_utf8_lossy(v.as_bytes()).into_owned(),
                )
            })
            .collect(),
    )
}

fn header_fields(list: &HeaderList) -> Vec<HeaderField> {
    list.iter()
        .map(|(n, v)| HeaderField::new(n, v.as_bytes().to_vec()))
        .collect()
}

/// Builds forwarded headers from an edited header list: hop-by-hop fields
/// stripped, framing recomputed for a `len`-byte body.
fn edited_headers(list: &HeaderList, len: usize, keep_zero_length: bool) -> HeaderMap {
    let mut map = HeaderMap::with_capacity(list.len());
    for (name, value) in list.iter() {
        if let (Ok(name), Ok(value)) = (
            HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(value),
        ) {
            map.append(name, value);
        }
    }
    let mut map = copy_end_to_end_headers(&map, true);
    map.remove(CONTENT_LENGTH);
    if len > 0 || keep_zero_length {
        map.insert(
            CONTENT_LENGTH,
            HeaderValue::from_str(&len.to_string()).expect("decimal length"),
        );
    }
    map
}

/// Second half of [`forward_exchange`], run once the exchange is recorded.
#[allow(clippy::too_many_arguments)]
async fn forward_started(
    req: Request<Incoming>,
    started: StartedExchange,
    target: Target,
    route: Route<'_>,
    ctx: Arc<ServerContext>,
    started_instant: Instant,
    method: Method,
    req_has_te: bool,
    req_content_length: Option<u64>,
    conn: &Arc<ConnInfo>,
) -> Response<CaptureBody> {
    let (mut req_parts, req_incoming) = req.into_parts();
    let websocket = req_parts.version == Version::HTTP_11
        && method == Method::GET
        && websocket_upgrade(&req_parts.headers);
    let hooks: HookList = ctx.engine.hooks();
    let want_request_hooks = hooks.iter().any(|(_, h)| h.wants_requests());
    let want_response_hooks = hooks.iter().any(|(_, h)| h.wants_responses());
    let hook_ctx = HookContext {
        listener_id: ctx.listener_id,
        exchange_id: started.exchange_id,
        client_addr: conn.peer,
        scheme: target.scheme,
        host: target.connect_host.clone(),
        port: target.connect_port,
    };

    // Start recording (and relaying) the request body.
    let (req_rx, req_pump_handle) = if let Some(req_body_id) = started.request_body_id {
        let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, io::Error>>(BODY_CHANNEL_CAPACITY);
        let writer = ctx.writer.clone();
        let rev_id = started.request_revision_id;
        let client = Arc::clone(&conn.client);
        let handle = ctx.spawn(async move {
            pump_request_body(req_incoming, req_body_id, rev_id, writer, tx, client).await
        });
        (Some(rx), Some(handle))
    } else {
        ctx.writer
            .finish_message(started.request_revision_id, FinishMessage::complete())
            .await;
        (None, None)
    };

    // What is sent upstream: the original, or a hook's edit.
    let mut sent_method = method.clone();
    let mut sent_target = target.origin_path_and_query.clone();
    let mut sent_headers = copy_end_to_end_headers(&req_parts.headers, req_has_te);
    let mut sent_request: Option<ParsedRequest> = None;
    let mut req_pump_handle = req_pump_handle;
    let upstream_body = if want_request_hooks {
        let buffered = match req_rx {
            Some(rx) => buffer_channel(rx, HOOK_BODY_LIMIT).await,
            None => Buffered::Complete(Vec::new()),
        };
        match buffered {
            Buffered::Overflow(prefix, rx) => CaptureBody::prefixed(prefix, rx, req_content_length),
            Buffered::Failed => {
                let outcome = finish_req_pump(
                    req_pump_handle.take(),
                    &ctx.writer,
                    started.request_revision_id,
                )
                .await;
                return fail_request_body(&ctx, &started, outcome, started_instant).await;
            }
            Buffered::Complete(chunks) => {
                let outcome = finish_req_pump(
                    req_pump_handle.take(),
                    &ctx.writer,
                    started.request_revision_id,
                )
                .await;
                if !matches!(outcome, PumpResult::Complete) {
                    return fail_request_body(&ctx, &started, outcome, started_instant).await;
                }
                let mut draft = ParsedRequest {
                    method: method.as_str().to_string(),
                    target: target.origin_path_and_query.clone(),
                    version: format_http_version(req_parts.version),
                    headers: header_list(&req_parts.headers),
                    body: concat(&chunks),
                };
                let run = match await_hooks(
                    run_request_hooks(&hooks, &hook_ctx, &mut draft),
                    &ctx,
                    &conn.client,
                )
                .await
                {
                    HookWait::Done(run) => run,
                    HookWait::Shutdown => {
                        return plain_response(
                            StatusCode::SERVICE_UNAVAILABLE,
                            "Capture listener stopped while the request was held.\n",
                        );
                    }
                    HookWait::ClientGone => {
                        return finish_client_gone(&ctx, &started, started_instant).await;
                    }
                };
                if let Some(applied_by) = &run.applied_by {
                    let _ = ctx
                        .writer
                        .record_derived(DerivedRevision {
                            exchange_id: started.exchange_id,
                            direction: MessageDirection::Request,
                            source_revision_id: None,
                            method: Some(draft.method.clone()),
                            target: Some(draft.target.clone()),
                            status_code: None,
                            reason_phrase: None,
                            protocol_version: draft.version.clone(),
                            headers: header_fields(&draft.headers),
                            body: Some(draft.body.clone()),
                            applied_by: applied_by.clone(),
                            recorded_at_ms: now_ms(),
                        })
                        .await;
                }
                if run.action == HookAction::Drop {
                    return finish_dropped(
                        &ctx,
                        started.exchange_id,
                        started_instant,
                        format!(
                            "request dropped by {}",
                            run.dropped_by.as_deref().unwrap_or("a hook")
                        ),
                        "Request dropped by the proxy.\n",
                    )
                    .await;
                }
                if run.applied_by.is_some() {
                    match Method::from_bytes(draft.method.as_bytes()) {
                        Ok(m) => sent_method = m,
                        Err(_) => {
                            return finish_dropped(
                                &ctx,
                                started.exchange_id,
                                started_instant,
                                format!("a hook produced an invalid method {:?}", draft.method),
                                "Hook produced an invalid request.\n",
                            )
                            .await;
                        }
                    }
                    sent_target = draft.origin_form().to_string();
                    let keep_zero = draft.headers.get("content-length").is_some();
                    sent_headers = edited_headers(&draft.headers, draft.body.len(), keep_zero);
                }
                let body = Bytes::from(draft.body.clone());
                sent_request = Some(draft);
                CaptureBody::full_bytes(body)
            }
        }
    } else {
        match req_rx {
            Some(rx) => CaptureBody::streaming(rx, req_content_length),
            None => CaptureBody::empty(),
        }
    };

    let origin_uri: Uri = match sent_target.parse() {
        Ok(uri) => uri,
        Err(err) => {
            let _ = finish_req_pump(
                req_pump_handle.take(),
                &ctx.writer,
                started.request_revision_id,
            )
            .await;
            fail_before_response(
                &ctx.writer,
                started.exchange_id,
                started.request_revision_id,
                true,
                ErrorCategory::ProtocolError,
                format!("invalid origin target '{sent_target}': {err}"),
                started_instant,
            )
            .await;
            return plain_response(StatusCode::BAD_REQUEST, "Invalid request target.\n");
        }
    };
    if !sent_headers.contains_key(HOST)
        && let Ok(val) = HeaderValue::from_str(&target.authority_display)
    {
        sent_headers.insert(HOST, val);
    }
    if websocket {
        set_upgrade(&mut sent_headers);
    }
    // Bodiless requests may reuse the idle upstream connection; a request
    // with a body never does, so a stale connection cannot eat it.
    let replayable = upstream_body.is_end_stream();
    let pool_key = format!(
        "{}://{}:{}#{}",
        target.scheme,
        target.connect_host,
        target.connect_port,
        match &route {
            Route::Plain => "",
            Route::Tls(tls) => tls.server_name.as_str(),
        }
    );
    let build_request = |body: CaptureBody| {
        let mut upstream_req = Request::new(body);
        *upstream_req.method_mut() = sent_method.clone();
        *upstream_req.uri_mut() = origin_uri.clone();
        *upstream_req.version_mut() = Version::HTTP_11;
        *upstream_req.headers_mut() = sent_headers.clone();
        upstream_req
    };

    let pooled = if replayable && !websocket {
        conn.pool.checkout(&pool_key).await.map(Sender::H1)
    } else {
        None
    };
    let reused = pooled.is_some();
    let mut sender = match pooled {
        Some(sender) => sender,
        None => {
            match open_upstream(&ctx, &target, &route, &conn.pool, &pool_key, websocket).await {
                Ok(sender) => sender,
                Err(failure) => {
                    let _ = finish_req_pump(
                        req_pump_handle.take(),
                        &ctx.writer,
                        started.request_revision_id,
                    )
                    .await;
                    fail_before_response(
                        &ctx.writer,
                        started.exchange_id,
                        started.request_revision_id,
                        true,
                        failure.category,
                        failure.reason,
                        started_instant,
                    )
                    .await;
                    return *failure.response;
                }
            }
        }
    };

    // Send request and await upstream response headers.
    let mut sent = sender
        .send_request(build_request(upstream_body), &target.authority_display)
        .await;
    if sent.is_err() && reused && replayable {
        // The idle connection closed under us; retry once on a fresh one.
        match open_upstream(&ctx, &target, &route, &conn.pool, &pool_key, websocket).await {
            Ok(fresh) => {
                sender = fresh;
                let body = match &sent_request {
                    Some(draft) => CaptureBody::full_bytes(Bytes::from(draft.body.clone())),
                    None => CaptureBody::empty(),
                };
                sent = sender
                    .send_request(build_request(body), &target.authority_display)
                    .await;
            }
            Err(failure) => {
                fail_before_response(
                    &ctx.writer,
                    started.exchange_id,
                    started.request_revision_id,
                    true,
                    failure.category,
                    failure.reason,
                    started_instant,
                )
                .await;
                return *failure.response;
            }
        }
    }
    let upstream_resp = match sent {
        Ok(resp) => resp,
        Err(err) => {
            let req_outcome = finish_req_pump(
                req_pump_handle.take(),
                &ctx.writer,
                started.request_revision_id,
            )
            .await;
            if matches!(req_outcome, PumpResult::Cancelled) || ctx.writer.scope().is_cancelled() {
                return plain_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Capture listener stopped before the upstream responded.\n",
                );
            }
            let (outcome, category) = match req_outcome {
                PumpResult::ClientCancelled => {
                    (TerminalOutcome::Interrupted, ErrorCategory::ClientCancelled)
                }
                PumpResult::StorageFailed => (TerminalOutcome::Failed, ErrorCategory::StorageError),
                PumpResult::Complete | PumpResult::UpstreamError(_) | PumpResult::Cancelled => {
                    (TerminalOutcome::Failed, ErrorCategory::UpstreamDisconnected)
                }
            };
            let _ = ctx
                .writer
                .finish_exchange(
                    started.exchange_id,
                    FinishExchange {
                        outcome,
                        ended_at_ms: Some(now_ms()),
                        duration_ms: Some(elapsed_ms(&started_instant)),
                        error_category: Some(category),
                        reason: Some(format!("upstream request failed: {err}")),
                    },
                    true,
                )
                .await;
            return plain_response(
                StatusCode::BAD_GATEWAY,
                "Upstream disconnected before sending a response.\n",
            );
        }
    };
    // The connection becomes reusable once this response's body is read.
    if !websocket && let Sender::H1(sender) = sender {
        conn.pool.checkin(pool_key, sender).await;
    }
    // In ignore-errors mode an accepted invalid upstream certificate is
    // recorded on the exchange.
    let upstream_note = match &route {
        Route::Tls(tls) => tls
            .accepted_invalid
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .map(|category| {
                format!(
                    "upstream TLS: {category} accepted ({}); ignore upstream TLS errors is on",
                    category.describe()
                )
            }),
        Route::Plain => None,
    };

    let resp_recorded_at_ms = now_ms();
    let resp_status = upstream_resp.status();
    let resp_version = upstream_resp.version();
    let resp_reason = upstream_resp
        .extensions()
        .get::<hyper::ext::ReasonPhrase>()
        .map(|r| String::from_utf8_lossy(r.as_bytes()).into_owned())
        .or_else(|| resp_status.canonical_reason().map(str::to_string));
    let resp_headers_raw = extract_headers(upstream_resp.headers());
    let resp_has_te = has_header(upstream_resp.headers(), "transfer-encoding");
    let resp_content_length = if resp_has_te {
        None
    } else {
        parse_content_length(upstream_resp.headers())
    };
    let resp_cannot_have_body = sent_method == Method::HEAD
        || resp_status.is_informational()
        || resp_status == StatusCode::NO_CONTENT
        || resp_status == StatusCode::NOT_MODIFIED;

    let started_resp = match ctx
        .writer
        .begin_response(
            started.exchange_id,
            NewResponse {
                status_code: resp_status.as_u16(),
                reason_phrase: resp_reason.clone(),
                protocol_version: format_http_version(resp_version),
                headers: resp_headers_raw,
                fidelity: HeaderFidelity::ParsedFields,
                recorded_at_ms: resp_recorded_at_ms,
                body: (!resp_cannot_have_body).then_some(NewBody {
                    capture_layer: BodyCaptureLayer::PostTransferPreContentDecode,
                    expected_len: resp_content_length,
                    chunk_limit: None,
                }),
            },
        )
        .await
    {
        Ok(sr) => sr,
        Err(_) => {
            let _ = finish_req_pump(
                req_pump_handle.take(),
                &ctx.writer,
                started.request_revision_id,
            )
            .await;
            return plain_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "Capture storage failed while recording response.\n",
            );
        }
    };

    let (mut resp_parts, mut resp_incoming) = upstream_resp.into_parts();
    let client_headers = copy_end_to_end_headers(&resp_parts.headers, resp_has_te);
    let reason_ext = resp_parts
        .extensions
        .get::<hyper::ext::ReasonPhrase>()
        .cloned();
    let mut respond = |status: StatusCode, mut headers: HeaderMap, body: CaptureBody| {
        if status == StatusCode::SWITCHING_PROTOCOLS {
            if !websocket
                || resp_status != status
                || !websocket_upgrade(&resp_parts.headers)
                || resp_parts.headers.contains_key("sec-websocket-extensions")
            {
                return plain_response(StatusCode::BAD_GATEWAY, "Unexpected upstream upgrade.\n");
            }
            let (Some(client), Some(origin)) = (
                req_parts.extensions.remove::<hyper::upgrade::OnUpgrade>(),
                resp_parts.extensions.remove::<hyper::upgrade::OnUpgrade>(),
            ) else {
                return plain_response(StatusCode::BAD_GATEWAY, "WebSocket upgrade unavailable.\n");
            };
            set_upgrade(&mut headers);
            let session = crate::websocket::WsContext {
                exchange_id: started.exchange_id,
                authority: target.authority_display.clone(),
                path: sent_target.clone(),
                tls: target.scheme == "https",
            };
            let relay = crate::websocket::relay(
                ctx.engine.clone(),
                session,
                client,
                origin,
                ctx.shutdown_rx.clone(),
            );
            *conn.relay.lock().unwrap() = Some(ctx.spawn(relay));
        }
        let mut client_resp = Response::new(body);
        *client_resp.status_mut() = status;
        *client_resp.version_mut() = if req_parts.version == Version::HTTP_2 {
            Version::HTTP_2
        } else {
            Version::HTTP_11
        };
        *client_resp.headers_mut() = headers;
        if status == resp_status
            && let Some(reason) = &reason_ext
        {
            client_resp.extensions_mut().insert(reason.clone());
        }
        client_resp
    };

    // Response hooks: buffer the body (recording it), run hooks, then
    // finish the exchange and forward the (possibly edited) response.
    let mut prefix = Vec::new();
    if want_response_hooks {
        let mut complete = true;
        if let Some(body_id) = started_resp.body_id {
            match prebuffer_response(&mut resp_incoming, body_id, &ctx.writer).await {
                Prebuffered::Complete(chunks) => prefix = chunks,
                Prebuffered::Overflow(chunks) => {
                    prefix = chunks;
                    complete = false;
                }
                Prebuffered::Failed {
                    category,
                    reason,
                    storage,
                } => {
                    let outcome = if storage {
                        TerminalOutcome::Failed
                    } else {
                        TerminalOutcome::Interrupted
                    };
                    let finish = FinishMessage {
                        outcome,
                        error_category: Some(category),
                        reason: Some(reason.clone()),
                    };
                    ctx.writer
                        .finish_message(started_resp.revision_id, finish)
                        .await;
                    let _ = finish_req_pump(
                        req_pump_handle.take(),
                        &ctx.writer,
                        started.request_revision_id,
                    )
                    .await;
                    let _ = ctx
                        .writer
                        .finish_exchange(
                            started.exchange_id,
                            FinishExchange {
                                outcome,
                                ended_at_ms: Some(now_ms()),
                                duration_ms: Some(elapsed_ms(&started_instant)),
                                error_category: Some(category),
                                reason: Some(reason),
                            },
                            true,
                        )
                        .await;
                    return plain_response(
                        StatusCode::BAD_GATEWAY,
                        "Upstream response body failed.\n",
                    );
                }
            }
        }
        if complete {
            ctx.writer
                .finish_message(started_resp.revision_id, FinishMessage::complete())
                .await;
            let req_result = finish_req_pump(
                req_pump_handle.take(),
                &ctx.writer,
                started.request_revision_id,
            )
            .await;
            if matches!(req_result, PumpResult::Cancelled) {
                return plain_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "Capture listener stopped before the exchange finished.\n",
                );
            }
            let request_for_hooks = sent_request.clone().unwrap_or_else(|| ParsedRequest {
                method: sent_method.as_str().to_string(),
                target: sent_target.clone(),
                version: format_http_version(req_parts.version),
                headers: header_list(&req_parts.headers),
                body: Vec::new(),
            });
            let mut draft = ParsedResponse {
                version: format_http_version(resp_version),
                status: resp_status.as_u16(),
                reason: resp_reason.clone().unwrap_or_default(),
                headers: header_list(&resp_parts.headers),
                body: concat(&prefix),
            };
            let run = match await_hooks(
                run_response_hooks(&hooks, &hook_ctx, &request_for_hooks, &mut draft),
                &ctx,
                &conn.client,
            )
            .await
            {
                HookWait::Done(run) => run,
                HookWait::Shutdown => {
                    return plain_response(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "Capture listener stopped while the response was held.\n",
                    );
                }
                HookWait::ClientGone => {
                    return finish_client_gone(&ctx, &started, started_instant).await;
                }
            };
            if let Some(applied_by) = &run.applied_by {
                let _ = ctx
                    .writer
                    .record_derived(DerivedRevision {
                        exchange_id: started.exchange_id,
                        direction: MessageDirection::Response,
                        source_revision_id: None,
                        method: None,
                        target: None,
                        status_code: Some(draft.status),
                        reason_phrase: Some(draft.reason.clone()),
                        protocol_version: draft.version.clone(),
                        headers: header_fields(&draft.headers),
                        body: Some(draft.body.clone()),
                        applied_by: applied_by.clone(),
                        recorded_at_ms: now_ms(),
                    })
                    .await;
            }
            if run.action == HookAction::Drop {
                return finish_dropped(
                    &ctx,
                    started.exchange_id,
                    started_instant,
                    format!(
                        "response dropped by {}",
                        run.dropped_by.as_deref().unwrap_or("a hook")
                    ),
                    "Response dropped by the proxy.\n",
                )
                .await;
            }
            let mut finish = final_exchange_finish(
                TerminalOutcome::Complete,
                None,
                None,
                req_result,
                &started_instant,
            );
            if finish.reason.is_none() {
                finish.reason = upstream_note.clone();
            }
            let _ = ctx
                .writer
                .finish_exchange(started.exchange_id, finish, true)
                .await;
            if run.applied_by.is_some() {
                let status = StatusCode::from_u16(draft.status).unwrap_or(resp_status);
                let headers =
                    edited_headers(&draft.headers, draft.body.len(), !resp_cannot_have_body);
                let mut response = respond(
                    status,
                    headers,
                    CaptureBody::full_bytes(Bytes::from(draft.body)),
                );
                if (status != resp_status
                    || draft.reason != resp_reason.clone().unwrap_or_default())
                    && let Ok(reason) =
                        hyper::ext::ReasonPhrase::try_from(draft.reason.into_bytes())
                {
                    response.extensions_mut().insert(reason);
                }
                return response;
            }
            let body = Bytes::from(concat(&prefix));
            let mut headers = client_headers;
            if resp_has_te {
                headers.insert(
                    CONTENT_LENGTH,
                    HeaderValue::from_str(&body.len().to_string()).expect("decimal length"),
                );
            }
            return respond(resp_status, headers, CaptureBody::full_bytes(body));
        }
    }

    let client_body = if let Some(resp_body_id) = started_resp.body_id {
        let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, io::Error>>(BODY_CHANNEL_CAPACITY);
        let pump_ctx = Arc::clone(&ctx);
        let resp_rev_id = started_resp.revision_id;
        let exchange_id = started.exchange_id;
        let req_rev_id = started.request_revision_id;
        let delivered = Arc::new(AtomicBool::new(false));
        let pump_delivered = Arc::clone(&delivered);
        let req_pump_handle = req_pump_handle.take();
        ctx.spawn(async move {
            pump_response_body(
                resp_incoming,
                resp_body_id,
                resp_rev_id,
                exchange_id,
                req_rev_id,
                req_pump_handle,
                started_instant,
                pump_ctx,
                tx,
                pump_delivered,
                upstream_note,
            )
            .await;
        });
        CaptureBody::streaming_tracked(
            std::mem::take(&mut prefix),
            rx,
            resp_content_length,
            delivered,
        )
    } else {
        // No response body (HEAD, 204, 304, 1xx): wait for request body pump,
        // finalize response and exchange, and await SQLite commit before
        // returning the response to the client.
        let req_result = finish_req_pump(
            req_pump_handle.take(),
            &ctx.writer,
            started.request_revision_id,
        )
        .await;
        if matches!(req_result, PumpResult::Cancelled) {
            return plain_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "Capture listener stopped before the exchange finished.\n",
            );
        }
        ctx.writer
            .finish_message(started_resp.revision_id, FinishMessage::complete())
            .await;
        let mut finish = final_exchange_finish(
            TerminalOutcome::Complete,
            None,
            None,
            req_result,
            &started_instant,
        );
        if finish.reason.is_none() {
            finish.reason = upstream_note.clone();
        }
        let _ = ctx
            .writer
            .finish_exchange(started.exchange_id, finish, true)
            .await;
        CaptureBody::empty()
    };

    respond(resp_status, client_headers, client_body)
}

/// Result of reading a response body before hooks.
enum Prebuffered {
    Complete(Vec<Bytes>),
    Overflow(Vec<Bytes>),
    Failed {
        category: ErrorCategory,
        reason: String,
        storage: bool,
    },
}

/// Reads (and records) up to [`HOOK_BODY_LIMIT`] bytes of a response body.
async fn prebuffer_response(
    incoming: &mut Incoming,
    body_id: BodyId,
    writer: &CaptureWriter,
) -> Prebuffered {
    let mut chunks = Vec::new();
    let mut total = 0usize;
    while let Some(frame) = incoming.frame().await {
        match frame {
            Ok(frame) => {
                let Ok(data) = frame.into_data() else {
                    continue;
                };
                if data.is_empty() {
                    continue;
                }
                if writer.append_body(body_id, data.clone()).await.is_err() {
                    return Prebuffered::Failed {
                        category: ErrorCategory::StorageError,
                        reason: "capture storage failed during response body".to_string(),
                        storage: true,
                    };
                }
                total += data.len();
                chunks.push(data);
                if total > HOOK_BODY_LIMIT {
                    return Prebuffered::Overflow(chunks);
                }
            }
            Err(err) => {
                return Prebuffered::Failed {
                    category: ErrorCategory::UpstreamDisconnected,
                    reason: format!("upstream error during response body: {err}"),
                    storage: false,
                };
            }
        }
    }
    Prebuffered::Complete(chunks)
}

/// Terminal state of an exchange whose response ended with `resp_outcome`,
/// given how the request body ended.
fn final_exchange_finish(
    resp_outcome: TerminalOutcome,
    resp_category: Option<ErrorCategory>,
    resp_reason: Option<String>,
    req_result: PumpResult,
    started_instant: &Instant,
) -> FinishExchange {
    let (outcome, category, reason) = if resp_outcome != TerminalOutcome::Complete {
        (resp_outcome, resp_category, resp_reason)
    } else {
        match req_result {
            PumpResult::Complete | PumpResult::Cancelled => (TerminalOutcome::Complete, None, None),
            PumpResult::ClientCancelled => (
                TerminalOutcome::Interrupted,
                Some(ErrorCategory::ClientCancelled),
                Some("client cancelled request body".to_string()),
            ),
            PumpResult::StorageFailed => (
                TerminalOutcome::Failed,
                Some(ErrorCategory::StorageError),
                Some("capture storage failed".to_string()),
            ),
            PumpResult::UpstreamError(reason) => (
                TerminalOutcome::Interrupted,
                Some(ErrorCategory::UpstreamDisconnected),
                Some(reason),
            ),
        }
    };
    FinishExchange {
        outcome,
        ended_at_ms: Some(now_ms()),
        duration_ms: Some(elapsed_ms(started_instant)),
        error_category: category,
        reason,
    }
}

/// Ends an exchange whose request body failed before it was sent.
async fn fail_request_body(
    ctx: &ServerContext,
    started: &StartedExchange,
    outcome: PumpResult,
    started_instant: Instant,
) -> Response<CaptureBody> {
    if matches!(outcome, PumpResult::Cancelled) {
        return plain_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "Capture listener stopped before the request was sent.\n",
        );
    }
    let _ = ctx
        .writer
        .finish_exchange(
            started.exchange_id,
            final_exchange_finish(
                TerminalOutcome::Complete,
                None,
                None,
                outcome,
                &started_instant,
            ),
            true,
        )
        .await;
    plain_response(StatusCode::BAD_REQUEST, "Request body failed.\n")
}

async fn finish_client_gone(
    ctx: &ServerContext,
    started: &StartedExchange,
    started_instant: Instant,
) -> Response<CaptureBody> {
    let _ = ctx
        .writer
        .finish_exchange(
            started.exchange_id,
            FinishExchange {
                outcome: TerminalOutcome::Interrupted,
                ended_at_ms: Some(now_ms()),
                duration_ms: Some(elapsed_ms(&started_instant)),
                error_category: Some(ErrorCategory::ClientCancelled),
                reason: Some(
                    "client disconnected while a proxy hook held the exchange".to_string(),
                ),
            },
            true,
        )
        .await;
    plain_response(StatusCode::BAD_REQUEST, "Client connection closed.\n")
}

async fn finish_dropped(
    ctx: &ServerContext,
    exchange_id: ExchangeId,
    started_instant: Instant,
    reason: String,
    body: &'static str,
) -> Response<CaptureBody> {
    let _ = ctx
        .writer
        .finish_exchange(
            exchange_id,
            FinishExchange {
                outcome: TerminalOutcome::Interrupted,
                ended_at_ms: Some(now_ms()),
                duration_ms: Some(elapsed_ms(&started_instant)),
                error_category: Some(ErrorCategory::Other),
                reason: Some(reason),
            },
            true,
        )
        .await;
    plain_response(StatusCode::BAD_GATEWAY, body)
}

/// Why the upstream could not be reached: the stored reason and category and
/// the response the client receives.
struct UpstreamFailure {
    category: ErrorCategory,
    reason: String,
    response: Box<Response<CaptureBody>>,
}

/// Dials, authenticates and handshakes a new upstream HTTP/1.1 connection.
async fn open_upstream(
    ctx: &ServerContext,
    target: &Target,
    route: &Route<'_>,
    pool: &UpstreamPool,
    key: &str,
    websocket: bool,
) -> Result<Sender, UpstreamFailure> {
    // Serialize the first TLS handshake so simultaneous streams can share
    // the sender before the first response arrives.
    let mut slot = pool.h2.lock().await;
    if !websocket
        && let Some((cached, sender)) = slot.as_ref()
        && cached == key
        && !sender.is_closed()
    {
        return Ok(Sender::H2(sender.clone()));
    }
    let io = connect_upstream(ctx, target, route, !websocket).await?;
    if matches!(&io, UpstreamIo::Tls(tls) if tls.get_ref().1.alpn_protocol()==Some(b"h2")) {
        let (sender, connection) = client_http2::handshake(TokioExecutor::new(), TokioIo::new(io))
            .await
            .map_err(|err| UpstreamFailure {
                category: ErrorCategory::ProtocolError,
                reason: format!("upstream HTTP/2 handshake failed: {err}"),
                response: Box::new(plain_response(
                    StatusCode::BAD_GATEWAY,
                    "Upstream HTTP/2 handshake failed.\n",
                )),
            })?;
        tokio::spawn(async move {
            let _ = connection.await;
        });
        *slot = Some((key.to_owned(), sender.clone()));
        return Ok(Sender::H2(sender));
    }
    drop(slot);
    match client_http1::Builder::new()
        .preserve_header_case(true)
        .handshake(TokioIo::new(io))
        .await
    {
        Ok((sender, connection)) => {
            // Not registered with the listener: an idle pooled connection
            // must not hold up a drain. It ends with its client connection.
            tokio::spawn(async move {
                let _ = connection.with_upgrades().await;
            });
            Ok(Sender::H1(sender))
        }
        Err(err) => Err(UpstreamFailure {
            category: ErrorCategory::ProtocolError,
            reason: format!("upstream HTTP/1.1 handshake failed: {err}"),
            response: Box::new(plain_response(
                StatusCode::BAD_GATEWAY,
                "Upstream HTTP/1.1 handshake failed.\n",
            )),
        }),
    }
}

async fn connect_upstream(
    ctx: &ServerContext,
    target: &Target,
    route: &Route<'_>,
    offer_h2: bool,
) -> Result<UpstreamIo, UpstreamFailure> {
    let connect_host = target.connect_host.trim_matches(|c| c == '[' || c == ']');
    let explicit = matches!(route, Route::Tls(tls) if tls.explicit.is_some());
    let config = ctx.engine.config();
    let dialed = if explicit {
        // Explicit overrides point at a loopback socket address.
        match tokio::time::timeout(
            UPSTREAM_CONNECT_TIMEOUT,
            TcpStream::connect((connect_host, target.connect_port)),
        )
        .await
        {
            Ok(result) => result,
            Err(_) => Err(io::Error::new(io::ErrorKind::TimedOut, "connect timed out")),
        }
    } else {
        config
            .dialer
            .connect(connect_host, target.connect_port)
            .await
    };
    let tcp = match dialed {
        Ok(stream) => {
            let _ = stream.set_nodelay(true);
            stream
        }
        Err(err) if err.kind() == io::ErrorKind::TimedOut => {
            return Err(UpstreamFailure {
                category: ErrorCategory::UpstreamConnectFailed,
                reason: format!(
                    "timed out connecting to {}:{}",
                    target.connect_host, target.connect_port
                ),
                response: Box::new(plain_response(
                    StatusCode::GATEWAY_TIMEOUT,
                    "Upstream connection timed out.\n",
                )),
            });
        }
        Err(err) => {
            return Err(UpstreamFailure {
                category: ErrorCategory::UpstreamConnectFailed,
                reason: format!(
                    "could not connect to {}:{}: {err}",
                    target.connect_host, target.connect_port
                ),
                response: Box::new(plain_response(
                    StatusCode::BAD_GATEWAY,
                    "Upstream connection failed.\n",
                )),
            });
        }
    };
    let Route::Tls(tls_route) = route else {
        return Ok(UpstreamIo::Plain(tcp));
    };
    let result = match &tls_route.explicit {
        Some(connector) => connector
            .connect_with_alpn(tcp, &tls_route.server_name, offer_h2)
            .await
            .map(|s| (s, UpstreamTrustCategory::Verified)),
        None => match config.upstream_tls() {
            Ok(tls) => tls
                .connect(
                    tcp,
                    &tls_route.server_name,
                    config.settings.tls.ignore_upstream_errors,
                    offer_h2,
                )
                .await
                .map(|s| (s.stream, s.trust)),
            Err(reason) => {
                return Err(UpstreamFailure {
                    category: ErrorCategory::UpstreamConnectFailed,
                    reason: format!("upstream TLS is not configured: {reason}"),
                    response: Box::new(plain_response(
                        StatusCode::BAD_GATEWAY,
                        "Upstream TLS is not configured.\n",
                    )),
                });
            }
        },
    };
    match result {
        Ok((tls, trust)) => {
            tls_route.verified.fetch_add(1, Ordering::AcqRel);
            if trust != UpstreamTrustCategory::Verified {
                *tls_route
                    .accepted_invalid
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = Some(trust);
            }
            Ok(UpstreamIo::Tls(Box::new(tls)))
        }
        Err(err) => {
            *tls_route.rejected.lock().unwrap_or_else(|p| p.into_inner()) = Some(err.category);
            let body = format!(
                "Upstream certificate rejected ({}): {}. The origin did not pass validation, so this intercepted connection is closed.\n",
                err.category,
                err.category.describe()
            );
            let mut response = text_response(StatusCode::BAD_GATEWAY, body);
            response
                .headers_mut()
                .insert(CONNECTION, HeaderValue::from_static("close"));
            Err(UpstreamFailure {
                category: ErrorCategory::UpstreamConnectFailed,
                reason: err.to_string(),
                response: Box::new(response),
            })
        }
    }
}

#[derive(Clone, Debug)]
enum PumpResult {
    Complete,
    ClientCancelled,
    StorageFailed,
    UpstreamError(String),
    /// The session cancelled the stream (drain expired or storage failed);
    /// the writer's final sweep records its terminal state.
    Cancelled,
}

async fn pump_request_body(
    mut incoming: Incoming,
    body_id: BodyId,
    revision_id: RevisionId,
    writer: CaptureWriter,
    tx: mpsc::Sender<Result<Frame<Bytes>, io::Error>>,
    client: Arc<ClientConn>,
) -> PumpResult {
    // An EOF the client sent while this request is in service is held back
    // (see `client::HalfCloseIo`). Once held, take every frame hyper already
    // decoded: the body either ends (a half-close after a complete request)
    // or it is truncated, and then hyper must see the EOF to report it.
    let mut eof_released = false;
    loop {
        let next = if eof_released {
            incoming.frame().await
        } else {
            tokio::select! {
                biased;
                frame = incoming.frame() => frame,
                () = client.eof_held() => {
                    match tokio::time::timeout(Duration::ZERO, incoming.frame()).await {
                        Ok(frame) => frame,
                        Err(_) => {
                            client.release_eof();
                            eof_released = true;
                            continue;
                        }
                    }
                }
            }
        };
        let Some(frame_res) = next else {
            break;
        };
        if writer.scope().is_cancelled() {
            return PumpResult::Cancelled;
        }
        match frame_res {
            Ok(frame) => {
                if let Some(data) = frame.data_ref()
                    && !data.is_empty()
                    && writer.append_body(body_id, data.clone()).await.is_err()
                {
                    writer
                        .finish_message(
                            revision_id,
                            FinishMessage {
                                outcome: TerminalOutcome::Failed,
                                error_category: Some(ErrorCategory::StorageError),
                                reason: Some(
                                    "capture storage failed during request body".to_string(),
                                ),
                            },
                        )
                        .await;
                    let _ = tx
                        .send(Err(io::Error::other("capture storage failed")))
                        .await;
                    return PumpResult::StorageFailed;
                }
                if tx.send(Ok(frame)).await.is_err() {
                    if writer.scope().is_cancelled() {
                        return PumpResult::Cancelled;
                    }
                    writer
                        .finish_message(
                            revision_id,
                            FinishMessage {
                                outcome: TerminalOutcome::Interrupted,
                                error_category: Some(ErrorCategory::UpstreamDisconnected),
                                reason: Some(
                                    "upstream closed while reading request body".to_string(),
                                ),
                            },
                        )
                        .await;
                    return PumpResult::UpstreamError(
                        "upstream closed while reading request body".to_string(),
                    );
                }
            }
            Err(err) => {
                if writer.scope().is_cancelled() {
                    return PumpResult::Cancelled;
                }
                let reason = format!("client disconnected during request body: {err}");
                writer
                    .finish_message(
                        revision_id,
                        FinishMessage {
                            outcome: TerminalOutcome::Interrupted,
                            error_category: Some(ErrorCategory::ClientCancelled),
                            reason: Some(reason),
                        },
                    )
                    .await;
                let _ = tx.send(Err(io::Error::other(err))).await;
                return PumpResult::ClientCancelled;
            }
        }
    }

    writer
        .finish_message(revision_id, FinishMessage::complete())
        .await;
    PumpResult::Complete
}

async fn finish_req_pump(
    handle: Option<tokio::task::JoinHandle<PumpResult>>,
    writer: &CaptureWriter,
    req_rev_id: RevisionId,
) -> PumpResult {
    let Some(handle) = handle else {
        return PumpResult::Complete;
    };
    match handle.await {
        Ok(res) => res,
        Err(_) if writer.scope().is_cancelled() => PumpResult::Cancelled,
        Err(_) => {
            writer
                .finish_message(
                    req_rev_id,
                    FinishMessage {
                        outcome: TerminalOutcome::Interrupted,
                        error_category: Some(ErrorCategory::Shutdown),
                        reason: Some("request body task aborted".to_string()),
                    },
                )
                .await;
            PumpResult::UpstreamError("request body task aborted".to_string())
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn pump_response_body(
    mut incoming: Incoming,
    body_id: BodyId,
    resp_rev_id: RevisionId,
    exchange_id: ExchangeId,
    req_rev_id: RevisionId,
    req_pump_handle: Option<tokio::task::JoinHandle<PumpResult>>,
    started_instant: Instant,
    ctx: Arc<ServerContext>,
    tx: mpsc::Sender<Result<Frame<Bytes>, io::Error>>,
    delivered: Arc<AtomicBool>,
    complete_note: Option<String>,
) {
    let mut resp_outcome = TerminalOutcome::Complete;
    let mut resp_category: Option<ErrorCategory> = None;
    let mut resp_reason: Option<String> = None;
    // Hyper drops a fixed-length body once it has taken every byte, which can
    // close `tx` before the origin's end-of-stream reaches this pump.
    let client_has_all = || delivered.load(Ordering::Acquire);
    let mut client_done = false;

    loop {
        let frame_res = if client_done {
            match incoming.frame().await {
                Some(frame) => frame,
                None => break,
            }
        } else {
            // Notice a client that went away even while the origin is idle.
            tokio::select! {
                biased;
                () = tx.closed() => {
                    if client_has_all() {
                        // Keep reading so the origin's end-of-stream decides
                        // the recorded outcome.
                        client_done = true;
                        continue;
                    }
                    resp_outcome = TerminalOutcome::Interrupted;
                    resp_category = Some(ErrorCategory::ClientCancelled);
                    resp_reason = Some("client disconnected during response body".to_string());
                    break;
                }
                frame = incoming.frame() => match frame {
                    Some(frame) => frame,
                    None => break,
                },
            }
        };
        match frame_res {
            Ok(frame) => {
                if let Some(data) = frame.data_ref()
                    && !data.is_empty()
                    && ctx.writer.append_body(body_id, data.clone()).await.is_err()
                {
                    resp_outcome = TerminalOutcome::Failed;
                    resp_category = Some(ErrorCategory::StorageError);
                    resp_reason = Some("capture storage failed during response body".to_string());
                    let _ = tx
                        .send(Err(io::Error::other("capture storage failed")))
                        .await;
                    break;
                }
                if client_done {
                    continue;
                }
                if tx.send(Ok(frame)).await.is_err() {
                    if client_has_all() {
                        client_done = true;
                        continue;
                    }
                    resp_outcome = TerminalOutcome::Interrupted;
                    resp_category = Some(ErrorCategory::ClientCancelled);
                    resp_reason = Some("client disconnected during response body".to_string());
                    break;
                }
            }
            Err(err) => {
                resp_outcome = TerminalOutcome::Interrupted;
                resp_category = Some(ErrorCategory::UpstreamDisconnected);
                resp_reason = Some(format!("upstream error during response body: {err}"));
                let _ = tx.send(Err(io::Error::other(err))).await;
                break;
            }
        }
    }

    let req_result = finish_req_pump(req_pump_handle, &ctx.writer, req_rev_id).await;

    // After a storage failure the stream records that failure itself, while
    // small terminal updates may still commit, whatever cut it off (its own
    // append, or the cancellation the failure triggered). A stream the
    // listener cancelled for another reason (drain expired) is finalized by
    // the listener's sweep with its own cause.
    if ctx.writer.is_failed() {
        if resp_outcome == TerminalOutcome::Complete
            || resp_category != Some(ErrorCategory::StorageError)
        {
            resp_outcome = TerminalOutcome::Failed;
            resp_category = Some(ErrorCategory::StorageError);
            resp_reason = Some("capture storage failed during response body".to_string());
        }
    } else if ctx.writer.scope().is_cancelled() || matches!(req_result, PumpResult::Cancelled) {
        return;
    }

    ctx.writer
        .finish_message(
            resp_rev_id,
            FinishMessage {
                outcome: resp_outcome,
                error_category: resp_category,
                reason: resp_reason.clone(),
            },
        )
        .await;

    let mut finish = final_exchange_finish(
        resp_outcome,
        resp_category,
        resp_reason,
        req_result,
        &started_instant,
    );
    if finish.outcome == TerminalOutcome::Complete && finish.reason.is_none() {
        finish.reason = complete_note;
    }

    // Wait for SQLite commit before dropping `tx` (which signals EOF to the
    // client) so the exchange is durable as soon as the client receives EOF.
    let _ = ctx.writer.finish_exchange(exchange_id, finish, true).await;

    drop(tx);
}

pub(super) async fn fail_before_response(
    writer: &CaptureWriter,
    exchange_id: ExchangeId,
    req_rev_id: RevisionId,
    request_complete: bool,
    category: ErrorCategory,
    reason: String,
    started_instant: Instant,
) {
    let req_finish = if request_complete {
        FinishMessage::complete()
    } else {
        FinishMessage {
            outcome: TerminalOutcome::Interrupted,
            error_category: Some(category),
            reason: Some(reason.clone()),
        }
    };
    writer.finish_message(req_rev_id, req_finish).await;
    let _ = writer
        .finish_exchange(
            exchange_id,
            FinishExchange {
                outcome: TerminalOutcome::Failed,
                ended_at_ms: Some(now_ms()),
                duration_ms: Some(elapsed_ms(&started_instant)),
                error_category: Some(category),
                reason: Some(reason),
            },
            true,
        )
        .await;
}

pub(crate) fn websocket_upgrade(headers: &HeaderMap) -> bool {
    let has_token = |name: &str, token: &str| {
        headers
            .get_all(name)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .any(|s| s.split(',').any(|v| v.trim().eq_ignore_ascii_case(token)))
    };
    has_token("connection", "upgrade") && has_token("upgrade", "websocket")
}

pub(crate) fn set_upgrade(headers: &mut HeaderMap) {
    headers.remove("sec-websocket-extensions");
    headers.insert(CONNECTION, HeaderValue::from_static("Upgrade"));
    headers.insert("upgrade", HeaderValue::from_static("websocket"));
}

pub(crate) fn copy_end_to_end_headers(src: &HeaderMap, strip_content_length: bool) -> HeaderMap {
    let mut connection_tokens: HashSet<String> = HashSet::new();
    for val in src.get_all(CONNECTION) {
        if let Ok(s) = val.to_str() {
            for token in s.split(',') {
                let token = token.trim().to_ascii_lowercase();
                if !token.is_empty() {
                    connection_tokens.insert(token);
                }
            }
        }
    }

    let mut dst = HeaderMap::with_capacity(src.len());
    for (name, value) in src.iter() {
        let lower = name.as_str();
        if HOP_BY_HOP_HEADERS.contains(&lower) || connection_tokens.contains(lower) {
            continue;
        }
        if strip_content_length && *name == CONTENT_LENGTH {
            continue;
        }
        dst.append(name.clone(), value.clone());
    }
    dst
}

fn extract_headers(map: &HeaderMap) -> Vec<HeaderField> {
    map.iter()
        .map(|(name, value)| HeaderField::new(name.as_str(), value.as_bytes().to_vec()))
        .collect()
}

fn has_header(map: &HeaderMap, name: &str) -> bool {
    HeaderName::from_bytes(name.as_bytes())
        .map(|n| map.contains_key(n))
        .unwrap_or(false)
}

fn parse_content_length(map: &HeaderMap) -> Option<u64> {
    let mut values = map.get_all(CONTENT_LENGTH).iter();
    let first = values.next()?.to_str().ok()?.trim().parse::<u64>().ok()?;
    for next in values {
        let parsed = next.to_str().ok()?.trim().parse::<u64>().ok()?;
        if parsed != first {
            return None;
        }
    }
    Some(first)
}

pub(super) fn format_http_version(version: Version) -> String {
    match version {
        Version::HTTP_09 => "HTTP/0.9".to_string(),
        Version::HTTP_10 => "HTTP/1.0".to_string(),
        Version::HTTP_11 => "HTTP/1.1".to_string(),
        Version::HTTP_2 => "HTTP/2".to_string(),
        Version::HTTP_3 => "HTTP/3".to_string(),
        _ => "HTTP/1.1".to_string(),
    }
}

pub(super) fn plain_response(status: StatusCode, body: &'static str) -> Response<CaptureBody> {
    let mut resp = Response::new(CaptureBody::full_text(body));
    *resp.status_mut() = status;
    *resp.version_mut() = Version::HTTP_11;
    resp.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    resp.headers_mut().insert(
        CONTENT_LENGTH,
        HeaderValue::from_str(&body.len().to_string()).expect("decimal length"),
    );
    resp
}

/// Plain-text response with an owned body.
pub(super) fn text_response(status: StatusCode, body: String) -> Response<CaptureBody> {
    let len = body.len();
    let mut resp = Response::new(CaptureBody::full_bytes(Bytes::from(body)));
    *resp.status_mut() = status;
    *resp.version_mut() = Version::HTTP_11;
    resp.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    resp.headers_mut().insert(
        CONTENT_LENGTH,
        HeaderValue::from_str(&len.to_string()).expect("decimal length"),
    );
    resp
}

pub(crate) fn now_ms() -> i64 {
    let dur = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    i64::try_from(dur.as_millis()).unwrap_or(i64::MAX)
}

pub(super) fn elapsed_ms(started: &Instant) -> u64 {
    u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)
}
