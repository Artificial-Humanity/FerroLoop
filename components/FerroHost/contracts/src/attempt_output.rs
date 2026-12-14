//! The shared JSON and JSONL envelope decoder for native and embedded CLI dialects.

use crate::AttemptOutput;

/// Converts a dollar `f64` value into integer microdollars (`1 USD = 1_000_000`).
pub fn usd_f64_to_micros(usd: f64) -> Option<u64> {
    if !usd.is_finite() || usd < 0.0 {
        return None;
    }
    Some((usd * 1_000_000.0).round() as u64)
}

/// Extracts usage and cost fields from a JSON object using standard vendor shapes.
pub fn extract_usage_from_value(
    v: &serde_json::Value,
    tokens_in: &mut u64,
    tokens_out: &mut u64,
    vendor_cost_micros: &mut Option<u64>,
    accumulate_tokens: bool,
) {
    if let Some(usage) = v.get("usage").or_else(|| v.get("stats")) {
        let base_in = usage
            .get("input_tokens")
            .or_else(|| usage.get("prompt_tokens"))
            .or_else(|| usage.get("tokens_in"))
            .and_then(|n| n.as_u64());
        let cache_create = usage
            .get("cache_creation_input_tokens")
            .and_then(|n| n.as_u64())
            .unwrap_or(0);
        let cache_read = usage
            .get("cache_read_input_tokens")
            .and_then(|n| n.as_u64())
            .unwrap_or(0);
        let in_tok = base_in
            .map(|b| b.saturating_add(cache_create).saturating_add(cache_read))
            .or_else(|| {
                (cache_create > 0 || cache_read > 0)
                    .then(|| cache_create.saturating_add(cache_read))
            });
        let out_tok = usage
            .get("output_tokens")
            .or_else(|| usage.get("completion_tokens"))
            .or_else(|| usage.get("tokens_out"))
            .and_then(|n| n.as_u64());
        if let Some(i) = in_tok {
            if accumulate_tokens {
                *tokens_in = tokens_in.saturating_add(i);
            } else {
                *tokens_in = i;
            }
        }
        if let Some(o) = out_tok {
            if accumulate_tokens {
                *tokens_out = tokens_out.saturating_add(o);
            } else {
                *tokens_out = o;
            }
        }
        if let Some(c) = usage.get("cost_usd_micros").and_then(|n| n.as_u64()) {
            *vendor_cost_micros = Some(c);
        } else if let Some(c) = usage
            .get("cost_usd")
            .or_else(|| usage.get("total_cost_usd"))
            .and_then(|n| n.as_f64())
            .and_then(usd_f64_to_micros)
        {
            *vendor_cost_micros = Some(c);
        }
    }

    if let Some(c) = v.get("cost_usd_micros").and_then(|n| n.as_u64()) {
        *vendor_cost_micros = Some(c);
    } else if let Some(c) = v
        .get("total_cost_usd")
        .or_else(|| v.get("cost_usd"))
        .and_then(|n| n.as_f64())
        .and_then(usd_f64_to_micros)
    {
        *vendor_cost_micros = Some(c);
    }
}

