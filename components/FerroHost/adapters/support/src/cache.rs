//! Bounded reads and provenance for a vendor's model cache.

use std::collections::BinaryHeap;
use std::fs::{self, File, Metadata};
use std::io::{ErrorKind, Read};
use std::path::{Component, Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use ferrohost_contracts::{
    CatalogContext, CatalogSource, MAX_JSON_SAFE_INTEGER, Provenance, VendorAdapterError,
};

use crate::settings::{FinalLink, open_file};

/// The model-cache file bound shared with FerroLoop discovery.
pub const MAX_CACHE_FILE_BYTES: u64 = 1024 * 1024;

/// Provenance of a list read from a vendor cache file: observed at the file's modification
/// time. A modification time that the catalog JSON cannot carry (before the Unix epoch, or past
/// the JSON millisecond limit) is left out, so the Hub ages the answer from its own call.
pub fn file_provenance(meta: &Metadata, max_age: Option<Duration>) -> Provenance {
    cache_provenance(meta.modified().ok(), max_age)
}

/// Provenance of a list read from vendor cache files, observed at `observed_at`. A time that the
/// catalog JSON cannot carry (before the Unix epoch, or past the JSON millisecond limit) is left
/// out, as in [`file_provenance`].
pub fn cache_provenance(observed_at: Option<SystemTime>, max_age: Option<Duration>) -> Provenance {
    let observed_at = observed_at.filter(|time| {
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
/// **Link policy** (the same final-link rule as [`FinalLink::Refuse`] for user-owned settings):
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
pub fn read_cache_file(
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
        Some(path) => read_regular_within(&path, MAX_CACHE_FILE_BYTES, MAX_CACHE_FILE_BYTES),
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
        Err(CacheFileProblem::NotRegular | CacheFileProblem::Directory) => {
            Err(invalid(format!("`~/{rel_path}` is not a regular file")))
        }
        // One file has no budget apart from its own cap, so `OverBudget` does not occur here.
        Err(CacheFileProblem::TooLarge | CacheFileProblem::OverBudget) => Err(invalid(format!(
            "`~/{rel_path}` is larger than {MAX_CACHE_FILE_BYTES} bytes"
        ))),
        Err(CacheFileProblem::Io(kind)) => {
            Err(transport(format!("cannot read `~/{rel_path}`: {kind}")))
        }
    }
}

/// Why a cache file was not read. Carries no path and no file content.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CacheFileProblem {
    /// The final path component is a symbolic link.
    FinalLink,
    /// The directory that holds the file resolves outside the home directory.
    OutsideHome,
    /// Not a regular file (a FIFO, device or socket; or a directory seen only on the open
    /// handle, which means the path changed after the `lstat` check).
    NotRegular,
    /// A directory, by `lstat`.
    Directory,
    /// Larger than the per-file cap.
    TooLarge,
    /// Within the per-file cap, but larger than the bytes left in a shared budget.
    OverBudget,
    Io(ErrorKind),
}

/// A missing path, or a parent that is not a directory: the cache is absent. ENOTDIR counts as
/// missing; Windows reports that case as ERROR_PATH_NOT_FOUND, which is already `NotFound`.
pub fn is_missing(kind: ErrorKind) -> bool {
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
    resolve_directory(home, parent)
        .map(|directory| directory.map(|dir| dir.join(name)))
        .map_err(|problem| match problem {
            DirectoryProblem::OutsideRoot => CacheFileProblem::OutsideHome,
            DirectoryProblem::Io(kind) => CacheFileProblem::Io(kind),
        })
}

enum DirectoryProblem {
    OutsideRoot,
    Io(ErrorKind),
}

fn resolve_directory(base: &Path, relative: &Path) -> Result<Option<PathBuf>, DirectoryProblem> {
    let base = match base.canonicalize() {
        Ok(base) => base,
        Err(error) if is_missing(error.kind()) => return Ok(None),
        Err(error) => return Err(DirectoryProblem::Io(error.kind())),
    };
    let dir = match base.join(relative).canonicalize() {
        Ok(dir) => dir,
        Err(error) if is_missing(error.kind()) => return Ok(None),
        Err(error) => return Err(DirectoryProblem::Io(error.kind())),
    };
    if !dir.starts_with(&base) {
        return Err(DirectoryProblem::OutsideRoot);
    }
    Ok(Some(dir))
}

/// Root under which a multi-file cache must resolve.
#[derive(Clone, Copy)]
pub enum CacheRoot<'a> {
    Home,
    /// Absolute directory named in a vendor setting. Diagnostics include only the setting name.
    Setting {
        name: &'static str,
        path: &'a Path,
    },
}

impl CacheRoot<'_> {
    fn shown(self) -> &'static str {
        match self {
            Self::Home => "~",
            Self::Setting { name, .. } => name,
        }
    }

    fn described(self) -> String {
        match self {
            Self::Home => "the home directory".to_owned(),
            Self::Setting { name, .. } => format!("`{name}`"),
        }
    }
}

