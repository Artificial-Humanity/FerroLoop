//! Pure endpoint and model-list helpers for local inference engine adapters.

use std::collections::BTreeSet;
use std::net::{Ipv4Addr, Ipv6Addr};

use serde_json::Value;

use crate::catalog::{ParseError, ParseReport, SkipReason, SkippedRow, trimmed_id};

/// Where an engine listens: `http` or `https`, a host, a port and an optional path prefix.
/// Built only by the engine modules from their settings; never holds userinfo, a query or a
/// fragment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseUrl {
    pub https: bool,
    /// A DNS name (lowercase), an IPv4 address, or an IPv6 address in brackets.
    pub host: String,
    pub port: u16,
    /// Empty, or a path that starts with `/` and does not end with one.
    pub path: String,
}

impl BaseUrl {
    pub fn http(host: String, port: u16) -> Self {
        Self {
            https: false,
            host,
            port,
            path: String::new(),
        }
    }

    /// The URL of `path` (which starts with `/`) on this engine.
    pub fn join(&self, path: &str) -> String {
        let scheme = if self.https { "https" } else { "http" };
        format!("{scheme}://{}:{}{}{path}", self.host, self.port, self.path)
    }
}

/// A host as an engine setting names it: a DNS name, an IPv4 address, or an IPv6 address in
/// brackets. The unspecified addresses `0.0.0.0` and `[::]` (an engine's "listen on every
/// interface" setting) become the loopback address, where the engine's own client connects.
/// `None` for anything else (a bare IPv6 address, userinfo, a path, spaces).
pub fn parse_host(text: &str) -> Option<String> {
    if let Some(inner) = text.strip_prefix('[').and_then(|t| t.strip_suffix(']')) {
        let ip: Ipv6Addr = inner.parse().ok()?;
        let ip = if ip.is_unspecified() {
            Ipv6Addr::LOCALHOST
        } else {
            ip
        };
        return Some(format!("[{ip}]"));
    }
    if let Ok(ip) = text.parse::<Ipv4Addr>() {
        let ip = if ip.is_unspecified() {
            Ipv4Addr::LOCALHOST
        } else {
            ip
        };
        return Some(ip.to_string());
    }
    let label_ok = |label: &str| {
        !label.is_empty()
            && label.len() <= 63
            && !label.starts_with('-')
            && !label.ends_with('-')
            && label
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-')
    };
    (text.len() <= 253 && text.split('.').all(label_ok)).then(|| text.to_ascii_lowercase())
}

/// A TCP port written in decimal: 1 to 65535.
pub fn parse_port(text: &str) -> Option<u16> {
    if text.is_empty() || text.len() > 5 || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse::<u16>().ok().filter(|&port| port != 0)
}

/// Decode a model-list response without keeping its contents in error messages.
pub fn parse_json(bytes: &[u8]) -> Result<Value, ParseError> {
    serde_json::from_slice(bytes).map_err(|error| ParseError::InvalidJson(error.classify()))
}

/// The ids in `rows` that `field` gives, trimmed, sorted and without repeats, by the
/// [`trimmed_id`] rules. Rows that `hidden` selects are left out and counted as hidden; rows
/// without a usable id and repeats are skipped and counted.
pub fn model_ids<'a>(
    rows: &'a [Value],
    field: impl Fn(&'a Value) -> Option<&'a Value>,
    hidden: impl Fn(&Value) -> bool,
    report: &mut ParseReport,
) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    for (index, row) in rows.iter().enumerate() {
        let id = if !row.is_object() {
            Err(SkipReason::NotAnObject)
        } else if hidden(row) {
            report.hidden_rows += 1;
            continue;
        } else {
            trimmed_id(field(row).and_then(Value::as_str))
        };
        let reason = match id {
            Ok(id) if ids.contains(&id) => SkipReason::DuplicateId(id),
            Ok(id) => {
                ids.insert(id);
                continue;
            }
            Err(reason) => reason,
        };
        report.skipped_rows.push(SkippedRow {
            file: None,
            index,
            reason,
        });
    }
    ids
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_are_names_or_addresses_and_unspecified_means_loopback() {
        for (text, host) in [
            ("127.0.0.1", "127.0.0.1"),
            ("0.0.0.0", "127.0.0.1"),
            ("[::]", "[::1]"),
            ("[::1]", "[::1]"),
            ("[fe80::1]", "[fe80::1]"),
            ("LocalHost", "localhost"),
            ("gpu-box.lan", "gpu-box.lan"),
        ] {
            assert_eq!(parse_host(text).as_deref(), Some(host), "{text}");
        }
        for bad in [
            "",
            "::1",
            "user@host",
            "host/path",
            "host name",
            "-host",
            "host-",
            "a..b",
            "[nothex]",
            "host\n",
            "höst",
        ] {
            assert_eq!(parse_host(bad), None, "{bad:?}");
        }
        assert_eq!(parse_host(&"a".repeat(64)), None);
    }

    #[test]
    fn ports_are_decimal_and_nonzero() {
        assert_eq!(parse_port("11434"), Some(11434));
        assert_eq!(parse_port("65535"), Some(65535));
        for bad in ["", "0", "65536", "+80", "-1", "8o", "000080"] {
            assert_eq!(parse_port(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn join_builds_the_engine_url() {
        let mut base = BaseUrl::http("127.0.0.1".into(), 11434);
        assert_eq!(base.join("/api/tags"), "http://127.0.0.1:11434/api/tags");
        base.https = true;
        base.path = "/ollama".into();
        assert_eq!(
            base.join("/api/tags"),
            "https://127.0.0.1:11434/ollama/api/tags"
        );
    }
}
