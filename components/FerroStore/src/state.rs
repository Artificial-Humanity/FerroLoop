//! `RedbStore` persistence for [`StateStore`] and [`AgentRegistry`].

use std::borrow::Cow;
use std::collections::BTreeMap;

use fl_core::agent::{
    AgentRecord, AgentRegistrationPolicy, AgentRole, AgentStatus, AreaRecord, RegisterAgentArgs,
    RegistryEvent, RegistryEventKind, validate_agent_identity,
};
use fl_core::at::At;
use fl_core::authority::{DIRECTOR_SETTING_SLUG, director_setting_from_entry};
use fl_core::ids::{AgentId, Kind, RevisionId, StateId};
use fl_core::iri::Iri;
use fl_core::state::{
    MemoryLifecycle, MergeMode, RuntimeEntry, SensitivityPatch, StateConcern, StateConflict,
    StateEntry, StateError, StatePayload, StateRevision, StateScope, StateSyncCursor,
    UpsertStateArgs, compute_append_merge, compute_last_writer_merge, is_ancestor_in_dag,
    lowest_common_ancestor_in_dag, sorted_parents, validate_slug,
};
use fl_core::store::{
    AgentRegistry, RegistryImportDeferrals, RegistryImportReport, StateStore, StoreError,
    check_state_revision_key, check_state_revision_relocation_source,
};
use redb::{ReadableTable, TableDefinition};

use crate::{
    ALIASES, FORMAT_WITH_AREA_DELETE, FORMAT_WITH_AREA_PARENT, FORMAT_WITH_STATE, HANDLE_OF,
    HANDLES, IDS, META, RedbStore, additive, backend, decode, index_new, json_at, locate_in, mint,
    raise_format,
};

pub(crate) const STATE_ENTRIES: TableDefinition<&str, &str> = TableDefinition::new("state_entries");
pub(crate) const STATE_KEYS: TableDefinition<(&str, &str, &str), &str> =
    TableDefinition::new("state_keys");
pub(crate) const STATE_REVISIONS: TableDefinition<u64, &str> =
    TableDefinition::new("state_revisions");
pub(crate) const STATE_REVISION_IDS: TableDefinition<&str, u64> =
    TableDefinition::new("state_revision_ids");
pub(crate) const STATE_CONFLICTS: TableDefinition<&str, &str> =
    TableDefinition::new("state_conflicts");
pub(crate) const STATE_SYNC_CURSORS: TableDefinition<&str, &str> =
    TableDefinition::new("state_sync_cursors");
pub(crate) const AGENTS: TableDefinition<&str, &str> = TableDefinition::new("agents");
pub(crate) const AGENT_BY_NAME: TableDefinition<&str, &str> = TableDefinition::new("agent_by_name");
pub(crate) const AREAS: TableDefinition<&str, &str> = TableDefinition::new("areas");
pub(crate) const AGENT_EVENTS: TableDefinition<u64, &str> = TableDefinition::new("agent_events");
pub(crate) const AGENT_EVENT_IDS: TableDefinition<&str, u64> =
    TableDefinition::new("agent_event_ids");

const NEXT_STATE_REV: &str = "next_state_rev";
const NEXT_AGENT_EVENT: &str = "next_agent_event";

#[derive(Clone, Copy)]
pub(crate) enum RegistryImportMode {
    Trusted,
    Ordinary,
}

/// The log retains the event even when a later write removes the live row.
pub(crate) fn registry_event_format(event: &RegistryEvent) -> u64 {
    match &event.kind {
        RegistryEventKind::AreaDelete { .. } => FORMAT_WITH_AREA_DELETE,
        RegistryEventKind::AreaUpsert(area) if area.parent.is_some() => FORMAT_WITH_AREA_PARENT,
        _ => FORMAT_WITH_STATE,
    }
}

pub(crate) fn canonical_scope(scope: &StateScope) -> Result<StateScope, StoreError> {
    StateScope::from_wire(&scope.as_wire()).map_err(|e| StoreError::InvalidState(e.to_string()))
}

// Older senders projected these two fields. A replay may only accept those
// spellings with local identity evidence. The retained revision stays exact.
fn state_ids(rev: &mut StateRevision) -> impl Iterator<Item = &mut StateId> {
    let target = match &mut rev.payload {
        StatePayload::Memory(memory) => memory.superseded_by.as_mut(),
        _ => None,
    };
    std::iter::once(&mut rev.entry_id).chain(target)
}

#[derive(Default)]
pub(crate) struct StateImportChecks<'a> {
    by_entry: BTreeMap<&'a StateId, Vec<(usize, &'a StateRevision)>>,
    retained_through: u64,
    replay_ids: Vec<(RevisionId, StateId, StateId)>,
    pending_targets: BTreeMap<StateId, Vec<StateId>>,
}

fn changed_revision(id: RevisionId) -> StoreError {
    StoreError::Tampered {
        id: id.0,
        detail: "state revision payload differs from stored copy".into(),
    }
}

fn invalid_target(id: &StateId) -> StoreError {
    StoreError::InvalidState(format!(
        "superseded_by target `{id}` does not exist as a Memory entry"
    ))
}

fn check_replacement(source: &Iri, target: &StateId) -> Result<(), StoreError> {
    if source == target.iri() {
        return Err(StoreError::InvalidState(
            StateError::SelfSupersede(target.clone()).to_string(),
        ));
    }
    Ok(())
}

/// Compare live IDs even if the caller used an alias. Only an import can
/// supply a missing primary through a later relocation in this transaction.
pub(crate) fn check_memory_target(
    source: &StateId,
    payload: &StatePayload,
    import: Option<&mut StateImportChecks<'_>>,
    load: impl FnOnce(&Iri) -> Result<Option<StateEntry>, StoreError>,
) -> Result<(), StoreError> {
    if let StatePayload::Memory(memory) = payload
        && let Some(target) = &memory.superseded_by
    {
        match (load(target.iri())?, import) {
            (Some(entry), _) if entry.concern == StateConcern::Memory => {
                check_replacement(source.iri(), &entry.id)?;
            }
            (None, Some(checks)) => checks
                .pending_targets
                .entry(target.clone())
                .or_default()
                .push(source.clone()),
            _ => return Err(invalid_target(target)),
        }
    }
    Ok(())
}

impl<'a> StateImportChecks<'a> {
    pub(crate) fn new(revs: &'a [StateRevision], retained_through: u64) -> Self {
        let mut checks = Self {
            retained_through,
            ..Self::default()
        };
        for (position, rev) in revs.iter().enumerate() {
            checks
                .by_entry
                .entry(&rev.entry_id)
                .or_default()
                .push((position, rev));
        }
        checks
    }

    /// An immutable history can introduce an old ID before replaying the live
    /// primary. Require a later exact same-key replay before aliasing the
    /// previously unseen ID to the primary already held by this peer.
    pub(crate) fn has_later_primary_replay(
        &self,
        position: usize,
        key: &StateRevision,
        primary: &StateId,
        load: impl Fn(&RevisionId) -> Result<Option<(u64, StateRevision)>, StoreError>,
    ) -> Result<bool, StoreError> {
        let Some(revisions) = self.by_entry.get(primary) else {
            return Ok(false);
        };
        for &(later, rev) in revisions.iter().rev() {
            if later <= position {
                break;
            }
            if rev.concern == key.concern
                && rev.slug.eq_ignore_ascii_case(&key.slug)
                && canonical_scope(&rev.scope)? == key.scope
                && let Some((seq, stored)) = load(&rev.revision_id)?
                && seq <= self.retained_through
                && stored == *rev
            {
                return Ok(true);
            }
        }
        Ok(false)
    }

    pub(crate) fn replay(
        &mut self,
        mut existing: StateRevision,
        mut rev: StateRevision,
    ) -> Result<(), StoreError> {
        // Compare everything else immediately, including the original slug.
        // Keep only the differing ID pairs until the transaction is complete.
        if existing == rev {
            return Ok(());
        }
        let revision_id = rev.revision_id.clone();
        for (stored, incoming) in state_ids(&mut existing).zip(state_ids(&mut rev)) {
            if stored != incoming {
                self.replay_ids
                    .push((revision_id.clone(), stored.clone(), incoming.clone()));
                *stored = incoming.clone();
            }
        }
        if existing != rev {
            return Err(changed_revision(rev.revision_id));
        }
        Ok(())
    }

    // Called only after a verified same-key move, never a new entry.
    pub(crate) fn relocated(
        &mut self,
        entry: &StateEntry,
        resolve: impl Fn(&Iri) -> Result<Iri, StoreError>,
    ) -> Result<(), StoreError> {
        if entry.concern == StateConcern::Memory
            && let Some(sources) = self.pending_targets.remove(&entry.id)
        {
            for source in sources {
                check_replacement(&resolve(source.iri())?, &entry.id)?;
            }
        }
        Ok(())
    }

    pub(crate) fn finish(
        self,
        resolve: impl Fn(&Iri) -> Result<Iri, StoreError>,
        live: impl Fn(&StateId) -> Result<bool, StoreError>,
        history: impl Fn(&StateId) -> Result<Vec<StateRevision>, StoreError>,
    ) -> Result<(), StoreError> {
        // An older peer that received both generations could export the
        // replacement ID for both. Require independent evidence for each
        // primary from before this batch, without creating an alias.
        // Two distinct live entries can be ambiguous legacy keys.
        let mut keys = BTreeMap::new();
        for (revision, stored, incoming) in self.replay_ids {
            let stored = StateId(resolve(stored.iri())?);
            let incoming = StateId(resolve(incoming.iri())?);
            if stored == incoming {
                continue;
            }
            for id in [&stored, &incoming] {
                if !keys.contains_key(id) {
                    let Some(key) = retained_key(&history(id)?) else {
                        return Err(changed_revision(revision));
                    };
                    keys.insert(id.clone(), (key, live(id)?));
                }
            }
            let (stored_key, stored_live) = &keys[&stored];
            let (incoming_key, incoming_live) = &keys[&incoming];
            if stored_key != incoming_key || (*stored_live && *incoming_live) {
                return Err(changed_revision(revision));
            }
        }
        if let Some(target) = self.pending_targets.keys().next() {
            return Err(invalid_target(target));
        }
        Ok(())
    }
}

/// Use the validated slug for Core's immutable-key checks, never for replay.
pub(crate) fn revision_key(rev: &StateRevision) -> Result<Cow<'_, StateRevision>, StoreError> {
    let slug = validate_slug(&rev.slug).map_err(|e| StoreError::InvalidState(e.to_string()))?;
    let mut key = Cow::Borrowed(rev);
    if slug != rev.slug {
        key.to_mut().slug = slug;
    }
    Ok(key)
}

pub(crate) fn canonical_entry(mut entry: StateEntry) -> StateEntry {
    entry.slug.make_ascii_lowercase();
    entry
}

/// A conflict can leave the local head unchanged. Persist its canonical
/// spelling even in that case, after checking the full immutable key.
pub(crate) fn check_live_key(
    key: &StateRevision,
    entry: &mut StateEntry,
) -> Result<bool, StoreError> {
    let migrate = entry.slug != key.slug;
    entry.slug.make_ascii_lowercase();
    check_state_revision_key(key, entry)?;
    Ok(migrate)
}

