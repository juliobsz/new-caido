//! Local project CA trust management (M3.1: `docs/specs/capture.md`,
//! `docs/specs/projects.md`).
//!
//! Each project may hold one local inspection CA identity:
//! - Public metadata (opaque credential reference, SHA-256 fingerprint, X.509
//!   DER public certificate, subject CN, serial, validity, generation) lives in
//!   the project SQLite database (`project_ca`).
//! - Private key material (ECDSA P-256 PKCS#8 DER) lives ONLY in the OS
//!   credential facility via [`CredentialStore`] and is never written to the
//!   project database, sidecars, pre-upgrade backups, public exports, or
//!   diagnostics.
//!
//! Regeneration is explicit, allocates a fresh random `credential_ref`, writes
//! the new private material before committing to SQLite (cleaning up only the
//! newly created entry on partial failure), and preserves previous credential
//! references so copies of the project file sharing an earlier reference stay
//! usable.

pub mod ca;
pub(crate) mod leaf;
pub mod store;

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use crate::project::{Project, ProjectError};

pub use ca::{
    CERTIFICATE_PEM_BEGIN, CERTIFICATE_PEM_END, decode_public_certificate_pem,
    encode_certificate_pem, format_fingerprint_colons, generate_local_ca, sha256_hex,
    verify_certificate_der, verify_private_key_matches_cert, verify_public_export_bytes,
    write_public_certificate,
};
pub use store::{
    CredentialStore, CredentialStoreError, CredentialStoreErrorKind, DEFAULT_CREDENTIAL_NAMESPACE,
    MemoryCredentialStore, PlatformCredentialStore,
};

/// Public, non-secret local CA identity persisted in the project database.
#[derive(Clone, PartialEq, Eq)]
pub struct CaIdentity {
    /// Opaque reference key in the OS credential facility.
    pub credential_ref: String,
    /// Canonical lowercase 64-hex-digit SHA-256 digest of `certificate_der`.
    pub fingerprint_sha256: String,
    /// Public X.509 v3 DER certificate bytes.
    pub certificate_der: Vec<u8>,
    /// Subject Common Name of the local CA certificate.
    pub subject_cn: String,
    /// Positive X.509 serial number in lowercase hex.
    pub serial_hex: String,
    /// Validity start in milliseconds since the Unix epoch.
    pub not_before_ms: i64,
    /// Validity end in milliseconds since the Unix epoch.
    pub not_after_ms: i64,
    /// Creation timestamp in milliseconds since the Unix epoch.
    pub created_at_ms: i64,
    /// Monotonic local CA generation counter (starts at 1, increments on each
    /// explicit regeneration/rebind).
    pub generation: u32,
}

impl fmt::Debug for CaIdentity {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("CaIdentity")
            .field("credential_ref", &self.credential_ref)
            .field("fingerprint_sha256", &self.fingerprint_sha256)
            .field("certificate_der_len", &self.certificate_der.len())
            .field("subject_cn", &self.subject_cn)
            .field("serial_hex", &self.serial_hex)
            .field("not_before_ms", &self.not_before_ms)
            .field("not_after_ms", &self.not_after_ms)
            .field("created_at_ms", &self.created_at_ms)
            .field("generation", &self.generation)
            .finish()
    }
}

impl CaIdentity {
    /// Colon-separated uppercase SHA-256 fingerprint (`AA:BB:CC:...`).
    pub fn formatted_fingerprint(&self) -> String {
        format_fingerprint_colons(&self.fingerprint_sha256)
    }

    /// Short display prefix of the formatted fingerprint (first 8 bytes).
    pub fn short_fingerprint(&self) -> String {
        format_fingerprint_colons(&self.fingerprint_sha256[..16])
    }

    /// PEM-encoded public CA certificate (never includes private material).
    pub fn certificate_pem(&self) -> String {
        encode_certificate_pem(&self.certificate_der)
    }

