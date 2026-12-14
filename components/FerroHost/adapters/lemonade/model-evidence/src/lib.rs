//! Read-only model-list evidence for the installed catalog and the standalone runtime matrix.
//! The caller supplies the JSON and owns transport, limits, and output policy.

use serde_json::Value;

/// Native model-list endpoint path.
pub const MODELS_PATH: &str = "/v1/models";
/// Runtime matrix loopback probe names and ports, in display order.
pub const DEFAULT_PROBES: [(&str, u16); 3] = [
    ("lemonade-8000", 8000),
    ("lemonade-8097", 8097),
    ("lemonade-13305", 13305),
];

/// Rows in a native OpenAI-shaped model-list response.
pub fn rows(response: &Value) -> Option<&[Value]> {
    response.get("data")?.as_array().map(Vec::as_slice)
}

/// The ID field in a native model-list row.
pub fn id_field(row: &Value) -> Option<&Value> {
    row.get("id")
}

/// The runtime matrix reports any string ID without applying the installed-catalog filters.
pub fn probe_id(row: &Value) -> Option<&str> {
    id_field(row).and_then(Value::as_str)
}
