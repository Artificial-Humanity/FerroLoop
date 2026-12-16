//! Shared Wire send and claim rules and `RedbStore` persistence for [`MessageStore`].

use fl_core::agent::{AgentRecord, AgentStatus, AreaRecord};
use fl_core::at::At;
use fl_core::ferrowire::{
    DeliveryReceipt, DeliveryStatus, HostedDeliveryAdmission, MessageKind, SendWireArgs, ThreadId,
    WireDeliveryAdmission, WireDeliveryClaim, WireDeliveryClaimGuard, WireDeliveryRuntime,
    WireFilter, WireImportBatch, WireImportRejectReason, WireImportReport, WireInboxItem,
    WireMessage, check_group_address, check_local_wire_address, resolve_recipients,
    validate_sender_name, validate_subject, validate_wire_body, wire_import_hosted_recipient,
};
use fl_core::ids::{Kind, MessageId, RevisionId};
use fl_core::iri::Iri;
use fl_core::state::{StateError, validate_slug};
use fl_core::store::{MessageStore, StoreError, WireReceiptSnapshot};
use redb::{ReadOnlyTable, ReadableTable, TableDefinition, TableHandle};
use std::collections::BTreeSet;

use crate::state::{AGENT_BY_NAME, AGENTS, AREAS};
use crate::{
    ALIASES, FORMAT_WITH_WIRE, IDS, META, RedbStore, backend, decode, json_at, locate_in, mint,
    raise_format,
};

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

const NEXT_WIRE_MSG_SEQ: &str = "next_wire_msg_seq";
const NEXT_WIRE_RCPT_SEQ: &str = "next_wire_rcpt_seq";

/// Both engines resolve a local send inside the transaction that writes its
/// receipts. A hosted-only send never delegates a broadcast to the daemon.
pub(crate) enum SendMode {
    Ordinary,
    Daemon,
    Once,
    Hosted(At),
}

pub(crate) struct PreparedWireSend {
    args: SendWireArgs,
    mode: SendMode,
}

pub(crate) enum DeliveryMarker {
    Daemon(At),
    Hosted(HostedDeliveryAdmission),
}

pub(crate) struct ResolvedWireSend {
    pub message: WireMessage,
    pub receipts: Vec<DeliveryReceipt>,
    pub marker: Option<DeliveryMarker>,
}

impl PreparedWireSend {
    pub fn new(mut args: SendWireArgs, mode: SendMode) -> Result<Self, StoreError> {
        check_local_wire_address(&args.to)?;
        if matches!(mode, SendMode::Once) && args.id.is_none() {
            return Err(StoreError::InvalidState(
                "Wire send-once requires a message id".into(),
            ));
        }
        let invalid = |err: StateError| StoreError::InvalidState(err.to_string());
        args.subject = validate_subject(&args.subject).map_err(invalid)?;
        args.body = validate_wire_body(&args.body).map_err(invalid)?;
        args.sender_name = validate_sender_name(&args.sender_name).map_err(invalid)?;
        Ok(Self { args, mode })
    }

    /// Check the ID in the inserting transaction, before resolving a retry's
    /// parent or recipients. Only send-once treats a retained ID as a no-op.
    pub fn new_message_id(
        &self,
        is_retained: impl FnOnce(&str) -> Result<bool, StoreError>,
    ) -> Result<Option<MessageId>, StoreError> {
        let id = match &self.args.id {
            Some(id) => id.clone(),
            None => MessageId(mint()?),
        };
        if !is_retained(id.as_str())? {
            Ok(Some(id))
        } else if matches!(self.mode, SendMode::Once) {
            Ok(None)
        } else {
            Err(StoreError::AlreadyExists(id.iri().clone()))
        }
    }

