//! The contract every store must meet, one suite per role (spec §6.1).
//!
//! ⚠ A store gets no suite of its own and no privileged path. `MemStore`,
//! `RedbStore` and, later, a GitHub store all run these same functions. A
//! case that only one store can pass is a defect in that store, not a case to
//! move out of here — with one exception: a case that pins a property only a
//! LOCAL store can have (handles numbered per kind from one) lives in
//! `local_handles`, not in the shared suites, because a GitHub tracker's
//! handles are issue numbers shared by records and findings (spec §2.1).
//!
//! `make` returns the store plus a guard to keep alive (a temp directory for
//! a file store, `()` for memory).

use crate::at::At;
use crate::decision::{Decision, LeftLocal, Outcome, TransitionOutcome};
use crate::escalation::{EscalationFault, Escalations, Mark, Tombstone, escalate_command};
use crate::fault::LedgerFault;
use crate::finding::{Finding, FindingState};
use crate::ids::{
    FindingId, GateId, Kind, ProjectId, RecordId, WorkflowId, WorkflowRunId, seq_iri,
};
use crate::iri::Iri;
use crate::log::{Attempt, AttemptStatus, GateRun, PathsTouched};
use crate::model::{
    CommandSpec, GateDef, GateKind, PopulationDelivery, Regret, Selector, State, Transition,
};
use crate::split::{Batch, CachedSegment, LedgerCache, Outbox, RemoteLedger, SplitLedger};
use crate::store::{
    AgentRegistry, Catalog, Handles, Ledger, MessageStore, StateStore, StoreError, Tracker,
    WorkflowStore,
};
use crate::verdict::Verdict;
use std::cell::RefCell;
use std::collections::BTreeSet;

/// Run every case in `cases` against a fresh store from `make`.
///
/// ⚠ `expected` is the number of cases the suite is DECLARED to have, kept
/// beside each list by hand. A floor of "at least one case" would fail only
/// if every case were deleted; an exact count fails as soon as one is. If
/// you add or remove a case on purpose, update the count beside that list
/// in the same change.
fn run_suite<S, G>(suite: &str, expected: usize, cases: &[fn(&S)], make: impl Fn() -> (S, G)) {
    assert_eq!(
        cases.len(),
        expected,
        "the {suite} suite lists {} cases but declares {expected}. A case was added or \
         removed: if that was deliberate, update the count beside the list; if not, \
         restore the case",
        cases.len()
    );
    for case in cases {
        let (s, _guard) = make();
        case(&s);
    }
}

/// The roles a case uses, each bound to the store that backs it (spec
/// §1.3 of the GitHub tracker design). A local store binds itself to every
/// role; a split binding — a GitHub tracker over a local catalog and ledger
/// — binds each to its own. `handles` answers for every kind, routed to
/// whichever store holds that kind.
pub struct Bound<'a> {
    pub catalog: &'a dyn Catalog,
    pub tracker: &'a dyn Tracker,
    pub ledger: &'a dyn Ledger,
    pub handles: &'a dyn Handles,
    pub state: &'a dyn StateStore,
    pub agents: &'a dyn AgentRegistry,
    pub wire: &'a dyn MessageStore,
    pub workflows: &'a dyn WorkflowStore,
}

