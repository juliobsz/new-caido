//! Replay sessions: edit a request, send it through the engine, keep a send
//! history per session.
//!
//! Persistence (tool store of the open project):
//!
//! - `replay.sessions/<id>`: one [`ReplaySession`] (name, collection,
//!   target, request text, send settings, provenance);
//! - `replay.sends/<id>:<seq>`: one [`SendEntry`] per send, written once;
//! - `replay.workspace/layout`: collections, session order, open tabs and
//!   the active tab;
//! - `replay.cookies/jar`: the cookie jar sessions share when they enable
//!   "Use cookie jar".
//!
//! Edits apply to the state at once and are written after a short
//! debounce; [`AppState::flush_replay`] writes pending edits before a project
//! switch.
//!
//! A send substitutes `{{variables}}` from the active environment, prepares
//! the bytes ([`prepare_request`]), adds jar cookies, and sends with
//! [`RequestSource::Replay`] through the engine, which records the exchange.
//! Redirects are followed here, one recorded exchange per hop.

use std::collections::HashSet;
use std::time::{Duration, Instant};

use gpui_kit::*;
use serde::{Deserialize, Serialize};
use url::{Position, Url};
use workbench_core::net::{
    OutboundRequest, OutboundResponse, ParsedRequest, ParsedResponse, RequestSource, SendError,
    SendOptions, Target,
};
use workbench_core::tools::cookies::CookieJar;
use workbench_core::tools::curl::{self, CurlError};
use workbench_core::{ExchangeId, SendMeta};

use super::send_to::SentItem;
use super::{AppState, ToastLevel};
use crate::pages::PageId;
use crate::widgets::target_bar::TargetSpec;

pub(crate) const SESSIONS: &str = "replay.sessions";
pub(crate) const SENDS: &str = "replay.sends";
pub(crate) const WORKSPACE: &str = "replay.workspace";
pub(crate) const WORKSPACE_DOC: &str = "layout";
pub(crate) const COOKIES: &str = "replay.cookies";
pub(crate) const COOKIES_DOC: &str = "jar";
const JAR_IDENTITY: &str = "replay";
/// Sends kept per session; older ones are dropped.
pub(crate) const MAX_HISTORY: usize = 100;
/// Response bytes kept per send.
pub(crate) const MAX_KEPT_RESPONSE: usize = 2 * 1024 * 1024;
const MAX_REDIRECTS: usize = 10;
const SAVE_DELAY: Duration = Duration::from_millis(400);
const SEND_TIMEOUT: Duration = Duration::from_secs(30);

// --- persisted model --------------------------------------------------------

/// How a session sends.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SendSettings {
    /// Send the text byte for byte (head line endings become CRLF).
    pub raw: bool,
    /// Follow 3xx responses with a `Location`, up to 10 hops.
    pub follow_redirects: bool,
    /// Set `Content-Length` to the body length (ignored in raw mode).
    pub auto_content_length: bool,
    /// Add jar cookies to requests and store `Set-Cookie` from responses.
    pub cookie_jar: bool,
}

