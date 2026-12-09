//! M2.1 explicit loopback HTTP/1.1 capture integration tests (`docs/specs/capture.md`).
//!
//! Exercises the real product HTTP/1.1 listener via `WorkbenchCore`, owned
//! deterministic loopback origins, and explicit raw-TCP HTTP/1.1 clients
//! (never consulting system or environment proxy settings). Includes the
//! binary POST/201 expectations from the M2.1 acceptance fixture, strict
//! origin-form forwarding, Stop-while-project-open exact-port rebind, close
//! and reopen durability, HTTP/1.1 compatibility cases (keep-alive, duplicate
//! headers, redirects, empty bodies, chunked and compressed responses, bounded
//! large-body chunking), upstream connect failures, refusal of absolute-form
//! `https://` targets and bind error handling. `CONNECT` tunnels are covered
//! by `opaque_tunnel.rs`.

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use workbench_core::{
    BodyCaptureLayer, BodyCompleteness, CaptureConfig, CaptureError, ConnectionState,
    DEFAULT_BODY_CHUNK_SIZE, ErrorCategory, ExchangeState, HeaderFidelity, ListOrder,
    ListenerState, MessageState, WorkbenchCore,
};

const IO_TIMEOUT: Duration = Duration::from_secs(5);
const REBIND_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_HEAD: usize = 16 * 1024;

// Binary fixture payload expectations (aligned with the M2.1 acceptance fixture).
const FIXTURE_METHOD: &str = "POST";
const FIXTURE_PATH: &str = "/m2.1/echo?case=binary";
const FIXTURE_REQ_HEADER: (&str, &str) = ("X-Fixture-Request", "m2.1-client");
const FIXTURE_REQ_CT: &str = "application/octet-stream";
const FIXTURE_REQ_BODY: &[u8] = b"m2.1\x00\r\nX-Not-A-Header: 1\r\n\x80\xfe\xff\x7f-end";
const FIXTURE_STATUS: u16 = 201;
const FIXTURE_REASON: &str = "Created";
const FIXTURE_RESP_HEADER: (&str, &str) = ("X-Fixture-Origin", "m2.1-origin");
const FIXTURE_RESP_CT: &str = "application/octet-stream";

fn fixture_response_body() -> Vec<u8> {
    (0..=255u8).collect()
}

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = std::env::temp_dir().join(format!(
            "wb-m21-{tag}-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[derive(Debug)]
struct RawMessage {
    start_line: String,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl RawMessage {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn header_values(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
            .collect()
    }
}

fn read_head(stream: &mut TcpStream) -> std::io::Result<(String, Vec<(String, String)>)> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n\r\n") {
        if buf.len() >= MAX_HEAD {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "head too large",
            ));
        }
        if stream.read(&mut byte)? == 0 {
            return Err(std::io::Error::new(ErrorKind::UnexpectedEof, "eof in head"));
        }
        buf.push(byte[0]);
    }
    let head =
        String::from_utf8(buf).map_err(|e| std::io::Error::new(ErrorKind::InvalidData, e))?;
    let mut lines = head.trim_end_matches("\r\n").split("\r\n");
    let start_line = lines.next().unwrap_or_default().to_owned();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(n, v)| (n.trim().to_owned(), v.trim().to_owned()))
        .collect();
    Ok((start_line, headers))
}

fn read_line(stream: &mut TcpStream) -> std::io::Result<String> {
    let mut buf = Vec::new();
    let mut byte = [0u8; 1];
    while !buf.ends_with(b"\r\n") {
        if stream.read(&mut byte)? == 0 {
            return Err(std::io::Error::new(ErrorKind::UnexpectedEof, "eof in line"));
        }
        buf.push(byte[0]);
    }
    buf.truncate(buf.len() - 2);
    String::from_utf8(buf).map_err(|e| std::io::Error::new(ErrorKind::InvalidData, e))
}

