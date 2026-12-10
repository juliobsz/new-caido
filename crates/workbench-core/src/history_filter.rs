use std::fmt;

use crate::project::ExchangeSummary;

pub const HISTORY_FILTER_GRAMMAR_VERSION: u32 = 1;

/// The v1 history grammar consists of field equality terms joined by `and`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct HistoryFilter {
    pub(crate) method: Option<String>,
    pub(crate) host: Option<String>,
    pub(crate) status: Option<u16>,
    pub(crate) impossible: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FilterError {
    pub offset: usize,
    message: &'static str,
}

impl fmt::Display for FilterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.message)
    }
}

impl std::error::Error for FilterError {}

impl HistoryFilter {
    pub fn parse(text: &str) -> Result<Self, FilterError> {
        let mut input = Input {
            rest: text,
            len: text.len(),
        };
        let mut filter = Self::default();
        while let Some((at, field)) = input.token() {
            let name = field.to_ascii_lowercase();
            if !matches!(name.as_str(), "method" | "host" | "status") {
                return Err(error(at, "Expected method, host or status"));
            }
            let (at, equal) = input.required("Expected '='")?;
            if equal != "=" {
                return Err(error(at, "Expected '='"));
            }
            let (at, value) = input.required("Expected a filter value")?;
            if value == "=" {
                return Err(error(at, "Expected a filter value"));
            }
            filter.impossible |= match name.as_str() {
                "method" => set_term(&mut filter.method, value.to_owned()),
                "host" => {
                    let host_end = authority_host(value).len();
                    if value[host_end..].starts_with(':') {
                        return Err(error(
                            at + host_end,
                            "Remove the port. Use a host alone, such as example.test or [::1]",
                        ));
                    }
                    set_term(&mut filter.host, value.to_ascii_lowercase())
                }
                _ => {
                    let status = value
                        .parse::<u16>()
                        .ok()
                        .filter(|n| {
                            value.len() == 3
                                && value.bytes().all(|b| b.is_ascii_digit())
                                && (100..=999).contains(n)
                        })
                        .ok_or_else(|| error(at, "Expected a three-digit status code"))?;
                    set_term(&mut filter.status, status)
                }
            };
            let Some((at, and)) = input.token() else {
                break;
            };
            if !and.eq_ignore_ascii_case("and") {
                return Err(error(at, "Expected 'and'"));
            }
            if input.rest.trim_start().is_empty() {
                return Err(error(text.len(), "Expected a field after 'and'"));
            }
        }
        Ok(filter)
    }

    pub fn matches_summary(&self, summary: &ExchangeSummary) -> bool {
        !self.impossible
            && self.method.as_ref().is_none_or(|m| *m == summary.method)
            && self
                .host
                .as_ref()
                .is_none_or(|h| h.eq_ignore_ascii_case(authority_host(&summary.authority)))
            && self.status.is_none_or(|s| Some(s) == summary.status_code)
    }
}

fn authority_host(authority: &str) -> &str {
    if authority.starts_with('[')
        && let Some(end) = authority.find(']')
    {
        return &authority[..=end];
    }
    authority
        .split_once(':')
        .map_or(authority, |(host, _)| host)
}

fn set_term<T: PartialEq>(slot: &mut Option<T>, value: T) -> bool {
    match slot {
        Some(previous) => *previous != value,
        None => {
            *slot = Some(value);
            false
        }
    }
}

fn error(offset: usize, message: &'static str) -> FilterError {
    FilterError { offset, message }
}

struct Input<'a> {
    rest: &'a str,
    len: usize,
}

impl<'a> Input<'a> {
    fn token(&mut self) -> Option<(usize, &'a str)> {
        self.rest = self.rest.trim_start();
        if self.rest.is_empty() {
            return None;
        }
        let start = self.len - self.rest.len();
        let end = if self.rest.starts_with('=') {
            1
        } else {
            self.rest
                .find(|c: char| c.is_whitespace() || c == '=')
                .unwrap_or(self.rest.len())
        };
        let (token, rest) = self.rest.split_at(end);
        self.rest = rest;
        Some((start, token))
    }

    fn required(&mut self, message: &'static str) -> Result<(usize, &'a str), FilterError> {
        self.token().ok_or_else(|| error(self.len, message))
    }
}

#[cfg(test)]
mod tests {
    use super::HistoryFilter;

    #[test]
    fn host_filters_report_the_port_separator() {
        for (query, host) in [
            ("host = localhost:8080", "localhost"),
            ("method=GET and host=[2001:db8::1]:443", "[2001:db8::1]"),
        ] {
            let err = HistoryFilter::parse(query).unwrap_err();
            assert_eq!(err.offset, query.find(host).unwrap() + host.len());
            assert_eq!(
                err.to_string(),
                "Remove the port. Use a host alone, such as example.test or [::1]"
            );
        }
    }

    #[test]
    fn host_filters_accept_hostnames_and_ip_addresses_without_ports() {
        for host in ["LOCALHOST", "Example.TEST", "127.0.0.1", "[2001:DB8::1]"] {
            let filter = HistoryFilter::parse(&format!("host={host}")).unwrap();
            assert_eq!(
                filter.host.as_deref(),
                Some(host.to_ascii_lowercase().as_str())
            );
        }
    }
}
