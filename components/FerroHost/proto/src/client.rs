//! Blocking and async clients. Both use one handshake.
//!
//! A token-proof failure may reconnect once, and only when a fresh validated
//! read of the token file differs from the token that failed. The snapshot
//! used for the proof is taken before `pre_proof`, so a rotation in that hook
//! is a different token on the daemon.

mod preflight;
pub use preflight::resolve_terminal_executable;

use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::auth;
#[cfg(unix)]
use crate::auth::Deadlines;
use crate::endpoint::HostEndpoint;
use crate::frame::{LineReassembler, decode_response_for_minor, encode_request_for_minor};
#[cfg(unix)]
use crate::types::AuthToken;
#[cfg(unix)]
use crate::types::HANDSHAKE_TIMEOUT;
#[cfg(unix)]
use crate::types::constant_time_eq;
use crate::types::{
    FRAME_READ_TIMEOUT, HostError, HostEvent, HostRequest, HostResponse, SessionId, WRITE_TIMEOUT,
};

#[derive(Clone)]
pub struct ConnectOptions {
    pub major: u16,
    pub minor: u16,
    pub pre_proof: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Runs after the token snapshot and before the platform open.
    /// A rename here is still authenticated; it is not a bypass.
    pub pre_connect: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl Default for ConnectOptions {
    fn default() -> Self {
        Self {
            major: crate::PROTO_MAJOR,
            minor: crate::PROTO_MINOR,
            pre_proof: None,
            pre_connect: None,
        }
    }
}

enum ClientIo {
    Closed,
    #[cfg(unix)]
    Unix(tokio::net::UnixStream),
    #[cfg(windows)]
    Pipe(tokio::net::windows::named_pipe::NamedPipeClient),
    #[cfg(test)]
    Mem(tokio::io::DuplexStream),
}

enum SessionMode {
    Rpc,
    Stream,
}

// The split API can pipeline requests. IDs remain increasing across both APIs.
#[derive(Default)]
struct ClientCorrelator {
    last: u64,
    outstanding: std::collections::BTreeSet<u64>,
}

impl ClientCorrelator {
    fn new() -> Self {
        Self::default()
    }
    fn submit(&mut self, id: u64) -> Result<(), HostError> {
        if id == 0 || id <= self.last {
            return Err(HostError::Protocol("request id refused".into()));
        }
        self.outstanding.insert(id);
        self.last = id;
        Ok(())
    }
    fn complete(&mut self, id: u64) -> Result<(), HostError> {
        if !self.outstanding.remove(&id) {
            return Err(HostError::Protocol("response id refused".into()));
        }
        Ok(())
    }
}

pub struct AsyncHostClient {
    io: ClientIo,
    frame_reader: auth::IdleFrameReader,
    major: u16,
    minor: u16,
    extension_features: Option<u64>,
    correlator: ClientCorrelator,
    pending_response: Option<crate::RequestId>,
    frame_timeout: Duration,
    write_timeout: Duration,
    mode: SessionMode,
    endpoint: Option<HostEndpoint>,
}

impl std::fmt::Debug for AsyncHostClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AsyncHostClient")
            .field("major", &self.major)
            .field("minor", &self.minor)
            .finish()
    }
}

fn closed_connection() -> HostError {
    HostError::Protocol("host connection is closed".into())
}

fn pty_spawn_unsupported(error: &HostError) -> bool {
    match error {
        HostError::Unsupported { .. } => true,
        HostError::RpcOutcomeUnknown { .. } => false,
        _ => error.to_string().contains("Unsupported"),
    }
}

// Optional guard installed before wire test processes start. Production and other test
// binaries never install it, including when Cargo unifies this feature.
#[cfg(feature = "hub-test-isolation")]
type TestEndpointValidator = fn(&HostEndpoint) -> Result<(), HostError>;
#[cfg(feature = "hub-test-isolation")]
static TEST_ENDPOINT_VALIDATOR: std::sync::OnceLock<TestEndpointValidator> =
    std::sync::OnceLock::new();

#[cfg(feature = "hub-test-isolation")]
static TEST_BIND_VALIDATOR: std::sync::OnceLock<TestEndpointValidator> = std::sync::OnceLock::new();

#[cfg(feature = "hub-test-isolation")]
#[doc(hidden)]
pub fn install_test_bind_validator(validator: TestEndpointValidator) {
    TEST_BIND_VALIDATOR
        .set(validator)
        .expect("host test bind validator installed twice");
}

#[cfg(feature = "hub-test-isolation")]
pub(crate) fn validate_test_bind(endpoint: &HostEndpoint) -> Result<(), HostError> {
    if let Some(validate) = TEST_BIND_VALIDATOR.get() {
        validate(endpoint)?;
    }
    Ok(())
}

#[cfg(feature = "hub-test-isolation")]
#[doc(hidden)]
pub fn install_test_endpoint_validator(validator: fn(&HostEndpoint) -> Result<(), HostError>) {
    TEST_ENDPOINT_VALIDATOR
        .set(validator)
        .expect("host test validator installed twice");
}

#[cfg(feature = "hub-test-isolation")]
pub(crate) fn validate_test_endpoint(endpoint: &HostEndpoint) -> Result<(), HostError> {
    if let Some(validate) = TEST_ENDPOINT_VALIDATOR.get() {
        validate(endpoint)?;
    }
    Ok(())
}

impl AsyncHostClient {
    pub async fn connect(endpoint: &HostEndpoint) -> Result<Self, HostError> {
        Self::connect_with(endpoint, ConnectOptions::default()).await
    }

    pub async fn connect_with(
        endpoint: &HostEndpoint,
        options: ConnectOptions,
    ) -> Result<Self, HostError> {
        #[cfg(feature = "hub-test-isolation")]
        validate_test_endpoint(endpoint)?;
        #[cfg(unix)]
        {
            let mut client = connect_retry(endpoint, &options).await?;
            client.endpoint = Some(endpoint.clone());
            Ok(client)
        }
        #[cfg(windows)]
        {
            let mut client = crate::transport::windows::connect_client(endpoint, &options).await?;
            client.endpoint = Some(endpoint.clone());
            Ok(client)
        }
        #[cfg(not(any(unix, windows)))]
        {
            let _ = (endpoint, options);
            Err(HostError::Protocol(
                "no host transport on this platform".into(),
            ))
        }
    }

    #[cfg(unix)]
    pub async fn connect_preconnected(
        endpoint: &HostEndpoint,
        stream: tokio::net::UnixStream,
    ) -> Result<Self, HostError> {
        let canonical = canonical_unix(endpoint)?;
        let token = crate::transport::unix::read_token(&canonical)?;
        let mut client = drive_unix(canonical, token, stream, &ConnectOptions::default()).await?;
        client.endpoint = Some(endpoint.clone());
        Ok(client)
    }

    /// A cancelled response wait leaves the request outstanding. Recover it
    /// with `read_response` before sending another request on this connection.
    /// An unrecoverable send or response failure reports `HostError::RpcOutcomeUnknown`.
    pub async fn request(&mut self, request: HostRequest) -> Result<HostResponse, HostError> {
        let id = request.request_id();
        self.send_request(&request, false).await?;
        self.pending_response = Some(id);
        let response = self.read_response().await?;
        if response.request_id() != id {
            return Err(HostError::Protocol("response id does not match".into()));
        }
        Ok(response)
    }

    /// Writes one request and tracks its ID until `read_response` completes it.
    pub async fn write_request(&mut self, request: &HostRequest) -> Result<(), HostError> {
        self.send_request(request, true).await
    }

    async fn send_request(
        &mut self,
        request: &HostRequest,
        allow_pipeline: bool,
    ) -> Result<(), HostError> {
        if !matches!(self.mode, SessionMode::Rpc) {
            return Err(HostError::Protocol(
                "stream connection accepts no RPC".into(),
            ));
        }
        if matches!(self.io, ClientIo::Closed) {
            return Err(self.rpc_error(closed_connection()));
        }
        if let Some(request_id) = self.pending_response {
            return Err(HostError::ResponsePending { request_id });
        }
        if !allow_pipeline && !self.correlator.outstanding.is_empty() {
            return Err(HostError::Protocol(
                "split responses are still outstanding".into(),
            ));
        }
        if !crate::supports_message(self.minor, request.op_name()) {
            return Err(HostError::Protocol(
                "message is not in the negotiated minor".into(),
            ));
        }
        let frame = encode_request_for_minor(self.minor, request)?;
        self.correlator.submit(request.request_id().0)?;
        let deadline = Instant::now() + self.write_timeout;
        // A dropped write can have transmitted only a frame prefix. Own the
        // transport in this future until the complete frame is written.
        let mut io = std::mem::replace(&mut self.io, ClientIo::Closed);
        write_client(&mut io, &frame, deadline)
            .await
            .map_err(|source| self.rpc_error(source))?;
        self.io = io;
        Ok(())
    }

    /// Next response frame. Pair with `write_request` when more than one request is in flight.
    pub async fn read_response(&mut self) -> Result<HostResponse, HostError> {
        if !matches!(self.mode, SessionMode::Rpc) {
            return Err(HostError::Protocol(
                "stream connection accepts no RPC".into(),
            ));
        }
        let frame = self
            .read_frame()
            .await
            .map_err(|source| self.rpc_error(source))?;
        let response = decode_response_for_minor(self.minor, &frame).and_then(|response| {
            self.correlator.complete(response.request_id().0)?;
            Ok(response)
        });
        let response = match response {
            Ok(response) => response,
            Err(source) if !self.correlator.outstanding.is_empty() => {
                self.close_transport();
                return Err(self.rpc_error(source));
            }
            Err(source) => return Err(source),
        };
        if self.pending_response == Some(response.request_id()) {
            self.pending_response = None;
        }
        Ok(response)
    }

    async fn read_frame(&mut self) -> Result<crate::Frame, HostError> {
        let reader = &mut self.frame_reader;
        let timeout = self.frame_timeout;
        let result = match &mut self.io {
            ClientIo::Closed => return Err(closed_connection()),
            #[cfg(unix)]
            ClientIo::Unix(stream) => reader.read(stream, timeout).await,
            #[cfg(windows)]
            ClientIo::Pipe(stream) => reader.read(stream, timeout).await,
            #[cfg(test)]
            ClientIo::Mem(stream) => reader.read(stream, timeout).await,
        };
        if result.is_err() {
            self.close_transport();
        }
        result
    }

    fn close_transport(&mut self) {
        self.io = ClientIo::Closed;
        self.frame_reader = auth::IdleFrameReader::default();
    }

    fn rpc_error(&self, source: HostError) -> HostError {
        let Some(&first_request_id) = self.correlator.outstanding.first() else {
            return source;
        };
        HostError::RpcOutcomeUnknown {
            first_request_id: crate::RequestId(first_request_id),
            pending_count: self.correlator.outstanding.len(),
            source: Box::new(source),
        }
    }

    pub fn negotiated(&self) -> (u16, u16) {
        (self.major, self.minor)
    }

    pub fn allows(&self, name: &str) -> bool {
        crate::supports_message(self.minor, name)
    }

    fn next_request_id(&self) -> Result<crate::RequestId, HostError> {
        self.correlator
            .last
            .checked_add(1)
            .map(crate::RequestId)
            .ok_or_else(|| HostError::Protocol("request id exhausted".into()))
    }

    /// Explicit minor-one operation. Refusal never triggers a legacy fallback.
    pub async fn extension_request(
        &mut self,
        request: crate::ExtensionRequest,
    ) -> Result<crate::ExtensionResponse, HostError> {
        let id = self.next_request_id()?;
        match self.request(HostRequest::Extended { id, request }).await? {
            HostResponse::Extended { response, .. } => Ok(response),
            _ => Err(HostError::Protocol("extension response required".into())),
        }
    }
    /// Query the serving binary. None explicitly means identity is unavailable on
    /// this older host; never synthesize it from this client's compiled version.
    pub async fn host_status(&mut self) -> Result<Option<crate::HostBuildInfo>, HostError> {
        if self.minor < 1 {
            return Ok(None);
        }
        match self
            .extension_request(crate::ExtensionRequest::Capabilities)
            .await?
        {
            crate::ExtensionResponse::Capabilities { features, .. } => {
                if features & crate::HOST_STATUS_FEATURE == 0 {
                    return Ok(None);
                }
            }
            _ => return Err(HostError::Protocol("capabilities response required".into())),
        }
        match self
            .extension_request(crate::ExtensionRequest::HostStatus)
            .await?
        {
            crate::ExtensionResponse::HostStatus { build } => Ok(Some(build)),
            _ => Err(HostError::Protocol("host status response required".into())),
        }
    }

