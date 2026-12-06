//! FerroWire message store.

use super::FerroStore;
use super::doc::{
    self, AGENT_BY_NAME, AGENTS, AREAS, IDS, NEXT_WIRE_MSG_SEQ, NEXT_WIRE_RCPT_SEQ,
    WIRE_AWAITING_DAEMON, WIRE_AWAITING_HOSTED, WIRE_CLAIMED_HOSTED, WIRE_INBOX, WIRE_MESSAGES,
    WIRE_MSG_LOG, WIRE_MSG_SEQ, WIRE_PEER_INBOX_ONLY, WIRE_RCPT_LOG, WIRE_REPLIES, WIRE_THREADS,
};
use super::traits_state::{state_by_key, state_key};
use crate::{FORMAT_WITH_WIRE, decode, mint};
use fl_core::agent::{AgentRecord, AgentStatus, AreaRecord};
use fl_core::at::At;
use fl_core::ferrowire::{
    DeliveryReceipt, DeliveryStatus, HostedDeliveryAdmission, MessageKind, SendWireArgs, ThreadId,
    WireAddress, WireDeliveryAdmission, WireDeliveryClaim, WireDeliveryClaimGuard,
    WireDeliveryRuntime, WireFilter, WireImportBatch, WireImportRejectReason, WireImportReport,
    WireInboxItem, WireMessage, check_group_address, check_local_wire_address, resolve_recipients,
    validate_sender_name, validate_subject, validate_wire_body, wire_import_hosted_recipient,
};
use fl_core::ids::{Kind, MessageId};
use fl_core::iri::Iri;
use fl_core::state::{StateConcern, StateError, StateScope, validate_slug};
use fl_core::store::{MessageStore, StoreError, WireReceiptSnapshot};

use std::collections::btree_map::Entry;
use std::collections::{BTreeMap, BTreeSet};

fn read_wire_receipt_rows(
    txn: &super::Txn,
    after_seq: u64,
    mut is_retained: impl FnMut(&MessageId) -> Result<bool, StoreError>,
) -> Result<Vec<(u64, DeliveryReceipt)>, StoreError> {
    let mut rows = Vec::new();
    for (sequence, receipt) in doc::scan_u64::<DeliveryReceipt>(txn, WIRE_RCPT_LOG)? {
        if sequence > after_seq && is_retained(&receipt.message_id)? {
            rows.push((sequence, receipt));
        }
    }
    Ok(rows)
}

