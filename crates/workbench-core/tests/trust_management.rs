//! M3.1 Manage trust acceptance, privacy boundary, copy/rebind, partial-failure,
//! and real-OS credential store verification tests.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::{env, fs, process};

use rusqlite::Connection;
use workbench_core::trust::{
    CERTIFICATE_PEM_BEGIN, CERTIFICATE_PEM_END, CredentialStore, CredentialStoreError,
    CredentialStoreErrorKind, ExportFormat, MemoryCredentialStore, PlatformCredentialStore,
    decode_public_certificate_pem, verify_certificate_der, verify_private_key_matches_cert,
    verify_public_export_bytes,
};
use workbench_core::{CoreNotification, Project, TrustError, TrustStatus, WorkbenchCore};
use zeroize::Zeroizing;

struct TempDir(PathBuf);

impl TempDir {
    fn new(tag: &str) -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = env::temp_dir().join(format!(
            "wb-m31-{tag}-{}-{}",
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

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

/// Fault-injectable credential store wrapper for deterministic partial-failure,
/// unavailable-store, and key-mismatch testing.
#[derive(Debug)]
struct FaultyStore {
    inner: Arc<MemoryCredentialStore>,
    fail_put: AtomicBool,
    fail_get_unavailable: AtomicBool,
    fail_delete: AtomicBool,
    corrupt_get: Mutex<HashMap<String, Vec<u8>>>,
}

impl FaultyStore {
    fn new() -> Self {
        Self {
            inner: Arc::new(MemoryCredentialStore::with_backend_name(
                "Faulty test store",
            )),
            fail_put: AtomicBool::new(false),
            fail_get_unavailable: AtomicBool::new(false),
            fail_delete: AtomicBool::new(false),
            corrupt_get: Mutex::new(HashMap::new()),
        }
    }

    fn set_fail_put(&self, fail: bool) {
        self.fail_put.store(fail, Ordering::SeqCst);
    }

    fn set_fail_get_unavailable(&self, fail: bool) {
        self.fail_get_unavailable.store(fail, Ordering::SeqCst);
    }

    #[cfg(feature = "test-faults")]
    fn set_fail_delete(&self, fail: bool) {
        self.fail_delete.store(fail, Ordering::SeqCst);
    }

    fn corrupt_entry(&self, reference: &str, bad_bytes: Vec<u8>) {
        self.corrupt_get
            .lock()
            .unwrap()
            .insert(reference.to_string(), bad_bytes);
    }
}

impl CredentialStore for FaultyStore {
    fn backend_name(&self) -> &'static str {
        self.inner.backend_name()
    }

    fn put(&self, reference: &str, secret: &[u8]) -> Result<(), CredentialStoreError> {
        if self.fail_put.load(Ordering::SeqCst) {
            return Err(CredentialStoreError::unavailable(
                self.backend_name(),
                "simulated OS credential store write failure (locked)",
            ));
        }
        self.inner.put(reference, secret)
    }

    fn get(&self, reference: &str) -> Result<Zeroizing<Vec<u8>>, CredentialStoreError> {
        if self.fail_get_unavailable.load(Ordering::SeqCst) {
            return Err(CredentialStoreError::unavailable(
                self.backend_name(),
                "simulated locked OS credential store",
            ));
        }
        if let Some(corrupt) = self.corrupt_get.lock().unwrap().get(reference) {
            return Ok(Zeroizing::new(corrupt.clone()));
        }
        self.inner.get(reference)
    }

    fn delete(&self, reference: &str) -> Result<(), CredentialStoreError> {
        if self.fail_delete.load(Ordering::SeqCst) {
            return Err(CredentialStoreError::new(
                self.backend_name(),
                CredentialStoreErrorKind::Platform,
                "simulated OS credential store delete failure",
            ));
        }
        self.inner.delete(reference)
    }
}

/// Scans `haystack` for any of the `needles` (raw bytes or ASCII hex encoding)
/// and returns every matched needle label.
fn scan_bytes_for_markers<'a>(haystack: &[u8], needles: &[(&'a str, Vec<u8>)]) -> Vec<&'a str> {
    let mut hits = Vec::new();
    for (label, needle) in needles {
        if !needle.is_empty()
            && haystack
                .windows(needle.len())
                .any(|w| w == needle.as_slice())
        {
            hits.push(*label);
        }
    }
    hits
}

