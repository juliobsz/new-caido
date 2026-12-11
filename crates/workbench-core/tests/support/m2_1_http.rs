//! M2.1 local-only HTTP/1.1 acceptance fixture (std only, no new dependency).
//!
//! - [`Origin`]: one-shot synthetic origin on `127.0.0.1:0` that checks the
//!   forwarded request byte-for-byte and answers with a known binary response.
//! - [`send_via`]: plain HTTP/1.1 client that opens a raw TCP connection to the
//!   *given* listener address and sends an absolute-form proxy request. It never
//!   reads system proxy settings or environment proxy variables.
//! - [`assert_rebinds`]: bounded check that an exact listener address can be
//!   bound again promptly after Stop.
//!
//! Include from another test with
//! `#[path = "support/m2_1_http.rs"] mod m2_1_http;`.
#![allow(dead_code)]

use std::io::{ErrorKind, Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::mpsc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

pub const METHOD: &str = "POST";
pub const PATH: &str = "/m2.1/echo?case=binary";
pub const REQUEST_HEADER: (&str, &str) = ("X-Fixture-Request", "m2.1-client");
pub const REQUEST_CONTENT_TYPE: &str = "application/octet-stream";
/// Binary request body: NUL, CR LF, a fake header line, 0x80/0xFF (invalid UTF-8).
pub const REQUEST_BODY: &[u8] = b"m2.1\x00\r\nX-Not-A-Header: 1\r\n\x80\xfe\xff\x7f-end";

pub const STATUS: u16 = 201;
pub const REASON: &str = "Created";
pub const RESPONSE_HEADER: (&str, &str) = ("X-Fixture-Origin", "m2.1-origin");
pub const RESPONSE_CONTENT_TYPE: &str = "application/octet-stream";

/// Response body: every byte value 0x00..=0xFF once, in order (256 bytes).
pub fn response_body() -> Vec<u8> {
    (0..=255u8).collect()
}

/// Bounds for every blocking step, so a missing product listener fails fast.
pub const IO_TIMEOUT: Duration = Duration::from_secs(5);
pub const REBIND_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_HEAD: usize = 16 * 1024;

/// A parsed HTTP/1.1 message head plus its Content-Length body.
#[derive(Debug)]
pub struct Message {
    pub start_line: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl Message {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Reads one Content-Length-framed message (head capped at 16 KiB).
pub fn read_message(stream: &mut TcpStream) -> std::io::Result<Message> {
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
    let len = headers
        .iter()
        .find(|(n, _)| n.eq_ignore_ascii_case("content-length"))
        .map(|(_, v)| v.parse::<usize>())
        .transpose()
        .map_err(|e| std::io::Error::new(ErrorKind::InvalidData, e))?
        .ok_or_else(|| std::io::Error::new(ErrorKind::InvalidData, "no content-length"))?;
    let mut body = vec![0u8; len];
    stream.read_exact(&mut body)?;
    Ok(Message {
        start_line,
        headers,
        body,
    })
}

/// What the origin saw, for asserting at the origin end.
#[derive(Debug)]
pub struct OriginObservation {
    pub request: Message,
}

/// One-shot synthetic origin on an ephemeral loopback port.
pub struct Origin {
    pub addr: SocketAddr,
    handle: JoinHandle<Result<OriginObservation, String>>,
}

impl Origin {
    pub fn start() -> Origin {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind origin");
        let addr = listener.local_addr().unwrap();
        let handle = thread::spawn(move || serve_one(listener, addr));
        Origin { addr, handle }
    }

    /// Absolute-form URL the client asks the listener for.
    pub fn url(&self) -> String {
        format!("http://{}{}", self.addr, PATH)
    }

    /// Waits for the single exchange and checks the request at the origin end.
    pub fn finish(self) -> OriginObservation {
        let obs = self
            .handle
            .join()
            .expect("origin thread")
            .unwrap_or_else(|e| panic!("origin: {e}"));
        assert_request(&obs.request, self.addr);
        obs
    }
}

fn serve_one(listener: TcpListener, addr: SocketAddr) -> Result<OriginObservation, String> {
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    let deadline = Instant::now() + IO_TIMEOUT;
    let mut stream = loop {
        match listener.accept() {
            Ok((s, _)) => break s,
            Err(e) if e.kind() == ErrorKind::WouldBlock && Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(10))
            }
            Err(e) => return Err(format!("accept on {addr}: {e}")),
        }
    };
    stream.set_nonblocking(false).map_err(|e| e.to_string())?;
    stream
        .set_read_timeout(Some(IO_TIMEOUT))
        .map_err(|e| e.to_string())?;
    stream
        .set_write_timeout(Some(IO_TIMEOUT))
        .map_err(|e| e.to_string())?;
    let request = read_message(&mut stream).map_err(|e| format!("read request: {e}"))?;
    let body = response_body();
    let head = format!(
        "HTTP/1.1 {STATUS} {REASON}\r\nContent-Type: {RESPONSE_CONTENT_TYPE}\r\n{}: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        RESPONSE_HEADER.0,
        RESPONSE_HEADER.1,
        body.len()
    );
    stream
        .write_all(head.as_bytes())
        .map_err(|e| e.to_string())?;
    stream.write_all(&body).map_err(|e| e.to_string())?;
    stream.flush().map_err(|e| e.to_string())?;
    Ok(OriginObservation { request })
}

/// Origin-end check. Accepts origin-form (what a forwarding proxy normally
/// sends) or absolute-form (a verbatim relay); everything else must match.
pub fn assert_request(req: &Message, origin: SocketAddr) {
    let absolute = format!("http://{origin}{PATH}");
    let origin_form = format!("{METHOD} {PATH} HTTP/1.1");
    let absolute_form = format!("{METHOD} {absolute} HTTP/1.1");
    assert!(
        req.start_line == origin_form || req.start_line == absolute_form,
        "origin request line: {:?}",
        req.start_line
    );
    assert_eq!(
        req.header("Host"),
        Some(origin.to_string().as_str()),
        "origin Host"
    );
    assert_eq!(req.header(REQUEST_HEADER.0), Some(REQUEST_HEADER.1));
    assert_eq!(req.header("Content-Type"), Some(REQUEST_CONTENT_TYPE));
    assert_eq!(
        req.header("Content-Length"),
        Some(REQUEST_BODY.len().to_string().as_str())
    );
    assert_eq!(req.body, REQUEST_BODY, "origin request body bytes");
}

/// Client-end check of the response the listener returned.
pub fn assert_response(resp: &Message) {
    assert_eq!(
        resp.start_line,
        format!("HTTP/1.1 {STATUS} {REASON}"),
        "client status line"
    );
    assert_eq!(resp.header("Content-Type"), Some(RESPONSE_CONTENT_TYPE));
    assert_eq!(resp.header(RESPONSE_HEADER.0), Some(RESPONSE_HEADER.1));
    assert_eq!(resp.header("Content-Length"), Some("256"));
    assert_eq!(resp.body, response_body(), "client response body bytes");
}

/// Sends the known request to `listener` as an explicit HTTP proxy
/// (absolute-form target) and returns the parsed response. Raw TCP to the
/// given address: no system or environment proxy is consulted.
pub fn send_via(listener: SocketAddr, origin: SocketAddr) -> std::io::Result<Message> {
    let mut stream = TcpStream::connect_timeout(&listener, IO_TIMEOUT)?;
    stream.set_read_timeout(Some(IO_TIMEOUT))?;
    stream.set_write_timeout(Some(IO_TIMEOUT))?;
    let head = format!(
        "{METHOD} http://{origin}{PATH} HTTP/1.1\r\nHost: {origin}\r\n{}: {}\r\nContent-Type: {REQUEST_CONTENT_TYPE}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        REQUEST_HEADER.0,
        REQUEST_HEADER.1,
        REQUEST_BODY.len()
    );
    stream.write_all(head.as_bytes())?;
    stream.write_all(REQUEST_BODY)?;
    stream.flush()?;
    read_message(&mut stream)
}

/// Runs one full exchange through `listener` and checks both ends.
/// Returns the origin address so the caller can check the stored record.
pub fn run_exchange(listener: SocketAddr) -> SocketAddr {
    let origin = Origin::start();
    let origin_addr = origin.addr;
    let resp =
        send_via(listener, origin_addr).unwrap_or_else(|e| panic!("client via {listener}: {e}"));
    assert_response(&resp);
    origin.finish();
    origin_addr
}

/// After Stop, binds the exact address again within [`REBIND_TIMEOUT`]
/// (retrying every 25 ms), then releases it immediately.
pub fn assert_rebinds(addr: SocketAddr) -> Duration {
    let start = Instant::now();
    loop {
        match TcpListener::bind(addr) {
            Ok(l) => {
                drop(l);
                return start.elapsed();
            }
            Err(e) if start.elapsed() < REBIND_TIMEOUT => {
                let _ = e;
                thread::sleep(Duration::from_millis(25));
            }
            Err(e) => panic!("{addr} not rebindable within {REBIND_TIMEOUT:?}: {e}"),
        }
    }
}

/// Fixture-only stand-in for the product listener: a verbatim TCP relay from
/// each accepted client to a fixed origin address. NOT product
/// code; it exists only so the fixture exercises its own listener path.
pub struct StandInRelay {
    pub addr: SocketAddr,
    stop: mpsc::Sender<()>,
    handle: JoinHandle<()>,
}

impl StandInRelay {
    pub fn start(origin: SocketAddr) -> StandInRelay {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind stand-in");
        let addr = listener.local_addr().unwrap();
        listener.set_nonblocking(true).unwrap();
        let (stop, stopped) = mpsc::channel::<()>();
        let handle = thread::spawn(move || {
            loop {
                if stopped.try_recv().is_ok() {
                    return; // drops the listener: "Stop releases the port"
                }
                match listener.accept() {
                    Ok((client, _)) => relay(client, origin),
                    Err(e) if e.kind() == ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5))
                    }
                    Err(e) => panic!("stand-in accept: {e}"),
                }
            }
        });
        StandInRelay { addr, stop, handle }
    }

    pub fn stop(self) {
        let _ = self.stop.send(());
        self.handle.join().expect("stand-in thread");
    }
}

fn relay(client: TcpStream, origin: SocketAddr) {
    client.set_nonblocking(false).unwrap();
    let upstream = TcpStream::connect_timeout(&origin, IO_TIMEOUT).expect("stand-in upstream");
    let (mut c_read, mut u_write) = (client.try_clone().unwrap(), upstream.try_clone().unwrap());
    let up = thread::spawn(move || {
        let _ = std::io::copy(&mut c_read, &mut u_write);
    });
    let (mut u_read, mut c_write) = (upstream, client);
    let _ = std::io::copy(&mut u_read, &mut c_write);
    let _ = c_write.shutdown(std::net::Shutdown::Both);
    let _ = up.join();
}
