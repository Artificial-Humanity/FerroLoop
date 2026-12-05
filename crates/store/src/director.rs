//! Store transaction inputs and validation for staged Owner Director edits.

use std::collections::{BTreeMap, HashMap, hash_map::Entry};

use fl_core::agent::{
    AgentRecord, AmbiguousProjectAssignment, AreaRecord, ProjectAssignments, RegistryEvent,
    RegistryEventKind,
};
use fl_core::at::At;
use fl_core::authority::pr_target::{
    REPOSITORY_BINDINGS_SLUG, RepositoryBindings, RepositoryKey, TooManyRepositoryBindings,
};
use fl_core::authority::{
    AuthorityAudit, DIRECTOR_SETTING_SLUG, DirectorSetting, ParentLinkError,
    authority_runtime_args, director_setting_from_entry, relink_area,
};
use fl_core::iri::Iri;
use fl_core::state::{StateEntry, StatePayload, UpsertStateArgs, validate_slug};
use fl_core::store::StoreError;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;
use uuid::Uuid;

use crate::FORMAT_WITH_AREA_PARENT;

/// An Owner edit prepared and committed against one store snapshot.
pub enum DirectorEdit {
    Setting(Map<String, Value>),
    Parent {
        area: String,
        parent: Option<String>,
        raise_format: bool,
    },
    BindRepository {
        repository: RepositoryKey,
        area: String,
    },
    RevokeRepository {
        repository: RepositoryKey,
        area: String,
    },
}