/// Scans every file inside `dir` (project DB, `-wal`, `-shm`, backups,
/// exports) for any of `needles`, returning `(filename, label)` hits.
///
/// While a project is open, `.lock` must never be opened in-process (opening
/// and closing a POSIX `fcntl` lock inode drops the process's record lock, and
/// Windows holds an exclusive `LockFileEx` on it); instead we assert `.lock`
/// holds zero bytes.
fn scan_directory_for_markers<'a>(
    dir: &Path,
    needles: &[(&'a str, Vec<u8>)],
    project_open: bool,
) -> Vec<(String, &'a str)> {
    let mut hits = Vec::new();
    for entry in fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.ends_with(".lock") {
            assert_eq!(
                entry.metadata().unwrap().len(),
                0,
                "writer lock sidecar '{name}' must remain 0 bytes"
            );
            continue;
        }
        let raw = match fs::read(&path) {
            Ok(bytes) => bytes,
            // On Windows, SQLite holds byte-range locks on `-shm` while open;
            // `-shm` is scanned in full after close.
            Err(err)
                if project_open && name.ends_with("-shm") && err.raw_os_error() == Some(33) =>
            {
                continue;
            }
            Err(err) => panic!(
                "failed to read '{}' for privacy scan: {err}",
                path.display()
            ),
        };
        for label in scan_bytes_for_markers(&raw, needles) {
            hits.push((name.clone(), label));
        }
        // If it looks like a PEM export, also decode the PEM body and scan the
        // decoded DER bytes so base64 encoding cannot hide leaked material.
        if let Ok(der) = decode_public_certificate_pem(&raw) {
            for label in scan_bytes_for_markers(&der, needles) {
                hits.push((format!("{name} (decoded DER)"), label));
            }
        }
    }
    hits
}

fn hex_lower(bytes: &[u8]) -> Vec<u8> {
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        use std::fmt::Write as _;
        let _ = write!(&mut out, "{b:02x}");
    }
    out.into_bytes()
}

#[test]
fn per_project_ca_lifecycle_export_fingerprint_and_reopen() {
    let dir = TempDir::new("lifecycle");
    let store = Arc::new(MemoryCredentialStore::new());
    let proj_a = dir.join("alpha.wbproj");
    let proj_b = dir.join("beta.wbproj");

    let mut core = WorkbenchCore::with_credential_store(store.clone());
    core.create_project(&proj_a).unwrap();
    assert_eq!(core.trust_status(), &TrustStatus::NotConfigured);
    assert!(
        store.is_empty(),
        "creating a project must not touch the credential store"
    );

    // Exporting before CA creation fails clearly.
    let early_export = core.export_project_ca_certificate(dir.join("none.crt"), ExportFormat::Pem);
    assert!(matches!(early_export, Err(TrustError::NotConfigured)));

    // Create local CA for project A.
    let ca_a = core.create_project_ca().unwrap();
    assert_eq!(ca_a.generation, 1);
    assert_eq!(ca_a.fingerprint_sha256.len(), 64);
    assert!(store.contains(&ca_a.credential_ref));
    assert!(matches!(
        core.trust_status(),
        TrustStatus::Ready { identity, .. } if identity.fingerprint_sha256 == ca_a.fingerprint_sha256
    ));
    assert!(
        !ca_a.subject_cn.to_ascii_lowercase().contains("caido"),
        "CA subject must stay independent of working slug per CONTEXT.md: {}",
        ca_a.subject_cn
    );

    // Calling create again refuses and forces explicit regeneration.
    let dup = core.create_project_ca();
    assert!(matches!(
        dup,
        Err(TrustError::AlreadyConfigured { fingerprint_sha256 }) if fingerprint_sha256 == ca_a.fingerprint_sha256
    ));

    // Public export in both PEM and DER formats verifies cleanly.
    let pem_path = dir.join("alpha-ca.crt");
    let pem_receipt = core
        .export_project_ca_certificate(&pem_path, ExportFormat::Pem)
        .unwrap();
    assert_eq!(pem_receipt.fingerprint_sha256, ca_a.fingerprint_sha256);
    let pem_text = fs::read_to_string(&pem_path).unwrap();
    assert!(pem_text.starts_with(CERTIFICATE_PEM_BEGIN));
    assert!(pem_text.trim_end().ends_with(CERTIFICATE_PEM_END));
    assert!(!pem_text.contains("PRIVATE KEY"));
    verify_public_export_bytes(
        pem_text.as_bytes(),
        ExportFormat::Pem,
        &ca_a.fingerprint_sha256,
    )
    .unwrap();

    let der_path = dir.join("alpha-ca.cer");
    let der_receipt = core
        .export_project_ca_certificate(&der_path, ExportFormat::Der)
        .unwrap();
    assert_eq!(der_receipt.fingerprint_sha256, ca_a.fingerprint_sha256);
    let der_bytes = fs::read(&der_path).unwrap();
    verify_public_export_bytes(&der_bytes, ExportFormat::Der, &ca_a.fingerprint_sha256).unwrap();

    // Close and reopen project A: fingerprint and Ready state are stable.
    core.close_project().unwrap();
    assert_eq!(core.trust_status(), &TrustStatus::NoProject);
    core.open_project(&proj_a).unwrap();
    match core.trust_status() {
        TrustStatus::Ready { identity, .. } => {
            assert_eq!(identity.fingerprint_sha256, ca_a.fingerprint_sha256);
            assert_eq!(identity.credential_ref, ca_a.credential_ref);
            assert_eq!(identity.generation, 1);
        }
        other => panic!("expected Ready on reopen, got {other:?}"),
    }

    // Separate project B gets its own distinct CA identity and credential reference.
    core.create_project(&proj_b).unwrap();
    let ca_b = core.create_project_ca().unwrap();
    assert_ne!(ca_b.fingerprint_sha256, ca_a.fingerprint_sha256);
    assert_ne!(ca_b.credential_ref, ca_a.credential_ref);
    assert_eq!(store.len(), 2);
}

