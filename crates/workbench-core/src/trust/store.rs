//! Platform credential store abstraction for local CA private material (M3.1).
//!
//! Private key material is persisted ONLY in the OS credential facility:
//! - Windows: Windows Credential Manager (`CredWriteW` / `CredReadW` / `CredDeleteW`)
//! - macOS: macOS Keychain Services (`security-framework` generic passwords)
//! - Linux: Secret Service API (`org.freedesktop.secrets`, e.g., GNOME Keyring / KWallet)
//!
//! When the OS credential facility is unavailable or locked, operations fail
//! with [`CredentialStoreErrorKind::Unavailable`] and never fall back to
//! plaintext files on disk.

use std::collections::HashMap;
use std::fmt;
use std::sync::Mutex;

use zeroize::Zeroizing;

/// Default credential service namespace, kept independent of the working
/// repository slug per `CONTEXT.md`.
pub const DEFAULT_CREDENTIAL_NAMESPACE: &str = "workbench.local-ca";

/// Classification of a credential store failure.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CredentialStoreErrorKind {
    /// No credential exists under the requested reference.
    NotFound,
    /// The OS credential facility is unavailable, unconfigured, or locked.
    Unavailable,
    /// Access to the credential entry was denied by the OS or user.
    AccessDenied,
    /// The secret payload exceeds the OS backend's size limit.
    SizeLimitExceeded,
    /// Another OS or backend failure occurred.
    Platform,
}

/// Actionable credential store failure. Never embeds secret bytes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CredentialStoreError {
    pub backend: &'static str,
    pub kind: CredentialStoreErrorKind,
    pub message: String,
}

impl CredentialStoreError {
    pub fn new(
        backend: &'static str,
        kind: CredentialStoreErrorKind,
        message: impl Into<String>,
    ) -> Self {
        Self {
            backend,
            kind,
            message: message.into(),
        }
    }

    pub fn not_found(backend: &'static str, reference: &str) -> Self {
        Self::new(
            backend,
            CredentialStoreErrorKind::NotFound,
            format!("no credential found in {backend} for reference '{reference}'"),
        )
    }

    pub fn unavailable(backend: &'static str, detail: impl Into<String>) -> Self {
        Self::new(backend, CredentialStoreErrorKind::Unavailable, detail)
    }
}

impl fmt::Display for CredentialStoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}: {}", self.backend, self.message)
    }
}

impl std::error::Error for CredentialStoreError {}

/// Storage interface for OS-protected private material referenced by a project.
///
/// Implementations must NEVER log or include secret bytes in error messages or
/// `Debug` output.
pub trait CredentialStore: Send + Sync + fmt::Debug {
    /// Human-readable platform backend name (e.g. `"Windows Credential Manager"`).
    fn backend_name(&self) -> &'static str;

    /// Stores `secret` under opaque `reference`, creating or replacing that
    /// specific reference only.
    fn put(&self, reference: &str, secret: &[u8]) -> Result<(), CredentialStoreError>;

    /// Loads the secret stored under `reference`.
    fn get(&self, reference: &str) -> Result<Zeroizing<Vec<u8>>, CredentialStoreError>;

    /// Deletes the secret stored under `reference`.
    fn delete(&self, reference: &str) -> Result<(), CredentialStoreError>;
}

/// Production OS-native credential store.
///
/// Uses a configurable service namespace so tests can isolate test-owned
/// entries without touching production or unrelated OS credentials.
#[derive(Clone, Debug)]
pub struct PlatformCredentialStore {
    namespace: String,
}

impl Default for PlatformCredentialStore {
    fn default() -> Self {
        Self::new()
    }
}

impl PlatformCredentialStore {
    /// Creates a platform credential store using [`DEFAULT_CREDENTIAL_NAMESPACE`].
    pub fn new() -> Self {
        Self {
            namespace: DEFAULT_CREDENTIAL_NAMESPACE.to_string(),
        }
    }

    /// Creates a platform credential store scoped to a custom namespace
    /// (for isolated test-owned entries).
    pub fn with_namespace(namespace: impl Into<String>) -> Self {
        let ns = namespace.into();
        assert!(
            !ns.trim().is_empty(),
            "credential namespace must be non-empty"
        );
        Self { namespace: ns }
    }