pub(crate) enum StateAccess<'a> {
    Read(&'a StateScope, &'a str),
    Write,
}

#[derive(PartialEq, Eq)]
pub(crate) struct StateKey {
    scope: String,
    concern: StateConcern,
    slug: String,
}

impl StateKey {
    fn from_revision(rev: &StateRevision) -> Self {
        Self {
            scope: rev.scope.as_wire(),
            concern: rev.concern,
            slug: rev.slug.to_ascii_lowercase(),
        }
    }

    pub(crate) fn parts(&self) -> (&str, &str, &str) {
        (&self.scope, self.concern.as_wire(), &self.slug)
    }
}

// Neither a missing history nor a history with conflicting keys proves identity.
fn retained_key(history: &[StateRevision]) -> Option<StateKey> {
    let (first, rest) = history.split_first()?;
    rest.iter()
        .all(|rev| {
            rev.scope == first.scope
                && rev.concern == first.concern
                && rev.slug.eq_ignore_ascii_case(&first.slug)
        })
        .then(|| StateKey::from_revision(first))
}

/// Deletion removes the live entry but leaves the ID and its immutable key
/// in the revision log. Check it before a collision can relocate another row.
pub(crate) fn check_retained_key(
    rev: &StateRevision,
    history: &[StateRevision],
) -> Result<(), StoreError> {
    if retained_key(history) != Some(StateKey::from_revision(rev)) {
        return Err(StoreError::Tampered {
            id: rev.entry_id.0.clone(),
            detail: "revision does not match retained (scope, concern, slug)".into(),
        });
    }
    Ok(())
}

/// Reads can inspect an exact spelling. Writes must rule out every other
/// spelling of both scope and slug, even when two keys name the same ID.
pub(crate) fn find_state_key(
    scope: &StateScope,
    concern: StateConcern,
    slug: &str,
    access: StateAccess<'_>,
    get: impl Fn(&StateKey) -> Result<Option<Iri>, StoreError>,
    visit: impl FnOnce(&StateKey, &mut dyn FnMut(&str, &str)) -> Result<(), StoreError>,
) -> Result<Option<(StateKey, Iri)>, StoreError> {
    let canonical = StateKey {
        scope: scope.as_wire(),
        concern,
        slug: slug.to_owned(),
    };
    if let StateAccess::Read(requested, name) = access
        && (requested != scope || name != slug)
    {
        let exact = StateKey {
            scope: requested.as_wire(),
            concern,
            slug: name.to_owned(),
        };
        if let Some(id) = get(&exact)? {
            return Ok(Some((exact, id)));
        }
    }
    let indexed = get(&canonical)?;
    if indexed.is_some() && matches!(access, StateAccess::Read(..)) {
        return Ok(indexed.map(|id| (canonical, id)));
    }

    let mut found = None;
    let mut ambiguous = false;
    visit(&canonical, &mut |wire, name| {
        if (wire != canonical.scope || name != slug)
            && wire.eq_ignore_ascii_case(&canonical.scope)
            && name.eq_ignore_ascii_case(slug)
        {
            if found.is_some() {
                ambiguous = true;
            } else {
                found = Some(StateKey {
                    scope: wire.to_owned(),
                    concern,
                    slug: name.to_owned(),
                });
            }
        }
    })?;
    let Some(physical) = found else {
        return Ok(indexed.map(|id| (canonical, id)));
    };
    let id = get(&physical)?.ok_or_else(|| decode("state key disappeared during lookup"))?;
    if ambiguous || indexed.is_some() {
        return Err(StoreError::Tampered {
            id,
            detail: "multiple state keys have the same canonical (scope, concern, slug)".into(),
        });
    }
    Ok(Some((physical, id)))
}

/// Partition noncanonical spellings by their first uppercase letter, so
/// a lookup for "demo" seeks DEMO..=Demo, dEMO..=dEmo, etc. without
/// scanning unrelated lowercase scopes or slugs.
fn case_ranges(
    canonical: &str,
    mut visit: impl FnMut(&str, &str) -> Result<(), StoreError>,
) -> Result<(), StoreError> {
    let mut first = canonical.to_ascii_uppercase();
    let mut last = canonical.to_owned();
    for (i, byte) in canonical.bytes().enumerate() {
        if byte.is_ascii_lowercase() {
            last[i..=i].make_ascii_uppercase();
            visit(&first, &last)?;
            first[i..=i].make_ascii_lowercase();
            last[i..=i].make_ascii_lowercase();
        }
    }
    Ok(())
}

