//! Wire format for the Anthropic Messages API.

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
        format!("{base_url}/v1/messages"),
        json!({
            "model": model,
            "max_tokens": max_tokens,
            "messages": [{ "role": "user", "content": instruction }],
        }),
    );
    if let Some(key) = api_key {
        request.headers.push(("x-api-key", key.into()));
    }
    request
        .headers
        .push(("anthropic-version", "2023-06-01".into()));
    request
}

pub fn parse_reply(body: &str) -> Option<CompletionReply> {
    let reply: Value = serde_json::from_str(body).ok()?;
    let usage = reply.get("usage")?.as_object()?;
    let count = |key| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
    let tokens_in = count("input_tokens")
        .saturating_add(count("cache_creation_input_tokens"))
        .saturating_add(count("cache_read_input_tokens"));
    Some(CompletionReply {
        text: join_text_parts(reply.get("content")),
        tokens_in,
        tokens_out: count("output_tokens"),
        reported_cost_usd: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cached_input_tokens_saturate_and_a_reply_without_text_is_billed() {
        let reply = parse_reply(
            r#"{"content":[{"type":"tool_use"}],"usage":{"input_tokens":18446744073709551614,"cache_creation_input_tokens":5,"cache_read_input_tokens":7,"output_tokens":4}}"#,
        )
        .unwrap();
        assert_eq!(reply.text, "");
        assert_eq!((reply.tokens_in, reply.tokens_out), (u64::MAX, 4));
        assert!(parse_reply(r#"{"content":[{"text":"no usage"}],"usage":[]}"#).is_none());
    }
}
