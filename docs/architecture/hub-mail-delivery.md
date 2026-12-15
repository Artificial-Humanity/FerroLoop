# Hub mail delivery

Deploy Hub, integrated Wire, and the Store owner together against the same
workspace registry. Upgrade receiving peers before enabling automatic delivery.
The v2 handshake alone does not guarantee that an older or standalone receiver
will honor first-delivery evidence, especially for group mail. Keep such receivers
out of automatic group delivery until they enforce the same admission rules.

## Admission and recovery

Hub resolves the route under the registration locks. Store commits the envelope,
receipts, delivery ownership and publication marker in one transaction. Both
live publication and reconnect read the same direct delivery evidence.

* A direct local route keeps the attempt on this node. A hosted send also gets
  a daemon admission. A claim or early ACK cannot consume the publication marker.
* A remote-only direct recipient can receive a peer proof. A later local
  registration cannot claim that delivery.
* For groups, the first journal row reserves one attempt for each locally
  routed member. An interruption may leave a reservation without a confirmed
  submission. Check the exact recipient before retrying. Receivers dispatch
  only an unambiguous, unattempted receipt offered with a live envelope.
  Split catch-up history remains readable in the mailbox.

The daemon publishes envelopes independently of delivery. A receipt write
records its local journal sequence in the same transaction. The drain clears
that work only if the sequence still matches. Restart reuses the message ID.
An uncertain attempt stays pending. A queued Codex delivery remains unread
until acknowledged.

## Integration checks

Keep sender journal positions independent of the receipt publication marker.
Both batch import paths use `announce_imported_legacy_message` with no live
group offers. Live `Publish` passes the frame's receipts to
`announce_imported_offers` and schedules only the returned recipients. Retain
the shared direct-proof importer and the tree receipt ordering checks.

Run the isolated checks from the repository root.

```sh
cargo test --offline --locked -p fl-hub --lib latency_tests::wire_send
cargo test --offline --locked -p fl-wire --lib -- inline_publication overlapping_all_routes admission_keeps_unambiguous proofless_direct_history split_peer_catchup
cargo test --offline --locked -p fl-store --lib ferrostore::tests_verify
```
