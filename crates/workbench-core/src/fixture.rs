//! Deterministic synthetic history fixture carried forward from the M0.1
//! desktop trial for release regression checks (`docs/specs/desktop.md`).
//!
//! Every summary is a pure function of `(seed, id)`, so a 100,000-row history
//! never has to be materialized as a whole. The 16 MiB binary body and 4 MiB
//! single-line text body can be materialized once to a fixture directory with
//! [`BodyStore::prepare`] and read back by byte range; smaller bodies are
//! generated deterministically on read.

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Fixture format version. Bump when generated content changes.
pub const FIXTURE_VERSION: u32 = 1;
pub const DEFAULT_SEED: u64 = 0x4D30_2E31_5452_4941;
pub const INITIAL_ROWS: u64 = 100_000;

/// Exchange carrying the 16 MiB binary response body.
pub const BINARY_ID: u64 = 4_242;
pub const BINARY_LEN: u64 = 16 * 1024 * 1024;
/// Exchange carrying the 4 MiB single-line text response body.
pub const TEXT_ID: u64 = 7_777;
pub const TEXT_LEN: u64 = 4 * 1024 * 1024;

pub const METHODS: [&str; 6] = ["GET", "POST", "PUT", "DELETE", "PATCH", "OPTIONS"];
pub const STATUSES: [u16; 12] = [200, 200, 200, 201, 204, 301, 304, 400, 401, 404, 500, 0];
pub const HOSTS: [&str; 16] = [
    "api.fixture.test",
    "auth.fixture.test",
    "cdn.fixture.test",
    "static.fixture.test",
    "img.fixture.test",
    "search.fixture.test",
    "upload.fixture.test",
    "metrics.fixture.test",
    "ws.fixture.test",
    "billing.fixture.test",
    "admin.fixture.test",
    "docs.fixture.test",
    "legacy.example.invalid",
    "internal.example.invalid",
    "localhost:8080",
    "127.0.0.1:3000",
];
const RESOURCES: [&str; 10] = [
    "users", "orders", "items", "sessions", "files", "events", "carts", "reports", "tokens",
    "search",
];

const BODIES_FILE: &str = "bodies.bin";
const MANIFEST_FILE: &str = "manifest.txt";

pub fn splitmix64(mut x: u64) -> u64 {
    x = x.wrapping_add(0x9E37_79B9_7F4A_7C15);
    let mut z = x;
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^ (z >> 31)
}

fn row_rng(seed: u64, id: u64) -> u64 {
    splitmix64(seed ^ splitmix64(id))
}

/// Indexed columns of one row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowKey {
    pub method: u8,
    pub status: u16,
    pub host: u8,
}

