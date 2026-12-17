//! Prepared evidence for retained direct Wire work in an immutable Store view.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use fl_core::StoreError;
use fl_core::agent::AgentRecord;
use fl_core::at::At;
use fl_core::ferrowire::{
    DeliveryReceipt, DeliveryStatus, HostedDeliveryAdmission, WireAddress, WireMessage,
    WireQueueGuardEvidence,
};
use fl_core::ids::Kind;
use fl_core::iri::Iri;
use fl_core::state::validate_slug;
use serde::Deserialize;

use super::super::{Txn, doc};
use super::{Collection, DocState, Docs, WireJournalKeys};

const COLLECTIONS: [&str; 15] = [
    doc::META,
    doc::WIRE_MESSAGES,
    doc::WIRE_MSG_SEQ,
    doc::WIRE_MSG_LOG,
    doc::WIRE_INBOX,
    doc::WIRE_RCPT_LOG,
    doc::WIRE_AWAITING_DAEMON,
    doc::WIRE_AWAITING_HOSTED,
    doc::WIRE_CLAIMED_HOSTED,
    doc::WIRE_PEER_INBOX_ONLY,
    doc::WIRE_QUEUE_GUARD,
    doc::IDS,
    doc::ALIASES,
    doc::AGENTS,
    doc::AGENT_BY_NAME,
];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::ferrostore) enum LaneEvidenceUnavailable {
    PreparationBudget,
    Envelope,
    Journal,
    Inbox,
    Marker,
    RecipientIdentity,
    SnapshotChanged,
    InvalidLane,
}

/// This proof covers retained rows in the witnessed collections. It cannot
/// reconcile a transport that outlived its Store rows or a previous process.
pub(in crate::ferrostore) struct DurableWireLaneIndex {
    collections: [Option<Arc<Collection>>; COLLECTIONS.len()],
    by_lane: BTreeMap<String, Arc<WireQueueGuardEvidence>>,
    by_recipient: BTreeMap<Iri, Arc<WireQueueGuardEvidence>>,
}

struct Direct {
    to: WireAddress,
    sequence: u64,
    receipt: Option<DeliveryReceipt>,
    history: BTreeMap<u64, DeliveryReceipt>,
}

