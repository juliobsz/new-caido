//! M4.2 export: selection, redaction defaults, explicit inclusion, binary and
//! partial bodies, CSV escaping, plan stability under live writes and write
//! failures. All fixtures are synthetic.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::{env, fs, process};

use serde_json::Value;

use super::*;
use crate::project::{
    BodyId, FinishExchange, FinishMessage, HeaderFidelity, HeaderField, LOCK_SUFFIX, NewBody,
    NewRequest, NewResponse, Project, RevisionId, TerminalOutcome, is_user_private, restore_backup,
};

const COOKIE_SECRET: &str = "synthetic-cookie-secret-71c2";
const AUTH_SECRET: &str = "Bearer synthetic-auth-secret-5d9a";
const SET_COOKIE_SECRET: &str = "sid=synthetic-set-cookie-secret-a3f0";
const API_KEY_SECRET: &str = "synthetic-api-key-secret-0be1";
const BINARY_BODY: [u8; 9] = [0x00, 0xff, 0xfe, 0x22, 0x5c, 0x0a, 0x80, 0x00, 0x41];

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = env::temp_dir().join(format!(
            "wb-export-{tag}-{}-{}",
            process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    fn names(&self) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(&self.0)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn header(name: &str, value: &[u8]) -> HeaderField {
    HeaderField {
        name: name.to_string(),
        value: value.to_vec(),
    }
}

fn request(path: &str, headers: Vec<HeaderField>, body: Option<NewBody>) -> NewRequest {
    NewRequest {
        connection_id: None,
        stream_id: None,
        method: "POST".into(),
        authority: "app.example.test:8080".into(),
        path: path.into(),
        protocol_version: "HTTP/1.1".into(),
        headers,
        fidelity: HeaderFidelity::ParsedFields,
        started_at_ms: 1_700_000_000_000,
        body,
    }
}

fn response(headers: Vec<HeaderField>, body: Option<NewBody>) -> NewResponse {
    NewResponse {
        status_code: 200,
        reason_phrase: Some("OK".into()),
        protocol_version: "HTTP/1.1".into(),
        headers,
        fidelity: HeaderFidelity::ParsedFields,
        recorded_at_ms: 1_700_000_000_050,
        body,
    }
}

fn layer() -> NewBody {
    NewBody::new(BodyCaptureLayer::PostTransferPreContentDecode)
}

/// A complete exchange with mixed-case sensitive headers, a binary request
/// body and a text response body.
fn store_complete(project: &mut Project, path: &str) -> ExchangeId {
    let started = project
        .begin_exchange(&request(
            path,
            vec![
                header("Host", b"app.example.test:8080"),
                header("Cookie", COOKIE_SECRET.as_bytes()),
                header("AUTHORIZATION", AUTH_SECRET.as_bytes()),
                header("x-API-key", API_KEY_SECRET.as_bytes()),
                header("X-Raw", &[0x66, 0xff, 0x00]),
                header("Content-Type", b"application/octet-stream"),
            ],
            Some(NewBody {
                expected_len: Some(BINARY_BODY.len() as u64),
                chunk_limit: Some(4),
                ..layer()
            }),
        ))
        .unwrap();
    let body = started.request_body_id.unwrap();
    project.append_body_bytes(body, &BINARY_BODY).unwrap();
    project
        .finish_message(started.request_revision_id, &FinishMessage::complete())
        .unwrap();
    let resp = project
        .begin_response(
            started.exchange_id,
            &response(
                vec![
                    header("set-Cookie", SET_COOKIE_SECRET.as_bytes()),
                    header("Content-Type", b"text/plain"),
                ],
                Some(layer()),
            ),
        )
        .unwrap();
    project
        .append_body_bytes(resp.body_id.unwrap(), b"hello \"export\"")
        .unwrap();
    project
        .finish_message(resp.revision_id, &FinishMessage::complete())
        .unwrap();
    project
        .finish_exchange(
            started.exchange_id,
            &FinishExchange::complete(Some(1_700_000_000_100), Some(100)),
        )
        .unwrap();
    started.exchange_id
}

/// An exchange whose request body is still streaming: 4 of 16 expected bytes.
fn store_partial(project: &mut Project) -> (ExchangeId, BodyId, RevisionId) {
    let started = project
        .begin_exchange(&request(
            "/upload",
            vec![header("Content-Length", b"16")],
            Some(NewBody {
                expected_len: Some(16),
                ..layer()
            }),
        ))
        .unwrap();
    let body = started.request_body_id.unwrap();
    project
        .append_body_bytes(body, &[0x00, 0x01, 0xfe, 0xff])
        .unwrap();
    (started.exchange_id, body, started.request_revision_id)
}

fn new_project(dir: &TempDir) -> Project {
    Project::create(dir.join("export.wbproj")).unwrap()
}

fn selection(project: &Project, ids: &[ExchangeId]) -> ExportSelection {
    ExportSelection::new(project.info().id.clone(), ids.iter().copied())
}

fn parse(plan: &ExportPlan) -> Value {
    serde_json::from_str(plan.text()).expect("export is valid JSON")
}

fn b64(value: &Value) -> Vec<u8> {
    base64::engine::general_purpose::STANDARD
        .decode(value.as_str().unwrap())
        .unwrap()
}

fn find_header<'a>(message: &'a Value, name: &str) -> &'a Value {
    message["headers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|h| h["name"] == name)
        .unwrap_or_else(|| panic!("header {name} listed"))
}

#[test]
fn sensitive_header_detection_ignores_case() {
    for name in [
        "Cookie",
        "COOKIE",
        "set-Cookie",
        "Authorization",
        "proxy-AUTHORIZATION",
        "X-Api-Key",
        "X-Session-Id",
        "X-CSRF-Token",
        " cookie ",
        "apikey",
        "X-ApiKey",
        "api_key",
        "X-API_KEY",
        "x.api.key",
        "X-Auth_Token",
        "set_cookie",
    ] {
        assert!(is_sensitive_header(name), "{name}");
    }
    for name in [
        "Host",
        "Content-Type",
        "Accept",
        "User-Agent",
        "Content-Length",
        "Accept_Encoding",
        "X-Api-Version",
        "X_Request_Id",
        "Cache-Control",
    ] {
        assert!(!is_sensitive_header(name), "{name}");
    }
}

#[test]
fn csv_text_fields_are_quoted_and_formula_safe() {
    assert_eq!(csv_text_field("plain"), "\"plain\"");
    assert_eq!(csv_text_field("a\"b,c"), "\"a\"\"b,c\"");
    assert_eq!(csv_text_field("=1+1"), "\"'=1+1\"");
    assert_eq!(csv_text_field("+1"), "\"'+1\"");
    assert_eq!(csv_text_field("-1"), "\"'-1\"");
    assert_eq!(csv_text_field("@SUM(A1)"), "\"'@SUM(A1)\"");
    assert_eq!(csv_text_field("\tx"), "\"'\tx\"");
    assert_eq!(csv_text_field("\r\nx"), "\"'\r\nx\"");
    assert_eq!(csv_text_field("\u{ff1d}1"), "\"'\u{ff1d}1\"");
    assert_eq!(csv_text_field("/a=b"), "\"/a=b\"");
    assert_eq!(csv_text_field(""), "\"\"");
}

#[test]
fn selection_is_explicit_deduplicated_and_validated() {
    let dir = TempDir::new("selection");
    let mut project = new_project(&dir);
    let a = store_complete(&mut project, "/a");
    let b = store_complete(&mut project, "/b");
    let _unselected = store_complete(&mut project, "/c");
    let reader = project.open_reader().unwrap();

    let sel = selection(&project, &[b, a, b]);
    assert_eq!(sel.ids(), &[a, b]);
    let plan = prepare_export(&reader, &sel, ExportOptions::default()).unwrap();
    assert_eq!(plan.preview().exchange_ids, vec![a, b]);
    let doc = parse(&plan);
    let ids: Vec<i64> = doc["exchanges"]
        .as_array()
        .unwrap()
        .iter()
        .map(|e| e["id"].as_i64().unwrap())
        .collect();
    assert_eq!(ids, vec![a.as_i64(), b.as_i64()]);
    assert_eq!(doc["exchange_count"], 2);
    assert!(!plan.text().contains("\"/c\""));

    assert!(matches!(
        prepare_export(&reader, &selection(&project, &[]), ExportOptions::default()),
        Err(ExportError::EmptySelection)
    ));
    let missing = ExchangeId::from_raw(9_999);
    assert!(matches!(
        prepare_export(&reader, &selection(&project, &[a, missing]), ExportOptions::default()),
        Err(ExportError::ExchangeNotFound { id }) if id == missing
    ));
    let other = TempDir::new("selection-other");
    let other_project = new_project(&other);
    let foreign = ExportSelection::new(other_project.info().id.clone(), [a]);
    assert!(matches!(
        prepare_export(&reader, &foreign, ExportOptions::default()),
        Err(ExportError::ProjectMismatch { .. })
    ));

    // A changed selection or option no longer matches the plan.
    assert!(plan.matches(&sel, ExportOptions::default()));
    assert!(!plan.matches(&selection(&project, &[a]), ExportOptions::default()));
    assert!(!plan.matches(
        &sel,
        ExportOptions {
            include_bodies: true,
            ..ExportOptions::default()
        }
    ));
    assert!(!plan.matches(
        &sel,
        ExportOptions {
            format: TrafficExportFormat::MetadataCsv,
            ..ExportOptions::default()
        }
    ));
}

#[test]
fn defaults_omit_bodies_and_sensitive_header_values() {
    let dir = TempDir::new("defaults");
    let mut project = new_project(&dir);
    let id = store_complete(&mut project, "/login");
    let reader = project.open_reader().unwrap();
    let plan = prepare_export(
        &reader,
        &selection(&project, &[id]),
        ExportOptions::default(),
    )
    .unwrap();

    for secret in [
        COOKIE_SECRET,
        AUTH_SECRET,
        SET_COOKIE_SECRET,
        API_KEY_SECRET,
    ] {
        assert!(!plan.text().contains(secret), "{secret} leaked");
    }
    let doc = parse(&plan);
    assert_eq!(doc["format"], TRAFFIC_EXPORT_FORMAT_ID);
    assert_eq!(doc["format_version"], TRAFFIC_EXPORT_FORMAT_VERSION);
    assert_eq!(doc["options"]["include_bodies"], false);
    assert_eq!(doc["options"]["include_sensitive_headers"], false);
    let exchange = &doc["exchanges"][0];
    let req = &exchange["request"];
    for name in ["Cookie", "AUTHORIZATION", "x-API-key"] {
        let h = find_header(req, name);
        assert_eq!(h["sensitive"], true);
        assert!(h["value"].is_null());
        assert_eq!(h["omitted"], "sensitive_header");
    }
    assert_eq!(
        find_header(req, "Host")["value"],
        serde_json::json!({"encoding": "utf8", "text": "app.example.test:8080"})
    );
    // Non-UTF-8 header bytes use an explicit base64 encoding.
    let raw = &find_header(req, "X-Raw")["value"];
    assert_eq!(raw["encoding"], "base64");
    assert_eq!(b64(&raw["data"]), vec![0x66, 0xff, 0x00]);
    assert!(find_header(&exchange["response"], "set-Cookie")["value"].is_null());

    // Bodies keep their range and completeness but not their bytes.
    let body = &req["body"];
    assert_eq!(
        body["committed_range"],
        serde_json::json!({"start": 0, "end": 9})
    );
    assert_eq!(body["expected_len"], 9);
    assert_eq!(body["completeness"], "complete");
    assert_eq!(body["capture_layer"], "post_transfer_pre_content_decode");
    assert_eq!(body["content"]["omitted"], "bodies_not_selected");
    assert!(body["content"].get("data").is_none());

    // The preview names exactly the omitted headers and bodies.
    let preview = plan.preview();
    let omitted: Vec<(MessageDirection, &str)> = preview
        .omitted_sensitive_headers()
        .map(|h| (h.direction, h.name.as_str()))
        .collect();
    assert_eq!(
        omitted,
        vec![
            (MessageDirection::Request, "Cookie"),
            (MessageDirection::Request, "AUTHORIZATION"),
            (MessageDirection::Request, "x-API-key"),
            (MessageDirection::Response, "set-Cookie"),
        ]
    );
    assert_eq!(preview.included_sensitive_headers().count(), 0);
    assert_eq!(preview.bodies.len(), 2);
    assert!(preview.bodies.iter().all(|b| b.emitted.is_none()));
    assert_eq!(preview.emitted_body_bytes(), 0);
    assert!(
        preview
            .fields
            .iter()
            .any(|f| f == "exchanges[].request.body.content (omitted)")
    );
    assert_eq!(preview.byte_len, plan.bytes().len());
    assert_eq!(preview.sha256, sha256_hex(plan.bytes()));
}

/// API-key headers spelled without the canonical hyphens are still omitted by
/// default and still exported on explicit opt-in; ordinary headers with the
/// same separators keep their values either way.
#[test]
fn api_key_spellings_are_redacted_by_default() {
    let dir = TempDir::new("api-key-spellings");
    let mut project = new_project(&dir);
    let secrets = [
        ("apikey", "synthetic-apikey-secret-1"),
        ("X-ApiKey", "synthetic-x-apikey-secret-2"),
        ("api_key", "synthetic-api_key-secret-3"),
        ("X-API_KEY", "synthetic-x-api_key-secret-4"),
    ];
    let ordinary = [
        ("X-Api-Version", "2"),
        ("Accept_Encoding", "identity"),
        ("X_Request_Id", "synthetic-request-id"),
    ];
    let mut headers: Vec<HeaderField> = secrets
        .iter()
        .map(|(n, v)| header(n, v.as_bytes()))
        .collect();
    headers.extend(ordinary.iter().map(|(n, v)| header(n, v.as_bytes())));
    let started = project
        .begin_exchange(&request("/keys", headers, None))
        .unwrap();
    project
        .finish_message(started.request_revision_id, &FinishMessage::complete())
        .unwrap();
    let id = started.exchange_id;
    let reader = project.open_reader().unwrap();
    let sel = selection(&project, &[id]);

    let plan = prepare_export(&reader, &sel, ExportOptions::default()).unwrap();
    for (_, secret) in secrets {
        assert!(!plan.text().contains(secret), "{secret} leaked by default");
    }
    let omitted: Vec<&str> = plan
        .preview()
        .omitted_sensitive_headers()
        .map(|h| h.name.as_str())
        .collect();
    assert_eq!(omitted, secrets.map(|(n, _)| n));
    let doc = parse(&plan);
    let req = &doc["exchanges"][0]["request"];
    for (name, _) in secrets {
        let h = find_header(req, name);
        assert_eq!(h["sensitive"], true, "{name}");
        assert!(h["value"].is_null(), "{name}");
        assert_eq!(h["omitted"], "sensitive_header");
    }
    for (name, value) in ordinary {
        let h = find_header(req, name);
        assert_eq!(h["sensitive"], false, "{name}");
        assert_eq!(h["value"]["text"], value, "{name}");
    }

    let included = prepare_export(
        &reader,
        &sel,
        ExportOptions {
            include_sensitive_headers: true,
            ..ExportOptions::default()
        },
    )
    .unwrap();
    assert_eq!(included.preview().included_sensitive_headers().count(), 4);
    let doc = parse(&included);
    let req = &doc["exchanges"][0]["request"];
    for (name, secret) in secrets {
        assert_eq!(find_header(req, name)["value"]["text"], secret, "{name}");
    }
    for (name, value) in ordinary {
        assert_eq!(find_header(req, name)["value"]["text"], value, "{name}");
    }
}

#[test]
fn explicit_inclusion_emits_exact_binary_bytes_and_secrets() {
    let dir = TempDir::new("include");
    let mut project = new_project(&dir);
    let id = store_complete(&mut project, "/login");
    let reader = project.open_reader().unwrap();
    let options = ExportOptions {
        format: TrafficExportFormat::Json,
        include_bodies: true,
        include_sensitive_headers: true,
    };
    let plan = prepare_export(&reader, &selection(&project, &[id]), options).unwrap();
    let doc = parse(&plan);
    let req = &doc["exchanges"][0]["request"];
    assert_eq!(find_header(req, "Cookie")["value"]["text"], COOKIE_SECRET);
    assert_eq!(find_header(req, "Cookie")["sensitive"], true);
    let content = &req["body"]["content"];
    assert_eq!(content["encoding"], "base64");
    assert_eq!(content["range"], serde_json::json!({"start": 0, "end": 9}));
    assert_eq!(b64(&content["data"]), BINARY_BODY.to_vec());
    let resp_content = &doc["exchanges"][0]["response"]["body"]["content"];
    assert_eq!(b64(&resp_content["data"]), b"hello \"export\"".to_vec());

    let preview = plan.preview();
    assert_eq!(preview.included_sensitive_headers().count(), 4);
    assert_eq!(preview.omitted_sensitive_headers().count(), 0);
    assert_eq!(preview.emitted_body_bytes(), 9 + 14);
    assert_eq!(preview.bodies[0].emitted, Some(0..9));
}

#[test]
fn partial_bodies_report_committed_range_and_completeness() {
    let dir = TempDir::new("partial");
    let mut project = new_project(&dir);
    let (id, _, _) = store_partial(&mut project);
    let reader = project.open_reader().unwrap();
    let options = ExportOptions {
        include_bodies: true,
        ..ExportOptions::default()
    };
    let plan = prepare_export(&reader, &selection(&project, &[id]), options).unwrap();
    let doc = parse(&plan);
    let exchange = &doc["exchanges"][0];
    assert_eq!(exchange["state"], "active");
    assert!(exchange["response"].is_null());
    let body = &exchange["request"]["body"];
    assert_eq!(body["completeness"], "in_progress");
    assert_eq!(body["expected_len"], 16);
    assert_eq!(body["committed_range"]["end"], 4);
    assert_eq!(b64(&body["content"]["data"]), vec![0x00, 0x01, 0xfe, 0xff]);
    let partial: Vec<_> = plan.preview().partial_bodies().collect();
    assert_eq!(partial.len(), 1);
    assert_eq!(partial[0].committed_len, 4);
    assert_eq!(partial[0].expected_len, Some(16));
}

#[test]
fn plan_is_unchanged_by_live_writes_after_preview() {
    let dir = TempDir::new("live");
    let mut project = new_project(&dir);
    let done = store_complete(&mut project, "/done");
    let (active, body, revision) = store_partial(&mut project);
    let reader = project.open_reader().unwrap();
    let options = ExportOptions {
        include_bodies: true,
        ..ExportOptions::default()
    };
    let sel = selection(&project, &[done, active]);
    let plan = prepare_export(&reader, &sel, options).unwrap();
    let previewed = plan.text().to_string();

    // Capture keeps going: more body bytes, completion, a response and a new
    // exchange all commit after the preview.
    project.append_body_bytes(body, &[0xaa; 12]).unwrap();
    project
        .finish_message(revision, &FinishMessage::complete())
        .unwrap();
    project
        .begin_response(active, &response(vec![], None))
        .unwrap();
    let later = store_complete(&mut project, "/later");

    let out = dir.join("live.json");
    let receipt = plan.write_to(&out).unwrap();
    let written = fs::read(&out).unwrap();
    assert_eq!(written, previewed.as_bytes());
    assert_eq!(receipt.sha256, plan.preview().sha256);
    assert_eq!(receipt.byte_len, written.len());
    assert_eq!(receipt.exchange_count, 2);
    let doc: Value = serde_json::from_slice(&written).unwrap();
    let exchange = &doc["exchanges"][1];
    assert_eq!(exchange["id"], active.as_i64());
    assert_eq!(exchange["request"]["body"]["committed_range"]["end"], 4);
    assert_eq!(exchange["request"]["body"]["completeness"], "in_progress");
    assert!(exchange["response"].is_null());
    assert!(!String::from_utf8(written).unwrap().contains("/later"));

    // A fresh preview of the same selection sees the new committed state but
    // still only the selected IDs.
    let fresh = prepare_export(&reader, &sel, options).unwrap();
    assert_eq!(fresh.preview().exchange_ids, vec![done, active]);
    let doc = parse(&fresh);
    assert_eq!(
        doc["exchanges"][1]["request"]["body"]["committed_range"]["end"],
        16
    );
    assert_eq!(
        doc["exchanges"][1]["request"]["body"]["completeness"],
        "complete"
    );
    assert!(!fresh.preview().exchange_ids.contains(&later));
}

/// Minimal RFC 4180 reader for verifying the emitted CSV independently.
fn parse_csv(text: &str) -> Vec<Vec<String>> {
    let mut rows = Vec::new();
    let mut row = Vec::new();
    let mut field = String::new();
    let mut chars = text.chars().peekable();
    let mut quoted = false;
    while let Some(c) = chars.next() {
        if quoted {
            if c == '"' {
                if chars.peek() == Some(&'"') {
                    chars.next();
                    field.push('"');
                } else {
                    quoted = false;
                }
            } else {
                field.push(c);
            }
            continue;
        }
        match c {
            '"' => quoted = true,
            ',' => row.push(std::mem::take(&mut field)),
            '\r' => {
                assert_eq!(chars.next(), Some('\n'), "CRLF record separator");
                row.push(std::mem::take(&mut field));
                rows.push(std::mem::take(&mut row));
            }
            c => field.push(c),
        }
    }
    assert!(field.is_empty() && row.is_empty(), "trailing CRLF");
    rows
}

#[test]
fn csv_contains_only_metadata_with_safe_escaping() {
    let dir = TempDir::new("csv");
    let mut project = new_project(&dir);
    let paths = [
        "=HYPERLINK(\"http://x.test\",\"y\")",
        "+SUM(1,2)",
        "-2+3",
        "@cmd",
        "\t=1",
        "/q?a=\"1\",b=2\r\nnext",
        "/plain",
    ];
    let ids: Vec<ExchangeId> = paths
        .iter()
        .map(|p| store_complete(&mut project, p))
        .collect();
    let (partial, _, _) = store_partial(&mut project);
    let mut all = ids.clone();
    all.push(partial);
    let reader = project.open_reader().unwrap();
    let options = ExportOptions {
        format: TrafficExportFormat::MetadataCsv,
        include_bodies: true,
        include_sensitive_headers: true,
    };
    let plan = prepare_export(&reader, &selection(&project, &all), options).unwrap();
    let preview = plan.preview();
    assert_eq!(preview.requested, options);
    assert!(!preview.effective.include_bodies);
    assert!(!preview.effective.include_sensitive_headers);
    assert!(preview.headers.is_empty());
    assert!(preview.bodies.iter().all(|b| b.emitted.is_none()));
    assert_eq!(preview.fields, CSV_COLUMNS.map(str::to_string).to_vec());
    for secret in [
        COOKIE_SECRET,
        AUTH_SECRET,
        SET_COOKIE_SECRET,
        API_KEY_SECRET,
    ] {
        assert!(!plan.text().contains(secret));
    }
    assert!(!plan.text().contains("hello"));

    let rows = parse_csv(plan.text());
    assert_eq!(rows[0], CSV_COLUMNS.map(str::to_string).to_vec());
    assert_eq!(rows.len(), all.len() + 1);
    for (row, path) in rows[1..].iter().zip(paths) {
        assert_eq!(row.len(), CSV_COLUMNS.len());
        let risky = path.starts_with(['=', '+', '-', '@', '\t']);
        let expected = if risky {
            format!("'{path}")
        } else {
            path.to_string()
        };
        assert_eq!(row[4], expected, "path column");
        assert_eq!(row[3], "app.example.test:8080");
        assert_eq!(row[13], "9");
        assert_eq!(row[15], "complete");
    }
    let last = rows.last().unwrap();
    assert_eq!(last[0], partial.as_i64().to_string());
    assert_eq!(last[6], "active");
    assert_eq!(last[12], "false");
    assert_eq!(last[13], "4");
    assert_eq!(last[14], "16");
    assert_eq!(last[15], "in_progress");
    assert_eq!(last[16], "");
}

#[test]
fn write_failures_leave_destination_and_source_unchanged() {
    let dir = TempDir::new("write");
    let mut project = new_project(&dir);
    let id = store_complete(&mut project, "/w");
    let before = project.read_exchange(id).unwrap();
    let reader = project.open_reader().unwrap();
    let mut plan = prepare_export(
        &reader,
        &selection(&project, &[id]),
        ExportOptions {
            include_bodies: true,
            ..ExportOptions::default()
        },
    )
    .unwrap();

    let names_before = dir.names();
    // A folder, a missing parent and the project's own files are refused.
    fs::create_dir(dir.join("folder")).unwrap();
    let names_before_with_folder = dir.names();
    assert!(matches!(
        plan.write_to(dir.join("folder")),
        Err(ExportError::InvalidDestination { .. })
    ));
    assert!(matches!(
        plan.write_to(dir.join("missing").join("x.json")),
        Err(ExportError::InvalidDestination { .. })
    ));
    let db = project.info().path.clone();
    for target in [
        db.clone(),
        with_suffix(&db, "-wal"),
        with_suffix(&db, LOCK_SUFFIX),
    ] {
        assert!(
            matches!(
                plan.write_to(&target),
                Err(ExportError::InvalidDestination { .. })
            ),
            "{}",
            target.display()
        );
    }
    assert!(
        names_before
            .iter()
            .all(|n| names_before_with_folder.contains(n))
    );

    // An interrupted write keeps an existing file and removes its temp file.
    let out = dir.join("existing.json");
    fs::write(&out, b"previous export").unwrap();
    let names = dir.names();
    plan.fail_write_after_for_test(10);
    let err = plan.write_to(&out).unwrap_err();
    assert!(matches!(err, ExportError::Write { .. }), "{err}");
    assert_eq!(fs::read(&out).unwrap(), b"previous export");
    assert_eq!(dir.names(), names);

    // The same plan then succeeds, replacing the file with private bytes.
    plan.fail_write_after = None;
    plan.write_to(&out).unwrap();
    assert_eq!(fs::read(&out).unwrap(), plan.bytes());
    assert!(is_user_private(&out).unwrap());
    assert_eq!(dir.names(), names);

    // The source evidence is untouched.
    assert_eq!(project.read_exchange(id).unwrap(), before);
    let body = before.request.body.unwrap();
    assert_eq!(
        project.read_body_range(body.id, 0, 64).unwrap().bytes,
        BINARY_BODY.to_vec()
    );
}

/// A crashed project whose committed exchanges are still only in its WAL:
/// a disposable byte copy of a live project's database and `-wal`, plus a
/// foreign writer lock. Exports aimed at any of its files, in any letter
/// case, or at a name with companions beside it are refused, every file stays
/// byte-identical, and reopening the copy still recovers all three
/// exchanges.
#[test]
fn crashed_project_companions_and_foreign_locks_are_never_overwritten() {
    let dir = TempDir::new("crashed");
    let mut source = new_project(&dir);
    let first = store_complete(&mut source, "/one");
    store_complete(&mut source, "/two");
    store_complete(&mut source, "/three");
    let source_path = source.info().path.clone();
    let source_wal = with_suffix(&source_path, "-wal");
    assert!(
        fs::metadata(&source_wal).unwrap().len() > 0,
        "commits are in the WAL"
    );

    // Crash state: the files as they are while the writer still holds them.
    let crashed_dir = TempDir::new("crashed-copy");
    let crashed = crashed_dir.join("crashed.wbproj");
    fs::copy(&source_path, &crashed).unwrap();
    fs::copy(&source_wal, with_suffix(&crashed, "-wal")).unwrap();
    let foreign = crashed_dir.join("held.wbproj");
    fs::write(with_suffix(&foreign, LOCK_SUFFIX), b"").unwrap();
    let beside = crashed_dir.join("report.json");
    fs::write(with_suffix(&beside, "-journal"), b"synthetic journal").unwrap();

    let reader = source.open_reader().unwrap();
    let plan = prepare_export(
        &reader,
        &selection(&source, &[first]),
        ExportOptions::default(),
    )
    .unwrap();
    let snapshot = |dir: &TempDir| -> Vec<(String, Vec<u8>)> {
        dir.names()
            .into_iter()
            .map(|name| {
                let bytes = fs::read(dir.join(&name)).unwrap();
                (name, bytes)
            })
            .collect()
    };
    let before = snapshot(&crashed_dir);

    let mut targets = vec![
        crashed.clone(),
        with_suffix(&crashed, "-wal"),
        with_suffix(&crashed, "-WAL"),
        with_suffix(&crashed, "-shm"),
        with_suffix(&crashed, "-journal"),
        with_suffix(&crashed, ".LOCK"),
        with_suffix(&foreign, LOCK_SUFFIX),
        foreign.clone(),
        beside.clone(),
        crashed_dir.join("fresh.wbproj-wal"),
    ];
    if cfg!(windows) {
        targets.push(crashed_dir.join("CRASHED.WBPROJ-wal"));
    }
    for target in &targets {
        let err = plan.write_to(target).unwrap_err();
        assert!(
            matches!(err, ExportError::InvalidDestination { .. }),
            "{}: {err}",
            target.display()
        );
    }
    assert_eq!(
        snapshot(&crashed_dir),
        before,
        "no file changed or appeared"
    );

    drop(reader);
    drop(source);
    let recovered = Project::open(&crashed).unwrap();
    assert_eq!(recovered.exchange_count().unwrap(), 3);
}

/// A destination that is absent when checked is published without replacing:
/// a project created, a backup restored or any file written at that name
/// after the check keeps it, the export fails, and no temporary file remains.
#[test]
fn files_created_at_an_absent_destination_after_the_check_keep_the_name() {
    let dir = TempDir::new("race-absent");
    let mut project = new_project(&dir);
    let id = store_complete(&mut project, "/race");
    let backup = dir.join("source-backup.wbproj");
    project.open_reader().unwrap().backup_to(&backup).unwrap();
    let reader = project.open_reader().unwrap();
    let plan = prepare_export(
        &reader,
        &selection(&project, &[id]),
        ExportOptions::default(),
    )
    .unwrap();

    type Claim = fn(&Path, &Path);
    let claims: [(&str, Claim); 3] = [
        ("created", |target, _| {
            let mut created = Project::create(target).unwrap();
            store_complete(&mut created, "/winner");
            created.close().unwrap();
        }),
        ("restored", |target, backup| {
            restore_backup(backup, target).unwrap()
        }),
        ("ordinary", |target, _| {
            fs::write(target, b"winner").unwrap()
        }),
    ];
    for (label, claim) in claims {
        let target = dir.join(&format!("claimed-{label}.wbproj"));
        let mut racing = plan.clone();
        let backup = backup.clone();
        racing.before_publish_for_test(move |target| claim(target, &backup));
        let err = racing.write_to(&target).unwrap_err();
        assert!(
            matches!(&err, ExportError::Write { reason, .. } if reason.contains("was left unchanged")),
            "{label}: {err}"
        );
        let winner = fs::read(&target).unwrap();
        assert_ne!(winner, plan.bytes(), "{label}: export replaced the winner");
        assert!(
            !dir.names().iter().any(|n| n.contains(".export-")),
            "{label}: no temporary file remains"
        );
        if label == "ordinary" {
            assert_eq!(winner, b"winner");
        } else {
            let reopened = Project::open(&target).unwrap();
            assert_eq!(reopened.exchange_count().unwrap(), 1, "{label}");
        }
    }
}

/// An existing ordinary file the user chose to replace is checked again just
/// before the rename: if it became a project in the meantime it is kept, and
/// otherwise the intentional replacement still happens.
#[test]
fn an_existing_file_is_rechecked_before_replacement() {
    let dir = TempDir::new("race-existing");
    let mut project = new_project(&dir);
    let id = store_complete(&mut project, "/race");
    let backup = dir.join("source-backup.wbproj");
    project.open_reader().unwrap().backup_to(&backup).unwrap();
    let reader = project.open_reader().unwrap();
    let plan = prepare_export(
        &reader,
        &selection(&project, &[id]),
        ExportOptions::default(),
    )
    .unwrap();

    let target = dir.join("report.json");
    fs::write(&target, b"old report").unwrap();
    let mut racing = plan.clone();
    let project_bytes = fs::read(&backup).unwrap();
    racing.before_publish_for_test(move |target| fs::write(target, &project_bytes).unwrap());
    let names_before = dir.names();
    let err = racing.write_to(&target).unwrap_err();
    assert!(
        matches!(&err, ExportError::InvalidDestination { reason, .. } if reason.contains("project or backup")),
        "{err}"
    );
    assert_eq!(fs::read(&target).unwrap(), fs::read(&backup).unwrap());
    assert_eq!(dir.names(), names_before, "no temporary file remains");

    let ordinary = dir.join("ordinary.json");
    fs::write(&ordinary, b"old report").unwrap();
    plan.write_to(&ordinary).unwrap();
    assert_eq!(fs::read(&ordinary).unwrap(), plan.bytes());
}

/// Another project, such as a backup, is never overwritten by an export,
/// while an ordinary existing file still can be.
#[test]
fn export_refuses_to_overwrite_another_project_or_backup() {
    let dir = TempDir::new("other-project");
    let mut project = new_project(&dir);
    let id = store_complete(&mut project, "/b");
    let backup = dir.join("backup.wbproj");
    project.open_reader().unwrap().backup_to(&backup).unwrap();
    let other = dir.join("other.wbproj");
    Project::create(&other).unwrap().close().unwrap();
    let reader = project.open_reader().unwrap();
    let plan = prepare_export(
        &reader,
        &selection(&project, &[id]),
        ExportOptions::default(),
    )
    .unwrap();
    for target in [&backup, &other] {
        let before = fs::read(target).unwrap();
        let err = plan.write_to(target).unwrap_err();
        assert!(
            matches!(&err, ExportError::InvalidDestination { reason, .. } if reason.contains("project or backup")),
            "{err}"
        );
        assert_eq!(fs::read(target).unwrap(), before);
    }
    let ordinary = dir.join("ordinary.json");
    fs::write(&ordinary, b"not a project").unwrap();
    plan.write_to(&ordinary).unwrap();
    assert_eq!(fs::read(&ordinary).unwrap(), plan.bytes());
}

#[test]
fn oversized_body_inclusion_is_refused_before_reading() {
    let dir = TempDir::new("large");
    let mut project = new_project(&dir);
    let started = project
        .begin_exchange(&request(
            "/big",
            vec![],
            Some(NewBody {
                chunk_limit: Some(crate::project::MAX_BODY_CHUNK_SIZE),
                ..layer()
            }),
        ))
        .unwrap();
    let body = started.request_body_id.unwrap();
    let block = vec![0x5a; 8 * 1024 * 1024];
    for _ in 0..(MAX_EXPORT_BODY_BYTES / block.len() as u64 + 1) {
        project.append_body_bytes(body, &block).unwrap();
    }
    project
        .finish_message(
            started.request_revision_id,
            &FinishMessage {
                outcome: TerminalOutcome::Truncated,
                error_category: None,
                reason: Some("synthetic".into()),
            },
        )
        .unwrap();
    let reader = project.open_reader().unwrap();
    let sel = selection(&project, &[started.exchange_id]);
    let err = prepare_export(
        &reader,
        &sel,
        ExportOptions {
            include_bodies: true,
            ..ExportOptions::default()
        },
    )
    .unwrap_err();
    assert!(matches!(err, ExportError::BodiesTooLarge { .. }), "{err}");
    let before = reader.read_stats().body_range_reads;
    // Without bodies the same selection exports metadata.
    let plan = prepare_export(&reader, &sel, ExportOptions::default()).unwrap();
    assert_eq!(reader.read_stats().body_range_reads, before);
    assert_eq!(
        parse(&plan)["exchanges"][0]["request"]["body"]["completeness"],
        "truncated"
    );
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}
