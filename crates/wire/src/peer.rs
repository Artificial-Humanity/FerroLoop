//! Cross-boundary WebSocket/TLS peer protocol, mutual HMAC-SHA256 PSK handshake,
//! and catch-up sync framing (spec §3.4).

use std::{collections::BTreeSet, io, time::Duration};

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use fl_core::agent::RegistryEvent;
pub use fl_core::ferrowire::DirectDeliveryProof;
use fl_core::ferrowire::peer_sync::{
    PeerJournalIncarnation, PeerSyncBatch, PeerSyncPosition, PeerSyncProgress,
    positioned_auth_transcript,
};
use fl_core::ferrowire::{DeliveryReceipt, WireMessage};
use fl_core::ids::MessageId;
use fl_core::iri::Iri;
use ring::hmac;
use ring::rand::{SecureRandom, SystemRandom};
use serde::{Deserialize, Serialize};

use crate::ws::{WsError, WsStream};

/// Version 2 binds each handshake MAC to the role of the side that produced it (see [`PeerRole`]).
pub const WIRE_PROTOCOL_VERSION: u32 = 2;
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
pub const PEER_PING_INTERVAL: Duration = Duration::from_secs(15);
pub const PEER_READ_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PeerFrame {
    Challenge {
        protocol_version: u32,
        node_id: String,
        host: String,
        nonce: String,
    },
    Auth {
        mac: String,
        last_msg_seq: u64,
        last_rcpt_seq: u64,
        last_agent_seq: u64,
    },
    GroupRoutes {
        names: BTreeSet<String>,
    },
    /// One immutable subset per destination. The complete mailbox envelope
    /// travels with it, independently of the journal and its cursors.
    GroupOffer {
        message: WireMessage,
        receipts: Vec<DeliveryReceipt>,
        recipients: BTreeSet<Iri>,
    },
    GroupAccepted {
        message_id: MessageId,
    },
    SyncBatch {
        registry_events: Vec<RegistryEvent>,
        messages: Vec<WireMessage>,
        receipts: Vec<DeliveryReceipt>,
        /// Current proofs for direct envelopes in this batch. Upgraded peers send
        /// this field even when empty. Only `receipts` advances the journal cursor.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        direct_delivery_proofs: Option<Vec<DeliveryReceipt>>,
    },
    PositionedSyncBatch {
        position: PeerSyncPosition,
        #[serde(flatten)]
        batch: PeerSyncBatch,
    },
    Publish {
        message: WireMessage,
        receipts: Vec<DeliveryReceipt>,
        /// Legacy v2 marker. Never authorizes group delivery.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        group_offer: bool,
        /// Absence indicates a legacy peer or an envelope outside direct delivery.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        direct_delivery_proof: Option<DirectDeliveryProof>,
    },
    ReceiptUpdate {
        receipt: DeliveryReceipt,
    },
    RegistryUpdate {
        event: RegistryEvent,
    },
}

impl PeerFrame {
    pub(crate) fn catch_up(batch: PeerSyncBatch, position: Option<PeerSyncPosition>) -> Self {
        match position {
            Some(position) => Self::PositionedSyncBatch { position, batch },
            None => Self::SyncBatch {
                registry_events: batch.registry_events,
                messages: batch.messages,
                receipts: batch.receipts,
                direct_delivery_proofs: batch.direct_delivery_proofs,
            },
        }
    }
}

#[derive(Serialize, Deserialize)]
struct PeerHello {
    #[serde(flatten)]
    frame: PeerFrame,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    journal_incarnation: Option<PeerJournalIncarnation>,
}

pub(crate) fn new_peer_journal_incarnation() -> io::Result<PeerJournalIncarnation> {
    let mut bytes = [0; 16];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| io::Error::other("could not generate a Wire journal incarnation"))?;
    Ok(PeerJournalIncarnation(bytes))
}