#[test]
fn explicit_regeneration_changes_fingerprint_and_preserves_prior_reference_for_copies() {
    let dir = TempDir::new("copy-rotate");
    let store = Arc::new(MemoryCredentialStore::new());
    let orig_path = dir.join("original.wbproj");
    let copy_path = dir.join("copy.wbproj");

    let mut core = WorkbenchCore::with_credential_store(store.clone());
    core.create_project(&orig_path).unwrap();
    let ca1 = core.create_project_ca().unwrap();
    core.close_project().unwrap();

    // Copy the closed project database to a second path: both retain the same
    // project_id and the same recorded credential_ref (`ca1.credential_ref`).
    fs::copy(&orig_path, &copy_path).unwrap();

    // Open the copy and explicitly regenerate its CA.
    core.open_project(&copy_path).unwrap();
    let ca2 = core.regenerate_project_ca().unwrap();
    assert_eq!(ca2.generation, 2);
    assert_ne!(ca2.fingerprint_sha256, ca1.fingerprint_sha256);
    assert_ne!(ca2.credential_ref, ca1.credential_ref);
    assert!(matches!(core.trust_status(), TrustStatus::Ready { .. }));
    core.close_project().unwrap();

    // Both credential entries exist in the shared store.
    assert!(store.contains(&ca1.credential_ref));
    assert!(store.contains(&ca2.credential_ref));

    // Reopening the original project STILL finds its CA Ready and cryptographically valid!
    core.open_project(&orig_path).unwrap();
    match core.trust_status() {
        TrustStatus::Ready { identity, .. } => {
            assert_eq!(identity.fingerprint_sha256, ca1.fingerprint_sha256);
            assert_eq!(identity.credential_ref, ca1.credential_ref);
            assert_eq!(identity.generation, 1);
        }
        other => panic!("rotating a copy broke the original project's CA: {other:?}"),
    }
    let orig_secret = store.get(&ca1.credential_ref).unwrap();
    verify_private_key_matches_cert(&orig_secret, &ca1.certificate_der).unwrap();
    core.close_project().unwrap();

    // Reopening the copy STILL finds its regenerated CA Ready!
    core.open_project(&copy_path).unwrap();
    match core.trust_status() {
        TrustStatus::Ready { identity, .. } => {
            assert_eq!(identity.fingerprint_sha256, ca2.fingerprint_sha256);
            assert_eq!(identity.credential_ref, ca2.credential_ref);
            assert_eq!(identity.generation, 2);
        }
        other => panic!("copy did not keep regenerated CA: {other:?}"),
    }
}

