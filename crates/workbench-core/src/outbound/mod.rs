//! Outbound sends for active tools: the engine's implementation of
//! [`RequestSender`].
//!
//! Every send runs on the engine runtime, so it works with or without a
//! running listener and concurrently with capture. It dials through the
//! engine's [`Dialer`](crate::engine::dialer) (DNS overrides, upstream
//! proxy), negotiates TLS with the engine's upstream TLS settings (client
//! certificates included; `ignore_tls_errors` accepts invalid certificates
//! and records the failure category), writes the request and reads one
//! response delimited by `Content-Length`, chunked encoding or connection
//! close. With `record` set, the exchange is stored in one transaction with
//! the request's [`RequestSource`](crate::net::RequestSource).
//!
//! - **Raw mode** writes `raw` byte for byte, even if malformed.
//! - **Normalized mode** parses the request, rewrites an absolute-form target
//!   to origin form, adds a missing `Host` and fixes `Content-Length`.

mod h2;
mod read;

use std::time::{Duration, Instant};

use tokio::io::AsyncWriteExt as _;
use tokio::sync::oneshot;

use crate::capture::{UpstreamTrustCategory, now_ms};
use crate::engine::{EngineCore, EngineHandle};
use crate::net::{
    OutboundRequest, OutboundResponse, ParsedRequest, RequestSender, SendError, SendFuture, Target,
};
use crate::project::{
    CompleteExchange, CompleteResponse, ErrorCategory, ExchangeId, ExchangeOrigin, FinishExchange,
    HeaderFidelity, HeaderField, TerminalOutcome,
};

use read::{ReadResponse, read_response};

/// Provenance beyond [`crate::net::RequestSource`] for a recorded send.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct SendMeta {
    /// Tool reference stored as `source_ref` (tab, attack or scan ID).
    pub source_ref: Option<String>,
    /// Exchange the request was derived from.
    pub origin_exchange_id: Option<ExchangeId>,
}

impl RequestSender for EngineHandle {
    fn send(&self, request: OutboundRequest) -> SendFuture<'_> {
        let rx = self.send_with(request, SendMeta::default());
        Box::pin(async move { rx.await.unwrap_or(Err(SendError::Cancelled)) })
    }
}

impl EngineHandle {
    /// Sends `request` on the engine runtime. The receiver resolves on any
    /// executor; it fails with [`SendError::Cancelled`] if the engine stops.
    pub fn send_with(
        &self,
        request: OutboundRequest,
        meta: SendMeta,
    ) -> oneshot::Receiver<Result<OutboundResponse, SendError>> {
        let (tx, rx) = oneshot::channel();
        if self.core.is_stopped() {
            let _ = tx.send(Err(SendError::Cancelled));
            return rx;
        }
        let core = std::sync::Arc::clone(&self.core);
        self.spawn(async move {
            let _ = tx.send(perform(&core, request, meta).await);
        });
        rx
    }
}

fn authority(target: &Target) -> String {
    let host = if target.host.contains(':') && !target.host.starts_with('[') {
        format!("[{}]", target.host)
    } else {
        target.host.clone()
    };
    let default = if target.tls { 443 } else { 80 };
    if target.port == default {
        host
    } else {
        format!("{host}:{}", target.port)
    }
}

/// Bytes written for a normalized send.
fn normalize(raw: &[u8], target: &Target) -> Result<Vec<u8>, SendError> {
    let mut req = ParsedRequest::parse(raw)
        .map_err(|err| SendError::Protocol(format!("cannot normalize the request: {err}")))?;
    if req.target.contains("://") && req.method != "CONNECT" {
        req.target = req.origin_form().to_string();
    }
    if req.headers.get("host").is_none() {
        req.headers
            .0
            .insert(0, ("Host".to_string(), authority(target)));
    }
    req.fix_content_length();
    Ok(req.to_bytes())
}

