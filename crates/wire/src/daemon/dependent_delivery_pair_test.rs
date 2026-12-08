//! Separate process client, real daemon ACK, and a private synthetic native sink.

use std::io::Write;
use std::os::fd::{AsRawFd, RawFd};
use std::{env, fs};

use fl_store::ferrostore::FerroStore;
use fl_store::scheduler_client::{
    AdvanceResult, ClaimPermit, ClaimResult, Enrollment, RetainedAck, SchedulerClient,
    SchedulerClientError,
};
use fl_store::scheduler_process_fixture as fixture;
use serde_json::json;

use super::*;

fn deadline() -> Instant {
    Instant::now() + fixture::DEADLINE
}

pub(super) struct PairedDelivery {
    route: RouteEntry,
    runtime: RevisionId,
    sink: PathBuf,
    lose_reply_fd: Option<RawFd>,
    scheduler: Mutex<PairedScheduler>,
}

struct PairedScheduler {
    client: SchedulerClient,
    ack: Option<(DeliveryReceipt, RetainedAck)>,
    enrolled: BTreeMap<MessageId, Enrollment>,
}

impl PairedScheduler {
    fn retain_ack(&mut self, pin: &WireQueueReceiptPin, receipt: &DeliveryReceipt) -> bool {
        if let Some((retained, _)) = &self.ack {
            return retained == receipt;
        }
        let Ok(AdvanceResult::AckHeld(ack)) = self.client.advance(pin, receipt, deadline()) else {
            return false;
        };
        self.ack = Some((receipt.clone(), ack));
        true
    }

    fn claim(
        &mut self,
        message_id: &MessageId,
    ) -> Result<Option<ClaimPermit>, SchedulerClientError> {
        let Some((_, ack)) = &self.ack else {
            return Ok(None);
        };
        let Some(enrollment) = self.enrolled.remove(message_id) else {
            return Ok(None);
        };
        match self.client.claim_after_ack(enrollment, ack, deadline())? {
            ClaimResult::Claimed(permit) => Ok(Some(permit)),
            ClaimResult::Held(enrollment) => {
                self.enrolled.insert(message_id.clone(), enrollment);
                Ok(None)
            }
            ClaimResult::RuntimeChanged => Ok(None),
        }
    }

    fn assert_younger_held(&mut self) {
        let second = MessageId(seq_iri(fixture::SECOND));
        let before = self.enrolled[&second].evidence().clone();
        assert!(self.claim(&second).unwrap().is_none());
        assert_eq!(self.enrolled[&second].evidence(), &before);
    }
}

impl PairedDelivery {
    fn claim(&self, message_id: &MessageId) -> Option<ClaimPermit> {
        let mut scheduler = lock(&self.scheduler);
        if !scheduler.enrolled.contains_key(message_id) {
            return None;
        }
        if *message_id != MessageId(seq_iri(fixture::FIRST)) {
            return scheduler.claim(message_id).ok().flatten();
        }
        scheduler.assert_younger_held();
        if let Some(raw_fd) = self.lose_reply_fd {
            // SAFETY: the unclosed client in this state owns the descriptor.
            // Disable receive before the genuine Store claim reaches its write.
            assert_eq!(unsafe { libc::shutdown(raw_fd, libc::SHUT_RD) }, 0);
            assert!(matches!(
                scheduler.claim(message_id),
                Err(SchedulerClientError::Io(_))
            ));
            assert!(matches!(
                scheduler.claim(&MessageId(seq_iri(fixture::SECOND))),
                Err(SchedulerClientError::Closed)
            ));
            return None;
        }
        let permit = scheduler.claim(message_id).ok().flatten()?;
        // The older claim exists now, but the worker has not submitted it.
        scheduler.assert_younger_held();
        Some(permit)
    }
}

fn paired_queue<'a>(
    queues: &'a mut BTreeMap<String, RecipientDispatchQueue>,
    recipient: &str,
    paired: &Arc<PairedDelivery>,
) -> Option<&'a mut RecipientDispatchQueue> {
    let queue = queues.get_mut(recipient)?;
    let installed = queue.dependent_delivery.as_ref()?.paired.as_ref()?;
    Arc::ptr_eq(installed, paired).then_some(queue)
}

