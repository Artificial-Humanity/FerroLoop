//! Disposable-Store worker fixture for direct delivery after an exact retained ACK.
//!
//! The transport only records submissions. The installed daemon has no way to
//! select this scheduler path or pass its claim to an ordinary transport.

use super::*;
use fl_core::ferrowire::WireQueueGuardArm;
use fl_core::ids::{RevisionId, seq_iri};
use fl_core::wire_queue_retention::{
    WireQueueReceiptPin, WireQueueRetentionOp, WireQueueRetentionResult, WireQueueTailAdmission,
    WireQueueTailClaim, WireSendEnrollment,
};
use fl_store::{BackendKind, open_store_file};
use tempfile::TempDir;

#[cfg(target_os = "linux")]
#[path = "dependent_delivery_pair_test.rs"]
mod pair_tests;

type Submissions = Arc<Mutex<Vec<(MessageId, String)>>>;

pub(super) struct DependentDelivery {
    term: RevisionId,
    predecessor: WireQueueReceiptPin,
    acknowledged: Option<DeliveryReceipt>,
    advanced: bool,
    route: RouteEntry,
    enrolled: BTreeMap<MessageId, WireSendEnrollment>,
    submissions: Submissions,
    #[cfg(target_os = "linux")]
    paired: Option<Arc<pair_tests::PairedDelivery>>,
}

impl DependentDelivery {
    pub(super) fn remember_ack(&mut self, ack: &DeliveryReceipt) {
        if ack.message_id == self.predecessor.message_id
            && ack.recipient_id == self.predecessor.recipient_id
            && ack.recipient_name == self.predecessor.lane
            && ack.status == DeliveryStatus::Acked
        {
            self.acknowledged = Some(ack.clone());
        }
    }
}

impl<S: MessageStore + AgentRegistry + Send + Sync + 'static> DaemonInner<S> {
    pub(super) fn resume_dependent_delivery_after_ack(self: &Arc<Self>, recipient: &str) -> bool {
        #[cfg(target_os = "linux")]
        if let Some(paired) = self.paired_delivery(recipient) {
            self.resume_paired_delivery_after_ack(recipient, &paired);
            return true;
        }
        if !lock(&self.dispatch_queues)
            .get(recipient)
            .is_some_and(|queue| queue.dependent_delivery.is_some())
        {
            return false;
        }
        {
            let _order = lock(&self.enqueue_gate);
            let mut queues = lock(&self.dispatch_queues);
            let Some(queue) = queues.get_mut(recipient) else {
                return false;
            };
            let Some(dependent) = queue.dependent_delivery.as_mut() else {
                return false;
            };
            let Some(acknowledged) = dependent.acknowledged.as_ref() else {
                return true;
            };
            if queue.worker_active || queue.pending.is_empty() {
                return true;
            }
            dependent.advanced = matches!(
                self.store.wire_queue_retention(&WireQueueRetentionOp::Advance {
                    term: dependent.term.clone(),
                    pin: dependent.predecessor.clone(),
                }),
                Ok(WireQueueRetentionResult::AckHeld(evidence))
                    if &evidence.receipt == acknowledged && dependent.predecessor.matches(&evidence)
            );
            if !dependent.advanced {
                return true;
            }
            queue.worker_active = true;
        }

        // Use the real recipient worker and keep the fixture synchronous.
        Arc::clone(self).run_recipient_queue(recipient.to_owned());
        true
    }

    pub(super) fn dispatch_dependent_delivery(
        &self,
        recipient: &str,
        delivery: &QueuedDelivery,
    ) -> bool {
        #[cfg(target_os = "linux")]
        if let Some(paired) = self.paired_delivery(recipient) {
            return self.dispatch_paired_delivery(recipient, delivery, &paired);
        }
        let (admission, enrolled, route, submissions) = {
            let queues = lock(&self.dispatch_queues);
            let Some(dependent) = queues
                .get(recipient)
                .and_then(|queue| queue.dependent_delivery.as_ref())
            else {
                return false;
            };
            let Some(enrolled) = dependent.enrolled.get(&delivery.message_id) else {
                return false;
            };
            if !dependent.advanced {
                return false;
            }
            let Ok(admission) = WireQueueTailAdmission::new(
                dependent.term.clone(),
                dependent.predecessor.clone(),
                enrolled.message_seq,
                &enrolled.message,
            ) else {
                return false;
            };
            (
                admission,
                enrolled.clone(),
                dependent.route.clone(),
                Arc::clone(&dependent.submissions),
            )
        };
        let [receipt] = enrolled.receipts.as_slice() else {
            return false;
        };
        let Ok(Some(selected)) = self.store.get_wire_message(&delivery.message_id) else {
            return false;
        };
        let hook = lock(&self.before_direct_route_admission).take();
        if let Some(hook) = hook {
            hook();
        }

        {
            let _order = lock(&self.enqueue_gate);
            let routes = lock(&self.routes);
            let live = routes.get(recipient);
            let Ok((Some(binding), Some(runtime))) =
                (self.hosted_codex_delivery_lookup)(self.store.as_ref(), recipient)
            else {
                return false;
            };
            let VendorRoute::Codex { thread_id, .. } = &route.route else {
                return false;
            };
            if runtime.head_revision.is_none()
                || !live.is_some_and(|current| route.same_registration_identity(current))
                || !binding.allows_route(recipient, live)
                || !matches!(
                    self.store
                        .claim_wire_delivery_after_ack(&selected, receipt, &runtime, &admission),
                    Ok(WireQueueTailClaim::Claimed)
                )
            {
                return false;
            }
            lock(&submissions).push((selected.id.clone(), thread_id.clone()));
        }

        let Ok(Some(updated)) = self.commit_worker_receipt(
            receipt,
            true,
            DeliveryStatus::Delivered,
            true,
            delivery.enqueued_at.clone(),
        ) else {
            return false;
        };
        self.notify_subscribers_receipt(&updated);
        updated.status == DeliveryStatus::Delivered && updated.attempts == 1
    }
}

