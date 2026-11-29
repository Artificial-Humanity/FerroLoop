//! Lemonade: the server address from the launch settings and the downloaded chat models from
//! `GET /v1/models` (the OpenAI model list).
//!
//! `fl-wire`'s `LemonadeCliAdapter` launches `lemonade --no-discovery --host H --port P chat`,
//! with `H` from `FL_LEMONADE_HOST`, else `LEMONADE_HOST`, else `127.0.0.1`, and `P` from
//! `FL_LEMONADE_PORT`, else `LEMONADE_PORT`, else `13305`. The catalog reads the same settings
//! (through the catalog context), so it lists the models of the server that a launch reaches.
//! The Hub's runtime matrix also probes ports 8000 and 8097; a launch never uses them, so the
//! catalog does not either.

use std::collections::BTreeSet;
use std::net::Ipv6Addr;

use fl_core::vendor_adapter::CatalogContext;
use serde_json::Value;

use super::http::{BaseUrl, parse_host, parse_port};
use super::model_ids;
use crate::catalog_parse::{ParseError, ParseReport, parse_json};

/// The id prefix of Lemonade models in the `local` catalog, and the `fl-wire` launch vendor id.
pub(super) const ENGINE: &str = "lemonade";

/// The engine name in model labels and error messages.
pub(super) const LABEL: &str = "Lemonade";

/// The model list: `{"data":[{"id":"Qwen3-8B-GGUF","labels":["reasoning"],"downloaded":true}]}`.
pub(super) const MODELS_PATH: &str = "/v1/models";

/// The host settings, in the order the launch reads them.
pub const HOST_VARS: [&str; 2] = ["FL_LEMONADE_HOST", "LEMONADE_HOST"];

/// The port settings, in the order the launch reads them.
pub const PORT_VARS: [&str; 2] = ["FL_LEMONADE_PORT", "LEMONADE_PORT"];

/// The host when no host setting is set, as the launch.
pub const DEFAULT_HOST: &str = "127.0.0.1";

/// The port when no port setting is set, as the launch.
pub const DEFAULT_PORT: u16 = 13305;

/// Lemonade labels of models that do not chat (image, speech, 3D, embedding and reranking
/// models). A model with one of these labels and no `chat` label is left out: a coding session
/// cannot run on it.
const NON_CHAT_LABELS: [&str; 10] = [
    "image",
    "tts",
    "audio-generation",
    "voice-design",
    "transcription",
    "realtime-transcription",
    "3d",
    "embeddings",
    "reranking",
    "speech",
];

/// The server address a launch reaches. `Err` names the setting that is not a usable host or
/// port. A setting that is blank or not UTF-8 is skipped, as the launch skips it.
pub(super) fn endpoint(cx: &CatalogContext<'_>) -> Result<BaseUrl, &'static str> {
    let host = match setting(cx, &HOST_VARS) {
        None => DEFAULT_HOST.to_owned(),
        Some((var, text)) => parse_lemonade_host(&text).ok_or(var)?,
    };
    let port = match setting(cx, &PORT_VARS) {
        None => DEFAULT_PORT,
        Some((var, text)) => parse_port(&text).ok_or(var)?,
    };
    Ok(BaseUrl::http(host, port))
}

/// A host setting: what [`parse_host`] accepts, or a bare IPv6 address (`::1`), which the
/// launch passes to `lemonade --host` as it is and the URL needs in brackets.
fn parse_lemonade_host(text: &str) -> Option<String> {
    match text.parse::<Ipv6Addr>() {
        Ok(_) => parse_host(&format!("[{text}]")),
        Err(_) => parse_host(text),
    }
}

/// The first of `vars` that is set, valid UTF-8 and not blank, trimmed.
fn setting(cx: &CatalogContext<'_>, vars: &[&'static str]) -> Option<(&'static str, String)> {
    vars.iter().find_map(|&var| {
        let value = cx.var(var)?.into_string().ok()?;
        let value = value.trim();
        (!value.is_empty()).then(|| (var, value.to_owned()))
    })
}

/// The model ids in a `/v1/models` answer, sorted and without repeats. Models that Lemonade
/// marks `"downloaded": false`, and models with only non-chat labels ([`NON_CHAT_LABELS`]), are
/// left out and counted as hidden. Rows without a usable `id` are skipped and counted. An
/// answer that is not an object with a `data` list is an error.
pub(super) fn parse_models(
    bytes: &[u8],
    report: &mut ParseReport,
) -> Result<BTreeSet<String>, ParseError> {
    let value = parse_json(bytes)?;
    let rows = value
        .get("data")
        .and_then(Value::as_array)
        .ok_or(ParseError::WrongShape("no `data` list"))?;
    Ok(model_ids(rows, |row| row.get("id"), hidden, report))
}

