//! Service-local designations for the Owner Git registry.
//!
//! On Linux, a root-managed `/etc/ferroloop/registry-sources.toml` file binds each
//! `[[source]]` record's unique `id` to the canonical Hub `store` path. The
//! transport reader validates the selected endpoint, branch and bootstrap
//! commit before use. This file only designates credential paths. A source can
//! explicitly authorize a store format raise with `raise_format = true`.

use std::collections::HashSet;
use std::path::{Path, PathBuf};

use serde::Deserialize;

const MAX_SOURCES: usize = 32;

pub(crate) struct OwnerGitRegistryConfig(Catalog);

pub(crate) struct OwnerGitRegistryDesignation<'a>(&'a SourceRecord);

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Catalog {
    source: Vec<SourceRecord>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct SourceRecord {
    id: String,
    store: PathBuf,
    endpoint: String,
    branch_ref: String,
    known_hosts: PathBuf,
    deploy_key: PathBuf,
    bootstrap_oid: String,
    #[serde(default)]
    raise_format: bool,
}

impl<'a> OwnerGitRegistryDesignation<'a> {
    pub(crate) fn endpoint(&self) -> &'a str {
        &self.0.endpoint
    }

    pub(crate) fn branch_ref(&self) -> &'a str {
        &self.0.branch_ref
    }

    pub(crate) fn known_hosts(&self) -> &'a Path {
        &self.0.known_hosts
    }

    pub(crate) fn deploy_key(&self) -> &'a Path {
        &self.0.deploy_key
    }

    pub(crate) fn bootstrap_oid(&self) -> &'a str {
        &self.0.bootstrap_oid
    }

    pub(crate) fn raise_format(&self) -> bool {
        self.0.raise_format
    }
}

impl OwnerGitRegistryConfig {
    fn parse(text: &str) -> Result<Self, OwnerGitRegistryConfigError> {
        use OwnerGitRegistryConfigError::InvalidContents;

        // TOML errors can quote inputs. Keep only a fixed diagnostic.
        let catalog: Catalog = toml::from_str(text).map_err(|_| InvalidContents)?;
        if catalog.source.is_empty() || catalog.source.len() > MAX_SOURCES {
            return Err(InvalidContents);
        }
        let mut ids = HashSet::with_capacity(catalog.source.len());
        for source in &catalog.source {
            if !valid_id(&source.id)
                || !ids.insert(source.id.as_str())
                || !exact_absolute_path(&source.store)
                || !exact_absolute_path(&source.known_hosts)
                || !exact_absolute_path(&source.deploy_key)
                || [&source.endpoint, &source.branch_ref, &source.bootstrap_oid]
                    .iter()
                    .any(|field| field.trim().is_empty())
            {
                return Err(InvalidContents);
            }
        }
        Ok(Self(catalog))
    }

    /// Match the supplied source ID and the canonical path of the Hub's actual store.
    pub(crate) fn source(
        &self,
        id: &str,
        canonical_store: &Path,
    ) -> Option<OwnerGitRegistryDesignation<'_>> {
        self.0
            .source
            .iter()
            .find(|source| {
                source.id == id && source.store.as_os_str() == canonical_store.as_os_str()
            })
            .map(OwnerGitRegistryDesignation)
    }
}

fn valid_id(id: &str) -> bool {
    let alphanumeric = |byte: u8| byte.is_ascii_lowercase() || byte.is_ascii_digit();
    let mut bytes = id.bytes();
    id.len() <= 64
        && bytes.next().is_some_and(alphanumeric)
        && bytes.all(|byte| alphanumeric(byte) || byte == b'-')
}

fn exact_absolute_path(path: &Path) -> bool {
    path.to_str()
        .and_then(|text| text.strip_prefix('/'))
        .is_some_and(|rest| {
            rest.split('/').all(|component| {
                !matches!(component, "" | "." | "..") && !component.chars().any(char::is_control)
            })
        })
}

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(crate) enum OwnerGitRegistryConfigError {
    #[error("cannot securely open the Owner Git registry designation file")]
    UnsafeLocation,
    #[error("invalid Owner Git registry designation file")]
    InvalidContents,
}

