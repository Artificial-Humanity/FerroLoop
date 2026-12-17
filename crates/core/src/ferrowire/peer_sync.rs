//! Shared catch-up framing and sender journal position checks for both Wire builds.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use super::{DeliveryReceipt, WireImportRejection, WireMessage};
use crate::agent::RegistryEvent;
use crate::store::{AgentRegistry, MessageStore, StoreError, WireReceiptSnapshot};

pub const MAX_SYNC_BATCH_ITEMS: usize = 256;
const MAX_SYNC_BATCH_BYTES: usize = 4 * 1024 * 1024;
const BATCH_OVERHEAD: usize = 512;

const WARN_FIELD_MAX_CHARS: usize = 80;

/// Escape peer-controlled warning text and limit the number of characters taken from it.
pub fn sanitize_for_warning(text: &str) -> String {
    let mut out = String::new();
    for (count, c) in text.chars().enumerate() {
        if count == WARN_FIELD_MAX_CHARS {
            out.push('\u{2026}');
            break;
        }
        if c.is_control() || c == '\\' {
            out.extend(c.escape_default());
        } else {
            out.push(c);
        }
    }
    out
}

/// A terminal disposition for one committed catch-up row, without validation detail or content.
pub fn positioned_terminal_warning(peer: &str, rejection: &WireImportRejection) -> String {
    let peer = sanitize_for_warning(peer);
    let message = warning_row_key(rejection.message_id.as_str());
    let row = match &rejection.recipient_id {
        Some(recipient) => format!(
            "receipt for {message} and {}",
            warning_row_key(recipient.as_str())
        ),
        None if rejection.is_receipt => format!("receipt for {message}"),
        None => format!("message {message}"),
    };
    format!(
        "PositionedSyncBatch terminal disposition from {peer}: {row} ({})",
        rejection.reason,
    )
}

