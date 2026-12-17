//! Local Unix domain socket server/client (`fl-wire.sock`) and multi-peer WebSocket relay daemon (spec §3.3, §3.4).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fl_core::at::At;
use fl_core::ferrowire::peer_sync::{
    PeerJournalIncarnation, PeerJournalPositions, PeerSyncBatch, PeerSyncCursors, PeerSyncJournal,
    PeerSyncPosition, PeerSyncProgress, positioned_terminal_warning, sanitize_for_warning,
};
use fl_core::ferrowire::{
    DeliveryReceipt, DeliveryStatus, SendWireArgs, WireFilter, WireGroupAdmission, WireGroupChange,
    WireGroupStage, WireImportReport, WireInboxItem, WireMessage, group_offer_receipts,
};
use fl_core::ids::MessageId;
use fl_core::iri::Iri;
use fl_core::store::{AgentRegistry, MessageStore, StoreError};
use serde::{Deserialize, Serialize};

use crate::dispatcher::{DispatchFailure, dispatch_selected_receipts, dispatch_with_evidence};
use crate::identity::{RouteEntry, RouteTable, VendorRoute, normalize_persona};
use crate::peer::{
    DirectDeliveryProof, PeerFrame, negotiate_peer_sync, new_peer_journal_incarnation,
};
use crate::ws::{WsError, WsOpcode, WsStream};

pub const DEFAULT_LOCAL_CONNECT_TIMEOUT: Duration = Duration::from_millis(50);

/// Longest request line the daemon reads from a local client: a send carries at most a 256 KiB
/// body, which JSON escaping can at most roughly six-fold, plus the other fields.
pub const MAX_LOCAL_REQUEST_BYTES: u64 = 2 * 1024 * 1024;

/// How many inbound peer connections may be open (handshaking or synced) at once.
pub const MAX_INBOUND_PEER_CONNECTIONS: usize = 64;

const MAX_GROUP_ROUTES: usize = 256;
const GROUP_ROUTE_REFRESH: Duration = Duration::from_secs(2);

fn valid_group_routes(names: &BTreeSet<String>) -> bool {
    names.len() <= MAX_GROUP_ROUTES
        && names
            .iter()
            .all(|name| normalize_persona(name).as_ref() == Some(name))
}

/// Lock `m`, recovering the data if a panicking thread poisoned it. The daemon's state stays
/// consistent across a panic (every update is one statement), and a poisoned lock must not turn
/// one failed connection thread into a daemon that panics on every later request.
fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Write one daemon warning line to stderr, where the daemon's other diagnostics go. A test
/// build also records the line, so a test can assert what was warned without capturing stderr.
fn warn(line: &str) {
    #[cfg(test)]
    tests::WARNINGS.with(|w| w.borrow_mut().push(line.to_string()));
    eprintln!("fl-wire: warning: {line}");
}

/// How many skipped items one legacy warning line lists before it says "and N more".
const WARN_MAX_LISTED_SKIPS: usize = 10;

/// The warning for one peer import that skipped something or failed, or `None` for a clean one.
/// Lists message ids and the reason for each skip, never a message body or its validation text.
/// The peer label and ids come from the peer, so they are escaped and cut (see
/// `sanitize_for_warning`), and at most `WARN_MAX_LISTED_SKIPS` skips are listed.
fn import_warning(
    peer: &str,
    frame: &str,
    result: &Result<WireImportReport, fl_core::store::StoreError>,
) -> Option<String> {
    let peer = sanitize_for_warning(peer);
    match result {
        Ok(report) if report.is_clean() => None,
        Ok(report) => {
            let mut skipped: Vec<String> = report
                .rejected
                .iter()
                .take(WARN_MAX_LISTED_SKIPS)
                .map(|r| {
                    format!(
                        "{} {} ({})",
                        if r.is_receipt {
                            "receipt for"
                        } else {
                            "message"
                        },
                        sanitize_for_warning(r.message_id.as_str()),
                        sanitize_for_warning(&r.reason.to_string())
                    )
                })
                .collect();
            let unlisted = report.rejected.len().saturating_sub(WARN_MAX_LISTED_SKIPS);
            if unlisted > 0 {
                skipped.push(format!("and {unlisted} more"));
            }
            Some(format!(
                "{frame} from {peer}: skipped {} item(s), imported {} message(s) and {} receipt(s): {}",
                report.rejected.len(),
                report.imported_messages,
                report.imported_receipts,
                skipped.join("; ")
            ))
        }
        Err(e) => Some(format!(
            "{frame} from {peer}: import failed: {}",
            sanitize_for_warning(&e.to_string())
        )),
    }
}

/// A claimed slot among `limit`; the slot is released on drop.
struct SlotGuard<'a> {
    counter: &'a AtomicUsize,
}

impl<'a> SlotGuard<'a> {
    fn try_claim(counter: &'a AtomicUsize, limit: usize) -> Option<Self> {
        let mut current = counter.load(Ordering::Relaxed);
        loop {
            if current >= limit {
                return None;
            }
            match counter.compare_exchange_weak(
                current,
                current + 1,
                Ordering::AcqRel,
                Ordering::Relaxed,
            ) {
                Ok(_) => return Some(Self { counter }),
                Err(seen) => current = seen,
            }
        }
    }
}

impl Drop for SlotGuard<'_> {
    fn drop(&mut self) {
        self.counter.fetch_sub(1, Ordering::AcqRel);
    }
}

pub fn default_socket_path() -> PathBuf {
    if let Some(rt) = std::env::var_os("XDG_RUNTIME_DIR") {
        let p = PathBuf::from(rt);
        if p.is_absolute() {
            return p.join("fl-wire.sock");
        }
    }
    if let Some(home) = std::env::var_os("HOME") {
        let p = PathBuf::from(home);
        if p.is_absolute() {
            return p.join(".cache").join("fl").join("wire.sock");
        }
    }
    PathBuf::from("/tmp/fl-wire.sock")
}

fn now_at() -> At {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    At::from_unix_millis(millis)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum LocalRequest {
    Send {
        args: SendWireArgs,
    },
    Read {
        filter: WireFilter,
        ack: bool,
    },
    Ack {
        message_ids: Vec<MessageId>,
        recipient: String,
    },
    RegisterRoute {
        persona: String,
        route: VendorRoute,
    },
    Subscribe {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recipient: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        correlation_id: Option<MessageId>,
    },
    Status,
    Shutdown,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
#[allow(
    clippy::large_enum_variant,
    reason = "LocalResponse::Sent exposes WireMessage by value in the public API"
)]
pub enum LocalResponse {
    Sent {
        message: WireMessage,
        receipts: Vec<DeliveryReceipt>,
    },
    Inbox {
        items: Vec<WireInboxItem>,
    },
    Acked {
        receipts: Vec<DeliveryReceipt>,
    },
    RouteRegistered,
    Subscribed,
    Status(DaemonStatus),
    ShuttingDown,
    Error {
        message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub node_id: String,
    pub host: String,
    pub socket_path: PathBuf,
    pub listen_addr: Option<String>,
    pub connected_peers: Vec<String>,
    pub routes: Vec<RouteEntry>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum LocalEvent {
    Message { message: WireMessage },
    Receipt { receipt: DeliveryReceipt },
}

pub struct LocalClient {
    reader: BufReader<UnixStream>,
    writer: UnixStream,
}

impl LocalClient {
    pub fn connect(socket_path: &Path, timeout: Duration) -> io::Result<Self> {
        let stream = UnixStream::connect(socket_path)?;
        stream.set_read_timeout(Some(timeout))?;
        stream.set_write_timeout(Some(timeout))?;
        let writer = stream.try_clone()?;
        Ok(Self {
            reader: BufReader::new(stream),
            writer,
        })
    }

    pub fn request(&mut self, req: &LocalRequest) -> Result<LocalResponse, String> {
        let mut line = serde_json::to_string(req).map_err(|e| e.to_string())?;
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
            .and_then(|()| self.writer.flush())
            .map_err(|e| e.to_string())?;
        let mut resp_line = String::new();
        let n = self
            .reader
            .read_line(&mut resp_line)
            .map_err(|e| e.to_string())?;
        if n == 0 {
            return Err("unexpected EOF from fl-wire daemon".into());
        }
        let resp: LocalResponse = serde_json::from_str(&resp_line)
            .map_err(|e| format!("invalid daemon response: {e}"))?;
        if let LocalResponse::Error { message } = resp {
            return Err(message);
        }
        Ok(resp)
    }

    pub fn subscribe(
        &mut self,
        recipient: Option<String>,
        correlation_id: Option<MessageId>,
    ) -> Result<(), String> {
        let resp = self.request(&LocalRequest::Subscribe {
            recipient,
            correlation_id,
        })?;
        match resp {
            LocalResponse::Subscribed => Ok(()),
            other => Err(format!("unexpected subscribe response: {other:?}")),
        }
    }

    pub fn wait_for_event(&mut self, timeout: Duration) -> Result<Option<LocalEvent>, String> {
        self.reader
            .get_ref()
            .set_read_timeout(Some(timeout))
            .map_err(|e| e.to_string())?;
        let mut line = String::new();
        match self.reader.read_line(&mut line) {
            Ok(0) => Ok(None),
            Ok(_) => {
                let ev: LocalEvent = serde_json::from_str(&line)
                    .map_err(|e| format!("invalid daemon event: {e}"))?;
                Ok(Some(ev))
            }
            Err(e)
                if e.kind() == io::ErrorKind::WouldBlock || e.kind() == io::ErrorKind::TimedOut =>
            {
                Ok(None)
            }
            Err(e) => Err(e.to_string()),
        }
    }
}

#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub node_id: String,
    pub host: String,
    pub socket_path: PathBuf,
    pub routes_path: Option<PathBuf>,
    pub home_override: Option<PathBuf>,
    pub listen_addr: Option<String>,
    pub peers: Vec<String>,
    pub psk: Vec<u8>,
}

struct Subscriber {
    recipient: Option<String>,
    correlation_id: Option<MessageId>,
    tx: Sender<LocalEvent>,
}

struct PeerGroupRoutes {
    remote: BTreeSet<String>,
    advertised: BTreeSet<String>,
}

struct ConnectedPeer {
    label: String,
    tx: Sender<PeerFrame>,
    sync: Option<PeerSyncProgress>,
    group_routes: Option<PeerGroupRoutes>,
}

#[derive(Default)]
struct GroupRouteDiscovery {
    state: Mutex<GroupRouteDiscoveryState>,
    changed: Condvar,
}

#[derive(Default)]
struct GroupRouteDiscoveryState {
    completed_at: Option<Instant>,
    requested: bool,
    stopped: bool,
}

impl GroupRouteDiscoveryState {
    fn is_fresh(&self) -> bool {
        self.completed_at
            .is_some_and(|at| at.elapsed() < GROUP_ROUTE_REFRESH)
    }
}

impl GroupRouteDiscovery {
    fn request_if_stale(&self, state: &mut GroupRouteDiscoveryState) {
        if !state.stopped && !state.requested && !state.is_fresh() {
            state.requested = true;
            self.changed.notify_all();
        }
    }

    fn request_refresh(&self) {
        self.request_if_stale(&mut lock(&self.state));
    }

    fn wait_for_fresh(&self, timeout: Duration) -> bool {
        let mut state = lock(&self.state);
        self.request_if_stale(&mut state);
        let (state, _) = self
            .changed
            .wait_timeout_while(state, timeout, |state| !state.stopped && !state.is_fresh())
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        !state.stopped && state.is_fresh()
    }

    fn run(&self, routes: &Mutex<RouteTable>, home_override: Option<&Path>) {
        loop {
            let state = self
                .changed
                .wait_while(lock(&self.state), |state| {
                    !state.stopped && !state.requested
                })
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if state.stopped {
                return;
            }
            drop(state);

            discover_group_routes(routes, home_override);

            let mut state = lock(&self.state);
            state.completed_at = Some(Instant::now());
            state.requested = false;
            self.changed.notify_all();
        }
    }

