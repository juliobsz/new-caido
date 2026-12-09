//! Local project CA X.509 certificate generation, SHA-256 fingerprinting,
//! key-to-certificate verification, and public certificate export (M3.1).
//!
//! No leaf issuance service or TLS interception is included in M3.1.

use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STANDARD;
use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, KeyIdMethod, KeyPair,
    KeyUsagePurpose, PKCS_ECDSA_P256_SHA256, SerialNumber,
};
use ring::digest;
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ECDSA_P256_SHA256_ASN1_SIGNING, EcdsaKeyPair, KeyPair as RingKeyPair};
use x509_parser::prelude::FromDer;
use zeroize::Zeroizing;

use crate::project::ProjectId;

use super::{CaIdentity, ExportFormat, ExportedCertificate, TrustError};

/// Clock-skew buffer subtracted from `not_before` (5 minutes).
const NOT_BEFORE_SKEW: Duration = Duration::from_secs(5 * 60);
/// Local CA validity horizon (365 days).
const CA_VALIDITY_DURATION: Duration = Duration::from_secs(365 * 24 * 60 * 60);

/// Public certificate PEM header and footer.
pub const CERTIFICATE_PEM_BEGIN: &str = "-----BEGIN CERTIFICATE-----";
pub const CERTIFICATE_PEM_END: &str = "-----END CERTIFICATE-----";

/// Lowercase 64-character hex SHA-256 digest of `bytes`.
pub fn sha256_hex(bytes: &[u8]) -> String {
    let sum = digest::digest(&digest::SHA256, bytes);
    encode_hex_lower(sum.as_ref())
}

/// Formats a 64-hex-digit SHA-256 fingerprint as colon-separated uppercase
/// byte pairs (`AA:BB:CC:...`) for display and browser comparison.
pub fn format_fingerprint_colons(hex64: &str) -> String {
    let bytes = hex64.as_bytes();
    let mut out = String::with_capacity(bytes.len() + bytes.len() / 2);
    for (idx, pair) in bytes.chunks(2).enumerate() {
        if idx > 0 {
            out.push(':');
        }
        for &b in pair {
            out.push(char::from(b).to_ascii_uppercase());
        }
    }
    out
}

/// Encodes DER certificate bytes as standard RFC 7468 PEM (64-character lines,
/// LF line endings).
pub fn encode_certificate_pem(cert_der: &[u8]) -> String {
    let b64 = BASE64_STANDARD.encode(cert_der);
    let mut pem = String::with_capacity(b64.len() + 96);
    pem.push_str(CERTIFICATE_PEM_BEGIN);
    pem.push('\n');
    for line in b64.as_bytes().chunks(64) {
        pem.push_str(std::str::from_utf8(line).expect("base64 is ASCII"));
        pem.push('\n');
    }
    pem.push_str(CERTIFICATE_PEM_END);
    pem.push('\n');
    pem
}

/// Decodes a single public `CERTIFICATE` PEM block into DER bytes, rejecting
/// any private key markers or unexpected PEM labels.
pub fn decode_public_certificate_pem(pem_bytes: &[u8]) -> Result<Vec<u8>, TrustError> {
    let text = std::str::from_utf8(pem_bytes).map_err(|_| TrustError::Crypto {
        reason: "exported PEM is not valid UTF-8".to_string(),
    })?;
    if text.contains("PRIVATE KEY") {
        return Err(TrustError::Crypto {
            reason: "public certificate export must not contain private key blocks".to_string(),
        });
    }
    let lines: Vec<&str> = text
        .lines()
        .map(|l| l.trim_end_matches('\r').trim())
        .filter(|l| !l.is_empty())
        .collect();
    if lines.len() < 3
        || lines.first() != Some(&CERTIFICATE_PEM_BEGIN)
        || lines.last() != Some(&CERTIFICATE_PEM_END)
    {
        return Err(TrustError::Crypto {
            reason: "expected a single CERTIFICATE PEM block".to_string(),
        });
    }
    let body_lines = &lines[1..lines.len() - 1];
    if body_lines.iter().any(|l| l.starts_with("-----")) {
        return Err(TrustError::Crypto {
            reason: "expected exactly one CERTIFICATE PEM block without extra headers".to_string(),
        });
    }
    let b64: String = body_lines.iter().copied().collect();
    BASE64_STANDARD
        .decode(b64)
        .map_err(|err| TrustError::Crypto {
            reason: format!("exported PEM certificate has invalid base64: {err}"),
        })
}

