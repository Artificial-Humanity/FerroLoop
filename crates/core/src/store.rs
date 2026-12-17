use crate::agent::{
    AgentRecord, AgentRegistrationPolicy, AgentStatus, AreaRecord, RegisterAgentArgs, RegistryEvent,
};
use crate::at::At;
use crate::decision::{Decision, Flushed};
use crate::escalation::EscalationFault;
use crate::fault::LedgerFault;
pub use crate::ferrowire::WireQueueGuardArm;
use crate::ferrowire::{
    DeliveryReceipt, DeliveryStatus, SendWireArgs, ThreadId, WireDeliveryAdmission,
    WireDeliveryClaim, WireDeliveryClaimGuard, WireDeliveryRuntime, WireFilter, WireImportReport,
    WireInboxItem, WireMessage, WireQueueGuardEvidence, WireQueueGuardQuery,
};
use crate::finding::Finding;
use crate::ids::{
    AgentId, FindingId, GateId, Kind, MessageId, ProjectId, RecordId, RevisionId, StateId,
    WorkflowId, WorkflowRunId,
};
use crate::iri::Iri;
use crate::log::{Attempt, GateRun};
use crate::model::{GateDef, GateKind, Project, Record, Selector, State, Transition};
use crate::routing::{ForeignRecord, RoutingFault};
use crate::state::{
    MemoryLifecycle, StateConcern, StateConflict, StateEntry, StateRevision, StateScope,
    StateSyncCursor, UpsertStateArgs,
};
use crate::workflow::{WorkflowDef, WorkflowRun};
use std::{
    borrow::Cow,
    collections::{BTreeMap, BTreeSet},
};

pub fn check_wire_queue_guard_batch(len: usize) -> Result<(), StoreError> {
    if len > crate::ferrowire::WIRE_QUEUE_GUARD_BATCH_LIMIT {
        return Err(StoreError::InvalidState(format!(
            "too many Wire queue guard keys (limit {})",
            crate::ferrowire::WIRE_QUEUE_GUARD_BATCH_LIMIT,
        )));
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error(
        "supervisor registration requires an authenticated Owner; register a member first and use the Hub's Recast action, or have the Owner spin up the seat in the Hub"
    )]
    SupervisorRegistrationRequiresOwner,
    #[error(
        "supervisor retirement requires an authenticated Owner; decommission the seat in the Hub"
    )]
    SupervisorRetirementRequiresOwner,
    #[error("no such gate: {0}")]
    NoSuchGate(GateId),
    #[error("no such record: {0}")]
    NoSuchRecord(RecordId),
    #[error("no such finding: {0}")]
    NoSuchFinding(FindingId),
    /// ⚠ This store never held the id. It did not look anywhere else, so this
    /// is never "not found" — `searched` says exactly where it looked. An
    /// EMPTY `searched` means there was no store to look in at all, and the
    /// message says so rather than printing an empty list that reads like a
    /// search that ran.
    #[error(
        "no store holds {id} ({})",
        if searched.is_empty() {
            "no store exists yet, so there was nothing to search".to_string()
        } else {
            format!("searched: {}", searched.join(", "))
        }
    )]
    NotOwned { id: Iri, searched: Vec<String> },
    /// ⚠ The store holds `id`, but as a different kind of item than the
    /// method needs — a gate's IRI passed where a project is expected. This
    /// is neither "nothing there" (an empty list would claim the store
    /// looked at the right item and found nothing) nor `NotOwned` (the store
    /// does hold it).
    #[error(
        "{id} is a {} in this store, not a {}, so it cannot be used where a {} is needed",
        found.as_wire(),
        expected.as_wire(),
        expected.as_wire()
    )]
    WrongKind {
        id: Iri,
        expected: Kind,
        found: Kind,
    },
    #[error("{0} already exists; an insert never overwrites")]
    AlreadyExists(Iri),
    /// ⚠ The item belongs to a project this store imported from a manifest
    /// (GitHub tracker spec §4.2). Its definition is authored elsewhere, and
    /// a local edit would make this copy disagree with the manifest every
    /// other reader resolves.
    #[error(
        "{id}'s project was imported from a manifest, so this store cannot {action} it. \
         Change it in the store that authors the project, run `fl manifest export` there, \
         commit, then run `fl manifest import` here."
    )]
    Imported { id: Iri, action: &'static str },
    #[error("backend failure: {0}")]
    Backend(String),
    /// Caller-supplied provider/session data failed validation (maps to HTTP 400 in hub).
    #[error("{0}")]
    ProviderValidation(String),
    /// ⚠ The write committed and is durable at `seq`, but the sync adapter
    /// (`WriteThrough`) has not received it: `cause` is the adapter's error,
    /// for this commit's batch or for an older one still queued ahead of it.
    /// The batch stays pending until a flush sends it. This is never "not
    /// committed": retrying the write would apply it a second time.
    #[error("committed at seq {seq} (durable), not yet delivered to the sync adapter: {cause}")]
    Undelivered {
        seq: u64,
        #[source]
        cause: Box<StoreError>,
    },
    /// An error another process raised, carried here as its own message: a
    /// FerroStore server's [`StoreError::Undelivered`] cause, rebuilt by its
    /// client. The words are the server's; the kind is not kept.
    #[error("{0}")]
    Relayed(String),
    /// ⚠ The store could not be reached at all. This is "didn't look", and it
    /// must never read as an empty store.
    #[error("the store at {store} could not be opened: {cause}")]
    Unreachable { store: String, cause: String },
    #[error("{}", format_version_message(*found, *oldest, *newest))]
    FormatVersion {
        found: Option<u64>,
        oldest: u64,
        newest: u64,
    },
    /// ⚠ A FerroStore file whose container a newer fl wrote: a superblock names
    /// a container version, an engine or an incompatible feature bit this build
    /// does not know. The file is not damaged, and this build neither reads nor
    /// writes it. `store` is the file's path, or empty when the caller had none.
    #[error(
        "{}",
        container_format_message(store, *found, *engine, *unknown_incompat, *newest)
    )]
    ContainerFormat {
        store: String,
        found: u32,
        engine: u32,
        unknown_incompat: u64,
        newest: u32,
    },
    /// ⚠ A stored record could not be read back into its type. This is what a
    /// wire-format change looks like from the other side, so the message names
    /// that cause and the remedy — a refusal that only reports serde's
    /// complaint tells the reader what broke but not what to do.
    #[error(
        "a stored record could not be read: {0}. \
         Two things produce this and the message cannot tell them apart. \
         Either the store was written by a version of this tool whose wire \
         format has since changed — there is no migration, so start a new \
         store or keep using the version that wrote this one — or the stored \
         bytes are damaged, in which case restore the file from a backup."
    )]
    Decode(String),
    /// ⚠ The store holds `to`, but not as the kind of item `from` expects. A
    /// reference that never resolves is one failure; a reference that once
    /// resolved and now points at the wrong kind is a different one, and the
    /// difference matters to whoever is debugging it.
    #[error(
        "{from} refers to {to}, which is dangling: the store holds that id, but not as this kind of item"
    )]
    Dangling { from: String, to: Iri },
    /// ⚠ The owner deleted the item (a GitHub issue answered 410). "It was
    /// here and is gone" is not "no such item".
    #[error(
        "{0} was deleted where it was held, so nothing can be read or written through it. If \
         it should still exist, raise it again: fl keeps no copy of it."
    )]
    Deleted(Iri),
    /// ⚠ fl's own record of an item disagrees with the item's visible state
    /// (GitHub tracker spec §3.4). fl adopts neither side silently.
    #[error(
        "{id} is diverged: {detail}. Run `fl github repair {id} --by <name>` to rewrite its \
         labels and status from fl's record — or, if the issue was never fl's, remove its fl \
         labels."
    )]
    Diverged { id: Iri, detail: String },
    /// ⚠ Another actor wrote the item while fl wrote it (spec §3.3). That
    /// write has landed, and fl's may have overwritten part of it.
    #[error(
        "{id} was changed by another actor while fl wrote it: {detail}. Read it again, check \
         it, and retry."
    )]
    Conflict { id: Iri, detail: String },
    /// ⚠ One entry id, two contents: this machine's copy and the shared
    /// ledger's (GitHub ledger spec §2.5). An entry never changes once it is
    /// written, so one of the two was altered afterwards.
    #[error(
        "{id} is recorded differently on this machine and in the shared ledger: {detail}. An \
         entry never changes once it is written, so one copy was altered afterwards, and fl \
         uses neither. Find out who changed it before trusting either copy."
    )]
    Tampered { id: Iri, detail: String },
    /// ⚠ A ledger's anchor — its branch's first commit — never changes
    /// (GitHub ledger spec §3.5).
    #[error(
        "the GitHub ledger of repository node {node_id} is anchored at commit {held}, and this \
         names {found}. A ledger's first commit never changes: a different one means the ledger \
         was deleted and created again, or the manifest was edited. Find out which before \
         trusting either."
    )]
    LedgerRootChanged {
        node_id: String,
        held: String,
        found: String,
    },
    /// ⚠ The cut-over is recorded once, when a repository's GitHub ledger
    /// is switched on (spec §2.1): moving it would strand every entry
    /// recorded between the two.
    #[error(
        "the GitHub ledger of repository node {node_id} was switched on at {held}, and this \
         names {found}. The cut-over never moves: entries between the two would never be \
         published. Keep the recorded one."
    )]
    CutoverChanged {
        node_id: String,
        held: Iri,
        found: Iri,
    },
    /// The id names something that exists but that fl did not create.
    #[error(
        "{id} is {what}, not an item fl created, so fl neither reads nor changes it. Name an \
         fl record or finding instead."
    )]
    NotAnFlItem { id: Iri, what: String },
    /// ⚠ The item moved out of the store that owned it (a transferred issue).
    #[error(
        "{id} was moved to {to}, outside the repository this tracker binds. Bind that \
         repository, or raise the item again here."
    )]
    Moved { id: Iri, to: String },
    /// ⚠ Reported, never waited out in silence (spec §7).
    #[error("GitHub's rate limit is spent until {reset}. Retry after that time.")]
    RateLimited { reset: String },
    /// ⚠ The configured name now reaches another repository (spec §2.4).
    #[error(
        "`{name}` now reaches a different repository (node {found}) from the one this \
         tracker is bound to (node {bound}). Correct the `github` binding in config.toml; \
         fl refuses every read and write until then."
    )]
    RepositoryReplaced {
        name: String,
        bound: String,
        found: String,
    },
    /// A credential is missing or refused. There is no fallback source.
    #[error("no usable GitHub credential: {0}")]
    Credential(String),
    /// ⚠ Spec §6: a security finding is written only where the public
    /// cannot read it.
    #[error(
        "refused: a security finding cannot be written to {repo}, whose visibility is \
         `{visibility}`. Use a local tracker for it, or bind a private repository."
    )]
    SecurityNotPrivate { repo: String, visibility: String },
    /// ⚠ The shared ledger is not there, or not as fl wrote it (GitHub
    /// ledger spec §3.5, §7).
    #[error(transparent)]
    Ledger(#[from] LedgerFault),
    /// ⚠ The routing tracker refused (routing spec §4).
    #[error(transparent)]
    Routing(#[from] RoutingFault),
    /// ⚠ The item is marked escalating (routing spec §3.3 step 1, §3.6): the
    /// escalation is moving its one live copy to GitHub, so a local write
    /// could be lost. `to_finish` is `fl <kind> escalate <id>`.
    #[error(
        "{id} is marked escalating, so this store refuses to change it. Run `{to_finish}` to \
         finish the escalation, or `{to_finish} --abandon` to stop it"
    )]
    Escalating { id: Iri, to_finish: String },
    /// ⚠ The item was escalated (routing spec §3.6): the store holds only its
    /// tombstone, which the router follows to `to`.
    #[error(
        "{from} was escalated to GitHub and is now {to}. Read and change it there: this store \
         keeps only its tombstone"
    )]
    Escalated { from: Iri, to: Iri },
    /// ⚠ The escalation refused (routing spec §3.2, §4).
    #[error(transparent)]
    Escalation(#[from] EscalationFault),
    /// ⚠ A decision may rest only on entries it publishes or that are
    /// already published (ruling 8).
    #[error(
        "decision {decision} rests on {entry}, which is neither being published nor published. \
         A run tied to no record, one recorded before the GitHub ledger was switched on, or one \
         tied to another repository's record stays local, so a decision cannot rest on it. \
         Nothing was published."
    )]
    RestsOnLocalEntry { decision: Iri, entry: Iri },
    /// ⚠ Others appended to the ledger before each of fl's tries landed
    /// (GitHub ledger spec §3.2 step 5). Nothing was lost.
    #[error(
        "{store} was appended to by someone else before each of fl's {tries} tries could land, \
         so fl's own append did not. Nothing was lost; retry"
    )]
    Contended { store: String, tries: u32 },
    #[error(
        "agent `{name_key}` is already registered as {existing_id} (status: {}); \
         confirm with the owner whether you are resuming/replacing that agent before passing `--replace`",
        status.as_wire()
    )]
    AgentCollision {
        name_key: String,
        existing_id: AgentId,
        status: AgentStatus,
    },
    #[error(
        "project `{project}` already has an active lead (`{lead_name}`, {lead_id}); \
         confirm with the owner before passing `--replace`"
    )]
    LeadTaken {
        project: String,
        lead_name: String,
        lead_id: AgentId,
    },
    #[error(
        "no such area `{0}` in registry (pass `--create-area` or run `fl agent area set` first)"
    )]
    NoSuchArea(String),
    #[error("no such agent: {0}")]
    NoSuchAgent(String),
    #[error("no such state entry: {0}")]
    NoSuchState(String),
    #[error(
        "state entry {entry_id} has an unresolved conflict between local revision {local_head} and remote revision {remote_head}; \
         run `fl state resolve {entry_id} --keep <revision-id> --by <author>` first"
    )]
    StateConflict {
        entry_id: StateId,
        local_head: RevisionId,
        remote_head: RevisionId,
    },
    #[error(
        "refused: state entry {0} carries sensitive history and cannot be synced to a non-private state target (`private = true` is required in config.toml)"
    )]
    SensitiveDisclosure(StateId),
    #[error("invalid state operation: {0}")]
    InvalidState(String),
    #[error("no such wire message: {0}")]
    MessageNotFound(MessageId),
    #[error(
        "wire message {id} is recorded differently on this machine and in the incoming batch: {detail}. \
         A wire message never changes once sent."
    )]
    WireMessageTampered { id: MessageId, detail: String },
    #[error("no such workflow: {0}")]
    NoSuchWorkflow(String),
    #[error("no such workflow run: {0}")]
    NoSuchWorkflowRun(String),
    #[error("invalid workflow operation: {0}")]
    InvalidWorkflow(String),
}

