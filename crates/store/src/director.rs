//! Store transaction inputs and validation for staged Owner Director edits.

use std::collections::BTreeMap;

use fl_core::agent::AreaRecord;
use fl_core::at::At;
use fl_core::authority::{
    AreaTreeError, AuthorityAudit, DirectorSetting, ParentLinkError, parent_chain, relink_area,
};
use fl_core::store::StoreError;
use serde_json::{Map, Value};
use thiserror::Error;

use crate::FORMAT_WITH_AREA_PARENT;

/// An Owner edit prepared and committed against one store snapshot.
pub enum DirectorEdit {
    Setting(Map<String, Value>),
    Parent {
        area: String,
        parent: Option<String>,
        raise_format: bool,
    },
}

/// The saved setting or area after the change and audit both commit.
#[derive(Debug)]
pub enum DirectorChange {
    Setting(DirectorSetting),
    Parent(AreaRecord),
}

#[derive(Debug, Error)]
pub enum DirectorEditError {
    #[error("{0}")]
    InvalidSetting(String),
    #[error("Director review activation is unavailable in this release")]
    ActivationUnavailable,
    #[error("Workspace area `{0}` must have no parent")]
    WorkspaceHasParent(String),
    #[error("`workspace_node`: unknown area `{0}`")]
    UnknownWorkspace(String),
    #[error(transparent)]
    ParentLink(#[from] ParentLinkError),
    #[error("a parent link requires format consent")]
    FormatConsent(Option<u64>),
    #[error(transparent)]
    Store(#[from] StoreError),
}

pub(crate) struct DirectorPlan {
    pub change: DirectorChange,
    pub audit: AuthorityAudit,
}

impl DirectorEdit {
    pub(crate) fn plan(
        &self,
        at: &At,
        by: &str,
        read_setting: impl FnOnce() -> Result<DirectorSetting, StoreError>,
        read_area: impl FnOnce(&str) -> Result<Option<AreaRecord>, StoreError>,
        list_areas: impl FnOnce() -> Result<Vec<AreaRecord>, StoreError>,
        format_version: impl FnOnce() -> Result<Option<u64>, StoreError>,
    ) -> Result<DirectorPlan, DirectorEditError> {
        let (change, kind, area, before, after) = match self {
            Self::Setting(patch) => {
                // The Owner can repair a stored setting that no longer reads.
                let before = read_setting().ok();
                let mut value = encode(before.clone().unwrap_or_default())?;
                value
                    .as_object_mut()
                    .expect("DirectorSetting serializes as an object")
                    .extend(patch.clone());
                let setting = serde_json::from_value::<DirectorSetting>(value)
                    .map_err(|e| format!("invalid Director setting: {e}"))
                    .and_then(DirectorSetting::validated)
                    .map_err(DirectorEditError::InvalidSetting)?;
                if setting.enabled() {
                    return Err(DirectorEditError::ActivationUnavailable);
                }
                if let Some(key) = &setting.workspace_node {
                    match read_area(key)? {
                        Some(area) if area.parent.is_some() => {
                            return Err(DirectorEditError::WorkspaceHasParent(key.clone()));
                        }
                        Some(_) => {}
                        None => return Err(DirectorEditError::UnknownWorkspace(key.clone())),
                    }
                }
                let after = encode(&setting)?;
                (
                    DirectorChange::Setting(setting),
                    "director_setting",
                    None,
                    encode(before)?,
                    after,
                )
            }
            Self::Parent {
                area,
                parent,
                raise_format,
            } => {
                let areas: BTreeMap<_, _> = list_areas()?
                    .into_iter()
                    .map(|area| (area.area_key.clone(), area))
                    .collect();
                let mut record = relink_area(&areas, area, parent.as_deref())?;
                if record.parent.is_some() {
                    if read_setting()?.workspace_node.as_deref() == Some(&record.area_key) {
                        return Err(DirectorEditError::WorkspaceHasParent(record.area_key));
                    }
                    if !raise_format {
                        let found = format_version()?;
                        if found.is_none_or(|v| v < FORMAT_WITH_AREA_PARENT) {
                            return Err(DirectorEditError::FormatConsent(found));
                        }
                    }
                }
                let before = encode(
                    areas
                        .get(&record.area_key)
                        .and_then(|a| a.parent.as_deref()),
                )?;
                record.updated_at = at.clone();
                record.by = by.to_owned();
                let record = record
                    .normalized()
                    .map_err(|e| StoreError::InvalidState(e.to_string()))?;
                let after = encode(&record.parent)?;
                let key = record.area_key.clone();
                (
                    DirectorChange::Parent(record),
                    "area_parent",
                    Some(key),
                    before,
                    after,
                )
            }
        };
        Ok(DirectorPlan {
            change,
            audit: AuthorityAudit {
                change: kind.to_owned(),
                by: by.to_owned(),
                at_ms: at.unix_millis(),
                area,
                before,
                after,
            },
        })
    }
}

/// Check the final area snapshot before committing an Owner registry import.
#[cfg_attr(
    not(test),
    allow(
        dead_code,
        reason = "the Owner registry importer is integrated separately"
    )
)]
pub(crate) fn validate_registry_import_tree(
    areas: Vec<AreaRecord>,
    setting: &DirectorSetting,
) -> Result<(), StoreError> {
    let areas: BTreeMap<_, _> = areas
        .into_iter()
        .map(|area| (area.area_key.clone(), area))
        .collect();
    if let Some(key) = &setting.workspace_node {
        let workspace = areas.get(key).ok_or_else(|| {
            StoreError::InvalidState(
                "registry import leaves the configured Workspace area missing".into(),
            )
        })?;
        if workspace.parent.is_some() {
            return Err(StoreError::InvalidState(
                "registry import leaves the configured Workspace area with a parent".into(),
            ));
        }
    }
    for area in areas.values() {
        parent_chain(&areas, area).map_err(|error| {
            let message = match error {
                AreaTreeError::Cycle(_) => "registry import leaves an area parent cycle",
                AreaTreeError::UnknownParent { .. } => {
                    "registry import leaves an area with an unknown parent"
                }
                AreaTreeError::TooDeep(_) => "registry import exceeds the area parent depth limit",
            };
            StoreError::InvalidState(message.into())
        })?;
    }
    Ok(())
}

fn encode(value: impl serde::Serialize) -> Result<Value, StoreError> {
    serde_json::to_value(value).map_err(|e| StoreError::InvalidState(e.to_string()))
}

#[cfg(test)]
mod tests;
