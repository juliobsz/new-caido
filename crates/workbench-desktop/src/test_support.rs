//! Fixture projects shared by the shell tests and the screenshot harness.

use std::path::PathBuf;

use std::sync::Arc;
use workbench_core::fixture::{self, DEFAULT_SEED, StoreOptions};
use workbench_core::{
    Annotation, AnnotationColor, BodyCaptureLayer, FinishExchange, FinishMessage, HeaderFidelity,
    HeaderField, MemoryCredentialStore, NewBody, NewRequest, NewResponse, Project, ScopeKind,
    WorkbenchCore,
};

/// A stored project in its own temporary directory, removed on drop.
pub struct Fixture {
    pub dir: PathBuf,
    pub path: PathBuf,
}

impl Fixture {
    /// An empty directory for a project that does not exist yet.
    pub fn empty(name: &str) -> Self {
        let dir = std::env::temp_dir().join(format!(
            "workbench-desktop-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("history.wbproj");
        Self { dir, path }
    }

    /// `rows` synthetic fixture exchanges followed by the demo exchanges.
    pub fn new(name: &str, rows: u64) -> Self {
        let this = Self::empty(name);
        let mut project = Project::create(&this.path).unwrap();
        fixture::store_history(
            &mut project,
            &StoreOptions {
                seed: DEFAULT_SEED,
                rows,
                large_bodies: false,
                leave_last_active: false,
            },
        )
        .unwrap();
        store_demo_exchanges(&mut project);
        project.close().unwrap();
        this
    }

    /// Like [`Fixture::new`], with an annotation and scope rules for the
    /// screenshots (macOS only, like the screenshot harness).
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub fn decorated(name: &str, rows: u64) -> Self {
        let this = Self::new(name, rows);
        let mut core = WorkbenchCore::with_credential_store(Arc::new(MemoryCredentialStore::new()));
        let info = core.open_project(&this.path).unwrap();
        let ids: Vec<_> = core
            .list_exchanges(workbench_core::ListOrder::Descending, Some(6), None)
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect();
        let notes = [
            (AnnotationColor::Red, "Session token in query string"),
            (AnnotationColor::Green, "Login works with test account"),
            (AnnotationColor::Yellow, "Check CSP header"),
        ];
        for (id, (color, note)) in ids.iter().step_by(2).zip(notes) {
            core.save_annotation(
                &info.id,
                *id,
                Annotation {
                    note: note.to_string(),
                    color: Some(color),
                },
            )
            .unwrap();
        }
        for (kind, pattern) in [
            (ScopeKind::In, "shop.example.test"),
            (ScopeKind::In, "api.fixture.test"),
            (ScopeKind::Out, "cdn.fixture.test"),
        ] {
            core.add_scope_rule(&info.id, kind, pattern).unwrap();
        }
        core.close_project().unwrap();
        this
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// Method, host, path, request headers and body, status, response headers and body.
type Demo<'a> = (
    &'a str,
    &'a str,
    &'a str,
    &'a [(&'a str, &'a str)],
    &'a [u8],
    u16,
    &'a [(&'a str, &'a str)],
    &'a [u8],
);

/// Realistic exchanges with JSON, HTML, JavaScript and CSS bodies.
pub fn store_demo_exchanges(project: &mut Project) {
    let now = 1_766_050_000_000i64;
    let demo: [Demo; 5] = [
        (
            "GET",
            "shop.example.test",
            "/",
            &[("Accept", "text/html")],
            b"",
            200,
            &[("Content-Type", "text/html; charset=utf-8"), ("Server", "nginx")],
            b"<!DOCTYPE html><html><head><title>Example Shop</title><link rel=\"stylesheet\" href=\"/static/app.css\"></head><body><header><h1>Example Shop</h1><nav><a href=\"/products\">Products</a><a href=\"/cart\">Cart</a></nav></header><main><p>Welcome back!</p></main><script src=\"/static/app.js\"></script></body></html>",
        ),
        (
            "GET",
            "shop.example.test",
            "/static/app.css",
            &[("Accept", "text/css")],
            b"",
            200,
            &[("Content-Type", "text/css")],
            b"body { font-family: system-ui; margin: 0; }\nheader { display: flex; gap: 1rem; }\n",
        ),
        (
            "GET",
            "shop.example.test",
            "/static/app.js",
            &[("Accept", "*/*")],
            b"",
            200,
            &[("Content-Type", "application/javascript")],
            b"const cart = [];\nfunction add(id) { cart.push(id); render(); }\n",
        ),
        (
            "POST",
            "shop.example.test",
            "/api/login",
            &[
                ("Content-Type", "application/json"),
                ("Accept", "application/json"),
                ("Origin", "https://shop.example.test"),
            ],
            br#"{"username":"alice@example.test","password":"correct horse battery staple","remember":true}"#,
            200,
            &[
                ("Content-Type", "application/json"),
                ("Set-Cookie", "session=7f3a9c2e; HttpOnly; Secure; SameSite=Lax"),
                ("Cache-Control", "no-store"),
            ],
            br#"{"user":{"id":42,"name":"Alice","roles":["customer","beta"]},"token":"eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiI0MiJ9.c2lnbmF0dXJl","expires_in":3600,"features":{"wishlist":true,"checkout_v2":false}}"#,
        ),
        (
            "GET",
            "shop.example.test",
            "/api/products?category=books&page=2",
            &[("Accept", "application/json"), ("Authorization", "Bearer eyJhbGciOiJIUzI1NiJ9")],
            b"",
            200,
            &[("Content-Type", "application/json")],
            br#"{"page":2,"items":[{"id":"bk-101","title":"Rust in Action","price":39.99,"stock":12},{"id":"bk-102","title":"HTTP: The Definitive Guide","price":44.5,"stock":0}],"next":"/api/products?category=books&page=3"}"#,
        ),
    ];
    for (ix, (method, host, path, req_headers, req_body, status, resp_headers, resp_body)) in
        demo.iter().enumerate()
    {
        let started_at_ms = now + ix as i64 * 1_250;
        let mut headers = vec![HeaderField::text("Host", *host)];
        headers.push(HeaderField::text(
            "User-Agent",
            "Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0) Firefox/133.0",
        ));
        headers.extend(req_headers.iter().map(|(n, v)| HeaderField::text(*n, *v)));
        if !req_body.is_empty() {
            headers.push(HeaderField::text(
                "Content-Length",
                req_body.len().to_string(),
            ));
        }
        let started = project
            .begin_exchange(&NewRequest {
                connection_id: None,
                stream_id: None,
                method: method.to_string(),
                authority: format!("{host}:443"),
                path: path.to_string(),
                protocol_version: "HTTP/1.1".to_string(),
                headers,
                fidelity: HeaderFidelity::ParsedFields,
                started_at_ms,
                body: (!req_body.is_empty()).then_some(NewBody {
                    capture_layer: BodyCaptureLayer::SyntheticUnframed,
                    expected_len: Some(req_body.len() as u64),
                    chunk_limit: None,
                }),
            })
            .unwrap();
        if let Some(body_id) = started.request_body_id {
            project.append_body_bytes(body_id, req_body).unwrap();
        }
        project
            .finish_message(started.request_revision_id, &FinishMessage::complete())
            .unwrap();
        let mut headers: Vec<HeaderField> = resp_headers
            .iter()
            .map(|(n, v)| HeaderField::text(*n, *v))
            .collect();
        headers.push(HeaderField::text(
            "Content-Length",
            resp_body.len().to_string(),
        ));
        let response = project
            .begin_response(
                started.exchange_id,
                &NewResponse {
                    status_code: *status,
                    reason_phrase: Some("OK".to_string()),
                    protocol_version: "HTTP/1.1".to_string(),
                    headers,
                    fidelity: HeaderFidelity::ParsedFields,
                    recorded_at_ms: started_at_ms + 40,
                    body: Some(NewBody {
                        capture_layer: BodyCaptureLayer::SyntheticUnframed,
                        expected_len: Some(resp_body.len() as u64),
                        chunk_limit: None,
                    }),
                },
            )
            .unwrap();
        if let Some(body_id) = response.body_id {
            project.append_body_bytes(body_id, resp_body).unwrap();
        }
        project
            .finish_message(response.revision_id, &FinishMessage::complete())
            .unwrap();
        project
            .finish_exchange(
                started.exchange_id,
                &FinishExchange::complete(Some(started_at_ms + 87), Some(87 + ix as u64 * 13)),
            )
            .unwrap();
    }
}

impl Fixture {
    /// Give the two newest demo requests distinct provenance for source filters.
    pub fn with_sources(self) -> Self {
        let db = rusqlite::Connection::open(&self.path).unwrap();
        db.execute_batch("UPDATE exchanges SET source='replay' WHERE seq=(SELECT max(seq) FROM exchanges)-1;
                          UPDATE exchanges SET source='plugin' WHERE seq=(SELECT max(seq) FROM exchanges)-2;").unwrap();
        self
    }
}