pub fn row_key(seed: u64, id: u64) -> RowKey {
    if id == BINARY_ID {
        return RowKey {
            method: 0,
            status: 200,
            host: 2,
        };
    }
    if id == TEXT_ID {
        return RowKey {
            method: 0,
            status: 200,
            host: 11,
        };
    }
    let r = row_rng(seed, id);
    RowKey {
        method: (r % METHODS.len() as u64) as u8,
        status: STATUSES[((r >> 8) % STATUSES.len() as u64) as usize],
        host: ((r >> 16) % HOSTS.len() as u64) as u8,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Summary {
    pub id: u64,
    pub method: &'static str,
    pub host: &'static str,
    pub path: String,
    /// `0` means no response was recorded.
    pub status: u16,
    pub content_type: &'static str,
    pub response_len: u64,
    pub started_ms: u64,
    pub duration_ms: u32,
}

pub fn summary(seed: u64, id: u64) -> Summary {
    let key = row_key(seed, id);
    let r = row_rng(seed, id);
    let r2 = splitmix64(r);
    let mut path = String::with_capacity(48);
    let resource = RESOURCES[((r2 >> 4) % RESOURCES.len() as u64) as usize];
    let _ = write!(
        path,
        "/api/v{}/{}/{}",
        1 + (r2 & 3),
        resource,
        (r2 >> 12) % 100_000
    );
    if (r2 >> 40) & 1 == 1 {
        let _ = write!(path, "?page={}&q=term{}", (r2 >> 20) % 50, (r2 >> 28) % 997);
    }
    let (content_type, response_len) = match id {
        BINARY_ID => {
            path = "/downloads/firmware-image.bin".into();
            ("application/octet-stream", BINARY_LEN)
        }
        TEXT_ID => {
            path = "/logs/export-single-line.txt".into();
            ("text/plain; charset=utf-8", TEXT_LEN)
        }
        _ if key.status == 0 || key.status == 204 || key.status == 304 => ("", 0),
        _ => {
            let ct = match (r2 >> 50) % 4 {
                0 => "application/json",
                1 => "text/html; charset=utf-8",
                2 => "application/octet-stream",
                _ => "text/plain; charset=utf-8",
            };
            (ct, 64 + (r2 >> 32) % 8_000)
        }
    };
    Summary {
        id,
        method: METHODS[key.method as usize],
        host: HOSTS[key.host as usize],
        path,
        status: key.status,
        content_type,
        response_len,
        started_ms: 1_765_000_000_000 + id * 37 + (r % 37),
        duration_ms: (5 + (r >> 44) % 900) as u32,
    }
}

pub fn status_text(status: u16) -> &'static str {
    match status {
        0 => "No response recorded",
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        301 => "Moved Permanently",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        500 => "Internal Server Error",
        _ => "Unknown",
    }
}

/// Request and response headers for the detail view.
pub fn headers(seed: u64, s: &Summary) -> Vec<(String, String)> {
    let r = row_rng(seed, s.id);
    let mut h = vec![
        (
            "Request".to_string(),
            format!("{} {} HTTP/1.1", s.method, s.path),
        ),
        ("Host".to_string(), s.host.to_string()),
        ("User-Agent".to_string(), "fixture-client/1.0".to_string()),
        ("Accept".to_string(), "*/*".to_string()),
        ("X-Fixture-Row".to_string(), format!("{:016x}", r)),
    ];
    if s.status == 0 {
        h.push(("Response".into(), "(no response recorded)".into()));
        return h;
    }
    h.push((
        "Response".into(),
        format!("HTTP/1.1 {} {}", s.status, status_text(s.status)),
    ));
    if !s.content_type.is_empty() {
        h.push(("Content-Type".into(), s.content_type.into()));
    }
    h.push(("Content-Length".into(), s.response_len.to_string()));
    h
}

/// Deterministic small body (up to ~8 KiB) generated on read.
pub fn small_body(seed: u64, s: &Summary) -> Vec<u8> {
    let mut out = Vec::with_capacity(s.response_len as usize);
    let mut x = row_rng(seed, s.id) ^ 0xB0D1;
    if s.content_type.starts_with("application/octet-stream") {
        while (out.len() as u64) < s.response_len {
            x = splitmix64(x);
            out.extend_from_slice(&x.to_le_bytes());
        }
    } else {
        let mut i = 0u64;
        while (out.len() as u64) < s.response_len {
            x = splitmix64(x);
            let _ = writeln!(
                VecWriter(&mut out),
                "{{\"row\":{},\"i\":{},\"v\":\"{:x}\"}}",
                s.id,
                i,
                x
            );
            i += 1;
        }
    }
    out.truncate(s.response_len as usize);
    out
}

struct VecWriter<'a>(&'a mut Vec<u8>);
impl std::fmt::Write for VecWriter<'_> {
    fn write_str(&mut self, s: &str) -> std::fmt::Result {
        self.0.extend_from_slice(s.as_bytes());
        Ok(())
    }
}

