//! The HTTP plumbing that the local engine modules share: an engine address read from a setting,
//! and one bounded `GET` of a model list.

use std::io::{ErrorKind, Read};
use std::net::{Ipv4Addr, Ipv6Addr};
use std::time::Duration;

use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};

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
///
/// Only a clear "no" from the network makes an engine [`NotRunning`](Self::NotRunning): a
/// refused connection, or an unreachable host or network. A host name that does not resolve,
/// silence (no answer within the time) and a connection that breaks are failures. See
/// [`classify`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum FetchError {
    /// The engine is not there: the connection was refused, or the host or network is
    /// unreachable. The engine is not running (or not reachable), which is a normal state.
    NotRunning,
    /// The host name does not resolve. The default engine addresses are loopback names that
    /// always resolve, so this is a wrong host name in a setting or a DNS fault, not an engine
    /// that is off. A temporary lookup error (`EAI_AGAIN`) cannot be told apart reliably from
    /// an unknown name (the system text is localized), so both are this failure.
    HostNotFound,
    /// No full answer came in time: a name lookup, connect, request or body that did not finish
    /// within the timeout. For example, an engine that accepts the connection and then stalls.
    TimedOut,
    /// The connection failed after it was made, for example a reset in the middle of the
    /// answer, or a socket error other than the "not running" ones.
    ConnectionBroken,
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
    let agent = ureq::Agent::with_parts(
        config,
        DefaultConnector::new(),
        LookupResolver(DefaultResolver::default()),
    );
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

/// ureq's default name resolver, except that a failed lookup is always
/// [`ureq::Error::HostNotFound`]. The default resolver gives the system lookup error as
/// `Error::Io`, which cannot be told apart from a socket error; this resolver is the only place
/// that knows the error came from the lookup. So a failed lookup gets its own error text ("the
/// host name does not resolve") and not the text of a broken connection. A lookup that does not
/// finish in time stays a timeout.
#[derive(Debug)]
struct LookupResolver<R = DefaultResolver>(R);

impl<R: Resolver> Resolver for LookupResolver<R> {
    fn resolve(
        &self,
        uri: &ureq::http::Uri,
        config: &ureq::config::Config,
        timeout: NextTimeout,
    ) -> Result<ResolvedSocketAddrs, ureq::Error> {
        self.0
            .resolve(uri, config, timeout)
            .map_err(|error| match error {
                ureq::Error::Io(_) => ureq::Error::HostNotFound,
                other => other,
            })
    }
}

/// The socket errors that mean "nothing is there": the connection was refused, or the host or
/// network has no route (including an address family that this machine cannot use). These
/// come only from a connect, never from a connection that was made.
fn means_not_running(kind: ErrorKind) -> bool {
    matches!(
        kind,
        ErrorKind::ConnectionRefused
            | ErrorKind::HostUnreachable
            | ErrorKind::NetworkUnreachable
            | ErrorKind::AddrNotAvailable
    )
}

