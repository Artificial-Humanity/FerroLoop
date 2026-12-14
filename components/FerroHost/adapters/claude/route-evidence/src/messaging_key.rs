use std::fs;
use std::path::{Path, PathBuf};

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::sessions_root;

/// Find the native key for this socket, falling back to the first matching PID filename.
pub fn resolve_claude_key_path(
    sessions_dir: &Path,
    pid: u32,
    socket_path: &Path,
) -> Option<PathBuf> {
    let canonical = fs::canonicalize(socket_path).unwrap_or_else(|_| socket_path.to_path_buf());
    let digest = Sha256::digest(canonical.to_string_lossy().as_bytes());
    let exact = sessions_dir.join(format!("{pid}.{digest:x}.key"));
    if exact.exists() {
        return Some(exact);
    }
    // Directory order is unspecified. Choose the same fallback for the same native filenames.
    let prefix = format!("{pid}.");
    let mut matches: Vec<PathBuf> = fs::read_dir(sessions_dir)
        .ok()?
        .flatten()
        .map(|entry| entry.path())
        .filter(|p| {
            p.file_name()
                .and_then(|s| s.to_str())
                .is_some_and(|name| name.starts_with(&prefix) && name.ends_with(".key"))
        })
        .collect();
    matches.sort();
    matches.into_iter().next()
}

/// Read the parsed native key at the explicit file or the selected file under the supplied home.
pub fn read_claude_key(
    pid: u32,
    socket_path: &Path,
    key_path: Option<&Path>,
    home: Option<&Path>,
) -> Result<(PathBuf, Value), String> {
    let resolved_key = key_path
        .filter(|p| p.is_file())
        .map(Path::to_path_buf)
        .or_else(|| resolve_claude_key_path(&sessions_root(home?), pid, socket_path));
    let Some(kpath) = resolved_key else {
        return Err(format!(
            "missing claude session key file for pid {pid} ({})",
            socket_path.display()
        ));
    };
    let key_raw = fs::read_to_string(&kpath)
        .map_err(|e| format!("failed to read {}: {e}", kpath.display()))?;
    let key_json = serde_json::from_str(&key_raw)
        .map_err(|e| format!("invalid JSON in {}: {e}", kpath.display()))?;
    Ok((kpath, key_json))
}