/// Fill `buf` with the large binary body starting at byte `offset`.
/// Includes NUL runs and 0xFF bytes so clipboard fidelity can be checked.
pub fn binary_bytes(seed: u64, offset: u64, buf: &mut [u8]) {
    for (i, b) in buf.iter_mut().enumerate() {
        let pos = offset + i as u64;
        let block = splitmix64(seed ^ 0xB1 ^ (pos / 8));
        let byte = (block >> ((pos % 8) * 8)) as u8;
        *b = match pos % 4096 {
            0..=15 => 0x00,
            16..=23 => 0xFF,
            _ => byte,
        };
    }
}

/// Fill `buf` with the large single-line text body starting at `offset`.
/// ASCII text with an invalid UTF-8 byte every 64 KiB and a NUL every 32 KiB,
/// so decode errors and NUL handling are visible.
pub fn text_bytes(seed: u64, offset: u64, buf: &mut [u8]) {
    const WORDS: &[u8] = b"alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu ";
    let shift = (seed % WORDS.len() as u64) as usize;
    for (i, b) in buf.iter_mut().enumerate() {
        let pos = offset + i as u64;
        *b = if pos % 65_536 == 1_000 {
            0xC3 // lone lead byte, followed by ASCII: invalid UTF-8
        } else if pos % 32_768 == 500 {
            0x00
        } else {
            WORDS[(pos as usize + shift) % WORDS.len()]
        };
    }
}

/// Locally stored synthetic fixture bodies.
///
/// The 16 MiB binary and 4 MiB text bodies are written once to a fixture
/// directory, outside any measured interval, and read back by byte range.
/// Other bodies are small and generated deterministically on read.
#[derive(Debug)]
pub struct BodyStore {
    seed: u64,
    path: PathBuf,
}

#[derive(Clone, Debug)]
pub struct PrepareReport {
    pub generated: bool,
    pub elapsed: Duration,
    pub dir: PathBuf,
}

impl BodyStore {
    /// Ensure the fixture bodies exist for `seed` in `dir`, generating them if needed.
    pub fn prepare(dir: &Path, seed: u64) -> io::Result<(Self, PrepareReport)> {
        let start = Instant::now();
        fs::create_dir_all(dir)?;
        let manifest = manifest_text(seed);
        let bodies = dir.join(BODIES_FILE);
        let current = fs::read_to_string(dir.join(MANIFEST_FILE)).ok();
        let valid = current.as_deref() == Some(manifest.as_str())
            && fs::metadata(&bodies).map(|m| m.len()).ok() == Some(BINARY_LEN + TEXT_LEN);
        if !valid {
            let _ = fs::remove_file(dir.join(MANIFEST_FILE));
            let mut w = BufWriter::with_capacity(1 << 20, File::create(&bodies)?);
            let mut buf = vec![0u8; 1 << 20];
            let mut off = 0;
            while off < BINARY_LEN {
                binary_bytes(seed, off, &mut buf);
                w.write_all(&buf)?;
                off += buf.len() as u64;
            }
            off = 0;
            while off < TEXT_LEN {
                text_bytes(seed, off, &mut buf);
                w.write_all(&buf)?;
                off += buf.len() as u64;
            }
            w.into_inner().map_err(|e| e.into_error())?.sync_all()?;
            fs::write(dir.join(MANIFEST_FILE), &manifest)?;
        }
        Ok((
            Self { seed, path: bodies },
            PrepareReport {
                generated: !valid,
                elapsed: start.elapsed(),
                dir: dir.to_path_buf(),
            },
        ))
    }

    /// Read `len` bytes of the response body of `s` starting at `offset`.
    /// Opens the file per read so concurrent readers do not share a cursor.
    pub fn read(&self, s: &Summary, offset: u64, len: u64) -> io::Result<Vec<u8>> {
        let end = (offset + len).min(s.response_len);
        if offset >= end {
            return Ok(Vec::new());
        }
        let base = match s.id {
            BINARY_ID => 0,
            TEXT_ID => BINARY_LEN,
            _ => {
                let body = small_body(self.seed, s);
                return Ok(body[offset as usize..end as usize].to_vec());
            }
        };
        let mut f = File::open(&self.path)?;
        f.seek(SeekFrom::Start(base + offset))?;
        let mut out = vec![0u8; (end - offset) as usize];
        f.read_exact(&mut out)?;
        Ok(out)
    }
}