const PERSONA: &str = "dependent-worker";
const REPLACEMENT_THREAD: &str = "018fc001-0000-7000-8000-000000000002";
const PREVIOUS_THREAD: &str = "018fc001-0000-7000-8000-000000000001";
const GENERATION: &str = "018fc002-0000-7000-8000-000000000002";
const NEXT_GENERATION: &str = "018fc002-0000-7000-8000-000000000003";

fn register_fixture_route<S>(inner: &DaemonInner<S>, thread: &str, generation: &str) {
    lock(&inner.routes).upsert_explicit_with_meta(
        PERSONA,
        VendorRoute::Codex {
            thread_id: thread.into(),
            cwd: None,
        },
        now_at(),
        Some(format!("codex:{PERSONA}")),
        Some(generation.into()),
        true,
    );
}

fn args(sequence: u64, subject: &str) -> SendWireArgs {
    SendWireArgs {
        id: Some(MessageId(seq_iri(sequence))),
        durable: false,
        ..tests::mail(PERSONA, subject)
    }
}

struct Fixture {
    _directory: TempDir,
    inner: Arc<DaemonInner<AnyStore>>,
    term: RevisionId,
    head: WireQueueReceiptPin,
    first: WireSendEnrollment,
    second: WireSendEnrollment,
    submissions: Submissions,
}

impl Fixture {
    fn new(engine: BackendKind) -> Self {
        let directory = TempDir::new().unwrap();
        let path = match engine {
            BackendKind::Redb => {
                let path = directory.path().join("wire.redb");
                drop(fl_store::RedbStore::open(&path).unwrap());
                path
            }
            BackendKind::Ferro => {
                let path = directory.path().join("wire.fls");
                drop(fl_store::ferrostore::FerroStore::open(&path).unwrap());
                path
            }
        };
        let store = Arc::new(open_store_file(&path, engine).unwrap());
        let mut inner = tests::rig_inner(
            &directory,
            Arc::clone(&store),
            hosted_reference::<AnyStore>,
            crate::hosted_recovery_notice::attach_to_local_inbox,
        );
        Arc::get_mut(&mut inner)
            .unwrap()
            .hosted_codex_delivery_lookup = hosted_codex_delivery_binding;
        tests::set_hosted_codex_assistant(
            store.as_ref(),
            PERSONA,
            GENERATION,
            Some(REPLACEMENT_THREAD),
        );
        register_fixture_route(
            &inner,
            PREVIOUS_THREAD,
            "018fc002-0000-7000-8000-000000000001",
        );
        register_fixture_route(&inner, REPLACEMENT_THREAD, GENERATION);
        let route = lock(&inner.routes).get(PERSONA).unwrap().clone();

        let (_, mut receipts) = store.send_wire(args(110, "guarded predecessor")).unwrap();
        assert_eq!(
            store
                .arm_wire_queue_guard(&receipts.remove(0), true)
                .unwrap(),
            WireQueueGuardArm::Armed
        );
        let term = RevisionId(seq_iri(45));
        let WireQueueRetentionResult::StartupHeads(mut heads) = store
            .wire_queue_retention(&WireQueueRetentionOp::BeginWithHeads {
                previous: None,
                term: term.clone(),
            })
            .unwrap()
        else {
            panic!("guarded head was not reserved");
        };
        assert_eq!(heads.len(), 1);
        let head = heads.remove(0).pin;
        let queued_at = At::from_unix_millis(11);
        let first = store
            .send_wire_enrolled(args(120, "first tail"), &term, queued_at.clone())
            .unwrap();
        let second = store
            .send_wire_enrolled(args(130, "second tail"), &term, queued_at.clone())
            .unwrap();
        assert!(head.message_seq < first.message_seq);
        assert!(first.message_seq < second.message_seq);
        let submissions = Submissions::default();
        lock(&inner.dispatch_queues).insert(
            PERSONA.into(),
            RecipientDispatchQueue {
                pending: [&first, &second]
                    .into_iter()
                    .map(|enrolled| {
                        QueuedDelivery::new(enrolled.message.id.clone(), queued_at.clone())
                    })
                    .collect(),
                dependent_delivery: Some(DependentDelivery {
                    term: term.clone(),
                    predecessor: head.clone(),
                    acknowledged: None,
                    advanced: false,
                    route,
                    enrolled: [&first, &second]
                        .into_iter()
                        .map(|enrolled| (enrolled.message.id.clone(), enrolled.clone()))
                        .collect(),
                    submissions: Arc::clone(&submissions),
                    #[cfg(target_os = "linux")]
                    paired: None,
                }),
                ..Default::default()
            },
        );
        Self {
            _directory: directory,
            inner,
            term,
            head,
            first,
            second,
            submissions,
        }
    }

