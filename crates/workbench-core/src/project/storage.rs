//! Local-storage contract: path resolution, user-private file creation, the
//! OS-released writer lock and detectable network filesystem refusal.

#[cfg(unix)]
use std::fs::OpenOptions;
#[cfg(windows)]
use std::fs::TryLockError;
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};

use super::ProjectError;
use super::inspect::sidecar;

/// Suffix of the writer-lock sidecar next to the project database.
pub const LOCK_SUFFIX: &str = ".lock";

/// Resolves an existing project path to its canonical database file.
pub(crate) fn resolve_existing(display: &Path) -> Result<PathBuf, ProjectError> {
    let target = match fs::canonicalize(display) {
        Ok(path) => simplify(path),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(ProjectError::NotFound {
                path: display.to_path_buf(),
            });
        }
        Err(err) => return Err(ProjectError::io(display, "resolve", err)),
    };
    let meta = fs::metadata(&target).map_err(|err| ProjectError::io(display, "inspect", err))?;
    if !meta.is_file() {
        return Err(ProjectError::NotAProject {
            path: display.to_path_buf(),
            reason: "it is not a regular file",
        });
    }
    // The writer lock and SQLite's `-wal`/`-shm` files are named after the
    // path, so a second hard link would give one database two independent
    // locks and logs.
    if hard_links(&target, &meta).map_err(|err| ProjectError::io(display, "inspect", err))? > 1 {
        return Err(ProjectError::NotAProject {
            path: display.to_path_buf(),
            reason: "it has more than one hard link, so one writer lock cannot cover every name",
        });
    }
    Ok(target)
}

#[cfg(unix)]
fn hard_links(_target: &Path, meta: &fs::Metadata) -> io::Result<u64> {
    use std::os::unix::fs::MetadataExt;
    Ok(meta.nlink())
}

#[cfg(windows)]
fn hard_links(target: &Path, _meta: &fs::Metadata) -> io::Result<u64> {
    win::hard_links(target)
}

/// Resolves the destination of a new project. The path itself must not exist.
pub(crate) fn resolve_new(display: &Path) -> Result<PathBuf, ProjectError> {
    if fs::symlink_metadata(display).is_ok() {
        return Err(ProjectError::AlreadyExists {
            path: display.to_path_buf(),
        });
    }
    let name = display.file_name().ok_or_else(|| {
        ProjectError::io(
            display,
            "resolve",
            io::Error::new(io::ErrorKind::InvalidInput, "the path has no file name"),
        )
    })?;
    let parent = match display.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    let parent = match fs::canonicalize(parent) {
        Ok(path) => simplify(path),
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Err(ProjectError::NotFound {
                path: parent.to_path_buf(),
            });
        }
        Err(err) => return Err(ProjectError::io(display, "resolve", err)),
    };
    Ok(parent.join(name))
}

/// Create a private directory from its first instant of existence.
pub(crate) fn create_private_dir(path: &Path) -> io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        fs::DirBuilder::new().mode(0o700).create(path)
    }
    #[cfg(windows)]
    {
        win::create_private_dir(path)
    }
}

/// Move a finished file on the same volume in a single no-replace operation.
/// A crash cannot leave two hard links to a project (which open would refuse).
pub(crate) fn publish_new(source: &Path, destination: &Path) -> io::Result<()> {
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{MOVEFILE_WRITE_THROUGH, MoveFileExW};
        let wide = |p: &Path| {
            let mut units: Vec<_> = p.as_os_str().encode_wide().collect();
            if units.contains(&0) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "NUL in snapshot path",
                ));
            }
            units.push(0);
            Ok(units)
        };
        let source = wide(source)?;
        let destination = wide(destination)?;
        // SAFETY: both buffers are NUL terminated and live through the call.
        let rc = unsafe {
            MoveFileExW(
                source.as_ptr(),
                destination.as_ptr(),
                MOVEFILE_WRITE_THROUGH,
            )
        };
        if rc == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        use std::{ffi::CString, os::unix::ffi::OsStrExt};
        let source = CString::new(source.as_os_str().as_bytes())?;
        let destination = CString::new(destination.as_os_str().as_bytes())?;
        // SAFETY: both strings are NUL terminated and live through the call.
        #[cfg(target_os = "linux")]
        let rc = unsafe {
            libc::renameat2(
                libc::AT_FDCWD,
                source.as_ptr(),
                libc::AT_FDCWD,
                destination.as_ptr(),
                libc::RENAME_NOREPLACE,
            )
        };
        #[cfg(target_os = "macos")]
        let rc =
            unsafe { libc::renamex_np(source.as_ptr(), destination.as_ptr(), libc::RENAME_EXCL) };
        if rc == -1 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
    #[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
    {
        let _ = (source, destination);
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "atomic no-replace publication is unavailable",
        ))
    }
}

