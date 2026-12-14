//! Native interactive Lemonade launch, setting selection, and model ID validation.

use std::ffi::OsString;

pub use ferrohost_contracts::argv::is_plain_model_id as launchable;
use ferrohost_contracts::{Adapter, Launch, LaunchSpec, Screen, TerminalLaunch};

/// The id prefix of Lemonade models in the `local` catalog, and the `fl-wire` launch vendor id.
pub const ENGINE: &str = "lemonade";

/// The host settings, in the order the launch reads them.
pub const HOST_VARS: [&str; 2] = ["FL_LEMONADE_HOST", "LEMONADE_HOST"];

/// The port settings, in the order the launch reads them.
pub const PORT_VARS: [&str; 2] = ["FL_LEMONADE_PORT", "LEMONADE_PORT"];

/// The host when no host setting is set, as the launch.
pub const DEFAULT_HOST: &str = "127.0.0.1";

/// The port when no port setting is set, as the launch.
pub const DEFAULT_PORT: u16 = 13305;

/// Default model used when launching `lemonade chat` without a usable model ID.
pub const LEMONADE_DEFAULT_CLI_MODEL: &str = "Gemma-4-26B-A4B-it-GGUF";

/// Native launch behavior for the interactive `lemonade` CLI.
#[derive(Debug, Clone, Copy)]
pub struct LemonadeTerminalAdapter {
    read_setting: fn(&str) -> Option<OsString>,
}

impl LemonadeTerminalAdapter {
    /// Use the caller's setting reader to obtain the host and port for each launch.
    pub const fn new(read_setting: fn(&str) -> Option<OsString>) -> Self {
        Self { read_setting }
    }
}

impl Adapter for LemonadeTerminalAdapter {
    fn vendor_id(&self) -> &'static str {
        ENGINE
    }
}

impl Launch for LemonadeTerminalAdapter {
    fn default_binary(&self) -> &str {
        "lemonade"
    }
}

impl Screen for LemonadeTerminalAdapter {}

impl TerminalLaunch for LemonadeTerminalAdapter {
    fn binary_env_var(&self) -> Option<&str> {
        Some("FL_WIRE_LEMONADE_BIN")
    }

    fn normalize_model(&self, requested: Option<&str>) -> Option<String> {
        Some(model_for_chat(requested).to_owned())
    }

    fn supports_remote_control(&self) -> bool {
        false
    }

    fn remote_control_args(&self) -> Vec<String> {
        Vec::new()
    }

    fn build_launch_spec(
        &self,
        binary: String,
        model: Option<&str>,
        _thinking_level: Option<&str>,
        prompt: &str,
        permission_args: Vec<String>,
        _remote_control: bool,
    ) -> LaunchSpec {
        let host = first_nonblank_setting(&HOST_VARS, self.read_setting)
            .map(|(_, value)| value)
            .unwrap_or_else(|| DEFAULT_HOST.to_owned());
        let port = first_nonblank_setting(&PORT_VARS, self.read_setting)
            .map(|(_, value)| value)
            .unwrap_or_else(|| DEFAULT_PORT.to_string());
        let mut argv = vec![
            binary,
            "--no-discovery".to_owned(),
            "--host".to_owned(),
            host,
            "--port".to_owned(),
            port,
            "chat".to_owned(),
        ];
        argv.extend(permission_args);
        if !prompt.trim().is_empty() {
            argv.extend(["--system".to_owned(), prompt.to_owned()]);
        }
        argv.push(model_for_chat(model).to_owned());
        LaunchSpec {
            argv,
            env: Vec::new(),
        }
    }
}

fn model_for_chat(requested: Option<&str>) -> &str {
    requested
        .map(str::trim)
        .filter(|id| launchable(id))
        .unwrap_or(LEMONADE_DEFAULT_CLI_MODEL)
}

