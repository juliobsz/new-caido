//! HTTP/2 transport for the normalized outbound sender.
use bytes::Bytes;
use http::{Request, Version};
use http_body_util::{BodyExt, Full};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::{AsyncRead, AsyncWrite};

use super::{ParsedRequest, ReadResponse, SendError, Target, authority};

fn protocol(error: impl std::fmt::Display) -> SendError {
    SendError::Protocol(error.to_string())
}

pub(super) async fn exchange(
    io: impl AsyncRead + AsyncWrite + Unpin + Send + 'static,
    wire: &[u8],
    target: &Target,
    limit: usize,
) -> Result<ReadResponse, SendError> {
    let req = ParsedRequest::parse(wire).map_err(protocol)?;
    let scheme = if target.tls { "https" } else { "http" };
    let host = req
        .headers
        .get("host")
        .map(str::to_string)
        .unwrap_or_else(|| authority(target));
    let uri = http::Uri::builder()
        .scheme(scheme)
        .authority(host)
        .path_and_query(req.origin_form())
        .build()
        .map_err(protocol)?;
    let mut builder = Request::builder()
        .method(req.method.as_str())
        .uri(uri)
        .version(Version::HTTP_2);
    for (name, value) in req.headers.iter() {
        builder = builder.header(name, value);
    }
    let mut request = builder
        .body(Full::new(Bytes::from(req.body)))
        .map_err(protocol)?;
    *request.headers_mut() = crate::capture::copy_end_to_end_headers(request.headers(), false);
    request.headers_mut().remove("host");
    let (mut client, connection) =
        hyper::client::conn::http2::handshake(TokioExecutor::new(), TokioIo::new(io))
            .await
            .map_err(protocol)?;
    tokio::spawn(async move {
        let _ = connection.await;
    });
    let response = client.send_request(request).await.map_err(protocol)?;
    let status = response.status().as_u16();
    let mut head = format!("HTTP/2 {status}\r\n").into_bytes();
    let mut headers = Vec::new();
    for (name, value) in response.headers() {
        head.extend_from_slice(name.as_str().as_bytes());
        head.extend_from_slice(b": ");
        head.extend_from_slice(value.as_bytes());
        head.extend_from_slice(b"\r\n");
        headers.push((name.to_string(), value.as_bytes().to_vec()));
    }
    head.extend_from_slice(b"\r\n");
    let mut incoming = response.into_body();
    let mut body = Vec::new();
    let mut truncated = false;
    while let Some(frame) = incoming.frame().await {
        if let Ok(data) = frame.map_err(protocol)?.into_data() {
            let take = (limit - body.len()).min(data.len());
            body.extend_from_slice(&data[..take]);
            if take < data.len() {
                truncated = true;
                break;
            }
        }
    }
    Ok(ReadResponse {
        head,
        headers,
        status,
        body,
        truncated,
        has_body: req.method != "HEAD" && !matches!(status, 204 | 304),
        version: "HTTP/2".into(),
        reason: String::new(),
    })
}
