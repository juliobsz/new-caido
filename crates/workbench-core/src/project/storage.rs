//! Local-storage contract: path resolution, private file creation, the
//! OS-released writer lock and detectable network filesystem refusal.

use std::fs::{self, File, OpenOptions, TryLockError};
use std::io;
use std::path::{Path, PathBuf};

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
    Ok(target)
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

/// Creates the empty database file exclusively with user-private permissions.
/// SQLite gives its `-wal` and `-shm` sidecars the same mode on Unix.
pub(crate) fn create_private_file(target: &Path, display: &Path) -> Result<File, ProjectError> {
    private_options()
        .write(true)
        .create_new(true)
        .open(target)
        .map_err(|err| match err.kind() {
            io::ErrorKind::AlreadyExists => ProjectError::AlreadyExists {
                path: display.to_path_buf(),
            },
            _ => ProjectError::io(display, "create", err),
        })
}

fn private_options() -> OpenOptions {
    #[allow(unused_mut)]
    let mut options = OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options
}

/// Exclusive, OS-released claim on one project for this handle's lifetime.
///
/// The lock lives on a `<project>.lock` sidecar rather than the database so
/// it never interferes with SQLite's own byte-range locks. The OS drops it
/// when the handle closes or the process exits, however it exits. The sidecar
/// file is left in place: deleting a lock file that another process may be
/// about to lock would let two writers claim different inodes.
#[derive(Debug)]
pub(crate) struct WriterLock {
    _file: File,
}

impl WriterLock {
    pub(crate) fn acquire(target: &Path, display: &Path) -> Result<Self, ProjectError> {
        let lock_path = sidecar(target, LOCK_SUFFIX);
        let file = private_options()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(&lock_path)
            .map_err(|err| ProjectError::io(display, "create the writer lock for", err))?;
        match file.try_lock() {
            Ok(()) => Ok(Self { _file: file }),
            Err(TryLockError::WouldBlock) => Err(ProjectError::Busy {
                path: display.to_path_buf(),
                lock_path,
            }),
            Err(TryLockError::Error(err)) => Err(ProjectError::io(display, "lock", err)),
        }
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

#[cfg(not(any(windows, target_os = "linux")))]
fn network_filesystem(_target: &Path) -> Option<String> {
    None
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

#[cfg(test)]
mod tests {
    use super::*;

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
