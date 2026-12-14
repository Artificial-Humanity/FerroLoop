use std::fs;
use std::path::Path;

use ferrohost_adapter_support::settings::read_bounded_regular_file;
use ferrohost_contracts::{Doctor, VendorDoctorContext, VendorUpdateStatus, valid_release_version};
use ferrohost_muse_terminal::AUTO_UPDATE_DISABLED_ENV;

/// Passive version and CLI update evidence for Muse Code.
#[derive(Debug)]
pub struct MuseVersionAdapter;

impl Doctor for MuseVersionAdapter {
    fn vendor_id(&self) -> &'static str {
        "muse"
    }

    fn auto_update_disable_env(&self) -> Option<(&'static str, &'static str)> {
        Some(AUTO_UPDATE_DISABLED_ENV)
    }

    fn configured_cli_updates(&self, context: &VendorDoctorContext<'_>) -> VendorUpdateStatus {
        let (key, disabled) = AUTO_UPDATE_DISABLED_ENV;
        // The native launcher suppresses the updater only on an exact string match.
        VendorUpdateStatus::from_enabled(context.var(key).is_none_or(|value| value != disabled))
    }

    fn version_from_executable(&self, executable: &Path) -> Option<String> {
        if !executable.is_absolute() {
            return None;
        }
        let name = executable.file_name()?.to_str()?;
        if let Some(version) = name.strip_prefix("muse-bin-") {
            return runtime_version(version).map(str::to_owned);
        }
        if name != "muse" || !is_native_launcher(executable) {
            return None;
        }
        // The launcher reads this exact sibling file and executes the named sibling binary.
        // Other installed binaries cannot establish which one the launcher selects.
        let directory = executable.parent()?;
        let selection = read_bounded_regular_file(&directory.join(".muse-version"), 160).ok()??;
        let version = runtime_version(selection.trim_end_matches('\n'))?;
        let runtime = fs::symlink_metadata(directory.join(format!("muse-bin-{version}"))).ok()?;
        if !runtime.is_file() {
            return None;
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            if runtime.permissions().mode() & 0o111 == 0 {
                return None;
            }
        }
        Some(version.to_owned())
    }
}

fn runtime_version(version: &str) -> Option<&str> {
    valid_release_version(version)?;
    let (_, release) = version.split_once("-R")?;
    let (number, revision) = release.split_once('.').unwrap_or((release, "0"));
    let digits = |value: &str| !value.is_empty() && value.bytes().all(|byte| byte.is_ascii_digit());
    (digits(number) && digits(revision)).then_some(version)
}

