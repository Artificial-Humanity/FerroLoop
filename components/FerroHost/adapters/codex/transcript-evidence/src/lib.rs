//! Native Codex rollout envelope and response item evidence.

use serde_json::Value;

mod task;

pub use task::{
    AnswerPhase, ReportedAnswer, TaskMessage, TaskOutcome, TaskRecord, TaskTrigger,
    rollout_session_id, task_record,
};

const RESPONSE_ITEM: &str = "response_item";
const MESSAGE: &str = "message";

/// A native response item envelope, including one with an unusable payload.
pub struct ResponseItem<'a> {
    payload: Option<&'a Value>,
}

/// Raw response fields that can carry user or command identity evidence.
pub enum IdentityInput<'a> {
    UserMessage(&'a Value),
    /// The fields `input`, `arguments`, `args`, and `command`, in that order.
    ToolInput([Option<&'a Value>; 4]),
}

impl<'a> ResponseItem<'a> {
    pub fn from_row(row: &'a Value) -> Option<Self> {
        (row.get("type").and_then(Value::as_str) == Some(RESPONSE_ITEM)).then(|| Self {
            payload: row.get("payload"),
        })
    }

    pub fn kind(&self) -> Option<&'a str> {
        self.payload.and_then(response_item_kind)
    }

    pub fn identity_input(&self) -> Option<IdentityInput<'a>> {
        let payload = self.payload?;
        match self.kind()? {
            MESSAGE if payload.get("role").and_then(Value::as_str) == Some("user") => {
                payload.get("content").map(IdentityInput::UserMessage)
            }
            kind if is_tool_call_kind(kind) => Some(IdentityInput::ToolInput(
                ["input", "arguments", "args", "command"].map(|key| payload.get(key)),
            )),
            _ => None,
        }
    }

    /// Project native identity evidence using the caller's content and command text readers.
    pub fn identity_text(
        &self,
        read_content: impl FnOnce(&Value) -> Option<String>,
        mut push_command_text: impl FnMut(&mut Vec<String>, &Value),
    ) -> Option<String> {
        match self.identity_input()? {
            IdentityInput::UserMessage(content) => {
                let text = read_content(content)?;
                (rollout_message_role("user", &text) == Some("user")).then_some(text)
            }
            IdentityInput::ToolInput(fields) => {
                let mut parts = Vec::new();
                for field in fields.into_iter().flatten() {
                    push_command_text(&mut parts, field);
                }
                (!parts.is_empty()).then(|| parts.join("\n"))
            }
        }
    }
}

/// Whether a kind names native tool output, regardless of the payload contents.
pub fn is_tool_output_kind(kind: &str) -> bool {
    matches!(kind, "custom_tool_call_output" | "function_call_output")
}

fn is_tool_call_kind(kind: &str) -> bool {
    matches!(kind, "custom_tool_call" | "function_call")
}

fn response_item_kind(payload: &Value) -> Option<&str> {
    payload.get("type").and_then(Value::as_str)
}

/// Fields of a recognized Codex rollout record, before caller normalization.
#[derive(Debug, PartialEq)]
pub enum RolloutRecord<'a> {
    /// A recognized envelope with no supported transcript fields.
    Ignored,
    Message {
        role: &'a str,
        content: Option<&'a Value>,
    },
    Reasoning(Vec<&'a str>),
    ToolCall {
        name: &'a str,
        arguments: Option<&'a Value>,
    },
    ToolOutput(&'a Value),
}

/// Classify a native message after the caller has joined its text parts.
/// Other roles are available for the caller's normal transcript handling.
pub fn rollout_message_role(role: &str, joined_text: &str) -> Option<&'static str> {
    match role {
        "developer" => Some("system"),
        "user" => {
            let text = joined_text.trim_start();
            if text.starts_with("# AGENTS.md instructions for ")
                || text.starts_with("<environment_context>")
                || text.starts_with("<INSTRUCTIONS>")
                || text.starts_with("<permissions instructions>")
            {
                Some("system")
            } else if text.starts_with("<user_shell_command>") {
                Some("tool")
            } else {
                Some("user")
            }
        }
        _ => None,
    }
}

/// One complete native hook prompt and any literal hook tags inside its body.
#[derive(Debug, PartialEq, Eq)]
pub struct HookPrompt<'a> {
    pub body: &'a str,
    pub contains_literal_tag: bool,
}

/// Read one complete Codex hook prompt, retaining its trimmed body as a slice.
/// Reject malformed opening attributes, incomplete wrappers, and adjacent elements.
pub fn parse_hook_prompt(text: &str) -> Option<HookPrompt<'_>> {
    const OPEN: &str = "<hook_prompt";
    const CLOSE: &str = "</hook_prompt>";
    let rest = text.trim().strip_prefix(OPEN)?;
    let tag_end = hook_prompt_open_tag_end(rest)?;
    let inner = rest[tag_end + 1..].trim().strip_suffix(CLOSE)?.trim();
    let quoted = inner.contains(OPEN) || inner.contains(CLOSE);
    // Two elements side by side are not one hook turn.
    if quoted
        && inner
            .match_indices(CLOSE)
            .any(|(at, _)| inner[at + CLOSE.len()..].trim_start().starts_with(OPEN))
    {
        return None;
    }
    Some(HookPrompt {
        body: inner,
        contains_literal_tag: quoted,
    })
}