fn index_message_id(txn: &mut super::Txn, id: &Iri) -> Result<(), StoreError> {
    if let Some(wire) = doc::get_json::<String>(txn, IDS, id.as_str())? {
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
    doc::put_json(txn, IDS, id.as_str(), &Kind::Message.as_wire())?;
    Ok(())
}

fn append_wire_message(txn: &mut super::Txn, msg: &WireMessage) -> Result<(), StoreError> {
    if doc::get_json::<u64>(txn, WIRE_MSG_SEQ, msg.id.as_str())?.is_none() {
        let seq = doc::bump_meta(txn, NEXT_WIRE_MSG_SEQ)?;
        doc::put_json(txn, WIRE_MSG_LOG, &doc::key_u64(seq), &msg.id.as_str())?;
        doc::put_json(txn, WIRE_MSG_SEQ, msg.id.as_str(), &seq)?;
    }
    doc::put_unit(
        txn,
        WIRE_THREADS,
        &doc::pair(msg.thread_id.as_str(), msg.id.as_str()),
    );
    if let Some(ref corr) = msg.correlation_id {
        doc::put_unit(
            txn,
            WIRE_REPLIES,
            &doc::pair(corr.as_str(), msg.id.as_str()),
        );
    }
    doc::put_json(txn, WIRE_MESSAGES, msg.id.as_str(), msg)?;
    Ok(())
}

fn append_wire_receipt(txn: &mut super::Txn, rcpt: &DeliveryReceipt) -> Result<(), StoreError> {
    let seq = doc::bump_meta(txn, NEXT_WIRE_RCPT_SEQ)?;
    doc::put_json(txn, WIRE_RCPT_LOG, &doc::key_u64(seq), rcpt)?;
    Ok(())
}

fn recipient_candidates(
    txn: &super::Txn,
    label: &str,
    query: &str,
) -> Result<(Option<Iri>, Option<String>), StoreError> {
    let trimmed = query.trim();
    let lookup_by_name = |txn: &super::Txn, key: &str| -> Result<Option<Iri>, StoreError> {
        let Some(raw) = doc::get_json::<String>(txn, AGENT_BY_NAME, key)? else {
            return Ok(None);
        };
        let iri = Iri::parse(&raw).map_err(decode)?;
        doc::resolve_iri(txn, label, &iri).map(Some)
    };
    if let Ok(iri) = Iri::parse(trimmed) {
        let resolved = doc::resolve_iri(txn, label, &iri)?;
        if let Some(rec) = doc::get_json::<AgentRecord>(txn, AGENTS, resolved.as_str())? {
            return Ok((Some(resolved), Some(rec.name_key)));
        }
        if let Some(rest) = trimmed.strip_prefix("urn:fl:agent:")
            && let Ok(key) = validate_slug(rest)
        {
            return Ok((lookup_by_name(txn, &key)?, Some(key)));
        }
        return Ok((Some(resolved), None));
    }
    if let Ok(key) = validate_slug(trimmed) {
        return Ok((lookup_by_name(txn, &key)?, Some(key)));
    }
    Ok((None, None))
}

fn receipt_matches(
    rcpt: &DeliveryReceipt,
    rcpt_resolved_id: &Iri,
    agent_id: Option<&Iri>,
    name_key: Option<&str>,
    raw_query: &str,
) -> bool {
    let trimmed = raw_query.trim();
    if let Some(agent_id) = agent_id
        && rcpt_resolved_id == agent_id
    {
        return true;
    }
    if let Some(name_key) = name_key
        && (rcpt.recipient_name == name_key
            || rcpt.recipient_id.as_str() == format!("urn:fl:agent:{name_key}"))
    {
        return true;
    }
    rcpt.recipient_id.as_str() == trimmed || rcpt.recipient_name.eq_ignore_ascii_case(trimmed)
}

/// [`receipt_matches`], looking up `rcpt`'s redirect only when its raw id
/// does not already match. Equivalent to resolving first: `agent_id` from
/// [`recipient_candidates`] is already resolved (terminal), so a raw id equal
/// to it resolves to itself, and no other clause reads the resolved id.
fn receipt_matches_resolving(
    txn: &super::Txn,
    label: &str,
    rcpt: &DeliveryReceipt,
    agent_id: Option<&Iri>,
    name_key: Option<&str>,
    raw_query: &str,
) -> Result<bool, StoreError> {
    if receipt_matches(rcpt, &rcpt.recipient_id, agent_id, name_key, raw_query) {
        return Ok(true);
    }
    let resolved = doc::resolve_iri(txn, label, &rcpt.recipient_id)?;
    Ok(receipt_matches(
        rcpt, &resolved, agent_id, name_key, raw_query,
    ))
}

fn inbox_rows(txn: &super::Txn) -> Result<Vec<(String, String, DeliveryReceipt)>, StoreError> {
    let mut out = Vec::new();
    for (id, doc) in txn.scan(WIRE_INBOX) {
        let Some((recipient, message)) = doc::split_pair(&id) else {
            return Err(decode(format!("wire_inbox key `{id}` is not a pair")));
        };
        out.push((
            recipient.to_string(),
            message.to_string(),
            serde_json::from_value(doc).map_err(decode)?,
        ));
    }
    Ok(out)
}

impl FerroStore {
    fn send_wire_inner(
        &self,
        args: SendWireArgs,
        awaiting_daemon: bool,
        hosted_queued_at: Option<At>,
        once: bool,
    ) -> Result<Option<(WireMessage, Vec<DeliveryReceipt>)>, StoreError> {
        check_local_wire_address(&args.to)?;
        if once && args.id.is_none() {
            return Err(StoreError::InvalidState(
                "Wire send-once requires a message id".into(),
            ));
        }
        let subject = validate_subject(&args.subject)
            .map_err(|err| StoreError::InvalidState(err.to_string()))?;
        let body = validate_wire_body(&args.body)
            .map_err(|err| StoreError::InvalidState(err.to_string()))?;
        let sender_name = validate_sender_name(&args.sender_name)
            .map_err(|err| StoreError::InvalidState(err.to_string()))?;
        self.with_write(|txn| {
            if once
                && doc::get_json::<WireMessage>(
                    txn,
                    WIRE_MESSAGES,
                    args.id.as_ref().unwrap().as_str(),
                )?
                .is_some()
            {
                return Ok(None);
            }
            doc::raise_format(txn, FORMAT_WITH_WIRE)?;
            let (parent_thread, correlation_id) = match &args.reply_to {
                Some(parent_id) => {
                    let Some(parent) =
                        doc::get_json::<WireMessage>(txn, WIRE_MESSAGES, parent_id.as_str())?
                    else {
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
            let msg_id = match args.id.clone() {
                Some(id) => {
                    index_message_id(txn, id.iri())?;
                    id
                }
                None => {
                    let iri = mint()?;
                    index_message_id(txn, &iri)?;
                    MessageId(iri)
                }
            };
            let thread_id = args
                .thread_id
                .clone()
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
            let all_agents = doc::scan_json::<AgentRecord>(txn, AGENTS)?;
            let sender_id = args.sender_id.clone().or_else(|| {
                all_agents
                    .iter()
                    .find(|agent| {
                        agent.status == AgentStatus::Active && agent.name_key == sender_name
                    })
                    .map(|agent| agent.id.clone())
            });
            let msg = WireMessage {
                id: msg_id.clone(),
                thread_id,
                reply_to: args.reply_to.clone(),
                correlation_id,
                sender_id,
                sender_name: sender_name.clone(),
                sender_host: args.sender_host.clone(),
                to: args.to.clone(),
                kind: args.kind,
                urgency: args.urgency,
                durable,
                subject: subject.clone(),
                body: body.clone(),
                created_at: args.at.clone(),
                deadline_at: args.deadline_at.clone(),
            };
            msg.validate()
                .map_err(|err| StoreError::InvalidState(err.to_string()))?;
            let areas = doc::scan_json::<AreaRecord>(txn, AREAS)?;
            check_group_address(&msg.to, &areas).map_err(StoreError::InvalidState)?;
            let recipients = resolve_recipients(
                &msg.to,
                msg.sender_id.as_ref(),
                &msg.sender_name,
                &all_agents,
                &areas,
            );
            append_wire_message(txn, &msg)?;
            // Child-process crash injection exercises the real write transaction.
            #[cfg(test)]
            if once && std::env::var_os("FL_TEST_WIRE_ONCE_CRASH").is_some() {
                std::process::exit(75);
            }
            let mut receipts = Vec::with_capacity(recipients.len());
            for (recipient_id, recipient_name) in recipients {
                let rcpt = DeliveryReceipt {
                    message_id: msg.id.clone(),
                    recipient_id: recipient_id.clone(),
                    recipient_name,
                    status: DeliveryStatus::Pending,
                    attempts: 0,
                    updated_at: args.at.clone(),
                    acked_at: None,
                };
                doc::put_json(
                    txn,
                    WIRE_INBOX,
                    &doc::pair(recipient_id.as_str(), msg.id.as_str()),
                    &rcpt,
                )?;
                append_wire_receipt(txn, &rcpt)?;
                receipts.push(rcpt);
            }
            let direct_queued_at = if awaiting_daemon {
                Some(&msg.created_at)
            } else {
                hosted_queued_at.as_ref()
            };
            if let Some(queued_at) = direct_queued_at
                && msg.to.is_direct()
                && let [receipt] = receipts.as_slice()
            {
                let proof = HostedDeliveryAdmission {
                    recipient_id: receipt.recipient_id.clone(),
                    recipient_name: receipt.recipient_name.clone(),
                    queued_at: queued_at.clone(),
                    allow_external: awaiting_daemon,
                };
                doc::put_json(txn, WIRE_AWAITING_HOSTED, msg.id.as_str(), &proof)?;
            } else if awaiting_daemon {
                doc::put_json(txn, WIRE_AWAITING_DAEMON, msg.id.as_str(), &msg.created_at)?;
            }
            Ok(Some((msg, receipts)))
        })
    }
}

fn remove_wire_delivery_markers(txn: &mut super::Txn, id: &str) -> bool {
    let mut found = false;
    for table in [WIRE_AWAITING_DAEMON, WIRE_AWAITING_HOSTED] {
        if txn.get(table, id).is_some() {
            txn.delete(table, id);
            found = true;
        }
    }
    found
}

impl MessageStore for FerroStore {
    fn send_wire(
        &self,
        args: SendWireArgs,
    ) -> Result<(WireMessage, Vec<DeliveryReceipt>), StoreError> {
        self.send_wire_inner(args, false, None, false)
            .map(|value| value.expect("ordinary send always inserts"))
    }

    fn send_wire_awaiting_daemon(
        &self,
        args: SendWireArgs,
    ) -> Result<(WireMessage, Vec<DeliveryReceipt>), StoreError> {
        self.send_wire_inner(args, true, None, false)
            .map(|value| value.expect("ordinary send always inserts"))
    }

    fn send_wire_recover_hosted(
        &self,
        args: SendWireArgs,
        queued_at: At,
    ) -> Result<(WireMessage, Vec<DeliveryReceipt>), StoreError> {
        self.send_wire_inner(args, false, Some(queued_at), false)
            .map(|value| value.expect("ordinary send always inserts"))
    }

    fn send_wire_once_awaiting_daemon(
        &self,
        args: SendWireArgs,
    ) -> Result<Option<(WireMessage, Vec<DeliveryReceipt>)>, StoreError> {
        self.send_wire_inner(args, true, None, true)
    }

    fn mark_wire_awaiting_daemon(
        &self,
        message_id: &MessageId,
        queued_at: At,
    ) -> Result<(), StoreError> {
        let id = message_id.as_str().to_owned();
        self.with_write(|txn| {
            if txn.get(WIRE_AWAITING_HOSTED, &id).is_none()
                && txn.get(WIRE_CLAIMED_HOSTED, &id).is_none()
                && txn.get(WIRE_PEER_INBOX_ONLY, &id).is_none()
                && doc::get_json::<At>(txn, WIRE_AWAITING_DAEMON, &id)?.is_none()
            {
                doc::put_json(txn, WIRE_AWAITING_DAEMON, &id, &queued_at)?;
            }
            Ok(())
        })
    }

    fn list_wire_awaiting_daemon(&self) -> Result<Vec<(MessageId, At)>, StoreError> {
        Ok(self
            .list_wire_delivery_admissions()?
            .into_iter()
            .map(|row| (row.message_id, row.queued_at))
            .collect())
    }

    fn list_wire_delivery_admissions(&self) -> Result<Vec<WireDeliveryAdmission>, StoreError> {
        self.with_read(|txn| {
            let mut out = Vec::new();
            for (table, hosted_only) in
                [(WIRE_AWAITING_DAEMON, false), (WIRE_AWAITING_HOSTED, true)]
            {
                for (id, value) in txn.scan(table) {
                    let iri = Iri::parse(&id).map_err(decode)?;
                    let (queued_at, hosted) = if hosted_only {
                        let proof: HostedDeliveryAdmission =
                            serde_json::from_value(value.clone()).map_err(decode)?;
                        (proof.queued_at.clone(), Some(proof))
                    } else {
                        (serde_json::from_value(value.clone()).map_err(decode)?, None)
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
        })
    }

    fn wire_unattempted_delivery_proofs(
        &self,
        messages: &[&MessageId],
    ) -> Result<Vec<DeliveryReceipt>, StoreError> {
        self.with_read(|txn| {
            let mut proved = Vec::new();
            for id in messages {
                if txn.get(WIRE_PEER_INBOX_ONLY, id.as_str()).is_some() {
                    continue;
                }
                let Some(proof) = doc::get_json::<HostedDeliveryAdmission>(
                    txn,
                    WIRE_AWAITING_HOSTED,
                    id.as_str(),
                )?
                else {
                    continue;
                };
                let key = doc::pair(proof.recipient_id.as_str(), id.as_str());
                if let Some(receipt) = doc::get_json::<DeliveryReceipt>(txn, WIRE_INBOX, &key)?
                    && proof.matches(&receipt)
                    && receipt.is_unattempted()
                {
                    proved.push(receipt);
                }
            }
            Ok(proved)
        })
    }

    fn wire_guarded_delivery_messages(
        &self,
        messages: &[&MessageId],
    ) -> Result<BTreeSet<MessageId>, StoreError> {
        self.with_read(|txn| {
            Ok(messages
                .iter()
                .copied()
                .filter(|id| {
                    txn.get(WIRE_AWAITING_HOSTED, id.as_str()).is_some()
                        || txn.get(WIRE_CLAIMED_HOSTED, id.as_str()).is_some()
                })
                .cloned()
                .collect())
        })
    }

    fn wire_peer_inbox_only_messages(
        &self,
        messages: &[&MessageId],
    ) -> Result<BTreeSet<MessageId>, StoreError> {
        self.with_read(|txn| {
            Ok(messages
                .iter()
                .copied()
                .filter(|id| txn.get(WIRE_PEER_INBOX_ONLY, id.as_str()).is_some())
                .cloned()
                .collect())
        })
    }

    fn claim_wire_delivery_with_guard(
        &self,
        receipt: &DeliveryReceipt,
        runtime: Option<&WireDeliveryRuntime>,
        guard: WireDeliveryClaimGuard,
    ) -> Result<WireDeliveryClaim, StoreError> {
        let legacy_claim = guard.legacy_external_claim();
        self.with_write(|txn| {
            let key = doc::pair(receipt.recipient_id.as_str(), receipt.message_id.as_str());
            if !receipt.is_unattempted()
                || !doc::get_json::<DeliveryReceipt>(txn, WIRE_INBOX, &key)?.is_some_and(
                    |current| {
                        current.recipient_id == receipt.recipient_id
                            && current.recipient_name == receipt.recipient_name
                            && current.is_unattempted()
                            && (legacy_claim.is_none() || &current == receipt)
                    },
                )
            {
                return Ok(WireDeliveryClaim::Lost);
            }
            let id = receipt.message_id.as_str();
            let hosted = doc::get_json::<HostedDeliveryAdmission>(txn, WIRE_AWAITING_HOSTED, id)?;
            if legacy_claim.is_some()
                && (runtime.is_none()
                    || hosted.is_some()
                    || txn.get(WIRE_AWAITING_DAEMON, id).is_some())
            {
                return Ok(WireDeliveryClaim::Lost);
            }
            if hosted.as_ref().is_some_and(|proof| !proof.matches(receipt))
                || txn.get(WIRE_PEER_INBOX_ONLY, id).is_some()
                || txn.get(WIRE_CLAIMED_HOSTED, id).is_some() != legacy_claim.unwrap_or(false)
            {
                return Ok(WireDeliveryClaim::Lost);
            }
            if let Some(runtime) = runtime {
                let key = state_key(&StateScope::Workspace, StateConcern::Runtime, &runtime.slug)?;
                if state_by_key(txn, &self.label, &key)?.map(|entry| entry.head_revision)
                    != runtime.head_revision
                {
                    return Ok(WireDeliveryClaim::RuntimeChanged);
                }
            }
            if hosted.is_some() || legacy_claim == Some(false) {
                doc::put_unit(txn, WIRE_CLAIMED_HOSTED, id);
            }
            Ok(
                if legacy_claim.is_some() || remove_wire_delivery_markers(txn, id) {
                    WireDeliveryClaim::Claimed
                } else {
                    WireDeliveryClaim::Lost
                },
            )
        })
    }

    fn clear_wire_awaiting_daemon(&self, message_id: &MessageId) -> Result<(), StoreError> {
        self.with_write(|txn| {
            remove_wire_delivery_markers(txn, message_id.as_str());
            Ok(())
        })
    }

    fn get_wire_message(&self, id: &MessageId) -> Result<Option<WireMessage>, StoreError> {
        let id = id.clone();
        self.with_read(|txn| doc::get_json(txn, WIRE_MESSAGES, id.as_str()))
    }

    fn list_wire_inbox(&self, filter: &WireFilter) -> Result<Vec<WireInboxItem>, StoreError> {
        let filter = filter.clone();
        self.with_read(|txn| {
            let candidates = match &filter.recipient {
                Some(query) => Some(recipient_candidates(txn, &self.label, query)?),
                None => None,
            };
            let mut items = Vec::new();
            for (_recipient, _message, rcpt) in inbox_rows(txn)? {
                // Before any recipient match: the status needs no lookup.
                if filter.unread_only
                    && matches!(rcpt.status, DeliveryStatus::Acked | DeliveryStatus::Expired)
                {
                    continue;
                }
                if let (Some(query), Some((agent_id, name_key))) = (&filter.recipient, &candidates)
                    && !receipt_matches_resolving(
                        txn,
                        &self.label,
                        &rcpt,
                        agent_id.as_ref(),
                        name_key.as_deref(),
                        query,
                    )?
                {
                    continue;
                }
                let Some(msg) =
                    doc::get_json::<WireMessage>(txn, WIRE_MESSAGES, rcpt.message_id.as_str())?
                else {
                    continue;
                };
                if let Some(ref thread) = filter.thread_id
                    && &msg.thread_id != thread
                {
                    continue;
                }
                if let Some(ref correlation) = filter.correlation_id
                    && msg.correlation_id.as_ref() != Some(correlation)
                {
                    continue;
                }
                items.push(WireInboxItem {
                    message: msg,
                    receipt: rcpt,
                });
            }
            items.sort_by(|a, b| {
                (&a.message.id, &a.receipt.recipient_id)
                    .cmp(&(&b.message.id, &b.receipt.recipient_id))
            });
            if let Some(limit) = filter.limit
                && items.len() > limit
            {
                items.truncate(limit);
            }
            Ok(items)
        })
    }

    fn list_wire_thread(&self, thread_id: &ThreadId) -> Result<Vec<WireMessage>, StoreError> {
        let thread_id = thread_id.clone();
        self.with_read(|txn| messages_for_pair(txn, WIRE_THREADS, thread_id.as_str()))
    }

    fn list_wire_replies(
        &self,
        correlation_id: &MessageId,
    ) -> Result<Vec<WireMessage>, StoreError> {
        let correlation_id = correlation_id.clone();
        self.with_read(|txn| messages_for_pair(txn, WIRE_REPLIES, correlation_id.as_str()))
    }

    fn list_wire_receipts(
        &self,
        message_id: &MessageId,
    ) -> Result<Vec<DeliveryReceipt>, StoreError> {
        let message_id = message_id.clone();
        self.with_read(|txn| {
            if doc::get_json::<WireMessage>(txn, WIRE_MESSAGES, message_id.as_str())?.is_none() {
                return Err(StoreError::MessageNotFound(message_id));
            }
            let mut out = Vec::new();
            for (_recipient, message, rcpt) in inbox_rows(txn)? {
                if message == message_id.as_str() {
                    out.push(rcpt);
                }
            }
            out.sort_by(|a, b| a.recipient_id.cmp(&b.recipient_id));
            Ok(out)
        })
    }

    fn update_wire_receipt(
        &self,
        message_id: &MessageId,
        recipient: &str,
        status: DeliveryStatus,
        increment_attempts: bool,
        at: At,
    ) -> Result<Option<DeliveryReceipt>, StoreError> {
        let message_id = message_id.clone();
        let recipient = recipient.to_string();
        self.with_write(|txn| {
            if doc::get_json::<WireMessage>(txn, WIRE_MESSAGES, message_id.as_str())?.is_none() {
                return Err(StoreError::MessageNotFound(message_id.clone()));
            }
            let (agent_id, name_key) = recipient_candidates(txn, &self.label, &recipient)?;
            let mut matched = None;
            for (rec_key, message, rcpt) in inbox_rows(txn)? {
                if message != message_id.as_str() {
                    continue;
                }
                if receipt_matches_resolving(
                    txn,
                    &self.label,
                    &rcpt,
                    agent_id.as_ref(),
                    name_key.as_deref(),
                    &recipient,
                )? {
                    matched = Some((rec_key, rcpt));
                    break;
                }
            }
            let Some((rec_key, existing)) = matched else {
                return Ok(None);
            };
            doc::raise_format(txn, FORMAT_WITH_WIRE)?;
            let attempts = if increment_attempts {
                existing.attempts.saturating_add(1)
            } else {
                existing.attempts
            };
            let incoming = DeliveryReceipt {
                message_id: existing.message_id.clone(),
                recipient_id: existing.recipient_id.clone(),
                recipient_name: existing.recipient_name.clone(),
                status,
                attempts,
                updated_at: at.clone(),
                acked_at: if status == DeliveryStatus::Acked {
                    Some(at.clone())
                } else {
                    None
                },
            };
            let merged = existing.merge(&incoming);
            doc::put_json(
                txn,
                WIRE_INBOX,
                &doc::pair(&rec_key, message_id.as_str()),
                &merged,
            )?;
            append_wire_receipt(txn, &merged)?;
            Ok(Some(merged))
        })
    }

    fn wire_messages_after(&self, after_seq: u64) -> Result<Vec<(u64, WireMessage)>, StoreError> {
        self.with_read(|txn| {
            let mut out = Vec::new();
            for (seq, id) in doc::scan_u64::<String>(txn, WIRE_MSG_LOG)? {
                if seq <= after_seq {
                    continue;
                }
                if let Some(msg) = doc::get_json::<WireMessage>(txn, WIRE_MESSAGES, &id)? {
                    out.push((seq, msg));
                }
            }
            Ok(out)
        })
    }

    fn wire_receipts_after(
        &self,
        after_seq: u64,
    ) -> Result<Vec<(u64, DeliveryReceipt)>, StoreError> {
        self.with_read(|txn| {
            read_wire_receipt_rows(txn, after_seq, |id| {
                Ok(doc::get_json::<WireMessage>(txn, WIRE_MESSAGES, id.as_str())?.is_some())
            })
        })
    }

    fn wire_receipt_snapshot_after(
        &self,
        after_seq: u64,
    ) -> Result<WireReceiptSnapshot, StoreError> {
        self.with_read(|txn| {
            // This backend decodes the document to check retention. Keep its
            // address here so a repeated key needs no second document read.
            let mut addresses = BTreeMap::new();
            let rows = read_wire_receipt_rows(txn, after_seq, |id| {
                let address = match addresses.entry(id.clone()) {
                    Entry::Occupied(entry) => entry.into_mut(),
                    Entry::Vacant(entry) => entry.insert(
                        doc::get_json::<WireMessage>(txn, WIRE_MESSAGES, id.as_str())?
                            .map(|message| message.to),
                    ),
                };
                Ok(address.is_some())
            })?;
            WireReceiptSnapshot::capture(rows, |id| {
                addresses
                    .get(id)
                    .and_then(Option::as_ref)
                    .map(WireAddress::is_tree)
                    .ok_or_else(|| StoreError::MessageNotFound(id.clone()))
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
        let messages = messages.to_vec();
        let receipts = receipts.to_vec();
        self.with_write(|txn| {
            let mut batch = WireImportBatch::default();
            let mut hosted_candidates = Vec::new();
            doc::raise_format(txn, FORMAT_WITH_WIRE)?;
            let all_agents = doc::scan_json::<AgentRecord>(txn, AGENTS)?;
            let areas = doc::scan_json::<AreaRecord>(txn, AREAS)?;
            for msg in &messages {
                // Each message stands or falls alone: a skip writes nothing for it.
                if let Err(err) = msg.validate() {
                    batch.reject_message(
                        msg,
                        WireImportRejectReason::InvalidMessage,
                        err.to_string(),
                    );
                    continue;
                }
                if let Some(existing) =
                    doc::get_json::<WireMessage>(txn, WIRE_MESSAGES, msg.id.as_str())?
                {
                    if &existing != msg {
                        batch.reject_message(
                            msg,
                            WireImportRejectReason::TamperedMessage,
                            "imported wire message differs from stored copy",
                        );
                    }
                    continue;
                }
                match index_message_id(txn, msg.id.iri()) {
                    Ok(()) => {}
                    Err(err @ StoreError::WrongKind { .. }) => {
                        batch.reject_message(
                            msg,
                            WireImportRejectReason::IdCollision,
                            err.to_string(),
                        );
                        continue;
                    }
                    Err(err) => return Err(err),
                }
                append_wire_message(txn, msg)?;
                batch.record_new_message(msg);
                let resolved = resolve_recipients(
                    &msg.to,
                    msg.sender_id.as_ref(),
                    &msg.sender_name,
                    &all_agents,
                    &areas,
                );
                for (rec_id, rec_name) in resolved {
                    let in_incoming = receipts.iter().any(|rcpt| {
                        rcpt.message_id == msg.id
                            && (rcpt.recipient_id == rec_id || rcpt.recipient_name == rec_name)
                    });
                    let key = doc::pair(rec_id.as_str(), msg.id.as_str());
                    let already_in_inbox = txn.get(WIRE_INBOX, &key).is_some();
                    if queued_at.is_some()
                        && proved.contains(&msg.id)
                        && !already_in_inbox
                        && let Some((recipient, recipient_name)) = wire_import_hosted_recipient(
                            msg,
                            &rec_id,
                            &rec_name,
                            &receipts,
                            &all_agents,
                        )
                        && (recipient == rec_id
                            || txn
                                .get(WIRE_INBOX, &doc::pair(recipient.as_str(), msg.id.as_str()))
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
                        doc::put_json(txn, WIRE_INBOX, &key, &rcpt)?;
                        append_wire_receipt(txn, &rcpt)?;
                    }
                }
            }
            for rcpt in &receipts {
                if !batch.accepts_receipt(rcpt, || {
                    doc::get_json::<WireMessage>(txn, WIRE_MESSAGES, rcpt.message_id.as_str())
                })? {
                    continue;
                }
                let key = doc::pair(rcpt.recipient_id.as_str(), rcpt.message_id.as_str());
                let previous = doc::get_json::<DeliveryReceipt>(txn, WIRE_INBOX, &key)?;
                if let Some(merged) = batch.merge_receipt(previous, rcpt) {
                    doc::put_json(txn, WIRE_INBOX, &key, &merged)?;
                    append_wire_receipt(txn, &merged)?;
                }
            }
            let mut report = batch.finish();
            if let Some(queued_at) = &queued_at {
                for (id, recipient, name) in hosted_candidates {
                    let key = doc::pair(recipient.as_str(), id.as_str());
                    let receipt = doc::get_json::<DeliveryReceipt>(txn, WIRE_INBOX, &key)?;
                    if report.admit_hosted_delivery(&id, &recipient, &name, receipt) {
                        let proof = HostedDeliveryAdmission {
                            recipient_id: recipient,
                            recipient_name: name,
                            queued_at: queued_at.clone(),
                            allow_external: false,
                        };
                        doc::put_json(txn, WIRE_AWAITING_HOSTED, id.as_str(), &proof)?;
                    }
                }
                for id in fl_core::ferrowire::unproved_peer_direct_imports(&messages, &report) {
                    doc::put_unit(txn, WIRE_PEER_INBOX_ONLY, id.as_str());
                }
            }
            Ok(report)
        })
    }

    fn prune_wire(&self, before: At) -> Result<usize, StoreError> {
        self.with_write(|txn| {
            let all_messages: Vec<WireMessage> = doc::scan_json(txn, WIRE_MESSAGES)?;
            let all_receipts = inbox_rows(txn)?;
            let to_prune: Vec<WireMessage> = all_messages
                .into_iter()
                .filter(|msg| fl_core::ferrowire::wire_message_prune_eligible(msg, &before))
                .filter(|msg| {
                    all_receipts
                        .iter()
                        .filter(|(_, _, rcpt)| rcpt.message_id == msg.id)
                        .all(|(_, _, rcpt)| {
                            matches!(rcpt.status, DeliveryStatus::Acked | DeliveryStatus::Expired)
                        })
                })
                .collect();
            let count = to_prune.len();
            if count == 0 {
                return Ok(0);
            }
            doc::raise_format(txn, FORMAT_WITH_WIRE)?;
            let pruned_ids: std::collections::BTreeSet<MessageId> =
                to_prune.iter().map(|msg| msg.id.clone()).collect();
            for msg in &to_prune {
                txn.delete(WIRE_MESSAGES, msg.id.as_str());
                txn.delete(IDS, msg.id.as_str());
                remove_wire_delivery_markers(txn, msg.id.as_str());
                txn.delete(WIRE_CLAIMED_HOSTED, msg.id.as_str());
                txn.delete(WIRE_PEER_INBOX_ONLY, msg.id.as_str());
                txn.delete(
                    WIRE_THREADS,
                    doc::pair(msg.thread_id.as_str(), msg.id.as_str()),
                );
                if let Some(ref corr) = msg.correlation_id {
                    txn.delete(WIRE_REPLIES, doc::pair(corr.as_str(), msg.id.as_str()));
                }
                if let Some(seq) = doc::take_json::<u64>(txn, WIRE_MSG_SEQ, msg.id.as_str())? {
                    txn.delete(WIRE_MSG_LOG, doc::key_u64(seq));
                }
                let recipient_keys: Vec<String> = all_receipts
                    .iter()
                    .filter(|(_, _, rcpt)| rcpt.message_id == msg.id)
                    .map(|(recipient, _, _)| recipient.clone())
                    .collect();
                for recipient in recipient_keys {
                    txn.delete(WIRE_INBOX, doc::pair(&recipient, msg.id.as_str()));
                }
            }
            let stale: Vec<u64> = doc::scan_u64::<DeliveryReceipt>(txn, WIRE_RCPT_LOG)?
                .into_iter()
                .filter_map(|(seq, rcpt)| pruned_ids.contains(&rcpt.message_id).then_some(seq))
                .collect();
            for seq in stale {
                txn.delete(WIRE_RCPT_LOG, doc::key_u64(seq));
            }
            Ok(count)
        })
    }
}

fn messages_for_pair(
    txn: &super::Txn,
    collection: &str,
    first: &str,
) -> Result<Vec<WireMessage>, StoreError> {
    let mut out = Vec::new();
    for (id, _) in txn.scan(collection) {
        let Some((left, message_id)) = doc::split_pair(&id) else {
            continue;
        };
        if left != first {
            continue;
        }
        if let Some(msg) = doc::get_json::<WireMessage>(txn, WIRE_MESSAGES, message_id)? {
            out.push(msg);
        }
    }
    out.sort_by(|a, b| a.id.cmp(&b.id));
    Ok(out)
}