impl DurableWireLaneIndex {
    /// Full validation is explicit and runs against one immutable view off the
    /// claim path. The caller budgets examined rows. Lookup never prepares or
    /// refreshes an index.
    pub(in crate::ferrostore) fn prepare(
        state: &Arc<DocState>,
        row_budget: usize,
    ) -> Result<Self, LaneEvidenceUnavailable> {
        use LaneEvidenceUnavailable as Error;

        let docs = &state.docs;
        let collections = COLLECTIONS.map(|name| docs.0.get(name).cloned());
        let count = |name: &str| docs.0.get(name).map_or(0, |rows| rows.len());
        COLLECTIONS.iter().try_fold(row_budget, |left, name| {
            left.checked_sub(count(name))
                .ok_or(Error::PreparationBudget)
        })?;

        let messages = count(doc::WIRE_MESSAGES);
        // Every envelope must join one exact reverse and forward entry. Equal
        // cardinality then rules out an extra orphan journal entry.
        if count(doc::WIRE_MSG_SEQ) != messages || count(doc::WIRE_MSG_LOG) != messages {
            return Err(Error::Journal);
        }
        let mut direct = BTreeMap::new();
        for (id, raw) in docs.in_collection(doc::WIRE_MESSAGES) {
            let message = WireMessage::deserialize(raw).map_err(|_| Error::Envelope)?;
            if message.id.as_str() != id || message.validate().is_err() {
                return Err(Error::Envelope);
            }
            let seq = docs
                .get(doc::WIRE_MSG_SEQ, id)
                .and_then(serde_json::Value::as_u64)
                .filter(|seq| *seq != 0)
                .ok_or(Error::Journal)?;
            if !doc::retained_wire_sequence_join(id, seq, |c, key| docs.get(c, key)) {
                return Err(Error::Journal);
            }
            if message.to.is_direct() {
                direct.insert(
                    id.as_str(),
                    Direct {
                        to: message.to,
                        sequence: seq,
                        receipt: None,
                        history: BTreeMap::new(),
                    },
                );
            }
        }

        for (key, raw) in docs.in_collection(doc::WIRE_INBOX) {
            let receipt = DeliveryReceipt::deserialize(raw).map_err(|_| Error::Inbox)?;
            let id = receipt.message_id.as_str();
            if *key != doc::pair(receipt.recipient_id.as_str(), id)
                || docs.get(doc::WIRE_MESSAGES, id).is_none()
                || (receipt.status == DeliveryStatus::Acked) != receipt.acked_at.is_some()
            {
                return Err(Error::Inbox);
            }
            let Some(row) = direct.get_mut(id) else {
                continue;
            };
            if !matches_direct_address(&row.to, &receipt) || row.receipt.replace(receipt).is_some()
            {
                return Err(Error::Inbox);
            }
        }

        let receipt_counter = docs
            .get(doc::META, doc::NEXT_WIRE_RCPT_SEQ)
            .and_then(serde_json::Value::as_u64);
        for (key, raw) in docs.in_collection(doc::WIRE_RCPT_LOG) {
            let sequence = WireJournalKeys::sequence(key)
                .filter(|seq| receipt_counter.is_some_and(|counter| *seq <= counter))
                .ok_or(Error::Journal)?;
            let receipt = DeliveryReceipt::deserialize(raw).map_err(|_| Error::Journal)?;
            let id = receipt.message_id.as_str();
            if docs
                .get(
                    doc::WIRE_INBOX,
                    &doc::pair(receipt.recipient_id.as_str(), id),
                )
                .is_none()
            {
                return Err(Error::Journal);
            }
            if let Some(row) = direct.get_mut(id) {
                row.history.insert(sequence, receipt);
            }
        }
        Self::validate_markers(docs, &direct)?;

        let mut index = Self {
            collections,
            by_lane: BTreeMap::new(),
            by_recipient: BTreeMap::new(),
        };
        let txn = Txn::new(Arc::clone(state));
        for row in direct.into_values() {
            let receipt = row.receipt.ok_or(Error::Inbox)?;
            let lanes = verified_lanes(&row.to, &receipt, row.history)?;
            if matches!(
                receipt.status,
                DeliveryStatus::Delivered | DeliveryStatus::Acked
            ) {
                continue;
            }
            let evidence = Arc::new(WireQueueGuardEvidence {
                receipt,
                message_seq: row.sequence,
            });
            for lane in lanes {
                retain_first(&mut index.by_lane, lane, &evidence);
            }
            if let Some(agent) = current_recipient(docs, &txn, &evidence.receipt.recipient_id)? {
                retain_first(&mut index.by_lane, agent.name_key, &evidence);
                retain_first(&mut index.by_recipient, agent.id.0, &evidence);
            }
            retain_first(
                &mut index.by_recipient,
                evidence.receipt.recipient_id.clone(),
                &evidence,
            );
        }
        Ok(index)
    }