/// Generates a fresh per-project local CA identity (ECDSA P-256, pathLen=0)
/// and returns `(public_identity, zeroized_pkcs8_private_key_der)`.
///
/// Each generation receives an independent 128-bit random `credential_ref` so
/// rotating a copied project never overwrites or invalidates the original's
/// credential entry.
pub fn generate_local_ca(
    project_id: &ProjectId,
    generation: u32,
) -> Result<(CaIdentity, Zeroizing<Vec<u8>>), TrustError> {
    if generation < 1 {
        return Err(TrustError::InvalidArgument {
            reason: "CA generation must be at least 1",
        });
    }

    let rng = SystemRandom::new();
    let mut ref_bytes = [0u8; 16];
    rng.fill(&mut ref_bytes).map_err(|_| TrustError::Crypto {
        reason: "OS random number generator failed while creating credential reference".to_string(),
    })?;
    let credential_ref = format!("wb-ca-v1-{}", encode_hex_lower(&ref_bytes));

    let mut serial_bytes = [0u8; 16];
    rng.fill(&mut serial_bytes)
        .map_err(|_| TrustError::Crypto {
            reason: "OS random number generator failed while creating certificate serial"
                .to_string(),
        })?;
    // RFC 5280 requires a positive serial number; clear MSB and ensure non-zero.
    serial_bytes[0] &= 0x7f;
    if serial_bytes.iter().all(|&b| b == 0) {
        serial_bytes[15] = 1;
    }
    let serial_hex = encode_hex_lower(&serial_bytes);

    let key_pair =
        KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256).map_err(|err| TrustError::Crypto {
            reason: format!("could not generate ECDSA P-256 CA keypair: {err}"),
        })?;

    let now = SystemTime::now();
    let not_before_sys = now.checked_sub(NOT_BEFORE_SKEW).unwrap_or(UNIX_EPOCH);
    let not_after_sys = now
        .checked_add(CA_VALIDITY_DURATION)
        .unwrap_or(not_before_sys + CA_VALIDITY_DURATION);

    let created_at_ms = system_time_ms(now);
    let not_before_ms = system_time_ms(not_before_sys);
    let not_after_ms = system_time_ms(not_after_sys);

    let subject_cn = format!(
        "HTTP Inspection Workbench Local CA ({} #{generation})",
        project_id.short()
    );
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, subject_cn.clone());
    dn.push(
        DnType::OrganizationName,
        "HTTP Inspection Workbench (Local Only)",
    );

    let mut params = CertificateParams::default();
    params.is_ca = IsCa::Ca(BasicConstraints::Constrained(0));
    params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    params.distinguished_name = dn;
    params.not_before = not_before_sys.into();
    params.not_after = not_after_sys.into();
    params.serial_number = Some(SerialNumber::from_slice(&serial_bytes));
    params.use_authority_key_identifier_extension = true;
    params.key_identifier_method = KeyIdMethod::Sha256;

    let cert = params
        .self_signed(&key_pair)
        .map_err(|err| TrustError::Crypto {
            reason: format!("could not self-sign local CA certificate: {err}"),
        })?;
    let certificate_der = cert.der().to_vec();
    let fingerprint_sha256 = sha256_hex(&certificate_der);
    let private_key_der = Zeroizing::new(key_pair.serialize_der());

    // Self-check the generated material before it leaves this module.
    verify_certificate_der(&certificate_der, &fingerprint_sha256)?;
    verify_private_key_matches_cert(&private_key_der, &certificate_der)?;

    let identity = CaIdentity {
        credential_ref,
        fingerprint_sha256,
        certificate_der,
        subject_cn,
        serial_hex,
        not_before_ms,
        not_after_ms,
        created_at_ms,
        generation,
    };
    Ok((identity, private_key_der))
}

/// Validates that `cert_der` is a well-formed, self-signed X.509 CA certificate
/// with `BasicConstraints(CA=true)` and `KeyUsage(keyCertSign)` whose SHA-256
/// digest matches `expected_fingerprint`.
pub fn verify_certificate_der(
    cert_der: &[u8],
    expected_fingerprint: &str,
) -> Result<(), TrustError> {
    if !is_valid_sha256_hex(expected_fingerprint) {
        return Err(TrustError::Crypto {
            reason: "recorded SHA-256 fingerprint is malformed".to_string(),
        });
    }
    let actual_fp = sha256_hex(cert_der);
    if actual_fp != expected_fingerprint {
        return Err(TrustError::Crypto {
            reason: format!(
                "certificate SHA-256 fingerprint mismatch (recorded {expected_fingerprint}, computed {actual_fp})"
            ),
        });
    }
    let (rem, cert) =
        x509_parser::certificate::X509Certificate::from_der(cert_der).map_err(|err| {
            TrustError::Crypto {
                reason: format!("stored CA certificate is not valid X.509 DER: {err}"),
            }
        })?;
    if !rem.is_empty() {
        return Err(TrustError::Crypto {
            reason: "stored CA certificate has trailing bytes after DER structure".to_string(),
        });
    }
    if !cert.is_ca() {
        return Err(TrustError::Crypto {
            reason: "stored certificate is not marked as a CA (BasicConstraints CA=true missing)"
                .to_string(),
        });
    }
    let key_usage = cert
        .key_usage()
        .map_err(|err| TrustError::Crypto {
            reason: format!("stored CA certificate has malformed KeyUsage extension: {err}"),
        })?
        .ok_or_else(|| TrustError::Crypto {
            reason: "stored CA certificate is missing KeyUsage extension".to_string(),
        })?;
    if !key_usage.value.key_cert_sign() {
        return Err(TrustError::Crypto {
            reason: "stored CA certificate does not permit keyCertSign".to_string(),
        });
    }
    cert.verify_signature(None)
        .map_err(|err| TrustError::Crypto {
            reason: format!("stored CA certificate failed self-signature verification: {err}"),
        })?;
    Ok(())
}