    pub fn namespace(&self) -> &str {
        &self.namespace
    }
}

impl CredentialStore for PlatformCredentialStore {
    fn backend_name(&self) -> &'static str {
        platform::BACKEND_NAME
    }

    fn put(&self, reference: &str, secret: &[u8]) -> Result<(), CredentialStoreError> {
        validate_reference(self.backend_name(), reference)?;
        platform::put(&self.namespace, reference, secret)
    }

    fn get(&self, reference: &str) -> Result<Zeroizing<Vec<u8>>, CredentialStoreError> {
        validate_reference(self.backend_name(), reference)?;
        platform::get(&self.namespace, reference)
    }

    fn delete(&self, reference: &str) -> Result<(), CredentialStoreError> {
        validate_reference(self.backend_name(), reference)?;
        platform::delete(&self.namespace, reference)
    }
}

fn validate_reference(backend: &'static str, reference: &str) -> Result<(), CredentialStoreError> {
    if reference.is_empty()
        || reference.len() > 256
        || !reference
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(CredentialStoreError::new(
            backend,
            CredentialStoreErrorKind::Platform,
            "invalid credential reference format",
        ));
    }
    Ok(())
}

/// Process-local in-memory credential store for deterministic tests and
/// simulated multi-machine / missing-store verification.
///
/// `Debug` intentionally omits secret bytes and reports only the entry count.
pub struct MemoryCredentialStore {
    backend: &'static str,
    entries: Mutex<HashMap<String, Zeroizing<Vec<u8>>>>,
}

impl Default for MemoryCredentialStore {
    fn default() -> Self {
        Self::new()
    }
}

impl fmt::Debug for MemoryCredentialStore {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let count = self.entries.lock().map(|g| g.len()).unwrap_or_default();
        f.debug_struct("MemoryCredentialStore")
            .field("backend", &self.backend)
            .field("entry_count", &count)
            .finish()
    }
}

impl MemoryCredentialStore {
    pub fn new() -> Self {
        Self::with_backend_name("In-memory test credential store")
    }

    pub fn with_backend_name(backend: &'static str) -> Self {
        Self {
            backend,
            entries: Mutex::new(HashMap::new()),
        }
    }

    /// Number of stored credential references.
    pub fn len(&self) -> usize {
        self.entries.lock().unwrap_or_else(|p| p.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Whether `reference` is currently stored.
    pub fn contains(&self, reference: &str) -> bool {
        self.entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(reference)
    }

    /// Lists currently stored public references (never secrets).
    pub fn references(&self) -> Vec<String> {
        let mut refs: Vec<String> = self
            .entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .keys()
            .cloned()
            .collect();
        refs.sort();
        refs
    }
}

impl CredentialStore for MemoryCredentialStore {
    fn backend_name(&self) -> &'static str {
        self.backend
    }

    fn put(&self, reference: &str, secret: &[u8]) -> Result<(), CredentialStoreError> {
        validate_reference(self.backend, reference)?;
        self.entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(reference.to_string(), Zeroizing::new(secret.to_vec()));
        Ok(())
    }

    fn get(&self, reference: &str) -> Result<Zeroizing<Vec<u8>>, CredentialStoreError> {
        validate_reference(self.backend, reference)?;
        self.entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(reference)
            .cloned()
            .ok_or_else(|| CredentialStoreError::not_found(self.backend, reference))
    }

    fn delete(&self, reference: &str) -> Result<(), CredentialStoreError> {
        validate_reference(self.backend, reference)?;
        self.entries
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(reference)
            .map(|_| ())
            .ok_or_else(|| CredentialStoreError::not_found(self.backend, reference))
    }
}

// --- Platform-specific implementations --------------------------------------

#[cfg(target_os = "windows")]
mod platform {
    use std::ffi::OsStr;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr;

    use windows_sys::Win32::Foundation::{
        ERROR_ACCESS_DENIED, ERROR_NO_SUCH_LOGON_SESSION, ERROR_NOT_FOUND,
    };
    use windows_sys::Win32::Security::Credentials::{
        CRED_MAX_CREDENTIAL_BLOB_SIZE, CRED_PERSIST_LOCAL_MACHINE, CRED_TYPE_GENERIC, CREDENTIALW,
        CredDeleteW, CredFree, CredReadW, CredWriteW,
    };
    use zeroize::Zeroizing;