/// The [`FetchError`] for a ureq error.
///
/// * Not running: `ConnectionFailed` (no connection was made) and `Io` with a kind that
///   [`means_not_running`].
/// * Host not found: `HostNotFound` (the name does not resolve; see [`LookupResolver`]). This
///   is a failure, not "not running": see [`FetchError::HostNotFound`].
/// * Timed out: `Timeout(_)` in any phase, and `Io` with `TimedOut`. With one overall timeout,
///   ureq does not tell a connect that timed out from an answer that stalled; both are silence,
///   not a clear "no", so both are failures.
/// * Connection broken: any other `Io` error (a reset, an early close).
///
/// A host with several addresses is classified by the error of the last address tried.
fn classify(error: ureq::Error) -> FetchError {
    match error {
        ureq::Error::BodyExceedsLimit(_) => FetchError::TooLarge,
        ureq::Error::ConnectionFailed => FetchError::NotRunning,
        ureq::Error::HostNotFound => FetchError::HostNotFound,
        ureq::Error::Io(error) if means_not_running(error.kind()) => FetchError::NotRunning,
        ureq::Error::Timeout(_) => FetchError::TimedOut,
        ureq::Error::Io(error) if error.kind() == ErrorKind::TimedOut => FetchError::TimedOut,
        ureq::Error::Io(_) => FetchError::ConnectionBroken,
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

    /// Only a clear "no" from the network means "not running"; an unknown host name, silence
    /// and a broken connection are failures.
    #[test]
    fn refused_and_unreachable_are_not_running_but_unknown_hosts_and_timeouts_fail() {
        use std::io;
        use ureq::Timeout;

        let io = |kind: ErrorKind| ureq::Error::Io(io::Error::from(kind));
        for error in [
            io(ErrorKind::ConnectionRefused),
            io(ErrorKind::HostUnreachable),
            io(ErrorKind::NetworkUnreachable),
            io(ErrorKind::AddrNotAvailable),
            ureq::Error::Io(io::Error::from_raw_os_error(111)), // ECONNREFUSED
            ureq::Error::ConnectionFailed,
        ] {
            let text = format!("{error:?}");
            assert_eq!(classify(error), FetchError::NotRunning, "{text}");
        }
        assert_eq!(
            classify(ureq::Error::HostNotFound),
            FetchError::HostNotFound
        );
        for reason in [
            Timeout::Global,
            Timeout::Resolve,
            Timeout::Connect,
            Timeout::RecvResponse,
            Timeout::RecvBody,
        ] {
            assert_eq!(
                classify(ureq::Error::Timeout(reason)),
                FetchError::TimedOut,
                "{reason:?}"
            );
        }
        assert_eq!(classify(io(ErrorKind::TimedOut)), FetchError::TimedOut);
        for kind in [
            ErrorKind::ConnectionReset,
            ErrorKind::ConnectionAborted,
            ErrorKind::BrokenPipe,
            ErrorKind::UnexpectedEof,
            ErrorKind::PermissionDenied,
            ErrorKind::Other,
        ] {
            assert_eq!(classify(io(kind)), FetchError::ConnectionBroken, "{kind:?}");
        }
        assert_eq!(
            classify(ureq::Error::BodyExceedsLimit(1)),
            FetchError::TooLarge
        );
        assert_eq!(classify(ureq::Error::Tls("x")), FetchError::Failed);
    }

    /// A resolver that fails with a fixed error, in place of the system lookup.
    #[derive(Debug)]
    struct FailingResolver(fn() -> ureq::Error);

    impl Resolver for FailingResolver {
        fn resolve(
            &self,
            _uri: &ureq::http::Uri,
            _config: &ureq::config::Config,
            _timeout: NextTimeout,
        ) -> Result<ResolvedSocketAddrs, ureq::Error> {
            Err((self.0)())
        }
    }

    /// A lookup error of the inner resolver (an `Io` error, which a socket error could also be)
    /// becomes `HostNotFound`, so an unknown name (NXDOMAIN) is a failure with its own text, not
    /// "not running" and not a broken connection. A lookup that does not finish in time stays a
    /// timeout.
    #[test]
    fn a_failed_name_lookup_is_host_not_found() {
        let resolve = |make: fn() -> ureq::Error| {
            let uri: ureq::http::Uri = "http://gpu-box.lan:11434/api/tags".parse().unwrap();
            let timeout = NextTimeout {
                after: Duration::from_millis(500).into(),
                reason: ureq::Timeout::Global,
            };
            LookupResolver(FailingResolver(make))
                .resolve(&uri, &ureq::config::Config::default(), timeout)
                .unwrap_err()
        };
        let lookup = resolve(|| {
            ureq::Error::Io(std::io::Error::other(
                "failed to lookup address information: Name or service not known",
            ))
        });
        assert!(matches!(lookup, ureq::Error::HostNotFound), "{lookup:?}");
        assert_eq!(classify(lookup), FetchError::HostNotFound);

        let slow = resolve(|| ureq::Error::Timeout(ureq::Timeout::Global));
        assert!(matches!(slow, ureq::Error::Timeout(_)), "{slow:?}");
        assert_eq!(classify(slow), FetchError::TimedOut);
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
