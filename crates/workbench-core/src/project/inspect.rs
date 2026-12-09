//! Read-only format detection that runs before any SQLite connection opens.
//!
//! The effective database header is the newest *committed* copy of page 1:
//! the last page-1 frame of the last valid commit in the `-wal` file, or the
//! main file's header when the WAL holds none. Reading the WAL directly with
//! plain file I/O sees a format change that a newer writer committed but never
//! checkpointed, without creating, mapping or rewriting the `-shm` index, and
//! without the checkpoint a read-write connection performs on close. Every
//! file is opened read-only, so a refused project keeps its main file and all
//! sidecars byte-for-byte.
//!
//! Frame validation follows SQLite's WAL recovery: a nonzero page number,
//! matching salts and a cumulative checksum, stopping at the first invalid
//! frame. Header checks follow the database header rules SQLite applies
//! before it reads a schema, and the effective header must select WAL mode.
//! A file SQLite would refuse, or open in another journal mode, is therefore
//! refused here, before the writer lock or any sidecar is created.
//! <https://www.sqlite.org/fileformat2.html#walformat>

use std::fs::File;
use std::io::{self, BufReader, Read};
use std::path::{Path, PathBuf};

use super::{PROJECT_APPLICATION_ID, PROJECT_FORMAT_VERSION};

const SQLITE_MAGIC: &[u8; 16] = b"SQLite format 3\0";
const HEADER_LEN: usize = 100;
const USER_VERSION_OFFSET: usize = 60;
const APPLICATION_ID_OFFSET: usize = 68;

const WAL_MAGIC_LE: u32 = 0x377f_0682;
const WAL_MAGIC_BE: u32 = 0x377f_0683;
const WAL_FORMAT_VERSION: u32 = 3_007_000;
const WAL_HEADER_LEN: usize = 32;
const WAL_FRAME_HEADER_LEN: usize = 24;

/// Magic bytes at the start of a hot SQLite rollback journal.
const JOURNAL_MAGIC: [u8; 8] = [0xd9, 0xd5, 0x05, 0xf9, 0x20, 0xa1, 0x63, 0xd7];

/// Format verdict for an existing path.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Verdict {
    /// A schema v1 project. Safe to claim and open read-write.
    Supported,
    /// A project written by a newer format version.
    Newer { found: u32 },
    /// Anything that is not a complete, recognizable project.
    NotAProject(&'static str),
}

/// Inspects `db` and its sidecars without writing anything.
pub(crate) fn inspect(db: &Path) -> io::Result<Verdict> {
    if has_hot_journal(db)? {
        return Ok(Verdict::NotAProject(
            "it has an unfinished rollback journal from another program",
        ));
    }

    let mut main = Vec::with_capacity(HEADER_LEN);
    File::open(db)?
        .take(HEADER_LEN as u64)
        .read_to_end(&mut main)?;
    if let Some(reason) = unusable_header(&main) {
        return Ok(Verdict::NotAProject(reason));
    }
    // SQLite reads committed WAL frames whenever a `-wal` file exists, even
    // if the main header still selects a rollback journal.
    Ok(match latest_committed_page1(&sidecar(db, "-wal"))? {
        Some(from_wal) => classify(&from_wal),
        None => classify(&main),
    })
}

/// Classifies the effective database header.
fn classify(header: &[u8]) -> Verdict {
    if let Some(reason) = unusable_header(header) {
        return Verdict::NotAProject(reason);
    }
    if be_u32(header, APPLICATION_ID_OFFSET) != PROJECT_APPLICATION_ID {
        return Verdict::NotAProject("it is a SQLite database from another application");
    }
    match be_u32(header, USER_VERSION_OFFSET) {
        0 => Verdict::NotAProject("project creation did not finish"),
        PROJECT_FORMAT_VERSION if header[18] == 2 && header[19] == 2 => Verdict::Supported,
        PROJECT_FORMAT_VERSION => Verdict::NotAProject("it is not in WAL journal mode"),
        found => Verdict::Newer { found },
    }
}

