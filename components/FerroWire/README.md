# FerroWire (`fl-wire`)

<p align="center">
  <img src="docs/assets/ferrowire-hero.jpg" alt="FerroWire agent messaging illustration" width="100%" />
</p>

**Durable agent-to-agent messaging: lasting agent IRIs, case-insensitive addresses, per-agent mailboxes with delivery receipts, a local Unix-socket daemon, a WebSocket/TLS peer relay, and native push delivery to five coding-agent CLIs.**

FerroWire is an independent sub-product of the [FerroLoop](https://github.com/FerroLoop/Agent-Orchestration-Platform) suite. It is the transport half of agent messaging: `fl-wire` holds the daemon, the peer protocol, the route table and the push dispatcher. The message model (`fl_core::ferrowire`) and the storage traits (`fl_core::store::{MessageStore, AgentRegistry}`) live in `fl-core`, with a durable `RedbStore` backend in `fl-store`. Both are local path dependencies on `crates/core` and `crates/store` in the platform checkout.

## Why it exists

A coding agent that is busy, restarted or on another machine still has to receive its messages. FerroWire stores every message in a durable mailbox first, then pushes it to the live session when one exists. A message is never lost because the recipient was idle, and a receipt records what happened to it.

## Capabilities

### Lasting agent identity and addresses

- Every agent has an immutable IRI (`urn:uuid:...`). A persona that is addressed before it registers gets the deterministic fallback IRI `urn:fl:agent:<name>`.
- Addresses are case-insensitive. `WireAddress` accepts:

  | Address | Reaches |
  | --- | --- |
  | `ferris`, `Ferris` | the persona with that name key |
  | `urn:uuid:...` | one agent by immutable IRI |
  | `urn:fl:agent:ferris` | a persona by fallback IRI |
  | `@all` | every agent |
  | `@area:<slug>` | every agent in a coverage area or project |
  | `@role:<role>` | every agent holding a role, such as `@role:lead` |
  | `@area:<slug>/<role>` | one role inside one area, such as `@area:ferroloop/lead` |

- The sender is resolved in a fixed order: explicit argument, then `AGENT_PERSONA` or `AGENT_NAME`, then vendor session and route-cache inspection, then the project lead found from the working directory in the agent registry, then `unknown`.

### Durable mailboxes with receipts

- Message kinds: `mail`, `ask`, `reply`, `handoff`, `task_offer`, `approval_request`, `system`. Urgency is `normal` or `urgent`. Replies join a thread by correlation ID.
- Limits are enforced at the boundary: subjects up to 512 bytes, bodies up to 262,144 bytes.
- Each recipient gets a `DeliveryReceipt`. Status moves `pending` → `delivered` → `acked`, or ends at `expired`. Receipts merge by a monotonic rank, so two machines that saw different halves of the story converge on the same result.
- Reading a mailbox with `ack` acknowledges what it returns.

### Local Unix-socket daemon

- One daemon per host listens on a Unix domain socket: `$XDG_RUNTIME_DIR/fl-wire.sock`, falling back to `~/.cache/fl/wire.sock`.
- The protocol is newline-delimited JSON. Requests: `send`, `read`, `ack`, `register_route`, `subscribe`, `status`, `shutdown`. Requests are capped at 2 MiB.
- `subscribe` streams events for one recipient or one correlation ID, which is how a caller waits for a reply.
- `LocalClient` is a small blocking client for the same socket.

### WebSocket/TLS peer relay

- Daemons on different machines relay to each other over RFC 6455 WebSocket, on `ws://` or `wss://` (rustls with the `ring` provider).
- A peer connection starts with a mutual challenge/response handshake. Each side proves it holds the shared token with an HMAC-SHA256 over both nonces and its own host name, with the role bound into the MAC so a reflected proof is useless.
- After the handshake, peers exchange catch-up batches followed by live `Publish`, `ReceiptUpdate` and `RegistryUpdate` frames. Pings run every 15 seconds and an idle peer is dropped after 45.
- Inbound peer connections are capped at 64. A daemon that listens for or dials peers refuses to start without a non-empty pre-shared key.

**Catch-up across builds.** Integrated and standalone peers that both advertise positioned
catch-up in the v2 handshake exchange `PositionedSyncBatch` frames. Receivers track the sender's
journal positions for messages, receipts, and registry events across reconnects during the daemon's
lifetime. They confirm only imported rows or rows with a logged terminal disposition. Live frames carry
no positions. With an older v2 peer, the upgraded side requests the retained history from position
zero and sends its own retained history as bounded legacy `SyncBatch` frames. Imports are idempotent
on replay.

**Direct mail across builds.** Proof-aware integrated and standalone receivers accept v2
catch-up and live envelopes as mailbox data. Automatic direct delivery requires current
first-delivery evidence for the exact receipt and a successful Store claim. A pending receipt
alone carries no delivery authority. A receiver that first stored a copy without evidence
keeps it in the mailbox even if a later copy brings a proof. An ambiguous local transport
attempt leaves the item available for reconciliation through the mailbox.

The evidence fields are optional in v2, so older senders can still synchronize mailbox data.
A receiver running an older standalone build may automatically submit proofless history.
Upgrade those receivers or keep them outside the peer topology used for automatic delivery
before connecting them to proof-aware peers.

**Live group mail across builds.** Both peers must advertise `group_handoff` during v2
authentication. They exchange `GroupRoutes` snapshots of their live persona names. A directed
`GroupOffer` carries the original group envelope and all its receipts, with the exact recipient
IDs selected for that owner. `GroupAccepted` acknowledges the handoff. Other peer frames carry
group mailbox history, which may arrive before the offer.

Standalone FerroWire selects from the local routes and connected peer snapshots at the time of
the send. A persona must have one unambiguous owner. Overlapping local and remote routes, claims
from distinct peers, or a connected peer without a route snapshot can leave a group recipient
mailbox-only. These snapshots cover the direct peer topology. Standalone makes a single outbound
offer per selected owner. If that handoff stalls, the group remains available for mailbox reads.
Upgrade or isolate peers that can automatically submit unproved group history before putting
them on the same relay topology.

### Push delivery to five vendor CLIs

The dispatcher keeps a route table (persona → live vendor session) and pushes eligible messages to the recipient's session. Routes are registered explicitly or discovered passively from the host.

| Vendor | Route kind |
| --- | --- |
| Claude Code | `claude` — session socket and transcript key |
| Antigravity | `agy` — conversation ID and language-server address |
| Codex | `codex` — thread ID and working directory |
| Muse | `muse` — session ID; pastes into a live tmux pane, else runs `muse exec` headless |
| Grok | `grok` — session ID; pastes into a live tmux pane, else runs `grok -p` headless |

A `webhook` route exists for deterministic tests that need to capture pushes without a vendor binary. A failed push is counted and retried up to 5 deliveries, then left in the mailbox. Headless turns get a 15-minute ceiling by default (`FL_WIRE_HEADLESS_TIMEOUT_SECS` overrides it). The dispatcher can also plan and run an interrupt (tmux send-keys or an Antigravity cascade cancel) and clear or re-forge a session.

### `agent-msg` compatibility

FerroWire is a drop-in replacement for the older `agent-msg` bus. The `fl wire` subcommands and an `agent-msg`-compatible command line (`register`, `roster`, `read --ack`, `send`, `broadcast`, `ack`) live in the FerroLoop CLI and drive this crate through the daemon socket. This crate has no binary of its own.

## Use as a library

With a platform checkout next to your project directory, add the standalone crate to your `Cargo.toml`.

```toml
[dependencies]
fl-wire = { path = "../Agent-Orchestration-Platform/components/FerroWire" }
```

If you use `fl_store::RedbStore`, use `crates/store` from that same checkout so the store and the daemon use the same core trait types.

```rust
use std::sync::Arc;
use fl_wire::daemon::{DaemonConfig, default_socket_path, spawn_daemon};

// `store` is any type that implements `MessageStore + AgentRegistry`,
// for example `fl_store::RedbStore`.
let config = DaemonConfig {
    node_id: "node-a".into(),
    host: "host-a".into(),
    socket_path: default_socket_path(),
    routes_path: None,
    home_override: None,
    listen_addr: None, // set to "0.0.0.0:7700" to accept peers (needs `psk`)
    peers: vec![],     // peer URLs to dial, such as "wss://host-b:7700"
    psk: vec![],
};
let handle = spawn_daemon(Arc::new(store), config)?;
println!("listening on {}", handle.socket_path().display());
```

| Module | Holds |
| --- | --- |
| `daemon` | Unix-socket server and client, peer relay, `spawn_daemon` |
| `peer` | peer frames, protocol version 2, PSK handshake |
| `ws` | RFC 6455 framing, client and server upgrade, `ws://` and `wss://` |
| `identity` | persona resolution, `VendorRoute`, `RouteTable`, passive route discovery |
| `dispatcher` | push delivery per vendor, retry bound, interrupt and session reset |

## Verification

Run these commands from `components/FerroWire` in the platform checkout.

```bash
cargo fmt --all -- --check
cargo clippy --all-targets --workspace -- -D warnings
cargo test --workspace
```

Run the mixed-build group handoff check from the FerroLoop platform root with both the integrated
and standalone handoff implementations present. Stage the harness and source changes if the
test sandbox has yet to index those paths.

```bash
scripts/test-sandboxed.sh -- /usr/bin/env CARGO_BUILD_JOBS=2 \
  python3 components/FerroWire/tests/mixed_group_handoff.py
```

The script builds both libraries offline and runs each daemon with its own temporary Store and
loopback sockets. It checks one webhook with the exact group envelope in each direction and
includes parallel links to the same owner. A peer using the capability-absent v2 handshake and a
separate two-owner case each exercise mailbox-only delivery with zero webhook submissions.
Use `--timeout` to adjust the readiness timeout in seconds and `--quiet-ms` to adjust the
observation interval after mailbox and webhook checks converge.

## License

Apache-2.0. See [LICENSE](LICENSE).