impl<S: MessageStore + AgentRegistry + Send + Sync + 'static> DaemonInner<S> {
    pub(super) fn paired_delivery(&self, recipient: &str) -> Option<Arc<PairedDelivery>> {
        lock(&self.dispatch_queues)
            .get(recipient)?
            .dependent_delivery
            .as_ref()?
            .paired
            .clone()
    }

    pub(super) fn resume_paired_delivery_after_ack(
        self: &Arc<Self>,
        recipient: &str,
        paired: &Arc<PairedDelivery>,
    ) {
        let (pin, ack) = {
            let _order = lock(&self.enqueue_gate);
            let mut queues = lock(&self.dispatch_queues);
            let Some(queue) = paired_queue(&mut queues, recipient, paired) else {
                return;
            };
            let dependent = queue.dependent_delivery.as_ref().unwrap();
            let Some(ack) = dependent.acknowledged.clone() else {
                return;
            };
            if queue.worker_active || queue.pending.is_empty() {
                return;
            }
            queue.worker_active = true;
            (dependent.predecessor.clone(), ack)
        };
        let authorized = lock(&paired.scheduler).retain_ack(&pin, &ack);
        {
            let _order = lock(&self.enqueue_gate);
            let mut queues = lock(&self.dispatch_queues);
            let Some(queue) = paired_queue(&mut queues, recipient, paired) else {
                return;
            };
            let dependent = queue.dependent_delivery.as_ref().unwrap();
            if !authorized || dependent.acknowledged.as_ref() != Some(&ack) {
                queue.worker_active = false;
                return;
            }
        }
        Arc::clone(self).run_recipient_queue(recipient.to_owned());
    }

    fn with_current_paired_job<R>(
        &self,
        recipient: &str,
        message_id: &MessageId,
        paired: &Arc<PairedDelivery>,
        action: impl FnOnce() -> Option<R>,
    ) -> Option<R> {
        // The cross-process runtime revision is an observation, with no
        // lock spanning Store and the synthetic boundary. Read it outside
        // the existing enqueue/queue/route locks.
        let (Some(binding), Some(runtime)) =
            (self.hosted_codex_delivery_lookup)(self.store.as_ref(), recipient).ok()?
        else {
            return None;
        };
        if runtime.head_revision.as_ref() != Some(&paired.runtime) {
            return None;
        }
        let _order = lock(&self.enqueue_gate);
        let is_current_job = paired_queue(&mut lock(&self.dispatch_queues), recipient, paired)
            .is_some_and(|queue| {
                queue.worker_active
                    && queue.in_flight.as_ref() == Some(message_id)
                    && queue.in_flight_ack.is_none()
            });
        let routes = lock(&self.routes);
        let route = routes.get(recipient)?;
        if !is_current_job
            || !paired.route.same_registration_identity(route)
            || !binding.allows_route(recipient, Some(route))
            || !matches!(&route.route, VendorRoute::Codex { thread_id, .. } if thread_id == fixture::NATIVE_THREAD)
        {
            return None;
        }
        action()
    }

    pub(super) fn dispatch_paired_delivery(
        &self,
        recipient: &str,
        delivery: &QueuedDelivery,
        paired: &Arc<PairedDelivery>,
    ) -> bool {
        let id = &delivery.message_id;
        if self
            .with_current_paired_job(recipient, id, paired, || Some(()))
            .is_none()
        {
            return false;
        }
        let Some(permit) = paired.claim(id) else {
            return false;
        };
        let Ok(Some(message)) = self.store.get_wire_message(id) else {
            return false;
        };
        let Ok(receipts) = self.store.list_wire_receipts(id) else {
            return false;
        };
        let after_read = lock(&self.before_direct_route_admission).take();
        if let Some(intercept) = after_read {
            intercept();
        }
        let Some(receipt) = self.with_current_paired_job(recipient, id, paired, || {
            let enrolled = permit.consume()?;
            let [receipt] = enrolled.receipts.as_slice() else {
                return None;
            };
            if enrolled.message != message || enrolled.receipts != receipts {
                return None;
            }
            if *id == MessageId(seq_iri(fixture::FIRST)) {
                assert!(!paired.sink.exists());
            }
            let mut sink = fs::OpenOptions::new()
                .append(true)
                .create(true)
                .open(&paired.sink)
                .unwrap();
            writeln!(sink, "{id} {}", fixture::NATIVE_THREAD).unwrap();
            Some(receipt.clone())
        }) else {
            return false;
        };
        let Ok(Some(updated)) =
            self.commit_worker_receipt(&receipt, true, DeliveryStatus::Delivered, true, now_at())
        else {
            return false;
        };
        self.notify_subscribers_receipt(&updated);
        updated.status == DeliveryStatus::Delivered && updated.attempts == 1
    }
}

