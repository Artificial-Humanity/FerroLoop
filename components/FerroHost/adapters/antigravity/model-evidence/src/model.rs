pub const MEDIUM_ONLY_MODEL: &str = "gpt-oss-120b";
pub const DEFAULT_EFFORT: &str = "medium";
pub const EFFORTS: [(&str, &str); 3] =
    [("low", "Low"), (DEFAULT_EFFORT, "Medium"), ("high", "High")];

pub fn is_effort(value: &str) -> bool {
    EFFORTS.iter().any(|&(effort, _)| effort == value)
}

/// Split a trailing `-low`, `-medium` or `-high` from a nonempty model base.
pub fn split_agy_thinking_suffix(model_id: &str) -> (String, Option<String>) {
    match model_id.rsplit_once('-') {
        Some((base, effort)) if !base.is_empty() && is_effort(effort) => {
            (base.to_owned(), Some(effort.to_owned()))
        }
        _ => (model_id.to_owned(), None),
    }
}

/// Format the native `agy --model` value. An explicit supported effort replaces the suffix.
pub fn agy_cli_model_id(model: &str, thinking_level: Option<&str>) -> String {
    let model = model.trim().to_ascii_lowercase();
    if model.is_empty() {
        return String::new();
    }
    let (base, existing) = split_agy_thinking_suffix(&model);
    let base = match base.as_str() {
        "argon" | "argon-4" | "argon-4.0" | "gemini-4.0-argon" => "gemini-4-argon",
        other => other,
    };
    if base == MEDIUM_ONLY_MODEL {
        return format!("{base}-{DEFAULT_EFFORT}");
    }
    let explicit = thinking_level
        .map(|effort| effort.trim().to_ascii_lowercase())
        .filter(|effort| is_effort(effort));
    let effort = explicit
        .as_deref()
        .or(existing.as_deref())
        .unwrap_or(DEFAULT_EFFORT);
    format!("{base}-{effort}")
}