/// Extra v2 capabilities stay outside the legacy Auth payload. Both
/// endpoints must opt in before sending any group control frame.
#[derive(Serialize, Deserialize)]
struct PeerAuth {
    #[serde(flatten)]
    frame: PeerFrame,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    group_handoff: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerHandshakeOutcome {
    pub remote_node_id: String,
    pub remote_host: String,
    pub remote_last_msg_seq: u64,
    pub remote_last_rcpt_seq: u64,
    pub remote_last_agent_seq: u64,
}

/// Which end of the TCP connection produced a handshake MAC.
///
/// Both ends run the same handshake, so without a role in the MAC input a peer could ask the
/// victim to sign a challenge on one connection and replay that answer on another (a reflection
/// attack that needs no PSK). A MAC made by a `Server` never verifies as a `Client` MAC.
///
/// Residual (not fixed here): the role tag stops an off-path attacker who opens two connections.
/// It does not stop an attacker ON THE PATH of a plaintext `ws://` connection the victim dials
/// while the victim also listens: the attacker can pick its server nonce equal to the victim's
/// listener nonce and relay frames between the two connections. The handshake also gives no
/// channel binding and the frames after it carry no MAC, so a plaintext path attacker can hijack
/// an established session regardless. Use `wss://` for any non-loopback peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PeerRole {
    Client,
    Server,
}

impl PeerRole {
    fn tag(self) -> &'static [u8] {
        match self {
            Self::Client => b"client:",
            Self::Server => b"server:",
        }
    }

    fn opposite(self) -> Self {
        match self {
            Self::Client => Self::Server,
            Self::Server => Self::Client,
        }
    }
}

fn build_mac_input(
    prover: PeerRole,
    verifier_nonce: &[u8],
    prover_nonce: &[u8],
    prover_host: &str,
) -> Vec<u8> {
    let mut msg =
        Vec::with_capacity(18 + verifier_nonce.len() + prover_nonce.len() + prover_host.len());
    msg.extend_from_slice(b"fl-wire-v2:");
    msg.extend_from_slice(prover.tag());
    msg.extend_from_slice(verifier_nonce);
    msg.extend_from_slice(prover_nonce);
    msg.extend_from_slice(prover_host.as_bytes());
    msg
}

/// MAC proving that the `prover` end holds `token`, over the nonce the verifier issued, the
/// nonce the prover issued and the prover's host name.
pub fn compute_psk_mac(
    token: &[u8],
    prover: PeerRole,
    verifier_nonce: &[u8],
    prover_nonce: &[u8],
    prover_host: &str,
) -> String {
    sign_psk_mac(
        token,
        &build_mac_input(prover, verifier_nonce, prover_nonce, prover_host),
    )
}

pub fn verify_psk_mac(
    token: &[u8],
    prover: PeerRole,
    verifier_nonce: &[u8],
    prover_nonce: &[u8],
    prover_host: &str,
    mac_b64: &str,
) -> bool {
    verify_auth_mac(
        token,
        &build_mac_input(prover, verifier_nonce, prover_nonce, prover_host),
        mac_b64,
    )
}

fn sign_psk_mac(token: &[u8], input: &[u8]) -> String {
    let key = hmac::Key::new(hmac::HMAC_SHA256, token);
    BASE64.encode(hmac::sign(&key, input).as_ref())
}

fn verify_auth_mac(token: &[u8], input: &[u8], mac_b64: &str) -> bool {
    let Ok(mac_bytes) = BASE64.decode(mac_b64.trim()) else {
        return false;
    };
    let key = hmac::Key::new(hmac::HMAC_SHA256, token);
    hmac::verify(&key, input, &mac_bytes).is_ok()
}

struct PeerChallenge<'a> {
    node_id: &'a str,
    host: &'a str,
    nonce: &'a [u8],
    journal_incarnation: Option<PeerJournalIncarnation>,
}

fn build_auth_mac_input(
    role: PeerRole,
    verifier: &PeerChallenge<'_>,
    prover: &PeerChallenge<'_>,
    cursors: (u64, u64, u64),
) -> Vec<u8> {
    let legacy = build_mac_input(role, verifier.nonce, prover.nonce, prover.host);
    let (Some(prover_journal), Some(verifier_journal)) =
        (prover.journal_incarnation, verifier.journal_incarnation)
    else {
        return legacy;
    };
    positioned_auth_transcript(
        &legacy,
        (prover.node_id, prover_journal),
        (verifier.node_id, verifier_journal),
        cursors.into(),
    )
}