fn interrupt_before_sink(
    inner: &Arc<DaemonInner<FerroStore>>,
    mode: fixture::Mode,
) -> Arc<AtomicUsize> {
    let calls = Arc::new(AtomicUsize::new(0));
    if matches!(
        mode,
        fixture::Mode::Positive | fixture::Mode::LostClaimReply
    ) {
        return calls;
    }
    let weak = Arc::downgrade(inner);
    let invoked = Arc::clone(&calls);
    let previous = lock(&inner.before_direct_route_admission).replace(Box::new(move || {
        let inner = weak.upgrade().unwrap();
        let first = MessageId(seq_iri(fixture::FIRST));
        assert_eq!(invoked.fetch_add(1, Ordering::SeqCst), 0);
        assert_eq!(
            lock(&inner.dispatch_queues)[PERSONA].in_flight.as_ref(),
            Some(&first)
        );
        match mode {
            fixture::Mode::AckBeforeSink => {
                let (response, _) = inner.handle_local_request(LocalRequest::Ack {
                    message_ids: vec![first.clone()],
                    recipient: PERSONA.into(),
                });
                let LocalResponse::Acked { receipts } = response else {
                    panic!("intercepted ACK refused")
                };
                let [receipt] = receipts.as_slice() else {
                    panic!("expected an exact intercepted receipt")
                };
                assert_eq!(receipt.message_id, first);
                assert_eq!(receipt.status, DeliveryStatus::Acked);
                assert_eq!(receipt.attempts, 0);
                assert_eq!(
                    lock(&inner.dispatch_queues)[PERSONA].in_flight_ack.as_ref(),
                    Some(receipt)
                );
            }
            fixture::Mode::RouteBeforeSink => {
                let (binding, _) =
                    hosted_codex_delivery_binding(inner.store.as_ref(), PERSONA).unwrap();
                let mut routes = lock(&inner.routes);
                let original = routes.get(PERSONA).unwrap().clone();
                let binding = binding.unwrap();
                assert!(binding.allows_route(PERSONA, Some(&original)));
                routes.upsert_explicit_with_meta(
                    PERSONA,
                    VendorRoute::Codex {
                        thread_id: fixture::NATIVE_THREAD.into(),
                        cwd: Some(env::current_dir().unwrap()),
                    },
                    now_at(),
                    original.hosted_id.clone(),
                    original.hydration_generation.clone(),
                    true,
                );
                let current = routes.get(PERSONA).unwrap();
                assert!(!original.same_registration_identity(current));
                assert!(binding.allows_route(PERSONA, Some(current)));
            }
            fixture::Mode::RuntimeBeforeSink => {
                use fl_core::ferrowire::hosted_codex_runtime_slug;
                use fl_core::state::{SensitivityPatch, UpsertStateArgs};
                let store = inner.store.as_ref();
                let slug = hosted_codex_runtime_slug(PERSONA);
                let original = store
                    .get_state_by_key(&StateScope::Workspace, StateConcern::Runtime, &slug)
                    .unwrap()
                    .unwrap();
                let updated_at = At::from_unix_millis(original.updated_at.unix_millis() + 1);
                let StatePayload::Runtime(mut runtime) = original.payload else {
                    panic!("expected paired runtime")
                };
                runtime.value["paired_fixture_marker"] = json!(true);
                store
                    .upsert_state(UpsertStateArgs {
                        scope: StateScope::Workspace,
                        slug,
                        sensitivity: SensitivityPatch::Inherit,
                        payload: StatePayload::Runtime(runtime),
                        at: updated_at,
                        by: "paired scheduler fixture".into(),
                    })
                    .unwrap();
                let (binding, runtime) = hosted_codex_delivery_binding(store, PERSONA).unwrap();
                assert_ne!(runtime.unwrap().head_revision, Some(original.head_revision));
                let paired = inner.paired_delivery(PERSONA).unwrap();
                let routes = lock(&inner.routes);
                let route = routes.get(PERSONA).unwrap();
                assert!(paired.route.same_registration_identity(route));
                assert!(binding.unwrap().allows_route(PERSONA, Some(route)));
            }
            _ => unreachable!("fixture mode has no interception"),
        }
    }));
    assert!(previous.is_none());
    calls
}

