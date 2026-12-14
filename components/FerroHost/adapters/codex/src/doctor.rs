use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use ferrohost_adapter_support::settings::{SettingsFile, configured_updates};
use ferrohost_adapter_support::settings_file;
use ferrohost_contracts::{
    Doctor, VendorDoctorContext, VendorInstalledVersion, VendorRuntimeFacts, VendorUpdateStatus,
    valid_release_version,
};
use serde::Deserialize;

/// Update policy and managed release evidence for Codex.
#[derive(Debug)]
pub struct CodexVersionAdapter;

const CONFIG_TOML: SettingsFile = settings_file!("config.toml");
const SETTINGS_JSON: SettingsFile = settings_file!("settings.json");

const CLI_STARTUP_UPDATE_KEY: &str = "check_for_update_on_startup";

#[derive(Default, Deserialize)]
struct CodexCliConfig {
    check_for_update_on_startup: Option<bool>,
}

// Match the recognized settings and validation in Codex 0.172.0's daemon updater loader.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct DaemonSettings {
    #[serde(rename = "remoteControlEnabled")]
    _remote_control_enabled: bool,
    #[serde(rename = "featureOverrides")]
    _feature_overrides: BTreeMap<String, bool>,
    shutdown_grace_seconds: u32,
    updater: DaemonUpdaterSettings,
}

impl Default for DaemonSettings {
    fn default() -> Self {
        Self {
            _remote_control_enabled: false,
            _feature_overrides: BTreeMap::new(),
            shutdown_grace_seconds: 60,
            updater: DaemonUpdaterSettings::default(),
        }
    }
}

impl DaemonSettings {
    fn parse(source: &str) -> Option<Self> {
        serde_json::from_str::<Self>(source)
            .ok()
            .filter(|settings| {
                settings.shutdown_grace_seconds <= 300
                    && settings.updater.update_interval_minutes > 0
            })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", default)]
struct DaemonUpdaterSettings {
    auto_update_enabled: bool,
    update_interval_minutes: u32,
}

impl Default for DaemonUpdaterSettings {
    fn default() -> Self {
        Self {
            auto_update_enabled: true,
            update_interval_minutes: 60,
        }
    }
}

fn doctor_codex_home(context: &VendorDoctorContext<'_>) -> Result<PathBuf, &'static str> {
    if let Some(path) = context.var("CODEX_HOME").filter(|value| !value.is_empty()) {
        let path = PathBuf::from(path);
        return (path.is_absolute() && path.is_dir())
            .then_some(path)
            .ok_or("CODEX_HOME not an absolute directory");
    }
    context
        .home
        .filter(|home| home.is_absolute())
        .map(|home| home.join(".codex"))
        .ok_or("home directory unavailable")
}

fn doctor_daemon_package(home: &Path) -> io::Result<Option<&'static str>> {
    fn entry_exists(path: &Path) -> io::Result<bool> {
        match path.symlink_metadata() {
            Ok(_) => Ok(true),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) => Err(error),
        }
    }

    // Codex's managed installer gives the dedicated selector and dedicated daemon
    // artifacts precedence over retained standalone daemon state.
    if entry_exists(&home.join("packages/app-server-daemon/current"))? {
        return Ok(Some("app-server-daemon"));
    }
    let state = home.join("app-server-daemon");
    for (package, artifacts) in [
        (
            "app-server-daemon",
            [
                "daemon.pid",
                "daemon.stderr.log",
                "daemon-updater.pid",
                "daemon-updater.stderr.log",
            ],
        ),
        (
            "standalone",
            [
                "app-server.pid",
                "app-server.stderr.log",
                "app-server-updater.pid",
                "app-server-updater.stderr.log",
            ],
        ),
    ] {
        for artifact in artifacts {
            if entry_exists(&state.join(artifact))? {
                return Ok(Some(package));
            }
        }
    }
    Ok(None)
}

fn doctor_daemon_version(home: &Path) -> VendorInstalledVersion {
    let package = match doctor_daemon_package(home) {
        Ok(Some(package)) => package,
        Ok(None) => return VendorInstalledVersion::Absent,
        Err(_) => return VendorInstalledVersion::Unknown,
    };
    let current = home.join("packages").join(package).join("current");
    let filename = format!("codex{}", std::env::consts::EXE_SUFFIX);
    let packaged = current.join("bin").join(&filename);
    let selected = if packaged.is_file() {
        packaged
    } else {
        current.join(filename)
    };
    match VendorInstalledVersion::for_executable(&selected, |path| {
        let (installed_package, version) = installed_package_version(path)?;
        (installed_package == package).then(|| version.to_owned())
    }) {
        known @ VendorInstalledVersion::Known(_) => known,
        // The selector or artifacts show which package the daemon uses, even when
        // the selected executable is missing or does not identify a release.
        VendorInstalledVersion::Absent | VendorInstalledVersion::Unknown => {
            VendorInstalledVersion::Unknown
        }
    }
}

fn is_startup_update_override(arg: &str) -> bool {
    arg.split_once('=')
        .is_some_and(|(key, _)| key.trim() == CLI_STARTUP_UPDATE_KEY)
}

impl Doctor for CodexVersionAdapter {
    fn vendor_id(&self) -> &'static str {
        "codex"
    }

