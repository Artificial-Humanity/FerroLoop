//! The `Doctor` contract: versions, update policy and daemon facts for one hosted vendor, and
//! the passive installed-runtime facts that the Doctor entry points share.

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

/// A vendor adapter's `--version` probe for a running native CLI image.
pub struct VendorCliVersionProbe {
    /// Settings that disable the vendor's updater during the probe.
    pub env: &'static [(&'static str, &'static str)],
    pub parse: fn(&str) -> Option<&str>,
}

/// Accept only bounded SemVer release identifiers in vendor observations and persisted baselines.
pub fn valid_release_version(version: &str) -> Option<&str> {
    const MAX_VERSION_BYTES: usize = 128;
    (version.len() <= MAX_VERSION_BYTES && semver::Version::parse(version).is_ok())
        .then_some(version)
}

/// Version evidence for one hosted vendor. Concrete install and protocol knowledge stays in the
/// vendor adapter crate. Unknown evidence is `None`. `fl-core` re-exports this contract as
/// `VendorVersionAdapter`.
pub trait Doctor: fmt::Debug + Send + Sync {
    fn vendor_id(&self) -> &'static str;

    fn cli_binary_name(&self) -> &'static str {
        self.vendor_id()
    }

    /// The supported environment setting that suppresses the CLI's own auto-updater, if any.
    fn auto_update_disable_env(&self) -> Option<(&'static str, &'static str)> {
        None
    }

    /// Apply the CLI's startup update policy to a command (with the executable in argv[0]).
    /// Only touches argv and the child environment. Safe to apply more than once.
    fn apply_cli_update_policy(&self, _argv: &mut Vec<String>, env: &mut Vec<(String, String)>) {
        if let Some((name, value)) = self.auto_update_disable_env() {
            env.retain(|(key, _)| key != name);
            env.push((name.into(), value.into()));
        }
    }

    /// Whether [`Self::apply_cli_update_policy`] can apply to `argv` (with the executable in
    /// argv[0]) without overwriting a value the command already sets. `Err` names the conflict;
    /// a launch with such a command is refused rather than started with either value dropped.
    fn check_cli_update_policy(&self, _argv: &[String]) -> Result<(), String> {
        Ok(())
    }

    /// Observe documented CLI update controls in the caller's environment and config.
    /// Implementations only read passive evidence and never start a process.
    fn configured_cli_updates(&self, context: &VendorDoctorContext<'_>) -> VendorUpdateStatus {
        let Some((key, disabled)) = self.auto_update_disable_env() else {
            return VendorUpdateStatus::Unknown("no documented update control");
        };
        match context.var(key) {
            None => VendorUpdateStatus::Enabled,
            Some(value) if value.is_empty() => VendorUpdateStatus::Enabled,
            Some(value) if value == disabled => VendorUpdateStatus::Disabled,
            Some(_) => VendorUpdateStatus::Unknown("unrecognised value"),
        }
    }

    /// The update state of a CLI that FerroLoop launches with [`Self::apply_cli_update_policy`].
    /// The default reports disabled whenever the policy changes the command at all.
    /// Implementations only read passive evidence and never start a process.
    fn hosted_cli_updates(&self, _context: &VendorDoctorContext<'_>) -> VendorUpdateStatus {
        let mut argv = vec![self.cli_binary_name().into()];
        let mut env = Vec::new();
        self.apply_cli_update_policy(&mut argv, &mut env);
        if argv.len() > 1 || !env.is_empty() {
            VendorUpdateStatus::Disabled
        } else {
            VendorUpdateStatus::Unknown("no hosted update control")
        }
    }

    /// Observe the separately managed daemon's installed image and on-disk update setting.
    /// Never connect to the daemon or inspect a running service.
    fn doctor_daemon_facts(
        &self,
        _context: &VendorDoctorContext<'_>,
    ) -> Option<VendorRuntimeFacts> {
        None
    }

    /// Read passive evidence for an executable the caller has already resolved to its absolute,
    /// canonical path. This may read install metadata but must not start a process.
    fn version_from_executable(&self, executable: &Path) -> Option<String>;

    /// Opt in for a recognized CLI image without passive version evidence. Only the observer for
    /// a manual launch may run this. It must pin the exact image, clear the environment, and
    /// enforce a short timeout away from launch locks.
    fn manual_cli_version_probe(&self, _executable: &Path) -> Option<VendorCliVersionProbe> {
        None
    }

    /// Decode an exact, observed running daemon image path. This must not resolve a mutable
    /// install symlink, inspect a different process, or choose the newest installed release.
    fn daemon_version_from_executable(&self, _executable: &Path) -> Option<String> {
        None
    }

    /// Ask an existing daemon for its version through a bounded local connection. The caller
    /// must run this away from the launch path and pass the vendor configuration directory pinned
    /// into the launch. This must never start a daemon or vendor CLI.
    fn observe_daemon_version(&self, _config_home: &Path) -> Option<String> {
        None
    }

    /// Like `observe_daemon_version`, but verifies that this connection reached the
    /// same peer PID recorded by the original prerequisite check before exchanging RPCs.
    fn observe_launched_daemon_version(
        &self,
        _config_home: &Path,
        _expected_peer_pid: u32,
    ) -> Option<String> {
        None
    }
}

