//! Native Antigravity CLI log discovery.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::{CLI_LOG_DIR, CURRENT_CLI_LOG, is_timestamped_cli_log, live_http_ports};

/// How many `log/cli-*.log` files [`cli_log_candidates`] offers besides `cli.log`.
const MAX_ROTATED_LOGS: usize = 8;

/// Return the current CLI log path, then rotated logs in descending modification time.
/// Equal times use descending path order. Rotated paths resolving to the current log
/// are omitted before applying the limit. Paths keep their original spelling.
pub fn cli_log_candidates(agy_dir: &Path) -> Vec<PathBuf> {
    let mut logs = vec![agy_dir.join(CURRENT_CLI_LOG)];
    let mut dated: Vec<(u64, PathBuf)> = fs::read_dir(agy_dir.join(CLI_LOG_DIR))
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| is_timestamped_cli_log(path))
        .map(|path| (modified_millis(&path), path))
        .collect();
    dated.sort_by(|a, b| b.cmp(a));
    let head = fs::canonicalize(&logs[0]).ok();
    logs.extend(
        dated
            .into_iter()
            .map(|(_, path)| path)
            .filter(|path| head.is_none() || fs::canonicalize(path).ok() != head)
            .take(MAX_ROTATED_LOGS),
    );
    logs
}

fn modified_millis(path: &Path) -> u64 {
    fs::metadata(path)
        .and_then(|meta| meta.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Read one CLI log as UTF-8 and return HTTP ports reported after its last shutdown.
pub fn read_cli_log_ports(path: &Path) -> io::Result<Vec<String>> {
    fs::read_to_string(path).map(|text| live_http_ports(&text))
}