/// Read the fixed, administrator-managed catalog. A missing catalog disables the source.
pub(crate) fn load() -> Result<Option<OwnerGitRegistryConfig>, OwnerGitRegistryConfigError> {
    #[cfg(target_os = "linux")]
    {
        linux::load()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Ok(None)
    }
}

#[cfg(target_os = "linux")]
mod linux {
    use std::ffi::CStr;
    use std::fs::{File, Metadata};
    use std::io::{self, Read as _};
    use std::os::fd::{AsRawFd as _, FromRawFd as _};
    use std::os::unix::fs::{MetadataExt as _, OpenOptionsExt as _};

    use super::{OwnerGitRegistryConfig, OwnerGitRegistryConfigError};
    use OwnerGitRegistryConfigError::{InvalidContents, UnsafeLocation};

    const MAX_CONFIG_BYTES: u64 = 64 * 1024;
    const DIRECTORY_FLAGS: i32 = libc::O_PATH | libc::O_DIRECTORY;

    pub(super) fn load() -> Result<Option<OwnerGitRegistryConfig>, OwnerGitRegistryConfigError> {
        let root = File::options()
            .read(true)
            .custom_flags(DIRECTORY_FLAGS | libc::O_NOFOLLOW)
            .open("/")
            .map_err(|_| UnsafeLocation)?;
        load_from_root(root, 0)
    }

