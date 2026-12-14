//! Bounded file and settings readers for adapter diagnostics.

use std::fs::{File, OpenOptions};
use std::io::{self, Read};
use std::path::Path;

use ferrohost_contracts::VendorUpdateStatus;

/// Maximum size of a settings document, in bytes.
pub const MAX_SETTINGS_BYTES: u64 = 1024 * 1024;

/// What a reader does with a symbolic link as the final path component.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FinalLink {
    /// The link is not followed, so the path is not a regular file.
    Refuse,
    /// The link is followed. A link whose target is missing reads as a missing file.
    Follow,
}

/// A missing file is distinct from unavailable evidence. Never wait on a FIFO
/// or follow a final symlink substituted for this file.
pub fn read_bounded_regular_file(path: &Path, limit: u64) -> io::Result<Option<String>> {
    read_bounded_regular_bytes(path, limit, FinalLink::Refuse)?
        .map(|bytes| String::from_utf8(bytes).map_err(|_| io::ErrorKind::InvalidData.into()))
        .transpose()
}

/// Like [`read_bounded_regular_file`], but `InvalidData` only means the path is not a
/// regular file or exceeds `limit`; the contents are not decoded. With
/// [`FinalLink::Follow`] a final symlink is followed, but the opened file must still be a
/// regular file, so a link to a FIFO or device is neither waited on nor read.
fn read_bounded_regular_bytes(
    path: &Path,
    limit: u64,
    links: FinalLink,
) -> io::Result<Option<Vec<u8>>> {
    let metadata = match links {
        FinalLink::Refuse => path.symlink_metadata(),
        FinalLink::Follow => path.metadata(),
    };
    let metadata = match metadata {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !metadata.is_file() || metadata.len() > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let Some(file) = open_regular(path, links)? else {
        return Ok(None);
    };
    let mut contents = Vec::new();
    file.take(limit.saturating_add(1))
        .read_to_end(&mut contents)?;
    if contents.len() as u64 > limit {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(Some(contents))
}

/// Open `path` without waiting on a FIFO and confirm through the open handle that it is a
/// regular file, which closes the race with a file swapped after the caller's pre-check.
/// With [`FinalLink::Follow`], a link target removed after that pre-check reads as a
/// missing file (`Ok(None)`); with [`FinalLink::Refuse`] every open error is returned.
fn open_regular(path: &Path, links: FinalLink) -> io::Result<Option<File>> {
    let file = match open_file(path, links) {
        Ok(file) => file,
        Err(error) if links == FinalLink::Follow && error.kind() == io::ErrorKind::NotFound => {
            return Ok(None);
        }
        Err(error) => return Err(error),
    };
    if !file.metadata()?.is_file() {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(Some(file))
}

pub(crate) fn open_file(path: &Path, _links: FinalLink) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(match _links {
            FinalLink::Refuse => libc::O_NOFOLLOW | libc::O_NONBLOCK,
            FinalLink::Follow => libc::O_NONBLOCK,
        });
    }
    options.open(path)
}

/// Fixed, non-sensitive reasons for one settings file whose update control is unknown.
pub struct SettingsFile {
    /// The path could not be opened or read.
    pub unreadable: &'static str,
    /// The entry is not a suitable regular file or exceeds the size cap.
    pub rejected: &'static str,
    /// The document contains invalid UTF-8 or failed caller-provided validation.
    pub invalid: &'static str,
}

/// Define fixed diagnostic reasons from a non-sensitive file name.
#[macro_export]
macro_rules! settings_file {
    ($name:literal) => {
        $crate::settings::SettingsFile {
            unreadable: concat!($name, " unreadable"),
            rejected: concat!($name, " not a regular file or too large"),
            invalid: concat!($name, " failed validation"),
        }
    };
}

/// Read and validate one settings file. A missing file is the vendor default. Anything
/// else that is not a valid document yields a reason naming only the file and the problem.
/// The caller selects whether to follow a final symlink.
pub fn read_settings<T: Default>(
    path: &Path,
    file: &SettingsFile,
    links: FinalLink,
    parse: impl FnOnce(&str) -> Option<T>,
) -> Result<T, &'static str> {
    match read_bounded_regular_bytes(path, MAX_SETTINGS_BYTES, links) {
        Ok(None) => Ok(T::default()),
        Ok(Some(contents)) => std::str::from_utf8(&contents)
            .ok()
            .and_then(parse)
            .ok_or(file.invalid),
        Err(error) if error.kind() == io::ErrorKind::InvalidData => Err(file.rejected),
        Err(_) => Err(file.unreadable),
    }
}