fn manifest_text(seed: u64) -> String {
    format!(
        "fixture_version={FIXTURE_VERSION}\nseed={seed:#x}\nbinary_id={BINARY_ID} offset=0 len={BINARY_LEN}\ntext_id={TEXT_ID} offset={BINARY_LEN} len={TEXT_LEN}\n",
    )
}

// --- stored project history ----------------------------------------------------

/// Header carrying the fixture row ID on every stored request, so tests can map
/// a stored exchange back to the generated row.
pub const STORED_ROW_HEADER: &str = "X-Fixture-Row-Id";

/// Size of each append while storing the large bodies.
const STORE_APPEND_LEN: usize = 1 << 20;

/// Largest small response body stored by [`store_history`].
const SMALL_BODY_CAP: u64 = 8_192;

/// How a generated row is stored by [`store_history`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoredShape {
    /// Request and response complete.
    Complete,
    /// The response was never recorded; the exchange failed.
    NoResponse,
    /// The response body ended early: half of it is committed, marked truncated.
    TruncatedResponse,
    /// Left active with half of the response body committed, or with no
    /// response when the row has none. The next open recovers it as
    /// interrupted.
    LeftActive,
}

/// Options for [`store_history`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct StoreOptions {
    pub seed: u64,
    /// Rows `1..=rows` are stored in ascending order.
    pub rows: u64,
    /// Store the 16 MiB binary and 4 MiB text bodies for [`BINARY_ID`] and
    /// [`TEXT_ID`] when those rows are included. Otherwise they get a small
    /// body like the other rows.
    pub large_bodies: bool,
    /// Leave the last row active, with a partial response body if it has a
    /// response.
    pub leave_last_active: bool,
}

/// Result of [`store_history`].
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct StoreReport {
    pub exchanges: u64,
    pub body_bytes: u64,
}

fn large(options: &StoreOptions, s: &Summary) -> bool {
    options.large_bodies && (s.id == BINARY_ID || s.id == TEXT_ID)
}

/// Shape of row `s` under `options`.
pub fn stored_shape(options: &StoreOptions, s: &Summary) -> StoredShape {
    if options.leave_last_active && s.id == options.rows {
        StoredShape::LeftActive
    } else if s.status == 0 {
        StoredShape::NoResponse
    } else if s.id % 97 == 13 && stored_response_len(options, s) > 1 {
        StoredShape::TruncatedResponse
    } else {
        StoredShape::Complete
    }
}

/// Full intended response body length of row `s`.
pub fn stored_response_len(options: &StoreOptions, s: &Summary) -> u64 {
    if large(options, s) {
        s.response_len
    } else {
        s.response_len.min(SMALL_BODY_CAP)
    }
}

/// Length of the response body prefix [`store_history`] commits for `s`.
pub fn stored_committed_len(options: &StoreOptions, s: &Summary) -> u64 {
    let full = stored_response_len(options, s);
    match stored_shape(options, s) {
        StoredShape::TruncatedResponse | StoredShape::LeftActive => full / 2,
        StoredShape::NoResponse => 0,
        StoredShape::Complete => full,
    }
}

/// Bytes `[offset, offset + buf.len())` of the intended response body of `s`.
pub fn stored_response_bytes(options: &StoreOptions, s: &Summary, offset: u64, buf: &mut [u8]) {
    match s.id {
        BINARY_ID if large(options, s) => binary_bytes(options.seed, offset, buf),
        TEXT_ID if large(options, s) => text_bytes(options.seed, offset, buf),
        _ => {
            let mut small = s.clone();
            small.response_len = stored_response_len(options, s);
            let body = small_body(options.seed, &small);
            let start = offset as usize;
            buf.copy_from_slice(&body[start..start + buf.len()]);
        }
    }
}