/// Execute the mutual 32-byte nonce + HMAC-SHA256 PSK handshake on `ws` (spec §3.4).
pub fn handshake_peer(
    ws: &mut WsStream,
    local_node_id: &str,
    local_host: &str,
    psk: &[u8],
    last_msg_seq: u64,
    last_rcpt_seq: u64,
    last_agent_seq: u64,
) -> Result<PeerHandshakeOutcome, WsError> {
    handshake_peer_with_cursors(ws, local_node_id, local_host, psk, |_| {
        (last_msg_seq, last_rcpt_seq, last_agent_seq)
    })
}

/// Execute the mutual PSK handshake on `ws`, resolving the catch-up sequence cursors
/// `(last_msg_seq, last_rcpt_seq, last_agent_seq)` for `remote_node_id` after receiving
/// the remote peer's `Challenge`.
pub fn handshake_peer_with_cursors(
    ws: &mut WsStream,
    local_node_id: &str,
    local_host: &str,
    psk: &[u8],
    cursors_for_remote: impl FnOnce(&str) -> (u64, u64, u64),
) -> Result<PeerHandshakeOutcome, WsError> {
    handshake_with_mode(
        ws,
        local_node_id,
        local_host,
        psk,
        None,
        false,
        |node_id, _| cursors_for_remote(node_id),
    )
    .map(|(peer, _, _)| peer)
}

/// A positioned link has authenticated both running journal incarnations.
pub(crate) fn negotiate_peer_sync(
    ws: &mut WsStream,
    local_node_id: &str,
    local_host: &str,
    psk: &[u8],
    local_journal: PeerJournalIncarnation,
    group_handoff: bool,
    cursors_for_remote: impl FnOnce(&str, PeerJournalIncarnation) -> (u64, u64, u64),
) -> Result<(PeerHandshakeOutcome, Option<PeerSyncProgress>, bool), WsError> {
    handshake_with_mode(
        ws,
        local_node_id,
        local_host,
        psk,
        Some(local_journal),
        group_handoff,
        |node_id, incarnation| {
            incarnation
                .map(|id| cursors_for_remote(node_id, id))
                .unwrap_or_default()
        },
    )
}