fn read_chunked_body(stream: &mut TcpStream) -> std::io::Result<Vec<u8>> {
    let mut out = Vec::new();
    loop {
        let size_line = read_line(stream)?;
        let size_hex = size_line.split(';').next().unwrap_or("").trim();
        let size = usize::from_str_radix(size_hex, 16)
            .map_err(|e| std::io::Error::new(ErrorKind::InvalidData, e))?;
        if size == 0 {
            // Consume trailing headers up to empty line.
            while !read_line(stream)?.is_empty() {}
            return Ok(out);
        }
        let start = out.len();
        out.resize(start + size, 0);
        stream.read_exact(&mut out[start..])?;
        let mut crlf = [0u8; 2];
        stream.read_exact(&mut crlf)?;
        if &crlf != b"\r\n" {
            return Err(std::io::Error::new(
                ErrorKind::InvalidData,
                "missing CRLF after chunk",
            ));
        }
    }
}

/// Reads an HTTP/1.1 message framed by Content-Length, chunked TE, or no body
/// (for 204/304/HEAD or request with no CL/TE).
fn read_message(stream: &mut TcpStream, bodyless_status: bool) -> std::io::Result<RawMessage> {
    let (start_line, headers) = read_head(stream)?;
    if bodyless_status {
        return Ok(RawMessage {
            start_line,
            headers,
            body: Vec::new(),
        });
    }
    let is_chunked = headers.iter().any(|(n, v)| {
        n.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked")
    });
    let body = if is_chunked {
        read_chunked_body(stream)?
    } else if let Some((_, len_str)) = headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
    {
        let len: usize = len_str
            .parse()
            .map_err(|e| std::io::Error::new(ErrorKind::InvalidData, e))?;
        let mut body = vec![0u8; len];
        stream.read_exact(&mut body)?;
        body
    } else {
        Vec::new()
    };
    Ok(RawMessage {
        start_line,
        headers,
        body,
    })
}

fn accept_bounded(listener: &TcpListener) -> std::io::Result<TcpStream> {
    listener.set_nonblocking(true)?;
    let deadline = Instant::now() + IO_TIMEOUT;
    loop {
        match listener.accept() {
            Ok((stream, _)) => {
                stream.set_nonblocking(false)?;
                stream.set_read_timeout(Some(IO_TIMEOUT))?;
                stream.set_write_timeout(Some(IO_TIMEOUT))?;
                return Ok(stream);
            }
            Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10));
            }
            Err(e) => return Err(e),
        }
    }
}

fn connect_bounded(addr: SocketAddr) -> std::io::Result<TcpStream> {
    let stream = TcpStream::connect_timeout(&addr, IO_TIMEOUT)?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    Ok(stream)
}

fn assert_rebinds(addr: SocketAddr) -> Duration {
    let start = Instant::now();
    loop {
        match TcpListener::bind(addr) {
            Ok(l) => {
                drop(l);
                return start.elapsed();
            }
            Err(_) if start.elapsed() < REBIND_TIMEOUT => {
                thread::sleep(Duration::from_millis(25));
            }
            Err(e) => panic!("{addr} not rebindable within {REBIND_TIMEOUT:?}: {e}"),
        }
    }
}

fn read_all_body_bytes(core: &WorkbenchCore, body_id: workbench_core::BodyId) -> Vec<u8> {
    let meta = core.read_body_meta(body_id).unwrap();
    let mut out = Vec::with_capacity(meta.committed_len as usize);
    let mut offset = 0u64;
    while offset < meta.committed_len {
        let range = core
            .read_body_range(body_id, offset, DEFAULT_BODY_CHUNK_SIZE)
            .unwrap();
        assert!(!range.bytes.is_empty());
        offset += range.bytes.len() as u64;
        out.extend_from_slice(&range.bytes);
    }
    out
}

