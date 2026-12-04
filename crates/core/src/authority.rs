//! Director authority from the area tree (Director model, slice 1).
//!
//! The tree is the store's area parent links, not the directory layout. Its top is the
//! Workspace: the area named by the Owner-only Director setting (`workspace_node`), or, with
//! none, an unnamed level above every top-level area. An agent directs one level:
//!
//! - `director` and the legacy `lead` direct the agent's primary project (`project`), or the
//!   Workspace when that project is the Workspace area;
//! - the legacy `lab_manager` directs the Workspace.
//!
//! Stored role values never change here: the resolver maps them at the use site, because role
//! strings sit inside wire message digests and review markers.
//!
//! The effective Directors of an area are the Directors of the nearest level (the area itself
//! included) that has any.
//!
//! Slice 1 keeps the CLI and Hub on the legacy Lead / Lab Manager policy. The resolver can
//! evaluate a tree in isolation, and the Hub can stage its Workspace root. Activation needs
//! a trusted setting, repository binding, and verified agent credentials in a later release.
//!
//! **The Director setting** is a workspace runtime state entry under the reserved key
//! [`DIRECTOR_SETTING_SLUG`]. Only the Hub's Owner-only endpoint writes it; the generic state
//! writers (`fl state`, the FerroState MCP tools, the Hub state API) refuse every key with the
//! [`AUTHORITY_SLUG_PREFIX`], and `fl state sync` neither exports nor imports them. Each change
//! made through the Hub also writes one audit entry ([`write_authority_audit`]). The Hub reads the
//! setting for administration. Neither CLI nor Hub PR policy reads a persisted Director setting.

use crate::agent::{AgentRecord, AgentRole, AgentStatus, AreaRecord};
use crate::at::At;
use crate::state::{
    MergeMode, RuntimeEntry, SensitivityPatch, StateConcern, StatePayload, StateScope,
    UpsertStateArgs, validate_slug,
};
use crate::store::{StateStore, StoreError};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

/// The most parent links an ancestry walk follows before it reports [`AreaTreeError::TooDeep`].
pub const MAX_AREA_DEPTH: usize = 32;

/// The label of the Workspace level when no Workspace area is configured.
pub const UNNAMED_WORKSPACE: &str = "workspace";

/// Why an ancestry walk stopped before it reached a top-level area.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AreaTreeError {
    #[error("area `{0}` is on a parent-link cycle")]
    Cycle(String),
    #[error("area `{area}` links to unknown parent `{parent}`")]
    UnknownParent { area: String, parent: String },
    #[error("area `{0}` is more than {MAX_AREA_DEPTH} parent links deep")]
    TooDeep(String),
}

/// The parent keys of `area`, nearest first, following store parent links only. The walk is
/// cycle-safe and stops after [`MAX_AREA_DEPTH`] links.
pub fn parent_chain(
    areas: &BTreeMap<String, AreaRecord>,
    area: &AreaRecord,
) -> Result<Vec<String>, AreaTreeError> {
    walk_parent_chain(areas, area, Some(MAX_AREA_DEPTH))
        .map(|chain| chain.into_iter().map(str::to_owned).collect())
}

/// Verify and return the full chain of stored parent keys, nearest first, for readers.
pub fn complete_parent_chain<'a>(
    areas: &'a BTreeMap<String, AreaRecord>,
    area: &'a AreaRecord,
) -> Result<Vec<&'a str>, AreaTreeError> {
    walk_parent_chain(areas, area, None)
}

fn walk_parent_chain<'a>(
    areas: &'a BTreeMap<String, AreaRecord>,
    area: &'a AreaRecord,
    max_links: Option<usize>,
) -> Result<Vec<&'a str>, AreaTreeError> {
    let mut chain = Vec::new();
    let mut seen = BTreeSet::new();
    let mut current = area;
    while let Some(parent) = current.parent.as_deref() {
        if parent == area.area_key || !seen.insert(parent) {
            return Err(AreaTreeError::Cycle(parent.to_string()));
        }
        if max_links.is_some_and(|limit| chain.len() >= limit) {
            return Err(AreaTreeError::TooDeep(area.area_key.clone()));
        }
        let Some(next) = areas.get(parent) else {
            return Err(AreaTreeError::UnknownParent {
                area: current.area_key.clone(),
                parent: parent.to_string(),
            });
        };
        chain.push(parent);
        current = next;
    }
    Ok(chain)
}