#[test]
fn copied_project_reopened_with_empty_store_reports_actionable_rebind_and_preserves_fingerprint() {
    let dir = TempDir::new("missing-rebind");
    let machine_a_store = Arc::new(MemoryCredentialStore::with_backend_name("Machine A store"));
    let machine_b_store = Arc::new(MemoryCredentialStore::with_backend_name("Machine B store"));
    let orig_path = dir.join("machine-a.wbproj");
    let restored_path = dir.join("machine-b.wbproj");

    let mut core_a = WorkbenchCore::with_credential_store(machine_a_store.clone());
    core_a.create_project(&orig_path).unwrap();
    let ca1 = core_a.create_project_ca().unwrap();
    core_a.close_project().unwrap();

    fs::copy(&orig_path, &restored_path).unwrap();

    // Open restored copy on Machine B (empty credential store).
    let mut core_b = WorkbenchCore::with_credential_store(machine_b_store.clone());
    core_b.open_project(&restored_path).unwrap();
    match core_b.trust_status() {
        TrustStatus::MissingPrivateKey {
            identity,
            backend,
            message,
        } => {
            assert_eq!(*backend, "Machine B store");
            assert_eq!(identity.fingerprint_sha256, ca1.fingerprint_sha256);
            assert_eq!(identity.credential_ref, ca1.credential_ref);
            assert_eq!(identity.generation, 1);
            assert!(
                message.contains("regenerate") && message.contains(&ca1.credential_ref),
                "missing-key message must be actionable: {message}"
            );
        }
        other => panic!("expected MissingPrivateKey on empty store, got {other:?}"),
    }

    // Recorded public certificate is still inspectable and exportable before rebind.
    let pre_rebind_export = dir.join("recorded-public.crt");
    let receipt = core_b
        .export_project_ca_certificate(&pre_rebind_export, ExportFormat::Pem)
        .unwrap();
    assert_eq!(receipt.fingerprint_sha256, ca1.fingerprint_sha256);

    // Explicit regenerate/rebind creates a new keypair on Machine B and transitions to Ready.
    let ca2 = core_b.regenerate_project_ca().unwrap();
    assert_eq!(ca2.generation, 2);
    assert_ne!(ca2.fingerprint_sha256, ca1.fingerprint_sha256);
    assert!(machine_b_store.contains(&ca2.credential_ref));
    assert!(matches!(
        core_b.trust_status(),
        TrustStatus::Ready { identity, .. } if identity.fingerprint_sha256 == ca2.fingerprint_sha256
    ));
}

/// Privacy boundary verification per preflight
/// https://github.com/juliobsz/new-caido/issues/1#issuecomment-7556076947:
/// - Exercise the credential path with a fake store and distinguishable public
///   reference and private material.
/// - Scan DB + sidecars while open AND after close, exported public PEM/DER
///   (raw and decoded), and diagnostic/error/notification formatting.
/// - Prove the exact same scanner catches a deliberately persisted marker in a
///   disposable control project DB/WAL and export.
#[test]
fn privacy_boundary_keeps_private_material_out_of_db_sidecars_exports_and_diagnostics_with_positive_control()
 {
    let dir = TempDir::new("privacy");
    let store = Arc::new(MemoryCredentialStore::with_backend_name(
        "Privacy fake store",
    ));
    let project_path = dir.join("private-check.wbproj");

    let mut core = WorkbenchCore::with_credential_store(store.clone());
    core.create_project(&project_path).unwrap();
    let ca = core.create_project_ca().unwrap();
    let private_der = store.get(&ca.credential_ref).unwrap();
    assert!(private_der.len() > 64, "expected PKCS#8 ECDSA private key");

    // Extract the exact 32-byte secret ECDSA private scalar `d` from RFC 5915
    // ECPrivateKey inside PKCS#8 (`0x02 0x01 0x01 0x04 0x20 <32-byte d>`),
    // distinct from the trailing `[1] publicKey` BIT STRING which is public and
    // intentionally embedded in the X.509 certificate's SubjectPublicKeyInfo.
    let scalar_prefix = [0x02u8, 0x01, 0x01, 0x04, 0x20];
    let scalar_pos = private_der
        .windows(scalar_prefix.len())
        .position(|w| w == scalar_prefix)
        .expect("RFC 5915 ECPrivateKey version=1 + 32-byte privateKey OCTET STRING");
    let private_scalar = private_der
        [scalar_pos + scalar_prefix.len()..scalar_pos + scalar_prefix.len() + 32]
        .to_vec();
    assert_eq!(private_scalar.len(), 32);
    assert!(
        !ca.certificate_der
            .windows(private_scalar.len())
            .any(|w| w == private_scalar.as_slice()),
        "sanity check: private scalar must be absent from public certificate DER"
    );

    let needles: Vec<(&str, Vec<u8>)> = vec![
        ("pkcs8-full-der", private_der.to_vec()),
        ("ecdsa-private-scalar-32", private_scalar.clone()),
        ("pkcs8-full-hex", hex_lower(&private_der)),
        ("ecdsa-private-scalar-hex", hex_lower(&private_scalar)),
        ("pem-private-header", b"PRIVATE KEY".to_vec()),
    ];

    // Export public PEM and DER into the same directory while project is open.
    let pem_path = dir.join("exported.crt");
    let der_path = dir.join("exported.cer");
    core.export_project_ca_certificate(&pem_path, ExportFormat::Pem)
        .unwrap();
    core.export_project_ca_certificate(&der_path, ExportFormat::Der)
        .unwrap();

    // 1. Scan DB + `-wal` + `-shm` + `.lock` + exports WHILE OPEN.
    let open_hits = scan_directory_for_markers(dir.path(), &needles, true);
    assert!(
        open_hits.is_empty(),
        "private material leaked while project open: {open_hits:?}"
    );
    // Sanity check: the public reference IS present in the open DB/WAL (proving
    // our directory scan actually sees persisted rows!).
    let ref_needle = vec![("public-ref", ca.credential_ref.as_bytes().to_vec())];
    assert!(
        !scan_directory_for_markers(dir.path(), &ref_needle, true).is_empty(),
        "expected public credential_ref to be detectable in project files"
    );

    // 2. Scan diagnostics: Debug/Display of core, snapshot, status, identity,
    //    notifications, and TrustError.
    let snapshot = core.snapshot();
    let notifs = core.drain_notifications();
    let dup_err = core.create_project_ca().unwrap_err();
    let diag_blob =
        format!("{core:?}\n{snapshot:?}\n{notifs:?}\n{ca:?}\n{dup_err:?}\n{dup_err}\n{store:?}");
    let diag_hits = scan_bytes_for_markers(diag_blob.as_bytes(), &needles);
    assert!(
        diag_hits.is_empty(),
        "private material leaked into diagnostics: {diag_hits:?}"
    );
    assert!(
        notifs
            .notifications
            .iter()
            .any(|n| matches!(n, CoreNotification::TrustUpdated { .. }))
    );

    // 3. Close project (checkpoints WAL into main DB) and scan again.
    core.close_project().unwrap();
    let closed_hits = scan_directory_for_markers(dir.path(), &needles, false);
    assert!(
        closed_hits.is_empty(),
        "private material leaked after project close: {closed_hits:?}"
    );

    // 4. Positive control: deliberately persist `private_scalar` in a disposable
    //    control DB/WAL and verify the EXACT same scanner catches it!
    let control_dir = TempDir::new("privacy-control");
    let control_path = control_dir.join("control.wbproj");
    let control_proj = Project::create(&control_path).unwrap();
    control_proj.close().unwrap();
    {
        let conn = Connection::open(&control_path).unwrap();
        conn.execute_batch(
            "CREATE TABLE leak_probe (val BLOB NOT NULL);
             PRAGMA wal_autocheckpoint = 0;",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO leak_probe (val) VALUES (?1)",
            [&private_scalar],
        )
        .unwrap();
        let control_open_hits = scan_directory_for_markers(control_dir.path(), &needles, true);
        assert!(
            control_open_hits
                .iter()
                .any(|(_, label)| *label == "ecdsa-private-scalar-32"),
            "positive control scanner failed to detect deliberately persisted marker while open: {control_open_hits:?}"
        );
    }
    let control_closed_hits = scan_directory_for_markers(control_dir.path(), &needles, false);
    assert!(
        control_closed_hits
            .iter()
            .any(|(_, label)| *label == "ecdsa-private-scalar-32"),
        "positive control scanner failed to detect deliberately persisted marker after close: {control_closed_hits:?}"
    );
}

