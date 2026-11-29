//! The HTTP plumbing that the local engine modules share: an engine address read from a setting,
//! and one bounded `GET` of a model list.

use std::io::Read;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::time::Duration;

/// The largest model-list answer read from an engine: 1 MiB, the limit for vendor cache files
/// ([`crate::catalog_common::MAX_CACHE_FILE_BYTES`]). A larger answer is an error, so a broken
/// or hostile engine cannot make the Hub hold a large buffer.
pub(super) const MAX_RESPONSE_BYTES: u64 = crate::catalog_common::MAX_CACHE_FILE_BYTES;

/// Where an engine listens: `http` or `https`, a host, a port and an optional path prefix.
/// Built only by the engine modules from their settings; never holds userinfo, a query or a
/// fragment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct BaseUrl {
    pub(super) https: bool,
    /// A DNS name (lowercase), an IPv4 address, or an IPv6 address in brackets.
    pub(super) host: String,
    pub(super) port: u16,
    /// Empty, or a path that starts with `/` and does not end with one.
    pub(super) path: String,
}

impl BaseUrl {
    pub(super) fn http(host: String, port: u16) -> Self {
        Self {
            https: false,
            host,
            port,
            path: String::new(),
        }
    }

    /// The URL of `path` (which starts with `/`) on this engine.
    pub(super) fn join(&self, path: &str) -> String {
        let scheme = if self.https { "https" } else { "http" };
        format!("{scheme}://{}:{}{}{path}", self.host, self.port, self.path)
    }
}

/// A host as an engine setting names it: a DNS name, an IPv4 address, or an IPv6 address in
/// brackets. The unspecified addresses `0.0.0.0` and `[::]` (an engine's "listen on every
/// interface" setting) become the loopback address, where the engine's own client connects.
/// `None` for anything else (a bare IPv6 address, userinfo, a path, spaces).
pub(super) fn parse_host(text: &str) -> Option<String> {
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
pub(super) fn parse_port(text: &str) -> Option<u16> {
    if text.is_empty() || text.len() > 5 || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse::<u16>().ok().filter(|&port| port != 0)
}

/// Why a model-list request gave no usable bytes. Carries no response content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FetchError {
    /// No answer: the connection was refused, the host is unknown, or no answer came in time.
    /// The engine is not running (or not reachable), which is a normal state.
    Unreachable,
    /// A `3xx` answer. Redirects are never followed, so a request never leaves the configured
    /// host.
    Redirect,
    /// A status other than `2xx` or `3xx`.
    Status(u16),
    /// More than [`MAX_RESPONSE_BYTES`] bytes.
    TooLarge,
    /// Any other failure, such as a TLS error or a broken HTTP answer.
    Failed,
}

/// `GET url` and return the body of a `2xx` answer, at most [`MAX_RESPONSE_BYTES`] bytes.
///
/// The whole call (name lookup, connect, request and body) must finish within `timeout`.
/// Redirects are not followed, and no proxy is used: the process proxy settings are not read
/// (a catalog reads settings only through its context) and a loopback engine must not be sent
/// through a proxy.
pub(super) fn get(url: &str, timeout: Duration) -> Result<Vec<u8>, FetchError> {
    let config = ureq::Agent::config_builder()
        .timeout_global(Some(timeout))
        .max_redirects(0)
        .http_status_as_error(false)
        .proxy(None)
        .build();
    let agent = ureq::Agent::new_with_config(config);
    // `identity`: ureq asks for gzip by default and decodes it after its size limit, which
    // counts the bytes on the wire. The body is also capped after decoding (below), for an
    // engine that compresses anyway.
    let mut response = agent
        .get(url)
        .header("accept", "application/json")
        .header("accept-encoding", "identity")
        .call()
        .map_err(classify)?;
    let status = response.status();
    if status.is_redirection() {
        return Err(FetchError::Redirect);
    }
    if !status.is_success() {
        return Err(FetchError::Status(status.as_u16()));
    }
    // ureq's limit counts the bytes on the wire, before a `content-encoding` is decoded, so the
    // decoded bytes are capped too (`take`). Both caps are one byte more than the maximum
    // (ureq fails a read once its limit is used up, even at the end of the body), and the size
    // is checked here: exactly `MAX_RESPONSE_BYTES` is read, and never more than one byte past
    // it is decoded or held.
    let mut bytes = Vec::new();
    response
        .body_mut()
        .with_config()
        .limit(MAX_RESPONSE_BYTES + 1)
        .reader()
        .take(MAX_RESPONSE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| classify(ureq::Error::from(error)))?;
    if bytes.len() as u64 > MAX_RESPONSE_BYTES {
        return Err(FetchError::TooLarge);
    }
    Ok(bytes)
}

fn classify(error: ureq::Error) -> FetchError {
    match error {
        ureq::Error::BodyExceedsLimit(_) => FetchError::TooLarge,
        ureq::Error::Timeout(_)
        | ureq::Error::ConnectionFailed
        | ureq::Error::HostNotFound
        | ureq::Error::Io(_) => FetchError::Unreachable,
        _ => FetchError::Failed,
    }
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