    /// Lightweight summary suitable for UI snapshots and notifications.
    pub fn summary(&self) -> CaSummary {
        CaSummary {
            credential_ref: self.credential_ref.clone(),
            fingerprint_sha256: self.fingerprint_sha256.clone(),
            formatted_fingerprint: self.formatted_fingerprint(),
            subject_cn: self.subject_cn.clone(),
            serial_hex: self.serial_hex.clone(),
            not_before_ms: self.not_before_ms,
            not_after_ms: self.not_after_ms,
            created_at_ms: self.created_at_ms,
            generation: self.generation,
        }
    }
}

/// Lightweight public summary of a project's local CA identity.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CaSummary {
    pub credential_ref: String,
    pub fingerprint_sha256: String,
    pub formatted_fingerprint: String,
    pub subject_cn: String,
    pub serial_hex: String,
    pub not_before_ms: i64,
    pub not_after_ms: i64,
    pub created_at_ms: i64,
    pub generation: u32,
}

impl CaSummary {
    /// Short display prefix of the formatted fingerprint (first 8 bytes).
    pub fn short_fingerprint(&self) -> String {
        format_fingerprint_colons(&self.fingerprint_sha256[..16])
    }
}

/// Observable trust state of the open project's local CA.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TrustStatus {
    /// No project is currently open.
    NoProject,
    /// Open project has no local CA identity created yet.
    NotConfigured,
    /// Project CA metadata and OS-protected private key are present and match.
    Ready {
        identity: CaSummary,
        backend: &'static str,
    },
    /// Project has a recorded CA identity, but its private key is missing from
    /// this machine's OS credential store (e.g. copied or restored project).
    /// Recorded fingerprint and public cert remain preserved for inspection.
    MissingPrivateKey {
        identity: CaSummary,
        backend: &'static str,
        message: String,
    },
    /// OS credential store returned key material for the recorded reference,
    /// but it does not match the recorded public certificate or is corrupt.
    KeyMismatch {
        identity: CaSummary,
        backend: &'static str,
        message: String,
    },
    /// The OS credential store could not be reached or is locked. Any recorded
    /// CA fingerprint remains visible.
    StoreUnavailable {
        identity: Option<CaSummary>,
        backend: &'static str,
        reason: String,
    },
}

impl TrustStatus {
    /// Recorded CA summary if the project has a CA record, even when rebind or
    /// store unlock is required.
    pub fn identity(&self) -> Option<&CaSummary> {
        match self {
            Self::Ready { identity, .. }
            | Self::MissingPrivateKey { identity, .. }
            | Self::KeyMismatch { identity, .. } => Some(identity),
            Self::StoreUnavailable { identity, .. } => identity.as_ref(),
            Self::NoProject | Self::NotConfigured => None,
        }
    }

    /// Whether the user needs to take action (rebind/regenerate or unlock store).
    pub fn needs_attention(&self) -> bool {
        matches!(
            self,
            Self::MissingPrivateKey { .. }
                | Self::KeyMismatch { .. }
                | Self::StoreUnavailable { .. }
        )
    }

    /// Short toolbar badge label.
    pub fn badge_label(&self) -> String {
        match self {
            Self::NoProject => "CA: none".to_string(),
            Self::NotConfigured => "CA: not created".to_string(),
            Self::Ready { identity, .. } => format!("CA #{} ready", identity.generation),
            Self::MissingPrivateKey { .. } => "CA: rebind needed".to_string(),
            Self::KeyMismatch { .. } => "CA: key mismatch".to_string(),
            Self::StoreUnavailable { .. } => "CA: store unavailable".to_string(),
        }
    }

    /// Detailed status message for the Trust panel and screen readers.
    pub fn detail_message(&self) -> String {
        match self {
            Self::NoProject => "Open or create a project to manage its local CA.".to_string(),
            Self::NotConfigured => {
                "No local CA identity exists for this project yet. Create one to export its public certificate for a disposable test browser profile.".to_string()
            }
            Self::Ready { identity, backend } => format!(
                "Local CA generation #{} is ready. Private key is protected by {backend}.",
                identity.generation
            ),
            Self::MissingPrivateKey { message, .. } | Self::KeyMismatch { message, .. } => {
                message.clone()
            }
            Self::StoreUnavailable {
                backend, reason, ..
            } => format!(
                "{backend} is unavailable or locked: {reason}. Private material is never stored in plaintext."
            ),
        }
    }
}