    pub fn resolve(
        &self,
        id: MessageId,
        agents: &[AgentRecord],
        areas: &[AreaRecord],
        load_parent: impl FnOnce(&MessageId) -> Result<Option<WireMessage>, StoreError>,
    ) -> Result<ResolvedWireSend, StoreError> {
        let args = &self.args;
        let (parent_thread, correlation_id) = match &args.reply_to {
            Some(id) => {
                let parent =
                    load_parent(id)?.ok_or_else(|| StoreError::MessageNotFound(id.clone()))?;
                let correlation = if parent.kind == MessageKind::Ask {
                    Some(parent.id)
                } else {
                    parent
                        .correlation_id
                        .or_else(|| (args.kind == MessageKind::Reply).then_some(parent.id))
                };
                (Some(parent.thread_id), correlation)
            }
            None if args.kind == MessageKind::Reply => {
                return Err(StoreError::InvalidState(
                    StateError::ReplyRequiresParent.to_string(),
                ));
            }
            None => (None, None),
        };
        check_group_address(&args.to, areas).map_err(StoreError::InvalidState)?;
        let sender_id = args.sender_id.clone().or_else(|| {
            agents
                .iter()
                .find(|agent| {
                    agent.status == AgentStatus::Active && agent.name_key == args.sender_name
                })
                .map(|agent| agent.id.clone())
        });
        let message = WireMessage {
            thread_id: args
                .thread_id
                .clone()
                .or(parent_thread)
                .unwrap_or_else(|| id.clone()),
            id,
            reply_to: args.reply_to.clone(),
            correlation_id,
            sender_id,
            sender_name: args.sender_name.clone(),
            sender_host: args.sender_host.clone(),
            to: args.to.clone(),
            kind: args.kind,
            urgency: args.urgency,
            durable: args.durable
                || matches!(
                    args.kind,
                    MessageKind::Ask
                        | MessageKind::Handoff
                        | MessageKind::TaskOffer
                        | MessageKind::ApprovalRequest
                ),
            subject: args.subject.clone(),
            body: args.body.clone(),
            created_at: args.at.clone(),
            deadline_at: args.deadline_at.clone(),
        };
        message
            .validate()
            .map_err(|err| StoreError::InvalidState(err.to_string()))?;
        let receipts: Vec<_> = resolve_recipients(
            &message.to,
            message.sender_id.as_ref(),
            &message.sender_name,
            agents,
            areas,
        )
        .into_iter()
        .map(|(recipient_id, recipient_name)| DeliveryReceipt {
            message_id: message.id.clone(),
            recipient_id,
            recipient_name,
            status: DeliveryStatus::Pending,
            attempts: 0,
            updated_at: message.created_at.clone(),
            acked_at: None,
        })
        .collect();
        let marker = match (&self.mode, receipts.as_slice()) {
            (SendMode::Ordinary, _) => None,
            (mode, [receipt]) if message.to.is_direct() => {
                let (queued_at, allow_external) = match mode {
                    SendMode::Hosted(at) => (at.clone(), false),
                    _ => (message.created_at.clone(), true),
                };
                Some(DeliveryMarker::Hosted(HostedDeliveryAdmission {
                    recipient_id: receipt.recipient_id.clone(),
                    recipient_name: receipt.recipient_name.clone(),
                    queued_at,
                    allow_external,
                }))
            }
            (SendMode::Hosted(_), _) => None,
            _ => Some(DeliveryMarker::Daemon(message.created_at.clone())),
        };
        Ok(ResolvedWireSend {
            message,
            receipts,
            marker,
        })
    }
}

/// Check the exact inbox row and the admission read by this write transaction.
/// A legacy peer claim also requires a matching claim history and cannot
/// consume a daemon admission.
pub(crate) struct DeliveryState {
    pub current: Option<DeliveryReceipt>,
    pub hosted: Option<HostedDeliveryAdmission>,
    pub daemon: bool,
    pub claimed: bool,
    pub inbox_only: bool,
}