/// Why a parent link may not be set.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum ParentLinkError {
    #[error("unknown area `{0}`")]
    UnknownArea(String),
    #[error("unknown parent area `{0}`")]
    UnknownParent(String),
    #[error("area `{0}` cannot be its own parent")]
    SelfParent(String),
    #[error("linking `{area}` under `{parent}` would make a cycle")]
    Cycle { area: String, parent: String },
    #[error("linking `{area}` under `{parent}` breaks the tree: {source}")]
    Broken {
        area: String,
        parent: String,
        source: AreaTreeError,
    },
}

/// Check that `area` may take `parent` (`None` clears the link) and return the updated record.
/// Requires a valid new chain for the edited area and preserves valid chains elsewhere.
pub fn relink_area(
    areas: &BTreeMap<String, AreaRecord>,
    area: &str,
    parent: Option<&str>,
) -> Result<AreaRecord, ParentLinkError> {
    let key = area.trim().to_ascii_lowercase();
    let Some(current) = areas.get(&key) else {
        return Err(ParentLinkError::UnknownArea(key));
    };
    let mut updated = current.clone();
    updated.parent = None;
    let Some(parent) = parent.map(|p| p.trim().to_ascii_lowercase()) else {
        return Ok(updated);
    };
    if parent == key {
        return Err(ParentLinkError::SelfParent(key));
    }
    if !areas.contains_key(&parent) {
        return Err(ParentLinkError::UnknownParent(parent));
    }
    updated.parent = Some(parent.clone());
    let mut after = areas.clone();
    after.insert(key.clone(), updated.clone());
    match parent_chain(&after, &updated) {
        Ok(_) => {}
        Err(AreaTreeError::Cycle(_)) => return Err(ParentLinkError::Cycle { area: key, parent }),
        Err(source) => {
            return Err(ParentLinkError::Broken {
                area: key,
                parent,
                source,
            });
        }
    }
    for (other, record) in &after {
        if other != &key
            && parent_chain(areas, &areas[other]).is_ok()
            && let Err(source) = parent_chain(&after, record)
        {
            return Err(ParentLinkError::Broken {
                area: key,
                parent,
                source,
            });
        }
    }
    Ok(updated)
}

/// The prefix of every reserved authority key: workspace runtime entries that only the Hub's
/// Owner-only endpoints write.
pub const AUTHORITY_SLUG_PREFIX: &str = "fl-authority-";

/// Workspace runtime key of the Owner-only [`DirectorSetting`].
pub const DIRECTOR_SETTING_SLUG: &str = "fl-authority-director-setting";

/// Key prefix of the audit entries the Hub writes for each authority change.
pub const AUTHORITY_AUDIT_PREFIX: &str = "fl-authority-audit-";

/// Whether `slug` is a reserved authority key, which the generic state writers refuse.
pub fn is_reserved_authority_slug(slug: &str) -> bool {
    slug.trim()
        .to_ascii_lowercase()
        .starts_with(AUTHORITY_SLUG_PREFIX)
}

/// Which policy to evaluate when constructing a Director tree in isolation.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DirectorModel {
    /// Legacy Lead / Lab Manager decisions (the default).
    #[default]
    Disabled,
    /// Review decisions come from the area tree.
    Enabled,
}

/// The Owner-only Director configuration, kept in the workspace store under
/// [`DIRECTOR_SETTING_SLUG`]. Absent means the default: model off, no Workspace area.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DirectorSetting {
    /// Slice 1 accepts only `disabled` in persisted settings.
    #[serde(default)]
    pub director_model: DirectorModel,
    /// The area key of the Workspace level (the approved value is `artificial-humanity`).
    /// `None`: the Workspace level is unnamed and directed by `lab_manager` agents only.
    #[serde(default)]
    pub workspace_node: Option<String>,
}

impl DirectorSetting {
    /// Whether the Director model governs.
    pub fn enabled(&self) -> bool {
        self.director_model == DirectorModel::Enabled
    }

