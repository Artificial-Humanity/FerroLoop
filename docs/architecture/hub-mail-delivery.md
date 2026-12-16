# Hub mail delivery

Deploy Hub, integrated Wire, and the Store owner together against the same
workspace registry. Both the ferro and redb backends persist admission and
publication independently of a daemon connection.

## Admission and recovery

Hub resolves the route under the registration locks. Store commits the envelope,
receipts, delivery ownership and publication marker in one transaction. Both
live publication and reconnect read the same direct delivery evidence.

* A direct local route keeps the attempt on this node. A hosted send also gets
  a daemon admission. A claim or early ACK cannot consume the publication marker.
* A remote-only direct recipient can receive a peer proof. A later local
  registration cannot claim that delivery.
* For name-based groups, Hub reserves the first attempt for each locally
  routed member in the initial receipt. A daemon send reserves its local
  subset and pins its remote destinations before any relay or native work.
  Tree addresses keep their separate per-recipient admission rules.

The daemon publishes envelopes independently of delivery. A receipt write
records its local journal sequence in the same transaction. The drain clears
that work only if the sequence still matches. Restart reuses the message ID.
An uncertain attempt stays pending. A queued Codex delivery remains unread
until acknowledged.

## Peer delivery

Version 2 peers exchange journal incarnations in the challenge. Positioned
links authenticate the node, incarnation and requested positions. They resume
bounded batches from the sender's confirmed message, receipt and registry
positions. Live updates never advance those positions. A new incarnation or
a legacy link replays from the start. Imports are idempotent. The receiver
uses committed receipt changes, and tree catch-up projects the final receipt
across batch boundaries while retaining each journal position.

Direct delivery requires current, unattempted evidence for the exact recipient.
A competing attempt for the same persona suppresses that proof. A missing or
ambiguous proof leaves the envelope in the mailbox. A direct proof cannot
authorize a group.

Both positioned endpoints must opt in to `group_handoff` in Auth. They exchange
bounded `GroupRoutes` snapshots before registration and refresh changed names.
Only the origin issues a `GroupOffer`. It includes the original envelope, all
receipt identities and the selected recipient IDs for one destination node.
Every group `Publish`, including an old `group_offer: true`, and every catch-up
batch carries history only. Relays never turn that history into another offer.

**Timing limitation.** Wire selects owners once, at the daemon send or the
first publication of a queued Hub send. A missing, saturated or stale snapshot
can leave mail in the mailbox even if a route appears immediately afterward.
Conflicting owners for a name prevent its selection. Parallel links count once
only when the authenticated node, journal incarnation and route snapshot agree.
An unselected recipient stays mailbox-only across advertisements and reconnects.

For a pinned destination, a withdrawal can delay acceptance. Wire retries the
same owner when its routes return or it reconnects. Two simultaneous incarnations
of that node suspend the handoff. An already resolved recipient needs no route.
The receiver compares selected pending receipts before and after import. Exact
history may precede a live offer. A conflicting pending snapshot cannot become
exact through replay. The receiver sends `GroupAccepted` only after the entire
pending subset has durable reservations or consumed claims. Delivered, expired
and acknowledged rows already have a recorded outcome. Acceptance transfers
responsibility for delivery and leaves the mailbox acknowledgment separate.

Workers consume exact claims before transport and recheck the deadline.
An interruption can leave an unconfirmed claim. Reconcile it against the
original recipient before retrying. Only a proven zero-input composer refusal
can restore a consumed reservation.

## Rollout and checks

Upgrade receivers first, including standalone Wire. Keep older receivers that
can submit proofless history out of automatic delivery. Protocol version 2 alone
does not establish that a receiver enforces this policy. Positioned peers without
group handoff retain direct proofs and positioned catch-up. Legacy peers can
still exchange mailbox history.

### Rollback

The Store at `dd810213` reads only timestamps in `wire_awaiting_daemon`.
It cannot read object-form group markers, including closed partitions kept
until prune. Both Store backends at `84bf0415` reject the `Selecting` stage.
An incompatible row can prevent the older owner from listing admissions.

Before rollback, stop new submissions and drain outstanding publications
with a compatible Store owner. Use that owner to reconcile pending, pinned
or uncertain deliveries against their original IDs and receipts. Keep the
compatible owner until the target version can read every remaining marker.
Do not rewrite or drop markers or resubmit messages to clear them. Keep
automatic delivery disabled on older Wire receivers that cannot enforce
the current admission policy.

Run the isolated checks from the repository root.

```sh
cargo test --offline --locked -p fl-hub --lib latency_tests::wire_send
cargo test --offline --locked -p fl-wire --lib -- peer::tests:: group_ inline_publication overlapping_all_routes proofless_direct_history peer_catchup
cargo test --offline --locked -p fl-store --lib -- ferrostore::tests_verify every_remote_write_body_runs_twice_to_the_same_ops
cargo test --offline --locked -p fl-store --test wire_peer_proofs
```
