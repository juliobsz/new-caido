//! Opaque HTTPS `CONNECT` pass-through on the explicit loopback listener
//! (M3.2 tunnel increment, `docs/specs/capture.md`).
//!
//! A tunnel relays bytes between the client and the requested origin without
//! terminating TLS: the client authenticates the origin end to end, and no
//! project CA or browser trust change is involved. Only connection metadata is
//! stored: one `CONNECT` exchange with the target authority, a `200` response
//! without headers or body, timings, a terminal outcome and the number of
//! bytes relayed in each direction. Tunneled bytes are never written to the
//! project, logged or included in diagnostics.
//!
//! Stop closes open tunnels at once (an opaque stream has no message boundary
//! to drain to) and records them as interrupted by the stop.

use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

use http::{Request, Response, StatusCode, Version};
use hyper::body::Incoming;
use hyper::upgrade::OnUpgrade;
use hyper_util::rt::TokioIo;
use tokio::io::{AsyncRead, AsyncReadExt as _, AsyncWrite, AsyncWriteExt as _};
use tokio::net::TcpStream;
use tokio::sync::watch;

use crate::project::{
    ConnectionId, ConnectionState, ErrorCategory, ExchangeId, FinishExchange, FinishMessage,
    HeaderFidelity, NewRequest, NewResponse, RevisionId, StartedExchange, TerminalOutcome,
};

use super::http1::{
    CaptureBody, PendingExchange, ServerContext, UPSTREAM_CONNECT_TIMEOUT, elapsed_ms,
    fail_before_response, format_http_version, is_self_target, now_ms, plain_response,
};

/// Method recorded on tunnel exchanges.
pub(crate) const CONNECT_METHOD: &str = "CONNECT";
/// Reason phrase sent to the client and recorded on the tunnel response.
const ESTABLISHED_REASON: &str = "Connection Established";
/// Size of each relay read buffer.
const RELAY_BUFFER: usize = 16 * 1024;

