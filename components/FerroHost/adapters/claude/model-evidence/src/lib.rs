//! Native Claude model and effort evidence from transcript JSONL and settings JSON.

use std::path::{Path, PathBuf};

use serde_json::Value;

/// Lexical path of Claude's default settings file under the supplied home directory.
pub fn settings_path(home: &Path) -> PathBuf {
    home.join(".claude").join("settings.json")
}

/// Canonical Claude model id for a `/model` display name (`Opus 5.5`), a `settings.json`
/// shorthand (`opus`) or a dated id (`claude-sonnet-5-5-20261001`), compared case-insensitively.
/// A bare family name means that family's current model. Any other id passes through unchanged.
fn normalize_model(raw: &str) -> String {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    for id in [
        "claude-opus-5-5",
        "claude-sonnet-5-5",
        "claude-haiku-5-5",
        "claude-haiku-4-5",
    ] {
        if lower == id
            || lower
                .strip_prefix(id)
                .is_some_and(|rest| rest.starts_with('-'))
        {
            return id.to_string();
        }
    }
    let mut words = lower.split_whitespace();
    let (Some(family), version) = (words.next(), words.next()) else {
        return trimmed.to_string();
    };
    let current = match family {
        "opus" | "sonnet" => "5-5",
        "haiku" => "4-5",
        _ => return trimmed.to_string(),
    };
    let version = match version {
        None => current.to_string(),
        Some(v) => match v.split_once('.') {
            Some((major, minor))
                if !major.is_empty()
                    && !minor.is_empty()
                    && major
                        .bytes()
                        .chain(minor.bytes())
                        .all(|b| b.is_ascii_digit()) =>
            {
                format!("{major}-{minor}")
            }
            _ => return trimmed.to_string(),
        },
    };
    format!("claude-{family}-{version}")
}

/// Longest accepted per-session Claude model id.
const MODEL_ID_MAX_CHARS: usize = 128;
/// Longest accepted per-session Claude reasoning effort.
const CLAUDE_EFFORT_MAX_CHARS: usize = 32;

/// A trimmed, non-empty, single-line string of at most `max_chars` characters with no
/// control characters. Anything else is `None`.
fn plain_bounded_str(value: Option<&Value>, max_chars: usize) -> Option<String> {
    value
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| {
            !s.is_empty() && s.chars().count() <= max_chars && !s.chars().any(char::is_control)
        })
        .map(str::to_owned)
}

/// The model and effort a `/model` command left in a transcript line:
/// ``<local-command-stdout>Set model to `Opus 5.5` ... with `high` effort</local-command-stdout>``.
/// Only a genuine user turn whose whole text is that local-command output counts, so a prompt
/// that merely quotes the sentence, or an API-request blob that embeds one, is not a model change.
fn claude_local_command_stdout(val: &Value) -> Option<String> {
    if val.get("type").and_then(Value::as_str) != Some("user") {
        return None;
    }
    let content = val.pointer("/message/content")?;
    let text = match content {
        Value::String(s) => s.clone(),
        Value::Array(blocks) => blocks
            .iter()
            .filter_map(|b| {
                (b.get("type").and_then(Value::as_str) == Some("text"))
                    .then(|| b.get("text").and_then(Value::as_str))
                    .flatten()
            })
            .collect::<Vec<_>>()
            .join(""),
        _ => return None,
    };
    text.trim()
        .strip_prefix("<local-command-stdout>")?
        .strip_suffix("</local-command-stdout>")
        .map(str::to_string)
}

/// The level an `/effort` command left in a transcript line:
/// `<local-command-stdout>Set effort level to medium (saved ...): ...</local-command-stdout>`.
fn claude_effort_command(val: &Value) -> Option<String> {
    let inner = claude_local_command_stdout(val)?;
    let rest = inner.trim().strip_prefix("Set effort level to ")?;
    let token = rest
        .split_whitespace()
        .next()?
        .trim_matches(|c: char| c == '`' || c.is_ascii_punctuation());
    plain_bounded_str(
        Some(&Value::String(token.to_string())),
        CLAUDE_EFFORT_MAX_CHARS,
    )
}

fn claude_model_command(val: &Value) -> Option<(String, Option<String>)> {
    let inner = claude_local_command_stdout(val)?;
    let rest = inner.trim().strip_prefix("Set model to `")?;
    let (name, after) = rest.split_once('`')?;
    let name = plain_bounded_str(Some(&Value::String(name.to_string())), MODEL_ID_MAX_CHARS)?;
    let effort = after
        .split_once("with `")
        .and_then(|(_, tail)| tail.split_once("` effort"))
        .and_then(|(level, _)| {
            plain_bounded_str(
                Some(&Value::String(level.to_string())),
                CLAUDE_EFFORT_MAX_CHARS,
            )
        });
    Some((normalize_model(&name), effort))
}