    use super::{CredentialStoreError, CredentialStoreErrorKind};

    pub(super) const BACKEND_NAME: &str = "Windows Credential Manager";

    fn wide(text: &str) -> Vec<u16> {
        OsStr::new(text).encode_wide().chain(Some(0)).collect()
    }

    fn target_name(namespace: &str, reference: &str) -> String {
        format!("{namespace}:{reference}")
    }

    fn map_win_error(err: io::Error, reference: &str, op: &str) -> CredentialStoreError {
        let code = err.raw_os_error().map(|c| c as u32);
        match code {
            Some(c) if c == ERROR_NOT_FOUND => {
                CredentialStoreError::not_found(BACKEND_NAME, reference)
            }
            Some(c) if c == ERROR_ACCESS_DENIED => CredentialStoreError::new(
                BACKEND_NAME,
                CredentialStoreErrorKind::AccessDenied,
                format!("access denied while attempting to {op} credential '{reference}' ({err})"),
            ),
            Some(c) if c == ERROR_NO_SUCH_LOGON_SESSION => CredentialStoreError::unavailable(
                BACKEND_NAME,
                format!(
                    "Windows logon session does not support Credential Manager while trying to {op} '{reference}' ({err})"
                ),
            ),
            _ => CredentialStoreError::new(
                BACKEND_NAME,
                CredentialStoreErrorKind::Platform,
                format!("could not {op} credential '{reference}': {err}"),
            ),
        }
    }

    pub(super) fn put(
        namespace: &str,
        reference: &str,
        secret: &[u8],
    ) -> Result<(), CredentialStoreError> {
        let max_len = CRED_MAX_CREDENTIAL_BLOB_SIZE as usize;
        if secret.len() > max_len {
            return Err(CredentialStoreError::new(
                BACKEND_NAME,
                CredentialStoreErrorKind::SizeLimitExceeded,
                format!(
                    "private material ({} bytes) exceeds Windows Credential Manager limit ({max_len} bytes)",
                    secret.len()
                ),
            ));
        }

        let mut target = wide(&target_name(namespace, reference));
        let mut user = wide(namespace);
        let mut comment = wide("Local project inspection CA private key (do not share)");
        // Make a zeroized mutable copy for the Win32 CREDENTIALW struct pointer.
        let mut blob = Zeroizing::new(secret.to_vec());

        let cred = CREDENTIALW {
            Flags: 0,
            Type: CRED_TYPE_GENERIC,
            TargetName: target.as_mut_ptr(),
            Comment: comment.as_mut_ptr(),
            LastWritten: windows_sys::Win32::Foundation::FILETIME {
                dwLowDateTime: 0,
                dwHighDateTime: 0,
            },
            CredentialBlobSize: u32::try_from(blob.len()).expect("checked <= max_len"),
            CredentialBlob: if blob.is_empty() {
                ptr::null_mut()
            } else {
                blob.as_mut_ptr()
            },
            Persist: CRED_PERSIST_LOCAL_MACHINE,
            AttributeCount: 0,
            Attributes: ptr::null_mut(),
            TargetAlias: ptr::null_mut(),
            UserName: user.as_mut_ptr(),
        };

        // SAFETY: `target`, `user`, `comment`, and `blob` remain valid for the
        // duration of `CredWriteW`.
        let ok = unsafe { CredWriteW(&cred, 0) };
        if ok == 0 {
            Err(map_win_error(
                io::Error::last_os_error(),
                reference,
                "store",
            ))
        } else {
            Ok(())
        }
    }