#[test]
fn partial_failures_rollback_cleanly_and_keep_prior_ca_intact() {
    let dir = TempDir::new("partial-fail");
    let store = Arc::new(FaultyStore::new());
    let project_path = dir.join("partial.wbproj");

    let mut core = WorkbenchCore::with_credential_store(store.clone());
    core.create_project(&project_path).unwrap();

    // Case A: OS store write fails during initial create -> DB has no CA row.
    store.set_fail_put(true);
    let err = core.create_project_ca().unwrap_err();
    assert!(matches!(
        err,
        TrustError::CredentialStore(CredentialStoreError {
            kind: CredentialStoreErrorKind::Unavailable,
            ..
        })
    ));
    assert_eq!(core.project_ca_identity().unwrap(), None);
    assert_eq!(core.trust_status(), &TrustStatus::NotConfigured);
    assert!(store.inner.is_empty());

    // Now succeed initial create.
    store.set_fail_put(false);
    let ca1 = core.create_project_ca().unwrap();
    assert_eq!(store.inner.len(), 1);

    // Case B: OS store write fails during regenerate -> CA #1 stays intact and Ready.
    store.set_fail_put(true);
    let err = core.regenerate_project_ca().unwrap_err();
    assert!(matches!(err, TrustError::CredentialStore(_)));
    assert_eq!(
        core.project_ca_identity()
            .unwrap()
            .unwrap()
            .fingerprint_sha256,
        ca1.fingerprint_sha256
    );
    assert!(matches!(
        core.trust_status(),
        TrustStatus::Ready { identity, .. } if identity.fingerprint_sha256 == ca1.fingerprint_sha256
    ));
    store.set_fail_put(false);
}

