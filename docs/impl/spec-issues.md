# Draft 0.3 implementation choices and open issues

Consolidated from the "Spec issues" sections and implementation notes of
`docs/impl/decisions/*.md` and the findings of `docs/impl/benchmarks.md`. "The spec" is
`PROTOCOL.md`; "API" is its API reference. Each item gives the
problem (with the spec text quoted), why it matters, what the implementation did, and
proposed replacement text. Sources are cited in brackets: `crypto S-n` (crypto.md C-29),
`enc #n` (encoding.md E-17), `chunk n` (chunker.md C-18), `PT #n` (prolly-tree.md PT-12),
`srv SI-n` (server.md S-17), `cli SI-n` (client.md C-22), and named implementation notes.

This register covers the original milestone and the current single-node PoC.
The [coverage guide](api-coverage.md) separates successful calls from client
capabilities and deployment limits. The [client decisions](decisions/client.md)
and feature guides describe the PoC extensions. Proposed text below remains
a suggestion for the draft. The test vectors cover individual formats, and
the [integration tests](../../crates/fsync-e2e/tests/e2e/) exercise workflows.
Neither establishes independent interoperability.

---

## 1. Decisions needed from the spec author

These are the points where another implementation needs to make the same
choice or negotiate an alternative. D-21 records a resolved milestone gap.

| # | Decision | Implementation's choice | Alternative | Detail |
| --- | --- | --- | --- | --- |
| D-1 | How an admin other than the inviter checks a self-delivered invite | `K_inv = KDF(I)` KEM-wrapped to every person admin and the owner at signing time; acceptance carries a 32 B MAC under `K_inv` | Asymmetric verification key in the invite entry (no residual risk from removed admins, but `Acceptance.mac` becomes a signature) | 7.4-1 |
| D-2 | Session token lifetime | 1 hour (configurable) | 24 hours (15.1) | 14.2-1 |
| D-3 | Where the suite identifier lives | Leading suite byte on every key, ciphertext, signature and wrap (+1 B each); `suite: u8` added to `Batch` and `KeyringEntry`; structure suite MUST equal every inner suite byte | Suite implied by the space's genesis minimum, no per-structure field | 4.1-1 |
| D-4 | Mount key rotation | New mount key pair in every epoch that ends a removal run and in every history-break epoch; `ParentWrap` carries `mount_public`; `HistoryBridge` gains `parent_wrap` | Keep one mount pair per space (leaks child content to removed parent members) | 4.3-2 |
| D-5 | Server rule for descendants on a parent mount rotation without a propagated change (link removal, plain re-key) | No server rule; clients re-key descendants and check freshness monotonically | Server MUST require an epoch in every mounted descendant later in the same request whose `parent_wrap` names the new key | 7.6-2 |
| D-6 | `space_id` circularity | Genesis entry carries `space_id = 0^16`; ID is the hash of that encoding | Exclude `space_id` from the genesis encoding instead | 6.1-1 |
| D-7 | What the master key derives | A signing pair and a KEM pair; the master blob is a KEM wrap of the primary seed to the master KEM key, so any primary holder re-wraps after rotation | A symmetric wrapping key (then the master key is needed at every primary rotation) | 4.6-2 |
| D-8 | TLS exporter in realtime `PROVE` | Dropped in v1: `Prove = {mac}` over the context and both nonces | Optional exporter (cannot be required, so a downgrade is undetectable) | 12.1-1 |
| D-9 | How readers get a chunk's nonce | Every chunk reference carries the 19 B nonce prefix (+20 B per chunk reference in manifests and Prolly branch pages) | Derive the nonce from `CK` (changes 5.2 step 3) | 5.2-1 |
| D-10 | Anchoring keyring entries | Server rejects a keyring entry whose `(log_seq, log_head)` is not the current head (`head_conflict`); `keyring_len` is the entry count and must equal the number of entries anchored before the batch | Leave anchors unchecked (6.5 step 4 then fails on honest histories) | 6.5-1 |
| D-11 | Checkpoint object and its key | `CheckpointRoot` object under `K_ckpt = KDF(SEK_e)`; pages are nested manifests readable transitively | Key from STK (removed members could read future checkpoints) | 6.7-1 |
| D-12 | Share links | Read-only in v1, never inherited into mounted spaces | Write links (need a chain to verify signatures); inherited links (need a link table keyed per space) | 7.6-1 |
| D-13 | Delete semantics | Tree `deleted` flag follows `tree` ops only; `tombstone` changes version heads only; clients emit both in one batch | Couple tombstones into the reducer | 8.3-1 |
| D-14 | Ops under an epoch the member cannot obtain (granted without history) | Never applied; such a member starts from a checkpoint it can open and never judges checkpoints covering them; a checkpoint is required after every history break | "Fails to decrypt = no effect" (gives that member a different tree) | 4.4-3 |
| D-15 | Who owns a mounted space; how storage state is keyed | Mounted space owner MUST equal the parent's owner; manifest state and refcounts are per owner (no cross-account dedup accounting) | Global manifest state with one owner (cannot be re-registered by a second owner after a cross-account move) | 10.4-3 |
| D-16 | Promotion commit | `POST /v1/keyring` may create S′ (`[genesis, epoch 0, seq-0 checkpoint]`) with S′ batches re-issuing every head; the seq-0 tree carries no heads | Heads inside the seq-0 tree (server sees no reference; content lost when parent versions age out) | 7.5-1 |
| D-17 | Classifying a grant with or without history | By the `member` entry's `wraps` alone (`[]` = without history); direct adds without an invite are allowed | Through the invite only (leaves machines, links and direct adds unclassified) | 4.4-2 |
| D-18 | Average chunk size | Keep the 20-bit rule (measured mean 1.226 MiB) and correct the text | Change the rule to reach a 1 MiB mean | 5.1-2 |
| D-19 | Listing map value | `()` as specified | `(kind, size)`: removes ~100 random reads per listed 100 children, doubles writes of every version op | 7.1-4 |
| D-20 | Edge registration at scale | One manifest per call, ≤ 5,000 edges | Bulk multi-manifest edge call; a checkpoint every 10^4 ops of a 1B-node space registers 1.26M edges | 10.4-1 |
| D-21 | Local views (§9.2) | Implemented. Applications register deterministic definitions locally and may publish encrypted indexes | Specify a portable expression language for definitions across applications | 9.2-1 |
| D-22 | Over-quota deletes | `tombstone`, `objection` and a 256 B `tree` delete paired with a tombstone in the same batch are free; deleting a folder (no tombstone) uses the small-op allowance | Make every `tree` delete free | 11.4-1 |

---

## 2. Spec 16 open questions: status

| Question | Status | Answer |
| --- | --- | --- |
| API reference | Implemented end to end | Server, client and E2E tests implement every call. Gaps, contradictions and additive members are in section 3 (mainly 12, 14 and "API reference"). The API's "Status" items are closed: manifest grant bytes (14.5-1) and CDDL of every `KeyringEntry` body (encoding.md E-6.3). |
| Tree at scale | Answered | See "Tree at scale" below. |
| Chunker details | Answered | Exact hash: two independent random 64×512 Toeplitz hashes (575-bit keys `KDF_72(DK, "fsync chunker hash a/b v1")`), concatenated little-endian into one AES-256 block under `KDF(DK, "fsync chunker aes v1")`; cut iff the low 20 bits of the output (little-endian) are zero; candidate lengths 262,144..4,194,303, forced cut at 4,194,304 (chunker.md C-3 to C-6). Vectors: `testvectors/chunker.json`, `chunk-format.json`, `manifest.json`. Both papers (Alexeev–Percival–Zhang ePrint 2025/532; Truong et al. CCS 2025, ePrint 2025/558) were read in full: the design is an instance of Truong et al.'s proven Chk-PHTE construction (bound `Adv_PRF(AES) + q²·ε/(2λ)`, `ε = 2^-128`, `λ = 2^20`); two 64-bit hashes are necessary, one would not suffice beyond ~2^32 windows. Throughput: chunker 209.5 MB/s, full object writer 174.5 MB/s native (Ryzen 9 9950X, generic build); ~20 MB/s on wasm32 (AES-bound, prototype). Remaining leak to document: 2.2-1. |
| Peer-ID checking | Implemented for the supported Loro profile | Validate the declared single-peer range and device ownership before import, then compare the actual vector in a fresh engine before accepting the result. See 6.8-2. |
| Region and instance moves | Open | Copy, cutover and export/import between deployments are unimplemented. The client honours `wrong_region` (bounded: one redirect per catch-up, https only). |
| Draft pinning | Answered | Signature: RFC 10073 (published from draft-ietf-lamps-pq-composite-sigs-19), `id-MLDSA65-ECDSA-P384-SHA512`. KEM: draft-ietf-lamps-pq-composite-kem-24, `id-MLKEM768-ECDH-P384-SHA3-256` (no CFRG hybrid instance with P-384 exists). ML-KEM-768 / ML-DSA-65 kept. KEM-to-AEAD wrap: `KDF_56(ss, "fsync kem wrap key v1")` → XChaCha20-Poly1305 key and nonce, AD = context, suite, purpose, recipient fingerprint and purpose fields (crypto.md C-12). External vectors from both documents are checked through the production code. |
| Test vectors and encodings | Defined for this profile | Merkle shape follows RFC 6962 with separated domains. Deterministic CBOR uses the RFC 8949 core profile (encoding.md E-2 to E-14). See PT-3.5 for Prolly pages, 6.7-4 for the Loro digest and [testvectors](../../testvectors/) for the formats with checked-in vectors. Document behavior is exercised by [engine tests](../../crates/fsync-document/src/tests.rs) and [client replay tests](../../crates/fsync-e2e/tests/e2e/documents.rs). |
| Passkey recovery | Open | The current implementation supports master-key recovery and approved device enrollment. |

