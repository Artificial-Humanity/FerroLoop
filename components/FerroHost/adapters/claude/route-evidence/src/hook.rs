//! The Claude hook payload and response dialect.

use serde_json::{Value, json};

/// Report whether this invocation is a re-entry into an active Stop hook.
pub fn stop_hook_active(payload: &Value) -> bool {
    payload
        .get("stop_hook_active")
        .and_then(Value::as_bool)
        .unwrap_or(false)
}

/// Read the native event field, preserving presence even for non-string values.
pub fn event_field(payload: &Value) -> Option<&Value> {
    payload.get("hook_event_name")
}

/// Read the native session field, preserving presence even for non-string values.
pub fn session_field(payload: &Value) -> Option<&Value> {
    payload.get("session_id")
}

/// Read the raw transcript path from the hook payload.
pub fn transcript_path(payload: &Value) -> Option<&str> {
    payload.get("transcript_path").and_then(Value::as_str)
}

/// Read the raw working directory from the hook payload.
pub fn working_directory(payload: &Value) -> Option<&str> {
    payload.get("cwd").and_then(Value::as_str)
}

/// A recognized hook event, or an event for which the dialect emits no response.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum HookEvent {
    Stop,
    UserPromptSubmit,
    PostToolUse,
    SessionStart,
    Unknown,
}

impl HookEvent {
    /// Recognize a selected event name. An absent name uses the legacy Stop response.
    pub fn from_name(name: Option<&str>) -> Self {
        match name {
            None | Some("Stop") => Self::Stop,
            Some("UserPromptSubmit") => Self::UserPromptSubmit,
            Some("PostToolUse") => Self::PostToolUse,
            Some("SessionStart") => Self::SessionStart,
            Some(_) => Self::Unknown,
        }
    }

    /// Wrap caller-formatted context in the selected event's native reply.
    pub fn render_response(self, context: &str) -> Value {
        let event_name = match self {
            Self::Stop => return json!({"decision": "block", "reason": context}),
            Self::UserPromptSubmit => "UserPromptSubmit",
            Self::PostToolUse => "PostToolUse",
            Self::SessionStart => "SessionStart",
            Self::Unknown => return json!({}),
        };
        json!({
            "hookSpecificOutput": {
                "hookEventName": event_name,
                "additionalContext": context,
            }
        })
    }
}
