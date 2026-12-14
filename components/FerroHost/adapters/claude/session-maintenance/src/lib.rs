//! Native transcript lookup, tail repair, and post-compaction context for Claude Code.

use std::fs;
use std::path::{Path, PathBuf};

use ferrohost_claude_terminal::{validate_session_id, validate_transcript_path};
use ferrohost_contracts::{PostCompactionContext, VendorAdapterError};
use serde_json::Value;

/// Maximum Claude `.jsonl` transcript file size (64 MiB) accepted by
/// [`estimate_claude_post_compaction_context`].
pub const MAX_CLAUDE_TRANSCRIPT_READ_BYTES: u64 = 64 * 1024 * 1024;

/// Maximum backward tail window (2 MiB) scanned by [`repair_claude_session_transcript_tail`].
pub const MAX_CLAUDE_TAIL_REPAIR_SCAN_BYTES: u64 = 2 * 1024 * 1024;

/// Locate `<vendor_session_id>.jsonl` under `<home_dir>/.claude/projects/*/` (and optionally
/// `<home_dir>/.claude/archived/*/`), sorted deterministically by project directory name.
pub fn find_claude_session_transcript_path(
    home_dir: &Path,
    vendor_session_id: &str,
    include_archived: bool,
) -> Result<Option<PathBuf>, VendorAdapterError> {
    let op = if include_archived {
        "find_transcript"
    } else {
        "find_active_transcript"
    };
    let session_id = validate_session_id(vendor_session_id, op)?;
    let target_file = format!("{session_id}.jsonl");
    let claude_dir = home_dir.join(".claude");
    let Ok(claude_meta) = fs::symlink_metadata(&claude_dir) else {
        return Ok(None);
    };
    if claude_meta.file_type().is_symlink() || !claude_meta.file_type().is_dir() {
        return Ok(None);
    }
    let buckets: &[&str] = if include_archived {
        &["projects", "archived"]
    } else {
        &["projects"]
    };
    for bucket in buckets {
        let root = claude_dir.join(bucket);
        let Ok(root_meta) = fs::symlink_metadata(&root) else {
            continue;
        };
        if root_meta.file_type().is_symlink() || !root_meta.file_type().is_dir() {
            continue;
        }
        let Ok(entries) = fs::read_dir(&root) else {
            continue;
        };
        let mut subdirs: Vec<PathBuf> = entries
            .flatten()
            .map(|e| e.path())
            .filter(|p| {
                fs::symlink_metadata(p)
                    .map(|m| !m.file_type().is_symlink() && m.file_type().is_dir())
                    .unwrap_or(false)
            })
            .collect();
        subdirs.sort();
        for proj_dir in subdirs {
            let candidate = proj_dir.join(&target_file);
            if fs::symlink_metadata(&candidate)
                .map(|m| !m.file_type().is_symlink() && m.file_type().is_file())
                .unwrap_or(false)
            {
                return Ok(Some(candidate));
            }
        }
    }
    Ok(None)
}

/// Locate the active `<vendor_session_id>.jsonl` strictly under `<home_dir>/.claude/projects/*/`.
pub fn find_claude_active_session_transcript_path(
    home_dir: &Path,
    vendor_session_id: &str,
) -> Result<Option<PathBuf>, VendorAdapterError> {
    find_claude_session_transcript_path(home_dir, vendor_session_id, false)
}

fn write_torn_tail_backup(
    transcript_path: &Path,
    removed_bytes: &[u8],
) -> Result<PathBuf, VendorAdapterError> {
    use std::io::Write;
    let parent = transcript_path
        .parent()
        .ok_or_else(|| VendorAdapterError::Transport {
            vendor: "claude".into(),
            reason: format!(
                "Claude transcript {} has no parent directory for backup",
                transcript_path.display()
            ),
        })?;
    let file_name = transcript_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| VendorAdapterError::Transport {
            vendor: "claude".into(),
            reason: format!(
                "Claude transcript {} has invalid file name",
                transcript_path.display()
            ),
        })?;
    let ts_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);

    for attempt in 0u32..1000 {
        let backup_name = if attempt == 0 {
            format!("{file_name}.fl-torn-tail-{ts_ms}")
        } else {
            format!("{file_name}.fl-torn-tail-{ts_ms}-{attempt}")
        };
        let backup_path = parent.join(backup_name);
        let mut opts = fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            opts.mode(0o600);
        }
        match opts.open(&backup_path) {
            Ok(mut backup_file) => {
                backup_file.write_all(removed_bytes).map_err(|e| {
                    VendorAdapterError::Transport {
                        vendor: "claude".into(),
                        reason: format!(
                            "failed to write torn tail backup {}: {e}",
                            backup_path.display()
                        ),
                    }
                })?;
                backup_file
                    .sync_all()
                    .map_err(|e| VendorAdapterError::Transport {
                        vendor: "claude".into(),
                        reason: format!(
                            "failed to fsync torn tail backup {}: {e}",
                            backup_path.display()
                        ),
                    })?;
                return Ok(backup_path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => {
                return Err(VendorAdapterError::Transport {
                    vendor: "claude".into(),
                    reason: format!(
                        "failed to create torn tail backup {}: {e}",
                        backup_path.display()
                    ),
                });
            }
        }
    }

    Err(VendorAdapterError::Transport {
        vendor: "claude".into(),
        reason: format!(
            "exhausted torn tail backup filenames for {}",
            transcript_path.display()
        ),
    })
}