    fn validate_markers(
        docs: &Docs,
        direct: &BTreeMap<&str, Direct>,
    ) -> Result<(), LaneEvidenceUnavailable> {
        use LaneEvidenceUnavailable as Error;

        for (key, value) in docs.in_collection(doc::WIRE_QUEUE_GUARD) {
            if !value.is_null() || docs.get(doc::WIRE_INBOX, key).is_none() {
                return Err(Error::Marker);
            }
        }
        for collection in [
            doc::WIRE_AWAITING_DAEMON,
            doc::WIRE_AWAITING_HOSTED,
            doc::WIRE_CLAIMED_HOSTED,
            doc::WIRE_PEER_INBOX_ONLY,
        ] {
            for (id, raw) in docs.in_collection(collection) {
                let direct_row = direct.get(id.as_str());
                // Legacy daemon admissions are also used for known group sends.
                if direct_row.is_none()
                    && collection == doc::WIRE_AWAITING_DAEMON
                    && docs.get(doc::WIRE_MESSAGES, id).is_some()
                    && crate::ferrowire::DaemonMarker::deserialize(raw).is_ok()
                {
                    continue;
                }
                let row = direct_row
                    .filter(|row| row.receipt.is_some())
                    .ok_or(Error::Marker)?;
                let valid = match collection {
                    doc::WIRE_AWAITING_DAEMON => At::deserialize(raw).is_ok(),
                    // An accepted receipt rename can leave the original admission
                    // attached. Its recipient must still occur in the exact journal.
                    doc::WIRE_AWAITING_HOSTED => HostedDeliveryAdmission::deserialize(raw)
                        .is_ok_and(|proof| {
                            row.history.values().any(|receipt| proof.matches(receipt))
                        }),
                    doc::WIRE_CLAIMED_HOSTED => {
                        raw.is_null() && docs.get(doc::WIRE_PEER_INBOX_ONLY, id).is_none()
                    }
                    _ => raw.is_null(),
                };
                if !valid {
                    return Err(Error::Marker);
                }
                let waiting = matches!(
                    collection,
                    doc::WIRE_AWAITING_DAEMON | doc::WIRE_AWAITING_HOSTED
                );
                if waiting
                    && (docs.get(doc::WIRE_CLAIMED_HOSTED, id).is_some()
                        || docs.get(doc::WIRE_PEER_INBOX_ONLY, id).is_some()
                        || (docs.get(doc::WIRE_AWAITING_DAEMON, id).is_some()
                            && docs.get(doc::WIRE_AWAITING_HOSTED, id).is_some()))
                {
                    return Err(Error::Marker);
                }
            }
        }
        Ok(())
    }

    /// Constant collection identity checks and two ordered-map lookups.
    /// `Ok(None)` covers retained work in this exact view only.
    pub(in crate::ferrostore) fn earliest_unresolved(
        &self,
        docs: &Docs,
        lane: &str,
        recipient: &Iri,
    ) -> Result<Option<&WireQueueGuardEvidence>, LaneEvidenceUnavailable> {
        if !canonical_lane(lane) {
            return Err(LaneEvidenceUnavailable::InvalidLane);
        }
        for (name, witnessed) in COLLECTIONS.iter().zip(&self.collections) {
            let unchanged = match (docs.0.get(*name), witnessed) {
                (Some(actual), Some(expected)) => Arc::ptr_eq(actual, expected),
                (None, None) => true,
                _ => false,
            };
            if !unchanged {
                return Err(LaneEvidenceUnavailable::SnapshotChanged);
            }
        }
        Ok(self
            .by_lane
            .get(lane)
            .into_iter()
            .chain(self.by_recipient.get(recipient))
            .min_by_key(|row| row.message_seq)
            .map(Arc::as_ref))
    }
}

fn current_recipient(
    docs: &Docs,
    txn: &Txn,
    recipient: &Iri,
) -> Result<Option<AgentRecord>, LaneEvidenceUnavailable> {
    let error = LaneEvidenceUnavailable::RecipientIdentity;
    let has_alias = docs.get(doc::ALIASES, recipient.as_str()).is_some();
    let primary = match doc::locate(txn, "retained Wire lane", recipient) {
        Ok((primary, Kind::Agent)) if (primary != *recipient) == has_alias => primary,
        Err(StoreError::NotOwned { .. })
            if !has_alias && docs.get(doc::AGENTS, recipient.as_str()).is_none() =>
        {
            return Ok(None);
        }
        _ => return Err(error),
    };
    let agent = docs
        .get(doc::AGENTS, primary.as_str())
        .and_then(|raw| AgentRecord::deserialize(raw).ok())
        .filter(|agent| {
            agent.id.iri() == &primary
                && canonical_lane(&agent.name_key)
                && docs
                    .get(doc::AGENT_BY_NAME, &agent.name_key)
                    .and_then(serde_json::Value::as_str)
                    == Some(primary.as_str())
        })
        .ok_or(error)?;
    Ok(Some(agent))
}

