//! M3.2 upstream TLS adapter matrix: `UpstreamTlsConnector` against owned
//! 127.0.0.1 tokio-rustls origins serving rcgen-issued leaves, on TLS 1.2 and
//! TLS 1.3, with DNS and IP server names. No external network.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64;
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa,
    Issuer, KeyPair, KeyUsagePurpose, PKCS_ECDSA_P256_SHA256, SanType, date_time_ymd,
};
use rustls::ServerConfig;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use workbench_core::capture::{
    UpstreamRoots, UpstreamTlsConnector, UpstreamTlsError, UpstreamTrustCategory,
};
use workbench_core::trust::ca::sha256_hex;

const VALID_HOST: &str = "app.m32.test";
const WRONG_HOST: &str = "wrong-host.m32.test";
const LOOPBACK: &str = "127.0.0.1";
const RESPONSE_BODY: &[u8] = b"m32-upstream-ok";
const SETTLE: Duration = Duration::from_secs(5);

#[allow(deprecated)]
fn provider() -> Arc<rustls::crypto::CryptoProvider> {
    Arc::new(rustls::crypto::ring::default_provider())
}

struct Ca {
    pem: String,
    der: CertificateDer<'static>,
    issuer: Issuer<'static, KeyPair>,
}

fn new_ca(common_name: &str) -> Ca {
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let mut params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, common_name);
    params.distinguished_name = dn;
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    params.key_usages = vec![
        KeyUsagePurpose::KeyCertSign,
        KeyUsagePurpose::CrlSign,
        KeyUsagePurpose::DigitalSignature,
    ];
    let cert = params.self_signed(&key).unwrap();
    Ca {
        pem: cert.pem(),
        der: cert.der().clone(),
        issuer: Issuer::new(params, key),
    }
}

struct Leaf {
    der: CertificateDer<'static>,
    key_der: Vec<u8>,
}

#[derive(Clone, Copy)]
enum Validity {
    Current,
    Expired,
    NotYetValid,
}

fn new_leaf(ca: &Ca, dns: &str, with_ip: bool, validity: Validity) -> Leaf {
    let key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let mut params = CertificateParams::new(vec![dns.to_owned()]).unwrap();
    if with_ip {
        params
            .subject_alt_names
            .push(SanType::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST)));
    }
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, dns);
    params.distinguished_name = dn;
    params.is_ca = IsCa::ExplicitNoCa;
    params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
    match validity {
        Validity::Current => {}
        Validity::Expired => {
            params.not_before = date_time_ymd(2020, 1, 1);
            params.not_after = date_time_ymd(2020, 12, 31);
        }
        Validity::NotYetValid => {
            params.not_before = date_time_ymd(2099, 1, 1);
            params.not_after = date_time_ymd(2100, 1, 1);
        }
    }
    let cert = params.signed_by(&key, &ca.issuer).unwrap();
    Leaf {
        der: cert.der().clone(),
        key_der: key.serialize_der(),
    }
}

#[derive(Default)]
struct OriginStats {
    accepted_tcp: AtomicU64,
    handshakes_ok: AtomicU64,
    handshakes_failed: AtomicU64,
    http_bytes: AtomicU64,
    requests: AtomicU64,
}

impl OriginStats {
    fn snapshot(&self) -> (u64, u64, u64, u64) {
        (
            self.handshakes_ok.load(Ordering::SeqCst),
            self.handshakes_failed.load(Ordering::SeqCst),
            self.http_bytes.load(Ordering::SeqCst),
            self.requests.load(Ordering::SeqCst),
        )
    }
}