/// Request body of row `s`: small JSON for methods that carry one, with a NUL
/// and an invalid UTF-8 byte on every seventh row.
pub fn stored_request_body(s: &Summary) -> Option<Vec<u8>> {
    if !matches!(s.method, "POST" | "PUT" | "PATCH") {
        return None;
    }
    let mut body = format!("{{\"row\":{},\"path\":\"{}\"}}", s.id, s.path).into_bytes();
    if s.id.is_multiple_of(7) {
        body.extend_from_slice(b"\0\xff");
    }
    Some(body)
}

/// Ordered request header fields of row `s`. Every fiftieth row adds duplicate
/// `Cookie` fields and a value that is not valid UTF-8.
pub fn stored_request_headers(s: &Summary) -> Vec<crate::HeaderField> {
    use crate::HeaderField;
    let mut h = vec![
        HeaderField::text("Host", s.host),
        HeaderField::text("User-Agent", "fixture-client/1.0"),
        HeaderField::text("Accept", "*/*"),
        HeaderField::text(STORED_ROW_HEADER, s.id.to_string()),
    ];
    if s.id.is_multiple_of(50) {
        h.push(HeaderField::text("Cookie", "a=1"));
        h.push(HeaderField::text("cookie", "b=2"));
        h.push(HeaderField::new("X-Raw", b"\xff\x00raw".to_vec()));
    }
    if let Some(body) = stored_request_body(s) {
        h.push(HeaderField::text("Content-Type", "application/json"));
        h.push(HeaderField::text("Content-Length", body.len().to_string()));
    }
    h
}

