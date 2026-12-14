//! Native Muse account quota command and response fields.

use serde_json::Value;

/// Arguments for a Muse account allowance snapshot.
pub const USAGE_ARGS: &[&str] = &["usage", "--json"];

/// Plan and raw windows from the native `allowance` envelope.
#[derive(Debug)]
pub struct Allowance<'a> {
    pub tier: Option<&'a str>,
    pub primary: Option<&'a Value>,
    pub weekly: Option<&'a Value>,
}

/// Extract the allowance without interpreting window values.
pub fn allowance(value: &Value) -> Option<Allowance<'_>> {
    let allowance = value.get("allowance")?.as_object()?;
    Some(Allowance {
        tier: allowance
            .get("tier")
            .and_then(Value::as_str)
            .filter(|text| !text.is_empty()),
        primary: allowance.get("window"),
        weekly: allowance.get("weekly"),
    })
}
