//! Fixture client for the private scheduler endpoint supplied by the supervisor.

use std::collections::BTreeSet;
use std::io::{self, Read, Write};
use std::net::Shutdown;
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use fl_core::at::At;
use fl_core::ferrowire::{
    DeliveryReceipt, DeliveryStatus, MessageKind, SendWireArgs, WireAddress, WireMessage,
    WireQueueGuardEvidence, validate_sender_name, validate_subject, validate_wire_body,
};
use fl_core::ids::RevisionId;
use fl_core::state::validate_slug;
use fl_core::wire_queue_retention::{
    WIRE_QUEUE_STARTUP_HEAD_LIMIT, WireQueueReceiptPin, WireQueueRetentionResult,
    WireQueueStartupHead, WireSendEnrollment,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

// The private server bounds request bodies and operation replies to 1 MiB.
const FRAME_BYTES: usize = 1 << 20;

#[derive(Debug, thiserror::Error)]
pub enum SchedulerClientError {
    #[error("scheduler connection is closed")]
    Closed,
    #[error("scheduler operation is unavailable in this phase")]
    Phase,
    #[error("scheduler request or evidence is invalid")]
    Request,
    #[error("scheduler reply is invalid")]
    Reply,
    #[error("scheduler I/O: {0}")]
    Io(#[from] io::Error),
}

#[derive(Serialize)]
struct Request<'a> {
    id: u64,
    term: &'a RevisionId,
    operation: Operation<'a>,
}

#[derive(Serialize)]
#[serde(tag = "op", rename_all = "snake_case")]
enum Operation<'a> {
    BeginWithHeads {},
    Advance {
        pin: &'a WireQueueReceiptPin,
    },
    EnrolledSend {
        args: &'a SendWireArgs,
        queued_at: &'a At,
        runtime_revision: &'a RevisionId,
    },
    ClaimAfterAck {
        send_token: u64,
        ack_token: u64,
    },
    Retire {},
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply<T> {
    id: u64,
    ok: bool,
    result: T,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EnrollmentReply {
    message: WireMessage,
    message_seq: u64,
    receipts: Vec<DeliveryReceipt>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum ClaimReply {
    Claimed,
    Held,
    RuntimeChanged,
}

pub enum AdvanceResult {
    AckHeld(RetainedAck),
    Advanced(WireQueueStartupHead),
    Missing,
}

pub struct RetainedAck {
    token: u64,
    connection: Arc<AtomicBool>,
    pin: WireQueueReceiptPin,
}

pub struct Enrollment {
    token: u64,
    connection: Arc<AtomicBool>,
    evidence: WireSendEnrollment,
}

impl Enrollment {
    pub fn evidence(&self) -> &WireSendEnrollment {
        &self.evidence
    }
}

pub enum ClaimResult {
    Claimed(ClaimPermit),
    /// An explicit live refusal preserves the enrollment for a later FIFO wake.
    Held(Enrollment),
    RuntimeChanged,
}

/// The live reply to one claim. It moves once and cannot outlive the local authority.
pub struct ClaimPermit {
    enrollment: Enrollment,
}

impl ClaimPermit {
    /// Call at the fixture's final submission boundary while holding its route/revocation guard.
    pub fn consume(self) -> Option<WireSendEnrollment> {
        let Enrollment {
            connection,
            evidence,
            ..
        } = self.enrollment;
        connection.load(Ordering::Acquire).then_some(evidence)
    }
}

pub struct SchedulerClient {
    term: RevisionId,
    stream: Option<UnixStream>,
    next_id: u64,
    started: bool,
    connection: Arc<AtomicBool>,
}

impl SchedulerClient {
    /// Take the supervisor's owned endpoint before starting any further workers.
    pub fn from_inherited_fd(fd: OwnedFd, term: RevisionId) -> Result<Self, SchedulerClientError> {
        let raw = fd.as_raw_fd();
        // SAFETY: the descriptor is owned and remains open across these calls.
        let flags = unsafe { libc::fcntl(raw, libc::F_GETFD) };
        if flags < 0 || unsafe { libc::fcntl(raw, libc::F_SETFD, flags | libc::FD_CLOEXEC) } < 0 {
            return Err(io::Error::last_os_error().into());
        }
        check_socket_option(&fd, libc::SO_DOMAIN, libc::AF_UNIX)?;
        check_socket_option(&fd, libc::SO_TYPE, libc::SOCK_STREAM)?;
        let stream = UnixStream::from(fd);
        if !stream.local_addr()?.is_unnamed() || !stream.peer_addr()?.is_unnamed() {
            return Err(SchedulerClientError::Request);
        }
        stream.set_nonblocking(true)?;
        Ok(Self {
            term,
            stream: Some(stream),
            next_id: 0,
            started: false,
            connection: Arc::new(AtomicBool::new(true)),
        })
    }

    pub fn begin(
        &mut self,
        deadline: Instant,
    ) -> Result<Vec<WireQueueStartupHead>, SchedulerClientError> {
        self.require_phase(false)?;
        let (_, heads) = self.exchange(deadline, Operation::BeginWithHeads {}, |outcome| {
            let WireQueueRetentionResult::StartupHeads(heads) = outcome else {
                return None;
            };
            let mut lanes = BTreeSet::new();
            let mut keys = BTreeSet::new();
            (heads.len() <= WIRE_QUEUE_STARTUP_HEAD_LIMIT
                && heads.iter().all(|head| {
                    pending_head(head)
                        && lanes.insert(&head.pin.lane)
                        && keys.insert((&head.pin.recipient_id, &head.pin.message_id))
                }))
            .then_some(heads)
        })?;
        self.started = true;
        Ok(heads)
    }

    pub fn advance(
        &mut self,
        pin: &WireQueueReceiptPin,
        ack: &DeliveryReceipt,
        deadline: Instant,
    ) -> Result<AdvanceResult, SchedulerClientError> {
        self.require_phase(true)?;
        if !pin_matches_receipt(pin, ack) || ack.status != DeliveryStatus::Acked {
            return Err(SchedulerClientError::Request);
        }
        let (token, outcome) =
            self.exchange(
                deadline,
                Operation::Advance { pin },
                |outcome| match &outcome {
                    WireQueueRetentionResult::AckHeld(evidence)
                        if &evidence.receipt == ack && pin.matches(evidence) =>
                    {
                        Some(outcome)
                    }
                    WireQueueRetentionResult::Advanced {
                        pin: successor,
                        evidence,
                    } if successor.lane == pin.lane
                        && successor.message_id != pin.message_id
                        && pending_evidence(successor, evidence) =>
                    {
                        Some(outcome)
                    }
                    WireQueueRetentionResult::Missing => Some(outcome),
                    _ => None,
                },
            )?;
        Ok(match outcome {
            WireQueueRetentionResult::AckHeld(_) => AdvanceResult::AckHeld(RetainedAck {
                token,
                connection: Arc::clone(&self.connection),
                pin: pin.clone(),
            }),
            WireQueueRetentionResult::Advanced { pin, evidence } => {
                AdvanceResult::Advanced(WireQueueStartupHead { pin, evidence })
            }
            _ => AdvanceResult::Missing,
        })
    }

    pub fn enroll(
        &mut self,
        args: &SendWireArgs,
        queued_at: &At,
        runtime_revision: &RevisionId,
        deadline: Instant,
    ) -> Result<Enrollment, SchedulerClientError> {
        self.require_phase(true)?;
        let exact_direct = args.to.is_direct()
            && WireAddress::parse(&args.to.as_wire()).is_ok_and(|parsed| parsed == args.to);
        if args.id.is_none() || !exact_direct {
            return Err(SchedulerClientError::Request);
        }
        let (token, evidence) = self.exchange(
            deadline,
            Operation::EnrolledSend {
                args,
                queued_at,
                runtime_revision,
            },
            |reply| validate_enrollment(args, reply),
        )?;
        Ok(Enrollment {
            token,
            connection: Arc::clone(&self.connection),
            evidence,
        })
    }

    pub fn claim_after_ack(
        &mut self,
        enrollment: Enrollment,
        ack: &RetainedAck,
        deadline: Instant,
    ) -> Result<ClaimResult, SchedulerClientError> {
        self.require_phase(true)?;
        if !Arc::ptr_eq(&self.connection, &ack.connection)
            || !Arc::ptr_eq(&self.connection, &enrollment.connection)
            || enrollment.evidence.message_seq <= ack.pin.message_seq
            || enrollment.evidence.message.id == ack.pin.message_id
            || enrollment.evidence.receipts[0].recipient_name != ack.pin.lane
            || enrollment.evidence.receipts[0].recipient_id != ack.pin.recipient_id
        {
            return Err(SchedulerClientError::Request);
        }
        let (_, result) = self.exchange(
            deadline,
            Operation::ClaimAfterAck {
                send_token: enrollment.token,
                ack_token: ack.token,
            },
            Some,
        )?;
        Ok(match result {
            ClaimReply::Claimed => ClaimResult::Claimed(ClaimPermit { enrollment }),
            ClaimReply::Held => ClaimResult::Held(enrollment),
            ClaimReply::RuntimeChanged => ClaimResult::RuntimeChanged,
        })
    }

    pub fn retire(mut self, deadline: Instant) -> Result<(), SchedulerClientError> {
        self.require_phase(true)?;
        self.connection.store(false, Ordering::Release);
        self.exchange(
            deadline,
            Operation::Retire {},
            |outcome: WireQueueRetentionResult| {
                (outcome == WireQueueRetentionResult::Applied).then_some(())
            },
        )?;
        Ok(())
    }

    pub fn close(&mut self) {
        self.connection.store(false, Ordering::Release);
        if let Some(stream) = self.stream.take() {
            let _ = stream.shutdown(Shutdown::Both);
        }
    }

    fn require_phase(&self, started: bool) -> Result<(), SchedulerClientError> {
        if self.stream.is_none() {
            Err(SchedulerClientError::Closed)
        } else if self.started != started {
            Err(SchedulerClientError::Phase)
        } else {
            Ok(())
        }
    }

    fn exchange<T: DeserializeOwned, R>(
        &mut self,
        deadline: Instant,
        operation: Operation<'_>,
        validate: impl FnOnce(T) -> Option<R>,
    ) -> Result<(u64, R), SchedulerClientError> {
        let Some(id) = self.next_id.checked_add(1) else {
            self.close();
            return Err(SchedulerClientError::Closed);
        };
        let mut frame = BoundedRequest(Vec::new());
        serde_json::to_writer(
            &mut frame,
            &Request {
                id,
                term: &self.term,
                operation,
            },
        )
        .map_err(|_| SchedulerClientError::Request)?;
        self.next_id = id;
        let stream = self.stream.as_ref().ok_or(SchedulerClientError::Closed)?;
        let mut io = DeadlineIo { stream, deadline };
        let result = (|| {
            let bytes = frame.0;
            io.write_all(&(bytes.len() as u32).to_be_bytes())?;
            io.write_all(&bytes)?;
            let mut size = [0; 4];
            io.read_exact(&mut size)?;
            let size = u32::from_be_bytes(size) as usize;
            if !(1..=FRAME_BYTES).contains(&size) {
                return Err(SchedulerClientError::Reply);
            }
            let mut response = vec![0; size];
            io.read_exact(&mut response)?;
            let reply: Reply<T> =
                serde_json::from_slice(&response).map_err(|_| SchedulerClientError::Reply)?;
            if reply.id != id || !reply.ok || Instant::now() >= deadline {
                return Err(SchedulerClientError::Reply);
            }
            let value = validate(reply.result).ok_or(SchedulerClientError::Reply)?;
            if Instant::now() >= deadline {
                return Err(SchedulerClientError::Reply);
            }
            Ok((id, value))
        })();
        if result.is_err() {
            self.close();
        }
        result
    }
}

impl Drop for SchedulerClient {
    fn drop(&mut self) {
        self.close();
    }
}

fn check_socket_option(fd: &OwnedFd, option: i32, expected: i32) -> io::Result<()> {
    let mut value = 0i32;
    let mut size = std::mem::size_of_val(&value) as libc::socklen_t;
    // SAFETY: the owned descriptor and the output buffers are valid for this call.
    let result = unsafe {
        libc::getsockopt(
            fd.as_raw_fd(),
            libc::SOL_SOCKET,
            option,
            (&mut value as *mut i32).cast(),
            &mut size,
        )
    };
    if result < 0 {
        return Err(io::Error::last_os_error());
    }
    if size as usize != std::mem::size_of_val(&value) || value != expected {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "scheduler endpoint type",
        ));
    }
    Ok(())
}

fn pin_matches_receipt(pin: &WireQueueReceiptPin, receipt: &DeliveryReceipt) -> bool {
    pin.message_seq != 0
        && validate_slug(&pin.lane).is_ok_and(|lane| lane == pin.lane)
        && pin.lane == receipt.recipient_name.trim().to_ascii_lowercase()
        && pin.message_id == receipt.message_id
        && pin.recipient_id == receipt.recipient_id
}

fn pending_evidence(pin: &WireQueueReceiptPin, evidence: &WireQueueGuardEvidence) -> bool {
    pin_matches_receipt(pin, &evidence.receipt)
        && pin.matches(evidence)
        && evidence.receipt.status == DeliveryStatus::Pending
        && evidence.receipt.acked_at.is_none()
}

fn pending_head(head: &WireQueueStartupHead) -> bool {
    pending_evidence(&head.pin, &head.evidence)
}

fn validate_enrollment(args: &SendWireArgs, reply: EnrollmentReply) -> Option<WireSendEnrollment> {
    let EnrollmentReply {
        message,
        message_seq,
        receipts,
    } = reply;
    let [receipt] = receipts.as_slice() else {
        return None;
    };
    let recipient_matches = match &args.to {
        WireAddress::AgentName(name) => {
            validate_slug(name).ok().as_ref() == Some(&receipt.recipient_name)
        }
        WireAddress::AgentId(id) => id.0 == receipt.recipient_id,
        _ => false,
    };
    let durable = args.durable
        || matches!(
            args.kind,
            MessageKind::Ask
                | MessageKind::Handoff
                | MessageKind::TaskOffer
                | MessageKind::ApprovalRequest
        );
    let thread_id = args
        .thread_id
        .as_ref()
        .or_else(|| args.reply_to.is_none().then_some(&message.id));
    let valid = message.validate().is_ok()
        && message_seq != 0
        && args.id.as_ref() == Some(&message.id)
        && message.to == args.to
        && message.subject == validate_subject(&args.subject).ok()?
        && message.body == validate_wire_body(&args.body).ok()?
        && message.sender_name == validate_sender_name(&args.sender_name).ok()?
        && args
            .sender_id
            .as_ref()
            .is_none_or(|id| message.sender_id.as_ref() == Some(id))
        && message.sender_host == args.sender_host
        && message.created_at == args.at
        && message.deadline_at == args.deadline_at
        && message.reply_to == args.reply_to
        && (args.reply_to.is_some() || message.correlation_id.is_none())
        && thread_id.is_none_or(|id| &message.thread_id == id)
        && message.kind == args.kind
        && message.urgency == args.urgency
        && message.durable == durable
        && validate_slug(&receipt.recipient_name).is_ok_and(|name| name == receipt.recipient_name)
        && recipient_matches
        && receipt.message_id == message.id
        && receipt.updated_at == args.at
        && receipt.is_unattempted();
    valid.then_some(WireSendEnrollment {
        message,
        message_seq,
        receipts,
    })
}

struct BoundedRequest(Vec<u8>);

impl Write for BoundedRequest {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > FRAME_BYTES - self.0.len() {
            return Err(io::Error::other("scheduler request exceeds frame limit"));
        }
        self.0.extend_from_slice(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

struct DeadlineIo<'a> {
    stream: &'a UnixStream,
    deadline: Instant,
}

impl DeadlineIo<'_> {
    fn ready(&self, events: libc::c_short) -> io::Result<()> {
        let mut fd = libc::pollfd {
            fd: self.stream.as_raw_fd(),
            events,
            revents: 0,
        };
        loop {
            let now = Instant::now();
            if now >= self.deadline {
                return Err(io::ErrorKind::TimedOut.into());
            }
            let timeout = (self.deadline - now)
                .as_millis()
                .saturating_add(1)
                .min(i32::MAX as u128) as i32;
            // SAFETY: poll reads and updates one valid descriptor record.
            let result = unsafe { libc::poll(&mut fd, 1, timeout) };
            if result > 0 && Instant::now() < self.deadline {
                return Ok(());
            }
            if result < 0 {
                let error = io::Error::last_os_error();
                if error.kind() != io::ErrorKind::Interrupted {
                    return Err(error);
                }
            }
        }
    }

    fn retry_io(
        &self,
        events: libc::c_short,
        mut operation: impl FnMut(&mut &UnixStream) -> io::Result<usize>,
    ) -> io::Result<usize> {
        let mut stream = self.stream;
        loop {
            self.ready(events)?;
            match operation(&mut stream) {
                Err(error)
                    if matches!(
                        error.kind(),
                        io::ErrorKind::WouldBlock | io::ErrorKind::Interrupted
                    ) => {}
                result => return result,
            }
        }
    }
}

impl Read for DeadlineIo<'_> {
    fn read(&mut self, bytes: &mut [u8]) -> io::Result<usize> {
        self.retry_io(libc::POLLIN, |stream| stream.read(bytes))
    }
}

