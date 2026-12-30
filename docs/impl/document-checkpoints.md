# Document verification and history boundaries

See [Collaborative documents](documents.md) for the Drive demo, Rust editing
API, engine limits and draft recovery. [Offline files](offline.md) explains
device-local pinning. [Live updates](live.md) describes the separate presence
and provisional operation channel.

## Verifying a batch

The client verifies the batch signature, epoch, device sequence and keyring
anchors before decrypting its operations. For each supported document update
it checks the tagged node, restores the previous verified image and runs the
update in an isolated engine. The reducer takes the digest of the resulting
visible content and owner-bound frontier only when it accepts the operation.
A malformed update or invalid peer history advances the log position, leaves
the last good image unchanged and emits `Event::FaultyOp`. Missing keys,
network and storage failures stop verification for retry.

The fold holds the latest image for each changed node. A single host
transaction writes those images into table 24 together with the tree, log,
device sequences and outbox acknowledgements. A failed transaction drops the
in-memory candidate tree. Verification of another member's checkpoint uses
the same fold against a scratch tree and discards its candidate writes.
Rebasing onto an accepted checkpoint persists only the replayed suffix.

## Publishing a checkpoint

1. Settle pending local document edits and prior snapshot uploads.
   A scheduled or history-break checkpoint of the sync loop never waits for
   the outbox. It ignores unrelated queued writes and proceeds if the verified
   tree is already safe. Otherwise it stages snapshots once no document edit
   is queued and returns. The outbox worker resumes the attempt when they
   land, before it sends the next edit. In the background a document gets
   at most one snapshot per 30 seconds, and none for a state that was
   already submitted without being accepted.
2. Find documents with no snapshot covering their latest verified change.
   Seal each full replica into an independent container under a fresh file
   key using the manifest root key derivation. The object has no child edges.
   Sign the node ID, covered sequence, state digest and wrapped file key
   together with the object reference. Stage at most 16 per batch, subject
   to the server's byte limit.
3. Release the space lock during upload, then verify the accepted operations.
   A stale proposal has no effect. A proposed current snapshot must open,
   reconstruct all its dependencies and match the expected digest. A failed
   proposal cannot make the document safe for log truncation.
4. Recheck after concurrent changes. An unchanged head that still lacks its
   snapshot after the submission stops the checkpoint attempt. Seal the
   checkpoint only once every changed document has a covering snapshot.

A cold reader can fetch the referenced object after truncation, verify its
digest and save the reconstructed image. A matching table 24 row avoids
the network on later reads. Scratch replay of an earlier state uses its
own covering snapshot if the current row is newer.

If the document engine runs out of memory or fails while the client verifies
a published checkpoint, that says nothing about the checkpoint. The client
keeps the verified content, shows the document warning for the space and tries
again on the next sync, or after a minute in the background.

## After an upgrade

A build can judge a document update differently from the one that stored the
tree. The new build notices this on the first sync and replays the verified log
since its last checkpoint before it signs, seals or applies anything else. Most
devices pay for this once. A space without document changes since that checkpoint
only has its log read, and a new device never replays anything twice.

| Situation | Behavior |
|---|---|
| An update is valid now | It appears in the document, and the next checkpoint matches a fresh replay. If it was this device's own edit and was listed as a conflict, that entry is settled. Entries of documents in Trash stay, because their text is not in view. |
| An update is invalid now | It leaves the shared document on every device. This device keeps what it showed before as a private version named **Before update**, also offline. |
| Queued edits | They stay queued. An edit that depends on a dropped update becomes a `document_conflict` with a recoverable draft. |
| Offline, out of memory, an engine failure or a crash | The old tree stays readable and the replay starts over. The space sends and receives nothing in between. |
| Long history since the last checkpoint | It is read 64 records at a time, but the whole replay is one commit. Memory grows with the documents it changes, as when verifying a checkpoint. |
| The server released the base | The client moves to a retained checkpoint without objections first, as any returning device does. It compares the documents on this device before it lets go of the old tree. |
| Every replacement of a released base is disputed | The client refuses them and keeps the old tree. |
| The server also removed records this device never saw | It starts from the newest checkpoint, as in C-9.7, and reports the space as disputed if that one is. It compares the documents here too. |
| Log records, keys or objects are missing or damaged on this device | Sync continues on the old tree and other spaces are not affected. The space is listed in `Status::history_incomplete`. The device cannot verify checkpoints and refuses to write any. It tries again after a minute, then at growing intervals of up to 32 minutes, and at once when a key, keyring entry or base is new. Pairing it again with a clean store solves this. |
| The old version of a document does not open any more | The replay goes on. The old bytes are kept as **Before update**. |
| An older build used the same store afterwards | The next start of the new build replays again. |