#[cfg(feature = "test-faults")]
#[test]
fn sqlite_commit_failure_rolls_back_new_credential_and_reports_cleanup_error() {
    let dir = TempDir::new("partial-fail-sqlite");
    let store = Arc::new(FaultyStore::new());
    let project_path = dir.join("partial-sqlite.wbproj");

    let mut core = WorkbenchCore::with_credential_store(store.clone());
    core.create_project(&project_path).unwrap();
    let ca1 = core.create_project_ca().unwrap();
    assert_eq!(store.inner.len(), 1);

    // Case C: OS store write succeeds, then SQLite commit fails -> newly created
    // credential reference is deleted from store (no orphan!) and CA #1 stays intact!
    core.fail_next_ca_store_for_test().unwrap();
    let err = core.regenerate_project_ca().unwrap_err();
    assert!(matches!(
        err,
        TrustError::Storage {
            credential_cleanup_error: None,
            ..
        }
    ));
    assert_eq!(
        store.inner.references(),
        vec![ca1.credential_ref.clone()],
        "uncommitted new credential ref must be rolled back without touching old ref"
    );
    assert_eq!(
        core.project_ca_identity()
            .unwrap()
            .unwrap()
            .fingerprint_sha256,
        ca1.fingerprint_sha256
    );
    assert!(matches!(
        core.trust_status(),
        TrustStatus::Ready { identity, .. } if identity.fingerprint_sha256 == ca1.fingerprint_sha256
    ));

    // Case D: SQLite commit fails AND cleanup delete also fails -> error reports
    // cleanup failure cleanly and CA #1 remains intact in DB.
    store.set_fail_delete(true);
    core.fail_next_ca_store_for_test().unwrap();
    let err = core.regenerate_project_ca().unwrap_err();
    assert!(matches!(
        err,
        TrustError::Storage {
            credential_cleanup_error: Some(_),
            ..
        }
    ));
    assert_eq!(
        core.project_ca_identity()
            .unwrap()
            .unwrap()
            .fingerprint_sha256,
        ca1.fingerprint_sha256
    );
    store.set_fail_delete(false);
}

#[test]
fn key_mismatch_and_store_unavailable_report_actionable_states_and_recover() {
    let dir = TempDir::new("mismatch-unavail");
    let store = Arc::new(FaultyStore::new());
    let project_path = dir.join("recover.wbproj");

    let mut core = WorkbenchCore::with_credential_store(store.clone());
    core.create_project(&project_path).unwrap();
    let ca1 = core.create_project_ca().unwrap();
    core.close_project().unwrap();

    // Simulate locked/unavailable OS store on open: project still opens,
    // recorded fingerprint is preserved, and status is StoreUnavailable.
    store.set_fail_get_unavailable(true);
    core.open_project(&project_path).unwrap();
    match core.trust_status() {
        TrustStatus::StoreUnavailable {
            identity: Some(id),
            reason,
            ..
        } => {
            assert_eq!(id.fingerprint_sha256, ca1.fingerprint_sha256);
            assert!(reason.contains("locked"));
        }
        other => panic!("expected StoreUnavailable with preserved identity, got {other:?}"),
    }

    // Unlock store and refresh -> transitions cleanly back to Ready!
    store.set_fail_get_unavailable(false);
    let refreshed = core.refresh_trust_status().unwrap();
    assert!(matches!(
        refreshed,
        TrustStatus::Ready { identity, .. } if identity.fingerprint_sha256 == ca1.fingerprint_sha256
    ));

    // Corrupt stored private key -> KeyMismatch with preserved fingerprint.
    store.corrupt_entry(&ca1.credential_ref, b"not-a-valid-pkcs8-key".to_vec());
    let mismatched = core.refresh_trust_status().unwrap();
    match mismatched {
        TrustStatus::KeyMismatch {
            identity, message, ..
        } => {
            assert_eq!(identity.fingerprint_sha256, ca1.fingerprint_sha256);
            assert!(message.contains("Regenerate"));
        }
        other => panic!("expected KeyMismatch, got {other:?}"),
    }

    // Explicit regenerate rebinds a fresh matching keypair -> Ready.
    let ca2 = core.regenerate_project_ca().unwrap();
    assert_eq!(ca2.generation, 2);
    assert_ne!(ca2.fingerprint_sha256, ca1.fingerprint_sha256);
    verify_certificate_der(&ca2.certificate_der, &ca2.fingerprint_sha256).unwrap();
    assert!(matches!(core.trust_status(), TrustStatus::Ready { .. }));
}