fn warning_row_key(key: &str) -> String {
    let readable = sanitize_for_warning(key);
    if key.chars().nth(WARN_FIELD_MAX_CHARS).is_some() {
        // Preserve a stable discriminator when different identities share the displayed prefix.
        format!("{readable} [sha256:{:x}]", Sha256::digest(key))
    } else {
        readable
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerJournalPositions {
    pub messages: u64,
    pub receipts: u64,
    pub registrations: u64,
}

impl PeerJournalPositions {
    pub fn merge_confirmed(&mut self, confirmed: Self) {
        self.messages = self.messages.max(confirmed.messages);
        self.receipts = self.receipts.max(confirmed.receipts);
        self.registrations = self.registrations.max(confirmed.registrations);
    }

    pub fn into_cursors(self) -> (u64, u64, u64) {
        (self.messages, self.receipts, self.registrations)
    }
}

impl From<(u64, u64, u64)> for PeerJournalPositions {
    fn from((messages, receipts, registrations): (u64, u64, u64)) -> Self {
        Self {
            messages,
            receipts,
            registrations,
        }
    }
}

/// Identifies one running daemon and its view of a local journal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerJournalIncarnation(pub [u8; 16]);

/// Extend the legacy, role-bound challenge transcript for a positioned Auth.
/// The cursor tuple refers to the verifier's journal. Length prefixes separate
/// the variable-length legacy transcript and node identifiers.
pub fn positioned_auth_transcript(
    legacy: &[u8],
    (prover_node, prover): (&str, PeerJournalIncarnation),
    (verifier_node, verifier): (&str, PeerJournalIncarnation),
    cursors: PeerJournalPositions,
) -> Vec<u8> {
    let mut input = b"fl-wire-positioned-v2:".to_vec();
    for field in [legacy, prover_node.as_bytes(), verifier_node.as_bytes()] {
        input.extend_from_slice(&(field.len() as u64).to_be_bytes());
        input.extend_from_slice(field);
    }
    input.extend_from_slice(&prover.0);
    input.extend_from_slice(&verifier.0);
    let (messages, receipts, registrations) = cursors.into_cursors();
    for cursor in [messages, receipts, registrations] {
        input.extend_from_slice(&cursor.to_be_bytes());
    }
    input
}

#[derive(Debug, PartialEq, Eq)]
pub struct PeerSyncProgress {
    pub node_id: String,
    pub incarnation: PeerJournalIncarnation,
    pub confirmed: PeerJournalPositions,
}

/// Remember one current incarnation per node. An older connection can finish
/// its own catch-up after replacement, but its progress must stay on that link.
#[derive(Default)]
pub struct PeerSyncCursors {
    current: BTreeMap<String, TrackedPeerSync>,
}

#[derive(Clone, Copy)]
struct TrackedPeerSync {
    incarnation: PeerJournalIncarnation,
    confirmed: PeerJournalPositions,
}

impl PeerSyncCursors {
    pub fn position(
        &self,
        node_id: &str,
        incarnation: PeerJournalIncarnation,
    ) -> Option<PeerJournalPositions> {
        self.current
            .get(node_id)
            .filter(|progress| progress.incarnation == incarnation)
            .map(|progress| progress.confirmed)
    }

    pub fn track(&mut self, progress: &PeerSyncProgress) {
        let tracked = TrackedPeerSync {
            incarnation: progress.incarnation,
            confirmed: progress.confirmed,
        };
        let current = self
            .current
            .entry(progress.node_id.clone())
            .or_insert(tracked);
        if current.incarnation == progress.incarnation {
            current.confirmed.merge_confirmed(progress.confirmed);
        } else {
            *current = tracked;
        }
    }

    pub fn confirm(&mut self, progress: &PeerSyncProgress) {
        if let Some(current) = self.current.get_mut(&progress.node_id)
            && current.incarnation == progress.incarnation
        {
            current.confirmed.merge_confirmed(progress.confirmed);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerSyncPosition {
    /// Prefix already selected for this link, including successful earlier batches.
    pub after: PeerJournalPositions,
    /// Absolute position of the last retained row carried in each stream.
    pub through: PeerJournalPositions,
    /// Required message prefix before the receiver can give a missing envelope
    /// for one of these receipt rows a terminal disposition.
    pub receipt_message_through: u64,
}

impl PeerSyncPosition {
    pub fn verify(
        &self,
        confirmed: PeerJournalPositions,
        batch: &PeerSyncBatch,
    ) -> Result<(), StoreError> {
        if self.after != confirmed {
            return Err(StoreError::InvalidState(
                "peer catch-up does not continue this link's confirmed position".into(),
            ));
        }
        let streams = [
            (
                self.after.messages,
                self.through.messages,
                batch.messages.len(),
            ),
            (
                self.after.receipts,
                self.through.receipts,
                batch.receipts.len(),
            ),
            (
                self.after.registrations,
                self.through.registrations,
                batch.registry_events.len(),
            ),
        ];
        if streams.iter().map(|&(_, _, rows)| rows).sum::<usize>() > MAX_SYNC_BATCH_ITEMS {
            return Err(StoreError::InvalidState(
                "peer catch-up exceeds the journal row limit".into(),
            ));
        }
        // The sender can attach one proof per offered message. Proofs carry no journal position.
        if batch
            .direct_delivery_proofs
            .as_ref()
            .is_some_and(|proofs| proofs.len() > batch.messages.len())
        {
            return Err(StoreError::InvalidState(
                "peer catch-up has more delivery proofs than messages".into(),
            ));
        }
        for (after, through, rows) in streams {
            let valid = if rows == 0 {
                through == after
            } else {
                through
                    .checked_sub(after)
                    .is_some_and(|width| width >= rows as u64)
            };
            if !valid {
                return Err(StoreError::InvalidState(
                    "peer catch-up positions disagree with the rows present".into(),
                ));
            }
        }
        if !batch.receipts.is_empty() && self.receipt_message_through != self.through.messages {
            return Err(StoreError::InvalidState(
                "peer receipt catch-up is missing its confirmed message prefix".into(),
            ));
        }
        Ok(())
    }
}

#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerSyncBatch {
    pub registry_events: Vec<RegistryEvent>,
    pub messages: Vec<WireMessage>,
    pub receipts: Vec<DeliveryReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub direct_delivery_proofs: Option<Vec<DeliveryReceipt>>,
}

pub struct PeerSyncJournal {
    registry_events: Vec<(u64, RegistryEvent)>,
    messages: Vec<(u64, WireMessage)>,
    receipts: WireReceiptSnapshot,
    proofs: Vec<DeliveryReceipt>,
}

impl PeerSyncJournal {
    pub fn capture(
        store: &(impl AgentRegistry + MessageStore),
        after: PeerJournalPositions,
    ) -> Result<Self, StoreError> {
        let registry_events = store.registry_events_after(after.registrations)?;
        // Every receipt in this view either has its envelope in the subsequent
        // message prefix, or its envelope has already aged out of that view.
        let receipts = store.wire_receipt_snapshot_after(after.receipts)?;
        let messages = store.wire_messages_after(after.messages)?;
        let direct_ids: Vec<_> = messages
            .iter()
            .filter(|(_, message)| message.to.is_direct())
            .map(|(_, message)| &message.id)
            .collect();
        let proofs = if direct_ids.is_empty() {
            Vec::new()
        } else {
            store.wire_unattempted_delivery_proofs(&direct_ids)?
        };
        Ok(Self::from_rows(registry_events, messages, receipts, proofs))
    }

    pub fn from_rows(
        registry_events: Vec<(u64, RegistryEvent)>,
        messages: Vec<(u64, WireMessage)>,
        receipts: WireReceiptSnapshot,
        proofs: Vec<DeliveryReceipt>,
    ) -> Self {
        Self {
            registry_events,
            messages,
            receipts,
            proofs,
        }
    }

    pub fn into_batches(
        self,
        after: PeerJournalPositions,
    ) -> Vec<(PeerSyncPosition, PeerSyncBatch)> {
        let Self {
            registry_events,
            messages,
            mut receipts,
            proofs,
        } = self;
        project_tree_receipts(&mut receipts);
        let receipt_message_through = messages.last().map_or(after.messages, |(seq, _)| *seq);
        let mut batches = Vec::new();
        let mut current = PendingBatch::new(after, receipt_message_through);
        let mut proofs: BTreeMap<_, _> = proofs
            .into_iter()
            .map(|proof| (proof.message_id.clone(), proof))
            .collect();

        for (seq, event) in registry_events {
            current.reserve(encoded_row_len(&event), &mut batches);
            current.position.through.registrations = seq;
            current.payload.registry_events.push(event);
        }
        for (seq, message) in messages {
            let proof = proofs
                .remove(&message.id)
                .filter(|_| message.to.is_direct());
            let bytes = encoded_row_len(&message) + proof.as_ref().map_or(0, encoded_row_len);
            current.reserve(bytes, &mut batches);
            current.position.through.messages = seq;
            current.payload.messages.push(message);
            current
                .payload
                .direct_delivery_proofs
                .get_or_insert_with(Vec::new)
                .extend(proof);
        }
        for (seq, receipt) in receipts.rows {
            current.reserve(encoded_row_len(&receipt), &mut batches);
            current.position.through.receipts = seq;
            current.payload.receipts.push(receipt);
        }
        batches.push(current.into_frame());
        batches
    }
}

fn encoded_row_len(row: &impl Serialize) -> usize {
    serde_json::to_vec(row).map_or(MAX_SYNC_BATCH_BYTES, |bytes| bytes.len() + 2)
}

struct PendingBatch {
    payload: PeerSyncBatch,
    position: PeerSyncPosition,
    bytes: usize,
    items: usize,
}

impl PendingBatch {
    fn new(after: PeerJournalPositions, receipt_message_through: u64) -> Self {
        Self {
            payload: PeerSyncBatch::default(),
            position: PeerSyncPosition {
                after,
                through: after,
                receipt_message_through,
            },
            bytes: BATCH_OVERHEAD,
            items: 0,
        }
    }

    fn reserve(&mut self, bytes: usize, batches: &mut Vec<(PeerSyncPosition, PeerSyncBatch)>) {
        if self.items > 0
            && (self.items >= MAX_SYNC_BATCH_ITEMS || self.bytes + bytes > MAX_SYNC_BATCH_BYTES)
        {
            let next = Self::new(self.position.through, self.position.receipt_message_through);
            batches.push(std::mem::replace(self, next).into_frame());
        }
        self.bytes += bytes;
        self.items += 1;
    }

    fn into_frame(mut self) -> (PeerSyncPosition, PeerSyncBatch) {
        self.payload
            .direct_delivery_proofs
            .get_or_insert_with(Vec::new);
        (self.position, self.payload)
    }
}

fn project_tree_receipts(snapshot: &mut WireReceiptSnapshot) {
    // Retain the sender's original journal positions while using the last
    // value for each tree receipt across the entire snapshot.
    let replacements = {
        let mut last_by_key = BTreeMap::new();
        let mut replacements = Vec::new();
        for (index, (_, receipt)) in snapshot.rows.iter().enumerate().rev() {
            if !snapshot.tree_messages.contains(&receipt.message_id) {
                continue;
            }
            let last = *last_by_key
                .entry((&receipt.message_id, &receipt.recipient_id))
                .or_insert(index);
            if last != index && receipt != &snapshot.rows[last].1 {
                replacements.push((index, last));
            }
        }
        replacements
    };
    for (index, last) in replacements {
        snapshot.rows[index].1 = snapshot.rows[last].1.clone();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::agent::RegistryEventKind;
    use crate::at::At;
    use crate::ferrowire::{DeliveryStatus, MessageKind, MessageUrgency, WireAddress};
    use crate::ids::{MessageId, seq_iri};

    #[test]
    fn peer_cursor_ignores_late_confirmations_from_a_replaced_journal() {
        let mut cursors = PeerSyncCursors::default();
        let progress = |incarnation, confirmed| PeerSyncProgress {
            node_id: "same-node".into(),
            incarnation: PeerJournalIncarnation([incarnation; 16]),
            confirmed,
        };
        let old_link = progress(1, (4, 4, 4).into());
        cursors.track(&old_link);
        cursors.confirm(&progress(1, (5, 6, 7).into()));
        // A concurrent reconnect selected an earlier prefix before that confirmation.
        cursors.track(&old_link);
        assert_eq!(
            cursors.position(&old_link.node_id, old_link.incarnation),
            Some((5, 6, 7).into())
        );

        let new_link = progress(2, (0, 0, 0).into());
        assert_eq!(
            cursors.position(&new_link.node_id, new_link.incarnation),
            None
        );
        cursors.track(&new_link);
        cursors.confirm(&progress(2, (1, 1, 1).into()));
        cursors.confirm(&progress(1, (8, 8, 8).into()));
        assert_eq!(
            cursors.position(&old_link.node_id, old_link.incarnation),
            None
        );
        assert_eq!(
            cursors.position(&new_link.node_id, new_link.incarnation),
            Some((1, 1, 1).into())
        );
    }

    #[test]
    fn positioned_batch_bounds_all_journal_rows_and_delivery_proofs() {
        let now = At::from_unix_millis(1);
        let message = WireMessage {
            id: MessageId(seq_iri(1)),
            thread_id: MessageId(seq_iri(1)),
            reply_to: None,
            correlation_id: None,
            sender_id: None,
            sender_name: "sender".into(),
            sender_host: None,
            to: WireAddress::AgentName("recipient".into()),
            kind: MessageKind::Mail,
            urgency: MessageUrgency::Normal,
            durable: false,
            subject: "subject".into(),
            body: "body".into(),
            created_at: now.clone(),
            deadline_at: None,
        };
        let receipt = DeliveryReceipt {
            message_id: message.id.clone(),
            recipient_id: seq_iri(2),
            recipient_name: "recipient".into(),
            status: DeliveryStatus::Pending,
            attempts: 0,
            updated_at: now.clone(),
            acked_at: None,
        };
        let registry_event = |index| RegistryEvent {
            event_id: seq_iri(index),
            at: now.clone(),
            by: "owner".into(),
            kind: RegistryEventKind::AreaDelete {
                area_key: "example".into(),
            },
        };
        let registrations = (MAX_SYNC_BATCH_ITEMS - 2) as u64;
        let mut batch = PeerSyncBatch {
            registry_events: (1..=registrations).map(registry_event).collect(),
            messages: vec![message],
            receipts: vec![receipt.clone()],
            direct_delivery_proofs: Some(vec![receipt.clone()]),
        };
        let after = PeerJournalPositions::default();
        let mut position = PeerSyncPosition {
            after,
            through: PeerJournalPositions {
                messages: 1,
                receipts: 1,
                registrations,
            },
            receipt_message_through: 1,
        };
        position.verify(after, &batch).unwrap();

        batch.direct_delivery_proofs = Some(vec![receipt.clone(), receipt]);
        assert!(matches!(
            position.verify(after, &batch),
            Err(StoreError::InvalidState(reason)) if reason.contains("more delivery proofs")
        ));

        batch.direct_delivery_proofs = None;
        batch
            .registry_events
            .push(registry_event(registrations + 1));
        position.through.registrations += 1;
        assert!(matches!(
            position.verify(after, &batch),
            Err(StoreError::InvalidState(reason)) if reason.contains("journal row limit")
        ));
    }

    #[test]
    fn warning_keys_distinguish_controls_from_literal_backslashes() {
        assert_eq!(warning_row_key("row\t"), r"row\t");
        assert_eq!(warning_row_key(r"row\t"), r"row\\t");
    }
}