/// What the request looked like, for recording.
struct RecordedRequest {
    method: String,
    path: String,
    version: String,
    headers: Vec<HeaderField>,
    body: Option<Vec<u8>>,
    head_only: bool,
}

fn describe_request(wire: &[u8]) -> RecordedRequest {
    match ParsedRequest::parse(wire) {
        Ok(req) => RecordedRequest {
            head_only: req.method.eq_ignore_ascii_case("HEAD"),
            path: req.target.clone(),
            version: req.version.clone(),
            headers: req
                .headers
                .iter()
                .map(|(n, v)| HeaderField::new(n, v.as_bytes().to_vec()))
                .collect(),
            body: (!req.body.is_empty() || req.headers.get("content-length").is_some())
                .then(|| req.body.clone()),
            method: req.method,
        },
        Err(_) => {
            // Malformed raw bytes: keep them whole as the request body.
            let first = wire
                .split(|b| *b == b' ' || *b == b'\r' || *b == b'\n')
                .next()
                .map(|t| String::from_utf8_lossy(t).into_owned())
                .filter(|t| !t.is_empty())
                .unwrap_or_else(|| "UNKNOWN".to_string());
            RecordedRequest {
                method: first,
                path: String::new(),
                version: "HTTP/1.1".to_string(),
                headers: Vec::new(),
                body: Some(wire.to_vec()),
                head_only: false,
            }
        }
    }
}

struct Sent {
    response: ReadResponse,
    trust: UpstreamTrustCategory,
    elapsed: Duration,
}

async fn exchange(
    core: &EngineCore,
    target: &Target,
    wire: &[u8],
    options: &crate::net::SendOptions,
    head_only: bool,
) -> Result<Sent, SendError> {
    let max_body = options.max_response_bytes;
    let config = core.config();
    let tcp = config
        .dialer
        .connect(&target.host, target.port)
        .await
        .map_err(|err| SendError::Connect(err.to_string()))?;
    let started = Instant::now();
    if target.tls {
        let tls = config.upstream_tls().map_err(SendError::Tls)?;
        let name = target.sni.as_deref().unwrap_or(&target.host);
        let mut stream = tls
            .connect(tcp, name, options.ignore_tls_errors, options.http2)
            .await
            .map_err(|err| SendError::Tls(err.to_string()))?;
        let trust = stream.trust;
        if options.http2 {
            if stream.stream.get_ref().1.alpn_protocol() != Some(b"h2") {
                return Err(SendError::Protocol("Origin did not negotiate h2".into()));
            }
            let response = h2::exchange(stream.stream, wire, target, max_body).await?;
            return Ok(Sent {
                response,
                trust,
                elapsed: started.elapsed(),
            });
        }
        stream
            .stream
            .write_all(wire)
            .await
            .map_err(|err| SendError::Io(err.to_string()))?;
        stream
            .stream
            .flush()
            .await
            .map_err(|err| SendError::Io(err.to_string()))?;
        let response = read_response(&mut stream.stream, head_only, max_body).await?;
        Ok(Sent {
            response,
            trust,
            elapsed: started.elapsed(),
        })
    } else if options.http2 {
        let response = h2::exchange(tcp, wire, target, max_body).await?;
        Ok(Sent {
            response,
            trust: UpstreamTrustCategory::Verified,
            elapsed: started.elapsed(),
        })
    } else {
        let mut tcp = tcp;
        tcp.write_all(wire)
            .await
            .map_err(|err| SendError::Io(err.to_string()))?;
        let response = read_response(&mut tcp, head_only, max_body).await?;
        Ok(Sent {
            response,
            trust: UpstreamTrustCategory::Verified,
            elapsed: started.elapsed(),
        })
    }
}