#[test]
fn stale_refresh_after_regeneration_or_newer_refresh_is_discarded_and_matches_export() {
    let dir = TempDir::new("stale-refresh");
    let store = Arc::new(FaultyStore::new());
    let project_path = dir.join("stale-refresh.wbproj");

    let mut core = WorkbenchCore::with_credential_store(store.clone());
    core.create_project(&project_path).unwrap();
    let ca1 = core.create_project_ca().unwrap();
    assert_eq!(ca1.generation, 1);

    // Start two refreshes against gen #1 before regeneration begins.
    let stale_during_regen = core.begin_refresh_trust().unwrap();
    let stale_after_regen = core.begin_refresh_trust().unwrap();

    // Start regeneration off-thread: new refreshes while a trust mutation is in
    // flight are refused, and a stale refresh finishing mid-mutation is ignored.
    let regen_job = core.begin_regenerate_ca().unwrap();
    assert!(matches!(
        core.begin_refresh_trust(),
        Err(TrustError::ActionInProgress { .. })
    ));
    let _ = core.drain_notifications();
    let during_outcome = stale_during_regen.run();
    let _ = core.finish_trust_refresh(during_outcome);
    assert!(core.trust_busy());
    assert!(
        core.drain_notifications().notifications.is_empty(),
        "stale refresh completing during in-flight regeneration must emit no update"
    );

    // Finish regeneration -> gen #2 Ready while gen #1's credential ref remains
    // preserved in the store for copy isolation.
    let ca2 = core.finish_trust_job(regen_job.run()).unwrap();
    assert_eq!(ca2.generation, 2);
    assert_ne!(ca2.fingerprint_sha256, ca1.fingerprint_sha256);
    assert!(
        store.inner.contains(&ca1.credential_ref),
        "copy isolation must preserve gen #1 credential reference"
    );
    assert!(store.inner.contains(&ca2.credential_ref));
    let _ = core.drain_notifications();

    // Complete the pre-regeneration refresh after gen #2 is Ready. Because gen #1's
    // key still exists in the store, the stale refresh evaluates to Ready(gen #1),
    // yet must be discarded so active state and export remain on gen #2.
    let stale_outcome = stale_after_regen.run();
    let status = core.finish_trust_refresh(stale_outcome);
    assert!(
        matches!(
            &status,
            TrustStatus::Ready { identity, .. }
                if identity.generation == 2 && identity.fingerprint_sha256 == ca2.fingerprint_sha256
        ),
        "stale gen #1 refresh must not overwrite gen #2 Ready status: {status:?}"
    );
    assert_eq!(core.trust_status(), &status);
    assert!(
        core.drain_notifications().notifications.is_empty(),
        "discarded stale refresh must not emit TrustUpdated"
    );

    let export_gen2 = dir.join("gen2.crt");
    let receipt2 = core
        .export_project_ca_certificate(&export_gen2, ExportFormat::Pem)
        .unwrap();
    let active_gen2 = core.trust_status().identity().unwrap();
    assert_eq!(receipt2.fingerprint_sha256, active_gen2.fingerprint_sha256);
    let pem2 = fs::read(&export_gen2).unwrap();
    verify_public_export_bytes(&pem2, ExportFormat::Pem, &active_gen2.fingerprint_sha256).unwrap();

    // Also cover MissingPrivateKey -> begin refresh -> rebind -> finish stale refresh.
    core.close_project().unwrap();
    let empty_store = Arc::new(FaultyStore::new());
    let mut reopened = WorkbenchCore::with_credential_store(empty_store.clone());
    reopened.open_project(&project_path).unwrap();
    assert!(matches!(
        reopened.trust_status(),
        TrustStatus::MissingPrivateKey { identity, .. }
            if identity.generation == 2 && identity.fingerprint_sha256 == ca2.fingerprint_sha256
    ));
    let stale_missing_refresh = reopened.begin_refresh_trust().unwrap();
    let ca3 = reopened.regenerate_project_ca().unwrap();
    assert_eq!(ca3.generation, 3);
    let _ = reopened.drain_notifications();
    let after_missing = reopened.finish_trust_refresh(stale_missing_refresh.run());
    assert!(
        matches!(
            &after_missing,
            TrustStatus::Ready { identity, .. }
                if identity.generation == 3 && identity.fingerprint_sha256 == ca3.fingerprint_sha256
        ),
        "stale MissingPrivateKey refresh must not overwrite rebound gen #3: {after_missing:?}"
    );
    assert!(reopened.drain_notifications().notifications.is_empty());

    // Out-of-order concurrent refreshes: an older StoreUnavailable check finishing
    // after a newer Ready check must not downgrade Ready back to StoreUnavailable.
    empty_store.set_fail_get_unavailable(true);
    let slow_unavail = reopened.begin_refresh_trust().unwrap().run();
    empty_store.set_fail_get_unavailable(false);
    let fast_ready = reopened.begin_refresh_trust().unwrap().run();
    let ready_status = reopened.finish_trust_refresh(fast_ready);
    assert!(matches!(
        &ready_status,
        TrustStatus::Ready { identity, .. } if identity.fingerprint_sha256 == ca3.fingerprint_sha256
    ));
    let _ = reopened.drain_notifications();
    let after_slow = reopened.finish_trust_refresh(slow_unavail);
    assert!(matches!(
        &after_slow,
        TrustStatus::Ready { identity, .. } if identity.fingerprint_sha256 == ca3.fingerprint_sha256
    ));
    assert!(reopened.drain_notifications().notifications.is_empty());

    let export_gen3 = dir.join("gen3.crt");
    let receipt3 = reopened
        .export_project_ca_certificate(&export_gen3, ExportFormat::Pem)
        .unwrap();
    let active_gen3 = reopened.trust_status().identity().unwrap();
    assert_eq!(receipt3.fingerprint_sha256, active_gen3.fingerprint_sha256);
    let pem3 = fs::read(&export_gen3).unwrap();
    verify_public_export_bytes(&pem3, ExportFormat::Pem, &active_gen3.fingerprint_sha256).unwrap();
}