/// Where the opening tag of a hook element ends: the byte index of its `>` in `rest`, the text
/// after `<hook_prompt`. `None` unless what comes before the `>` is zero or more attributes,
/// each after at least one ASCII whitespace character: a name (`[A-Za-z_:][A-Za-z0-9_:.-]*`)
/// that stands alone or has `=` (ASCII whitespace around it allowed) and a double-quoted,
/// single-quoted or unquoted value. A quoted value may hold any character (so `>` in it does
/// not end the tag) and must be followed by ASCII whitespace or the `>`. An unquoted value is
/// not empty and has no whitespace, quote, `=`, `<`, `>` or backtick. `<hook_prompt/>`,
/// `<hook_prompt_x>` and non-ASCII whitespace as a separator are not tags of this element.
fn hook_prompt_open_tag_end(rest: &str) -> Option<usize> {
    fn skip_ws(b: &[u8], mut i: usize) -> usize {
        while b
            .get(i)
            .is_some_and(|c| matches!(c, b' ' | b'\t' | b'\n' | b'\r' | 0x0c))
        {
            i += 1;
        }
        i
    }
    let b = rest.as_bytes();
    let mut i = 0;
    loop {
        let after_ws = skip_ws(b, i);
        if b.get(after_ws) == Some(&b'>') {
            return Some(after_ws);
        }
        // An attribute needs a separator before it.
        if after_ws == i {
            return None;
        }
        i = after_ws;
        if !b
            .get(i)
            .is_some_and(|c| c.is_ascii_alphabetic() || matches!(c, b'_' | b':'))
        {
            return None;
        }
        while b
            .get(i)
            .is_some_and(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b':' | b'.' | b'-'))
        {
            i += 1;
        }
        let eq = skip_ws(b, i);
        if b.get(eq) != Some(&b'=') {
            // A boolean attribute; the next round wants a separator or the `>`.
            continue;
        }
        let value = skip_ws(b, eq + 1);
        match b.get(value) {
            Some(&q @ (b'"' | b'\'')) => {
                // Quote bytes are ASCII, so these indices are char boundaries.
                let close = rest[value + 1..].find(q as char)?;
                i = value + 1 + close + 1;
                if !b.get(i).is_some_and(|c| *c == b'>' || skip_ws(b, i) > i) {
                    return None;
                }
            }
            _ => {
                let len = rest[value..]
                    .find(|c: char| c == '>' || c.is_ascii_whitespace())
                    .unwrap_or(rest.len() - value);
                let unquoted = &rest[value..value + len];
                if unquoted.is_empty()
                    || unquoted.contains(|c: char| c.is_whitespace() || "\"'=<`".contains(c))
                {
                    return None;
                }
                i = value + len;
            }
        }
    }
}

/// Decode one rollout row. An unrecognized envelope returns `None`, so the
/// caller can try its generic JSONL parser. Recognized envelopes stay consumed
/// even if a payload is missing, malformed, or of an unsupported type.
pub fn rollout_record(row: &Value) -> Option<RolloutRecord<'_>> {
    match row.get("type").and_then(Value::as_str)? {
        "session_meta" | "turn_context" | "event_msg" => Some(RolloutRecord::Ignored),
        RESPONSE_ITEM => Some(
            row.get("payload")
                .map_or(RolloutRecord::Ignored, response_item),
        ),
        _ => None,
    }
}

