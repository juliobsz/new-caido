//! History model: compact field index, filter evaluation and a bounded page
//! cache of materialized summaries.

use crate::fixture::{self, HOSTS, METHODS, RowKey, Summary};
use std::collections::VecDeque;
use std::ops::Range;
use std::rc::Rc;

pub const PAGE_ROWS: usize = 128;
pub const MAX_CACHED_PAGES: usize = 16;

#[derive(Clone, Debug, PartialEq)]
pub struct FilterError {
    /// Byte offset into the filter text.
    pub at: usize,
    pub message: String,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Filter {
    methods: Option<Vec<u8>>,
    status: Option<StatusMatch>,
    hosts: Option<Vec<u8>>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum StatusMatch {
    Exact(u16),
    Class(u16),
    None,
}

impl Filter {
    /// Parse `field:value` terms joined by whitespace (logical AND).
    /// Fields: `method`, `status` (`404`, `4xx` or `none`) and `host` (substring).
    pub fn parse(text: &str) -> Result<Option<Filter>, FilterError> {
        let mut f = Filter::default();
        let mut any = false;
        let mut pos = 0;
        for term in text.split(' ') {
            let at = pos;
            pos += term.len() + 1;
            if term.is_empty() {
                continue;
            }
            any = true;
            let Some((field, value)) = term.split_once(':') else {
                return Err(FilterError {
                    at,
                    message: format!("expected field:value, found `{term}`"),
                });
            };
            if value.is_empty() {
                return Err(FilterError {
                    at,
                    message: format!("missing value for `{field}`"),
                });
            }
            match field.to_ascii_lowercase().as_str() {
                "method" => {
                    let v = value.to_ascii_uppercase();
                    let Some(i) = METHODS.iter().position(|m| *m == v) else {
                        return Err(FilterError {
                            at,
                            message: format!("unknown method `{value}`"),
                        });
                    };
                    f.methods = Some(vec![i as u8]);
                }
                "status" => {
                    let lower = value.to_ascii_lowercase();
                    f.status = Some(if lower == "none" {
                        StatusMatch::None
                    } else if lower.len() == 3 && lower.ends_with("xx") {
                        match lower[..1].parse::<u16>() {
                            Ok(c @ 1..=5) => StatusMatch::Class(c),
                            _ => {
                                return Err(FilterError {
                                    at,
                                    message: format!("bad status class `{value}`"),
                                });
                            }
                        }
                    } else {
                        match value.parse::<u16>() {
                            Ok(s @ 100..=599) => StatusMatch::Exact(s),
                            _ => {
                                return Err(FilterError {
                                    at,
                                    message: format!("bad status `{value}`"),
                                });
                            }
                        }
                    });
                }
                "host" => {
                    let v = value.to_ascii_lowercase();
                    let ids: Vec<u8> = HOSTS
                        .iter()
                        .enumerate()
                        .filter(|(_, h)| h.contains(v.as_str()))
                        .map(|(i, _)| i as u8)
                        .collect();
                    f.hosts = Some(ids);
                }
                other => {
                    return Err(FilterError {
                        at,
                        message: format!("unknown field `{other}`"),
                    });
                }
            }
        }
        Ok(any.then_some(f))
    }

    pub fn matches(&self, k: RowKey) -> bool {
        if let Some(m) = &self.methods
            && !m.contains(&k.method)
        {
            return false;
        }
        if let Some(h) = &self.hosts
            && !h.contains(&k.host)
        {
            return false;
        }
        match self.status {
            Some(StatusMatch::Exact(s)) if k.status != s => false,
            Some(StatusMatch::Class(c)) if k.status / 100 != c => false,
            Some(StatusMatch::None) if k.status != 0 => false,
            _ => true,
        }
    }
}

struct Page {
    index: usize,
    rows: Vec<Rc<Summary>>,
}

pub struct History {
    seed: u64,
    keys: Vec<RowKey>,
    filter: Option<Filter>,
    /// Matching IDs in ascending order when a filter is active.
    matches: Option<Vec<u32>>,
    pages: VecDeque<Page>,
    pub materialized_total: u64,
    pub max_resident: usize,
}

impl History {
    pub fn new(seed: u64, rows: u64) -> Self {
        let mut h = Self {
            seed,
            keys: Vec::with_capacity(rows as usize + 70_000),
            filter: None,
            matches: None,
            pages: VecDeque::new(),
            materialized_total: 0,
            max_resident: 0,
        };
        h.append(rows as usize);
        h
    }

    pub fn seed(&self) -> u64 {
        self.seed
    }

    pub fn total(&self) -> usize {
        self.keys.len()
    }

    /// Append `n` new exchanges. Returns how many are visible under the filter.
    pub fn append(&mut self, n: usize) -> usize {
        let start = self.keys.len() as u64;
        let mut visible = 0;
        for id in start..start + n as u64 {
            let k = fixture::row_key(self.seed, id);
            self.keys.push(k);
            if let (Some(f), Some(m)) = (&self.filter, &mut self.matches) {
                if f.matches(k) {
                    m.push(id as u32);
                    visible += 1;
                }
            } else {
                visible += 1;
            }
        }
        visible
    }

    pub fn set_filter(&mut self, filter: Option<Filter>) {
        self.matches = filter.as_ref().map(|f| {
            self.keys
                .iter()
                .enumerate()
                .filter(|(_, k)| f.matches(**k))
                .map(|(i, _)| i as u32)
                .collect()
        });
        self.filter = filter;
        self.pages.clear();
    }

    pub fn is_filtered(&self) -> bool {
        self.filter.is_some()
    }

    pub fn row_count(&self) -> usize {
        self.matches.as_ref().map_or(self.keys.len(), Vec::len)
    }

    pub fn id_at(&self, row: usize) -> Option<u64> {
        match &self.matches {
            Some(m) => m.get(row).map(|id| *id as u64),
            None => (row < self.keys.len()).then_some(row as u64),
        }
    }

    pub fn row_of(&self, id: u64) -> Option<usize> {
        match &self.matches {
            Some(m) => m.binary_search(&(id as u32)).ok(),
            None => ((id as usize) < self.keys.len()).then_some(id as usize),
        }
    }

    pub fn summary(&self, id: u64) -> Summary {
        fixture::summary(self.seed, id)
    }

    pub fn resident(&self) -> usize {
        self.pages.iter().map(|p| p.rows.len()).sum()
    }

    /// Return summaries for `rows`, materializing at most the pages they touch.
    pub fn rows(&mut self, rows: Range<usize>) -> Vec<Rc<Summary>> {
        let rows = rows.start.min(self.row_count())..rows.end.min(self.row_count());
        let mut out = Vec::with_capacity(rows.len());
        let mut row = rows.start;
        while row < rows.end {
            let page_ix = row / PAGE_ROWS;
            let page_start = page_ix * PAGE_ROWS;
            let page_len = (self.row_count() - page_start).min(PAGE_ROWS);
            let pos = self.pages.iter().position(|p| p.index == page_ix);
            let page = match pos {
                // A partial tail page is refreshed once appends extend it.
                Some(p) if self.pages[p].rows.len() == page_len => {
                    let page = self.pages.remove(p).unwrap();
                    self.pages.push_back(page);
                    self.pages.back().unwrap()
                }
                stale => {
                    if let Some(p) = stale {
                        self.pages.remove(p);
                    }
                    let built: Vec<Rc<Summary>> = (page_start..page_start + page_len)
                        .filter_map(|r| self.id_at(r))
                        .map(|id| Rc::new(fixture::summary(self.seed, id)))
                        .collect();
                    self.materialized_total += built.len() as u64;
                    if self.pages.len() >= MAX_CACHED_PAGES {
                        self.pages.pop_front();
                    }
                    self.pages.push_back(Page {
                        index: page_ix,
                        rows: built,
                    });
                    self.max_resident = self.max_resident.max(self.resident());
                    self.pages.back().unwrap()
                }
            };
            let end = rows.end.min(page_start + page_len);
            out.extend(
                page.rows[row - page_start..end - page_start]
                    .iter()
                    .cloned(),
            );
            row = end;
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fixture::DEFAULT_SEED;

    #[test]
    fn parses_and_reports_errors_in_place() {
        assert_eq!(Filter::parse("  ").unwrap(), None);
        assert!(
            Filter::parse("method:get status:4xx host:api")
                .unwrap()
                .is_some()
        );
        let e = Filter::parse("method:GET bogus").unwrap_err();
        assert_eq!(e.at, 11);
        let e = Filter::parse("status:999").unwrap_err();
        assert_eq!(e.at, 0);
        assert!(Filter::parse("colour:red").is_err());
    }

    #[test]
    fn filter_matches_generated_rows() {
        let mut h = History::new(DEFAULT_SEED, 20_000);
        h.set_filter(Filter::parse("status:404 method:POST").unwrap());
        assert!(h.row_count() > 0 && h.row_count() < 20_000);
        for s in h.rows(0..h.row_count().min(500)) {
            assert_eq!(s.status, 404);
            assert_eq!(s.method, "POST");
        }
        let before = h.row_count();
        let added = h.append(5_000);
        assert_eq!(h.row_count(), before + added);
    }

    #[test]
    fn history_never_materializes_everything() {
        let mut h = History::new(DEFAULT_SEED, 100_000);
        for start in (0..100_000).step_by(997) {
            let rows = h.rows(start..start + 60);
            assert!(rows.len() <= 60);
        }
        assert!(h.max_resident <= PAGE_ROWS * MAX_CACHED_PAGES);
        assert!(h.resident() <= PAGE_ROWS * MAX_CACHED_PAGES);
    }

    #[test]
    fn selection_survives_reordering_by_id() {
        let mut h = History::new(DEFAULT_SEED, 10_000);
        let id = h.id_at(5_000).unwrap();
        h.set_filter(Filter::parse("method:GET").unwrap());
        let key = fixture::row_key(DEFAULT_SEED, id);
        assert_eq!(h.row_of(id).is_some(), key.method == 0);
        h.set_filter(None);
        assert_eq!(h.row_of(id), Some(5_000));
    }

    #[test]
    fn tail_page_refreshes_after_append() {
        let mut h = History::new(DEFAULT_SEED, 130);
        assert_eq!(h.rows(128..140).len(), 2);
        h.append(10);
        assert_eq!(h.rows(128..140).len(), 12);
    }
}