/// Follow a stored reference. `Ok(None)` from the owning store means the
/// reference points at nothing of this kind: dangling. `NotOwned` passes
/// through unchanged — "no store holds it" is not the same as "gone".
pub fn follow<T>(
    from: &str,
    to: &Iri,
    got: Result<Option<T>, StoreError>,
) -> Result<T, StoreError> {
    match got {
        Ok(Some(t)) => Ok(t),
        Ok(None) => Err(StoreError::Dangling {
            from: from.to_string(),
            to: to.clone(),
        }),
        Err(e) => Err(e),
    }
}

/// `FormatVersion`'s message. A store from a NEWER fl is not damaged and
/// needs no new store: importing a manifest that carries a ledger root, for
/// one, raises a store to format 4, and the remedy on an older build is to
/// upgrade.
fn format_version_message(found: Option<u64>, oldest: u64, newest: u64) -> String {
    match found {
        Some(v) if v > newest => format!(
            "the store holds format {v}, which a newer fl wrote, and this version of fl reads \
             formats {oldest} to {newest}. Upgrade fl to open it: nothing is wrong with the store."
        ),
        _ => format!(
            "the store holds format {}, and this version of fl reads formats {oldest} to \
             {newest}. There is no migration: start a new store, or keep using the version of fl \
             that wrote this one.",
            match found {
                Some(v) => v.to_string(),
                None => "none (written before format versioning)".to_string(),
            }
        ),
    }
}

/// `ContainerFormat`'s message. Like a newer schema, a newer container is not
/// damage: the remedy is a newer fl.
fn container_format_message(
    store: &str,
    found: u32,
    engine: u32,
    unknown_incompat: u64,
    newest: u32,
) -> String {
    let file = if store.is_empty() {
        "this FerroStore file".to_string()
    } else {
        format!("the FerroStore file {store}")
    };
    let mut what = format!("container format {found}");
    if engine != 0 {
        what.push_str(&format!(", engine {engine}"));
    }
    if unknown_incompat != 0 {
        what.push_str(&format!(", feature bits {unknown_incompat:#x}"));
    }
    format!(
        "{file} uses {what}, which a newer fl wrote; this version of fl reads container formats \
         1 to {newest} with engine 0 and no feature bits. Upgrade fl to open it: nothing is \
         wrong with the store."
    )
}

impl StoreError {
    /// Whether retrying later can succeed with nothing fixed first: GitHub
    /// could not be reached, its rate limit is spent, or others kept
    /// appending to the ledger. Only these may promise that the next
    /// decision publishes what this one could not (GitHub ledger spec §7).
    pub fn is_transient(&self) -> bool {
        matches!(
            self,
            StoreError::Unreachable { .. }
                | StoreError::RateLimited { .. }
                | StoreError::Contended { .. }
        )
    }
}

/// `e`'s message as a clause inside a longer sentence: without the one
/// final period some messages end with, so the sentence around it ends
/// with exactly one.
pub fn as_clause(e: &dyn std::fmt::Display) -> String {
    let text = e.to_string();
    match text.strip_suffix('.') {
        Some(clause) => clause.to_string(),
        None => text,
    }
}

/// Definitions: projects, gates, transitions. Rarely changed; each belongs
/// to a repository.
///
/// ⚠ There is no method that stores a population, and adding one would break
/// the design. A population is enumerated fresh from the working tree at run
/// time so it cannot go stale in the store.
///
/// ⚠ Every method here, in [`Tracker`] and in [`Ledger`] that takes a
/// `ProjectId` refuses an id this store holds under another kind with
/// [`StoreError::WrongKind`] — never an empty answer. `add_finding` does the
/// same for its record.
pub trait Catalog {
    fn add_project(&self, root: &str) -> Result<ProjectId, StoreError>;
    fn get_project(&self, id: &ProjectId) -> Result<Option<Project>, StoreError>;
    fn list_projects(&self) -> Result<Vec<Project>, StoreError>;
    /// Points the project at another root, changing nothing else about it (its id, gates,
    /// records and routing stay). A store that cannot do this refuses with
    /// [`StoreError::InvalidState`].
    fn set_project_root(&self, _id: &ProjectId, _root: &str) -> Result<(), StoreError> {
        Err(StoreError::InvalidState(
            "this store cannot change a project's root".to_string(),
        ))
    }
    /// Removes the project row `id`; `true` when there was one, `false` when there was none.
    /// The id stays minted and is never reused. A project that holds gates, transitions,
    /// records or a routing map is refused with [`StoreError::InvalidState`]: removing the row
    /// would leave them behind with no project. A store that cannot do this refuses the same
    /// way.
    fn remove_project(&self, _id: &ProjectId) -> Result<bool, StoreError> {
        Err(StoreError::InvalidState(
            "this store cannot remove a project".to_string(),
        ))
    }

    #[allow(clippy::too_many_arguments)]
    fn add_gate(
        &self,
        project: &ProjectId,
        name: &str,
        kind: GateKind,
        selector: Selector,
        min_population: u64,
        authored_at_commit: &str,
        authored_by: &str,
    ) -> Result<GateId, StoreError>;
    fn get_gate(&self, id: &GateId) -> Result<Option<GateDef>, StoreError>;
    fn list_gates(&self, project: &ProjectId) -> Result<Vec<GateDef>, StoreError>;
    fn update_gate(&self, def: &GateDef) -> Result<(), StoreError>;

    /// Stores a transition, keyed by `(project, name)`. Overwrites any existing transition with the same key (upsert semantics).
    fn add_transition(&self, t: Transition) -> Result<(), StoreError>;
    fn get_transition(
        &self,
        project: &ProjectId,
        name: &str,
    ) -> Result<Option<Transition>, StoreError>;
    /// Every transition a project declares.
    ///
    /// Needed because a transition is addressed by NAME, but a record move is
    /// addressed by the (from, to) pair it performs — so the move has to ask
    /// which declarations cover it.
    fn list_transitions(&self, project: &ProjectId) -> Result<Vec<Transition>, StoreError>;