/// The newest model signal in Claude transcript JSONL: a `/model` command's `Set model to`
/// output or a row's `message.model` (or top-level `model`), whichever is last in the file.
/// A newer `/effort` command or the winning row's effort can override an earlier `/model`
/// command's effort. Claude's `<synthetic>` placeholder is skipped.
pub fn latest_transcript_signal(jsonl: &str) -> Option<(String, Option<String>)> {
    let mut winner: Option<String> = None;
    // The newest `/effort` command seen so far (the scan runs newest to oldest).
    let mut effort_cmd: Option<String> = None;
    // The winning row's own `effort` / `perTurnEffort` (a session launched with
    // `--effort` writes no `/effort` command), and the `/effort` command newer than that turn.
    let mut turn_effort: Option<String> = None;
    let mut newer_cmd: Option<String> = None;
    for line in jsonl.lines().rev() {
        let Ok(val) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        if effort_cmd.is_none() {
            effort_cmd = claude_effort_command(&val);
        }
        if let Some((model, effort)) = claude_model_command(&val) {
            // The turn's effort beats any command older than the turn; a newer command beats it.
            let in_use = newer_cmd.clone().or(turn_effort.clone());
            return match &winner {
                // A row after the command names the model in use now.
                Some(w) if *w != model => Some((w.clone(), in_use.or(effort_cmd))),
                Some(_) => Some((model, in_use.or(effort_cmd).or(effort))),
                None => Some((model, effort_cmd.or(effort))),
            };
        }
        if winner.is_none()
            && let Some(model) =
                plain_bounded_str(val.pointer("/message/model"), MODEL_ID_MAX_CHARS)
                    .or_else(|| plain_bounded_str(val.get("model"), MODEL_ID_MAX_CHARS))
                    .filter(|model| !model.starts_with('<'))
        {
            winner = Some(normalize_model(&model));
            turn_effort = plain_bounded_str(val.get("effort"), CLAUDE_EFFORT_MAX_CHARS)
                .or_else(|| plain_bounded_str(val.get("perTurnEffort"), CLAUDE_EFFORT_MAX_CHARS));
            newer_cmd = effort_cmd.clone();
        }
    }
    winner.map(|model| (model, newer_cmd.or(turn_effort).or(effort_cmd)))
}

/// Reads model and effort evidence from an already decoded Claude settings document.
pub struct ModelSettings<'a> {
    value: &'a Value,
    model: Option<String>,
    raw_model: Option<String>,
}

impl<'a> ModelSettings<'a> {
    /// Decode the settings model once for subsequent model-specific effort lookups.
    pub fn decode(value: &'a Value) -> Self {
        let raw_model = plain_bounded_str(value.get("model"), MODEL_ID_MAX_CHARS);
        let model = raw_model.as_deref().map(normalize_model);
        Self {
            value,
            model,
            raw_model,
        }
    }

    /// The normalized settings model, when the document specifies a valid model string.
    pub fn model(&self) -> Option<&str> {
        self.model.as_deref()
    }

    /// A valid global effort takes precedence over the selected model's effort. The model's
    /// canonical key takes precedence over its raw spelling, which applies only to the model
    /// currently named in settings.
    pub fn effort_for(&self, model: &str) -> Option<String> {
        let raw = self
            .raw_model
            .as_deref()
            .filter(|_| self.model() == Some(model));
        plain_bounded_str(self.value.get("effortLevel"), CLAUDE_EFFORT_MAX_CHARS).or_else(|| {
            [Some(model), raw].into_iter().flatten().find_map(|key| {
                plain_bounded_str(
                    self.value
                        .get("modelSettings")
                        .and_then(|models| models.get(key))
                        .and_then(|entry| entry.get("effortLevel")),
                    CLAUDE_EFFORT_MAX_CHARS,
                )
            })
        })
    }
}

/// The selected model and effort. A model supplied by settings is a global default.
#[derive(Debug, PartialEq, Eq)]
pub struct ResolvedModel {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub model_is_default: bool,
}

