use fl_hub::QueuedOperatorPrompt;
use serde_json::json;

#[test]
fn queue_legacy_row_serializes_with_compatible_defaults() {
    let mut legacy = json!({
        "id":"qp-1-1", "session_id":"native", "prompt":"draft",
        "effective_body":"draft", "by":"ada", "created_at":"2026-01-01T00:00:00Z"
    });
    let row: QueuedOperatorPrompt = serde_json::from_value(legacy.clone()).unwrap();
    legacy["attachments"] = json!([]);
    legacy["delivery_state"] = json!("pending");
    legacy["claude_terminal"] = json!(false);
    legacy["retries_exhausted"] = json!(false);
    assert_eq!(serde_json::to_value(row).unwrap(), legacy);
}