    /// None means this host cannot report retention; it never means zero usage.
    pub async fn pty_retention_status(
        &mut self,
    ) -> Result<Option<crate::PtyRetentionStatus>, HostError> {
        if self.minor < 1 {
            return Ok(None);
        }
        match self
            .extension_request(crate::ExtensionRequest::Capabilities)
            .await?
        {
            crate::ExtensionResponse::Capabilities { features, .. } => {
                if features & crate::PTY_RETENTION_FEATURE == 0 {
                    return Ok(None);
                }
            }
            _ => return Err(HostError::Protocol("capabilities response required".into())),
        }
        match self
            .extension_request(crate::ExtensionRequest::PtyRetentionStatus)
            .await?
        {
            crate::ExtensionResponse::PtyRetentionStatus { status } => Ok(Some(status)),
            _ => Err(HostError::Protocol(
                "PTY retention status response required".into(),
            )),
        }
    }

    // Raw protocol requests retain their existing refusal shape. Typed helpers
    // enrich failures once, without resending the mutation or recursively diagnosing.
    async fn diagnosed_extension_request(
        &mut self,
        request: crate::ExtensionRequest,
    ) -> Result<crate::ExtensionResponse, HostError> {
        use crate::{ExtensionRefusal as F, ExtensionRequest as R, ExtensionResponse as S};
        let stream = match &request {
            R::ClaimController { stream }
            | R::SubscribeReliable { stream, .. }
            | R::Observe { stream, .. }
            | R::SendLine { stream, .. }
            | R::SignalSession { stream, .. }
            | R::KillSession { stream, .. }
            | R::Write { stream, .. }
            | R::CaptureRendered { stream }
            | R::CaptureRenderedCursorStyle { stream }
            | R::Resize { stream, .. } => Some(stream.clone()),
            R::Ack { cursor, .. } => Some(cursor.stream.clone()),
            _ => None,
        };
        let pty_capacity = matches!(
            &request,
            R::SpawnSession {
                mode: crate::SessionMode::Pty,
                ..
            } | R::Resize { .. }
        );
        let response = self.extension_request(request).await?;
        if matches!(
            &response,
            S::Refused {
                code: F::StaleEpoch
            }
        ) && let Some(stream) = stream
        {
            let diagnostic = self.pty_retention_status().await.ok().flatten();
            let evicted = diagnostic
                .as_ref()
                .is_some_and(|s| s.recent_evictions.contains(&stream));
            return Err(if evicted {
                HostError::PtyEpochEvicted { stream }
            } else {
                HostError::StaleEpoch { stream }
            });
        }
        if pty_capacity
            && matches!(
                &response,
                S::Refused {
                    code: F::ResourceLimit
                }
            )
        {
            let usage = match self.pty_retention_status().await.ok().flatten() {
                Some(s) => format!(
                    "{} / {} bytes reserved",
                    s.projection_reserved_bytes, s.projection_limit_bytes
                ),
                None => "usage/limit unavailable on this host".into(),
            };
            return Err(HostError::Protocol(format!(
                "PTY operation refused (ResourceLimit); projection capacity is one possible cause ({usage}). Inspect fl host status; reduce geometry or scrollback, or stop unused live sessions. The host does not identify the specific spawn failure."
            )));
        }
        Ok(response)
    }

    /// Probe current session ownership support without consulting or filling the capability cache.
    pub async fn supports_session_owner(&mut self) -> Result<bool, HostError> {
        Ok(self.probe_extension_features().await? & crate::SESSION_OWNER_FEATURE != 0)
    }

    pub async fn supports_writable_session_owner(&mut self) -> Result<bool, HostError> {
        Ok(self.probe_extension_features().await? & crate::WRITABLE_SESSION_OWNER_FEATURE != 0)
    }

    /// False for missing/mismatched ownership or an older host without this capability.
    /// The caller must use the same stream for the subsequent controller claim and mutation.
    pub async fn check_session_owner(
        &mut self,
        stream: crate::StreamId,
        hosted_id: &str,
    ) -> Result<bool, HostError> {
        if hosted_id.is_empty() || hosted_id.len() > crate::MAX_HOSTED_OWNER_BYTES || self.minor < 1
        {
            return Ok(false);
        }
        if self.extension_features().await? & crate::SESSION_OWNER_FEATURE == 0 {
            return Ok(false);
        }
        match self
            .extension_request(crate::ExtensionRequest::CheckSessionOwner {
                stream,
                hosted_id: hosted_id.to_owned(),
            })
            .await?
        {
            crate::ExtensionResponse::SessionOwner { matches } => Ok(matches),
            _ => Err(HostError::Protocol(
                "session owner response required".into(),
            )),
        }
    }

    /// Check one current stream without maintenance, a controller claim or an input operation.
    pub async fn check_writable_session_owner(
        &mut self,
        stream: crate::StreamId,
        hosted_id: &str,
    ) -> Result<bool, HostError> {
        if hosted_id.is_empty() || hosted_id.len() > crate::MAX_HOSTED_OWNER_BYTES {
            return Ok(false);
        }
        if self.extension_features().await? & crate::WRITABLE_SESSION_OWNER_FEATURE == 0 {
            return Err(HostError::Unsupported {
                subject: "writable session ownership",
            });
        }
        match self
            .extension_request(crate::ExtensionRequest::CheckWritableSessionOwner {
                stream,
                hosted_id: hosted_id.to_owned(),
            })
            .await?
        {
            crate::ExtensionResponse::SessionOwner { matches } => Ok(matches),
            _ => Err(HostError::Protocol(
                "session owner response required".into(),
            )),
        }
    }

    /// Look up private evidence from the exact hosted launch. Older hosts and
    /// a different current Host instance report unavailable without a lookup.
    pub async fn hosted_exit_evidence(
        &mut self,
        stream: crate::StreamId,
        hosted_id: &str,
    ) -> Result<crate::HostedExitEvidenceStatus, HostError> {
        use crate::HostedExitEvidenceStatus as E;
        use crate::{ExtensionRefusal as F, ExtensionRequest as R, ExtensionResponse as S};
        if self.minor < 1 || hosted_id.is_empty() || hosted_id.len() > crate::MAX_HOSTED_OWNER_BYTES
        {
            return Ok(E::Unavailable);
        }
        match self.extension_request(R::Capabilities).await? {
            S::Capabilities { host, features, .. } => {
                if host != stream.host || features & crate::HOSTED_EXIT_EVIDENCE_FEATURE == 0 {
                    return Ok(E::Unavailable);
                }
            }
            S::Refused {
                code: F::Unsupported,
            } => return Ok(E::Unavailable),
            _ => return Err(HostError::Protocol("capabilities response required".into())),
        }
        match self
            .extension_request(R::HostedExitEvidence {
                stream: stream.clone(),
                hosted_id: hosted_id.to_owned(),
            })
            .await?
        {
            S::HostedExitEvidence { status } => {
                if matches!(&status, E::Exited(evidence) if evidence.stream != stream) {
                    return Err(HostError::Protocol(
                        "hosted exit evidence stream mismatch".into(),
                    ));
                }
                Ok(status)
            }
            S::Refused {
                code: F::Unsupported,
            } => Ok(E::Unavailable),
            S::Refused { code } => Err(HostError::Protocol(format!(
                "hosted exit evidence refused ({code:?})"
            ))),
            _ => Err(HostError::Protocol(
                "hosted exit evidence response required".into(),
            )),
        }
    }

    pub async fn claim_controller(
        &mut self,
        stream: crate::StreamId,
    ) -> Result<ReliableControllerGrant, HostError> {
        match self
            .diagnosed_extension_request(crate::ExtensionRequest::ClaimController { stream })
            .await?
        {
            crate::ExtensionResponse::Controller {
                lease,
                acked,
                latest,
            } => Ok(ReliableControllerGrant {
                lease,
                acked,
                latest,
            }),
            other => Err(HostError::Protocol(format!(
                "controller refused: {other:?}"
            ))),
        }
    }
    pub async fn subscribe_reliable(
        &mut self,
        stream: crate::StreamId,
        lease: crate::ControllerLease,
        after: Option<u64>,
    ) -> Result<ReliableEventStream, HostError> {
        let response = self
            .diagnosed_extension_request(crate::ExtensionRequest::SubscribeReliable {
                stream: stream.clone(),
                lease,
                after_seq: after,
            })
            .await?;
        let (ticket, acked) = match response {
            crate::ExtensionResponse::Subscription { ticket, acked, .. } => (ticket, acked),
            other => {
                return Err(HostError::Protocol(format!(
                    "subscription refused: {other:?}"
                )));
            }
        };
        let endpoint = self
            .endpoint
            .as_ref()
            .ok_or_else(|| HostError::Protocol("event endpoint unavailable".into()))?;
        let event = Self::connect_with(
            endpoint,
            ConnectOptions {
                major: self.major,
                minor: self.minor,
                ..ConnectOptions::default()
            },
        )
        .await?;
        let inner = event.open_extension_stream(ticket).await?;
        let seq = after.unwrap_or(acked);
        Ok(ReliableEventStream {
            inner,
            reassembly: crate::ReliableReassembler::for_stream(stream.clone(), seq),
            cursor: crate::Cursor { stream, seq },
        })
    }
    /// Call only after durable application, ownership mapping and cursor commit.
    pub async fn ack(
        &mut self,
        cursor: crate::Cursor,
        lease: crate::ControllerLease,
    ) -> Result<u64, HostError> {
        match self
            .diagnosed_extension_request(crate::ExtensionRequest::Ack { cursor, lease })
            .await?
        {
            crate::ExtensionResponse::Acked { through } => Ok(through),
            other => Err(HostError::Protocol(format!("ack refused: {other:?}"))),
        }
    }

    /// Request the legacy child inventory. None means an unexpected correlated response.
    pub async fn list_legacy_children(
        &mut self,
    ) -> Result<Option<Vec<crate::HostedChild>>, HostError> {
        let id = self.next_request_id()?;
        match self.request(HostRequest::List { id }).await? {
            HostResponse::Listed { children, .. } => Ok(Some(children)),
            _ => Ok(None),
        }
    }

    pub async fn list_sessions(&mut self) -> Result<Vec<crate::SessionSummary>, HostError> {
        match self
            .diagnosed_extension_request(crate::ExtensionRequest::ListSessions)
            .await?
        {
            crate::ExtensionResponse::Sessions { records } => Ok(records),
            other => Err(HostError::Protocol(format!(
                "list_sessions refused: {other:?}"
            ))),
        }
    }

    pub async fn spawn_reliable_session(
        &mut self,
        spec: crate::SpawnSpec,
    ) -> Result<(crate::StreamId, crate::ChildState), HostError> {
        match self
            .diagnosed_extension_request(crate::ExtensionRequest::SpawnSession {
                spec,
                mode: crate::SessionMode::ReliablePipe,
                pty: None,
            })
            .await?
        {
            crate::ExtensionResponse::Session { stream, state } => Ok((stream, state)),
            other => Err(HostError::Protocol(format!(
                "spawn_session refused: {other:?}"
            ))),
        }
    }

    pub async fn spawn_pty_session(
        &mut self,
        spec: crate::SpawnSpec,
        pty: Option<crate::PtyOptions>,
    ) -> Result<(crate::StreamId, crate::ChildState), HostError> {
        match self
            .diagnosed_extension_request(crate::ExtensionRequest::SpawnSession {
                spec,
                mode: crate::SessionMode::Pty,
                pty,
            })
            .await?
        {
            crate::ExtensionResponse::Session { stream, state } => Ok((stream, state)),
            other => Err(HostError::Protocol(format!(
                "spawn_pty_session refused: {other:?}"
            ))),
        }
    }