The replacement of a base is compared even when the rules did not change. The
device that wrote the new checkpoint may have judged an update differently, and
text that only this device still holds then becomes a **Before update** version
too. This compares every document stored on this device, not only recent ones,
and can download snapshots of those that changed. A document that someone erased
from Trash is not kept.

A replay never goes below the base. If an older build already put its verdict
into a checkpoint, that verdict stands for every device that starts from it. A
new device that can still replay the log from the beginning objects to that
checkpoint, and the two keep different results until one of them starts from a
checkpoint of the other.

Earlier objections stay on record, including those of an outdated device to its
own checkpoints. The next checkpoint replaces them. An objection does not say
that an old build caused the difference, because the client cannot know that.

**Before update** versions follow the rules of the private archives below. They
are not uploaded, not counted against offline storage and not removed
automatically. If the new build cannot open the old history at all, the version
is listed and its bytes are kept, but reading it fails. When the client cannot
tell whether text would be lost, it keeps a copy, so a version can turn out to
hold nothing new.

A device that runs out of memory while it checks the checkpoint of another
device has already verified the log. It reports the problem and tries again
later, and edits are sent in the meantime.

## Grants without history

A historical Loro export can contain deleted text, removed list entries and
old map values. Rewrapping it for the new member would reveal those values.
The client therefore restarts the causal history at the signed break anchor.
This is a PoC extension to the file-key rewrap rule. Readers and writers of a
space containing documents need the same transition rule.

- The first verified batch after the anchor triggers the transition before
  its operations run. An ordinary rewrap batch suffices. In a space with
  only documents the grantor enqueues a deletion of an absent reserved
  metadata field on the root, even if all documents are empty. The checkpoint
  writer also checks this boundary so a concurrent request cannot seal the
  old tree under new keys.
- A replica can learn the break before it sees the next log entry. During
  that interval the editor and signer construct the same fresh copy as the
  verifier. The exact old tip maps to the new starting frontier, so an open
  editor can keep typing offline. Other historical frontiers cannot be
  substituted. A device that has the keyring but is still missing log
  records through the anchor must finish that pull before accepting edits.
  A named snapshot requires an earlier log position in the new
  history, so the writer stages a marker first if necessary.
- Every live document, including a promoted root, gets a fresh replica built
  from visible text, formatting, fields and list items. Its new peer ID
  comes from the space, node and break epoch. Verifiers skip any old peer
  ID collision. The break signer's device owns that initial peer. Empty
  content needs no insertions. Ordinary rotations preserve history. The copy
  may pass the update and visible-state limits by up to 64 bytes, because a
  single value that filled an update can need a longer encoding next to other
  content. All valid content can therefore cross a break.
- Previous tag names and snapshot references leave the shared tree.
  A device applying the transition retains old named versions privately
  in table 28, with one local image per tagged document and break. After
  a trash restore the shared document starts empty. A device that saw it
  before the grant can also restore its hidden contents from a private
  **Before sharing** version. Explicitly restoring any private version
  publishes its visible contents to the current members.
- Reusing a version label after the grant is safe. Devices with an older
  private version keep both entries and append a sharing epoch to the
  older name. A newly granted member sees only the post-grant entry.
- Private archives are local to devices that processed the transition.
  They do not sync to a replacement device starting from a later checkpoint.
  Losing that local store can lose those versions. The offline selection
  budget excludes private archives. Each transition scans the node map and
  reconstructs the affected bounded documents, which can be expensive for
  a large namespace.
- Pre-grant drafts and stale named snapshots cannot be signed across the
  boundary. An incompatible edit remains available for export in Sync
  details while checkpoint duties and new writes continue. A pending tag
  alone has no separate editable draft.

## Promoting a document or folder

Promotion creates a separate space and copies only visible contents.
Previous readers applying the signed parent move keep a private mapping
from the new node to its source. A promoted document becomes the child root.
Descendants of a promoted folder keep their IDs. Table 28 stores one local
image for the source's named versions, using epoch zero to distinguish a
promotion from a later history break. The mapping also preserves access to
older local archives.

Resolving these mappings requires a verified parent relationship and the
source epoch key. They never appear in the child's log, metadata or
checkpoints. A recipient granted only the child cannot see the original tags,
even with history enabled. A replacement device bootstrapping past the
parent move may lack this archive.

## Reproduce the checks

```sh
cargo test --locked -p fsync-document
cargo test --locked -p fsync-client document::verification_tests
cargo test --locked -p fsync-e2e --test e2e -- documents:: document_grants:: machines::
```