/// Hands one case its `Bound`. A callback rather than a return value, so a
/// fixture can build adapters that live only for the call — a split
/// binding's `CatalogChecked` borrows two stores the fixture owns.
pub trait Fixture {
    fn with(&self, f: &mut dyn FnMut(&Bound<'_>));
}

/// One store backing every role, plus a guard to keep alive.
pub struct Single<S, G>(pub S, pub G);

impl<
    S: Catalog
        + Tracker
        + Ledger
        + Handles
        + StateStore
        + AgentRegistry
        + MessageStore
        + WorkflowStore,
    G,
> Fixture for Single<S, G>
{
    fn with(&self, f: &mut dyn FnMut(&Bound<'_>)) {
        f(&Bound {
            catalog: &self.0,
            tracker: &self.0,
            ledger: &self.0,
            handles: &self.0,
            state: &self.0,
            agents: &self.0,
            wire: &self.0,
            workflows: &self.0,
        });
    }
}

/// A split ledger to test, with the means to drive its GitHub side.
pub trait SplitFixture {
    fn with_split(&self, f: &mut dyn FnMut(&Bound<'_>, &dyn RemoteControl));
}

/// `SplitLedger` over a local store `S` and a [`MemRemote`] for `R_1`,
/// whose ledger was switched on (a cut-over before every sample entry). A
/// [`Fixture`] too, so the shared ledger suite runs over it. `fl_github`'s
/// fixture swaps `MemRemote` for `GithubLedger` over the fake GitHub.
pub struct SplitOver<S, G>(pub S, pub G);

impl<
    S: Catalog
        + Tracker
        + Ledger
        + Handles
        + Outbox
        + StateStore
        + AgentRegistry
        + MessageStore
        + WorkflowStore,
    G,
> SplitFixture for SplitOver<S, G>
{
    fn with_split(&self, f: &mut dyn FnMut(&Bound<'_>, &dyn RemoteControl)) {
        self.0
            .set_cutover("R_1", &entry_iri(0))
            .expect("a fresh store records a cut-over");
        let remote = MemRemote::new("R_1");
        let split = SplitLedger {
            local: &self.0,
            github: &remote,
        };
        f(
            &Bound {
                catalog: &self.0,
                tracker: &self.0,
                ledger: &split,
                handles: &self.0,
                state: &self.0,
                agents: &self.0,
                wire: &self.0,
                workflows: &self.0,
            },
            &remote,
        );
    }
}

impl<
    S: Catalog
        + Tracker
        + Ledger
        + Handles
        + Outbox
        + StateStore
        + AgentRegistry
        + MessageStore
        + WorkflowStore,
    G,
> Fixture for SplitOver<S, G>
{
    fn with(&self, f: &mut dyn FnMut(&Bound<'_>)) {
        self.with_split(&mut |b, _| f(b));
    }
}

/// [`run_suite`] for cases written against a [`Bound`].
fn run_bound<F: Fixture>(
    suite: &str,
    expected: usize,
    cases: &[fn(&Bound<'_>)],
    make: impl Fn() -> F,
) {
    assert_eq!(
        cases.len(),
        expected,
        "the {suite} suite lists {} cases but declares {expected}. A case was added or \
         removed: if that was deliberate, update the count beside the list; if not, \
         restore the case",
        cases.len()
    );
    for case in cases {
        let fixture = make();
        fixture.with(&mut |b| case(b));
    }
}

/// How many cases [`catalog`] runs. Update deliberately — see [`run_suite`].
const CATALOG_CASES: usize = 5;
/// How many cases [`tracker`] runs. Update deliberately — see [`run_suite`].
const TRACKER_CASES: usize = 14;
/// How many cases [`ledger`] runs. Update deliberately — see [`run_suite`].
const LEDGER_CASES: usize = 4;
/// How many cases [`split_ledger`] runs. Update deliberately — see [`run_suite`].
const SPLIT_LEDGER_CASES: usize = 10;
/// How many cases [`all_roles`] runs. Update deliberately — see [`run_suite`].
const ALL_ROLES_CASES: usize = 7;
/// How many cases [`local_handles`] runs. Update deliberately — see [`run_suite`].
const LOCAL_HANDLES_CASES: usize = 1;
/// How many cases [`ledger_cache`] runs. Update deliberately — see [`run_suite`].
const LEDGER_CACHE_CASES: usize = 6;
/// How many cases [`escalations`] runs. Update deliberately — see [`run_suite`].
const ESCALATION_CASES: usize = 8;

pub fn catalog<S: Catalog + Tracker + crate::routing::Routes, G>(make: impl Fn() -> (S, G)) {
    let cases: &[fn(&S)] = &[
        a_project_round_trips::<S>,
        a_project_root_can_be_changed_and_nothing_else::<S>,
        a_project_is_removed_only_when_nothing_hangs_on_it::<S>,
        affirming_a_gate_moves_only_its_stamp::<S>,
        list_transitions_returns_every_transition_of_one_project_and_no_others::<S>,
    ];
    run_suite("catalog", CATALOG_CASES, cases, make);
}

pub fn tracker<F: Fixture>(make: impl Fn() -> F) {
    let cases: &[fn(&Bound<'_>)] = &[
        list_records_returns_only_the_named_projects_records,
        a_record_state_change_is_visible_on_the_next_read,
        a_finding_round_trips_and_gets_a_real_id,
        withdrawals_are_counted_against_whoever_raised_the_finding,
        findings_are_listed_per_project,
        an_alias_reaches_the_item_it_names,
        an_alias_already_in_use_is_refused_and_names_it,
        an_alias_on_a_finding_reaches_it,
        add_alias_resolves_through_an_existing_alias_to_the_true_primary,
        set_record_state_and_update_finding_through_an_alias_touch_the_primary_once,
        a_finding_raised_against_a_record_alias_stores_the_primary,
        update_finding_keeps_the_stored_aliases_whatever_the_caller_holds,
        an_area_given_at_creation_reads_back,
        an_update_keeps_what_a_finding_was_raised_with,
    ];
    run_bound("tracker", TRACKER_CASES, cases, make);
}

/// The contract every `Ledger` meets: the local stores, and a split ledger
/// over them. Bound-based, so a split binding runs it too.
pub fn ledger<F: Fixture>(make: impl Fn() -> F) {
    let cases: &[fn(&Bound<'_>)] = &[
        the_logs_are_append_only_and_read_back_in_order,
        attempts_are_read_back_per_project,
        a_flush_with_nothing_waiting_still_answers,
        a_run_tied_to_a_record_reads_back_once_after_its_flush,
    ];
    run_bound("ledger", LEDGER_CASES, cases, make);
}

/// What only a split ledger has (GitHub ledger spec §8.2, §8.3): runs tied
/// to a record, the flush, merge by id, the local store succeeding while
/// GitHub fails, a lost answer retried without a duplicate, another
/// repository's entry skipped without blocking, and `NotOwned` from the
/// local catalog.
pub fn split_ledger<F: SplitFixture>(make: impl Fn() -> F) {
    let cases: &[fn(&Bound<'_>, &dyn RemoteControl)] = &[
        runs_tied_to_a_record_reach_github_at_the_flush_and_not_before,
        a_run_tied_to_no_record_is_never_published,
        a_second_flush_publishes_nothing_twice_and_reads_see_each_run_once,
        while_github_is_down_appends_succeed_and_flushes_and_reads_are_refused_until_it_returns,
        another_machines_run_is_read_back_beside_this_ones,
        a_gate_the_local_catalog_never_held_is_not_owned_whatever_github_holds,
        a_commit_whose_answer_was_lost_is_not_duplicated_by_the_next_flush,
        a_pending_entry_of_another_repository_does_not_block_the_decision,
        a_published_entry_is_never_offered_to_github_again,
        a_skipped_entry_is_reported_by_one_flush_only,
    ];
    assert_eq!(
        cases.len(),
        SPLIT_LEDGER_CASES,
        "the split-ledger suite lists {} cases but declares {SPLIT_LEDGER_CASES}. A case was \
         added or removed: if that was deliberate, update the count beside the list; if not, \
         restore the case",
        cases.len()
    );
    for case in cases {
        let fixture = make();
        fixture.with_split(&mut |b, c| case(b, c));
    }
}

/// Cases over every role at once, including ownership and handles.
pub fn all_roles<F: Fixture>(make: impl Fn() -> F) {
    let cases: &[fn(&Bound<'_>)] = &[
        an_id_this_store_never_held_is_not_owned_rather_than_absent,
        a_list_over_a_project_this_store_never_held_is_refused_not_empty,
        a_finding_on_a_record_this_store_never_held_is_refused,
        an_id_of_another_kind_is_owned_but_not_found,
        an_id_of_another_kind_where_a_project_or_record_is_needed_is_refused_as_the_wrong_kind,
        an_id_has_no_handle_under_any_kind_but_its_own,
        no_operation_gives_up_an_owned_id,
    ];
    run_bound("all-roles", ALL_ROLES_CASES, cases, make);
}

/// A property of the LOCAL stores, not of the `Handles` contract: handles
/// are numbered per kind from one. A GitHub tracker's handles are issue
/// numbers shared by records and findings (spec §2.1), so this case is not
/// part of the shared contract (spec §8.1 item 3).
pub fn local_handles<S: Catalog + Tracker + Ledger + Handles + StateStore + AgentRegistry, G>(
    make: impl Fn() -> (S, G),
) {
    let cases: &[fn(&S)] = &[handles_are_per_kind_and_start_at_one::<S>];
    run_suite("local-handles", LOCAL_HANDLES_CASES, cases, make);
}

/// What a local store remembers of a GitHub ledger, per repository `node_id`
/// (GitHub ledger spec §3.2 step 6, §3.3, §3.5 checks 2–4).
pub fn ledger_cache<S: LedgerCache, G>(make: impl Fn() -> (S, G)) {
    let cases: &[fn(&S)] = &[
        the_last_head_is_kept_per_repository_and_replaced::<S>,
        a_cached_file_reads_back_by_path_and_by_its_own_directory_only::<S>,
        a_segment_at_the_same_path_in_another_repository_is_never_returned::<S>,
        cached_under_scans_from_the_directory_not_from_the_start_of_the_repository::<S>,
        remember_commits_the_head_and_every_segment_together::<S>,
        a_cached_file_keeps_bytes_that_are_not_utf8_exactly::<S>,
    ];
    run_suite("ledger-cache", LEDGER_CACHE_CASES, cases, make);
}

/// The roles an escalation case uses (routing spec §3.3, §3.6): a local
/// store's catalog and tracker, and its marks and tombstones — one store.
pub struct EscalationBound<'a> {
    pub catalog: &'a dyn Catalog,
    pub tracker: &'a dyn Tracker,
    pub escalations: &'a dyn Escalations,
}

/// Hands one escalation case its [`EscalationBound`], as [`Fixture`] does.
pub trait EscalationFixture {
    fn with_escalations(&self, f: &mut dyn FnMut(&EscalationBound<'_>));
}

impl<S: Catalog + Tracker + Escalations, G> EscalationFixture for Single<S, G> {
    fn with_escalations(&self, f: &mut dyn FnMut(&EscalationBound<'_>)) {
        f(&EscalationBound {
            catalog: &self.0,
            tracker: &self.0,
            escalations: &self.0,
        });
    }
}

/// What every local store does with an escalation's mark and tombstone
/// (routing spec §3.3, §3.6): a marked item reads as itself and refuses
/// every write, naming the command that finishes it; a tombstoned item
/// reads as `Escalated` from every name it has, refuses every write, and
/// is left out of every list.
pub fn escalations<F: EscalationFixture>(make: impl Fn() -> F) {
    let cases: &[fn(&EscalationBound<'_>)] = &[
        a_mark_reads_back_and_a_second_mark_is_refused,
        unmarking_clears_the_mark_and_a_second_unmark_is_refused,
        a_tombstone_is_made_from_the_mark_and_replaces_it,
        a_tombstoned_item_reads_as_escalated_and_refuses_every_write,
        a_marked_item_refuses_every_write_and_a_finding_about_it_is_allowed,
        a_tombstoned_item_is_left_out_of_every_list,
        an_id_this_store_never_held_has_no_mark_and_no_tombstone,
        an_alias_reaches_the_primary_in_every_escalation_method,
    ];
    assert_eq!(
        cases.len(),
        ESCALATION_CASES,
        "the escalation suite lists {} cases but declares {ESCALATION_CASES}. A case was \
         added or removed: if that was deliberate, update the count beside the list; if not, \
         restore the case",
        cases.len()
    );
    for case in cases {
        let fixture = make();
        fixture.with_escalations(&mut |b| case(b));
    }
}

fn the_last_head_is_kept_per_repository_and_replaced<S: LedgerCache>(s: &S) {
    assert_eq!(s.last_head("R_1").unwrap(), None);
    s.remember("R_1", "c1", &[]).unwrap();
    s.remember("R_1", "c2", &[]).unwrap();
    assert_eq!(s.last_head("R_1").unwrap().as_deref(), Some("c2"));
    assert_eq!(s.last_head("R_2").unwrap(), None);
}

/// Caches `segment` at `path` in `repo`, as a read that validated it at a
/// head `h` does: through `remember`, the only write.
fn put<S: LedgerCache>(s: &S, repo: &str, path: &str, segment: CachedSegment) {
    s.remember(repo, "h", &[(path.to_string(), segment)])
        .unwrap();
}

fn a_cached_file_reads_back_by_path_and_by_its_own_directory_only<S: LedgerCache>(s: &S) {
    let seg = |oid: &str, closed: bool| CachedSegment {
        oid: oid.into(),
        bytes: format!("{oid}\n").into_bytes(),
        closed,
    };
    assert_eq!(s.cached("R_1", "runs/aa/1.jsonl").unwrap(), None);
    assert!(s.cached_under("R_1", "runs/aa").unwrap().is_empty());
    put(s, "R_1", "runs/aa/1.jsonl", seg("o1", true));
    put(s, "R_1", "runs/aa/2.jsonl", seg("o2", false));
    put(s, "R_1", "runs/aab/1.jsonl", seg("o3", false));
    put(s, "R_2", "runs/aa/1.jsonl", seg("o4", false));
    put(s, "R_1", "runs/aa/2.jsonl", seg("o5", true));
    assert_eq!(
        s.cached("R_1", "runs/aa/1.jsonl").unwrap(),
        Some(seg("o1", true))
    );
    assert_eq!(
        s.cached("R_1", "runs/aa/2.jsonl").unwrap(),
        Some(seg("o5", true)),
        "a second write replaces the first"
    );
    let under: Vec<(String, String)> = s
        .cached_under("R_1", "runs/aa")
        .unwrap()
        .into_iter()
        .map(|(p, c)| (p, c.oid))
        .collect();
    assert_eq!(
        under,
        vec![
            ("runs/aa/1.jsonl".to_string(), "o1".to_string()),
            ("runs/aa/2.jsonl".to_string(), "o5".to_string()),
        ],
        "not `runs/aab`, and not another repository's"
    );
}

/// ⚠ The case above's `runs/aab` row (meant to probe the DIRECTORY guard)
/// happens to sort, as a `(repo, path)` key, between `R_1`'s matching rows
/// and `R_2`'s — so a store that walks a range and stops at the first path
/// mismatch never even reaches `R_2`'s row there, whether or not it checks
/// the repository. This case uses the SAME path in both repositories, with
/// no other row sorting between them, so nothing but the repository check
/// itself can keep them apart.
fn a_segment_at_the_same_path_in_another_repository_is_never_returned<S: LedgerCache>(s: &S) {
    let seg = |oid: &str| CachedSegment {
        oid: oid.into(),
        bytes: format!("{oid}\n").into_bytes(),
        closed: false,
    };
    put(s, "R_1", "runs/aa/1.jsonl", seg("o1"));
    put(s, "R_2", "runs/aa/1.jsonl", seg("o2"));

    assert_eq!(s.cached("R_1", "runs/aa/1.jsonl").unwrap(), Some(seg("o1")));
    assert_eq!(s.cached("R_2", "runs/aa/1.jsonl").unwrap(), Some(seg("o2")));

    let under_r1: Vec<(String, String)> = s
        .cached_under("R_1", "runs/aa")
        .unwrap()
        .into_iter()
        .map(|(p, c)| (p, c.oid))
        .collect();
    assert_eq!(
        under_r1,
        vec![("runs/aa/1.jsonl".to_string(), "o1".to_string())],
        "R_2's segment at the identical path must not appear in R_1's read"
    );
}

/// ⚠ Pins `cached_under`'s scan START, not just its stopping condition.
/// `R_1`'s `format` row sorts, as a `(repo, path)` key, before `runs/aa/` —
/// and `R_1`'s `runs/a9/1.jsonl` sorts between `format` and `runs/aa/` too,
/// since `'9'` is less than `'a'`. A scan that starts too early (the whole
/// table, or the repository's own first row) hits one of these before ever
/// reaching `runs/aa`, and an implementation that stops at the first
/// mismatch breaks right there — silently returning an empty or short list,
/// never an error.
fn cached_under_scans_from_the_directory_not_from_the_start_of_the_repository<S: LedgerCache>(
    s: &S,
) {
    let seg = |oid: &str| CachedSegment {
        oid: oid.into(),
        bytes: format!("{oid}\n").into_bytes(),
        closed: false,
    };
    put(s, "R_1", "format", seg("meta"));
    put(s, "R_1", "runs/a9/1.jsonl", seg("a9"));
    put(s, "R_1", "runs/aa/1.jsonl", seg("r1a"));
    put(s, "R_2", "runs/aa/1.jsonl", seg("r2a"));
    put(s, "R_2", "runs/aa/2.jsonl", seg("r2b"));

    let r1: Vec<(String, String)> = s
        .cached_under("R_1", "runs/aa")
        .unwrap()
        .into_iter()
        .map(|(p, c)| (p, c.oid))
        .collect();
    assert_eq!(
        r1,
        vec![("runs/aa/1.jsonl".to_string(), "r1a".to_string())],
        "neither `format` nor `runs/a9` belong under `runs/aa`"
    );

    let r2: Vec<(String, String)> = s
        .cached_under("R_2", "runs/aa")
        .unwrap()
        .into_iter()
        .map(|(p, c)| (p, c.oid))
        .collect();
    assert_eq!(
        r2,
        vec![
            ("runs/aa/1.jsonl".to_string(), "r2a".to_string()),
            ("runs/aa/2.jsonl".to_string(), "r2b".to_string()),
        ],
        "in path order"
    );
}

/// `remember` is the write a read commits with: the head and every segment
/// it validated land together, and a later call only touches what it names
/// — it adds and replaces, it does not wipe what an earlier call cached.
fn remember_commits_the_head_and_every_segment_together<S: LedgerCache>(s: &S) {
    let seg = |oid: &str, closed: bool| CachedSegment {
        oid: oid.into(),
        bytes: format!("{oid}\n").into_bytes(),
        closed,
    };
    assert_eq!(s.last_head("R_1").unwrap(), None);
    s.remember(
        "R_1",
        "c1",
        &[
            ("format".to_string(), seg("f1", true)),
            ("runs/aa/1.jsonl".to_string(), seg("r1", false)),
        ],
    )
    .unwrap();
    assert_eq!(s.last_head("R_1").unwrap().as_deref(), Some("c1"));
    assert_eq!(s.cached("R_1", "format").unwrap(), Some(seg("f1", true)));
    assert_eq!(
        s.cached("R_1", "runs/aa/1.jsonl").unwrap(),
        Some(seg("r1", false))
    );

    // A head-only `remember` (no directory read, as `check_format` makes)
    // still advances the head, and leaves earlier segments alone.
    s.remember("R_1", "c2", &[]).unwrap();
    assert_eq!(s.last_head("R_1").unwrap().as_deref(), Some("c2"));
    assert_eq!(
        s.cached("R_1", "runs/aa/1.jsonl").unwrap(),
        Some(seg("r1", false)),
        "a head-only remember must not touch a segment it does not name"
    );

    // A segment an earlier call cached, that this call does not mention,
    // survives this call: `remember` adds and replaces, it never wipes.
    s.remember(
        "R_1",
        "c3",
        &[("runs/aa/2.jsonl".to_string(), seg("r2", true))],
    )
    .unwrap();
    assert_eq!(s.last_head("R_1").unwrap().as_deref(), Some("c3"));
    assert_eq!(
        s.cached("R_1", "runs/aa/1.jsonl").unwrap(),
        Some(seg("r1", false)),
        "a segment this call did not name is untouched"
    );
    assert_eq!(
        s.cached("R_1", "runs/aa/2.jsonl").unwrap(),
        Some(seg("r2", true))
    );
}

/// ⚠ A file is cached as the bytes GitHub sent, exactly — through every
/// `remember`, whatever head it names. A store that keeps text would have to
/// decode a damaged line lossily, and two different damaged lines would
/// then compare equal (check 4).
fn a_cached_file_keeps_bytes_that_are_not_utf8_exactly<S: LedgerCache>(s: &S) {
    let seg = |oid: &str, bytes: &[u8]| CachedSegment {
        oid: oid.into(),
        bytes: bytes.to_vec(),
        closed: false,
    };
    let one = seg("o1", &[b'a', b'\n', 0xff, b'\n']);
    let two = seg("o2", &[0xfe, b'\n']);
    put(s, "R_1", "runs/aa/1.jsonl", one.clone());
    s.remember("R_1", "c1", &[("runs/aa/2.jsonl".to_string(), two.clone())])
        .unwrap();
    assert_eq!(
        s.cached("R_1", "runs/aa/1.jsonl").unwrap(),
        Some(one.clone())
    );
    assert_eq!(
        s.cached_under("R_1", "runs/aa").unwrap(),
        vec![
            ("runs/aa/1.jsonl".to_string(), one),
            ("runs/aa/2.jsonl".to_string(), two),
        ]
    );
}

fn a_project_round_trips<S: Catalog>(s: &S) {
    let id = s.add_project("/tmp/p").unwrap();
    assert_eq!(s.get_project(&id).unwrap().unwrap().root, "/tmp/p");
    assert_eq!(s.list_projects().unwrap().len(), 1);
}

fn a_project_root_can_be_changed_and_nothing_else<S: Catalog>(s: &S) {
    let id = s.add_project("/tmp/p").unwrap();
    let gate = s
        .add_gate(
            &id,
            "fmt",
            sample_kind(),
            sample_selector(),
            1,
            "abc",
            "owner",
        )
        .unwrap();
    s.set_project_root(&id, "/tmp/q").unwrap();
    assert_eq!(s.get_project(&id).unwrap().unwrap().root, "/tmp/q");
    assert_eq!(s.list_projects().unwrap().len(), 1);
    assert_eq!(s.get_gate(&gate).unwrap().unwrap().project, id);
    // An id that is not a project is refused, never turned into one.
    assert!(
        s.set_project_root(&ProjectId(entry_iri(900)), "/x")
            .is_err()
    );
    assert_eq!(s.list_projects().unwrap().len(), 1);
}

fn a_project_is_removed_only_when_nothing_hangs_on_it<S: Catalog + Tracker>(s: &S) {
    let keep = s.add_project("/tmp/keep").unwrap();
    let gone = s.add_project("/tmp/gone").unwrap();
    assert!(s.remove_project(&gone).unwrap());
    assert_eq!(s.get_project(&gone).unwrap(), None);
    let left: Vec<_> = s
        .list_projects()
        .unwrap()
        .into_iter()
        .map(|p| p.id)
        .collect();
    assert_eq!(left, vec![keep.clone()]);
    // Asking again changes nothing and says so.
    assert!(!s.remove_project(&gone).unwrap());
    // An id that is not a project is refused, never removed.
    assert!(s.remove_project(&ProjectId(entry_iri(900))).is_err());

    // A project that holds a record or a gate stays: its record would be left with no project.
    s.add_record(&keep, "a record").unwrap();
    match s.remove_project(&keep) {
        Err(StoreError::InvalidState(m)) => assert!(
            m.contains("0 gates, 0 transitions and 1 records, so it is not removed"),
            "one space in the refusal: {m}"
        ),
        other => panic!("expected InvalidState, got {other:?}"),
    }
    assert_eq!(s.list_projects().unwrap().len(), 1);
    let other = s.add_project("/tmp/other").unwrap();
    s.add_gate(
        &other,
        "fmt",
        sample_kind(),
        sample_selector(),
        1,
        "abc",
        "owner",
    )
    .unwrap();
    assert!(matches!(
        s.remove_project(&other),
        Err(StoreError::InvalidState(_))
    ));
    assert_eq!(s.list_projects().unwrap().len(), 2);
}

fn affirming_a_gate_moves_only_its_stamp<S: Catalog>(s: &S) {
    let p = s.add_project("/tmp/p").unwrap();
    let g = s
        .add_gate(
            &p,
            "fmt",
            sample_kind(),
            sample_selector(),
            1,
            "abc",
            "owner",
        )
        .unwrap();
    let mut def = s.get_gate(&g).unwrap().unwrap();
    def.authored_at_commit = "def".into();
    s.update_gate(&def).unwrap();
    let back = s.get_gate(&g).unwrap().unwrap();
    assert_eq!(back.authored_at_commit, "def");
    assert_eq!(back.name, "fmt");
}

// `record move` asks which transitions cover a (from, to) pair, so this
// scan decides whether a move is gated at all. A scan that leaked another
// project's transitions would gate a move against the wrong repository's
// tree; one that dropped its own would let a gated move through ungated.
fn list_transitions_returns_every_transition_of_one_project_and_no_others<S: Catalog>(s: &S) {
    let p1 = s.add_project("/p1").unwrap();
    let p2 = s.add_project("/p2").unwrap();
    let p3 = s.add_project("/p3").unwrap();

    for (project, name) in [(&p1, "launch"), (&p1, "ship"), (&p2, "launch")] {
        s.add_transition(Transition {
            project: project.clone(),
            name: name.into(),
            from: State::Review,
            to: State::Done,
            regret: Regret::High,
            gates: vec![],
        })
        .unwrap();
    }

    let mut names: Vec<String> = s
        .list_transitions(&p1)
        .unwrap()
        .into_iter()
        .map(|t| t.name)
        .collect();
    names.sort();
    assert_eq!(names, vec!["launch".to_string(), "ship".to_string()]);
    // Project 2 has a transition of the SAME name, so a scan that keyed
    // on the name alone would return it here.
    assert!(
        s.list_transitions(&p1)
            .unwrap()
            .iter()
            .all(|t| t.project == p1)
    );
    assert_eq!(s.list_transitions(&p2).unwrap().len(), 1);
    assert_eq!(s.list_transitions(&p3).unwrap().len(), 0);
}

fn list_records_returns_only_the_named_projects_records(roles: &Bound<'_>) {
    let p1 = roles.catalog.add_project("/tmp/p").unwrap();
    let p2 = roles.catalog.add_project("/tmp/q").unwrap();
    let r1 = roles.tracker.add_record(&p1, "fix the thing").unwrap();
    let _r2 = roles.tracker.add_record(&p2, "unrelated").unwrap();
    let recs = roles.tracker.list_records(&p1).unwrap();
    assert_eq!(recs.len(), 1);
    assert_eq!(recs[0].id, r1);
    assert_eq!(recs[0].title, "fix the thing");
}

fn a_record_state_change_is_visible_on_the_next_read(roles: &Bound<'_>) {
    let p = roles.catalog.add_project("/tmp/p").unwrap();
    let r = roles.tracker.add_record(&p, "fix the thing").unwrap();
    roles.tracker.set_record_state(&r, State::Doing).unwrap();
    assert_eq!(
        roles.tracker.get_record(&r).unwrap().unwrap().state,
        State::Doing
    );
}

fn a_finding_round_trips_and_gets_a_real_id(roles: &Bound<'_>) {
    let p = roles.catalog.add_project("/p").unwrap();
    let r = roles.tracker.add_record(&p, "t").unwrap();
    let id = roles
        .tracker
        .add_finding(Finding::raise(p, r, "reviewer", "wrong on empty"))
        .unwrap();
    assert_ne!(
        id,
        FindingId(seq_iri(0)),
        "the store must replace the placeholder id"
    );
    let back = roles.tracker.get_finding(&id).unwrap().unwrap();
    assert_eq!(back.id, id);
    assert_eq!(back.state, FindingState::Raised);
}

fn withdrawals_are_counted_against_whoever_raised_the_finding(roles: &Bound<'_>) {
    let p = roles.catalog.add_project("/p").unwrap();
    let r = roles.tracker.add_record(&p, "t").unwrap();

    for claim in ["a", "b"] {
        let id = roles
            .tracker
            .add_finding(Finding::raise(p.clone(), r.clone(), "hasty", claim))
            .unwrap();
        let mut f = roles.tracker.get_finding(&id).unwrap().unwrap();
        f.withdraw("not concrete").unwrap();
        roles.tracker.update_finding(&f).unwrap();
    }
    let id = roles
        .tracker
        .add_finding(Finding::raise(p.clone(), r.clone(), "careful", "c"))
        .unwrap();
    let mut f = roles.tracker.get_finding(&id).unwrap().unwrap();
    let gate = roles
        .catalog
        .add_gate(&p, "g", sample_kind(), sample_selector(), 1, "abc", "owner")
        .unwrap();
    f.attach_reproduction(gate).unwrap();
    roles.tracker.update_finding(&f).unwrap();

    assert_eq!(roles.tracker.withdrawals_by("hasty").unwrap(), 2);
    assert_eq!(roles.tracker.withdrawals_by("careful").unwrap(), 0);
    assert_eq!(roles.tracker.withdrawals_by("nobody").unwrap(), 0);
}

fn findings_are_listed_per_project(roles: &Bound<'_>) {
    let a = roles.catalog.add_project("/a").unwrap();
    let b = roles.catalog.add_project("/b").unwrap();
    let ra = roles.tracker.add_record(&a, "t").unwrap();
    let rb = roles.tracker.add_record(&b, "t").unwrap();
    roles
        .tracker
        .add_finding(Finding::raise(a.clone(), ra, "r", "one"))
        .unwrap();
    roles
        .tracker
        .add_finding(Finding::raise(b, rb, "r", "two"))
        .unwrap();
    assert_eq!(roles.tracker.list_findings(&a).unwrap().len(), 1);
}

pub fn an_alias_reaches_the_item_it_names(roles: &Bound<'_>) {
    let p = roles.catalog.add_project("/p").unwrap();
    let r = roles.tracker.add_record(&p, "t").unwrap();
    let old = Iri::parse("https://github.com/o/r/issues/41").unwrap();
    roles.tracker.add_alias(r.iri(), old.clone()).unwrap();
    let via_alias = roles
        .tracker
        .get_record(&RecordId(old.clone()))
        .unwrap()
        .unwrap();
    assert_eq!(via_alias.id, r);
    assert!(via_alias.also_known_as.contains(&old));
}

pub fn an_alias_already_in_use_is_refused_and_names_it(roles: &Bound<'_>) {
    let p = roles.catalog.add_project("/p").unwrap();
    let a = roles.tracker.add_record(&p, "a").unwrap();
    let b = roles.tracker.add_record(&p, "b").unwrap();
    let old = Iri::parse("https://github.com/o/r/issues/41").unwrap();
    roles.tracker.add_alias(a.iri(), old.clone()).unwrap();
    let err = roles.tracker.add_alias(b.iri(), old.clone()).unwrap_err();
    assert!(
        matches!(err, StoreError::AlreadyExists(ref i) if *i == old),
        "{err:?}"
    );
    // An existing primary id cannot become an alias either.
    let err = roles.tracker.add_alias(b.iri(), a.0.clone()).unwrap_err();
    assert!(matches!(err, StoreError::AlreadyExists(_)), "{err:?}");
}

/// Aliases are not record-only: a `Finding` can carry one too (spec §2.5
/// makes no distinction between the two aliasable kinds).
pub fn an_alias_on_a_finding_reaches_it(roles: &Bound<'_>) {
    let p = roles.catalog.add_project("/p").unwrap();
    let r = roles.tracker.add_record(&p, "t").unwrap();
    let f = roles
        .tracker
        .add_finding(Finding::raise(p, r, "reviewer", "claim"))
        .unwrap();
    let old = Iri::parse("https://github.com/o/r/issues/7").unwrap();
    roles.tracker.add_alias(f.iri(), old.clone()).unwrap();
    let via_alias = roles
        .tracker
        .get_finding(&FindingId(old.clone()))
        .unwrap()
        .unwrap();
    assert_eq!(via_alias.id, f);
    assert!(via_alias.also_known_as.contains(&old));
}

/// `add_alias`'s `primary` argument may itself already be an alias. This
/// pins the one-hop resolution: the new alias reaches the item through
/// `first`, but `ALIASES` never chains — the item ends up with BOTH names in
/// its own `also_known_as`, addressed by the one true primary.
pub fn add_alias_resolves_through_an_existing_alias_to_the_true_primary(roles: &Bound<'_>) {
    let p = roles.catalog.add_project("/p").unwrap();
    let r = roles.tracker.add_record(&p, "t").unwrap();
    let first = Iri::parse("https://github.com/o/r/issues/8").unwrap();
    let second = Iri::parse("https://github.com/o/r/issues/9").unwrap();
    roles.tracker.add_alias(r.iri(), first.clone()).unwrap();
    roles.tracker.add_alias(&first, second.clone()).unwrap();

    let via_second = roles
        .tracker
        .get_record(&RecordId(second.clone()))
        .unwrap()
        .unwrap();
    assert_eq!(
        via_second.id, r,
        "second hop still reaches the true primary"
    );
    assert!(via_second.also_known_as.contains(&first));
    assert!(via_second.also_known_as.contains(&second));
}

/// `set_record_state` and `update_finding` both take an
/// id/struct the caller may have addressed by alias. Either must land on —
/// and stay keyed by — the primary: no phantom second row, no double count.
pub fn set_record_state_and_update_finding_through_an_alias_touch_the_primary_once(
    roles: &Bound<'_>,
) {
    let p = roles.catalog.add_project("/p").unwrap();

    let r = roles.tracker.add_record(&p, "t").unwrap();
    let r_alias = Iri::parse("https://github.com/o/r/issues/10").unwrap();
    roles.tracker.add_alias(r.iri(), r_alias.clone()).unwrap();
    roles
        .tracker
        .set_record_state(&RecordId(r_alias), State::Doing)
        .unwrap();
    assert_eq!(
        roles.tracker.get_record(&r).unwrap().unwrap().state,
        State::Doing
    );
    assert_eq!(
        roles.tracker.list_records(&p).unwrap().len(),
        1,
        "no phantom row under the alias"
    );

    let fid = roles
        .tracker
        .add_finding(Finding::raise(p.clone(), r.clone(), "reviewer", "claim"))
        .unwrap();
    let f_alias = Iri::parse("https://github.com/o/r/issues/11").unwrap();
    roles.tracker.add_alias(fid.iri(), f_alias.clone()).unwrap();
    let mut f = roles
        .tracker
        .get_finding(&FindingId(f_alias.clone()))
        .unwrap()
        .unwrap();
    assert_eq!(
        f.id, fid,
        "get_finding via an alias already answers with the primary id"
    );
    // A caller that still addresses the update by the alias it looked the
    // finding up with, rather than the primary `get_finding` returned.
    f.id = FindingId(f_alias);
    f.withdraw("closing").unwrap();
    roles.tracker.update_finding(&f).unwrap();

    let back = roles.tracker.get_finding(&fid).unwrap().unwrap();
    assert_eq!(back.id, fid, "the stored item's id is always the primary");
    assert_eq!(back.state, FindingState::Withdrawn);
    assert_eq!(
        roles.tracker.list_findings(&p).unwrap().len(),
        1,
        "no phantom row under the alias"
    );
    assert_eq!(
        roles.tracker.withdrawals_by("reviewer").unwrap(),
        1,
        "counted once, not once per row"
    );
}

/// `add_finding` must store the referenced record's
/// PRIMARY id, never whatever alias the caller happened to raise against
/// (e.g. the CLI stores exactly what the user typed) — otherwise two
/// findings against "the same" record could disagree on which IRI names it.
pub fn a_finding_raised_against_a_record_alias_stores_the_primary(roles: &Bound<'_>) {
    let p = roles.catalog.add_project("/p").unwrap();
    let r = roles.tracker.add_record(&p, "t").unwrap();
    let alias = Iri::parse("https://github.com/o/r/issues/12").unwrap();
    roles.tracker.add_alias(r.iri(), alias.clone()).unwrap();

    let fid = roles
        .tracker
        .add_finding(Finding::raise(p, RecordId(alias), "reviewer", "claim"))
        .unwrap();
    let f = roles.tracker.get_finding(&fid).unwrap().unwrap();
    assert_eq!(f.record, r, "the finding stores the record's primary id");
}

/// `update_finding` keeps the STORED
/// `also_known_as` and ignores the caller's. A caller holding a copy read
/// before an `add_alias` must not erase that alias from the item while the
/// alias index still resolves it; a caller that edits the list must not add
/// a name the index cannot resolve.
pub fn update_finding_keeps_the_stored_aliases_whatever_the_caller_holds(roles: &Bound<'_>) {
    let p = roles.catalog.add_project("/p").unwrap();
    let r = roles.tracker.add_record(&p, "t").unwrap();
    let fid = roles
        .tracker
        .add_finding(Finding::raise(p, r, "reviewer", "claim"))
        .unwrap();

    // Read BEFORE the alias exists: this copy's `also_known_as` is empty.
    let mut stale = roles.tracker.get_finding(&fid).unwrap().unwrap();
    let alias = Iri::parse("https://github.com/o/r/issues/13").unwrap();
    roles.tracker.add_alias(fid.iri(), alias.clone()).unwrap();

    stale.withdraw("closing").unwrap();
    let invented = Iri::parse("https://github.com/o/r/issues/14").unwrap();
    stale.also_known_as.push(invented.clone());
    roles.tracker.update_finding(&stale).unwrap();

    let back = roles.tracker.get_finding(&fid).unwrap().unwrap();
    assert_eq!(
        back.state,
        FindingState::Withdrawn,
        "the caller's other fields are written"
    );
    assert_eq!(
        back.also_known_as,
        vec![alias.clone()],
        "the stored aliases are kept and the caller's list is ignored"
    );
    assert_eq!(
        roles
            .tracker
            .get_finding(&FindingId(alias))
            .unwrap()
            .unwrap()
            .id,
        fid,
        "the alias still resolves"
    );
}

/// Routing spec §1.1: an area given when an item is made is stored with it
/// and reads back.
fn an_area_given_at_creation_reads_back(roles: &Bound<'_>) {
    let p = roles.catalog.add_project("/p").unwrap();
    let r = roles
        .tracker
        .add_record_with_area(&p, "t", Some("code"))
        .unwrap();
    assert_eq!(
        roles
            .tracker
            .get_record(&r)
            .unwrap()
            .unwrap()
            .area
            .as_deref(),
        Some("code")
    );
    let mut f = Finding::raise(p, r, "reviewer", "claim");
    f.area = Some("code".into());
    let id = roles.tracker.add_finding(f).unwrap();
    assert_eq!(
        roles
            .tracker
            .get_finding(&id)
            .unwrap()
            .unwrap()
            .area
            .as_deref(),
        Some("code")
    );
}

/// Routing spec §1.1: an item keeps its area for its whole life — and a
/// finding its record, its raiser and its security mark: an update never
/// takes them from the caller.
fn an_update_keeps_what_a_finding_was_raised_with(roles: &Bound<'_>) {
    let p = roles.catalog.add_project("/p").unwrap();
    let r = roles
        .tracker
        .add_record_with_area(&p, "t", Some("code"))
        .unwrap();
    let other = roles
        .tracker
        .add_record_with_area(&p, "u", Some("code"))
        .unwrap();
    let mut f = Finding::raise(p, r.clone(), "reviewer", "claim");
    f.area = Some("code".into());
    let id = roles.tracker.add_finding(f).unwrap();
    let mut changed = roles.tracker.get_finding(&id).unwrap().unwrap();
    changed.area = Some("tests".into());
    changed.record = other;
    changed.security = true;
    changed.raised_by = "someone else".into();
    changed.withdraw("no").unwrap();
    roles.tracker.update_finding(&changed).unwrap();
    let back = roles.tracker.get_finding(&id).unwrap().unwrap();
    assert_eq!(
        back.state,
        FindingState::Withdrawn,
        "the caller's state is written"
    );
    assert_eq!(
        (
            back.area.as_deref(),
            back.record,
            back.security,
            back.raised_by.as_str()
        ),
        (Some("code"), r, false, "reviewer")
    );
}

fn the_logs_are_append_only_and_read_back_in_order(roles: &Bound<'_>) {
    let p = roles.catalog.add_project("/tmp/p").unwrap();
    let g = roles
        .catalog
        .add_gate(
            &p,
            "fmt",
            sample_kind(),
            sample_selector(),
            1,
            "abc",
            "owner",
        )
        .unwrap();
    roles
        .ledger
        .append_gate_run(sample_run(g.clone(), "abc", 3))
        .unwrap();
    roles
        .ledger
        .append_gate_run(sample_run(g.clone(), "def", 5))
        .unwrap();
    let runs = roles.ledger.gate_runs(&g).unwrap();
    assert_eq!(runs.len(), 2);
    assert_eq!(runs[0].commit, "abc");
    assert_eq!(runs[1].population, 5);
}

fn attempts_are_read_back_per_project(roles: &Bound<'_>) {
    let p1 = roles.catalog.add_project("/p1").unwrap();
    let p2 = roles.catalog.add_project("/p2").unwrap();
    let r1 = roles.tracker.add_record(&p1, "a").unwrap();
    let r2 = roles.tracker.add_record(&p2, "b").unwrap();
    for a in [
        sample_attempt(1, &p1, &r1),
        sample_attempt(2, &p2, &r2),
        sample_attempt(3, &p1, &r1),
    ] {
        roles.ledger.append_attempt(a).unwrap();
    }
    let ids = |p: &ProjectId| -> Vec<Option<Iri>> {
        roles
            .ledger
            .attempts(p)
            .unwrap()
            .into_iter()
            .map(|a| a.id)
            .collect()
    };
    assert_eq!(ids(&p1), vec![Some(entry_iri(1)), Some(entry_iri(3))]);
    assert_eq!(ids(&p2), vec![Some(entry_iri(2))]);
}

fn a_flush_with_nothing_waiting_still_answers(roles: &Bound<'_>) {
    let p = roles.catalog.add_project("/p").unwrap();
    let r = roles.tracker.add_record(&p, "t").unwrap();
    roles
        .ledger
        .flush(sample_decision(1, &r, vec![]))
        .expect("a flush with nothing waiting is not an error");
}

/// A project with one gate and one record.
fn record_world(roles: &Bound<'_>) -> (ProjectId, GateId, RecordId) {
    let p = roles.catalog.add_project("/p").unwrap();
    let g = roles
        .catalog
        .add_gate(&p, "g", sample_kind(), sample_selector(), 1, "abc", "o")
        .unwrap();
    let r = roles.tracker.add_record(&p, "t").unwrap();
    (p, g, r)
}

fn run_ids(runs: Vec<GateRun>) -> Vec<Option<Iri>> {
    runs.into_iter().map(|r| r.id).collect()
}

fn a_run_tied_to_a_record_reads_back_once_after_its_flush(roles: &Bound<'_>) {
    let (_p, g, r) = record_world(roles);
    let run = sample_record_run(1, &g, Some(&r));
    let id = run.id.clone().unwrap();
    roles.ledger.append_gate_run(run).unwrap();
    roles
        .ledger
        .flush(sample_decision(1, &r, vec![id.clone()]))
        .unwrap();
    assert_eq!(run_ids(roles.ledger.gate_runs(&g).unwrap()), vec![Some(id)]);
}

fn runs_tied_to_a_record_reach_github_at_the_flush_and_not_before(
    roles: &Bound<'_>,
    ctl: &dyn RemoteControl,
) {
    let (_p, g, r) = record_world(roles);
    let run = sample_record_run(1, &g, Some(&r));
    roles.ledger.append_gate_run(run.clone()).unwrap();
    assert!(
        ctl.remote().gate_runs(&g).unwrap().is_empty(),
        "an append publishes nothing"
    );
    roles
        .ledger
        .flush(sample_decision(1, &r, vec![run.id.clone().unwrap()]))
        .unwrap();
    assert_eq!(run_ids(ctl.remote().gate_runs(&g).unwrap()), vec![run.id]);
}

fn a_run_tied_to_no_record_is_never_published(roles: &Bound<'_>, ctl: &dyn RemoteControl) {
    let (_p, g, r) = record_world(roles);
    let untied = sample_record_run(1, &g, None);
    let tied = sample_record_run(2, &g, Some(&r));
    roles.ledger.append_gate_run(untied).unwrap();
    roles.ledger.append_gate_run(tied.clone()).unwrap();
    roles
        .ledger
        .flush(sample_decision(1, &r, vec![tied.id.clone().unwrap()]))
        .unwrap();
    assert_eq!(run_ids(ctl.remote().gate_runs(&g).unwrap()), vec![tied.id]);
}

fn a_second_flush_publishes_nothing_twice_and_reads_see_each_run_once(
    roles: &Bound<'_>,
    ctl: &dyn RemoteControl,
) {
    let (_p, g, r) = record_world(roles);
    let run = sample_record_run(1, &g, Some(&r));
    let id = run.id.clone().unwrap();
    roles.ledger.append_gate_run(run).unwrap();
    roles
        .ledger
        .flush(sample_decision(1, &r, vec![id.clone()]))
        .unwrap();
    // The second decision rests on a run that is already published.
    roles
        .ledger
        .flush(sample_decision(2, &r, vec![id.clone()]))
        .unwrap();
    assert_eq!(
        run_ids(ctl.remote().gate_runs(&g).unwrap()),
        vec![Some(id.clone())]
    );
    assert_eq!(run_ids(roles.ledger.gate_runs(&g).unwrap()), vec![Some(id)]);
}

// ⚠ Spec §2.2 and decision 8: the local store keeps every entry while
// GitHub is down; the decision is refused; reads are errors, not the local
// half; and the next flush publishes what was left behind.
fn while_github_is_down_appends_succeed_and_flushes_and_reads_are_refused_until_it_returns(
    roles: &Bound<'_>,
    ctl: &dyn RemoteControl,
) {
    let (p, g, r) = record_world(roles);
    let run = sample_record_run(1, &g, Some(&r));
    let attempt = sample_attempt(2, &p, &r);
    ctl.set_down(true);
    roles.ledger.append_gate_run(run.clone()).unwrap();
    roles.ledger.append_attempt(attempt.clone()).unwrap();
    assert!(
        roles
            .ledger
            .flush(sample_decision(1, &r, vec![attempt.id.clone().unwrap()]))
            .is_err(),
        "a flush GitHub cannot take refuses the decision"
    );
    assert!(
        roles.ledger.gate_runs(&g).is_err(),
        "unreachable is not empty"
    );
    ctl.set_down(false);
    assert!(ctl.remote().gate_runs(&g).unwrap().is_empty());
    roles
        .ledger
        .flush(sample_decision(2, &r, vec![run.id.clone().unwrap()]))
        .unwrap();
    assert_eq!(run_ids(ctl.remote().gate_runs(&g).unwrap()), vec![run.id]);
    assert_eq!(
        ctl.remote()
            .attempts(&p)
            .unwrap()
            .into_iter()
            .map(|a| a.id)
            .collect::<Vec<_>>(),
        vec![attempt.id],
        "the attempt left behind goes out with the next flush"
    );
}

fn another_machines_run_is_read_back_beside_this_ones(roles: &Bound<'_>, ctl: &dyn RemoteControl) {
    let (_p, g, r) = record_world(roles);
    let mine = sample_record_run(1, &g, Some(&r));
    roles.ledger.append_gate_run(mine.clone()).unwrap();
    let theirs = sample_record_run(2, &g, Some(&r));
    ctl.remote()
        .publish(&Batch {
            decision: sample_decision(9, &r, vec![theirs.id.clone().unwrap()]),
            runs: vec![theirs.clone()],
            attempts: vec![],
        })
        .unwrap();
    assert_eq!(
        run_ids(roles.ledger.gate_runs(&g).unwrap()),
        vec![mine.id, theirs.id]
    );
}

fn a_gate_the_local_catalog_never_held_is_not_owned_whatever_github_holds(
    roles: &Bound<'_>,
    _ctl: &dyn RemoteControl,
) {
    let err = roles.ledger.gate_runs(&GateId(stranger())).unwrap_err();
    assert!(matches!(err, StoreError::NotOwned { .. }), "{err:?}");
}

// ⚠ Spec §3.2 step 5 and §8.3: a commit that landed before its answer was
// lost may read, to fl, as an outright failure — or, if the remote rereads
// the ledger and finds its own commit, as a success. Either way, the run is
// never published twice.
fn a_commit_whose_answer_was_lost_is_not_duplicated_by_the_next_flush(
    roles: &Bound<'_>,
    ctl: &dyn RemoteControl,
) {
    let (_p, g, r) = record_world(roles);
    let run = sample_record_run(1, &g, Some(&r));
    let id = run.id.clone().unwrap();
    roles.ledger.append_gate_run(run).unwrap();
    ctl.lose_next_answer();
    let first = roles.ledger.flush(sample_decision(1, &r, vec![id.clone()]));
    if first.is_ok() {
        // A remote that reread the ledger already landed the run on this
        // first flush: the second flush below must find it already there,
        // not add a second copy of its own.
        assert_eq!(
            run_ids(ctl.remote().gate_runs(&g).unwrap()),
            vec![Some(id.clone())],
            "the run already landed before the second flush"
        );
    }
    let flushed = roles
        .ledger
        .flush(sample_decision(2, &r, vec![id.clone()]))
        .unwrap();
    assert!(
        flushed.commit.is_some(),
        "the new decision is new: a commit"
    );
    assert_eq!(
        run_ids(ctl.remote().gate_runs(&g).unwrap()),
        vec![Some(id.clone())],
        "the retry added no second copy"
    );
    assert_eq!(run_ids(roles.ledger.gate_runs(&g).unwrap()), vec![Some(id)]);
}

// ⚠ Spec §2.1: skipped and reported, never an error that blocks.
fn a_pending_entry_of_another_repository_does_not_block_the_decision(
    roles: &Bound<'_>,
    ctl: &dyn RemoteControl,
) {
    let (_p, g, r) = record_world(roles);
    let theirs = ctl.foreign_record();
    let mine = sample_record_run(1, &g, Some(&r));
    let other = sample_record_run(2, &g, Some(&theirs));
    roles.ledger.append_gate_run(mine.clone()).unwrap();
    roles.ledger.append_gate_run(other.clone()).unwrap();
    let flushed = roles
        .ledger
        .flush(sample_decision(1, &r, vec![mine.id.clone().unwrap()]))
        .unwrap();
    assert_eq!(
        flushed.left_local,
        vec![LeftLocal::OtherRepository {
            entry: other.id.clone().unwrap(),
            record: theirs,
        }]
    );
    assert_eq!(run_ids(ctl.remote().gate_runs(&g).unwrap()), vec![mine.id]);
}

// ⚠ Spec §2.1, §3.2 step 6: a published entry is marked, so no later flush
// offers it again. Seen in the batches, because GitHub's de-duplication
// would hide a missing mark from every read.
fn a_published_entry_is_never_offered_to_github_again(roles: &Bound<'_>, ctl: &dyn RemoteControl) {
    let (_p, g, r) = record_world(roles);
    let first = sample_record_run(1, &g, Some(&r));
    roles.ledger.append_gate_run(first.clone()).unwrap();
    roles
        .ledger
        .flush(sample_decision(1, &r, vec![first.id.clone().unwrap()]))
        .unwrap();
    let second = sample_record_run(2, &g, Some(&r));
    roles.ledger.append_gate_run(second.clone()).unwrap();
    roles
        .ledger
        .flush(sample_decision(2, &r, vec![second.id.clone().unwrap()]))
        .unwrap();
    let batches = ctl.batches();
    assert_eq!(batches.len(), 2, "one batch per flush");
    assert_eq!(run_ids(batches[0].runs.clone()), vec![first.id]);
    assert_eq!(
        run_ids(batches[1].runs.clone()),
        vec![second.id],
        "the first run was published and is not offered again"
    );
}

// ⚠ Spec §2.1: an entry another repository owns is reported by the flush
// that skips it, and by no later one. A foreign ATTEMPT is skipped the same
// way as a foreign run — covering both guards the attempt branch's own
// `set_aside` push, which a run-only case cannot catch.
fn a_skipped_entry_is_reported_by_one_flush_only(roles: &Bound<'_>, ctl: &dyn RemoteControl) {
    let (p, g, r) = record_world(roles);
    let theirs = ctl.foreign_record();
    let other = sample_record_run(1, &g, Some(&theirs));
    let elsewhere = sample_attempt(2, &p, &theirs);
    roles.ledger.append_gate_run(other).unwrap();
    roles.ledger.append_attempt(elsewhere).unwrap();
    let first = roles.ledger.flush(sample_decision(1, &r, vec![])).unwrap();
    assert_eq!(first.left_local.len(), 2, "{first:?}");
    let second = roles.ledger.flush(sample_decision(2, &r, vec![])).unwrap();
    assert!(second.left_local.is_empty(), "{second:?}");
    let batches = ctl.batches();
    assert_eq!(batches.len(), 2, "one batch per flush");
    assert!(
        batches
            .iter()
            .all(|b| b.runs.is_empty() && b.attempts.is_empty()),
        "never published"
    );
}

/// Asserts that every result is `NotOwned` and names `id`. Each result is
/// labelled with the method that produced it, so a failure says which
/// method answered for an id its store never held.
fn assert_all_not_owned(id: &Iri, results: Vec<(&str, Result<(), StoreError>)>) {
    assert!(
        !results.is_empty(),
        "no methods were asked, so nothing was checked"
    );
    for (method, result) in results {
        match result {
            Err(e @ StoreError::NotOwned { .. }) => {
                assert!(e.to_string().contains(id.as_str()), "{method}: {e}");
            }
            other => panic!("{method} answered {other:?} for an id its store never held"),
        }
    }
}

// ⚠ Every method that takes an id must refuse a stranger with `NotOwned`,
// never answer `None`, and never act on it. One case per shape, so a store
// that skips the check in any single method fails here by name.
fn an_id_this_store_never_held_is_not_owned_rather_than_absent(roles: &Bound<'_>) {
    let id = stranger();
    let (p, g, r, f) = (
        ProjectId(id.clone()),
        GateId(id.clone()),
        RecordId(id.clone()),
        FindingId(id.clone()),
    );
    let gate_def = GateDef {
        id: g.clone(),
        project: p.clone(),
        name: "g".into(),
        kind: sample_kind(),
        selector: sample_selector(),
        min_population: 1,
        authored_at_commit: "abc".into(),
        authored_by: "o".into(),
        last_pass_commit: None,
    };
    let mut finding = Finding::raise(p.clone(), r.clone(), "a", "c");
    finding.id = f.clone();
    assert_all_not_owned(
        &id,
        vec![
            ("get_project", roles.catalog.get_project(&p).map(drop)),
            ("get_gate", roles.catalog.get_gate(&g).map(drop)),
            ("get_record", roles.tracker.get_record(&r).map(drop)),
            ("get_finding", roles.tracker.get_finding(&f).map(drop)),
            (
                "get_transition",
                roles.catalog.get_transition(&p, "launch").map(drop),
            ),
            ("gate_runs", roles.ledger.gate_runs(&g).map(drop)),
            ("update_gate", roles.catalog.update_gate(&gate_def)),
            ("update_finding", roles.tracker.update_finding(&finding)),
            (
                "set_record_state",
                roles.tracker.set_record_state(&r, State::Doing),
            ),
            (
                "add_gate",
                roles
                    .catalog
                    .add_gate(&p, "g", sample_kind(), sample_selector(), 1, "abc", "o")
                    .map(drop),
            ),
            ("add_record", roles.tracker.add_record(&p, "t").map(drop)),
            (
                "add_finding",
                roles.tracker.add_finding(finding.clone()).map(drop),
            ),
            (
                "add_transition",
                roles.catalog.add_transition(Transition {
                    project: p.clone(),
                    name: "launch".into(),
                    from: State::Review,
                    to: State::Done,
                    regret: Regret::High,
                    gates: vec![],
                }),
            ),
        ],
    );
}

fn a_list_over_a_project_this_store_never_held_is_refused_not_empty(roles: &Bound<'_>) {
    let id = stranger();
    let p = ProjectId(id.clone());
    assert_all_not_owned(
        &id,
        vec![
            ("list_gates", roles.catalog.list_gates(&p).map(drop)),
            (
                "list_transitions",
                roles.catalog.list_transitions(&p).map(drop),
            ),
            ("list_records", roles.tracker.list_records(&p).map(drop)),
            ("list_findings", roles.tracker.list_findings(&p).map(drop)),
            ("attempts", roles.ledger.attempts(&p).map(drop)),
        ],
    );
}

// The project is held, so only the record check can refuse this. A store
// that checked the project alone would store a finding about a record it
// never held.
fn a_finding_on_a_record_this_store_never_held_is_refused(roles: &Bound<'_>) {
    let p = roles.catalog.add_project("/p").unwrap();
    let id = stranger();
    let finding = Finding::raise(p.clone(), RecordId(id.clone()), "a", "c");
    assert_all_not_owned(
        &id,
        vec![("add_finding", roles.tracker.add_finding(finding).map(drop))],
    );
    assert!(
        roles.tracker.list_findings(&p).unwrap().is_empty(),
        "nothing may be stored"
    );
}

fn an_id_of_another_kind_is_owned_but_not_found(roles: &Bound<'_>) {
    let p = roles.catalog.add_project("/p").unwrap();
    let as_gate = GateId(p.0.clone());
    assert_eq!(roles.catalog.get_gate(&as_gate).unwrap(), None);
}

/// Asserts that every result is `WrongKind` for `id`, naming `expected` and
/// `found`. Each result is labelled with the method that produced it, so a
/// failure says which method answered for an item of the wrong kind.
fn assert_all_wrong_kind(
    id: &Iri,
    expected: Kind,
    found: Kind,
    results: Vec<(&str, Result<(), StoreError>)>,
) {
    assert!(
        !results.is_empty(),
        "no methods were asked, so nothing was checked"
    );
    for (method, result) in results {
        match result {
            Err(StoreError::WrongKind {
                id: ref got,
                expected: e,
                found: f,
            }) if got == id && e == expected && f == found => {}
            other => panic!(
                "{method} answered {other:?} for a {} passed as a {}; it must be WrongKind",
                found.as_wire(),
                expected.as_wire()
            ),
        }
    }
}

// An id this store DOES hold, but as another kind,
// passed where a project (or `add_finding`'s record) is needed. An empty
// list would claim the store looked at a project and found nothing in it;
// `NotOwned` would claim the store never held the id. Both are false, so
// every project-taking method must answer `WrongKind`, and act on nothing.
fn an_id_of_another_kind_where_a_project_or_record_is_needed_is_refused_as_the_wrong_kind(
    roles: &Bound<'_>,
) {
    let p = roles.catalog.add_project("/p").unwrap();
    let g = roles
        .catalog
        .add_gate(&p, "g", sample_kind(), sample_selector(), 1, "abc", "o")
        .unwrap();
    let r = roles.tracker.add_record(&p, "t").unwrap();
    let as_project = ProjectId(g.0.clone());
    assert_all_wrong_kind(
        g.iri(),
        Kind::Project,
        Kind::Gate,
        vec![
            (
                "list_gates",
                roles.catalog.list_gates(&as_project).map(drop),
            ),
            (
                "list_transitions",
                roles.catalog.list_transitions(&as_project).map(drop),
            ),
            (
                "list_records",
                roles.tracker.list_records(&as_project).map(drop),
            ),
            (
                "list_findings",
                roles.tracker.list_findings(&as_project).map(drop),
            ),
            ("attempts", roles.ledger.attempts(&as_project).map(drop)),
            (
                "get_transition",
                roles
                    .catalog
                    .get_transition(&as_project, "launch")
                    .map(drop),
            ),
            (
                "add_gate",
                roles
                    .catalog
                    .add_gate(
                        &as_project,
                        "g",
                        sample_kind(),
                        sample_selector(),
                        1,
                        "abc",
                        "o",
                    )
                    .map(drop),
            ),
            (
                "add_transition",
                roles.catalog.add_transition(Transition {
                    project: as_project.clone(),
                    name: "launch".into(),
                    from: State::Review,
                    to: State::Done,
                    regret: Regret::High,
                    gates: vec![],
                }),
            ),
            (
                "add_record",
                roles.tracker.add_record(&as_project, "t").map(drop),
            ),
            (
                "add_finding (project)",
                roles
                    .tracker
                    .add_finding(Finding::raise(as_project.clone(), r.clone(), "a", "c"))
                    .map(drop),
            ),
        ],
    );
    // The project is right, so only the record's kind can refuse this.
    assert_all_wrong_kind(
        g.iri(),
        Kind::Record,
        Kind::Gate,
        vec![(
            "add_finding (record)",
            roles
                .tracker
                .add_finding(Finding::raise(p.clone(), RecordId(g.0.clone()), "a", "c"))
                .map(drop),
        )],
    );
    // Nothing was minted by any refused `add_*`: each kind's next handle is
    // still free.
    assert_eq!(roles.handles.resolve_handle(Kind::Gate, 2).unwrap(), None);
    assert_eq!(roles.handles.resolve_handle(Kind::Record, 2).unwrap(), None);
    assert_eq!(
        roles.handles.resolve_handle(Kind::Finding, 1).unwrap(),
        None
    );
    assert!(roles.catalog.list_transitions(&p).unwrap().is_empty());
}

fn handles_are_per_kind_and_start_at_one<
    S: Catalog + Tracker + Ledger + Handles + StateStore + AgentRegistry,
>(
    s: &S,
) {
    let p = s.add_project("/p").unwrap();
    let g = s
        .add_gate(&p, "g", sample_kind(), sample_selector(), 1, "abc", "o")
        .unwrap();
    let r = s.add_record(&p, "t").unwrap();
    let f = s
        .add_finding(Finding::raise(p.clone(), r.clone(), "a", "c"))
        .unwrap();
    let st = s
        .upsert_state(crate::state::UpsertStateArgs {
            scope: crate::state::StateScope::Workspace,
            slug: "rule".into(),
            sensitivity: crate::state::SensitivityPatch::Inherit,
            payload: crate::state::StatePayload::Handoff(crate::state::HandoffEntry {
                summary: "ok".into(),
                shipped: vec![],
                in_flight: vec![],
                blockers: vec![],
                next_steps: vec![],
                notes: None,
            }),
            at: At::from_unix_millis(1),
            by: "o".into(),
        })
        .unwrap();
    let ag = s
        .register_agent(crate::agent::RegisterAgentArgs {
            display_name: "Ferris".into(),
            email: None,
            project: "ferroloop".into(),
            role: crate::agent::AgentRole::Lead,
            extra_areas: vec![],
            create_area: true,
            replace: false,
            at: At::from_unix_millis(1),
            by: "o".into(),
        })
        .unwrap();
    assert_eq!(s.handle_of(Kind::Finding, f.iri()).unwrap(), Some(1));
    assert_eq!(s.handle_of(Kind::Project, p.iri()).unwrap(), Some(1));
    assert_eq!(s.handle_of(Kind::Gate, g.iri()).unwrap(), Some(1));
    assert_eq!(s.handle_of(Kind::Record, r.iri()).unwrap(), Some(1));
    assert_eq!(s.handle_of(Kind::State, st.id.iri()).unwrap(), Some(1));
    assert_eq!(s.handle_of(Kind::Agent, ag.id.iri()).unwrap(), Some(1));
    assert_eq!(
        s.resolve_handle(Kind::Gate, 1).unwrap().as_ref(),
        Some(g.iri())
    );
    assert_eq!(
        s.resolve_handle(Kind::State, 1).unwrap().as_ref(),
        Some(st.id.iri())
    );
    assert_eq!(
        s.resolve_handle(Kind::Agent, 1).unwrap().as_ref(),
        Some(ag.id.iri())
    );
    assert_eq!(s.resolve_handle(Kind::Gate, 2).unwrap(), None);
    assert_eq!(s.resolve_handle(Kind::Finding, 0).unwrap(), None);
}

// `refs::show` prints a handle only when
// `handle_of(kind, id)` answers `Some`, so an id held under another kind must
// answer `None` — never the handle it has under its OWN kind. A store that
// ignored `kind` would answer `Some` in every row that must be `None`.
fn an_id_has_no_handle_under_any_kind_but_its_own(roles: &Bound<'_>) {
    let p = roles.catalog.add_project("/p").unwrap();
    let g = roles
        .catalog
        .add_gate(&p, "g", sample_kind(), sample_selector(), 1, "abc", "o")
        .unwrap();
    let r = roles.tracker.add_record(&p, "t").unwrap();
    let f = roles
        .tracker
        .add_finding(Finding::raise(p.clone(), r.clone(), "a", "c"))
        .unwrap();
    let st = roles
        .state
        .upsert_state(crate::state::UpsertStateArgs {
            scope: crate::state::StateScope::Workspace,
            slug: "rule".into(),
            sensitivity: crate::state::SensitivityPatch::Inherit,
            payload: crate::state::StatePayload::Handoff(crate::state::HandoffEntry {
                summary: "ok".into(),
                shipped: vec![],
                in_flight: vec![],
                blockers: vec![],
                next_steps: vec![],
                notes: None,
            }),
            at: At::from_unix_millis(1),
            by: "o".into(),
        })
        .unwrap();
    let ag = roles
        .agents
        .register_agent(crate::agent::RegisterAgentArgs {
            display_name: "Ferris".into(),
            email: None,
            project: "ferroloop".into(),
            role: crate::agent::AgentRole::Lead,
            extra_areas: vec![],
            create_area: true,
            replace: false,
            at: At::from_unix_millis(1),
            by: "o".into(),
        })
        .unwrap();
    let msg = roles
        .wire
        .send_wire(crate::ferrowire::SendWireArgs {
            id: None,
            sender_id: Some(ag.id.clone()),
            sender_name: "ferris".into(),
            sender_host: None,
            to: crate::ferrowire::WireAddress::All,
            kind: crate::ferrowire::MessageKind::Mail,
            urgency: crate::ferrowire::MessageUrgency::Normal,
            durable: false,
            subject: "ping".into(),
            body: "pong".into(),
            reply_to: None,
            thread_id: None,
            deadline_at: None,
            at: At::from_unix_millis(1),
        })
        .unwrap()
        .0;
    let wf = roles
        .workflows
        .upsert_workflow_def(sample_workflow_def(
            WorkflowId(seq_iri(9001)),
            p.clone(),
            "flow-a",
        ))
        .unwrap();
    let wfr = roles
        .workflows
        .create_workflow_run(
            crate::workflow::WorkflowRun::new(
                WorkflowRunId(seq_iri(9002)),
                &wf,
                "Run 1",
                At::from_unix_millis(1),
                "o",
            )
            .unwrap(),
        )
        .unwrap();
    let held = [
        (Kind::Project, p.0),
        (Kind::Gate, g.0),
        (Kind::Record, r.0),
        (Kind::Finding, f.0),
        (Kind::State, st.id.0),
        (Kind::Agent, ag.id.0),
        (Kind::Message, msg.id.0),
        (Kind::Workflow, wf.id.0),
        (Kind::WorkflowRun, wfr.id.0),
    ];
    for own in Kind::ALL {
        assert!(
            held.iter().any(|(k, _)| k == own),
            "no id of kind {} was minted, so its row was never checked",
            own.as_wire()
        );
    }
    for (own, id) in &held {
        if *own == Kind::Message {
            assert_eq!(
                roles.handles.handle_of(*own, id).unwrap(),
                None,
                "messages do not consume sequential numeric handles"
            );
        } else {
            let h = roles
                .handles
                .handle_of(*own, id)
                .unwrap()
                .unwrap_or_else(|| panic!("{id} has no handle as its own kind"));
            assert_eq!(
                roles.handles.resolve_handle(*own, h).unwrap().as_ref(),
                Some(id),
                "{id}'s handle resolves back to it"
            );
        }
        for other in Kind::ALL.iter().filter(|k| *k != own) {
            assert_eq!(
                roles.handles.handle_of(*other, id).unwrap(),
                None,
                "a {} id has no {} handle",
                own.as_wire(),
                other.as_wire()
            );
        }
    }
}

/// Spec §2.6 / the deletion ruling: ownership is membership, and nothing
/// removes an entry. Every id minted along the way must still be owned at
/// the end.
fn no_operation_gives_up_an_owned_id(roles: &Bound<'_>) {
    let p = roles.catalog.add_project("/p").unwrap();
    let g = roles
        .catalog
        .add_gate(&p, "g", sample_kind(), sample_selector(), 1, "abc", "o")
        .unwrap();
    let r = roles.tracker.add_record(&p, "t").unwrap();
    let f = roles
        .tracker
        .add_finding(Finding::raise(p.clone(), r.clone(), "a", "c"))
        .unwrap();
    let mut def = roles.catalog.get_gate(&g).unwrap().unwrap();
    def.authored_at_commit = "def".into();
    roles.catalog.update_gate(&def).unwrap();
    roles.tracker.set_record_state(&r, State::Doing).unwrap();
    let mut fin = roles.tracker.get_finding(&f).unwrap().unwrap();
    fin.withdraw("x").unwrap();
    roles.tracker.update_finding(&fin).unwrap();
    roles
        .ledger
        .append_gate_run(sample_run(g.clone(), "abc", 1))
        .unwrap();
    assert!(roles.catalog.get_project(&p).unwrap().is_some());
    assert!(roles.catalog.get_gate(&g).unwrap().is_some());
    assert!(roles.tracker.get_record(&r).unwrap().is_some());
    assert!(roles.tracker.get_finding(&f).unwrap().is_some());
}

/// A project, a record in it, and a finding about the record.
fn escalation_world(b: &EscalationBound<'_>) -> (ProjectId, RecordId, FindingId) {
    let p = b.catalog.add_project("/p").unwrap();
    let r = b.tracker.add_record(&p, "look at the layout").unwrap();
    let f = b
        .tracker
        .add_finding(Finding::raise(
            p.clone(),
            r.clone(),
            "rev",
            "the margin is off",
        ))
        .unwrap();
    (p, r, f)
}

fn sample_mark() -> Mark {
    Mark {
        by: "alice".into(),
        reason: "needs a design review".into(),
        at_ms: 1_000,
    }
}

fn sample_issue(n: u64) -> Iri {
    Iri::parse(&format!("https://github.com/acme/widgets/issues/{n}")).unwrap()
}

/// `Escalating`, naming `id` and the command that finishes its escalation.
fn assert_escalating(err: StoreError, id: &Iri, kind: Kind) {
    assert!(
        matches!(
            err,
            StoreError::Escalating { id: ref i, ref to_finish }
                if i == id && *to_finish == escalate_command(kind, id)
        ),
        "{err:?}"
    );
}

/// `Escalated`, from `from` to `to`.
fn assert_escalated(err: StoreError, from: &Iri, to: &Iri) {
    assert!(
        matches!(err, StoreError::Escalated { from: ref f, to: ref t } if f == from && t == to),
        "{err:?}"
    );
}

/// Routing spec §3.3 step 1: the mark holds who, why and when; an item is
/// marked once; only a record or a finding is escalated.
pub fn a_mark_reads_back_and_a_second_mark_is_refused(b: &EscalationBound<'_>) {
    let (p, r, f) = escalation_world(b);
    let later = Mark {
        by: "bob".into(),
        reason: "again".into(),
        at_ms: 2_000,
    };
    for (id, kind) in [(r.iri(), Kind::Record), (f.iri(), Kind::Finding)] {
        assert_eq!(b.escalations.mark_of(id).unwrap(), None);
        b.escalations.mark(id, &sample_mark()).unwrap();
        assert_eq!(b.escalations.mark_of(id).unwrap(), Some(sample_mark()));
        let err = b.escalations.mark(id, &later).unwrap_err();
        assert!(
            matches!(
                err,
                StoreError::Escalation(EscalationFault::AlreadyMarked { id: ref i, kind: k })
                    if i == id && k == kind
            ),
            "{err:?}"
        );
        assert_eq!(
            b.escalations.mark_of(id).unwrap(),
            Some(sample_mark()),
            "the first mark is kept"
        );
    }
    let err = b.escalations.mark(p.iri(), &sample_mark()).unwrap_err();
    assert!(
        matches!(
            err,
            StoreError::WrongKind {
                found: Kind::Project,
                ..
            }
        ),
        "{err:?}"
    );
    assert_eq!(b.escalations.mark_of(p.iri()).unwrap(), None);
}

/// Routing spec §3.3, "Abandoning": the mark is removed, and an item with
/// no mark has nothing to abandon.
pub fn unmarking_clears_the_mark_and_a_second_unmark_is_refused(b: &EscalationBound<'_>) {
    let (_p, r, _f) = escalation_world(b);
    b.escalations.mark(r.iri(), &sample_mark()).unwrap();
    b.escalations.unmark(r.iri()).unwrap();
    assert_eq!(b.escalations.mark_of(r.iri()).unwrap(), None);
    let err = b.escalations.unmark(r.iri()).unwrap_err();
    assert!(
        matches!(
            err,
            StoreError::Escalation(EscalationFault::NotMarked { id: ref i }) if i == r.iri()
        ),
        "{err:?}"
    );
    b.tracker.set_record_state(&r, State::Doing).unwrap();
    b.escalations.mark(r.iri(), &sample_mark()).unwrap();
}

/// Routing spec §3.3 step 3: the tombstone takes the mark's who, why and
/// time, and replaces the mark in the same write; with no mark there is no
/// escalation to finish.
pub fn a_tombstone_is_made_from_the_mark_and_replaces_it(b: &EscalationBound<'_>) {
    let (_p, r, _f) = escalation_world(b);
    let err = b
        .escalations
        .tombstone(r.iri(), &sample_issue(7))
        .unwrap_err();
    assert!(
        matches!(
            err,
            StoreError::Escalation(EscalationFault::NotMarked { id: ref i }) if i == r.iri()
        ),
        "{err:?}"
    );
    assert_eq!(b.escalations.tombstone_of(r.iri()).unwrap(), None);
    b.escalations.mark(r.iri(), &sample_mark()).unwrap();
    let tomb = b.escalations.tombstone(r.iri(), &sample_issue(7)).unwrap();
    assert_eq!(
        tomb,
        Tombstone {
            from: r.iri().clone(),
            to: sample_issue(7),
            by: "alice".into(),
            reason: "needs a design review".into(),
            at_ms: 1_000,
        }
    );
    assert_eq!(
        b.escalations.tombstone_of(r.iri()).unwrap(),
        Some(tomb.clone())
    );
    assert_eq!(
        b.escalations.mark_of(r.iri()).unwrap(),
        None,
        "the mark is gone"
    );
    assert_eq!(
        b.catalog.kind_of(r.iri()).unwrap(),
        Kind::Record,
        "the id still chooses this store"
    );
    let err = b.escalations.mark(r.iri(), &sample_mark()).unwrap_err();
    assert_escalated(err, r.iri(), &sample_issue(7));
    let err = b
        .escalations
        .tombstone(r.iri(), &sample_issue(8))
        .unwrap_err();
    assert!(
        matches!(
            err,
            StoreError::Escalation(EscalationFault::NotMarked { .. })
        ),
        "{err:?}"
    );
    assert_eq!(b.escalations.tombstone_of(r.iri()).unwrap(), Some(tomb));
}

/// Routing spec §3.3 step 1, §3.6: a marked item reads as itself and is
/// listed, and every write to it is refused naming the command that
/// finishes the escalation. A finding raised about a marked record is not a
/// write to it.
pub fn a_marked_item_refuses_every_write_and_a_finding_about_it_is_allowed(
    b: &EscalationBound<'_>,
) {
    let (p, r, f) = escalation_world(b);
    let other = b.tracker.add_record(&p, "unmarked").unwrap();
    b.escalations.mark(r.iri(), &sample_mark()).unwrap();
    b.escalations.mark(f.iri(), &sample_mark()).unwrap();

    assert_eq!(b.tracker.get_record(&r).unwrap().unwrap().id, r);
    let held = b.tracker.get_finding(&f).unwrap().unwrap();
    assert_eq!(held.id, f);
    let records: Vec<RecordId> = b
        .tracker
        .list_records(&p)
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(records, vec![r.clone(), other.clone()]);
    assert_eq!(b.tracker.list_findings(&p).unwrap().len(), 1);

    let err = b.tracker.set_record_state(&r, State::Doing).unwrap_err();
    assert_escalating(err, r.iri(), Kind::Record);
    assert_eq!(
        b.tracker.get_record(&r).unwrap().unwrap().state,
        State::Todo
    );
    let mut changed = held;
    changed.withdraw("not concrete").unwrap();
    let err = b.tracker.update_finding(&changed).unwrap_err();
    assert_escalating(err, f.iri(), Kind::Finding);
    assert_eq!(
        b.tracker.get_finding(&f).unwrap().unwrap().state,
        FindingState::Raised
    );
    let err = b.tracker.add_alias(r.iri(), sample_issue(41)).unwrap_err();
    assert_escalating(err, r.iri(), Kind::Record);
    let err = b.tracker.add_alias(f.iri(), sample_issue(42)).unwrap_err();
    assert_escalating(err, f.iri(), Kind::Finding);
    assert!(
        b.tracker.get_record(&RecordId(sample_issue(41))).is_err(),
        "no alias was added"
    );

    let raised = b
        .tracker
        .add_finding(Finding::raise(p, r.clone(), "rev", "and the gutter"))
        .unwrap();
    assert_eq!(b.tracker.get_finding(&raised).unwrap().unwrap().record, r);
    b.tracker.set_record_state(&other, State::Doing).unwrap();
}

/// Routing spec §3.6: a tombstoned id reads as `Escalated`, every write to
/// it is refused the same way, and so is a finding raised about a
/// tombstoned record — the router follows the tombstone instead.
pub fn a_tombstoned_item_reads_as_escalated_and_refuses_every_write(b: &EscalationBound<'_>) {
    let (p, r, f) = escalation_world(b);
    let held = b.tracker.get_finding(&f).unwrap().unwrap();
    b.escalations.mark(r.iri(), &sample_mark()).unwrap();
    b.escalations.tombstone(r.iri(), &sample_issue(7)).unwrap();
    b.escalations.mark(f.iri(), &sample_mark()).unwrap();
    b.escalations.tombstone(f.iri(), &sample_issue(8)).unwrap();

    assert_escalated(
        b.tracker.get_record(&r).unwrap_err(),
        r.iri(),
        &sample_issue(7),
    );
    assert_escalated(
        b.tracker.get_finding(&f).unwrap_err(),
        f.iri(),
        &sample_issue(8),
    );
    let err = b.tracker.set_record_state(&r, State::Doing).unwrap_err();
    assert_escalated(err, r.iri(), &sample_issue(7));
    let mut changed = held;
    changed.withdraw("not concrete").unwrap();
    let err = b.tracker.update_finding(&changed).unwrap_err();
    assert_escalated(err, f.iri(), &sample_issue(8));
    let err = b.tracker.add_alias(r.iri(), sample_issue(41)).unwrap_err();
    assert_escalated(err, r.iri(), &sample_issue(7));
    let err = b.tracker.add_alias(f.iri(), sample_issue(42)).unwrap_err();
    assert_escalated(err, f.iri(), &sample_issue(8));
    let err = b
        .tracker
        .add_finding(Finding::raise(p, r.clone(), "rev", "and the gutter"))
        .unwrap_err();
    assert_escalated(err, r.iri(), &sample_issue(7));
}

/// Routing spec §2.4: tombstones are not listed, and a withdrawal is
/// counted once — by the tier the finding lives in now.
pub fn a_tombstoned_item_is_left_out_of_every_list(b: &EscalationBound<'_>) {
    let p = b.catalog.add_project("/p").unwrap();
    let kept = b.tracker.add_record(&p, "kept").unwrap();
    let gone = b.tracker.add_record(&p, "gone").unwrap();
    let mut findings = vec![];
    for claim in ["stays", "goes"] {
        let id = b
            .tracker
            .add_finding(Finding::raise(p.clone(), kept.clone(), "hasty", claim))
            .unwrap();
        let mut f = b.tracker.get_finding(&id).unwrap().unwrap();
        f.withdraw("not concrete").unwrap();
        b.tracker.update_finding(&f).unwrap();
        findings.push(id);
    }
    assert_eq!(b.tracker.withdrawals_by("hasty").unwrap(), 2);
    for (id, n) in [(gone.iri(), 7), (findings[1].iri(), 8)] {
        b.escalations.mark(id, &sample_mark()).unwrap();
        b.escalations.tombstone(id, &sample_issue(n)).unwrap();
    }
    let records: Vec<RecordId> = b
        .tracker
        .list_records(&p)
        .unwrap()
        .into_iter()
        .map(|r| r.id)
        .collect();
    assert_eq!(records, vec![kept]);
    let listed: Vec<FindingId> = b
        .tracker
        .list_findings(&p)
        .unwrap()
        .into_iter()
        .map(|f| f.id)
        .collect();
    assert_eq!(listed, vec![findings[0].clone()]);
    assert_eq!(b.tracker.withdrawals_by("hasty").unwrap(), 1);
}

/// `mark_of` and `tombstone_of` answer `None` for an id the store does not
/// hold — the router asks before it knows — while the writes refuse it as
/// `NotOwned`, never as "not marked".
pub fn an_id_this_store_never_held_has_no_mark_and_no_tombstone(b: &EscalationBound<'_>) {
    let _ = escalation_world(b);
    let id = stranger();
    assert_eq!(b.escalations.mark_of(&id).unwrap(), None);
    assert_eq!(b.escalations.tombstone_of(&id).unwrap(), None);
    assert_eq!(b.escalations.mark_of(&sample_issue(7)).unwrap(), None);
    assert_all_not_owned(
        &id,
        vec![
            ("mark", b.escalations.mark(&id, &sample_mark())),
            ("unmark", b.escalations.unmark(&id)),
            (
                "tombstone",
                b.escalations.tombstone(&id, &sample_issue(7)).map(|_| ()),
            ),
        ],
    );
}

/// Every escalation method resolves an alias to the item's primary IRI:
/// the mark, the tombstone and the refusals all name the primary.
pub fn an_alias_reaches_the_primary_in_every_escalation_method(b: &EscalationBound<'_>) {
    let (p, r, f) = escalation_world(b);
    let ra = sample_issue(41);
    let fa = sample_issue(42);
    b.tracker.add_alias(r.iri(), ra.clone()).unwrap();
    b.tracker.add_alias(f.iri(), fa.clone()).unwrap();

    b.escalations.mark(&ra, &sample_mark()).unwrap();
    assert_eq!(b.escalations.mark_of(r.iri()).unwrap(), Some(sample_mark()));
    assert_eq!(b.escalations.mark_of(&ra).unwrap(), Some(sample_mark()));
    let err = b.escalations.mark(r.iri(), &sample_mark()).unwrap_err();
    assert!(
        matches!(
            err,
            StoreError::Escalation(EscalationFault::AlreadyMarked { id: ref i, .. })
                if i == r.iri()
        ),
        "{err:?}"
    );
    let err = b
        .tracker
        .set_record_state(&RecordId(ra.clone()), State::Doing)
        .unwrap_err();
    assert_escalating(err, r.iri(), Kind::Record);
    b.escalations.unmark(&ra).unwrap();
    assert_eq!(b.escalations.mark_of(r.iri()).unwrap(), None);

    b.escalations.mark(&fa, &sample_mark()).unwrap();
    let tomb = b.escalations.tombstone(&fa, &sample_issue(8)).unwrap();
    assert_eq!(&tomb.from, f.iri(), "the tombstone names the primary");
    assert_eq!(
        b.escalations.tombstone_of(f.iri()).unwrap(),
        Some(tomb.clone())
    );
    assert_eq!(b.escalations.tombstone_of(&fa).unwrap(), Some(tomb));
    let err = b.tracker.get_finding(&FindingId(fa)).unwrap_err();
    assert_escalated(err, f.iri(), &sample_issue(8));

    b.escalations.mark(&ra, &sample_mark()).unwrap();
    b.escalations.tombstone(&ra, &sample_issue(7)).unwrap();
    let err = b.tracker.get_record(&RecordId(ra.clone())).unwrap_err();
    assert_escalated(err, r.iri(), &sample_issue(7));
    let err = b
        .tracker
        .add_finding(Finding::raise(p, RecordId(ra), "rev", "c"))
        .unwrap_err();
    assert_escalated(err, r.iri(), &sample_issue(7));
}

/// A well-formed id that no store in these tests ever mints.
fn stranger() -> Iri {
    Iri::parse("urn:uuid:0190a1b2-c3d4-7e5f-8a6b-7c8d9e0f1a2b").unwrap()
}

fn sample_kind() -> GateKind {
    GateKind::Command(CommandSpec {
        program: "true".into(),
        args: vec![],
        delivery: PopulationDelivery::Args,
        timeout_secs: 5,
        pass_codes: vec![0],
    })
}

fn sample_selector() -> Selector {
    Selector::Glob {
        pattern: "**/*.rs".into(),
    }
}

/// A run as recorded before entry ids (spec §1.3): no `id`, no `at`.
fn sample_run(gate: GateId, commit: &str, population: u64) -> GateRun {
    GateRun {
        id: None,
        at: None,
        gate,
        record: None,
        commit: commit.into(),
        verdict: Verdict::from_predicate(true, population),
        population,
        output_excerpt: Some(String::new()),
        duration_ms: 1,
        cost_usd_micros: 0,
    }
}

/// An entry id no store mints: the `9` variant nibble keeps it apart from
/// [`seq_iri`]'s ids. Ordered by `n`, as UUIDv7 ids are ordered by time.
pub fn entry_iri(n: u64) -> Iri {
    Iri::parse(&format!("urn:uuid:00000000-0000-7000-9000-{n:012x}"))
        .expect("a formatted urn:uuid is a valid IRI")
}

/// A run with an id, stamped `n` milliseconds after the epoch.
pub fn sample_record_run(n: u64, gate: &GateId, record: Option<&RecordId>) -> GateRun {
    GateRun {
        id: Some(entry_iri(n)),
        at: Some(At::from_unix_millis(n)),
        gate: gate.clone(),
        record: record.cloned(),
        commit: "abc".into(),
        verdict: Verdict::from_predicate(true, 1),
        population: 1,
        output_excerpt: Some(format!("run {n}")),
        duration_ms: 1,
        cost_usd_micros: 0,
    }
}

/// An attempt with an id, stamped `n` milliseconds after the epoch.
pub fn sample_attempt(n: u64, project: &ProjectId, record: &RecordId) -> Attempt {
    Attempt {
        id: Some(entry_iri(n)),
        at: Some(At::from_unix_millis(n)),
        project: project.clone(),
        record: record.clone(),
        adapter: "claude".into(),
        status: AttemptStatus::Completed,
        duration_ms: 1,
        tokens_in: 0,
        tokens_out: 0,
        cost_usd_micros: 0,
        paths_touched: PathsTouched::Listed(vec!["src/a.rs".into()]),
        output_excerpt: Some(format!("attempt {n}")),
    }
}

/// A `check` decision about `record`, resting on `rests_on`.
pub fn sample_decision(n: u64, record: &RecordId, rests_on: Vec<Iri>) -> Decision {
    Decision {
        id: entry_iri(1_000_000 + n),
        at: At::from_unix_millis(1_000_000 + n),
        record: record.clone(),
        finding: None,
        outcome: Outcome::Check {
            transition: TransitionOutcome {
                transition: "launch".into(),
                passed: true,
            },
        },
        rests_on,
    }
}

/// Drives a split ledger's GitHub side. `MemRemote` implements it here;
/// `fl_github`'s fixture implements it over `GithubLedger` and the fake
/// GitHub.
pub trait RemoteControl {
    /// While down, every remote read and write fails as unreachable.
    /// Ownership is a local check (spec §2.1) and keeps answering.
    fn set_down(&self, down: bool);
    /// The next publish lands, and then its answer is lost — a timeout
    /// after the commit (spec §3.2 step 5, §8.3).
    fn lose_next_answer(&self);
    /// A record another repository owns.
    fn foreign_record(&self) -> RecordId;
    /// The remote side itself, read without the local store.
    fn remote(&self) -> &dyn RemoteLedger;
    /// Every batch the remote side was handed to publish, in order — what
    /// each flush offered, which GitHub's own de-duplication would hide
    /// from every read.
    fn batches(&self) -> Vec<Batch>;
}

/// The one record [`MemRemote`] does not own.
fn foreign() -> RecordId {
    RecordId(
        Iri::parse("urn:uuid:00000000-0000-7000-f000-000000000001")
            .expect("a formatted urn:uuid is a valid IRI"),
    )
}

/// An in-memory GitHub side for [`crate::split::SplitLedger`] (GitHub
/// ledger spec §8.2). Ownership is a pure, local answer, as the spec
/// requires: it owns every record except [`RemoteControl::foreign_record`],
/// and never reads a tracker. `publish` adds only ids it does not hold, and
/// makes no commit when nothing is left.
pub struct MemRemote {
    node_id: String,
    inner: RefCell<RemoteInner>,
}

#[derive(Default)]
struct RemoteInner {
    down: bool,
    fail_publish: bool,
    damaged: bool,
    rate_limited: bool,
    lose_next_answer: bool,
    foreign: BTreeSet<RecordId>,
    runs: Vec<GateRun>,
    attempts: Vec<Attempt>,
    decisions: Vec<Decision>,
    commits: u64,
    batches: Vec<Batch>,
}

impl MemRemote {
    pub fn new(node_id: &str) -> Self {
        let inner = RemoteInner {
            foreign: BTreeSet::from([foreign()]),
            ..RemoteInner::default()
        };
        Self {
            node_id: node_id.to_string(),
            inner: RefCell::new(inner),
        }
    }

    /// Every `publish` fails and nothing lands, while everything else
    /// answers.
    pub fn fail_publish(&self, on: bool) {
        self.inner.borrow_mut().fail_publish = on;
    }

    /// Every read answers that the ledger was altered — a damaged ledger,
    /// not an unreachable one — while publishing still works.
    pub fn damage(&self, on: bool) {
        self.inner.borrow_mut().damaged = on;
    }

    /// Every read answers that GitHub's rate limit is spent.
    pub fn rate_limit_reads(&self, on: bool) {
        self.inner.borrow_mut().rate_limited = on;
    }

    /// A read refused for a spent rate limit or a damaged ledger.
    fn refuse_read(&self) -> Result<(), StoreError> {
        if self.inner.borrow().rate_limited {
            return Err(StoreError::RateLimited {
                reset: "1700000000 (unix seconds)".into(),
            });
        }
        if self.inner.borrow().damaged {
            return Err(LedgerFault::Altered {
                repo: self.node_id.clone(),
                file: "runs/0/1.jsonl".into(),
                what: "was changed by the test".into(),
                commit: "commit-0".into(),
            }
            .into());
        }
        Ok(())
    }

    /// A run as GitHub holds it — another machine's, or an altered copy —
    /// added without de-duplication.
    pub fn insert_run(&self, run: GateRun) {
        self.inner.borrow_mut().runs.push(run);
    }

    /// An attempt as GitHub holds it, added without de-duplication.
    pub fn insert_attempt(&self, attempt: Attempt) {
        self.inner.borrow_mut().attempts.push(attempt);
    }

    pub fn decisions(&self) -> Vec<Decision> {
        self.inner.borrow().decisions.clone()
    }

    fn unreachable(&self, cause: &str) -> StoreError {
        StoreError::Unreachable {
            store: format!("github ledger {}", self.node_id),
            cause: cause.to_string(),
        }
    }

    fn refuse_if_down(&self) -> Result<(), StoreError> {
        if self.inner.borrow().down {
            return Err(self.unreachable("taken down by the test"));
        }
        Ok(())
    }
}

impl RemoteLedger for MemRemote {
    fn repo_node_id(&self) -> &str {
        &self.node_id
    }

    fn owns_record(&self, record: &RecordId) -> Result<bool, StoreError> {
        Ok(!self.inner.borrow().foreign.contains(record))
    }

    fn publish(&self, batch: &Batch) -> Result<Option<String>, StoreError> {
        self.refuse_if_down()?;
        let mut s = self.inner.borrow_mut();
        s.batches.push(batch.clone());
        if s.fail_publish {
            return Err(self.unreachable("the commit did not land"));
        }
        let mut added = 0;
        for run in &batch.runs {
            if !s.runs.iter().any(|held| held.id == run.id) {
                s.runs.push(run.clone());
                added += 1;
            }
        }
        for attempt in &batch.attempts {
            if !s.attempts.iter().any(|held| held.id == attempt.id) {
                s.attempts.push(attempt.clone());
                added += 1;
            }
        }
        if !s.decisions.iter().any(|d| d.id == batch.decision.id) {
            s.decisions.push(batch.decision.clone());
            added += 1;
        }
        let commit = if added == 0 {
            None
        } else {
            s.commits += 1;
            Some(format!("commit-{}", s.commits))
        };
        if std::mem::take(&mut s.lose_next_answer) {
            return Err(self.unreachable("the commit landed, but its answer was lost"));
        }
        Ok(commit)
    }

    fn gate_runs(&self, gate: &GateId) -> Result<Vec<GateRun>, StoreError> {
        self.refuse_if_down()?;
        self.refuse_read()?;
        Ok(self
            .inner
            .borrow()
            .runs
            .iter()
            .filter(|r| r.gate == *gate)
            .cloned()
            .collect())
    }

    fn attempts(&self, project: &ProjectId) -> Result<Vec<Attempt>, StoreError> {
        self.refuse_if_down()?;
        self.refuse_read()?;
        Ok(self
            .inner
            .borrow()
            .attempts
            .iter()
            .filter(|a| a.project == *project)
            .cloned()
            .collect())
    }
}

impl RemoteControl for MemRemote {
    fn set_down(&self, down: bool) {
        self.inner.borrow_mut().down = down;
    }
    fn lose_next_answer(&self) {
        self.inner.borrow_mut().lose_next_answer = true;
    }
    fn foreign_record(&self) -> RecordId {
        foreign()
    }
    fn remote(&self) -> &dyn RemoteLedger {
        self
    }
    fn batches(&self) -> Vec<Batch> {
        self.inner.borrow().batches.clone()
    }
}

/// How many cases [`agent_registry`] runs. Update deliberately — see [`run_suite`].
const AGENT_REGISTRY_CASES: usize = 14;
/// How many cases [`state_store`] runs. Update deliberately — see [`run_suite`].
const STATE_STORE_CASES: usize = 11;
/// How many cases [`message_store`] runs. Update deliberately — see [`run_suite`].
const MESSAGE_STORE_CASES: usize = 14;
/// How many cases [`workflow_store`] runs. Update deliberately — see [`run_suite`].
const WORKFLOW_STORE_CASES: usize = 3;

pub fn agent_registry<S: AgentRegistry + Catalog + Handles + StateStore, G>(
    make: impl Fn() -> (S, G),
) {
    let cases: &[fn(&S)] = &[
        area_round_trips_and_normalizes_key::<S>,
        area_delete_removes_the_area_logs_one_event_and_is_idempotent::<S>,
        register_agent_requires_existing_area_unless_create_area_is_set::<S>,
        agent_resolves_by_case_insensitive_name_and_numeric_handle::<S>,
        agent_collision_refuses_active_and_retired_without_replace_and_preserves_iri_on_replace::<S>,
        one_lead_per_project_refuses_second_lead_and_retires_previous_on_replace::<S>,
        member_registry_writes_check_the_current_assignment::<S>,
        reports_to_tracks_active_project_lead_or_owner::<S>,
        registry_event_import_deduplicates_detects_tamper_and_aliases_offline_collision::<S>,
        ordinary_registry_import_protects_supervisors_and_preserves_replay::<S>,
        ordinary_registry_import_preserves_area_authority_and_allows_metadata::<S>,
        ordinary_registry_import_refuses_cross_kind_aliases::<S>,
        ordinary_registry_import_preserves_order_for_trusted_replay::<S>,
        state_revision_import_preserves_occupied_ids::<S>,
    ];
    run_suite("agent-registry", AGENT_REGISTRY_CASES, cases, make);
}

pub fn state_store<S: StateStore + Catalog + Handles, G>(make: impl Fn() -> (S, G)) {
    let cases: &[fn(&S)] = &[
        memory_handoff_and_runtime_crud_and_key_lookup::<S>,
        sensitive_flag_is_sticky_until_explicitly_cleared_and_ever_sensitive_persists::<S>,
        memory_superseded_validates_target_exists_and_is_memory::<S>,
        runtime_append_requires_array_and_rejects_scalar::<S>,
        scope_concern_and_slug_are_immutable_for_an_entry_id::<S>,
        fast_forward_and_already_ahead_revision_imports_converge::<S>,
        true_divergence_creates_conflict_blocks_writes_and_resolves_cleanly::<S>,
        mismatched_runtime_merge_modes_fail_closed_to_conflict::<S>,
        runtime_append_and_last_writer_auto_merge_without_conflict::<S>,
        offline_same_key_collision_aliases_unpublished_local_id_to_remote::<S>,
        conditional_delete_removes_only_the_expected_revision::<S>,
    ];
    run_suite("state-store", STATE_STORE_CASES, cases, make);
}

pub fn message_store<S: MessageStore + StateStore + AgentRegistry + Catalog + Handles, G>(
    make: impl Fn() -> (S, G),
) {
    let cases: &[fn(&S)] = &[
        direct_and_unregistered_persona_addressing_round_trips_across_registration::<S>,
        group_selectors_expand_active_agents_and_exclude_sender::<S>,
        council_and_virtual_group_selectors_reach_their_members::<S>,
        tree_import_waits_for_origin_receipts::<S>,
        ask_reply_and_thread_indexing_validate_and_correlate::<S>,
        receipt_transitions_and_batch_imports_converge_monotonically::<S>,
        wire_import_deduplicates_and_refuses_tampered_message::<S>,
        wire_import_skips_each_bad_message_and_keeps_the_good_ones::<S>,
        wire_import_reports_an_id_that_belongs_to_another_kind_and_imports_its_neighbours::<S>,
        offline_agent_id_collision_alias_preserves_wire_inbox_and_ack::<S>,
        prune_wire_removes_only_acked_or_expired_transient_messages_before_cutoff::<S>,
        send_wire_once_is_atomic_and_deduplicates_until_retention::<S>,
        mark_existing_wire_message_for_daemon_delivery::<S>,
        claim_only_unattempted_direct_wire_with_exact_runtime_and_recipient::<S>,
    ];
    run_suite("message-store", MESSAGE_STORE_CASES, cases, make);
}

pub fn wire_queue_guard_store<S: MessageStore, G>(make: impl Fn() -> (S, G)) {
    let (store, _guard) = make();
    wire_queue_guard_is_exact_and_survives_receipt_updates(&store);
    let (store, _guard) = make();
    wire_queue_guard_inventory_is_bounded_by_recipient_heads(&store);
}

/// Run the Store-only retention contract against a local backend.
pub fn wire_queue_retention_store<S: MessageStore + StateStore + AgentRegistry, G>(
    make: impl Fn() -> (S, G),
) {
    use crate::ferrowire::{
        DeliveryStatus, MessageKind, MessageUrgency, SendWireArgs, WireAddress, WireQueueGuardArm,
        WireQueueGuardEvidence,
    };
    use crate::ids::{RevisionId, seq_iri};
    use crate::wire_queue_retention::{
        WireQueueReceiptPin, WireQueueRetentionOp as Op, WireQueueRetentionResult as Result,
    };

    for peer_ack in [false, true] {
        let (s, _guard) = make();
        let original = RevisionId(seq_iri(50));
        let next = RevisionId(seq_iri(51));
        let begin = |previous, term: &RevisionId| Op::Begin {
            previous,
            term: term.clone(),
        };
        let operate = |op| s.wire_queue_retention(&op).unwrap();
        let send = || {
            s.send_wire(SendWireArgs {
                id: None,
                sender_id: None,
                sender_name: "jarvis".into(),
                sender_host: None,
                to: WireAddress::AgentName("ferris".into()),
                kind: MessageKind::Mail,
                urgency: MessageUrgency::Normal,
                durable: false,
                subject: "Exact queue receipt".into(),
                body: "One queue head".into(),
                reply_to: None,
                thread_id: None,
                deadline_at: None,
                at: At::from_unix_millis(10),
            })
            .unwrap()
        };

        let (unrelated, mut receipts) = send();
        let unrelated_rcpt = receipts.remove(0);
        assert_eq!(operate(begin(None, &original)), Result::Inactive);
        assert_eq!(
            s.arm_wire_queue_guard(&unrelated_rcpt, true).unwrap(),
            WireQueueGuardArm::Armed
        );
        let (head, mut receipts) = send();
        let receipt = receipts.remove(0);
        let proof = WireQueueGuardEvidence {
            message_seq: s
                .wire_messages_after(0)
                .unwrap()
                .into_iter()
                .find_map(|(seq, row)| (row.id == head.id).then_some(seq))
                .unwrap(),
            receipt: receipt.clone(),
        };
        let pin = WireQueueReceiptPin::from_evidence("ferris".into(), &proof);
        let pin_op = |term: &RevisionId, pin| Op::Pin {
            term: term.clone(),
            pin,
            expected: receipt.clone(),
        };
        let observe = |term: &RevisionId, pin| Op::Observe {
            term: term.clone(),
            pin,
        };
        assert_eq!(operate(begin(None, &original)), Result::Applied);
        assert_eq!(
            operate(pin_op(&original, pin.clone())),
            Result::ExactReceipt(proof.clone())
        );
        assert_eq!(operate(begin(None, &original)), Result::Applied);
        assert!(!s.wire_queue_guarded(&receipt).unwrap());

        let at = At::from_unix_millis(12);
        s.update_wire_receipt_for_recipient_id(
            &unrelated.id,
            &unrelated_rcpt.recipient_id,
            DeliveryStatus::Expired,
            false,
            at.clone(),
        )
        .unwrap()
        .unwrap();
        let ack = if peer_ack {
            let expired = s
                .update_wire_receipt_for_recipient_id(
                    &head.id,
                    &receipt.recipient_id,
                    DeliveryStatus::Expired,
                    false,
                    At::from_unix_millis(11),
                )
                .unwrap()
                .unwrap();
            assert_eq!(expired.status, DeliveryStatus::Expired);
            assert!(expired.acked_at.is_none());
            assert_eq!(
                operate(observe(&original, pin.clone())),
                Result::ExactReceipt(WireQueueGuardEvidence {
                    receipt: expired,
                    message_seq: pin.message_seq,
                }),
            );

            let mut peer = receipt.clone();
            peer.recipient_name = "earlier-name".into();
            peer.status = DeliveryStatus::Acked;
            peer.updated_at = at.clone();
            peer.acked_at = Some(at);
            assert_eq!(
                s.import_wire_batch(&[], std::slice::from_ref(&peer))
                    .unwrap()
                    .imported_receipts,
                1
            );
            peer
        } else {
            s.update_wire_receipt_for_recipient_id(
                &head.id,
                &receipt.recipient_id,
                DeliveryStatus::Acked,
                false,
                at,
            )
            .unwrap()
            .unwrap()
        };
        let cutoff = At::from_unix_millis(20);
        assert_eq!(s.prune_wire(cutoff.clone()).unwrap(), 1);
        assert_eq!(s.list_wire_receipts(&head.id).unwrap(), vec![ack.clone()]);
        assert!(s.get_wire_message(&unrelated.id).unwrap().is_none());
        assert!(
            s.wire_messages_after(0)
                .unwrap()
                .contains(&(pin.message_seq, head.clone()))
        );
        assert!(
            s.wire_receipts_after(0)
                .unwrap()
                .iter()
                .any(|(_, row)| row == &ack)
        );
        let retained = Result::ExactReceipt(WireQueueGuardEvidence {
            receipt: ack,
            message_seq: proof.message_seq,
        });
        assert_eq!(operate(observe(&original, pin.clone())), retained);
        assert_eq!(operate(pin_op(&original, pin.clone())), retained);
        let mut other_key = pin.clone();
        other_key.recipient_id = seq_iri(42);
        assert_eq!(operate(observe(&original, other_key)), Result::Missing);
        assert_eq!(
            operate(Op::Forget {
                term: original.clone(),
                pin: pin.clone()
            }),
            Result::Applied,
        );
        assert_eq!(s.prune_wire(cutoff).unwrap(), 1);
        assert_eq!(
            s.import_wire_batch(&[head], std::slice::from_ref(&receipt))
                .unwrap()
                .imported_messages,
            1
        );
        assert_eq!(operate(pin_op(&original, pin.clone())), Result::Missing);

        assert_eq!(
            operate(begin(Some(original.clone()), &next)),
            Result::Applied
        );
        assert_eq!(
            operate(Op::Retire {
                term: original.clone()
            }),
            Result::TermMismatch(Some(next.clone()))
        );
        assert_eq!(
            operate(begin(None, &original)),
            Result::TermMismatch(Some(next.clone()))
        );
        assert_eq!(operate(Op::Retire { term: next.clone() }), Result::Applied);
        assert_eq!(
            operate(begin(Some(original), &next)),
            Result::TermMismatch(Some(next)),
        );
    }

    let (store, _guard) = make();
    wire_queue_startup_retention(&store);
    let (store, _guard) = make();
    wire_queue_startup_retention_refuses_incomplete_inventory(&store);
    let (store, _guard) = make();
    wire_queue_startup_retention_refuses_invalid_lane(&store);
    for successor_acked_first in [false, true] {
        let (store, _guard) = make();
        wire_queue_retention_advance(&store, successor_acked_first);
    }
    let (store, _guard) = make();
    wire_queue_retention_advance_refuses_invalid_inventory(&store);
    let (store, _guard) = make();
    wire_queue_claims_only_an_exact_ack_dependent_tail(&store);
    let (store, _guard) = make();
    wire_send_enrollment_keeps_original_incarnation(&store);
}

fn wire_queue_claims_only_an_exact_ack_dependent_tail<
    S: MessageStore + StateStore + AgentRegistry,
>(
    store: &S,
) {
    use crate::ferrowire::{
        DeliveryStatus, MessageKind, MessageUrgency, SendWireArgs, WireAddress,
        WireDeliveryRuntime, WireMessage, WireQueueGuardArm, WireQueueGuardQuery,
    };
    use crate::ids::{MessageId, RevisionId, seq_iri};
    use crate::wire_queue_retention::{
        WireQueueReceiptPin, WireQueueRetentionOp as Op, WireQueueRetentionResult as Retention,
        WireQueueTailAdmission, WireQueueTailClaim as Claim,
    };

    let at = At::from_unix_millis(10);
    let direct = WireAddress::AgentName("ferris".into());
    let args = |id, to| SendWireArgs {
        id: Some(MessageId(seq_iri(id))),
        sender_id: None,
        sender_name: "jarvis".into(),
        sender_host: None,
        to,
        kind: MessageKind::Mail,
        urgency: MessageUrgency::Normal,
        durable: false,
        subject: "Exact ACK-dependent delivery".into(),
        body: "Fixture".into(),
        reply_to: None,
        thread_id: None,
        deadline_at: None,
        at: at.clone(),
    };
    let head = wire_queue_startup_receipt(store, "ferris", 110);
    let (tail_message, mut receipts) = store
        .send_wire_awaiting_daemon(args(120, direct.clone()))
        .unwrap();
    let tail = receipts.remove(0);
    let sequence = |id: &MessageId| {
        store
            .wire_messages_after(0)
            .unwrap()
            .into_iter()
            .find(|(_, message)| &message.id == id)
            .unwrap()
            .0
    };
    let term = RevisionId(seq_iri(45));
    let tail_proof = |pin, message: &WireMessage| {
        WireQueueTailAdmission::new(term.clone(), pin, sequence(&message.id), message).unwrap()
    };
    let proof = tail_proof(
        WireQueueReceiptPin {
            lane: "ferris".into(),
            recipient_id: head.recipient_id.clone(),
            message_id: head.message_id.clone(),
            message_seq: sequence(&head.message_id),
        },
        &tail_message,
    );
    let runtime = WireDeliveryRuntime {
        slug: "hosted-session-codex-ferris".into(),
        head_revision: None,
    };
    let attempt = |selected: &WireMessage,
                   receipt: &crate::ferrowire::DeliveryReceipt,
                   runtime: &WireDeliveryRuntime,
                   proof: &WireQueueTailAdmission,
                   expected: Claim| {
        let admissions = store.list_wire_delivery_admissions().unwrap();
        let journals = store.wire_receipt_snapshot_after(0).unwrap();
        assert_eq!(
            store
                .claim_wire_delivery_after_ack(selected, receipt, runtime, proof)
                .unwrap(),
            expected
        );
        if expected != Claim::Claimed {
            assert_eq!(store.list_wire_delivery_admissions().unwrap(), admissions);
        }
        assert_eq!(store.wire_receipt_snapshot_after(0).unwrap(), journals);
    };
    attempt(&tail_message, &tail, &runtime, &proof, Claim::Held);
    assert_eq!(
        store.arm_wire_queue_guard(&head, true).unwrap(),
        WireQueueGuardArm::Armed
    );
    let other = wire_queue_startup_receipt(store, "fiona", 100);
    assert_eq!(
        store.arm_wire_queue_guard(&other, false).unwrap(),
        WireQueueGuardArm::Armed
    );
    let retention = |op| store.wire_queue_retention(&op).unwrap();
    let Retention::StartupHeads(heads) = retention(Op::BeginWithHeads {
        previous: None,
        term: term.clone(),
    }) else {
        panic!("startup did not reserve guarded rows");
    };
    assert_eq!(heads.len(), 2);
    let exact = store
        .wire_queue_guard_evidence(&WireQueueGuardQuery::Exact {
            recipient_id: head.recipient_id.clone(),
            message_id: head.message_id.clone(),
        })
        .unwrap()
        .remove(0);
    assert_eq!(
        proof.acknowledged,
        WireQueueReceiptPin::from_evidence("ferris".into(), &exact)
    );
    attempt(&tail_message, &tail, &runtime, &proof, Claim::Held);
    let ack = store
        .update_wire_receipt_for_recipient_id(
            &head.message_id,
            &head.recipient_id,
            DeliveryStatus::Acked,
            false,
            at.clone(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(store.prune_wire(At::from_unix_millis(20)).unwrap(), 0);
    assert!(matches!(
        retention(Op::Advance { term: term.clone(), pin: proof.acknowledged.clone() }),
        Retention::AckHeld(evidence) if evidence.receipt == ack
    ));

    let mut stale_term = proof.clone();
    stale_term.term = RevisionId(seq_iri(44));
    let mut bad_ack = proof.clone();
    bad_ack.acknowledged.message_seq += 1;
    let mut wrong_key = proof.clone();
    wrong_key.acknowledged.recipient_id = seq_iri(4);
    let mut recycled_tail = proof.clone();
    recycled_tail.tail_message_seq += 1;
    for stale in [&stale_term, &bad_ack, &wrong_key, &recycled_tail] {
        attempt(&tail_message, &tail, &runtime, stale, Claim::Held);
    }
    let mut wrong_tail = tail.clone();
    wrong_tail.updated_at = At::from_unix_millis(21);
    attempt(&tail_message, &wrong_tail, &runtime, &proof, Claim::Held);
    wrong_tail = tail.clone();
    wrong_tail.recipient_name = "fiona".into();
    attempt(&tail_message, &wrong_tail, &runtime, &proof, Claim::Held);
    wrong_tail = tail.clone();
    wrong_tail.recipient_id = seq_iri(5);
    attempt(&tail_message, &wrong_tail, &runtime, &proof, Claim::Held);

    let mut wrong_selection = tail_message.clone();
    wrong_selection.body = "A different envelope under the same key".into();
    attempt(&wrong_selection, &tail, &runtime, &proof, Claim::Held);

    // A guard written after the ACK observation must hold the dependent claim.
    let late = wire_queue_startup_receipt(store, "ferris", 115);
    assert_eq!(
        store.arm_wire_queue_guard(&late, false).unwrap(),
        WireQueueGuardArm::Armed
    );
    attempt(&tail_message, &tail, &runtime, &proof, Claim::Held);
    assert!(store.clear_wire_queue_guard_after_no_spawn(&late).unwrap());
    assert_eq!(
        store.arm_wire_queue_guard(&tail, false).unwrap(),
        WireQueueGuardArm::Armed
    );
    attempt(&tail_message, &tail, &runtime, &proof, Claim::Held);
    assert!(store.clear_wire_queue_guard_after_no_spawn(&tail).unwrap());

    // A matching vacant runtime revision is a real observation. The claim consumes
    // only the directly admitted tail, so a repeat holds and A stays pinned.
    attempt(&tail_message, &tail, &runtime, &proof, Claim::Claimed);
    attempt(&tail_message, &tail, &runtime, &proof, Claim::Held);
    assert!(matches!(
        retention(Op::Observe { term: term.clone(), pin: proof.acknowledged.clone() }),
        Retention::ExactReceipt(evidence) if evidence.receipt == ack
    ));

    let (next_message, mut receipts) = store
        .send_wire_awaiting_daemon(args(130, direct.clone()))
        .unwrap();
    let next = receipts.remove(0);
    let next_proof = tail_proof(proof.acknowledged.clone(), &next_message);
    let observed = store
        .upsert_state(crate::authority::authority_runtime_args(
            runtime.slug.clone(),
            serde_json::json!({"active": true}),
            at.clone(),
            "test",
        ))
        .unwrap();
    let unrelated = WireDeliveryRuntime {
        slug: "hosted-session-codex-fiona".into(),
        head_revision: None,
    };
    attempt(&next_message, &next, &unrelated, &next_proof, Claim::Held);
    attempt(
        &next_message,
        &next,
        &runtime,
        &next_proof,
        Claim::RuntimeChanged,
    );
    let runtime = WireDeliveryRuntime {
        head_revision: Some(observed.head_revision),
        ..runtime
    };
    attempt(&next_message, &next, &runtime, &next_proof, Claim::Claimed);

    let source = crate::mem::MemStore::default();
    let (peer, peer_receipts) = source.send_wire(args(140, direct.clone())).unwrap();
    store
        .import_wire_batch_with_delivery(
            std::slice::from_ref(&peer),
            &peer_receipts,
            Some(at.clone()),
            &Default::default(),
        )
        .unwrap();
    assert!(
        store
            .wire_peer_inbox_only_messages(&[&peer.id])
            .unwrap()
            .contains(&peer.id)
    );
    let peer_proof = tail_proof(proof.acknowledged.clone(), &peer);
    attempt(&peer, &peer_receipts[0], &runtime, &peer_proof, Claim::Held);

    store
        .register_agent(crate::agent::RegisterAgentArgs {
            display_name: "Ferris".into(),
            email: None,
            project: "ferroloop".into(),
            role: crate::agent::AgentRole::Lead,
            extra_areas: vec![],
            create_area: true,
            replace: false,
            at: at.clone(),
            by: "owner".into(),
        })
        .unwrap();
    let (group, group_receipts) = store
        .send_wire_awaiting_daemon(args(150, WireAddress::All))
        .unwrap();
    let [group_receipt] = group_receipts.as_slice() else {
        panic!("expected one group recipient");
    };
    assert_eq!(group_receipt.recipient_name, "ferris");
    assert!(
        store
            .list_wire_delivery_admissions()
            .unwrap()
            .iter()
            .any(|entry| entry.message_id == group.id && entry.hosted.is_none())
    );
    let group_proof = tail_proof(proof.acknowledged.clone(), &group);
    attempt(&group, group_receipt, &runtime, &group_proof, Claim::Held);

    // Pre-arm holds can reserve A before the queue guard is ever written.
    assert_eq!(
        retention(Op::Forget {
            term: term.clone(),
            pin: proof.acknowledged.clone()
        }),
        Retention::Applied,
    );
    let prearm = wire_queue_startup_receipt(store, "ferris", 160);
    let prearm_pin = WireQueueReceiptPin {
        lane: "ferris".into(),
        recipient_id: prearm.recipient_id.clone(),
        message_id: prearm.message_id.clone(),
        message_seq: sequence(&prearm.message_id),
    };
    assert!(!store.wire_queue_guarded(&prearm).unwrap());
    assert!(matches!(
        retention(Op::Pin {
            term: term.clone(),
            pin: prearm_pin.clone(),
            expected: prearm.clone()
        }),
        Retention::ExactReceipt(_)
    ));
    let (last_message, mut receipts) = store.send_wire_awaiting_daemon(args(170, direct)).unwrap();
    let last = receipts.remove(0);
    let last_proof = tail_proof(prearm_pin.clone(), &last_message);
    attempt(&last_message, &last, &runtime, &last_proof, Claim::Held);
    store
        .update_wire_receipt_for_recipient_id(
            &prearm.message_id,
            &prearm.recipient_id,
            DeliveryStatus::Acked,
            false,
            at.clone(),
        )
        .unwrap()
        .unwrap();
    assert!(!store.wire_queue_guarded(&prearm).unwrap());
    assert!(matches!(
        retention(Op::Advance {
            term,
            pin: prearm_pin
        }),
        Retention::AckHeld(_)
    ));
    attempt(&last_message, &last, &runtime, &last_proof, Claim::Claimed);
}

fn wire_send_enrollment_keeps_original_incarnation<S: MessageStore + AgentRegistry>(s: &S) {
    use crate::agent::{AgentRole, RegisterAgentArgs};
    use crate::ferrowire::{
        DeliveryStatus, HostedDeliveryAdmission, MessageKind, MessageUrgency, SendWireArgs,
        WireAddress, WireDeliveryAdmission, WireQueueGuardArm,
    };
    use crate::ids::{MessageId, RevisionId, seq_iri};
    use crate::wire_queue_retention::{
        WireQueueRetentionOp as Op, WireQueueRetentionResult as Result,
    };

    let send_at = At::from_unix_millis(20);
    let queued_at = At::from_unix_millis(25);
    let term = RevisionId(seq_iri(50));
    let other_term = RevisionId(seq_iri(51));
    let recipient = |name: &str| {
        s.register_agent(RegisterAgentArgs {
            display_name: name.into(),
            email: None,
            project: "ferroloop".into(),
            role: AgentRole::Assistant,
            extra_areas: vec![],
            create_area: true,
            replace: false,
            at: At::from_unix_millis(1),
            by: "owner".into(),
        })
        .unwrap()
    };
    let feira = recipient("Feira");
    let fiona = recipient("Fiona");
    let args = SendWireArgs {
        id: Some(MessageId(seq_iri(500))),
        sender_id: None,
        sender_name: "ferris".into(),
        sender_host: None,
        to: WireAddress::AgentName("feira".into()),
        kind: MessageKind::Mail,
        urgency: MessageUrgency::Normal,
        durable: false,
        subject: "Fresh enrollment".into(),
        body: "One scheduler message".into(),
        reply_to: None,
        thread_id: None,
        deadline_at: None,
        at: send_at.clone(),
    };
    let journal = || {
        (
            s.wire_messages_after(0).unwrap(),
            s.wire_receipts_after(0).unwrap(),
        )
    };
    let blank = journal();
    assert!(
        s.send_wire_enrolled(args.clone(), &term, queued_at.clone())
            .is_err()
    );
    assert_eq!(journal(), blank);
    let guard = wire_queue_startup_receipt(s, "feira", 501);
    assert_eq!(
        s.arm_wire_queue_guard(&guard, true).unwrap(),
        WireQueueGuardArm::Armed
    );
    assert_eq!(
        s.wire_queue_retention(&Op::Begin {
            previous: None,
            term: term.clone()
        })
        .unwrap(),
        Result::Applied,
    );

    let before_direct = journal();
    assert!(
        s.send_wire_enrolled(args.clone(), &other_term, queued_at.clone())
            .is_err()
    );
    assert_eq!(journal(), before_direct);
    let direct = s
        .send_wire_enrolled(args.clone(), &term, queued_at.clone())
        .unwrap();
    assert_eq!(direct.message_seq, before_direct.0[0].0 + 1);
    let [direct_receipt] = direct.receipts.as_slice() else {
        panic!("Expected one direct receipt");
    };
    assert_eq!(direct_receipt.recipient_id, feira.id.0);
    assert_eq!(direct_receipt.status, DeliveryStatus::Pending);
    assert_eq!(direct_receipt.attempts, 0);
    assert_eq!(direct_receipt.updated_at, send_at);
    assert_eq!(
        s.wire_messages_after(before_direct.0[0].0).unwrap(),
        vec![(direct.message_seq, direct.message.clone())]
    );
    assert_eq!(
        s.list_wire_receipts(&direct.message.id).unwrap(),
        direct.receipts
    );
    let [admission]: [WireDeliveryAdmission; 1] = s
        .list_wire_delivery_admissions()
        .unwrap()
        .try_into()
        .expect("one direct admission");
    assert_eq!(admission.message_id, direct.message.id);
    assert_eq!(admission.queued_at, queued_at);
    assert_eq!(
        admission.hosted,
        Some(HostedDeliveryAdmission {
            recipient_id: feira.id.0.clone(),
            recipient_name: "feira".into(),
            queued_at: queued_at.clone(),
            allow_external: false,
        })
    );

    let after_direct = journal();
    let mut conflicting = args.clone();
    conflicting.body = "Replacement body".into();
    let mut invalid = args.clone();
    invalid.id = None;
    invalid.to = WireAddress::Group("missing".into());
    for refused in [args.clone(), conflicting, invalid] {
        assert!(
            s.send_wire_enrolled(refused, &term, queued_at.clone())
                .is_err()
        );
    }
    assert_eq!(journal(), after_direct);
    assert_eq!(s.list_wire_delivery_admissions().unwrap(), vec![admission]);

    let mut group_args = args.clone();
    group_args.id = None;
    group_args.to = WireAddress::Area("ferroloop".into());
    let group = s
        .send_wire_enrolled(group_args.clone(), &term, queued_at.clone())
        .unwrap();
    assert_eq!(group.message_seq, direct.message_seq + 1);
    assert_eq!(
        group
            .receipts
            .iter()
            .map(|receipt| (&receipt.recipient_id, receipt.recipient_name.as_str()))
            .collect::<Vec<_>>(),
        vec![(&feira.id.0, "feira"), (&fiona.id.0, "fiona")],
    );
    assert_eq!(s.list_wire_delivery_admissions().unwrap().len(), 1);
    let (messages, receipts) = journal();
    assert_eq!(
        messages.last(),
        Some(&(group.message_seq, group.message.clone()))
    );
    assert_eq!(
        receipts[before_direct.1.len()..]
            .iter()
            .map(|(_, receipt)| receipt.clone())
            .collect::<Vec<_>>(),
        [direct.receipts.clone(), group.receipts].concat(),
    );

    s.update_wire_receipt_for_recipient_id(
        &direct.message.id,
        &direct_receipt.recipient_id,
        DeliveryStatus::Acked,
        false,
        At::from_unix_millis(30),
    )
    .unwrap()
    .unwrap();
    assert_eq!(s.prune_wire(At::from_unix_millis(35)).unwrap(), 1);
    s.import_wire_batch(std::slice::from_ref(&direct.message), &direct.receipts)
        .unwrap();
    assert_eq!(
        s.list_wire_receipts(&direct.message.id).unwrap(),
        direct.receipts
    );
    let recycled = s.wire_messages_after(group.message_seq).unwrap();
    assert_eq!(recycled, vec![(group.message_seq + 1, direct.message)]);
    assert!(recycled[0].0 > direct.message_seq);

    assert_eq!(
        s.wire_queue_retention(&Op::Retire { term: term.clone() })
            .unwrap(),
        Result::Applied
    );
    let retired = journal();
    assert!(
        s.send_wire_enrolled(group_args.clone(), &term, queued_at)
            .is_err()
    );
    assert_eq!(journal(), retired);
    assert!(s.send_wire(group_args).is_ok());
}

fn wire_queue_startup_receipt<S: MessageStore>(
    store: &S,
    recipient: &str,
    id: u64,
) -> crate::ferrowire::DeliveryReceipt {
    use crate::ferrowire::{MessageKind, MessageUrgency, SendWireArgs, WireAddress};
    use crate::ids::{MessageId, seq_iri};

    let (_, mut receipts) = store
        .send_wire(SendWireArgs {
            id: Some(MessageId(seq_iri(id))),
            sender_id: None,
            sender_name: "jarvis".into(),
            sender_host: None,
            to: WireAddress::AgentName(recipient.into()),
            kind: MessageKind::Mail,
            urgency: MessageUrgency::Normal,
            durable: false,
            subject: "Wire startup reservation".into(),
            body: "One guarded prompt".into(),
            reply_to: None,
            thread_id: None,
            deadline_at: None,
            at: At::from_unix_millis(10),
        })
        .unwrap();
    receipts.remove(0)
}

fn wire_queue_startup_retention<S: MessageStore>(s: &S) {
    use crate::ferrowire::{DeliveryStatus, WireQueueGuardArm, WireQueueGuardQuery};
    use crate::ids::{RevisionId, seq_iri};
    use crate::wire_queue_retention::{
        WireQueueReceiptPin, WireQueueRetentionOp as Op, WireQueueRetentionResult as Result,
        WireQueueStartupHead,
    };

    let ordinary = RevisionId(seq_iri(10));
    let startup = RevisionId(seq_iri(11));
    let next = RevisionId(seq_iri(12));
    let begin = |previous, term: &RevisionId| Op::BeginWithHeads {
        previous,
        term: term.clone(),
    };
    let operate = |op| s.wire_queue_retention(&op).unwrap();
    assert_eq!(operate(begin(None, &startup)), Result::Inactive);

    let younger = wire_queue_startup_receipt(s, "ferris", 120);
    let other_lane = wire_queue_startup_receipt(s, "fiona", 110);
    let oldest = wire_queue_startup_receipt(s, "ferris", 100);
    let unrelated = wire_queue_startup_receipt(s, "feira", 130);
    for receipt in [&younger, &other_lane, &oldest] {
        assert_eq!(
            s.arm_wire_queue_guard(receipt, true).unwrap(),
            WireQueueGuardArm::Armed
        );
    }
    let ordinary_begin = Op::Begin {
        previous: None,
        term: ordinary.clone(),
    };
    assert_eq!(operate(ordinary_begin), Result::Applied);
    assert_eq!(
        operate(begin(None, &ordinary)),
        Result::TermMismatch(Some(ordinary.clone()))
    );
    let expected = |receipt: &crate::ferrowire::DeliveryReceipt| {
        let evidence = s
            .wire_queue_guard_evidence(&WireQueueGuardQuery::Exact {
                recipient_id: receipt.recipient_id.clone(),
                message_id: receipt.message_id.clone(),
            })
            .unwrap()
            .remove(0);
        let pin = WireQueueReceiptPin::from_evidence(receipt.recipient_name.clone(), &evidence);
        WireQueueStartupHead { pin, evidence }
    };
    let mut initial = vec![expected(&oldest), expected(&other_lane)];
    assert_eq!(
        operate(begin(Some(ordinary.clone()), &startup)),
        Result::StartupHeads(initial.clone())
    );
    assert_eq!(
        operate(Op::Begin {
            previous: Some(ordinary.clone()),
            term: startup.clone(),
        }),
        Result::TermMismatch(Some(startup.clone()))
    );

    // Commit the ACK and prune before startup installs any in-memory fence.
    let ack = |receipt: &crate::ferrowire::DeliveryReceipt| {
        s.update_wire_receipt_for_recipient_id(
            &receipt.message_id,
            &receipt.recipient_id,
            DeliveryStatus::Acked,
            false,
            At::from_unix_millis(12),
        )
        .unwrap()
        .unwrap()
    };
    initial[0].evidence.receipt = ack(&oldest);
    ack(&unrelated);
    let cutoff = At::from_unix_millis(20);
    assert_eq!(s.prune_wire(cutoff.clone()).unwrap(), 1);
    assert!(s.get_wire_message(&unrelated.message_id).unwrap().is_none());
    assert_eq!(
        s.list_wire_receipts(&oldest.message_id).unwrap(),
        vec![initial[0].evidence.receipt.clone()]
    );
    // The same term returns its original keys, with current ACK evidence. A
    // new scan would instead choose the younger Pending receipt for Ferris.
    assert_eq!(
        operate(begin(Some(ordinary.clone()), &startup)),
        Result::StartupHeads(initial)
    );
    assert_eq!(
        operate(begin(Some(startup.clone()), &next)),
        Result::StartupHeads(vec![expected(&other_lane), expected(&younger)])
    );
    assert_eq!(
        operate(begin(Some(ordinary), &startup)),
        Result::TermMismatch(Some(next)),
    );
    assert_eq!(s.prune_wire(cutoff).unwrap(), 1);
    assert!(s.get_wire_message(&oldest.message_id).unwrap().is_none());
}

fn wire_queue_startup_retention_refuses_incomplete_inventory<S: MessageStore>(s: &S) {
    use crate::ferrowire::{DeliveryStatus, WireQueueGuardArm};
    use crate::ids::{RevisionId, seq_iri};
    use crate::wire_queue_retention::{
        WIRE_QUEUE_STARTUP_HEAD_LIMIT, WireQueueRetentionOp as Op,
        WireQueueRetentionResult as Result,
    };

    let initial = RevisionId(seq_iri(20));
    let startup = RevisionId(seq_iri(21));
    for index in 0..WIRE_QUEUE_STARTUP_HEAD_LIMIT {
        let receipt =
            wire_queue_startup_receipt(s, &format!("startup-{index}"), index as u64 + 100);
        assert_eq!(
            s.arm_wire_queue_guard(&receipt, true).unwrap(),
            WireQueueGuardArm::Armed
        );
    }
    let existing = Op::BeginWithHeads {
        previous: None,
        term: initial.clone(),
    };
    let bounded = s.wire_queue_retention(&existing).unwrap();
    assert!(matches!(&bounded, Result::StartupHeads(heads)
        if heads.len() == WIRE_QUEUE_STARTUP_HEAD_LIMIT));
    let extra = wire_queue_startup_receipt(s, "startup-extra", 1000);
    assert_eq!(
        s.arm_wire_queue_guard(&extra, true).unwrap(),
        WireQueueGuardArm::Armed
    );
    assert!(matches!(
        s.wire_queue_retention(&Op::BeginWithHeads {
            previous: Some(initial.clone()),
            term: startup.clone(),
        }),
        Err(StoreError::InvalidState(_))
    ));
    // The incomplete inventory must not consume the term CAS.
    assert_eq!(
        s.wire_queue_retention(&Op::Retire { term: startup })
            .unwrap(),
        Result::TermMismatch(Some(initial.clone()))
    );
    assert_eq!(s.wire_queue_retention(&existing).unwrap(), bounded);

    // An existing lane can advance even while startup's global inventory
    // cannot represent all guarded lanes.
    let extra = wire_queue_startup_receipt(s, "startup-extra-2", 1001);
    let successor = wire_queue_startup_receipt(s, "startup-0", 1002);
    for receipt in [&extra, &successor] {
        assert_eq!(
            s.arm_wire_queue_guard(receipt, true).unwrap(),
            WireQueueGuardArm::Armed
        );
    }
    let Result::StartupHeads(heads) = bounded else {
        panic!("expected the original bounded inventory");
    };
    let old = &heads[0].pin;
    s.update_wire_receipt_for_recipient_id(
        &old.message_id,
        &old.recipient_id,
        DeliveryStatus::Acked,
        false,
        At::from_unix_millis(12),
    )
    .unwrap()
    .unwrap();
    assert!(matches!(
        s.wire_queue_retention(&Op::Advance { term: initial, pin: old.clone() }).unwrap(),
        Result::Advanced { pin, evidence } if pin.message_id == successor.message_id && evidence.receipt == successor
    ));
}

fn wire_queue_startup_retention_refuses_invalid_lane<S: MessageStore>(s: &S) {
    use crate::ferrowire::WireQueueGuardArm;
    use crate::ids::{RevisionId, seq_iri};
    use crate::wire_queue_retention::{
        WireQueueRetentionOp as Op, WireQueueRetentionResult as Result,
    };

    let mut receipt = wire_queue_startup_receipt(s, "ferris", 100);
    assert_eq!(
        s.arm_wire_queue_guard(&receipt, true).unwrap(),
        WireQueueGuardArm::Armed
    );
    receipt.recipient_name = " ".into();
    assert_eq!(
        s.import_wire_batch(&[], &[receipt])
            .unwrap()
            .imported_receipts,
        1
    );
    let term = RevisionId(seq_iri(30));
    assert!(matches!(
        s.wire_queue_retention(&Op::BeginWithHeads {
            previous: None,
            term: term.clone(),
        }),
        Err(StoreError::Decode(_))
    ));
    assert_eq!(
        s.wire_queue_retention(&Op::Retire { term }).unwrap(),
        Result::TermMismatch(None)
    );
}

fn wire_queue_retention_advance<S: MessageStore>(s: &S, successor_acked_first: bool) {
    use crate::ferrowire::{
        DeliveryReceipt, DeliveryStatus, WireQueueGuardArm, WireQueueGuardQuery,
    };
    use crate::ids::{RevisionId, seq_iri};
    use crate::wire_queue_retention::{
        WireQueueReceiptPin, WireQueueRetentionOp as Op, WireQueueRetentionResult as Result,
        WireQueueStartupHead,
    };

    let term = RevisionId(seq_iri(40));
    let previous = RevisionId(seq_iri(39));
    let operate = |op| s.wire_queue_retention(&op).unwrap();
    let begin = Op::BeginWithHeads {
        previous: None,
        term: term.clone(),
    };
    let advance = |pin: &WireQueueReceiptPin| Op::Advance {
        term: term.clone(),
        pin: pin.clone(),
    };
    let observe = |pin: &WireQueueReceiptPin| Op::Observe {
        term: term.clone(),
        pin: pin.clone(),
    };
    let update = |receipt: &DeliveryReceipt, status| {
        s.update_wire_receipt_for_recipient_id(
            &receipt.message_id,
            &receipt.recipient_id,
            status,
            false,
            At::from_unix_millis(12),
        )
        .unwrap()
        .unwrap()
    };
    let head = |receipt: &DeliveryReceipt, lane: &str| {
        let evidence = s
            .wire_queue_guard_evidence(&WireQueueGuardQuery::Exact {
                recipient_id: receipt.recipient_id.clone(),
                message_id: receipt.message_id.clone(),
            })
            .unwrap()
            .remove(0);
        let pin = WireQueueReceiptPin::from_evidence(lane.into(), &evidence);
        WireQueueStartupHead { pin, evidence }
    };

    // Send in a different order than the scheduler's Inbox ordering.
    let tail = wire_queue_startup_receipt(s, "ferris", 150);
    let other = wire_queue_startup_receipt(s, "fiona", 140);
    let successor = wire_queue_startup_receipt(s, "ferris", 130);
    let oldest = wire_queue_startup_receipt(s, "ferris", 110);
    let unrelated = wire_queue_startup_receipt(s, "feira", 100);
    let unguarded = wire_queue_startup_receipt(s, "ferris", 120);
    let other_first = wire_queue_startup_receipt(s, "wesley", 95);
    let mut tied = successor.clone();
    tied.recipient_id = seq_iri(11);
    assert_eq!(
        s.import_wire_batch(&[], std::slice::from_ref(&tied))
            .unwrap()
            .imported_receipts,
        1
    );
    for receipt in [&tail, &other, &successor, &oldest, &tied, &other_first] {
        assert_eq!(
            s.arm_wire_queue_guard(receipt, true).unwrap(),
            WireQueueGuardArm::Armed
        );
    }

    let mut initial = head(&oldest, "ferris");
    let other_head = head(&other, "fiona");
    let other_first_head = head(&other_first, "wesley");
    let oldest_message = s.get_wire_message(&oldest.message_id).unwrap().unwrap();
    let first_pin = &initial.pin;
    assert_eq!(
        operate(begin.clone()),
        Result::StartupHeads(vec![
            other_first_head.clone(),
            initial.clone(),
            other_head.clone()
        ])
    );

    let mut wrong_ack = oldest.clone();
    wrong_ack.recipient_id = seq_iri(42);
    wrong_ack.status = DeliveryStatus::Acked;
    wrong_ack.updated_at = At::from_unix_millis(11);
    wrong_ack.acked_at = Some(wrong_ack.updated_at.clone());
    assert_eq!(
        s.import_wire_batch(&[], &[wrong_ack])
            .unwrap()
            .imported_receipts,
        1
    );
    assert_eq!(operate(advance(first_pin)), Result::Missing);
    update(&oldest, DeliveryStatus::Expired);
    assert_eq!(operate(advance(first_pin)), Result::Missing);

    let mut renamed_ack = oldest.clone();
    renamed_ack.recipient_name = "earlier-name".into();
    renamed_ack.status = DeliveryStatus::Acked;
    renamed_ack.updated_at = At::from_unix_millis(12);
    renamed_ack.acked_at = Some(renamed_ack.updated_at.clone());
    assert_eq!(
        s.import_wire_batch(&[], std::slice::from_ref(&renamed_ack))
            .unwrap()
            .imported_receipts,
        1
    );
    initial.evidence.receipt = renamed_ack;
    for mismatch in [
        WireQueueReceiptPin {
            recipient_id: seq_iri(42),
            ..first_pin.clone()
        },
        WireQueueReceiptPin {
            message_id: successor.message_id.clone(),
            ..first_pin.clone()
        },
        WireQueueReceiptPin {
            message_seq: first_pin.message_seq + 1,
            ..first_pin.clone()
        },
        WireQueueReceiptPin {
            lane: "earlier-name".into(),
            ..first_pin.clone()
        },
    ] {
        assert_eq!(operate(advance(&mismatch)), Result::Missing);
    }
    assert_eq!(
        operate(Op::Advance {
            term: previous,
            pin: first_pin.clone()
        }),
        Result::TermMismatch(Some(term.clone()))
    );

    update(&unrelated, DeliveryStatus::Acked);
    if successor_acked_first {
        update(&successor, DeliveryStatus::Acked);
        update(&tied, DeliveryStatus::Acked);
    }
    let cutoff = At::from_unix_millis(20);
    assert_eq!(
        s.prune_wire(cutoff.clone()).unwrap(),
        if successor_acked_first { 2 } else { 1 }
    );
    assert!(s.get_wire_message(&unrelated.message_id).unwrap().is_none());
    assert_eq!(
        operate(observe(first_pin)),
        Result::ExactReceipt(initial.evidence.clone())
    );
    let selected = if successor_acked_first {
        &tail
    } else {
        [&successor, &tied]
            .into_iter()
            .min_by(|left, right| left.recipient_id.cmp(&right.recipient_id))
            .unwrap()
    };
    let mut next = head(selected, "ferris");
    assert_eq!(
        operate(advance(first_pin)),
        Result::Advanced {
            pin: next.pin.clone(),
            evidence: next.evidence.clone()
        }
    );
    // A retry after a lost response must not turn the old ACK into release evidence.
    assert_eq!(operate(advance(first_pin)), Result::Missing);
    assert_eq!(operate(observe(first_pin)), Result::Missing);
    assert_eq!(
        operate(begin),
        Result::StartupHeads(vec![other_first_head, next.clone(), other_head.clone()])
    );

    next.evidence.receipt = update(selected, DeliveryStatus::Acked);
    if !successor_acked_first {
        let sibling = if selected == &successor {
            &tied
        } else {
            &successor
        };
        update(sibling, DeliveryStatus::Acked);
        // Leave the later lane receipt outside the guarded successor set.
        assert!(s.clear_wire_queue_guard_after_no_spawn(&tail).unwrap());
    }
    // An ACK after promotion is protected across prune, even if every receipt
    // for its envelope is now terminal.
    assert_eq!(s.prune_wire(cutoff.clone()).unwrap(), 1);
    assert!(s.get_wire_message(&oldest.message_id).unwrap().is_none());
    assert_eq!(
        operate(advance(&next.pin)),
        Result::AckHeld(next.evidence.clone())
    );
    assert_eq!(
        operate(advance(&next.pin)),
        Result::AckHeld(next.evidence.clone())
    );
    assert_eq!(
        operate(observe(&other_head.pin)),
        Result::ExactReceipt(other_head.evidence)
    );
    assert_eq!(s.prune_wire(cutoff).unwrap(), 0);
    assert!(s.get_wire_message(&selected.message_id).unwrap().is_some());
    assert!(s.get_wire_message(&unguarded.message_id).unwrap().is_some());

    // Reimporting A reuses its key, but never its local message incarnation.
    assert_eq!(
        operate(Op::Forget {
            term: term.clone(),
            pin: next.pin
        }),
        Result::Applied
    );
    assert_eq!(
        s.import_wire_batch(&[oldest_message], std::slice::from_ref(&oldest))
            .unwrap()
            .imported_messages,
        1
    );
    assert_eq!(
        s.arm_wire_queue_guard(&oldest, true).unwrap(),
        WireQueueGuardArm::Armed
    );
    let recycled = head(&oldest, "ferris");
    assert_ne!(recycled.pin.message_seq, first_pin.message_seq);
    assert_eq!(
        operate(Op::Pin {
            term: term.clone(),
            pin: recycled.pin.clone(),
            expected: oldest.clone(),
        }),
        Result::ExactReceipt(recycled.evidence)
    );
    let ack = update(&oldest, DeliveryStatus::Acked);
    assert_eq!(operate(advance(first_pin)), Result::Missing);
    assert!(matches!(operate(advance(&recycled.pin)), Result::AckHeld(row) if row.receipt == ack));
    assert_eq!(operate(Op::Retire { term: term.clone() }), Result::Applied);
    assert_eq!(
        operate(advance(&recycled.pin)),
        Result::TermMismatch(Some(term.clone()))
    );
}

fn wire_queue_retention_advance_refuses_invalid_inventory<S: MessageStore>(s: &S) {
    use crate::ferrowire::{DeliveryStatus, WireQueueGuardArm};
    use crate::ids::{RevisionId, seq_iri};
    use crate::wire_queue_retention::{
        WireQueueRetentionOp as Op, WireQueueRetentionResult as Result,
    };

    let first = wire_queue_startup_receipt(s, "ferris", 100);
    let mut later = wire_queue_startup_receipt(s, "ferris", 101);
    for receipt in [&first, &later] {
        assert_eq!(
            s.arm_wire_queue_guard(receipt, true).unwrap(),
            WireQueueGuardArm::Armed
        );
    }
    let term = RevisionId(seq_iri(60));
    let operate = |op| s.wire_queue_retention(&op).unwrap();
    let Result::StartupHeads(mut heads) = operate(Op::BeginWithHeads {
        previous: None,
        term: term.clone(),
    }) else {
        panic!("expected exact startup reservation");
    };
    let mut head = heads.remove(0);
    head.evidence.receipt = s
        .update_wire_receipt_for_recipient_id(
            &first.message_id,
            &first.recipient_id,
            DeliveryStatus::Acked,
            false,
            At::from_unix_millis(12),
        )
        .unwrap()
        .unwrap();
    later.recipient_name = " ".into();
    assert_eq!(
        s.import_wire_batch(&[], &[later])
            .unwrap()
            .imported_receipts,
        1
    );
    assert!(matches!(
        s.wire_queue_retention(&Op::Advance {
            term: term.clone(),
            pin: head.pin.clone()
        }),
        Err(StoreError::Decode(_))
    ));
    assert_eq!(s.prune_wire(At::from_unix_millis(20)).unwrap(), 0);
    assert_eq!(
        operate(Op::Observe {
            term,
            pin: head.pin
        }),
        Result::ExactReceipt(head.evidence)
    );
}

/// A cursor at `u64::MAX` reads nothing from each of the four logs, whatever the
/// store holds: it is "after the last", never an overflow of `cursor + 1`. The
/// store is given one row in every log first, so a store that returns early
/// for an empty table does not pass by that alone.
pub fn a_cursor_at_u64_max_reads_nothing<S>(s: &S)
where
    S: StateStore + AgentRegistry + MessageStore + Catalog + Handles,
{
    use crate::ferrowire::{MessageKind, MessageUrgency, SendWireArgs, WireAddress};

    s.register_agent(crate::agent::RegisterAgentArgs {
        display_name: "Ferris".into(),
        email: None,
        project: "ferroloop".into(),
        role: crate::agent::AgentRole::Lead,
        extra_areas: vec![],
        create_area: true,
        replace: false,
        at: At::from_unix_millis(5),
        by: "owner".into(),
    })
    .unwrap();
    s.upsert_state(crate::state::UpsertStateArgs {
        scope: crate::state::StateScope::Workspace,
        slug: "cursor-rule".into(),
        sensitivity: crate::state::SensitivityPatch::Inherit,
        payload: crate::state::StatePayload::Memory(crate::state::MemoryEntry {
            category: crate::state::MemoryCategory::Rule,
            basis: crate::state::MemoryBasis::Ruling,
            lifecycle: crate::state::MemoryLifecycle::Active,
            superseded_by: None,
            pinned: false,
            summary: "s".into(),
            body: "b".into(),
        }),
        at: At::from_unix_millis(6),
        by: "jarvis".into(),
    })
    .unwrap();
    s.send_wire(SendWireArgs {
        id: None,
        sender_id: None,
        sender_name: "jarvis".into(),
        sender_host: None,
        to: WireAddress::AgentName("ferris".into()),
        kind: MessageKind::Mail,
        urgency: MessageUrgency::Normal,
        durable: false,
        subject: "s".into(),
        body: "b".into(),
        reply_to: None,
        thread_id: None,
        deadline_at: None,
        at: At::from_unix_millis(10),
    })
    .unwrap();
    // Each log holds a row, and a cursor before it reads it.
    assert!(!s.registry_events_after(0).unwrap().is_empty());
    assert!(!s.state_revisions_after(0).unwrap().is_empty());
    assert!(!s.wire_messages_after(0).unwrap().is_empty());
    assert!(!s.wire_receipts_after(0).unwrap().is_empty());
    for cursor in [u64::MAX, u64::MAX - 1] {
        assert!(s.registry_events_after(cursor).unwrap().is_empty());
        assert!(s.state_revisions_after(cursor).unwrap().is_empty());
        assert!(s.wire_messages_after(cursor).unwrap().is_empty());
        assert!(s.wire_receipts_after(cursor).unwrap().is_empty());
    }
}

pub fn workflow_store<S: WorkflowStore + Catalog + Handles, G>(make: impl Fn() -> (S, G)) {
    let cases: &[fn(&S)] = &[
        workflow_def_upserts_resolves_by_slug_and_handle_and_validates_graph::<S>,
        workflow_run_lifecycle_persists_and_filters_by_project_and_workflow::<S>,
        workflow_methods_refuse_wrong_kind_ids::<S>,
    ];
    run_suite("workflow-store", WORKFLOW_STORE_CASES, cases, make);
}

fn area_round_trips_and_normalizes_key<S: AgentRegistry>(s: &S) {
    let a = s
        .upsert_area(crate::agent::AreaRecord {
            area_key: " Ferro_Loop ".into(),
            name: "FerroLoop".into(),
            path: Some("FerroLoop/".into()),
            parent: None,
            purpose: "Agent orchestration".into(),
            updated_at: At::from_unix_millis(10),
            by: "jarvis".into(),
        })
        .unwrap();
    assert_eq!(a.area_key, "ferro_loop");
    assert_eq!(s.get_area("FERRO_LOOP").unwrap(), Some(a.clone()));
    assert_eq!(s.list_areas().unwrap(), vec![a]);
}

fn area_delete_removes_the_area_logs_one_event_and_is_idempotent<S: AgentRegistry>(s: &S) {
    let area = |key: &str| crate::agent::AreaRecord {
        area_key: key.into(),
        name: key.into(),
        path: None,
        parent: None,
        purpose: "p".into(),
        updated_at: At::from_unix_millis(10),
        by: "jarvis".into(),
    };
    s.upsert_area(area("gone")).unwrap();
    s.upsert_area(area("kept")).unwrap();
    let before = s.registry_events_after(0).unwrap().len();
    assert!(
        s.delete_area("GONE", At::from_unix_millis(11), "owner")
            .unwrap()
    );
    assert_eq!(s.get_area("gone").unwrap(), None);
    assert!(s.get_area("kept").unwrap().is_some());
    let events = s.registry_events_after(0).unwrap();
    assert_eq!(events.len(), before + 1);
    assert!(matches!(
        &events.last().unwrap().1.kind,
        crate::agent::RegistryEventKind::AreaDelete { area_key } if area_key == "gone"
    ));
    // Absent: nothing changes, nothing is logged.
    assert!(
        !s.delete_area("gone", At::from_unix_millis(12), "owner")
            .unwrap()
    );
    assert_eq!(s.registry_events_after(0).unwrap().len(), before + 1);
    // An imported delete removes the area too, and a later upsert makes it again.
    let mut remote = events.last().unwrap().1.clone();
    remote.event_id = crate::ids::seq_iri(9_000_001);
    remote.kind = crate::agent::RegistryEventKind::AreaDelete {
        area_key: "kept".into(),
    };
    s.import_registry_events(&[remote]).unwrap();
    assert_eq!(s.get_area("kept").unwrap(), None);
    s.upsert_area(area("kept")).unwrap();
    assert!(s.get_area("kept").unwrap().is_some());
}

fn register_agent_requires_existing_area_unless_create_area_is_set<S: AgentRegistry>(s: &S) {
    let err = s
        .register_agent(crate::agent::RegisterAgentArgs {
            display_name: "Ferris".into(),
            email: None,
            project: "ferroloop".into(),
            role: crate::agent::AgentRole::Lead,
            extra_areas: vec![],
            create_area: false,
            replace: false,
            at: At::from_unix_millis(10),
            by: "owner".into(),
        })
        .unwrap_err();
    assert!(matches!(err, StoreError::NoSuchArea(ref k) if k == "ferroloop"));

    let rec = s
        .register_agent(crate::agent::RegisterAgentArgs {
            display_name: "Ferris".into(),
            email: None,
            project: "ferroloop".into(),
            role: crate::agent::AgentRole::Lead,
            extra_areas: vec!["notes".into()],
            create_area: true,
            replace: false,
            at: At::from_unix_millis(11),
            by: "owner".into(),
        })
        .unwrap();
    assert_eq!(rec.name_key, "ferris");
    assert_eq!(rec.email, "ferris@artificialhumanity.io");
    assert!(s.get_area("ferroloop").unwrap().is_some());
    assert!(s.get_area("notes").unwrap().is_some());
}

fn agent_resolves_by_case_insensitive_name_and_numeric_handle<S: AgentRegistry + Handles>(s: &S) {
    let rec = s
        .register_agent(crate::agent::RegisterAgentArgs {
            display_name: "Ferris".into(),
            email: None,
            project: "ferroloop".into(),
            role: crate::agent::AgentRole::Lead,
            extra_areas: vec![],
            create_area: true,
            replace: false,
            at: At::from_unix_millis(10),
            by: "owner".into(),
        })
        .unwrap();
    assert_eq!(s.agent_by_name("FERRIS").unwrap(), Some(rec.clone()));
    assert_eq!(s.get_agent(&rec.id).unwrap(), Some(rec.clone()));
    let h = s.handle_of(Kind::Agent, rec.id.iri()).unwrap().unwrap();
    assert_eq!(s.resolve_handle(Kind::Agent, h).unwrap(), Some(rec.id.0));
}

fn agent_collision_refuses_active_and_retired_without_replace_and_preserves_iri_on_replace<
    S: AgentRegistry,
>(
    s: &S,
) {
    let first = s
        .register_agent(crate::agent::RegisterAgentArgs {
            display_name: "Ferris".into(),
            email: None,
            project: "ferroloop".into(),
            role: crate::agent::AgentRole::Assistant,
            extra_areas: vec![],
            create_area: true,
            replace: false,
            at: At::from_unix_millis(10),
            by: "owner".into(),
        })
        .unwrap();
    let err = s
        .register_agent(crate::agent::RegisterAgentArgs {
            display_name: "ferris".into(),
            email: None,
            project: "ferroloop".into(),
            role: crate::agent::AgentRole::Assistant,
            extra_areas: vec![],
            create_area: false,
            replace: false,
            at: At::from_unix_millis(11),
            by: "owner".into(),
        })
        .unwrap_err();
    assert!(matches!(
        err,
        StoreError::AgentCollision {
            status: crate::agent::AgentStatus::Active,
            ..
        }
    ));

    s.retire_agent(&first.id, At::from_unix_millis(12), "owner")
        .unwrap();
    let err_retired = s
        .register_agent(crate::agent::RegisterAgentArgs {
            display_name: "Ferris".into(),
            email: None,
            project: "ferroloop".into(),
            role: crate::agent::AgentRole::Assistant,
            extra_areas: vec![],
            create_area: false,
            replace: false,
            at: At::from_unix_millis(13),
            by: "owner".into(),
        })
        .unwrap_err();
    assert!(matches!(
        err_retired,
        StoreError::AgentCollision {
            status: crate::agent::AgentStatus::Retired,
            ..
        }
    ));

    let resumed = s
        .register_agent(crate::agent::RegisterAgentArgs {
            display_name: "Ferris".into(),
            email: None,
            project: "ferroloop".into(),
            role: crate::agent::AgentRole::Lead,
            extra_areas: vec![],
            create_area: false,
            replace: true,
            at: At::from_unix_millis(14),
            by: "owner".into(),
        })
        .unwrap();
    assert_eq!(resumed.id, first.id);
    assert_eq!(resumed.status, crate::agent::AgentStatus::Active);
    assert_eq!(resumed.role, crate::agent::AgentRole::Lead);
}

fn member_registry_writes_check_the_current_assignment<S: AgentRegistry>(s: &S) {
    use crate::agent::{
        AgentRegistrationPolicy::MemberOnly, AgentRole, AgentStatus, RegisterAgentArgs,
    };

    let mut args = RegisterAgentArgs {
        display_name: "Ferris".into(),
        email: None,
        project: "ferroloop".into(),
        role: AgentRole::Assistant,
        extra_areas: vec![],
        create_area: true,
        replace: false,
        at: At::from_unix_millis(10),
        by: "owner".into(),
    };
    let member = s
        .register_agent_with_policy(args.clone(), MemberOnly)
        .unwrap();
    args.replace = true;
    args.role = AgentRole::Director;
    let promoted = s.register_agent(args.clone()).unwrap();
    let events = s.registry_events_after(0).unwrap();

    let at = At::from_unix_millis(11);
    let denied = s.retire_agent_with_policy(&member.id, at.clone(), "owner", MemberOnly);
    assert!(
        matches!(denied, Err(StoreError::SupervisorRetirementRequiresOwner)),
        "{denied:?}"
    );
    args.role = AgentRole::Assistant;
    let denied = s.register_agent_with_policy(args.clone(), MemberOnly);
    assert!(
        matches!(denied, Err(StoreError::SupervisorRegistrationRequiresOwner)),
        "{denied:?}"
    );
    assert_eq!(s.get_agent(&member.id).unwrap(), Some(promoted));
    assert_eq!(s.registry_events_after(0).unwrap(), events);

    s.register_agent(args).unwrap();
    let retired = s
        .retire_agent_with_policy(&member.id, at, "member", MemberOnly)
        .unwrap();
    assert_eq!(retired.status, AgentStatus::Retired);
}

fn one_lead_per_project_refuses_second_lead_and_retires_previous_on_replace<S: AgentRegistry>(
    s: &S,
) {
    let first = s
        .register_agent(crate::agent::RegisterAgentArgs {
            display_name: "Ferris".into(),
            email: None,
            project: "ferroloop".into(),
            role: crate::agent::AgentRole::Lead,
            extra_areas: vec![],
            create_area: true,
            replace: false,
            at: At::from_unix_millis(10),
            by: "owner".into(),
        })
        .unwrap();
    let err = s
        .register_agent(crate::agent::RegisterAgentArgs {
            display_name: "Cogs".into(),
            email: None,
            project: "ferroloop".into(),
            role: crate::agent::AgentRole::Lead,
            extra_areas: vec![],
            create_area: false,
            replace: false,
            at: At::from_unix_millis(11),
            by: "owner".into(),
        })
        .unwrap_err();
    assert!(matches!(err, StoreError::LeadTaken { .. }));

    let second = s
        .register_agent(crate::agent::RegisterAgentArgs {
            display_name: "Cogs".into(),
            email: None,
            project: "ferroloop".into(),
            role: crate::agent::AgentRole::Lead,
            extra_areas: vec![],
            create_area: false,
            replace: true,
            at: At::from_unix_millis(12),
            by: "owner".into(),
        })
        .unwrap();
    assert_eq!(second.status, crate::agent::AgentStatus::Active);
    assert_eq!(
        s.get_agent(&first.id).unwrap().unwrap().status,
        crate::agent::AgentStatus::Retired
    );
}

fn reports_to_tracks_active_project_lead_or_owner<S: AgentRegistry>(s: &S) {
    let lead = s
        .register_agent(crate::agent::RegisterAgentArgs {
            display_name: "Ferris".into(),
            email: None,
            project: "ferroloop".into(),
            role: crate::agent::AgentRole::Lead,
            extra_areas: vec![],
            create_area: true,
            replace: false,
            at: At::from_unix_millis(10),
            by: "owner".into(),
        })
        .unwrap();
    let assistant = s
        .register_agent(crate::agent::RegisterAgentArgs {
            display_name: "Cogs".into(),
            email: None,
            project: "ferroloop".into(),
            role: crate::agent::AgentRole::Assistant,
            extra_areas: vec![],
            create_area: false,
            replace: false,
            at: At::from_unix_millis(11),
            by: "ferris".into(),
        })
        .unwrap();
    let active = s.list_agents(None, false).unwrap();
    assert_eq!(crate::agent::reports_to(&lead, &active), "Owner");
    assert_eq!(crate::agent::reports_to(&assistant, &active), "Ferris");
}

fn registry_event_import_deduplicates_detects_tamper_and_aliases_offline_collision<
    S: AgentRegistry + Handles,
>(
    s: &S,
) {
    let local = s
        .register_agent(crate::agent::RegisterAgentArgs {
            display_name: "Ferris".into(),
            email: None,
            project: "ferroloop".into(),
            role: crate::agent::AgentRole::Lead,
            extra_areas: vec![],
            create_area: true,
            replace: false,
            at: At::from_unix_millis(10),
            by: "owner".into(),
        })
        .unwrap();
    let events: Vec<_> = s
        .registry_events_after(0)
        .unwrap()
        .into_iter()
        .map(|(_, e)| e)
        .collect();
    // Deduplicate identical re-import.
    s.import_registry_events(&events).unwrap();

    // Tamper check on identical event_id with altered payload.
    let mut tampered = events.last().unwrap().clone();
    tampered.by = "mallory".into();
    assert!(matches!(
        s.import_registry_events(&[tampered]),
        Err(StoreError::Tampered { .. })
    ));

    // Offline collision: remote event has a different AgentId for "ferris".
    let remote_id = crate::ids::AgentId(crate::ids::seq_iri(999));
    let mut remote_rec = local.clone();
    remote_rec.id = remote_id.clone();
    remote_rec.display_name = "Ferris Remote".into();
    let collision_ev = crate::agent::RegistryEvent {
        event_id: crate::ids::seq_iri(998),
        at: At::from_unix_millis(20),
        by: "owner".into(),
        kind: crate::agent::RegistryEventKind::AgentUpsert(remote_rec),
    };
    s.import_registry_events(&[collision_ev]).unwrap();
    let resolved = s.get_agent(&local.id).unwrap().unwrap();
    assert_eq!(resolved.id, remote_id);
    assert_eq!(resolved.display_name, "Ferris Remote");
}

fn registry_event(n: u64, kind: crate::agent::RegistryEventKind) -> crate::agent::RegistryEvent {
    crate::agent::RegistryEvent {
        event_id: seq_iri(9_000_000 + n),
        at: At::from_unix_millis(20),
        by: "remote".into(),
        kind,
    }
}

fn ordinary_registry_import_protects_supervisors_and_preserves_replay<S: AgentRegistry>(s: &S) {
    use crate::agent::{AgentRole, AgentStatus, RegisterAgentArgs, RegistryEventKind::*};
    use crate::ids::AgentId;

    let lead = s
        .register_agent(RegisterAgentArgs {
            display_name: "Ferris".into(),
            email: None,
            project: "ferroloop".into(),
            role: AgentRole::Lead,
            extra_areas: vec![],
            create_area: true,
            replace: false,
            at: At::from_unix_millis(10),
            by: "owner".into(),
        })
        .unwrap();
    let mut canonical = lead.clone();
    canonical.id = AgentId(seq_iri(1000));
    let replay = registry_event(1, AgentUpsert(canonical.clone()));
    s.import_registry_events(std::slice::from_ref(&replay))
        .unwrap();
    let retired = s
        .retire_agent(&canonical.id, At::from_unix_millis(11), "owner")
        .unwrap();
    let mut member = canonical.clone();
    member.id = AgentId(seq_iri(1001));
    member.name_key = "member".into();
    member.display_name = "Member".into();
    member.email = "member@artificialhumanity.io".into();
    member.role = AgentRole::Assistant;
    let mut member_replacement = member.clone();
    member_replacement.id = AgentId(seq_iri(1002));
    let accepted = [
        registry_event(2, AgentUpsert(member.clone())),
        registry_event(3, AgentUpsert(member_replacement.clone())),
        registry_event(
            4,
            AgentRetire {
                id: member.id.clone(),
            },
        ),
    ];

    let promotions = [
        AgentRole::Director,
        AgentRole::Lead,
        AgentRole::LabManager,
        AgentRole::Custom("director".into()),
    ]
    .into_iter()
    .enumerate()
    .map(|(i, role)| {
        let mut rec = member.clone();
        rec.id = AgentId(seq_iri(1100 + i as u64));
        rec.name_key = format!("promotion-{i}");
        rec.role = role;
        if i == 2 {
            rec.status = AgentStatus::Retired;
        }
        registry_event(5 + i as u64, AgentUpsert(rec))
    });
    let mut same_name = member.clone();
    same_name.id = AgentId(seq_iri(1200));
    same_name.name_key.clone_from(&canonical.name_key);
    let mut case_variant = same_name.clone();
    case_variant.id = AgentId(seq_iri(1201));
    case_variant.name_key.make_ascii_uppercase();
    let mut same_id = member.clone();
    same_id.id.clone_from(&canonical.id);
    same_id.name_key = "overwrite-by-id".into();
    let mut aliased_id = member.clone();
    aliased_id.id.clone_from(&lead.id);
    aliased_id.name_key = "overwrite-by-alias".into();
    let deferred: Vec<_> = promotions
        .chain([
            registry_event(9, AgentUpsert(same_name.clone())),
            registry_event(10, AgentUpsert(case_variant)),
            registry_event(11, AgentUpsert(same_id)),
            registry_event(12, AgentUpsert(aliased_id)),
            registry_event(
                13,
                AgentRetire {
                    id: lead.id.clone(),
                },
            ),
        ])
        .collect();

    let log = s.registry_events_after(0).unwrap();
    let cursor = log.last().unwrap().0;
    let batch: Vec<_> = std::iter::once(replay.clone())
        .chain(accepted[..1].iter().cloned())
        .chain(deferred.iter().cloned())
        .chain(accepted[1..].iter().cloned())
        .collect();
    assert_eq!(
        s.import_ordinary_registry_events(&batch)
            .unwrap()
            .deferred_event_ids,
        deferred
            .iter()
            .map(|ev| ev.event_id.clone())
            .collect::<Vec<_>>(),
    );
    let logged: Vec<_> = s
        .registry_events_after(cursor)
        .unwrap()
        .into_iter()
        .map(|(_, ev)| ev)
        .collect();
    assert_eq!(logged, accepted);
    assert_eq!(s.get_agent(&lead.id).unwrap(), Some(retired.clone()));
    assert_eq!(s.agent_by_name("ferris").unwrap(), Some(retired));
    assert!(matches!(
        s.get_agent(&same_name.id),
        Ok(None) | Err(StoreError::NotOwned { .. })
    ));
    let saved_member = s.agent_by_name("member").unwrap().unwrap();
    assert_eq!(saved_member.id, member_replacement.id);
    assert_eq!(saved_member.status, AgentStatus::Retired);

    let mut tampered = replay;
    tampered.by = "other".into();
    let mut earlier = member_replacement;
    earlier.display_name = "Earlier update".into();
    let earlier = registry_event(14, AgentUpsert(earlier));
    assert!(matches!(
        s.import_ordinary_registry_events(&[earlier, tampered]),
        Err(StoreError::Tampered { .. })
    ));
    assert_eq!(
        s.registry_events_after(cursor).unwrap().len(),
        accepted.len()
    );
    assert_eq!(s.agent_by_name("member").unwrap(), Some(saved_member));
    let held = &deferred[0];
    s.import_registry_events(std::slice::from_ref(held))
        .unwrap();
    assert!(s.agent_by_name("promotion-0").unwrap().is_some());
    assert!(
        s.import_ordinary_registry_events(std::slice::from_ref(held))
            .unwrap()
            .deferred_event_ids
            .is_empty()
    );
}

fn ordinary_registry_import_preserves_area_authority_and_allows_metadata<
    S: AgentRegistry + StateStore,
>(
    s: &S,
) {
    use crate::agent::{AreaRecord, RegistryEventKind::*};
    use crate::authority::{DirectorSetting, write_director_setting};

    let at = At::from_unix_millis(10);
    let area = |name| AreaRecord::new(name, None, "purpose", at.clone(), "owner").unwrap();
    write_director_setting(
        s,
        &DirectorSetting {
            workspace_node: Some("workspace".into()),
            ..Default::default()
        },
        at.clone(),
        "owner",
    )
    .unwrap();
    let workspace_new = registry_event(1, AreaUpsert(area("workspace")));
    assert_eq!(
        s.import_ordinary_registry_events(std::slice::from_ref(&workspace_new))
            .unwrap()
            .deferred_event_ids
            .as_slice(),
        std::slice::from_ref(&workspace_new.event_id),
    );
    assert!(s.get_area("workspace").unwrap().is_none());
    s.import_registry_events(&[workspace_new]).unwrap();
    let parent = s.upsert_area(area("parent")).unwrap();
    let mut linked = area("child");
    linked.parent = Some("parent".into());
    let linked = s.upsert_area(linked).unwrap();
    let mut dangling = area("dangling");
    dangling.parent = Some("missing".into());
    s.upsert_area(dangling).unwrap();

    let mut new_link = area("new-child");
    new_link.parent = Some(" PARENT ".into());
    let mut clear = linked.clone();
    clear.parent = None;
    let mut reparent = linked.clone();
    reparent.parent = Some("workspace".into());
    let mut rename = linked.clone();
    rename.name = "new child name".into();
    let mut redirect = parent.clone();
    redirect.path = Some("/other-root/parent".into());
    let mut workspace_redirect = area("workspace");
    workspace_redirect.name = "different workspace".into();
    let delete = |area_key: &str| AreaDelete {
        area_key: area_key.into(),
    };
    let noncanonical_delete = registry_event(17, delete(" CHILD "));
    assert_eq!(
        s.import_ordinary_registry_events(std::slice::from_ref(&noncanonical_delete))
            .unwrap()
            .deferred_event_ids,
        vec![noncanonical_delete.event_id],
    );
    let deferred = [
        registry_event(2, AreaUpsert(new_link)),
        registry_event(3, AreaUpsert(clear)),
        registry_event(4, AreaUpsert(reparent)),
        registry_event(5, AreaUpsert(rename)),
        registry_event(6, AreaUpsert(redirect)),
        registry_event(7, AreaUpsert(workspace_redirect)),
        registry_event(8, AreaUpsert(area("missing"))),
        registry_event(9, delete("parent")),
        registry_event(10, delete("child")),
        registry_event(11, delete("workspace")),
    ];

    let mut metadata = linked;
    metadata.area_key = " CHILD ".into();
    metadata.parent = Some(" PARENT ".into());
    metadata.purpose = "new purpose".into();
    let mut workspace_metadata = area("workspace");
    workspace_metadata.purpose = "new workspace purpose".into();
    let accepted = [
        registry_event(12, AreaUpsert(metadata)),
        registry_event(13, AreaUpsert(workspace_metadata)),
        registry_event(14, AreaUpsert(area("flat"))),
        registry_event(15, AreaUpsert(area("removable"))),
        registry_event(16, delete(" REMOVABLE ")),
    ];
    let cursor = s.registry_events_after(0).unwrap().last().unwrap().0;
    let batch: Vec<_> = accepted[..2]
        .iter()
        .chain(&deferred)
        .chain(&accepted[2..])
        .cloned()
        .collect();
    assert_eq!(
        s.import_ordinary_registry_events(&batch)
            .unwrap()
            .deferred_event_ids,
        deferred
            .iter()
            .map(|ev| ev.event_id.clone())
            .collect::<Vec<_>>(),
    );
    let logged: Vec<_> = s
        .registry_events_after(cursor)
        .unwrap()
        .into_iter()
        .map(|(_, ev)| ev)
        .collect();
    assert_eq!(logged, accepted);
    let child = s.get_area("child").unwrap().unwrap();
    assert_eq!(child.parent.as_deref(), Some("parent"));
    assert_eq!(child.purpose, "new purpose");
    assert_eq!(s.get_area("parent").unwrap(), Some(parent));
    let workspace = s.get_area("workspace").unwrap().unwrap();
    assert_eq!(workspace.name, "workspace");
    assert_eq!(workspace.purpose, "new workspace purpose");
    for absent in ["new-child", "missing", "removable"] {
        assert!(s.get_area(absent).unwrap().is_none(), "{absent}");
    }
    assert!(s.get_area("flat").unwrap().is_some());
    s.import_registry_events(&deferred[7..8]).unwrap();
    assert!(s.get_area("parent").unwrap().is_none());
}

fn ordinary_registry_import_refuses_cross_kind_aliases<S: AgentRegistry + StateStore>(s: &S) {
    use crate::agent::{AgentRole, RegisterAgentArgs, RegistryEventKind};
    use crate::authority::{
        DIRECTOR_SETTING_SLUG, DirectorSetting, read_director_setting, write_director_setting,
    };
    use crate::state::{StateConcern, StateScope};

    let at = At::from_unix_millis(10);
    let setting = write_director_setting(
        s,
        &DirectorSetting {
            workspace_node: Some("workspace".into()),
            ..Default::default()
        },
        at.clone(),
        "owner",
    )
    .unwrap();
    let state_id = s
        .get_state_by_key(
            &StateScope::Workspace,
            StateConcern::Runtime,
            DIRECTOR_SETTING_SLUG,
        )
        .unwrap()
        .unwrap()
        .id;
    let member = s
        .register_agent(RegisterAgentArgs {
            display_name: "Member".into(),
            email: None,
            project: "workspace".into(),
            role: AgentRole::Assistant,
            extra_areas: vec![],
            create_area: true,
            replace: false,
            at,
            by: "owner".into(),
        })
        .unwrap();
    let log = s.registry_events_after(0).unwrap();
    let mut replacement = member.clone();
    replacement.id = crate::ids::AgentId(state_id.0.clone());
    let event = registry_event(1, RegistryEventKind::AgentUpsert(replacement));
    assert!(matches!(
        s.import_ordinary_registry_events(&[event]),
        Err(StoreError::WrongKind { id, expected: Kind::Agent, found: Kind::State })
            if &id == state_id.iri()
    ));
    assert_eq!(s.registry_events_after(0).unwrap(), log);
    assert_eq!(s.agent_by_name("member").unwrap(), Some(member));
    assert_eq!(read_director_setting(s).unwrap(), setting);
}

fn ordinary_registry_import_preserves_order_for_trusted_replay<S: AgentRegistry>(s: &S) {
    use crate::agent::{AgentRecord, AgentRole, AgentStatus, AreaRecord, RegistryEventKind::*};
    use crate::ids::AgentId;

    let at = At::from_unix_millis(10);
    let director = AgentRecord {
        id: AgentId(seq_iri(2_001)),
        name_key: "director".into(),
        display_name: "Director".into(),
        email: "director@artificialhumanity.io".into(),
        project: "child".into(),
        role: AgentRole::Director,
        extra_areas: vec![],
        status: AgentStatus::Active,
        updated_at: at.clone(),
        by: "owner".into(),
    };
    let mut member = director.clone();
    member.id = AgentId(seq_iri(2_002));
    member.role = AgentRole::Assistant;
    let area = |key| AreaRecord::new(key, None, "purpose", at.clone(), "owner").unwrap();
    let mut linked = area("child");
    linked.parent = Some("parent".into());
    let mut unlinked = area("child");
    unlinked.area_key = " CHILD ".into();
    let held = [
        registry_event(1, AgentUpsert(director.clone())),
        registry_event(2, AgentUpsert(member.clone())),
        registry_event(3, AgentRetire { id: member.id }),
        registry_event(4, AreaUpsert(linked)),
        registry_event(5, AreaUpsert(unlinked)),
        registry_event(6, AreaUpsert(area("parent"))),
    ];
    let independent = registry_event(7, AreaUpsert(area("ordinary")));
    let mut substitution = independent.clone();
    substitution.event_id.clone_from(&held[0].event_id);
    let conflicting_ids = [independent.clone(), held[0].clone(), substitution];
    assert!(matches!(
        s.import_ordinary_registry_events(&conflicting_ids),
        Err(StoreError::Tampered { id, .. }) if id == held[0].event_id
    ));
    assert!(s.registry_events_after(0).unwrap().is_empty());
    assert!(s.list_areas().unwrap().is_empty());
    let batch: Vec<_> = held
        .iter()
        .cloned()
        .chain([held[0].clone(), independent.clone()])
        .collect();

    assert_eq!(
        s.import_ordinary_registry_events(&batch)
            .unwrap()
            .deferred_event_ids,
        held.iter()
            .chain(&held[..1])
            .map(|ev| ev.event_id.clone())
            .collect::<Vec<_>>(),
    );
    assert_eq!(s.registry_events_after(0).unwrap(), vec![(1, independent)]);
    assert_eq!(s.list_areas().unwrap(), vec![area("ordinary")]);
    assert!(s.list_agents(None, true).unwrap().is_empty());

    let cold = crate::mem::MemStore::default();
    cold.import_registry_events(&batch).unwrap();
    s.import_registry_events(&batch).unwrap();
    assert_eq!(s.list_areas().unwrap(), cold.list_areas().unwrap());
    assert_eq!(
        s.list_agents(None, true).unwrap(),
        cold.list_agents(None, true).unwrap()
    );
    assert_eq!(
        s.get_agent(&director.id).unwrap(),
        cold.get_agent(&director.id).unwrap()
    );
    assert_eq!(s.get_area("child").unwrap().unwrap().parent, None);
    let member = s.agent_by_name("director").unwrap().unwrap();
    assert_eq!(member.role, AgentRole::Assistant);
    assert_eq!(member.status, AgentStatus::Retired);
}

fn memory_handoff_and_runtime_crud_and_key_lookup<S: StateStore>(s: &S) {
    let mem = s
        .upsert_state(crate::state::UpsertStateArgs {
            scope: crate::state::StateScope::Workspace,
            slug: "ste-rule".into(),
            sensitivity: crate::state::SensitivityPatch::Inherit,
            payload: crate::state::StatePayload::Memory(crate::state::MemoryEntry {
                category: crate::state::MemoryCategory::Rule,
                basis: crate::state::MemoryBasis::Ruling,
                lifecycle: crate::state::MemoryLifecycle::Active,
                superseded_by: None,
                pinned: true,
                summary: "Use STE for owner prose".into(),
                body: "Body".into(),
            }),
            at: At::from_unix_millis(10),
            by: "jarvis".into(),
        })
        .unwrap();
    assert_eq!(mem.concern, crate::state::StateConcern::Memory);
    assert_eq!(
        s.get_state_by_key(
            &crate::state::StateScope::Workspace,
            crate::state::StateConcern::Memory,
            "ste-rule",
        )
        .unwrap(),
        Some(mem.clone())
    );
    assert_eq!(s.state_revisions(&mem.id).unwrap().len(), 1);

    let handoff = s
        .upsert_state(crate::state::UpsertStateArgs {
            scope: crate::state::StateScope::Project("ferroloop".into()),
            slug: "current".into(),
            sensitivity: crate::state::SensitivityPatch::Inherit,
            payload: crate::state::StatePayload::Handoff(crate::state::HandoffEntry {
                summary: "Task 1 green".into(),
                shipped: vec!["types".into()],
                in_flight: vec![],
                blockers: vec![],
                next_steps: vec!["Task 2".into()],
                notes: None,
            }),
            at: At::from_unix_millis(11),
            by: "ferris".into(),
        })
        .unwrap();
    assert_eq!(handoff.concern, crate::state::StateConcern::Handoff);

    let runtime = s
        .upsert_state(crate::state::UpsertStateArgs {
            scope: crate::state::StateScope::Project("ferroloop".into()),
            slug: "gpu_lease".into(),
            sensitivity: crate::state::SensitivityPatch::Inherit,
            payload: crate::state::StatePayload::Runtime(crate::state::RuntimeEntry {
                value: serde_json::json!({"holder": "ferris"}),
                merge_mode: crate::state::MergeMode::LastWriter,
            }),
            at: At::from_unix_millis(12),
            by: "ferris".into(),
        })
        .unwrap();
    assert_eq!(runtime.concern, crate::state::StateConcern::Runtime);
    assert_eq!(
        s.list_state(
            Some(&crate::state::StateScope::Project("ferroloop".into())),
            None
        )
        .unwrap()
        .len(),
        2
    );

    let proj_scope = crate::state::StateScope::Project("ferroloop".into());
    assert!(
        s.delete_state_by_key(
            &proj_scope,
            crate::state::StateConcern::Runtime,
            "gpu_lease"
        )
        .unwrap()
    );
    assert!(
        !s.delete_state_by_key(
            &proj_scope,
            crate::state::StateConcern::Runtime,
            "gpu_lease"
        )
        .unwrap()
    );
    assert_eq!(
        s.get_state_by_key(
            &proj_scope,
            crate::state::StateConcern::Runtime,
            "gpu_lease"
        )
        .unwrap(),
        None
    );
    assert_eq!(
        s.list_state(Some(&proj_scope), Some(crate::state::StateConcern::Runtime))
            .unwrap()
            .len(),
        0
    );
    assert_eq!(s.list_state(Some(&proj_scope), None).unwrap().len(), 1);

    let reupserted = s
        .upsert_state(crate::state::UpsertStateArgs {
            scope: proj_scope.clone(),
            slug: "gpu_lease".into(),
            sensitivity: crate::state::SensitivityPatch::Inherit,
            payload: crate::state::StatePayload::Runtime(crate::state::RuntimeEntry {
                value: serde_json::json!({"holder": "ada"}),
                merge_mode: crate::state::MergeMode::LastWriter,
            }),
            at: At::from_unix_millis(13),
            by: "ada".into(),
        })
        .unwrap();
    assert_eq!(
        s.get_state_by_key(
            &proj_scope,
            crate::state::StateConcern::Runtime,
            "gpu_lease"
        )
        .unwrap(),
        Some(reupserted.clone())
    );
    assert_eq!(
        s.list_state(Some(&proj_scope), Some(crate::state::StateConcern::Runtime))
            .unwrap(),
        vec![reupserted]
    );
}

fn sensitive_flag_is_sticky_until_explicitly_cleared_and_ever_sensitive_persists<S: StateStore>(
    s: &S,
) {
    let created = s
        .upsert_state(crate::state::UpsertStateArgs {
            scope: crate::state::StateScope::Workspace,
            slug: "token_hint".into(),
            sensitivity: crate::state::SensitivityPatch::SetSensitive,
            payload: crate::state::StatePayload::Runtime(crate::state::RuntimeEntry {
                value: serde_json::json!({"v": 1}),
                merge_mode: crate::state::MergeMode::Conflict,
            }),
            at: At::from_unix_millis(10),
            by: "jarvis".into(),
        })
        .unwrap();
    assert!(created.sensitive);
    assert!(created.ever_sensitive);

    // Omitting sensitivity flag (Inherit) preserves `sensitive == true`.
    let updated = s
        .upsert_state(crate::state::UpsertStateArgs {
            scope: crate::state::StateScope::Workspace,
            slug: "token_hint".into(),
            sensitivity: crate::state::SensitivityPatch::Inherit,
            payload: crate::state::StatePayload::Runtime(crate::state::RuntimeEntry {
                value: serde_json::json!({"v": 2}),
                merge_mode: crate::state::MergeMode::Conflict,
            }),
            at: At::from_unix_millis(11),
            by: "jarvis".into(),
        })
        .unwrap();
    assert!(updated.sensitive);
    assert!(updated.ever_sensitive);

    // Explicit ClearSensitive sets `sensitive = false` while `ever_sensitive` remains true.
    let cleared = s
        .upsert_state(crate::state::UpsertStateArgs {
            scope: crate::state::StateScope::Workspace,
            slug: "token_hint".into(),
            sensitivity: crate::state::SensitivityPatch::ClearSensitive,
            payload: crate::state::StatePayload::Runtime(crate::state::RuntimeEntry {
                value: serde_json::json!({"v": 3}),
                merge_mode: crate::state::MergeMode::Conflict,
            }),
            at: At::from_unix_millis(12),
            by: "jarvis".into(),
        })
        .unwrap();
    assert!(!cleared.sensitive);
    assert!(cleared.ever_sensitive);
}

fn memory_superseded_validates_target_exists_and_is_memory<S: StateStore>(s: &S) {
    let old = s
        .upsert_state(crate::state::UpsertStateArgs {
            scope: crate::state::StateScope::Workspace,
            slug: "old_rule".into(),
            sensitivity: crate::state::SensitivityPatch::Inherit,
            payload: crate::state::StatePayload::Memory(crate::state::MemoryEntry {
                category: crate::state::MemoryCategory::Rule,
                basis: crate::state::MemoryBasis::Ruling,
                lifecycle: crate::state::MemoryLifecycle::Active,
                superseded_by: None,
                pinned: false,
                summary: "Old rule".into(),
                body: "Old".into(),
            }),
            at: At::from_unix_millis(10),
            by: "jarvis".into(),
        })
        .unwrap();

    // Superseding by self is rejected.
    let self_err = s
        .retire_memory(
            &crate::state::StateScope::Workspace,
            "old_rule",
            crate::state::MemoryLifecycle::Superseded,
            Some(old.id.clone()),
            At::from_unix_millis(11),
            "jarvis",
        )
        .unwrap_err();
    assert!(matches!(self_err, StoreError::InvalidState(_)));

    // Superseding by a non-Memory entry is rejected.
    let handoff = s
        .upsert_state(crate::state::UpsertStateArgs {
            scope: crate::state::StateScope::Workspace,
            slug: "current".into(),
            sensitivity: crate::state::SensitivityPatch::Inherit,
            payload: crate::state::StatePayload::Handoff(crate::state::HandoffEntry {
                summary: "Handoff".into(),
                shipped: vec![],
                in_flight: vec![],
                blockers: vec![],
                next_steps: vec![],
                notes: None,
            }),
            at: At::from_unix_millis(12),
            by: "jarvis".into(),
        })
        .unwrap();
    let wrong_concern = s
        .retire_memory(
            &crate::state::StateScope::Workspace,
            "old_rule",
            crate::state::MemoryLifecycle::Superseded,
            Some(handoff.id),
            At::from_unix_millis(13),
            "jarvis",
        )
        .unwrap_err();
    assert!(matches!(wrong_concern, StoreError::InvalidState(_)));

    // Superseding by a valid Memory entry succeeds.
    let new_mem = s
        .upsert_state(crate::state::UpsertStateArgs {
            scope: crate::state::StateScope::Workspace,
            slug: "new_rule".into(),
            sensitivity: crate::state::SensitivityPatch::Inherit,
            payload: crate::state::StatePayload::Memory(crate::state::MemoryEntry {
                category: crate::state::MemoryCategory::Rule,
                basis: crate::state::MemoryBasis::Ruling,
                lifecycle: crate::state::MemoryLifecycle::Active,
                superseded_by: None,
                pinned: false,
                summary: "New rule".into(),
                body: "New".into(),
            }),
            at: At::from_unix_millis(14),
            by: "jarvis".into(),
        })
        .unwrap();
    let retired = s
        .retire_memory(
            &crate::state::StateScope::Workspace,
            "old_rule",
            crate::state::MemoryLifecycle::Superseded,
            Some(new_mem.id.clone()),
            At::from_unix_millis(15),
            "jarvis",
        )
        .unwrap();
    match retired.payload {
        crate::state::StatePayload::Memory(m) => {
            assert_eq!(m.lifecycle, crate::state::MemoryLifecycle::Superseded);
            assert_eq!(m.superseded_by, Some(new_mem.id));
        }
        other => panic!("expected Memory payload, got {other:?}"),
    }
}

fn conditional_delete_removes_only_the_expected_revision<S: StateStore>(s: &S) {
    use crate::state::{
        MergeMode, RuntimeEntry, SensitivityPatch, StateConcern, StatePayload, StateScope,
        UpsertStateArgs,
    };
    let scope = StateScope::Workspace;
    let write = |value: u64| {
        s.upsert_state(UpsertStateArgs {
            scope: scope.clone(),
            slug: "launch_receipt".into(),
            sensitivity: SensitivityPatch::Inherit,
            payload: StatePayload::Runtime(RuntimeEntry {
                value: serde_json::json!(value),
                merge_mode: MergeMode::LastWriter,
            }),
            at: At::from_unix_millis(value),
            by: "ferris".into(),
        })
        .unwrap()
    };
    let read = || {
        s.get_state_by_key(&scope, StateConcern::Runtime, "launch_receipt")
            .unwrap()
    };

    // A missing key is not deleted.
    let first = write(1);
    assert!(
        s.delete_state_by_key(&scope, StateConcern::Runtime, "launch_receipt")
            .unwrap()
    );
    assert!(
        !s.delete_state_if_current(
            &scope,
            StateConcern::Runtime,
            "launch_receipt",
            &first.head_revision
        )
        .unwrap()
    );

    // A key rewritten since its revision was read is kept.
    let stale = write(2);
    let newer = write(3);
    assert_ne!(stale.head_revision, newer.head_revision);
    assert!(
        !s.delete_state_if_current(
            &scope,
            StateConcern::Runtime,
            "launch_receipt",
            &stale.head_revision
        )
        .unwrap()
    );
    assert_eq!(read(), Some(newer.clone()));

    // The current revision is deleted.
    assert!(
        s.delete_state_if_current(
            &scope,
            StateConcern::Runtime,
            "launch_receipt",
            &newer.head_revision
        )
        .unwrap()
    );
    assert_eq!(read(), None);
    assert!(
        s.list_state(Some(&scope), Some(StateConcern::Runtime))
            .unwrap()
            .is_empty()
    );
}

fn runtime_append_requires_array_and_rejects_scalar<S: StateStore>(s: &S) {
    let err = s
        .upsert_state(crate::state::UpsertStateArgs {
            scope: crate::state::StateScope::Workspace,
            slug: "events".into(),
            sensitivity: crate::state::SensitivityPatch::Inherit,
            payload: crate::state::StatePayload::Runtime(crate::state::RuntimeEntry {
                value: serde_json::json!({"not": "an array"}),
                merge_mode: crate::state::MergeMode::Append,
            }),
            at: At::from_unix_millis(10),
            by: "jarvis".into(),
        })
        .unwrap_err();
    assert!(matches!(err, StoreError::InvalidState(_)));
}

fn scope_concern_and_slug_are_immutable_for_an_entry_id<S: StateStore>(s: &S) {
    let entry = s
        .upsert_state(crate::state::UpsertStateArgs {
            scope: crate::state::StateScope::Workspace,
            slug: "immutable".into(),
            sensitivity: crate::state::SensitivityPatch::Inherit,
            payload: crate::state::StatePayload::Runtime(crate::state::RuntimeEntry {
                value: serde_json::json!(1),
                merge_mode: crate::state::MergeMode::Conflict,
            }),
            at: At::from_unix_millis(10),
            by: "jarvis".into(),
        })
        .unwrap();
    let bad_rev = crate::state::StateRevision {
        revision_id: crate::ids::RevisionId(crate::ids::seq_iri(900)),
        entry_id: entry.id.clone(),
        parent_revisions: vec![entry.head_revision.clone()],
        scope: crate::state::StateScope::Workspace,
        concern: crate::state::StateConcern::Runtime,
        slug: "renamed".into(),
        sensitive: false,
        ever_sensitive: false,
        payload: crate::state::StatePayload::Runtime(crate::state::RuntimeEntry {
            value: serde_json::json!(2),
            merge_mode: crate::state::MergeMode::Conflict,
        }),
        at: At::from_unix_millis(11),
        by: "jarvis".into(),
    };
    let err = s
        .import_state_revisions(&[bad_rev], At::from_unix_millis(12))
        .unwrap_err();
    assert!(matches!(err, StoreError::Tampered { .. }));
}

fn fast_forward_and_already_ahead_revision_imports_converge<S: StateStore>(s: &S) {
    let v1 = s
        .upsert_state(crate::state::UpsertStateArgs {
            scope: crate::state::StateScope::Workspace,
            slug: "ff".into(),
            sensitivity: crate::state::SensitivityPatch::Inherit,
            payload: crate::state::StatePayload::Runtime(crate::state::RuntimeEntry {
                value: serde_json::json!(1),
                merge_mode: crate::state::MergeMode::Conflict,
            }),
            at: At::from_unix_millis(10),
            by: "jarvis".into(),
        })
        .unwrap();
    let r2_id = crate::ids::RevisionId(crate::ids::seq_iri(901));
    let r2 = crate::state::StateRevision {
        revision_id: r2_id.clone(),
        entry_id: v1.id.clone(),
        parent_revisions: vec![v1.head_revision.clone()],
        scope: v1.scope.clone(),
        concern: v1.concern,
        slug: v1.slug.clone(),
        sensitive: false,
        ever_sensitive: false,
        payload: crate::state::StatePayload::Runtime(crate::state::RuntimeEntry {
            value: serde_json::json!(2),
            merge_mode: crate::state::MergeMode::Conflict,
        }),
        at: At::from_unix_millis(20),
        by: "ferris".into(),
    };
    // Remote is descendant of local -> fast-forward.
    s.import_state_revisions(std::slice::from_ref(&r2), At::from_unix_millis(21))
        .unwrap();
    let after_ff = s.get_state(&v1.id).unwrap().unwrap();
    assert_eq!(after_ff.head_revision, r2_id);
    assert!(s.list_conflicts().unwrap().is_empty());

    // Re-importing the ancestor revision when local is already ahead is a no-op.
    let r1 = s
        .state_revisions(&v1.id)
        .unwrap()
        .into_iter()
        .find(|r| r.revision_id == v1.head_revision)
        .unwrap();
    s.import_state_revisions(&[r1], At::from_unix_millis(22))
        .unwrap();
    assert_eq!(s.get_state(&v1.id).unwrap().unwrap().head_revision, r2_id);
}

fn true_divergence_creates_conflict_blocks_writes_and_resolves_cleanly<S: StateStore>(s: &S) {
    let base = s
        .upsert_state(crate::state::UpsertStateArgs {
            scope: crate::state::StateScope::Workspace,
            slug: "handoff".into(),
            sensitivity: crate::state::SensitivityPatch::Inherit,
            payload: crate::state::StatePayload::Handoff(crate::state::HandoffEntry {
                summary: "base".into(),
                shipped: vec![],
                in_flight: vec![],
                blockers: vec![],
                next_steps: vec![],
                notes: None,
            }),
            at: At::from_unix_millis(10),
            by: "jarvis".into(),
        })
        .unwrap();
    let local = s
        .upsert_state(crate::state::UpsertStateArgs {
            scope: crate::state::StateScope::Workspace,
            slug: "handoff".into(),
            sensitivity: crate::state::SensitivityPatch::Inherit,
            payload: crate::state::StatePayload::Handoff(crate::state::HandoffEntry {
                summary: "local".into(),
                shipped: vec!["a".into()],
                in_flight: vec![],
                blockers: vec![],
                next_steps: vec![],
                notes: None,
            }),
            at: At::from_unix_millis(20),
            by: "jarvis".into(),
        })
        .unwrap();
    let remote_rev_id = crate::ids::RevisionId(crate::ids::seq_iri(902));
    let remote_rev = crate::state::StateRevision {
        revision_id: remote_rev_id.clone(),
        entry_id: base.id.clone(),
        parent_revisions: vec![base.head_revision.clone()],
        scope: base.scope.clone(),
        concern: base.concern,
        slug: base.slug.clone(),
        sensitive: false,
        ever_sensitive: false,
        payload: crate::state::StatePayload::Handoff(crate::state::HandoffEntry {
            summary: "remote".into(),
            shipped: vec!["b".into()],
            in_flight: vec![],
            blockers: vec![],
            next_steps: vec![],
            notes: None,
        }),
        at: At::from_unix_millis(25),
        by: "ferris".into(),
    };
    s.import_state_revisions(&[remote_rev], At::from_unix_millis(30))
        .unwrap();

    let conflicts = s.list_conflicts().unwrap();
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].entry_id, base.id);
    assert_eq!(conflicts[0].local_head, local.head_revision);
    assert_eq!(conflicts[0].remote_head, remote_rev_id);

    // Regular writes are blocked while conflicted.
    let blocked = s
        .upsert_state(crate::state::UpsertStateArgs {
            scope: crate::state::StateScope::Workspace,
            slug: "handoff".into(),
            sensitivity: crate::state::SensitivityPatch::Inherit,
            payload: crate::state::StatePayload::Handoff(crate::state::HandoffEntry {
                summary: "blocked".into(),
                shipped: vec![],
                in_flight: vec![],
                blockers: vec![],
                next_steps: vec![],
                notes: None,
            }),
            at: At::from_unix_millis(31),
            by: "jarvis".into(),
        })
        .unwrap_err();
    assert!(matches!(blocked, StoreError::StateConflict { .. }));

    // Resolve keeping remote_rev_id produces a 2-parent merge revision.
    let resolved = s
        .resolve_conflict(&base.id, &remote_rev_id, At::from_unix_millis(40), "jarvis")
        .unwrap();
    assert!(s.list_conflicts().unwrap().is_empty());
    let revs = s.state_revisions(&base.id).unwrap();
    let merge_rev = revs
        .iter()
        .find(|r| r.revision_id == resolved.head_revision)
        .unwrap();
    assert_eq!(merge_rev.parent_revisions.len(), 2);
}

fn mismatched_runtime_merge_modes_fail_closed_to_conflict<S: StateStore>(s: &S) {
    let base = s
        .upsert_state(crate::state::UpsertStateArgs {
            scope: crate::state::StateScope::Workspace,
            slug: "mode_mismatch".into(),
            sensitivity: crate::state::SensitivityPatch::Inherit,
            payload: crate::state::StatePayload::Runtime(crate::state::RuntimeEntry {
                value: serde_json::json!([1]),
                merge_mode: crate::state::MergeMode::Append,
            }),
            at: At::from_unix_millis(10),
            by: "jarvis".into(),
        })
        .unwrap();
    let _local = s
        .upsert_state(crate::state::UpsertStateArgs {
            scope: crate::state::StateScope::Workspace,
            slug: "mode_mismatch".into(),
            sensitivity: crate::state::SensitivityPatch::Inherit,
            payload: crate::state::StatePayload::Runtime(crate::state::RuntimeEntry {
                value: serde_json::json!([1, 2]),
                merge_mode: crate::state::MergeMode::Append,
            }),
            at: At::from_unix_millis(20),
            by: "jarvis".into(),
        })
        .unwrap();
    let remote = crate::state::StateRevision {
        revision_id: crate::ids::RevisionId(crate::ids::seq_iri(903)),
        entry_id: base.id.clone(),
        parent_revisions: vec![base.head_revision.clone()],
        scope: base.scope.clone(),
        concern: base.concern,
        slug: base.slug.clone(),
        sensitive: false,
        ever_sensitive: false,
        payload: crate::state::StatePayload::Runtime(crate::state::RuntimeEntry {
            value: serde_json::json!([1, 3]),
            merge_mode: crate::state::MergeMode::LastWriter,
        }),
        at: At::from_unix_millis(25),
        by: "ferris".into(),
    };
    s.import_state_revisions(&[remote], At::from_unix_millis(30))
        .unwrap();
    assert_eq!(s.list_conflicts().unwrap().len(), 1);
}

fn runtime_append_and_last_writer_auto_merge_without_conflict<S: StateStore>(s: &S) {
    // 1. Append auto-merge.
    let base = s
        .upsert_state(crate::state::UpsertStateArgs {
            scope: crate::state::StateScope::Workspace,
            slug: "log".into(),
            sensitivity: crate::state::SensitivityPatch::Inherit,
            payload: crate::state::StatePayload::Runtime(crate::state::RuntimeEntry {
                value: serde_json::json!(["a"]),
                merge_mode: crate::state::MergeMode::Append,
            }),
            at: At::from_unix_millis(10),
            by: "jarvis".into(),
        })
        .unwrap();
    let _local = s
        .upsert_state(crate::state::UpsertStateArgs {
            scope: crate::state::StateScope::Workspace,
            slug: "log".into(),
            sensitivity: crate::state::SensitivityPatch::Inherit,
            payload: crate::state::StatePayload::Runtime(crate::state::RuntimeEntry {
                value: serde_json::json!(["a", "b"]),
                merge_mode: crate::state::MergeMode::Append,
            }),
            at: At::from_unix_millis(20),
            by: "jarvis".into(),
        })
        .unwrap();
    let remote = crate::state::StateRevision {
        revision_id: crate::ids::RevisionId(crate::ids::seq_iri(904)),
        entry_id: base.id.clone(),
        parent_revisions: vec![base.head_revision.clone()],
        scope: base.scope.clone(),
        concern: base.concern,
        slug: base.slug.clone(),
        sensitive: false,
        ever_sensitive: false,
        payload: crate::state::StatePayload::Runtime(crate::state::RuntimeEntry {
            value: serde_json::json!(["a", "c"]),
            merge_mode: crate::state::MergeMode::Append,
        }),
        at: At::from_unix_millis(25),
        by: "ferris".into(),
    };
    s.import_state_revisions(&[remote], At::from_unix_millis(30))
        .unwrap();
    assert!(s.list_conflicts().unwrap().is_empty());
    let merged = s.get_state(&base.id).unwrap().unwrap();
    assert_eq!(merged.by, "fl");
    match merged.payload {
        crate::state::StatePayload::Runtime(rt) => {
            assert_eq!(rt.value, serde_json::json!(["a", "b", "c"]));
        }
        other => panic!("expected Runtime, got {other:?}"),
    }

    // 2. LastWriter auto-merge.
    let lw_base = s
        .upsert_state(crate::state::UpsertStateArgs {
            scope: crate::state::StateScope::Workspace,
            slug: "cursor".into(),
            sensitivity: crate::state::SensitivityPatch::Inherit,
            payload: crate::state::StatePayload::Runtime(crate::state::RuntimeEntry {
                value: serde_json::json!(1),
                merge_mode: crate::state::MergeMode::LastWriter,
            }),
            at: At::from_unix_millis(10),
            by: "jarvis".into(),
        })
        .unwrap();
    let _lw_local = s
        .upsert_state(crate::state::UpsertStateArgs {
            scope: crate::state::StateScope::Workspace,
            slug: "cursor".into(),
            sensitivity: crate::state::SensitivityPatch::Inherit,
            payload: crate::state::StatePayload::Runtime(crate::state::RuntimeEntry {
                value: serde_json::json!(2),
                merge_mode: crate::state::MergeMode::LastWriter,
            }),
            at: At::from_unix_millis(20),
            by: "jarvis".into(),
        })
        .unwrap();
    let lw_remote = crate::state::StateRevision {
        revision_id: crate::ids::RevisionId(crate::ids::seq_iri(905)),
        entry_id: lw_base.id.clone(),
        parent_revisions: vec![lw_base.head_revision.clone()],
        scope: lw_base.scope.clone(),
        concern: lw_base.concern,
        slug: lw_base.slug.clone(),
        sensitive: false,
        ever_sensitive: false,
        payload: crate::state::StatePayload::Runtime(crate::state::RuntimeEntry {
            value: serde_json::json!(3),
            merge_mode: crate::state::MergeMode::LastWriter,
        }),
        at: At::from_unix_millis(25),
        by: "ferris".into(),
    };
    s.import_state_revisions(&[lw_remote], At::from_unix_millis(30))
        .unwrap();
    assert!(s.list_conflicts().unwrap().is_empty());
    let lw_merged = s.get_state(&lw_base.id).unwrap().unwrap();
    assert_eq!(lw_merged.by, "fl");
    match lw_merged.payload {
        crate::state::StatePayload::Runtime(rt) => {
            assert_eq!(rt.value, serde_json::json!(3));
        }
        other => panic!("expected Runtime, got {other:?}"),
    }
}

fn offline_same_key_collision_aliases_unpublished_local_id_to_remote<S: StateStore + Handles>(
    s: &S,
) {
    let local = s
        .upsert_state(crate::state::UpsertStateArgs {
            scope: crate::state::StateScope::Workspace,
            slug: "shared_slug".into(),
            sensitivity: crate::state::SensitivityPatch::Inherit,
            payload: crate::state::StatePayload::Runtime(crate::state::RuntimeEntry {
                value: serde_json::json!({"side": "local"}),
                merge_mode: crate::state::MergeMode::LastWriter,
            }),
            at: At::from_unix_millis(10),
            by: "jarvis".into(),
        })
        .unwrap();
    let local_handle = s.handle_of(Kind::State, local.id.iri()).unwrap().unwrap();

    let remote_id = crate::ids::StateId(crate::ids::seq_iri(950));
    let remote_rev = crate::state::StateRevision {
        revision_id: crate::ids::RevisionId(crate::ids::seq_iri(951)),
        entry_id: remote_id.clone(),
        parent_revisions: vec![],
        scope: crate::state::StateScope::Workspace,
        concern: crate::state::StateConcern::Runtime,
        slug: "shared_slug".into(),
        sensitive: false,
        ever_sensitive: false,
        payload: crate::state::StatePayload::Runtime(crate::state::RuntimeEntry {
            value: serde_json::json!({"side": "remote"}),
            merge_mode: crate::state::MergeMode::LastWriter,
        }),
        at: At::from_unix_millis(20),
        by: "ferris".into(),
    };
    s.import_state_revisions(std::slice::from_ref(&remote_rev), At::from_unix_millis(25))
        .unwrap();

    // `local.id` now resolves via `aliases` to `remote_id`, and numeric handle is preserved.
    let by_old_id = s.get_state(&local.id).unwrap().unwrap();
    assert_eq!(by_old_id.id, remote_id);
    assert_eq!(
        s.resolve_handle(Kind::State, local_handle).unwrap(),
        Some(remote_id.0.clone())
    );

    let mut through_alias = remote_rev;
    through_alias.parent_revisions = vec![through_alias.revision_id.clone()];
    through_alias.revision_id = crate::ids::RevisionId(seq_iri(952));
    through_alias.entry_id = local.id.clone();
    through_alias.at = At::from_unix_millis(30);
    let revisions = std::slice::from_ref(&through_alias);
    s.import_state_revisions(revisions, At::from_unix_millis(35))
        .unwrap();
    let log = s.state_revisions_after(0).unwrap();
    s.import_state_revisions(revisions, At::from_unix_millis(40))
        .unwrap();
    assert_eq!(s.state_revisions_after(0).unwrap(), log);
    assert_eq!(s.get_state(&local.id).unwrap().unwrap().id, remote_id);
    assert_eq!(s.get_state(&remote_id).unwrap().unwrap().id, remote_id);
    assert_eq!(
        s.resolve_handle(Kind::State, local_handle).unwrap(),
        Some(remote_id.0)
    );
}

fn state_revision_import_preserves_occupied_ids<
    S: StateStore + AgentRegistry + Catalog + Handles,
>(
    s: &S,
) {
    use crate::agent::{AgentRole, RegisterAgentArgs, RegistryEventKind};
    use crate::authority::{
        DIRECTOR_SETTING_SLUG, DirectorSetting, read_director_setting, write_director_setting,
    };
    use crate::ids::{AgentId, RevisionId, StateId};
    use crate::state::{
        MergeMode, RuntimeEntry, SensitivityPatch, StateConcern, StatePayload, StateScope,
        UpsertStateArgs,
    };

    let at = At::from_unix_millis(10);
    let local = s
        .upsert_state(UpsertStateArgs {
            scope: StateScope::Workspace,
            slug: "ordinary".into(),
            sensitivity: SensitivityPatch::Inherit,
            payload: StatePayload::Runtime(RuntimeEntry {
                value: serde_json::json!(1),
                merge_mode: MergeMode::LastWriter,
            }),
            at: at.clone(),
            by: "member".into(),
        })
        .unwrap();
    let setting = write_director_setting(
        s,
        &DirectorSetting {
            workspace_node: Some("workspace".into()),
            ..Default::default()
        },
        at.clone(),
        "owner",
    )
    .unwrap();
    let original_setting = s
        .get_state_by_key(
            &StateScope::Workspace,
            StateConcern::Runtime,
            DIRECTOR_SETTING_SLUG,
        )
        .unwrap()
        .unwrap();
    let mut setting_revision = s.state_revisions(&original_setting.id).unwrap().remove(0);
    setting_revision.parent_revisions = vec![setting_revision.revision_id.clone()];
    setting_revision.revision_id = RevisionId(seq_iri(2_100));
    setting_revision.entry_id = StateId(seq_iri(2_101));
    s.import_state_revisions(&[setting_revision], at.clone())
        .unwrap();
    let protected = s.get_state(&original_setting.id).unwrap().unwrap();
    assert_ne!(original_setting.id, protected.id);

    let original_director = s
        .register_agent(RegisterAgentArgs {
            display_name: "Director".into(),
            email: None,
            project: "workspace".into(),
            role: AgentRole::Director,
            extra_areas: vec![],
            create_area: true,
            replace: false,
            at: at.clone(),
            by: "owner".into(),
        })
        .unwrap();
    let mut director = original_director.clone();
    director.id = AgentId(seq_iri(2_102));
    s.import_registry_events(&[registry_event(
        1,
        RegistryEventKind::AgentUpsert(director.clone()),
    )])
    .unwrap();

    let revision = s.state_revisions(&local.id).unwrap().remove(0);
    let state_log = s.state_revisions_after(0).unwrap();
    let registry_log = s.registry_events_after(0).unwrap();
    let handles = [
        (Kind::State, local.id.iri(), local.id.iri()),
        (Kind::State, original_setting.id.iri(), protected.id.iri()),
        (Kind::State, protected.id.iri(), protected.id.iri()),
        (Kind::Agent, original_director.id.iri(), director.id.iri()),
        (Kind::Agent, director.id.iri(), director.id.iri()),
    ]
    .map(|(kind, id, canonical)| {
        (
            kind,
            id,
            canonical,
            s.handle_of(kind, canonical).unwrap().unwrap(),
        )
    });

    for (kind, id, canonical, _) in &handles[1..] {
        let mut incoming = revision.clone();
        incoming.revision_id = RevisionId(seq_iri(2_103));
        incoming.entry_id = StateId((*id).clone());
        let result = s.import_state_revisions(&[incoming], at.clone());
        match kind {
            Kind::State => {
                assert!(matches!(result, Err(StoreError::Tampered { id, .. }) if &id == *canonical))
            }
            Kind::Agent => assert!(matches!(
                result,
                Err(StoreError::WrongKind {
                    expected: Kind::State,
                    found: Kind::Agent,
                    ..
                })
            )),
            _ => unreachable!(),
        }

        assert_eq!(s.state_revisions_after(0).unwrap(), state_log);
        assert_eq!(s.registry_events_after(0).unwrap(), registry_log);
        assert!(s.list_conflicts().unwrap().is_empty());
        assert_eq!(s.get_state(&local.id).unwrap(), Some(local.clone()));
        assert_eq!(
            s.get_state_by_key(&local.scope, local.concern, &local.slug)
                .unwrap(),
            Some(local.clone())
        );
        assert_eq!(
            s.get_state(&original_setting.id).unwrap(),
            Some(protected.clone())
        );
        assert_eq!(s.get_state(&protected.id).unwrap(), Some(protected.clone()));
        assert_eq!(read_director_setting(s).unwrap(), setting);
        assert_eq!(s.agent_by_name("director").unwrap(), Some(director.clone()));
        for (kind, id, canonical, handle) in &handles {
            assert_eq!(s.kind_of(id).unwrap(), *kind);
            assert_eq!(s.handle_of(*kind, canonical).unwrap(), Some(*handle));
            assert_eq!(
                s.resolve_handle(*kind, *handle).unwrap().as_ref(),
                Some(*canonical)
            );
        }
    }
}

/// Exercise a stale key from a store written before collision sources were checked.
pub fn state_revision_import_rejects_stale_collision_source<S: StateStore + Catalog + Handles>(
    store: &S,
    point_key_to: impl Fn(
        &crate::state::StateScope,
        crate::state::StateConcern,
        &str,
        &crate::ids::StateId,
    ),
) {
    use crate::authority::{
        DIRECTOR_SETTING_SLUG, DirectorSetting, read_director_setting, write_director_setting,
    };
    use crate::ids::{RevisionId, StateId};
    use crate::state::{StateConcern, StateScope};

    let at = At::from_unix_millis(10);
    let setting = write_director_setting(
        store,
        &DirectorSetting {
            workspace_node: Some("workspace".into()),
            ..Default::default()
        },
        at.clone(),
        "owner",
    )
    .unwrap();
    let original = store
        .get_state_by_key(
            &StateScope::Workspace,
            StateConcern::Runtime,
            DIRECTOR_SETTING_SLUG,
        )
        .unwrap()
        .unwrap();

    // A valid offline import gives the protected entry a canonical ID and an old alias.
    let mut revision = store.state_revisions(&original.id).unwrap().remove(0);
    revision.parent_revisions = vec![revision.revision_id.clone()];
    revision.revision_id = RevisionId(seq_iri(2_200));
    revision.entry_id = StateId(seq_iri(2_201));
    store
        .import_state_revisions(std::slice::from_ref(&revision), at.clone())
        .unwrap();
    let protected = store.get_state(&original.id).unwrap().unwrap();
    assert_ne!(protected.id, original.id);
    let handle = store
        .handle_of(Kind::State, protected.id.iri())
        .unwrap()
        .unwrap();
    let log = store.state_revisions_after(0).unwrap();

    revision.parent_revisions = vec![revision.revision_id.clone()];
    revision.revision_id = RevisionId(seq_iri(2_202));
    revision.entry_id = StateId(seq_iri(2_203));
    revision.slug = "ordinary".into();

    for indexed_id in [&protected.id, &original.id] {
        point_key_to(
            &revision.scope,
            revision.concern,
            &revision.slug,
            indexed_id,
        );
        assert!(matches!(
            store.import_state_revisions(std::slice::from_ref(&revision), at.clone()),
            Err(StoreError::Tampered { id, .. }) if id == *indexed_id.iri()
        ));
        assert_eq!(
            store.get_state(&original.id).unwrap(),
            Some(protected.clone())
        );
        assert_eq!(
            store.get_state(&protected.id).unwrap(),
            Some(protected.clone())
        );
        assert_eq!(read_director_setting(store).unwrap(), setting);
        assert_eq!(store.state_revisions_after(0).unwrap(), log);
        assert_eq!(
            store.resolve_handle(Kind::State, handle).unwrap().as_ref(),
            Some(protected.id.iri())
        );
        assert!(matches!(
            store.kind_of(revision.entry_id.iri()),
            Err(StoreError::NotOwned { .. })
        ));
    }
}

fn direct_and_unregistered_persona_addressing_round_trips_across_registration<
    S: MessageStore + AgentRegistry + Catalog + Handles,
>(
    s: &S,
) {
    use crate::ferrowire::{
        DeliveryStatus, MessageKind, MessageUrgency, SendWireArgs, WireAddress, WireFilter,
        fallback_agent_iri,
    };

    // 1. Send to an unregistered persona "ferris" -> uses fallback urn:fl:agent:ferris.
    let (msg1, rcpts1) = s
        .send_wire(SendWireArgs {
            id: None,
            sender_id: None,
            sender_name: "jarvis".into(),
            sender_host: Some("ai-lab-0".into()),
            to: WireAddress::AgentName("ferris".into()),
            kind: MessageKind::Mail,
            urgency: MessageUrgency::Normal,
            durable: false,
            subject: "Welcome".into(),
            body: "Cold roster mail".into(),
            reply_to: None,
            thread_id: None,
            deadline_at: None,
            at: At::from_unix_millis(10),
        })
        .unwrap();
    assert_eq!(s.kind_of(msg1.id.iri()).unwrap(), Kind::Message);
    assert_eq!(s.handle_of(Kind::Message, msg1.id.iri()).unwrap(), None);
    assert_eq!(rcpts1.len(), 1);
    assert_eq!(rcpts1[0].recipient_id, fallback_agent_iri("ferris"));
    assert_eq!(rcpts1[0].recipient_name, "ferris");

    // 2. Register Ferris in the AgentRegistry.
    let ferris = s
        .register_agent(crate::agent::RegisterAgentArgs {
            display_name: "Ferris".into(),
            email: None,
            project: "ferroloop".into(),
            role: crate::agent::AgentRole::Lead,
            extra_areas: vec![],
            create_area: true,
            replace: false,
            at: At::from_unix_millis(15),
            by: "owner".into(),
        })
        .unwrap();

    // 3. Send a second message to Ferris now that Ferris is registered.
    let (msg2, rcpts2) = s
        .send_wire(SendWireArgs {
            id: None,
            sender_id: None,
            sender_name: "jarvis".into(),
            sender_host: None,
            to: WireAddress::AgentName("ferris".into()),
            kind: MessageKind::Mail,
            urgency: MessageUrgency::Urgent,
            durable: false,
            subject: "Registered mail".into(),
            body: "Warm roster mail".into(),
            reply_to: None,
            thread_id: None,
            deadline_at: None,
            at: At::from_unix_millis(20),
        })
        .unwrap();
    assert_eq!(rcpts2[0].recipient_id, ferris.id.0);

    // 4. Querying inbox by name ("Ferris") or by AgentId URN returns BOTH messages.
    let by_name = s
        .list_wire_inbox(&WireFilter {
            recipient: Some("Ferris".into()),
            unread_only: true,
            ..WireFilter::default()
        })
        .unwrap();
    assert_eq!(by_name.len(), 2);
    assert_eq!(by_name[0].message.id, msg1.id);
    assert_eq!(by_name[1].message.id, msg2.id);

    let by_id = s
        .list_wire_inbox(&WireFilter {
            recipient: Some(ferris.id.to_string()),
            unread_only: true,
            ..WireFilter::default()
        })
        .unwrap();
    assert_eq!(by_id.len(), 2);

    // 5. Acking msg1 by Ferris's AgentId URN transitions the pre-registration receipt.
    let acked = s
        .update_wire_receipt(
            &msg1.id,
            ferris.id.as_str(),
            DeliveryStatus::Acked,
            false,
            At::from_unix_millis(25),
        )
        .unwrap()
        .unwrap();
    assert_eq!(acked.status, DeliveryStatus::Acked);
    assert_eq!(acked.acked_at, Some(At::from_unix_millis(25)));
}

fn group_selectors_expand_active_agents_and_exclude_sender<
    S: MessageStore + AgentRegistry + Catalog + Handles,
>(
    s: &S,
) {
    use crate::ferrowire::{MessageKind, MessageUrgency, SendWireArgs, WireAddress};

    let jarvis = s
        .register_agent(crate::agent::RegisterAgentArgs {
            display_name: "Jarvis".into(),
            email: None,
            project: "ai-lab-amd".into(),
            role: crate::agent::AgentRole::LabManager,
            extra_areas: vec!["ferroloop".into()],
            create_area: true,
            replace: false,
            at: At::from_unix_millis(10),
            by: "owner".into(),
        })
        .unwrap();
    let ferris = s
        .register_agent(crate::agent::RegisterAgentArgs {
            display_name: "Ferris".into(),
            email: None,
            project: "ferroloop".into(),
            role: crate::agent::AgentRole::Lead,
            extra_areas: vec![],
            create_area: true,
            replace: false,
            at: At::from_unix_millis(11),
            by: "owner".into(),
        })
        .unwrap();
    let cogs = s
        .register_agent(crate::agent::RegisterAgentArgs {
            display_name: "Cogs".into(),
            email: None,
            project: "ferroloop".into(),
            role: crate::agent::AgentRole::Assistant,
            extra_areas: vec![],
            create_area: false,
            replace: false,
            at: At::from_unix_millis(12),
            by: "ferris".into(),
        })
        .unwrap();
    let retired = s
        .register_agent(crate::agent::RegisterAgentArgs {
            display_name: "OldBot".into(),
            email: None,
            project: "ferroloop".into(),
            role: crate::agent::AgentRole::Assistant,
            extra_areas: vec![],
            create_area: false,
            replace: false,
            at: At::from_unix_millis(13),
            by: "ferris".into(),
        })
        .unwrap();
    s.retire_agent(&retired.id, At::from_unix_millis(14), "ferris")
        .unwrap();

    // @all from ferris -> jarvis and cogs (excludes sender ferris and retired oldbot).
    let (_, all_rcpts) = s
        .send_wire(SendWireArgs {
            id: None,
            sender_id: Some(ferris.id.clone()),
            sender_name: "ferris".into(),
            sender_host: None,
            to: WireAddress::All,
            kind: MessageKind::Mail,
            urgency: MessageUrgency::Normal,
            durable: false,
            subject: "Broadcast".into(),
            body: "Hello all".into(),
            reply_to: None,
            thread_id: None,
            deadline_at: None,
            at: At::from_unix_millis(20),
        })
        .unwrap();
    let names: Vec<_> = all_rcpts
        .iter()
        .map(|r| r.recipient_name.as_str())
        .collect();
    assert_eq!(names, vec!["cogs", "jarvis"]);

    // @area:ferroloop from jarvis -> cogs and ferris.
    let (_, area_rcpts) = s
        .send_wire(SendWireArgs {
            id: None,
            sender_id: Some(jarvis.id.clone()),
            sender_name: "jarvis".into(),
            sender_host: None,
            to: WireAddress::Area("ferroloop".into()),
            kind: MessageKind::Mail,
            urgency: MessageUrgency::Normal,
            durable: false,
            subject: "Area".into(),
            body: "FerroLoop team".into(),
            reply_to: None,
            thread_id: None,
            deadline_at: None,
            at: At::from_unix_millis(21),
        })
        .unwrap();
    let area_names: Vec<_> = area_rcpts
        .iter()
        .map(|r| r.recipient_name.as_str())
        .collect();
    assert_eq!(area_names, vec!["cogs", "ferris"]);

    // @area:ferroloop/lead from cogs -> ferris only.
    let (_, role_rcpts) = s
        .send_wire(SendWireArgs {
            id: None,
            sender_id: Some(cogs.id),
            sender_name: "cogs".into(),
            sender_host: None,
            to: WireAddress::AreaRole {
                area: "ferroloop".into(),
                role: crate::agent::AgentRole::Lead,
            },
            kind: MessageKind::Mail,
            urgency: MessageUrgency::Normal,
            durable: false,
            subject: "Lead only".into(),
            body: "PR ready".into(),
            reply_to: None,
            thread_id: None,
            deadline_at: None,
            at: At::from_unix_millis(22),
        })
        .unwrap();
    assert_eq!(role_rcpts.len(), 1);
    assert_eq!(role_rcpts[0].recipient_name, "ferris");
}

fn council_and_virtual_group_selectors_reach_their_members<
    S: MessageStore + AgentRegistry + Catalog + Handles,
>(
    s: &S,
) {
    use crate::agent::{AgentRole, AreaRecord, RegisterAgentArgs};
    use crate::ferrowire::{MessageKind, MessageUrgency, SendWireArgs, WireAddress};

    let at = |n| At::from_unix_millis(n);
    let area = |key: &str, path: Option<&str>| AreaRecord {
        area_key: key.into(),
        name: key.into(),
        path: path.map(str::to_string),
        parent: None,
        purpose: "p".into(),
        updated_at: at(1),
        by: "owner".into(),
    };
    s.upsert_area(area("ops", None)).unwrap();
    s.upsert_area(area("council", None)).unwrap();
    s.upsert_area(area("ferroloop", Some("/work/ferroloop")))
        .unwrap();
    let register = |name: &str, project: &str, role: AgentRole, extra: &[&str], n: u64| {
        s.register_agent(RegisterAgentArgs {
            display_name: name.into(),
            email: None,
            project: project.into(),
            role,
            extra_areas: extra.iter().map(|e| e.to_string()).collect(),
            create_area: false,
            replace: false,
            at: at(n),
            by: "owner".into(),
        })
        .unwrap()
    };
    register("Ada", "ops", AgentRole::Lead, &[], 10);
    register("Bea", "ferroloop", AgentRole::Tester, &["ops"], 11);
    register("Cy", "council", AgentRole::Journalist, &[], 12);
    register("Di", "ferroloop", AgentRole::Strategist, &[], 13);
    register("Ed", "ferroloop", AgentRole::Lead, &[], 14);
    let send = |to: &str, n: u64| {
        s.send_wire(SendWireArgs {
            id: None,
            sender_id: None,
            sender_name: "owner".into(),
            sender_host: None,
            to: WireAddress::parse(to).unwrap(),
            kind: MessageKind::Mail,
            urgency: MessageUrgency::Normal,
            durable: false,
            subject: "S".into(),
            body: "B".into(),
            reply_to: None,
            thread_id: None,
            deadline_at: None,
            at: at(n),
        })
    };
    let names = |r: Vec<crate::ferrowire::DeliveryReceipt>| -> Vec<String> {
        r.into_iter().map(|r| r.recipient_name).collect()
    };
    assert_eq!(names(send("@ops", 20).unwrap().1), ["ada", "bea"]);
    assert_eq!(names(send("@council", 21).unwrap().1), ["cy", "di"]);
    // `@council` is the union with the strategists even though `council` is a group too.
    assert_eq!(names(send("@role:strategist", 22).unwrap().1), ["di"]);
    // A real project's key and an unknown key are refused, and nothing is delivered.
    for bad in ["@ferroloop", "@nowhere"] {
        match send(bad, 23) {
            Err(StoreError::InvalidState(why)) => assert!(why.contains(bad), "{why}"),
            other => panic!("{bad}: expected a refusal, got {other:?}"),
        }
    }
    assert_eq!(
        names(send("@area:ferroloop", 24).unwrap().1),
        ["bea", "di", "ed"]
    );
}

fn tree_import_waits_for_origin_receipts<S: MessageStore + AgentRegistry>(s: &S) {
    use crate::agent::{AgentRole, RegisterAgentArgs};
    use crate::ferrowire::{
        DeliveryReceipt, DeliveryStatus, MessageKind, MessageUrgency, SendWireArgs, WireAddress,
        WireFilter, WireImportRejectReason, WireMessage,
    };
    use crate::ids::{MessageId, seq_iri};

    let at = At::from_unix_millis(10);
    let local = s
        .register_agent(RegisterAgentArgs {
            display_name: "Local".into(),
            email: None,
            project: "ops".into(),
            role: AgentRole::Tester,
            extra_areas: vec![],
            create_area: true,
            replace: false,
            at: at.clone(),
            by: "owner".into(),
        })
        .unwrap();
    let message = WireMessage {
        id: MessageId(seq_iri(901)),
        thread_id: MessageId(seq_iri(901)),
        reply_to: None,
        correlation_id: None,
        sender_id: None,
        sender_name: "owner".into(),
        sender_host: Some("origin".into()),
        to: WireAddress::parse("@tree:ops/tester").unwrap(),
        kind: MessageKind::Mail,
        urgency: MessageUrgency::Normal,
        durable: false,
        subject: "A message from the origin".into(),
        body: "Only the sender's recipients see this".into(),
        created_at: at.clone(),
        deadline_at: None,
    };
    let send = SendWireArgs {
        id: Some(message.id.clone()),
        sender_id: None,
        sender_name: message.sender_name.clone(),
        sender_host: None,
        to: message.to.clone(),
        kind: message.kind,
        urgency: message.urgency,
        durable: message.durable,
        subject: message.subject.clone(),
        body: message.body.clone(),
        reply_to: None,
        thread_id: None,
        deadline_at: None,
        at: at.clone(),
    };
    assert!(s.send_wire(send.clone()).is_err());
    assert!(s.send_wire_awaiting_daemon(send.clone()).is_err());
    assert!(s.send_wire_once_awaiting_daemon(send.clone()).is_err());
    assert!(s.wire_messages_after(0).unwrap().is_empty());
    assert!(s.wire_receipts_after(0).unwrap().is_empty());
    assert!(s.list_wire_awaiting_daemon().unwrap().is_empty());

    let json = serde_json::to_string(&message).unwrap();
    let decoded = serde_json::from_str(&json).unwrap();
    let first = s.import_wire_batch(&[decoded], &[]).unwrap();
    assert!(first.is_clean());
    assert_eq!(first.imported_messages, 1);
    assert_eq!(
        s.get_wire_message(&message.id).unwrap(),
        Some(message.clone())
    );
    assert_eq!(s.wire_messages_after(0).unwrap()[0].1, message);
    assert!(s.list_wire_receipts(&message.id).unwrap().is_empty());
    assert!(s.wire_receipts_after(0).unwrap().is_empty());
    assert!(s.send_wire_once_awaiting_daemon(send).is_err());

    let receipt = DeliveryReceipt {
        message_id: message.id.clone(),
        recipient_id: seq_iri(902),
        recipient_name: "remote".into(),
        status: DeliveryStatus::Pending,
        attempts: 0,
        updated_at: at,
        acked_at: None,
    };
    let mut tampered = message.clone();
    tampered.body = "Changed body".into();
    let conflict = s
        .import_wire_batch(
            &[message.clone(), tampered.clone()],
            std::slice::from_ref(&receipt),
        )
        .unwrap();
    assert_eq!(conflict.imported_receipts, 0);
    assert_eq!(
        conflict.rejected[0].reason,
        WireImportRejectReason::TamperedMessage
    );
    assert_eq!(
        conflict.rejected[1].reason,
        WireImportRejectReason::ConflictingMessage
    );
    assert!(s.list_wire_receipts(&message.id).unwrap().is_empty());
    assert!(s.wire_receipts_after(0).unwrap().is_empty());

    let later = s
        .import_wire_batch(&[], std::slice::from_ref(&receipt))
        .unwrap();
    assert!(later.is_clean());
    assert_eq!(later.imported_receipts, 1);
    let change = &later.tree[&message.id].receipts[&receipt.recipient_id];
    assert_eq!(change.previous, None);
    assert_eq!(change.committed, receipt);
    assert_eq!(
        s.list_wire_receipts(&message.id).unwrap(),
        std::slice::from_ref(&receipt)
    );
    let inbox = |recipient: String| {
        s.list_wire_inbox(&WireFilter {
            recipient: Some(recipient),
            unread_only: true,
            ..Default::default()
        })
        .unwrap()
    };
    assert!(inbox(local.name_key).is_empty());
    assert_eq!(inbox(receipt.recipient_name.clone())[0].receipt, receipt);
    assert_eq!(s.wire_receipts_after(0).unwrap()[0].1, receipt);
    let replay = s
        .import_wire_batch(
            std::slice::from_ref(&message),
            std::slice::from_ref(&receipt),
        )
        .unwrap();
    assert!(replay.is_clean());
    assert_eq!((replay.imported_messages, replay.imported_receipts), (0, 0));
    assert!(replay.tree[&message.id].receipts.is_empty());
    assert!(replay.tree_receipt_appends.is_empty());

    let new_id = MessageId(seq_iri(903));
    let mut new_message = message;
    new_message.id = new_id.clone();
    new_message.thread_id = new_id.clone();
    tampered.id = new_id.clone();
    tampered.thread_id = new_id.clone();
    let mut new_receipt = receipt;
    new_receipt.message_id = new_id.clone();
    let mut delivered = new_receipt.clone();
    delivered.status = DeliveryStatus::Delivered;
    delivered.attempts = 1;
    let conflicting_new = s
        .import_wire_batch(
            &[new_message.clone(), new_message.clone(), tampered],
            std::slice::from_ref(&new_receipt),
        )
        .unwrap();
    assert_eq!(conflicting_new.imported_messages, 1);
    assert_eq!(conflicting_new.imported_receipts, 0);
    let admitted = &conflicting_new.tree[&new_id];
    assert!(admitted.new_message);
    assert_eq!(admitted.message, new_message);
    assert!(admitted.receipts.is_empty());
    assert!(s.list_wire_receipts(&new_id).unwrap().is_empty());
    let resolved = s
        .import_wire_batch(&[], &[new_receipt.clone(), delivered.clone()])
        .unwrap();
    let change = &resolved.tree[&new_id].receipts[&delivered.recipient_id];
    assert_eq!(change.previous, None);
    assert_eq!(change.committed, delivered);
    assert_eq!(
        resolved.tree_receipt_appends,
        [new_receipt, delivered.clone()]
    );
    assert_eq!(
        s.wire_receipts_after(1)
            .unwrap()
            .into_iter()
            .map(|(_, receipt)| receipt)
            .collect::<Vec<_>>(),
        resolved.tree_receipt_appends
    );
    assert_eq!(s.list_wire_receipts(&new_id).unwrap(), [delivered]);
}

fn ask_reply_and_thread_indexing_validate_and_correlate<S: MessageStore>(s: &S) {
    use crate::ferrowire::{MessageKind, MessageUrgency, SendWireArgs, WireAddress};

    // Reply without parent is refused.
    let err = s
        .send_wire(SendWireArgs {
            id: None,
            sender_id: None,
            sender_name: "ferris".into(),
            sender_host: None,
            to: WireAddress::AgentName("jarvis".into()),
            kind: MessageKind::Reply,
            urgency: MessageUrgency::Normal,
            durable: false,
            subject: "Re: orphan".into(),
            body: "No parent".into(),
            reply_to: None,
            thread_id: None,
            deadline_at: None,
            at: At::from_unix_millis(10),
        })
        .unwrap_err();
    assert!(matches!(err, StoreError::InvalidState(_)));

    // Ask forces durable = true and sets thread_id == id.
    let (ask, _) = s
        .send_wire(SendWireArgs {
            id: None,
            sender_id: None,
            sender_name: "ferris".into(),
            sender_host: None,
            to: WireAddress::AgentName("jarvis".into()),
            kind: MessageKind::Ask,
            urgency: MessageUrgency::Urgent,
            durable: false,
            subject: "GPU lease?".into(),
            body: "May we run benchmarks?".into(),
            reply_to: None,
            thread_id: None,
            deadline_at: Some(At::from_unix_millis(60_000)),
            at: At::from_unix_millis(11),
        })
        .unwrap();
    assert!(ask.durable);
    assert_eq!(ask.thread_id, ask.id);

    // Reply inherits thread_id and sets correlation_id = Some(ask.id).
    let (reply, _) = s
        .send_wire(SendWireArgs {
            id: None,
            sender_id: None,
            sender_name: "jarvis".into(),
            sender_host: None,
            to: WireAddress::AgentName("ferris".into()),
            kind: MessageKind::Reply,
            urgency: MessageUrgency::Normal,
            durable: false,
            subject: "Re: GPU lease?".into(),
            body: "Approved".into(),
            reply_to: Some(ask.id.clone()),
            thread_id: None,
            deadline_at: None,
            at: At::from_unix_millis(12),
        })
        .unwrap();
    assert_eq!(reply.thread_id, ask.id);
    assert_eq!(reply.correlation_id, Some(ask.id.clone()));

    let thread = s.list_wire_thread(&ask.thread_id).unwrap();
    assert_eq!(thread, vec![ask.clone(), reply.clone()]);

    let replies = s.list_wire_replies(&ask.id).unwrap();
    assert_eq!(replies, vec![reply]);
}

fn receipt_transitions_and_batch_imports_converge_monotonically<S: MessageStore>(s: &S) {
    use crate::ferrowire::{
        DeliveryReceipt, DeliveryStatus, MessageKind, MessageUrgency, SendWireArgs, WireAddress,
    };

    let (msg, rcpts) = s
        .send_wire(SendWireArgs {
            id: None,
            sender_id: None,
            sender_name: "jarvis".into(),
            sender_host: None,
            to: WireAddress::AgentName("ferris".into()),
            kind: MessageKind::Mail,
            urgency: MessageUrgency::Normal,
            durable: true,
            subject: "Status".into(),
            body: "Check in".into(),
            reply_to: None,
            thread_id: None,
            deadline_at: None,
            at: At::from_unix_millis(10),
        })
        .unwrap();
    let r0 = &rcpts[0];
    assert_eq!(r0.status, DeliveryStatus::Pending);
    assert_eq!(r0.attempts, 0);

    // Failed push increments attempts while staying Pending.
    let r1 = s
        .update_wire_receipt(
            &msg.id,
            "ferris",
            DeliveryStatus::Pending,
            true,
            At::from_unix_millis(15),
        )
        .unwrap()
        .unwrap();
    assert_eq!(r1.status, DeliveryStatus::Pending);
    assert_eq!(r1.attempts, 1);

    // Ack transitions to Acked.
    let r2 = s
        .update_wire_receipt(
            &msg.id,
            "ferris",
            DeliveryStatus::Acked,
            false,
            At::from_unix_millis(20),
        )
        .unwrap()
        .unwrap();
    assert_eq!(r2.status, DeliveryStatus::Acked);
    assert_eq!(r2.acked_at, Some(At::from_unix_millis(20)));

    // Out-of-order Delivered receipt with higher attempts merges without downgrading Acked.
    let late_delivered = DeliveryReceipt {
        message_id: msg.id.clone(),
        recipient_id: r0.recipient_id.clone(),
        recipient_name: "ferris".into(),
        status: DeliveryStatus::Delivered,
        attempts: 4,
        updated_at: At::from_unix_millis(25),
        acked_at: None,
    };
    s.import_wire_batch(&[], &[late_delivered]).unwrap();
    let final_rcpts = s.list_wire_receipts(&msg.id).unwrap();
    assert_eq!(final_rcpts.len(), 1);
    assert_eq!(final_rcpts[0].status, DeliveryStatus::Acked);
    assert_eq!(final_rcpts[0].attempts, 4);
    assert_eq!(final_rcpts[0].updated_at, At::from_unix_millis(25));
    assert_eq!(final_rcpts[0].acked_at, Some(At::from_unix_millis(20)));
}

fn wire_import_deduplicates_and_refuses_tampered_message<S: MessageStore>(s: &S) {
    use crate::ferrowire::{MessageKind, MessageUrgency, SendWireArgs, WireAddress};

    let (msg, rcpts) = s
        .send_wire(SendWireArgs {
            id: None,
            sender_id: None,
            sender_name: "jarvis".into(),
            sender_host: None,
            to: WireAddress::AgentName("ferris".into()),
            kind: MessageKind::Handoff,
            urgency: MessageUrgency::Normal,
            durable: false,
            subject: "Handoff".into(),
            body: "Original body".into(),
            reply_to: None,
            thread_id: None,
            deadline_at: None,
            at: At::from_unix_millis(10),
        })
        .unwrap();
    assert!(msg.durable, "Handoff forces durable = true");

    let msg_log_len = s.wire_messages_after(0).unwrap().len();
    let rcpt_log_len = s.wire_receipts_after(0).unwrap().len();

    // Re-importing identical message and receipt is a no-op.
    s.import_wire_batch(std::slice::from_ref(&msg), &rcpts)
        .unwrap();
    assert_eq!(s.wire_messages_after(0).unwrap().len(), msg_log_len);
    assert_eq!(s.wire_receipts_after(0).unwrap().len(), rcpt_log_len);

    // Tampering with an existing message ID is refused: reported, not stored.
    let mut tampered = msg.clone();
    tampered.body = "Tampered body".into();
    let report = s.import_wire_batch(&[tampered], &[]).unwrap();
    assert_eq!(report.imported_messages, 0);
    assert_eq!(report.rejected.len(), 1);
    assert!(report.rejects_message(&msg.id));
    assert!(matches!(
        report.first_rejection_error(),
        Some(StoreError::WireMessageTampered { .. })
    ));
    assert_eq!(s.get_wire_message(&msg.id).unwrap().unwrap(), msg);
}

/// One bad message in a batch is skipped and reported; the good ones around it are still
/// imported, and nothing skipped is stored.
fn wire_import_skips_each_bad_message_and_keeps_the_good_ones<S: MessageStore>(s: &S) {
    use crate::ferrowire::{
        DeliveryReceipt, DeliveryStatus, MessageKind, MessageUrgency, SendWireArgs, WireAddress,
        WireImportRejectReason,
    };
    use crate::ids::MessageId;

    let (stored, _) = s
        .send_wire(SendWireArgs {
            id: None,
            sender_id: None,
            sender_name: "jarvis".into(),
            sender_host: None,
            to: WireAddress::AgentName("ferris".into()),
            kind: MessageKind::Mail,
            urgency: MessageUrgency::Normal,
            durable: true,
            subject: "Stored".into(),
            body: "Stored body".into(),
            reply_to: None,
            thread_id: None,
            deadline_at: None,
            at: At::from_unix_millis(10),
        })
        .unwrap();
    let with_id = |n: u64| {
        let mut m = stored.clone();
        m.id = MessageId(seq_iri(0x7000 + n));
        m.thread_id = m.id.clone();
        m.subject = format!("Peer message {n}");
        m
    };
    let (good_a, good_b) = (with_id(1), with_id(2));
    let mut invalid = with_id(3);
    invalid.body = "   ".into();
    let mut tampered = stored.clone();
    tampered.body = "Tampered body".into();

    // Good, tampered, invalid, good: both good ones land, the other two are reported.
    let report = s
        .import_wire_batch(
            &[good_a.clone(), tampered, invalid.clone(), good_b.clone()],
            &[],
        )
        .unwrap();
    assert_eq!(report.imported_messages, 2);
    assert_eq!(report.rejected.len(), 2, "{report:?}");
    assert!(!report.is_clean());
    let reasons = |id: &MessageId| {
        report
            .rejected
            .iter()
            .find(|r| &r.message_id == id)
            .map(|r| r.reason)
    };
    assert_eq!(
        reasons(&stored.id),
        Some(WireImportRejectReason::TamperedMessage)
    );
    assert_eq!(
        reasons(&invalid.id),
        Some(WireImportRejectReason::InvalidMessage)
    );
    // The report never carries a message body.
    for r in &report.rejected {
        assert!(!r.detail.contains("Tampered body"), "{r:?}");
    }
    assert_eq!(s.get_wire_message(&good_a.id).unwrap().unwrap(), good_a);
    assert_eq!(s.get_wire_message(&good_b.id).unwrap().unwrap(), good_b);
    assert!(
        s.get_wire_message(&invalid.id).unwrap().is_none(),
        "a message that failed validation is never stored"
    );
    assert_eq!(
        s.get_wire_message(&stored.id).unwrap().unwrap(),
        stored,
        "the stored copy wins over a tampered one"
    );

    // Receipts are judged alone too: one for a message nobody holds is skipped, one for a
    // stored message is merged.
    let receipt_for = |m: &MessageId| DeliveryReceipt {
        message_id: m.clone(),
        recipient_id: seq_iri(0x7100),
        recipient_name: "ferris".into(),
        status: DeliveryStatus::Delivered,
        attempts: 1,
        updated_at: At::from_unix_millis(30),
        acked_at: None,
    };
    let report = s
        .import_wire_batch(&[], &[receipt_for(&invalid.id), receipt_for(&good_a.id)])
        .unwrap();
    assert_eq!(report.imported_receipts, 1, "{report:?}");
    assert_eq!(report.rejected.len(), 1);
    assert!(report.rejected[0].is_receipt);
    assert_eq!(
        report.rejected[0].reason,
        WireImportRejectReason::UnknownMessage
    );
    assert!(
        s.list_wire_receipts(&good_a.id)
            .unwrap()
            .iter()
            .any(|r| r.status == DeliveryStatus::Delivered)
    );

    // An all-good batch, repeated, is clean and imports nothing new.
    let again = s
        .import_wire_batch(&[good_a.clone(), good_b.clone()], &[])
        .unwrap();
    assert!(again.is_clean(), "{again:?}");
    assert_eq!(again.imported_messages, 0);
    let fresh = with_id(4);
    let first = s
        .import_wire_batch(std::slice::from_ref(&fresh), &[])
        .unwrap();
    assert!(first.is_clean());
    assert_eq!(first.imported_messages, 1);
}

/// A message whose id is already taken by an object of another kind is reported as
/// `IdCollision`, nothing is written for it (no message, no inbox receipt), and the messages
/// around it in the batch are still imported.
fn wire_import_reports_an_id_that_belongs_to_another_kind_and_imports_its_neighbours<
    S: MessageStore + AgentRegistry,
>(
    s: &S,
) {
    use crate::ferrowire::{
        MessageKind, MessageUrgency, SendWireArgs, WireAddress, WireFilter, WireImportRejectReason,
    };
    use crate::ids::MessageId;

    let agent = s
        .register_agent(crate::agent::RegisterAgentArgs {
            display_name: "Collider".into(),
            email: None,
            project: "ferroloop".into(),
            role: crate::agent::AgentRole::Lead,
            extra_areas: vec![],
            create_area: true,
            replace: false,
            at: At::from_unix_millis(5),
            by: "owner".into(),
        })
        .unwrap();
    let (template, _) = s
        .send_wire(SendWireArgs {
            id: None,
            sender_id: None,
            sender_name: "jarvis".into(),
            sender_host: None,
            to: WireAddress::AgentName("collider".into()),
            kind: MessageKind::Mail,
            urgency: MessageUrgency::Normal,
            durable: true,
            subject: "Template".into(),
            body: "Template body".into(),
            reply_to: None,
            thread_id: None,
            deadline_at: None,
            at: At::from_unix_millis(10),
        })
        .unwrap();
    let with_id = |id: MessageId, subject: &str| {
        let mut m = template.clone();
        m.thread_id = id.clone();
        m.id = id;
        m.subject = subject.into();
        m
    };
    let before = s.wire_messages_after(0).unwrap().len();
    let colliding = with_id(MessageId(agent.id.iri().clone()), "Colliding");
    let (before_a, after_b) = (
        with_id(MessageId(seq_iri(0x7200)), "Before"),
        with_id(MessageId(seq_iri(0x7201)), "After"),
    );

    let report = s
        .import_wire_batch(&[before_a.clone(), colliding.clone(), after_b.clone()], &[])
        .unwrap();

    assert_eq!(report.imported_messages, 2, "{report:?}");
    assert_eq!(report.rejected.len(), 1, "{report:?}");
    assert!(report.rejects_message(&colliding.id));
    assert_eq!(
        report.rejected[0].reason,
        WireImportRejectReason::IdCollision
    );
    assert!(!report.rejected[0].is_receipt);
    assert!(
        !report.rejected[0].detail.contains("Template body"),
        "{:?}",
        report.rejected[0]
    );
    assert!(s.get_wire_message(&colliding.id).unwrap().is_none());
    // No receipt either (a store may answer an unknown id with an error or an empty list).
    assert!(
        s.list_wire_receipts(&colliding.id)
            .unwrap_or_default()
            .is_empty()
    );
    assert_eq!(s.get_wire_message(&before_a.id).unwrap().unwrap(), before_a);
    assert_eq!(s.get_wire_message(&after_b.id).unwrap().unwrap(), after_b);
    assert_eq!(s.wire_messages_after(0).unwrap().len(), before + 2);
    let inbox = s
        .list_wire_inbox(&WireFilter {
            recipient: Some("collider".into()),
            ..WireFilter::default()
        })
        .unwrap();
    assert!(
        inbox.iter().all(|item| item.message.id != colliding.id),
        "a collided id must not reach the inbox"
    );
}

fn offline_agent_id_collision_alias_preserves_wire_inbox_and_ack<
    S: MessageStore + AgentRegistry + Handles,
>(
    s: &S,
) {
    use crate::ferrowire::{
        DeliveryStatus, MessageKind, MessageUrgency, SendWireArgs, WireAddress, WireFilter,
    };

    let local_ferris = s
        .register_agent(crate::agent::RegisterAgentArgs {
            display_name: "Ferris".into(),
            email: None,
            project: "ferroloop".into(),
            role: crate::agent::AgentRole::Lead,
            extra_areas: vec![],
            create_area: true,
            replace: false,
            at: At::from_unix_millis(10),
            by: "owner".into(),
        })
        .unwrap();

    // Send a message to Ferris while Ferris has `local_ferris.id`.
    let (msg, _) = s
        .send_wire(SendWireArgs {
            id: None,
            sender_id: None,
            sender_name: "jarvis".into(),
            sender_host: None,
            to: WireAddress::AgentName("ferris".into()),
            kind: MessageKind::Mail,
            urgency: MessageUrgency::Normal,
            durable: true,
            subject: "Before alias".into(),
            body: "Sent to local AgentId".into(),
            reply_to: None,
            thread_id: None,
            deadline_at: None,
            at: At::from_unix_millis(12),
        })
        .unwrap();

    // Import a remote RegistryEvent that aliases `local_ferris.id` -> `remote_id`.
    let remote_id = crate::ids::AgentId(crate::ids::seq_iri(999));
    let mut remote_rec = local_ferris.clone();
    remote_rec.id = remote_id.clone();
    let ev = crate::agent::RegistryEvent {
        event_id: crate::ids::seq_iri(998),
        at: At::from_unix_millis(20),
        by: "owner".into(),
        kind: crate::agent::RegistryEventKind::AgentUpsert(remote_rec),
    };
    s.import_registry_events(&[ev]).unwrap();

    // Querying inbox by the new canonical `remote_id` or old `local_ferris.id` or `"ferris"` finds `msg`.
    for query in [remote_id.as_str(), local_ferris.id.as_str(), "ferris"] {
        let inbox = s
            .list_wire_inbox(&WireFilter {
                recipient: Some(query.to_string()),
                unread_only: true,
                ..WireFilter::default()
            })
            .unwrap();
        assert_eq!(inbox.len(), 1, "query {query} should find the message");
        assert_eq!(inbox[0].message.id, msg.id);
    }

    // Acking via the new canonical `remote_id` succeeds.
    let acked = s
        .update_wire_receipt(
            &msg.id,
            remote_id.as_str(),
            DeliveryStatus::Acked,
            false,
            At::from_unix_millis(30),
        )
        .unwrap()
        .unwrap();
    assert_eq!(acked.status, DeliveryStatus::Acked);
}

fn send_wire_once_is_atomic_and_deduplicates_until_retention<S: MessageStore + AgentRegistry>(
    s: &S,
) {
    use crate::ferrowire::{
        DURABLE_WIRE_RETENTION_MS, DeliveryStatus, MessageKind, MessageUrgency, SendWireArgs,
        WireAddress,
    };
    let id = crate::ids::MessageId(crate::ids::seq_iri(987654));
    let args = SendWireArgs {
        id: Some(id.clone()),
        sender_id: None,
        sender_name: "jarvis".into(),
        sender_host: None,
        to: WireAddress::AgentName("ferris".into()),
        kind: MessageKind::Mail,
        urgency: MessageUrgency::Normal,
        durable: true,
        subject: "Prompt".into(),
        body: "Pending".into(),
        reply_to: None,
        thread_id: None,
        deadline_at: None,
        at: At::from_unix_millis(10),
    };
    let (message, receipts) = s
        .send_wire_once_awaiting_daemon(args.clone())
        .unwrap()
        .expect("first insert");
    assert_eq!(message.id, id);
    assert_eq!(receipts.len(), 1);
    assert_eq!(s.list_wire_awaiting_daemon().unwrap().len(), 1);
    assert_eq!(
        s.wire_unattempted_delivery_proofs(&[&id]).unwrap(),
        receipts
    );
    let admissions = s.list_wire_delivery_admissions().unwrap();
    let [admission] = admissions.as_slice() else {
        panic!("fresh send-once must create one direct admission");
    };
    assert!(admission.hosted.as_ref().unwrap().allow_external);
    s.mark_wire_awaiting_daemon(&id, At::from_unix_millis(11))
        .unwrap();
    assert_eq!(s.list_wire_delivery_admissions().unwrap(), admissions);
    s.update_wire_receipt(
        &id,
        "ferris",
        DeliveryStatus::Acked,
        false,
        At::from_unix_millis(11),
    )
    .unwrap()
    .unwrap();
    s.clear_wire_awaiting_daemon(&id).unwrap();
    let before_messages = s.wire_messages_after(0).unwrap();
    let before_receipts = s.wire_receipts_after(0).unwrap();
    assert!(
        s.send_wire_once_awaiting_daemon(args.clone())
            .unwrap()
            .is_none()
    );
    assert_eq!(s.wire_messages_after(0).unwrap(), before_messages);
    assert_eq!(s.wire_receipts_after(0).unwrap(), before_receipts);
    assert_eq!(
        s.list_wire_receipts(&id).unwrap()[0].status,
        DeliveryStatus::Acked
    );
    assert!(s.list_wire_awaiting_daemon().unwrap().is_empty());
    let agent = s
        .register_agent(crate::agent::RegisterAgentArgs {
            display_name: "Other".into(),
            email: None,
            project: "ferroloop".into(),
            role: crate::agent::AgentRole::Assistant,
            extra_areas: vec![],
            create_area: true,
            replace: false,
            at: At::from_unix_millis(12),
            by: "owner".into(),
        })
        .unwrap();
    let mut wrong_kind = args.clone();
    wrong_kind.id = Some(crate::ids::MessageId(agent.id.iri().clone()));
    assert!(matches!(
        s.send_wire_once_awaiting_daemon(wrong_kind),
        Err(crate::store::StoreError::WrongKind { .. })
    ));
    let mut no_id = args.clone();
    no_id.id = None;
    assert!(s.send_wire_once_awaiting_daemon(no_id).is_err());
    assert_eq!(
        s.prune_wire(At::from_unix_millis(10 + DURABLE_WIRE_RETENTION_MS))
            .unwrap(),
        1
    );
    assert!(s.send_wire_once_awaiting_daemon(args).unwrap().is_some());
}

fn mark_existing_wire_message_for_daemon_delivery<S: MessageStore>(s: &S) {
    use crate::ferrowire::{
        DeliveryStatus, MessageKind, MessageUrgency, SendWireArgs, WireAddress,
    };

    let (message, receipts) = s
        .send_wire(SendWireArgs {
            id: None,
            sender_id: None,
            sender_name: "jarvis".into(),
            sender_host: None,
            to: WireAddress::AgentName("ferris".into()),
            kind: MessageKind::Mail,
            urgency: MessageUrgency::Normal,
            durable: true,
            subject: "Pending".into(),
            body: "Awaiting a hosted route".into(),
            reply_to: None,
            thread_id: None,
            deadline_at: None,
            at: At::from_unix_millis(10),
        })
        .unwrap();
    let id = message.id;
    assert_eq!(receipts[0].status, DeliveryStatus::Pending);
    assert_eq!(receipts[0].attempts, 0);
    assert!(s.list_wire_awaiting_daemon().unwrap().is_empty());
    let queued_at = At::from_unix_millis(11);
    s.mark_wire_awaiting_daemon(&id, queued_at.clone()).unwrap();
    s.mark_wire_awaiting_daemon(&id, At::from_unix_millis(12))
        .unwrap();
    assert_eq!(
        s.list_wire_awaiting_daemon().unwrap(),
        vec![(id.clone(), queued_at)]
    );
    assert_eq!(s.list_wire_receipts(&id).unwrap(), receipts);
    s.clear_wire_awaiting_daemon(&id).unwrap();
    assert!(s.list_wire_awaiting_daemon().unwrap().is_empty());
}

fn claim_only_unattempted_direct_wire_with_exact_runtime_and_recipient<
    S: MessageStore + StateStore,
>(
    s: &S,
) {
    use crate::ferrowire::{
        DeliveryStatus, MessageKind, MessageUrgency, SendWireArgs, WireAddress, WireDeliveryClaim,
        WireDeliveryClaimGuard, WireDeliveryRuntime,
    };
    use crate::state::{
        MergeMode, RuntimeEntry, SensitivityPatch, StatePayload, StateScope, UpsertStateArgs,
    };

    let at = At::from_unix_millis(10);
    let direct = |subject: &str| SendWireArgs {
        id: None,
        sender_id: None,
        sender_name: "jarvis".into(),
        sender_host: None,
        to: WireAddress::AgentName("ferris".into()),
        kind: MessageKind::Mail,
        urgency: MessageUrgency::Normal,
        durable: true,
        subject: subject.into(),
        body: "Direct dispatch contract".into(),
        reply_to: None,
        thread_id: None,
        deadline_at: None,
        at: at.clone(),
    };
    let (message, receipts) = s
        .send_wire_recover_hosted(direct("Inline"), at.clone())
        .unwrap();
    let marker = s.list_wire_delivery_admissions().unwrap().remove(0);
    assert_eq!(marker.message_id, message.id);
    assert!(marker.hosted.unwrap().matches(&receipts[0]));
    let mut wrong = receipts[0].clone();
    wrong.recipient_name = "fiona".into();
    assert!(!s.claim_wire_delivery(&wrong).unwrap());

    let mut runtime = WireDeliveryRuntime {
        slug: "current-recipient-binding".into(),
        head_revision: None,
    };
    let state = s
        .upsert_state(UpsertStateArgs {
            scope: StateScope::Workspace,
            slug: runtime.slug.clone(),
            payload: StatePayload::Runtime(RuntimeEntry {
                value: serde_json::json!({"active":true}),
                merge_mode: MergeMode::LastWriter,
            }),
            at: at.clone(),
            sensitivity: SensitivityPatch::Inherit,
            by: "test".into(),
        })
        .unwrap();
    assert_eq!(
        s.claim_wire_delivery_if_runtime(&receipts[0], Some(&runtime))
            .unwrap(),
        WireDeliveryClaim::RuntimeChanged
    );
    assert_eq!(s.list_wire_delivery_admissions().unwrap().len(), 1);
    runtime.head_revision = Some(state.head_revision);
    assert_eq!(
        s.claim_wire_delivery_if_runtime(&receipts[0], Some(&runtime))
            .unwrap(),
        WireDeliveryClaim::Claimed
    );
    assert!(!s.claim_wire_delivery(&receipts[0]).unwrap());

    let source = crate::mem::MemStore::starting_at(10000);
    let (fresh, fresh_receipts) = source.send_wire(direct("Fresh")).unwrap();
    let (terminal, terminal_receipts) = source.send_wire(direct("Terminal")).unwrap();
    let (history, history_receipts) = source.send_wire(direct("Historical")).unwrap();
    let (attempted, attempted_receipts) = source.send_wire(direct("Attempted")).unwrap();
    let (proofless, proofless_receipts) = source.send_wire(direct("Proofless peer")).unwrap();
    let (noncanonical, noncanonical_receipts) = source.send_wire(direct("Mismatched")).unwrap();
    s.import_wire_batch(std::slice::from_ref(&history), &history_receipts)
        .unwrap();
    let mut batch_receipts = [
        fresh_receipts[0].clone(),
        terminal_receipts[0].clone(),
        history_receipts[0].clone(),
        attempted_receipts[0].clone(),
        noncanonical_receipts[0].clone(),
        terminal_receipts[0].clone(),
        proofless_receipts[0].clone(),
    ];
    batch_receipts[3].attempts = 1;
    batch_receipts[4].recipient_id = wrong.message_id.0;
    batch_receipts[5].status = DeliveryStatus::Acked;
    batch_receipts[5].acked_at = Some(at.clone());
    let messages = [
        fresh.clone(),
        terminal,
        history,
        attempted,
        noncanonical,
        proofless,
    ];
    let proved = messages[..5]
        .iter()
        .map(|message| message.id.clone())
        .collect();
    let report = s
        .import_wire_batch_with_delivery(&messages, &batch_receipts, Some(at.clone()), &proved)
        .unwrap();
    assert_eq!(
        report.hosted_delivery.into_iter().collect::<Vec<_>>(),
        vec![fresh.id.clone()]
    );
    assert_eq!(s.list_wire_delivery_admissions().unwrap().len(), 1);
    assert!(s.claim_wire_delivery(&fresh_receipts[0]).unwrap());
    let replay = s
        .import_wire_batch_with_delivery(&messages, &batch_receipts, Some(at.clone()), &proved)
        .unwrap();
    assert!(replay.hosted_delivery.is_empty());
    assert!(s.list_wire_delivery_admissions().unwrap().is_empty());
    let message_ids: Vec<_> = messages.iter().map(|message| &message.id).collect();
    assert_eq!(
        s.wire_peer_inbox_only_messages(&message_ids).unwrap(),
        [1, 3, 4, 5]
            .into_iter()
            .map(|index| messages[index].id.clone())
            .collect()
    );
    let proofless = &proofless_receipts[0];
    s.mark_wire_awaiting_daemon(&proofless.message_id, at.clone())
        .unwrap();
    assert!(s.list_wire_delivery_admissions().unwrap().is_empty());
    assert!(!s.claim_wire_delivery(proofless).unwrap());

    let (legacy, legacy_receipts) = source.send_wire(direct("Legacy peer")).unwrap();
    let report = s
        .import_wire_batch(std::slice::from_ref(&legacy), &legacy_receipts)
        .unwrap();
    assert!(report.new_legacy.contains(&legacy.id));
    let offered = &legacy_receipts[0];
    let claim_legacy = |candidate, runtime, claimed| {
        s.claim_wire_delivery_with_guard(
            candidate,
            Some(runtime),
            WireDeliveryClaimGuard::LegacyPeerExternal { claimed },
        )
        .unwrap()
    };
    let stale_runtime = WireDeliveryRuntime {
        slug: runtime.slug.clone(),
        head_revision: None,
    };
    assert_eq!(
        claim_legacy(offered, &stale_runtime, false),
        WireDeliveryClaim::RuntimeChanged
    );
    let mut changed = offered.clone();
    changed.updated_at = At::from_unix_millis(20);
    assert_eq!(
        claim_legacy(&changed, &runtime, false),
        WireDeliveryClaim::Lost
    );
    assert_eq!(
        claim_legacy(offered, &runtime, true),
        WireDeliveryClaim::Lost
    );
    assert_eq!(
        claim_legacy(offered, &runtime, false),
        WireDeliveryClaim::Claimed
    );
    assert_eq!(
        claim_legacy(offered, &runtime, false),
        WireDeliveryClaim::Lost
    );
    let current = s
        .update_wire_receipt(
            &legacy.id,
            "ferris",
            DeliveryStatus::Pending,
            false,
            changed.updated_at.clone(),
        )
        .unwrap()
        .unwrap();
    assert_eq!(
        claim_legacy(offered, &runtime, true),
        WireDeliveryClaim::Lost
    );
    assert_eq!(
        claim_legacy(&current, &stale_runtime, true),
        WireDeliveryClaim::RuntimeChanged
    );
    assert_eq!(
        claim_legacy(&current, &runtime, true),
        WireDeliveryClaim::Claimed
    );
    assert!(s.list_wire_delivery_admissions().unwrap().is_empty());
    assert!(
        s.wire_unattempted_delivery_proofs(&[&legacy.id])
            .unwrap()
            .is_empty()
    );

    let (pending, pending_receipts) = s
        .send_wire_recover_hosted(direct("Racing receipt"), at.clone())
        .unwrap();
    assert_eq!(
        claim_legacy(&pending_receipts[0], &runtime, false),
        WireDeliveryClaim::Lost
    );
    s.update_wire_receipt(&pending.id, "ferris", DeliveryStatus::Acked, false, at)
        .unwrap();
    assert!(!s.claim_wire_delivery(&pending_receipts[0]).unwrap());
    s.clear_wire_awaiting_daemon(&pending.id).unwrap();
}

fn wire_queue_guard_is_exact_and_survives_receipt_updates<S: MessageStore>(s: &S) {
    use crate::ferrowire::{
        DeliveryStatus, MessageKind, MessageUrgency, SendWireArgs, WireAddress, WireQueueGuardArm,
        WireQueueGuardEvidence, WireQueueGuardQuery,
    };

    let pending = WireQueueGuardQuery::Pending;
    assert!(s.wire_queue_guard_evidence(&pending).unwrap().is_empty());
    let at = At::from_unix_millis(10);
    let (message, mut receipts) = s
        .send_wire_recover_hosted(
            SendWireArgs {
                id: None,
                sender_id: None,
                sender_name: "jarvis".into(),
                sender_host: None,
                to: WireAddress::AgentName("ferris".into()),
                kind: MessageKind::Mail,
                urgency: MessageUrgency::Normal,
                durable: false,
                subject: "Exact queue guard".into(),
                body: "Guard only one receipt".into(),
                reply_to: None,
                thread_id: None,
                deadline_at: None,
                at: at.clone(),
            },
            at,
        )
        .unwrap();
    let receipt = receipts.remove(0);
    let exact = |receipt: &crate::ferrowire::DeliveryReceipt| WireQueueGuardQuery::Exact {
        recipient_id: receipt.recipient_id.clone(),
        message_id: receipt.message_id.clone(),
    };
    assert!(
        s.wire_queue_guard_evidence(&exact(&receipt))
            .unwrap()
            .is_empty()
    );
    let message_ids = [&message.id];
    assert_eq!(
        s.wire_unattempted_delivery_proofs(&message_ids)
            .unwrap()
            .as_slice(),
        std::slice::from_ref(&receipt)
    );
    assert!(!s.wire_queue_guarded(&receipt).unwrap());
    assert_eq!(
        s.arm_wire_queue_guard(&receipt, false).unwrap(),
        WireQueueGuardArm::Inactive
    );
    let mut stale = receipt.clone();
    stale.recipient_name = "other".into();
    assert_eq!(
        s.arm_wire_queue_guard(&stale, true).unwrap(),
        WireQueueGuardArm::ReceiptChanged
    );

    // A peer may add another Inbox row for the same message. Guard only the
    // row the pending native operation actually belongs to.
    let mut other = receipt.clone();
    other.recipient_id = crate::ids::seq_iri(12345);
    assert_eq!(
        s.import_wire_batch(&[], std::slice::from_ref(&other))
            .unwrap()
            .imported_receipts,
        1
    );
    assert_eq!(
        s.arm_wire_queue_guard(&receipt, true).unwrap(),
        WireQueueGuardArm::Armed
    );
    assert_eq!(
        s.arm_wire_queue_guard(&receipt, false).unwrap(),
        WireQueueGuardArm::AlreadyGuarded
    );
    assert!(s.wire_queue_guarded(&receipt).unwrap());
    assert!(!s.wire_queue_guarded(&other).unwrap());
    let mut evidence = s.wire_queue_guard_evidence(&pending).unwrap();
    assert_eq!(evidence.len(), 1);
    let WireQueueGuardEvidence {
        receipt: guarded,
        message_seq,
    } = evidence.remove(0);
    assert_eq!(guarded, receipt);
    assert!(message_seq > 0);
    assert!(
        s.wire_queue_guard_evidence(&exact(&other))
            .unwrap()
            .is_empty()
    );
    assert!(!s.claim_wire_delivery(&receipt).unwrap());
    assert!(
        s.wire_unattempted_delivery_proofs(&message_ids)
            .unwrap()
            .is_empty()
    );
    assert!(!s.clear_wire_queue_guard_after_no_spawn(&stale).unwrap());
    assert!(s.clear_wire_queue_guard_after_no_spawn(&receipt).unwrap());
    assert!(!s.clear_wire_queue_guard_after_no_spawn(&receipt).unwrap());
    assert!(s.wire_queue_guard_evidence(&pending).unwrap().is_empty());
    assert_eq!(
        s.wire_unattempted_delivery_proofs(&message_ids)
            .unwrap()
            .as_slice(),
        std::slice::from_ref(&receipt)
    );

    let attempted = s
        .update_wire_receipt_for_recipient_id(
            &message.id,
            &receipt.recipient_id,
            DeliveryStatus::Pending,
            true,
            At::from_unix_millis(11),
        )
        .unwrap()
        .unwrap();
    assert_eq!(attempted.attempts, 1);
    assert_eq!(attempted.recipient_id, receipt.recipient_id);
    assert!(s.list_wire_receipts(&message.id).unwrap().contains(&other));
    assert_eq!(
        s.arm_wire_queue_guard(&receipt, false).unwrap(),
        WireQueueGuardArm::ReceiptChanged
    );
    assert_eq!(
        s.arm_wire_queue_guard(&attempted, false).unwrap(),
        WireQueueGuardArm::Armed
    );
    assert!(!s.clear_wire_queue_guard_after_no_spawn(&receipt).unwrap());
    let expired = s
        .update_wire_receipt_for_recipient_id(
            &message.id,
            &receipt.recipient_id,
            DeliveryStatus::Expired,
            false,
            At::from_unix_millis(12),
        )
        .unwrap()
        .unwrap();
    assert!(s.wire_queue_guard_evidence(&pending).unwrap().is_empty());
    assert_eq!(
        s.wire_queue_guard_evidence(&exact(&receipt)).unwrap(),
        vec![WireQueueGuardEvidence {
            receipt: expired,
            message_seq,
        }],
    );
    let acknowledged = s
        .update_wire_receipt_for_recipient_id(
            &message.id,
            &receipt.recipient_id,
            DeliveryStatus::Acked,
            false,
            At::from_unix_millis(13),
        )
        .unwrap()
        .unwrap();
    assert!(s.wire_queue_guarded(&acknowledged).unwrap());
    assert_eq!(
        s.wire_queue_guard_evidence(&exact(&receipt)).unwrap(),
        vec![WireQueueGuardEvidence {
            receipt: acknowledged.clone(),
            message_seq,
        }],
    );
    assert!(!s.clear_wire_queue_guard_after_no_spawn(&attempted).unwrap());
    assert_eq!(
        s.arm_wire_queue_guard(&acknowledged, true).unwrap(),
        WireQueueGuardArm::ReceiptChanged
    );

    other.status = DeliveryStatus::Acked;
    other.acked_at = Some(other.updated_at.clone());
    s.import_wire_batch(&[], &[other]).unwrap();
    assert_eq!(s.prune_wire(At::from_unix_millis(14)).unwrap(), 1);
    assert!(!s.wire_queue_guarded(&acknowledged).unwrap());
    assert!(
        s.wire_queue_guard_evidence(&exact(&receipt))
            .unwrap()
            .is_empty()
    );

    s.import_wire_batch(&[message], std::slice::from_ref(&receipt))
        .unwrap();
    assert_eq!(
        s.arm_wire_queue_guard(&receipt, false).unwrap(),
        WireQueueGuardArm::Armed
    );
    let mut reimported = s.wire_queue_guard_evidence(&exact(&receipt)).unwrap();
    assert_eq!(reimported.len(), 1);
    let reimported = reimported.remove(0);
    assert_eq!(reimported.receipt, receipt);
    assert!(reimported.message_seq > message_seq);
}

fn wire_queue_guard_inventory_is_bounded_by_recipient_heads<S: MessageStore>(s: &S) {
    use crate::ferrowire::{
        DeliveryReceipt, DeliveryStatus, MessageKind, MessageUrgency, SendWireArgs,
        WIRE_QUEUE_GUARD_BATCH_LIMIT, WireAddress, WireQueueGuardArm, WireQueueGuardQuery,
    };
    use crate::ids::MessageId;

    let at = At::from_unix_millis(10);
    let (template, _) = s
        .send_wire(SendWireArgs {
            id: None,
            sender_id: None,
            sender_name: "jarvis".into(),
            sender_host: None,
            to: WireAddress::All,
            kind: MessageKind::Mail,
            urgency: MessageUrgency::Normal,
            durable: false,
            subject: "Guard inventory".into(),
            body: "One head per scheduler name".into(),
            reply_to: None,
            thread_id: None,
            deadline_at: None,
            at: at.clone(),
        })
        .unwrap();
    let limit = WIRE_QUEUE_GUARD_BATCH_LIMIT as u64;
    // Import in reverse ID order so sequence and Inbox order disagree.
    let messages: Vec<_> = (0..=limit + 4)
        .rev()
        .map(|index| {
            let mut message = template.clone();
            message.id = MessageId(seq_iri(0x7000 + index));
            message.thread_id = message.id.clone();
            message
        })
        .collect();
    let receipt = |index, recipient, name: &str| DeliveryReceipt {
        message_id: MessageId(seq_iri(0x7000 + index)),
        recipient_id: seq_iri(recipient),
        recipient_name: name.into(),
        status: DeliveryStatus::Pending,
        attempts: 0,
        updated_at: at.clone(),
        acked_at: None,
    };
    let expired = receipt(0, 5, "FeRRis");
    let acked = receipt(1, 5, " ferris ");
    let blank = receipt(2, 4, "  ");
    let ferris = receipt(3, 7, " Ferris ");
    let duplicate = receipt(3, 9, "FERRIS");
    let jarvis = receipt(4, 1, "Jarvis");
    let receipts = [
        expired.clone(),
        acked.clone(),
        blank.clone(),
        ferris.clone(),
        duplicate.clone(),
        jarvis.clone(),
    ]
    .into_iter()
    .chain((5..=limit + 4).map(|index| receipt(index, 6, "ferris")))
    .collect::<Vec<_>>();
    let report = s.import_wire_batch(&messages, &receipts).unwrap();
    assert!(report.is_clean(), "{report:?}");
    assert_eq!(report.imported_receipts, receipts.len());
    for row in &receipts {
        assert_eq!(
            s.arm_wire_queue_guard(row, true).unwrap(),
            WireQueueGuardArm::Armed
        );
    }
    let exact = |row: &DeliveryReceipt| {
        let evidence = s
            .wire_queue_guard_evidence(&WireQueueGuardQuery::Exact {
                recipient_id: row.recipient_id.clone(),
                message_id: row.message_id.clone(),
            })
            .unwrap();
        assert_eq!(evidence.len(), 1);
        evidence.into_iter().next().unwrap()
    };
    for (row, status) in [
        (expired, DeliveryStatus::Expired),
        (acked, DeliveryStatus::Acked),
    ] {
        let advanced = s
            .update_wire_receipt_for_recipient_id(
                &row.message_id,
                &row.recipient_id,
                status,
                false,
                At::from_unix_millis(11),
            )
            .unwrap()
            .unwrap();
        assert_eq!(exact(&row).receipt, advanced);
    }
    let pending = || {
        s.wire_queue_guard_evidence(&WireQueueGuardQuery::Pending)
            .unwrap()
    };
    let first = exact(&ferris);
    let other_name = exact(&jarvis);
    assert!(first.message_seq > other_name.message_seq);
    assert_eq!(pending(), vec![first, other_name.clone()]);
    assert_eq!(exact(&blank).receipt, blank);
    assert!(s.clear_wire_queue_guard_after_no_spawn(&ferris).unwrap());
    assert_eq!(pending(), vec![exact(&duplicate), other_name]);
}

fn prune_wire_removes_only_acked_or_expired_transient_messages_before_cutoff<S: MessageStore>(
    s: &S,
) {
    use crate::ferrowire::{
        DeliveryStatus, MessageKind, MessageUrgency, SendWireArgs, WireAddress,
    };

    // 1. Acked transient message before cutoff -> pruned.
    let (m_acked, _) = s
        .send_wire(SendWireArgs {
            id: None,
            sender_id: None,
            sender_name: "jarvis".into(),
            sender_host: None,
            to: WireAddress::AgentName("ferris".into()),
            kind: MessageKind::Mail,
            urgency: MessageUrgency::Normal,
            durable: false,
            subject: "Transient acked".into(),
            body: "Prune me".into(),
            reply_to: None,
            thread_id: None,
            deadline_at: None,
            at: At::from_unix_millis(10),
        })
        .unwrap();
    s.update_wire_receipt(
        &m_acked.id,
        "ferris",
        DeliveryStatus::Acked,
        false,
        At::from_unix_millis(11),
    )
    .unwrap();

    // 2. Pending transient message before cutoff -> kept.
    let (m_pending, _) = s
        .send_wire(SendWireArgs {
            id: None,
            sender_id: None,
            sender_name: "jarvis".into(),
            sender_host: None,
            to: WireAddress::AgentName("ferris".into()),
            kind: MessageKind::Mail,
            urgency: MessageUrgency::Normal,
            durable: false,
            subject: "Transient pending".into(),
            body: "Keep me".into(),
            reply_to: None,
            thread_id: None,
            deadline_at: None,
            at: At::from_unix_millis(12),
        })
        .unwrap();

    // 3. Acked durable message before cutoff -> kept.
    let (m_durable, _) = s
        .send_wire(SendWireArgs {
            id: None,
            sender_id: None,
            sender_name: "jarvis".into(),
            sender_host: None,
            to: WireAddress::AgentName("ferris".into()),
            kind: MessageKind::Mail,
            urgency: MessageUrgency::Normal,
            durable: true,
            subject: "Durable acked".into(),
            body: "Keep durable".into(),
            reply_to: None,
            thread_id: None,
            deadline_at: None,
            at: At::from_unix_millis(13),
        })
        .unwrap();
    s.update_wire_receipt(
        &m_durable.id,
        "ferris",
        DeliveryStatus::Acked,
        false,
        At::from_unix_millis(14),
    )
    .unwrap();

    let pruned = s.prune_wire(At::from_unix_millis(20)).unwrap();
    assert_eq!(pruned, 1);
    assert!(s.get_wire_message(&m_acked.id).unwrap().is_none());
    assert!(s.get_wire_message(&m_pending.id).unwrap().is_some());
    assert!(s.get_wire_message(&m_durable.id).unwrap().is_some());

    // 4. Pending durable message older than 30 days -> kept; acked durable message older than 30 days -> pruned.
    let (m_durable_pending, _) = s
        .send_wire(SendWireArgs {
            id: None,
            sender_id: None,
            sender_name: "jarvis".into(),
            sender_host: None,
            to: WireAddress::AgentName("ferris".into()),
            kind: MessageKind::Mail,
            urgency: MessageUrgency::Normal,
            durable: true,
            subject: "Durable pending".into(),
            body: "Keep unacked durable".into(),
            reply_to: None,
            thread_id: None,
            deadline_at: None,
            at: At::from_unix_millis(15),
        })
        .unwrap();
    let long_cutoff = At::from_unix_millis(13 + crate::ferrowire::DURABLE_WIRE_RETENTION_MS);
    let pruned_durable = s.prune_wire(long_cutoff).unwrap();
    assert_eq!(pruned_durable, 1);
    assert!(s.get_wire_message(&m_durable.id).unwrap().is_none());
    assert!(s.get_wire_message(&m_durable_pending.id).unwrap().is_some());

    // 5. `send_wire_awaiting_daemon` records a marker in `list_wire_awaiting_daemon`, and
    //    `clear_wire_awaiting_daemon` removes it.
    let (m_awaiting, _) = s
        .send_wire_awaiting_daemon(SendWireArgs {
            id: None,
            sender_id: None,
            sender_name: "jarvis".into(),
            sender_host: None,
            to: WireAddress::AgentName("ferris".into()),
            kind: MessageKind::Mail,
            urgency: MessageUrgency::Normal,
            durable: true,
            subject: "Awaiting daemon".into(),
            body: "Queued for daemon".into(),
            reply_to: None,
            thread_id: None,
            deadline_at: None,
            at: At::from_unix_millis(16),
        })
        .unwrap();
    assert_eq!(
        s.list_wire_awaiting_daemon().unwrap(),
        vec![(m_awaiting.id.clone(), At::from_unix_millis(16))]
    );
    s.clear_wire_awaiting_daemon(&m_awaiting.id).unwrap();
    assert!(s.list_wire_awaiting_daemon().unwrap().is_empty());
}

fn sample_workflow_def(
    id: WorkflowId,
    project: ProjectId,
    slug: &str,
) -> crate::workflow::WorkflowDef {
    use crate::workflow::{
        AssigneeRule, DEFAULT_MAX_TOTAL_STEPS, DEFAULT_STEP_MAX_ATTEMPTS, DEFAULT_STEP_MAX_VISITS,
        END_STEP, EdgeCondition, EdgeDef, JoinPolicy, StepCompletion, StepDef, WorkflowDef,
    };
    use std::collections::BTreeMap;

    WorkflowDef {
        id,
        project,
        slug: slug.to_string(),
        title: format!("Workflow {slug}"),
        start_step: "implement".to_string(),
        steps: vec![
            StepDef {
                step_id: "implement".to_string(),
                title: "Implement".to_string(),
                prompt: "Write the code.".to_string(),
                assignee: AssigneeRule::Agent {
                    name: "felicia".to_string(),
                },
                reviews_step: None,
                require_different_vendor: false,
                completion: StepCompletion::Ungated,
                join_policy: JoinPolicy::All,
                max_attempts: DEFAULT_STEP_MAX_ATTEMPTS,
                max_visits: DEFAULT_STEP_MAX_VISITS,
                budget_usd_micros: None,
                max_tokens: None,
                isolate_worktree: false,
            },
            StepDef {
                step_id: "review".to_string(),
                title: "Review".to_string(),
                prompt: "Review the code.".to_string(),
                assignee: AssigneeRule::Agent {
                    name: "ferris".to_string(),
                },
                reviews_step: Some("implement".to_string()),
                require_different_vendor: false,
                completion: StepCompletion::Ungated,
                join_policy: JoinPolicy::All,
                max_attempts: DEFAULT_STEP_MAX_ATTEMPTS,
                max_visits: DEFAULT_STEP_MAX_VISITS,
                budget_usd_micros: None,
                max_tokens: None,
                isolate_worktree: false,
            },
        ],
        edges: vec![
            EdgeDef {
                from_step: "implement".to_string(),
                to_step: "review".to_string(),
                on: EdgeCondition::Pass,
            },
            EdgeDef {
                from_step: "review".to_string(),
                to_step: "implement".to_string(),
                on: EdgeCondition::Fail,
            },
            EdgeDef {
                from_step: "review".to_string(),
                to_step: END_STEP.to_string(),
                on: EdgeCondition::Pass,
            },
        ],
        max_total_steps: DEFAULT_MAX_TOTAL_STEPS,
        budget_usd_micros: Some(5_000_000),
        max_tokens: Some(100_000),
        declared_keys: BTreeMap::new(),
        authored_at_commit: "0123456789abcdef0123456789abcdef01234567".to_string(),
        authored_by: "ferris".to_string(),
    }
}

fn workflow_def_upserts_resolves_by_slug_and_handle_and_validates_graph<
    S: WorkflowStore + Catalog + Handles,
>(
    s: &S,
) {
    let p = s.add_project("/p").unwrap();
    let def1 = sample_workflow_def(WorkflowId(seq_iri(801)), p.clone(), "review-loop");
    let stored = s.upsert_workflow_def(def1.clone()).unwrap();
    assert_eq!(stored, def1);

    // Handle 1 is assigned to the first workflow definition.
    assert_eq!(
        s.handle_of(Kind::Workflow, stored.id.iri()).unwrap(),
        Some(1)
    );
    assert_eq!(
        s.resolve_handle(Kind::Workflow, 1).unwrap().as_ref(),
        Some(stored.id.iri())
    );
    assert_eq!(
        s.get_workflow_def(&stored.id).unwrap(),
        Some(stored.clone())
    );
    assert_eq!(
        s.get_workflow_def_by_slug(&p, "review-loop").unwrap(),
        Some(stored.clone())
    );
    assert_eq!(
        s.list_workflow_defs(Some(&p)).unwrap(),
        vec![stored.clone()]
    );
    assert_eq!(s.list_workflow_defs(None).unwrap(), vec![stored.clone()]);

    // Re-upserting with a different WorkflowId under the same (project, slug) preserves
    // the original WorkflowId and numeric handle 1 while updating the definition.
    let mut updated_input = sample_workflow_def(WorkflowId(seq_iri(802)), p.clone(), "review-loop");
    updated_input.title = "Updated Review Loop".to_string();
    let re_upserted = s.upsert_workflow_def(updated_input).unwrap();
    assert_eq!(re_upserted.id, stored.id);
    assert_eq!(re_upserted.title, "Updated Review Loop");
    assert_eq!(
        s.handle_of(Kind::Workflow, re_upserted.id.iri()).unwrap(),
        Some(1)
    );
    assert_eq!(s.resolve_handle(Kind::Workflow, 2).unwrap(), None);
    assert_eq!(
        s.get_workflow_def_by_slug(&p, "review-loop").unwrap(),
        Some(re_upserted)
    );

    // Invalid workflow definition (missing END path) is refused with StoreError::InvalidWorkflow.
    let mut bad = sample_workflow_def(WorkflowId(seq_iri(803)), p, "bad-flow");
    bad.edges.clear();
    let err = s.upsert_workflow_def(bad).unwrap_err();
    assert!(matches!(err, StoreError::InvalidWorkflow(_)), "{err:?}");
}

fn workflow_run_lifecycle_persists_and_filters_by_project_and_workflow<
    S: WorkflowStore + Catalog + Handles,
>(
    s: &S,
) {
    use crate::workflow::{
        StepAttemptReport, StepOutcome, WorkflowRun, WorkflowRunStatus, advance_workflow,
    };

    let p1 = s.add_project("/p1").unwrap();
    let p2 = s.add_project("/p2").unwrap();
    let wf1 = s
        .upsert_workflow_def(sample_workflow_def(
            WorkflowId(seq_iri(810)),
            p1.clone(),
            "flow-one",
        ))
        .unwrap();
    let wf2 = s
        .upsert_workflow_def(sample_workflow_def(
            WorkflowId(seq_iri(811)),
            p2.clone(),
            "flow-two",
        ))
        .unwrap();

    let run1 = WorkflowRun::new(
        WorkflowRunId(seq_iri(820)),
        &wf1,
        "Run One",
        At::from_unix_millis(10),
        "ferris",
    )
    .unwrap();
    let created1 = s.create_workflow_run(run1.clone()).unwrap();
    assert_eq!(created1, run1);
    assert_eq!(
        s.handle_of(Kind::WorkflowRun, created1.id.iri()).unwrap(),
        Some(1)
    );
    assert_eq!(
        s.resolve_handle(Kind::WorkflowRun, 1).unwrap().as_ref(),
        Some(created1.id.iri())
    );

    // Duplicate create_workflow_run with the same ID is refused.
    let dup_err = s.create_workflow_run(run1).unwrap_err();
    assert!(
        matches!(dup_err, StoreError::AlreadyExists(_)),
        "{dup_err:?}"
    );

    let run2 = WorkflowRun::new(
        WorkflowRunId(seq_iri(821)),
        &wf2,
        "Run Two",
        At::from_unix_millis(11),
        "ferris",
    )
    .unwrap();
    let created2 = s.create_workflow_run(run2).unwrap();
    assert_eq!(
        s.handle_of(Kind::WorkflowRun, created2.id.iri()).unwrap(),
        Some(2)
    );

    // Advance run1 through implement -> review -> END and persist via update_workflow_run.
    let mut advancing = s.get_workflow_run(&created1.id).unwrap().unwrap();
    advance_workflow(
        &wf1,
        &mut advancing,
        StepAttemptReport {
            step_id: "implement".to_string(),
            outcome: StepOutcome::Pass,
            attempt_iri: Some(seq_iri(830)),
            tokens_used: 1200,
            cost_usd_micros: 45_000,
            reason: None,
        },
        At::from_unix_millis(20),
    )
    .unwrap();
    assert_eq!(advancing.active_steps, vec!["review".to_string()]);
    s.update_workflow_run(advancing.clone()).unwrap();

    advance_workflow(
        &wf1,
        &mut advancing,
        StepAttemptReport {
            step_id: "review".to_string(),
            outcome: StepOutcome::Pass,
            attempt_iri: Some(seq_iri(831)),
            tokens_used: 800,
            cost_usd_micros: 30_000,
            reason: None,
        },
        At::from_unix_millis(30),
    )
    .unwrap();
    assert_eq!(advancing.status, WorkflowRunStatus::Completed);
    let saved = s.update_workflow_run(advancing.clone()).unwrap();
    assert_eq!(
        s.get_workflow_run(&created1.id).unwrap(),
        Some(saved.clone())
    );

    assert_eq!(
        s.list_workflow_runs(Some(&p1), None).unwrap(),
        vec![saved.clone()]
    );
    assert_eq!(
        s.list_workflow_runs(None, Some(&wf2.id)).unwrap(),
        vec![created2.clone()]
    );
    assert_eq!(
        s.list_workflow_runs(None, None).unwrap(),
        vec![saved, created2]
    );

    // Also verify import_workflow_def and import_workflow_run preserve exact IRIs.
    let imported_wf = sample_workflow_def(WorkflowId(seq_iri(840)), p1.clone(), "imported-flow");
    s.import_workflow_def(imported_wf.clone()).unwrap();
    assert_eq!(
        s.get_workflow_def(&imported_wf.id).unwrap(),
        Some(imported_wf.clone())
    );
    assert_eq!(
        s.handle_of(Kind::Workflow, imported_wf.id.iri()).unwrap(),
        Some(3)
    );
    let imported_run = WorkflowRun::new(
        WorkflowRunId(seq_iri(841)),
        &imported_wf,
        "Imported Run",
        At::from_unix_millis(40),
        "ferris",
    )
    .unwrap();
    s.import_workflow_run(imported_run.clone()).unwrap();
    assert_eq!(
        s.get_workflow_run(&imported_run.id).unwrap(),
        Some(imported_run)
    );
    assert_eq!(
        s.handle_of(Kind::WorkflowRun, &seq_iri(841)).unwrap(),
        Some(3)
    );
}

fn workflow_methods_refuse_wrong_kind_ids<S: WorkflowStore + Catalog + Handles>(s: &S) {
    let p = s.add_project("/p").unwrap();
    let wf = s
        .upsert_workflow_def(sample_workflow_def(
            WorkflowId(seq_iri(850)),
            p.clone(),
            "flow",
        ))
        .unwrap();

    // Passing a ProjectId IRI as a WorkflowId or WorkflowRunId returns WrongKind.
    let wrong_wf = s.get_workflow_def(&WorkflowId(p.0.clone())).unwrap_err();
    assert!(
        matches!(
            wrong_wf,
            StoreError::WrongKind {
                expected: Kind::Workflow,
                found: Kind::Project,
                ..
            }
        ),
        "{wrong_wf:?}"
    );

    let wrong_run = s.get_workflow_run(&WorkflowRunId(p.0.clone())).unwrap_err();
    assert!(
        matches!(
            wrong_run,
            StoreError::WrongKind {
                expected: Kind::WorkflowRun,
                found: Kind::Project,
                ..
            }
        ),
        "{wrong_run:?}"
    );

    // Passing a WorkflowId IRI where a ProjectId is expected returns WrongKind.
    let wrong_proj = s
        .list_workflow_defs(Some(&ProjectId(wf.id.0.clone())))
        .unwrap_err();
    assert!(
        matches!(
            wrong_proj,
            StoreError::WrongKind {
                expected: Kind::Project,
                found: Kind::Workflow,
                ..
            }
        ),
        "{wrong_proj:?}"
    );
}