/// The saved setting or area after the change and audit both commit.
#[derive(Debug)]
pub enum DirectorChange {
    Setting(DirectorSetting),
    Parent(AreaRecord),
    RepositoryBinding {
        repository: RepositoryKey,
        area: String,
        bound: bool,
    },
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
    #[error("project `{0}` changed while the operation was prepared; retry")]
    ProjectChanged(String),
    #[error("only an authenticated Owner can {0}; use the Owner's Hub project API")]
    ProjectOwnerRequired(&'static str),
    #[error(
        "cannot change project `{0}`: it is the configured Workspace. Clear the Workspace setting first"
    )]
    ProjectWorkspace(String),
    #[error(
        "cannot change project `{area}`: it has child `{child}`. Clear or move the child's parent link first"
    )]
    ProjectHasChild { area: String, child: String },
    #[error("project has active agents")]
    ProjectHasAgents(Vec<String>),
    #[error(transparent)]
    ProjectAmbiguousAssignment(#[from] AmbiguousProjectAssignment),
    #[error("a parent link requires format consent")]
    FormatConsent(Option<u64>),
    #[error("repository bindings require a registered, non-virtual area: `{0}`")]
    InvalidRepositoryArea(String),
    #[error("repository bindings require corroborated registry history for area `{0}`")]
    UnverifiedRepositoryArea(String),
    #[error("no such repository and area binding")]
    UnknownRepositoryBinding,
    #[error(transparent)]
    TooManyRepositoryBindings(#[from] TooManyRepositoryBindings),
    #[error(transparent)]
    Store(#[from] StoreError),
}

pub(crate) struct DirectorPlan {
    pub change: DirectorChange,
    pub audit: AuthorityAudit,
    pub state_write: Option<(&'static str, Value)>,
}

impl DirectorEdit {
    pub(crate) fn plan(
        &self,
        actor: (&At, &str),
        read_runtime: impl FnOnce(&str) -> Result<Option<StateEntry>, StoreError>,
        read_area: impl FnOnce(&str) -> Result<Option<AreaRecord>, StoreError>,
        list_areas: impl FnOnce() -> Result<Vec<AreaRecord>, StoreError>,
        format_version: impl FnOnce() -> Result<Option<u64>, StoreError>,
        read_area_event: impl FnOnce(&AreaRecord) -> Result<Option<Iri>, StoreError>,
    ) -> Result<DirectorPlan, DirectorEditError> {
        let (at, by) = actor;
        let (change, kind, area, before, after, state_write) = match self {
            Self::Setting(patch) => {
                // The Owner can repair a stored setting that no longer reads.
                let before = read_runtime(DIRECTOR_SETTING_SLUG)
                    .and_then(director_setting_from_entry)
                    .ok();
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
                    after.clone(),
                    Some((DIRECTOR_SETTING_SLUG, after)),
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
                    let setting =
                        director_setting_from_entry(read_runtime(DIRECTOR_SETTING_SLUG)?)?;
                    if setting.workspace_node.as_deref() == Some(&record.area_key) {
                        return Err(DirectorEditError::WorkspaceHasParent(record.area_key));
                    }
                    require_format_consent(*raise_format, format_version)?;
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
                    None,
                )
            }
            Self::BindRepository { repository, area }
            | Self::RevokeRepository { repository, area } => {
                let key = validate_slug(area)
                    .map_err(|_| DirectorEditError::InvalidRepositoryArea(area.clone()))?;
                let mut bindings =
                    RepositoryBindings::from_entry(read_runtime(REPOSITORY_BINDINGS_SLUG)?)?;
                let bound = matches!(self, Self::BindRepository { .. });
                let (before, after) = if bound {
                    let record = read_area(&key)?
                        .filter(|record| record.area_key == key && !record.is_virtual())
                        .ok_or_else(|| DirectorEditError::InvalidRepositoryArea(key.clone()))?;
                    let area_event = read_area_event(&record)?
                        .ok_or_else(|| DirectorEditError::UnverifiedRepositoryArea(key.clone()))?;
                    let (before, after) = bindings.set(repository.clone(), &key, &area_event)?;
                    (encode(before)?, encode(after)?)
                } else {
                    let before = bindings
                        .remove(repository, &key)
                        .ok_or(DirectorEditError::UnknownRepositoryBinding)?;
                    (encode(before)?, Value::Null)
                };
                (
                    DirectorChange::RepositoryBinding {
                        repository: repository.clone(),
                        area: key.clone(),
                        bound,
                    },
                    "director_repository_binding",
                    Some(key),
                    before,
                    after,
                    Some((REPOSITORY_BINDINGS_SLUG, encode(bindings)?)),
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
            state_write,
        })
    }
}

/// Staged claims and the registry state needed to resolve them at one read boundary.
pub struct RepositoryBindingSnapshot {
    pub bindings: RepositoryBindings,
    pub areas: Vec<AreaRecord>,
    pub area_events: BTreeMap<String, Iri>,
}

/// Corroborate the current row against its last effective mutation. The caller supplies
/// the local append order, newest first. Registry import does not append duplicate
/// events, and an imported event's ID and timestamp do not describe its local order.
pub(crate) fn effective_area_events(
    areas: &[AreaRecord],
    events: impl IntoIterator<Item = Result<RegistryEvent, StoreError>>,
) -> Result<BTreeMap<String, Iri>, StoreError> {
    let mut pending: BTreeMap<_, _> = areas
        .iter()
        .filter(|area| !area.is_virtual())
        .map(|area| (area.area_key.as_str(), area))
        .collect();
    let mut revisions = BTreeMap::new();
    let mut events = events.into_iter();
    while !pending.is_empty() {
        let Some(event) = events.next().transpose()? else {
            break;
        };
        match event.kind {
            RegistryEventKind::AreaUpsert(area) => {
                let area = area
                    .normalized()
                    .map_err(|error| StoreError::InvalidState(error.to_string()))?;
                if pending.remove(area.area_key.as_str()) == Some(&area) {
                    revisions.insert(area.area_key, event.event_id);
                }
            }
            RegistryEventKind::AreaDelete { area_key } => {
                // Current import normalizes delete keys, while legacy import may
                // have used the original key. Either way, stop on a plausible
                // matching deletion rather than corroborating from an older event.
                if let Ok(key) = validate_slug(area_key.trim()) {
                    pending.remove(key.as_str());
                }
            }
            _ => {}
        }
    }
    Ok(revisions)
}

pub(crate) const PROJECT_AREA_RECEIPT_SLUG: &str = "fl-authority-project-area-receipt";

#[derive(Debug, Clone, Copy, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectAreaResolution {
    Committed,
    Cancelled,
}

#[derive(Serialize, Deserialize)]
pub(crate) struct ProjectAreaReceipt {
    id: Uuid,
    resolution: ProjectAreaResolution,
}

impl ProjectAreaReceipt {
    pub(crate) fn read(entry: Option<StateEntry>) -> Result<Option<Self>, StoreError> {
        let Some(entry) = entry else { return Ok(None) };
        let StatePayload::Runtime(value) = entry.payload else {
            return Err(StoreError::InvalidState(
                "invalid project area receipt".into(),
            ));
        };
        serde_json::from_value(value.value)
            .map(Some)
            .map_err(|e| StoreError::InvalidState(format!("invalid project area receipt: {e}")))
    }

    pub(crate) fn id(self) -> Uuid {
        self.id
    }
}

/// The durable config intent and registry write share this ID. The last receipt fences
/// delayed writes even after a newer operation supersedes it.
#[derive(Serialize, Deserialize)]
pub struct ProjectAreaOperation {
    id: Uuid,
    previous: Option<Uuid>,
}

impl ProjectAreaOperation {
    pub(crate) fn new(previous: Option<ProjectAreaReceipt>) -> Self {
        Self {
            id: Uuid::now_v7(),
            previous: previous.map(ProjectAreaReceipt::id),
        }
    }

    /// An absent receipt for this ID does not prove its write failed. Resolving an
    /// absent receipt must publish Cancelled against the same predecessor CAS.
    pub(crate) fn resolution(
        &self,
        receipt: Option<StateEntry>,
    ) -> Result<Option<ProjectAreaResolution>, StoreError> {
        let receipt = ProjectAreaReceipt::read(receipt)?;
        if let Some(receipt) = &receipt
            && receipt.id == self.id
        {
            return Ok(Some(receipt.resolution));
        }
        if receipt.map(ProjectAreaReceipt::id) != self.previous {
            return Err(StoreError::InvalidState(
                "project area receipt was superseded; cannot reconcile the config intent".into(),
            ));
        }
        Ok(None)
    }

    pub(crate) fn check_write(&self, receipt: Option<StateEntry>) -> Result<bool, StoreError> {
        match self.resolution(receipt)? {
            Some(ProjectAreaResolution::Cancelled) => Err(StoreError::InvalidState(
                "the project area operation was cancelled".into(),
            )),
            Some(ProjectAreaResolution::Committed) => Ok(false),
            None => Ok(true),
        }
    }

    pub(crate) fn receipt(
        &self,
        resolution: ProjectAreaResolution,
        at: At,
        by: &str,
    ) -> Result<UpsertStateArgs, StoreError> {
        Ok(authority_runtime_args(
            PROJECT_AREA_RECEIPT_SLUG.to_owned(),
            encode(ProjectAreaReceipt {
                id: self.id,
                resolution,
            })?,
            at,
            by,
        ))
    }
}

/// Registry mutations used by the project entrypoints. The Hub translates its authenticated
/// authority to this store policy. A local audit actor is never evidence of Owner authority.
pub enum ProjectAreaEdit<'a> {
    Publish {
        area: &'a AreaRecord,
        before: Option<&'a AreaRecord>,
        ancestors: &'a [AreaRecord],
        /// Present only for an authenticated Owner. The bool is first-format consent.
        owner_raise_format: Option<bool>,
    },
    Delete {
        key: &'a str,
        before: Option<&'a AreaRecord>,
        owner: bool,
        at: &'a At,
        by: &'a str,
    },
}

/// External membership and catalog selection for one final project transaction.
#[derive(Default, Clone, Copy)]
pub struct ProjectAreaBindings<'a> {
    pub slugs: &'a [String],
    pub incomplete_store_scan: bool,
    /// Catalog rows selected for removal, including their original roots.
    pub catalog: Option<&'a [fl_core::Project]>,
}

