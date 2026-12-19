//! Map core edit ranges onto aligned, bounded rows for a shared viewport.
use super::AppState;
use gpui_kit::{App, Task};
use std::ops::Range;
use workbench_core::tools::diff::{self, Config, Edit, Ranges, Summary};
pub(super) use workbench_core::tools::diff::{Kind, Mode};

pub(super) struct Cell {
    pub offset: usize,
    pub text: String,
    pub highlights: Vec<Range<usize>>,
}
pub(super) struct Row {
    pub kind: Kind,
    pub left: Option<Cell>,
    pub right: Option<Cell>,
}
pub(super) struct Report {
    pub mode: Mode,
    pub summary: Summary,
    pub rows: Vec<Row>,
    pub changes: Vec<usize>,
}

impl AppState {
    pub(super) fn compare_text(
        &self,
        left: String,
        right: String,
        mode: Mode,
        cx: &App,
    ) -> Task<Result<Report, String>> {
        cx.background_executor().spawn(async move {
            let comparison = diff::compare(
                left.as_bytes(),
                right.as_bytes(),
                Config {
                    mode,
                    context: diff::MAX_BYTES,
                },
            )
            .map_err(|e| e.to_string())?;
            let mut report = Report {
                mode: comparison.mode,
                summary: comparison.summary,
                rows: Vec::new(),
                changes: Vec::new(),
            };
            for edit in comparison.hunks.iter().flat_map(|h| &h.edits) {
                let first = report.rows.len();
                let mut a = cells(&left, edit, report.mode, |r| r.left.clone());
                let mut b = cells(&right, edit, report.mode, |r| r.right.clone());
                loop {
                    let (left, right) = (a.next(), b.next());
                    if left.is_none() && right.is_none() {
                        break;
                    }
                    report.push_pair(edit.kind, left, right)?;
                }
                if edit.kind != Kind::Equal {
                    let focus = report.rows[first..].iter().position(|row| {
                        [&row.left, &row.right]
                            .into_iter()
                            .flatten()
                            .any(|cell| !cell.highlights.is_empty())
                    });
                    report.changes.push(first + focus.unwrap_or(0));
                }
            }
            Ok(report)
        })
    }
}

fn cells<'a>(
    input: &'a str,
    edit: &'a Edit,
    mode: Mode,
    side: fn(&Ranges) -> Range<usize>,
) -> impl Iterator<Item = Cell> + 'a {
    let range = side(&edit.bytes);
    let mut start = range.start;
    let mut line = side(&edit.units).start + 1;
    let mut spans = edit.highlights.iter().map(side).peekable();
    std::iter::from_fn(move || {
        if start >= range.end {
            return None;
        }
        let offset = if mode == Mode::Line { line } else { start };
        let (end, text) = if mode == Mode::Byte {
            let end = (start + 12).min(range.end);
            let text = input.as_bytes()[start..end]
                .iter()
                .map(|b| format!("{b:02x}"))
                .collect::<Vec<_>>()
                .join(" ");
            (end, text)
        } else {
            let rest = &input[start..range.end];
            let slice = rest.split_inclusive('\n').next()?;
            let end = start + slice.len();
            let text = slice
                .replace('\r', "␍")
                .replace('\n', "↵")
                .replace('\t', "⇥");
            (end, text)
        };
        let mut highlights = Vec::new();
        if mode == Mode::Line {
            let mut pos = start;
            let mut out = 0;
            while let Some(span) = spans.next_if(|span| span.start < end) {
                if !span.is_empty() && span.start >= pos && span.end <= end {
                    let translate = |a: usize, b: usize| {
                        b - a
                            + input.as_bytes()[a..b]
                                .iter()
                                .filter(|b| matches!(b, b'\n' | b'\r' | b'\t'))
                                .count()
                                * 2
                    };
                    let first = out + translate(pos, span.start);
                    out = first + translate(span.start, span.end);
                    pos = span.end;
                    highlights.push(first..out);
                }
            }
            line += 1;
        }
        start = end;
        Some(Cell {
            offset,
            text,
            highlights,
        })
    })
}

// Wrap each pair independently so long lines don't separate subsequent pairs.
// Highlight offsets here are UTF-8 bytes within the displayed line.
impl Cell {
    fn wrap(self) -> Vec<Self> {
        const WIDTH: usize = 44;
        if self.text.len() <= WIDTH {
            return vec![self];
        }
        let mut rows = Vec::new();
        let mut start = 0;
        let mut spans = self.highlights.into_iter().peekable();
        while start < self.text.len() {
            let end = self
                .text
                .floor_char_boundary((start + WIDTH).min(self.text.len()));
            let mut highlights = Vec::new();
            while let Some(range) = spans.peek().filter(|r| r.start < end) {
                highlights.push(range.start.saturating_sub(start)..range.end.min(end) - start);
                if range.end > end {
                    break;
                }
                spans.next();
            }
            rows.push(Self {
                offset: self.offset,
                text: self.text[start..end].to_owned(),
                highlights,
            });
            start = end;
        }
        rows
    }
}

impl Report {
    fn push_pair(
        &mut self,
        kind: Kind,
        left: Option<Cell>,
        right: Option<Cell>,
    ) -> Result<(), String> {
        let mut a = left.into_iter().flat_map(Cell::wrap);
        let mut b = right.into_iter().flat_map(Cell::wrap);
        loop {
            let (left, right) = (a.next(), b.next());
            if left.is_none() && right.is_none() {
                return Ok(());
            }
            if self.rows.len() >= 100_000 {
                return Err(
                    "Comparison exceeds 100,000 display rows. Select a smaller excerpt.".into(),
                );
            }
            self.rows.push(Row { kind, left, right });
        }
    }
}
