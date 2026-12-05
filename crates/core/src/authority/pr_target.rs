//! Hypothetical whole-repository bindings for the Owner's advisory scope preview.
//! These results are never used for review or merge authorization.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;

use serde::{Deserialize, Serialize};

use crate::agent::AreaRecord;
use crate::state::validate_slug;

use super::parent_chain;

pub const MAX_TRIAL_BINDINGS: usize = 256;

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
}

#[derive(Debug, PartialEq, Eq, Serialize)]
pub struct PreviewScope<'a> {
    pub area: &'a str,
    pub stored_parents: Vec<String>,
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