/// The first of `vars` that is set, valid UTF-8 and not blank, before trimming.
pub fn first_nonblank_setting(
    vars: &[&'static str],
    read_setting: impl Fn(&str) -> Option<OsString>,
) -> Option<(&'static str, String)> {
    vars.iter().find_map(|&var| {
        let value = read_setting(var)?.into_string().ok()?;
        (!value.trim().is_empty()).then_some((var, value))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn terminal_capability_exposes_binary_and_unsupported_options() {
        let adapter: &dyn TerminalLaunch = &crate::LemonadeTerminalAdapter::new(|_| None);
        assert_eq!(adapter.vendor_id(), "lemonade");
        assert_eq!(adapter.default_binary(), "lemonade");
        assert_eq!(adapter.binary_env_var(), Some("FL_WIRE_LEMONADE_BIN"));
        assert!(!adapter.supports_remote_control());
        assert!(adapter.remote_control_args().is_empty());
        assert!(adapter.startup_prompt_rules().is_empty());
        assert_eq!(
            adapter.check_thinking_level(None, "high"),
            Err("vendor `lemonade` does not support thinking_level; omit it".to_owned())
        );
    }

    #[test]
    fn terminal_launch_preserves_configured_values_and_argument_order() {
        let adapter = LemonadeTerminalAdapter::new(|name| {
            Some(OsString::from(match name {
                "FL_LEMONADE_HOST" => " \t::1 ",
                "FL_LEMONADE_PORT" => " 8097 ",
                "LEMONADE_HOST" | "LEMONADE_PORT" => panic!("unexpected fallback to {name}"),
                _ => return None,
            }))
        });
        let spec = adapter.build_launch_spec(
            "/path with spaces/custom-lemonade".to_owned(),
            Some(" qwen3.5_9b "),
            Some("high"),
            " --system is prompt text\ncontinued ",
            ["--fixture-flag", "fixture value"]
                .map(str::to_owned)
                .to_vec(),
            true,
        );
        assert_eq!(
            spec.argv,
            [
                "/path with spaces/custom-lemonade",
                "--no-discovery",
                "--host",
                " \t::1 ",
                "--port",
                " 8097 ",
                "chat",
                "--fixture-flag",
                "fixture value",
                "--system",
                " --system is prompt text\ncontinued ",
                "qwen3.5_9b",
            ]
        );
        assert!(spec.env.is_empty());
    }

    #[test]
    fn terminal_launch_skips_blank_settings_and_defaults_missing_values() {
        let adapter = LemonadeTerminalAdapter::new(|name| {
            Some(OsString::from(match name {
                "FL_LEMONADE_HOST" | "FL_LEMONADE_PORT" => " \t\n",
                "LEMONADE_HOST" => " gpu-box ",
                "LEMONADE_PORT" => " 8000 ",
                _ => return None,
            }))
        });
        let spec = adapter.build_launch_spec(
            "lemonade".to_owned(),
            Some("org/model"),
            None,
            " \t\n",
            Vec::new(),
            false,
        );
        assert_eq!(
            spec.argv,
            [
                "lemonade",
                "--no-discovery",
                "--host",
                " gpu-box ",
                "--port",
                " 8000 ",
                "chat",
                "Gemma-4-26B-A4B-it-GGUF",
            ]
        );
        assert!(spec.env.is_empty());

        let defaults = LemonadeTerminalAdapter::new(|_| None).build_launch_spec(
            "lemonade".to_owned(),
            None,
            None,
            "",
            Vec::new(),
            false,
        );
        assert_eq!(
            defaults.argv,
            [
                "lemonade",
                "--no-discovery",
                "--host",
                "127.0.0.1",
                "--port",
                "13305",
                "chat",
                "Gemma-4-26B-A4B-it-GGUF",
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn terminal_launch_skips_non_utf8_settings() {
        use std::os::unix::ffi::OsStringExt;

        let adapter = LemonadeTerminalAdapter::new(|name| match name {
            "FL_LEMONADE_HOST" | "LEMONADE_PORT" => Some(OsString::from_vec(vec![0xff])),
            "LEMONADE_HOST" => Some(OsString::from("gpu-box")),
            _ => None,
        });
        let spec =
            adapter.build_launch_spec("lemonade".to_owned(), None, None, "", Vec::new(), false);
        assert_eq!(&spec.argv[2..6], ["--host", "gpu-box", "--port", "13305"]);
    }

    #[test]
    fn terminal_model_trims_plain_ids_and_falls_back_for_invalid_ids() {
        let adapter = LemonadeTerminalAdapter::new(|_| None);
        let longest = "m".repeat(64);
        let too_long = "m".repeat(65);
        for (requested, expected) in [
            (Some(" \tqwen3.5_9b \n"), Some("qwen3.5_9b")),
            (Some(longest.as_str()), Some(longest.as_str())),
            (Some(too_long.as_str()), None),
            (Some(" --help "), None),
            (Some("org/model"), None),
            (Some("user.model:Q4"), None),
            (Some("opus[1m]"), None),
            (Some("mödél"), None),
            (Some(" \t"), None),
            (None, None),
        ] {
            assert_eq!(
                adapter.normalize_model(requested).as_deref(),
                expected.or(Some("Gemma-4-26B-A4B-it-GGUF")),
                "{requested:?}"
            );
        }
    }
}
