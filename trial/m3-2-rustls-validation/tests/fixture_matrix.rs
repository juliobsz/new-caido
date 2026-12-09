//! M3.2 trial evidence: ordinary rustls client validation against the owned
//! loopback origin matrix from `trial/m3-2-tls-validation` (commit 7b9e2cc).
//!
//! Requires Python 3.10+ (`M32_PYTHON`, default `python`) and the `openssl` CLI on PATH.
//! Set `M32_EVIDENCE_DIR` to write sanitized JSON evidence per TLS version.

use std::io::{BufRead, BufReader, Write};
use std::net::{IpAddr, Ipv4Addr, SocketAddr, TcpListener};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use m32_rustls_validation::rustls::pki_types::ServerName;
use m32_rustls_validation::rustls::{self, CertificateError};
use m32_rustls_validation::{Bounds, Category, ProbeError, client_config, explicit_roots, probe};
use serde_json::{Value, json};

const READY_TIMEOUT: Duration = Duration::from_secs(90);
const STATS_TIMEOUT: Duration = Duration::from_secs(5);
const SERVER_SETTLE: Duration = Duration::from_secs(3);
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);
const PROBE_BOUND: Duration = Duration::from_secs(5);

struct Fixture {
    child: Child,
    stdin: Option<ChildStdin>,
    lines: Receiver<String>,
    manifest: Value,
}

impl Fixture {
    fn start(tls_version: &str) -> Self {
        let python = std::env::var("M32_PYTHON").unwrap_or_else(|_| "python".into());
        let script = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("serve_with_stats.py");
        let mut child = Command::new(python)
            .arg("-I")
            .arg(&script)
            .arg(tls_version)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .expect("spawn fixture (set M32_PYTHON)");
        let stdout = child.stdout.take().unwrap();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let stdin = child.stdin.take();
        let mut fx = Fixture {
            child,
            stdin,
            lines: rx,
            manifest: Value::Null,
        };
        let ready: Value = serde_json::from_str(
            &fx.lines
                .recv_timeout(READY_TIMEOUT)
                .expect("fixture ready line"),
        )
        .unwrap();
        assert_eq!(ready["ready"], true);
        fx.manifest = ready["manifest"].clone();
        fx
    }

    fn origin(&self, name: &str) -> &Value {
        &self.manifest["origins"][name]
    }

