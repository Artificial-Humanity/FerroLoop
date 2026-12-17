//! `RedbStore` persistence for [`MessageStore`] (`FORMAT_WITH_WIRE = 7`, spec §2).

use fl_core::agent::{AgentRecord, AgentStatus, AreaRecord};
use fl_core::at::At;
use fl_core::ferrowire::{
    DeliveryReceipt, DeliveryStatus, HostedDeliveryAdmission, MessageKind, SendWireArgs, ThreadId,
    WireAddress, WireDeliveryAdmission, WireDeliveryClaim, WireDeliveryClaimGuard,
    WireDeliveryRuntime, WireFilter, WireGroupAdmission, WireGroupChange, WireGroupSelection,
    WireGroupStage, WireHubDelivery, WireImportBatch, WireImportRejectReason, WireImportReport,
    WireInboxItem, WireMessage, WireQueueGuardArm, WireQueueGuardEvidence, WireQueueGuardHeads,
    WireQueueGuardQuery, check_group_address, check_local_wire_address, group_offer_receipts,
    resolve_recipients, validate_sender_name, validate_subject, validate_wire_body,
    wire_import_hosted_recipient,
};
use fl_core::ids::{Kind, MessageId, RevisionId};
use fl_core::iri::Iri;
use fl_core::state::{StateError, validate_slug};
use fl_core::store::{MessageStore, StoreError, WireReceiptSnapshot};
use fl_core::wire_queue_retention::{
    WireQueueReceiptPin, WireQueueRetentionOp, WireQueueRetentionResult, WireQueueRetentionState,
    WireQueueTailAdmission, WireQueueTailClaim, WireSendEnrollment,
};
use redb::{ReadOnlyTable, ReadableTable, ReadableTableMetadata, TableDefinition, TableHandle};
use std::collections::{BTreeMap, BTreeSet};

use crate::state::{AGENT_BY_NAME, AGENTS, AREAS, STATE_KEYS};
use crate::{
    ALIASES, FORMAT_KEY, FORMAT_WITH_WIRE, FORMAT_WITH_WIRE_QUEUE_GUARD, IDS, META, RedbStore,
    backend, check_format, decode, locate_in, mint, raise_format,
};

