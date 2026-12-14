//! Native endpoint, CLI arguments, and command recognition for delivering input to Codex.

use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};

use super::CODEX_BINARY;

/// Control socket relative to `CODEX_HOME` or `~/.codex`.
pub const CODEX_CONTROL_SOCKET_REL: &str = "app-server-control/app-server-control.sock";

/// Why the native control socket path could not be resolved.
#[derive(Debug, PartialEq, Eq)]
pub enum CodexControlSocketError {
    /// A nonempty configured Codex home was relative.
    RelativeCodexHome(PathBuf),
    /// No socket override or nonempty home was supplied.
    MissingHome,
}

impl fmt::Display for CodexControlSocketError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RelativeCodexHome(path) => {
                write!(
                    f,
                    "CODEX_HOME must be an absolute path, got `{}`",
                    path.display()
                )
            }
            Self::MissingHome => f.write_str(
                "cannot locate the Codex app-server control socket: \
                 set FL_WIRE_CODEX_CONTROL_SOCK, CODEX_HOME or HOME",
            ),
        }
    }
}

impl std::error::Error for CodexControlSocketError {}

/// Resolve the native control socket from explicit, configured home, or default home paths.
pub fn resolve_codex_control_socket(
    sock_override: Option<&OsStr>,
    codex_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Result<PathBuf, String> {
    resolve_codex_control_socket_path(sock_override, codex_home, home)
        .map_err(|err| err.to_string())
}

/// Resolve the native control socket with a structured failure for caller diagnostics.
pub fn resolve_codex_control_socket_path(
    sock_override: Option<&OsStr>,
    codex_home: Option<&OsStr>,
    home: Option<&OsStr>,
) -> Result<PathBuf, CodexControlSocketError> {
    fn non_empty(value: Option<&OsStr>) -> Option<&OsStr> {
        value.filter(|value| !value.is_empty())
    }
    if let Some(socket) = non_empty(sock_override) {
        return Ok(PathBuf::from(socket));
    }
    if let Some(dir) = non_empty(codex_home) {
        let dir = Path::new(dir);
        // A relative path would resolve against the daemon's working directory.
        if !dir.is_absolute() {
            return Err(CodexControlSocketError::RelativeCodexHome(dir.to_owned()));
        }
        return Ok(dir.join(CODEX_CONTROL_SOCKET_REL));
    }
    if let Some(dir) = non_empty(home) {
        return Ok(Path::new(dir).join(".codex").join(CODEX_CONTROL_SOCKET_REL));
    }
    Err(CodexControlSocketError::MissingHome)
}

/// Return the primary queue executable and its optional home-relative fallback.
///
/// A supplied override is the sole candidate, including an empty or non-Unicode value.
/// The caller checks whether the fallback exists and applies its executable admission rules.
pub fn queue_binary_candidates(
    binary_override: Option<&OsStr>,
    home: Option<&OsStr>,
) -> (PathBuf, Option<PathBuf>) {
    if let Some(binary) = binary_override {
        return (PathBuf::from(binary), None);
    }
    let fallback = home.map(|dir| Path::new(dir).join(".local").join("bin").join(CODEX_BINARY));
    (PathBuf::from(CODEX_BINARY), fallback)
}

/// Render the native queue arguments, preserving thread ID and message as distinct arguments.
pub fn queue_args<'a>(thread_id: &'a str, text: &'a str) -> [&'a str; 5] {
    ["queue", "--thread", thread_id, "--message", text]
}

/// Recognize a standalone Codex compaction command.
pub fn is_compact_command(text: &str) -> bool {
    text.trim().eq_ignore_ascii_case("/compact")
}

/// Recognize a standalone Codex session reset command.
pub fn is_session_reset_command(text: &str) -> bool {
    let command = text.trim();
    command.eq_ignore_ascii_case("/new") || command.eq_ignore_ascii_case("/clear")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn standalone_commands_allow_unicode_whitespace_and_ascii_case() {
        for (text, compact, reset) in [
            ("/compact", true, false),
            ("\u{2003}/CoMpAcT\u{a0}\n", true, false),
            (" /NeW\t", false, true),
            ("\u{a0}/ClEaR\u{2003}", false, true),
            ("", false, false),
            ("prefix /compact", false, false),
            ("/compact now", false, false),
            ("/compaçt", false, false),
            ("/new thread", false, false),
            ("/clearance", false, false),
        ] {
            assert_eq!(is_compact_command(text), compact, "{text:?}");
            assert_eq!(is_session_reset_command(text), reset, "{text:?}");
        }
    }

    #[test]
    fn queue_candidates_keep_override_and_home_paths_lexical() {
        let home = OsStr::new("relative/../home with spaces");
        assert_eq!(
            queue_binary_candidates(None, Some(home)),
            (
                PathBuf::from("codex"),
                Some(PathBuf::from(
                    "relative/../home with spaces/.local/bin/codex"
                ))
            )
        );
        assert_eq!(
            queue_binary_candidates(None, Some(OsStr::new(""))),
            (
                PathBuf::from("codex"),
                Some(PathBuf::from(".local/bin/codex"))
            )
        );
        assert_eq!(
            queue_binary_candidates(None, None),
            (PathBuf::from("codex"), None)
        );
        for binary in ["", " ./custom codex "] {
            assert_eq!(
                queue_binary_candidates(Some(OsStr::new(binary)), Some(home)),
                (PathBuf::from(binary), None)
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn queue_candidates_keep_non_unicode_override_bytes() {
        use std::os::unix::ffi::OsStrExt;

        let binary = OsStr::from_bytes(b"custom-\xff");
        assert_eq!(
            queue_binary_candidates(Some(binary), Some(OsStr::new("/home/u"))),
            (PathBuf::from(binary), None)
        );
    }
}