/// Verifies that the PKCS#8 DER private key stored in the OS credential store
/// parses cleanly as ECDSA P-256 and matches the public key embedded in
/// `cert_der`.
pub fn verify_private_key_matches_cert(
    pkcs8_der: &[u8],
    cert_der: &[u8],
) -> Result<(), TrustError> {
    let rng = SystemRandom::new();
    let key_pair = EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_ASN1_SIGNING, pkcs8_der, &rng)
        .map_err(|_| TrustError::Crypto {
            reason: "stored private material is not a valid ECDSA P-256 PKCS#8 private key"
                .to_string(),
        })?;
    let (rem, cert) =
        x509_parser::certificate::X509Certificate::from_der(cert_der).map_err(|err| {
            TrustError::Crypto {
                reason: format!("stored CA certificate is not valid X.509 DER: {err}"),
            }
        })?;
    if !rem.is_empty() {
        return Err(TrustError::Crypto {
            reason: "stored CA certificate has trailing bytes".to_string(),
        });
    }
    let cert_pubkey = cert.public_key().subject_public_key.data.as_ref();
    if key_pair.public_key().as_ref() != cert_pubkey {
        return Err(TrustError::Crypto {
            reason: "stored private key does not match the project's public CA certificate"
                .to_string(),
        });
    }
    Ok(())
}

/// Validates that exported public certificate bytes contain ONLY the matching
/// public certificate and no private key material.
pub fn verify_public_export_bytes(
    bytes: &[u8],
    format: ExportFormat,
    expected_fingerprint: &str,
) -> Result<(), TrustError> {
    let der = match format {
        ExportFormat::Pem => decode_public_certificate_pem(bytes)?,
        ExportFormat::Der => bytes.to_vec(),
    };
    verify_certificate_der(&der, expected_fingerprint)
}

/// Exports ONLY the public CA certificate of `identity` to `path` in `format`,
/// verifying the encoded bytes before publishing atomically.
pub fn write_public_certificate(
    identity: &CaIdentity,
    path: &Path,
    format: ExportFormat,
) -> Result<ExportedCertificate, TrustError> {
    if path.as_os_str().is_empty() || path.file_name().is_none() {
        return Err(TrustError::InvalidArgument {
            reason: "export path must specify a file name",
        });
    }

    let bytes = match format {
        ExportFormat::Pem => encode_certificate_pem(&identity.certificate_der).into_bytes(),
        ExportFormat::Der => identity.certificate_der.clone(),
    };
    verify_public_export_bytes(&bytes, format, &identity.fingerprint_sha256)?;

    let parent = match path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    if !parent.is_dir() {
        return Err(TrustError::ExportIo {
            path: path.to_path_buf(),
            reason: format!("parent directory '{}' does not exist", parent.display()),
        });
    }

    let tmp_path = unique_temp_export_path(parent, path);
    let write_res = (|| -> std::io::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
        Ok(())
    })();
    if let Err(err) = write_res {
        let _ = fs::remove_file(&tmp_path);
        return Err(TrustError::ExportIo {
            path: path.to_path_buf(),
            reason: format!("could not write certificate file: {err}"),
        });
    }

    // Publish atomically; on Windows `fs::rename` over an existing file fails
    // on older semantics unless handled, so fall back to removing the target
    // only after our temp file is synced.
    if let Err(err) = fs::rename(&tmp_path, path) {
        #[cfg(windows)]
        let publish_res = if path.is_file() {
            fs::remove_file(path).and_then(|()| fs::rename(&tmp_path, path))
        } else {
            Err(err)
        };
        #[cfg(not(windows))]
        let publish_res: std::io::Result<()> = Err(err);

        if let Err(err) = publish_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(TrustError::ExportIo {
                path: path.to_path_buf(),
                reason: format!("could not publish certificate file: {err}"),
            });
        }
    }

    Ok(ExportedCertificate {
        path: path.to_path_buf(),
        format,
        fingerprint_sha256: identity.fingerprint_sha256.clone(),
        byte_len: bytes.len(),
    })
}

fn unique_temp_export_path(parent: &Path, target: &Path) -> PathBuf {
    static NEXT_EXPORT: AtomicU64 = AtomicU64::new(0);
    let stem = target.file_name().unwrap_or_default().to_string_lossy();
    let seq = NEXT_EXPORT.fetch_add(1, Ordering::Relaxed);
    parent.join(format!(".{stem}.tmp.{}.{seq}", std::process::id()))
}

pub(crate) fn is_valid_sha256_hex(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn encode_hex_lower(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        let _ = write!(&mut out, "{b:02x}");
    }
    out
}

fn system_time_ms(t: SystemTime) -> i64 {
    t.duration_since(UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX))
}
