//! Local Codex account evidence. Callers select the account environment.

use std::ffi::OsStr;
use std::fs;
use std::io::Read as _;
use std::path::{Path, PathBuf};

use crate::quota::account_plan_from_auth;

const CODEX_DIRECTORY: &str = ".codex";
const AUTH_FILENAME: &str = "auth.json";
const MAX_AUTH_BYTES: u64 = 256 * 1024;

fn ambient_auth_path(codex_home: Option<&OsStr>, home: Option<&OsStr>) -> Option<PathBuf> {
    if let Some(configured) = codex_home.filter(|value| !value.is_empty()) {
        let configured = Path::new(configured);
        return configured
            .is_absolute()
            .then(|| configured.join(AUTH_FILENAME));
    }
    let home = Path::new(home?);
    home.is_absolute()
        .then(|| home.join(CODEX_DIRECTORY).join(AUTH_FILENAME))
}

#[cfg(all(test, unix))]
thread_local! {
    static BEFORE_CODEX_AUTH_OPEN: std::cell::RefCell<Option<Box<dyn FnOnce()>>> = std::cell::RefCell::new(None);
}

/// Open the sandbox's Codex credentials without following a replaced path component.
#[cfg(unix)]
fn open_sandboxed_codex_auth(home: &Path) -> Option<fs::File> {
    use std::ffi::CString;
    use std::os::fd::{AsRawFd, FromRawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::Component;

    let canonical_home = fs::canonicalize(home).ok()?;
    let root_name = CString::new("/").ok()?;
    // SAFETY: root_name is a valid C string; ownership of a successful fd is transferred to File.
    let root_fd = unsafe {
        libc::open(
            root_name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
        )
    };
    if root_fd < 0 {
        return None;
    }
    // SAFETY: root_fd is a fresh successful descriptor.
    let mut dir = unsafe { fs::File::from_raw_fd(root_fd) };
    for component in canonical_home.components() {
        let name = match component {
            Component::RootDir => continue,
            Component::Normal(name) => CString::new(name.as_bytes()).ok()?,
            _ => return None,
        };
        // SAFETY: dir owns a live directory fd and name is NUL terminated.
        let fd = unsafe {
            libc::openat(
                dir.as_raw_fd(),
                name.as_ptr(),
                libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
            )
        };
        if fd < 0 {
            return None;
        }
        // SAFETY: fd is fresh and ownership is transferred once.
        dir = unsafe { fs::File::from_raw_fd(fd) };
    }
    let codex = CString::new(CODEX_DIRECTORY).ok()?;
    // SAFETY: dir owns a live directory fd and codex is a valid C string.
    let fd = unsafe {
        libc::openat(
            dir.as_raw_fd(),
            codex.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: fd is fresh and ownership is transferred once.
    let codex_dir = unsafe { fs::File::from_raw_fd(fd) };
    #[cfg(test)]
    BEFORE_CODEX_AUTH_OPEN.with(|hook| {
        if let Some(f) = hook.borrow_mut().take() {
            f();
        }
    });
    let auth = CString::new(AUTH_FILENAME).ok()?;
    // SAFETY: codex_dir is a live directory fd and auth is a valid C string.
    let fd = unsafe {
        libc::openat(
            codex_dir.as_raw_fd(),
            auth.as_ptr(),
            libc::O_RDONLY | libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return None;
    }
    // SAFETY: fd is fresh and ownership is transferred once.
    Some(unsafe { fs::File::from_raw_fd(fd) })
}

#[cfg(not(unix))]
fn open_sandboxed_codex_auth(_home: &Path) -> Option<fs::File> {
    // Without descriptor-anchored traversal, an override cannot be safely confined.
    None
}

/// Read the normalized plan from Codex's current account file. With a home
/// override, use only that directory and require descriptor-anchored traversal.
pub fn read_account_plan(
    home_override: Option<&Path>,
    codex_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Option<String> {
    let file = if let Some(home) = home_override {
        open_sandboxed_codex_auth(home)?
    } else {
        let path = ambient_auth_path(codex_home, home)?;
        let mut options = fs::OpenOptions::new();
        options.read(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        }
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            const FILE_FLAG_OPEN_REPARSE_POINT: u32 = 0x0020_0000;
            options.custom_flags(FILE_FLAG_OPEN_REPARSE_POINT);
        }
        #[cfg(not(any(unix, windows)))]
        if fs::symlink_metadata(&path).ok()?.file_type().is_symlink() {
            return None;
        }
        options.open(path).ok()?
    };
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.file_type().is_symlink() || meta.len() > MAX_AUTH_BYTES {
        return None;
    }
    let mut bytes = Vec::new();
    file.take(MAX_AUTH_BYTES + 1).read_to_end(&mut bytes).ok()?;
    if bytes.len() as u64 > MAX_AUTH_BYTES {
        return None;
    }
    account_plan_from_auth(&bytes)
}

/// Check whether the rollout and selected account share a Codex directory.
/// An account switch inside the same directory preserves this filesystem evidence.
pub fn rollout_matches_account_home(
    transcript: Option<&Path>,
    home_override: Option<&Path>,
    codex_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> bool {
    let Some(home) = home_override.or_else(|| home.map(Path::new)) else {
        return false;
    };
    if !home.is_absolute() {
        return false;
    }
    let Ok(home) = fs::canonicalize(home) else {
        return false;
    };
    let codex = home.join(CODEX_DIRECTORY);
    let sessions = codex.join("sessions");
    if fs::symlink_metadata(&codex)
        .ok()
        .is_none_or(|m| m.file_type().is_symlink())
        || fs::symlink_metadata(&sessions)
            .ok()
            .is_none_or(|m| m.file_type().is_symlink())
    {
        return false;
    }
    let Some(transcript) = transcript else {
        return false;
    };
    let (Ok(root), Ok(path)) = (fs::canonicalize(&sessions), fs::canonicalize(transcript)) else {
        return false;
    };
    if !root.starts_with(&home) || !path.starts_with(&root) {
        return false;
    }
    let account_dir = match home_override {
        Some(_) => codex.as_path(),
        None => codex_home
            .filter(|p| !p.is_empty())
            .map(Path::new)
            .unwrap_or(&codex),
    };
    matches!((fs::canonicalize(&codex), fs::canonicalize(account_dir)), (Ok(a), Ok(b)) if a == b)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;
    use std::sync::atomic::{AtomicU64, Ordering};

    // The account reader has no fixture dependencies. Create owned temporary
    // directories atomically so tests never reuse pre-existing paths.
    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let builder = fs::DirBuilder::new();
            #[cfg(unix)]
            let builder = {
                use std::os::unix::fs::DirBuilderExt;
                let mut builder = builder;
                builder.mode(0o700);
                builder
            };
            loop {
                let serial = NEXT.fetch_add(1, Ordering::Relaxed);
                let path = std::env::temp_dir().join(format!(
                    "ferrohost-codex-account-{}-{serial}",
                    std::process::id()
                ));
                match builder.create(&path) {
                    Ok(()) => return Self(path),
                    Err(error) if error.kind() == ErrorKind::AlreadyExists => continue,
                    Err(error) => panic!("create account fixture directory: {error}"),
                }
            }
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    fn override_plan(home: &Path) -> Option<String> {
        read_account_plan(Some(home), Some(OsStr::new("ignored")), None)
    }

    fn auth_for_plan(plan: &str) -> String {
        use base64::Engine as _;
        let claims = serde_json::json!({"https://api.openai.com/auth":{"chatgpt_plan_type":plan}});
        let payload = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(claims.to_string());
        serde_json::json!({"tokens":{"id_token":format!("e30.{payload}.sig")}}).to_string()
    }

    #[cfg(unix)]
    #[test]
    fn codex_auth_reads_only_normalized_plan_evidence_from_the_id_token_payload() {
        use base64::Engine as _;
        use base64::engine::general_purpose::{URL_SAFE, URL_SAFE_NO_PAD};
        use serde_json::{Value, json};

        let home = TempDir::new();
        let codex = home.path().join(".codex");
        fs::create_dir(&codex).unwrap();
        let auth_path = codex.join("auth.json");
        let claims = |plan: &str| json!({"https://api.openai.com/auth":{"chatgpt_plan_type":plan}});
        let auth = |id_token: &str| {
            json!({"tokens":{"id_token":id_token,"access_token":"unused-fixture"}}).to_string()
        };
        let token = |payload: &str| auth(&format!("header.{payload}.signature"));
        let encoded_claims = |value: Value| URL_SAFE_NO_PAD.encode(value.to_string());

        let mut plan_json = claims("  T-1_A  ").to_string();
        while plan_json.len() % 3 != 1 {
            plan_json.push(' ');
        }
        let unpadded = URL_SAFE_NO_PAD.encode(&plan_json);
        let padded = URL_SAFE.encode(&plan_json);
        assert!(padded.ends_with("=="));
        let max_plan = "x".repeat(64);
        let oversize_plan = "x".repeat(65);
        let cases = [
            ("unpadded", token(&unpadded), Some("T-1_A")),
            ("padded", token(&padded), Some("T-1_A")),
            (
                "outer empty segments",
                auth(&format!(".{unpadded}.")),
                Some("T-1_A"),
            ),
            (
                "legacy spelling",
                token(&encoded_claims(claims("\t PRO_LITE \n"))),
                Some("pro"),
            ),
            (
                "maximum length after trim",
                token(&encoded_claims(claims(&format!(" {max_plan} ")))),
                Some(max_plan.as_str()),
            ),
            (
                "oversize plan",
                token(&encoded_claims(claims(&oversize_plan))),
                None,
            ),
            (
                "internal space",
                token(&encoded_claims(claims("pro plus"))),
                None,
            ),
            (
                "punctuation",
                token(&encoded_claims(claims("pro.plus"))),
                None,
            ),
            ("non-ASCII", token(&encoded_claims(claims("plús"))), None),
            (
                "empty after trim",
                token(&encoded_claims(claims(" \t "))),
                None,
            ),
            ("missing segments", auth(&unpadded), None),
            (
                "missing signature segment",
                auth(&format!("header.{unpadded}")),
                None,
            ),
            (
                "extra segment",
                auth(&format!("header.{unpadded}.signature.")),
                None,
            ),
            ("empty payload", auth("header..signature"), None),
            ("invalid encoding", token("!!!"), None),
            (
                "invalid payload JSON",
                token(&URL_SAFE_NO_PAD.encode("not json")),
                None,
            ),
            ("malformed auth JSON", "{".to_owned(), None),
            (
                "missing namespaced claim",
                token(&encoded_claims(json!({"chatgpt_plan_type":"test"}))),
                None,
            ),
            (
                "wrong claim type",
                token(&encoded_claims(
                    json!({"https://api.openai.com/auth":{"chatgpt_plan_type":1}}),
                )),
                None,
            ),
            (
                "wrong token type",
                json!({"tokens":{"id_token":[unpadded]}}).to_string(),
                None,
            ),
            (
                "claim in access token",
                json!({"tokens":{"access_token":format!("header.{unpadded}.signature")}})
                    .to_string(),
                None,
            ),
        ];

        for (label, bytes, expected) in cases {
            fs::write(&auth_path, bytes).unwrap();
            let actual = override_plan(home.path());
            assert_eq!(actual.as_deref(), expected, "{label}");
        }

        let mut bytes = auth_for_plan("plus").into_bytes();
        bytes.resize(MAX_AUTH_BYTES as usize, b' ');
        fs::write(&auth_path, &bytes).unwrap();
        assert_eq!(override_plan(home.path()).as_deref(), Some("plus"));
        bytes.push(b' ');
        fs::write(&auth_path, &bytes).unwrap();
        assert_eq!(override_plan(home.path()), None);
    }

    #[cfg(unix)]
    #[test]
    fn codex_auth_override_directory_swap_never_reads_outside_home() {
        use std::os::unix::fs::symlink;
        let home = TempDir::new();
        let outside = TempDir::new();
        let dir = home.path().join(".codex");
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("auth.json"), auth_for_plan("plus")).unwrap();
        fs::write(
            outside.path().join("auth.json"),
            auth_for_plan("enterprise"),
        )
        .unwrap();
        let original = dir.clone();
        let parked = home.path().join("old-codex");
        let target = outside.path().to_owned();
        BEFORE_CODEX_AUTH_OPEN.with(|hook| {
            *hook.borrow_mut() = Some(Box::new(move || {
                fs::rename(&original, &parked).unwrap();
                symlink(&target, &original).unwrap();
            }))
        });
        assert_eq!(override_plan(home.path()).as_deref(), Some("plus"));
    }

    #[cfg(not(unix))]
    #[test]
    fn sandboxed_auth_without_anchored_open_fails_closed() {
        let home = TempDir::new();
        fs::create_dir(home.path().join(".codex")).unwrap();
        fs::write(home.path().join(".codex/auth.json"), auth_for_plan("plus")).unwrap();
        assert!(override_plan(home.path()).is_none());
    }

    #[cfg(unix)]
    #[test]
    fn codex_auth_fifo_is_refused_without_blocking() {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let home = TempDir::new();
        fs::create_dir(home.path().join(".codex")).unwrap();
        let path = home.path().join(".codex/auth.json");
        let name = CString::new(path.as_os_str().as_bytes()).unwrap();
        // SAFETY: name is a valid NUL-terminated path, owned for this call.
        assert_eq!(unsafe { libc::mkfifo(name.as_ptr(), 0o600) }, 0);
        let (send, recv) = std::sync::mpsc::channel();
        let root = home.path().to_path_buf();
        std::thread::spawn(move || send.send(override_plan(&root)).unwrap());
        assert_eq!(
            recv.recv_timeout(std::time::Duration::from_secs(1))
                .unwrap(),
            None
        );
    }

    #[test]
    fn ambient_auth_path_requires_absolute_inputs_and_filters_empty_config() {
        let home = TempDir::new();
        let other = TempDir::new();
        let configured = other.path().as_os_str();
        let default = home.path().join(".codex/auth.json");
        let home = Some(home.path().as_os_str());
        assert_eq!(
            ambient_auth_path(Some(configured), home),
            Some(other.path().join("auth.json"))
        );
        assert_eq!(
            ambient_auth_path(Some(configured), None),
            Some(other.path().join("auth.json"))
        );
        assert_eq!(ambient_auth_path(None, home), Some(default.clone()));
        assert_eq!(ambient_auth_path(Some(OsStr::new("")), home), Some(default));
        assert_eq!(ambient_auth_path(Some(OsStr::new("relative")), home), None);
        assert_eq!(ambient_auth_path(None, Some(OsStr::new("relative"))), None);
        assert_eq!(ambient_auth_path(None, None), None);
    }

    #[cfg(unix)]
    #[test]
    fn codex_auth_does_not_follow_symlink_or_escape_sandbox() {
        use std::os::unix::fs::symlink;
        let home = TempDir::new();
        let outside = TempDir::new();
        fs::write(
            outside.path().join("auth.json"),
            auth_for_plan("enterprise"),
        )
        .unwrap();
        symlink(outside.path(), home.path().join(".codex")).unwrap();
        assert!(override_plan(home.path()).is_none());
        fs::remove_file(home.path().join(".codex")).unwrap();
        fs::create_dir(home.path().join(".codex")).unwrap();
        symlink(
            outside.path().join("auth.json"),
            home.path().join(".codex/auth.json"),
        )
        .unwrap();
        assert!(override_plan(home.path()).is_none());
    }
}