/// File format for public CA certificate export.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ExportFormat {
    /// RFC 7468 Base64 PEM (`-----BEGIN CERTIFICATE-----`), recommended for
    /// Firefox, macOS, Linux, and Windows imports.
    #[default]
    Pem,
    /// Raw ASN.1 DER X.509 certificate bytes.
    Der,
}

impl ExportFormat {
    pub const fn default_extension(self) -> &'static str {
        match self {
            Self::Pem => "crt",
            Self::Der => "cer",
        }
    }
}

/// Receipt returned after exporting the project's public CA certificate.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExportedCertificate {
    pub path: PathBuf,
    pub format: ExportFormat,
    pub fingerprint_sha256: String,
    pub byte_len: usize,
}

/// Actionable trust management error. Never includes private key bytes.
#[derive(Debug)]
pub enum TrustError {
    /// No project is currently open.
    NoOpenProject,
    /// Another project, capture, or trust operation is in progress.
    ActionInProgress { running: String },
    /// A CA identity already exists; callers must explicitly regenerate it.
    AlreadyConfigured { fingerprint_sha256: String },
    /// No CA identity exists yet to export.
    NotConfigured,
    /// OS credential store failure.
    CredentialStore(CredentialStoreError),
    /// Certificate generation or verification failure.
    Crypto { reason: String },
    /// Project SQLite persistence failure.
    Storage {
        source: Box<ProjectError>,
        /// Whether best-effort cleanup of a newly written credential succeeded
        /// after a partial failure.
        credential_cleanup_error: Option<String>,
    },
    /// Public certificate export filesystem failure.
    ExportIo { path: PathBuf, reason: String },
    /// Invalid caller input.
    InvalidArgument { reason: &'static str },
}

impl fmt::Display for TrustError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NoOpenProject => write!(f, "No project is currently open."),
            Self::ActionInProgress { running } => write!(
                f,
                "Cannot change project CA trust while another action is active ({running})."
            ),
            Self::AlreadyConfigured { fingerprint_sha256 } => write!(
                f,
                "This project already has a local CA (SHA-256 {}). Use Regenerate CA to replace it explicitly.",
                format_fingerprint_colons(&fingerprint_sha256[..16.min(fingerprint_sha256.len())])
            ),
            Self::NotConfigured => write!(
                f,
                "This project does not have a local CA yet. Create one before exporting its public certificate."
            ),
            Self::CredentialStore(err) => write!(f, "Credential store error: {err}"),
            Self::Crypto { reason } => write!(f, "Local CA verification failed: {reason}"),
            Self::Storage {
                source,
                credential_cleanup_error,
            } => match credential_cleanup_error {
                Some(cleanup) => write!(
                    f,
                    "Failed to save local CA metadata ({source}); cleanup of the uncommitted OS credential also reported: {cleanup}"
                ),
                None => write!(
                    f,
                    "Failed to save local CA metadata ({source}). The uncommitted OS credential was rolled back and any prior CA remains intact."
                ),
            },
            Self::ExportIo { path, reason } => write!(
                f,
                "Could not export public CA certificate to {}: {reason}",
                path.display()
            ),
            Self::InvalidArgument { reason } => write!(f, "Invalid trust argument: {reason}."),
        }
    }
}

impl std::error::Error for TrustError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::CredentialStore(err) => Some(err),
            Self::Storage { source, .. } => Some(source.as_ref()),
            _ => None,
        }
    }
}

impl From<CredentialStoreError> for TrustError {
    fn from(err: CredentialStoreError) -> Self {
        Self::CredentialStore(err)
    }
}