    /// Check the Workspace area key and store it normalized.
    pub fn validated(mut self) -> Result<Self, String> {
        if let Some(raw) = self.workspace_node.take() {
            let key = validate_slug(raw.trim().to_ascii_lowercase().as_str())
                .map_err(|e| format!("invalid `workspace_node`: {e}"))?;
            self.workspace_node = Some(key);
        }
        Ok(self)
    }
}

fn runtime_value(
    entry: Option<crate::state::StateEntry>,
    slug: &str,
) -> Result<Option<Value>, StoreError> {
    let Some(entry) = entry else {
        return Ok(None);
    };
    match entry.payload {
        StatePayload::Runtime(rt) => Ok(Some(rt.value)),
        _ => Err(StoreError::InvalidState(format!(
            "`{slug}` is not a runtime entry"
        ))),
    }
}

/// Build the workspace runtime mutation for an authority setting or audit entry.
pub fn authority_runtime_args(slug: String, value: Value, at: At, by: &str) -> UpsertStateArgs {
    UpsertStateArgs {
        scope: StateScope::Workspace,
        slug,
        sensitivity: SensitivityPatch::Inherit,
        payload: StatePayload::Runtime(RuntimeEntry {
            value,
            merge_mode: MergeMode::LastWriter,
        }),
        at,
        by: by.to_string(),
    }
}

fn write_runtime(
    store: &(impl StateStore + ?Sized),
    slug: &str,
    value: Value,
    at: At,
    by: &str,
) -> Result<(), StoreError> {
    store.upsert_state(authority_runtime_args(slug.to_owned(), value, at, by))?;
    Ok(())
}

/// Read the staged setting for administration. Treat an old `enabled` value as `disabled`.
/// Invalid state is an error here. PR operations do not read this setting.
pub fn read_director_setting(
    store: &(impl StateStore + ?Sized),
) -> Result<DirectorSetting, StoreError> {
    director_setting_from_entry(store.get_state_by_key(
        &StateScope::Workspace,
        StateConcern::Runtime,
        DIRECTOR_SETTING_SLUG,
    )?)
}

/// Decode the staged setting from a state entry retrieved within a store transaction.
pub fn director_setting_from_entry(
    entry: Option<crate::state::StateEntry>,
) -> Result<DirectorSetting, StoreError> {
    let Some(value) = runtime_value(entry, DIRECTOR_SETTING_SLUG)? else {
        return Ok(DirectorSetting::default());
    };
    serde_json::from_value::<DirectorSetting>(value)
        .map_err(|e| e.to_string())
        .and_then(DirectorSetting::validated)
        .map(|mut setting| {
            setting.director_model = DirectorModel::Disabled;
            setting
        })
        .map_err(|e| {
            StoreError::InvalidState(format!("the stored Director setting does not read: {e}"))
        })
}

/// Store a staged setting, with activation unavailable in this release.
pub fn write_director_setting(
    store: &(impl StateStore + ?Sized),
    setting: &DirectorSetting,
    at: At,
    by: &str,
) -> Result<DirectorSetting, StoreError> {
    let setting = setting
        .clone()
        .validated()
        .map_err(StoreError::InvalidState)?;
    if setting.enabled() {
        return Err(StoreError::InvalidState(
            "Director review activation is unavailable in this release".into(),
        ));
    }
    let value =
        serde_json::to_value(&setting).map_err(|e| StoreError::InvalidState(e.to_string()))?;
    write_runtime(store, DIRECTOR_SETTING_SLUG, value, at, by)?;
    Ok(setting)
}

/// One authority change, as its audit entry records it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthorityAudit {
    /// `director_setting` or `area_parent`.
    pub change: String,
    /// The authority the change was made with (the Owner's actor name).
    pub by: String,
    pub at_ms: u64,
    /// The changed area, for `area_parent`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub area: Option<String>,
    pub before: Value,
    pub after: Value,
}

/// Write `audit` under the first free `fl-authority-audit-<at_ms>-<n>` and return that key.
pub fn write_authority_audit(
    store: &(impl StateStore + ?Sized),
    audit: &AuthorityAudit,
    at: At,
) -> Result<String, StoreError> {
    let args = authority_audit_args(audit, at, |slug| {
        store.get_state_by_key(&StateScope::Workspace, StateConcern::Runtime, slug)
    })?;
    let slug = args.slug.clone();
    store.upsert_state(args)?;
    Ok(slug)
}