#[test]
#[ignore = "launched by the private Store/Wire fixture supervisor"]
fn paired_scheduler_wire_child() {
    // SAFETY: this ignored child selector is launched by the paired fixture
    // supervisor, which passes its two private descriptor ends exactly once.
    let (fd, mut control) = unsafe { fixture::inherited() };
    let raw_fd = fd.as_raw_fd();
    let mut client = SchedulerClient::from_inherited_fd(fd, fixture::term()).unwrap();
    let directory = env::current_dir().unwrap();
    let tmp = tempfile::tempdir().unwrap();
    let owner_path = tmp.path().join(fixture::OWNER_PATH);
    let mut rendezvous = tempfile::NamedTempFile::new_in(&directory).unwrap();
    rendezvous
        .write_all(owner_path.as_os_str().as_encoded_bytes())
        .unwrap();
    rendezvous
        .persist_noclobber(directory.join(fixture::OWNER_RENDEZVOUS))
        .unwrap();
    let mode = control.ready();
    let sink = directory.join(fixture::SINK_PATH);
    assert!(owner_path.exists() && !sink.exists());
    let _owner_socket = crate::test_isolation::register_unix_socket(&owner_path).unwrap();
    let store =
        Arc::new(FerroStore::connect_uri(&format!("unix://{}", owner_path.display())).unwrap());
    let mut inner = tests::rig_inner(
        &tmp,
        Arc::clone(&store),
        hosted_reference::<FerroStore>,
        crate::hosted_recovery_notice::attach_to_local_inbox,
    );
    Arc::get_mut(&mut inner)
        .unwrap()
        .hosted_codex_delivery_lookup = hosted_codex_delivery_binding;
    assert_eq!(fixture::PERSONA, PERSONA);
    tests::set_hosted_codex_assistant(
        store.as_ref(),
        PERSONA,
        GENERATION,
        Some(fixture::NATIVE_THREAD),
    );
    register_fixture_route(&inner, fixture::NATIVE_THREAD, GENERATION);
    let (binding, runtime) = hosted_codex_delivery_binding(store.as_ref(), PERSONA).unwrap();
    let route = lock(&inner.routes).get(PERSONA).unwrap().clone();
    assert!(binding.unwrap().allows_route(PERSONA, Some(&route)));
    let runtime = runtime.unwrap().head_revision.unwrap();
    let [head]: [fl_core::wire_queue_retention::WireQueueStartupHead; 1] =
        client.begin(deadline()).unwrap().try_into().unwrap();
    assert_eq!(head.pin.message_id, MessageId(seq_iri(fixture::HEAD)));
    assert_eq!(head.pin.lane, PERSONA);
    let queued_at = now_at();
    let first = client
        .enroll(
            &args(fixture::FIRST, "first enrolled"),
            &queued_at,
            &runtime,
            deadline(),
        )
        .unwrap();
    let second = client
        .enroll(
            &args(fixture::SECOND, "second enrolled"),
            &queued_at,
            &runtime,
            deadline(),
        )
        .unwrap();
    assert!(head.pin.message_seq < first.evidence().message_seq);
    assert!(first.evidence().message_seq < second.evidence().message_seq);
    let pending = [&first, &second]
        .into_iter()
        .map(|enrolled| {
            QueuedDelivery::new(enrolled.evidence().message.id.clone(), queued_at.clone())
        })
        .collect();
    let paired = Arc::new(PairedDelivery {
        route: route.clone(),
        runtime,
        sink: sink.clone(),
        lose_reply_fd: (mode == fixture::Mode::LostClaimReply).then_some(raw_fd),
        scheduler: Mutex::new(PairedScheduler {
            client,
            ack: None,
            enrolled: [first, second]
                .into_iter()
                .map(|enrolled| (enrolled.evidence().message.id.clone(), enrolled))
                .collect(),
        }),
    });
    lock(&inner.dispatch_queues).insert(
        PERSONA.into(),
        RecipientDispatchQueue {
            pending,
            dependent_delivery: Some(DependentDelivery {
                term: fixture::term(),
                predecessor: head.pin.clone(),
                acknowledged: None,
                advanced: false,
                route,
                enrolled: BTreeMap::new(),
                submissions: Submissions::default(),
                paired: Some(Arc::clone(&paired)),
            }),
            ..Default::default()
        },
    );
    let interceptions = interrupt_before_sink(&inner, mode);
    let (response, _) = tests::assert_no_ordinary_transport(|| {
        inner.handle_local_request(LocalRequest::Ack {
            message_ids: vec![head.pin.message_id.clone()],
            recipient: PERSONA.into(),
        })
    });
    let LocalResponse::Acked { receipts } = response else {
        panic!("exact daemon ACK refused")
    };
    assert_eq!(receipts.len(), 1);
    assert_eq!(lock(&paired.scheduler).ack.as_ref().unwrap().0, receipts[0]);
    let intercepted = !matches!(
        mode,
        fixture::Mode::Positive | fixture::Mode::LostClaimReply
    );
    assert_eq!(
        interceptions.load(Ordering::SeqCst),
        usize::from(intercepted)
    );
    assert!(lock(&inner.before_direct_route_admission).is_none());
    if intercepted {
        let scheduler = lock(&paired.scheduler);
        assert_eq!(scheduler.enrolled.len(), 1);
        assert!(
            scheduler
                .enrolled
                .contains_key(&MessageId(seq_iri(fixture::SECOND)))
        );
    } else {
        assert!(lock(&paired.scheduler).enrolled.is_empty());
    }

    match mode {
        fixture::Mode::Positive => {
            assert!(!lock(&inner.dispatch_queues).contains_key(PERSONA));
            assert_eq!(fs::read_to_string(sink).unwrap().lines().count(), 2);
            drop(inner);
            drop(store);
            let paired = Arc::try_unwrap(paired)
                .unwrap_or_else(|_| panic!("worker retained the paired state"));
            let scheduler = paired.scheduler.into_inner().unwrap();
            scheduler.client.retire(deadline()).unwrap();
        }
        _ => {
            assert!(tests::assert_no_ordinary_transport(|| {
                inner.resume_queue_guard_after_ack(PERSONA)
            }));
            let queues = lock(&inner.dispatch_queues);
            let queue = &queues[PERSONA];
            assert!(!queue.worker_active && queue.in_flight.is_none());
            let pending = queue
                .pending
                .iter()
                .map(|job| job.message_id.clone())
                .collect::<Vec<_>>();
            assert_eq!(
                pending,
                [
                    MessageId(seq_iri(fixture::FIRST)),
                    MessageId(seq_iri(fixture::SECOND))
                ]
            );
            assert!(!sink.exists());
        }
    }
    control.report(json!({"phase": "done", "mode": mode, "lost_claim_reply": mode == fixture::Mode::LostClaimReply}));
}