#[derive(Default)]
pub(crate) struct ProjectAreaPlan {
    pub upserts: Vec<AreaRecord>,
    pub delete: Option<AreaRecord>,
    pub remove_projects: Vec<fl_core::ids::ProjectId>,
    pub audits: Vec<AuthorityAudit>,
}

type ProjectMembershipRows = (Vec<AgentRecord>, Vec<fl_core::Project>);

impl ProjectAreaEdit<'_> {
    pub(crate) fn actor(&self) -> (&At, &str) {
        match self {
            Self::Publish { area, .. } => (&area.updated_at, &area.by),
            Self::Delete { at, by, .. } => (at, by),
        }
    }

    pub(crate) fn plan(
        &self,
        list_areas: impl FnOnce() -> Result<Vec<AreaRecord>, StoreError>,
        read_setting: impl FnOnce() -> Result<DirectorSetting, StoreError>,
        format_version: impl FnOnce() -> Result<Option<u64>, StoreError>,
        final_membership: Option<impl FnOnce() -> Result<ProjectMembershipRows, StoreError>>,
        bindings: ProjectAreaBindings<'_>,
    ) -> Result<ProjectAreaPlan, DirectorEditError> {
        let mut areas: BTreeMap<_, _> = list_areas()?
            .into_iter()
            .map(|area| (area.area_key.clone(), area))
            .collect();
        let mut plan = ProjectAreaPlan::default();
        let (key, before) = match self {
            Self::Publish { area, before, .. } => (area.area_key.as_str(), *before),
            Self::Delete { key, before, .. } => (*key, *before),
        };
        if areas.get(key) != before {
            return Err(DirectorEditError::ProjectChanged(key.to_owned()));
        }

        match self {
            Self::Publish {
                area,
                before,
                ancestors,
                owner_raise_format,
            } => {
                if let Some(before) = before {
                    if before.parent != area.parent || !ancestors.is_empty() {
                        return Err(DirectorEditError::ProjectChanged(key.to_owned()));
                    }
                    if before.name != area.name
                        || before.purpose != area.purpose
                        || before.path != area.path
                    {
                        if area.parent.is_some() {
                            require_format_consent(
                                owner_raise_format.unwrap_or(false),
                                format_version,
                            )?;
                        }
                        plan.upserts.push(normalize_project_area(area)?);
                    }
                    return Ok(plan);
                }

                let writes_link =
                    area.parent.is_some() || ancestors.iter().any(|area| area.parent.is_some());
                if writes_link {
                    let consent = owner_raise_format.ok_or(
                        DirectorEditError::ProjectOwnerRequired("create a nested project"),
                    )?;
                    require_format_consent(consent, format_version)?;
                }
                let workspace = read_setting()?.workspace_node;
                for new in ancestors.iter().chain(std::iter::once(*area)) {
                    let saved = normalize_project_area(new)?;
                    let key = saved.area_key.as_str();
                    if areas.contains_key(key) {
                        return Err(DirectorEditError::ProjectChanged(key.to_owned()));
                    }
                    refuse_reserved_area(&areas, workspace.as_deref(), key)?;
                    let mut unlinked = saved.clone();
                    unlinked.parent = None;
                    areas.insert(key.to_owned(), unlinked);
                    if let Some(parent) = &saved.parent {
                        relink_area(&areas, key, Some(parent))?;
                        plan.audits
                            .push(project_audit(&saved, "area_parent", None, Some(parent))?);
                        areas.insert(key.to_owned(), saved.clone());
                    }
                    plan.upserts.push(saved);
                }
            }
            Self::Delete { owner, at, by, .. } => {
                let workspace = read_setting()?.workspace_node;
                refuse_reserved_area(&areas, workspace.as_deref(), key)?;
                if let Some(before) = before {
                    let mut deleted = before.clone();
                    deleted.updated_at = (*at).clone();
                    deleted.by = (*by).to_owned();
                    if let Some(parent) = &before.parent {
                        if !owner {
                            return Err(DirectorEditError::ProjectOwnerRequired(
                                "delete a linked project",
                            ));
                        }
                        plan.audits.push(project_audit(
                            &deleted,
                            "area_parent",
                            Some(parent),
                            None,
                        )?);
                    }
                    plan.delete = Some(deleted);
                }
                if let Some(read_membership) = final_membership {
                    let (agents, projects) = read_membership()?;
                    if let Some(expected) = bindings.catalog {
                        let current = projects
                            .iter()
                            .filter(|p| {
                                fl_core::state::catalog_project_slug(&p.root).as_deref()
                                    == Some(key)
                            })
                            .collect::<Vec<_>>();
                        if current.len() != expected.len()
                            || current.iter().any(|p| !expected.contains(p))
                        {
                            return Err(DirectorEditError::ProjectChanged(key.to_owned()));
                        }
                        plan.remove_projects
                            .extend(current.into_iter().map(|p| p.id.clone()));
                    }
                    let assignments = ProjectAssignments::new(areas.values())
                        .with_project_slugs(bindings.slugs)
                        .with_incomplete_store_scan(bindings.incomplete_store_scan)
                        .with_catalog_projects(&projects);
                    let mut active = assignments.for_project(key).deletion_members(&agents)?;
                    if !active.is_empty() {
                        active.sort_by(|a, b| a.name_key.cmp(&b.name_key));
                        return Err(DirectorEditError::ProjectHasAgents(
                            active
                                .into_iter()
                                .map(|agent| agent.display_name.clone())
                                .collect(),
                        ));
                    }
                }
            }
        }
        Ok(plan)
    }
}

