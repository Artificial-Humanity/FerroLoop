//! Read-only model-list evidence for the installed catalog and the standalone runtime matrix.
//! The caller supplies the JSON and owns transport, limits, and output policy.

use serde_json::Value;

/// Native model-list endpoint path.
pub const MODELS_PATH: &str = "/api/tags";
/// Ollama's port when `OLLAMA_HOST` names none and has no scheme.
pub const DEFAULT_PORT: u16 = 11434;
/// Runtime matrix loopback probe names and ports, in display order.
pub const DEFAULT_PROBES: [(&str, u16); 1] = [("ollama", DEFAULT_PORT)];

/// Rows in a native Ollama model-list response.
pub fn rows(response: &Value) -> Option<&[Value]> {
    response.get("models")?.as_array().map(Vec::as_slice)
}

fn id_fields(row: &Value) -> impl Iterator<Item = &Value> {
    ["name", "model"].into_iter().filter_map(|key| row.get(key))
}

/// The catalog validates the first present, non-null field as a model ID.
pub fn catalog_id(row: &Value) -> Option<&Value> {
    id_fields(row).find(|field| !field.is_null())
}

/// The runtime matrix reports the first string field, including a blank string.
pub fn probe_id(row: &Value) -> Option<&str> {
    id_fields(row).find_map(Value::as_str)
}
