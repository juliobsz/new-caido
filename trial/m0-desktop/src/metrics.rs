//! Timing samples, periodic resource logs and the qualification report.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::time::Duration;

#[derive(Default)]
pub struct Series {
    samples_us: Vec<u64>,
}

impl Series {
    pub fn push(&mut self, d: Duration) {
        self.samples_us.push(d.as_micros() as u64);
    }

    pub fn len(&self) -> usize {
        self.samples_us.len()
    }

    /// Nearest-rank percentile in milliseconds.
    pub fn percentile_ms(&self, p: f64) -> Option<f64> {
        if self.samples_us.is_empty() {
            return None;
        }
        let mut v = self.samples_us.clone();
        v.sort_unstable();
        let rank = ((p / 100.0) * v.len() as f64).ceil().max(1.0) as usize;
        Some(v[rank.min(v.len()) - 1] as f64 / 1000.0)
    }
}

#[derive(Clone, Debug)]
pub struct ResourceSample {
    pub t_s: f64,
    pub phase: &'static str,
    pub rss_bytes: u64,
    pub queued_bytes: u64,
    pub resident_summaries: usize,
    pub total_rows: usize,
    pub detail_bytes: usize,
}

#[derive(Default)]
pub struct Metrics {
    pub series: BTreeMap<&'static str, Series>,
    pub resources: Vec<ResourceSample>,
    pub notes: BTreeMap<String, String>,
    pub checks: BTreeMap<String, (bool, String)>,
}

impl Metrics {
    pub fn record(&mut self, name: &'static str, d: Duration) {
        self.series.entry(name).or_default().push(d);
    }

    pub fn note(&mut self, k: impl Into<String>, v: impl Into<String>) {
        self.notes.insert(k.into(), v.into());
    }

    pub fn check(&mut self, k: impl Into<String>, ok: bool, detail: impl Into<String>) {
        self.checks.insert(k.into(), (ok, detail.into()));
    }

    pub fn to_json(&self) -> String {
        let mut s = String::from("{\n  \"notes\": {");
        for (i, (k, v)) in self.notes.iter().enumerate() {
            let _ = write!(s, "{}\n    {}: {}", comma(i), q(k), q(v));
        }
        s.push_str("\n  },\n  \"checks\": {");
        for (i, (k, (ok, d))) in self.checks.iter().enumerate() {
            let _ = write!(
                s,
                "{}\n    {}: {{\"pass\": {ok}, \"detail\": {}}}",
                comma(i),
                q(k),
                q(d)
            );
        }
        s.push_str("\n  },\n  \"timings_ms\": {");
        for (i, (k, v)) in self.series.iter().enumerate() {
            let f = |p| {
                v.percentile_ms(p)
                    .map_or("null".to_string(), |x| format!("{x:.3}"))
            };
            let _ = write!(
                s,
                "{}\n    {}: {{\"count\": {}, \"p50\": {}, \"p95\": {}, \"p99\": {}, \"max\": {}}}",
                comma(i),
                q(k),
                v.len(),
                f(50.0),
                f(95.0),
                f(99.0),
                f(100.0)
            );
        }
        s.push_str("\n  },\n  \"resources\": [");
        for (i, r) in self.resources.iter().enumerate() {
            let _ = write!(
                s,
                "{}\n    {{\"t_s\": {:.1}, \"phase\": {}, \"rss_bytes\": {}, \"queued_bytes\": {}, \"resident_summaries\": {}, \"total_rows\": {}, \"detail_bytes\": {}}}",
                comma(i),
                r.t_s,
                q(r.phase),
                r.rss_bytes,
                r.queued_bytes,
                r.resident_summaries,
                r.total_rows,
                r.detail_bytes
            );
        }
        s.push_str("\n  ]\n}\n");
        s
    }
}

fn comma(i: usize) -> &'static str {
    if i == 0 { "" } else { "," }
}

fn q(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            c if (c as u32) < 0x20 => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

pub fn rss_bytes() -> u64 {
    memory_stats::memory_stats().map_or(0, |m| m.physical_mem as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_use_nearest_rank() {
        let mut s = Series::default();
        for ms in 1..=100 {
            s.push(Duration::from_millis(ms));
        }
        assert_eq!(s.percentile_ms(95.0), Some(95.0));
        assert_eq!(s.percentile_ms(50.0), Some(50.0));
        assert_eq!(s.percentile_ms(100.0), Some(100.0));
    }

    #[test]
    fn json_escapes_strings() {
        let mut m = Metrics::default();
        m.note("gpu", "a \"b\"\n");
        assert!(m.to_json().contains("\"a \\\"b\\\"\\n\""));
    }
}