fn refuse_reserved_area(
    areas: &BTreeMap<String, AreaRecord>,
    workspace: Option<&str>,
    key: &str,
) -> Result<(), DirectorEditError> {
    if workspace == Some(key) {
        return Err(DirectorEditError::ProjectWorkspace(key.to_owned()));
    }
    if let Some(child) = areas
        .values()
        .find(|area| area.parent.as_deref() == Some(key))
    {
        return Err(DirectorEditError::ProjectHasChild {
            area: key.to_owned(),
            child: child.area_key.clone(),
        });
    }
    Ok(())
}

fn project_audit(
    record: &AreaRecord,
    change: &str,
    before: Option<&str>,
    after: Option<&str>,
) -> Result<AuthorityAudit, StoreError> {
    Ok(AuthorityAudit {
        change: change.to_owned(),
        by: record.by.clone(),
        at_ms: record.updated_at.unix_millis(),
        area: Some(record.area_key.clone()),
        before: encode(before)?,
        after: encode(after)?,
    })
}

fn normalize_project_area(area: &AreaRecord) -> Result<AreaRecord, StoreError> {
    area.clone()
        .normalized()
        .map_err(|e| StoreError::InvalidState(e.to_string()))
}

fn require_format_consent(
    raised: bool,
    format_version: impl FnOnce() -> Result<Option<u64>, StoreError>,
) -> Result<(), DirectorEditError> {
    if !raised {
        let found = format_version()?;
        if found.is_none_or(|v| v < FORMAT_WITH_AREA_PARENT) {
            return Err(DirectorEditError::FormatConsent(found));
        }
    }
    Ok(())
}

/// Check the final area snapshot before committing an Owner registry import.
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
    let mut visited_by = HashMap::with_capacity(areas.len());
    for start in areas.keys().map(String::as_str) {
        let mut current = start;
        loop {
            match visited_by.entry(current) {
                Entry::Occupied(entry) => {
                    // An earlier walk verified this suffix. Only the current
                    // walk can revisit a key whose suffix is still unchecked.
                    if *entry.get() == start {
                        return Err(StoreError::InvalidState(
                            "registry import leaves an area parent cycle".into(),
                        ));
                    }
                    break;
                }
                Entry::Vacant(entry) => {
                    let area = areas.get(current).ok_or_else(|| {
                        StoreError::InvalidState(
                            "registry import leaves an area with an unknown parent".into(),
                        )
                    })?;
                    entry.insert(start);
                    let Some(parent) = area.parent.as_deref() else {
                        break;
                    };
                    current = parent;
                }
            }
        }
    }
    Ok(())
}

fn encode(value: impl serde::Serialize) -> Result<Value, StoreError> {
    serde_json::to_value(value).map_err(|e| StoreError::InvalidState(e.to_string()))
}

#[cfg(test)]
mod tests;
