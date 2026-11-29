//! Helpers that the vendor `Catalog` implementations share (#635, FerroHost phase 2): the
//! permission postures a vendor's compiler accepts, and reading a vendor cache file under
//! [`CatalogContext::home`].

use std::fs::{File, Metadata, OpenOptions};
use std::io::{ErrorKind, Read};
use std::path::{Component, Path};
use std::time::{Duration, UNIX_EPOCH};

use fl_core::permissions::{Posture, Transport, Vendor, VendorFacts, compile_posture};
use fl_core::vendor_adapter::{
    CatalogContext, CatalogSource, EffortOption, MAX_JSON_SAFE_INTEGER, PermissionModeOption,
    Provenance, VendorAdapterError,
};

/// The largest vendor cache file a catalog reads. A bigger file is an error, so a damaged or
/// hostile file cannot make the Hub hold a large buffer.
pub(crate) const MAX_CACHE_FILE_BYTES: u64 = 4 * 1024 * 1024;

/// Postures in the order FerroDeck's spin-up dialog lists them today.
const POSTURES_IN_DISPLAY_ORDER: [Posture; 5] = [
    Posture::Ask,
    Posture::AcceptEdits,
    Posture::Auto,
    Posture::Plan,
    Posture::Bypass,
];

/// The postures that `vendor`'s permission compiler accepts at launch, in display order, with
/// [`Posture::default`] marked as the default when the compiler accepts it.
///
/// Each posture is compiled as a launch compiles it (`compile_posture` with a PTY transport, no
/// proven facts and the vendor's default automatic approval), so the list never offers a posture
/// that a launch then refuses. Pure: no I/O.
pub(crate) fn permission_modes_for(vendor: Vendor) -> Vec<PermissionModeOption> {
    let facts = VendorFacts::new(Transport::Pty);
    POSTURES_IN_DISPLAY_ORDER
        .into_iter()
        .filter(|&posture| {
            compile_posture(vendor, &facts, posture, vendor.default_auto_approval()).is_ok()
        })
        .map(|posture| PermissionModeOption {
            posture,
            is_default: posture == Posture::default(),
        })
        .collect()
}

/// Effort options for `ids`, in order, with no labels: FerroDeck shows the id.
pub(crate) fn efforts(ids: &[&str]) -> Vec<EffortOption> {
    ids.iter()
        .map(|&id| EffortOption {
            id: id.to_owned(),
            label: None,
        })
        .collect()
}

/// Provenance of a list read from a vendor cache file: observed at the file's modification
/// time. A modification time that the catalog JSON cannot carry (before the Unix epoch, or past
/// the JSON millisecond limit) is left out, so the Hub ages the answer from its own call.
pub(crate) fn file_provenance(meta: &Metadata, max_age: Option<Duration>) -> Provenance {
    let observed_at = meta.modified().ok().filter(|time| {
        time.duration_since(UNIX_EPOCH)
            .is_ok_and(|since| since.as_millis() <= u128::from(MAX_JSON_SAFE_INTEGER))
    });
    Provenance {
        source: CatalogSource::Cache,
        observed_at,
        max_age,
    }
}

