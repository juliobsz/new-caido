//! Tokio + hyper HTTP/1.1 explicit loopback proxy listener (M2.1).
//!
//! Uses standard HTTP/1.1 handling via `hyper`, preserves observed headers
//! (duplicates and raw value bytes), streams request and response bodies in
//! bounded chunks to the dedicated SQLite writer thread, strips hop-by-hop
//! fields per RFC 9110 §7.6.1, and supports clean graceful drain and port
//! release on stop. `CONNECT` requests are handed to the opaque tunnel relay
//! in [`super::tunnel`].

use std::collections::HashSet;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http::header::{CONNECTION, CONTENT_LENGTH, CONTENT_TYPE, HOST, HeaderName, HeaderValue};
use http::{HeaderMap, Method, Request, Response, StatusCode, Uri, Version};
use http_body::{Body, Frame, SizeHint};
use http_body_util::BodyExt as _;
use hyper::body::Incoming;
use hyper::client::conn::http1 as client_http1;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinSet;

use crate::project::{
    BodyCaptureLayer, BodyId, ConnectionId, ConnectionState, ErrorCategory, ExchangeId,
    FinishExchange, FinishMessage, HeaderFidelity, HeaderField, NewBody, NewConnection, NewRequest,
    NewResponse, RevisionId, StartedExchange, TerminalOutcome,
};

use super::writer::CaptureWriter;

pub(super) const UPSTREAM_CONNECT_TIMEOUT: Duration = Duration::from_secs(10);
const BODY_CHANNEL_CAPACITY: usize = 8;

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
            rx: None,
            remaining_exact: Some(0),
            delivered: None,
        }
    }

    fn full_text(text: &'static str) -> Self {
        Self::full_bytes(Bytes::from_static(text.as_bytes()))
    }

    fn full_bytes(bytes: Bytes) -> Self {
        let len = bytes.len() as u64;
        let (tx, rx) = mpsc::channel(1);
        let _ = tx.try_send(Ok(Frame::data(bytes)));
        Self {
            rx: Some(rx),
            remaining_exact: Some(len),
            delivered: None,
        }
    }

    fn streaming(
        rx: mpsc::Receiver<Result<Frame<Bytes>, io::Error>>,
        exact_len: Option<u64>,
    ) -> Self {
        Self {
            rx: Some(rx),
            remaining_exact: exact_len,
            delivered: None,
        }
    }

    /// Like [`Self::streaming`], and `delivered` reports when a fixed-length
    /// body has been fully taken. A zero-length body is delivered up front
    /// because hyper never polls it.
    fn streaming_tracked(
        rx: mpsc::Receiver<Result<Frame<Bytes>, io::Error>>,
        exact_len: Option<u64>,
        delivered: Arc<AtomicBool>,
    ) -> Self {
        if exact_len == Some(0) {
            delivered.store(true, Ordering::Release);
        }
        Self {
            rx: Some(rx),
            remaining_exact: exact_len,
            delivered: Some(delivered),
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
        let Some(rx) = self.rx.as_mut() else {
            return Poll::Ready(None);
        };
        match rx.poll_recv(cx) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Some(Ok(frame))) => {
                if let (Some(rem), Some(data)) = (self.remaining_exact.as_mut(), frame.data_ref()) {
                    *rem = rem.saturating_sub(data.len() as u64);
                    if *rem == 0
                        && let Some(delivered) = &self.delivered
                    {
                        delivered.store(true, Ordering::Release);
                    }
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
        self.rx.is_none()
    }

    fn size_hint(&self) -> SizeHint {
        if self.rx.is_none() {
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

pub(crate) struct ServerContext {
    pub(crate) listener_addr: SocketAddr,
    pub(crate) writer: CaptureWriter,
    pub(crate) shutdown_rx: watch::Receiver<bool>,
    pub(crate) drain_guard: mpsc::Sender<()>,
    /// Hosts explicitly selected for inspection; `None` passes every
    /// `CONNECT` through opaquely.
    pub(crate) inspection: Option<Arc<super::intercept::Inspection>>,
}

/// Runs the TCP accept loop until `shutdown_rx` signals `true`. Drops the
/// `TcpListener` immediately on exit so the port stops admitting connections.
/// On an orderly stop, active streams get `drain_timeout` to finish; after a
/// storage failure they are cancelled at once because nothing more of them
/// can be stored. Cancelled records are finalized by the writer's sweep.
pub(crate) async fn run_accept_loop(
    listener: TcpListener,
    ctx: Arc<ServerContext>,
    drain_timeout: Duration,
    mut drain_rx: mpsc::Receiver<()>,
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
                            handle_client_connection(stream, peer_addr, conn_ctx).await;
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
    // Drop our own copy of ServerContext (and its drain_guard) so drain_rx ends
    // as soon as every spawned connection and body pump finishes.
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
        health.mark_cancelled();
        cancelled_connections = conn_tasks.len();
        conn_tasks.abort_all();
        while conn_tasks.join_next().await.is_some() {}
    }

    DrainOutcome {
        clean: drained && !health.is_failed(),
        cancelled_connections,
    }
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

    let io = TokioIo::new(stream);
    // Set once a CONNECT hands this connection to an opaque tunnel, which then
    // owns finishing the connection record.
    let tunneled = Arc::new(AtomicBool::new(false));
    let svc_ctx = Arc::clone(&ctx);
    let svc_tunneled = Arc::clone(&tunneled);
    let service = service_fn(move |req: Request<Incoming>| {
        let req_ctx = Arc::clone(&svc_ctx);
        let req_tunneled = Arc::clone(&svc_tunneled);
        async move {
            Ok::<_, std::convert::Infallible>(
                handle_request(req, conn_id, peer_addr, &req_tunneled, req_ctx).await,
            )
        }
    });

    let mut conn = Box::pin(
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
            conn.as_mut().graceful_shutdown();
            graceful_signaled = true;
        }
        if graceful_signaled {
            break conn.as_mut().await;
        }
        tokio::select! {
            biased;
            res = conn.as_mut() => break res,
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    conn.as_mut().graceful_shutdown();
                    graceful_signaled = true;
                }
            }
        }
    };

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
}

