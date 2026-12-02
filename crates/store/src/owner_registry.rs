//! Ordering and audit for a batch verified against an Owner-designated Git source.

use std::collections::BTreeSet;

use fl_core::agent::{RegistryEvent, RegistryEventKind};
use fl_core::at::At;
use fl_core::authority::AuthorityAudit;
use fl_core::iri::Iri;
use fl_core::store::StoreError;
use serde_json::json;

/// Registry restore inputs. The caller authenticates the Owner and verifies source provenance.
pub struct OwnerRegistryImport<'a> {
    pub events: &'a [RegistryEvent],
    pub source_id: &'a str,
    pub tip_oid: &'a str,
    pub by: &'a str,
    pub at: At,
    pub raise_format: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum RegistryImportMode<'a> {
    Ordinary,
    Trusted,
    Owner(&'a OwnerRegistryImport<'a>),
}

impl<'a> RegistryImportMode<'a> {
    pub(crate) fn allows_authority(self) -> bool {
        !matches!(self, Self::Ordinary)
    }

    pub(crate) fn owner(self) -> Option<&'a OwnerRegistryImport<'a>> {
        match self {
            Self::Owner(import) => Some(import),
            _ => None,
        }
    }
}

pub const FORMAT_CONSENT_REQUIRED: &str =
    "the source designation must permit raising this store's format";
pub const EVENT_ORDER_CONFLICT: &str =
    "Owner Git source and workspace registry event order disagree";

impl OwnerRegistryImport<'_> {
    pub(crate) fn audit(&self, applied_events: usize) -> AuthorityAudit {
        AuthorityAudit {
            change: "registry_git_import".into(),
            by: self.by.to_owned(),
            at_ms: self.at.unix_millis(),
            area: None,
            before: serde_json::Value::Null,
            after: json!({
                "source_id": self.source_id,
                "tip_oid": self.tip_oid,
                "applied_events": applied_events,
            }),
        }
    }
}

/// A later exact replay cannot be skipped if this batch already changed its
/// target. The local event log would then disagree with the source order. Fail
/// the transaction rather than applying an older role or relationship over it.
#[derive(Default)]
pub(crate) struct RegistryReplayOrder {
    areas: BTreeSet<String>,
    agents: BTreeSet<Iri>,
    names: BTreeSet<String>,
}

impl RegistryReplayOrder {
    pub(crate) fn event(
        &mut self,
        event: &RegistryEvent,
        known: bool,
        name_id: impl FnOnce(&str) -> Result<Option<Iri>, StoreError>,
        resolve: impl Fn(&Iri) -> Result<Iri, StoreError>,
    ) -> Result<(), StoreError> {
        match &event.kind {
            RegistryEventKind::AreaUpsert(area) => self.area(&area.area_key, known),
            RegistryEventKind::AreaDelete { area_key } => self.area(area_key, known),
            RegistryEventKind::AgentUpsert(agent) => {
                let raw = agent.id.iri();
                let resolved = resolve(raw)?;
                if let Some(mapped) = name_id(&agent.name_key)? {
                    let primary = resolve(&mapped)?;
                    self.agent(
                        &[raw, &resolved, &mapped, &primary],
                        &[&agent.name_key],
                        known,
                    )
                } else {
                    self.agent(&[raw, &resolved], &[&agent.name_key], known)
                }
            }
            RegistryEventKind::AgentRetire { id } => {
                self.agent(&[id.iri(), &resolve(id.iri())?], &[], known)
            }
        }
    }

    fn area(&mut self, key: &str, known: bool) -> Result<(), StoreError> {
        let key = key.trim().to_ascii_lowercase();
        if known {
            if self.areas.contains(&key) {
                return Err(order_conflict());
            }
        } else {
            self.areas.insert(key);
        }
        Ok(())
    }

    pub(crate) fn agent(
        &mut self,
        ids: &[&Iri],
        names: &[&str],
        known: bool,
    ) -> Result<(), StoreError> {
        if known {
            if ids.iter().any(|id| self.agents.contains(*id))
                || names.iter().any(|name| self.names.contains(*name))
            {
                return Err(order_conflict());
            }
        } else {
            self.agents.extend(ids.iter().map(|id| (*id).clone()));
            self.names
                .extend(names.iter().map(|name| (*name).to_owned()));
        }
        Ok(())
    }
}

fn order_conflict() -> StoreError {
    StoreError::InvalidState(EVENT_ORDER_CONFLICT.into())
}

#[cfg(test)]
mod tests;