/// Inspect only a bounded tail window of a Claude `.jsonl` transcript and, when the final
/// non-empty line is torn after at least one complete valid JSONL line, save the torn tail to
/// `<transcript>.fl-torn-tail-<ts>` (`0600`) and truncate + `fsync` the transcript back to the
/// last complete valid JSON line.
pub fn repair_claude_session_transcript_tail(
    transcript_path: &Path,
) -> Result<usize, VendorAdapterError> {
    use std::io::{Read, Seek, SeekFrom};

    validate_transcript_path(transcript_path)?;

    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(transcript_path)
        .map_err(|e| VendorAdapterError::Transport {
            vendor: "claude".into(),
            reason: format!(
                "failed to open Claude transcript {} for tail repair: {e}",
                transcript_path.display()
            ),
        })?;
    let file_len = file
        .metadata()
        .map_err(|e| VendorAdapterError::Transport {
            vendor: "claude".into(),
            reason: format!(
                "failed to stat Claude transcript {}: {e}",
                transcript_path.display()
            ),
        })?
        .len();
    if file_len == 0 {
        return Err(VendorAdapterError::Transport {
            vendor: "claude".into(),
            reason: "transcript is empty".into(),
        });
    }

    let scan_start = file_len.saturating_sub(MAX_CLAUDE_TAIL_REPAIR_SCAN_BYTES);
    file.seek(SeekFrom::Start(scan_start))
        .map_err(|e| VendorAdapterError::Transport {
            vendor: "claude".into(),
            reason: format!(
                "failed to seek Claude transcript {}: {e}",
                transcript_path.display()
            ),
        })?;
    let scan_len = (file_len - scan_start) as usize;
    let mut buf = Vec::with_capacity(scan_len);
    (&mut file)
        .take(scan_len as u64)
        .read_to_end(&mut buf)
        .map_err(|e| VendorAdapterError::Transport {
            vendor: "claude".into(),
            reason: format!(
                "failed to read Claude transcript {}: {e}",
                transcript_path.display()
            ),
        })?;

    let mut spans: Vec<(usize, usize)> = Vec::new();
    let mut pos = 0;
    while pos < buf.len() {
        let next_end = match buf[pos..].iter().position(|&b| b == b'\n') {
            Some(rel) => pos + rel + 1,
            None => buf.len(),
        };
        spans.push((pos, next_end));
        pos = next_end;
    }

    let is_valid_json_span = |start: usize, end: usize| -> Option<bool> {
        let trimmed = buf[start..end].trim_ascii();
        if trimmed.is_empty() {
            return None;
        }
        let valid = serde_json::from_slice::<Value>(trimmed).is_ok();
        Some(valid)
    };

    let Some((last_non_empty_idx, last_is_valid)) = spans
        .iter()
        .enumerate()
        .rev()
        .find_map(|(idx, &(s, e))| is_valid_json_span(s, e).map(|v| (idx, v)))
    else {
        return Err(VendorAdapterError::Transport {
            vendor: "claude".into(),
            reason: "transcript contains zero valid JSONL lines".into(),
        });
    };

    if last_is_valid {
        return Ok(0);
    }

    if scan_start > 0 && last_non_empty_idx == 0 {
        return Err(VendorAdapterError::Transport {
            vendor: "claude".into(),
            reason: "transcript has no valid JSONL lines before torn tail within scan window"
                .into(),
        });
    }

    let min_idx = usize::from(scan_start > 0);
    let Some(rel_truncate_to) = spans[min_idx..last_non_empty_idx]
        .iter()
        .rev()
        .find_map(|&(s, e)| (is_valid_json_span(s, e) == Some(true)).then_some(e))
    else {
        return Err(VendorAdapterError::Transport {
            vendor: "claude".into(),
            reason: "transcript has no valid JSONL lines before torn tail".into(),
        });
    };

    let truncate_to = scan_start + (rel_truncate_to as u64);
    if truncate_to == 0 {
        return Err(VendorAdapterError::Transport {
            vendor: "claude".into(),
            reason: "transcript has no valid JSONL lines before torn tail".into(),
        });
    }

    let removed_bytes = &buf[rel_truncate_to..];
    write_torn_tail_backup(transcript_path, removed_bytes)?;

    file.set_len(truncate_to)
        .map_err(|e| VendorAdapterError::Transport {
            vendor: "claude".into(),
            reason: format!(
                "failed to truncate torn Claude transcript {}: {e}",
                transcript_path.display()
            ),
        })?;
    file.sync_all().map_err(|e| VendorAdapterError::Transport {
        vendor: "claude".into(),
        reason: format!(
            "failed to fsync repaired Claude transcript {}: {e}",
            transcript_path.display()
        ),
    })?;

    Ok(removed_bytes.len())
}