struct Origin {
    addr: SocketAddr,
    stats: Arc<OriginStats>,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for Origin {
    fn drop(&mut self) {
        self.task.abort();
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OriginMode {
    /// Complete the TLS handshake and answer one HTTP/1.1 request.
    Serve,
    /// Accept TCP and close immediately without a handshake.
    CloseImmediately,
}

async fn start_origin(
    leaf: &Leaf,
    ca: &Ca,
    version: &'static rustls::SupportedProtocolVersion,
    alpn: &[&[u8]],
    mode: OriginMode,
) -> Origin {
    let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf.key_der.clone()));
    let mut config = ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[version])
        .unwrap()
        .with_no_client_auth()
        .with_single_cert(vec![leaf.der.clone(), ca.der.clone()], key)
        .unwrap();
    config.alpn_protocols = alpn.iter().map(|p| p.to_vec()).collect();
    let acceptor = TlsAcceptor::from(Arc::new(config));
    let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let addr = listener.local_addr().unwrap();
    let stats = Arc::new(OriginStats::default());
    let task_stats = Arc::clone(&stats);
    let task = tokio::spawn(async move {
        loop {
            let Ok((tcp, _)) = listener.accept().await else {
                return;
            };
            task_stats.accepted_tcp.fetch_add(1, Ordering::SeqCst);
            if mode == OriginMode::CloseImmediately {
                drop(tcp);
                continue;
            }
            let acceptor = acceptor.clone();
            let stats = Arc::clone(&task_stats);
            tokio::spawn(async move {
                let mut tls = match acceptor.accept(tcp).await {
                    Ok(tls) => {
                        stats.handshakes_ok.fetch_add(1, Ordering::SeqCst);
                        tls
                    }
                    Err(_) => {
                        stats.handshakes_failed.fetch_add(1, Ordering::SeqCst);
                        return;
                    }
                };
                let mut head = Vec::new();
                let mut buf = [0u8; 1024];
                while !head.windows(4).any(|w| w == b"\r\n\r\n") {
                    match tls.read(&mut buf).await {
                        Ok(0) | Err(_) => return,
                        Ok(n) => {
                            stats.http_bytes.fetch_add(n as u64, Ordering::SeqCst);
                            head.extend_from_slice(&buf[..n]);
                        }
                    }
                }
                stats.requests.fetch_add(1, Ordering::SeqCst);
                let mut response = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    RESPONSE_BODY.len()
                )
                .into_bytes();
                response.extend_from_slice(RESPONSE_BODY);
                let _ = tls.write_all(&response).await;
                let _ = tls.shutdown().await;
            });
        }
    });
    Origin { addr, stats, task }
}

