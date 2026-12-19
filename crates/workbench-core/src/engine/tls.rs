//! TLS for the engine: upstream client configs (OS roots plus extra roots,
//! strict or "ignore errors", optional mTLS identities per host) and the
//! interception leaf cache issued from the project CA.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex, OnceLock};

use rustls::client::WebPkiServerVerifier;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::pem::PemObject;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, RootCertStore, SignatureScheme};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;

use super::settings::{HostPattern, ProxySettings, SettingsError, settings_error};
use crate::capture::{UPSTREAM_TLS_HANDSHAKE_TIMEOUT, UpstreamTlsError, UpstreamTrustCategory};
use crate::trust::leaf::{LeafIssuer, ring_provider};

/// Interception server configs kept per host.
const LEAF_CACHE_CAPACITY: usize = 512;

/// OS trust anchors, loaded once per process.
fn native_roots() -> &'static [CertificateDer<'static>] {
    static ROOTS: OnceLock<Vec<CertificateDer<'static>>> = OnceLock::new();
    ROOTS.get_or_init(|| rustls_native_certs::load_native_certs().certs)
}

fn parse_certs(field: &str, pem: &str) -> Result<Vec<CertificateDer<'static>>, SettingsError> {
    let certs = CertificateDer::pem_slice_iter(pem.as_bytes())
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| settings_error(field, "malformed PEM certificate"))?;
    if certs.is_empty() {
        return Err(settings_error(field, "no PEM CERTIFICATE block"));
    }
    Ok(certs)
}

fn parse_key(field: &str, pem: &str) -> Result<PrivateKeyDer<'static>, SettingsError> {
    PrivateKeyDer::from_pem_slice(pem.as_bytes())
        .map_err(|_| settings_error(field, "no usable PEM private key"))
}

/// Accepts any server certificate; the caller classifies it afterwards.
#[derive(Debug)]
struct AcceptAny(Arc<rustls::crypto::CryptoProvider>);