fn is_native_launcher(path: &Path) -> bool {
    const HEADER: &str = r#"#!/usr/bin/env bash
set -euo pipefail

channel="${MUSE_CHANNEL:-muse-stable}"
channel_url="https://api.meta.ai/muse-code/channels/$channel"
"#;
    const INSTALL_DIR: &str = r#"resolve_install_dir() {
  parent_directory "$(resolve_self)"
}"#;
    const SELECTOR: &str = r#"active_binary() {
  local dir="$1"
  local version
  version=""
  [[ ! -r "$dir/.muse-version" ]] || version="$(<"$dir/.muse-version")"
  [[ "$version" =~ $version_pattern ]] || return 1
  printf '%s/muse-bin-%s\n' "$dir" "$version"
}"#;
    const ENTRYPOINT: &str = "  exec \"$binary\" \"$@\"\n}\n\nmain \"$@\"\n";

    // The vendor wrapper resolves its own directory, reads the marker there and
    // execs the selected sibling. A custom executable named muse may do anything.
    read_bounded_regular_file(path, 64 * 1024)
        .ok()
        .flatten()
        .is_some_and(|script| {
            script.starts_with(HEADER)
                && script.contains(INSTALL_DIR)
                && script.contains(SELECTOR)
                && script.contains(r#"  dir="$(resolve_install_dir)""#)
                && script.contains(r#"  binary="$(active_binary "$dir" 2>/dev/null || true)""#)
                && script.ends_with(ENTRYPOINT)
        })
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;
    use std::path::PathBuf;

    use super::*;
    use VendorUpdateStatus::{Disabled, Enabled};

    const VERSION: &str = "1.4.25-R9361.1";
    const LAUNCHER: &str = r#"#!/usr/bin/env bash
set -euo pipefail

channel="${MUSE_CHANNEL:-muse-stable}"
channel_url="https://api.meta.ai/muse-code/channels/$channel"

resolve_install_dir() {
  parent_directory "$(resolve_self)"
}

active_binary() {
  local dir="$1"
  local version
  version=""
  [[ ! -r "$dir/.muse-version" ]] || version="$(<"$dir/.muse-version")"
  [[ "$version" =~ $version_pattern ]] || return 1
  printf '%s/muse-bin-%s\n' "$dir" "$version"
}

main() {
  dir="$(resolve_install_dir)"
  binary="$(active_binary "$dir" 2>/dev/null || true)"
  exec "$binary" "$@"
}

main "$@"
"#;

    fn executable(directory: &Path, name: &str, contents: &str) -> PathBuf {
        let path = directory.join(name);
        fs::write(&path, contents).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        }
        path
    }

    #[test]
    fn updates_are_configured_disabled_only_for_the_exact_launcher_value() {
        let adapter = MuseVersionAdapter;
        let configured = |value: Option<OsString>| {
            let env = |key: &str| {
                assert_eq!(key, "MUSE_NO_AUTO_UPDATE");
                value.clone()
            };
            let context = VendorDoctorContext {
                home: None,
                path: None,
                env: &env,
                system_root: None,
            };
            assert_eq!(adapter.hosted_cli_updates(&context), Disabled);
            adapter.configured_cli_updates(&context)
        };

        assert_eq!(configured(None), Enabled);
        assert_eq!(configured(Some("1".into())), Disabled);
        for value in ["", "0", "true", "01", " 1", "1\n"] {
            assert_eq!(configured(Some(value.into())), Enabled, "{value:?}");
        }
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStringExt;
            assert_eq!(configured(Some(OsString::from_vec(vec![0xff]))), Enabled);
        }
    }

    #[test]
    fn hosted_policy_sets_the_launcher_value_once() {
        let adapter = MuseVersionAdapter;
        assert_eq!(adapter.cli_binary_name(), "muse");
        let mut argv = vec!["muse".into(), "--version".into()];
        let mut env = vec![
            ("MUSE_NO_AUTO_UPDATE".into(), "0".into()),
            ("TERM".into(), "xterm".into()),
            ("MUSE_NO_AUTO_UPDATE".into(), "false".into()),
        ];
        adapter.apply_cli_update_policy(&mut argv, &mut env);
        adapter.apply_cli_update_policy(&mut argv, &mut env);
        assert_eq!(argv, ["muse", "--version"]);
        assert_eq!(
            env,
            [
                ("TERM".into(), "xterm".into()),
                ("MUSE_NO_AUTO_UPDATE".into(), "1".into()),
            ]
        );
    }

    #[test]
    fn direct_runtime_requires_an_absolute_versioned_path() {
        let root = tempfile::tempdir().unwrap();
        let adapter = MuseVersionAdapter;
        for version in [VERSION, "1.4.25-R9361"] {
            let runtime = executable(root.path(), &format!("muse-bin-{version}"), "");
            assert_eq!(
                adapter.version_from_executable(&runtime).as_deref(),
                Some(version)
            );
            let relative = Path::new(runtime.file_name().unwrap());
            assert_eq!(adapter.version_from_executable(relative), None);
        }
        for version in [
            "1.4.25",
            "1.4-R9361",
            "v1.4.25-R9361",
            "1.4.25-r9361",
            "1.4.25-R",
            "1.4.25-R9361.x",
            "1.4.25-R9361.1.2",
            "1.4.25-R9361+build",
        ] {
            assert_eq!(
                adapter.version_from_executable(&root.path().join(format!("muse-bin-{version}"))),
                None,
                "{version}"
            );
        }
    }

    #[test]
    fn native_launcher_reads_only_its_selected_runtime() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path();
        let launcher = executable(directory, "muse", LAUNCHER);
        let selection = directory.join(".muse-version");
        let version = || MuseVersionAdapter.version_from_executable(&launcher);

        executable(directory, "muse-bin-1.4.26-R9999.1", "");
        assert_eq!(version(), None);
        fs::write(&selection, format!("{VERSION}\n")).unwrap();
        assert_eq!(version(), None);
        executable(directory, &format!("muse-bin-{VERSION}"), "");
        assert_eq!(version().as_deref(), Some(VERSION));

        let marker = format!("{VERSION}{}", "\n".repeat(160 - VERSION.len()));
        fs::write(&selection, &marker).unwrap();
        assert_eq!(version().as_deref(), Some(VERSION));
        fs::write(&selection, format!("{marker}\n")).unwrap();
        assert_eq!(version(), None);
        fs::write(&selection, format!("{VERSION}\r\n")).unwrap();
        assert_eq!(version(), None);
    }

    #[test]
    fn a_custom_or_oversized_launcher_cannot_establish_the_version() {
        let root = tempfile::tempdir().unwrap();
        let directory = root.path();
        let launcher = executable(
            directory,
            "muse",
            "#!/usr/bin/env bash\nexec /other/muse \"$@\"\n",
        );
        fs::write(directory.join(".muse-version"), VERSION).unwrap();
        executable(directory, &format!("muse-bin-{VERSION}"), "");
        let version = || MuseVersionAdapter.version_from_executable(&launcher);
        assert_eq!(version(), None);

        let padding = " ".repeat(64 * 1024 - LAUNCHER.len());
        let at = LAUNCHER.find("main()").unwrap();
        let (before, after) = LAUNCHER.split_at(at);
        fs::write(&launcher, format!("{before}{padding}{after}")).unwrap();
        assert_eq!(version().as_deref(), Some(VERSION));
        fs::write(&launcher, format!("{before}{padding} {after}")).unwrap();
        assert_eq!(version(), None);
    }

    #[cfg(unix)]
    #[test]
    fn launcher_and_selection_reject_final_links_and_runtime_must_be_a_regular_executable() {
        use ferrohost_contracts::VendorInstalledVersion::{self, Known, Unknown};
        use std::os::unix::fs::{PermissionsExt, symlink};

        let root = tempfile::tempdir().unwrap();
        let directory = root.path();
        let launcher = executable(directory, "muse", LAUNCHER);
        let selection = directory.join(".muse-version");
        fs::write(&selection, VERSION).unwrap();
        let runtime = executable(directory, &format!("muse-bin-{VERSION}"), "");
        let adapter = MuseVersionAdapter;
        let installed = |path: &Path| {
            VendorInstalledVersion::for_executable(path, |path| {
                adapter.version_from_executable(path)
            })
        };
        assert_eq!(installed(&launcher), Known(VERSION.into()));

        let alias = directory.join("alias/muse");
        fs::create_dir(alias.parent().unwrap()).unwrap();
        symlink(&launcher, &alias).unwrap();
        assert_eq!(adapter.version_from_executable(&alias), None);
        assert_eq!(installed(&alias), Known(VERSION.into()));

        let elsewhere = directory.join("elsewhere-version");
        fs::rename(&selection, &elsewhere).unwrap();
        symlink(&elsewhere, &selection).unwrap();
        assert_eq!(installed(&launcher), Unknown);
        fs::remove_file(&selection).unwrap();
        fs::rename(&elsewhere, &selection).unwrap();
        assert_eq!(installed(&launcher), Known(VERSION.into()));

        fs::set_permissions(&runtime, fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(installed(&launcher), Unknown);
        fs::remove_file(&runtime).unwrap();
        fs::create_dir(&runtime).unwrap();
        assert_eq!(installed(&launcher), Unknown);
        fs::remove_dir(&runtime).unwrap();
        let image = executable(directory, "elsewhere-runtime", "");
        symlink(&image, &runtime).unwrap();
        assert_eq!(installed(&launcher), Unknown);
    }
}
