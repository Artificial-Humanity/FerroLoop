//! Director authority from the area tree (Director model, slice 1).
//!
//! The tree is the store's area parent links, not the directory layout. Its top is the
//! Workspace: a configured area key (`[directors] workspace_node` in the Owner-protected
//! `.agents/ferroloop.toml`), or, with no configuration, an unnamed level above every
//! top-level area. An agent directs one level:
//!
//! - `director` and the legacy `lead` direct the agent's primary project (`project`), or the
//!   Workspace when that project is the configured Workspace area;
//! - the legacy `lab_manager` directs the Workspace.
//!
//! Stored role values never change here: the resolver maps them at the use site, because role
//! strings sit inside wire message digests and review markers.
//!
//! The effective Directors of an area are the Directors of the nearest level (the area itself
//! included) that has any. While no active `director` agent exists and no area has a parent
//! link, [`DirectorTree::in_use`] is `false` and callers keep the legacy Lead / Lab Manager
//! behaviour unchanged.

use crate::agent::{AgentRecord, AgentRole, AgentStatus, AreaRecord};
use crate::state::validate_slug;
use crate::store::{AgentRegistry, StoreError};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::Path;

/// The most parent links an ancestry walk follows before it reports [`AreaTreeError::TooDeep`].
pub const MAX_AREA_DEPTH: usize = 32;

/// The Owner-protected workspace configuration file, relative to the workspace root.
pub const WORKSPACE_CONFIG: &str = ".agents/ferroloop.toml";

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
    let mut chain: Vec<String> = Vec::new();
    let mut current = area;
    while let Some(parent) = current.parent.as_deref() {
        if parent == area.area_key || chain.iter().any(|seen| seen == parent) {
            return Err(AreaTreeError::Cycle(parent.to_string()));
        }
        if chain.len() >= MAX_AREA_DEPTH {
            return Err(AreaTreeError::TooDeep(area.area_key.clone()));
        }
        let Some(next) = areas.get(parent) else {
            return Err(AreaTreeError::UnknownParent {
                area: current.area_key.clone(),
                parent: parent.to_string(),
            });
        };
        chain.push(parent.to_string());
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
/// Refuses unknown areas, a cycle, and any link that would leave an area that walks cleanly
/// today with a broken or over-deep chain.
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
    // A walk that comes back to `key` reports a cycle (see `parent_chain`).
    if matches!(parent_chain(&after, &updated), Err(AreaTreeError::Cycle(_))) {
        return Err(ParentLinkError::Cycle { area: key, parent });
    }
    for (other, record) in &after {
        if parent_chain(areas, &areas[other]).is_ok()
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

#[derive(Debug, Default, Deserialize)]
struct WorkspaceConfigFile {
    #[serde(default)]
    directors: DirectorsSection,
}

#[derive(Debug, Default, Deserialize)]
struct DirectorsSection {
    workspace_node: Option<String>,
}

/// The configured Workspace area key from `<workspace_root>/.agents/ferroloop.toml`
/// (`[directors] workspace_node`). Read from the workspace on disk, never from a pull request
/// head. A missing, unreadable or invalid file, or an invalid key, gives `None`: the Workspace
/// level is then unnamed and directed by `lab_manager` agents only.
pub fn workspace_area_from(workspace_root: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(workspace_root.join(WORKSPACE_CONFIG)).ok()?;
    let file: WorkspaceConfigFile = toml::from_str(&raw).ok()?;
    validate_slug(file.directors.workspace_node?.trim()).ok()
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
    /// Build the tree from registry records. Only active agents direct anything.
    pub fn new(
        agents: &[AgentRecord],
        areas: impl IntoIterator<Item = AreaRecord>,
        workspace_area: Option<String>,
    ) -> Self {
        let areas: BTreeMap<String, AreaRecord> = areas
            .into_iter()
            .map(|area| (area.area_key.clone(), area))
            .collect();
        let mut tree = Self {
            in_use: areas.values().any(|area| area.parent.is_some())
                || agents
                    .iter()
                    .any(|a| a.status == AgentStatus::Active && a.role == AgentRole::Director),
            areas,
            workspace_area,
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

    /// Read areas from `store` and the Workspace area from the workspace configuration.
    pub fn from_registry(
        store: &impl AgentRegistry,
        agents: &[AgentRecord],
        workspace_root: Option<&Path>,
    ) -> Result<Self, StoreError> {
        let areas = store.list_areas()?;
        Ok(Self::new(
            agents,
            areas,
            workspace_root.and_then(workspace_area_from),
        ))
    }

    /// Whether the Director model governs: an active `director` agent exists or an area has a
    /// parent link. Otherwise callers keep the legacy Lead / Lab Manager decisions.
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
        let start = self.level_of(area);
        let Directs::Area(key) = &start else {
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
    fn inheritance_reaches_children_without_their_own_director() {
        let agents = vec![
            agent(1, "jarvis", "artificial-humanity", AgentRole::LabManager),
            agent(2, "adir", "a", AgentRole::Director),
            agent(3, "eng", "b", AgentRole::Tester),
        ];
        let tree = DirectorTree::new(&agents, abcd(), Some("artificial-humanity".into()));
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
        let tree = DirectorTree::new(&agents, abcd(), Some("artificial-humanity".into()));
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
        let tree = DirectorTree::new(&agents, abcd(), None);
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
            None,
        );
        assert!(
            !tree.in_use(),
            "no director and no parent link keeps legacy"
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
        let tree = DirectorTree::new(&agents, areas, Some("artificial-humanity".into()));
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
    fn workspace_area_is_read_from_the_config_file_with_a_safe_fallback() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(workspace_area_from(dir.path()), None);
        std::fs::create_dir_all(dir.path().join(".agents")).unwrap();
        let file = dir.path().join(WORKSPACE_CONFIG);
        std::fs::write(
            &file,
            "[directors]\nworkspace_node = \"artificial-humanity\"\n",
        )
        .unwrap();
        assert_eq!(
            workspace_area_from(dir.path()).as_deref(),
            Some("artificial-humanity")
        );
        std::fs::write(&file, "[directors]\nworkspace_node = \"Not A Slug!\"\n").unwrap();
        assert_eq!(workspace_area_from(dir.path()), None);
        std::fs::write(&file, "not toml [").unwrap();
        assert_eq!(workspace_area_from(dir.path()), None);
        std::fs::write(&file, "[other]\nkey = 1\n").unwrap();
        assert_eq!(workspace_area_from(dir.path()), None);
    }
}