### Tree at scale (benchmarks.md, Ryzen 9 9950X, NVMe, generator PT-11)

- **Page size.** `PARAMS_V1` = {min 1024, target 4096, max 16384}: plaintext mean 3.88 KiB
  (p99 14.2 KiB), ciphertext mean 3.99 KiB; branch fan-out ~27; height 6 at 10M and 100M,
  7 at 1B. 1B-node Drive: 88.5M pages, 337 GiB. 8 KiB pages at 1B save 18.2% of cold
  open-path reads but cost 60% more checkpoint bytes per op; 4 KiB is kept for tree format 1.
- **Page reads per operation.** Spec 7.1's "depth times log of the tree size" holds. Drive,
  10M → 100M → 1B, cold cache: open path 35.6 → 48.3 → 63.7 pages (warm 4.4 → 9.2 → 16.9);
  move 23.3 → 29.8 → 38.4; list 100 children height+1 pages; list 100 children with their
  records 97 → 120 → 139 pages (the most expensive common operation, D-19). Round trips
  equal pages. Clients should keep a 16–64 MiB page LRU.
- **Checkpoint cost.** Drive at 1B, K ops since the last checkpoint: K = 10^4 rewrites 51k
  pages (293 MiB, 30 KiB/op), registers 1.26M edges, seals in 4.6 s, verifies in 2.6 s;
  K = 10^6 rewrites 2.57M pages (13.9 GiB, 14.5 KiB/op, 38.7M edges). Edge registration
  dominates server cost (D-20). Longer cadence for very large spaces halves bytes per op.
- **Write rate of one space.** Server: ~110–160 batches/s for small batches, bound by one
  fsync per batch, not by signature checks (2–9% of a core); ~40 batches/s at 1 MiB
  (110–125k ops/s). A 10^6-batch log costs nothing measurable. Client verification:
  ~2,300 batches/s per core (composite signature ~430 µs). Reducer: 15.9k / 10.8k / 4.7k
  ops/s at 10M / 100M / 1B. Sustained: ~150 batches/s with small batches; with ≥ 256 ops
  per batch ~11–17k ops/s up to 100M nodes and ~5k ops/s at 1B. Bulk imports must batch.
- **Whole tree.** Fully verified download of every page: ~40k pages/s per thread; 39 min
  for 1B Drive nodes on one thread, parallel by subtree.
- **Adversarial keys** (a member holding STK grinds names): one insert at the start of a
  forced 10^6-entry run rewrites 3,268 pages (52 MiB) instead of 10–11. Bounded as designed;
  clients can flag forced-cut runs longer than 64 pages.

---

## 3. Issues by spec section

### 2. Threat model

**2.2-1 Dedup is a confirmation-of-file oracle.** [chunk 14, chunker.md C-1.5]
- Spec 2.2 lists accepted leakage but not this; 5.1 "What still leaks" covers only equal
  lengths.
- Why: a server that can make a victim store chosen files in a space (auto-saved
  attachments) learns, through `have` answers or deduplicated uploads, whether a candidate
  file shares a chunk with content already there; for a small templated document with a
  low-entropy secret, each candidate is one guess.
- Implementation: no change; bounded by per-space DK and DK rotation on removal.
- Proposed (2.2): "**Confirmation of content.** A server that can cause a member to store
  chosen content in a space learns whether that content, or a chunk of it, is already
  stored in that space. Deduplication is per space and DK rotates on removal, which bounds
  this to content of one space under one DK."

### 4.1 Primitives