/// Creates the empty database file exclusively with user-private access.
pub(crate) fn create_private_file(target: &Path, display: &Path) -> Result<File, ProjectError> {
    private_file(target, Disposition::CreateNew).map_err(|err| match err.kind() {
        io::ErrorKind::AlreadyExists => ProjectError::AlreadyExists {
            path: display.to_path_buf(),
        },
        _ => ProjectError::io(display, "create", err),
    })
}

/// Creates a new user-private file for writing, failing if `path` exists.
pub(crate) fn create_private_new(path: &Path) -> io::Result<File> {
    private_file(path, Disposition::CreateNew)
}

/// Suffixes of the SQLite WAL sidecars a project keeps next to its database.
pub(crate) const WAL_SIDECARS: [&str; 2] = ["-wal", "-shm"];

/// Creates any missing `-wal` and `-shm` sidecar empty and user-private, so
/// SQLite opens files that were private from creation instead of creating
/// them with the folder's inherited access (Windows). Projects keep both
/// files across closes, so this normally finds them present. Returns the
/// sidecars this call created.
pub(crate) fn create_private_sidecars(
    target: &Path,
    display: &Path,
) -> Result<Vec<PathBuf>, ProjectError> {
    let mut created = Vec::new();
    for suffix in WAL_SIDECARS {
        let path = sidecar(target, suffix);
        match private_file(&path, Disposition::CreateNew) {
            Ok(_) => created.push(path),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
            Err(err) => {
                remove_files(&created);
                return Err(ProjectError::io(display, "create a sidecar for", err));
            }
        }
    }
    Ok(created)
}

/// Best-effort removal of files this call created for a refused project.
pub(crate) fn remove_files(paths: &[PathBuf]) {
    for path in paths {
        let _ = fs::remove_file(path);
    }
}

/// Whether only the current user can access `path`: no group or other mode
/// bits on Unix; on Windows a protected DACL whose allow entries all name the
/// current user.
pub fn is_user_private(path: &Path) -> io::Result<bool> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        Ok(fs::metadata(path)?.permissions().mode() & 0o077 == 0)
    }
    #[cfg(windows)]
    {
        win::is_user_private(path)
    }
}

#[derive(Clone, Copy)]
enum Disposition {
    CreateNew,
    OpenOrCreate,
}

#[cfg(unix)]
fn private_file(path: &Path, disposition: Disposition) -> io::Result<File> {
    use std::os::unix::fs::OpenOptionsExt;
    let mut options = OpenOptions::new();
    options.read(true).write(true).mode(0o600);
    match disposition {
        Disposition::CreateNew => options.create_new(true),
        Disposition::OpenOrCreate => options.create(true).truncate(false),
    };
    options.open(path)
}

#[cfg(windows)]
fn private_file(path: &Path, disposition: Disposition) -> io::Result<File> {
    win::create_private(path, disposition)
}

/// Exclusive, OS-released claim on one project for this handle's lifetime.
///
/// The lock lives on a `<project>.lock` sidecar rather than the database so
/// it never interferes with SQLite's own byte-range locks. The sidecar file
/// is left in place: deleting a lock file that another process may be about
/// to lock would let two writers claim different inodes.
///
/// On Unix the claim is a POSIX record lock (`fcntl(F_SETLK)`), owned by the
/// process. A `flock` lock belongs to the open file description instead,
/// which a concurrent `fork` or `posix_spawn` on any thread duplicates into
/// the child until it calls `exec`. Closing the project could then leave the
/// claim held, so an immediate reopen saw `Busy`. Record locks are never
/// inherited, and the kernel drops them when the process exits, however it
/// exits.
///
/// Record locks do not exclude the owning process, and closing *any*
/// descriptor of the lock file's inode in the process drops them. The
/// process-wide `HELD` registry therefore provides in-process exclusion and
/// guarantees that this module never opens a held lock file a second time.
/// It is keyed by the lock file's device and inode, read with `stat` before
/// any descriptor exists, so another name for the same file (a hard link, a
/// bind mount or a different letter case on a case-insensitive volume) is
/// refused without touching the held claim. Nothing else in the process may
/// open a `.lock` file. Windows uses `LockFileEx` through [`File::try_lock`],
/// which is per handle and not inherited, so a second handle is refused by
/// the OS and closing it leaves the first claim intact.
#[derive(Debug)]
pub(crate) struct WriterLock {
    file: Option<File>,
    key: LockKey,
}