impl DeliveryState {
    pub fn claim(
        &self,
        receipt: &DeliveryReceipt,
        runtime: Option<&WireDeliveryRuntime>,
        guard: WireDeliveryClaimGuard,
        head: impl FnOnce(&str) -> Result<Option<RevisionId>, StoreError>,
    ) -> Result<WireDeliveryClaim, StoreError> {
        let legacy = guard.legacy_external_claim();
        if self.inbox_only
            || !receipt.is_unattempted()
            || self.current.as_ref() != Some(receipt)
            || self.claimed != legacy.unwrap_or(false)
            || self
                .hosted
                .as_ref()
                .is_some_and(|proof| !proof.matches(receipt))
        {
            return Ok(WireDeliveryClaim::Lost);
        }
        let admitted = self.hosted.is_some() || self.daemon;
        if legacy.is_some() {
            if runtime.is_none() || admitted {
                return Ok(WireDeliveryClaim::Lost);
            }
        } else if !admitted {
            return Ok(WireDeliveryClaim::Lost);
        }
        if let Some(runtime) = runtime
            && head(&runtime.slug)? != runtime.head_revision
        {
            return Ok(WireDeliveryClaim::RuntimeChanged);
        }
        Ok(WireDeliveryClaim::Claimed)
    }
}

impl RedbStore {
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

    fn append_wire_message_in(
        &self,
        tx: &redb::WriteTransaction,
        msg: &WireMessage,
    ) -> Result<(), StoreError> {
        let already_logged = tx
            .open_table(WIRE_MSG_SEQ)
            .map_err(backend)?
            .get(msg.id.as_str())
            .map_err(backend)?
            .is_some();
        if !already_logged {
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
            tx.open_table(WIRE_MSG_LOG)
                .map_err(backend)?
                .insert(seq, msg.id.as_str())
                .map_err(backend)?;
            tx.open_table(WIRE_MSG_SEQ)
                .map_err(backend)?
                .insert(msg.id.as_str(), seq)
                .map_err(backend)?;
        }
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
        Ok(())
    }

    fn append_wire_receipt_in(
        &self,
        tx: &redb::WriteTransaction,
        rcpt: &DeliveryReceipt,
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
        tx.open_table(WIRE_RCPT_LOG)
            .map_err(backend)?
            .insert(seq, json.as_str())
            .map_err(backend)?;
        Ok(())
    }