    fn apply_cli_update_policy(&self, argv: &mut Vec<String>, _env: &mut Vec<(String, String)>) {
        if argv.is_empty() {
            return;
        }
        // Codex reads this as a client config override. The managed app-server
        // updater owns a separate setting and never receives this command.
        let mut index = 1;
        while let Some(arg) = argv.get(index).filter(|arg| *arg != "--") {
            if matches!(arg.as_str(), "-c" | "--config") {
                if argv
                    .get(index + 1)
                    .is_some_and(|value| is_startup_update_override(value))
                {
                    argv.drain(index..index + 2);
                } else {
                    index += 2;
                }
            } else if arg
                .strip_prefix("--config=")
                .or_else(|| arg.strip_prefix("-c="))
                .or_else(|| arg.strip_prefix("-c"))
                .is_some_and(is_startup_update_override)
            {
                argv.remove(index);
            } else {
                index += 1;
            }
        }
        argv.splice(
            1..1,
            ["-c".into(), format!("{CLI_STARTUP_UPDATE_KEY}=false")],
        );
    }

    fn configured_cli_updates(&self, context: &VendorDoctorContext<'_>) -> VendorUpdateStatus {
        let home = match doctor_codex_home(context) {
            Ok(home) => home,
            Err(reason) => return VendorUpdateStatus::Unknown(reason),
        };
        configured_updates(
            &home.join("config.toml"),
            &CONFIG_TOML,
            |source| toml::from_str::<CodexCliConfig>(source).ok(),
            |config| config.check_for_update_on_startup.unwrap_or(true),
        )
    }

    fn doctor_daemon_facts(&self, context: &VendorDoctorContext<'_>) -> Option<VendorRuntimeFacts> {
        let home = match doctor_codex_home(context) {
            Ok(home) => home,
            Err(reason) => {
                return Some(VendorRuntimeFacts {
                    installed_version: VendorInstalledVersion::Unknown,
                    configured_updates: VendorUpdateStatus::Unknown(reason),
                });
            }
        };
        Some(VendorRuntimeFacts {
            installed_version: doctor_daemon_version(&home),
            configured_updates: configured_updates(
                &home.join("app-server-daemon/settings.json"),
                &SETTINGS_JSON,
                DaemonSettings::parse,
                |settings| settings.updater.auto_update_enabled,
            ),
        })
    }

    fn version_from_executable(&self, executable: &Path) -> Option<String> {
        let (package, version) = installed_package_version(executable)?;
        (package == "standalone").then(|| version.to_owned())
    }

    fn daemon_version_from_executable(&self, executable: &Path) -> Option<String> {
        // Older app-server daemons used the standalone package. The caller already bound
        // this path to the running daemon, so either release layout can identify it.
        installed_package_version(executable).map(|(_, version)| version.to_owned())
    }

    #[cfg(unix)]
    fn observe_daemon_version(&self, config_home: &Path) -> Option<String> {
        if !config_home.is_absolute() {
            return None;
        }
        crate::app_server::observe_daemon_version(config_home, None)
    }

    #[cfg(unix)]
    fn observe_launched_daemon_version(
        &self,
        config_home: &Path,
        expected_peer_pid: u32,
    ) -> Option<String> {
        crate::app_server::observe_daemon_version(config_home, Some(expected_peer_pid))
    }
}

fn installed_package_version(executable: &Path) -> Option<(&str, &str)> {
    if !executable.is_absolute()
        || !matches!(executable.file_name()?.to_str()?, "codex" | "codex.exe")
    {
        return None;
    }
    let parent = executable.parent()?;
    let release = if parent.ends_with("bin") {
        parent.parent()?
    } else {
        parent
    };
    let releases = release.parent()?;
    let package = releases.parent()?;
    if !releases.ends_with("releases") || !package.parent()?.ends_with("packages") {
        return None;
    }
    let package = package.file_name()?.to_str()?;
    if !matches!(package, "standalone" | "app-server-daemon") {
        return None;
    }
    let name = release.file_name()?.to_str()?;
    let version = [
        "-aarch64-apple-darwin",
        "-x86_64-apple-darwin",
        "-aarch64-unknown-linux-gnu",
        "-x86_64-unknown-linux-gnu",
        "-aarch64-unknown-linux-musl",
        "-x86_64-unknown-linux-musl",
        "-aarch64-pc-windows-msvc",
        "-x86_64-pc-windows-msvc",
    ]
    .into_iter()
    .find_map(|target| name.strip_suffix(target))?;
    Some((package, valid_release_version(version)?))
}