fn state_index(
    keys: &impl ReadableTable<(&'static str, &'static str, &'static str), &'static str>,
    scope: &StateScope,
    concern: StateConcern,
    slug: &str,
    access: StateAccess<'_>,
) -> Result<Option<(StateKey, Iri)>, StoreError> {
    find_state_key(
        scope,
        concern,
        slug,
        access,
        |key| {
            keys.get(key.parts())
                .map_err(backend)?
                .map(|id| Iri::parse(id.value()).map_err(decode))
                .transpose()
        },
        |canonical, visit| {
            let (wire, kind, slug) = canonical.parts();
            let mut scan = |start: (&str, &str, &str), end: (&str, &str, &str)| {
                for row in keys.range(start..=end).map_err(backend)? {
                    let (key, _) = row.map_err(backend)?;
                    let (scope, concern, name) = key.value();
                    if concern == kind {
                        visit(scope, name);
                    }
                }
                Ok(())
            };
            case_ranges(slug, |first, last| {
                scan((wire, kind, first), (wire, kind, last))
            })?;
            let upper = slug.to_ascii_uppercase();
            case_ranges(wire, |first, last| {
                scan((first, kind, &upper), (last, kind, slug))
            })
        },
    )
}

fn put_state_key(
    tx: &redb::WriteTransaction,
    key: (&str, &str, &str),
    previous: Option<&StateKey>,
    id: &StateId,
) -> Result<(), StoreError> {
    let mut keys = tx.open_table(STATE_KEYS).map_err(backend)?;
    if let Some(old) = previous.filter(|old| old.parts() != key) {
        keys.remove(old.parts()).map_err(backend)?;
    }
    keys.insert(key, id.as_str()).map_err(backend)?;
    Ok(())
}

/// An old key may name an alias, but only its live primary with the exact
/// immutable key can be updated or removed. A dangling key is not a vacancy.
pub(crate) fn checked_state_entry(
    indexed: Iri,
    (primary, kind): (Iri, Kind),
    (scope, concern, slug): (&StateScope, StateConcern, &str),
    load: impl FnOnce(&Iri) -> Result<Option<StateEntry>, StoreError>,
) -> Result<StateEntry, StoreError> {
    if kind != Kind::State {
        return Err(StoreError::WrongKind {
            id: indexed,
            expected: Kind::State,
            found: kind,
        });
    }
    let Some(entry) = load(&primary)?.filter(|entry| {
        entry.id.iri() == &primary
            && entry.concern == concern
            && entry.slug.eq_ignore_ascii_case(slug)
            && &entry.scope == scope
    }) else {
        return Err(StoreError::Tampered {
            id: indexed,
            detail: "state key index does not name a live entry with this (scope, concern, slug)"
                .into(),
        });
    };
    Ok(entry)
}

impl RedbStore {
    /// Resolve a known ID only if its primary has the expected kind.
    fn resolve_typed_id(
        &self,
        tx: &redb::WriteTransaction,
        id: &Iri,
        expected: Kind,
    ) -> Result<Iri, StoreError> {
        match self.locate_for_write(tx, id) {
            Ok((_, found)) if found != expected => Err(StoreError::WrongKind {
                id: id.clone(),
                expected,
                found,
            }),
            Ok((primary, _)) => Ok(primary),
            Err(StoreError::NotOwned { .. }) => Ok(id.clone()),
            Err(error) => Err(error),
        }
    }

    pub(crate) fn resolve_in_wtx(
        &self,
        tx: &redb::WriteTransaction,
        id: &Iri,
    ) -> Result<Iri, StoreError> {
        match self.locate_for_write(tx, id) {
            Ok((primary, _)) => Ok(primary),
            Err(StoreError::NotOwned { .. }) => Ok(id.clone()),
            Err(e) => Err(e),
        }
    }

    pub(crate) fn index_imported_in(
        &self,
        tx: &redb::WriteTransaction,
        kind: Kind,
        id: &Iri,
    ) -> Result<(), StoreError> {
        let already = {
            let ids = tx.open_table(IDS).map_err(backend)?;
            ids.get(id.as_str())
                .map_err(backend)?
                .map(|g| g.value().to_owned())
        };
        if let Some(wire) = already {
            if wire == "alias" {
                return Ok(());
            }
            let found = Kind::from_wire(&wire)
                .ok_or_else(|| decode(format!("unknown kind `{wire}` for {id}")))?;
            if found != kind {
                return Err(StoreError::WrongKind {
                    id: id.clone(),
                    expected: kind,
                    found,
                });
            }
            return Ok(());
        }
        index_new(tx, id, kind)
    }

    pub(crate) fn alias_unpublished_id_in(
        &self,
        tx: &redb::WriteTransaction,
        kind: Kind,
        old_id: &Iri,
        new_id: &Iri,
    ) -> Result<(), StoreError> {
        if old_id == new_id {
            return Ok(());
        }
        {
            let mut ids = tx.open_table(IDS).map_err(backend)?;
            let mut aliases = tx.open_table(ALIASES).map_err(backend)?;
            ids.insert(old_id.as_str(), "alias").map_err(backend)?;
            aliases
                .insert(old_id.as_str(), new_id.as_str())
                .map_err(backend)?;

            let mut existing_aliases = Vec::new();
            for row in aliases.iter().map_err(backend)? {
                let (k, v) = row.map_err(backend)?;
                if v.value() == old_id.as_str() && k.value() != old_id.as_str() {
                    existing_aliases.push(k.value().to_owned());
                }
            }
            for alias_key in existing_aliases {
                aliases
                    .insert(alias_key.as_str(), new_id.as_str())
                    .map_err(backend)?;
            }
            ids.insert(new_id.as_str(), kind.as_wire())
                .map_err(backend)?;
        }

        let old_handle = {
            let mut handle_of = tx.open_table(HANDLE_OF).map_err(backend)?;
            handle_of
                .remove(old_id.as_str())
                .map_err(backend)?
                .map(|g| g.value())
        };
        if let Some(h) = old_handle {
            tx.open_table(HANDLES)
                .map_err(backend)?
                .insert((kind.as_wire(), h), new_id.as_str())
                .map_err(backend)?;
            tx.open_table(HANDLE_OF)
                .map_err(backend)?
                .insert(new_id.as_str(), h)
                .map_err(backend)?;
        } else {
            let has_handle = tx
                .open_table(HANDLE_OF)
                .map_err(backend)?
                .get(new_id.as_str())
                .map_err(backend)?
                .is_some();
            if !has_handle {
                let key = format!("next_handle:{}", kind.as_wire());
                let mut meta = tx.open_table(META).map_err(backend)?;
                let n = meta
                    .get(key.as_str())
                    .map_err(backend)?
                    .map(|v| v.value())
                    .unwrap_or(0)
                    + 1;
                meta.insert(key.as_str(), n).map_err(backend)?;
                tx.open_table(HANDLES)
                    .map_err(backend)?
                    .insert((kind.as_wire(), n), new_id.as_str())
                    .map_err(backend)?;
                tx.open_table(HANDLE_OF)
                    .map_err(backend)?
                    .insert(new_id.as_str(), n)
                    .map_err(backend)?;
            }
        }
        Ok(())
    }

    fn append_registry_event_in(
        &self,
        tx: &redb::WriteTransaction,
        ev: &RegistryEvent,
    ) -> Result<u64, StoreError> {
        let seq = {
            let mut meta = tx.open_table(META).map_err(backend)?;
            let next = meta
                .get(NEXT_AGENT_EVENT)
                .map_err(backend)?
                .map(|g| g.value())
                .unwrap_or(0)
                .checked_add(1)
                .ok_or_else(|| backend(format!("counter `{NEXT_AGENT_EVENT}` overflow")))?;
            meta.insert(NEXT_AGENT_EVENT, next).map_err(backend)?;
            next
        };
        let json = serde_json::to_string(ev).map_err(backend)?;
        tx.open_table(AGENT_EVENTS)
            .map_err(backend)?
            .insert(seq, json.as_str())
            .map_err(backend)?;
        tx.open_table(AGENT_EVENT_IDS)
            .map_err(backend)?
            .insert(ev.event_id.as_str(), seq)
            .map_err(backend)?;
        Ok(seq)
    }

    fn append_state_revision_in(
        &self,
        tx: &redb::WriteTransaction,
        rev: &StateRevision,
    ) -> Result<u64, StoreError> {
        let seq = {
            let mut meta = tx.open_table(META).map_err(backend)?;
            let next = meta
                .get(NEXT_STATE_REV)
                .map_err(backend)?
                .map(|g| g.value())
                .unwrap_or(0)
                + 1;
            meta.insert(NEXT_STATE_REV, next).map_err(backend)?;
            next
        };
        let json = serde_json::to_string(rev).map_err(backend)?;
        tx.open_table(STATE_REVISIONS)
            .map_err(backend)?
            .insert(seq, json.as_str())
            .map_err(backend)?;
        tx.open_table(STATE_REVISION_IDS)
            .map_err(backend)?
            .insert(rev.revision_id.as_str(), seq)
            .map_err(backend)?;
        Ok(seq)
    }

    fn state_revision_in(
        tx: &redb::WriteTransaction,
        id: &RevisionId,
    ) -> Result<Option<(u64, StateRevision)>, StoreError> {
        let by_id = tx.open_table(STATE_REVISION_IDS).map_err(backend)?;
        let Some(seq) = by_id.get(id.as_str()).map_err(backend)?.map(|g| g.value()) else {
            return Ok(None);
        };
        let revs = tx.open_table(STATE_REVISIONS).map_err(backend)?;
        let raw = revs
            .get(seq)
            .map_err(backend)?
            .ok_or_else(|| decode("state_revision_ids points to missing sequence"))?;
        Ok(Some((
            seq,
            serde_json::from_str(raw.value()).map_err(decode)?,
        )))
    }

    // Relocation changes the live ID, never an already logged revision.
    fn state_history(
        revs: &impl ReadableTable<u64, &'static str>,
        aliases: &impl ReadableTable<&'static str, &'static str>,
        entry_id: &StateId,
        through: u64,
    ) -> Result<Vec<StateRevision>, StoreError> {
        let mut history = Vec::new();
        for row in revs.range(..=through).map_err(backend)? {
            let (_, raw) = row.map_err(backend)?;
            let rev: StateRevision = serde_json::from_str(raw.value()).map_err(decode)?;
            if &rev.entry_id == entry_id
                || aliases
                    .get(rev.entry_id.as_str())
                    .map_err(backend)?
                    .is_some_and(|target| target.value() == entry_id.as_str())
            {
                history.push(rev);
            }
        }
        Ok(history)
    }

    fn apply_imported_state_revision_in(
        &self,
        tx: &redb::WriteTransaction,
        rev: StateRevision,
        merge_at: At,
        position: usize,
        checks: &mut StateImportChecks<'_>,
    ) -> Result<(), StoreError> {
        rev.payload
            .validate(&rev.entry_id)
            .map_err(|e| StoreError::InvalidState(e.to_string()))?;

        {
            let by_id = tx.open_table(STATE_REVISION_IDS).map_err(backend)?;
            for parent in &rev.parent_revisions {
                if by_id.get(parent.as_str()).map_err(backend)?.is_none() {
                    return Err(StoreError::InvalidState(format!(
                        "revision `{}` references unknown parent `{}`",
                        rev.revision_id, parent
                    )));
                }
            }
        }

        let mut resolved_entry_id =
            StateId(self.resolve_typed_id(tx, rev.entry_id.iri(), Kind::State)?);
        let key_rev = revision_key(&rev)?;
        let mut existing_entry: Option<StateEntry> = json_at(
            &tx.open_table(STATE_ENTRIES).map_err(backend)?,
            resolved_entry_id.iri(),
        )?;
        let known_id = tx
            .open_table(IDS)
            .map_err(backend)?
            .get(resolved_entry_id.as_str())
            .map_err(backend)?
            .is_some();
        if existing_entry.is_none() && known_id {
            check_retained_key(
                &key_rev,
                &Self::state_history(
                    &tx.open_table(STATE_REVISIONS).map_err(backend)?,
                    &tx.open_table(ALIASES).map_err(backend)?,
                    &resolved_entry_id,
                    u64::MAX,
                )?,
            )?;
        }
        if let Some(existing) = &mut existing_entry
            && check_live_key(&key_rev, existing)?
        {
            let json = serde_json::to_string(existing).map_err(backend)?;
            tx.open_table(STATE_ENTRIES)
                .map_err(backend)?
                .insert(resolved_entry_id.as_str(), json.as_str())
                .map_err(backend)?;
        }

        let scope_wire = rev.scope.as_wire();
        let concern_wire = rev.concern.as_wire();
        let slug = key_rev.slug.clone();

        let key = (scope_wire.as_str(), concern_wire, slug.as_str());
        let indexed = state_index(
            &tx.open_table(STATE_KEYS).map_err(backend)?,
            &rev.scope,
            rev.concern,
            &slug,
            StateAccess::Write,
        )?;
        if let Some((physical, indexed_id)) = indexed {
            let existing_id = StateId(indexed_id);
            let primary = self.resolve_typed_id(tx, existing_id.iri(), Kind::State)?;
            if &primary == resolved_entry_id.iri() {
                existing_entry = Some(checked_state_entry(
                    existing_id.0.clone(),
                    (primary, Kind::State),
                    (&rev.scope, rev.concern, &slug),
                    |_| Ok(existing_entry),
                )?);
            } else {
                let mut local_entry = check_state_revision_relocation_source(
                    &key_rev,
                    &existing_id,
                    &primary,
                    json_at(
                        &tx.open_table(STATE_ENTRIES).map_err(backend)?,
                        existing_id.iri(),
                    )?
                    .map(canonical_entry),
                )?;
                if !known_id
                    && existing_entry.is_none()
                    && checks.has_later_primary_replay(position, &key_rev, &existing_id, |id| {
                        Self::state_revision_in(tx, id)
                    })?
                {
                    self.alias_unpublished_id_in(
                        tx,
                        Kind::State,
                        resolved_entry_id.iri(),
                        existing_id.iri(),
                    )?;
                    resolved_entry_id = existing_id.clone();
                } else {
                    self.alias_unpublished_id_in(
                        tx,
                        Kind::State,
                        existing_id.iri(),
                        resolved_entry_id.iri(),
                    )?;
                    tx.open_table(STATE_ENTRIES)
                        .map_err(backend)?
                        .remove(existing_id.as_str())
                        .map_err(backend)?;
                    local_entry.id = resolved_entry_id.clone();
                    checks.relocated(&local_entry, |id| self.resolve_in_wtx(tx, id))?;
                    let mut conflicts = tx.open_table(STATE_CONFLICTS).map_err(backend)?;
                    let removed = conflicts
                        .remove(existing_id.as_str())
                        .map_err(backend)?
                        .map(|g| g.value().to_owned());
                    if let Some(json) = removed {
                        let mut c: StateConflict = serde_json::from_str(&json).map_err(decode)?;
                        c.entry_id = resolved_entry_id.clone();
                        let updated_json = serde_json::to_string(&c).map_err(backend)?;
                        conflicts
                            .insert(resolved_entry_id.as_str(), updated_json.as_str())
                            .map_err(backend)?;
                    }
                }
                let updated_json = serde_json::to_string(&local_entry).map_err(backend)?;
                tx.open_table(STATE_ENTRIES)
                    .map_err(backend)?
                    .insert(resolved_entry_id.as_str(), updated_json.as_str())
                    .map_err(backend)?;
                existing_entry = Some(local_entry);
            }
            if physical.parts() != key || existing_id != resolved_entry_id {
                put_state_key(tx, key, Some(&physical), &resolved_entry_id)?;
            }
        }

        check_memory_target(&resolved_entry_id, &rev.payload, Some(checks), |id| {
            let primary = self.resolve_in_wtx(tx, id)?;
            json_at(&tx.open_table(STATE_ENTRIES).map_err(backend)?, &primary)
        })?;
        self.index_imported_in(tx, Kind::State, resolved_entry_id.iri())?;
        // Resolve aliases for the live state and keep the wire revision intact.
        self.append_state_revision_in(tx, &rev)?;

        let Some(existing) = existing_entry else {
            let entry = StateEntry {
                id: resolved_entry_id.clone(),
                scope: rev.scope,
                concern: rev.concern,
                slug: slug.clone(),
                sensitive: rev.sensitive,
                ever_sensitive: rev.ever_sensitive || rev.sensitive,
                payload: rev.payload,
                head_revision: rev.revision_id,
                updated_at: rev.at,
                by: rev.by,
            };
            let entry_json = serde_json::to_string(&entry).map_err(backend)?;
            tx.open_table(STATE_ENTRIES)
                .map_err(backend)?
                .insert(resolved_entry_id.as_str(), entry_json.as_str())
                .map_err(backend)?;
            put_state_key(tx, key, None, &resolved_entry_id)?;
            return Ok(());
        };

        let dag: BTreeMap<_, _> = Self::state_history(
            &tx.open_table(STATE_REVISIONS).map_err(backend)?,
            &tx.open_table(ALIASES).map_err(backend)?,
            &resolved_entry_id,
            u64::MAX,
        )?
        .into_iter()
        .map(|r| (r.revision_id.clone(), r))
        .collect();
        let r_local = existing.head_revision.clone();
        let r_remote = rev.revision_id.clone();

        if is_ancestor_in_dag(&r_local, &r_remote, &dag) {
            let updated = StateEntry {
                id: resolved_entry_id.clone(),
                scope: existing.scope,
                concern: existing.concern,
                slug: existing.slug,
                sensitive: rev.sensitive,
                ever_sensitive: existing.ever_sensitive || rev.ever_sensitive || rev.sensitive,
                payload: rev.payload,
                head_revision: r_remote.clone(),
                updated_at: rev.at,
                by: rev.by,
            };
            let updated_json = serde_json::to_string(&updated).map_err(backend)?;
            tx.open_table(STATE_ENTRIES)
                .map_err(backend)?
                .insert(resolved_entry_id.as_str(), updated_json.as_str())
                .map_err(backend)?;

            let mut conflicts = tx.open_table(STATE_CONFLICTS).map_err(backend)?;
            let raw_conflict = conflicts
                .get(resolved_entry_id.as_str())
                .map_err(backend)?
                .map(|g| g.value().to_owned());
            if let Some(c_json) = raw_conflict {
                let c: StateConflict = serde_json::from_str(&c_json).map_err(decode)?;
                if is_ancestor_in_dag(&c.local_head, &r_remote, &dag)
                    && is_ancestor_in_dag(&c.remote_head, &r_remote, &dag)
                {
                    conflicts
                        .remove(resolved_entry_id.as_str())
                        .map_err(backend)?;
                }
            }
            return Ok(());
        }

        if is_ancestor_in_dag(&r_remote, &r_local, &dag) {
            return Ok(());
        }

        let local_rev = dag.get(&r_local).cloned().ok_or_else(|| {
            StoreError::InvalidState(format!("missing local head revision `{r_local}`"))
        })?;
        let base_rev = lowest_common_ancestor_in_dag(&r_local, &r_remote, &dag)
            .and_then(|id| dag.get(&id).cloned());

        let auto_merged: Option<StatePayload> = match (&local_rev.payload, &rev.payload) {
            (StatePayload::Runtime(l_rt), StatePayload::Runtime(r_rt))
                if l_rt.merge_mode == r_rt.merge_mode =>
            {
                match l_rt.merge_mode {
                    MergeMode::Conflict => None,
                    MergeMode::Append => {
                        let base_arr = match base_rev.as_ref().map(|b| &b.payload) {
                            Some(StatePayload::Runtime(b_rt)) => b_rt.value.as_array().cloned(),
                            _ => Some(Vec::new()),
                        };
                        match (base_arr, l_rt.value.as_array(), r_rt.value.as_array()) {
                            (Some(b), Some(l), Some(r)) => {
                                Some(StatePayload::Runtime(RuntimeEntry {
                                    value: serde_json::Value::Array(compute_append_merge(b, l, r)),
                                    merge_mode: MergeMode::Append,
                                }))
                            }
                            _ => None,
                        }
                    }
                    MergeMode::LastWriter => {
                        let win_payload =
                            compute_last_writer_merge(&local_rev, &rev).payload.clone();
                        Some(win_payload)
                    }
                }
            }
            _ => None,
        };

        if let Some(merged_payload) = auto_merged {
            let merge_rev_id = RevisionId(mint()?);
            let sensitive = local_rev.sensitive || rev.sensitive;
            let ever_sensitive = existing.ever_sensitive
                || local_rev.ever_sensitive
                || rev.ever_sensitive
                || sensitive;
            let merge_rev = StateRevision {
                revision_id: merge_rev_id.clone(),
                entry_id: resolved_entry_id.clone(),
                parent_revisions: sorted_parents(r_local, r_remote),
                scope: existing.scope.clone(),
                concern: existing.concern,
                slug: existing.slug.clone(),
                sensitive,
                ever_sensitive,
                payload: merged_payload.clone(),
                at: merge_at.clone(),
                by: "fl".to_string(),
            };
            self.append_state_revision_in(tx, &merge_rev)?;
            let updated = StateEntry {
                id: resolved_entry_id.clone(),
                scope: existing.scope,
                concern: existing.concern,
                slug: existing.slug,
                sensitive,
                ever_sensitive,
                payload: merged_payload,
                head_revision: merge_rev_id,
                updated_at: merge_at,
                by: "fl".to_string(),
            };
            let updated_json = serde_json::to_string(&updated).map_err(backend)?;
            tx.open_table(STATE_ENTRIES)
                .map_err(backend)?
                .insert(resolved_entry_id.as_str(), updated_json.as_str())
                .map_err(backend)?;
            return Ok(());
        }

        let conflict = StateConflict {
            entry_id: resolved_entry_id.clone(),
            local_head: r_local,
            remote_head: r_remote,
            detected_at: merge_at,
        };
        let conflict_json = serde_json::to_string(&conflict).map_err(backend)?;
        tx.open_table(STATE_CONFLICTS)
            .map_err(backend)?
            .insert(resolved_entry_id.as_str(), conflict_json.as_str())
            .map_err(backend)?;
        Ok(())
    }
}

impl AgentRegistry for RedbStore {
    fn upsert_area(&self, area: AreaRecord) -> Result<AreaRecord, StoreError> {
        let normalized = area
            .normalized()
            .map_err(|e| StoreError::InvalidState(e.to_string()))?;
        let tx = self.db.begin_write().map_err(backend)?;
        let ev = RegistryEvent {
            event_id: mint()?,
            at: normalized.updated_at.clone(),
            by: normalized.by.clone(),
            kind: RegistryEventKind::AreaUpsert(normalized.clone()),
        };
        raise_format(&tx, registry_event_format(&ev))?;
        let json = serde_json::to_string(&normalized).map_err(backend)?;
        tx.open_table(AREAS)
            .map_err(backend)?
            .insert(normalized.area_key.as_str(), json.as_str())
            .map_err(backend)?;
        self.append_registry_event_in(&tx, &ev)?;
        tx.commit().map_err(backend)?;
        Ok(normalized)
    }

    fn get_area(&self, area_key: &str) -> Result<Option<AreaRecord>, StoreError> {
        let key = validate_slug(area_key).map_err(|e| StoreError::InvalidState(e.to_string()))?;
        let tx = self.db.begin_read().map_err(backend)?;
        let areas = match tx.open_table(AREAS) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(e) => return Err(backend(e)),
        };
        let Some(raw) = areas.get(key.as_str()).map_err(backend)? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_str(raw.value()).map_err(decode)?))
    }

    fn list_areas(&self) -> Result<Vec<AreaRecord>, StoreError> {
        let tx = self.db.begin_read().map_err(backend)?;
        let areas = match tx.open_table(AREAS) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
            Err(e) => return Err(backend(e)),
        };
        let mut out: Vec<AreaRecord> = Vec::new();
        for row in areas.iter().map_err(backend)? {
            let (_k, v) = row.map_err(backend)?;
            out.push(serde_json::from_str(v.value()).map_err(decode)?);
        }
        out.sort_by(|a, b| a.area_key.cmp(&b.area_key));
        Ok(out)
    }

    fn delete_area(&self, area_key: &str, at: At, by: &str) -> Result<bool, StoreError> {
        let key = validate_slug(area_key).map_err(|e| StoreError::InvalidState(e.to_string()))?;
        let tx = self.db.begin_write().map_err(backend)?;
        let removed = tx
            .open_table(AREAS)
            .map_err(backend)?
            .remove(key.as_str())
            .map_err(backend)?
            .is_some();
        if !removed {
            return Ok(false);
        }
        raise_format(&tx, FORMAT_WITH_AREA_DELETE)?;
        let ev = RegistryEvent {
            event_id: mint()?,
            at,
            by: by.to_owned(),
            kind: RegistryEventKind::AreaDelete { area_key: key },
        };
        self.append_registry_event_in(&tx, &ev)?;
        tx.commit().map_err(backend)?;
        Ok(true)
    }

    fn register_agent(&self, args: RegisterAgentArgs) -> Result<AgentRecord, StoreError> {
        self.register_agent_with_policy(args, AgentRegistrationPolicy::Trusted)
    }

    fn register_agent_with_policy(
        &self,
        args: RegisterAgentArgs,
        policy: AgentRegistrationPolicy,
    ) -> Result<AgentRecord, StoreError> {
        let (name_key, display_name, email) =
            validate_agent_identity(&args.display_name, args.email.as_deref())
                .map_err(StoreError::InvalidState)?;
        let project =
            validate_slug(&args.project).map_err(|e| StoreError::InvalidState(e.to_string()))?;
        let mut extra_areas = Vec::with_capacity(args.extra_areas.len());
        for a in &args.extra_areas {
            extra_areas
                .push(validate_slug(a).map_err(|e| StoreError::InvalidState(e.to_string()))?);
        }
        extra_areas.sort();
        extra_areas.dedup();

        let tx = self.db.begin_write().map_err(backend)?;
        raise_format(&tx, FORMAT_WITH_STATE)?;

        let existing_by_name = match Self::registry_agent_id_by_name_in(&tx, &name_key)? {
            Some(id) => Self::registry_agent_in(&tx, &id)?,
            None => None,
        };
        policy.check(&args, existing_by_name.as_ref())?;

        let mut pending_area_events = Vec::new();
        {
            let mut areas = tx.open_table(AREAS).map_err(backend)?;
            for area_key in std::iter::once(&project).chain(extra_areas.iter()) {
                let exists = areas.get(area_key.as_str()).map_err(backend)?.is_some();
                if !exists {
                    if args.create_area {
                        let area = AreaRecord {
                            area_key: area_key.clone(),
                            name: area_key.clone(),
                            path: None,
                            parent: None,
                            purpose: format!("Registered area {area_key}"),
                            updated_at: args.at.clone(),
                            by: args.by.clone(),
                        };
                        let json = serde_json::to_string(&area).map_err(backend)?;
                        areas
                            .insert(area_key.as_str(), json.as_str())
                            .map_err(backend)?;
                        pending_area_events.push(RegistryEvent {
                            event_id: mint()?,
                            at: args.at.clone(),
                            by: args.by.clone(),
                            kind: RegistryEventKind::AreaUpsert(area),
                        });
                    } else {
                        return Err(StoreError::NoSuchArea(area_key.clone()));
                    }
                }
            }
        }
        for ev in pending_area_events {
            self.append_registry_event_in(&tx, &ev)?;
        }

        if let Some(ref existing) = existing_by_name
            && !args.replace
        {
            return Err(StoreError::AgentCollision {
                name_key,
                existing_id: existing.id.clone(),
                status: existing.status,
            });
        }

        if args.role == AgentRole::Lead {
            let conflicting_lead: Option<AgentRecord> = {
                let agents = tx.open_table(AGENTS).map_err(backend)?;
                let mut found = None;
                for row in agents.iter().map_err(backend)? {
                    let (_k, v) = row.map_err(backend)?;
                    let a: AgentRecord = serde_json::from_str(v.value()).map_err(decode)?;
                    if a.status == AgentStatus::Active
                        && a.project == project
                        && a.role == AgentRole::Lead
                        && a.name_key != name_key
                    {
                        found = Some(a);
                        break;
                    }
                }
                found
            };
            if let Some(lead) = conflicting_lead {
                if !args.replace {
                    return Err(StoreError::LeadTaken {
                        project,
                        lead_name: lead.display_name,
                        lead_id: lead.id,
                    });
                }
                let mut retired = lead.clone();
                retired.status = AgentStatus::Retired;
                retired.updated_at = args.at.clone();
                retired.by = args.by.clone();
                let json = serde_json::to_string(&retired).map_err(backend)?;
                tx.open_table(AGENTS)
                    .map_err(backend)?
                    .insert(retired.id.as_str(), json.as_str())
                    .map_err(backend)?;
                let retire_ev = RegistryEvent {
                    event_id: mint()?,
                    at: args.at.clone(),
                    by: args.by.clone(),
                    kind: RegistryEventKind::AgentRetire { id: retired.id },
                };
                self.append_registry_event_in(&tx, &retire_ev)?;
            }
        }

        let agent_id = match existing_by_name {
            Some(existing) => existing.id,
            None => {
                let iri = mint()?;
                index_new(&tx, &iri, Kind::Agent)?;
                AgentId(iri)
            }
        };

        let record = AgentRecord {
            id: agent_id.clone(),
            name_key: name_key.clone(),
            display_name,
            email,
            project,
            role: args.role,
            extra_areas,
            status: AgentStatus::Active,
            updated_at: args.at.clone(),
            by: args.by.clone(),
        };
        let json = serde_json::to_string(&record).map_err(backend)?;
        tx.open_table(AGENT_BY_NAME)
            .map_err(backend)?
            .insert(name_key.as_str(), agent_id.as_str())
            .map_err(backend)?;
        tx.open_table(AGENTS)
            .map_err(backend)?
            .insert(agent_id.as_str(), json.as_str())
            .map_err(backend)?;
        let ev = RegistryEvent {
            event_id: mint()?,
            at: args.at,
            by: args.by,
            kind: RegistryEventKind::AgentUpsert(record.clone()),
        };
        self.append_registry_event_in(&tx, &ev)?;
        tx.commit().map_err(backend)?;
        Ok(record)
    }

    fn retire_agent(&self, id: &AgentId, at: At, by: &str) -> Result<AgentRecord, StoreError> {
        self.retire_agent_with_policy(id, at, by, AgentRegistrationPolicy::Trusted)
    }

    fn retire_agent_with_policy(
        &self,
        id: &AgentId,
        at: At,
        by: &str,
        policy: AgentRegistrationPolicy,
    ) -> Result<AgentRecord, StoreError> {
        let tx = self.db.begin_write().map_err(backend)?;
        raise_format(&tx, FORMAT_WITH_STATE)?;
        let (resolved_iri, kind) = self.locate_for_write(&tx, id.iri())?;
        if kind != Kind::Agent {
            return Err(StoreError::WrongKind {
                id: id.iri().clone(),
                expected: Kind::Agent,
                found: kind,
            });
        }
        let resolved = AgentId(resolved_iri);
        let mut rec: AgentRecord = {
            let agents = tx.open_table(AGENTS).map_err(backend)?;
            let Some(raw) = agents.get(resolved.as_str()).map_err(backend)? else {
                return Err(StoreError::NoSuchAgent(resolved.to_string()));
            };
            serde_json::from_str(raw.value()).map_err(decode)?
        };
        policy.check_retirement(&rec)?;
        rec.status = AgentStatus::Retired;
        rec.updated_at = at.clone();
        rec.by = by.trim().to_string();
        let json = serde_json::to_string(&rec).map_err(backend)?;
        tx.open_table(AGENTS)
            .map_err(backend)?
            .insert(resolved.as_str(), json.as_str())
            .map_err(backend)?;
        let ev = RegistryEvent {
            event_id: mint()?,
            at,
            by: rec.by.clone(),
            kind: RegistryEventKind::AgentRetire { id: resolved },
        };
        self.append_registry_event_in(&tx, &ev)?;
        tx.commit().map_err(backend)?;
        Ok(rec)
    }

    fn get_agent(&self, id: &AgentId) -> Result<Option<AgentRecord>, StoreError> {
        let (target, kind) = self.locate(id.iri())?;
        if kind != Kind::Agent {
            return Ok(None);
        }
        let tx = self.db.begin_read().map_err(backend)?;
        additive(&tx, AGENTS, &target)
    }

    fn agent_by_name(&self, name: &str) -> Result<Option<AgentRecord>, StoreError> {
        let key = validate_slug(name).map_err(|e| StoreError::InvalidState(e.to_string()))?;
        let tx = self.db.begin_read().map_err(backend)?;
        let by_name = match tx.open_table(AGENT_BY_NAME) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(e) => return Err(backend(e)),
        };
        let Some(id_guard) = by_name.get(key.as_str()).map_err(backend)? else {
            return Ok(None);
        };
        let id_iri = Iri::parse(id_guard.value()).map_err(decode)?;
        drop(id_guard);
        drop(by_name);
        drop(tx);
        let (target, kind) = self.locate(&id_iri)?;
        if kind != Kind::Agent {
            return Ok(None);
        }
        let tx = self.db.begin_read().map_err(backend)?;
        additive(&tx, AGENTS, &target)
    }

    fn list_agents(
        &self,
        project: Option<&str>,
        include_retired: bool,
    ) -> Result<Vec<AgentRecord>, StoreError> {
        let project_filter = match project {
            Some(p) => Some(validate_slug(p).map_err(|e| StoreError::InvalidState(e.to_string()))?),
            None => None,
        };
        let tx = self.db.begin_read().map_err(backend)?;
        let agents = match tx.open_table(AGENTS) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
            Err(e) => return Err(backend(e)),
        };
        let mut out = Vec::new();
        for row in agents.iter().map_err(backend)? {
            let (_k, v) = row.map_err(backend)?;
            let a: AgentRecord = serde_json::from_str(v.value()).map_err(decode)?;
            if !include_retired && a.status != AgentStatus::Active {
                continue;
            }
            if let Some(ref p) = project_filter
                && &a.project != p
                && !a.extra_areas.contains(p)
            {
                continue;
            }
            out.push(a);
        }
        out.sort_by(|a, b| a.name_key.cmp(&b.name_key));
        Ok(out)
    }

    fn registry_events_after(&self, seq: u64) -> Result<Vec<(u64, RegistryEvent)>, StoreError> {
        let tx = self.db.begin_read().map_err(backend)?;
        let events = match tx.open_table(AGENT_EVENTS) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
            Err(e) => return Err(backend(e)),
        };
        let mut out = Vec::new();
        for row in events
            .range((std::ops::Bound::Excluded(seq), std::ops::Bound::Unbounded))
            .map_err(backend)?
        {
            let (k, v) = row.map_err(backend)?;
            let ev: RegistryEvent = serde_json::from_str(v.value()).map_err(decode)?;
            out.push((k.value(), ev));
        }
        Ok(out)
    }

    fn import_registry_events(&self, events: &[RegistryEvent]) -> Result<(), StoreError> {
        self.import_registry_events_in_transaction(events, RegistryImportMode::Trusted)
            .map(|_| ())
    }

    fn import_ordinary_registry_events(
        &self,
        events: &[RegistryEvent],
    ) -> Result<RegistryImportReport, StoreError> {
        self.import_registry_events_in_transaction(events, RegistryImportMode::Ordinary)
    }
}