/// Answers one `CONNECT` request: records tunnel metadata, connects to the
/// origin, and on success returns `200` and relays the upgraded connection in
/// a task that holds the session's drain guard.
///
/// Sets `tunneled` once the client connection is handed to the relay, which
/// then owns finishing the client's connection record.
pub(super) async fn handle_connect(
    req: Request<Incoming>,
    conn_id: ConnectionId,
    peer: std::net::SocketAddr,
    tunneled: &AtomicBool,
    ctx: Arc<ServerContext>,
) -> Response<CaptureBody> {
    let Some(authority) = req.uri().authority().cloned() else {
        return plain_response(
            StatusCode::BAD_REQUEST,
            "CONNECT needs an authority-form target such as example.test:443.\n",
        );
    };
    let Some(port) = authority.port_u16() else {
        return plain_response(
            StatusCode::BAD_REQUEST,
            "CONNECT needs an authority-form target such as example.test:443.\n",
        );
    };
    // Credentials in the target (`user:pass@host:port`) are refused before
    // any network or storage, so they never reach the project or diagnostics.
    if authority.as_str().contains('@') {
        return plain_response(
            StatusCode::BAD_REQUEST,
            "CONNECT target must not include user credentials.\n",
        );
    }
    let host = authority.host().to_string();
    if is_self_target(&host, port, ctx.listener_addr) {
        return plain_response(
            StatusCode::BAD_GATEWAY,
            "Refused proxy loop back to the capture listener itself.\n",
        );
    }
    // Only an explicitly selected host is inspected; everything else passes
    // through opaquely below.
    if let Some(inspection) = ctx.inspection.clone()
        && let Some(index) = inspection.find(&host, port)
    {
        return super::intercept::handle_inspected_connect(
            req, conn_id, peer, tunneled, ctx, inspection, index,
        )
        .await;
    }

    let started_instant = Instant::now();
    // Metadata only: CONNECT request fields (for example Proxy-Authorization)
    // are not stored, and neither direction gets a body record.
    let started = match ctx
        .writer
        .begin_exchange(NewRequest {
            connection_id: Some(conn_id),
            stream_id: None,
            method: CONNECT_METHOD.to_string(),
            authority: authority.as_str().to_string(),
            path: String::new(),
            protocol_version: format_http_version(req.version()),
            headers: Vec::new(),
            fidelity: HeaderFidelity::ParsedFields,
            started_at_ms: now_ms(),
            body: None,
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
    // The client may leave while the origin connect is pending (up to the
    // connect timeout); record that when hyper drops this future.
    let pending = PendingExchange::arm(&ctx, started.exchange_id, started_instant);
    let response = open_tunnel(
        req,
        conn_id,
        tunneled,
        ctx,
        &host,
        port,
        &started,
        started_instant,
    )
    .await;
    pending.disarm();
    response
}

/// Connects to the origin and hands the upgraded client connection to the
/// relay. Runs once the tunnel exchange is recorded.
#[allow(clippy::too_many_arguments)]
async fn open_tunnel(
    mut req: Request<Incoming>,
    conn_id: ConnectionId,
    tunneled: &AtomicBool,
    ctx: Arc<ServerContext>,
    host: &str,
    port: u16,
    started: &StartedExchange,
    started_instant: Instant,
) -> Response<CaptureBody> {
    ctx.writer
        .finish_message(started.request_revision_id, FinishMessage::complete())
        .await;

    let connect_host = host.trim_matches(|c| c == '[' || c == ']');
    let upstream = match tokio::time::timeout(
        UPSTREAM_CONNECT_TIMEOUT,
        TcpStream::connect((connect_host, port)),
    )
    .await
    {
        Ok(Ok(stream)) => {
            let _ = stream.set_nodelay(true);
            stream
        }
        Ok(Err(err)) => {
            fail_before_response(
                &ctx.writer,
                started.exchange_id,
                started.request_revision_id,
                true,
                ErrorCategory::UpstreamConnectFailed,
                format!("could not open tunnel to {host}:{port}: {err}"),
                started_instant,
            )
            .await;
            return plain_response(StatusCode::BAD_GATEWAY, "Upstream connection failed.\n");
        }
        Err(_) => {
            fail_before_response(
                &ctx.writer,
                started.exchange_id,
                started.request_revision_id,
                true,
                ErrorCategory::UpstreamConnectFailed,
                format!("timed out opening tunnel to {host}:{port}"),
                started_instant,
            )
            .await;
            return plain_response(
                StatusCode::GATEWAY_TIMEOUT,
                "Upstream connection timed out.\n",
            );
        }
    };

    // The `200` is recorded only once the client connection is upgraded, so a
    // tunnel that never opened keeps no response record.
    let on_upgrade = hyper::upgrade::on(&mut req);
    tunneled.store(true, Ordering::Release);
    let records = TunnelRecords {
        conn_id,
        exchange_id: started.exchange_id,
        started_instant,
    };
    let task_ctx = Arc::clone(&ctx);
    let drain_guard = ctx.drain_guard.clone();
    tokio::spawn(async move {
        let _drain_guard = drain_guard;
        run_tunnel(on_upgrade, upstream, records, task_ctx).await;
    });

    let mut resp = Response::new(CaptureBody::empty());
    *resp.status_mut() = StatusCode::OK;
    *resp.version_mut() = Version::HTTP_11;
    resp.extensions_mut()
        .insert(hyper::ext::ReasonPhrase::from_static(
            ESTABLISHED_REASON.as_bytes(),
        ));
    resp
}

/// Records a relay task finishes when the tunnel ends.
struct TunnelRecords {
    conn_id: ConnectionId,
    exchange_id: ExchangeId,
    started_instant: Instant,
}

/// Records the tunnel's `200` once the client connection is upgraded.
pub(super) async fn record_established(
    ctx: &ServerContext,
    exchange_id: ExchangeId,
) -> Option<RevisionId> {
    ctx.writer
        .begin_response(
            exchange_id,
            NewResponse {
                status_code: StatusCode::OK.as_u16(),
                reason_phrase: Some(ESTABLISHED_REASON.to_string()),
                protocol_version: format_http_version(Version::HTTP_11),
                headers: Vec::new(),
                fidelity: HeaderFidelity::ParsedFields,
                recorded_at_ms: now_ms(),
                body: None,
            },
        )
        .await
        .ok()
        .map(|started| started.revision_id)
}

/// Which side of the tunnel broke a relay direction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Side {
    Client,
    Origin,
}

/// How a tunnel ended.
enum TunnelEnd {
    /// Both directions reached end of stream.
    Closed,
    /// One side failed or reset its connection.
    Broken(Side),
    /// The session stopped (Stop, project close, shutdown or storage failure).
    Stopped,
    /// The client connection ended before it was handed to the relay.
    NotOpened,
    /// Storage could not record the opened tunnel.
    RecordFailed,
}

async fn run_tunnel(
    on_upgrade: OnUpgrade,
    upstream: TcpStream,
    records: TunnelRecords,
    ctx: Arc<ServerContext>,
) {
    let mut shutdown_rx = ctx.shutdown_rx.clone();
    let to_origin = AtomicU64::new(0);
    let to_client = AtomicU64::new(0);
    let mut response_revision = None;

    let end = tokio::select! {
        biased;
        () = wait_for_shutdown(&mut shutdown_rx) => TunnelEnd::Stopped,
        upgraded = on_upgrade => match upgraded {
            Err(_) => TunnelEnd::NotOpened,
            Ok(upgraded) => match record_established(&ctx, records.exchange_id).await {
                None => TunnelEnd::RecordFailed,
                Some(revision_id) => {
                    response_revision = Some(revision_id);
                    let (client_read, client_write) = tokio::io::split(TokioIo::new(upgraded));
                    let (origin_read, origin_write) = upstream.into_split();
                    let relay = async {
                        tokio::try_join!(
                            relay(client_read, origin_write, Side::Client, Side::Origin, &to_origin),
                            relay(origin_read, client_write, Side::Origin, Side::Client, &to_client),
                        )
                    };
                    tokio::select! {
                        biased;
                        () = wait_for_shutdown(&mut shutdown_rx) => TunnelEnd::Stopped,
                        result = relay => match result {
                            Ok(_) => TunnelEnd::Closed,
                            Err(side) => TunnelEnd::Broken(side),
                        },
                    }
                }
            },
        },
    };
    // Dropping the relay futures above closed both sockets.

    let health = ctx.writer.health();
    // A storage failure also signals shutdown; record it as the failure it is
    // rather than as a user Stop, even after the session began cancelling.
    let storage_failed = health.is_failed() || matches!(end, TunnelEnd::RecordFailed);
    if !storage_failed && health.is_cancelled() {
        // The drain period expired; the writer's final sweep records the stop.
        return;
    }
    let opened = response_revision.is_some();
    let bytes = format!(
        "{} bytes client->origin, {} bytes origin->client; tunneled content was not captured",
        to_origin.load(Ordering::Acquire),
        to_client.load(Ordering::Acquire)
    );
    let ended = Some(now_ms());
    let duration = Some(elapsed_ms(&records.started_instant));
    let ended_as = |outcome, category, reason: String| FinishExchange {
        outcome,
        ended_at_ms: ended,
        duration_ms: duration,
        error_category: Some(category),
        reason: Some(reason),
    };
    let interrupted =
        |category, reason: String| ended_as(TerminalOutcome::Interrupted, category, reason);
    let (finish, conn_state) = match end {
        _ if storage_failed => (
            ended_as(
                TerminalOutcome::Failed,
                ErrorCategory::StorageError,
                if opened {
                    format!("capture storage failed while the tunnel was open: {bytes}")
                } else {
                    "capture storage failed before the tunnel opened".to_string()
                },
            ),
            ConnectionState::Failed,
        ),
        TunnelEnd::Closed => {
            if let Some(revision_id) = response_revision {
                ctx.writer
                    .finish_message(revision_id, FinishMessage::complete())
                    .await;
            }
            (
                FinishExchange {
                    reason: Some(format!("opaque tunnel closed: {bytes}")),
                    ..FinishExchange::complete(ended, duration)
                },
                ConnectionState::Closed,
            )
        }
        TunnelEnd::Broken(Side::Client) => (
            interrupted(
                ErrorCategory::ClientCancelled,
                format!("client ended the tunnel abruptly: {bytes}"),
            ),
            ConnectionState::Interrupted,
        ),
        TunnelEnd::Broken(Side::Origin) => (
            interrupted(
                ErrorCategory::UpstreamDisconnected,
                format!("origin ended the tunnel abruptly: {bytes}"),
            ),
            ConnectionState::Interrupted,
        ),
        TunnelEnd::Stopped if opened => (
            interrupted(
                ErrorCategory::Shutdown,
                format!("{} (opaque tunnel): {bytes}", health.stop_cause().reason()),
            ),
            ConnectionState::Interrupted,
        ),
        TunnelEnd::Stopped => (
            interrupted(
                ErrorCategory::Shutdown,
                format!("{} before the tunnel opened", health.stop_cause().reason()),
            ),
            ConnectionState::Interrupted,
        ),
        TunnelEnd::NotOpened | TunnelEnd::RecordFailed => (
            interrupted(
                ErrorCategory::ClientCancelled,
                "client connection ended before the tunnel opened".to_string(),
            ),
            ConnectionState::Failed,
        ),
    };
    let _ = ctx
        .writer
        .finish_exchange(records.exchange_id, finish, true)
        .await;
    ctx.writer
        .finish_connection(records.conn_id, conn_state, ended)
        .await;
}

/// Copies one direction until end of stream, then half-closes the
/// destination. Counts relayed bytes without retaining them.
async fn relay<R, W>(
    mut from: R,
    mut to: W,
    from_side: Side,
    to_side: Side,
    relayed: &AtomicU64,
) -> Result<(), Side>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let mut buf = vec![0u8; RELAY_BUFFER];
    loop {
        let n = match from.read(&mut buf).await {
            Ok(0) => break,
            Ok(n) => n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => return Err(from_side),
        };
        to.write_all(&buf[..n]).await.map_err(|_| to_side)?;
        relayed.fetch_add(n as u64, Ordering::AcqRel);
    }
    // Half-close: the peer may still be sending in the other direction.
    let _ = to.shutdown().await;
    Ok(())
}

/// Resolves once the session signals shutdown (or its signal is gone).
pub(super) async fn wait_for_shutdown(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow_and_update() {
            return;
        }
        if rx.changed().await.is_err() {
            return;
        }
    }
}
