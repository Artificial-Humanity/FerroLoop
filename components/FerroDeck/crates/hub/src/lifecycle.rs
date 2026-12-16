//! Hosted agent session lifecycle: spin-up, two-phase decommission, and restart of sessions that
//! FerroDeck and `fl agent` manage (Issue #82 / #69).
//!
//! The functions are generic over the agent registry and state store, so the hub's HTTP handlers
//! (`crates/hub/src/api.rs`) and `fl agent spin-up|decommission` share one implementation. Hub-only
//! concerns (the in-memory operator prompt queue) reach this module through caller closures or the
//! returned `handshake_dispatched` flag.

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use fl_core::agent::{AgentRecord, AgentRole, AgentStatus, RegisterAgentArgs};
use fl_core::state::{
    MergeMode, RuntimeEntry, SensitivityPatch, StateConcern, StatePayload, StateScope,
    UpsertStateArgs, validate_slug,
};
use fl_core::store::{AgentRegistry, StateStore, StoreError};
use fl_exec::stamp;
use fl_wire::dispatcher::dispatch_operator_prompt_to_route;
use fl_wire::identity::{
    RouteEntry, RouteTable, VendorRoute, default_routes_path, legacy_routes_path,
};
use serde::{Deserialize, Serialize};

use crate::PromptRoute;
use crate::api::{
    canonical_reforge_prompt, reforge_role_label, route_identity, synthesize_decommission_prompt,
};
use crate::discovery::matches_native_id;

/// Roles `spin-up` accepts (the FerroDeck role list).
pub const SPIN_UP_ROLES: [&str; 5] = [
    "lead",
    "assistant",
    "ui-developer",
    "strategist",
    "lab-manager",
];
/// Vendors `spin-up` accepts; the first segment of a hosted `session_id`.
pub const SPIN_UP_VENDORS: [&str; 5] = ["claude", "antigravity", "codex", "grok", "muse"];
/// Node a session lands on when the request names none.
pub const DEFAULT_NODE_ID: &str = "ai-lab-0";

/// `session_id` prefix of every hosted-session runtime entry.
const HOSTED_SLUG_PREFIX: &str = "hosted-session-";
/// Longest persona that still fits `hosted-session-<vendor>-<persona>` in the 64-char state slug.
const MAX_PERSONA_LEN: usize = 36;
const MAX_FIELD_LEN: usize = 128;

pub const STATUS_RUNNING: &str = "running";
pub const STATUS_DECOMMISSIONING: &str = "decommissioning";
pub const STATUS_DECOMMISSIONED: &str = "decommissioned";

/// Failure of a lifecycle operation, with the HTTP status the hub reports for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LifecycleError {
    /// The request is malformed (400).
    Invalid(String),
    /// No such session or agent (404).
    NotFound(String),
    /// The caller's authority does not cover the request (403).
    Forbidden(String),
    /// The request conflicts with registry state (409).
    Conflict(String),
    /// The store failed (500).
    Store(String),
}

impl LifecycleError {
    pub fn status(&self) -> u16 {
        match self {
            Self::Invalid(_) => 400,
            Self::NotFound(_) => 404,
            Self::Forbidden(_) => 403,
            Self::Conflict(_) => 409,
            Self::Store(_) => 500,
        }
    }
}

impl std::fmt::Display for LifecycleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Invalid(m)
            | Self::NotFound(m)
            | Self::Forbidden(m)
            | Self::Conflict(m)
            | Self::Store(m) => f.write_str(m),
        }
    }
}

impl std::error::Error for LifecycleError {}

impl From<StoreError> for LifecycleError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::LeadTaken { .. } | StoreError::AgentCollision { .. } => {
                Self::Conflict(e.to_string())
            }
            other => Self::Store(other.to_string()),
        }
    }
}

/// Where lifecycle side effects go. `spawn_runtime` gates every real `tmux` call.
#[derive(Debug, Clone, Copy)]
pub struct LifecycleEnv<'a> {
    /// An isolated standalone home. Writers to its private routes.json must hold
    /// routes.json.deck-lock across load and atomic save. Use None for shared Wire.
    pub home_override: Option<&'a Path>,
    pub spawn_runtime: bool,
}

impl<'a> LifecycleEnv<'a> {
    /// Real `tmux` calls are off under `cfg(test)` and when `FL_TEST_SPINUP_NO_SPAWN=1`.
    pub fn new(home_override: Option<&'a Path>) -> Self {
        let disabled =
            cfg!(test) || std::env::var("FL_TEST_SPINUP_NO_SPAWN").is_ok_and(|v| v.trim() == "1");
        Self {
            home_override,
            spawn_runtime: !disabled,
        }
    }
}

/// `POST /api/v1/sessions/spin-up` body; the field names are the FerroDeck contract.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
pub struct SpinUpRequest {
    #[serde(default)]
    pub persona: String,
    #[serde(default)]
    pub project: String,
    #[serde(default)]
    pub role: String,
    #[serde(default)]
    pub vendor: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub node_id: Option<String>,
    #[serde(default)]
    pub hosted: Option<bool>,
    #[serde(default)]
    pub cwd: Option<String>,
}

/// `SpinUpRequest` after validation and defaulting.
#[derive(Debug, Clone, PartialEq, Eq)]
struct ValidSpinUp {
    persona: String,
    project: String,
    role: String,
    vendor: String,
    model: Option<String>,
    node_id: String,
    hosted: bool,
    cwd: Option<String>,
}

fn trimmed_opt(raw: &Option<String>) -> Option<String> {
    raw.as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
}

fn invalid_field(name: &str, why: &str) -> LifecycleError {
    LifecycleError::Invalid(format!("{name} {why}"))
}

/// Single-line free text no longer than `MAX_FIELD_LEN`.
fn check_text(name: &str, value: &str) -> Result<(), LifecycleError> {
    if value.chars().count() > MAX_FIELD_LEN || value.chars().any(char::is_control) {
        return Err(invalid_field(
            name,
            "must be single-line text of at most 128 characters",
        ));
    }
    Ok(())
}

impl SpinUpRequest {
    /// Reject unsupported launch options from integrated clients without adding a
    /// field to the public request constructed by the standalone CLI.
    pub(crate) fn from_http(req: &crate::HttpRequest) -> Result<Self, String> {
        #[derive(Deserialize)]
        struct Body {
            #[serde(flatten)]
            request: SpinUpRequest,
            thinking_level: Option<String>,
        }
        let body: Body = req.json()?;
        if trimmed_opt(&body.thinking_level).is_some() {
            return Err("thinking_level is not supported by standalone spin-up".into());
        }
        Ok(body.request)
    }

    fn validate(&self) -> Result<ValidSpinUp, LifecycleError> {
        let persona = self.persona.trim().to_string();
        let slug_ok = persona
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if persona.is_empty()
            || persona.len() > MAX_PERSONA_LEN
            || !persona.as_bytes()[0].is_ascii_lowercase()
            || !slug_ok
        {
            return Err(invalid_field(
                "persona",
                "must be a lowercase slug (a-z, 0-9, '-'; starts with a letter; at most 36 characters)",
            ));
        }
        if fl_wire::dispatcher::is_owner_sender(&persona) {
            return Err(invalid_field(
                "persona",
                "must not be the owner's name (`owner`, `lmcfarlin`)",
            ));
        }
        let project = self.project.trim().to_string();
        if project.is_empty() {
            return Err(invalid_field("project", "must not be empty"));
        }
        validate_slug(&project)
            .map_err(|_| invalid_field("project", "must be a valid area slug"))?;
        let role = self.role.trim().to_ascii_lowercase();
        if !SPIN_UP_ROLES.contains(&role.as_str()) {
            return Err(LifecycleError::Invalid(format!(
                "role must be one of: {}",
                SPIN_UP_ROLES.join(", ")
            )));
        }
        let vendor = self.vendor.trim().to_ascii_lowercase();
        if !SPIN_UP_VENDORS.contains(&vendor.as_str()) {
            return Err(LifecycleError::Invalid(format!(
                "vendor must be one of: {}",
                SPIN_UP_VENDORS.join(", ")
            )));
        }
        let model = trimmed_opt(&self.model);
        if let Some(model) = &model {
            check_text("model", model)?;
        }
        let node_id = trimmed_opt(&self.node_id).unwrap_or_else(|| DEFAULT_NODE_ID.to_string());
        if !node_id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
            || node_id.len() > 64
        {
            return Err(invalid_field(
                "node_id",
                "must be at most 64 characters of letters, digits, '-', '_' or '.'",
            ));
        }
        let cwd = trimmed_opt(&self.cwd);
        if let Some(cwd) = &cwd {
            check_text("cwd", cwd)?;
        }
        Ok(ValidSpinUp {
            persona,
            project,
            role,
            vendor,
            model,
            node_id,
            hosted: self.hosted.unwrap_or(true),
            cwd,
        })
    }
}

/// `POST /api/v1/sessions/spin-up` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpinUpResponse {
    pub session_id: String,
    pub persona: String,
    pub project: String,
    pub role: String,
    pub vendor: String,
    pub model: Option<String>,
    pub node_id: String,
    pub hosted: bool,
    pub status: String,
    pub tmux_target: Option<String>,
    pub hydration_dispatched: bool,
    pub prompt: Option<String>,
}

/// Durable record of a hosted session, one `hosted-session-*` workspace runtime entry each.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostedSessionRecord {
    pub session_id: String,
    pub persona: String,
    pub project: String,
    pub role: String,
    pub vendor: String,
    pub model: Option<String>,
    pub node_id: String,
    pub hosted: bool,
    /// `running`, `decommissioning`, or `decommissioned`.
    pub status: String,
    pub restart_policy: String,
    pub restart_count: u32,
    pub tmux_target: Option<String>,
    pub cwd: Option<String>,
    pub hydration_dispatched: bool,
    /// Whether this lifecycle created the tmux session; only then does teardown kill it.
    #[serde(default)]
    pub runtime_spawned: bool,
    pub created_at_ms: u64,
    pub updated_at_ms: u64,
    pub decommission_prepared_at_ms: Option<u64>,
    // Older records have no run evidence. Upgrade them on the first lifecycle
    // transition, never by guessing from the audit timestamps.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    run: Option<SessionRun>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct SessionRun {
    id: String,
    native_id: Option<String>,
    preparation: Option<Preparation>,
    runtime_stopped: Option<bool>,
}

impl SessionRun {
    fn new() -> Self {
        Self {
            id: uuid::Uuid::now_v7().to_string(),
            native_id: None,
            preparation: None,
            runtime_stopped: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Preparation {
    id: String,
    // Never copy a route's credentials into hosted-session state.
    registration: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pane: Option<String>,
}

impl Preparation {
    pub(crate) fn matches(&self, route: &PromptRoute) -> Result<bool, LifecycleError> {
        Ok(self.pane == route.pane && self.registration.as_ref() == Some(&registration(route)?))
    }
}

fn registration(route: &VendorRoute) -> Result<String, LifecycleError> {
    serde_json::to_string(route)
        .map(|json| crate::sha256_hex(&json))
        .map_err(|e| LifecycleError::Store(e.to_string()))
}

/// Slug of the runtime entry for `session_id` (`:` is not a slug character).
pub fn hosted_session_slug(session_id: &str) -> String {
    format!("{HOSTED_SLUG_PREFIX}{}", session_id.replace(':', "-"))
}

// An opaque native ID can have the same slug as a qualified hosted ID.
// Check the actual slot before any lifecycle effect, including route removal.
fn check_session_slot<S: StateStore>(store: &S, id: &str) -> Result<(), LifecycleError> {
    if let Some(entry) = store.get_state_by_key(
        &StateScope::Workspace,
        StateConcern::Runtime,
        &hosted_session_slug(id),
    )? && !matches!(entry.payload, StatePayload::Runtime(rt) if rt.value["session_id"].as_str() == Some(id))
    {
        return Err(LifecycleError::Conflict(
            "Hosted session storage key belongs to a different session.".into(),
        ));
    }
    Ok(())
}

pub fn persist_hosted_session<S: StateStore>(
    store: &S,
    record: &HostedSessionRecord,
    by: &str,
) -> Result<(), LifecycleError> {
    check_session_slot(store, &record.session_id)?;
    let value = serde_json::to_value(record).map_err(|e| LifecycleError::Store(e.to_string()))?;
    store.upsert_state(UpsertStateArgs {
        scope: StateScope::Workspace,
        slug: hosted_session_slug(&record.session_id),
        sensitivity: SensitivityPatch::Inherit,
        payload: StatePayload::Runtime(RuntimeEntry {
            value,
            merge_mode: MergeMode::LastWriter,
        }),
        at: stamp::now(),
        by: by.to_string(),
    })?;
    Ok(())
}

/// Every hosted-session record, sorted by `session_id`. Entries that do not decode are skipped.
pub fn list_hosted_sessions<S: StateStore>(
    store: &S,
) -> Result<Vec<HostedSessionRecord>, LifecycleError> {
    let entries = store.list_state(Some(&StateScope::Workspace), Some(StateConcern::Runtime))?;
    let mut records: Vec<HostedSessionRecord> = entries
        .into_iter()
        .filter(|e| e.slug.starts_with(HOSTED_SLUG_PREFIX))
        .filter_map(|e| match e.payload {
            StatePayload::Runtime(rt) => serde_json::from_value(rt.value).ok(),
            _ => None,
        })
        .collect();
    records.sort_by(|a, b| a.session_id.cmp(&b.session_id));
    Ok(records)
}

/// Vendor and persona of a `vendor:persona` session id, when the vendor is a known one.
pub(crate) fn split_vendor_id(id: &str) -> Option<(String, &str)> {
    let (vendor, persona) = id.trim().split_once(':')?;
    let vendor = vendor.to_ascii_lowercase();
    SPIN_UP_VENDORS
        .contains(&vendor.as_str())
        .then_some((vendor, persona))
}

/// Whether `key` names `record`'s persona. A `vendor:persona` key only matches that vendor's
/// record, so `codex:ada` never reaches `claude:ada`; any other key is a bare persona.
fn persona_key_matches(record: &HostedSessionRecord, key: &str) -> bool {
    match split_vendor_id(key) {
        Some((vendor, persona)) => {
            record.vendor == vendor && record.persona.eq_ignore_ascii_case(persona)
        }
        None => record.persona.eq_ignore_ascii_case(key.trim()),
    }
}

/// The record whose `session_id` or `persona` is one of `keys`. An exact `session_id` match wins;
/// the persona fallback applies only when no record matches exactly.
pub fn find_hosted_session<S: StateStore>(
    store: &S,
    keys: &[&str],
) -> Result<Option<HostedSessionRecord>, LifecycleError> {
    let records = list_hosted_sessions(store)?;
    Ok(hosted_match(&records, keys).cloned())
}

fn hosted_match<'a>(
    records: &'a [HostedSessionRecord],
    keys: &[&str],
) -> Option<&'a HostedSessionRecord> {
    let exact = records
        .iter()
        .find(|r| keys.iter().any(|k| r.session_id == k.trim()));
    // A live record wins over a decommissioned one of the same persona (another vendor's),
    // which sorts first only by chance.
    let by_persona = || {
        let mut matches = records
            .iter()
            .filter(|r| keys.iter().any(|k| persona_key_matches(r, k)));
        let first = matches.next();
        first
            .filter(|r| is_live_hosted(r))
            .or_else(|| matches.find(|r| is_live_hosted(r)))
            .or(first)
    };
    exact.or_else(by_persona)
}

impl HostedSessionRecord {
    // A spin-up can precede discovery. An adopted native record already has an owner,
    // even when it predates the explicit run metadata.
    pub(crate) fn model_native_id(&self) -> Option<&str> {
        self.run
            .as_ref()
            .and_then(|run| run.native_id.as_deref())
            .or_else(|| {
                (self.session_id != format!("{}:{}", self.vendor, self.persona))
                    .then_some(self.session_id.as_str())
            })
    }

    pub(crate) fn same_model_run(&self, other: &Self, route: Option<&VendorRoute>) -> bool {
        // Preparation can pin a specific registration in addition to the native ID.
        if let Some(prepared) = self.run.as_ref().and_then(|run| run.preparation.as_ref())
            && route.map(registration).transpose().as_ref() != Ok(&prepared.registration)
        {
            return false;
        }
        self.session_id == other.session_id
            && self.persona == other.persona
            && self.vendor == other.vendor
            && self.status == other.status
            && self.run == other.run
            && (self.run.is_some() || self == other)
    }
}

/// Model changes cannot follow a persona to an older adoption or choose a vendor by order.
pub(crate) fn model_record(
    records: Vec<HostedSessionRecord>,
    requested: &str,
    discovered: Option<&crate::DiscoveredSessionSummary>,
) -> Result<Option<HostedSessionRecord>, LifecycleError> {
    if discovered.is_none()
        && let Some(exact) = records.iter().find(|r| r.session_id == requested)
    {
        return Ok(is_live_hosted(exact).then(|| exact.clone()));
    }
    let mut matches = records.into_iter().filter(is_live_hosted).filter(|record| {
        if let Some(session) = discovered {
            session.persona.as_ref() == Some(&record.persona)
                && session.adapter == record.vendor
                && record.model_native_id().is_none_or(|id| id == session.id)
        } else {
            persona_key_matches(record, requested)
        }
    });
    let first = matches.next();
    if matches.next().is_some() {
        return Err(LifecycleError::Conflict("Ambiguous hosted session.".into()));
    }
    Ok(first)
}

/// Record `model` on the hosted-session record that `keys` name (same lookup as
/// [`find_hosted_session`]), so the record and a later restart agree with an operator's model
/// switch. Returns the updated record, or `None` when no record matches.
pub fn set_hosted_session_model<S: StateStore>(
    store: &S,
    keys: &[&str],
    model: &str,
    by: &str,
) -> Result<Option<HostedSessionRecord>, LifecycleError> {
    let Some(record) = find_hosted_session(store, keys)? else {
        return Ok(None);
    };
    write_model_record(store, record, model, by).map(Some)
}

pub(crate) fn write_model_record<S: StateStore>(
    store: &S,
    mut record: HostedSessionRecord,
    model: &str,
    by: &str,
) -> Result<HostedSessionRecord, LifecycleError> {
    record.model = Some(model.to_string());
    record.updated_at_ms = now_ms();
    persist_hosted_session(store, &record, by)?;
    Ok(record)
}

fn now_ms() -> u64 {
    stamp::now().unix_millis()
}

fn capitalize(persona: &str) -> String {
    let mut chars = persona.chars();
    match chars.next() {
        Some(first) => first.to_ascii_uppercase().to_string() + chars.as_str(),
        None => String::new(),
    }
}

/// `AgentRole` for a spin-up role string; `ui-developer` and `strategist` are custom roles.
fn agent_role_from_label(label: &str) -> AgentRole {
    match label.trim().to_ascii_lowercase().as_str() {
        "lead" => AgentRole::Lead,
        "assistant" => AgentRole::Assistant,
        "lab-manager" | "lab_manager" => AgentRole::LabManager,
        other => match other.strip_prefix("custom:").unwrap_or(other) {
            slug if validate_slug(slug).is_ok() => AgentRole::Custom(slug.to_string()),
            _ => AgentRole::Assistant,
        },
    }
}

/// Inverse of [`agent_role_from_label`], in the spin-up spelling.
fn role_label_of(role: &AgentRole) -> String {
    match role {
        AgentRole::LabManager => "lab-manager".to_string(),
        other => reforge_role_label(other),
    }
}

fn prompt_for(display: &str, project: &str, role: &str) -> String {
    canonical_reforge_prompt(
        display,
        project,
        &reforge_role_label(&agent_role_from_label(role)),
    )
}

/// Register or revive `persona` as an Active agent, creating its coverage area.
fn register_spun_up_agent<S: AgentRegistry>(
    store: &S,
    v: &ValidSpinUp,
    by: &str,
) -> Result<AgentRecord, LifecycleError> {
    let role = agent_role_from_label(&v.role);
    let project_key = validate_slug(&v.project)
        .map_err(|_| invalid_field("project", "must be a valid area slug"))?;
    if role == AgentRole::Lead
        && let Some(lead) = store
            .list_agents(Some(&project_key), false)?
            .into_iter()
            .find(|a| a.role == AgentRole::Lead && a.name_key != v.persona)
    {
        // `replace` would silently retire the sitting Lead; make the caller decide.
        return Err(LifecycleError::Conflict(format!(
            "project `{project_key}` already has an active Lead: {}",
            lead.display_name
        )));
    }
    // An existing agent keeps its email and extra areas. Only a retired agent, or an active one
    // with the same project and role (a repeat spin-up), may be registered over: otherwise a
    // spin-up under a resident's persona would re-home or de-role that resident.
    let (email, extra_areas, replace) = match store.agent_by_name(&v.persona)? {
        None => (None, Vec::new(), false),
        Some(agent) => {
            if agent.status == AgentStatus::Active
                && (agent.project != project_key || agent.role != role)
            {
                return Err(LifecycleError::Conflict(format!(
                    "agent `{}` is already active in project `{}` as {}",
                    v.persona,
                    agent.project,
                    role_label_of(&agent.role)
                )));
            }
            (Some(agent.email), agent.extra_areas, true)
        }
    };
    Ok(store.register_agent(RegisterAgentArgs {
        display_name: capitalize(&v.persona),
        email,
        project: project_key,
        role,
        extra_areas,
        create_area: true,
        replace,
        at: stamp::now(),
        by: by.to_string(),
    })?)
}

/// Longest a `tmux` call may run. Lifecycle calls run while the caller holds the store guard, so
/// a wedged tmux server must not hold it for good.
const TMUX_TIMEOUT: Duration = Duration::from_secs(10);

fn tmux_ok(args: &[&str]) -> bool {
    let mut cmd = Command::new("tmux");
    cmd.args(args);
    command_succeeds_within(&mut cmd, TMUX_TIMEOUT)
}

/// Run `cmd` with no stdio. `true` only when it exits 0 within `timeout`; a command still
/// running at the deadline is killed and reaped.
fn command_succeeds_within(cmd: &mut Command, timeout: Duration) -> bool {
    let Ok(mut child) = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
    else {
        return false;
    };
    let deadline = Instant::now() + timeout;
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return status.success(),
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(10)),
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                return false;
            }
        }
    }
}