/// Vendor version adapters composed at the application boundary.
#[derive(Clone, Debug, Default)]
pub struct VendorVersionRegistry {
    adapters: BTreeMap<&'static str, Arc<dyn Doctor>>,
}

impl VendorVersionRegistry {
    pub fn register(&mut self, adapter: impl Doctor + 'static) {
        self.adapters.insert(adapter.vendor_id(), Arc::new(adapter));
    }

    pub fn lookup(&self, vendor_id: &str) -> Option<&dyn Doctor> {
        self.adapters.get(vendor_id).map(Arc::as_ref)
    }

    pub fn lookup_by_binary_name(&self, name: &str) -> Option<&dyn Doctor> {
        self.adapters
            .values()
            .find(|adapter| adapter.cli_binary_name() == name)
            .map(Arc::as_ref)
    }
}

/// A local user configuration or environment setting, rather than a running process's state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VendorUpdateStatus {
    Enabled,
    Disabled,
    /// The setting cannot be proven passively. The reason is a fixed, short phrase such as
    /// `settings.json failed validation`; being `'static`, it cannot carry file contents,
    /// account identifiers or other observed values.
    Unknown(&'static str),
}

impl VendorUpdateStatus {
    pub fn from_enabled(enabled: bool) -> Self {
        if enabled {
            Self::Enabled
        } else {
            Self::Disabled
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VendorInstalledVersion {
    /// No executable in the locations checked.
    Absent,
    /// The image or its version could not be identified from passive evidence.
    Unknown,
    Known(String),
}

impl VendorInstalledVersion {
    /// Resolve a selected executable and inspect its image with the supplied passive decoder.
    pub fn for_executable(path: &Path, decode: impl FnOnce(&Path) -> Option<String>) -> Self {
        let path = match path.canonicalize() {
            Ok(path) => path,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Self::Absent,
            Err(_) => return Self::Unknown,
        };
        match path.metadata() {
            Ok(metadata) if executable(&metadata) => {
                decode(&path).map_or(Self::Unknown, Self::Known)
            }
            Ok(_) => Self::Absent,
            Err(_) => Self::Unknown,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendorRuntimeFacts {
    pub installed_version: VendorInstalledVersion,
    /// Setting observed in the current invocation environment or the selected user or system
    /// config files.
    pub configured_updates: VendorUpdateStatus,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VendorDoctorFacts {
    pub vendor: &'static str,
    pub cli: VendorRuntimeFacts,
    pub daemon: Option<VendorRuntimeFacts>,
    /// Policy FerroLoop applies when composing a hosted CLI command.
    pub hosted_cli_updates: VendorUpdateStatus,
}

pub struct VendorDoctorContext<'a> {
    pub home: Option<&'a Path>,
    pub path: Option<&'a OsStr>,
    /// Read only named update controls and config-directory overrides for this invocation.
    pub env: &'a dyn Fn(&str) -> Option<OsString>,
    /// Directory that stands in for the filesystem root when reading system-wide,
    /// administrator-managed vendor settings. `None` reads the real paths. Tests set it.
    pub system_root: Option<&'a Path>,
}

impl VendorDoctorContext<'_> {
    pub fn var(&self, key: &str) -> Option<OsString> {
        (self.env)(key)
    }

    /// Select an absolute vendor configuration directory. A nonempty invalid override does
    /// not fall back to an unrelated home.
    pub fn config_home(&self, key: &str, default_dir: &str) -> Option<PathBuf> {
        self.var(key)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| self.home.map(|home| home.join(default_dir)))
            .filter(|path| path.is_absolute())
    }

    /// Resolve an absolute system configuration directory such as `/etc/claude-code`,
    /// under [`Self::system_root`] when it is set. There the drive prefix and root of
    /// `absolute` are dropped, so `C:\Program Files\ClaudeCode` also stays under the root.
    pub fn system_dir(&self, absolute: &str) -> PathBuf {
        let absolute = Path::new(absolute);
        match self.system_root {
            Some(root) => root.join(
                absolute
                    .components()
                    .filter(|component| matches!(component, Component::Normal(_)))
                    .collect::<PathBuf>(),
            ),
            None => absolute.to_path_buf(),
        }
    }

    fn installed_cli_version(&self, adapter: &dyn Doctor) -> VendorInstalledVersion {
        let binary = format!(
            "{}{}",
            adapter.cli_binary_name(),
            std::env::consts::EXE_SUFFIX
        );
        let candidates = self
            .path
            .into_iter()
            .flat_map(std::env::split_paths)
            .chain(self.home.map(|home| home.join(".local/bin")))
            .filter(|dir| dir.is_absolute());
        let mut searched = false;
        for directory in candidates {
            searched = true;
            let version =
                VendorInstalledVersion::for_executable(&directory.join(&binary), |path| {
                    adapter.version_from_executable(path)
                });
            if version != VendorInstalledVersion::Absent {
                return version;
            }
        }
        if searched {
            VendorInstalledVersion::Absent
        } else {
            VendorInstalledVersion::Unknown
        }
    }
}

fn executable(metadata: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.is_file() && metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        metadata.is_file()
    }
}

impl VendorVersionRegistry {
    /// Observe each registered vendor in ID order, without starting a CLI or using the network.
    pub fn doctor_facts(&self, context: &VendorDoctorContext<'_>) -> Vec<VendorDoctorFacts> {
        self.adapters
            .values()
            .map(|adapter| VendorDoctorFacts {
                vendor: adapter.vendor_id(),
                cli: VendorRuntimeFacts {
                    installed_version: context.installed_cli_version(adapter.as_ref()),
                    configured_updates: adapter.configured_cli_updates(context),
                },
                daemon: adapter.doctor_daemon_facts(context),
                hosted_cli_updates: adapter.hosted_cli_updates(context),
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn no_env(_: &str) -> Option<OsString> {
        None
    }

    fn context(system_root: Option<&Path>) -> VendorDoctorContext<'_> {
        VendorDoctorContext {
            home: None,
            path: None,
            env: &no_env,
            system_root,
        }
    }

    #[test]
    fn system_dir_keeps_an_injected_root_and_drops_the_absolute_prefix() {
        assert_eq!(
            context(None).system_dir("/etc/claude-code"),
            Path::new("/etc/claude-code")
        );
        let root = Path::new("/tmp/system-root");
        assert_eq!(
            context(Some(root)).system_dir("/Library/Application Support/ClaudeCode"),
            root.join("Library/Application Support/ClaudeCode")
        );
        #[cfg(windows)]
        assert_eq!(
            context(Some(root)).system_dir(r"C:\Program Files\ClaudeCode"),
            root.join(r"Program Files\ClaudeCode")
        );
    }

    #[derive(Debug)]
    struct Fake;

    impl Doctor for Fake {
        fn vendor_id(&self) -> &'static str {
            "fake"
        }

        fn cli_binary_name(&self) -> &'static str {
            "fake-cli"
        }

        fn auto_update_disable_env(&self) -> Option<(&'static str, &'static str)> {
            Some(("FAKE_NO_UPDATE", "1"))
        }

        fn version_from_executable(&self, _executable: &Path) -> Option<String> {
            None
        }
    }

    #[test]
    fn registry_lookup_is_exact_and_finds_the_binary_name() {
        let mut registry = VendorVersionRegistry::default();
        registry.register(Fake);
        assert_eq!(registry.lookup("fake").map(Doctor::vendor_id), Some("fake"));
        assert!(registry.lookup("FAKE").is_none());
        assert!(registry.lookup(" fake").is_none());
        assert_eq!(
            registry
                .lookup_by_binary_name("fake-cli")
                .map(Doctor::vendor_id),
            Some("fake")
        );
        assert!(registry.lookup_by_binary_name("fake").is_none());
    }

    #[test]
    fn default_update_policy_replaces_the_disable_setting_once() {
        let mut argv = vec!["fake-cli".to_string()];
        let mut env = vec![("FAKE_NO_UPDATE".to_string(), "0".to_string())];
        Fake.apply_cli_update_policy(&mut argv, &mut env);
        Fake.apply_cli_update_policy(&mut argv, &mut env);
        assert_eq!(argv, ["fake-cli"]);
        assert_eq!(env, [("FAKE_NO_UPDATE".to_string(), "1".to_string())]);
        assert_eq!(
            Fake.hosted_cli_updates(&context(None)),
            VendorUpdateStatus::Disabled
        );
        assert_eq!(
            Fake.configured_cli_updates(&context(None)),
            VendorUpdateStatus::Enabled
        );
    }

    #[test]
    fn release_versions_are_bounded_semver() {
        assert_eq!(valid_release_version("1.2.3"), Some("1.2.3"));
        assert_eq!(valid_release_version("1.2.3-beta.1"), Some("1.2.3-beta.1"));
        assert_eq!(valid_release_version("1.2"), None);
        assert_eq!(valid_release_version("v1.2.3"), None);
        let long = format!("1.2.3-{}", "a".repeat(128));
        assert_eq!(valid_release_version(&long), None);
    }
}
