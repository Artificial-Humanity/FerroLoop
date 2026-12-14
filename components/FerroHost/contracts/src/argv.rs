//! Shared primitives for constructing CLI argument vectors.

/// Test whether this is a plain model ID matching `^[A-Za-z0-9][A-Za-z0-9._-]{0,63}$`.
pub fn is_plain_model_id(id: &str) -> bool {
    id.len() <= 64
        && id.bytes().next().is_some_and(|b| b.is_ascii_alphanumeric())
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
}

/// Make the prompt one argument. Prefix prompts beginning with a dash so they cannot be
/// interpreted as options.
pub fn positional_prompt_argument(prompt: &str) -> String {
    if prompt.starts_with('-') {
        format!("Prompt: {prompt}")
    } else {
        prompt.to_owned()
    }
}