    /// The kind this store holds `id` under, following an alias; `NotOwned`
    /// if it never held it. A split binding asks this to check a reference
    /// that crosses into another store (GitHub tracker spec §1.3).
    fn kind_of(&self, id: &Iri) -> Result<Kind, StoreError>;
}

/// The refusal [`Catalog::remove_project`] gives when `id` still holds gates, transitions,
/// records or a routing map. One check for every store, so the three engines agree.
pub fn check_project_removable<S>(store: &S, id: &ProjectId) -> Result<(), StoreError>
where
    S: Catalog + Tracker + crate::routing::Routes + ?Sized,
{
    let gates = store.list_gates(id)?.len();
    let transitions = store.list_transitions(id)?.len();
    let records = store.list_records(id)?.len();
    let routed = store.routes(id)?.is_some();
    check_project_data_counts(id, gates, transitions, records, routed)
}

/// Refuse catalog removal when the store snapshot still holds project data.
pub fn check_project_data_counts(
    id: &ProjectId,
    gates: usize,
    transitions: usize,
    records: usize,
    routed: bool,
) -> Result<(), StoreError> {
    if gates + transitions + records > 0 || routed {
        return Err(StoreError::InvalidState(format!(
            "project {} still holds {gates} gates, {transitions} transitions and {records} \
             records{}, so it is not removed",
            id.iri(),
            if routed { " and a routing map" } else { "" }
        )));
    }
    Ok(())
}

/// Mutable state that people discuss: records and findings.
pub trait Tracker {
    /// A record with no area: [`Tracker::add_record_with_area`] with
    /// `None`. A routed project refuses it (routing spec §2.1).
    fn add_record(&self, project: &ProjectId, title: &str) -> Result<RecordId, StoreError> {
        self.add_record_with_area(project, title, None)
    }
    /// A record in `area` (routing spec §1.1), stored with it for good.
    ///
    /// ⚠ The one method an implementation writes: `add_record` reaches it,
    /// so no wrapper can drop the area.
    fn add_record_with_area(
        &self,
        project: &ProjectId,
        title: &str,
        area: Option<&str>,
    ) -> Result<RecordId, StoreError>;
    fn get_record(&self, id: &RecordId) -> Result<Option<Record>, StoreError>;
    fn list_records(&self, project: &ProjectId) -> Result<Vec<Record>, StoreError>;
    fn set_record_state(&self, id: &RecordId, state: State) -> Result<(), StoreError>;

    fn add_finding(&self, finding: Finding) -> Result<FindingId, StoreError>;
    /// Raise `finding` about a record in the OTHER tier (routing spec
    /// §2.5). The tracker does not look for the record — it does not hold
    /// it — and takes `record`, the router's proof of its check, instead.
    /// ⚠ `add_finding` still refuses a record the tracker does not hold.
    fn add_finding_checked(
        &self,
        finding: Finding,
        record: ForeignRecord,
    ) -> Result<FindingId, StoreError>;
    fn get_finding(&self, id: &FindingId) -> Result<Option<Finding>, StoreError>;
    /// Replace a stored finding with `finding`, keyed by its primary id even
    /// when `finding.id` is an alias.
    ///
    /// ⚠ `also_known_as` is NOT taken from `finding`: the stored list is
    /// kept and the caller's is ignored. Only `add_alias` adds a name, and it
    /// updates the alias index and this list together. A caller holding a
    /// copy read before an `add_alias` would otherwise erase that alias from
    /// the list while the index still resolves it; a caller that edited the
    /// list would add a name the index cannot resolve.
    fn update_finding(&self, finding: &Finding) -> Result<(), StoreError>;
    fn list_findings(&self, project: &ProjectId) -> Result<Vec<Finding>, StoreError>;

    /// How many findings this actor raised and then withdrew.
    ///
    /// ⚠ Decision 27 puts a cost on a claim the reviewer cannot support. A
    /// cost nobody can read is not a cost, so this is part of the trait and
    /// not a report bolted on later.
    fn withdrawals_by(&self, actor: &str) -> Result<u64, StoreError>;

    /// Name `primary` by `alias` as well (spec §2.5). A lookup by `alias`
    /// then answers as `primary` would. `alias` must not already be used by
    /// this store, whether as a primary id or as another alias — an id
    /// space where identity is exact-string comparison has exactly one
    /// namespace, and an insert into it never overwrites.
    fn add_alias(&self, primary: &Iri, alias: Iri) -> Result<(), StoreError>;
}

/// Append-only evidence: gate runs and attempts.
pub trait Ledger {
    fn append_gate_run(&self, run: GateRun) -> Result<(), StoreError>;
    fn append_attempt(&self, attempt: Attempt) -> Result<(), StoreError>;
    fn gate_runs(&self, gate: &GateId) -> Result<Vec<GateRun>, StoreError>;
    fn attempts(&self, project: &ProjectId) -> Result<Vec<Attempt>, StoreError>;

    /// Publish a decision and the evidence it rests on (GitHub ledger spec
    /// §1.4, §2.2).
    ///
    /// ⚠⚠ Call it BEFORE the state change the decision supports, and treat
    /// an error as a refusal of the decision: no state change. A refused
    /// decision is flushed too (decision 11).
    ///
    /// A ledger with nowhere to publish — every local store — does nothing,
    /// which is this default.
    fn flush(&self, _decision: Decision) -> Result<Flushed, StoreError> {
        Ok(Flushed::NOTHING)
    }
}

/// Short names a person types and reads (spec §4). Display only: a handle
/// never enters a stored item or the wire. Per store and per kind.
pub trait Handles {
    fn handle_of(&self, kind: Kind, id: &Iri) -> Result<Option<u64>, StoreError>;
    fn resolve_handle(&self, kind: Kind, handle: u64) -> Result<Option<Iri>, StoreError>;
    /// Every project in this store, for resolving a project slug at the CLI edge.
    fn projects_for_slug(&self) -> Result<Vec<Project>, StoreError> {
        Ok(Vec::new())
    }
}

/// Binds each role to the store that backs it (spec §3.3). A store is the
/// backing entity; a role is what it backs. One store can back all three.
#[derive(Clone, Copy)]
pub struct Roles<'a> {
    pub catalog: &'a dyn Catalog,
    pub tracker: &'a dyn Tracker,
    pub ledger: &'a dyn Ledger,
}

impl<'a> Roles<'a> {
    /// One store backing all three roles.
    pub fn single<S: Catalog + Tracker + Ledger>(store: &'a S) -> Self {
        Self {
            catalog: store,
            tracker: store,
            ledger: store,
        }
    }
}

/// A tracker whose project and record references are checked against a
/// catalog held by ANOTHER store (GitHub tracker spec §1.3, §8.1 item 2).
///
/// ⚠ For a split binding only. It reads "the catalog holds this id" as "it
/// is not a record", which is true only when the catalog's store backs no
/// tracker. A store that backs both roles checks its own references.
pub struct CatalogChecked<'a> {
    pub catalog: &'a dyn Catalog,
    pub tracker: &'a dyn Tracker,
}

impl CatalogChecked<'_> {
    fn project(&self, p: &ProjectId) -> Result<(), StoreError> {
        match self.catalog.kind_of(p.iri())? {
            Kind::Project => Ok(()),
            found => Err(StoreError::WrongKind {
                id: p.iri().clone(),
                expected: Kind::Project,
                found,
            }),
        }
    }

    fn record(&self, r: &RecordId) -> Result<(), StoreError> {
        match self.catalog.kind_of(r.iri()) {
            Ok(found) => Err(StoreError::WrongKind {
                id: r.iri().clone(),
                expected: Kind::Record,
                found,
            }),
            // Not the catalog's: the tracker decides whether it is a record.
            Err(StoreError::NotOwned { .. }) => Ok(()),
            Err(e) => Err(e),
        }
    }
}

impl Tracker for CatalogChecked<'_> {
    fn add_record_with_area(
        &self,
        project: &ProjectId,
        title: &str,
        area: Option<&str>,
    ) -> Result<RecordId, StoreError> {
        self.project(project)?;
        self.tracker.add_record_with_area(project, title, area)
    }
    fn get_record(&self, id: &RecordId) -> Result<Option<Record>, StoreError> {
        self.tracker.get_record(id)
    }
    fn list_records(&self, project: &ProjectId) -> Result<Vec<Record>, StoreError> {
        self.project(project)?;
        self.tracker.list_records(project)
    }
    fn set_record_state(&self, id: &RecordId, state: State) -> Result<(), StoreError> {
        self.tracker.set_record_state(id, state)
    }
    fn add_finding(&self, finding: Finding) -> Result<FindingId, StoreError> {
        self.project(&finding.project)?;
        self.record(&finding.record)?;
        self.tracker.add_finding(finding)
    }
    /// The project only: the record is in the other tier, which the router
    /// checked (routing spec §2.5).
    fn add_finding_checked(
        &self,
        finding: Finding,
        record: ForeignRecord,
    ) -> Result<FindingId, StoreError> {
        self.project(&finding.project)?;
        self.tracker.add_finding_checked(finding, record)
    }
    fn get_finding(&self, id: &FindingId) -> Result<Option<Finding>, StoreError> {
        self.tracker.get_finding(id)
    }
    fn update_finding(&self, finding: &Finding) -> Result<(), StoreError> {
        self.tracker.update_finding(finding)
    }
    fn list_findings(&self, project: &ProjectId) -> Result<Vec<Finding>, StoreError> {
        self.project(project)?;
        self.tracker.list_findings(project)
    }
    fn withdrawals_by(&self, actor: &str) -> Result<u64, StoreError> {
        self.tracker.withdrawals_by(actor)
    }
    fn add_alias(&self, primary: &Iri, alias: Iri) -> Result<(), StoreError> {
        self.tracker.add_alias(primary, alias)
    }
}

/// Handles for a split binding: projects and gates are the catalog's to
/// number, records and findings the tracker's.
pub struct KindRouted<'a> {
    pub catalog: &'a dyn Handles,
    pub tracker: &'a dyn Handles,
}

impl KindRouted<'_> {
    fn owner(&self, kind: Kind) -> &dyn Handles {
        // Every kind by name: a new kind must be routed on purpose.
        match kind {
            Kind::Project
            | Kind::Gate
            | Kind::State
            | Kind::Agent
            | Kind::Message
            | Kind::Workflow
            | Kind::WorkflowRun => self.catalog,
            Kind::Record | Kind::Finding => self.tracker,
        }
    }
}