impl RedbStore {
    pub(crate) fn authority_state_in(
        &self,
        tx: &redb::WriteTransaction,
        slug: &str,
    ) -> Result<Option<StateEntry>, StoreError> {
        self.state_for_write(tx, &StateScope::Workspace, StateConcern::Runtime, slug)
            .map(|found| found.map(|(_, entry)| entry))
    }

    fn registry_agent_in(
        tx: &redb::WriteTransaction,
        id: &Iri,
    ) -> Result<Option<AgentRecord>, StoreError> {
        json_at(&tx.open_table(AGENTS).map_err(backend)?, id)
    }

    fn registry_agent_id_by_name_in(
        tx: &redb::WriteTransaction,
        name: &str,
    ) -> Result<Option<Iri>, StoreError> {
        let by_name = tx.open_table(AGENT_BY_NAME).map_err(backend)?;
        let raw = by_name.get(name).map_err(backend)?;
        raw.map(|raw| Iri::parse(raw.value()).map_err(decode))
            .transpose()
    }

    fn defer_registry_area_in(
        &self,
        tx: &redb::WriteTransaction,
        deferrals: &mut RegistryImportDeferrals<'_>,
        event_id: &Iri,
        key: &str,
        next: Option<&AreaRecord>,
    ) -> Result<bool, StoreError> {
        let areas = tx.open_table(AREAS).map_err(backend)?;
        let current = areas
            .get(key)
            .map_err(backend)?
            .map(|raw| serde_json::from_str(raw.value()).map_err(decode))
            .transpose()?;
        deferrals.defer_area(event_id, key, current.as_ref(), next, || {
            let setting =
                director_setting_from_entry(self.authority_state_in(tx, DIRECTOR_SETTING_SLUG)?)?;
            if setting.workspace_node.as_deref() == Some(key) {
                return Ok(true);
            }
            for row in areas.iter().map_err(backend)? {
                let (_, raw) = row.map_err(backend)?;
                let area: AreaRecord = serde_json::from_str(raw.value()).map_err(decode)?;
                if area.parent.as_deref() == Some(key) {
                    return Ok(true);
                }
            }
            Ok(false)
        })
    }