/// Build an audit mutation with the first free key according to `entry_for_slug`.
pub fn authority_audit_args(
    audit: &AuthorityAudit,
    at: At,
    mut entry_for_slug: impl FnMut(&str) -> Result<Option<crate::state::StateEntry>, StoreError>,
) -> Result<UpsertStateArgs, StoreError> {
    let value = serde_json::to_value(audit).map_err(|e| StoreError::InvalidState(e.to_string()))?;
    for n in 0..=u32::MAX {
        let slug = format!("{AUTHORITY_AUDIT_PREFIX}{}-{n}", audit.at_ms);
        if runtime_value(entry_for_slug(&slug)?, &slug)?.is_none() {
            return Ok(authority_runtime_args(slug, value, at, &audit.by));
        }
    }
    Err(StoreError::InvalidState(
        "authority audit keys exhausted".into(),
    ))
}

/// One level of the authority tree: a project area, or the Workspace at the top.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Directs {
    Area(String),
    Workspace,
}

/// Director assignments and the area tree they hang on.
#[derive(Debug, Clone, Default)]
pub struct DirectorTree {
    areas: BTreeMap<String, AreaRecord>,
    workspace_area: Option<String>,
    assignments: BTreeMap<Directs, Vec<String>>,
    in_use: bool,
}

impl DirectorTree {
    /// Build the tree from registry records and the Director setting. Only active agents
    /// direct anything; the tree is in use only when `setting` turns the model on.
    pub fn new(
        agents: &[AgentRecord],
        areas: impl IntoIterator<Item = AreaRecord>,
        setting: &DirectorSetting,
    ) -> Self {
        let areas: BTreeMap<String, AreaRecord> = areas
            .into_iter()
            .map(|area| (area.area_key.clone(), area))
            .collect();
        let mut tree = Self {
            in_use: setting.enabled(),
            areas,
            workspace_area: setting.workspace_node.clone(),
            assignments: BTreeMap::new(),
        };
        for agent in agents {
            if let Some(level) = tree.directs(agent) {
                let names = tree.assignments.entry(level).or_default();
                if !names.contains(&agent.name_key) {
                    names.push(agent.name_key.clone());
                    names.sort();
                }
            }
        }
        tree
    }

    /// Whether an evaluation of this tree uses Director policy.
    pub fn in_use(&self) -> bool {
        self.in_use
    }

    /// The configured Workspace area key, if any.
    pub fn workspace_area(&self) -> Option<&str> {
        self.workspace_area.as_deref()
    }

    fn level_of(&self, area: &str) -> Directs {
        let key = area.trim().to_ascii_lowercase();
        if self.workspace_area.as_deref() == Some(key.as_str()) {
            Directs::Workspace
        } else {
            Directs::Area(key)
        }
    }

    /// The level `agent` directs, or `None` when it directs nothing (member roles, retired).
    pub fn directs(&self, agent: &AgentRecord) -> Option<Directs> {
        if agent.status != AgentStatus::Active {
            return None;
        }
        match agent.role {
            AgentRole::Director | AgentRole::Lead => Some(self.level_of(&agent.project)),
            AgentRole::LabManager => Some(Directs::Workspace),
            _ => None,
        }
    }

    /// Name keys of the Directors assigned to `level` itself (no inheritance), sorted.
    pub fn directors_at(&self, level: &Directs) -> &[String] {
        self.assignments.get(level).map_or(&[], Vec::as_slice)
    }

    /// Name keys of the Directors assigned to `area` itself (no inheritance), sorted.
    pub fn director_of(&self, area: &str) -> &[String] {
        self.directors_at(&self.level_of(area))
    }

    /// The display key of a level: the area key, or the Workspace area key
    /// ([`UNNAMED_WORKSPACE`] when none is configured).
    pub fn label(&self, level: &Directs) -> String {
        match level {
            Directs::Area(key) => key.clone(),
            Directs::Workspace => self
                .workspace_area
                .clone()
                .unwrap_or_else(|| UNNAMED_WORKSPACE.to_string()),
        }
    }