fn verified_lanes(
    to: &WireAddress,
    inbox: &DeliveryReceipt,
    history: BTreeMap<u64, DeliveryReceipt>,
) -> Result<BTreeSet<String>, LaneEvidenceUnavailable> {
    use LaneEvidenceUnavailable as Error;

    if let WireAddress::AgentName(original) = to
        && history
            .first_key_value()
            .is_none_or(|(_, receipt)| &receipt.recipient_name != original)
    {
        return Err(Error::Journal);
    }
    let mut lanes = BTreeSet::new();
    let mut previous: Option<DeliveryReceipt> = None;
    for receipt in history.into_values() {
        if !matches_direct_address(to, &receipt)
            || receipt.recipient_id != inbox.recipient_id
            || (receipt.status == DeliveryStatus::Acked) != receipt.acked_at.is_some()
            || previous
                .as_ref()
                .is_some_and(|prior| prior.merge(&receipt) != receipt)
        {
            return Err(Error::Journal);
        }
        if canonical_lane(&receipt.recipient_name) {
            lanes.insert(receipt.recipient_name.clone());
        }
        previous = Some(receipt);
    }
    if previous.as_ref() != Some(inbox) {
        return Err(Error::Journal);
    }
    Ok(lanes)
}

fn matches_direct_address(to: &WireAddress, receipt: &DeliveryReceipt) -> bool {
    let named = canonical_lane(&receipt.recipient_name);
    match to {
        WireAddress::AgentName(name) => canonical_lane(name) && named,
        // An unknown explicit ID is recorded as its own name. It always blocks
        // that IRI, even if no journaled or current canonical name is known.
        WireAddress::AgentId(id) => {
            id.as_str() == receipt.recipient_id.as_str()
                && (named || receipt.recipient_name == id.as_str())
        }
        _ => false,
    }
}

fn canonical_lane(lane: &str) -> bool {
    validate_slug(lane).is_ok_and(|valid| valid == lane)
}

