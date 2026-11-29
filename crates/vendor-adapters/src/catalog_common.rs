//! Helpers that the vendor `Catalog` implementations share (#635, FerroHost phase 2): the
//! permission postures a vendor's compiler accepts, and reading a vendor cache file under
//! [`CatalogContext::home`].

use std::fs::{File, Metadata, OpenOptions};
use std::io::{ErrorKind, Read};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use fl_core::permissions::{Posture, Transport, Vendor, VendorFacts, compile_posture};
use fl_core::vendor_adapter::{
    CatalogContext, CatalogSource, EffortOption, MAX_JSON_SAFE_INTEGER, PermissionModeOption,
    Provenance, VendorAdapterError,
};

/// The largest vendor cache file a catalog reads: 1 MiB, the Hub discovery's
/// `MODEL_FILE_MAX_BYTES` (`crates/hub/src/discovery.rs`), so a cache that discovery cannot read
/// is not served by the catalog either. A bigger file is an error, so a damaged or hostile file
/// cannot make the Hub hold a large buffer.
pub(crate) const MAX_CACHE_FILE_BYTES: u64 = 1024 * 1024;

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
/// * `Ok(None)` when the context has no home, the home directory, the file or a directory on its
///   path does not exist, or a parent of the file is not a directory (for example `~/.grok` is a regular file),
///   as the Hub's discovery falls back to its default list in those cases.
/// * `Err(Transport)` when the deadline has passed or the file cannot be read.
/// * `Err(InvalidConfig)` when the path is refused by the link policy below, is not a regular
///   file, or is larger than [`MAX_CACHE_FILE_BYTES`].
///
/// **Link policy** (the Doctor's for user-owned files, `FinalLink::Refuse` in `doctor.rs`):
///
/// * A symbolic link as the FINAL path component is never followed, whatever it points at (a
///   file, a directory, a device, a FIFO or nothing). The open uses `O_NOFOLLOW`, so a link
///   swapped in after the `lstat` check is refused too (`ELOOP`).
/// * Directories on the path may be links, but the directory that holds the file must resolve
///   (canonically) to a place under the canonical home directory. So `~/.grok` linked to another
///   directory in the home is read, and `~/.grok` linked outside the home is refused.
///
/// **Check, then open.** The directory is checked by canonicalization, and the file is then opened
/// by its full path (the resolved directory joined with the file name) with `O_NOFOLLOW`. The two
/// steps are not atomic: a process running as the same user can swap a directory on that path
/// between them. This is accepted (no `openat` on the checked directory handle), because that user
/// can already write the cache file itself.
///
/// The file is opened with `O_NONBLOCK` and checked twice (by `lstat` before the open, and by
/// `fstat` on the open handle), so a FIFO or device is never waited on or read; at most
/// [`MAX_CACHE_FILE_BYTES`] + 1 bytes are read.
///
/// `rel_path` must be lexically under the home directory: relative, with no `..` and no root
/// or prefix components; the caller passes a constant. Error messages are fixed text that names
/// `rel_path` and an I/O error kind, never the home directory or file contents.
pub(crate) fn read_cache_file(
    cx: &CatalogContext<'_>,
    vendor: &str,
    rel_path: &str,
) -> Result<Option<(Vec<u8>, Metadata)>, VendorAdapterError> {
    let rel = Path::new(rel_path);
    let invalid = |reason: String| VendorAdapterError::InvalidConfig {
        vendor: vendor.to_owned(),
        reason,
    };
    let transport = |reason: String| VendorAdapterError::Transport {
        vendor: vendor.to_owned(),
        reason,
    };
    if !rel
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
    {
        return Err(invalid(format!(
            "cache path `{rel_path}` is not inside the home directory"
        )));
    }
    let Some(home) = cx.home else {
        return Ok(None);
    };
    if cx.remaining().is_zero() {
        return Err(transport(format!(
            "the catalog deadline passed before reading `~/{rel_path}`"
        )));
    }
    let result = resolve_under_home(home, rel).and_then(|path| match path {
        Some(path) => read_regular_capped(&path, MAX_CACHE_FILE_BYTES, open_nofollow_nonblocking),
        None => Ok(None),
    });
    match result {
        Ok(found) => Ok(found),
        Err(CacheFileProblem::FinalLink) => Err(invalid(format!(
            "`~/{rel_path}` is a symbolic link; vendor cache links are not followed"
        ))),
        Err(CacheFileProblem::OutsideHome) => Err(invalid(format!(
            "the directory of `~/{rel_path}` resolves outside the home directory"
        ))),
        Err(CacheFileProblem::NotRegular) => {
            Err(invalid(format!("`~/{rel_path}` is not a regular file")))
        }
        Err(CacheFileProblem::TooLarge) => Err(invalid(format!(
            "`~/{rel_path}` is larger than {MAX_CACHE_FILE_BYTES} bytes"
        ))),
        Err(CacheFileProblem::Io(kind)) => {
            Err(transport(format!("cannot read `~/{rel_path}`: {kind}")))
        }
    }
}