    fn addr(&self, name: &str) -> SocketAddr {
        let port = self.origin(name)["port"].as_u64().unwrap() as u16;
        SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), port)
    }

    fn stats(&mut self, name: &str) -> (u64, u64, u64) {
        let stdin = self.stdin.as_mut().unwrap();
        stdin.write_all(b"stats\n").unwrap();
        stdin.flush().unwrap();
        let v: Value =
            serde_json::from_str(&self.lines.recv_timeout(STATS_TIMEOUT).expect("stats line"))
                .unwrap();
        let s = &v["stats"][name];
        (
            s["handshakes_ok"].as_u64().unwrap(),
            s["handshakes_failed"].as_u64().unwrap(),
            s["requests_received"].as_u64().unwrap(),
        )
    }

    /// Shut the fixture down; returns how long it took (must be bounded).
    fn stop(mut self) -> Duration {
        let start = Instant::now();
        if let Some(mut stdin) = self.stdin.take() {
            let _ = stdin.write_all(b"quit\n");
        }
        loop {
            if let Some(status) = self.child.try_wait().unwrap() {
                assert!(status.success(), "fixture exit status {status}");
                return start.elapsed();
            }
            if start.elapsed() > SHUTDOWN_TIMEOUT {
                let _ = self.child.kill();
                panic!("fixture did not stop within {SHUTDOWN_TIMEOUT:?}");
            }
            thread::sleep(Duration::from_millis(20));
        }
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        if self.stdin.is_some() {
            self.stdin.take();
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Expect {
    Accept,
    UnknownIssuer,
    WrongName,
    Expired,
}

/// Exact typed variant, as a fixed string for evidence (no payload).
fn variant(err: &ProbeError) -> &'static str {
    match err {
        ProbeError::Tls(rustls::Error::InvalidCertificate(c)) => match c {
            CertificateError::UnknownIssuer => "InvalidCertificate(UnknownIssuer)",
            CertificateError::NotValidForName => "InvalidCertificate(NotValidForName)",
            CertificateError::NotValidForNameContext { .. } => {
                "InvalidCertificate(NotValidForNameContext)"
            }
            CertificateError::Expired => "InvalidCertificate(Expired)",
            CertificateError::ExpiredContext { .. } => "InvalidCertificate(ExpiredContext)",
            _ => "InvalidCertificate(other)",
        },
        ProbeError::Tls(_) => "Tls(other)",
        ProbeError::Io(_) => "Io",
        ProbeError::Deadline => "Deadline",
        ProbeError::Http => "Http",
    }
}

fn sha256_colon(der: &[u8]) -> String {
    let d = ring::digest::digest(&ring::digest::SHA256, der);
    d.as_ref()
        .iter()
        .map(|b| format!("{b:02X}"))
        .collect::<Vec<_>>()
        .join(":")
}

fn run_matrix(
    tls_version: &str,
    versions: &[&'static rustls::SupportedProtocolVersion],
    expected_protocol: rustls::ProtocolVersion,
) {
    let mut fx = Fixture::start(tls_version);
    let ca_path = fx.manifest["trusted_ca_pem_path"]
        .as_str()
        .unwrap()
        .to_string();
    let ca_pem = std::fs::read(&ca_path).expect("read explicit fixture root");
    let roots = explicit_roots(&ca_pem).unwrap();
    assert_eq!(roots.len(), 1, "exactly one explicitly trusted root");
    let config = client_config(roots, versions);
    let bounds = Bounds::default();

    let dns = || ServerName::try_from("localhost").unwrap();
    let ip = || ServerName::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST).into());

    let cases: Vec<(&str, &str, ServerName<'static>, &str, Expect)> = vec![
        ("correct_dns", "valid", dns(), "localhost", Expect::Accept),
        ("correct_ip", "valid", ip(), "127.0.0.1", Expect::Accept),
        (
            "wrong_dns",
            "wrong_hostname",
            dns(),
            "localhost",
            Expect::WrongName,
        ),
        (
            "wrong_ip",
            "wrong_hostname",
            ip(),
            "127.0.0.1",
            Expect::WrongName,
        ),
        (
            "unknown_issuer",
            "unknown_ca",
            dns(),
            "localhost",
            Expect::UnknownIssuer,
        ),
        ("expired", "expired", dns(), "localhost", Expect::Expired),
    ];

    // Tokens that must never appear in a diagnostic category or Display string.
    let nonce = fx.manifest["nonce"].as_str().unwrap().to_string();
    let mut forbidden: Vec<String> = vec![
        "localhost".into(),
        "127.0.0.1".into(),
        "wrong-host".into(),
        "/m32".into(),
        nonce.clone(),
        ca_path.clone(),
    ];
    for name in ["valid", "unknown_ca", "wrong_hostname", "expired"] {
        forbidden.push(fx.origin(name)["port"].to_string());
        forbidden.push(fx.origin(name)["cert_sha256"].as_str().unwrap().to_string());
    }

    let mut records = Vec::new();
    for (id, origin, server_name, host, expect) in cases {
        let before = fx.stats(origin);
        let path = fx.origin(origin)["expected_path"]
            .as_str()
            .unwrap()
            .to_string();
        let report = probe(
            config.clone(),
            fx.addr(origin),
            server_name,
            host,
            &path,
            bounds,
        );
        assert!(
            report.elapsed < PROBE_BOUND,
            "{id}: probe took {:?}",
            report.elapsed
        );

        // Server-side deltas; wait (bounded) for the origin to record its side.
        let settle_start = Instant::now();
        let delta = loop {
            let now = fx.stats(origin);
            let d = (now.0 - before.0, now.1 - before.1, now.2 - before.2);
            let settled = match expect {
                Expect::Accept => d.2 >= 1,
                _ => d.1 >= 1,
            };
            if settled || settle_start.elapsed() > SERVER_SETTLE {
                break d;
            }
            thread::sleep(Duration::from_millis(20));
        };

        let mut rec = json!({
            "case": id,
            "origin": origin,
            "server_name_kind": if host == "localhost" { "dns" } else { "ip" },
            "elapsed_ms": report.elapsed.as_millis() as u64,
            "http_bytes_written": report.http_bytes_written,
            "server": { "handshakes_ok": delta.0, "handshakes_failed": delta.1, "requests_received": delta.2 },
        });

        match (&report.result, expect) {
            (Ok(ok), Expect::Accept) => {
                assert_eq!(ok.status, 200, "{id}");
                let expected_body = fx.origin(origin)["expected_body"].as_str().unwrap();
                assert_eq!(ok.body, expected_body.as_bytes(), "{id}: body");
                assert_eq!(
                    sha256_colon(&ok.peer_leaf_der),
                    fx.origin(origin)["cert_sha256"].as_str().unwrap(),
                    "{id}: presented leaf"
                );
                assert_eq!(ok.protocol, Some(expected_protocol), "{id}: protocol");
                assert!(report.http_bytes_written > 0);
                assert_eq!(
                    delta,
                    (1, 0, 1),
                    "{id}: origin handshake ok + exactly one HTTP request"
                );
                rec["category"] = json!(Category::Trusted.as_str());
                rec["outcome"] = json!("accepted");
                rec["http_status"] = json!(ok.status);
                rec["body_matches"] = json!(true);
                rec["peer_leaf_matches"] = json!(true);
                rec["protocol"] = json!(format!("{:?}", ok.protocol.unwrap()));
            }
            (Err(err), exp) if exp != Expect::Accept => {
                let ok_variant = matches!(
                    (exp, err),
                    (
                        Expect::UnknownIssuer,
                        ProbeError::Tls(rustls::Error::InvalidCertificate(
                            CertificateError::UnknownIssuer
                        )),
                    ) | (
                        Expect::WrongName,
                        ProbeError::Tls(rustls::Error::InvalidCertificate(
                            CertificateError::NotValidForNameContext { .. }
                        )),
                    ) | (
                        Expect::Expired,
                        ProbeError::Tls(rustls::Error::InvalidCertificate(
                            CertificateError::ExpiredContext { .. }
                        )),
                    )
                );
                assert!(ok_variant, "{id}: unexpected typed error {}", variant(err));
                let expected_cat = match exp {
                    Expect::UnknownIssuer => Category::UnknownIssuer,
                    Expect::WrongName => Category::WrongName,
                    Expect::Expired => Category::Expired,
                    Expect::Accept => unreachable!(),
                };
                assert_eq!(err.category(), expected_cat, "{id}");
                assert_eq!(
                    report.http_bytes_written, 0,
                    "{id}: client sent no HTTP bytes"
                );
                assert_eq!(delta.0, 0, "{id}: origin saw no completed handshake");
                assert!(delta.1 >= 1, "{id}: origin recorded the failed handshake");
                assert_eq!(delta.2, 0, "{id}: origin received no HTTP request");

                let display = err.to_string();
                let category = err.category().as_str();
                for token in &forbidden {
                    assert!(
                        !display.contains(token.as_str()),
                        "{id}: Display leaks a private token"
                    );
                    assert!(
                        !category.contains(token.as_str()),
                        "{id}: category leaks a private token"
                    );
                }
                // The raw rustls error is NOT log-safe for name mismatches (it carries names);
                // record that so the product keeps logging categories only.
                let raw_debug = format!("{err:?}");
                rec["outcome"] = json!("rejected");
                rec["typed_error"] = json!(variant(err));
                rec["category"] = json!(category);
                rec["display"] = json!(display);
                rec["display_privacy_ok"] = json!(true);
                rec["raw_debug_contains_target_name"] = json!(
                    raw_debug.contains("localhost")
                        || raw_debug.contains("127.0.0.1")
                        || raw_debug.contains("127, 0, 0, 1")
                );
            }
            (r, _) => panic!(
                "{id}: unexpected result {:?}",
                r.as_ref().map(|_| "ok").map_err(variant)
            ),
        }
        records.push(rec);
    }

    // Negative control: an empty root store must reject the otherwise-valid origin,
    // proving there are no implicit/native roots.
    let empty = client_config(rustls::RootCertStore::empty(), versions);
    let before = fx.stats("valid");
    let report = probe(
        empty,
        fx.addr("valid"),
        dns(),
        "localhost",
        "/m32/valid",
        bounds,
    );
    let err = report
        .result
        .as_ref()
        .expect_err("empty root store rejects");
    assert_eq!(variant(err), "InvalidCertificate(UnknownIssuer)");
    assert_eq!(report.http_bytes_written, 0);
    thread::sleep(Duration::from_millis(200));
    let after = fx.stats("valid");
    assert_eq!(
        after.2 - before.2,
        0,
        "empty-roots control: origin received no HTTP"
    );
    records.push(json!({
        "case": "control_empty_roots",
        "origin": "valid",
        "outcome": "rejected",
        "typed_error": variant(err),
        "category": err.category().as_str(),
        "http_bytes_written": 0,
        "server": { "requests_received": after.2 - before.2 },
        "elapsed_ms": report.elapsed.as_millis() as u64,
    }));

    let shutdown = fx.stop();
    assert!(shutdown < SHUTDOWN_TIMEOUT);

    if let Ok(dir) = std::env::var("M32_EVIDENCE_DIR") {
        let out = json!({
            "evidence": "m3.2 rustls explicit-root validation",
            "tls_version": tls_version,
            "rustls": "0.23.48 (ring, std, tls12)",
            "explicit_root_count": 1,
            "verifier": "rustls default WebPkiServerVerifier (no custom verifier)",
            "cases": records,
            "fixture_shutdown_ms": shutdown.as_millis() as u64,
            "bounds_ms": { "probe_overall": bounds.overall.as_millis() as u64, "socket_io": bounds.io.as_millis() as u64, "fixture_shutdown_max": SHUTDOWN_TIMEOUT.as_millis() as u64 },
        });
        let text = serde_json::to_string_pretty(&out).unwrap();
        assert!(
            !text.contains(&nonce) && !text.contains(&ca_path) && !text.contains("PRIVATE KEY")
        );
        std::fs::create_dir_all(&dir).unwrap();
        let name = format!("rustls-run-tls{}.json", tls_version.replace('.', ""));
        std::fs::write(PathBuf::from(dir).join(name), text + "\n").unwrap();
    }
}

