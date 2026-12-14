use std::path::Path;
use std::time::Duration;

#[cfg(unix)]
use std::fs::{self, OpenOptions};
#[cfg(unix)]
use std::io::Write;
#[cfg(unix)]
use std::os::unix::fs::OpenOptionsExt;
#[cfg(unix)]
use std::sync::atomic::{AtomicU64, Ordering};

use super::OAuthEndpoint;

/// Prepare a private curl config for the native OAuth request and keep it
/// available until the caller's synchronous runner returns.
pub fn probe_oauth<T>(
    token: &str,
    endpoint: OAuthEndpoint,
    timeout: Duration,
    run: impl FnOnce(&Path, &[&str], Duration) -> Option<T>,
) -> Option<T> {
    if token.is_empty()
        || token
            .chars()
            .any(|ch| ch == '"' || ch == '\n' || ch == '\r' || ch == '\\')
    {
        return None;
    }
    #[cfg(unix)]
    {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let name = format!(
            "fl-hub-claude-usage-{}-{}.cfg",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        );
        let path = std::env::temp_dir().join(name);
        probe_at(token, endpoint, timeout, &path, run)
    }
    #[cfg(not(unix))]
    {
        let _ = (endpoint, timeout, run);
        None
    }
}

#[cfg(unix)]
fn probe_at<T>(
    token: &str,
    endpoint: OAuthEndpoint,
    timeout: Duration,
    path: &Path,
    run: impl FnOnce(&Path, &[&str], Duration) -> Option<T>,
) -> Option<T> {
    let curl_timeout = timeout.as_secs().to_string();
    let body = format!(
        "silent\nmax-time = {curl_timeout}\n{}",
        endpoint.curl_config_request(token)
    );
    let mut file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .mode(0o600)
        .open(path)
        .ok()?;
    let _cleanup = TempSecret(path);
    let written = file.write_all(body.as_bytes());
    drop(file);
    written.ok()?;
    run(
        Path::new("curl"),
        &[
            "--fail",
            "--silent",
            "--max-time",
            &curl_timeout,
            "--config",
            &path.to_string_lossy(),
        ],
        timeout,
    )
}

#[cfg(unix)]
struct TempSecret<'a>(&'a Path);

#[cfg(unix)]
impl Drop for TempSecret<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_file(self.0);
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;
    use std::time::{SystemTime, UNIX_EPOCH};

    use super::*;

    struct FixtureDir(PathBuf);

    impl Drop for FixtureDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn probe_preserves_colliding_file_and_cleans_up_its_own_config() {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let dir = std::env::temp_dir().join(format!(
            "ferrohost-claude-oauth-test-{}-{unique}",
            std::process::id()
        ));
        fs::create_dir(&dir).unwrap();
        let dir = FixtureDir(dir);
        let path = dir.0.join("request.cfg");
        let timeout = Duration::from_millis(3750);

        fs::write(&path, "existing config").unwrap();
        let result: Option<()> = probe_at(
            "fixture-token",
            OAuthEndpoint::Usage,
            timeout,
            &path,
            |_, _, _| panic!("a collision must stop the probe"),
        );
        assert_eq!(result, None);
        assert_eq!(fs::read_to_string(&path).unwrap(), "existing config");
        fs::remove_file(&path).unwrap();

        for result in [Some("fake response"), None] {
            let actual = probe_at(
                "fixture-token",
                OAuthEndpoint::Usage,
                timeout,
                &path,
                |program, args, deadline| {
                    assert_eq!(program, Path::new("curl"));
                    assert_eq!(
                        args,
                        [
                            "--fail",
                            "--silent",
                            "--max-time",
                            "3",
                            "--config",
                            &path.to_string_lossy()
                        ]
                    );
                    assert_eq!(deadline, timeout);
                    assert_eq!(
                        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                        0o600
                    );
                    let body = fs::read_to_string(&path).unwrap();
                    assert!(body.starts_with("silent\nmax-time = 3\n"));
                    assert!(body.ends_with("header = \"Authorization: Bearer fixture-token\"\n"));
                    result
                },
            );
            assert_eq!(actual, result);
            assert!(!path.exists());
        }
    }
}