/// Best-effort detached `tmux` session. `false` when tmux is absent or the session exists.
fn spawn_tmux_runtime(session: &str, window: &str, cwd: Option<&str>) -> bool {
    let mut args = vec!["new-session", "-d", "-s", session, "-n", window];
    if let Some(dir) = cwd.filter(|d| Path::new(d).is_dir()) {
        args.extend(["-c", dir]);
    }
    tmux_ok(&args)
}

/// Kill a `tmux` session this lifecycle created; `true` when it is gone afterwards.
fn kill_tmux_runtime(session: &str) -> bool {
    let target = format!("={session}");
    tmux_ok(&["kill-session", "-t", &target]) || !tmux_ok(&["has-session", "-t", &target])
}

/// Discovery can run while another process publishes a replacement. Only return
/// a route if its saved registration stayed unchanged throughout this scan.
fn discover_route(
    home_override: Option<&Path>,
    persona: Option<&str>,
    session_id: &str,
    exact: bool,
) -> Option<VendorRoute> {
    let path = home_override.map(|home| home.join(".cache/agent-bus/routes.json"));
    let load = || RouteTable::load(path.as_deref());
    let before = load();
    let mut routes = before.clone();
    routes.discover_routes(home_override, stamp::now());
    let (key, entry) = if let Some(name) = persona {
        let name = fl_wire::identity::normalize_persona(name)?;
        routes.entries.get_key_value(&name)?
    } else {
        let mut matches = routes
            .entries
            .iter()
            .filter(|(key, entry)| serves_session(&entry.route, key, session_id));
        let (key, entry) = matches.next()?;
        if matches.next().is_some()
            || before.entries.values().any(|old| {
                old.persona != entry.persona && serves_session(&old.route, &old.persona, session_id)
            })
        {
            return None;
        }
        (key, entry)
    };
    if key != &entry.persona {
        return None;
    }
    if exact {
        if !serves_session(&entry.route, &entry.persona, session_id) {
            return None;
        }
        // Standalone Wire has no generation field. A process, pane or
        // endpoint change is a replacement even when the native ID recurs.
        if let Some(prior) = before.get(&entry.persona)
            && serves_session(&prior.route, &prior.persona, session_id)
            && !same_registration(&prior.route, &entry.route)
        {
            return None;
        }
    }
    let current = load();
    match (before.get(&entry.persona), current.get(&entry.persona)) {
        (None, None) => {}
        (Some(old), Some(now)) if old.persona == now.persona && old.route == now.route => {}
        _ => return None,
    }
    Some(entry.route.clone())
}

pub(crate) fn same_registration(saved: &VendorRoute, found: &VendorRoute) -> bool {
    let mut expected = saved.clone();
    // Discovery supplies the missing CLI path for older Antigravity rows.
    if let (
        VendorRoute::Agy { agentapi_exe, .. },
        VendorRoute::Agy {
            agentapi_exe: exe, ..
        },
    ) = (&mut expected, found)
        && agentapi_exe.is_none()
    {
        agentapi_exe.clone_from(exe);
    }
    expected == *found
}

fn serves_session(route: &VendorRoute, persona: &str, requested: &str) -> bool {
    let id = requested.trim();
    !id.is_empty()
        && (matches_native_id(route, id)
            || crate::discovery::route_session_id(persona, route) == id)
}

/// An operator action addresses the resolved session, even when a persona was supplied.
pub(crate) fn find_route(
    home_override: Option<&Path>,
    persona: Option<&str>,
    fallback_session_id: &str,
) -> Option<VendorRoute> {
    discover_route(home_override, persona, fallback_session_id, true)
}

/// Best-effort delivery of `prompt` to a live route for the session; `true` when delivered.
fn deliver_prompt(
    env: &LifecycleEnv<'_>,
    persona: &str,
    session_id: &str,
    by: &str,
    prompt: &str,
) -> bool {
    // Startup hydration addresses the newly provisioned persona. Its hosted ID
    // is not a native transcript ID.
    discover_route(env.home_override, Some(persona), session_id, false)
        .is_some_and(|route| send_prompt(&route, by, prompt))
}

fn send_prompt(route: &VendorRoute, by: &str, prompt: &str) -> bool {
    #[cfg(test)]
    if let Some(send) = crate::api::NEXT_PROMPT_TRANSPORT.with(|next| next.take()) {
        return send().is_ok();
    }
    dispatch_operator_prompt_to_route(route, by, prompt).is_ok()
}

/// Keep Wire's two source tables separate until after pinning. The merge
/// selects one registration and passive discovery can refresh its timestamp.
pub(crate) struct RouteFiles {
    sources: Vec<(PathBuf, RouteTable)>,
    private_home: Option<PathBuf>,
}

impl RouteFiles {
    pub(crate) fn load(home: Option<&Path>) -> Self {
        let paths = match home {
            Some(home) => vec![home.join(".cache/agent-bus/routes.json")],
            None => std::iter::once(default_routes_path())
                .chain(legacy_routes_path().filter(|_| {
                    std::env::var("FL_WIRE_DISABLE_HOST_DISCOVERY").as_deref() != Ok("1")
                }))
                .collect(),
        };
        // A private home is the compatibility boundary, not the existence
        // of a lock file. Never opt the real Wire home into our protocol.
        let standalone = home.is_some_and(|home| {
            let path = &paths[0];
            let shared = legacy_routes_path();
            shared.as_ref() != Some(path)
                && !path.is_symlink()
                && !home.join(".cache").is_symlink()
                && !home.join(".cache/agent-bus").is_symlink()
                && fs::canonicalize(home)
                    .is_ok_and(|dir| shared != Some(dir.join(".cache/agent-bus/routes.json")))
        });
        Self::from_paths(paths, home.filter(|_| standalone).map(Path::to_owned))
    }

    fn from_paths(paths: Vec<PathBuf>, private_home: Option<PathBuf>) -> Self {
        let sources = paths
            .into_iter()
            .map(|path| {
                let table = RouteTable::load(Some(&path));
                (path, table)
            })
            .collect();
        Self {
            sources,
            private_home,
        }
    }

    pub(crate) fn merged(&self) -> RouteTable {
        let mut routes = RouteTable::default();
        for (_, table) in &self.sources {
            routes.merge_newer(table.clone());
        }
        routes
    }

    pub(crate) fn pin<'a>(
        &'a self,
        target: &'a SessionTarget,
        routes: &RouteTable,
    ) -> TeardownTarget<'a> {
        TeardownTarget {
            target,
            files: self,
            selected: routes
                .get(&target.persona)
                .map(|entry| PromptRoute::capture(&entry.route)),
        }
    }
}

pub(crate) struct TeardownTarget<'a> {
    target: &'a SessionTarget,
    files: &'a RouteFiles,
    pub(crate) selected: Option<PromptRoute>,
}

#[cfg(test)]
thread_local! {
    pub(crate) static BEFORE_ROUTE_WRITE: std::cell::RefCell<Option<Box<dyn FnOnce()>>> =
        const { std::cell::RefCell::new(None) };
}

fn registration_changed() -> LifecycleError {
    LifecycleError::Conflict(
        "Session registration or lifecycle changed. Refresh before retrying.".into(),
    )
}

// Discovery deduplicates native IDs for display. Lifecycle effects require
// one unique registration, including after reloading the private table.
fn checked_registration<'a>(
    routes: &'a RouteTable,
    persona: &str,
) -> Result<Option<&'a VendorRoute>, LifecycleError> {
    let Some(entry) = routes.get(persona) else {
        return Ok(None);
    };
    if !entry.persona.eq_ignore_ascii_case(persona) {
        return Err(registration_changed());
    }
    if let Some((_, native)) = route_identity(&entry.route)
        && (native.trim().is_empty()
            || routes
                .entries
                .values()
                .filter(|other| route_identity(&other.route).is_some_and(|(_, id)| id == native))
                .count()
                != 1)
    {
        return Err(LifecycleError::Conflict(
            "Ambiguous native session registration.".into(),
        ));
    }
    Ok(Some(&entry.route))
}

/// Lock a stable sibling, since Wire publishes routes.json by rename.
fn lock_standalone_routes(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(path.with_extension("json.deck-lock"))?;
    // A just-finished publisher can still hold the lock briefly. Bound the
    // wait because teardown runs under the store guard.
    let deadline = Instant::now() + Duration::from_millis(100);
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(file),
            Err(fs::TryLockError::WouldBlock) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(e) => return Err(e.into()),
        }
    }
}

// Wire reads a wrapped table, a flat RouteEntry map or a legacy agent-bus
// object. Edit only the selected member, retaining even unknown JSON values.
type RawRoutes = BTreeMap<String, Box<serde_json::value::RawValue>>;

struct PrivateRoutes {
    table: RouteTable,
    document: RawRoutes,
    wrapped: bool,
}

fn read_standalone_routes(path: &Path) -> io::Result<PrivateRoutes> {
    let raw = match fs::read(path) {
        Err(e) if e.kind() == io::ErrorKind::NotFound => b"{}".to_vec(),
        result => result?,
    };
    let document = serde_json::from_slice(&raw)?;
    let (table, wrapped) = if let Ok(table) = serde_json::from_slice::<RouteTable>(&raw) {
        (table, true)
    } else if let Ok(entries) = serde_json::from_slice::<BTreeMap<String, RouteEntry>>(&raw) {
        (RouteTable { entries }, false)
    } else {
        // Use Wire's legacy parser. It also returns an empty table for
        // unrecognized files, which must never authorize cleanup.
        let table = RouteTable::load(Some(path));
        if table.entries.is_empty() {
            return Err(io::Error::other("Unrecognized standalone route table"));
        }
        (table, false)
    };
    Ok(PrivateRoutes {
        table,
        document,
        wrapped,
    })
}

impl PrivateRoutes {
    fn remove(&mut self, persona: &str) -> io::Result<()> {
        let remove_key = |entries: &mut RawRoutes| {
            let mut keys = entries.keys().filter(|key| {
                fl_wire::identity::normalize_persona(key).as_deref() == Some(persona)
            });
            let Some(key) = keys.next().cloned().filter(|_| keys.next().is_none()) else {
                return Err(io::Error::other("Missing or ambiguous route key"));
            };
            entries.remove(&key);
            Ok(())
        };
        if self.wrapped {
            let mut entries = serde_json::from_str(self.document["entries"].get())?;
            remove_key(&mut entries)?;
            self.document
                .insert("entries".into(), serde_json::value::to_raw_value(&entries)?);
        } else {
            remove_key(&mut self.document)?;
        }
        self.table.entries.remove(persona);
        Ok(())
    }

    fn publish(&self, path: &Path) -> io::Result<()> {
        // Keep Wire's private permissions and atomic replacement. Verify its
        // reader still sees exactly the surviving registrations before rename.
        let mut tmp = tempfile::NamedTempFile::new_in(path.parent().unwrap())?;
        serde_json::to_writer(&mut tmp, &self.document)?;
        tmp.as_file().sync_all()?;
        if RouteTable::load(Some(tmp.path())).entries != self.table.entries {
            return Err(io::Error::other("Ambiguous route table after removal"));
        }
        tmp.persist(path)?;
        Ok(())
    }
}

#[derive(Debug)]
struct RouteRemoval {
    keep_agent: bool,
    // Effective registrations left under the standalone publication lock.
    remaining: Option<RouteTable>,
    _guard: Option<File>,
}

impl TeardownTarget<'_> {
    fn remove_routes(&self, shared: bool) -> Result<RouteRemoval, LifecycleError> {
        let persona = &self.target.persona;
        let owns = |entry: &RouteEntry| self.target.owns_route(&entry.route, shared);
        let mut registered = false;
        let mut needs_removal = self
            .selected
            .as_deref()
            .is_some_and(|route| self.target.owns_route(route, shared));
        for (path, table) in &self.files.sources {
            // Compare with this file's own original registration, including
            // absence. Discovery may have selected a different file entirely.
            if RouteTable::load(Some(path)).get(persona) != table.get(persona) {
                return Err(registration_changed());
            }
            if let Some(entry) = table.get(persona) {
                registered = true;
                needs_removal |= owns(entry);
            }
        }
        // Wire af85c42's daemon and CLI have no conditional unregister.
        // A local lock cannot fence a shared table's publishers.
        let keep_agent = shared || registered || self.selected.is_some();
        let Some(home) = &self.files.private_home else {
            if needs_removal {
                return Err(LifecycleError::Conflict(format!(
                    "Cannot safely unregister `{persona}` from shared Wire routes. Stop the session and unregister its route in Wire, then retry teardown."
                )));
            }
            return Ok(RouteRemoval {
                keep_agent,
                remaining: None,
                _guard: None,
            });
        };
        #[cfg(test)]
        if let Some(replace) = BEFORE_ROUTE_WRITE.with(|slot| slot.take()) {
            replace();
        }
        let (path, original) = &self.files.sources[0];
        let guard = lock_standalone_routes(path).map_err(|e| {
            LifecycleError::Conflict(format!("Cannot lock standalone route table: {e}"))
        })?;
        let mut latest = read_standalone_routes(path).map_err(|e| {
            LifecycleError::Conflict(format!("Cannot read standalone route table: {e}"))
        })?;
        if latest.table.get(persona) != original.get(persona) {
            return Err(registration_changed());
        }
        // Recompute both the current view and what Wire would discover
        // without this registration while holding the publication lock.
        let mut effective = latest.table.clone();
        effective.discover_routes(Some(home), stamp::now());
        if checked_registration(&effective, persona)? != self.selected.as_deref() {
            return Err(registration_changed());
        }
        if !needs_removal {
            return Ok(RouteRemoval {
                keep_agent,
                remaining: Some(effective),
                _guard: Some(guard),
            });
        }
        let (Some(saved), Some(selected)) = (original.get(persona), &self.selected) else {
            return Err(registration_changed());
        };
        if saved.persona != *persona || saved.route != **selected {
            return Err(registration_changed());
        }
        latest
            .remove(persona)
            .map_err(|e| LifecycleError::Conflict(e.to_string()))?;
        let mut remaining = latest.table.clone();
        remaining.discover_routes(Some(home), stamp::now());
        let passive = remaining.get(persona);
        if passive.is_some_and(owns) {
            return Err(LifecycleError::Conflict(format!(
                "Passive discovery would restore `{persona}`. Stop advertising the session in the vendor's session index, then retry teardown."
            )));
        }
        if !selected.pane_unchanged() {
            return Err(registration_changed());
        }
        latest
            .publish(path)
            .map_err(|e| LifecycleError::Store(e.to_string()))?;
        Ok(RouteRemoval {
            keep_agent: shared || passive.is_some(),
            remaining: Some(remaining),
            _guard: Some(guard),
        })
    }
}