    // Keep each checked directory open as the anchor for the next lookup. The file is
    // also checked and read through a single descriptor.
    fn load_from_root(
        mut dir: File,
        trusted_uid: u32,
    ) -> Result<Option<OwnerGitRegistryConfig>, OwnerGitRegistryConfigError> {
        trusted_metadata(&dir, trusted_uid)?;
        for name in [c"etc", c"ferroloop"] {
            let Some(child) = open_if_present(&dir, name, DIRECTORY_FLAGS)? else {
                return Ok(None);
            };
            trusted_metadata(&child, trusted_uid)?;
            dir = child;
        }
        let Some(file) = open_if_present(
            &dir,
            c"registry-sources.toml",
            libc::O_RDONLY | libc::O_NONBLOCK,
        )?
        else {
            return Ok(None);
        };
        let metadata = trusted_metadata(&file, trusted_uid)?;
        if !metadata.is_file() {
            return Err(UnsafeLocation);
        }
        if metadata.len() > MAX_CONFIG_BYTES {
            return Err(InvalidContents);
        }
        let mut bytes = Vec::new();
        file.take(MAX_CONFIG_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(|_| UnsafeLocation)?;
        if bytes.len() as u64 > MAX_CONFIG_BYTES {
            return Err(InvalidContents);
        }
        let text = str::from_utf8(&bytes).map_err(|_| InvalidContents)?;
        OwnerGitRegistryConfig::parse(text).map(Some)
    }

    fn open_if_present(
        dir: &File,
        name: &CStr,
        flags: i32,
    ) -> Result<Option<File>, OwnerGitRegistryConfigError> {
        // SAFETY: name is NUL-terminated and dir owns a live descriptor for the call.
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                flags | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd >= 0 {
            // SAFETY: a successful openat returned a new descriptor owned by this call.
            return Ok(Some(unsafe { File::from_raw_fd(fd) }));
        }
        match io::Error::last_os_error().kind() {
            io::ErrorKind::NotFound => Ok(None),
            _ => Err(UnsafeLocation),
        }
    }

    fn trusted_metadata(
        file: &File,
        trusted_uid: u32,
    ) -> Result<Metadata, OwnerGitRegistryConfigError> {
        let metadata = file.metadata().map_err(|_| UnsafeLocation)?;
        if metadata.uid() != trusted_uid || metadata.mode() & 0o022 != 0 {
            return Err(UnsafeLocation);
        }
        Ok(metadata)
    }

    #[cfg(test)]
    mod tests {
        use std::fs;
        use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
        use std::path::Path;

        use super::*;

        const CONFIG_DIR: &str = "etc/ferroloop";
        const CONFIG_FILE: &str = "etc/ferroloop/registry-sources.toml";
        const STORE: &str = "/var/lib/Ferro Loop/workspace.fls";
        const CONFIG: &str = r#"
[[source]]
id = "primary-2"
store = "/var/lib/Ferro Loop/workspace.fls"
endpoint = "ssh://git@code.example/repo.git"
branch_ref = "refs/heads/topology"
bootstrap_oid = "0123456789abcdef0123456789abcdef01234567"
known_hosts = "/run/credentials/ferroloop.service/registry-known-hosts"
deploy_key = "/run/credentials/ferroloop.service/registry-deploy-key"
"#;

        fn fixture_root() -> tempfile::TempDir {
            tempfile::Builder::new()
                .permissions(fs::Permissions::from_mode(0o700))
                .tempdir()
                .unwrap()
        }

        fn write_config(root: &Path, config: impl AsRef<[u8]>) {
            fs::create_dir_all(root.join(CONFIG_DIR)).unwrap();
            set_mode(&root.join("etc"), 0o755);
            set_mode(&root.join(CONFIG_DIR), 0o755);
            fs::write(root.join(CONFIG_FILE), config).unwrap();
            set_mode(&root.join(CONFIG_FILE), 0o644);
        }

        fn set_mode(path: &Path, mode: u32) {
            fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
        }

        fn load_fixture(
            root: &Path,
        ) -> Result<Option<OwnerGitRegistryConfig>, OwnerGitRegistryConfigError> {
            let root = File::open(root).unwrap();
            let uid = root.metadata().unwrap().uid();
            load_from_root(root, uid)
        }

        #[test]
        fn loads_a_designation_only_for_the_exact_store_and_id() {
            let root = fixture_root();
            write_config(root.path(), CONFIG);

            let config = load_fixture(root.path()).unwrap().unwrap();
            let source = config.source("primary-2", Path::new(STORE)).unwrap();
            assert_eq!(source.endpoint(), "ssh://git@code.example/repo.git");
            assert_eq!(source.branch_ref(), "refs/heads/topology");
            assert_eq!(
                source.bootstrap_oid(),
                "0123456789abcdef0123456789abcdef01234567"
            );
            assert_eq!(
                source.known_hosts(),
                Path::new("/run/credentials/ferroloop.service/registry-known-hosts")
            );
            assert_eq!(
                source.deploy_key(),
                Path::new("/run/credentials/ferroloop.service/registry-deploy-key")
            );
            assert!(!source.raise_format());
            assert!(config.source("PRIMARY-2", Path::new(STORE)).is_none());
            assert!(
                config
                    .source("primary-2", Path::new("/var/lib/elsewhere/workspace.fls"))
                    .is_none()
            );
            assert!(
                config
                    .source("primary-2", Path::new("/var/lib//Ferro Loop/workspace.fls"))
                    .is_none()
            );
        }

        #[test]
        fn an_absent_designation_is_disabled() {
            let root = fixture_root();
            write_config(root.path(), CONFIG);
            fs::remove_file(root.path().join(CONFIG_FILE)).unwrap();
            assert!(load_fixture(root.path()).unwrap().is_none());
            fs::remove_dir(root.path().join(CONFIG_DIR)).unwrap();
            assert!(load_fixture(root.path()).unwrap().is_none());
            fs::remove_dir(root.path().join("etc")).unwrap();
            assert!(load_fixture(root.path()).unwrap().is_none());
        }

        #[test]
        fn store_format_raise_requires_explicit_consent() {
            let root = fixture_root();
            for consent in [false, true] {
                write_config(root.path(), format!("{CONFIG}raise_format = {consent}\n"));
                let config = load_fixture(root.path()).unwrap().unwrap();
                let source = config.source("primary-2", Path::new(STORE)).unwrap();
                assert_eq!(source.raise_format(), consent);
            }
            write_config(root.path(), format!("{CONFIG}raise_format = \"true\"\n"));
            assert!(matches!(load_fixture(root.path()), Err(InvalidContents)));
        }

        #[test]
        fn rejects_unsafe_permissions_and_ownership() {
            let root = fixture_root();
            for (relative, mode) in [("etc", 0o775), (CONFIG_DIR, 0o757), (CONFIG_FILE, 0o664)] {
                write_config(root.path(), CONFIG);
                set_mode(&root.path().join(relative), mode);
                assert!(matches!(load_fixture(root.path()), Err(UnsafeLocation)));
            }
            write_config(root.path(), CONFIG);
            set_mode(root.path(), 0o772);
            assert!(matches!(load_fixture(root.path()), Err(UnsafeLocation)));
            set_mode(root.path(), 0o700);
            let root_file = File::open(root.path()).unwrap();
            let wrong_uid = root_file.metadata().unwrap().uid().wrapping_add(1);
            assert!(matches!(
                load_from_root(root_file, wrong_uid),
                Err(UnsafeLocation)
            ));
        }

        #[test]
        fn rejects_directory_and_file_symlinks() {
            for relative in ["etc", CONFIG_DIR, CONFIG_FILE] {
                let root = fixture_root();
                write_config(root.path(), CONFIG);
                let original = root.path().join(relative);
                let moved = original.with_extension("original");
                fs::rename(&original, &moved).unwrap();
                symlink(moved, original).unwrap();
                assert!(matches!(load_fixture(root.path()), Err(UnsafeLocation)));
            }
            let root = fixture_root();
            write_config(root.path(), CONFIG);
            let path = root.path().join(CONFIG_FILE);
            fs::remove_file(&path).unwrap();
            symlink(root.path().join("absent"), path).unwrap();
            assert!(matches!(load_fixture(root.path()), Err(UnsafeLocation)));
        }

        #[test]
        fn rejects_malformed_duplicate_and_noncanonical_records() {
            let root = fixture_root();
            for config in [
                String::new(),
                "source = []".to_owned(),
                "version = 1\n".to_owned() + CONFIG,
                CONFIG.to_owned() + "extra = \"secret-marker\"\n",
                CONFIG.to_owned() + CONFIG,
                CONFIG.replace("primary-2", "../primary"),
                CONFIG.replace("code.example/repo.git", "secret-marker\"oops"),
                CONFIG.replace(STORE, "/var/lib/../lib/workspace.fls"),
                CONFIG.replace(STORE, "/var/lib//workspace.fls"),
                CONFIG.replace(STORE, "/var/lib/workspace.fls/"),
                CONFIG.replace(STORE, "workspace.fls"),
                CONFIG.replace("/run/credentials", "run/credentials"),
                CONFIG.replace("refs/heads/topology", " "),
            ] {
                write_config(root.path(), config);
                let Err(error) = load_fixture(root.path()) else {
                    panic!("invalid designation was accepted");
                };
                assert_eq!(error, InvalidContents);
                assert!(!error.to_string().contains("secret-marker"));
                assert!(!format!("{error:?}").contains("secret-marker"));
            }
        }

        #[test]
        fn rejects_large_and_non_utf8_files() {
            let root = fixture_root();
            let mut config = CONFIG.as_bytes().to_vec();
            config.resize(65_536, b'#');
            write_config(root.path(), &config);
            assert!(load_fixture(root.path()).unwrap().is_some());
            config.push(b'#');
            write_config(root.path(), config);
            assert!(matches!(load_fixture(root.path()), Err(InvalidContents)));
            write_config(root.path(), [0xff, 0xfe]);
            assert!(matches!(load_fixture(root.path()), Err(InvalidContents)));
        }

        #[test]
        fn bounds_the_source_count() {
            let root = fixture_root();
            let mut config = String::new();
            for i in 0..32 {
                config.push_str(&CONFIG.replace("primary-2", &format!("source-{i}")));
            }
            write_config(root.path(), &config);
            assert!(load_fixture(root.path()).unwrap().is_some());
            config.push_str(CONFIG);
            write_config(root.path(), &config);
            assert!(matches!(load_fixture(root.path()), Err(InvalidContents)));
        }

        #[test]
        fn rejects_a_directory_in_place_of_the_file() {
            let root = fixture_root();
            write_config(root.path(), CONFIG);
            let path = root.path().join(CONFIG_FILE);
            fs::remove_file(&path).unwrap();
            fs::create_dir(path).unwrap();
            assert!(matches!(load_fixture(root.path()), Err(UnsafeLocation)));
        }
    }
}