    fn put_wire_receipt_in(
        &self,
        tx: &redb::WriteTransaction,
        key: (&str, &str),
        receipt: &DeliveryReceipt,
    ) -> Result<(), StoreError> {
        let json = serde_json::to_string(receipt).map_err(backend)?;
        tx.open_table(WIRE_INBOX)
            .map_err(backend)?
            .insert(key, json.as_str())
            .map_err(backend)?;
        self.append_wire_receipt_in(tx, receipt)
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

    /// Verify FerroWire on-disk table invariants (spec §2.3).
    pub fn verify_wire_invariants(&self) -> Result<(), StoreError> {
        let tx = self.db.begin_read().map_err(backend)?;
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
                            let _: At = serde_json::from_str(v.value()).map_err(decode)?;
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

        for definition in [WIRE_CLAIMED_HOSTED, WIRE_PEER_INBOX_ONLY] {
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
        prepared: PreparedWireSend,
    ) -> Result<Option<(WireMessage, Vec<DeliveryReceipt>)>, StoreError> {
        let tx = self.db.begin_write().map_err(backend)?;
        let Some(id) = prepared.new_message_id(|id| {
            Ok(tx
                .open_table(WIRE_MESSAGES)
                .map_err(backend)?
                .get(id)
                .map_err(backend)?
                .is_some())
        })?
        else {
            return Ok(None);
        };
        let ResolvedWireSend {
            message,
            receipts,
            marker,
        } = prepared.resolve(
            id,
            &self.all_agents_in_wtx(&tx)?,
            &self.all_areas_in_wtx(&tx)?,
            |id| json_at(&tx.open_table(WIRE_MESSAGES).map_err(backend)?, id.iri()),
        )?;
        raise_format(&tx, FORMAT_WITH_WIRE)?;
        self.index_message_id_in(&tx, message.id.iri())?;
        self.append_wire_message_in(&tx, &message)?;
        {
            let mut inbox = tx.open_table(WIRE_INBOX).map_err(backend)?;
            for receipt in &receipts {
                let json = serde_json::to_string(receipt).map_err(backend)?;
                inbox
                    .insert(
                        (receipt.recipient_id.as_str(), message.id.as_str()),
                        json.as_str(),
                    )
                    .map_err(backend)?;
                self.append_wire_receipt_in(&tx, receipt)?;
            }
        }
        if let Some(marker) = marker {
            let (table, value) = match marker {
                DeliveryMarker::Hosted(proof) => {
                    (WIRE_AWAITING_HOSTED, serde_json::to_string(&proof))
                }
                DeliveryMarker::Daemon(at) => (WIRE_AWAITING_DAEMON, serde_json::to_string(&at)),
            };
            let json = value.map_err(backend)?;
            tx.open_table(table)
                .map_err(backend)?
                .insert(message.id.as_str(), json.as_str())
                .map_err(backend)?;
        }
        tx.commit().map_err(backend)?;
        Ok(Some((message, receipts)))
    }

    fn wire_runtime_head(
        &self,
        tx: &redb::WriteTransaction,
        slug: &str,
    ) -> Result<Option<RevisionId>, StoreError> {
        let slug = validate_slug(slug).map_err(|err| StoreError::InvalidState(err.to_string()))?;
        Ok(self
            .authority_state_in(tx, &slug)?
            .map(|entry| entry.head_revision))
    }
}

impl MessageStore for RedbStore {
    fn send_wire(
        &self,
        args: SendWireArgs,
    ) -> Result<(WireMessage, Vec<DeliveryReceipt>), StoreError> {
        self.send_wire_inner(PreparedWireSend::new(args, SendMode::Ordinary)?)
            .map(|result| result.expect("ordinary send always inserts"))
    }

    fn send_wire_awaiting_daemon(
        &self,
        args: SendWireArgs,
    ) -> Result<(WireMessage, Vec<DeliveryReceipt>), StoreError> {
        self.send_wire_inner(PreparedWireSend::new(args, SendMode::Daemon)?)
            .map(|result| result.expect("daemon send always inserts"))
    }

    fn send_wire_recover_hosted(
        &self,
        args: SendWireArgs,
        queued_at: At,
    ) -> Result<(WireMessage, Vec<DeliveryReceipt>), StoreError> {
        self.send_wire_inner(PreparedWireSend::new(args, SendMode::Hosted(queued_at))?)
            .map(|result| result.expect("hosted send always inserts"))
    }

    fn send_wire_once_awaiting_daemon(
        &self,
        args: SendWireArgs,
    ) -> Result<Option<(WireMessage, Vec<DeliveryReceipt>)>, StoreError> {
        self.send_wire_inner(PreparedWireSend::new(args, SendMode::Once)?)
    }

    fn mark_wire_awaiting_daemon(
        &self,
        message_id: &MessageId,
        queued_at: At,
    ) -> Result<(), StoreError> {
        let tx = self.db.begin_write().map_err(backend)?;
        let id = message_id.as_str();
        if tx
            .open_table(WIRE_MESSAGES)
            .map_err(backend)?
            .get(id)
            .map_err(backend)?
            .is_none()
        {
            return Err(StoreError::MessageNotFound(message_id.clone()));
        }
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
                let iri = Iri::parse(k.value()).map_err(decode)?;
                let (queued_at, hosted) = if hosted_only {
                    let proof: HostedDeliveryAdmission =
                        serde_json::from_str(v.value()).map_err(decode)?;
                    (proof.queued_at.clone(), Some(proof))
                } else {
                    (serde_json::from_str(v.value()).map_err(decode)?, None)
                };
                out.push(WireDeliveryAdmission {
                    message_id: MessageId(iri),
                    queued_at,
                    hosted,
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
        let inbox = tx.open_table(WIRE_INBOX).map_err(backend)?;
        let mut proved = Vec::new();
        for id in messages {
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
            let Some(row) = inbox.get(key).map_err(backend)? else {
                continue;
            };
            let receipt: DeliveryReceipt = serde_json::from_str(row.value()).map_err(decode)?;
            if &receipt.message_id == *id && proof.matches(&receipt) && receipt.is_unattempted() {
                proved.push(receipt);
            }
        }
        Ok(proved)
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

    fn claim_wire_delivery_with_guard(
        &self,
        receipt: &DeliveryReceipt,
        runtime: Option<&WireDeliveryRuntime>,
        guard: WireDeliveryClaimGuard,
    ) -> Result<WireDeliveryClaim, StoreError> {
        let tx = self.db.begin_write().map_err(backend)?;
        let id = receipt.message_id.as_str();
        let key = (receipt.recipient_id.as_str(), id);
        let state = DeliveryState {
            current: tx
                .open_table(WIRE_INBOX)
                .map_err(backend)?
                .get(key)
                .map_err(backend)?
                .map(|row| serde_json::from_str(row.value()).map_err(decode))
                .transpose()?,
            hosted: json_at(
                &tx.open_table(WIRE_AWAITING_HOSTED).map_err(backend)?,
                receipt.message_id.iri(),
            )?,
            daemon: tx
                .open_table(WIRE_AWAITING_DAEMON)
                .map_err(backend)?
                .get(id)
                .map_err(backend)?
                .is_some(),
            claimed: tx
                .open_table(WIRE_CLAIMED_HOSTED)
                .map_err(backend)?
                .get(id)
                .map_err(backend)?
                .is_some(),
            inbox_only: Self::wire_peer_inbox_only_in(&tx, id)?,
        };
        let decision = state.claim(receipt, runtime, guard, |slug| {
            self.wire_runtime_head(&tx, slug)
        })?;
        if decision == WireDeliveryClaim::Claimed {
            if state.hosted.is_some() || guard.legacy_external_claim() == Some(false) {
                tx.open_table(WIRE_CLAIMED_HOSTED)
                    .map_err(backend)?
                    .insert(id, ())
                    .map_err(backend)?;
            }
            Self::remove_wire_delivery_markers(&tx, &receipt.message_id)?;
            tx.commit().map_err(backend)?;
        }
        Ok(decision)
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
        self.put_wire_receipt_in(&tx, (rec_key.as_str(), message_id.as_str()), &merged)?;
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
        if tx
            .open_table(WIRE_MESSAGES)
            .map_err(backend)?
            .get(message_id.as_str())
            .map_err(backend)?
            .is_none()
        {
            return Err(StoreError::MessageNotFound(message_id.clone()));
        }
        let key = (recipient_id.as_str(), message_id.as_str());
        let existing: DeliveryReceipt = {
            let inbox = tx.open_table(WIRE_INBOX).map_err(backend)?;
            let Some(row) = inbox.get(key).map_err(backend)? else {
                return Ok(None);
            };
            serde_json::from_str(row.value()).map_err(decode)?
        };
        if &existing.recipient_id != recipient_id || &existing.message_id != message_id {
            return Err(decode("Wire receipt does not match its Inbox key"));
        }
        let merged = existing.with_status_update(status, increment_attempts, at);
        raise_format(&tx, FORMAT_WITH_WIRE)?;
        self.put_wire_receipt_in(&tx, key, &merged)?;
        tx.commit().map_err(backend)?;
        Ok(Some(merged))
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
            let existing: Option<WireMessage> = json_at(
                &tx.open_table(WIRE_MESSAGES).map_err(backend)?,
                msg.id.iri(),
            )?;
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
            self.append_wire_message_in(&tx, msg)?;
            batch.record_new_message(msg);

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
                json_at(
                    &tx.open_table(WIRE_MESSAGES).map_err(backend)?,
                    rcpt.message_id.iri(),
                )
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

        let to_prune: Vec<WireMessage> = all_messages
            .into_iter()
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
            for definition in [WIRE_CLAIMED_HOSTED, WIRE_PEER_INBOX_ONLY] {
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
                tx.open_table(WIRE_MSG_LOG)
                    .map_err(backend)?
                    .remove(s)
                    .map_err(backend)?;
            }
            let rcpt_keys: Vec<String> = all_receipts
                .iter()
                .filter(|r| r.message_id == msg.id)
                .map(|r| r.recipient_id.as_str().to_owned())
                .collect();
            let mut inbox = tx.open_table(WIRE_INBOX).map_err(backend)?;
            for rk in rcpt_keys {
                inbox
                    .remove((rk.as_str(), msg.id.as_str()))
                    .map_err(backend)?;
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