fn response_item(payload: &Value) -> RolloutRecord<'_> {
    match response_item_kind(payload) {
        Some(MESSAGE) => RolloutRecord::Message {
            role: payload
                .get("role")
                .and_then(Value::as_str)
                .unwrap_or("assistant"),
            content: payload.get("content"),
        },
        Some("reasoning") => {
            let summary = payload
                .get("summary")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(|item| {
                    item.as_str()
                        .or_else(|| item.get("text").and_then(Value::as_str))
                })
                .filter(|text| !text.trim().is_empty())
                .collect();
            RolloutRecord::Reasoning(summary)
        }
        Some(kind) if is_tool_call_kind(kind) => {
            let name = payload
                .get("name")
                .or_else(|| payload.get("tool_name"))
                .or_else(|| payload.pointer("/function/name"))
                .and_then(Value::as_str);
            let Some(name) = name else {
                return RolloutRecord::Ignored;
            };
            let arguments = payload
                .get("arguments")
                .or_else(|| payload.get("input"))
                .or_else(|| payload.get("args"))
                .or_else(|| payload.pointer("/function/arguments"));
            RolloutRecord::ToolCall { name, arguments }
        }
        Some(kind) if is_tool_output_kind(kind) => payload
            .get("output")
            .map_or(RolloutRecord::Ignored, RolloutRecord::ToolOutput),
        _ => RolloutRecord::Ignored,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn hook_prompt_keeps_trimmed_unicode_body_and_literal_tags() {
        for (raw, body, contains_literal_tag) in [
            (
                " \n<hook_prompt a='é>猫' disabled> \nпривет 🌱\t</hook_prompt> \n",
                "привет 🌱",
                false,
            ),
            (
                "<hook_prompt a=α>log <hook_prompt>x</hook_prompt> tail</hook_prompt>",
                "log <hook_prompt>x</hook_prompt> tail",
                true,
            ),
            (
                "<hook_prompt>literal </hook_prompt> survives</hook_prompt>",
                "literal </hook_prompt> survives",
                true,
            ),
            ("<hook_prompt> \n</hook_prompt>", "", false),
        ] {
            assert_eq!(
                parse_hook_prompt(raw),
                Some(HookPrompt {
                    body,
                    contains_literal_tag
                })
            );
        }
    }

    #[test]
    fn hook_prompt_refuses_invalid_wrappers() {
        for raw in [
            "<hook_prompt a=\"x\"b>text</hook_prompt>",
            "<hook_prompt\u{a0}a=x>text</hook_prompt>",
            "<hook_prompt/>text</hook_prompt>",
            "<hook_prompt a=x>text",
            "<hook_prompt>one</hook_prompt>\n<hook_prompt>two</hook_prompt>",
            "<hook_prompt>one</hook_prompt> trailing",
        ] {
            assert_eq!(parse_hook_prompt(raw), None, "{raw:?}");
        }
    }

    #[test]
    fn rollout_message_roles_apply_only_to_exact_roles_and_leading_markers() {
        for (role, text, expected) in [
            ("developer", "<user_shell_command>", Some("system")),
            ("Developer", "<user_shell_command>", None),
            ("User", "<user_shell_command>", None),
            ("user ", "<user_shell_command>", None),
            ("assistant", "<INSTRUCTIONS>", None),
            ("user", "# AGENTS.md instructions for /repo", Some("system")),
            ("user", "# AGENTS.md instructions for", Some("user")),
            ("user", "\u{2003}<environment_context>", Some("system")),
            ("user", "\n<INSTRUCTIONS>text", Some("system")),
            ("user", "<permissions instructions>", Some("system")),
            ("user", "<instructions>quoted", Some("user")),
            ("user", "quoted <INSTRUCTIONS>", Some("user")),
            ("user", "\t<user_shell_command>out", Some("tool")),
            ("user", "", Some("user")),
        ] {
            assert_eq!(
                rollout_message_role(role, text),
                expected,
                "{role:?} {text:?}"
            );
        }
    }

    #[test]
    fn identity_input_exposes_each_native_command_field_in_order() {
        let row = json!({
            "type": "response_item",
            "payload": {
                "type": "custom_tool_call",
                "input": null,
                "arguments": {"cmd": "nested"},
                "command": [false, 7]
            }
        });
        let item = ResponseItem::from_row(&row).unwrap();
        let Some(IdentityInput::ToolInput(fields)) = item.identity_input() else {
            panic!("expected native command fields");
        };
        assert_eq!(
            fields,
            [
                Some(&Value::Null),
                Some(&json!({"cmd": "nested"})),
                None,
                Some(&json!([false, 7]))
            ]
        );
    }

    #[test]
    fn identity_text_projects_native_fields_before_filtering_and_joining() {
        let message = json!({
            "type": "response_item",
            "payload": {"type": "message", "role": "user", "content": ["raw content"]}
        });
        let item = ResponseItem::from_row(&message).unwrap();
        for (projected, expected) in [
            (Some("\u{2003}<user_shell_command>output"), None),
            (
                Some("quoted <user_shell_command>output"),
                Some("quoted <user_shell_command>output"),
            ),
            (Some(""), Some("")),
            (None, None),
        ] {
            let text = item.identity_text(
                |content| {
                    assert_eq!(content, &json!(["raw content"]));
                    projected.map(str::to_owned)
                },
                |_, _| panic!("user content must not use the command reader"),
            );
            assert_eq!(text.as_deref(), expected);
        }

        let command = json!({
            "type": "response_item",
            "payload": {
                "type": "function_call",
                "input": null,
                "args": {"command": "first"},
                "command": ["second"]
            }
        });
        let item = ResponseItem::from_row(&command).unwrap();
        let mut fields = Vec::new();
        let text = item.identity_text(
            |_| panic!("command fields must not use the content reader"),
            |parts, field| {
                fields.push(field.clone());
                if !field.is_null() {
                    parts.push(field.to_string());
                }
            },
        );
        assert_eq!(
            fields,
            [Value::Null, json!({"command": "first"}), json!(["second"])]
        );
        assert_eq!(
            text.as_deref(),
            Some("{\"command\":\"first\"}\n[\"second\"]")
        );
        assert_eq!(item.identity_text(|_| None, |_, _| {}), None);
    }
}