/// Local delivery authority and publication intent are distinct. In particular
/// inline sends never delegate external transport to the daemon.
#[derive(Clone, Copy)]
pub(crate) enum WireSendMode<'a> {
    Mailbox,
    Daemon,
    Partitioned(&'a WireGroupSelection),
    RecoverHosted(&'a At),
    Hub(&'a WireHubDelivery, Option<&'a str>),
}

impl<'a> WireSendMode<'a> {
    pub(crate) fn validate_recipient(
        self,
        address: &WireAddress,
        recipients: &[(Iri, String)],
    ) -> Result<(), StoreError> {
        if matches!(self, Self::Partitioned(_)) && !address.is_legacy_group() {
            return Err(StoreError::InvalidState(
                "expected a Wire group address".into(),
            ));
        }
        if let (Self::Hub(_, Some(expected)), WireAddress::AgentId(id)) = (self, address)
            && !matches!(recipients, [(recipient, name)] if recipient == id.iri() && name == expected)
        {
            return Err(StoreError::InvalidState(
                "Wire recipient changed during acceptance; retry the send".into(),
            ));
        }
        Ok(())
    }

    pub(crate) fn group_offers(
        self,
        msg: &WireMessage,
        receipts: &[DeliveryReceipt],
    ) -> Option<WireGroupAdmission> {
        if let Self::Partitioned(selection) = self {
            return Some(selection.partition(msg, receipts, None));
        }
        (msg.to.is_legacy_group() && matches!(self, Self::Daemon | Self::Hub(..))).then(|| {
            WireGroupAdmission::pending(
                msg,
                receipts,
                if matches!(self, Self::Daemon) {
                    WireGroupStage::Daemon
                } else {
                    WireGroupStage::Hub
                },
            )
        })
    }

    // Group delivery has no singleton claim. Reserve the attempt for each
    // local recipient before a peer can observe its first journal row.
    pub(crate) fn group_attempts(self, name: &str) -> u32 {
        u32::from(
            matches!(self, Self::Hub(WireHubDelivery::Group(local), _) if local.contains(name)),
        )
    }

    pub(crate) fn direct_queued_at(self, message: &'a WireMessage) -> Option<&'a At> {
        match self {
            Self::Mailbox | Self::Partitioned(_) => None,
            Self::Daemon | Self::Hub(..) => Some(&message.created_at),
            Self::RecoverHosted(at) => Some(at),
        }
    }
}

// Existing direct, tree and pre-upgrade markers are bare timestamps.
// A timestamp alone never authorizes a legacy group recipient.
#[derive(serde::Deserialize)]
#[serde(untagged)]
pub(crate) enum DaemonMarker {
    Time(At),
    Group(WireGroupAdmission),
}

impl DaemonMarker {
    pub(crate) fn into_admission(self) -> (At, Option<WireGroupAdmission>) {
        match self {
            Self::Time(at) => (at, None),
            Self::Group(group) => (group.queued_at.clone(), Some(group)),
        }
    }

    pub(crate) fn change(
        current: Option<Self>,
        change: WireGroupChange<'_>,
    ) -> Option<WireGroupAdmission> {
        match change {
            WireGroupChange::BeginSelection(expected) => {
                let Self::Group(mut group) = current? else {
                    return None;
                };
                if &group != expected
                    || !matches!(group.stage, WireGroupStage::Daemon | WireGroupStage::Hub)
                {
                    return None;
                }
                group.stage = WireGroupStage::Selecting;
                Some(group)
            }
            WireGroupChange::Reserve { expected, local } => {
                let previous = match &current {
                    Some(Self::Time(_)) => return None,
                    Some(Self::Group(group)) => Some(group),
                    None => None,
                };
                (local.stage == WireGroupStage::Local
                    && previous == expected
                    && local.claimed.is_empty()
                    && local.remote.iter().all(|(id, (name, node))| {
                        !node.is_empty()
                            && !local.recipients.contains_key(id)
                            && previous.is_some_and(|g| g.recipients.get(id) == Some(name))
                    })
                    && previous.is_none_or(|g| {
                        g.stage != WireGroupStage::Local
                            && local
                                .recipients
                                .iter()
                                .all(|(id, name)| g.recipients.get(id) == Some(name))
                    }))
                .then(|| local.clone())
            }
            WireGroupChange::Confirm {
                pending,
                require_original,
            } => {
                let Self::Group(group) = current? else {
                    return None;
                };
                (group.stage == WireGroupStage::Local
                    && !pending.is_empty()
                    && pending.iter().all(|(id, offered)| {
                        let owned = group.recipients.get(id) == Some(&offered.recipient_name)
                            || group.claimed.get(id) == Some(&offered.recipient_name);
                        owned
                            && match group.offered_at.get(id) {
                                Some(at) if offered.is_unattempted() => at == &offered.updated_at,
                                Some(_) => true,
                                None => !require_original,
                            }
                    }))
                .then_some(group)
            }
            WireGroupChange::Claim(receipt, _) => {
                let Self::Group(mut group) = current? else {
                    return None;
                };
                if group.stage != WireGroupStage::Local || !group.matches(receipt) {
                    return None;
                }
                group.recipients.remove(&receipt.recipient_id);
                group
                    .claimed
                    .insert(receipt.recipient_id.clone(), receipt.recipient_name.clone());
                Some(group)
            }
            WireGroupChange::RecheckClaim(receipt, _) => {
                let Self::Group(group) = current? else {
                    return None;
                };
                (group.stage == WireGroupStage::Local
                    && receipt.is_unattempted()
                    && group.claimed.get(&receipt.recipient_id) == Some(&receipt.recipient_name))
                .then_some(group)
            }
            WireGroupChange::RestoreZero(receipt) => {
                let Self::Group(mut group) = current? else {
                    return None;
                };
                if group.stage != WireGroupStage::Local
                    || !receipt.is_unattempted()
                    || group.claimed.remove(&receipt.recipient_id).as_ref()
                        != Some(&receipt.recipient_name)
                {
                    return None;
                }
                group
                    .recipients
                    .insert(receipt.recipient_id.clone(), receipt.recipient_name.clone());
                Some(group)
            }
            WireGroupChange::Expire(expected) => {
                let Self::Group(mut group) = current? else {
                    return None;
                };
                if &group != expected {
                    return None;
                }
                group.stage = WireGroupStage::Local;
                group.recipients.clear();
                group.remote.clear();
                Some(group)
            }
            WireGroupChange::Accepted(node) => {
                let Self::Group(mut group) = current? else {
                    return None;
                };
                let count = group.remote.len();
                group.remote.retain(|_, (_, owner)| owner != node);
                (group.remote.len() != count).then_some(group)
            }
        }
    }
}

// Presence identifies Hub mail. The ownership decision and envelope become
// visible together and stay together until prune, including after publication.
pub(crate) const WIRE_HUB_LOCAL: TableDefinition<&str, bool> =
    TableDefinition::new("wire_hub_local");
pub(crate) const WIRE_PENDING_RECEIPTS: TableDefinition<&str, u64> =
    TableDefinition::new("wire_pending_receipts");
pub(crate) const WIRE_PENDING_PUBLICATION: TableDefinition<&str, ()> =
    TableDefinition::new("wire_pending_publication");
pub(crate) const WIRE_MESSAGES: TableDefinition<&str, &str> = TableDefinition::new("wire_messages");
pub(crate) const WIRE_MSG_LOG: TableDefinition<u64, &str> = TableDefinition::new("wire_msg_log");
pub(crate) const WIRE_MSG_SEQ: TableDefinition<&str, u64> = TableDefinition::new("wire_msg_seq");
pub(crate) const WIRE_INBOX: TableDefinition<(&str, &str), &str> =
    TableDefinition::new("wire_inbox");
pub(crate) const WIRE_RCPT_LOG: TableDefinition<u64, &str> = TableDefinition::new("wire_rcpt_log");
pub(crate) const WIRE_THREADS: TableDefinition<(&str, &str), ()> =
    TableDefinition::new("wire_threads");
pub(crate) const WIRE_REPLIES: TableDefinition<(&str, &str), ()> =
    TableDefinition::new("wire_replies");
pub(crate) const WIRE_AWAITING_DAEMON: TableDefinition<&str, &str> =
    TableDefinition::new("wire_awaiting_daemon");
pub(crate) const WIRE_AWAITING_HOSTED: TableDefinition<&str, &str> =
    TableDefinition::new("wire_awaiting_hosted");
pub(crate) const WIRE_CLAIMED_HOSTED: TableDefinition<&str, ()> =
    TableDefinition::new("wire_claimed_hosted");
pub(crate) const WIRE_PEER_INBOX_ONLY: TableDefinition<&str, ()> =
    TableDefinition::new("wire_peer_inbox_only");
pub(crate) const WIRE_QUEUE_GUARD: TableDefinition<(&str, &str), ()> =
    TableDefinition::new("wire_queue_guard");

pub(crate) const WIRE_QUEUE_RETENTION: TableDefinition<&str, &str> =
    TableDefinition::new("__wire_queue_retention");
const WIRE_QUEUE_RETENTION_STATE: &str = "state";

const NEXT_WIRE_MSG_SEQ: &str = "next_wire_msg_seq";
const NEXT_WIRE_RCPT_SEQ: &str = "next_wire_rcpt_seq";

/// The forward row is a raw envelope key. Only canonical IRI keys are
/// produced by typed writes.
pub(crate) fn wire_journal_forward_id(raw: &str) -> Option<Iri> {
    Iri::parse(raw).ok().filter(|id| id.as_str() == raw)
}

/// Shared atomic receipt-log projection; callers own the native transaction.
pub(crate) fn append_wire_receipt_in(
    tx: &redb::WriteTransaction,
    rcpt: &DeliveryReceipt,
) -> Result<(), StoreError> {
    append_wire_receipt_with_check(tx, rcpt, false)
}

fn append_wire_receipt_with_check(
    tx: &redb::WriteTransaction,
    rcpt: &DeliveryReceipt,
    enrolling: bool,
) -> Result<(), StoreError> {
    let seq = {
        let mut meta = tx.open_table(META).map_err(backend)?;
        let next = meta
            .get(NEXT_WIRE_RCPT_SEQ)
            .map_err(backend)?
            .map(|g| g.value())
            .unwrap_or(0)
            .checked_add(1)
            .ok_or_else(|| backend("Wire receipt sequence overflow"))?;
        meta.insert(NEXT_WIRE_RCPT_SEQ, next).map_err(backend)?;
        next
    };
    let json = serde_json::to_string(rcpt).map_err(backend)?;
    let mut log = tx.open_table(WIRE_RCPT_LOG).map_err(backend)?;
    if enrolling && log.get(seq).map_err(backend)?.is_some() {
        return Err(decode("Wire receipt journal slot is already occupied"));
    }
    log.insert(seq, json.as_str()).map_err(backend)?;
    Ok(())
}

fn put_wire_receipt_in(
    tx: &redb::WriteTransaction,
    key: (&str, &str),
    receipt: &DeliveryReceipt,
) -> Result<(), StoreError> {
    let json = serde_json::to_string(receipt).map_err(backend)?;
    tx.open_table(WIRE_INBOX)
        .map_err(backend)?
        .insert(key, json.as_str())
        .map_err(backend)?;
    append_wire_receipt_in(tx, receipt)?;
    if RedbStore::hub_local_in(tx, key.1)?.is_some() {
        let revision = tx
            .open_table(META)
            .map_err(backend)?
            .get(NEXT_WIRE_RCPT_SEQ)
            .map_err(backend)?
            .ok_or_else(|| decode("missing Wire receipt sequence"))?
            .value();
        tx.open_table(WIRE_PENDING_RECEIPTS)
            .map_err(backend)?
            .insert(key.1, revision)
            .map_err(backend)?;
    }
    Ok(())
}

fn read_guarded_wire_receipt(
    inbox: &impl ReadableTable<(&'static str, &'static str), &'static str>,
    recipient: &str,
    message: &str,
) -> Result<DeliveryReceipt, StoreError> {
    let receipt = inbox
        .get((recipient, message))
        .map_err(backend)?
        .ok_or_else(|| decode("Wire queue guard has no exact Inbox receipt"))?;
    serde_json::from_str(receipt.value()).map_err(decode)
}

fn guarded_wire_heads(
    guards: &impl ReadableTable<(&'static str, &'static str), ()>,
    inbox: &impl ReadableTable<(&'static str, &'static str), &'static str>,
    sequences: &impl ReadableTable<&'static str, u64>,
    mut pending: WireQueueGuardHeads,
) -> Result<Vec<WireQueueGuardEvidence>, StoreError> {
    for entry in guards.iter().map_err(backend)? {
        let (key, _) = entry.map_err(backend)?;
        let (recipient, message) = key.value();
        pending.consider(
            read_guarded_wire_receipt(inbox, recipient, message)?,
            recipient,
            message,
            || {
                Ok(sequences
                    .get(message)
                    .map_err(backend)?
                    .map(|row| row.value()))
            },
        )?;
    }
    Ok(pending.into_inbox_order())
}

impl RedbStore {
    fn hub_local_in(tx: &redb::WriteTransaction, id: &str) -> Result<Option<bool>, StoreError> {
        if !Self::wtx_has_table(tx, WIRE_HUB_LOCAL.name())? {
            return Ok(None);
        }
        Ok(tx
            .open_table(WIRE_HUB_LOCAL)
            .map_err(backend)?
            .get(id)
            .map_err(backend)?
            .map(|value| value.value()))
    }

    fn hub_local(tx: &redb::ReadTransaction, id: &str) -> Result<Option<bool>, StoreError> {
        match tx.open_table(WIRE_HUB_LOCAL) {
            Ok(table) => Ok(table.get(id).map_err(backend)?.map(|value| value.value())),
            Err(redb::TableError::TableDoesNotExist(_)) => Ok(None),
            Err(error) => Err(backend(error)),
        }
    }

    fn claim_wire_delivery_with_dependency(
        &self,
        receipt: &DeliveryReceipt,
        runtime: Option<&WireDeliveryRuntime>,
        guard: WireDeliveryClaimGuard,
        dependency: Option<(&WireMessage, &WireQueueTailAdmission)>,
    ) -> Result<WireDeliveryClaim, StoreError> {
        let legacy_claim = guard.legacy_external_claim();
        let tx = self.db.begin_write().map_err(backend)?;
        if !receipt.is_unattempted()
            || Self::hub_local_in(&tx, receipt.message_id.as_str())? == Some(false)
            || Self::wire_peer_inbox_only_in(&tx, receipt.message_id.as_str())?
            || Self::wire_queue_guarded_in(
                &tx,
                (receipt.recipient_id.as_str(), receipt.message_id.as_str()),
            )?
            || !Self::wtx_has_table(&tx, WIRE_INBOX.name())?
        {
            return Ok(WireDeliveryClaim::Lost);
        }
        {
            let inbox = tx.open_table(WIRE_INBOX).map_err(backend)?;
            let Some(row) = inbox
                .get((receipt.recipient_id.as_str(), receipt.message_id.as_str()))
                .map_err(backend)?
            else {
                return Ok(WireDeliveryClaim::Lost);
            };
            let current: DeliveryReceipt = serde_json::from_str(row.value()).map_err(decode)?;
            if current.recipient_id != receipt.recipient_id
                || current.recipient_name != receipt.recipient_name
                || !current.is_unattempted()
                || (legacy_claim.is_some() && &current != receipt)
            {
                return Ok(WireDeliveryClaim::Lost);
            }
        }
        if let Some((selected, admission)) = dependency {
            let Some(runtime) = runtime else {
                return Ok(WireDeliveryClaim::Lost);
            };
            if !admission.matches_dispatch(selected, receipt, runtime)? {
                return Ok(WireDeliveryClaim::Lost);
            }
            let (retention, _) = Self::wire_retention_in(&tx)?;
            let Some(retention) = retention else {
                return Ok(WireDeliveryClaim::Lost);
            };
            if !Self::wtx_has_table(&tx, WIRE_MESSAGES.name())? {
                return Ok(WireDeliveryClaim::Lost);
            }
            {
                let messages = tx.open_table(WIRE_MESSAGES).map_err(backend)?;
                let Some(row) = messages.get(receipt.message_id.as_str()).map_err(backend)? else {
                    return Ok(WireDeliveryClaim::Lost);
                };
                let message: WireMessage = serde_json::from_str(row.value()).map_err(decode)?;
                if &message != selected {
                    return Ok(WireDeliveryClaim::Lost);
                }
            }
            if !retention.permits_tail_claim(
                admission,
                receipt,
                |pin| Self::retained_wire_receipt(&tx, pin),
                |selection| Self::retention_wire_heads(&tx, selection),
            )? {
                return Ok(WireDeliveryClaim::Lost);
            }
        }
        let claimed = Self::wtx_has_table(&tx, WIRE_CLAIMED_HOSTED.name())?
            && tx
                .open_table(WIRE_CLAIMED_HOSTED)
                .map_err(backend)?
                .get(receipt.message_id.as_str())
                .map_err(backend)?
                .is_some();
        if claimed != legacy_claim.unwrap_or(false) {
            return Ok(WireDeliveryClaim::Lost);
        }
        let mut guarded = false;
        if Self::wtx_has_table(&tx, WIRE_AWAITING_HOSTED.name())? {
            let table = tx.open_table(WIRE_AWAITING_HOSTED).map_err(backend)?;
            if let Some(row) = table.get(receipt.message_id.as_str()).map_err(backend)? {
                let proof: HostedDeliveryAdmission =
                    serde_json::from_str(row.value()).map_err(decode)?;
                if !proof.matches(receipt) {
                    return Ok(WireDeliveryClaim::Lost);
                }
                guarded = true;
            }
        }
        if legacy_claim.is_some()
            && (runtime.is_none()
                || guarded
                || (Self::wtx_has_table(&tx, WIRE_AWAITING_DAEMON.name())?
                    && tx
                        .open_table(WIRE_AWAITING_DAEMON)
                        .map_err(backend)?
                        .get(receipt.message_id.as_str())
                        .map_err(backend)?
                        .is_some()))
        {
            return Ok(WireDeliveryClaim::Lost);
        }
        if let Some(runtime) = runtime {
            let head = if Self::wtx_has_table(&tx, STATE_KEYS.name())? {
                self.authority_state_in(&tx, &runtime.slug)?
                    .map(|entry| entry.head_revision)
            } else {
                None
            };
            if head != runtime.head_revision {
                return Ok(WireDeliveryClaim::RuntimeChanged);
            }
        }
        if guarded || legacy_claim == Some(false) {
            tx.open_table(WIRE_CLAIMED_HOSTED)
                .map_err(backend)?
                .insert(receipt.message_id.as_str(), ())
                .map_err(backend)?;
        }
        let found =
            legacy_claim.is_some() || Self::remove_wire_delivery_markers(&tx, &receipt.message_id)?;
        tx.commit().map_err(backend)?;
        Ok(if found {
            WireDeliveryClaim::Claimed
        } else {
            WireDeliveryClaim::Lost
        })
    }

    fn wire_retention_in(
        tx: &redb::WriteTransaction,
    ) -> Result<(Option<WireQueueRetentionState>, bool), StoreError> {
        let version = if Self::wtx_has_table(tx, META.name())? {
            tx.open_table(META)
                .map_err(backend)?
                .get(FORMAT_KEY)
                .map_err(backend)?
                .map(|row| row.value())
        } else {
            None
        };
        check_format(version)?;
        let active_format = version >= Some(FORMAT_WITH_WIRE_QUEUE_GUARD);
        if !Self::wtx_has_table(tx, WIRE_QUEUE_RETENTION.name())? {
            return Ok((None, active_format));
        }
        let table = tx.open_table(WIRE_QUEUE_RETENTION).map_err(backend)?;
        let row = table.get(WIRE_QUEUE_RETENTION_STATE).map_err(backend)?;
        if !active_format || table.len().map_err(backend)? != 1 || row.is_none() {
            return Err(decode("invalid Wire queue receipt reservation table"));
        }
        let state =
            serde_json::from_str(row.expect("checked singleton").value()).map_err(decode)?;
        Ok((Some(state), active_format))
    }

    fn retained_wire_receipt(
        tx: &redb::WriteTransaction,
        pin: &WireQueueReceiptPin,
    ) -> Result<Option<WireQueueGuardEvidence>, StoreError> {
        if !Self::wtx_has_table(tx, WIRE_INBOX.name())? {
            return Ok(None);
        }
        let table = tx.open_table(WIRE_INBOX).map_err(backend)?;
        let key = (pin.recipient_id.as_str(), pin.message_id.as_str());
        let Some(row) = table.get(key).map_err(backend)? else {
            return Ok(None);
        };
        if !Self::wtx_has_table(tx, WIRE_MESSAGES.name())?
            || tx
                .open_table(WIRE_MESSAGES)
                .map_err(backend)?
                .get(key.1)
                .map_err(backend)?
                .is_none()
            || !Self::wtx_has_table(tx, WIRE_MSG_SEQ.name())?
        {
            return Err(decode(
                "Wire reservation has no message envelope or sequence",
            ));
        }
        let receipt = serde_json::from_str(row.value()).map_err(decode)?;
        let seq = tx
            .open_table(WIRE_MSG_SEQ)
            .map_err(backend)?
            .get(key.1)
            .map_err(backend)?
            .map(|value| value.value());
        let evidence = WireQueueGuardEvidence::from_exact_inbox(receipt, key.0, key.1, seq)?;
        let counter = tx
            .open_table(META)
            .map_err(backend)?
            .get(NEXT_WIRE_MSG_SEQ)
            .map_err(backend)?
            .map(|value| value.value());
        let log = tx.open_table(WIRE_MSG_LOG).map_err(backend)?;
        let forward = log.get(evidence.message_seq).map_err(backend)?;
        if forward.as_ref().map(|row| row.value()) != Some(key.1)
            || counter.is_none_or(|counter| counter < evidence.message_seq)
        {
            return Err(decode("Wire reservation lost its sequence journal"));
        }
        Ok(Some(evidence))
    }

    fn retention_wire_heads(
        tx: &redb::WriteTransaction,
        selection: WireQueueGuardHeads,
    ) -> Result<Vec<WireQueueGuardEvidence>, StoreError> {
        if !Self::wtx_has_table(tx, WIRE_QUEUE_GUARD.name())? {
            return Ok(Vec::new());
        }
        let guards = tx.open_table(WIRE_QUEUE_GUARD).map_err(backend)?;
        if guards.is_empty().map_err(backend)? {
            return Ok(Vec::new());
        }
        if !Self::wtx_has_table(tx, WIRE_INBOX.name())?
            || !Self::wtx_has_table(tx, WIRE_MSG_SEQ.name())?
        {
            return Err(decode("Wire queue guards have no Inbox or sequence table"));
        }
        guarded_wire_heads(
            &guards,
            &tx.open_table(WIRE_INBOX).map_err(backend)?,
            &tx.open_table(WIRE_MSG_SEQ).map_err(backend)?,
            selection,
        )
    }

    fn has_exact_pending_wire_receipt(
        tx: &redb::WriteTransaction,
        receipt: &DeliveryReceipt,
    ) -> Result<bool, StoreError> {
        if receipt.status != DeliveryStatus::Pending || !Self::wtx_has_table(tx, WIRE_INBOX.name())?
        {
            return Ok(false);
        }
        let table = tx.open_table(WIRE_INBOX).map_err(backend)?;
        let key = (receipt.recipient_id.as_str(), receipt.message_id.as_str());
        let Some(row) = table.get(key).map_err(backend)? else {
            return Ok(false);
        };
        let current: DeliveryReceipt = serde_json::from_str(row.value()).map_err(decode)?;
        Ok(&current == receipt)
    }

    fn wire_queue_guarded_in(
        tx: &redb::WriteTransaction,
        key: (&str, &str),
    ) -> Result<bool, StoreError> {
        if !Self::wtx_has_table(tx, WIRE_QUEUE_GUARD.name())? {
            return Ok(false);
        }
        let table = tx.open_table(WIRE_QUEUE_GUARD).map_err(backend)?;
        Ok(table.get(key).map_err(backend)?.is_some())
    }

    fn read_wire_receipt_rows<T: Default>(
        &self,
        after_seq: u64,
        finish: impl FnOnce(
            Vec<(u64, DeliveryReceipt)>,
            &ReadOnlyTable<&str, &str>,
        ) -> Result<T, StoreError>,
    ) -> Result<T, StoreError> {
        let tx = self.db.begin_read().map_err(backend)?;
        let log = match tx.open_table(WIRE_RCPT_LOG) {
            Ok(table) => table,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(T::default()),
            Err(err) => return Err(backend(err)),
        };
        let messages = match tx.open_table(WIRE_MESSAGES) {
            Ok(table) => table,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(T::default()),
            Err(err) => return Err(backend(err)),
        };
        let mut rows = Vec::new();
        for row in log
            .range((
                std::ops::Bound::Excluded(after_seq),
                std::ops::Bound::Unbounded,
            ))
            .map_err(backend)?
        {
            let (sequence, value) = row.map_err(backend)?;
            let receipt: DeliveryReceipt = serde_json::from_str(value.value()).map_err(decode)?;
            if messages
                .get(receipt.message_id.as_str())
                .map_err(backend)?
                .is_some()
            {
                rows.push((sequence.value(), receipt));
            }
        }
        finish(rows, &messages)
    }

    fn wtx_has_table(tx: &redb::WriteTransaction, name: &str) -> Result<bool, StoreError> {
        Ok(tx.list_tables().map_err(backend)?.any(|h| h.name() == name))
    }

    fn index_message_id_in(&self, tx: &redb::WriteTransaction, id: &Iri) -> Result<(), StoreError> {
        let already = {
            let ids = tx.open_table(IDS).map_err(backend)?;
            ids.get(id.as_str())
                .map_err(backend)?
                .map(|g| g.value().to_owned())
        };
        if let Some(wire) = already {
            if wire == "alias" {
                return Err(StoreError::WrongKind {
                    id: id.clone(),
                    expected: Kind::Message,
                    found: Kind::Agent,
                });
            }
            let found = Kind::from_wire(&wire)
                .ok_or_else(|| decode(format!("unknown kind `{wire}` for {id}")))?;
            if found != Kind::Message {
                return Err(StoreError::WrongKind {
                    id: id.clone(),
                    expected: Kind::Message,
                    found,
                });
            }
            return Ok(());
        }
        tx.open_table(IDS)
            .map_err(backend)?
            .insert(id.as_str(), Kind::Message.as_wire())
            .map_err(backend)?;
        Ok(())
    }

    fn refuse_retained_wire_slot(
        tx: &redb::WriteTransaction,
        sequence: u64,
    ) -> Result<(), StoreError> {
        if Self::wire_retention_in(tx)?.0.is_some_and(|retention| {
            retention
                .pins()
                .iter()
                .any(|pin| pin.message_seq == sequence)
        }) {
            return Err(backend(
                "Wire message sequence belongs to a retained Wire queue receipt",
            ));
        }
        Ok(())
    }

    fn append_wire_message_in(
        &self,
        tx: &redb::WriteTransaction,
        msg: &WireMessage,
        enrolling: bool,
    ) -> Result<u64, StoreError> {
        let logged = tx
            .open_table(WIRE_MSG_SEQ)
            .map_err(backend)?
            .get(msg.id.as_str())
            .map_err(backend)?
            .map(|row| row.value());
        let seq = if let Some(seq) = logged {
            Self::refuse_retained_wire_slot(tx, seq)?;
            seq
        } else {
            let seq = {
                let mut meta = tx.open_table(META).map_err(backend)?;
                let next = meta
                    .get(NEXT_WIRE_MSG_SEQ)
                    .map_err(backend)?
                    .map(|g| g.value())
                    .unwrap_or(0)
                    .checked_add(1)
                    .ok_or_else(|| backend("Wire message sequence overflow"))?;
                meta.insert(NEXT_WIRE_MSG_SEQ, next).map_err(backend)?;
                next
            };
            let mut log = tx.open_table(WIRE_MSG_LOG).map_err(backend)?;
            if log.get(seq).map_err(backend)?.is_some() {
                if enrolling {
                    return Err(decode("Wire message journal slot is already occupied"));
                }
                Self::refuse_retained_wire_slot(tx, seq)?;
            }
            log.insert(seq, msg.id.as_str()).map_err(backend)?;
            tx.open_table(WIRE_MSG_SEQ)
                .map_err(backend)?
                .insert(msg.id.as_str(), seq)
                .map_err(backend)?;
            seq
        };
        tx.open_table(WIRE_THREADS)
            .map_err(backend)?
            .insert((msg.thread_id.as_str(), msg.id.as_str()), ())
            .map_err(backend)?;
        if let Some(ref corr) = msg.correlation_id {
            tx.open_table(WIRE_REPLIES)
                .map_err(backend)?
                .insert((corr.as_str(), msg.id.as_str()), ())
                .map_err(backend)?;
        }
        let json = serde_json::to_string(msg).map_err(backend)?;
        tx.open_table(WIRE_MESSAGES)
            .map_err(backend)?
            .insert(msg.id.as_str(), json.as_str())
            .map_err(backend)?;
        Ok(seq)
    }

    fn append_wire_receipt_in(
        &self,
        tx: &redb::WriteTransaction,
        rcpt: &DeliveryReceipt,
    ) -> Result<(), StoreError> {
        append_wire_receipt_in(tx, rcpt)
    }

    fn all_agents_in_wtx(
        &self,
        tx: &redb::WriteTransaction,
    ) -> Result<Vec<AgentRecord>, StoreError> {
        if !Self::wtx_has_table(tx, AGENTS.name())? {
            return Ok(Vec::new());
        }
        let table = tx.open_table(AGENTS).map_err(backend)?;
        let mut out = Vec::new();
        for row in table.iter().map_err(backend)? {
            let (_, v) = row.map_err(backend)?;
            let rec: AgentRecord = serde_json::from_str(v.value()).map_err(decode)?;
            out.push(rec);
        }
        Ok(out)
    }

    fn all_areas_in_wtx(&self, tx: &redb::WriteTransaction) -> Result<Vec<AreaRecord>, StoreError> {
        if !Self::wtx_has_table(tx, AREAS.name())? {
            return Ok(Vec::new());
        }
        let table = tx.open_table(AREAS).map_err(backend)?;
        let mut out = Vec::new();
        for row in table.iter().map_err(backend)? {
            let (_, v) = row.map_err(backend)?;
            out.push(serde_json::from_str(v.value()).map_err(decode)?);
        }
        Ok(out)
    }

    fn resolve_iri_in_rtx(&self, tx: &redb::ReadTransaction, id: &Iri) -> Result<Iri, StoreError> {
        let ids = tx.open_table(IDS).map_err(backend)?;
        match locate_in(&self.label, id, &ids, || {
            tx.open_table(ALIASES).map_err(backend)
        }) {
            Ok((primary, _)) => Ok(primary),
            Err(StoreError::NotOwned { .. }) => Ok(id.clone()),
            Err(e) => Err(e),
        }
    }

    fn resolve_iri_in_wtx(&self, tx: &redb::WriteTransaction, id: &Iri) -> Result<Iri, StoreError> {
        let ids = tx.open_table(IDS).map_err(backend)?;
        match locate_in(&self.label, id, &ids, || {
            tx.open_table(ALIASES).map_err(backend)
        }) {
            Ok((primary, _)) => Ok(primary),
            Err(StoreError::NotOwned { .. }) => Ok(id.clone()),
            Err(e) => Err(e),
        }
    }

    fn recipient_candidates_in_rtx(
        &self,
        tx: &redb::ReadTransaction,
        query: &str,
    ) -> Result<(Option<Iri>, Option<String>), StoreError> {
        let trimmed = query.trim();
        let agents_table = match tx.open_table(AGENTS) {
            Ok(t) => Some(t),
            Err(redb::TableError::TableDoesNotExist(_)) => None,
            Err(e) => return Err(backend(e)),
        };
        let by_name_table = match tx.open_table(AGENT_BY_NAME) {
            Ok(t) => Some(t),
            Err(redb::TableError::TableDoesNotExist(_)) => None,
            Err(e) => return Err(backend(e)),
        };

        let lookup_by_name = |k: &str| -> Result<Option<Iri>, StoreError> {
            let Some(ref t) = by_name_table else {
                return Ok(None);
            };
            let Some(g) = t.get(k).map_err(backend)? else {
                return Ok(None);
            };
            let iri = Iri::parse(g.value()).map_err(decode)?;
            self.resolve_iri_in_rtx(tx, &iri).map(Some)
        };

        if let Ok(iri) = Iri::parse(trimmed) {
            let resolved_iri = self.resolve_iri_in_rtx(tx, &iri)?;
            if let Some(ref at) = agents_table
                && let Some(g) = at.get(resolved_iri.as_str()).map_err(backend)?
            {
                let rec: AgentRecord = serde_json::from_str(g.value()).map_err(decode)?;
                return Ok((Some(resolved_iri), Some(rec.name_key)));
            }
            if let Some(rest) = trimmed.strip_prefix("urn:fl:agent:")
                && let Ok(k) = validate_slug(rest)
            {
                return Ok((lookup_by_name(&k)?, Some(k)));
            }
            return Ok((Some(resolved_iri), None));
        }
        if let Ok(k) = validate_slug(trimmed) {
            return Ok((lookup_by_name(&k)?, Some(k)));
        }
        Ok((None, None))
    }

    fn recipient_candidates_in_wtx(
        &self,
        tx: &redb::WriteTransaction,
        query: &str,
    ) -> Result<(Option<Iri>, Option<String>), StoreError> {
        let trimmed = query.trim();
        let has_agents = Self::wtx_has_table(tx, AGENTS.name())?;
        let has_by_name = Self::wtx_has_table(tx, AGENT_BY_NAME.name())?;

        let lookup_by_name = |k: &str| -> Result<Option<Iri>, StoreError> {
            if !has_by_name {
                return Ok(None);
            }
            let raw = {
                let t = tx.open_table(AGENT_BY_NAME).map_err(backend)?;
                let Some(g) = t.get(k).map_err(backend)? else {
                    return Ok(None);
                };
                g.value().to_owned()
            };
            let iri = Iri::parse(&raw).map_err(decode)?;
            self.resolve_iri_in_wtx(tx, &iri).map(Some)
        };

        if let Ok(iri) = Iri::parse(trimmed) {
            let resolved_iri = self.resolve_iri_in_wtx(tx, &iri)?;
            if has_agents {
                let raw_rec = {
                    let at = tx.open_table(AGENTS).map_err(backend)?;
                    at.get(resolved_iri.as_str())
                        .map_err(backend)?
                        .map(|g| g.value().to_owned())
                };
                if let Some(json) = raw_rec {
                    let rec: AgentRecord = serde_json::from_str(&json).map_err(decode)?;
                    return Ok((Some(resolved_iri), Some(rec.name_key)));
                }
            }
            if let Some(rest) = trimmed.strip_prefix("urn:fl:agent:")
                && let Ok(k) = validate_slug(rest)
            {
                return Ok((lookup_by_name(&k)?, Some(k)));
            }
            return Ok((Some(resolved_iri), None));
        }
        if let Ok(k) = validate_slug(trimmed) {
            return Ok((lookup_by_name(&k)?, Some(k)));
        }
        Ok((None, None))
    }

    fn receipt_matches_candidates(
        rcpt: &DeliveryReceipt,
        rcpt_resolved_id: &Iri,
        agent_id: Option<&Iri>,
        name_key: Option<&str>,
        raw_query: &str,
    ) -> bool {
        let trimmed = raw_query.trim();
        if let Some(aid) = agent_id
            && rcpt_resolved_id == aid
        {
            return true;
        }
        if let Some(nk) = name_key
            && (rcpt.recipient_name == nk
                || rcpt.recipient_id.as_str() == format!("urn:fl:agent:{nk}"))
        {
            return true;
        }
        rcpt.recipient_id.as_str() == trimmed || rcpt.recipient_name.eq_ignore_ascii_case(trimmed)
    }

    fn verify_wire_retention(tx: &redb::ReadTransaction) -> Result<(), StoreError> {
        let table = match tx.open_table(WIRE_QUEUE_RETENTION) {
            Ok(table) => table,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(()),
            Err(err) => return Err(backend(err)),
        };
        if table.is_empty().map_err(backend)? {
            return Ok(());
        }
        let meta = tx.open_table(META).map_err(backend)?;
        let version = meta
            .get(FORMAT_KEY)
            .map_err(backend)?
            .map(|row| row.value());
        let row = table.get(WIRE_QUEUE_RETENTION_STATE).map_err(backend)?;
        if version < Some(FORMAT_WITH_WIRE_QUEUE_GUARD) || table.len().map_err(backend)? != 1 {
            return Err(decode("invalid Wire queue receipt reservation table"));
        }
        let row = row.ok_or_else(|| decode("missing Wire queue receipt reservation state"))?;
        let state: WireQueueRetentionState = serde_json::from_str(row.value()).map_err(decode)?;
        state.validate_shape()?;
        if state.pins().is_empty() {
            return Ok(());
        }

        let counter = meta
            .get(NEXT_WIRE_MSG_SEQ)
            .map_err(backend)?
            .map(|row| row.value());
        let messages = tx.open_table(WIRE_MESSAGES).map_err(backend)?;
        let log = tx.open_table(WIRE_MSG_LOG).map_err(backend)?;
        let reverse = tx.open_table(WIRE_MSG_SEQ).map_err(backend)?;
        let inbox = tx.open_table(WIRE_INBOX).map_err(backend)?;
        state.protected_messages(|pin| {
            let message = pin.message_id.as_str();
            let recipient = pin.recipient_id.as_str();
            let forward = log.get(pin.message_seq).map_err(backend)?;
            if messages.get(message).map_err(backend)?.is_none()
                || forward.as_ref().map(|row| row.value()) != Some(message)
                || counter.is_none_or(|counter| counter < pin.message_seq)
            {
                return Ok(None);
            }
            let Some(raw) = inbox.get((recipient, message)).map_err(backend)? else {
                return Ok(None);
            };
            WireQueueGuardEvidence::from_exact_inbox(
                serde_json::from_str(raw.value()).map_err(decode)?,
                recipient,
                message,
                reverse
                    .get(message)
                    .map_err(backend)?
                    .map(|row| row.value()),
            )
            .map(Some)
        })?;
        Ok(())
    }

    /// Verify FerroWire on-disk table invariants (spec §2.3).
    pub fn verify_wire_invariants(&self) -> Result<(), StoreError> {
        let tx = self.db.begin_read().map_err(backend)?;
        Self::verify_wire_retention(&tx)?;
        let ids = tx.open_table(IDS).map_err(backend)?;
        let messages_table = match tx.open_table(WIRE_MESSAGES) {
            Ok(t) => Some(t),
            Err(redb::TableError::TableDoesNotExist(_)) => None,
            Err(e) => return Err(backend(e)),
        };

        // 1. Every `Kind::Message` entry in `IDS` must exist in `WIRE_MESSAGES`.
        for row in ids.iter().map_err(backend)? {
            let (k, v) = row.map_err(backend)?;
            if v.value() == Kind::Message.as_wire() {
                let exists = match messages_table {
                    Some(ref t) => t.get(k.value()).map_err(backend)?.is_some(),
                    None => false,
                };
                if !exists {
                    return Err(decode(format!(
                        "IDS holds message `{}` with no row in wire_messages",
                        k.value()
                    )));
                }
            }
        }

        // Validate these rows even if WIRE_MESSAGES is absent.
        match tx.open_table(WIRE_QUEUE_GUARD) {
            Ok(guards) if !guards.is_empty().map_err(backend)? => {
                let version = tx
                    .open_table(META)
                    .map_err(backend)?
                    .get(FORMAT_KEY)
                    .map_err(backend)?
                    .map(|value| value.value());
                if version < Some(FORMAT_WITH_WIRE_QUEUE_GUARD) {
                    return Err(decode(format!(
                        "wire_queue_guard requires Store schema {FORMAT_WITH_WIRE_QUEUE_GUARD}"
                    )));
                }
                if messages_table.is_none() {
                    return Err(decode("wire_queue_guard has no wire_messages table"));
                }
                let inbox = tx.open_table(WIRE_INBOX).map_err(backend)?;
                for entry in guards.iter().map_err(backend)? {
                    let (key, _) = entry.map_err(backend)?;
                    let (recipient, message) = key.value();
                    if inbox.get((recipient, message)).map_err(backend)?.is_none() {
                        return Err(decode(format!(
                            "wire_queue_guard references missing exact wire_inbox receipt `({recipient}, {message})`"
                        )));
                    }
                }
            }
            Ok(_) | Err(redb::TableError::TableDoesNotExist(_)) => (),
            Err(error) => return Err(backend(error)),
        }

        let Some(ref messages) = messages_table else {
            return Ok(());
        };

        // 2. Every row in `WIRE_MESSAGES` must deserialize cleanly as a `WireMessage`
        //    whose `id` matches its table key and has a `Kind::Message` entry in `IDS`.
        for row in messages.iter().map_err(backend)? {
            let (k, v) = row.map_err(backend)?;
            let msg: WireMessage = serde_json::from_str(v.value()).map_err(decode)?;
            if msg.id.as_str() != k.value() {
                return Err(decode(format!(
                    "wire_messages key `{}` does not match message.id `{}`",
                    k.value(),
                    msg.id
                )));
            }
            let kind_wire = ids
                .get(k.value())
                .map_err(backend)?
                .map(|g| g.value().to_owned());
            if kind_wire.as_deref() != Some(Kind::Message.as_wire()) {
                return Err(decode(format!(
                    "wire_messages row `{}` is missing Kind::Message in IDS (found {:?})",
                    k.value(),
                    kind_wire
                )));
            }
        }

        // 3. Every row in `WIRE_INBOX` must deserialize cleanly as a `DeliveryReceipt`
        //    whose `(recipient_id, message_id)` matches its key and whose `message_id` exists in `WIRE_MESSAGES`.
        if let Ok(inbox) = tx.open_table(WIRE_INBOX) {
            for row in inbox.iter().map_err(backend)? {
                let (k, v) = row.map_err(backend)?;
                let (rec_key, msg_key) = k.value();
                let rcpt: DeliveryReceipt = serde_json::from_str(v.value()).map_err(decode)?;
                if rcpt.recipient_id.as_str() != rec_key || rcpt.message_id.as_str() != msg_key {
                    return Err(decode(format!(
                        "wire_inbox key `({rec_key}, {msg_key})` does not match receipt `({}, {})`",
                        rcpt.recipient_id, rcpt.message_id
                    )));
                }
                if messages.get(msg_key).map_err(backend)?.is_none() {
                    return Err(decode(format!(
                        "wire_inbox receipt for `{msg_key}` references missing message"
                    )));
                }
            }
        }

        // 4. Every `(thread_id, message_id)` in `WIRE_THREADS` and `(correlation_id, message_id)`
        //    in `WIRE_REPLIES` must reference an existing `message_id` in `WIRE_MESSAGES`.
        if let Ok(threads) = tx.open_table(WIRE_THREADS) {
            for row in threads.iter().map_err(backend)? {
                let (k, _) = row.map_err(backend)?;
                let (_tid, mid) = k.value();
                if messages.get(mid).map_err(backend)?.is_none() {
                    return Err(decode(format!(
                        "wire_threads entry references missing message `{mid}`"
                    )));
                }
            }
        }
        if let Ok(replies) = tx.open_table(WIRE_REPLIES) {
            for row in replies.iter().map_err(backend)? {
                let (k, _) = row.map_err(backend)?;
                let (_cid, mid) = k.value();
                if messages.get(mid).map_err(backend)?.is_none() {
                    return Err(decode(format!(
                        "wire_replies entry references missing message `{mid}`"
                    )));
                }
            }
        }
        for definition in [WIRE_AWAITING_DAEMON, WIRE_AWAITING_HOSTED] {
            match tx.open_table(definition) {
                Ok(awaiting) => {
                    for row in awaiting.iter().map_err(backend)? {
                        let (k, v) = row.map_err(backend)?;
                        let mid = k.value();
                        if definition.name() == WIRE_AWAITING_HOSTED.name() {
                            let _: HostedDeliveryAdmission =
                                serde_json::from_str(v.value()).map_err(decode)?;
                        } else {
                            let _: DaemonMarker =
                                serde_json::from_str(v.value()).map_err(decode)?;
                        }
                        if messages.get(mid).map_err(backend)?.is_none() {
                            return Err(decode(format!(
                                "{} entry references missing message `{mid}`",
                                definition.name()
                            )));
                        }
                    }
                }
                Err(redb::TableError::TableDoesNotExist(_)) => (),
                Err(e) => return Err(backend(e)),
            }
        }

        for definition in [
            WIRE_CLAIMED_HOSTED,
            WIRE_PEER_INBOX_ONLY,
            WIRE_PENDING_PUBLICATION,
        ] {
            match tx.open_table(definition) {
                Ok(markers) => {
                    for row in markers.iter().map_err(backend)? {
                        let (key, _) = row.map_err(backend)?;
                        let mid = key.value();
                        if messages.get(mid).map_err(backend)?.is_none() {
                            return Err(decode(format!(
                                "{} references missing message `{mid}`",
                                definition.name()
                            )));
                        }
                    }
                }
                Err(redb::TableError::TableDoesNotExist(_)) => (),
                Err(error) => return Err(backend(error)),
            }
        }

        Ok(())
    }

    fn wire_peer_inbox_only_in(tx: &redb::WriteTransaction, id: &str) -> Result<bool, StoreError> {
        if !Self::wtx_has_table(tx, WIRE_PEER_INBOX_ONLY.name())? {
            return Ok(false);
        }
        Ok(tx
            .open_table(WIRE_PEER_INBOX_ONLY)
            .map_err(backend)?
            .get(id)
            .map_err(backend)?
            .is_some())
    }

    fn remove_wire_delivery_markers(
        tx: &redb::WriteTransaction,
        message_id: &MessageId,
    ) -> Result<bool, StoreError> {
        let mut found = false;
        for definition in [WIRE_AWAITING_DAEMON, WIRE_AWAITING_HOSTED] {
            if Self::wtx_has_table(tx, definition.name())? {
                found |= tx
                    .open_table(definition)
                    .map_err(backend)?
                    .remove(message_id.as_str())
                    .map_err(backend)?
                    .is_some();
            }
        }
        Ok(found)
    }

    fn send_wire_inner(
        &self,
        args: SendWireArgs,
        mode: WireSendMode<'_>,
        once: bool,
        enrollment: Option<&RevisionId>,
    ) -> Result<Option<WireSendEnrollment>, StoreError> {
        check_local_wire_address(&args.to)?;
        if once && args.id.is_none() {
            return Err(StoreError::InvalidState(
                "Wire send-once requires a message id".into(),
            ));
        }
        let subject =
            validate_subject(&args.subject).map_err(|e| StoreError::InvalidState(e.to_string()))?;
        let body =
            validate_wire_body(&args.body).map_err(|e| StoreError::InvalidState(e.to_string()))?;
        let sender_name = validate_sender_name(&args.sender_name)
            .map_err(|e| StoreError::InvalidState(e.to_string()))?;

        let tx = self.db.begin_write().map_err(backend)?;
        if let Some(term) = enrollment {
            let (state, _) = Self::wire_retention_in(&tx)?;
            WireQueueRetentionState::require_active_term(state.as_ref(), term)?;
            Self::check_wire_journal_floor(&tx, WIRE_MSG_LOG, NEXT_WIRE_MSG_SEQ)?;
            Self::check_wire_journal_floor(&tx, WIRE_RCPT_LOG, NEXT_WIRE_RCPT_SEQ)?;
        }
        if let Some(id) = &args.id
            && (once || (enrollment.is_none() && args.to.is_group()))
        {
            let table = tx.open_table(WIRE_MESSAGES).map_err(backend)?;
            if table.get(id.as_str()).map_err(backend)?.is_some() {
                return if once {
                    Ok(None)
                } else {
                    Err(StoreError::AlreadyExists(id.iri().clone()))
                };
            }
        }
        raise_format(&tx, FORMAT_WITH_WIRE)?;

        let (parent_thread, correlation_id) = match &args.reply_to {
            Some(parent_id) => {
                let parent_opt: Option<WireMessage> = {
                    let t = tx.open_table(WIRE_MESSAGES).map_err(backend)?;
                    match t.get(parent_id.as_str()).map_err(backend)? {
                        Some(g) => Some(serde_json::from_str(g.value()).map_err(decode)?),
                        None => None,
                    }
                };
                let Some(parent) = parent_opt else {
                    return Err(StoreError::MessageNotFound(parent_id.clone()));
                };
                let corr = if parent.kind == MessageKind::Ask {
                    Some(parent.id.clone())
                } else if parent.correlation_id.is_some() {
                    parent.correlation_id.clone()
                } else if args.kind == MessageKind::Reply {
                    Some(parent.id.clone())
                } else {
                    None
                };
                (Some(parent.thread_id), corr)
            }
            None => {
                if args.kind == MessageKind::Reply {
                    return Err(StoreError::InvalidState(
                        StateError::ReplyRequiresParent.to_string(),
                    ));
                }
                (None, None)
            }
        };

        let msg_id = match args.id {
            Some(id) => id,
            None => MessageId(mint()?),
        };
        if enrollment.is_some() {
            Self::require_new_wire_message(&tx, &msg_id)?;
        }
        self.index_message_id_in(&tx, msg_id.iri())?;

        let thread_id = args
            .thread_id
            .or(parent_thread)
            .unwrap_or_else(|| msg_id.clone());
        let durable = args.durable
            || matches!(
                args.kind,
                MessageKind::Ask
                    | MessageKind::Handoff
                    | MessageKind::TaskOffer
                    | MessageKind::ApprovalRequest
            );

        let all_agents = self.all_agents_in_wtx(&tx)?;
        let sender_id = args.sender_id.or_else(|| {
            all_agents
                .iter()
                .find(|a| a.status == AgentStatus::Active && a.name_key == sender_name)
                .map(|a| a.id.clone())
        });

        let msg = WireMessage {
            id: msg_id.clone(),
            thread_id,
            reply_to: args.reply_to,
            correlation_id,
            sender_id,
            sender_name,
            sender_host: args.sender_host,
            to: args.to,
            kind: args.kind,
            urgency: args.urgency,
            durable,
            subject,
            body,
            created_at: args.at.clone(),
            deadline_at: args.deadline_at,
        };
        msg.validate()
            .map_err(|e| StoreError::InvalidState(e.to_string()))?;

        let areas = self.all_areas_in_wtx(&tx)?;
        check_group_address(&msg.to, &areas).map_err(StoreError::InvalidState)?;
        let recipients = resolve_recipients(
            &msg.to,
            msg.sender_id.as_ref(),
            &msg.sender_name,
            &all_agents,
            &areas,
        );

        mode.validate_recipient(&msg.to, &recipients)?;
        let message_seq = self.append_wire_message_in(&tx, &msg, enrollment.is_some())?;
        if enrollment.is_some() {
            Self::check_enrolled_wire_sequence(&tx, &msg.id, message_seq)?;
        }
        // Child-process crash injection exercises the real write transaction.
        #[cfg(test)]
        if once && std::env::var_os("FL_TEST_WIRE_ONCE_CRASH").is_some() {
            std::process::exit(75);
        }

        let mut receipts = Vec::with_capacity(recipients.len());
        {
            let mut inbox = tx.open_table(WIRE_INBOX).map_err(backend)?;
            for (recipient_id, recipient_name) in recipients {
                let rcpt = DeliveryReceipt {
                    message_id: msg.id.clone(),
                    recipient_id: recipient_id.clone(),
                    attempts: mode.group_attempts(&recipient_name),
                    recipient_name,
                    status: DeliveryStatus::Pending,
                    updated_at: args.at.clone(),
                    acked_at: None,
                };
                let key = (recipient_id.as_str(), msg.id.as_str());
                if enrollment.is_some() && inbox.get(key).map_err(backend)?.is_some() {
                    return Err(decode(
                        "Wire send enrollment found a preexisting Inbox receipt",
                    ));
                }
                let json = serde_json::to_string(&rcpt).map_err(backend)?;
                inbox.insert(key, json.as_str()).map_err(backend)?;
                append_wire_receipt_with_check(&tx, &rcpt, enrollment.is_some())?;
                receipts.push(rcpt);
            }
        }
        if let WireSendMode::Hub(delivery, _) = mode {
            tx.open_table(WIRE_HUB_LOCAL)
                .map_err(backend)?
                .insert(msg.id.as_str(), !matches!(delivery, WireHubDelivery::Peer))
                .map_err(backend)?;
            tx.open_table(WIRE_PENDING_PUBLICATION)
                .map_err(backend)?
                .insert(msg.id.as_str(), ())
                .map_err(backend)?;
        }
        let awaiting_daemon = matches!(
            mode,
            WireSendMode::Daemon | WireSendMode::Hub(WireHubDelivery::Hosted, _)
        );
        let direct_queued_at = mode.direct_queued_at(&msg);
        let marker = if let Some(queued_at) = direct_queued_at
            && msg.to.is_direct()
            && let [receipt] = receipts.as_slice()
        {
            let proof = HostedDeliveryAdmission {
                recipient_id: receipt.recipient_id.clone(),
                recipient_name: receipt.recipient_name.clone(),
                queued_at: queued_at.clone(),
                allow_external: awaiting_daemon,
            };
            Some((WIRE_AWAITING_HOSTED, serde_json::to_string(&proof)))
        } else if let Some(group) = mode.group_offers(&msg, &receipts) {
            Some((WIRE_AWAITING_DAEMON, serde_json::to_string(&group)))
        } else if awaiting_daemon {
            Some((WIRE_AWAITING_DAEMON, serde_json::to_string(&msg.created_at)))
        } else {
            None
        };
        if let Some((table, value)) = marker {
            let json = value.map_err(backend)?;
            tx.open_table(table)
                .map_err(backend)?
                .insert(msg.id.as_str(), json.as_str())
                .map_err(backend)?;
        }

        tx.commit().map_err(backend)?;
        Ok(Some(WireSendEnrollment {
            message: msg,
            message_seq,
            receipts,
        }))
    }

    fn check_wire_journal_floor<V: redb::Value + 'static>(
        tx: &redb::WriteTransaction,
        log: TableDefinition<'_, u64, V>,
        counter: &str,
    ) -> Result<(), StoreError> {
        if !Self::wtx_has_table(tx, log.name())? {
            return Ok(());
        }
        let count = tx
            .open_table(META)
            .map_err(backend)?
            .get(counter)
            .map_err(backend)?
            .map_or(0, |row| row.value());
        let log = tx.open_table(log).map_err(backend)?;
        let zero = log
            .first()
            .map_err(backend)?
            .is_some_and(|(key, _)| key.value() == 0);
        let regressed = log
            .last()
            .map_err(backend)?
            .is_some_and(|(key, _)| key.value() > count);
        if zero || regressed {
            return Err(decode(
                "Wire send enrollment found an invalid journal sequence",
            ));
        }
        Ok(())
    }

    fn require_new_wire_message(
        tx: &redb::WriteTransaction,
        id: &MessageId,
    ) -> Result<(), StoreError> {
        if Self::hub_local_in(tx, id.as_str())?.is_some()
            || (Self::wtx_has_table(tx, WIRE_PENDING_RECEIPTS.name())?
                && tx
                    .open_table(WIRE_PENDING_RECEIPTS)
                    .map_err(backend)?
                    .get(id.as_str())
                    .map_err(backend)?
                    .is_some())
        {
            return Err(StoreError::AlreadyExists(id.iri().clone()));
        }
        for table in [
            IDS,
            WIRE_MESSAGES,
            WIRE_AWAITING_DAEMON,
            WIRE_AWAITING_HOSTED,
        ] {
            if Self::wtx_has_table(tx, table.name())?
                && tx
                    .open_table(table)
                    .map_err(backend)?
                    .get(id.as_str())
                    .map_err(backend)?
                    .is_some()
            {
                return Err(StoreError::AlreadyExists(id.iri().clone()));
            }
        }
        for table in [
            WIRE_CLAIMED_HOSTED,
            WIRE_PEER_INBOX_ONLY,
            WIRE_PENDING_PUBLICATION,
        ] {
            if Self::wtx_has_table(tx, table.name())?
                && tx
                    .open_table(table)
                    .map_err(backend)?
                    .get(id.as_str())
                    .map_err(backend)?
                    .is_some()
            {
                return Err(StoreError::AlreadyExists(id.iri().clone()));
            }
        }
        if Self::wtx_has_table(tx, WIRE_MSG_SEQ.name())?
            && tx
                .open_table(WIRE_MSG_SEQ)
                .map_err(backend)?
                .get(id.as_str())
                .map_err(backend)?
                .is_some()
        {
            return Err(StoreError::AlreadyExists(id.iri().clone()));
        }
        for log in [WIRE_MSG_LOG, WIRE_RCPT_LOG] {
            if !Self::wtx_has_table(tx, log.name())? {
                continue;
            }
            let table = tx.open_table(log).map_err(backend)?;
            for row in table.iter().map_err(backend)? {
                let (_, value) = row.map_err(backend)?;
                let message = if log.name() == WIRE_MSG_LOG.name() {
                    wire_journal_forward_id(value.value()).ok_or_else(|| {
                        decode("Wire send enrollment found a malformed journal row")
                    })?
                } else {
                    serde_json::from_str::<DeliveryReceipt>(value.value())
                        .map_err(|err| {
                            decode(format!(
                                "Wire send enrollment found a malformed journal row: {err}"
                            ))
                        })?
                        .message_id
                        .0
                };
                if &message == id.iri() {
                    return Err(decode(
                        "Wire send enrollment found a preexisting journal reference",
                    ));
                }
            }
        }
        if Self::wtx_has_table(tx, WIRE_INBOX.name())? {
            let inbox = tx.open_table(WIRE_INBOX).map_err(backend)?;
            // The reference backend orders Inbox keys by recipient first.
            // Stream only the keys; receipt values do not establish ownership.
            for row in inbox.iter().map_err(backend)? {
                let (key, _) = row.map_err(backend)?;
                if key.value().1 == id.as_str() {
                    return Err(decode(
                        "Wire send enrollment found a preexisting Inbox receipt",
                    ));
                }
            }
        }
        Ok(())
    }

    fn check_enrolled_wire_sequence(
        tx: &redb::WriteTransaction,
        id: &MessageId,
        seq: u64,
    ) -> Result<(), StoreError> {
        let reverse = tx
            .open_table(WIRE_MSG_SEQ)
            .map_err(backend)?
            .get(id.as_str())
            .map_err(backend)?
            .map(|row| row.value());
        let forward = tx
            .open_table(WIRE_MSG_LOG)
            .map_err(backend)?
            .get(seq)
            .map_err(backend)?
            .is_some_and(|row| row.value() == id.as_str());
        let counter = tx
            .open_table(META)
            .map_err(backend)?
            .get(NEXT_WIRE_MSG_SEQ)
            .map_err(backend)?
            .map(|row| row.value());
        if seq == 0 || reverse != Some(seq) || !forward || counter != Some(seq) {
            return Err(decode("Wire send enrollment lost its sequence journal"));
        }
        Ok(())
    }
}

impl MessageStore for RedbStore {
    fn send_wire(
        &self,
        args: SendWireArgs,
    ) -> Result<(WireMessage, Vec<DeliveryReceipt>), StoreError> {
        self.send_wire_inner(args, WireSendMode::Mailbox, false, None)
            .map(|value| value.expect("ordinary send always inserts").into_send())
    }

    fn send_wire_enrolled(
        &self,
        args: SendWireArgs,
        term: &RevisionId,
        queued_at: At,
    ) -> Result<WireSendEnrollment, StoreError> {
        self.send_wire_inner(
            args,
            WireSendMode::RecoverHosted(&queued_at),
            false,
            Some(term),
        )
        .map(|value| value.expect("enrolled send always inserts"))
    }

    fn send_wire_awaiting_daemon(
        &self,
        args: SendWireArgs,
    ) -> Result<(WireMessage, Vec<DeliveryReceipt>), StoreError> {
        self.send_wire_inner(args, WireSendMode::Daemon, false, None)
            .map(|value| value.expect("ordinary send always inserts").into_send())
    }

    fn send_wire_partitioned_group(
        &self,
        args: SendWireArgs,
        selection: &WireGroupSelection,
    ) -> Result<(WireMessage, Vec<DeliveryReceipt>), StoreError> {
        self.send_wire_inner(args, WireSendMode::Partitioned(selection), false, None)
            .map(|value| value.expect("ordinary send always inserts").into_send())
    }

    fn send_wire_from_hub_checked(
        &self,
        args: SendWireArgs,
        delivery: &WireHubDelivery,
        expected_name: Option<&str>,
    ) -> Result<(WireMessage, Vec<DeliveryReceipt>), StoreError> {
        delivery.validate(&args.to)?;
        self.send_wire_inner(
            args,
            WireSendMode::Hub(delivery, expected_name),
            false,
            None,
        )
        .map(|value| value.expect("ordinary send always inserts").into_send())
    }

    fn send_wire_recover_hosted(
        &self,
        args: SendWireArgs,
        queued_at: At,
    ) -> Result<(WireMessage, Vec<DeliveryReceipt>), StoreError> {
        self.send_wire_inner(args, WireSendMode::RecoverHosted(&queued_at), false, None)
            .map(|value| value.expect("ordinary send always inserts").into_send())
    }

    fn send_wire_once_awaiting_daemon(
        &self,
        args: SendWireArgs,
    ) -> Result<Option<(WireMessage, Vec<DeliveryReceipt>)>, StoreError> {
        self.send_wire_inner(args, WireSendMode::Daemon, true, None)
            .map(|value| value.map(WireSendEnrollment::into_send))
    }

    fn list_wire_publications(&self) -> Result<Vec<MessageId>, StoreError> {
        let tx = self.db.begin_read().map_err(backend)?;
        let table = match tx.open_table(WIRE_PENDING_PUBLICATION) {
            Ok(table) => table,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
            Err(error) => return Err(backend(error)),
        };
        table
            .iter()
            .map_err(backend)?
            .map(|row| {
                let (id, _) = row.map_err(backend)?;
                Ok(MessageId(Iri::parse(id.value()).map_err(decode)?))
            })
            .collect()
    }

    fn list_wire_receipt_publications(&self) -> Result<Vec<(MessageId, u64)>, StoreError> {
        let tx = self.db.begin_read().map_err(backend)?;
        let table = match tx.open_table(WIRE_PENDING_RECEIPTS) {
            Ok(table) => table,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
            Err(error) => return Err(backend(error)),
        };
        table
            .iter()
            .map_err(backend)?
            .map(|row| {
                let (key, revision) = row.map_err(backend)?;
                Ok((
                    MessageId(Iri::parse(key.value()).map_err(decode)?),
                    revision.value(),
                ))
            })
            .collect()
    }

    fn clear_wire_receipt_publication(
        &self,
        id: &MessageId,
        revision: u64,
    ) -> Result<(), StoreError> {
        let tx = self.db.begin_write().map_err(backend)?;
        {
            let mut table = tx.open_table(WIRE_PENDING_RECEIPTS).map_err(backend)?;
            if table
                .get(id.as_str())
                .map_err(backend)?
                .is_some_and(|row| row.value() == revision)
            {
                table.remove(id.as_str()).map_err(backend)?;
            }
        }
        tx.commit().map_err(backend)
    }

    fn clear_wire_publication(&self, id: &MessageId) -> Result<(), StoreError> {
        let tx = self.db.begin_write().map_err(backend)?;
        tx.open_table(WIRE_PENDING_PUBLICATION)
            .map_err(backend)?
            .remove(id.as_str())
            .map_err(backend)?;
        tx.commit().map_err(backend)
    }

    fn mark_wire_awaiting_daemon(
        &self,
        message_id: &MessageId,
        queued_at: At,
    ) -> Result<(), StoreError> {
        let tx = self.db.begin_write().map_err(backend)?;
        let id = message_id.as_str();
        if (Self::wtx_has_table(&tx, WIRE_AWAITING_HOSTED.name())?
            && tx
                .open_table(WIRE_AWAITING_HOSTED)
                .map_err(backend)?
                .get(id)
                .map_err(backend)?
                .is_some())
            || (Self::wtx_has_table(&tx, WIRE_CLAIMED_HOSTED.name())?
                && tx
                    .open_table(WIRE_CLAIMED_HOSTED)
                    .map_err(backend)?
                    .get(id)
                    .map_err(backend)?
                    .is_some())
            || Self::wire_peer_inbox_only_in(&tx, id)?
        {
            return Ok(());
        }
        {
            let mut markers = tx.open_table(WIRE_AWAITING_DAEMON).map_err(backend)?;
            if markers.get(message_id.as_str()).map_err(backend)?.is_none() {
                let at = serde_json::to_string(&queued_at).map_err(backend)?;
                markers
                    .insert(message_id.as_str(), at.as_str())
                    .map_err(backend)?;
            }
        }
        tx.commit().map_err(backend)
    }

    fn list_wire_awaiting_daemon(&self) -> Result<Vec<(MessageId, At)>, StoreError> {
        Ok(self
            .list_wire_delivery_admissions()?
            .into_iter()
            .map(|row| (row.message_id, row.queued_at))
            .collect())
    }

    fn change_wire_group_admission(
        &self,
        id: &MessageId,
        change: WireGroupChange<'_>,
    ) -> Result<bool, StoreError> {
        let tx = self.db.begin_write().map_err(backend)?;
        if let WireGroupChange::Claim(receipt, _)
        | WireGroupChange::RecheckClaim(receipt, _)
        | WireGroupChange::RestoreZero(receipt) = change
            && (&receipt.message_id != id || !Self::has_exact_pending_wire_receipt(&tx, receipt)?)
        {
            return Ok(false);
        }
        if let WireGroupChange::Claim(_, Some(runtime))
        | WireGroupChange::RecheckClaim(_, runtime) = change
        {
            let head = if Self::wtx_has_table(&tx, STATE_KEYS.name())? {
                self.authority_state_in(&tx, &runtime.slug)?
                    .map(|entry| entry.head_revision)
            } else {
                None
            };
            if head != runtime.head_revision {
                return Ok(false);
            }
        }
        {
            let mut table = tx.open_table(WIRE_AWAITING_DAEMON).map_err(backend)?;
            let current = table
                .get(id.as_str())
                .map_err(backend)?
                .map(|row| serde_json::from_str(row.value()).map_err(decode))
                .transpose()?;
            let Some(next) = DaemonMarker::change(current, change) else {
                return Ok(false);
            };
            // Keep closed partitions until prune. Absence permits a fresh inbound offer.
            let json = serde_json::to_string(&next).map_err(backend)?;
            table.insert(id.as_str(), json.as_str()).map_err(backend)?;
        }
        tx.commit().map_err(backend)?;
        Ok(true)
    }

    fn list_wire_delivery_admissions(&self) -> Result<Vec<WireDeliveryAdmission>, StoreError> {
        let tx = self.db.begin_read().map_err(backend)?;
        let mut out = Vec::new();
        for (definition, hosted_only) in
            [(WIRE_AWAITING_DAEMON, false), (WIRE_AWAITING_HOSTED, true)]
        {
            let table = match tx.open_table(definition) {
                Ok(table) => table,
                Err(redb::TableError::TableDoesNotExist(_)) => continue,
                Err(e) => return Err(backend(e)),
            };
            for row in table.iter().map_err(backend)? {
                let (k, v) = row.map_err(backend)?;
                if Self::hub_local(&tx, k.value())? == Some(false) {
                    continue;
                }
                let iri = Iri::parse(k.value()).map_err(decode)?;
                let (queued_at, hosted, group) = if hosted_only {
                    let proof: HostedDeliveryAdmission =
                        serde_json::from_str(v.value()).map_err(decode)?;
                    (proof.queued_at.clone(), Some(proof), None)
                } else {
                    let (at, group) = serde_json::from_str::<DaemonMarker>(v.value())
                        .map_err(decode)?
                        .into_admission();
                    (at, None, group)
                };
                if group.as_ref().is_some_and(|g| g.exhausted()) {
                    continue;
                }
                out.push(WireDeliveryAdmission {
                    message_id: MessageId(iri),
                    queued_at,
                    hosted,
                    group,
                });
            }
        }
        out.sort_by(|a, b| a.message_id.cmp(&b.message_id));
        Ok(out)
    }

    fn wire_unattempted_delivery_proofs(
        &self,
        messages: &[&MessageId],
    ) -> Result<Vec<DeliveryReceipt>, StoreError> {
        let tx = self.db.begin_read().map_err(backend)?;
        let guards = match tx.open_table(WIRE_AWAITING_HOSTED) {
            Ok(table) => table,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
            Err(error) => return Err(backend(error)),
        };
        let inbox_only = match tx.open_table(WIRE_PEER_INBOX_ONLY) {
            Ok(table) => Some(table),
            Err(redb::TableError::TableDoesNotExist(_)) => None,
            Err(error) => return Err(backend(error)),
        };
        let queue_guards = match tx.open_table(WIRE_QUEUE_GUARD) {
            Ok(table) => Some(table),
            Err(redb::TableError::TableDoesNotExist(_)) => None,
            Err(error) => return Err(backend(error)),
        };
        let inbox = tx.open_table(WIRE_INBOX).map_err(backend)?;
        let mut proved = BTreeMap::new();
        for id in messages {
            if Self::hub_local(&tx, id.as_str())? == Some(true) {
                continue;
            }
            if let Some(markers) = &inbox_only
                && markers.get(id.as_str()).map_err(backend)?.is_some()
            {
                continue;
            }
            let Some(row) = guards.get(id.as_str()).map_err(backend)? else {
                continue;
            };
            let proof: HostedDeliveryAdmission =
                serde_json::from_str(row.value()).map_err(decode)?;
            let key = (proof.recipient_id.as_str(), id.as_str());
            if let Some(queue_guards) = &queue_guards
                && queue_guards.get(key).map_err(backend)?.is_some()
            {
                continue;
            }
            let Some(row) = inbox.get(key).map_err(backend)? else {
                continue;
            };
            let receipt: DeliveryReceipt = serde_json::from_str(row.value()).map_err(decode)?;
            if proof.matches(&receipt) && receipt.is_unattempted() {
                proved.insert(id.as_str(), receipt);
            }
        }

        if !proved.is_empty() {
            for row in inbox.iter().map_err(backend)? {
                let (key, value) = row.map_err(backend)?;
                let (recipient_id, message_id) = key.value();
                let Some(proof) = proved.get(message_id) else {
                    continue;
                };
                if proof.recipient_id.as_str() == recipient_id {
                    continue;
                }
                let receipt: DeliveryReceipt =
                    serde_json::from_str(value.value()).map_err(decode)?;
                if receipt.competes_with_direct_proof(proof)
                    && (!receipt.is_unattempted()
                        || if let Some(queue_guards) = &queue_guards {
                            queue_guards.get(key.value()).map_err(backend)?.is_some()
                        } else {
                            false
                        })
                {
                    proved.remove(message_id);
                    if proved.is_empty() {
                        break;
                    }
                }
            }
        }
        Ok(messages
            .iter()
            .filter_map(|id| proved.get(id.as_str()).cloned())
            .collect())
    }

    fn wire_guarded_delivery_messages(
        &self,
        messages: &[&MessageId],
    ) -> Result<BTreeSet<MessageId>, StoreError> {
        let tx = self.db.begin_read().map_err(backend)?;
        let waiting = match tx.open_table(WIRE_AWAITING_HOSTED) {
            Ok(table) => Some(table),
            Err(redb::TableError::TableDoesNotExist(_)) => None,
            Err(error) => return Err(backend(error)),
        };
        let claimed = match tx.open_table(WIRE_CLAIMED_HOSTED) {
            Ok(table) => Some(table),
            Err(redb::TableError::TableDoesNotExist(_)) => None,
            Err(error) => return Err(backend(error)),
        };
        let mut guarded = BTreeSet::new();
        for id in messages {
            if let Some(table) = &waiting
                && table.get(id.as_str()).map_err(backend)?.is_some()
            {
                guarded.insert((*id).clone());
            } else if let Some(table) = &claimed
                && table.get(id.as_str()).map_err(backend)?.is_some()
            {
                guarded.insert((*id).clone());
            }
        }
        Ok(guarded)
    }

    fn wire_peer_inbox_only_messages(
        &self,
        messages: &[&MessageId],
    ) -> Result<BTreeSet<MessageId>, StoreError> {
        let tx = self.db.begin_read().map_err(backend)?;
        let markers = match tx.open_table(WIRE_PEER_INBOX_ONLY) {
            Ok(table) => table,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(BTreeSet::new()),
            Err(error) => return Err(backend(error)),
        };
        let mut inbox_only = BTreeSet::new();
        for id in messages {
            if markers.get(id.as_str()).map_err(backend)?.is_some() {
                inbox_only.insert((*id).clone());
            }
        }
        Ok(inbox_only)
    }

    fn arm_wire_queue_guard(
        &self,
        receipt: &DeliveryReceipt,
        allow_format_raise: bool,
    ) -> Result<WireQueueGuardArm, StoreError> {
        let tx = self.db.begin_write().map_err(backend)?;
        if !Self::has_exact_pending_wire_receipt(&tx, receipt)? {
            return Ok(WireQueueGuardArm::ReceiptChanged);
        }
        let key = (receipt.recipient_id.as_str(), receipt.message_id.as_str());
        if Self::wire_queue_guarded_in(&tx, key)? {
            return Ok(WireQueueGuardArm::AlreadyGuarded);
        }
        let version = tx
            .open_table(META)
            .map_err(backend)?
            .get(FORMAT_KEY)
            .map_err(backend)?
            .map(|value| value.value());
        check_format(version)?;
        if !allow_format_raise && version < Some(FORMAT_WITH_WIRE_QUEUE_GUARD) {
            return Ok(WireQueueGuardArm::Inactive);
        }
        raise_format(&tx, FORMAT_WITH_WIRE_QUEUE_GUARD)?;
        tx.open_table(WIRE_QUEUE_GUARD)
            .map_err(backend)?
            .insert(key, ())
            .map_err(backend)?;
        tx.commit().map_err(backend)?;
        Ok(WireQueueGuardArm::Armed)
    }

    fn wire_queue_guarded(&self, receipt: &DeliveryReceipt) -> Result<bool, StoreError> {
        let tx = self.db.begin_read().map_err(backend)?;
        let table = match tx.open_table(WIRE_QUEUE_GUARD) {
            Ok(table) => table,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(false),
            Err(error) => return Err(backend(error)),
        };
        let key = (receipt.recipient_id.as_str(), receipt.message_id.as_str());
        Ok(table.get(key).map_err(backend)?.is_some())
    }

    fn wire_queue_guarded_receipts(
        &self,
        receipts: &[DeliveryReceipt],
    ) -> Result<BTreeSet<(Iri, MessageId)>, StoreError> {
        fl_core::store::check_wire_queue_guard_batch(receipts.len())?;
        if receipts.is_empty() {
            return Ok(BTreeSet::new());
        }
        let tx = self.db.begin_read().map_err(backend)?;
        let table = match tx.open_table(WIRE_QUEUE_GUARD) {
            Ok(table) => table,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(BTreeSet::new()),
            Err(error) => return Err(backend(error)),
        };
        let mut guarded = BTreeSet::new();
        for receipt in receipts {
            let key = (receipt.recipient_id.as_str(), receipt.message_id.as_str());
            if table.get(key).map_err(backend)?.is_some() {
                guarded.insert((receipt.recipient_id.clone(), receipt.message_id.clone()));
            }
        }
        Ok(guarded)
    }

    fn wire_queue_guard_evidence(
        &self,
        query: &WireQueueGuardQuery,
    ) -> Result<Vec<WireQueueGuardEvidence>, StoreError> {
        let tx = self.db.begin_read().map_err(backend)?;
        let guards = match tx.open_table(WIRE_QUEUE_GUARD) {
            Ok(table) => table,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
            Err(error) => return Err(backend(error)),
        };
        if guards.is_empty().map_err(backend)? {
            return Ok(Vec::new());
        }
        let version = tx
            .open_table(META)
            .map_err(backend)?
            .get(FORMAT_KEY)
            .map_err(backend)?
            .map(|value| value.value());
        if version < Some(FORMAT_WITH_WIRE_QUEUE_GUARD) {
            return Err(decode(
                "Wire queue guards are present below their Store format",
            ));
        }
        let inbox = tx.open_table(WIRE_INBOX).map_err(backend)?;
        let sequences = tx.open_table(WIRE_MSG_SEQ).map_err(backend)?;
        match query {
            WireQueueGuardQuery::Pending => {
                guarded_wire_heads(&guards, &inbox, &sequences, WireQueueGuardHeads::default())
            }
            WireQueueGuardQuery::Exact {
                recipient_id,
                message_id,
            } => {
                let key = (recipient_id.as_str(), message_id.as_str());
                Ok(if guards.get(key).map_err(backend)?.is_some() {
                    vec![WireQueueGuardEvidence::from_exact_inbox(
                        read_guarded_wire_receipt(&inbox, key.0, key.1)?,
                        key.0,
                        key.1,
                        sequences
                            .get(key.1)
                            .map_err(backend)?
                            .map(|row| row.value()),
                    )?]
                } else {
                    Vec::new()
                })
            }
        }
    }

    fn wire_queue_retention(
        &self,
        op: &WireQueueRetentionOp,
    ) -> Result<WireQueueRetentionResult, StoreError> {
        let tx = self.db.begin_write().map_err(backend)?;
        let (original, active_format) = Self::wire_retention_in(&tx)?;
        let mut state = original.clone();
        let result = WireQueueRetentionState::apply(
            &mut state,
            active_format,
            op,
            |pin| Self::retained_wire_receipt(&tx, pin),
            |selection| Self::retention_wire_heads(&tx, selection),
        )?;
        if let Some(state) = state.filter(|state| original.as_ref() != Some(state)) {
            let json = serde_json::to_string(&state).map_err(backend)?;
            tx.open_table(WIRE_QUEUE_RETENTION)
                .map_err(backend)?
                .insert(WIRE_QUEUE_RETENTION_STATE, json.as_str())
                .map_err(backend)?;
            tx.commit().map_err(backend)?;
        }
        Ok(result)
    }

    fn clear_wire_queue_guard_after_no_spawn(
        &self,
        receipt: &DeliveryReceipt,
    ) -> Result<bool, StoreError> {
        let tx = self.db.begin_write().map_err(backend)?;
        if !Self::has_exact_pending_wire_receipt(&tx, receipt)?
            || !Self::wtx_has_table(&tx, WIRE_QUEUE_GUARD.name())?
        {
            return Ok(false);
        }
        let key = (receipt.recipient_id.as_str(), receipt.message_id.as_str());
        let removed = tx
            .open_table(WIRE_QUEUE_GUARD)
            .map_err(backend)?
            .remove(key)
            .map_err(backend)?
            .is_some();
        if removed {
            tx.commit().map_err(backend)?;
        }
        Ok(removed)
    }

    fn claim_wire_delivery_with_guard(
        &self,
        receipt: &DeliveryReceipt,
        runtime: Option<&WireDeliveryRuntime>,
        guard: WireDeliveryClaimGuard,
    ) -> Result<WireDeliveryClaim, StoreError> {
        self.claim_wire_delivery_with_dependency(receipt, runtime, guard, None)
    }

    fn claim_wire_delivery_after_ack(
        &self,
        selected: &WireMessage,
        receipt: &DeliveryReceipt,
        runtime: &WireDeliveryRuntime,
        admission: &WireQueueTailAdmission,
    ) -> Result<WireQueueTailClaim, StoreError> {
        self.claim_wire_delivery_with_dependency(
            receipt,
            Some(runtime),
            WireDeliveryClaimGuard::AwaitingDaemon,
            Some((selected, admission)),
        )
        .map(Into::into)
    }

    fn clear_wire_awaiting_daemon(&self, message_id: &MessageId) -> Result<(), StoreError> {
        let tx = self.db.begin_write().map_err(backend)?;
        if Self::remove_wire_delivery_markers(&tx, message_id)? {
            tx.commit().map_err(backend)?;
        }
        Ok(())
    }

    fn get_wire_message(&self, id: &MessageId) -> Result<Option<WireMessage>, StoreError> {
        let tx = self.db.begin_read().map_err(backend)?;
        let table = match tx.open_table(WIRE_MESSAGES) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(None),
            Err(e) => return Err(backend(e)),
        };
        match table.get(id.as_str()).map_err(backend)? {
            Some(g) => Ok(Some(serde_json::from_str(g.value()).map_err(decode)?)),
            None => Ok(None),
        }
    }

    fn list_wire_inbox(&self, filter: &WireFilter) -> Result<Vec<WireInboxItem>, StoreError> {
        let tx = self.db.begin_read().map_err(backend)?;
        let inbox = match tx.open_table(WIRE_INBOX) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
            Err(e) => return Err(backend(e)),
        };
        let messages = match tx.open_table(WIRE_MESSAGES) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
            Err(e) => return Err(backend(e)),
        };

        let candidates = match &filter.recipient {
            Some(q) => Some(self.recipient_candidates_in_rtx(&tx, q)?),
            None => None,
        };

        let mut items = Vec::new();
        for row in inbox.iter().map_err(backend)? {
            let (_, v) = row.map_err(backend)?;
            let rcpt: DeliveryReceipt = serde_json::from_str(v.value()).map_err(decode)?;
            if let (Some(q), Some((aid, nk))) = (&filter.recipient, &candidates) {
                let rcpt_resolved = self.resolve_iri_in_rtx(&tx, &rcpt.recipient_id)?;
                if !Self::receipt_matches_candidates(
                    &rcpt,
                    &rcpt_resolved,
                    aid.as_ref(),
                    nk.as_deref(),
                    q,
                ) {
                    continue;
                }
            }
            if filter.unread_only
                && matches!(rcpt.status, DeliveryStatus::Acked | DeliveryStatus::Expired)
            {
                continue;
            }
            let Some(msg_guard) = messages.get(rcpt.message_id.as_str()).map_err(backend)? else {
                continue;
            };
            let msg: WireMessage = serde_json::from_str(msg_guard.value()).map_err(decode)?;
            if let Some(ref tid) = filter.thread_id
                && &msg.thread_id != tid
            {
                continue;
            }
            if let Some(ref cid) = filter.correlation_id
                && msg.correlation_id.as_ref() != Some(cid)
            {
                continue;
            }
            items.push(WireInboxItem {
                message: msg,
                receipt: rcpt,
            });
        }

        items.sort_by(|a, b| {
            (&a.message.id, &a.receipt.recipient_id).cmp(&(&b.message.id, &b.receipt.recipient_id))
        });
        if let Some(limit) = filter.limit
            && items.len() > limit
        {
            items.truncate(limit);
        }
        Ok(items)
    }

    fn list_wire_thread(&self, thread_id: &ThreadId) -> Result<Vec<WireMessage>, StoreError> {
        let tx = self.db.begin_read().map_err(backend)?;
        let threads = match tx.open_table(WIRE_THREADS) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
            Err(e) => return Err(backend(e)),
        };
        let messages = match tx.open_table(WIRE_MESSAGES) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
            Err(e) => return Err(backend(e)),
        };

        let mut out = Vec::new();
        for row in threads.range((thread_id.as_str(), "")..).map_err(backend)? {
            let (k, _) = row.map_err(backend)?;
            let (tid, mid) = k.value();
            if tid != thread_id.as_str() {
                break;
            }
            if let Some(g) = messages.get(mid).map_err(backend)? {
                let msg: WireMessage = serde_json::from_str(g.value()).map_err(decode)?;
                out.push(msg);
            }
        }
        out.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(out)
    }

    fn list_wire_replies(
        &self,
        correlation_id: &MessageId,
    ) -> Result<Vec<WireMessage>, StoreError> {
        let tx = self.db.begin_read().map_err(backend)?;
        let replies = match tx.open_table(WIRE_REPLIES) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
            Err(e) => return Err(backend(e)),
        };
        let messages = match tx.open_table(WIRE_MESSAGES) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
            Err(e) => return Err(backend(e)),
        };

        let mut out = Vec::new();
        for row in replies
            .range((correlation_id.as_str(), "")..)
            .map_err(backend)?
        {
            let (k, _) = row.map_err(backend)?;
            let (cid, mid) = k.value();
            if cid != correlation_id.as_str() {
                break;
            }
            if let Some(g) = messages.get(mid).map_err(backend)? {
                let msg: WireMessage = serde_json::from_str(g.value()).map_err(decode)?;
                out.push(msg);
            }
        }
        out.sort_by(|a, b| a.id.cmp(&b.id));
        Ok(out)
    }

    fn list_wire_receipts(
        &self,
        message_id: &MessageId,
    ) -> Result<Vec<DeliveryReceipt>, StoreError> {
        let tx = self.db.begin_read().map_err(backend)?;
        let messages = match tx.open_table(WIRE_MESSAGES) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => {
                return Err(StoreError::MessageNotFound(message_id.clone()));
            }
            Err(e) => return Err(backend(e)),
        };
        if messages
            .get(message_id.as_str())
            .map_err(backend)?
            .is_none()
        {
            return Err(StoreError::MessageNotFound(message_id.clone()));
        }
        let inbox = match tx.open_table(WIRE_INBOX) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
            Err(e) => return Err(backend(e)),
        };
        let mut out = Vec::new();
        for row in inbox.iter().map_err(backend)? {
            let (k, v) = row.map_err(backend)?;
            let (_, mid) = k.value();
            if mid == message_id.as_str() {
                let rcpt: DeliveryReceipt = serde_json::from_str(v.value()).map_err(decode)?;
                out.push(rcpt);
            }
        }
        out.sort_by(|a, b| a.recipient_id.cmp(&b.recipient_id));
        Ok(out)
    }

    fn update_wire_receipt(
        &self,
        message_id: &MessageId,
        recipient: &str,
        status: DeliveryStatus,
        increment_attempts: bool,
        at: At,
    ) -> Result<Option<DeliveryReceipt>, StoreError> {
        let tx = self.db.begin_write().map_err(backend)?;
        raise_format(&tx, FORMAT_WITH_WIRE)?;

        let msg_exists = tx
            .open_table(WIRE_MESSAGES)
            .map_err(backend)?
            .get(message_id.as_str())
            .map_err(backend)?
            .is_some();
        if !msg_exists {
            return Err(StoreError::MessageNotFound(message_id.clone()));
        }

        let (aid, nk) = self.recipient_candidates_in_wtx(&tx, recipient)?;
        let mut matched: Option<(String, DeliveryReceipt)> = None;
        {
            let inbox = tx.open_table(WIRE_INBOX).map_err(backend)?;
            let mut candidates_raw = Vec::new();
            for row in inbox.iter().map_err(backend)? {
                let (k, v) = row.map_err(backend)?;
                let (rec_id_str, mid_str) = k.value();
                if mid_str == message_id.as_str() {
                    let rcpt: DeliveryReceipt = serde_json::from_str(v.value()).map_err(decode)?;
                    candidates_raw.push((rec_id_str.to_owned(), rcpt));
                }
            }
            drop(inbox);
            for (rec_key, rcpt) in candidates_raw {
                let rcpt_resolved = self.resolve_iri_in_wtx(&tx, &rcpt.recipient_id)?;
                if Self::receipt_matches_candidates(
                    &rcpt,
                    &rcpt_resolved,
                    aid.as_ref(),
                    nk.as_deref(),
                    recipient,
                ) {
                    matched = Some((rec_key, rcpt));
                    break;
                }
            }
        }

        let Some((rec_key, existing)) = matched else {
            return Ok(None);
        };

        let merged = existing.with_status_update(status, increment_attempts, at);
        put_wire_receipt_in(&tx, (rec_key.as_str(), message_id.as_str()), &merged)?;
        tx.commit().map_err(backend)?;
        Ok(Some(merged))
    }

    fn update_wire_receipt_for_recipient_id(
        &self,
        message_id: &MessageId,
        recipient_id: &Iri,
        status: DeliveryStatus,
        increment_attempts: bool,
        at: At,
    ) -> Result<Option<DeliveryReceipt>, StoreError> {
        let tx = self.db.begin_write().map_err(backend)?;
        let msg_exists = Self::wtx_has_table(&tx, WIRE_MESSAGES.name())?
            && tx
                .open_table(WIRE_MESSAGES)
                .map_err(backend)?
                .get(message_id.as_str())
                .map_err(backend)?
                .is_some();
        if !msg_exists {
            return Err(StoreError::MessageNotFound(message_id.clone()));
        }
        if !Self::wtx_has_table(&tx, WIRE_INBOX.name())? {
            return Ok(None);
        }
        let key = (recipient_id.as_str(), message_id.as_str());
        let existing = {
            let inbox = tx.open_table(WIRE_INBOX).map_err(backend)?;
            let Some(row) = inbox.get(key).map_err(backend)? else {
                return Ok(None);
            };
            let existing: DeliveryReceipt = serde_json::from_str(row.value()).map_err(decode)?;
            existing
        };
        if &existing.recipient_id != recipient_id || &existing.message_id != message_id {
            return Err(decode("Wire receipt does not match its Inbox key"));
        }
        let merged = existing.with_status_update(status, increment_attempts, at);
        raise_format(&tx, FORMAT_WITH_WIRE)?;
        put_wire_receipt_in(&tx, key, &merged)?;
        tx.commit().map_err(backend)?;
        Ok(Some(merged))
    }

    fn claim_wire_group_deliveries(
        &self,
        message: &WireMessage,
        offered: &[DeliveryReceipt],
        at: &At,
    ) -> Result<Vec<DeliveryReceipt>, StoreError> {
        let tx = self.db.begin_write().map_err(backend)?;
        if !Self::wtx_has_table(&tx, WIRE_MESSAGES.name())?
            || !Self::wtx_has_table(&tx, WIRE_INBOX.name())?
        {
            return Ok(Vec::new());
        }
        let message_id = message.id.as_str();
        {
            let messages = tx.open_table(WIRE_MESSAGES).map_err(backend)?;
            let Some(row) = messages.get(message_id).map_err(backend)? else {
                return Ok(Vec::new());
            };
            let saved: WireMessage = serde_json::from_str(row.value()).map_err(decode)?;
            if saved != *message {
                return Ok(Vec::new());
            }
        }
        let mut receipts = Vec::new();
        {
            let inbox = tx.open_table(WIRE_INBOX).map_err(backend)?;
            for row in inbox.iter().map_err(backend)? {
                let (key, value) = row.map_err(backend)?;
                let (recipient, id) = key.value();
                if id == message_id {
                    let receipt: DeliveryReceipt =
                        serde_json::from_str(value.value()).map_err(decode)?;
                    if receipt.recipient_id.as_str() != recipient
                        || receipt.message_id != message.id
                    {
                        return Err(decode("Wire receipt does not match its Inbox key"));
                    }
                    receipts.push(receipt);
                }
            }
        }
        let mut claimed = Vec::new();
        for offer in group_offer_receipts(message, &receipts, offered, at) {
            let receipt = offer.with_status_update(DeliveryStatus::Pending, true, at.clone());
            put_wire_receipt_in(&tx, (receipt.recipient_id.as_str(), message_id), &receipt)?;
            claimed.push(receipt);
        }
        if !claimed.is_empty() {
            tx.commit().map_err(backend)?;
        }
        Ok(claimed)
    }

    fn wire_messages_after(&self, after_seq: u64) -> Result<Vec<(u64, WireMessage)>, StoreError> {
        let tx = self.db.begin_read().map_err(backend)?;
        let log = match tx.open_table(WIRE_MSG_LOG) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
            Err(e) => return Err(backend(e)),
        };
        let messages = match tx.open_table(WIRE_MESSAGES) {
            Ok(t) => t,
            Err(redb::TableError::TableDoesNotExist(_)) => return Ok(Vec::new()),
            Err(e) => return Err(backend(e)),
        };
        let mut out = Vec::new();
        for row in log
            .range((
                std::ops::Bound::Excluded(after_seq),
                std::ops::Bound::Unbounded,
            ))
            .map_err(backend)?
        {
            let (k, v) = row.map_err(backend)?;
            if let Some(msg_guard) = messages.get(v.value()).map_err(backend)? {
                let msg: WireMessage = serde_json::from_str(msg_guard.value()).map_err(decode)?;
                out.push((k.value(), msg));
            }
        }
        Ok(out)
    }

    fn wire_receipts_after(
        &self,
        after_seq: u64,
    ) -> Result<Vec<(u64, DeliveryReceipt)>, StoreError> {
        self.read_wire_receipt_rows(after_seq, |rows, _| Ok(rows))
    }

    fn wire_receipt_snapshot_after(
        &self,
        after_seq: u64,
    ) -> Result<WireReceiptSnapshot, StoreError> {
        self.read_wire_receipt_rows(after_seq, |rows, messages| {
            WireReceiptSnapshot::capture(rows, |id| {
                let value = messages
                    .get(id.as_str())
                    .map_err(backend)?
                    .ok_or_else(|| StoreError::MessageNotFound(id.clone()))?;
                let message: WireMessage = serde_json::from_str(value.value()).map_err(decode)?;
                Ok(message.to.is_tree())
            })
        })
    }

    fn import_wire_batch(
        &self,
        messages: &[WireMessage],
        receipts: &[DeliveryReceipt],
    ) -> Result<WireImportReport, StoreError> {
        self.import_wire_batch_with_delivery(messages, receipts, None, &BTreeSet::new())
    }

    fn import_wire_batch_with_delivery(
        &self,
        messages: &[WireMessage],
        receipts: &[DeliveryReceipt],
        queued_at: Option<At>,
        proved: &BTreeSet<MessageId>,
    ) -> Result<WireImportReport, StoreError> {
        if messages.is_empty() && receipts.is_empty() {
            return Ok(WireImportReport::default());
        }
        let mut batch = WireImportBatch::default();
        let mut hosted_candidates = Vec::new();
        let tx = self.db.begin_write().map_err(backend)?;
        raise_format(&tx, FORMAT_WITH_WIRE)?;
        let all_agents = self.all_agents_in_wtx(&tx)?;
        let areas = self.all_areas_in_wtx(&tx)?;

        for msg in messages {
            // Each message stands or falls alone: a skip writes nothing for it.
            if let Err(e) = msg.validate() {
                batch.reject_message(msg, WireImportRejectReason::InvalidMessage, e.to_string());
                continue;
            }
            let existing: Option<WireMessage> = {
                let t = tx.open_table(WIRE_MESSAGES).map_err(backend)?;
                match t.get(msg.id.as_str()).map_err(backend)? {
                    Some(g) => Some(serde_json::from_str(g.value()).map_err(decode)?),
                    None => None,
                }
            };
            if let Some(ex) = existing {
                if &ex != msg {
                    batch.reject_message(
                        msg,
                        WireImportRejectReason::TamperedMessage,
                        "imported wire message differs from stored copy",
                    );
                }
                continue;
            }
            match self.index_message_id_in(&tx, msg.id.iri()) {
                Ok(()) => {}
                Err(e @ StoreError::WrongKind { .. }) => {
                    batch.reject_message(msg, WireImportRejectReason::IdCollision, e.to_string());
                    continue;
                }
                Err(e) => return Err(e),
            }
            self.append_wire_message_in(&tx, msg, false)?;
            batch.record_new_message(msg);

            // Peer group membership comes from the sender's receipt journal,
            // which may arrive in a later batch. Never mint local alternatives.
            if queued_at.is_some() && msg.to.is_legacy_group() {
                continue;
            }
            let resolved = resolve_recipients(
                &msg.to,
                msg.sender_id.as_ref(),
                &msg.sender_name,
                &all_agents,
                &areas,
            );
            for (rec_id, rec_name) in resolved {
                let in_incoming = receipts.iter().any(|r| {
                    r.message_id == msg.id
                        && (r.recipient_id == rec_id || r.recipient_name == rec_name)
                });
                let already_in_inbox = tx
                    .open_table(WIRE_INBOX)
                    .map_err(backend)?
                    .get((rec_id.as_str(), msg.id.as_str()))
                    .map_err(backend)?
                    .is_some();
                if queued_at.is_some()
                    && proved.contains(&msg.id)
                    && !already_in_inbox
                    && let Some((recipient, recipient_name)) =
                        wire_import_hosted_recipient(msg, &rec_id, &rec_name, receipts, &all_agents)
                    && (recipient == rec_id
                        || tx
                            .open_table(WIRE_INBOX)
                            .map_err(backend)?
                            .get((recipient.as_str(), msg.id.as_str()))
                            .map_err(backend)?
                            .is_none())
                {
                    hosted_candidates.push((msg.id.clone(), recipient, recipient_name));
                }
                if !in_incoming && !already_in_inbox {
                    let rcpt = DeliveryReceipt {
                        message_id: msg.id.clone(),
                        recipient_id: rec_id.clone(),
                        recipient_name: rec_name,
                        status: DeliveryStatus::Pending,
                        attempts: 0,
                        updated_at: msg.created_at.clone(),
                        acked_at: None,
                    };
                    let json = serde_json::to_string(&rcpt).map_err(backend)?;
                    tx.open_table(WIRE_INBOX)
                        .map_err(backend)?
                        .insert((rec_id.as_str(), msg.id.as_str()), json.as_str())
                        .map_err(backend)?;
                    self.append_wire_receipt_in(&tx, &rcpt)?;
                }
            }
        }

        for rcpt in receipts {
            if !batch.accepts_receipt(rcpt, || {
                let table = tx.open_table(WIRE_MESSAGES).map_err(backend)?;
                table
                    .get(rcpt.message_id.as_str())
                    .map_err(backend)?
                    .map(|row| serde_json::from_str(row.value()).map_err(decode))
                    .transpose()
            })? {
                continue;
            }
            let mut inbox = tx.open_table(WIRE_INBOX).map_err(backend)?;
            let key = (rcpt.recipient_id.as_str(), rcpt.message_id.as_str());
            let previous = inbox
                .get(key)
                .map_err(backend)?
                .map(|row| serde_json::from_str(row.value()).map_err(decode))
                .transpose()?;
            if let Some(merged) = batch.merge_receipt(previous, rcpt) {
                let json = serde_json::to_string(&merged).map_err(backend)?;
                inbox.insert(key, json.as_str()).map_err(backend)?;
                self.append_wire_receipt_in(&tx, &merged)?;
            }
        }

        let mut report = batch.finish();
        if let Some(queued_at) = queued_at {
            for (id, recipient, name) in hosted_candidates {
                let inbox = tx.open_table(WIRE_INBOX).map_err(backend)?;
                let receipt = inbox
                    .get((recipient.as_str(), id.as_str()))
                    .map_err(backend)?
                    .map(|row| serde_json::from_str(row.value()).map_err(decode))
                    .transpose()?;
                if report.admit_hosted_delivery(&id, &recipient, &name, receipt) {
                    let proof = HostedDeliveryAdmission {
                        recipient_id: recipient,
                        recipient_name: name,
                        queued_at: queued_at.clone(),
                        allow_external: false,
                    };
                    let json = serde_json::to_string(&proof).map_err(backend)?;
                    tx.open_table(WIRE_AWAITING_HOSTED)
                        .map_err(backend)?
                        .insert(id.as_str(), json.as_str())
                        .map_err(backend)?;
                }
            }
            for id in fl_core::ferrowire::unproved_peer_direct_imports(messages, &report) {
                tx.open_table(WIRE_PEER_INBOX_ONLY)
                    .map_err(backend)?
                    .insert(id.as_str(), ())
                    .map_err(backend)?;
            }
        }
        tx.commit().map_err(backend)?;
        Ok(report)
    }

    fn prune_wire(&self, before: At) -> Result<usize, StoreError> {
        let tx = self.db.begin_write().map_err(backend)?;
        let mut protected = match Self::wire_retention_in(&tx)?.0 {
            Some(state) => state.protected_messages(|pin| Self::retained_wire_receipt(&tx, pin))?,
            None => BTreeSet::new(),
        };
        if !Self::wtx_has_table(&tx, WIRE_MESSAGES.name())? {
            return Ok(0);
        }
        raise_format(&tx, FORMAT_WITH_WIRE)?;

        let all_messages: Vec<WireMessage> = {
            let t = tx.open_table(WIRE_MESSAGES).map_err(backend)?;
            let mut out = Vec::new();
            for row in t.iter().map_err(backend)? {
                let (_, v) = row.map_err(backend)?;
                out.push(serde_json::from_str(v.value()).map_err(decode)?);
            }
            out
        };

        let all_receipts: Vec<DeliveryReceipt> = if Self::wtx_has_table(&tx, WIRE_INBOX.name())? {
            let t = tx.open_table(WIRE_INBOX).map_err(backend)?;
            let mut out = Vec::new();
            for row in t.iter().map_err(backend)? {
                let (_, v) = row.map_err(backend)?;
                out.push(serde_json::from_str(v.value()).map_err(decode)?);
            }
            out
        } else {
            Vec::new()
        };

        if Self::wtx_has_table(&tx, WIRE_PENDING_PUBLICATION.name())? {
            for row in tx
                .open_table(WIRE_PENDING_PUBLICATION)
                .map_err(backend)?
                .iter()
                .map_err(backend)?
            {
                protected.insert(MessageId(
                    Iri::parse(row.map_err(backend)?.0.value()).map_err(decode)?,
                ));
            }
        }
        if Self::wtx_has_table(&tx, WIRE_PENDING_RECEIPTS.name())? {
            for row in tx
                .open_table(WIRE_PENDING_RECEIPTS)
                .map_err(backend)?
                .iter()
                .map_err(backend)?
            {
                protected.insert(MessageId(
                    Iri::parse(row.map_err(backend)?.0.value()).map_err(decode)?,
                ));
            }
        }
        let to_prune: Vec<WireMessage> = all_messages
            .into_iter()
            .filter(|msg| !protected.contains(&msg.id))
            .filter(|msg| fl_core::ferrowire::wire_message_prune_eligible(msg, &before))
            .filter(|msg| {
                all_receipts
                    .iter()
                    .filter(|r| r.message_id == msg.id)
                    .all(|r| matches!(r.status, DeliveryStatus::Acked | DeliveryStatus::Expired))
            })
            .collect();

        let count = to_prune.len();
        if count == 0 {
            return Ok(0);
        }

        let pruned_ids: std::collections::BTreeSet<MessageId> =
            to_prune.iter().map(|m| m.id.clone()).collect();

        for msg in to_prune {
            tx.open_table(WIRE_MESSAGES)
                .map_err(backend)?
                .remove(msg.id.as_str())
                .map_err(backend)?;
            tx.open_table(IDS)
                .map_err(backend)?
                .remove(msg.id.as_str())
                .map_err(backend)?;
            Self::remove_wire_delivery_markers(&tx, &msg.id)?;
            if Self::hub_local_in(&tx, msg.id.as_str())?.is_some() {
                tx.open_table(WIRE_HUB_LOCAL)
                    .map_err(backend)?
                    .remove(msg.id.as_str())
                    .map_err(backend)?;
                tx.open_table(WIRE_PENDING_RECEIPTS)
                    .map_err(backend)?
                    .remove(msg.id.as_str())
                    .map_err(backend)?;
            }
            for definition in [
                WIRE_CLAIMED_HOSTED,
                WIRE_PEER_INBOX_ONLY,
                WIRE_PENDING_PUBLICATION,
            ] {
                if Self::wtx_has_table(&tx, definition.name())? {
                    tx.open_table(definition)
                        .map_err(backend)?
                        .remove(msg.id.as_str())
                        .map_err(backend)?;
                }
            }
            tx.open_table(WIRE_THREADS)
                .map_err(backend)?
                .remove((msg.thread_id.as_str(), msg.id.as_str()))
                .map_err(backend)?;
            if let Some(ref corr) = msg.correlation_id {
                tx.open_table(WIRE_REPLIES)
                    .map_err(backend)?
                    .remove((corr.as_str(), msg.id.as_str()))
                    .map_err(backend)?;
            }
            let seq = tx
                .open_table(WIRE_MSG_SEQ)
                .map_err(backend)?
                .remove(msg.id.as_str())
                .map_err(backend)?
                .map(|g| g.value());
            if let Some(s) = seq {
                let mut log = tx.open_table(WIRE_MSG_LOG).map_err(backend)?;
                let belongs_to_message = log
                    .get(s)
                    .map_err(backend)?
                    .is_some_and(|entry| entry.value() == msg.id.as_str());
                if protected.is_empty() || belongs_to_message {
                    log.remove(s).map_err(backend)?;
                }
            }
            let rcpt_keys: Vec<String> = all_receipts
                .iter()
                .filter(|r| r.message_id == msg.id)
                .map(|r| r.recipient_id.as_str().to_owned())
                .collect();
            let mut inbox = tx.open_table(WIRE_INBOX).map_err(backend)?;
            let mut queue_guards = if Self::wtx_has_table(&tx, WIRE_QUEUE_GUARD.name())? {
                Some(tx.open_table(WIRE_QUEUE_GUARD).map_err(backend)?)
            } else {
                None
            };
            for rk in rcpt_keys {
                let key = (rk.as_str(), msg.id.as_str());
                inbox.remove(key).map_err(backend)?;
                if let Some(guards) = &mut queue_guards {
                    guards.remove(key).map_err(backend)?;
                }
            }
        }

        if Self::wtx_has_table(&tx, WIRE_RCPT_LOG.name())? {
            let mut rcpt_seqs_to_remove = Vec::new();
            {
                let rcpt_log = tx.open_table(WIRE_RCPT_LOG).map_err(backend)?;
                for row in rcpt_log.iter().map_err(backend)? {
                    let (k, v) = row.map_err(backend)?;
                    let rcpt: DeliveryReceipt = serde_json::from_str(v.value()).map_err(decode)?;
                    if pruned_ids.contains(&rcpt.message_id) {
                        rcpt_seqs_to_remove.push(k.value());
                    }
                }
            }
            let mut rcpt_log = tx.open_table(WIRE_RCPT_LOG).map_err(backend)?;
            for seq in rcpt_seqs_to_remove {
                rcpt_log.remove(seq).map_err(backend)?;
            }
        }

        tx.commit().map_err(backend)?;
        Ok(count)
    }
}