impl Handles for KindRouted<'_> {
    fn handle_of(&self, kind: Kind, id: &Iri) -> Result<Option<u64>, StoreError> {
        self.owner(kind).handle_of(kind, id)
    }
    fn resolve_handle(&self, kind: Kind, handle: u64) -> Result<Option<Iri>, StoreError> {
        self.owner(kind).resolve_handle(kind, handle)
    }
    fn projects_for_slug(&self) -> Result<Vec<Project>, StoreError> {
        self.owner(Kind::Project).projects_for_slug()
    }
}

/// Outcome of an ordinary-only registry import.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct RegistryImportReport {
    /// Event IDs withheld for authority or replay ordering, in input order.
    pub deferred_event_ids: Vec<Iri>,
}

/// Identities affected by withheld registry events in one import transaction.
/// Later events that depend on them must wait so a trusted replay can keep source order.
#[derive(Default)]
pub struct RegistryImportDeferrals<'a> {
    batch_events: BTreeMap<&'a Iri, &'a RegistryEvent>,
    areas: BTreeSet<String>,
    agent_ids: BTreeSet<Iri>,
    agent_names: BTreeSet<String>,
    report: RegistryImportReport,
}

impl<'a> RegistryImportDeferrals<'a> {
    /// Check pending event IDs after checking the accepted log, including IDs still on hold.
    pub fn is_pending_replay(&mut self, event: &'a RegistryEvent) -> Result<bool, StoreError> {
        let Some(previous) = self.batch_events.insert(&event.event_id, event) else {
            return Ok(false);
        };
        if previous != event {
            return Err(StoreError::Tampered {
                id: event.event_id.clone(),
                detail: "registry event payload differs from earlier copy in the batch".into(),
            });
        }
        self.report.deferred_event_ids.push(event.event_id.clone());
        Ok(true)
    }

    pub fn into_report(self) -> RegistryImportReport {
        self.report
    }

    /// `current` and `next` are normalized. Read Workspace and references in the write transaction.
    pub fn defer_area(
        &mut self,
        event_id: &Iri,
        key: &str,
        current: Option<&AreaRecord>,
        next: Option<&AreaRecord>,
        is_workspace_or_referenced: impl FnOnce() -> Result<bool, StoreError>,
    ) -> Result<bool, StoreError> {
        let key = key.trim().to_ascii_lowercase();
        if !self.areas.contains(&key)
            && !registry_area_change_requires_authority(current, next, is_workspace_or_referenced)?
        {
            return Ok(false);
        }
        self.areas.insert(key);
        let old_parent = current.and_then(|area| area.parent.as_deref());
        let new_parent = next.and_then(|area| area.parent.as_deref());
        if old_parent != new_parent {
            self.areas.extend(
                [old_parent, new_parent]
                    .into_iter()
                    .flatten()
                    .map(str::to_owned),
            );
        }
        self.report.deferred_event_ids.push(event_id.clone());
        Ok(true)
    }

    /// Inspect both ordinary collision endpoints and their current aliases.
    pub fn defer_agent_upsert(
        &mut self,
        event_id: &Iri,
        record: &AgentRecord,
        mut id_by_name: impl FnMut(&str) -> Result<Option<Iri>, StoreError>,
        mut resolve_id: impl FnMut(&Iri) -> Result<Iri, StoreError>,
        mut is_supervisor: impl FnMut(&Iri) -> Result<bool, StoreError>,
    ) -> Result<bool, StoreError> {
        let name = record.name_key.trim().to_ascii_lowercase();
        let mut ids = BTreeSet::from([record.id.iri().clone()]);
        ids.extend(id_by_name(&record.name_key)?);
        if name != record.name_key {
            ids.extend(id_by_name(&name)?);
        }
        let resolved = ids
            .iter()
            .map(&mut resolve_id)
            .collect::<Result<Vec<_>, _>>()?;
        ids.extend(resolved);

        let mut defer = record.role.requires_registry_authority()
            || self.agent_names.contains(&name)
            || ids.iter().any(|id| self.agent_ids.contains(id));
        if !defer {
            for id in &ids {
                if is_supervisor(id)? {
                    defer = true;
                    break;
                }
            }
        }
        if defer {
            self.agent_names.insert(name);
            self.agent_ids.extend(ids);
            self.report.deferred_event_ids.push(event_id.clone());
        }
        Ok(defer)
    }

    pub fn defer_agent_retirement(
        &mut self,
        event_id: &Iri,
        id: &AgentId,
        resolved: &AgentId,
        current: Option<&AgentRecord>,
    ) -> bool {
        let name = current.map(|record| record.name_key.trim().to_ascii_lowercase());
        if !current.is_some_and(|record| record.role.requires_registry_authority())
            && !self.agent_ids.contains(id.iri())
            && !self.agent_ids.contains(resolved.iri())
            && !name
                .as_ref()
                .is_some_and(|name| self.agent_names.contains(name))
        {
            return false;
        }
        self.agent_names.extend(name);
        self.agent_ids
            .extend([id.iri().clone(), resolved.iri().clone()]);
        self.report.deferred_event_ids.push(event_id.clone());
        true
    }
}

fn registry_area_change_requires_authority(
    current: Option<&AreaRecord>,
    next: Option<&AreaRecord>,
    is_workspace_or_referenced: impl FnOnce() -> Result<bool, StoreError>,
) -> Result<bool, StoreError> {
    let current_parent = current.and_then(|area| area.parent.as_deref());
    let next_parent = next.and_then(|area| area.parent.as_deref());
    if current_parent != next_parent {
        return Ok(true);
    }
    if let (Some(current), Some(next)) = (current, next)
        && current.area_key == next.area_key
        && current.name == next.name
        && current.path == next.path
    {
        return Ok(false);
    }
    if current_parent.is_some() {
        return Ok(true);
    }
    is_workspace_or_referenced()
}

/// Centralized agent and coverage-area registry (spec §2, identity spec §6a).
pub trait AgentRegistry {
    fn upsert_area(&self, area: AreaRecord) -> Result<AreaRecord, StoreError>;
    fn get_area(&self, area_key: &str) -> Result<Option<AreaRecord>, StoreError>;
    fn list_areas(&self) -> Result<Vec<AreaRecord>, StoreError>;
    /// Removes the area `area_key` and logs an `AreaDelete` registry event. `true` when there
    /// was one; asking for one that is absent changes nothing and logs nothing. Agents are not
    /// touched: the caller moves or retires them first.
    fn delete_area(&self, area_key: &str, at: At, by: &str) -> Result<bool, StoreError>;

    fn register_agent(&self, args: RegisterAgentArgs) -> Result<AgentRecord, StoreError>;

    /// Check the policy against the named record in the same write transaction.
    /// Backends without a transactional implementation cannot accept a member-only write.
    fn register_agent_with_policy(
        &self,
        args: RegisterAgentArgs,
        policy: AgentRegistrationPolicy,
    ) -> Result<AgentRecord, StoreError> {
        match policy {
            AgentRegistrationPolicy::Trusted => self.register_agent(args),
            AgentRegistrationPolicy::MemberOnly => Err(StoreError::Backend(
                "store does not support transactional member registration".into(),
            )),
        }
    }
    fn retire_agent(&self, id: &AgentId, at: At, by: &str) -> Result<AgentRecord, StoreError>;

    /// Check the policy against the agent's current role in the retirement transaction.
    fn retire_agent_with_policy(
        &self,
        id: &AgentId,
        at: At,
        by: &str,
        policy: AgentRegistrationPolicy,
    ) -> Result<AgentRecord, StoreError> {
        match policy {
            AgentRegistrationPolicy::Trusted => self.retire_agent(id, at, by),
            AgentRegistrationPolicy::MemberOnly => Err(StoreError::Backend(
                "store does not support transactional member retirement".into(),
            )),
        }
    }

    fn get_agent(&self, id: &AgentId) -> Result<Option<AgentRecord>, StoreError>;
    fn agent_by_name(&self, name_key: &str) -> Result<Option<AgentRecord>, StoreError>;
    fn list_agents(
        &self,
        project: Option<&str>,
        include_retired: bool,
    ) -> Result<Vec<AgentRecord>, StoreError>;

    /// Append-only `(sequence, RegistryEvent)` log after `after_seq` for `fl/state` sync.
    fn registry_events_after(
        &self,
        after_seq: u64,
    ) -> Result<Vec<(u64, RegistryEvent)>, StoreError>;
    /// Import trusted `RegistryEvent`s, rejecting changed payloads for known event IDs
    /// and resolving offline `name_key` collisions.
    fn import_registry_events(&self, events: &[RegistryEvent]) -> Result<(), StoreError>;

    /// Import ordinary registry events. Withhold authority changes without logging them as
    /// accepted. Also withhold later events that depend on them in this batch. Exact replays
    /// and tamper checks on accepted IDs take precedence.
    fn import_ordinary_registry_events(
        &self,
        _events: &[RegistryEvent],
    ) -> Result<RegistryImportReport, StoreError> {
        Err(StoreError::Backend(
            "this store does not support ordinary-only registry import".into(),
        ))
    }
}

/// Reject changing the key of an existing entry during state revision import.
pub fn check_state_revision_key(
    revision: &StateRevision,
    entry: &StateEntry,
) -> Result<(), StoreError> {
    if (&entry.scope, entry.concern, entry.slug.as_str())
        != (&revision.scope, revision.concern, revision.slug.as_str())
    {
        return Err(StoreError::Tampered {
            id: entry.id.0.clone(),
            detail: "revision changed immutable (scope, concern, slug) of existing state entry"
                .into(),
        });
    }
    Ok(())
}

/// A same-key collision may relocate only the live primary row named by the key index.
pub fn check_state_revision_relocation_source(
    revision: &StateRevision,
    indexed_id: &StateId,
    primary: &Iri,
    entry: Option<StateEntry>,
) -> Result<StateEntry, StoreError> {
    let entry = entry
        .filter(|entry| &entry.id == indexed_id && indexed_id.iri() == primary)
        .ok_or_else(|| StoreError::Tampered {
            id: indexed_id.0.clone(),
            detail: "state key index does not name its live primary entry".into(),
        })?;
    check_state_revision_key(revision, &entry)?;
    Ok(entry)
}

/// Durable project/agent memory, handoff snapshots, and workflow runtime state (spec §1, §3).
pub trait StateStore {
    fn upsert_state(&self, args: UpsertStateArgs) -> Result<StateEntry, StoreError>;