    fn stop(&self) {
        lock(&self.state).stopped = true;
        self.changed.notify_all();
    }
}

fn discover_group_routes(routes: &Mutex<RouteTable>, home_override: Option<&Path>) {
    let base = lock(routes).clone();
    let mut working = base.clone();
    working.discover_routes(home_override, now_at());
    lock(routes).merge_dispatch_result(&base, working);
}

struct DaemonInner<S> {
    store: Arc<S>,
    config: DaemonConfig,
    routes: Arc<Mutex<RouteTable>>,
    group_route_discovery: Arc<GroupRouteDiscovery>,
    dispatch_gate: Mutex<()>,
    /// Orders peer route updates, group recipient snapshots, imports, and announcements.
    group_mail_gate: Mutex<()>,
    peers: Mutex<BTreeMap<u64, ConnectedPeer>>,
    journal_incarnation: PeerJournalIncarnation,
    peer_sync_cursors: Mutex<PeerSyncCursors>,
    subscribers: Mutex<Vec<Subscriber>>,
    next_peer_id: Mutex<u64>,
    inbound_peers: AtomicUsize,
    shutdown: AtomicBool,
}

impl<S> DaemonInner<S>
where
    S: MessageStore + AgentRegistry + Send + Sync + 'static,
{
    fn register_peer(
        &self,
        label: String,
        tx: Sender<PeerFrame>,
        sync: Option<PeerSyncProgress>,
        group_routes: Option<PeerGroupRoutes>,
    ) -> u64 {
        let _group_mail = lock(&self.group_mail_gate);
        let mut id_guard = lock(&self.next_peer_id);
        *id_guard = id_guard.wrapping_add(1);
        let id = *id_guard;
        if let Some(progress) = &sync {
            lock(&self.peer_sync_cursors).track(progress);
        }
        lock(&self.peers).insert(
            id,
            ConnectedPeer {
                label,
                tx,
                sync,
                group_routes,
            },
        );
        id
    }

    fn unregister_peer(&self, id: u64) {
        lock(&self.peers).remove(&id);
    }

    fn broadcast_to_peers(&self, exclude_peer: Option<u64>, frame: &PeerFrame) {
        let mut peers = lock(&self.peers);
        peers.retain(|&id, peer| {
            if Some(id) == exclude_peer {
                return true;
            }
            peer.tx.send(frame.clone()).is_ok()
        });
    }

    fn notify_subscribers_message(&self, msg: &WireMessage, receipts: &[DeliveryReceipt]) {
        self.notify_subscribers_message_matching(msg, receipts, false);
    }

    fn notify_subscribers_message_matching(
        &self,
        msg: &WireMessage,
        receipts: &[DeliveryReceipt],
        recipients_only: bool,
    ) {
        let mut subs = lock(&self.subscribers);
        subs.retain(|sub| {
            let matches_corr = sub
                .correlation_id
                .as_ref()
                .is_none_or(|cid| msg.correlation_id.as_ref() == Some(cid));
            let matches_rcpt = match &sub.recipient {
                Some(recipient) => receipts.iter().any(|receipt| {
                    let name = if msg.to.is_group() {
                        receipt.recipient_name.trim()
                    } else {
                        &receipt.recipient_name
                    };
                    name.eq_ignore_ascii_case(recipient)
                }),
                None => !recipients_only,
            };
            if matches_corr && matches_rcpt {
                sub.tx
                    .send(LocalEvent::Message {
                        message: msg.clone(),
                    })
                    .is_ok()
            } else {
                true
            }
        });
    }

    fn notify_subscribers_receipt(&self, rcpt: &DeliveryReceipt) {
        let mut subs = lock(&self.subscribers);
        subs.retain(|sub| {
            if sub.correlation_id.is_some() {
                return true;
            }
            let matches_rcpt = sub
                .recipient
                .as_ref()
                .is_none_or(|r| r.eq_ignore_ascii_case(&rcpt.recipient_name));
            if matches_rcpt {
                sub.tx
                    .send(LocalEvent::Receipt {
                        receipt: rcpt.clone(),
                    })
                    .is_ok()
            } else {
                true
            }
        });
    }

    fn publish_frame(&self, message: &WireMessage, receipts: &[DeliveryReceipt]) -> PeerFrame {
        let direct_delivery_proof = message.to.is_direct().then(|| {
            self.store
                .wire_unattempted_delivery_proofs(&[&message.id])
                .unwrap_or_default()
                .pop()
                .map_or(DirectDeliveryProof::Ambiguous, |receipt| {
                    DirectDeliveryProof::Unattempted(Box::new(receipt))
                })
        });
        PeerFrame::Publish {
            group_offer: false,
            message: message.clone(),
            receipts: receipts.to_vec(),
            direct_delivery_proof,
        }
    }

    fn discover_group_routes(&self) {
        discover_group_routes(&self.routes, self.config.home_override.as_deref());
    }

    fn start_group_route_discovery(&self) {
        // Discovery may scan vendor histories. The worker holds no store or sockets, so
        // stopping the daemon can signal it without waiting for an in-progress scan.
        let discovery = Arc::clone(&self.group_route_discovery);
        let routes = Arc::clone(&self.routes);
        let home_override = self.config.home_override.clone();
        std::thread::spawn(move || discovery.run(&routes, home_override.as_deref()));
    }

    fn advertised_group_routes(&self) -> BTreeSet<String> {
        lock(&self.routes)
            .entries
            .keys()
            .filter(|name| normalize_persona(name).as_ref() == Some(name))
            .take(MAX_GROUP_ROUTES)
            .cloned()
            .collect()
    }

    fn initial_group_routes(&self, timeout: Duration) -> Result<BTreeSet<String>, WsError> {
        // An empty view is evidence only after discovery has had a chance to find routes.
        if !self.group_route_discovery.wait_for_fresh(timeout) {
            return Err(WsError::Handshake(
                "initial group route discovery unavailable".into(),
            ));
        }
        Ok(self.advertised_group_routes())
    }

    // A saturated snapshot or a peer that cannot advertise makes ownership
    // unknown. Distinct snapshots for the same authenticated daemon can occur
    // while its parallel links receive updates. Wait for them to agree.
    fn group_peer_owners<'a>(
        &self,
        peers: &'a BTreeMap<u64, ConnectedPeer>,
    ) -> Option<BTreeMap<&'a str, Option<u64>>> {
        let mut identities = BTreeMap::new();
        for (&link, peer) in peers {
            let sync = peer.sync.as_ref()?;
            let names = &peer.group_routes.as_ref()?.remote;
            if names.len() >= MAX_GROUP_ROUTES
                || sync.node_id.is_empty()
                || sync.node_id == self.config.node_id
            {
                return None;
            }
            let identity = (sync.node_id.as_str(), sync.incarnation.0);
            let (_, snapshot) = identities.entry(identity).or_insert((link, names));
            if *snapshot != names {
                return None;
            }
        }
        // A present name without a link has multiple owners.
        let mut owners = BTreeMap::new();
        for (link, names) in identities.into_values() {
            for name in names {
                owners
                    .entry(name.as_str())
                    .and_modify(|owner| *owner = None)
                    .or_insert(Some(link));
            }
        }
        Some(owners)
    }

    fn publish_live_group(
        &self,
        message: &WireMessage,
        receipts: &[DeliveryReceipt],
        group_mail: MutexGuard<'_, ()>,
    ) {
        self.discover_group_routes();
        let routes = lock(&self.routes).clone();
        let mut local_routes = BTreeMap::new();
        let mut local_offers = Vec::new();
        let mut remote_offers = BTreeMap::<u64, BTreeSet<Iri>>::new();
        let peers = lock(&self.peers);
        if let Some(owners) = self.group_peer_owners(&peers) {
            for row in group_offer_receipts(message, receipts, receipts, &now_at()) {
                let Some(name) = normalize_persona(&row.recipient_name) else {
                    continue;
                };
                match (routes.get(&name), owners.get(name.as_str())) {
                    (Some(entry), None) => {
                        local_routes.insert(row.recipient_id.clone(), entry.route.clone());
                        local_offers.push(row.clone());
                    }
                    (None, Some(Some(link))) => {
                        remote_offers
                            .entry(*link)
                            .or_default()
                            .insert(row.recipient_id.clone());
                    }
                    _ => {}
                }
            }
        }
        drop(peers);

        let claimed = if local_offers.is_empty() {
            Vec::new()
        } else {
            match self
                .store
                .claim_wire_group_deliveries(message, &local_offers, &now_at())
            {
                Ok(receipts) => receipts,
                Err(error) => {
                    warn(&format!(
                        "group delivery reservation failed: {}",
                        sanitize_for_warning(&error.to_string())
                    ));
                    Vec::new()
                }
            }
        };
        let current = match self.store.list_wire_receipts(&message.id) {
            Ok(current) => current,
            Err(_) => {
                remote_offers.clear();
                let claimed: BTreeMap<_, _> =
                    claimed.iter().map(|row| (&row.recipient_id, row)).collect();
                receipts
                    .iter()
                    .map(|row| {
                        claimed
                            .get(&row.recipient_id)
                            .copied()
                            .unwrap_or(row)
                            .clone()
                    })
                    .collect()
            }
        };
        self.notify_subscribers_message(message, &current);
        let live: BTreeSet<_> = group_offer_receipts(message, &current, receipts, &now_at())
            .into_iter()
            .map(|row| &row.recipient_id)
            .collect();
        let mut peers = lock(&self.peers);
        let history = self.publish_frame(message, &current);
        peers.retain(|link, peer| {
            let recipients: BTreeSet<_> = remote_offers
                .remove(link)
                .into_iter()
                .flatten()
                .filter(|id| live.contains(id))
                .collect();
            if recipients.is_empty() {
                return peer.tx.send(history.clone()).is_ok();
            }
            peer.tx
                .send(PeerFrame::GroupOffer {
                    message: message.clone(),
                    receipts: receipts.to_vec(),
                    recipients,
                })
                .is_ok()
                && claimed.iter().all(|receipt| {
                    peer.tx
                        .send(PeerFrame::ReceiptUpdate {
                            receipt: receipt.clone(),
                        })
                        .is_ok()
                })
        });
        drop(peers);
        drop(group_mail);
        if !claimed.is_empty() {
            let _one_at_a_time = lock(&self.dispatch_gate);
            for receipt in claimed {
                if let Some(route) = local_routes.get(&receipt.recipient_id) {
                    self.dispatch_claimed_group(message, &receipt, route);
                }
            }
        }
    }

    /// False only when an inbound claim can be returned without recording an attempt.
    fn dispatch_claimed_group(
        &self,
        message: &WireMessage,
        receipt: &DeliveryReceipt,
        route: &VendorRoute,
    ) -> bool {
        // Local sends already journaled the attempt. Inbound offers consume
        // a durable group claim before transport instead.
        let inbound = receipt.is_unattempted();
        let status = if message
            .deadline_at
            .as_ref()
            .is_some_and(|deadline| deadline <= &now_at())
        {
            DeliveryStatus::Expired
        } else {
            match dispatch_with_evidence(route, message) {
                Ok(()) if matches!(route, VendorRoute::Codex { .. }) => DeliveryStatus::Delivered,
                Ok(()) => DeliveryStatus::Acked,
                Err(DispatchFailure::WebhookConnect(_)) if inbound => return false,
                Err(_) => DeliveryStatus::Pending,
            }
        };
        let observed = self.store.update_wire_receipt_for_recipient_id(
            &message.id,
            &receipt.recipient_id,
            status,
            inbound,
            now_at(),
        );
        let receipt = observed.ok().flatten().unwrap_or_else(|| receipt.clone());
        self.notify_subscribers_receipt(&receipt);
        self.broadcast_to_peers(None, &PeerFrame::ReceiptUpdate { receipt });
        true
    }

    fn dispatch_and_propagate(&self, msg: &WireMessage, now: At) {
        self.dispatch_and_propagate_selected(msg, now, None);
    }

    fn dispatch_and_propagate_selected(
        &self,
        msg: &WireMessage,
        now: At,
        selected: Option<&BTreeSet<Iri>>,
    ) {
        // One dispatch at a time, so two threads cannot both push the same pending message. The
        // `routes` lock is held only to copy the table out and to merge it back: pushing runs
        // vendor CLIs, and `Status` and `RegisterRoute` must not wait behind one.
        let _one_at_a_time = lock(&self.dispatch_gate);
        let base = lock(&self.routes).clone();
        let mut working = base.clone();
        let updated = dispatch_selected_receipts(
            self.store.as_ref(),
            &mut working,
            self.config.home_override.as_deref(),
            msg,
            now,
            selected,
        );
        // Discovery inside the dispatch also prunes dead routes; carry those removals back.
        lock(&self.routes).merge_dispatch_result(&base, working);
        for rcpt in updated {
            self.notify_subscribers_receipt(&rcpt);
            self.broadcast_to_peers(None, &PeerFrame::ReceiptUpdate { receipt: rcpt });
        }
    }

    fn dispatch_pending_for_persona(&self, persona: &str, now: At) {
        let filter = WireFilter {
            recipient: Some(persona.to_string()),
            unread_only: true,
            thread_id: None,
            correlation_id: None,
            limit: None,
        };
        if let Ok(items) = self.store.list_wire_inbox(&filter) {
            for item in items {
                self.dispatch_and_propagate(&item.message, now.clone());
            }
        }
    }

    fn handle_local_request(
        &self,
        req: LocalRequest,
    ) -> (LocalResponse, Option<Receiver<LocalEvent>>) {
        let now = now_at();
        match req {
            LocalRequest::Send { mut args } => {
                if args.sender_host.is_none() {
                    args.sender_host = Some(self.config.host.clone());
                }
                let group_mail = args.to.is_group().then(|| lock(&self.group_mail_gate));
                let accepted = if args.to.is_direct() {
                    self.store.send_wire_awaiting_daemon(args)
                } else {
                    self.store.send_wire(args)
                };
                match accepted {
                    Ok((msg, receipts)) => {
                        if let Some(group_mail) = group_mail {
                            self.publish_live_group(&msg, &receipts, group_mail);
                        } else {
                            self.notify_subscribers_message(&msg, &receipts);
                            self.broadcast_to_peers(None, &self.publish_frame(&msg, &receipts));
                            self.dispatch_and_propagate(&msg, now);
                        }
                        let latest_receipts =
                            self.store.list_wire_receipts(&msg.id).unwrap_or(receipts);
                        (
                            LocalResponse::Sent {
                                message: msg,
                                receipts: latest_receipts,
                            },
                            None,
                        )
                    }
                    Err(e) => (
                        LocalResponse::Error {
                            message: e.to_string(),
                        },
                        None,
                    ),
                }
            }
            LocalRequest::Read { filter, ack } => match self.store.list_wire_inbox(&filter) {
                Ok(mut items) => {
                    if ack && let Some(ref rec) = filter.recipient {
                        for item in &mut items {
                            if item.receipt.status != DeliveryStatus::Acked
                                && let Ok(Some(updated)) = self.store.update_wire_receipt(
                                    &item.message.id,
                                    rec,
                                    DeliveryStatus::Acked,
                                    false,
                                    now.clone(),
                                )
                            {
                                item.receipt = updated.clone();
                                self.notify_subscribers_receipt(&updated);
                                self.broadcast_to_peers(
                                    None,
                                    &PeerFrame::ReceiptUpdate { receipt: updated },
                                );
                            }
                        }
                    }
                    (LocalResponse::Inbox { items }, None)
                }
                Err(e) => (
                    LocalResponse::Error {
                        message: e.to_string(),
                    },
                    None,
                ),
            },
            LocalRequest::Ack {
                message_ids,
                recipient,
            } => {
                let mut out = Vec::new();
                for mid in message_ids {
                    match self.store.update_wire_receipt(
                        &mid,
                        &recipient,
                        DeliveryStatus::Acked,
                        false,
                        now.clone(),
                    ) {
                        Ok(Some(rcpt)) => {
                            self.notify_subscribers_receipt(&rcpt);
                            self.broadcast_to_peers(
                                None,
                                &PeerFrame::ReceiptUpdate {
                                    receipt: rcpt.clone(),
                                },
                            );
                            out.push(rcpt);
                        }
                        Ok(None) => {}
                        Err(e) => {
                            return (
                                LocalResponse::Error {
                                    message: e.to_string(),
                                },
                                None,
                            );
                        }
                    }
                }
                (LocalResponse::Acked { receipts: out }, None)
            }
            LocalRequest::RegisterRoute { persona, route } => {
                {
                    let mut routes = lock(&self.routes);
                    routes.upsert(&persona, route, now.clone());
                    let _ = routes.save(self.config.routes_path.as_deref());
                }
                self.dispatch_pending_for_persona(&persona, now);
                (LocalResponse::RouteRegistered, None)
            }
            LocalRequest::Subscribe {
                recipient,
                correlation_id,
            } => {
                let (tx, rx) = mpsc::channel();
                let norm_rcpt = recipient.as_deref().and_then(normalize_persona);
                lock(&self.subscribers).push(Subscriber {
                    recipient: norm_rcpt,
                    correlation_id,
                    tx,
                });
                (LocalResponse::Subscribed, Some(rx))
            }
            LocalRequest::Status => {
                let connected_peers = lock(&self.peers)
                    .values()
                    .map(|peer| peer.label.clone())
                    .collect();
                let routes = lock(&self.routes).entries.values().cloned().collect();
                (
                    LocalResponse::Status(DaemonStatus {
                        node_id: self.config.node_id.clone(),
                        host: self.config.host.clone(),
                        socket_path: self.config.socket_path.clone(),
                        listen_addr: self.config.listen_addr.clone(),
                        connected_peers,
                        routes,
                    }),
                    None,
                )
            }
            LocalRequest::Shutdown => {
                self.shutdown.store(true, Ordering::SeqCst);
                (LocalResponse::ShuttingDown, None)
            }
        }
    }

    fn register_peer_with_catchup(
        &self,
        hs: crate::peer::PeerHandshakeOutcome,
        sync: Option<PeerSyncProgress>,
        group_routes: Option<PeerGroupRoutes>,
    ) -> Result<(u64, Vec<PeerFrame>, Receiver<PeerFrame>), StoreError> {
        let positioned = sync.is_some();
        let after = if positioned {
            (
                hs.remote_last_msg_seq,
                hs.remote_last_rcpt_seq,
                hs.remote_last_agent_seq,
            )
                .into()
        } else {
            // Legacy receivers can advertise offsets from their own journals.
            PeerJournalPositions::default()
        };
        let (tx, rx) = mpsc::channel::<PeerFrame>();
        let peer_label = format!("{}@{}", hs.remote_node_id, hs.remote_host);
        // Subscribe the live queue before snapshotting. Rows committed during
        // capture can appear twice, so catch-up drains first and imports deduplicate.
        let peer_id = self.register_peer(peer_label, tx, sync, group_routes);
        let journal = match PeerSyncJournal::capture(self.store.as_ref(), after) {
            Ok(journal) => journal,
            Err(error) => {
                self.unregister_peer(peer_id);
                return Err(error);
            }
        };
        let catchup = journal
            .into_batches(after)
            .into_iter()
            .map(|(position, batch)| PeerFrame::catch_up(batch, positioned.then_some(position)))
            .collect();
        Ok((peer_id, catchup, rx))
    }

    fn handle_peer_connection(&self, mut ws: WsStream) -> Result<(), WsError> {
        let (hs, sync, group_handoff) = negotiate_peer_sync(
            &mut ws,
            &self.config.node_id,
            &self.config.host,
            &self.config.psk,
            self.journal_incarnation,
            |remote_node_id, incarnation| {
                lock(&self.peer_sync_cursors)
                    .position(remote_node_id, incarnation)
                    .unwrap_or_default()
                    .into_cursors()
            },
        )?;
        let mut advertised = group_handoff
            .then(|| self.initial_group_routes(crate::peer::HANDSHAKE_TIMEOUT))
            .transpose()?;
        let group_routes = if let Some(names) = &advertised {
            ws.set_read_timeout(Some(crate::peer::HANDSHAKE_TIMEOUT))?;
            ws.send_json(&PeerFrame::GroupRoutes {
                names: names.clone(),
            })?;
            let PeerFrame::GroupRoutes { names: remote } = ws.recv_json()? else {
                return Err(WsError::Protocol("expected initial group routes".into()));
            };
            if !valid_group_routes(&remote) {
                return Err(WsError::Protocol("invalid initial group routes".into()));
            }
            Some(PeerGroupRoutes {
                remote,
                advertised: names.clone(),
            })
        } else {
            None
        };
        ws.enter_peer_mode()?;
        let (peer_id, catchup, rx) = self
            .register_peer_with_catchup(hs, sync, group_routes)
            .map_err(|error| {
                warn(&format!(
                    "peer catch-up snapshot failed: {}",
                    sanitize_for_warning(&error.to_string())
                ));
                WsError::Io(io::Error::other(error))
            })?;
        let mut catchup = catchup.into_iter();
        let mut last_ping = Instant::now();
        let mut last_group_refresh = Instant::now();
        let mut pending = None;
        let mut pending_pong: Option<Vec<u8>> = None;
        let mut closing = None;
        let mut close_queued = false;

        let res = loop {
            // We ping every PEER_PING_INTERVAL; a live peer answers with a pong. Silence for
            // PEER_READ_TIMEOUT means the connection is dead (or the peer is hung).
            if closing.is_none() {
                if self.shutdown.load(Ordering::SeqCst) {
                    closing = Some(Ok(()));
                } else if ws.idle_for() >= crate::peer::PEER_READ_TIMEOUT {
                    closing = Some(Err(WsError::Io(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "peer sent nothing for the read timeout",
                    ))));
                }
            }

            // Never interrupt an encoded frame with another frame, even for Pong or Close.
            if pending.is_none() {
                if close_queued && let Some(result) = closing.take() {
                    break result;
                }
                let next = if closing.is_some() {
                    close_queued = true;
                    ws.prepare_peer_write(WsOpcode::Close, &[]).map(Some)
                } else if let Some(payload) = pending_pong.take() {
                    ws.prepare_peer_write(WsOpcode::Pong, &payload).map(Some)
                } else if last_ping.elapsed() >= crate::peer::PEER_PING_INTERVAL {
                    last_ping = Instant::now();
                    ws.prepare_peer_write(WsOpcode::Ping, b"ka").map(Some)
                } else {
                    // Catch-up frames always go first, even when live updates are queued.
                    catchup
                        .next()
                        .or_else(|| {
                            let previous = advertised.as_mut()?;
                            if last_group_refresh.elapsed() < GROUP_ROUTE_REFRESH {
                                return None;
                            }
                            last_group_refresh = Instant::now();
                            self.group_route_discovery.request_refresh();
                            let names = self.advertised_group_routes();
                            if *previous == names {
                                return None;
                            }
                            previous.clone_from(&names);
                            if let Some(routes) = lock(&self.peers)
                                .get_mut(&peer_id)
                                .and_then(|peer| peer.group_routes.as_mut())
                            {
                                routes.advertised.clone_from(&names);
                            }
                            Some(PeerFrame::GroupRoutes { names })
                        })
                        .or_else(|| rx.try_recv().ok())
                        .map(|frame| ws.prepare_peer_json(&frame))
                        .transpose()
                };
                pending = match next {
                    Ok(next) => next,
                    Err(error) => break closing.unwrap_or(Err(error)),
                };
            }

            let wrote = match ws.advance_peer_write(&mut pending, crate::peer::HANDSHAKE_TIMEOUT) {
                Ok(wrote) => wrote,
                Err(error) => break closing.unwrap_or(Err(error)),
            };
            let read = match ws.read_peer_frame() {
                Ok(frame) => {
                    if closing.is_none() {
                        match frame.opcode {
                            WsOpcode::Text | WsOpcode::Binary => {
                                let incoming = match serde_json::from_slice(&frame.payload) {
                                    Ok(incoming) => incoming,
                                    Err(error) => break Err(error.into()),
                                };
                                if self.process_incoming_peer_frame(peer_id, incoming).is_err() {
                                    // Later batches cannot advance the cursor past a failed import.
                                    break Err(WsError::Io(io::Error::other(
                                        "could not process the peer frame",
                                    )));
                                }
                            }
                            WsOpcode::Ping => pending_pong = Some(frame.payload),
                            WsOpcode::Pong => {}
                            WsOpcode::Close => closing = Some(Ok(())),
                            WsOpcode::Continuation => {
                                break Err(WsError::Protocol(
                                    "unexpected fragmented continuation frame".into(),
                                ));
                            }
                        }
                    }
                    true
                }
                Err(WsError::Io(ref error))
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                    ) =>
                {
                    false
                }
                Err(WsError::Closed) => break closing.unwrap_or(Ok(())),
                Err(error) => break closing.unwrap_or(Err(error)),
            };
            if !wrote && !read {
                std::thread::sleep(Duration::from_millis(10));
            }
        };

        self.unregister_peer(peer_id);
        res
    }

    fn peer_label(&self, id: u64) -> String {
        lock(&self.peers)
            .get(&id)
            .map(|peer| peer.label.clone())
            .unwrap_or_else(|| format!("peer #{id}"))
    }

    fn verify_peer_sync_position(
        &self,
        peer_id: u64,
        position: PeerSyncPosition,
        batch: &PeerSyncBatch,
    ) -> Result<(), StoreError> {
        let peers = lock(&self.peers);
        let sync = peers
            .get(&peer_id)
            .and_then(|peer| peer.sync.as_ref())
            .ok_or_else(|| {
                StoreError::InvalidState("peer did not negotiate positioned catch-up".into())
            })?;
        position.verify(sync.confirmed, batch)
    }

    fn confirm_peer_sync_position(&self, peer_id: u64, confirmed: PeerJournalPositions) {
        let mut peers = lock(&self.peers);
        let Some(sync) = peers.get_mut(&peer_id).and_then(|peer| peer.sync.as_mut()) else {
            return;
        };
        sync.confirmed = confirmed;
        lock(&self.peer_sync_cursors).confirm(sync);
    }

    /// Warn about a peer import that skipped an item or failed.
    fn warn_on_import(
        &self,
        from_peer_id: u64,
        frame: &str,
        result: &Result<WireImportReport, fl_core::store::StoreError>,
    ) {
        let peer = self.peer_label(from_peer_id);
        if let Some(line) = import_warning(&peer, frame, result) {
            warn(&line);
        }
    }

    fn announce_imported_messages<'a>(
        &self,
        from_peer_id: u64,
        messages: &'a [WireMessage],
        report: &WireImportReport,
    ) -> Vec<&'a WireMessage> {
        let mut announced = BTreeSet::new();
        let mut dispatches = Vec::new();
        for message in messages {
            let new = report.new_legacy.contains(&message.id)
                || report
                    .tree
                    .get(&message.id)
                    .is_some_and(|entry| entry.new_message);
            if !new || report.rejects_message(&message.id) || !announced.insert(&message.id) {
                continue;
            }

            let receipts = if let Some(tree) = report.tree.get(&message.id) {
                tree.receipts
                    .values()
                    .map(|change| change.committed.clone())
                    .collect()
            } else {
                self.store
                    .list_wire_receipts(&message.id)
                    .unwrap_or_default()
            };
            self.notify_subscribers_message(message, &receipts);
            self.broadcast_to_peers(Some(from_peer_id), &self.publish_frame(message, &receipts));
            if message.to.is_tree() || report.hosted_delivery.contains(&message.id) {
                dispatches.push(message);
            }
        }
        dispatches
    }

    fn dispatch_imported_messages(
        &self,
        dispatches: Vec<&WireMessage>,
        report: &WireImportReport,
        now: &At,
    ) {
        for message in dispatches {
            if let Some(tree) = report.tree.get(&message.id) {
                let recipients: BTreeSet<_> = tree.receipts.keys().cloned().collect();
                if !recipients.is_empty() {
                    self.dispatch_and_propagate_selected(message, now.clone(), Some(&recipients));
                }
            } else {
                self.dispatch_and_propagate(message, now.clone());
            }
        }
    }

    fn relay_existing_tree_receipts(&self, from_peer_id: u64, report: &WireImportReport, now: &At) {
        for tree in report.tree.values().filter(|tree| !tree.new_message) {
            let added: Vec<_> = tree
                .receipts
                .values()
                .filter(|change| change.previous.is_none())
                .map(|change| change.committed.clone())
                .collect();
            if !added.is_empty() {
                self.notify_subscribers_message_matching(&tree.message, &added, true);
            }
            for change in tree.receipts.values() {
                self.broadcast_to_peers(
                    Some(from_peer_id),
                    &PeerFrame::ReceiptUpdate {
                        receipt: change.committed.clone(),
                    },
                );
            }
            let delivery_keys: BTreeSet<_> = added
                .into_iter()
                .filter(|receipt| {
                    !matches!(
                        receipt.status,
                        DeliveryStatus::Acked | DeliveryStatus::Expired
                    )
                })
                .map(|receipt| receipt.recipient_id)
                .collect();
            if !delivery_keys.is_empty() {
                self.dispatch_and_propagate_selected(
                    &tree.message,
                    now.clone(),
                    Some(&delivery_keys),
                );
            }
        }
    }

    fn announce_new_group_recipients(
        &self,
        message: &WireMessage,
        previous: &[DeliveryReceipt],
        report: &WireImportReport,
    ) {
        let added: Vec<_> = report
            .legacy_receipt_changes
            .values()
            .filter(|receipt| {
                receipt.message_id == message.id
                    && !previous.iter().any(|prior| {
                        prior
                            .recipient_name
                            .trim()
                            .eq_ignore_ascii_case(receipt.recipient_name.trim())
                    })
            })
            .cloned()
            .collect();
        if !added.is_empty() {
            self.notify_subscribers_message_matching(message, &added, true);
        }
    }

    fn import_peer_sync_batch(
        &self,
        from_peer_id: u64,
        batch: PeerSyncBatch,
        position: Option<PeerSyncPosition>,
        now: At,
    ) -> Result<(), StoreError> {
        if let Some(position) = position
            && let Err(error) = self.verify_peer_sync_position(from_peer_id, position, &batch)
        {
            let peer = sanitize_for_warning(&self.peer_label(from_peer_id));
            warn(&format!("PositionedSyncBatch from {peer}: {error}"));
            return Err(error);
        }
        let PeerSyncBatch {
            registry_events,
            messages,
            receipts,
            direct_delivery_proofs,
        } = batch;
        if !registry_events.is_empty() {
            if let Err(error) = self.store.import_registry_events(&registry_events) {
                let peer = sanitize_for_warning(&self.peer_label(from_peer_id));
                warn(&format!(
                    "SyncBatch from {peer}: registry import failed: {}",
                    sanitize_for_warning(&error.to_string())
                ));
                return Err(error);
            }
            if let Some(position) = position {
                self.confirm_peer_sync_position(
                    from_peer_id,
                    PeerJournalPositions {
                        registrations: position.through.registrations,
                        ..position.after
                    },
                );
            }
        }
        let group_mail = lock(&self.group_mail_gate);
        // Receipts can complete a group envelope imported by an earlier batch
        // or by a simultaneous live link. Capture each existing recipient set
        // before the store merges the split rows.
        let previous_groups: Vec<_> = receipts
            .iter()
            .map(|receipt| &receipt.message_id)
            .collect::<BTreeSet<_>>()
            .into_iter()
            .filter_map(|id| {
                let message = self.store.get_wire_message(id).ok().flatten()?;
                if !message.to.is_group() {
                    return None;
                }
                let previous = self.store.list_wire_receipts(id).ok()?;
                Some((message, previous))
            })
            .collect();
        let imported = self.store.import_peer_wire_batch(
            &messages,
            &receipts,
            direct_delivery_proofs.as_deref().unwrap_or_default(),
            now.clone(),
        );
        // A confirmed message prefix makes missing receipt envelopes terminal.
        if position.is_none() || imported.is_err() {
            let frame = if position.is_some() {
                "PositionedSyncBatch"
            } else {
                "SyncBatch"
            };
            self.warn_on_import(from_peer_id, frame, &imported);
        }
        let report = imported?;
        if let Some(position) = position {
            let peer = self.peer_label(from_peer_id);
            for rejection in &report.rejected {
                warn(&positioned_terminal_warning(&peer, rejection));
            }
            self.confirm_peer_sync_position(from_peer_id, position.through);
        }
        let dispatches = self.announce_imported_messages(from_peer_id, &messages, &report);
        for (message, previous) in previous_groups {
            self.announce_new_group_recipients(&message, &previous, &report);
        }
        drop(group_mail);
        if position.is_some() {
            for receipt in report.legacy_receipt_changes.values().chain(
                report
                    .tree
                    .values()
                    .flat_map(|tree| tree.receipts.values().map(|change| &change.committed)),
            ) {
                self.notify_subscribers_receipt(receipt);
            }
        } else {
            for receipt in &receipts {
                if !report.rejects(&receipt.message_id) {
                    self.notify_subscribers_receipt(receipt);
                }
            }
        }
        self.relay_existing_tree_receipts(from_peer_id, &report, &now);
        self.dispatch_imported_messages(dispatches, &report, &now);
        Ok(())
    }

    fn accept_group_offer(
        &self,
        from_peer_id: u64,
        message: WireMessage,
        receipts: Vec<DeliveryReceipt>,
        recipients: BTreeSet<Iri>,
        now: At,
    ) -> Result<(), StoreError> {
        // A concurrent replay must not acknowledge a claim while its worker
        // can still prove zero submission and restore it. Take this gate first
        // so waiting for transport never holds up group imports.
        let _one_at_a_time = lock(&self.dispatch_gate);
        let group_mail = lock(&self.group_mail_gate);
        let advertised = lock(&self.peers)
            .get(&from_peer_id)
            .and_then(|peer| peer.group_routes.as_ref())
            .map(|routes| routes.advertised.clone())
            .ok_or_else(|| StoreError::InvalidState("group handoff was not negotiated".into()))?;
        let evidence: BTreeMap<_, _> = receipts
            .iter()
            .map(|row| (&row.recipient_id, row))
            .collect();
        if !message.to.is_group()
            || recipients.is_empty()
            || receipts.iter().any(|row| row.message_id != message.id)
            || evidence.len() != receipts.len()
            || recipients.iter().any(|id| !evidence.contains_key(id))
        {
            return Err(StoreError::InvalidState(
                "invalid group offer envelope".into(),
            ));
        }

        let previous = match self.store.list_wire_receipts(&message.id) {
            Ok(receipts) => receipts,
            Err(StoreError::MessageNotFound(_)) => Vec::new(),
            Err(error) => return Err(error),
        };
        let saved: BTreeMap<_, _> = previous
            .iter()
            .map(|row| (&row.recipient_id, row))
            .collect();
        let conflicts_with_history = |row: &DeliveryReceipt| {
            saved
                .get(&row.recipient_id)
                .is_some_and(|saved| *saved != row)
        };
        // An offer may accompany identical history or supply missing rows.
        // Preserve any conflicting selected snapshot so a replay cannot turn
        // an inexact match into delivery authorization via receipt merging.
        let history: Vec<_> = receipts
            .iter()
            .filter(|row| {
                !row.is_unattempted()
                    || !recipients.contains(&row.recipient_id)
                    || !conflicts_with_history(row)
            })
            .cloned()
            .collect();
        let messages = std::slice::from_ref(&message);
        let imported = self
            .store
            .import_peer_wire_batch(messages, &history, &[], now.clone());
        self.warn_on_import(from_peer_id, "GroupOffer", &imported);
        let report = imported?;
        let clean = report.is_clean();
        self.announce_imported_messages(from_peer_id, messages, &report);
        if !report.new_legacy.contains(&message.id) && !report.rejects_message(&message.id) {
            self.announce_new_group_recipients(&message, &previous, &report);
            for receipt in report.legacy_receipt_changes.into_values() {
                self.notify_subscribers_receipt(&receipt);
                self.broadcast_to_peers(Some(from_peer_id), &PeerFrame::ReceiptUpdate { receipt });
            }
        }
        if !clean {
            return Ok(());
        }

        // GroupAccepted releases every recipient pinned to this node. Only
        // delivered or terminal rows can be discharged without local ownership.
        let current = self.store.list_wire_receipts(&message.id)?;
        let rows: BTreeMap<_, _> = current.iter().map(|row| (&row.recipient_id, row)).collect();
        let mut pending = BTreeMap::new();
        let mut exact = true;
        for id in &recipients {
            let Some(row) = rows.get(id).copied() else {
                return Ok(());
            };
            let offered = evidence[id];
            if row.recipient_name != offered.recipient_name {
                return Ok(());
            }
            if row.status == DeliveryStatus::Pending {
                if row.is_unattempted() && !offered.is_unattempted() {
                    return Ok(());
                }
                pending.insert(id.clone(), offered);
                exact &= row == offered && !conflicts_with_history(row);
            }
        }

        let mut local_routes = BTreeMap::new();
        let mut local_offers = Vec::new();
        if !pending.is_empty() && advertised.len() < MAX_GROUP_ROUTES {
            self.discover_group_routes();
            let routes = lock(&self.routes);
            // A zero-submission restore can advance the mailbox timestamp.
            // Only Confirm against the original offer can authorize that row.
            let candidates = if exact { &receipts } else { &current };
            for row in group_offer_receipts(&message, &current, candidates, &now_at()) {
                if pending.contains_key(&row.recipient_id)
                    && let Some(name) = normalize_persona(&row.recipient_name)
                    && advertised.contains(&name)
                    && let Some(entry) = routes.get(&name)
                {
                    local_routes.insert(row.recipient_id.clone(), entry.route.clone());
                    local_offers.push(row.clone());
                }
            }
        }
        let reserved = if exact && !pending.is_empty() && local_offers.len() == pending.len() {
            let mut local =
                WireGroupAdmission::pending(&message, &local_offers, WireGroupStage::Local);
            local.queued_at = now;
            local.offered_at = local_offers
                .iter()
                .map(|r| (r.recipient_id.clone(), r.updated_at.clone()))
                .collect();
            self.store.change_wire_group_admission(
                &message.id,
                WireGroupChange::Reserve {
                    expected: None,
                    local: &local,
                },
            )?
        } else {
            false
        };
        if !pending.is_empty() && !reserved {
            if !self.store.change_wire_group_admission(
                &message.id,
                WireGroupChange::Confirm {
                    pending: &pending,
                    require_original: !exact,
                },
            )? {
                return Ok(());
            }
            // Confirm proves ownership, including consumed claims. The store
            // omits exhausted partitions. Standalone has no drain for the
            // remaining reservations, so each needs a live route on replay.
            let open = self
                .store
                .list_wire_delivery_admissions()?
                .into_iter()
                .find(|entry| entry.message_id == message.id)
                .and_then(|entry| entry.group);
            pending.retain(|id, _| {
                open.as_ref()
                    .is_some_and(|group| group.recipients.contains_key(id))
            });
            local_offers.retain(|row| pending.contains_key(&row.recipient_id));
            if local_offers.len() != pending.len() {
                return Ok(());
            }
        }
        drop(group_mail);
        let mut complete = true;
        for row in local_offers {
            let route = &local_routes[&row.recipient_id];
            // Consume each claim immediately before its own transport. A
            // later store error cannot abandon any earlier unattempted rows.
            #[cfg(test)]
            tests::before_group_claim()?;
            if !self
                .store
                .change_wire_group_admission(&message.id, WireGroupChange::Claim(&row, None))?
            {
                return Ok(());
            }
            if !self.dispatch_claimed_group(&message, &row, route) {
                // Leave the original Pending(0) evidence intact for replay.
                self.store
                    .change_wire_group_admission(&message.id, WireGroupChange::RestoreZero(&row))?;
                complete = false;
            }
        }
        if complete && let Some(peer) = lock(&self.peers).get(&from_peer_id) {
            let _ = peer.tx.send(PeerFrame::GroupAccepted {
                message_id: message.id.clone(),
            });
        }
        Ok(())
    }

    fn process_incoming_peer_frame(
        &self,
        from_peer_id: u64,
        frame: PeerFrame,
    ) -> Result<(), fl_core::store::StoreError> {
        let now = now_at();
        match frame {
            PeerFrame::GroupRoutes { names } => {
                let _group_mail = lock(&self.group_mail_gate);
                if !valid_group_routes(&names) {
                    return Err(StoreError::InvalidState("invalid group routes".into()));
                }
                let mut peers = lock(&self.peers);
                let routes = peers
                    .get_mut(&from_peer_id)
                    .and_then(|peer| peer.group_routes.as_mut())
                    .ok_or_else(|| {
                        StoreError::InvalidState("group handoff was not negotiated".into())
                    })?;
                routes.remote = names;
            }
            PeerFrame::GroupOffer {
                message,
                receipts,
                recipients,
            } => {
                self.accept_group_offer(from_peer_id, message, receipts, recipients, now)?;
            }
            PeerFrame::GroupAccepted { .. } => {
                if !lock(&self.peers)
                    .get(&from_peer_id)
                    .is_some_and(|peer| peer.group_routes.is_some())
                {
                    return Err(StoreError::InvalidState(
                        "group handoff was not negotiated".into(),
                    ));
                }
            }
            PeerFrame::SyncBatch {
                registry_events,
                messages,
                receipts,
                direct_delivery_proofs,
            } => self.import_peer_sync_batch(
                from_peer_id,
                PeerSyncBatch {
                    registry_events,
                    messages,
                    receipts,
                    direct_delivery_proofs,
                },
                None,
                now,
            )?,
            PeerFrame::PositionedSyncBatch { position, batch } => {
                self.import_peer_sync_batch(from_peer_id, batch, Some(position), now)?;
            }
            PeerFrame::Publish {
                group_offer: _,
                message,
                receipts,
                direct_delivery_proof,
            } => {
                let group_mail = message.to.is_group().then(|| lock(&self.group_mail_gate));
                let previous_group = group_mail
                    .as_ref()
                    .and_then(|_| self.store.list_wire_receipts(&message.id).ok());
                let proof = match &direct_delivery_proof {
                    Some(DirectDeliveryProof::Unattempted(receipt)) => {
                        std::slice::from_ref(receipt.as_ref())
                    }
                    Some(DirectDeliveryProof::Ambiguous) | None => &[],
                };
                let messages = std::slice::from_ref(&message);
                let imported =
                    self.store
                        .import_peer_wire_batch(messages, &receipts, proof, now.clone());
                self.warn_on_import(from_peer_id, "Publish", &imported);
                if let Ok(report) = imported {
                    let dispatches =
                        self.announce_imported_messages(from_peer_id, messages, &report);
                    if let Some(previous) = previous_group
                        && !report.new_legacy.contains(&message.id)
                        && !report.rejects_message(&message.id)
                    {
                        self.announce_new_group_recipients(&message, &previous, &report);
                    }
                    drop(group_mail);
                    self.relay_existing_tree_receipts(from_peer_id, &report, &now);
                    self.dispatch_imported_messages(dispatches, &report, &now);
                }
            }
            PeerFrame::ReceiptUpdate { receipt } => {
                let group_mail = lock(&self.group_mail_gate);
                let previous = self.store.list_wire_receipts(&receipt.message_id);
                let imported = self
                    .store
                    .import_wire_batch(&[], std::slice::from_ref(&receipt));
                self.warn_on_import(from_peer_id, "ReceiptUpdate", &imported);
                if let Ok(report) = imported {
                    if let Some(tree) = report.tree.get(&receipt.message_id) {
                        drop(group_mail);
                        for change in tree.receipts.values() {
                            self.notify_subscribers_receipt(&change.committed);
                        }
                        self.relay_existing_tree_receipts(from_peer_id, &report, &now);
                    } else if let Ok(Some(message)) =
                        self.store.get_wire_message(&receipt.message_id)
                        && message.to.is_group()
                    {
                        if let Ok(previous) = &previous {
                            self.announce_new_group_recipients(&message, previous, &report);
                        }
                        for receipt in report.legacy_receipt_changes.into_values() {
                            self.notify_subscribers_receipt(&receipt);
                            self.broadcast_to_peers(
                                Some(from_peer_id),
                                &PeerFrame::ReceiptUpdate { receipt },
                            );
                        }
                    } else {
                        drop(group_mail);
                        let prev_rank = previous
                            .ok()
                            .and_then(|list| {
                                list.into_iter()
                                    .find(|r| {
                                        r.recipient_id == receipt.recipient_id
                                            || r.recipient_name == receipt.recipient_name
                                    })
                                    .map(|r| r.status.rank())
                            })
                            .unwrap_or(0);
                        if report.is_clean() && receipt.status.rank() > prev_rank {
                            self.notify_subscribers_receipt(&receipt);
                            self.broadcast_to_peers(
                                Some(from_peer_id),
                                &PeerFrame::ReceiptUpdate { receipt },
                            );
                        }
                    }
                }
            }
            PeerFrame::RegistryUpdate { event } => {
                if self
                    .store
                    .import_registry_events(std::slice::from_ref(&event))
                    .is_ok()
                {
                    self.broadcast_to_peers(
                        Some(from_peer_id),
                        &PeerFrame::RegistryUpdate { event },
                    );
                }
            }
            PeerFrame::Challenge { .. } | PeerFrame::Auth { .. } => {}
        }
        Ok(())
    }
}

