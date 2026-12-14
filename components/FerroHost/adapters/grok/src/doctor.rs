use std::path::Path;

use ferrohost_adapter_support::settings::{SettingsFile, configured_updates};
use ferrohost_adapter_support::settings_file;
use ferrohost_contracts::{Doctor, VendorDoctorContext, VendorUpdateStatus, valid_release_version};
use serde::Deserialize;

/// Passive version and CLI update evidence for Grok.
#[derive(Debug)]
pub struct GrokVersionAdapter;

const AUTO_UPDATE_DISABLED: (&str, &str) = ("GROK_DISABLE_AUTOUPDATER", "1");
const CONFIG_TOML: SettingsFile = settings_file!("config.toml");

#[derive(Default, Deserialize)]
struct GrokConfig {
    #[serde(default)]
    cli: GrokCliConfig,
}

#[derive(Default, Deserialize)]
struct GrokCliConfig {
    auto_update: Option<bool>,
}

impl Doctor for GrokVersionAdapter {
    fn vendor_id(&self) -> &'static str {
        "grok"
    }

    fn auto_update_disable_env(&self) -> Option<(&'static str, &'static str)> {
        Some(AUTO_UPDATE_DISABLED)
    }

    fn configured_cli_updates(&self, context: &VendorDoctorContext<'_>) -> VendorUpdateStatus {
        if let Some(disable) = context.var(AUTO_UPDATE_DISABLED.0) {
            let Some(disable) = disable.to_str() else {
                return VendorUpdateStatus::Unknown("unrecognised value");
            };
            // The vendor treats these values as unset, case-insensitively.
            if !["", "0", "false", "off", "no"]
                .iter()
                .any(|falsy| disable.eq_ignore_ascii_case(falsy))
            {
                return VendorUpdateStatus::Disabled;
            }
        }
        // These opt-in overlays can supersede the user file. Don't read inline config
        // from the environment or assume the base setting would still be effective.
        for (key, reason) in [
            ("GROK_CONFIG", "GROK_CONFIG overlay"),
            ("GROK_CONFIG_PATH", "GROK_CONFIG_PATH overlay"),
        ] {
            if context.var(key).is_some_and(|value| !value.is_empty()) {
                return VendorUpdateStatus::Unknown(reason);
            }
        }
        let Some(home) = context.config_home("GROK_HOME", ".grok") else {
            return VendorUpdateStatus::Unknown("config directory unavailable");
        };
        configured_updates(
            &home.join("config.toml"),
            &CONFIG_TOML,
            |source| toml::from_str::<GrokConfig>(source).ok(),
            |config| config.cli.auto_update.unwrap_or(true),
        )
    }

    fn version_from_executable(&self, executable: &Path) -> Option<String> {
        if !executable.is_absolute() || !executable.parent()?.ends_with(".grok/downloads") {
            return None;
        }
        // Some native releases put the version in the target of the `grok` link.
        // An unversioned executable or a copied launcher offers no such evidence.
        let name = executable.file_name()?.to_str()?.strip_prefix("grok-")?;
        let name = name.strip_suffix(".exe").unwrap_or(name);
        let version = [
            "-linux-aarch64",
            "-linux-x86_64",
            "-macos-aarch64",
            "-macos-x86_64",
            "-windows-aarch64",
            "-windows-x86_64",
        ]
        .into_iter()
        .find_map(|target| name.strip_suffix(target))?;
        valid_release_version(version).map(str::to_owned)
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::{OsStr, OsString};
    use std::fs;

    use super::*;
    use VendorUpdateStatus::{Disabled, Enabled, Unknown};

    fn configured(home: &Path, env: &[(&str, &OsStr)]) -> VendorUpdateStatus {
        let env = |key: &str| {
            env.iter()
                .find(|(name, _)| *name == key)
                .map(|(_, value)| OsString::from(value))
        };
        GrokVersionAdapter.configured_cli_updates(&VendorDoctorContext {
            home: Some(home),
            path: None,
            env: &env,
            system_root: None,
        })
    }

    #[test]
    fn updates_follow_environment_precedence_and_absolute_config_home() {
        let root = tempfile::tempdir().unwrap();
        let home = root.path();
        assert_eq!(configured(home, &[]), Enabled);

        let config_home = home.join("custom-grok");
        fs::create_dir(&config_home).unwrap();
        fs::write(
            config_home.join("config.toml"),
            "[cli]\nauto_update = false",
        )
        .unwrap();
        let home_env = ("GROK_HOME", config_home.as_os_str());
        let unset_switch = ("GROK_DISABLE_AUTOUPDATER", OsStr::new("FaLsE"));
        assert_eq!(configured(home, &[home_env, unset_switch]), Disabled);
        assert_eq!(
            configured(home, &[("GROK_HOME", OsStr::new("relative"))]),
            Unknown("config directory unavailable")
        );

        for key in ["GROK_CONFIG", "GROK_CONFIG_PATH"] {
            let overlay = (key, OsStr::new("ignored overlay contents"));
            let expected = match key {
                "GROK_CONFIG" => "GROK_CONFIG overlay",
                _ => "GROK_CONFIG_PATH overlay",
            };
            assert_eq!(
                configured(home, &[home_env, overlay, unset_switch]),
                Unknown(expected)
            );
            let disable = ("GROK_DISABLE_AUTOUPDATER", OsStr::new("1"));
            assert_eq!(configured(home, &[home_env, overlay, disable]), Disabled);
        }
    }

    #[test]
    fn version_requires_recognized_absolute_download_path_and_semver() {
        let root = tempfile::tempdir().unwrap();
        let download = root.path().join(".grok/downloads");
        for (name, version) in [
            ("grok-1.0.92-linux-x86_64", "1.0.92"),
            ("grok-1.1.0-beta.1-macos-aarch64", "1.1.0-beta.1"),
            ("grok-1.0.92-windows-x86_64.exe", "1.0.92"),
        ] {
            assert_eq!(
                GrokVersionAdapter.version_from_executable(&download.join(name)),
                Some(version.into())
            );
        }
        for path in [
            download.join("grok-1.0.92-linux-s390x"),
            download.join("grok-1.0-linux-x86_64"),
            root.path().join("grok-1.0.92-linux-x86_64"),
            ".grok/downloads/grok-1.0.92-linux-x86_64".into(),
        ] {
            assert_eq!(GrokVersionAdapter.version_from_executable(&path), None);
        }
    }
}
