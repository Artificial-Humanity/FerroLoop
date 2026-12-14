//! Native endpoint evidence for Antigravity reset and interrupt.

use std::borrow::Cow;

use crate::{CSRF_TOKEN_ENV, LS_ADDRESS_ENV, loopback_ls_port};

fn nonempty_hint(hint: Option<&str>) -> Option<&str> {
    hint.map(str::trim).filter(|hint| !hint.is_empty())
}

fn address_candidates<'a>(
    route: Option<&'a str>,
    environment: Option<&'a str>,
) -> impl Iterator<Item = &'a str> {
    let route = nonempty_hint(route);
    route
        .into_iter()
        .chain(nonempty_hint(environment).filter(|environment| Some(*environment) != route))
}

/// Try the route and environment addresses in order, leaving the probe to the caller.
pub fn listening_address<'a>(
    route: Option<&'a str>,
    environment: Option<&'a str>,
    mut is_listening: impl FnMut(&str) -> bool,
) -> Option<&'a str> {
    address_candidates(route, environment).find(|address| is_listening(address))
}

/// Describe why a reset could not find a listening address, citing the first hint.
pub fn reset_address_error(route: Option<&str>, environment: Option<&str>) -> String {
    match address_candidates(route, environment).next() {
        Some(address) if loopback_ls_port(address).is_none() => {
            format!("antigravity reset could not parse a port from {address}")
        }
        Some(address) => format!(
            "antigravity reset needs a listening language-server address; {address} is not accepting connections on 127.0.0.1"
        ),
        None => format!(
            "antigravity reset needs a listening language-server address (route ls_address or {LS_ADDRESS_ENV})"
        ),
    }
}

/// Control calls consult the environment only when the route has no usable token.
pub fn csrf_token(
    route: Option<&str>,
    read_environment: impl FnOnce() -> Option<String>,
) -> Option<Cow<'_, str>> {
    if let Some(token) = nonempty_hint(route) {
        return Some(Cow::Borrowed(token));
    }
    read_environment()
        .and_then(|token| nonempty_hint(Some(&token)).map(|token| Cow::Owned(token.to_owned())))
}

/// Check the selected native control endpoint before constructing a request.
pub fn checked_endpoint<'a>(
    address: &str,
    csrf: Option<&'a str>,
    operation: &str,
) -> Result<(u16, &'a str), String> {
    let csrf = csrf.ok_or_else(|| {
        format!("antigravity {operation} needs a csrf token (route csrf_token or {CSRF_TOKEN_ENV})")
    })?;
    if csrf.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
        return Err(format!(
            "antigravity {operation} csrf token is not a single header value"
        ));
    }
    let port = loopback_ls_port(address)
        .ok_or_else(|| format!("antigravity {operation} could not parse a port from {address}"))?;
    Ok((port, csrf))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_control_probes_trimmed_hints_in_order_and_deduplicates_exactly() {
        let mut probes = Vec::new();
        let matched = listening_address(
            Some(" localhost:7123 "),
            Some("\tlocalhost:7123"),
            |address| {
                probes.push(address.to_owned());
                false
            },
        );
        assert_eq!(matched, None);
        assert_eq!(probes, ["localhost:7123"]);

        probes.clear();
        let matched = listening_address(
            Some(" LOCALHOST:7123 "),
            Some(" localhost:7123 "),
            |address| {
                probes.push(address.to_owned());
                address == "localhost:7123"
            },
        );
        assert_eq!(matched, Some("localhost:7123"));
        assert_eq!(probes, ["LOCALHOST:7123", "localhost:7123"]);

        probes.clear();
        let matched = listening_address(Some("7123"), Some("4567"), |address| {
            probes.push(address.to_owned());
            true
        });
        assert_eq!(matched, Some("7123"));
        assert_eq!(probes, ["7123"]);
    }

    #[test]
    fn native_control_reports_the_first_address_hint() {
        assert_eq!(
            reset_address_error(Some(" malformed "), Some("localhost:7123")),
            "antigravity reset could not parse a port from malformed"
        );
        assert_eq!(
            reset_address_error(Some("  "), Some(" localhost:7123 ")),
            "antigravity reset needs a listening language-server address; localhost:7123 is not accepting connections on 127.0.0.1"
        );
        assert_eq!(
            reset_address_error(None, Some("\t ")),
            "antigravity reset needs a listening language-server address (route ls_address or ANTIGRAVITY_LS_ADDRESS)"
        );
    }

    #[test]
    fn native_control_keeps_token_precedence_and_validates_it_before_the_port() {
        let address = listening_address(Some("7122"), Some("7123"), |address| address == "7123")
            .expect("environment address");
        let route_token = csrf_token(Some(" route-token "), || {
            panic!("the environment must not be read when the route supplies a token")
        });
        assert_eq!(
            checked_endpoint(address, route_token.as_deref(), "reset"),
            Ok((7123, "route-token"))
        );
        assert_eq!(
            csrf_token(Some(" \t "), || Some(" environment-token ".to_owned())).as_deref(),
            Some("environment-token")
        );
        assert_eq!(csrf_token(None, || Some(" ".to_owned())), None);

        for token in ["has\u{2003}space", "has\u{0085}control", "has\tspace"] {
            assert_eq!(
                checked_endpoint("malformed", Some(token), "reset").unwrap_err(),
                "antigravity reset csrf token is not a single header value"
            );
        }
        assert_eq!(
            checked_endpoint("malformed", Some("token"), "interrupt").unwrap_err(),
            "antigravity interrupt could not parse a port from malformed"
        );
        assert_eq!(
            checked_endpoint("7123", None, "interrupt").unwrap_err(),
            "antigravity interrupt needs a csrf token (route csrf_token or ANTIGRAVITY_CSRF_TOKEN)"
        );
    }
}