impl ServerCertVerifier for AcceptAny {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Ok(HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

/// Strict mode without any trusted root: every certificate is unknown.
#[derive(Debug)]
struct RejectAll(Arc<rustls::crypto::CryptoProvider>);

impl ServerCertVerifier for RejectAll {
    fn verify_server_cert(
        &self,
        _end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        Err(rustls::Error::InvalidCertificate(
            rustls::CertificateError::UnknownIssuer,
        ))
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &self.0.signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.0.signature_verification_algorithms.supported_schemes()
    }
}

#[derive(Debug)]
struct ConfigPair {
    strict: Arc<ClientConfig>,
    permissive: Arc<ClientConfig>,
}

/// Upstream TLS client for proxied traffic and outbound sends.
#[derive(Debug)]
pub(crate) struct UpstreamTls {
    /// `None` when no root is trusted at all: every chain is unknown.
    verifier: Option<Arc<WebPkiServerVerifier>>,
    default: ConfigPair,
    client_certs: Vec<(HostPattern, ConfigPair)>,
}

/// An established upstream TLS stream and the trust decision observed.
pub(crate) struct UpstreamTlsStream {
    pub(crate) stream: TlsStream<TcpStream>,
    /// `Verified`, or the failure accepted in ignore-errors mode.
    pub(crate) trust: UpstreamTrustCategory,
}

impl UpstreamTls {
    /// Checks the TLS settings without loading the OS root store.
    pub(crate) fn validate(settings: &ProxySettings) -> Result<(), SettingsError> {
        for (i, pem) in settings.tls.extra_roots_pem.iter().enumerate() {
            let field = format!("tls.extra_roots_pem[{i}]");
            let mut store = RootCertStore::empty();
            for cert in parse_certs(&field, pem)? {
                store
                    .add(cert)
                    .map_err(|_| settings_error(&field, "not usable as a trust anchor"))?;
            }
        }
        for (i, entry) in settings.client_certificates.iter().enumerate() {
            HostPattern::parse(&entry.host).map_err(|reason| {
                settings_error(format!("client_certificates[{i}].host"), reason)
            })?;
            parse_certs(
                &format!("client_certificates[{i}].cert_pem"),
                &entry.cert_pem,
            )?;
            parse_key(&format!("client_certificates[{i}].key_pem"), &entry.key_pem)?;
        }
        Ok(())
    }

    pub(crate) fn build(settings: &ProxySettings) -> Result<Self, SettingsError> {
        Self::validate(settings)?;
        let mut roots = RootCertStore::empty();
        if settings.tls.trust_native_roots {
            let (_added, _ignored) =
                roots.add_parsable_certificates(native_roots().iter().cloned());
        }
        for (i, pem) in settings.tls.extra_roots_pem.iter().enumerate() {
            for cert in parse_certs(&format!("tls.extra_roots_pem[{i}]"), pem)? {
                let _ = roots.add(cert);
            }
        }
        let roots = Arc::new(roots);
        let provider = ring_provider();
        let verifier = if roots.is_empty() {
            None
        } else {
            Some(
                WebPkiServerVerifier::builder_with_provider(
                    Arc::clone(&roots),
                    Arc::clone(&provider),
                )
                .build()
                .map_err(|e| settings_error("tls", format!("cannot build verifier: {e}")))?,
            )
        };
        let pair = |identity: Option<(Vec<CertificateDer<'static>>, PrivateKeyDer<'static>)>| -> Result<ConfigPair, SettingsError> {
            let builder = || {
                ClientConfig::builder_with_provider(Arc::clone(&provider))
                    .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
                    .expect("the ring provider supports TLS 1.2 and TLS 1.3")
            };
            let finish = |b: rustls::ConfigBuilder<ClientConfig, rustls::client::WantsClientCert>| -> Result<ClientConfig, SettingsError> {
                let mut config = match &identity {
                    Some((chain, key)) => b
                        .with_client_auth_cert(chain.clone(), key.clone_key())
                        .map_err(|e| settings_error("client_certificates", e.to_string()))?,
                    None => b.with_no_client_auth(),
                };
                config.alpn_protocols = vec![b"http/1.1".to_vec()];
                Ok(config)
            };
            let strict = match &verifier {
                Some(verifier) => finish(
                    builder()
                        .dangerous()
                        .with_custom_certificate_verifier(Arc::clone(verifier) as Arc<dyn ServerCertVerifier>),
                )?,
                None => finish(
                    builder()
                        .dangerous()
                        .with_custom_certificate_verifier(Arc::new(RejectAll(Arc::clone(&provider)))),
                )?,
            };
            let permissive = finish(
                builder()
                    .dangerous()
                    .with_custom_certificate_verifier(Arc::new(AcceptAny(Arc::clone(&provider)))),
            )?;
            Ok(ConfigPair {
                strict: Arc::new(strict),
                permissive: Arc::new(permissive),
            })
        };
        let default = pair(None)?;
        let mut client_certs = Vec::new();
        for (i, entry) in settings.client_certificates.iter().enumerate() {
            let pattern = HostPattern::parse(&entry.host).map_err(|reason| {
                settings_error(format!("client_certificates[{i}].host"), reason)
            })?;
            let chain = parse_certs(
                &format!("client_certificates[{i}].cert_pem"),
                &entry.cert_pem,
            )?;
            let key = parse_key(&format!("client_certificates[{i}].key_pem"), &entry.key_pem)?;
            client_certs.push((pattern, pair(Some((chain, key)))?));
        }
        Ok(Self {
            verifier,
            default,
            client_certs,
        })
    }

    fn configs_for(&self, host: &str) -> &ConfigPair {
        self.client_certs
            .iter()
            .find(|(pattern, _)| pattern.matches(host))
            .map_or(&self.default, |(_, pair)| pair)
    }

    /// Handshakes over `tcp` with SNI and verification name `server_name`.
    /// Strict mode fails on an invalid certificate; `ignore_errors` accepts
    /// it and reports the failure category.
    pub(crate) async fn connect(
        &self,
        tcp: TcpStream,
        server_name: &str,
        ignore_errors: bool,
        offer_h2: bool,
    ) -> Result<UpstreamTlsStream, UpstreamTlsError> {
        let bare = server_name.trim_start_matches('[').trim_end_matches(']');
        let name = ServerName::try_from(bare.to_string()).map_err(|_| UpstreamTlsError {
            category: UpstreamTrustCategory::HandshakeFailed,
            detail: "invalid server name".to_string(),
        })?;
        let pair = self.configs_for(bare);
        let mut config = if ignore_errors {
            Arc::clone(&pair.permissive)
        } else {
            Arc::clone(&pair.strict)
        };
        if offer_h2 {
            Arc::make_mut(&mut config)
                .alpn_protocols
                .insert(0, b"h2".to_vec());
        }
        let connector = TlsConnector::from(config);
        let stream = match tokio::time::timeout(
            UPSTREAM_TLS_HANDSHAKE_TIMEOUT,
            connector.connect(name.clone(), tcp),
        )
        .await
        {
            Ok(Ok(stream)) => stream,
            Ok(Err(err)) => return Err(crate::capture::classify_tls_io_error(&err)),
            Err(_) => {
                return Err(UpstreamTlsError {
                    category: UpstreamTrustCategory::HandshakeFailed,
                    detail: "timeout".to_string(),
                });
            }
        };
        let trust = if ignore_errors {
            self.classify(&stream, &name)
        } else {
            UpstreamTrustCategory::Verified
        };
        Ok(UpstreamTlsStream { stream, trust })
    }

    /// Verifies an accepted chain after the fact.
    fn classify(
        &self,
        stream: &TlsStream<TcpStream>,
        name: &ServerName<'_>,
    ) -> UpstreamTrustCategory {
        let (_, conn) = stream.get_ref();
        let Some(chain) = conn.peer_certificates() else {
            return UpstreamTrustCategory::InvalidCertificate;
        };
        let Some((end_entity, intermediates)) = chain.split_first() else {
            return UpstreamTrustCategory::InvalidCertificate;
        };
        let Some(verifier) = &self.verifier else {
            return UpstreamTrustCategory::UnknownIssuer;
        };
        match verifier.verify_server_cert(end_entity, intermediates, name, &[], UnixTime::now()) {
            Ok(_) => UpstreamTrustCategory::Verified,
            Err(err) => crate::capture::classify_rustls_error(&err).category,
        }
    }
}

/// Issues and caches interception server configs from the project CA.
pub(crate) struct Mitm {
    issuer: LeafIssuer,
    cache: Mutex<LeafCache>,
}

#[derive(Default)]
struct LeafCache {
    configs: HashMap<String, Arc<rustls::ServerConfig>>,
    order: VecDeque<String>,
}

impl std::fmt::Debug for Mitm {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Mitm")
            .field("generation", &self.issuer.generation())
            .finish_non_exhaustive()
    }
}

impl Mitm {
    pub(crate) fn new(issuer: LeafIssuer) -> Self {
        Self {
            issuer,
            cache: Mutex::new(LeafCache::default()),
        }
    }