pub struct DaemonHandle {
    socket_path: PathBuf,
    listen_addr: Option<String>,
    shutdown: Arc<AtomicBool>,
    join_handle: Option<std::thread::JoinHandle<()>>,
    group_route_discovery: Arc<GroupRouteDiscovery>,
}

impl DaemonHandle {
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn listen_addr(&self) -> Option<&str> {
        self.listen_addr.as_deref()
    }

    pub fn stop(&mut self) {
        self.shutdown.store(true, Ordering::SeqCst);
        self.group_route_discovery.stop();
        let _ = UnixStream::connect(&self.socket_path);
        if let Some(ref addr) = self.listen_addr {
            let _ = TcpStream::connect(addr);
        }
        if let Some(h) = self.join_handle.take() {
            let _ = h.join();
        }
        let _ = fs::remove_file(&self.socket_path);
    }
}

impl Drop for DaemonHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

pub fn spawn_daemon<S>(store: Arc<S>, mut config: DaemonConfig) -> io::Result<DaemonHandle>
where
    S: MessageStore + AgentRegistry + Send + Sync + 'static,
{
    if config.psk.is_empty() && (config.listen_addr.is_some() || !config.peers.is_empty()) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "a daemon that listens for or dials peers needs a non-empty pre-shared key",
        ));
    }
    let journal_incarnation = new_peer_journal_incarnation()?;
    if let Some(parent) = config.socket_path.parent() {
        fs::create_dir_all(parent)?;
    }
    if let Ok(meta) = fs::symlink_metadata(&config.socket_path) {
        use std::os::unix::fs::FileTypeExt;
        if !meta.file_type().is_socket() {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                format!(
                    "{} exists and is not a socket; refusing to remove it",
                    config.socket_path.display()
                ),
            ));
        }
    }
    if config.socket_path.exists() {
        if LocalClient::connect(&config.socket_path, Duration::from_millis(50)).is_ok() {
            return Err(io::Error::new(
                io::ErrorKind::AddrInUse,
                format!(
                    "fl-wire daemon is already listening at {}",
                    config.socket_path.display()
                ),
            ));
        }
        let _ = fs::remove_file(&config.socket_path);
    }

    let unix_listener = UnixListener::bind(&config.socket_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&config.socket_path, fs::Permissions::from_mode(0o600));
    }
    unix_listener.set_nonblocking(true)?;

    let tcp_listener = if let Some(ref bind_addr) = config.listen_addr {
        let l = TcpListener::bind(bind_addr)?;
        let actual = l.local_addr()?.to_string();
        config.listen_addr = Some(actual);
        l.set_nonblocking(true)?;
        Some(l)
    } else {
        None
    };

    let initial_routes = RouteTable::load(config.routes_path.as_deref());
    let group_route_discovery = Arc::new(GroupRouteDiscovery::default());
    let inner = Arc::new(DaemonInner {
        store,
        config: config.clone(),
        routes: Arc::new(Mutex::new(initial_routes)),
        group_route_discovery: Arc::clone(&group_route_discovery),
        dispatch_gate: Mutex::new(()),
        group_mail_gate: Mutex::new(()),
        peers: Mutex::new(BTreeMap::new()),
        journal_incarnation,
        peer_sync_cursors: Mutex::new(PeerSyncCursors::default()),
        subscribers: Mutex::new(Vec::new()),
        next_peer_id: Mutex::new(0),
        inbound_peers: AtomicUsize::new(0),
        shutdown: AtomicBool::new(false),
    });

    if config.listen_addr.is_some() || !config.peers.is_empty() {
        inner.start_group_route_discovery();
    }

    // Spawn outbound peer loops
    for peer_url in config.peers.clone() {
        let inner_peer = Arc::clone(&inner);
        std::thread::spawn(move || {
            let mut backoff = Duration::from_millis(100);
            while !inner_peer.shutdown.load(Ordering::SeqCst) {
                if let Ok(ws) = WsStream::connect(&peer_url, Duration::from_secs(2)) {
                    backoff = Duration::from_millis(100);
                    let _ = inner_peer.handle_peer_connection(ws);
                }
                if inner_peer.shutdown.load(Ordering::SeqCst) {
                    break;
                }
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_secs(5));
            }
        });
    }

    let shutdown_flag = Arc::new(AtomicBool::new(false));
    let shutdown_clone = Arc::clone(&shutdown_flag);
    let inner_main = Arc::clone(&inner);

    let join_handle = std::thread::spawn(move || {
        while !shutdown_clone.load(Ordering::SeqCst) && !inner_main.shutdown.load(Ordering::SeqCst)
        {
            let mut did_work = false;

            if let Ok((stream, _)) = unix_listener.accept() {
                did_work = true;
                let inner_conn = Arc::clone(&inner_main);
                std::thread::spawn(move || {
                    // A listener in non-blocking mode can hand out non-blocking streams
                    // (BSD and macOS do); the reads below expect blocking ones.
                    let _ = stream.set_nonblocking(false);
                    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                    let Ok(mut writer) = stream.try_clone() else {
                        return;
                    };
                    let mut reader = BufReader::new(stream).take(MAX_LOCAL_REQUEST_BYTES);
                    let mut line = String::new();
                    if reader.read_line(&mut line).unwrap_or(0) == 0 {
                        return;
                    }
                    if !line.ends_with('\n') && line.len() as u64 >= MAX_LOCAL_REQUEST_BYTES {
                        let err = LocalResponse::Error {
                            message: format!(
                                "request line exceeds {MAX_LOCAL_REQUEST_BYTES} bytes"
                            ),
                        };
                        let _ = writeln!(writer, "{}", serde_json::to_string(&err).unwrap());
                        return;
                    }
                    let req: LocalRequest = match serde_json::from_str(&line) {
                        Ok(r) => r,
                        Err(e) => {
                            let err = LocalResponse::Error {
                                message: format!("invalid request JSON: {e}"),
                            };
                            let _ = writeln!(writer, "{}", serde_json::to_string(&err).unwrap());
                            return;
                        }
                    };
                    let (resp, sub_rx) = inner_conn.handle_local_request(req);
                    if writeln!(writer, "{}", serde_json::to_string(&resp).unwrap()).is_err() {
                        return;
                    }
                    let _ = writer.flush();

                    if let Some(rx) = sub_rx {
                        while !inner_conn.shutdown.load(Ordering::SeqCst) {
                            match rx.recv_timeout(Duration::from_millis(100)) {
                                Ok(ev) => {
                                    if writeln!(writer, "{}", serde_json::to_string(&ev).unwrap())
                                        .is_err()
                                    {
                                        break;
                                    }
                                    let _ = writer.flush();
                                }
                                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                                Err(mpsc::RecvTimeoutError::Disconnected) => break,
                            }
                        }
                    }
                });
            }

            if let Some(ref tcp) = tcp_listener
                && let Ok((stream, _)) = tcp.accept()
            {
                did_work = true;
                let inner_ws = Arc::clone(&inner_main);
                let _ = stream.set_nonblocking(false);
                std::thread::spawn(move || {
                    // Every inbound connection costs a thread before it has proved it holds
                    // the PSK, so the number open at once is capped.
                    let Some(_slot) =
                        SlotGuard::try_claim(&inner_ws.inbound_peers, MAX_INBOUND_PEER_CONNECTIONS)
                    else {
                        return;
                    };
                    if let Ok(ws) = WsStream::accept(stream, Duration::from_secs(5)) {
                        let _ = inner_ws.handle_peer_connection(ws);
                    }
                });
            }

            if !did_work {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
        inner_main.shutdown.store(true, Ordering::SeqCst);
        inner_main.group_route_discovery.stop();
    });

    Ok(DaemonHandle {
        socket_path: config.socket_path,
        listen_addr: config.listen_addr,
        shutdown: shutdown_flag,
        join_handle: Some(join_handle),
        group_route_discovery,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::peer::handshake_peer;
    use fl_core::ferrowire::{MessageKind, MessageUrgency, WireAddress};
    use fl_store::RedbStore;
    use tempfile::TempDir;

    thread_local! {
        static FAIL_GROUP_CLAIM_IN: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
        /// The warning lines `warn` wrote on this thread.
        pub(super) static WARNINGS: std::cell::RefCell<Vec<String>> =
            const { std::cell::RefCell::new(Vec::new()) };
    }

    pub(super) fn before_group_claim() -> Result<(), StoreError> {
        let remaining = FAIL_GROUP_CLAIM_IN.get();
        FAIL_GROUP_CLAIM_IN.set(remaining.saturating_sub(1));
        if remaining == 1 {
            return Err(StoreError::Backend("injected group claim failure".into()));
        }
        Ok(())
    }

    fn take_warnings() -> Vec<String> {
        WARNINGS.with(|w| std::mem::take(&mut *w.borrow_mut()))
    }

    fn send_args(subject: &str, body: &str, ms: u64) -> SendWireArgs {
        SendWireArgs {
            id: None,
            sender_id: None,
            sender_name: "test-sender".into(),
            sender_host: Some("node-a".into()),
            to: WireAddress::AgentName("test-recipient".into()),
            kind: MessageKind::Mail,
            urgency: MessageUrgency::Normal,
            durable: true,
            subject: subject.into(),
            body: body.into(),
            reply_to: None,
            thread_id: None,
            deadline_at: None,
            at: At::from_unix_millis(ms),
        }
    }

    /// A daemon core over a fresh store (no sockets), one "sender" peer and one "observer" peer
    /// whose channel shows what the daemon forwards.
    struct Rig {
        _tmp: TempDir,
        inner: DaemonInner<RedbStore>,
        sender: u64,
        observed: Receiver<PeerFrame>,
        source: RedbStore,
    }

    impl Drop for Rig {
        fn drop(&mut self) {
            self.inner.group_route_discovery.stop();
        }
    }

    fn rig() -> Rig {
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(RedbStore::open(&tmp.path().join("dest.redb")).unwrap());
        let source = RedbStore::open(&tmp.path().join("src.redb")).unwrap();
        let inner = DaemonInner {
            store,
            config: DaemonConfig {
                node_id: "node-b".into(),
                host: "host-b".into(),
                socket_path: tmp.path().join("b.sock"),
                routes_path: Some(tmp.path().join("routes-b.json")),
                home_override: Some(tmp.path().to_path_buf()),
                listen_addr: None,
                peers: vec![],
                psk: b"top-secret-psk".to_vec(),
            },
            routes: Arc::new(Mutex::new(RouteTable::load(Some(
                &tmp.path().join("routes-b.json"),
            )))),
            group_route_discovery: Arc::new(GroupRouteDiscovery::default()),
            dispatch_gate: Mutex::new(()),
            group_mail_gate: Mutex::new(()),
            peers: Mutex::new(BTreeMap::new()),
            journal_incarnation: new_peer_journal_incarnation().unwrap(),
            peer_sync_cursors: Mutex::new(PeerSyncCursors::default()),
            subscribers: Mutex::new(Vec::new()),
            next_peer_id: Mutex::new(0),
            inbound_peers: AtomicUsize::new(0),
            shutdown: AtomicBool::new(false),
        };
        let (tx, _unused) = mpsc::channel();
        let sender = inner.register_peer("peer-a".into(), tx, None, None);
        let (tx, observed) = mpsc::channel();
        inner.register_peer("observer".into(), tx, None, None);
        take_warnings();
        Rig {
            _tmp: tmp,
            inner,
            sender,
            observed,
            source,
        }
    }

    const FIXTURE_JOURNAL: PeerJournalIncarnation = PeerJournalIncarnation([42; 16]);

    fn fixture_sync(node_id: &str, confirmed: PeerJournalPositions) -> PeerSyncProgress {
        PeerSyncProgress {
            node_id: node_id.into(),
            incarnation: FIXTURE_JOURNAL,
            confirmed,
        }
    }

    fn register_incoming_sync(
        inner: &DaemonInner<RedbStore>,
        confirmed: PeerJournalPositions,
    ) -> (u64, Receiver<PeerFrame>) {
        let (tx, incoming) = mpsc::channel();
        let link = inner.register_peer(
            "peer-a".into(),
            tx,
            Some(fixture_sync("peer-a", confirmed)),
            None,
        );
        (link, incoming)
    }

    fn published_ids(rx: &Receiver<PeerFrame>) -> Vec<MessageId> {
        rx.try_iter()
            .filter_map(|f| match f {
                PeerFrame::Publish { message, .. } => Some(message.id),
                _ => None,
            })
            .collect()
    }

    fn group_agent(store: &impl AgentRegistry, name: &str) {
        store
            .register_agent(fl_core::agent::RegisterAgentArgs {
                display_name: name.into(),
                email: None,
                project: "wire-fixture".into(),
                role: fl_core::agent::AgentRole::Assistant,
                extra_areas: vec![],
                create_area: true,
                replace: false,
                at: At::from_unix_millis(1),
                by: "fixture".into(),
            })
            .unwrap();
    }

    fn group_mail(rig: &Rig, subject: &str) -> (WireMessage, Vec<DeliveryReceipt>) {
        let mut args = send_args(subject, "group fixture", 10);
        args.to = WireAddress::All;
        rig.source.send_wire(args).unwrap()
    }

    fn group_publish(
        message: &WireMessage,
        receipts: &[DeliveryReceipt],
        group_offer: bool,
    ) -> PeerFrame {
        PeerFrame::Publish {
            message: message.clone(),
            receipts: receipts.to_vec(),
            direct_delivery_proof: None,
            group_offer,
        }
    }

    fn group_webhook(rig: &Rig, persona: &str) -> UnixListener {
        let socket_path = rig._tmp.path().join(format!("{persona}.sock"));
        let listener = UnixListener::bind(&socket_path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let (response, _) = rig.inner.handle_local_request(LocalRequest::RegisterRoute {
            persona: persona.into(),
            route: VendorRoute::Webhook { socket_path },
        });
        assert!(matches!(response, LocalResponse::RouteRegistered));
        listener
    }

    fn receive(rig: &Rig, frame: PeerFrame) {
        rig.inner
            .process_incoming_peer_frame(rig.sender, frame)
            .unwrap();
    }

    #[test]
    fn standalone_group_offer_is_an_optional_v2_publish_extension() {
        #[derive(Debug, PartialEq, serde::Deserialize, serde::Serialize)]
        #[serde(tag = "type", rename_all = "snake_case")]
        enum LegacyPublish {
            Publish {
                message: Box<WireMessage>,
                receipts: Vec<DeliveryReceipt>,
            },
        }

        let rig = rig();
        group_agent(&rig.source, "recipient");
        let (message, receipts) = group_mail(&rig, "extension");
        let legacy = LegacyPublish::Publish {
            message: Box::new(message.clone()),
            receipts: receipts.clone(),
        };
        let missing = serde_json::to_value(&legacy).unwrap();
        let mut explicit_false = missing.clone();
        explicit_false["group_offer"] = false.into();
        let plain = group_publish(&message, &receipts, false);
        assert_eq!(
            serde_json::from_value::<PeerFrame>(missing.clone()).unwrap(),
            plain
        );
        assert_eq!(
            serde_json::from_value::<PeerFrame>(explicit_false).unwrap(),
            plain
        );
        assert_eq!(serde_json::to_value(plain).unwrap(), missing);
        let offered = group_publish(&message, &receipts, true);
        let json = serde_json::to_value(&offered).unwrap();
        assert_eq!(json["group_offer"], true);
        assert_eq!(
            serde_json::from_value::<PeerFrame>(json.clone()).unwrap(),
            offered
        );
        assert_eq!(
            serde_json::from_value::<LegacyPublish>(json).unwrap(),
            legacy
        );
    }

    #[test]
    fn group_history_and_a_late_route_remain_mailbox_only() {
        let rig = rig();
        group_agent(&rig.source, "recipient");
        group_agent(rig.inner.store.as_ref(), "recipient");
        let (history, history_rows) = group_mail(&rig, "legacy catch-up");
        let (positioned, positioned_rows) = group_mail(&rig, "positioned catch-up");
        let (bare, bare_rows) = group_mail(&rig, "unmarked publish");
        let (late, late_rows) = group_mail(&rig, "legacy marked publish without route");
        let (marked, marked_rows) = group_mail(&rig, "legacy marked publish with route");
        receive(
            &rig,
            PeerFrame::SyncBatch {
                registry_events: vec![],
                messages: vec![history.clone()],
                receipts: history_rows.clone(),
                direct_delivery_proofs: None,
            },
        );
        receive(&rig, group_publish(&late, &late_rows, true));
        let listener = group_webhook(&rig, "recipient");
        let (link, _frames) = register_incoming_sync(&rig.inner, PeerJournalPositions::default());
        rig.inner
            .process_incoming_peer_frame(
                link,
                PeerFrame::PositionedSyncBatch {
                    position: PeerSyncPosition {
                        after: PeerJournalPositions::default(),
                        through: (1, 1, 0).into(),
                        receipt_message_through: 1,
                    },
                    batch: PeerSyncBatch {
                        messages: vec![positioned.clone()],
                        receipts: positioned_rows.clone(),
                        ..Default::default()
                    },
                },
            )
            .unwrap();
        // Registration, a later marked copy of a historical envelope and a
        // legacy Publish with a live local route all leave the mailbox intact.
        receive(&rig, group_publish(&history, &history_rows, true));
        receive(&rig, group_publish(&late, &late_rows, true));
        receive(&rig, group_publish(&marked, &marked_rows, true));
        receive(&rig, group_publish(&bare, &bare_rows, false));
        let attempted = bare_rows[0].with_status_update(
            DeliveryStatus::Pending,
            true,
            At::from_unix_millis(11),
        );
        for _ in 0..2 {
            receive(
                &rig,
                PeerFrame::ReceiptUpdate {
                    receipt: attempted.clone(),
                },
            );
        }
        let relayed: Vec<_> = rig.observed.try_iter().collect();
        let marked_ids: Vec<_> = relayed
            .iter()
            .filter_map(|frame| match frame {
                PeerFrame::Publish {
                    message,
                    group_offer: true,
                    ..
                } => Some(&message.id),
                _ => None,
            })
            .collect();
        assert!(marked_ids.is_empty());
        assert_eq!(
            rig.inner.store.list_wire_receipts(&marked.id).unwrap(),
            marked_rows
        );
        let forwarded_attempts = relayed.iter().filter(|frame| matches!(frame, PeerFrame::ReceiptUpdate { receipt } if receipt == &attempted)).count();
        assert_eq!(forwarded_attempts, 1);
        assert_eq!(
            rig.inner.store.list_wire_receipts(&history.id).unwrap(),
            history_rows
        );
        assert_eq!(
            rig.inner.store.list_wire_receipts(&positioned.id).unwrap(),
            positioned_rows
        );
        assert_eq!(
            rig.inner.store.list_wire_receipts(&late.id).unwrap(),
            late_rows
        );
        assert_eq!(
            rig.inner.store.list_wire_receipts(&bare.id).unwrap(),
            [attempted]
        );
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn group_marker_does_not_offer_synthesized_or_ambiguous_recipients() {
        let rig = rig();
        group_agent(&rig.source, "recipient");
        group_agent(rig.inner.store.as_ref(), "recipient");
        let listener = group_webhook(&rig, "recipient");
        let (message, sender_rows) = group_mail(&rig, "delayed group receipt");
        receive(&rig, group_publish(&message, &[], true));

        // Only the sender's journal establishes membership, even with a local route.
        let store = &rig.inner.store;
        assert_eq!(
            store.get_wire_message(&message.id).unwrap().as_ref(),
            Some(&message)
        );
        assert!(store.list_wire_receipts(&message.id).unwrap().is_empty());
        assert_group_history(rig.observed.try_recv().unwrap(), &message, 0);
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );

        assert!(sender_rows[0].is_unattempted());
        receive(
            &rig,
            PeerFrame::ReceiptUpdate {
                receipt: sender_rows[0].clone(),
            },
        );
        assert_eq!(store.list_wire_receipts(&message.id).unwrap(), sender_rows);

        let (ambiguous, mut receipts) = group_mail(&rig, "ambiguous route");
        let mut alias = receipts[0].clone();
        alias.recipient_id = Iri::parse("urn:fl:agent:other-identity").unwrap();
        alias.recipient_name = " Recipient ".into();
        receipts.push(alias);
        receive(&rig, group_publish(&ambiguous, &receipts, true));
        let retained = store.list_wire_receipts(&ambiguous.id).unwrap();
        assert_eq!(retained.len(), 2);
        assert!(retained.iter().all(DeliveryReceipt::is_unattempted));

        let (direct, direct_rows) = rig
            .source
            .send_wire(send_args("direct without proof", "body", 10))
            .unwrap();
        let direct_listener = group_webhook(&rig, "test-recipient");
        receive(&rig, group_publish(&direct, &direct_rows, true));
        assert_eq!(store.list_wire_receipts(&direct.id).unwrap(), direct_rows);
        assert_eq!(
            direct_listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(!rig.observed.try_iter().any(|frame| matches!(
            frame,
            PeerFrame::GroupOffer { .. }
                | PeerFrame::Publish {
                    group_offer: true,
                    ..
                }
        )));
    }

    #[test]
    fn group_marker_does_not_change_explicit_tree_receipt_delivery() {
        let rig = rig();
        let (mut message, receipts) = rig
            .source
            .send_wire(send_args("tree", "tree fixture", 10))
            .unwrap();
        message.to = WireAddress::parse("@tree:ops/helper").unwrap();
        let listener = group_webhook(&rig, "test-recipient");
        receive(&rig, group_publish(&message, &receipts, true));
        let (stream, _) = listener.accept().unwrap();
        assert_eq!(
            serde_json::from_reader::<_, WireMessage>(stream).unwrap(),
            message
        );
        let [receipt]: [DeliveryReceipt; 1] = rig
            .inner
            .store
            .list_wire_receipts(&message.id)
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(receipt.status, DeliveryStatus::Acked);
        assert_eq!(receipt.attempts, 1);
        assert!(!rig.observed.try_iter().any(|frame| matches!(
            frame,
            PeerFrame::Publish {
                group_offer: true,
                ..
            }
        )));
    }

    #[test]
    fn split_group_receipt_notifies_a_correlated_recipient_once() {
        for positioned_first in [false, true] {
            let rig = rig();
            group_agent(&rig.source, "offered");
            group_agent(&rig.source, "mailbox");
            let listener = group_webhook(&rig, "mailbox");
            let (mut message, receipts) = group_mail(&rig, "split subscriber");
            let correlation = MessageId(Iri::parse("urn:fl:message:group-correlation").unwrap());
            message.correlation_id = Some(correlation.clone());
            let subscribe = |recipient| {
                let (response, events) = rig.inner.handle_local_request(LocalRequest::Subscribe {
                    recipient,
                    correlation_id: Some(correlation.clone()),
                });
                assert!(matches!(response, LocalResponse::Subscribed));
                events.unwrap()
            };
            let mailbox = subscribe(Some("MAILBOX".into()));
            let correlated = subscribe(None);
            let all = subscribe_all(&rig);

            let offered = receipts
                .iter()
                .find(|row| row.recipient_name == "offered")
                .unwrap();
            let reserved = receipts
                .iter()
                .find(|row| row.recipient_name == "mailbox")
                .unwrap()
                .with_status_update(DeliveryStatus::Pending, true, At::from_unix_millis(11));
            receive(
                &rig,
                group_publish(&message, std::slice::from_ref(offered), true),
            );
            assert!(mailbox.try_recv().is_err());
            assert_eq!(message_events(&correlated), 1);
            assert_eq!(message_events(&all), 1);

            let (other_peer, _other_frames) =
                register_incoming_sync(&rig.inner, PeerJournalPositions::default());
            let update = PeerFrame::ReceiptUpdate {
                receipt: reserved.clone(),
            };
            if positioned_first {
                rig.inner
                    .process_incoming_peer_frame(
                        other_peer,
                        PeerFrame::PositionedSyncBatch {
                            position: PeerSyncPosition {
                                after: PeerJournalPositions::default(),
                                through: (0, 1, 0).into(),
                                receipt_message_through: 0,
                            },
                            batch: PeerSyncBatch {
                                receipts: vec![reserved.clone()],
                                ..Default::default()
                            },
                        },
                    )
                    .unwrap();
            } else {
                rig.inner
                    .process_incoming_peer_frame(other_peer, update.clone())
                    .unwrap();
            }
            receive(&rig, update);
            let mut alternate = reserved.clone();
            alternate.recipient_id = Iri::parse("urn:fl:agent:other-mailbox-identity").unwrap();
            alternate.recipient_name = " MAILBOX ".into();
            receive(&rig, PeerFrame::ReceiptUpdate { receipt: alternate });

            assert!(matches!(
                mailbox.try_recv(),
                Ok(LocalEvent::Message { message: heard }) if heard == message
            ));
            assert!(mailbox.try_recv().is_err());
            assert_eq!(message_events(&correlated), 0);
            assert_eq!(message_events(&all), 0);
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            assert_eq!(
                rig.inner
                    .store
                    .list_wire_receipts(&message.id)
                    .unwrap()
                    .len(),
                3
            );
        }
    }

    #[test]
    fn group_advertisement_reads_the_shared_route_view() {
        let rig = rig();
        let codex = rig._tmp.path().join(".codex");
        fs::create_dir_all(&codex).unwrap();
        fs::write(
            codex.join("session_index.jsonl"),
            r#"{"id":"group-fixture-thread","agentName":"Group-Fixture"}"#,
        )
        .unwrap();

        assert!(rig.inner.advertised_group_routes().is_empty());
        rig.inner.discover_group_routes();
        assert_eq!(
            rig.inner.advertised_group_routes(),
            BTreeSet::from(["group-fixture".to_owned()])
        );
    }

    #[test]
    fn initial_group_advertisement_waits_for_fresh_vendor_discovery() {
        let rig = rig();
        let codex = rig._tmp.path().join(".codex");
        fs::create_dir_all(&codex).unwrap();
        let index = codex.join("session_index.jsonl");
        fs::write(
            &index,
            r#"{"id":"group-first-thread","agentName":"Group-First"}"#,
        )
        .unwrap();
        let inner = &rig.inner;
        assert!(inner.initial_group_routes(Duration::ZERO).is_err());
        inner.start_group_route_discovery();
        assert_eq!(
            inner.initial_group_routes(Duration::from_secs(5)).unwrap(),
            BTreeSet::from(["group-first".to_owned()])
        );

        fs::write(
            index,
            concat!(
                r#"{"id":"group-first-thread","agentName":"Group-First"}"#,
                "\n",
                r#"{"id":"group-second-thread","agentName":"Group-Second"}"#,
            ),
        )
        .unwrap();
        lock(&inner.group_route_discovery.state).completed_at =
            Some(Instant::now() - GROUP_ROUTE_REFRESH);
        assert_eq!(
            inner.initial_group_routes(Duration::from_secs(5)).unwrap(),
            BTreeSet::from(["group-first".to_owned(), "group-second".to_owned()])
        );
    }

    fn group_peer(
        rig: &Rig,
        node: &str,
        incarnation: u8,
        remote: &[&str],
        advertised: &[&str],
    ) -> (u64, Receiver<PeerFrame>) {
        let (tx, rx) = mpsc::channel();
        let id = rig.inner.register_peer(
            node.into(),
            tx,
            Some(PeerSyncProgress {
                incarnation: PeerJournalIncarnation([incarnation; 16]),
                ..fixture_sync(node, PeerJournalPositions::default())
            }),
            Some(PeerGroupRoutes {
                remote: remote.iter().map(|name| (*name).to_owned()).collect(),
                advertised: advertised.iter().map(|name| (*name).to_owned()).collect(),
            }),
        );
        (id, rx)
    }

    fn assert_group_history(frame: PeerFrame, expected: &WireMessage, count: usize) {
        assert!(matches!(frame, PeerFrame::Publish {
            message, receipts, direct_delivery_proof: None, group_offer: false,
        } if message == *expected && receipts.len() == count));
    }

    fn group_handoff(
        message: &WireMessage,
        receipts: &[DeliveryReceipt],
        recipients: &[&str],
    ) -> PeerFrame {
        PeerFrame::GroupOffer {
            message: message.clone(),
            receipts: receipts.to_vec(),
            recipients: receipts
                .iter()
                .filter(|row| recipients.contains(&row.recipient_name.as_str()))
                .map(|row| row.recipient_id.clone())
                .collect(),
        }
    }

    #[test]
    fn group_handoff_uses_one_parallel_link_and_dispatches_once_in_either_arrival_order() {
        for history_first in [true, false] {
            let origin = rig();
            let receiver = rig();
            lock(&origin.inner.peers).clear();
            group_agent(origin.inner.store.as_ref(), "local");
            group_agent(origin.inner.store.as_ref(), "remote");
            let local = group_webhook(&origin, "local");
            let remote = group_webhook(&receiver, "remote");
            let (_, outbound) = group_peer(&origin, "owner", 1, &["remote"], &["local"]);
            let (_, alternate) = group_peer(&origin, "owner", 1, &["remote"], &["local"]);
            let (live_link, live_ack) = group_peer(&receiver, "origin", 1, &["local"], &["remote"]);
            let (history_link, history_ack) =
                group_peer(&receiver, "origin", 1, &["local"], &["remote"]);

            let mut args = send_args("directed group", "private fixture", 10);
            args.to = WireAddress::All;
            args.id = Some(MessageId(
                Iri::parse("urn:fl:message:parallel-group").unwrap(),
            ));
            let LocalResponse::Sent { message, receipts } = origin
                .inner
                .handle_local_request(LocalRequest::Send { args: args.clone() })
                .0
            else {
                panic!("group send failed")
            };
            let (stream, _) = local.accept().unwrap();
            assert_eq!(
                serde_json::from_reader::<_, WireMessage>(stream).unwrap(),
                message
            );
            let offer = outbound.try_recv().unwrap();
            let PeerFrame::GroupOffer {
                receipts: evidence,
                recipients,
                ..
            } = &offer
            else {
                panic!("first link must carry the offer");
            };
            assert_eq!(evidence.len(), 2);
            assert!(evidence.iter().all(DeliveryReceipt::is_unattempted));
            let remote_row = evidence
                .iter()
                .find(|row| row.recipient_name == "remote")
                .unwrap();
            assert_eq!(
                *recipients,
                BTreeSet::from([remote_row.recipient_id.clone()])
            );
            let local_row = receipts
                .iter()
                .find(|row| row.recipient_name == "local")
                .unwrap();
            assert_eq!(
                (local_row.status, local_row.attempts),
                (DeliveryStatus::Acked, 1)
            );
            let history = alternate.try_recv().unwrap();
            assert_group_history(history.clone(), &message, 2);
            assert!(
                !alternate
                    .try_iter()
                    .any(|frame| matches!(frame, PeerFrame::GroupOffer { .. }))
            );
            assert!(
                !outbound
                    .try_iter()
                    .any(|frame| matches!(frame, PeerFrame::GroupOffer { .. }))
            );

            if history_first {
                receiver
                    .inner
                    .process_incoming_peer_frame(history_link, history.clone())
                    .unwrap();
                assert_eq!(
                    remote.accept().unwrap_err().kind(),
                    io::ErrorKind::WouldBlock
                );
            }
            receiver
                .inner
                .process_incoming_peer_frame(live_link, offer.clone())
                .unwrap();
            if !history_first {
                receiver
                    .inner
                    .process_incoming_peer_frame(history_link, history)
                    .unwrap();
            }
            for link in [live_link, history_link] {
                receiver
                    .inner
                    .process_incoming_peer_frame(link, offer.clone())
                    .unwrap();
            }
            let (stream, _) = remote.accept().unwrap();
            assert_eq!(
                serde_json::from_reader::<_, WireMessage>(stream).unwrap(),
                message
            );
            assert_eq!(
                remote.accept().unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            let ack = PeerFrame::GroupAccepted {
                message_id: message.id.clone(),
            };
            assert_eq!(live_ack.try_iter().filter(|frame| frame == &ack).count(), 2);
            assert_eq!(
                history_ack.try_iter().filter(|frame| frame == &ack).count(),
                1
            );
            let rows = receiver
                .inner
                .store
                .list_wire_receipts(&message.id)
                .unwrap();
            assert_eq!(rows.len(), 2);
            assert!(
                rows.iter()
                    .any(|row| row.recipient_id == remote_row.recipient_id
                        && row.status == DeliveryStatus::Acked
                        && row.attempts == 1)
            );
            assert!(!receiver.observed.try_iter().any(|frame| matches!(
                frame,
                PeerFrame::GroupOffer { .. }
                    | PeerFrame::Publish {
                        group_offer: true,
                        ..
                    }
            )));
            assert!(matches!(
                origin
                    .inner
                    .handle_local_request(LocalRequest::Send { args })
                    .0,
                LocalResponse::Error { .. }
            ));
            assert_eq!(
                local.accept().unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            assert!(outbound.try_recv().is_err());

            // If the chosen queue failed after selection, the alternate can hold
            // history but does not acquire the right to make a native attempt.
            drop(outbound);
            let mut args = send_args("stale selected link", "private fixture", 12);
            args.to = WireAddress::All;
            let LocalResponse::Sent { message, .. } = origin
                .inner
                .handle_local_request(LocalRequest::Send { args })
                .0
            else {
                panic!("group send failed");
            };
            assert_group_history(alternate.try_recv().unwrap(), &message, 2);
            assert!(
                !alternate
                    .try_iter()
                    .any(|frame| matches!(frame, PeerFrame::GroupOffer { .. }))
            );
        }
    }

    #[test]
    fn overlapping_or_unknown_group_owners_leave_mailbox_history() {
        for case in [
            "distinct",
            "local",
            "unnegotiated",
            "saturated",
            "divergent",
        ] {
            let rig = rig();
            lock(&rig.inner.peers).clear();
            group_agent(rig.inner.store.as_ref(), "recipient");
            let listener = matches!(case, "local" | "unnegotiated" | "saturated")
                .then(|| group_webhook(&rig, "recipient"));
            let advertised = if listener.is_some() {
                &[][..]
            } else {
                &["recipient"][..]
            };
            let (_, first) = group_peer(&rig, "peer", 1, advertised, &[]);
            let other = match case {
                "distinct" => group_peer(&rig, "peer", 2, &["recipient"], &[]).1,
                "local" => group_peer(&rig, "second", 1, &["recipient"], &[]).1,
                "unnegotiated" => {
                    let (tx, rx) = mpsc::channel();
                    rig.inner.register_peer(
                        "legacy".into(),
                        tx,
                        Some(fixture_sync("legacy", PeerJournalPositions::default())),
                        None,
                    );
                    rx
                }
                "saturated" => {
                    let (link, rx) = group_peer(&rig, "second", 1, &[], &[]);
                    let names: BTreeSet<_> = (0..MAX_GROUP_ROUTES)
                        .map(|i| format!("route-{i}"))
                        .collect();
                    rig.inner
                        .process_incoming_peer_frame(
                            link,
                            PeerFrame::GroupRoutes {
                                names: names.clone(),
                            },
                        )
                        .unwrap();
                    let mut invalid = names;
                    invalid.insert("excess".into());
                    assert!(
                        rig.inner
                            .process_incoming_peer_frame(
                                link,
                                PeerFrame::GroupRoutes { names: invalid }
                            )
                            .is_err()
                    );
                    rx
                }
                "divergent" => group_peer(&rig, "peer", 1, &[], &[]).1,
                _ => unreachable!(),
            };
            let mut args = send_args(case, "private fixture", 10);
            args.to = WireAddress::All;
            let LocalResponse::Sent { message, receipts } = rig
                .inner
                .handle_local_request(LocalRequest::Send { args })
                .0
            else {
                panic!("group send failed")
            };
            assert_eq!(receipts.len(), 1, "{case}");
            assert!(receipts[0].is_unattempted(), "{case}");
            for frames in [first, other] {
                assert_group_history(frames.try_recv().unwrap(), &message, 1);
                assert!(frames.try_recv().is_err(), "{case}");
            }
            if let Some(listener) = listener {
                assert_eq!(
                    listener.accept().unwrap_err().kind(),
                    io::ErrorKind::WouldBlock,
                    "{case}"
                );
            }
        }
    }

    fn replay_group(rig: &Rig, names: &[&str], offer: &PeerFrame) {
        let (link, replies) = group_peer(rig, "origin", 1, &[], names);
        rig.inner
            .process_incoming_peer_frame(link, offer.clone())
            .unwrap();
        let PeerFrame::GroupOffer { message, .. } = offer else {
            unreachable!()
        };
        assert_eq!(
            replies
                .try_iter()
                .filter(|frame| matches!(
                    frame, PeerFrame::GroupAccepted { message_id } if message_id == &message.id
                ))
                .count(),
            1
        );
        rig.inner.unregister_peer(link);
    }

    #[test]
    fn group_withdrawal_defers_the_whole_offer_until_reconnect() {
        let rig = rig();
        let inner = &rig.inner;
        let names = ["first", "second"];
        for name in names {
            group_agent(&rig.source, name);
        }
        let first = group_webhook(&rig, "first");
        let second = group_webhook(&rig, "second");
        let (link, replies) = group_peer(&rig, "origin", 1, &[], &names);
        let (message, rows) = group_mail(&rig, "withdrawn after advertisement");
        let offer = group_handoff(&message, &rows, &names);
        let withdrawn = lock(&inner.routes).entries.remove("second").unwrap();
        inner
            .process_incoming_peer_frame(link, offer.clone())
            .unwrap();
        assert!(replies.try_recv().is_err());
        let saved = inner.store.list_wire_receipts(&message.id).unwrap();
        assert_eq!(saved.len(), 2);
        assert!(saved.iter().all(DeliveryReceipt::is_unattempted));
        assert!(
            inner
                .store
                .list_wire_delivery_admissions()
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            first.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );

        inner.unregister_peer(link);
        lock(&inner.routes)
            .entries
            .insert("second".into(), withdrawn);
        replay_group(&rig, &names, &offer);
        replay_group(&rig, &names, &offer);
        for listener in [first, second] {
            let (stream, _) = listener.accept().unwrap();
            assert_eq!(
                serde_json::from_reader::<_, WireMessage>(stream).unwrap(),
                message
            );
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
        }
    }

    #[test]
    fn group_reconnect_retries_only_a_restored_zero_submission() {
        let rig = rig();
        let names = ["recipient"];
        group_agent(&rig.source, names[0]);
        let listener = group_webhook(&rig, names[0]);
        let (message, rows) = group_mail(&rig, "lost acceptance");
        receive(&rig, group_publish(&message, &rows, false));
        let row = &rows[0];
        let store = &rig.inner.store;
        let mut local = WireGroupAdmission::pending(&message, &rows, WireGroupStage::Local);
        local
            .offered_at
            .insert(row.recipient_id.clone(), row.updated_at.clone());
        let change = |op| store.change_wire_group_admission(&message.id, op).unwrap();
        assert!(change(WireGroupChange::Reserve {
            expected: None,
            local: &local
        }));
        assert!(change(WireGroupChange::Claim(row, None)));

        // The original claim is durable even if the process lost its reply
        // before it could record a transport result.
        let offer = group_handoff(&message, &rows, &names);
        let withdrawn = lock(&rig.inner.routes).entries.remove(names[0]).unwrap();
        replay_group(&rig, &[], &offer);
        lock(&rig.inner.routes)
            .entries
            .insert(names[0].into(), withdrawn);
        replay_group(&rig, &names, &offer);
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let zero = store
            .update_wire_receipt_for_recipient_id(
                &message.id,
                &row.recipient_id,
                DeliveryStatus::Pending,
                false,
                now_at(),
            )
            .unwrap()
            .unwrap();
        assert!(change(WireGroupChange::RestoreZero(&zero)));
        let withdrawn = lock(&rig.inner.routes).entries.remove(names[0]).unwrap();
        let (link, replies) = group_peer(&rig, "origin", 1, &[], &names);
        rig.inner
            .process_incoming_peer_frame(link, offer.clone())
            .unwrap();
        assert!(
            !replies
                .try_iter()
                .any(|frame| matches!(frame, PeerFrame::GroupAccepted { .. }))
        );
        assert_eq!(store.list_wire_receipts(&message.id).unwrap(), [zero]);
        rig.inner.unregister_peer(link);
        lock(&rig.inner.routes)
            .entries
            .insert(names[0].into(), withdrawn);
        replay_group(&rig, &names, &offer);
        assert!(listener.accept().is_ok());
        assert_eq!(
            store.list_wire_receipts(&message.id).unwrap()[0].attempts,
            1
        );
    }

    #[test]
    fn group_claim_error_does_not_strand_an_earlier_recipient() {
        let rig = rig();
        let names = ["first", "second"];
        for name in names {
            group_agent(&rig.source, name);
        }
        let listeners = names.map(|name| group_webhook(&rig, name));
        let (message, rows) = group_mail(&rig, "second claim fails");
        let offer = group_handoff(&message, &rows, &names);
        let (link, replies) = group_peer(&rig, "origin", 1, &[], &names);
        FAIL_GROUP_CLAIM_IN.set(2);
        let result = rig.inner.process_incoming_peer_frame(link, offer.clone());
        assert!(matches!(result, Err(StoreError::Backend(_))));
        assert!(
            !replies
                .try_iter()
                .any(|frame| matches!(frame, PeerFrame::GroupAccepted { .. }))
        );
        rig.inner.unregister_peer(link);
        replay_group(&rig, &names, &offer);
        replay_group(&rig, &names, &offer);
        for listener in listeners {
            assert!(listener.accept().is_ok());
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
        }
    }

    #[test]
    fn group_partial_webhook_write_stays_consumed_after_route_withdrawal() {
        let rig = rig();
        let names = ["recipient"];
        group_agent(&rig.source, names[0]);
        let listener = group_webhook(&rig, names[0]);
        // The escaped body exceeds the socket buffer. Close after one byte
        // so the sender cannot tell how much of the request arrived.
        let mut args = send_args("partial write", &"\u{1}".repeat(256 * 1024), 10);
        args.to = WireAddress::All;
        let (message, rows) = rig.source.send_wire(args).unwrap();
        let offer = group_handoff(&message, &rows, &names);
        let inner = &rig.inner;
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let deadline = Instant::now() + Duration::from_secs(5);
                let mut stream = loop {
                    match listener.accept() {
                        Ok((stream, _)) => break stream,
                        Err(e)
                            if e.kind() == io::ErrorKind::WouldBlock
                                && Instant::now() < deadline =>
                        {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(e) => panic!("webhook accept failed: {e}"),
                    }
                };
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                stream.read_exact(&mut [0]).unwrap();
                assert!(inner.group_mail_gate.try_lock().is_ok());
            });
            replay_group(&rig, &names, &offer);
        });
        let saved = inner.store.list_wire_receipts(&message.id).unwrap();
        assert_eq!(
            (saved[0].status, saved[0].attempts),
            (DeliveryStatus::Pending, 1)
        );
        let withdrawn = lock(&inner.routes).entries.remove(names[0]).unwrap();
        replay_group(&rig, &[], &offer);
        lock(&inner.routes)
            .entries
            .insert(names[0].into(), withdrawn);
        replay_group(&rig, &names, &offer);
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(inner.store.list_wire_receipts(&message.id).unwrap(), saved);
    }

    #[test]
    fn group_webhook_connect_failure_defers_acceptance_and_retries_only_that_recipient() {
        let rig = rig();
        let names = ["first", "second"];
        for name in names {
            group_agent(&rig.source, name);
        }
        let first = group_webhook(&rig, "first");
        // Leave the socket path registered but refuse the actual connect.
        drop(group_webhook(&rig, "second"));
        let (message, rows) = group_mail(&rig, "connection refused");
        let offer = group_handoff(&message, &rows, &names);
        let (link, replies) = group_peer(&rig, "origin", 1, &[], &names);
        rig.inner
            .process_incoming_peer_frame(link, offer.clone())
            .unwrap();
        assert!(
            !replies
                .try_iter()
                .any(|frame| matches!(frame, PeerFrame::GroupAccepted { .. }))
        );
        let store = &rig.inner.store;
        let saved = store.list_wire_receipts(&message.id).unwrap();
        let second = saved.iter().find(|r| r.recipient_name == "second").unwrap();
        assert!(second.is_unattempted());
        let admissions = store.list_wire_delivery_admissions().unwrap();
        let group = admissions[0].group.as_ref().unwrap();
        assert!(group.matches(second));
        assert_eq!(group.recipients.len(), 1);
        assert!(first.accept().is_ok());
        rig.inner.unregister_peer(link);

        fs::remove_file(rig._tmp.path().join("second.sock")).unwrap();
        let second = group_webhook(&rig, "second");
        assert_eq!(
            second.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        replay_group(&rig, &names, &offer);
        replay_group(&rig, &names, &offer);
        let (stream, _) = second.accept().unwrap();
        assert_eq!(
            serde_json::from_reader::<_, WireMessage>(stream).unwrap(),
            message
        );
        for listener in [first, second] {
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
        }
        let saved = store.list_wire_receipts(&message.id).unwrap();
        assert_eq!(saved.len(), 2);
        assert!(
            saved
                .iter()
                .all(|r| r.status == DeliveryStatus::Acked && r.attempts == 1)
        );
    }

    #[test]
    fn directed_group_handoff_requires_current_unambiguous_local_evidence() {
        let rig = rig();
        for name in ["recipient", "other"] {
            group_agent(&rig.source, name);
        }
        let listener = group_webhook(&rig, "recipient");
        let unadvertised = group_webhook(&rig, "other");
        let assert_preserved = |id, expected: &[DeliveryReceipt]| {
            let mut actual = rig.inner.store.list_wire_receipts(id).unwrap();
            let mut expected = expected.to_vec();
            actual.sort_by(|a, b| a.recipient_id.cmp(&b.recipient_id));
            expected.sort_by(|a, b| a.recipient_id.cmp(&b.recipient_id));
            assert_eq!(actual, expected);
        };
        let (link, accepted) = group_peer(&rig, "owner", 1, &[], &["recipient"]);
        let process = |frame| rig.inner.process_incoming_peer_frame(link, frame);

        let (message, rows) = group_mail(&rig, "invalid selected evidence");
        let offer = group_handoff(&message, &rows, &["recipient"]);
        assert!(
            rig.inner
                .process_incoming_peer_frame(rig.sender, offer.clone())
                .is_err()
        );
        let PeerFrame::GroupOffer { recipients, .. } = offer else {
            unreachable!()
        };
        for malformed in [
            Vec::new(),
            vec![rows[0].clone(), rows[1].clone(), rows[0].clone()],
            {
                let mut wrong_envelope = rows.clone();
                wrong_envelope[0].message_id =
                    MessageId(Iri::parse("urn:fl:message:unrelated").unwrap());
                wrong_envelope
            },
        ] {
            assert!(
                process(PeerFrame::GroupOffer {
                    message: message.clone(),
                    receipts: malformed,
                    recipients: recipients.clone(),
                })
                .is_err()
            );
        }
        assert!(
            rig.inner
                .store
                .get_wire_message(&message.id)
                .unwrap()
                .is_none()
        );
        assert!(accepted.try_recv().is_err());

        let (message, rows) = group_mail(&rig, "recipient has no advertised local route");
        process(group_handoff(&message, &rows, &["other"])).unwrap();
        assert_preserved(&message.id, &rows);
        assert_eq!(
            unadvertised.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );

        let (message, mut rows) = group_mail(&rig, "recipient has conflicting mailbox names");
        let mut alias = rows
            .iter()
            .find(|row| row.recipient_name == "recipient")
            .unwrap()
            .clone();
        alias.recipient_id = Iri::parse("urn:fl:agent:other-identity").unwrap();
        alias.recipient_name = " Recipient ".into();
        rows.push(alias);
        process(group_handoff(&message, &rows, &["recipient"])).unwrap();
        assert!(
            rig.inner
                .store
                .list_wire_receipts(&message.id)
                .unwrap()
                .iter()
                .all(DeliveryReceipt::is_unattempted)
        );

        let (message, rows) = group_mail(&rig, "stale offer after attempted history");
        let attempted: Vec<_> = rows
            .iter()
            .map(|row| {
                row.with_status_update(DeliveryStatus::Pending, true, At::from_unix_millis(11))
            })
            .collect();
        receive(&rig, group_publish(&message, &attempted, false));
        process(group_handoff(&message, &rows, &["recipient"])).unwrap();
        assert_preserved(&message.id, &attempted);

        let (message, rows) = group_mail(&rig, "newer timestamp alone cannot authorize a handoff");
        receive(&rig, group_publish(&message, &rows, false));
        let later: Vec<_> = rows
            .iter()
            .cloned()
            .map(|mut row| {
                row.updated_at = At::from_unix_millis(11);
                row
            })
            .collect();
        for _ in 0..2 {
            process(group_handoff(&message, &later, &["recipient"])).unwrap();
        }
        let selected = rows
            .iter()
            .find(|row| row.recipient_name == "recipient")
            .unwrap();
        assert!(
            rig.inner
                .store
                .list_wire_receipts(&message.id)
                .unwrap()
                .contains(selected)
        );

        let (mut message, rows) = group_mail(&rig, "deadline already elapsed");
        message.deadline_at = Some(At::from_unix_millis(20));
        process(group_handoff(&message, &rows, &["recipient"])).unwrap();
        assert!(
            rig.inner
                .store
                .list_wire_receipts(&message.id)
                .unwrap()
                .iter()
                .all(|row| row.attempts == 0)
        );
        assert_eq!(
            accepted
                .try_iter()
                .filter(|frame| matches!(frame, PeerFrame::GroupAccepted { .. }))
                .count(),
            0
        );
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn reserved_group_offer_expires_while_waiting_for_dispatch() {
        let rig = rig();
        let inner = &rig.inner;
        lock(&inner.peers).clear();
        let (_, observed) = group_peer(&rig, "observer", 1, &[], &["recipient"]);
        group_agent(inner.store.as_ref(), "recipient");
        let listener = group_webhook(&rig, "recipient");
        let id = MessageId(Iri::parse("urn:fl:message:group-expired-at-dispatch").unwrap());

        std::thread::scope(|scope| {
            let dispatch = lock(&inner.dispatch_gate);
            let deadline = At::from_unix_millis(now_at().unix_millis() + 1_000);
            let mut args = send_args("expiring group offer", "private fixture", 10);
            args.to = WireAddress::All;
            args.id = Some(id.clone());
            args.deadline_at = Some(deadline.clone());
            let send = scope.spawn(move || inner.handle_local_request(LocalRequest::Send { args }));

            let PeerFrame::Publish { receipts, .. } =
                observed.recv_timeout(Duration::from_secs(2)).unwrap()
            else {
                panic!("expected the publication to carry the group reservation");
            };
            let [reservation]: [DeliveryReceipt; 1] = receipts.try_into().unwrap();
            assert_eq!(reservation.status, DeliveryStatus::Pending);
            assert_eq!(reservation.attempts, 1);
            assert!(reservation.updated_at < deadline);
            assert_eq!(
                inner.store.list_wire_receipts(&id).unwrap().as_slice(),
                std::slice::from_ref(&reservation)
            );

            let timeout = Instant::now() + Duration::from_secs(2);
            while now_at() < deadline {
                assert!(
                    Instant::now() < timeout,
                    "group fixture deadline did not elapse"
                );
                std::thread::sleep(Duration::from_millis(10));
            }
            drop(dispatch);
            let (response, _) = send.join().unwrap();
            assert!(matches!(response, LocalResponse::Sent { .. }));

            let PeerFrame::ReceiptUpdate { receipt: expired } =
                observed.recv_timeout(Duration::from_secs(2)).unwrap()
            else {
                panic!("expected the group expiration receipt update");
            };
            assert_eq!(expired.recipient_id, reservation.recipient_id);
            assert_eq!(expired.status, DeliveryStatus::Expired);
            assert_eq!(expired.attempts, 1);
            assert_eq!(inner.store.list_wire_receipts(&id).unwrap(), [expired]);
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
        });
    }

    #[test]
    fn retrying_an_explicit_group_id_preserves_history_in_each_backend() {
        fn check(store: &(impl MessageStore + AgentRegistry)) {
            group_agent(store, "recipient");
            let mut args = send_args("group identity", "preserve previous attempts", 10);
            args.to = WireAddress::All;
            let id = MessageId(Iri::parse("urn:fl:message:explicit-group").unwrap());
            args.id = Some(id.clone());
            let (_, rows) = store.send_wire(args.clone()).unwrap();
            let prior = store
                .update_wire_receipt_for_recipient_id(
                    &id,
                    &rows[0].recipient_id,
                    DeliveryStatus::Pending,
                    true,
                    At::from_unix_millis(11),
                )
                .unwrap()
                .unwrap();
            assert_eq!(prior.attempts, 1);

            assert!(matches!(
                store.send_wire(args),
                Err(StoreError::AlreadyExists(reused)) if &reused == id.iri()
            ));
            assert_eq!(store.list_wire_receipts(&id).unwrap(), [prior]);
        }

        let rig = rig();
        check(rig.inner.store.as_ref());
        check(&fl_core::mem::MemStore::default());
        check(&fl_store::AnyStore::from(fl_store::FerroStore::in_memory()));
    }

    #[test]
    fn group_reservation_is_an_exact_journaled_compare_and_set_in_each_backend() {
        let rig = rig();
        group_agent(&rig.source, "first");
        group_agent(&rig.source, "second");
        let (mut message, rows) = group_mail(&rig, "group compare and set");
        message.deadline_at = Some(At::from_unix_millis(30));
        let now = &At::from_unix_millis(20);
        let mem = fl_core::mem::MemStore::default();
        let ferro = fl_store::AnyStore::from(fl_store::FerroStore::in_memory());
        let redb = rig.inner.store.as_ref();
        for store in [&mem as &dyn MessageStore, &ferro, redb] {
            store
                .import_wire_batch(std::slice::from_ref(&message), &rows)
                .unwrap();
            let (offer, other) = (&rows[0], &rows[1]);
            let mut stale = offer.clone();
            stale.updated_at = now.clone();
            assert!(
                store
                    .claim_wire_group_deliveries(&message, &[stale], now)
                    .unwrap()
                    .is_empty()
            );
            let [claimed]: [DeliveryReceipt; 1] = store
                .claim_wire_group_deliveries(&message, std::slice::from_ref(offer), now)
                .unwrap()
                .try_into()
                .unwrap();
            assert_eq!(
                offer.with_status_update(DeliveryStatus::Pending, true, now.clone()),
                claimed
            );
            assert!(
                store
                    .claim_wire_group_deliveries(&message, std::slice::from_ref(offer), now)
                    .unwrap()
                    .is_empty()
            );
            assert!(
                store
                    .claim_wire_group_deliveries(
                        &message,
                        std::slice::from_ref(other),
                        message.deadline_at.as_ref().unwrap()
                    )
                    .unwrap()
                    .is_empty()
            );
            let updates: Vec<_> = store
                .wire_receipts_after(0)
                .unwrap()
                .into_iter()
                .map(|(_, row)| row)
                .filter(|row| row.attempts != 0)
                .collect();
            assert_eq!(updates, [claimed]);
        }
    }

    #[test]
    fn reconnects_exchange_three_sender_journals_with_asymmetric_histories() {
        use fl_core::agent::AreaRecord;

        let mut left = rig();
        let mut right = rig();
        left.inner.config.node_id = "left@site".into();
        right.inner.config.node_id = "right".into();
        left.inner.start_group_route_discovery();
        right.inner.start_group_route_discovery();
        let source = &left.source;
        let left = &left.inner;
        let right = &right.inner;
        let seed_area = |peer: &DaemonInner<RedbStore>, index, side: &str| {
            let area_key = format!("{side}-{index}");
            peer.store
                .upsert_area(AreaRecord {
                    area_key: area_key.clone(),
                    name: area_key.clone(),
                    path: None,
                    parent: None,
                    purpose: "Test catch-up registry history".into(),
                    updated_at: At::from_unix_millis(index),
                    by: "owner".into(),
                })
                .unwrap();
            area_key
        };
        let seed = |peer: &DaemonInner<RedbStore>, index, side: &str| {
            let (message, _) = peer
                .store
                .send_wire(send_args(&format!("{side}-{index}"), "history", index))
                .unwrap();
            (message.id, seed_area(peer, index, side))
        };
        let first_left = seed(left, 10, "left");
        let first_right = [seed(right, 11, "right"), seed(right, 12, "right")];

        let reconnect = |left_position: (u64, u64, u64), right_position: (u64, u64, u64)| {
            let timeout = Duration::from_secs(5);
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            std::thread::scope(|scope| {
                let accept = scope.spawn(|| {
                    let (tcp, _) = listener.accept().unwrap();
                    right.handle_peer_connection(WsStream::accept(tcp, timeout).unwrap())
                });
                let dial = scope.spawn(|| {
                    left.handle_peer_connection(
                        WsStream::connect(&format!("ws://{address}/wire"), timeout).unwrap(),
                    )
                });
                let deadline = Instant::now() + timeout;
                loop {
                    let left_seen =
                        lock(&left.peer_sync_cursors).position("right", right.journal_incarnation);
                    let right_seen = lock(&right.peer_sync_cursors)
                        .position("left@site", left.journal_incarnation);
                    if left_seen == Some(left_position.into())
                        && right_seen == Some(right_position.into())
                    {
                        break;
                    }
                    if Instant::now() >= deadline {
                        left.shutdown.store(true, Ordering::SeqCst);
                        right.shutdown.store(true, Ordering::SeqCst);
                        panic!(
                            "catch-up did not reach the expected prefixes: {left_seen:?}, {right_seen:?}"
                        );
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
                left.shutdown.store(true, Ordering::SeqCst);
                right.shutdown.store(true, Ordering::SeqCst);
                accept.join().unwrap().unwrap();
                dial.join().unwrap().unwrap();
            });
            left.shutdown.store(false, Ordering::SeqCst);
            right.shutdown.store(false, Ordering::SeqCst);
        };
        let verify = |peer: &DaemonInner<RedbStore>, (id, area): &(MessageId, String)| {
            assert!(peer.store.get_wire_message(id).unwrap().is_some());
            assert_eq!(peer.store.list_wire_receipts(id).unwrap().len(), 1);
            assert!(peer.store.get_area(area).unwrap().is_some());
        };
        reconnect((2, 2, 2), (1, 1, 1));
        verify(right, &first_left);
        for row in &first_right {
            verify(left, row);
        }

        let (mut message, receipts) = source
            .send_wire(send_args("left-13", "history", 13))
            .unwrap();
        message.to = WireAddress::parse("@tree:ops/helper").unwrap();
        let receipt = receipts.into_iter().next().unwrap();
        left.store
            .import_wire_batch(
                std::slice::from_ref(&message),
                std::slice::from_ref(&receipt),
            )
            .unwrap();
        let next = (message.id.clone(), seed_area(left, 13, "left"));
        let (msg_id, area_key) = &next;
        let (_, event) = left.store.registry_events_after(3).unwrap().pop().unwrap();
        let from_left = {
            let (tx, _rx) = mpsc::channel();
            right.register_peer(
                "left@site@host".into(),
                tx,
                Some(PeerSyncProgress {
                    node_id: "left@site".into(),
                    incarnation: left.journal_incarnation,
                    confirmed: (1, 1, 1).into(),
                }),
                None,
            )
        };
        for frame in [
            PeerFrame::Publish {
                group_offer: false,
                message,
                receipts: vec![],
                direct_delivery_proof: None,
            },
            PeerFrame::RegistryUpdate { event },
        ] {
            right.process_incoming_peer_frame(from_left, frame).unwrap();
        }
        assert!(right.store.get_area(area_key).unwrap().is_some());
        assert!(right.store.list_wire_receipts(msg_id).unwrap().is_empty());
        assert_eq!(
            lock(&right.peer_sync_cursors)
                .position("left@site", left.journal_incarnation)
                .unwrap()
                .into_cursors(),
            (1, 1, 1)
        );
        right.unregister_peer(from_left);

        reconnect((4, 3, 4), (4, 4, 4));
        assert_eq!(right.store.list_wire_receipts(msg_id).unwrap(), [receipt]);
        verify(right, &next);
    }

    #[test]
    fn peer_catchup_replays_a_replacement_journal_for_the_same_node() {
        use fl_core::agent::AreaRecord;

        let sender = rig();
        let replacement = rig();
        let mut receiver = rig();
        receiver.inner.config.node_id = "receiving-node".into();
        receiver.inner.start_group_route_discovery();
        assert_eq!(
            sender.inner.config.node_id,
            replacement.inner.config.node_id
        );
        assert_ne!(
            sender.inner.journal_incarnation,
            replacement.inner.journal_incarnation
        );
        let seed = |origin: &Rig, name: &str| {
            let at = At::from_unix_millis(10);
            origin
                .inner
                .store
                .upsert_area(AreaRecord::new(name, None, "Fixture area", at, "owner").unwrap())
                .unwrap();
            origin
                .inner
                .store
                .send_wire(send_args(name, "Fixture mail", 11))
                .unwrap()
        };
        seed(&sender, "old-first");
        seed(&sender, "old-last");
        let (message, receipts) = seed(&replacement, "replacement");

        let reconnect = |origin: &Rig, sender_is_client, expected_after, expected_confirmed| {
            let origin = &origin.inner;
            let downstream = &receiver.inner;
            let timeout = Duration::from_secs(5);
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let address = listener.local_addr().unwrap();
            let send = |mut ws: WsStream| {
                let node = &origin.config.node_id;
                let incarnation = origin.journal_incarnation;
                let (peer, sync, group_handoff) = negotiate_peer_sync(
                    &mut ws,
                    node,
                    &origin.config.host,
                    &origin.config.psk,
                    incarnation,
                    |_, _| (0, 0, 0),
                )
                .unwrap();
                assert_eq!(
                    (
                        peer.remote_last_msg_seq,
                        peer.remote_last_rcpt_seq,
                        peer.remote_last_agent_seq
                    ),
                    expected_after,
                );
                assert!(group_handoff);
                ws.set_read_timeout(Some(timeout)).unwrap();
                ws.send_json(&PeerFrame::GroupRoutes {
                    names: BTreeSet::new(),
                })
                .unwrap();
                assert!(matches!(
                    ws.recv_json::<PeerFrame>().unwrap(),
                    PeerFrame::GroupRoutes { .. }
                ));
                assert!(matches!(
                    ws.recv_json::<PeerFrame>().unwrap(),
                    PeerFrame::PositionedSyncBatch { .. }
                ));
                let (id, frames, _live) =
                    origin.register_peer_with_catchup(peer, sync, None).unwrap();
                for frame in frames {
                    ws.send_json(&frame).unwrap();
                }
                let deadline = Instant::now() + timeout;
                while lock(&downstream.peer_sync_cursors).position(node, incarnation)
                    != Some(expected_confirmed)
                {
                    assert!(
                        Instant::now() < deadline,
                        "catch-up did not reach {expected_confirmed:?}"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                ws.close().unwrap();
                origin.unregister_peer(id);
            };
            std::thread::scope(|scope| {
                let server = scope.spawn(|| {
                    let (tcp, _) = listener.accept().unwrap();
                    let ws = WsStream::accept(tcp, timeout).unwrap();
                    if sender_is_client {
                        downstream.handle_peer_connection(ws).unwrap();
                    } else {
                        send(ws);
                    }
                });
                let ws = WsStream::connect(&format!("ws://{address}/wire"), timeout).unwrap();
                if sender_is_client {
                    send(ws);
                } else {
                    downstream.handle_peer_connection(ws).unwrap();
                }
                server.join().unwrap();
            });
        };
        reconnect(&sender, true, (0, 0, 0), (2, 2, 2).into());
        reconnect(&sender, false, (2, 2, 2), (2, 2, 2).into());
        reconnect(&replacement, false, (0, 0, 0), (1, 1, 1).into());
        assert_eq!(
            receiver
                .inner
                .store
                .get_wire_message(&message.id)
                .unwrap()
                .as_ref(),
            Some(&message)
        );
        assert_eq!(
            receiver
                .inner
                .store
                .list_wire_receipts(&message.id)
                .unwrap(),
            receipts
        );
        assert!(
            receiver
                .inner
                .store
                .get_area("replacement")
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn legacy_receivers_get_bounded_replay_even_if_they_advertise_unrelated_offsets() {
        use fl_core::ferrowire::peer_sync::MAX_SYNC_BATCH_ITEMS;

        let rig = rig();
        let (message, _) = rig
            .source
            .send_wire(send_args("history", "body", 10))
            .unwrap();
        let messages: Vec<_> = (1..=MAX_SYNC_BATCH_ITEMS + 1)
            .map(|index| {
                let mut message = message.clone();
                message.id = MessageId(fl_core::ids::seq_iri(index as u64));
                message.thread_id = message.id.clone();
                message.to = WireAddress::parse("@tree:ops/helper").unwrap();
                message
            })
            .collect();
        rig.inner.store.import_wire_batch(&messages, &[]).unwrap();
        let (peer, frames, _) = rig
            .inner
            .register_peer_with_catchup(
                crate::peer::PeerHandshakeOutcome {
                    remote_node_id: "legacy".into(),
                    remote_host: "legacy-host".into(),
                    remote_last_msg_seq: u64::MAX,
                    remote_last_rcpt_seq: u64::MAX,
                    remote_last_agent_seq: u64::MAX,
                },
                None,
                None,
            )
            .unwrap();
        let [first, second] = frames.as_slice() else {
            panic!("expected two bounded legacy batches")
        };
        assert!(
            matches!(first, PeerFrame::SyncBatch { messages, .. } if messages.len() == MAX_SYNC_BATCH_ITEMS)
        );
        assert!(matches!(second, PeerFrame::SyncBatch { messages, .. } if messages.len() == 1));
        rig.inner.unregister_peer(peer);
    }

    #[test]
    fn proofless_v2_direct_frames_remain_inbox_only_when_a_route_registers() {
        let rig = rig();
        let (history, history_receipts) = rig
            .source
            .send_wire(mail("test-recipient", "proofless catch-up"))
            .unwrap();
        let (relay, relay_receipts) = rig
            .source
            .send_wire(mail("test-recipient", "proofless live relay"))
            .unwrap();
        for frame in [
            serde_json::json!({
                "type": "sync_batch",
                "registry_events": [],
                "messages": [&history],
                "receipts": &history_receipts,
            }),
            serde_json::json!({
                "type": "publish",
                "message": &relay,
                "receipts": &relay_receipts,
            }),
        ] {
            rig.inner
                .process_incoming_peer_frame(rig.sender, serde_json::from_value(frame).unwrap())
                .unwrap();
        }

        let store = &rig.inner.store;
        assert_eq!(
            store
                .wire_peer_inbox_only_messages(&[&history.id, &relay.id])
                .unwrap(),
            [history.id.clone(), relay.id.clone()].into_iter().collect()
        );

        let socket_path = rig._tmp.path().join("webhook.sock");
        let listener = UnixListener::bind(&socket_path).unwrap();
        listener.set_nonblocking(true).unwrap();
        rig.inner.handle_local_request(LocalRequest::RegisterRoute {
            persona: "test-recipient".into(),
            route: VendorRoute::Webhook { socket_path },
        });

        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert_eq!(
            store.list_wire_receipts(&history.id).unwrap(),
            history_receipts
        );
        assert_eq!(store.list_wire_receipts(&relay.id).unwrap(), relay_receipts);
    }

    #[test]
    fn a_pending_receipt_with_an_attempt_blocks_stale_first_delivery_evidence() {
        let rig = rig();
        let (message, receipts) = rig
            .source
            .send_wire_awaiting_daemon(mail("test-recipient", "attempted delivery"))
            .unwrap();
        let [proof] = rig
            .source
            .wire_unattempted_delivery_proofs(&[&message.id])
            .unwrap()
            .try_into()
            .unwrap();
        assert_eq!(proof, receipts[0]);
        assert!(rig.source.claim_wire_delivery(&proof).unwrap());
        let attempted = rig
            .source
            .update_wire_receipt(
                &message.id,
                "test-recipient",
                DeliveryStatus::Pending,
                true,
                now_at(),
            )
            .unwrap()
            .unwrap();

        let frame = PeerFrame::SyncBatch {
            registry_events: vec![],
            messages: vec![message.clone()],
            receipts: vec![attempted.clone()],
            direct_delivery_proofs: Some(vec![proof]),
        };
        rig.inner
            .process_incoming_peer_frame(rig.sender, frame)
            .unwrap();

        let store = &rig.inner.store;
        assert_eq!(store.list_wire_receipts(&message.id).unwrap(), [attempted]);
        assert!(
            store
                .wire_peer_inbox_only_messages(&[&message.id])
                .unwrap()
                .contains(&message.id)
        );
        assert!(store.list_wire_delivery_admissions().unwrap().is_empty());
    }

    #[test]
    fn v2_direct_proof_allows_one_submission_on_late_route_registration() {
        for catch_up in [false, true] {
            let rig = rig();
            let (message, receipts) = rig
                .source
                .send_wire_awaiting_daemon(mail("test-recipient", "first delivery"))
                .unwrap();
            let proof = rig
                .source
                .wire_unattempted_delivery_proofs(&[&message.id])
                .unwrap();
            assert_eq!(proof, receipts);
            let frame = if catch_up {
                serde_json::json!({
                    "type": "sync_batch",
                    "registry_events": [],
                    "messages": [&message],
                    "receipts": &receipts,
                    "direct_delivery_proofs": proof,
                })
            } else {
                serde_json::json!({
                    "type": "publish",
                    "message": &message,
                    "receipts": &receipts,
                    "direct_delivery_proof": { "unattempted": &proof[0] },
                })
            };
            let receive = || {
                rig.inner
                    .process_incoming_peer_frame(
                        rig.sender,
                        serde_json::from_value(frame.clone()).unwrap(),
                    )
                    .unwrap();
            };
            receive();
            let store = &rig.inner.store;
            assert_eq!(
                store
                    .wire_unattempted_delivery_proofs(&[&message.id])
                    .unwrap(),
                receipts
            );

            let socket_path = rig._tmp.path().join("webhook.sock");
            let listener = UnixListener::bind(&socket_path).unwrap();
            listener.set_nonblocking(true).unwrap();
            let register = || {
                rig.inner.handle_local_request(LocalRequest::RegisterRoute {
                    persona: "test-recipient".into(),
                    route: VendorRoute::Webhook {
                        socket_path: socket_path.clone(),
                    },
                })
            };
            assert!(matches!(register().0, LocalResponse::RouteRegistered));
            let (stream, _) = listener.accept().unwrap();
            let mut body = String::new();
            BufReader::new(stream).read_line(&mut body).unwrap();
            assert_eq!(serde_json::from_str::<WireMessage>(&body).unwrap(), message);

            receive();
            register();
            assert_eq!(
                listener.accept().unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            let delivered = store.list_wire_receipts(&message.id).unwrap();
            assert_eq!(delivered[0].status, DeliveryStatus::Acked);
            assert_eq!(delivered[0].attempts, 1);
        }
    }

    #[test]
    fn a_bad_message_in_a_sync_batch_is_skipped_warned_and_never_forwarded() {
        let rig = rig();
        let store = &rig.inner.store;
        let (existing, _) = store.send_wire(send_args("held", "held body", 5)).unwrap();
        let (good_a, _) = rig
            .source
            .send_wire(send_args("one", "first good body", 10))
            .unwrap();
        let (good_b, _) = rig
            .source
            .send_wire(send_args("two", "second good body", 11))
            .unwrap();
        let (bad_new, _) = rig
            .source
            .send_wire(send_args("bad", "valid when sent", 12))
            .unwrap();
        let mut tampered = existing.clone();
        tampered.body = "SECRET tampered body".into();
        let mut invalid = bad_new.clone();
        invalid.body = "   ".into();

        rig.inner
            .process_incoming_peer_frame(
                rig.sender,
                PeerFrame::SyncBatch {
                    registry_events: vec![],
                    messages: vec![good_a.clone(), tampered, invalid.clone(), good_b.clone()],
                    receipts: vec![],
                    direct_delivery_proofs: None,
                },
            )
            .unwrap();

        // Both good messages were imported around the two bad ones.
        assert_eq!(store.get_wire_message(&good_a.id).unwrap().unwrap(), good_a);
        assert_eq!(store.get_wire_message(&good_b.id).unwrap().unwrap(), good_b);
        // The tampered copy did not replace the stored one, and the invalid one was not stored.
        assert_eq!(
            store.get_wire_message(&existing.id).unwrap().unwrap(),
            existing
        );
        assert!(store.get_wire_message(&invalid.id).unwrap().is_none());
        // Only what was stored is forwarded; a refused message never reaches peers (or dispatch).
        let forwarded = published_ids(&rig.observed);
        assert_eq!(forwarded.len(), 2, "{forwarded:?}");
        assert!(forwarded.contains(&good_a.id) && forwarded.contains(&good_b.id));
        // One warning names the peer, the frame and both skipped ids, and never a body.
        let warnings = take_warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        let line = &warnings[0];
        assert!(
            line.contains("SyncBatch") && line.contains("peer-a"),
            "{line}"
        );
        assert!(line.contains("skipped 2 item(s)"), "{line}");
        assert!(line.contains(existing.id.as_str()) && line.contains(invalid.id.as_str()));
        assert!(
            !line.contains("SECRET") && !line.contains("tampered body"),
            "{line}"
        );
    }

    #[test]
    fn a_clean_sync_batch_imports_everything_and_warns_about_nothing() {
        let rig = rig();
        let (a, _) = rig.source.send_wire(send_args("a", "body a", 10)).unwrap();
        let (b, _) = rig.source.send_wire(send_args("b", "body b", 11)).unwrap();
        rig.inner
            .process_incoming_peer_frame(
                rig.sender,
                PeerFrame::SyncBatch {
                    registry_events: vec![],
                    messages: vec![a.clone(), b.clone()],
                    receipts: vec![],
                    direct_delivery_proofs: None,
                },
            )
            .unwrap();
        assert!(rig.inner.store.get_wire_message(&a.id).unwrap().is_some());
        assert!(rig.inner.store.get_wire_message(&b.id).unwrap().is_some());
        assert_eq!(published_ids(&rig.observed).len(), 2);
        assert!(take_warnings().is_empty());
    }

    #[test]
    fn a_single_published_message_that_fails_validation_is_not_forwarded() {
        let rig = rig();
        let (m, _) = rig.source.send_wire(send_args("x", "body x", 10)).unwrap();
        let mut invalid = m.clone();
        invalid.body = "  ".into();
        rig.inner
            .process_incoming_peer_frame(
                rig.sender,
                PeerFrame::Publish {
                    group_offer: false,
                    message: invalid.clone(),
                    receipts: vec![],
                    direct_delivery_proof: None,
                },
            )
            .unwrap();
        assert!(
            rig.inner
                .store
                .get_wire_message(&invalid.id)
                .unwrap()
                .is_none()
        );
        assert!(published_ids(&rig.observed).is_empty());
        assert_eq!(take_warnings().len(), 1);
    }

    /// A subscriber on the rig's daemon that sees every message event.
    fn subscribe_all(rig: &Rig) -> Receiver<LocalEvent> {
        let (tx, rx) = mpsc::channel();
        lock(&rig.inner.subscribers).push(Subscriber {
            recipient: None,
            correlation_id: None,
            tx,
        });
        rx
    }

    fn message_events(rx: &Receiver<LocalEvent>) -> usize {
        rx.try_iter()
            .filter(|e| matches!(e, LocalEvent::Message { .. }))
            .count()
    }

    #[test]
    fn a_split_tree_catchup_notifies_and_dispatches_a_new_recipient_once() {
        let rig = rig();
        let all = subscribe_all(&rig);
        let (mut message, receipts) = rig.source.send_wire(send_args("tree", "body", 10)).unwrap();
        message.to = WireAddress::parse("@tree:ops/helper").unwrap();
        message.correlation_id = Some(message.id.clone());
        let receipt = receipts[0].clone();
        let (tx, recipient_events) = mpsc::channel();
        lock(&rig.inner.subscribers).push(Subscriber {
            recipient: Some(receipt.recipient_name.clone()),
            correlation_id: message.correlation_id.clone(),
            tx,
        });
        let socket_path = rig._tmp.path().join("tree-webhook.sock");
        let listener = UnixListener::bind(&socket_path).unwrap();
        listener.set_nonblocking(true).unwrap();
        rig.inner.handle_local_request(LocalRequest::RegisterRoute {
            persona: receipt.recipient_name.clone(),
            route: VendorRoute::Webhook { socket_path },
        });
        let (first, _first_incoming) =
            register_incoming_sync(&rig.inner, PeerJournalPositions::default());
        let (overlap, _overlap_incoming) =
            register_incoming_sync(&rig.inner, PeerJournalPositions::default());
        let first_envelope = PeerFrame::PositionedSyncBatch {
            position: PeerSyncPosition {
                after: PeerJournalPositions::default(),
                through: (1, 0, 0).into(),
                receipt_message_through: 0,
            },
            batch: PeerSyncBatch {
                messages: vec![message.clone()],
                ..Default::default()
            },
        };
        let later_receipt = PeerFrame::PositionedSyncBatch {
            position: PeerSyncPosition {
                after: (1, 0, 0).into(),
                through: (1, 1, 0).into(),
                receipt_message_through: 1,
            },
            batch: PeerSyncBatch {
                receipts: vec![receipt.clone()],
                ..Default::default()
            },
        };
        let send = |link, frame| rig.inner.process_incoming_peer_frame(link, frame).unwrap();
        send(first, first_envelope.clone());
        assert_eq!(message_events(&all), 1);
        assert_eq!(message_events(&recipient_events), 0);
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );

        send(first, later_receipt.clone());
        send(overlap, first_envelope);
        send(overlap, later_receipt);
        assert_eq!(message_events(&all), 0);
        assert_eq!(message_events(&recipient_events), 1);
        let (stream, _) = listener.accept().unwrap();
        let mut delivered = String::new();
        BufReader::new(stream).read_line(&mut delivered).unwrap();
        assert!(delivered.contains(message.id.as_str()), "{delivered}");
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        let forwarded: Vec<_> = rig
            .observed
            .try_iter()
            .filter_map(|frame| match frame {
                PeerFrame::ReceiptUpdate { receipt } => Some(receipt.status),
                _ => None,
            })
            .collect();
        assert_eq!(forwarded, [DeliveryStatus::Pending, DeliveryStatus::Acked]);
    }

    #[test]
    fn overlapping_positioned_direct_receipts_notify_only_the_committed_change() {
        let rig = rig();
        let events = subscribe_all(&rig);
        let (message, receipts) = rig
            .source
            .send_wire(send_args("direct", "body", 10))
            .unwrap();
        let delivered = receipts[0].with_status_update(
            DeliveryStatus::Delivered,
            true,
            At::from_unix_millis(11),
        );
        let acked =
            delivered.with_status_update(DeliveryStatus::Acked, false, At::from_unix_millis(12));
        let (first, _first_incoming) =
            register_incoming_sync(&rig.inner, PeerJournalPositions::default());
        let (overlap, _overlap_incoming) =
            register_incoming_sync(&rig.inner, PeerJournalPositions::default());
        let send = |link, receipts: Vec<DeliveryReceipt>| {
            rig.inner
                .process_incoming_peer_frame(
                    link,
                    PeerFrame::PositionedSyncBatch {
                        position: PeerSyncPosition {
                            after: PeerJournalPositions::default(),
                            through: (1, receipts.len() as u64, 0).into(),
                            receipt_message_through: 1,
                        },
                        batch: PeerSyncBatch {
                            messages: vec![message.clone()],
                            receipts,
                            ..Default::default()
                        },
                    },
                )
                .unwrap();
        };

        send(first, vec![delivered.clone(), acked.clone()]);
        send(overlap, vec![delivered, acked.clone()]);
        let announced: Vec<_> = events
            .try_iter()
            .filter_map(|event| match event {
                LocalEvent::Receipt { receipt } => Some(receipt),
                _ => None,
            })
            .collect();
        assert_eq!(announced, [acked]);
    }

    #[test]
    fn positioned_catchup_warns_for_every_terminal_receipt() {
        let rig = rig();
        let (_message, receipts) = rig
            .source
            .send_wire(send_args("direct", "body", 10))
            .unwrap();
        let rejected_receipts: Vec<_> = (0..WARN_MAX_LISTED_SKIPS + 3)
            .map(|index| {
                let mut row = receipts[0].clone();
                row.recipient_id = Iri::parse(&format!("urn:fl:agent:missing-{index}")).unwrap();
                row
            })
            .collect();
        let after = (1, 0, 0).into();
        let through: PeerJournalPositions = (1, rejected_receipts.len() as u64, 0).into();
        let (link, _incoming) = register_incoming_sync(&rig.inner, after);
        rig.inner
            .process_incoming_peer_frame(
                link,
                PeerFrame::PositionedSyncBatch {
                    position: PeerSyncPosition {
                        after,
                        through,
                        receipt_message_through: 1,
                    },
                    batch: PeerSyncBatch {
                        receipts: rejected_receipts.clone(),
                        ..Default::default()
                    },
                },
            )
            .unwrap();
        let warnings = take_warnings();
        assert_eq!(warnings.len(), rejected_receipts.len());
        for (warning, receipt) in warnings.iter().zip(rejected_receipts) {
            assert!(warning.contains("terminal disposition"));
            assert!(warning.contains("receipt for an unknown message"));
            assert!(warning.contains(receipt.message_id.as_str()));
            assert!(warning.contains(receipt.recipient_id.as_str()));
        }
        assert_eq!(
            lock(&rig.inner.peer_sync_cursors)
                .position("peer-a", FIXTURE_JOURNAL)
                .unwrap(),
            through
        );
    }

    #[test]
    fn a_valid_publish_with_a_rejected_receipt_is_still_announced_once() {
        let rig = rig();
        let events = subscribe_all(&rig);
        let (m, _) = rig
            .source
            .send_wire(send_args("x", "valid body", 10))
            .unwrap();
        let (other, other_receipts) = rig
            .source
            .send_wire(send_args("y", "other body", 11))
            .unwrap();
        // A receipt for a message the destination has never seen: the store refuses it.
        let stray = other_receipts[0].clone();
        assert_eq!(stray.message_id, other.id);
        let publish = PeerFrame::Publish {
            group_offer: false,
            message: m.clone(),
            receipts: vec![stray],
            direct_delivery_proof: None,
        };

        rig.inner
            .process_incoming_peer_frame(rig.sender, publish.clone())
            .unwrap();

        assert_eq!(rig.inner.store.get_wire_message(&m.id).unwrap().unwrap(), m);
        assert_eq!(published_ids(&rig.observed), vec![m.id.clone()]);
        assert_eq!(message_events(&events), 1);
        let warnings = take_warnings();
        assert_eq!(warnings.len(), 1, "{warnings:?}");
        assert!(
            warnings[0].contains("receipt for") && warnings[0].contains(other.id.as_str()),
            "{warnings:?}"
        );

        // The same publish arriving again is known: it is not announced or forwarded twice.
        rig.inner
            .process_incoming_peer_frame(rig.sender, publish)
            .unwrap();
        assert!(published_ids(&rig.observed).is_empty());
        assert_eq!(message_events(&events), 0);
    }

    #[test]
    fn a_warning_escapes_peer_controlled_text_and_caps_what_it_lists() {
        use fl_core::ferrowire::{WireImportRejectReason, WireImportRejection};
        let evil_peer = "node\u{1b}[31m@host\nforged: line";
        let id = |text: String| MessageId(fl_core::iri::Iri::parse(&text).unwrap());
        let long_id = id(format!("urn:m:{}", "z".repeat(500)));
        let rejected: Vec<WireImportRejection> = (0..25)
            .map(|i| WireImportRejection {
                message_id: if i == 0 {
                    long_id.clone()
                } else {
                    id(format!("urn:m:msg-{i}\u{1b}[2J"))
                },
                is_receipt: i % 2 == 1,
                recipient_id: None,
                reason: WireImportRejectReason::InvalidMessage,
                detail: "SECRET body text".into(),
            })
            .collect();
        let report = WireImportReport {
            imported_messages: 3,
            imported_receipts: 4,
            rejected,
            ..Default::default()
        };

        let line = import_warning(evil_peer, "SyncBatch", &Ok(report)).unwrap();

        assert!(!line.chars().any(char::is_control), "{line:?}");
        assert!(line.contains("\\u{1b}") && line.contains("\\n"), "{line}");
        assert!(line.contains("skipped 25 item(s)"), "{line}");
        assert!(line.contains("and 15 more"), "{line}");
        assert!(line.contains("msg-9") && !line.contains("msg-10"), "{line}");
        assert!(!line.contains(&"z".repeat(100)), "{line}");
        assert!(line.contains('\u{2026}'), "{line}");
        assert!(!line.contains("SECRET"), "{line}");
        // The whole line stays bounded however long the peer-supplied text was.
        assert!(line.chars().count() < 1500, "{}", line.chars().count());
    }

    #[test]
    fn two_daemons_keep_history_and_push_live_mail_with_proof() {
        let tmp = TempDir::new().unwrap();
        let store_a = Arc::new(RedbStore::open(&tmp.path().join("a.redb")).unwrap());
        let store_b = Arc::new(RedbStore::open(&tmp.path().join("b.redb")).unwrap());

        // Pre-populate a message on store_a before daemon B connects to verify initial SyncBatch catch-up
        let (boot_msg, _) = store_a
            .send_wire(SendWireArgs {
                id: None,
                sender_id: None,
                sender_name: "test-sender".into(),
                sender_host: Some("node-a".into()),
                to: WireAddress::AgentName("test-recipient".into()),
                kind: MessageKind::Mail,
                urgency: MessageUrgency::Normal,
                durable: true,
                subject: "catchup".into(),
                body: "sent before peer connected".into(),
                reply_to: None,
                thread_id: None,
                deadline_at: None,
                at: At::from_unix_millis(10),
            })
            .unwrap();

        let sock_a = tmp.path().join("wire-a.sock");
        let daemon_a = spawn_daemon(
            Arc::clone(&store_a),
            DaemonConfig {
                node_id: "node-a".into(),
                host: "host-a".into(),
                socket_path: sock_a.clone(),
                routes_path: Some(tmp.path().join("routes-a.json")),
                home_override: Some(tmp.path().to_path_buf()),
                listen_addr: Some("127.0.0.1:0".into()),
                peers: vec![],
                psk: b"top-secret-psk".to_vec(),
            },
        )
        .unwrap();
        let addr_a = daemon_a.listen_addr().unwrap().to_string();

        // Set up a webhook Unix listener for the recipient on host B to verify push delivery + auto-Ack propagation
        let webhook_sock = tmp.path().join("recipient-webhook.sock");
        let webhook_listener = UnixListener::bind(&webhook_sock).unwrap();

        let sock_b = tmp.path().join("wire-b.sock");
        let _daemon_b = spawn_daemon(
            Arc::clone(&store_b),
            DaemonConfig {
                node_id: "node-b".into(),
                host: "host-b".into(),
                socket_path: sock_b.clone(),
                routes_path: Some(tmp.path().join("routes-b.json")),
                home_override: Some(tmp.path().to_path_buf()),
                listen_addr: None,
                peers: vec![format!("ws://{addr_a}/wire")],
                psk: b"top-secret-psk".to_vec(),
            },
        )
        .unwrap();

        // Wait for initial SyncBatch to reach store_b
        let deadline = Instant::now() + Duration::from_secs(3);
        while store_b.get_wire_message(&boot_msg.id).unwrap().is_none() {
            assert!(Instant::now() < deadline, "timed out waiting for SyncBatch");
            std::thread::sleep(Duration::from_millis(20));
        }

        // Register the webhook after receiving history. It can only deliver an admitted row.
        let mut client_b = LocalClient::connect(&sock_b, Duration::from_secs(1)).unwrap();
        client_b
            .request(&LocalRequest::RegisterRoute {
                persona: "test-recipient".into(),
                route: VendorRoute::Webhook {
                    socket_path: webhook_sock,
                },
            })
            .unwrap();

        webhook_listener.set_nonblocking(true).unwrap();
        assert_eq!(
            webhook_listener.accept().unwrap_err().kind(),
            io::ErrorKind::WouldBlock
        );
        assert!(store_b.list_wire_receipts(&boot_msg.id).unwrap()[0].is_unattempted());

        // Now test live Ask -> Subscribe -> Reply across the two daemons
        let mut client_a = LocalClient::connect(&sock_a, Duration::from_secs(1)).unwrap();
        let LocalResponse::Sent {
            message: ask_msg, ..
        } = client_a
            .request(&LocalRequest::Send {
                args: SendWireArgs {
                    id: None,
                    sender_id: None,
                    sender_name: "test-sender".into(),
                    sender_host: None,
                    to: WireAddress::AgentName("test-recipient".into()),
                    kind: MessageKind::Ask,
                    urgency: MessageUrgency::Urgent,
                    durable: false,
                    subject: "status?".into(),
                    body: "need status".into(),
                    reply_to: None,
                    thread_id: None,
                    deadline_at: None,
                    at: At::from_unix_millis(50),
                },
            })
            .unwrap()
        else {
            panic!("expected Sent");
        };

        let deadline = Instant::now() + Duration::from_secs(3);
        let stream = loop {
            match webhook_listener.accept() {
                Ok((stream, _)) => break stream,
                Err(error) if error.kind() == io::ErrorKind::WouldBlock => {
                    assert!(
                        Instant::now() < deadline,
                        "timed out waiting for the live Ask"
                    );
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(error) => panic!("failed to accept webhook: {error}"),
            }
        };
        stream
            .set_read_timeout(Some(Duration::from_secs(1)))
            .unwrap();
        let mut line = String::new();
        BufReader::new(stream).read_line(&mut line).unwrap();
        assert_eq!(serde_json::from_str::<WireMessage>(&line).unwrap(), ask_msg);
        while store_a.list_wire_receipts(&ask_msg.id).unwrap()[0].status != DeliveryStatus::Acked {
            assert!(
                Instant::now() < deadline,
                "timed out waiting for Acked receipt"
            );
            std::thread::sleep(Duration::from_millis(10));
        }

        // Subscribe on daemon A for replies correlated to ask_msg.id
        let mut sub_a = LocalClient::connect(&sock_a, Duration::from_secs(1)).unwrap();
        sub_a
            .subscribe(Some("test-sender".into()), Some(ask_msg.id.clone()))
            .unwrap();

        // Wait until ask_msg is present on daemon B, then send Reply on daemon B
        let deadline = Instant::now() + Duration::from_secs(3);
        while store_b.get_wire_message(&ask_msg.id).unwrap().is_none() {
            assert!(Instant::now() < deadline, "timed out waiting for ask_msg");
            std::thread::sleep(Duration::from_millis(10));
        }

        let mut reply_client_b = LocalClient::connect(&sock_b, Duration::from_secs(1)).unwrap();
        reply_client_b
            .request(&LocalRequest::Send {
                args: SendWireArgs {
                    id: None,
                    sender_id: None,
                    sender_name: "test-recipient".into(),
                    sender_host: None,
                    to: WireAddress::AgentName("test-sender".into()),
                    kind: MessageKind::Reply,
                    urgency: MessageUrgency::Normal,
                    durable: false,
                    subject: "Re: status?".into(),
                    body: "all green".into(),
                    reply_to: Some(ask_msg.id.clone()),
                    thread_id: None,
                    deadline_at: None,
                    at: At::from_unix_millis(60),
                },
            })
            .unwrap();

        let ev = sub_a
            .wait_for_event(Duration::from_secs(3))
            .unwrap()
            .expect("expected reply event on subscriber");
        match ev {
            LocalEvent::Message { message } => {
                assert_eq!(message.kind, MessageKind::Reply);
                assert_eq!(message.correlation_id, Some(ask_msg.id));
                assert_eq!(message.body, "all green");
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    fn test_config(tmp: &Path, name: &str) -> DaemonConfig {
        DaemonConfig {
            node_id: name.into(),
            host: format!("host-{name}"),
            socket_path: tmp.join(format!("{name}.sock")),
            routes_path: Some(tmp.join(format!("routes-{name}.json"))),
            home_override: Some(tmp.to_path_buf()),
            listen_addr: None,
            peers: vec![],
            psk: b"audit-psk".to_vec(),
        }
    }

    fn mail(to: &str, subject: &str) -> SendWireArgs {
        SendWireArgs {
            id: None,
            sender_id: None,
            sender_name: "test-sender".into(),
            sender_host: None,
            to: WireAddress::AgentName(to.into()),
            kind: MessageKind::Mail,
            urgency: MessageUrgency::Normal,
            durable: true,
            subject: subject.into(),
            body: "body".into(),
            reply_to: None,
            thread_id: None,
            deadline_at: None,
            at: At::from_unix_millis(10),
        }
    }

    /// A dispatch runs route discovery on a working copy; routes it prunes (a derived Claude
    /// session name, a dead pid) must leave the live table, `Status` and the saved file too.
    #[test]
    fn a_route_pruned_during_dispatch_leaves_status_and_the_saved_file() {
        let tmp = TempDir::new().unwrap();
        let sessions = tmp.path().join(".claude").join("sessions");
        fs::create_dir_all(&sessions).unwrap();
        fs::write(
            sessions.join("4242.json"),
            r#"{"sessionId":"s-derived","name":"lmcfarlin-e6","nameSource":"derived"}"#,
        )
        .unwrap();
        let store = Arc::new(RedbStore::open(&tmp.path().join("s.redb")).unwrap());
        let cfg = test_config(tmp.path(), "prune");
        let sock = cfg.socket_path.clone();
        let routes_file = cfg.routes_path.clone().unwrap();
        let _daemon = spawn_daemon(Arc::clone(&store), cfg).unwrap();
        let request = |req: LocalRequest| {
            LocalClient::connect(&sock, Duration::from_secs(5))
                .unwrap()
                .request(&req)
                .unwrap()
        };
        let status_personas = || match request(LocalRequest::Status) {
            LocalResponse::Status(st) => {
                st.routes.into_iter().map(|r| r.persona).collect::<Vec<_>>()
            }
            other => panic!("unexpected response: {other:?}"),
        };
        request(LocalRequest::RegisterRoute {
            persona: "lmcfarlin-e6".into(),
            route: VendorRoute::Claude {
                pid: 4242,
                session_id: "s-derived".into(),
                socket_path: tmp.path().join("claude.sock"),
                key_path: None,
            },
        });
        assert_eq!(status_personas(), vec!["lmcfarlin-e6"]);

        // Any send runs a dispatch, whose discovery prunes the derived route.
        request(LocalRequest::Send {
            args: mail("test-recipient", "prune"),
        });
        assert!(
            status_personas().is_empty(),
            "the pruned route must not linger in Status"
        );
        // The next RegisterRoute saves the live table; the pruned route must not come back.
        request(LocalRequest::RegisterRoute {
            persona: "other".into(),
            route: VendorRoute::Codex {
                thread_id: "t".into(),
                cwd: None,
            },
        });
        let saved = fs::read_to_string(&routes_file).unwrap();
        assert!(saved.contains("other"), "{saved}");
        assert!(!saved.contains("lmcfarlin-e6"), "{saved}");
    }

    /// Audit D-1: the dispatch ran vendor CLIs while holding the route-table lock, so one slow
    /// `codex` froze `Status` and `RegisterRoute` for as long as it ran.
    #[test]
    fn status_and_route_registration_do_not_wait_behind_a_slow_vendor_delivery() {
        use std::os::unix::fs::PermissionsExt;
        let _codex_lock = crate::dispatcher::CODEX_ENV_LOCK
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let tmp = TempDir::new().unwrap();
        let slow = tmp.path().join("slow-codex.sh");
        fs::write(&slow, "#!/bin/sh\nsleep 2\n").unwrap();
        fs::set_permissions(&slow, fs::Permissions::from_mode(0o755)).unwrap();
        // SAFETY: serialised by CODEX_ENV_LOCK; restored below.
        let prev = std::env::var_os("FL_WIRE_CODEX_BIN");
        unsafe { std::env::set_var("FL_WIRE_CODEX_BIN", &slow) };

        let store = Arc::new(RedbStore::open(&tmp.path().join("s.redb")).unwrap());
        let cfg = test_config(tmp.path(), "slow");
        let sock = cfg.socket_path.clone();
        let _daemon = spawn_daemon(Arc::clone(&store), cfg).unwrap();

        let mut reg = LocalClient::connect(&sock, Duration::from_secs(5)).unwrap();
        reg.request(&LocalRequest::RegisterRoute {
            persona: "test-recipient".into(),
            route: VendorRoute::Codex {
                thread_id: "t1".into(),
                cwd: None,
            },
        })
        .unwrap();

        let send_sock = sock.clone();
        let sender = std::thread::spawn(move || {
            let mut c = LocalClient::connect(&send_sock, Duration::from_secs(10)).unwrap();
            c.request(&LocalRequest::Send {
                args: mail("test-recipient", "slow one"),
            })
            .map(|_| ())
        });
        std::thread::sleep(Duration::from_millis(300));

        let started = Instant::now();
        let mut probe = LocalClient::connect(&sock, Duration::from_secs(5)).unwrap();
        probe.request(&LocalRequest::Status).unwrap();
        // The daemon serves one request per connection.
        let mut probe = LocalClient::connect(&sock, Duration::from_secs(5)).unwrap();
        probe
            .request(&LocalRequest::RegisterRoute {
                persona: "other".into(),
                route: VendorRoute::Codex {
                    thread_id: "t2".into(),
                    cwd: None,
                },
            })
            .unwrap();
        let waited = started.elapsed();

        sender.join().unwrap().unwrap();
        unsafe {
            match prev {
                Some(v) => std::env::set_var("FL_WIRE_CODEX_BIN", v),
                None => std::env::remove_var("FL_WIRE_CODEX_BIN"),
            }
        }
        assert!(
            waited < Duration::from_millis(1200),
            "Status/RegisterRoute waited {waited:?} behind a vendor delivery"
        );
    }

    #[test]
    fn oversize_request_line_is_refused_and_the_daemon_keeps_serving() {
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(RedbStore::open(&tmp.path().join("s.redb")).unwrap());
        let cfg = test_config(tmp.path(), "big");
        let sock = cfg.socket_path.clone();
        let _daemon = spawn_daemon(store, cfg).unwrap();

        let mut raw = UnixStream::connect(&sock).unwrap();
        raw.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let chunk = vec![b'a'; 64 * 1024];
        let mut sent = 0u64;
        // The daemon stops reading at the cap; writes after that may fail, which is fine.
        while sent < MAX_LOCAL_REQUEST_BYTES + 1024 * 1024 {
            if raw.write_all(&chunk).is_err() {
                break;
            }
            sent += chunk.len() as u64;
        }
        let mut resp = String::new();
        BufReader::new(&raw).read_line(&mut resp).unwrap();
        assert!(resp.contains("exceeds"), "{resp}");

        let mut ok = LocalClient::connect(&sock, Duration::from_secs(2)).unwrap();
        assert!(matches!(
            ok.request(&LocalRequest::Status).unwrap(),
            LocalResponse::Status(_)
        ));
    }

    #[test]
    fn malformed_and_unknown_requests_get_an_error_not_a_dead_daemon() {
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(RedbStore::open(&tmp.path().join("s.redb")).unwrap());
        let cfg = test_config(tmp.path(), "bad");
        let sock = cfg.socket_path.clone();
        let _daemon = spawn_daemon(store, cfg).unwrap();
        for line in [
            "not json\n",
            "{}\n",
            "{\"op\":\"nope\"}\n",
            "{\"op\":\"send\"}\n",
        ] {
            let mut raw = UnixStream::connect(&sock).unwrap();
            raw.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
            raw.write_all(line.as_bytes()).unwrap();
            let mut resp = String::new();
            BufReader::new(&raw).read_line(&mut resp).unwrap();
            assert!(resp.contains("invalid request JSON"), "{line:?} -> {resp}");
        }
        // A client that connects and hangs up sends nothing; the daemon must shrug it off.
        drop(UnixStream::connect(&sock).unwrap());
        let mut ok = LocalClient::connect(&sock, Duration::from_secs(2)).unwrap();
        assert!(ok.request(&LocalRequest::Status).is_ok());
    }

    #[test]
    fn a_networked_daemon_needs_a_pre_shared_key() {
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(RedbStore::open(&tmp.path().join("s.redb")).unwrap());
        let mut cfg = test_config(tmp.path(), "nopsk");
        cfg.psk.clear();
        cfg.listen_addr = Some("127.0.0.1:0".into());
        let err = spawn_daemon(Arc::clone(&store), cfg.clone()).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        cfg.listen_addr = None;
        cfg.peers = vec!["ws://127.0.0.1:1/wire".into()];
        let err = spawn_daemon(Arc::clone(&store), cfg.clone()).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        // A purely local daemon has no peer to authenticate.
        cfg.peers.clear();
        let r = spawn_daemon(store, cfg);
        assert!(r.is_ok(), "{:?}", r.err());
    }

    #[test]
    fn startup_never_deletes_a_file_that_is_not_a_socket() {
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(RedbStore::open(&tmp.path().join("s.redb")).unwrap());
        let mut cfg = test_config(tmp.path(), "file");
        let precious = tmp.path().join("precious.txt");
        fs::write(&precious, "keep me").unwrap();
        cfg.socket_path = precious.clone();
        let err = spawn_daemon(store, cfg).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read_to_string(&precious).unwrap(), "keep me");
    }

    /// Flake cause (reproduced, see the audit report): another test thread forks a child
    /// (`Command::spawn`) while this test's listener exists. The child holds a copy of the
    /// listener fd until it execs, so after the listener is dropped the socket file still
    /// accepts connections for a short while, `spawn_daemon` correctly reports `AddrInUse`, and
    /// a one-shot assertion fails under load. A socket that only a leaked fd keeps alive becomes
    /// stale once the child execs, so the replacement is retried within a bound.
    #[test]
    fn a_second_daemon_on_a_live_socket_is_refused_and_a_stale_socket_is_replaced() {
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(RedbStore::open(&tmp.path().join("s.redb")).unwrap());
        let cfg = test_config(tmp.path(), "dup");
        let first = spawn_daemon(Arc::clone(&store), cfg.clone()).unwrap();
        let err = spawn_daemon(Arc::clone(&store), cfg.clone()).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
        drop(first);
        // A socket file left behind by a crashed daemon is stale and gets replaced.
        drop(UnixListener::bind(&cfg.socket_path).unwrap());
        assert!(cfg.socket_path.exists());
        let deadline = Instant::now() + Duration::from_secs(10);
        let replaced = loop {
            match spawn_daemon(Arc::clone(&store), cfg.clone()) {
                Err(e) if e.kind() == io::ErrorKind::AddrInUse && Instant::now() < deadline => {
                    std::thread::sleep(Duration::from_millis(20));
                }
                other => break other,
            }
        };
        assert!(replaced.is_ok(), "{:?}", replaced.err());
    }

    #[test]
    fn a_peer_with_the_wrong_psk_is_refused_and_receives_no_messages() {
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(RedbStore::open(&tmp.path().join("s.redb")).unwrap());
        store
            .send_wire(mail("test-recipient", "secret subject"))
            .unwrap();
        let mut cfg = test_config(tmp.path(), "guarded");
        cfg.listen_addr = Some("127.0.0.1:0".into());
        let daemon = spawn_daemon(store, cfg).unwrap();
        let url = format!("ws://{}/wire", daemon.listen_addr().unwrap());

        let mut intruder = WsStream::connect(&url, Duration::from_secs(2)).unwrap();
        let outcome = handshake_peer(&mut intruder, "evil", "evil-host", b"guess", 0, 0, 0);
        assert!(outcome.is_err());
        // Whatever the daemon sends after a failed handshake must not be a SyncBatch.
        intruder
            .set_read_timeout(Some(Duration::from_millis(500)))
            .unwrap();
        if let Ok(frame) = intruder.recv_json::<PeerFrame>() {
            assert!(!matches!(frame, PeerFrame::SyncBatch { .. }), "{frame:?}");
        }
    }

    #[test]
    fn inbound_peer_slots_are_capped_and_released() {
        let counter = AtomicUsize::new(0);
        let a = SlotGuard::try_claim(&counter, 2).unwrap();
        let b = SlotGuard::try_claim(&counter, 2).unwrap();
        assert!(SlotGuard::try_claim(&counter, 2).is_none());
        drop(a);
        let c = SlotGuard::try_claim(&counter, 2).unwrap();
        drop((b, c));
        assert_eq!(counter.load(Ordering::SeqCst), 0);
        assert!(SlotGuard::try_claim(&counter, 0).is_none());
    }

    #[test]
    fn inbound_peer_slots_never_exceed_the_limit_under_contention() {
        let counter = Arc::new(AtomicUsize::new(0));
        let peak = Arc::new(AtomicUsize::new(0));
        let handles: Vec<_> = (0..16)
            .map(|_| {
                let counter = Arc::clone(&counter);
                let peak = Arc::clone(&peak);
                std::thread::spawn(move || {
                    for _ in 0..200 {
                        if let Some(_slot) = SlotGuard::try_claim(&counter, 3) {
                            let now = counter.load(Ordering::SeqCst);
                            peak.fetch_max(now, Ordering::SeqCst);
                            std::thread::yield_now();
                        }
                    }
                })
            })
            .collect();
        for h in handles {
            h.join().unwrap();
        }
        assert!(peak.load(Ordering::SeqCst) <= 3);
        assert_eq!(counter.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_poisoned_daemon_lock_is_recovered_not_propagated() {
        let m = Arc::new(Mutex::new(5u32));
        let m2 = Arc::clone(&m);
        let _ = std::thread::spawn(move || {
            let _g = m2.lock().unwrap();
            panic!("poison it");
        })
        .join();
        assert!(m.is_poisoned());
        assert_eq!(*lock(&m), 5);
    }

    #[test]
    fn subscriber_filters_match_recipient_and_correlation_case_insensitively() {
        let tmp = TempDir::new().unwrap();
        let store = Arc::new(RedbStore::open(&tmp.path().join("s.redb")).unwrap());
        let cfg = test_config(tmp.path(), "sub");
        let sock = cfg.socket_path.clone();
        let _daemon = spawn_daemon(Arc::clone(&store), cfg).unwrap();

        let mut sub = LocalClient::connect(&sock, Duration::from_secs(2)).unwrap();
        sub.subscribe(Some("TEST-RECIPIENT".into()), None).unwrap();
        let mut other = LocalClient::connect(&sock, Duration::from_secs(2)).unwrap();
        other.subscribe(Some("someone-else".into()), None).unwrap();

        let mut sender = LocalClient::connect(&sock, Duration::from_secs(2)).unwrap();
        sender
            .request(&LocalRequest::Send {
                args: mail("test-recipient", "for test-recipient"),
            })
            .unwrap();
        let ev = sub.wait_for_event(Duration::from_secs(3)).unwrap();
        assert!(matches!(ev, Some(LocalEvent::Message { .. })), "{ev:?}");
        assert!(
            other
                .wait_for_event(Duration::from_millis(300))
                .unwrap()
                .is_none(),
            "a subscriber for another recipient saw the message"
        );
    }
}