async fn perform(
    core: &EngineCore,
    request: OutboundRequest,
    meta: SendMeta,
) -> Result<OutboundResponse, SendError> {
    let started_at_ms = now_ms();
    let started = Instant::now();
    let options = request.options.clone();
    if options.http2 && options.raw {
        return Err(SendError::Protocol(
            "Raw mode cannot encode HTTP/2 frames".into(),
        ));
    }
    let wire = if options.raw {
        request.raw.clone()
    } else {
        normalize(&request.raw, &request.target)?
    };
    let mut described = describe_request(&wire);
    if options.http2 {
        described.version = "HTTP/2".into();
    }
    let result = match tokio::time::timeout(
        options.timeout,
        exchange(core, &request.target, &wire, &options, described.head_only),
    )
    .await
    {
        Ok(result) => result,
        Err(_) => Err(SendError::Timeout),
    };

    let mut exchange_id = None;
    if options.record {
        let writer = core.writer().ok_or(SendError::Cancelled)?;
        let origin = ExchangeOrigin {
            source: request.source.as_str().to_string(),
            source_ref: meta.source_ref.clone(),
            origin_exchange_id: meta.origin_exchange_id,
            scheme: Some(if request.target.tls { "https" } else { "http" }.to_string()),
        };
        let ended = now_ms();
        let duration = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let (response, finish) = match &result {
            Ok(sent) => {
                let r = &sent.response;
                let mut reason = None;
                if sent.trust != UpstreamTrustCategory::Verified {
                    reason = Some(format!(
                        "upstream TLS: {} accepted ({}); ignore TLS errors is on",
                        sent.trust,
                        sent.trust.describe()
                    ));
                }
                let (outcome, category) = if r.truncated {
                    reason = Some(format!(
                        "response body truncated at {} bytes",
                        options.max_response_bytes
                    ));
                    (
                        TerminalOutcome::Truncated,
                        Some(ErrorCategory::LimitExceeded),
                    )
                } else {
                    (TerminalOutcome::Complete, None)
                };
                (
                    Some(CompleteResponse {
                        status_code: r.status,
                        reason_phrase: (!r.reason.is_empty()).then(|| r.reason.clone()),
                        protocol_version: r.version.clone(),
                        headers: r
                            .headers
                            .iter()
                            .map(|(n, v)| HeaderField::new(n.clone(), v.clone()))
                            .collect(),
                        body: r.has_body.then(|| r.body.clone()),
                        recorded_at_ms: ended,
                    }),
                    FinishExchange {
                        outcome,
                        ended_at_ms: Some(ended),
                        duration_ms: Some(duration),
                        error_category: category,
                        reason,
                    },
                )
            }
            Err(err) => {
                let category = match err {
                    SendError::Connect(_) | SendError::Tls(_) => {
                        ErrorCategory::UpstreamConnectFailed
                    }
                    SendError::Io(_) => ErrorCategory::UpstreamDisconnected,
                    SendError::Protocol(_) => ErrorCategory::ProtocolError,
                    SendError::Timeout | SendError::Cancelled => ErrorCategory::Other,
                };
                (
                    None,
                    FinishExchange {
                        outcome: TerminalOutcome::Failed,
                        ended_at_ms: Some(ended),
                        duration_ms: Some(duration),
                        error_category: Some(category),
                        reason: Some(err.to_string()),
                    },
                )
            }
        };
        let complete = CompleteExchange {
            origin,
            connection_id: None,
            method: described.method,
            authority: authority(&request.target),
            path: described.path,
            protocol_version: described.version,
            request_headers: described.headers,
            request_body: described.body,
            fidelity: HeaderFidelity::ParsedFields,
            started_at_ms,
            response,
            finish,
        };
        match writer.record_complete(complete).await {
            Ok(recorded) => exchange_id = Some(recorded.exchange_id.as_i64()),
            Err(err) => {
                if result.is_ok() {
                    return Err(SendError::Io(format!(
                        "could not record the exchange: {err}"
                    )));
                }
            }
        }
    }

    let sent = result?;
    let mut raw = sent.response.head;
    raw.extend_from_slice(&sent.response.body);
    Ok(OutboundResponse {
        raw,
        elapsed: sent.elapsed,
        exchange_id,
    })
}