#[test]
fn m2_1_binary_post_origin_form_stop_rebind_and_reopen() {
    let dir = TempDir::new("binary-post");
    let path = dir.0.join("capture.wbproj");

    let mut core = WorkbenchCore::new();
    core.create_project(&path).unwrap();

    // Start explicit loopback HTTP/1.1 listener on an ephemeral port.
    let session = core.start_capture(CaptureConfig::loopback(0)).unwrap();
    let listener_addr = session.bind_addr;
    assert_eq!(session.session_id, 1);
    assert!(listener_addr.ip().is_loopback());
    assert_eq!(
        core.listener_state(),
        &ListenerState::Listening {
            session_id: 1,
            bind_addr: listener_addr,
        }
    );

    // Owned one-shot local origin on 127.0.0.1:0.
    let origin_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin_addr = origin_listener.local_addr().unwrap();
    let origin_thread = thread::spawn(move || -> RawMessage {
        let mut stream = accept_bounded(&origin_listener).expect("origin accept");
        let req = read_message(&mut stream, false).expect("origin read");
        let body = fixture_response_body();
        let head = format!(
            "HTTP/1.1 {FIXTURE_STATUS} {FIXTURE_REASON}\r\n\
             Content-Type: {FIXTURE_RESP_CT}\r\n\
             {}: {}\r\n\
             Content-Length: {}\r\n\
             Connection: close\r\n\r\n",
            FIXTURE_RESP_HEADER.0,
            FIXTURE_RESP_HEADER.1,
            body.len()
        );
        stream.write_all(head.as_bytes()).unwrap();
        stream.write_all(&body).unwrap();
        stream.flush().unwrap();
        req
    });

    // Explicit raw-TCP HTTP/1.1 proxy client (no system/env proxy).
    let mut client = connect_bounded(listener_addr).expect("connect to listener");
    let req_head = format!(
        "{FIXTURE_METHOD} http://{origin_addr}{FIXTURE_PATH} HTTP/1.1\r\n\
         Host: {origin_addr}\r\n\
         {}: {}\r\n\
         Content-Type: {FIXTURE_REQ_CT}\r\n\
         Content-Length: {}\r\n\
         Connection: close\r\n\r\n",
        FIXTURE_REQ_HEADER.0,
        FIXTURE_REQ_HEADER.1,
        FIXTURE_REQ_BODY.len()
    );
    client.write_all(req_head.as_bytes()).unwrap();
    client.write_all(FIXTURE_REQ_BODY).unwrap();
    client.flush().unwrap();

    let client_resp = read_message(&mut client, false).expect("client read");
    let origin_req = origin_thread.join().expect("origin thread");

    // Assert strict origin-form forwarding, end-to-end headers, and exact bytes at origin.
    assert_eq!(
        origin_req.start_line,
        format!("{FIXTURE_METHOD} {FIXTURE_PATH} HTTP/1.1"),
        "forwarding proxy must rewrite absolute-form target to origin-form for direct origin"
    );
    assert_eq!(
        origin_req.header("Host"),
        Some(origin_addr.to_string().as_str())
    );
    assert_eq!(
        origin_req.header(FIXTURE_REQ_HEADER.0),
        Some(FIXTURE_REQ_HEADER.1)
    );
    assert_eq!(origin_req.header("Content-Type"), Some(FIXTURE_REQ_CT));
    assert_eq!(
        origin_req.header("Content-Length"),
        Some(FIXTURE_REQ_BODY.len().to_string().as_str())
    );
    assert_eq!(origin_req.body, FIXTURE_REQ_BODY);

    // Assert exact response at client.
    assert_eq!(
        client_resp.start_line,
        format!("HTTP/1.1 {FIXTURE_STATUS} {FIXTURE_REASON}")
    );
    assert_eq!(client_resp.header("Content-Type"), Some(FIXTURE_RESP_CT));
    assert_eq!(
        client_resp.header(FIXTURE_RESP_HEADER.0),
        Some(FIXTURE_RESP_HEADER.1)
    );
    assert_eq!(client_resp.header("Content-Length"), Some("256"));
    assert_eq!(client_resp.body, fixture_response_body());

    // Stop while the project is STILL OPEN, then immediately verify exact address rebind.
    let stop_report = core.stop_capture().unwrap().expect("listener was running");
    assert_eq!(stop_report.session_id, 1);
    assert_eq!(stop_report.bind_addr, listener_addr);
    assert!(stop_report.drained_cleanly);
    assert_eq!(stop_report.write_error, None);
    assert_eq!(core.listener_state(), &ListenerState::Stopped);
    assert!(
        core.project_info().is_some(),
        "project must still be open when verifying Stop port release"
    );
    let rebind_took = assert_rebinds(listener_addr);
    assert!(rebind_took < REBIND_TIMEOUT);

    // Capture the exchange ID before close, then close and reopen in a fresh core.
    let before_close = core
        .list_exchanges(ListOrder::Descending, Some(10), None)
        .unwrap();
    assert_eq!(before_close.len(), 1);
    let captured_id = before_close[0].id;
    let project_id = core.project_info().unwrap().id.clone();

    core.close_project().unwrap();
    drop(core);

    let mut reopened = WorkbenchCore::new();
    let reopened_info = reopened.open_project(&path).unwrap();
    assert_eq!(reopened_info.id, project_id);
    assert!(!reopened.last_recovery_report().unwrap().recovered_any());

    let rows = reopened
        .list_exchanges(ListOrder::Descending, Some(10), None)
        .unwrap();
    assert_eq!(rows.len(), 1);
    let summary = &rows[0];
    assert_eq!(summary.id, captured_id);
    assert_eq!(summary.seq, 1);
    assert_eq!(summary.method, FIXTURE_METHOD);
    assert_eq!(summary.authority, origin_addr.to_string());
    assert_eq!(summary.path, FIXTURE_PATH);
    assert_eq!(summary.status_code, Some(FIXTURE_STATUS));
    assert_eq!(summary.state, ExchangeState::Complete);
    assert!(summary.has_response);
    assert!(summary.started_at_ms > 0);
    assert!(
        summary
            .ended_at_ms
            .is_some_and(|end| end >= summary.started_at_ms)
    );
    assert!(summary.duration_ms.is_some_and(|d| d < 10_000));

    let conn = reopened
        .read_connection(summary.connection_id.unwrap())
        .unwrap();
    assert_eq!(conn.listener, listener_addr.to_string());
    assert_eq!(conn.negotiated_protocol, "http/1.1");
    assert_eq!(conn.state, ConnectionState::Closed);

    let detail = reopened.read_exchange(captured_id).unwrap();
    assert_eq!(detail.request.protocol_version, "HTTP/1.1");
    assert_eq!(detail.request.fidelity, HeaderFidelity::ParsedFields);
    assert_eq!(detail.request.state, MessageState::Complete);
    assert!(detail.request.headers.iter().any(|h| {
        h.name.eq_ignore_ascii_case(FIXTURE_REQ_HEADER.0)
            && h.value == FIXTURE_REQ_HEADER.1.as_bytes()
    }));
    let req_body = detail.request.body.as_ref().expect("request body recorded");
    assert_eq!(
        req_body.capture_layer,
        BodyCaptureLayer::PostTransferPreContentDecode
    );
    assert_eq!(req_body.completeness, BodyCompleteness::Complete);
    assert_eq!(req_body.committed_len, FIXTURE_REQ_BODY.len() as u64);
    assert_eq!(
        read_all_body_bytes(&reopened, req_body.id),
        FIXTURE_REQ_BODY
    );

    let resp = detail.response.as_ref().expect("response recorded");
    assert_eq!(resp.status_code, Some(FIXTURE_STATUS));
    assert_eq!(resp.reason_phrase.as_deref(), Some(FIXTURE_REASON));
    assert_eq!(resp.fidelity, HeaderFidelity::ParsedFields);
    assert_eq!(resp.state, MessageState::Complete);
    assert!(resp.headers.iter().any(|h| {
        h.name.eq_ignore_ascii_case(FIXTURE_RESP_HEADER.0)
            && h.value == FIXTURE_RESP_HEADER.1.as_bytes()
    }));
    let resp_body = resp.body.as_ref().expect("response body recorded");
    assert_eq!(
        resp_body.capture_layer,
        BodyCaptureLayer::PostTransferPreContentDecode
    );
    assert_eq!(resp_body.completeness, BodyCompleteness::Complete);
    assert_eq!(resp_body.committed_len, 256);
    assert_eq!(
        read_all_body_bytes(&reopened, resp_body.id),
        fixture_response_body()
    );
}

