//! Request and response data for native HTTP completion dialects.

use serde_json::Value;

/// The ordered headers for one request. Authentication stays in the headers.
pub type CompletionHeaders = Vec<(&'static str, String)>;

/// A request to send through the caller's HTTP transport. Headers can contain credentials.
pub struct CompletionRequest {
    pub url: String,
    pub headers: CompletionHeaders,
    pub body: Value,
}

impl CompletionRequest {
    /// Start a request with the JSON content type. Dialects append their native headers.
    pub fn json(url: String, body: Value) -> Self {
        Self {
            url,
            headers: vec![("content-type", "application/json".into())],
            body,
        }
    }
}

/// The model text and reported usage. A billed reply can have empty text.
#[derive(Default)]
pub struct CompletionReply {
    pub text: String,
    pub tokens_in: u64,
    pub tokens_out: u64,
    /// The vendor's raw charge in USD, when reported. The caller handles conversion and billing.
    pub reported_cost_usd: Option<f64>,
}

/// Concatenate the string-valued text fields in a provider's array of content parts.
pub fn join_text_parts(parts: Option<&Value>) -> String {
    parts
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|part| part.get("text").and_then(Value::as_str))
        .collect()
}