    fn wake(&self) -> bool {
        tests::assert_no_ordinary_transport(|| self.inner.resume_queue_guard_after_ack(PERSONA))
    }

    fn ack_head(&self) -> DeliveryReceipt {
        let (response, _) = tests::assert_no_ordinary_transport(|| {
            self.inner.handle_local_request(LocalRequest::Ack {
                message_ids: vec![self.head.message_id.clone()],
                recipient: PERSONA.into(),
            })
        });
        let LocalResponse::Acked { mut receipts } = response else {
            panic!("guarded head ACK failed");
        };
        assert_eq!(receipts.len(), 1);
        let ack = receipts.remove(0);
        assert_eq!(ack.message_id, self.head.message_id);
        assert_eq!(ack.recipient_id, self.head.recipient_id);
        assert_eq!(ack.status, DeliveryStatus::Acked);
        ack
    }

    fn at_first_claim(
        &self,
        action: impl FnOnce(&DaemonInner<AnyStore>) + Send + 'static,
    ) -> Arc<AtomicUsize> {
        let inner = Arc::downgrade(&self.inner);
        let first_id = self.first.message.id.clone();
        let second_id = self.second.message.id.clone();
        let pin = self.head.clone();
        let term = self.term.clone();
        let calls = Arc::new(AtomicUsize::new(0));
        let called = Arc::clone(&calls);
        let previous = lock(&self.inner.before_direct_route_admission).replace(Box::new(move || {
            let inner = inner.upgrade().unwrap();
            let ack = {
                let queues = lock(&inner.dispatch_queues);
                let queue = queues.get(PERSONA).unwrap();
                assert!(queue.worker_active);
                assert_eq!(queue.in_flight.as_ref(), Some(&first_id));
                assert_eq!(queue.pending.front().map(|job| &job.message_id), Some(&second_id));
                let dependent = queue.dependent_delivery.as_ref().unwrap();
                assert!(dependent.advanced, "Advance must have returned AckHeld");
                dependent.acknowledged.clone().unwrap()
            };
            let retained = inner.store.wire_queue_retention(&WireQueueRetentionOp::Observe {
                term,
                pin: pin.clone(),
            }).unwrap();
            assert!(matches!(
                retained,
                WireQueueRetentionResult::ExactReceipt(evidence)
                    if pin.matches(&evidence) && evidence.receipt == ack && ack.status == DeliveryStatus::Acked
            ));
            assert_eq!(called.fetch_add(1, Ordering::SeqCst), 0);
            action(&inner);
        }));
        assert!(previous.is_none());
        calls
    }

    fn assert_claim_hook_used(&self, calls: &AtomicUsize) {
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert!(lock(&self.inner.before_direct_route_admission).is_none());
    }