async fn wait_for(origin: &Origin, done: impl Fn((u64, u64, u64, u64)) -> bool) {
    let start = Instant::now();
    while !done(origin.stats.snapshot()) && start.elapsed() < SETTLE {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// Tokens that must never appear in a rejection's detail or Display.
fn forbidden_tokens(ca: &Ca, leaf: &Leaf) -> Vec<String> {
    let mut tokens: Vec<String> = [
        VALID_HOST, WRONG_HOST, "m32.test", LOOPBACK, "BEGIN", "-----", "2020", "2099",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    for der in [ca.der.as_ref(), leaf.der.as_ref()] {
        tokens.push(sha256_hex(der));
        tokens.push(BASE64.encode(der)[..24].to_owned());
        tokens.push(BASE64.encode(&der[der.len() - 48..])[..24].to_owned());
    }
    tokens
}

fn assert_secret_free(case: &str, err: &UpstreamTlsError, forbidden: &[String]) {
    let display = err.to_string();
    for token in forbidden {
        assert!(
            !err.detail.contains(token.as_str()),
            "{case}: detail leaks a private token"
        );
        assert!(
            !display.contains(token.as_str()),
            "{case}: Display leaks a private token"
        );
    }
    assert!(err.detail.len() <= 64, "{case}: detail is short");
}

async fn connect(
    connector: &UpstreamTlsConnector,
    origin: &Origin,
    server_name: &str,
) -> Result<tokio_rustls::client::TlsStream<TcpStream>, UpstreamTlsError> {
    let tcp = TcpStream::connect(origin.addr).await.unwrap();
    let start = Instant::now();
    let result = connector.connect(tcp, server_name).await;
    assert!(
        start.elapsed() < Duration::from_secs(5),
        "handshake bounded"
    );
    result
}

async fn round_trip(mut tls: tokio_rustls::client::TlsStream<TcpStream>, host: &str) -> Vec<u8> {
    let request = format!("GET /m32 HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    tls.write_all(request.as_bytes()).await.unwrap();
    tls.flush().await.unwrap();
    let mut response = Vec::new();
    match tls.read_to_end(&mut response).await {
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::UnexpectedEof && !response.is_empty() => {}
        Err(err) => panic!("response read failed: {:?}", err.kind()),
    }
    response
}

struct Fixture {
    trusted: Ca,
    unknown: Ca,
    valid: Leaf,
    wrong_host: Leaf,
    expired: Leaf,
    not_yet_valid: Leaf,
    unknown_issuer: Leaf,
}

fn fixture() -> Fixture {
    let trusted = new_ca("M32 Trusted Upstream Root");
    let unknown = new_ca("M32 Unknown Upstream Root");
    Fixture {
        valid: new_leaf(&trusted, VALID_HOST, true, Validity::Current),
        wrong_host: new_leaf(&trusted, WRONG_HOST, false, Validity::Current),
        expired: new_leaf(&trusted, VALID_HOST, true, Validity::Expired),
        not_yet_valid: new_leaf(&trusted, VALID_HOST, true, Validity::NotYetValid),
        unknown_issuer: new_leaf(&unknown, VALID_HOST, true, Validity::Current),
        trusted,
        unknown,
    }
}

async fn run_matrix(
    version: &'static rustls::SupportedProtocolVersion,
    expected: rustls::ProtocolVersion,
) {
    let fx = fixture();
    let roots = UpstreamRoots::from_pem(fx.trusted.pem.as_bytes()).unwrap();
    assert_eq!(roots.len(), 1);
    assert_eq!(roots.fingerprints(), [sha256_hex(fx.trusted.der.as_ref())]);
    let connector = UpstreamTlsConnector::new(&roots);
    let http11: &[&[u8]] = &[b"http/1.1"];

    // Accepted: valid leaf for both name kinds.
    let origin = start_origin(&fx.valid, &fx.trusted, version, http11, OriginMode::Serve).await;
    for (round, name) in [VALID_HOST, LOOPBACK].into_iter().enumerate() {
        let tls = connect(&connector, &origin, name)
            .await
            .unwrap_or_else(|err| panic!("valid/{name}: rejected as {}", err.category));
        let (_, conn) = tls.get_ref();
        assert_eq!(conn.protocol_version(), Some(expected), "valid/{name}");
        assert_eq!(conn.alpn_protocol(), Some(&b"http/1.1"[..]), "valid/{name}");
        let response = round_trip(tls, name).await;
        assert!(
            response.starts_with(b"HTTP/1.1 200 OK\r\n"),
            "valid/{name}: status"
        );
        assert!(response.ends_with(RESPONSE_BODY), "valid/{name}: body");
        let n = round as u64 + 1;
        wait_for(&origin, |s| s.3 >= n).await;
        let (ok, failed, bytes, requests) = origin.stats.snapshot();
        assert_eq!((ok, failed, requests), (n, 0, n), "valid/{name}");
        assert!(bytes > 0, "valid/{name}: origin received the request");
    }
    drop(origin);

    // Rejected: each certificate fault for both name kinds.
    let cases: [(&str, &Leaf, UpstreamTrustCategory, &str); 4] = [
        (
            "unknown_issuer",
            &fx.unknown_issuer,
            UpstreamTrustCategory::UnknownIssuer,
            "rustls: UnknownIssuer",
        ),
        (
            "wrong_host",
            &fx.wrong_host,
            UpstreamTrustCategory::HostnameMismatch,
            "rustls: NotValidForName",
        ),
        (
            "expired",
            &fx.expired,
            UpstreamTrustCategory::Expired,
            "rustls: Expired",
        ),
        (
            "not_yet_valid",
            &fx.not_yet_valid,
            UpstreamTrustCategory::NotYetValid,
            "rustls: NotValidYet",
        ),
    ];
    for (case, leaf, category, detail) in cases {
        let chain_ca = if case == "unknown_issuer" {
            &fx.unknown
        } else {
            &fx.trusted
        };
        let mut forbidden = forbidden_tokens(chain_ca, leaf);
        forbidden.extend(forbidden_tokens(&fx.trusted, leaf));
        for name in [VALID_HOST, LOOPBACK] {
            let origin = start_origin(leaf, chain_ca, version, http11, OriginMode::Serve).await;
            let err = connect(&connector, &origin, name)
                .await
                .err()
                .unwrap_or_else(|| panic!("{case}/{name}: accepted"));
            assert_eq!(err.category, category, "{case}/{name}");
            assert_eq!(err.detail, detail, "{case}/{name}");
            assert_secret_free(case, &err, &forbidden);
            wait_for(&origin, |s| s.1 >= 1).await;
            let (ok, failed, bytes, requests) = origin.stats.snapshot();
            assert_eq!(ok, 0, "{case}/{name}: origin completed no handshake");
            assert_eq!(failed, 1, "{case}/{name}: origin saw the failed handshake");
            assert_eq!(bytes, 0, "{case}/{name}: origin received no HTTP bytes");
            assert_eq!(requests, 0, "{case}/{name}: origin received no request");
        }
    }

    // Non-certificate failure: the origin refuses the only offered ALPN.
    let origin = start_origin(&fx.valid, &fx.trusted, version, &[b"h2"], OriginMode::Serve).await;
    let err = connect(&connector, &origin, VALID_HOST)
        .await
        .err()
        .unwrap();
    assert_eq!(err.category, UpstreamTrustCategory::HandshakeFailed);
    assert_eq!(err.detail, "rustls: AlertReceived(NoApplicationProtocol)");
    wait_for(&origin, |s| s.1 >= 1).await;
    assert_eq!(origin.stats.snapshot(), (0, 1, 0, 0));
}

#[tokio::test]
async fn upstream_tls_matrix_tls13() {
    run_matrix(&rustls::version::TLS13, rustls::ProtocolVersion::TLSv1_3).await;
}

#[tokio::test]
async fn upstream_tls_matrix_tls12() {
    run_matrix(&rustls::version::TLS12, rustls::ProtocolVersion::TLSv1_2).await;
}

#[tokio::test]
async fn upstream_tls_trusts_any_configured_root_and_only_those() {
    let fx = fixture();
    let bundle = format!("{}\n{}", fx.unknown.pem, fx.trusted.pem);
    let roots = UpstreamRoots::from_pem(bundle.as_bytes()).unwrap();
    assert_eq!(roots.len(), 2);
    assert_eq!(
        roots.fingerprints(),
        [
            sha256_hex(fx.unknown.der.as_ref()),
            sha256_hex(fx.trusted.der.as_ref())
        ]
    );
    let connector = UpstreamTlsConnector::new(&roots);
    let http11: &[&[u8]] = &[b"http/1.1"];
    for leaf in [&fx.valid, &fx.unknown_issuer] {
        let ca = if std::ptr::eq(leaf, &fx.valid) {
            &fx.trusted
        } else {
            &fx.unknown
        };
        let origin =
            start_origin(leaf, ca, &rustls::version::TLS13, http11, OriginMode::Serve).await;
        let tls = connect(&connector, &origin, VALID_HOST).await.unwrap();
        let response = round_trip(tls, VALID_HOST).await;
        assert!(response.ends_with(RESPONSE_BODY));
    }

    // Configuring only the other root rejects the same origin: no platform
    // or bundled roots are consulted.
    let only_unknown = UpstreamRoots::from_pem(fx.unknown.pem.as_bytes()).unwrap();
    let origin = start_origin(
        &fx.valid,
        &fx.trusted,
        &rustls::version::TLS13,
        http11,
        OriginMode::Serve,
    )
    .await;
    let err = connect(
        &UpstreamTlsConnector::new(&only_unknown),
        &origin,
        VALID_HOST,
    )
    .await
    .err()
    .unwrap();
    assert_eq!(err.category, UpstreamTrustCategory::UnknownIssuer);
    wait_for(&origin, |s| s.1 >= 1).await;
    assert_eq!(origin.stats.snapshot(), (0, 1, 0, 0));
}

#[tokio::test]
async fn upstream_tls_classifies_transport_failures_as_handshake_failed() {
    let fx = fixture();
    let roots = UpstreamRoots::from_pem(fx.trusted.pem.as_bytes()).unwrap();
    let connector = UpstreamTlsConnector::new(&roots);

    let origin = start_origin(
        &fx.valid,
        &fx.trusted,
        &rustls::version::TLS13,
        &[b"http/1.1"],
        OriginMode::CloseImmediately,
    )
    .await;
    let err = connect(&connector, &origin, VALID_HOST)
        .await
        .err()
        .unwrap();
    assert_eq!(err.category, UpstreamTrustCategory::HandshakeFailed);
    assert!(err.detail.starts_with("io: "), "io detail");
    assert!(!err.to_string().contains(VALID_HOST));

    // A server name that is neither a DNS name nor an IP literal.
    for bad in ["", "bad name.m32.test", "[::1]", "127.0.0.1:443"] {
        let err = connect(&connector, &origin, bad).await.err().unwrap();
        assert_eq!(
            err.category,
            UpstreamTrustCategory::HandshakeFailed,
            "{bad:?}"
        );
        assert_eq!(err.detail, "invalid server name", "{bad:?}");
        if !bad.is_empty() {
            assert!(!err.to_string().contains(bad), "{bad:?}");
        }
    }
}

#[test]
fn upstream_roots_rejects_unusable_input_without_echoing_it() {
    let fx = fixture();
    let ca_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).unwrap();
    let key_pem = ca_key.serialize_pem();
    let key_der_b64 = BASE64.encode(ca_key.serialize_der());
    let cert_b64 = BASE64.encode(fx.trusted.der.as_ref());
    let garbage_der_pem = format!(
        "-----BEGIN CERTIFICATE-----\n{}\n-----END CERTIFICATE-----\n",
        BASE64.encode(b"definitely-not-a-der-certificate-m32")
    );
    let bad_base64_pem =
        "-----BEGIN CERTIFICATE-----\n@@@@not*base64@@@@\n-----END CERTIFICATE-----\n";
    let encrypted_key_pem = format!(
        "{}-----BEGIN ENCRYPTED PRIVATE KEY-----\n{key_der_b64}\n-----END ENCRYPTED PRIVATE KEY-----\n",
        fx.trusted.pem
    );
    let csr_like = format!(
        "{}-----BEGIN PUBLIC KEY-----\n{key_der_b64}\n-----END PUBLIC KEY-----\n",
        fx.trusted.pem
    );
    let cases: Vec<(&str, Vec<u8>)> = vec![
        ("empty", Vec::new()),
        ("whitespace", b"  \n\t\n".to_vec()),
        ("garbage", b"m32-garbage-token not pem at all".to_vec()),
        ("raw_der", fx.trusted.der.to_vec()),
        ("private_key_only", key_pem.clone().into_bytes()),
        (
            "mixed_cert_then_key",
            format!("{}{key_pem}", fx.trusted.pem).into_bytes(),
        ),
        (
            "mixed_key_then_cert",
            format!("{key_pem}{}", fx.trusted.pem).into_bytes(),
        ),
        ("encrypted_private_key", encrypted_key_pem.into_bytes()),
        ("public_key_block", csr_like.into_bytes()),
        ("non_certificate_der", garbage_der_pem.into_bytes()),
        ("bad_base64", bad_base64_pem.as_bytes().to_vec()),
    ];
    for (case, input) in cases {
        let err = UpstreamRoots::from_pem(&input).expect_err(case);
        let reason = err.to_string();
        assert!(!reason.is_empty(), "{case}");
        for token in [
            "m32-garbage-token",
            "BEGIN",
            "-----",
            &key_der_b64[..24],
            &cert_b64[..24],
            "definitely-not",
            "not*base64",
        ] {
            assert!(!reason.contains(token), "{case}: reason echoes input");
        }
        if case.contains("key") && case != "public_key_block" {
            assert!(reason.contains("private key"), "{case}: {reason}");
        }
    }
}