/// Spin up a session: register the agent, persist its record, open its tmux runtime, hydrate it.
///
/// The record is written before tmux starts, so a runtime this call opens always has a record
/// that teardown can find; the record is then updated with what actually started.
///
/// `caller` gates hosting an unmanaged agent: an Active agent with no LIVE hosted record for this
/// session (none, or a decommissioned one left from an earlier teardown) becomes hosted by the
/// spin-up, after which a peer's teardown would be allowed, so only the owner may do it. A peer
/// may still spin up a new or retired persona, or re-spin a session whose hosted record is live.
pub fn spin_up<S: AgentRegistry + StateStore>(
    store: &S,
    env: &LifecycleEnv<'_>,
    req: &SpinUpRequest,
    by: &str,
    caller: Caller,
) -> Result<SpinUpResponse, LifecycleError> {
    let v = req.validate()?;
    let session_id = format!("{}:{}", v.vendor, v.persona);
    // The unfiltered record carries `created_at_ms`, `restart_count` and `runtime_spawned` over;
    // the gate below looks only at whether it is LIVE.
    let previous =
        find_hosted_session(store, &[&session_id])?.filter(|r| r.session_id == session_id);
    // Order: this gate runs first, before the Lead and project/role Conflict checks in
    // `register_spun_up_agent`, because a refusal here reveals nothing about the agent's
    // project or role. It sits before every side effect.
    require_owner_for_unmanaged(
        store,
        caller,
        &v.persona,
        previous.as_ref(),
        OwnerGate::SpinUp,
    )?;
    check_session_slot(store, &session_id)?;
    register_spun_up_agent(store, &v, by)?;

    let display = capitalize(&v.persona);
    let tmux_target = format!("{display}:{}", v.vendor);
    let prompt = prompt_for(&display, &v.project, &v.role);

    // Even an immediate re-spin must be distinguishable from an old
    // SessionTarget. created_at_ms carries across runs for the audit history.
    let now = now_ms().max(
        previous
            .as_ref()
            .map_or(0, |r| r.updated_at_ms.saturating_add(1)),
    );
    let mut record = HostedSessionRecord {
        session_id: session_id.clone(),
        persona: v.persona.clone(),
        project: v.project.clone(),
        role: v.role.clone(),
        vendor: v.vendor.clone(),
        model: v.model.clone(),
        node_id: v.node_id.clone(),
        hosted: v.hosted,
        status: STATUS_RUNNING.to_string(),
        restart_policy: "on-failure".to_string(),
        restart_count: previous.as_ref().map_or(0, |r| r.restart_count),
        tmux_target: Some(tmux_target.clone()),
        cwd: v.cwd.clone(),
        hydration_dispatched: false,
        // A decommissioned record's runtime is gone; the tmux session now under the name, if any,
        // is someone else's and a later teardown must not kill it.
        runtime_spawned: previous
            .as_ref()
            .is_some_and(|r| r.runtime_spawned && is_live_hosted(r)),
        created_at_ms: previous.as_ref().map_or(now, |r| r.created_at_ms),
        updated_at_ms: now,
        decommission_prepared_at_ms: None,
        run: Some(SessionRun::new()),
    };
    persist_hosted_session(store, &record, by)?;

    let spawned =
        v.hosted && env.spawn_runtime && spawn_tmux_runtime(&display, &v.vendor, v.cwd.as_deref());
    let hydration_dispatched = deliver_prompt(env, &v.persona, &session_id, by, &prompt);
    record.runtime_spawned |= spawned;
    record.hydration_dispatched = hydration_dispatched;
    record.updated_at_ms = now.max(now_ms());
    if let Err(e) = persist_hosted_session(store, &record, by) {
        if spawned {
            // The record cannot learn about this runtime, so teardown could never stop it.
            kill_tmux_runtime(&display);
        }
        return Err(e);
    }

    Ok(SpinUpResponse {
        session_id,
        persona: v.persona,
        project: v.project,
        role: v.role,
        vendor: v.vendor,
        model: v.model,
        node_id: v.node_id,
        hosted: v.hosted,
        status: STATUS_RUNNING.to_string(),
        tmux_target: Some(tmux_target),
        hydration_dispatched,
        prompt: Some(prompt),
    })
}

/// Decommission phase named by the request body.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum DecommissionMode {
    Prepare,
    Teardown,
}

impl DecommissionMode {
    pub fn parse(raw: &str) -> Result<Self, LifecycleError> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "prepare" => Ok(Self::Prepare),
            "teardown" => Ok(Self::Teardown),
            _ => Err(LifecycleError::Invalid(
                "mode must be \"prepare\" or \"teardown\"".to_string(),
            )),
        }
    }
}

/// `POST /api/v1/sessions/:id/decommission` response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DecommissionResponse {
    pub session_id: String,
    pub persona: Option<String>,
    pub mode: DecommissionMode,
    pub status: String,
    pub handshake_dispatched: bool,
    pub unregistered: bool,
    pub runtime_stopped: bool,
    pub prompt: Option<String>,
}

/// A session a decommission acts on: its hosted record when one exists, else the caller's guess.
#[derive(Debug, Clone)]
pub struct SessionTarget {
    pub raw_id: String,
    pub session_id: String,
    pub persona: String,
    /// The caller's canonical id for the session, which can differ from `raw_id` and
    /// `session_id`; queues and routes may be keyed by it.
    pub discovered_id: String,
    pub hosted: Option<HostedSessionRecord>,
    // A direct caller can pass the very same resolved target to both
    // phases, including when there was no record before preparation.
    preparation_id: String,
}

impl SessionTarget {
    /// `discovered` is the caller's `(canonical id, persona)` for `raw_id`, when it has one.
    pub fn resolve<S: StateStore>(
        store: &S,
        raw_id: &str,
        discovered: Option<(String, Option<String>)>,
    ) -> Result<Self, LifecycleError> {
        let native = matches!(discovered, Some((_, Some(_)))) && split_vendor_id(raw_id).is_none();
        let target = Self::resolve_with_vendor(store, raw_id, discovered, None)?;
        // The public discovery tuple supplies no vendor. A persona alone
        // cannot link an opaque ID to a hosted sibling. Preserve prefixed
        // lookups, but require proof before acting on them in either phase.
        if native
            && target.needs_native_proof()
            && target.hosted.as_ref().is_some_and(|record| {
                vendor_of_session_id(&target.discovered_id) != Some(record.vendor.as_str())
            })
        {
            return Err(registration_changed());
        }
        Ok(target)
    }

    pub(crate) fn resolve_with_vendor<S: StateStore>(
        store: &S,
        raw_id: &str,
        discovered: Option<(String, Option<String>)>,
        vendor: Option<&str>,
    ) -> Result<Self, LifecycleError> {
        let raw = raw_id.trim();
        let (disc_id, disc_persona) = discovered.unwrap_or_else(|| (raw.to_string(), None));
        let known_persona = disc_persona.is_some();
        // `vendor:persona` ids name their persona even when no record exists.
        let derived = raw.rsplit(':').next().unwrap_or(raw).to_ascii_lowercase();
        let persona_guess = disc_persona
            .map(|p| p.rsplit(':').next().unwrap_or(&p).to_ascii_lowercase())
            .unwrap_or(derived);
        // A native registration identifies the vendor even when the requested
        // ID is bare. Never offer a bare key that can match a sibling vendor.
        let records = list_hosted_sessions(store)?;
        // After removal, discovery can reinterpret the old native ID as
        // somebody else's persona or vendor-prefixed alias.
        if raw != disc_id
            && records.iter().any(|r| {
                r.run.as_ref().and_then(|run| run.native_id.as_deref()) == Some(raw)
                    || (r.session_id == raw && split_vendor_id(raw).is_none())
            })
        {
            return Err(registration_changed());
        }
        let hosted = if let Some(vendor) = vendor {
            let qualified = format!("{vendor}:{persona_guess}");
            // An adopted record can predate vendor evidence. Its exact ID owns
            // its preparation metadata, but a reassignment must not overwrite it.
            let exact = records.iter().find(|r| r.session_id == disc_id);
            let selected = exact.or_else(|| records.iter().find(|r| r.session_id == qualified));
            if records.iter().any(|other| {
                is_live_hosted(other)
                    && other.persona == persona_guess
                    && other.vendor == vendor
                    && selected.is_none_or(|r| r.session_id != other.session_id)
            }) {
                return Err(registration_changed());
            }
            selected
        } else if split_vendor_id(raw).is_some() {
            hosted_match(&records, &[raw, &disc_id])
        } else {
            hosted_match(&records, &[raw, &disc_id, &persona_guess])
        };
        // A repeat by native ID must survive removal of the route. A
        // conflicting persona, qualified record or second run is ambiguous.
        let mut native = records
            .iter()
            .filter(|r| r.run.as_ref().and_then(|run| run.native_id.as_deref()) == Some(&disc_id));
        let pinned = native.next();
        if native.next().is_some()
            || hosted
                .zip(pinned)
                .is_some_and(|(a, b)| a.session_id != b.session_id)
        {
            return Err(registration_changed());
        }
        let hosted = hosted.or(pinned).cloned();
        if hosted.as_ref().is_some_and(|r| {
            (known_persona && r.persona != persona_guess)
                || vendor.is_some_and(|v| r.vendor != v && !inferred_vendor(r))
        }) {
            return Err(LifecycleError::Conflict(
                "Native session belongs to a different persona or vendor.".into(),
            ));
        }
        let preparation_id = uuid::Uuid::now_v7().to_string();
        Ok(match hosted {
            Some(rec) => Self {
                raw_id: raw.to_string(),
                session_id: rec.session_id.clone(),
                persona: rec.persona.clone(),
                discovered_id: if disc_id == raw
                    && split_vendor_id(raw).is_some()
                    && split_vendor_id(&rec.session_id).is_none()
                {
                    rec.session_id.clone()
                } else {
                    disc_id
                },
                hosted: Some(rec),
                preparation_id,
            },
            None => {
                // Reject a guess no agent can have, before anything looks it up or acts on it.
                if validate_slug(&persona_guess).is_err() {
                    return Err(LifecycleError::Invalid(format!(
                        "session id `{raw}` does not name a valid persona"
                    )));
                }
                Self {
                    raw_id: raw.to_string(),
                    session_id: disc_id.clone(),
                    persona: persona_guess,
                    discovered_id: disc_id,
                    hosted: None,
                    preparation_id,
                }
            }
        })
    }

    /// A hosted ID names one vendor. A native ID also has to match the
    /// registration. Webhooks carry only a persona, no native ID.
    pub(crate) fn matches_route(&self, route: &VendorRoute) -> bool {
        if matches!(route, VendorRoute::Webhook { .. }) {
            return true;
        }
        if let Some((vendor, _)) = split_vendor_id(&self.session_id) {
            if crate::session_actions::route_vendor(route) != vendor {
                return false;
            }
            if self.session_id == self.discovered_id {
                return true;
            }
        } else if self.session_id != self.discovered_id {
            return false;
        }
        route_identity(route).is_some_and(|(_, id)| !id.is_empty() && id == self.discovered_id)
    }

    /// Distinct ids that can key this session in a queue or route table.
    fn keys(&self) -> Vec<&str> {
        let mut keys: Vec<&str> = Vec::with_capacity(4);
        for key in [
            self.session_id.as_str(),
            self.raw_id.as_str(),
            self.discovered_id.as_str(),
            self.persona.as_str(),
        ] {
            if !keys.contains(&key) {
                keys.push(key);
            }
        }
        keys
    }

    fn needs_native_proof(&self) -> bool {
        self.discovered_id != self.session_id
            && self
                .hosted
                .as_ref()
                .and_then(|r| r.run.as_ref())
                .and_then(|run| run.native_id.as_ref())
                != Some(&self.discovered_id)
    }

    // The general hosted lookup may prefer the first live sibling. Both
    // phases need an explicit vendor or a registration proving the choice.
    fn ensure_unambiguous(
        &self,
        shared: bool,
        route: Option<&VendorRoute>,
    ) -> Result<(), LifecycleError> {
        // A previous preparation can prove the native spelling while offline.
        // It cannot overrule a different live vendor advertising that same ID.
        if split_vendor_id(&self.raw_id).is_none()
            && let Some(route) = route
            && route_identity(route).is_some_and(|(_, id)| id == self.discovered_id)
            && !self.matches_route(route)
        {
            return Err(registration_changed());
        }
        if split_vendor_id(&self.raw_id).is_some()
            || route.is_some_and(|r| route_identity(r).is_some() && self.matches_route(r))
        {
            return Ok(());
        }
        if shared {
            return Err(LifecycleError::Conflict(
                "Multiple sessions share this persona. Specify vendor:persona.".into(),
            ));
        }
        // The public resolver also supports vendor-prefixed lookup without a
        // route table. The prefix alone is never proof for a lifecycle effect.
        if self.needs_native_proof()
            && !self.discovered_id.eq_ignore_ascii_case(&self.persona)
            && !route.is_some_and(|r| {
                matches!(r, VendorRoute::Webhook { .. })
                    && crate::discovery::route_session_id(&self.persona, r) == self.discovered_id
            })
        {
            return Err(registration_changed());
        }
        Ok(())
    }

    fn owns_route(&self, route: &VendorRoute, shared: bool) -> bool {
        self.matches_route(route) && !(shared && matches!(route, VendorRoute::Webhook { .. }))
    }

    fn prepared_by(&self, record: &HostedSessionRecord) -> bool {
        record.session_id == self.session_id
            && record.persona == self.persona
            && record.run.as_ref().is_some_and(|run| {
                self.hosted
                    .as_ref()
                    .and_then(|old| old.run.as_ref())
                    .is_none_or(|old| old.id == run.id)
                    && run
                        .preparation
                        .as_ref()
                        .is_some_and(|p| p.id == self.preparation_id)
            })
    }

    // After a shared Wire unregister there is no live route to rediscover.
    // Only the recorded native key and the prepared registration can prove
    // ownership of a previously resolved row or accepted marker.
    pub(crate) fn prepared_registration(&self) -> Option<(&str, &Preparation)> {
        let run = self.hosted.as_ref()?.run.as_ref()?;
        Some((run.native_id.as_deref()?, run.preparation.as_ref()?))
    }
}

/// Vendor named by the leading segment of a session id (`claude:ada`, `muse-<uuid>`), if known.
fn vendor_of_session_id(session_id: &str) -> Option<&'static str> {
    let head = session_id.split([':', '-']).next().unwrap_or_default();
    SPIN_UP_VENDORS.iter().copied().find(|v| *v == head)
}

// Only the old adoption writer inferred a vendor from an opaque native
// prefix. Never reinterpret an explicit vendor or a lifecycle-owned runtime.
fn inferred_vendor(record: &HostedSessionRecord) -> bool {
    !record.hosted
        && !record.runtime_spawned
        && record.tmux_target.is_none()
        && record.restart_policy == "never"
        && split_vendor_id(&record.session_id).is_none()
        && (record.vendor == "unknown"
            || (record.run.is_none()
                && vendor_of_session_id(&record.session_id) == Some(record.vendor.as_str())))
}

/// Project and role for a session: its hosted record, else its agent registration.
fn project_and_role<S: AgentRegistry>(
    store: &S,
    target: &SessionTarget,
) -> Result<Option<(String, String)>, LifecycleError> {
    if let Some(rec) = &target.hosted {
        return Ok(Some((rec.project.clone(), rec.role.clone())));
    }
    Ok(store
        .agent_by_name(&target.persona)?
        .map(|a| (a.project, role_label_of(&a.role))))
}

/// The hosted record for `target`, adopting an unmanaged session when none exists.
fn record_for_target<S: AgentRegistry>(
    store: &S,
    target: &SessionTarget,
    current: Option<&HostedSessionRecord>,
    observed: Option<&PromptRoute>,
) -> Result<HostedSessionRecord, LifecycleError> {
    // Native IDs are opaque. A Muse session can be named "codex-one".
    let route = observed.map(|snapshot| &**snapshot);
    let vendor = route
        .filter(|route| route_identity(route).is_some() && target.matches_route(route))
        .map(crate::session_actions::route_vendor);
    if let Some((requested, _)) = split_vendor_id(&target.raw_id)
        && vendor.is_some_and(|vendor| vendor != requested)
    {
        return Err(registration_changed());
    }
    if let Some(rec) = current {
        let mut record = rec.clone();
        if let Some(vendor) = vendor
            && record.vendor != vendor
        {
            if !inferred_vendor(&record)
                || record.persona != target.persona
                || !route
                    .and_then(route_identity)
                    .is_some_and(|(_, id)| !id.is_empty() && id == record.session_id)
            {
                return Err(registration_changed());
            }
            record.vendor = vendor.into();
        }
        if let Some(prepared) = record.run.as_ref().and_then(|run| run.preparation.as_ref())
            && let Some(route) = observed
            && (target.matches_route(route)
                || crate::session_actions::route_vendor(route) == record.vendor)
            && !prepared.matches(route)?
        {
            return Err(registration_changed());
        }
        return Ok(record);
    }
    let (project, role) = project_and_role(store, target)?
        .unwrap_or_else(|| ("unknown".to_string(), "assistant".to_string()));
    let now = now_ms();
    Ok(HostedSessionRecord {
        session_id: target.session_id.clone(),
        persona: target.persona.clone(),
        project,
        role,
        vendor: vendor
            .or_else(|| vendor_of_session_id(&target.session_id))
            .unwrap_or("unknown")
            .to_string(),
        model: None,
        node_id: DEFAULT_NODE_ID.to_string(),
        hosted: false,
        status: STATUS_RUNNING.to_string(),
        // A session this lifecycle never started is not restarted by it.
        restart_policy: "never".to_string(),
        restart_count: 0,
        tmux_target: None,
        cwd: None,
        hydration_dispatched: false,
        runtime_spawned: false,
        created_at_ms: now,
        updated_at_ms: now,
        decommission_prepared_at_ms: None,
        run: Some(SessionRun::new()),
    })
}

/// Phase one: ask the agent to save its work and hand off. Nothing is stopped or unregistered.
///
/// `handshake_dispatched` is `false` when no live route took the prompt; the caller may queue it.
/// `caller` gates adopting a session that has no hosted record (owner only).
pub fn prepare_decommission<S: AgentRegistry + StateStore>(
    store: &S,
    env: &LifecycleEnv<'_>,
    target: &SessionTarget,
    by: &str,
    caller: Caller,
) -> Result<DecommissionResponse, LifecycleError> {
    let routes = decommission_routes(env);
    let prepared = prepare_decommission_pinned(store, target, &routes, None, by, caller)?;
    let dispatched = prepared.dispatch(env, by);
    prepared.finish(store, env, dispatched)
}

fn decommission_routes(env: &LifecycleEnv<'_>) -> RouteTable {
    let mut routes = RouteFiles::load(env.home_override).merged();
    routes.discover_routes(env.home_override, stamp::now());
    routes
}

// The same evidence gates publication and any later dispatch of a fallback.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DecommissionPin {
    session_id: String,
    persona: String,
    run: SessionRun,
}

impl DecommissionPin {
    pub(crate) fn matches(&self, route: &PromptRoute) -> bool {
        self.run
            .preparation
            .as_ref()
            .is_some_and(|p| p.matches(route).unwrap_or(false))
    }

    pub(crate) fn current<S: StateStore>(&self, store: &S) -> Result<bool, LifecycleError> {
        Ok(
            find_hosted_session(store, &[&self.session_id])?.is_some_and(|r| {
                r.session_id == self.session_id
                    && r.persona == self.persona
                    && r.status == STATUS_DECOMMISSIONING
                    && r.run.as_ref() == Some(&self.run)
            }),
        )
    }
}

/// Keep vendor transport outside the Hub's store guard. A fresh lookup may
/// disqualify the pinned route, but cannot choose a different recipient.
pub(crate) struct PreparedDecommission {
    observed: Option<PromptRoute>,
    pub(crate) pin: DecommissionPin,
    prompt: String,
}

impl PreparedDecommission {
    fn registration_current(&self, env: &LifecycleEnv<'_>) -> Result<bool, LifecycleError> {
        Ok(
            checked_registration(&decommission_routes(env), &self.pin.persona)?
                == self.observed.as_deref()
                && self
                    .observed
                    .as_ref()
                    .is_none_or(PromptRoute::pane_unchanged),
        )
    }

    pub(crate) fn dispatch(&self, env: &LifecycleEnv<'_>, by: &str) -> bool {
        self.observed.as_ref().is_some_and(|route| {
            self.pin.matches(route)
                && self.registration_current(env).unwrap_or(false)
                && send_prompt(route, by, &self.prompt)
        })
    }

