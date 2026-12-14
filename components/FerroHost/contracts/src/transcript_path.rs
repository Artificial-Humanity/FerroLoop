use std::fs;
use std::path::{Path, PathBuf};

use crate::VendorAdapterError;

/// Validate that a JSONL transcript is a regular file directly under
/// `<home>/<vendor_home>/projects/<project_slug>/` and return its canonical path.
/// The file and the three directories below the home must not be symlinks.
pub fn validate_project_jsonl_transcript(
    transcript_path: &Path,
    vendor: &str,
    vendor_label: &str,
    vendor_home: &str,
) -> Result<PathBuf, VendorAdapterError> {
    let reject = |reason: String| VendorAdapterError::Transport {
        vendor: vendor.into(),
        reason,
    };

    if transcript_path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
        return Err(reject(format!(
            "refusing non-JSONL {vendor_label} transcript path {}",
            transcript_path.display()
        )));
    }

    let file_meta = fs::symlink_metadata(transcript_path).map_err(|e| {
        reject(format!(
            "failed to stat {vendor_label} transcript {}: {e}",
            transcript_path.display()
        ))
    })?;
    if file_meta.file_type().is_symlink() || !file_meta.file_type().is_file() {
        return Err(reject(format!(
            "refusing symlink or non-regular {vendor_label} transcript {}",
            transcript_path.display()
        )));
    }

    let project_dir = transcript_path.parent().ok_or_else(|| {
        reject(format!(
            "{vendor_label} transcript path {} has no project directory parent",
            transcript_path.display()
        ))
    })?;
    let projects_dir = project_dir.parent().ok_or_else(|| {
        reject(format!(
            "{vendor_label} transcript path {} is not under {vendor_home}/projects",
            transcript_path.display()
        ))
    })?;
    let vendor_dir = projects_dir.parent().ok_or_else(|| {
        reject(format!(
            "{vendor_label} transcript path {} is not under {vendor_home}/projects",
            transcript_path.display()
        ))
    })?;

    if projects_dir.file_name().and_then(|n| n.to_str()) != Some("projects")
        || vendor_dir.file_name().and_then(|n| n.to_str()) != Some(vendor_home)
    {
        return Err(reject(format!(
            "refusing {vendor_label} transcript {} outside {vendor_home}/projects/<project_slug>",
            transcript_path.display()
        )));
    }

    for dir in [vendor_dir, projects_dir, project_dir] {
        let meta = fs::symlink_metadata(dir).map_err(|e| {
            reject(format!(
                "failed to stat {vendor_label} transcript ancestor {}: {e}",
                dir.display()
            ))
        })?;
        if meta.file_type().is_symlink() || !meta.file_type().is_dir() {
            return Err(reject(format!(
                "refusing symlink or non-directory ancestor {} for {vendor_label} transcript {}",
                dir.display(),
                transcript_path.display()
            )));
        }
    }

    let canonical_projects_dir = fs::canonicalize(projects_dir).map_err(|e| {
        reject(format!(
            "failed to canonicalize {vendor_label} projects directory {}: {e}",
            projects_dir.display()
        ))
    })?;
    let canonical_transcript = fs::canonicalize(transcript_path).map_err(|e| {
        reject(format!(
            "failed to canonicalize {vendor_label} transcript {}: {e}",
            transcript_path.display()
        ))
    })?;

    if !canonical_transcript.starts_with(&canonical_projects_dir)
        || canonical_transcript.parent().and_then(|p| p.parent())
            != Some(canonical_projects_dir.as_path())
    {
        return Err(reject(format!(
            "{vendor_label} transcript {} does not canonicalize directly under {}",
            transcript_path.display(),
            canonical_projects_dir.display()
        )));
    }

    Ok(canonical_transcript)
}