/// Identity of a claimed lock file: device and inode on Unix, the path on
/// Windows, where the OS lock itself refuses every other handle.
#[cfg(unix)]
type LockKey = (u64, u64);
#[cfg(windows)]
type LockKey = PathBuf;

#[cfg(unix)]
fn lock_key(meta: &fs::Metadata, _lock_path: &Path) -> LockKey {
    use std::os::unix::fs::MetadataExt;
    (meta.dev(), meta.ino())
}

#[cfg(windows)]
fn lock_key(_meta: &fs::Metadata, lock_path: &Path) -> LockKey {
    lock_path.to_path_buf()
}

/// Lock files claimed by live [`WriterLock`]s in this process.
static HELD: Mutex<Vec<LockKey>> = Mutex::new(Vec::new());

fn held() -> MutexGuard<'static, Vec<LockKey>> {
    HELD.lock().unwrap_or_else(PoisonError::into_inner)
}

impl WriterLock {
    pub(crate) fn acquire(target: &Path, display: &Path) -> Result<Self, ProjectError> {
        let lock_path = sidecar(target, LOCK_SUFFIX);
        let busy = || ProjectError::Busy {
            path: display.to_path_buf(),
            lock_path: lock_path.clone(),
        };
        // Held across open and lock, so no thread in this process opens a
        // lock file whose record lock another handle here still owns.
        let mut held = held();
        match fs::metadata(&lock_path) {
            Ok(meta) if held.contains(&lock_key(&meta, &lock_path)) => return Err(busy()),
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => {
                return Err(ProjectError::io(
                    display,
                    "inspect the writer lock for",
                    err,
                ));
            }
        }
        let file = private_file(&lock_path, Disposition::OpenOrCreate)
            .map_err(|err| ProjectError::io(display, "create the writer lock for", err))?;
        let meta = file
            .metadata()
            .map_err(|err| ProjectError::io(display, "inspect the writer lock for", err))?;
        let key = lock_key(&meta, &lock_path);
        if held.contains(&key) {
            // The name was switched to a held lock file between `stat` and
            // `open`. Closing this descriptor would drop that claim, so leak
            // it instead; this needs a concurrent rename of lock files.
            std::mem::forget(file);
            return Err(busy());
        }
        match try_lock(&file) {
            Ok(true) => {}
            Ok(false) => return Err(busy()),
            Err(err) => return Err(ProjectError::io(display, "lock", err)),
        }
        // `LockKey` is `Copy` on Unix but an owned `PathBuf` on Windows.
        #[cfg_attr(unix, allow(clippy::clone_on_copy))]
        held.push(key.clone());
        Ok(Self {
            file: Some(file),
            key,
        })
    }
}

impl Drop for WriterLock {
    fn drop(&mut self) {
        let mut held = held();
        // Close, and so unlock, before the file can be claimed again here.
        drop(self.file.take());
        held.retain(|key| key != &self.key);
    }
}

#[cfg(unix)]
fn try_lock(file: &File) -> io::Result<bool> {
    use std::os::fd::AsRawFd;
    // SAFETY: `flock` is plain old data, for which all-zero is valid.
    let mut request: libc::flock = unsafe { std::mem::zeroed() };
    request.l_type = libc::F_WRLCK as _;
    request.l_whence = libc::SEEK_SET as _;
    // `l_start` and `l_len` stay 0: the whole file, however long it grows.
    // SAFETY: the descriptor is open for the call and `request` outlives it.
    if unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &request) } == 0 {
        return Ok(true);
    }
    let err = io::Error::last_os_error();
    match err.raw_os_error() {
        Some(code) if code == libc::EAGAIN || code == libc::EACCES => Ok(false),
        _ => Err(err),
    }
}

#[cfg(windows)]
fn try_lock(file: &File) -> io::Result<bool> {
    match file.try_lock() {
        Ok(()) => Ok(true),
        Err(TryLockError::WouldBlock) => Ok(false),
        Err(TryLockError::Error(err)) => Err(err),
    }
}