impl Default for SendSettings {
    fn default() -> Self {
        Self {
            raw: false,
            follow_redirects: false,
            auto_content_length: true,
            cookie_jar: false,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaySession {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub collection: Option<String>,
    pub target: TargetSpec,
    /// The request as edited (LF line endings, `{{variables}}` unresolved).
    pub request: String,
    #[serde(default)]
    pub settings: SendSettings,
    /// Exchange the session was created from (Send to Replay).
    #[serde(default)]
    pub origin_exchange_id: Option<i64>,
    #[serde(default)]
    pub created_ms: i64,
    /// Sends, oldest first; stored separately in `replay.sends`.
    #[serde(skip)]
    pub history: Vec<SendEntry>,
}

/// One send of a session.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SendEntry {
    pub seq: u64,
    pub at_ms: i64,
    /// The request text and target as edited when sent.
    pub request: String,
    pub target: TargetSpec,
    /// URL of the last request of the send (after redirects).
    pub url: String,
    pub outcome: SendOutcome,
    #[serde(default)]
    pub redirects: Vec<RedirectHop>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum SendOutcome {
    Response {
        /// Response bytes, up to [`MAX_KEPT_RESPONSE`].
        #[serde(with = "b64")]
        raw: Vec<u8>,
        /// Bytes received.
        total: u64,
        elapsed_ms: u64,
        exchange_id: Option<i64>,
    },
    Failed {
        kind: FailureKind,
        message: String,
        elapsed_ms: u64,
    },
}

impl SendOutcome {
    pub fn exchange_id(&self) -> Option<i64> {
        match self {
            Self::Response { exchange_id, .. } => *exchange_id,
            Self::Failed { .. } => None,
        }
    }

    pub fn elapsed_ms(&self) -> u64 {
        match self {
            Self::Response { elapsed_ms, .. } | Self::Failed { elapsed_ms, .. } => *elapsed_ms,
        }
    }

    /// Status code of a parsed response.
    pub fn status(&self) -> Option<u16> {
        match self {
            Self::Response { raw, .. } => ParsedResponse::parse(raw).ok().map(|r| r.status),
            Self::Failed { .. } => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FailureKind {
    Connect,
    Tls,
    Timeout,
    Io,
    Protocol,
    Cancelled,
}

impl FailureKind {
    pub fn title(self) -> &'static str {
        match self {
            Self::Connect => "Connection failed",
            Self::Tls => "TLS handshake failed",
            Self::Timeout => "Timed out",
            Self::Io => "Connection error",
            Self::Protocol => "Invalid response",
            Self::Cancelled => "Cancelled",
        }
    }
}

fn failure(err: &SendError) -> (FailureKind, String) {
    match err {
        SendError::Connect(e) => (FailureKind::Connect, e.clone()),
        SendError::Tls(e) => (FailureKind::Tls, e.clone()),
        SendError::Timeout => (
            FailureKind::Timeout,
            format!("No complete response within {} s.", SEND_TIMEOUT.as_secs()),
        ),
        SendError::Io(e) => (FailureKind::Io, e.clone()),
        SendError::Protocol(e) => (FailureKind::Protocol, e.clone()),
        SendError::Cancelled => (FailureKind::Cancelled, "The engine stopped.".into()),
    }
}

/// A redirect followed during a send.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RedirectHop {
    pub status: u16,
    pub url: String,
    pub exchange_id: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Collection {
    pub id: String,
    pub name: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Workspace {
    pub collections: Vec<Collection>,
    /// Session IDs in list order.
    pub order: Vec<String>,
    /// Session IDs with an open tab, in tab order.
    pub open: Vec<String>,
    pub active: Option<String>,
    /// Counter for new IDs and default names.
    pub next: u64,
}

mod b64 {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&STANDARD.encode(bytes))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(d)?;
        STANDARD.decode(text).map_err(serde::de::Error::custom)
    }
}

// --- runtime state -----------------------------------------------------------

/// Why the last send did not start, shown above the response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SessionNotice {
    UnknownVariables(Vec<String>),
    Invalid(String),
    Cancelled,
}

pub(crate) struct Sending {
    token: u64,
    pub(crate) started: Instant,
    _task: Task<()>,
}

#[derive(Default)]
pub(crate) struct SessionRuntime {
    pub(crate) sending: Option<Sending>,
    /// History entry shown; `None` shows the latest.
    pub(crate) cursor: Option<usize>,
    pub(crate) notice: Option<SessionNotice>,
    /// Bumped when the state changes the request or target itself (load,
    /// history navigation, inspector edits), so the page pushes them into
    /// its widgets; typing doesn't bump it.
    pub(crate) revision: u64,
}

#[derive(Default)]
pub(crate) struct ReplayState {
    pub(crate) sessions: Vec<ReplaySession>,
    pub(crate) workspace: Workspace,
    pub(crate) runtime: std::collections::HashMap<String, SessionRuntime>,
    pub(crate) jar: CookieJar,
    pub(crate) error: Option<String>,
    dirty_sessions: HashSet<String>,
    deleted_sessions: Vec<String>,
    new_sends: Vec<(String, SendEntry)>,
    deleted_sends: Vec<String>,
    dirty_workspace: bool,
    dirty_jar: bool,
    save_task: Option<Task<()>>,
    next_token: u64,
}

fn send_doc_id(session: &str, seq: u64) -> String {
    format!("{session}:{seq:010}")
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as i64)
}

impl ReplayState {
    pub(crate) fn session(&self, id: &str) -> Option<&ReplaySession> {
        self.sessions.iter().find(|s| s.id == id)
    }

    fn session_mut(&mut self, id: &str) -> Option<&mut ReplaySession> {
        self.sessions.iter_mut().find(|s| s.id == id)
    }

    pub(crate) fn runtime(&self, id: &str) -> Option<&SessionRuntime> {
        self.runtime.get(id)
    }

    fn runtime_mut(&mut self, id: &str) -> &mut SessionRuntime {
        self.runtime.entry(id.to_string()).or_default()
    }

    pub(crate) fn active(&self) -> Option<&ReplaySession> {
        self.session(self.workspace.active.as_deref()?)
    }

    pub(crate) fn is_sending(&self, id: &str) -> bool {
        self.runtime(id).is_some_and(|r| r.sending.is_some())
    }

    /// Index and entry the response pane shows.
    pub(crate) fn shown_entry(&self, id: &str) -> Option<(usize, &SendEntry)> {
        let session = self.session(id)?;
        let last = session.history.len().checked_sub(1)?;
        let ix = self
            .runtime(id)
            .and_then(|r| r.cursor)
            .unwrap_or(last)
            .min(last);
        Some((ix, &session.history[ix]))
    }

    #[cfg(test)]
    pub(crate) fn collection_name(&self, id: &str) -> Option<&str> {
        self.workspace
            .collections
            .iter()
            .find(|c| c.id == id)
            .map(|c| c.name.as_str())
    }

    fn next_id(&mut self, prefix: &str) -> String {
        self.workspace.next += 1;
        let mut id = format!("{prefix}{}", self.workspace.next);
        while self.session(&id).is_some() || self.workspace.collections.iter().any(|c| c.id == id) {
            self.workspace.next += 1;
            id = format!("{prefix}{}", self.workspace.next);
        }
        id
    }

    fn touch(&mut self, id: &str) {
        self.dirty_sessions.insert(id.to_string());
    }

    fn bump(&mut self, id: &str) {
        self.runtime_mut(id).revision += 1;
    }
}

// --- pure helpers ------------------------------------------------------------

/// Text for the editor: CRLF line endings become LF.
pub fn editor_text(raw: &str) -> String {
    raw.replace("\r\n", "\n")
}

/// Head line endings (up to the blank line) as CRLF; the body is untouched.
pub fn crlf_head(text: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(text.len() + 32);
    let mut i = 0;
    let mut line_start = true;
    while i < text.len() {
        let b = text[i];
        if b == b'\n' {
            if !out.ends_with(b"\r") {
                out.push(b'\r');
            }
            out.push(b'\n');
            i += 1;
            if line_start {
                // Blank line: the body follows.
                out.extend_from_slice(&text[i..]);
                return out;
            }
            line_start = true;
            continue;
        }
        if !(b == b'\r' && text.get(i + 1) == Some(&b'\n')) {
            line_start = false;
        }
        out.push(b);
        i += 1;
    }
    out
}

fn authority(target: &Target) -> String {
    let host = if target.host.contains(':') {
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

/// Resolves the target bar's (substituted) fields.
pub fn resolve_target(tls: bool, host: &str, port: &str, sni: &str) -> Result<Target, String> {
    let host = host.trim().trim_start_matches('[').trim_end_matches(']');
    if host.is_empty() {
        return Err("Enter the host to send the request to.".into());
    }
    if host.contains(['/', ' ', '?', '#']) {
        return Err(format!("“{host}” is not a host name or address."));
    }
    let port = match port.trim() {
        "" if tls => 443,
        "" => 80,
        text => match text.parse::<u16>() {
            Ok(p) if p > 0 => p,
            _ => return Err(format!("Port “{text}” must be a number from 1 to 65535.")),
        },
    };
    let mut target = Target::new(host, port, tls);
    let sni = sni.trim();
    if tls && !sni.is_empty() {
        target.sni = Some(sni.to_string());
    }
    Ok(target)
}

/// Bytes to send for the edited request.
///
/// Raw mode only makes the head's line endings CRLF. Otherwise the request
/// is parsed and re-serialized with CRLF line endings, a `Host` header is
/// added when missing and, with `auto_content_length`, `Content-Length` is
/// set to the body length.
pub fn prepare_request(
    text: &[u8],
    settings: SendSettings,
    target: &Target,
) -> Result<Vec<u8>, String> {
    if text.iter().all(u8::is_ascii_whitespace) {
        return Err("The request is empty.".into());
    }
    if settings.raw {
        return Ok(crlf_head(text));
    }
    let mut request =
        ParsedRequest::parse(text).map_err(|err| format!("The request can't be parsed: {err}."))?;
    if request.headers.get("host").is_none() {
        request
            .headers
            .0
            .insert(0, ("Host".to_string(), authority(target)));
    }
    if settings.auto_content_length {
        request.fix_content_length();
    }
    Ok(request.to_bytes())
}

/// URL of a request sent to `target`.
pub fn request_url(target: &Target, wire: &[u8]) -> String {
    let path = ParsedRequest::parse(wire)
        .map(|r| r.origin_form().to_string())
        .unwrap_or_else(|_| "/".into());
    let path = if path.starts_with('/') {
        path
    } else {
        format!("/{path}")
    };
    let mut origin = target.clone();
    if origin.host.contains(':') {
        origin.host = format!("[{}]", origin.host);
    }
    format!("{}{path}", origin.origin())
}

/// Adds the jar's cookies for the request. A request that already has a
/// `Cookie` header keeps its cookies; jar cookies with other names are
/// appended. Raw requests only get a header inserted when they have none.
pub fn with_jar_cookies(jar: &CookieJar, target: &Target, wire: Vec<u8>, raw: bool) -> Vec<u8> {
    let Ok(url) = Url::parse(&request_url(target, &wire)) else {
        return wire;
    };
    let Some(jar_header) = jar.cookie_header(JAR_IDENTITY, &url) else {
        return wire;
    };
    let Ok(mut request) = ParsedRequest::parse(&wire) else {
        return wire;
    };
    match request.headers.get("cookie").map(str::to_string) {
        None if raw => {
            let Some(eol) = wire.iter().position(|b| *b == b'\n') else {
                return wire;
            };
            let mut out = wire[..=eol].to_vec();
            out.extend_from_slice(format!("Cookie: {jar_header}\r\n").as_bytes());
            out.extend_from_slice(&wire[eol + 1..]);
            out
        }
        None => {
            request.headers.append("Cookie", jar_header);
            request.to_bytes()
        }
        Some(_) if raw => wire,
        Some(existing) => {
            let present: HashSet<String> = existing
                .split(';')
                .filter_map(|p| p.split_once('=').map(|(n, _)| n.trim().to_string()))
                .collect();
            let extra: Vec<&str> = jar_header
                .split("; ")
                .filter(|pair| {
                    pair.split_once('=')
                        .is_some_and(|(n, _)| !present.contains(n.trim()))
                })
                .collect();
            if extra.is_empty() {
                return wire;
            }
            request
                .headers
                .set("Cookie", format!("{existing}; {}", extra.join("; ")));
            request.to_bytes()
        }
    }
}

/// Stores the response's `Set-Cookie` headers. Returns whether any were.
pub fn ingest_cookies(jar: &mut CookieJar, target: &Target, wire: &[u8], response: &[u8]) -> bool {
    let Ok(url) = Url::parse(&request_url(target, wire)) else {
        return false;
    };
    let Ok(response) = ParsedResponse::parse(response) else {
        return false;
    };
    let mut any = false;
    for value in response.headers.get_all("set-cookie") {
        any |= jar.ingest(JAR_IDENTITY, &url, value).is_ok();
    }
    any
}

/// The request that follows a redirect response, if it is one.
pub fn next_redirect(target: &Target, wire: &[u8], response: &[u8]) -> Option<(Target, Vec<u8>)> {
    let response = ParsedResponse::parse(response).ok()?;
    if !matches!(response.status, 301 | 302 | 303 | 307 | 308) {
        return None;
    }
    let location = response.headers.get("location")?.trim().to_string();
    let mut request = ParsedRequest::parse(wire).ok()?;
    let base = Url::parse(&request_url(target, wire)).ok()?;
    let next = base.join(&location).ok()?;
    let tls = match next.scheme() {
        "https" => true,
        "http" => false,
        _ => return None,
    };
    let host = next
        .host_str()?
        .trim_start_matches('[')
        .trim_end_matches(']')
        .to_string();
    let port = next.port_or_known_default()?;
    let mut next_target = Target::new(host, port, tls);
    let same_host = next_target.host.eq_ignore_ascii_case(&target.host);
    if same_host && tls {
        next_target.sni = target.sni.clone();
    }
    let method = request.method.to_ascii_uppercase();
    if response.status == 303
        || (matches!(response.status, 301 | 302) && method != "GET" && method != "HEAD")
    {
        request.method = "GET".into();
        request.body.clear();
        for name in ["content-length", "content-type", "transfer-encoding"] {
            request.headers.remove(name);
        }
    }
    request.target = next[Position::BeforePath..Position::AfterQuery].to_string();
    request.headers.set("Host", authority(&next_target));
    if !same_host {
        request.headers.remove("cookie");
        request.headers.remove("authorization");
    }
    Some((next_target, request.to_bytes()))
}

/// Awaits an engine future on the foreground executor.
#[cfg(not(test))]
async fn settle<F: std::future::Future + Unpin>(future: F, _: &AsyncApp) -> F::Output {
    future.await
}

/// Under the single-threaded test scheduler, OS threads may not wake a
/// scheduler task, so test builds poll the future on GPUI timers.
#[cfg(test)]
async fn settle<F: std::future::Future + Unpin>(mut future: F, cx: &AsyncApp) -> F::Output {
    loop {
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        if let std::task::Poll::Ready(value) = std::pin::Pin::new(&mut future).poll(&mut context) {
            return value;
        }
        cx.background_executor()
            .timer(Duration::from_millis(10))
            .await;
    }
}

/// Name for a session made from a request: `GET /path`.
fn name_for(request: &str) -> Option<String> {
    let line = request.lines().next()?.trim();
    let mut parts = line.split_whitespace();
    let method = parts.next()?;
    let target = parts.next().unwrap_or("/");
    let path = target.split_once("://").map_or(target, |(_, rest)| {
        rest.find('/').map_or("/", |i| &rest[i..])
    });
    let path = path.split('?').next().unwrap_or(path);
    let mut name = format!("{method} {path}");
    if name.chars().count() > 48 {
        name = name.chars().take(47).collect::<String>() + "…";
    }
    Some(name)
}

/// A cURL parse error with the byte range of the input it refers to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CurlImportError {
    pub message: String,
    pub range: Option<std::ops::Range<usize>>,
}

fn describe_curl_error(err: &CurlError, input: &str) -> CurlImportError {
    let find = |needle: &str| input.find(needle).map(|start| start..start + needle.len());
    match err {
        CurlError::Tokenize { position, message } => {
            let pos = (*position).min(input.len());
            let line = input[..pos].matches('\n').count() + 1;
            let col = input[..pos]
                .rsplit('\n')
                .next()
                .map_or(0, |l| l.chars().count())
                + 1;
            CurlImportError {
                message: format!("Line {line}, column {col}: {message}."),
                range: Some(pos..(pos + 1).min(input.len())),
            }
        }
        CurlError::MissingValue { option, position } => CurlImportError {
            message: format!("{option} (word {position}) needs a value."),
            range: find(option),
        },
        CurlError::Unsupported(o) => CurlImportError {
            message: format!(
                "{} (word {}) is not supported by the importer.",
                o.option, o.position
            ),
            range: find(&o.option),
        },
        CurlError::Empty => CurlImportError {
            message: "Paste a curl command.".into(),
            range: None,
        },
        other => {
            let text = other.to_string();
            let mut chars = text.chars();
            let first = chars.next().map(|c| c.to_uppercase().to_string());
            CurlImportError {
                message: format!("{}{}.", first.unwrap_or_default(), chars.as_str()),
                range: None,
            }
        }
    }
}

// --- AppState API --------------------------------------------------------------

/// What [`AppState::replay_open`] creates a session from.
pub(crate) struct NewSession {
    pub name: Option<String>,
    pub target: TargetSpec,
    pub request: String,
    pub settings: SendSettings,
    pub origin_exchange_id: Option<i64>,
}

pub(crate) const BLANK_REQUEST: &str =
    "GET / HTTP/1.1\nHost: example.com\nUser-Agent: workbench\nAccept: */*\n\n";

impl AppState {
    /// Reads the project's sessions, sends, layout and cookie jar.
    pub(crate) fn load_replay(&mut self) {
        self.replay = ReplayState::default();
        let Ok(store) = self.core.tool_store() else {
            return;
        };
        let mut errors = Vec::new();
        let workspace: Workspace = store
            .get(WORKSPACE, WORKSPACE_DOC)
            .unwrap_or_else(|err| {
                errors.push(err.to_string());
                None
            })
            .unwrap_or_default();
        let mut sessions: Vec<ReplaySession> = match store.list::<ReplaySession>(SESSIONS) {
            Ok(rows) => rows.into_iter().map(|(_, s)| s).collect(),
            Err(err) => {
                errors.push(err.to_string());
                Vec::new()
            }
        };
        match store.list::<SendEntry>(SENDS) {
            Ok(rows) => {
                for (doc, entry) in rows {
                    let Some((session, _)) = doc.rsplit_once(':') else {
                        continue;
                    };
                    if let Some(s) = sessions.iter_mut().find(|s| s.id == session) {
                        s.history.push(entry);
                    }
                }
            }
            Err(err) => errors.push(err.to_string()),
        }
        let position = |id: &str| {
            workspace
                .order
                .iter()
                .position(|o| o == id)
                .unwrap_or(usize::MAX)
        };
        sessions.sort_by_key(|s| (position(&s.id), s.created_ms));
        for s in &mut sessions {
            s.history.sort_by_key(|e| e.seq);
            if s.collection
                .as_ref()
                .is_some_and(|c| !workspace.collections.iter().any(|w| &w.id == c))
            {
                s.collection = None;
            }
        }
        let jar = match store.get::<CookieJar>(COOKIES, COOKIES_DOC) {
            Ok(jar) => jar.unwrap_or_default(),
            Err(err) => {
                errors.push(err.to_string());
                CookieJar::default()
            }
        };
        let mut workspace = workspace;
        workspace
            .open
            .retain(|id| sessions.iter().any(|s| &s.id == id));
        if workspace
            .active
            .as_ref()
            .is_some_and(|a| !workspace.open.contains(a))
        {
            workspace.active = workspace.open.first().cloned();
        }
        let replay = &mut self.replay;
        replay.sessions = sessions;
        replay.workspace = workspace;
        replay.jar = jar;
        if !errors.is_empty() {
            replay.error = Some(format!(
                "Some replay data could not be read: {}",
                errors.join("; ")
            ));
        }
        let ids: Vec<String> = replay.sessions.iter().map(|s| s.id.clone()).collect();
        for id in ids {
            replay.bump(&id);
        }
    }

    /// Writes pending replay edits now and forgets the project's sessions.
    pub(crate) fn reset_replay(&mut self) {
        self.flush_replay();
        self.replay = ReplayState::default();
    }

    /// Writes pending replay edits now.
    pub(crate) fn flush_replay(&mut self) {
        let replay = &mut self.replay;
        replay.save_task = None;
        let pending = !replay.dirty_sessions.is_empty()
            || !replay.deleted_sessions.is_empty()
            || !replay.new_sends.is_empty()
            || !replay.deleted_sends.is_empty()
            || replay.dirty_workspace
            || replay.dirty_jar;
        if !pending {
            return;
        }
        let Ok(store) = self.core.tool_store() else {
            return;
        };
        let mut errors = Vec::new();
        let mut note = |result: Result<(), String>| {
            if let Err(err) = result {
                errors.push(err);
            }
        };
        for id in std::mem::take(&mut replay.deleted_sessions) {
            note(
                store
                    .delete(SESSIONS, &id)
                    .map(drop)
                    .map_err(|e| e.to_string()),
            );
        }
        for doc in std::mem::take(&mut replay.deleted_sends) {
            note(
                store
                    .delete(SENDS, &doc)
                    .map(drop)
                    .map_err(|e| e.to_string()),
            );
        }
        for id in std::mem::take(&mut replay.dirty_sessions) {
            if let Some(session) = replay.sessions.iter().find(|s| s.id == id) {
                note(store.put(SESSIONS, &id, session).map_err(|e| e.to_string()));
            }
        }
        for (doc, entry) in std::mem::take(&mut replay.new_sends) {
            note(store.put(SENDS, &doc, &entry).map_err(|e| e.to_string()));
        }
        if std::mem::take(&mut replay.dirty_workspace) {
            replay.workspace.order = replay.sessions.iter().map(|s| s.id.clone()).collect();
            note(
                store
                    .put(WORKSPACE, WORKSPACE_DOC, &replay.workspace)
                    .map_err(|e| e.to_string()),
            );
        }
        if std::mem::take(&mut replay.dirty_jar) {
            note(
                store
                    .put(COOKIES, COOKIES_DOC, &replay.jar)
                    .map_err(|e| e.to_string()),
            );
        }
        if !errors.is_empty() {
            replay.error = Some(format!("Could not save replay sessions: {}", errors[0]));
        }
    }

    fn replay_changed(&mut self, cx: &mut Context<Self>) {
        let timer = cx.background_executor().timer(SAVE_DELAY);
        self.replay.save_task = Some(cx.spawn(async move |this, cx| {
            timer.await;
            this.update(cx, |this, cx| {
                this.flush_replay();
                cx.notify();
            })
            .ok();
        }));
        cx.notify();
    }

    /// Creates a session, opens its tab and makes it active.
    pub(crate) fn replay_open(&mut self, new: NewSession, cx: &mut Context<Self>) -> String {
        let replay = &mut self.replay;
        let id = replay.next_id("s");
        let name = new
            .name
            .unwrap_or_else(|| format!("Session {}", replay.workspace.next));
        let active_collection = replay.active().and_then(|s| s.collection.clone());
        replay.sessions.push(ReplaySession {
            id: id.clone(),
            name,
            collection: active_collection,
            target: new.target,
            request: new.request,
            settings: new.settings,
            origin_exchange_id: new.origin_exchange_id,
            created_ms: now_ms(),
            history: Vec::new(),
        });
        replay.workspace.open.push(id.clone());
        replay.workspace.active = Some(id.clone());
        replay.touch(&id);
        replay.bump(&id);
        replay.dirty_workspace = true;
        self.replay_changed(cx);
        id
    }

    /// A blank session.
    pub fn replay_new_session(&mut self, cx: &mut Context<Self>) -> String {
        self.replay_open(
            NewSession {
                name: None,
                target: TargetSpec {
                    tls: true,
                    host: "example.com".into(),
                    port: "443".into(),
                    sni: String::new(),
                },
                request: BLANK_REQUEST.into(),
                settings: SendSettings::default(),
                origin_exchange_id: None,
            },
            cx,
        )
    }

    /// Opens every item other pages sent to Replay as a new session.
    /// Returns whether there were any.
    pub(crate) fn replay_take_inbox(&mut self, cx: &mut Context<Self>) -> bool {
        let items = self.inbox.take(PageId::Replay);
        if items.is_empty() {
            return false;
        }
        for item in items {
            self.replay_open_item(&item, cx);
        }
        true
    }

    fn replay_open_item(&mut self, item: &SentItem, cx: &mut Context<Self>) -> String {
        let request = editor_text(&item.request);
        let target = TargetSpec::from_url(&item.url).unwrap_or_default();
        self.replay_open(
            NewSession {
                name: name_for(&request),
                target,
                request,
                settings: SendSettings::default(),
                origin_exchange_id: Some(item.exchange_id.as_i64()),
            },
            cx,
        )
    }

    /// Creates a session from a curl command line.
    pub fn replay_import_curl(
        &mut self,
        command: &str,
        cx: &mut Context<Self>,
    ) -> Result<String, CurlImportError> {
        let parsed = curl::parse_curl(command).map_err(|err| describe_curl_error(&err, command))?;
        let request = editor_text(&String::from_utf8_lossy(&parsed.raw));
        let target = TargetSpec {
            tls: parsed.target.tls,
            host: parsed.target.host.clone(),
            port: parsed.target.port.to_string(),
            sni: parsed.target.sni.clone().unwrap_or_default(),
        };
        let settings = SendSettings {
            follow_redirects: parsed.follow_redirects,
            ..SendSettings::default()
        };
        let id = self.replay_open(
            NewSession {
                name: name_for(&request),
                target,
                request,
                settings,
                origin_exchange_id: None,
            },
            cx,
        );
        self.toast(ToastLevel::Success, "Imported the curl command.", cx);
        Ok(id)
    }

    /// The session's request as a curl command (known variables resolved).
    pub fn replay_curl_command(&self, id: &str) -> Result<String, String> {
        let session = self.replay.session(id).ok_or("No such session.")?;
        let sub = |text: &str| {
            String::from_utf8_lossy(&self.environment.substitute(text.as_bytes()).bytes)
                .into_owned()
        };
        let target = resolve_target(
            session.target.tls,
            &sub(&session.target.host),
            &sub(&session.target.port),
            &sub(&session.target.sni),
        )?;
        let wire = prepare_request(
            sub(&session.request).as_bytes(),
            SendSettings {
                raw: false,
                ..session.settings
            },
            &target,
        )?;
        let request = ParsedRequest::parse(&wire).map_err(|e| e.to_string())?;
        Ok(curl::copy_as_curl(&request, &target))
    }

    pub fn replay_copy_curl(&mut self, id: &str, cx: &mut Context<Self>) {
        match self.replay_curl_command(id) {
            Ok(command) => {
                cx.write_to_clipboard(ClipboardItem::new_string(command));
                self.toast(ToastLevel::Info, "Copied the request as cURL.", cx);
            }
            Err(err) => self.toast(ToastLevel::Warning, err, cx),
        }
    }

    /// Opens `id`'s tab (if closed) and makes it active.
    pub fn replay_activate(&mut self, id: &str, cx: &mut Context<Self>) {
        let replay = &mut self.replay;
        if replay.session(id).is_none() {
            return;
        }
        if !replay.workspace.open.iter().any(|o| o == id) {
            replay.workspace.open.push(id.to_string());
        }
        if replay.workspace.active.as_deref() != Some(id) {
            replay.workspace.active = Some(id.to_string());
        }
        replay.dirty_workspace = true;
        self.replay_changed(cx);
    }

    /// Closes `id`'s tab; the session stays in the list.
    pub fn replay_close_tab(&mut self, id: &str, cx: &mut Context<Self>) {
        let replay = &mut self.replay;
        let Some(ix) = replay.workspace.open.iter().position(|o| o == id) else {
            return;
        };
        replay.workspace.open.remove(ix);
        if replay.workspace.active.as_deref() == Some(id) {
            let next = ix.min(replay.workspace.open.len().saturating_sub(1));
            replay.workspace.active = replay.workspace.open.get(next).cloned();
        }
        replay.dirty_workspace = true;
        self.replay_changed(cx);
    }

    pub fn replay_rename(&mut self, id: &str, name: &str, cx: &mut Context<Self>) {
        let name = name.trim();
        if name.is_empty() {
            return;
        }
        let Some(session) = self.replay.session_mut(id) else {
            return;
        };
        session.name = name.to_string();
        self.replay.touch(id);
        self.replay_changed(cx);
    }

    /// Copies a session (without its history) next to it.
    pub fn replay_duplicate(&mut self, id: &str, cx: &mut Context<Self>) -> Option<String> {
        let replay = &mut self.replay;
        let source = replay.session(id)?.clone();
        let new_id = replay.next_id("s");
        let at = replay.sessions.iter().position(|s| s.id == id)? + 1;
        replay.sessions.insert(
            at,
            ReplaySession {
                id: new_id.clone(),
                name: format!("{} copy", source.name),
                history: Vec::new(),
                created_ms: now_ms(),
                ..source
            },
        );
        let tab = replay
            .workspace
            .open
            .iter()
            .position(|o| o == id)
            .map_or(replay.workspace.open.len(), |i| i + 1);
        replay.workspace.open.insert(tab, new_id.clone());
        replay.workspace.active = Some(new_id.clone());
        replay.touch(&new_id);
        replay.bump(&new_id);
        replay.dirty_workspace = true;
        self.replay_changed(cx);
        Some(new_id)
    }

    /// Deletes a session and its send history.
    pub fn replay_delete(&mut self, id: &str, cx: &mut Context<Self>) {
        self.replay_close_tab(id, cx);
        let replay = &mut self.replay;
        let Some(ix) = replay.sessions.iter().position(|s| s.id == id) else {
            return;
        };
        let session = replay.sessions.remove(ix);
        replay.runtime.remove(id);
        replay.dirty_sessions.remove(id);
        replay
            .new_sends
            .retain(|(doc, _)| !doc.starts_with(&format!("{id}:")));
        replay.deleted_sends.extend(
            session
                .history
                .iter()
                .map(|e| send_doc_id(&session.id, e.seq)),
        );
        replay.deleted_sessions.push(session.id);
        replay.dirty_workspace = true;
        self.replay_changed(cx);
    }

    /// Creates a collection and returns its ID.
    pub fn replay_new_collection(&mut self, name: &str, cx: &mut Context<Self>) -> String {
        let replay = &mut self.replay;
        let id = replay.next_id("c");
        let name = match name.trim() {
            "" => format!("Collection {}", replay.workspace.collections.len() + 1),
            n => n.to_string(),
        };
        replay.workspace.collections.push(Collection {
            id: id.clone(),
            name,
        });
        replay.dirty_workspace = true;
        self.replay_changed(cx);
        id
    }

    pub fn replay_rename_collection(&mut self, id: &str, name: &str, cx: &mut Context<Self>) {
        let name = name.trim();
        if let Some(c) = self
            .replay
            .workspace
            .collections
            .iter_mut()
            .find(|c| c.id == id)
            && !name.is_empty()
        {
            c.name = name.to_string();
            self.replay.dirty_workspace = true;
            self.replay_changed(cx);
        }
    }

    /// Deletes a collection; its sessions move to "Unsorted".
    pub fn replay_delete_collection(&mut self, id: &str, cx: &mut Context<Self>) {
        let replay = &mut self.replay;
        replay.workspace.collections.retain(|c| c.id != id);
        let moved: Vec<String> = replay
            .sessions
            .iter_mut()
            .filter(|s| s.collection.as_deref() == Some(id))
            .map(|s| {
                s.collection = None;
                s.id.clone()
            })
            .collect();
        for s in moved {
            replay.touch(&s);
        }
        replay.dirty_workspace = true;
        self.replay_changed(cx);
    }

    pub fn replay_move_to_collection(
        &mut self,
        id: &str,
        collection: Option<&str>,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.replay.session_mut(id) else {
            return;
        };
        session.collection = collection.map(str::to_string);
        self.replay.touch(id);
        self.replay_changed(cx);
    }

    /// The editor's text changed (typing). Doesn't bump the revision.
    pub fn replay_set_request(&mut self, id: &str, text: String, cx: &mut Context<Self>) {
        let Some(session) = self.replay.session_mut(id) else {
            return;
        };
        if session.request == text {
            return;
        }
        session.request = text;
        self.replay.touch(id);
        if let Some(rt) = self.replay.runtime.get_mut(id)
            && matches!(rt.notice, Some(SessionNotice::UnknownVariables(_)))
        {
            rt.notice = None;
        }
        self.replay_changed(cx);
    }

    /// Replaces the request text from outside the editor (inspector edits).
    pub fn replay_replace_request(&mut self, id: &str, text: String, cx: &mut Context<Self>) {
        self.replay_set_request(id, text, cx);
        self.replay.bump(id);
        cx.notify();
    }

    pub fn replay_set_target(&mut self, id: &str, target: TargetSpec, cx: &mut Context<Self>) {
        let Some(session) = self.replay.session_mut(id) else {
            return;
        };
        if session.target == target {
            return;
        }
        session.target = target;
        self.replay.touch(id);
        self.replay_changed(cx);
    }

    pub fn replay_set_settings(
        &mut self,
        id: &str,
        settings: SendSettings,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.replay.session_mut(id) else {
            return;
        };
        if session.settings == settings {
            return;
        }
        session.settings = settings;
        self.replay.touch(id);
        self.replay_changed(cx);
    }

    /// Shows send `index` and restores its request and target in the editor.
    pub fn replay_show_entry(&mut self, id: &str, index: usize, cx: &mut Context<Self>) {
        let Some(session) = self.replay.session_mut(id) else {
            return;
        };
        let Some(entry) = session.history.get(index).cloned() else {
            return;
        };
        session.request = entry.request;
        session.target = entry.target;
        self.replay.touch(id);
        let rt = self.replay.runtime_mut(id);
        rt.cursor = Some(index);
        rt.notice = None;
        rt.revision += 1;
        self.replay_changed(cx);
    }

    /// Moves through the send history by `delta` entries.
    pub fn replay_step(&mut self, id: &str, delta: isize, cx: &mut Context<Self>) {
        let Some((current, _)) = self.replay.shown_entry(id) else {
            return;
        };
        let len = self.replay.session(id).map_or(0, |s| s.history.len());
        let next = current
            .saturating_add_signed(delta)
            .min(len.saturating_sub(1));
        if next != current {
            self.replay_show_entry(id, next, cx);
        }
    }

    /// Cancels an in-flight send. The engine may still record the exchange.
    pub fn replay_cancel(&mut self, id: &str, cx: &mut Context<Self>) {
        let rt = self.replay.runtime_mut(id);
        if rt.sending.take().is_some() {
            rt.notice = Some(SessionNotice::Cancelled);
            cx.notify();
        }
    }

    /// Clears the session's notice (unknown variables, invalid target…).
    pub fn replay_dismiss_notice(&mut self, id: &str, cx: &mut Context<Self>) {
        if let Some(rt) = self.replay.runtime.get_mut(id) {
            rt.notice = None;
            cx.notify();
        }
    }

    /// Selects `exchange_id` in HTTP History when its row is loaded.
    pub fn replay_reveal_exchange(&mut self, exchange_id: i64, cx: &mut Context<Self>) {
        let id = ExchangeId::from_i64(exchange_id);
        let row =
            (0..self.history_len()).find(|r| self.history_row(*r).is_some_and(|s| s.id == id));
        match row {
            Some(row) => {
                self.select_row(row, cx);
                self.scroll_request = Some(row);
                self.navigate(PageId::History, cx);
            }
            None => self.toast(
                ToastLevel::Warning,
                format!("Exchange {exchange_id} is not in the current history view. Clear the filter and try again."),
                cx,
            ),
        }
    }

    /// Sends the session's request.
    pub fn replay_send(&mut self, id: &str, cx: &mut Context<Self>) {
        let Some(session) = self.replay.session(id).cloned() else {
            return;
        };
        if self.replay.is_sending(id) {
            return;
        }
        // Substitute variables in the request and the target fields.
        let env = &self.environment;
        let request = env.substitute(session.request.as_bytes());
        let fields = [
            &session.target.host,
            &session.target.port,
            &session.target.sni,
        ]
        .map(|f| env.substitute(f.as_bytes()));
        let mut unknown: Vec<String> = Vec::new();
        for u in request
            .unknown
            .iter()
            .chain(fields.iter().flat_map(|f| &f.unknown))
        {
            if !unknown.contains(&u.name) {
                unknown.push(u.name.clone());
            }
        }
        let text = |b: &[u8]| String::from_utf8_lossy(b).into_owned();
        let prepared = if unknown.is_empty() {
            resolve_target(
                session.target.tls,
                &text(&fields[0].bytes),
                &text(&fields[1].bytes),
                &text(&fields[2].bytes),
            )
            .and_then(|target| {
                prepare_request(&request.bytes, session.settings, &target).map(|w| (target, w))
            })
            .map_err(SessionNotice::Invalid)
        } else {
            Err(SessionNotice::UnknownVariables(unknown))
        };
        let (target, mut wire) = match prepared {
            Ok(ok) => ok,
            Err(notice) => {
                self.replay.runtime_mut(id).notice = Some(notice);
                cx.notify();
                return;
            }
        };
        let settings = session.settings;
        if settings.cookie_jar {
            wire = with_jar_cookies(&self.replay.jar, &target, wire, settings.raw);
        }
        let Some(engine) = self.engine() else {
            self.replay.runtime_mut(id).notice = Some(SessionNotice::Invalid(
                "The engine is not available. Open a project, or wait for the current project action to finish.".into(),
            ));
            cx.notify();
            return;
        };
        self.replay.next_token += 1;
        let token = self.replay.next_token;
        let sid = id.to_string();
        let origin = session.origin_exchange_id.map(ExchangeId::from_i64);
        let edited = (session.request.clone(), session.target.clone());
        let task = cx.spawn(async move |this, cx| {
            let started = Instant::now();
            let mut hops = Vec::new();
            let (mut target, mut wire) = (target, wire);
            let result = loop {
                let request = OutboundRequest {
                    target: target.clone(),
                    raw: wire.clone(),
                    source: RequestSource::Replay,
                    options: SendOptions {
                        raw: true,
                        timeout: SEND_TIMEOUT,
                        ..SendOptions::default()
                    },
                };
                let meta = SendMeta {
                    source_ref: Some(format!("replay:{sid}")),
                    origin_exchange_id: origin,
                };
                let response = match settle(engine.send_with(request, meta), cx).await {
                    Ok(Ok(response)) => response,
                    Ok(Err(err)) => break Err(err),
                    Err(_) => break Err(SendError::Cancelled),
                };
                if settings.cookie_jar {
                    let (t, w, r) = (&target, &wire, &response.raw);
                    this.update(cx, |this, _| {
                        if ingest_cookies(&mut this.replay.jar, t, w, r) {
                            this.replay.dirty_jar = true;
                        }
                    })
                    .ok();
                }
                if !settings.follow_redirects || hops.len() >= MAX_REDIRECTS {
                    break Ok((response, target, wire));
                }
                let Some((next_target, mut next_wire)) =
                    next_redirect(&target, &wire, &response.raw)
                else {
                    break Ok((response, target, wire));
                };
                hops.push(RedirectHop {
                    status: response.parsed().map_or(0, |r| r.status),
                    url: request_url(&target, &wire),
                    exchange_id: response.exchange_id,
                });
                if settings.cookie_jar {
                    let jar_wire = this
                        .update(cx, |this, _| {
                            with_jar_cookies(
                                &this.replay.jar,
                                &next_target,
                                next_wire.clone(),
                                false,
                            )
                        })
                        .ok();
                    if let Some(w) = jar_wire {
                        next_wire = w;
                    }
                }
                target = next_target;
                wire = next_wire;
            };
            let elapsed = started.elapsed();
            this.update(cx, |this, cx| {
                this.finish_send(&sid, token, edited, result, hops, elapsed, cx)
            })
            .ok();
        });
        let rt = self.replay.runtime_mut(id);
        rt.notice = None;
        rt.sending = Some(Sending {
            token,
            started: Instant::now(),
            _task: task,
        });
        cx.notify();
    }

    #[allow(clippy::too_many_arguments)]
    fn finish_send(
        &mut self,
        id: &str,
        token: u64,
        (request, target_spec): (String, TargetSpec),
        result: Result<(OutboundResponse, Target, Vec<u8>), SendError>,
        redirects: Vec<RedirectHop>,
        elapsed: Duration,
        cx: &mut Context<Self>,
    ) {
        let replay = &mut self.replay;
        let rt = replay.runtime_mut(id);
        if rt.sending.as_ref().is_none_or(|s| s.token != token) {
            return; // cancelled
        }
        rt.sending = None;
        rt.cursor = None;
        let elapsed_ms = elapsed.as_millis() as u64;
        let (url, outcome) = match result {
            Ok((response, target, wire)) => {
                let total = response.raw.len() as u64;
                let mut raw = response.raw;
                raw.truncate(MAX_KEPT_RESPONSE);
                (
                    request_url(&target, &wire),
                    SendOutcome::Response {
                        raw,
                        total,
                        elapsed_ms: if redirects.is_empty() {
                            response.elapsed.as_millis() as u64
                        } else {
                            elapsed_ms
                        },
                        exchange_id: response.exchange_id,
                    },
                )
            }
            Err(err) => {
                let (kind, message) = failure(&err);
                (
                    String::new(),
                    SendOutcome::Failed {
                        kind,
                        message,
                        elapsed_ms,
                    },
                )
            }
        };
        let Some(session) = replay.session_mut(id) else {
            return;
        };
        let seq = session.history.last().map_or(1, |e| e.seq + 1);
        let entry = SendEntry {
            seq,
            at_ms: now_ms(),
            request,
            target: target_spec,
            url,
            outcome,
            redirects,
        };
        session.history.push(entry.clone());
        let mut dropped = Vec::new();
        while session.history.len() > MAX_HISTORY {
            dropped.push(session.history.remove(0).seq);
        }
        let sid = session.id.clone();
        replay
            .deleted_sends
            .extend(dropped.into_iter().map(|s| send_doc_id(&sid, s)));
        replay.new_sends.push((send_doc_id(&sid, seq), entry));
        self.replay_changed(cx);
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CookieJar, ParsedRequest, SendEntry, SendOutcome, SendSettings, Target, TargetSpec,
        crlf_head, curl, describe_curl_error, ingest_cookies, name_for, next_redirect,
        prepare_request, resolve_target, send_doc_id, with_jar_cookies,
    };

    fn target() -> Target {
        Target::new("shop.example.test", 8443, true)
    }

    #[test]
    fn raw_mode_only_fixes_head_line_endings() {
        let text = b"POST /a HTTP/1.1\nHost: x\nContent-Length: 99\n\nline1\nline2";
        let wire = prepare_request(
            text,
            SendSettings {
                raw: true,
                ..Default::default()
            },
            &target(),
        )
        .unwrap();
        assert_eq!(
            wire,
            b"POST /a HTTP/1.1\r\nHost: x\r\nContent-Length: 99\r\n\r\nline1\nline2"
        );
        // Existing CRLF stays as it is.
        assert_eq!(
            crlf_head(b"GET / HTTP/1.1\r\n\r\n"),
            b"GET / HTTP/1.1\r\n\r\n"
        );
    }

    #[test]
    fn normalized_mode_adds_host_and_content_length_when_asked() {
        let text = b"POST /a HTTP/1.1\nContent-Length: 1\n\nabc";
        let wire = prepare_request(text, SendSettings::default(), &target()).unwrap();
        let req = ParsedRequest::parse(&wire).unwrap();
        assert_eq!(req.headers.get("host"), Some("shop.example.test:8443"));
        assert_eq!(req.headers.get("content-length"), Some("3"));
        let wire = prepare_request(
            text,
            SendSettings {
                auto_content_length: false,
                ..Default::default()
            },
            &target(),
        )
        .unwrap();
        let req = ParsedRequest::parse(&wire).unwrap();
        assert_eq!(req.headers.get("content-length"), Some("1"));
        assert!(prepare_request(b"  \n", SendSettings::default(), &target()).is_err());
    }

    #[test]
    fn targets_validate_ports_and_hosts() {
        let t = resolve_target(true, " a.test ", "", "sni.test").unwrap();
        assert_eq!((t.port, t.sni.as_deref()), (443, Some("sni.test")));
        assert_eq!(
            resolve_target(false, "[::1]", "8080", "").unwrap().host,
            "::1"
        );
        assert!(resolve_target(false, "", "80", "").is_err());
        assert!(resolve_target(false, "a", "70000", "").is_err());
        assert!(resolve_target(false, "a/b", "80", "").is_err());
    }

    #[test]
    fn redirects_switch_method_and_drop_credentials_across_hosts() {
        let wire =
            b"POST /login HTTP/1.1\r\nHost: a.test\r\nCookie: s=1\r\nContent-Length: 3\r\n\r\nabc";
        let t = Target::new("a.test", 80, false);
        let resp = b"HTTP/1.1 302 Found\r\nLocation: /home?x=1\r\n\r\n";
        let (next, bytes) = next_redirect(&t, wire, resp).unwrap();
        assert_eq!(
            (next.host.as_str(), next.port, next.tls),
            ("a.test", 80, false)
        );
        let req = ParsedRequest::parse(&bytes).unwrap();
        assert_eq!(
            (req.method.as_str(), req.target.as_str()),
            ("GET", "/home?x=1")
        );
        assert!(req.body.is_empty());
        assert_eq!(req.headers.get("cookie"), Some("s=1"));
        let resp = b"HTTP/1.1 307 Temporary\r\nLocation: https://b.test:8443/x\r\n\r\n";
        let (next, bytes) = next_redirect(&t, wire, resp).unwrap();
        assert_eq!((next.port, next.tls), (8443, true));
        let req = ParsedRequest::parse(&bytes).unwrap();
        assert_eq!(req.method, "POST");
        assert_eq!(req.body, b"abc");
        assert_eq!(req.headers.get("host"), Some("b.test:8443"));
        assert_eq!(req.headers.get("cookie"), None);
        assert!(next_redirect(&t, wire, b"HTTP/1.1 200 OK\r\n\r\n").is_none());
    }

    #[test]
    fn jar_cookies_are_added_and_merged() {
        let t = Target::new("a.test", 80, false);
        let mut jar = CookieJar::default();
        let wire = b"GET /app HTTP/1.1\r\nHost: a.test\r\n\r\n".to_vec();
        assert!(ingest_cookies(
            &mut jar,
            &t,
            &wire,
            b"HTTP/1.1 200 OK\r\nSet-Cookie: sid=abc; Path=/\r\nSet-Cookie: theme=dark\r\n\r\n",
        ));
        let out = with_jar_cookies(&jar, &t, wire.clone(), false);
        let req = ParsedRequest::parse(&out).unwrap();
        let cookie = req.headers.get("cookie").unwrap();
        assert!(
            cookie.contains("sid=abc") && cookie.contains("theme=dark"),
            "{cookie}"
        );
        // An explicit cookie wins; others are appended.
        let wire = b"GET /app HTTP/1.1\r\nHost: a.test\r\nCookie: sid=mine\r\n\r\n".to_vec();
        let out = with_jar_cookies(&jar, &t, wire, false);
        let req = ParsedRequest::parse(&out).unwrap();
        assert_eq!(req.headers.get("cookie"), Some("sid=mine; theme=dark"));
        // Raw requests get a header inserted after the request line.
        let wire = b"GET /app HTTP/1.1\r\nHost:  a.test\r\n\r\n".to_vec();
        let out = with_jar_cookies(&jar, &t, wire, true);
        assert!(out.starts_with(b"GET /app HTTP/1.1\r\nCookie: "));
        assert!(out.ends_with(b"Host:  a.test\r\n\r\n"));
    }

    #[test]
    fn names_and_curl_errors_are_readable() {
        assert_eq!(
            name_for("GET https://a.test/x/y?q=1 HTTP/1.1\n").as_deref(),
            Some("GET /x/y")
        );
        let err = curl::parse_curl("curl 'https://a.test").unwrap_err();
        let described = describe_curl_error(&err, "curl 'https://a.test");
        assert!(
            described.message.starts_with("Line 1, column"),
            "{described:?}"
        );
        assert!(described.range.is_some());
    }

    #[test]
    fn send_entries_round_trip_with_binary_bodies() {
        let entry = SendEntry {
            seq: 3,
            at_ms: 1,
            request: "GET / HTTP/1.1\n\n".into(),
            target: TargetSpec::default(),
            url: "https://a.test/".into(),
            outcome: SendOutcome::Response {
                raw: vec![0, 159, 255, b'\n'],
                total: 4,
                elapsed_ms: 2,
                exchange_id: Some(9),
            },
            redirects: vec![],
        };
        let json = serde_json::to_string(&entry).unwrap();
        assert_eq!(serde_json::from_str::<SendEntry>(&json).unwrap(), entry);
        assert_eq!(send_doc_id("s1", 3), "s1:0000000003");
    }
}
