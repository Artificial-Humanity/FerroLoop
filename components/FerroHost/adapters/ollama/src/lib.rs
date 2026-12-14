//! Ollama terminal launch and the installed models from `GET /api/tags`.
//!
//! The `ollama` CLI connects to the server that `OLLAMA_HOST` names. The catalog reads the same
//! setting through its context and lists the models of the server that a launch reaches.

use std::collections::BTreeSet;

use ferrohost_adapter_support::catalog::{ParseError, ParseReport};
use ferrohost_adapter_support::local_catalog::{
    BaseUrl, model_ids, parse_host, parse_json, parse_port,
};
use ferrohost_contracts::CatalogContext;
pub use ferrohost_ollama_model_evidence::{DEFAULT_PORT, MODELS_PATH};
use ferrohost_ollama_model_evidence::{catalog_id, rows};
pub use ferrohost_ollama_terminal::{
    ENGINE, OLLAMA_DEFAULT_CLI_MODEL, OllamaTerminalAdapter, launchable,
};

/// The engine name in model labels and error messages.
pub const LABEL: &str = "Ollama";

/// The setting that the `ollama` CLI reads for its server address.
pub const HOST_VAR: &str = "OLLAMA_HOST";

/// The server address a launch reaches: `OLLAMA_HOST` if set, else `http://127.0.0.1:11434`.
/// Returns the setting name when its value is not valid UTF-8 or is not a usable address.
pub fn endpoint(cx: &CatalogContext<'_>) -> Result<BaseUrl, &'static str> {
    match cx.var(HOST_VAR) {
        None => Ok(default_endpoint()),
        Some(raw) => raw.to_str().and_then(parse_ollama_host).ok_or(HOST_VAR),
    }
}

fn default_endpoint() -> BaseUrl {
    BaseUrl::http("127.0.0.1".to_owned(), DEFAULT_PORT)
}

/// `OLLAMA_HOST` as the `ollama` CLI reads it (`envconfig.Host`): surrounding spaces and quotes
/// are dropped; with no scheme the default is `http` on port 11434, with `http://` port 80 and
/// with `https://` port 443; an empty host or `0.0.0.0` is the loopback address; a path is a
/// prefix (for a reverse proxy). Stricter than the CLI: another scheme, a bare IPv6 address,
/// userinfo, a query, a fragment or a bad port is refused (`None`), not guessed.
fn parse_ollama_host(text: &str) -> Option<BaseUrl> {
    let text = text.trim().trim_matches(['"', '\'']).trim();
    if text.is_empty() {
        return Some(default_endpoint());
    }
    if text
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || matches!(c, '@' | '?' | '#' | '\\'))
    {
        return None;
    }
    let (https, default_port, rest) = match text.split_once("://") {
        None => (false, DEFAULT_PORT, text),
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("http") => (false, 80, rest),
        Some((scheme, rest)) if scheme.eq_ignore_ascii_case("https") => (true, 443, rest),
        Some(_) => return None,
    };
    let (hostport, path) = match rest.find('/') {
        Some(at) => (&rest[..at], rest[at..].trim_end_matches('/')),
        None => (rest, ""),
    };
    if !path
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'.' | b'_' | b'~'))
    {
        return None;
    }
    let (host, port) = split_host_port(hostport)?;
    let host = if host.is_empty() {
        "127.0.0.1".to_owned()
    } else {
        parse_host(host)?
    };
    let port = match port {
        Some(port) => parse_port(port)?,
        None => default_port,
    };
    Some(BaseUrl {
        https,
        host,
        port,
        path: path.to_owned(),
    })
}

/// `host[:port]` or `[v6][:port]`. A bare IPv6 address (more than one `:`) is refused.
fn split_host_port(text: &str) -> Option<(&str, Option<&str>)> {
    if text.starts_with('[') {
        let end = text.find(']')? + 1;
        let (host, rest) = text.split_at(end);
        return match rest {
            "" => Some((host, None)),
            _ => Some((host, Some(rest.strip_prefix(':')?))),
        };
    }
    match text.split_once(':') {
        Some((_, port)) if port.contains(':') => None,
        Some((host, port)) => Some((host, Some(port))),
        None => Some((text, None)),
    }
}

