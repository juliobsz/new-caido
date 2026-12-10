//! Selected-host HTTPS inspection on the explicit loopback listener (M3.2,
//! `docs/specs/capture.md`).
//!
//! A `CONNECT` to a host the user explicitly selected is answered with `200`.
//! The listener then completes TLS with the client using a leaf issued by the
//! project CA for that host, and serves the HTTP/1.1 requests inside that TLS
//! session through the normal capture path. Each request reaches the
//! configured loopback origin over a fresh TLS connection that the standard
//! upstream client authenticates against only that host's configured roots
//! and name. A rejected origin fails that exchange with its trust category
//! and closes the inspected connection with a clear diagnostic.
//!
//! The `CONNECT` row records the inspected host, the project CA generation
//! and the client and upstream trust decision categories. Inner exchanges
//! are attached to their own connection record whose protocol is
//! [`INSPECTED_PROTOCOL`]. No key material, TLS secrets or SNI are recorded.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use http::header::HOST;
use http::{Request, Response, StatusCode, Version};
use hyper::body::Incoming;
use hyper::server::conn::http1 as server_http1;
use hyper::service::service_fn;
use hyper::upgrade::OnUpgrade;
use hyper_util::rt::TokioIo;
use tokio::net::TcpStream;

use crate::project::{
    ConnectionId, ConnectionState, ErrorCategory, ExchangeId, FinishExchange, FinishMessage,
    HeaderFidelity, NewConnection, NewRequest, TerminalOutcome,
};
use crate::trust::CaIdentity;
use crate::trust::leaf::{LeafIssuer, ring_provider};

use super::client::{ClientConn, HalfCloseIo, PendingExchange};
use super::http1::{
    CaptureBody, Route, ServerContext, Target, elapsed_ms, format_http_version, forward_exchange,
    now_ms, plain_response, serve_request, text_response,
};
use super::inspect::InspectionTarget;
use super::tunnel::{CONNECT_METHOD, record_established, wait_for_shutdown};
use super::upstream_tls::{UpstreamTlsConnector, UpstreamTlsError, UpstreamTrustCategory};

/// Protocol recorded on the connection record of an inspected TLS session.
pub const INSPECTED_PROTOCOL: &str = "http/1.1 over tls (inspected)";
/// Upper bound on the client-side TLS handshake.
const CLIENT_TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// Inspection state shared by one capture session.
pub(crate) struct Inspection {
    hosts: Vec<InspectedHost>,
    ca_generation: u32,
}

struct InspectedHost {
    target: InspectionTarget,
    connector: UpstreamTlsConnector,
    server_config: Arc<rustls::ServerConfig>,
}

impl std::fmt::Debug for Inspection {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Inspection")
            .field("hosts", &self.hosts.len())
            .field("ca_generation", &self.ca_generation)
            .finish()
    }
}

impl Inspection {
    /// Issues one leaf per selected host from the project CA and prepares
    /// the upstream connectors. The CA key is dropped when this returns.
    pub(crate) fn prepare(
        targets: &[InspectionTarget],
        identity: &CaIdentity,
        ca_private_key_der: &[u8],
    ) -> Result<Self, String> {
        let issuer = LeafIssuer::new(identity, ca_private_key_der).map_err(|e| e.to_string())?;
        let mut hosts = Vec::with_capacity(targets.len());
        for target in targets {
            let leaf = issuer.issue(target.host()).map_err(|e| e.to_string())?;
            let mut server_config = rustls::ServerConfig::builder_with_provider(ring_provider())
                .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
                .map_err(|_| "the TLS provider rejected the protocol versions".to_string())?
                .with_no_client_auth()
                .with_single_cert(leaf.chain, leaf.key)
                .map_err(|_| "the issued inspection certificate was rejected".to_string())?;
            server_config.alpn_protocols = vec![b"http/1.1".to_vec()];
            hosts.push(InspectedHost {
                connector: UpstreamTlsConnector::new(target.roots()),
                target: target.clone(),
                server_config: Arc::new(server_config),
            });
        }
        Ok(Self {
            hosts,
            ca_generation: issuer.generation(),
        })
    }

    /// Index of the selected host a `CONNECT` to `host:port` addresses.
    pub(crate) fn find(&self, host: &str, port: u16) -> Option<usize> {
        self.hosts.iter().position(|h| h.target.matches(host, port))
    }
}

/// Upstream route of one inspected TLS session: the host's connector plus
/// the trust decisions observed so far.
pub(crate) struct InspectedRoute {
    connector: UpstreamTlsConnector,
    server_name: String,
    verified: AtomicU64,
    rejected: Mutex<Option<UpstreamTrustCategory>>,
}

