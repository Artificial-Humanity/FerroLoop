//! Wire format for the OpenAI-compatible Chat Completions API.

use ferrohost_contracts::http_completion::{CompletionReply, CompletionRequest, join_text_parts};
use serde_json::{Value, json};

pub fn build_request(
    vendor_id: &str,
    base_url: &str,
    model: &str,
    instruction: &str,
    max_tokens: u64,
    api_key: Option<&str>,
) -> CompletionRequest {
    // The stock OpenAI vendor requires the newer limit field. Compatible servers use the old one.
    let limit_field = if vendor_id == "openai-api" {
        "max_completion_tokens"
    } else {
        "max_tokens"
    };
    let mut body = json!({
        "model": model,
        "messages": [{ "role": "user", "content": instruction }],
    });
    body[limit_field] = json!(max_tokens);
    let mut request = CompletionRequest::json(format!("{base_url}/chat/completions"), body);
    if let Some(key) = api_key {
        request
            .headers
            .push(("authorization", format!("Bearer {key}")));
    }
    request
}

pub fn parse_reply(body: &str) -> Option<CompletionReply> {
    let reply: Value = serde_json::from_str(body).ok()?;
    let usage = reply.get("usage")?.as_object()?;
    let count = |key| usage.get(key).and_then(Value::as_u64).unwrap_or(0);
    let content = reply.pointer("/choices/0/message/content");
    let text = match content {
        Some(Value::String(text)) => text.clone(),
        _ => join_text_parts(content),
    };
    Some(CompletionReply {
        text,
        // The prompt count already includes cached tokens.
        tokens_in: count("prompt_tokens"),
        tokens_out: count("completion_tokens"),
        // OpenRouter reports what it charged in USD.
        reported_cost_usd: usage.get("cost").and_then(Value::as_f64),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stock_completion_limit_field_matches_only_the_exact_vendor() {
        for (vendor, field) in [
            ("openai-api", "max_completion_tokens"),
            ("OpenAI-api", "max_tokens"),
            ("openai-compatible", "max_tokens"),
        ] {
            let request =
                build_request(vendor, "https://example.invalid", "model", "text", 42, None);
            assert_eq!(request.body[field], 42);
            assert_eq!(request.body.as_object().unwrap().len(), 3);
        }
    }
}