    fn import_registry_events_in_transaction(
        &self,
        events: &[RegistryEvent],
        mode: RegistryImportMode,
    ) -> Result<RegistryImportReport, StoreError> {
        let ordinary = matches!(mode, RegistryImportMode::Ordinary);
        let tx = self.db.begin_write().map_err(backend)?;
        let mut deferrals = RegistryImportDeferrals::default();
        let mut accepted = false;
        let mut required = 0;
        for ev in events {
            let existing_seq = {
                let by_id = tx.open_table(AGENT_EVENT_IDS).map_err(backend)?;
                by_id
                    .get(ev.event_id.as_str())
                    .map_err(backend)?
                    .map(|g| g.value())
            };
            if let Some(seq) = existing_seq {
                let tbl = tx.open_table(AGENT_EVENTS).map_err(backend)?;
                let raw = tbl
                    .get(seq)
                    .map_err(backend)?
                    .ok_or_else(|| decode("agent_event_ids points to missing sequence"))?;
                let existing: RegistryEvent = serde_json::from_str(raw.value()).map_err(decode)?;
                if &existing != ev {
                    return Err(StoreError::Tampered {
                        id: ev.event_id.clone(),
                        detail: "registry event payload differs from stored copy".into(),
                    });
                }
                // Exact replay may repair a legacy marker without reapplying the event.
                required = required.max(registry_event_format(ev));
                continue;
            }

            if ordinary && deferrals.is_pending_replay(ev)? {
                continue;
            }
            match &ev.kind {
                RegistryEventKind::AreaUpsert(area) => {
                    let norm = area
                        .normalized()
                        .map_err(|e| StoreError::InvalidState(e.to_string()))?;
                    if ordinary
                        && self.defer_registry_area_in(
                            &tx,
                            &mut deferrals,
                            &ev.event_id,
                            &norm.area_key,
                            Some(&norm),
                        )?
                    {
                        continue;
                    }
                    let json = serde_json::to_string(&norm).map_err(backend)?;
                    tx.open_table(AREAS)
                        .map_err(backend)?
                        .insert(norm.area_key.as_str(), json.as_str())
                        .map_err(backend)?;
                }
                RegistryEventKind::AgentUpsert(rec) => {
                    if ordinary
                        && deferrals.defer_agent_upsert(
                            &ev.event_id,
                            rec,
                            |name| Self::registry_agent_id_by_name_in(&tx, name),
                            |id| self.resolve_in_wtx(&tx, id),
                            |id| {
                                Ok(Self::registry_agent_in(&tx, id)?
                                    .is_some_and(|rec| rec.role.requires_registry_authority()))
                            },
                        )?
                    {
                        continue;
                    }
                    if ordinary {
                        self.resolve_typed_id(&tx, rec.id.iri(), Kind::Agent)?;
                    }
                    if let Some(existing_id) =
                        Self::registry_agent_id_by_name_in(&tx, &rec.name_key)?.map(AgentId)
                        && existing_id != rec.id
                    {
                        if ordinary {
                            self.resolve_typed_id(&tx, existing_id.iri(), Kind::Agent)?;
                        }
                        self.alias_unpublished_id_in(
                            &tx,
                            Kind::Agent,
                            existing_id.iri(),
                            rec.id.iri(),
                        )?;
                        tx.open_table(AGENTS)
                            .map_err(backend)?
                            .remove(existing_id.as_str())
                            .map_err(backend)?;
                    }
                    if rec.role == AgentRole::Lead && rec.status == AgentStatus::Active {
                        let mut agents = tx.open_table(AGENTS).map_err(backend)?;
                        let mut to_retire = Vec::new();
                        for row in agents.iter().map_err(backend)? {
                            let (_k, v) = row.map_err(backend)?;
                            let mut other: AgentRecord =
                                serde_json::from_str(v.value()).map_err(decode)?;
                            if other.project == rec.project
                                && other.role == AgentRole::Lead
                                && other.status == AgentStatus::Active
                                && other.id != rec.id
                            {
                                other.status = AgentStatus::Retired;
                                to_retire.push((
                                    other.id.as_str().to_owned(),
                                    serde_json::to_string(&other).map_err(backend)?,
                                ));
                            }
                        }
                        for (id_str, json) in to_retire {
                            agents
                                .insert(id_str.as_str(), json.as_str())
                                .map_err(backend)?;
                        }
                    }
                    self.index_imported_in(&tx, Kind::Agent, rec.id.iri())?;
                    let json = serde_json::to_string(rec).map_err(backend)?;
                    tx.open_table(AGENT_BY_NAME)
                        .map_err(backend)?
                        .insert(rec.name_key.as_str(), rec.id.as_str())
                        .map_err(backend)?;
                    tx.open_table(AGENTS)
                        .map_err(backend)?
                        .insert(rec.id.as_str(), json.as_str())
                        .map_err(backend)?;
                }
                RegistryEventKind::AreaDelete { area_key } => {
                    // Apply the canonical key, but keep the original event for exact replay.
                    let area_key = validate_slug(area_key.trim())
                        .map_err(|e| StoreError::InvalidState(e.to_string()))?;
                    let area_key = area_key.as_str();
                    if ordinary
                        && self.defer_registry_area_in(
                            &tx,
                            &mut deferrals,
                            &ev.event_id,
                            area_key,
                            None,
                        )?
                    {
                        continue;
                    }
                    tx.open_table(AREAS)
                        .map_err(backend)?
                        .remove(area_key)
                        .map_err(backend)?;
                }
                RegistryEventKind::AgentRetire { id } => {
                    let resolved = AgentId(self.resolve_in_wtx(&tx, id.iri())?);
                    let current = Self::registry_agent_in(&tx, resolved.iri())?;
                    if ordinary
                        && deferrals.defer_agent_retirement(
                            &ev.event_id,
                            id,
                            &resolved,
                            current.as_ref(),
                        )
                    {
                        continue;
                    }
                    if let Some(mut rec) = current {
                        rec.status = AgentStatus::Retired;
                        rec.updated_at = ev.at.clone();
                        rec.by = ev.by.clone();
                        let updated_json = serde_json::to_string(&rec).map_err(backend)?;
                        tx.open_table(AGENTS)
                            .map_err(backend)?
                            .insert(resolved.as_str(), updated_json.as_str())
                            .map_err(backend)?;
                    }
                }
            }
            self.append_registry_event_in(&tx, ev)?;
            required = required.max(registry_event_format(ev));
            accepted = true;
        }
        let repaired = required != 0 && raise_format(&tx, required)?;
        if accepted || repaired {
            tx.commit().map_err(backend)?;
        }
        Ok(deferrals.into_report())
    }
}

