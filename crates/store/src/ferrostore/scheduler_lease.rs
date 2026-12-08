//! Private disk ownership for a scheduler hosted by the serving Store.

#[path = "scheduler_protocol.rs"]
mod protocol;

use std::ffi::{CString, OsStr, OsString};
use std::fs::{File, OpenOptions, TryLockError};
use std::io;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, TryLockError as MutexTryLockError};

use crate::private::verify_private_lock;
use fl_core::StoreError;
use fl_core::at::At;
use fl_core::ferrowire::{DeliveryReceipt, SendWireArgs, WireMessage};
use fl_core::ids::RevisionId;
use fl_core::wire_queue_retention::{
    WireQueueReceiptPin, WireQueueRetentionOp, WireQueueRetentionResult, WireQueueTailClaim,
    WireQueueTailClaimReply,
};

use super::traits_wire::{
    SchedulerClaimAfterAck, SchedulerEnrolledSend, observe_wire_retention, plan_wire_retention,
};
use super::{Descriptor, Disk, FerroStore, FileId, HeldFlock, Inner, Txn, doc, group, server};

// Bound the entire reply independently of the number of startup heads.
const RETENTION_REPLY_BYTES: usize = 1 << 20;

#[derive(Debug, thiserror::Error)]
pub(super) enum SchedulerLeaseError {
    #[error("scheduler ownership requires the serving disk FerroStore")]
    UnsupportedStore,
    #[error("workspace scheduler lease is busy; retry")]
    Busy,
    #[error("workspace scheduler binding is unavailable")]
    BindingLost,
    #[error("workspace scheduler term is unavailable")]
    TermLost,
    #[error("workspace scheduler startup requires a fresh term")]
    TermAlreadyStarted,
    #[error("workspace scheduler retention requires a Store without a SyncAdapter")]
    AdapterAttached,
    #[error("operation is unavailable through the scheduler retention mutation bridge")]
    UnsupportedRetentionOperation,
    #[error("workspace scheduler retention reply exceeds its frame budget")]
    ReplyBudget(#[source] serde_json::Error),
    #[error("workspace scheduler retention may have committed: {0}")]
    MutationUncertain(#[source] Box<SchedulerLeaseError>),
    #[error("workspace scheduler lease: {0}")]
    Io(#[from] io::Error),
    #[error("workspace scheduler Store: {0}")]
    Store(#[from] StoreError),
}

/// Hold this on the private server scheduler connection until its transport workers exit.
/// The pathname persists after drop so later owners contend on the same sidecar inode.
pub(super) struct SchedulerLease {
    store: Arc<FerroStore>,
    namespace: Namespace,
    live: Arc<AtomicBool>,
}

#[cfg(test)]
#[derive(Clone, Copy, PartialEq, Eq)]
enum MutationBoundary {
    BeforePublish,
    AfterPublish,
}

impl SchedulerLease {
    pub(super) fn acquire(store: Arc<FerroStore>) -> Result<Self, SchedulerLeaseError> {
        store.refuse_reentry()?;
        let Inner::Disk(disk) = &store.inner else {
            return Err(SchedulerLeaseError::UnsupportedStore);
        };
        let mut write = disk.write.try_lock().map_err(write_lock_error)?;
        disk.poison.check()?;
        if write
            .scheduler_lease
            .as_ref()
            .is_some_and(|lease| lease.load(Ordering::Acquire))
        {
            return Err(SchedulerLeaseError::Busy);
        }

        // Inspect the Store's existing writer. The ordinary writable reopen path can adopt
        // a replacement file so it is inappropriate when establishing scheduler ownership.
        let locked = try_data_flock(&write)?;
        let namespace = Namespace::acquire(&disk.path, locked.id)?;
        let live = Arc::new(AtomicBool::new(true));
        write.scheduler_lease = Some(Arc::clone(&live));
        drop(locked);
        drop(write);
        Ok(Self {
            store,
            namespace,
            live,
        })
    }

    /// Run with the actual live Store writer locked. The body must use this locked
    /// descriptor directly and must not enter ordinary group-commit or Store APIs.
    /// A failed post-check withholds the result even if the body has already committed.
    pub(super) fn with_live_disk<T>(
        &self,
        body: impl FnOnce(&Disk, &HeldFlock) -> Result<T, SchedulerLeaseError>,
    ) -> Result<T, SchedulerLeaseError> {
        self.store.refuse_reentry()?;
        let Inner::Disk(disk) = &self.store.inner else {
            return Err(self.lost());
        };
        let _gate = self
            .store
            .commit_gate
            .try_lock()
            .map_err(|error| match error {
                MutexTryLockError::WouldBlock => SchedulerLeaseError::Busy,
                MutexTryLockError::Poisoned(_) => self.lost(),
            })?;
        let mut write = disk.write.try_lock().map_err(|error| match error {
            MutexTryLockError::WouldBlock => SchedulerLeaseError::Busy,
            MutexTryLockError::Poisoned(_) => self.lost(),
        })?;
        if !self.live.load(Ordering::Acquire)
            || !write
                .scheduler_lease
                .as_ref()
                .is_some_and(|other| Arc::ptr_eq(&self.live, other))
        {
            return Err(self.lost());
        }
        disk.poison.check().inspect_err(|_| {
            self.lost();
        })?;
        let locked = try_data_flock(&write)?;
        self.verify(&locked)?;
        if !write.name_durable {
            disk.ensure_write_name_durable(&mut write)
                .inspect_err(|_| {
                    self.lost();
                })?;
            self.verify(&locked)?;
        }
        let result = {
            let _body = self.store.enter_body();
            body(disk, &locked)
        };
        self.verify(&locked)?;
        result
    }

    pub(super) fn mutate_retention(
        &self,
        op: &WireQueueRetentionOp,
    ) -> Result<WireQueueRetentionResult, SchedulerLeaseError> {
        self.mutate_retention_with(
            op,
            u64::MAX,
            RETENTION_REPLY_BYTES,
            false,
            #[cfg(test)]
            |_| {},
        )
    }

    fn mutate_retention_for_protocol(
        &self,
        op: &WireQueueRetentionOp,
        id: u64,
        reply_budget: usize,
    ) -> Result<WireQueueRetentionResult, SchedulerLeaseError> {
        self.mutate_retention_with(
            op,
            id,
            reply_budget.min(RETENTION_REPLY_BYTES),
            matches!(op, WireQueueRetentionOp::BeginWithHeads { .. }),
            #[cfg(test)]
            |_| {},
        )
    }

    fn mutate_retention_with(
        &self,
        op: &WireQueueRetentionOp,
        id: u64,
        reply_budget: usize,
        require_fresh: bool,
        #[cfg(test)] at_boundary: impl Fn(MutationBoundary),
    ) -> Result<WireQueueRetentionResult, SchedulerLeaseError> {
        match op {
            WireQueueRetentionOp::BeginWithHeads { .. }
            | WireQueueRetentionOp::Pin { .. }
            | WireQueueRetentionOp::Advance { .. }
            | WireQueueRetentionOp::Forget { .. }
            | WireQueueRetentionOp::Retire { .. } => {}
            WireQueueRetentionOp::Begin { .. } | WireQueueRetentionOp::Observe { .. } => {
                return Err(SchedulerLeaseError::UnsupportedRetentionOperation);
            }
        }
        let _unadapted = self
            .store
            .begin_unadapted_remote_write()
            .ok_or(SchedulerLeaseError::AdapterAttached)?;
        let mut publish_entered = false;
        let result = self.with_live_disk(|disk, held| {
            let (index, base) = disk.refresh(held.file(), held.id)?;
            let mut txn = Txn::new(Arc::clone(&base.state));
            let plan = plan_wire_retention(&txn, op)?;
            if require_fresh
                && !plan.changes_state()
                && matches!(&plan.result, WireQueueRetentionResult::StartupHeads(_))
            {
                return Err(SchedulerLeaseError::TermAlreadyStarted);
            }
            server::check_unix_reply_for_id(id, &plan.result, reply_budget)
                .map_err(SchedulerLeaseError::ReplyBudget)?;
            let result = plan.stage(&mut txn)?;
            if let Some(staged) = txn.finish_disk()? {
                group::publish_scheduler_retention(disk, held, (index, base), staged, || {
                    #[cfg(test)]
                    at_boundary(MutationBoundary::BeforePublish);
                    self.verify(held)?;
                    publish_entered = true;
                    Ok(())
                })
                .inspect_err(|_| {
                    if publish_entered {
                        self.lost();
                    }
                })?;
                #[cfg(test)]
                at_boundary(MutationBoundary::AfterPublish);
            }
            Ok(result)
        });
        match result {
            Err(error) if publish_entered => {
                Err(SchedulerLeaseError::MutationUncertain(Box::new(error)))
            }
            result => result,
        }
    }

    fn enrolled_send_for_protocol(
        &self,
        args: &SendWireArgs,
        queued_at: &At,
        term: &RevisionId,
        runtime_revision: &RevisionId,
        id: u64,
        reply_budget: usize,
    ) -> Result<Vec<u8>, SchedulerLeaseError> {
        #[derive(serde::Serialize)]
        struct EnrollmentReply<'a> {
            message: &'a WireMessage,
            message_seq: u64,
            receipts: &'a [DeliveryReceipt],
        }

        let _unadapted = self
            .store
            .begin_unadapted_remote_write()
            .ok_or(SchedulerLeaseError::AdapterAttached)?;
        let mut publish_entered = false;
        let result = self.with_live_disk(|disk, held| {
            let (index, base) = disk.refresh(held.file(), held.id)?;
            let mut txn = Txn::new(Arc::clone(&base.state));
            let send = SchedulerEnrolledSend::prepare(
                &mut txn,
                &self.store.label,
                args,
                queued_at,
                term,
                runtime_revision,
            )?;
            let reply = EnrollmentReply {
                message: &send.enrollment.message,
                message_seq: send.enrollment.message_seq,
                receipts: &send.enrollment.receipts,
            };
            let reply_budget = reply_budget.min(RETENTION_REPLY_BYTES);
            server::check_unix_reply_for_id(id, &reply, reply_budget)
                .map_err(SchedulerLeaseError::ReplyBudget)?;
            let reply = serde_json::to_vec(&server::unix_success_reply(id, reply))
                .map_err(SchedulerLeaseError::ReplyBudget)?;
            let staged = txn
                .finish_disk()?
                .ok_or_else(|| crate::backend("scheduler send did not stage its exact writes"))?;
            group::publish_scheduler_enrolled_send(
                disk,
                held,
                (index, base),
                staged,
                &send,
                || {
                    self.verify(held)?;
                    publish_entered = true;
                    Ok(())
                },
            )
            .inspect_err(|_| {
                if publish_entered {
                    self.lost();
                }
            })?;
            Ok(reply)
        });
        match result {
            Err(error) if publish_entered => {
                Err(SchedulerLeaseError::MutationUncertain(Box::new(error)))
            }
            result => result,
        }
    }

    fn claim_after_ack_for_protocol(
        &self,
        claim: &SchedulerClaimAfterAck,
        id: u64,
        reply_budget: usize,
    ) -> Result<(Vec<u8>, bool), SchedulerLeaseError> {
        let _unadapted = self
            .store
            .begin_unadapted_remote_write()
            .ok_or(SchedulerLeaseError::AdapterAttached)?;
        let mut publish_entered = false;
        let result = self.with_live_disk(|disk, held| {
            let (index, base) = disk.refresh(held.file(), held.id)?;
            let mut txn = Txn::new(Arc::clone(&base.state));
            let outcome = claim.stage(&mut txn, &self.store.label)?;
            let issued = outcome == WireQueueTailClaim::Claimed;
            let outcome = WireQueueTailClaimReply::from(outcome);
            let reply_budget = reply_budget.min(RETENTION_REPLY_BYTES);
            server::check_unix_reply_for_id(id, outcome, reply_budget)
                .map_err(SchedulerLeaseError::ReplyBudget)?;
            let reply = serde_json::to_vec(&server::unix_success_reply(id, outcome))
                .map_err(SchedulerLeaseError::ReplyBudget)?;
            match (issued, txn.finish_disk()?) {
                (true, Some(staged)) => {
                    group::publish_scheduler_claim_after_ack(
                        disk,
                        held,
                        (index, base),
                        staged,
                        claim,
                        || {
                            self.verify(held)?;
                            publish_entered = true;
                            Ok(())
                        },
                    )
                    .inspect_err(|_| {
                        if publish_entered {
                            self.lost();
                        }
                    })?;
                }
                (false, None) => {}
                _ => {
                    return Err(crate::backend("scheduler claim staged inconsistent writes").into());
                }
            }
            Ok((reply, issued))
        });
        match result {
            Err(error) if publish_entered => {
                Err(SchedulerLeaseError::MutationUncertain(Box::new(error)))
            }
            result => result,
        }
    }

    pub(super) fn observe_retention(
        &self,
        term: &RevisionId,
        pin: &WireQueueReceiptPin,
    ) -> Result<WireQueueRetentionResult, SchedulerLeaseError> {
        self.observe_retention_for_protocol(term, pin, u64::MAX, RETENTION_REPLY_BYTES)
    }

    fn observe_retention_for_protocol(
        &self,
        term: &RevisionId,
        pin: &WireQueueReceiptPin,
        id: u64,
        reply_budget: usize,
    ) -> Result<WireQueueRetentionResult, SchedulerLeaseError> {
        let _unadapted = self
            .store
            .begin_unadapted_remote_write()
            .ok_or(SchedulerLeaseError::AdapterAttached)?;
        self.with_live_disk(|disk, held| {
            let (_, base) = disk.refresh(held.file(), held.id)?;
            let txn = Txn::new(Arc::clone(&base.state));
            let result = observe_wire_retention(&txn, term, pin)?;
            server::check_unix_reply_for_id(id, &result, reply_budget.min(RETENTION_REPLY_BYTES))
                .map_err(SchedulerLeaseError::ReplyBudget)?;
            Ok(result)
        })
    }

    fn check_retention_epoch(
        &self,
        term: &RevisionId,
        active: bool,
    ) -> Result<(), SchedulerLeaseError> {
        let _unadapted = self
            .store
            .begin_unadapted_remote_write()
            .ok_or(SchedulerLeaseError::AdapterAttached)?;
        self.with_live_disk(|disk, held| {
            let (_, base) = disk.refresh(held.file(), held.id)?;
            if doc::wire_retention_matches_epoch(&base.state, term, active)? {
                Ok(())
            } else {
                self.lost();
                Err(SchedulerLeaseError::TermLost)
            }
        })
    }

    fn verify(&self, locked: &HeldFlock) -> Result<(), SchedulerLeaseError> {
        self.namespace.verify(locked.id).inspect_err(|_| {
            self.lost();
        })
    }

    fn lost(&self) -> SchedulerLeaseError {
        self.live.store(false, Ordering::Release);
        SchedulerLeaseError::BindingLost
    }
}

impl Drop for SchedulerLease {
    fn drop(&mut self) {
        self.live.store(false, Ordering::Release);
    }
}

fn write_lock_error<T>(error: MutexTryLockError<T>) -> SchedulerLeaseError {
    match error {
        MutexTryLockError::WouldBlock => SchedulerLeaseError::Busy,
        MutexTryLockError::Poisoned(_) => SchedulerLeaseError::BindingLost,
    }
}

fn try_data_flock(write: &Descriptor) -> Result<HeldFlock, SchedulerLeaseError> {
    if !write.file.try_lock_exclusive()? {
        return Err(SchedulerLeaseError::Busy);
    }
    Ok(HeldFlock {
        file: Arc::clone(&write.file),
        id: write.id,
    })
}

/// Own the checked parent and scheduler inode. Do not hold the initial Store inode
/// for the lease lifetime because the serving Store may replace it during compaction.
struct Namespace {
    path: PathBuf,
    parent: File,
    lock_name: OsString,
    lock: File,
}

impl Namespace {
    fn acquire(path: &Path, expected: FileId) -> Result<Self, SchedulerLeaseError> {
        let (parent_path, store_name) = path_parts(path)?;
        let parent = open_parent(parent_path)?;
        verify_store(&parent, store_name, expected)?;
        let mut lock_name = store_name.to_owned();
        lock_name.push(".wire-scheduler.lock");
        let lock = open_child(
            &parent,
            &lock_name,
            libc::O_RDWR | libc::O_CREAT | libc::O_NONBLOCK,
            0o600,
        )?;
        verify_private_lock(&parent_path.join(&lock_name), &lock)?;
        match lock.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Err(SchedulerLeaseError::Busy),
            Err(TryLockError::Error(error)) => return Err(error.into()),
        }
        let namespace = Self {
            path: path.to_path_buf(),
            parent,
            lock_name,
            lock,
        };
        namespace.verify(expected)?;
        Ok(namespace)
    }

    fn verify(&self, expected: FileId) -> Result<(), SchedulerLeaseError> {
        let (parent_path, store_name) = path_parts(&self.path)?;
        let parent = open_parent(parent_path)?;
        if file_id(&parent)? != file_id(&self.parent)? {
            return Err(SchedulerLeaseError::BindingLost);
        }
        verify_store(&parent, store_name, expected)?;
        let named_lock = open_child(&parent, &self.lock_name, libc::O_PATH, 0)?;
        if file_id(&named_lock)? != file_id(&self.lock)? {
            return Err(SchedulerLeaseError::BindingLost);
        }
        verify_private_lock(&parent_path.join(&self.lock_name), &self.lock)?;
        Ok(())
    }
}

impl Drop for Namespace {
    fn drop(&mut self) {
        // Release even if a child inherited a descriptor before exec.
        let _ = self.lock.unlock();
    }
}

fn path_parts(path: &Path) -> Result<(&Path, &OsStr), SchedulerLeaseError> {
    if path.canonicalize()?.as_path() != path {
        return Err(SchedulerLeaseError::BindingLost);
    }
    Ok((
        path.parent().ok_or(SchedulerLeaseError::BindingLost)?,
        path.file_name().ok_or(SchedulerLeaseError::BindingLost)?,
    ))
}

fn open_parent(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_PATH | libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
}

fn open_child(parent: &File, name: &OsStr, flags: libc::c_int, mode: u64) -> io::Result<File> {
    let name = CString::new(name.as_bytes())?;
    // SAFETY: a zeroed open_how is the kernel's documented default.
    let mut how: libc::open_how = unsafe { std::mem::zeroed() };
    how.flags = (flags | libc::O_NOFOLLOW | libc::O_CLOEXEC) as u64;
    how.mode = mode;
    // NO_XDEV also rejects a mount overlaying the Store file or just the lock file.
    // Failure, including a kernel without openat2, has no alternate open path.
    how.resolve = libc::RESOLVE_NO_XDEV | libc::RESOLVE_NO_SYMLINKS | libc::RESOLVE_BENEATH;
    // SAFETY: the directory descriptor and both pointers remain valid for the syscall.
    let result = unsafe {
        libc::syscall(
            libc::SYS_openat2,
            parent.as_raw_fd(),
            name.as_ptr(),
            std::ptr::from_ref(&how),
            std::mem::size_of_val(&how),
        )
    };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: openat2 returned a fresh owned file descriptor on success.
    Ok(unsafe { File::from_raw_fd(result as libc::c_int) })
}

fn verify_store(parent: &File, name: &OsStr, expected: FileId) -> Result<(), SchedulerLeaseError> {
    let file = open_child(parent, name, libc::O_PATH, 0)?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || metadata.nlink() != 1 || (metadata.dev(), metadata.ino()) != expected
    {
        return Err(SchedulerLeaseError::BindingLost);
    }
    Ok(())
}

fn file_id(file: &File) -> io::Result<FileId> {
    let metadata = file.metadata()?;
    Ok((metadata.dev(), metadata.ino()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ferrostore::{FerroStoreServer, SyncAdapter, SyncBatch, SyncMode, doc};
    use fl_core::at::At;
    use fl_core::ferrowire::{
        DeliveryReceipt, DeliveryStatus, MessageKind, MessageUrgency, SendWireArgs, WireAddress,
        WireQueueGuardArm, WireQueueGuardQuery,
    };
    use fl_core::ids::{MessageId, seq_iri};
    use fl_core::store::MessageStore;
    use fl_core::wire_queue_retention::{
        WireQueueRetentionOp as Op, WireQueueRetentionResult as Outcome,
    };
    use serde_json::json;
    use std::fs;

    fn lease_path(path: &Path) -> PathBuf {
        let mut name = path.as_os_str().to_owned();
        name.push(".wire-scheduler.lock");
        name.into()
    }

    pub(super) fn fixture() -> (tempfile::TempDir, PathBuf, Arc<FerroStore>) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.fls");
        let store = Arc::new(FerroStore::open(&path).unwrap());
        (dir, path, store)
    }

    fn observed(lease: &SchedulerLease) -> Result<FileId, SchedulerLeaseError> {
        lease.with_live_disk(|_, locked| Ok(locked.id))
    }

    pub(super) fn guarded_receipt(store: &FerroStore, recipient: &str, id: u64) -> DeliveryReceipt {
        let (_, mut receipts) = store
            .send_wire(SendWireArgs {
                id: Some(MessageId(seq_iri(id))),
                sender_id: None,
                sender_name: "sender".into(),
                sender_host: None,
                to: WireAddress::AgentName(recipient.into()),
                kind: MessageKind::Mail,
                urgency: MessageUrgency::Normal,
                durable: false,
                subject: "retention fixture".into(),
                body: "test message".into(),
                reply_to: None,
                thread_id: None,
                deadline_at: None,
                at: At::from_unix_millis(10),
            })
            .unwrap();
        let receipt = receipts.remove(0);
        assert_eq!(
            store.arm_wire_queue_guard(&receipt, true).unwrap(),
            WireQueueGuardArm::Armed
        );
        receipt
    }

    fn begin(term: &RevisionId) -> Op {
        Op::BeginWithHeads {
            previous: None,
            term: term.clone(),
        }
    }

    #[test]
    fn scheduler_retention_publishes_exact_transitions_and_observes_without_wal() {
        let (_dir, path, store) = fixture();
        let lease = SchedulerLease::acquire(store.clone()).unwrap();
        let term = RevisionId(seq_iri(41));
        let original_seq = store.last_seq().unwrap();
        assert_eq!(
            lease.mutate_retention(&begin(&term)).unwrap(),
            Outcome::Inactive
        );
        assert_eq!(store.last_seq().unwrap(), original_seq);
        assert!(matches!(
            lease.mutate_retention(&Op::Begin {
                previous: None,
                term: term.clone()
            }),
            Err(SchedulerLeaseError::UnsupportedRetentionOperation)
        ));

        let first = guarded_receipt(&store, "recipient", 42);
        let next = guarded_receipt(&store, "recipient", 43);
        let baseline = store.last_seq().unwrap();
        let startup = lease.mutate_retention(&begin(&term)).unwrap();
        let Outcome::StartupHeads(heads) = &startup else {
            panic!("missing startup heads");
        };
        assert_eq!(heads.len(), 1);
        let head = &heads[0];
        assert_eq!(head.evidence.receipt, first);
        assert_eq!(lease.mutate_retention(&begin(&term)).unwrap(), startup);
        assert_eq!(
            lease.observe_retention(&term, &head.pin).unwrap(),
            Outcome::ExactReceipt(head.evidence.clone())
        );
        assert!(matches!(
            lease.mutate_retention(&Op::Observe {
                term: term.clone(),
                pin: head.pin.clone()
            }),
            Err(SchedulerLeaseError::UnsupportedRetentionOperation)
        ));
        assert_eq!(store.last_seq().unwrap(), baseline + 1);

        store
            .update_wire_receipt_for_recipient_id(
                &first.message_id,
                &first.recipient_id,
                DeliveryStatus::Acked,
                false,
                At::from_unix_millis(12),
            )
            .unwrap()
            .unwrap();
        let before_advance = store.last_seq().unwrap();
        let Outcome::Advanced { pin, evidence } = lease
            .mutate_retention(&Op::Advance {
                term: term.clone(),
                pin: head.pin.clone(),
            })
            .unwrap()
        else {
            panic!("expected a reserved successor");
        };
        assert_eq!(evidence.receipt, next);
        assert_eq!(
            lease.observe_retention(&term, &head.pin).unwrap(),
            Outcome::Missing
        );
        assert_eq!(
            lease.observe_retention(&term, &pin).unwrap(),
            Outcome::ExactReceipt(evidence)
        );
        assert_eq!(store.last_seq().unwrap(), before_advance + 1);

        let other = guarded_receipt(&store, "other", 44);
        let other_evidence = store
            .wire_queue_guard_evidence(&WireQueueGuardQuery::Exact {
                recipient_id: other.recipient_id.clone(),
                message_id: other.message_id.clone(),
            })
            .unwrap()
            .remove(0);
        let other_pin = WireQueueReceiptPin::from_evidence("other".into(), &other_evidence);
        let before_pin = store.last_seq().unwrap();
        assert_eq!(
            lease
                .mutate_retention(&Op::Pin {
                    term: term.clone(),
                    pin: other_pin.clone(),
                    expected: other
                })
                .unwrap(),
            Outcome::ExactReceipt(other_evidence)
        );
        assert_eq!(
            lease
                .mutate_retention(&Op::Forget {
                    term: term.clone(),
                    pin: other_pin
                })
                .unwrap(),
            Outcome::Applied
        );
        assert_eq!(store.last_seq().unwrap(), before_pin + 2);
        drop(lease);
        drop(store);

        let reopened = Arc::new(FerroStore::open(&path).unwrap());
        let lease = SchedulerLease::acquire(reopened.clone()).unwrap();
        assert!(matches!(
            lease.observe_retention(&term, &pin).unwrap(),
            Outcome::ExactReceipt(_)
        ));
        assert_eq!(reopened.last_seq().unwrap(), before_pin + 2);
        assert_eq!(
            lease
                .mutate_retention(&Op::Retire { term: term.clone() })
                .unwrap(),
            Outcome::Applied
        );
        assert_eq!(reopened.last_seq().unwrap(), before_pin + 3);
        assert_eq!(
            lease.observe_retention(&term, &pin).unwrap(),
            Outcome::TermMismatch(Some(term))
        );
    }

    #[test]
    fn scheduler_retention_checks_the_full_reply_before_writing() {
        let (_dir, _path, store) = fixture();
        guarded_receipt(&store, "recipient", 51);
        let lease = SchedulerLease::acquire(store.clone()).unwrap();
        let op = begin(&RevisionId(seq_iri(50)));
        let seq = store.last_seq().unwrap();
        let expected = store
            .with_read(|txn| Ok(plan_wire_retention(txn, &op)?.result))
            .unwrap();
        let full_size =
            serde_json::to_vec(&json!({ "id": u64::MAX, "ok": true, "result": expected }))
                .unwrap()
                .len();
        assert!(matches!(
            lease.mutate_retention_with(&op, u64::MAX, full_size - 1, false, |_| panic!(
                "unexpected publish"
            )),
            Err(SchedulerLeaseError::ReplyBudget(_))
        ));
        assert_eq!(store.last_seq().unwrap(), seq);
        assert_eq!(
            store
                .get_doc(doc::WIRE_QUEUE_RETENTION, doc::WIRE_QUEUE_RETENTION_STATE)
                .unwrap(),
            None
        );
        assert_eq!(
            lease
                .mutate_retention_with(&op, u64::MAX, full_size, false, |_| {})
                .unwrap(),
            expected
        );
    }

    struct NoSyncCallbacks;

    impl SyncAdapter for NoSyncCallbacks {
        fn name(&self) -> &str {
            "scheduler-retention-test"
        }

        fn on_commit(&self, _batch: &SyncBatch) -> Result<(), StoreError> {
            panic!("scheduler retention must never call the adapter")
        }
    }

    #[test]
    fn scheduler_retention_excludes_adapter_attachment_until_after_publication() {
        let (_dir, _path, store) = fixture();
        guarded_receipt(&store, "recipient", 61);
        let lease = SchedulerLease::acquire(store.clone()).unwrap();
        let term = RevisionId(seq_iri(60));
        let attach =
            || store.attach_sync_adapter(SyncMode::WriteThrough, Arc::new(NoSyncCallbacks));
        attach().unwrap();
        assert!(matches!(
            lease.mutate_retention(&begin(&term)),
            Err(SchedulerLeaseError::AdapterAttached)
        ));
        store.detach_sync_adapter().unwrap();

        let Outcome::StartupHeads(heads) = lease
            .mutate_retention_with(
                &begin(&term),
                u64::MAX,
                RETENTION_REPLY_BYTES,
                false,
                |_| {
                    std::thread::scope(|scope| {
                        assert!(scope.spawn(attach).join().unwrap().is_err())
                    });
                },
            )
            .unwrap()
        else {
            panic!("expected a startup reservation");
        };
        attach().unwrap();
        assert!(matches!(
            lease.observe_retention(&term, &heads[0].pin),
            Err(SchedulerLeaseError::AdapterAttached)
        ));
    }

    #[test]
    fn scheduler_retention_distinguishes_binding_loss_before_and_after_publish() {
        for boundary in [
            MutationBoundary::BeforePublish,
            MutationBoundary::AfterPublish,
        ] {
            let (dir, path, store) = fixture();
            guarded_receipt(&store, "recipient", 71);
            let lease = SchedulerLease::acquire(store.clone()).unwrap();
            let seq = store.last_seq().unwrap();
            let op = begin(&RevisionId(seq_iri(70)));
            let sidecar = lease_path(&path);
            let error = lease
                .mutate_retention_with(&op, u64::MAX, RETENTION_REPLY_BYTES, false, |phase| {
                    if phase == boundary {
                        fs::rename(&sidecar, dir.path().join("old.lock")).unwrap();
                        OpenOptions::new()
                            .write(true)
                            .create_new(true)
                            .mode(0o600)
                            .open(&sidecar)
                            .unwrap();
                    }
                })
                .unwrap_err();
            let reopened = FerroStore::open(&path).unwrap();
            match boundary {
                MutationBoundary::BeforePublish => {
                    assert!(matches!(error, SchedulerLeaseError::BindingLost));
                    assert_eq!(reopened.last_seq().unwrap(), seq);
                }
                MutationBoundary::AfterPublish => {
                    assert!(matches!(
                        error,
                        SchedulerLeaseError::MutationUncertain(cause) if matches!(*cause, SchedulerLeaseError::BindingLost)
                    ));
                    assert_eq!(reopened.last_seq().unwrap(), seq + 1);
                }
            }
            assert!(matches!(
                lease.mutate_retention(&op),
                Err(SchedulerLeaseError::BindingLost)
            ));
        }
    }

    #[test]
    fn scheduler_lease_refuses_a_preopened_detached_store() {
        let (dir, path, store) = fixture();
        let original = dir.path().join("detached.fls");
        let version = store.format_version().unwrap();
        fs::rename(&path, &original).unwrap();
        fs::copy(&original, &path).unwrap();
        assert!(matches!(
            SchedulerLease::acquire(store.clone()),
            Err(SchedulerLeaseError::BindingLost)
        ));
        assert!(!lease_path(&path).exists());
        assert_eq!(store.format_version().unwrap(), version);
    }

    #[test]
    fn scheduler_lease_survives_a_same_handle_compaction_and_excludes_a_contender() {
        let (_dir, path, store) = fixture();
        store.put_doc("fixture", "value", &json!(1)).unwrap();
        let lease = SchedulerLease::acquire(store.clone()).unwrap();
        let owner_file = file_id(&File::open(lease_path(&path)).unwrap()).unwrap();
        let original = observed(&lease).unwrap();
        let contender = Arc::new(FerroStore::open(&path).unwrap());
        assert!(matches!(
            SchedulerLease::acquire(contender),
            Err(SchedulerLeaseError::Busy)
        ));

        store.compact().unwrap();
        let replacement = observed(&lease).unwrap();
        assert_ne!(replacement, original);
        assert_eq!(replacement, file_id(&File::open(&path).unwrap()).unwrap());
        assert_eq!(
            owner_file,
            file_id(&File::open(lease_path(&path)).unwrap()).unwrap()
        );
        assert_eq!(store.get_doc("fixture", "value").unwrap(), Some(json!(1)));
        drop(lease);
        assert!(SchedulerLease::acquire(store).is_ok());
    }

    #[test]
    fn scheduler_lease_stays_revoked_after_an_ordinary_writer_observes_replacement() {
        let (dir, path, store) = fixture();
        let original = dir.path().join("old.fls");
        let other = dir.path().join("foreign.fls");
        let lease = SchedulerLease::acquire(store.clone()).unwrap();
        fs::rename(&path, &original).unwrap();
        fs::copy(&original, &path).unwrap();
        store.put_doc("fixture", "foreign", &json!(1)).unwrap();

        fs::rename(&path, &other).unwrap();
        fs::rename(&original, &path).unwrap();
        store.put_doc("fixture", "original", &json!(2)).unwrap();
        assert!(matches!(
            lease.with_live_disk::<()>(|_, _| panic!("revoked lease entered the disk operation")),
            Err(SchedulerLeaseError::BindingLost)
        ));
        assert_eq!(store.get_doc("fixture", "foreign").unwrap(), None);
        assert_eq!(
            store.get_doc("fixture", "original").unwrap(),
            Some(json!(2))
        );
    }

    #[test]
    fn scheduler_lease_refuses_a_recreated_sidecar_and_stays_revoked() {
        let (dir, path, store) = fixture();
        let lock_path = lease_path(&path);
        let displaced = dir.path().join("old.lock");
        let lease = SchedulerLease::acquire(store).unwrap();
        fs::rename(&lock_path, &displaced).unwrap();
        OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&lock_path)
            .unwrap();
        assert!(matches!(
            lease.with_live_disk::<()>(|_, _| panic!("detached lease entered the disk operation")),
            Err(SchedulerLeaseError::BindingLost)
        ));
        fs::remove_file(&lock_path).unwrap();
        fs::rename(&displaced, &lock_path).unwrap();
        assert!(matches!(
            observed(&lease),
            Err(SchedulerLeaseError::BindingLost)
        ));
    }

    #[test]
    fn scheduler_lease_withholds_results_if_the_sidecar_changes_during_the_operation() {
        let (dir, path, store) = fixture();
        let lock_path = lease_path(&path);
        let lease = SchedulerLease::acquire(store).unwrap();
        let result = lease.with_live_disk(|_, locked| {
            fs::rename(&lock_path, dir.path().join("old.lock")).unwrap();
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o600)
                .open(&lock_path)
                .unwrap();
            Ok(locked.id)
        });
        assert!(matches!(result, Err(SchedulerLeaseError::BindingLost)));
        assert!(matches!(
            observed(&lease),
            Err(SchedulerLeaseError::BindingLost)
        ));
    }

    #[test]
    fn scheduler_lease_refuses_a_recreated_parent_even_with_the_same_store_and_lock() {
        let dir = tempfile::tempdir().unwrap();
        let parent = dir.path().join("workspace");
        fs::create_dir(&parent).unwrap();
        let path = parent.join("workspace.fls");
        let store = Arc::new(FerroStore::open(&path).unwrap());
        let lease = SchedulerLease::acquire(store).unwrap();
        let moved = dir.path().join("moved");
        fs::rename(&parent, &moved).unwrap();
        fs::create_dir(&parent).unwrap();
        fs::rename(moved.join("workspace.fls"), &path).unwrap();
        fs::rename(lease_path(&moved.join("workspace.fls")), lease_path(&path)).unwrap();
        assert!(matches!(
            observed(&lease),
            Err(SchedulerLeaseError::BindingLost)
        ));
    }

    #[test]
    fn scheduler_lease_waits_on_contended_data_without_revoking_ownership() {
        let (_dir, path, store) = fixture();
        let lease = SchedulerLease::acquire(store).unwrap();
        let data = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&path)
            .unwrap();
        data.try_lock().unwrap();
        assert!(matches!(observed(&lease), Err(SchedulerLeaseError::Busy)));
        data.unlock().unwrap();
        assert!(observed(&lease).is_ok());
    }