fn handshake_with_mode(
    ws: &mut WsStream,
    local_node_id: &str,
    local_host: &str,
    psk: &[u8],
    local_journal: Option<PeerJournalIncarnation>,
    group_handoff: bool,
    cursors_for_remote: impl FnOnce(&str, Option<PeerJournalIncarnation>) -> (u64, u64, u64),
) -> Result<(PeerHandshakeOutcome, Option<PeerSyncProgress>, bool), WsError> {
    ws.set_read_timeout(Some(HANDSHAKE_TIMEOUT))?;
    ws.set_write_timeout(Some(HANDSHAKE_TIMEOUT))?;

    let rng = SystemRandom::new();
    let mut local_nonce = [0u8; 32];
    rng.fill(&mut local_nonce)
        .map_err(|_| WsError::Handshake("RNG failure".into()))?;
    let local_nonce_b64 = BASE64.encode(local_nonce);

    ws.send_json(&PeerHello {
        frame: PeerFrame::Challenge {
            protocol_version: WIRE_PROTOCOL_VERSION,
            node_id: local_node_id.to_string(),
            host: local_host.to_string(),
            nonce: local_nonce_b64,
        },
        // This field is also our capability offer. A peer that only knows the
        // earlier positioned_catchup flag must replay legacy frames with us.
        journal_incarnation: local_journal,
    })?;

    let hello: PeerHello = ws.recv_json()?;
    let PeerFrame::Challenge {
        protocol_version,
        node_id: remote_node_id,
        host: remote_host,
        nonce: remote_nonce_b64,
    } = hello.frame
    else {
        let _ = ws.close();
        return Err(WsError::Handshake("expected PeerFrame::Challenge".into()));
    };

    if protocol_version != WIRE_PROTOCOL_VERSION {
        let _ = ws.close();
        return Err(WsError::Handshake(format!(
            "unsupported wire protocol version {protocol_version}"
        )));
    }
    let remote_nonce = BASE64
        .decode(remote_nonce_b64.trim())
        .map_err(|_| WsError::Handshake("invalid base64 remote nonce".into()))?;
    if remote_nonce.len() != 32 {
        let _ = ws.close();
        return Err(WsError::Handshake("remote nonce must be 32 bytes".into()));
    }

    let local_role = if ws.is_client() {
        PeerRole::Client
    } else {
        PeerRole::Server
    };
    let local_challenge = PeerChallenge {
        node_id: local_node_id,
        host: local_host,
        nonce: &local_nonce,
        journal_incarnation: local_journal,
    };
    let remote_challenge = PeerChallenge {
        node_id: &remote_node_id,
        host: &remote_host,
        nonce: &remote_nonce,
        journal_incarnation: hello.journal_incarnation,
    };
    // The daemon's lookup only reads existing progress. The caller records the
    // incarnation after Auth verifies. Legacy public callers choose their own offsets.
    let requested = cursors_for_remote(&remote_node_id, hello.journal_incarnation);
    let (last_msg_seq, last_rcpt_seq, last_agent_seq) = requested;
    let local_mac = sign_psk_mac(
        psk,
        &build_auth_mac_input(local_role, &remote_challenge, &local_challenge, requested),
    );
    // Only the positioned transcript authenticates the remote node and journal.
    let group_handoff =
        group_handoff && local_journal.is_some() && hello.journal_incarnation.is_some();
    ws.send_json(&PeerAuth {
        group_handoff,
        frame: PeerFrame::Auth {
            mac: local_mac,
            last_msg_seq,
            last_rcpt_seq,
            last_agent_seq,
        },
    })?;

    let auth: PeerAuth = ws.recv_json()?;
    let PeerFrame::Auth {
        mac: remote_mac,
        last_msg_seq: remote_last_msg_seq,
        last_rcpt_seq: remote_last_rcpt_seq,
        last_agent_seq: remote_last_agent_seq,
    } = auth.frame
    else {
        let _ = ws.close();
        return Err(WsError::Handshake("expected PeerFrame::Auth".into()));
    };

    let remote_requested = (
        remote_last_msg_seq,
        remote_last_rcpt_seq,
        remote_last_agent_seq,
    );
    if !verify_auth_mac(
        psk,
        &build_auth_mac_input(
            local_role.opposite(),
            &local_challenge,
            &remote_challenge,
            remote_requested,
        ),
        &remote_mac,
    ) {
        let _ = ws.close();
        return Err(WsError::Handshake(
            "PSK HMAC-SHA256 authentication failed".into(),
        ));
    }

    ws.set_read_timeout(Some(PEER_READ_TIMEOUT))?;
    let sync = local_journal
        .and(hello.journal_incarnation)
        .map(|incarnation| PeerSyncProgress {
            node_id: remote_node_id.clone(),
            incarnation,
            confirmed: requested.into(),
        });
    Ok((
        PeerHandshakeOutcome {
            remote_node_id,
            remote_host,
            remote_last_msg_seq,
            remote_last_rcpt_seq,
            remote_last_agent_seq,
        },
        sync,
        group_handoff && auth.group_handoff,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use fl_core::at::At;
    use fl_core::ferrowire::{
        DeliveryStatus, MessageKind, MessageUrgency, WireAddress, fallback_agent_iri,
    };
    use fl_core::ids::MessageId;
    use fl_core::iri::Iri;
    use std::net::TcpListener;

    #[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
    #[serde(tag = "type", rename_all = "snake_case")]
    enum LegacyDeliveryFrame {
        SyncBatch {
            registry_events: Vec<RegistryEvent>,
            messages: Vec<WireMessage>,
            receipts: Vec<DeliveryReceipt>,
        },
        Publish {
            message: Box<WireMessage>,
            receipts: Vec<DeliveryReceipt>,
        },
    }

    fn direct_mail() -> (WireMessage, DeliveryReceipt) {
        let id = MessageId(Iri::parse("urn:fl:message:delivery-proof").unwrap());
        let at = At::from_unix_millis(1_700_000_000_000);
        let recipient = "recipient";
        let message = WireMessage {
            id: id.clone(),
            thread_id: id.clone(),
            reply_to: None,
            correlation_id: None,
            sender_id: None,
            sender_name: "sender".into(),
            sender_host: None,
            to: WireAddress::AgentName(recipient.into()),
            kind: MessageKind::Mail,
            urgency: MessageUrgency::Normal,
            durable: false,
            subject: "Delivery proof".into(),
            body: "Peer protocol fixture.".into(),
            created_at: at.clone(),
            deadline_at: None,
        };
        let receipt = DeliveryReceipt {
            message_id: id,
            recipient_id: fallback_agent_iri(recipient),
            recipient_name: recipient.into(),
            status: DeliveryStatus::Pending,
            attempts: 0,
            updated_at: at,
            acked_at: None,
        };
        (message, receipt)
    }

    #[test]
    fn legacy_v2_peers_negotiate_replay_in_either_connection_role() {
        const TIMEOUT: Duration = Duration::from_secs(3);
        const PSK: &[u8] = b"positioned compatibility test key";
        let legacy = |mut ws: WsStream, flag_only: bool| {
            let role = if ws.is_client() {
                PeerRole::Client
            } else {
                PeerRole::Server
            };
            let nonce = [8u8; 32];
            let mut hello = serde_json::to_value(PeerFrame::Challenge {
                protocol_version: WIRE_PROTOCOL_VERSION,
                node_id: "legacy".into(),
                host: "legacy-host".into(),
                nonce: BASE64.encode(nonce),
            })
            .unwrap();
            if flag_only {
                hello["positioned_catchup"] = serde_json::json!(true);
            }
            ws.send_json(&hello).unwrap();
            let remote_hello: serde_json::Value = ws.recv_json().unwrap();
            assert!(remote_hello.get("positioned_catchup").is_none());
            let PeerFrame::Challenge { nonce: remote, .. } =
                serde_json::from_value(remote_hello).unwrap()
            else {
                panic!("expected a legacy-readable challenge");
            };
            let remote = BASE64.decode(remote).unwrap();
            // A flag-only daemon sees no old offer and sends zero, whereas a
            // public legacy caller can still provide its own cursor tuple.
            let (last_msg_seq, last_rcpt_seq, last_agent_seq) =
                if flag_only { (0, 0, 0) } else { (31, 32, 33) };
            ws.send_json(&PeerFrame::Auth {
                mac: compute_psk_mac(PSK, role, &remote, &nonce, "legacy-host"),
                last_msg_seq,
                last_rcpt_seq,
                last_agent_seq,
            })
            .unwrap();
            let PeerFrame::Auth {
                mac,
                last_msg_seq,
                last_rcpt_seq,
                last_agent_seq,
            } = ws.recv_json().unwrap()
            else {
                panic!("expected a legacy auth frame");
            };
            assert!(verify_psk_mac(
                PSK,
                role.opposite(),
                &nonce,
                &remote,
                "new-host",
                &mac
            ));
            assert_eq!((last_msg_seq, last_rcpt_seq, last_agent_seq), (0, 0, 0));
        };
        let upgraded = |mut ws: WsStream, flag_only: bool| {
            let (peer, sync, groups) = negotiate_peer_sync(
                &mut ws,
                "new",
                "new-host",
                PSK,
                PeerJournalIncarnation([5; 16]),
                true,
                |_, _| panic!("a legacy challenge cannot select a journal cursor"),
            )
            .unwrap();
            assert_eq!(peer.remote_node_id, "legacy");
            assert!(!groups);
            assert_eq!(
                (
                    peer.remote_last_msg_seq,
                    peer.remote_last_rcpt_seq,
                    peer.remote_last_agent_seq
                ),
                if flag_only { (0, 0, 0) } else { (31, 32, 33) }
            );
            assert!(sync.is_none());
        };
        for (legacy_is_client, flag_only) in
            [(true, false), (false, false), (true, true), (false, true)]
        {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let _fixture = crate::test_isolation::register_tcp_listener(&listener).unwrap();
            let address = listener.local_addr().unwrap();
            std::thread::scope(|scope| {
                scope.spawn(|| {
                    let (tcp, _) = listener.accept().unwrap();
                    let ws = WsStream::accept(tcp, TIMEOUT).unwrap();
                    if legacy_is_client {
                        upgraded(ws, flag_only)
                    } else {
                        legacy(ws, flag_only)
                    }
                });
                let ws = WsStream::connect(&format!("ws://{address}/wire"), TIMEOUT).unwrap();
                if legacy_is_client {
                    legacy(ws, flag_only)
                } else {
                    upgraded(ws, flag_only)
                }
            });
        }
    }

    #[test]
    fn wire_v2_publish_distinguishes_legacy_ambiguous_and_unattempted() {
        let (message, receipt) = direct_mail();
        let legacy = LegacyDeliveryFrame::Publish {
            message: Box::new(message.clone()),
            receipts: vec![receipt.clone()],
        };
        let legacy_json = serde_json::to_value(&legacy).unwrap();
        for proof in [
            None,
            Some(DirectDeliveryProof::Ambiguous),
            Some(DirectDeliveryProof::Unattempted(Box::new(receipt.clone()))),
        ] {
            let absent = proof.is_none();
            let frame = PeerFrame::Publish {
                group_offer: false,
                message: message.clone(),
                receipts: vec![receipt.clone()],
                direct_delivery_proof: proof,
            };
            let json = serde_json::to_value(&frame).unwrap();
            assert_eq!(json.get("direct_delivery_proof").is_none(), absent);
            assert_eq!(
                serde_json::from_value::<PeerFrame>(json.clone()).unwrap(),
                frame
            );
            assert_eq!(
                serde_json::from_value::<LegacyDeliveryFrame>(json.clone()).unwrap(),
                legacy
            );
            if absent {
                assert_eq!(json, legacy_json);
            }
        }
    }

    #[test]
    fn group_offer_is_an_optional_v2_publish_extension() {
        let (mut message, receipt) = direct_mail();
        message.to = WireAddress::All;
        let legacy = LegacyDeliveryFrame::Publish {
            message: Box::new(message.clone()),
            receipts: vec![receipt.clone()],
        };
        let missing = serde_json::to_value(&legacy).unwrap();
        let mut explicit_false = missing.clone();
        explicit_false["group_offer"] = false.into();
        let plain = PeerFrame::Publish {
            message: message.clone(),
            receipts: vec![receipt.clone()],
            direct_delivery_proof: None,
            group_offer: false,
        };
        assert_eq!(
            serde_json::from_value::<PeerFrame>(missing.clone()).unwrap(),
            plain
        );
        assert_eq!(
            serde_json::from_value::<PeerFrame>(explicit_false).unwrap(),
            plain
        );
        assert_eq!(serde_json::to_value(plain).unwrap(), missing);

        let offer = PeerFrame::Publish {
            message,
            receipts: vec![receipt],
            direct_delivery_proof: None,
            group_offer: true,
        };
        let json = serde_json::to_value(&offer).unwrap();
        assert_eq!(json["group_offer"], true);
        assert_eq!(
            serde_json::from_value::<PeerFrame>(json.clone()).unwrap(),
            offer
        );
        assert_eq!(
            serde_json::from_value::<LegacyDeliveryFrame>(json).unwrap(),
            legacy
        );
    }

    #[test]
    fn wire_v2_catchup_proof_stays_outside_receipt_journal_rows() {
        let (message, receipt) = direct_mail();
        let legacy = LegacyDeliveryFrame::SyncBatch {
            registry_events: vec![],
            messages: vec![message.clone()],
            receipts: vec![],
        };
        let legacy_json = serde_json::to_value(&legacy).unwrap();
        let default_frame = PeerFrame::SyncBatch {
            registry_events: vec![],
            messages: vec![message.clone()],
            receipts: vec![],
            direct_delivery_proofs: None,
        };
        assert_eq!(
            serde_json::from_value::<PeerFrame>(legacy_json.clone()).unwrap(),
            default_frame
        );
        assert_eq!(serde_json::to_value(default_frame).unwrap(), legacy_json);

        let explicit_empty = PeerFrame::SyncBatch {
            registry_events: vec![],
            messages: vec![message.clone()],
            receipts: vec![],
            direct_delivery_proofs: Some(vec![]),
        };
        let empty_json = serde_json::to_value(&explicit_empty).unwrap();
        assert_eq!(empty_json["direct_delivery_proofs"], serde_json::json!([]));
        assert_eq!(
            serde_json::from_value::<PeerFrame>(empty_json.clone()).unwrap(),
            explicit_empty
        );
        assert_eq!(
            serde_json::from_value::<LegacyDeliveryFrame>(empty_json).unwrap(),
            legacy
        );

        let proved_frame = PeerFrame::SyncBatch {
            registry_events: vec![],
            messages: vec![message],
            receipts: vec![],
            direct_delivery_proofs: Some(vec![receipt]),
        };
        let proved_json = serde_json::to_value(&proved_frame).unwrap();
        assert_eq!(
            serde_json::from_value::<PeerFrame>(proved_json.clone()).unwrap(),
            proved_frame
        );
        assert_eq!(
            serde_json::from_value::<LegacyDeliveryFrame>(proved_json).unwrap(),
            legacy
        );
    }

    #[test]
    fn group_handoff_requires_both_v2_peers_to_opt_in() {
        for (a, b) in [(true, true), (true, false), (false, true)] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let _fixture = crate::test_isolation::register_tcp_listener(&listener).unwrap();
            let addr = listener.local_addr().unwrap();
            let server = std::thread::spawn(move || {
                let mut ws =
                    WsStream::accept(listener.accept().unwrap().0, HANDSHAKE_TIMEOUT).unwrap();
                negotiate_peer_sync(
                    &mut ws,
                    "b",
                    "host-b",
                    b"fixture",
                    PeerJournalIncarnation([2; 16]),
                    b,
                    |_, _| (0, 0, 0),
                )
                .unwrap()
                .2
            });
            let mut ws = WsStream::connect(&format!("ws://{addr}/"), HANDSHAKE_TIMEOUT).unwrap();
            let (_, sync, enabled) = negotiate_peer_sync(
                &mut ws,
                "a",
                "host-a",
                b"fixture",
                PeerJournalIncarnation([1; 16]),
                a,
                |_, _| (0, 0, 0),
            )
            .unwrap();
            assert!(sync.is_some());
            assert_eq!(enabled, a && b);
            assert_eq!(server.join().unwrap(), a && b);
        }
    }

    #[test]
    fn mutual_psk_handshake_succeeds_for_matching_token_and_rejects_mismatch() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let _listener_fixture = crate::test_isolation::register_tcp_listener(&listener).unwrap();
        let addr = listener.local_addr().unwrap();

        // 1. Matching PSK
        let srv = std::thread::spawn(move || {
            let (tcp, _) = listener.accept().unwrap();
            let mut ws = WsStream::accept(tcp, Duration::from_secs(2)).unwrap();
            handshake_peer(&mut ws, "node-b", "host-b", b"shared-secret", 10, 20, 5).unwrap()
        });

        let mut cli =
            WsStream::connect(&format!("ws://{addr}/wire"), Duration::from_secs(2)).unwrap();
        let out_a =
            handshake_peer(&mut cli, "node-a", "host-a", b"shared-secret", 1, 2, 3).unwrap();
        let out_b = srv.join().unwrap();

        assert_eq!(out_a.remote_node_id, "node-b");
        assert_eq!(out_a.remote_last_msg_seq, 10);
        assert_eq!(out_b.remote_node_id, "node-a");
        assert_eq!(out_b.remote_last_msg_seq, 1);

        // 2. Mismatched PSK fails authentication
        let listener2 = TcpListener::bind("127.0.0.1:0").unwrap();
        let _listener2_fixture = crate::test_isolation::register_tcp_listener(&listener2).unwrap();
        let addr2 = listener2.local_addr().unwrap();
        let srv2 = std::thread::spawn(move || {
            let (tcp, _) = listener2.accept().unwrap();
            let mut ws = WsStream::accept(tcp, Duration::from_secs(2)).unwrap();
            handshake_peer(&mut ws, "node-b", "host-b", b"secret-1", 0, 0, 0)
        });
        let mut cli2 =
            WsStream::connect(&format!("ws://{addr2}/wire"), Duration::from_secs(2)).unwrap();
        let res_a = handshake_peer(&mut cli2, "node-a", "host-a", b"wrong-secret", 0, 0, 0);
        let res_b = srv2.join().unwrap();
        assert!(res_a.is_err() || res_b.is_err());
    }

    /// Audit W-1: the handshake MAC carried no role binding, so a server that signs its own
    /// challenge response on one connection can be replayed against itself on another. The
    /// attacker needs no PSK: it asks the victim to answer a challenge built from the nonce the
    /// victim issued on a second connection, then presents that answer back as its own.
    #[test]
    fn psk_handshake_is_not_open_to_a_reflection_attack() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let _listener_fixture = crate::test_isolation::register_tcp_listener(&listener).unwrap();
        let addr = listener.local_addr().unwrap();
        let victim = std::thread::spawn(move || {
            let mut handles = Vec::new();
            for _ in 0..2 {
                let (tcp, _) = listener.accept().unwrap();
                handles.push(std::thread::spawn(move || {
                    let mut ws = WsStream::accept(tcp, Duration::from_secs(2)).unwrap();
                    handshake_peer(&mut ws, "victim", "victim-host", b"real-secret", 0, 0, 0)
                        .map(|_| ())
                }));
            }
            handles
                .into_iter()
                .map(|h| h.join().unwrap())
                .collect::<Vec<_>>()
        });

        let url = format!("ws://{addr}/wire");
        let mut oracle = WsStream::connect(&url, Duration::from_secs(2)).unwrap();
        let mut target = WsStream::connect(&url, Duration::from_secs(2)).unwrap();
        let PeerFrame::Challenge {
            nonce: oracle_nonce,
            ..
        } = oracle.recv_json::<PeerFrame>().unwrap()
        else {
            panic!("expected a challenge on the oracle connection");
        };
        let PeerFrame::Challenge {
            nonce: target_nonce,
            ..
        } = target.recv_json::<PeerFrame>().unwrap()
        else {
            panic!("expected a challenge on the target connection");
        };

        // Oracle connection: claim the nonce the victim issued on the target connection.
        oracle
            .send_json(&PeerFrame::Challenge {
                protocol_version: WIRE_PROTOCOL_VERSION,
                node_id: "attacker".into(),
                host: "attacker-host".into(),
                nonce: target_nonce,
            })
            .unwrap();
        let PeerFrame::Auth { mac, .. } = oracle.recv_json::<PeerFrame>().unwrap() else {
            panic!("expected the victim's Auth on the oracle connection");
        };
        drop(oracle);

        // Target connection: present the oracle's nonce, the victim's own host, and its MAC.
        target
            .send_json(&PeerFrame::Challenge {
                protocol_version: WIRE_PROTOCOL_VERSION,
                node_id: "attacker".into(),
                host: "victim-host".into(),
                nonce: oracle_nonce,
            })
            .unwrap();
        let _victim_auth = target.recv_json::<PeerFrame>().unwrap();
        target
            .send_json(&PeerFrame::Auth {
                mac,
                last_msg_seq: 0,
                last_rcpt_seq: 0,
                last_agent_seq: 0,
            })
            .unwrap();

        let results = victim.join().unwrap();
        assert!(
            results[1].is_err(),
            "reflected MAC authenticated an attacker that does not hold the PSK"
        );
    }
}
