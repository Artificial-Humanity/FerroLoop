//! Native Grok model and context evidence.

mod context;

pub use context::{
    ContextObservation, ContextSidecarPaths, context_observation, context_sidecar_paths,
    read_context_observation, session_summary_path, validate_context_window,
    validate_default_context_window,
};

use std::path::{Path, PathBuf};

use serde_json::Value;

const DATA_DIR_NAME: &str = ".grok";

/// Return the default Grok data directory with a lexical join.
pub fn default_data_dir(home: &Path) -> PathBuf {
    home.join(DATA_DIR_NAME)
}

/// Find the nearest path with the exact Grok data directory name without accessing disk.
pub fn nearest_data_dir(path: &Path) -> Option<&Path> {
    path.ancestors()
        .find(|ancestor| ancestor.file_name().and_then(|name| name.to_str()) == Some(DATA_DIR_NAME))
}

pub fn config_path(home: &Path) -> PathBuf {
    default_data_dir(home).join("config.toml")
}

pub fn model_cache_path(home: &Path) -> PathBuf {
    default_data_dir(home).join("models_cache.json")
}

/// The model reported by a session summary, with surrounding whitespace removed.
pub fn reported_model(summary: &Value) -> Option<String> {
    trimmed_nonblank(summary.get("current_model_id")?.as_str()?)
}

#[derive(Default)]
pub struct ModelDefaults {
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
}

/// Each valid field in `[models]` takes precedence over its top-level counterpart.
pub fn model_defaults(config: &toml::Table) -> ModelDefaults {
    let models = config.get("models").and_then(toml::Value::as_table);
    let setting = |key| {
        let read = |table: &toml::Table| trimmed_nonblank(table.get(key)?.as_str()?);
        models.and_then(read).or_else(|| read(config))
    };
    ModelDefaults {
        model: setting("default"),
        reasoning_effort: setting("default_reasoning_effort"),
    }
}

/// The selected model and effort. A model supplied by config is a global default.
#[derive(Debug, PartialEq, Eq)]
pub struct ResolvedModel {
    pub model: Option<String>,
    pub effort: Option<String>,
    pub model_is_default: bool,
}

/// Resolve the summary model against configured defaults. Effort comes from config independently.
pub fn resolve_model(session_model: Option<String>, config: Option<&toml::Table>) -> ResolvedModel {
    let defaults = config.map(model_defaults).unwrap_or_default();
    let model_is_default = session_model.is_none() && defaults.model.is_some();
    ResolvedModel {
        model: session_model.or(defaults.model),
        effort: defaults.reasoning_effort,
        model_is_default,
    }
}

fn trimmed_nonblank(value: &str) -> Option<String> {
    let value = value.trim();
    (!value.is_empty()).then(|| value.to_owned())
}

/// Model cache keys in map order. Only literal boolean true in `info.hidden` hides a row.
pub fn visible_model_ids(cache: &Value) -> Vec<String> {
    let Some(models) = cache.get("models").and_then(Value::as_object) else {
        return Vec::new();
    };
    models
        .iter()
        .filter(|(_, row)| row.pointer("/info/hidden").and_then(Value::as_bool) != Some(true))
        .map(|(id, _)| id.clone())
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_follow_the_native_names_lexically() {
        let home = Path::new("root").join("..").join("home %2F 雪");
        let grok = home.join(".grok");
        assert_eq!(default_data_dir(&home).as_os_str(), grok.as_os_str());
        assert_eq!(
            config_path(&home).as_os_str(),
            grok.join("config.toml").as_os_str()
        );
        assert_eq!(
            model_cache_path(&home).as_os_str(),
            grok.join("models_cache.json").as_os_str()
        );

        let session = Path::new("other").join("..").join("session %2F 雪");
        assert_eq!(
            session_summary_path(&session.join("chat_history.jsonl"))
                .unwrap()
                .as_os_str(),
            session.join("summary.json").as_os_str()
        );
        assert_eq!(
            session_summary_path(Path::new("chat_history.jsonl")),
            Some(PathBuf::from("summary.json"))
        );
        assert_eq!(
            session_summary_path(&session.join("Chat_History.jsonl")),
            None
        );
        assert_eq!(session_summary_path(&session.join("other.jsonl")), None);
    }

    #[test]
    fn nearest_data_dir_matches_an_exact_name_and_keeps_the_lexical_path() {
        let grok = Path::new("root/../.grok/elsewhere/.grok");
        let chat = grok.join(".Grok/.grok-other/chat_history.jsonl");
        assert_eq!(
            nearest_data_dir(&chat).unwrap().as_os_str(),
            grok.as_os_str()
        );
        assert_eq!(nearest_data_dir(grok), Some(grok));
        assert_eq!(nearest_data_dir(Path::new(".Grok/.grok-other")), None);
    }
}