    fn assert_held(&self) {
        assert!(lock(&self.submissions).is_empty());
        let queues = lock(&self.inner.dispatch_queues);
        let queue = queues.get(PERSONA).unwrap();
        assert!(!queue.worker_active);
        assert!(queue.in_flight.is_none());
        assert_eq!(
            queue
                .pending
                .iter()
                .map(|job| &job.message_id)
                .collect::<Vec<_>>(),
            [&self.first.message.id, &self.second.message.id]
        );
        for original in [&self.first, &self.second] {
            let receipts = self
                .inner
                .store
                .list_wire_receipts(&original.message.id)
                .unwrap();
            assert_eq!(receipts, original.receipts);
            assert!(receipts[0].is_unattempted());
        }
    }
}

#[test]
fn exact_ack_releases_only_the_enrolled_direct_fifo() {
    for engine in [BackendKind::Redb, BackendKind::Ferro] {
        let fixture = Fixture::new(engine);
        assert!(fixture.wake());
        fixture.assert_held();

        let calls = fixture.at_first_claim(|inner| {
            assert_eq!(inner.store.prune_wire(At::from_unix_millis(20)).unwrap(), 0);
        });
        let id = fixture.first.message.id.clone();
        let store = Arc::clone(&fixture.inner.store);
        *lock(&fixture.inner.before_worker_receipt_write) = Some(Box::new(move || {
            // Pending/0 immediately after the claim. Re-marking cannot resurrect
            // a consumed admission, even before the receipt becomes Delivered.
            assert!(store.list_wire_receipts(&id).unwrap()[0].is_unattempted());
            store
                .mark_wire_awaiting_daemon(&id, At::from_unix_millis(15))
                .unwrap();
            assert!(
                !store
                    .list_wire_delivery_admissions()
                    .unwrap()
                    .iter()
                    .any(|row| row.message_id == id)
            );
        }));

        let ack = fixture.ack_head();
        assert!(matches!(
            fixture.inner.store.wire_queue_retention(&WireQueueRetentionOp::Observe {
                term: fixture.term.clone(), pin: fixture.head.clone(),
            }).unwrap(),
            WireQueueRetentionResult::ExactReceipt(evidence)
                if fixture.head.matches(&evidence) && evidence.receipt == ack
        ));
        assert!(!fixture.wake());
        fixture.assert_claim_hook_used(&calls);
        assert!(lock(&fixture.inner.before_worker_receipt_write).is_none());
        assert_eq!(
            *lock(&fixture.submissions),
            [
                (
                    fixture.first.message.id.clone(),
                    REPLACEMENT_THREAD.to_owned()
                ),
                (
                    fixture.second.message.id.clone(),
                    REPLACEMENT_THREAD.to_owned()
                ),
            ]
        );
        for original in [&fixture.first, &fixture.second] {
            let receipts = fixture
                .inner
                .store
                .list_wire_receipts(&original.message.id)
                .unwrap();
            assert_eq!(receipts.len(), 1);
            assert_eq!(receipts[0].recipient_id, original.receipts[0].recipient_id);
            assert_eq!(receipts[0].status, DeliveryStatus::Delivered);
            assert_eq!(receipts[0].attempts, 1);
        }
        assert!(
            fixture
                .inner
                .store
                .list_wire_delivery_admissions()
                .unwrap()
                .is_empty()
        );
    }
}

#[test]
fn reincarnated_direct_tail_keeps_its_admission_and_blocks_fifo() {
    for engine in [BackendKind::Redb, BackendKind::Ferro] {
        let fixture = Fixture::new(engine);
        let before = fixture.inner.store.list_wire_delivery_admissions().unwrap();
        fixture.assert_held();
        let original = fixture.first.clone();
        let term = fixture.term.clone();
        let calls = fixture.at_first_claim(move |inner| {
            let store = &inner.store;
            store
                .update_wire_receipt_for_recipient_id(
                    &original.message.id,
                    &original.receipts[0].recipient_id,
                    DeliveryStatus::Acked,
                    false,
                    At::from_unix_millis(16),
                )
                .unwrap()
                .unwrap();
            assert_eq!(store.prune_wire(At::from_unix_millis(20)).unwrap(), 1);
            let replacement = store
                .send_wire_enrolled(args(120, "first tail"), &term, At::from_unix_millis(11))
                .unwrap();
            assert_eq!(replacement.message, original.message);
            assert_eq!(replacement.receipts, original.receipts);
            assert_ne!(replacement.message_seq, original.message_seq);
        });
        fixture.ack_head();
        assert!(fixture.wake());
        fixture.assert_claim_hook_used(&calls);
        fixture.assert_held();
        assert_eq!(
            fixture.inner.store.list_wire_delivery_admissions().unwrap(),
            before
        );
    }
}