/// Refuses directories on a detectable network filesystem (ADR 0002). SQLite
/// WAL needs shared memory and reliable locks that network shares lack.
pub(crate) fn ensure_local(target: &Path, display: &Path) -> Result<(), ProjectError> {
    match network_filesystem(target) {
        Some(filesystem) => Err(ProjectError::NetworkFilesystem {
            path: display.to_path_buf(),
            filesystem,
        }),
        None => Ok(()),
    }
}

#[cfg(windows)]
fn simplify(path: PathBuf) -> PathBuf {
    // `canonicalize` returns `\\?\C:\...`; keep the plain drive form, which
    // SQLite and error messages handle, and leave verbatim UNC paths alone.
    let text = path.to_string_lossy();
    let rest = text.strip_prefix(r"\\?\").unwrap_or(&text);
    let bytes = rest.as_bytes();
    if rest.len() != text.len() && bytes.len() >= 3 && bytes[1] == b':' && bytes[2] == b'\\' {
        PathBuf::from(rest)
    } else {
        path
    }
}

#[cfg(not(windows))]
fn simplify(path: PathBuf) -> PathBuf {
    path
}

#[cfg(windows)]
fn network_filesystem(target: &Path) -> Option<String> {
    use std::path::{Component, Prefix};

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetDriveTypeW(root: *const u16) -> u32;
    }
    const DRIVE_REMOTE: u32 = 4;

    match target.components().next()? {
        Component::Prefix(prefix) => match prefix.kind() {
            Prefix::UNC(..) | Prefix::VerbatimUNC(..) => Some("network share".to_string()),
            Prefix::Disk(letter) | Prefix::VerbatimDisk(letter) => {
                let root = [u16::from(letter), u16::from(b':'), u16::from(b'\\'), 0];
                // SAFETY: `root` is a NUL-terminated UTF-16 string that outlives the call.
                let kind = unsafe { GetDriveTypeW(root.as_ptr()) };
                (kind == DRIVE_REMOTE).then(|| "mapped network drive".to_string())
            }
            _ => None,
        },
        _ => None,
    }
}

#[cfg(target_os = "linux")]
fn network_filesystem(target: &Path) -> Option<String> {
    let mountinfo = fs::read_to_string("/proc/self/mountinfo").ok()?;
    let fstype = filesystem_type(&mountinfo, target)?;
    is_network_fstype(&fstype).then_some(fstype)
}