#[test]
fn http1_compatibility_keepalive_duplicates_redirect_empty_chunked_compressed_and_large_body() {
    let dir = TempDir::new("compat");
    let path = dir.0.join("compat.wbproj");
    let mut core = WorkbenchCore::new();
    core.create_project(&path).unwrap();
    let listener_addr = core
        .start_capture(CaptureConfig::loopback(0))
        .unwrap()
        .bind_addr;

    // Multi-route owned local origin serving 7 sequential requests.
    let origin_listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin_addr = origin_listener.local_addr().unwrap();
    let large_payload: Vec<u8> = (0..(DEFAULT_BODY_CHUNK_SIZE * 3 + 137))
        .map(|i| ((i * 31 + 7) & 0xff) as u8)
        .collect();
    let large_for_origin = large_payload.clone();
    // Deterministic pre-compressed bytes (gzip magic + payload) that MUST NOT be decoded.
    let fake_gzip_bytes: Vec<u8> = vec![0x1f, 0x8b, 0x08, 0x00, 0xde, 0xad, 0xbe, 0xef, 0x00, 0xff];
    let gzip_for_origin = fake_gzip_bytes.clone();

    let origin_thread = thread::spawn(move || {
        for _ in 0..7 {
            let mut stream = accept_bounded(&origin_listener).expect("origin accept");
            let req = read_message(&mut stream, false).expect("origin read");
            let path = req.start_line.split_whitespace().nth(1).unwrap_or("/");
            match path {
                "/ka-1" => {
                    assert_eq!(req.header_values("X-Dup-Req"), vec!["one", "two"]);
                    let resp = "HTTP/1.1 200 OK\r\n\
                                Set-Cookie: a=1\r\n\
                                Set-Cookie: b=2\r\n\
                                Content-Length: 5\r\n\
                                Connection: close\r\n\r\n\
                                first";
                    stream.write_all(resp.as_bytes()).unwrap();
                }
                "/ka-2" => {
                    let resp = "HTTP/1.1 200 OK\r\n\
                                Content-Length: 6\r\n\
                                Connection: close\r\n\r\n\
                                second";
                    stream.write_all(resp.as_bytes()).unwrap();
                }
                "/redirect" => {
                    let resp = "HTTP/1.1 302 Found\r\n\
                                Location: /target\r\n\
                                Content-Length: 0\r\n\
                                Connection: close\r\n\r\n";
                    stream.write_all(resp.as_bytes()).unwrap();
                }
                "/no-content" => {
                    let resp = "HTTP/1.1 204 No Content\r\n\
                                Connection: close\r\n\r\n";
                    stream.write_all(resp.as_bytes()).unwrap();
                }
                "/chunked" => {
                    let resp = "HTTP/1.1 200 OK\r\n\
                                Transfer-Encoding: chunked\r\n\
                                Connection: close\r\n\r\n\
                                5\r\nhello\r\n\
                                1\r\n \r\n\
                                7\r\nchunked\r\n\
                                0\r\n\r\n";
                    stream.write_all(resp.as_bytes()).unwrap();
                }
                "/gzip" => {
                    let head = format!(
                        "HTTP/1.1 200 OK\r\n\
                         Content-Encoding: gzip\r\n\
                         Content-Length: {}\r\n\
                         Connection: close\r\n\r\n",
                        gzip_for_origin.len()
                    );
                    stream.write_all(head.as_bytes()).unwrap();
                    stream.write_all(&gzip_for_origin).unwrap();
                }
                "/large" => {
                    let head = format!(
                        "HTTP/1.1 200 OK\r\n\
                         Content-Type: application/octet-stream\r\n\
                         Content-Length: {}\r\n\
                         Connection: close\r\n\r\n",
                        large_for_origin.len()
                    );
                    stream.write_all(head.as_bytes()).unwrap();
                    stream.write_all(&large_for_origin).unwrap();
                }
                other => panic!("unexpected origin path: {other}"),
            }
            stream.flush().unwrap();
        }
    });

    // 1 & 2: Keep-alive connection carrying two exchanges + duplicate headers.
    {
        let mut ka = connect_bounded(listener_addr).unwrap();
        let req1 = format!(
            "GET http://{origin_addr}/ka-1 HTTP/1.1\r\n\
             Host: {origin_addr}\r\n\
             X-Dup-Req: one\r\n\
             X-Dup-Req: two\r\n\
             Proxy-Connection: keep-alive\r\n\
             Connection: keep-alive\r\n\r\n"
        );
        ka.write_all(req1.as_bytes()).unwrap();
        ka.flush().unwrap();
        let resp1 = read_message(&mut ka, false).unwrap();
        assert_eq!(resp1.start_line, "HTTP/1.1 200 OK");
        assert_eq!(resp1.header_values("Set-Cookie"), vec!["a=1", "b=2"]);
        assert_eq!(resp1.body, b"first");

        let req2 = format!(
            "GET http://{origin_addr}/ka-2 HTTP/1.1\r\n\
             Host: {origin_addr}\r\n\
             Connection: close\r\n\r\n"
        );
        ka.write_all(req2.as_bytes()).unwrap();
        ka.flush().unwrap();
        let resp2 = read_message(&mut ka, false).unwrap();
        assert_eq!(resp2.start_line, "HTTP/1.1 200 OK");
        assert_eq!(resp2.body, b"second");
    }

    // 3: Redirect (302) returned verbatim, not followed; empty 0-byte body.
    {
        let mut c = connect_bounded(listener_addr).unwrap();
        write!(
            c,
            "GET http://{origin_addr}/redirect HTTP/1.1\r\nHost: {origin_addr}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let r = read_message(&mut c, false).unwrap();
        assert_eq!(r.start_line, "HTTP/1.1 302 Found");
        assert_eq!(r.header("Location"), Some("/target"));
        assert!(r.body.is_empty());
    }

    // 4: 204 No Content (no response body).
    {
        let mut c = connect_bounded(listener_addr).unwrap();
        write!(
            c,
            "GET http://{origin_addr}/no-content HTTP/1.1\r\nHost: {origin_addr}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let r = read_message(&mut c, true).unwrap();
        assert_eq!(r.start_line, "HTTP/1.1 204 No Content");
    }

    // 5: Chunked response.
    {
        let mut c = connect_bounded(listener_addr).unwrap();
        write!(
            c,
            "GET http://{origin_addr}/chunked HTTP/1.1\r\nHost: {origin_addr}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let r = read_message(&mut c, false).unwrap();
        assert_eq!(r.start_line, "HTTP/1.1 200 OK");
        assert_eq!(r.body, b"hello chunked");
    }

    // 6: Compressed (gzip) response preserved pre-content-decode.
    {
        let mut c = connect_bounded(listener_addr).unwrap();
        write!(
            c,
            "GET http://{origin_addr}/gzip HTTP/1.1\r\nHost: {origin_addr}\r\nAccept-Encoding: gzip\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let r = read_message(&mut c, false).unwrap();
        assert_eq!(r.header("Content-Encoding"), Some("gzip"));
        assert_eq!(r.body, fake_gzip_bytes);
    }

    // 7: Large streaming response (> 3x DEFAULT_BODY_CHUNK_SIZE).
    {
        let mut c = connect_bounded(listener_addr).unwrap();
        write!(
            c,
            "GET http://{origin_addr}/large HTTP/1.1\r\nHost: {origin_addr}\r\nConnection: close\r\n\r\n"
        )
        .unwrap();
        let r = read_message(&mut c, false).unwrap();
        assert_eq!(r.body, large_payload);
    }

    origin_thread.join().unwrap();
    core.stop_capture().unwrap();

    // Verify every stored record in insertion order.
    let rows = core
        .list_exchanges(ListOrder::Ascending, Some(20), None)
        .unwrap();
    assert_eq!(rows.len(), 7);

    // Keep-alive pair shares one connection_id.
    assert_eq!(rows[0].path, "/ka-1");
    assert_eq!(rows[1].path, "/ka-2");
    assert!(rows[0].connection_id.is_some());
    assert_eq!(rows[0].connection_id, rows[1].connection_id);
    assert_ne!(rows[0].connection_id, rows[2].connection_id);

    // Duplicate headers preserved in storage.
    let ka1 = core.read_exchange(rows[0].id).unwrap();
    let req_dups: Vec<&[u8]> = ka1
        .request
        .headers
        .iter()
        .filter(|h| h.name.eq_ignore_ascii_case("x-dup-req"))
        .map(|h| h.value.as_slice())
        .collect();
    assert_eq!(req_dups, vec![b"one".as_slice(), b"two".as_slice()]);
    let resp_dups: Vec<&[u8]> = ka1
        .response
        .as_ref()
        .unwrap()
        .headers
        .iter()
        .filter(|h| h.name.eq_ignore_ascii_case("set-cookie"))
        .map(|h| h.value.as_slice())
        .collect();
    assert_eq!(resp_dups, vec![b"a=1".as_slice(), b"b=2".as_slice()]);

    // Redirect stored with 302 and empty 0-byte body.
    assert_eq!(rows[2].status_code, Some(302));
    let redir = core.read_exchange(rows[2].id).unwrap();
    assert_eq!(
        redir
            .response
            .as_ref()
            .unwrap()
            .body
            .as_ref()
            .unwrap()
            .committed_len,
        0
    );

    // 204 No Content has no response body.
    assert_eq!(rows[3].status_code, Some(204));
    let no_content = core.read_exchange(rows[3].id).unwrap();
    assert!(no_content.response.as_ref().unwrap().body.is_none());

    // Chunked response stored unchunked at PostTransferPreContentDecode layer.
    let chunked = core.read_exchange(rows[4].id).unwrap();
    let chunked_body = chunked.response.as_ref().unwrap().body.as_ref().unwrap();
    assert_eq!(
        chunked_body.capture_layer,
        BodyCaptureLayer::PostTransferPreContentDecode
    );
    assert_eq!(chunked_body.expected_len, None);
    assert_eq!(chunked_body.completeness, BodyCompleteness::Complete);
    assert_eq!(
        read_all_body_bytes(&core, chunked_body.id),
        b"hello chunked"
    );

    // Compressed response stored raw (pre-content-decode).
    let gzip = core.read_exchange(rows[5].id).unwrap();
    let gzip_body = gzip.response.as_ref().unwrap().body.as_ref().unwrap();
    assert_eq!(
        gzip_body.capture_layer,
        BodyCaptureLayer::PostTransferPreContentDecode
    );
    assert_eq!(read_all_body_bytes(&core, gzip_body.id), fake_gzip_bytes);

    // Large body stored in bounded <= DEFAULT_BODY_CHUNK_SIZE chunks.
    let large = core.read_exchange(rows[6].id).unwrap();
    let large_body = large.response.as_ref().unwrap().body.as_ref().unwrap();
    assert_eq!(large_body.committed_len, large_payload.len() as u64);
    let chunks = core.list_body_chunks(large_body.id).unwrap();
    assert!(
        chunks.len() >= 4,
        "expected bounded multi-chunk storage, got {}",
        chunks.len()
    );
    assert!(chunks.iter().all(|c| c.len <= DEFAULT_BODY_CHUNK_SIZE));
    assert_eq!(read_all_body_bytes(&core, large_body.id), large_payload);
}

#[test]
fn upstream_connect_failure_leaves_diagnosable_request_and_https_absolute_form_returns_501() {
    let dir = TempDir::new("errors");
    let path = dir.0.join("errors.wbproj");
    let mut core = WorkbenchCore::new();
    core.create_project(&path).unwrap();
    let listener_addr = core
        .start_capture(CaptureConfig::loopback(0))
        .unwrap()
        .bind_addr;

    // Allocate an unbound loopback port by binding and immediately dropping.
    let closed_port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };

    // 1: Upstream connection refused -> 502 to client + Failed exchange with no response.
    let mut c = connect_bounded(listener_addr).unwrap();
    write!(
        c,
        "GET http://{closed_port}/unreachable HTTP/1.1\r\nHost: {closed_port}\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let resp = read_message(&mut c, false).unwrap();
    assert!(
        resp.start_line.starts_with("HTTP/1.1 502 "),
        "expected 502, got {}",
        resp.start_line
    );

    // 2: An absolute-form https:// target (not a CONNECT tunnel) is refused
    // as 501 Not Implemented without a record.
    let mut c2 = connect_bounded(listener_addr).unwrap();
    write!(
        c2,
        "GET https://127.0.0.1:443/ HTTP/1.1\r\nHost: 127.0.0.1:443\r\nConnection: close\r\n\r\n"
    )
    .unwrap();
    let resp2 = read_message(&mut c2, false).unwrap();
    assert!(
        resp2.start_line.starts_with("HTTP/1.1 501 "),
        "expected 501 for an https:// absolute-form target, got {}",
        resp2.start_line
    );

    core.stop_capture().unwrap();

    let rows = core
        .list_exchanges(ListOrder::Descending, Some(10), None)
        .unwrap();
    assert_eq!(rows.len(), 1);
    let failed = &rows[0];
    assert_eq!(failed.method, "GET");
    assert_eq!(failed.authority, closed_port.to_string());
    assert_eq!(failed.path, "/unreachable");
    assert_eq!(failed.status_code, None);
    assert!(!failed.has_response);
    assert_eq!(failed.state, ExchangeState::Failed);
    assert_eq!(
        failed.error_category,
        Some(ErrorCategory::UpstreamConnectFailed)
    );
    assert!(failed.terminal_reason.is_some());
    assert!(failed.duration_ms.is_some());

    let detail = core.read_exchange(failed.id).unwrap();
    assert_eq!(detail.request.state, MessageState::Complete);
    assert!(detail.response.is_none());
}

#[test]
fn bind_errors_loopback_validation_and_project_close_releases_port() {
    let dir = TempDir::new("lifecycle");
    let path = dir.0.join("lifecycle.wbproj");
    let mut core = WorkbenchCore::new();

    // Starting without an open project fails cleanly.
    let err = core.start_capture(CaptureConfig::loopback(0)).unwrap_err();
    assert!(matches!(err, CaptureError::NoOpenProject));
    assert!(core.listener_error().is_some());

    core.create_project(&path).unwrap();
    assert_eq!(core.listener_error(), None);

    // Non-loopback and malformed addresses are rejected with actionable errors.
    let non_loopback = CaptureConfig::parse_loopback("0.0.0.0:8080").unwrap_err();
    assert!(matches!(
        non_loopback,
        CaptureError::NonLoopbackAddress { .. }
    ));
    assert!(non_loopback.to_string().contains("loopback"));
    let invalid = CaptureConfig::parse_loopback("not-an-address").unwrap_err();
    assert!(matches!(invalid, CaptureError::InvalidAddress { .. }));

    // Occupied port produces an actionable BindFailed error and keeps project usable.
    let occupied = TcpListener::bind("127.0.0.1:0").unwrap();
    let occupied_addr = occupied.local_addr().unwrap();
    let bind_err = core
        .start_capture(CaptureConfig::from_loopback_addr(occupied_addr).unwrap())
        .unwrap_err();
    assert!(matches!(
        bind_err,
        CaptureError::BindFailed {
            kind: ErrorKind::AddrInUse,
            ..
        }
    ));
    assert_eq!(core.listener_state(), &ListenerState::Stopped);
    assert!(
        core.listener_error()
            .is_some_and(|m| m.contains("already in use")),
        "{:?}",
        core.listener_error()
    );
    drop(occupied);

    // Fresh session gets a monotonically increasing session ID and clears the old error.
    let s1 = core
        .start_capture(CaptureConfig::from_loopback_addr(occupied_addr).unwrap())
        .unwrap();
    assert_eq!(core.listener_error(), None);
    let stop = core.stop_capture().unwrap().unwrap();
    assert_eq!(stop.session_id, s1.session_id);
    assert_rebinds(occupied_addr);

    // Start a second session, leave it running, and close the project directly:
    // closing must stop the listener, release the exact port, and keep the project clean.
    let s2 = core.start_capture(CaptureConfig::loopback(0)).unwrap();
    assert!(s2.session_id > s1.session_id);
    let active_addr = s2.bind_addr;

    core.close_project().unwrap();
    assert_eq!(core.listener_state(), &ListenerState::Stopped);
    assert_rebinds(active_addr);

    let mut reopened = WorkbenchCore::new();
    reopened.open_project(&path).unwrap();
    assert!(!reopened.last_recovery_report().unwrap().recovered_any());
}