    /// Update only when the current revision agrees. `None` expects a new entry.
    /// Stores supporting concurrent callers must check and write in one transaction.
    fn upsert_state_if_current(
        &self,
        args: UpsertStateArgs,
        expected: Option<&RevisionId>,
    ) -> Result<Option<StateEntry>, StoreError> {
        let current = self.get_state_by_key(&args.scope, args.payload.concern(), &args.slug)?;
        if current.as_ref().map(|entry| &entry.head_revision) != expected {
            return Ok(None);
        }
        self.upsert_state(args).map(Some)
    }
    fn retire_memory(
        &self,
        scope: &StateScope,
        slug: &str,
        lifecycle: MemoryLifecycle,
        superseded_by: Option<StateId>,
        at: At,
        by: &str,
    ) -> Result<StateEntry, StoreError>;
    fn get_state(&self, id: &StateId) -> Result<Option<StateEntry>, StoreError>;
    fn get_state_by_key(
        &self,
        scope: &StateScope,
        concern: StateConcern,
        slug: &str,
    ) -> Result<Option<StateEntry>, StoreError>;
    /// Local hard delete of the current key/entry (`STATE_KEYS`, `STATE_ENTRIES`,
    /// `STATE_CONFLICTS`); historical `StateRevision` rows are kept and the deletion is not
    /// replicated to peers.
    fn delete_state_by_key(
        &self,
        scope: &StateScope,
        concern: StateConcern,
        slug: &str,
    ) -> Result<bool, StoreError>;
    /// [`Self::delete_state_by_key`] only while the key's current head revision is
    /// `expected`. Returns `false`, and deletes nothing, when the key is missing or now
    /// holds another revision. This default checks and then deletes, so it is not atomic:
    /// stores supporting concurrent callers must check and delete in one transaction.
    fn delete_state_if_current(
        &self,
        scope: &StateScope,
        concern: StateConcern,
        slug: &str,
        expected: &RevisionId,
    ) -> Result<bool, StoreError> {
        let current = self.get_state_by_key(scope, concern, slug)?;
        if current.as_ref().map(|entry| &entry.head_revision) != Some(expected) {
            return Ok(false);
        }
        self.delete_state_by_key(scope, concern, slug)
    }
    fn list_state(
        &self,
        scope: Option<&StateScope>,
        concern: Option<StateConcern>,
    ) -> Result<Vec<StateEntry>, StoreError>;
    fn state_revisions(&self, id: &StateId) -> Result<Vec<StateRevision>, StoreError>;
    fn list_conflicts(&self) -> Result<Vec<StateConflict>, StoreError>;
    fn resolve_conflict(
        &self,
        id: &StateId,
        keep: &RevisionId,
        at: At,
        by: &str,
    ) -> Result<StateEntry, StoreError>;

    /// Append-only `(sequence, StateRevision)` log after `after_seq` for `fl/state` sync.
    fn state_revisions_after(
        &self,
        after_seq: u64,
    ) -> Result<Vec<(u64, StateRevision)>, StoreError>;
    /// Import remote `StateRevision`s during `fl state sync`, deduplicating by `RevisionId`
    /// with byte-for-byte tamper verification, aliasing unpublished local same-key collisions
    /// (`S_local -> S_remote`), and computing fast-forward, conflict, `append`, or `last_writer`
    /// merges using `merge_at`.
    fn import_state_revisions(
        &self,
        revisions: &[StateRevision],
        merge_at: At,
    ) -> Result<(), StoreError>;

    fn sync_cursor(&self, remote: &str) -> Result<Option<StateSyncCursor>, StoreError>;
    fn set_sync_cursor(&self, cursor: StateSyncCursor) -> Result<(), StoreError>;
}

/// Retained receipt events in sequence order and the tree messages whose
/// repeated receipt keys have different values within those events.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WireReceiptSnapshot {
    pub rows: Vec<(u64, DeliveryReceipt)>,
    pub tree_messages: BTreeSet<MessageId>,
}

impl WireReceiptSnapshot {
    /// Classify only messages that could need historical receipt projection,
    /// at most once per message. The caller supplies the same read view as
    /// the one used to collect the retained rows.
    pub fn capture(
        rows: Vec<(u64, DeliveryReceipt)>,
        mut is_tree: impl FnMut(&MessageId) -> Result<bool, StoreError>,
    ) -> Result<Self, StoreError> {
        let mut last_by_key = BTreeMap::new();
        let mut candidates = BTreeSet::new();
        for (_, receipt) in rows.iter().rev() {
            let last = last_by_key
                .entry((&receipt.message_id, &receipt.recipient_id))
                .or_insert(receipt);
            if receipt != *last {
                candidates.insert(&receipt.message_id);
            }
        }
        let mut tree_messages = BTreeSet::new();
        for id in candidates {
            if is_tree(id)? {
                tree_messages.insert(id.clone());
            }
        }
        Ok(Self {
            rows,
            tree_messages,
        })
    }
}

/// Durable agent-to-agent and human-to-agent messaging store (FerroWire spec §1.4).
pub trait MessageStore {
    /// Record a new message and create initial `Pending` receipts for all resolved recipients.
    fn send_wire(
        &self,
        args: SendWireArgs,
    ) -> Result<(WireMessage, Vec<DeliveryReceipt>), StoreError>;

    /// Commit one genuinely new local daemon send under the active scheduler
    /// term. Direct sends retain their hosted recovery admission and supplied
    /// queue time. Ordinary group sends inherit no direct admission.
    fn send_wire_enrolled(
        &self,
        _args: SendWireArgs,
        _term: &RevisionId,
        _queued_at: At,
    ) -> Result<crate::wire_queue_retention::WireSendEnrollment, StoreError> {
        Err(StoreError::InvalidState(
            "local Wire send enrollment is unsupported".into(),
        ))
    }

    /// Atomically queue a message with a caller-supplied id and daemon marker, or
    /// return `None` without modifying existing receipts when that id is retained.
    /// Once retention pruning removes the message, the same id can be inserted again.
    /// Stores without atomic support refuse rather than falling back to a racy check.
    fn send_wire_once_awaiting_daemon(
        &self,
        _args: SendWireArgs,
    ) -> Result<Option<(WireMessage, Vec<DeliveryReceipt>)>, StoreError> {
        Err(StoreError::InvalidState(
            "atomic Wire send-once is unsupported".into(),
        ))
    }

    /// Look up a single message by `MessageId`.
    fn get_wire_message(&self, id: &MessageId) -> Result<Option<WireMessage>, StoreError>;

    /// Query inbox items for a recipient (`name_key` or `AgentId` URN), ordered by `MessageId`.
    fn list_wire_inbox(&self, filter: &WireFilter) -> Result<Vec<WireInboxItem>, StoreError>;

    /// List all messages in a thread (`thread_id`) in chronological `MessageId` order.
    fn list_wire_thread(&self, thread_id: &ThreadId) -> Result<Vec<WireMessage>, StoreError>;

    /// List replies correlated to an `Ask` message (`correlation_id`).
    fn list_wire_replies(&self, correlation_id: &MessageId)
    -> Result<Vec<WireMessage>, StoreError>;

    /// List all receipts for a given `MessageId`.
    fn list_wire_receipts(
        &self,
        message_id: &MessageId,
    ) -> Result<Vec<DeliveryReceipt>, StoreError>;

    /// Transition a recipient's receipt (`Delivered`, `Acked`, or failed attempt increment).
    fn update_wire_receipt(
        &self,
        message_id: &MessageId,
        recipient: &str,
        status: DeliveryStatus,
        increment_attempts: bool,
        at: At,
    ) -> Result<Option<DeliveryReceipt>, StoreError>;

    /// Record a transport result for the exact Inbox key that was sent.
    /// This bypasses recipient aliases and name matching.
    fn update_wire_receipt_for_recipient_id(
        &self,
        _message_id: &MessageId,
        _recipient_id: &Iri,
        _status: DeliveryStatus,
        _increment_attempts: bool,
        _at: At,
    ) -> Result<Option<DeliveryReceipt>, StoreError> {
        Err(StoreError::Backend(
            "exact Wire receipt update is unsupported".into(),
        ))
    }

    /// Reserve the first transport attempt for exact live group offers in one
    /// write. The returned Pending receipts already record attempt one.
    fn claim_wire_group_deliveries(
        &self,
        _message: &WireMessage,
        _offered: &[DeliveryReceipt],
        _at: &At,
    ) -> Result<Vec<DeliveryReceipt>, StoreError> {
        Err(StoreError::InvalidState(
            "atomic Wire group delivery is unsupported".into(),
        ))
    }

    /// Export messages after `after_seq` for peer catch-up and `fl/state` sync.
    fn wire_messages_after(&self, after_seq: u64) -> Result<Vec<(u64, WireMessage)>, StoreError>;

    /// Export receipt events after `after_seq` for peer catch-up and `fl/state` sync.
    fn wire_receipts_after(
        &self,
        after_seq: u64,
    ) -> Result<Vec<(u64, DeliveryReceipt)>, StoreError>;

    /// Export the retained suffix and identify tree messages that need
    /// historical receipt projection. Concurrent stores must override the
    /// compatibility implementation to use a single read view.
    fn wire_receipt_snapshot_after(
        &self,
        after_seq: u64,
    ) -> Result<WireReceiptSnapshot, StoreError> {
        WireReceiptSnapshot::capture(self.wire_receipts_after(after_seq)?, |id| {
            let message = self
                .get_wire_message(id)?
                .ok_or_else(|| StoreError::MessageNotFound(id.clone()))?;
            Ok(message.to.is_tree())
        })
    }

    /// Import messages and receipts from a remote peer or `fl/state` branch, enforcing
    /// byte-for-byte immutability on `WireMessage` and monotonic convergence on `DeliveryReceipt`.
    ///
    /// A message that fails validation, differs from the copy already
    /// stored under its id, or collides with another kind of id is skipped and listed in the
    /// returned [`WireImportReport`]; so is a receipt for an unknown message or one accompanying
    /// a rejected copy of a tree message. The other items are still imported. `Err` is for a store
    /// failure only. What an `Err` leaves behind depends on the store: the redb and FerroStore
    /// stores import the whole batch in one transaction, so nothing from the batch is kept;
    /// `MemStore` writes item by item, so an `Err` partway through can leave the earlier
    /// items imported. Callers must not assume an `Err` imported nothing.
    fn import_wire_batch(
        &self,
        messages: &[WireMessage],
        receipts: &[DeliveryReceipt],
    ) -> Result<WireImportReport, StoreError>;