/// Why a cache file was not read. Carries no path and no file content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CacheFileProblem {
    /// The final path component is a symbolic link.
    FinalLink,
    /// The directory that holds the file resolves outside the home directory.
    OutsideHome,
    /// Not a regular file (a directory, FIFO, device or socket).
    NotRegular,
    /// Larger than the limit.
    TooLarge,
    Io(ErrorKind),
}

/// A missing path, or a parent that is not a directory: the cache is absent. ENOTDIR counts as
/// missing; Windows reports that case as ERROR_PATH_NOT_FOUND, which is already `NotFound`.
fn is_missing(kind: ErrorKind) -> bool {
    matches!(kind, ErrorKind::NotFound | ErrorKind::NotADirectory)
}

/// `home/rel` with its parent directory resolved, or `None` when the home directory or the parent
/// does not exist. The parent must resolve under the canonical `home`. The returned path is only
/// checked here: the caller opens it by path later, so a same-user swap in between is possible
/// (see [`read_cache_file`]).
fn resolve_under_home(home: &Path, rel: &Path) -> Result<Option<PathBuf>, CacheFileProblem> {
    let (Some(parent), Some(name)) = (rel.parent(), rel.file_name()) else {
        return Err(CacheFileProblem::NotRegular);
    };
    let home = match home.canonicalize() {
        Ok(home) => home,
        Err(error) if is_missing(error.kind()) => return Ok(None),
        Err(error) => return Err(CacheFileProblem::Io(error.kind())),
    };
    let dir = match home.join(parent).canonicalize() {
        Ok(dir) => dir,
        Err(error) if is_missing(error.kind()) => return Ok(None),
        Err(error) => return Err(CacheFileProblem::Io(error.kind())),
    };
    if !dir.starts_with(&home) {
        return Err(CacheFileProblem::OutsideHome);
    }
    Ok(Some(dir.join(name)))
}

/// Read the regular file at `path`, at most `max` bytes, without following a final link.
///
/// The `lstat` pre-check runs before `open` is called, so a FIFO, device, directory, link or
/// oversized file is refused without opening it. `open` is the real opener in production
/// ([`open_nofollow_nonblocking`]); tests pass others to check this step on its own.
fn read_regular_capped(
    path: &Path,
    max: u64,
    open: impl FnOnce(&Path) -> std::io::Result<File>,
) -> Result<Option<(Vec<u8>, Metadata)>, CacheFileProblem> {
    let listed = match path.symlink_metadata() {
        Ok(meta) => meta,
        Err(error) if is_missing(error.kind()) => return Ok(None),
        Err(error) => return Err(CacheFileProblem::Io(error.kind())),
    };
    if listed.file_type().is_symlink() {
        return Err(CacheFileProblem::FinalLink);
    }
    if !listed.is_file() {
        return Err(CacheFileProblem::NotRegular);
    }
    if listed.len() > max {
        return Err(CacheFileProblem::TooLarge);
    }
    let file = match open(path) {
        Ok(file) => file,
        // Removed between the check and the open.
        Err(error) if is_missing(error.kind()) => return Ok(None),
        Err(error) if is_link_refusal(&error) => return Err(CacheFileProblem::FinalLink),
        Err(error) => return Err(CacheFileProblem::Io(error.kind())),
    };
    let meta = check_opened(&file, max)?;
    let bytes = read_capped(file, max)?;
    Ok(Some((bytes, meta)))
}