fn hidden(row: &Value) -> bool {
    if row.get("downloaded").and_then(Value::as_bool) == Some(false) {
        return true;
    }
    let labels: Vec<&str> = row
        .get("labels")
        .and_then(Value::as_array)
        .map(|labels| labels.iter().filter_map(Value::as_str).collect())
        .unwrap_or_default();
    !labels.contains(&"chat") && labels.iter().any(|label| NON_CHAT_LABELS.contains(label))
}

/// Whether `LemonadeCliAdapter::normalize_model` (`fl-wire`) passes `id` to `lemonade chat`
/// unchanged: a plain model id, `^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$`. Any other id launches
/// Lemonade's default model instead, so the catalog does not offer it.
pub fn launchable(id: &str) -> bool {
    id.len() <= 64
        && id.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::time::{Duration, Instant};

    use super::*;

    fn endpoint_with(vars: &[(&str, &str)]) -> Result<String, &'static str> {
        let vars: Vec<(String, String)> = vars
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        let env = move |key: &str| -> Option<OsString> {
            vars.iter()
                .find(|(k, _)| k == key)
                .map(|(_, v)| OsString::from(v))
        };
        let cx = CatalogContext::new(None, &env, Instant::now() + Duration::from_secs(5));
        endpoint(&cx).map(|base| base.join(MODELS_PATH))
    }

    #[test]
    fn the_address_follows_the_launch_settings() {
        assert_eq!(
            endpoint_with(&[]).unwrap(),
            "http://127.0.0.1:13305/v1/models"
        );
        assert_eq!(
            endpoint_with(&[("LEMONADE_HOST", "gpu-box"), ("LEMONADE_PORT", "8000")]).unwrap(),
            "http://gpu-box:8000/v1/models"
        );
        // The FerroLoop settings win; a blank one is skipped.
        assert_eq!(
            endpoint_with(&[
                ("FL_LEMONADE_HOST", "0.0.0.0"),
                ("LEMONADE_HOST", "gpu-box"),
                ("FL_LEMONADE_PORT", " "),
                ("LEMONADE_PORT", "8097"),
            ])
            .unwrap(),
            "http://127.0.0.1:8097/v1/models"
        );
        // A bare IPv6 address, as `lemonade --host` takes it, is put in brackets.
        for (host, url) in [
            ("::1", "http://[::1]:13305/v1/models"),
            ("[::1]", "http://[::1]:13305/v1/models"),
            ("::", "http://[::1]:13305/v1/models"),
            ("fe80::1", "http://[fe80::1]:13305/v1/models"),
        ] {
            assert_eq!(
                endpoint_with(&[("LEMONADE_HOST", host)]).as_deref(),
                Ok(url),
                "{host}"
            );
        }
        for bad in ["http://gpu-box", "::1:13305", "[[::1]]", "::g"] {
            assert_eq!(
                endpoint_with(&[("FL_LEMONADE_HOST", bad)]),
                Err("FL_LEMONADE_HOST"),
                "{bad}"
            );
        }
        assert_eq!(
            endpoint_with(&[("LEMONADE_PORT", "eighty")]),
            Err("LEMONADE_PORT")
        );
    }

    #[test]
    fn only_downloaded_chat_models_are_listed() {
        let mut report = ParseReport::default();
        let ids = parse_models(
            br#"{"object":"list","data":[
                {"id":"Qwen3-8B-GGUF","labels":["reasoning","hot"],"downloaded":true},
                {"id":"Anima-Turbo","labels":["image"]},
                {"id":"Whisper-Large-v3-Turbo","labels":["transcription","hot"]},
                {"id":"flux-chat-GGUF","labels":["chat","vision","image"]},
                {"id":"nomic-embed","labels":["embeddings"]},
                {"id":"Gemma-4-26B-A4B-it-GGUF","downloaded":false},
                {"id":"Llama-3.2-1B-Instruct-Hybrid"}
            ]}"#,
            &mut report,
        )
        .unwrap();
        assert_eq!(
            ids.into_iter().collect::<Vec<_>>(),
            [
                "Llama-3.2-1B-Instruct-Hybrid",
                "Qwen3-8B-GGUF",
                "flux-chat-GGUF"
            ]
        );
        assert_eq!(report.hidden_rows, 4);
        assert!(report.skipped_rows.is_empty());
        assert!(matches!(
            parse_models(br#"{"models":[]}"#, &mut ParseReport::default()),
            Err(ParseError::WrongShape(_))
        ));
    }

    #[test]
    fn launchable_ids_match_the_wire_launch_rule() {
        for ok in ["Gemma-4-26B-A4B-it-GGUF", "qwen3.5_9b", "7b"] {
            assert!(launchable(ok), "{ok}");
        }
        for bad in [
            "user.model:Q4",
            "org/model",
            "-x",
            "opus[1m]",
            &"m".repeat(65),
        ] {
            assert!(!launchable(bad), "{bad}");
        }
    }
}