impl RedbStore {
    fn state_for_write(
        &self,
        tx: &redb::WriteTransaction,
        scope: &StateScope,
        concern: StateConcern,
        slug: &str,
    ) -> Result<Option<(StateKey, StateEntry)>, StoreError> {
        let keys = tx.open_table(STATE_KEYS).map_err(backend)?;
        let Some((physical, id)) = state_index(&keys, scope, concern, slug, StateAccess::Write)?
        else {
            return Ok(None);
        };
        let target = self.locate_for_write(tx, &id)?;
        let entry = checked_state_entry(id, target, (scope, concern, slug), |primary| {
            json_at(&tx.open_table(STATE_ENTRIES).map_err(backend)?, primary)
        })?;
        Ok(Some((physical, entry)))
    }

    /// Delete a state key, when `expected` is set only while its head revision agrees.
    /// The check and the delete run in one write transaction.
    fn delete_state_when(
        &self,
        scope: &StateScope,
        concern: StateConcern,
        slug: &str,
        expected: Option<&RevisionId>,
    ) -> Result<bool, StoreError> {
        let slug = validate_slug(slug).map_err(|e| StoreError::InvalidState(e.to_string()))?;
        let scope = canonical_scope(scope)?;
        let tx = self.db.begin_write().map_err(backend)?;
        let Some((physical, entry)) = self.state_for_write(&tx, &scope, concern, &slug)? else {
            return Ok(false);
        };
        if expected.is_some_and(|head| head != &entry.head_revision) {
            return Ok(false);
        }
        raise_format(&tx, FORMAT_WITH_STATE)?;
        tx.open_table(STATE_KEYS)
            .map_err(backend)?
            .remove(physical.parts())
            .map_err(backend)?;
        tx.open_table(STATE_ENTRIES)
            .map_err(backend)?
            .remove(entry.id.as_str())
            .map_err(backend)?;
        tx.open_table(STATE_CONFLICTS)
            .map_err(backend)?
            .remove(entry.id.as_str())
            .map_err(backend)?;
        tx.commit().map_err(backend)?;
        Ok(true)
    }

    fn upsert_state_when(
        &self,
        mut args: UpsertStateArgs,
        expected: Option<Option<&RevisionId>>,
    ) -> Result<Option<StateEntry>, StoreError> {
        let slug =
            validate_slug(&args.slug).map_err(|e| StoreError::InvalidState(e.to_string()))?;
        let concern = args.payload.concern();
        args.scope = canonical_scope(&args.scope)?;
        let scope_wire = args.scope.as_wire();
        let concern_wire = concern.as_wire();

        let tx = self.db.begin_write().map_err(backend)?;
        let (physical, existing) = self
            .state_for_write(&tx, &args.scope, concern, &slug)?
            .unzip();

        if let Some(expected) = expected
            && existing.as_ref().map(|entry| &entry.head_revision) != expected
        {
            return Ok(None);
        }
        raise_format(&tx, FORMAT_WITH_STATE)?;
        if let Some(ref ex) = existing {
            let conflicts = tx.open_table(STATE_CONFLICTS).map_err(backend)?;
            if let Some(raw_c) = conflicts.get(ex.id.as_str()).map_err(backend)? {
                let c: StateConflict = serde_json::from_str(raw_c.value()).map_err(decode)?;
                return Err(StoreError::StateConflict {
                    entry_id: ex.id.clone(),
                    local_head: c.local_head,
                    remote_head: c.remote_head,
                });
            }
        }

        let entry_id = match existing {
            Some(ref ex) => ex.id.clone(),
            None => {
                let iri = mint()?;
                index_new(&tx, &iri, Kind::State)?;
                StateId(iri)
            }
        };

        args.payload
            .validate(&entry_id)
            .map_err(|e| StoreError::InvalidState(e.to_string()))?;

        check_memory_target(&entry_id, &args.payload, None, |id| {
            let primary = self.resolve_in_wtx(&tx, id)?;
            json_at(&tx.open_table(STATE_ENTRIES).map_err(backend)?, &primary)
        })?;

        let (sensitive, ever_sensitive, parent_revisions) = match existing {
            Some(ref ex) => {
                let s = match args.sensitivity {
                    SensitivityPatch::Inherit => ex.sensitive,
                    SensitivityPatch::SetSensitive => true,
                    SensitivityPatch::ClearSensitive => false,
                };
                let ever = ex.ever_sensitive || s;
                (s, ever, vec![ex.head_revision.clone()])
            }
            None => {
                let s = matches!(args.sensitivity, SensitivityPatch::SetSensitive);
                (s, s, Vec::new())
            }
        };

        let rev_id = RevisionId(mint()?);
        let rev = StateRevision {
            revision_id: rev_id.clone(),
            entry_id: entry_id.clone(),
            parent_revisions,
            scope: args.scope.clone(),
            concern,
            slug: slug.clone(),
            sensitive,
            ever_sensitive,
            payload: args.payload.clone(),
            at: args.at.clone(),
            by: args.by.trim().to_string(),
        };
        let entry = StateEntry {
            id: entry_id.clone(),
            scope: args.scope,
            concern,
            slug: slug.clone(),
            sensitive,
            ever_sensitive,
            payload: args.payload,
            head_revision: rev_id,
            updated_at: args.at,
            by: args.by.trim().to_string(),
        };

        self.append_state_revision_in(&tx, &rev)?;
        let entry_json = serde_json::to_string(&entry).map_err(backend)?;
        tx.open_table(STATE_ENTRIES)
            .map_err(backend)?
            .insert(entry_id.as_str(), entry_json.as_str())
            .map_err(backend)?;
        put_state_key(
            &tx,
            (&scope_wire, concern_wire, &slug),
            physical.as_ref(),
            &entry_id,
        )?;
        tx.commit().map_err(backend)?;
        Ok(Some(entry))
    }
}

