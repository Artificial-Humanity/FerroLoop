//! Project display paths and their projection from the workspace registry.

use std::collections::{BTreeMap, btree_map::Entry};

use fl_core::agent::AreaRecord;
use fl_core::authority::parent_chain;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

use crate::api::HttpRequest;
use crate::project_init::{
    InitError, checked_display_name, checked_slug, conflict, invalid, slug_from_display,
};

pub(crate) fn display_path(raw: &str) -> Result<String, InitError> {
    let name = checked_display_name(raw)?;
    let segments: Vec<_> = name.split('/').map(str::trim).collect();
    if segments.iter().any(|s| s.is_empty()) {
        return Err(invalid("name: use nonempty parts separated by '/'"));
    }
    Ok(segments.join("/").nfc().collect())
}

pub(crate) fn matches_display_path(raw: &str, name: &str) -> bool {
    raw == name || display_path(raw).is_ok_and(|path| path == name)
}

/// Use the existing flat-name slug form for ASCII names. For hierarchical names, each
/// segment must produce its own kebab-case token. Ignore combining marks on Latin letters.
pub(crate) fn slug_from_project_name(name: &str) -> Result<String, InitError> {
    if name.is_ascii() && !name.contains('/') {
        return slug_from_display(name);
    }
    let cannot_derive = || {
        invalid(format!(
            "cannot derive a project slug from `{name}`. Pass --slug or set `slug` explicitly"
        ))
    };
    let nested = name.contains('/');
    let mut tokens = Vec::new();
    for segment in name.split('/') {
        let mut token = String::new();
        let mut latin = false;
        for c in segment.nfd() {
            if is_combining_mark(c) && latin {
                continue;
            }
            latin = c.is_ascii_alphabetic();
            if !c.is_ascii() && c.is_alphabetic() {
                return Err(cannot_derive());
            }
            if c.is_ascii_alphanumeric() || (!nested && c == '_') {
                token.push(c.to_ascii_lowercase());
            } else if !token.ends_with('-') {
                token.push('-');
            }
        }
        let token = token.trim_matches('-');
        if token.is_empty() {
            return Err(cannot_derive());
        }
        tokens.push(token.to_string());
    }
    checked_slug(&tokens.join("-")).map_err(|_| cannot_derive())
}

/// Return the verified root-to-parent chain from the registry's stored links.
/// Callers display areas with malformed or incomplete chains as roots.
fn ancestors(areas: &BTreeMap<String, AreaRecord>, area: &AreaRecord) -> Option<Vec<String>> {
    let mut links = parent_chain(areas, area).ok()?;
    links.reverse();
    Some(links)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum HierarchyProjection {
    Full,
    ParentsOnly,
}

impl HierarchyProjection {
    pub(crate) fn from_request(req: &HttpRequest) -> Self {
        if req
            .query
            .get("include_ancestors")
            .is_some_and(|value| value == "0")
        {
            Self::ParentsOnly
        } else {
            Self::Full
        }
    }
}

/// Project links from one registry snapshot. The compact view verifies the whole graph
/// once and does not build an ancestor list for each row.
pub(crate) struct AreaHierarchy<'a> {
    areas: &'a BTreeMap<String, AreaRecord>,
    chains: Option<BTreeMap<&'a str, ParentChain>>,
}

impl<'a> AreaHierarchy<'a> {
    pub(crate) fn new(
        areas: &'a BTreeMap<String, AreaRecord>,
        projection: HierarchyProjection,
    ) -> Self {
        let chains =
            (projection == HierarchyProjection::ParentsOnly).then(|| verify_parent_chains(areas));
        Self { areas, chains }
    }

    pub(crate) fn links(&self, area: &AreaRecord) -> (Option<String>, Vec<String>) {
        if let Some(chains) = &self.chains {
            let parent = if chains.get(area.area_key.as_str()) == Some(&ParentChain::Verified) {
                area.parent.clone()
            } else {
                None
            };
            return (parent, Vec::new());
        }
        let links = ancestors(self.areas, area).unwrap_or_default();
        (links.last().cloned(), links)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ParentChain {
    Visiting,
    Verified,
    Unverified,
}

fn verify_parent_chains(areas: &BTreeMap<String, AreaRecord>) -> BTreeMap<&str, ParentChain> {
    let mut chains = BTreeMap::new();
    let mut path = Vec::new();
    for key in areas.keys() {
        let mut current = key.as_str();
        let result = loop {
            match chains.entry(current) {
                Entry::Occupied(entry) => {
                    // Visiting means the current walk has returned to one of its own nodes.
                    break match entry.get() {
                        ParentChain::Visiting => ParentChain::Unverified,
                        known => *known,
                    };
                }
                Entry::Vacant(entry) => {
                    let Some(area) = areas.get(current) else {
                        break ParentChain::Unverified;
                    };
                    let Some(parent) = area.parent.as_deref() else {
                        entry.insert(ParentChain::Verified);
                        break ParentChain::Verified;
                    };
                    entry.insert(ParentChain::Visiting);
                    path.push(current);
                    current = parent;
                }
            }
        };
        for key in path.drain(..) {
            chains.insert(key, result);
        }
    }
    chains
}

/// Resolve one parent segment beneath the already selected parent. As in the roster,
/// a linked area contributes its leaf label and a root keeps its whole stored name.
pub(crate) fn placement_parent<'a>(
    areas: &'a BTreeMap<String, AreaRecord>,
    parent: Option<&str>,
    prefix: &str,
) -> Result<Option<&'a AreaRecord>, InitError> {
    let (_, label) = prefix.rsplit_once('/').unwrap_or(("", prefix));
    let mut found = None;
    let mut incompatible = false;
    for area in areas.values() {
        let raw_match = matches_display_path(&area.name, prefix);
        let label_match = if area.parent.is_some() {
            let (_, leaf) = area.name.rsplit_once('/').unwrap_or(("", &area.name));
            matches_display_path(leaf, label)
        } else {
            raw_match
        };
        let direct_match = area.parent.as_deref() == parent && label_match;
        if !raw_match && !direct_match {
            continue;
        }
        let verified = parent_chain(areas, area).is_ok();
        if direct_match && verified {
            if found.replace(area).is_some() {
                return Err(conflict(format!("project parent `{prefix}` is ambiguous")));
            }
        } else {
            // Keep legacy root names and broken chains from being shadowed. For a
            // valid linked area, only its current parent and leaf label locate it.
            incompatible |= !verified || area.parent.is_none();
        }
    }
    if incompatible {
        return Err(conflict(format!(
            "project parent `{prefix}` has an incompatible parent chain"
        )));
    }
    Ok(found)
}

pub(crate) fn roster_areas(
    areas: Vec<AreaRecord>,
    projection: HierarchyProjection,
) -> Vec<serde_json::Value> {
    let areas: BTreeMap<_, _> = areas
        .into_iter()
        .map(|area| (area.area_key.clone(), area))
        .collect();
    let hierarchy = AreaHierarchy::new(&areas, projection);
    areas
        .values()
        .map(|area| {
            let (parent, ancestors) = hierarchy.links(area);
            let mut row = serde_json::to_value(area).expect("area records serialize as objects");
            row["parent"] = serde_json::json!(parent);
            if projection == HierarchyProjection::Full {
                row["ancestors"] = serde_json::json!(ancestors);
            }
            row
        })
        .collect()
}