/// How an exchange reaches its origin.
pub(super) enum Route<'a> {
    /// Plain HTTP/1.1 over TCP to the target.
    Plain,
    /// An inspected HTTPS host: TLS to the configured loopback origin,
    /// authenticated against the host's configured roots and name.
    Tls(&'a super::intercept::InspectedRoute),
}

/// Upstream byte stream: plain TCP or validated TLS.
enum UpstreamIo {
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
        if !scheme.eq_ignore_ascii_case("http") {
            return Err(TargetError::NotImplemented(
                "Only http:// requests are supported by this HTTP/1.1 capture listener.\n",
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
        });
    }

    // Origin-form fallback: only allowed when Host points to a distinct target.
    let host_raw = headers
        .get(HOST)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .ok_or(TargetError::BadRequest(
            "This is an explicit HTTP/1.1 capture proxy. Configure your HTTP client to use it as an HTTP proxy.\n",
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

pub(super) fn is_self_target(host: &str, port: u16, listener_addr: SocketAddr) -> bool {
    if port != listener_addr.port() {
        return false;
    }
    let normalized = host.trim_matches(|c| c == '[' || c == ']');
    if normalized.eq_ignore_ascii_case("localhost") {
        return listener_addr.ip().is_loopback();
    }
    match normalized.parse::<IpAddr>() {
        Ok(ip) => ip == listener_addr.ip(),
        Err(_) => false,
    }
}

async fn handle_request(
    req: Request<Incoming>,
    conn_id: ConnectionId,
    peer: SocketAddr,
    tunneled: &AtomicBool,
    ctx: Arc<ServerContext>,
) -> Response<CaptureBody> {
    if *ctx.shutdown_rx.borrow() || ctx.writer.is_failed() {
        return plain_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "Capture listener is stopping or storage failed.\n",
        );
    }

    if *req.method() == Method::CONNECT {
        return super::tunnel::handle_connect(req, conn_id, peer, tunneled, ctx).await;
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
    forward_exchange(req, conn_id, target, Route::Plain, ctx).await
}

/// Records one exchange and forwards it to its origin over `route`,
/// streaming both bodies through the capture writer.
pub(super) async fn forward_exchange(
    req: Request<Incoming>,
    conn_id: ConnectionId,
    target: Target,
    route: Route<'_>,
    ctx: Arc<ServerContext>,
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

    let started = match ctx
        .writer
        .begin_exchange(NewRequest {
            connection_id: Some(conn_id),
            stream_id: None,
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
        })
        .await
    {
        Ok(started) => started,
        Err(_) => {
            return plain_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "Capture storage failed; listener stopped accepting traffic.\n",
            );
        }
    };

    // From here on the exchange is recorded. If hyper drops this future
    // because it observed the client connection end (EOF or reset) while the
    // request is pending, the guard records the cancellation at once instead
    // of leaving the exchange active until Stop.
    let pending = PendingExchange::arm(&ctx, started.exchange_id, started_instant);
    let response = forward_started(
        req,
        started,
        target,
        route,
        ctx,
        started_instant,
        method,
        req_has_te,
        req_content_length,
    )
    .await;
    pending.disarm();
    response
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
) -> Response<CaptureBody> {
    let (req_parts, req_incoming) = req.into_parts();
    let origin_uri: Uri = match target.origin_path_and_query.parse() {
        Ok(uri) => uri,
        Err(err) => {
            fail_before_response(
                &ctx.writer,
                started.exchange_id,
                started.request_revision_id,
                started.request_body_id.is_none(),
                ErrorCategory::ProtocolError,
                format!(
                    "invalid origin target '{}': {err}",
                    target.origin_path_and_query
                ),
                started_instant,
            )
            .await;
            return plain_response(StatusCode::BAD_REQUEST, "Invalid request target.\n");
        }
    };

    // Connect to the upstream origin (and authenticate it for an inspected host).
    let upstream_io = match connect_upstream(&target, &route).await {
        Ok(io) => io,
        Err(failure) => {
            fail_before_response(
                &ctx.writer,
                started.exchange_id,
                started.request_revision_id,
                started.request_body_id.is_none(),
                ErrorCategory::UpstreamConnectFailed,
                failure.reason,
                started_instant,
            )
            .await;
            return failure.response;
        }
    };

    let (mut sender, upstream_conn) = match client_http1::Builder::new()
        .preserve_header_case(true)
        .handshake(TokioIo::new(upstream_io))
        .await
    {
        Ok(pair) => pair,
        Err(err) => {
            fail_before_response(
                &ctx.writer,
                started.exchange_id,
                started.request_revision_id,
                started.request_body_id.is_none(),
                ErrorCategory::ProtocolError,
                format!("upstream HTTP/1.1 handshake failed: {err}"),
                started_instant,
            )
            .await;
            return plain_response(
                StatusCode::BAD_GATEWAY,
                "Upstream HTTP/1.1 handshake failed.\n",
            );
        }
    };

    tokio::spawn(async move {
        let _ = upstream_conn.await;
    });

    // Build forwarded upstream request headers (hop-by-hop stripped).
    let mut upstream_headers = copy_end_to_end_headers(&req_parts.headers, req_has_te);
    if !upstream_headers.contains_key(HOST)
        && let Ok(val) = HeaderValue::from_str(&target.authority_display)
    {
        upstream_headers.insert(HOST, val);
    }
    upstream_headers.insert(CONNECTION, HeaderValue::from_static("close"));

    // Prepare streaming request body and pump task.
    let (upstream_body, req_pump_handle) = if let Some(req_body_id) = started.request_body_id {
        let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, io::Error>>(BODY_CHANNEL_CAPACITY);
        let writer = ctx.writer.clone();
        let rev_id = started.request_revision_id;
        let handle = tokio::spawn(async move {
            pump_request_body(req_incoming, req_body_id, rev_id, writer, tx).await
        });
        (CaptureBody::streaming(rx, req_content_length), Some(handle))
    } else {
        ctx.writer
            .finish_message(started.request_revision_id, FinishMessage::complete())
            .await;
        (CaptureBody::empty(), None)
    };

    let mut upstream_req = Request::new(upstream_body);
    *upstream_req.method_mut() = method.clone();
    *upstream_req.uri_mut() = origin_uri;
    *upstream_req.version_mut() = Version::HTTP_11;
    *upstream_req.headers_mut() = upstream_headers;

    // Send request and await upstream response headers.
    let upstream_resp = match sender.send_request(upstream_req).await {
        Ok(resp) => resp,
        Err(err) => {
            let req_outcome =
                finish_req_pump(req_pump_handle, &ctx.writer, started.request_revision_id).await;
            if matches!(req_outcome, PumpResult::Cancelled) || ctx.writer.health().is_cancelled() {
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
    let resp_cannot_have_body = method == Method::HEAD
        || resp_status.is_informational()
        || resp_status == StatusCode::NO_CONTENT
        || resp_status == StatusCode::NOT_MODIFIED;

    let started_resp = match ctx
        .writer
        .begin_response(
            started.exchange_id,
            NewResponse {
                status_code: resp_status.as_u16(),
                reason_phrase: resp_reason,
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
            let _ =
                finish_req_pump(req_pump_handle, &ctx.writer, started.request_revision_id).await;
            return plain_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "Capture storage failed while recording response.\n",
            );
        }
    };

    let (resp_parts, resp_incoming) = upstream_resp.into_parts();
    let client_headers = copy_end_to_end_headers(&resp_parts.headers, resp_has_te);

    let client_body = if let Some(resp_body_id) = started_resp.body_id {
        let (tx, rx) = mpsc::channel::<Result<Frame<Bytes>, io::Error>>(BODY_CHANNEL_CAPACITY);
        let pump_ctx = Arc::clone(&ctx);
        let resp_rev_id = started_resp.revision_id;
        let exchange_id = started.exchange_id;
        let req_rev_id = started.request_revision_id;
        let _drain_guard = ctx.drain_guard.clone();
        let delivered = Arc::new(AtomicBool::new(false));
        let pump_delivered = Arc::clone(&delivered);
        tokio::spawn(async move {
            let _guard = _drain_guard;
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
            )
            .await;
        });
        CaptureBody::streaming_tracked(rx, resp_content_length, delivered)
    } else {
        // No response body (HEAD, 204, 304, 1xx): wait for request body pump,
        // finalize response and exchange, and await SQLite commit before
        // returning the response to the client.
        let req_result =
            finish_req_pump(req_pump_handle, &ctx.writer, started.request_revision_id).await;
        if matches!(req_result, PumpResult::Cancelled) {
            return plain_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "Capture listener stopped before the exchange finished.\n",
            );
        }
        ctx.writer
            .finish_message(started_resp.revision_id, FinishMessage::complete())
            .await;
        let exchange_finish = match req_result {
            PumpResult::Complete => {
                FinishExchange::complete(Some(now_ms()), Some(elapsed_ms(&started_instant)))
            }
            PumpResult::ClientCancelled => FinishExchange {
                outcome: TerminalOutcome::Interrupted,
                ended_at_ms: Some(now_ms()),
                duration_ms: Some(elapsed_ms(&started_instant)),
                error_category: Some(ErrorCategory::ClientCancelled),
                reason: Some("client cancelled request body".to_string()),
            },
            PumpResult::StorageFailed => FinishExchange {
                outcome: TerminalOutcome::Failed,
                ended_at_ms: Some(now_ms()),
                duration_ms: Some(elapsed_ms(&started_instant)),
                error_category: Some(ErrorCategory::StorageError),
                reason: Some("capture storage failed".to_string()),
            },
            PumpResult::UpstreamError(reason) => FinishExchange {
                outcome: TerminalOutcome::Interrupted,
                ended_at_ms: Some(now_ms()),
                duration_ms: Some(elapsed_ms(&started_instant)),
                error_category: Some(ErrorCategory::UpstreamDisconnected),
                reason: Some(reason),
            },
            PumpResult::Cancelled => unreachable!("returned above"),
        };
        let _ = ctx
            .writer
            .finish_exchange(started.exchange_id, exchange_finish, true)
            .await;
        CaptureBody::empty()
    };

    let mut client_resp = Response::new(client_body);
    *client_resp.status_mut() = resp_status;
    *client_resp.version_mut() = Version::HTTP_11;
    *client_resp.headers_mut() = client_headers;
    if let Some(reason) = resp_parts.extensions.get::<hyper::ext::ReasonPhrase>() {
        client_resp.extensions_mut().insert(reason.clone());
    }
    client_resp
}

#[derive(Debug)]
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
) -> PumpResult {
    while let Some(frame_res) = incoming.frame().await {
        if writer.health().is_cancelled() {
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
                    if writer.health().is_cancelled() {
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
                if writer.health().is_cancelled() {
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
        Err(_) if writer.health().is_cancelled() => PumpResult::Cancelled,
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

    // A stream the session cancelled (drain expired or storage failed) is
    // finalized by the writer's sweep with the session's own cause.
    if ctx.writer.health().is_cancelled() || matches!(req_result, PumpResult::Cancelled) {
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

    let (final_outcome, final_category, final_reason) = if resp_outcome != TerminalOutcome::Complete
    {
        (resp_outcome, resp_category, resp_reason)
    } else {
        match req_result {
            PumpResult::Complete => (TerminalOutcome::Complete, None, None),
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
            PumpResult::Cancelled => unreachable!("returned above"),
        }
    };

    // Wait for SQLite commit before dropping `tx` (which signals EOF to the
    // client) so the exchange is durable as soon as the client receives EOF.
    let _ = ctx
        .writer
        .finish_exchange(
            exchange_id,
            FinishExchange {
                outcome: final_outcome,
                ended_at_ms: Some(now_ms()),
                duration_ms: Some(elapsed_ms(&started_instant)),
                error_category: final_category,
                reason: final_reason,
            },
            true,
        )
        .await;

    drop(tx);
}

/// Terminal reason stored when the client leaves while its request is pending.
pub(super) const CLIENT_GONE_REASON: &str = "client disconnected while the request was pending";

/// Records a recorded-but-unanswered exchange as cancelled by the client when
/// the future serving it is dropped without finishing it.
///
/// hyper serves HTTP/1.1 without half-close, so an EOF or reset from the
/// client while a request is pending ends the client connection and drops the
/// in-flight service future. That drop is the observable signal. The guard is
/// disarmed whenever the future returns normally (every return path either
/// finished the exchange or handed it to a body pump). A session that is
/// already cancelled (drain expired) or failed is left to its own sweep, which
/// records the truthful stop or storage cause.
pub(super) struct PendingExchange {
    writer: Option<CaptureWriter>,
    drain_guard: mpsc::Sender<()>,
    exchange_id: ExchangeId,
    started_instant: Instant,
}

impl PendingExchange {
    pub(super) fn arm(
        ctx: &ServerContext,
        exchange_id: ExchangeId,
        started_instant: Instant,
    ) -> Self {
        Self {
            writer: Some(ctx.writer.clone()),
            drain_guard: ctx.drain_guard.clone(),
            exchange_id,
            started_instant,
        }
    }

    /// The exchange was finished or handed off; nothing to record on drop.
    pub(super) fn disarm(mut self) {
        self.writer = None;
    }
}

impl Drop for PendingExchange {
    fn drop(&mut self) {
        let Some(writer) = self.writer.take() else {
            return;
        };
        let health = writer.health();
        if health.is_failed() || health.is_cancelled() {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let finish = FinishExchange {
            outcome: TerminalOutcome::Interrupted,
            ended_at_ms: Some(now_ms()),
            duration_ms: Some(elapsed_ms(&self.started_instant)),
            error_category: Some(ErrorCategory::ClientCancelled),
            reason: Some(CLIENT_GONE_REASON.to_string()),
        };
        let exchange_id = self.exchange_id;
        // Holding a drain guard keeps an orderly Stop waiting for this record.
        let drain_guard = self.drain_guard.clone();
        runtime.spawn(async move {
            let _drain_guard = drain_guard;
            // A finish that loses a race with another terminal record is
            // refused as an invalid state and does not fail the session.
            let _ = writer.finish_exchange(exchange_id, finish, true).await;
        });
    }
}

/// Why the upstream could not be reached: the stored reason and the
/// response the client receives.
struct UpstreamFailure {
    reason: String,
    response: Response<CaptureBody>,
}

async fn connect_upstream(
    target: &Target,
    route: &Route<'_>,
) -> Result<UpstreamIo, UpstreamFailure> {
    let connect_host = target.connect_host.trim_matches(|c| c == '[' || c == ']');
    let tcp = match tokio::time::timeout(
        UPSTREAM_CONNECT_TIMEOUT,
        TcpStream::connect((connect_host, target.connect_port)),
    )
    .await
    {
        Ok(Ok(stream)) => {
            let _ = stream.set_nodelay(true);
            stream
        }
        Ok(Err(err)) => {
            return Err(UpstreamFailure {
                reason: format!(
                    "could not connect to {}:{}: {err}",
                    target.connect_host, target.connect_port
                ),
                response: plain_response(StatusCode::BAD_GATEWAY, "Upstream connection failed.\n"),
            });
        }
        Err(_) => {
            return Err(UpstreamFailure {
                reason: format!(
                    "timed out connecting to {}:{}",
                    target.connect_host, target.connect_port
                ),
                response: plain_response(
                    StatusCode::GATEWAY_TIMEOUT,
                    "Upstream connection timed out.\n",
                ),
            });
        }
    };
    match route {
        Route::Plain => Ok(UpstreamIo::Plain(tcp)),
        Route::Tls(inspected) => match inspected.connect_tls(tcp).await {
            Ok(tls) => Ok(UpstreamIo::Tls(Box::new(tls))),
            Err(err) => {
                let body = format!(
                    "Upstream certificate rejected ({}): {}. The selected host's origin did not pass validation against its configured roots and host name, so this inspected connection is closed.\n",
                    err.category,
                    err.category.describe()
                );
                let mut response = text_response(StatusCode::BAD_GATEWAY, body);
                response
                    .headers_mut()
                    .insert(CONNECTION, HeaderValue::from_static("close"));
                Err(UpstreamFailure {
                    reason: err.to_string(),
                    response,
                })
            }
        },
    }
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

fn copy_end_to_end_headers(src: &HeaderMap, strip_content_length: bool) -> HeaderMap {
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