/// Return a Claude queued prompt attachment only for conversational human or peer input.
pub fn claude_queued_prompt(val: &Value) -> Option<&Value> {
    if val.get("isSidechain").and_then(Value::as_bool) == Some(true)
        || val.get("type").and_then(Value::as_str) != Some("attachment")
    {
        return None;
    }
    val.get("attachment").filter(|attachment| {
        attachment.get("type").and_then(Value::as_str) == Some("queued_command")
            && attachment.get("commandMode").and_then(Value::as_str) == Some("prompt")
            && attachment
                .get("prompt")
                .is_some_and(|p| p.is_string() || p.is_array())
            && matches!(
                attachment.pointer("/origin/kind").and_then(Value::as_str),
                Some("human" | "peer")
            )
    })
}

/// Display evidence from a conversational queued prompt attachment.
pub struct ClaudeQueuedPromptEvidence<'a> {
    pub prompt: &'a Value,
    pub timestamp: Option<&'a str>,
}

pub fn claude_queued_prompt_evidence(val: &Value) -> Option<ClaudeQueuedPromptEvidence<'_>> {
    let attachment = claude_queued_prompt(val)?;
    Some(ClaudeQueuedPromptEvidence {
        prompt: attachment.get("prompt")?,
        timestamp: attachment.get("timestamp").and_then(Value::as_str),
    })
}

// Match the hub's text extraction for queued prompt blocks. Thinking and tool calls
// are not conversational text; nested tool results may contain further text blocks.
fn extract_queued_prompt_text(content: &Value, parts: &mut Vec<String>) {
    match content {
        Value::String(s) if !s.trim().is_empty() => parts.push(s.trim().to_string()),
        Value::Array(items) => {
            for item in items {
                match item {
                    Value::String(s) if !s.trim().is_empty() => parts.push(s.trim().to_string()),
                    Value::Object(map) => {
                        let kind = map.get("type").and_then(Value::as_str).unwrap_or("");
                        let text = match kind {
                            "thinking" | "tool_use" | "tool_call" => None,
                            "tool_result" => {
                                if let Some(nested) = map.get("content") {
                                    extract_queued_prompt_text(nested, parts);
                                }
                                None
                            }
                            "text" => map.get("text"),
                            _ => map.get("text").or_else(|| map.get("content")),
                        };
                        if let Some(text) = text.and_then(Value::as_str)
                            && !text.trim().is_empty()
                        {
                            parts.push(text.trim().to_string());
                        }
                    }
                    _ => {}
                }
            }
        }
        _ => {}
    }
}

