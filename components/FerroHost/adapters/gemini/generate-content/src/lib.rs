//! Wire format for the Gemini GenerateContent API.

use ferrohost_contracts::http_completion::{CompletionReply, CompletionRequest, join_text_parts};
use serde_json::{Value, json};

pub fn build_request(
    base_url: &str,
    model: &str,
    instruction: &str,
    max_tokens: u64,
    api_key: Option<&str>,
) -> CompletionRequest {
    let mut request = CompletionRequest::json(
        format!("{base_url}/v1beta/models/{model}:generateContent"),
        json!({
            "contents": [{ "role": "user", "parts": [{ "text": instruction }] }],
            "generationConfig": { "maxOutputTokens": max_tokens },
        }),
    );
    if let Some(key) = api_key {
        // Keep the key out of the URL, which can appear in transport errors.
        request.headers.push(("x-goog-api-key", key.into()));
    }
    request
}

pub fn parse_reply(body: &str) -> Option<CompletionReply> {
    let reply: Value = serde_json::from_str(body).ok()?;
    let usage = reply.get("usageMetadata")?.as_object()?;
    let count = |key| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
    // The prompt count includes cached tokens. Thought tokens are billed as output.
    Some(CompletionReply {
        text: join_text_parts(reply.pointer("/candidates/0/content/parts")),
        tokens_in: count("promptTokenCount"),
        tokens_out: count("candidatesTokenCount").saturating_add(count("thoughtsTokenCount")),
        reported_cost_usd: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn first_candidate_has_text_and_thoughts_count_toward_output() {
        let reply = parse_reply(
            r#"{
                "candidates":[{"content":{"parts":[{"text":"one"},{"text":1},{"text":" two"}]}},
                              {"content":{"parts":[{"text":"ignored"}]}}],
                "usageMetadata":{"promptTokenCount":9,"cachedContentTokenCount":2,
                                 "candidatesTokenCount":18446744073709551613,"thoughtsTokenCount":6}
            }"#,
        )
        .unwrap();
        assert_eq!(reply.text, "one two");
        assert_eq!((reply.tokens_in, reply.tokens_out), (9, u64::MAX));
    }
}