    /// The Hub holds the store guard from this check through both enqueue
    /// and publication, regardless of the transport outcome.
    pub(crate) fn finish<S: StateStore>(
        self,
        store: &S,
        env: &LifecycleEnv<'_>,
        handshake_dispatched: bool,
    ) -> Result<DecommissionResponse, LifecycleError> {
        if !self.pin.current(store)? || !self.registration_current(env)? {
            return Err(LifecycleError::Conflict(
                "Session changed during prepare. Refresh before retrying.".into(),
            ));
        }
        Ok(DecommissionResponse {
            session_id: self.pin.session_id,
            persona: Some(self.pin.persona),
            mode: DecommissionMode::Prepare,
            status: STATUS_DECOMMISSIONING.to_string(),
            handshake_dispatched,
            unregistered: false,
            runtime_stopped: false,
            prompt: Some(self.prompt),
        })
    }
}

pub(crate) fn prepare_decommission_pinned<S: AgentRegistry + StateStore>(
    store: &S,
    target: &SessionTarget,
    routes: &RouteTable,
    admitted: Option<&PromptRoute>,
    by: &str,
    caller: Caller,
) -> Result<PreparedDecommission, LifecycleError> {
    // Prepare adopts an unmanaged session into a hosted record, which teardown then accepts from
    // any caller, so the adoption gate applies here too, before any side effect. Order: this
    // gate runs before the decommissioned 409 below. A Peer is refused with 403 when the agent
    // is Active and unmanaged (no record, or only a stale decommissioned one), which reveals
    // nothing; the 409 is reached only by the Owner, or by a Peer when no Active agent exists.
    require_owner_for_unmanaged(
        store,
        caller,
        &target.persona,
        target.hosted.as_ref(),
        OwnerGate::Decommission,
    )?;
    if target.hosted.as_ref().is_some_and(is_decommissioned) {
        return Err(decommissioned_conflict(&target.session_id));
    }
    check_session_slot(store, &target.session_id)?;
    let Some((project, role)) = project_and_role(store, target)? else {
        return Err(LifecycleError::NotFound(format!(
            "no hosted session or agent record for `{}`",
            target.raw_id
        )));
    };
    let display = capitalize(&target.persona);
    let prompt = synthesize_decommission_prompt(
        &display,
        &project,
        &reforge_role_label(&agent_role_from_label(&role)),
    );
    let records = list_hosted_sessions(store)?;
    let current = records.iter().find(|r| r.session_id == target.session_id);
    if current != target.hosted.as_ref() {
        return Err(registration_changed());
    }
    let shared = records.iter().any(|other| {
        other.session_id != target.session_id
            && other.persona == target.persona
            && is_live_hosted(other)
    });
    let observed = checked_registration(routes, &target.persona)?.map(PromptRoute::capture);
    if admitted.is_some() && admitted != observed.as_ref() {
        return Err(registration_changed());
    }
    target.ensure_unambiguous(shared, observed.as_deref())?;
    let route = observed
        .as_ref()
        .filter(|route| target.owns_route(route, shared));

    let now = now_ms();
    let mut record = record_for_target(store, target, current, route)?;
    let run = record.run.get_or_insert_with(SessionRun::new);
    if let Some((_, native)) = route.and_then(|route| route_identity(route)) {
        run.native_id = Some(native.to_owned());
    }
    run.preparation = Some(Preparation {
        id: target.preparation_id.clone(),
        registration: route.map(|route| registration(route)).transpose()?,
        pane: route.and_then(|route| route.pane.clone()),
    });
    let run = run.clone();
    record.status = STATUS_DECOMMISSIONING.to_string();
    record.decommission_prepared_at_ms = Some(now);
    record.updated_at_ms = now;
    persist_hosted_session(store, &record, by)?;

    Ok(PreparedDecommission {
        observed,
        pin: DecommissionPin {
            session_id: target.session_id.clone(),
            persona: target.persona.clone(),
            run,
        },
        prompt,
    })
}

/// Who asks for a spin-up or teardown. A session with no live hosted record is adopted by a
/// teardown, which retires whatever agent its id names, and an Active agent with no live hosted
/// record is adopted by a spin-up, so only the owner may adopt one
/// (see `require_owner_for_unmanaged`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Caller {
    Owner,
    Peer,
}

fn is_decommissioned(record: &HostedSessionRecord) -> bool {
    record.status == STATUS_DECOMMISSIONED
}

/// A hosted record that still manages its session. A decommissioned record is history: it is kept
/// after teardown, and the persona may since have been registered again outside the lifecycle.
pub(crate) fn is_live_hosted(record: &HostedSessionRecord) -> bool {
    !is_decommissioned(record)
}

/// The action a Peer asks for, which decides what a missing or stale hosted record means.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OwnerGate {
    /// Hosting a persona: needs the Owner only when it adopts an Active agent.
    SpinUp,
    /// Prepare or teardown: needs the Owner for any session with no record, and for an Active
    /// agent behind a decommissioned one.
    Decommission,
}

/// The one decision on whether a non-Owner caller needs Owner authority for a target. The Owner
/// always passes. For anyone else a LIVE hosted record always passes. Without one (none, or only
/// a decommissioned record), the action adopts whatever the persona now names: a spin-up is
/// refused when an Active agent exists, a prepare or teardown when no record exists or an Active
/// agent exists. A new or Retired persona still passes a spin-up, and a repeated teardown of a
/// decommissioned record whose agent is Retired or absent stays harmless and allowed.
///
/// Every gate calls this before its first side effect.
fn require_owner_for_unmanaged<S: AgentRegistry>(
    store: &S,
    caller: Caller,
    persona: &str,
    hosted: Option<&HostedSessionRecord>,
    gate: OwnerGate,
) -> Result<(), LifecycleError> {
    if caller == Caller::Owner || hosted.is_some_and(is_live_hosted) {
        return Ok(());
    }
    let active = store
        .agent_by_name(persona)?
        .is_some_and(|a| a.status == AgentStatus::Active);
    match (gate, hosted) {
        (OwnerGate::SpinUp, _) if active => Err(LifecycleError::Forbidden(format!(
            "only Owner authority may spin up `{persona}`, an active agent with no live hosted \
             session record"
        ))),
        (OwnerGate::Decommission, None) => Err(LifecycleError::Forbidden(format!(
            "only Owner authority may decommission `{persona}`, which has no hosted session record"
        ))),
        (OwnerGate::Decommission, Some(_)) if active => Err(LifecycleError::Forbidden(format!(
            "only Owner authority may decommission `{persona}`, an active agent whose hosted \
             session record is decommissioned"
        ))),
        _ => Ok(()),
    }
}

fn decommissioned_conflict(session_id: &str) -> LifecycleError {
    LifecycleError::Conflict(format!(
        "hosted session `{session_id}` is decommissioned; spin it up again"
    ))
}

/// `tmux` session name of a `Session:window` target.
fn tmux_session_name(tmux_target: &str) -> &str {
    tmux_target.split(':').next().unwrap_or(tmux_target)
}

/// Authorization alone does not validate the session or its registration.
pub fn authorize_teardown<S: AgentRegistry>(
    store: &S,
    target: &SessionTarget,
    caller: Caller,
) -> Result<(), LifecycleError> {
    require_owner_for_unmanaged(
        store,
        caller,
        &target.persona,
        target.hosted.as_ref(),
        OwnerGate::Decommission,
    )
}

/// Phase two: drop queued prompts and privately managed routes, stop the runtime this
/// lifecycle started and mark the record `decommissioned`. Retire the agent only if
/// no sibling or external registration still uses the persona. Safe to repeat.
///
/// `caller` gates adopting a session that has no hosted record (owner only). `clear_queue` is
/// called with each id the session may be queued under. Everything that can fail on a lookup
/// runs before the first side effect.
pub fn teardown_session<S: AgentRegistry + StateStore>(
    store: &S,
    env: &LifecycleEnv<'_>,
    target: &SessionTarget,
    by: &str,
    caller: Caller,
    clear_queue: impl FnMut(&str),
) -> Result<DecommissionResponse, LifecycleError> {
    let files = RouteFiles::load(env.home_override);
    let mut routes = files.merged();
    routes.discover_routes(env.home_override, stamp::now());
    teardown_session_pinned(
        store,
        env,
        files.pin(target, &routes),
        by,
        caller,
        || {},
        |keys, _| keys.into_iter().for_each(clear_queue),
    )
}

/// The Hub already selected the session from a discovery snapshot. Use its
/// registration, including absence, instead of selecting again at teardown.
pub(crate) fn teardown_session_pinned<S: AgentRegistry + StateStore>(
    store: &S,
    env: &LifecycleEnv<'_>,
    pinned: TeardownTarget<'_>,
    by: &str,
    caller: Caller,
    archive: impl FnOnce(),
    clear_queues: impl FnOnce(Vec<&str>, &RouteTable),
) -> Result<DecommissionResponse, LifecycleError> {
    let target = pinned.target;
    authorize_teardown(store, target, caller)?;
    check_session_slot(store, &target.session_id)?;
    let records = list_hosted_sessions(store)?;
    let current = records.iter().find(|r| r.session_id == target.session_id);
    let agent = store.agent_by_name(&target.persona)?;
    // Direct callers can reuse the very same SessionTarget. The durable
    // record, not a newly discovered route for its name, closes a generation.
    if let Some(done) = current.filter(|r| is_decommissioned(r)) {
        let old_run = target.hosted.as_ref().and_then(|r| r.run.as_ref());
        let same_run = match (&done.run, old_run) {
            (Some(run), Some(old)) => old.id == run.id && old.preparation == run.preparation,
            (Some(run), None) => run.id == target.preparation_id && run.preparation.is_none(),
            (None, _) => target.hosted.as_ref() == Some(done),
        };
        if !same_run && !target.prepared_by(done) {
            return Err(registration_changed());
        }
        require_owner_for_unmanaged(
            store,
            caller,
            &target.persona,
            Some(done),
            OwnerGate::Decommission,
        )?;
        let active = agent.is_some_and(|a| a.status == AgentStatus::Active);
        let registered = pinned.selected.is_some()
            || pinned
                .files
                .sources
                .iter()
                .any(|(_, table)| table.get(&target.persona).is_some());
        // An explicit Owner audit of an old worktree may still preserve
        // artifacts. It never tears down a re-registered agent.
        if caller == Caller::Owner && target.hosted.as_ref() == Some(done) && active && !registered
        {
            archive();
        }
        return Ok(DecommissionResponse {
            session_id: done.session_id.clone(),
            persona: Some(done.persona.clone()),
            mode: DecommissionMode::Teardown,
            status: done.status.clone(),
            handshake_dispatched: false,
            unregistered: !active && !registered,
            runtime_stopped: done
                .run
                .as_ref()
                .and_then(|run| run.runtime_stopped)
                .unwrap_or(!done.runtime_spawned),
            prompt: None,
        });
    }
    if current != target.hosted.as_ref()
        && !current.is_some_and(|r| r.status == STATUS_DECOMMISSIONING && target.prepared_by(r))
    {
        return Err(registration_changed());
    }
    let mut record = record_for_target(store, target, current, pinned.selected.as_ref())?;
    // The tmux session name is the capitalised persona, so `claude:ada` and `codex:ada` share
    // session `Ada`. Killing it would end the other, still-live session.
    let others: Vec<_> = records
        .into_iter()
        .filter(|r| r.session_id != record.session_id && is_live_hosted(r))
        .collect();
    let shared_persona = others.iter().any(|r| r.persona == target.persona);
    target.ensure_unambiguous(shared_persona, pinned.selected.as_deref())?;
    let run = record.run.get_or_insert_with(SessionRun::new);
    // A direct adoption or legacy upgrade has no old run to compare on
    // repeat. Only the target that completed it knows this generation.
    if target
        .hosted
        .as_ref()
        .and_then(|r| r.run.as_ref())
        .is_none()
        && run.preparation.is_none()
    {
        run.id.clone_from(&target.preparation_id);
    }
    if let Some((_, id)) = pinned
        .selected
        .as_deref()
        .filter(|route| target.owns_route(route, shared_persona))
        .and_then(route_identity)
    {
        run.native_id = Some(id.to_owned());
    }
    let sharing: Vec<HostedSessionRecord> = match record.tmux_target.as_deref() {
        Some(tmux_target) => others
            .into_iter()
            .filter(|r| {
                r.tmux_target.as_deref().map(tmux_session_name)
                    == Some(tmux_session_name(tmux_target))
            })
            .collect(),
        None => Vec::new(),
    };
    let shared_runtime = record.runtime_spawned && !sharing.is_empty();
    // Keep the publication guard through archival, retirement and the
    // durable status update. An unrelated route can still own the persona
    // queue even when there is no other hosted session.
    let clear_persona = !shared_persona
        && pinned
            .selected
            .as_deref()
            .is_none_or(|route| target.matches_route(route));
    let removal = pinned.remove_routes(shared_persona)?;
    // All refusals precede archival. Keep artifacts before stopping the runtime.
    archive();
    if shared_runtime {
        // The runtime stays up for the other sessions, so ownership of it moves to them: the
        // last one torn down then stops it.
        for mut other in sharing {
            other.runtime_spawned = true;
            other.updated_at_ms = now_ms();
            persist_hosted_session(store, &other, by)?;
        }
        record.runtime_spawned = false;
    }

    let mut keys = target.keys();
    if let Some(native) = run.native_id.as_deref()
        && !keys.contains(&native)
    {
        keys.push(native);
    }
    if !clear_persona {
        keys.retain(|key| !key.eq_ignore_ascii_case(&target.persona));
    }
    // Complete the exact registration once even when no bare key is safe.
    // Shared Wire has no publication lock, so refresh its owners here.
    let remaining = removal
        .remaining
        .unwrap_or_else(|| decommission_routes(env));
    clear_queues(keys, &remaining);

    let runtime_stopped = match (&record.tmux_target, record.runtime_spawned) {
        (Some(tmux_target), true) if env.spawn_runtime => {
            let gone = kill_tmux_runtime(tmux_session_name(tmux_target));
            // The runtime is gone, so the decommissioned record must not claim it any more.
            record.runtime_spawned &= !gone;
            gone
        }
        // Still running for the sessions that share it: report that truthfully.
        _ if shared_runtime => false,
        // Spawning is off, so no runtime was started in this run to stop.
        _ => true,
    };

    // The lock serializes cooperating publishers. Also respect a late
    // registration already visible from a legacy writer before retirement.
    let keep_agent = removal.keep_agent
        || pinned
            .files
            .sources
            .iter()
            .any(|(path, _)| RouteTable::load(Some(path)).get(&target.persona).is_some());
    if !keep_agent
        && let Some(agent) = agent
        && agent.status == AgentStatus::Active
    {
        store.retire_agent(&agent.id, stamp::now(), by)?;
    }

    record.status = STATUS_DECOMMISSIONED.to_string();
    run.runtime_stopped = Some(runtime_stopped);
    record.updated_at_ms = record.updated_at_ms.max(now_ms());
    persist_hosted_session(store, &record, by)?;

    Ok(DecommissionResponse {
        session_id: record.session_id,
        persona: Some(target.persona.clone()),
        mode: DecommissionMode::Teardown,
        status: STATUS_DECOMMISSIONED.to_string(),
        handshake_dispatched: false,
        unregistered: !keep_agent,
        runtime_stopped,
        prompt: None,
    })
}

/// `POST /api/v1/hosted-sessions/:id/restart` response: the updated record plus the reforge prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RestartResponse {
    #[serde(flatten)]
    pub record: HostedSessionRecord,
    pub prompt: String,
}

/// Count a restart: reopen a missing tmux session, redeliver the reforge prompt, mark running.
/// A `decommissioned` session is refused (409); spin it up again instead.
pub fn restart_hosted_session<S: StateStore>(
    store: &S,
    env: &LifecycleEnv<'_>,
    id: &str,
    by: &str,
) -> Result<RestartResponse, LifecycleError> {
    let mut record = find_hosted_session(store, &[id])?
        .ok_or_else(|| LifecycleError::NotFound(format!("no hosted session `{id}`")))?;
    if is_decommissioned(&record) {
        // Its agent is retired; restarting would mark it running with no agent behind it.
        return Err(decommissioned_conflict(&record.session_id));
    }
    let display = capitalize(&record.persona);
    if record.hosted
        && env.spawn_runtime
        && spawn_tmux_runtime(&display, &record.vendor, record.cwd.as_deref())
    {
        record.runtime_spawned = true;
    }
    let prompt = prompt_for(&display, &record.project, &record.role);
    record.hydration_dispatched =
        deliver_prompt(env, &record.persona, &record.session_id, by, &prompt);
    record.restart_count += 1;
    record.status = STATUS_RUNNING.to_string();
    record.run = Some(SessionRun::new());
    record.decommission_prepared_at_ms = None;
    record.updated_at_ms = now_ms();
    persist_hosted_session(store, &record, by)?;
    Ok(RestartResponse { record, prompt })
}

#[cfg(test)]
mod tests {
    use super::*;
    use fl_core::MemStore;
    use fl_core::at::At;
    use tempfile::TempDir;

    fn req(persona: &str, role: &str, vendor: &str) -> SpinUpRequest {
        SpinUpRequest {
            persona: persona.into(),
            project: "FerroLoop".into(),
            role: role.into(),
            vendor: vendor.into(),
            ..SpinUpRequest::default()
        }
    }