/// A regular UTF-8-named `*.json` file read from a bounded vendor cache directory.
#[derive(Debug)]
pub struct CacheFile {
    pub name: String,
    pub bytes: Vec<u8>,
    pub modified: Option<SystemTime>,
}

#[derive(Debug, Default)]
pub struct CacheDir {
    /// Read files in name order.
    pub files: Vec<CacheFile>,
    /// Directories, oversized files, and entries past the count or byte budget.
    pub unread: usize,
    /// Links and other non-regular entries, including FIFOs and devices.
    pub refused: usize,
}

/// Read the first `max_files` JSON entries in byte order under a cache root. An absent home,
/// root or directory has no cache. Other I/O failures and deadlines are transport errors.
/// Reject a directory resolving outside the root and skip non-regular final entries. Each
/// file is capped at 1 MiB, and the read honors the shared `max_total_bytes` budget.
pub fn read_cache_dir(
    cx: &CatalogContext<'_>,
    vendor: &str,
    root: CacheRoot<'_>,
    rel_dir: &str,
    max_files: usize,
    max_total_bytes: u64,
) -> Result<Option<CacheDir>, VendorAdapterError> {
    let shown = format!("{}/{rel_dir}", root.shown());
    let invalid = |reason| VendorAdapterError::InvalidConfig {
        vendor: vendor.to_owned(),
        reason,
    };
    let transport = |reason| VendorAdapterError::Transport {
        vendor: vendor.to_owned(),
        reason,
    };
    let rel = Path::new(rel_dir);
    if rel.as_os_str().is_empty()
        || !rel
            .components()
            .all(|component| matches!(component, Component::Normal(_)))
    {
        return Err(invalid(format!(
            "cache directory `{shown}` is not inside {}",
            root.described()
        )));
    }
    let Some(home) = cx.home else {
        return Ok(None);
    };
    let base = match root {
        CacheRoot::Home => home,
        CacheRoot::Setting { path, .. } if path.is_absolute() => path,
        CacheRoot::Setting { name, .. } => {
            return Err(invalid(format!("`{name}` is not an absolute path")));
        }
    };
    let deadline = || {
        cx.remaining().is_zero().then(|| {
            transport(format!(
                "the catalog deadline passed while reading `{shown}`"
            ))
        })
    };
    let io = |kind| transport(format!("cannot read `{shown}`: {kind}"));
    if let Some(error) = deadline() {
        return Err(error);
    }
    let Some(dir) = resolve_directory(base, rel).map_err(|problem| match problem {
        DirectoryProblem::OutsideRoot => {
            invalid(format!("`{shown}` resolves outside {}", root.described()))
        }
        DirectoryProblem::Io(kind) => io(kind),
    })?
    else {
        return Ok(None);
    };
    let entries = match fs::read_dir(&dir) {
        Ok(entries) => entries,
        Err(error) if is_missing(error.kind()) => return Ok(None),
        Err(error) => return Err(io(error.kind())),
    };

    // Keep only the smallest `max_files` names, independent of filesystem listing order.
    let mut names = BinaryHeap::new();
    let mut found = CacheDir::default();
    for entry in entries {
        if let Some(error) = deadline() {
            return Err(error);
        }
        let name = entry.map_err(|error| io(error.kind()))?.file_name();
        let Some(name) = name.to_str() else {
            continue;
        };
        if Path::new(name)
            .extension()
            .and_then(|extension| extension.to_str())
            != Some("json")
        {
            continue;
        }
        names.push(name.to_owned());
        if names.len() > max_files {
            names.pop();
            found.unread += 1;
        }
    }
    let mut left = max_total_bytes;
    for name in names.into_sorted_vec() {
        if let Some(error) = deadline() {
            return Err(error);
        }
        match read_regular_within(&dir.join(&name), MAX_CACHE_FILE_BYTES, left) {
            Ok(Some((bytes, meta))) => {
                left -= bytes.len() as u64;
                found.files.push(CacheFile {
                    name,
                    bytes,
                    modified: meta.modified().ok(),
                });
            }
            Ok(None) => {} // Removed after listing.
            Err(
                CacheFileProblem::Directory
                | CacheFileProblem::TooLarge
                | CacheFileProblem::OverBudget,
            ) => found.unread += 1,
            Err(
                CacheFileProblem::FinalLink
                | CacheFileProblem::NotRegular
                | CacheFileProblem::OutsideHome,
            ) => found.refused += 1,
            Err(CacheFileProblem::Io(kind)) => return Err(io(kind)),
        }
    }
    Ok(Some(found))
}