    /// Peer import with atomic disposition for newly accepted direct mail.
    /// With a queue timestamp, imports without an accepted proof are inbox-only.
    fn import_wire_batch_with_delivery(
        &self,
        messages: &[WireMessage],
        receipts: &[DeliveryReceipt],
        queued_at: Option<At>,
        _proved: &BTreeSet<MessageId>,
    ) -> Result<WireImportReport, StoreError> {
        if queued_at.is_some() && messages.iter().any(|message| message.to.is_direct()) {
            return Err(StoreError::Backend(
                "atomic peer delivery admission is unsupported".into(),
            ));
        }
        self.import_wire_batch(messages, receipts)
    }

    /// Import peer journal data with current direct-delivery evidence. A proof
    /// describes its exact envelope and is independent of receipt journal offsets.
    fn import_peer_wire_batch(
        &self,
        messages: &[WireMessage],
        receipts: &[DeliveryReceipt],
        proofs: &[DeliveryReceipt],
        queued_at: At,
    ) -> Result<WireImportReport, StoreError> {
        let mut proved = BTreeSet::new();
        let mut repeated = BTreeSet::new();
        let mut combined = Cow::Borrowed(receipts);
        for proof in proofs {
            if !proof.is_unattempted()
                || !messages
                    .iter()
                    .any(|message| message.id == proof.message_id && message.to.is_direct())
            {
                continue;
            }
            if !proved.insert(proof.message_id.clone()) {
                repeated.insert(proof.message_id.clone());
            }
            if !receipts.contains(proof) {
                combined.to_mut().push(proof.clone());
            }
        }
        for id in repeated {
            proved.remove(&id);
        }
        self.import_wire_batch_with_delivery(messages, &combined, Some(queued_at), &proved)
    }

    /// Delete transient (`durable == false`) messages whose receipts are all `Acked` or
    /// `Expired` and whose `created_at < before`, as well as terminal `durable == true`
    /// messages whose age at `before` is at least [`crate::ferrowire::DURABLE_WIRE_RETENTION_MS`].
    /// Returns the count of pruned messages.
    fn prune_wire(&self, before: At) -> Result<usize, StoreError>;

    /// Record a new message, create initial `Pending` receipts for all resolved recipients,
    /// and record an awaiting-daemon marker in the same store write so the daemon picks up
    /// the message via an indexed marker read.
    fn send_wire_awaiting_daemon(
        &self,
        args: SendWireArgs,
    ) -> Result<(WireMessage, Vec<DeliveryReceipt>), StoreError>;

    /// Atomically store a socket group send and its final ownership partition,
    /// including a history-only decision. Never fall back to a deferred send.
    fn send_wire_partitioned_group(
        &self,
        _args: SendWireArgs,
        _selection: &crate::ferrowire::WireGroupSelection,
    ) -> Result<(WireMessage, Vec<DeliveryReceipt>), StoreError> {
        Err(StoreError::Backend(
            "atomic Wire group selection is unsupported".into(),
        ))
    }

    /// Accept inline mail without delegating a direct attempt to a peer.
    fn send_wire_for_publication(
        &self,
        args: SendWireArgs,
    ) -> Result<(WireMessage, Vec<DeliveryReceipt>), StoreError> {
        use crate::ferrowire::WireHubDelivery;
        let delivery = if args.to.is_direct() {
            WireHubDelivery::Inline
        } else {
            WireHubDelivery::Group(BTreeSet::new())
        };
        self.send_wire_from_hub(args, &delivery)
    }

    /// Commit the delivery owner, exact receipts and independent publication
    /// intent with the envelope. A direct peer grant excludes a local claim.
    fn send_wire_from_hub(
        &self,
        args: SendWireArgs,
        delivery: &crate::ferrowire::WireHubDelivery,
    ) -> Result<(WireMessage, Vec<DeliveryReceipt>), StoreError> {
        self.send_wire_from_hub_checked(args, delivery, None)
    }

    /// For an agent ID, bind the ownership decision to the registry name
    /// (or unresolved ID) used to select its route.
    fn send_wire_from_hub_checked(
        &self,
        _args: SendWireArgs,
        _delivery: &crate::ferrowire::WireHubDelivery,
        _expected_name: Option<&str>,
    ) -> Result<(WireMessage, Vec<DeliveryReceipt>), StoreError> {
        Err(StoreError::Backend(
            "atomic Wire publication is unsupported".into(),
        ))
    }

    /// Local envelopes the daemon has yet to announce. This grants no transport claim.
    fn list_wire_publications(&self) -> Result<Vec<MessageId>, StoreError> {
        Ok(Vec::new())
    }

    fn clear_wire_publication(&self, _id: &MessageId) -> Result<(), StoreError> {
        Err(StoreError::Backend(
            "Wire publication is unsupported".into(),
        ))
    }

    /// Hub receipt updates awaiting live relay, keyed by the last local journal
    /// write. A newer write must survive completion of an earlier relay.
    fn list_wire_receipt_publications(&self) -> Result<Vec<(MessageId, u64)>, StoreError> {
        Ok(Vec::new())
    }

    fn clear_wire_receipt_publication(
        &self,
        _id: &MessageId,
        _revision: u64,
    ) -> Result<(), StoreError> {
        Err(StoreError::Backend(
            "Wire receipt publication is unsupported".into(),
        ))
    }

    /// Accept a direct message atomically with a marker for possible hosted recovery.
    /// A live inline caller may claim the marker for an external recipient; restarted
    /// daemons may consume it only while Store owns the recipient's hosted binding.
    fn send_wire_recover_hosted(
        &self,
        _args: SendWireArgs,
        _queued_at: At,
    ) -> Result<(WireMessage, Vec<DeliveryReceipt>), StoreError> {
        Err(StoreError::Backend(
            "atomic hosted delivery admission is unsupported".into(),
        ))
    }

    /// Read unconditional and hosted-only admissions, including each marker's queue time.
    fn list_wire_delivery_admissions(&self) -> Result<Vec<WireDeliveryAdmission>, StoreError> {
        Ok(self
            .list_wire_awaiting_daemon()?
            .into_iter()
            .map(|(message_id, queued_at)| WireDeliveryAdmission {
                message_id,
                queued_at,
                hosted: None,
                group: None,
            })
            .collect())
    }

    /// Compare and change a live group reservation. A stale selection loses.
    fn change_wire_group_admission(
        &self,
        _id: &MessageId,
        _change: crate::ferrowire::WireGroupChange<'_>,
    ) -> Result<bool, StoreError> {
        Ok(false)
    }

    /// Capture pending direct peer proofs in the Store snapshot that sees their
    /// exact receipt, still-unclaimed guard, and any potentially attempted
    /// alternate receipt for the same persona.
    fn wire_unattempted_delivery_proofs(
        &self,
        _messages: &[&MessageId],
    ) -> Result<Vec<DeliveryReceipt>, StoreError> {
        Ok(Vec::new())
    }

    /// Find guarded messages in an inbox scan, including already claimed rows.
    fn wire_guarded_delivery_messages(
        &self,
        messages: &[&MessageId],
    ) -> Result<BTreeSet<MessageId>, StoreError> {
        Ok(self
            .list_wire_delivery_admissions()?
            .into_iter()
            .filter(|row| row.hosted.is_some() && messages.contains(&&row.message_id))
            .map(|row| row.message_id)
            .collect())
    }

    /// Find direct peer imports that must remain in the inbox. A retained-fence
    /// sweep cannot confer transport authority on a message accepted without proof.
    fn wire_peer_inbox_only_messages(
        &self,
        _messages: &[&MessageId],
    ) -> Result<BTreeSet<MessageId>, StoreError> {
        Ok(BTreeSet::new())
    }

    /// Guard the current pending receipt before submitting to a native queue.
    /// Both its exact Inbox key and its contents must still agree. The first arm
    /// requires permission to raise the Store format. Once raised, the format
    /// continues to require guarding after a reopen or configuration change.
    fn arm_wire_queue_guard(
        &self,
        _receipt: &DeliveryReceipt,
        _allow_format_raise: bool,
    ) -> Result<WireQueueGuardArm, StoreError> {
        Err(StoreError::Backend(
            "durable Wire queue guard is unsupported".into(),
        ))
    }

    /// Check the guard by exact Inbox key, even when the receipt has advanced.
    /// Receipt updates leave this local transport evidence in place until prune.
    fn wire_queue_guarded(&self, _receipt: &DeliveryReceipt) -> Result<bool, StoreError> {
        Err(StoreError::Backend(
            "durable Wire queue guard is unsupported".into(),
        ))
    }

    /// Find guard markers by raw Inbox keys for a bounded set of receipts.
    fn wire_queue_guarded_receipts(
        &self,
        receipts: &[DeliveryReceipt],
    ) -> Result<BTreeSet<(Iri, MessageId)>, StoreError> {
        check_wire_queue_guard_batch(receipts.len())?;
        let mut guarded = BTreeSet::new();
        for receipt in receipts {
            if self.wire_queue_guarded(receipt)? {
                guarded.insert((receipt.recipient_id.clone(), receipt.message_id.clone()));
            }
        }
        Ok(guarded)
    }

    /// Read guarded receipt state and local message incarnation atomically.
    /// Pending inventory returns the first head per scheduler name and fails
    /// instead of returning a partial set above the distinct-name limit.
    /// Missing evidence is not a receipt status.
    fn wire_queue_guard_evidence(
        &self,
        _query: &WireQueueGuardQuery,
    ) -> Result<Vec<WireQueueGuardEvidence>, StoreError> {
        Err(StoreError::Backend(
            "durable Wire queue guard evidence is unsupported".into(),
        ))
    }

    /// Retain exact receipt evidence across local prune for the live scheduler term.
    /// A reservation does not confer delivery authority.
    fn wire_queue_retention(
        &self,
        _op: &crate::wire_queue_retention::WireQueueRetentionOp,
    ) -> Result<crate::wire_queue_retention::WireQueueRetentionResult, StoreError> {
        Err(StoreError::Backend(
            "durable Wire queue receipt retention is unsupported".into(),
        ))
    }

    /// Clear a guard this caller just armed only after proving the subprocess
    /// never spawned. The exact receipt must still be the same pending row.
    fn clear_wire_queue_guard_after_no_spawn(
        &self,
        _receipt: &DeliveryReceipt,
    ) -> Result<bool, StoreError> {
        Err(StoreError::Backend(
            "durable Wire queue guard is unsupported".into(),
        ))
    }