/// `open(2)` with `O_NOFOLLOW` reports a final symbolic link as `ELOOP`.
fn is_link_refusal(error: &std::io::Error) -> bool {
    #[cfg(unix)]
    {
        error.raw_os_error() == Some(libc::ELOOP)
    }
    #[cfg(not(unix))]
    {
        let _ = error;
        false
    }
}

/// The open handle's own metadata (`fstat`), which closes the race with a path swapped after
/// the `lstat` pre-check: the handle must be a regular file of at most `max` bytes.
fn check_opened(file: &File, max: u64) -> Result<Metadata, CacheFileProblem> {
    let meta = file
        .metadata()
        .map_err(|error| CacheFileProblem::Io(error.kind()))?;
    if !meta.is_file() {
        return Err(CacheFileProblem::NotRegular);
    }
    if meta.len() > max {
        return Err(CacheFileProblem::TooLarge);
    }
    Ok(meta)
}

/// Read at most `max + 1` bytes from `reader`; more than `max` is [`CacheFileProblem::TooLarge`].
/// The bound holds even when the file grows after the size checks.
fn read_capped(reader: impl Read, max: u64) -> Result<Vec<u8>, CacheFileProblem> {
    let mut bytes = Vec::new();
    reader
        .take(max.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| CacheFileProblem::Io(error.kind()))?;
    if bytes.len() as u64 > max {
        return Err(CacheFileProblem::TooLarge);
    }
    Ok(bytes)
}

