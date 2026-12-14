//! One bounded HTTP `GET` of a local engine's model list.

use std::io::{ErrorKind, Read};
use std::time::Duration;

use ferrohost_adapter_support::cache::MAX_CACHE_FILE_BYTES;
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs, Resolver};
use ureq::unversioned::transport::{DefaultConnector, NextTimeout};

/// The largest model-list answer read from an engine: 1 MiB, the limit for vendor cache files
/// ([`MAX_CACHE_FILE_BYTES`]). A larger answer is an error, so a broken
/// or hostile engine cannot make the Hub hold a large buffer.
pub(super) const MAX_RESPONSE_BYTES: u64 = MAX_CACHE_FILE_BYTES;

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
}