/// Asks Darwin about the mount holding the project's directory: `statfs`
/// reports its filesystem type and whether the kernel marks it local.
#[cfg(target_os = "macos")]
fn network_filesystem(target: &Path) -> Option<String> {
    use std::ffi::{CStr, CString};
    use std::os::unix::ffi::OsStrExt;

    let dir = CString::new(target.parent()?.as_os_str().as_bytes()).ok()?;
    // SAFETY: `statfs` is plain old data, for which all-zero is valid.
    let mut info: libc::statfs = unsafe { std::mem::zeroed() };
    // SAFETY: `dir` is NUL-terminated and `info` is a valid out pointer.
    if unsafe { libc::statfs(dir.as_ptr(), &mut info) } != 0 {
        return None;
    }
    // SAFETY: the kernel NUL-terminates `f_fstypename`.
    let fstype = unsafe { CStr::from_ptr(info.f_fstypename.as_ptr()) }
        .to_string_lossy()
        .into_owned();
    darwin_mount_is_network(&fstype, info.f_flags).then_some(fstype)
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn network_filesystem(_target: &Path) -> Option<String> {
    None
}

/// Darwin's `MNT_LOCAL` mount flag: the filesystem is on local storage.
#[cfg(any(target_os = "macos", test))]
const DARWIN_MNT_LOCAL: u32 = 0x0000_1000;

/// A Darwin mount is remote when the kernel does not mark it local, or when
/// its type is a network filesystem whatever its flags say.
#[cfg(any(target_os = "macos", test))]
fn darwin_mount_is_network(fstype: &str, flags: u32) -> bool {
    const NETWORK: &[&str] = &["nfs", "smbfs", "afpfs", "webdav", "cifs", "ftp"];
    flags & DARWIN_MNT_LOCAL == 0 || NETWORK.contains(&fstype)
}

#[cfg(any(target_os = "linux", test))]
fn is_network_fstype(fstype: &str) -> bool {
    const NETWORK: &[&str] = &[
        "nfs",
        "nfs4",
        "cifs",
        "smb3",
        "smbfs",
        "ncpfs",
        "afs",
        "coda",
        "ceph",
        "glusterfs",
        "lustre",
        "fuse.sshfs",
        "fuse.glusterfs",
        "fuse.rclone",
    ];
    NETWORK.contains(&fstype)
}

/// Returns the filesystem type of the mount containing `path`, using the
/// longest matching mount point in a `/proc/self/mountinfo` listing.
#[cfg(any(target_os = "linux", test))]
fn filesystem_type(mountinfo: &str, path: &Path) -> Option<String> {
    let mut best: Option<(usize, &str)> = None;
    for line in mountinfo.lines() {
        let Some((fields, rest)) = line.split_once(" - ") else {
            continue;
        };
        let (Some(mount_point), Some(fstype)) = (fields.split(' ').nth(4), rest.split(' ').next())
        else {
            continue;
        };
        let mount_point = unescape_mount(mount_point);
        let depth = Path::new(&mount_point).components().count();
        if path.starts_with(&mount_point) && best.is_none_or(|(d, _)| depth >= d) {
            best = Some((depth, fstype));
        }
    }
    best.map(|(_, fstype)| fstype.to_string())
}

#[cfg(any(target_os = "linux", test))]
fn unescape_mount(field: &str) -> String {
    let bytes = field.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\'
            && i + 3 < bytes.len()
            && bytes[i + 1] <= b'3'
            && bytes[i + 1..=i + 3]
                .iter()
                .all(|b| (b'0'..=b'7').contains(b))
        {
            // Three octal digits led by 0-3 always fit in one byte.
            let digit = |b: u8| b - b'0';
            out.push(digit(bytes[i + 1]) * 64 + digit(bytes[i + 2]) * 8 + digit(bytes[i + 3]));
            i += 4;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Owner-only files on Windows. A new file otherwise inherits the folder's
/// ACL, which in a shared folder can grant other local users access. Files
/// are created with a protected DACL that allows only the current user, so
/// no inherited entry ever applies, from creation onwards.
#[cfg(windows)]
mod win {
    use std::ffi::{OsStr, c_void};
    use std::fs::File;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use std::path::Path;
    use std::ptr;

    use windows_sys::Win32::Foundation::{
        CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, LocalFree,
    };
    use windows_sys::Win32::Security::Authorization::{
        ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW,
        GetNamedSecurityInfoW, SDDL_REVISION_1, SE_FILE_OBJECT,
    };
    use windows_sys::Win32::Security::{
        ACCESS_ALLOWED_ACE, ACE_HEADER, ACL, DACL_SECURITY_INFORMATION, EqualSid, GetAce,
        GetSecurityDescriptorControl, GetTokenInformation, PSECURITY_DESCRIPTOR, PSID,
        SE_DACL_PROTECTED, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CREATE_NEW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, OPEN_ALWAYS,
    };
    use windows_sys::Win32::System::SystemServices::ACCESS_ALLOWED_ACE_TYPE;
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    use super::Disposition;

    fn wide(text: &OsStr) -> Vec<u16> {
        text.encode_wide().chain(Some(0)).collect()
    }

    fn check(ok: i32) -> io::Result<()> {
        if ok == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }

    /// The process token's user SID, kept in its `TOKEN_USER` buffer.
    struct UserSid(Vec<u64>);

    impl UserSid {
        fn current() -> io::Result<Self> {
            let mut token: HANDLE = ptr::null_mut();
            // SAFETY: the pseudo handle needs no closing; `token` is an out pointer.
            check(unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) })?;
            let mut len = 0u32;
            // SAFETY: a size query with no buffer; failure is expected.
            unsafe { GetTokenInformation(token, TokenUser, ptr::null_mut(), 0, &mut len) };
            let mut buf = vec![0u64; (len as usize).div_ceil(8)];
            // SAFETY: `buf` holds at least `len` bytes, aligned for `TOKEN_USER`.
            let ok = unsafe {
                GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), len, &mut len)
            };
            // SAFETY: `token` was opened above and is closed once.
            unsafe { CloseHandle(token) };
            check(ok)?;
            Ok(Self(buf))
        }

        fn sid(&self) -> PSID {
            // SAFETY: the buffer was filled with a `TOKEN_USER` by the OS.
            unsafe { (*self.0.as_ptr().cast::<TOKEN_USER>()).User.Sid }
        }

        fn to_sddl(&self) -> io::Result<String> {
            let mut text: *mut u16 = ptr::null_mut();
            // SAFETY: the SID is valid; the OS allocates `text` with LocalAlloc.
            check(unsafe { ConvertSidToStringSidW(self.sid(), &mut text) })?;
            // SAFETY: `text` is NUL-terminated and freed once after copying.
            let sid = unsafe {
                let len = (0..).take_while(|&i| *text.add(i) != 0).count();
                let sid = String::from_utf16_lossy(std::slice::from_raw_parts(text, len));
                LocalFree(text.cast());
                sid
            };
            Ok(sid)
        }
    }

    /// A self-relative security descriptor allocated by the OS.
    struct Descriptor(PSECURITY_DESCRIPTOR);

    impl Drop for Descriptor {
        fn drop(&mut self) {
            // SAFETY: allocated with LocalAlloc by the OS and freed once.
            unsafe { LocalFree(self.0) };
        }
    }

    /// Protected DACL (`P`) with full access (`FA`) for the current user only.
    fn owner_only() -> io::Result<Descriptor> {
        let sddl = format!("D:P(A;;FA;;;{})", UserSid::current()?.to_sddl()?);
        let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
        // SAFETY: `sddl` is NUL-terminated; `descriptor` is an out pointer.
        check(unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                wide(OsStr::new(&sddl)).as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                ptr::null_mut(),
            )
        })?;
        Ok(Descriptor(descriptor))
    }

    /// Opens `path` read-write with std's sharing mode. A file this call
    /// creates gets the owner-only descriptor; an existing file keeps its own.
    pub(super) fn create_private(path: &Path, disposition: Disposition) -> io::Result<File> {
        let descriptor = owner_only()?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: 0,
        };
        let disposition = match disposition {
            Disposition::CreateNew => CREATE_NEW,
            Disposition::OpenOrCreate => OPEN_ALWAYS,
        };
        // SAFETY: the path is NUL-terminated and `attributes` outlives the call.
        let handle = unsafe {
            CreateFileW(
                wide(path.as_os_str()).as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                &attributes,
                disposition,
                FILE_ATTRIBUTE_NORMAL,
                ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: a fresh, owned file handle.
        Ok(unsafe { File::from_raw_handle(handle) })
    }

    pub(super) fn create_private_dir(path: &Path) -> io::Result<()> {
        use windows_sys::Win32::Storage::FileSystem::CreateDirectoryW;
        let descriptor = owner_only()?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: descriptor.0,
            bInheritHandle: 0,
        };
        // SAFETY: both the path and security descriptor live through the call.
        check(unsafe { CreateDirectoryW(wide(path.as_os_str()).as_ptr(), &attributes) })
    }

    /// Number of hard links to the file at `path`.
    pub(super) fn hard_links(path: &Path) -> io::Result<u64> {
        use std::os::windows::io::AsRawHandle;
        use windows_sys::Win32::Storage::FileSystem::{
            BY_HANDLE_FILE_INFORMATION, GetFileInformationByHandle,
        };
        let file = File::open(path)?;
        // SAFETY: all-zero is a valid `BY_HANDLE_FILE_INFORMATION`.
        let mut info: BY_HANDLE_FILE_INFORMATION = unsafe { std::mem::zeroed() };
        // SAFETY: the handle is open for the call and `info` is a valid out pointer.
        check(unsafe { GetFileInformationByHandle(file.as_raw_handle(), &mut info) })?;
        Ok(u64::from(info.nNumberOfLinks))
    }

    pub(super) fn is_user_private(path: &Path) -> io::Result<bool> {
        let user = UserSid::current()?;
        let mut dacl: *mut ACL = ptr::null_mut();
        let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
        // SAFETY: the path is NUL-terminated; out pointers are valid.
        let status = unsafe {
            GetNamedSecurityInfoW(
                wide(path.as_os_str()).as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                ptr::null_mut(),
                ptr::null_mut(),
                &mut dacl,
                ptr::null_mut(),
                &mut descriptor,
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        let descriptor = Descriptor(descriptor);
        if dacl.is_null() {
            // A null DACL grants everyone full access.
            return Ok(false);
        }
        let (mut control, mut revision) = (0u16, 0u32);
        // SAFETY: `descriptor` is valid until dropped at the end of this call.
        check(unsafe { GetSecurityDescriptorControl(descriptor.0, &mut control, &mut revision) })?;
        if control & SE_DACL_PROTECTED == 0 {
            return Ok(false);
        }
        // SAFETY: `dacl` points into `descriptor`.
        let count = unsafe { (*dacl).AceCount };
        for index in 0..u32::from(count) {
            let mut ace: *mut c_void = ptr::null_mut();
            // SAFETY: `index` is within the ACE count.
            check(unsafe { GetAce(dacl, index, &mut ace) })?;
            // SAFETY: every ACE starts with an ACE_HEADER; allow ACEs carry
            // their SID at `SidStart`.
            let foreign = unsafe {
                u32::from((*ace.cast::<ACE_HEADER>()).AceType) == ACCESS_ALLOWED_ACE_TYPE
                    && EqualSid(
                        (&raw mut (*ace.cast::<ACCESS_ALLOWED_ACE>()).SidStart).cast(),
                        user.sid(),
                    ) == 0
            };
            if foreign {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn darwin_mounts_are_classified_by_type_and_local_flag() {
        let local = DARWIN_MNT_LOCAL | 0x1; // MNT_LOCAL | MNT_RDONLY
        assert!(!darwin_mount_is_network("apfs", local));
        assert!(!darwin_mount_is_network("hfs", DARWIN_MNT_LOCAL));
        assert!(!darwin_mount_is_network("msdos", DARWIN_MNT_LOCAL));
        // Remote mounts as Darwin reports them: no MNT_LOCAL.
        for fstype in ["smbfs", "nfs", "afpfs", "webdav", "macfuse", "osxfuse"] {
            assert!(darwin_mount_is_network(fstype, 0), "{fstype}");
        }
        // Network types are refused even if a driver sets MNT_LOCAL.
        assert!(darwin_mount_is_network("smbfs", DARWIN_MNT_LOCAL));
        assert!(darwin_mount_is_network("nfs", DARWIN_MNT_LOCAL));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn macos_temporary_directory_is_local() {
        let target = std::env::temp_dir().join("probe.wbproj");
        assert_eq!(network_filesystem(&target), None);
    }

    const MOUNTINFO: &str = "\
22 1 8:1 / / rw,relatime shared:1 - ext4 /dev/sda1 rw
40 22 0:35 / /home rw,relatime shared:2 - ext4 /dev/sda2 rw
51 40 0:44 / /home/dev/shared\\040drive rw,relatime shared:9 - cifs //nas/share rw
52 22 0:45 / /mnt/nfs rw,relatime shared:10 - nfs4 nas:/export rw
";

    #[test]
    fn longest_mount_point_decides_filesystem_type() {
        let ty = |p: &str| filesystem_type(MOUNTINFO, Path::new(p));
        assert_eq!(ty("/home/dev/p.wbproj").as_deref(), Some("ext4"));
        assert_eq!(
            ty("/home/dev/shared drive/p.wbproj").as_deref(),
            Some("cifs")
        );
        assert_eq!(ty("/home/dev/shared drivex/p").as_deref(), Some("ext4"));
        assert_eq!(ty("/mnt/nfs/a/p.wbproj").as_deref(), Some("nfs4"));
        assert_eq!(ty("/tmp/p.wbproj").as_deref(), Some("ext4"));
    }

    #[test]
    fn network_filesystem_types_are_recognized() {
        for fstype in ["nfs", "nfs4", "cifs", "smb3", "fuse.sshfs"] {
            assert!(is_network_fstype(fstype), "{fstype}");
        }
        for fstype in ["ext4", "btrfs", "xfs", "tmpfs", "apfs", "ntfs3", "overlay"] {
            assert!(!is_network_fstype(fstype), "{fstype}");
        }
    }

    #[cfg(windows)]
    #[test]
    fn unc_paths_are_network_shares() {
        assert_eq!(
            network_filesystem(Path::new(r"\\server\share\p.wbproj")).as_deref(),
            Some("network share")
        );
        assert_eq!(
            network_filesystem(Path::new(r"\\?\UNC\server\share\p.wbproj")).as_deref(),
            Some("network share")
        );
        assert_eq!(
            simplify(PathBuf::from(r"\\?\C:\Users\p.wbproj")),
            PathBuf::from(r"C:\Users\p.wbproj")
        );
    }
}