/// Resolve decoded Claude evidence. The caller supplies whether the settings file is newer.
pub fn resolve_model(
    transcript: Option<(String, Option<String>)>,
    settings: Option<&ModelSettings<'_>>,
    settings_newer: bool,
) -> ResolvedModel {
    let settings_model = settings.and_then(ModelSettings::model);
    let settings_effort = |model: &str| settings.and_then(|s| s.effort_for(model));
    let (model, effort, model_is_default) = match (transcript, settings_model) {
        (Some((signal, effort)), Some(model)) if settings_newer => {
            // A transcript command's effort can survive only for the same model.
            let effort = settings_effort(model).or(effort.filter(|_| signal == model));
            (Some(model.to_owned()), effort, true)
        }
        (Some((model, effort)), _) => {
            let effort = effort.or_else(|| settings_effort(&model));
            (Some(model), effort, false)
        }
        (None, Some(model)) => (Some(model.to_owned()), settings_effort(model), true),
        (None, None) => (None, None, false),
    };
    ResolvedModel {
        model,
        effort,
        model_is_default,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn settings_path_preserves_a_relative_home() {
        let separator = std::path::MAIN_SEPARATOR;
        let expected = format!("root/../relative{separator}.claude{separator}settings.json");
        assert_eq!(
            settings_path(Path::new("root/../relative")).as_os_str(),
            std::ffi::OsStr::new(&expected),
        );
    }

    #[test]
    fn different_row_types_can_report_models_and_synthetic_nested_names_mask_top_level() {
        let evidence = json!({"type":"system", "model":"Opus 5.5", "perTurnEffort":"medium"});
        let masked = json!({"message":{"model":"<synthetic>"}, "model":"Haiku 4.5"});
        let transcript = format!("{evidence}\n{masked}");
        assert_eq!(
            latest_transcript_signal(&transcript),
            Some(("claude-opus-5-5".into(), Some("medium".into()))),
        );

        let recoverable = json!({"message":{"model":"bad\u{7}model"}, "model":"Haiku 4.5"});
        assert_eq!(
            latest_transcript_signal(&recoverable.to_string()),
            Some(("claude-haiku-4-5".into(), None)),
        );
    }

    #[test]
    fn model_and_effort_limits_count_unicode_characters_after_trimming() {
        let model = "é".repeat(128);
        let effort = "é".repeat(32);
        let valid = json!({"model": format!(" {model} "), "effort": format!(" {effort} ")});
        let malformed = json!({"model": "é".repeat(129), "effort": "medium"});
        let transcript = format!("{valid}\n{malformed}");
        assert_eq!(
            latest_transcript_signal(&transcript),
            Some((model.clone(), Some(effort))),
        );

        let excessive = json!({"model": model, "effort": "é".repeat(33), "perTurnEffort": "high"});
        assert_eq!(
            latest_transcript_signal(&excessive.to_string()),
            Some((model, Some("high".into()))),
        );
    }

    #[test]
    fn settings_effort_prefers_global_then_canonical_then_matching_raw_key() {
        let mut settings = json!({
            "model": "Opus 5.5",
            "effortLevel": "high",
            "modelSettings": {
                "claude-opus-5-5": {"effortLevel": "medium"},
                "Opus 5.5": {"effortLevel": "low"},
                "Sonnet 5.5": {"effortLevel": "high"}
            }
        });
        let opus = "claude-opus-5-5";
        let decoded = ModelSettings::decode(&settings);
        assert_eq!(decoded.model(), Some(opus));
        assert_eq!(decoded.effort_for(opus).as_deref(), Some("high"));

        settings["effortLevel"] = json!("bad\u{1}effort");
        let decoded = ModelSettings::decode(&settings);
        assert_eq!(decoded.effort_for(opus).as_deref(), Some("medium"));
        assert_eq!(decoded.effort_for("claude-sonnet-5-5"), None);

        settings["modelSettings"]["claude-opus-5-5"]["effortLevel"] = json!("");
        let decoded = ModelSettings::decode(&settings);
        assert_eq!(decoded.effort_for(opus).as_deref(), Some("low"));
    }

    #[test]
    fn model_selection_resolves_effort_for_the_winning_model() {
        let opus = "claude-opus-5-5";
        let sonnet = "claude-sonnet-5-5";
        let newer_opus = json!({"model": "Opus 5.5"});
        let newer_opus_with_effort = json!({
            "model": "Opus 5.5",
            "modelSettings": {"Opus 5.5": {"effortLevel": "low"}}
        });
        let newer_sonnet = json!({"model": "sonnet"});
        let only_effort = json!({"model": "bad\u{7}model", "effortLevel": "low"});
        let transcript = |effort| {
            latest_transcript_signal(
                &json!({
                    "message": {"model": "claude-opus-5-5-20261001"},
                    "effort": effort,
                })
                .to_string(),
            )
        };
        let cases = [
            (
                "newer settings for the same normalized model carry the transcript's effort",
                transcript(Some("high")),
                &newer_opus,
                true,
                (Some(opus), Some("high"), true),
            ),
            (
                "newer settings effort supersedes the transcript's effort",
                transcript(Some("high")),
                &newer_opus_with_effort,
                true,
                (Some(opus), Some("low"), true),
            ),
            (
                "newer settings for a different model discard transcript effort",
                transcript(Some("high")),
                &newer_sonnet,
                true,
                (Some(sonnet), None, true),
            ),
            (
                "transcript effort wins when settings are not newer",
                transcript(Some("high")),
                &newer_opus_with_effort,
                false,
                (Some(opus), Some("high"), false),
            ),
            (
                "invalid settings model still permits global effort on a live model",
                transcript(None),
                &only_effort,
                true,
                (Some(opus), Some("low"), false),
            ),
            (
                "global effort alone does not name a model or effort without a transcript signal",
                None,
                &only_effort,
                true,
                (None, None, false),
            ),
            (
                "settings alone are a default regardless of recency",
                None,
                &newer_opus_with_effort,
                false,
                (Some(opus), Some("low"), true),
            ),
        ];
        for (name, transcript, settings, newer, expected) in cases {
            let settings = ModelSettings::decode(settings);
            let resolved = resolve_model(transcript, Some(&settings), newer);
            assert_eq!(
                (
                    resolved.model.as_deref(),
                    resolved.effort.as_deref(),
                    resolved.model_is_default,
                ),
                expected,
                "{name}",
            );
        }
    }
}
