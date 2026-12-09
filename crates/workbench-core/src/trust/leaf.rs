//! Short-lived TLS server leaves issued by the project CA for explicitly
//! selected inspection hosts (M3.2, `docs/specs/capture.md`).
//!
//! This is the small certificate-issuance interface the capture listener
//! uses. The CA private key is loaded from the OS credential facility when a
//! session with an inspection selection starts and lives only in memory for
//! that session. Each leaf gets a fresh ECDSA P-256 key that never leaves
//! memory. Nothing here is written to the project, logged or included in
//! diagnostics.

use std::time::{Duration, SystemTime};

use rcgen::{
    CertificateParams, DistinguishedName, DnType, ExtendedKeyUsagePurpose, IsCa, Issuer, KeyPair,
    KeyUsagePurpose, PKCS_ECDSA_P256_SHA256, SerialNumber,
};
use ring::rand::{SecureRandom, SystemRandom};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};

use super::ca::verify_private_key_matches_cert;
use super::{CaIdentity, TrustError};

/// Backdating applied to `not_before` for clock skew.
const LEAF_NOT_BEFORE_SKEW: Duration = Duration::from_secs(60 * 60);
/// Leaf lifetime: short, well under browser leaf lifetime caps.
const LEAF_VALIDITY: Duration = Duration::from_secs(7 * 24 * 60 * 60);

/// The ring-backed rustls provider used for both inspection TLS endpoints.
///
/// rustls 0.23.48 deprecates `ring::default_provider` only because ring lacks
/// post-quantum key exchange; the classical suites remain the standard ones
/// local test browsers and origins negotiate.
#[allow(deprecated)]
pub(crate) fn ring_provider() -> std::sync::Arc<rustls::crypto::CryptoProvider> {
    std::sync::Arc::new(rustls::crypto::ring::default_provider())
}

/// Signs leaves with the project CA for one capture session.
pub(crate) struct LeafIssuer {
    issuer: Issuer<'static, KeyPair>,
    ca_der: CertificateDer<'static>,
    generation: u32,
}

impl std::fmt::Debug for LeafIssuer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LeafIssuer")
            .field("generation", &self.generation)
            .finish_non_exhaustive()
    }
}

/// A leaf chain and its private key, ready for a rustls server config.
pub(crate) struct IssuedLeaf {
    pub(crate) chain: Vec<CertificateDer<'static>>,
    pub(crate) key: PrivateKeyDer<'static>,
}

impl LeafIssuer {
    /// Builds an issuer from the recorded CA identity and its private key
    /// (PKCS#8 DER from the credential store). Verifies the key matches.
    pub(crate) fn new(identity: &CaIdentity, private_key_der: &[u8]) -> Result<Self, TrustError> {
        verify_private_key_matches_cert(private_key_der, &identity.certificate_der)?;
        let key = KeyPair::try_from(private_key_der).map_err(|_| TrustError::Crypto {
            reason: "the project CA private key could not be loaded for leaf issuance".to_string(),
        })?;
        let ca_der = CertificateDer::from(identity.certificate_der.clone());
        let issuer = Issuer::from_ca_cert_der(&ca_der, key).map_err(|_| TrustError::Crypto {
            reason: "the project CA certificate could not be parsed for leaf issuance".to_string(),
        })?;
        Ok(Self {
            issuer,
            ca_der,
            generation: identity.generation,
        })
    }

    /// Project CA generation that signs this session's leaves.
    pub(crate) const fn generation(&self) -> u32 {
        self.generation
    }

    /// Issues a server leaf for `host` (a DNS name or IP literal) with a
    /// fresh key. The chain is `[leaf, project CA]`.
    pub(crate) fn issue(&self, host: &str) -> Result<IssuedLeaf, TrustError> {
        let crypto = |what: &str| TrustError::Crypto {
            reason: format!("could not issue an inspection certificate: {what}"),
        };
        let leaf_key = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
            .map_err(|_| crypto("key generation failed"))?;
        let mut params = CertificateParams::new(vec![host.to_string()])
            .map_err(|_| crypto("the host is not a valid certificate name"))?;
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, host);
        dn.push(
            DnType::OrganizationName,
            "HTTP Inspection Workbench (Local Only)",
        );
        params.distinguished_name = dn;
        params.is_ca = IsCa::ExplicitNoCa;
        params.key_usages = vec![KeyUsagePurpose::DigitalSignature];
        params.extended_key_usages = vec![ExtendedKeyUsagePurpose::ServerAuth];
        params.use_authority_key_identifier_extension = true;
        let now = SystemTime::now();
        params.not_before = now.checked_sub(LEAF_NOT_BEFORE_SKEW).unwrap_or(now).into();
        params.not_after = (now + LEAF_VALIDITY).into();
        let mut serial = [0u8; 16];
        SystemRandom::new()
            .fill(&mut serial)
            .map_err(|_| crypto("the OS random number generator failed"))?;
        serial[0] &= 0x7f;
        serial[15] |= 1;
        params.serial_number = Some(SerialNumber::from_slice(&serial));

        let cert = params
            .signed_by(&leaf_key, &self.issuer)
            .map_err(|_| crypto("signing failed"))?;
        let key = PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(leaf_key.serialize_der()));
        Ok(IssuedLeaf {
            chain: vec![cert.der().clone(), self.ca_der.clone()],
            key,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::project::ProjectId;
    use crate::trust::generate_local_ca;
    use rustls::client::danger::ServerCertVerifier as _;

    #[test]
    fn leaves_chain_to_the_project_ca_for_dns_and_ip_hosts() {
        let (identity, key) =
            generate_local_ca(&ProjectId::for_tests("0123456789abcdef0123456789abcdef"), 3)
                .unwrap();
        let issuer = LeafIssuer::new(&identity, &key).unwrap();
        assert_eq!(issuer.generation(), 3);
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(CertificateDer::from(identity.certificate_der.clone()))
            .unwrap();
        let provider = ring_provider();
        let verifier = rustls::client::WebPkiServerVerifier::builder_with_provider(
            std::sync::Arc::new(roots),
            provider,
        )
        .build()
        .unwrap();
        for host in ["app.m32.test", "127.0.0.1"] {
            let leaf = issuer.issue(host).unwrap();
            assert_eq!(leaf.chain.len(), 2);
            let name = rustls::pki_types::ServerName::try_from(host).unwrap();
            verifier
                .verify_server_cert(
                    &leaf.chain[0],
                    &leaf.chain[1..],
                    &name,
                    &[],
                    rustls::pki_types::UnixTime::now(),
                )
                .unwrap_or_else(|e| panic!("{host}: {e}"));
            let other = rustls::pki_types::ServerName::try_from("other.m32.test").unwrap();
            assert!(
                verifier
                    .verify_server_cert(
                        &leaf.chain[0],
                        &leaf.chain[1..],
                        &other,
                        &[],
                        rustls::pki_types::UnixTime::now(),
                    )
                    .is_err()
            );
        }
    }

    #[test]
    fn a_mismatched_private_key_is_refused() {
        let (identity, _) =
            generate_local_ca(&ProjectId::for_tests("0123456789abcdef0123456789abcdef"), 1)
                .unwrap();
        let (_, other_key) =
            generate_local_ca(&ProjectId::for_tests("0123456789abcdef0123456789abcdef"), 1)
                .unwrap();
        assert!(LeafIssuer::new(&identity, &other_key).is_err());
    }
}
