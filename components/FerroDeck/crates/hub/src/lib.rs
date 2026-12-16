//! `fl-hub`: FerroLoop Hub HTTP/1.1 & WebSocket daemon, two-tier authentication
//! (`HubAuthority::Owner` vs. `HubAuthority::Peer`), host session/worktree/architecture
//! discovery, static `FerroDeck` serving, and `/api/v1/*` REST API (spec §2–§4).

pub mod api;
mod artifacts;
pub mod auth;
pub mod cloud_adapters;
pub mod commands;
mod direct_quota;
pub mod discovery;
pub mod lifecycle;
pub mod nodes;
mod operators;
mod records;
pub mod runtime_matrix;
pub mod session_actions;
mod settings;
pub mod terminal;
mod vendors_api;
pub mod ws;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, TryLockError};
use std::time::{Duration, Instant};

use fl_core::pr_policy::{DEFAULT_OWNER_LOGIN, DEFAULT_REVIEWER_APP_LOGINS};
use fl_core::store::StoreError;
use fl_exec::stamp;
use fl_store::RedbStore;
use fl_wire::identity::{RouteTable, VendorRoute};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::broadcast;

pub use api::{
    HttpRequest, HttpResponse, drain_ready_session_queues, handle_http_request, parse_http_request,
    percent_decode,
};
pub use auth::{
    AuthManager, DEFAULT_PAIRING_TTL_SECS, DEFAULT_SESSION_TTL_SECS, HubAuthority, PairingInfo,
    SESSION_COOKIE_NAME, constant_time_eq, extract_bearer_token, extract_session_cookie,
    format_logout_set_cookie, format_session_set_cookie, generate_hex_token,
    mint_pairing_code_in_store, pairing_state_slug, resolve_owner_token, resolve_peer_token,
    session_state_slug, sha256_hex, try_generate_hex_token,
};
pub use discovery::{
    DiscoveredSessionSummary, QuotaWindowUsage, SessionContextUsage, SessionQuotaUsage,
    TranscriptToolCall, TranscriptTurn, WorkspaceArchScan, WorktreeDiff, WorktreeFileStatus,
    WorktreeSummary, discover_sessions, discover_sessions_with_home, is_transcript_busy,
    list_git_worktrees, parse_jsonl_transcript, read_session_context_usage_with_home,
    read_session_quota_usage_with_home, read_session_transcript, read_session_transcript_with_home,
    read_worktree_diff, scan_cargo_architecture_conformance, scan_workspace_for_arch,
};
pub use nodes::{
    DispatchTask, FederatedTask, TaskFail, TaskResult, dispatch_task, list_node_tasks,
    record_task_result,
};
pub use nodes::{
    EnrollFail, EnrollTokenInfo, EnrollWorker, EnrolledWorker, EnsureHubArgs, HeartbeatFail,
    HeartbeatUpdate, NodeRecord, NodeView, RevokeFail, canonical_node_id, detect_capabilities,
    enroll_worker, ensure_hub_node, find_hub_node, list_visible_nodes, local_hostname,
    mint_enroll_token, node_id_from_hostname, node_status, node_token_matches, revoke_node,
    touch_node,
};
pub use terminal::{TerminalManager, TerminalSession};
pub use ws::{HubServer, HubWsClient, compute_accept_key, try_parse_ws_frame};

/// Default listen address for `fl hub serve` (`127.0.0.1:8420`, spec §2.1).
pub const DEFAULT_HUB_LISTEN: &str = "127.0.0.1:8420";

/// Saved file/image attachment metadata associated with an operator prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedPromptAttachment {
    pub name: String,
    pub media_type: String,
    pub path: String,
    pub url: String,
}

/// The peer token authenticates a tier only. Neither `by` nor the peer's chosen
/// agent name is a principal. Keep this evidence process-local, including on reload.
#[derive(Clone, Copy)]
struct QueueActor<'a> {
    owner: bool,
    verified_id: Option<&'a str>,
}

impl<'a> From<&'a HubAuthority> for QueueActor<'a> {
    fn from(authority: &'a HubAuthority) -> Self {
        Self {
            owner: authority.is_owner(),
            verified_id: match authority {
                HubAuthority::Owner { login } => Some(login.as_str()),
                HubAuthority::Peer { .. } => None,
            },
        }
    }
}

impl QueueActor<'_> {
    fn can_manage(self, item: &QueuedOperatorPrompt) -> bool {
        self.owner
            || self
                .verified_id
                .is_some_and(|id| item.verified_submitter.as_deref() == Some(id))
    }
}

#[derive(Clone)]
struct PromptSender {
    label: String,
    verified_submitter: Option<String>,
}

impl PromptSender {
    fn authenticated(label: String, authority: &HubAuthority) -> Self {
        Self {
            label,
            verified_submitter: QueueActor::from(authority).verified_id.map(str::to_owned),
        }
    }
}

/// The effective route can contain endpoint credentials. Keep it out of Debug and JSON.
#[derive(Clone, PartialEq, Eq)]
struct PromptRoute {
    route: Arc<VendorRoute>,
    // Claude stores this part of the registration outside the route table.
    pane: Option<String>,
}

impl PromptRoute {
    fn capture(route: &VendorRoute) -> Self {
        Self {
            route: Arc::new(route.clone()),
            pane: fl_wire::dispatcher::claude_route_live_pane(route),
        }
    }

    fn pane_unchanged(&self) -> bool {
        self.pane == fl_wire::dispatcher::claude_route_live_pane(self)
    }
}

impl Deref for PromptRoute {
    type Target = VendorRoute;
    fn deref(&self) -> &VendorRoute {
        &self.route
    }
}

impl std::fmt::Debug for PromptRoute {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PromptRoute(..)")
    }
}

struct PromptTarget {
    canonical: String,
    persona: Option<String>,
    route: Option<PromptRoute>,
    requested: String,
    discovery: Option<Arc<api::PromptDiscovery>>,
}

impl PromptTarget {
    fn unresolved(key: &str) -> Self {
        Self {
            canonical: key.into(),
            persona: Some(key.to_ascii_lowercase()),
            route: None,
            requested: key.into(),
            discovery: None,
        }
    }

    fn includes(&self, row: &QueuedOperatorPrompt) -> bool {
        // Only unresolved/legacy rows can acquire a target through rediscovery.
        row.session_id == self.canonical
            || (row.admitted_as.is_none() && self.matches_key(&row.session_id))
    }
}

fn recovery_id() -> String {
    uuid::Uuid::now_v7().simple().to_string()
}

/// A queued operator chat prompt waiting for a busy session to become idle (or for "Send Now").
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QueuedOperatorPrompt {
    pub id: String,
    // A review covers one version. Keep the existing public prompt ID stable.
    #[serde(skip, default = "recovery_id")]
    recovery_id: String,
    #[serde(skip)]
    admission_seq: u64,
    #[serde(skip)]
    route: Option<PromptRoute>,
    #[serde(skip)]
    decommission: Option<lifecycle::DecommissionPin>,
    // A resolved row belongs to session_id. Keep its original spelling only
    // to fence concurrent sends, never to reassign it after a registration.
    #[serde(skip)]
    admitted_as: Option<String>,
    pub session_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub persona: Option<String>,
    pub prompt: String,
    pub effective_body: String,
    pub by: String,
    #[serde(skip)]
    verified_submitter: Option<String>,
    #[serde(default)]
    pub attachments: Vec<SavedPromptAttachment>,
    pub created_at: String,
    #[serde(default)]
    pub delivery_state: QueuedDeliveryState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failure_stage: Option<QueuedPromptFailureStage>,
    #[serde(default)]
    pub(crate) claude_terminal: bool,
    #[serde(default)]
    pub retries_exhausted: bool,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub retained_as_draft: bool,
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QueuedDeliveryState {
    #[default]
    Pending,
    Sending,
    Unconfirmed,
    Refused,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum QueuedPromptFailureStage {
    QueueSpawn,
}

type PromptDelivery = Result<PromptAcceptance, PromptDeliveryError>;

#[derive(Debug, Serialize)]
#[serde(rename_all = "snake_case")]
enum PromptAcceptance {
    TransportAccepted,
    VendorQueued,
}

#[derive(Debug, thiserror::Error)]
enum PromptDeliveryError {
    #[error("{0}")]
    Refused(String),
    #[error("failed to spawn codex queue: {0}")]
    QueueSpawn(std::io::Error),
    #[error("{0}")]
    Unconfirmed(String),
}

#[derive(Debug)]
enum QueueMutationError {
    Missing,
    Forbidden,
    Conflict,
}

enum RecoveryError {
    Missing,
    Claimed,
}

enum QueueChange {
    Edit(String),
    Remove,
}

struct QueueSnapshot {
    queue: Vec<QueuedOperatorPrompt>,
    unconfirmed: bool,
}

impl PromptQueueState {
    fn rows<'a>(
        &'a self,
        target: &'a PromptTarget,
    ) -> impl Iterator<Item = &'a QueuedOperatorPrompt> {
        self.queues
            .values()
            .flatten()
            .filter(|row| target.includes(row))
    }

    fn snapshot(&self, target: &PromptTarget) -> QueueSnapshot {
        let mut rows: Vec<_> = self.rows(target).cloned().collect();
        rows.sort_by_key(|row| row.admission_seq);
        QueueSnapshot {
            queue: rows,
            unconfirmed: self.unconfirmed(target),
        }
    }

    fn unconfirmed(&self, target: &PromptTarget) -> bool {
        self.in_flight
            .iter()
            .any(|(key, flight)| !flight.unconfirmed.is_empty() && key.matches(target))
            || self
                .rows(target)
                .any(|row| row.delivery_state == QueuedDeliveryState::Unconfirmed)
    }

    fn dispatching(&self, target: &PromptTarget) -> bool {
        self.active_sends.iter().any(|key| target.matches_key(key))
    }

    fn in_flight(&self, target: &PromptTarget) -> bool {
        self.in_flight.keys().any(|key| key.matches(target))
    }

    // Match the reviewed version under the same lock that protects claims.
    // Never resolve a physical queue or marker key against today's routes.
    fn dismiss_recovery(&mut self, id: &str) -> Result<(), RecoveryError> {
        for (key, queue) in &mut self.queues {
            if let Some(pos) = queue.iter().position(|row| row.recovery_id == id) {
                if self.active_sends.contains(key)
                    || queue[pos].delivery_state == QueuedDeliveryState::Sending
                {
                    return Err(RecoveryError::Claimed);
                }
                queue.remove(pos);
                return Ok(());
            }
        }
        if let Some((key, marker)) = self
            .in_flight
            .iter_mut()
            .find(|(_, marker)| marker.unconfirmed.iter().any(|review| review == id))
        {
            if self.active_sends.contains(&key.session_id) {
                return Err(RecoveryError::Claimed);
            }
            marker.unconfirmed.retain(|review| review != id);
            if marker.is_empty() {
                let key = key.clone();
                self.in_flight.remove(&key);
            }
            return Ok(());
        }
        Err(RecoveryError::Missing)
    }

    fn reservation_keys(&self, target: &PromptTarget) -> BTreeSet<String> {
        let mut keys = BTreeSet::from([target.canonical.clone(), target.requested.clone()]);
        let spellings = self
            .rows(target)
            .map(|row| row.admitted_as.as_ref().unwrap_or(&row.session_id));
        for key in spellings.chain(&target.persona).chain(
            self.in_flight
                .keys()
                .filter(|key| key.matches(target))
                .map(|key| &key.session_id),
        ) {
            if target.matches_key(key) {
                keys.insert(key.clone());
            }
        }
        keys
    }

    fn entry_mut(
        &mut self,
        target: &PromptTarget,
        id: &str,
        actor: QueueActor<'_>,
    ) -> Result<(&mut Vec<QueuedOperatorPrompt>, usize), QueueMutationError> {
        let (queue, pos) = self
            .queues
            .values_mut()
            .find_map(|queue| {
                let pos = queue
                    .iter()
                    .position(|row| row.id == id && target.includes(row))?;
                Some((queue, pos))
            })
            .ok_or(QueueMutationError::Missing)?;
        if !actor.can_manage(&queue[pos]) {
            return Err(QueueMutationError::Forbidden);
        }
        Ok((queue, pos))
    }
}

/// Reserve every spelling without holding the queue mutex over route discovery or I/O.
struct PromptClaim<'a> {
    state: &'a HubState,
    target: &'a PromptTarget,
    reserved: BTreeSet<String>,
    item: Option<QueuedOperatorPrompt>,
    direct_started: bool,
}

impl<'a> PromptClaim<'a> {
    fn reserve(
        state: &'a HubState,
        queues: &mut PromptQueueState,
        target: &'a PromptTarget,
        item: Option<QueuedOperatorPrompt>,
    ) -> Self {
        let reserved = queues.reservation_keys(target);
        queues.active_sends.extend(reserved.iter().cloned());
        Self {
            state,
            target,
            reserved,
            item,
            direct_started: false,
        }
    }

    fn finish_queued(&mut self, result: &PromptDelivery) -> QueueSnapshot {
        let mut queues = self
            .state
            .prompt_queues
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let item = self.item.take().expect("queued dispatch");
        let queue = queues
            .queues
            .get_mut(&item.session_id)
            .expect("claimed queue");
        let pos = queue
            .iter()
            .position(|row| row.id == item.id)
            .expect("claimed row");
        match result {
            Ok(_) => {
                queue.remove(pos);
            }
            Err(error) => {
                let row = &mut queue[pos];
                row.recovery_id = recovery_id();
                row.delivery_error = Some(error.to_string());
                match error {
                    PromptDeliveryError::Refused(_) => {
                        row.delivery_state = QueuedDeliveryState::Refused;
                        row.refusal_reason = Some("target_unverified".into());
                        row.retained_as_draft = true;
                    }
                    PromptDeliveryError::QueueSpawn(_) => {
                        row.delivery_state = QueuedDeliveryState::Refused;
                        row.failure_stage = Some(QueuedPromptFailureStage::QueueSpawn);
                        row.retained_as_draft = true;
                    }
                    PromptDeliveryError::Unconfirmed(_) => {
                        row.delivery_state = QueuedDeliveryState::Unconfirmed;
                    }
                }
            }
        }
        queues.snapshot(self.target)
    }

    fn dispatch_direct(
        &mut self,
        turns: &[TranscriptTurn],
        send: impl FnOnce() -> PromptDelivery,
    ) -> PromptDelivery {
        self.direct_started = true;
        let result = send();
        let unconfirmed = matches!(result, Err(PromptDeliveryError::Unconfirmed(_)));
        if result.is_ok() || unconfirmed {
            self.state
                .record_prompt_dispatch(self.target, turns, unconfirmed);
        }
        self.direct_started = false;
        result
    }
}

impl Drop for PromptClaim<'_> {
    fn drop(&mut self) {
        // A panic after the transport was entered cannot prove zero submission.
        if self.direct_started {
            self.state.record_prompt_dispatch(self.target, &[], true);
        } else if self.item.is_some() {
            self.finish_queued(&Err(PromptDeliveryError::Unconfirmed(
                "Dispatch interrupted. Check the session before resubmitting.".into(),
            )));
        }
        let mut queues = self
            .state
            .prompt_queues
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        for key in &self.reserved {
            queues.active_sends.remove(key);
        }
    }
}

// Like queued rows, a marker admitted on a native ID cannot follow a new
// persona of that name. Only legacy, unresolved keys can acquire aliases.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
struct InFlightKey {
    session_id: String,
    resolved: bool,
}

impl InFlightKey {
    fn matches(&self, target: &PromptTarget) -> bool {
        self.session_id == target.canonical
            || (!self.resolved && target.matches_key(&self.session_id))
    }
}

// Each direct Send Now can have its own lost receipt. Dismissing one
// must preserve both the others and any accepted turn still in progress.
#[derive(Debug, Default)]
struct InFlightPrompt {
    unconfirmed: Vec<String>,
    // Keep only the newest baseline per registration, including the live
    // Claude pane. A replacement may reuse the native ID and key path.
    accepted: Vec<AcceptedPrompt>,
}

impl InFlightPrompt {
    fn is_empty(&self) -> bool {
        self.unconfirmed.is_empty() && self.accepted.is_empty()
    }
}

#[derive(Debug)]
struct AcceptedPrompt {
    registration: Option<(String, PromptRoute)>,
    baseline_turn_count: usize,
    baseline_busy: bool,
    dispatched_at_ms: i64,
}

impl AcceptedPrompt {
    fn expired(&self, now_ms: i64) -> bool {
        now_ms.saturating_sub(self.dispatched_at_ms) > 300_000
    }

    fn same_route(&self, target: &PromptTarget) -> bool {
        self.registration.as_ref().is_some_and(|(persona, route)| {
            target.persona.as_ref() == Some(persona) && target.route.as_deref() == Some(route)
        })
    }

    fn matches_registration(&self, key: &InFlightKey, target: &PromptTarget, unique: bool) -> bool {
        if self.registration.is_none() {
            return !key.resolved && unique && key.session_id == target.canonical;
        }
        key.matches(target)
            && self.registration.as_ref().is_some_and(|(persona, route)| {
                target.persona.as_ref() == Some(persona) && target.route.as_ref() == Some(route)
            })
    }
}

#[derive(Debug, Default)]
struct PromptQueueState {
    active_sends: BTreeSet<String>,
    queues: BTreeMap<String, Vec<QueuedOperatorPrompt>>,
    in_flight: BTreeMap<InFlightKey, InFlightPrompt>,
    next_seq: u64,
}

/// Multiplexed WebSocket frame envelope on `/ws/v1` and `/api/v1/stream` (spec §4.1).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HubWsFrame {
    pub channel: String,
    pub event: String,
    #[serde(default)]
    pub data: Value,
}

/// Configuration for [`HubState`] and the `fl hub serve` daemon (spec §2.1).
#[derive(Debug, Clone)]
pub struct HubServerConfig {
    pub listen: String,
    pub store_path: PathBuf,
    pub repo_root: PathBuf,
    pub ui_dir: Option<PathBuf>,
    pub owner_login: String,
    /// GitHub logins whose reviews may carry an agent marker when `POST /api/v1/prs/:n/merge`
    /// checks the approvals it is sent (`[github] reviewer_logins`; the Reviewer App's login by
    /// default).
    pub reviewer_logins: Vec<String>,
    pub owner_token: Option<String>,
    pub peer_token: Option<String>,
    pub trust_tailscale_headers: bool,
    pub enable_terminal: bool,
    pub session_ttl_secs: u64,
    /// Private standalone home. Concurrent route writers must lock
    /// routes.json.deck-lock across load and save. Use None for shared Wire.
    pub home_override: Option<PathBuf>,
}

/// [`DEFAULT_REVIEWER_APP_LOGINS`] as owned strings, for [`HubServerConfig::reviewer_logins`].
pub fn default_reviewer_logins() -> Vec<String> {
    DEFAULT_REVIEWER_APP_LOGINS
        .iter()
        .map(|l| (*l).to_string())
        .collect()
}

impl Default for HubServerConfig {
    fn default() -> Self {
        Self {
            listen: DEFAULT_HUB_LISTEN.to_string(),
            store_path: PathBuf::from(".fl/store.redb"),
            repo_root: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            ui_dir: None,
            owner_login: DEFAULT_OWNER_LOGIN.to_string(),
            reviewer_logins: default_reviewer_logins(),
            owner_token: None,
            peer_token: None,
            trust_tailscale_headers: false,
            enable_terminal: true,
            session_ttl_secs: DEFAULT_SESSION_TTL_SECS,
            home_override: None,
        }
    }
}

/// Shared Hub server state holding configuration, [`AuthManager`], on-demand `RedbStore`
/// access (so CLI commands like `fl hub pair` can concurrently access the `.redb` file),
/// and the live [`HubWsFrame`] broadcast channel.
#[derive(Debug, Clone)]
pub struct HubState {
    pub config: HubServerConfig,
    pub auth: AuthManager,
    pub ws_tx: broadcast::Sender<HubWsFrame>,
    store_lock: Arc<Mutex<()>>,
    /// One lock per per-project store file (see [`HubState::open_project_store_at`]).
    path_locks: Arc<Mutex<HashMap<PathBuf, Arc<PathLock>>>>,
    prompt_queues: Arc<Mutex<PromptQueueState>>,
    model_overrides: Arc<Mutex<session_actions::ModelOverrides>>,
    /// Login throttling and passkey challenges, in memory only.
    login_guard: Arc<operators::LoginGuard>,
    /// One runtime probe at a time, and the last result (see [`runtime_matrix::ProbeGate`]).
    probe_gate: Arc<runtime_matrix::ProbeGate>,
}

/// How long a per-project open may take in all: the wait for the file's in-process lock plus
/// the wait for another process (the CLI) that holds the `.redb` file.
const PROJECT_OPEN_BUDGET: Duration = Duration::from_secs(2);
/// Pause between tries on a file another process holds; the same as [`RedbStore::open`]'s.
const PROJECT_OPEN_RETRY: Duration = Duration::from_millis(15);

/// An in-process lock for one store file that a waiter can give up on: redb opens a file
/// exclusively within a process, so two requests for one project must take turns, and a request
/// must not wait forever behind a long one.
#[derive(Debug, Default)]
struct PathLock {
    held: Mutex<bool>,
    freed: Condvar,
}

/// Why a per-project store could not be opened in time.
#[derive(Debug)]
pub enum ProjectOpenError {
    /// Another request on this project, or another process, held the file for the whole wait.
    Busy,
    /// The open failed for another reason.
    Store(StoreError),
}

/// A per-project [`RedbStore`] together with that file's [`PathLock`]. Holding it blocks other
/// requests for the same file and nothing else.
pub struct ProjectStoreGuard {
    store: Option<RedbStore>,
    lock: Arc<PathLock>,
}

impl Deref for ProjectStoreGuard {
    type Target = RedbStore;

    fn deref(&self) -> &RedbStore {
        self.store
            .as_ref()
            .expect("store present while guard is alive")
    }
}

impl Drop for ProjectStoreGuard {
    fn drop(&mut self) {
        // Release the redb file lock before the path lock lets the next request in.
        self.store.take();
        *self.lock.held.lock().unwrap_or_else(|e| e.into_inner()) = false;
        self.lock.freed.notify_one();
    }
}

/// Whether `err` is redb saying another holder has the file, the case [`RedbStore::open`]
/// retries.
fn is_file_busy(err: &StoreError) -> bool {
    let StoreError::Unreachable { cause, .. } = err else {
        return false;
    };
    cause.contains("Database already open") || cause.contains("Cannot acquire lock")
}

/// RAII guard holding a [`RedbStore`] together with the `store_lock` mutex for
/// the store's whole lifetime, so concurrent in-process opens are serialized.
pub struct HubStoreGuard<'a> {
    store: Option<RedbStore>,
    _guard: Option<std::sync::MutexGuard<'a, ()>>,
}

impl Deref for HubStoreGuard<'_> {
    type Target = RedbStore;

    fn deref(&self) -> &RedbStore {
        self.store
            .as_ref()
            .expect("store present while guard is alive")
    }
}

impl Drop for HubStoreGuard<'_> {
    fn drop(&mut self) {
        // Release the redb file lock before the mutex guard unlocks.
        self.store.take();
    }
}

impl HubState {
    pub fn new(config: HubServerConfig) -> Self {
        let auth = AuthManager::new(
            config.owner_login.clone(),
            config.owner_token.clone(),
            config.peer_token.clone(),
            config.trust_tailscale_headers,
            config.session_ttl_secs,
        );
        let (ws_tx, _rx) = broadcast::channel(256);
        Self {
            config,
            auth,
            ws_tx,
            store_lock: Arc::new(Mutex::new(())),
            path_locks: Arc::new(Mutex::new(HashMap::new())),
            prompt_queues: Arc::new(Mutex::new(PromptQueueState::default())),
            model_overrides: Arc::new(Mutex::new(session_actions::ModelOverrides::default())),
            login_guard: Arc::new(operators::LoginGuard::default()),
            probe_gate: Arc::new(runtime_matrix::ProbeGate::default()),
        }
    }

    /// Remember a choice for an exact session ID until reset or Hub restart.
    pub fn set_session_model_override(
        &self,
        session_id: &str,
        model_override: session_actions::ModelOverride,
    ) {
        let mut guard = self
            .model_overrides
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.set_native(session_id, session_id, None, None, model_override);
    }

    /// Drop the override recorded under an exact ID or persona key.
    /// A session that is cleared, reforged, spun up or torn down no longer runs the model the
    /// operator chose for its previous run, so the override must not mask what it reports now.
    pub fn clear_session_model_override(&self, key: &str) {
        let mut guard = self
            .model_overrides
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.clear(key);
    }

    pub fn session_model_override(
        &self,
        session_id: &str,
    ) -> Option<session_actions::ModelOverride> {
        let guard = self
            .model_overrides
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.get(session_id).cloned()
    }

    fn saved_model_routes(&self) -> RouteTable {
        let path = self
            .config
            .home_override
            .as_ref()
            .map(|home| home.join(".cache/agent-bus/routes.json"));
        RouteTable::load(path.as_deref())
    }

    /// Apply overrides to caller-provided summaries using current registration evidence.
    pub fn with_model_overrides(
        &self,
        sessions: Vec<DiscoveredSessionSummary>,
    ) -> Vec<DiscoveredSessionSummary> {
        let mut routes = self.saved_model_routes();
        routes.discover_routes(self.config.home_override.as_deref(), stamp::now());
        self.with_route_model_overrides(sessions, &routes)
    }

    fn with_route_model_overrides(
        &self,
        mut sessions: Vec<DiscoveredSessionSummary>,
        routes: &RouteTable,
    ) -> Vec<DiscoveredSessionSummary> {
        let needs_owners = sessions.iter().any(|s| s.adapter == "webhook")
            && self
                .model_overrides
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .has_pending();
        // When a webhook needs ownership evidence, keep the Store snapshot
        // current through application, in the same lock order as publication.
        let store = needs_owners.then(|| self.open_store().ok()).flatten();
        let hosted = store
            .as_deref()
            .and_then(|store| lifecycle::list_hosted_sessions(store).ok())
            .unwrap_or_default();
        let guard = self
            .model_overrides
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        guard.apply(&mut sessions, routes, &hosted);
        sessions
    }

    /// Explicitly forget all in-flight evidence under this exact key.
    pub fn clear_session_in_flight(&self, session_key: &str) {
        let mut guard = self.prompt_queues.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .in_flight
            .retain(|key, _| key.session_id != session_key);
    }

    // A key file can be rewritten without changing any field in the route.
    // Do not send Escape to a different pane for a previously accepted turn.
    fn interrupt_pane_matches(&self, target: &PromptTarget) -> bool {
        let now = stamp::now().unix_millis() as i64;
        let guard = self.prompt_queues.lock().unwrap_or_else(|e| e.into_inner());
        let mut found = false;
        for (key, marker) in &guard.in_flight {
            if !key.matches(target) {
                continue;
            }
            for accepted in &marker.accepted {
                if accepted.expired(now) || !accepted.same_route(target) {
                    continue;
                }
                if accepted.matches_registration(key, target, false) {
                    return true;
                }
                found = true;
            }
        }
        !found
    }

    fn clear_interrupted(&self, target: &PromptTarget, unique: bool) {
        let mut guard = self.prompt_queues.lock().unwrap_or_else(|e| e.into_inner());
        guard.in_flight.retain(|key, marker| {
            marker
                .accepted
                .retain(|accepted| !accepted.matches_registration(key, target, unique));
            // A successful Stop gives no receipt for an uncertain submission.
            !marker.is_empty()
        });
    }

    pub fn session_queue(&self, session_key: &str) -> Vec<QueuedOperatorPrompt> {
        let guard = self.prompt_queues.lock().unwrap_or_else(|e| e.into_inner());
        guard.queues.get(session_key).cloned().unwrap_or_default()
    }

    fn queue_snapshot(&self, target: &PromptTarget) -> QueueSnapshot {
        let guard = self.prompt_queues.lock().unwrap_or_else(|e| e.into_inner());
        guard.snapshot(target)
    }

    /// Account quota for `session_id`, including the 60-second direct vendor probe cache.
    pub fn session_quota_usage(&self, session_id: &str) -> Option<SessionQuotaUsage> {
        discovery::read_session_quota_usage_with_home(
            session_id,
            self.config.home_override.as_deref(),
        )
    }

    pub fn queued_session_keys(&self) -> Vec<String> {
        let guard = self.prompt_queues.lock().unwrap_or_else(|e| e.into_inner());
        guard
            .queues
            .iter()
            // A dormant draft or an uncertain send needs an explicit action,
            // not a periodic store open and transcript scan.
            .filter(|(_, queue)| Self::next_drain_index(queue).is_some())
            .map(|(key, _)| key.clone())
            .collect()
    }

    pub fn enqueue_session_prompt(
        &self,
        session_key: &str,
        persona: Option<String>,
        prompt: String,
        effective_body: String,
        by: String,
        attachments: Vec<SavedPromptAttachment>,
    ) -> (QueuedOperatorPrompt, Vec<QueuedOperatorPrompt>) {
        // This entry point can run with the store already held. Resolve only
        // the live registration without opening the store again.
        let mut target = api::resolve_prompt_target(
            self,
            &discovery::DiscoveryStoreSnapshot::default(),
            session_key,
        );
        if persona.is_some() && persona != target.persona {
            target.route = None;
        }
        target.persona = persona.or(target.persona);
        let (item, snapshot) = self.enqueue_prompt(
            &target,
            prompt,
            effective_body,
            PromptSender {
                label: by,
                verified_submitter: None,
            },
            attachments,
            None,
        );
        (item, snapshot.queue)
    }

    fn enqueue_prompt(
        &self,
        target: &PromptTarget,
        prompt: String,
        effective_body: String,
        sender: PromptSender,
        attachments: Vec<SavedPromptAttachment>,
        decommission: Option<lifecycle::DecommissionPin>,
    ) -> (QueuedOperatorPrompt, QueueSnapshot) {
        let now = stamp::now();
        let now_ms = now.unix_millis();
        let mut guard = self.prompt_queues.lock().unwrap_or_else(|e| e.into_inner());
        guard.next_seq += 1;
        let seq = guard.next_seq;
        let item = QueuedOperatorPrompt {
            id: format!("qp-{now_ms}-{seq}"),
            recovery_id: recovery_id(),
            admission_seq: seq,
            route: target.route.clone(),
            decommission,
            admitted_as: target.discovery.as_ref().map(|_| target.requested.clone()),
            session_id: target.canonical.clone(),
            persona: target.persona.clone(),
            prompt,
            effective_body,
            by: sender.label,
            verified_submitter: sender.verified_submitter,
            attachments,
            created_at: now.to_string(),
            delivery_state: QueuedDeliveryState::Pending,
            delivery_error: None,
            refusal_reason: None,
            failure_stage: None,
            claude_terminal: false,
            retries_exhausted: false,
            retained_as_draft: false,
        };
        let queue = guard.queues.entry(item.session_id.clone()).or_default();
        queue.push(item.clone());
        let snapshot = guard.snapshot(target);
        (item, snapshot)
    }

    fn claim_direct_prompt<'a>(
        &'a self,
        target: &'a PromptTarget,
        send_now: bool,
    ) -> Result<Option<PromptClaim<'a>>, QueueMutationError> {
        let mut guard = self.prompt_queues.lock().unwrap_or_else(|e| e.into_inner());
        let active = guard.dispatching(target);
        if !send_now
            && (active
                || guard.in_flight(target)
                || guard.rows(target).any(|row| !row.retained_as_draft))
        {
            return Ok(None);
        }
        if active {
            return Err(QueueMutationError::Conflict);
        }
        Ok(Some(PromptClaim::reserve(self, &mut guard, target, None)))
    }

    fn next_drain_index(queue: &[QueuedOperatorPrompt]) -> Option<usize> {
        if queue
            .iter()
            .any(|item| item.delivery_state == QueuedDeliveryState::Unconfirmed)
        {
            return None;
        }
        queue
            .iter()
            .position(|item| !item.retained_as_draft)
            .filter(|&index| queue[index].delivery_state == QueuedDeliveryState::Pending)
    }

    fn claim_queued_prompt<'a>(
        &'a self,
        target: &'a PromptTarget,
        manual: Option<(&HubAuthority, &str)>,
    ) -> Result<PromptClaim<'a>, QueueMutationError> {
        let mut guard = self.prompt_queues.lock().unwrap_or_else(|e| e.into_inner());
        let active = guard.dispatching(target);
        let row = if let Some((authority, id)) = manual {
            let (queue, pos) = guard.entry_mut(target, id, authority.into())?;
            &mut queue[pos]
        } else {
            // Recheck idle under the claim lock in case another send finished
            // between the transcript observation and this admission.
            if guard.in_flight(target) || guard.unconfirmed(target) {
                return Err(QueueMutationError::Conflict);
            }
            guard
                .queues
                .values_mut()
                .flatten()
                .filter(|row| !row.retained_as_draft && target.includes(row))
                .min_by_key(|row| row.admission_seq)
                .ok_or(QueueMutationError::Conflict)?
        };
        if active || row.delivery_state != QueuedDeliveryState::Pending || row.retained_as_draft {
            return Err(QueueMutationError::Conflict);
        }
        row.delivery_state = QueuedDeliveryState::Sending;
        let item = row.clone();
        Ok(PromptClaim::reserve(self, &mut guard, target, Some(item)))
    }

    /// A context reset discards pending work. Preserve dispatch evidence and
    /// recoverable drafts until the owner explicitly dismisses them.
    pub fn clear_session_prompt_queue(&self, session_key: &str) {
        let target = api::resolve_prompt_target(self, &Default::default(), session_key);
        self.clear_prompt_queue(&target);
    }

    fn clear_prompt_queue(&self, target: &PromptTarget) {
        self.clear_pending_prompts(|row| target.includes(row), |key, _| key.matches(target));
    }

    // A replacement can reuse a native ID, including on a different pane.
    // Only unresolved rows may use aliases without registration evidence.
    fn clear_teardown_prompt_queue(&self, target: &PromptTarget, unique: bool) {
        self.clear_pending_prompts(
            |row| {
                row.session_id == target.canonical
                    && ((row.admitted_as.is_none() && unique)
                        || (row.persona == target.persona && row.route == target.route))
            },
            |key, accepted| accepted.matches_registration(key, target, unique),
        );
    }

    fn clear_unregistered_prompts(&self, target: &lifecycle::SessionTarget) {
        let Some((native, prepared)) = target.prepared_registration() else {
            return;
        };
        let matches = |route: &PromptRoute| prepared.matches(route).unwrap_or(false);
        self.clear_pending_prompts(
            |row| {
                row.session_id == native
                    && row.persona.as_ref() == Some(&target.persona)
                    && row.route.as_ref().is_some_and(matches)
            },
            |key, accepted| {
                key.session_id == native
                    && accepted
                        .registration
                        .as_ref()
                        .is_some_and(|(name, route)| name == &target.persona && matches(route))
            },
        );
    }

    // A bare persona without a route cannot own a previously resolved native
    // session, even when both spellings share a physical queue.
    fn clear_legacy_prompt_queue(&self, persona: &str) {
        self.clear_pending_prompts(
            |row| row.admitted_as.is_none() && row.session_id == persona,
            |key, accepted| {
                !key.resolved && accepted.registration.is_none() && key.session_id == persona
            },
        );
    }

    fn clear_pending_prompts(
        &self,
        includes: impl Fn(&QueuedOperatorPrompt) -> bool,
        matches: impl Fn(&InFlightKey, &AcceptedPrompt) -> bool,
    ) {
        let mut guard = self.prompt_queues.lock().unwrap_or_else(|e| e.into_inner());
        for queue in guard.queues.values_mut() {
            queue
                .retain(|row| row.delivery_state != QueuedDeliveryState::Pending || !includes(row));
        }
        guard.in_flight.retain(|key, marker| {
            marker.accepted.retain(|accepted| !matches(key, accepted));
            !marker.is_empty()
        });
    }

    fn change_queued_prompt(
        &self,
        authority: &HubAuthority,
        target: &PromptTarget,
        prompt_id: &str,
        change: QueueChange,
    ) -> Result<(QueuedOperatorPrompt, QueueSnapshot), QueueMutationError> {
        let mut guard = self.prompt_queues.lock().unwrap_or_else(|e| e.into_inner());
        let active = guard.dispatching(target);
        let (queue, pos) = guard.entry_mut(target, prompt_id, authority.into())?;
        let item = &mut queue[pos];
        if active || item.delivery_state == QueuedDeliveryState::Sending {
            return Err(QueueMutationError::Conflict);
        }
        let changed = match change {
            QueueChange::Remove => queue.remove(pos),
            QueueChange::Edit(prompt) => {
                if item.delivery_state != QueuedDeliveryState::Pending || item.retained_as_draft {
                    return Err(QueueMutationError::Conflict);
                }
                item.effective_body = prompt.clone();
                for saved in &item.attachments {
                    item.effective_body.push_str(&format!(
                        "\n\n[Attached file: {} ({})]",
                        saved.path, saved.url
                    ));
                }
                item.prompt = prompt;
                item.recovery_id = recovery_id();
                item.clone()
            }
        };
        Ok((changed, guard.snapshot(target)))
    }

    pub fn is_session_busy(&self, store: &RedbStore, session_id: &str) -> bool {
        let turns = read_session_transcript_with_home(
            session_id,
            store,
            self.config.home_override.as_deref(),
        );
        self.is_session_busy_from_turns(session_id, &turns)
    }

    /// Busy check from turns already read. Does not open the store or the transcript file.
    pub fn is_session_busy_from_turns(&self, session_id: &str, turns: &[TranscriptTurn]) -> bool {
        self.busy_from_turns(|key| key.session_id == session_id, None, turns)
    }

    fn prompt_busy(&self, target: &PromptTarget, turns: &[TranscriptTurn]) -> bool {
        self.busy_from_turns(|key| key.matches(target), Some(target), turns)
    }

    fn busy_from_turns(
        &self,
        matches: impl Fn(&InFlightKey) -> bool,
        target: Option<&PromptTarget>,
        turns: &[TranscriptTurn],
    ) -> bool {
        let transcript_busy = is_transcript_busy(turns);
        let unique = target.is_none_or(PromptTarget::unique_registration);
        // The Claude key may have changed during the transcript read. Probe
        // the live pane before taking the queue lock.
        let can_complete = !turns.is_empty()
            && !transcript_busy
            && unique
            && target
                .and_then(|t| t.route.as_ref())
                .is_none_or(PromptRoute::pane_unchanged);
        let now_ms = stamp::now().unix_millis() as i64;
        let mut guard = self.prompt_queues.lock().unwrap_or_else(|e| e.into_inner());
        let mut busy = transcript_busy;
        // Visit every marker even when another spelling already proves the session busy.
        guard.in_flight.retain(|key, marker| {
            if !matches(key) {
                return true;
            }
            // Pinned transports cannot correlate a later idle turn with an
            // interrupted send. Only explicit recovery can resolve that marker.
            let single_legacy = !key.resolved && marker.accepted.len() == 1;
            marker.accepted.retain(|accepted| {
                // An ID-only observation cannot distinguish registrations.
                let completed = can_complete
                    && (turns.len() > accepted.baseline_turn_count || accepted.baseline_busy)
                    && target.map_or(single_legacy && accepted.registration.is_none(), |t| {
                        accepted.matches_registration(key, t, unique)
                    });
                !accepted.expired(now_ms) && !completed
            });
            let held = !marker.is_empty();
            busy |= held;
            held
        });
        busy
    }

    /// Open the store, snapshot attempt rows, drop the guard, then read the transcript.
    /// A failed open still reads vendor files against an empty attempt snapshot.
    pub fn is_session_busy_released(&self, session_id: &str) -> bool {
        let snap = match self.open_store() {
            Ok(store) => discovery::snapshot_discovery_store(&store),
            Err(_) => discovery::DiscoveryStoreSnapshot::default(),
        };
        let turns = discovery::read_session_transcript_from_snapshot(
            session_id,
            &snap,
            self.config.home_override.as_deref(),
        );
        self.is_session_busy_from_turns(session_id, &turns)
    }

    pub fn mark_session_in_flight(&self, store: &RedbStore, session_key: &str) {
        let turns = read_session_transcript_with_home(
            session_key,
            store,
            self.config.home_override.as_deref(),
        );
        self.mark_session_in_flight_from_turns(session_key, &turns);
    }

    /// Record an in-flight prompt from turns already read. Does not touch the store.
    pub fn mark_session_in_flight_from_turns(&self, session_key: &str, turns: &[TranscriptTurn]) {
        // Keep this public helper's physical key for clear_session_in_flight,
        // but remember the registration that accepted the turn.
        let mut target = api::resolve_prompt_target(self, &Default::default(), session_key);
        if let (Some(view), Some(persona)) = (&target.discovery, &target.persona)
            && !view.unique_native_id(persona, &target.canonical)
        {
            target.route = None;
        }
        target.canonical = session_key.into();
        target.discovery = None;
        self.record_prompt_dispatch(&target, turns, false);
    }

    fn record_prompt_dispatch(
        &self,
        target: &PromptTarget,
        turns: &[TranscriptTurn],
        unconfirmed: bool,
    ) {
        let baseline_busy = is_transcript_busy(turns);
        let now_ms = stamp::now().unix_millis() as i64;
        let mut guard = self.prompt_queues.lock().unwrap_or_else(|e| e.into_inner());
        let key = InFlightKey {
            session_id: target.canonical.clone(),
            resolved: target.discovery.is_some(),
        };
        let marker = guard.in_flight.entry(key).or_default();
        if unconfirmed {
            marker.unconfirmed.push(recovery_id());
        } else {
            let registration = target.persona.clone().zip(target.route.clone());
            marker
                .accepted
                .retain(|old| !old.expired(now_ms) && old.registration != registration);
            marker.accepted.push(AcceptedPrompt {
                registration,
                baseline_turn_count: turns.len(),
                baseline_busy,
                dispatched_at_ms: now_ms,
            });
        }
    }

    /// Open the store, snapshot, drop the guard, then read the transcript and mark in-flight.
    /// A failed open still reads vendor files and records in-flight.
    pub fn mark_session_in_flight_released(&self, session_key: &str) {
        let snap = match self.open_store() {
            Ok(store) => discovery::snapshot_discovery_store(&store),
            Err(_) => discovery::DiscoveryStoreSnapshot::default(),
        };
        let turns = discovery::read_session_transcript_from_snapshot(
            session_key,
            &snap,
            self.config.home_override.as_deref(),
        );
        self.mark_session_in_flight_from_turns(session_key, &turns);
    }

    /// Open the workspace `RedbStore` for the duration of a single operation, retrying
    /// briefly if an external CLI process holds a transient lock on the `.redb` file.
    /// The returned [`HubStoreGuard`] holds `store_lock` for the store's whole
    /// lifetime, serializing concurrent in-process opens.
    pub fn open_store(&self) -> Result<HubStoreGuard<'_>, StoreError> {
        self.open_store_at(&self.config.store_path)
    }

    /// Admit a model change only if neither Store nor publication has to wait.
    fn try_model_update(
        &self,
    ) -> Option<(
        HubStoreGuard<'_>,
        MutexGuard<'_, session_actions::ModelOverrides>,
    )> {
        fn try_lock<T>(lock: &Mutex<T>) -> Option<MutexGuard<'_, T>> {
            match lock.try_lock() {
                Ok(guard) => Some(guard),
                Err(TryLockError::Poisoned(e)) => Some(e.into_inner()),
                Err(TryLockError::WouldBlock) => None,
            }
        }
        #[cfg(test)]
        if let Some(replace) = api::BEFORE_MODEL_UPDATE.with(|slot| slot.take()) {
            replace();
        }
        let guard = try_lock(&self.store_lock)?;
        let store = HubStoreGuard {
            store: Some(RedbStore::open_with_retries(&self.config.store_path, 0).ok()?),
            _guard: Some(guard),
        };
        Some((store, try_lock(&self.model_overrides)?))
    }

    /// [`HubState::open_store`] for another `.redb` file (a per-project store): the same retry
    /// loop and the same `store_lock`, so every open the hub makes stays serialized.
    pub fn open_store_at(&self, path: &Path) -> Result<HubStoreGuard<'_>, StoreError> {
        let guard = Some(self.store_lock.lock().unwrap_or_else(|e| e.into_inner()));
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = fl_store::private::create_private_dir_all(parent);
        }
        let mut last_err = None;
        for attempt in 0..200 {
            match RedbStore::open(path) {
                Ok(store) => {
                    return Ok(HubStoreGuard {
                        store: Some(store),
                        _guard: guard,
                    });
                }
                Err(e) => {
                    last_err = Some(e);
                    if attempt < 199 {
                        std::thread::sleep(Duration::from_millis(5));
                    }
                }
            }
        }
        Err(last_err.expect("at least one attempt ran"))
    }

    /// Open a per-project store (`<slug>.redb`) for one operation, waiting at most
    /// [`PROJECT_OPEN_BUDGET`] (about 2 s) in all, and failing with [`ProjectOpenError::Busy`]
    /// when the file stays held. Unlike [`HubState::open_store_at`] it does not take the
    /// hub-wide `store_lock`: requests for one file take turns on that file's own lock, so a
    /// long operation on one project (a move runs gate commands) blocks that project only, and
    /// a CLI process that holds the file stalls that project's requests for the budget, not
    /// every store the hub reads.
    pub fn open_project_store_at(
        &self,
        path: &Path,
    ) -> Result<ProjectStoreGuard, ProjectOpenError> {
        let deadline = Instant::now() + PROJECT_OPEN_BUDGET;
        let lock = {
            let mut locks = self.path_locks.lock().unwrap_or_else(|e| e.into_inner());
            Arc::clone(locks.entry(path.to_path_buf()).or_default())
        };
        let held = lock.held.lock().unwrap_or_else(|e| e.into_inner());
        let (mut held, timeout) = lock
            .freed
            .wait_timeout_while(held, PROJECT_OPEN_BUDGET, |held| *held)
            .unwrap_or_else(|e| e.into_inner());
        if timeout.timed_out() && *held {
            return Err(ProjectOpenError::Busy);
        }
        *held = true;
        drop(held);
        // From here the guard owns the path lock: any early return releases it on drop.
        let mut guard = ProjectStoreGuard { store: None, lock };
        let retries = (deadline
            .saturating_duration_since(Instant::now())
            .as_millis()
            / PROJECT_OPEN_RETRY.as_millis()) as u32;
        match RedbStore::open_with_retries(path, retries) {
            Ok(store) => {
                guard.store = Some(store);
                Ok(guard)
            }
            Err(e) if is_file_busy(&e) => Err(ProjectOpenError::Busy),
            Err(e) => Err(ProjectOpenError::Store(e)),
        }
    }

    /// Broadcast a [`HubWsFrame`] to all connected `/ws/v1` clients.
    pub fn broadcast(&self, channel: &str, event: &str, data: Value) {
        let _ = self.ws_tx.send(HubWsFrame {
            channel: channel.to_string(),
            event: event.to_string(),
            data,
        });
    }

    /// Subscribe to live [`HubWsFrame`] events.
    pub fn subscribe(&self) -> broadcast::Receiver<HubWsFrame> {
        self.ws_tx.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fl_core::model::State;
    use fl_core::store::{Catalog, WorkflowStore};
    use fl_core::workflow::{
        ApprovalTier, AssigneeRule, END_STEP, EdgeCondition, EdgeDef, JoinPolicy, StepCompletion,
        StepDef, WorkflowDef, WorkflowRun,
    };
    use fl_exec::stamp;
    use serde_json::{Value, json};
    use std::collections::BTreeMap;
    use std::fs;
    use tempfile::TempDir;

    fn test_hub_state(tmp: &TempDir) -> HubState {
        let ui_dir = tmp.path().join("ui_dist");
        fs::create_dir_all(&ui_dir).unwrap();
        fs::write(
            ui_dir.join("index.html"),
            "<!doctype html><html><body>FerroDeck SPA Root</body></html>",
        )
        .unwrap();
        fs::write(ui_dir.join("app.js"), "console.log('ferrodeck');").unwrap();

        HubState::new(HubServerConfig {
            listen: "127.0.0.1:0".into(),
            store_path: tmp.path().join("store.redb"),
            repo_root: tmp.path().to_path_buf(),
            ui_dir: Some(ui_dir),
            owner_login: "lmcfarlin".into(),
            reviewer_logins: default_reviewer_logins(),
            owner_token: Some("owner-tok-secret".into()),
            peer_token: Some("peer-tok-secret".into()),
            trust_tailscale_headers: true,
            enable_terminal: true,
            session_ttl_secs: 3600,
            home_override: Some(tmp.path().to_path_buf()),
        })
    }

    #[test]
    fn rest_auth_pairing_session_and_authority_tiers_enforced() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);

        // 1. Health is unauthenticated.
        let health_resp = handle_http_request(&state, &HttpRequest::new("GET", "/api/v1/health"));
        assert_eq!(health_resp.status, 200);
        assert_eq!(health_resp.json_value().unwrap()["status"], "ok");

        // 2. Unauthenticated /api/v1/agents is rejected with 401.
        let unauth = handle_http_request(&state, &HttpRequest::new("GET", "/api/v1/agents"));
        assert_eq!(unauth.status, 401);

        // 3. Mint a pairing code in the store (simulating `fl hub pair` in a separate CLI process)
        // while `HubState` is alive!
        let pair_info = {
            let store = state.open_store().unwrap();
            mint_pairing_code_in_store(&store, "http://127.0.0.1:8420", 600).unwrap()
        };

        // 4. Exchange pairing code at POST /api/v1/auth/pair.
        let pair_req = HttpRequest::new("POST", "/api/v1/auth/pair")
            .with_json_body(&json!({ "code": pair_info.code }));
        let pair_resp = handle_http_request(&state, &pair_req);
        assert_eq!(pair_resp.status, 200);
        let pair_json = pair_resp.json_value().unwrap();
        assert_eq!(pair_json["authenticated"], true);
        assert_eq!(pair_json["authority"]["tier"], "owner");
        let set_cookie = pair_resp
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
            .map(|(_, v)| v.clone())
            .unwrap();
        assert!(set_cookie.contains("fl_hub_session="));
        assert!(set_cookie.contains("HttpOnly"));
        assert!(set_cookie.contains("SameSite=Strict"));

        let cookie_pair = set_cookie.split(';').next().unwrap().to_string();

        // 5. Authenticate GET /api/v1/auth/session with the session cookie.
        let sess_req =
            HttpRequest::new("GET", "/api/v1/auth/session").with_header("Cookie", &cookie_pair);
        let sess_resp = handle_http_request(&state, &sess_req);
        assert_eq!(sess_resp.status, 200);
        assert_eq!(
            sess_resp.json_value().unwrap()["authority"]["tier"],
            "owner"
        );

        // 6. Peer token can write non-sensitive state and send wire messages,
        // but is refused (403) on sensitive state writes and Owner-tier workflow sign-off!
        let peer_sensitive_write = HttpRequest::new("POST", "/api/v1/state")
            .with_header("Authorization", "Bearer peer-tok-secret")
            .with_header("X-Fl-Agent", "ferris")
            .with_json_body(&json!({
                "scope": "workspace",
                "slug": "api-secret",
                "sensitive": true,
                "value": { "token": "top-secret-value" }
            }));
        assert_eq!(
            handle_http_request(&state, &peer_sensitive_write).status,
            403
        );

        // Peer cannot forge internal `hub-pairing-*`, `hub-session-*`, or `hub-node-*` entries.
        for forged_slug in [
            "hub-pairing-forgedcode",
            "HUB-PAIRING-forgedcode",
            "hub-session-forgedhash",
            "  hub-session-forgedhash  ",
            "hub-node-forgedid",
            "HUB-NODE-forgedid",
            "  hub-node-forgedid  ",
        ] {
            let forged_write = HttpRequest::new("POST", "/api/v1/state")
                .with_header("Authorization", "Bearer peer-tok-secret")
                .with_header("X-Fl-Agent", "ferris")
                .with_json_body(&json!({
                    "scope": "workspace",
                    "slug": forged_slug,
                    "value": {
                        "kind": "hub/pairing",
                        "key": "hub/pairing/forgedcode",
                        "code": "forgedcode",
                        "expires_at_ms": u64::MAX,
                        "used": false
                    }
                }));
            assert_eq!(
                handle_http_request(&state, &forged_write).status,
                403,
                "expected 403 for reserved slug {forged_slug:?}"
            );
        }

        // Owner can write sensitive state:
        let owner_sensitive_write = HttpRequest::new("POST", "/api/v1/state")
            .with_header("Cookie", &cookie_pair)
            .with_json_body(&json!({
                "scope": "workspace",
                "slug": "api-secret",
                "sensitive": true,
                "value": { "token": "top-secret-value" }
            }));
        assert_eq!(
            handle_http_request(&state, &owner_sensitive_write).status,
            200
        );

        // Peer reading GET /api/v1/state sees redacted payload for sensitive entry:
        let peer_state_read = HttpRequest::new("GET", "/api/v1/state")
            .with_header("Authorization", "Bearer peer-tok-secret");
        let peer_state_resp = handle_http_request(&state, &peer_state_read);
        assert_eq!(peer_state_resp.status, 200);
        let peer_state_str = String::from_utf8_lossy(&peer_state_resp.body);
        assert!(!peer_state_str.contains("top-secret-value"));
        assert!(peer_state_str.contains("[REDACTED]"));

        // Seed an Owner-tier NeedsHuman workflow run and verify Peer gets 403 while Owner succeeds (200).
        let run_id = {
            let store = state.open_store().unwrap();
            let proj = store
                .add_project(&tmp.path().display().to_string())
                .unwrap();
            let def = WorkflowDef {
                id: fl_core::ids::WorkflowId(stamp::entry_id()),
                project: proj,
                slug: "deploy-flow".into(),
                title: "Deploy Flow".into(),
                start_step: "gate-owner".into(),
                steps: vec![StepDef {
                    step_id: "gate-owner".into(),
                    title: "Owner Gate".into(),
                    prompt: "Await owner".into(),
                    assignee: AssigneeRule::Manual,
                    reviews_step: None,
                    require_different_vendor: false,
                    completion: StepCompletion::HumanSignOff {
                        approval_tier: ApprovalTier::Owner,
                    },
                    join_policy: JoinPolicy::All,
                    max_attempts: 3,
                    max_visits: 3,
                    budget_usd_micros: None,
                    max_tokens: None,
                    isolate_worktree: false,
                }],
                edges: vec![EdgeDef {
                    from_step: "gate-owner".into(),
                    to_step: END_STEP.into(),
                    on: EdgeCondition::Pass,
                }],
                max_total_steps: 10,
                budget_usd_micros: None,
                max_tokens: None,
                declared_keys: BTreeMap::new(),
                authored_at_commit: "0000000".into(),
                authored_by: "ferris".into(),
            };
            store.upsert_workflow_def(def.clone()).unwrap();
            let mut run = WorkflowRun::new(
                fl_core::ids::WorkflowRunId(stamp::entry_id()),
                &def,
                "Run 1",
                stamp::now(),
                "ferris",
            )
            .unwrap();
            run.status = fl_core::workflow::WorkflowRunStatus::NeedsHuman;
            run.steps.get_mut("gate-owner").unwrap().state = State::NeedsHuman;
            let saved = store.create_workflow_run(run).unwrap();
            saved.id
        };

        let approve_path = format!("/api/v1/workflow-runs/{run_id}/approve");
        let peer_approve = HttpRequest::new("POST", &approve_path)
            .with_header("Authorization", "Bearer peer-tok-secret")
            .with_header("X-Fl-Agent", "ferris")
            .with_json_body(&json!({ "step_id": "gate-owner" }));
        assert_eq!(handle_http_request(&state, &peer_approve).status, 403);

        let owner_approve = HttpRequest::new("POST", &approve_path)
            .with_header("Cookie", &cookie_pair)
            .with_json_body(&json!({ "step_id": "gate-owner", "note": "Ship it" }));
        let owner_approve_resp = handle_http_request(&state, &owner_approve);
        assert_eq!(owner_approve_resp.status, 200);
        assert_eq!(
            owner_approve_resp.json_value().unwrap()["run"]["status"],
            "completed"
        );
    }

    #[test]
    fn state_search_route_ranks_redacts_and_validates() {
        use fl_core::state::{
            MemoryBasis, MemoryCategory, MemoryEntry, MemoryLifecycle, SensitivityPatch,
            StatePayload, StateScope, UpsertStateArgs,
        };
        use fl_core::store::StateStore;

        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        {
            let store = state.open_store().unwrap();
            for (slug, body, sensitive) in [
                ("weak-note", "zephyr appears once", false),
                ("secret-note", "zephyr secretbodytoken zephyr zephyr", true),
            ] {
                store
                    .upsert_state(UpsertStateArgs {
                        scope: StateScope::Workspace,
                        slug: slug.into(),
                        sensitivity: if sensitive {
                            SensitivityPatch::SetSensitive
                        } else {
                            SensitivityPatch::Inherit
                        },
                        payload: StatePayload::Memory(MemoryEntry {
                            category: MemoryCategory::Note,
                            basis: MemoryBasis::Inference,
                            lifecycle: MemoryLifecycle::Active,
                            superseded_by: None,
                            pinned: false,
                            summary: format!("{slug} summary"),
                            body: body.into(),
                        }),
                        at: stamp::now(),
                        by: "test".into(),
                    })
                    .unwrap();
            }
        }

        // Peer: ranked shape, sensitive snippet/entry redacted.
        let peer_resp = handle_http_request(
            &state,
            &HttpRequest::new("GET", "/api/v1/state/search?q=zephyr")
                .with_header("Authorization", "Bearer peer-tok-secret"),
        );
        assert_eq!(peer_resp.status, 200);
        let peer_json = peer_resp.json_value().unwrap();
        assert_eq!(peer_json["query"], "zephyr");
        assert_eq!(peer_json["total_hits"], 2);
        assert_eq!(peer_json["hits"].as_array().unwrap().len(), 2);
        let peer_str = String::from_utf8_lossy(&peer_resp.body);
        assert!(!peer_str.contains("secretbodytoken"), "{peer_str}");
        assert!(peer_str.contains("[REDACTED]"), "{peer_str}");

        // Owner sees the full sensitive hit.
        let owner_resp = handle_http_request(
            &state,
            &HttpRequest::new("GET", "/api/v1/state/search?q=zephyr")
                .with_header("Authorization", "Bearer owner-tok-secret"),
        );
        assert_eq!(owner_resp.status, 200);
        assert!(
            String::from_utf8_lossy(&owner_resp.body).contains("secretbodytoken"),
            "owner must see full sensitive hit"
        );

        // limit=0 keeps total_hits; missing q is an empty 200, not a 500.
        let zero_resp = handle_http_request(
            &state,
            &HttpRequest::new("GET", "/api/v1/state/search?q=zephyr&limit=0")
                .with_header("Authorization", "Bearer peer-tok-secret"),
        );
        assert_eq!(zero_resp.status, 200);
        let zero_json = zero_resp.json_value().unwrap();
        assert_eq!(zero_json["total_hits"], 2);
        assert_eq!(zero_json["hits"].as_array().unwrap().len(), 0);

        let blank_resp = handle_http_request(
            &state,
            &HttpRequest::new("GET", "/api/v1/state/search")
                .with_header("Authorization", "Bearer peer-tok-secret"),
        );
        assert_eq!(blank_resp.status, 200);
        assert_eq!(blank_resp.json_value().unwrap()["total_hits"], 0);

        // Bad scope/concern/limit are 400s.
        for target in [
            "/api/v1/state/search?q=zephyr&scope=bogus%3A1",
            "/api/v1/state/search?q=zephyr&concern=bogus",
            "/api/v1/state/search?q=zephyr&limit=abc",
            "/api/v1/state/search?q=zephyr&limit=-1",
        ] {
            let resp = handle_http_request(
                &state,
                &HttpRequest::new("GET", target)
                    .with_header("Authorization", "Bearer peer-tok-secret"),
            );
            assert_eq!(resp.status, 400, "{target}");
            assert!(resp.json_value().unwrap()["error"].is_string(), "{target}");
        }
    }

    #[test]
    fn state_import_workspace_is_owner_only_with_exact_three_field_shape() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let root = tmp.path();
        let mem = root.join(".agents/memory/keep-this.md");
        fs::create_dir_all(mem.parent().unwrap()).unwrap();
        fs::write(
            &mem,
            "---\ndescription: Keep this rule\nmetadata:\n  type: feedback\n---\nBody text.\n",
        )
        .unwrap();
        let state_md = root.join("Notes/Demo.io/STATE.md");
        fs::create_dir_all(state_md.parent().unwrap()).unwrap();
        fs::write(
            &state_md,
            "# Demo State\n\n## Shipped\n\n- Did a thing\n\n## Next steps\n\n- Do the next thing\n",
        )
        .unwrap();

        // Peer is refused before anything is written.
        let peer_resp = handle_http_request(
            &state,
            &HttpRequest::new("POST", "/api/v1/state/import-workspace")
                .with_header("Authorization", ["Bearer ", "peer", "-tok-secret"].concat())
                .with_json_body(&json!({ "workspace_root": root.to_string_lossy() })),
        );
        assert_eq!(peer_resp.status, 403);

        // Owner import returns exactly the three documented fields.
        let owner_resp = handle_http_request(
            &state,
            &HttpRequest::new("POST", "/api/v1/state/import-workspace")
                .with_header(
                    "Authorization",
                    ["Bearer ", "owner", "-tok-secret"].concat(),
                )
                .with_json_body(
                    &json!({ "workspace_root": root.to_string_lossy(), "by": "tester" }),
                ),
        );
        assert_eq!(
            owner_resp.status,
            200,
            "{}",
            String::from_utf8_lossy(&owner_resp.body)
        );
        let body = owner_resp.json_value().unwrap();
        let obj = body.as_object().unwrap();
        assert_eq!(obj.len(), 3, "{body}");
        assert_eq!(obj["imported_memories"], 1);
        assert_eq!(obj["imported_handoffs"], 1);
        assert_eq!(obj["scopes"], json!(["project:demo-io", "workspace"]));
        assert!(!obj.contains_key("skipped"));

        // Wrong-typed fields and non-object bodies are 400s (owner).
        for bad in [
            json!({ "workspace_root": 42 }),
            json!({ "by": true }),
            json!(["nope"]),
        ] {
            let resp = handle_http_request(
                &state,
                &HttpRequest::new("POST", "/api/v1/state/import-workspace")
                    .with_header(
                        "Authorization",
                        ["Bearer ", "owner", "-tok-secret"].concat(),
                    )
                    .with_json_body(&bad),
            );
            assert_eq!(resp.status, 400, "{bad}");
        }
    }

    #[test]
    fn state_checkpoint_route_reports_git_state_and_enforces_protections() {
        use fl_core::state::{
            HandoffEntry, SensitivityPatch, StatePayload, StateScope, UpsertStateArgs,
        };
        use fl_core::store::StateStore;

        fn hub_git(repo: &std::path::Path, args: &[&str]) {
            let out = std::process::Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "git {args:?}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }

        let tmp = TempDir::new().unwrap();
        // Isolated repo subdir: hub store/ui files live outside it, so the
        // dirty count is exact and the derived scope is deterministic.
        let repo = tmp.path().join("hubproj");
        fs::create_dir_all(&repo).unwrap();
        let repo = repo.as_path();
        hub_git(repo, &["init", "-b", "main"]);
        hub_git(repo, &["config", "user.name", "Checkpoint Tester"]);
        hub_git(repo, &["config", "user.email", "tester@example.invalid"]);
        fs::write(repo.join("tracked.txt"), "initial\n").unwrap();
        hub_git(repo, &["add", "tracked.txt"]);
        hub_git(repo, &["commit", "-m", "hub checkpoint subject"]);
        fs::write(repo.join("tracked.txt"), "modified\n").unwrap();

        let mut state = test_hub_state(&tmp);
        state.config.repo_root = repo.to_path_buf();
        let owner = ["Bearer ", "owner", "-tok-secret"].concat();
        let peer = ["Bearer ", "peer", "-tok-secret"].concat();

        // Success: exactly the shared report shape.
        let resp = handle_http_request(
            &state,
            &HttpRequest::new("POST", "/api/v1/state/checkpoint")
                .with_header("Authorization", &owner)
                .with_json_body(&json!({ "scope": "workspace", "by": "tester" })),
        );
        assert_eq!(resp.status, 200, "{}", String::from_utf8_lossy(&resp.body));
        let body = resp.json_value().unwrap();
        let obj = body.as_object().unwrap();
        assert_eq!(obj.len(), 4, "{body}");
        assert_eq!(body["branch"], "main");
        assert_eq!(body["head_sha"].as_str().unwrap().len(), 40);
        assert_eq!(body["dirty_files"], 1, "{body}");
        assert_eq!(body["entry"]["slug"], "checkpoint-tester");
        assert_eq!(body["entry"]["scope"], "workspace");
        assert_eq!(body["entry"]["concern"], "handoff");

        // Empty body works and defaults `by` to the caller's actor name.
        let empty_resp = handle_http_request(
            &state,
            &HttpRequest::new("POST", "/api/v1/state/checkpoint")
                .with_header("Authorization", &owner),
        );
        assert_eq!(empty_resp.status, 200);
        let empty_body = empty_resp.json_value().unwrap();
        assert_eq!(empty_body["entry"]["by"], "lmcfarlin");
        // Default scope derives from the probed repo top-level name.
        assert_eq!(
            empty_body["entry"]["scope"], "project:hubproj",
            "{empty_body}"
        );
        assert_eq!(empty_body["dirty_files"], 1, "{empty_body}");

        // Wrong-typed fields and non-object bodies are 400s.
        for bad in [
            json!({ "slug": 42 }),
            json!({ "scope": "bogus:1" }),
            json!(["x"]),
        ] {
            let resp = handle_http_request(
                &state,
                &HttpRequest::new("POST", "/api/v1/state/checkpoint")
                    .with_header("Authorization", &owner)
                    .with_json_body(&bad),
            );
            assert_eq!(resp.status, 400, "{bad}");
        }

        // Reserved hub slugs are 403 for owner and peer alike.
        for slug in [
            "hub-pairing-forged",
            "hub-session-forged",
            "hub-node-forged",
        ] {
            for auth in [&owner, &peer] {
                let resp = handle_http_request(
                    &state,
                    &HttpRequest::new("POST", "/api/v1/state/checkpoint")
                        .with_header("Authorization", auth)
                        .with_json_body(&json!({ "slug": slug })),
                );
                assert_eq!(resp.status, 403, "{slug}");
            }
        }

        // A peer cannot overwrite an existing sensitive checkpoint.
        {
            let store = state.open_store().unwrap();
            store
                .upsert_state(UpsertStateArgs {
                    scope: StateScope::Workspace,
                    slug: "checkpoint-sensitive".into(),
                    sensitivity: SensitivityPatch::SetSensitive,
                    payload: StatePayload::Handoff(HandoffEntry {
                        summary: "secret checkpoint".into(),
                        shipped: Vec::new(),
                        in_flight: Vec::new(),
                        blockers: Vec::new(),
                        next_steps: Vec::new(),
                        notes: None,
                    }),
                    at: stamp::now(),
                    by: "owner".into(),
                })
                .unwrap();
        }
        let peer_resp = handle_http_request(
            &state,
            &HttpRequest::new("POST", "/api/v1/state/checkpoint")
                .with_header("Authorization", &peer)
                .with_header("X-Fl-Agent", "ferris")
                .with_json_body(&json!({ "scope": "workspace", "slug": "checkpoint-sensitive" })),
        );
        assert_eq!(peer_resp.status, 403);
        // The owner still can.
        let owner_resp = handle_http_request(
            &state,
            &HttpRequest::new("POST", "/api/v1/state/checkpoint")
                .with_header("Authorization", &owner)
                .with_json_body(&json!({ "scope": "workspace", "slug": "checkpoint-sensitive" })),
        );
        assert_eq!(owner_resp.status, 200);
    }

    #[test]
    fn state_checkpoint_route_non_repo_is_500() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let owner = ["Bearer ", "owner", "-tok-secret"].concat();
        // Invalid explicit scope/slug validate before the git probe: 400
        // (reserved slug 403) even though `repo_root` is not a repository.
        for (bad, expected) in [
            (json!({ "scope": "bogus:1" }), 400),
            (json!({ "slug": "1bad slug!" }), 400),
            (json!({ "slug": "hub-pairing-forged" }), 403),
            (json!({ "slug": "hub-session-forged" }), 403),
            (json!({ "slug": "hub-node-forged" }), 403),
        ] {
            let resp = handle_http_request(
                &state,
                &HttpRequest::new("POST", "/api/v1/state/checkpoint")
                    .with_header("Authorization", &owner)
                    .with_json_body(&bad),
            );
            assert_eq!(resp.status, expected, "{bad}");
        }
        let resp = handle_http_request(
            &state,
            &HttpRequest::new("POST", "/api/v1/state/checkpoint")
                .with_header("Authorization", &owner)
                .with_json_body(&json!({})),
        );
        assert_eq!(resp.status, 500);
        assert!(resp.json_value().unwrap()["error"].is_string());
    }

    #[test]
    fn static_ferrodeck_serving_spa_fallback_and_traversal_rejection() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);

        // Exact static asset
        let js_resp = handle_http_request(&state, &HttpRequest::new("GET", "/app.js"));
        assert_eq!(js_resp.status, 200);
        assert!(js_resp.content_type.starts_with("application/javascript"));
        assert_eq!(js_resp.body, b"console.log('ferrodeck');");

        // SPA fallback to index.html
        let spa_resp = handle_http_request(&state, &HttpRequest::new("GET", "/workflows/runs"));
        assert_eq!(spa_resp.status, 200);
        assert!(spa_resp.content_type.starts_with("text/html"));
        assert!(String::from_utf8_lossy(&spa_resp.body).contains("FerroDeck SPA Root"));

        // Path traversal rejected with 400 Bad Request
        for bad_target in [
            "/../secret",
            "/..%2fsecret",
            "/%2e%2e/etc/passwd",
            "/a\\..\\b",
        ] {
            let bad_resp = handle_http_request(&state, &HttpRequest::new("GET", bad_target));
            assert_eq!(bad_resp.status, 400, "expected 400 for {bad_target}");
        }
    }

    #[test]
    fn rest_agents_wire_arch_and_sessions_endpoints_round_trip() {
        use fl_core::agent::{AgentRole, RegisterAgentArgs};
        use fl_core::store::AgentRegistry;

        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);

        // Register two agents in the store and verify GET /api/v1/agents
        {
            let store = state.open_store().unwrap();
            for (name, role) in [
                ("Ferris", AgentRole::Lead),
                ("Felicia", AgentRole::Assistant),
            ] {
                store
                    .register_agent(RegisterAgentArgs {
                        display_name: name.into(),
                        email: None,
                        project: "ferroloop".into(),
                        role,
                        extra_areas: vec![],
                        create_area: true,
                        replace: true,
                        at: stamp::now(),
                        by: "owner".into(),
                    })
                    .unwrap();
            }
        }

        let agents_resp = handle_http_request(
            &state,
            &HttpRequest::new("GET", "/api/v1/agents")
                .with_header("Authorization", "Bearer owner-tok-secret"),
        );
        assert_eq!(agents_resp.status, 200);
        assert_eq!(
            agents_resp.json_value().unwrap()["agents"]
                .as_array()
                .unwrap()
                .len(),
            2
        );

        // Send a wire message from Ferris to Felicia and verify /api/v1/wire/messages + /api/v1/wire/ack
        let send_req = HttpRequest::new("POST", "/api/v1/wire/send")
            .with_header("Authorization", "Bearer peer-tok-secret")
            .with_header("X-Fl-Agent", "ferris")
            .with_json_body(&json!({
                "from": "ferris",
                "to": ["felicia"],
                "subject": "Task 2 ready",
                "body": "Please review crates/hub"
            }));
        let send_resp = handle_http_request(&state, &send_req);
        assert_eq!(send_resp.status, 200);
        let msg_id = send_resp.json_value().unwrap()["message"]["id"]
            .as_str()
            .unwrap()
            .to_string();

        let mut inbox_req = HttpRequest::new("GET", "/api/v1/wire/messages")
            .with_header("Authorization", "Bearer peer-tok-secret");
        inbox_req.query.insert("to".into(), "felicia".into());
        inbox_req.query.insert("unread".into(), "true".into());
        let inbox_resp = handle_http_request(&state, &inbox_req);
        assert_eq!(inbox_resp.status, 200);
        assert_eq!(
            inbox_resp.json_value().unwrap()["messages"]
                .as_array()
                .unwrap()
                .len(),
            1
        );

        let ack_req = HttpRequest::new("POST", "/api/v1/wire/ack")
            .with_header("Authorization", "Bearer peer-tok-secret")
            .with_header("X-Fl-Agent", "felicia")
            .with_json_body(&json!({ "id": msg_id, "recipient": "felicia" }));
        assert_eq!(handle_http_request(&state, &ack_req).status, 200);

        // Write `.fl/architecture.toml` and verify GET /api/v1/architecture
        let fl_dir = tmp.path().join(".fl");
        fs::create_dir_all(&fl_dir).unwrap();
        fs::write(
            fl_dir.join("architecture.toml"),
            "system_id = \"ferroloop\"\ntitle = \"FerroLoop\"\n\n[[components]]\nid = \"fl_core\"\ntitle = \"fl-core\"\nkind = \"crate\"\npackage = \"fl-core\"\npaths = [\"crates/core/**\"]\n",
        )
        .unwrap();

        let arch_resp = handle_http_request(
            &state,
            &HttpRequest::new("GET", "/api/v1/architecture")
                .with_header("Authorization", "Bearer owner-tok-secret"),
        );
        assert_eq!(arch_resp.status, 200);
        assert!(
            arch_resp.json_value().unwrap()["likec4_dsl"]
                .as_str()
                .unwrap()
                .contains("specification")
        );

        // GET /api/v1/architecture?path=... rejects path traversal and absolute paths with 400 Bad Request
        for bad_arch_path in [
            "../Cargo.toml",
            "/etc/passwd",
            "./.fl/architecture.toml",
            "a\\..\\b",
        ] {
            let mut bad_arch_req = HttpRequest::new("GET", "/api/v1/architecture")
                .with_header("Authorization", "Bearer owner-tok-secret");
            bad_arch_req
                .query
                .insert("path".into(), bad_arch_path.into());
            let bad_arch_resp = handle_http_request(&state, &bad_arch_req);
            assert_eq!(
                bad_arch_resp.status, 400,
                "expected 400 for architecture path {bad_arch_path}"
            );
        }
    }

    fn send_http_over_tcp(addr: std::net::SocketAddr, req: &HttpRequest) -> HttpResponse {
        use std::io::{Read, Write};
        use std::net::TcpStream;

        let mut tcp = TcpStream::connect_timeout(&addr, Duration::from_secs(3)).unwrap();
        tcp.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
        tcp.set_write_timeout(Some(Duration::from_secs(3))).unwrap();

        let mut raw = format!(
            "{} {} HTTP/1.1\r\nHost: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
            req.method,
            req.raw_target,
            addr,
            req.body.len()
        );
        for (k, v) in &req.headers {
            raw.push_str(&format!("{k}: {v}\r\n"));
        }
        raw.push_str("\r\n");

        tcp.write_all(raw.as_bytes()).unwrap();
        if !req.body.is_empty() {
            tcp.write_all(&req.body).unwrap();
        }
        tcp.flush().unwrap();

        let mut resp_bytes = Vec::new();
        tcp.read_to_end(&mut resp_bytes).unwrap();
        let header_end = resp_bytes
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("HTTP response header terminator");
        let head_str = String::from_utf8_lossy(&resp_bytes[..header_end]);
        let mut lines = head_str.lines();
        let status_line = lines.next().unwrap();
        let status: u16 = status_line
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        let mut headers = Vec::new();
        let mut content_type = String::new();
        for line in lines {
            if let Some((k, v)) = line.split_once(':') {
                let k_trim = k.trim().to_string();
                let v_trim = v.trim().to_string();
                if k_trim.eq_ignore_ascii_case("content-type") {
                    content_type = v_trim.clone();
                }
                headers.push((k_trim, v_trim));
            }
        }
        let body = resp_bytes[header_end + 4..].to_vec();
        HttpResponse {
            status,
            status_text: "OK",
            content_type,
            headers,
            body,
        }
    }

    #[test]
    fn pairing_cookie_tailscale_and_peer_authority_boundaries() {
        rest_auth_pairing_session_and_authority_tiers_enforced();

        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);

        // Trusted Tailscale-User-Login grants Owner authority when trust_tailscale_headers == true:
        let ts_req = HttpRequest::new("GET", "/api/v1/auth/session")
            .with_header("Tailscale-User-Login", "lmcfarlin@tailnet.ts.net");
        let ts_resp = handle_http_request(&state, &ts_req);
        assert_eq!(ts_resp.status, 200);
        let ts_json = ts_resp.json_value().unwrap();
        assert_eq!(ts_json["authority"]["tier"], "owner");
        assert_eq!(ts_json["authority"]["login"], "lmcfarlin@tailnet.ts.net");

        // When trust_tailscale_headers == false, Tailscale-User-Login alone is rejected with 401:
        let mut untrusted_cfg = state.config.clone();
        untrusted_cfg.trust_tailscale_headers = false;
        let untrusted_state = HubState::new(untrusted_cfg);
        assert_eq!(handle_http_request(&untrusted_state, &ts_req).status, 401);
    }

    #[test]
    fn static_ferrodeck_serving_spa_fallback_and_traversal_refusal() {
        static_ferrodeck_serving_spa_fallback_and_traversal_rejection();

        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);

        let rooms_resp = handle_http_request(&state, &HttpRequest::new("GET", "/rooms/main"));
        assert_eq!(rooms_resp.status, 200);
        assert!(String::from_utf8_lossy(&rooms_resp.body).contains("FerroDeck SPA Root"));

        let trav_resp = handle_http_request(&state, &HttpRequest::new("GET", "/..%2fsecret"));
        assert_eq!(trav_resp.status, 400);
    }

    #[tokio::test]
    async fn websocket_lag_requests_resync_before_retained_events() {
        let tmp = TempDir::new().unwrap();
        let server = HubServer::bind(test_hub_state(&tmp).config).await.unwrap();
        let state = server.state().clone();
        let addr = server.local_addr();
        let shutdown = server.shutdown_handle();
        let task = tokio::spawn(server.serve());
        let mut ws = tokio::task::spawn_blocking(move || {
            let mut ws = HubWsClient::connect(
                &format!("ws://{addr}/ws/v1"),
                &[("Authorization", "Bearer owner-tok-secret")],
                Duration::from_secs(5),
            )
            .unwrap();
            assert_eq!(ws.recv_frame().unwrap().event, "connected");
            ws
        })
        .await
        .unwrap();
        // No yield on this single-thread runtime until the subscriber is behind.
        state.broadcast("workflow", "completed", json!({}));
        for _ in 0..256 {
            state.broadcast("sessions", "updated", json!({}));
        }
        tokio::task::spawn_blocking(move || {
            let signal = ws.recv_frame().unwrap();
            assert_eq!(signal.channel, "system");
            assert_eq!(signal.event, "resync_required");
            assert_eq!(signal.data["missed"], 1);
            assert_eq!(ws.recv_frame().unwrap().event, "updated");
            ws.close().unwrap();
        })
        .await
        .unwrap();
        shutdown.send(true).unwrap();
        task.await.unwrap().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn websocket_broadcast_and_owner_only_terminal_session() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let server = HubServer::bind(state.config.clone()).await.unwrap();
        let addr = server.local_addr();
        let shutdown = server.shutdown_handle();
        let server_task = tokio::spawn(server.serve());

        let timeout = Duration::from_secs(3);

        // 1. Unauthenticated WebSocket connection on /ws/v1 is rejected with 401 Unauthorized.
        let unauth_err = HubWsClient::connect(&format!("ws://{addr}/ws/v1"), &[], timeout)
            .err()
            .expect("unauthenticated ws upgrade should fail");
        assert!(
            unauth_err.to_string().contains("401"),
            "expected 401 on unauthenticated ws upgrade, got: {unauth_err}"
        );

        // 2. Exchange a pairing code over TCP HTTP and connect Owner WebSocket using `Cookie: fl_hub_session=...`.
        let pair_info = {
            let store = state.open_store().unwrap();
            mint_pairing_code_in_store(&store, &format!("http://{addr}"), 600).unwrap()
        };
        let pair_http = HttpRequest::new("POST", "/api/v1/auth/pair")
            .with_json_body(&json!({ "code": pair_info.code }));
        let pair_resp = send_http_over_tcp(addr, &pair_http);
        assert_eq!(pair_resp.status, 200);
        let cookie_hdr = pair_resp
            .headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("set-cookie"))
            .unwrap()
            .1
            .split(';')
            .next()
            .unwrap()
            .to_string();

        let mut owner_ws = HubWsClient::connect(
            &format!("ws://{addr}/ws/v1"),
            &[("Cookie", &cookie_hdr)],
            timeout,
        )
        .unwrap();
        let owner_connected = owner_ws.recv_frame().unwrap();
        assert_eq!(owner_connected.channel, "system");
        assert_eq!(owner_connected.event, "connected");
        assert_eq!(owner_connected.data["authority"]["tier"], "owner");

        // 3. Connect Peer WebSocket on `/api/v1/stream` using Peer token.
        let mut peer_ws = HubWsClient::connect(
            &format!("ws://{addr}/api/v1/stream?agent=ferris"),
            &[("Authorization", "Bearer peer-tok-secret")],
            timeout,
        )
        .unwrap();
        let peer_connected = peer_ws.recv_frame().unwrap();
        assert_eq!(peer_connected.channel, "system");
        assert_eq!(peer_connected.event, "connected");
        assert_eq!(peer_connected.data["authority"]["tier"], "peer");
        assert_eq!(peer_connected.data["authority"]["agent"], "ferris");

        // 4. Verify `system:ping` -> `system:pong`.
        owner_ws
            .send_frame(&HubWsFrame {
                channel: "system".into(),
                event: "ping".into(),
                data: json!({ "seq": 42 }),
            })
            .unwrap();
        let pong = owner_ws.recv_frame().unwrap();
        assert_eq!(pong.channel, "system");
        assert_eq!(pong.event, "pong");
        assert_eq!(pong.data["seq"], 42);

        // 5. Verify `POST /api/v1/wire/send` over TCP broadcasts `wire:message_sent` to both WebSocket clients.
        let wire_req = HttpRequest::new("POST", "/api/v1/wire/send")
            .with_header("Authorization", "Bearer peer-tok-secret")
            .with_header("X-Fl-Agent", "ferris")
            .with_json_body(&json!({
                "from": "ferris",
                "to": ["felicia"],
                "subject": "WS broadcast check",
                "body": "Hello over /ws/v1"
            }));
        let wire_resp = send_http_over_tcp(addr, &wire_req);
        assert_eq!(wire_resp.status, 200);

        let owner_bcast = owner_ws.recv_frame().unwrap();
        assert_eq!(owner_bcast.channel, "wire");
        assert_eq!(owner_bcast.event, "message_sent");
        assert_eq!(owner_bcast.data["message"]["subject"], "WS broadcast check");

        let peer_bcast = peer_ws.recv_frame().unwrap();
        assert_eq!(peer_bcast.channel, "wire");
        assert_eq!(peer_bcast.event, "message_sent");

        // 6. Verify `Peer` receives 403 error frame on `terminal:open`.
        peer_ws
            .send_frame(&HubWsFrame {
                channel: "terminal".into(),
                event: "open".into(),
                data: json!({ "session_id": "peer-term" }),
            })
            .unwrap();
        let peer_term_err = peer_ws.recv_frame().unwrap();
        assert_eq!(peer_term_err.channel, "terminal");
        assert_eq!(peer_term_err.event, "error");
        assert_eq!(peer_term_err.data["status"], 403);
        assert!(
            peer_term_err.data["message"]
                .as_str()
                .unwrap()
                .contains("owner authority required")
        );

        // 7. Verify `Owner` can open a terminal, resize it, send `echo hello_ferrodeck\n`,
        // receive `hello_ferrodeck` in `terminal:output`, and close it.
        owner_ws
            .send_frame(&HubWsFrame {
                channel: "terminal".into(),
                event: "open".into(),
                data: json!({
                    "session_id": "term-1",
                    "cols": 80,
                    "rows": 24,
                }),
            })
            .unwrap();
        let opened = owner_ws.recv_frame().unwrap();
        assert_eq!(opened.channel, "terminal");
        assert_eq!(opened.event, "opened");
        assert_eq!(opened.data["session_id"], "term-1");
        assert!(opened.data["pid"].as_u64().unwrap() > 0);

        owner_ws
            .send_frame(&HubWsFrame {
                channel: "terminal".into(),
                event: "resize".into(),
                data: json!({
                    "session_id": "term-1",
                    "cols": 132,
                    "rows": 42,
                }),
            })
            .unwrap();
        let resized = owner_ws.recv_frame().unwrap();
        assert_eq!(resized.channel, "terminal");
        assert_eq!(resized.event, "resized");
        assert_eq!(resized.data["cols"], 132);
        assert_eq!(resized.data["rows"], 42);

        owner_ws
            .send_frame(&HubWsFrame {
                channel: "terminal".into(),
                event: "input".into(),
                data: json!({
                    "session_id": "term-1",
                    "data": "echo hello_ferrodeck\n",
                }),
            })
            .unwrap();

        let mut collected_output = String::new();
        for _ in 0..16 {
            let frame = owner_ws.recv_frame().unwrap();
            assert_eq!(frame.channel, "terminal");
            if frame.event == "output" {
                collected_output.push_str(frame.data["data"].as_str().unwrap_or_default());
                if collected_output.contains("hello_ferrodeck") {
                    break;
                }
            }
        }
        assert!(
            collected_output.contains("hello_ferrodeck"),
            "expected terminal output to contain hello_ferrodeck, got: {collected_output:?}"
        );

        owner_ws
            .send_frame(&HubWsFrame {
                channel: "terminal".into(),
                event: "close".into(),
                data: json!({ "session_id": "term-1" }),
            })
            .unwrap();
        let mut saw_exited = false;
        for _ in 0..8 {
            let frame = owner_ws.recv_frame().unwrap();
            if frame.channel == "terminal" && frame.event == "exited" {
                assert_eq!(frame.data["session_id"], "term-1");
                saw_exited = true;
                break;
            }
        }
        assert!(saw_exited, "expected terminal:exited after terminal:close");

        // 8. Verify that disconnecting a WebSocket with an active terminal kills the spawned child process.
        owner_ws
            .send_frame(&HubWsFrame {
                channel: "terminal".into(),
                event: "open".into(),
                data: json!({
                    "session_id": "term-disconnect",
                    "command": ["sleep", "60"],
                }),
            })
            .unwrap();
        let sleep_opened = owner_ws.recv_frame().unwrap();
        assert_eq!(sleep_opened.channel, "terminal");
        assert_eq!(sleep_opened.event, "opened");
        let sleep_pid = sleep_opened.data["pid"].as_u64().unwrap();
        let _ = owner_ws.close();
        drop(owner_ws);

        // Wait briefly for server disconnect cleanup to reap the sleep process.
        let mut reaped = false;
        for _ in 0..40 {
            let status_path = format!("/proc/{sleep_pid}/status");
            match fs::read_to_string(&status_path) {
                Err(_) => {
                    reaped = true;
                    break;
                }
                Ok(content) if content.contains("State:\tZ") => {
                    reaped = true;
                    break;
                }
                Ok(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            }
        }
        assert!(
            reaped,
            "expected terminal child process {sleep_pid} to be killed on WebSocket disconnect"
        );

        let _ = peer_ws.close();
        let _ = shutdown.send(true);
        let _ = server_task.await;

        // 9. Verify `enable_terminal == false` rejects terminal frames even for Owner with 403.
        let mut no_term_cfg = state.config.clone();
        no_term_cfg.enable_terminal = false;
        let no_term_srv = HubServer::bind(no_term_cfg).await.unwrap();
        let no_term_addr = no_term_srv.local_addr();
        let no_term_shutdown = no_term_srv.shutdown_handle();
        let no_term_task = tokio::spawn(no_term_srv.serve());

        let mut owner_no_term_ws = HubWsClient::connect(
            &format!("ws://{no_term_addr}/ws/v1"),
            &[("Authorization", "Bearer owner-tok-secret")],
            timeout,
        )
        .unwrap();
        let _ = owner_no_term_ws.recv_frame().unwrap(); // system:connected
        owner_no_term_ws
            .send_frame(&HubWsFrame {
                channel: "terminal".into(),
                event: "open".into(),
                data: json!({ "session_id": "disabled-term" }),
            })
            .unwrap();
        let disabled_err = owner_no_term_ws.recv_frame().unwrap();
        assert_eq!(disabled_err.channel, "terminal");
        assert_eq!(disabled_err.event, "error");
        assert_eq!(disabled_err.data["status"], 403);
        let _ = owner_no_term_ws.close();
        let _ = no_term_shutdown.send(true);
        let _ = no_term_task.await;
    }

    #[test]
    fn session_prompt_saves_base64_attachments_and_serves_them_over_http() {
        use base64::Engine;

        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);

        let png_bytes: &[u8] = &[0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a, 1, 2, 3, 4];
        let b64 = format!(
            "data:image/png;base64,{}",
            base64::engine::general_purpose::STANDARD.encode(png_bytes)
        );

        let prompt_req = HttpRequest::new("POST", "/api/v1/sessions/ferris/prompt")
            .with_header("Authorization", "Bearer owner-tok-secret")
            .with_json_body(&json!({
                "prompt": "Check this screenshot",
                "attachments": [
                    {
                        "name": "ipad screenshot.png",
                        "media_type": "image/png",
                        "data_base64": b64
                    }
                ]
            }));
        let prompt_resp = handle_http_request(&state, &prompt_req);
        assert_eq!(prompt_resp.status, 200);
        let body_json = prompt_resp.json_value().unwrap();

        let attachments = body_json["attachments"].as_array().unwrap();
        assert_eq!(attachments.len(), 1);
        let att_url = attachments[0]["url"].as_str().unwrap();
        assert!(att_url.starts_with("/api/v1/attachments/"));
        assert!(att_url.ends_with("-ipad_screenshot.png"));

        let effective_body = body_json["effective_body"].as_str().unwrap();
        assert!(effective_body.contains("Check this screenshot"));
        assert!(effective_body.contains(&format!("({att_url})]")));
        assert_eq!(body_json["status"], "delivery_failed");
        assert_eq!(body_json["delivered"], false);
        assert_eq!(body_json["delivery_stage"], "refused");
        assert_eq!(body_json["is_busy"], false);
        assert_eq!(body_json["queued"], false);

        // Verify that operator prompts do NOT create FerroWire messages in GET /api/v1/wire/messages
        let wire_resp = handle_http_request(
            &state,
            &HttpRequest::new("GET", "/api/v1/wire/messages")
                .with_header("Authorization", "Bearer owner-tok-secret"),
        );
        assert_eq!(wire_resp.status, 200);
        assert!(
            wire_resp.json_value().unwrap()["messages"]
                .as_array()
                .unwrap()
                .is_empty(),
            "operator prompt should not pollute FerroWire mail inbox"
        );

        let get_att_req = HttpRequest::new("GET", att_url)
            .with_header("Authorization", "Bearer owner-tok-secret");
        let get_att_resp = handle_http_request(&state, &get_att_req);
        assert_eq!(get_att_resp.status, 200);
        assert_eq!(get_att_resp.content_type, "image/png");
        assert_eq!(get_att_resp.body, png_bytes);
    }

    #[test]
    fn queue_submitter_is_private_and_only_verified_ids_can_match() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let (mut item, _) = state.enqueue_session_prompt(
            "session",
            None,
            "draft".into(),
            "draft".into(),
            "display".into(),
            vec![],
        );
        let actor = QueueActor {
            owner: false,
            verified_id: Some("verified-id"),
        };
        let other = QueueActor {
            owner: false,
            verified_id: Some("display"),
        };
        assert!(!other.can_manage(&item));
        item.verified_submitter = Some("verified-id".into());
        assert!(actor.can_manage(&item));
        assert!(!other.can_manage(&item));
        let mut row = serde_json::to_value(&item).unwrap();
        assert!(row.get("verified_submitter").is_none());
        row["verified_submitter"] = json!("verified-id");
        let legacy: QueuedOperatorPrompt = serde_json::from_value(row).unwrap();
        assert!(!actor.can_manage(&legacy));
        assert!(
            QueueActor::from(&HubAuthority::Owner {
                login: "owner".into()
            })
            .can_manage(&legacy)
        );
    }

    #[test]
    fn shared_peer_queue_labels_and_legacy_rows_are_owner_managed() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let key = "queue-fixture";
        state.mark_session_in_flight_from_turns(key, &[]);
        let (legacy, _) = state.enqueue_session_prompt(
            key,
            None,
            "legacy".into(),
            "legacy".into(),
            "ada".into(),
            vec![],
        );
        let mut ids = vec![legacy.id];
        for token in ["peer-tok-secret", "owner-tok-secret"] {
            let response = handle_http_request(
                &state,
                &HttpRequest::new("POST", format!("/api/v1/sessions/{key}/prompt"))
                    .with_header("Authorization", format!("Bearer {token}"))
                    .with_header("X-Fl-Agent", "ada")
                    .with_json_body(
                        &json!({"prompt":"original","by":"ada","verified_submitter":"ada"}),
                    ),
            );
            let body = response.json_value().unwrap();
            assert_eq!(body["queued_prompt"]["by"], "ada", "{body}");
            assert!(body["queued_prompt"].get("verified_submitter").is_none());
            let rows = state.session_queue(key);
            assert_eq!(
                rows.last().unwrap().verified_submitter.as_deref(),
                (token == "owner-tok-secret").then_some("lmcfarlin"),
            );
            ids.push(body["queued_prompt"]["id"].as_str().unwrap().to_owned());
        }
        for id in ids {
            let url = format!("/api/v1/sessions/{key}/queue/{id}");
            let before = state.session_queue(key);
            let mut events = state.subscribe();
            for (method, suffix) in [
                ("PATCH", ""),
                ("PUT", ""),
                ("DELETE", ""),
                ("POST", "/send-now"),
            ] {
                let response = handle_http_request(
                    &state,
                    &HttpRequest::new(method, format!("{url}{suffix}?agent=ada"))
                        .with_header("Authorization", "Bearer peer-tok-secret")
                        .with_header("X-Fl-Agent", "ada")
                        .with_json_body(&json!({"prompt":"replacement","by":"ada"})),
                );
                assert_eq!(response.status, 403, "{method} {url}");
                assert_eq!(state.session_queue(key), before);
                assert!(events.try_recv().is_err());
            }
            for method in ["PATCH", "DELETE"] {
                let response = handle_http_request(
                    &state,
                    &HttpRequest::new(method, &url)
                        .with_header("Authorization", "Bearer owner-tok-secret")
                        .with_json_body(&json!({"prompt":"owner edit"})),
                );
                assert_eq!(response.status, 200, "{method} {url}");
            }
        }
        assert!(state.session_queue(key).is_empty());
    }

    #[test]
    fn queue_refusal_preserves_the_draft_without_a_sent_event_or_busy_marker() {
        for automatic in [false, true] {
            let tmp = TempDir::new().unwrap();
            let state = test_hub_state(&tmp);
            let key = "offline";
            let (item, _) = state.enqueue_session_prompt(
                key,
                None,
                "original".into(),
                "original with attachment".into(),
                "owner".into(),
                vec![SavedPromptAttachment {
                    name: "draft.txt".into(),
                    media_type: "text/plain".into(),
                    path: "draft.txt".into(),
                    url: "/api/v1/attachments/draft.txt".into(),
                }],
            );
            let url = format!("/api/v1/sessions/{key}/queue/{}", item.id);
            let mut frames = state.subscribe();
            if automatic {
                drain_ready_session_queues(&state);
            } else {
                let receipt = call(
                    &state,
                    "POST",
                    &format!("{url}/send-now"),
                    OWNER,
                    &json!({}),
                )
                .json_value()
                .unwrap();
                assert_eq!(receipt["status"], "delivery_failed");
                assert_eq!(receipt["delivered"], false);
                assert_eq!(receipt["delivery_stage"], "refused");
                assert_eq!(receipt["queued"], true);
                assert_eq!(receipt["is_busy"], false);
            }
            let frame = frames.try_recv().unwrap();
            assert_eq!(frame.event, "queue_updated");
            assert_eq!(frame.data["delivery_stage"], "refused");
            assert_eq!(frame.data["delivered"], false);
            let draft = &frame.data["queue"][0];
            assert_eq!(draft["id"], item.id);
            assert_eq!(draft["delivery_state"], "refused");
            assert_eq!(draft["retained_as_draft"], true);
            assert_eq!(draft["prompt"], item.prompt);
            assert_eq!(draft["effective_body"], item.effective_body);
            assert_eq!(draft["attachments"][0]["name"], "draft.txt");
            assert_eq!(draft["refusal_reason"], "target_unverified");
            assert_eq!(
                call(&state, "PATCH", &url, OWNER, &json!({"prompt":"changed"})).status,
                409
            );
            assert!(draft["delivery_error"].is_string());
            assert!(!state.is_session_busy_from_turns(key, &[]));
            let read = call(
                &state,
                "GET",
                &format!("/api/v1/sessions/{key}/queue"),
                OWNER,
                &json!({}),
            )
            .json_value()
            .unwrap();
            assert_eq!(read["queue"][0], *draft);
            assert_eq!(
                call(
                    &state,
                    "POST",
                    &format!("{url}/send-now"),
                    OWNER,
                    &json!({})
                )
                .status,
                409
            );
            assert!(frames.try_recv().is_err());
            assert_eq!(call(&state, "DELETE", &url, OWNER, &json!({})).status, 200);
            assert!(state.session_queue(key).is_empty());
        }
    }

    #[test]
    fn queue_claim_fences_aliases_and_preserves_uncertainty_on_unwind() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let owner = HubAuthority::Owner {
            login: "owner".into(),
        };
        let (item, _) = state.enqueue_session_prompt(
            "alias",
            None,
            "keep".into(),
            "keep".into(),
            "display".into(),
            vec![],
        );
        let url = format!("/api/v1/sessions/alias/queue/{}", item.id);
        install_route(tmp.path(), "alias", muse_route("native", None));
        let target = api::resolve_prompt_target(&state, &Default::default(), "alias");
        let claim = state
            .claim_queued_prompt(&target, Some((&owner, &item.id)))
            .unwrap();
        let other = state.clone();
        let other_url = url.clone();
        std::thread::spawn(move || {
            for (method, suffix) in [("PATCH", ""), ("DELETE", ""), ("POST", "/send-now")] {
                assert_eq!(
                    call(
                        &other,
                        method,
                        &format!("{other_url}{suffix}"),
                        OWNER,
                        &json!({"prompt":"change"})
                    )
                    .status,
                    409
                );
            }
            drain_ready_session_queues(&other);
            assert_eq!(
                other.session_queue("alias")[0].delivery_state,
                QueuedDeliveryState::Sending
            );
            assert!(
                other
                    .claim_direct_prompt(&PromptTarget::unresolved("native"), true)
                    .is_err()
            );
        })
        .join()
        .unwrap();
        drop(claim);
        let read = call(
            &state,
            "GET",
            "/api/v1/sessions/alias/queue",
            OWNER,
            &json!({}),
        )
        .json_value()
        .unwrap();
        assert_eq!(read["in_flight_unconfirmed"], true);
        assert_eq!(read["queue"][0]["delivery_state"], "unconfirmed");
        assert_eq!(read["queue"][0]["prompt"], "keep");
        assert_eq!(call(&state, "DELETE", &url, OWNER, &json!({})).status, 200);
        assert!(state.session_queue("alias").is_empty());
    }

    fn queue_fixture(state: &HubState, key: &str) -> QueuedOperatorPrompt {
        state
            .enqueue_session_prompt(
                key,
                None,
                "draft".into(),
                "draft".into(),
                "owner".into(),
                vec![],
            )
            .0
    }

    #[test]
    fn queue_auto_drain_reserves_all_physical_keys_before_transport() {
        for key in ["ada", "native", "Ada", "muse-native"] {
            let tmp = TempDir::new().unwrap();
            let state = test_hub_state(&tmp);
            install_route(tmp.path(), "ada", muse_route("native", None));
            let row = queue_fixture(&state, key);
            let other = state.clone();
            api::stub_prompt_transport_with(move || {
                std::thread::spawn(move || {
                    for key in ["ada", "native", key] {
                        assert!(
                            matches!(
                                other.claim_direct_prompt(&PromptTarget::unresolved(key), true),
                                Err(QueueMutationError::Conflict)
                            ),
                            "{key}"
                        );
                    }
                })
                .join()
                .unwrap();
                Ok(())
            });
            let mut events = state.subscribe();
            drain_ready_session_queues(&state);
            let sent = events.try_recv().unwrap();
            assert_eq!(sent.data["prompt_id"], row.id);
            assert_eq!(sent.data["session_id"], "native");
            assert_eq!(sent.event, "prompt_sent");
        }
    }

    #[test]
    fn queue_auto_drain_selects_one_oldest_row_across_both_keys() {
        for (first, second) in [("ada", "native"), ("native", "ada")] {
            let tmp = TempDir::new().unwrap();
            let state = test_hub_state(&tmp);
            install_route(tmp.path(), "ada", muse_route("native", None));
            let oldest = queue_fixture(&state, first);
            let next = queue_fixture(&state, second);
            let mut events = state.subscribe();
            api::stub_prompt_transport(Ok(()));
            drain_ready_session_queues(&state);
            let sent = events.try_recv().unwrap();
            assert_eq!(sent.data["prompt_id"], oldest.id);
            assert_eq!(sent.data["queue"][0]["id"], next.id);
            assert_eq!(events.try_recv().unwrap().event, "queue_updated");
            assert!(events.try_recv().is_err());
            assert_eq!(next.admitted_as.as_deref(), Some(second));
            assert_eq!(next.session_id, "native");
            assert_eq!(state.session_queue("native"), [next]);
        }
    }

    #[test]
    fn queue_prompt_aliases_keep_the_discovered_registration() {
        for id in ["muse-native", "Ada"] {
            let tmp = TempDir::new().unwrap();
            let state = test_hub_state(&tmp);
            install_route(tmp.path(), "ada", muse_route("native", None));
            api::stub_prompt_transport(Ok(()));
            let sent = post_prompt(&state, id, OWNER, None, &json!({"prompt":"hello"}));
            assert_eq!(sent["delivered"], true, "{sent}");
            assert!(state.is_session_busy_from_turns("native", &[]));
        }
    }

    #[test]
    fn queue_rediscovered_alias_and_native_share_reads_receipts_and_recovery() {
        for uncertain in [false, true] {
            let tmp = TempDir::new().unwrap();
            let state = test_hub_state(&tmp);
            let alias = queue_fixture(&state, "ada");
            if uncertain {
                drop(
                    state
                        .claim_queued_prompt(&PromptTarget::unresolved("ada"), None)
                        .unwrap(),
                );
            } else {
                drain_ready_session_queues(&state);
            }
            install_route(tmp.path(), "ada", muse_route("native", None));
            state.mark_session_in_flight_from_turns("native", &[]);
            let queued = post_prompt(&state, "native", OWNER, None, &json!({"prompt":"new"}));
            let native = &queued["queued_prompt"]["id"];
            let read = |method, path: &str| {
                let response = call(
                    &state,
                    method,
                    &format!("/api/v1/sessions/{path}"),
                    OWNER,
                    &json!({"prompt":"edit"}),
                );
                assert_eq!(response.status, 200, "{path}");
                response.json_value().unwrap()
            };
            for receipt in [
                queued.clone(),
                read("GET", "ada/queue"),
                read("GET", "native/transcript"),
                read("PATCH", &format!("ada/queue/{}", native.as_str().unwrap())),
            ] {
                assert_eq!(receipt["queue"][0]["id"], alias.id, "{receipt}");
                assert_eq!(receipt["queue"][1]["id"], *native);
                assert_eq!(receipt["in_flight_unconfirmed"], uncertain);
            }
            state.clear_session_in_flight("native");
            if uncertain {
                api::stub_prompt_transport_with(|| {
                    panic!("unconfirmed alias must block native drain")
                });
                drain_ready_session_queues(&state);
            }
            api::stub_prompt_transport(Ok(()));
            let sent = read(
                "POST",
                &format!("native/queue/{}/send-now", native.as_str().unwrap()),
            );
            assert_eq!(sent["queue"][0]["id"], alias.id);
            assert_eq!(sent["in_flight_unconfirmed"], uncertain);
            let removed = read("DELETE", &format!("native/queue/{}", alias.id));
            assert_eq!(removed["queue"], json!([]));
            assert_eq!(removed["in_flight_unconfirmed"], false);
        }
    }

    #[test]
    fn queue_legacy_keys_survive_rediscovery_in_admission_order() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let rows = ["Ada", "codex-native", "native", "aDA"].map(|key| queue_fixture(&state, key));
        install_route(
            tmp.path(),
            "ada",
            VendorRoute::Codex {
                thread_id: "native".into(),
                cwd: None,
            },
        );
        state.mark_session_in_flight_from_turns("native", &[]);
        for key in ["native", "ada", "ADA", "codex-native"] {
            let url = format!("/api/v1/sessions/{key}/queue");
            let read = call(&state, "GET", &url, OWNER, &json!({}))
                .json_value()
                .unwrap();
            assert_eq!(read["queue"], json!(rows), "{key}");
        }
        state.clear_session_in_flight("native");
        let mut events = state.subscribe();
        api::stub_prompt_transport_with(|| panic!("no registration at admission"));
        for row in &rows[..2] {
            drain_ready_session_queues(&state);
            let update = events.try_recv().unwrap();
            assert_eq!(update.data["prompt_id"], row.id);
            assert_eq!(update.data["delivery_stage"], "refused");
            assert!(events.try_recv().is_err());
            let url = format!("/api/v1/sessions/native/queue/{}", row.id);
            assert_eq!(call(&state, "DELETE", &url, OWNER, &json!({})).status, 200);
            assert!(state.session_queue(&row.session_id).is_empty());
            assert_eq!(events.try_recv().unwrap().event, "queue_updated");
        }
        let url = format!("/api/v1/sessions/ada/queue/{}/send-now", rows[3].id);
        let sent = call(&state, "POST", &url, OWNER, &json!({}))
            .json_value()
            .unwrap();
        assert_eq!(sent["delivery_stage"], "refused");
        assert_eq!(sent["queue"][0]["id"], rows[2].id);
        assert_eq!(sent["queue"][1]["id"], rows[3].id);
    }

    #[test]
    fn queue_native_keys_stay_separate_from_other_personas_and_prefixes() {
        for (first, second) in [("one", "ada"), ("bob", "ada"), ("one", "muse-one")] {
            let tmp = TempDir::new().unwrap();
            let state = test_hub_state(&tmp);
            install_route(tmp.path(), "ada", muse_route(first, None));
            install_route(tmp.path(), "bob", muse_route(second, None));
            let older = queue_fixture(&state, second);
            let newer = queue_fixture(&state, first);
            for key in [first, second] {
                state.mark_session_in_flight_from_turns(key, &[]);
            }
            for (key, own, other) in [(first, &newer, &older), (second, &older, &newer)] {
                let url = format!("/api/v1/sessions/{key}/queue");
                let read = call(&state, "GET", &url, OWNER, &json!({}))
                    .json_value()
                    .unwrap();
                assert_eq!(read["queue"], json!([own]), "{key}");
                api::stub_prompt_transport_with(|| panic!("wrong session"));
                for (method, suffix) in [("POST", "/send-now"), ("DELETE", ""), ("PATCH", "")] {
                    let path = format!("{url}/{}{suffix}", other.id);
                    assert_eq!(
                        call(&state, method, &path, OWNER, &json!({"prompt":"edit"})).status,
                        404
                    );
                }
            }
            state.clear_session_in_flight(first);
            let mut events = state.subscribe();
            api::stub_prompt_transport(Ok(()));
            drain_ready_session_queues(&state);
            let sent = events.try_recv().unwrap();
            assert_eq!(sent.data["session_id"], first);
            assert_eq!(sent.data["prompt_id"], newer.id);
            assert_eq!(state.session_queue(second), [older]);
        }
    }

    #[test]
    fn queue_admitted_alias_cannot_be_claimed_by_a_later_native_id() {
        for alias in ["muse-one", "Ada"] {
            let tmp = TempDir::new().unwrap();
            let state = test_hub_state(&tmp);
            install_route(tmp.path(), "ada", muse_route("one", None));
            state.mark_session_in_flight_from_turns("one", &[]);
            let row = if alias == "muse-one" {
                queue_fixture(&state, alias)
            } else {
                let queued = post_prompt(&state, alias, OWNER, None, &json!({"prompt":"draft"}));
                assert!(queued["queued_prompt"].get("admitted_as").is_none());
                let row = state.session_queue("one").pop().unwrap();
                assert_eq!(row.admitted_as.as_deref(), Some(alias));
                row
            };
            install_route(tmp.path(), "bob", muse_route(alias, None));
            state.mark_session_in_flight_from_turns(alias, &[]);
            let url = format!("/api/v1/sessions/{alias}/queue");
            let read = call(&state, "GET", &url, OWNER, &json!({}))
                .json_value()
                .unwrap();
            assert_eq!(read["queue"], json!([]), "{alias}");
            for (method, suffix) in [("PATCH", ""), ("POST", "/send-now"), ("DELETE", "")] {
                let path = format!("{url}/{}{suffix}", row.id);
                assert_eq!(
                    call(&state, method, &path, OWNER, &json!({"prompt":"edit"})).status,
                    404
                );
            }
            let read = call(
                &state,
                "GET",
                "/api/v1/sessions/one/queue",
                OWNER,
                &json!({}),
            )
            .json_value()
            .unwrap();
            assert_eq!(read["queue"], json!([row]));
            assert_eq!(read["queue"][0]["session_id"], "one");
            state.clear_session_in_flight("one");
            api::stub_prompt_transport(Ok(()));
            let mut events = state.subscribe();
            drain_ready_session_queues(&state);
            let sent = events.try_recv().unwrap();
            assert_eq!(sent.event, "prompt_sent");
            assert_eq!(sent.data["prompt_id"], row.id);
            assert_eq!(sent.data["session_id"], "one");
        }
    }

    const RECOVERY: &str = "/api/v1/prompt-recovery";

    fn recovery_items(state: &HubState) -> Vec<Value> {
        let response = call(state, "GET", RECOVERY, OWNER, &json!({}));
        assert_eq!(response.status, 200);
        let body = response.json_value().unwrap();
        let items = body["items"].as_array().unwrap();
        assert_eq!(body, json!({"items": items}));
        for item in items {
            let id = item["id"].as_str().unwrap();
            assert!(!id.is_empty() && !id.contains('/'));
        }
        items.clone()
    }

    fn dismiss(state: &HubState, item: &Value, token: &str) -> u16 {
        let path = format!("{RECOVERY}/{}", item["id"].as_str().unwrap());
        let response = call(state, "DELETE", &path, token, &json!({}));
        if response.status >= 400 {
            assert!(error_text(&response).contains("Refresh"));
            assert!(response.json_value().unwrap().get("dismissed").is_none());
        }
        response.status
    }

    #[test]
    fn queue_offline_native_id_cannot_be_rebound_as_a_persona() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        install_route(tmp.path(), "ada", muse_route("one", None));
        let row = queue_fixture(&state, "muse-one");
        install_route(tmp.path(), "ada", muse_route("two", None));
        install_route(tmp.path(), "one", muse_route("three", None));

        api::stub_prompt_transport_with(|| panic!("reassigned prompt"));
        let read = call(
            &state,
            "GET",
            "/api/v1/sessions/three/queue",
            OWNER,
            &json!({}),
        )
        .json_value()
        .unwrap();
        assert_eq!(read["queue"], json!([]));
        state.clear_session_prompt_queue("three");
        assert_eq!(state.session_queue("one"), [row]);
        let other = queue_fixture(&state, "three");
        let items = recovery_items(&state);
        assert_eq!(items.len(), 2);
        let orphan = items
            .iter()
            .find(|item| item["session_id"] == "one")
            .unwrap();
        assert_eq!(
            orphan,
            &json!({
                "id": orphan["id"], "session_id": "one", "kind": "queued",
                "delivery_state": "pending", "prompt": "draft"
            })
        );
        assert_eq!(call(&state, "GET", RECOVERY, PEER, &json!({})).status, 403);
        assert_eq!(dismiss(&state, orphan, PEER), 403);
        assert_eq!(recovery_items(&state), items);
        assert!((200..300).contains(&dismiss(&state, orphan, OWNER)));
        assert!(state.session_queue("one").is_empty());
        assert_eq!(state.session_queue("three"), [other]);
        assert_eq!(dismiss(&state, orphan, OWNER), 404);
    }

    #[test]
    fn queue_recovery_rejects_edits_claims_and_stale_outcomes() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        install_route(tmp.path(), "ada", muse_route("native", None));
        let row = queue_fixture(&state, "ada");
        let url = format!("/api/v1/sessions/native/queue/{}", row.id);
        let pending = recovery_items(&state).remove(0);
        assert_ne!(pending["id"], row.id);
        assert_eq!(dismiss(&state, &json!({"id":row.id}), OWNER), 404);
        let edited = call(&state, "PATCH", &url, OWNER, &json!({"prompt":"edited"}));
        assert_eq!(edited.status, 200);
        assert_eq!(dismiss(&state, &pending, OWNER), 404);
        let current = recovery_items(&state).remove(0);
        assert_eq!(current["prompt"], "edited");
        let other = state.clone();
        let claimed = current.clone();
        api::stub_prompt_transport_with(move || {
            assert!(recovery_items(&other).is_empty());
            assert_eq!(dismiss(&other, &claimed, OWNER), 409);
            Err("lost receipt".into())
        });
        let sent = call(
            &state,
            "POST",
            &format!("{url}/send-now"),
            OWNER,
            &json!({}),
        );
        assert_eq!(sent.json_value().unwrap()["delivery_stage"], "unconfirmed");
        assert_eq!(dismiss(&state, &current, OWNER), 404);
        let uncertain = recovery_items(&state).remove(0);
        assert_eq!(uncertain["delivery_state"], "unconfirmed");
        assert_eq!(uncertain["prompt"], "edited");
        let refused = queue_fixture(&state, "offline");
        let path = format!("/api/v1/sessions/offline/queue/{}/send-now", refused.id);
        assert_eq!(call(&state, "POST", &path, OWNER, &json!({})).status, 200);
        let ready = queue_fixture(&state, "ada");
        api::stub_prompt_transport_with(|| panic!("recovery must not drain"));
        assert!((200..300).contains(&dismiss(&state, &uncertain, OWNER)));
        let items = recovery_items(&state);
        let draft = items
            .iter()
            .find(|item| item["session_id"] == "offline")
            .unwrap();
        assert_eq!(draft["delivery_state"], "refused");
        assert!((200..300).contains(&dismiss(&state, draft, OWNER)));
        assert_eq!(state.session_queue("native"), [ready]);
        assert!(state.session_queue("offline").is_empty());
    }

    #[test]
    fn queue_recovery_dismisses_only_the_reviewed_direct_marker() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let socket = tmp.path().join("ada.sock");
        install_route(tmp.path(), "ada", webhook_route(&socket));
        let send = || {
            api::stub_prompt_transport(Err("lost receipt".into()));
            let body = json!({"prompt":"direct", "send_now":true});
            let receipt = post_prompt(&state, "ada", OWNER, None, &body);
            assert_eq!(receipt["delivery_stage"], "unconfirmed");
        };
        send();
        let first = recovery_items(&state).remove(0);
        assert_eq!(
            first,
            json!({
                "id": first["id"], "session_id":"webhook-ada", "kind":"direct",
                "delivery_state":"unconfirmed"
            })
        );
        let lines = collect_webhook_lines(socket, 1);
        let clear = call(
            &state,
            "POST",
            "/api/v1/sessions/ada/clear",
            OWNER,
            &json!({"mode":"clear"}),
        );
        assert_eq!(clear.status, 200);
        lines.join().unwrap();
        assert_eq!(recovery_items(&state), std::slice::from_ref(&first));
        send();
        let items = recovery_items(&state);
        assert_eq!(items.len(), 2);
        let second = items.iter().find(|item| **item != first).unwrap();
        assert_eq!(dismiss(&state, &first, PEER), 403);
        let target = api::resolve_prompt_target(&state, &Default::default(), "ada");
        let claim = state.claim_direct_prompt(&target, true).unwrap().unwrap();
        assert_eq!(dismiss(&state, &first, OWNER), 409);
        drop(claim);
        let ready = queue_fixture(&state, "ada");
        api::stub_prompt_transport_with(|| panic!("recovery must not retry"));
        assert!((200..300).contains(&dismiss(&state, &first, OWNER)));
        assert_eq!(dismiss(&state, &first, OWNER), 404);
        assert!(state.queue_snapshot(&target).unconfirmed);
        assert!((200..300).contains(&dismiss(&state, second, OWNER)));
        assert!(!state.queue_snapshot(&target).unconfirmed);
        assert!(!state.is_session_busy_from_turns("webhook-ada", &[]));
        assert_eq!(state.session_queue("webhook-ada"), [ready]);
    }

    #[test]
    fn queue_recovery_keeps_independent_evidence_on_the_same_session() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        install_route(tmp.path(), "ada", muse_route("native", None));
        let row = queue_fixture(&state, "ada");
        let path = format!("/api/v1/sessions/native/queue/{}/send-now", row.id);
        api::stub_prompt_transport(Err("queued receipt lost".into()));
        assert_eq!(call(&state, "POST", &path, OWNER, &json!({})).status, 200);
        let body = json!({"prompt":"direct", "send_now":true});
        api::stub_prompt_transport(Err("direct receipt lost".into()));
        post_prompt(&state, "ada", OWNER, None, &body);
        api::stub_prompt_transport(Ok(()));
        let accepted = post_prompt(&state, "ada", OWNER, None, &body);
        assert_eq!(accepted["delivered"], true);
        let items = recovery_items(&state);
        assert_eq!(items.len(), 2);
        let queued = items.iter().find(|i| i["kind"] == "queued").unwrap();
        let direct = items.iter().find(|i| i["kind"] == "direct").unwrap();
        assert!((200..300).contains(&dismiss(&state, queued, OWNER)));
        assert_eq!(recovery_items(&state), std::slice::from_ref(direct));
        assert!((200..300).contains(&dismiss(&state, direct, OWNER)));
        assert!(recovery_items(&state).is_empty());
        assert!(state.is_session_busy_from_turns("native", &[]));
    }

    #[test]
    fn queue_recovery_direct_marker_stays_with_the_offline_native_session() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        install_route(tmp.path(), "ada", muse_route("one", None));
        api::stub_prompt_transport(Err("lost receipt".into()));
        let direct = post_prompt(&state, "ada", OWNER, None, &json!({"prompt":"first"}));
        assert_eq!(direct["delivery_stage"], "unconfirmed");
        let first = recovery_items(&state).remove(0);
        install_route(tmp.path(), "ada", muse_route("two", None));
        install_route(tmp.path(), "one", muse_pane("three", "%3"));
        let url = "/api/v1/sessions/one/queue";
        let read = call(&state, "GET", url, OWNER, &json!({}))
            .json_value()
            .unwrap();
        assert_eq!(read["session_id"], "three");
        assert_eq!(read["in_flight_unconfirmed"], false);
        assert_eq!(read["is_busy"], false);
        let stop = call(
            &state,
            "POST",
            "/api/v1/sessions/one/interrupt",
            OWNER,
            &json!({}),
        );
        assert_eq!(stop.status, 200);
        assert_eq!(recovery_items(&state), std::slice::from_ref(&first));
        api::stub_prompt_transport(Err("lost receipt".into()));
        let later = post_prompt(&state, "one", OWNER, None, &json!({"prompt":"second"}));
        assert_eq!(later["delivery_stage"], "unconfirmed");
        assert!((200..300).contains(&dismiss(&state, &first, OWNER)));
        let items = recovery_items(&state);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0]["session_id"], "three");
        assert_eq!(dismiss(&state, &first, OWNER), 404);
    }

    #[test]
    fn queue_busy_codex_rollout_wins_over_overlapping_transcript_names() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        install_route(
            tmp.path(),
            "ada",
            VendorRoute::Codex {
                thread_id: "one".into(),
                cwd: None,
            },
        );
        let claude = tmp.path().join(".claude/projects/p");
        let codex = tmp.path().join(".codex/sessions/2026/10/29");
        fs::create_dir_all(&claude).unwrap();
        fs::create_dir_all(&codex).unwrap();
        let idle = r#"{"role":"assistant","content":"done"}"#;
        fs::write(claude.join("other-one.jsonl"), idle).unwrap();
        fs::write(
            codex.join("rollout-2026-10-29T01-39-41-other-one.jsonl"),
            idle,
        )
        .unwrap();
        let rollout = codex.join("rollout-2026-10-29T01-39-41-one.jsonl");
        fs::write(&rollout, r#"{"role":"user","content":"busy"}"#).unwrap();
        let pending = queue_fixture(&state, "ada");
        api::stub_prompt_transport_with(|| panic!("drained a busy Codex session"));
        for key in ["ada", "codex-one", "one"] {
            let url = format!("/api/v1/sessions/{key}/transcript");
            let response = call(&state, "GET", &url, OWNER, &json!({}))
                .json_value()
                .unwrap();
            assert_eq!(response["turns"][0]["content"], "busy");
            assert_eq!(response["is_busy"], true);
            assert_eq!(response["queue"][0]["id"], pending.id);
            // Even an exact filename in a different adapter is unrelated.
            fs::write(claude.join("one.jsonl"), idle).unwrap();
        }
        fs::write(&rollout, idle).unwrap();
        api::stub_prompt_transport(Ok(()));
        let response = call(
            &state,
            "GET",
            "/api/v1/sessions/one/queue",
            OWNER,
            &json!({}),
        );
        assert_eq!(response.json_value().unwrap()["queue"], json!([]));
    }

    #[test]
    fn queue_busy_codex_legacy_transcript_requires_an_exact_stem() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        install_route(
            tmp.path(),
            "ada",
            VendorRoute::Codex {
                thread_id: "one".into(),
                cwd: None,
            },
        );
        let dir = tmp.path().join(".codex/sessions");
        fs::create_dir_all(&dir).unwrap();
        let busy = r#"{"role":"user","content":"busy"}"#;
        fs::write(dir.join("other-one.jsonl"), busy).unwrap();
        fs::write(dir.join("rollout-invalid-one.jsonl"), busy).unwrap();
        let transcript = || {
            call(
                &state,
                "GET",
                "/api/v1/sessions/one/transcript",
                OWNER,
                &json!({}),
            )
            .json_value()
            .unwrap()
        };
        assert_eq!(transcript()["turns"], json!([]));
        fs::write(dir.join("one.jsonl"), busy).unwrap();
        let pending = queue_fixture(&state, "ada");
        api::stub_prompt_transport_with(|| panic!("drained a busy legacy Codex session"));
        let read = transcript();
        assert_eq!(read["is_busy"], true);
        assert_eq!(read["queue"][0]["id"], pending.id);
        drain_ready_session_queues(&state);
        assert_eq!(state.session_queue("one"), [pending]);
    }

    #[test]
    fn queue_busy_codex_rollout_takes_priority_over_an_idle_legacy_transcript() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        install_route(
            tmp.path(),
            "ada",
            VendorRoute::Codex {
                thread_id: "one".into(),
                cwd: None,
            },
        );
        let root = tmp.path().join(".codex/sessions");
        fs::create_dir_all(root.join("old")).unwrap();
        fs::create_dir_all(root.join("new")).unwrap();
        // Put the legacy file in the first subtree visited, regardless of filesystem order.
        let mut dirs = fs::read_dir(&root).unwrap().map(|d| d.unwrap().path());
        fs::write(
            dirs.next().unwrap().join("one.jsonl"),
            r#"{"role":"assistant","content":"idle"}"#,
        )
        .unwrap();
        fs::write(
            dirs.next()
                .unwrap()
                .join("rollout-2026-10-29T01-39-41-one.jsonl"),
            r#"{"role":"user","content":"busy"}"#,
        )
        .unwrap();
        let pending = queue_fixture(&state, "ada");
        api::stub_prompt_transport_with(|| panic!("drained a busy rollout"));
        drain_ready_session_queues(&state);
        assert_eq!(state.session_queue("one"), [pending]);
        let read = call(
            &state,
            "GET",
            "/api/v1/sessions/one/transcript",
            OWNER,
            &json!({}),
        )
        .json_value()
        .unwrap();
        assert_eq!(read["turns"][0]["content"], "busy");
        assert_eq!(read["is_busy"], true);
    }

    #[test]
    fn queue_teardown_native_id_selects_the_discovered_hosted_vendor() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let mut body = spin_up_body("ada");
        assert_eq!(spin_up(&state, &body).status, 200);
        body["vendor"] = json!("codex");
        assert_eq!(spin_up(&state, &body).status, 200);
        let other = queue_fixture(&state, "claude:ada");
        queue_fixture(&state, "codex:ada");
        // Neither hosted vendor owns a bare persona without a registration.
        for mode in ["prepare", "teardown"] {
            assert_eq!(decommission_as(&state, OWNER, "ada", mode).status, 409);
        }
        install_route(
            tmp.path(),
            "ada",
            VendorRoute::Codex {
                thread_id: "one".into(),
                cwd: None,
            },
        );
        // Discovery refreshes the timestamp, leaving the registration intact.
        fs::create_dir_all(tmp.path().join(".codex")).unwrap();
        fs::write(
            tmp.path().join(".codex/session_index.jsonl"),
            r#"{"id":"one","persona":"ada","updated_at":"2026-10-29T01:39:41Z"}"#,
        )
        .unwrap();
        queue_fixture(&state, "one");
        api::stub_prompt_transport(Ok(()));
        let prepared = decommission_as(&state, OWNER, "one", "prepare");
        assert_eq!(prepared.status, 200);
        assert_eq!(prepared.json_value().unwrap()["session_id"], "codex:ada");
        // Removing only the saved route would let the index restore it on the next scan.
        let refused = decommission_as(&state, OWNER, "one", "teardown");
        assert_eq!(refused.status, 409);
        assert!(error_text(&refused).contains("discovery"));
        assert_eq!(state.session_queue("one").len(), 1);
        assert_eq!(
            api::resolve_prompt_target(&state, &Default::default(), "ada").canonical,
            "one"
        );
        fs::remove_file(tmp.path().join(".codex/session_index.jsonl")).unwrap();
        let torn = decommission_as(&state, OWNER, "one", "teardown");
        assert_eq!(torn.status, 200);
        let out = torn.json_value().unwrap();
        assert_eq!(out["session_id"], "codex:ada");
        assert_eq!(out["unregistered"], false);
        assert_eq!(state.session_queue("claude:ada"), [other]);
        assert!(state.session_queue("codex:ada").is_empty());
        assert!(state.session_queue("one").is_empty());
        let store = state.open_store().unwrap();
        let sibling = lifecycle::find_hosted_session(&*store, &["claude:ada"])
            .unwrap()
            .unwrap();
        assert_eq!(sibling.status, "running");
        let selected = lifecycle::find_hosted_session(&*store, &["codex:ada"])
            .unwrap()
            .unwrap();
        assert!(selected.decommission_prepared_at_ms.is_some());
        assert_eq!(selected.status, "decommissioned");
        drop(store);
        assert!(
            api::resolve_prompt_target(&state, &Default::default(), "one")
                .route
                .is_none()
        );
        assert!(lifecycle::find_route(Some(tmp.path()), Some("ada"), "one").is_none());
        // With the route gone, a repeat by native ID must still report this run.
        let repeated = decommission_as(&state, OWNER, "one", "teardown");
        assert_eq!(repeated.json_value().unwrap(), out);
        let path = tmp.path().join(".cache/agent-bus/routes.json");
        assert!(
            fl_wire::identity::RouteTable::load(Some(&path))
                .get("ada")
                .is_none()
        );
    }

    #[test]
    fn queue_prepare_does_not_deliver_a_handshake_to_the_other_vendor() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        assert_eq!(spin_up(&state, &spin_up_body("ada")).status, 200);
        install_route(tmp.path(), "ada", muse_route("one", None));
        api::stub_prompt_transport_with(|| panic!("sent Claude's handshake to Muse"));
        let prepared = decommission_as(&state, OWNER, "claude:ada", "prepare");
        assert_eq!(prepared.status, 200);
        assert_eq!(
            prepared.json_value().unwrap()["handshake_dispatched"],
            false
        );
        assert_eq!(state.session_queue("claude:ada").len(), 1);
    }

    #[test]
    fn queue_teardown_keeps_the_prepared_native_record_with_unknown_vendor() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        register_resident(
            &state,
            "ada",
            fl_core::agent::AgentRole::Assistant,
            "FerroLoop",
        );
        install_route(tmp.path(), "ada", muse_route("one", None));
        api::stub_prompt_transport(Ok(()));
        assert_eq!(decommission_as(&state, OWNER, "one", "prepare").status, 200);
        let record = || {
            lifecycle::find_hosted_session(&*state.open_store().unwrap(), &["one"])
                .unwrap()
                .unwrap()
        };
        let mut prepared = record();
        assert_eq!(prepared.vendor, "muse");
        // The old writer stored "unknown" on adopted bare IDs.
        prepared.vendor = "unknown".into();
        lifecycle::persist_hosted_session(&*state.open_store().unwrap(), &prepared, "owner")
            .unwrap();
        assert!(prepared.decommission_prepared_at_ms.is_some());
        let torn = decommission_as(&state, OWNER, "one", "teardown");
        assert_eq!(torn.status, 200);
        let after = record();
        assert_eq!(after.status, "decommissioned");
        assert_eq!(
            after.decommission_prepared_at_ms,
            prepared.decommission_prepared_at_ms
        );
        assert_eq!(after.created_at_ms, prepared.created_at_ms);
    }

    #[test]
    fn queue_teardown_native_vendor_comes_from_registration_even_with_a_foreign_prefix() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        register_resident(
            &state,
            "ada",
            fl_core::agent::AgentRole::Assistant,
            "FerroLoop",
        );
        install_route(tmp.path(), "ada", muse_route("codex-one", None));
        let hub = state.clone();
        api::stub_prompt_transport_with(move || {
            assert!(hub.store_lock.try_lock().is_ok());
            Ok(())
        });
        for mode in ["prepare", "teardown"] {
            let response = decommission_as(&state, OWNER, "codex-one", mode);
            assert_eq!(response.status, 200, "{}", error_text(&response));
            let record =
                lifecycle::find_hosted_session(&*state.open_store().unwrap(), &["codex-one"])
                    .unwrap()
                    .unwrap();
            assert_eq!(record.vendor, "muse");
            assert!(record.decommission_prepared_at_ms.is_some());
        }
    }

    #[test]
    fn queue_teardown_qualifies_one_adopted_native_registration() {
        for (prepare, teardown) in [("one", "muse:ada"), ("muse:ada", "one")] {
            let tmp = TempDir::new().unwrap();
            let state = test_hub_state(&tmp);
            register_resident(
                &state,
                "ada",
                fl_core::agent::AgentRole::Assistant,
                "FerroLoop",
            );
            install_route(tmp.path(), "ada", muse_route("one", None));
            api::stub_prompt_transport(Ok(()));
            let prepared = decommission_as(&state, OWNER, prepare, "prepare");
            assert_eq!(prepared.status, 200);
            queue_fixture(&state, "one");
            let torn = decommission_as(&state, OWNER, teardown, "teardown");
            assert_eq!(torn.status, 200, "{}", error_text(&torn));
            assert_eq!(torn.json_value().unwrap()["session_id"], "one");
            assert!(state.session_queue("one").is_empty());
            assert!(lifecycle::find_route(Some(tmp.path()), Some("ada"), "one").is_none());
            assert_eq!(
                lifecycle::list_hosted_sessions(&*state.open_store().unwrap())
                    .unwrap()
                    .len(),
                1
            );
        }
    }

    #[test]
    fn queue_teardown_never_breaks_a_native_registration_tie_by_order() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        for name in ["ada", "bob"] {
            install_route(tmp.path(), name, muse_route("one", Some(name)));
        }
        let path = tmp.path().join(".cache/agent-bus/routes.json");
        let before = fs::read(&path).unwrap();
        for id in ["one", "muse:ada"] {
            assert_eq!(decommission_as(&state, OWNER, id, "teardown").status, 409);
        }
        assert_eq!(fs::read(&path).unwrap(), before);
    }

    #[test]
    fn queue_teardown_reconciles_only_the_inferred_vendor_of_a_legacy_adoption() {
        for (vendor, hosted, key, expected) in [
            ("codex", false, "codex-one", 200),
            ("codex", false, "muse:ada", 200),
            ("codex", false, "codex:ada", 409),
            ("claude", false, "codex-one", 409),
            ("codex", true, "codex-one", 409),
        ] {
            let tmp = TempDir::new().unwrap();
            let state = test_hub_state(&tmp);
            install_route(tmp.path(), "ada", muse_route("codex-one", None));
            let record = serde_json::from_value(json!({
                "session_id": "codex-one", "persona": "ada", "project":"FerroLoop",
                "role":"assistant", "vendor":vendor, "node_id":"ai-lab-0", "hosted":hosted,
                "status":"decommissioning", "restart_policy":"never", "restart_count":0,
                "hydration_dispatched":false, "runtime_spawned":false,
                "created_at_ms":1, "updated_at_ms":2, "decommission_prepared_at_ms":2
            }))
            .unwrap();
            lifecycle::persist_hosted_session(&*state.open_store().unwrap(), &record, "owner")
                .unwrap();
            let pending = queue_fixture(&state, "codex-one");
            let torn = decommission_as(&state, OWNER, key, "teardown");
            assert_eq!(torn.status, expected, "{}", error_text(&torn));
            let after =
                lifecycle::find_hosted_session(&*state.open_store().unwrap(), &["codex-one"])
                    .unwrap()
                    .unwrap();
            if expected == 200 {
                assert_eq!(after.vendor, "muse");
                assert_eq!(after.decommission_prepared_at_ms, Some(2));
                assert!(state.session_queue("codex-one").is_empty());
            } else {
                assert_eq!(after, record);
                assert_eq!(state.session_queue("codex-one"), [pending]);
            }
        }
    }

    #[test]
    fn queue_teardown_publishes_and_removes_fallback_on_the_prepared_native_id() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let mut body = spin_up_body("ada");
        body["vendor"] = json!("muse");
        assert_eq!(spin_up(&state, &body).status, 200);
        install_route(tmp.path(), "ada", muse_route("one", Some("pane")));
        let mut frames = state.subscribe();
        api::stub_prompt_transport(Err("offline".into()));
        let prepared = decommission_as(&state, OWNER, "muse:ada", "prepare");
        assert_eq!(prepared.status, 200);
        let pending = state.session_queue("one");
        assert_eq!(pending.len(), 1);
        assert_eq!(
            pending[0].route.as_deref(),
            Some(&muse_route("one", Some("pane")))
        );
        let event = frames.try_recv().unwrap();
        assert_eq!(event.event, "queue_updated");
        assert_eq!(event.data["session_id"], "one");
        assert_eq!(
            decommission_as(&state, OWNER, "one", "teardown").status,
            200
        );
        assert!(state.session_queue("one").is_empty());
    }

    #[test]
    fn queue_teardown_cannot_follow_a_new_registration_between_phases() {
        for successor in ["one", "two"] {
            let tmp = TempDir::new().unwrap();
            let state = test_hub_state(&tmp);
            let mut body = spin_up_body("ada");
            body["vendor"] = json!("muse");
            assert_eq!(spin_up(&state, &body).status, 200);
            install_route(tmp.path(), "ada", muse_route("one", Some("old")));
            api::stub_prompt_transport(Ok(()));
            assert_eq!(decommission_as(&state, OWNER, "one", "prepare").status, 200);
            install_route(tmp.path(), "ada", muse_route(successor, Some("new")));
            let pending = queue_fixture(&state, "ada");
            let torn = decommission_as(&state, OWNER, "muse:ada", "teardown");
            assert_eq!(torn.status, 409);
            assert_eq!(state.session_queue(successor), [pending]);
            assert_eq!(
                lifecycle::find_route(Some(tmp.path()), Some("ada"), successor),
                Some(muse_route(successor, Some("new")))
            );
        }
    }

    #[test]
    fn queue_teardown_late_prepare_never_publishes_for_another_generation() {
        for (success, respin) in [(true, false), (false, true), (true, true)] {
            let tmp = TempDir::new().unwrap();
            let state = test_hub_state(&tmp);
            assert_eq!(spin_up(&state, &spin_up_body("ada")).status, 200);
            install_route(
                tmp.path(),
                "ada",
                webhook_route(&tmp.path().join("ada.sock")),
            );
            let mut frames = state.subscribe();
            let hub = state.clone();
            api::stub_prompt_transport_with(move || {
                assert!(hub.store_lock.try_lock().is_ok());
                assert_eq!(
                    decommission_as(&hub, OWNER, "claude:ada", "teardown").status,
                    200
                );
                if respin {
                    assert_eq!(spin_up(&hub, &spin_up_body("ada")).status, 200);
                    assert_eq!(
                        decommission_as(&hub, OWNER, "claude:ada", "prepare").status,
                        200
                    );
                }
                if success {
                    Ok(())
                } else {
                    Err("transport closed".into())
                }
            });
            let late = decommission_as(&state, OWNER, "claude:ada", "prepare");
            let mut publications = Vec::new();
            while let Ok(frame) = frames.try_recv() {
                if frame.event == "session.decommission" || frame.event == "queue_updated" {
                    publications.push(frame.event);
                }
            }
            assert_eq!(
                publications.len(),
                if respin { 3 } else { 1 },
                "{publications:?}"
            );
            assert_eq!(state.session_queue("claude:ada").len(), usize::from(respin));
            assert_eq!(late.status, 409);
        }
    }

    #[test]
    fn queue_teardown_same_run_reprepare_supersedes_a_late_failure() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        assert_eq!(spin_up(&state, &spin_up_body("ada")).status, 200);
        install_route(
            tmp.path(),
            "ada",
            webhook_route(&tmp.path().join("ada.sock")),
        );
        let hub = state.clone();
        api::stub_prompt_transport_with(move || {
            api::stub_prompt_transport(Ok(()));
            assert_eq!(
                decommission_as(&hub, OWNER, "claude:ada", "prepare").status,
                200
            );
            Err("transport closed".into())
        });
        let late = decommission_as(&state, OWNER, "claude:ada", "prepare");
        assert_eq!(late.status, 409);
        assert!(state.session_queue("claude:ada").is_empty());
    }

    #[test]
    fn queue_teardown_during_prepare_does_not_requeue_a_late_handshake() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        assert_eq!(spin_up(&state, &spin_up_body("ada")).status, 200);
        install_route(
            tmp.path(),
            "ada",
            webhook_route(&tmp.path().join("ada.sock")),
        );
        let hub = state.clone();
        api::stub_prompt_transport_with(move || {
            assert!(hub.store_lock.try_lock().is_ok());
            let torn = decommission_as(&hub, OWNER, "claude:ada", "teardown");
            assert_eq!(torn.status, 200);
            Err("transport closed".into())
        });
        let prepared = decommission_as(&state, OWNER, "claude:ada", "prepare");
        assert!(state.session_queue("claude:ada").is_empty());
        assert_eq!(prepared.status, 409);
    }

    #[test]
    fn queue_teardown_keeps_a_sole_webhook_persona_resolvable() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        assert_eq!(spin_up(&state, &spin_up_body("ada")).status, 200);
        install_route(
            tmp.path(),
            "ada",
            webhook_route(&tmp.path().join("ada.sock")),
        );
        api::stub_prompt_transport(Ok(()));
        for mode in ["prepare", "teardown"] {
            let response = decommission_as(&state, OWNER, "ada", mode);
            assert_eq!(response.status, 200, "{}", error_text(&response));
            assert_eq!(response.json_value().unwrap()["session_id"], "claude:ada");
        }
    }

    #[test]
    fn queue_teardown_private_webhook_clears_the_sole_sessions_pending_prompts() {
        use fl_core::store::AgentRegistry;

        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        assert_eq!(spin_up(&state, &spin_up_body("ada")).status, 200);
        queue_fixture(&state, "ada");
        install_route(
            tmp.path(),
            "ada",
            webhook_route(&tmp.path().join("ada.sock")),
        );
        let row = queue_fixture(&state, "ada");
        assert_eq!(row.session_id, "webhook-ada");
        let torn = decommission_as(&state, OWNER, "claude:ada", "teardown");
        assert_eq!(torn.status, 200, "{}", error_text(&torn));
        assert!(state.session_queue("webhook-ada").is_empty());
        assert!(state.session_queue("ada").is_empty());
        assert_eq!(torn.json_value().unwrap()["unregistered"], true);
        assert!(lifecycle::find_route(Some(tmp.path()), Some("ada"), "ada").is_none());
        assert_eq!(
            state
                .open_store()
                .unwrap()
                .agent_by_name("ada")
                .unwrap()
                .unwrap()
                .status,
            fl_core::agent::AgentStatus::Retired
        );
        api::stub_prompt_transport_with(|| panic!("torn-down webhook drained"));
        drain_ready_session_queues(&state);
    }

    #[test]
    #[cfg(unix)]
    fn queue_teardown_shared_webhook_refuses_without_cleanup_or_archival() {
        use fl_core::store::AgentRegistry;

        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let worktree = tmp.path().join("wt-ada");
        fs::create_dir_all(&worktree).unwrap();
        fs::write(worktree.join("report.md"), "# report").unwrap();
        let mut body = spin_up_body("ada");
        teardown_body(&mut body, &worktree);
        assert_eq!(spin_up(&state, &body).status, 200);
        seed_artifact(&tmp, &worktree.join("report.md"), "claude:ada");
        install_route(
            tmp.path(),
            "ada",
            webhook_route(&tmp.path().join("ada.sock")),
        );
        // The override points at a table owned outside its private cache.
        let path = tmp.path().join(".cache/agent-bus/routes.json");
        let external = tmp.path().join("shared.json");
        fs::rename(&path, &external).unwrap();
        std::os::unix::fs::symlink(&external, &path).unwrap();
        let before = fs::read(&external).unwrap();
        let pending = queue_fixture(&state, "ada");
        let torn = decommission_as(&state, OWNER, "claude:ada", "teardown");
        assert_eq!(torn.status, 409);
        assert!(error_text(&torn).contains("unregister"));
        assert!(managed_files(&tmp).is_empty());
        assert!(path.is_symlink());
        assert_eq!(fs::read(&external).unwrap(), before);
        assert_eq!(state.session_queue("webhook-ada"), [pending]);
        let store = state.open_store().unwrap();
        assert_eq!(
            store.agent_by_name("ada").unwrap().unwrap().status,
            fl_core::agent::AgentStatus::Active
        );
        assert_eq!(
            lifecycle::find_hosted_session(&*store, &["claude:ada"])
                .unwrap()
                .unwrap()
                .status,
            "running"
        );
    }

    #[test]
    fn queue_teardown_never_adopts_an_exact_native_record_of_a_different_persona() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        register_resident(
            &state,
            "ada",
            fl_core::agent::AgentRole::Assistant,
            "FerroLoop",
        );
        install_route(tmp.path(), "ada", muse_route("one", None));
        api::stub_prompt_transport(Ok(()));
        assert_eq!(decommission_as(&state, OWNER, "one", "prepare").status, 200);
        install_route(tmp.path(), "ada", muse_route("two", None));
        install_route(tmp.path(), "bob", muse_route("one", None));
        let torn = decommission_as(&state, OWNER, "one", "teardown");
        assert_eq!(torn.status, 409);
        let rec = lifecycle::find_hosted_session(&*state.open_store().unwrap(), &["one"])
            .unwrap()
            .unwrap();
        assert_eq!(rec.persona, "ada");
        assert_eq!(rec.status, "decommissioning");
    }

    #[test]
    fn queue_teardown_offline_persona_clears_only_legacy_rows() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        assert_eq!(spin_up(&state, &spin_up_body("one")).status, 200);
        queue_fixture(&state, "claude:one");
        let legacy = queue_fixture(&state, "one");
        assert!(legacy.admitted_as.is_none());
        install_route(tmp.path(), "ada", muse_route("one", None));
        let native = queue_fixture(&state, "ada");
        let target = api::resolve_prompt_target(&state, &Default::default(), "ada");
        state.record_prompt_dispatch(&target, &[], false);
        install_route(tmp.path(), "ada", muse_route("two", None));

        let torn = decommission_as(&state, OWNER, "claude:one", "teardown");
        assert_eq!(torn.status, 200);
        assert!(state.session_queue("claude:one").is_empty());
        assert_eq!(state.session_queue("one"), [native]);
        assert!(state.is_session_busy_from_turns("one", &[]));
    }

    #[test]
    fn queue_teardown_preserves_a_same_vendor_replacement_after_discovery() {
        for (initial, replacement) in [(Some("old"), "new"), (Some("new"), "new"), (None, "new")] {
            let tmp = TempDir::new().unwrap();
            let state = test_hub_state(&tmp);
            let mut body = spin_up_body("ada");
            body["vendor"] = json!("muse");
            assert_eq!(spin_up(&state, &body).status, 200);
            if let Some(id) = initial {
                install_route(tmp.path(), "ada", muse_route(id, Some("old-pane")));
            }
            let home = tmp.path().to_owned();
            let concurrent = state.clone();
            api::BEFORE_TEARDOWN.with(|slot| {
                slot.replace(Some(Box::new(move || {
                    install_route(&home, "ada", muse_route(replacement, Some("new-pane")));
                    queue_fixture(&concurrent, "ada");
                })));
            });
            let torn = decommission_as(&state, OWNER, "muse:ada", "teardown");
            let current = api::resolve_prompt_target(&state, &Default::default(), "ada");
            assert_eq!(
                current.route.as_deref(),
                Some(&muse_route(replacement, Some("new-pane")))
            );
            assert_eq!(state.session_queue(replacement).len(), 1);
            assert_eq!(torn.status, 409);
        }
    }

    #[test]
    fn queue_teardown_preserves_standalone_publication_after_validation() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let mut body = spin_up_body("ada");
        body["vendor"] = json!("muse");
        assert_eq!(spin_up(&state, &body).status, 200);
        install_route(tmp.path(), "ada", muse_route("one", None));
        let pending = queue_fixture(&state, "one");
        let home = tmp.path().to_owned();
        lifecycle::BEFORE_ROUTE_WRITE.with(|slot| {
            slot.replace(Some(Box::new(move || {
                install_route(&home, "ada", muse_route("two", None));
                install_route(&home, "bob", muse_route("three", None));
            })));
        });
        let torn = decommission_as(&state, OWNER, "muse:ada", "teardown");
        let routes = fl_wire::identity::RouteTable::load(Some(
            &tmp.path().join(".cache/agent-bus/routes.json"),
        ));
        assert_eq!(
            routes.get("ada").map(|e| &e.route),
            Some(&muse_route("two", None))
        );
        assert_eq!(
            routes.get("bob").map(|e| &e.route),
            Some(&muse_route("three", None))
        );
        assert_eq!(torn.status, 409);
        assert_eq!(state.session_queue("one"), [pending]);
    }

    #[test]
    fn queue_teardown_rechecks_passive_discovery_after_lock_acquisition() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        install_route(
            tmp.path(),
            "ada",
            VendorRoute::Codex {
                thread_id: "one".into(),
                cwd: None,
            },
        );
        let pending = queue_fixture(&state, "one");
        let path = tmp.path().join(".cache/agent-bus/routes.json");
        let before = fs::read(&path).unwrap();
        let dir = tmp.path().join(".codex");
        lifecycle::BEFORE_ROUTE_WRITE.with(|slot| {
            slot.replace(Some(Box::new(move || {
                fs::create_dir_all(&dir).unwrap();
                fs::write(
                    dir.join("session_index.jsonl"),
                    r#"{"id":"one","persona":"ada","updated_at":"2026-10-29T01:39:41Z"}"#,
                )
                .unwrap();
            })));
        });
        let torn = decommission_as(&state, OWNER, "one", "teardown");
        assert_eq!(torn.status, 409);
        assert!(error_text(&torn).contains("discovery"));
        assert_eq!(state.session_queue("one"), [pending]);
        assert_eq!(fs::read(path).unwrap(), before);
    }

    #[test]
    fn queue_teardown_preserves_wire_publication_after_validation() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        install_route(tmp.path(), "ada", muse_route("one", Some("old-pane")));
        let home = tmp.path().to_owned();
        let concurrent = state.clone();
        lifecycle::BEFORE_ROUTE_WRITE.with(|slot| {
            slot.replace(Some(Box::new(move || {
                install_route(&home, "ada", muse_route("one", Some("new-pane")));
                install_route(&home, "bob", muse_route("three", None));
                queue_fixture(&concurrent, "ada");
            })));
        });
        let torn = decommission_as(&state, OWNER, "one", "teardown");
        let routes = fl_wire::identity::RouteTable::load(Some(
            &tmp.path().join(".cache/agent-bus/routes.json"),
        ));
        assert_eq!(
            routes.get("ada").map(|e| &e.route),
            Some(&muse_route("one", Some("new-pane")))
        );
        assert_eq!(
            routes.get("bob").map(|e| &e.route),
            Some(&muse_route("three", None))
        );
        assert_eq!(state.session_queue("one").len(), 1);
        assert_eq!(torn.status, 409);
    }

    #[test]
    fn queue_teardown_only_clears_rows_admitted_on_the_pinned_registration() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        install_route(tmp.path(), "ada", muse_route("one", Some("old-pane")));
        queue_fixture(&state, "ada");
        let home = tmp.path().to_owned();
        let concurrent = state.clone();
        api::BEFORE_TEARDOWN.with(|slot| {
            slot.replace(Some(Box::new(move || {
                install_route(&home, "ada", muse_route("one", Some("new-pane")));
                queue_fixture(&concurrent, "ada");
                let replacement =
                    api::resolve_prompt_target(&concurrent, &Default::default(), "ada");
                concurrent.record_prompt_dispatch(&replacement, &[], false);
                install_route(&home, "ada", muse_route("one", Some("old-pane")));
            })));
        });
        let torn = decommission_as(&state, OWNER, "one", "teardown");
        assert_eq!(torn.status, 200, "{}", error_text(&torn));
        let pending = state.session_queue("one");
        assert_eq!(pending.len(), 1);
        assert!(state.is_session_busy_from_turns("one", &[]));
        assert_eq!(
            pending[0].route.as_deref(),
            Some(&muse_route("one", Some("new-pane")))
        );
    }

    #[test]
    fn queue_teardown_standalone_keeps_an_unrelated_late_registration() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        install_route(tmp.path(), "ada", muse_route("one", None));
        let home = tmp.path().to_owned();
        lifecycle::BEFORE_ROUTE_WRITE.with(|slot| {
            slot.replace(Some(Box::new(move || {
                install_route(&home, "bob", muse_route("two", None));
            })));
        });
        let torn = decommission_as(&state, OWNER, "one", "teardown");
        assert_eq!(torn.status, 200, "{}", error_text(&torn));
        let routes = fl_wire::identity::RouteTable::load(Some(
            &tmp.path().join(".cache/agent-bus/routes.json"),
        ));
        assert!(routes.get("ada").is_none());
        assert_eq!(
            routes.get("bob").map(|e| &e.route),
            Some(&muse_route("two", None))
        );
    }

    #[test]
    fn queue_teardown_preserves_the_other_vendor_sharing_a_persona() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let mut body = spin_up_body("ada");
        assert_eq!(spin_up(&state, &body).status, 200);
        body["vendor"] = json!("codex");
        assert_eq!(spin_up(&state, &body).status, 200);
        install_route(
            tmp.path(),
            "ada",
            VendorRoute::Codex {
                thread_id: "one".into(),
                cwd: None,
            },
        );
        queue_fixture(&state, "claude:ada");
        let other = queue_fixture(&state, "ada");
        state.mark_session_in_flight_from_turns("one", &[]);
        let torn = decommission_as(&state, OWNER, "claude%3Aada", "teardown");
        assert_eq!(torn.status, 200);
        assert!(state.session_queue("claude:ada").is_empty());
        assert_eq!(state.session_queue("one"), std::slice::from_ref(&other));
        assert_eq!(torn.json_value().unwrap()["unregistered"], false);
        api::stub_prompt_transport_with(|| panic!("survivor was drained"));
        let response = call(
            &state,
            "GET",
            "/api/v1/sessions/ada/queue",
            OWNER,
            &json!({}),
        );
        let read = response.json_value().unwrap();
        assert_eq!(read["session_id"], "one");
        assert_eq!(read["is_busy"], true);
        assert_eq!(read["queue"][0]["id"], other.id);
        // Cleanup still reaches the intended native queue on its own teardown.
        assert_eq!(
            decommission_as(&state, OWNER, "codex:ada", "teardown").status,
            200
        );
        assert!(state.session_queue("one").is_empty());
        assert!(!state.is_session_busy_from_turns("one", &[]));
    }

    #[test]
    fn queue_teardown_refuses_a_storage_slug_collision_before_either_phase() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let mut body = spin_up_body("one");
        body["vendor"] = json!("codex");
        assert_eq!(spin_up(&state, &body).status, 200);
        register_resident(
            &state,
            "ada",
            fl_core::agent::AgentRole::Assistant,
            "FerroLoop",
        );
        install_route(tmp.path(), "ada", muse_pane("codex-one", "%11"));
        let pending = queue_fixture(&state, "ada");
        let records = || lifecycle::list_hosted_sessions(&*state.open_store().unwrap()).unwrap();
        let before = records();
        api::stub_prompt_transport_with(|| panic!("sent before collision check"));
        for mode in ["prepare", "teardown"] {
            assert_eq!(
                decommission_as(&state, OWNER, "codex-one", mode).status,
                409
            );
            assert_eq!(records(), before);
            assert_eq!(
                state.session_queue("codex-one"),
                std::slice::from_ref(&pending)
            );
            assert_eq!(
                lifecycle::find_route(Some(tmp.path()), Some("ada"), "codex-one"),
                Some(muse_pane("codex-one", "%11"))
            );
        }
    }

    #[test]
    fn queue_teardown_unregister_preserves_a_new_vendor_and_the_new_native_owner() {
        let _lock = TMUX_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let _tmux = FakeTmux::install(tmp.path());
        assert_eq!(spin_up(&state, &spin_up_body("ada")).status, 200);
        install_route(
            tmp.path(),
            "ada",
            VendorRoute::Claude {
                session_id: "one".into(),
                pid: 0,
                socket_path: tmp.path().join("ada.sock"),
                key_path: Some(tmp.path().join("ada.key")),
            },
        );
        api::stub_prompt_transport(Ok(()));
        assert_eq!(decommission_as(&state, OWNER, "one", "prepare").status, 200);
        queue_fixture(&state, "ada");
        state.mark_session_in_flight_from_turns("one", &[]);
        // The preparation had no pane. The same key path now names one.
        rewrite_ada_pane(tmp.path(), 11);
        let new_pane = queue_fixture(&state, "ada");
        install_route(tmp.path(), "ada", muse_pane("two", "%12"));
        let replacement = queue_fixture(&state, "ada");
        install_route(tmp.path(), "bob", muse_pane("one", "%13"));
        let bob = queue_fixture(&state, "bob");
        let torn = decommission_as(&state, OWNER, "claude:ada", "teardown");
        assert_eq!(torn.status, 200, "{}", error_text(&torn));
        assert_eq!(state.session_queue("one"), [new_pane, bob]);
        assert_eq!(state.session_queue("two"), [replacement]);
        assert!(!state.is_session_busy_from_turns("one", &[]));
    }

    #[test]
    fn queue_teardown_prepared_native_id_equal_to_protected_persona() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let mut body = spin_up_body("ada");
        body["vendor"] = json!("muse");
        assert_eq!(spin_up(&state, &body).status, 200);
        let legacy = queue_fixture(&state, "ada");
        install_route(tmp.path(), "ada", muse_pane("ada", "%11"));
        api::stub_prompt_transport(Ok(()));
        assert_eq!(decommission_as(&state, OWNER, "ada", "prepare").status, 200);
        queue_fixture(&state, "ada");
        state.mark_session_in_flight_from_turns("ada", &[]);

        install_route(
            tmp.path(),
            "ada",
            VendorRoute::Codex {
                thread_id: "ada".into(),
                cwd: None,
            },
        );
        let replacement = queue_fixture(&state, "ada");
        let torn = decommission_as(&state, OWNER, "muse:ada", "teardown");
        assert_eq!(torn.status, 200, "{}", error_text(&torn));
        assert_eq!(torn.json_value().unwrap()["unregistered"], false);
        assert_eq!(state.session_queue("ada"), [legacy, replacement]);
        assert!(!state.is_session_busy_from_turns("ada", &[]));
    }

    #[test]
    fn queue_teardown_model_requires_current_native_ownership() {
        for owner in [Some("bob"), None, Some("ada")] {
            let tmp = TempDir::new().unwrap();
            let state = test_hub_state(&tmp);
            let mut body = spin_up_body("ada");
            body["vendor"] = json!("muse");
            assert_eq!(spin_up(&state, &body).status, 200);
            install_route(tmp.path(), "ada", muse_pane("one", "%11"));
            api::stub_prompt_transport(Ok(()));
            assert_eq!(decommission_as(&state, OWNER, "one", "prepare").status, 200);
            if owner != Some("ada") {
                fs::write(
                    tmp.path().join(".cache/agent-bus/routes.json"),
                    r#"{"entries":{}}"#,
                )
                .unwrap();
            }
            if owner == Some("bob") {
                install_route(tmp.path(), "bob", muse_pane("one", "%12"));
            }
            state.set_session_model_override(
                "one",
                session_actions::ModelOverride {
                    model: "chosen".into(),
                    thinking_level: None,
                },
            );
            assert_eq!(
                decommission_as(&state, OWNER, "muse:ada", "teardown").status,
                200
            );
            assert_eq!(
                state.session_model_override("one").is_none(),
                owner == Some("ada")
            );
        }
    }

    #[test]
    fn queue_teardown_webhook_does_not_own_another_native_sessions_legacy_key() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        assert_eq!(spin_up(&state, &spin_up_body("one")).status, 200);
        let unresolved = queue_fixture(&state, "one");
        state.mark_session_in_flight_from_turns("one", &[]);
        install_route(tmp.path(), "bob", muse_pane("one", "%12"));
        install_route(
            tmp.path(),
            "one",
            webhook_route(&tmp.path().join("one.sock")),
        );
        queue_fixture(&state, "webhook-one");
        assert_eq!(
            decommission_as(&state, OWNER, "claude:one", "teardown").status,
            200
        );
        assert!(state.session_queue("webhook-one").is_empty());
        assert_eq!(state.session_queue("one"), [unresolved]);
        assert!(state.is_session_busy_from_turns("one", &[]));
    }

    #[test]
    fn queue_teardown_webhook_preserves_native_owner_acquired_at_route_write() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        assert_eq!(spin_up(&state, &spin_up_body("one")).status, 200);
        let legacy = queue_fixture(&state, "one");
        state.mark_session_in_flight_from_turns("one", &[]);
        install_route(
            tmp.path(),
            "one",
            webhook_route(&tmp.path().join("one.sock")),
        );
        queue_fixture(&state, "webhook-one");
        let home = tmp.path().to_owned();
        let concurrent = state.clone();
        lifecycle::BEFORE_ROUTE_WRITE.with(|slot| {
            slot.replace(Some(Box::new(move || {
                install_route(&home, "bob", muse_pane("one", "%12"));
                concurrent.set_session_model_override(
                    "one",
                    session_actions::ModelOverride {
                        model: "bob-model".into(),
                        thinking_level: None,
                    },
                );
            })));
        });
        let torn = decommission_as(&state, OWNER, "claude:one", "teardown");
        assert_eq!(torn.status, 200, "{}", error_text(&torn));
        assert!(state.session_queue("webhook-one").is_empty());
        assert_eq!(state.session_queue("one"), [legacy]);
        assert!(state.is_session_busy_from_turns("one", &[]));
        assert_eq!(
            state.session_model_override("one").unwrap().model,
            "bob-model"
        );
    }

    #[test]
    fn queue_teardown_unregister_retry_cleans_only_the_prepared_registration() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let mut body = spin_up_body("ada");
        body["vendor"] = json!("muse");
        assert_eq!(spin_up(&state, &body).status, 200);
        let path = tmp.path().join(".cache/agent-bus/routes.json");
        install_route(tmp.path(), "ada", muse_pane("one", "%11"));
        api::stub_prompt_transport(Ok(()));
        assert_eq!(decommission_as(&state, OWNER, "one", "prepare").status, 200);
        api::stub_prompt_transport(Ok(()));
        assert_eq!(
            post_prompt(
                &state,
                "one",
                OWNER,
                None,
                &json!({"prompt":"send","send_now":true})
            )["delivered"],
            true
        );
        queue_fixture(&state, "ada");
        install_route(tmp.path(), "ada", muse_pane("one", "%10"));
        let other = queue_fixture(&state, "one");
        install_route(tmp.path(), "ada", muse_pane("one", "%11"));
        let shared = tmp.path().join("shared.json");
        fs::rename(&path, &shared).unwrap();
        std::os::unix::fs::symlink(&shared, &path).unwrap();
        assert_eq!(
            decommission_as(&state, OWNER, "muse:ada", "teardown").status,
            409
        );
        fs::write(&shared, r#"{"entries":{}}"#).unwrap();
        let torn = decommission_as(&state, OWNER, "muse:ada", "teardown");
        assert_eq!(torn.status, 200, "{}", error_text(&torn));
        assert_eq!(state.session_queue("one"), [other]);
        assert!(!state.is_session_busy_from_turns("one", &[]));
    }

    #[test]
    fn queue_claude_admission_rechecks_the_pane_around_transport() {
        let _lock = TMUX_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for queued in [false, true] {
            for timing in ["lookup", "handoff", "waiting"] {
                if timing == "waiting" && !queued {
                    continue;
                }
                let tmp = TempDir::new().unwrap();
                let state = test_hub_state(&tmp);
                let _tmux = FakeTmux::install(tmp.path());
                let _listener = install_claude_tmux_route(tmp.path(), "ada");
                let row = queued.then(|| queue_fixture(&state, "ada"));
                let home = tmp.path().to_owned();
                let replace = move || rewrite_ada_pane(&home, 13);
                if timing == "handoff" {
                    api::stub_prompt_transport_with(move || {
                        replace();
                        Ok(())
                    });
                } else {
                    if timing == "lookup" {
                        api::before_prompt_lookup(replace);
                    } else {
                        replace();
                    }
                    api::stub_prompt_transport_with(|| panic!("sent to a different pane"));
                }
                let receipt = if let Some(row) = row {
                    let url = format!("/api/v1/sessions/ada/queue/{}/send-now", row.id);
                    call(&state, "POST", &url, OWNER, &json!({}))
                        .json_value()
                        .unwrap()
                } else {
                    post_prompt(&state, "ada", OWNER, None, &json!({"prompt":"go"}))
                };
                let uncertain = timing == "handoff";
                assert_eq!(
                    receipt["delivery_stage"],
                    if uncertain { "unconfirmed" } else { "refused" }
                );
                assert_eq!(
                    recovery_items(&state).len(),
                    usize::from(queued || uncertain)
                );
                assert_eq!(
                    state.is_session_busy_from_turns("cs-ada", &[]),
                    uncertain && !queued
                );
                if queued {
                    let row = state.session_queue("cs-ada").remove(0);
                    assert_eq!(
                        row.delivery_state,
                        if uncertain {
                            QueuedDeliveryState::Unconfirmed
                        } else {
                            QueuedDeliveryState::Refused
                        }
                    );
                }
            }
        }
    }

    fn rewrite_ada_pane(home: &std::path::Path, pane: u32) {
        fs::write(
            home.join("ada.key"),
            json!({"peerToken":"tok-hub","tmux":format!("Ada:@12.%{pane}")}).to_string(),
        )
        .unwrap();
    }

    #[test]
    fn queue_claude_prepare_checks_the_pane_before_dispatch() {
        let _lock = TMUX_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let _tmux = FakeTmux::install(tmp.path());
        assert_eq!(spin_up(&state, &spin_up_body("ada")).status, 200);
        let _listener = install_claude_tmux_route(tmp.path(), "ada");
        let routes = lifecycle::RouteFiles::load(Some(tmp.path())).merged();
        let store = state.open_store().unwrap();
        let target = lifecycle::SessionTarget::resolve(&*store, "claude:ada", None).unwrap();
        let prepared = lifecycle::prepare_decommission_pinned(
            &*store,
            &target,
            &routes,
            None,
            "owner",
            lifecycle::Caller::Owner,
        )
        .unwrap();
        drop(store);
        rewrite_ada_pane(tmp.path(), 13);
        api::stub_prompt_transport_with(|| panic!("dispatched stale preparation"));
        let env = lifecycle::LifecycleEnv {
            home_override: Some(tmp.path()),
            spawn_runtime: false,
        };
        assert!(!prepared.dispatch(&env, "owner"));
    }

    #[test]
    fn queue_claude_prepare_checks_the_pane_before_publication() {
        let _lock = TMUX_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for delivered in [true, false] {
            let tmp = TempDir::new().unwrap();
            let state = test_hub_state(&tmp);
            let _tmux = FakeTmux::install(tmp.path());
            assert_eq!(spin_up(&state, &spin_up_body("ada")).status, 200);
            let _listener = install_claude_tmux_route(tmp.path(), "ada");
            let home = tmp.path().to_owned();
            api::stub_prompt_transport_with(move || {
                rewrite_ada_pane(&home, 13);
                if delivered {
                    Ok(())
                } else {
                    Err("offline".into())
                }
            });
            let mut events = state.subscribe();
            assert_eq!(
                decommission_as(&state, OWNER, "cs-ada", "prepare").status,
                409
            );
            assert!(state.session_queue("cs-ada").is_empty());
            assert!(events.try_recv().is_err());
        }
    }

    #[test]
    fn queue_claude_fallback_cannot_follow_a_changed_or_new_pane() {
        let _lock = TMUX_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        for missing in [false, true] {
            let tmp = TempDir::new().unwrap();
            let state = test_hub_state(&tmp);
            let _tmux = FakeTmux::install(tmp.path());
            assert_eq!(spin_up(&state, &spin_up_body("ada")).status, 200);
            let _listener = install_claude_tmux_route(tmp.path(), "ada");
            if missing {
                fs::write(tmp.path().join("ada.key"), "{}").unwrap();
            }
            api::stub_prompt_transport(Err("offline".into()));
            assert_eq!(
                decommission_as(&state, OWNER, "cs-ada", "prepare").status,
                200
            );
            rewrite_ada_pane(tmp.path(), 13);
            api::stub_prompt_transport_with(|| panic!("sent a stale fallback"));
            drain_ready_session_queues(&state);
            assert_eq!(
                state.session_queue("cs-ada")[0].delivery_state,
                QueuedDeliveryState::Refused
            );
            assert_eq!(
                decommission_as(&state, OWNER, "cs-ada", "teardown").status,
                409
            );
        }
    }

    #[test]
    fn queue_teardown_rechecks_claude_pane_at_route_write_and_carries_it_through_cleanup() {
        let _lock = TMUX_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let _tmux = FakeTmux::install(tmp.path());
        assert_eq!(spin_up(&state, &spin_up_body("ada")).status, 200);
        let _listener = install_claude_tmux_route(tmp.path(), "ada");
        api::stub_prompt_transport(Ok(()));
        assert_eq!(
            decommission_as(&state, OWNER, "cs-ada", "prepare").status,
            200
        );
        queue_fixture(&state, "ada");
        state.mark_session_in_flight_from_turns("cs-ada", &[]);
        let home = tmp.path().to_owned();
        let concurrent = state.clone();
        lifecycle::BEFORE_ROUTE_WRITE.with(|slot| {
            slot.replace(Some(Box::new(move || {
                rewrite_ada_pane(&home, 13);
                queue_fixture(&concurrent, "ada");
                concurrent.mark_session_in_flight_from_turns("cs-ada", &[]);
            })));
        });
        assert_eq!(
            decommission_as(&state, OWNER, "cs-ada", "teardown").status,
            409
        );
        let replacement = state.session_queue("cs-ada")[1].clone();
        rewrite_ada_pane(tmp.path(), 12);
        assert_eq!(
            decommission_as(&state, OWNER, "cs-ada", "teardown").status,
            200
        );
        assert_eq!(state.session_queue("cs-ada"), [replacement]);
        assert!(state.is_session_busy_from_turns("cs-ada", &[]));
        let queues = state.prompt_queues.lock().unwrap();
        let accepted = &queues.in_flight.values().next().unwrap().accepted;
        assert_eq!(accepted.len(), 1);
        assert_eq!(
            accepted[0].registration.as_ref().unwrap().1.pane.as_deref(),
            Some("%13")
        );
    }

    #[test]
    fn queue_decommission_fallback_rechecks_after_claim_before_transport() {
        for reprepare in [false, true] {
            let tmp = TempDir::new().unwrap();
            let state = test_hub_state(&tmp);
            let mut body = spin_up_body("ada");
            body["vendor"] = json!("muse");
            assert_eq!(spin_up(&state, &body).status, 200);
            install_route(tmp.path(), "ada", muse_pane("one", "%11"));
            api::stub_prompt_transport(Err("offline".into()));
            assert_eq!(decommission_as(&state, OWNER, "one", "prepare").status, 200);
            let hub = state.clone();
            if reprepare {
                api::before_prompt_lookup(move || {
                    api::stub_prompt_transport(Ok(()));
                    assert_eq!(decommission_as(&hub, OWNER, "one", "prepare").status, 200);
                    api::stub_prompt_transport_with(|| panic!("sent superseded preparation"));
                });
            } else {
                api::stub_prompt_transport_with(move || {
                    assert!(hub.store_lock.try_lock().is_ok());
                    Ok(())
                });
            }
            drain_ready_session_queues(&state);
            assert_eq!(state.session_queue("one").len(), usize::from(reprepare));
            assert_eq!(state.is_session_busy_from_turns("one", &[]), !reprepare);
        }
    }

    #[test]
    fn queue_decommission_fallback_refuses_a_new_preparation_or_run() {
        for change in ["reprepare", "respin", "reassign"] {
            let tmp = TempDir::new().unwrap();
            let state = test_hub_state(&tmp);
            let mut body = spin_up_body("ada");
            body["vendor"] = json!("muse");
            assert_eq!(spin_up(&state, &body).status, 200);
            install_route(tmp.path(), "ada", muse_pane("one", "%11"));
            api::stub_prompt_transport(Err("offline".into()));
            assert_eq!(decommission_as(&state, OWNER, "one", "prepare").status, 200);
            let stale = state.session_queue("one").remove(0);
            if change == "reassign" {
                install_route(tmp.path(), "ada", muse_pane("two", "%12"));
                install_route(tmp.path(), "bob", muse_pane("one", "%11"));
            } else if change == "respin" {
                api::stub_prompt_transport(Ok(()));
                assert_eq!(spin_up(&state, &body).status, 200);
            } else {
                api::stub_prompt_transport(Ok(()));
                let prepared = decommission_as(&state, OWNER, "one", "prepare");
                assert_eq!(prepared.json_value().unwrap()["handshake_dispatched"], true);
            }
            api::stub_prompt_transport_with(|| panic!("dispatched stale handshake"));
            if change == "respin" {
                let url = format!("/api/v1/sessions/one/queue/{}/send-now", stale.id);
                let receipt = call(&state, "POST", &url, OWNER, &json!({}))
                    .json_value()
                    .unwrap();
                assert_eq!(receipt["delivered"], false);
            }
            drain_ready_session_queues(&state);
            let row = state.session_queue("one").remove(0);
            assert_eq!(row.delivery_state, QueuedDeliveryState::Refused);
            assert!(row.retained_as_draft);
            drain_ready_session_queues(&state);
            assert_eq!(state.session_queue("one"), [row]);
        }
    }

    #[test]
    fn queue_teardown_native_id_does_not_remove_a_matching_qualified_alias() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        install_route(tmp.path(), "ada", muse_route("codex-one", None));
        install_route(
            tmp.path(),
            "bob",
            VendorRoute::Codex {
                thread_id: "one".into(),
                cwd: None,
            },
        );
        let other = queue_fixture(&state, "bob");
        queue_fixture(&state, "ada");
        let torn = decommission_as(&state, OWNER, "codex-one", "teardown");
        assert_eq!(torn.status, 200);
        assert!(state.session_queue("codex-one").is_empty());
        // Once Ada's native route is gone the same spelling is a Codex alias.
        let routes = lifecycle::RouteFiles::load(Some(tmp.path())).merged();
        assert!(routes.get("ada").is_none());
        let alias = api::resolve_prompt_target(&state, &Default::default(), "codex-one");
        assert_eq!(alias.persona.as_deref(), Some("bob"));
        assert_eq!(alias.canonical, "one");
        let repeat = decommission_as(&state, OWNER, "codex-one", "teardown");
        assert!(
            repeat.status == 409
                || (repeat.status == 200
                    && repeat.json_value().unwrap()["session_id"] == "codex-one")
        );
        assert_eq!(state.session_queue("one"), [other]);
        let target = api::resolve_prompt_target(&state, &Default::default(), "bob");
        assert_eq!(target.canonical, "one");
    }

    #[test]
    fn queue_teardown_stale_hosted_id_preserves_reassigned_persona() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        assert_eq!(spin_up(&state, &spin_up_body("ada")).status, 200);
        queue_fixture(&state, "claude:ada");
        install_route(tmp.path(), "ada", muse_route("two", None));
        let other = queue_fixture(&state, "ada");
        state.mark_session_in_flight_from_turns("two", &[]);
        let torn = decommission_as(&state, OWNER, "claude:ada", "teardown");
        assert_eq!(torn.status, 200);
        assert!(state.session_queue("claude:ada").is_empty());
        assert_eq!(state.session_queue("two"), [other]);
        let target = api::resolve_prompt_target(&state, &Default::default(), "ada");
        assert_eq!(target.canonical, "two");
        assert!(state.is_session_busy_from_turns("two", &[]));
    }

    #[test]
    fn queue_direct_claim_rechecks_aliases_after_an_unconfirmed_drain() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        install_route(tmp.path(), "ada", muse_route("one", None));
        let target = api::resolve_prompt_target(&state, &Default::default(), "one");
        // Pause the direct request after discovery. A concurrent enqueue and
        // drain finish before the request can take the claim lock.
        let other = state.clone();
        let row = std::thread::spawn(move || {
            let row = queue_fixture(&other, "muse-one");
            api::stub_prompt_transport(Err("lost receipt".into()));
            drain_ready_session_queues(&other);
            row
        })
        .join()
        .unwrap();
        assert!(state.claim_direct_prompt(&target, false).unwrap().is_none());
        let snapshot = state.queue_snapshot(&target);
        assert!(snapshot.unconfirmed);
        assert_eq!(snapshot.queue[0].id, row.id);
        assert_eq!(
            snapshot.queue[0].delivery_state,
            QueuedDeliveryState::Unconfirmed
        );
        let path = format!("/api/v1/sessions/one/queue/{}", row.id);
        assert_eq!(call(&state, "DELETE", &path, OWNER, &json!({})).status, 200);
        // Markers can also arrive under a spelling absent at discovery.
        state.record_prompt_dispatch(&PromptTarget::unresolved("aDA"), &[], true);
        assert!(state.claim_direct_prompt(&target, false).unwrap().is_none());
        assert!(state.queue_snapshot(&target).unconfirmed);
    }

    #[test]
    fn queue_canonical_clear_drops_legacy_and_bound_aliases_but_keeps_evidence() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        queue_fixture(&state, "Ada");
        queue_fixture(&state, "muse-one");
        install_route(tmp.path(), "ada", muse_route("one", None));
        let uncertain = queue_fixture(&state, "one");
        let path = format!("/api/v1/sessions/one/queue/{}/send-now", uncertain.id);
        api::stub_prompt_transport(Err("lost receipt".into()));
        assert_eq!(call(&state, "POST", &path, OWNER, &json!({})).status, 200);
        queue_fixture(&state, "aDA");
        queue_fixture(&state, "muse-one");
        state.record_prompt_dispatch(&PromptTarget::unresolved("one"), &[], true);
        state.mark_session_in_flight_from_turns("ADA", &[]);
        state.clear_session_prompt_queue("one");
        let target = api::resolve_prompt_target(&state, &Default::default(), "ada");
        let snapshot = state.queue_snapshot(&target);
        assert_eq!(snapshot.queue.len(), 1);
        assert_eq!(snapshot.queue[0].id, uncertain.id);
        assert_eq!(
            snapshot.queue[0].delivery_state,
            QueuedDeliveryState::Unconfirmed
        );
        assert!(state.is_session_busy_from_turns("one", &[]));
        assert!(!state.is_session_busy_from_turns("ADA", &[]));
        assert!(state.queued_session_keys().is_empty());
    }

    #[test]
    fn queue_session_clear_drops_mixed_case_pending_work_without_crossing_native_ids() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        queue_fixture(&state, "Ada");
        let socket = tmp.path().join("ada.sock");
        install_route(tmp.path(), "ada", webhook_route(&socket));
        queue_fixture(&state, "aDA");
        install_route(tmp.path(), "bob", muse_route("ada", None));
        let other = queue_fixture(&state, "ada");
        let lines = collect_webhook_lines(socket, 1);
        let cleared = call(
            &state,
            "POST",
            "/api/v1/sessions/webhook-ada/clear",
            OWNER,
            &json!({"mode":"clear"}),
        );
        assert_eq!(cleared.status, 200);
        lines.join().unwrap();
        assert_eq!(state.session_queue("ada"), [other]);
        assert_eq!(state.queued_session_keys(), ["ada"]);
    }

    #[test]
    fn queue_bare_vendor_prefix_cannot_select_a_provisional_route() {
        let grok = VendorRoute::Grok {
            session_id: String::new(),
            cwd: None,
            tmux_target: Some("pane".into()),
            tmux_pane: None,
        };
        for (key, route) in [("muse-", muse_route("", Some("pane"))), ("grok-", grok)] {
            let tmp = TempDir::new().unwrap();
            let state = test_hub_state(&tmp);
            install_route(tmp.path(), "ada", route);
            api::stub_prompt_transport(Ok(()));
            let receipt = post_prompt(&state, key, OWNER, None, &json!({"prompt":"hello"}));
            assert_eq!(receipt["delivery_stage"], "refused", "{key}");
            assert_eq!(receipt["session_id"], key);
            let row = queue_fixture(&state, key);
            let path = format!("/api/v1/sessions/ada/queue/{}/send-now", row.id);
            assert_eq!(call(&state, "POST", &path, OWNER, &json!({})).status, 404);
            assert_eq!(state.session_queue(key), [row]);
        }
    }

    #[test]
    fn queue_ambiguous_persona_and_vendor_prefix_never_choose_a_route() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        install_route(tmp.path(), "ada", muse_route("one", None));
        install_route(tmp.path(), "muse-one", muse_route("two", None));
        api::stub_prompt_transport(Ok(()));
        let receipt = post_prompt(&state, "muse-one", OWNER, None, &json!({"prompt":"hello"}));
        assert_eq!(receipt["delivery_stage"], "refused");
        assert_eq!(receipt["delivered"], false);
    }

    #[test]
    fn queue_claude_transcript_rechecks_pane_after_selection() {
        let _lock = TMUX_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let _tmux = FakeTmux::install(tmp.path());
        let _listener = install_claude_tmux_route(tmp.path(), "ada");
        state.mark_session_in_flight_from_turns("cs-ada", &[]);
        let project = tmp.path().join(".claude/projects/p");
        fs::create_dir_all(&project).unwrap();
        let path = project.join("cs-ada.jsonl");
        fs::write(&path, "").unwrap();
        let home = tmp.path().to_owned();
        api::BEFORE_TRANSCRIPT_READ.with(|slot| {
            slot.replace(Some(Box::new(move || {
                rewrite_ada_pane(&home, 13);
                fs::write(path, r#"{"role":"assistant","content":"done"}"#).unwrap();
            })));
        });
        let transcript = || {
            call(
                &state,
                "GET",
                "/api/v1/sessions/ada/transcript",
                OWNER,
                &json!({}),
            )
            .json_value()
            .unwrap()
        };
        let read = transcript();
        assert_eq!(read["turns"][0]["content"], "done");
        assert_eq!(read["is_busy"], true);
        assert!(state.is_session_busy_from_turns("cs-ada", &[]));
        rewrite_ada_pane(tmp.path(), 12);
        assert_eq!(transcript()["is_busy"], false);
    }

    #[test]
    fn queue_accepted_baselines_follow_only_the_observed_registration() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let idle: TranscriptTurn =
            serde_json::from_value(json!({"index":0,"role":"assistant","content":"done"})).unwrap();
        let turns = std::slice::from_ref(&idle);
        let select = |pane| {
            install_route(tmp.path(), "ada", muse_pane("one", pane));
            api::resolve_prompt_target(&state, &Default::default(), "ada")
        };
        let first = select("%11");
        state.record_prompt_dispatch(&first, &[], false);
        let next = select("%12");
        state.record_prompt_dispatch(&next, &[], false);
        state.record_prompt_dispatch(&next, turns, false);
        let count = || {
            state
                .prompt_queues
                .lock()
                .unwrap()
                .in_flight
                .values()
                .next()
                .unwrap()
                .accepted
                .len()
        };
        assert_eq!(count(), 2);
        assert!(state.prompt_busy(&next, turns));
        assert_eq!(count(), 2);
        assert!(state.prompt_busy(&next, &[idle.clone(), idle.clone()]));
        assert_eq!(count(), 1);
        assert!(!state.prompt_busy(&select("%11"), turns));
    }

    #[test]
    fn queue_alias_markers_expire_together_but_uncertain_sends_stay_held() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        install_route(tmp.path(), "ada", muse_route("native", None));
        let row = queue_fixture(&state, "native");
        state.mark_session_in_flight_from_turns("ada", &[]);
        state.mark_session_in_flight_from_turns("muse-native", &[]);
        state.record_prompt_dispatch(&PromptTarget::unresolved("Ada"), &[], true);
        for marker in state.prompt_queues.lock().unwrap().in_flight.values_mut() {
            for accepted in &mut marker.accepted {
                accepted.dispatched_at_ms = 0;
            }
        }
        api::stub_prompt_transport(Ok(()));
        let read = call(
            &state,
            "GET",
            "/api/v1/sessions/native/queue",
            OWNER,
            &json!({}),
        )
        .json_value()
        .unwrap();
        assert_eq!(read["is_busy"], true);
        assert_eq!(read["in_flight_unconfirmed"], true);
        assert_eq!(state.session_queue("native"), [row]);
        assert_eq!(state.prompt_queues.lock().unwrap().in_flight.len(), 1);
        state.clear_session_in_flight("Ada");
        drain_ready_session_queues(&state);
        assert!(state.session_queue("native").is_empty());
    }

    #[test]
    fn queue_alias_transcript_and_context_follow_the_native_id() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        install_route(tmp.path(), "ada", muse_route("native", None));
        let dir = tmp.path().join(".local/share/muse/sessions/native");
        fs::create_dir_all(&dir).unwrap();
        let turns = r#"{"role":"assistant","content":"done"}
{"payload":{"event":{"kind":"model_completed","usage":{"input_tokens":42}}}}"#;
        fs::write(dir.join("session.jsonl"), turns).unwrap();
        for key in ["native", "Ada", "muse-native"] {
            state.mark_session_in_flight_from_turns("ada", &[]);
            let url = format!("/api/v1/sessions/{key}/transcript");
            let read = call(&state, "GET", &url, OWNER, &json!({}))
                .json_value()
                .unwrap();
            assert_eq!(read["turns"][0]["content"], "done", "{key}");
            assert_eq!(read["context_usage"]["used_tokens"], 42, "{key}");
            assert_eq!(read["is_busy"], false);
        }
        assert!(!state.is_session_busy_from_turns("ada", &[]));
        // The native ID now also names the other session's persona. Its
        // transcript and context must remain empty, even via its own alias.
        install_route(tmp.path(), "bob", muse_route("ada", None));
        for key in ["ada", "Bob", "muse-ada"] {
            let url = format!("/api/v1/sessions/{key}/transcript");
            let read = call(&state, "GET", &url, OWNER, &json!({}))
                .json_value()
                .unwrap();
            assert_eq!(read["turns"], json!([]), "{key}");
            assert!(read["context_usage"].is_null(), "{key}");
            assert_eq!(read["is_busy"], false, "{key}");
        }
        queue_fixture(&state, "ada");
        api::stub_prompt_transport(Ok(()));
        drain_ready_session_queues(&state);
        assert!(state.session_queue("ada").is_empty());

        // The other persona is busy, but the exact native transcript is idle.
        state.clear_session_in_flight("ada");
        fs::write(
            dir.join("session.jsonl"),
            r#"{"role":"user","content":"busy"}"#,
        )
        .unwrap();
        let second = tmp.path().join(".local/share/muse/sessions/ada");
        fs::create_dir_all(&second).unwrap();
        fs::write(
            second.join("session.jsonl"),
            turns.replace("done", "second").replace("42", "73"),
        )
        .unwrap();
        for key in ["ada", "Bob", "muse-ada"] {
            let url = format!("/api/v1/sessions/{key}/transcript");
            let read = call(&state, "GET", &url, OWNER, &json!({}))
                .json_value()
                .unwrap();
            assert_eq!(read["turns"][0]["content"], "second", "{key}");
            assert_eq!(read["context_usage"]["used_tokens"], 73, "{key}");
            assert_eq!(read["is_busy"], false, "{key}");
        }
        let pending = queue_fixture(&state, "ada");
        let busy = queue_fixture(&state, "native");
        let mut events = state.subscribe();
        api::stub_prompt_transport(Ok(()));
        drain_ready_session_queues(&state);
        let sent = events.try_recv().unwrap();
        assert_eq!(sent.event, "prompt_sent");
        assert_eq!(sent.data["prompt_id"], pending.id);
        assert_eq!(sent.data["session_id"], "ada");
        assert_eq!(state.session_queue("native"), [busy]);
    }

    #[test]
    fn queue_direct_unwind_or_lost_receipt_survives_send_now() {
        for unwind in [true, false] {
            let tmp = TempDir::new().unwrap();
            let state = test_hub_state(&tmp);
            install_route(tmp.path(), "ada", muse_route("native", None));
            let send = || {
                post_prompt(
                    &state,
                    "ada",
                    OWNER,
                    None,
                    &json!({"prompt":"direct","send_now":true}),
                )
            };
            if unwind {
                api::stub_prompt_transport_with(|| panic!("interrupted transport"));
                assert!(std::panic::catch_unwind(std::panic::AssertUnwindSafe(send)).is_err());
            } else {
                api::stub_prompt_transport(Err("lost receipt".into()));
                assert_eq!(send()["delivery_stage"], "unconfirmed");
            }
            let target = api::resolve_prompt_target(&state, &Default::default(), "native");
            assert!(state.queue_snapshot(&target).unconfirmed);
            api::stub_prompt_transport(Ok(()));
            let accepted = send();
            assert_eq!(accepted["delivered"], true);
            assert_eq!(accepted["in_flight_unconfirmed"], true);
            let later =
                serde_json::from_value(json!({"index":1,"role":"assistant","content":"done"}))
                    .unwrap();
            assert!(state.is_session_busy_from_turns("native", &[later]));
            state.clear_session_in_flight("native");
            assert!(!state.is_session_busy_from_turns("native", &[]));
        }
    }

    #[test]
    fn queue_invalid_attachment_leaves_ready_work_and_files_untouched() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        install_route(tmp.path(), "ada", muse_route("native", None));
        let pending = queue_fixture(&state, "native");
        let mut events = state.subscribe();
        api::stub_prompt_transport(Ok(()));
        let invalid = call(
            &state,
            "POST",
            "/api/v1/sessions/ada/prompt",
            OWNER,
            &json!({"attachments":[
                {"name":"valid.txt","data_base64":"YQ=="},
                {"name":"invalid.txt","data_base64":"!"}
            ]}),
        );
        assert_eq!(invalid.status, 400);
        assert_eq!(state.session_queue("native"), [pending]);
        assert!(events.try_recv().is_err());
        assert!(!tmp.path().join("attachments").exists());
    }

    #[test]
    fn queue_conflicting_send_now_does_not_persist_attachments() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let target = PromptTarget::unresolved("native");
        let _active = state.claim_direct_prompt(&target, true).unwrap().unwrap();
        let response = call(
            &state,
            "POST",
            "/api/v1/sessions/native/prompt",
            OWNER,
            &json!({"send_now":true, "attachments":[{"name":"draft.txt","data_base64":"YQ=="}]}),
        );
        assert_eq!(response.status, 409);
        assert!(!tmp.path().join("attachments").exists());
        drop(_active);
        let invalid = call(
            &state,
            "POST",
            "/api/v1/sessions/native/prompt",
            OWNER,
            &json!({"send_now":true, "attachments":[{"name":"draft.txt","data_base64":"!"}]}),
        );
        assert_eq!(invalid.status, 400);
        assert!(!state.is_session_busy_from_turns("native", &[]));
        assert!(state.claim_direct_prompt(&target, true).is_ok());
    }

    #[test]
    fn queue_same_native_id_replacement_refuses_direct_manual_and_automatic_sends() {
        for mode in ["direct", "manual", "automatic", "late"] {
            let tmp = TempDir::new().unwrap();
            let state = test_hub_state(&tmp);
            let home = tmp.path().to_owned();
            let replace =
                move || install_route(&home, "ada", muse_route("native", Some("new-pane")));
            if mode != "late" {
                install_route(tmp.path(), "ada", muse_route("native", Some("old-pane")));
            }
            api::stub_prompt_transport_with(|| panic!("no transport on a replacement"));
            if mode == "direct" {
                api::before_prompt_lookup(replace);
                let receipt = post_prompt(&state, "ada", OWNER, None, &json!({"prompt":"direct"}));
                assert_eq!(receipt["delivery_stage"], "refused");
                continue;
            }
            state.mark_session_in_flight_from_turns("native", &[]);
            let queued = post_prompt(&state, "native", OWNER, None, &json!({"prompt":"queued"}));
            assert_eq!(queued["queued"], true);
            assert!(!queued.to_string().contains("old-pane"));
            state.clear_session_in_flight("native");
            replace();
            if mode == "manual" {
                let path = format!(
                    "/api/v1/sessions/ada/queue/{}/send-now",
                    queued["prompt_id"].as_str().unwrap()
                );
                let receipt = call(&state, "POST", &path, OWNER, &json!({}))
                    .json_value()
                    .unwrap();
                assert_eq!(receipt["delivery_stage"], "refused");
            } else {
                drain_ready_session_queues(&state);
            }
            let draft = &state.session_queue("native")[0];
            assert_eq!(draft.delivery_state, QueuedDeliveryState::Refused);
            assert!(draft.retained_as_draft);
        }
    }

    #[test]
    fn queue_vendor_acceptance_is_distinct_from_transport_acceptance() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        install_route(
            tmp.path(),
            "ada",
            fl_wire::identity::VendorRoute::Codex {
                thread_id: "thread-fixture".into(),
                cwd: None,
            },
        );
        let mut frames = state.subscribe();
        api::stub_prompt_transport(Ok(()));
        let direct = post_prompt(
            &state,
            "ada",
            OWNER,
            None,
            &json!({"prompt":"direct","send_now":true}),
        );
        assert_eq!(direct["delivery_stage"], "vendor_queued", "{direct}");
        assert_eq!(direct["delivered"], true);
        assert_eq!(frames.try_recv().unwrap().data, direct);
    }

    #[test]
    fn queue_unconfirmed_receipts_prevent_replay_until_dismissed() {
        for automatic in [true, false] {
            let tmp = TempDir::new().unwrap();
            let state = test_hub_state(&tmp);
            install_route(tmp.path(), "ada", muse_route("ada", None));
            let (item, _) = state.enqueue_session_prompt(
                "ada",
                None,
                "keep".into(),
                "keep".into(),
                "display".into(),
                vec![],
            );
            let mut frames = state.subscribe();
            let url = format!("/api/v1/sessions/ada/queue/{}", item.id);
            api::stub_prompt_transport(Err("write interrupted".into()));
            if automatic {
                drain_ready_session_queues(&state);
            } else {
                let response = call(
                    &state,
                    "POST",
                    &format!("{url}/send-now"),
                    OWNER,
                    &json!({}),
                );
                let receipt = response.json_value().unwrap();
                assert_eq!(receipt["delivered"], false);
                assert_eq!(receipt["delivery_stage"], "unconfirmed");
                assert_eq!(receipt["queue"][0]["delivery_state"], "unconfirmed");
            }
            let frame = frames.try_recv().unwrap();
            assert_eq!(frame.event, "queue_updated");
            assert_eq!(frame.data["delivery_stage"], "unconfirmed");
            assert_eq!(frame.data["in_flight_unconfirmed"], true);
            assert_eq!(
                frame.data["queue"][0]["delivery_error"],
                "write interrupted"
            );
            assert_eq!(
                call(
                    &state,
                    "POST",
                    &format!("{url}/send-now"),
                    OWNER,
                    &json!({})
                )
                .status,
                409
            );
            drain_ready_session_queues(&state);
            assert!(frames.try_recv().is_err());
            assert_eq!(call(&state, "DELETE", &url, OWNER, &json!({})).status, 200);

            api::stub_prompt_transport(Err("lost receipt".into()));
            let direct = post_prompt(&state, "ada", OWNER, None, &json!({"prompt":"direct"}));
            assert_eq!(direct["delivery_stage"], "unconfirmed");
            assert_eq!(direct["delivered"], false);
            assert_eq!(direct["queued"], false);
            while let Ok(frame) = frames.try_recv() {
                assert_ne!(frame.event, "prompt_sent");
            }
        }
    }

    #[test]
    fn operator_prompt_queue_send_now_cancel_and_auto_drain_lifecycle() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);

        // Create a mock Antigravity session transcript for `ferris` (`conv-ferris-1`)
        let conv_id = "conv-ferris-1";
        let logs_dir = tmp
            .path()
            .join(".gemini")
            .join("antigravity-cli")
            .join("brain")
            .join(conv_id)
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs_dir).unwrap();
        let transcript_path = logs_dir.join("transcript.jsonl");

        // Start with a busy transcript (ends with a USER_INPUT turn)
        let turn0 = json!({
            "step_index": 0,
            "type": "USER_INPUT",
            "content": "You will take the name of Ferris. Run cargo test.",
            "created_at": "2026-10-27T16:00:00Z"
        })
        .to_string();
        fs::write(&transcript_path, format!("{turn0}\n")).unwrap();

        install_route(
            tmp.path(),
            "ferris",
            fl_wire::identity::VendorRoute::Agy {
                conversation_id: conv_id.into(),
                ls_pid: None,
                ls_address: None,
                csrf_token: None,
                agentapi_exe: None,
            },
        );

        // 1. Sending a prompt with send_now=false when session is busy queues it
        let q1_resp = handle_http_request(
            &state,
            &HttpRequest::new("POST", "/api/v1/sessions/ferris/prompt")
                .with_header("Authorization", "Bearer owner-tok-secret")
                .with_json_body(&json!({
                    "prompt": "First queued prompt",
                    "send_now": false
                })),
        );
        assert_eq!(q1_resp.status, 200);
        let q1_json = q1_resp.json_value().unwrap();
        assert_eq!(q1_json["status"], "queued");
        assert_eq!(q1_json["queued"], true);
        assert_eq!(q1_json["is_busy"], true);
        let qp1_id = q1_json["queued_prompt"]["id"].as_str().unwrap().to_string();
        assert_eq!(q1_json["queue"].as_array().unwrap().len(), 1);

        // 2. Enqueue two more prompts (qp2 and qp3)
        let q2_resp = handle_http_request(
            &state,
            &HttpRequest::new("POST", "/api/v1/sessions/ferris/prompt")
                .with_header("Authorization", "Bearer owner-tok-secret")
                .with_json_body(&json!({
                    "prompt": "Second queued prompt"
                })),
        );
        let qp2_id = q2_resp.json_value().unwrap()["queued_prompt"]["id"]
            .as_str()
            .unwrap()
            .to_string();

        let q3_resp = handle_http_request(
            &state,
            &HttpRequest::new("POST", "/api/v1/sessions/ferris/prompt")
                .with_header("Authorization", "Bearer owner-tok-secret")
                .with_json_body(&json!({
                    "prompt": "Third queued prompt"
                })),
        );
        let qp3_id = q3_resp.json_value().unwrap()["queued_prompt"]["id"]
            .as_str()
            .unwrap()
            .to_string();

        // Verify GET /api/v1/sessions/ferris/queue returns all 3 items
        let get_q_resp = handle_http_request(
            &state,
            &HttpRequest::new("GET", "/api/v1/sessions/ferris/queue")
                .with_header("Authorization", "Bearer owner-tok-secret"),
        );
        assert_eq!(get_q_resp.status, 200);
        assert_eq!(
            get_q_resp.json_value().unwrap()["queue"]
                .as_array()
                .unwrap()
                .len(),
            3
        );

        // 3. Cancel qp2 via DELETE /api/v1/sessions/ferris/queue/:prompt_id
        let del_resp = handle_http_request(
            &state,
            &HttpRequest::new("DELETE", format!("/api/v1/sessions/ferris/queue/{qp2_id}"))
                .with_header("Authorization", "Bearer owner-tok-secret"),
        );
        assert_eq!(del_resp.status, 200);
        let del_json = del_resp.json_value().unwrap();
        assert_eq!(del_json["status"], "cancelled");
        assert_eq!(del_json["queue"].as_array().unwrap().len(), 2);

        // 3b. Edit qp3 in-place via PATCH /api/v1/sessions/ferris/queue/:prompt_id
        let patch_resp = handle_http_request(
            &state,
            &HttpRequest::new("PATCH", format!("/api/v1/sessions/ferris/queue/{qp3_id}"))
                .with_header("Authorization", "Bearer owner-tok-secret")
                .with_json_body(&json!({
                    "prompt": "Third queued prompt (edited)"
                })),
        );
        assert_eq!(patch_resp.status, 200);
        let patch_json = patch_resp.json_value().unwrap();
        assert_eq!(patch_json["status"], "updated");
        assert_eq!(
            patch_json["queued_prompt"]["prompt"],
            "Third queued prompt (edited)"
        );
        assert_eq!(patch_json["queue"].as_array().unwrap().len(), 2);

        // 4. Send qp1 now via POST /api/v1/sessions/ferris/queue/:prompt_id/send-now
        api::stub_prompt_transport(Ok(()));
        let send_now_resp = handle_http_request(
            &state,
            &HttpRequest::new(
                "POST",
                format!("/api/v1/sessions/ferris/queue/{qp1_id}/send-now"),
            )
            .with_header("Authorization", "Bearer owner-tok-secret"),
        );
        assert_eq!(send_now_resp.status, 200);
        let sn_json = send_now_resp.json_value().unwrap();
        assert_eq!(sn_json["status"], "sent");
        assert_eq!(sn_json["delivery_stage"], "transport_accepted");
        assert_eq!(sn_json["delivered"], true);
        assert_eq!(sn_json["prompt_id"], qp1_id);
        assert_eq!(sn_json["queue"].as_array().unwrap().len(), 1);
        assert_eq!(sn_json["queue"][0]["id"], qp3_id);

        // 5. Direct POST with send_now=true bypasses the queue even while busy
        api::stub_prompt_transport(Ok(()));
        let bypass_resp = handle_http_request(
            &state,
            &HttpRequest::new("POST", "/api/v1/sessions/ferris/prompt")
                .with_header("Authorization", "Bearer owner-tok-secret")
                .with_json_body(&json!({
                    "prompt": "Urgent immediate override",
                    "send_now": true
                })),
        );
        assert_eq!(bypass_resp.status, 200);
        let bypass_json = bypass_resp.json_value().unwrap();
        assert_eq!(bypass_json["status"], "sent");
        assert_eq!(bypass_json["delivery_stage"], "transport_accepted");
        assert_eq!(bypass_json["delivered"], true);
        assert_eq!(bypass_json["queued"], false);
        assert_eq!(bypass_json["queue"].as_array().unwrap().len(), 1);

        // 6. Update transcript on disk to end with an assistant turn (no tool calls)
        // and verify GET /api/v1/sessions/ferris/transcript auto-drains qp3!
        let turn1 = json!({
            "step_index": 1,
            "type": "PLANNER_RESPONSE",
            "content": "Completed initial task.",
            "created_at": "2026-10-27T16:01:00Z"
        })
        .to_string();
        fs::write(&transcript_path, format!("{turn0}\n{turn1}\n")).unwrap();

        api::stub_prompt_transport(Ok(()));
        let mut frames = state.subscribe();
        let tr_resp = handle_http_request(
            &state,
            &HttpRequest::new("GET", "/api/v1/sessions/ferris/transcript")
                .with_header("Authorization", "Bearer owner-tok-secret"),
        );
        assert_eq!(tr_resp.status, 200);
        let tr_json = tr_resp.json_value().unwrap();
        assert!(
            tr_json["queue"].as_array().unwrap().is_empty(),
            "expected qp3 to be automatically drained when session finished its turn"
        );
        assert_eq!(
            tr_json["is_busy"], true,
            "session should now be marked in_flight after draining qp3"
        );
        assert_eq!(tr_json["total_turns"], 2);
        let sent = frames.try_recv().unwrap();
        assert_eq!(sent.event, "prompt_sent");
        assert_eq!(sent.data["delivery_stage"], "transport_accepted");
        assert_eq!(sent.data["delivered"], true);
        assert_eq!(sent.data["prompt_id"], qp3_id);

        // 7. Verify ?limit=<N> and ?limit=all tail slicing on GET /api/v1/sessions/ferris/transcript
        let tr_limit_1 = handle_http_request(
            &state,
            &HttpRequest::new("GET", "/api/v1/sessions/ferris/transcript?limit=1")
                .with_header("Authorization", "Bearer owner-tok-secret"),
        )
        .json_value()
        .unwrap();
        assert_eq!(tr_limit_1["total_turns"], 2);
        assert_eq!(tr_limit_1["turns"].as_array().unwrap().len(), 1);
        assert_eq!(tr_limit_1["turns"][0]["content"], "Completed initial task.");

        let tr_limit_all = handle_http_request(
            &state,
            &HttpRequest::new("GET", "/api/v1/sessions/ferris/transcript?limit=all")
                .with_header("Authorization", "Bearer owner-tok-secret"),
        )
        .json_value()
        .unwrap();
        assert_eq!(tr_limit_all["total_turns"], 2);
        assert_eq!(tr_limit_all["turns"].as_array().unwrap().len(), 2);

        // 8. Verify FerroGate `/api/v1/gate/*` endpoints (secrets ACL, connectors, registry v0.1, and caller_agent spoofing guard)
        let peer_set_resp = handle_http_request(
            &state,
            &HttpRequest::new("POST", "/api/v1/gate/secrets")
                .with_header("Authorization", "Bearer peer-tok-secret")
                .with_json_body(&json!({
                    "name": "DISCORD_BOT_TOKEN",
                    "value": "secret-val",
                    "allowed_hosts": ["discord.com"]
                })),
        );
        assert_eq!(
            peer_set_resp.status, 403,
            "Peer authority must not be allowed to write vault secrets"
        );

        let owner_set_resp = handle_http_request(
            &state,
            &HttpRequest::new("POST", "/api/v1/gate/secrets")
                .with_header("Authorization", "Bearer owner-tok-secret")
                .with_json_body(&json!({
                    "name": "DISCORD_BOT_TOKEN",
                    "value": "secret-discord-value-12345",
                    "allowed_hosts": ["discord.com"],
                    "allowed_methods": ["POST"],
                    "allowed_agents": ["ferris"]
                })),
        );
        assert_eq!(owner_set_resp.status, 200);

        let list_secrets_resp = handle_http_request(
            &state,
            &HttpRequest::new("GET", "/api/v1/gate/secrets")
                .with_header("Authorization", "Bearer peer-tok-secret"),
        );
        assert_eq!(list_secrets_resp.status, 200);
        let secrets_body = String::from_utf8_lossy(&list_secrets_resp.body);
        assert!(secrets_body.contains("DISCORD_BOT_TOKEN"));
        assert!(!secrets_body.contains("secret-discord-value-12345"));

        // Peer attempts to spoof `caller_agent: "ferris"` on `/api/v1/gate/call` -> rejected because Peer actor is `"peer"`
        let spoof_call_resp = handle_http_request(
            &state,
            &HttpRequest::new("POST", "/api/v1/gate/call")
                .with_header("Authorization", "Bearer peer-tok-secret")
                .with_json_body(&json!({
                    "method": "POST",
                    "url": "https://discord.com/api/v10/channels/1/messages",
                    "headers": {
                        "Authorization": "Bot {{FERROGATE:DISCORD_BOT_TOKEN}}"
                    },
                    "caller_agent": "ferris"
                })),
        );
        assert_eq!(
            spoof_call_resp.status, 403,
            "Peer must not be able to spoof caller_agent=ferris to bypass allowed_agents"
        );

        let del_secret_resp = handle_http_request(
            &state,
            &HttpRequest::new("DELETE", "/api/v1/gate/secrets/DISCORD_BOT_TOKEN")
                .with_header("Authorization", "Bearer owner-tok-secret"),
        );
        assert_eq!(del_secret_resp.status, 200);
    }

    #[test]
    fn store_open_failure_keeps_vendor_busy_and_sessions_returns_500() {
        let tmp = TempDir::new().unwrap();
        let mut state = test_hub_state(&tmp);
        let conv_id = "conv-store-open-fail";
        let logs_dir = tmp
            .path()
            .join(".gemini")
            .join("antigravity-cli")
            .join("brain")
            .join(conv_id)
            .join(".system_generated")
            .join("logs");
        fs::create_dir_all(&logs_dir).unwrap();
        let turn = json!({
            "step_index": 0,
            "type": "USER_INPUT",
            "content": "still working",
            "created_at": "2026-10-29T16:00:00Z"
        })
        .to_string();
        fs::write(logs_dir.join("transcript.jsonl"), format!("{turn}\n")).unwrap();

        let store_dir = tmp.path().join("store-is-a-directory");
        fs::create_dir_all(&store_dir).unwrap();
        state.config.store_path = store_dir;

        assert!(
            state.is_session_busy_released(conv_id),
            "a failed store open must not treat a busy vendor transcript as idle"
        );
        state.mark_session_in_flight_released(conv_id);
        assert!(
            state.is_session_busy_from_turns(conv_id, &[]),
            "in-flight must stay set when the follow-up turn slice is empty"
        );

        let resp = handle_http_request(
            &state,
            &HttpRequest::new("GET", "/api/v1/sessions")
                .with_header("Authorization", "Bearer owner-tok-secret"),
        );
        assert_eq!(resp.status, 500);
        let body = String::from_utf8_lossy(&resp.body);
        assert!(
            body.contains("failed to open store"),
            "error body was {body}"
        );
    }

    #[test]
    fn worktrees_request_does_not_take_store_lock() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let _guard = state.open_store().expect("hold store lock");
        let state2 = state.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let started = std::time::Instant::now();
            let resp = handle_http_request(
                &state2,
                &HttpRequest::new("GET", "/api/v1/worktrees")
                    .with_header("Authorization", "Bearer owner-tok-secret"),
            );
            let _ = tx.send((started.elapsed(), resp.status));
        });
        let (elapsed, status) = rx
            .recv_timeout(Duration::from_millis(500))
            .expect("GET /api/v1/worktrees blocked on HubStoreGuard");
        assert!(
            elapsed < Duration::from_millis(500),
            "worktrees handler waited {elapsed:?}"
        );
        assert!(status == 200 || status == 500, "status {status}");
        drop(_guard);
        handle.join().expect("worktrees thread");
    }

    #[test]
    fn empty_prompt_queue_does_not_open_the_store() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let _guard = state.open_store().expect("hold store lock");
        let state2 = state.clone();
        let (tx, rx) = std::sync::mpsc::channel();
        let handle = std::thread::spawn(move || {
            let started = std::time::Instant::now();
            drain_ready_session_queues(&state2);
            let _ = tx.send(started.elapsed());
        });
        let elapsed = rx
            .recv_timeout(Duration::from_millis(500))
            .expect("drain with an empty queue blocked on HubStoreGuard");
        assert!(
            elapsed < Duration::from_millis(500),
            "empty drain waited {elapsed:?}"
        );
        drop(_guard);
        handle.join().expect("drain thread");
    }

    #[cfg(unix)]
    #[test]
    fn a_store_the_hub_creates_is_private_and_an_existing_one_keeps_its_mode() {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);

        // A new per-project store in a directory the hub creates: 0600 in 0700.
        let path = tmp.path().join("projects").join("demo.redb");
        drop(state.open_store_at(&path).expect("open a new store"));
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        // The hub-wide store the same way.
        let hub_store = tmp.path().join("hub").join("store.redb");
        drop(state.open_store_at(&hub_store).expect("open the hub store"));
        assert_eq!(mode(&hub_store), 0o600);
        assert_eq!(mode(hub_store.parent().unwrap()), 0o700);

        // The per-project open path: `open_with_retries` creates the missing file itself, with
        // the same private mode.
        let second = tmp.path().join("projects").join("two.redb");
        drop(
            state
                .open_project_store_at(&second)
                .unwrap_or_else(|_| panic!("open a new project store")),
        );
        assert_eq!(mode(&second), 0o600);

        // An existing loose store keeps its mode: it is warned about, never changed.
        let old_dir = tmp.path().join("old");
        fs::create_dir(&old_dir).unwrap();
        fs::set_permissions(&old_dir, fs::Permissions::from_mode(0o755)).unwrap();
        let old = old_dir.join("legacy.redb");
        fs::write(&old, b"").unwrap();
        fs::set_permissions(&old, fs::Permissions::from_mode(0o644)).unwrap();
        drop(state.open_store_at(&old).expect("open an existing store"));
        assert_eq!(mode(&old), 0o644);
        assert_eq!(mode(&old_dir), 0o755);
    }

    #[test]
    fn open_store_serializes_concurrent_holders() {
        use std::sync::Barrier;
        use std::sync::atomic::{AtomicUsize, Ordering};

        let tmp = TempDir::new().unwrap();
        let state = Arc::new(test_hub_state(&tmp));
        let current = Arc::new(AtomicUsize::new(0));
        let max_concurrent = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(Barrier::new(4));

        // White-box: the guard must actually hold store_lock for its lifetime.
        // This fails if open_store drops the lock early, unlike holder counts alone.
        let guard = state.open_store().expect("open_store for lock probe");
        assert!(
            state.store_lock.try_lock().is_err(),
            "store_lock must be held while HubStoreGuard is alive"
        );
        drop(guard);
        assert!(
            state.store_lock.try_lock().is_ok(),
            "store_lock must be released after HubStoreGuard is dropped"
        );

        let handles: Vec<_> = (0..4)
            .map(|_| {
                let state = Arc::clone(&state);
                let current = Arc::clone(&current);
                let max_concurrent = Arc::clone(&max_concurrent);
                let barrier = Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    let store = state
                        .open_store()
                        .expect("serialized open_store must not collide");
                    let holders = current.fetch_add(1, Ordering::SeqCst) + 1;
                    max_concurrent.fetch_max(holders, Ordering::SeqCst);
                    std::thread::sleep(Duration::from_millis(50));
                    let _ = store.list_workflow_defs(None);
                    current.fetch_sub(1, Ordering::SeqCst);
                    drop(store);
                })
            })
            .collect();

        for handle in handles {
            handle.join().expect("open_store thread panicked");
        }
        assert_eq!(
            max_concurrent.load(Ordering::SeqCst),
            1,
            "HubStoreGuard must serialize RedbStore holders"
        );
    }

    #[test]
    fn code_search_route_records_token_gain_and_stats_exposes_it() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        fs::create_dir_all(tmp.path().join("src")).unwrap();
        let mut code = String::from("pub fn hub_widget() {}\n");
        for i in 0..40 {
            code.push_str(&format!("// filler line {i} padding the file out\n"));
        }
        fs::write(tmp.path().join("src/widget.rs"), code).unwrap();

        let hit = handle_http_request(
            &state,
            &HttpRequest::new("GET", "/api/v1/state/code-search?q=hub_widget&kind=def")
                .with_header("Authorization", "Bearer owner-tok-secret"),
        );
        assert_eq!(hit.status, 200);
        let hit_json = hit.json_value().unwrap();
        assert_eq!(hit_json["query"], "hub_widget", "{hit_json}");
        assert_eq!(hit_json["kind"], "def", "{hit_json}");
        assert_eq!(hit_json["symbols"][0]["name"], "hub_widget", "{hit_json}");
        assert!(
            hit_json["tokens_saved_this_query"].as_u64().unwrap() > 0,
            "{hit_json}"
        );
        assert_eq!(hit_json["token_gain"]["queries_count"], 1, "{hit_json}");

        let stats = handle_http_request(
            &state,
            &HttpRequest::new("GET", "/api/v1/stats")
                .with_header("Authorization", "Bearer owner-tok-secret"),
        );
        assert_eq!(stats.status, 200);
        let stats_json = stats.json_value().unwrap();
        assert_eq!(stats_json["token_gain"]["queries_count"], 1, "{stats_json}");
        assert!(
            stats_json["token_gain"]["files_indexed"].as_u64().unwrap() >= 1,
            "{stats_json}"
        );

        let bad_kind = handle_http_request(
            &state,
            &HttpRequest::new("GET", "/api/v1/state/code-search?q=hub_widget&kind=bogus")
                .with_header("Authorization", "Bearer owner-tok-secret"),
        );
        assert_eq!(bad_kind.status, 400);

        let blank = handle_http_request(
            &state,
            &HttpRequest::new("GET", "/api/v1/state/code-search?kind=def")
                .with_header("Authorization", "Bearer owner-tok-secret"),
        );
        assert_eq!(blank.status, 200);
        let blank_json = blank.json_value().unwrap();
        assert_eq!(blank_json["symbols"].as_array().unwrap().len(), 0);
        assert_eq!(blank_json["tokens_saved_this_query"], 0);
        assert_eq!(blank_json["token_gain"]["queries_count"], 1, "{blank_json}");
    }

    fn install_webhook_route(home: &std::path::Path, persona: &str, socket: &std::path::Path) {
        install_route(
            home,
            persona,
            VendorRoute::Webhook {
                socket_path: socket.to_path_buf(),
            },
        );
    }

    fn collect_webhook_lines(
        socket: std::path::PathBuf,
        count: usize,
    ) -> std::thread::JoinHandle<Vec<String>> {
        use std::io::{BufRead, BufReader};
        use std::os::unix::net::UnixListener;

        let listener = UnixListener::bind(&socket).unwrap();
        std::thread::spawn(move || {
            let mut lines = Vec::new();
            while lines.len() < count {
                let (stream, _) = listener.accept().unwrap();
                let mut reader = BufReader::new(stream);
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap() == 0 {
                    continue;
                }
                lines.push(line);
            }
            lines
        })
    }

    #[test]
    fn session_clear_drops_queue_and_sends_clear() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        state.enqueue_session_prompt(
            "felicia",
            Some("felicia".into()),
            "stale queued prompt".into(),
            "stale queued prompt".into(),
            "owner".into(),
            Vec::new(),
        );
        state.mark_session_in_flight_from_turns("felicia", &[]);

        let unauth = handle_http_request(
            &state,
            &HttpRequest::new("POST", "/api/v1/sessions/felicia/clear")
                .with_json_body(&json!({ "mode": "clear" })),
        );
        assert_eq!(unauth.status, 401);
        assert_eq!(state.session_queue("felicia").len(), 1);

        let bad_mode = handle_http_request(
            &state,
            &HttpRequest::new("POST", "/api/v1/sessions/felicia/clear")
                .with_header("Authorization", "Bearer owner-tok-secret")
                .with_json_body(&json!({ "mode": "wipe" })),
        );
        assert_eq!(bad_mode.status, 400);
        assert_eq!(state.session_queue("felicia").len(), 1);

        let missing_route = handle_http_request(
            &state,
            &HttpRequest::new("POST", "/api/v1/sessions/felicia/clear")
                .with_header("Authorization", "Bearer peer-tok-secret")
                .with_json_body(&json!({ "mode": "clear" })),
        );
        assert_eq!(missing_route.status, 404);
        assert!(state.session_queue("felicia").is_empty());
        assert!(!state.is_session_busy_from_turns("felicia", &[]));

        state.enqueue_session_prompt(
            "felicia",
            Some("felicia".into()),
            "second stale prompt".into(),
            "second stale prompt".into(),
            "owner".into(),
            Vec::new(),
        );
        let socket = tmp.path().join("felicia.sock");
        install_webhook_route(tmp.path(), "felicia", &socket);
        let lines = collect_webhook_lines(socket, 2);
        let mut frames = state.subscribe();

        let cleared = handle_http_request(
            &state,
            &HttpRequest::new("POST", "/api/v1/sessions/felicia/clear")
                .with_header("Authorization", "Bearer owner-tok-secret")
                .with_json_body(&json!({ "mode": "clear" })),
        );
        assert_eq!(
            cleared.status,
            200,
            "{}",
            String::from_utf8_lossy(&cleared.body)
        );
        let body = cleared.json_value().unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["session_id"], "webhook-felicia");
        assert_eq!(body["persona"], "felicia");
        assert_eq!(body["mode"], "clear");
        assert!(body["prompt"].is_null());
        assert!(state.session_queue("felicia").is_empty());

        let frame = frames.try_recv().unwrap();
        assert_eq!(frame.channel, "sessions");
        assert_eq!(frame.event, "session.cleared");
        assert_eq!(frame.data["mode"], "clear");

        let alias = handle_http_request(
            &state,
            &HttpRequest::new("POST", "/api/v1/sessions/felicia/clear")
                .with_header("Authorization", "Bearer peer-tok-secret")
                .with_json_body(&json!({ "mode": "clear_only" })),
        );
        assert_eq!(alias.status, 200);
        assert_eq!(alias.json_value().unwrap()["mode"], "clear");

        let delivered = lines.join().unwrap();
        for line in &delivered {
            let value: Value = serde_json::from_str(line).unwrap();
            assert_eq!(value["kind"], "operator_prompt");
            assert_eq!(value["body"], "/clear");
        }
    }

    fn authed(method: &str, path: &str, token: &str, body: &Value) -> HttpRequest {
        HttpRequest::new(method, path)
            .with_header("Authorization", format!("Bearer {token}"))
            .with_json_body(body)
    }

    #[test]
    fn pr_merge_counts_an_agent_approval_only_from_a_reviewer_login() {
        use fl_core::AgentRegistry;
        use fl_core::agent::AgentRole;
        use fl_core::pr_policy::{
            FlReviewMarker, PrCommitSummary, PrReviewSummary, ReviewVerdict, format_review_body,
        };

        let tmp = TempDir::new().unwrap();
        let mut state = test_hub_state(&tmp);
        {
            let store = state.open_store().unwrap();
            for (name, role) in [
                ("Felicia", AgentRole::Assistant),
                ("Ferris", AgentRole::Lead),
            ] {
                store
                    .register_agent(fl_core::agent::RegisterAgentArgs {
                        display_name: name.into(),
                        email: None,
                        project: "ferroloop".into(),
                        role,
                        extra_areas: vec![],
                        create_area: true,
                        replace: true,
                        at: stamp::now(),
                        by: "owner".into(),
                    })
                    .unwrap();
            }
        }
        // A pull request `felicia` co-authored (Lead tier): she may merge it once `ferris` approves.
        let marker = FlReviewMarker {
            reviewer: "ferris".into(),
            role: AgentRole::Lead,
            project: "ferroloop".into(),
            head_sha: "sha1".into(),
            verdict: ReviewVerdict::Approved,
            at: fl_core::at::At::from_unix_millis(1),
        };
        let merge = |state: &HubState, login: &str| {
            let body = json!({
                "by": "felicia",
                "project": "ferroloop",
                "head_sha": "sha1",
                "files": ["crates/core/src/lib.rs"],
                "commits": [PrCommitSummary {
                    sha: "sha1".into(),
                    author_login: Some("artificially-human".into()),
                    message: "feat: x\n\nCo-authored-by: Felicia <felicia@artificialhumanity.io>"
                        .into(),
                }],
                "reviews": [PrReviewSummary {
                    id: 1,
                    author_login: login.into(),
                    state: "APPROVED".into(),
                    body: format_review_body("ok", &marker),
                    commit_id: Some("sha1".into()),
                }],
            });
            handle_http_request(state, &authed("POST", "/api/v1/prs/1/merge", PEER, &body))
        };
        // The default list names the Reviewer App's login: an outsider's marker is refused.
        assert_eq!(merge(&state, "mallory").status, 403);
        assert_eq!(merge(&state, DEFAULT_REVIEWER_APP_LOGINS[0]).status, 200);
        // `[github] reviewer_logins` reaches the hub through its config.
        state.config.reviewer_logins = vec!["other-app[bot]".into()];
        assert_eq!(merge(&state, DEFAULT_REVIEWER_APP_LOGINS[0]).status, 403);
        assert_eq!(merge(&state, "Other-App[bot]").status, 200);
    }

    fn spin_up_body(persona: &str) -> Value {
        json!({
            "persona": persona,
            "project": "FerroLoop",
            "role": "assistant",
            "vendor": "claude",
        })
    }

    fn spin_up(state: &HubState, body: &Value) -> HttpResponse {
        handle_http_request(
            state,
            &authed("POST", "/api/v1/sessions/spin-up", "owner-tok-secret", body),
        )
    }

    #[test]
    fn spin_up_validates_registers_agent_and_persists_hosted_record() {
        use fl_core::agent::{AgentRole, AgentStatus};
        use fl_core::store::AgentRegistry;

        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let body = spin_up_body("felicity");

        let unauth = handle_http_request(
            &state,
            &HttpRequest::new("POST", "/api/v1/sessions/spin-up").with_json_body(&body),
        );
        assert_eq!(unauth.status, 401);

        let mut bad_cases: Vec<(&str, Value)> = Vec::new();
        for (field, value) in [
            ("persona", json!("")),
            ("persona", json!("Felicity")),
            ("persona", json!("fel icity")),
            ("project", json!("  ")),
            ("role", json!("owner")),
            ("role", json!("")),
            ("vendor", json!("gemini")),
            ("vendor", json!("")),
            ("node_id", json!("bad node")),
        ] {
            let mut bad = body.clone();
            bad[field] = value;
            bad_cases.push((field, bad));
        }
        for (field, bad) in bad_cases {
            let resp = spin_up(&state, &bad);
            assert_eq!(resp.status, 400, "{field}: {bad}");
            assert!(
                resp.json_value().unwrap()["error"]
                    .as_str()
                    .unwrap()
                    .starts_with(field),
                "{field}"
            );
        }
        let not_json = handle_http_request(
            &state,
            &HttpRequest::new("POST", "/api/v1/sessions/spin-up")
                .with_header("Authorization", "Bearer owner-tok-secret")
                .with_body(b"{nope".to_vec()),
        );
        assert_eq!(not_json.status, 400);
        // Nothing from the rejected requests reached the registry or the record list.
        assert!(
            state
                .open_store()
                .unwrap()
                .list_agents(None, true)
                .unwrap()
                .is_empty()
        );

        let ok = spin_up(&state, &body);
        assert_eq!(ok.status, 200, "{}", String::from_utf8_lossy(&ok.body));
        let out = ok.json_value().unwrap();
        assert_eq!(out["session_id"], "claude:felicity");
        assert_eq!(out["persona"], "felicity");
        assert_eq!(out["project"], "FerroLoop");
        assert_eq!(out["role"], "assistant");
        assert_eq!(out["vendor"], "claude");
        assert!(out["model"].is_null());
        assert_eq!(out["node_id"], "ai-lab-0");
        assert_eq!(out["hosted"], true);
        assert_eq!(out["status"], "running");
        assert_eq!(out["tmux_target"], "Felicity:claude");
        // No live route exists, so nothing took the hydration prompt.
        assert_eq!(out["hydration_dispatched"], false);
        assert!(out["prompt"].as_str().unwrap().starts_with(
            "Take the name of Felicity and take up residence in FerroLoop/ as the assistant."
        ));

        {
            let store = state.open_store().unwrap();
            let agent = store.agent_by_name("felicity").unwrap().unwrap();
            assert_eq!(agent.status, AgentStatus::Active);
            assert_eq!(agent.role, AgentRole::Assistant);
            assert_eq!(agent.project, "ferroloop");
            assert!(store.get_area("ferroloop").unwrap().is_some());
        }

        // A Peer may spin up too (same gate as the session clear endpoint); the override fields stick.
        let peer = handle_http_request(
            &state,
            &authed(
                "POST",
                "/api/v1/sessions/spin-up",
                "peer-tok-secret",
                &json!({
                    "persona": "ada-2", "project": "FerroLoop", "role": "ui-developer",
                    "vendor": "muse", "model": "muse-spark", "node_id": "ai-lab-1",
                    "hosted": false, "cwd": tmp.path().display().to_string(),
                }),
            ),
        );
        assert_eq!(peer.status, 200, "{}", String::from_utf8_lossy(&peer.body));
        let peer_out = peer.json_value().unwrap();
        assert_eq!(peer_out["session_id"], "muse:ada-2");
        assert_eq!(peer_out["model"], "muse-spark");
        assert_eq!(peer_out["node_id"], "ai-lab-1");
        assert_eq!(peer_out["hosted"], false);

        let listed = handle_http_request(
            &state,
            &authed(
                "GET",
                "/api/v1/hosted-sessions",
                "peer-tok-secret",
                &json!({}),
            ),
        )
        .json_value()
        .unwrap();
        let rec = &listed["sessions"][1];
        assert_eq!(rec["session_id"], "muse:ada-2");
        assert_eq!(rec["role"], "ui-developer");
        assert_eq!(rec["status"], "running");
        assert_eq!(rec["restart_policy"], "on-failure");
        assert_eq!(rec["restart_count"], 0);
        assert_eq!(rec["tmux_target"], "Ada-2:muse");
        assert_eq!(rec["hydration_dispatched"], false);
        assert!(rec["decommission_prepared_at_ms"].is_null());
        assert!(rec["created_at_ms"].as_u64().unwrap() > 0);
    }

    #[test]
    fn decommission_prepare_then_teardown_cleans_every_trace() {
        use fl_core::agent::AgentStatus;
        use fl_core::store::AgentRegistry;
        use fl_wire::identity::RouteTable;

        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        assert_eq!(spin_up(&state, &spin_up_body("felicity")).status, 200);
        assert_eq!(spin_up(&state, &spin_up_body("ada")).status, 200);
        let decommission = |token: Option<&str>, id: &str, body: Value| {
            let req = HttpRequest::new("POST", format!("/api/v1/sessions/{id}/decommission"))
                .with_json_body(&body);
            let req = match token {
                Some(t) => req.with_header("Authorization", format!("Bearer {t}")),
                None => req,
            };
            handle_http_request(&state, &req)
        };

        assert_eq!(
            decommission(None, "claude:felicity", json!({ "mode": "prepare" })).status,
            401
        );
        for bad in [json!({ "mode": "wipe" }), json!({ "mode": "" }), json!({})] {
            let resp = decommission(Some("owner-tok-secret"), "claude:felicity", bad);
            assert_eq!(resp.status, 400);
        }
        // Rejected requests changed nothing.
        let store_status = |name: &str| {
            state
                .open_store()
                .unwrap()
                .agent_by_name(name)
                .unwrap()
                .unwrap()
                .status
        };
        assert_eq!(store_status("felicity"), AgentStatus::Active);

        // Prepare with a live route: the handshake is delivered to it, not queued.
        let socket = tmp.path().join("felicity.sock");
        install_webhook_route(tmp.path(), "felicity", &socket);
        let lines = collect_webhook_lines(socket, 1);
        let prepared = decommission(
            Some("owner-tok-secret"),
            "claude%3Afelicity",
            json!({ "mode": "prepare" }),
        );
        assert_eq!(
            prepared.status,
            200,
            "{}",
            String::from_utf8_lossy(&prepared.body)
        );
        let out = prepared.json_value().unwrap();
        assert_eq!(out["session_id"], "claude:felicity");
        assert_eq!(out["persona"], "felicity");
        assert_eq!(out["mode"], "prepare");
        assert_eq!(out["status"], "decommissioning");
        assert_eq!(out["handshake_dispatched"], true);
        assert_eq!(out["unregistered"], false);
        assert_eq!(out["runtime_stopped"], false);
        let prompt = out["prompt"].as_str().unwrap();
        assert!(
            prompt.contains("Notes/FerroLoop/STATE.md") && prompt.contains("agent-msg read --ack")
        );
        let delivered: Value = serde_json::from_str(&lines.join().unwrap()[0]).unwrap();
        assert_eq!(delivered["kind"], "operator_prompt");
        assert_eq!(delivered["body"], prompt);
        assert!(state.session_queue("claude:felicity").is_empty());
        assert_eq!(store_status("felicity"), AgentStatus::Active);

        let record = |id: &str| {
            let listed = handle_http_request(
                &state,
                &authed(
                    "GET",
                    "/api/v1/hosted-sessions",
                    "owner-tok-secret",
                    &json!({}),
                ),
            )
            .json_value()
            .unwrap();
            listed["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .find(|r| r["session_id"] == id)
                .cloned()
                .unwrap()
        };
        let rec = record("claude:felicity");
        assert_eq!(rec["status"], "decommissioning");
        assert!(rec["decommission_prepared_at_ms"].as_u64().unwrap() > 0);

        // Prepare without a route falls back to the session prompt queue.
        let queued = decommission(
            Some("peer-tok-secret"),
            "claude:ada",
            json!({ "mode": "prepare" }),
        )
        .json_value()
        .unwrap();
        assert_eq!(queued["handshake_dispatched"], false);
        assert_eq!(state.session_queue("claude:ada").len(), 1);
        assert_eq!(
            state.session_queue("claude:ada")[0].prompt,
            queued["prompt"].as_str().unwrap()
        );

        // Teardown: queue cleared, route gone, agent retired, record decommissioned.
        state.enqueue_session_prompt(
            "claude:felicity",
            Some("felicity".into()),
            "stale".into(),
            "stale".into(),
            "owner".into(),
            Vec::new(),
        );
        state.enqueue_session_prompt(
            "felicity",
            Some("felicity".into()),
            "stale too".into(),
            "stale too".into(),
            "owner".into(),
            Vec::new(),
        );
        let torn = decommission(
            Some("owner-tok-secret"),
            "claude:felicity",
            json!({ "mode": "teardown" }),
        );
        assert_eq!(torn.status, 200, "{}", String::from_utf8_lossy(&torn.body));
        let out = torn.json_value().unwrap();
        assert_eq!(out["session_id"], "claude:felicity");
        assert_eq!(out["mode"], "teardown");
        assert_eq!(out["status"], "decommissioned");
        assert_eq!(out["handshake_dispatched"], false);
        assert_eq!(out["unregistered"], true);
        assert_eq!(out["runtime_stopped"], true);
        assert!(out["prompt"].is_null());

        assert!(state.session_queue("claude:felicity").is_empty());
        assert!(state.session_queue("felicity").is_empty());
        let routes_path = tmp.path().join(".cache/agent-bus/routes.json");
        assert!(
            RouteTable::load(Some(&routes_path))
                .get("felicity")
                .is_none()
        );
        assert_eq!(store_status("felicity"), AgentStatus::Retired);
        let rec = record("claude:felicity");
        assert_eq!(rec["status"], "decommissioned");
        assert!(
            rec["updated_at_ms"].as_u64().unwrap()
                >= rec["decommission_prepared_at_ms"].as_u64().unwrap()
        );
        // The other session is untouched.
        assert_eq!(store_status("ada"), AgentStatus::Active);
        assert_eq!(record("claude:ada")["status"], "decommissioning");
        assert_eq!(state.session_queue("claude:ada").len(), 1);
    }

    #[test]
    fn decommission_of_an_unknown_session_prepare_404_teardown_ok() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let call = |mode: &str| {
            handle_http_request(
                &state,
                &authed(
                    "POST",
                    "/api/v1/sessions/ghost/decommission",
                    "owner-tok-secret",
                    &json!({ "mode": mode }),
                ),
            )
        };
        assert_eq!(call("prepare").status, 404);
        let torn = call("teardown");
        assert_eq!(torn.status, 200);
        assert_eq!(torn.json_value().unwrap()["session_id"], "ghost");
    }

    fn register_resident(
        state: &HubState,
        persona: &str,
        role: fl_core::agent::AgentRole,
        project: &str,
    ) {
        use fl_core::agent::RegisterAgentArgs;
        use fl_core::store::AgentRegistry;
        state
            .open_store()
            .unwrap()
            .register_agent(RegisterAgentArgs {
                display_name: persona[..1].to_ascii_uppercase() + &persona[1..],
                email: Some(format!("{persona}@example.org")),
                project: project.into(),
                role,
                extra_areas: vec!["notes".into()],
                create_area: true,
                replace: false,
                at: stamp::now(),
                by: "owner".into(),
            })
            .unwrap();
    }

    fn decommission_as(state: &HubState, token: &str, id: &str, mode: &str) -> HttpResponse {
        handle_http_request(
            state,
            &authed(
                "POST",
                &format!("/api/v1/sessions/{id}/decommission"),
                token,
                &json!({ "mode": mode }),
            ),
        )
    }

    #[test]
    fn spin_up_never_re_homes_a_resident_but_keeps_its_email_on_a_repeat() {
        use fl_core::agent::{AgentRole, AgentStatus};
        use fl_core::store::AgentRegistry;

        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        register_resident(&state, "jarvis", AgentRole::LabManager, "ferroloop");
        register_resident(&state, "ada", AgentRole::Assistant, "ferroloop");
        let agent = |name: &str| {
            state
                .open_store()
                .unwrap()
                .agent_by_name(name)
                .unwrap()
                .unwrap()
        };
        let jarvis = agent("jarvis");

        // Nobody can spin up a resident's persona in another role or project: the Owner gets the
        // 409 (a Peer is refused earlier, with 403; see the peer_spin_up_* test).
        for (role, project) in [("assistant", "FerroLoop"), ("lab-manager", "Elsewhere")] {
            let resp = handle_http_request(
                &state,
                &authed(
                    "POST",
                    "/api/v1/sessions/spin-up",
                    "owner-tok-secret",
                    &json!({
                        "persona": "jarvis", "project": project, "role": role, "vendor": "claude",
                    }),
                ),
            );
            assert_eq!(resp.status, 409, "{role} {project}");
        }
        assert_eq!(agent("jarvis"), jarvis);
        assert_eq!(agent("jarvis").status, AgentStatus::Active);
        let listed = handle_http_request(
            &state,
            &authed(
                "GET",
                "/api/v1/hosted-sessions",
                "owner-tok-secret",
                &json!({}),
            ),
        )
        .json_value()
        .unwrap();
        assert!(listed["sessions"].as_array().unwrap().is_empty());

        // The same project and role is an idempotent re-spin that keeps email and extra areas.
        assert_eq!(spin_up(&state, &spin_up_body("ada")).status, 200);
        let ada = agent("ada");
        assert_eq!(ada.email, "ada@example.org");
        assert_eq!(ada.extra_areas, ["notes"]);
    }

    #[test]
    fn peer_spin_up_of_an_unmanaged_agent_is_403_and_cannot_unlock_teardown() {
        use fl_core::agent::{AgentRole, AgentStatus};
        use fl_core::store::AgentRegistry;

        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        register_resident(&state, "jarvis", AgentRole::LabManager, "ferroloop");
        let jarvis = state
            .open_store()
            .unwrap()
            .agent_by_name("jarvis")
            .unwrap()
            .unwrap();
        let hosted_count = || {
            handle_http_request(
                &state,
                &authed(
                    "GET",
                    "/api/v1/hosted-sessions",
                    "owner-tok-secret",
                    &json!({}),
                ),
            )
            .json_value()
            .unwrap()["sessions"]
                .as_array()
                .unwrap()
                .len()
        };
        let body = json!({
            "persona": "jarvis", "project": "ferroloop", "role": "lab-manager", "vendor": "claude",
        });
        let spin_up_as = |token: &str| {
            handle_http_request(
                &state,
                &authed("POST", "/api/v1/sessions/spin-up", token, &body),
            )
        };

        let resp = spin_up_as("peer-tok-secret");
        assert_eq!(resp.status, 403, "{}", String::from_utf8_lossy(&resp.body));
        assert_eq!(hosted_count(), 0);

        // The refused spin-up did not make it hosted, so the Peer still cannot retire it.
        for mode in ["prepare", "teardown"] {
            let resp = decommission_as(&state, "peer-tok-secret", "claude%3Ajarvis", mode);
            assert_eq!(
                resp.status,
                403,
                "{mode}: {}",
                String::from_utf8_lossy(&resp.body)
            );
        }
        assert_eq!(hosted_count(), 0);
        let after = state
            .open_store()
            .unwrap()
            .agent_by_name("jarvis")
            .unwrap()
            .unwrap();
        assert_eq!(after, jarvis);
        assert_eq!(after.status, AgentStatus::Active);

        // The Owner may host it; email and extra areas survive.
        let resp = spin_up_as("owner-tok-secret");
        assert_eq!(resp.status, 200, "{}", String::from_utf8_lossy(&resp.body));
        assert_eq!(hosted_count(), 1);
        let hosted = state
            .open_store()
            .unwrap()
            .agent_by_name("jarvis")
            .unwrap()
            .unwrap();
        assert_eq!(hosted.email, "jarvis@example.org");
        assert_eq!(hosted.extra_areas, ["notes"]);
    }

    #[test]
    fn peer_cannot_reach_a_reregistered_agent_through_its_stale_decommissioned_record() {
        use fl_core::agent::{AgentRole, AgentStatus, RegisterAgentArgs};
        use fl_core::store::AgentRegistry;

        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        assert_eq!(spin_up(&state, &spin_up_body("ada")).status, 200);
        let torn = decommission_as(&state, "owner-tok-secret", "claude%3Aada", "teardown");
        assert_eq!(torn.status, 200, "{}", String::from_utf8_lossy(&torn.body));
        // The resident restarts and registers itself again, outside the lifecycle.
        state
            .open_store()
            .unwrap()
            .register_agent(RegisterAgentArgs {
                display_name: "Ada".into(),
                email: Some("ada@example.org".into()),
                project: "FerroLoop".into(),
                role: AgentRole::Assistant,
                extra_areas: Vec::new(),
                create_area: true,
                replace: true,
                at: stamp::now(),
                by: "ada".into(),
            })
            .unwrap();
        let agent = || {
            state
                .open_store()
                .unwrap()
                .agent_by_name("ada")
                .unwrap()
                .unwrap()
        };
        let hosted = || {
            handle_http_request(
                &state,
                &authed(
                    "GET",
                    "/api/v1/hosted-sessions",
                    "owner-tok-secret",
                    &json!({}),
                ),
            )
            .json_value()
            .unwrap()["sessions"]
                .clone()
        };
        let agent_before = agent();
        let hosted_before = hosted();
        assert_eq!(agent_before.status, AgentStatus::Active);
        assert_eq!(hosted_before[0]["status"], "decommissioned");

        let resp = handle_http_request(
            &state,
            &authed(
                "POST",
                "/api/v1/sessions/spin-up",
                "peer-tok-secret",
                &spin_up_body("ada"),
            ),
        );
        assert_eq!(resp.status, 403, "{}", String::from_utf8_lossy(&resp.body));
        for mode in ["prepare", "teardown"] {
            let resp = decommission_as(&state, "peer-tok-secret", "claude%3Aada", mode);
            assert_eq!(
                resp.status,
                403,
                "{mode}: {}",
                String::from_utf8_lossy(&resp.body)
            );
        }
        assert_eq!(agent(), agent_before);
        assert_eq!(hosted(), hosted_before);

        // The Owner may still spin it up again.
        let resp = spin_up(&state, &spin_up_body("ada"));
        assert_eq!(resp.status, 200, "{}", String::from_utf8_lossy(&resp.body));
        assert_eq!(hosted()[0]["status"], "running");
    }

    #[test]
    fn peer_teardown_needs_a_hosted_record_and_malformed_ids_are_400_without_side_effects() {
        use fl_core::agent::{AgentRole, AgentStatus};
        use fl_core::store::AgentRegistry;

        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        register_resident(&state, "jarvis", AgentRole::LabManager, "ferroloop");
        state.enqueue_session_prompt(
            "jarvis",
            Some("jarvis".into()),
            "queued".into(),
            "queued".into(),
            "owner".into(),
            Vec::new(),
        );
        let socket = tmp.path().join("jarvis.sock");
        install_webhook_route(tmp.path(), "jarvis", &socket);
        let routes_path = tmp.path().join(".cache/agent-bus/routes.json");
        let jarvis_is_untouched = || {
            assert_eq!(state.session_queue("jarvis").len(), 1);
            assert!(
                fl_wire::identity::RouteTable::load(Some(&routes_path))
                    .get("jarvis")
                    .is_some()
            );
            let store = state.open_store().unwrap();
            assert_eq!(
                store.agent_by_name("jarvis").unwrap().unwrap().status,
                AgentStatus::Active
            );
            drop(store);
            let listed = handle_http_request(
                &state,
                &authed(
                    "GET",
                    "/api/v1/hosted-sessions",
                    "owner-tok-secret",
                    &json!({}),
                ),
            )
            .json_value()
            .unwrap();
            assert!(listed["sessions"].as_array().unwrap().is_empty());
        };

        // A Peer cannot adopt-and-retire a registered agent through an unmanaged id.
        let resp = decommission_as(&state, "peer-tok-secret", "claude%3Ajarvis", "teardown");
        assert_eq!(resp.status, 403, "{}", String::from_utf8_lossy(&resp.body));
        jarvis_is_untouched();

        // Malformed persona ids are 400 for both phases, before any side effect.
        state.enqueue_session_prompt(
            "claude:Foo Bar",
            None,
            "queued".into(),
            "queued".into(),
            "owner".into(),
            Vec::new(),
        );
        for mode in ["prepare", "teardown"] {
            let resp = decommission_as(&state, "owner-tok-secret", "claude%3AFoo%20Bar", mode);
            assert_eq!(resp.status, 400, "{mode}");
        }
        assert_eq!(state.session_queue("claude:Foo Bar").len(), 1);
        jarvis_is_untouched();

        // A Peer may tear down a hosted session; the Owner may adopt an unmanaged one.
        assert_eq!(spin_up(&state, &spin_up_body("ada")).status, 200);
        assert_eq!(
            decommission_as(&state, "peer-tok-secret", "claude:ada", "teardown").status,
            200
        );
        assert_eq!(
            decommission_as(&state, "owner-tok-secret", "claude:jarvis", "teardown").status,
            200
        );
        let store = state.open_store().unwrap();
        assert_eq!(
            store.agent_by_name("jarvis").unwrap().unwrap().status,
            AgentStatus::Retired
        );
    }

    #[test]
    fn peer_prepare_of_an_unmanaged_session_is_403_and_cannot_unlock_teardown() {
        use fl_core::agent::{AgentRole, AgentStatus};
        use fl_core::store::AgentRegistry;

        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        register_resident(&state, "jarvis", AgentRole::LabManager, "ferroloop");
        let hosted_count = || {
            handle_http_request(
                &state,
                &authed(
                    "GET",
                    "/api/v1/hosted-sessions",
                    "owner-tok-secret",
                    &json!({}),
                ),
            )
            .json_value()
            .unwrap()["sessions"]
                .as_array()
                .unwrap()
                .len()
        };
        let jarvis_status = || {
            state
                .open_store()
                .unwrap()
                .agent_by_name("jarvis")
                .unwrap()
                .unwrap()
                .status
        };

        for mode in ["prepare", "teardown"] {
            let resp = decommission_as(&state, "peer-tok-secret", "claude%3Ajarvis", mode);
            assert_eq!(
                resp.status,
                403,
                "{mode}: {}",
                String::from_utf8_lossy(&resp.body)
            );
            assert_eq!(hosted_count(), 0, "{mode}");
            assert_eq!(jarvis_status(), AgentStatus::Active, "{mode}");
        }
        assert!(state.session_queue("claude:jarvis").is_empty());

        // The Owner may prepare (adopting the session); the Peer still cannot retire it.
        let resp = decommission_as(&state, "owner-tok-secret", "claude%3Ajarvis", "prepare");
        assert_eq!(resp.status, 200, "{}", String::from_utf8_lossy(&resp.body));
        assert_eq!(hosted_count(), 1);
        assert_eq!(jarvis_status(), AgentStatus::Active);
    }

    #[test]
    fn a_decommissioned_session_cannot_be_prepared_or_restarted() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        assert_eq!(spin_up(&state, &spin_up_body("ada")).status, 200);
        assert_eq!(
            decommission_as(&state, "owner-tok-secret", "claude:ada", "teardown").status,
            200
        );
        assert_eq!(
            decommission_as(&state, "owner-tok-secret", "claude:ada", "prepare").status,
            409
        );
        let restart = handle_http_request(
            &state,
            &authed(
                "POST",
                "/api/v1/hosted-sessions/claude:ada/restart",
                "owner-tok-secret",
                &json!({}),
            ),
        );
        assert_eq!(restart.status, 409);
        assert!(state.session_queue("claude:ada").is_empty());
        let listed = handle_http_request(
            &state,
            &authed(
                "GET",
                "/api/v1/hosted-sessions",
                "owner-tok-secret",
                &json!({}),
            ),
        )
        .json_value()
        .unwrap();
        assert_eq!(listed["sessions"][0]["status"], "decommissioned");
        assert_eq!(listed["sessions"][0]["restart_count"], 0);
        // Teardown stays repeatable.
        assert_eq!(
            decommission_as(&state, "owner-tok-secret", "claude:ada", "teardown").status,
            200
        );
    }

    #[test]
    fn hosted_sessions_list_sorted_and_restart_increments_count() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        for (persona, vendor) in [("zed", "codex"), ("ada", "muse"), ("bob", "claude")] {
            let mut body = spin_up_body(persona);
            body["vendor"] = json!(vendor);
            assert_eq!(spin_up(&state, &body).status, 200);
        }
        let get = |token: Option<&str>| {
            let req = HttpRequest::new("GET", "/api/v1/hosted-sessions");
            let req = match token {
                Some(t) => req.with_header("Authorization", format!("Bearer {t}")),
                None => req,
            };
            handle_http_request(&state, &req)
        };
        assert_eq!(get(None).status, 401);
        for token in ["owner-tok-secret", "peer-tok-secret"] {
            let listed = get(Some(token)).json_value().unwrap();
            let ids: Vec<&str> = listed["sessions"]
                .as_array()
                .unwrap()
                .iter()
                .map(|r| r["session_id"].as_str().unwrap())
                .collect();
            assert_eq!(ids, ["claude:bob", "codex:zed", "muse:ada"]);
        }

        let restart = |token: Option<&str>, id: &str| {
            let req = HttpRequest::new("POST", format!("/api/v1/hosted-sessions/{id}/restart"));
            let req = match token {
                Some(t) => req.with_header("Authorization", format!("Bearer {t}")),
                None => req,
            };
            handle_http_request(&state, &req)
        };
        assert_eq!(restart(None, "claude:bob").status, 401);
        assert_eq!(restart(Some("peer-tok-secret"), "claude:bob").status, 403);
        assert_eq!(
            restart(Some("owner-tok-secret"), "claude:nobody").status,
            404
        );

        let first = restart(Some("owner-tok-secret"), "claude%3Abob");
        assert_eq!(
            first.status,
            200,
            "{}",
            String::from_utf8_lossy(&first.body)
        );
        let out = first.json_value().unwrap();
        assert_eq!(out["session_id"], "claude:bob");
        assert_eq!(out["restart_count"], 1);
        assert_eq!(out["status"], "running");
        assert!(
            out["prompt"]
                .as_str()
                .unwrap()
                .contains("take up residence in FerroLoop/")
        );
        let second = restart(Some("owner-tok-secret"), "claude:bob")
            .json_value()
            .unwrap();
        assert_eq!(second["restart_count"], 2);

        let listed = get(Some("owner-tok-secret")).json_value().unwrap();
        assert_eq!(listed["sessions"][0]["restart_count"], 2);
        assert_eq!(listed["sessions"][1]["restart_count"], 0);
    }

    #[test]
    fn session_reforge_sends_canonical_prompt() {
        use fl_core::agent::{AgentRole, RegisterAgentArgs};
        use fl_core::store::AgentRegistry;

        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        {
            let store = state.open_store().unwrap();
            store
                .register_agent(RegisterAgentArgs {
                    display_name: "Felicia".into(),
                    email: None,
                    project: "ferroloop".into(),
                    role: AgentRole::Assistant,
                    extra_areas: vec![],
                    create_area: true,
                    replace: true,
                    at: stamp::now(),
                    by: "owner".into(),
                })
                .unwrap();
            store
                .register_agent(RegisterAgentArgs {
                    display_name: "Scribe".into(),
                    email: None,
                    project: "ferroloop".into(),
                    role: AgentRole::Custom("scribe".into()),
                    extra_areas: vec![],
                    create_area: false,
                    replace: true,
                    at: stamp::now(),
                    by: "owner".into(),
                })
                .unwrap();
        }
        assert_eq!(
            api::reforge_role_label(&AgentRole::Custom("scribe".into())),
            "scribe"
        );
        let expected = api::canonical_reforge_prompt("Felicia", "ferroloop", "assistant");
        assert!(expected.contains("AGENT_PERSONA=felicia agent-msg register Felicia --project ferroloop --role assistant --replace"));
        assert!(expected.contains("Co-authored-by: Felicia <felicia@artificialhumanity.io>"));
        assert!(
            api::canonical_reforge_prompt("Scribe", "ferroloop", "scribe")
                .contains(".agents/roles/scribe.md")
        );

        state.enqueue_session_prompt(
            "felicia",
            Some("felicia".into()),
            "do not send after reforge".into(),
            "do not send after reforge".into(),
            "owner".into(),
            Vec::new(),
        );
        let socket = tmp.path().join("reforge.sock");
        install_webhook_route(tmp.path(), "felicia", &socket);
        let lines = collect_webhook_lines(socket, 2);
        let mut frames = state.subscribe();

        let resp = api::with_hydrate_lock(|| {
            handle_http_request(
                &state,
                &HttpRequest::new("POST", "/api/v1/sessions/felicia/clear")
                    .with_header("Authorization", "Bearer owner-tok-secret")
                    .with_json_body(&json!({ "mode": "reforge" })),
            )
        });
        assert_eq!(resp.status, 200, "{}", String::from_utf8_lossy(&resp.body));
        let body = resp.json_value().unwrap();
        assert_eq!(body["ok"], true);
        assert_eq!(body["mode"], "reforge");
        assert_eq!(body["persona"], "felicia");
        assert_eq!(body["prompt"], expected);
        assert!(state.session_queue("felicia").is_empty());

        let frame = frames.try_recv().unwrap();
        assert_eq!(frame.event, "session.cleared");
        assert_eq!(frame.channel, "sessions");
        assert_eq!(frame.data["prompt"], expected);

        let delivered = lines.join().unwrap();
        let first: Value = serde_json::from_str(&delivered[0]).unwrap();
        let second: Value = serde_json::from_str(&delivered[1]).unwrap();
        assert_eq!(first["body"], "/clear");
        assert_eq!(second["body"], expected);

        let alias = handle_http_request(
            &state,
            &HttpRequest::new("POST", "/api/v1/sessions/nobody/clear")
                .with_header("Authorization", "Bearer owner-tok-secret")
                .with_json_body(&json!({ "mode": "rehydrate" })),
        );
        assert_eq!(alias.status, 404);
    }

    #[test]
    fn session_reforge_uses_agent_hydrate_bin_when_set() {
        use fl_core::agent::{AgentRole, RegisterAgentArgs};
        use fl_core::store::AgentRegistry;
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        {
            let store = state.open_store().unwrap();
            store
                .register_agent(RegisterAgentArgs {
                    display_name: "Felicia".into(),
                    email: None,
                    project: "ferroloop".into(),
                    role: AgentRole::Assistant,
                    extra_areas: vec![],
                    create_area: true,
                    replace: true,
                    at: stamp::now(),
                    by: "owner".into(),
                })
                .unwrap();
        }
        let script = tmp.path().join("agent-hydrate");
        fs::write(
            &script,
            "#!/bin/sh\nprintf '%s\\n' '{\"Felicia\":\"HYDRATE FROM BIN\"}'\n",
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let socket = tmp.path().join("hydrate.sock");
        install_webhook_route(tmp.path(), "felicia", &socket);
        let lines = collect_webhook_lines(socket, 2);

        let resp = api::with_hydrate_lock(|| {
            // SAFETY: the hydrate lock serializes writers of FL_HUB_AGENT_HYDRATE_BIN.
            let previous = std::env::var_os("FL_HUB_AGENT_HYDRATE_BIN");
            unsafe {
                std::env::set_var("FL_HUB_AGENT_HYDRATE_BIN", &script);
            }
            let resp = handle_http_request(
                &state,
                &HttpRequest::new("POST", "/api/v1/sessions/felicia/clear")
                    .with_header("Authorization", "Bearer owner-tok-secret")
                    .with_json_body(&json!({ "mode": "rehydrate" })),
            );
            unsafe {
                match previous {
                    Some(value) => std::env::set_var("FL_HUB_AGENT_HYDRATE_BIN", value),
                    None => std::env::remove_var("FL_HUB_AGENT_HYDRATE_BIN"),
                }
            }
            resp
        });
        assert_eq!(resp.status, 200, "{}", String::from_utf8_lossy(&resp.body));
        let body = resp.json_value().unwrap();
        assert_eq!(body["mode"], "reforge");
        assert_eq!(body["prompt"], "HYDRATE FROM BIN");
        let delivered = lines.join().unwrap();
        let second: Value = serde_json::from_str(&delivered[1]).unwrap();
        assert_eq!(second["body"], "HYDRATE FROM BIN");
    }

    #[test]
    fn session_reforge_ignores_hydrate_prompt_for_other_persona() {
        use fl_core::agent::{AgentRole, RegisterAgentArgs};
        use fl_core::store::AgentRegistry;
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        {
            let store = state.open_store().unwrap();
            store
                .register_agent(RegisterAgentArgs {
                    display_name: "Felicia".into(),
                    email: None,
                    project: "ferroloop".into(),
                    role: AgentRole::Assistant,
                    extra_areas: vec![],
                    create_area: true,
                    replace: true,
                    at: stamp::now(),
                    by: "owner".into(),
                })
                .unwrap();
        }
        let expected = api::canonical_reforge_prompt("Felicia", "ferroloop", "assistant");
        let script = tmp.path().join("agent-hydrate");
        fs::write(
            &script,
            "#!/bin/sh\nprintf '%s\\n' '{\"Other\":\"WRONG\"}'\n",
        )
        .unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let socket = tmp.path().join("hydrate-other.sock");
        install_webhook_route(tmp.path(), "felicia", &socket);
        let lines = collect_webhook_lines(socket, 2);

        let resp = api::with_hydrate_lock(|| {
            // SAFETY: the hydrate lock serializes writers of FL_HUB_AGENT_HYDRATE_BIN.
            let previous = std::env::var_os("FL_HUB_AGENT_HYDRATE_BIN");
            unsafe {
                std::env::set_var("FL_HUB_AGENT_HYDRATE_BIN", &script);
            }
            let resp = handle_http_request(
                &state,
                &HttpRequest::new("POST", "/api/v1/sessions/felicia/clear")
                    .with_header("Authorization", "Bearer owner-tok-secret")
                    .with_json_body(&json!({ "mode": "reforge" })),
            );
            unsafe {
                match previous {
                    Some(value) => std::env::set_var("FL_HUB_AGENT_HYDRATE_BIN", value),
                    None => std::env::remove_var("FL_HUB_AGENT_HYDRATE_BIN"),
                }
            }
            resp
        });
        assert_eq!(resp.status, 200, "{}", String::from_utf8_lossy(&resp.body));
        let body = resp.json_value().unwrap();
        assert_eq!(body["prompt"], expected);
        assert!(!body["prompt"].as_str().unwrap().contains("WRONG"));
        let delivered = lines.join().unwrap();
        let second: Value = serde_json::from_str(&delivered[1]).unwrap();
        assert_eq!(second["body"], expected);
    }

    #[test]
    fn session_reforge_hydrate_returns_canonical_when_stdout_stays_open() {
        use fl_core::agent::{AgentRole, RegisterAgentArgs};
        use fl_core::store::AgentRegistry;
        use std::os::unix::fs::PermissionsExt;

        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        {
            let store = state.open_store().unwrap();
            store
                .register_agent(RegisterAgentArgs {
                    display_name: "Felicia".into(),
                    email: None,
                    project: "ferroloop".into(),
                    role: AgentRole::Assistant,
                    extra_areas: vec![],
                    create_area: true,
                    replace: true,
                    at: stamp::now(),
                    by: "owner".into(),
                })
                .unwrap();
        }
        let expected = api::canonical_reforge_prompt("Felicia", "ferroloop", "assistant");
        let script = tmp.path().join("agent-hydrate");
        fs::write(&script, "#!/bin/sh\nsleep 5 &\nexit 0\n").unwrap();
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755)).unwrap();
        let socket = tmp.path().join("hydrate-hang.sock");
        install_webhook_route(tmp.path(), "felicia", &socket);
        let lines = collect_webhook_lines(socket, 2);

        let started = std::time::Instant::now();
        let resp = api::with_hydrate_lock(|| {
            // SAFETY: the hydrate lock serializes writers of FL_HUB_AGENT_HYDRATE_BIN.
            let previous = std::env::var_os("FL_HUB_AGENT_HYDRATE_BIN");
            unsafe {
                std::env::set_var("FL_HUB_AGENT_HYDRATE_BIN", &script);
            }
            let resp = handle_http_request(
                &state,
                &HttpRequest::new("POST", "/api/v1/sessions/felicia/clear")
                    .with_header("Authorization", "Bearer owner-tok-secret")
                    .with_json_body(&json!({ "mode": "reforge" })),
            );
            unsafe {
                match previous {
                    Some(value) => std::env::set_var("FL_HUB_AGENT_HYDRATE_BIN", value),
                    None => std::env::remove_var("FL_HUB_AGENT_HYDRATE_BIN"),
                }
            }
            resp
        });
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_millis(4500),
            "reforge waited {elapsed:?} for a descendant holding hydrate stdout"
        );
        assert_eq!(resp.status, 200, "{}", String::from_utf8_lossy(&resp.body));
        let body = resp.json_value().unwrap();
        assert_eq!(body["prompt"], expected);
        let delivered = lines.join().unwrap();
        let second: Value = serde_json::from_str(&delivered[1]).unwrap();
        assert_eq!(second["body"], expected);
    }

    fn http_call(
        state: &HubState,
        method: &str,
        path: &str,
        bearer: Option<&str>,
        body: Option<&Value>,
    ) -> HttpResponse {
        let mut req = HttpRequest::new(method, path);
        if let Some(token) = bearer {
            req = req.with_header("Authorization", format!("Bearer {token}"));
        }
        if let Some(body) = body {
            req = req.with_json_body(body);
        }
        handle_http_request(state, &req)
    }

    fn response_text(resp: &HttpResponse) -> String {
        String::from_utf8_lossy(&resp.body).into_owned()
    }

    #[test]
    fn http_federation_profile_heartbeat_and_task_queue() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let owner = Some("owner-tok-secret");
        let peer = Some("peer-tok-secret");

        let mint = |label: &str| -> String {
            let resp = http_call(
                &state,
                "POST",
                "/api/v1/nodes/enroll-token",
                owner,
                Some(&json!({ "label": label })),
            );
            resp.json_value().unwrap()["code"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let enroll =
            |body: Value| http_call(&state, "POST", "/api/v1/nodes/enroll", None, Some(&body));

        let bad_kind = enroll(json!({
            "code": mint("bad"), "node_id": "bad-kind", "display_name": "Bad",
            "hostname": "h", "os": "linux", "arch": "x86_64", "environment_kind": "toaster"
        }));
        assert_eq!(bad_kind.status, 400, "{}", response_text(&bad_kind));

        let enrolled = enroll(json!({
            "code": mint("fed"), "node_id": "fed-a", "display_name": "Fed A",
            "hostname": "h", "os": "linux", "arch": "x86_64",
            "environment_kind": "cloud-worker",
            "federated_subsystems": ["ferrowire", "FerroState", "ferrowire"]
        }));
        assert_eq!(enrolled.status, 200, "{}", response_text(&enrolled));
        let token = enrolled.json_value().unwrap()["node_token"]
            .as_str()
            .unwrap()
            .to_string();
        let token = Some(token.as_str());

        let listed = http_call(&state, "GET", "/api/v1/nodes", owner, None);
        let nodes = listed.json_value().unwrap()["nodes"]
            .as_array()
            .unwrap()
            .clone();
        let worker = nodes.iter().find(|n| n["node_id"] == "fed-a").unwrap();
        assert_eq!(worker["environment_kind"], "cloud-worker");
        assert_eq!(
            worker["federated_subsystems"],
            json!(["ferrowire", "ferrostate"])
        );
        let hub = nodes.iter().find(|n| n["role"] == "hub").unwrap();
        assert_eq!(
            hub["federated_subsystems"],
            json!([
                "ferrowire",
                "ferrostate",
                "ferrogate",
                "ferrostep",
                "ferrodeck"
            ])
        );

        // Heartbeat telemetry.
        let beat = http_call(
            &state,
            "POST",
            "/api/v1/nodes/fed-a/heartbeat",
            token,
            Some(
                &json!({ "status": "busy", "active_tasks": 2, "load_avg": 1.5, "capabilities": ["git"] }),
            ),
        );
        assert_eq!(beat.status, 200, "{}", response_text(&beat));
        let beat = beat.json_value().unwrap();
        assert_eq!(beat["status"], "online");
        assert_eq!(beat["reported_status"], "busy");
        assert_eq!(beat["active_tasks"], 2);
        assert_eq!(beat["load_avg"], 1.5);
        for bad in [
            json!({ "status": "sleeping" }),
            json!({ "load_avg": -1 }),
            json!({ "active_tasks": -3 }),
            json!({ "environment_kind": "toaster" }),
        ] {
            let resp = http_call(
                &state,
                "POST",
                "/api/v1/nodes/fed-a/heartbeat",
                token,
                Some(&bad),
            );
            assert_eq!(resp.status, 400, "{bad}: {}", response_text(&resp));
        }

        // Dispatch is owner only.
        let task_body = json!({ "kind": "shell", "command": "cargo test", "project": "ferroloop" });
        let dispatch = |bearer: Option<&str>, node: &str, body: &Value| {
            http_call(
                &state,
                "POST",
                &format!("/api/v1/nodes/{node}/dispatch"),
                bearer,
                Some(body),
            )
        };
        assert_eq!(dispatch(None, "fed-a", &task_body).status, 401);
        assert_eq!(dispatch(token, "fed-a", &task_body).status, 401);
        assert_eq!(dispatch(peer, "fed-a", &task_body).status, 403);
        assert_eq!(dispatch(owner, "nobody", &task_body).status, 404);
        assert_eq!(
            dispatch(owner, "fed-a", &json!({ "command": "  " })).status,
            400
        );
        assert_eq!(
            dispatch(owner, "fed-a", &json!({ "command": 5 })).status,
            400
        );
        let hub_id = hub["node_id"].as_str().unwrap();
        assert_eq!(dispatch(owner, hub_id, &task_body).status, 400);
        let queued = dispatch(owner, "fed-a", &task_body);
        assert_eq!(queued.status, 201, "{}", response_text(&queued));
        let task = queued.json_value().unwrap()["task"].clone();
        assert_eq!(task["status"], "queued");
        assert_eq!(task["command"], "cargo test");
        let task_id = task["task_id"].as_str().unwrap().to_string();

        // Listing: owner and the node's own token only.
        let list = |bearer: Option<&str>, node: &str| {
            http_call(
                &state,
                "GET",
                &format!("/api/v1/nodes/{node}/tasks"),
                bearer,
                None,
            )
        };
        assert_eq!(list(owner, "fed-a").status, 200);
        let own = list(token, "fed-a");
        assert_eq!(
            own.json_value().unwrap()["tasks"][0]["task_id"],
            task_id.as_str()
        );
        assert_eq!(list(peer, "fed-a").status, 403);
        assert_eq!(list(None, "fed-a").status, 401);
        assert_eq!(list(owner, "nobody").status, 404);

        // A different worker's token cannot touch this node's queue.
        let other = enroll(json!({
            "code": mint("other"), "node_id": "fed-b", "display_name": "Fed B",
            "hostname": "h", "os": "linux", "arch": "x86_64"
        }));
        let other_token = other.json_value().unwrap()["node_token"]
            .as_str()
            .unwrap()
            .to_string();
        assert_eq!(list(Some(other_token.as_str()), "fed-a").status, 401);

        // Results.
        let result_path = format!("/api/v1/nodes/fed-a/tasks/{task_id}/result");
        let post_result = |bearer: Option<&str>, path: &str, body: Value| {
            http_call(&state, "POST", path, bearer, Some(&body))
        };
        assert_eq!(
            post_result(
                Some(other_token.as_str()),
                &result_path,
                json!({ "status": "running" })
            )
            .status,
            401
        );
        assert_eq!(
            post_result(token, &result_path, json!({ "status": "queued" })).status,
            400
        );
        assert_eq!(
            post_result(
                token,
                "/api/v1/nodes/fed-a/tasks/t-nope/result",
                json!({ "status": "running" })
            )
            .status,
            404
        );
        let running = post_result(
            token,
            &result_path,
            json!({ "status": "running", "output": "start" }),
        );
        assert_eq!(running.status, 200, "{}", response_text(&running));
        let done = post_result(
            token,
            &result_path,
            json!({ "status": "completed", "output": "ok", "exit_code": 0 }),
        );
        assert_eq!(done.status, 200, "{}", response_text(&done));
        let done = done.json_value().unwrap()["task"].clone();
        assert_eq!(
            (done["status"].as_str(), done["output"].as_str()),
            (Some("completed"), Some("ok"))
        );
        assert_eq!(done["exit_code"], 0);
        assert_eq!(
            post_result(owner, &result_path, json!({ "status": "failed" })).status,
            409
        );

        // A revoked node's token loses the queue.
        assert_eq!(
            http_call(&state, "DELETE", "/api/v1/nodes/fed-a", owner, None).status,
            200
        );
        assert_eq!(list(token, "fed-a").status, 401);
        assert_eq!(dispatch(owner, "fed-a", &task_body).status, 403);
    }

    #[test]
    fn http_heartbeat_telemetry_is_only_taken_from_the_owner_or_the_node_itself() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let owner = Some("owner-tok-secret");
        let peer = Some("peer-tok-secret");
        let code = http_call(
            &state,
            "POST",
            "/api/v1/nodes/enroll-token",
            owner,
            Some(&json!({ "label": "hb" })),
        )
        .json_value()
        .unwrap()["code"]
            .as_str()
            .unwrap()
            .to_string();
        let enrolled = http_call(
            &state,
            "POST",
            "/api/v1/nodes/enroll",
            None,
            Some(&json!({
                "code": code, "node_id": "hb-a", "display_name": "HB A",
                "hostname": "h", "os": "linux", "arch": "x86_64",
                "environment_kind": "cloud-worker", "federated_subsystems": ["ferrowire"]
            })),
        );
        assert_eq!(enrolled.status, 200, "{}", response_text(&enrolled));
        let token = enrolled.json_value().unwrap()["node_token"]
            .as_str()
            .unwrap()
            .to_string();
        let beat = |bearer: Option<&str>, body: Value| {
            let resp = http_call(
                &state,
                "POST",
                "/api/v1/nodes/hb-a/heartbeat",
                bearer,
                Some(&body),
            );
            assert_eq!(resp.status, 200, "{}", response_text(&resp));
            resp.json_value().unwrap()
        };
        let node_row = || {
            let listed = http_call(&state, "GET", "/api/v1/nodes", owner, None);
            let nodes = listed.json_value().unwrap()["nodes"].clone();
            nodes
                .as_array()
                .unwrap()
                .iter()
                .find(|n| n["node_id"] == "hb-a")
                .unwrap()
                .clone()
        };
        let telemetry = json!({
            "status": "busy", "active_tasks": 2, "load_avg": 1.5,
            "environment_kind": "linux-worker", "federated_subsystems": ["ferrostate"],
            "capabilities": ["gpu"], "labels": ["rack-1"]
        });
        let own = beat(Some(token.as_str()), telemetry.clone());
        assert_eq!(own["reported_status"], "busy");
        let before = node_row();
        assert_eq!(before["environment_kind"], "linux-worker");
        assert_eq!(before["federated_subsystems"], json!(["ferrostate"]));
        assert_eq!(before["capabilities"], json!(["gpu"]));
        assert_eq!(before["labels"], json!(["rack-1"]));

        // A peer's heartbeat keeps the node alive and changes nothing it reports.
        std::thread::sleep(Duration::from_millis(20));
        let forged = json!({
            "status": "draining", "active_tasks": 9, "load_avg": 8.0,
            "environment_kind": "ai-lab", "federated_subsystems": ["ferrodeck"],
            "capabilities": ["forged"], "labels": ["forged"]
        });
        let by_peer = beat(peer, forged.clone());
        assert!(
            by_peer["last_seen_at_ms"].as_u64() > before["last_seen_at_ms"].as_u64(),
            "a peer heartbeat must still count as liveness"
        );
        let after = node_row();
        for field in [
            "reported_status",
            "active_tasks",
            "load_avg",
            "environment_kind",
            "federated_subsystems",
            "capabilities",
            "labels",
        ] {
            assert_eq!(after[field], before[field], "{field}");
        }

        // The owner may set them.
        let by_owner = beat(owner, forged);
        assert_eq!(by_owner["reported_status"], "draining");
        let after = node_row();
        assert_eq!(
            (after["active_tasks"].clone(), after["load_avg"].clone()),
            (json!(9), json!(8.0))
        );
        assert_eq!(after["environment_kind"], "ai-lab");
        assert_eq!(after["federated_subsystems"], json!(["ferrodeck"]));
        assert_eq!(after["capabilities"], json!(["forged"]));
        assert_eq!(after["labels"], json!(["forged"]));

        // The node's own bearer sets them too.
        beat(
            Some(token.as_str()),
            json!({ "capabilities": ["gpu", "cpu"], "labels": ["rack-2"] }),
        );
        let after = node_row();
        assert_eq!(after["capabilities"], json!(["gpu", "cpu"]));
        assert_eq!(after["labels"], json!(["rack-2"]));
    }

    #[test]
    fn http_runtime_matrix_and_probe() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let owner = Some("owner-tok-secret");
        let peer = Some("peer-tok-secret");

        assert_eq!(
            http_call(&state, "GET", "/api/v1/runtimes/matrix", None, None).status,
            401
        );
        // Probing spawns CLIs, so it is owner only for GET as well as POST.
        assert_eq!(
            http_call(&state, "GET", "/api/v1/runtimes/matrix", peer, None).status,
            403
        );
        let matrix = http_call(&state, "GET", "/api/v1/runtimes/matrix", owner, None);
        assert_eq!(matrix.status, 200, "{}", response_text(&matrix));
        let matrix = matrix.json_value().unwrap();
        let names: Vec<_> = matrix["cli_runtimes"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(names, ["claude", "codex", "grok", "agy", "muse"]);
        assert_eq!(matrix["vault_providers"].as_array().unwrap().len(), 5);
        assert!(
            matrix["vault_providers"]
                .as_array()
                .unwrap()
                .iter()
                .all(|p| p["status"] == "missing")
        );
        let engines: Vec<_> = matrix["local_engines"]
            .as_array()
            .unwrap()
            .iter()
            .map(|e| e["name"].as_str().unwrap().to_string())
            .collect();
        assert_eq!(engines, ["ollama", "lemonade-8000", "lemonade-8097"]);

        // Provision one secret; the matrix reports it and never the value.
        let set = http_call(
            &state,
            "POST",
            "/api/v1/gate/secrets",
            owner,
            Some(&json!({ "name": "OPENAI_API_KEY", "value": "sk-matrix-secret-value" })),
        );
        assert_eq!(set.status, 200, "{}", response_text(&set));
        let probe = http_call(
            &state,
            "POST",
            "/api/v1/runtimes/probe",
            owner,
            Some(&json!({ "target": "vault" })),
        );
        assert_eq!(probe.status, 200, "{}", response_text(&probe));
        assert!(!response_text(&probe).contains("sk-matrix-secret-value"));
        let probe = probe.json_value().unwrap();
        assert!(probe["cli_runtimes"].as_array().unwrap().is_empty());
        assert!(probe["local_engines"].as_array().unwrap().is_empty());
        let openai = probe["vault_providers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["provider"] == "openai")
            .unwrap();
        assert_eq!(openai["status"], "ready");

        assert_eq!(
            http_call(&state, "POST", "/api/v1/runtimes/probe", peer, None).status,
            403
        );
        assert_eq!(
            http_call(&state, "POST", "/api/v1/runtimes/probe", None, None).status,
            401
        );
        for bad in [json!({ "target": "bogus" }), json!({ "target": 5 })] {
            let resp = http_call(&state, "POST", "/api/v1/runtimes/probe", owner, Some(&bad));
            assert_eq!(resp.status, 400, "{}", response_text(&resp));
        }
    }

    #[test]
    fn http_runtime_matrix_get_does_not_create_the_vault_key() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let key = fl_gate::resolve_master_key_path(Some(tmp.path()));
        assert!(!key.exists());
        let matrix = http_call(
            &state,
            "GET",
            "/api/v1/runtimes/matrix",
            Some("owner-tok-secret"),
            None,
        );
        assert_eq!(matrix.status, 200, "{}", response_text(&matrix));
        assert!(!key.exists(), "a read created the vault master key");
    }

    #[test]
    fn http_nodes_enrollment_heartbeat_and_revoke() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let owner = Some("owner-tok-secret");
        let peer = Some("peer-tok-secret");

        let unauth = http_call(&state, "GET", "/api/v1/nodes", None, None);
        assert_eq!(unauth.status, 401, "{}", response_text(&unauth));

        let owner_list = http_call(&state, "GET", "/api/v1/nodes", owner, None);
        assert_eq!(owner_list.status, 200, "{}", response_text(&owner_list));
        let owner_raw = response_text(&owner_list);
        assert!(!owner_raw.contains("token_hash"), "{owner_raw}");
        let owner_json = owner_list.json_value().unwrap();
        let hub = owner_json["nodes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|node| node["role"].as_str() == Some("hub"))
            .expect("hub node");
        assert_eq!(hub["status"], "online");
        assert_eq!(
            hub["listen_addr"].as_str(),
            Some(state.config.listen.as_str())
        );
        assert_eq!(hub["hostname"], local_hostname());
        assert_eq!(hub["os"], std::env::consts::OS);
        assert_eq!(hub["arch"], std::env::consts::ARCH);
        assert!(hub["capabilities"].is_array());
        let hub_id = hub["node_id"].as_str().unwrap().to_string();
        assert_eq!(owner_json["nodes"].as_array().unwrap().len(), 1);

        let hub_code_resp = http_call(&state, "POST", "/api/v1/nodes/enroll-token", owner, None);
        assert_eq!(
            hub_code_resp.status,
            200,
            "{}",
            response_text(&hub_code_resp)
        );
        let hub_code = hub_code_resp.json_value().unwrap()["code"]
            .as_str()
            .unwrap()
            .to_string();
        let over_hub = http_call(
            &state,
            "POST",
            "/api/v1/nodes/enroll",
            None,
            Some(&json!({
                "code": hub_code,
                "node_id": hub_id,
                "display_name": "Not the hub",
                "hostname": "worker-host",
                "os": "linux",
                "arch": "x86_64"
            })),
        );
        assert_eq!(over_hub.status, 400, "{}", response_text(&over_hub));
        let spare_after_hub = http_call(
            &state,
            "POST",
            "/api/v1/nodes/enroll",
            None,
            Some(&json!({
                "code": hub_code,
                "node_id": "worker-after-hub",
                "display_name": "After Hub",
                "hostname": "worker-host",
                "os": "linux",
                "arch": "x86_64"
            })),
        );
        assert_eq!(
            spare_after_hub.status,
            200,
            "{}",
            response_text(&spare_after_hub)
        );

        let peer_list = http_call(&state, "GET", "/api/v1/nodes", peer, None);
        assert_eq!(peer_list.status, 200, "{}", response_text(&peer_list));

        let peer_mint = http_call(
            &state,
            "POST",
            "/api/v1/nodes/enroll-token",
            peer,
            Some(&json!({ "label": "mac", "ttl_secs": 600 })),
        );
        assert_eq!(peer_mint.status, 403, "{}", response_text(&peer_mint));
        assert!(response_text(&peer_mint).contains("owner authority required"));

        let labeled = http_call(
            &state,
            "POST",
            "/api/v1/nodes/enroll-token",
            owner,
            Some(&json!({ "label": "mac", "ttl_secs": 600 })),
        );
        assert_eq!(labeled.status, 200, "{}", response_text(&labeled));
        let labeled_json = labeled.json_value().unwrap();
        let labeled_code = labeled_json["code"].as_str().unwrap().to_string();
        let join_command = labeled_json["join_command"].as_str().unwrap();
        assert!(join_command.contains("fl hub join"), "{join_command}");
        assert!(join_command.contains("--token"), "{join_command}");
        assert!(join_command.contains(&labeled_code), "{join_command}");
        assert!(join_command.contains("--label"), "{join_command}");

        let blank = http_call(&state, "POST", "/api/v1/nodes/enroll-token", owner, None);
        assert_eq!(blank.status, 200, "{}", response_text(&blank));
        let blank_json = blank.json_value().unwrap();
        assert_eq!(blank_json["ttl_secs"], 600);
        let blank_code = blank_json["code"].as_str().unwrap().to_string();

        let worker_body = json!({
            "code": blank_code,
            "node_id": "worker-a",
            "display_name": "Worker A",
            "hostname": "worker-host",
            "os": "linux",
            "arch": "x86_64",
            "listen_addr": null,
            "capabilities": ["git", "tmux"],
            "labels": ["bench"]
        });
        let enrolled = http_call(
            &state,
            "POST",
            "/api/v1/nodes/enroll",
            None,
            Some(&worker_body),
        );
        assert_eq!(enrolled.status, 200, "{}", response_text(&enrolled));
        let enrolled_json = enrolled.json_value().unwrap();
        assert_eq!(enrolled_json["node_id"], "worker-a");
        assert_eq!(
            enrolled_json["hub_url"],
            format!("http://{}", state.config.listen)
        );
        let node_token = enrolled_json["node_token"].as_str().unwrap().to_string();
        assert!(!node_token.is_empty());

        let again = http_call(
            &state,
            "POST",
            "/api/v1/nodes/enroll",
            None,
            Some(&worker_body),
        );
        assert_eq!(again.status, 409, "{}", response_text(&again));
        assert!(response_text(&again).contains("already used"));

        let listed = http_call(&state, "GET", "/api/v1/nodes", owner, None);
        assert_eq!(listed.status, 200, "{}", response_text(&listed));
        assert!(!response_text(&listed).contains("token_hash"));
        let listed_nodes = listed.json_value().unwrap()["nodes"]
            .as_array()
            .unwrap()
            .clone();
        assert!(listed_nodes.iter().any(|node| node["node_id"] == hub_id));
        let worker = listed_nodes
            .iter()
            .find(|node| node["node_id"] == "worker-a")
            .expect("enrolled worker");
        assert_eq!(worker["capabilities"], json!(["git", "tmux"]));

        let node_get = http_call(
            &state,
            "GET",
            "/api/v1/nodes",
            Some(node_token.as_str()),
            None,
        );
        assert_eq!(node_get.status, 401, "{}", response_text(&node_get));

        let beat = http_call(
            &state,
            "POST",
            "/api/v1/nodes/worker-a/heartbeat",
            Some(node_token.as_str()),
            Some(&json!({ "capabilities": ["muse"] })),
        );
        assert_eq!(beat.status, 200, "{}", response_text(&beat));
        let beat_json = beat.json_value().unwrap();
        assert_eq!(beat_json["node_id"], "worker-a");
        assert_eq!(beat_json["status"], "online");
        assert!(beat_json["last_seen_at_ms"].as_u64().unwrap() > 0);

        let owner_beat = http_call(
            &state,
            "POST",
            "/api/v1/nodes/worker-a/heartbeat",
            owner,
            None,
        );
        assert_eq!(owner_beat.status, 200, "{}", response_text(&owner_beat));
        let peer_beat = http_call(
            &state,
            "POST",
            "/api/v1/nodes/worker-a/heartbeat",
            peer,
            None,
        );
        assert_eq!(peer_beat.status, 200, "{}", response_text(&peer_beat));

        let missing_beat = http_call(
            &state,
            "POST",
            "/api/v1/nodes/missing-node/heartbeat",
            owner,
            None,
        );
        assert_eq!(missing_beat.status, 404, "{}", response_text(&missing_beat));

        let after_beat = http_call(&state, "GET", "/api/v1/nodes", owner, None);
        let after_nodes = after_beat.json_value().unwrap()["nodes"]
            .as_array()
            .unwrap()
            .clone();
        let worker = after_nodes
            .iter()
            .find(|node| node["node_id"] == "worker-a")
            .expect("worker after heartbeat");
        assert_eq!(worker["capabilities"], json!(["muse"]));

        let wrong = http_call(
            &state,
            "POST",
            "/api/v1/nodes/worker-a/heartbeat",
            Some("not-the-token"),
            None,
        );
        assert_eq!(wrong.status, 401, "{}", response_text(&wrong));

        let deny_hub = http_call(
            &state,
            "DELETE",
            &format!("/api/v1/nodes/{hub_id}"),
            owner,
            None,
        );
        assert_eq!(deny_hub.status, 400, "{}", response_text(&deny_hub));
        assert!(response_text(&deny_hub).contains("hub"));
        let still = http_call(&state, "GET", "/api/v1/nodes", owner, None);
        let still_nodes = still.json_value().unwrap()["nodes"]
            .as_array()
            .unwrap()
            .clone();
        assert!(still_nodes.iter().any(|node| node["node_id"] == hub_id));

        let removed = http_call(&state, "DELETE", "/api/v1/nodes/worker-a", owner, None);
        assert_eq!(removed.status, 200, "{}", response_text(&removed));
        let removed_json = removed.json_value().unwrap();
        assert_eq!(removed_json["revoked"], true);
        assert_eq!(removed_json["node_id"], "worker-a");
        let hidden = http_call(&state, "GET", "/api/v1/nodes", owner, None);
        let hidden_nodes = hidden.json_value().unwrap()["nodes"]
            .as_array()
            .unwrap()
            .clone();
        assert!(
            hidden_nodes
                .iter()
                .all(|node| node["node_id"] != "worker-a")
        );
        assert!(hidden_nodes.iter().any(|node| node["node_id"] == hub_id));

        let revoked_beat = http_call(
            &state,
            "POST",
            "/api/v1/nodes/worker-a/heartbeat",
            Some(node_token.as_str()),
            None,
        );
        assert_eq!(revoked_beat.status, 403, "{}", response_text(&revoked_beat));
        assert!(response_text(&revoked_beat).contains("revoked"));

        let second_body = json!({
            "code": labeled_code,
            "node_id": "worker-b",
            "display_name": "Worker B",
            "hostname": "other-host",
            "os": "linux",
            "arch": "aarch64",
            "capabilities": ["git"],
            "labels": ["edge"]
        });
        let second = http_call(
            &state,
            "POST",
            "/api/v1/nodes/enroll",
            None,
            Some(&second_body),
        );
        assert_eq!(second.status, 200, "{}", response_text(&second));
        let peer_delete = http_call(&state, "DELETE", "/api/v1/nodes/worker-b", peer, None);
        assert_eq!(peer_delete.status, 403, "{}", response_text(&peer_delete));
        assert!(response_text(&peer_delete).contains("owner authority required"));
        let kept = http_call(&state, "GET", "/api/v1/nodes", owner, None);
        let kept_nodes = kept.json_value().unwrap()["nodes"]
            .as_array()
            .unwrap()
            .clone();
        assert!(kept_nodes.iter().any(|node| node["node_id"] == "worker-b"));

        let expired_code = {
            let store = state.open_store().unwrap();
            mint_enroll_token(&store, None, 60, "http://127.0.0.1:9", 0)
                .unwrap()
                .code
        };
        let expired_body = json!({
            "code": expired_code,
            "node_id": "worker-expired",
            "display_name": "Expired",
            "hostname": "old-host",
            "os": "linux",
            "arch": "x86_64"
        });
        let expired = http_call(
            &state,
            "POST",
            "/api/v1/nodes/enroll",
            None,
            Some(&expired_body),
        );
        assert_eq!(expired.status, 401, "{}", response_text(&expired));
        assert!(response_text(&expired).contains("expired"));

        let wrong_code = http_call(
            &state,
            "POST",
            "/api/v1/nodes/enroll",
            None,
            Some(&json!({
                "code": "not-a-real-code",
                "node_id": "worker-bad-code",
                "display_name": "Bad Code",
                "hostname": "worker-host",
                "os": "linux",
                "arch": "x86_64"
            })),
        );
        assert_eq!(wrong_code.status, 401, "{}", response_text(&wrong_code));
        assert!(response_text(&wrong_code).contains("invalid"));
    }

    #[test]
    fn http_enroll_local_hostname_before_get_rejects_and_keeps_code() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let owner = Some("owner-tok-secret");
        let minted = http_call(&state, "POST", "/api/v1/nodes/enroll-token", owner, None);
        assert_eq!(minted.status, 200, "{}", response_text(&minted));
        let code = minted.json_value().unwrap()["code"]
            .as_str()
            .unwrap()
            .to_string();
        let host_id = local_hostname();
        let rejected = http_call(
            &state,
            "POST",
            "/api/v1/nodes/enroll",
            None,
            Some(&json!({
                "code": code,
                "node_id": host_id,
                "display_name": "Taken Host",
                "hostname": "worker-host",
                "os": "linux",
                "arch": "x86_64"
            })),
        );
        assert_eq!(rejected.status, 400, "{}", response_text(&rejected));

        let spare_id = if host_id.eq_ignore_ascii_case("worker-after-host") {
            "worker-after-host-b"
        } else {
            "worker-after-host"
        };
        let enrolled = http_call(
            &state,
            "POST",
            "/api/v1/nodes/enroll",
            None,
            Some(&json!({
                "code": code,
                "node_id": spare_id,
                "display_name": "Spare Worker",
                "hostname": "worker-host",
                "os": "linux",
                "arch": "x86_64"
            })),
        );
        assert_eq!(enrolled.status, 200, "{}", response_text(&enrolled));

        let listed = http_call(&state, "GET", "/api/v1/nodes", owner, None);
        assert_eq!(listed.status, 200, "{}", response_text(&listed));
        let nodes = listed.json_value().unwrap()["nodes"]
            .as_array()
            .unwrap()
            .clone();
        assert!(nodes.iter().any(|node| node["role"] == "hub"));
    }

    // ---- Track 1 session control: interrupt, model, bulk-action, commands -----------------

    /// Add `route` for `persona` to the route table under `home` (keeps earlier entries).
    fn install_route(home: &std::path::Path, persona: &str, route: fl_wire::identity::VendorRoute) {
        use fl_core::at::At;
        use fl_wire::identity::RouteTable;

        let path = home.join(".cache").join("agent-bus").join("routes.json");
        let mut routes = RouteTable::load(Some(&path));
        routes.upsert(persona, route, At::from_unix_millis(1));
        routes.save(Some(&path)).unwrap();
    }

    fn muse_route(session_id: &str, tmux_target: Option<&str>) -> fl_wire::identity::VendorRoute {
        fl_wire::identity::VendorRoute::Muse {
            session_id: session_id.into(),
            cwd: None,
            tmux_target: tmux_target.map(str::to_string),
            tmux_pane: None,
        }
    }

    fn muse_pane(session_id: &str, pane: &str) -> VendorRoute {
        VendorRoute::Muse {
            session_id: session_id.into(),
            cwd: None,
            tmux_target: None,
            tmux_pane: Some(pane.into()),
        }
    }

    fn webhook_route(socket: &std::path::Path) -> fl_wire::identity::VendorRoute {
        fl_wire::identity::VendorRoute::Webhook {
            socket_path: socket.to_path_buf(),
        }
    }

    fn call(state: &HubState, method: &str, path: &str, token: &str, body: &Value) -> HttpResponse {
        handle_http_request(state, &authed(method, path, token, body))
    }

    const OWNER: &str = "owner-tok-secret";
    const PEER: &str = "peer-tok-secret";

    fn error_text(resp: &HttpResponse) -> String {
        resp.json_value().unwrap()["error"]
            .as_str()
            .unwrap_or_default()
            .to_string()
    }

    #[test]
    fn interrupt_route_never_uses_a_reused_window_when_a_pane_is_registered() {
        use fl_wire::identity::VendorRoute;

        let _lock = TMUX_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TempDir::new().unwrap();
        let tmux = FakeTmux::install_with_dead_pane(tmp.path(), "%13");
        let env = lifecycle::LifecycleEnv {
            home_override: Some(tmp.path()),
            spawn_runtime: true,
        };
        // Both window names now resolve to %12. Only %11 is still the original pane.
        for pane in ["%11", "%13"] {
            for route in [
                VendorRoute::Muse {
                    session_id: "original".into(),
                    cwd: None,
                    tmux_target: Some("muse:ada".into()),
                    tmux_pane: Some(pane.into()),
                },
                VendorRoute::Grok {
                    session_id: "original".into(),
                    cwd: None,
                    tmux_target: Some("Ada:grok".into()),
                    tmux_pane: Some(pane.into()),
                },
            ] {
                tmux.forget();
                let result = session_actions::interrupt_route(&env, &route, None);
                let log = tmux.log();
                if pane == "%11" {
                    assert_eq!(result.unwrap(), "tmux-send-keys");
                    assert!(log.contains("send-keys -t %11 Escape"), "{log}");
                } else {
                    assert!(result.is_err(), "{log}");
                    assert!(!log.contains("send-keys"), "{log}");
                }
                assert!(
                    !log.contains("muse:ada") && !log.contains("Ada:grok"),
                    "{log}"
                );
            }
        }
    }

    #[test]
    fn interrupt_endpoint_keeps_each_accepted_registration_on_a_reused_native_id() {
        for teardown in [false, true] {
            let tmp = TempDir::new().unwrap();
            let state = test_hub_state(&tmp);
            let stop = || {
                call(
                    &state,
                    "POST",
                    "/api/v1/sessions/ada/interrupt",
                    OWNER,
                    &json!({}),
                )
            };
            for pane in ["%11", "%12"] {
                install_route(tmp.path(), "ada", muse_pane("one", pane));
                api::stub_prompt_transport(Ok(()));
                let sent = post_prompt(
                    &state,
                    "ada",
                    OWNER,
                    None,
                    &json!({"prompt":"send","send_now":true}),
                );
                assert_eq!(sent["delivered"], true);
            }
            if teardown {
                assert_eq!(
                    decommission_as(&state, OWNER, "one", "teardown").status,
                    200
                );
            } else {
                assert_eq!(stop().status, 200);
            }
            assert!(state.is_session_busy_from_turns("one", &[]));
            let idle =
                serde_json::from_value(json!({"index":0,"role":"assistant","content":"done"}))
                    .unwrap();
            assert!(state.is_session_busy_from_turns("one", &[idle]));
            install_route(tmp.path(), "ada", muse_pane("one", "%11"));
            assert_eq!(stop().status, 200);
            assert!(!state.is_session_busy_from_turns("one", &[]));
        }
    }

    #[test]
    fn interrupt_endpoint_does_not_follow_a_changed_claude_key_file() {
        let _lock = TMUX_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let _tmux = FakeTmux::install(tmp.path());
        let _listener = install_claude_tmux_route(tmp.path(), "felicity");
        let pane = |id| {
            fs::write(
                tmp.path().join("felicity.key"),
                json!({"peerToken":"tok-hub","tmux":format!("Felicity:@12.%{id}")}).to_string(),
            )
            .unwrap()
        };
        let stop = || {
            call(
                &state,
                "POST",
                "/api/v1/sessions/felicity/interrupt",
                OWNER,
                &json!({}),
            )
        };
        pane(11);
        api::stub_prompt_transport(Ok(()));
        let sent = post_prompt(
            &state,
            "felicity",
            OWNER,
            None,
            &json!({"prompt":"send","send_now":true}),
        );
        assert_eq!(sent["delivered"], true);
        pane(12);
        assert_eq!(stop().status, 409);
        assert!(state.is_session_busy_from_turns("cs-felicity", &[]));
        pane(11);
        assert_eq!(stop().status, 200);
        assert!(!state.is_session_busy_from_turns("cs-felicity", &[]));
    }

    fn assert_stale_interrupt_refused(original_id: &str) {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        install_route(tmp.path(), "ada", muse_pane(original_id, "%11"));
        let listed = call(&state, "GET", "/api/v1/sessions", OWNER, &json!({}));
        let snapshot = listed.json_value().unwrap();
        let selected = snapshot["sessions"][0]["id"].as_str().unwrap();
        assert_eq!(selected, original_id);
        let url = format!("/api/v1/sessions/{selected}/interrupt");

        // The route changes after selection, without a Deck refresh before Stop.
        let successor = muse_pane("next", "%12");
        install_route(tmp.path(), "ada", successor.clone());
        state.mark_session_in_flight_from_turns("next", &[]);
        let mut frames = state.subscribe();
        let stop = |body| call(&state, "POST", &url, OWNER, &body);
        let refused = stop(json!({"require_exact_native_id": true}));
        assert_eq!(session_actions::LAST_INTERRUPT.take(), None);
        assert_eq!(refused.status, 404);
        assert!(state.is_session_busy_from_turns("next", &[]));
        assert!(frames.try_recv().is_err());

        // Legacy callers can still address the same route by persona or vendor alias.
        let legacy = stop(json!({}));
        assert_eq!(legacy.status, 200);
        assert_eq!(legacy.json_value().unwrap()["session_id"], "next");
        assert_eq!(session_actions::LAST_INTERRUPT.take(), Some(successor));
        assert!(!state.is_session_busy_from_turns("next", &[]));
    }

    #[test]
    fn interrupt_endpoint_exact_id_never_falls_back_to_persona() {
        assert_stale_interrupt_refused("ada");
    }

    #[test]
    fn interrupt_endpoint_exact_id_never_falls_back_to_prefixed_alias() {
        assert_stale_interrupt_refused("muse-next");
    }

    #[test]
    fn interrupt_endpoint_exact_id_requires_a_native_match_before_dispatch() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let url = "/api/v1/sessions/muse-ada/interrupt";
        let stop = |body| call(&state, "POST", url, OWNER, &body);
        let exact = json!({"require_exact_native_id": true, "reason": "stuck"});
        // A provisional window ID alone cannot prove a native identity.
        install_route(tmp.path(), "ada", muse_pane("", "%11"));
        assert_eq!(stop(exact.clone()).status, 404);
        assert_eq!(stop(json!({"require_exact_native_id": "true"})).status, 400);
        assert_eq!(session_actions::LAST_INTERRUPT.take(), None);

        let selected = muse_pane("muse-ada", "%12");
        install_route(tmp.path(), "ada", selected.clone());
        install_route(tmp.path(), "bob", muse_pane("ada", "%13"));
        let mut frames = state.subscribe();
        let accepted = stop(exact);
        assert_eq!(accepted.status, 200);
        assert_eq!(session_actions::LAST_INTERRUPT.take(), Some(selected));
        assert_eq!(accepted.json_value().unwrap()["session_id"], "muse-ada");
        let frame = frames.try_recv().unwrap();
        assert_eq!(frame.data["session_id"], "muse-ada");
        assert_eq!(frame.data["reason"], "stuck");
    }

    #[test]
    fn interrupt_endpoint_never_clears_a_legacy_native_key_through_a_persona_alias() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        state.mark_session_in_flight_from_turns("one", &[]);
        install_route(tmp.path(), "one", muse_pane("two", "%12"));
        let stop = call(
            &state,
            "POST",
            "/api/v1/sessions/two/interrupt",
            OWNER,
            &json!({}),
        );
        assert_eq!(stop.status, 200);
        assert!(state.is_session_busy_from_turns("one", &[]));
        assert_eq!(
            decommission_as(&state, OWNER, "two", "teardown").status,
            200
        );
        assert!(state.is_session_busy_from_turns("one", &[]));
    }

    #[test]
    fn interrupt_endpoint_pins_compact_and_bridge_before_transport() {
        for bridge in [false, true] {
            for outcome in ["accepted", "refused", "uncertain", "replaced"] {
                let tmp = TempDir::new().unwrap();
                let state = test_hub_state(&tmp);
                install_wire_bridge(tmp.path());
                install_route(tmp.path(), "felicity", muse_pane("one", "%11"));
                let home = tmp.path().to_owned();
                let replace = move || {
                    install_route(&home, "felicity", muse_pane("new", "%13"));
                    install_route(&home, "one", muse_pane("two", "%12"));
                };
                match outcome {
                    "accepted" => api::stub_prompt_transport(Ok(())),
                    "replaced" => api::stub_prompt_transport_with(move || {
                        replace();
                        Ok(())
                    }),
                    "refused" => api::before_prompt_lookup(replace),
                    _ => api::stub_prompt_transport(Err("lost receipt".into())),
                }
                let response = if bridge {
                    call(
                        &state,
                        "POST",
                        "/api/v1/gate/bridges/bridge-hook/webhook",
                        OWNER,
                        &json!({"bridge_id":"ignored","sender_id":"u1","channel_id":"chan","content":"work"}),
                    )
                } else {
                    call(
                        &state,
                        "POST",
                        "/api/v1/sessions/bulk-action",
                        OWNER,
                        &json!({"action":"compact"}),
                    )
                };
                assert_eq!(response.status, 200, "{}", error_text(&response));
                let receipt = response.json_value().unwrap();
                let delivered = if bridge {
                    &receipt["delivered"]
                } else {
                    &receipt["results"][0]["ok"]
                };
                assert_eq!(delivered, &(outcome == "accepted"), "{receipt}");
                if outcome == "replaced" {
                    let stop = call(
                        &state,
                        "POST",
                        "/api/v1/sessions/two/interrupt",
                        OWNER,
                        &json!({}),
                    );
                    assert_eq!(stop.status, 200);
                }
                assert_eq!(
                    state.is_session_busy_from_turns("one", &[]),
                    outcome != "refused"
                );
                assert_eq!(
                    recovery_items(&state).len(),
                    usize::from(matches!(outcome, "uncertain" | "replaced"))
                );
            }
        }
    }

    #[test]
    fn interrupt_endpoint_keeps_other_registrations_and_unconfirmed_receipts() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let stop = |name| {
            call(
                &state,
                "POST",
                &format!("/api/v1/sessions/{name}/interrupt"),
                OWNER,
                &json!({}),
            )
        };
        install_route(tmp.path(), "ada", muse_pane("shared", "%11"));
        let body = json!({"prompt":"first", "send_now":true});
        api::stub_prompt_transport(Ok(()));
        let sent = post_prompt(&state, "ada", OWNER, None, &body);
        assert_eq!(sent["delivered"], true, "{sent}");
        install_route(tmp.path(), "bob", muse_pane("shared", "%12"));
        assert_eq!(stop("bob").status, 200);
        assert!(state.is_session_busy_from_turns("shared", &[]));
        install_route(tmp.path(), "ada", muse_pane("shared", "%13"));
        assert_eq!(stop("ada").status, 200);
        assert!(state.is_session_busy_from_turns("shared", &[]));
        install_route(tmp.path(), "ada", muse_pane("shared", "%11"));
        api::stub_prompt_transport(Err("lost receipt".into()));
        let uncertain = post_prompt(&state, "ada", OWNER, None, &body);
        assert_eq!(uncertain["delivery_stage"], "unconfirmed", "{uncertain}");
        let marker = recovery_items(&state).remove(0);
        assert_eq!(stop("ada").status, 200);
        assert_eq!(recovery_items(&state), std::slice::from_ref(&marker));
        assert!((200..300).contains(&dismiss(&state, &marker, OWNER)));
        assert!(!state.is_session_busy_from_turns("shared", &[]));

        // Admit both owners before the shared native ID becomes ambiguous.
        install_route(tmp.path(), "ada", muse_pane("away", "%11"));
        api::stub_prompt_transport(Ok(()));
        assert_eq!(
            post_prompt(&state, "bob", OWNER, None, &body)["delivered"],
            true
        );
        install_route(tmp.path(), "bob", muse_pane("away", "%12"));
        install_route(tmp.path(), "ada", muse_pane("shared", "%11"));
        api::stub_prompt_transport(Ok(()));
        assert_eq!(
            post_prompt(&state, "ada", OWNER, None, &body)["delivered"],
            true
        );
        install_route(tmp.path(), "bob", muse_pane("shared", "%12"));
        assert_eq!(stop("ada").status, 200);
        assert!(state.is_session_busy_from_turns("shared", &[]));
        assert_eq!(stop("bob").status, 200);
        assert!(!state.is_session_busy_from_turns("shared", &[]));

        state.mark_session_in_flight_from_turns("shared", &[]);
        assert_eq!(stop("bob").status, 200);
        assert_eq!(stop("ada").status, 200);
        assert!(state.is_session_busy_from_turns("shared", &[]));
    }

    #[test]
    fn interrupt_endpoint_refuses_window_only_routes_and_concurrent_sends() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let stop = || {
            call(
                &state,
                "POST",
                "/api/v1/sessions/ada/interrupt",
                OWNER,
                &json!({}),
            )
        };
        state.mark_session_in_flight_from_turns("native", &[]);
        install_route(tmp.path(), "ada", muse_route("native", Some("muse:ada")));
        assert_eq!(stop().status, 502);
        install_route(tmp.path(), "ada", muse_pane("native", "%11"));
        let target = api::resolve_prompt_target(&state, &Default::default(), "native");
        let claim = state.claim_direct_prompt(&target, true).unwrap().unwrap();
        assert_eq!(stop().status, 409);
        assert!(state.is_session_busy_from_turns("native", &[]));
        drop(claim);
        assert_eq!(stop().status, 200);
        assert!(!state.is_session_busy_from_turns("native", &[]));
    }

    #[test]
    fn interrupt_endpoint_gates_resolves_and_reports_the_method() {
        // The route names a tmux pane; holding the fake keeps any pane call out of other tests.
        let _lock = TMUX_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let tmux = FakeTmux::install(tmp.path());
        install_route(tmp.path(), "ada", muse_pane("ms-ada", "%11"));
        let url = "/api/v1/sessions/ada/interrupt";

        let unauth = handle_http_request(
            &state,
            &HttpRequest::new("POST", url).with_json_body(&json!({})),
        );
        assert_eq!(unauth.status, 401);

        let unknown = call(
            &state,
            "POST",
            "/api/v1/sessions/nobody/interrupt",
            OWNER,
            &json!({}),
        );
        assert_eq!(unknown.status, 404, "{}", error_text(&unknown));

        // Mark the session busy, so the interrupt has a flag to clear.
        state.mark_session_in_flight_from_turns("ms-ada", &[]);
        assert!(state.is_session_busy_from_turns("ms-ada", &[]));
        let mut frames = state.subscribe();

        let ok = call(&state, "POST", url, OWNER, &json!({ "reason": "stuck" }));
        assert_eq!(ok.status, 200, "{}", error_text(&ok));
        assert_eq!(
            ok.json_value().unwrap(),
            json!({
                "session_id": "ms-ada",
                "interrupted": true,
                "vendor": "muse",
                "method": "noop-test",
            })
        );
        assert!(!state.is_session_busy_from_turns("ms-ada", &[]));
        let frame = frames.try_recv().unwrap();
        assert_eq!(
            (frame.channel.as_str(), frame.event.as_str()),
            ("sessions", "session.interrupted")
        );
        assert_eq!(frame.data["reason"], "stuck");
        assert_eq!(frame.data["persona"], "ada");

        // `{}`, an empty body, a null reason and the canonical id all work.
        for (token, target, req_body) in [
            (OWNER, "ada", Some(json!({}))),
            (OWNER, "ms-ada", None),
            (OWNER, "ada", Some(json!({ "reason": null }))),
        ] {
            let mut req = HttpRequest::new("POST", format!("/api/v1/sessions/{target}/interrupt"))
                .with_header("Authorization", format!("Bearer {token}"));
            if let Some(b) = &req_body {
                req = req.with_json_body(b);
            }
            let resp = handle_http_request(&state, &req);
            assert_eq!(resp.status, 200, "{target}: {}", error_text(&resp));
            assert_eq!(resp.json_value().unwrap()["session_id"], "ms-ada");
        }

        let bad_reason = call(&state, "POST", url, OWNER, &json!({ "reason": 7 }));
        assert_eq!(bad_reason.status, 400);
        let bad_body = handle_http_request(
            &state,
            &HttpRequest::new("POST", url)
                .with_header("Authorization", "Bearer owner-tok-secret")
                .with_body(b"{nope".to_vec()),
        );
        assert_eq!(bad_body.status, 400);
        assert_eq!(tmux.log(), "", "an interrupt types nothing into the pane");
    }

    #[test]
    fn interrupt_and_model_are_owner_only_and_a_peer_changes_nothing() {
        // The Owner's `/model` call is typed into the route's pane, so this test owns the
        // process-wide fake tmux for its whole run.
        let _lock = TMUX_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let tmux = FakeTmux::install(tmp.path());
        install_route(
            tmp.path(),
            "ada",
            VendorRoute::Muse {
                session_id: "ms-ada".into(),
                cwd: None,
                tmux_target: Some("muse:ada".into()),
                tmux_pane: Some("%11".into()),
            },
        );
        // A busy session, so an accepted interrupt would visibly clear the flag.
        state.mark_session_in_flight_from_turns("ms-ada", &[]);
        let mut frames = state.subscribe();

        // The gate runs before the body is parsed: a malformed or empty body is still a 403.
        for (path, body) in [
            ("/api/v1/sessions/ada/interrupt", json!({})),
            ("/api/v1/sessions/ada/interrupt", json!({ "reason": 7 })),
            ("/api/v1/sessions/ms-ada/interrupt", json!({})),
            (
                "/api/v1/sessions/ada/model",
                json!({ "model": "gpt-6-sol" }),
            ),
            ("/api/v1/sessions/ada/model", json!({})),
            ("/api/v1/sessions/nobody/model", json!({ "model": "x" })),
            ("/api/v1/sessions/nobody/interrupt", json!({})),
        ] {
            let resp = call(&state, "POST", path, PEER, &body);
            assert_eq!(resp.status, 403, "{path}: {}", resp.json_value().unwrap());
            assert!(error_text(&resp).contains("Owner"), "{path}");
        }
        let raw = handle_http_request(
            &state,
            &HttpRequest::new("POST", "/api/v1/sessions/ada/model")
                .with_header("Authorization", format!("Bearer {PEER}"))
                .with_body(b"{nope".to_vec()),
        );
        assert_eq!(raw.status, 403);

        // No side effect: the session is still busy, nothing was broadcast, no model stored.
        assert!(state.is_session_busy_from_turns("ms-ada", &[]));
        assert!(
            frames.try_recv().is_err(),
            "a rejected call must broadcast nothing"
        );
        for key in ["ms-ada", "ada", "nobody"] {
            assert!(state.session_model_override(key).is_none(), "{key}");
        }
        assert_eq!(
            tmux.log(),
            "",
            "a rejected call must not reach the pane: {}",
            tmux.log()
        );

        // The Owner still can.
        let ok = call(
            &state,
            "POST",
            "/api/v1/sessions/ada/interrupt",
            OWNER,
            &json!({}),
        );
        assert_eq!(ok.status, 200, "{}", error_text(&ok));
        assert!(!state.is_session_busy_from_turns("ms-ada", &[]));
        assert_eq!(tmux.log(), "", "an interrupt types nothing into the pane");
        let ok = call(
            &state,
            "POST",
            "/api/v1/sessions/ada/model",
            OWNER,
            &json!({ "model": "gpt-6-sol" }),
        );
        assert_eq!(ok.status, 200, "{}", error_text(&ok));
        assert_eq!(
            state.session_model_override("ms-ada").unwrap().model,
            "gpt-6-sol"
        );
        // The accepted `/model` command was typed into the route's own pane, exactly once.
        let log = tmux.log();
        assert_eq!(log.matches("paste-buffer").count(), 1, "{log}");
        assert!(log.contains("paste-buffer -d -b"), "{log}");
        assert!(log.contains("-t muse:ada"), "{log}");
    }

    #[test]
    fn prompt_and_clear_stay_callable_by_a_peer() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        for (path, body) in [
            (
                "/api/v1/sessions/nobody/prompt",
                json!({ "prompt": "hello" }),
            ),
            ("/api/v1/sessions/nobody/clear", json!({ "mode": "clear" })),
        ] {
            let resp = call(&state, "POST", path, PEER, &body);
            assert_ne!(resp.status, 403, "{path}: {}", resp.json_value().unwrap());
            assert_ne!(resp.status, 401, "{path}");
        }
    }

    #[test]
    fn interrupt_endpoint_is_502_when_the_route_cannot_be_interrupted() {
        use fl_wire::identity::VendorRoute;

        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        // A webhook route, a tmux vendor with no target, and a Claude route with no hosted pane.
        install_route(
            tmp.path(),
            "hook",
            webhook_route(&tmp.path().join("hook.sock")),
        );
        install_route(tmp.path(), "blind", muse_route("ms-blind", None));
        install_route(
            tmp.path(),
            "grace",
            VendorRoute::Claude {
                pid: 0,
                session_id: "cs-grace".into(),
                socket_path: tmp.path().join("grace.sock"),
                key_path: Some(tmp.path().join("grace.key")),
            },
        );
        for persona in ["hook", "blind", "grace"] {
            let resp = call(
                &state,
                "POST",
                &format!("/api/v1/sessions/{persona}/interrupt"),
                OWNER,
                &json!({}),
            );
            assert_eq!(resp.status, 502, "{persona}: {}", error_text(&resp));
            assert!(!error_text(&resp).is_empty(), "{persona}");
        }
    }

    #[test]
    fn interrupt_endpoint_uses_the_key_file_pane_of_a_claude_session_the_hub_does_not_host() {
        let _lock = TMUX_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let tmux = FakeTmux::install(tmp.path());
        let _listener = install_claude_tmux_route(tmp.path(), "felicity");
        let post = |persona: &str| {
            call(
                &state,
                "POST",
                &format!("/api/v1/sessions/{persona}/interrupt"),
                OWNER,
                &json!({}),
            )
        };

        // No hosted record, but the key file names a live pane: the interrupt has a target.
        let resp = post("felicity");
        assert_eq!(resp.status, 200, "{}", error_text(&resp));
        let data = resp.json_value().unwrap();
        assert_eq!(data["vendor"], "claude");
        assert_eq!(data["method"], "noop-test");
        assert!(
            tmux.log().contains("display-message -p -t %12"),
            "{}",
            tmux.log()
        );

        // A key file whose pane is a session name (not a `%n` pane id) or that is missing is
        // still a 502.
        fs::write(
            tmp.path().join("felicity.key"),
            json!({ "peerToken": "t", "tmux": "Felicity:@12" }).to_string(),
        )
        .unwrap();
        assert_eq!(post("felicity").status, 502);
        fs::remove_file(tmp.path().join("felicity.key")).unwrap();
        assert_eq!(post("felicity").status, 502);
    }

    #[test]
    fn interrupt_endpoint_requires_the_registered_claude_pane_despite_a_running_namesake() {
        use fl_wire::identity::VendorRoute;

        let _lock = TMUX_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let tmux = FakeTmux::install(tmp.path());
        assert_eq!(spin_up(&state, &spin_up_body("felicity")).status, 200);
        install_route(
            tmp.path(),
            "felicity",
            VendorRoute::Claude {
                pid: 0,
                session_id: "cs-felicity".into(),
                socket_path: tmp.path().join("felicity.sock"),
                key_path: Some(tmp.path().join("felicity.key")),
            },
        );
        install_route(
            tmp.path(),
            "agy-1",
            VendorRoute::Agy {
                conversation_id: "conv-1".into(),
                ls_pid: None,
                ls_address: None,
                csrf_token: None,
                agentapi_exe: None,
            },
        );
        let stop = || {
            call(
                &state,
                "POST",
                "/api/v1/sessions/felicity/interrupt",
                OWNER,
                &json!({}),
            )
        };
        state.mark_session_in_flight_from_turns("cs-felicity", &[]);
        assert_eq!(stop().status, 502);
        assert!(state.is_session_busy_from_turns("cs-felicity", &[]));
        assert!(tmux.log().is_empty());
        fs::write(
            tmp.path().join("felicity.key"),
            json!({ "tmux": "Felicity:@12.%12" }).to_string(),
        )
        .unwrap();
        // A marker accepted without a pane cannot authorize this newly visible pane.
        assert_eq!(stop().status, 409);
        assert!(state.is_session_busy_from_turns("cs-felicity", &[]));
        state.clear_session_in_flight("cs-felicity");
        let claude = stop();
        assert_eq!(claude.status, 200, "{}", error_text(&claude));
        assert!(tmux.log().contains("display-message -p -t %12"));
        assert!(!state.is_session_busy_from_turns("cs-felicity", &[]));
        let claude = claude.json_value().unwrap();
        assert_eq!(claude["vendor"], "claude");
        assert_eq!(claude["method"], "noop-test");
        assert_eq!(claude["session_id"], "cs-felicity");

        let agy = call(
            &state,
            "POST",
            "/api/v1/sessions/agy-1/interrupt",
            OWNER,
            &json!({}),
        );
        assert_eq!(agy.status, 200, "{}", error_text(&agy));
        let agy = agy.json_value().unwrap();
        assert_eq!(agy["vendor"], "antigravity");
        assert_eq!(agy["method"], "noop-test");
        assert_eq!(agy["session_id"], "conv-1");
    }

    #[test]
    fn model_endpoint_validates_overrides_the_summary_and_dispatches_the_command() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let socket = tmp.path().join("felicia.sock");
        install_route(tmp.path(), "felicia", webhook_route(&socket));
        let lines = collect_webhook_lines(socket, 2);
        let url = "/api/v1/sessions/felicia/model";

        let unauth = handle_http_request(
            &state,
            &HttpRequest::new("POST", url).with_json_body(&json!({ "model": "m" })),
        );
        assert_eq!(unauth.status, 401);

        let too_long = "m".repeat(129);
        for bad in [
            json!({}),
            json!({ "model": "" }),
            json!({ "model": "   " }),
            json!({ "model": "two\nlines" }),
            json!({ "model": "tab\there" }),
            json!({ "model": "esc\u{1b}[0m" }),
            json!({ "model": too_long }),
            json!({ "model": 5 }),
            json!({ "model": "ok", "thinking_level": "extreme" }),
            json!({ "model": "ok", "thinking_level": "" }),
            json!({ "model": "ok", "thinking_level": 3 }),
        ] {
            let resp = call(&state, "POST", url, OWNER, &bad);
            assert_eq!(resp.status, 400, "{bad}");
        }
        let unknown = call(
            &state,
            "POST",
            "/api/v1/sessions/nobody/model",
            OWNER,
            &json!({ "model": "gpt-6-sol" }),
        );
        assert_eq!(unknown.status, 404);
        // Nothing from the rejected requests was recorded.
        assert!(state.session_model_override("webhook-felicia").is_none());
        assert!(state.session_model_override("nobody").is_none());

        let mut frames = state.subscribe();
        let ok = call(
            &state,
            "POST",
            url,
            OWNER,
            &json!({ "model": "  claude-opus-5-5 ", "thinking_level": "HIGH" }),
        );
        assert_eq!(ok.status, 200, "{}", error_text(&ok));
        assert_eq!(
            ok.json_value().unwrap(),
            json!({
                "ok": true,
                "session_id": "webhook-felicia",
                "vendor": "webhook",
                "model": "claude-opus-5-5",
                "thinking_level": "high",
                "switched": true,
                "method": "operator-prompt",
            })
        );
        let frame = frames.try_recv().unwrap();
        assert_eq!(
            (frame.channel.as_str(), frame.event.as_str()),
            ("sessions", "session.model_changed")
        );

        // The override shows in the session list.
        let listed = call(&state, "GET", "/api/v1/sessions", OWNER, &json!({}));
        let sessions = listed.json_value().unwrap()["sessions"]
            .as_array()
            .unwrap()
            .clone();
        let felicia = sessions
            .iter()
            .find(|s| s["id"] == "webhook-felicia")
            .unwrap();
        assert_eq!(felicia["model"], "claude-opus-5-5");
        assert_eq!(felicia["thinking_level"], "high");

        // No thinking level is `null`, and the earlier level is not carried over. A Peer can
        // still read the list.
        let again = call(&state, "POST", url, OWNER, &json!({ "model": "gpt-6-sol" }));
        assert_eq!(again.status, 200);
        assert!(again.json_value().unwrap()["thinking_level"].is_null());
        let listed = call(&state, "GET", "/api/v1/sessions", PEER, &json!({}));
        let sessions = listed.json_value().unwrap()["sessions"]
            .as_array()
            .unwrap()
            .clone();
        let felicia = sessions
            .iter()
            .find(|s| s["id"] == "webhook-felicia")
            .unwrap();
        assert_eq!(felicia["model"], "gpt-6-sol");

        // The CLI got `/model <id>` once per accepted call (the trimmed id, not the raw one).
        let delivered = lines.join().unwrap();
        let bodies: Vec<String> = delivered
            .iter()
            .map(|l| {
                serde_json::from_str::<Value>(l).unwrap()["body"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(bodies, vec!["/model claude-opus-5-5", "/model gpt-6-sol"]);
    }

    fn set_model(state: &HubState, target: &str, model: &str) -> Value {
        let resp = call(
            state,
            "POST",
            &format!("/api/v1/sessions/{target}/model"),
            OWNER,
            &json!({ "model": model }),
        );
        assert_eq!(resp.status, 200, "{target}: {}", error_text(&resp));
        resp.json_value().unwrap()
    }

    fn listed_model(state: &HubState, id: &str) -> Value {
        let listed = call(state, "GET", "/api/v1/sessions", OWNER, &json!({}));
        let sessions = listed.json_value().unwrap()["sessions"]
            .as_array()
            .unwrap()
            .clone();
        sessions.iter().find(|s| s["id"] == id).unwrap()["model"].clone()
    }

    #[test]
    fn model_endpoint_supersedes_the_previous_choice_in_either_request_order() {
        for (first, last) in [("webhook-ada", "aDa"), ("aDa", "webhook-ada")] {
            let tmp = TempDir::new().unwrap();
            let state = test_hub_state(&tmp);
            install_webhook_route(tmp.path(), "ada", &tmp.path().join("ada.sock"));
            set_model(&state, first, "first");
            assert_eq!(listed_model(&state, "webhook-ada"), "first");
            let receipt = set_model(&state, last, "last");
            assert_eq!(receipt["session_id"], "webhook-ada");
            assert_eq!(listed_model(&state, "webhook-ada"), receipt["model"]);
            assert!(
                state
                    .session_model_override(&first.to_ascii_lowercase())
                    .is_none()
            );
        }
    }

    #[test]
    fn model_endpoint_does_not_reinterpret_an_id_after_registration_removal() {
        use fl_wire::identity::RouteTable;

        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        install_webhook_route(tmp.path(), "zoe", &tmp.path().join("zoe.sock"));
        install_webhook_route(tmp.path(), "webhook-zoe", &tmp.path().join("other.sock"));
        set_model(&state, "webhook-zoe", "original");
        let path = tmp.path().join(".cache/agent-bus/routes.json");
        let mut routes = RouteTable::load(Some(&path));
        routes.entries.remove("zoe").unwrap();
        routes.save(Some(&path)).unwrap();
        assert_eq!(listed_model(&state, "webhook-webhook-zoe"), Value::Null);

        set_model(&state, "Webhook-Zoe", "namesake");
        install_webhook_route(tmp.path(), "zoe", &tmp.path().join("zoe.sock"));
        assert_eq!(listed_model(&state, "webhook-zoe"), "original");
        assert_eq!(listed_model(&state, "webhook-webhook-zoe"), "namesake");
    }

    fn agy_model_route(id: &str, pid: u32) -> VendorRoute {
        VendorRoute::Agy {
            conversation_id: id.into(),
            ls_pid: Some(pid),
            ls_address: None,
            csrf_token: None,
            agentapi_exe: None,
        }
    }

    #[test]
    fn model_endpoint_reassigns_a_mixed_case_alias_after_native_rotation() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        install_route(tmp.path(), "ada", agy_model_route("one", 1));
        set_model(&state, "Ada", "first");
        install_route(tmp.path(), "ada", agy_model_route("two", 2));
        set_model(&state, "aDa", "last");
        assert_eq!(state.session_model_override("ada").unwrap().model, "last");
        assert_eq!(listed_model(&state, "two"), "last");
    }

    #[test]
    fn model_endpoint_does_not_overlay_a_replacement_process_or_socket() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        install_route(tmp.path(), "ada", agy_model_route("one", 1));
        install_webhook_route(tmp.path(), "bob", &tmp.path().join("first.sock"));
        for id in ["one", "webhook-bob"] {
            set_model(&state, id, "original");
            assert_eq!(listed_model(&state, id), "original");
        }
        install_route(tmp.path(), "ada", agy_model_route("one", 2));
        install_webhook_route(tmp.path(), "bob", &tmp.path().join("second.sock"));
        for id in ["one", "webhook-bob"] {
            assert_eq!(listed_model(&state, id), Value::Null, "{id}");
        }
    }

    fn refused_model_change(state: &HubState, target: &str) {
        let mut frames = state.subscribe();
        let resp = call(
            state,
            "POST",
            &format!("/api/v1/sessions/{target}/model"),
            OWNER,
            &json!({ "model": "stale" }),
        );
        assert!(
            matches!(resp.status, 404 | 409),
            "{target}: {:?}",
            resp.json_value()
        );
        while let Ok(frame) = frames.try_recv() {
            assert_ne!(frame.event, "session.model_changed");
        }
        assert!(state.session_model_override("ada").is_none());
        let hosted = call(state, "GET", "/api/v1/hosted-sessions", OWNER, &json!({}));
        let records = hosted.json_value().unwrap();
        let records = records["sessions"].as_array().unwrap();
        assert!(!records.is_empty());
        assert!(records.iter().all(|record| record["model"].is_null()));
    }

    #[test]
    fn model_endpoint_rechecks_registration_and_unique_ownership_before_any_effect() {
        // A different process, a different conversation, a second owner or a late route.
        for (original, name, id) in [
            (true, "ada", "one"),
            (true, "ada", "two"),
            (true, "other", "one"),
            (false, "ada", "one"),
        ] {
            let tmp = TempDir::new().unwrap();
            let state = test_hub_state(&tmp);
            let mut body = spin_up_body("ada");
            body["vendor"] = json!("antigravity");
            assert_eq!(spin_up(&state, &body).status, 200);
            if original {
                install_route(tmp.path(), "ada", agy_model_route("one", 1));
            }
            let home = tmp.path().to_owned();
            api::BEFORE_MODEL_UPDATE.with(|slot| {
                slot.replace(Some(Box::new(move || {
                    install_route(&home, name, agy_model_route(id, 2));
                })));
            });
            refused_model_change(&state, "aDa");
            assert!(state.session_model_override("one").is_none());
        }
    }

    #[test]
    fn model_endpoint_rechecks_saved_and_discovered_routes_after_store_contention() {
        use std::sync::mpsc::sync_channel;

        for change in ["saved", "discovered", "unchanged"] {
            let tmp = TempDir::new().unwrap();
            let state = test_hub_state(&tmp);
            let mut body = spin_up_body("ada");
            body["vendor"] = json!("antigravity");
            assert_eq!(spin_up(&state, &body).status, 200);
            install_route(tmp.path(), "ada", agy_model_route("one", 1));

            // Take the store after selection. Replace the route only once the
            // POST has tried to acquire the update guards and found it occupied.
            let hub = state.clone();
            let home = tmp.path().to_owned();
            let (locked, ready) = sync_channel(0);
            let (waiting, contended) = sync_channel(0);
            api::BEFORE_MODEL_UPDATE.with(|slot| {
                slot.replace(Some(Box::new(move || {
                    let holder = std::thread::spawn(move || {
                        let _store = hub.open_store().unwrap();
                        locked.send(()).unwrap();
                        contended.recv_timeout(Duration::from_secs(5)).unwrap();
                        if change == "saved" {
                            install_route(&home, "ada", agy_model_route("one", 2));
                        } else if change == "discovered" {
                            let sessions = home.join(".claude/sessions");
                            fs::create_dir_all(&sessions).unwrap();
                            let entry = json!({
                                "name": "ada", "sessionId": "two",
                                "messagingSocketPath": home.join("new.sock"),
                            });
                            fs::write(sessions.join("42.json"), entry.to_string()).unwrap();
                        }
                    });
                    ready.recv().unwrap();
                    api::ON_MODEL_STORE_CONTENTION.with(|slot| {
                        slot.replace(Some(Box::new(move || {
                            waiting.send(()).unwrap();
                            holder.join().unwrap();
                        })));
                    });
                })));
            });
            if change == "unchanged" {
                set_model(&state, "one", "accepted");
                assert_eq!(listed_model(&state, "one"), "accepted");
            } else {
                refused_model_change(&state, "one");
                assert!(state.session_model_override("one").is_none());
            }
        }
    }

    #[test]
    fn model_endpoint_keeps_host_probes_outside_guards_and_rechecks_file_evidence() {
        for change in [
            "none",
            "during scan",
            "before lock",
            "contended",
            "saved",
            "live",
        ] {
            let tmp = TempDir::new().unwrap();
            let state = test_hub_state(&tmp);
            install_route(tmp.path(), "ada", agy_model_route("one", 1));
            // Simulate a shared home where only the offline scan sees a dead
            // Claude process. The live registration remains Antigravity.
            let home = tmp.path().join("host");
            let sessions = home.join(".claude/sessions");
            fs::create_dir_all(&sessions).unwrap();
            let publish = move |id: &str| {
                fs::write(
                    sessions.join(format!("{}.json", u32::MAX)),
                    json!({"name":"ada","sessionId":id,"messagingSocketPath":"dead.sock"})
                        .to_string(),
                )
                .unwrap();
            };
            publish("stale");
            let path = state.config.store_path.clone();
            let saved_home = tmp.path().to_owned();
            let replace = publish.clone();
            api::BEFORE_MODEL_UPDATE.with(|slot| {
                slot.replace(Some(Box::new(move || match change {
                    "before lock" => replace("replacement"),
                    // The dead file masks this replacement in both offline scans.
                    "saved" => install_route(&saved_home, "ada", agy_model_route("one", 2)),
                    "contended" => {
                        let store = RedbStore::open(&path).unwrap();
                        api::ON_MODEL_STORE_CONTENTION.with(|slot| {
                            slot.replace(Some(Box::new(move || {
                                replace("replacement");
                                drop(store);
                            })));
                        });
                    }
                    _ => {}
                })));
            });
            let scans = std::cell::Cell::new(0);
            let scan = |routes: &mut RouteTable| {
                assert!(state.store_lock.try_lock().is_ok(), "host scan holds store");
                assert!(
                    state.model_overrides.try_lock().is_ok(),
                    "host scan holds overrides"
                );
                scans.set(scans.get() + 1);
                if change == "during scan" {
                    publish("replacement");
                } else if change == "live" {
                    routes.upsert("ada", agy_model_route("one", 2), stamp::now());
                }
                routes.discover_routes(Some(tmp.path()), stamp::now());
            };
            let owner = HubAuthority::Owner {
                login: "owner".into(),
            };
            let req = HttpRequest::new("POST", "/api/v1/sessions/one/model")
                .with_json_body(&json!({"model":"chosen"}));
            let response = api::handle_post_session_model_with(
                &state,
                &owner,
                "one",
                &req,
                Some(&home),
                None,
                scan,
            );
            assert_eq!(scans.get(), if change == "contended" { 2 } else { 1 });
            let accepted = change == "none";
            assert_eq!(
                response.status,
                if accepted { 200 } else { 404 },
                "{change}"
            );
            assert_eq!(
                state.session_model_override("one").is_some(),
                accepted,
                "{change}"
            );
        }
    }

    // The fixture's explicit home contains only the files visible to the live
    // scan. The shared home is the input to the independent offline check.
    fn shared_model_change(
        state: &HubState,
        target: &str,
        home: &Path,
        data_home: Option<&Path>,
    ) -> HttpResponse {
        let owner = HubAuthority::Owner {
            login: "owner".into(),
        };
        let req = HttpRequest::new("POST", format!("/api/v1/sessions/{target}/model"))
            .with_json_body(&json!({"model":"chosen"}));
        api::handle_post_session_model_with(
            state,
            &owner,
            target,
            &req,
            Some(home),
            data_home,
            |routes| {
                assert!(state.store_lock.try_lock().is_ok(), "host scan holds store");
                assert!(
                    state.model_overrides.try_lock().is_ok(),
                    "host scan holds overrides"
                );
                routes.discover_routes(state.config.home_override.as_deref(), stamp::now());
            },
        )
    }

    #[test]
    fn model_endpoint_ignores_unrelated_unreadable_session_entries() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        install_route(tmp.path(), "ada", agy_model_route("one", 1));
        let home = tmp.path().join("host");
        let data = tmp.path().join("data");
        for (dir, ext) in [
            (home.join(".claude/sessions"), "json"),
            (data.join("muse/sessions"), "jsonl"),
        ] {
            fs::create_dir_all(dir.join(format!("42.{ext}"))).unwrap();
            #[cfg(unix)]
            std::os::unix::fs::symlink("missing", dir.join(format!("43.{ext}"))).unwrap();
        }
        let response = shared_model_change(&state, "one", &home, Some(&data));
        assert_eq!(response.status, 200);
        assert_eq!(state.session_model_override("one").unwrap().model, "chosen");
    }

    fn rewrite_same_size_and_mtime(path: &Path, text: &str) {
        let before = path.metadata().unwrap();
        assert_eq!(before.len(), text.len() as u64);
        fs::write(path, text).unwrap();
        let stamp = before.modified().unwrap();
        fs::File::open(path).unwrap().set_modified(stamp).unwrap();
        assert_eq!(path.metadata().unwrap().modified().unwrap(), stamp);
    }

    #[test]
    fn model_endpoint_rechecks_shared_claude_files_in_either_order() {
        for masked in [false, true] {
            let tmp = TempDir::new().unwrap();
            let state = test_hub_state(&tmp);
            let home = tmp.path().join("host");
            let sessions = home.join(".claude/sessions");
            fs::create_dir_all(&sessions).unwrap();
            let entry = |id: &str| {
                json!({"name":"ada","sessionId":id,"messagingSocketPath":"ada.sock"}).to_string()
            };
            let pids = [u32::MAX, u32::MAX - 1];
            for pid in pids {
                fs::write(sessions.join(format!("{pid}.json")), entry("one")).unwrap();
            }
            // read_dir has no guaranteed order. Choose which PID the simulated
            // host sees based on the winner of Wire's actual offline scan.
            let offline = || {
                let mut routes = RouteTable::default();
                routes.discover_routes(Some(&home), fl_core::At::from_unix_millis(1));
                routes.entries
            };
            let before = offline();
            let VendorRoute::Claude { pid: winner, .. } = before["ada"].route else {
                panic!("missing Claude route");
            };
            let live = if masked {
                pids.into_iter().find(|pid| *pid != winner).unwrap()
            } else {
                winner
            };
            let file = sessions.join(format!("{live}.json"));
            let visible = tmp.path().join(".claude/sessions");
            fs::create_dir_all(&visible).unwrap();
            fs::hard_link(&file, visible.join(format!("{live}.json"))).unwrap();
            api::BEFORE_MODEL_UPDATE.with(|slot| {
                slot.replace(Some(Box::new(move || {
                    rewrite_same_size_and_mtime(&file, &entry("two"));
                })));
            });
            let response = shared_model_change(&state, "one", &home, None);
            assert_eq!(before == offline(), masked);
            assert_eq!(response.status, 404, "masked={masked}");
            assert!(state.session_model_override("one").is_none());
        }
    }

    #[test]
    fn model_endpoint_rechecks_shared_muse_files_in_custom_data_home() {
        use std::io::Write;

        for change in [
            "none",
            "rewrite",
            "rename",
            "line 200",
            "append",
            "append inactive",
            "add",
            "remove",
        ] {
            let tmp = TempDir::new().unwrap();
            let state = test_hub_state(&tmp);
            let mut body = spin_up_body("ada");
            body["vendor"] = json!("muse");
            assert_eq!(spin_up(&state, &body).status, 200);
            let home = tmp.path().join("host");
            let data = tmp.path().join(".local/share");
            let sessions = data.join("muse/sessions");
            fs::create_dir_all(&sessions).unwrap();
            let file = sessions.join("session.jsonl");
            let entry = |id: &str, system: &str| {
                let first = json!({"agentName":"ada","session_id":id});
                let last = json!({"type":"system","content":system});
                format!("{first}\n{}{last}\n", "{}\n".repeat(198))
            };
            fs::write(&file, entry("one", "normal")).unwrap();
            let inactive = sessions.join("inactive.jsonl");
            if matches!(change, "append" | "append inactive") {
                fs::write(&inactive, entry("two", "normal")).unwrap();
                // Wire picks "one" until a later write promotes "two".
                for (path, secs) in [(&inactive, 1), (&file, 2)] {
                    fs::File::open(path)
                        .unwrap()
                        .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(secs))
                        .unwrap();
                }
            }
            api::BEFORE_MODEL_UPDATE.with(|slot| {
                slot.replace(Some(Box::new(move || match change {
                    "rewrite" => rewrite_same_size_and_mtime(&file, &entry("two", "normal")),
                    "rename" => {
                        let next = file.with_extension("tmp");
                        fs::write(&next, entry("two", "normal")).unwrap();
                        let stamp = file.metadata().unwrap().modified().unwrap();
                        fs::File::open(&next).unwrap().set_modified(stamp).unwrap();
                        fs::rename(next, file).unwrap();
                    }
                    "line 200" => {
                        fs::write(file, entry("one", "You are a Grok Build subagent")).unwrap()
                    }
                    "append" | "append inactive" => fs::OpenOptions::new()
                        .append(true)
                        .open(if change == "append" { file } else { inactive })
                        .unwrap()
                        .write_all(b"{\"text\":\"later turn\"}\n")
                        .unwrap(),
                    "add" => fs::write(sessions.join("new.jsonl"), entry("one", "normal")).unwrap(),
                    "remove" => fs::remove_file(file).unwrap(),
                    _ => {}
                })));
            });
            // A hosted ID never dispatches a command to the Muse CLI.
            let mut frames = state.subscribe();
            let response = shared_model_change(&state, "muse:ada", &home, Some(&data));
            let accepted = matches!(change, "none" | "append");
            assert_eq!(
                response.status,
                if accepted { 200 } else { 404 },
                "{change}"
            );
            assert_eq!(state.session_model_override("ada").is_some(), accepted);
            assert_eq!(
                frames
                    .try_recv()
                    .is_ok_and(|f| f.event == "session.model_changed"),
                accepted,
                "{change}"
            );
            let records = lifecycle::list_hosted_sessions(&*state.open_store().unwrap()).unwrap();
            assert_eq!(records[0].model.is_some(), accepted);
        }
    }

    #[test]
    fn model_endpoint_rejects_a_claude_file_replaced_before_first_store_try() {
        use std::os::unix::net::UnixListener;

        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        assert_eq!(spin_up(&state, &spin_up_body("ada")).status, 200);
        let sessions = tmp.path().join(".claude/sessions");
        fs::create_dir_all(&sessions).unwrap();
        let socket = tmp.path().join("ada.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        listener.set_nonblocking(true).unwrap();
        fs::write(sessions.join("0.test.key"), r#"{"peerToken":"test"}"#).unwrap();
        let publish = move |id: &str| {
            let entry = json!({"name":"ada", "sessionId":id, "messagingSocketPath":socket});
            fs::write(sessions.join("0.json"), entry.to_string()).unwrap();
        };
        publish("one");

        // The writer releases the store before the first try. No contention
        // triggers a retry, and the saved route table never changes.
        let hub = state.clone();
        api::BEFORE_MODEL_UPDATE.with(|slot| {
            slot.replace(Some(Box::new(move || {
                let _store = hub.open_store().unwrap();
                publish("two");
            })));
        });
        refused_model_change(&state, "one");
        assert!(state.session_model_override("one").is_none());
        assert_eq!(listed_model(&state, "two"), Value::Null);
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock
        );
    }

    #[test]
    fn model_endpoint_rejects_a_saved_replacement_masked_by_claude_discovery() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        assert_eq!(spin_up(&state, &spin_up_body("ada")).status, 200);
        let home = tmp.path().to_owned();
        let sessions = home.join(".claude/sessions");
        fs::create_dir_all(&sessions).unwrap();
        let socket = home.join("original.sock");
        fs::write(
            sessions.join(format!("{}.json", u32::MAX)),
            json!({"name":"ada", "sessionId":"one", "messagingSocketPath":socket}).to_string(),
        )
        .unwrap();
        install_route(
            &home,
            "ada",
            VendorRoute::Claude {
                pid: u32::MAX,
                session_id: "one".into(),
                socket_path: socket,
                key_path: None,
            },
        );
        api::BEFORE_MODEL_UPDATE.with(|slot| {
            slot.replace(Some(Box::new(move || {
                install_route(
                    &home,
                    "ada",
                    VendorRoute::Claude {
                        pid: u32::MAX - 1,
                        session_id: "two".into(),
                        socket_path: home.join("replacement.sock"),
                        key_path: None,
                    },
                );
            })));
        });
        refused_model_change(&state, "one");
        assert!(state.session_model_override("one").is_none());

        // A fresh lookup can still select a stable, passively discovered session.
        assert_eq!(set_model(&state, "one", "fresh")["session_id"], "one");
        assert_eq!(listed_model(&state, "one"), "fresh");
    }

    #[test]
    fn model_endpoint_rejects_a_new_run_under_the_same_hosted_id() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        assert_eq!(spin_up(&state, &spin_up_body("ada")).status, 200);
        let hub = state.clone();
        api::BEFORE_MODEL_UPDATE.with(|slot| {
            slot.replace(Some(Box::new(move || {
                assert_eq!(spin_up(&hub, &spin_up_body("ada")).status, 200);
            })));
        });
        refused_model_change(&state, "claude:ada");
    }

    #[test]
    fn model_endpoint_does_not_update_an_older_adopted_native_session() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        register_resident(
            &state,
            "ada",
            fl_core::agent::AgentRole::Assistant,
            "FerroLoop",
        );
        install_route(tmp.path(), "ada", agy_model_route("one", 1));
        api::stub_prompt_transport(Ok(()));
        assert_eq!(decommission_as(&state, OWNER, "one", "prepare").status, 200);
        install_route(tmp.path(), "ada", agy_model_route("two", 2));
        refused_model_change(&state, "antigravity:ada");
        set_model(&state, "two", "new");
        let hosted = call(&state, "GET", "/api/v1/hosted-sessions", OWNER, &json!({}));
        let record = &hosted.json_value().unwrap()["sessions"][0];
        assert_eq!(record["session_id"], "one");
        assert!(record["model"].is_null());
        assert_eq!(listed_model(&state, "two"), "new");
        // The adoption also pins the registered process, even if the native ID recurs.
        install_route(tmp.path(), "ada", agy_model_route("one", 2));
        refused_model_change(&state, "aDa");
        install_route(tmp.path(), "ada", agy_model_route("one", 1));
        assert_eq!(listed_model(&state, "one"), Value::Null);
        set_model(&state, "one", "original");
        let hosted = call(&state, "GET", "/api/v1/hosted-sessions", OWNER, &json!({}));
        assert_eq!(
            hosted.json_value().unwrap()["sessions"][0]["model"],
            "original"
        );
    }

    #[test]
    fn model_endpoint_rejects_an_ambiguous_hosted_only_persona() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let mut body = spin_up_body("ada");
        assert_eq!(spin_up(&state, &body).status, 200);
        body["vendor"] = json!("codex");
        assert_eq!(spin_up(&state, &body).status, 200);
        refused_model_change(&state, "aDa");
        set_model(&state, "codex:ada", "specific");
        let hosted = call(&state, "GET", "/api/v1/hosted-sessions", OWNER, &json!({}));
        let records = hosted.json_value().unwrap();
        assert!(records["sessions"][0]["model"].is_null());
        assert_eq!(records["sessions"][1]["model"], "specific");
        install_webhook_route(tmp.path(), "ada", &tmp.path().join("ada.sock"));
        assert_eq!(listed_model(&state, "webhook-ada"), Value::Null);
    }

    #[test]
    fn model_endpoint_webhook_retires_only_its_unambiguous_pending_choice() {
        for sibling in [false, true] {
            let tmp = TempDir::new().unwrap();
            let state = test_hub_state(&tmp);
            let mut body = spin_up_body("ada");
            assert_eq!(spin_up(&state, &body).status, 200);
            if sibling {
                body["vendor"] = json!("codex");
                assert_eq!(spin_up(&state, &body).status, 200);
            }
            assert_eq!(spin_up(&state, &spin_up_body("bob")).status, 200);
            set_model(&state, "claude:bob", "independent");
            set_model(&state, "claude:ada", "pending");
            install_webhook_route(tmp.path(), "ada", &tmp.path().join("first.sock"));
            let prior = if sibling {
                Value::Null
            } else {
                json!("pending")
            };
            assert_eq!(listed_model(&state, "webhook-ada"), prior);
            set_model(&state, "webhook-ada", "explicit");
            assert_eq!(listed_model(&state, "webhook-ada"), "explicit");
            install_webhook_route(tmp.path(), "ada", &tmp.path().join("second.sock"));
            assert_eq!(listed_model(&state, "webhook-ada"), Value::Null);
            assert_eq!(state.session_model_override("ada").is_some(), sibling);
            assert_eq!(
                state.session_model_override("bob").unwrap().model,
                "independent"
            );
        }
    }

    #[test]
    fn model_endpoint_keeps_an_exact_id_separate_from_a_namesake_persona() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        // The namesake sorts first and has its own hosted record.
        assert_eq!(spin_up(&state, &spin_up_body("webhook-zoe")).status, 200);
        install_webhook_route(tmp.path(), "webhook-zoe", &tmp.path().join("other.sock"));
        let socket = tmp.path().join("zoe.sock");
        install_webhook_route(tmp.path(), "zoe", &socket);
        let lines = collect_webhook_lines(socket, 1);
        let body = set_model(&state, "webhook-zoe", "by-id");
        assert_eq!(body["session_id"], "webhook-zoe");
        assert_eq!(body["method"], "operator-prompt");
        let lines = lines.join().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&lines[0]).unwrap()["body"],
            "/model by-id"
        );

        // The lowercased fallback key would overwrite the other session's native choice.
        let resp = call(
            &state,
            "POST",
            "/api/v1/sessions/Webhook-Zoe/model",
            OWNER,
            &json!({ "model": "by-persona" }),
        );
        assert_eq!(resp.status, 404);
        assert_eq!(listed_model(&state, "webhook-zoe"), "by-id");
        assert_eq!(listed_model(&state, "webhook-webhook-zoe"), Value::Null);
        let hosted = call(&state, "GET", "/api/v1/hosted-sessions", OWNER, &json!({}));
        assert!(hosted.json_value().unwrap()["sessions"][0]["model"].is_null());
    }

    #[test]
    fn model_endpoint_dispatches_a_mixed_case_persona_to_its_discovered_id() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let socket = tmp.path().join("ada.sock");
        install_webhook_route(tmp.path(), "ada", &socket);
        let lines = collect_webhook_lines(socket, 1);
        let body = set_model(&state, "aDa", "by-persona");
        assert_eq!(body["session_id"], "webhook-ada");
        assert_eq!(body["method"], "operator-prompt");
        let lines = lines.join().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&lines[0]).unwrap()["body"],
            "/model by-persona"
        );
        assert_eq!(
            state.session_model_override("ada").unwrap().model,
            "by-persona"
        );
        assert!(state.session_model_override("webhook-ada").is_none());
    }

    #[test]
    fn model_override_applies_when_the_session_matches_by_persona_only() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        install_route(
            tmp.path(),
            "felicia",
            webhook_route(&tmp.path().join("felicia.sock")),
        );

        // A case-insensitive persona match keeps the override under the lowercased name
        // even when the webhook is unavailable.
        set_model(&state, "Felicia", "model-a");
        assert_eq!(
            state.session_model_override("felicia").unwrap().model,
            "model-a"
        );
        assert!(state.session_model_override("Felicia").is_none());
        assert_eq!(listed_model(&state, "webhook-felicia"), "model-a");

        // A hosted session with no route yet: the override waits under its persona, and shows
        // as soon as discovery lists the session.
        assert_eq!(spin_up(&state, &spin_up_body("ada")).status, 200);
        set_model(&state, "claude:ada", "model-b");
        assert_eq!(
            state.session_model_override("ada").unwrap().model,
            "model-b"
        );
        install_route(
            tmp.path(),
            "ada",
            webhook_route(&tmp.path().join("ada.sock")),
        );
        assert_eq!(listed_model(&state, "webhook-ada"), "model-b");
        // A session id match wins over a persona key.
        state.set_session_model_override(
            "webhook-ada",
            session_actions::ModelOverride {
                model: "model-c".into(),
                thinking_level: None,
            },
        );
        assert_eq!(listed_model(&state, "webhook-ada"), "model-c");
    }

    #[test]
    fn model_override_is_dropped_on_reset_spin_up_and_teardown() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);

        // Clear: the override of the discovered session id goes.
        let socket = tmp.path().join("felicia.sock");
        install_route(tmp.path(), "felicia", webhook_route(&socket));
        // The webhook takes `/model model-a`, then `/clear`.
        let lines = collect_webhook_lines(socket, 2);
        set_model(&state, "felicia", "model-a");
        assert!(state.session_model_override("webhook-felicia").is_some());
        let cleared = call(
            &state,
            "POST",
            "/api/v1/sessions/felicia/clear",
            OWNER,
            &json!({ "mode": "clear" }),
        );
        assert_eq!(cleared.status, 200, "{}", error_text(&cleared));
        lines.join().unwrap();
        assert!(state.session_model_override("webhook-felicia").is_none());
        assert_eq!(listed_model(&state, "webhook-felicia"), Value::Null);

        // Spin-up again of a persona with an override waiting.
        assert_eq!(spin_up(&state, &spin_up_body("ada")).status, 200);
        set_model(&state, "claude:ada", "model-b");
        assert!(state.session_model_override("ada").is_some());
        assert_eq!(spin_up(&state, &spin_up_body("ada")).status, 200);
        assert!(state.session_model_override("ada").is_none());

        // Teardown.
        set_model(&state, "claude:ada", "model-c");
        assert!(state.session_model_override("ada").is_some());
        let torn = call(
            &state,
            "POST",
            "/api/v1/sessions/claude:ada/decommission",
            OWNER,
            &json!({ "mode": "teardown" }),
        );
        assert_eq!(torn.status, 200, "{}", error_text(&torn));
        assert!(state.session_model_override("ada").is_none());
        assert!(state.session_model_override("claude:ada").is_none());
    }

    #[test]
    fn model_endpoint_is_override_only_without_a_deliverable_route_and_updates_the_hosted_record() {
        use fl_wire::identity::VendorRoute;

        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);

        // Antigravity is never sent a command; a dead webhook socket is a failed dispatch.
        install_route(
            tmp.path(),
            "agy-1",
            VendorRoute::Agy {
                conversation_id: "conv-1".into(),
                ls_pid: None,
                ls_address: None,
                csrf_token: None,
                agentapi_exe: None,
            },
        );
        install_route(
            tmp.path(),
            "dead",
            webhook_route(&tmp.path().join("dead.sock")),
        );
        for (target, session, vendor) in [
            ("agy-1", "conv-1", "antigravity"),
            ("dead", "webhook-dead", "webhook"),
        ] {
            let resp = call(
                &state,
                "POST",
                &format!("/api/v1/sessions/{target}/model"),
                OWNER,
                &json!({ "model": "gemini-4-argon" }),
            );
            assert_eq!(resp.status, 200, "{target}: {}", error_text(&resp));
            let body = resp.json_value().unwrap();
            assert_eq!(body["method"], "override-only", "{target}");
            assert_eq!(body["session_id"], session);
            assert_eq!(body["vendor"], vendor);
            assert_eq!(body["switched"], true);
            assert_eq!(
                state.session_model_override(session).unwrap().model,
                "gemini-4-argon"
            );
        }

        // A hosted session with no live route: the record takes the model.
        assert_eq!(spin_up(&state, &spin_up_body("ada")).status, 200);
        let before = call(&state, "GET", "/api/v1/hosted-sessions", OWNER, &json!({}));
        assert!(before.json_value().unwrap()["sessions"][0]["model"].is_null());
        let resp = call(
            &state,
            "POST",
            "/api/v1/sessions/claude:ada/model",
            OWNER,
            &json!({ "model": "claude-sonnet-5-5" }),
        );
        assert_eq!(resp.status, 200, "{}", error_text(&resp));
        let body = resp.json_value().unwrap();
        assert_eq!(body["vendor"], "claude");
        assert_eq!(body["method"], "override-only");
        assert_eq!(body["session_id"], "claude:ada");
        let after = call(&state, "GET", "/api/v1/hosted-sessions", OWNER, &json!({}));
        let hosted = after.json_value().unwrap()["sessions"][0].clone();
        assert_eq!(hosted["session_id"], "claude:ada");
        assert_eq!(hosted["model"], "claude-sonnet-5-5");
    }

    #[test]
    fn bulk_action_is_owner_only_validated_and_reports_each_session() {
        use fl_core::agent::{AgentRole, RegisterAgentArgs};
        use fl_core::store::AgentRegistry;

        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let url = "/api/v1/sessions/bulk-action";

        let unauth = handle_http_request(
            &state,
            &HttpRequest::new("POST", url).with_json_body(&json!({ "action": "clear" })),
        );
        assert_eq!(unauth.status, 401);
        let peer = call(&state, "POST", url, PEER, &json!({ "action": "clear" }));
        assert_eq!(peer.status, 403, "{}", error_text(&peer));
        // Peer is refused before the body is read.
        assert_eq!(
            call(&state, "POST", url, PEER, &json!({ "action": "nope" })).status,
            403
        );
        for bad in [
            json!({ "action": "wipe" }),
            json!({ "action": "" }),
            json!({}),
            json!({ "action": 4 }),
        ] {
            let resp = call(&state, "POST", url, OWNER, &bad);
            assert_eq!(resp.status, 400, "{bad}");
            // Reached the bulk handler, not a session-id route.
            assert!(
                !error_text(&resp).contains("session"),
                "{}",
                error_text(&resp)
            );
        }
        let empty = call(&state, "POST", url, OWNER, &json!({ "action": "compact" }));
        assert_eq!(
            empty.json_value().unwrap(),
            json!({ "action": "compact", "total": 0, "succeeded": 0, "results": [] })
        );

        // felicia has a listener; ada's socket does not exist, so every action fails for it.
        let socket = tmp.path().join("felicia.sock");
        install_route(tmp.path(), "felicia", webhook_route(&socket));
        install_route(
            tmp.path(),
            "ada",
            webhook_route(&tmp.path().join("ada.sock")),
        );
        {
            let store = state.open_store().unwrap();
            store
                .register_agent(RegisterAgentArgs {
                    display_name: "Felicia".into(),
                    email: None,
                    project: "ferroloop".into(),
                    role: AgentRole::Assistant,
                    extra_areas: vec![],
                    create_area: true,
                    replace: true,
                    at: stamp::now(),
                    by: "owner".into(),
                })
                .unwrap();
        }
        state.enqueue_session_prompt(
            "webhook-felicia",
            Some("felicia".into()),
            "stale".into(),
            "stale".into(),
            "owner".into(),
            Vec::new(),
        );
        let lines = collect_webhook_lines(socket, 4);

        let check = |action: &str, ada_error_has: &str| {
            let resp = call(&state, "POST", url, OWNER, &json!({ "action": action }));
            assert_eq!(resp.status, 200, "{action}: {}", error_text(&resp));
            let body = resp.json_value().unwrap();
            assert_eq!(body["action"], action);
            assert_eq!(body["total"], 2, "{body}");
            assert_eq!(body["succeeded"], 1, "{body}");
            let results = body["results"].as_array().unwrap();
            assert_eq!(results.len(), 2);
            let ok = results
                .iter()
                .find(|r| r["session_id"] == "webhook-felicia")
                .unwrap();
            assert_eq!(*ok, json!({ "session_id": "webhook-felicia", "ok": true }));
            let failed = results
                .iter()
                .find(|r| r["session_id"] == "webhook-ada")
                .unwrap();
            assert_eq!(failed["ok"], false);
            assert!(
                failed["error"].as_str().unwrap().contains(ada_error_has),
                "{action}: {failed}"
            );
        };
        check("clear", "webhook socket");
        // The clear dropped felicia's queue like the single-session endpoint does.
        assert!(state.session_queue("webhook-felicia").is_empty());
        check("compact", "webhook socket");
        // Reforge needs an agent record: felicia has one, ada does not. (The hydrate lock
        // keeps another test's FL_HUB_AGENT_HYDRATE_BIN out of this call.)
        api::with_hydrate_lock(|| check("reforge", "no agent record"));

        let delivered = lines.join().unwrap();
        let bodies: Vec<String> = delivered
            .iter()
            .map(|l| {
                serde_json::from_str::<Value>(l).unwrap()["body"]
                    .as_str()
                    .unwrap()
                    .to_string()
            })
            .collect();
        assert_eq!(bodies[0], "/clear");
        assert_eq!(bodies[1], "/compact");
        assert_eq!(bodies[2], "/clear");
        assert_eq!(
            bodies[3],
            api::canonical_reforge_prompt("Felicia", "ferroloop", "assistant")
        );
    }

    #[test]
    fn commands_endpoint_lists_builtins_and_workspace_skills_and_flows() {
        use std::os::unix::fs::symlink;

        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let root = tmp.path();
        let skills = root.join(".agents/skills");
        fs::create_dir_all(skills.join("alpha")).unwrap();
        fs::write(
            skills.join("alpha/SKILL.md"),
            "---\nname: alpha\ndescription: Alpha does a thing\n---\n# Alpha\n",
        )
        .unwrap();
        fs::create_dir_all(skills.join("broken")).unwrap();
        fs::write(skills.join("broken/SKILL.md"), "no frontmatter here").unwrap();
        fs::create_dir_all(skills.join("unfenced")).unwrap();
        fs::write(
            skills.join("unfenced/SKILL.md"),
            "intro\nname: unfenced\ndescription: x\n---\n",
        )
        .unwrap();
        // A skill whose directory is a symlink to outside the workspace.
        let outside = TempDir::new().unwrap();
        fs::create_dir_all(outside.path().join("evil")).unwrap();
        fs::write(
            outside.path().join("evil/SKILL.md"),
            "---\nname: evil\ndescription: escaped\n---\n",
        )
        .unwrap();
        symlink(outside.path().join("evil"), skills.join("evil")).unwrap();
        fs::create_dir_all(root.join(".fl/flows")).unwrap();
        fs::write(
            root.join(".fl/flows/ship.toml"),
            "title = \"Ship a change\"\nstart_step = \"a\"\n",
        )
        .unwrap();
        fs::write(outside.path().join("leak.toml"), "title = \"leak\"\n").unwrap();
        symlink(
            outside.path().join("leak.toml"),
            root.join(".fl/flows/leak.toml"),
        )
        .unwrap();

        let unauth = handle_http_request(&state, &HttpRequest::new("GET", "/api/v1/commands"));
        assert_eq!(unauth.status, 401);

        for token in [OWNER, PEER] {
            let resp = call(&state, "GET", "/api/v1/commands", token, &json!({}));
            assert_eq!(resp.status, 200, "{}", error_text(&resp));
            let commands = resp.json_value().unwrap()["commands"]
                .as_array()
                .unwrap()
                .clone();
            let find = |kind: &str, name: &str| {
                commands
                    .iter()
                    .find(|c| c["kind"] == kind && c["name"] == name)
                    .cloned()
            };
            for name in ["compact", "clear", "model", "goal", "plan", "boost"] {
                assert!(find("command", name).is_some(), "{name}");
            }
            for name in ["ultrareview", "code-review", "subagent-dev", "ste"] {
                assert!(find("skill", name).is_some(), "{name}");
            }
            assert_eq!(
                find("skill", "alpha").unwrap(),
                json!({ "name": "alpha", "kind": "skill", "description": "Alpha does a thing" })
            );
            assert_eq!(
                find("workflow", "ship").unwrap(),
                json!({ "name": "ship", "kind": "workflow", "description": "Ship a change" })
            );
            assert!(find("skill", "broken").is_none());
            assert!(find("skill", "unfenced").is_none());
            assert!(find("skill", "evil").is_none());
            assert!(find("workflow", "leak").is_none());
            for c in &commands {
                assert_eq!(c.as_object().unwrap().len(), 3, "{c}");
                assert!(c["description"].is_string());
            }
            let keys: Vec<(String, String)> = commands
                .iter()
                .map(|c| {
                    (
                        c["kind"].as_str().unwrap().to_string(),
                        c["name"].as_str().unwrap().to_string(),
                    )
                })
                .collect();
            let mut sorted = keys.clone();
            sorted.sort();
            assert_eq!(keys, sorted);
        }
    }

    // ---- Operator prompts reach a terminal as direct input for the owner only -----------

    static TMUX_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// Points `FL_WIRE_TMUX_BIN` at a fake tmux that records its arguments in `<dir>/tmux.out`
    /// and reports every pane alive by default, then restores the variable on drop.
    /// Hold `TMUX_ENV_LOCK`.
    struct FakeTmux {
        out: std::path::PathBuf,
        prev: Option<std::ffi::OsString>,
    }

    impl FakeTmux {
        fn install(dir: &std::path::Path) -> Self {
            Self::install_with_dead_pane(dir, "")
        }

        fn install_with_dead_pane(dir: &std::path::Path, dead_pane: &str) -> Self {
            use std::os::unix::fs::PermissionsExt;

            let out = dir.join("tmux.out");
            let bin = dir.join("fake-tmux.sh");
            fs::write(
                &bin,
                format!(
                    r#"#!/bin/sh
echo "$*" >> "{}"
if [ "$1" = "display-message" ]; then
  [ "$4" != "{dead_pane}" ] || exit 1
  case "$4" in
    %*) echo "$4" ;;
    *) echo "%12" ;;
  esac
elif [ "$1" = "load-buffer" ]; then
  cat > /dev/null
fi
"#,
                    out.display()
                ),
            )
            .unwrap();
            fs::set_permissions(&bin, fs::Permissions::from_mode(0o755)).unwrap();
            let prev = std::env::var_os("FL_WIRE_TMUX_BIN");
            // SAFETY: callers hold TMUX_ENV_LOCK; the previous value is restored on drop.
            unsafe { std::env::set_var("FL_WIRE_TMUX_BIN", &bin) };
            Self { out, prev }
        }

        fn log(&self) -> String {
            fs::read_to_string(&self.out).unwrap_or_default()
        }

        fn forget(&self) {
            let _ = fs::remove_file(&self.out);
        }
    }

    impl Drop for FakeTmux {
        fn drop(&mut self) {
            // SAFETY: see `install`.
            unsafe {
                match self.prev.take() {
                    Some(v) => std::env::set_var("FL_WIRE_TMUX_BIN", v),
                    None => std::env::remove_var("FL_WIRE_TMUX_BIN"),
                }
            }
        }
    }

    /// A Claude route for `persona` whose key file names a tmux pane. The mock socket is
    /// returned so a test can see whether the peer-session path was used.
    fn install_claude_tmux_route(
        home: &std::path::Path,
        persona: &str,
    ) -> std::os::unix::net::UnixListener {
        use std::os::unix::net::UnixListener;

        let sock = home.join(format!("{persona}.sock"));
        let key = home.join(format!("{persona}.key"));
        fs::write(
            &key,
            json!({ "peerToken": "tok-hub", "tmux": "Felicity:@12.%12" }).to_string(),
        )
        .unwrap();
        let listener = UnixListener::bind(&sock).unwrap();
        listener.set_nonblocking(true).unwrap();
        install_route(
            home,
            persona,
            fl_wire::identity::VendorRoute::Claude {
                pid: 0,
                session_id: format!("cs-{persona}"),
                socket_path: sock,
                key_path: Some(key),
            },
        );
        listener
    }

    /// The `from` of the peer-session user frame the socket received, if it received one.
    fn socket_from(listener: &std::os::unix::net::UnixListener) -> Option<String> {
        use std::io::{BufRead, BufReader};

        let (stream, _) = listener.accept().ok()?;
        stream.set_nonblocking(false).unwrap();
        let lines: Vec<String> = BufReader::new(stream)
            .lines()
            .take(2)
            .map(|l| l.unwrap())
            .collect();
        let user: Value = serde_json::from_str(&lines[1]).unwrap();
        Some(user["from"].as_str().unwrap().to_string())
    }

    fn post_prompt(
        state: &HubState,
        persona: &str,
        token: &str,
        agent: Option<&str>,
        body: &Value,
    ) -> Value {
        let mut req = authed(
            "POST",
            &format!("/api/v1/sessions/{persona}/prompt"),
            token,
            body,
        );
        if let Some(agent) = agent {
            req = req.with_header("X-Fl-Agent", agent);
        }
        let resp = handle_http_request(state, &req);
        assert_eq!(resp.status, 200, "{}", error_text(&resp));
        resp.json_value().unwrap()
    }

    #[test]
    fn owner_prompt_reaches_a_claude_tmux_pane_but_a_peer_never_does() {
        let _lock = TMUX_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let tmux = FakeTmux::install(tmp.path());
        let listener = install_claude_tmux_route(tmp.path(), "felicity");

        // The Owner token: pasted into the pane, nothing on the peer socket.
        let sent = post_prompt(
            &state,
            "felicity",
            OWNER,
            None,
            &json!({ "prompt": "hello from the owner", "send_now": true }),
        );
        assert_eq!(sent["delivered"], true, "{sent}");
        assert_eq!(sent["by"], "lmcfarlin");
        let log = tmux.log();
        assert!(log.contains("paste-buffer -d -b"), "{log}");
        assert!(log.contains("send-keys -t %12 Enter"), "{log}");
        assert_eq!(socket_from(&listener), None, "owner prompt used the socket");

        // A Peer token that claims to be the owner, however it spells the claim, takes the
        // peer-session socket and never the pane.
        let claims: [(Option<&str>, Value); 6] = [
            (
                None,
                json!({ "send_now": true, "prompt": "p1", "by": "owner" }),
            ),
            (
                None,
                json!({ "send_now": true, "prompt": "p2", "by": "OWNER" }),
            ),
            (
                None,
                json!({ "send_now": true, "prompt": "p3", "by": " lmcfarlin " }),
            ),
            (
                None,
                json!({ "send_now": true, "prompt": "p4", "by": "not a slug!" }),
            ),
            (Some("owner"), json!({ "send_now": true, "prompt": "p5" })),
            (
                Some("lmcfarlin"),
                json!({ "send_now": true, "prompt": "p6", "by": "owner" }),
            ),
        ];
        for (agent, body) in claims {
            tmux.forget();
            let sent = post_prompt(&state, "felicity", PEER, agent, &body);
            assert_eq!(sent["delivered"], true, "{body}: {sent}");
            let by = sent["by"].as_str().unwrap().to_string();
            assert!(
                !fl_wire::dispatcher::is_owner_sender(&by),
                "{body}: sender `{by}` is an owner name"
            );
            assert!(
                !tmux.log().contains("paste-buffer"),
                "{body}: a peer prompt was pasted into the pane: {}",
                tmux.log()
            );
            assert_eq!(
                socket_from(&listener).as_deref(),
                Some(by.as_str()),
                "{body}"
            );
        }

        // A Peer with an honest name keeps its own label.
        tmux.forget();
        let sent = post_prompt(
            &state,
            "felicity",
            PEER,
            Some("ferris"),
            &json!({ "send_now": true, "prompt": "p7" }),
        );
        assert_eq!(sent["by"], "ferris");
        assert!(!tmux.log().contains("paste-buffer"));
        assert_eq!(socket_from(&listener).as_deref(), Some("ferris"));
    }

    #[test]
    fn peer_authority_never_resolves_to_an_owner_name() {
        use crate::auth::HubAuthority;

        for agent in ["owner", "OWNER", "lmcfarlin", " Owner "] {
            let peer = HubAuthority::Peer {
                agent: Some(agent.to_string()),
            };
            assert_eq!(peer.actor_name(), "peer", "{agent:?}");
        }
        let named = HubAuthority::Peer {
            agent: Some("ferris".into()),
        };
        assert_eq!(named.actor_name(), "ferris");
        assert_eq!(HubAuthority::Peer { agent: None }.actor_name(), "peer");
        let owner = HubAuthority::Owner {
            login: "lmcfarlin".into(),
        };
        assert_eq!(owner.actor_name(), "lmcfarlin");
    }

    #[test]
    fn peer_spin_up_hydration_is_never_pasted_into_a_pane_even_as_owner_named_agent() {
        let _lock = TMUX_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let tmux = FakeTmux::install(tmp.path());
        let listener = install_claude_tmux_route(tmp.path(), "felicity");

        let mut req = authed(
            "POST",
            "/api/v1/sessions/spin-up",
            PEER,
            &spin_up_body("felicity"),
        );
        req = req.with_header("X-Fl-Agent", "owner");
        let resp = handle_http_request(&state, &req);
        assert_eq!(resp.status, 200, "{}", error_text(&resp));
        assert_eq!(resp.json_value().unwrap()["hydration_dispatched"], true);
        assert!(
            !tmux.log().contains("paste-buffer"),
            "peer hydration was pasted: {}",
            tmux.log()
        );
        assert_eq!(socket_from(&listener).as_deref(), Some("peer"));
    }

    /// A bridge `bridge-hook` that admits any sender id and routes to `wire:felicity`.
    fn install_wire_bridge(home: &std::path::Path) {
        install_wire_bridge_with(home, "");
    }

    /// [`install_wire_bridge`] with `extra` TOML lines added to the `[[bridges]]` table.
    fn install_wire_bridge_with(home: &std::path::Path, extra: &str) {
        let dir = home.join(".config").join("fl").join("gate");
        fs::create_dir_all(&dir).unwrap();
        fs::write(
            dir.join("bridge-hook.toml"),
            format!(
                r#"
id = "bridge-hook"
title = "Bridge hook"
base_url = "http://127.0.0.1:1"
allowed_hosts = ["127.0.0.1"]

[[bridges]]
id = "bridge-hook"
kind = "webhook"
allowed_user_ids = ["*"]
default_target = "wire:felicity"
{extra}
"#
            ),
        )
        .unwrap();
    }

    #[test]
    fn bridge_webhook_label_is_never_an_owner_name_so_it_is_never_pasted_into_a_pane() {
        let _lock = TMUX_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let tmux = FakeTmux::install(tmp.path());
        let listener = install_claude_tmux_route(tmp.path(), "felicity");
        install_wire_bridge(tmp.path());

        // The webhook body is third-party text. Whatever name it claims, the prompt takes the
        // peer-session socket under a non-owner label and never the pane.
        let claims: [(&str, Option<&str>, &str); 6] = [
            ("u1", Some("owner"), "bridge"),
            ("u1", Some("OWNER"), "bridge"),
            ("u1", Some("lmcfarlin"), "bridge"),
            ("u1", Some("not a slug!"), "bridge"),
            ("owner", None, "bridge"),
            ("u1", Some("alice"), "alice"),
        ];
        for (sender_id, sender_name, expect) in claims {
            tmux.forget();
            let body = json!({
                "bridge_id": "ignored",
                "sender_id": sender_id,
                "sender_name": sender_name,
                "channel_id": "chan",
                "content": "do the thing",
            });
            let resp = call(
                &state,
                "POST",
                "/api/v1/gate/bridges/bridge-hook/webhook",
                OWNER,
                &body,
            );
            assert_eq!(resp.status, 200, "{body}: {}", error_text(&resp));
            assert_eq!(resp.json_value().unwrap()["delivered"], true, "{body}");
            assert!(
                !tmux.log().contains("paste-buffer"),
                "{body}: a webhook prompt was pasted into the pane: {}",
                tmux.log()
            );
            assert_eq!(socket_from(&listener).as_deref(), Some(expect), "{body}");
        }
    }

    #[test]
    fn bridge_webhook_refuses_an_owner_when_verify_secret_is_unprovisioned() {
        let _lock = TMUX_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let tmux = FakeTmux::install(tmp.path());
        let listener = install_claude_tmux_route(tmp.path(), "felicity");
        // The vault has no `HOOK_SECRTE`: a misspelt name must not switch verification off.
        install_wire_bridge_with(tmp.path(), r#"verify_secret = "HOOK_SECRTE""#);

        let body = json!({
            "bridge_id": "ignored",
            "sender_id": "u1",
            "channel_id": "chan",
            "content": "do the thing",
        });
        for token in [OWNER, PEER] {
            let resp = call(
                &state,
                "POST",
                "/api/v1/gate/bridges/bridge-hook/webhook",
                token,
                &body,
            );
            let err = error_text(&resp);
            assert_eq!(resp.status, 403, "{err}");
            assert!(err.contains("HOOK_SECRTE"), "{err}");
            assert!(err.contains("fl vault set HOOK_SECRTE"), "{err}");
            let value = resp.json_value().unwrap();
            assert!(value.get("plan").is_none() && value.get("status").is_none());
            assert!(
                tmux.log().is_empty(),
                "a refused webhook touched tmux: {}",
                tmux.log()
            );
            assert_eq!(socket_from(&listener), None, "a refused webhook was sent");
        }
    }

    #[test]
    fn bridge_webhook_refuses_inline_connector_and_tool_choices() {
        let _lock = TMUX_ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let tmux = FakeTmux::install(tmp.path());
        let listener = install_claude_tmux_route(tmp.path(), "felicity");
        install_wire_bridge_with(tmp.path(), r#"allowed_inline_connectors = ["gitlab"]"#);

        for content in [
            "/model github:delete_repo drop it",
            "/model gitlab:delete_repo drop it",
            "/model github hello",
        ] {
            let body = json!({
                "bridge_id": "ignored",
                "sender_id": "u1",
                "channel_id": "chan",
                "content": content,
            });
            let resp = call(
                &state,
                "POST",
                "/api/v1/gate/bridges/bridge-hook/webhook",
                OWNER,
                &body,
            );
            assert_eq!(resp.status, 403, "{content}: {}", error_text(&resp));
            assert!(tmux.log().is_empty(), "{content}: {}", tmux.log());
            assert_eq!(socket_from(&listener), None, "{content}");
        }
    }

    #[test]
    fn wire_send_never_lets_a_peer_send_as_the_owner() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let send = |token: &str, agent: Option<&str>, body: Value| -> String {
            let mut req = authed("POST", "/api/v1/wire/send", token, &body);
            if let Some(agent) = agent {
                req = req.with_header("X-Fl-Agent", agent);
            }
            let resp = handle_http_request(&state, &req);
            assert_eq!(resp.status, 200, "{body}: {}", error_text(&resp));
            resp.json_value().unwrap()["message"]["sender_name"]
                .as_str()
                .unwrap()
                .to_string()
        };
        let msg = |extra: Value| {
            let mut body = json!({ "to": ["felicity"], "subject": "s", "body": "b" });
            body.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            body
        };

        // A Peer claiming an owner name, or sending an unusable one, never becomes the owner.
        for claim in ["owner", "OWNER", " lmcfarlin ", "not a slug!"] {
            for key in ["sender_name", "from"] {
                let got = send(PEER, None, msg(json!({ key: claim })));
                assert_eq!(got, "peer", "{key}={claim:?}");
                let got = send(PEER, Some("ferris"), msg(json!({ key: claim })));
                assert_eq!(got, "ferris", "{key}={claim:?} as ferris");
            }
        }
        assert_eq!(send(PEER, Some("owner"), msg(json!({}))), "peer");
        // An honest Peer name is kept.
        assert_eq!(send(PEER, None, msg(json!({ "from": "ferris" }))), "ferris");
        // The Owner keeps its own label, and an unusable one falls back to `owner`.
        assert_eq!(send(OWNER, None, msg(json!({}))), "lmcfarlin");
        assert_eq!(
            send(OWNER, None, msg(json!({ "sender_name": "owner" }))),
            "owner"
        );
        assert_eq!(
            send(OWNER, None, msg(json!({ "sender_name": "not a slug!" }))),
            "owner"
        );
    }

    #[test]
    fn spin_up_refuses_the_owner_names_as_a_persona() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        for persona in ["owner", "lmcfarlin"] {
            for token in [OWNER, PEER] {
                let resp = call(
                    &state,
                    "POST",
                    "/api/v1/sessions/spin-up",
                    token,
                    &spin_up_body(persona),
                );
                assert_eq!(resp.status, 400, "{persona}: {}", error_text(&resp));
                assert!(
                    error_text(&resp).contains("persona"),
                    "{}",
                    error_text(&resp)
                );
            }
        }
    }

    // --- Record 29: artifact registry, archived copies, pruning -------------------------------

    fn artifacts_root_of(tmp: &TempDir) -> std::path::PathBuf {
        crate::artifacts::data_root(tmp.path())
    }

    fn artifacts_root_of_home(home: &std::path::Path) -> std::path::PathBuf {
        crate::artifacts::data_root(home)
    }

    fn managed_files(tmp: &TempDir) -> Vec<String> {
        let dir = crate::artifacts::managed_dir(&artifacts_root_of(tmp));
        let mut names: Vec<String> = fs::read_dir(dir)
            .map(|rd| {
                rd.flatten()
                    .map(|e| e.file_name().to_string_lossy().to_string())
                    .collect()
            })
            .unwrap_or_default();
        names.sort();
        names
    }

    fn list_artifacts(state: &HubState) -> Value {
        let resp = call(state, "GET", "/api/v1/artifacts/list", OWNER, &json!({}));
        assert_eq!(resp.status, 200, "{}", error_text(&resp));
        resp.json_value().unwrap()
    }

    fn prune(state: &HubState, token: &str, body: &Value) -> HttpResponse {
        call(state, "POST", "/api/v1/artifacts/prune", token, body)
    }

    #[test]
    fn artifact_list_reports_live_then_archived_then_drops_what_is_gone() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let att = tmp.path().join("attachments");
        fs::create_dir_all(&att).unwrap();
        let file = att.join("plan.md");
        fs::write(&file, "# plan").unwrap();
        let file_str = fs::canonicalize(&file).unwrap().display().to_string();

        let live = list_artifacts(&state);
        assert_eq!(live["pruned_count"], 0);
        assert_eq!(live["artifacts"].as_array().unwrap().len(), 1);
        assert_eq!(live["artifacts"][0]["status"], "live");
        assert_eq!(live["artifacts"][0]["path"], file_str.as_str());
        let reg = crate::artifacts::Registry::load(&artifacts_root_of(&tmp));
        assert_eq!(reg.entries.len(), 1);
        assert_eq!(reg.entries[0].canonical_path, file_str);
        assert!(reg.entries[0].managed_path.is_none());

        // Archive it, then lose the original: the managed copy is served in its place.
        let resp = prune(&state, OWNER, &json!({ "paths": [file_str] }));
        assert_eq!(resp.status, 200, "{}", error_text(&resp));
        assert_eq!(managed_files(&tmp).len(), 1);
        fs::remove_file(&file).unwrap();
        let archived = list_artifacts(&state);
        assert_eq!(archived["pruned_count"], 0);
        let item = &archived["artifacts"][0];
        assert_eq!(item["status"], "archived");
        assert_eq!(item["original_path"], file_str.as_str());
        let managed_dir = crate::artifacts::managed_dir(&artifacts_root_of(&tmp));
        let served = item["path"].as_str().unwrap();
        assert!(
            std::path::Path::new(served).starts_with(fs::canonicalize(&managed_dir).unwrap()),
            "{served}"
        );
        assert_eq!(item["name"], "plan.md");
        assert_eq!(item["kind"], "markdown");

        // The archived file previews even though its worktree-side original is gone.
        let preview = call(
            &state,
            "GET",
            &format!("/api/v1/artifacts/preview?path={served}"),
            OWNER,
            &json!({}),
        );
        assert_eq!(preview.status, 200, "{}", error_text(&preview));
        assert_eq!(preview.json_value().unwrap()["content"], "# plan");

        // Original and copy both gone: dropped from the response and the registry.
        for name in managed_files(&tmp) {
            fs::remove_file(managed_dir.join(name)).unwrap();
        }
        let gone = list_artifacts(&state);
        assert_eq!(gone["artifacts"], json!([]));
        assert_eq!(gone["pruned_count"], 1);
        assert!(
            crate::artifacts::Registry::load(&artifacts_root_of(&tmp))
                .entries
                .is_empty()
        );
        assert_eq!(list_artifacts(&state)["pruned_count"], 0);
    }

    #[test]
    fn archived_artifacts_preview_when_home_is_apart_from_the_repo() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        let home = tmp.path().join("home");
        fs::create_dir_all(&repo).unwrap();
        fs::create_dir_all(home.join("attachments")).unwrap();
        let state = HubState::new(HubServerConfig {
            store_path: home.join("store.redb"),
            repo_root: repo.clone(),
            owner_token: Some(OWNER.to_string()),
            home_override: Some(home.clone()),
            ..HubServerConfig::default()
        });
        let file = home.join("attachments/keep.md");
        fs::write(&file, "# kept").unwrap();
        let named = file.display().to_string();
        assert_eq!(
            prune(&state, OWNER, &json!({ "paths": [named] })).status,
            200
        );
        fs::remove_file(&file).unwrap();
        let listed = list_artifacts(&state);
        let item = &listed["artifacts"][0];
        assert_eq!(item["status"], "archived", "{listed}");
        let served = item["path"].as_str().unwrap().to_string();
        assert!(served.contains("/fl/artifacts/managed/"), "{served}");
        let preview = call(
            &state,
            "GET",
            &format!("/api/v1/artifacts/preview?path={served}"),
            OWNER,
            &json!({}),
        );
        assert_eq!(preview.status, 200, "{}", error_text(&preview));
        assert_eq!(preview.json_value().unwrap()["content"], "# kept");
        // Anything else under the managed root's parent stays out of reach.
        let registry = artifacts_root_of_home(&home).join("registry.json");
        let enc = registry.display().to_string();
        let denied = call(
            &state,
            "GET",
            &format!("/api/v1/artifacts/preview?path={enc}"),
            OWNER,
            &json!({}),
        );
        assert_eq!(denied.status, 403);
    }

    #[test]
    fn artifact_registry_ignores_a_managed_path_outside_the_managed_dir() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let secret = tmp.path().join("notes.md");
        fs::write(&secret, "private").unwrap();
        let gone = tmp.path().join("gone.md");
        let canon = fs::canonicalize(&secret).unwrap();
        crate::artifacts::with_registry(&artifacts_root_of(&tmp), |reg| {
            reg.entries.push(crate::artifacts::ArtifactEntry {
                path: gone.display().to_string(),
                canonical_path: gone.display().to_string(),
                managed_path: Some(canon.display().to_string()),
                name: "gone.md".into(),
                ext: "md".into(),
                kind: "markdown".into(),
                size_bytes: 7,
                session_id: None,
                status: "live".into(),
                updated_at_ms: 1,
                versions: Vec::new(),
            });
        });
        let listed = list_artifacts(&state);
        assert_eq!(listed["artifacts"], json!([]));
        assert_eq!(listed["pruned_count"], 1);
    }

    #[test]
    fn artifact_prune_is_owner_only_and_validates_its_body() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let url = "/api/v1/artifacts/prune";
        let unauth = handle_http_request(
            &state,
            &HttpRequest::new("POST", url).with_json_body(&json!({})),
        );
        assert_eq!(unauth.status, 401);
        let peer = prune(&state, PEER, &json!({}));
        assert_eq!(peer.status, 403, "{}", error_text(&peer));

        let owner_req = |body: &[u8]| {
            HttpRequest::new("POST", url)
                .with_header("Authorization", format!("Bearer {OWNER}"))
                .with_body(body.to_vec())
        };
        let malformed = handle_http_request(&state, &owner_req(b"{ nope"));
        assert_eq!(malformed.status, 400);
        let not_object = handle_http_request(&state, &owner_req(b"[1]"));
        assert_eq!(not_object.status, 400);
        for bad in [
            json!({ "paths": "a.md" }),
            json!({ "paths": [3] }),
            json!({ "worktree_path": 4 }),
            json!({ "session_id": [] }),
        ] {
            assert_eq!(prune(&state, OWNER, &bad).status, 400, "{bad}");
        }
        let empty = handle_http_request(&state, &owner_req(b""));
        assert_eq!(empty.status, 200);
        assert_eq!(
            empty.json_value().unwrap(),
            json!({ "ok": true, "pruned_count": 0, "archived_count": 0, "active_count": 0 })
        );
        assert!(managed_files(&tmp).is_empty());
    }

    #[test]
    fn artifact_prune_treats_dotdot_worktrees_the_same_whether_or_not_they_exist() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let root = tmp.path().display().to_string();
        let status = |wt: &str| prune(&state, OWNER, &json!({ "worktree_path": wt })).status;
        // A missing path inside the root is "nothing to archive"; the prune still runs.
        assert_eq!(status(&format!("{root}/not-created-yet")), 200);
        // Climbing out answers the same whether the target exists or not: refused (a `..`
        // is forbidden before any existence check, so nothing outside the roots is revealed).
        let sibling_missing = format!("{root}/../fl-audit-no-such-dir-1f3a");
        let sibling_exists = format!("{root}/..");
        assert_eq!(status(&sibling_missing), 403);
        assert_eq!(status(&sibling_exists), 403);
        assert_eq!(status("../fl-audit-no-such-dir-1f3a"), 403);
        assert_eq!(
            status(&format!("{root}/a/../../fl-audit-no-such-dir-1f3a")),
            403
        );
    }

    #[test]
    fn artifact_prune_copies_only_small_user_facing_files_inside_the_worktree() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let wt = tmp.path().join("wt");
        fs::create_dir_all(wt.join("docs")).unwrap();
        fs::write(wt.join("docs/notes.md"), "# notes").unwrap();
        fs::write(wt.join("diagram.mmd"), "graph TD;A-->B").unwrap();
        fs::write(wt.join("big.png"), vec![0u8; 5 * 1024 * 1024 + 1]).unwrap();
        fs::write(wt.join("main.rs"), "fn main() {}").unwrap();
        // Same file name elsewhere in the repo: named, but outside the worktree.
        fs::write(tmp.path().join("notes.md"), "# other notes").unwrap();
        let named: Vec<String> = ["docs/notes.md", "diagram.mmd", "big.png", "main.rs"]
            .iter()
            .map(|p| wt.join(p).display().to_string())
            .chain([tmp.path().join("notes.md").display().to_string()])
            .collect();

        let resp = prune(
            &state,
            OWNER,
            &json!({ "worktree_path": wt.display().to_string(), "paths": named }),
        );
        assert_eq!(resp.status, 200, "{}", error_text(&resp));
        let out = resp.json_value().unwrap();
        assert_eq!(out["ok"], true);
        assert_eq!(out["pruned_count"], 0);
        assert_eq!(out["active_count"], 2, "{out}");
        let managed = managed_files(&tmp);
        assert_eq!(managed.len(), 2, "{managed:?}");
        assert!(managed.iter().any(|n| n.ends_with("-notes.md")));
        assert!(managed.iter().any(|n| n.ends_with("-diagram.mmd")));
        assert!(managed.iter().all(|n| !n.contains('/')));
        let reg = crate::artifacts::Registry::load(&artifacts_root_of(&tmp));
        assert_eq!(reg.entries.len(), 2);
        assert!(reg.entries.iter().all(|e| e.managed_path.is_some()));
        assert!(reg.entries.iter().all(|e| e.status == "live"));

        // Pruning again re-copies in place: no duplicates.
        let again = prune(
            &state,
            OWNER,
            &json!({ "worktree_path": wt.display().to_string(), "paths": [wt.join("diagram.mmd").display().to_string()] }),
        );
        assert_eq!(again.status, 200);
        assert_eq!(managed_files(&tmp), managed);
    }

    #[test]
    fn artifact_prune_refuses_worktrees_and_paths_outside_the_allowed_roots() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let outside = TempDir::new().unwrap();
        fs::write(outside.path().join("leak.md"), "# leak").unwrap();

        let resp = prune(
            &state,
            OWNER,
            &json!({ "worktree_path": outside.path().display().to_string() }),
        );
        assert_eq!(resp.status, 403, "{}", error_text(&resp));
        let resp = prune(
            &state,
            OWNER,
            &json!({ "paths": [outside.path().join("leak.md").display().to_string()] }),
        );
        assert_eq!(resp.status, 403, "{}", error_text(&resp));
        // A missing path outside the roots is refused the same way: no existence oracle.
        let resp = prune(
            &state,
            OWNER,
            &json!({ "worktree_path": outside.path().join("nope").display().to_string() }),
        );
        assert_eq!(resp.status, 403);
        // Forbidden names inside the roots.
        fs::create_dir_all(tmp.path().join("repo/.git")).unwrap();
        for forbidden in ["repo/.git", "repo/../repo"] {
            let resp = prune(
                &state,
                OWNER,
                &json!({ "worktree_path": tmp.path().join(forbidden).display().to_string() }),
            );
            assert_eq!(resp.status, 403, "{forbidden}");
        }
        let env_file = tmp.path().join(".env");
        fs::write(&env_file, "TOKEN=1").unwrap();
        let resp = prune(
            &state,
            OWNER,
            &json!({ "paths": [env_file.display().to_string()] }),
        );
        assert_eq!(resp.status, 403);
        // A symlink in the worktree that leads outside the roots is refused, not followed.
        let wt = tmp.path().join("wt");
        fs::create_dir_all(&wt).unwrap();
        std::os::unix::fs::symlink(outside.path().join("leak.md"), wt.join("link.md")).unwrap();
        let resp = prune(
            &state,
            OWNER,
            &json!({ "worktree_path": wt.display().to_string(),
                     "paths": [wt.join("link.md").display().to_string()] }),
        );
        assert_eq!(resp.status, 403);
        assert!(managed_files(&tmp).is_empty());
    }

    #[test]
    fn artifact_prune_skips_tampered_registry_entries() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let wt = tmp.path().join("wt");
        let other = tmp.path().join("other");
        fs::create_dir_all(&wt).unwrap();
        fs::create_dir_all(other.join(".git")).unwrap();
        fs::write(wt.join("ok.md"), "# ok").unwrap();
        fs::write(other.join("elsewhere.md"), "# elsewhere").unwrap();
        fs::write(other.join(".git/hidden.md"), "# hidden").unwrap();
        let outside = TempDir::new().unwrap();
        fs::write(outside.path().join("leak.md"), "# leak").unwrap();
        std::os::unix::fs::symlink(outside.path().join("leak.md"), wt.join("link.md")).unwrap();
        let entry = |p: &std::path::Path| crate::artifacts::ArtifactEntry {
            path: p.display().to_string(),
            canonical_path: p.display().to_string(),
            managed_path: None,
            name: "x.md".into(),
            ext: "md".into(),
            kind: "markdown".into(),
            size_bytes: 1,
            session_id: None,
            status: "live".into(),
            updated_at_ms: 1,
            versions: Vec::new(),
        };
        let canon_wt = fs::canonicalize(&wt).unwrap();
        crate::artifacts::with_registry(&artifacts_root_of(&tmp), |reg| {
            for p in [
                canon_wt.join("ok.md"),
                fs::canonicalize(&other).unwrap().join("elsewhere.md"),
                fs::canonicalize(&other).unwrap().join(".git/hidden.md"),
                canon_wt.join("link.md"),
            ] {
                reg.entries.push(entry(&p));
            }
        });
        let resp = prune(
            &state,
            OWNER,
            &json!({ "worktree_path": wt.display().to_string() }),
        );
        assert_eq!(resp.status, 200, "{}", error_text(&resp));
        let managed = managed_files(&tmp);
        assert_eq!(managed.len(), 1, "{managed:?}");
        assert!(managed[0].ends_with("-ok.md"));
    }

    #[test]
    fn a_later_session_id_cannot_retag_a_listed_artifact_and_attachments_stay_untagged() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let brain = tmp.path().join(".gemini/antigravity-cli/brain");
        fs::create_dir_all(brain.join("sess-a")).unwrap();
        fs::create_dir_all(brain.join("sess-b")).unwrap();
        fs::write(brain.join("sess-a/plan.md"), "# plan").unwrap();
        // sess-b can reach the same file (a link inside the allowed brain root).
        std::os::unix::fs::symlink("../sess-a/plan.md", brain.join("sess-b/plan.md")).unwrap();
        fs::create_dir_all(tmp.path().join("attachments")).unwrap();
        fs::write(tmp.path().join("attachments/shared.md"), "# shared").unwrap();

        let list_as = |sid: &str| {
            let resp = call(
                &state,
                "GET",
                &format!("/api/v1/artifacts/list?session_id={sid}"),
                PEER,
                &json!({}),
            );
            assert_eq!(resp.status, 200, "{}", error_text(&resp));
        };
        let session_of = |name: &str| {
            crate::artifacts::Registry::load(&artifacts_root_of(&tmp))
                .entries
                .into_iter()
                .find(|e| e.name == name)
                .unwrap_or_else(|| panic!("no entry for {name}"))
                .session_id
        };
        list_as("sess-a");
        let first = session_of("plan.md");
        assert!(
            first.as_deref().is_some_and(|s| s.contains("sess-a")),
            "{first:?}"
        );
        assert_eq!(
            session_of("shared.md"),
            None,
            "attachments belong to no session"
        );
        list_as("sess-b");
        assert_eq!(session_of("plan.md"), first, "first owner is kept");
        assert_eq!(session_of("shared.md"), None);
    }

    #[test]
    fn prune_with_a_missing_worktree_archives_nothing_from_paths() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let elsewhere = tmp.path().join("elsewhere.md");
        fs::write(&elsewhere, "# elsewhere").unwrap();
        let named = elsewhere.display().to_string();
        let gone = tmp.path().join("wt-gone").display().to_string();

        let resp = prune(
            &state,
            OWNER,
            &json!({ "worktree_path": gone, "paths": [named] }),
        );
        assert_eq!(resp.status, 200, "{}", error_text(&resp));
        let out = resp.json_value().unwrap();
        assert_eq!(out["archived_count"], 0, "{out}");
        assert!(managed_files(&tmp).is_empty());
        assert!(
            crate::artifacts::Registry::load(&artifacts_root_of(&tmp))
                .entries
                .is_empty()
        );

        // With no worktree named, the same path is archived.
        assert_eq!(
            prune(&state, OWNER, &json!({ "paths": [named] })).status,
            200
        );
        assert_eq!(managed_files(&tmp).len(), 1);
    }

    #[test]
    fn prune_skips_a_current_copy_and_caps_the_files_per_call() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let wt = tmp.path().join("wt");
        fs::create_dir_all(&wt).unwrap();
        fs::write(wt.join("keep.md"), "# keep").unwrap();
        let wt_arg = wt.display().to_string();
        let body =
            json!({ "worktree_path": wt_arg, "paths": [wt.join("keep.md").display().to_string()] });
        assert_eq!(prune(&state, OWNER, &body).status, 200);
        let dir = crate::artifacts::managed_dir(&artifacts_root_of(&tmp));
        let copy = dir.join(&managed_files(&tmp)[0]);
        let first = fs::metadata(&copy).unwrap().modified().unwrap();
        std::thread::sleep(std::time::Duration::from_millis(20));
        assert_eq!(prune(&state, OWNER, &body).status, 200);
        assert_eq!(
            fs::metadata(&copy).unwrap().modified().unwrap(),
            first,
            "not copied again"
        );
        // The registry still records the copy.
        let reg = crate::artifacts::Registry::load(&artifacts_root_of(&tmp));
        assert!(reg.entries[0].managed_path.is_some());

        let many = tmp.path().join("many");
        fs::create_dir_all(&many).unwrap();
        let paths: Vec<String> = (0..205)
            .map(|i| {
                let f = many.join(format!("n{i}.md"));
                fs::write(&f, format!("# {i}")).unwrap();
                f.display().to_string()
            })
            .collect();
        let resp = prune(
            &state,
            OWNER,
            &json!({ "worktree_path": many.display().to_string(), "paths": paths }),
        );
        assert_eq!(resp.status, 200, "{}", error_text(&resp));
        // 1 from the first call plus at most 200 more.
        assert_eq!(
            managed_files(&tmp).len(),
            201,
            "{}",
            managed_files(&tmp).len()
        );
    }

    fn teardown_body(body: &mut Value, cwd: &std::path::Path) {
        body["cwd"] = json!(cwd.display().to_string());
    }

    fn seed_artifact(tmp: &TempDir, file: &std::path::Path, session: &str) {
        let canon = fs::canonicalize(file).unwrap();
        crate::artifacts::with_registry(&artifacts_root_of(tmp), |reg| {
            reg.entries.push(crate::artifacts::ArtifactEntry {
                path: canon.display().to_string(),
                canonical_path: canon.display().to_string(),
                managed_path: None,
                name: "report.md".into(),
                ext: "md".into(),
                kind: "markdown".into(),
                size_bytes: 8,
                session_id: Some(session.into()),
                status: "live".into(),
                updated_at_ms: 1,
                versions: Vec::new(),
            });
        });
    }

    #[test]
    fn teardown_conflicts_leave_artifacts_untouched() {
        for ambiguous in [true, false] {
            let tmp = TempDir::new().unwrap();
            let state = test_hub_state(&tmp);
            let wt = tmp.path().join("wt-ada");
            fs::create_dir_all(&wt).unwrap();
            fs::write(wt.join("report.md"), "# report").unwrap();
            let mut body = spin_up_body("ada");
            teardown_body(&mut body, &wt);
            assert_eq!(spin_up(&state, &body).status, 200);
            seed_artifact(&tmp, &wt.join("report.md"), "claude:ada");
            let id = if ambiguous {
                body["vendor"] = json!("codex");
                assert_eq!(spin_up(&state, &body).status, 200);
                "ada"
            } else {
                let home = tmp.path().to_owned();
                api::BEFORE_TEARDOWN.with(|slot| {
                    slot.replace(Some(Box::new(move || {
                        install_route(&home, "ada", muse_route("new", None));
                    })));
                });
                "claude:ada"
            };
            let torn = decommission_as(&state, OWNER, id, "teardown");
            assert_eq!(torn.status, 409);
            assert!(managed_files(&tmp).is_empty(), "{id}");
            let reg = crate::artifacts::Registry::load(&artifacts_root_of(&tmp));
            assert!(reg.entries[0].managed_path.is_none());
            assert!(reg.entries[0].versions.is_empty());
        }
    }

    #[test]
    fn teardown_archives_the_sessions_artifacts_and_survives_an_archive_failure() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let wt = tmp.path().join("wt-felicity");
        fs::create_dir_all(&wt).unwrap();
        fs::write(wt.join("report.md"), "# report").unwrap();
        let mut body = spin_up_body("felicity");
        teardown_body(&mut body, &wt);
        assert_eq!(spin_up(&state, &body).status, 200);
        seed_artifact(&tmp, &wt.join("report.md"), "claude:felicity");

        // Prepare never archives.
        let prepared = decommission_as(&state, OWNER, "claude%3Afelicity", "prepare");
        assert_eq!(prepared.status, 200, "{}", error_text(&prepared));
        assert!(managed_files(&tmp).is_empty());

        let torn = decommission_as(&state, OWNER, "claude%3Afelicity", "teardown");
        assert_eq!(torn.status, 200, "{}", error_text(&torn));
        assert_eq!(torn.json_value().unwrap()["status"], "decommissioned");
        let managed = managed_files(&tmp);
        assert_eq!(managed.len(), 1, "{managed:?}");
        let reg = crate::artifacts::Registry::load(&artifacts_root_of(&tmp));
        assert!(reg.entries[0].managed_path.is_some());

        // The worktree goes; its report is still listed, from the archive.
        fs::remove_dir_all(&wt).unwrap();
        let listed = list_artifacts(&state);
        assert_eq!(listed["artifacts"][0]["status"], "archived");
        assert_eq!(listed["artifacts"][0]["name"], "report.md");

        // An archive that cannot be written never blocks a teardown or changes its status.
        let wt2 = tmp.path().join("wt-ada");
        fs::create_dir_all(&wt2).unwrap();
        fs::write(wt2.join("report.md"), "# report").unwrap();
        let mut body = spin_up_body("ada");
        teardown_body(&mut body, &wt2);
        assert_eq!(spin_up(&state, &body).status, 200);
        seed_artifact(&tmp, &wt2.join("report.md"), "claude:ada");
        let root = artifacts_root_of(&tmp);
        fs::remove_dir_all(&root).unwrap();
        fs::create_dir_all(root.parent().unwrap()).unwrap();
        fs::write(&root, "not a directory").unwrap();
        let torn = decommission_as(&state, OWNER, "claude%3Aada", "teardown");
        assert_eq!(torn.status, 200, "{}", error_text(&torn));
        assert_eq!(torn.json_value().unwrap()["status"], "decommissioned");
    }

    #[test]
    fn a_refused_peer_teardown_archives_nothing() {
        use fl_core::agent::{AgentRole, RegisterAgentArgs};
        use fl_core::store::AgentRegistry;

        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let wt = tmp.path().join("wt-ada");
        fs::create_dir_all(&wt).unwrap();
        fs::write(wt.join("report.md"), "# report").unwrap();
        let mut body = spin_up_body("ada");
        teardown_body(&mut body, &wt);
        assert_eq!(spin_up(&state, &body).status, 200);
        assert_eq!(
            decommission_as(&state, OWNER, "claude%3Aada", "teardown").status,
            200
        );
        // The persona registers again outside the lifecycle: a Peer may not retire it, but the
        // stale record still names the worktree.
        state
            .open_store()
            .unwrap()
            .register_agent(RegisterAgentArgs {
                display_name: "Ada".into(),
                email: Some("ada@example.org".into()),
                project: "FerroLoop".into(),
                role: AgentRole::Assistant,
                extra_areas: Vec::new(),
                create_area: true,
                replace: true,
                at: stamp::now(),
                by: "ada".into(),
            })
            .unwrap();
        let root = artifacts_root_of(&tmp);
        let _ = fs::remove_dir_all(&root);
        seed_artifact(&tmp, &wt.join("report.md"), "claude:ada");

        let resp = decommission_as(&state, PEER, "claude%3Aada", "teardown");
        assert_eq!(resp.status, 403, "{}", error_text(&resp));
        assert!(managed_files(&tmp).is_empty());
        let reg = crate::artifacts::Registry::load(&root);
        assert!(reg.entries[0].managed_path.is_none());

        // The Owner is let through, and then it does archive.
        let resp = decommission_as(&state, OWNER, "claude%3Aada", "teardown");
        assert_eq!(resp.status, 200, "{}", error_text(&resp));
        assert_eq!(managed_files(&tmp).len(), 1);
    }

    // --- Record 4: unified settings ----------------------------------------------------------

    fn default_settings_json() -> Value {
        json!({
            "theme_preference": "dark",
            "timezone": "UTC",
            "subsystems": {
                "ferrogate_enabled": true,
                "ferrostate_enabled": true,
                "ferrostep_enabled": true,
            },
            "notifications": {
                "notify_on_pr_review": true,
                "notify_on_session_error": true,
                "notify_on_wire_urgent": true,
                "sound_enabled": false,
            },
            "hub_connection": { "auto_reconnect_ws": true, "poll_interval_secs": 10 },
        })
    }

    #[test]
    fn settings_get_returns_defaults_for_any_authenticated_caller() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let unauth = handle_http_request(&state, &HttpRequest::new("GET", "/api/v1/settings"));
        assert_eq!(unauth.status, 401);
        for token in [OWNER, PEER] {
            let resp = call(&state, "GET", "/api/v1/settings", token, &json!({}));
            assert_eq!(resp.status, 200, "{}", error_text(&resp));
            assert_eq!(resp.json_value().unwrap(), default_settings_json());
        }
        // Reading never writes the file.
        assert!(
            !tmp.path()
                .join(".config/fl/ferrodeck-settings.json")
                .exists()
        );
    }

    #[test]
    fn settings_put_is_owner_only_merges_partials_and_persists() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let url = "/api/v1/settings";
        let peer = call(
            &state,
            "PUT",
            url,
            PEER,
            &json!({ "theme_preference": "light" }),
        );
        assert_eq!(peer.status, 403, "{}", error_text(&peer));
        assert_eq!(
            call(&state, "GET", url, PEER, &json!({}))
                .json_value()
                .unwrap(),
            default_settings_json()
        );

        let resp = call(
            &state,
            "PUT",
            url,
            OWNER,
            &json!({
                "theme_preference": "system",
                "notifications": { "sound_enabled": true },
                "hub_connection": { "poll_interval_secs": 30 },
            }),
        );
        assert_eq!(resp.status, 200, "{}", error_text(&resp));
        let mut expected = default_settings_json();
        expected["theme_preference"] = json!("system");
        expected["notifications"]["sound_enabled"] = json!(true);
        expected["hub_connection"]["poll_interval_secs"] = json!(30);
        assert_eq!(resp.json_value().unwrap(), expected);

        // A second partial keeps the first one's changes.
        let resp = call(
            &state,
            "PUT",
            url,
            OWNER,
            &json!({ "subsystems": { "ferrostep_enabled": false } }),
        );
        assert_eq!(resp.status, 200);
        expected["subsystems"]["ferrostep_enabled"] = json!(false);
        assert_eq!(resp.json_value().unwrap(), expected);

        // Persisted: a fresh hub over the same home reads them back.
        let reloaded = test_hub_state(&tmp);
        let resp = call(&reloaded, "GET", url, PEER, &json!({}));
        assert_eq!(resp.json_value().unwrap(), expected);
        let on_disk: Value = serde_json::from_slice(
            &fs::read(tmp.path().join(".config/fl/ferrodeck-settings.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(on_disk, expected);
    }

    #[test]
    fn settings_put_rejects_bad_values_without_changing_anything() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let url = "/api/v1/settings";
        for bad in [
            json!({ "hub_connection": { "poll_interval_secs": 1 } }),
            json!({ "hub_connection": { "poll_interval_secs": 301 } }),
            json!({ "hub_connection": { "poll_interval_secs": -5 } }),
            json!({ "hub_connection": { "poll_interval_secs": "10" } }),
            json!({ "theme_preference": "purple" }),
            json!({ "theme_preference": 3 }),
            json!({ "colour": "red" }),
            json!({ "subsystems": { "ferrobogus_enabled": true } }),
            json!({ "notifications": { "sound_enabled": "loud" } }),
            // Valid fields beside an invalid one are not applied.
            json!({ "theme_preference": "light", "hub_connection": { "poll_interval_secs": 1 } }),
        ] {
            let resp = call(&state, "PUT", url, OWNER, &bad);
            assert_eq!(resp.status, 400, "{bad}: {}", error_text(&resp));
        }
        let ok = call(
            &state,
            "PUT",
            url,
            OWNER,
            &json!({ "hub_connection": { "poll_interval_secs": 2 } }),
        );
        assert_eq!(ok.status, 200);
        let ok = call(
            &state,
            "PUT",
            url,
            OWNER,
            &json!({ "hub_connection": { "poll_interval_secs": 300 } }),
        );
        assert_eq!(ok.status, 200);
        let bad_json = handle_http_request(
            &state,
            &HttpRequest::new("PUT", url)
                .with_header("Authorization", format!("Bearer {OWNER}"))
                .with_body(b"{ nope".to_vec()),
        );
        assert_eq!(bad_json.status, 400);
        // Nothing but the two valid interval changes ever reached the file.
        let mut expected = default_settings_json();
        expected["hub_connection"]["poll_interval_secs"] = json!(300);
        assert_eq!(
            call(&state, "GET", url, OWNER, &json!({}))
                .json_value()
                .unwrap(),
            expected
        );
    }

    #[test]
    fn settings_load_survives_a_damaged_file() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let path = tmp.path().join(".config/fl/ferrodeck-settings.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            r#"{"theme_preference":"light","hub_connection":{"poll_interval_secs":"x"}}"#,
        )
        .unwrap();
        let resp = call(&state, "GET", "/api/v1/settings", OWNER, &json!({}));
        assert_eq!(resp.status, 200);
        let mut expected = default_settings_json();
        expected["theme_preference"] = json!("light");
        assert_eq!(resp.json_value().unwrap(), expected);
        fs::write(&path, "\u{0}garbage").unwrap();
        let resp = call(&state, "GET", "/api/v1/settings", OWNER, &json!({}));
        assert_eq!(resp.json_value().unwrap(), default_settings_json());
    }

    #[test]
    fn settings_put_broadcasts_settings_updated_and_a_refused_one_does_not() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let mut rx = state.subscribe();
        assert_eq!(
            call(
                &state,
                "PUT",
                "/api/v1/settings",
                PEER,
                &json!({ "theme_preference": "light" })
            )
            .status,
            403
        );
        assert_eq!(
            call(
                &state,
                "PUT",
                "/api/v1/settings",
                OWNER,
                &json!({ "theme_preference": "bad" })
            )
            .status,
            400
        );
        assert!(rx.try_recv().is_err(), "a refused PUT must not broadcast");

        let resp = call(
            &state,
            "PUT",
            "/api/v1/settings",
            OWNER,
            &json!({ "theme_preference": "light" }),
        );
        assert_eq!(resp.status, 200);
        let frame = rx.try_recv().expect("settings.updated frame");
        assert_eq!(frame.channel, "settings");
        assert_eq!(frame.event, "settings.updated");
        assert_eq!(frame.data, resp.json_value().unwrap());
        assert_eq!(frame.data["theme_preference"], "light");
    }

    // --- Records 52 and 53: cloud adapter settings -------------------------------------------

    const CLOUD_URL: &str = "/api/v1/cloud/adapters";

    fn cloud_file(tmp: &TempDir) -> std::path::PathBuf {
        tmp.path().join(".config/fl/cloud-adapters.json")
    }

    fn default_cloud_json() -> Value {
        json!({
            "store_sync": {
                "provider": "none",
                "sync_mode": "local_cache",
                "endpoint_url": "",
                "enabled": false,
            },
            "gate_cloud": {
                "registry_provider": "none",
                "relay_endpoint_url": "",
                "secret_manager_enabled": false,
                "model_armor_enabled": false,
                "endpoint_url": "",
                "enabled": false,
            },
        })
    }

    #[test]
    fn cloud_adapters_get_returns_defaults_for_any_authenticated_caller() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let unauth = handle_http_request(&state, &HttpRequest::new("GET", CLOUD_URL));
        assert_eq!(unauth.status, 401);
        for token in [OWNER, PEER] {
            let resp = call(&state, "GET", CLOUD_URL, token, &json!({}));
            assert_eq!(resp.status, 200, "{}", error_text(&resp));
            assert_eq!(resp.json_value().unwrap(), default_cloud_json());
        }
        assert!(!cloud_file(&tmp).exists(), "reading never writes the file");
    }

    #[test]
    fn cloud_adapters_put_is_owner_only_and_a_peer_touches_no_file() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let peer = call(
            &state,
            "PUT",
            CLOUD_URL,
            PEER,
            &json!({ "store_sync": { "enabled": true } }),
        );
        assert_eq!(peer.status, 403, "{}", error_text(&peer));
        // The gate runs before anything else: a Peer's malformed body is a 403, not a 400, and
        // neither the file nor its directory appears.
        let peer_bad = handle_http_request(
            &state,
            &HttpRequest::new("PUT", CLOUD_URL)
                .with_header("Authorization", format!("Bearer {PEER}"))
                .with_body(b"{ nope".to_vec()),
        );
        assert_eq!(peer_bad.status, 403);
        assert!(!cloud_file(&tmp).exists());
        assert!(!tmp.path().join(".config/fl").exists());
        // And it never reaches a damaged file either.
        fs::create_dir_all(cloud_file(&tmp).parent().unwrap()).unwrap();
        fs::write(cloud_file(&tmp), "{ damaged").unwrap();
        let again = call(&state, "PUT", CLOUD_URL, PEER, &json!({}));
        assert_eq!(again.status, 403);
        assert_eq!(fs::read(cloud_file(&tmp)).unwrap(), b"{ damaged");
    }

    #[test]
    fn cloud_adapters_put_merges_partials_persists_and_honours_the_alias() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let resp = call(
            &state,
            "PUT",
            CLOUD_URL,
            OWNER,
            &json!({ "store_sync": { "provider": "gcp", "endpoint_url": "https://sync.example.com/v1" } }),
        );
        assert_eq!(resp.status, 200, "{}", error_text(&resp));
        let mut expected = default_cloud_json();
        expected["store_sync"]["provider"] = json!("gcp");
        expected["store_sync"]["endpoint_url"] = json!("https://sync.example.com/v1");
        assert_eq!(resp.json_value().unwrap(), expected);

        // The `gate_registry` alias is read; the answer and the file say `gate_cloud`.
        let resp = call(
            &state,
            "PUT",
            CLOUD_URL,
            OWNER,
            &json!({
                "gate_registry": { "registry_provider": "aws", "relay_endpoint_url": "http://127.0.0.1:8099/r" },
                "store_sync": { "sync_mode": "cloud_pre_cache", "enabled": true },
            }),
        );
        assert_eq!(resp.status, 200, "{}", error_text(&resp));
        expected["gate_cloud"]["registry_provider"] = json!("aws");
        expected["gate_cloud"]["relay_endpoint_url"] = json!("http://127.0.0.1:8099/r");
        expected["store_sync"]["sync_mode"] = json!("cloud_pre_cache");
        expected["store_sync"]["enabled"] = json!(true);
        assert_eq!(resp.json_value().unwrap(), expected);
        let resp = call(
            &state,
            "PUT",
            CLOUD_URL,
            OWNER,
            &json!({ "gate_cloud": { "model_armor_enabled": true, "endpoint_url": "https://registry.example.com", "enabled": true } }),
        );
        assert_eq!(resp.status, 200, "{}", error_text(&resp));
        expected["gate_cloud"]["model_armor_enabled"] = json!(true);
        expected["gate_cloud"]["endpoint_url"] = json!("https://registry.example.com");
        expected["gate_cloud"]["enabled"] = json!(true);
        assert_eq!(resp.json_value().unwrap(), expected);
        // An empty body changes nothing.
        let resp = call(&state, "PUT", CLOUD_URL, OWNER, &json!({}));
        assert_eq!(resp.json_value().unwrap(), expected);

        // Persisted across a fresh hub, readable by a Peer, 0600 on disk, `gate_cloud` only.
        let reloaded = test_hub_state(&tmp);
        let resp = call(&reloaded, "GET", CLOUD_URL, PEER, &json!({}));
        assert_eq!(resp.json_value().unwrap(), expected);
        let on_disk: Value = serde_json::from_slice(&fs::read(cloud_file(&tmp)).unwrap()).unwrap();
        assert_eq!(on_disk, expected);
        let mode = fs::metadata(cloud_file(&tmp)).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn cloud_adapters_put_rejects_bad_bodies_without_changing_anything() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let seed = call(
            &state,
            "PUT",
            CLOUD_URL,
            OWNER,
            &json!({ "store_sync": { "provider": "azure" } }),
        );
        assert_eq!(seed.status, 200);
        let before = fs::read(cloud_file(&tmp)).unwrap();
        for bad in [
            json!({ "colour": "red" }),
            json!({ "store_sync": { "bogus": true } }),
            json!({ "gate_cloud": { "bogus": true } }),
            json!({ "gate_cloud": {}, "gate_registry": {} }),
            json!({ "store_sync": { "provider": "ibm" } }),
            json!({ "store_sync": { "provider": 3 } }),
            json!({ "store_sync": { "sync_mode": "write_sometimes" } }),
            json!({ "gate_cloud": { "registry_provider": "GCP" } }),
            json!({ "store_sync": { "enabled": "yes" } }),
            json!({ "store_sync": { "endpoint_url": "http://example.com" } }),
            json!({ "store_sync": { "endpoint_url": "https://169.254.169.254/latest" } }),
            json!({ "store_sync": { "endpoint_url": "https://user:pw@example.com" } }),
            json!({ "gate_cloud": { "relay_endpoint_url": "https://10.0.0.5" } }),
            json!({ "gate_cloud": { "endpoint_url": "https://0x7f000001" } }),
            json!({ "gate_cloud": { "endpoint_url": "https://example.com/#x" } }),
            // A valid field beside an invalid one is not applied.
            json!({ "store_sync": { "enabled": true }, "gate_cloud": { "endpoint_url": "ftp://x" } }),
        ] {
            let resp = call(&state, "PUT", CLOUD_URL, OWNER, &bad);
            assert_eq!(resp.status, 400, "{bad}: {}", error_text(&resp));
            assert!(!error_text(&resp).is_empty(), "{bad}");
            assert_eq!(fs::read(cloud_file(&tmp)).unwrap(), before, "{bad}");
        }
        let bad_json = handle_http_request(
            &state,
            &HttpRequest::new("PUT", CLOUD_URL)
                .with_header("Authorization", format!("Bearer {OWNER}"))
                .with_body(b"{ nope".to_vec()),
        );
        assert_eq!(bad_json.status, 400);
        let not_object = handle_http_request(
            &state,
            &HttpRequest::new("PUT", CLOUD_URL)
                .with_header("Authorization", format!("Bearer {OWNER}"))
                .with_body(b"[1]".to_vec()),
        );
        assert_eq!(not_object.status, 400);
        assert_eq!(fs::read(cloud_file(&tmp)).unwrap(), before);
        // Clearing a URL, and a loopback http URL, are fine.
        for ok in [
            json!({ "store_sync": { "endpoint_url": "" } }),
            json!({ "store_sync": { "endpoint_url": "http://localhost:8080" } }),
            json!({ "store_sync": { "endpoint_url": "http://[::1]:8080/x" } }),
        ] {
            assert_eq!(
                call(&state, "PUT", CLOUD_URL, OWNER, &ok).status,
                200,
                "{ok}"
            );
        }
    }

    #[test]
    fn cloud_adapters_a_damaged_file_is_a_500_and_stays_untouched() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let path = cloud_file(&tmp);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        for damaged in [
            &b"{ not json"[..],
            br#"{"store_sync":{"enabled":"yes"}}"#,
            br#"{"store_sync":{"endpoint_url":"https://10.0.0.5"}}"#,
        ] {
            fs::write(&path, damaged).unwrap();
            for token in [OWNER, PEER] {
                let resp = call(&state, "GET", CLOUD_URL, token, &json!({}));
                assert_eq!(resp.status, 500);
                let msg = error_text(&resp);
                assert_eq!(msg, cloud_adapters::UNREADABLE_MESSAGE);
                assert!(
                    !msg.contains(tmp.path().to_str().unwrap()),
                    "no path in the message"
                );
            }
            let put = call(
                &state,
                "PUT",
                CLOUD_URL,
                OWNER,
                &json!({ "store_sync": { "enabled": true } }),
            );
            assert_eq!(put.status, 500);
            assert_eq!(error_text(&put), cloud_adapters::UNREADABLE_MESSAGE);
            assert_eq!(
                fs::read(&path).unwrap(),
                damaged,
                "never reset or overwritten"
            );
        }
        // A body that does not parse is a 400 whatever the file holds.
        let put = call(&state, "PUT", CLOUD_URL, OWNER, &json!({ "colour": 1 }));
        assert_eq!(put.status, 400);
    }

    #[test]
    fn cloud_adapters_put_broadcasts_and_a_refused_one_does_not() {
        let tmp = TempDir::new().unwrap();
        let state = test_hub_state(&tmp);
        let mut rx = state.subscribe();
        let refused = [
            (PEER, json!({ "store_sync": { "enabled": true } })),
            (OWNER, json!({ "store_sync": { "provider": "bad" } })),
        ];
        for (token, body) in refused {
            let resp = call(&state, "PUT", CLOUD_URL, token, &body);
            assert!(resp.status == 403 || resp.status == 400);
        }
        assert!(rx.try_recv().is_err(), "a refused PUT must not broadcast");
        let resp = call(
            &state,
            "PUT",
            CLOUD_URL,
            OWNER,
            &json!({ "gate_cloud": { "secret_manager_enabled": true } }),
        );
        assert_eq!(resp.status, 200);
        let frame = rx.try_recv().expect("cloud_adapters.updated frame");
        assert_eq!(frame.channel, "cloud_adapters");
        assert_eq!(frame.event, "cloud_adapters.updated");
        assert_eq!(frame.data, resp.json_value().unwrap());
        assert_eq!(frame.data["gate_cloud"]["secret_manager_enabled"], true);
    }
}