/// Open for reading without waiting on a FIFO (`O_NONBLOCK`) and without following a final
/// symbolic link (`O_NOFOLLOW`), in case the path changed after the `lstat` check.
fn open_nofollow_nonblocking(path: &Path) -> std::io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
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

    /// A home directory that does not exist reads as no cache (the built-in list), as it did
    /// before the home was canonicalized, not as a transport error.
    #[test]
    fn read_cache_file_with_a_missing_home_is_none() {
        let root = tempfile::tempdir().unwrap();
        let far = Instant::now() + Duration::from_secs(60);
        for home in [root.path().join("gone"), root.path().join("gone/deeper")] {
            let cx = CatalogContext::new(Some(&home), &no_env, far);
            assert!(
                read_cache_file(&cx, "x", ".x/cache.json")
                    .unwrap()
                    .is_none(),
                "{home:?}"
            );
        }
        // A home path whose parent is a regular file is missing too (ENOTDIR).
        let file = root.path().join("plain");
        std::fs::write(&file, b"").unwrap();
        let home = file.join("home");
        let cx = CatalogContext::new(Some(&home), &no_env, far);
        assert!(
            read_cache_file(&cx, "x", ".x/cache.json")
                .unwrap()
                .is_none()
        );
    }

    #[cfg(unix)]
    fn cx_in(home: &Path) -> CatalogContext<'_> {
        CatalogContext::new(
            Some(home),
            &no_env,
            Instant::now() + Duration::from_secs(60),
        )
    }

    #[cfg(unix)]
    fn reason(error: VendorAdapterError) -> String {
        match error {
            VendorAdapterError::InvalidConfig { reason, .. }
            | VendorAdapterError::Transport { reason, .. } => reason,
            other => panic!("unexpected error {other:?}"),
        }
    }

    #[cfg(unix)]
    fn make_fifo(path: &Path) {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `path` is a valid NUL-terminated C string for the duration of the call.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    }

    /// Run `call` on a thread and fail (not hang) when it does not return in 5 seconds. On a
    /// timeout, `fifo` is opened for writing first, so a reader blocked on it can exit.
    #[cfg(unix)]
    fn returns_promptly<T: Send + 'static>(
        fifo: &Path,
        call: impl FnOnce() -> T + Send + 'static,
    ) -> T {
        use std::sync::mpsc;
        let (sender, receiver) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = sender.send(call());
        });
        match receiver.recv_timeout(Duration::from_secs(5)) {
            Ok(result) => result,
            Err(_) => {
                let _ = OpenOptions::new().write(true).open(fifo);
                panic!("reading the cache path waited on a FIFO");
            }
        }
    }

    /// A FIFO at the cache path is refused at once, not waited on.
    #[cfg(unix)]
    #[test]
    fn read_cache_file_refuses_a_fifo_without_waiting() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir(home.path().join(".x")).unwrap();
        let fifo = home.path().join(".x/cache.json");
        make_fifo(&fifo);
        let root = home.path().to_owned();
        let result = returns_promptly(&fifo, move || {
            read_cache_file(&cx_in(&root), "x", ".x/cache.json").map_err(reason)
        });
        assert_eq!(
            result.unwrap_err(),
            "`~/.x/cache.json` is not a regular file"
        );
    }

    /// The open step on its own (past the `lstat` pre-check, as when a FIFO is swapped in after
    /// it): `O_NONBLOCK` keeps the open from waiting for a writer, and the `fstat` check refuses
    /// the handle. Without `O_NONBLOCK` this times out; without the `fstat` type check it reads
    /// the FIFO as an empty file.
    #[cfg(unix)]
    #[test]
    fn open_and_fstat_refuse_a_fifo_without_waiting() {
        let root = tempfile::tempdir().unwrap();
        let fifo = root.path().join("cache.json");
        make_fifo(&fifo);
        let opened = fifo.clone();
        let result = returns_promptly(&fifo, move || {
            let file =
                open_nofollow_nonblocking(&opened).map_err(|e| CacheFileProblem::Io(e.kind()))?;
            check_opened(&file, MAX_CACHE_FILE_BYTES).map(|_| ())
        });
        assert_eq!(result, Err(CacheFileProblem::NotRegular));

        // The same check runs in the reader: an opener that hands back the FIFO in place of the
        // checked regular file is refused.
        let regular = root.path().join("regular.json");
        std::fs::write(&regular, b"{}").unwrap();
        let swapped = fifo.clone();
        let result = returns_promptly(&fifo, move || {
            read_regular_capped(&regular, MAX_CACHE_FILE_BYTES, |_| {
                open_nofollow_nonblocking(&swapped)
            })
            .map(|found| found.is_some())
        });
        assert_eq!(result, Err(CacheFileProblem::NotRegular));
    }

    /// The `lstat` pre-check on its own: a FIFO, a directory or an oversized file is refused
    /// before the opener is ever called (here an opener that would fail the test).
    #[cfg(unix)]
    #[test]
    fn precheck_refuses_before_opening() {
        let root = tempfile::tempdir().unwrap();
        let fifo = root.path().join("fifo");
        make_fifo(&fifo);
        let never = |_: &Path| -> std::io::Result<File> { panic!("the pre-check let this open") };
        assert_eq!(
            read_regular_capped(&fifo, 16, never).map(|f| f.is_some()),
            Err(CacheFileProblem::NotRegular)
        );
        assert_eq!(
            read_regular_capped(root.path(), 16, never).map(|f| f.is_some()),
            Err(CacheFileProblem::NotRegular)
        );
        let big = root.path().join("big");
        std::fs::write(&big, [b' '; 17]).unwrap();
        assert_eq!(
            read_regular_capped(&big, 16, never).map(|f| f.is_some()),
            Err(CacheFileProblem::TooLarge)
        );
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&big, &link).unwrap();
        assert_eq!(
            read_regular_capped(&link, 16, never).map(|f| f.is_some()),
            Err(CacheFileProblem::FinalLink)
        );
        // At the limit, the file is opened and read.
        std::fs::write(&big, [b' '; 16]).unwrap();
        let (bytes, _) = read_regular_capped(&big, 16, open_nofollow_nonblocking)
            .unwrap()
            .unwrap();
        assert_eq!(bytes.len(), 16);
    }

    /// The `fstat` size check on its own, and in the reader when the opened handle is not the
    /// file that the pre-check saw.
    #[test]
    fn fstat_refuses_an_oversized_handle() {
        let root = tempfile::tempdir().unwrap();
        let small = root.path().join("small");
        std::fs::write(&small, [b' '; 4]).unwrap();
        let big = root.path().join("big");
        std::fs::write(&big, [b' '; 17]).unwrap();
        let handle = File::open(&big).unwrap();
        assert_eq!(
            check_opened(&handle, 16).err(),
            Some(CacheFileProblem::TooLarge)
        );
        assert!(check_opened(&handle, 17).is_ok());
        assert_eq!(
            read_regular_capped(&small, 16, |_| File::open(&big)).map(|f| f.is_some()),
            Err(CacheFileProblem::TooLarge)
        );
    }

    /// A reader that counts the bytes it serves.
    struct Counting {
        left: usize,
        served: usize,
    }

    impl Read for Counting {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = buf.len().min(self.left);
            buf[..n].fill(b' ');
            self.left -= n;
            self.served += n;
            Ok(n)
        }
    }

    /// The read itself takes at most `max + 1` bytes, so a file that grows after the size
    /// checks is not read whole; more than `max` bytes is too large.
    #[test]
    fn read_capped_reads_at_most_one_byte_past_the_limit() {
        let mut source = Counting {
            left: 10_000,
            served: 0,
        };
        assert_eq!(
            read_capped(&mut source, 16),
            Err(CacheFileProblem::TooLarge)
        );
        assert!(source.served <= 17, "read {} bytes", source.served);
        let mut exact = Counting {
            left: 16,
            served: 0,
        };
        assert_eq!(read_capped(&mut exact, 16).unwrap().len(), 16);
        let mut over = Counting {
            left: 17,
            served: 0,
        };
        assert_eq!(read_capped(&mut over, 16), Err(CacheFileProblem::TooLarge));
    }

    /// The final path component is never followed: a link to a regular file, a directory, a
    /// device or nothing is refused with fixed text, and the open itself refuses a link that
    /// replaces a checked file (`O_NOFOLLOW`, `ELOOP`).
    #[cfg(unix)]
    #[test]
    fn read_cache_file_refuses_a_final_symlink() {
        use std::os::unix::fs::symlink;
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".x");
        std::fs::create_dir(&dir).unwrap();
        let target = dir.join("real.json");
        std::fs::write(&target, b"{}").unwrap();
        let link = dir.join("cache.json");
        let refused = "`~/.x/cache.json` is a symbolic link; vendor cache links are not followed";
        for pointee in [
            target.clone(),
            dir.clone(),
            "/dev/null".into(),
            "/dev/zero".into(),
            dir.join("missing.json"),
        ] {
            let _ = std::fs::remove_file(&link);
            symlink(&pointee, &link).unwrap();
            let error = read_cache_file(&cx_in(home.path()), "x", ".x/cache.json").unwrap_err();
            assert!(
                matches!(error, VendorAdapterError::InvalidConfig { .. }),
                "{pointee:?}: {error:?}"
            );
            assert_eq!(reason(error), refused, "{pointee:?}");
        }
        assert_eq!(
            read_regular_capped(&target, 16, |_| open_nofollow_nonblocking(&link))
                .map(|f| f.is_some()),
            Err(CacheFileProblem::FinalLink)
        );
    }

    /// A linked directory on the path is read when it resolves inside the home directory and
    /// refused when it resolves outside it.
    #[cfg(unix)]
    #[test]
    fn read_cache_file_follows_directory_links_only_inside_home() {
        use std::os::unix::fs::symlink;
        let home = tempfile::tempdir().unwrap();
        let inside = home.path().join("vendor-data");
        std::fs::create_dir(&inside).unwrap();
        std::fs::write(inside.join("cache.json"), b"{\"inside\":1}").unwrap();
        symlink(&inside, home.path().join(".x")).unwrap();
        let (bytes, _) = read_cache_file(&cx_in(home.path()), "x", ".x/cache.json")
            .unwrap()
            .unwrap();
        assert_eq!(bytes, b"{\"inside\":1}");

        let outside = tempfile::tempdir().unwrap();
        std::fs::write(outside.path().join("cache.json"), b"{\"outside\":1}").unwrap();
        symlink(outside.path(), home.path().join(".y")).unwrap();
        let error = read_cache_file(&cx_in(home.path()), "y", ".y/cache.json").unwrap_err();
        assert!(
            matches!(error, VendorAdapterError::InvalidConfig { .. }),
            "{error:?}"
        );
        assert_eq!(
            reason(error),
            "the directory of `~/.y/cache.json` resolves outside the home directory"
        );

        // A directory link whose target is missing reads as no cache.
        symlink(home.path().join("gone"), home.path().join(".z")).unwrap();
        assert!(
            read_cache_file(&cx_in(home.path()), "z", ".z/cache.json")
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