/// Why SQLite would refuse to read a database with this header, if it would.
/// Mirrors the page-1 checks in SQLite's `lockBtree`.
fn unusable_header(header: &[u8]) -> Option<&'static str> {
    if header.is_empty() {
        return Some("the file is empty");
    }
    if header.len() < HEADER_LEN || &header[..16] != SQLITE_MAGIC {
        return Some("it is not a SQLite database");
    }
    let page_size = match u16::from_be_bytes([header[16], header[17]]) {
        1 => 65_536,
        size => u32::from(size),
    };
    let damaged = !page_size.is_power_of_two()
        || !(512..=65_536).contains(&page_size)
        || !(1..=2).contains(&header[18])
        || !(1..=2).contains(&header[19])
        || page_size - u32::from(header[20]) < 480
        || header[21..24] != [64, 32, 32];
    damaged.then_some("its database header is damaged")
}

pub(crate) fn sidecar(db: &Path, suffix: &str) -> PathBuf {
    let mut name = db.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

fn has_hot_journal(db: &Path) -> io::Result<bool> {
    let mut magic = Vec::with_capacity(JOURNAL_MAGIC.len());
    match File::open(sidecar(db, "-journal")) {
        Ok(file) => {
            file.take(JOURNAL_MAGIC.len() as u64)
                .read_to_end(&mut magic)?;
            Ok(magic == JOURNAL_MAGIC)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(err) => Err(err),
    }
}

/// Returns the first 100 bytes of the newest committed page 1 in `wal`, or
/// `None` when the WAL is absent, invalid or commits no page-1 frame.
fn latest_committed_page1(wal: &Path) -> io::Result<Option<[u8; HEADER_LEN]>> {
    let file = match File::open(wal) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let mut reader = BufReader::with_capacity(1 << 16, file);

    let mut header = [0u8; WAL_HEADER_LEN];
    if !read_exact_or_eof(&mut reader, &mut header)? {
        return Ok(None);
    }
    let big_endian = match be_u32(&header, 0) {
        WAL_MAGIC_LE => false,
        WAL_MAGIC_BE => true,
        _ => return Ok(None),
    };
    let page_size = be_u32(&header, 8) as usize;
    if be_u32(&header, 4) != WAL_FORMAT_VERSION
        || !page_size.is_power_of_two()
        || !(512..=65_536).contains(&page_size)
    {
        return Ok(None);
    }
    let mut sum = wal_checksum(big_endian, &header[..24], (0, 0));
    if sum != (be_u32(&header, 24), be_u32(&header, 28)) {
        return Ok(None);
    }

    let mut frame = vec![0u8; WAL_FRAME_HEADER_LEN + page_size];
    let mut pending: Option<[u8; HEADER_LEN]> = None;
    let mut committed = None;
    while read_exact_or_eof(&mut reader, &mut frame)? {
        // SQLite's recovery stops at a zero page number or foreign salts.
        if be_u32(&frame, 0) == 0 || frame[8..16] != header[16..24] {
            break;
        }
        let next = wal_checksum(big_endian, &frame[..8], sum);
        let next = wal_checksum(big_endian, &frame[WAL_FRAME_HEADER_LEN..], next);
        if next != (be_u32(&frame, 16), be_u32(&frame, 20)) {
            break;
        }
        sum = next;

        if be_u32(&frame, 0) == 1 {
            let mut page1 = [0u8; HEADER_LEN];
            page1.copy_from_slice(&frame[WAL_FRAME_HEADER_LEN..WAL_FRAME_HEADER_LEN + HEADER_LEN]);
            pending = Some(page1);
        }
        if be_u32(&frame, 4) != 0 {
            // Commit frame: everything since the previous commit is durable.
            if let Some(page1) = pending.take() {
                committed = Some(page1);
            }
        }
    }
    Ok(committed)
}

fn wal_checksum(big_endian: bool, data: &[u8], (mut s0, mut s1): (u32, u32)) -> (u32, u32) {
    let word = |bytes: [u8; 4]| {
        if big_endian {
            u32::from_be_bytes(bytes)
        } else {
            u32::from_le_bytes(bytes)
        }
    };
    let (pairs, _) = data.as_chunks::<8>();
    for &[a, b, c, d, e, f, g, h] in pairs {
        s0 = s0.wrapping_add(word([a, b, c, d])).wrapping_add(s1);
        s1 = s1.wrapping_add(word([e, f, g, h])).wrapping_add(s0);
    }
    (s0, s1)
}

fn read_exact_or_eof(reader: &mut impl Read, buf: &mut [u8]) -> io::Result<bool> {
    let mut filled = 0;
    while filled < buf.len() {
        match reader.read(&mut buf[filled..]) {
            Ok(0) => return Ok(false),
            Ok(n) => filled += n,
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
    Ok(true)
}

fn be_u32(bytes: &[u8], offset: usize) -> u32 {
    u32::from_be_bytes([
        bytes[offset],
        bytes[offset + 1],
        bytes[offset + 2],
        bytes[offset + 3],
    ])
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header(app_id: u32, version: u32) -> Vec<u8> {
        let mut h = vec![0u8; HEADER_LEN];
        h[..16].copy_from_slice(SQLITE_MAGIC);
        h[16..18].copy_from_slice(&4096u16.to_be_bytes());
        h[18..24].copy_from_slice(&[2, 2, 0, 64, 32, 32]);
        h[USER_VERSION_OFFSET..USER_VERSION_OFFSET + 4].copy_from_slice(&version.to_be_bytes());
        h[APPLICATION_ID_OFFSET..APPLICATION_ID_OFFSET + 4].copy_from_slice(&app_id.to_be_bytes());
        h
    }

    #[test]
    fn classifies_headers() {
        assert_eq!(
            classify(&header(PROJECT_APPLICATION_ID, 1)),
            Verdict::Supported
        );
        assert_eq!(
            classify(&header(PROJECT_APPLICATION_ID, 2)),
            Verdict::Newer { found: 2 }
        );
        assert!(matches!(
            classify(&header(PROJECT_APPLICATION_ID, 0)),
            Verdict::NotAProject(_)
        ));
        assert!(matches!(classify(&header(0, 1)), Verdict::NotAProject(_)));
        assert!(matches!(classify(b""), Verdict::NotAProject(_)));
        assert!(matches!(
            classify(&[b'x'; HEADER_LEN]),
            Verdict::NotAProject(_)
        ));
        // A v1 project in rollback-journal mode is not opened.
        let mut rollback = header(PROJECT_APPLICATION_ID, 1);
        rollback[18..20].copy_from_slice(&[1, 1]);
        assert_eq!(
            classify(&rollback),
            Verdict::NotAProject("it is not in WAL journal mode")
        );
    }

    #[test]
    fn damaged_headers_are_unusable() {
        let good = header(PROJECT_APPLICATION_ID, 1);
        assert_eq!(unusable_header(&good), None);
        let mut max_page = good.clone();
        max_page[16..18].copy_from_slice(&1u16.to_be_bytes());
        assert_eq!(unusable_header(&max_page), None);
        let damage = |offset: usize, bytes: &[u8]| {
            let mut h = good.clone();
            h[offset..offset + bytes.len()].copy_from_slice(bytes);
            unusable_header(&h)
        };
        let damaged = Some("its database header is damaged");
        assert_eq!(damage(16, &3000u16.to_be_bytes()), damaged);
        assert_eq!(damage(16, &256u16.to_be_bytes()), damaged);
        assert_eq!(damage(18, &[3]), damaged);
        assert_eq!(damage(19, &[0]), damaged);
        assert_eq!(damage(20, &[200]), None);
        assert_eq!(damage(21, &[65]), damaged);
        // 512-byte pages with 64 reserved bytes leave fewer than 480 usable.
        let mut small = good.clone();
        small[16..18].copy_from_slice(&512u16.to_be_bytes());
        assert_eq!(unusable_header(&small), None);
        small[20] = 64;
        assert_eq!(unusable_header(&small), damaged);
    }

    #[test]
    fn checksum_matches_sqlite_definition() {
        // Two 8-byte words: s0 = 0 + 1 + 0 = 1, s1 = 0 + 2 + 1 = 3, then
        // s0 = 1 + 3 + 3 = 7, s1 = 3 + 4 + 7 = 14.
        let data = [0, 0, 0, 1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0, 4];
        assert_eq!(wal_checksum(true, &data, (0, 0)), (7, 14));
        let le = [1, 0, 0, 0, 2, 0, 0, 0, 3, 0, 0, 0, 4, 0, 0, 0];
        assert_eq!(wal_checksum(false, &le, (0, 0)), (7, 14));
    }
}
