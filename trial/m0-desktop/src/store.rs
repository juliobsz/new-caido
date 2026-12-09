//! Locally stored fixture bodies.
//!
//! The 16 MiB binary and 4 MiB text bodies are written once to a fixture
//! directory, outside any measured interval, and read back by byte range.
//! Other bodies are small and generated deterministically on read.

use crate::fixture::{self, BINARY_ID, BINARY_LEN, Summary, TEXT_ID, TEXT_LEN};
use std::fs::{self, File};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

const BODIES_FILE: &str = "bodies.bin";
const MANIFEST_FILE: &str = "manifest.txt";

pub struct BodyStore {
    seed: u64,
    path: PathBuf,
}

pub struct PrepareReport {
    pub generated: bool,
    pub elapsed: Duration,
    pub dir: PathBuf,
}

impl BodyStore {
    /// Ensure the fixture bodies exist for `seed` in `dir`, generating them if needed.
    pub fn prepare(dir: &Path, seed: u64) -> io::Result<(Self, PrepareReport)> {
        let start = Instant::now();
        fs::create_dir_all(dir)?;
        let manifest = manifest_text(seed);
        let bodies = dir.join(BODIES_FILE);
        let current = fs::read_to_string(dir.join(MANIFEST_FILE)).ok();
        let valid = current.as_deref() == Some(manifest.as_str())
            && fs::metadata(&bodies).map(|m| m.len()).ok() == Some(BINARY_LEN + TEXT_LEN);
        if !valid {
            let _ = fs::remove_file(dir.join(MANIFEST_FILE));
            let mut w = BufWriter::with_capacity(1 << 20, File::create(&bodies)?);
            let mut buf = vec![0u8; 1 << 20];
            let mut off = 0;
            while off < BINARY_LEN {
                fixture::binary_bytes(seed, off, &mut buf);
                w.write_all(&buf)?;
                off += buf.len() as u64;
            }
            off = 0;
            while off < TEXT_LEN {
                fixture::text_bytes(seed, off, &mut buf);
                w.write_all(&buf)?;
                off += buf.len() as u64;
            }
            w.into_inner().map_err(|e| e.into_error())?.sync_all()?;
            fs::write(dir.join(MANIFEST_FILE), &manifest)?;
        }
        Ok((
            Self { seed, path: bodies },
            PrepareReport {
                generated: !valid,
                elapsed: start.elapsed(),
                dir: dir.to_path_buf(),
            },
        ))
    }

    /// Read `len` bytes of the response body of `s` starting at `offset`.
    /// Opens the file per read so concurrent readers do not share a cursor.
    pub fn read(&self, s: &Summary, offset: u64, len: u64) -> io::Result<Vec<u8>> {
        let end = (offset + len).min(s.response_len);
        if offset >= end {
            return Ok(Vec::new());
        }
        let base = match s.id {
            BINARY_ID => 0,
            TEXT_ID => BINARY_LEN,
            _ => {
                let body = fixture::small_body(self.seed, s);
                return Ok(body[offset as usize..end as usize].to_vec());
            }
        };
        let mut f = File::open(&self.path)?;
        f.seek(SeekFrom::Start(base + offset))?;
        let mut out = vec![0u8; (end - offset) as usize];
        f.read_exact(&mut out)?;
        Ok(out)
    }
}

fn manifest_text(seed: u64) -> String {
    format!(
        "fixture_version={}\nseed={:#x}\nbinary_id={BINARY_ID} offset=0 len={BINARY_LEN}\ntext_id={TEXT_ID} offset={BINARY_LEN} len={TEXT_LEN}\n",
        fixture::FIXTURE_VERSION,
        seed
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::{DEFAULT_SEED, summary};

    #[test]
    fn stored_ranges_match_generator() {
        let dir = std::env::temp_dir().join(format!("m01-store-test-{}", std::process::id()));
        let (store, report) = BodyStore::prepare(&dir, DEFAULT_SEED).unwrap();
        assert!(report.generated);
        let (_, again) = BodyStore::prepare(&dir, DEFAULT_SEED).unwrap();
        assert!(!again.generated, "valid fixture must be reused");

        let bin = summary(DEFAULT_SEED, BINARY_ID);
        let got = store.read(&bin, BINARY_LEN - 100, 1000).unwrap();
        assert_eq!(got.len(), 100, "read is clamped to body length");
        let mut want = vec![0u8; 100];
        fixture::binary_bytes(DEFAULT_SEED, BINARY_LEN - 100, &mut want);
        assert_eq!(got, want);

        let txt = summary(DEFAULT_SEED, TEXT_ID);
        let got = store.read(&txt, 65_000, 2_000).unwrap();
        let mut want = vec![0u8; 2_000];
        fixture::text_bytes(DEFAULT_SEED, 65_000, &mut want);
        assert_eq!(got, want);
        let _ = fs::remove_dir_all(&dir);
    }
}
