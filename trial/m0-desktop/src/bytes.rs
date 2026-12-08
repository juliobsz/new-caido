//! Hex and decoded-text presentation of body bytes.

use std::fmt::Write as _;

pub const HEX_ROW: usize = 16;
/// Decoded text previews are capped; the source bytes are never replaced.
pub const TEXT_PREVIEW_CAP: usize = 256 * 1024;
/// Long lines are split into fixed-width visual rows for virtualization.
pub const TEXT_ROW_CHARS: usize = 160;

/// `00000010  48 65 6c 6c 6f 00 ff ..  |Hello..|`
pub fn hex_row(offset: u64, bytes: &[u8]) -> String {
    let mut s = String::with_capacity(80);
    let _ = write!(s, "{offset:08x}  ");
    for i in 0..HEX_ROW {
        match bytes.get(i) {
            Some(b) => {
                let _ = write!(s, "{b:02x} ");
            }
            None => s.push_str("   "),
        }
        if i == 7 {
            s.push(' ');
        }
    }
    s.push_str(" |");
    for b in bytes {
        s.push(if b.is_ascii_graphic() || *b == b' ' {
            *b as char
        } else {
            '.'
        });
    }
    s.push('|');
    s
}

/// Clipboard representation of a byte range: lowercase hex pairs separated by
/// spaces. Lossless for any byte value, including NUL and invalid UTF-8.
pub fn hex_copy(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 3);
    for (i, b) in bytes.iter().enumerate() {
        if i > 0 {
            s.push(' ');
        }
        let _ = write!(s, "{b:02x}");
    }
    s
}

pub fn parse_hex_copy(text: &str) -> Option<Vec<u8>> {
    text.split_ascii_whitespace()
        .map(|p| u8::from_str_radix(p, 16).ok())
        .collect()
}

pub struct DecodedPreview {
    pub encoding: &'static str,
    /// Visual rows, each at most `TEXT_ROW_CHARS` characters.
    pub rows: Vec<String>,
    pub decode_errors: usize,
    pub first_error_offset: Option<usize>,
    pub truncated: bool,
    pub source_len: u64,
}

/// Decode a bounded prefix as UTF-8, replacing invalid sequences with U+FFFD
/// and showing NUL and other controls as visible symbols.
pub fn decode_preview(prefix: &[u8], source_len: u64) -> DecodedPreview {
    let slice = &prefix[..prefix.len().min(TEXT_PREVIEW_CAP)];
    let mut text = String::with_capacity(slice.len());
    let mut errors = 0;
    let mut first_error = None;
    let mut rest = slice;
    let mut consumed = 0;
    loop {
        match std::str::from_utf8(rest) {
            Ok(s) => {
                push_visible(&mut text, s);
                break;
            }
            Err(e) => {
                let good = e.valid_up_to();
                push_visible(&mut text, std::str::from_utf8(&rest[..good]).unwrap());
                match e.error_len() {
                    Some(bad) => {
                        errors += 1;
                        first_error.get_or_insert(consumed + good);
                        text.push('\u{FFFD}');
                        consumed += good + bad;
                        rest = &rest[good + bad..];
                    }
                    // Truncated sequence at the end of the preview window.
                    None => break,
                }
            }
        }
    }
    let mut rows = Vec::new();
    for line in text.split('\n') {
        let mut chars = line.chars().peekable();
        if chars.peek().is_none() {
            rows.push(String::new());
        }
        while chars.peek().is_some() {
            rows.push(chars.by_ref().take(TEXT_ROW_CHARS).collect());
        }
    }
    DecodedPreview {
        encoding: "UTF-8",
        rows,
        decode_errors: errors,
        first_error_offset: first_error,
        truncated: (slice.len() as u64) < source_len,
        source_len,
    }
}

fn push_visible(out: &mut String, s: &str) {
    for c in s.chars() {
        match c {
            '\0' => out.push('\u{2400}'),
            '\n' => out.push('\n'),
            c if c.is_control() => out.push('\u{FFFD}'),
            c => out.push(c),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hex_copy_round_trips_every_byte() {
        let all: Vec<u8> = (0..=255u8).chain([0, 0, 0xff, 0xc3, 0x28]).collect();
        assert_eq!(parse_hex_copy(&hex_copy(&all)).unwrap(), all);
    }

    #[test]
    fn hex_row_layout() {
        let row = hex_row(0x10, b"Hello\0\xff");
        assert!(row.starts_with("00000010  48 65 6c 6c 6f 00 ff"));
        assert!(row.ends_with("|Hello..|"));
    }

    #[test]
    fn decode_reports_errors_and_nul() {
        let p = decode_preview(b"ab\xc3(cd\0e", 8);
        assert_eq!(p.decode_errors, 1);
        assert_eq!(p.first_error_offset, Some(2));
        assert_eq!(p.rows, vec!["ab\u{FFFD}(cd\u{2400}e".to_string()]);
        assert!(!p.truncated);
    }

    #[test]
    fn long_single_line_is_split_and_capped() {
        let big = vec![b'x'; TEXT_PREVIEW_CAP * 2];
        let p = decode_preview(&big, big.len() as u64);
        assert!(p.truncated);
        assert_eq!(p.rows.len(), TEXT_PREVIEW_CAP / TEXT_ROW_CHARS + 1);
        assert!(p.rows.iter().all(|r| r.chars().count() <= TEXT_ROW_CHARS));
    }
}
