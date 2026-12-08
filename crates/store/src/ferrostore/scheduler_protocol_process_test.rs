//! A serving Store subprocess with only one inherited scheduler endpoint.

use std::io::{self, Read};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};
use std::{env, fs};

use fl_core::ids::seq_iri;
use serde_json::{Value, json};

use super::super::super::{FerroStoreServer, Inner, doc};
use super::super::tests::guarded_receipt;
use super::*;

const CHILD_MODE: &str = "FL_TEST_SCHEDULER_STORE_CHILD";
const CHILD_TEST: &str =
    "ferrostore::scheduler_lease::protocol::process_tests::inherited_scheduler_store_child";
const STORE: &str = "workspace.fls";
const SOCKET: &str = "owner.sock";
const READY: &str = "child.ready";
const IO_DEADLINE: Duration = Duration::from_secs(20);

fn term() -> RevisionId {
    RevisionId(seq_iri(101))
}

fn paired_owner_endpoint(directory: &Path) -> PathBuf {
    use crate::scheduler_process_fixture as fixture;

    // The independently confined Wire binary owns the socket directory. It
    // publishes the endpoint atomically in the supervisor's empty fixture cwd.
    let rendezvous = directory.join(fixture::OWNER_RENDEZVOUS);
    let deadline = Instant::now() + fixture::DEADLINE;
    let file = loop {
        match fs::File::open(&rendezvous) {
            Ok(file) => break file,
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                assert!(Instant::now() < deadline, "Wire owner endpoint deadline");
                thread::sleep(Duration::from_millis(5));
            }
            Err(error) => panic!("cannot read Wire owner endpoint: {error}"),
        }
    };
    let mut address = String::new();
    file.take(108).read_to_string(&mut address).unwrap();
    assert!(address.len() < 108, "oversized Wire owner endpoint");
    let endpoint = PathBuf::from(address);
    let parent = endpoint.parent().unwrap();
    let root = parent.parent().unwrap();
    assert_eq!(root.parent(), Some(Path::new("/var/tmp")));
    assert!(
        root.file_name()
            .unwrap()
            .as_encoded_bytes()
            .starts_with(b"fw-")
    );
    assert_eq!(endpoint.file_name().unwrap(), fixture::OWNER_PATH);
    assert_eq!(parent.canonicalize().unwrap(), parent);
    assert!(
        fs::symlink_metadata(&endpoint).is_err_and(|err| err.kind() == io::ErrorKind::NotFound)
    );
    endpoint
}