impl Write for DeadlineIo<'_> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.retry_io(libc::POLLOUT, |stream| stream.write(bytes))
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fl_core::ferrowire::{MAX_WIRE_BODY_BYTES, MessageUrgency};
    use fl_core::ids::{AgentId, MessageId, seq_iri};
    use fl_core::iri::Iri;
    use serde_json::{Value, json};
    use std::time::Duration;

    const PERSONA: &str = "recipient";

    fn deadline() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    fn term() -> RevisionId {
        RevisionId(seq_iri(100))
    }

    fn pair() -> (SchedulerClient, UnixStream) {
        let (stream, peer) = UnixStream::pair().unwrap();
        peer.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        peer.set_write_timeout(Some(Duration::from_secs(5)))
            .unwrap();
        (
            SchedulerClient::from_inherited_fd(stream.into(), term()).unwrap(),
            peer,
        )
    }

    fn receive(peer: &mut UnixStream, id: u64, operation: Value) {
        let mut size = [0; 4];
        peer.read_exact(&mut size).unwrap();
        let size = u32::from_be_bytes(size) as usize;
        assert!((1..=FRAME_BYTES).contains(&size));
        let mut payload = vec![0; size];
        peer.read_exact(&mut payload).unwrap();
        let observed: Value = serde_json::from_slice(&payload).unwrap();
        assert_eq!(
            observed,
            json!({ "id": id, "term": term(), "operation": operation })
        );
    }

    fn send(peer: &mut UnixStream, bytes: &[u8]) {
        peer.write_all(&(bytes.len() as u32).to_be_bytes()).unwrap();
        peer.write_all(bytes).unwrap();
    }

    fn reply(peer: &mut UnixStream, id: u64, result: Value) {
        let bytes = serde_json::to_vec(&json!({ "id": id, "ok": true, "result": result })).unwrap();
        send(peer, &bytes);
    }

    fn begin(peer: &mut UnixStream) {
        receive(peer, 1, json!({ "op": "begin_with_heads" }));
        reply(peer, 1, json!({ "startup_heads": [] }));
    }

    fn args() -> SendWireArgs {
        SendWireArgs {
            id: Some(MessageId(seq_iri(130))),
            sender_id: None,
            sender_name: "owner".into(),
            sender_host: None,
            to: WireAddress::AgentName(PERSONA.into()),
            kind: MessageKind::Mail,
            urgency: MessageUrgency::Normal,
            durable: false,
            subject: "fixture tail".into(),
            body: "one exact payload".into(),
            reply_to: None,
            thread_id: None,
            deadline_at: None,
            at: At::from_unix_millis(11),
        }
    }

    fn tail_reply(args: &SendWireArgs) -> Value {
        let id = args.id.clone().unwrap();
        let message = WireMessage {
            id: id.clone(),
            thread_id: id.clone(),
            reply_to: None,
            correlation_id: None,
            sender_id: None,
            sender_name: args.sender_name.clone(),
            sender_host: None,
            to: args.to.clone(),
            kind: args.kind,
            urgency: args.urgency,
            durable: false,
            subject: args.subject.clone(),
            body: args.body.clone(),
            created_at: args.at.clone(),
            deadline_at: None,
        };
        let receipt = DeliveryReceipt {
            message_id: id,
            recipient_id: seq_iri(140),
            recipient_name: PERSONA.into(),
            status: DeliveryStatus::Pending,
            attempts: 0,
            updated_at: args.at.clone(),
            acked_at: None,
        };
        json!({ "message": message, "message_seq": 22, "receipts": [receipt] })
    }

    fn ack() -> (DeliveryReceipt, WireQueueReceiptPin) {
        let receipt = DeliveryReceipt {
            message_id: MessageId(seq_iri(131)),
            recipient_id: seq_iri(140),
            recipient_name: PERSONA.into(),
            status: DeliveryStatus::Acked,
            attempts: 1,
            updated_at: At::from_unix_millis(12),
            acked_at: Some(At::from_unix_millis(12)),
        };
        let pin = WireQueueReceiptPin {
            lane: PERSONA.into(),
            recipient_id: receipt.recipient_id.clone(),
            message_id: receipt.message_id.clone(),
            message_seq: 21,
        };
        (receipt, pin)
    }

    fn claim_peer(peer: &mut UnixStream) {
        begin(peer);
        let args = args();
        receive(
            peer,
            2,
            json!({ "op": "enrolled_send", "args": args, "queued_at": args.at, "runtime_revision": term() }),
        );
        reply(peer, 2, tail_reply(&args));
        let (receipt, pin) = ack();
        receive(peer, 3, json!({ "op": "advance", "pin": pin }));
        reply(
            peer,
            3,
            json!({ "ack_held": { "receipt": receipt, "message_seq": 21 } }),
        );
        receive(
            peer,
            4,
            json!({ "op": "claim_after_ack", "send_token": 2, "ack_token": 3 }),
        );
    }

    fn enroll_and_ack(client: &mut SchedulerClient) -> (Enrollment, RetainedAck) {
        assert!(client.begin(deadline()).unwrap().is_empty());
        let args = args();
        let enrollment = client.enroll(&args, &args.at, &term(), deadline()).unwrap();
        let (ack, pin) = ack();
        let AdvanceResult::AckHeld(ack) = client.advance(&pin, &ack, deadline()).unwrap() else {
            panic!("expected the retained ACK");
        };
        (enrollment, ack)
    }

    fn claim(client: &mut SchedulerClient) -> Result<ClaimResult, SchedulerClientError> {
        let (enrollment, ack) = enroll_and_ack(client);
        client.claim_after_ack(enrollment, &ack, deadline())
    }

    #[test]
    fn inherited_scheduler_requires_a_connected_unix_stream_and_cloexec() {
        let (client, _peer) = pair();
        let fd = client.stream.as_ref().unwrap().as_raw_fd();
        // SAFETY: the descriptor is valid until the client is dropped.
        assert_ne!(
            unsafe { libc::fcntl(fd, libc::F_GETFD) } & libc::FD_CLOEXEC,
            0
        );
        let (datagram, _peer) = std::os::unix::net::UnixDatagram::pair().unwrap();
        assert!(matches!(
            SchedulerClient::from_inherited_fd(datagram.into(), term()),
            Err(SchedulerClientError::Io(error)) if error.kind() == io::ErrorKind::InvalidInput
        ));
    }

    #[test]
    fn inherited_scheduler_issues_a_single_live_claim_and_revokes_it_on_close() {
        for close_before_use in [false, true] {
            let (mut client, mut peer) = pair();
            let server = std::thread::spawn(move || {
                claim_peer(&mut peer);
                reply(&mut peer, 4, json!("claimed"));
                if !close_before_use {
                    receive(&mut peer, 5, json!({ "op": "retire" }));
                    reply(&mut peer, 5, json!("applied"));
                }
                assert_eq!(peer.read(&mut [0]).unwrap(), 0);
            });
            let ClaimResult::Claimed(permit) = claim(&mut client).unwrap() else {
                panic!("expected a fresh positive claim");
            };
            if close_before_use {
                client.close();
                assert!(permit.consume().is_none());
            } else {
                let enrollment = permit.consume().unwrap();
                assert_eq!(enrollment.message.id, args().id.unwrap());
                assert_eq!(enrollment.message_seq, 22);
                client.retire(deadline()).unwrap();
            }
            server.join().unwrap();
        }
    }

    #[test]
    fn inherited_scheduler_reuses_held_enrollment_with_a_fresh_claim_id() {
        let (mut client, mut peer) = pair();
        let (confirmed_tx, confirmed_rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            claim_peer(&mut peer);
            reply(&mut peer, 4, json!("held"));
            // Model the Store observing the earlier delivery before accepting the retry.
            confirmed_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            receive(
                &mut peer,
                5,
                json!({ "op": "claim_after_ack", "send_token": 2, "ack_token": 3 }),
            );
            reply(&mut peer, 5, json!("claimed"));
            assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        });
        let (enrollment, ack) = enroll_and_ack(&mut client);
        let expected = enrollment.evidence().clone();
        let ClaimResult::Held(enrollment) = client
            .claim_after_ack(enrollment, &ack, deadline())
            .unwrap()
        else {
            panic!("an explicit hold must preserve the enrollment");
        };
        assert_eq!(enrollment.evidence(), &expected);
        confirmed_tx.send(()).unwrap();
        let ClaimResult::Claimed(permit) = client
            .claim_after_ack(enrollment, &ack, deadline())
            .unwrap()
        else {
            panic!("expected one fresh positive claim");
        };
        assert_eq!(permit.consume().unwrap(), expected);
        client.close();
        server.join().unwrap();
    }

    #[test]
    fn inherited_scheduler_refuses_a_replayed_or_truncated_positive_claim() {
        for mode in [
            "stale",
            "partial",
            "wrong-operation",
            "foreign-term",
            "malformed",
        ] {
            let (mut client, mut peer) = pair();
            let server = std::thread::spawn(move || {
                claim_peer(&mut peer);
                match mode {
                    "stale" => reply(&mut peer, 3, json!("claimed")),
                    "partial" => {
                        peer.write_all(&80u32.to_be_bytes()).unwrap();
                        peer.write_all(br#"{"id":4,"ok":true,"result":"claimed"}"#)
                            .unwrap();
                        peer.shutdown(Shutdown::Write).unwrap();
                    }
                    "wrong-operation" => reply(&mut peer, 4, json!("applied")),
                    "foreign-term" => send(
                        &mut peer,
                        br#"{"id":4,"ok":true,"term":"urn:fl:foreign","result":"claimed"}"#,
                    ),
                    "malformed" => send(
                        &mut peer,
                        br#"{"id":4,"id":4,"ok":true,"result":"claimed"}"#,
                    ),
                    _ => unreachable!(),
                }
                assert_eq!(peer.read(&mut [0]).unwrap(), 0, "{mode}");
            });
            match (mode, claim(&mut client)) {
                ("partial", Err(SchedulerClientError::Io(error))) => {
                    assert_eq!(error.kind(), io::ErrorKind::UnexpectedEof);
                }
                (
                    "stale" | "wrong-operation" | "foreign-term" | "malformed",
                    Err(SchedulerClientError::Reply),
                ) => {}
                _ => panic!("unexpected claim result for {mode}"),
            }
            assert!(matches!(
                client.begin(deadline()),
                Err(SchedulerClientError::Closed)
            ));
            server.join().unwrap();
        }
    }

    #[test]
    fn inherited_scheduler_rejects_wrong_enrollment_and_oversize_replies() {
        for mode in ["oversize", "wrong-body", "wrong-receipt-time"] {
            let (mut client, mut peer) = pair();
            let server = std::thread::spawn(move || {
                begin(&mut peer);
                let args = args();
                receive(
                    &mut peer,
                    2,
                    json!({ "op": "enrolled_send", "args": args, "queued_at": args.at, "runtime_revision": term() }),
                );
                if mode == "oversize" {
                    peer.write_all(&((FRAME_BYTES + 1) as u32).to_be_bytes())
                        .unwrap();
                } else {
                    let mut value = tail_reply(&args);
                    if mode == "wrong-body" {
                        value["message"]["body"] = json!("substituted");
                    } else {
                        value["receipts"][0]["updated_at"] = json!(At::from_unix_millis(10));
                    }
                    reply(&mut peer, 2, value);
                }
                assert_eq!(peer.read(&mut [0]).unwrap(), 0);
            });
            client.begin(deadline()).unwrap();
            let args = args();
            assert!(matches!(
                client.enroll(&args, &args.at, &term(), deadline()),
                Err(SchedulerClientError::Reply)
            ));
            assert!(matches!(
                client.enroll(&args, &args.at, &term(), deadline()),
                Err(SchedulerClientError::Closed)
            ));
            server.join().unwrap();
        }
    }

    #[test]
    fn inherited_scheduler_refuses_noncanonical_address_before_consuming_id() {
        let (mut client, mut peer) = pair();
        let server = std::thread::spawn(move || {
            begin(&mut peer);
            let args = args();
            receive(
                &mut peer,
                2,
                json!({ "op": "enrolled_send", "args": args, "queued_at": args.at, "runtime_revision": term() }),
            );
            reply(&mut peer, 2, tail_reply(&args));
            assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        });
        client.begin(deadline()).unwrap();
        let args = args();
        let mut noncanonical = args.clone();
        for address in [
            WireAddress::AgentName("Recipient".into()),
            WireAddress::AgentName("all".into()),
            WireAddress::AgentId(AgentId(Iri::parse("urn:fl:agent:recipient").unwrap())),
        ] {
            noncanonical.to = address;
            assert!(matches!(
                client.enroll(&noncanonical, &args.at, &term(), deadline()),
                Err(SchedulerClientError::Request)
            ));
        }
        assert_eq!(
            client
                .enroll(&args, &args.at, &term(), deadline())
                .unwrap()
                .evidence()
                .message
                .to,
            args.to,
        );
        client.close();
        server.join().unwrap();
    }

    #[test]
    fn inherited_scheduler_requires_exact_ack_evidence_and_revokes_before_retire_reply() {
        let (mut client, mut peer) = pair();
        let server = std::thread::spawn(move || {
            begin(&mut peer);
            let (receipt, pin) = ack();
            receive(&mut peer, 2, json!({ "op": "advance", "pin": pin }));
            reply(
                &mut peer,
                2,
                json!({ "ack_held": { "receipt": receipt, "message_seq": 20 } }),
            );
            assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        });
        client.begin(deadline()).unwrap();
        let (receipt, pin) = ack();
        assert!(matches!(
            client.advance(&pin, &receipt, deadline()),
            Err(SchedulerClientError::Reply)
        ));
        server.join().unwrap();

        let (mut client, mut peer) = pair();
        let (seen_tx, seen_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            claim_peer(&mut peer);
            reply(&mut peer, 4, json!("claimed"));
            receive(&mut peer, 5, json!({ "op": "retire" }));
            seen_tx.send(()).unwrap();
            release_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            reply(&mut peer, 5, json!("applied"));
            assert_eq!(peer.read(&mut [0]).unwrap(), 0);
        });
        let ClaimResult::Claimed(permit) = claim(&mut client).unwrap() else {
            panic!("expected a fresh positive claim");
        };
        let retire = std::thread::spawn(move || client.retire(deadline()).unwrap());
        seen_rx.recv_timeout(Duration::from_secs(5)).unwrap();
        assert!(permit.consume().is_none());
        release_tx.send(()).unwrap();
        retire.join().unwrap();
        server.join().unwrap();
    }

    #[test]
    fn inherited_scheduler_closes_after_a_partial_request_reaches_its_deadline() {
        let (mut client, mut peer) = pair();
        let fd = client.stream.as_ref().unwrap().as_raw_fd();
        let capacity: i32 = 4096;
        // SAFETY: the descriptor and the socket option input are valid for this call.
        assert_eq!(
            unsafe {
                libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_SNDBUF,
                    (&capacity as *const i32).cast(),
                    std::mem::size_of_val(&capacity) as libc::socklen_t,
                )
            },
            0
        );
        let (drain_tx, drain_rx) = std::sync::mpsc::channel();
        let server = std::thread::spawn(move || {
            begin(&mut peer);
            drain_rx.recv_timeout(Duration::from_secs(5)).unwrap();
            let mut observed = Vec::new();
            peer.read_to_end(&mut observed).unwrap();
            let size = u32::from_be_bytes(observed[..4].try_into().unwrap()) as usize;
            assert!((5..size + 4).contains(&observed.len()));
        });
        client.begin(deadline()).unwrap();
        let mut args = args();
        args.body = "b".repeat(MAX_WIRE_BODY_BYTES);
        assert!(matches!(
            client.enroll(&args, &args.at, &term(), Instant::now() + Duration::from_secs(1)),
            Err(SchedulerClientError::Io(error)) if error.kind() == io::ErrorKind::TimedOut
        ));
        assert!(matches!(
            client.enroll(&args, &args.at, &term(), deadline()),
            Err(SchedulerClientError::Closed)
        ));
        drain_tx.send(()).unwrap();
        server.join().unwrap();
    }
}