    fn env(home: &TempDir) -> LifecycleEnv<'_> {
        LifecycleEnv {
            home_override: Some(home.path()),
            spawn_runtime: false,
        }
    }

    fn webhook_route_file(home: &Path, persona: &str) -> PathBuf {
        let path = home.join(".cache/agent-bus/routes.json");
        let mut table = RouteTable::load(Some(&path));
        table.upsert(
            persona,
            VendorRoute::Webhook {
                socket_path: home.join("none.sock"),
            },
            At::from_unix_millis(1),
        );
        table.save(Some(&path)).unwrap();
        path
    }

    #[test]
    fn exact_route_refuses_successors_but_accepts_the_original_alias() {
        let home = TempDir::new().unwrap();
        let path = webhook_route_file(home.path(), "ada");
        let find = |id| find_route(Some(home.path()), Some("ada"), id);
        assert!(find("webhook-ada").is_some());
        assert!(find("original").is_none());
        let mut routes = RouteTable::default();
        let successor = VendorRoute::Grok {
            session_id: "successor".into(),
            cwd: None,
            tmux_target: None,
            tmux_pane: None,
        };
        routes.upsert("ada", successor.clone(), At::from_unix_millis(1));
        routes.save(Some(&path)).unwrap();
        assert!(find("original").is_none());
        assert_eq!(find("grok-successor"), Some(successor));
    }

    #[test]
    fn exact_route_never_follows_another_persona_with_the_same_id() {
        let home = TempDir::new().unwrap();
        let path = webhook_route_file(home.path(), "ada");
        let mut routes = RouteTable::default();
        let original = VendorRoute::Grok {
            session_id: "same".into(),
            cwd: None,
            tmux_target: None,
            tmux_pane: Some("%1".into()),
        };
        routes.upsert("bob", original.clone(), At::from_unix_millis(2));
        routes.save(Some(&path)).unwrap();
        let find = |persona| find_route(Some(home.path()), persona, "same");
        assert_eq!(find(Some("ada")), None);
        assert_eq!(find(None), Some(original.clone()));

        let mut replacement = original.clone();
        if let VendorRoute::Grok { tmux_pane, .. } = &mut replacement {
            *tmux_pane = Some("%2".into());
        }
        routes.upsert("ada", replacement, At::from_unix_millis(3));
        routes.save(Some(&path)).unwrap();
        let found = find(Some("ada")).unwrap();
        assert!(!same_registration(&original, &found));
        assert_eq!(find(None), None, "ambiguous native ID");
        routes.entries.remove("bob");
        routes.entries.get_mut("ada").unwrap().persona = "bob".into();
        routes.save(Some(&path)).unwrap();
        assert_eq!(find(Some("ada")), None, "inconsistent registration name");
    }

    #[test]
    fn exact_route_http_stop_rejects_duplicate_panes_and_reused_hosted_targets() {
        let home = TempDir::new().unwrap();
        let state = crate::HubState::new(crate::HubServerConfig {
            store_path: home.path().join("store.redb"),
            repo_root: home.path().to_owned(),
            home_override: Some(home.path().to_owned()),
            owner_token: Some("owner-test".into()),
            ..Default::default()
        });
        let mut routes = RouteTable::default();
        for (name, pane) in [("ada", "%1"), ("bob", "%2")] {
            routes.upsert(
                name,
                VendorRoute::Grok {
                    session_id: "shared".into(),
                    cwd: None,
                    tmux_target: None,
                    tmux_pane: Some(pane.into()),
                },
                At::from_unix_millis(1),
            );
        }
        routes.upsert(
            "eve",
            VendorRoute::Codex {
                thread_id: "thread".into(),
                cwd: None,
            },
            At::from_unix_millis(1),
        );
        routes
            .save(Some(&home.path().join(".cache/agent-bus/routes.json")))
            .unwrap();
        let stop = |target| {
            crate::handle_http_request(
                &state,
                &crate::HttpRequest::new("POST", format!("/api/v1/sessions/{target}/interrupt"))
                    .with_header("Authorization", "Bearer owner-test"),
            )
        };
        state.mark_session_in_flight_from_turns("shared", &[]);
        for target in ["grok-shared", "shared"] {
            assert_eq!(stop(target).status, 404);
            assert!(state.is_session_busy_from_turns("shared", &[]));
        }
        state.mark_session_in_flight_from_turns("thread", &[]);
        let mut reused = hosted_record("codex", "eve", STATUS_RUNNING, true);
        reused.tmux_target = Some("Other:codex".into());
        persist_hosted_session(&*state.open_store().unwrap(), &reused, "owner").unwrap();
        assert_eq!(stop("codex-thread").status, 502);
        assert!(state.is_session_busy_from_turns("thread", &[]));
        for status in [
            STATUS_DECOMMISSIONED,
            STATUS_DECOMMISSIONING,
            STATUS_RUNNING,
        ] {
            let record = hosted_record("codex", "eve", status, true);
            persist_hosted_session(&*state.open_store().unwrap(), &record, "owner").unwrap();
            let response = stop("codex-thread");
            // Even a running record's window name can belong to a new Codex thread.
            assert_eq!(response.status, 502, "{status}");
            assert!(state.is_session_busy_from_turns("thread", &[]));
        }
    }

    #[test]
    fn exact_route_http_stop_resolves_prefixed_native_id_and_rejects_empty_aliases() {
        let home = TempDir::new().unwrap();
        let state = crate::HubState::new(crate::HubServerConfig {
            store_path: home.path().join("store.redb"),
            repo_root: home.path().to_owned(),
            home_override: Some(home.path().to_owned()),
            owner_token: Some("owner-test".into()),
            ..Default::default()
        });
        let mut routes = RouteTable::default();
        for (persona, route) in [
            (
                "ada",
                VendorRoute::Grok {
                    session_id: "original".into(),
                    cwd: None,
                    tmux_target: None,
                    tmux_pane: Some("%1".into()),
                },
            ),
            (
                "bob",
                VendorRoute::Grok {
                    session_id: String::new(),
                    cwd: None,
                    tmux_target: None,
                    tmux_pane: Some("%2".into()),
                },
            ),
            (
                "eve",
                VendorRoute::Muse {
                    session_id: String::new(),
                    cwd: None,
                    tmux_target: None,
                    tmux_pane: Some("%3".into()),
                },
            ),
        ] {
            routes.upsert(persona, route, At::from_unix_millis(1));
        }
        routes
            .save(Some(&home.path().join(".cache/agent-bus/routes.json")))
            .unwrap();
        let request = |target: &str, action: &str| {
            crate::handle_http_request(
                &state,
                &crate::HttpRequest::new("POST", format!("/api/v1/sessions/{target}/{action}"))
                    .with_header("Authorization", "Bearer owner-test")
                    .with_json_body(&serde_json::json!({"prompt":"hello"})),
            )
        };
        for (alias, window) in [("grok-", "grok-bob"), ("muse-", "muse-eve")] {
            state.mark_session_in_flight_from_turns(window, &[]);
            assert_eq!(request(alias, "interrupt").status, 404);
            let prompt = request(alias, "prompt").json_value().unwrap();
            assert_ne!(prompt["session_id"], window, "{prompt}");
            assert_ne!(prompt["delivered"], true, "{prompt}");
            assert!(state.session_queue(window).is_empty());
            assert!(state.is_session_busy_from_turns(window, &[]));
        }
        state.mark_session_in_flight_from_turns("original", &[]);
        let response = request("grok-original", "interrupt");
        let result = response.json_value().unwrap();
        assert_eq!(response.status, 200, "{result}");
        assert_eq!(result["session_id"], "original");
        assert!(!state.is_session_busy_from_turns("original", &[]));
    }

    #[test]
    fn exact_route_provisional_ids_round_trip_through_discovery() {
        let home = TempDir::new().unwrap();
        let path = webhook_route_file(home.path(), "ada");
        let mut routes = RouteTable::default();
        let cases = [
            (
                "ada",
                "grok-ada",
                VendorRoute::Grok {
                    session_id: String::new(),
                    cwd: None,
                    tmux_target: None,
                    tmux_pane: Some("%1".into()),
                },
            ),
            (
                "bob",
                "muse-bob",
                VendorRoute::Muse {
                    session_id: String::new(),
                    cwd: None,
                    tmux_target: None,
                    tmux_pane: Some("%2".into()),
                },
            ),
        ];
        for (name, _, route) in &cases {
            routes.upsert(name, route.clone(), At::from_unix_millis(1));
        }
        routes.save(Some(&path)).unwrap();
        let sessions = crate::discovery::discover_route_sessions_without_model_info(
            &Default::default(),
            Some(home.path()),
        );
        assert_eq!(sessions.len(), cases.len());
        for (name, id, route) in cases {
            let session = sessions
                .iter()
                .find(|s| s.persona.as_deref() == Some(name))
                .unwrap();
            assert_eq!(session.id, id);
            let find = |id| find_route(Some(home.path()), Some(name), id);
            assert_eq!(find(&session.id), Some(route));
            assert_eq!(find(""), None);
            assert_eq!(find(id.trim_end_matches(name)), None);
            assert_eq!(find("unrelated"), None);
        }
    }

    #[test]
    fn exact_route_rejects_changed_claude_process_during_scan() {
        let home = TempDir::new().unwrap();
        let path = webhook_route_file(home.path(), "ada");
        let mut routes = RouteTable::default();
        routes.upsert(
            "ada",
            VendorRoute::Claude {
                session_id: "native".into(),
                pid: 1,
                socket_path: home.path().join("original.sock"),
                key_path: None,
            },
            At::from_unix_millis(1),
        );
        routes.save(Some(&path)).unwrap();
        let sessions = home.path().join(".claude/sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        std::fs::write(sessions.join("4242.json"), serde_json::json!({
            "name": "ada", "sessionId": "native", "messagingSocketPath": home.path().join("new.sock")
        }).to_string()).unwrap();
        assert!(find_route(Some(home.path()), Some("ada"), "native").is_none());
    }

    #[test]
    fn validation_rejects_each_bad_field() {
        let bad_persona = |p: &str| req(p, "assistant", "claude").validate().unwrap_err();
        for p in [
            "",
            "  ",
            "Felicity",
            "fel icity",
            "fel_icity",
            "-fel",
            "1fel",
            "fel:x",
        ] {
            assert!(
                matches!(bad_persona(p), LifecycleError::Invalid(m) if m.starts_with("persona"))
            );
        }
        assert!(bad_persona(&"a".repeat(MAX_PERSONA_LEN + 1)).status() == 400);

        let mut r = req("felicity", "assistant", "claude");
        r.project = "  ".into();
        assert!(
            matches!(r.validate().unwrap_err(), LifecycleError::Invalid(m) if m.starts_with("project"))
        );
        r.project = "no spaces".into();
        assert_eq!(r.validate().unwrap_err().status(), 400);

        for role in ["", "owner", "lab_manager", "custom:x"] {
            let e = req("felicity", role, "claude").validate().unwrap_err();
            assert!(
                matches!(e, LifecycleError::Invalid(m) if m.starts_with("role")),
                "{role}"
            );
        }
        for vendor in ["", "gemini", "Claude2"] {
            let e = req("felicity", "lead", vendor).validate().unwrap_err();
            assert!(
                matches!(e, LifecycleError::Invalid(m) if m.starts_with("vendor")),
                "{vendor}"
            );
        }
        let mut r = req("felicity", "lead", "claude");
        r.node_id = Some("bad node".into());
        assert_eq!(r.validate().unwrap_err().status(), 400);
        r.node_id = None;
        r.model = Some("a\nb".into());
        assert_eq!(r.validate().unwrap_err().status(), 400);
    }

    #[test]
    fn validation_defaults_and_accepts_every_listed_role_and_vendor() {
        for role in SPIN_UP_ROLES {
            for vendor in SPIN_UP_VENDORS {
                req("felicity", role, vendor).validate().unwrap();
            }
        }
        let v = req(" felicity ", "UI-Developer", "Claude")
            .validate()
            .unwrap();
        assert_eq!(
            (v.persona.as_str(), v.role.as_str(), v.vendor.as_str()),
            ("felicity", "ui-developer", "claude")
        );
        assert_eq!(v.node_id, DEFAULT_NODE_ID);
        assert!(v.hosted);
        assert_eq!(v.model, None);
        assert_eq!(v.cwd, None);
    }

    #[test]
    fn role_labels_round_trip_through_agent_roles() {
        for label in SPIN_UP_ROLES {
            assert_eq!(role_label_of(&agent_role_from_label(label)), label);
        }
        assert_eq!(
            agent_role_from_label("ui-developer"),
            AgentRole::Custom("ui-developer".into())
        );
        assert_eq!(
            agent_role_from_label("strategist"),
            AgentRole::Custom("strategist".into())
        );
        assert!(prompt_for("Faye", "FerroLoop", "strategist").contains("as the strategist."));
        assert_eq!(agent_role_from_label("lab-manager"), AgentRole::LabManager);
    }

    #[test]
    fn hosted_session_slug_is_a_valid_state_slug_for_every_vendor() {
        for vendor in SPIN_UP_VENDORS {
            let id = format!("{vendor}:{}", "a".repeat(MAX_PERSONA_LEN));
            let slug = hosted_session_slug(&id);
            assert_eq!(validate_slug(&slug).unwrap(), slug);
        }
        assert_eq!(
            hosted_session_slug("claude:ada"),
            "hosted-session-claude-ada"
        );
    }

    #[test]
    fn hosted_record_round_trips_through_the_store_and_lists_sorted() {
        let store = MemStore::default();
        let home = TempDir::new().unwrap();
        let env = env(&home);
        for (persona, vendor) in [("zed", "codex"), ("ada", "muse"), ("bob", "claude")] {
            spin_up(
                &store,
                &env,
                &req(persona, "assistant", vendor),
                "owner",
                Caller::Owner,
            )
            .unwrap();
        }
        let listed = list_hosted_sessions(&store).unwrap();
        let ids: Vec<&str> = listed.iter().map(|r| r.session_id.as_str()).collect();
        assert_eq!(ids, ["claude:bob", "codex:zed", "muse:ada"]);

        let rec = &listed[0];
        assert_eq!(rec.status, "running");
        assert_eq!(rec.restart_policy, "on-failure");
        assert_eq!(rec.restart_count, 0);
        assert_eq!(rec.tmux_target.as_deref(), Some("Bob:claude"));
        assert!(rec.hosted && !rec.runtime_spawned && !rec.hydration_dispatched);
        assert_eq!(rec.decommission_prepared_at_ms, None);

        let json = serde_json::to_value(rec).unwrap();
        assert_eq!(
            serde_json::from_value::<HostedSessionRecord>(json).unwrap(),
            *rec
        );
        assert_eq!(
            find_hosted_session(&store, &["bob"])
                .unwrap()
                .unwrap()
                .session_id,
            "claude:bob"
        );
        assert!(find_hosted_session(&store, &["nobody"]).unwrap().is_none());
    }

    #[test]
    fn spin_up_registers_agent_and_area_and_is_idempotent() {
        let store = MemStore::default();
        let home = TempDir::new().unwrap();
        let env = env(&home);
        let out = spin_up(
            &store,
            &env,
            &req("felicity", "ui-developer", "claude"),
            "owner",
            Caller::Owner,
        )
        .unwrap();
        assert_eq!(out.session_id, "claude:felicity");
        assert_eq!(out.tmux_target.as_deref(), Some("Felicity:claude"));
        assert_eq!(out.status, "running");
        let prompt = out.prompt.as_deref().unwrap();
        assert!(prompt.starts_with(
            "Take the name of Felicity and take up residence in FerroLoop/ as the ui-developer."
        ));

        let agent = store.agent_by_name("felicity").unwrap().unwrap();
        assert_eq!(agent.status, AgentStatus::Active);
        assert_eq!(agent.role, AgentRole::Custom("ui-developer".into()));
        assert!(store.get_area("ferroloop").unwrap().is_some());

        let again = spin_up(
            &store,
            &env,
            &req("felicity", "ui-developer", "claude"),
            "owner",
            Caller::Owner,
        )
        .unwrap();
        assert_eq!(again.session_id, out.session_id);
        assert_eq!(list_hosted_sessions(&store).unwrap().len(), 1);
    }

    #[test]
    fn spin_up_refuses_to_displace_the_sitting_lead() {
        let store = MemStore::default();
        let home = TempDir::new().unwrap();
        let env = env(&home);
        spin_up(
            &store,
            &env,
            &req("ferris", "lead", "claude"),
            "owner",
            Caller::Owner,
        )
        .unwrap();
        let err = spin_up(
            &store,
            &env,
            &req("felix", "lead", "claude"),
            "owner",
            Caller::Owner,
        )
        .unwrap_err();
        assert_eq!(err.status(), 409);
        assert!(store.agent_by_name("felix").unwrap().is_none());
        // The sitting Lead may be spun up again.
        spin_up(
            &store,
            &env,
            &req("ferris", "lead", "codex"),
            "owner",
            Caller::Owner,
        )
        .unwrap();
    }

    #[test]
    fn decommission_prompt_names_each_required_step() {
        let p = synthesize_decommission_prompt("Felicity", "FerroLoop", "assistant");
        for needle in [
            "Felicity",
            "Notes/FerroLoop/STATE.md",
            "fl state handoff",
            "fl state checkpoint",
            "worktrees",
            "fl wire send",
            "agent-msg send",
            "fl wire read --ack",
            "agent-msg read --ack",
            "Lead",
        ] {
            assert!(p.contains(needle), "missing {needle}: {p}");
        }
        assert!(synthesize_decommission_prompt("Ferris", "FerroLoop", "lead").contains("jarvis"));
        assert!(!p.contains("jarvis"));
    }

    #[test]
    fn prepare_marks_decommissioning_and_keeps_the_agent_and_routes() {
        let store = MemStore::default();
        let home = TempDir::new().unwrap();
        let env = env(&home);
        spin_up(
            &store,
            &env,
            &req("felicity", "assistant", "claude"),
            "owner",
            Caller::Owner,
        )
        .unwrap();
        let routes = webhook_route_file(home.path(), "felicity");

        let target = SessionTarget::resolve(&store, "claude:felicity", None).unwrap();
        let out = prepare_decommission(&store, &env, &target, "owner", Caller::Owner).unwrap();
        assert_eq!(out.mode, DecommissionMode::Prepare);
        assert_eq!(out.status, "decommissioning");
        assert!(!out.unregistered && !out.runtime_stopped);
        assert!(out.prompt.unwrap().contains("decommission"));
        // The webhook socket does not exist, so nothing took the prompt.
        assert!(!out.handshake_dispatched);

        let rec = find_hosted_session(&store, &["claude:felicity"])
            .unwrap()
            .unwrap();
        assert_eq!(rec.status, "decommissioning");
        assert!(rec.decommission_prepared_at_ms.is_some());
        assert_eq!(
            store.agent_by_name("felicity").unwrap().unwrap().status,
            AgentStatus::Active
        );
        assert!(RouteTable::load(Some(&routes)).get("felicity").is_some());
    }

    #[test]
    fn prepare_of_an_unknown_session_is_not_found() {
        let store = MemStore::default();
        let home = TempDir::new().unwrap();
        let target = SessionTarget::resolve(&store, "ghost", None).unwrap();
        let err =
            prepare_decommission(&store, &env(&home), &target, "owner", Caller::Owner).unwrap_err();
        assert_eq!(err.status(), 404);
    }

    #[test]
    fn teardown_refuses_a_shared_wire_table_before_any_side_effect() {
        let home = TempDir::new().unwrap();
        let env = env(&home);
        let store = MemStore::default();
        spin_up(
            &store,
            &env,
            &req("ada", "assistant", "codex"),
            "owner",
            Caller::Owner,
        )
        .unwrap();
        let route = VendorRoute::Codex {
            thread_id: "one".into(),
            cwd: None,
        };
        let path = home.path().join(".cache/agent-bus/routes.json");
        let mut table = RouteTable::default();
        table.upsert("ada", route.clone(), At::from_unix_millis(1));
        table.save(Some(&path)).unwrap();
        let before = fs::read(&path).unwrap();
        let target = SessionTarget::resolve(&store, "codex:ada", None).unwrap();
        let files = RouteFiles::from_paths(vec![path.clone()], None);
        let err = teardown_session_pinned(
            &store,
            &env,
            files.pin(&target, &files.merged()),
            "owner",
            Caller::Owner,
            || panic!("archived"),
            |_, _| panic!("cleared queue"),
        )
        .unwrap_err();
        assert_eq!(err.status(), 409);
        assert!(err.to_string().contains("Wire") && err.to_string().contains("unregister"));
        assert_eq!(
            find_hosted_session(&store, &["codex:ada"]).unwrap(),
            target.hosted
        );
        assert_eq!(
            store.agent_by_name("ada").unwrap().unwrap().status,
            AgentStatus::Active
        );
        assert_eq!(fs::read(path).unwrap(), before);
    }

    #[test]
    fn teardown_preserves_private_wire_formats_and_unrelated_fields() {
        use serde_json::{Value, json};

        let mut routes = RouteTable::default();
        for (persona, id) in [("ada", "one"), ("bob", "two")] {
            routes.upsert(
                persona,
                VendorRoute::Codex {
                    thread_id: id.into(),
                    cwd: None,
                },
                At::from_unix_millis(1),
            );
        }
        let mut flat = json!(routes.entries);
        flat["bob"]["future"] = json!({"enabled": false});
        flat["bob"]["route"]["extra"] = json!([null, 23]);
        let wrapped = json!({"entries": flat, "metadata": {"version": 17}});
        let legacy = json!({
            "Ada": {"vendor":"codex", "session_id":"one"},
            "bob": {"vendor":"codex", "thread_id":"two", "extra":[null, 23]},
            "other": {"unrecognized":true}
        });
        for (mut raw, key) in [(flat, "ada"), (legacy, "Ada"), (wrapped, "ada")] {
            let home = TempDir::new().unwrap();
            let path = home.path().join(".cache/agent-bus/routes.json");
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, raw.to_string()).unwrap();
            let original = RouteTable::load(Some(&path));
            assert!(original.get("ada").is_some());
            let store = MemStore::default();
            let target = SessionTarget::resolve(&store, "codex:ada", None).unwrap();
            let out =
                teardown_session(&store, &env(&home), &target, "owner", Caller::Owner, |_| {})
                    .unwrap();
            assert!(out.unregistered);
            let map = if raw.get("entries").is_some() {
                &mut raw["entries"]
            } else {
                &mut raw
            };
            map.as_object_mut().unwrap().remove(key).unwrap();
            assert_eq!(
                serde_json::from_slice::<Value>(&fs::read(&path).unwrap()).unwrap(),
                raw
            );
            let after = RouteTable::load(Some(&path));
            assert_eq!(after.get("bob"), original.get("bob"));
            assert!(after.get("ada").is_none());
        }
    }

    #[test]
    fn teardown_refuses_an_unreadable_private_table_instead_of_assuming_absence() {
        let home = TempDir::new().unwrap();
        let path = home.path().join(".cache/agent-bus/routes.json");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let bytes = br#"{"entries":{"ada":{"unknown":true}}}"#;
        fs::write(&path, bytes).unwrap();
        let store = MemStore::default();
        let target = SessionTarget::resolve(&store, "claude:ada", None).unwrap();
        let err = teardown_session(&store, &env(&home), &target, "owner", Caller::Owner, |_| {
            panic!("unexpected cleanup")
        })
        .unwrap_err();
        assert_eq!(err.status(), 409);
        assert_eq!(fs::read(path).unwrap(), bytes);
        assert!(list_hosted_sessions(&store).unwrap().is_empty());
    }

    #[test]
    fn teardown_and_standalone_registration_share_the_publication_lock() {
        let home = TempDir::new().unwrap();
        let path = webhook_route_file(home.path(), "ada");
        let before = fs::read(&path).unwrap();
        let store = MemStore::default();
        let target = SessionTarget::resolve(&store, "claude:ada", None).unwrap();
        let _writer = lock_standalone_routes(&path).unwrap();
        let err = teardown_session(&store, &env(&home), &target, "owner", Caller::Owner, |_| {
            panic!("unexpected cleanup")
        })
        .unwrap_err();
        assert_eq!(err.status(), 409);
        assert_eq!(fs::read(&path).unwrap(), before);
        assert!(list_hosted_sessions(&store).unwrap().is_empty());
    }

    #[test]
    fn teardown_fences_private_publication_through_archival_and_retirement() {
        let home = TempDir::new().unwrap();
        let store = MemStore::default();
        let env = env(&home);
        spin_up(
            &store,
            &env,
            &req("ada", "assistant", "claude"),
            "owner",
            Caller::Owner,
        )
        .unwrap();
        let path = webhook_route_file(home.path(), "ada");
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path.with_extension("json.deck-lock"))
            .unwrap();
        let check = || assert!(matches!(lock.try_lock(), Err(fs::TryLockError::WouldBlock)));
        let target = SessionTarget::resolve(&store, "claude:ada", None).unwrap();
        let files = RouteFiles::load(env.home_override);
        let out = teardown_session_pinned(
            &store,
            &env,
            files.pin(&target, &files.merged()),
            "owner",
            Caller::Owner,
            check,
            |_, _| check(),
        )
        .unwrap();
        lock.try_lock().unwrap();
        assert!(out.unregistered);
        assert_eq!(
            store.agent_by_name("ada").unwrap().unwrap().status,
            AgentStatus::Retired
        );
    }

    #[test]
    fn teardown_keeps_an_agent_if_a_legacy_writer_publishes_during_archive() {
        let home = TempDir::new().unwrap();
        let store = MemStore::default();
        let env = env(&home);
        spin_up(
            &store,
            &env,
            &req("ada", "assistant", "claude"),
            "owner",
            Caller::Owner,
        )
        .unwrap();
        let path = webhook_route_file(home.path(), "ada");
        let target = SessionTarget::resolve(&store, "claude:ada", None).unwrap();
        let files = RouteFiles::load(env.home_override);
        let successor = VendorRoute::Webhook {
            socket_path: home.path().join("replacement.sock"),
        };
        let out = teardown_session_pinned(
            &store,
            &env,
            files.pin(&target, &files.merged()),
            "owner",
            Caller::Owner,
            || {
                let mut latest = RouteTable::load(Some(&path));
                latest.upsert("ada", successor.clone(), stamp::now());
                latest.save(Some(&path)).unwrap();
            },
            |_, _| {},
        )
        .unwrap();
        assert!(!out.unregistered);
        assert_eq!(
            RouteTable::load(Some(&path)).get("ada").unwrap().route,
            successor
        );
        assert_eq!(
            store.agent_by_name("ada").unwrap().unwrap().status,
            AgentStatus::Active
        );
    }

    #[test]
    fn teardown_accepts_the_target_used_for_prepare_and_preserves_the_handshake_record() {
        let home = TempDir::new().unwrap();
        let store = MemStore::default();
        let env = env(&home);
        spin_up(
            &store,
            &env,
            &req("ada", "assistant", "claude"),
            "owner",
            Caller::Owner,
        )
        .unwrap();
        let target = SessionTarget::resolve(&store, "claude:ada", None).unwrap();
        prepare_decommission(&store, &env, &target, "owner", Caller::Owner).unwrap();
        let torn = teardown_session(&store, &env, &target, "owner", Caller::Owner, |_| {}).unwrap();
        assert!(torn.unregistered);
        let record = find_hosted_session(&store, &["claude:ada"])
            .unwrap()
            .unwrap();
        assert!(record.decommission_prepared_at_ms.is_some());
    }

    #[test]
    fn teardown_only_accepts_the_public_target_that_prepared_an_adoption() {
        let home = TempDir::new().unwrap();
        let store = MemStore::default();
        let env = env(&home);
        register_spun_up_agent(
            &store,
            &req("ada", "assistant", "muse").validate().unwrap(),
            "owner",
        )
        .unwrap();
        let resolve = || {
            SessionTarget::resolve(&store, "one", Some(("one".into(), Some("ada".into())))).unwrap()
        };
        let stale = resolve();
        let target = resolve();
        prepare_decommission(&store, &env, &target, "owner", Caller::Owner).unwrap();
        let reassigned =
            SessionTarget::resolve(&store, "one", Some(("one".into(), Some("bob".into()))))
                .unwrap_err();
        assert_eq!(reassigned.status(), 409);
        let err = teardown_session(&store, &env, &stale, "owner", Caller::Owner, |_| {
            panic!("cleared another preparation")
        })
        .unwrap_err();
        assert_eq!(err.status(), 409);
        teardown_session(&store, &env, &target, "owner", Caller::Owner, |_| {}).unwrap();
    }

    #[test]
    fn teardown_rejects_a_public_target_from_an_earlier_preparation_of_the_same_run() {
        let home = TempDir::new().unwrap();
        let store = MemStore::default();
        let env = env(&home);
        spin_up(
            &store,
            &env,
            &req("ada", "assistant", "muse"),
            "owner",
            Caller::Owner,
        )
        .unwrap();
        let resolve = || SessionTarget::resolve(&store, "muse:ada", None).unwrap();
        let first = resolve();
        prepare_decommission(&store, &env, &first, "owner", Caller::Owner).unwrap();
        let second = resolve();
        prepare_decommission(&store, &env, &second, "owner", Caller::Owner).unwrap();
        let err = teardown_session(&store, &env, &first, "owner", Caller::Owner, |_| {
            panic!("cleared new preparation")
        })
        .unwrap_err();
        assert_eq!(err.status(), 409);
        teardown_session(&store, &env, &second, "owner", Caller::Owner, |_| {}).unwrap();
        let err = teardown_session(&store, &env, &first, "owner", Caller::Owner, |_| {
            panic!("repeated cleanup")
        })
        .unwrap_err();
        assert_eq!(err.status(), 409);
    }

    #[test]
    fn teardown_public_prepared_native_refuses_another_vendor_in_both_phases() {
        for prepare in [true, false] {
            let home = TempDir::new().unwrap();
            let store = MemStore::default();
            let env = env(&home);
            spin_up(
                &store,
                &env,
                &req("ada", "assistant", "claude"),
                "owner",
                Caller::Owner,
            )
            .unwrap();
            let path = home.path().join(".cache/agent-bus/routes.json");
            let mut routes = RouteTable::default();
            routes.upsert(
                "ada",
                VendorRoute::Claude {
                    session_id: "one".into(),
                    pid: 0,
                    socket_path: home.path().join("ada.sock"),
                    key_path: Some(home.path().join("ada.key")),
                },
                stamp::now(),
            );
            routes.save(Some(&path)).unwrap();
            let target = SessionTarget::resolve(&store, "claude:ada", None).unwrap();
            crate::api::stub_prompt_transport(Ok(()));
            prepare_decommission(&store, &env, &target, "owner", Caller::Owner).unwrap();
            let before = list_hosted_sessions(&store).unwrap();
            routes.upsert(
                "ada",
                VendorRoute::Muse {
                    session_id: "one".into(),
                    cwd: None,
                    tmux_target: None,
                    tmux_pane: Some("%12".into()),
                },
                stamp::now(),
            );
            routes.save(Some(&path)).unwrap();
            let native =
                SessionTarget::resolve(&store, "one", Some(("one".into(), Some("ada".into()))))
                    .unwrap();
            crate::api::stub_prompt_transport_with(|| panic!("sent to Muse"));
            let result = if prepare {
                prepare_decommission(&store, &env, &native, "owner", Caller::Owner)
            } else {
                teardown_session(&store, &env, &native, "owner", Caller::Owner, |_| {
                    panic!("cleared a conflicting session")
                })
            };
            assert_eq!(result.unwrap_err().status(), 409);
            assert_eq!(list_hosted_sessions(&store).unwrap(), before);
            assert_eq!(RouteTable::load(Some(&path)).get("ada"), routes.get("ada"));
        }
    }

    #[test]
    fn teardown_public_native_without_vendor_never_selects_an_unrelated_host() {
        for (native, prepare) in [
            ("one", true),
            ("one", false),
            ("ada", false),
            ("claude-one", true),
        ] {
            let home = TempDir::new().unwrap();
            let store = MemStore::default();
            let env = env(&home);
            spin_up(
                &store,
                &env,
                &req("ada", "assistant", "claude"),
                "owner",
                Caller::Owner,
            )
            .unwrap();
            let old = find_hosted_session(&store, &["claude:ada"]).unwrap();
            let mut routes = RouteTable::default();
            routes.upsert(
                "ada",
                VendorRoute::Muse {
                    session_id: native.into(),
                    cwd: None,
                    tmux_target: None,
                    tmux_pane: Some("%11".into()),
                },
                stamp::now(),
            );
            routes
                .save(Some(&home.path().join(".cache/agent-bus/routes.json")))
                .unwrap();
            crate::api::stub_prompt_transport(Ok(()));
            let result =
                SessionTarget::resolve(&store, native, Some((native.into(), Some("ada".into()))))
                    .and_then(|target| {
                        if prepare {
                            prepare_decommission(&store, &env, &target, "owner", Caller::Owner)
                        } else {
                            teardown_session(&store, &env, &target, "owner", Caller::Owner, |key| {
                                assert_ne!(key, "claude:ada")
                            })
                        }
                    });
            match result {
                Ok(out) => assert_eq!(out.session_id, native),
                Err(err) => assert_eq!(err.status(), 409),
            }
            assert_eq!(find_hosted_session(&store, &["claude:ada"]).unwrap(), old);
        }
    }

    #[test]
    fn teardown_unevidenced_target_cannot_claim_an_unprepared_replacement_receipt() {
        let home = TempDir::new().unwrap();
        let store = MemStore::default();
        let env = env(&home);
        let resolve = || SessionTarget::resolve(&store, "muse:ada", None).unwrap();
        let stale = resolve();
        let original = resolve();
        let teardown =
            |target| teardown_session(&store, &env, target, "owner", Caller::Owner, |_| {});
        teardown(&original).unwrap();
        teardown(&original).unwrap();
        assert_eq!(teardown(&stale).unwrap_err().status(), 409);
        spin_up(
            &store,
            &env,
            &req("ada", "assistant", "muse"),
            "owner",
            Caller::Owner,
        )
        .unwrap();
        let replacement = resolve();
        teardown(&replacement).unwrap();
        assert_eq!(teardown(&original).unwrap_err().status(), 409);
    }

    #[test]
    fn teardown_repeating_an_old_qualified_target_never_adopts_a_replacement() {
        let home = TempDir::new().unwrap();
        let store = MemStore::default();
        let env = env(&home);
        spin_up(
            &store,
            &env,
            &req("ada", "assistant", "codex"),
            "owner",
            Caller::Owner,
        )
        .unwrap();
        let path = home.path().join(".cache/agent-bus/routes.json");
        let publish = |id: &str| {
            let mut table = RouteTable::default();
            table.upsert(
                "ada",
                VendorRoute::Codex {
                    thread_id: id.into(),
                    cwd: None,
                },
                stamp::now(),
            );
            table.save(Some(&path)).unwrap();
        };
        publish("one");
        let target = SessionTarget::resolve(&store, "codex:ada", None).unwrap();
        let mut cleared = Vec::new();
        let first = teardown_session(&store, &env, &target, "owner", Caller::Owner, |key| {
            cleared.push(key.to_owned())
        })
        .unwrap();
        assert_eq!(cleared.iter().filter(|key| *key == "one").count(), 1);
        assert!(first.unregistered);
        let completed = SessionTarget::resolve(&store, "codex:ada", None).unwrap();
        let active = register_spun_up_agent(
            &store,
            &req("ada", "assistant", "codex").validate().unwrap(),
            "owner",
        )
        .unwrap();
        publish("two");
        let bytes = fs::read(&path).unwrap();
        for old in [&target, &completed] {
            let repeated = teardown_session(&store, &env, old, "owner", Caller::Owner, |_| {
                panic!("cleared replacement")
            })
            .unwrap();
            assert_eq!(repeated.status, STATUS_DECOMMISSIONED);
            assert!(!repeated.unregistered);
            assert_eq!(fs::read(&path).unwrap(), bytes);
            assert_eq!(store.agent_by_name("ada").unwrap(), Some(active.clone()));
            assert_eq!(
                find_hosted_session(&store, &["codex:ada"]).unwrap(),
                completed.hosted
            );
        }
        // A new spin-up also replaces the hosted record under the same ID.
        // A fast restart may share the original clock tick.
        crate::api::stub_prompt_transport(Err("offline".into()));
        spin_up(
            &store,
            &env,
            &req("ada", "assistant", "codex"),
            "owner",
            Caller::Owner,
        )
        .unwrap();
        let err = teardown_session(&store, &env, &target, "owner", Caller::Owner, |_| {
            panic!("cleared new run")
        })
        .unwrap_err();
        assert_eq!(err.status(), 409);
        let replacement = SessionTarget::resolve(&store, "codex:ada", None).unwrap();
        crate::api::stub_prompt_transport(Ok(()));
        prepare_decommission(&store, &env, &replacement, "owner", Caller::Owner).unwrap();
        let prepared = find_hosted_session(&store, &["codex:ada"]).unwrap();
        let err = teardown_session(&store, &env, &target, "owner", Caller::Owner, |_| {
            panic!("cleared prepared replacement")
        })
        .unwrap_err();
        assert_eq!(err.status(), 409);
        assert_eq!(
            prepare_decommission(&store, &env, &target, "owner", Caller::Owner)
                .unwrap_err()
                .status(),
            409
        );
        assert_eq!(
            find_hosted_session(&store, &["codex:ada"]).unwrap(),
            prepared
        );
        assert_eq!(fs::read(&path).unwrap(), bytes);
    }

    #[test]
    fn teardown_distinguishes_current_and_legacy_entries_for_one_persona() {
        let home = TempDir::new().unwrap();
        let current = home.path().join("current.json");
        let legacy = home.path().join("legacy.json");
        let route = |id: &str| VendorRoute::Codex {
            thread_id: id.into(),
            cwd: None,
        };
        let mut table = RouteTable::default();
        table.upsert("ada", route("one"), At::from_unix_millis(10));
        table.upsert("bob", route("three"), At::from_unix_millis(5));
        table.save(Some(&current)).unwrap();
        let old = r#"{"ada":{"vendor":"codex","thread_id":"two"},"other":{"unrecognized":true}}"#;
        std::fs::write(&legacy, old).unwrap();
        assert_eq!(
            RouteTable::load(Some(&legacy)).get("ada").unwrap().route,
            route("two")
        );
        let store = MemStore::default();
        let target = SessionTarget::resolve(&store, "codex:ada", None).unwrap();
        let files = RouteFiles::from_paths(vec![current.clone(), legacy.clone()], None);
        let merged = files.merged();
        let torn = teardown_session_pinned(
            &store,
            &env(&home),
            files.pin(&target, &merged),
            "owner",
            Caller::Owner,
            || panic!("archived shared registration"),
            |_, _| panic!("cleared queue"),
        )
        .unwrap_err();
        assert_eq!(torn.status(), 409);
        assert_eq!(std::fs::read_to_string(&legacy).unwrap(), old);
        let after = RouteTable::load(Some(&current));
        assert_eq!(after.get("ada"), table.get("ada"));
        assert_eq!(after.get("bob"), table.get("bob"));

        // Even a change to the losing file invalidates this snapshot.
        fs::write(&legacy, old.replace("two", "four")).unwrap();
        let err = files
            .pin(&target, &merged)
            .remove_routes(false)
            .unwrap_err();
        assert_eq!(err.status(), 409);
        assert_eq!(
            RouteTable::load(Some(&legacy)).get("ada").unwrap().route,
            route("four")
        );
    }

    #[test]
    fn teardown_retires_agent_removes_routes_clears_queues_and_is_repeatable() {
        let store = MemStore::default();
        let home = TempDir::new().unwrap();
        let env = env(&home);
        spin_up(
            &store,
            &env,
            &req("felicity", "assistant", "claude"),
            "owner",
            Caller::Owner,
        )
        .unwrap();
        webhook_route_file(home.path(), "felicity");

        let target = SessionTarget::resolve(&store, "claude:felicity", None).unwrap();
        let mut cleared = Vec::new();
        let out = teardown_session(&store, &env, &target, "owner", Caller::Owner, |k| {
            cleared.push(k.to_string())
        })
        .unwrap();
        assert_eq!(out.status, "decommissioned");
        assert!(out.unregistered && out.runtime_stopped && !out.handshake_dispatched);
        assert_eq!(out.prompt, None);
        assert!(cleared.contains(&"claude:felicity".to_string()));
        assert!(cleared.contains(&"felicity".to_string()));

        let routes = home.path().join(".cache/agent-bus/routes.json");
        assert!(RouteTable::load(Some(&routes)).get("felicity").is_none());
        assert_eq!(
            store.agent_by_name("felicity").unwrap().unwrap().status,
            AgentStatus::Retired
        );
        let rec = find_hosted_session(&store, &["felicity"]).unwrap().unwrap();
        assert_eq!(rec.status, "decommissioned");

        teardown_session(&store, &env, &target, "owner", Caller::Owner, |_| {}).unwrap();
    }

    #[test]
    fn teardown_adopts_an_unmanaged_session() {
        let store = MemStore::default();
        let home = TempDir::new().unwrap();
        let target = SessionTarget::resolve(
            &store,
            "claude-abc",
            Some(("claude-abc".into(), Some("Ghost".into()))),
        )
        .unwrap();
        assert_eq!(target.persona, "ghost");
        let out =
            teardown_session(&store, &env(&home), &target, "owner", Caller::Owner, |_| {}).unwrap();
        assert_eq!(out.session_id, "claude-abc");
        let rec = find_hosted_session(&store, &["claude-abc"])
            .unwrap()
            .unwrap();
        assert_eq!(
            (rec.vendor.as_str(), rec.status.as_str(), rec.hosted),
            ("claude", "decommissioned", false)
        );
        assert_eq!(rec.restart_policy, "never");
    }

    #[test]
    fn restart_counts_and_revives_a_prepared_record() {
        let store = MemStore::default();
        let home = TempDir::new().unwrap();
        let env = env(&home);
        spin_up(
            &store,
            &env,
            &req("felicity", "assistant", "claude"),
            "owner",
            Caller::Owner,
        )
        .unwrap();
        let target = SessionTarget::resolve(&store, "claude:felicity", None).unwrap();
        prepare_decommission(&store, &env, &target, "owner", Caller::Owner).unwrap();

        let out = restart_hosted_session(&store, &env, "claude:felicity", "owner").unwrap();
        assert_eq!(out.record.restart_count, 1);
        assert_eq!(out.record.status, "running");
        assert_eq!(out.record.decommission_prepared_at_ms, None);
        assert!(out.prompt.contains("take up residence in FerroLoop/"));
        let out = restart_hosted_session(&store, &env, "felicity", "owner").unwrap();
        assert_eq!(out.record.restart_count, 2);
        assert_eq!(
            restart_hosted_session(&store, &env, "nope", "owner")
                .unwrap_err()
                .status(),
            404
        );
    }

    fn decommissioned_felicity(store: &MemStore, env: &LifecycleEnv<'_>) -> SessionTarget {
        spin_up(
            store,
            env,
            &req("felicity", "assistant", "claude"),
            "owner",
            Caller::Owner,
        )
        .unwrap();
        let target = SessionTarget::resolve(store, "claude:felicity", None).unwrap();
        teardown_session(store, env, &target, "owner", Caller::Owner, |_| {}).unwrap();
        SessionTarget::resolve(store, "claude:felicity", None).unwrap()
    }

    #[test]
    fn restart_and_prepare_of_a_decommissioned_session_conflict_and_change_nothing() {
        let store = MemStore::default();
        let home = TempDir::new().unwrap();
        let env = env(&home);
        let target = decommissioned_felicity(&store, &env);
        let before = find_hosted_session(&store, &["claude:felicity"]).unwrap();

        let err = restart_hosted_session(&store, &env, "claude:felicity", "owner").unwrap_err();
        assert!(matches!(err, LifecycleError::Conflict(_)), "{err}");
        assert_eq!(err.status(), 409);
        let err = prepare_decommission(&store, &env, &target, "owner", Caller::Owner).unwrap_err();
        assert_eq!(err.status(), 409);

        assert_eq!(
            find_hosted_session(&store, &["claude:felicity"]).unwrap(),
            before
        );
        assert_eq!(before.unwrap().status, "decommissioned");
        assert_eq!(
            store.agent_by_name("felicity").unwrap().unwrap().status,
            AgentStatus::Retired
        );
        // Teardown stays repeatable, and spin-up revives the session and its agent.
        teardown_session(&store, &env, &target, "owner", Caller::Owner, |_| {}).unwrap();
        spin_up(
            &store,
            &env,
            &req("felicity", "assistant", "claude"),
            "owner",
            Caller::Owner,
        )
        .unwrap();
        assert_eq!(
            restart_hosted_session(&store, &env, "claude:felicity", "owner")
                .unwrap()
                .record
                .status,
            "running"
        );
    }

    fn register(store: &MemStore, persona: &str, project: &str, role: AgentRole) {
        store
            .register_agent(RegisterAgentArgs {
                display_name: capitalize(persona),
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

    #[test]
    fn idempotent_respin_keeps_the_agents_email_and_extra_areas() {
        let store = MemStore::default();
        let home = TempDir::new().unwrap();
        let env = env(&home);
        register(&store, "felicity", "ferroloop", AgentRole::Assistant);
        spin_up(
            &store,
            &env,
            &req("felicity", "assistant", "claude"),
            "owner",
            Caller::Owner,
        )
        .unwrap();
        let agent = store.agent_by_name("felicity").unwrap().unwrap();
        assert_eq!(agent.email, "felicity@example.org");
        assert_eq!(agent.extra_areas, ["notes"]);
        assert_eq!(agent.status, AgentStatus::Active);

        // A retired agent comes back in its new project, still with its email and extra areas.
        store
            .retire_agent(&agent.id, stamp::now(), "owner")
            .unwrap();
        let mut other = req("felicity", "ui-developer", "claude");
        other.project = "elsewhere".into();
        spin_up(&store, &env, &other, "owner", Caller::Owner).unwrap();
        let agent = store.agent_by_name("felicity").unwrap().unwrap();
        assert_eq!(
            (agent.status, agent.project.as_str(), agent.email.as_str()),
            (AgentStatus::Active, "elsewhere", "felicity@example.org")
        );
        assert_eq!(agent.extra_areas, ["notes"]);
    }

    #[test]
    fn spin_up_of_an_active_agent_in_another_project_or_role_conflicts() {
        let store = MemStore::default();
        let home = TempDir::new().unwrap();
        let env = env(&home);
        register(&store, "jarvis", "ferroloop", AgentRole::LabManager);
        let before = store.agent_by_name("jarvis").unwrap().unwrap();

        let mut other_project = req("jarvis", "lab-manager", "claude");
        other_project.project = "elsewhere".into();
        for r in [
            req("jarvis", "assistant", "claude"),
            req("jarvis", "ui-developer", "codex"),
            other_project,
        ] {
            // The owner reaches the conflict check; a peer is refused earlier (Forbidden), which
            // is covered by the peer_spin_up_* tests.
            let err = spin_up(&store, &env, &r, "owner", Caller::Owner).unwrap_err();
            assert!(matches!(err, LifecycleError::Conflict(_)), "{err}");
        }
        assert_eq!(store.agent_by_name("jarvis").unwrap().unwrap(), before);
        assert!(list_hosted_sessions(&store).unwrap().is_empty());
        assert!(store.get_area("elsewhere").unwrap().is_none());
    }

    fn assert_unmanaged_agent_untouched<S: AgentRegistry + StateStore>(
        store: &S,
        before: &AgentRecord,
    ) {
        assert_eq!(&store.agent_by_name("jarvis").unwrap().unwrap(), before);
        assert!(list_hosted_sessions(store).unwrap().is_empty());
    }

    #[test]
    fn peer_spin_up_of_an_unmanaged_active_agent_is_forbidden_and_changes_nothing() {
        let store = MemStore::default();
        let home = TempDir::new().unwrap();
        let env = env(&home);
        // A live webhook route for jarvis: any prompt delivery would connect to this socket.
        webhook_route_file(home.path(), "jarvis");
        let listener =
            std::os::unix::net::UnixListener::bind(home.path().join("none.sock")).unwrap();
        listener.set_nonblocking(true).unwrap();
        register(&store, "jarvis", "ferroloop", AgentRole::LabManager);
        let before = store.agent_by_name("jarvis").unwrap().unwrap();

        // Same project and role: without the gate this is the idempotent re-spin that hosts it.
        let mut same = req("jarvis", "lab-manager", "claude");
        same.project = "ferroloop".into();
        for r in [same, req("jarvis", "assistant", "codex")] {
            let err = spin_up(&store, &env, &r, "peer", Caller::Peer).unwrap_err();
            assert!(matches!(err, LifecycleError::Forbidden(_)), "{err}");
            assert_eq!(err.status(), 403);
        }
        assert_unmanaged_agent_untouched(&store, &before);
        assert_eq!(
            listener.accept().unwrap_err().kind(),
            std::io::ErrorKind::WouldBlock,
            "no prompt may be delivered"
        );

        // The owner may host it, and keeps its email and extra areas.
        let mut same = req("jarvis", "lab-manager", "claude");
        same.project = "ferroloop".into();
        let out = spin_up(&store, &env, &same, "owner", Caller::Owner).unwrap();
        assert_eq!(out.session_id, "claude:jarvis");
        assert!(
            listener.accept().is_ok(),
            "the owner's spin-up delivers the prompt"
        );
        let after = store.agent_by_name("jarvis").unwrap().unwrap();
        assert_eq!(after.status, AgentStatus::Active);
        assert_eq!(after.email, before.email);
        assert_eq!(after.extra_areas, before.extra_areas);
        assert_eq!(list_hosted_sessions(&store).unwrap().len(), 1);
    }

    #[test]
    fn peer_spin_up_still_works_for_new_retired_and_already_hosted_personas() {
        let store = MemStore::default();
        let home = TempDir::new().unwrap();
        let env = env(&home);

        // A persona with no agent record.
        spin_up(
            &store,
            &env,
            &req("ada", "assistant", "claude"),
            "peer",
            Caller::Peer,
        )
        .unwrap();
        // A re-spin of a session that already has a hosted record.
        spin_up(
            &store,
            &env,
            &req("ada", "assistant", "claude"),
            "peer",
            Caller::Peer,
        )
        .unwrap();
        assert_eq!(list_hosted_sessions(&store).unwrap().len(), 1);

        // A retired agent, whether or not it was ever hosted.
        register(&store, "bob", "ferroloop", AgentRole::Assistant);
        let bob = store.agent_by_name("bob").unwrap().unwrap();
        store.retire_agent(&bob.id, stamp::now(), "owner").unwrap();
        spin_up(
            &store,
            &env,
            &req("bob", "assistant", "claude"),
            "peer",
            Caller::Peer,
        )
        .unwrap();
        assert_eq!(
            store.agent_by_name("bob").unwrap().unwrap().status,
            AgentStatus::Active
        );
        assert_eq!(list_hosted_sessions(&store).unwrap().len(), 2);
    }

    #[test]
    fn respin_preserves_created_at_restart_count_and_runtime_ownership() {
        let store = MemStore::default();
        let home = TempDir::new().unwrap();
        let env = env(&home);
        spin_up(
            &store,
            &env,
            &req("ada", "assistant", "claude"),
            "owner",
            Caller::Owner,
        )
        .unwrap();
        let mut rec = find_hosted_session(&store, &["claude:ada"])
            .unwrap()
            .unwrap();
        rec.restart_count = 3;
        rec.runtime_spawned = true;
        rec.created_at_ms = 1;
        persist_hosted_session(&store, &rec, "owner").unwrap();

        spin_up(
            &store,
            &env,
            &req("ada", "assistant", "claude"),
            "owner",
            Caller::Owner,
        )
        .unwrap();
        let again = find_hosted_session(&store, &["claude:ada"])
            .unwrap()
            .unwrap();
        assert_eq!(
            (
                again.restart_count,
                again.created_at_ms,
                again.runtime_spawned
            ),
            (3, 1, true)
        );
        assert!(again.updated_at_ms > 1);
    }

    #[test]
    fn peer_teardown_of_an_unmanaged_session_is_forbidden_and_changes_nothing() {
        let store = MemStore::default();
        let home = TempDir::new().unwrap();
        let env = env(&home);
        register(&store, "jarvis", "ferroloop", AgentRole::LabManager);
        let routes = webhook_route_file(home.path(), "jarvis");
        let target = SessionTarget::resolve(&store, "claude:jarvis", None).unwrap();
        assert!(target.hosted.is_none());

        let mut cleared = Vec::new();
        let err = teardown_session(&store, &env, &target, "peer", Caller::Peer, |k| {
            cleared.push(k.to_string())
        })
        .unwrap_err();
        assert!(matches!(err, LifecycleError::Forbidden(_)), "{err}");
        assert_eq!(err.status(), 403);
        assert!(cleared.is_empty());
        assert!(RouteTable::load(Some(&routes)).get("jarvis").is_some());
        assert_eq!(
            store.agent_by_name("jarvis").unwrap().unwrap().status,
            AgentStatus::Active
        );
        assert!(list_hosted_sessions(&store).unwrap().is_empty());

        // The owner may adopt it.
        teardown_session(&store, &env, &target, "owner", Caller::Owner, |_| {}).unwrap();
        assert_eq!(
            store.agent_by_name("jarvis").unwrap().unwrap().status,
            AgentStatus::Retired
        );
        assert_eq!(list_hosted_sessions(&store).unwrap().len(), 1);
    }

    #[test]
    fn peer_teardown_of_a_hosted_session_still_works() {
        let store = MemStore::default();
        let home = TempDir::new().unwrap();
        let env = env(&home);
        spin_up(
            &store,
            &env,
            &req("ada", "assistant", "claude"),
            "peer",
            Caller::Peer,
        )
        .unwrap();
        let target = SessionTarget::resolve(&store, "claude:ada", None).unwrap();
        let out = teardown_session(&store, &env, &target, "peer", Caller::Peer, |_| {}).unwrap();
        assert_eq!(out.status, "decommissioned");
        assert_eq!(
            store.agent_by_name("ada").unwrap().unwrap().status,
            AgentStatus::Retired
        );
    }

    #[test]
    fn peer_prepare_of_an_unmanaged_session_is_forbidden_and_adopts_nothing() {
        let store = MemStore::default();
        let home = TempDir::new().unwrap();
        let env = env(&home);
        register(&store, "jarvis", "ferroloop", AgentRole::LabManager);
        let routes = webhook_route_file(home.path(), "jarvis");
        // A live listener on the route's socket would receive any prompt delivered.
        let listener =
            std::os::unix::net::UnixListener::bind(home.path().join("none.sock")).unwrap();
        listener.set_nonblocking(true).unwrap();
        let target = SessionTarget::resolve(&store, "claude:jarvis", None).unwrap();
        assert!(target.hosted.is_none());

        let err = prepare_decommission(&store, &env, &target, "peer", Caller::Peer).unwrap_err();
        assert!(matches!(err, LifecycleError::Forbidden(_)), "{err}");
        assert_eq!(err.status(), 403);
        assert!(list_hosted_sessions(&store).unwrap().is_empty());
        assert!(listener.accept().is_err(), "no prompt may be delivered");
        assert!(RouteTable::load(Some(&routes)).get("jarvis").is_some());
        assert_eq!(
            store.agent_by_name("jarvis").unwrap().unwrap().status,
            AgentStatus::Active
        );
        // The peer cannot reach teardown through an adopted record either.
        let target = SessionTarget::resolve(&store, "claude:jarvis", None).unwrap();
        let err =
            teardown_session(&store, &env, &target, "peer", Caller::Peer, |_| {}).unwrap_err();
        assert_eq!(err.status(), 403);

        // The owner may still adopt it.
        let out = prepare_decommission(&store, &env, &target, "owner", Caller::Owner).unwrap();
        assert_eq!(out.status, "decommissioning");
        assert_eq!(list_hosted_sessions(&store).unwrap().len(), 1);
    }

    /// `claude:ada` hosted and torn down (record decommissioned, agent Retired), then registered
    /// Active again outside the lifecycle, as a resident does after a restart.
    fn stale_ada(store: &MemStore, env: &LifecycleEnv<'_>) {
        spin_up(
            store,
            env,
            &req("ada", "assistant", "claude"),
            "owner",
            Caller::Owner,
        )
        .unwrap();
        let target = SessionTarget::resolve(store, "claude:ada", None).unwrap();
        teardown_session(store, env, &target, "owner", Caller::Owner, |_| {}).unwrap();
        assert_eq!(
            store.agent_by_name("ada").unwrap().unwrap().status,
            AgentStatus::Retired
        );
        store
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
        assert_eq!(
            store.agent_by_name("ada").unwrap().unwrap().status,
            AgentStatus::Active
        );
    }

    #[test]
    fn peer_cannot_use_a_stale_decommissioned_record_to_reach_a_reregistered_agent() {
        let store = MemStore::default();
        let home = TempDir::new().unwrap();
        let env = env(&home);
        stale_ada(&store, &env);
        let agent_before = store.agent_by_name("ada").unwrap().unwrap();
        let record_before = find_hosted_session(&store, &["claude:ada"])
            .unwrap()
            .unwrap();
        assert_eq!(record_before.status, "decommissioned");
        let target = SessionTarget::resolve(&store, "claude:ada", None).unwrap();
        assert!(target.hosted.is_some());

        let err = spin_up(
            &store,
            &env,
            &req("ada", "assistant", "claude"),
            "peer",
            Caller::Peer,
        )
        .unwrap_err();
        assert!(matches!(err, LifecycleError::Forbidden(_)), "{err}");
        assert_eq!(err.status(), 403);
        let err = prepare_decommission(&store, &env, &target, "peer", Caller::Peer).unwrap_err();
        assert!(matches!(err, LifecycleError::Forbidden(_)), "{err}");
        assert_eq!(err.status(), 403);
        let mut cleared = Vec::new();
        let err = teardown_session(&store, &env, &target, "peer", Caller::Peer, |k| {
            cleared.push(k.to_string())
        })
        .unwrap_err();
        assert!(matches!(err, LifecycleError::Forbidden(_)), "{err}");
        assert_eq!(err.status(), 403);
        assert!(cleared.is_empty());

        // Nothing changed: the record, the agent, and the record count.
        assert_eq!(
            find_hosted_session(&store, &["claude:ada"])
                .unwrap()
                .unwrap(),
            record_before
        );
        assert_eq!(store.agent_by_name("ada").unwrap().unwrap(), agent_before);
        assert_eq!(agent_before.status, AgentStatus::Active);
        assert_eq!(list_hosted_sessions(&store).unwrap().len(), 1);

        // The Owner still revives it, keeping the record's history.
        let out = spin_up(
            &store,
            &env,
            &req("ada", "assistant", "claude"),
            "owner",
            Caller::Owner,
        )
        .unwrap();
        assert_eq!(out.status, "running");
        let revived = find_hosted_session(&store, &["claude:ada"])
            .unwrap()
            .unwrap();
        assert_eq!(revived.status, "running");
        assert_eq!(revived.created_at_ms, record_before.created_at_ms);
    }

    #[test]
    fn peer_spin_up_and_repeat_teardown_still_work_on_a_decommissioned_record_with_a_retired_agent()
    {
        let store = MemStore::default();
        let home = TempDir::new().unwrap();
        let env = env(&home);
        let target = decommissioned_felicity(&store, &env);
        let before = find_hosted_session(&store, &["claude:felicity"])
            .unwrap()
            .unwrap();

        // Teardown stays repeatable and harmless for a Peer.
        let out = teardown_session(&store, &env, &target, "peer", Caller::Peer, |_| {}).unwrap();
        assert_eq!(out.status, "decommissioned");
        // Prepare keeps its 409 for a Peer when no Active agent exists.
        let err = prepare_decommission(&store, &env, &target, "peer", Caller::Peer).unwrap_err();
        assert_eq!(err.status(), 409);

        // A Peer spin-up of the persona whose agent is Retired revives it and keeps the history.
        let out = spin_up(
            &store,
            &env,
            &req("felicity", "assistant", "claude"),
            "peer",
            Caller::Peer,
        )
        .unwrap();
        assert_eq!(out.status, "running");
        let after = find_hosted_session(&store, &["claude:felicity"])
            .unwrap()
            .unwrap();
        assert_eq!(after.status, "running");
        assert_eq!(after.created_at_ms, before.created_at_ms);
        assert_eq!(
            store.agent_by_name("felicity").unwrap().unwrap().status,
            AgentStatus::Active
        );
    }

    #[test]
    fn peer_prepare_of_a_hosted_session_still_works() {
        let store = MemStore::default();
        let home = TempDir::new().unwrap();
        let env = env(&home);
        spin_up(
            &store,
            &env,
            &req("ada", "assistant", "claude"),
            "peer",
            Caller::Peer,
        )
        .unwrap();
        let target = SessionTarget::resolve(&store, "claude:ada", None).unwrap();
        let out = prepare_decommission(&store, &env, &target, "peer", Caller::Peer).unwrap();
        assert_eq!(out.status, "decommissioning");
        assert!(out.prompt.is_some());
    }

    #[test]
    fn teardown_clears_queues_under_the_discovered_id_of_a_hosted_session() {
        let store = MemStore::default();
        let home = TempDir::new().unwrap();
        let env = env(&home);
        spin_up(
            &store,
            &env,
            &req("ada", "assistant", "claude"),
            "owner",
            Caller::Owner,
        )
        .unwrap();
        let target = SessionTarget::resolve(
            &store,
            "claude:ada",
            Some(("claude-xyz".into(), Some("Ada".into()))),
        )
        .unwrap();
        assert!(target.hosted.is_some());
        assert_eq!(target.discovered_id, "claude-xyz");
        let mut cleared = Vec::new();
        teardown_session(&store, &env, &target, "owner", Caller::Owner, |k| {
            cleared.push(k.to_string())
        })
        .unwrap();
        for key in ["claude:ada", "claude-xyz", "ada"] {
            assert!(cleared.contains(&key.to_string()), "{key}: {cleared:?}");
        }
        let mut distinct = cleared.clone();
        distinct.sort();
        distinct.dedup();
        assert_eq!(distinct.len(), cleared.len(), "keys repeat: {cleared:?}");
    }

    #[test]
    fn target_keys_are_distinct_even_when_equal_ids_are_not_adjacent() {
        let target = SessionTarget {
            raw_id: "ada".into(),
            session_id: "claude:ada".into(),
            persona: "ada".into(),
            discovered_id: "claude:ada".into(),
            hosted: None,
            preparation_id: String::new(),
        };
        assert_eq!(target.keys(), vec!["claude:ada", "ada"]);
    }

    #[test]
    fn a_malformed_session_id_is_rejected_before_any_side_effect() {
        let store = MemStore::default();
        let home = TempDir::new().unwrap();
        let routes = webhook_route_file(home.path(), "ada");
        for raw in ["claude:Foo Bar", "claude:", "a/b", "1abc"] {
            let err = SessionTarget::resolve(&store, raw, None).unwrap_err();
            assert!(matches!(err, LifecycleError::Invalid(_)), "{raw}: {err}");
            assert_eq!(err.status(), 400);
        }
        let err = SessionTarget::resolve(
            &store,
            "claude-abc",
            Some(("claude-abc".into(), Some("Bad Name".into()))),
        )
        .unwrap_err();
        assert_eq!(err.status(), 400);
        assert!(RouteTable::load(Some(&routes)).get("ada").is_some());
        assert!(list_hosted_sessions(&store).unwrap().is_empty());
    }

    #[test]
    fn teardown_lookup_failure_happens_before_side_effects() {
        // A target built by hand with an unusable persona still fails before queues or routes change.
        let store = MemStore::default();
        let home = TempDir::new().unwrap();
        let env = env(&home);
        let target = SessionTarget {
            raw_id: "claude:Bad Name".into(),
            session_id: "claude:Bad Name".into(),
            persona: "bad name".into(),
            discovered_id: "claude:Bad Name".into(),
            hosted: None,
            preparation_id: String::new(),
        };
        let mut cleared = Vec::new();
        let err = teardown_session(&store, &env, &target, "owner", Caller::Owner, |k| {
            cleared.push(k.to_string())
        })
        .unwrap_err();
        assert_eq!(err.status(), 500);
        assert!(cleared.is_empty());
        assert!(list_hosted_sessions(&store).unwrap().is_empty());
    }

    #[test]
    fn a_vendor_qualified_id_never_matches_another_vendors_record() {
        let store = MemStore::default();
        let home = TempDir::new().unwrap();
        let env = env(&home);
        spin_up(
            &store,
            &env,
            &req("ada", "assistant", "claude"),
            "owner",
            Caller::Owner,
        )
        .unwrap();

        let id_of = |raw: &str| {
            SessionTarget::resolve(&store, raw, None)
                .unwrap()
                .hosted
                .map(|r| r.session_id)
        };
        assert_eq!(id_of("claude:ada").as_deref(), Some("claude:ada"));
        assert_eq!(id_of("ada").as_deref(), Some("claude:ada"));
        assert_eq!(id_of("codex:ada"), None);
        assert!(
            find_hosted_session(&store, &["codex:ada"])
                .unwrap()
                .is_none()
        );
        assert_eq!(
            restart_hosted_session(&store, &env, "codex:ada", "owner")
                .unwrap_err()
                .status(),
            404
        );
        // A discovered session of a vendor with a record still maps onto it by persona.
        let found = SessionTarget::resolve(
            &store,
            "claude-abc",
            Some(("claude-abc".into(), Some("Ada".into()))),
        )
        .unwrap();
        assert_eq!(found.session_id, "claude:ada");

        // With both vendors present each id resolves to its own record, and the exact id wins
        // over a persona key listed before it.
        spin_up(
            &store,
            &env,
            &req("ada", "assistant", "codex"),
            "owner",
            Caller::Owner,
        )
        .unwrap();
        assert_eq!(id_of("codex:ada").as_deref(), Some("codex:ada"));
        assert_eq!(id_of("claude:ada").as_deref(), Some("claude:ada"));
        assert_eq!(
            find_hosted_session(&store, &["ada", "codex:ada"])
                .unwrap()
                .unwrap()
                .session_id,
            "codex:ada"
        );
    }

    #[test]
    fn teardown_keeps_a_tmux_session_that_another_hosted_session_shares() {
        let store = MemStore::default();
        let home = TempDir::new().unwrap();
        let env = env(&home);
        spin_up(
            &store,
            &env,
            &req("ada", "assistant", "claude"),
            "owner",
            Caller::Owner,
        )
        .unwrap();
        spin_up(
            &store,
            &env,
            &req("ada", "assistant", "codex"),
            "owner",
            Caller::Owner,
        )
        .unwrap();
        let set_spawned = |id: &str, spawned: bool| {
            let mut rec = find_hosted_session(&store, &[id]).unwrap().unwrap();
            rec.runtime_spawned = spawned;
            persist_hosted_session(&store, &rec, "owner").unwrap();
        };
        let spawned = |id: &str| {
            find_hosted_session(&store, &[id])
                .unwrap()
                .unwrap()
                .runtime_spawned
        };
        // `claude:ada` opened the shared tmux session `Ada`.
        set_spawned("claude:ada", true);

        let target = SessionTarget::resolve(&store, "claude:ada", None).unwrap();
        let out = teardown_session(&store, &env, &target, "owner", Caller::Owner, |_| {}).unwrap();
        assert_eq!(out.status, "decommissioned");
        assert!(!out.runtime_stopped, "the shared session is still running");
        // Ownership moved to the surviving session, which stops it in its turn.
        assert!(!spawned("claude:ada") && spawned("codex:ada"));
        let repeated = teardown_session(&store, &env, &target, "owner", Caller::Owner, |_| {
            panic!("repeated cleanup")
        })
        .unwrap();
        assert!(!repeated.runtime_stopped);
        assert_eq!(
            find_hosted_session(&store, &["codex:ada"])
                .unwrap()
                .unwrap()
                .status,
            "running"
        );

        let target = SessionTarget::resolve(&store, "codex:ada", None).unwrap();
        let out = teardown_session(&store, &env, &target, "owner", Caller::Owner, |_| {}).unwrap();
        assert!(out.runtime_stopped);
        assert!(spawned("codex:ada"));
    }

    #[test]
    fn teardown_stops_the_tmux_session_when_the_other_sharer_is_decommissioned() {
        let store = MemStore::default();
        let home = TempDir::new().unwrap();
        let env = env(&home);
        spin_up(
            &store,
            &env,
            &req("ada", "assistant", "claude"),
            "owner",
            Caller::Owner,
        )
        .unwrap();
        spin_up(
            &store,
            &env,
            &req("ada", "assistant", "codex"),
            "owner",
            Caller::Owner,
        )
        .unwrap();
        let other = SessionTarget::resolve(&store, "codex:ada", None).unwrap();
        teardown_session(&store, &env, &other, "owner", Caller::Owner, |_| {}).unwrap();
        let mut rec = find_hosted_session(&store, &["claude:ada"])
            .unwrap()
            .unwrap();
        rec.runtime_spawned = true;
        persist_hosted_session(&store, &rec, "owner").unwrap();

        let target = SessionTarget::resolve(&store, "claude:ada", None).unwrap();
        let out = teardown_session(&store, &env, &target, "owner", Caller::Owner, |_| {}).unwrap();
        // Spawning is off in tests, so the stop is reported without a real `tmux` call.
        assert!(out.runtime_stopped);
        assert!(
            find_hosted_session(&store, &["claude:ada"])
                .unwrap()
                .unwrap()
                .runtime_spawned
        );
    }

    #[test]
    fn mode_parsing_accepts_only_prepare_and_teardown() {
        assert_eq!(
            DecommissionMode::parse(" Prepare ").unwrap(),
            DecommissionMode::Prepare
        );
        assert_eq!(
            DecommissionMode::parse("teardown").unwrap(),
            DecommissionMode::Teardown
        );
        for bad in ["", "clear", "stop"] {
            assert_eq!(DecommissionMode::parse(bad).unwrap_err().status(), 400);
        }
    }

    #[test]
    fn hosted_session_slugs_stay_one_to_one_with_session_ids() {
        // The slug turns `:` into `-`, so `a:b-c` and `a-b:c` would share one record if a vendor
        // name could hold a `-`. Vendors are fixed, so this holds only while none does.
        for vendor in SPIN_UP_VENDORS {
            assert!(
                !vendor.contains(['-', ':']),
                "vendor `{vendor}` would let two session ids share one hosted-session record"
            );
        }
        let mut seen = std::collections::BTreeMap::new();
        for vendor in SPIN_UP_VENDORS {
            for persona in ["a", "a-b", "claude-a", "codex-a-b", "x1"] {
                let id = format!("{vendor}:{persona}");
                let slug = hosted_session_slug(&id);
                if let Some(other) = seen.insert(slug.clone(), id.clone()) {
                    panic!("`{id}` and `{other}` share the slug `{slug}`");
                }
            }
        }
    }

    // ---- audit 2026-10-30 regressions ----

    fn hosted_record(
        vendor: &str,
        persona: &str,
        status: &str,
        spawned: bool,
    ) -> HostedSessionRecord {
        HostedSessionRecord {
            session_id: format!("{vendor}:{persona}"),
            persona: persona.into(),
            project: "FerroLoop".into(),
            role: "assistant".into(),
            vendor: vendor.into(),
            model: None,
            node_id: DEFAULT_NODE_ID.into(),
            hosted: true,
            status: status.into(),
            restart_policy: "on-failure".into(),
            restart_count: 0,
            tmux_target: Some(format!("{}:{vendor}", capitalize(persona))),
            cwd: None,
            hydration_dispatched: false,
            runtime_spawned: spawned,
            created_at_ms: 1,
            updated_at_ms: 1,
            decommission_prepared_at_ms: None,
            run: None,
        }
    }

    #[test]
    fn command_succeeds_within_reports_exit_status_and_kills_a_wedged_command() {
        let t = Duration::from_secs(5);
        assert!(command_succeeds_within(&mut Command::new("true"), t));
        assert!(!command_succeeds_within(&mut Command::new("false"), t));
        assert!(!command_succeeds_within(
            &mut Command::new("fl-no-such-binary-for-test"),
            t
        ));
        let started = Instant::now();
        let mut hung = Command::new("sleep");
        hung.arg("60");
        assert!(!command_succeeds_within(
            &mut hung,
            Duration::from_millis(200)
        ));
        assert!(
            started.elapsed() < Duration::from_secs(10),
            "a wedged tmux must not hold the store guard"
        );
    }

    #[test]
    fn respin_of_a_decommissioned_record_does_not_inherit_runtime_ownership() {
        let home = TempDir::new().unwrap();
        let store = MemStore::default();
        // The tmux session this record owned was stopped by the teardown. Whatever tmux session
        // bears the name now belongs to someone else, and a later teardown must not kill it.
        persist_hosted_session(
            &store,
            &hosted_record("claude", "ada", STATUS_DECOMMISSIONED, true),
            "owner",
        )
        .unwrap();
        spin_up(
            &store,
            &env(&home),
            &req("ada", "assistant", "claude"),
            "owner",
            Caller::Owner,
        )
        .unwrap();
        let rec = find_hosted_session(&store, &["claude:ada"])
            .unwrap()
            .unwrap();
        assert_eq!(rec.status, STATUS_RUNNING);
        assert!(!rec.runtime_spawned);
    }

    #[test]
    fn respin_of_a_live_record_keeps_runtime_ownership() {
        let home = TempDir::new().unwrap();
        let store = MemStore::default();
        persist_hosted_session(
            &store,
            &hosted_record("claude", "ada", STATUS_RUNNING, true),
            "owner",
        )
        .unwrap();
        spin_up(
            &store,
            &env(&home),
            &req("ada", "assistant", "claude"),
            "owner",
            Caller::Owner,
        )
        .unwrap();
        let rec = find_hosted_session(&store, &["claude:ada"])
            .unwrap()
            .unwrap();
        assert!(rec.runtime_spawned);
    }

    #[test]
    fn bare_persona_prefers_a_live_record_over_a_decommissioned_sibling() {
        let store = MemStore::default();
        // `claude:ada` sorts first, but it is history; `codex:ada` is the live session.
        persist_hosted_session(
            &store,
            &hosted_record("claude", "ada", STATUS_DECOMMISSIONED, false),
            "owner",
        )
        .unwrap();
        persist_hosted_session(
            &store,
            &hosted_record("codex", "ada", STATUS_RUNNING, false),
            "owner",
        )
        .unwrap();
        let found = find_hosted_session(&store, &["ada"]).unwrap().unwrap();
        assert_eq!(found.session_id, "codex:ada");
        // An exact id still reaches the decommissioned record.
        let exact = find_hosted_session(&store, &["claude:ada"])
            .unwrap()
            .unwrap();
        assert_eq!(exact.status, STATUS_DECOMMISSIONED);
        // With only decommissioned matches the first one is still returned.
        persist_hosted_session(
            &store,
            &hosted_record("codex", "ada", STATUS_DECOMMISSIONED, false),
            "owner",
        )
        .unwrap();
        let found = find_hosted_session(&store, &["ada"]).unwrap().unwrap();
        assert_eq!(found.session_id, "claude:ada");
    }

    #[test]
    fn bare_persona_with_two_live_records_resolves_to_the_first_by_session_id() {
        // Open finding A4: the pick is deterministic but not the caller's choice. Pinned so a
        // change to ambiguity handling is deliberate.
        let store = MemStore::default();
        for vendor in ["codex", "claude"] {
            persist_hosted_session(
                &store,
                &hosted_record(vendor, "ada", STATUS_RUNNING, false),
                "owner",
            )
            .unwrap();
        }
        let found = find_hosted_session(&store, &["ada"]).unwrap().unwrap();
        assert_eq!(found.session_id, "claude:ada");
    }

    #[test]
    fn spin_up_rejects_hostile_persona_and_text_fields() {
        let ok = req("ada", "assistant", "claude");
        assert!(ok.validate().is_ok());
        for persona in [
            "-tfoo",         // would read as a tmux option
            "ada\0",         // NUL
            "ada\nlead",     // newline
            "ada lead",      // inner space
            "ada;rm",        // shell metacharacter
            "ada/../x",      // path separators
            "\u{ff41}da",    // full-width letter
            "ad\u{430}",     // Cyrillic homoglyph
            "Ada",           // upper case
            "9ada",          // leading digit
            &"a".repeat(37), // one over the slug budget
        ] {
            let bad = SpinUpRequest {
                persona: persona.into(),
                ..ok.clone()
            };
            assert!(
                bad.validate().is_err(),
                "persona {persona:?} must be refused"
            );
        }
        for (field, bad) in [
            (
                "cwd",
                SpinUpRequest {
                    cwd: Some("/tmp\n-x".into()),
                    ..ok.clone()
                },
            ),
            (
                "cwd",
                SpinUpRequest {
                    cwd: Some("/tmp/\0x".into()),
                    ..ok.clone()
                },
            ),
            (
                "model",
                SpinUpRequest {
                    model: Some("m\u{1b}[2J".into()),
                    ..ok.clone()
                },
            ),
            (
                "node_id",
                SpinUpRequest {
                    node_id: Some("../etc".into()),
                    ..ok.clone()
                },
            ),
            (
                "node_id",
                SpinUpRequest {
                    node_id: Some("n".repeat(65)),
                    ..ok.clone()
                },
            ),
        ] {
            assert!(bad.validate().is_err(), "{field} must be refused");
        }
    }

    #[test]
    fn a_hostile_or_oversized_session_id_is_rejected_before_any_side_effect() {
        let store = MemStore::default();
        for raw in [
            "claude:../../etc".to_string(),
            "claude:ada\0".to_string(),
            "claude:-x".to_string(),
            format!("claude:{}", "a".repeat(1024 * 1024)),
        ] {
            let err = SessionTarget::resolve(&store, &raw, None).unwrap_err();
            assert!(matches!(err, LifecycleError::Invalid(_)), "{err:?}");
        }
        assert!(list_hosted_sessions(&store).unwrap().is_empty());
    }
}