    pub(super) fn get(
        namespace: &str,
        reference: &str,
    ) -> Result<Zeroizing<Vec<u8>>, CredentialStoreError> {
        let target = wide(&target_name(namespace, reference));
        let mut cred_ptr: *mut CREDENTIALW = ptr::null_mut();
        // SAFETY: `target` is NUL-terminated UTF-16; `cred_ptr` receives an
        // OS-allocated `CREDENTIALW` freed via `CredFree` below.
        let ok = unsafe { CredReadW(target.as_ptr(), CRED_TYPE_GENERIC, 0, &mut cred_ptr) };
        if ok == 0 {
            return Err(map_win_error(io::Error::last_os_error(), reference, "read"));
        }
        if cred_ptr.is_null() {
            return Err(CredentialStoreError::not_found(BACKEND_NAME, reference));
        }

        // SAFETY: `cred_ptr` was returned by `CredReadW` and is non-null.
        let secret = unsafe {
            let cred = &*cred_ptr;
            let len = cred.CredentialBlobSize as usize;
            let bytes = if len == 0 || cred.CredentialBlob.is_null() {
                Vec::new()
            } else {
                std::slice::from_raw_parts(cred.CredentialBlob, len).to_vec()
            };
            // Wipe the OS-allocated blob before releasing it.
            if len > 0 && !cred.CredentialBlob.is_null() {
                ptr::write_bytes(cred.CredentialBlob, 0, len);
            }
            CredFree(cred_ptr.cast());
            Zeroizing::new(bytes)
        };
        Ok(secret)
    }