/// Report a parsed update preference or a fixed diagnostic reason.
pub fn configured_updates<T: Default>(
    path: &Path,
    file: &SettingsFile,
    parse: impl FnOnce(&str) -> Option<T>,
    enabled: impl FnOnce(T) -> bool,
) -> VendorUpdateStatus {
    match read_settings(path, file, FinalLink::Refuse, parse) {
        Ok(settings) => VendorUpdateStatus::from_enabled(enabled(settings)),
        Err(reason) => VendorUpdateStatus::Unknown(reason),
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    const FILE: SettingsFile = settings_file!("config.toml");

    #[test]
    fn settings_reader_distinguishes_missing_invalid_and_rejected_documents() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("config.toml");
        let parse = |source: &str| (source == "enabled").then_some(true);
        let read = || read_settings(&path, &FILE, FinalLink::Refuse, parse);

        assert_eq!(read(), Ok(false));
        fs::write(&path, "enabled").unwrap();
        assert_eq!(read(), Ok(true));
        fs::write(&path, "invalid").unwrap();
        assert_eq!(read(), Err("config.toml failed validation"));
        fs::write(&path, [0xff]).unwrap();
        assert_eq!(read(), Err("config.toml failed validation"));

        fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_len(MAX_SETTINGS_BYTES + 1)
            .unwrap();
        assert_eq!(read(), Err("config.toml not a regular file or too large"));
        fs::remove_file(&path).unwrap();
        fs::create_dir(&path).unwrap();
        assert_eq!(read(), Err("config.toml not a regular file or too large"));
    }

    #[test]
    fn regular_file_reader_preserves_exact_byte_limit_and_utf8_requirement() {
        let root = tempfile::tempdir().unwrap();
        let path = root.path().join("selection");
        assert_eq!(read_bounded_regular_file(&path, 2).unwrap(), None);
        fs::write(&path, "é").unwrap();
        assert_eq!(
            read_bounded_regular_file(&path, 2).unwrap().as_deref(),
            Some("é")
        );
        assert_eq!(
            read_bounded_regular_file(&path, 1).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert_eq!(
            read_bounded_regular_file(&path, u64::MAX)
                .unwrap()
                .as_deref(),
            Some("é")
        );
        fs::write(&path, [0xff]).unwrap();
        assert_eq!(
            read_bounded_regular_file(&path, 1).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[cfg(unix)]
    fn make_fifo(path: &Path) {
        use std::os::unix::ffi::OsStrExt;
        let path = std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: `path` is a valid NUL-terminated C string for the duration of the call.
        assert_eq!(unsafe { libc::mkfifo(path.as_ptr(), 0o600) }, 0);
    }

    /// The open-and-fstat step on its own, past the caller's metadata pre-check: a FIFO
    /// reached through a followed link must be rejected without waiting for a writer.
    /// The call runs on a thread so a blocking open fails the test instead of hanging it.
    #[cfg(unix)]
    #[test]
    fn followed_open_rejects_fifo_without_waiting() {
        use std::os::unix::fs::symlink;
        use std::sync::mpsc;
        use std::time::Duration;

        let root = tempfile::tempdir().unwrap();
        let fifo = root.path().join("fifo.json");
        make_fifo(&fifo);
        let link = root.path().join("managed-settings.json");
        symlink(&fifo, &link).unwrap();

        let (sender, receiver) = mpsc::channel();
        let opener = link.clone();
        std::thread::spawn(move || {
            let result = open_regular(&opener, FinalLink::Follow).map(|file| file.is_some());
            let _ = sender.send(result.map_err(|error| error.kind()));
        });
        let result = match receiver.recv_timeout(Duration::from_secs(5)) {
            Ok(result) => result,
            Err(_) => {
                // Release the blocked reader before failing so the thread can exit.
                let _ = fs::OpenOptions::new().write(true).open(&fifo);
                panic!("opening a linked FIFO waited for a writer");
            }
        };
        assert_eq!(result, Err(io::ErrorKind::InvalidData));
    }

    /// A link target removed between the pre-check and the open reads as a missing file
    /// when links are followed, and stays an open error when they are refused.
    #[cfg(unix)]
    #[test]
    fn followed_open_treats_vanished_target_as_missing() {
        use std::os::unix::fs::symlink;

        let root = tempfile::tempdir().unwrap();
        let link = root.path().join("managed-settings.json");
        symlink(root.path().join("removed.json"), &link).unwrap();
        assert!(matches!(open_regular(&link, FinalLink::Follow), Ok(None)));

        let missing = root.path().join("settings.json");
        assert_eq!(
            open_regular(&missing, FinalLink::Refuse)
                .unwrap_err()
                .kind(),
            io::ErrorKind::NotFound
        );
    }
}