#[test]
#[ignore = "launched by the private Store/Wire fixture supervisor"]
fn paired_scheduler_store_child() {
    use crate::scheduler_process_fixture as fixture;
    use fl_core::ferrowire::{DeliveryReceipt, DeliveryStatus};
    use fl_core::ids::MessageId;
    use fl_core::store::MessageStore;

    // SAFETY: this ignored child selector is launched by the paired fixture
    // supervisor, which passes its two private descriptor ends exactly once.
    let (endpoint, mut control) = unsafe { fixture::inherited() };
    let endpoint = UnixStream::from(endpoint);
    assert!(endpoint.local_addr().unwrap().is_unnamed());
    assert!(endpoint.peer_addr().unwrap().is_unnamed());
    endpoint.set_read_timeout(Some(fixture::DEADLINE)).unwrap();
    endpoint.set_write_timeout(Some(fixture::DEADLINE)).unwrap();

    let directory = env::current_dir().unwrap();
    let path = directory.join(fixture::STORE_PATH);
    let sink = directory.join(fixture::SINK_PATH);
    assert!(!path.exists() && !sink.exists());
    let seed = FerroStore::open(&path).unwrap();
    let head = guarded_receipt(&seed, fixture::PERSONA, fixture::HEAD);
    let mut listener =
        FerroStoreServer::bind_unix(paired_owner_endpoint(&directory), seed).unwrap();
    let mode = control.ready();
    let result = serve(
        endpoint,
        listener.scheduler_process_fixture_store(),
        None,
        fixture::term(),
    );
    let lost = mode == fixture::Mode::LostClaimReply;
    let delivered = mode == fixture::Mode::Positive;
    if lost {
        assert!(
            matches!(result, Err(ProtocolError::ReplyLost(_))),
            "{result:?}"
        );
    } else {
        assert!(matches!(result, Err(ProtocolError::Input(_))), "{result:?}");
    }
    listener.shutdown().unwrap();
    drop(listener);

    let reopened = FerroStore::open(&path).unwrap();
    let first = MessageId(seq_iri(fixture::FIRST));
    let second = MessageId(seq_iri(fixture::SECOND));
    let [ack]: [DeliveryReceipt; 1] = reopened
        .list_wire_receipts(&head.message_id)
        .unwrap()
        .try_into()
        .unwrap();
    assert_eq!(ack.recipient_id, head.recipient_id);
    assert_eq!(ack.status, DeliveryStatus::Acked);
    for (id, claimed) in [(&first, true), (&second, delivered)] {
        let receipts = reopened.list_wire_receipts(id).unwrap();
        assert_eq!(receipts.len(), 1);
        assert_eq!(receipts[0].recipient_name, fixture::PERSONA);
        assert_eq!(receipts[0].recipient_id, head.recipient_id);
        assert_eq!(receipts[0].attempts, u32::from(delivered));
        let status = if delivered {
            DeliveryStatus::Delivered
        } else if id == &first && mode == fixture::Mode::AckBeforeSink {
            DeliveryStatus::Acked
        } else {
            DeliveryStatus::Pending
        };
        assert_eq!(receipts[0].status, status);
        assert_eq!(
            reopened
                .get_doc(doc::WIRE_CLAIMED_HOSTED, id.as_str())
                .unwrap(),
            claimed.then_some(Value::Null)
        );
    }
    let awaiting = reopened.list_wire_delivery_admissions().unwrap();
    if !delivered {
        assert_eq!(awaiting.len(), 1);
        assert_eq!(awaiting[0].message_id, second);
        assert!(!sink.exists());
    } else {
        assert!(awaiting.is_empty());
        assert_eq!(
            fs::read_to_string(sink).unwrap(),
            format!(
                "{first} {thread}\n{second} {thread}\n",
                thread = fixture::NATIVE_THREAD
            )
        );
    }
    assert!(
        doc::wire_retention_matches_epoch(
            &reopened.read_state().unwrap(),
            &fixture::term(),
            !delivered,
        )
        .unwrap()
    );
    control
        .report(json!({"phase": "done", "mode": mode, "reopened": true, "lost_claim_reply": lost}));
}

#[test]
fn inherited_scheduler_store_child() {
    let Ok(mode) = env::var(CHILD_MODE) else {
        return;
    };
    assert!(matches!(mode.as_str(), "reply-lost" | "same-term"));
    // The exact child entrypoint reserves stdin for its inherited socket and
    // never uses the process stdin handle. Close it on any later exec.
    let flags = unsafe { libc::fcntl(libc::STDIN_FILENO, libc::F_SETFD, libc::FD_CLOEXEC) };
    assert_eq!(flags, 0, "set CLOEXEC: {}", io::Error::last_os_error());
    let endpoint = UnixStream::from(unsafe { OwnedFd::from_raw_fd(libc::STDIN_FILENO) });
    assert!(endpoint.local_addr().unwrap().is_unnamed());
    assert!(endpoint.peer_addr().unwrap().is_unnamed());
    endpoint.set_read_timeout(Some(IO_DEADLINE)).unwrap();
    endpoint.set_write_timeout(Some(IO_DEADLINE)).unwrap();

    let cwd = env::current_dir().unwrap();
    let mut listener =
        FerroStoreServer::bind_unix(cwd.join(SOCKET), FerroStore::open(cwd.join(STORE)).unwrap())
            .unwrap();
    let store = listener.scheduler_process_fixture_store();
    fs::write(cwd.join(READY), []).unwrap();
    let result = serve(endpoint, store, None, term());
    match mode.as_str() {
        "reply-lost" => assert!(
            matches!(result, Err(ProtocolError::ReplyLost(_))),
            "{result:?}"
        ),
        "same-term" => assert!(
            matches!(
                result,
                Err(ProtocolError::Lease(
                    SchedulerLeaseError::TermAlreadyStarted
                ))
            ),
            "{result:?}"
        ),
        _ => unreachable!(),
    }
    listener.shutdown().unwrap();
}

struct StoreChild(Child);

impl Drop for StoreChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