/// Evaluates the current [`TrustStatus`] of a project's recorded CA identity
/// against `store` without mutating either the database or the credential store.
pub fn evaluate_trust_status(
    identity: Option<&CaIdentity>,
    store: &dyn CredentialStore,
) -> TrustStatus {
    let Some(identity) = identity else {
        return TrustStatus::NotConfigured;
    };
    let summary = identity.summary();
    let backend = store.backend_name();

    if let Err(err) =
        verify_certificate_der(&identity.certificate_der, &identity.fingerprint_sha256)
    {
        return TrustStatus::KeyMismatch {
            identity: summary,
            backend,
            message: format!(
                "Recorded CA certificate metadata failed integrity verification ({err}). Regenerate the project CA to rebind a fresh local CA identity."
            ),
        };
    }

    match store.get(&identity.credential_ref) {
        Ok(secret) => match verify_private_key_matches_cert(&secret, &identity.certificate_der) {
            Ok(()) => TrustStatus::Ready {
                identity: summary,
                backend,
            },
            Err(err) => TrustStatus::KeyMismatch {
                identity: summary,
                backend,
                message: format!(
                    "The private key in {backend} for reference '{}' does not match this project's recorded CA certificate ({err}). Regenerate the project CA to rebind a new keypair and update your test browser's trust.",
                    identity.credential_ref
                ),
            },
        },
        Err(err) if err.kind == CredentialStoreErrorKind::NotFound => {
            TrustStatus::MissingPrivateKey {
                identity: summary,
                backend,
                message: format!(
                    "This project's CA private key (reference '{}') is missing from {backend} (for example, after copying or restoring the project on another machine). Recorded fingerprint {} is preserved; regenerate the project CA to rebind a new local CA identity, then update trust in your disposable test browser.",
                    identity.credential_ref,
                    identity.short_fingerprint()
                ),
            }
        }
        Err(err) => TrustStatus::StoreUnavailable {
            identity: Some(summary),
            backend,
            reason: err.message,
        },
    }
}

/// Creates a brand-new local CA identity for a project that does not have one
/// yet. Refuses if a CA record already exists (requiring explicit regeneration).
pub fn create_project_ca(
    project: &mut Project,
    store: &dyn CredentialStore,
) -> Result<CaIdentity, TrustError> {
    if let Some(existing) = project
        .read_ca_identity()
        .map_err(|source| TrustError::Storage {
            source: Box::new(source),
            credential_cleanup_error: None,
        })?
    {
        return Err(TrustError::AlreadyConfigured {
            fingerprint_sha256: existing.fingerprint_sha256,
        });
    }
    install_new_ca(project, store, 1)
}

/// Explicitly generates and binds a new local CA identity (generation `N + 1`
/// or `1` if none existed), leaving any previous OS credential reference intact
/// so copies/backups of the project file sharing the old reference remain
/// usable.
///
/// Partial-failure safety:
/// - If writing the new private key to `store` fails, SQLite is untouched.
/// - If committing the new metadata to SQLite fails after `store.put`, only the
///   newly created `credential_ref` is deleted (best-effort rollback); any
///   previous CA row and credential reference remain completely intact.
pub fn regenerate_project_ca(
    project: &mut Project,
    store: &dyn CredentialStore,
) -> Result<CaIdentity, TrustError> {
    let existing = project
        .read_ca_identity()
        .map_err(|source| TrustError::Storage {
            source: Box::new(source),
            credential_cleanup_error: None,
        })?;
    let next_generation = existing
        .as_ref()
        .map_or(1, |id| id.generation.saturating_add(1));
    install_new_ca(project, store, next_generation)
}