/// Read the vendor cache file at `rel_path` under [`CatalogContext::home`].
///
/// * `Ok(None)` when the context has no home, the file does not exist, or a parent of the file
///   is not a directory (for example `~/.grok` is a regular file), as the Hub's discovery
///   falls back to its default list in those cases.
/// * `Err(Transport)` when the deadline has passed or the file cannot be read.
/// * `Err(InvalidConfig)` when the path is not a regular file or is larger than
///   [`MAX_CACHE_FILE_BYTES`].
///
/// `rel_path` must be lexically under the home directory: relative, with no `..` and no root
/// or prefix components; the caller passes a constant. The check is lexical only: symlinks in
/// the path are followed, as the Hub's discovery does. Error messages name `rel_path`, never
/// the home directory.
pub(crate) fn read_cache_file(
    cx: &CatalogContext<'_>,
    vendor: &str,
    rel_path: &str,
) -> Result<Option<(Vec<u8>, Metadata)>, VendorAdapterError> {
    let rel = Path::new(rel_path);
    if !rel
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
    {
        return Err(VendorAdapterError::InvalidConfig {
            vendor: vendor.to_owned(),
            reason: format!("cache path `{rel_path}` is not inside the home directory"),
        });
    }
    let Some(home) = cx.home else {
        return Ok(None);
    };
    if cx.remaining().is_zero() {
        return Err(VendorAdapterError::Transport {
            vendor: vendor.to_owned(),
            reason: format!("the catalog deadline passed before reading `~/{rel_path}`"),
        });
    }
    let path = home.join(rel);
    let io_error = |error: std::io::Error| VendorAdapterError::Transport {
        vendor: vendor.to_owned(),
        reason: format!("cannot read `~/{rel_path}`: {error}"),
    };
    // Check the type before opening: opening a FIFO for reading would block.
    match std::fs::metadata(&path) {
        Ok(meta) if meta.is_file() => {}
        Ok(_) => {
            return Err(VendorAdapterError::InvalidConfig {
                vendor: vendor.to_owned(),
                reason: format!("`~/{rel_path}` is not a regular file"),
            });
        }
        // ENOTDIR (a parent is a regular file) counts as missing. Windows reports that case as
        // ERROR_PATH_NOT_FOUND, which is already `NotFound`.
        Err(error) if matches!(error.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => {
            return Ok(None);
        }
        Err(error) => return Err(io_error(error)),
    }
    let file = open_nonblocking(&path).map_err(io_error)?;
    let meta = file.metadata().map_err(io_error)?;
    let too_large = || VendorAdapterError::InvalidConfig {
        vendor: vendor.to_owned(),
        reason: format!("`~/{rel_path}` is larger than {MAX_CACHE_FILE_BYTES} bytes"),
    };
    if !meta.is_file() {
        return Err(VendorAdapterError::InvalidConfig {
            vendor: vendor.to_owned(),
            reason: format!("`~/{rel_path}` is not a regular file"),
        });
    }
    if meta.len() > MAX_CACHE_FILE_BYTES {
        return Err(too_large());
    }
    let mut bytes = Vec::new();
    file.take(MAX_CACHE_FILE_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(io_error)?;
    if bytes.len() as u64 > MAX_CACHE_FILE_BYTES {
        return Err(too_large());
    }
    Ok(Some((bytes, meta)))
}

/// Open for reading without blocking, in case the path became a FIFO after the type check.
fn open_nonblocking(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NONBLOCK);
    }
    options.open(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsString;
    use std::time::Instant;

    fn modes(vendor: Vendor) -> Vec<(&'static str, bool)> {
        permission_modes_for(vendor)
            .into_iter()
            .map(|mode| (mode.posture.as_str(), mode.is_default))
            .collect()
    }

    /// FerroDeck offers ask, accept-edits, auto (default), plan and bypass to every vendor
    /// today; the catalog drops the postures each vendor's compiler refuses at launch.
    #[test]
    fn permission_modes_are_the_ui_postures_that_compile() {
        let all = vec![
            ("ask", false),
            ("accept-edits", false),
            ("auto", true),
            ("plan", false),
            ("bypass", false),
        ];
        assert_eq!(modes(Vendor::Claude), all);
        assert_eq!(modes(Vendor::Grok), all);
        assert_eq!(
            modes(Vendor::Antigravity),
            [
                ("accept-edits", false),
                ("auto", true),
                ("plan", false),
                ("bypass", false)
            ]
        );
        assert_eq!(
            modes(Vendor::Codex),
            [
                ("accept-edits", false),
                ("auto", true),
                ("plan", false),
                ("bypass", false)
            ]
        );
        assert_eq!(
            modes(Vendor::Muse),
            [
                ("ask", false),
                ("accept-edits", false),
                ("auto", true),
                ("bypass", false)
            ]
        );
    }

    fn no_env(_: &str) -> Option<OsString> {
        None
    }

    #[test]
    fn read_cache_file_stays_under_home_and_reports_missing_files_as_none() {
        let home = tempfile::tempdir().unwrap();
        let far = Instant::now() + Duration::from_secs(60);
        let cx = CatalogContext::new(Some(home.path()), &no_env, far);
        assert!(
            read_cache_file(&cx, "x", ".x/cache.json")
                .unwrap()
                .is_none()
        );
        for escaping in ["../cache.json", "/etc/passwd", ".x/../../cache.json"] {
            assert!(matches!(
                read_cache_file(&cx, "x", escaping),
                Err(VendorAdapterError::InvalidConfig { .. })
            ));
        }
        let no_home = CatalogContext::new(None, &no_env, far);
        assert!(
            read_cache_file(&no_home, "x", ".x/cache.json")
                .unwrap()
                .is_none()
        );

        std::fs::create_dir_all(home.path().join(".x/cache.json")).unwrap();
        assert!(matches!(
            read_cache_file(&cx, "x", ".x/cache.json"),
            Err(VendorAdapterError::InvalidConfig { .. })
        ));
    }

    /// A parent that is a regular file (`~/.y` is a file, not a directory) reads as a missing
    /// cache, as the Hub's discovery treats it.
    #[test]
    fn read_cache_file_under_a_regular_file_is_none() {
        let home = tempfile::tempdir().unwrap();
        std::fs::write(home.path().join(".y"), b"not a directory").unwrap();
        let far = Instant::now() + Duration::from_secs(60);
        let cx = CatalogContext::new(Some(home.path()), &no_env, far);
        assert!(
            read_cache_file(&cx, "y", ".y/cache.json")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn file_provenance_uses_the_modification_time() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("f");
        let file = File::create(&path).unwrap();
        let at = UNIX_EPOCH + Duration::from_secs(1_800_000_000);
        file.set_modified(at).unwrap();
        let provenance = file_provenance(&file.metadata().unwrap(), None);
        assert_eq!(provenance.source, CatalogSource::Cache);
        assert_eq!(provenance.observed_at, Some(at));
        assert_eq!(provenance.max_age, None);
    }
}