/// Commit against the head that supplied the memory body. A concurrent edit
/// or deletion must not be overwritten with the stale snapshot.
pub(crate) fn retire_memory_if_current(
    store: &impl StateStore,
    scope: &StateScope,
    slug: &str,
    lifecycle: MemoryLifecycle,
    superseded_by: Option<StateId>,
    at: At,
    by: &str,
) -> Result<StateEntry, StoreError> {
    let slug = validate_slug(slug).map_err(|e| StoreError::InvalidState(e.to_string()))?;
    if matches!(lifecycle, MemoryLifecycle::Active) {
        return Err(StoreError::InvalidState(
            "retire_memory requires `retired` or `superseded` lifecycle".into(),
        ));
    }
    let current = store
        .get_state_by_key(scope, StateConcern::Memory, &slug)?
        .ok_or_else(|| StoreError::NoSuchState(format!("{}:memory:{slug}", scope.as_wire())))?;
    let StatePayload::Memory(mut memory) = current.payload else {
        return Err(StoreError::InvalidState(format!(
            "state entry `{}` is not a Memory entry",
            current.id
        )));
    };
    memory.lifecycle = lifecycle;
    memory.superseded_by = superseded_by;
    let args = UpsertStateArgs {
        scope: scope.clone(),
        slug,
        sensitivity: SensitivityPatch::Inherit,
        payload: StatePayload::Memory(memory),
        at,
        by: by.to_string(),
    };
    store
        .upsert_state_if_current(args, Some(&current.head_revision))?
        .ok_or_else(|| {
            StoreError::InvalidState(format!(
                "memory `{}` changed or was deleted during retirement",
                current.id
            ))
        })
}

impl StateStore for RedbStore {
    fn upsert_state(&self, args: UpsertStateArgs) -> Result<StateEntry, StoreError> {
        self.upsert_state_when(args, None)
            .map(|entry| entry.expect("unconditional state upsert always writes"))
    }

    fn upsert_state_if_current(
        &self,
        args: UpsertStateArgs,
        expected: Option<&RevisionId>,
    ) -> Result<Option<StateEntry>, StoreError> {
        self.upsert_state_when(args, Some(expected))
    }

    fn retire_memory(
        &self,
        scope: &StateScope,
        slug: &str,
        lifecycle: MemoryLifecycle,
        superseded_by: Option<StateId>,
        at: At,
        by: &str,
    ) -> Result<StateEntry, StoreError> {
        retire_memory_if_current(self, scope, slug, lifecycle, superseded_by, at, by)
    }

    fn get_state(&self, id: &StateId) -> Result<Option<StateEntry>, StoreError> {
        let (target, kind) = self.locate(id.iri())?;
        if kind != Kind::State {
            return Ok(None);
        }
        let tx = self.db.begin_read().map_err(backend)?;
        additive(&tx, STATE_ENTRIES, &target)
    }