/// Read only a regular cache file, without following a final link or waiting on a FIFO.
///
/// The per-file `cap` is checked before `left` (the bytes left in a shared budget).
/// At most the smaller of the two, plus one byte, is read.
pub fn read_regular_within(
    path: &Path,
    cap: u64,
    left: u64,
) -> Result<Option<(Vec<u8>, Metadata)>, CacheFileProblem> {
    read_regular_with_opener(path, cap, left, open_nofollow_nonblocking)
}

/// The opener is injected to exercise a file swapped between the listing and the open.
fn read_regular_with_opener(
    path: &Path,
    cap: u64,
    left: u64,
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
    if listed.is_dir() {
        return Err(CacheFileProblem::Directory);
    }
    if !listed.is_file() {
        return Err(CacheFileProblem::NotRegular);
    }
    size_check(listed.len(), cap, left)?;
    let file = match open(path) {
        Ok(file) => file,
        // Removed between the check and the open.
        Err(error) if is_missing(error.kind()) => return Ok(None),
        Err(error) if is_link_refusal(&error) => return Err(CacheFileProblem::FinalLink),
        Err(error) => return Err(CacheFileProblem::Io(error.kind())),
    };
    let meta = check_opened(&file, cap, left)?;
    let max = cap.min(left);
    let bytes = read_capped(file, max).map_err(|problem| match problem {
        // The file grew after the size checks; past the cap is still the cap's error.
        CacheFileProblem::TooLarge if max < cap => CacheFileProblem::OverBudget,
        problem => problem,
    })?;
    Ok(Some((bytes, meta)))
}