#[test]
fn explicit_root_matrix_tls13() {
    run_matrix(
        "1.3",
        &[&rustls::version::TLS13],
        rustls::ProtocolVersion::TLSv1_3,
    );
}

#[test]
fn explicit_root_matrix_tls12() {
    run_matrix(
        "1.2",
        &[&rustls::version::TLS12],
        rustls::ProtocolVersion::TLSv1_2,
    );
}

/// Termination bound: an owned loopback endpoint that accepts TCP but never speaks TLS.
#[test]
fn silent_origin_times_out_within_bound() {
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
    let addr = listener.local_addr().unwrap();
    let hold = thread::spawn(move || {
        let (sock, _) = listener.accept().unwrap();
        thread::sleep(Duration::from_secs(3));
        drop(sock);
    });
    let config = client_config(rustls::RootCertStore::empty(), &[&rustls::version::TLS13]);
    let bounds = Bounds {
        connect: Duration::from_secs(1),
        io: Duration::from_millis(500),
        overall: Duration::from_secs(2),
    };
    let report = probe(
        config,
        addr,
        ServerName::try_from("localhost").unwrap(),
        "localhost",
        "/",
        bounds,
    );
    let err = report.result.expect_err("silent origin must not succeed");
    assert_eq!(err.category(), Category::Timeout, "got {}", variant(&err));
    assert_eq!(report.http_bytes_written, 0);
    assert!(
        report.elapsed < Duration::from_millis(1500),
        "elapsed {:?}",
        report.elapsed
    );
    hold.join().unwrap();
}