#[test]
fn changed_hosted_route_blocks_enrolled_tail_without_ordinary_dispatch() {
    for engine in [BackendKind::Redb, BackendKind::Ferro] {
        let fixture = Fixture::new(engine);
        let before = fixture.inner.store.list_wire_delivery_admissions().unwrap();
        let calls = fixture.at_first_claim(|inner| {
            let store = inner.store.as_ref();
            let original = lock(&inner.routes).get(PERSONA).unwrap().clone();
            assert_eq!(
                original.route.session_identity(),
                Some(("codex", REPLACEMENT_THREAD))
            );
            let (original_binding, original_runtime) =
                hosted_codex_delivery_binding(store, PERSONA).unwrap();
            assert!(
                original_binding
                    .unwrap()
                    .allows_route(PERSONA, Some(&original))
            );
            let original_revision = original_runtime.unwrap().head_revision.unwrap();

            tests::set_hosted_codex_assistant(
                store,
                PERSONA,
                NEXT_GENERATION,
                Some(PREVIOUS_THREAD),
            );
            register_fixture_route(inner, PREVIOUS_THREAD, NEXT_GENERATION);

            let (new_binding, new_runtime) = hosted_codex_delivery_binding(store, PERSONA).unwrap();
            assert_ne!(
                new_runtime.unwrap().head_revision.unwrap(),
                original_revision
            );
            let routes = lock(&inner.routes);
            let current = routes.get(PERSONA).unwrap();
            assert!(!original.same_registration_identity(current));
            assert_eq!(
                current.route.session_identity(),
                Some(("codex", PREVIOUS_THREAD))
            );
            assert!(new_binding.unwrap().allows_route(PERSONA, Some(current)));
        });

        fixture.ack_head();
        fixture.assert_claim_hook_used(&calls);
        fixture.assert_held();
        assert_eq!(
            fixture.inner.store.list_wire_delivery_admissions().unwrap(),
            before
        );
    }
}

#[test]
fn retirement_after_advance_leaves_enrolled_tail_held() {
    for engine in [BackendKind::Redb, BackendKind::Ferro] {
        let fixture = Fixture::new(engine);
        let store = &fixture.inner.store;
        let before = store.list_wire_delivery_admissions().unwrap();
        let term = fixture.term.clone();
        let calls = fixture.at_first_claim(move |inner| {
            assert_eq!(
                inner
                    .store
                    .wire_queue_retention(&WireQueueRetentionOp::Retire { term })
                    .unwrap(),
                WireQueueRetentionResult::Applied
            );
        });

        fixture.ack_head();
        fixture.assert_claim_hook_used(&calls);
        fixture.assert_held();
        assert_eq!(store.list_wire_delivery_admissions().unwrap(), before);
        assert_eq!(
            store
                .wire_queue_retention(&WireQueueRetentionOp::Observe {
                    term: fixture.term.clone(),
                    pin: fixture.head.clone(),
                })
                .unwrap(),
            WireQueueRetentionResult::TermMismatch(Some(fixture.term.clone()))
        );
    }
}

#[test]
fn runtime_generation_change_with_unchanged_route_keeps_tail_held() {
    for engine in [BackendKind::Redb, BackendKind::Ferro] {
        let fixture = Fixture::new(engine);
        let store = &fixture.inner.store;
        let before = store.list_wire_delivery_admissions().unwrap();
        let calls = fixture.at_first_claim(|inner| {
            let store = inner.store.as_ref();
            let unchanged_route = lock(&inner.routes).get(PERSONA).unwrap().clone();
            let (binding, before) = hosted_codex_delivery_binding(store, PERSONA).unwrap();
            assert!(
                binding
                    .unwrap()
                    .allows_route(PERSONA, Some(&unchanged_route))
            );
            let before = before.unwrap().head_revision.unwrap();

            tests::set_hosted_codex_assistant(
                store,
                PERSONA,
                NEXT_GENERATION,
                Some(REPLACEMENT_THREAD),
            );

            let (binding, after) = hosted_codex_delivery_binding(store, PERSONA).unwrap();
            assert_ne!(after.unwrap().head_revision.unwrap(), before);
            let routes = lock(&inner.routes);
            let current = routes.get(PERSONA).unwrap();
            assert!(unchanged_route.same_registration_identity(current));
            assert!(!binding.unwrap().allows_route(PERSONA, Some(current)));
        });

        fixture.ack_head();
        fixture.assert_claim_hook_used(&calls);
        fixture.assert_held();
        assert_eq!(store.list_wire_delivery_admissions().unwrap(), before);
    }
}