fn install_new_ca(
    project: &mut Project,
    store: &dyn CredentialStore,
    generation: u32,
) -> Result<CaIdentity, TrustError> {
    let project_id = project.info().id.clone();
    let (identity, private_key_der) = generate_local_ca(&project_id, generation)?;

    // Step 1: persist private material in OS credential store FIRST under a
    // brand-new random reference. If this fails, SQLite is never touched.
    store.put(&identity.credential_ref, &private_key_der)?;

    // Step 2: commit public metadata to SQLite. On failure, roll back ONLY the
    // newly created credential reference, leaving any prior reference intact.
    if let Err(source) = project.store_ca_identity(&identity) {
        let cleanup_err = store
            .delete(&identity.credential_ref)
            .err()
            .map(|e| e.to_string());
        return Err(TrustError::Storage {
            source: Box::new(source),
            credential_cleanup_error: cleanup_err,
        });
    }

    Ok(identity)
}

/// Kind of background trust mutation performed by [`TrustJob`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustAction {
    Create,
    Regenerate,
}

/// Detached blocking trust mutation job (create or regenerate CA), run off the
/// UI thread and finalized with `WorkbenchCore::finish_trust_job`.
#[derive(Debug)]
#[must_use = "run the job and pass its outcome to `finish_trust_job`"]
pub struct TrustJob {
    pub(crate) project: Project,
    pub(crate) store: Arc<dyn CredentialStore>,
    pub(crate) action: TrustAction,
}

impl TrustJob {
    /// Runs key generation, OS credential store write, and SQLite commit off
    /// the UI thread.
    pub fn run(mut self) -> TrustJobOutcome {
        let result = match self.action {
            TrustAction::Create => create_project_ca(&mut self.project, self.store.as_ref()),
            TrustAction::Regenerate => {
                regenerate_project_ca(&mut self.project, self.store.as_ref())
            }
        };
        let status = match &result {
            Ok(identity) => TrustStatus::Ready {
                identity: identity.summary(),
                backend: self.store.backend_name(),
            },
            Err(_) => {
                let current = self.project.read_ca_identity().ok().flatten();
                evaluate_trust_status(current.as_ref(), self.store.as_ref())
            }
        };
        TrustJobOutcome {
            project: self.project,
            action: self.action,
            result,
            status,
        }
    }
}

/// Result of [`TrustJob::run`], applied by `WorkbenchCore::finish_trust_job`.
#[derive(Debug)]
pub struct TrustJobOutcome {
    pub(crate) project: Project,
    pub(crate) action: TrustAction,
    pub(crate) result: Result<CaIdentity, TrustError>,
    pub(crate) status: TrustStatus,
}

/// Detached blocking read-only trust status check (re-probes the OS credential
/// store without blocking the UI thread).
#[derive(Debug)]
#[must_use = "run the job and pass its outcome to `finish_trust_refresh`"]
pub struct TrustRefreshJob {
    pub(crate) project_id: crate::project::ProjectId,
    pub(crate) trust_epoch: u64,
    pub(crate) refresh_id: u64,
    pub(crate) identity: Option<CaIdentity>,
    pub(crate) store: Arc<dyn CredentialStore>,
}

impl TrustRefreshJob {
    pub fn run(self) -> TrustRefreshOutcome {
        let status = evaluate_trust_status(self.identity.as_ref(), self.store.as_ref());
        TrustRefreshOutcome {
            project_id: self.project_id,
            trust_epoch: self.trust_epoch,
            refresh_id: self.refresh_id,
            status,
        }
    }
}

/// Result of [`TrustRefreshJob::run`].
#[derive(Debug)]
pub struct TrustRefreshOutcome {
    pub(crate) project_id: crate::project::ProjectId,
    pub(crate) trust_epoch: u64,
    pub(crate) refresh_id: u64,
    pub(crate) status: TrustStatus,
}

/// Exports the public CA certificate of `identity` (if configured) to `path`.
pub fn export_ca_certificate(
    identity: Option<&CaIdentity>,
    path: impl AsRef<Path>,
    format: ExportFormat,
) -> Result<ExportedCertificate, TrustError> {
    let identity = identity.ok_or(TrustError::NotConfigured)?;
    write_public_certificate(identity, path.as_ref(), format)
}