    pub(super) fn delete(namespace: &str, reference: &str) -> Result<(), CredentialStoreError> {
        let target = wide(&target_name(namespace, reference));
        // SAFETY: `target` is NUL-terminated UTF-16.
        let ok = unsafe { CredDeleteW(target.as_ptr(), CRED_TYPE_GENERIC, 0) };
        if ok == 0 {
            Err(map_win_error(
                io::Error::last_os_error(),
                reference,
                "delete",
            ))
        } else {
            Ok(())
        }
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use security_framework::passwords::{
        PasswordOptions, delete_generic_password, generic_password, set_generic_password,
    };
    use zeroize::Zeroizing;

    use super::{CredentialStoreError, CredentialStoreErrorKind};

    pub(super) const BACKEND_NAME: &str = "macOS Keychain";

    // Apple Security Framework OSStatus constants.
    const ERR_SEC_USER_CANCELED: i32 = -128;
    const ERR_SEC_AUTH_FAILED: i32 = -25293;
    const ERR_SEC_NO_SUCH_KEYCHAIN: i32 = -25294;
    const ERR_SEC_ITEM_NOT_FOUND: i32 = -25300;
    const ERR_SEC_INTERACTION_NOT_ALLOWED: i32 = -25308;

    fn map_mac_error(
        err: security_framework::base::Error,
        reference: &str,
        op: &str,
    ) -> CredentialStoreError {
        match err.code() {
            ERR_SEC_ITEM_NOT_FOUND => CredentialStoreError::not_found(BACKEND_NAME, reference),
            ERR_SEC_INTERACTION_NOT_ALLOWED | ERR_SEC_NO_SUCH_KEYCHAIN => {
                CredentialStoreError::unavailable(
                    BACKEND_NAME,
                    format!(
                        "macOS Keychain is locked or unavailable while trying to {op} '{reference}' ({err}); unlock your login keychain and retry"
                    ),
                )
            }
            ERR_SEC_AUTH_FAILED | ERR_SEC_USER_CANCELED => CredentialStoreError::new(
                BACKEND_NAME,
                CredentialStoreErrorKind::AccessDenied,
                format!("macOS Keychain denied access to {op} '{reference}' ({err})"),
            ),
            _ => CredentialStoreError::new(
                BACKEND_NAME,
                CredentialStoreErrorKind::Platform,
                format!("could not {op} '{reference}' in macOS Keychain: {err}"),
            ),
        }
    }

    pub(super) fn put(
        namespace: &str,
        reference: &str,
        secret: &[u8],
    ) -> Result<(), CredentialStoreError> {
        set_generic_password(namespace, reference, secret)
            .map_err(|err| map_mac_error(err, reference, "store"))
    }

    pub(super) fn get(
        namespace: &str,
        reference: &str,
    ) -> Result<Zeroizing<Vec<u8>>, CredentialStoreError> {
        let options = PasswordOptions::new_generic_password(namespace, reference);
        generic_password(options)
            .map(Zeroizing::new)
            .map_err(|err| map_mac_error(err, reference, "read"))
    }

    pub(super) fn delete(namespace: &str, reference: &str) -> Result<(), CredentialStoreError> {
        delete_generic_password(namespace, reference)
            .map_err(|err| map_mac_error(err, reference, "delete"))
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::collections::HashMap;
    use std::future::Future;

    use secret_service::{EncryptionType, Error as SsError, SecretService};
    use zeroize::Zeroizing;

    use super::{CredentialStoreError, CredentialStoreErrorKind};

    pub(super) const BACKEND_NAME: &str = "Linux Secret Service";

    const APP_ATTR: &str = "workbench-core";

    fn run_async<F, T>(fut: F) -> Result<T, CredentialStoreError>
    where
        F: Future<Output = Result<T, CredentialStoreError>> + Send + 'static,
        T: Send + 'static,
    {
        if tokio::runtime::Handle::try_current().is_ok() {
            // Avoid nesting a Tokio runtime on an async worker thread.
            std::thread::spawn(move || run_on_fresh_runtime(fut))
                .join()
                .map_err(|_| {
                    CredentialStoreError::new(
                        BACKEND_NAME,
                        CredentialStoreErrorKind::Platform,
                        "Secret Service helper thread panicked",
                    )
                })?
        } else {
            run_on_fresh_runtime(fut)
        }
    }

    fn run_on_fresh_runtime<F, T>(fut: F) -> Result<T, CredentialStoreError>
    where
        F: Future<Output = Result<T, CredentialStoreError>>,
    {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|err| {
                CredentialStoreError::unavailable(
                    BACKEND_NAME,
                    format!("could not start D-Bus runtime: {err}"),
                )
            })?;
        rt.block_on(fut)
    }

    fn map_ss_error(err: SsError, reference: &str, op: &str) -> CredentialStoreError {
        match err {
            SsError::NoResult => CredentialStoreError::not_found(BACKEND_NAME, reference),
            SsError::Locked => CredentialStoreError::unavailable(
                BACKEND_NAME,
                format!(
                    "Linux Secret Service keyring is locked while trying to {op} '{reference}'; unlock your desktop keyring (e.g., GNOME Keyring or KWallet) and retry"
                ),
            ),
            SsError::Unavailable => CredentialStoreError::unavailable(
                BACKEND_NAME,
                format!(
                    "Linux Secret Service (D-Bus org.freedesktop.secrets, e.g., GNOME Keyring or KWallet) is unavailable while trying to {op} '{reference}'; private material was not written to disk"
                ),
            ),
            SsError::Prompt | SsError::PromptDisconnected => CredentialStoreError::new(
                BACKEND_NAME,
                CredentialStoreErrorKind::AccessDenied,
                format!("Secret Service prompt was dismissed while trying to {op} '{reference}'"),
            ),
            SsError::Zbus(e) => CredentialStoreError::unavailable(
                BACKEND_NAME,
                format!(
                    "could not reach Linux Secret Service over D-Bus while trying to {op} '{reference}' ({e}); ensure a Secret Service daemon (GNOME Keyring or KWallet) is running"
                ),
            ),
            SsError::ZbusFdo(e) => CredentialStoreError::unavailable(
                BACKEND_NAME,
                format!("Linux Secret Service D-Bus error while trying to {op} '{reference}': {e}"),
            ),
            other => CredentialStoreError::new(
                BACKEND_NAME,
                CredentialStoreErrorKind::Platform,
                format!("Secret Service failed to {op} '{reference}': {other}"),
            ),
        }
    }

    fn attrs<'a>(namespace: &'a str, reference: &'a str) -> HashMap<&'a str, &'a str> {
        HashMap::from([
            ("application", APP_ATTR),
            ("service", namespace),
            ("account", reference),
        ])
    }

    fn map_collection_error(err: SsError, reference: &str, op: &str) -> CredentialStoreError {
        if matches!(err, SsError::NoResult) {
            return CredentialStoreError::unavailable(
                BACKEND_NAME,
                format!(
                    "Linux Secret Service has no available keyring collection while trying to {op} '{reference}'; unlock or initialize your desktop keyring (e.g., GNOME Keyring or KWallet) and retry"
                ),
            );
        }
        map_ss_error(err, reference, op)
    }