/// Parses a single JSON object or JSONL stream for standard CLI envelopes,
/// falling back to raw stdout + stderr if no JSON object can be parsed.
pub fn parse_json_or_jsonl_envelope(
    stdout: &[u8],
    stderr: &[u8],
    accumulate_jsonl_tokens: bool,
) -> AttemptOutput {
    let stdout_str = String::from_utf8_lossy(stdout);
    let stderr_str = String::from_utf8_lossy(stderr);
    let trimmed = stdout_str.trim();

    if trimmed.is_empty() {
        return AttemptOutput {
            excerpt_text: stderr_str.into_owned(),
            tokens_in: 0,
            tokens_out: 0,
            vendor_cost_usd_micros: None,
        };
    }

    if let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed)
        && val.is_object()
    {
        let mut tokens_in = 0u64;
        let mut tokens_out = 0u64;
        let mut vendor_cost = None;
        extract_usage_from_value(
            &val,
            &mut tokens_in,
            &mut tokens_out,
            &mut vendor_cost,
            false,
        );
        let text =
            extract_text_from_object(&val).unwrap_or_else(|| stdout_str.clone().into_owned());
        let excerpt_text = append_stderr(text, &stderr_str);
        return AttemptOutput {
            excerpt_text,
            tokens_in,
            tokens_out,
            vendor_cost_usd_micros: vendor_cost,
        };
    }

    let mut any_json_obj = false;
    let mut tokens_in = 0u64;
    let mut tokens_out = 0u64;
    let mut vendor_cost = None;
    let mut text_parts: Vec<String> = Vec::new();

    for line in trimmed.lines() {
        let line_trim = line.trim();
        if line_trim.is_empty() {
            continue;
        }
        if let Ok(val) = serde_json::from_str::<serde_json::Value>(line_trim)
            && val.is_object()
        {
            any_json_obj = true;
            extract_usage_from_value(
                &val,
                &mut tokens_in,
                &mut tokens_out,
                &mut vendor_cost,
                accumulate_jsonl_tokens,
            );
            if let Some(t) = extract_text_from_object(&val)
                && !t.is_empty()
            {
                text_parts.push(t);
            }
        }
    }

    if any_json_obj {
        let base_text = if text_parts.is_empty() {
            stdout_str.into_owned()
        } else {
            text_parts.join("\n")
        };
        return AttemptOutput {
            excerpt_text: append_stderr(base_text, &stderr_str),
            tokens_in,
            tokens_out,
            vendor_cost_usd_micros: vendor_cost,
        };
    }

    let mut raw = stdout_str.into_owned();
    raw.push_str(&stderr_str);
    AttemptOutput {
        excerpt_text: raw,
        tokens_in: 0,
        tokens_out: 0,
        vendor_cost_usd_micros: None,
    }
}

pub fn extract_text_from_object(val: &serde_json::Value) -> Option<String> {
    for key in ["result", "response", "output", "text", "content", "message"] {
        if let Some(s) = val.get(key).and_then(|v| v.as_str()) {
            return Some(s.to_owned());
        }
    }
    if let Some(msg) = val.get("message") {
        if let Some(s) = msg.get("content").and_then(|v| v.as_str()) {
            return Some(s.to_owned());
        }
        if let Some(arr) = msg.get("content").and_then(|v| v.as_array()) {
            let parts: Vec<&str> = arr
                .iter()
                .filter_map(|item| item.get("text").and_then(|t| t.as_str()))
                .collect();
            if !parts.is_empty() {
                return Some(parts.join("\n"));
            }
        }
    }
    if let Some(choices) = val.get("choices").and_then(|v| v.as_array())
        && let Some(first) = choices.first()
        && let Some(msg) = first.get("message")
        && let Some(s) = msg.get("content").and_then(|v| v.as_str())
    {
        return Some(s.to_owned());
    }
    if let Some(item) = val.get("item")
        && let Some(s) = item.get("text").and_then(|v| v.as_str())
    {
        return Some(s.to_owned());
    }
    None
}

fn append_stderr(mut base: String, stderr: &str) -> String {
    if !stderr.is_empty() {
        if !base.is_empty() && !base.ends_with('\n') {
            base.push('\n');
        }
        base.push_str(stderr);
    }
    base
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn jsonl_can_accumulate_or_replace_usage_and_keeps_the_terminal_cost() {
        let stdout = br#"{"item":{"text":"first"},"usage":{"input_tokens":11,"cache_read_input_tokens":6,"output_tokens":4}}
{"text":"second","stats":{"prompt_tokens":3,"completion_tokens":2},"cost_usd_micros":29}
"#;
        let sum = parse_json_or_jsonl_envelope(stdout, b"notice", true);
        let final_only = parse_json_or_jsonl_envelope(stdout, b"notice", false);
        assert_eq!(sum.excerpt_text, "first\nsecond\nnotice");
        assert_eq!(sum.vendor_cost_usd_micros, Some(29));
        assert_eq!((sum.tokens_in, sum.tokens_out), (20, 6));
        assert_eq!(
            final_only,
            AttemptOutput {
                tokens_in: 3,
                tokens_out: 2,
                ..sum
            }
        );
    }

    #[test]
    fn terminal_fallback_preserves_raw_concatenation_and_no_accounting() {
        assert_eq!(
            parse_json_or_jsonl_envelope(b"raw", b" stderr", true),
            AttemptOutput {
                excerpt_text: "raw stderr".into(),
                ..AttemptOutput::default()
            }
        );
    }
}