    /// Atomically take a direct marker if its exact receipt still has no attempt.
    fn claim_wire_delivery(&self, receipt: &DeliveryReceipt) -> Result<bool, StoreError> {
        self.claim_wire_delivery_if_runtime(receipt, None)
            .map(|claim| claim == WireDeliveryClaim::Claimed)
    }

    /// Take the delivery marker only if the runtime head still agrees with route admission.
    fn claim_wire_delivery_if_runtime(
        &self,
        receipt: &DeliveryReceipt,
        runtime: Option<&WireDeliveryRuntime>,
    ) -> Result<WireDeliveryClaim, StoreError> {
        self.claim_wire_delivery_with_guard(
            receipt,
            runtime,
            WireDeliveryClaimGuard::AwaitingDaemon,
        )
    }

    /// Atomically validate the receipt, provenance, and runtime head before transport.
    fn claim_wire_delivery_with_guard(
        &self,
        _receipt: &DeliveryReceipt,
        _runtime: Option<&WireDeliveryRuntime>,
        _guard: WireDeliveryClaimGuard,
    ) -> Result<WireDeliveryClaim, StoreError> {
        Err(StoreError::Backend(
            "atomic direct delivery claim is unsupported".into(),
        ))
    }

    /// Claim a directly admitted tail while preserving its exact retained ACK
    /// dependency. The selection is the actual envelope chosen for transport.
    /// The caller must still hold its route and scheduler admission.
    fn claim_wire_delivery_after_ack(
        &self,
        _selected: &WireMessage,
        _receipt: &DeliveryReceipt,
        _runtime: &WireDeliveryRuntime,
        _admission: &crate::wire_queue_retention::WireQueueTailAdmission,
    ) -> Result<crate::wire_queue_retention::WireQueueTailClaim, StoreError> {
        Err(StoreError::Backend(
            "atomic ACK-dependent Wire delivery claim is unsupported".into(),
        ))
    }

    /// Queue an already-stored message for daemon delivery. The caller must know
    /// that no delivery was attempted and serialize admission with its workers.
    fn mark_wire_awaiting_daemon(
        &self,
        message_id: &MessageId,
        queued_at: At,
    ) -> Result<(), StoreError>;

    /// Return `(message_id, queued_at)` markers for work awaiting daemon delivery,
    /// ordered by `MessageId`.
    fn list_wire_awaiting_daemon(&self) -> Result<Vec<(MessageId, At)>, StoreError>;

    /// Clear the awaiting-daemon marker for `message_id` once the daemon takes responsibility
    /// for delivery.
    fn clear_wire_awaiting_daemon(&self, message_id: &MessageId) -> Result<(), StoreError>;
}

/// Directed workflow definitions and stateful workflow runs (workflow spec §2.1).
pub trait WorkflowStore {
    fn upsert_workflow_def(&self, def: WorkflowDef) -> Result<WorkflowDef, StoreError>;
    fn get_workflow_def(&self, id: &WorkflowId) -> Result<Option<WorkflowDef>, StoreError>;
    fn get_workflow_def_by_slug(
        &self,
        project: &ProjectId,
        slug: &str,
    ) -> Result<Option<WorkflowDef>, StoreError>;
    fn list_workflow_defs(
        &self,
        project: Option<&ProjectId>,
    ) -> Result<Vec<WorkflowDef>, StoreError>;

    fn create_workflow_run(&self, run: WorkflowRun) -> Result<WorkflowRun, StoreError>;
    fn update_workflow_run(&self, run: WorkflowRun) -> Result<WorkflowRun, StoreError>;
    fn get_workflow_run(&self, id: &WorkflowRunId) -> Result<Option<WorkflowRun>, StoreError>;
    fn list_workflow_runs(
        &self,
        project: Option<&ProjectId>,
        workflow_id: Option<&WorkflowId>,
    ) -> Result<Vec<WorkflowRun>, StoreError>;

    /// Import a replicated `WorkflowDef` during `fl state sync`, preserving its canonical
    /// `WorkflowId` and registering it in `IDS` and `HANDLES`.
    fn import_workflow_def(&self, def: WorkflowDef) -> Result<(), StoreError>;

    /// Import a replicated `WorkflowRun` during `fl state sync`, preserving its canonical
    /// `WorkflowRunId` and registering it in `IDS` and `HANDLES`.
    fn import_workflow_run(&self, run: WorkflowRun) -> Result<(), StoreError>;
}

/// What a local store remembers about the GitHub repositories a tracker is
/// bound to (GitHub tracker spec §2.4): the repository's `node_id`, keyed by
/// the configured `owner/repo`, compared without regard to case; and the
/// ledger root of each repository whose GitHub ledger it knows (GitHub
/// ledger spec §6.1 step 4), keyed by `node_id`.
pub trait Bindings {
    fn bound_node_id(&self, repo: &str) -> Result<Option<String>, StoreError>;
    fn bind_node_id(&self, repo: &str, node_id: &str) -> Result<(), StoreError>;
    fn ledger_root(&self, node_id: &str) -> Result<Option<String>, StoreError>;
    /// ⚠ An anchor never changes: a different root for a `node_id` that has
    /// one is `LedgerRootChanged`; the same root again is a no-op.
    fn set_ledger_root(&self, node_id: &str, commit: &str) -> Result<(), StoreError>;
}

/// Whether `node_id` and `commit` can be a ledger root (GitHub ledger spec
/// §6.1 step 4). `commit` is a full commit id: 40 lowercase hexadecimal
/// digits (SHA-1), or 64 (SHA-256). `node_id` is a GitHub node id: 1 to 128
/// of `A-Za-z0-9_=+/-`, starting with a letter.
///
/// ⚠ A root is the anchor every tamper check rests on (§3.5), so a value
/// that cannot be one is refused where it enters: the manifest's
/// consistency check and `init`. The `Err` says which part is wrong.
pub fn ledger_root_shape(node_id: &str, commit: &str) -> Result<(), String> {
    let hex = commit
        .bytes()
        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    if !(commit.len() == 40 || commit.len() == 64) || !hex {
        return Err(format!(
            "`{commit}` is not a full commit id: 40 or 64 lowercase hexadecimal digits"
        ));
    }
    node_id_shape(node_id)
}

