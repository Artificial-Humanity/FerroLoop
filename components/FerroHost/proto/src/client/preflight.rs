use std::ffi::OsStr;
use std::path::Path;

/// Resolve the first executable in the caller's absolute PATH entries for Host's UTF-8 argv.
/// The returned path preserves the spelling of the selected entry, including symlinks.
pub fn resolve_terminal_executable(binary: &str, path: &OsStr) -> Option<String> {
    let name = Path::new(binary);
    let executable = if cfg!(windows) && name.extension().is_none() {
        name.with_extension("exe")
    } else {
        name.to_path_buf()
    };
    std::env::split_paths(path)
        .filter(|dir| dir.is_absolute())
        .map(|dir| dir.join(&executable))
        .find_map(|path| {
            let binary = path.to_str()?;
            can_execute_terminal_binary(&path).then(|| binary.to_owned())
        })
}

fn can_execute_terminal_binary(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::{ffi::OsStrExt, fs::PermissionsExt};

        if metadata.permissions().mode() & 0o111 == 0 {
            return false;
        }
        let Ok(path) = std::ffi::CString::new(path.as_os_str().as_bytes()) else {
            return false;
        };
        // SAFETY: The path is NUL-terminated and remains alive for the access check.
        unsafe { libc::faccessat(libc::AT_FDCWD, path.as_ptr(), libc::X_OK, libc::AT_EACCESS) == 0 }
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn selects_the_first_absolute_utf8_executable_without_canonicalizing() {
        use std::os::unix::{ffi::OsStrExt, fs::PermissionsExt, fs::symlink};

        let root = tempfile::tempdir().unwrap();
        let blocked = root.path().join("blocked");
        let directory = root.path().join("directory");
        let dangling = root.path().join("dangling");
        let non_utf8 = root.path().join(OsStr::from_bytes(b"invalid-\xff"));
        let first = root.path().join("first");
        let later = root.path().join("later");
        for path in [&blocked, &directory, &dangling, &first] {
            std::fs::create_dir(path).unwrap();
        }
        std::fs::create_dir(directory.join("runner")).unwrap();
        symlink("missing", dangling.join("runner")).unwrap();
        std::fs::write(blocked.join("runner"), b"").unwrap();
        std::fs::set_permissions(
            blocked.join("runner"),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
        let create_executable = |directory: &Path| {
            std::fs::create_dir(directory).unwrap();
            let binary = directory.join("runner");
            std::fs::write(&binary, b"").unwrap();
            std::fs::set_permissions(binary, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        // Apple filesystems can reject this name. Still pass its raw bytes in PATH below.
        #[cfg(not(target_vendor = "apple"))]
        create_executable(&non_utf8);
        create_executable(&later);
        symlink(later.join("runner"), first.join("runner")).unwrap();

        let rejected = [
            Path::new(""),
            Path::new("relative"),
            &blocked,
            &directory,
            &dangling,
            &non_utf8,
        ];
        let path = std::env::join_paths(rejected).unwrap();
        assert_eq!(resolve_terminal_executable("runner", &path), None);

        let lexical_first = first.join("../first");
        let path = std::env::join_paths(
            rejected
                .into_iter()
                .chain([lexical_first.as_path(), &later]),
        )
        .unwrap();
        assert_eq!(
            resolve_terminal_executable("runner", &path).as_deref(),
            lexical_first.join("runner").to_str()
        );
    }

    #[cfg(windows)]
    #[test]
    fn defaults_to_exe_only_for_an_extensionless_name() {
        let root = tempfile::tempdir().unwrap();
        let path = std::env::join_paths([root.path()]).unwrap();
        for name in ["runner", "runner.bat", "runner.cmd"] {
            std::fs::write(root.path().join(name), b"").unwrap();
        }
        assert_eq!(resolve_terminal_executable("runner", &path), None);
        assert_eq!(
            resolve_terminal_executable("runner.cmd", &path).as_deref(),
            root.path().join("runner.cmd").to_str()
        );

        std::fs::write(root.path().join("runner.exe"), b"").unwrap();
        assert_eq!(
            resolve_terminal_executable("runner", &path).as_deref(),
            root.path().join("runner.exe").to_str()
        );
    }
}