    /// Use a native PTY when preferred, with the reliable-pipe PTY encoding for
    /// older hosts. The input kind is set for each request.
    pub async fn spawn_terminal_session(
        &mut self,
        mut spec: crate::SpawnSpec,
        prefer_pty: bool,
    ) -> Result<(crate::StreamId, crate::ChildState), HostError> {
        if prefer_pty {
            spec.kind = crate::SpawnKind::Pty;
            match self.spawn_pty_session(spec.clone(), None).await {
                Ok(session) => return Ok(session),
                Err(error) if pty_spawn_unsupported(&error) => {}
                Err(error) => return Err(error),
            }
        }
        const LEGACY_PTY_ENV: &str = "FL_HOST_PTY";
        spec.kind = crate::SpawnKind::Pipe;
        spec.env_allow.insert(LEGACY_PTY_ENV.into());
        spec.env.insert(LEGACY_PTY_ENV.into(), "1".into());
        self.spawn_reliable_session(spec).await
    }

    pub async fn send_line(
        &mut self,
        stream: crate::StreamId,
        lease: crate::ControllerLease,
        line: String,
    ) -> Result<crate::SendOutcome, HostError> {
        match self
            .diagnosed_extension_request(crate::ExtensionRequest::SendLine {
                stream,
                lease,
                line,
            })
            .await?
        {
            crate::ExtensionResponse::Input { outcome } => Ok(outcome),
            other => Err(HostError::Protocol(format!("send_line refused: {other:?}"))),
        }
    }

    pub async fn write_raw(
        &mut self,
        stream: crate::StreamId,
        lease: crate::ControllerLease,
        bytes: Vec<u8>,
    ) -> Result<crate::SendOutcome, HostError> {
        let bytes = crate::RawInput::new(bytes)?;
        match self
            .diagnosed_extension_request(crate::ExtensionRequest::Write {
                stream,
                lease,
                bytes,
            })
            .await?
        {
            crate::ExtensionResponse::Input { outcome } => Ok(outcome),
            other => Err(HostError::Protocol(format!("write_raw refused: {other:?}"))),
        }
    }

    pub async fn signal_session(
        &mut self,
        stream: crate::StreamId,
        lease: crate::ControllerLease,
        signal: crate::SignalKind,
    ) -> Result<(), HostError> {
        match self
            .diagnosed_extension_request(crate::ExtensionRequest::SignalSession {
                stream,
                lease,
                signal,
            })
            .await?
        {
            crate::ExtensionResponse::Controlled => Ok(()),
            other => Err(HostError::Protocol(format!(
                "signal_session refused: {other:?}"
            ))),
        }
    }

    pub async fn kill_session(
        &mut self,
        stream: crate::StreamId,
        lease: crate::ControllerLease,
    ) -> Result<(), HostError> {
        match self
            .diagnosed_extension_request(crate::ExtensionRequest::KillSession { stream, lease })
            .await?
        {
            crate::ExtensionResponse::Controlled => Ok(()),
            other => Err(HostError::Protocol(format!(
                "kill_session refused: {other:?}"
            ))),
        }
    }

    async fn extension_features(&mut self) -> Result<u64, HostError> {
        if self.minor < 1 {
            return Ok(0);
        }
        if let Some(features) = self.extension_features {
            return Ok(features);
        }
        let features = self.probe_extension_features().await?;
        self.extension_features = Some(features);
        Ok(features)
    }

    async fn probe_extension_features(&mut self) -> Result<u64, HostError> {
        let crate::ExtensionResponse::Capabilities { features, .. } = self
            .extension_request(crate::ExtensionRequest::Capabilities)
            .await?
        else {
            return Err(HostError::Protocol("capabilities response required".into()));
        };
        Ok(features)
    }

    async fn require_rendered_pty(&mut self) -> Result<u64, HostError> {
        let features = self.extension_features().await?;
        if features & crate::RENDERED_PTY_FEATURE != 0 {
            Ok(features)
        } else {
            Err(HostError::Unsupported {
                subject: "rendered PTY",
            })
        }
    }

    pub async fn capture_rendered(
        &mut self,
        stream: crate::StreamId,
    ) -> Result<crate::RenderedScreen, HostError> {
        self.capture_rendered_inner(stream, false)
            .await
            .map(|(screen, _)| screen)
    }

    /// Return the rendered screen and an optional dim suffix line. On legacy
    /// hosts, use the plain capture and leave the dim suffix unproven.
    pub async fn capture_rendered_cursor_style(
        &mut self,
        stream: crate::StreamId,
    ) -> Result<(crate::RenderedScreen, Option<u16>), HostError> {
        self.capture_rendered_inner(stream, true).await
    }

    async fn capture_rendered_inner(
        &mut self,
        stream: crate::StreamId,
        include_cursor_style: bool,
    ) -> Result<(crate::RenderedScreen, Option<u16>), HostError> {
        let features = self.require_rendered_pty().await?;
        let styled = include_cursor_style && features & crate::RENDERED_CURSOR_STYLE_FEATURE != 0;
        let request = if styled {
            crate::ExtensionRequest::CaptureRenderedCursorStyle {
                stream: stream.clone(),
            }
        } else {
            crate::ExtensionRequest::CaptureRendered {
                stream: stream.clone(),
            }
        };
        let (screen, dim_suffix_line) = match self.diagnosed_extension_request(request).await? {
            crate::ExtensionResponse::RenderedCapture { screen } if !styled => (screen, None),
            crate::ExtensionResponse::RenderedCursorStyleCapture {
                screen,
                dim_suffix_line,
            } if styled => (screen, dim_suffix_line),
            crate::ExtensionResponse::Refused { code } => {
                return Err(HostError::CaptureRefused { stream, code });
            }
            _ => {
                return Err(HostError::Protocol(
                    "rendered capture response required".into(),
                ));
            }
        };
        if screen.stream != stream {
            return Err(HostError::StaleEpoch { stream });
        }
        Ok((screen, dim_suffix_line))
    }

    pub async fn resize_session(
        &mut self,
        stream: crate::StreamId,
        lease: crate::ControllerLease,
        cols: u16,
        rows: u16,
    ) -> Result<u64, HostError> {
        self.require_rendered_pty().await?;
        match self
            .diagnosed_extension_request(crate::ExtensionRequest::Resize {
                stream,
                lease,
                cols,
                rows,
            })
            .await?
        {
            crate::ExtensionResponse::Resized {
                projection_revision,
                ..
            } => Ok(projection_revision),
            other => Err(HostError::Protocol(format!(
                "resize_session refused: {other:?}"
            ))),
        }
    }

    /// Capture raw output from this exact launch, including retained output.
    pub async fn capture_stream_output(
        &mut self,
        stream: crate::StreamId,
        max_bytes: u32,
    ) -> Result<String, HostError> {
        if self.extension_features().await? & crate::EXACT_RAW_CAPTURE_FEATURE == 0 {
            return Err(HostError::Unsupported {
                subject: "exact raw capture",
            });
        }
        match self
            .extension_request(crate::ExtensionRequest::CaptureStreamOutput {
                stream: stream.clone(),
                max_bytes,
            })
            .await?
        {
            crate::ExtensionResponse::CapturedOutput { text } => Ok(text),
            crate::ExtensionResponse::Refused { code } => {
                Err(HostError::CaptureRefused { stream, code })
            }
            _ => Err(HostError::Protocol("raw capture response required".into())),
        }
    }

    /// Capture raw output from whichever launch is current for this name.
    pub async fn capture_output(
        &mut self,
        session: crate::SessionId,
        max_bytes: u32,
    ) -> Result<String, HostError> {
        match self
            .diagnosed_extension_request(crate::ExtensionRequest::CaptureOutput {
                session,
                max_bytes,
            })
            .await?
        {
            crate::ExtensionResponse::CapturedOutput { text } => Ok(text),
            other => Err(HostError::Protocol(format!(
                "capture_output refused: {other:?}"
            ))),
        }
    }

    /// Returns the underlying Unix stream.
    ///
    /// # Panics
    ///
    /// Panics if an interrupted write or a terminal RPC or framing failure
    /// has closed the transport.
    #[cfg(unix)]
    pub fn into_stream(self) -> tokio::net::UnixStream {
        match self.io {
            ClientIo::Closed => panic!("host connection is closed"),
            ClientIo::Unix(stream) => stream,
            #[cfg(test)]
            ClientIo::Mem(_) => panic!("memory client has no unix stream"),
        }
    }

    /// Opens this independently authenticated connection as an explicit extension
    /// stream. A ticket is not an implicit upgrade of a legacy event connection.
    pub async fn open_extension_stream(
        mut self,
        ticket: crate::Ticket,
    ) -> Result<ExtensionEventStream, HostError> {
        crate::extension::require_minor(self.minor)?;
        let id = self
            .correlator
            .last
            .checked_add(1)
            .ok_or_else(|| HostError::Protocol("request id exhausted".into()))?;
        let response = self
            .request(HostRequest::Extended {
                id: crate::RequestId(id),
                request: crate::ExtensionRequest::OpenStream { ticket },
            })
            .await?;
        if !matches!(
            response,
            HostResponse::Extended {
                response: crate::ExtensionResponse::Opened,
                ..
            }
        ) {
            return Err(HostError::Protocol("extension stream did not open".into()));
        }
        self.mode = SessionMode::Stream;
        Ok(ExtensionEventStream { client: self })
    }

    /// Returns the underlying Windows named pipe.
    ///
    /// # Panics
    ///
    /// Panics if an interrupted write or a terminal RPC or framing failure
    /// has closed the transport.
    #[cfg(windows)]
    pub fn into_pipe(self) -> tokio::net::windows::named_pipe::NamedPipeClient {
        match self.io {
            ClientIo::Closed => panic!("host connection is closed"),
            ClientIo::Pipe(pipe) => pipe,
            #[cfg(test)]
            ClientIo::Mem(_) => panic!("memory client has no pipe"),
        }
    }

    #[cfg(windows)]
    pub(crate) fn from_pipe(
        pipe: tokio::net::windows::named_pipe::NamedPipeClient,
        major: u16,
        minor: u16,
    ) -> Self {
        Self {
            io: ClientIo::Pipe(pipe),
            frame_reader: auth::IdleFrameReader::default(),
            major,
            minor,
            extension_features: None,
            correlator: ClientCorrelator::new(),
            pending_response: None,
            frame_timeout: FRAME_READ_TIMEOUT,
            write_timeout: WRITE_TIMEOUT,
            mode: SessionMode::Rpc,
            endpoint: None,
        }
    }
}

pub struct BlockingHostClient {
    // `inner` is declared first so it drops while `runtime` is still alive.
    inner: AsyncHostClient,
    runtime: tokio::runtime::Runtime,
}

impl BlockingHostClient {
    pub fn connect(endpoint: &HostEndpoint) -> Result<Self, HostError> {
        Self::connect_with(endpoint, ConnectOptions::default())
    }

    pub fn connect_with(
        endpoint: &HostEndpoint,
        options: ConnectOptions,
    ) -> Result<Self, HostError> {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .map_err(|err| HostError::Io(err.to_string()))?;
        let endpoint = endpoint.clone();
        let inner = runtime.block_on(AsyncHostClient::connect_with(&endpoint, options))?;
        Ok(Self { inner, runtime })
    }

    pub fn negotiated(&self) -> (u16, u16) {
        self.inner.negotiated()
    }

    pub fn request(&mut self, request: HostRequest) -> Result<HostResponse, HostError> {
        self.runtime.block_on(self.inner.request(request))
    }

    pub fn write_request(&mut self, request: &HostRequest) -> Result<(), HostError> {
        self.runtime.block_on(self.inner.write_request(request))
    }

    pub fn read_response(&mut self) -> Result<HostResponse, HostError> {
        self.runtime.block_on(self.inner.read_response())
    }

    pub fn extension_request(
        &mut self,
        request: crate::ExtensionRequest,
    ) -> Result<crate::ExtensionResponse, HostError> {
        self.runtime.block_on(self.inner.extension_request(request))
    }