**4.1-1 Suite identifiers on structures that have no suite field.** (D-3) [crypto S-2, enc #2, srv SI-4]
- Spec: "Every key, signature and stored structure carries a suite identifier." `Batch`
  (6.3) and `KeyringEntry` (7.3) have no suite field; keys and signatures have no defined
  encoding.
- Why: `suite_rejected` ("Structure uses a suite below the space's minimum") cannot be
  applied to batches or keyring entries, and a future suite could not be introduced.
- Implementation: keys, KEM ciphertexts, signatures and wraps start with a suite byte
  (KEM public key 1282 B, KEM ciphertext 1186 B, signing public key 2050 B, signature
  ≤ 3414 B: spec size + 1). `suite: u8` added to `Batch` and
  `KeyringEntry`, signed. A structure's `suite` MUST equal the suite byte of every
  signature, key, ciphertext and wrap inside it. Suite `0x01` = `p384-mlkem768-mldsa65`;
  `0x00` invalid.
- Proposed: add `suite u8` to `Batch` (6.3) and `KeyringEntry` (7.3), covered by `sig`, and
  to 4.1: "Every encoded public key, KEM ciphertext, signature and wrap begins
  with a one-byte suite identifier. A structure's suite MUST equal the suite byte of every
  key, ciphertext, signature and wrap it contains. Suite 1 is byte `0x01`; `0x00` is
  invalid." Update 4.1 sizes to 1282 B KEM public key, 1186 B ciphertext, 2050 B signing
  public key.

**4.1-2 Signature malleability.** [crypto S-3, enc #15]
- Spec: "Composite: ECDSA P-384 + ML-DSA-65". RFC 10073 composites are only EUF-CMA; ECDSA
  `s` and `n - s` both verify.
- Why: signatures are hashed into `account_id`, `space_id`, `prev`, `batch_id` and heads; a
  third party could create a second valid encoding with a different hash.
- Implementation: signers emit low-S; verifiers reject high-S, non-canonical DER, trailing
  bytes and any length other than the profile's (crypto.md C-7.5). Some valid RFC 10073
  signatures are rejected; only protocol signers produce protocol signatures.
- Proposed (4.1): "Signatures MUST be strongly unforgeable as encoded: the ECDSA component
  MUST use low-S and canonical DER, and verifiers MUST reject any other encoding."

**4.1-3 Wrap associated data and private-key format.** [crypto S-17, S-19]
- Spec: "associated data binds space, epoch and recipient". Account-chain wraps (key to
  device, key to primary, key to master) have no space or epoch; the private-key format of
  `wrapped_private` and the mount private key is not given.
- Implementation: AD = context, suite, purpose byte, recipient KEM fingerprint, and
  purpose-specific fields (space/epoch/member/key generation, or account/key/generation/
  device); wrapped private keys are 32 B seeds (FIPS 203/204 and both composite documents
  allow seed-expanded keys).
- Proposed (4.1): "…associated data binds the wrap's purpose, the recipient key and the
  context it is used in (space and epoch, or account, key and generation). Wrapped private
  keys are 32-byte seeds from which the key pair is derived."

### 4.2 Accounts and devices

**4.2-1 Primary-key rotation strands recoverable keys.** [enc #16, cli SI-11, client-18]
- Spec: "Removing a device MUST rotate every account key it held" and "Any non-primary
  account key is either also wrapped to the primary key's public half…". Neither the
  rotation of the primary nor `rotate-key` of a recoverable key says how the
  wrap-to-primary follows.
- Why: after the first device removal the master key no longer recovers recoverable keys.
- Implementation: a primary `rotate-key` carries `rewraps` (each recoverable key re-wrapped
  to the new primary); `rotate-key` of a recoverable key carries a new
  `wrapped_to_primary`.
- Proposed (4.2): "Rotating the primary key MUST re-wrap every recoverable key to the new
  primary key in the same entry. Rotating a recoverable key MUST wrap the new generation to
  the current primary key."

**4.2-2 Who may sign `enroll-device`.** [proto-1 item 1]
- Spec: "Holders of the primary key also add and remove any device" vs API "a holder of
  every granted key".
- Implementation: an existing device signing `enroll-device` must be current, hold the
  primary key and hold every key it grants; the master signing key may grant anything; the
  new device itself only with no grants. Device IDs are never re-enrolled.
- Proposed (4.2 Authority): "An `enroll-device` entry is signed by the master signing key,
  by the new device itself when it grants no existing key, or by a current device that
  holds the primary key and every key it grants."

**4.2-3 Device removal rotation cannot be checked by the server.** [srv SI-28]
- Spec: "Removing a device MUST rotate every account key it held, each by a remaining
  holder." Chain appends are one entry per call.
- Implementation: client duty; server checks only per-entry signer rules.
- Proposed: "…This is a client obligation; the instance cannot enforce it."

**4.2-4 Machine accounts have no chain fields and no creation call.** [enc #17, srv SI-9, SI-22]
- Spec: "An account of kind machine has its own chain, account key and device keys, an owner
  account, and no OIDC identity." `POST /v1/accounts` requires an ID token and a master blob;
  `GET /v1/me` requires issuer, subject and email.
- Implementation: `CreateBody.machine_owner`; `master_public` and `master_kem_public` null
  for machines; `POST /v1/accounts {kind: "machine", entry}` with a Session of a
  primary-key holder of the owner, after the owner's chain registers the machine;
  `Me.kind`, `Me.owner`, empty identity strings for machines.
- Proposed: add the machine form to `POST /v1/accounts` and the two `Me` members; state in
  4.2 that a machine's entry 0 names its owner and carries no master key.

**4.2-5 Enrollment code authenticates nothing.** [cli SI-14]
- Spec 13.3: "adds a device through a short code or QR code exchanged over the edge". The
  server chooses the code.
- Why: a malicious server can show the approving device its own keys under the real code.
- Implementation: both devices also show a fingerprint of the requesting device's keys,
  which the person compares.
- Proposed (4.2): "The approving device MUST show a fingerprint of the requesting device's
  keys, which the new device also shows; the code alone only locates the request."

### 4.3 Space keys

**4.3-1 `K_live` has two purposes.** [crypto S-7]
- Spec: "`K_live` … Encrypting live and presence messages" and 6.6 "a key derived from
  `K_live` and the sender's device ID"; 4 "Every key has exactly one purpose."
- Implementation: `K_live` is a pure KDF root for `K_live_enc` and per-device MAC keys.
- Proposed (table): "`K_live` | `SEK_e` | Root of the live encryption key and per-device
  live MAC keys; never used directly".

**4.3-2 The mount key pair never rotates.** (D-4) [enc #9, #35, #36, #46; cli SI-12, SI-33; srv SI-52, SI-53]
- Spec: "**Mount key pair.** One hybrid KEM key pair per space" and 7.7 rotates only SEK
  and DK.
- Why: a removed parent member keeps the mount private key and reads every later epoch of
  every child (violates 7.7). A member granted without history unwraps the old mount seed
  from the new epoch and with it every earlier `ParentWrap` of every descendant (violates
  4.4). Carrying a descendant's mount key through its break epoch repeats the leak one level
  down.
- Implementation: `EpochBody.mount_public` (new pair, seed in `mount_wrap` under `K_meta`),
  MUST be non-null in every epoch that ends a removal run and in every epoch with a history
  bridge (single-space rule, checked by server and clients). Children's epochs in the same
  request wrap to the new key. `ParentWrap` carries the parent `mount_public` (so a member
  of the child alone can rotate it). `HistoryBridge.parent_wrap` wraps the bridge key to
  the parent mount key of epoch `e-1`, so inherited members cross a descendant's break.
- Proposed (4.3): "**Mount key pair.** A hybrid KEM key pair per space, public half in the
  keyring. A new pair MUST be generated in any epoch that removes a member or link and in
  any epoch that is a history break; otherwise it carries forward. When the mount key
  changes, every mounted descendant MUST get a new epoch wrapped to the new key in the same
  transaction." 7.7 step 2: "…with a new SEK, a new DK and a new mount key pair…".

**4.3-3 Child spaces need a fresh DK.** [chunk 15]
- Spec 7.5 step 1 says "a fresh SEK, STK, DK and mount key pair" for promotion; nothing
  covers other space creation.
- Why: copying a parent's DK gives the child's members the parent's chunker and chunk keys.
- Proposed (4.3 DK): "Random and generated independently for every space, child and
  promoted spaces included."

### 4.4 Epochs and history

**4.4-1 Empty wrap lists.** [enc #34, srv SI-54]
- Spec: epoch body "`SEK_e` wrapped to each member's AKem". In a promoted space every
  genesis member is inherited, so epoch 0 (and some bridges) wrap to nobody.
- Implementation: epoch wraps go only to non-inherited members (inherited members read
  through `parent_wrap`); `wraps` and `HistoryBridge.wraps` may be empty.
- Proposed (7.3 epoch row): "`SEK_e` wrapped to each non-inherited member's AKem (possibly
  none); inherited members read it through the wrap to the parent's mount key". Fixes 15.3
  "per member account, plus one wrap to the parent" likewise [enc #18].

**4.4-2 Grants without history are defined only through invitations.** (D-17) [enc #44, srv SI-40, SI-61]
- Spec 4.4: "The epoch MUST advance … when access is granted without history"; 7.4 ties
  "with or without history" to the invite; 7.9 adds machines "directly, with no
  invitation"; nothing requires an invite behind a person add.
- Implementation: a direct `member` add is without history iff its `wraps` is empty; then
  `first_epoch` is the next epoch and the next entry MUST be a history-break epoch with a
  new mount key. A non-empty `wraps` MUST include the current-epoch SEK. With an invite,
  `wraps = []` iff the invite says without history. Person adds without an invite are
  accepted (admins are trusted to follow 7.4).
- Proposed (7.3 member row): "…key wraps for a member added with history; an add with no
  key wraps is a grant without history and MUST be followed by a history-break epoch."

**4.4-3 Ops a member cannot decrypt for lack of a key.** (D-14) [cli SI-30, PT #7, #24, PT-8.8]
- Spec 6.8: "Every client MUST reach the same accept-or-reject decision for a payload from
  the log alone." A member granted without history lacks earlier SEKs; 4.4 rewraps carry
  file keys only, not names or structure.
- Why: treating those ops as no-ops builds a different tree, and that member would object
  to honest checkpoints. Without a post-break checkpoint the member cannot see the tree.
- Implementation: an AEAD failure with the key held is a deterministic no-effect; an op in
  an epoch the member cannot obtain is never applied. Such a member starts from the newest
  checkpoint it can open and never verifies or objects to checkpoints covering ops it
  cannot decrypt. The granting client MUST write a checkpoint in the new epoch right after
  the break.
- Proposed (4.4): "After a history break the granting client MUST also append a checkpoint
  in the new epoch. A member that cannot obtain an op's epoch key does not apply the op; it
  starts from the newest checkpoint it can decrypt and does not verify or object to
  checkpoints covering such ops. An op that fails to decrypt under a key the member holds
  has no effect."

**4.4-4 Rewrap at scale.** [PT #15, benchmarks M4]
- Spec: "append `rewrap` ops that wrap the file key of every live node's head versions under
  the new epoch, one small op per node".
- Why: 10^9 ops at 1B nodes: ~5 days of log at 16-op batches, ~2.5 h at 1 MiB batches;
  followers fold them at ~4.7k ops/s (~2.5 days).
- Implementation: as specified.
- Proposed: add "Large spaces SHOULD be divided (7.1 Throughput) before granting access
  without history; the rewrap cost is one op per live node."

**4.4-5 What “without history” means outside file versions.** [client-25]
- The draft specifies live file-key rewraps. A complete CRDT export can also
  contain deleted text. A plaintext application journal in the new checkpoint
  would expose earlier transactions even if the old log were inaccessible.
- In this PoC, the first batch after the signed anchor restarts live documents
  from visible content and removes named history from the shared tree. Previous
  versions can survive in a [device-local archive](document-checkpoints.md).
  [Application events](streams.md) retain encrypted envelopes under the earlier
  keys. Members who hold a history bridge can still recover those events on
  another device. Current immutable blobs are reissued like live file heads.
  A new member can read their labels and contents. Application snapshots,
  including current SQL rows and schema listings, require explicit publication.
- Proposed wording should distinguish current objects from historical events,
  define the change of document history and specify the anchor and epoch a
  guarded application write must match. Revocation cannot erase prior downloads.

### 4.5 Domain separation

**4.5-1 Missing context strings.** [crypto S-6, S-11, S-18, enc #3, #19, #24]
- Spec: "Every KDF, MAC, identifier hash and signature input MUST begin with a fixed context
  string". Violated or unspecified in: 6.4 `BLAKE3(batch)`; API request MAC "the BLAKE3 hash
  of the body"; signatures of `ChainEntry`, `Acceptance` and manifest grants.
- Implementation: `batch_id = H("fsync batch id v1" ‖ cbor(batch))` (full batch,
  `ops` and `sig` included); request body hash kept as plain `BLAKE3(body)` (an input to a
  MAC that has its own context); `fsync chain v1`, `fsync invite acceptance v1` and
  `fsync manifest grant v1` signature contexts. Full registry: crypto.md C-3.
- Proposed (4.5): "…The only unprefixed hash is the request body hash, which is an input to
  the request MAC." Replace 6.4 step 4 as in 6.4-1.

### 4.6 Master key and recovery

**4.6-1 FSMK1 bit count, checksum context and example.** [crypto S-13]
- Spec: "32 random bytes followed by a 5-byte BLAKE3 checksum … 15 groups of four
  characters". 37 B = 296 bits; 60 symbols = 300 bits. The checksum context is not given.
  The example string's last symbol sets the pad bits and its checksum is arbitrary.
- Implementation: 4 trailing zero bits, MUST be zero on decode; checksum
  `H("fsync master key checksum v1" ‖ key)[0..5]`.
- Proposed: "…The 296 bits are followed by 4 zero bits that decoders MUST check. The checksum
  is the first 5 bytes of `BLAKE3("fsync master key checksum v1" ‖ key)`." Replace the
  example with a valid key from `testvectors/crypto-master.json`.

**4.6-2 The master blob cannot follow a primary rotation.** (D-7) [crypto S-12, enc #30, cli SI-10]
- Spec: "**What it derives.** A wrapping key that encrypts the primary account key's private
  half". 4.2 requires a primary rotation on every device removal; devices do not keep the
  master key; 4.6 makes replacing it the person's choice.
- Implementation: the master key derives a KEM pair
  (`KDF(M, "fsync master kem seed v1")`); `master_kem_public` is in the chain's create
  and `master-key` bodies; the blob is `format ‖ suite ‖ account_id ‖ key_id ‖ generation ‖
  kem_wrap(master_kem_public, primary_seed)`, with those header fields in clear (recovery
  needs them before a session) and bound through the wrap AD. Any primary holder re-wraps.
- Proposed (4.6): "**What it derives.** A signing key pair and a KEM key pair, whose public
  halves are recorded in the account chain. The instance stores, as an opaque blob, the
  primary key's private half wrapped to the master KEM key; any primary-key holder MUST
  replace the blob when the primary key rotates."

**4.6-3 Recovery cannot read its own chain before a session.** [crypto S-12, srv SI-47, cli SI-13]
- Spec: "The device downloads the blob, unlocks the primary key, and enrolls itself with a
  chain entry". Enrolling needs the chain head; `GET /v1/accounts/{id}/chain` is
  Session-only; `POST /v1/recovery/master-blob`, `EnrollmentCreateResponse` and `Enrollment`
  do not return `account_id`.
- Implementation: additive `account_id` in those responses and in the `invalid_request`
  Problem of `POST /v1/accounts` for an already bound identity; `GET .../chain` also accepts
  an ID token for the identity's own account.
- Proposed (API): add those members and "Who may call: Session, or an ID token bound to this
  account" on `GET /v1/accounts/{id}/chain`.

### 5.1 Keyed content-defined chunking

**5.1-1 Cut rule not bit-exact.** [chunk 3, 6]
- Spec: "cuts where the low 20 bits of the result are zero"; "No cut is tested in the first
  256 KiB … a cut is forced at 4 MiB"; "two independently keyed 64-bit Toeplitz hashes".
- Why: implementations must produce identical boundaries for dedup across clients.
- Implementation: chunker.md C-3 to C-6 (see section 2, "Chunker details"). A random-key
  Toeplitz hash does not roll in O(1) by shifting the key; the exact rolling form keeps a
  576-bit state.
- Proposed: replace the boundary rule with the C-4.1/C-5/C-6 definitions: window = the 64
  bytes ending at the candidate cut; `B = u64_le(h_a) ‖ u64_le(h_b)`; cut iff
  `u32_le(AES(K_aes, B)[0..4]) & 0xFFFFF = 0`; candidate lengths 262,144 to 4,194,303;
  forced cut at 4,194,304.

**5.1-2 The mean is not "near 1 MiB".** (D-18) [chunk 4]
- Spec: "for an average near 1 MiB"; 15.1 "256 KiB / 1 MiB / 4 MiB".
- Implementation: rule kept; mean = 256 KiB + 2^20·(1 − e^-3.75) ≈ 1.226 MiB (simulated
  1.225 MiB); 2.35% forced cuts.
- Proposed: "…for an average of about 1.2 MiB." 15.1: "256 KiB / ~1.2 MiB (mean) / 4 MiB".

**5.1-3 Cost claim.** [chunk 5]
- Spec: "One AES call per byte, roughly half the throughput of FastCDC".
- Implementation: only positions past 256 KiB are evaluated (~0.8 AES calls per byte); the
  Toeplitz pair costs about as much as AES-NI. Measured 160–210 MB/s native, ~20 MB/s wasm.
- Proposed: "**Cost.** About 0.8 AES calls and two 64-bit Toeplitz evaluations per byte:
  roughly 200 MB/s per core natively and 20 MB/s in WebAssembly; web clients SHOULD chunk
  off the UI thread."

### 5.2 Chunk format

**5.2-1 Readers cannot recover the chunk nonce.** (D-9) [chunk 1, PT #6]
- Spec: nonce "`h[0..19] ‖ u32 segment index ‖ last flag`"; 5.3 body per chunk:
  "`chunk_id`, `CK` and data length". `h` needs DK, which readers of another space lack.
- Implementation: every chunk reference carries the 19-byte prefix (`chunk_ref = [id, ck,
  nonce, len]`; `PageRef = [id, ck, nonce]`).
- Proposed (5.3 Body): "…per chunk: `chunk_id`, `CK`, `h[0..19]` and data length."

**5.2-2 STREAM nonce encoding and associated data.** [crypto S-9, chunk 7]
- Spec: "`h[0..19] ‖ u32 segment index ‖ last flag`"; byte order, flag values and AD
  unspecified.
- Implementation: `u32_be(i)`, flag `0x00`/`0x01` (last); AD = the 2-byte header
  (`version ‖ suite`), so ranged reads authenticate it.
- Proposed: "…`h[0..19] ‖ u32_be(i) ‖ f`, with `f = 0x01` for the last segment and `0x00`
  otherwise; the associated data of every segment is `version ‖ suite`."

**5.2-3 Padmé undefined for small L.** [crypto S-14, chunk 8]
- Spec formula uses `log2(E)`, undefined for `L ≤ 2`.
- Implementation: `Padme(L) = L` for `L ≤ 2` (never reached by frames, `L ≥ 4`).
- Proposed: add "`Padme(L) = L` for `L ≤ 2`."

### 5.3 Manifest

**5.3-1 Manifest encryption underspecified.** [crypto S-15, chunk 2]
- Spec: "encrypted under a key derived from FK, using the STREAM construction". No nonce;
  root and sub-manifests share FK.
- Implementation: root: `RK = KDF(FK, "fsync manifest key v1")`, nonce prefix `0^19`,
  and FKs MUST NOT be reused across different bodies; sub-manifests: synthetic IV,
  `hs = MAC(FK, "fsync manifest sub v1" ‖ body)`, `SK = KDF(FK, "fsync manifest
  sub key v1" ‖ hs)`, nonce prefix `hs[0..19]` (chunker.md C-12).
- Proposed: state these derivations and "A fresh FK MUST be generated for every root
  manifest."

**5.3-2 Edge list content underspecified.** [chunk 9, cli SI-22]
- Spec: "The ordered chunk IDs of every data chunk and sub-manifest". Order, duplicates,
  flattening of sub-manifests' chunks, inclusion of the manifest itself, inline objects and
  the hash input encoding are open.
- Implementation: flattened list in reading order, duplicates removed (first occurrence
  kept), sub-manifest IDs included, root excluded, empty for inline objects; hash input is
  the raw concatenation of 32-byte IDs (chunker.md C-14).
- Proposed: "**Edge list.** Every data chunk ID and sub-manifest ID reachable from the root,
  each once, in order of first occurrence; empty for inline objects; the root manifest's
  own ID is not included. `edges_hash = BLAKE3("fsync edges v1" ‖ id_1 ‖ … ‖ id_n)`."

**5.3-3 Size limits.** [chunk 11, 16, srv SI-51]
- Spec: "A manifest is at most 4 MiB." Body or container? No limit on the number of edges,
  yet the server must bound it.
- Implementation: 4 MiB is the container (≤ 40,000 refs per manifest); at most 16,777,216
  edges per object, checked by writers and the server; the manifest size is checked when its
  edge list is finalized, not at upload.
- Proposed: "A manifest's stored container is at most 4 MiB. An object has at most
  `max_edges` (16,777,216) edges." Add `max_edges` to discovery `limits`.

**5.3-4 Media type in two places.** [chunk 10]
- Spec: manifest "media type" and version op `ct` "media type".
- Implementation: both kept; the version op's is authoritative for display.
- Proposed: "…the version op's media type is authoritative; the manifest's describes the
  content."

### 6.1 Space

**6.1-1 `space_id` is circular.** (D-6) [enc #1, cli SI-3]
- Spec: "`space_id` is the first 16 B of `BLAKE3("fsync space id v1" ‖ genesis keyring
  entry)`" while `KeyringEntry` contains `space_id`.
- Implementation: the genesis entry carries `space_id = 0^16`, as `ChainEntry.account_id`
  in entry 0; later entries carry the real ID; entry 1's `prev` and signature bind it.
- Proposed: "…of the genesis entry encoded with `space_id` set to 16 zero bytes. Every later
  entry carries the real `space_id`."

**6.1-2 Genesis lacks the members it is said to bind.** [enc #10]
- Spec: "binds the ID to the owner and first admins"; 7.3 genesis body lists only "owner
  account". In promotion the signer is a parent admin who need not be the owner, and the
  owner's account key (4.2 "every membership names the account key") is missing.
- Implementation: `GenesisBody.members` lists the initial members with key ID, generation
  and chain length, exactly one `owner`; for promotion, the copied parent members as
  inherited.
- Proposed (7.3 genesis row): "Namespace, initial members (exactly one owner; each with its
  account key, generation and chain length), minimum suite, mount public key, parent space
  if mounted".

### 6.2 Op envelope

**6.2-1 Padding scheme.** [crypto S-16, enc #20]
- Spec: "Op ciphertext MUST be padded to a multiple of 256 B."
- Implementation: zero padding after the self-delimiting CBOR header and body, so that
  ciphertext including the tag is a multiple of 256 (encoding.md E-9.4).
- Proposed: "The plaintext is the payload header and body followed by zero bytes, so that
  the ciphertext including its tag is a multiple of 256 B."

**6.2-2 Associated data.** [enc #25]
- Spec: "AD = "fsync op v1" ‖ space_id ‖ every field above".
- Implementation: `cbor(envelope without ct)`, `nonce` included.
- Proposed: "AD = "fsync op v1" ‖ space_id ‖ the deterministic CBOR encoding of the
  envelope without `ct`".

### 6.3 Batch

**6.3-1 `keyring_len` length vs index.** [enc #4, srv SI-5, cli SI-4]
- Spec: 6.3 "keyring length the signer had verified"; 6.4 "`keyring_len` equals the
  keyring's current length"; 6.5 "writer or admin at keyring entry `keyring_len`" (one past
  the last entry); API `SpaceSummary.keyring_n` "newest keyring index", Problem `keyring_n`
  "the current keyring length".
- Implementation: `keyring_len` = number of entries; roles are evaluated in the state after
  entries `0..keyring_len-1`; `keyring_n` is an index everywhere except the Problem member,
  which is a length as documented.
- Proposed: 6.5 step 3: "…writer or admin in the keyring state after its first
  `keyring_len` entries." Rename Problem `keyring_n` to `keyring_len`.

**6.3-2 Empty log and empty batch.** [enc #5, #22, cli SI-6]
- Spec gives no first `seq`, `head_0`, first `device_seq`, or `seen_seq` before any batch,
  and does not say whether a batch may have no ops.
- Implementation: first `seq` = 1, `HEAD_0` = 32 zero bytes, first `device_seq` = 1,
  `seen_seq = 0` with `seen_head = HEAD_0`; `ops` MUST be non-empty.
- Proposed (6.3/6.4): "A batch has at least one op. Before the first batch, `seq = 0` and the
  head is 32 zero bytes; the first batch gets `seq = 1`; a device's first `device_seq` in a
  space is 1."

### 6.4 Server commit rules

**6.4-1 Head formula.** [crypto S-6, enc #3]
- Spec: "`head_seq = BLAKE3("fsync log head v1" ‖ head_{seq-1} ‖ BLAKE3(batch))`".
- Proposed: "`batch_id = BLAKE3("fsync batch id v1" ‖ batch)` over the full encoded
  batch, `ops` and `sig` included; `head_seq = BLAKE3("fsync log head v1" ‖ head_{seq-1}
  ‖ batch_id)`."

**6.4-2 Idempotent append vs `bad_device_seq`.** [srv SI-16, cli SI-25, e2e-8]
- Spec 6.4 step 3: "Check that `device_seq` is the device's previous value plus one." API:
  "Appending a batch … [is] idempotent by content".
- Why: a resend after a lost ACK gets `bad_device_seq`.
- Implementation: before any other check, a byte-identical batch already committed at that
  `(device, device_seq)` returns its original `{seq, head}`. Clients decide from the log's
  bytes, not from the error, whether their batch committed.
- Proposed: insert step 0: "If a byte-identical batch is already committed, return its
  `ACK {seq, head}`."

**6.4-3 Commit checks beyond 6.4.** [srv SI-30, SI-42, SI-49, server-spaces-2, cli SI-31]
- Spec lists five steps; clients (6.5) and 4.4 require more, and a server that does not run
  the same checks lets one buggy or hostile writer wedge the space for every client.
- Implementation: the server also checks every op's epoch is the newest epoch at
  `keyring_len` ("New writes MUST use the newest epoch"), `seen_seq ≤ seq`, `seen_head`
  against a head-only index kept through truncation, that `account_id` equals the session's
  account, and runs every L1/L2 structural rule clients treat as tampering. `stale_keyring`
  is checked before op epochs.
- Proposed: add steps: "Check that every op uses the newest epoch at `keyring_len`, that
  `seen_seq` does not exceed the current `seq` and `seen_head` equals the head at
  `seen_seq`, and that the batch is well formed under every rule clients check in 6.5. The
  batch's account MUST be the session's account."

### 6.5 Client verification

**6.5-1 Step 4 is off by one and not checkable.** (D-10) [cli SI-5, enc #4, srv SI-46, proto-1 item 10]
- Spec: "Check that `keyring_len` is at least the index of every keyring entry anchored at a
  log position before this batch". `keyring_len = n` excludes entry `n`; and an admin who
  verified seq 100 may append after batch 101 committed, so an honest history fails.
- Implementation: the server rejects a keyring entry whose `(log_seq, log_head)` is not the
  current head (`head_conflict`); the client checks entry `keyring_len-1` is anchored before
  the batch and entry `keyring_len`, if known, is not.
- Proposed (7.3): "The server MUST reject a keyring entry whose `(log_seq, log_head)` is not
  the log's current position (`head_conflict`)." Step 4: "Check that `keyring_len` equals the
  number of keyring entries whose `log_seq` is below this batch's `seq`."

**6.5-2 Minimum chain length.** [enc #33, cli SI-23, e2e-5]
- Spec: "the device … was not removed before the account's minimum chain length recorded in
  the keyring". Which entries count, and at which keyring position, is undefined.
- Implementation: `L(A, k)` = the `chain_len` of the newest entry among the first
  `k = keyring_len` that records one for account `A` (genesis member record, `member` add or
  change, `account-key` entry); a device removed at chain index `r` is valid iff `r ≥ L`.
- Proposed: "…was not removed at a chain index below `L`, the chain length recorded for the
  account by the newest of the batch's first `keyring_len` keyring entries that records one."

**6.5-3 Checks after bootstrapping from a checkpoint.** [cli SI-7]
- Spec steps 5 and 6 need history a client loading a checkpoint lacks.
- Implementation: step 5 accepts the first batch of a device not seen since the checkpoint;
  step 6 is skipped for `seen_seq` before the checkpoint. Both rest on the checkpoint
  signer's trust.
- Proposed: add "A client that started from a checkpoint applies steps 5 and 6 only to
  positions after it."

**6.5-4 Keyring `log_head` is never checked.** [cli SI-24]
- Spec 7.3 entries carry `log_head` but no client rule uses it.
- Implementation: clients compare it with their own head at `log_seq`, which detects a
  server showing the keyring of one fork with the log of another.
- Proposed (7.3): "Clients MUST check that an entry's `log_head` equals their head at
  `log_seq`."

### 6.6 Live path

**6.6-1 `Live` has no epoch, nonce or matching key.** [crypto S-8, enc #6, #29]
- Spec API `Live` has no epoch or nonce; 6.6 "discard them when the durable batch containing
  them commits" with no way to match.
- Implementation: `epoch: u32` added (MAC-covered, in the AEAD AD); random nonce prepended to
  `ct`; `LiveOps.until_device_seq` names the durable batch.
- Proposed: add `epoch` to `Live`; "ct = nonce ‖ AEAD(...)"; live ops carry the `device_seq`
  of the durable batch that will contain them.

**6.6-2 Live replay and silencing.** [crypto-2 item 5]
- Spec: "carry ops, a counter and a BLAKE3 MAC". No receiver rule; any member can MAC under
  any device ID (accepted limit).
- The SDK requires a strictly greater, nonzero counter for the space and
  device and persists that value across reconnects. It checks current membership
  and the device chain before recording the counter. Live contents remain in
  memory only. Signed commits retire corresponding provisional operations.
- The [single-node relay](../../crates/fsync-server/src/http/realtime.rs)
  rejects device IDs that differ from the authenticated session. A dishonest
  relay working with a member could still deliver a forged provisional
  message and suppress future updates from that device. The crypto helper
  exposes reset operations. The SDK retains its high-water mark across
  commits and epochs. Signed log delivery is independent.
- Proposed wording should define the replay window and an authenticated reset
  signal. See [Live updates](live.md) for expiry and role checks.

### 6.7 Checkpoints and truncation

**6.7-1 No key for the checkpoint root; pages not readable through the storage API.** (D-11) [PT #3, #5, #21, cli SI-9, srv SI-12]
- Spec: "a `checkpoint` keyring entry carrying `(seq, head, root manifest_id, state_hash)`";
  10.3 reads require "a retained op referencing the manifest" and "an edge to each chunk".
  No key decrypts the root; pages are referenced by no op; a key from STK would let removed
  members read future checkpoints. 7.3 says "snapshot `manifest_id`", the API "root of the
  space's tree".
- Implementation: `CheckpointRoot` object under `K_ckpt = KDF(SEK_e, "fsync checkpoint
  key v1")` of the newest epoch before the entry. Each branch page is a manifest whose edges
  are its children; the checkpoint entry makes the `CheckpointRoot` live; a chunk is
  readable through a path of edges from a referenced manifest (`via` member of
  `ReadRequest`); GC cascades through nested manifests.
- Proposed (6.7): "**Content.** A checkpoint root object, encrypted under `K_ckpt` derived
  from the SEK of the entry's epoch, naming the root page and node count. Every tree page
  with children is a manifest whose edge list is its children. The checkpoint entry makes
  its root live." Add `K_ckpt` to the 4.3 table and to 10.3 step 2: "…or a manifest reachable
  by edges from such a manifest or from a retained checkpoint."

**6.7-2 Checkpoint entry lacks `edges_hash`.** [enc #11]
- Spec 10.4 step 2 checks every manifest made live against `edges_hash`.
- Proposed (7.3 checkpoint row): "`seq`, `head`, `manifest_id`, `edges_hash`, `state_hash`".

**6.7-3 Document snapshots vs checkpoint position.** [PT #8, enc #40]
- Spec: "Each node record points at the snapshot of any document it holds". A snapshot
  written for seq S lands in the log after S.
- Implementation: `snapshot` ops carry `at_seq` and the document state hash and apply only if
  they cover every payload so far; a checkpointer MUST NOT sign while a document is not
  truncation-safe.
- Proposed: "A snapshot op names the log position and state hash it reflects. A checkpoint
  MUST NOT be signed while any document changed since its last snapshot."

**6.7-4 Document state hash needs an engine.** [PT #18]
- Spec: "a document's entry in the tree is the BLAKE3 hash of the deterministic CBOR encoding
  of its visible state and version vector".
- The [Loro profile](documents.md#merge-and-verification) hashes deterministic
  CBOR under `fsync doc state v1`. Four arrays encode normalized styled
  runs, sorted string fields, ordered list items and the peer-sorted triples
  of peer ID, exclusive end counter and owning device. Including device IDs
  binds the ownership check used by subsequent edits. This supersedes the
  original opaque digest for supported Loro documents.
- Proposed wording should fix the visible-state encoding and ownership mapping
  for each engine. The incompatible milestone placeholder never described an
  interoperable document snapshot.

**6.7-5 Truncation positions.** [srv SI-25, e2e-7]
- Spec 6.7: "The server records the highest `seq` each member device has presented"; the API
  Realtime page: "The position in `SUBSCRIBE` is what the truncation floor records".
- Implementation: maximum of `SUBSCRIBE` positions, `GET .../log` `after` values and
  committed `seen_seq`, per device of a current member; link positions never count. A
  stale device holds the log for 90 days.
- Proposed: "…presented in a subscription, a log read or a committed batch's `seen_seq`."

**6.7-6 Checkpoint cost at scale.** [PT #22, benchmarks M3]
- Spec: "Incremental verification … at a cost proportional to the changes". True, but random
  `node_id`s spread changes over the node map: 10^4 ops at 1B nodes rewrite 51k pages
  (293 MiB) and 1.26M edges.
- Proposed (Cadence): "…Spaces above about 10^8 nodes SHOULD checkpoint less often (bytes
  per op halve from 10^4 to 10^6 ops)."

### 6.8 Payloads and the document engine

**6.8-1 Newer engine versions as a denial of service.** [PT #20]
- Spec: "A client below it MUST refuse to open the space". If clients also stopped on any
  payload newer than they support, one writer could halt a space.
- Implementation: a payload with `engine_version` above the space's `policy` minimum has no
  effect for everyone and is interpreted with its own version's semantics otherwise.
- Proposed: "A payload whose engine version exceeds the space's minimum engine version has no
  effect."

**6.8-2 What a Loro update establishes before import.** [client-25]
- §6.8 requires a peer and counter check before importing changes. The
  [reference engine](../../crates/fsync-document/src/lib.rs) accepts one
  advancing peer per update. It checks the import metadata, including owner,
  contiguous start and expected exclusive end, before importing into a fresh
  Loro document. A device with a stale counter allocates a fresh random peer.
- Metadata alone cannot attest to the resulting state. The client also checks
  that no pending dependencies remain, the imported and materialized vectors
  match the expected result and only supported containers and values appear.
  An invalid candidate is discarded as a whole. Storage and fetch failures
  stop verification for retry.
- The PoC uses bounded engines in process. It does not provide an independent
  crash sandbox. Specify the single-peer restriction, canonical limits and
  validation of the resulting vector for compatible clients.

### 7.1 Tree

**7.1-1 State hash and DK.** [PT #4]
- Spec: "The root hash, computed over page plaintext". Branch pages hold child chunk IDs and
  CKs, which depend on DK and the sealing epoch.
- Implementation: the hash covers only the logical page body (keys, values, child hashes).
- Proposed: "…computed over each page's entries and its children's hashes, not over chunk
  IDs or keys…".

**7.1-2 Reducer details left open.** [PT #10, #11, #12, #17, #19]
- Spec: rules for names, unknown nodes or parents, `create` on an existing ID, the `node_tag`
  of tree ops, and record size are absent; 8.2 "Clients MUST keep all heads".
- Implementation: names bytewise, no normalization (clients write NFC), no NUL or `/`, not
  `.`/`..`, ≤ 1024 B; ops on unknown nodes or parents, `create` of an existing ID, tag
  mismatches and moves of ROOT have no effect; `node_tag` names the node acted on; a record
  is ≤ 64 KiB and an op that would exceed it has no effect.
- Proposed: add these rules to 7.1 Rules; note that cross-space moves (7.8) MUST use a fresh
  `node_id` in the destination.

**7.1-3 Page structure leaks more than sizes.** [PT #16]
- Spec: "Pages are encrypted chunks; the server sees only their sizes."
- Implementation: accepted; the server also sees the page edge graph (fan-out, height,
  which pages a checkpoint replaced). Boundaries are keyed and keys are random, so folder
  structure is not revealed.
- Proposed: "…the server sees their sizes and how pages reference one another, not names or
  folder structure."

**7.1-4 Listing value `()`.** (D-19) [PT #13, benchmarks M2]
- Spec: "`(parent, name, node_id) → ()` for listing a folder".
- Why: listing with kinds or sizes reads one random record per child: 100 children cost
  97 → 139 cold page reads (10M → 1B), the most expensive common operation.
- Implementation: as specified.
- Proposed: keep, or carry `(kind, size)` in the listing value at the price of a second
  write per version op.

**7.1-5 No purge.** [PT #9]
- Deleted nodes remain in the tree, keeping ancestor walks well defined.
  A future `purge` operation needs a subtree rule. Add this to §16.

### 7.3 Keyring

**7.3-1 Account-key references unchecked.** [enc #43, srv SI-59]
- Spec member records name a key ID, generation and chain length with no check against the
  subject's chain; clients treat an unreachable `chain_len` as tampering, so a hostile admin
  could wedge the space.
- Implementation: the named generation MUST exist in the chain prefix of length
  `chain_len`, `chain_len` MUST not exceed the chain, and wraps use the chain's public key;
  enforced by server and clients.
- Proposed: "The server MUST check that every account key reference names a generation
  present in that account's chain at the stated length."

**7.3-2 Owner and inherited members.** [srv SI-31]
- Spec 7.2 "Owner … cannot be removed"; 7.5 inherited admins "cannot be removed there".
- Implementation: removing or changing the owner, and direct removal or change of an
  inherited record, are rejected; `member` changes cannot grant or take `owner`.
- Proposed (7.3): state those as server MUSTs.

**7.3-3 Kind encodings differ.** [enc #13]
- API `ChainEntry.kind` is text; spec `KeyringEntry.kind` and `OpEnvelope.kind` are `u8`.
  Kept as specified. Proposed: note it, or make all three the same type.

### 7.4 Invitations

**7.4-1 Invite secret verification.** (D-1) [crypto S-10, enc #12, cli SI-15]
- Spec 7.3: "optional verification key"; 7.4: "commit to it in the `invite` entry; the
  acceptance then carries a MAC under that secret, which the admin device checks"; API
  `Acceptance.mac: bstr .size 32`.
- Why: a hash commitment lets only a device that knows the secret check a MAC; step 4 runs
  on "an admin device", possibly after the inviter left; a plaintext key lets the server
  forge; a key every member can read lets a reader colluding with the server add a
  substituted account.
- Implementation: `K_inv = KDF(I, "fsync invite mac key v1")` KEM-wrapped to every person
  admin and the owner (direct or inherited) at signing time; an admin device completes only
  if it can unwrap `K_inv` and the MAC verifies. Admins added later cannot complete it
  (cancel and re-invite). Residual risk: an admin removed while the invite is pending still
  knows `K_inv`; it SHOULD be cancelled and reissued.
- Proposed (7.4 Trust): "…commit to it in the `invite` entry by wrapping a MAC key derived
  from it to every admin and the owner; the acceptance carries a MAC under that key, which
  an admin device checks in step 4 and MUST check if it can unwrap the key." 7.3 invite
  row: "…MAC key wrapped to the admins (7.4)" instead of "optional verification key".

**7.4-2 Acceptance details.** [enc #27, srv SI-29]
- Spec: acceptance names "their account ID and the account key", no generation; invite IDs
  are looked up without a space (`GET /v1/invites/{id}`); the cancel entry has no shape.
- Implementation: the admin uses the generation current at the chain length it verified;
  invite IDs are unique instance-wide; cancel is `InviteCancel {invite_id}`.
- Proposed: state the generation rule and instance-wide uniqueness.

### 7.5 Promotion and mounts

**7.5-1 The promotion transaction has no API.** (D-16) [cli SI-21, srv SI-6, SI-10, SI-32, SI-50, SI-57, PT #23, enc #31, #32]
- Spec step 3: "create S′ with its genesis, epoch and checkpoint entries, make its edges live,
  and append to the parent a batch". `POST /v1/spaces` takes only genesis and epoch 0,
  `POST /v1/keyring` appends to existing spaces; step 2 registers edges for an S′ that does
  not exist yet; a checkpoint at seq 0 has no log; nothing says who owns S′; the `mount` op
  lacks the new node's place; folders have no heads for `moved`.
- Why: a seq-0 checkpoint alone gives S′ no server-visible reference to the content, which
  is then unreadable and eventually collected.
- Implementation: `POST /v1/keyring` may create S′: entries `[genesis, epoch 0, seq-0
  checkpoint]`, then S′ batches re-issuing every head (`keyring_len = 3`, `seen = (0,
  HEAD_0)`), then the parent's `mount`/`moved`/`delete` batches. Entries commit before
  batches. Edges are registered through the parent's paths. S′'s owner MUST equal the
  parent's owner. `MountBody` carries `name`, `parent` and a fresh `node_id`; `moved`
  parents may be empty. Limits: ≤ 4096 entries, ≤ 256 batches, ≤ 32 MiB encoded.
- Proposed: rewrite step 3: "…create S′ with its genesis, epoch 0 and a checkpoint at seq 0
  holding X's subtree without version heads, append S′ batches re-issuing every head, and
  append to the parent…"; add to the API that `KeyringAppend` may start with a genesis entry
  of a new mounted space, that its entries commit before its batches, and its limits.

**7.5-2 Genesis membership and parent mount key checks are not deterministic for clients.** [enc #38, #45, #47, cli SI-32, SI-36, srv SI-56, SI-60]
- Spec step 1: "the parent's members copied as inherited"; "A member of S′ alone can rotate
  S′". A later verifier cannot know which prefix of the parent keyring was current, and a
  member of S′ alone cannot read the parent's mount key.
- Implementation: `ParentWrap.mount_public` carries the key. The server checks the genesis
  copy exactly. Clients that read the parent check that the copy matches some prefix of the
  parent's verified keyring, and that each `ParentWrap.mount_public` is a genuine parent
  mount key not older than the previous one.
- Proposed: "The server MUST check that the genesis members equal the parent's current
  person and machine members. Each wrap to the parent names the parent's mount public key;
  clients that hold the parent's keyring check that it is one of the parent's mount keys and
  never older than the previous one."

**7.5-3 A document can be the promoted root.** [PT-8.7, client-17]
- The all-zero root node is also the conventional space-wide snapshot ID.
  The client uses a present `doc_id` equal to `SnapshotBody.node_id`, including
  zero, for a document snapshot. A space-wide snapshot uses null `doc_id`,
  zero node ID and zero node tag. See encoding.md E-9.3.
- A promoted document gets a new history built from visible contents.
  Tag descriptors stay out of the child. Add this distinction to the
  promotion and snapshot formats.

**7.5-4 Overlapping direct grants.** [server-spaces-3, client-27]
- Spec 7.4 step 5: "The same change, marked inherited, is applied to every space mounted
  beneath this one". It does not cover a member who also has a direct grant in between.
  Applied literally, removing the higher grant also ends access that the lower one gives.
- Implementation: inherited access follows the nearest direct grant above the space.
- A service's lower grant that **expires** falls back to the higher one. One request
  removes the direct record, rotates and adds an inherited copy of the higher grant. The
  server accepts that add only as an exact copy, next to the removal.
- Open: whether **removing** the lower grant should fall back too. Today the member keeps
  only the higher space, so an explicit removal is final.
- Proposed (7.4 step 5): "…to every space mounted beneath this one, except beneath a space
  where the member has another direct grant. When that grant expires, an admin device
  SHOULD replace it with an inherited copy of the nearest direct grant above that is still
  valid."

**7.5-5 Admins of a parent with less access in a mounted space.** [client-28]
- Spec 7.5: "The parent's admins are inherited admins of S′ and cannot be removed there". A
  direct grant in S′ below admin (7.5-4) breaks this, and that person can then sign no
  change of the parent that also has to reach S′.
- Implementation: clients refuse to make someone an admin of the parent until they are one
  in every mounted space they know. Where it already happened, changes fail with the
  name of the space, and key rotations are left to the other admins.
- Open: enforcing it for everyone. Either the server refuses such a grant, or an admin role
  in the parent outranks a lower direct grant beneath it. The second raises existing
  access. Both change what older clients may send, so they need a negotiated version.
- Proposed (7.5): "An account MUST be an admin of every space mounted beneath S before it
  becomes an admin of S."

### 7.6 Share links

**7.6-1 Write links and inherited links.** (D-12) [srv SI-8, SI-58, cli SI-16, SI-35, enc #42]
- Spec: "for write links a composite signing key pair"; API: a link "may call only the read
  calls of its one space"; a batch needs an account chain. 7.4 step 5 / 7.5 copy
  "membership" to descendants, but a bearer maps to one space.
- Implementation: links are read-only; links are never inherited; link clients do not
  follow mounts. A link holder could still derive a child's keys from the parent's mount
  seed; the server's `not_member` keeps it out.
- Proposed (7.6): "Links are read-only in version 1 and are never inherited by mounted
  spaces."

**7.6-2 Link removal does not force descendants' re-key.** (D-5) [enc #42, server.md CL-16]
- Spec 7.7: "for the space and every space mounted beneath it". Removing a link rotates the
  parent's mount key, but no propagated removal forces each descendant's epoch.
- Why: a client that omits a descendant's epoch leaves the removed link reading that
  descendant's current epoch through the old mount seed (if the server served it).
- Implementation: clients re-key every descendant; the server neither requires nor rejects
  it.
- Proposed (7.7): "When an epoch changes a space's mount key, the server MUST reject the
  transaction unless every mounted descendant gets an epoch wrapped to the new key in it."

### 7.9 Machine accounts

**7.9-1 Expiry is not decidable from the log.** [cli SI-29]
- Spec: "The server MUST reject the machine account's batches and reads after it."
- The [machine API](machines.md) creates a distinct signed account, binds it
  to the owner's chain and grants a scoped direct membership. The server checks
  expiry on access. The SDK also checks current authorization for live updates.
  Administrators remove expired grants and rotate keys during maintenance.
  Durable replay never rejects an otherwise valid historical batch based on
  the reader's wall clock.
- Proposed wording should separate request-time expiry, key rotation and
  deterministic verification of signed history.

### 8. Versioning

**8.1-1 Version `ct` lacks the node ID.** [enc #28]
- Spec: `ct` "holds the file key wrapped under `K_fk`, and the name, mtime, plaintext size and
  media type". `K_fk(node)` needs the node ID, which `node_tag` hides.
- Proposed: add "the node ID" to the `ct` contents; readers check it against `node_tag`.

**8.2-1 Winner ties.** [PT #2]
- Spec: "the head with the highest log sequence number"; two versions in one batch share a
  `seq`.
- Proposed: "…the head with the highest `(seq, op index)`."

**8.3-1 Two delete mechanisms.** (D-13) [PT #1, enc #21]
- Spec 7.1 `tree` delete/restore and 8.3 "**Delete:** a `tombstone` op … restoring it appends
  a version whose parent is the tombstone"; "a fixed marker" and "shaped like a tombstone"
  undefined.
- Implementation: the tree's `deleted` flag follows `tree` ops; tombstones only change version
  heads and drive retention; clients emit both in one batch. Markers per encoding.md E-8.2;
  a `moved` op's destination is in `ct`, not `plain`.
- Proposed: "**Delete:** a `tree` delete, together with a `tombstone` op per head-bearing node
  in the same batch. The `tree` op decides trash state; the tombstone ends the version
  line."

**8.5-1 Retention schedule.** [srv SI-17]
- Spec: "keep every version for 30 days, then one per day for 1 year, then one per month".
  Cumulative or consecutive? Which calendar?
- Implementation: consecutive phases by age; daily/monthly keep the newest per UTC day/month.
- Proposed: "…phases are consecutive by age; 'one per day/month' keeps the newest version of
  each UTC day/month."

### 9. Views

**9.2-1 Local construction and verification.** (D-21) [cli SI-34]
- Spec: "Clients MUST be able to build every view locally".
- The SDK builds all registered definitions locally over the folded tree,
  including provisional edits. A custom function ships with the application.
  The programmer supplies its source and must keep the projection pure.
  A cold local build may fetch missing tree pages. This resolves the original
  milestone gap. See [Views](views.md).
- The publication batch pairs a `view` announcement with encrypted root
  metadata for discovery after log truncation. A preferred published read
  samples rows and trusts the writer for omissions. A failed check triggers
  local rebuilding. Full verification compares the reconstructed index root,
  level and count. Publication requires write permission under the log rules.
- Proposed wording should define how an index is found after checkpoint
  bootstrap and how to distinguish sample checks from full verification.

**9.3-1 "Keyed rolling hash over entry keys".** [PT #14]
- Spec: node boundaries "chosen by a keyed rolling hash over entry keys".
- Why: a rolling window over keys correlates decisions (the 5.1 concern) and is unnecessary.
- Both the space tree and published views use a keyed PRF per key (PT-3.3).
- Proposed: "…boundaries chosen by a keyed PRF of each entry key".

### 10. Storage

**10.3-1 Reading a manifest's own chunk; segment responses.** [chunk 12, 13, cli SI-8, srv SI-26]
- Spec: reads require "that the manifest has an edge to each chunk"; the manifest's own
  chunk is not in its edge list. Whether a segment range includes the 2-byte header is not
  said.
- Implementation: `chunk_id = manifest_id` is allowed; the header is returned only when the
  range starts at segment 0.
- Proposed: "…an edge to each chunk, or the chunk is the manifest itself." "A segment range
  returns the bytes of those segments, preceded by the 2-byte header if it starts at
  segment 0."

**10.4-1 Edge registration at scale.** (D-20) [PT #5, srv SI-48, benchmarks M3]
- Spec: "registers its edge list, in slices of at most 5,000 edges per transaction", one
  manifest per call.
- Why: a checkpoint registers one manifest per new branch page (10^3–10^5 per checkpoint at
  1B) and 1.26M edges per 10^4 ops.
- Implementation: one manifest per call.
- Proposed: add a bulk call registering several manifests, children before parents.

**10.4-2 Edge checks and graph shape.** [srv SI-14, server-storage-2]
- Spec: 5.3 "The server MUST check the edge list against `edges_hash`"; 10.4 step 2 at
  registration.
- Implementation: both: at the last slice against the registered hash, and at commit the
  op's `edges_hash` must equal it. Edges must be reachable from the space; an edge to an
  ancestor manifest is rejected (cycles would pin refcounts forever).
- Proposed: "At commit the op's `edges_hash` MUST equal the registered one. The edge graph
  MUST be acyclic, and edges MUST name chunks reachable from the space."

**10.4-3 Storage state per owner.** (D-15) [srv SI-11, SI-10]
- Spec 10.6: `(manifest_id, "state")` with one "owner account"; 10.4 "same owner" rule; 7.8
  moves across owners re-issue "the same manifests".
- Implementation: manifest state, edges and chunk refcounts keyed by owner; bytes stored
  once; each owner pays for chunks referenced in its spaces; a different owner uploads and
  registers edges itself. A mounted space's owner equals its parent's.
- Proposed: key the 10.6 rows by owner and add to 7.5: "A mounted space has the parent's
  owner."

**10.1-1 Streaming upload vs request MAC.** [srv SI-15, crypto S-11]
- Spec: the MAC covers the body hash, known only at the end of a streamed upload.
- Implementation: chunks are verified and spooled while streaming; nothing is committed
  before the MAC is verified.
- Proposed (API Storage): "The server MUST NOT commit any part of a streamed upload before
  its request MAC is verified."

### 11. Quotas

**11.2-1 Reservation length and reuse.** [cli SI-19, SI-20, server-storage-2]
- Spec: "reject any upload whose length exceeds its reservation"; reuse not said.
- Implementation: length = sum of chunk ciphertext lengths; a reservation serves one upload,
  its unused rest is released when the upload ends.
- Proposed: "…whose chunk bytes exceed its reservation. A reservation covers one upload."

**11.4-1 Over-quota details.** (D-22) [srv SI-17, SI-20, SI-33, SI-44, SI-45, SI-62, cli SI-37]
- Spec: "tombstones and version removals MUST be accepted; other ops under 4 KiB … up to
  1 MiB per space per day". "Over" undefined; keyring entries and 11.1 "Log bytes in FDB" not
  covered; deletes need a `tree` op too.
- Implementation: over quota iff `used ≥ limit`; keyring entries are never rejected for quota
  (revocation must work); log and keyring bytes count in every profile; free: `tombstone`,
  `objection`, and a 256 B `tree` delete with a tombstone for the same node in the batch.
- Proposed: "…`tombstone` and `objection` ops, the `tree` delete accompanying a tombstone,
  and keyring entries MUST be accepted…"; 11.1: "Log and keyring bytes".

### 12. Wire protocol

**12.1-1 `PROVE` and the TLS exporter.** (D-8) [crypto S-4, enc #8, srv SI-27, cli SI-2]
- Spec: "`PROVE {sig}`: a BLAKE3 MAC … plus the TLS exporter value where the platform exposes
  it"; API `Prove = {mac}`.
- Why: browsers cannot read the exporter, and the server cannot tell whether one was
  omitted, so it invites a downgrade.
- Implementation: no exporter; field `mac`; other keys ignored.
- Proposed: "Client sends `PROVE {mac}`: a BLAKE3 MAC under the session key over
  `"fsync connect v1" ‖ client_nonce ‖ server_nonce`."

**12.2-1 Message replies and positions.** [enc #7, #26, srv SI-7, SI-19, SI-43]
- Spec: KEYRING_APPEND replies "`ACK`", whose body `{? seq, ? head}` cannot report several
  spaces; `SUBSCRIBE` `keyring_n` cannot say "no entries" and has no success reply;
  `UNSUBSCRIBE` has none; `LIVE` "Relayed to subscribed members" vs "the space's other
  subscribers".
- Implementation: `Ack` gains optional `spaces` and `batches` (as `KeyringAppendResponse`);
  `SUBSCRIBE`/`UNSUBSCRIBE` answered with `ACK {}` before any backlog; clients fetch genesis
  before subscribing; `LIVE` is not echoed to the sender.
- Proposed: adopt those in the table and CDDL.

**12.3-1 Dangling cross-references.** [srv SI-3]
- Spec 12.3/12.4: "section 8 of API reference", "sections 4 and 6 of API reference"; the API
  has no numbered sections. Proposed: name the pages (Storage; Accounts and recovery; Spaces,
  keyrings and logs).

### 13. Client API

**13.3-1 Recovery export and device revocation.** [crypto S-21, cli SI-17, SI-18]
- Spec: "`sync.recovery.export()` produces a recovery key that wraps the account root key";
  "`sync.devices.revoke(id)` … triggers epoch rotation in every space it belonged to".
  4.6 has no recovery key; devices are not space members and only admins append epochs.
- Implementation: `replace_master_key()`; revocation appends `account-key` entries where the
  account is a member and epochs where it is admin; other admins rotate on seeing
  `account-key` entries.
- Proposed: "`sync.recovery.replace()` issues a new master key (4.6)." "`revoke(id)` … rotates
  the account keys it held and publishes them to every space it belonged to; admins rotate
  those spaces' epochs."

**13.2-1 Typed metadata.** [client-25]
- Optional [schemas](typed-metadata.md) are application definitions scoped to
  a space. Typed writes include encrypted per-node version markers. Strict
  reads diagnose invalid fields, conflicting definitions and mixed versions.
  Raw clients can still write individual fields. No server registry is needed.

**13.4-1 Application replay after the log expires.** [client-25]
- The local signed log has a checkpoint floor. The Draft does not define how a
  custom reducer reconstructs a prefix after pruning. This implementation
  reserves `fsync.stream.v1` in root metadata operations and an additional
  [authenticated map](../../crates/fsync-tree/src/journal.rs) in the tree.
  Entries carry sealed operations. Large payloads use a companion encrypted
  object in the same signed batch. This is a PoC extension requiring compatible
  reducers. The [application demo](../../crates/fsync-e2e/examples/application.rs)
  exercises the cursor, reducer and immutable blob interfaces.
- The optional [SQLite adapter](sqlite-example.md) uses the same stream protocol.
  Its merge policies, schema catalogue and migrations belong to the application
  layer. They introduce no additional HTTP endpoints.

### 14. Instances, namespaces and sign-in

**14.1-1 Discovery path typo.** [srv SI-2, enc #23]
- Spec: "`GET https://<instance>/.well-known/fsync`.json". Proposed:
  "`GET https://<instance>/.well-known/fsync.json`".

**14.2-1 Session lifetime.** (D-2) [srv SI-1, cli SI-1, crypto S-20, enc #14]
- Spec 14.2 and API: "valid for 1 hour"; 15.1: "Session token lifetime | 24 hours".
- Implementation: 1 hour, configurable; clients use `expires_at`.
- Proposed (15.1): "Session token lifetime | 1 hour".

**14.2-2 Session signature and request MAC inputs.** [crypto S-5, S-11]
- Spec 14.2: signature "over "fsync session v1", the instance, …"; MAC "over the method,
  path, body hash and a timestamp". API: "the instance's api URL"; "the path with query".
- Implementation: API forms (api URL bytes; method, path with query, body hash, timestamp,
  under `"fsync request v1"`).
- Proposed: align 14.2 with the API wording.

**14.2-3 ID token on every session; self-enrollment pair.** [srv SI-13, SI-39]
- Spec Sessions: "A person's device includes an ID token"; 14.2 "MAY require a fresh ID token
  at most every 30 days". Self-enrollment is "`enroll-device` … together with its `add-key`"
  but the call appends one entry.
- Implementation: ID token optional, required when the last verified one is older than 30
  days (`signin_required`); two calls, the `add-key` accepted on the ID token when it
  immediately follows that device's self-enrollment.
- Proposed: say so in the Sessions and chain pages.

**14.4-1 Manifest fetching scope.** [srv SI-35]
- Spec: "The instance fetches the manifest, caches it for at most 24 hours". Nothing bounds
  which namespaces.
- Implementation: only namespaces with a space on the instance; failures retried hourly.
- Proposed: "…for namespaces that have a space on the instance…".

**14.5-1 Grant signed bytes.** [crypto S-18, enc #24, srv SI-18]
- Spec: "a signature … over the namespace, the metering mode, the quota and an expiry"; API
  Status: undefined; the API `Grant` has a `trusted` flag the spec omits.
- Implementation: encoding.md E-14.6, covering key ID, namespace, metering, quota (as parsed
  bytes, so `"50GiB"` = `"51200MiB"`), expiry and `trusted`, context `fsync manifest
  grant v1`.
- Proposed: reference that encoding and add `trusted` to the signed fields.

### API reference (not covered above)

| Item | Problem | Implementation | Proposed |
| --- | --- | --- | --- |
| Realtime transport [srv SI-21] | Discovery example gives an `https://` realtime URL; WebTransport or WebSocket | WebSocket only; `http(s)` → `ws(s)` | Give a `wss://` URL in the example |
| Enrollment expiry [srv SI-23] | `Enrollment.status` has no `expired` | 15 min lifetime; expired = `not_found`, omitted from lists | Add the lifetime and the `not_found` rule |
| Lease renewal [srv SI-24] | Unspecified | No renewal; holder gets `lease_held`; ≤ 5 s | "Leases are not renewed" |
| Error codes [srv SI-36, SI-37, SI-38] | No 5xx codes; no code for a non-primary device on primary-only calls | `internal` 500, `unavailable` 503 + `Retry-After`; `unauthorized` | Add them to the Errors page |
| `after` defaults [cli SI-27] | Log call gives no default; keyring and chain defaults have no explicit value | Omit for a full keyring/chain read; logs always pass `after` (0 = from first batch) | Define `after = 0` as "from the start" everywhere |
| `HaveRequest` [cli SI-28] | "at most 5,000" fixed while `edge_slice` is per instance | `min(5000, edge_slice)` | Tie it to `limits.edge_slice` |
| Reset aftermath [srv SI-34] | "The old account's spaces are deleted 30 days later" | Marked deleted at effective + 30 d, purged 30 d after | State the purge delay |
| Unmetered usage [srv SI-45] | 14.5 `none` usage "does not count against the account's quota" | Excluded from account usage; namespace cap still applies | No change; clarify `GET /v1/me/usage` |
| Additive members [enc #48, srv SI-47] | Several flows need fields the API lacks | `account_id` in enrollment and master-blob responses, `ReadRequest.via`, `Me.kind`/`owner`, machine `AccountCreateRequest` | Add to the API types |
