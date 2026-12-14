//! Decode the quota window aliases shared by native account allowance documents.

use serde_json::Value;

/// Native window fields before the caller applies default durations or expiry.
pub struct AllowanceWindow<'a> {
    pub used_percent: f64,
    pub resets_at_ms: Option<u64>,
    value: &'a Value,
}

impl AllowanceWindow<'_> {
    /// Decode an explicit duration after the caller checks the reset time.
    pub fn window_minutes(&self) -> Option<u64> {
        self.value
            .get("windowDurationMins")
            .and_then(Value::as_u64)
            .or_else(|| self.value.get("window_minutes").and_then(Value::as_u64))
    }
}

/// Decode a window with a usable percentage. The caller supplies the ISO timestamp parser.
pub fn decode_allowance_window(
    value: &Value,
    parse_iso_ms: impl FnOnce(&str) -> Option<u64>,
) -> Option<AllowanceWindow<'_>> {
    let used_percent = [
        "usedPercent",
        "used_percent",
        "utilization",
        "used_percentage",
    ]
    .into_iter()
    .find_map(|key| {
        let number = value.get(key)?;
        number
            .as_f64()
            .or_else(|| number.as_i64().map(|n| n as f64))
            .or_else(|| number.as_u64().map(|n| n as f64))
    })?;
    let resets_at_ms = resets_ms(value, parse_iso_ms);
    Some(AllowanceWindow {
        used_percent,
        resets_at_ms,
        value,
    })
}

fn resets_ms(value: &Value, parse_iso_ms: impl FnOnce(&str) -> Option<u64>) -> Option<u64> {
    if let Some(ms) =
        json_u64(value.get("resetsAtMs")).or_else(|| json_u64(value.get("resets_at_ms")))
    {
        return Some(ms);
    }
    let raw = value.get("resets_at").or_else(|| value.get("resetsAt"))?;
    if let Some(text) = raw.as_str() {
        return parse_iso_ms(text.trim().trim_end_matches('.'));
    }
    let n = json_u64(Some(raw))?;
    if n == 0 {
        return None;
    }
    if n < 1_000_000_000_000 {
        Some(n.saturating_mul(1000))
    } else {
        Some(n)
    }
}

fn json_u64(value: Option<&Value>) -> Option<u64> {
    let value = value?;
    value
        .as_u64()
        .or_else(|| value.as_i64().filter(|n| *n >= 0).map(|n| n as u64))
        .or_else(|| {
            value
                .as_f64()
                .filter(|n| n.is_finite() && *n >= 0.0)
                .map(|n| n as u64)
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn percentages_and_durations_choose_the_first_usable_alias() {
        let value = json!({
            "usedPercent": "90",
            "used_percent": -5,
            "utilization": 42,
            "used_percentage": 100,
            "windowDurationMins": 4.25,
            "window_minutes": 20,
        });
        let window = decode_allowance_window(&value, |_| unreachable!()).unwrap();
        assert_eq!(window.used_percent, -5.0);
        assert_eq!(window.resets_at_ms, None);
        assert_eq!(window.window_minutes(), Some(20));
        assert!(
            decode_allowance_window(&json!({"resetsAt": "timestamp"}), |_| unreachable!())
                .is_none()
        );
    }

    #[test]
    fn reset_numbers_preserve_units_coercion_and_alias_precedence() {
        for (fields, expected) in [
            (json!({"resetsAtMs": 0, "resets_at_ms": 9}), Some(0)),
            (json!({"resetsAtMs": -1, "resets_at_ms": 9.75}), Some(9)),
            (
                json!({"resetsAtMs": "9", "resets_at": 999_999_999_999_u64}),
                Some(999_999_999_999_000),
            ),
            (
                json!({"resets_at": 1_000_000_000_000_u64}),
                Some(1_000_000_000_000),
            ),
            (json!({"resetsAt": 4.75}), Some(4_000)),
            (json!({"resetsAt": u64::MAX}), Some(u64::MAX)),
            (json!({"resetsAt": 1.9e25}), Some(u64::MAX)),
            (json!({"resets_at": null, "resetsAt": 4}), None),
            (json!({"resets_at": 0, "resetsAt": 4}), None),
        ] {
            let mut value = fields;
            value["used_percentage"] = json!(7);
            let window = decode_allowance_window(&value, |_| unreachable!()).unwrap();
            assert_eq!(window.resets_at_ms, expected, "{value}");
        }
    }

    #[test]
    fn reset_text_keeps_first_present_alias_and_normalizes_before_parsing() {
        let value = json!({
            "utilization": 3,
            "resets_at": "  2099-01-01T00:00:00Z...  ",
            "resetsAt": 32,
        });
        let window = decode_allowance_window(&value, |text| {
            assert_eq!(text, "2099-01-01T00:00:00Z");
            None
        })
        .unwrap();
        assert_eq!(window.resets_at_ms, None);
    }
}