    /// None means the daemon does not support build identity telemetry.
    pub fn host_status(&mut self) -> Result<Option<crate::HostBuildInfo>, HostError> {
        self.runtime.block_on(self.inner.host_status())
    }

    pub fn pty_retention_status(&mut self) -> Result<Option<crate::PtyRetentionStatus>, HostError> {
        self.runtime.block_on(self.inner.pty_retention_status())
    }

    pub fn supports_session_owner(&mut self) -> Result<bool, HostError> {
        self.runtime.block_on(self.inner.supports_session_owner())
    }

    pub fn supports_writable_session_owner(&mut self) -> Result<bool, HostError> {
        self.runtime
            .block_on(self.inner.supports_writable_session_owner())
    }

    pub fn check_session_owner(
        &mut self,
        stream: crate::StreamId,
        hosted_id: &str,
    ) -> Result<bool, HostError> {
        self.runtime
            .block_on(self.inner.check_session_owner(stream, hosted_id))
    }

    /// Read-only ownership and writable-input check for this exact stream epoch.
    pub fn check_writable_session_owner(
        &mut self,
        stream: crate::StreamId,
        hosted_id: &str,
    ) -> Result<bool, HostError> {
        self.runtime
            .block_on(self.inner.check_writable_session_owner(stream, hosted_id))
    }

    pub fn hosted_exit_evidence(
        &mut self,
        stream: crate::StreamId,
        hosted_id: &str,
    ) -> Result<crate::HostedExitEvidenceStatus, HostError> {
        self.runtime
            .block_on(self.inner.hosted_exit_evidence(stream, hosted_id))
    }

    pub fn list_legacy_children(&mut self) -> Result<Option<Vec<crate::HostedChild>>, HostError> {
        self.runtime.block_on(self.inner.list_legacy_children())
    }

    pub fn list_sessions(&mut self) -> Result<Vec<crate::SessionSummary>, HostError> {
        self.runtime.block_on(self.inner.list_sessions())
    }

    pub fn spawn_reliable_session(
        &mut self,
        spec: crate::SpawnSpec,
    ) -> Result<(crate::StreamId, crate::ChildState), HostError> {
        self.runtime
            .block_on(self.inner.spawn_reliable_session(spec))
    }

    pub fn spawn_pty_session(
        &mut self,
        spec: crate::SpawnSpec,
        pty: Option<crate::PtyOptions>,
    ) -> Result<(crate::StreamId, crate::ChildState), HostError> {
        self.runtime
            .block_on(self.inner.spawn_pty_session(spec, pty))
    }

    pub fn spawn_terminal_session(
        &mut self,
        spec: crate::SpawnSpec,
        prefer_pty: bool,
    ) -> Result<(crate::StreamId, crate::ChildState), HostError> {
        self.runtime
            .block_on(self.inner.spawn_terminal_session(spec, prefer_pty))
    }

    pub fn claim_controller(
        &mut self,
        stream: crate::StreamId,
    ) -> Result<ReliableControllerGrant, HostError> {
        self.runtime.block_on(self.inner.claim_controller(stream))
    }

    pub fn send_line(
        &mut self,
        stream: crate::StreamId,
        lease: crate::ControllerLease,
        line: String,
    ) -> Result<crate::SendOutcome, HostError> {
        self.runtime
            .block_on(self.inner.send_line(stream, lease, line))
    }

    pub fn write_raw(
        &mut self,
        stream: crate::StreamId,
        lease: crate::ControllerLease,
        bytes: Vec<u8>,
    ) -> Result<crate::SendOutcome, HostError> {
        self.runtime
            .block_on(self.inner.write_raw(stream, lease, bytes))
    }

    pub fn signal_session(
        &mut self,
        stream: crate::StreamId,
        lease: crate::ControllerLease,
        signal: crate::SignalKind,
    ) -> Result<(), HostError> {
        self.runtime
            .block_on(self.inner.signal_session(stream, lease, signal))
    }

    pub fn kill_session(
        &mut self,
        stream: crate::StreamId,
        lease: crate::ControllerLease,
    ) -> Result<(), HostError> {
        self.runtime
            .block_on(self.inner.kill_session(stream, lease))
    }

    pub fn capture_rendered(
        &mut self,
        stream: crate::StreamId,
    ) -> Result<crate::RenderedScreen, HostError> {
        self.runtime.block_on(self.inner.capture_rendered(stream))
    }

    /// Blocking counterpart of `AsyncHostClient::capture_rendered_cursor_style`.
    pub fn capture_rendered_cursor_style(
        &mut self,
        stream: crate::StreamId,
    ) -> Result<(crate::RenderedScreen, Option<u16>), HostError> {
        self.runtime
            .block_on(self.inner.capture_rendered_cursor_style(stream))
    }

    pub fn resize_session(
        &mut self,
        stream: crate::StreamId,
        lease: crate::ControllerLease,
        cols: u16,
        rows: u16,
    ) -> Result<u64, HostError> {
        self.runtime
            .block_on(self.inner.resize_session(stream, lease, cols, rows))
    }

    /// Capture a selected PTY, or explicitly read the current launch by name
    /// when no stream is supplied.
    pub fn capture_rendered_or_raw(
        &mut self,
        pty_stream: Option<crate::StreamId>,
        session: crate::SessionId,
        max_bytes: u32,
    ) -> Result<String, HostError> {
        match pty_stream {
            Some(stream) if stream.session == session => {
                self.capture_stream_rendered_or_raw(stream, max_bytes)
            }
            Some(_) => Err(HostError::Protocol(
                "capture stream and session did not match".into(),
            )),
            None => self.capture_output(session, max_bytes),
        }
    }

    /// Prefer an exact rendered PTY snapshot. If rendering is unavailable,
    /// capture raw output from the same stream.
    pub fn capture_stream_rendered_or_raw(
        &mut self,
        stream: crate::StreamId,
        max_bytes: u32,
    ) -> Result<String, HostError> {
        use crate::ExtensionRefusal as F;
        match self.capture_rendered(stream.clone()) {
            Ok(screen) => Ok(screen.contents),
            Err(
                HostError::Unsupported { .. }
                | HostError::CaptureRefused {
                    code:
                        F::Unsupported
                        | F::UnsupportedSchema
                        | F::WrongMode
                        | F::SnapshotNotReady
                        | F::ProjectionUnavailable
                        | F::ResourceLimit
                        | F::Io,
                    ..
                },
            ) => self.capture_stream_output(stream, max_bytes),
            Err(error) => Err(error),
        }
    }

    /// Blocking counterpart of `AsyncHostClient::capture_stream_output`.
    pub fn capture_stream_output(
        &mut self,
        stream: crate::StreamId,
        max_bytes: u32,
    ) -> Result<String, HostError> {
        self.runtime
            .block_on(self.inner.capture_stream_output(stream, max_bytes))
    }

    /// Capture raw output from whichever launch is current for this name.
    pub fn capture_output(
        &mut self,
        session: crate::SessionId,
        max_bytes: u32,
    ) -> Result<String, HostError> {
        self.runtime
            .block_on(self.inner.capture_output(session, max_bytes))
    }
}

pub struct ExtensionEventStream {
    client: AsyncHostClient,
}
impl ExtensionEventStream {
    pub async fn next_frame(&mut self) -> Result<crate::ExtensionFrame, HostError> {
        let frame = self.client.read_frame().await?;
        crate::decode_extension_frame(self.client.minor, &frame)
    }
}

pub struct HostEventStream {
    client: AsyncHostClient,
    lines: LineReassembler,
}

impl HostEventStream {
    pub async fn next(&mut self) -> Result<HostEvent, HostError> {
        loop {
            let frame = match self.client.read_frame().await {
                Ok(frame) => frame,
                Err(err) => {
                    self.lines.discard_chain();
                    return Err(err);
                }
            };
            if frame.kind == crate::FrameKind::Line {
                match self.lines.push_frame_for_minor(self.client.minor, &frame) {
                    Ok(Some(event)) => return Ok(event),
                    Ok(None) => continue,
                    Err(err) => {
                        self.lines.discard_chain();
                        return Err(err);
                    }
                }
            }
            if self.lines.has_open_chain() {
                self.lines.discard_chain();
                return Err(HostError::Protocol(
                    "control frame interleaved with a line chain".into(),
                ));
            }
            if frame.kind == crate::FrameKind::Event {
                let event = serde_json::from_slice(&frame.payload)
                    .map_err(|err| HostError::Protocol(err.to_string()))?;
                return Ok(HostEvent::Control(event));
            }
            return Err(HostError::Protocol(
                "unexpected frame on an event stream".into(),
            ));
        }
    }
}

pub async fn events(
    endpoint: &HostEndpoint,
    filter: Option<SessionId>,
) -> Result<HostEventStream, HostError> {
    let mut client = AsyncHostClient::connect(endpoint).await?;
    let response = client
        .request(HostRequest::Events {
            id: crate::RequestId(1),
            session: filter,
        })
        .await?;
    if !matches!(response, HostResponse::Subscribed { .. }) {
        return Err(HostError::Protocol("events did not subscribe".into()));
    }
    client.mode = SessionMode::Stream;
    Ok(HostEventStream {
        client,
        lines: LineReassembler::new(),
    })
}

#[cfg(unix)]
async fn connect_retry(
    endpoint: &HostEndpoint,
    options: &ConnectOptions,
) -> Result<AsyncHostClient, HostError> {
    let canonical = canonical_unix(endpoint)?;
    let first = crate::transport::unix::read_token(&canonical)?;
    match connect_unix(&canonical, &first, options).await {
        Err(HostError::Auth) => {
            let fresh = crate::transport::unix::read_token(&canonical)?;
            if constant_time_eq(fresh.as_bytes(), first.as_bytes()) {
                Err(HostError::Auth)
            } else {
                connect_unix(&canonical, &fresh, options).await
            }
        }
        other => other,
    }
}

#[cfg(unix)]
async fn connect_unix(
    endpoint: &HostEndpoint,
    token: &AuthToken,
    options: &ConnectOptions,
) -> Result<AsyncHostClient, HostError> {
    if let Some(hook) = &options.pre_connect {
        hook();
    }
    // Recheck immediately before each connect, including auth retries and test hooks.
    #[cfg(feature = "hub-test-isolation")]
    validate_test_endpoint(endpoint)?;
    let stream = tokio::net::UnixStream::connect(endpoint.socket_path())
        .await
        .map_err(|err| HostError::Io(err.to_string()))?;
    drive_unix(endpoint.clone(), *token, stream, options).await
}

#[cfg(unix)]
async fn drive_unix(
    endpoint: HostEndpoint,
    token: AuthToken,
    stream: tokio::net::UnixStream,
    options: &ConnectOptions,
) -> Result<AsyncHostClient, HostError> {
    use std::os::fd::AsRawFd;
    crate::transport::unix::peer_of(stream.as_raw_fd())?;
    let hook = options.pre_proof.as_ref().map(|hook| hook.as_ref());
    let (stream, major, minor) = auth::drive_client(
        stream,
        &endpoint.identity_bytes(),
        &token,
        options.major,
        options.minor,
        client_deadlines(),
        None,
        hook,
    )
    .await?;
    Ok(AsyncHostClient {
        io: ClientIo::Unix(stream),
        frame_reader: auth::IdleFrameReader::default(),
        major,
        minor,
        extension_features: None,
        correlator: ClientCorrelator::new(),
        pending_response: None,
        frame_timeout: FRAME_READ_TIMEOUT,
        write_timeout: WRITE_TIMEOUT,
        mode: SessionMode::Rpc,
        endpoint: None,
    })
}

#[cfg(unix)]
fn canonical_unix(endpoint: &HostEndpoint) -> Result<HostEndpoint, HostError> {
    let path = crate::transport::unix::canonical_socket(endpoint.socket_path())?;
    HostEndpoint::unix(path)
}

#[cfg(unix)]
fn client_deadlines() -> Deadlines {
    Deadlines {
        handshake: HANDSHAKE_TIMEOUT,
        frame: FRAME_READ_TIMEOUT,
        write: WRITE_TIMEOUT,
    }
}