/// Extract displayable text / tool summary content from a Claude JSONL record.
pub fn extract_claude_message_content(val: &Value) -> String {
    if let Some(prompt) = claude_queued_prompt(val).and_then(|attachment| attachment.get("prompt"))
    {
        let mut parts = Vec::new();
        extract_queued_prompt_text(prompt, &mut parts);
        return parts.join("\n");
    }
    let Some(content) = val
        .get("content")
        .or_else(|| val.pointer("/message/content"))
    else {
        if let Some(s) = val
            .get("result")
            .or_else(|| val.get("text"))
            .and_then(Value::as_str)
        {
            return s.trim().to_string();
        }
        return String::new();
    };
    match content {
        Value::String(s) => s.trim().to_string(),
        Value::Array(blocks) => {
            let mut parts = Vec::new();
            for block in blocks {
                let btype = block.get("type").and_then(Value::as_str).unwrap_or("");
                match btype {
                    "text" => {
                        if let Some(t) = block.get("text").and_then(Value::as_str)
                            && !t.trim().is_empty()
                        {
                            parts.push(t.trim().to_string());
                        }
                    }
                    "tool_result" => {
                        if let Some(c) = block.get("content") {
                            match c {
                                Value::String(s) if !s.trim().is_empty() => {
                                    parts.push(s.trim().to_string());
                                }
                                Value::Array(arr) => {
                                    for item in arr {
                                        if let Some(t) = item.get("text").and_then(Value::as_str)
                                            && !t.trim().is_empty()
                                        {
                                            parts.push(t.trim().to_string());
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    "tool_use" => {
                        if let Some(name) = block.get("name").and_then(Value::as_str)
                            && !name.trim().is_empty()
                        {
                            parts.push(format!("[tool_use:{name}]"));
                        }
                    }
                    _ => {}
                }
            }
            parts.join("\n")
        }
        _ => String::new(),
    }
}

/// Returns `true` for non-conversational Claude JSONL telemetry/snapshot record types.
pub fn is_claude_skipped_record_type(record_type: &str) -> bool {
    record_type.starts_with("api-request")
        || record_type.starts_with("file-history-")
        || matches!(
            record_type,
            "attachment"
                | "queue-operation"
                | "last-prompt"
                | "file-history-snapshot"
                | "mode"
                | "permission-mode"
                | "atis-latch"
                | "bridge-session"
                | "cost-state"
                | "ai-title"
                | "tools-used"
                | "summary"
        )
}

/// Classify a Claude JSONL record into a normalized conversational role (`"user"`, `"assistant"`,
/// `"tool"`, `"system"`), excluding sidechains and skipped telemetry record types.
pub fn classify_claude_turn_role(val: &Value) -> Option<String> {
    let obj = val.as_object()?;
    if obj.get("isSidechain").and_then(Value::as_bool) == Some(true) {
        return None;
    }
    if claude_queued_prompt(val).is_some() {
        return Some("user".to_string());
    }
    if let Some(t) = obj.get("type").and_then(Value::as_str)
        && is_claude_skipped_record_type(t)
    {
        return None;
    }
    let raw_role = obj
        .get("role")
        .and_then(Value::as_str)
        .or_else(|| val.pointer("/message/role").and_then(Value::as_str))
        .or_else(|| obj.get("type").and_then(Value::as_str))?;

    let mut role = match raw_role.trim().to_ascii_lowercase().as_str() {
        "user" | "human" => "user".to_string(),
        "assistant" | "model" | "result" | "reasoning" => "assistant".to_string(),
        "tool" | "tool_result" => "tool".to_string(),
        "system" => "system".to_string(),
        _ => return None,
    };

    if role == "user" {
        if obj.get("isCompactSummary").and_then(Value::as_bool) == Some(true)
            || obj.get("synthetic_reason").is_some()
        {
            role = "system".to_string();
        } else if let Some(arr) = obj
            .get("content")
            .or_else(|| val.pointer("/message/content"))
            .and_then(Value::as_array)
            && !arr.is_empty()
            && arr
                .iter()
                .all(|item| item.get("type").and_then(Value::as_str) == Some("tool_result"))
        {
            role = "tool".to_string();
        }
    }

    Some(role)
}

/// Estimate post-compaction active context tokens, conversational byte volume, latest real model
/// ID, normalized turn count, and persisted Remote Control `bridgeSessionId` from a Claude
/// `.jsonl` transcript file without modifying the file on disk.
///
/// A torn trailing non-empty line at EOF is ignored for estimation; any non-trailing corrupt line
/// or a transcript with zero valid JSONL lines returns an error.
pub fn estimate_claude_post_compaction_context(
    transcript_path: &Path,
) -> Result<PostCompactionContext, VendorAdapterError> {
    use std::io::{BufRead, BufReader, Read};

    validate_transcript_path(transcript_path)?;

    let file = fs::File::open(transcript_path).map_err(|e| VendorAdapterError::Transport {
        vendor: "claude".into(),
        reason: format!(
            "failed to open Claude transcript {}: {e}",
            transcript_path.display()
        ),
    })?;
    let file_len = file
        .metadata()
        .map_err(|e| VendorAdapterError::Transport {
            vendor: "claude".into(),
            reason: format!(
                "failed to stat Claude transcript {}: {e}",
                transcript_path.display()
            ),
        })?
        .len();
    if file_len > MAX_CLAUDE_TRANSCRIPT_READ_BYTES {
        return Err(VendorAdapterError::Transport {
            vendor: "claude".into(),
            reason: format!(
                "Claude transcript {} exceeds maximum size ({} > {} bytes)",
                transcript_path.display(),
                file_len,
                MAX_CLAUDE_TRANSCRIPT_READ_BYTES
            ),
        });
    }

    let mut reader = BufReader::new(file.take(MAX_CLAUDE_TRANSCRIPT_READ_BYTES + 1));
    let mut line_buf: Vec<u8> = Vec::new();
    let mut total_read: u64 = 0;

    let mut valid_json_lines: usize = 0;
    let mut saw_invalid_line: bool = false;
    let mut turn_count: usize = 0;
    let mut latest_model: Option<String> = None;
    let mut bridge_session_id: Option<String> = None;
    let mut last_compact_post_tokens: Option<u64> = None;
    let mut post_compact_assistant_tokens: Option<u64> = None;
    let mut post_compact_conversational_bytes: u64 = 0;

    loop {
        line_buf.clear();
        let n =
            reader
                .read_until(b'\n', &mut line_buf)
                .map_err(|e| VendorAdapterError::Transport {
                    vendor: "claude".into(),
                    reason: format!(
                        "failed to read Claude transcript {}: {e}",
                        transcript_path.display()
                    ),
                })?;
        if n == 0 {
            break;
        }
        total_read = total_read.saturating_add(n as u64);
        if total_read > MAX_CLAUDE_TRANSCRIPT_READ_BYTES {
            return Err(VendorAdapterError::Transport {
                vendor: "claude".into(),
                reason: format!(
                    "Claude transcript {} exceeds maximum size ({} bytes)",
                    transcript_path.display(),
                    MAX_CLAUDE_TRANSCRIPT_READ_BYTES
                ),
            });
        }

        let no_nl = line_buf.strip_suffix(b"\n").unwrap_or(&line_buf);
        let no_cr = no_nl.strip_suffix(b"\r").unwrap_or(no_nl);
        let trimmed = no_cr.trim_ascii();
        if trimmed.is_empty() {
            continue;
        }

        if saw_invalid_line {
            return Err(VendorAdapterError::Transport {
                vendor: "claude".into(),
                reason: format!(
                    "Claude transcript {} contains corrupt non-trailing JSONL line",
                    transcript_path.display()
                ),
            });
        }

        let Ok(val) = serde_json::from_slice::<Value>(trimmed) else {
            saw_invalid_line = true;
            continue;
        };

        valid_json_lines += 1;

        if classify_claude_turn_role(&val).is_some()
            && !extract_claude_message_content(&val).is_empty()
        {
            turn_count += 1;
        }

        if val.get("isSidechain").and_then(Value::as_bool) == Some(true) {
            continue;
        }

        let record_type = val.get("type").and_then(Value::as_str).unwrap_or("");

        if record_type == "bridge-session" {
            if let Some(bsid) = val
                .get("bridgeSessionId")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                bridge_session_id = Some(bsid.to_string());
            }
            continue;
        }

        if record_type == "system"
            && val.get("subtype").and_then(Value::as_str) == Some("compact_boundary")
        {
            last_compact_post_tokens = val
                .pointer("/compactMetadata/postTokens")
                .and_then(Value::as_u64)
                .filter(|&n| n > 0);
            post_compact_assistant_tokens = None;
            post_compact_conversational_bytes = 0;
            continue;
        }

        if matches!(record_type, "user" | "assistant") || claude_queued_prompt(&val).is_some() {
            post_compact_conversational_bytes =
                post_compact_conversational_bytes.saturating_add(no_cr.len() as u64);
        }

        if record_type == "assistant" {
            let model_opt = val
                .pointer("/message/model")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if model_opt != Some("<synthetic>") {
                if let Some(m) = model_opt {
                    latest_model = Some(m.to_string());
                }
                if let Some(usage) = val.pointer("/message/usage") {
                    let input = usage
                        .get("input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let cache_creation = usage
                        .get("cache_creation_input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let cache_read = usage
                        .get("cache_read_input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let total = input
                        .saturating_add(cache_creation)
                        .saturating_add(cache_read);
                    if total > 0 {
                        post_compact_assistant_tokens = Some(total);
                    }
                }
            }
        }
    }

    if valid_json_lines == 0 {
        return Err(VendorAdapterError::Transport {
            vendor: "claude".into(),
            reason: "transcript contains zero valid JSONL lines".into(),
        });
    }

    Ok(PostCompactionContext {
        turn_count,
        latest_model,
        active_context_tokens: post_compact_assistant_tokens.or(last_compact_post_tokens),
        post_compact_conversational_bytes,
        bridge_session_id,
    })
}
