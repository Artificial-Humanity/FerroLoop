use crate::launch_args::split_window_tag;

/// Native Claude model evidence for the context window of a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ClaudeContextEvidence {
    /// A positive token count from a trailing context-window tag.
    TaggedTokens(u64),
    /// The first recognized version belongs to the Claude 3 or 4 family.
    LegacyModel,
    /// The model is unversioned, unrecognized, or Claude 5 or later.
    Unspecified,
}

/// Prefer explicit window tags over version evidence. Within each kind, the hosted record
/// takes precedence over the transcript. A modern version can mask a legacy transcript.
pub fn claude_context_evidence(
    record_model: Option<&str>,
    transcript_model: Option<&str>,
) -> ClaudeContextEvidence {
    let candidates = [record_model, transcript_model];
    if let Some(tokens) = candidates.into_iter().flatten().find_map(window_tag_tokens) {
        return ClaudeContextEvidence::TaggedTokens(tokens);
    }

    match candidates.into_iter().flatten().find_map(classify_major) {
        Some(ClaudeMajor::Pre5) => ClaudeContextEvidence::LegacyModel,
        Some(ClaudeMajor::V5Plus) | None => ClaudeContextEvidence::Unspecified,
    }
}

fn window_tag_tokens(raw_model: &str) -> Option<u64> {
    let (_, tag) = split_window_tag(raw_model.trim())?;
    let inner = tag.strip_prefix('[')?.strip_suffix(']')?;
    let (digits, multiplier) = if let Some(digits) = inner.strip_suffix('k') {
        (digits, 1_000)
    } else {
        (inner.strip_suffix('m')?, 1_000_000)
    };
    let count = digits.parse::<u64>().ok().filter(|&n| n > 0)?;
    count.checked_mul(multiplier)
}

enum ClaudeMajor {
    Pre5,
    V5Plus,
}

fn classify_major(raw_model: &str) -> Option<ClaudeMajor> {
    // A malformed tag still ends the model name for version classification.
    let base = raw_model
        .split_once('[')
        .map_or(raw_model, |(base, _)| base);
    let lower = base.trim().to_ascii_lowercase();
    let rest = lower.strip_prefix("claude-")?;
    let version = rest
        .split('-')
        .find(|segment| segment.bytes().next().is_some_and(|b| b.is_ascii_digit()))?;
    let digits_len = version.bytes().take_while(u8::is_ascii_digit).count();
    let major = version[..digits_len]
        .parse::<u32>()
        .ok()
        .filter(|&n| n < 100)?;
    match major {
        3 | 4 => Some(ClaudeMajor::Pre5),
        5.. => Some(ClaudeMajor::V5Plus),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ClaudeContextEvidence::{LegacyModel, TaggedTokens, Unspecified};

    #[test]
    fn reads_positive_tags_with_the_terminal_model_syntax() {
        for (model, expected) in [
            ("opus[200k]", TaggedTokens(200_000)),
            (" [128k] ", TaggedTokens(128_000)),
            ("custom model[0001m]", TaggedTokens(1_000_000)),
            ("sonnet[9999m]", TaggedTokens(9_999_000_000)),
            ("sonnet[1m][200k]", TaggedTokens(200_000)),
            ("sonnet[0k]", Unspecified),
            ("[0m]", Unspecified),
            ("sonnet[200K]", Unspecified),
            ("sonnet[1M]", Unspecified),
            ("sonnet[12345k]", Unspecified),
            ("sonnet[١k]", Unspecified),
            ("sonnet[200k]suffix", Unspecified),
            ("200k", Unspecified),
        ] {
            assert_eq!(
                claude_context_evidence(Some(model), None),
                expected,
                "{model}"
            );
        }
    }

    #[test]
    fn prefers_tags_globally_then_the_first_recognized_major() {
        let legacy = " Claude-Sonnet-4@20250514 ";
        let modern = "claude-opus-5-5";
        for (record, transcript, expected) in [
            ("sonnet[128k]", "opus[1m]", TaggedTokens(128_000)),
            ("sonnet[0k]", "opus[1m]", TaggedTokens(1_000_000)),
            (legacy, "opus[1m]", TaggedTokens(1_000_000)),
            (modern, legacy, Unspecified),
            (legacy, modern, LegacyModel),
            ("claude-opus-99-1", legacy, Unspecified),
            ("claude-opus-100-5", legacy, LegacyModel),
            ("claude-opus-4294967296-5", legacy, LegacyModel),
            ("claude-opus-20250514", legacy, LegacyModel),
            ("claude-opus-2-5", legacy, LegacyModel),
            ("claude-opus-5[1M]", legacy, Unspecified),
            ("claude-opus-4[0m]", modern, LegacyModel),
            ("claude-3.5-sonnet[unknown]", modern, LegacyModel),
            ("claude-opus[bad-5", legacy, LegacyModel),
            ("sonnet", legacy, LegacyModel),
            ("default", legacy, LegacyModel),
            ("  ", legacy, LegacyModel),
        ] {
            assert_eq!(
                claude_context_evidence(Some(record), Some(transcript)),
                expected,
                "{record:?}, {transcript:?}"
            );
        }
    }
}