impl InspectedRoute {
    pub(super) async fn connect_tls(
        &self,
        tcp: TcpStream,
    ) -> Result<tokio_rustls::client::TlsStream<TcpStream>, UpstreamTlsError> {
        let result = self.connector.connect(tcp, &self.server_name).await;
        match &result {
            Ok(_) => {
                self.verified.fetch_add(1, Ordering::AcqRel);
            }
            Err(err) => {
                if let Ok(mut slot) = self.rejected.lock() {
                    *slot = Some(err.category);
                }
            }
        }
        result
    }

    fn summary(&self) -> String {
        let verified = self.verified.load(Ordering::Acquire);
        let rejected = self.rejected.lock().ok().and_then(|slot| *slot);
        match rejected {
            Some(category) => format!(
                "upstream trust: {category} ({}); verified connections before rejection: {verified}",
                category.describe()
            ),
            None if verified == 0 => "upstream trust: not attempted".to_string(),
            None => format!(
                "upstream trust: {} for {verified} connection(s)",
                UpstreamTrustCategory::Verified
            ),
        }
    }
}

/// Answers a `CONNECT` to selected host `index`: records the inspected
/// session's metadata row, returns `200`, and serves the session in a task
/// holding the drain guard.
#[allow(clippy::too_many_arguments)]
pub(super) async fn handle_inspected_connect(
    mut req: Request<Incoming>,
    conn_id: ConnectionId,
    peer: SocketAddr,
    tunneled: &AtomicBool,
    ctx: Arc<ServerContext>,
    inspection: Arc<Inspection>,
    index: usize,
    client: &Arc<ClientConn>,
) -> Response<CaptureBody> {
    let authority = inspection.hosts[index].target.authority();
    let started_instant = Instant::now();
    let Some((started, pending)) = PendingExchange::begin(
        &ctx,
        NewRequest {
            connection_id: Some(conn_id),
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
    let drain_guard = ctx.drain_guard.clone();
    let session = Session {
        outer_conn: conn_id,
        exchange_id: started.exchange_id,
        started_instant,
        peer,
        index,
        client: client.nested(),
    };
    tokio::spawn(async move {
        let _drain_guard = drain_guard;
        run_session(on_upgrade, session, inspection, task_ctx).await;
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
    index: usize,
    /// Request state of the TLS session served inside this connection.
    client: Arc<ClientConn>,
}

/// How an inspected session ended.
enum SessionEnd {
    /// The client closed the TLS session cleanly.
    Closed,
    /// The client connection failed mid-session.
    Broken,
    /// The capture session stopped.
    Stopped,
    /// The client connection ended before it was handed over.
    NotOpened,
    /// The client did not complete TLS with the inspection certificate.
    ClientTlsFailed(String),
    /// Storage could not record the session.
    RecordFailed,
}

async fn run_session(
    on_upgrade: OnUpgrade,
    session: Session,
    inspection: Arc<Inspection>,
    ctx: Arc<ServerContext>,
) {
    let host = &inspection.hosts[session.index];
    let route = Arc::new(InspectedRoute {
        connector: host.connector.clone(),
        server_name: host.target.host().to_string(),
        verified: AtomicU64::new(0),
        rejected: Mutex::new(None),
    });
    let mut shutdown_rx = ctx.shutdown_rx.clone();
    let mut response_revision = None;
    let mut inner_conn = None;

    let end = tokio::select! {
        biased;
        () = wait_for_shutdown(&mut shutdown_rx) => SessionEnd::Stopped,
        upgraded = on_upgrade => match upgraded {
            Err(_) => SessionEnd::NotOpened,
            Ok(upgraded) => match record_established(&ctx, session.exchange_id).await {
                None => SessionEnd::RecordFailed,
                Some(revision_id) => {
                    response_revision = Some(revision_id);
                    let acceptor = tokio_rustls::TlsAcceptor::from(Arc::clone(&host.server_config));
                    let handshake = tokio::time::timeout(
                        CLIENT_TLS_HANDSHAKE_TIMEOUT,
                        acceptor.accept(TokioIo::new(upgraded)),
                    );
                    let accepted = tokio::select! {
                        biased;
                        () = wait_for_shutdown(&mut shutdown_rx) => Err(SessionEnd::Stopped),
                        result = handshake => match result {
                            Ok(Ok(tls)) => Ok(tls),
                            Ok(Err(err)) => Err(SessionEnd::ClientTlsFailed(
                                describe_client_tls_failure(&err, inspection.ca_generation),
                            )),
                            Err(_) => Err(SessionEnd::ClientTlsFailed(
                                "the client did not complete the TLS handshake in time".to_string(),
                            )),
                        },
                    };
                    match accepted {
                        Err(end) => end,
                        Ok(tls) => {
                            match ctx
                                .writer
                                .begin_connection(NewConnection {
                                    listener: ctx.listener_addr.to_string(),
                                    peer: session.peer.to_string(),
                                    negotiated_protocol: INSPECTED_PROTOCOL.to_string(),
                                    started_at_ms: now_ms(),
                                })
                                .await
                            {
                                Err(_) => SessionEnd::RecordFailed,
                                Ok(id) => {
                                    inner_conn = Some(id);
                                    serve_inner(tls, id, session.index, &inspection, &route, &ctx, &session.client).await
                                }
                            }
                        }
                    }
                }
            },
        },
    };

    let health = ctx.writer.health();
    let storage_failed = health.is_failed() || matches!(end, SessionEnd::RecordFailed);
    if !storage_failed && health.is_cancelled() {
        // The drain period expired; the writer's final sweep records the stop.
        return;
    }
    let generation = inspection.ca_generation;
    let label = format!(
        "inspected TLS session (leaf from project CA #{generation}); {}",
        route.summary()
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
                format!("{} ({label})", health.stop_cause().reason()),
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

/// Serves HTTP/1.1 inside the client's TLS session until it closes or the
/// capture session stops.
async fn serve_inner(
    tls: tokio_rustls::server::TlsStream<TokioIo<hyper::upgrade::Upgraded>>,
    inner_conn: ConnectionId,
    index: usize,
    inspection: &Arc<Inspection>,
    route: &Arc<InspectedRoute>,
    ctx: &Arc<ServerContext>,
    client: &Arc<ClientConn>,
) -> SessionEnd {
    let svc_inspection = Arc::clone(inspection);
    let svc_route = Arc::clone(route);
    let svc_ctx = Arc::clone(ctx);
    let svc_client = Arc::clone(client);
    let service = service_fn(move |req: Request<Incoming>| {
        let inspection = Arc::clone(&svc_inspection);
        let route = Arc::clone(&svc_route);
        let ctx = Arc::clone(&svc_ctx);
        let client = Arc::clone(&svc_client);
        let method = req.method().clone();
        let served = serve_request(&svc_client, &method, async move {
            handle_inner_request(
                req,
                inner_conn,
                &inspection.hosts[index].target,
                &route,
                ctx,
                &client,
            )
            .await
        });
        async move { Ok::<_, Infallible>(served.await) }
    });
    let mut conn = Box::pin(
        server_http1::Builder::new()
            .keep_alive(true)
            .preserve_header_case(true)
            .serve_connection(
                TokioIo::new(HalfCloseIo::new(tls, Arc::clone(client))),
                service,
            ),
    );
    let mut shutdown_rx = ctx.shutdown_rx.clone();
    let mut graceful = false;
    let result = loop {
        if !graceful && *shutdown_rx.borrow() {
            conn.as_mut().graceful_shutdown();
            graceful = true;
        }
        if graceful {
            break conn.as_mut().await;
        }
        tokio::select! {
            biased;
            res = conn.as_mut() => break res,
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() {
                    conn.as_mut().graceful_shutdown();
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

async fn handle_inner_request(
    req: Request<Incoming>,
    inner_conn: ConnectionId,
    target: &InspectionTarget,
    route: &InspectedRoute,
    ctx: Arc<ServerContext>,
    client: &Arc<ClientConn>,
) -> Response<CaptureBody> {
    if *ctx.shutdown_rx.borrow() || ctx.writer.is_failed() {
        return plain_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "Capture listener is stopping or storage failed.\n",
        );
    }
    // The request must address the selected host this session was opened for.
    let addressed = req
        .uri()
        .authority()
        .map(|a| a.as_str().to_string())
        .or_else(|| {
            req.headers()
                .get(HOST)
                .and_then(|v| v.to_str().ok())
                .map(|s| s.trim().to_string())
        });
    let matches = addressed
        .as_deref()
        .and_then(|raw| raw.parse::<http::uri::Authority>().ok())
        .is_some_and(|a| target.matches(a.host(), a.port_u16().unwrap_or(443)));
    if !matches {
        return text_response(
            StatusCode::MISDIRECTED_REQUEST,
            format!(
                "This inspected TLS session only serves {}.\n",
                target.authority()
            ),
        );
    }
    let origin_path_and_query = req
        .uri()
        .path_and_query()
        .map_or_else(|| "/".to_string(), |pq| pq.as_str().to_string());
    let upstream = target.upstream_addr();
    let forward_target = Target {
        authority_display: target.authority(),
        connect_host: upstream.ip().to_string(),
        connect_port: upstream.port(),
        origin_path_and_query,
    };
    forward_exchange(
        req,
        inner_conn,
        forward_target,
        Route::Tls(route),
        ctx,
        client,
    )
    .await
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
            "the client refused the inspection certificate (TLS alert {alert:?}); trust project CA generation #{generation} in the disposable test browser profile, or clear the selection"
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
