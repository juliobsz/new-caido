use std::ops::Range;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::browse::{BODY_WINDOW_LEN, TEXT_ROW_CHARS, decode_text};
use crate::{BodyId, ProjectError, ProjectReader};

pub const MAX_SEARCH_QUERY_BYTES: usize = 1024;

pub enum BodySearchQuery {
    Hex(Vec<u8>),
    Text(String),
}

/// Text positions are local to an aligned decoded window. They are never
/// interpreted as offsets into the stored body.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SearchPosition {
    Byte(u64),
    Text { window: u64, decoded: usize },
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum BodySearchHit {
    Hex(Range<u64>),
    Text { window: u64, rows: Range<usize> },
}

#[derive(Debug)]
pub struct BodySearchResult {
    /// Stored byte range read while searching, including any lookahead.
    pub searched: Range<u64>,
    pub hit: Option<BodySearchHit>,
    pub next: Option<SearchPosition>,
}

impl BodySearchQuery {
    /// Scans at most one fixed-size window at a time. The caller passes a
    /// committed prefix length so later appends cannot change the search range.
    /// Text spans visual rows within a window; hex also spans window boundaries.
    pub fn search(
        &self,
        reader: &ProjectReader,
        body: BodyId,
        committed: u64,
        from: Option<SearchPosition>,
        cancelled: &AtomicBool,
    ) -> Result<Option<BodySearchResult>, ProjectError> {
        let (start, decoded_start, len) = match (self, from) {
            (Self::Hex(needle), Some(SearchPosition::Byte(offset))) => (offset, 0, needle.len()),
            (Self::Text(needle), Some(SearchPosition::Text { window, decoded })) => {
                (window, decoded, needle.len())
            }
            (Self::Hex(needle), None) => (0, 0, needle.len()),
            (Self::Text(needle), None) => (0, 0, needle.len()),
            _ => {
                return Err(ProjectError::InvalidArgument {
                    reason: "Search position does not match the view",
                });
            }
        };
        if len == 0 || len > MAX_SEARCH_QUERY_BYTES {
            return Err(ProjectError::InvalidArgument {
                reason: "Search query is empty or too long",
            });
        }

        let mut offset = start.min(committed);
        let mut result = BodySearchResult {
            searched: offset..offset,
            hit: None,
            next: None,
        };
        let mut carry = Vec::new();
        while offset < committed {
            if cancelled.load(Ordering::Relaxed) {
                return Ok(None);
            }
            let limit = (committed - offset).min(BODY_WINDOW_LEN as u64) as usize;
            let range = reader.read_body_range(body, offset, limit)?;
            if range.bytes.len() != limit {
                return Err(ProjectError::InvalidState {
                    reason: "The committed body range changed during search",
                });
            }
            let end = offset + limit as u64;
            result.searched.end = end;
            match self {
                Self::Hex(needle) => {
                    let base = offset - carry.len() as u64;
                    carry.extend_from_slice(&range.bytes);
                    if let Some(index) = carry
                        .windows(needle.len())
                        .position(|candidate| candidate == needle)
                    {
                        let hit = base + index as u64..base + (index + needle.len()) as u64;
                        result.next = Some(SearchPosition::Byte(hit.start + 1));
                        result.hit = Some(BodySearchHit::Hex(hit));
                        break;
                    }
                    let tail = carry.len().saturating_sub(needle.len() - 1);
                    carry.drain(..tail);
                }
                Self::Text(needle) => {
                    let (decoded, _) = decode_text(&range.bytes, offset, end < committed);
                    let from = if offset == start { decoded_start } else { 0 };
                    if let Some(relative) = decoded.get(from..).and_then(|text| text.find(needle)) {
                        let hit = from + relative;
                        let last = decoded.floor_char_boundary(hit + needle.len() - 1);
                        result.hit = Some(BodySearchHit::Text {
                            window: offset,
                            rows: decoded_row(&decoded, hit)..decoded_row(&decoded, last) + 1,
                        });
                        result.next = Some(SearchPosition::Text {
                            window: offset,
                            decoded: hit + decoded[hit..].chars().next().unwrap().len_utf8(),
                        });
                        break;
                    }
                }
            }
            offset = end;
        }
        Ok(Some(result))
    }
}

fn decoded_row(text: &str, position: usize) -> usize {
    // A newline occupies no cell. Attribute it to the last row of its line.
    let prefix = &text[..position];
    let at_newline = text[position..].starts_with('\n');
    let mut lines = prefix.split('\n').peekable();
    let mut rows = 0;
    while let Some(line) = lines.next() {
        let chars = line.chars().count();
        rows += if lines.peek().is_some() {
            chars.div_ceil(TEXT_ROW_CHARS).max(1)
        } else if at_newline {
            chars.div_ceil(TEXT_ROW_CHARS).saturating_sub(1)
        } else {
            chars / TEXT_ROW_CHARS
        };
    }
    rows
}