impl StoreChild {
    fn start(dir: &Path, mode: &str) -> (Self, UnixStream) {
        let ready = dir.join(READY);
        assert!(!ready.exists());
        let (parent, endpoint) = UnixStream::pair().unwrap();
        parent.set_read_timeout(Some(IO_DEADLINE)).unwrap();
        parent.set_write_timeout(Some(IO_DEADLINE)).unwrap();
        let parent_link = socket_link(&parent);
        let endpoint_link = socket_link(&endpoint);
        let mut child = Self(
            Command::new(env::current_exe().unwrap())
                .args(["--exact", CHILD_TEST, "--nocapture"])
                .env_clear()
                .env(CHILD_MODE, mode)
                .current_dir(dir)
                .stdin(Stdio::from(OwnedFd::from(endpoint)))
                .spawn()
                .unwrap(),
        );
        let deadline = Instant::now() + IO_DEADLINE;
        while !ready.exists() {
            assert!(
                child.0.try_wait().unwrap().is_none(),
                "child exited before readiness"
            );
            assert!(Instant::now() < deadline, "child readiness timed out");
            thread::sleep(Duration::from_millis(5));
        }
        fs::remove_file(ready).unwrap();
        let proc = Path::new("/proc").join(child.0.id().to_string());
        let fd_dir = proc.join("fd");
        assert_eq!(fs::read_link(fd_dir.join("0")).unwrap(), endpoint_link);
        let inherited_ends = fs::read_dir(fd_dir)
            .unwrap()
            .map(|entry| fs::read_link(entry.unwrap().path()))
            .filter_map(Result::ok)
            .filter(|target| *target == endpoint_link || *target == parent_link)
            .collect::<Vec<_>>();
        assert_eq!(inherited_ends, [endpoint_link]);
        let fd_info = fs::read_to_string(proc.join("fdinfo/0")).unwrap();
        let flags = fd_info
            .lines()
            .find_map(|line| line.strip_prefix("flags:"))
            .unwrap();
        assert_ne!(
            u32::from_str_radix(flags.trim(), 8).unwrap() & libc::O_CLOEXEC as u32,
            0
        );
        (child, parent)
    }

    fn finish(mut self) {
        let deadline = Instant::now() + IO_DEADLINE;
        loop {
            if let Some(status) = self.0.try_wait().unwrap() {
                assert!(status.success(), "Store fixture exited {status}");
                return;
            }
            assert!(Instant::now() < deadline, "Store fixture exit timed out");
            thread::sleep(Duration::from_millis(5));
        }
    }
}

fn socket_link(socket: &UnixStream) -> std::path::PathBuf {
    fs::read_link(Path::new("/proc/self/fd").join(socket.as_raw_fd().to_string())).unwrap()
}

#[test]
fn scheduler_private_protocol_crosses_an_inherited_store_child_socket() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(STORE);
    let store = FerroStore::open(&path).unwrap();
    guarded_receipt(&store, "recipient", 102);
    let before = store.last_seq().unwrap();
    drop(store);

    let operation = json!({ "term": term(), "operation": { "op": "begin_with_heads" } });
    let mut request = operation.clone();
    request["id"] = json!(1);
    let raw = serde_json::to_vec(&request).unwrap();
    let (child, mut endpoint) = StoreChild::start(dir.path(), "reply-lost");

    let uri = format!("unix://{}", dir.path().join(SOCKET).display());
    let owner = FerroStore::connect_uri(&uri).unwrap();
    assert_eq!(owner.last_seq().unwrap(), before);
    let Inner::Remote(client) = &owner.inner else {
        panic!("expected ordinary Owner transport");
    };
    let refused = client
        .call_req("scheduler_retention", operation)
        .unwrap_err();
    assert!(
        refused
            .to_string()
            .contains("no such method `scheduler_retention`"),
        "{refused}"
    );
    assert_eq!(owner.last_seq().unwrap(), before);
    drop(owner);

    // Send the mutation despite forcing the child to lose its reply.
    endpoint.shutdown(Shutdown::Read).unwrap();
    server::write_frame_bytes(&mut endpoint, &raw).unwrap();
    child.finish();
    drop(endpoint);

    let reopened = FerroStore::open(&path).unwrap();
    assert_eq!(reopened.last_seq().unwrap(), before + 1);
    assert!(
        doc::wire_retention_matches_epoch(&reopened.read_state().unwrap(), &term(), true).unwrap()
    );
    drop(reopened);

    let (child, mut endpoint) = StoreChild::start(dir.path(), "same-term");
    server::write_frame_bytes(&mut endpoint, &raw).unwrap();
    assert!(server::read_frame_bytes(&mut endpoint, REQUEST_BYTES).is_err());
    child.finish();
    let reopened = FerroStore::open(&path).unwrap();
    assert_eq!(reopened.last_seq().unwrap(), before + 1);
    assert!(
        doc::wire_retention_matches_epoch(&reopened.read_state().unwrap(), &term(), true).unwrap()
    );
}
