# Encrypted live updates

Space members can send ephemeral updates when the client's realtime subscription
has been acknowledged. A disconnect clears the queue and remote state. Polling
hosts return `false` on send. A successful enqueue is best effort and carries
no delivery guarantee.

```rust
space.set_presence(doc, Some(cursor.to_be_bytes().to_vec())).await?;
let participants = space.presence(doc)?;
space.set_presence(doc, None).await?;
```

**Presence** is scoped to the space, node ID and current device. The root node
is valid. Empty data is distinct from leaving. Data can be up to 4 KiB, expires
after six seconds and never includes the local device in the returned list.
Drive refreshes every two seconds and sends movement updates at most once
every 90 ms. It uses the [live selection format](documents.md#ephemeral-cursors). The application envelope in encrypted `LivePlain::Presence.data`
is `FSP1 || account_id[32] || node_id[16] || flag || bytes`. Flag 1 sets a value.
Flag 0 leaves and has no trailing bytes. The account hint is checked against
the current membership and a verified device chain. A new device can trigger
a rate-limited chain refresh for a known member.

**Provisional edits** use `Space::live_op` to construct a tagged operation from
a protocol header and body. `Space::send_live_ops` accepts `LiveOps` with the
intended durable device sequence. `Space::next_live_sequence` reads the next
unsigned sequence without reserving it. A writer should serialize its own
writes and commit real edits in signed batches at least once a second. On
`Event::LiveChanged`, read `Space::live_ops()` and `Space::presence(node)` anew.
Pending updates vanish on a signed commit through their sequence, after five
seconds, on authorization loss or on disconnect. A recipient first needs to
know the author's verified chain. Opening with presence or a signed batch is
sufficient. Operations carry no account hint and never trigger chain fan-out.

The client uses the established E-12 wire format and current epoch keys.
It checks the verified log head, active device, key holding, membership,
expiry, role, payload structure, node tags, MAC and replay counters. Readers
may send presence. Only writers may send provisional operations. A live MAC
proves space-key possession. The [single-node relay](../../crates/fsync-server/src/http/realtime.rs)
also checks the sender against the authenticated WebSocket session and
[rejects a mismatched device](../../crates/fsync-server/tests/realtime.rs).
That relay check does not provide end-to-end proof of authorship. A member
working with a dishonest relay could impersonate a device and advance its
counter at another receiver. Keep provisional data out of authorization
decisions. Only regular signed batches can make persistent changes.

Live frames use ID zero, a 65,536-byte ciphertext ceiling and 50 ms minimum
send spacing. Per client, 64 outbound messages, 64 received provisional
batches and 256 presence entries are retained at most. Pending presence for
the same document coalesces, as do live notifications to paused event readers.
Local table 27 retains only the last sent or accepted counter keyed by space
and device. No live frame or presence value is stored.

```sh
cargo test --locked -p fsync-client live::
cargo test --locked -p fsync-e2e --test e2e live::
```