    /// The levels from `area` up to the Workspace, `area` first. An area the store does not
    /// know is a top-level area. The walk stops at the configured Workspace area.
    pub fn levels(&self, area: &str) -> Result<Vec<Directs>, AreaTreeError> {
        self.levels_of(&self.level_of(area))
    }

    /// [`Self::levels`] from a level: the level itself, then each level above it.
    pub fn levels_of(&self, start: &Directs) -> Result<Vec<Directs>, AreaTreeError> {
        let Directs::Area(key) = start else {
            return Ok(vec![Directs::Workspace]);
        };
        let chain = match self.areas.get(key) {
            Some(record) => parent_chain(&self.areas, record)?,
            None => Vec::new(),
        };
        let mut levels = vec![start.clone()];
        for parent in chain {
            match self.level_of(&parent) {
                Directs::Workspace => break,
                level => levels.push(level),
            }
        }
        levels.push(Directs::Workspace);
        Ok(levels)
    }

    /// The effective Directors of `area`: those of the nearest level (itself included) that
    /// has any, with that level. `None` when no level up to the Workspace has a Director.
    pub fn effective_directors(
        &self,
        area: &str,
    ) -> Result<Option<(Directs, Vec<String>)>, AreaTreeError> {
        Ok(self.levels(area)?.into_iter().find_map(|level| {
            let names = self.directors_at(&level);
            (!names.is_empty()).then(|| (level.clone(), names.to_vec()))
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::at::At;
    use crate::ids::{AgentId, seq_iri};

    fn area(key: &str, parent: Option<&str>) -> AreaRecord {
        AreaRecord {
            area_key: key.to_string(),
            name: key.to_string(),
            path: None,
            parent: parent.map(str::to_string),
            purpose: "p".to_string(),
            updated_at: At::from_unix_millis(1),
            by: "owner".to_string(),
        }
    }

    fn agent(seq: u64, name: &str, project: &str, role: AgentRole) -> AgentRecord {
        AgentRecord {
            id: AgentId(seq_iri(seq)),
            name_key: name.to_string(),
            display_name: name.to_string(),
            email: format!("{name}@artificialhumanity.io"),
            project: project.to_string(),
            role,
            extra_areas: Vec::new(),
            status: AgentStatus::Active,
            updated_at: At::from_unix_millis(1),
            by: "owner".to_string(),
        }
    }

    fn map(areas: &[AreaRecord]) -> BTreeMap<String, AreaRecord> {
        areas
            .iter()
            .map(|a| (a.area_key.clone(), a.clone()))
            .collect()
    }

    /// The Director setting with the model on and `ws` as the Workspace area.
    fn on(ws: Option<&str>) -> DirectorSetting {
        DirectorSetting {
            director_model: DirectorModel::Enabled,
            workspace_node: ws.map(str::to_string),
        }
    }

    fn abcd() -> Vec<AreaRecord> {
        vec![
            area("artificial-humanity", None),
            area("a", None),
            area("b", Some("a")),
            area("c", Some("a")),
            area("d", Some("a")),
        ]
    }

    #[test]
    fn parent_chain_walks_nearest_first_and_refuses_cycles_and_dangling_links() {
        let areas = map(&[
            area("a", None),
            area("b", Some("a")),
            area("c", Some("b")),
            area("x", Some("y")),
            area("y", Some("x")),
            area("z", Some("gone")),
        ]);
        assert_eq!(
            parent_chain(&areas, &areas["c"]).unwrap(),
            vec!["b".to_string(), "a".to_string()]
        );
        assert!(parent_chain(&areas, &areas["a"]).unwrap().is_empty());
        assert!(matches!(
            parent_chain(&areas, &areas["x"]),
            Err(AreaTreeError::Cycle(_))
        ));
        assert_eq!(
            parent_chain(&areas, &areas["z"]),
            Err(AreaTreeError::UnknownParent {
                area: "z".into(),
                parent: "gone".into()
            })
        );
    }

    #[test]
    fn parent_chain_is_depth_bounded() {
        let mut list = vec![area("n0", None)];
        for i in 1..=MAX_AREA_DEPTH + 1 {
            list.push(area(&format!("n{i}"), Some(&format!("n{}", i - 1))));
        }
        let areas = map(&list);
        assert_eq!(
            parent_chain(&areas, &areas[&format!("n{MAX_AREA_DEPTH}")])
                .unwrap()
                .len(),
            MAX_AREA_DEPTH
        );
        assert!(matches!(
            parent_chain(&areas, &areas[&format!("n{}", MAX_AREA_DEPTH + 1)]),
            Err(AreaTreeError::TooDeep(_))
        ));
    }

    #[test]
    fn parent_chain_preserves_diagnostic_precedence_at_the_depth_limit() {
        let start = format!("n{MAX_AREA_DEPTH}");
        let mut rows = vec![area("n0", Some(&start))];
        for i in 1..=MAX_AREA_DEPTH {
            rows.push(area(&format!("n{i}"), Some(&format!("n{}", i - 1))));
        }
        let mut areas = map(&rows);
        assert_eq!(
            parent_chain(&areas, &areas[&start]),
            Err(AreaTreeError::Cycle(start.clone()))
        );

        areas.get_mut("n0").unwrap().parent = Some("missing".into());
        assert_eq!(
            parent_chain(&areas, &areas[&start]),
            Err(AreaTreeError::TooDeep(start.clone()))
        );
        assert_eq!(
            complete_parent_chain(&areas, &areas[&start]),
            Err(AreaTreeError::UnknownParent {
                area: "n0".into(),
                parent: "missing".into(),
            })
        );
    }

    #[test]
    fn relink_refuses_cycles_unknown_areas_and_self_and_clears() {
        let areas = map(&[area("a", None), area("b", Some("a")), area("c", Some("b"))]);
        assert_eq!(
            relink_area(&areas, "a", Some("c")),
            Err(ParentLinkError::Cycle {
                area: "a".into(),
                parent: "c".into()
            })
        );
        assert_eq!(
            relink_area(&areas, "a", Some("missing")),
            Err(ParentLinkError::UnknownParent("missing".into()))
        );
        assert_eq!(
            relink_area(&areas, "missing", Some("a")),
            Err(ParentLinkError::UnknownArea("missing".into()))
        );
        assert_eq!(
            relink_area(&areas, "a", Some("A")),
            Err(ParentLinkError::SelfParent("a".into()))
        );
        assert_eq!(relink_area(&areas, "c", None).unwrap().parent, None);
        assert_eq!(
            relink_area(&areas, "c", Some("a"))
                .unwrap()
                .parent
                .as_deref(),
            Some("a")
        );
    }

    #[test]
    fn relink_refuses_a_link_that_makes_a_subtree_too_deep() {
        let mut list = vec![area("n0", None)];
        for i in 1..MAX_AREA_DEPTH {
            list.push(area(&format!("n{i}"), Some(&format!("n{}", i - 1))));
        }
        list.push(area("top", None));
        let areas = map(&list);
        assert!(matches!(
            relink_area(&areas, "n0", Some("top")),
            Ok(ref rec) if rec.parent.as_deref() == Some("top")
        ));
        list.push(area("top2", None));
        let deeper = {
            let mut m = map(&list);
            m.insert("top".into(), area("top", Some("top2")));
            m
        };
        assert!(matches!(
            relink_area(&deeper, "n0", Some("top")),
            Err(ParentLinkError::Broken {
                source: AreaTreeError::TooDeep(_),
                ..
            })
        ));
    }

    #[test]
    fn relink_requires_a_valid_new_chain_for_an_already_broken_area() {
        let mut list = vec![
            area("root", None),
            area("edited", Some("gone")),
            area("dangling", Some("other-gone")),
        ];
        for i in 1..=MAX_AREA_DEPTH {
            let parent = if i == 1 {
                "root".into()
            } else {
                format!("n{}", i - 1)
            };
            list.push(area(&format!("n{i}"), Some(&parent)));
        }
        let areas = map(&list);

        assert!(matches!(
            relink_area(&areas, "edited", Some("dangling")),
            Err(ParentLinkError::Broken {
                source: AreaTreeError::UnknownParent { .. },
                ..
            })
        ));
        assert!(matches!(
            relink_area(&areas, "edited", Some(&format!("n{MAX_AREA_DEPTH}"))),
            Err(ParentLinkError::Broken {
                source: AreaTreeError::TooDeep(_),
                ..
            })
        ));
        assert_eq!(relink_area(&areas, "edited", None).unwrap().parent, None);
        assert_eq!(
            relink_area(&areas, "edited", Some("root"))
                .unwrap()
                .parent
                .as_deref(),
            Some("root")
        );
    }

    #[test]
    fn inheritance_reaches_children_without_their_own_director() {
        let agents = vec![
            agent(1, "jarvis", "artificial-humanity", AgentRole::LabManager),
            agent(2, "adir", "a", AgentRole::Director),
            agent(3, "eng", "b", AgentRole::Tester),
        ];
        let tree = DirectorTree::new(&agents, abcd(), &on(Some("artificial-humanity")));
        assert!(tree.in_use());
        for child in ["b", "c", "d"] {
            assert!(tree.director_of(child).is_empty());
            assert_eq!(
                tree.effective_directors(child).unwrap(),
                Some((Directs::Area("a".into()), vec!["adir".to_string()]))
            );
        }
        assert_eq!(
            tree.levels("b").unwrap(),
            vec![
                Directs::Area("b".into()),
                Directs::Area("a".into()),
                Directs::Workspace
            ]
        );
    }

    #[test]
    fn a_child_with_its_own_director_takes_its_agents() {
        let agents = vec![
            agent(2, "adir", "a", AgentRole::Director),
            agent(3, "bdir", "b", AgentRole::Director),
        ];
        let tree = DirectorTree::new(&agents, abcd(), &on(Some("artificial-humanity")));
        assert_eq!(
            tree.effective_directors("b").unwrap(),
            Some((Directs::Area("b".into()), vec!["bdir".to_string()]))
        );
        assert_eq!(
            tree.effective_directors("c").unwrap(),
            Some((Directs::Area("a".into()), vec!["adir".to_string()]))
        );
    }

    #[test]
    fn several_directors_share_a_level_and_retired_ones_do_not_count() {
        let mut retired = agent(4, "old", "a", AgentRole::Director);
        retired.status = AgentStatus::Retired;
        let agents = vec![
            agent(3, "zed", "a", AgentRole::Director),
            agent(2, "amy", "a", AgentRole::Director),
            retired,
        ];
        let tree = DirectorTree::new(&agents, abcd(), &on(None));
        assert_eq!(
            tree.director_of("a"),
            ["amy".to_string(), "zed".to_string()]
        );
    }

    #[test]
    fn legacy_roles_map_to_their_levels() {
        let agents = vec![
            agent(1, "jarvis", "artificial-humanity", AgentRole::LabManager),
            agent(2, "ferris", "ferroloop", AgentRole::Lead),
            agent(3, "felicia", "ferroloop", AgentRole::Assistant),
        ];
        let tree = DirectorTree::new(
            &agents,
            vec![area("artificial-humanity", None), area("ferroloop", None)],
            &on(None),
        );
        assert_eq!(tree.director_of("ferroloop"), ["ferris".to_string()]);
        assert_eq!(tree.directs(&agents[0]), Some(Directs::Workspace));
        assert_eq!(tree.directs(&agents[2]), None);
        // Unconfigured: the Workspace level is unnamed, and its Directors are lab managers.
        assert_eq!(
            tree.directors_at(&Directs::Workspace),
            ["jarvis".to_string()]
        );
        assert_eq!(tree.label(&Directs::Workspace), UNNAMED_WORKSPACE);
        assert_eq!(
            tree.effective_directors("prosodia").unwrap(),
            Some((Directs::Workspace, vec!["jarvis".to_string()]))
        );
    }

    #[test]
    fn the_configured_workspace_area_tops_the_tree() {
        let agents = vec![
            agent(1, "jarvis", "artificial-humanity", AgentRole::LabManager),
            agent(2, "wsdir", "artificial-humanity", AgentRole::Director),
        ];
        let mut areas = abcd();
        // A parent link above the Workspace is ignored: the walk stops at the Workspace.
        areas[1].parent = Some("artificial-humanity".into());
        let tree = DirectorTree::new(&agents, areas, &on(Some("artificial-humanity")));
        assert_eq!(tree.label(&Directs::Workspace), "artificial-humanity");
        assert_eq!(
            tree.director_of("artificial-humanity"),
            ["jarvis".to_string(), "wsdir".to_string()]
        );
        assert_eq!(
            tree.levels("b").unwrap(),
            vec![
                Directs::Area("b".into()),
                Directs::Area("a".into()),
                Directs::Workspace
            ]
        );
        assert_eq!(
            tree.levels("artificial-humanity").unwrap(),
            vec![Directs::Workspace]
        );
    }

    #[test]
    fn only_the_owner_opt_in_turns_the_model_on() {
        // A `director` registration and parent links, but no opt-in: not in use.
        let agents = vec![
            agent(1, "jarvis", "artificial-humanity", AgentRole::LabManager),
            agent(2, "adir", "a", AgentRole::Director),
        ];
        let off = DirectorSetting {
            director_model: DirectorModel::Disabled,
            workspace_node: Some("artificial-humanity".into()),
        };
        assert!(!DirectorTree::new(&agents, abcd(), &off).in_use());
        assert!(!DirectorTree::new(&agents, abcd(), &DirectorSetting::default()).in_use());
        assert!(DirectorTree::new(&agents, abcd(), &on(None)).in_use());
        // The opt-in alone turns it on, with no director and no link.
        assert!(DirectorTree::new(&[], vec![area("a", None)], &on(None)).in_use());
    }

    #[test]
    fn the_store_accepts_a_staged_workspace_but_refuses_activation() {
        let store = crate::MemStore::default();
        assert_eq!(
            read_director_setting(&store).unwrap(),
            DirectorSetting::default()
        );
        assert!(
            write_director_setting(
                &store,
                &on(Some("artificial-humanity")),
                At::from_unix_millis(2),
                "lmcfarlin",
            )
            .is_err()
        );
        let saved = write_director_setting(
            &store,
            &DirectorSetting {
                director_model: DirectorModel::Disabled,
                workspace_node: Some(" Artificial-Humanity ".into()),
            },
            At::from_unix_millis(3),
            "lmcfarlin",
        )
        .unwrap();
        assert_eq!(saved.workspace_node.as_deref(), Some("artificial-humanity"));
        assert_eq!(read_director_setting(&store).unwrap(), saved);
        assert_eq!(
            serde_json::to_value(&saved).unwrap(),
            serde_json::json!({"director_model": "disabled", "workspace_node": "artificial-humanity"})
        );

        write_runtime(
            &store,
            DIRECTOR_SETTING_SLUG,
            serde_json::json!({"director_model": "enabled", "workspace_node": "artificial-humanity"}),
            At::from_unix_millis(4),
            "old-writer",
        )
        .unwrap();
        assert_eq!(read_director_setting(&store).unwrap(), saved);
        write_runtime(
            &store,
            DIRECTOR_SETTING_SLUG,
            serde_json::json!({"director_model": "maybe"}),
            At::from_unix_millis(5),
            "old-writer",
        )
        .unwrap();
        assert!(read_director_setting(&store).is_err());
    }

    #[test]
    fn authority_keys_are_reserved_and_audits_do_not_collide() {
        assert!(is_reserved_authority_slug(DIRECTOR_SETTING_SLUG));
        assert!(is_reserved_authority_slug(" FL-Authority-Audit-1-0"));
        assert!(!is_reserved_authority_slug("director-notes"));
        let store = crate::MemStore::default();
        let audit = AuthorityAudit {
            change: "area_parent".into(),
            by: "lmcfarlin".into(),
            at_ms: 7,
            area: Some("b".into()),
            before: Value::Null,
            after: serde_json::json!("a"),
        };
        let first = write_authority_audit(&store, &audit, At::from_unix_millis(7)).unwrap();
        let second = write_authority_audit(&store, &audit, At::from_unix_millis(7)).unwrap();
        assert_eq!(first, "fl-authority-audit-7-0");
        assert_eq!(second, "fl-authority-audit-7-1");
    }
}