/// Stores rows `1..=options.rows` of the deterministic fixture through the
/// core write path in ascending order: complete exchanges, missing
/// responses, truncated and (optionally) active partial bodies, binary and
/// text bodies, duplicate and non-UTF-8 header fields. Large bodies are
/// appended in bounded 1 MiB steps.
pub fn store_history(
    project: &mut crate::Project,
    options: &StoreOptions,
) -> Result<StoreReport, crate::ProjectError> {
    use crate::{
        BodyCaptureLayer, ErrorCategory, FinishExchange, FinishMessage, HeaderFidelity,
        HeaderField, NewBody, NewRequest, NewResponse, TerminalOutcome,
    };
    let mut report = StoreReport::default();
    let mut buf = vec![0u8; STORE_APPEND_LEN];
    for id in 1..=options.rows {
        let s = summary(options.seed, id);
        let shape = stored_shape(options, &s);
        let request_body = stored_request_body(&s);
        let started_at_ms = s.started_ms as i64;
        let duration_ms = u64::from(s.duration_ms);
        let ended_at_ms = Some(started_at_ms + i64::from(s.duration_ms));
        let started = project.begin_exchange(&NewRequest {
            connection_id: None,
            stream_id: None,
            method: s.method.to_string(),
            authority: s.host.to_string(),
            path: s.path.clone(),
            protocol_version: "HTTP/1.1".to_string(),
            headers: stored_request_headers(&s),
            fidelity: HeaderFidelity::ParsedFields,
            started_at_ms,
            body: request_body.as_ref().map(|b| NewBody {
                capture_layer: BodyCaptureLayer::SyntheticUnframed,
                expected_len: Some(b.len() as u64),
                chunk_limit: None,
            }),
        })?;
        if let (Some(body_id), Some(body)) = (started.request_body_id, &request_body) {
            project.append_body_bytes(body_id, body)?;
            report.body_bytes += body.len() as u64;
        }
        project.finish_message(started.request_revision_id, &FinishMessage::complete())?;
        report.exchanges += 1;
        if shape == StoredShape::LeftActive && s.status == 0 {
            // Active with only the request recorded.
            continue;
        }
        if shape == StoredShape::NoResponse {
            project.finish_exchange(
                started.exchange_id,
                &FinishExchange {
                    outcome: TerminalOutcome::Failed,
                    ended_at_ms,
                    duration_ms: Some(duration_ms),
                    error_category: Some(ErrorCategory::UpstreamDisconnected),
                    reason: Some("upstream closed before a response".to_string()),
                },
            )?;
            continue;
        }
        let full_len = stored_response_len(options, &s);
        let mut headers = Vec::new();
        if !s.content_type.is_empty() {
            headers.push(HeaderField::text("Content-Type", s.content_type));
        }
        headers.push(HeaderField::text("Content-Length", full_len.to_string()));
        let response = project.begin_response(
            started.exchange_id,
            &NewResponse {
                status_code: s.status,
                reason_phrase: Some(status_text(s.status).to_string()),
                protocol_version: "HTTP/1.1".to_string(),
                headers,
                fidelity: HeaderFidelity::ParsedFields,
                recorded_at_ms: started_at_ms + 1,
                body: (full_len > 0).then_some(NewBody {
                    capture_layer: BodyCaptureLayer::SyntheticUnframed,
                    expected_len: Some(full_len),
                    chunk_limit: None,
                }),
            },
        )?;
        let committed_len = stored_committed_len(options, &s);
        if let Some(body_id) = response.body_id {
            let mut offset = 0;
            while offset < committed_len {
                let n = (committed_len - offset).min(STORE_APPEND_LEN as u64) as usize;
                stored_response_bytes(options, &s, offset, &mut buf[..n]);
                project.append_body_bytes(body_id, &buf[..n])?;
                offset += n as u64;
            }
            report.body_bytes += committed_len;
        }
        match shape {
            StoredShape::LeftActive => {}
            StoredShape::TruncatedResponse => {
                project.finish_message(
                    response.revision_id,
                    &FinishMessage {
                        outcome: TerminalOutcome::Truncated,
                        error_category: Some(ErrorCategory::LimitExceeded),
                        reason: Some("capture body limit reached".to_string()),
                    },
                )?;
                project.finish_exchange(
                    started.exchange_id,
                    &FinishExchange {
                        outcome: TerminalOutcome::Truncated,
                        ended_at_ms,
                        duration_ms: Some(duration_ms),
                        error_category: Some(ErrorCategory::LimitExceeded),
                        reason: Some("capture body limit reached".to_string()),
                    },
                )?;
            }
            StoredShape::Complete | StoredShape::NoResponse => {
                project.finish_message(response.revision_id, &FinishMessage::complete())?;
                project.finish_exchange(
                    started.exchange_id,
                    &FinishExchange::complete(ended_at_ms, Some(duration_ms)),
                )?;
            }
        }
    }
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDirGuard(PathBuf);

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn summaries_are_deterministic() {
        let a = summary(DEFAULT_SEED, 12_345);
        let b = summary(DEFAULT_SEED, 12_345);
        assert_eq!(a, b);
        assert_ne!(summary(DEFAULT_SEED, 1), summary(DEFAULT_SEED, 2));
        assert_ne!(summary(1, 12_345).path, summary(2, 12_345).path);
    }

    #[test]
    fn key_matches_summary() {
        for id in [0, 1, 99, BINARY_ID, TEXT_ID, INITIAL_ROWS - 1, 123_456] {
            let k = row_key(DEFAULT_SEED, id);
            let s = summary(DEFAULT_SEED, id);
            assert_eq!(METHODS[k.method as usize], s.method);
            assert_eq!(HOSTS[k.host as usize], s.host);
            assert_eq!(k.status, s.status);
        }
    }

    #[test]
    fn headers_cover_present_and_missing_responses() {
        let bin = summary(DEFAULT_SEED, BINARY_ID);
        let bin_headers = headers(DEFAULT_SEED, &bin);
        assert!(
            bin_headers
                .iter()
                .any(|(k, v)| k == "Response" && v == "HTTP/1.1 200 OK")
        );
        assert!(
            bin_headers
                .iter()
                .any(|(k, v)| k == "Content-Length" && v == &BINARY_LEN.to_string())
        );

        let no_resp_id = (0..1_000)
            .find(|&id| row_key(DEFAULT_SEED, id).status == 0)
            .expect("fixture should include rows with no response");
        let no_resp = summary(DEFAULT_SEED, no_resp_id);
        let no_resp_headers = headers(DEFAULT_SEED, &no_resp);
        assert!(
            no_resp_headers
                .iter()
                .any(|(k, v)| k == "Response" && v == "(no response recorded)")
        );
        assert_eq!(status_text(0), "No response recorded");
    }

    #[test]
    fn large_bodies_have_expected_shape() {
        assert_eq!(summary(DEFAULT_SEED, BINARY_ID).response_len, BINARY_LEN);
        assert_eq!(summary(DEFAULT_SEED, TEXT_ID).response_len, TEXT_LEN);
        let mut buf = vec![0u8; 4096 * 2];
        binary_bytes(DEFAULT_SEED, 0, &mut buf);
        assert!(buf[..16].iter().all(|b| *b == 0));
        assert!(buf[16..24].iter().all(|b| *b == 0xFF));
        let mut t = vec![0u8; 70_000];
        text_bytes(DEFAULT_SEED, 0, &mut t);
        assert!(!t.contains(&b'\n'));
        assert!(std::str::from_utf8(&t).is_err());
        assert!(t.contains(&0));
    }

    #[test]
    fn small_body_matches_length() {
        for id in 0..200 {
            let s = summary(DEFAULT_SEED, id);
            if id != BINARY_ID && id != TEXT_ID {
                assert_eq!(small_body(DEFAULT_SEED, &s).len() as u64, s.response_len);
            }
        }
    }

    #[test]
    fn stored_ranges_match_generator() {
        let dir = TempDirGuard(std::env::temp_dir().join(format!(
            "workbench-fixture-store-test-{}",
            std::process::id()
        )));
        let _ = fs::remove_dir_all(&dir.0);

        let (store, report) = BodyStore::prepare(&dir.0, DEFAULT_SEED).unwrap();
        assert!(report.generated);
        assert_eq!(report.dir, dir.0);
        let (_, again) = BodyStore::prepare(&dir.0, DEFAULT_SEED).unwrap();
        assert!(!again.generated, "valid fixture must be reused");

        let bin = summary(DEFAULT_SEED, BINARY_ID);
        let got = store.read(&bin, BINARY_LEN - 100, 1000).unwrap();
        assert_eq!(got.len(), 100, "read is clamped to body length");
        let mut want = vec![0u8; 100];
        binary_bytes(DEFAULT_SEED, BINARY_LEN - 100, &mut want);
        assert_eq!(got, want);

        let txt = summary(DEFAULT_SEED, TEXT_ID);
        let got = store.read(&txt, 65_000, 2_000).unwrap();
        let mut want = vec![0u8; 2_000];
        text_bytes(DEFAULT_SEED, 65_000, &mut want);
        assert_eq!(got, want);

        let small_id = (0..200)
            .find(|&id| {
                let s = summary(DEFAULT_SEED, id);
                id != BINARY_ID && id != TEXT_ID && s.response_len >= 32
            })
            .expect("fixture should include non-empty small bodies");
        let small = summary(DEFAULT_SEED, small_id);
        let got = store.read(&small, 8, 16).unwrap();
        assert_eq!(got, small_body(DEFAULT_SEED, &small)[8..24]);
        assert!(
            store
                .read(&small, small.response_len, 16)
                .unwrap()
                .is_empty()
        );
    }
}
