//! Trial and staged whole-repository bindings for the Owner's advisory scope preview.
//! These results are never used for review or merge authorization.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;

use crate::agent::AreaRecord;
use crate::iri::Iri;
use crate::state::{StateEntry, validate_slug};
use crate::store::StoreError;
use serde::{Deserialize, Serialize};

use super::{parent_chain, runtime_value};

pub const MAX_TRIAL_BINDINGS: usize = 256;
pub const REPOSITORY_BINDINGS_SLUG: &str = "fl-authority-pr-repository-bindings";
const MAX_REPOSITORY_BINDINGS: usize = 256;
const AREA_EVENT_PREFIX: &str = "registry-event:";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TrialBinding {
    pub repository_id: NonZeroU64,
    pub area: String,
}

/// A trial set belongs to one provider API origin, selected by the caller of this resolver.
pub struct TrialBindings(BTreeMap<NonZeroU64, BTreeSet<String>>);

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum InvalidTrialBindings {
    #[error("a trial set may contain at most {MAX_TRIAL_BINDINGS} bindings")]
    TooMany,
    #[error("a trial binding must name a valid area slug")]
    InvalidArea,
    #[error("the trial set repeats a repository and area pair")]
    DuplicateBinding,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum UnresolvedScope {
    NoBinding,
    SharedRepository,
    UnknownArea,
    VirtualArea,
    BrokenAncestry,
    StaleArea,
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct PreviewScope<'a> {
    pub area: &'a str,
    pub stored_parents: Vec<String>,
}

/// The canonical configured API origin and verified positive base repository ID.
/// The repository locator is intentionally absent from the key.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepositoryKey {
    pub github_api_origin: String,
    pub repository_id: NonZeroU64,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RepositoryBinding {
    pub repository: RepositoryKey,
    pub area: String,
    // Earlier claims contain an unprefixed row digest and require a fresh verification.
    area_revision: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RepositoryBindings(Vec<RepositoryBinding>);

impl RepositoryBindings {
    /// Decode the reserved local state. Lack of a row means no staged bindings.
    pub fn from_entry(entry: Option<StateEntry>) -> Result<Self, StoreError> {
        let Some(value) = runtime_value(entry, REPOSITORY_BINDINGS_SLUG)? else {
            return Ok(Self::default());
        };
        let bindings: Self = serde_json::from_value(value).map_err(|error| {
            StoreError::InvalidState(format!("invalid Director repository bindings: {error}"))
        })?;
        // Reject duplicate or unordered rows rather than letting lookup select one.
        if bindings.0.len() > MAX_REPOSITORY_BINDINGS
            || bindings
                .0
                .windows(2)
                .any(|pair| pair[0].key() >= pair[1].key())
        {
            return Err(StoreError::InvalidState(
                "invalid Director repository binding order or count".into(),
            ));
        }
        Ok(bindings)
    }

    /// Add or refresh only this repository and area pair. Other claims survive.
    pub fn set(
        &mut self,
        repository: RepositoryKey,
        area: &str,
        area_event: &Iri,
    ) -> Result<(Option<RepositoryBinding>, RepositoryBinding), TooManyRepositoryBindings> {
        let binding = RepositoryBinding {
            repository,
            area: area.to_owned(),
            area_revision: format!("{AREA_EVENT_PREFIX}{area_event}"),
        };
        let before = match self
            .0
            .binary_search_by_key(&binding.key(), RepositoryBinding::key)
        {
            Ok(index) => Some(std::mem::replace(&mut self.0[index], binding.clone())),
            Err(index) if self.0.len() < MAX_REPOSITORY_BINDINGS => {
                self.0.insert(index, binding.clone());
                None
            }
            Err(_) => return Err(TooManyRepositoryBindings),
        };
        Ok((before, binding))
    }

    pub fn remove(&mut self, repository: &RepositoryKey, area: &str) -> Option<RepositoryBinding> {
        let index = self
            .0
            .binary_search_by_key(&(repository, area), RepositoryBinding::key)
            .ok()?;
        Some(self.0.remove(index))
    }

    /// Use one registry snapshot for the binding, registered row and parent chain.
    pub fn scope(
        &self,
        repository: &RepositoryKey,
        areas: Vec<AreaRecord>,
        area_events: &BTreeMap<String, Iri>,
    ) -> Result<PreviewScope<'_>, UnresolvedScope> {
        let mut claims = self.0.iter().filter(|row| &row.repository == repository);
        let claim = claims.next().ok_or(UnresolvedScope::NoBinding)?;
        // Even a stale competing claim requires explicit Owner resolution.
        if claims.next().is_some() {
            return Err(UnresolvedScope::SharedRepository);
        }
        let area = areas
            .iter()
            .find(|area| area.area_key == claim.area)
            .ok_or(UnresolvedScope::UnknownArea)?;
        if area.is_virtual() {
            return Err(UnresolvedScope::VirtualArea);
        }
        if area_events.get(&claim.area).is_none_or(|id| {
            claim.area_revision.strip_prefix(AREA_EVENT_PREFIX) != Some(id.as_str())
        }) {
            return Err(UnresolvedScope::StaleArea);
        }
        preview_scope(&claim.area, areas)
    }
}

#[derive(Debug, thiserror::Error)]
#[error("at most {MAX_REPOSITORY_BINDINGS} repository and area claims may be staged")]
pub struct TooManyRepositoryBindings;

impl RepositoryBinding {
    fn key(&self) -> (&RepositoryKey, &str) {
        (&self.repository, &self.area)
    }
}

impl TrialBindings {
    pub fn new(rows: Vec<TrialBinding>) -> Result<Self, InvalidTrialBindings> {
        if rows.len() > MAX_TRIAL_BINDINGS {
            return Err(InvalidTrialBindings::TooMany);
        }
        let mut bindings: BTreeMap<_, BTreeSet<_>> = BTreeMap::new();
        for row in rows {
            let area = validate_slug(&row.area).map_err(|_| InvalidTrialBindings::InvalidArea)?;
            if !bindings.entry(row.repository_id).or_default().insert(area) {
                return Err(InvalidTrialBindings::DuplicateBinding);
            }
        }
        Ok(Self(bindings))
    }

    pub fn target(&self, repository_id: NonZeroU64) -> Result<&str, UnresolvedScope> {
        let claims = self
            .0
            .get(&repository_id)
            .ok_or(UnresolvedScope::NoBinding)?;
        if claims.len() != 1 {
            return Err(UnresolvedScope::SharedRepository);
        }
        Ok(claims.first().expect("one claim"))
    }
}

/// Validate the candidate against a single registry snapshot. The output reports
/// stored parent links, leaving any implicit Workspace level to the Director model.
pub fn preview_scope(
    target: &str,
    areas: Vec<AreaRecord>,
) -> Result<PreviewScope<'_>, UnresolvedScope> {
    let mut by_key = BTreeMap::new();
    for area in areas {
        if by_key.insert(area.area_key.clone(), area).is_some() {
            return Err(UnresolvedScope::BrokenAncestry);
        }
    }
    let area = by_key.get(target).ok_or(UnresolvedScope::UnknownArea)?;
    if area.is_virtual() {
        return Err(UnresolvedScope::VirtualArea);
    }
    let stored_parents =
        parent_chain(&by_key, area).map_err(|_| UnresolvedScope::BrokenAncestry)?;
    Ok(PreviewScope {
        area: target,
        stored_parents,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::at::At;

    fn binding(repository_id: u64, area: &str) -> TrialBinding {
        TrialBinding {
            repository_id: NonZeroU64::new(repository_id).unwrap(),
            area: area.into(),
        }
    }

    fn area(key: &str, path: Option<&str>, parent: Option<&str>) -> AreaRecord {
        AreaRecord {
            area_key: key.into(),
            name: key.into(),
            path: path.map(str::to_string),
            parent: parent.map(str::to_string),
            purpose: format!("Purpose for {key}"),
            updated_at: At::from_unix_millis(1),
            by: "owner".into(),
        }
    }

    fn repository(origin: &str, id: u64) -> RepositoryKey {
        RepositoryKey {
            github_api_origin: origin.to_owned(),
            repository_id: id.try_into().unwrap(),
        }
    }

    #[test]
    fn staged_repository_scope_uses_both_key_parts_and_keeps_stale_competitors() {
        let public = repository("https://api.github.com", 10);
        let enterprise = repository("https://git.example.com", 10);
        let other_id = repository("https://api.github.com", 11);
        let one = area("one", Some("/one"), None);
        let two = area("two", Some("/two"), None);
        let one_event = crate::ids::seq_iri(1);
        let two_event = crate::ids::seq_iri(2);
        let area_events = BTreeMap::from([
            ("one".into(), one_event.clone()),
            ("two".into(), two_event.clone()),
        ]);
        let mut bindings = RepositoryBindings::default();
        bindings.set(enterprise.clone(), "two", &two_event).unwrap();
        bindings.set(public.clone(), "one", &one_event).unwrap();
        let areas = vec![one.clone(), two.clone()];
        assert_eq!(
            bindings
                .scope(&public, areas.clone(), &area_events)
                .unwrap()
                .area,
            "one"
        );
        assert_eq!(
            bindings
                .scope(&enterprise, areas.clone(), &area_events)
                .unwrap()
                .area,
            "two"
        );
        assert_eq!(
            bindings.scope(&other_id, areas.clone(), &area_events),
            Err(UnresolvedScope::NoBinding)
        );

        bindings.set(public.clone(), "two", &two_event).unwrap();
        assert_eq!(
            bindings.scope(&public, vec![one.clone()], &area_events),
            Err(UnresolvedScope::SharedRepository)
        );
        assert!(bindings.remove(&public, "two").is_some());
        assert_eq!(
            bindings
                .scope(&public, vec![one], &area_events)
                .unwrap()
                .area,
            "one"
        );
        assert_eq!(
            bindings
                .scope(&enterprise, vec![two], &area_events)
                .unwrap()
                .area,
            "two"
        );
    }

    #[test]
    fn row_digest_claims_remain_listable_and_require_fresh_verification() {
        let repository = repository("https://api.github.com", 10);
        let record = area("target", Some("/target"), None);
        let event = crate::ids::seq_iri(1);
        let area_events = BTreeMap::from([("target".into(), event.clone())]);
        let mut bindings: RepositoryBindings = serde_json::from_value(serde_json::json!([{
            "repository": repository,
            "area": "target",
            "area_revision": "12cc5ee0ffac1533feb9618f773d6d00c83811adcc5c813427ce1846d1ddaae8"
        }]))
        .unwrap();
        assert_eq!(
            bindings.scope(&repository, vec![record.clone()], &area_events),
            Err(UnresolvedScope::StaleArea)
        );
        assert_eq!(
            serde_json::to_value(&bindings).unwrap()[0]["area"],
            "target"
        );
        assert!(bindings.remove(&repository, "target").is_some());
        bindings.set(repository.clone(), "target", &event).unwrap();
        assert_eq!(
            bindings.scope(&repository, vec![record.clone()], &BTreeMap::new()),
            Err(UnresolvedScope::StaleArea)
        );
        assert_eq!(
            bindings
                .scope(&repository, vec![record], &area_events)
                .unwrap()
                .area,
            "target"
        );
    }

    #[test]
    fn trial_bindings_match_numeric_ids_and_expose_shared_repositories() {
        let bindings = TrialBindings::new(vec![
            binding(21, "other"),
            binding(22, "Kaggle"),
            binding(22, "gaming-agent"),
        ])
        .unwrap();
        assert_eq!(bindings.target(21.try_into().unwrap()), Ok("other"));
        assert_eq!(
            bindings.target(22.try_into().unwrap()),
            Err(UnresolvedScope::SharedRepository)
        );
        assert_eq!(
            bindings.target(23.try_into().unwrap()),
            Err(UnresolvedScope::NoBinding)
        );
    }

    #[test]
    fn trial_bindings_refuse_duplicate_pairs_malformed_slugs_and_oversized_sets() {
        assert!(matches!(
            TrialBindings::new(vec![binding(21, "Kaggle"), binding(21, "kaggle")]),
            Err(InvalidTrialBindings::DuplicateBinding)
        ));
        assert!(matches!(
            TrialBindings::new(vec![binding(21, "kaggle/gaming-agent")]),
            Err(InvalidTrialBindings::InvalidArea)
        ));
        assert!(matches!(
            TrialBindings::new(
                (0..=MAX_TRIAL_BINDINGS)
                    .map(|_| binding(21, "kaggle"))
                    .collect()
            ),
            Err(InvalidTrialBindings::TooMany)
        ));
    }

    #[test]
    fn scope_requires_a_repository_area_and_a_valid_chain_of_stored_parent_links() {
        let project = area("child", Some("/outside-the-parent"), Some("parent"));
        let parent = area("parent", None, None);
        assert_eq!(
            preview_scope("child", vec![project.clone(), parent.clone()]),
            Ok(PreviewScope {
                area: "child",
                stored_parents: vec!["parent".into()],
            })
        );
        assert_eq!(
            preview_scope("parent", vec![project.clone(), parent]),
            Err(UnresolvedScope::VirtualArea)
        );
        assert_eq!(
            preview_scope("unknown", vec![project.clone()]),
            Err(UnresolvedScope::UnknownArea)
        );
        assert_eq!(
            preview_scope("child", vec![project.clone()]),
            Err(UnresolvedScope::BrokenAncestry)
        );
        assert_eq!(
            preview_scope("child", vec![project, area("parent", None, Some("child"))]),
            Err(UnresolvedScope::BrokenAncestry)
        );
    }
}