fn retain_first<K: Ord>(
    index: &mut BTreeMap<K, Arc<WireQueueGuardEvidence>>,
    key: K,
    row: &Arc<WireQueueGuardEvidence>,
) {
    let head = index.entry(key).or_insert_with(|| Arc::clone(row));
    if row.message_seq < head.message_seq {
        *head = Arc::clone(row);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ferrostore::FerroStore;
    use fl_core::agent::{
        AgentRole, AgentStatus, RegisterAgentArgs, RegistryEvent, RegistryEventKind,
    };
    use fl_core::ferrowire::{MessageKind, MessageUrgency, SendWireArgs};
    use fl_core::ids::{AgentId, MessageId, seq_iri};
    use fl_core::store::{AgentRegistry, MessageStore};
    use serde_json::json;

    const FIXTURE_BUDGET: usize = 128;

    fn prepare_fixture_docs(docs: Docs) -> Result<DurableWireLaneIndex, LaneEvidenceUnavailable> {
        let state = Arc::new(DocState {
            docs,
            ..DocState::default()
        });
        DurableWireLaneIndex::prepare(&state, FIXTURE_BUDGET)
    }

    fn args(id: u64, to: WireAddress) -> SendWireArgs {
        SendWireArgs {
            id: Some(MessageId(seq_iri(id))),
            sender_id: None,
            sender_name: "sender".into(),
            sender_host: None,
            to,
            kind: MessageKind::Mail,
            urgency: MessageUrgency::Normal,
            durable: false,
            subject: "lane proof fixture".into(),
            body: "local fixture".into(),
            reply_to: None,
            thread_id: None,
            deadline_at: None,
            at: At::from_unix_millis(10),
        }
    }

    fn send(store: &FerroStore, id: u64, lane: &str) -> DeliveryReceipt {
        let (_, receipts) = store
            .send_wire_recover_hosted(
                args(id, WireAddress::AgentName(lane.into())),
                At::from_unix_millis(11),
            )
            .unwrap();
        let [receipt] = receipts.try_into().unwrap();
        receipt
    }

    #[test]
    fn durable_wire_lane_survives_unrelated_updates_and_reopens_consumed_pending() {
        use LaneEvidenceUnavailable as Error;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("lane.fls");
        let store = FerroStore::open(&path).unwrap();
        let (group, _) = store
            .send_wire_awaiting_daemon(args(99, WireAddress::All))
            .unwrap();
        let first = send(&store, 90, "worker");
        let second = send(&store, 20, "worker");
        let other = send(&store, 2, "different");
        let initial = store.read_state().unwrap();
        assert!(
            initial
                .docs
                .get(doc::WIRE_AWAITING_DAEMON, group.id.as_str())
                .is_some()
        );
        let index = DurableWireLaneIndex::prepare(&initial, FIXTURE_BUDGET).unwrap();
        let lookup = |docs: &Docs| {
            index
                .earliest_unresolved(docs, "worker", &first.recipient_id)
                .map(|result| result.cloned())
        };
        let original = lookup(&initial.docs).unwrap().unwrap();
        assert_eq!(original.receipt, first);
        assert_eq!(original.message_seq, 2);
        assert_eq!(
            index
                .earliest_unresolved(&initial.docs, "different", &other.recipient_id)
                .unwrap()
                .unwrap()
                .receipt,
            other
        );
        assert_eq!(
            index
                .earliest_unresolved(&initial.docs, "worker", &other.recipient_id)
                .unwrap()
                .unwrap()
                .receipt,
            first
        );

        store
            .put_doc("fixture", "unrelated", &json!("changed"))
            .unwrap();
        let unrelated = store.read_state().unwrap();
        assert_eq!(lookup(&unrelated.docs), Ok(Some(original.clone())));

        assert!(store.claim_wire_delivery(&first).unwrap());
        let consumed = store.read_state().unwrap();
        assert_eq!(lookup(&consumed.docs), Err(Error::SnapshotChanged));
        assert_eq!(lookup(&initial.docs), Ok(Some(original.clone())));
        assert!(
            consumed
                .docs
                .get(doc::WIRE_CLAIMED_HOSTED, first.message_id.as_str())
                .is_some()
        );
        assert!(
            consumed
                .docs
                .get(doc::WIRE_AWAITING_HOSTED, first.message_id.as_str())
                .is_none()
        );

        drop(store);
        let store = FerroStore::open(&path).unwrap();
        let reopened = store.read_state().unwrap();
        assert_eq!(lookup(&reopened.docs), Err(Error::SnapshotChanged));
        let reopened_index = DurableWireLaneIndex::prepare(&reopened, FIXTURE_BUDGET).unwrap();
        let pending = reopened_index
            .earliest_unresolved(&reopened.docs, "unknown", &first.recipient_id)
            .unwrap()
            .unwrap();
        assert_eq!(pending, &original);
        assert!(pending.receipt.is_unattempted());

        let terminal = store
            .update_wire_receipt_for_recipient_id(
                &first.message_id,
                &first.recipient_id,
                DeliveryStatus::Delivered,
                true,
                At::from_unix_millis(12),
            )
            .unwrap()
            .unwrap();
        assert_eq!(terminal.status, DeliveryStatus::Delivered);
        let current = store.read_state().unwrap();
        assert_eq!(
            reopened_index.earliest_unresolved(&current.docs, "worker", &first.recipient_id),
            Err(Error::SnapshotChanged)
        );
        let current_index = DurableWireLaneIndex::prepare(&current, FIXTURE_BUDGET).unwrap();
        assert_eq!(
            current_index
                .earliest_unresolved(&current.docs, "worker", &other.recipient_id)
                .unwrap()
                .unwrap()
                .receipt,
            second
        );
    }

    #[test]
    fn durable_wire_lane_refuses_orphan_and_unjournaled_terminal() {
        use LaneEvidenceUnavailable as Error;

        let store = FerroStore::in_memory();
        let first = send(&store, 90, "worker");
        let view = store.read_state().unwrap();
        let mut docs = view.docs.clone();
        let key = doc::pair(first.recipient_id.as_str(), first.message_id.as_str());
        let forged =
            first.with_status_update(DeliveryStatus::Delivered, true, At::from_unix_millis(15));
        docs.insert(doc::WIRE_INBOX.into(), key.clone(), Arc::new(json!(forged)));
        assert!(matches!(prepare_fixture_docs(docs), Err(Error::Journal)));

        let mut docs = view.docs.clone();
        docs.remove(doc::WIRE_INBOX, &key);
        assert!(matches!(
            prepare_fixture_docs(docs),
            Err(Error::Journal | Error::Marker)
        ));

        for marker in [doc::WIRE_CLAIMED_HOSTED, doc::WIRE_PEER_INBOX_ONLY] {
            let mut docs = view.docs.clone();
            docs.insert(
                marker.into(),
                seq_iri(10).to_string(),
                Arc::new(json!(null)),
            );
            assert!(matches!(prepare_fixture_docs(docs), Err(Error::Marker)));
        }
        assert!(matches!(
            DurableWireLaneIndex::prepare(&view, 0),
            Err(Error::PreparationBudget)
        ));
    }

    #[test]
    fn durable_wire_lane_keeps_journaled_names_across_import_and_registry_replacement() {
        let store = FerroStore::in_memory();
        let agent = store
            .register_agent(RegisterAgentArgs {
                display_name: "Worker".into(),
                email: None,
                project: "fixture-area".into(),
                role: AgentRole::Lead,
                extra_areas: Vec::new(),
                create_area: true,
                replace: false,
                at: At::from_unix_millis(1),
                by: "owner".into(),
            })
            .unwrap();
        let (_, receipts) = store
            .send_wire_recover_hosted(
                args(90, WireAddress::AgentId(agent.id.clone())),
                At::from_unix_millis(11),
            )
            .unwrap();
        let [first]: [DeliveryReceipt; 1] = receipts.try_into().unwrap();
        assert_eq!(first.recipient_name, "worker");
        assert_eq!(first.recipient_id, agent.id.0);

        let mut renamed = first.clone();
        renamed.recipient_name = "alternate-worker".into();
        renamed.updated_at = At::from_unix_millis(12);
        let imported = store
            .import_wire_batch(&[], std::slice::from_ref(&renamed))
            .unwrap();
        assert_eq!(imported.imported_receipts, 1);
        assert_eq!(
            store.list_wire_receipts(&first.message_id).unwrap(),
            [renamed.clone()]
        );

        let mut replacement = agent;
        replacement.id = AgentId(seq_iri(12));
        replacement.updated_at = At::from_unix_millis(13);
        store
            .import_registry_events(&[RegistryEvent {
                event_id: seq_iri(13),
                at: replacement.updated_at.clone(),
                by: "owner".into(),
                kind: RegistryEventKind::AgentUpsert(replacement.clone()),
            }])
            .unwrap();
        let live = store.agent_by_name("worker").unwrap().unwrap();
        assert_eq!(live.id, replacement.id);
        assert_ne!(live.id.0, first.recipient_id);

        let view = store.read_state().unwrap();
        let index = DurableWireLaneIndex::prepare(&view, FIXTURE_BUDGET).unwrap();
        for lane in ["worker", "alternate-worker"] {
            assert_eq!(
                index
                    .earliest_unresolved(&view.docs, lane, live.id.iri())
                    .unwrap()
                    .unwrap()
                    .receipt,
                renamed
            );
        }
    }

    #[test]
    fn durable_wire_lane_unknown_explicit_recipient_blocks_only_its_iri() {
        let store = FerroStore::in_memory();
        let id = AgentId(seq_iri(12));
        let (_, receipts) = store
            .send_wire(args(90, WireAddress::AgentId(id.clone())))
            .unwrap();
        let [receipt]: [DeliveryReceipt; 1] = receipts.try_into().unwrap();
        assert_eq!(receipt.recipient_name, id.as_str());
        let view = store.read_state().unwrap();
        let index = DurableWireLaneIndex::prepare(&view, FIXTURE_BUDGET).unwrap();
        assert_eq!(
            index
                .earliest_unresolved(&view.docs, "worker", id.iri())
                .unwrap()
                .unwrap()
                .receipt,
            receipt
        );
        assert_eq!(
            index.earliest_unresolved(&view.docs, "worker", &seq_iri(13)),
            Ok(None)
        );
    }

    #[test]
    fn durable_wire_lane_tracks_registry_replacement_of_prior_unknown_recipient() {
        use LaneEvidenceUnavailable as Error;

        let store = FerroStore::in_memory();
        let original_id = AgentId(seq_iri(12));
        let replacement_id = AgentId(seq_iri(13));
        let (_, receipts) = store
            .send_wire(args(90, WireAddress::AgentId(original_id.clone())))
            .unwrap();
        let [receipt]: [DeliveryReceipt; 1] = receipts.try_into().unwrap();
        assert_eq!(receipt.recipient_name, original_id.as_str());
        let unknown = store.read_state().unwrap();
        let unknown_index = DurableWireLaneIndex::prepare(&unknown, FIXTURE_BUDGET).unwrap();
        assert_eq!(
            unknown_index.earliest_unresolved(&unknown.docs, "worker", replacement_id.iri()),
            Ok(None)
        );

        let upsert = |id, sequence| {
            let at = At::from_unix_millis(sequence);
            store
                .import_registry_events(&[RegistryEvent {
                    event_id: seq_iri(sequence),
                    at: at.clone(),
                    by: "owner".into(),
                    kind: RegistryEventKind::AgentUpsert(AgentRecord {
                        id,
                        name_key: "worker".into(),
                        display_name: "Worker".into(),
                        email: "worker@example.test".into(),
                        project: "fixture-area".into(),
                        role: AgentRole::Lead,
                        extra_areas: Vec::new(),
                        status: AgentStatus::Active,
                        updated_at: at,
                        by: "owner".into(),
                    }),
                }])
                .unwrap();
        };
        upsert(original_id.clone(), 21);
        let registered = store.read_state().unwrap();
        assert_eq!(
            store.agent_by_name("worker").unwrap().unwrap().id,
            original_id
        );
        assert_eq!(
            unknown_index.earliest_unresolved(&registered.docs, "worker", original_id.iri()),
            Err(Error::SnapshotChanged)
        );
        let registered_index = DurableWireLaneIndex::prepare(&registered, FIXTURE_BUDGET).unwrap();

        upsert(replacement_id.clone(), 22);
        let replaced = store.read_state().unwrap();
        assert_eq!(
            store.agent_by_name("worker").unwrap().unwrap().id,
            replacement_id
        );
        assert_eq!(
            replaced
                .docs
                .get(doc::ALIASES, original_id.as_str())
                .and_then(serde_json::Value::as_str),
            Some(replacement_id.as_str())
        );
        assert_eq!(
            store.list_wire_receipts(&receipt.message_id).unwrap(),
            std::slice::from_ref(&receipt)
        );
        for name in [doc::WIRE_MESSAGES, doc::WIRE_INBOX, doc::WIRE_RCPT_LOG] {
            assert!(Arc::ptr_eq(&unknown.docs.0[name], &replaced.docs.0[name]));
        }
        assert_eq!(
            registered_index.earliest_unresolved(&replaced.docs, "worker", replacement_id.iri()),
            Err(Error::SnapshotChanged)
        );
        let replaced_index = DurableWireLaneIndex::prepare(&replaced, FIXTURE_BUDGET).unwrap();
        for (lane, id) in [
            ("worker", &replacement_id),
            ("unknown", &replacement_id),
            ("unknown", &original_id),
        ] {
            assert_eq!(
                replaced_index
                    .earliest_unresolved(&replaced.docs, lane, id.iri())
                    .unwrap()
                    .unwrap()
                    .receipt,
                receipt
            );
        }

        let mut broken = replaced.docs.clone();
        broken.remove(doc::ALIASES, original_id.as_str());
        assert_eq!(
            replaced_index.earliest_unresolved(&broken, "worker", replacement_id.iri()),
            Err(Error::SnapshotChanged)
        );
        assert!(matches!(
            prepare_fixture_docs(broken),
            Err(Error::RecipientIdentity)
        ));
    }

    #[test]
    fn durable_wire_lane_refuses_receipt_history_that_loses_committed_evidence() {
        let at = At::from_unix_millis;
        for (status, after) in [
            (DeliveryStatus::Pending, DeliveryStatus::Delivered),
            (DeliveryStatus::Delivered, DeliveryStatus::Pending),
            (DeliveryStatus::Acked, DeliveryStatus::Delivered),
            (DeliveryStatus::Acked, DeliveryStatus::Acked),
        ] {
            let store = FerroStore::in_memory();
            let first = send(&store, 90, "worker");
            let committed = store
                .update_wire_receipt_for_recipient_id(
                    &first.message_id,
                    &first.recipient_id,
                    status,
                    true,
                    at(12),
                )
                .unwrap()
                .unwrap();
            assert_eq!(committed.attempts, 1);
            let mut later = committed;
            later.status = after;
            later.updated_at = at(14);
            later.acked_at = (after == DeliveryStatus::Acked).then(|| at(14));
            if status == DeliveryStatus::Pending {
                later.attempts = 0;
            }
            let view = store.read_state().unwrap();
            let mut docs = view.docs.clone();
            // Preserve the accepted earlier entry. Even if the latest Inbox
            // and journal agree, they cannot regress the existing history.
            docs.insert(
                doc::WIRE_INBOX.into(),
                doc::pair(first.recipient_id.as_str(), first.message_id.as_str()),
                Arc::new(json!(later)),
            );
            docs.insert(
                doc::WIRE_RCPT_LOG.into(),
                "10".into(),
                Arc::new(json!(later)),
            );
            docs.insert(
                doc::META.into(),
                doc::NEXT_WIRE_RCPT_SEQ.into(),
                Arc::new(json!(10)),
            );
            assert!(matches!(
                prepare_fixture_docs(docs),
                Err(LaneEvidenceUnavailable::Journal)
            ));
        }
    }

    #[test]
    fn durable_wire_lane_keeps_proofless_or_expired_and_invalidates_prune() {
        use LaneEvidenceUnavailable as Error;

        let store = FerroStore::in_memory();
        let receipt = send(&store, 90, "worker");
        store
            .with_write(|txn| {
                txn.delete(doc::WIRE_AWAITING_HOSTED, receipt.message_id.as_str());
                doc::put_unit(txn, doc::WIRE_PEER_INBOX_ONLY, receipt.message_id.as_str());
                Ok(())
            })
            .unwrap();
        let view = store.read_state().unwrap();
        let index = DurableWireLaneIndex::prepare(&view, FIXTURE_BUDGET).unwrap();
        let first = index
            .earliest_unresolved(&view.docs, "worker", &receipt.recipient_id)
            .unwrap()
            .unwrap();
        assert_eq!(first.receipt, receipt);
        let mut conflicting = view.docs.clone();
        conflicting.insert(
            doc::WIRE_CLAIMED_HOSTED.into(),
            receipt.message_id.to_string(),
            Arc::new(json!(null)),
        );
        assert!(matches!(
            prepare_fixture_docs(conflicting),
            Err(Error::Marker)
        ));

        store
            .update_wire_receipt_for_recipient_id(
                &receipt.message_id,
                &receipt.recipient_id,
                DeliveryStatus::Expired,
                false,
                At::from_unix_millis(12),
            )
            .unwrap()
            .unwrap();
        let expired = store.read_state().unwrap();
        let expired_index = DurableWireLaneIndex::prepare(&expired, FIXTURE_BUDGET).unwrap();
        assert_eq!(
            expired_index
                .earliest_unresolved(&expired.docs, "worker", &receipt.recipient_id)
                .unwrap()
                .unwrap()
                .receipt
                .status,
            DeliveryStatus::Expired
        );

        assert_eq!(store.prune_wire(At::from_unix_millis(20)).unwrap(), 1);
        let pruned = store.read_state().unwrap();
        assert_eq!(
            expired_index.earliest_unresolved(&pruned.docs, "worker", &receipt.recipient_id),
            Err(Error::SnapshotChanged)
        );
        let retained_index = DurableWireLaneIndex::prepare(&pruned, FIXTURE_BUDGET).unwrap();
        assert_eq!(
            retained_index.earliest_unresolved(&pruned.docs, "worker", &receipt.recipient_id),
            Ok(None)
        );
    }
}