    pub(super) fn put(
        namespace: &str,
        reference: &str,
        secret: &[u8],
    ) -> Result<(), CredentialStoreError> {
        let namespace = namespace.to_string();
        let reference = reference.to_string();
        let secret = Zeroizing::new(secret.to_vec());
        run_async(async move {
            let ss = SecretService::connect(EncryptionType::Dh)
                .await
                .map_err(|e| map_ss_error(e, &reference, "store"))?;
            let collection = ss
                .get_any_collection()
                .await
                .map_err(|e| map_collection_error(e, &reference, "store"))?;
            collection
                .ensure_unlocked()
                .await
                .map_err(|e| map_ss_error(e, &reference, "store"))?;
            let label = format!("HTTP Inspection Workbench Local CA ({reference})");
            collection
                .create_item(
                    &label,
                    attrs(&namespace, &reference),
                    &secret,
                    true,
                    "application/octet-stream",
                )
                .await
                .map_err(|e| map_ss_error(e, &reference, "store"))?;
            Ok(())
        })
    }

    pub(super) fn get(
        namespace: &str,
        reference: &str,
    ) -> Result<Zeroizing<Vec<u8>>, CredentialStoreError> {
        let namespace = namespace.to_string();
        let reference = reference.to_string();
        run_async(async move {
            let ss = SecretService::connect(EncryptionType::Dh)
                .await
                .map_err(|e| map_ss_error(e, &reference, "read"))?;
            let collection = ss
                .get_any_collection()
                .await
                .map_err(|e| map_collection_error(e, &reference, "read"))?;
            collection
                .ensure_unlocked()
                .await
                .map_err(|e| map_ss_error(e, &reference, "read"))?;
            let items = collection
                .search_items(attrs(&namespace, &reference))
                .await
                .map_err(|e| map_ss_error(e, &reference, "read"))?;
            let Some(item) = items.first() else {
                return Err(CredentialStoreError::not_found(BACKEND_NAME, &reference));
            };
            let secret = item
                .get_secret()
                .await
                .map_err(|e| map_ss_error(e, &reference, "read"))?;
            Ok(Zeroizing::new(secret))
        })
    }

    pub(super) fn delete(namespace: &str, reference: &str) -> Result<(), CredentialStoreError> {
        let namespace = namespace.to_string();
        let reference = reference.to_string();
        run_async(async move {
            let ss = SecretService::connect(EncryptionType::Dh)
                .await
                .map_err(|e| map_ss_error(e, &reference, "delete"))?;
            let collection = ss
                .get_any_collection()
                .await
                .map_err(|e| map_collection_error(e, &reference, "delete"))?;
            collection
                .ensure_unlocked()
                .await
                .map_err(|e| map_ss_error(e, &reference, "delete"))?;
            let items = collection
                .search_items(attrs(&namespace, &reference))
                .await
                .map_err(|e| map_ss_error(e, &reference, "delete"))?;
            if items.is_empty() {
                return Err(CredentialStoreError::not_found(BACKEND_NAME, &reference));
            }
            for item in items {
                item.delete()
                    .await
                    .map_err(|e| map_ss_error(e, &reference, "delete"))?;
            }
            Ok(())
        })
    }
}

#[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
mod platform {
    use zeroize::Zeroizing;

    use super::CredentialStoreError;

    pub(super) const BACKEND_NAME: &str = "Unsupported platform credential store";

    pub(super) fn put(
        _namespace: &str,
        _reference: &str,
        _secret: &[u8],
    ) -> Result<(), CredentialStoreError> {
        Err(CredentialStoreError::unavailable(
            BACKEND_NAME,
            "no OS credential store is implemented for this target platform",
        ))
    }

    pub(super) fn get(
        _namespace: &str,
        _reference: &str,
    ) -> Result<Zeroizing<Vec<u8>>, CredentialStoreError> {
        Err(CredentialStoreError::unavailable(
            BACKEND_NAME,
            "no OS credential store is implemented for this target platform",
        ))
    }

    pub(super) fn delete(_namespace: &str, _reference: &str) -> Result<(), CredentialStoreError> {
        Err(CredentialStoreError::unavailable(
            BACKEND_NAME,
            "no OS credential store is implemented for this target platform",
        ))
    }
}