/// Whether `node_id` can be a GitHub node id: 1 to 128 of `A-Za-z0-9_=+/-`,
/// starting with a letter. `init` asks this before it creates anything, so
/// a malformed binding leaves no branch behind.
pub fn node_id_shape(node_id: &str) -> Result<(), String> {
    let first = node_id
        .chars()
        .next()
        .is_some_and(|c| c.is_ascii_alphabetic());
    let chars = node_id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-' | '=' | '+' | '/'));
    if !first || !chars || node_id.len() > 128 {
        return Err(format!(
            "`{node_id}` is not a GitHub node id: 1 to 128 letters, digits and `_-=+/`, \
             starting with a letter"
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::MemStore;
    use crate::ids::seq_iri;
    use crate::model::{CommandSpec, GateKind, PopulationDelivery};

    /// Every message along `e`'s source chain, as `{:#}` prints them.
    fn chain(e: &dyn std::error::Error) -> String {
        let mut said = e.to_string();
        let mut at = e.source();
        while let Some(s) = at {
            said.push_str(": ");
            said.push_str(&s.to_string());
            at = s.source();
        }
        said
    }

    // A wrapped ledger or routing fault is said once along the chain a
    // person reads, not once by the wrapper and again as its source.
    #[test]
    fn a_wrapped_fault_is_said_once() {
        let ledger = StoreError::from(LedgerFault::NotSetUp {
            repo: "acme/widgets".into(),
        });
        let routing = StoreError::from(RoutingFault::NoArea { declared: vec![] });
        for (e, phrase) in [
            (ledger, "has no GitHub ledger yet"),
            (routing, "needs an area for every new item"),
        ] {
            let said = chain(&e);
            assert_eq!(said.matches(phrase).count(), 1, "{said}");
        }
    }

    /// A tracker that must never be asked: every refusal below has to come
    /// from the binding's own check, before the tracker is reached.
    struct NeverAsked;
    impl Tracker for NeverAsked {
        fn add_record_with_area(
            &self,
            _: &ProjectId,
            _: &str,
            _: Option<&str>,
        ) -> Result<RecordId, StoreError> {
            unreachable!("the binding must refuse before the tracker is asked")
        }
        fn get_record(&self, _: &RecordId) -> Result<Option<Record>, StoreError> {
            unreachable!("not used")
        }
        fn list_records(&self, _: &ProjectId) -> Result<Vec<Record>, StoreError> {
            Ok(vec![])
        }
        fn set_record_state(&self, _: &RecordId, _: State) -> Result<(), StoreError> {
            unreachable!("not used")
        }
        fn add_finding(&self, _: Finding) -> Result<FindingId, StoreError> {
            unreachable!("the binding must refuse before the tracker is asked")
        }
        fn add_finding_checked(
            &self,
            _: Finding,
            _: ForeignRecord,
        ) -> Result<FindingId, StoreError> {
            unreachable!("the binding must refuse before the tracker is asked")
        }
        fn get_finding(&self, _: &FindingId) -> Result<Option<Finding>, StoreError> {
            unreachable!("not used")
        }
        fn update_finding(&self, _: &Finding) -> Result<(), StoreError> {
            unreachable!("not used")
        }
        fn list_findings(&self, _: &ProjectId) -> Result<Vec<Finding>, StoreError> {
            unreachable!("the binding must refuse before the tracker is asked")
        }
        fn withdrawals_by(&self, _: &str) -> Result<u64, StoreError> {
            unreachable!("not used")
        }
        fn add_alias(&self, _: &Iri, _: Iri) -> Result<(), StoreError> {
            unreachable!("not used")
        }
    }

    fn gate(catalog: &MemStore, p: &ProjectId) -> GateId {
        let kind = GateKind::Command(CommandSpec {
            program: "true".into(),
            args: vec![],
            delivery: PopulationDelivery::Args,
            timeout_secs: 5,
            pass_codes: vec![0],
        });
        let sel = Selector::Glob {
            pattern: "**/*".into(),
        };
        catalog.add_gate(p, "g", kind, sel, 1, "c", "o").unwrap()
    }

    #[test]
    fn a_split_binding_refuses_a_project_the_catalog_never_held() {
        let catalog = MemStore::default();
        let t = CatalogChecked {
            catalog: &catalog,
            tracker: &NeverAsked,
        };
        let stranger = ProjectId(seq_iri(99));
        let err = t.add_record(&stranger, "t").unwrap_err();
        assert!(matches!(err, StoreError::NotOwned { .. }), "{err:?}");
        let err = t.list_findings(&stranger).unwrap_err();
        assert!(matches!(err, StoreError::NotOwned { .. }), "{err:?}");
    }

    #[test]
    fn a_split_binding_refuses_another_kind_where_a_project_or_record_is_needed() {
        let catalog = MemStore::default();
        let p = catalog.add_project("/p").unwrap();
        let g = gate(&catalog, &p);
        let t = CatalogChecked {
            catalog: &catalog,
            tracker: &NeverAsked,
        };
        let err = t.add_record(&ProjectId(g.0.clone()), "t").unwrap_err();
        assert!(
            matches!(
                err,
                StoreError::WrongKind {
                    expected: Kind::Project,
                    found: Kind::Gate,
                    ..
                }
            ),
            "{err:?}"
        );
        let err = t
            .add_finding(Finding::raise(p, RecordId(g.0.clone()), "a", "c"))
            .unwrap_err();
        assert!(
            matches!(
                err,
                StoreError::WrongKind {
                    expected: Kind::Record,
                    found: Kind::Gate,
                    ..
                }
            ),
            "{err:?}"
        );
    }

    // A split binding checks the project of a checked reference — and no
    // record: the reference is to the other tier.
    #[test]
    fn a_split_binding_checks_only_the_project_of_a_checked_reference() {
        use crate::routing::{ForeignRecord, Tier};
        let catalog = MemStore::default();
        let url = RecordId(Iri::parse("https://github.com/acme/widgets/issues/7").unwrap());
        let refuses = CatalogChecked {
            catalog: &catalog,
            tracker: &NeverAsked,
        };
        let stranger = ProjectId(seq_iri(99));
        let err = refuses
            .add_finding_checked(
                Finding::raise(stranger, url.clone(), "a", "c"),
                ForeignRecord::for_tests(url.clone(), "t", Tier::Github),
            )
            .unwrap_err();
        assert!(matches!(err, StoreError::NotOwned { .. }), "{err:?}");
        let p = catalog.add_project("/p").unwrap();
        let passes = CatalogChecked {
            catalog: &catalog,
            tracker: &catalog,
        };
        let id = passes
            .add_finding_checked(
                Finding::raise(p, url.clone(), "a", "c"),
                ForeignRecord::for_tests(url.clone(), "t", Tier::Github),
            )
            .unwrap();
        assert_eq!(catalog.get_finding(&id).unwrap().unwrap().record, url);
    }

    #[test]
    fn a_split_binding_passes_a_held_project_through_to_the_tracker() {
        let catalog = MemStore::default();
        let p = catalog.add_project("/p").unwrap();
        let t = CatalogChecked {
            catalog: &catalog,
            tracker: &NeverAsked,
        };
        assert_eq!(t.list_records(&p).unwrap(), vec![]);
    }

    #[test]
    fn kind_routed_asks_the_store_that_holds_each_kind() {
        let catalog = MemStore::default();
        let tracker = MemStore::default();
        let p = catalog.add_project("/p").unwrap();
        // MemStore ids are sequential, so both stores would mint the same
        // first id. Burn one in the tracker's store, so `tp` is an id the
        // catalog does not hold.
        tracker.add_project("/burned").unwrap();
        let tp = tracker.add_project("/q").unwrap();
        let r = tracker.add_record(&tp, "t").unwrap();
        let h = KindRouted {
            catalog: &catalog,
            tracker: &tracker,
        };
        assert_eq!(h.handle_of(Kind::Project, p.iri()).unwrap(), Some(1));
        assert_eq!(h.handle_of(Kind::Record, r.iri()).unwrap(), Some(1));
        assert_ne!(p, tp, "the routing check below needs two different ids");
        // A project the TRACKER's store holds is not asked of the tracker.
        assert_eq!(h.handle_of(Kind::Project, tp.iri()).unwrap(), None);
        assert_eq!(
            h.resolve_handle(Kind::Record, 1).unwrap().as_ref(),
            Some(r.iri())
        );
    }

    #[test]
    fn a_memory_store_remembers_a_binding_by_case_insensitive_name() {
        let s = MemStore::default();
        assert_eq!(s.bound_node_id("Acme/Widgets").unwrap(), None);
        s.bind_node_id("Acme/Widgets", "R_1").unwrap();
        assert_eq!(
            s.bound_node_id("ACME/widgets").unwrap().as_deref(),
            Some("R_1")
        );
    }

    // Spec §1.4: a ledger with nowhere to publish — every local store —
    // answers a flush with `Nothing`, and changes nothing.
    #[test]
    fn a_local_store_has_nowhere_to_publish_so_its_flush_does_nothing() {
        use crate::at::At;
        use crate::decision::{Decision, Flushed, Outcome};
        use crate::log::AttemptStatus;
        let s = MemStore::default();
        let p = s.add_project("/p").unwrap();
        let r = s.add_record(&p, "t").unwrap();
        let d = Decision {
            id: seq_iri(90),
            at: At::from_unix_millis(1),
            record: r,
            finding: None,
            outcome: Outcome::Attempt {
                status: AttemptStatus::Completed,
            },
            rests_on: vec![],
        };
        assert_eq!(s.flush(d).unwrap(), Flushed::NOTHING);
    }

    // Spec §3.5: the anchor never changes. A different root for a
    // repository that has one is refused, the same one again is not.
    #[test]
    fn a_memory_store_records_a_ledger_root_once() {
        let s = MemStore::default();
        assert_eq!(s.ledger_root("R_1").unwrap(), None);
        s.set_ledger_root("R_1", "abc").unwrap();
        s.set_ledger_root("R_1", "abc").unwrap();
        let err = s.set_ledger_root("R_1", "def").unwrap_err();
        assert!(
            matches!(err, StoreError::LedgerRootChanged { ref held, ref found, .. } if held == "abc" && found == "def"),
            "{err:?}"
        );
        assert_eq!(s.ledger_root("R_1").unwrap().as_deref(), Some("abc"));
        assert_eq!(s.ledger_root("R_2").unwrap(), None);
    }

    // Spec §7: only a GitHub that could not be reached, a spent rate limit,
    // or a ledger others kept appending to clears up by waiting. Every
    // other refusal names something to fix first.
    #[test]
    fn only_an_unreachable_a_rate_limited_or_a_contended_ledger_is_transient() {
        use crate::fault::LedgerFault;
        let transient = [
            StoreError::Unreachable {
                store: "s".into(),
                cause: "c".into(),
            },
            StoreError::RateLimited { reset: "r".into() },
            StoreError::Contended {
                store: "s".into(),
                tries: 5,
            },
        ];
        for e in &transient {
            assert!(e.is_transient(), "{e}");
        }
        let lasting = [
            StoreError::Backend("b".into()),
            StoreError::Credential("c".into()),
            StoreError::Tampered {
                id: seq_iri(1),
                detail: "d".into(),
            },
            StoreError::NotOwned {
                id: seq_iri(1),
                searched: vec![],
            },
            StoreError::RestsOnLocalEntry {
                decision: seq_iri(1),
                entry: seq_iri(2),
            },
            StoreError::Ledger(LedgerFault::NotSetUp {
                repo: "acme/widgets".into(),
            }),
            // Routing spec §3.6: an escalation is finished or abandoned, and a
            // tombstone is followed — waiting changes neither.
            StoreError::Escalating {
                id: seq_iri(1),
                to_finish: "fl record escalate x".into(),
            },
            StoreError::Escalated {
                from: seq_iri(1),
                to: seq_iri(2),
            },
            StoreError::Escalation(crate::escalation::EscalationFault::NotMarked {
                id: seq_iri(1),
            }),
        ];
        for e in &lasting {
            assert!(!e.is_transient(), "{e}");
        }
    }

    #[test]
    fn a_message_as_a_clause_drops_its_one_final_period() {
        let e = StoreError::RestsOnLocalEntry {
            decision: seq_iri(1),
            entry: seq_iri(2),
        };
        assert!(
            as_clause(&e).ends_with("Nothing was published"),
            "{}",
            as_clause(&e)
        );
        assert_eq!(as_clause(&"no period"), "no period");
    }

    #[test]
    fn a_ledger_fault_reads_as_itself() {
        use crate::fault::LedgerFault;
        let fault = LedgerFault::NotSetUp {
            repo: "acme/widgets".into(),
        };
        let e: StoreError = fault.clone().into();
        assert_eq!(e.to_string(), fault.to_string());
    }

    // Ruling 20: a root is the anchor every tamper check rests on, so a
    // value that cannot be one is refused where it enters.
    #[test]
    fn a_ledger_root_is_a_full_commit_id_and_a_github_node_id() {
        let sha1 = "0123456789abcdef0123456789abcdef01234567";
        let sha256 = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        for (node, commit) in [
            ("R_1", sha1),
            ("R_kgDOAbCdEf", sha256),
            ("MDEwOlJlcG9zaXRvcnkxMjk2MjY5", sha1),
            ("MDEwOlJlcG9zaXRvcnkx+/==", sha1),
        ] {
            assert_eq!(ledger_root_shape(node, commit), Ok(()), "{node} {commit}");
        }
        for (node, commit, names) in [
            ("R_1", "abc", "abc"),
            (
                "R_1",
                "0123456789ABCDEF0123456789ABCDEF01234567",
                "0123456789ABCDEF",
            ),
            (
                "R_1",
                "0123456789abcdef0123456789abcdef0123456",
                "0123456789abcdef0123456",
            ),
            ("R_1", "g123456789abcdef0123456789abcdef01234567", "g123"),
            ("", sha1, "``"),
            ("1R", sha1, "1R"),
            ("R 1", sha1, "R 1"),
            ("R_1;", sha1, "R_1;"),
        ] {
            let why = ledger_root_shape(node, commit).expect_err(node);
            assert!(why.contains(names), "{why}");
        }
        let longest = format!("R{}", "a".repeat(127));
        assert_eq!(longest.len(), 128);
        assert_eq!(ledger_root_shape(&longest, sha1), Ok(()), "128 characters");
        let long = format!("R{}", "a".repeat(128));
        assert!(ledger_root_shape(&long, sha1).is_err(), "129 characters");
    }
}
