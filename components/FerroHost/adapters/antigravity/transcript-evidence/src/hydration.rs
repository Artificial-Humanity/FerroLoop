use std::io::{self, BufRead};

use serde_json::Value;

use crate::step_index;

/// Find the literal truncation marker in raw compact transcript text.
pub fn has_truncation_marker(raw: &str) -> bool {
    raw.contains("\"truncated_fields\"")
}

/// Hydrate truncated `content` and `thinking` fields on Antigravity `transcript.jsonl` turns
/// from the sibling `transcript_full.jsonl` when present, while keeping tool outputs (`GENERIC`,
/// `TOOL_RESULT`, `CHECKPOINT`) and `tool_calls` compact.
///
/// Open the caller-supplied reader only after finding an eligible compact row.
pub fn hydrate_truncated_turns<R: BufRead>(
    compact_raw: &str,
    open_full: impl FnOnce() -> io::Result<R>,
) -> io::Result<Option<String>> {
    struct PendingHydration {
        compact_idx: usize,
        step_index: Option<u64>,
        created_at: Option<String>,
        line_type: Option<String>,
        needs_content: bool,
        needs_thinking: bool,
        val: Value,
        hydrated: bool,
    }

    let compact_lines: Vec<&str> = compact_raw.lines().collect();
    let mut pending = Vec::new();
    for (compact_idx, line) in compact_lines.iter().enumerate() {
        if !has_truncation_marker(line) {
            continue;
        }
        let Ok(val) = serde_json::from_str::<Value>(line.trim()) else {
            continue;
        };
        let line_type = val.get("type").and_then(Value::as_str).map(str::to_string);
        if matches!(
            line_type.as_deref(),
            Some("GENERIC" | "TOOL_RESULT" | "tool_result" | "tool" | "CHECKPOINT")
        ) {
            continue;
        }
        let Some(trunc_arr) = val.get("truncated_fields").and_then(Value::as_array) else {
            continue;
        };
        let needs_content = trunc_arr.iter().any(|v| v.as_str() == Some("content"));
        let needs_thinking = trunc_arr.iter().any(|v| v.as_str() == Some("thinking"));
        if !needs_content && !needs_thinking {
            continue;
        }
        let step_index = step_index(&val);
        let created_at = val
            .get("created_at")
            .and_then(Value::as_str)
            .map(str::to_string);
        pending.push(PendingHydration {
            compact_idx,
            step_index,
            created_at,
            line_type,
            needs_content,
            needs_thinking,
            val,
            hydrated: false,
        });
    }

    if pending.is_empty() {
        return Ok(None);
    }

    let mut reader = open_full()?;
    let mut buf = Vec::new();
    let mut full_idx = 0usize;
    loop {
        if reader.read_until(b'\n', &mut buf)? == 0 {
            break;
        }
        let full_line = String::from_utf8_lossy(&buf);
        let trimmed = full_line.trim();
        if !trimmed.is_empty() {
            let candidate = pending.iter().any(|p| {
                !p.hydrated
                    && (p.compact_idx == full_idx
                        || p.created_at
                            .as_deref()
                            .is_some_and(|ca| trimmed.contains(ca))
                        || (p.created_at.is_none() && p.step_index.is_some()))
            });
            if candidate && let Ok(full_val) = serde_json::from_str::<Value>(trimmed) {
                let full_step = step_index(&full_val);
                let full_ca = full_val.get("created_at").and_then(Value::as_str);
                let full_type = full_val.get("type").and_then(Value::as_str);
                if let Some(p) = pending.iter_mut().find(|p| {
                    !p.hydrated
                        && p.step_index == full_step
                        && p.created_at.as_deref() == full_ca
                        && p.line_type.as_deref() == full_type
                }) {
                    if let Some(obj) = p.val.as_object_mut() {
                        if p.needs_content
                            && let Some(full_content) = full_val.get("content")
                        {
                            obj.insert("content".to_string(), full_content.clone());
                        }
                        if p.needs_thinking
                            && let Some(full_thinking) = full_val.get("thinking")
                        {
                            obj.insert("thinking".to_string(), full_thinking.clone());
                        }
                        if let Some(trunc) = obj
                            .get_mut("truncated_fields")
                            .and_then(Value::as_array_mut)
                        {
                            trunc.retain(|v| !matches!(v.as_str(), Some("content" | "thinking")));
                        }
                    }
                    p.hydrated = true;
                    if pending.iter().all(|p| p.hydrated) {
                        break;
                    }
                }
            }
        }
        buf.clear();
        full_idx += 1;
    }

    if !pending.iter().any(|p| p.hydrated) {
        return Ok(None);
    }

    let mut out_lines: Vec<String> = compact_lines.iter().map(|&s| s.to_string()).collect();
    for p in pending {
        if p.hydrated
            && let Ok(serialized) = serde_json::to_string(&p.val)
        {
            out_lines[p.compact_idx] = serialized;
        }
    }
    Ok(Some(out_lines.join("\n")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{BufReader, Cursor, Read};

    #[test]
    fn the_full_transcript_opens_only_for_a_pending_row() {
        let compact = concat!(
            "{\"truncated_fields\":\n",
            "{\"type\":\"GENERIC\",\"truncated_fields\":[\"content\"]}\n",
            "{\"type\":\"TOOL_RESULT\",\"truncated_fields\":[\"content\"]}\n",
            "{\"type\":\"tool_result\",\"truncated_fields\":[\"content\"]}\n",
            "{\"type\":\"tool\",\"truncated_fields\":[\"thinking\"]}\n",
            "{\"type\":\"CHECKPOINT\",\"truncated_fields\":[\"thinking\"]}\n",
            "{\"truncated_fields\":[\"tool_calls\"]}\n",
            "{\"truncated_fields\":\"content\"}\n",
            "{\"\\u0074runcated_fields\":[\"thinking\"]}\n",
        );
        assert!(has_truncation_marker(compact));
        assert!(!has_truncation_marker(
            r#"{"\u0074runcated_fields":["thinking"]}"#
        ));
        assert!(
            hydrate_truncated_turns(compact, || -> io::Result<Cursor<&[u8]>> {
                panic!("there is no pending row");
            })
            .unwrap()
            .is_none()
        );
    }

    #[test]
    fn hydration_checks_raw_candidates_and_patches_the_first_matching_pending_row() {
        let compact = concat!(
            "malformed compact\r\n\r\n",
            r#"{"step_index":4,"created_at":"time-X","type":"PLANNER_RESPONSE","content":"first","thinking":"keep","truncated_fields":["content","tool_calls"]}"#,
            "\r\n",
            r#"{"step_index":4,"created_at":"time-X","type":"PLANNER_RESPONSE","content":"second","thinking":"keep","truncated_fields":["thinking",7]}"#,
            "\r\n",
        );
        let full = b"malformed full\n\n\
            {\"step_index\":4,\"created_at\":\"time-X\",\"type\":\"USER_INPUT\"}\n\
            {\"step_index\":5,\"created_at\":\"time-X\",\"type\":\"PLANNER_RESPONSE\"}\n\
            {\"step_index\":4,\"created_at\":\"different\",\"type\":\"PLANNER_RESPONSE\",\"content\":\"time-X\"}\n\
            {\"step_index\":4,\"created_at\":\"time-\\u0058\",\"type\":\"PLANNER_RESPONSE\",\"content\":\"filtered\"}\n\
            {\"step_index\":4,\"created_at\":\"time-X\",\"type\":\"PLANNER_RESPONSE\",\"content\":\n\
            {\"step_index\":4,\"created_at\":\"time-X\",\"type\":\"PLANNER_RESPONSE\",\"content\":\"full \xff\",\"thinking\":\"ignored\"}\n\
            {\"step_index\":4,\"created_at\":\"time-X\",\"type\":\"PLANNER_RESPONSE\",\"content\":\"ignored\"}";
        let output = hydrate_truncated_turns(compact, || Ok(Cursor::new(full)))
            .unwrap()
            .unwrap();
        let mut lines = output.split('\n');
        assert_eq!(lines.next(), Some("malformed compact"));
        assert_eq!(lines.next(), Some(""));
        for expected in [
            serde_json::json!({
                "step_index": 4, "created_at": "time-X", "type": "PLANNER_RESPONSE",
                "content": "full �", "thinking": "keep", "truncated_fields": ["tool_calls"],
            }),
            serde_json::json!({
                "step_index": 4, "created_at": "time-X", "type": "PLANNER_RESPONSE",
                "content": "second", "thinking": "keep", "truncated_fields": [7],
            }),
        ] {
            assert_eq!(lines.next(), Some(expected.to_string().as_str()));
        }
        assert_eq!(lines.next(), None);
    }

    #[test]
    fn hydration_propagates_io_errors_and_stops_reading_when_done() {
        struct FailingReader;

        impl Read for FailingReader {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("read failed"))
            }
        }

        let compact = r#"{"step_index":2,"truncated_fields":["content"]}"#;
        let open_error = hydrate_truncated_turns(compact, || -> io::Result<Cursor<&[u8]>> {
            Err(io::Error::new(
                io::ErrorKind::PermissionDenied,
                "open failed",
            ))
        })
        .unwrap_err();
        assert_eq!(open_error.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(open_error.to_string(), "open failed");

        let read_error = hydrate_truncated_turns(compact, || {
            Ok(BufReader::new(
                b"\n{\"step_index\":3}\n".as_slice().chain(FailingReader),
            ))
        })
        .unwrap_err();
        assert_eq!(read_error.to_string(), "read failed");

        let output = hydrate_truncated_turns(compact, || {
            Ok(BufReader::new(
                b"\n{\"step_index\":2, \"content\":\"full\"}\n"
                    .as_slice()
                    .chain(FailingReader),
            ))
        })
        .unwrap()
        .unwrap();
        let output: Value = serde_json::from_str(&output).unwrap();
        assert_eq!(output["content"], "full");
        assert_eq!(output["truncated_fields"], serde_json::json!([]));
    }
}