    pub(crate) fn generation(&self) -> u32 {
        self.issuer.generation()
    }

    /// Server config presenting a leaf for `host`, issued on first use and
    /// kept in a bounded FIFO cache.
    pub(crate) fn server_config(&self, host: &str) -> Result<Arc<rustls::ServerConfig>, String> {
        let key = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .to_ascii_lowercase();
        if let Some(config) = self
            .cache
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .configs
            .get(&key)
        {
            return Ok(Arc::clone(config));
        }
        let leaf = self.issuer.issue(&key).map_err(|e| e.to_string())?;
        let mut config = rustls::ServerConfig::builder_with_provider(ring_provider())
            .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
            .map_err(|_| "the TLS provider rejected the protocol versions".to_string())?
            .with_no_client_auth()
            .with_single_cert(leaf.chain, leaf.key)
            .map_err(|_| "the issued interception certificate was rejected".to_string())?;
        config.alpn_protocols = vec![b"h2".to_vec(), b"http/1.1".to_vec()];
        let config = Arc::new(config);
        let mut cache = self.cache.lock().unwrap_or_else(|p| p.into_inner());
        if cache.configs.len() >= LEAF_CACHE_CAPACITY
            && let Some(oldest) = cache.order.pop_front()
        {
            cache.configs.remove(&oldest);
        }
        if cache
            .configs
            .insert(key.clone(), Arc::clone(&config))
            .is_none()
        {
            cache.order.push_back(key);
        }
        Ok(config)
    }

    #[cfg(test)]
    pub(crate) fn cached(&self) -> usize {
        self.cache.lock().unwrap().configs.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::ProjectId;
    use crate::trust::generate_local_ca;

    #[test]
    fn leaf_cache_is_bounded_and_reuses_configs() {
        let (identity, key) =
            generate_local_ca(&ProjectId::for_tests("0123456789abcdef0123456789abcdef"), 1)
                .unwrap();
        let mitm = Mitm::new(LeafIssuer::new(&identity, &key).unwrap());
        let a = mitm.server_config("A.test").unwrap();
        let b = mitm.server_config("a.test").unwrap();
        assert!(Arc::ptr_eq(&a, &b));
        for i in 0..(LEAF_CACHE_CAPACITY + 5) {
            mitm.server_config(&format!("h{i}.test")).unwrap();
        }
        assert_eq!(mitm.cached(), LEAF_CACHE_CAPACITY);
    }

    #[test]
    fn invalid_tls_settings_are_reported() {
        let mut settings = ProxySettings::default();
        settings.tls.extra_roots_pem = vec!["nope".into()];
        assert!(UpstreamTls::validate(&settings).is_err());
        settings.tls.extra_roots_pem.clear();
        settings.tls.trust_native_roots = false;
        assert!(UpstreamTls::build(&settings).is_ok());
    }
}
