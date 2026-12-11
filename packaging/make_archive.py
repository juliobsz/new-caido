"""Write a deterministic zip or tar.gz of a staged internal test package.

Usage: python -I make_archive.py <zip|tar.gz> <staging-dir> <archive-path> <epoch>

Every entry gets the same timestamp (`epoch`, normally the commit time),
entries are sorted, owners are cleared, and modes are normalized: 0755 for
directories and executables, 0644 for everything else. The same staged files
therefore always produce byte-identical archives on any OS.
"""

import gzip
import io
import os
import stat
import sys
import tarfile
import time
import zipfile


def entries(root):
    """Relative POSIX paths of every directory and file under `root`, sorted."""
    found = []
    for base, dirs, files in os.walk(root):
        dirs.sort()
        rel_base = os.path.relpath(base, root)
        if rel_base != ".":
            found.append((rel_base.replace(os.sep, "/") + "/", True))
        for name in sorted(files):
            rel = os.path.relpath(os.path.join(base, name), root)
            found.append((rel.replace(os.sep, "/"), False))
    return sorted(found)


def is_executable(path, rel):
    # Windows has no executable bit; the package binaries are named explicitly.
    names = ("workbench-desktop", "workbench-desktop.exe")
    return os.path.basename(rel) in names or bool(os.stat(path).st_mode & stat.S_IXUSR)


def write_zip(root, archive, epoch):
    stamp = time.gmtime(max(epoch, 315532800))[:6]  # zip cannot store pre-1980 dates
    with zipfile.ZipFile(archive, "w", zipfile.ZIP_DEFLATED, compresslevel=9) as zf:
        for rel, is_dir in entries(root):
            info = zipfile.ZipInfo(rel, date_time=stamp)
            info.create_system = 3  # Unix, so the mode bits below are honored
            if is_dir:
                info.external_attr = (stat.S_IFDIR | 0o755) << 16 | 0x10
                zf.writestr(info, b"")
                continue
            path = os.path.join(root, rel)
            mode = 0o755 if is_executable(path, rel) else 0o644
            info.external_attr = (stat.S_IFREG | mode) << 16
            info.compress_type = zipfile.ZIP_DEFLATED
            with open(path, "rb") as f:
                zf.writestr(info, f.read(), compresslevel=9)


def write_tar_gz(root, archive, epoch):
    raw = io.BytesIO()
    with tarfile.open(fileobj=raw, mode="w", format=tarfile.PAX_FORMAT) as tf:
        for rel, is_dir in entries(root):
            path = os.path.join(root, rel)
            info = tarfile.TarInfo(rel.rstrip("/"))
            info.mtime = epoch
            info.uid = info.gid = 0
            info.uname = info.gname = ""
            if is_dir:
                info.type = tarfile.DIRTYPE
                info.mode = 0o755
                tf.addfile(info)
                continue
            info.size = os.path.getsize(path)
            info.mode = 0o755 if is_executable(path, rel) else 0o644
            with open(path, "rb") as f:
                tf.addfile(info, f)
    with open(archive, "wb") as out:
        with gzip.GzipFile(filename="", mode="wb", fileobj=out, mtime=0, compresslevel=9) as gz:
            gz.write(raw.getvalue())


def main():
    if len(sys.argv) != 5 or sys.argv[1] not in ("zip", "tar.gz"):
        sys.exit(__doc__)
    kind, root, archive, epoch = sys.argv[1], sys.argv[2], sys.argv[3], int(sys.argv[4])
    if os.path.exists(archive):
        sys.exit(f"refusing to replace existing archive {archive}")
    if kind == "zip":
        write_zip(root, archive, epoch)
    else:
        write_tar_gz(root, archive, epoch)


if __name__ == "__main__":
    main()