/// The model names in an `/api/tags` answer, sorted and without repeats. A row's name is its
/// `name`, or its `model` when `name` is missing or null. Rows without a usable name are skipped and
/// counted in `report`. An answer that is not an object with a `models` list is an error.
pub fn parse_models(
    bytes: &[u8],
    report: &mut ParseReport,
) -> Result<BTreeSet<String>, ParseError> {
    let value = parse_json(bytes)?;
    let rows = rows(&value).ok_or(ParseError::WrongShape("no `models` list"))?;
    Ok(model_ids(rows, catalog_id, |_| false, report))
}

#[cfg(test)]
mod tests {
    use super::*;
    use ferrohost_adapter_support::catalog::{SkipReason, SkippedRow};

    fn url(text: &str) -> Option<String> {
        parse_ollama_host(text).map(|base| base.join(MODELS_PATH))
    }

    #[test]
    fn ollama_host_is_read_as_the_cli_reads_it() {
        for (text, expected) in [
            ("", "http://127.0.0.1:11434/api/tags"),
            ("  \"\"  ", "http://127.0.0.1:11434/api/tags"),
            ("0.0.0.0", "http://127.0.0.1:11434/api/tags"),
            ("0.0.0.0:11500", "http://127.0.0.1:11500/api/tags"),
            (":11500", "http://127.0.0.1:11500/api/tags"),
            ("'localhost:8080'", "http://localhost:8080/api/tags"),
            ("http://gpu-box", "http://gpu-box:80/api/tags"),
            ("HTTPS://gpu-box", "https://gpu-box:443/api/tags"),
            ("https://gpu-box:8443/", "https://gpu-box:8443/api/tags"),
            ("http://[::]:11434", "http://[::1]:11434/api/tags"),
            ("[::1]", "http://[::1]:11434/api/tags"),
            (
                "http://proxy.lan/ollama/",
                "http://proxy.lan:80/ollama/api/tags",
            ),
        ] {
            assert_eq!(url(text).as_deref(), Some(expected), "{text:?}");
        }
        for bad in [
            "tcp://127.0.0.1",
            "file:///etc/passwd",
            "::1",
            "http://user:pw@host",
            "host:0",
            "host:99999",
            "host:port",
            "host?x=1",
            "host#x",
            "ho st",
            "http://host/a b",
            "http://host/%2e%2e",
            "[::1",
            "[::1]x",
        ] {
            assert_eq!(url(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn models_are_names_sorted_without_repeats() {
        let mut report = ParseReport::default();
        let names = parse_models(
            br#"{"models":[
                {"name":"qwen3:8b","model":"qwen3:8b"},
                {"model":"llama3.2:latest"},
                {"name":null,"model":"gemma3:4b"},
                {"name":" qwen3:8b "},
                "not an object",
                {"name":"bad\u001b[2J"},
                {"size":1},
                {"name":false,"model":"ignored"}
            ]}"#,
            &mut report,
        )
        .unwrap();
        assert_eq!(
            names.into_iter().collect::<Vec<_>>(),
            ["gemma3:4b", "llama3.2:latest", "qwen3:8b"]
        );
        let reasons: Vec<_> = report
            .skipped_rows
            .iter()
            .map(|SkippedRow { index, reason, .. }| (*index, reason.clone()))
            .collect();
        assert_eq!(
            reasons,
            [
                (3, SkipReason::DuplicateId("qwen3:8b".into())),
                (4, SkipReason::NotAnObject),
                (5, SkipReason::ControlCharacter),
                (6, SkipReason::MissingId),
                (7, SkipReason::MissingId),
            ]
        );
        for wrong in [&br#"{"data":[]}"#[..], b"[]", br#"{"models":{}}"#] {
            assert!(matches!(
                parse_models(wrong, &mut ParseReport::default()),
                Err(ParseError::WrongShape(_))
            ));
        }
    }

    #[test]
    fn launchable_names_match_the_terminal_launch_rule() {
        for ok in [
            "llama3.2",
            "llama3.2:latest",
            "hf.co/org/model:Q4_K_M",
            "0x",
        ] {
            assert!(launchable(ok), "{ok}");
        }
        for bad in ["-rm", ".hidden", "a b", "a+b", "a@b", &"m".repeat(65)] {
            assert!(!launchable(bad), "{bad}");
        }
    }
}