    fn get_state_by_key(
        &self,
        scope: &StateScope,
        concern: StateConcern,
        slug: &str,
    ) -> Result<Option<StateEntry>, StoreError> {
        let requested = StateAccess::Read(scope, slug);
        let slug = validate_slug(slug).map_err(|e| StoreError::InvalidState(e.to_string()))?;
        let canonical = canonical_scope(scope)?;
        let tx = self.db.begin_read().map_err(backend)?;
        let by_key = match tx.open_table(STATE_KEYS) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(e) => return Err(backend(e)),
        };
        let Some((_, id_iri)) = state_index(&by_key, &canonical, concern, &slug, requested)? else {
            return Ok(None);
        };
        let ids = tx.open_table(IDS).map_err(backend)?;
        let target = locate_in(&self.label, &id_iri, &ids, || {
            tx.open_table(ALIASES).map_err(backend)
        })?;
        checked_state_entry(id_iri, target, (&canonical, concern, &slug), |primary| {
            additive(&tx, STATE_ENTRIES, primary)
        })
        .map(Some)
    }

    fn delete_state_by_key(
        &self,
        scope: &StateScope,
        concern: StateConcern,
        slug: &str,
    ) -> Result<bool, StoreError> {
        self.delete_state_when(scope, concern, slug, None)
    }

    fn delete_state_if_current(
        &self,
        scope: &StateScope,
        concern: StateConcern,
        slug: &str,
        expected: &RevisionId,
    ) -> Result<bool, StoreError> {
        self.delete_state_when(scope, concern, slug, Some(expected))
    }

    fn list_state(
        &self,
        scope: Option<&StateScope>,
        concern: Option<StateConcern>,
    ) -> Result<Vec<StateEntry>, StoreError> {
        let scope = scope.map(canonical_scope).transpose()?;
        let tx = self.db.begin_read().map_err(backend)?;
        let entries = match tx.open_table(STATE_ENTRIES) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
            Err(e) => return Err(backend(e)),
        };
        let mut out = Vec::new();
        for row in entries.iter().map_err(backend)? {
            let (_k, v) = row.map_err(backend)?;
            let entry: StateEntry = serde_json::from_str(v.value()).map_err(decode)?;
            if scope.as_ref().is_some_and(|s| &entry.scope != s) {
                continue;
            }
            if concern.is_some_and(|c| entry.concern != c) {
                continue;
            }
            out.push(entry);
        }
        out.sort_by(|a, b| (&a.scope, a.concern, &a.slug).cmp(&(&b.scope, b.concern, &b.slug)));
        Ok(out)
    }

    fn state_revisions(&self, id: &StateId) -> Result<Vec<StateRevision>, StoreError> {
        let (primary, kind) = self.locate(id.iri())?;
        if kind != Kind::State {
            return Err(StoreError::WrongKind {
                id: id.iri().clone(),
                expected: Kind::State,
                found: kind,
            });
        }
        let resolved = StateId(primary);
        let tx = self.db.begin_read().map_err(backend)?;
        let revs = match tx.open_table(STATE_REVISIONS) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
            Err(e) => return Err(backend(e)),
        };
        Self::state_history(
            &revs,
            &tx.open_table(ALIASES).map_err(backend)?,
            &resolved,
            u64::MAX,
        )
    }

    fn list_conflicts(&self) -> Result<Vec<StateConflict>, StoreError> {
        let tx = self.db.begin_read().map_err(backend)?;
        let conflicts = match tx.open_table(STATE_CONFLICTS) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
            Err(e) => return Err(backend(e)),
        };
        let mut out = Vec::new();
        for row in conflicts.iter().map_err(backend)? {
            let (_k, v) = row.map_err(backend)?;
            out.push(serde_json::from_str(v.value()).map_err(decode)?);
        }
        Ok(out)
    }

    fn resolve_conflict(
        &self,
        id: &StateId,
        keep: &RevisionId,
        at: At,
        by: &str,
    ) -> Result<StateEntry, StoreError> {
        let tx = self.db.begin_write().map_err(backend)?;
        raise_format(&tx, FORMAT_WITH_STATE)?;
        let (resolved_iri, kind) = self.locate_for_write(&tx, id.iri())?;
        if kind != Kind::State {
            return Err(StoreError::WrongKind {
                id: id.iri().clone(),
                expected: Kind::State,
                found: kind,
            });
        }
        let resolved = StateId(resolved_iri);

        let conflict: StateConflict = {
            let conflicts = tx.open_table(STATE_CONFLICTS).map_err(backend)?;
            let Some(raw) = conflicts.get(resolved.as_str()).map_err(backend)? else {
                return Err(StoreError::InvalidState(format!(
                    "state entry `{resolved}` has no active conflict"
                )));
            };
            serde_json::from_str(raw.value()).map_err(decode)?
        };

        if keep != &conflict.local_head && keep != &conflict.remote_head {
            return Err(StoreError::InvalidState(format!(
                "`--keep {keep}` must match either local head `{}` or remote head `{}`",
                conflict.local_head, conflict.remote_head
            )));
        }

        let (chosen_rev, local_rev, remote_rev): (StateRevision, StateRevision, StateRevision) = {
            let by_id = tx.open_table(STATE_REVISION_IDS).map_err(backend)?;
            let revs = tx.open_table(STATE_REVISIONS).map_err(backend)?;
            let load_rev = |rev_id: &RevisionId| -> Result<StateRevision, StoreError> {
                let Some(seq_guard) = by_id.get(rev_id.as_str()).map_err(backend)? else {
                    return Err(StoreError::InvalidState(format!(
                        "unknown revision `{rev_id}`"
                    )));
                };
                let seq = seq_guard.value();
                let raw = revs
                    .get(seq)
                    .map_err(backend)?
                    .ok_or_else(|| decode("state_revision_ids points to missing sequence"))?;
                serde_json::from_str(raw.value()).map_err(decode)
            };
            (
                load_rev(keep)?,
                load_rev(&conflict.local_head)?,
                load_rev(&conflict.remote_head)?,
            )
        };

        let slug =
            validate_slug(&chosen_rev.slug).map_err(|e| StoreError::InvalidState(e.to_string()))?;
        let (physical, existing) = self
            .state_for_write(&tx, &chosen_rev.scope, chosen_rev.concern, &slug)?
            .filter(|(_, entry)| entry.id == resolved)
            .ok_or_else(|| StoreError::NoSuchState(resolved.to_string()))?;
        let existing = canonical_entry(existing);
        let wire = existing.scope.as_wire();
        let key = (
            wire.as_str(),
            existing.concern.as_wire(),
            existing.slug.as_str(),
        );
        if physical.parts() != key {
            put_state_key(&tx, key, Some(&physical), &resolved)?;
        }

        let merge_rev_id = RevisionId(mint()?);
        let sensitive = local_rev.sensitive || remote_rev.sensitive;
        let ever_sensitive = existing.ever_sensitive
            || local_rev.ever_sensitive
            || remote_rev.ever_sensitive
            || sensitive;
        let merge_rev = StateRevision {
            revision_id: merge_rev_id.clone(),
            entry_id: resolved.clone(),
            parent_revisions: sorted_parents(conflict.local_head, conflict.remote_head),
            scope: existing.scope.clone(),
            concern: existing.concern,
            slug: existing.slug.clone(),
            sensitive,
            ever_sensitive,
            payload: chosen_rev.payload.clone(),
            at: at.clone(),
            by: by.trim().to_string(),
        };
        self.append_state_revision_in(&tx, &merge_rev)?;

        let updated = StateEntry {
            id: resolved.clone(),
            scope: existing.scope,
            concern: existing.concern,
            slug: existing.slug,
            sensitive,
            ever_sensitive,
            payload: chosen_rev.payload,
            head_revision: merge_rev_id,
            updated_at: at,
            by: by.trim().to_string(),
        };
        let updated_json = serde_json::to_string(&updated).map_err(backend)?;
        tx.open_table(STATE_CONFLICTS)
            .map_err(backend)?
            .remove(resolved.as_str())
            .map_err(backend)?;
        tx.open_table(STATE_ENTRIES)
            .map_err(backend)?
            .insert(resolved.as_str(), updated_json.as_str())
            .map_err(backend)?;
        tx.commit().map_err(backend)?;
        Ok(updated)
    }

    fn state_revisions_after(&self, seq: u64) -> Result<Vec<(u64, StateRevision)>, StoreError> {
        let tx = self.db.begin_read().map_err(backend)?;
        let revs = match tx.open_table(STATE_REVISIONS) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
            Err(e) => return Err(backend(e)),
        };
        let mut out = Vec::new();
        for row in revs
            .range((std::ops::Bound::Excluded(seq), std::ops::Bound::Unbounded))
            .map_err(backend)?
        {
            let (k, v) = row.map_err(backend)?;
            let rev = serde_json::from_str(v.value()).map_err(decode)?;
            out.push((k.value(), rev));
        }
        Ok(out)
    }

    fn import_state_revisions(
        &self,
        revs: &[StateRevision],
        merge_at: At,
    ) -> Result<(), StoreError> {
        let tx = self.db.begin_write().map_err(backend)?;
        raise_format(&tx, FORMAT_WITH_STATE)?;
        let retained_through = tx
            .open_table(META)
            .map_err(backend)?
            .get(NEXT_STATE_REV)
            .map_err(backend)?
            .map_or(0, |seq| seq.value());
        let mut checks = StateImportChecks::new(revs, retained_through);
        for (position, mut rev) in revs.iter().cloned().enumerate() {
            rev.scope = canonical_scope(&rev.scope)?;
            if let Some((_, existing)) = Self::state_revision_in(&tx, &rev.revision_id)? {
                checks.replay(existing, rev)?;
                continue;
            }
            self.apply_imported_state_revision_in(
                &tx,
                rev,
                merge_at.clone(),
                position,
                &mut checks,
            )?;
        }
        checks.finish(
            |id| self.resolve_in_wtx(&tx, id),
            |id| {
                Ok(tx
                    .open_table(STATE_ENTRIES)
                    .map_err(backend)?
                    .get(id.as_str())
                    .map_err(backend)?
                    .is_some())
            },
            |id| {
                Self::state_history(
                    &tx.open_table(STATE_REVISIONS).map_err(backend)?,
                    &tx.open_table(ALIASES).map_err(backend)?,
                    id,
                    retained_through,
                )
            },
        )?;
        tx.commit().map_err(backend)?;
        Ok(())
    }

    fn sync_cursor(&self, remote: &str) -> Result<Option<StateSyncCursor>, StoreError> {
        let tx = self.db.begin_read().map_err(backend)?;
        let sync = match tx.open_table(STATE_SYNC_CURSORS) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(e) => return Err(backend(e)),
        };
        let Some(raw) = sync.get(remote).map_err(backend)? else {
            return Ok(None);
        };
        Ok(Some(serde_json::from_str(raw.value()).map_err(decode)?))
    }

    fn set_sync_cursor(&self, cursor: StateSyncCursor) -> Result<(), StoreError> {
        let tx = self.db.begin_write().map_err(backend)?;
        raise_format(&tx, FORMAT_WITH_STATE)?;
        let json = serde_json::to_string(&cursor).map_err(backend)?;
        tx.open_table(STATE_SYNC_CURSORS)
            .map_err(backend)?
            .insert(cursor.remote.as_str(), json.as_str())
            .map_err(backend)?;
        tx.commit().map_err(backend)?;
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    pub(crate) fn check_registry_repair(
        store: &impl AgentRegistry,
        lower_format: impl Fn(),
        format: impl Fn() -> Option<u64>,
    ) {
        let at = At::from_unix_millis(1);
        let mut area = AreaRecord::new("child", None, "purpose", at.clone(), "owner").unwrap();
        store.upsert_area(area.clone()).unwrap();
        store.delete_area("child", at, "owner").unwrap();
        store.upsert_area(area.clone()).unwrap();
        let log = store.registry_events_after(0).unwrap();
        // Simulate a legacy log whose format marker was left at the flat-area version.
        lower_format();
        let mut changed = log[0].1.clone();
        changed.by = "changed".into();
        assert!(matches!(
            store.import_registry_events(&[log[1].1.clone(), changed]),
            Err(StoreError::Tampered { .. })
        ));
        assert_eq!(format(), Some(6));
        store
            .import_ordinary_registry_events(std::slice::from_ref(&log[1].1))
            .unwrap();
        assert_eq!(format(), Some(9));
        assert_eq!(store.get_area("child").unwrap(), Some(area.clone()));
        assert_eq!(store.registry_events_after(0).unwrap(), log);

        area.parent = Some("root".into());
        store.upsert_area(area.clone()).unwrap();
        let log = store.registry_events_after(0).unwrap();
        lower_format();
        store
            .import_registry_events(&[log[1].1.clone(), log[3].1.clone()])
            .unwrap();
        assert_eq!(format(), Some(10));
        assert_eq!(store.get_area("child").unwrap(), Some(area));
        assert_eq!(store.registry_events_after(0).unwrap(), log);
    }

    #[test]
    fn exact_registry_replay_repairs_only_the_format() {
        let dir = tempfile::tempdir().unwrap();
        let store = RedbStore::open(&dir.path().join("store.redb")).unwrap();
        check_registry_repair(
            &store,
            || {
                let tx = store.db.begin_write().unwrap();
                tx.open_table(META)
                    .unwrap()
                    .insert(crate::FORMAT_KEY, FORMAT_WITH_STATE)
                    .unwrap();
                tx.commit().unwrap();
            },
            || store.format_version().unwrap(),
        );
    }

    #[test]
    fn failed_event_append_rolls_back_area_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let store = RedbStore::open(&dir.path().join("store.redb")).unwrap();
        let at = At::from_unix_millis(1);
        let area = AreaRecord::new("kept", None, "purpose", at.clone(), "owner").unwrap();
        store.upsert_area(area.clone()).unwrap();
        let format = store.format_version().unwrap();
        let log = store.registry_events_after(0).unwrap();
        let tx = store.db.begin_write().unwrap();
        tx.open_table(META)
            .unwrap()
            .insert(NEXT_AGENT_EVENT, u64::MAX)
            .unwrap();
        tx.commit().unwrap();

        assert!(matches!(
            store.delete_area("kept", at, "owner"),
            Err(StoreError::Backend(_))
        ));
        let mut child = area.clone();
        child.parent = Some("root".into());
        assert!(matches!(
            store.upsert_area(child),
            Err(StoreError::Backend(_))
        ));
        assert_eq!(store.format_version().unwrap(), format);
        assert_eq!(store.get_area("kept").unwrap(), Some(area));
        assert_eq!(store.registry_events_after(0).unwrap(), log);
    }

    pub(crate) fn check_state_key_writes(
        store: &(impl StateStore + fl_core::store::Catalog + fl_core::store::Handles),
        point_key_to: impl Fn(&StateScope, StateConcern, &str, &StateId),
    ) {
        let check_stale_key = |scope: &StateScope, concern, slug: &str, id: &StateId| {
            point_key_to(scope, concern, slug, id);
            let live = store.get_state(id).unwrap().unwrap();
            let args = || UpsertStateArgs {
                scope: scope.clone(),
                slug: slug.into(),
                sensitivity: SensitivityPatch::Inherit,
                payload: live.payload.clone(),
                at: At::from_unix_millis(11),
                by: "owner".into(),
            };
            let head = &live.head_revision;
            for err in [
                store
                    .upsert_state_if_current(args(), Some(head))
                    .unwrap_err(),
                store.upsert_state_if_current(args(), None).unwrap_err(),
                store.upsert_state(args()).unwrap_err(),
                store
                    .delete_state_if_current(scope, concern, slug, head)
                    .unwrap_err(),
                store.delete_state_by_key(scope, concern, slug).unwrap_err(),
            ] {
                assert!(
                    matches!(err, StoreError::Tampered { id: ref found, .. } if found == id.iri()),
                    "{err}"
                );
            }
        };
        fl_core::conformance::state_revision_import_rejects_stale_collision_source(
            store,
            check_stale_key,
        );

        let args = || UpsertStateArgs {
            scope: StateScope::Workspace,
            slug: "shared".into(),
            sensitivity: SensitivityPatch::Inherit,
            payload: StatePayload::Runtime(RuntimeEntry {
                value: 1.into(),
                merge_mode: MergeMode::LastWriter,
            }),
            at: At::from_unix_millis(20),
            by: "owner".into(),
        };

        // A stale mixed-case key can name the same primary as its canonical key.
        let canonical = store
            .upsert_state(UpsertStateArgs {
                scope: StateScope::Project("demo".into()),
                slug: "duplicate".into(),
                ..args()
            })
            .unwrap();
        let stale = StateScope::Project("Demo".into());
        let concern = canonical.concern;
        let slug = &canonical.slug;
        let log = store.state_revisions_after(0).unwrap();
        check_stale_key(&stale, concern, slug, &canonical.id);
        // The canonical spelling must not bypass the stale-key guard either.
        check_stale_key(&canonical.scope, concern, slug, &canonical.id);
        for scope in [&canonical.scope, &stale] {
            let saved = store.get_state_by_key(scope, concern, slug).unwrap();
            assert_eq!(saved.as_ref(), Some(&canonical));
        }
        let mut incoming = store.state_revisions(&canonical.id).unwrap().remove(0);
        incoming.parent_revisions = vec![incoming.revision_id];
        incoming.revision_id = RevisionId(mint().unwrap());
        assert!(matches!(
            store.import_state_revisions(&[incoming], At::from_unix_millis(21)),
            Err(StoreError::Tampered { .. })
        ));
        assert_eq!(store.state_revisions_after(0).unwrap(), log);

        // A key can still point to the old ID after a same-key offline collision.
        let old = store.upsert_state(args()).unwrap();
        let mut revision = store.state_revisions(&old.id).unwrap().remove(0);
        revision.entry_id = StateId(mint().unwrap());
        revision.parent_revisions = vec![old.head_revision.clone()];
        revision.revision_id = RevisionId(mint().unwrap());
        store
            .import_state_revisions(&[revision], At::from_unix_millis(21))
            .unwrap();
        let primary = store.get_state(&old.id).unwrap().unwrap();
        assert_ne!(primary.id, old.id);
        let other_scope = StateScope::Project("Demo".into());
        point_key_to(&other_scope, old.concern, &old.slug, &old.id);
        assert!(matches!(
            store.delete_state_if_current(
                &other_scope,
                old.concern,
                &old.slug,
                &primary.head_revision
            ),
            Err(StoreError::Tampered { .. })
        ));
        let use_alias = || point_key_to(&old.scope, old.concern, &old.slug, &old.id);
        use_alias();
        assert!(
            store
                .upsert_state_if_current(args(), None)
                .unwrap()
                .is_none()
        );
        let updated = store
            .upsert_state_if_current(args(), Some(&primary.head_revision))
            .unwrap()
            .unwrap();
        assert_eq!(updated.id, primary.id);
        assert_eq!(store.get_state(&old.id).unwrap().as_ref(), Some(&updated));
        use_alias();
        assert!(
            store
                .delete_state_if_current(&old.scope, old.concern, &old.slug, &updated.head_revision)
                .unwrap()
        );
        assert!(store.get_state(&primary.id).unwrap().is_none());
        // A dangling index left after a deletion must not pass a create-only check.
        use_alias();
        assert!(matches!(
            store.upsert_state_if_current(args(), None),
            Err(StoreError::Tampered { .. })
        ));
    }

    #[test]
    fn state_writes_validate_stale_keys_and_resolve_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let store = RedbStore::open(&dir.path().join("state.redb")).unwrap();
        check_state_key_writes(&store, |scope, concern, slug, id| {
            let tx = store.db.begin_write().unwrap();
            tx.open_table(STATE_KEYS)
                .unwrap()
                .insert(
                    (scope.as_wire().as_str(), concern.as_wire(), slug),
                    id.as_str(),
                )
                .unwrap();
            tx.commit().unwrap();
        });
    }
}