/// Guard that deletes test-owned OS credential entries even if a test panics.
struct OsCredCleanup {
    store: Arc<PlatformCredentialStore>,
    refs: Vec<String>,
}

impl Drop for OsCredCleanup {
    fn drop(&mut self) {
        for r in &self.refs {
            let _ = self.store.delete(r);
        }
    }
}

/// Exercises the REAL native OS credential store using an isolated test-owned
/// namespace (`workbench.local-ca-test-<pid>`) and guaranteed RAII cleanup.
/// Never reads, modifies, or deletes production or unrelated OS credentials.
#[test]
fn real_os_credential_store_end_to_end_with_isolated_test_namespace() {
    let dir = TempDir::new("real-os-cred");
    let namespace = format!("workbench.local-ca-test-{}", process::id());
    let store = Arc::new(PlatformCredentialStore::with_namespace(namespace));
    let mut cleanup = OsCredCleanup {
        store: store.clone(),
        refs: Vec::new(),
    };

    let project_path = dir.join("real-os.wbproj");
    let mut core = WorkbenchCore::with_credential_store(store.clone());
    core.create_project(&project_path).unwrap();

    match core.create_project_ca() {
        Ok(ca1) => {
            cleanup.refs.push(ca1.credential_ref.clone());
            assert_eq!(ca1.generation, 1);
            assert!(matches!(core.trust_status(), TrustStatus::Ready { .. }));

            // Reopen and verify the real OS credential store returns the matching key.
            core.close_project().unwrap();
            core.open_project(&project_path).unwrap();
            match core.trust_status() {
                TrustStatus::Ready { identity, .. } => {
                    assert_eq!(identity.fingerprint_sha256, ca1.fingerprint_sha256);
                    assert_eq!(identity.credential_ref, ca1.credential_ref);
                }
                other => panic!("expected Ready from real OS store on reopen, got {other:?}"),
            }

            // Export public PEM and verify no private material leaks.
            let pem_path = dir.join("real-os-ca.crt");
            core.export_project_ca_certificate(&pem_path, ExportFormat::Pem)
                .unwrap();
            let pem_bytes = fs::read(&pem_path).unwrap();
            verify_public_export_bytes(&pem_bytes, ExportFormat::Pem, &ca1.fingerprint_sha256)
                .unwrap();

            // Regenerate and verify both refs exist in real OS store, then clean up.
            let ca2 = core.regenerate_project_ca().unwrap();
            cleanup.refs.push(ca2.credential_ref.clone());
            assert_eq!(ca2.generation, 2);
            assert_ne!(ca2.fingerprint_sha256, ca1.fingerprint_sha256);
            assert!(
                store.get(&ca1.credential_ref).is_ok(),
                "real OS store must still hold previous reference after regenerate"
            );
            assert!(store.get(&ca2.credential_ref).is_ok());

            // Delete gen 2 entry and verify refresh reports MissingPrivateKey while
            // preserving gen 2's fingerprint.
            store.delete(&ca2.credential_ref).unwrap();
            let status = core.refresh_trust_status().unwrap();
            assert!(matches!(
                status,
                TrustStatus::MissingPrivateKey { identity, .. }
                    if identity.fingerprint_sha256 == ca2.fingerprint_sha256
            ));
        }
        Err(TrustError::CredentialStore(err))
            if cfg!(target_os = "linux") && err.kind == CredentialStoreErrorKind::Unavailable =>
        {
            // Headless Linux without a running D-Bus Secret Service daemon must
            // fail cleanly with Unavailable and NEVER fall back to plaintext disk.
            assert_eq!(core.project_ca_identity().unwrap(), None);
            assert_eq!(core.trust_status(), &TrustStatus::NotConfigured);
        }
        Err(other) => {
            panic!(
                "real OS credential store ({}) failed unexpectedly: {other}",
                store.backend_name()
            );
        }
    }
}