/// `len` against the per-file `cap` first, then against the bytes `left` in the budget.
fn size_check(len: u64, cap: u64, left: u64) -> Result<(), CacheFileProblem> {
    if len > cap {
        Err(CacheFileProblem::TooLarge)
    } else if len > left {
        Err(CacheFileProblem::OverBudget)
    } else {
        Ok(())
    }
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
/// the `lstat` pre-check: the handle must be a regular file within the per-file `cap` and the
/// bytes `left` in the budget ([`size_check`]).
fn check_opened(file: &File, cap: u64, left: u64) -> Result<Metadata, CacheFileProblem> {
    let meta = file
        .metadata()
        .map_err(|error| CacheFileProblem::Io(error.kind()))?;
    if !meta.is_file() {
        return Err(CacheFileProblem::NotRegular);
    }
    size_check(meta.len(), cap, left)?;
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

/// Open a cache entry without following a final link or waiting on a FIFO.
fn open_nofollow_nonblocking(path: &Path) -> std::io::Result<File> {
    open_file(path, FinalLink::Refuse)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use std::fs::OpenOptions;
    use std::time::Instant;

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

    fn no_env(_: &str) -> Option<std::ffi::OsString> {
        None
    }

    fn names(found: &CacheDir) -> Vec<&str> {
        found.files.iter().map(|f| f.name.as_str()).collect()
    }

    fn dir_in(
        home: &Path,
        root: CacheRoot<'_>,
        max_files: usize,
        max_bytes: u64,
    ) -> Result<Option<CacheDir>, VendorAdapterError> {
        let far = Instant::now() + Duration::from_secs(60);
        let cx = CatalogContext::new(Some(home), &no_env, far);
        read_cache_dir(&cx, "x", root, ".x/cat", max_files, max_bytes)
    }

    fn dir_reason(error: VendorAdapterError) -> String {
        match error {
            VendorAdapterError::InvalidConfig { reason, .. }
            | VendorAdapterError::Transport { reason, .. } => reason,
            other => panic!("unexpected error {other:?}"),
        }
    }

    /// JSON files are read in name order; other names (and a dot file named `.json`) are
    /// ignored; a missing directory, home or root is `None`, and an empty directory is no files.
    #[test]
    fn read_cache_dir_reads_json_files_in_name_order() {
        let home = tempfile::tempdir().unwrap();
        assert!(
            dir_in(home.path(), CacheRoot::Home, 8, 1024)
                .unwrap()
                .is_none()
        );
        let dir = home.path().join(".x/cat");
        std::fs::create_dir_all(&dir).unwrap();
        assert!(
            dir_in(home.path(), CacheRoot::Home, 8, 1024)
                .unwrap()
                .unwrap()
                .files
                .is_empty()
        );
        for (name, body) in [
            ("20-b.json", "{\"b\":1}"),
            ("10-a.json", "{\"a\":1}"),
            ("notes.txt", "not read"),
            ("upper.JSON", "not read"),
            (".json", "not read"),
            ("30-c.json.bak", "not read"),
        ] {
            std::fs::write(dir.join(name), body).unwrap();
        }
        // A subdirectory without the extension is ignored, too.
        std::fs::create_dir(dir.join("sub")).unwrap();
        let files = dir_in(home.path(), CacheRoot::Home, 8, 1024)
            .unwrap()
            .unwrap();
        assert_eq!(names(&files), ["10-a.json", "20-b.json"]);
        assert_eq!((files.unread, files.refused), (0, 0));
        assert_eq!(files.files[0].bytes, b"{\"a\":1}");
        assert!(files.files[0].modified.is_some());

        let far = Instant::now() + Duration::from_secs(60);
        let no_home = CatalogContext::new(None, &no_env, far);
        assert!(
            read_cache_dir(&no_home, "x", CacheRoot::Home, ".x/cat", 8, 1024)
                .unwrap()
                .is_none()
        );
        let missing = home.path().join("gone");
        let root = CacheRoot::Setting {
            name: "$X",
            path: &missing,
        };
        assert!(dir_in(home.path(), root, 8, 1024).unwrap().is_none());
        // A regular file where the directory should be is a missing cache.
        std::fs::write(home.path().join(".y"), b"").unwrap();
        let cx = CatalogContext::new(Some(home.path()), &no_env, far);
        assert!(
            read_cache_dir(&cx, "x", CacheRoot::Home, ".y/cat", 8, 1024)
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn read_cache_dir_refuses_escaping_paths_and_a_relative_root() {
        let home = tempfile::tempdir().unwrap();
        let far = Instant::now() + Duration::from_secs(60);
        let cx = CatalogContext::new(Some(home.path()), &no_env, far);
        for escaping in ["", "../cat", "/etc", ".x/../../cat"] {
            assert!(matches!(
                read_cache_dir(&cx, "x", CacheRoot::Home, escaping, 8, 1024),
                Err(VendorAdapterError::InvalidConfig { .. })
            ));
        }
        let relative = Path::new("relative/dir");
        let error = read_cache_dir(
            &cx,
            "x",
            CacheRoot::Setting {
                name: "$X",
                path: relative,
            },
            "cat",
            8,
            1024,
        )
        .unwrap_err();
        assert_eq!(dir_reason(error), "`$X` is not an absolute path");
    }

    /// Past the file limit, the first names in byte order are read and the rest are counted as
    /// unread; other names do not count.
    #[test]
    fn read_cache_dir_keeps_the_first_names_past_the_file_count() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".x/cat");
        std::fs::create_dir_all(&dir).unwrap();
        for n in [2, 10, 0, 1] {
            std::fs::write(dir.join(format!("{n}.json")), b"{}").unwrap();
            std::fs::write(dir.join(format!("{n}.txt")), b"{}").unwrap();
        }
        let all = dir_in(home.path(), CacheRoot::Home, 4, 1024)
            .unwrap()
            .unwrap();
        assert_eq!(names(&all), ["0.json", "1.json", "10.json", "2.json"]);
        assert_eq!(all.unread, 0);
        // Byte order, not numeric order: `2.json` sorts last and is the one left out.
        let capped = dir_in(home.path(), CacheRoot::Home, 3, 1024)
            .unwrap()
            .unwrap();
        assert_eq!(names(&capped), ["0.json", "1.json", "10.json"]);
        assert_eq!((capped.unread, capped.refused), (1, 0));
        let none = dir_in(home.path(), CacheRoot::Home, 0, 1024)
            .unwrap()
            .unwrap();
        assert!(none.files.is_empty());
        assert_eq!(none.unread, 4);
    }

    /// The files together may hold at most the byte budget; exactly the budget is read. A file
    /// past what is left is not read and is counted; a later, smaller file can still fit.
    #[test]
    fn read_cache_dir_skips_files_past_the_total_bytes() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".x/cat");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.json"), [b' '; 6]).unwrap();
        std::fs::write(dir.join("b.json"), [b' '; 4]).unwrap();
        let exact = dir_in(home.path(), CacheRoot::Home, 8, 10)
            .unwrap()
            .unwrap();
        assert_eq!(names(&exact), ["a.json", "b.json"]);
        assert_eq!(exact.unread, 0);
        std::fs::write(dir.join("c.json"), [b' '; 3]).unwrap();
        let found = dir_in(home.path(), CacheRoot::Home, 8, 9).unwrap().unwrap();
        assert_eq!(names(&found), ["a.json", "c.json"]);
        assert_eq!((found.unread, found.refused), (1, 0));
    }

    /// One file past `MAX_CACHE_FILE_BYTES` is skipped and counted; the other files are read.
    #[test]
    fn read_cache_dir_skips_a_file_past_the_per_file_cap() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".x/cat");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.json"), b"{}").unwrap();
        let big = vec![b' '; usize::try_from(MAX_CACHE_FILE_BYTES).unwrap() + 1];
        std::fs::write(dir.join("b.json"), big).unwrap();
        std::fs::write(dir.join("c.json"), b"{}").unwrap();
        let found = dir_in(home.path(), CacheRoot::Home, 8, 4 * MAX_CACHE_FILE_BYTES)
            .unwrap()
            .unwrap();
        assert_eq!(names(&found), ["a.json", "c.json"]);
        assert_eq!(found.unread, 1);
    }

    /// With less than `MAX_CACHE_FILE_BYTES` left in the budget, a file past the per-file cap
    /// and a file within the cap but past what is left are both left out unread.
    #[test]
    fn read_cache_dir_skips_past_the_cap_and_past_the_budget() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".x/cat");
        std::fs::create_dir_all(&dir).unwrap();
        let cap = usize::try_from(MAX_CACHE_FILE_BYTES).unwrap();
        // `a.json` uses most of the budget, so less than the cap is left for `b.json`.
        std::fs::write(dir.join("a.json"), vec![b' '; cap]).unwrap();
        std::fs::write(dir.join("b.json"), vec![b' '; cap + 1]).unwrap();
        let budget = MAX_CACHE_FILE_BYTES + MAX_CACHE_FILE_BYTES / 2;
        let found = dir_in(home.path(), CacheRoot::Home, 8, budget)
            .unwrap()
            .unwrap();
        assert_eq!(names(&found), ["a.json"]);
        assert_eq!(found.unread, 1);

        std::fs::write(dir.join("b.json"), vec![b' '; cap]).unwrap();
        let found = dir_in(home.path(), CacheRoot::Home, 8, budget)
            .unwrap()
            .unwrap();
        assert_eq!(names(&found), ["a.json"]);
        assert_eq!(found.unread, 1);
    }

    /// A directory whose name ends in `.json` is skipped and counted as unread (the Hub's
    /// discovery skips it too); a link to a directory is counted as refused.
    #[cfg(unix)]
    #[test]
    fn read_cache_dir_skips_a_directory_named_json() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".x/cat");
        std::fs::create_dir_all(dir.join("old.json")).unwrap();
        std::fs::write(dir.join("a.json"), b"{}").unwrap();
        let found = dir_in(home.path(), CacheRoot::Home, 8, 1024)
            .unwrap()
            .unwrap();
        assert_eq!(names(&found), ["a.json"]);
        assert_eq!((found.unread, found.refused), (1, 0));

        std::os::unix::fs::symlink(dir.join("old.json"), dir.join("link.json")).unwrap();
        let found = dir_in(home.path(), CacheRoot::Home, 8, 1024)
            .unwrap()
            .unwrap();
        assert_eq!(names(&found), ["a.json"]);
        assert_eq!((found.unread, found.refused), (1, 1));
    }

    /// A linked JSON file is refused and counted (whatever it points at) and nothing is read
    /// through it; a FIFO is refused without waiting; a linked directory on the path is read only
    /// when it resolves under the root.
    #[cfg(unix)]
    #[test]
    fn read_cache_dir_link_policy() {
        use std::os::unix::fs::symlink;
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".x/cat");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(home.path().join("real.json"), b"{\"linked\":1}").unwrap();
        std::fs::write(dir.join("a.json"), b"{}").unwrap();
        symlink(home.path().join("real.json"), dir.join("TOPSECRET-b.json")).unwrap();
        symlink(home.path().join("gone.json"), dir.join("c.json")).unwrap();
        let found = dir_in(home.path(), CacheRoot::Home, 8, 1024)
            .unwrap()
            .unwrap();
        assert_eq!(names(&found), ["a.json"]);
        assert_eq!((found.unread, found.refused), (0, 2));
        assert!(found.files.iter().all(|f| f.bytes == b"{}"));
        std::fs::remove_file(dir.join("TOPSECRET-b.json")).unwrap();
        std::fs::remove_file(dir.join("c.json")).unwrap();

        // A FIFO is not waited on.
        make_fifo(&dir.join("fifo.json"));
        let root = home.path().to_owned();
        let fifo = dir.join("fifo.json");
        let found = returns_promptly(&fifo, move || {
            dir_in(&root, CacheRoot::Home, 8, 1024).map_err(dir_reason)
        })
        .unwrap()
        .unwrap();
        assert_eq!(names(&found), ["a.json"]);
        assert_eq!((found.unread, found.refused), (0, 1));
        std::fs::remove_file(dir.join("fifo.json")).unwrap();

        // `~/.y` links to `~/.x`: inside the home, read.
        symlink(home.path().join(".x"), home.path().join(".y")).unwrap();
        let far = Instant::now() + Duration::from_secs(60);
        let cx = CatalogContext::new(Some(home.path()), &no_env, far);
        let files = read_cache_dir(&cx, "x", CacheRoot::Home, ".y/cat", 8, 1024)
            .unwrap()
            .unwrap();
        assert_eq!(names(&files), ["a.json"]);

        // `~/.z` links outside the home: refused.
        let outside = tempfile::tempdir().unwrap();
        std::fs::create_dir(outside.path().join("cat")).unwrap();
        symlink(outside.path(), home.path().join(".z")).unwrap();
        let error = read_cache_dir(&cx, "x", CacheRoot::Home, ".z/cat", 8, 1024).unwrap_err();
        assert_eq!(
            dir_reason(error),
            "`~/.z/cat` resolves outside the home directory"
        );
    }

    /// A setting root outside the home directory is read; a directory under it that links out of
    /// it is refused, and messages name the setting, never its value.
    #[cfg(unix)]
    #[test]
    fn read_cache_dir_under_a_setting_root_outside_home() {
        use std::os::unix::fs::symlink;
        let home = tempfile::tempdir().unwrap();
        let data = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(data.path().join("v/cat")).unwrap();
        std::fs::write(data.path().join("v/cat/a.json"), b"{}").unwrap();
        let far = Instant::now() + Duration::from_secs(60);
        let cx = CatalogContext::new(Some(home.path()), &no_env, far);
        let root = CacheRoot::Setting {
            name: "$DATA",
            path: data.path(),
        };
        let files = read_cache_dir(&cx, "x", root, "v/cat", 8, 1024)
            .unwrap()
            .unwrap();
        assert_eq!(names(&files), ["a.json"]);

        let elsewhere = tempfile::tempdir().unwrap();
        std::fs::create_dir(elsewhere.path().join("cat")).unwrap();
        symlink(elsewhere.path(), data.path().join("w")).unwrap();
        let error = read_cache_dir(&cx, "x", root, "w/cat", 8, 1024).unwrap_err();
        let text = dir_reason(error);
        assert_eq!(text, "`$DATA/w/cat` resolves outside `$DATA`");
        assert!(!text.contains(&*data.path().to_string_lossy()));
    }

    #[test]
    fn read_cache_dir_past_its_deadline_is_a_transport_error() {
        let home = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(home.path().join(".x/cat")).unwrap();
        let cx = CatalogContext::new(Some(home.path()), &no_env, Instant::now());
        let error = read_cache_dir(&cx, "x", CacheRoot::Home, ".x/cat", 8, 1024).unwrap_err();
        assert!(
            matches!(error, VendorAdapterError::Transport { .. }),
            "{error:?}"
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
            check_opened(&file, MAX_CACHE_FILE_BYTES, MAX_CACHE_FILE_BYTES).map(|_| ())
        });
        assert_eq!(result, Err(CacheFileProblem::NotRegular));

        // The same check runs in the reader: an opener that hands back the FIFO in place of the
        // checked regular file is refused.
        let regular = root.path().join("regular.json");
        std::fs::write(&regular, b"{}").unwrap();
        let swapped = fifo.clone();
        let result = returns_promptly(&fifo, move || {
            read_regular_with_opener(&regular, MAX_CACHE_FILE_BYTES, MAX_CACHE_FILE_BYTES, |_| {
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
            read_regular_with_opener(&fifo, 16, 16, never).map(|f| f.is_some()),
            Err(CacheFileProblem::NotRegular)
        );
        assert_eq!(
            read_regular_with_opener(root.path(), 16, 16, never).map(|f| f.is_some()),
            Err(CacheFileProblem::Directory)
        );
        let big = root.path().join("big");
        std::fs::write(&big, [b' '; 17]).unwrap();
        assert_eq!(
            read_regular_with_opener(&big, 16, 16, never).map(|f| f.is_some()),
            Err(CacheFileProblem::TooLarge)
        );
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&big, &link).unwrap();
        assert_eq!(
            read_regular_with_opener(&link, 16, 16, never).map(|f| f.is_some()),
            Err(CacheFileProblem::FinalLink)
        );
        // At the limit, the file is opened and read.
        std::fs::write(&big, [b' '; 16]).unwrap();
        let (bytes, _) = read_regular_with_opener(&big, 16, 16, open_nofollow_nonblocking)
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
            check_opened(&handle, 16, 16).err(),
            Some(CacheFileProblem::TooLarge)
        );
        assert!(check_opened(&handle, 17, 17).is_ok());
        assert_eq!(
            read_regular_with_opener(&small, 16, 16, |_| File::open(&big)).map(|f| f.is_some()),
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

    /// The size checks take the per-file cap first, then the budget.
    #[test]
    fn size_check_orders_the_cap_before_the_budget() {
        assert_eq!(size_check(16, 16, 16), Ok(()));
        assert_eq!(size_check(17, 16, 4), Err(CacheFileProblem::TooLarge));
        assert_eq!(size_check(5, 16, 4), Err(CacheFileProblem::OverBudget));
    }

    #[cfg(unix)]
    #[test]
    fn open_refuses_a_final_link_swapped_after_listing() {
        let root = tempfile::tempdir().unwrap();
        let regular = root.path().join("regular");
        std::fs::write(&regular, b"{}").unwrap();
        let link = root.path().join("link");
        std::os::unix::fs::symlink(&regular, &link).unwrap();
        assert_eq!(
            read_regular_with_opener(&regular, 16, 16, |_| open_nofollow_nonblocking(&link))
                .map(|file| file.is_some()),
            Err(CacheFileProblem::FinalLink)
        );
    }
}