async fn write_client(
    io: &mut ClientIo,
    frame: &crate::Frame,
    deadline: Instant,
) -> Result<(), HostError> {
    match io {
        ClientIo::Closed => Err(HostError::Protocol("host connection is closed".into())),
        #[cfg(unix)]
        ClientIo::Unix(stream) => auth::write_frame_async(stream, frame, deadline).await,
        #[cfg(windows)]
        ClientIo::Pipe(stream) => auth::write_frame_async(stream, frame, deadline).await,
        #[cfg(test)]
        ClientIo::Mem(stream) => auth::write_frame_async(stream, frame, deadline).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::frame::{Frame, FrameKind, line_fragment, write_frame};
    use crate::types::{ChildExit, ControlEvent, HostEvent, SessionEpoch, SessionId};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    fn write_one(bytes: &mut Vec<u8>, frame: &Frame) {
        write_frame(bytes, frame).unwrap();
    }

    async fn send(stream: &mut tokio::io::DuplexStream, frame: &Frame) {
        let mut bytes = Vec::new();
        write_one(&mut bytes, frame);
        stream.write_all(&bytes).await.unwrap();
    }

    fn memory_stream() -> (HostEventStream, tokio::io::DuplexStream) {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let events = HostEventStream {
            client: AsyncHostClient {
                io: ClientIo::Mem(client),
                frame_reader: auth::IdleFrameReader::default(),
                major: 1,
                minor: 0,
                extension_features: None,
                correlator: ClientCorrelator::new(),
                pending_response: None,
                frame_timeout: Duration::from_secs(2),
                write_timeout: Duration::from_secs(2),
                mode: SessionMode::Stream,
                endpoint: None,
            },
            lines: LineReassembler::new(),
        };
        (events, server)
    }

    fn memory_rpc() -> (AsyncHostClient, tokio::io::DuplexStream) {
        let (mut events, server) = memory_stream();
        events.client.mode = SessionMode::Rpc;
        (events.client, server)
    }

    #[test]
    fn blocking_capture_falls_back_only_when_rendering_is_missing_or_refused() {
        use crate::{ExtensionRefusal, ExtensionRequest, ExtensionResponse, StreamId};

        let (mut inner, mut server) = memory_rpc();
        inner.minor = 1;
        inner.extension_features =
            Some(crate::RENDERED_PTY_FEATURE | crate::EXACT_RAW_CAPTURE_FEATURE);
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let mut client = BlockingHostClient { inner, runtime };

        let session = SessionId::new("capture").unwrap();
        let stream = StreamId {
            host: crate::HostInstance::new([0; 16]),
            session: session.clone(),
            epoch: SessionEpoch(2),
        };
        let rendered_request = ExtensionRequest::CaptureRendered {
            stream: stream.clone(),
        };
        let empty_screen = crate::RenderedScreen {
            schema: 1,
            stream: stream.clone(),
            contents: String::new(),
            cursor_row: 0,
            cursor_col: 0,
            rows: 24,
            cols: 80,
            generation: 1,
            output_seq: 0,
            output_bytes: 0,
        };
        let exchanges = [
            (
                rendered_request.clone(),
                ExtensionResponse::RenderedCapture {
                    screen: empty_screen,
                },
            ),
            (
                rendered_request,
                ExtensionResponse::Refused {
                    code: ExtensionRefusal::ProjectionUnavailable,
                },
            ),
            (
                ExtensionRequest::CaptureStreamOutput {
                    stream: stream.clone(),
                    max_bytes: 19,
                },
                ExtensionResponse::CapturedOutput {
                    text: "fallback".into(),
                },
            ),
            (
                ExtensionRequest::CaptureOutput {
                    session: session.clone(),
                    max_bytes: 23,
                },
                ExtensionResponse::Refused {
                    code: ExtensionRefusal::WrongMode,
                },
            ),
        ];
        let daemon = client.runtime.spawn(async move {
            for (expected, response) in exchanges {
                let HostRequest::Extended { id, request } =
                    read_terminal_request(&mut server).await
                else {
                    panic!("extended capture request required");
                };
                assert_eq!(request, expected);
                terminal_reply(&mut server, HostResponse::Extended { id, response }).await;
            }
        });

        assert_eq!(
            client
                .capture_rendered_or_raw(Some(stream.clone()), session.clone(), 7)
                .unwrap(),
            ""
        );
        assert_eq!(
            client
                .capture_rendered_or_raw(Some(stream), session.clone(), 19)
                .unwrap(),
            "fallback"
        );
        assert!(matches!(
            client.capture_rendered_or_raw(None, session, 23),
            Err(HostError::Protocol(detail)) if detail == "capture_output refused: Refused { code: WrongMode }"
        ));
        client.runtime.block_on(daemon).unwrap();
    }

    async fn read_terminal_request(server: &mut tokio::io::DuplexStream) -> HostRequest {
        let frame = auth::read_frame_async(server, Instant::now() + Duration::from_secs(2), false)
            .await
            .unwrap();
        crate::decode_request_for_minor(1, &frame).unwrap()
    }

    async fn terminal_reply(server: &mut tokio::io::DuplexStream, response: HostResponse) {
        send(
            server,
            &crate::encode_response_for_minor(1, &response).unwrap(),
        )
        .await;
    }

    async fn terminal_list_sentinel(server: &mut tokio::io::DuplexStream, id: crate::RequestId) {
        assert_eq!(
            read_terminal_request(server).await,
            HostRequest::List { id }
        );
        terminal_reply(
            server,
            HostResponse::Listed {
                id,
                children: vec![],
            },
        )
        .await;
    }

    fn terminal_spec() -> crate::SpawnSpec {
        crate::SpawnSpec {
            session: SessionId::new("terminal").unwrap(),
            kind: crate::SpawnKind::Pipe,
            argv: vec!["vendor".into(), "hello world".into()],
            cwd: "agent workspace".into(),
            env: [("TERM".into(), "dumb".into())].into(),
            env_allow: ["TERM".into(), "LANG".into()].into(),
        }
    }

    #[test]
    fn terminal_fallback_preserves_typed_and_case_sensitive_legacy_errors() {
        assert!(pty_spawn_unsupported(&HostError::Unsupported {
            subject: "pty",
        }));
        assert!(pty_spawn_unsupported(&HostError::Protocol(
            "spawn_pty_session refused: Refused { code: UnsupportedSchema }".into(),
        )));
        assert!(!pty_spawn_unsupported(&HostError::Protocol(
            "unsupported".into(),
        )));
        assert!(!pty_spawn_unsupported(&HostError::RpcOutcomeUnknown {
            first_request_id: crate::RequestId(1),
            pending_count: 1,
            source: Box::new(HostError::Io("Unsupported".into())),
        }));
        assert!(!pty_spawn_unsupported(&HostError::Auth));
    }

    #[tokio::test]
    async fn terminal_spawn_preserves_the_wire_sequence_and_specs() {
        use crate::{ExtensionRefusal as F, ExtensionResponse as S, SessionMode as M, SpawnKind};

        let cases: [(bool, Option<F>, &[M]); 4] = [
            (true, None, &[M::Pty]),
            (true, Some(F::Unsupported), &[M::Pty, M::ReliablePipe]),
            (true, Some(F::UnsupportedSchema), &[M::Pty, M::ReliablePipe]),
            (false, None, &[M::ReliablePipe]),
        ];
        for (prefer_pty, pty_refusal, modes) in cases {
            let (mut client, mut server) = memory_rpc();
            client.minor = 1;
            let mut spec = terminal_spec();
            if prefer_pty {
                spec.env.insert("FL_HOST_PTY".into(), "old".into());
                spec.env_allow.insert("FL_HOST_PTY".into());
            }
            let stream = crate::StreamId {
                host: crate::HostInstance::new([5; 16]),
                session: spec.session.clone(),
                epoch: SessionEpoch(8),
            };
            let child = crate::ChildState::Running(crate::ChildRecord {
                session: stream.session.clone(),
                session_epoch: stream.epoch,
                kind: if modes.last() == Some(&M::Pty) {
                    SpawnKind::Pty
                } else {
                    SpawnKind::Pipe
                },
                pid: 123,
                input: crate::InputState::Writable,
                started_at_ms: 100,
                exit: None,
                consumer_stalled: false,
            });
            let caller = async {
                assert_eq!(
                    client
                        .spawn_terminal_session(spec.clone(), prefer_pty)
                        .await
                        .unwrap(),
                    (stream.clone(), child.clone()),
                );
                assert_eq!(client.list_legacy_children().await.unwrap(), Some(vec![]));
            };
            let daemon = async {
                for (index, mode) in modes.iter().copied().enumerate() {
                    let mut expected = spec.clone();
                    if mode == M::Pty {
                        expected.kind = SpawnKind::Pty;
                    } else {
                        expected.env.insert("FL_HOST_PTY".into(), "1".into());
                        expected.env_allow.insert("FL_HOST_PTY".into());
                    }
                    let id = crate::RequestId(index as u64 + 1);
                    assert_eq!(
                        read_terminal_request(&mut server).await,
                        HostRequest::Extended {
                            id,
                            request: crate::ExtensionRequest::SpawnSession {
                                spec: expected,
                                mode,
                                pty: None,
                            },
                        },
                    );
                    let response = match (mode, pty_refusal) {
                        (M::Pty, Some(code)) => S::Refused { code },
                        _ => S::Session {
                            stream: stream.clone(),
                            state: child.clone(),
                        },
                    };
                    terminal_reply(&mut server, HostResponse::Extended { id, response }).await;
                }
                terminal_list_sentinel(&mut server, crate::RequestId(modes.len() as u64 + 1)).await;
            };
            tokio::join!(caller, daemon);
        }
    }

    #[tokio::test]
    async fn terminal_spawn_keeps_resource_limit_diagnostics_without_retrying() {
        use crate::{ExtensionRequest as R, ExtensionResponse as S, SessionMode as M};

        let (mut client, mut server) = memory_rpc();
        client.minor = 1;
        let caller = async {
            let error = client
                .spawn_terminal_session(terminal_spec(), true)
                .await
                .unwrap_err();
            assert!(matches!(error, HostError::Protocol(message)
                if message.contains("PTY operation refused (ResourceLimit)")
                    && message.contains("usage/limit unavailable on this host")));
            assert_eq!(client.list_legacy_children().await.unwrap(), Some(vec![]));
        };
        let daemon = async {
            let host = crate::HostInstance::new([6; 16]);
            let mut spec = terminal_spec();
            spec.kind = crate::SpawnKind::Pty;
            for (index, (request, response)) in [
                (
                    R::SpawnSession {
                        spec,
                        mode: M::Pty,
                        pty: None,
                    },
                    S::Refused {
                        code: crate::ExtensionRefusal::ResourceLimit,
                    },
                ),
                (
                    R::Capabilities,
                    S::Capabilities {
                        host,
                        features: 0,
                        limits: Default::default(),
                    },
                ),
            ]
            .into_iter()
            .enumerate()
            {
                let id = crate::RequestId(index as u64 + 1);
                assert_eq!(
                    read_terminal_request(&mut server).await,
                    HostRequest::Extended { id, request }
                );
                terminal_reply(&mut server, HostResponse::Extended { id, response }).await;
            }
            terminal_list_sentinel(&mut server, crate::RequestId(3)).await;
        };
        tokio::join!(caller, daemon);
    }

    #[tokio::test]
    async fn terminal_spawn_does_not_retry_after_losing_the_response() {
        let (mut client, mut server) = memory_rpc();
        client.minor = 1;
        let caller = async move {
            let error = client
                .spawn_terminal_session(terminal_spec(), true)
                .await
                .unwrap_err();
            assert!(matches!(
                error,
                HostError::RpcOutcomeUnknown {
                    first_request_id: crate::RequestId(1),
                    pending_count: 1,
                    source,
                } if matches!(*source, HostError::Io(_))
            ));
        };
        let daemon = async {
            let mut spec = terminal_spec();
            spec.kind = crate::SpawnKind::Pty;
            assert_eq!(
                read_terminal_request(&mut server).await,
                HostRequest::Extended {
                    id: crate::RequestId(1),
                    request: crate::ExtensionRequest::SpawnSession {
                        spec,
                        mode: crate::SessionMode::Pty,
                        pty: None,
                    },
                },
            );
            server.shutdown().await.unwrap();
            let mut byte = [0];
            assert_eq!(server.read(&mut byte).await.unwrap(), 0);
        };
        tokio::join!(caller, daemon);
    }

    #[tokio::test]
    async fn hosted_exit_evidence_skips_unsupported_hosts_and_rejects_wrong_launches() {
        use crate::{ExtensionRequest as R, ExtensionResponse as S, HostedExitEvidenceStatus as E};
        for (minor, supported, wrong_host, wrong_epoch) in [
            (0, false, false, false),
            (1, false, false, false),
            (1, true, true, false),
            (1, true, false, true),
            (1, true, false, false),
        ] {
            let (mut client, mut server) = memory_rpc();
            client.minor = minor;
            let stream = crate::StreamId {
                host: crate::HostInstance::new([1; 16]),
                session: SessionId::new("owned").unwrap(),
                epoch: SessionEpoch(13),
            };
            let caller = async {
                let result = client.hosted_exit_evidence(stream.clone(), "agent").await;
                if wrong_epoch {
                    assert!(matches!(result, Err(HostError::Protocol(_))));
                } else if minor == 0 || !supported || wrong_host {
                    assert_eq!(result.unwrap(), E::Unavailable);
                } else {
                    let E::Exited(evidence) = result.unwrap() else {
                        panic!("expected evidence from a capable Host");
                    };
                    assert_eq!(evidence.terminal_tail, "fixed line");
                }
                client
                    .request(list(client.correlator.last + 1))
                    .await
                    .unwrap();
            };
            let daemon = async {
                loop {
                    let frame = auth::read_frame_async(
                        &mut server,
                        Instant::now() + Duration::from_secs(2),
                        false,
                    )
                    .await
                    .unwrap();
                    let request = crate::decode_request_for_minor(minor, &frame).unwrap();
                    let done = matches!(request, HostRequest::List { .. });
                    let response = match request {
                        HostRequest::Extended {
                            id,
                            request: R::Capabilities,
                        } if minor > 0 => HostResponse::Extended {
                            id,
                            response: S::Capabilities {
                                host: if wrong_host {
                                    crate::HostInstance::new([2; 16])
                                } else {
                                    stream.host.clone()
                                },
                                features: if supported {
                                    crate::HOSTED_EXIT_EVIDENCE_FEATURE
                                } else {
                                    0
                                },
                                limits: Default::default(),
                            },
                        },
                        HostRequest::Extended {
                            id,
                            request:
                                R::HostedExitEvidence {
                                    stream: requested,
                                    hosted_id,
                                },
                        } if minor > 0 && supported && !wrong_host => {
                            assert_eq!(requested, stream);
                            assert_eq!(hosted_id, "agent");
                            let mut returned = requested;
                            if wrong_epoch {
                                returned.epoch.0 += 1;
                            }
                            HostResponse::Extended {
                                id,
                                response: S::HostedExitEvidence {
                                    status: E::Exited(crate::HostedExitEvidence {
                                        stream: returned,
                                        exit: ChildExit {
                                            code: Some(1),
                                            signal: None,
                                        },
                                        started_at_ms: 3,
                                        captured_at_ms: 4,
                                        terminal_tail: "fixed line".into(),
                                    }),
                                },
                            }
                        }
                        HostRequest::List { id } => HostResponse::Listed {
                            id,
                            children: vec![],
                        },
                        other => panic!("unexpected request {other:?}"),
                    };
                    let response = crate::encode_response_for_minor(minor, &response).unwrap();
                    auth::write_frame_async(
                        &mut server,
                        &response,
                        Instant::now() + Duration::from_secs(2),
                    )
                    .await
                    .unwrap();
                    if done {
                        break;
                    }
                }
            };
            tokio::join!(caller, daemon);
        }
    }

    // Catches sending new operations to an old daemon, including minor-zero peers.
    #[tokio::test]
    async fn old_daemon_receives_no_rendered_or_resize_request_without_capability() {
        for minor in [0, 1] {
            let (mut client, mut server) = memory_rpc();
            client.minor = minor;
            let stream = crate::StreamId {
                host: crate::HostInstance::new([0; 16]),
                session: crate::SessionId::new("old").unwrap(),
                epoch: crate::SessionEpoch(1),
            };
            let caller = async {
                let owner = client.supports_session_owner().await;
                if minor == 0 {
                    assert!(owner.is_err());
                } else {
                    assert!(owner.unwrap());
                }
                assert!(matches!(
                    client.capture_rendered(stream.clone()).await,
                    Err(HostError::Unsupported { .. })
                ));
                assert!(matches!(
                    client
                        .resize_session(stream.clone(), crate::ControllerLease(1), 80, 24)
                        .await,
                    Err(HostError::Unsupported { .. })
                ));
                assert!(matches!(
                    client
                        .check_writable_session_owner(stream, "claude:old",)
                        .await,
                    Err(HostError::Unsupported { .. })
                ));
                if minor == 1 {
                    assert!(client.supports_session_owner().await.unwrap());
                }
                // A following legacy request is a deterministic sentinel. Unknown
                // requests cannot be silently left unread in the mock socket.
                assert_eq!(client.list_legacy_children().await.unwrap(), Some(vec![]));
            };
            let daemon = async {
                for index in 0..if minor == 0 { 1 } else { 4 } {
                    let frame = auth::read_frame_async(
                        &mut server,
                        Instant::now() + Duration::from_secs(2),
                        false,
                    )
                    .await
                    .unwrap();
                    let request = crate::decode_request_for_minor(minor, &frame).unwrap();
                    let response = if minor == 1 && index < 3 {
                        let HostRequest::Extended {
                            id,
                            request: crate::ExtensionRequest::Capabilities,
                        } = request
                        else {
                            panic!("unknown request reached old daemon: {request:?}")
                        };
                        // An ownership probe neither seeds nor reuses the cache
                        // used by the rendered operations between these probes.
                        let features = match index {
                            1 => {
                                crate::RELIABLE_FEATURE
                                    | crate::PTY_FEATURE
                                    | crate::SESSION_OWNER_FEATURE
                            }
                            _ => crate::SESSION_OWNER_FEATURE | crate::RENDERED_PTY_FEATURE,
                        };
                        HostResponse::Extended {
                            id,
                            response: crate::ExtensionResponse::Capabilities {
                                host: crate::HostInstance::new([0; 16]),
                                features,
                                limits: crate::ExtensionLimits::default(),
                            },
                        }
                    } else {
                        let HostRequest::List { id } = request else {
                            panic!("unknown request reached old daemon: {request:?}")
                        };
                        assert_eq!(id, crate::RequestId(if minor == 0 { 1 } else { 4 }));
                        HostResponse::Listed {
                            id,
                            children: vec![],
                        }
                    };
                    let frame = crate::encode_response_for_minor(minor, &response).unwrap();
                    auth::write_frame_async(
                        &mut server,
                        &frame,
                        Instant::now() + Duration::from_secs(2),
                    )
                    .await
                    .unwrap();
                }
            };
            tokio::join!(caller, daemon);
        }
    }

    #[tokio::test]
    async fn cursor_style_request_uses_plain_capture_on_legacy_rendered_host() {
        let (mut client, mut server) = memory_rpc();
        client.minor = 1;
        let stream = crate::StreamId {
            host: crate::HostInstance::new([0; 16]),
            session: SessionId::new("legacy-rendered").unwrap(),
            epoch: SessionEpoch(1),
        };
        let screen = crate::RenderedScreen {
            schema: 1,
            stream: stream.clone(),
            contents: "❯ A suggested action".into(),
            cursor_row: 0,
            cursor_col: 2,
            rows: 40,
            cols: 120,
            generation: 1,
            output_seq: 0,
            output_bytes: 20,
        };
        let caller = async {
            let (captured, proof) = client
                .capture_rendered_cursor_style(stream.clone())
                .await
                .unwrap();
            assert_eq!(captured, screen);
            assert_eq!(proof, None);
        };
        let daemon = async {
            for (expected, response) in [
                (
                    crate::ExtensionRequest::Capabilities,
                    crate::ExtensionResponse::Capabilities {
                        host: stream.host.clone(),
                        features: crate::RENDERED_PTY_FEATURE,
                        limits: crate::ExtensionLimits::default(),
                    },
                ),
                (
                    crate::ExtensionRequest::CaptureRendered {
                        stream: stream.clone(),
                    },
                    crate::ExtensionResponse::RenderedCapture {
                        screen: screen.clone(),
                    },
                ),
            ] {
                let frame = auth::read_frame_async(
                    &mut server,
                    Instant::now() + Duration::from_secs(2),
                    false,
                )
                .await
                .unwrap();
                let HostRequest::Extended { id, request } =
                    crate::decode_request_for_minor(1, &frame).unwrap()
                else {
                    panic!("expected extension");
                };
                assert_eq!(request, expected);
                let response =
                    crate::encode_response_for_minor(1, &HostResponse::Extended { id, response })
                        .unwrap();
                send(&mut server, &response).await;
            }
        };
        tokio::join!(caller, daemon);
    }

    #[tokio::test]
    async fn pty_retention_query_is_capability_gated_and_capacity_errors_preserve_uncertainty() {
        for minor in [0, 1] {
            for supported in [false, true] {
                let (mut client, mut server) = memory_rpc();
                client.minor = minor;
                let caller = async {
                    let status = client.pty_retention_status().await.unwrap();
                    assert_eq!(status.is_some(), minor > 0 && supported);
                    let id = client.correlator.last + 1;
                    client.request(list(id)).await.unwrap();
                };
                let daemon = async {
                    loop {
                        let frame = auth::read_frame_async(
                            &mut server,
                            Instant::now() + Duration::from_secs(2),
                            false,
                        )
                        .await
                        .unwrap();
                        let request = crate::decode_request_for_minor(minor, &frame).unwrap();
                        let done = matches!(request, HostRequest::List { .. });
                        let response = match request {
                            HostRequest::Extended {
                                id,
                                request: crate::ExtensionRequest::Capabilities,
                            } if minor > 0 => HostResponse::Extended {
                                id,
                                response: crate::ExtensionResponse::Capabilities {
                                    host: crate::HostInstance::new([0; 16]),
                                    features: if supported {
                                        crate::PTY_RETENTION_FEATURE
                                    } else {
                                        0
                                    },
                                    limits: Default::default(),
                                },
                            },
                            HostRequest::Extended {
                                id,
                                request: crate::ExtensionRequest::PtyRetentionStatus,
                            } if minor > 0 && supported => HostResponse::Extended {
                                id,
                                response: crate::ExtensionResponse::PtyRetentionStatus {
                                    status: crate::PtyRetentionStatus {
                                        projection_reserved_bytes: 12,
                                        projection_limit_bytes: 64,
                                        completed_pty_sessions: 0,
                                        completed_pty_limit: 8,
                                        evicted_total: 0,
                                        recent_evictions: vec![],
                                    },
                                },
                            },
                            HostRequest::List { id } => HostResponse::Listed {
                                id,
                                children: vec![],
                            },
                            other => panic!("unsupported diagnostic sent: {other:?}"),
                        };
                        auth::write_frame_async(
                            &mut server,
                            &crate::encode_response_for_minor(minor, &response).unwrap(),
                            Instant::now() + Duration::from_secs(2),
                        )
                        .await
                        .unwrap();
                        if done {
                            break;
                        }
                    }
                };
                tokio::join!(caller, daemon);
            }
        }
        let (mut client, mut server) = memory_rpc();
        client.minor = 1;
        let caller = async {
            let stream = crate::StreamId {
                host: crate::HostInstance::new([0; 16]),
                session: crate::SessionId::new("capacity").unwrap(),
                epoch: crate::SessionEpoch(1),
            };
            let error = client
                .diagnosed_extension_request(crate::ExtensionRequest::Resize {
                    stream,
                    lease: crate::ControllerLease(1),
                    cols: 80,
                    rows: 24,
                })
                .await
                .unwrap_err()
                .to_string();
            assert!(error.contains("one possible cause"), "{error}");
            assert!(error.contains("12 / 64 bytes"), "{error}");
            assert!(
                error.contains("fl host status")
                    && error.contains("scrollback")
                    && error.contains("stop unused live")
            );
        };
        let daemon = async {
            for step in 0..3 {
                let frame = auth::read_frame_async(
                    &mut server,
                    Instant::now() + Duration::from_secs(2),
                    false,
                )
                .await
                .unwrap();
                let HostRequest::Extended { id, request } =
                    crate::decode_request_for_minor(1, &frame).unwrap()
                else {
                    panic!("extended required")
                };
                let response = match (step, request) {
                    (0, crate::ExtensionRequest::Resize { .. }) => {
                        crate::ExtensionResponse::Refused {
                            code: crate::ExtensionRefusal::ResourceLimit,
                        }
                    }
                    (1, crate::ExtensionRequest::Capabilities) => {
                        crate::ExtensionResponse::Capabilities {
                            host: crate::HostInstance::new([0; 16]),
                            features: crate::PTY_RETENTION_FEATURE,
                            limits: Default::default(),
                        }
                    }
                    (2, crate::ExtensionRequest::PtyRetentionStatus) => {
                        crate::ExtensionResponse::PtyRetentionStatus {
                            status: crate::PtyRetentionStatus {
                                projection_reserved_bytes: 12,
                                projection_limit_bytes: 64,
                                completed_pty_sessions: 0,
                                completed_pty_limit: 8,
                                evicted_total: 0,
                                recent_evictions: vec![],
                            },
                        }
                    }
                    other => panic!("mutation was retried or diagnostics recursed: {other:?}"),
                };
                auth::write_frame_async(
                    &mut server,
                    &crate::encode_response_for_minor(1, &HostResponse::Extended { id, response })
                        .unwrap(),
                    Instant::now() + Duration::from_secs(2),
                )
                .await
                .unwrap();
            }
        };
        tokio::join!(caller, daemon);
    }

    fn list(id: u64) -> HostRequest {
        HostRequest::List {
            id: crate::RequestId(id),
        }
    }
    fn listed(id: u64) -> Frame {
        crate::frame::encode_response(&HostResponse::Listed {
            id: crate::RequestId(id),
            children: vec![],
        })
        .unwrap()
    }

    fn mutation(id: u64) -> HostRequest {
        HostRequest::Send {
            id: crate::RequestId(id),
            session: SessionId::new("s").unwrap(),
            expected_epoch: SessionEpoch(1),
            lease: crate::ControllerLease(1),
            line: "one submission".into(),
        }
    }

    fn sent(id: u64) -> HostResponse {
        HostResponse::Sent {
            id: crate::RequestId(id),
            outcome: crate::SendOutcome::Written,
        }
    }

    async fn cancel_pending<T>(future: impl std::future::Future<Output = T>) {
        let mut future = std::pin::pin!(future);
        std::future::poll_fn(|cx| match future.as_mut().poll(cx) {
            std::task::Poll::Pending => std::task::Poll::Ready(()),
            std::task::Poll::Ready(_) => panic!("operation finished before cancellation"),
        })
        .await;
    }

    #[tokio::test]
    async fn cancelled_split_reads_keep_fragmented_header_and_body() {
        let (mut client, mut server) = memory_rpc();
        client.write_request(&list(1)).await.unwrap();
        client.write_request(&list(2)).await.unwrap();
        let mut response = Vec::new();
        write_one(&mut response, &listed(2));
        server.write_all(&response[..2]).await.unwrap();
        cancel_pending(client.read_response()).await;
        server.write_all(&response[2..7]).await.unwrap();
        cancel_pending(client.read_response()).await;
        server.write_all(&response[7..]).await.unwrap();
        send(&mut server, &listed(1)).await;
        for id in [2, 1] {
            assert_eq!(
                client.read_response().await.unwrap().request_id(),
                crate::RequestId(id)
            );
        }
    }

    #[tokio::test]
    async fn cancelled_combined_rpc_requires_recovering_the_original_response() {
        let (mut client, mut server) = memory_rpc();
        let request = mutation(1);
        let reply = sent(1);
        let mut response = Vec::new();
        write_one(
            &mut response,
            &crate::frame::encode_response(&reply).unwrap(),
        );
        server.write_all(&response[..7]).await.unwrap();
        cancel_pending(client.request(request.clone())).await;
        let pending = HostError::ResponsePending {
            request_id: crate::RequestId(1),
        };
        assert_eq!(client.request(list(2)).await.unwrap_err(), pending);
        assert_eq!(client.write_request(&list(2)).await.unwrap_err(), pending);

        server.write_all(&response[7..]).await.unwrap();
        assert_eq!(client.read_response().await.unwrap(), reply);
        send(&mut server, &listed(2)).await;
        assert_eq!(
            client.request(list(2)).await.unwrap().request_id(),
            crate::RequestId(2)
        );

        drop(client);
        let mut submitted = Vec::new();
        server.read_to_end(&mut submitted).await.unwrap();
        let mut submitted = submitted.as_slice();
        for expected in [request, list(2)] {
            let frame = crate::read_frame(&mut submitted).unwrap();
            assert_eq!(crate::decode_request(&frame).unwrap(), expected);
        }
        assert!(submitted.is_empty(), "a request was sent twice");
    }

    #[tokio::test]
    async fn cancelling_partial_request_write_closes_the_transport() {
        let (mut client, _) = memory_rpc();
        let (left, mut server) = tokio::io::duplex(8);
        client.io = ClientIo::Mem(left);
        cancel_pending(client.write_request(&list(1))).await;
        let mut submitted = Vec::new();
        tokio::time::timeout(Duration::from_secs(1), server.read_to_end(&mut submitted))
            .await
            .expect("client did not close the interrupted transport")
            .unwrap();
        assert_eq!(submitted.len(), 8, "fixture must interrupt a partial write");
        assert!(matches!(
            client.request(list(2)).await.unwrap_err(),
            HostError::RpcOutcomeUnknown {
                first_request_id: crate::RequestId(1),
                pending_count: 1,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn partial_write_timeout_reports_unknown_on_the_failing_request() {
        let (mut client, _) = memory_rpc();
        let (left, mut server) = tokio::io::duplex(8);
        client.io = ClientIo::Mem(left);
        client.write_timeout = Duration::from_millis(20);
        assert_eq!(
            client.request(mutation(1)).await.unwrap_err(),
            HostError::RpcOutcomeUnknown {
                first_request_id: crate::RequestId(1),
                pending_count: 1,
                source: Box::new(HostError::FrameTimeout),
            }
        );
        assert!(matches!(
            client.request(mutation(2)).await.unwrap_err(),
            HostError::RpcOutcomeUnknown {
                first_request_id: crate::RequestId(1),
                pending_count: 1,
                ..
            }
        ));
        let mut submitted = Vec::new();
        tokio::time::timeout(Duration::from_secs(1), server.read_to_end(&mut submitted))
            .await
            .expect("failed write did not close the transport")
            .unwrap();
        assert_eq!(submitted.len(), 8, "only the original prefix may be sent");
    }

    #[tokio::test]
    async fn cancelled_event_reads_keep_frames_and_line_reassembly() {
        let (mut events, mut server) = memory_stream();
        let sid = SessionId::new("s").unwrap();
        send(
            &mut server,
            &line_fragment(&sid, SessionEpoch(1), 1, true, b"first").unwrap(),
        )
        .await;
        let mut bytes = Vec::new();
        write_one(
            &mut bytes,
            &line_fragment(&sid, SessionEpoch(1), 1, false, b"second").unwrap(),
        );
        server.write_all(&bytes[..2]).await.unwrap();
        cancel_pending(events.next()).await;
        server.write_all(&bytes[2..8]).await.unwrap();
        cancel_pending(events.next()).await;
        server.write_all(&bytes[8..]).await.unwrap();
        assert!(matches!(
            events.next().await.unwrap(),
            HostEvent::Line { seq: 1, bytes, .. } if bytes == b"firstsecond"
        ));

        let (events, mut server) = memory_stream();
        let mut stream = ExtensionEventStream {
            client: events.client,
        };
        stream.client.minor = 1;
        let notice = crate::ExtensionFrame::Notice {
            code: crate::ExtensionRefusal::Busy,
        };
        let mut bytes = Vec::new();
        write_one(
            &mut bytes,
            &crate::encode_extension_frame(1, &notice).unwrap(),
        );
        server.write_all(&bytes[..8]).await.unwrap();
        cancel_pending(stream.next_frame()).await;
        server.write_all(&bytes[8..]).await.unwrap();
        assert_eq!(stream.next_frame().await.unwrap(), notice);
    }

    #[tokio::test]
    async fn idle_event_read_has_no_frame_timeout() {
        let (mut events, mut server) = memory_stream();
        events.client.frame_timeout = Duration::from_millis(20);
        assert!(
            tokio::time::timeout(Duration::from_millis(40), events.next())
                .await
                .is_err()
        );
        send(&mut server, &control_frame()).await;
        assert!(matches!(
            events.next().await.unwrap(),
            HostEvent::Control(_)
        ));
    }

    #[tokio::test]
    async fn response_timeout_after_cancellation_reports_unknown_without_resubmission() {
        let (mut client, mut server) = memory_rpc();
        client.frame_timeout = Duration::from_millis(20);
        let mut bytes = Vec::new();
        write_one(
            &mut bytes,
            &crate::frame::encode_response(&sent(1)).unwrap(),
        );
        server.write_all(&bytes[..5]).await.unwrap();
        let request = mutation(1);
        cancel_pending(client.request(request.clone())).await;
        tokio::time::sleep(Duration::from_millis(40)).await;
        server.write_all(&bytes[5..]).await.unwrap();
        assert_eq!(
            client.read_response().await.unwrap_err(),
            HostError::RpcOutcomeUnknown {
                first_request_id: crate::RequestId(1),
                pending_count: 1,
                source: Box::new(HostError::FrameTimeout),
            }
        );
        assert!(matches!(
            client.request(mutation(2)).await.unwrap_err(),
            HostError::RpcOutcomeUnknown {
                first_request_id: crate::RequestId(1),
                pending_count: 1,
                ..
            }
        ));
        let mut submitted = Vec::new();
        tokio::time::timeout(Duration::from_secs(1), server.read_to_end(&mut submitted))
            .await
            .expect("failed response did not close the transport")
            .unwrap();
        let mut submitted = submitted.as_slice();
        let frame = crate::read_frame(&mut submitted).unwrap();
        assert_eq!(crate::decode_request(&frame).unwrap(), request);
        assert!(submitted.is_empty(), "a second request was sent");
    }

    #[tokio::test]
    async fn invalid_rpc_reply_reports_oldest_pending_id_and_count() {
        for invalid in [control_frame(), listed(99)] {
            let expected_cause = decode_response_for_minor(crate::PROTO_MINOR, &invalid)
                .err()
                .unwrap_or_else(|| HostError::Protocol("response id refused".into()));
            let (mut client, mut server) = memory_rpc();
            client.write_request(&mutation(2)).await.unwrap();
            client.write_request(&mutation(4)).await.unwrap();
            send(&mut server, &invalid).await;
            assert_eq!(
                client.read_response().await.unwrap_err(),
                HostError::RpcOutcomeUnknown {
                    first_request_id: crate::RequestId(2),
                    pending_count: 2,
                    source: Box::new(expected_cause),
                }
            );
            assert!(matches!(client.io, ClientIo::Closed));
        }
    }

    async fn split_regression(client: &mut AsyncHostClient, server: &mut tokio::io::DuplexStream) {
        assert!(
            client.write_request(&list(0)).await.is_err(),
            "zero request id"
        );
        client.write_request(&list(2)).await.unwrap();
        assert!(
            client.write_request(&list(2)).await.is_err(),
            "reused outstanding id"
        );
        assert!(
            client.write_request(&list(1)).await.is_err(),
            "decreasing id"
        );
        client.write_request(&list(3)).await.unwrap();
        assert!(
            client.request(list(4)).await.is_err(),
            "mixed request must not consume a split response"
        );
        send(server, &listed(3)).await;
        send(server, &listed(2)).await;
        assert_eq!(
            client.read_response().await.unwrap().request_id(),
            crate::RequestId(3)
        );
        assert_eq!(
            client.read_response().await.unwrap().request_id(),
            crate::RequestId(2)
        );
        send(server, &listed(2)).await;
        assert!(client.read_response().await.is_err(), "duplicate response");
        send(server, &listed(99)).await;
        assert!(client.read_response().await.is_err(), "unknown response");
        send(server, &listed(4)).await;
        assert_eq!(
            client.request(list(4)).await.unwrap().request_id(),
            crate::RequestId(4)
        );
        assert!(client.write_request(&list(4)).await.is_err(), "mixed reuse");
        client.write_request(&list(5)).await.unwrap();
        send(server, &listed(5)).await;
        client.read_response().await.unwrap();
    }

    #[tokio::test]
    async fn async_split_client_enforces_correlation_and_mixed_use() {
        let (mut client, mut server) = memory_rpc();
        split_regression(&mut client, &mut server).await;
    }

    #[test]
    fn blocking_split_client_enforces_correlation_and_mixed_use() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (inner, mut server) = runtime.block_on(async { memory_rpc() });
        let mut client = BlockingHostClient { inner, runtime };
        assert!(client.write_request(&list(0)).is_err());
        client.write_request(&list(2)).unwrap();
        assert!(client.write_request(&list(2)).is_err());
        assert!(client.write_request(&list(1)).is_err());
        client.write_request(&list(3)).unwrap();
        assert!(client.request(list(4)).is_err());
        client.runtime.block_on(async {
            send(&mut server, &listed(3)).await;
            send(&mut server, &listed(2)).await;
        });
        assert_eq!(
            client.read_response().unwrap().request_id(),
            crate::RequestId(3)
        );
        assert_eq!(
            client.read_response().unwrap().request_id(),
            crate::RequestId(2)
        );
        client.runtime.block_on(send(&mut server, &listed(2)));
        assert!(client.read_response().is_err());
        client.runtime.block_on(send(&mut server, &listed(99)));
        assert!(client.read_response().is_err());
        client.runtime.block_on(send(&mut server, &listed(4)));
        assert_eq!(
            client.request(list(4)).unwrap().request_id(),
            crate::RequestId(4)
        );
        assert!(client.write_request(&list(4)).is_err());
    }

    #[tokio::test]
    async fn local_encode_failure_does_not_consume_id_but_io_failure_does() {
        let (mut client, server) = memory_rpc();
        let oversized = HostRequest::Send {
            id: crate::RequestId(1),
            session: SessionId::new("s").unwrap(),
            expected_epoch: SessionEpoch(1),
            lease: crate::ControllerLease(1),
            line: "x".repeat(crate::MAX_FRAME_PAYLOAD),
        };
        assert!(client.write_request(&oversized).await.is_err());
        client.write_request(&list(1)).await.unwrap();
        drop(server);
        assert!(matches!(
            client.write_request(&list(2)).await.unwrap_err(),
            HostError::RpcOutcomeUnknown {
                first_request_id: crate::RequestId(1),
                pending_count: 2,
                source,
            } if matches!(*source, HostError::Io(_))
        ));
        assert!(matches!(
            client.write_request(&list(3)).await.unwrap_err(),
            HostError::RpcOutcomeUnknown {
                first_request_id: crate::RequestId(1),
                pending_count: 2,
                ..
            }
        ));
    }

    #[tokio::test]
    async fn event_disconnect_discards_unfinished_line_storage() {
        let (mut events, mut server) = memory_stream();
        let open = line_fragment(
            &SessionId::new("s").unwrap(),
            SessionEpoch(1),
            1,
            true,
            b"pending",
        )
        .unwrap();
        send(&mut server, &open).await;
        drop(server);
        assert!(events.next().await.is_err());
        assert_eq!(
            events.lines.allocated(),
            0,
            "disconnect retained unfinished line storage"
        );
        assert!(!events.lines.has_open_chain());
    }

    fn control_frame() -> Frame {
        let payload = serde_json::to_vec(&ControlEvent::Exited {
            session: SessionId::new("s").unwrap(),
            session_epoch: SessionEpoch(1),
            seq: 4,
            exit: ChildExit {
                code: Some(0),
                signal: None,
            },
        })
        .unwrap();
        Frame {
            kind: FrameKind::Event,
            payload,
        }
    }

    #[tokio::test]
    async fn control_frame_inside_an_open_line_chain_is_refused() {
        let (mut events, mut server) = memory_stream();
        let open = line_fragment(
            &SessionId::new("s").unwrap(),
            SessionEpoch(1),
            1,
            true,
            b"ab",
        )
        .unwrap();
        send(&mut server, &open).await;
        send(&mut server, &control_frame()).await;
        let err = events.next().await.unwrap_err();
        assert!(
            matches!(err, HostError::Protocol(ref text) if text.contains("interleaved")),
            "{err:?}"
        );
        assert!(!events.lines.has_open_chain());
        let done = line_fragment(
            &SessionId::new("s").unwrap(),
            SessionEpoch(1),
            2,
            false,
            b"ok",
        )
        .unwrap();
        send(&mut server, &done).await;
        match events.next().await.unwrap() {
            HostEvent::Line { seq, bytes, .. } => {
                assert_eq!(seq, 2);
                assert_eq!(bytes, b"ok");
            }
            other => panic!("discarded chain must not swallow the next line: {other:?}"),
        }

        let (mut events, mut server) = memory_stream();
        send(&mut server, &control_frame()).await;
        assert!(matches!(
            events.next().await.unwrap(),
            HostEvent::Control(_)
        ));
    }
}

#[cfg(test)]
mod extension_client_tests {
    use super::*;
    #[tokio::test]
    async fn negotiated_zero_client_rejects_raw_extended_response() {
        let (left, mut right) = tokio::io::duplex(64 * 1024);
        let mut client = AsyncHostClient {
            io: ClientIo::Mem(left),
            frame_reader: auth::IdleFrameReader::default(),
            major: 1,
            minor: 0,
            extension_features: None,
            correlator: ClientCorrelator::new(),
            pending_response: None,
            frame_timeout: Duration::from_secs(1),
            write_timeout: Duration::from_secs(1),
            mode: SessionMode::Rpc,
            endpoint: None,
        };
        client
            .write_request(&HostRequest::List {
                id: crate::RequestId(1),
            })
            .await
            .unwrap();
        let forged = crate::Frame {
            kind: crate::FrameKind::Response,
            payload: br#"{"op":"extended","id":1,"response":{"op":"opened"}}"#.to_vec(),
        };
        auth::write_frame_async(&mut right, &forged, Instant::now() + Duration::from_secs(1))
            .await
            .unwrap();
        assert!(client.read_response().await.is_err());
    }

    #[tokio::test]
    async fn diagnosed_extension_request_returns_typed_evicted_and_stale_epoch_errors() {
        let host = crate::HostInstance::new([0x11; 16]);
        let evicted_stream = crate::StreamId {
            host: host.clone(),
            session: SessionId::new("evicted-pty").unwrap(),
            epoch: crate::SessionEpoch(7),
        };
        let stale_stream = crate::StreamId {
            host,
            session: SessionId::new("stale-pty").unwrap(),
            epoch: crate::SessionEpoch(3),
        };
        for (target, expected_evicted) in [(evicted_stream.clone(), true), (stale_stream, false)] {
            let (left, mut right) = tokio::io::duplex(64 * 1024);
            let mut client = AsyncHostClient {
                io: ClientIo::Mem(left),
                frame_reader: auth::IdleFrameReader::default(),
                major: 1,
                minor: 1,
                extension_features: None,
                correlator: ClientCorrelator::new(),
                pending_response: None,
                frame_timeout: Duration::from_secs(1),
                write_timeout: Duration::from_secs(1),
                mode: SessionMode::Rpc,
                endpoint: None,
            };
            let evicted_for_server = evicted_stream.clone();
            let server = tokio::spawn(async move {
                let deadline = Instant::now() + Duration::from_secs(1);
                let frame = auth::read_frame_async(&mut right, deadline, false)
                    .await
                    .unwrap();
                let HostRequest::Extended { id, .. } =
                    crate::decode_request_for_minor(1, &frame).unwrap()
                else {
                    panic!("expected extended request");
                };
                let refused = crate::encode_response_for_minor(
                    1,
                    &HostResponse::Extended {
                        id,
                        response: crate::ExtensionResponse::Refused {
                            code: crate::ExtensionRefusal::StaleEpoch,
                        },
                    },
                )
                .unwrap();
                auth::write_frame_async(&mut right, &refused, deadline)
                    .await
                    .unwrap();
                let frame = auth::read_frame_async(&mut right, deadline, false)
                    .await
                    .unwrap();
                let HostRequest::Extended {
                    id,
                    request: crate::ExtensionRequest::Capabilities,
                } = crate::decode_request_for_minor(1, &frame).unwrap()
                else {
                    panic!("expected capabilities query");
                };
                let caps = crate::encode_response_for_minor(
                    1,
                    &HostResponse::Extended {
                        id,
                        response: crate::ExtensionResponse::Capabilities {
                            host: evicted_for_server.host.clone(),
                            features: crate::PTY_RETENTION_FEATURE,
                            limits: crate::ExtensionLimits::default(),
                        },
                    },
                )
                .unwrap();
                auth::write_frame_async(&mut right, &caps, deadline)
                    .await
                    .unwrap();
                let frame = auth::read_frame_async(&mut right, deadline, false)
                    .await
                    .unwrap();
                let HostRequest::Extended {
                    id,
                    request: crate::ExtensionRequest::PtyRetentionStatus,
                } = crate::decode_request_for_minor(1, &frame).unwrap()
                else {
                    panic!("expected pty_retention_status query");
                };
                let status = crate::encode_response_for_minor(
                    1,
                    &HostResponse::Extended {
                        id,
                        response: crate::ExtensionResponse::PtyRetentionStatus {
                            status: crate::PtyRetentionStatus {
                                projection_reserved_bytes: 0,
                                projection_limit_bytes: 1024,
                                completed_pty_sessions: 0,
                                completed_pty_limit: 8,
                                evicted_total: 1,
                                recent_evictions: vec![evicted_for_server],
                            },
                        },
                    },
                )
                .unwrap();
                auth::write_frame_async(&mut right, &status, deadline)
                    .await
                    .unwrap();
            });
            let err = client
                .claim_controller(target.clone())
                .await
                .expect_err("must fail with typed epoch error");
            server.await.unwrap();
            if expected_evicted {
                assert_eq!(err, HostError::PtyEpochEvicted { stream: target });
            } else {
                assert_eq!(err, HostError::StaleEpoch { stream: target });
            }
        }
    }
}

/// A controller grant does not imply that any output was durably applied.
#[derive(Debug)]
pub struct ReliableControllerGrant {
    pub lease: crate::ControllerLease,
    pub acked: u64,
    pub latest: u64,
}
/// Complete reliable events; reading/displaying never sends Ack.
pub struct ReliableEventStream {
    inner: ExtensionEventStream,
    reassembly: crate::ReliableReassembler,
    cursor: crate::Cursor,
}
impl ReliableEventStream {
    pub fn cursor(&self) -> crate::Cursor {
        self.cursor.clone()
    }
    pub async fn next_event(&mut self) -> Result<crate::ReliableEvent, HostError> {
        loop {
            let frame = match self.inner.next_frame().await {
                Ok(frame) => frame,
                Err(error) => {
                    self.reassembly.discard();
                    return Err(error);
                }
            };
            match self.reassembly.push(&frame) {
                Ok(Some(event)) => {
                    if event.kind != crate::ReliableKind::Gap {
                        self.cursor.seq = event.seq;
                    }
                    return Ok(event);
                }
                Ok(None) => {}
                Err(error) => {
                    self.reassembly.discard();
                    return Err(error);
                }
            }
        }
    }
}
