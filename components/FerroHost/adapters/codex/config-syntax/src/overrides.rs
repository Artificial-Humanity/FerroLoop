//! Codex's per-session configuration override syntax.

const SHORT_CONFIG_FLAG: &str = "-c";
const LONG_CONFIG_FLAG: &str = "--config";

/// A config document that cannot be expressed as per-session overrides.
#[derive(Debug)]
pub enum ConfigOverrideError {
    /// The document is invalid TOML.
    InvalidToml(String),
    /// A key or value has no supported override spelling.
    Unrepresentable(String),
}

/// The config document as (dotted key, TOML value) overrides, in key order.
/// The whole document must be representable before any overrides are returned.
pub fn parse_config_overrides(content: &str) -> Result<Vec<(String, String)>, ConfigOverrideError> {
    let table: toml::Table = toml::from_str(content)
        .map_err(|error| ConfigOverrideError::InvalidToml(error.to_string()))?;
    let mut overrides = Vec::new();
    flatten(&table, &mut Vec::new(), &mut overrides)
        .map_err(ConfigOverrideError::Unrepresentable)?;
    Ok(overrides)
}

/// The trimmed keys of overrides supplied as two arguments with `-c` or `--config`.
pub fn config_override_keys(args: &[String]) -> impl Iterator<Item = &str> {
    args.windows(2)
        .filter(|pair| pair[0] == SHORT_CONFIG_FLAG || pair[0] == LONG_CONFIG_FLAG)
        .filter_map(|pair| pair[1].split_once('=').map(|(key, _)| key.trim()))
}

/// Render an override as two native launch arguments. The value already uses TOML spelling.
pub fn config_override_args(key: &str, toml_value: &str) -> [String; 2] {
    [SHORT_CONFIG_FLAG.to_owned(), format!("{key}={toml_value}")]
}

fn flatten<'a>(
    table: &'a toml::Table,
    path: &mut Vec<&'a str>,
    out: &mut Vec<(String, String)>,
) -> Result<(), String> {
    for (key, value) in table {
        // Codex splits an override key on `.`, so each segment must be a plain bare key.
        if key.is_empty()
            || !key
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(format!(
                "the key `{key}` cannot be one segment of a dotted `-c` key"
            ));
        }
        path.push(key);
        match value {
            toml::Value::Table(inner) => flatten(inner, path, out)?,
            leaf => out.push((path.join("."), toml_value(leaf)?)),
        }
        path.pop();
    }
    Ok(())
}

/// A leaf value in TOML spelling: a boolean, an integer, a basic string or an array of those.
fn toml_value(value: &toml::Value) -> Result<String, String> {
    Ok(match value {
        toml::Value::Boolean(b) => b.to_string(),
        toml::Value::Integer(i) => i.to_string(),
        toml::Value::String(s) => toml_string(s),
        toml::Value::Array(items) => {
            let items: Result<Vec<String>, String> = items
                .iter()
                .map(|item| match item {
                    toml::Value::Array(_) | toml::Value::Table(_) => {
                        Err("a nested array or table has no `-c` spelling here".to_owned())
                    }
                    item => toml_value(item),
                })
                .collect();
            format!("[{}]", items?.join(", "))
        }
        other => {
            return Err(format!(
                "a {} value has no `-c` spelling here",
                other.type_str()
            ));
        }
    })
}

/// A TOML basic string: `"` and `\` escaped, control characters as `\uXXXX`.
fn toml_string(s: &str) -> String {
    let mut o = String::with_capacity(s.len() + 2);
    o.push('"');
    for c in s.chars() {
        match c {
            '"' => o.push_str("\\\""),
            '\\' => o.push_str("\\\\"),
            c if c.is_control() => o.push_str(&format!("\\u{:04X}", c as u32)),
            c => o.push(c),
        }
    }
    o.push('"');
    o
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn toml_strings_are_escaped() {
        let s = "a\"b\\c\nd\u{7f}";
        let spelled = toml_string(s);
        assert_eq!(spelled, r#""a\"b\\c\u000Ad\u007F""#);
        let back: toml::Table = toml::from_str(&format!("v = {spelled}")).unwrap();
        assert_eq!(back["v"].as_str(), Some(s));
    }
}