    #[test]
    fn scheduler_lease_refuses_memory_and_unix_owner_clients() {
        assert!(matches!(
            SchedulerLease::acquire(Arc::new(FerroStore::in_memory())),
            Err(SchedulerLeaseError::UnsupportedStore)
        ));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("workspace.fls");
        let socket = dir.path().join("store.sock");
        let _server =
            FerroStoreServer::bind_unix(&socket, FerroStore::open(&path).unwrap()).unwrap();
        let client = FerroStore::connect_uri(&format!("unix://{}", socket.display())).unwrap();
        assert!(matches!(
            SchedulerLease::acquire(Arc::new(client)),
            Err(SchedulerLeaseError::UnsupportedStore)
        ));
        assert!(!lease_path(&path).exists());
    }

    #[test]
    fn scheduler_lease_child_open_refuses_an_existing_mount_boundary() {
        let parent = open_parent(Path::new("/")).unwrap();
        let Ok(proc) = open_parent(Path::new("/proc")) else {
            return;
        };
        if file_id(&parent).unwrap().0 == file_id(&proc).unwrap().0 {
            return;
        }
        assert!(matches!(
            open_child(&parent, OsStr::new("proc"), libc::O_PATH, 0),
            Err(error) if error.raw_os_error() == Some(libc::EXDEV)
        ));
    }
}
