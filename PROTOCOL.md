# Sync Protocol specification

Draft 0.3 · Dec 16, 2026 · Antoine Lecompte

## 1. Introduction

Sync stores, versions, shares and synchronizes objects, metadata and collaborative documents. The default profile is end-to-end encrypted. Its server is an untrusted, ordered log plus a ciphertext blob store. Clients holding keys merge and index the data.

This draft describes the encrypted profile unless specified otherwise. The [space confidentiality extension](docs/space-storage.md) defines an opt-in server-readable profile with the same signed log and replica rules. Its visibility and enrollment rules differ. An operator cannot convert an existing space by changing a setting. A [native plaintext import](docs/space-storage.md#share-a-mounted-folder-with-everyone) can have one owner-signed grant to everyone on the server. Its [wire rules](docs/space-storage.md#wire-extension-to-draft-03) only apply to this optional profile.

### 1.1 Goals

- Store arbitrary objects of any size, end-to-end encrypted and versioned.
- Store arbitrary metadata per object, versioned and end-to-end encrypted.
- Build views (indexes) over objects by metadata without the server reading plaintext.
- Provide an ordered event log per space that supports CRDTs and deterministic reducers.
- Share arbitrary subtrees and individual nodes with read or write rights, by emailed invitation.
- Delegate scoped access to machine accounts such as agents.
- Enforce exact per-account storage quotas and server-side retention without reading content.
- Identify users through OIDC without making the identity provider a root of trust.
- Group spaces by application under reverse-DNS namespaces, each with a public manifest for display, quotas and metering.
- Run the same protocol self-hosted on SQLite or PostgreSQL with file or S3 storage, and hosted on FoundationDB and S3.
- Use hybrid post-quantum public-key cryptography from day one.

### 1.2 Target applications

- Music library sync between devices (large files, small tag edits, playlists).
- A Google Drive alternative (folders, sharing, trash, version history, partial sync).
- A Google Docs-style collaborative editor (low-latency CRDT ops, presence).

### 1.3 Non-goals

- Hiding object sizes, timing, access patterns or the sharing graph from the server (see section 2).
- Server-side search over plaintext.
- Retroactive revocation: a removed member keeps what they could already read.
- Deduplication across spaces or accounts.

* Sharing between instances. A person on one instance cannot be invited to a space on another, in this or any later version.

### 1.4 Conventions

The key words MUST, MUST NOT, SHOULD, SHOULD NOT and MAY are to be interpreted as described in RFC 2119 and RFC 8174. Byte lengths are in bytes (B); KiB, MiB and GiB are powers of 1024. `||` denotes concatenation.

### 1.5 Terminology

| Term | Meaning |
| --- | --- |
| Instance | One deployment of the server, self-hosted or hosted, with its own users and storage. |
| Account | A billing and identity principal, identified by the hash of its identity key. |
| Machine account | An account for an agent or service, owned by another account and granted scoped access. |
| Device | An installation holding its own key pairs; belongs to one account. |
| Namespace | A reverse-DNS application name, such as `org.example.music`, that every space carries in plaintext. |
| Manifest | A public file on the namespace’s domain giving its display name, logo, quota and metering. |
| Space | A unit of sync, ordering, membership and keys: one log, one keyring, one home region. |
| Keyring | A space's hash-chained record of members, roles, key wraps and checkpoints. |
| Epoch | One generation of a space's keys. |
| Invite | A keyring entry and emailed link through which a person joins a space. |
| Node | A file, folder, document or other object inside a space. |
| Chunk | An encrypted, content-defined piece of an object's bytes. |
| Manifest (object) | An encrypted list of chunk references describing one object's content. Called “manifest” where the context is storage. |
| Pack | A stored object holding many chunks. |
| Op | An encrypted entry in a space's log. |
| Batch | A group of ops committed and signed together. |
| Role | Reader, writer, admin or owner of a space. |
| Edge | The server a client connects to; an anycast point of presence in the hosted profile. |
| Home region | The region holding a space's authoritative metadata and blobs. |

## 2. Threat model

The server, its operators and anyone who compels them are assumed curious about content and possibly malicious. They MUST NOT learn plaintext content, names or metadata values. They MUST NOT be able to forge, alter, reorder or selectively drop committed data, or roll a client back, without clients detecting it. They MAY withhold or delay the newest data; clients cannot prevent this and detect it only by comparing log heads with other members.

### 2.1 Adversaries

- **Server / storage operator:** sees everything stored and every request.
- **Network attacker:** sees TLS-protected traffic; gains nothing beyond the server's view.
- **Malicious collaborator:** holds legitimate capabilities for some nodes; may write garbage, over-reference chunks or consume quota.
- **Revoked member:** retains keys for anything they could read before revocation.
- **Future quantum adversary:** records traffic and storage now to decrypt later (harvest-now, decrypt-later).

### 2.2 Accepted leakage

| Leaked to server | Why accepted | Mitigation |
| --- | --- | --- |
| Pack sizes and upload timing | Required for quota and storage | Pack-level size classes |
| Chunk lengths, in Padmé buckets | Required for the chunk index and ranged reads | Per-chunk padding (section 5.2) |
| Per-version object size, to within about 3% | Chunk edges enable GC, retention and per-file usage | Per-chunk padding |
| Version lineage (shared chunks between versions) | Same as above | None |
| Edit timing per node tag | Required for ordering | Batching |
| Access patterns (which chunks are read together) | Required for ranged reads | Edge caching |
| Membership: accounts, roles and devices per space, and which spaces are mounted under which | The server enforces the keyring and routes traffic | None |
| The namespace of every space, so which applications an account uses | Required for per-application quotas and metering | None |
| The OIDC identity bound to each account | Required for sign-in and billing | None |
| Invited email addresses | The instance checks the invitee’s sign-in and may send the email | None |
| Op sizes in documents | Required for relay | Ops padded to 256 B |

### 2.3 Leakage the protocol MUST prevent

- **File fingerprinting across spaces.** Chunking MUST be keyed per space (section 5.1), so the chunk lengths of a known file do not match between spaces or accounts.
- **Deduplication signals across spaces.** Chunk keys and chunk IDs MUST derive from a per-space dedup key; identical content in two spaces produces unrelated chunks.
- **Folder structure.** The server MUST NOT receive manifest-to-folder or folder-to-folder edges. It sees chunk-to-manifest edges and which spaces are mounted under which, nothing inside a space.
- **Undetected tampering.** A log or keyring that has been forged, altered, reordered, cut in the middle, rolled back or forked MUST fail client verification (sections 6.5 and 7.3).

## 3. Architecture

Clients do all cryptography and all interpretation of data. A server instance needs only two storage interfaces, a transactional metadata store and a blob store, so the same protocol runs as one process on one machine or as a multi-region service. No server component holds keys.

*Diagram: Clients hold every key; the server only orders, stores and relays ciphertext (System architecture · trusted client, untrusted server components)*

The diagram shows the hosted profile. Writes flow client → edge → metadata store (ops) and staging → packer → blob store (chunks); reads flow back from the blob store as ranged reads.

| Component | Responsibilities | Trust |
| --- | --- | --- |
| Client | Keys, chunking, encryption, CRDTs and reducers, views, signing | Trusted by its user |
| Edge / API server | Session auth, batch relay, chunk staging, ranged reads, ciphertext cache, quota checks | Untrusted |
| Metadata store | Per-space logs and keyrings, account chains, version records, chunk index, refcount edges, usage | Untrusted |
| Packer and GC worker | Sealing packs, refcount GC, compaction, retention | Untrusted |
| Blob store | Encrypted chunks or packs of them: content, manifests, snapshots, view pages | Untrusted |

### 3.1 Storage interfaces

- **Metadata store.** Serializable multi-key transactions, ordered range scans and atomic counters. “Transaction” in this document always means one such atomic transaction.
- **Blob store.** Put, ranged get and delete of immutable objects.

### 3.2 Deployment profiles

| Profile | Metadata store | Blob store | Front end |
| --- | --- | --- | --- |
| Single node | SQLite | Local files | One process |
| Small | PostgreSQL | S3-compatible store or local files | One or more stateless API servers |
| Hosted | FoundationDB | S3 | Anycast edges in front of regional API servers |

- Every profile MUST implement the same protocol and pass the same conformance tests. A client learns an instance’s limits from its discovery document (section 14.1) and otherwise cannot tell profiles apart.
- Limits that come from one backend apply only to profiles that use it and are marked “hosted profile”: FoundationDB’s 100 KB values and 10 MB, 5 s transactions, and object-store minimum sizes.
- In the single-node and small profiles, “edge” and “home region” both mean the instance itself. Each space still has exactly one home.
- The packer and GC worker MAY run inside the server process.

### 3.3 Portability

A space can move between regions, and between instances, by copying its keyring, log and chunks and redirecting clients. To keep that possible:

- Nothing that is signed, hashed or used as associated data MAY name a region or an instance. Space IDs, sequence numbers, head hashes, keyring entries and chunk IDs all satisfy this.
- A space’s home region is routing data kept by the server, not part of its keyring.
- A move is: copy, pause writes briefly, switch the redirect. Clients follow a `wrong_region` response and verify the same keyring and head as before.
- Export from one instance and import into another uses the same mechanism for a person’s own spaces.

## 4. Cryptography

Symmetric primitives use 256-bit keys and are considered post-quantum adequate. Every public-key operation MUST be hybrid: a classical and a post-quantum algorithm, both of which an attacker must break. Every key has exactly one purpose.

### 4.1 Primitives

| Purpose | Algorithm | Sizes |
| --- | --- | --- |
| Content, op and metadata encryption | XChaCha20-Poly1305 | 32 B key, 24 B nonce, 16 B tag |
| Chunk encryption | STREAM construction over XChaCha20-Poly1305, 64 KiB segments | 16 B tag per segment |
| Chunk boundaries | AES-256 over a keyed universal hash (section 5.1) | — |
| Hash, MAC and KDF | BLAKE3 (plain, keyed and derive\_key modes) | 32 B |
| KEM | Hybrid: ECDH P-384 + ML-KEM-768 | \~1281 B public key, \~1185 B ciphertext |
| Key wrap to a KEM key | Hybrid KEM shared secret, then KDF, then AEAD of the wrapped key; associated data binds space, epoch and recipient | \~1.3 KB per wrap |
| Signature | Composite: ECDSA P-384 + ML-DSA-65 | \~2049 B public key, \~3.4 KB signature |
| Session and live authentication | BLAKE3 keyed MAC, under a key agreed with the hybrid KEM (section 14.2) or derived from space keys (section 6.6) | 32 B |

- Every public-key operation is a hybrid of P-384 and an ML algorithm. No classical-only key agreement or signature is used anywhere, including sessions and live editing; where a hybrid signature per message would cost too much, a symmetric MAC is used instead.
- Hybrid KEMs and composite ML-DSA signatures are IETF drafts at the time of writing. Implementations MUST pin a draft revision.
- Every key, signature and stored structure carries a suite identifier. A space's genesis entry fixes its minimum suite; clients MUST reject anything below it.

* Suite 1 is named `p384-mlkem768-mldsa65` and is the set of algorithms in the table above.

### 4.2 Accounts and devices

- **Device.** One installation of one application. It holds a hybrid KEM key pair (`DKem`) and a composite signing key pair (`DSig`).
- **Account chain.** A hash-chained list of signed entries recording the account’s devices and account keys. Entry 0 is signed by the first device, and `account_id = BLAKE3("fsync account id v1" || entry 0)`, so an account ID authenticates the whole chain.
- **Account keys.** An account has one or more account keys. Each is a hybrid KEM key pair (AKem) with an ID (the hash of its public key), a label, a generation, and a set of holder devices; its private key is wrapped to each holder’s `DKem`. One is the **primary key**.
- **Choosing keys.** Every space membership names the account key that the space’s keys are wrapped to. By default everything uses the primary key, so every device that holds it opens every space. A person or an application MAY create further account keys and use one for a single space, for a namespace, or for any other set of spaces. A device opens only the spaces wrapped to keys it holds.
- **First application.** The first application a person signs into creates the account, holds the primary key, and has the person save the master key (section 4.6).
- **Later applications.** A new device is enrolled in one of three ways. Approved from a device that holds the primary key, the person chooses between everything (the primary key) and only this application’s own data (a new key of its own). With the master key typed in, it receives the primary key. With neither, it receives only a key of its own.
- **Preselection.** The approving device MUST show the choice. It preselects “own data” unless the application’s manifest requests the primary key and the instance has granted that namespace trusted status (section 14.4).
- **Authority.** An entry that adds, rotates or removes holders of an account key MUST be signed by a device that holds that key. A device MAY enroll itself on the strength of sign-in alone, holding only a new key of its own. Holders of the primary key also add and remove any device, register and revoke machine accounts, replace the master key, and cancel resets. A device holding only another key can affect nothing outside it.
- **Removing a device** MUST rotate every account key it held, each by a remaining holder.
- **Recoverable or apart.** Any non-primary account key is either also wrapped to the primary key’s public half, so the master key recovers it and primary-key holders can read it, or kept apart, so it is fully isolated and lost if all its holders are lost. The default is recoverable. A device reading through the primary key has reader access only. Acting as a holder of the app key requires a grant in the account chain.
- Clients MUST store the highest chain length and hash seen for each account and MUST reject a shorter or diverging chain.
- When an account ID was not obtained out of band, the first chain a client sees is trusted on first use. Clients SHOULD offer safety-number comparison.
- **Sign-in identity.** A person’s account is bound to an OIDC identity, used for sign-in, billing and invitations (section 14.2). OIDC never yields keys: a device is enrolled only through the account chain.
- **Machine accounts.** An account of kind machine has its own chain, account key and device keys, an owner account, and no OIDC identity (section 7.9). A primary-key holder of the owner registers and revokes it in the owner’s account chain.

### 4.3 Space keys

Each epoch `e` of a space has a random 32 B space epoch key `SEK_e`. It is never used directly; each use has its own derived key.

| Key | Derived from | Used for |
| --- | --- | --- |
| `K_op` | `SEK_e` | Encrypting ops |
| `K_fk(node)` | `SEK_e` and the node ID | Wrapping the file keys of that node's versions |
| `K_live` | `SEK_e` | Encrypting live and presence messages |
| `K_view(name, version)` | `SEK_e` | Encrypting published view pages |
| `K_meta` | `SEK_e` | Wrapping STK, DK and the mount private key in the epoch entry |

Other keys of a space:

- **Space tag key (STK).** Random, fixed for the space's lifetime. `node_tag = MAC(STK, node_id)`, so the server can link a node's versions across epochs.
- **Dedup key (DK).** Random. A new DK MUST be generated in any epoch that removes a member or link; otherwise it carries forward.
- **Mount key pair.** One hybrid KEM key pair per space, public half in the keyring. Child spaces wrap their keys to it (section 7.5).
- **File key (FK).** 32 B random per object version, wrapped under `K_fk` in the version op.
- **Chunk key (CK).** Derived from DK and the chunk's content (section 5.2) and carried in the manifest.

### 4.4 Epochs and history

- The epoch MUST advance when a member or link is removed, and when access is granted without history. It MAY advance at other times.
- New writes MUST use the newest epoch. Existing ciphertext is not re-encrypted.
- An epoch entry normally carries a history wrap: `SEK_{e-1}` encrypted under a key derived from `SEK_e`. Holding the newest key then opens every earlier epoch.
- A grant without history creates a **history break**: the epoch entry encrypts `SEK_{e-1}` under a random bridge key, which is wrapped only to members who joined before the break. The granting client MUST also append `rewrap` ops that wrap the file key of every live node's head versions under the new epoch, one small op per node.
- **Limit.** A removed member keeps every key they held, including the file keys of versions that existed at removal. Rotation protects only versions written afterward; protecting existing content means writing it again as a new version.

### 4.5 Domain separation

Every KDF, MAC, identifier hash and signature input MUST begin with a fixed context string of the form `fsync <purpose> v<N>`.

### 4.6 Master key and recovery

The master key is the one secret a person keeps. It unlocks the primary account key, and nobody, including the instance, can reset or reissue it for them.

- **Format.** 32 random bytes followed by a 5-byte BLAKE3 checksum, written in Crockford Base32 (no I, L, O or U; case-insensitive) as the prefix `FSMK1` and 15 groups of four characters. Applications also offer it as a QR code and a printable sheet.

```
FSMK1-7K2M-9QXD-4TJB-W3HN-8RPC-5VYE-6GZA-2FMS-0DKT-XB4Q-J7WH-N9R3-C5PV-E8Y6-G2ZA
```

- **Saving it.** The first application MUST show the master key once, say plainly that it unlocks everything and cannot be reset, tell the person to store it somewhere they trust, and require them to re-enter part of it before continuing.
- **What it derives.** A wrapping key that encrypts the primary account key’s private half, stored by the instance as an opaque blob; and a signing key pair whose public half is recorded in the account chain.
- **Recovering.** On a new device the person signs in, then types or scans the master key. The device downloads the blob, unlocks the primary key, and enrolls itself with a chain entry signed by the master signing key. That entry can grant the new device the primary key and each app key it recovers. The device MUST check each recovered key against the current public key in the chain. If an app key cannot be recovered, it MUST warn the person before removing a device that holds it. It then MUST remove lost devices, which rotates the primary key, and MUST issue a new master key.
- **Granting full access.** Typing the master key into any application gives that device the primary key (section 4.2).
- **Replacing it.** Any primary-key holder MAY issue a new master key at any time; the chain entry revokes the old one.
- **What comes back.** Every space wrapped to the primary key, and every account key marked recoverable. Keys kept apart, and edits that never synced from a lost device, do not.
- **Other ways back.** Approval from another device that holds the primary key is the normal path. An instance MAY also let a passkey derive the wrapping secret. Passphrases MUST NOT be used, because the server could guess them offline. With nothing left, the account can only be reset (section 14.2).

## 5. Data model

An object's content is a manifest pointing at encrypted chunks. Chunks are content-defined, keyed per space, padded, and named by the hash of their ciphertext, so the server can verify every chunk it stores without holding a key.

### 5.1 Keyed content-defined chunking

- **Boundary rule.** At each byte position, the chunker hashes the previous 64 bytes with a keyed rolling universal hash to a 128-bit block (two independently keyed 64-bit Toeplitz hashes), encrypts that block with AES-256, and cuts where the low 20 bits of the result are zero.
- **Keys.** The two hash keys and the AES key are derived from DK with separate context strings. A new DK gives a new chunker.
- **Sizes.** No cut is tested in the first 256 KiB of a chunk, and a cut is forced at 4 MiB, for an average near 1 MiB. Objects smaller than the minimum form a single chunk.
- **Why not a keyed rolling hash alone.** Chunkers that only mix a secret into a rolling hash, including secret gear tables, polynomials and buzhash tables, have had their keys recovered from observed chunk lengths with known or chosen plaintext (Alexeev, Percival and Zhang, ePrint 2025/532; Truong et al., CCS 2025, ePrint 2025/558). Passing the hash through a block cipher makes each cut decision look like an independent coin flip to anyone without the key. A collaborator can supply chosen plaintext, so this matters here.
- **Cost.** One AES call per byte, roughly half the throughput of FastCDC on hardware with AES instructions.
- **What still leaks.** Identical content gives identical chunk lengths within a space, and highly regular data gives regular chunks. Per-chunk padding (5.2) and packing (10.2) blur exact lengths but are not a substitute for the keyed cipher.

### 5.2 Chunk format

For chunk bytes `data`:

1. `frame = u32_le(len(data)) || data || zeros`, padded to length `Padme(4 + len(data))`.
2. `h = MAC(DK, "fsync chunk v1" || data)` and `CK = KDF(DK, "fsync chunk key v1" || h)`.
3. `ciphertext = version (1 B) || suite (1 B) || STREAM(CK, frame)`, in 64 KiB segments, each sealed under nonce `h[0..19] || u32 segment index || last flag`.
4. `chunk_id = BLAKE3("fsync chunk id v1" || ciphertext)`.

```
E = floor(log2(L));  S = floor(log2(E)) + 1;  mask = (1 << (E - S)) - 1
Padme(L) = (L + mask) & ~mask
```

- Encryption is deterministic for a given DK and `data`: the same bytes always give the same frame, key, ciphertext and ID, wherever they sit in a file. Deduplication works within a space, and no key and nonce pair ever covers two different plaintexts.
- The server MUST recompute `chunk_id` from the uploaded bytes at staging and MUST reject a mismatch. Nobody can store other bytes under a chunk's ID.
- Readers MUST verify every segment tag.
- Padding rounds chunk lengths up into coarse buckets: at most 3.1% for chunks of 256 KiB or more, about 1.6% on average, and up to about 12% for very small chunks.

### 5.3 Manifest

A manifest is immutable and describes content only. It holds no node, space or epoch information, so one manifest can be referenced from several versions and several spaces.

- **Body.** Total plaintext length, media type, and per chunk: `chunk_id`, `CK` and data length.
- **Storage.** The body is encrypted under a key derived from FK, using the STREAM construction, and stored as a chunk. `manifest_id` is that chunk's ID.
- **Size.** A manifest is at most 4 MiB. Larger objects use a root manifest that lists sub-manifests.
- **Inline.** Objects under 4 KiB MAY be stored in the manifest body with no data chunks.
- **Edge list.** The ordered chunk IDs of every data chunk and sub-manifest. The writer sends it to the server in the clear at commit (section 10.4). `edges_hash = BLAKE3("fsync edges v1" || edge list)` is recorded in the version op.
- The server MUST check the edge list against `edges_hash`. Readers MUST recompute `edges_hash` from the decrypted manifest and MUST flag a mismatch as a faulty or malicious writer.

### 5.4 Metadata

Object metadata (name, tags, ratings, playlists, custom fields) is not stored in manifests. It lives as CRDT ops in the space log (section 6), so metadata edits never create new object versions.

## 6. Spaces and the log

Each space has one append-only, hash-chained log in the instance’s metadata store. The server assigns the order; clients verify every batch's signature, its writer's role and its place in the chain before applying it, so the server can withhold data but cannot forge, reorder or fork it unnoticed.

### 6.1 Space

- `space_id` is the first 16 B of `BLAKE3("fsync space id v1" || genesis keyring entry)`, which binds the ID to the owner and first admins.
- A space has an owner account, a keyring (section 7.3) and a log.
- Every shared node is the root of its own space (section 7.5), so everything in a space is readable by all its members.

* Every space names its **namespace**, a reverse-DNS application name such as `org.example.music`, in plaintext in its genesis entry (section 14.3). A space mounted under another MUST have the same namespace.

### 6.2 Op envelope

```
OpEnvelope {
  version     u8
  suite       u8
  kind        u8        // version | rewrap | meta | tree | doc | view | mount | moved | tombstone | snapshot | objection
  epoch       u32       // epoch whose K_op encrypts ct
  node_tag    [32]      // MAC(STK, node_id); zero for space-wide ops
  plain       bytes     // kind-specific fields the server needs (section 8.1)
  nonce       [24]      // random
  ct          bytes     // XChaCha20-Poly1305 under K_op; AD = "fsync op v1" || space_id || every field above
}
```

- Op ciphertext MUST be padded to a multiple of 256 B.
- `plain` MUST contain only fields the server needs for retention, GC or quota.
- The plaintext inside `ct` begins with a payload header naming the payload type, engine, engine version and document ID (section 6.8).
- Binding `space_id` into the associated data, and into every signature, means no op, batch or keyring entry can be replayed into another space.

### 6.3 Batch

```
Batch {
  space_id    [16]
  account_id  [32]
  device_id   [16]
  device_seq  u64       // this device's batch counter in this space; +1 per batch
  seen_seq    u64       // log position the signer had verified
  seen_head   [32]      // head hash at seen_seq
  keyring_len u32       // keyring length the signer had verified
  ops         [OpEnvelope]
  root        [32]      // Merkle root (BLAKE3) over the serialized ops
  sig         bytes     // composite DSig over "fsync batch v1" || every field above except ops
}
```

- Every append MUST be a batch. A batch MUST be at most 1 MiB and is committed atomically.

### 6.4 Server commit rules

In one transaction the server MUST:

1. Verify `sig` and that the device is current in the account's chain.
2. Check that the account is a writer or admin in the keyring, and that `keyring_len` equals the keyring's current length; otherwise reject with `stale_keyring`.
3. Check that `device_seq` is the device's previous value plus one.
4. Assign `seq = previous seq + 1` and compute `head_seq = BLAKE3("fsync log head v1" || head_{seq-1} || BLAKE3(batch))`.
5. Store the batch and return `ACK {seq, head}`.

The home region SHOULD route a space's appends through one sequencer to avoid transaction conflicts.

### 6.5 Client verification

For every batch, in log order, a client MUST:

1. Recompute the head chain and compare it with the server's.
2. Verify `sig`, and that the device belongs to the account and was not removed before the account's minimum chain length recorded in the keyring.
3. Check that the account is a writer or admin at keyring entry `keyring_len`.
4. Check that `keyring_len` is at least the index of every keyring entry anchored at a log position before this batch (section 7.3). A removed writer therefore cannot have batches placed after their removal.
5. Check that `device_seq` continues the device's sequence.
6. Check that `seen_head` equals its own head at `seen_seq`.

- On any failure the client MUST stop applying the space and report tampering.
- Clients MUST persist the highest `(seq, head)` they verified and MUST reject a server view that does not extend it.
- Clients SHOULD compare heads with other members; live messages carry the sender's `(seq, head)`.
- Clients MUST apply ops in log order. Data types MUST be CRDTs or deterministic reducers over that order.
- **Limit.** The server can withhold the newest batches, or show two members different forks until one of them writes or compares heads.

### 6.6 Live path

Documents need lower latency than a durable, hybrid-signed commit allows.

- **Live messages** carry ops, a counter and a BLAKE3 MAC under a key derived from `K_live` and the sender’s device ID. They are sent every 50–100 ms and relayed by the edge without being stored.
- Live ops are provisional. Clients MUST NOT persist them, and MUST discard them when the durable batch containing them commits or after 5 s.
- While editing, a device MUST commit its ops in a durable batch, with its composite signature, at least once per second. Only the durable batch establishes who wrote what.
- **Limit.** A live MAC shows that the sender is a member of the space, not which member. A member could forge another member’s provisional edits for up to 5 seconds; nothing forged can persist, because a durable batch needs the author’s signature. A hybrid signature on every live message would close this at about 3.4 KB per message.
- Presence, cursors and selections are live messages encrypted under `K_live` and never stored.

### 6.7 Checkpoints and truncation

A checkpoint is where history is compacted, so it is where integrity is most at risk. Clients checkpoint often and automatically, so no person has to think about it.

- **Content.** The root of the space’s tree at log position `seq` (section 7.1). Each node record points at the snapshot of any document it holds, so the tree root commits to the whole space. Only documents changed since the previous checkpoint get a new snapshot.
- **State hash.** `state_hash` is the tree’s root hash. It is defined by this specification, never by an engine’s export bytes: a document’s entry in the tree is the BLAKE3 hash of the deterministic CBOR encoding of its visible state and version vector.
- **Who signs.** A device of a member holding the checkpoint role (section 7.2) that has verified the state at `seq` appends a `checkpoint` keyring entry carrying `(seq, head, root manifest_id, state_hash)`.
- **Cadence.** A client holding the role SHOULD checkpoint whenever 1,000 batches or 24 hours have passed since the last checkpoint, whichever comes first, without asking the person.
- **Always-on option.** A person MAY give the role to a machine account on a machine they control, such as a self-hosted appliance, so spaces are checkpointed even when no phone or laptop is online.
- **Incremental verification.** A checkpoint is verified from the previous root and the ops between the two, at a cost proportional to the changes, not to the size of the space.
- **Verification window.** For 7 days after a `checkpoint` entry the server MUST keep the log behind it. A writer that still holds that log SHOULD verify the checkpoint and, on a mismatch, append an `objection` op naming it. The server MUST NOT truncate behind a checkpoint that has an objection, and clients MUST report it.
- **Truncation floor.** The server records the highest `seq` each member device has presented. It MAY truncate only batches that are at or before a checkpoint past its window, and at or before the lowest `seq` presented by any device active in the last 90 days.
- **Stale devices.** A device whose position precedes the oldest retained batch loads the newest checkpoint. Its unsynced tree ops are simply appended, because they carry no history (section 7.1). Its unsynced edits to a document cannot be merged as history: the client MUST re-apply them as new ops where they still apply, and MUST keep the rest as a conflict copy; it MUST NOT discard them silently.
- **New clients** verify the keyring, take the newest checkpoint’s root, and replay the log after it, fetching tree pages as needed.
- **Named versions** of a document (section 8.4) that must outlive truncation are stored as their own snapshot when they are named.
- The keyring is never truncated.

### 6.8 Payloads and the document engine

The log is engine-neutral: it orders and authenticates payloads. The tree and its metadata use the built-in reducer of section 7.1. Collaborative documents use an engine inside the client.

- **Payload header.** Inside `ct`, every op payload starts with `payload_type`, `engine`, `engine_version` and `doc_id`.
- **Reference engine.** Loro (binary format 1.x) for `doc` payloads: rich text, and small structured documents such as playlists. One Loro document per document node; an op payload is a Loro update. Loro’s own sync protocol and its encrypted mode are not used.
- **Who decides merges.** Within a document the engine’s rules decide (for Loro: Lamport timestamp, then peer ID). Log order decides the tree, version heads (section 8.2) and the keyring.
- **Minimum engine version.** A `policy` keyring entry sets it. A client below it MUST refuse to open the space rather than misread it.
- **Tree compatibility.** Spaces start with `fsync-tree` version 1. Before publishing a deletion receipt (8.6) or a version-bound preview (8.7), publish a signed `policy` with `min_engine["fsync-tree"] = 2`. Carry forward the rest of the current map. Sync checks that minimum at the batch's own keyring position. The version 2 reducer removes the reserved receipt on restore, groups derivative indexes by source in the encrypted checkpoint, and releases those indexes on discard. A later policy MUST NOT lower the minimum below 2, including by omission. The document engine is independent.
- **Peer IDs.** A device uses one random 64-bit peer ID per document and persists it. The first device to use a peer ID in a document, in log order, owns it. Before importing a payload, clients MUST check that every change in it uses a peer ID owned by the batch’s signer and continues that peer’s counters. A device that finds the log ahead of its own counter, as after a restore, MUST allocate a new peer ID.
- **Hostile input.** Clients MUST import payloads and snapshots under a memory budget, isolated so that a crash cannot corrupt local state, and MUST load a document snapshot into a fresh document before use. A payload that fails import or the peer-ID check is rejected whole.
- **Determinism.** Every client MUST reach the same accept-or-reject decision for a payload from the log alone. A client MUST NOT drop individual changes for local reasons, because that breaks convergence.

## 7. Membership, keyring and sharing

A space's members, roles and keys live in its keyring: a small hash-chained record that only admins can extend, that is never truncated, and that both the server and every client verify. Any subtree or single node can be shared; sharing promotes it to its own space.

### 7.1 Tree

A space’s tree is designed for tens of millions to billions of nodes, so no client is assumed to hold all of it. It is a deterministic reducer over log order whose state lives in an encrypted Prolly tree that clients read page by page.

- **State.** Two sorted maps in one Prolly tree: `node_id → record` (parent, name, kind, metadata fields, version heads, document snapshot and state hash) and `(parent, name, node_id) → ()` for listing a folder. Pages are encrypted chunks; the server sees only their sizes.
- **Ops.** `tree` ops create, move, rename, delete and restore nodes; `meta` ops set metadata fields. Each names the nodes it touches by `node_id` (16 B random).
- **Rules.** Ops apply in log order. A move that would make a node its own ancestor has no effect. For a metadata field, the last write in log order wins. Two nodes may share a name in one folder; applications that need unique names order them by `node_id`. An op on a deleted node applies, and the node stays deleted until restored. An op that had no effect remains in the log, so applications can show it.
- **Offline edits.** Tree ops carry no causal history. A device that was offline appends its ops when it returns and they apply to the tree as it then stands; nothing is stranded behind a checkpoint.
- **Partial sync.** A client fetches only the pages it needs. Opening a path, listing a folder or checking a move’s ancestors costs page reads proportional to depth times log of the tree size. A client MAY also hold the whole tree, as a music player would.
- **Folding the tail.** A client overlays the ops after the newest checkpoint on that checkpoint’s tree, fetching the pages those ops touch.
- **State hash.** A Prolly tree’s shape depends only on its contents, so the same state always gives the same root. The root hash, computed over page plaintext with a key derived from STK, is the tree’s state hash.
- **Throughput.** A space has one log and so one write sequence. Very large shared drives SHOULD be divided by sharing subtrees, each of which is its own space with its own log (section 7.5).
- Read access is per space, not per node: every member can read every node in the space.

### 7.2 Roles

| Role | Can | Enforced by |
| --- | --- | --- |
| Reader | Decrypt everything in the space | Cryptography: epoch keys are wrapped only to members |
| Writer | Reader rights, plus append batches | Signature and role checks by server (6.4) and clients (6.5) |
| Checkpointer | Sign checkpoints (6.7). Admins hold it; an admin MAY add it to any writer, including a machine account | The same checks on the keyring (7.3) |
| Admin | Writer rights, plus append keyring entries | The same checks on the keyring (7.3) |
| Owner | Admin rights; cannot be removed; is billed for the space | Fixed in the genesis entry |

### 7.3 Keyring

```
KeyringEntry {
  space_id    [16]
  n           u32       // index; genesis is 0
  prev        [32]      // hash of entry n-1
  log_seq     u64       // log position the signer had verified
  log_head    [32]      // head hash at log_seq
  kind        u8
  body        bytes
  account_id  [32]
  device_id   [16]
  sig         bytes     // composite DSig over "fsync keyring v1" || every field above
}
```

| Kind | Body |
| --- | --- |
| `genesis` | Namespace, owner account, minimum suite, mount public key, parent space if mounted, optional `confidentiality` for the plaintext extension |
| `invite` | Invite ID, invited email address, role, with or without history, expiry, optional verification key (7.4) |
| `member` | Add, remove or change the role of a person, machine account or link; first readable epoch; direct or inherited; expiry for machine accounts; per-writer byte limit; key wraps for a member added with history |
| `epoch` | Epoch number; `SEK_e` wrapped to each member's AKem; history wrap or bridge (4.4); STK, DK and mount private key under `K_meta`; `SEK_e` wrapped to the parent's mount key if mounted |
| `account-key` | A member's new AKem public key and minimum account-chain length |
| `policy` | Minimum engine version (6.8) |
| `checkpoint` | `seq`, `head`, snapshot `manifest_id`, `state_hash` (6.7) |

- Every entry MUST be signed by a device of an account that is an admin as of entry `n-1`. Two exceptions: a checkpoint entry MAY be signed by a member holding the checkpoint role, and `account-key`, signed by the member it concerns.
- The server MUST enforce this. Clients MUST verify the whole keyring before using any key from it, MUST persist the highest `(n, hash)` they verified, and MUST reject a keyring that does not extend it.
- A `member` removal MUST commit in the same transaction as an `epoch` entry that excludes the removed member.
- After an `account-key` entry, clients MUST reject batches from that account's devices that are not current at the stated chain length. An admin SHOULD rotate the epoch promptly.

### 7.4 Invitations

People join a space only by invitation: a link sent to an email address. Nobody is added by looking up an email address or an account ID.

1. An admin appends an `invite` keyring entry: a random invite ID, the invited email address, the role, with or without history, and an expiry (7 days by default).
2. The invitee receives the link `https://<instance>/invite/<invite_id>` by email. Either the instance sends it or the inviter does.
3. The invitee opens the link and signs in with a verified email address equal to the invited one, which the server MUST enforce, creating an account if they have none. Their device posts an acceptance naming their account ID and the account key to wrap to, signed by a device that holds that key.
4. An admin device, when next online, verifies the acceptance and the account chain and appends the `member` entry. With history it carries the current `SEK_e` and any bridge keys wrapped to the invitee’s AKem. Without history it commits with a history-break `epoch` entry, followed by the `rewrap` ops (section 4.4).
5. The same change, marked inherited, is applied to every space mounted beneath this one in the same transaction. The server MUST reject a membership change that omits a mounted descendant.

- An invite is bound to one email address, can be accepted once, and expires. An admin MAY cancel it with a further `invite` entry.
- If the accepting device is removed, or stops holding the key it named, before step 4, the acceptance MUST NOT be completed. The server returns the invite to pending so the invitee can accept it again from another device. An admin device treats a validly signed acceptance from a removed device as outdated, not as tampering.
- For a plaintext space, the invitee’s device SHOULD name the account’s dedicated plaintext key when it holds it, so every device signed in that way gets access. The admin device MUST check the named key against the confidentiality in the signed genesis.
- Step 4 MAY run automatically or wait for the inviter’s confirmation; the application chooses. Until it runs, the invitee sees the invitation as pending.
- **Trust.** In step 3 the server vouches that the accepting account belongs to the invited address, so a malicious server could substitute an account of its own. When the inviter delivers the link themselves, the client MUST add a random secret as the URL fragment and commit to it in the `invite` entry; the acceptance then carries a MAC under that secret, which the admin device checks in step 4, and substitution fails. When the instance sends the email there is no such secret, and clients SHOULD show the inviter the invitee’s safety number.
- A member's new devices obtain keys through the account's AKem; the space does not change.

* **Accepted risk.** Whoever controls an invitee’s sign-in can accept an instance-sent invitation in their place, but only through an account that is new or freshly reset; they cannot use the invitee’s existing account or read existing data. Three rules bound this: account reset takes 7 days and can be cancelled (section 14.2); the admin device MUST warn the inviter, and show the safety number, when the accepting account was created or reset within the last 30 days; and a self-delivered link carries the secret above.

### 7.5 Promotion and mounts

To share node X that is not already a space root, an admin:

1. Prepares child space S′: a genesis entry naming the parent, the parent's members copied as inherited, and epoch 0 with a fresh SEK, STK, DK and mount key pair.
2. Writes a snapshot of X's subtree for S′. Version records are re-issued with file keys wrapped under S′'s keys; manifests and chunks are referenced as they are, so no content is copied or re-encrypted. Edges for S′ are registered as pending (section 10.4).
3. Commits one transaction, conditional on the parent's log head being unchanged since step 2: create S′ with its genesis, epoch and checkpoint entries, make its edges live, and append to the parent a batch with a `mount` op in X's place and `moved` ops for X and its descendants.

If the parent’s head has moved, the admin takes a write lease on the parent. For up to 5 seconds the server asks other writers to retry, while the admin brings the snapshot up to date and commits. Sharing a folder in a busy space therefore pauses other writes to it briefly, and always completes.

- **Reading through a mount.** Every epoch entry of S′ wraps its `SEK_e` to the parent's mount public key. Parent members hold the mount private key and so can read S′. A member of S′ alone can rotate S′ without any access to the parent.
- **Admins.** The parent's admins are inherited admins of S′ and cannot be removed there.
- **Moved nodes.** Their versions in the parent stay as history under the normal version policy and are exempt from the trash rule (section 8.5).
- New content in S′ uses S′'s DK, so it does not deduplicate against content written before promotion.

### 7.6 Share links

- A link carries a random 32 B secret in the URL fragment, which never reaches the server.
- The secret deterministically derives a hybrid KEM key pair, a bearer token, and for write links a composite signing key pair.
- A link is a keyring member of kind link, with its KEM public key and the hash of its bearer token. Epoch rotation re-wraps to it like any member.
- Links are readers by default. Revoking a link is removing a member (7.7).

### 7.7 Revocation

In one transaction, an admin appends, for the space and every space mounted beneath it:

1. A `member` entry removing the account or link.
2. An `epoch` entry with a new SEK and a new DK, wrapped to the remaining members.

The limit in section 4.4 applies: removed members keep what they could already decrypt.

### 7.8 Moves across spaces

Moving a node to another space re-issues its version records in the destination, with file keys wrapped under the destination's keys and the same manifests, then appends `moved` ops in the source. Moves within a space are tree CRDT moves and change no keys.

### 7.9 Machine accounts and delegation

An account can delegate access to a machine account, such as an agent or a service, for one subtree or for everything it holds in a namespace.

- **Granting.** An admin appends a `member` entry of kind machine directly, with no invitation. The machine account MUST be registered in the signing admin’s own account chain (section 4.2).
- **Scope.** One space. To delegate a subtree, promote it to a space first (7.5). To delegate everything in a namespace, grant on each of the owner’s root spaces there; the owner’s clients SHOULD extend a standing delegation to root spaces created later.
- **Role.** Reader or writer, never admin.
- **Expiry.** The entry MUST carry an expiry. The server MUST reject the machine account’s batches and reads after it. An admin device SHOULD then remove the member and rotate the epoch; until that rotation the machine account still holds the keys it was given.
- **Attribution.** A machine account signs its batches with its own device key, so history shows what it wrote. Applications SHOULD label its changes.
- **Quota.** Its writes count against the space owner, under its per-writer limit.
- A machine account MUST NOT be enrolled as a device of its owner’s account, because a device cannot be scoped.
- **Limit.** Whatever the machine account can read exists in plaintext wherever it runs.

## 8. Versioning

History exists at three levels: object versions (a DAG of version records per node), metadata and document state at any log position, and whole-space snapshots. Restoring never copies data; it appends a new version pointing at old content.

### 8.1 Version records

A `version` op carries in `plain`:

| Field | Size | Purpose |
| --- | --- | --- |
| `manifest_id` | 32 B | Content of this version |
| `edges_hash` | 32 B | Commitment to the manifest's edge list (section 5.3) |
| `parents` | 32 B each | Version IDs this version supersedes |
| `version_id` | 32 B | Hash of a context string, `node_tag`, `manifest_id` and `parents` |

- Its `ct` holds the file key wrapped under `K_fk`, and the name, mtime, plaintext size and media type at this version.
- A `rewrap` op names a `version_id` and carries its file key wrapped under a later epoch (section 4.4).

### 8.2 Version DAG and conflicts

- A normal edit has one parent: the head the writer last saw.
- Two versions of a node with no path between them are concurrent. The node's heads are its versions with no descendants.
- A node with more than one head is in conflict. Clients MUST keep all heads, MUST present a deterministic winner (the head with the highest log sequence number) until resolved, and MUST expose the others as siblings.
- A merge is a version whose `parents` lists every head it resolves.

### 8.3 Restore, delete and move

- **Restore:** a new version with the current heads as parents and an earlier version's `manifest_id`. Only refcounts change.
- **Delete:** a `tombstone` op. It carries `parents` and has a `version_id` like any version, with a fixed marker in place of `manifest_id`. A tombstoned node is in the trash until retention removes it; restoring it appends a version whose parent is the tombstone.
- **Move to another space:** a `moved` op, shaped like a tombstone, naming the destination space (sections 7.5 and 7.8).

### 8.4 Metadata, documents and space versions

- Metadata and document state at log position N = the newest checkpoint at or before N, plus the log replayed up to N.
- A document version is a CRDT frontier (version vector). A named version is a `meta` op tagging a frontier.
- A whole-space version is a snapshot. Snapshots SHOULD be encrypted Prolly trees, so consecutive snapshots share unchanged nodes.
- Reverting metadata appends ops that set earlier values; the log is never rewritten.

### 8.5 Retention

The server enforces retention using only `plain` fields, log positions and commit times:

- **What it covers.** Superseded versions of objects, and deleted nodes waiting in the trash. Log entries behind checkpoints are covered by section 6.7.
- **Where the policy comes from.** The application’s manifest sets the policy for its namespace (section 14.4). The instance, or the account’s plan, MAY override it with a shorter or longer one.
- **No versions.** A manifest MAY state `versions: none`, and that is final: no instance setting or plan can turn versions on. A superseded version is then removed as soon as its successor commits, and a deleted node is removed at once with no trash.
- **Protocol default,** when neither the manifest nor the instance sets one: keep every version for 30 days, then one per day for 1 year, then one per month; keep deleted nodes for 30 days.
- The server MUST NOT remove a head, or a node's only remaining version, unless the node is deleted.
- Moved nodes follow the version policy, not the trash rule.
- Removing a version deletes its record and, if no other version in any space references its manifest, removes the manifest's edges (section 10.4). Its bytes stop counting against quota at once; the chunks are deleted after the grace period.

### 8.6 Owner-confirmed trash deletion

An owner can request early removal of retained versions with `POST /v1/spaces/{space_id}/trash/log`. The body, response and replay rules are those of a regular log append. The authenticated device of the owning person MUST sign the batch. Its `seen_seq` and `seen_head` MUST still equal the current log position. A stale decision fails with `head_conflict`. Before signing again, the client MUST verify the latest tree and expand the remaining selection again. A change to the selected entries, their records or their descendants requires new user confirmation. Unrelated writes do not. Clients MUST NOT fall back to an ordinary log append when this endpoint is unavailable.

The batch names 1 to 64 distinct node tags. Each tag carries one encrypted metadata marker and optionally one tree operation and one tombstone. Each ciphertext MUST be 256 bytes. This bounded deletion is free under section 11.4 even when the daily allowance is exhausted. Ordinary log appends do not get this exemption for markers.

All remaining heads for every targeted tag after applying the batch MUST be tombstones. A surviving content or moved head rejects the whole transaction, including when the request omitted the tombstone for that tag. In the same commit, the server removes the targeted version rows and releases their manifest references under section 8.5. Unrelated retained versions keep their normal policy.

Clients expand folders before submitting the request. They stop at mounts. The encrypted directory keeps a reserved `fsync.trash.discarded` marker (16 random bytes). A metadata operation that sets or clears this field MUST be signed by the owner, target a non-root node and have a tree policy minimum of at least 2 at the batch's keyring position. Otherwise the entire operation has no effect (`Malformed`), including changes to other fields. A tree restore clears the marker independently. Clients hide marked entries from Trash only while directly deleted and every remaining head is a tombstone. A late content head brings the entry back. A live child added under a discarded folder appears as its own Trash root and can be recovered at the space root.

This operation does not erase signed history, document snapshots, other copies, local caches or backups. Object reclamation still follows reference counts and garbage collection.

### 8.7 Replaceable file derivatives

An application can publish up to two regenerable objects per file version. Drive uses slot 0 for a thumbnail with extracted search text and slot 1 for an Office PDF. The signed batch contains a single encrypted application event marker and one space-wide snapshot. Submit it to `POST /v1/spaces/{space_id}/derived/{node_tag}/{version_id}/{slot}/log`. This discloses the slot and the association between two opaque objects. The host cannot read their content. Never put the only copy of user data here.

The server follows the ordinary log checks and replay rules. In the same transaction as a new append, it verifies that the source is a current file version, that the same account signed it, and that the slot is 0 or 1. The server keeps the author with the version record, so truncating the log (section 6.7) does not prevent this. It answers `gone` if an old record names no author and its log row was already truncated. The new snapshot reference replaces the previous reference in this slot. Retention and explicit deletion release both slots with the source version. A superseded, unavailable or removed source causes the attachment to fail without appending. The client drops a definitively refused derivative and continues processing other writes. If the outcome is unknown, it retries the same signed bytes on the same route.

The encrypted application stream is `fsync.derived.{node_id}.{slot}` at version 1. Its sealed index uses `d`, the 32 lowercase hex digits of the node ID, the slot digit and the 64 hex digits of the usual sharing-period token. This grouping lives inside encrypted tree pages. A discard marker removes this node's derivative indexes across sharing periods. Checkpoint leaf edges exclude these optional objects. Readers check the signed author and source version and can regenerate missing previews from the original.

## 9. Views

A view is a named, versioned, deterministic index over a space's nodes and metadata. Every client can build it locally; any member can publish it as an encrypted Prolly tree so others fetch only the pages they need.

### 9.1 View definition

```
ViewDef {
  name        string     // e.g. "byArtist"
  version     u32        // bump on any change to key or filter
  code_hash   [32]       // BLAKE3 of the key/filter function source
  key(node)   -> tuple   // deterministic; no clock, randomness or I/O
  filter(node)-> bool
}
```

- View functions MUST be pure. Two clients running the same `(name, version, code_hash)` over the same cursor MUST produce identical indexes.
- View definitions ship with the application, not in the space. A space MAY record which views it publishes in a `meta` op.

### 9.2 Local views

Clients MUST be able to build every view locally by folding the log (for example into SQLite). This is the only mode required for small spaces such as a music library on a few devices.

### 9.3 Published views

- A member MAY publish a view as a Prolly tree whose node boundaries are chosen by a keyed rolling hash over entry keys, so edits change O(log n) nodes and unchanged nodes are shared between publications.
- Tree nodes are encrypted under `K_view(name, version)` (section 4.3) and stored as chunks.
- A `view` op announces `(name_tag, version, seq, root_manifest_id)`, where `name_tag` is a MAC under STK of the view's name and version, and `seq` is the log position the view reflects.
- Readers fetch the root, then only the pages covering the key range they query, then the manifests and chunks those entries reference. This is the partial-sync path for large Drive spaces.
- A published view is trusted as written by a writer. Readers MAY verify it by rebuilding locally, and MUST rebuild if a check of sampled entries against the log fails.

### 9.4 Not in version 1

Server-side blind indexes (MAC tokens for equality queries) are excluded: they leak query and frequency patterns, and published views cover the same need.

## 10. Storage

Clients upload encrypted chunks; the server verifies each chunk's ID, packs chunks into larger objects, serves them back with ranged reads, and garbage-collects them by refcount. Packing and compaction need no keys.

### 10.1 Staging

- Clients upload chunks to the edge under a quota reservation (section 11), each with an opaque `locality` hint: the node tag of the object it belongs to.
- The server MUST recompute each `chunk_id` from the received bytes and reject a mismatch with `bad_chunk_id`.
- The instance stages chunks until they are packed.
- A staged chunk that no live or pending manifest references is deleted after 7 days.
- A writer MAY ask which of a list of chunk IDs the space already holds and skip uploading those. The answer MUST cover only chunks reachable from that space.

### 10.2 Packs

- Where the blob store is an object store, the packer MUST seal packs of at least 1.5 MB and SHOULD target 8–16 MB. An instance that stores blobs as local files MAY skip packing and store each chunk as a file.
- Chunks with the same locality hint MUST be placed contiguously and in upload order, so reading an object sequentially is one ranged read.
- Pack layout: concatenated chunk ciphertexts, no header. The index lives in the metadata store only.
- Pack lengths MUST be padded to one of a fixed set of size classes.

### 10.3 Ranged reads

1. The client requests chunks by `(space_id, manifest_id, chunk IDs)`, optionally with a segment range per chunk.
2. The edge checks that the session's account is a member of the space, that the space holds a retained op referencing the manifest, and that the manifest has an edge to each chunk.
3. The edge resolves each chunk to `(pack, offset, length)`, coalesces ranges in the same pack separated by gaps under 256 KiB, and issues one `Range` GET per coalesced range. It MUST NOT rely on multi-range requests.
4. The edge streams ciphertext to the client and MAY cache it at the PoP.
5. The client verifies segment tags (section 5.2).

Because chunks are encrypted in 64 KiB segments, a client MAY request a segment-aligned part of a chunk for seeking.

### 10.4 Manifests, edges and garbage collection

A manifest is **pending** until an op that references it commits, then **live**.

1. The writer uploads the manifest's chunks, then registers its edge list, in slices of at most 5,000 edges per transaction. Each transaction MUST check that every chunk exists, increment its refcount with atomic `ADD`, and clear any deletion mark on it; a missing chunk is rejected with `missing_chunk`.
2. When registration is complete, the server checks the edge list against `edges_hash`.
3. The batch containing the referencing op commits in a transaction that also marks the manifest live and increments its reference count.

- A manifest already live in a space of the same owner MAY be referenced by a writer who is a member of both spaces, without re-registering edges.
- A pending manifest that is not made live within 7 days is removed and its edges rolled back.
- When retention removes the last op referencing a manifest, the server deletes its edges and decrements the chunks' refcounts.
- A chunk whose refcount reaches zero is marked for deletion and MUST NOT be physically deleted until 30 days later. A new edge within that window clears the mark.

### 10.5 Compaction

- When less than 50% of a pack's bytes are live, the server rewrites the live chunks into new packs and updates the index transactionally.
- The server SHOULD use `UploadPartCopy` with source ranges where parts reach the 5 MiB minimum, and GET + PUT from in-region compute otherwise.

### 10.6 Keyspace (hosted profile)

| Key | Value |
| --- | --- |
| `(space, "head")` | Current `seq` and head hash |
| `(space, "log", seq, part)` | Batch, in parts of at most 90 KB |
| `(space, "devseq", device_id)` | Last `device_seq` |
| `(space, "keyring", n)` | Keyring entry |
| `(space, "node", node_tag, seq)` | Version record (plain fields) |
| `(space, "manifest", manifest_id)` | Count of retained ops in this space referencing the manifest |
| `(manifest_id, "state")` | Pending or live; total reference count; owner account |
| `(manifest_id, "edge", chunk_id)` | Empty |
| `(chunk_id, "ref")` | Refcount (atomic counter) |
| `(chunk_id, "loc")` | Staging location or pack, offset, length; owner account |
| `(chunk_id, "del")` | Time marked for deletion |
| `(pack_id)` | Size, live bytes |
| `(account, "chain", n)` | Account chain entry |
| `(account, "usage")` | Used bytes, reserved bytes |
| `(account, "writer", space)` | Bytes this account wrote into another account's space |

## 11. Quotas and accounting

The server knows each account's usage exactly, in bytes, without reading content. A space's owner account pays for everything stored in it; owners MAY cap what each collaborator writes.

### 11.1 What counts

- Physical chunk bytes attributed to the space owner, counted once per chunk ID (deduplicated).
- Retained versions and trash, until retention or GC removes them.
- Log bytes in FDB and snapshot objects.
- Pack padding and compaction overhead are absorbed by the service and MUST NOT be counted.

### 11.2 Reservation flow

1. Before uploading, the client requests a reservation for N bytes in a space.
2. In one transaction the server checks `used + reserved + N ≤ limit` for the owner account and, if set, the writer's limit, then records the reservation with a 24-hour expiry.
3. A writer's outstanding reservations in a space MUST NOT exceed 1 GiB, or their remaining limit if lower, so reservations cannot be used to pin the owner's quota.
4. The edge MUST reject any upload whose length exceeds its reservation.
5. On staging acknowledgement, the reservation becomes usage for chunks that are new and is released for the rest.
6. The server SHOULD reconcile usage against S3 Inventory daily and alert on drift.

### 11.3 Collaborators

- Writes by another account's devices into a space count against the space owner's quota and are tracked under `(writer account, "writer", space)`.
- An admin MAY set a per-writer byte limit in the writer's `member` keyring entry.
- Deduplication answers are scoped to the space (section 10.1). Because chunk IDs derive from the space's own dedup key, a writer learns nothing about content outside a space they can already read in full.

### 11.4 Over quota

When an account is over quota: reads MUST continue to work; tombstones and version removals MUST be accepted; other ops under 4 KiB MUST be accepted up to 1 MiB per space per day; all other writes MUST be rejected with `quota_exceeded`.

## 12. Wire protocol

A client holds one long-lived session to the nearest edge over QUIC (HTTP/3 with WebTransport, WebSocket fallback). That one session carries log and keyring traffic for all the client's spaces, and HTTP requests on the same connection carry chunks. All structures are encoded as deterministic CBOR (RFC 8949, section 4.2).

### 12.1 Session

A realtime connection is opened under a session established as in section 14.2.

1. Client sends `HELLO {session_token, client_nonce}`.
2. Edge replies `CHALLENGE {server_nonce}`.
3. Client sends `PROVE {sig}`: a BLAKE3 MAC under the session key over `"fsync connect v1" || client_nonce || server_nonce`, plus the TLS exporter value where the platform exposes it.
4. Edge replies `WELCOME {expires}`. The connection ends when the session token expires unless the client presents a refreshed one.

### 12.2 Log and keyring messages

| Message | Direction | Fields | Response |
| --- | --- | --- | --- |
| `SUBSCRIBE` | C → S | List of `(space_id, seq, keyring_n)` | Backlog as `KEYRING` and `BATCHES`, then live pushes |
| `UNSUBSCRIBE` | C → S | List of `space_id` | — |
| `APPEND` | C → S | `Batch` | `ACK {seq, head}` or `REJECT {code}` |
| `BATCHES` | S → C | `space_id`, list of `(seq, head, Batch)` | — |
| `KEYRING` | S → C | `space_id`, list of `KeyringEntry` | — |
| `KEYRING_APPEND` | C → S | One or more `KeyringEntry`, for one or more spaces, with any batches that must commit with them | `ACK` or `REJECT {code}`; all or nothing |
| `LIVE` | Both | `space_id`, sender device ID, counter, sender's `(seq, head)`, `ct`, MAC | Relayed to subscribed members, not stored |

### 12.3 Storage requests

Reservations, chunk upload, edge registration and reads are defined in section 8 of API reference.

### 12.4 Accounts and spaces

Account chains, enrollment, recovery and space creation are defined in sections 4 and 6 of API reference.

### 12.5 Error codes

| Code | Meaning |
| --- | --- |
| `unauthorized` | Session or signature invalid |
| `not_member` | Account is not a member of the space |
| `not_writer` | Account is not a writer or admin |
| `not_admin` | Keyring entry not signed by an admin |
| `stale_keyring` | Batch signed against an older keyring; re-read and re-sign |
| `bad_device_seq` | `device_seq` does not continue the device's sequence |
| `head_conflict` | A conditional commit found the log head had moved |
| `quota_exceeded` | Owner or writer limit reached (section 11.4) |
| `batch_too_large` | Batch over 1 MiB |
| `reservation_exceeded` | Upload larger than its reservation |
| `bad_chunk_id` | Uploaded bytes do not hash to the stated chunk ID |
| `missing_chunk` | An edge names a chunk the server does not hold |
| `seq_truncated` | Requested position precedes the oldest retained batch; load a checkpoint |
| `suite_rejected` | Structure uses a suite below the space's minimum |
| `wrong_region` | Space is homed elsewhere; response names the region |

## 13. Client API

The reference client is a Rust core with bindings (UniFFI for Swift and Kotlin, wasm for browsers, napi for desktop). Its default surface is local-first and filesystem-shaped: reads come from the local replica, writes apply immediately and sync in the background, and keys, chunks and logs never appear. This section is informative except where it uses RFC 2119 keywords.

### 13.1 Default surface

```ts
const sync  = await Sync.open({ account, dataDir })
const music = await sync.space("music")

const t = await music.put("/lib/a.flac", file, { meta: { artist: "BoC", rating: 5 } })
await t.meta.set("rating", 4)
const stream = t.read({ range: [0, 1 << 20] })

await t.versions()          // version DAG
await t.at(v)               // read a past version
await t.restore(v)
await t.conflicts()         // current heads

music.defineView("byArtist", { v: 1, key: m => [m.artist, m.album] })
music.view("byArtist", { prefix: ["BoC"] }).subscribe(render)

const doc = await drive.doc("/notes/plan", { type: "richtext" })
doc.text.insert(0, "hi")
doc.presence.set({ cursor })
doc.tag("v1.0")

await music.tx(async tx => { /* many writes, one signed batch */ })
await drive.share("/projects/x", { to: aliceId, rights: "write", withHistory: false })
const link = await t.shareLink({ rights: "read" })
await music.pin("/lib", { offline: true })
sync.status.subscribe(s => s.pendingBytes)
```

### 13.2 Requirements

- Every read MUST be served from the local replica when the data is present; missing chunks are fetched on demand.
- Every write MUST be applied locally before it is acknowledged by the server, and queued durably if offline.
- `tx` MUST map to exactly one batch (section 6.3).
- Nodes MUST be addressed internally by `node_id`; paths are a view over the tree and MAY change.
- Concurrent blob writes MUST surface as conflicts, never as silent loss.
- Metadata MAY be typed with a schema per space; schema changes are versioned like views.

### 13.3 Devices and recovery

- `sync.devices.pair()` adds a device through a short code or QR code exchanged over the edge, with the new device's keys signed by an existing device.
- `sync.recovery.export()` produces a recovery key that wraps the account root key.
- `sync.devices.revoke(id)` removes a device from the account and triggers epoch rotation in every space it belonged to.

### 13.4 Lower layers

- `space.registerType(...)`: custom CRDTs or reducers on the raw log.
- `space.log`: append ops and read from a cursor.
- `blobs.put / blobs.get`: content-addressed chunk storage.
- Crypto and key APIs, for auditors and alternative clients.

## 14. Instances, namespaces and sign-in

An instance describes itself in a discovery document, groups spaces by application under reverse-DNS namespaces, and reads each application’s public manifest for its display name, quota and metering. People sign in through OIDC.

### 14.1 Instance discovery

`GET https://<instance>/.well-known/fsync`.json returns JSON with: protocol versions, API and realtime URLs, trusted OIDC issuers, supported suites, limits (maximum batch, chunk and manifest sizes, edge slice size, minimum pack size), regions, and the instance’s **metering keys** (14.5).

### 14.2 Sign-in and sessions

Authentication answers four separate questions: who the person is (OIDC), which device this is (a key proof against the account chain), which application it is (its OAuth client ID and namespace), and what it may do (the space keyring).

- **Issuer.** A person signs in with the authorization code flow and PKCE at an OIDC issuer the instance trusts. The single-node profile bundles a minimal issuer; any profile MAY use an external one.
- **Binding.** The instance binds one OIDC identity (issuer and subject) to one account ID when the account is created.
- **Not a root of trust.** OIDC identifies and bills a person. It never yields keys and never enrolls a device, so a compromised issuer or server cannot read existing data.
- **Session.** The device sends its ID token, account ID, device ID and a nonce. The instance replies with its own nonce and a hybrid KEM ciphertext encapsulated to the device’s `DKem`. The device returns a composite `DSig` signature over `"fsync session v1"`, the instance, account ID, device ID, the ciphertext and both nonces. The KEM’s shared secret becomes the session key. The instance checks that the token comes from a trusted issuer, that the identity is bound to the account, and that the device is current in the account chain. It then issues a session token valid for 1 hour.
- **Requests.** Every HTTP request carries the session token and a BLAKE3 MAC under the session key over the method, path, body hash and a timestamp. The instance never accepts an issuer’s tokens directly.
- **Refresh.** A new session needs a new device signature. The instance MAY require a fresh ID token at most every 30 days.
- **Authorization.** The instance checks the space keyring and the account chain on each request. For an account membership, the device needs a grant for the key the membership names. Section 4.2 also allows a primary holder to read a recoverable app space. Only direct holders can send live updates or act with the account’s full role. Tokens carry no per-space scopes.
- **First sign-in.** With no account bound to the identity, the device creates its keys and the primary account key, writes account chain entry 0, binds the identity, and has the person save the master key (section 4.6).
- **New device.** Sign-in plus an enrollment entry signed by an existing device, approved on the same machine or from another by QR code or short code. Sign-in alone never enrolls a device.
- **Recovery.** The master key lets a new device take the primary key and enroll itself (section 4.6).
- **Reset.** With no device and no master key, the person MAY reset the account: a new chain and new keys, with all earlier data unreadable. A reset has a 7-day waiting period. It notifies every device and the account’s verified email address. Any primary-key holder can cancel it. Suspension puts the reset on hold. When access resumes, the instance MUST allow at least 7 more days for cancellation and notify the owner of the new date. The instance records the reset time against the account.
- **Machine accounts** hold no OIDC identity. They open a session with the device signature alone; the instance checks that the account is registered and not revoked in its owner’s chain.
- **Share links** authenticate read requests on their one space with the bearer token derived from the link secret (section 7.6).
- The verified email claim is used for invitations (section 7.4) and display only.

### 14.3 Namespaces

- A namespace is a reverse-DNS name in lowercase ASCII, at most 253 characters, such as `org.example.music`. It is plaintext in each space’s genesis entry.
- The instance accounts usage per account and per namespace.
- The namespace’s domain is its labels reversed: `org.example.music` belongs to whoever serves `music.example.org`.

* Isolation between applications is a choice, not a property of namespaces: an application is isolated when its device holds only an account key of its own (section 4.2).

### 14.4 Application manifest

The manifest is JSON served at `https://<domain>/.well-known/fsync-app.json`. Serving it over HTTPS from the namespace’s domain proves control of the name.

| Field | Meaning |
| --- | --- |
| `namespace` | MUST equal the namespace being described |
| `name`, `description` | Display strings |
| `logo` | HTTPS URL of an image |
| `homepage` | HTTPS URL |
| `client_ids` | OAuth client IDs of the application |
| `key` | `own` (default) or `primary`: the account key the application asks for at enrollment (section 4.2). `primary` is preselected only with a `grant` that marks the namespace trusted |
| `retention` | The application’s retention policy: versions to keep, or `versions: none`, and days in trash (section 8.5) |
| `quota` | Optional cap on one account’s storage in this namespace |
| `metering` | `account` (default) or `none` |
| `grant` | Grant signed by the instance, required for `metering: none` and for trusted status (14.5) |

```json
{
  "namespace": "org.example.music",
  "name": "Music",
  "description": "Your music library on every device.",
  "logo": "https://music.example.org/logo.svg",
  "metering": "none",
  "quota": "50GiB",
  "grant": { "key_id": "op-2026", "expires": "2027-12-31", "sig": "..." }
}
```

- The instance fetches the manifest, caches it for at most 24 hours, and serves it to clients, so clients never contact the application’s domain.
- A namespace with no reachable manifest still works: clients show the raw name, and metering is `account`.

### 14.5 Quotas and metering

- `metering: account` — usage in the namespace counts against the account’s quota (section 11). A manifest `quota` adds a per-namespace cap.
- `metering: none` — usage in the namespace does not count against the account’s quota.
- A `none` manifest MUST carry a `grant`: a signature by one of the instance’s metering keys over the namespace, the metering mode, the quota and an expiry. The instance MUST verify it and MUST treat a missing, invalid or expired grant as `account`.
- A `none` manifest MUST also carry a `quota`. Any client can claim a namespace, so without a cap an unmetered namespace is free unlimited storage.
- A self-hosted operator signs grants with its own metering key, or MAY disable metering for the whole instance.

* **Trusted status.** The same kind of grant can mark a namespace as trusted, which is what lets its manifest’s `key: primary` request be preselected at enrollment (section 4.2).
* **Plans.** An instance MAY attach quotas and retention to an account’s plan; plan values override manifest values, except `versions: none` (section 8.5).

## 15. Constants, limits and overhead

Above about 100 KB, per-chunk padding dominates storage overhead at roughly 1.6% on average and at most 3.1%; post-quantum costs fall on sharing and signing, not on file content.

### 15.1 Constants

| Constant | Value |
| --- | --- |
| CDC minimum / average / maximum chunk | 256 KiB / 1 MiB / 4 MiB |
| STREAM segment | 64 KiB |
| Maximum manifest | 4 MiB |
| Inline object threshold | 4 KiB |
| Op padding granularity | 256 B |
| Maximum batch | 1 MiB |
| Metadata value part (hosted profile) | 90 KB |
| Live message interval | 50–100 ms |
| Maximum interval between durable batches while editing | 1 s |
| Live op lifetime | 5 s |
| Minimum / target pack | 1.5 MB / 8–16 MB |
| Range coalescing gap | 256 KiB |
| Edges per transaction (hosted profile) | 5,000 |
| Unreferenced staged chunk and pending manifest lifetime | 7 days |
| GC grace period | 30 days |
| Compaction threshold | 50% live bytes |
| Reservation expiry / per-writer outstanding cap | 24 hours / 1 GiB |
| Session token lifetime | 24 hours |

### 15.2 Per-object overhead

Assumes 1 MiB average chunks and one version op per object.

| Object size | Overhead | Dominated by |
| --- | --- | --- |
| 1 KB | \~50% | Padded version op and manifest framing (\~0.5 KB fixed) |
| 100 KB | \~1–3% | Chunk padding |
| 4 MB | \~1.6% average, ≤3.1% | Chunk padding |
| 1 GB | \~1.6% average, ≤3.1% | Chunk padding; segment tags \~0.02% |

### 15.3 Public-key costs

| Event | Cost |
| --- | --- |
| Grant access to one account | \~1.3 KB, whatever its number of devices |
| Epoch rotation | \~1.3 KB per member account, plus one wrap to the parent if mounted |
| Durable batch signature | \~3.4 KB per batch; at most one per second per editing device |
| Live message or request MAC | 32 B |
| Device or account key registration | \~2.0 KB signing public key, \~1.3 KB KEM public key |

## 16. Open questions

- [ ] **API reference.** The API reference tab is a first full draft. It has not been implemented or checked line by line against this tab.
- [ ] **Tree at scale.** Prototype the Prolly-tree reducer of section 7.1 and measure it from 10 million to 1 billion nodes: page size, page reads per operation, checkpoint cost, and the write rate one space’s log sustains.
- [ ] **Chunker details.** Fix the exact universal hash and its test vectors, and check the choice against the full text of Truong et al. (CCS 2025), of which only the abstract and the authors’ summary were read.
- [ ] **Peer-ID checking.** Confirm that a Loro update’s peer IDs and counters can be read and trusted before import, as section 6.8 requires.
- [ ] **Region and instance moves.** Section 3.3 keeps moves possible; the procedure itself (copy order, write pause, redirect lifetime, verification by clients) is still to be written.
- [ ] **Draft pinning.** Which hybrid KEM and composite ML-DSA draft revisions version 1 pins, whether the P-384 hybrids use ML-DSA-65 and ML-KEM-768 or ML-DSA-87 and ML-KEM-1024, and the exact KEM-to-AEAD wrap construction.
- [ ] **Test vectors and encodings.** Merkle leaf and node encoding, CBOR schemas, Prolly page format, canonical document state encoding, and vectors for chunking, chunk encryption and every signature.
- [ ] **Passkey recovery.** Whether and how a passkey may derive the master key’s wrapping secret.

# API reference

The API uses HTTP under `/v1` and one realtime channel. The draft defines 40 core calls in eight areas. This map also lists optional calls that clients discover from the server's limits.

## Pages

| Page | Covers |
| --- | --- |
| Conventions | Base URL, encodings, common types, how a caller authenticates, idempotency, pagination |
| Discovery | The instance document: where the API is, suites, limits |
| Sessions | Opening and closing a session |
| Accounts and recovery | Creating accounts, the account chain, enrolling devices, the master key, reset |
| Namespaces and usage | Application manifests and storage use |
| Spaces and logs | Creating spaces, keyrings, logs, leases, checkpoints, deletion |
| Invitations | Sending, accepting and listing invitations |
| Storage | Reserving quota, uploading and downloading chunks, manifest edges |
| Realtime | The realtime connection, its messages and notifications |
| Errors | The problem document and every error code |

## How a client uses it

1. **Discover.** Fetch the instance document to learn the API URL, issuers, suites and limits.
2. **Sign in.** Send the person to an issuer and get an ID token.
3. **Create or join the account.** A first device creates the account; a later one asks to be enrolled, enrolls itself with a key of its own, or recovers with the master key.
4. **Open a session.** Two calls; every later request carries the token and a MAC.
5. **Find or create spaces.** List the spaces the device can open, or create one from its first two keyring entries.
6. **Sync.** Read each keyring and log from the last verified position, then subscribe on the realtime channel or poll.
7. **Write.** Upload chunks, register the manifest’s edges, and append a batch.
8. **Share.** Add an `invite` keyring entry, deliver the link, and complete the invitation when the invitee accepts.

## Every call

### Discovery and sessions

| Call | What it does |
| --- | --- |
| `GET /.well-known/fsync.json` | Returns the instance document |
| `POST /v1/sessions` | Starts a session for an enrolled device |
| `POST /v1/sessions/{session_id}/prove` | Completes it with the device’s signature |
| `DELETE /v1/sessions/current` | Ends the current session |

### Accounts and recovery

| Call | What it does |
| --- | --- |
| `POST /v1/accounts` | Creates an account at first sign-in |
| `GET /v1/me` | Returns the signed-in account |
| `GET /v1/accounts/{account_id}/chain` | Reads an account’s chain |
| `POST /v1/accounts/{account_id}/chain` | Appends one entry to a chain |
| `POST /v1/enrollments` | A new device asks to be enrolled |
| `GET /v1/enrollments` | Lists requests waiting for approval |
| `GET /v1/enrollments/{enrollment_id}` | The new device polls its request |
| `DELETE /v1/enrollments/{enrollment_id}` | Declines a request |
| `POST /v1/recovery/master-blob` | Fetches the wrapped primary key for recovery |
| `PUT /v1/me/master-blob` | Replaces the wrapped primary key |
| `POST /v1/me/reset` | Starts an account reset |
| `DELETE /v1/me/reset` | Cancels a pending reset |

### Namespaces and usage

| Call | What it does |
| --- | --- |
| `GET /v1/namespaces/{namespace}` | Returns an application’s manifest and what the instance applies from it |
| `GET /v1/me/usage` | Returns the account’s storage use, in total and per namespace |
| `GET /v1/spaces/{space_id}/usage` | Returns each writer’s use of one space |

### Spaces, keyrings and logs

| Call | What it does |
| --- | --- |
| `POST /v1/spaces` | Creates a space |
| `GET /v1/spaces` | Lists the spaces this device can open |
| `GET /v1/spaces/{space_id}` | Returns one space’s current position |
| `GET /v1/spaces/{space_id}/keyring` | Reads a keyring |
| `POST /v1/keyring` | Appends keyring entries to one or more spaces, atomically |
| `GET /v1/spaces/{space_id}/log` | Reads a log |
| `POST /v1/spaces/{space_id}/log` | Appends one batch |
| `POST /v1/spaces/{space_id}/commit` | Optionally appends a batch at a specific log head with any small files it needs |
| `POST /v1/spaces/{space_id}/lease` | Takes a short write lease |
| `GET /v1/spaces/{space_id}/checkpoints` | Lists retained checkpoints and objections |
| `DELETE /v1/spaces/{space_id}` | Deletes a space |

### Invitations

| Call | What it does |
| --- | --- |
| `POST /v1/spaces/{space_id}/invites/{invite_id}/send` | Has the instance email the invitation link |
| `GET /v1/invites/{invite_id}` | Shows the invitee what they are invited to |
| `POST /v1/invites/{invite_id}/accept` | The invitee accepts |
| `GET /v1/spaces/{space_id}/invites` | Lists a space’s invitations and acceptances for its admins |
| `GET /v1/me/invites` | Lists invitations addressed to the signed-in person |

### Storage

| Call | What it does |
| --- | --- |
| `POST /v1/spaces/{space_id}/reservations` | Reserves quota for an upload |
| `POST /v1/spaces/{space_id}/chunks/have` | Asks which chunks the space already holds |
| `PUT /v1/spaces/{space_id}/chunks` | Uploads chunks |
| `POST /v1/spaces/{space_id}/manifests/{manifest_id}/edges` | Registers which chunks a manifest refers to |
| `POST /v1/spaces/{space_id}/chunks/read` | Downloads chunks |

### Realtime

| Call | What it does |
| --- | --- |
| `GET /v1/realtime` | Opens the realtime connection |

## Where the data types are

- Each page defines the request and response bodies of its own calls, next to the call.
- Types used on several pages (`Hex`, `B64`, `Time`, `Bytes`, `Role`, `Metering`, `Page`) are on the Conventions page; `Problem` is on the Errors page.
- `Batch`, `OpEnvelope` and `KeyringEntry` are defined in the Specification tab (6.2, 6.3, 7.3) and carried as CBOR, unchanged.

## Status

The Rust client and server implement this draft. The [encoding rules](docs/impl/decisions/encoding.md) define the signed records. The [test vectors](testvectors/) give examples for other implementations.

# Conventions

The rules every call follows. Each other page describes its calls the same way: what the call does, who may call it, the request body, the response body, an example and the errors it can return.

## Base URL and versions

- The base URL is the `api` value of the discovery document. Every path starts with `/v1`.
- The major version is in the path. Additions that old clients can ignore do not change it, so clients MUST ignore members they do not know.

## Encodings

| Kind of body | Media type | Written on these pages as |
| --- | --- | --- |
| Protocol structures that are signed or encrypted | `application/cbor` | CDDL |
| A stream of such structures | `application/cbor-seq` | CDDL |
| Everything else | `application/json` | TypeScript |

- CBOR is deterministic (RFC 8949, section 4.2). The server stores and returns protocol structures byte for byte.
- In TypeScript, `?` marks a member that may be left out; `null` is written where the member is always present but may have no value.

## Common types

```ts
type Hex = string    // lowercase hex: IDs and hashes
type B64 = string    // base64url without padding: other binary
type Time = string   // RFC 3339, UTC
type Bytes = number  // integer count of bytes
type Role = "reader" | "writer" | "admin" | "owner"
type Metering = "account" | "none"

interface Page<T> { items: T[]; next?: string }
```

## Who may call

Each call states one of these levels.

| Level | Meaning | How the caller proves it |
| --- | --- | --- |
| Public | Anyone | Nothing |
| ID token | A person signed in at the issuer, on a device with no session yet | `id_token` in the JSON body, or the header `FSync-Id-Token` when the body is CBOR |
| Session | An enrolled device with a session | The three headers below |
| Session, with a role | The account has the role and the device holds the membership key. A primary holder may also read recoverable app spaces | The same headers; the server checks the keyring or account chain |
| Link | The holder of a share link | `Authorization: FSync-Link <bearer>` |

```
Authorization: FSync <session_token>
FSync-Timestamp: <unix seconds>
FSync-MAC: <base64url BLAKE3 MAC under the session key>
```

- The MAC covers `"fsync request v1"`, the method, the path with query, the BLAKE3 hash of the body and the timestamp.
- The server rejects a timestamp more than 60 seconds from its clock.
- Tokens carry no per-space scopes. The server decides each request from the space keyring and the account chain.

## Idempotency

- A `POST` that creates something MAY carry `Idempotency-Key`. The server remembers keys for 24 hours and returns the first response again.
- Appending a batch, uploading a chunk and registering edges are idempotent by content and need no key.

## Pagination

List calls take the query parameters `after` and `limit` and return `Page<T>`. `next` is present when more remain; pass it as `after`.

## Rate limits

A limited caller gets `429` with code `rate_limited` and a `Retry-After` header.

## Errors

Every failure is a problem document with a `code`. The Errors page lists every code and its HTTP status.

## Operator functions

Managing plans, issuers and metering keys is instance configuration, not part of this API.

# Discovery

One public document tells a client everything it needs before it can talk to an instance: where the API is, which issuers and cipher suites it accepts, and the limits it enforces.

## `GET https://<instance>/.well-known/fsync.json`

Returns the instance document. A client fetches it once per instance and again when a call fails with `suite_rejected` or a limit error.

**Who may call:** Public.

**Request:** no body.

**Response:** `InstanceDocument`.

```ts
interface SpacePolicy {
  home: "e2ee" | "plaintext"
  allow_e2ee: boolean
  allow_plaintext: boolean
  plaintext_login: boolean
}
interface InstanceDocument {
  versions: string[]
  spaces?: SpacePolicy   // if absent, create encrypted roots only
  api: string
  realtime: string
  profile: "single-node" | "small" | "hosted"
  issuers: string[]
  suites: Suite[]
  regions: string[]
  limits: Limits
  metering_keys: MeteringKey[]
}
interface Suite { id: number; name: string }
interface Limits {
  max_batch_bytes: Bytes
  max_chunk_bytes: Bytes
  max_manifest_bytes: Bytes
  edge_slice: number
  commit_bytes?: number
  edge_batch?: number
  read_batch?: number
  min_pack_bytes: Bytes
}
interface MeteringKey { key_id: string; suite: number; public_key: B64 }
```

| Member | Meaning |
| --- | --- |
| `versions` | Protocol major versions the instance serves |
| `api` | Base URL for every HTTP call |
| `realtime` | URL of the realtime channel |
| `profile` | Deployment profile; informative only |
| `issuers` | OIDC issuers whose ID tokens the instance accepts |
| `suites` | Cipher suites accepted, each with its number and name |
| `regions` | Regions a new space may be homed in |
| `limits` | Values a client must respect; see below |
| `metering_keys` | Public keys that sign manifest grants (specification 14.5) |

**Suites.** Suite 1 is `p384-mlkem768-mldsa65`: ECDH P-384 with ML-KEM-768, ECDSA P-384 with ML-DSA-65, XChaCha20-Poly1305 and BLAKE3 (specification 4.1).

**Limits.** Sizes are in bytes; `edge_slice` is a count.

| Limit | Meaning | Exceeding it |
| --- | --- | --- |
| `max_batch_bytes` | Largest batch the instance commits (specification 6.3) | `batch_too_large` |
| `max_chunk_bytes` | Largest chunk ciphertext accepted on upload: a 4 MiB chunk after framing, padding and segment tags (specification 5.2) | `invalid_request` |
| `max_manifest_bytes` | Largest manifest; larger objects use a root manifest that lists sub-manifests (specification 5.3) | `invalid_request` |
| `edge_slice` | Most chunk IDs in one slice of an edge list (Storage page) | `invalid_request` |
| `commit_bytes` | Optional upper bound on the entire CBOR body for a conditional commit | `invalid_request` |
| `edge_batch` | Optional upper bound on complete manifests per grouped registration | `invalid_request` |
| `read_batch` | Optional upper bound on whole containers per grouped read | `invalid_request` |
| `min_pack_bytes` | Smallest pack the instance seals; `0` when it stores each chunk as a file. Informative: clients never build packs (specification 10.2) | — |

**Example.**

```json
{
  "versions": ["1"],
  "api": "https://sync.example.org",
  "realtime": "https://sync.example.org/v1/realtime",
  "profile": "small",
  "issuers": ["https://sync.example.org/oidc"],
  "suites": [{ "id": 1, "name": "p384-mlkem768-mldsa65" }],
  "regions": ["default"],
  "limits": {
    "max_batch_bytes": 1048576,
    "max_chunk_bytes": 4326434,
    "max_manifest_bytes": 4194304,
    "edge_slice": 5000,
    "min_pack_bytes": 0
  },
  "metering_keys": [
    { "key_id": "op-2026", "suite": 1, "public_key": "..." }
  ]
}
```

**Errors:** none specific.

# Sessions

A session is a one-hour token bound to one device and to a session key agreed through the hybrid KEM (specification 14.2). Opening one takes two calls.

1. The device sends who it is. The server answers with a nonce and a KEM ciphertext that only that device can open.
2. The device signs the exchange with its device key. The server answers with the session token.

From then on the device authenticates every request with the token and a MAC under the session key (Conventions page).

## `POST /v1/sessions`

Starts a session for an enrolled device. The server looks up the device’s KEM public key in the account chain and encapsulates a fresh secret to it.

**Who may call:** Public. A person’s device includes an ID token; a machine account leaves it out.

**Request**

```ts
interface SessionCreateRequest {
  id_token?: string     // omitted by machine accounts
  account_id: Hex
  device_id: Hex
  client_nonce: B64     // 32 random bytes
}
```

**Response**

```ts
interface SessionCreateResponse {
  session_id: string
  server_nonce: B64     // 32 random bytes
  kem_ciphertext: B64   // hybrid KEM encapsulation to the device's DKem
}
```

**Example**

```json
{ "session_id": "s_8f2c", "server_nonce": "...", "kem_ciphertext": "..." }
```

**Errors:** `unauthorized` (bad ID token, identity not bound to this account, or device not current in the chain), `signin_required`, `not_found` (no such account).

## `POST /v1/sessions/{session_id}/prove`

Completes the session. The device decapsulates `kem_ciphertext`; the shared secret, through the KDF, is the session key. It then proves it holds the device signing key.

**Who may call:** Public, within 60 seconds of the first call.

**Request**

```ts
interface SessionProveRequest {
  sig: B64   // composite DSig over "fsync session v1", the instance's api URL,
             // account_id, device_id, kem_ciphertext, client_nonce, server_nonce
}
```

**Response**

```ts
interface SessionProveResponse { session_token: string; expires_at: Time }
```

**Example**

```json
{ "session_token": "...", "expires_at": "2026-12-16T21:00:00Z" }
```

**Errors:** `unauthorized` (signature invalid, or the pending session expired).

## `DELETE /v1/sessions/current`

Ends the session the request was made with. The token stops working at once.

**Who may call:** Session.

**Request and response:** no bodies; the reply is `204`.

## Notes

- **Refresh** is a new session. The instance MAY answer `signin_required` when it wants a fresh ID token, at most every 30 days.
- **Machine accounts** open sessions with the device signature alone. The server checks that the account is registered and not revoked in its owner’s chain.
- **Share links** use no session. A link client sends `Authorization: FSync-Link <bearer>` and may call only the read calls of its one space: keyring, log, checkpoints and chunk reads.
- No classical-only key or signature is involved at any step.

# Accounts and recovery

An account is its chain: a signed, hash-chained list of entries recording its devices and account keys (specification 4.2). The server stores entries, checks who may sign each kind, and never sees a private key. These calls create accounts, read and extend chains, enroll devices, and recover or reset an account.

| Call | What it does |
| --- | --- |
| `POST /v1/accounts` | Creates an account at first sign-in |
| `GET /v1/me` | Returns the signed-in account |
| `GET /v1/accounts/{account_id}/chain` | Reads an account’s chain |
| `POST /v1/accounts/{account_id}/chain` | Appends one entry to a chain |
| `POST /v1/enrollments` | A new device asks to be enrolled |
| `GET /v1/enrollments` | Lists requests waiting for approval |
| `GET /v1/enrollments/{enrollment_id}` | The new device polls its request |
| `DELETE /v1/enrollments/{enrollment_id}` | Declines a request |
| `POST /v1/recovery/master-blob` | Fetches the wrapped primary key for recovery |
| `PUT /v1/me/master-blob` | Replaces the wrapped primary key |
| `POST /v1/me/reset` | Starts an account reset |
| `DELETE /v1/me/reset` | Cancels a pending reset |

## The chain entry

Every chain call carries or returns this structure.

```cddl
ChainEntry = {
  account_id: bstr .size 32,   ; all zero in entry 0
  n:          uint,            ; index; entry 0 creates the account
  prev:       bstr .size 32,   ; hash of entry n-1; all zero in entry 0
  kind:       tstr,            ; see the table below
  body:       bstr,            ; deterministic CBOR of the kind's body
  signer:     bstr .size 16 / "master",   ; a device_id, or the master signing key
  suite:      uint,
  sig:        bstr             ; composite signature over every field above
}
```

| `kind` | `body` | Who may sign |
| --- | --- | --- |
| `create` (entry 0 only) | First device: `device_id`, `dkem_public`, `dsig_public`, `label`. Primary key: `key_id`, `public`. `master_public` | That first device |
| `enroll-device` | `device_id`, `dkem_public`, `dsig_public`, `label`, `client_id`, and `grants`: a list of `(key_id, generation, wrapped_private)` | A holder of every granted key; `master`; or the new device itself when `grants` is empty |
| `add-key` | `key_id`, `public`, `label`, `recoverable`, `wrapped_to_primary` if recoverable, and `grants` to its first holders | Any enrolled device |
| `grant-key` | `key_id`, `generation`, `device_id`, `wrapped_private` | A holder of that key |
| `rotate-key` | `key_id`, new `generation`, new `public`, `grants` to every remaining holder | A holder of that key |
| `remove-device` | `device_id` | A primary-key holder, or the device itself |
| `register-machine` | Machine `account_id`, `label` | A primary-key holder |
| `revoke-machine` | Machine `account_id` | A primary-key holder |
| `master-key` | New `master_public` | A primary-key holder, or `master` |

## `POST /v1/accounts`

Creates the account at a person’s first sign-in. The server stores chain entry 0, which fixes `account_id`, binds the OIDC identity to it, and stores the master blob. After a reset has taken effect, it creates the fresh account.

**Who may call:** ID token, for an identity with no account.

**Request**

```ts
interface AccountCreateRequest {
  id_token: string
  entry: B64         // ChainEntry 0 of kind "create"
  master_blob: B64   // primary key's private half, encrypted under the master key
}
```

**Response**

```ts
interface AccountCreateResponse { account_id: Hex }
```

**Errors:** `unauthorized`, `invalid_request` (identity already has an account, or the entry is malformed).

## `GET /v1/me`

Returns the account the session belongs to.

**Who may call:** Session.

**Response**

```ts
interface Me {
  account_id: Hex
  kind?: "person" | "machine"   // default "person"
  owner?: Hex | null             // account that owns this machine
  issuer: string
  subject: string
  email: string
  plan: string
  created_at: Time
  reset: { requested_at: Time; effective_at: Time } | null
}
```

**Example**

```json
{ "account_id": "9c41...", "issuer": "https://sync.example.org/oidc", "subject": "u_1842",
  "email": "alice@example.org", "plan": "standard",
  "created_at": "2026-11-02T14:10:00Z", "reset": null }
```

## `GET /v1/accounts/{account_id}/chain`

Returns chain entries after index `after`, so a client can verify an account’s devices and account keys: its own, an invitee’s or a collaborator’s. Clients reject a chain shorter than, or diverging from, the one they last saw.

**Who may call:** Session.

**Request:** query `after` (default: from entry 0).

**Response:** a CBOR sequence of `ChainEntry`, in order of `n`.

**Errors:** `not_found`.

## `POST /v1/accounts/{account_id}/chain`

Appends one signed entry. The server checks that `prev` is the current head and that the signer may sign that kind.

**Who may call:** Session. Two cases use an ID token instead, in the `FSync-Id-Token` header, because the device has no session yet: a self-enrollment (`enroll-device` signed by the new device with no grants, together with its `add-key`), and a recovery (`enroll-device` signed by `master`).

**Request:** one `ChainEntry` as the CBOR body.

**Response**

```ts
interface ChainAppendResponse { n: number; hash: Hex }
```

**Errors:** `chain_conflict`, `unauthorized` (signer may not sign this kind), `invalid_request`.

## `POST /v1/enrollments`

A new, signed-in device asks to be enrolled by an existing one. It registers its public keys and the key it would like, and receives a short code to show the person.

**Who may call:** ID token.

**Request**

```ts
interface EnrollmentCreateRequest {
  id_token: string
  device_id: Hex
  dkem_public: B64
  dsig_public: B64
  client_id: string
  namespace: string
  requested_key: "own" | "primary"
  device_label?: string
}
```

**Response**

```ts
interface EnrollmentCreateResponse { enrollment_id: string; code: string; expires_at: Time; account_id?: Hex }
```

**Example**

```json
{ "enrollment_id": "e_51ab", "code": "4827-1930", "expires_at": "2026-12-16T20:15:00Z" }
```

## `GET /v1/enrollments`

Lists the account’s pending requests, so a device that holds the primary key can show them for approval. Approving has no call of its own: it is the `enroll-device` chain entry.

**Who may call:** Session.

**Response:** `Page<Enrollment>`.

```ts
interface Enrollment {
  enrollment_id: string
  device_id: Hex
  dkem_public: B64
  dsig_public: B64
  client_id: string
  namespace: string
  requested_key: "own" | "primary"
  device_label?: string
  code: string
  status: "pending" | "approved" | "declined"
  created_at: Time
  expires_at: Time
}
```

## `GET /v1/enrollments/{enrollment_id}`

How the new device polls for the outcome of its request. Once `approved`, it reads the chain to find its grants and opens a session.

**Who may call:** ID token, in the `FSync-Id-Token` header.

**Response:** `Enrollment`.

## `DELETE /v1/enrollments/{enrollment_id}`

Declines a request.

**Who may call:** Session, primary-key holder.

**Response:** `204`.

## `POST /v1/recovery/master-blob`

Returns the wrapped primary key so a new device can unlock it with the master key (specification 4.6). The server notifies every other device of the account.

**Who may call:** ID token.

**Request**

```ts
interface IdTokenRequest { id_token: string }
```

**Response**

```ts
interface MasterBlob { blob: B64; updated_at: Time; account_id?: Hex }
```

## `PUT /v1/me/master-blob`

Replaces the stored blob, as when a new master key is issued or the primary key is rotated. Sent together with the matching `master-key` or `rotate-key` chain entry.

**Who may call:** Session, primary-key holder.

**Request**

```ts
interface MasterBlobPut { blob: B64 }
```

**Response:** `204`.

## `POST /v1/me/reset`

Starts an account reset, for a person with no device and no master key. The instance sets `effective_at` to 7 days after `requested_at` and notifies every device and the verified email address. A suspended account cannot reset. On restoration, the instance keeps `requested_at`, moves `effective_at` to at least 7 days after restoration and sends the notifications again. The current date is available from `GET /v1/me`. Once the reset takes effect, the identity is unbound, `POST /v1/accounts` creates a fresh account, and the old account’s spaces are deleted 30 days later.

From then on `GET /v1/accounts/{account_id}/chain` with an ID token of that identity fails with `unauthorized` and the `type` `urn:fsync:error:unauthorized:account_reset`. Only this answer proves that the reset took effect. A device MUST NOT delete its keys because the time of a reset has passed or because another call was refused: the reset may have been cancelled, or access may be suspended.

**Who may call:** ID token.

**Request:** `IdTokenRequest`.

**Response**

```ts
interface ResetResponse { requested_at: Time; effective_at: Time }
```

## `DELETE /v1/me/reset`

Cancels a pending reset and notifies every device with `reset_started`. A device reads `GET /v1/me` on that notification, and `reset` is then `null`.

**Who may call:** Session, primary-key holder.

**Response:** `204`.

# Namespaces and usage

A namespace is an application’s reverse-DNS name. The instance fetches each application’s manifest from its domain and applies its quota, metering and retention (specification 14.3 to 14.5). These calls show what the instance knows about a namespace and how much storage is in use.

| Call | What it does |
| --- | --- |
| `GET /v1/namespaces/{namespace}` | Returns an application’s manifest and what the instance applies from it |
| `GET /v1/me/usage` | Returns the account’s storage use, in total and per namespace |
| `GET /v1/spaces/{space_id}/usage` | Returns each writer’s use of one space |

## Shared types

```ts
interface Manifest {
  namespace: string
  name: string
  description?: string
  logo?: string
  homepage?: string
  client_ids?: string[]
  key?: "own" | "primary"
  retention?: Retention
  quota?: string             // e.g. "50GiB"
  metering?: Metering
  grant?: Grant
}
interface Grant { key_id: string; expires: string; trusted?: boolean; sig: B64 }
interface Retention {
  versions: "none" | VersionRule[]
  trash_days: number
}
interface VersionRule {
  keep: "all" | "daily" | "monthly"
  for_days: number | null    // null: without limit
}
```

The protocol default retention is `[{keep: "all", for_days: 30}, {keep: "daily", for_days: 365}, {keep: "monthly", for_days: null}]` with `trash_days: 30`.

## `GET /v1/namespaces/{namespace}`

Returns the manifest as the instance last fetched it, and the values the instance actually applies. Clients use it to show an application’s name and logo without contacting its domain.

**Who may call:** Public.

**Response**

```ts
interface NamespaceInfo {
  manifest: Manifest | null   // null when it could not be fetched
  verified: boolean           // fetched from the namespace's domain and names this namespace
  trusted: boolean            // carries a valid grant of trusted status
  metering: Metering          // effective, after checking the grant
  retention: Retention        // effective, after instance and plan overrides
  fetched_at: Time | null
}
```

**Example**

```json
{
  "manifest": {
    "namespace": "org.example.music",
    "name": "Music",
    "description": "Your music library on every device.",
    "logo": "https://music.example.org/logo.svg",
    "metering": "none",
    "quota": "50GiB",
    "retention": { "versions": "none", "trash_days": 0 },
    "grant": { "key_id": "op-2026", "expires": "2027-12-31", "sig": "..." }
  },
  "verified": true,
  "trusted": false,
  "metering": "none",
  "retention": { "versions": "none", "trash_days": 0 },
  "fetched_at": "2026-12-16T09:30:00Z"
}
```

**Errors:** `invalid_request` (not a valid namespace name). An unknown namespace is not an error: `manifest` is `null` and the effective values are the defaults.

## `GET /v1/me/usage`

Returns the account’s storage. An unmetered namespace has a row but does not count toward the account’s `used`.

**Who may call:** Session. A device that holds only a key of its own sees rows only for namespaces it has spaces in.

**Response**

```ts
interface Usage {
  account: { used: Bytes; reserved: Bytes; quota: Bytes; plan: string }
  namespaces: NamespaceUsage[]
}
interface NamespaceUsage {
  namespace: string
  used: Bytes
  quota: Bytes | null         // null: no per-namespace cap
  metering: Metering
}
```

**Example**

```json
{
  "account": { "used": 12884901888, "reserved": 104857600, "quota": 107374182400, "plan": "standard" },
  "namespaces": [
    { "namespace": "org.example.music", "used": 21474836480, "quota": 53687091200, "metering": "none" },
    { "namespace": "org.example.drive", "used": 12884901888, "quota": null, "metering": "account" }
  ]
}
```

## `GET /v1/spaces/{space_id}/usage`

Returns how many bytes each writer has written into one space, and each writer’s limit.

**Who may call:** Session, admin of the space.

**Response**

```ts
interface SpaceUsage {
  writers: { account_id: Hex; bytes: Bytes; limit: Bytes | null }[]   // null: no per-writer limit
}
```

**Example**

```json
{
  "writers": [
    { "account_id": "9c41...", "bytes": 8589934592, "limit": null },
    { "account_id": "77d0...", "bytes": 1073741824, "limit": 5368709120 }
  ]
}
```

**Errors:** `not_member`, `not_admin`.

# Spaces, keyrings and logs

A space is one log and one keyring (specification 6 and 7). These calls create spaces, read and extend keyrings, read and append to logs, and manage write leases, checkpoints and deletion. `KeyringEntry` and `Batch` are the structures of specification 7.3 and 6.3, carried as CBOR.

| Call | What it does |
| --- | --- |
| `POST /v1/spaces` | Creates a space |
| `GET /v1/spaces` | Lists the spaces this device can open |
| `GET /v1/spaces/{space_id}` | Returns one space’s current position |
| `GET /v1/spaces/{space_id}/keyring` | Reads a keyring |
| `POST /v1/keyring` | Appends keyring entries to one or more spaces, atomically |
| `GET /v1/spaces/{space_id}/log` | Reads a log |
| `POST /v1/spaces/{space_id}/log` | Appends one batch |
| `POST /v1/spaces/{space_id}/commit` | Optionally appends a batch at a specific log head with any small files it needs |
| `POST /v1/spaces/{space_id}/lease` | Takes a short write lease |
| `GET /v1/spaces/{space_id}/checkpoints` | Lists retained checkpoints and objections |
| `DELETE /v1/spaces/{space_id}` | Deletes a space |

## `POST /v1/spaces`

Creates a space from its first two keyring entries: the genesis entry, which fixes `space_id`, namespace and owner, and the entry for epoch 0, which carries the first keys.

**Who may call:** Session.

**Request:** query `region` (optional; one of the discovery document’s `regions`), and a CBOR body.

```cddl
SpaceCreate = [ genesis: KeyringEntry, epoch0: KeyringEntry ]
```

**Response**

```ts
interface SpaceCreateResponse { space_id: Hex }
```

**Errors:** `invalid_request`, `quota_exceeded`, `suite_rejected`.

## `GET /v1/spaces`

Lists spaces where the device holds the membership key. A client that can open app keys through the primary key may also ask for those spaces with `recoverable=true`. They appear as read-only unless the device has its own grant. Older clients can omit this option.

**Who may call:** Session.

**Request:** query `namespace` (optional filter), `after`, `limit`, `recoverable` (optional, default false).

**Response:** `Page<SpaceSummary>`.

```ts
interface SpaceSummary {
  space_id: Hex
  namespace: string
  owner: Hex               // account_id
  parent: Hex | null       // space it is mounted under; null if none
  role: Role
  checkpointer: boolean
  seq: number              // newest log position
  head: Hex                // head hash at seq
  keyring_n: number        // newest keyring index
  keyring_hash: Hex
  oldest_seq: number       // oldest batch still retained
  inventory_at?: number    // protected file listing requested at seq
  region: string
}
```

On servers with shared native imports, this list includes eligible server grants. A space with both a direct grant and a server grant appears once. The direct grant determines the role. The client verifies the signed keyring before displaying a space or using its keys.

**Example**

```json
{
  "items": [
    { "space_id": "a3f1...", "namespace": "org.example.drive", "owner": "9c41...",
      "parent": null, "role": "admin", "checkpointer": true,
      "seq": 1842, "head": "...", "keyring_n": 42, "keyring_hash": "...",
      "oldest_seq": 1001, "region": "default" }
  ],
  "next": "..."
}
```

## `GET /v1/spaces/{space_id}`

Returns one space’s current position, so a client can tell whether it is behind.

**Who may call:** Session or Link. For a link, `role` is `"reader"` and `checkpointer` is `false`.

**Response:** `SpaceSummary`.

**Errors:** `not_member`, `key_not_held`, `not_found`, `wrong_region`.

## `GET /v1/spaces/{space_id}/keyring`

Returns keyring entries after index `after`. Clients verify every entry before using any key from it.

**Who may call:** Session or Link.

**Request:** query `after` (default: from the genesis entry).

**Response:** a CBOR sequence of `KeyringEntry`, in order of `n`, with no envelope.

## `POST /v1/keyring`

Appends keyring entries for one or more spaces, together with any batches that must commit with them, all or nothing. It is how a membership change reaches mounted spaces together, how a removal commits with its epoch entry, how an invitation is created, cancelled and completed, and how promotion commits (specification 7.3 to 7.7). Each entry and batch names its own `space_id`.

**Who may call:** Session, admin of every space named; a checkpointer for `checkpoint` entries; a member for its own `account-key` entry.

**Request:** a CBOR body.

```cddl
KeyringAppend = {
  entries:    [+ KeyringEntry],
  ? batches:  [* Batch],                 ; committed with the entries
  ? lease_id: tstr,                      ; when the caller holds a lease
  ? expect:   { * bstr .size 16 => bstr .size 32 }   ; space_id => head it must still have
}
```

**Response**

```ts
interface KeyringAppendResponse {
  spaces: { space_id: Hex; keyring_n: number; keyring_hash: Hex }[]
  batches: { space_id: Hex; seq: number; head: Hex }[]
}
```

**Example**

```json
{
  "spaces": [ { "space_id": "a3f1...", "keyring_n": 43, "keyring_hash": "..." } ],
  "batches": [ { "space_id": "a3f1...", "seq": 1843, "head": "..." } ]
}
```

**Errors:** `not_admin`, `stale_keyring` (an entry’s `prev` is not the current keyring head), `head_conflict` (a log named in `expect` has moved), `lease_held`, `invalid_request` (a membership change omits a mounted space), `suite_rejected`.

## `GET /v1/spaces/{space_id}/log`

Returns batches after position `after`, in order and with no gaps. With `wait`, the request stays open until a new batch arrives, so a simple client can sync by polling instead of using the realtime channel.

**Who may call:** Session or Link.

**Request:** query `after`, `limit`, and `wait` (seconds, at most 30).

**Response:** a CBOR sequence of `LogRecord`, with no envelope.

```cddl
LogRecord = [ seq: uint, head: bstr .size 32, batch: Batch ]
```

**Errors:** `seq_truncated` (`after` precedes the oldest retained batch; load the newest checkpoint).

## `POST /v1/spaces/{space_id}/log`

Appends one batch. The server applies the commit rules of specification 6.4 and assigns the next position.

**Who may call:** Session, writer.

**Request:** one `Batch` as the CBOR body.

**Response**

```ts
interface LogAppendResponse { seq: number; head: Hex }
```

**Example**

```json
{ "seq": 1843, "head": "..." }
```

**Errors:** `not_writer`, `stale_keyring`, `bad_device_seq`, `batch_too_large`, `lease_held`, `quota_exceeded`, `missing_chunk` (an op references a manifest whose edges are not ready).

## `POST /v1/spaces/{space_id}/commit`

This optional extension lets a writer send a signed change and its files in one request. It also works for a change without a file, such as a row update in a database. A client can use this route when discovery returns a positive `limits.commit_bytes`. If the field is absent or the request does not fit, use the ordinary upload and log calls.

A writer needs a session. Send the normal session headers and compute the request MAC over the complete body. The content type is `application/cbor`. The request uses the following CBOR layout.

```cddl
CommitRequest = [batch: bstr, files: [* CommitFile]]
CommitFile = [manifest: bstr, parts: [* bstr]]
```

The first byte string holds one complete signed `Batch` in its original encoding. Each file holds a manifest and its parts in the order of the manifest’s complete edge list. For a file that fits inside its manifest, send an empty list of parts. Use the same container bytes as for the ordinary chunk upload. The space's confidentiality mode still applies.

The entire body, with CBOR headers, must fit in the smaller of `commit_bytes` and 262144 bytes. Send at most 24 manifests. Each manifest ID must be unique in the request. The total count of manifests and parts cannot exceed 48, even when a part occurs twice. Containers must be nonempty. For each new file the server computes the manifest ID, the part IDs and the hash of the ordered list of part IDs. The signed batch must refer to the same manifest and list. A batch can also refer to a manifest that the writer already staged.

The ordinary log rules apply. The signed `seen_seq` and `seen_head` must also match the current log position for a new write. The server reserves space for any missing objects before it writes them. Before it adds the log entry, it makes sure that the session, permissions, storage location and log position still allow the write. Readers see all the changes in the batch together. If the write stops before publication, the server can reclaim any objects that it saved.

On success the server returns HTTP 200 with the following JSON fields.

```ts
interface CommitResponse {
  seq: number
  head: Hex
  record?: B64
  inventory_at?: number
  account: Usage["account"]
}
```

The position and head identify this batch. The `record` field holds the exact signed batch bytes if the server still has them. The `account` field gives the caller's usage, reserved bytes, quota and plan at the time of the transaction. A guest writer sees their own totals.

Before the client accepts a receipt, it must make sure that the record matches what it sent and that it follows the client's last verified head. Apply the same signature, log and membership rules as for a log read. If the record is missing or inconsistent, read the log and use the normal checkpoint rules. The account totals alone cannot confirm a write.

An [encrypted native space](docs/space-storage.md#encrypted-spaces) can request a file inventory in the receipt or the space summary. Act on `inventory_at` only when it equals the local verified sequence and the heads match. A failed inventory upload delays publication to external storage. The signed write stays committed.

If the reply is lost, retry the same signed bytes and files. For an authorized replay, the server returns the original position and current usage without another charge for storage. If another change advances the log first, the server can return `head_conflict`. Read and verify the log before you reconsider the pending changes. Never send a new signature for a write that might already have succeeded. Normal log and storage errors also apply.

## `POST /v1/spaces/{space_id}/lease`

Takes a write lease on a space for up to 5 seconds. While it is held, other devices’ appends fail with `lease_held`. An admin uses it to finish sharing a folder in a busy space (specification 7.5).

**Who may call:** Session, admin.

**Request:** no body.

**Response**

```ts
interface Lease { lease_id: string; expires_at: Time }
```

**Example**

```json
{ "lease_id": "l_77c0", "expires_at": "2026-12-16T20:30:05Z" }
```

**Errors:** `not_admin`, `lease_held`.

## `GET /v1/spaces/{space_id}/checkpoints`

Lists the checkpoints the server still retains and any objections to them, so a client that is behind knows where it can start and whether a checkpoint is disputed (specification 6.7).

**Who may call:** Session or Link.

**Response**

```ts
interface Checkpoints {
  checkpoints: {
    keyring_n: number        // index of the checkpoint keyring entry
    seq: number
    head: Hex
    manifest_id: Hex         // root of the space's tree at seq
    state_hash: Hex
    signed_at: Time
    objections: { seq: number; account_id: Hex }[]   // log position of each objection op
  }[]
  oldest_seq: number
}
```

**Example**

```json
{
  "checkpoints": [
    { "keyring_n": 40, "seq": 1000, "head": "...", "manifest_id": "...", "state_hash": "...",
      "signed_at": "2026-12-15T08:00:00Z", "objections": [] }
  ],
  "oldest_seq": 1001
}
```

## `DELETE /v1/spaces/{space_id}`

Deletes a space and every space mounted beneath it. The spaces become unreadable at once and are removed after 30 days; until then the owner can ask the operator to restore them.

**Who may call:** Session, owner.

**Request and response:** no bodies; the reply is `202`.

**Errors:** `not_admin`.

# Invitations

People join a space only through an emailed invitation (specification 7.4). The invitation itself is created and cancelled by `invite` keyring entries, sent with `POST /v1/keyring` (Spaces and logs page). The calls here deliver it and carry the invitee’s acceptance back to an admin device, which completes it with a `member` keyring entry.

| Call | What it does |
| --- | --- |
| `POST /v1/spaces/{space_id}/invites/{invite_id}/send` | Has the instance email the invitation link |
| `GET /v1/invites/{invite_id}` | Shows the invitee what they are invited to |
| `POST /v1/invites/{invite_id}/accept` | The invitee accepts |
| `GET /v1/spaces/{space_id}/invites` | Lists a space’s invitations and acceptances for its admins |
| `GET /v1/me/invites` | Lists invitations addressed to the signed-in person |

## Shared types

```ts
type InviteStatus = "pending" | "accepted" | "completed" | "cancelled" | "expired"
// pending: sent, not yet accepted, or the device that accepted has since been removed.
// accepted: waiting for an admin device.
// completed: the member entry is in the keyring.

interface InvitePublic {
  invite_id: Hex
  namespace: string
  namespace_name: string | null   // from the manifest, when verified
  inviter_email: string
  role: "reader" | "writer" | "admin"
  expires_at: Time
  status: InviteStatus
}
```

## `POST /v1/spaces/{space_id}/invites/{invite_id}/send`

Asks the instance to email the link `https://<instance>/invite/{invite_id}` to the address in the `invite` keyring entry. An inviter who delivers the link themselves, with its secret in the URL fragment, does not call this.

**Who may call:** Session, admin of the space.

**Request**

```ts
interface InviteSendRequest { locale?: string }   // language of the email
```

**Response:** `202`, no body.

**Errors:** `not_admin`, `not_found`, `invite_used`, `invite_expired`.

## `GET /v1/invites/{invite_id}`

Returns what the invitation page shows before the invitee signs in. It names the application and the inviter, never the space’s contents.

**Who may call:** Public.

**Response:** `InvitePublic`.

**Example**

```json
{ "invite_id": "5e0b...", "namespace": "org.example.drive", "namespace_name": "Example Drive",
  "inviter_email": "alice@example.org", "role": "writer",
  "expires_at": "2026-12-23T19:00:00Z", "status": "pending" }
```

**Errors:** `not_found`.

## `POST /v1/invites/{invite_id}/accept`

The invitee’s device accepts, naming the account and the account key the space should be wrapped to. The server checks that the session’s verified email equals the invited address, then holds the acceptance for an admin device.

**Who may call:** Session.

**Request:** one `Acceptance` as the CBOR body.

```cddl
Acceptance = {
  invite_id:      bstr .size 16,
  space_id:       bstr .size 16,
  account_id:     bstr .size 32,
  account_key_id: bstr .size 32,
  ? mac:          bstr .size 32,   ; under the link secret, for self-delivered links
  device_id:      bstr .size 16,   ; a device that holds account_key_id
  suite:          uint,
  sig:            bstr             ; composite signature over every field above
}
```

**Response:** `202`, no body. The invitation stays `accepted` until an admin device completes it, or returns to `pending` if the accepting device is removed first.

**Errors:** `invite_email_mismatch`, `invite_used`, `invite_expired`, `key_not_held`.

## `GET /v1/spaces/{space_id}/invites`

Lists the space’s invitations. For each accepted one it returns the signed acceptance, and when the accepting account was created and last reset, so the admin device can verify it and show the warning the specification requires for new or recently reset accounts.

**Who may call:** Session, admin of the space.

**Response:** `Page<InviteAdmin>`.

```ts
interface InviteAdmin {
  invite_id: Hex
  email: string
  role: "reader" | "writer" | "admin"
  with_history: boolean
  expires_at: Time
  status: InviteStatus
  acceptance: {
    account_id: Hex
    account_key_id: Hex
    accepted_at: Time
    account_created_at: Time
    account_reset_at: Time | null
    raw: B64                 // the signed Acceptance, to verify
  } | null
}
```

**Errors:** `not_admin`.

## `GET /v1/me/invites`

Lists invitations addressed to the signed-in person’s verified email, so an application can show them without the link.

**Who may call:** Session.

**Response:** `Page<MyInvite>`.

```ts
interface MyInvite extends InvitePublic {
  space_id: Hex
  confidentiality?: "e2ee" | "plaintext"   // absent on older servers; a hint for choosing the account key
}
```

# Storage

Object content travels as encrypted chunks (specification 5, 10 and 11). The server checks each chunk’s ID, counts its bytes against quota, and serves chunks back to members of the space.

| Call | What it does |
| --- | --- |
| `POST /v1/spaces/{space_id}/reservations` | Reserves quota for an upload |
| `POST /v1/spaces/{space_id}/chunks/have` | Asks which chunks the space already holds |
| `PUT /v1/spaces/{space_id}/chunks` | Uploads chunks |
| `POST /v1/spaces/{space_id}/manifests/{manifest_id}/edges` | Registers which chunks a manifest refers to |
| `POST /v1/spaces/{space_id}/chunks/read` | Downloads chunks |

## Uploading an object

1. Chunk and encrypt the object and build its manifest (specification 5).
2. Ask which chunk IDs the space already holds, and reserve quota for the rest.
3. Upload the missing chunks, the manifest’s own chunk included.
4. Register the manifest’s edge list.
5. Append a batch whose `version` op names the manifest (`POST /v1/spaces/{space_id}/log`).

## `POST /v1/spaces/{space_id}/reservations`

Reserves quota before an upload. The server checks the owner’s quota, the namespace cap and the writer’s limit, and holds the bytes for 24 hours. Bytes not used are released when the upload completes or the reservation expires.

**Who may call:** Session, writer.

**Request**

```ts
interface ReservationRequest { bytes: Bytes }
```

**Response**

```ts
interface Reservation { reservation_id: string; bytes: Bytes; expires_at: Time }
```

**Example**

```json
{ "reservation_id": "r_20d4", "bytes": 52428800, "expires_at": "2026-12-17T20:30:00Z" }
```

Requests can fail with `not_writer`, `quota_exceeded`, `invalid_request` (`bytes` is 0 or over 1 GiB) or `rate_limited` (the writer’s outstanding reservations would exceed 1 GiB).

An upload that is cut off before the server has read all of it keeps its reservation. A temporary error (`unavailable`, `internal` or `rate_limited`) can also leave it open. Honor `Retry-After` and retry the upload with the same reservation so that interruptions do not add up to the cap. If the server answers the retry with `invalid_request` or `reservation_exceeded`, reserve again. Space returns when an upload completes or an old reservation expires. Older servers answer `invalid_request` at the cap.

## `POST /v1/spaces/{space_id}/chunks/have`

Returns which of the listed chunks the space already holds, so the client can skip uploading them. The answer covers only chunks reachable from this space.

**Who may call:** Session, writer.

**Request**

```ts
interface HaveRequest { chunk_ids: Hex[] }   // at most 5,000
```

**Response**

```ts
interface HaveResponse { have: Hex[] }
```

## `PUT /v1/spaces/{space_id}/chunks`

Uploads chunks as a stream. The server recomputes each chunk’s ID from its bytes as it arrives and stops at the first failure. Re-sending a chunk that is already staged is harmless.

**Who may call:** Session, writer.

**Request:** query `reservation`; the body is a CBOR sequence of `ChunkUpload`.

```cddl
ChunkUpload = [
  chunk_id:   bstr .size 32,
  locality:   bstr .size 32,   ; node tag of the object the chunk belongs to
  ciphertext: bstr
]
```

**Response**

```ts
interface UploadResponse {
  staged: Hex[]                              // accepted, in order
  failed?: { chunk_id: Hex; code: string }   // the chunk that stopped the stream
}
```

**Example**

```json
{ "staged": ["61c0...", "0b9e..."], "failed": { "chunk_id": "d412...", "code": "bad_chunk_id" } }
```

**Errors:** as the call’s status when nothing was staged: `not_writer`, `reservation_exceeded`, `bad_chunk_id`, `invalid_request` (a chunk over `max_chunk_bytes`).

## `POST /v1/spaces/{space_id}/manifests/{manifest_id}/edges`

Registers the manifest’s edge list, the ordered IDs of every chunk it refers to, in slices. The server needs it to count references for garbage collection; it cannot read the manifest itself. When the last slice arrives, the server checks the whole list against `edges_hash`.

**Who may call:** Session, writer.

**Request**

```ts
interface EdgesRequest {
  offset: number        // index of the first ID in this slice
  chunk_ids: Hex[]      // at most limits.edge_slice
  final: boolean        // true on the last slice
  edges_hash?: Hex      // required when offset is 0
}
```

**Response**

```ts
interface EdgesResponse { state: "pending" | "ready"; received: number }
```

**Example**

```json
{ "state": "ready", "received": 1024 }
```

**Errors:** `missing_chunk`, `invalid_request` (the list does not match `edges_hash`, or a slice is out of order).

A manifest that is already live in another space of the same owner, of which the writer is also a member, needs no upload and no edges; the batch may reference it directly. A manifest left pending for 7 days is removed.

## `POST /v1/spaces/{space_id}/chunks/read`

Downloads chunks of one manifest. The server checks that the space holds an op referencing the manifest and that the manifest has an edge to each chunk. Segment bounds select 64 KiB segments inside a chunk, for seeking.

**Who may call:** Session or Link.

**Request**

```ts
interface ReadRequest {
  manifest_id: Hex
  via?: Hex[]   // path of parent manifests, up to 64 IDs
  chunks: {
    chunk_id: Hex
    first_segment?: number   // default 0
    last_segment?: number    // default: the chunk's last segment
  }[]
}
```

**Response:** a CBOR sequence of `ChunkRead`, in request order. In the hosted profile the server MAY answer `307` to a short-lived URL for large reads.

```cddl
ChunkRead = [ chunk_id: bstr .size 32, ciphertext: bstr ]
```

**Errors:** `not_member`, `key_not_held`, `not_found` (manifest not referenced by this space, or no edge to a chunk).

## Optional small file transfers

These extensions reduce round trips for a selection of files in a single space.
Discover each independently. If a limit is absent or less than two, use the
ordinary single-manifest operation. Both modes use the same stored objects,
commitments and client verification rules. The groups exist only in transit.

### `POST /v1/spaces/{space_id}/manifests/edges`

A writing session can register 1 through `min(edge_batch, 24)` distinct
manifests together. Each entry supplies the complete ordered list and its
commitment as for a final slice at offset zero. Each list must fit
`edge_slice`, and the sum across the request must fit 256 references, counting
repeats. Use sliced registration for larger lists.

```ts
interface EdgeBatch {
  items: { manifest_id: Hex, chunk_ids: Hex[], edges_hash: Hex }[]
}
interface EdgeBatchResult {
  items: { state: "ready", received: number }[]
}
```

The server validates and commits the group in one transaction. Each response
entry acknowledges the corresponding input in order. A missing chunk or
invalid list rolls back the whole request. The client may register each
manifest separately to identify missing chunks and stage them again.

### `POST /v1/spaces/{space_id}/chunks/read-batch`

A session or share link can request 1 through `min(read_batch, 24)` whole
containers. Each manifest must be referenced directly by the space. Its
`chunk_id` selects the manifest itself or a direct edge. Use the ordinary
read for segment bounds and indirect manifest paths.

```ts
interface ReadBatch {
  reads: { manifest_id: Hex, chunk_id: Hex }[]
}
```

The server checks space access and every pair in one metadata snapshot before
opening any data. A missing reference fails the request with `not_found`.
The aggregate stored payload must fit 8 MiB, including repeats, or the server
returns `batch_too_large`. The response is a CBOR sequence with exactly one
`ChunkRead` per input, in order. Clients check the shape, order and total
length and verify each container against its own reference before use.
Discard an incomplete or malformed response. Clients may fall back to
individually authorized reads after `not_found`, `batch_too_large`, a
transport or server failure, or a malformed group. Bound concurrent
retries and honor cancellation. A failed group never grants access to a
member of that group.

## Optional shared object references

The `shared-refs/1` extension lets one canonical object have independent
collection links. The [application guide](docs/impl/references.md) includes a
runnable example. This extension has separate discovery limits and routes
from the draft calls. Omitting it retains ordinary private replication.

### Negotiation and consent

A server advertises `limits.shared_refs = 1` for indexed relationships.
`shared_ref_grants = 1` additionally allows read grants. `shared_ref_batch`
is the maximum number of import rows, at most 32. `shared_ref_pages = 1`
permits repeated records within a feed page. Keep `shared_ref_additions = 2`
for readers that require completed key delivery and compare this field
with exactly 2. With that option enabled, `shared_ref_preparing = 3`
advertises the highest follow wrapper that accepts links awaiting delivery.
Use the highest mutually supported version. Readers may also accept
`shared_ref_additions = 3` from the first version 3 servers.
`shared_ref_query = 1` enables comparisons. A missing option confers no support. Reject unsupported versions,
unknown command tags and undeclared clear fields. Require a separate explicit
owner decision before disclosing a graph or expanding a declaration.

A library has one origin, owner, namespace, source space, confidentiality
mode and signed enrollment digest. That enrollment commits to the migration
and retention interval. Pin these facts independently of the server's search
results. All audience spaces must have that owner, namespace and mode.
Membership in one album never confers membership in another.

An endpoint is a random library-local 16-byte alias and a lifetime starting
at one. A link binds its own random alias, the declaration, both endpoint
lifetimes, the audience, the approved revision and attributes. At most one
live link may connect that pair of lifetimes under a declaration. The service
can correlate the graph, activity, key distribution and memberships even
when payloads are encrypted.

A declaration can expose at most 16 named integer fields. Field IDs are
opaque. Each signed field specifies its bounds and either equality or
ordered comparison. Values are optional, sorted by ID and unique. Reject
unknown fields and out-of-range operands. Search on protected attributes
runs locally. Withdrawing a declaration invalidates its links. Previous
disclosure cannot be reversed.

### Operations and access

Use canonical FS-CBOR fixed-length arrays in the field order of the
[record definitions](crates/fsync-proto/src/references/mod.rs). The request
limit is 65,536 bytes including framing. Descriptor and attribute bodies
are limited to 32,768 and 8,192 bytes respectively. Store file data through
the source space's object pipeline.

```text
Signed    = [Statement, signature]
Statement = [minimum, library, author, operation, policy, expires_ms, action]
action    = [tag, body]
Receipt   = [operation, record, policy, cut, existing]
```

The device signs the complete statement in the reference-operation domain.
The author, deadline, relation authority, policy head and any previous
revision must be valid at acceptance. A commit records the event, receipt,
access changes and index updates atomically. The per-library event position
is `cut`. Access changes also advance the policy head. Replaying an accepted
operation in its original scope is idempotent. Changing its body under the
same ID fails. A stale head requires rechecking rights. A stale revision
requires an application conflict decision. A dead lifetime cannot receive
edits.

An index link confers no read access. An authorized source owner, an
independent current grant or a current-read link through an authorized
audience permits a current object read. Readers need a live source and
object, and the specific grant or association and its authority must still
be live. Check each path independently. Removing the last path denies the
read even before asynchronous cleanup. Removing one path invalidates its
album-specific attributes even if a different path still allows the object.
Neither path implies canonical edit authority.

A source tombstone ends the object lifetime at commit. Cleanup can prune
both indexes in bounded transactions. A restore within retention must start
a fresh, private lifetime. A stale link, page or retry cannot revive a
retired grant. Measure retention from the recorded deletion. If the clock
reads earlier than the deletion, no time has passed: a restore is allowed
and a purge is not.

An object holds one storage reference for each distinct manifest it has
ever named, including manifests replaced by a later revision. Only `Purge`
or deleting the source space releases them. A replaced manifest cannot be
read through this API.

Return `gone` when the owner names an audience space which was deleted,
including one that this library never used. Link attributes are written by
contributors, and the service cannot check whether a protected body opens.
A reader must verify the signed record, report a body that fails to open as
malformed for that link alone, and keep its digest in the coverage. A key
that is not available yet is a different state. The owner copies malformed
bytes unchanged when renewing attributes for a new epoch. A contributor
must sign with an account chain no shorter than the length recorded in the
current membership.

### Endpoints

All calls below use authenticated session `POST /v1/references/{operation}`.
A cursor, link ID, object pointer or membership archive is never a bearer
credential. Successful responses use `Cache-Control: private, no-store`.
Requests and replies are FS-CBOR except for the byte response from `fetch`.
See the [delivery](crates/fsync-proto/src/references/delivery.rs),
[feed](crates/fsync-proto/src/references/feed.rs) and
[query](crates/fsync-proto/src/references/query.rs) records for exact arrays.

| Operation | Request → response | Purpose |
| --- | --- | --- |
| `commit` | `Signed → Receipt` | Apply a single signed command. |
| `commit-batch` | `[Signed…] → [Receipt…]` | Admit a bounded import with one operation ID per row. |
| `withdraw-link` | `WithdrawLink → Withdrawal` | Reconcile a cancelled link whose original acknowledgement was lost. |
| `locate` | `Locate → Signed?` | Recover the source owner's signed enrollment. |
| `history` | `History → Journal` | Resume the publisher's ordered history. |
| `archive` | `Archive → EvidencePage` | Recover signed keyring evidence for a closed audience. |
| `inspect` | `Inspection → Readiness` | Check whether publication material is present. |
| `deliver` | `Delivery → Receipt` | Supply committed key material after admission. |
| `deliver-batch` | `DeliveryBatch → Receipt` | Supply up to 32 openings for one publication. |
| `deliver-links` | `[Delivery…] → [Receipt…]` | Supply openings for distinct admitted links. |
| `attest` | `Attest → Receipt` | Publish audience proofs for a signed checkpoint. |
| `follow` | `Follow → Page` | Resume a snapshot or delta over the authorized collections. |
| `compact` | `Follow → Page` | Start a replacement using a still-valid completed subscription. |
| `acknowledge` | `Acknowledge → Acknowledged` | Acknowledge a persisted page. Repetition is safe. |
| `query` | `SelectLinks → LinkPage` | List or count visible links for one relation and collection lifetime. |
| `current` | `ReadCurrent → Current` | Resolve an exact current revision and its delivery state. |
| `fetch` | `Fetch → bytes` | Authorize and read a manifest or container range. |

### Delivery and coverage

Publish committed openings only after verifying the signed history at
admission. The publisher checks authority again before releasing staged
material. If access changed, update distribution for the current audience
before retrying. A still-authorized reader can be waiting for keys. A
current-read grant covers future members of its audience, without granting
historical revisions. The service rechecks authority before returning file
bytes. Revocation cannot erase past observations or previously saved copies.

A feed page is bound to the library, filter, principal and device. The
minimum requested page budget is 1,024 bytes. The server caps the budget at
1 MiB. Request a larger budget if the next indivisible record cannot fit.
Only clients that negotiated page references may send `FollowWithReferences`
to `follow` or `compact`. Expand its aliases within that same page.

Verify signatures and consecutive parts. Persist the page with its cursor
before acknowledgement. With `shared_ref_pages = 1`, a successful
`FollowWithReferences` on `follow` also acknowledges the supplied cursor,
including on an idle response. This lets a reader resume after a lost
receipt. Use explicit acknowledgements for older peers and before
`compact`, which starts a new window. Repeated acknowledgements are safe.
A `catch_up` page requires the closing delta.
A cursor lasts 24 hours, or until a membership it relies on expires. While
a completed reader keeps polling, the service can authorize every audience
again and extend this limit by sending a delta, possibly without rows.
When the server can rule out a change to the reader's audiences, it can
advance the policy head with a delta. For example, deleting a photo shared
with two groups need not restart a snapshot for a reader in neither group.
Keep the previous complete view until the delta finishes. Membership
changes and policy withdrawals still apply to everyone. If the server
cannot establish which groups a deletion affects, it requires a new
snapshot.
Expose a replacement only at `done`. After an access invalidation suspend
the affected projection. A missing row is never an instruction to delete a
source object. Checkpoint verification requires an expected audience set,
the signed commitment and evidence for the projected records at that cut.
An otherwise valid partial projection is provisional. Even complete
coverage at one cut cannot prove that an isolated reader has the newest
head.

### Adding links to a complete view

A reader with a complete view, a current cursor and both page options
may send `FollowWithReferences` version 2 or 3 to `follow` if both sides
support that version. The nested `Follow.minimum` stays at 1. The server
may then return an ordinary page or `AddedLinks` (kind 4). Never send
kind 4 for a plain request, version 1 or `compact`. If an older server
rejects the wrapper as an invalid request during a rollout, retry once
at version 1 with the same cursor.

An `AddedLinks` page starts at the reader's last complete cut. It has
`part = 0`, `done = true` and `catch_up = false`. It covers 1 to 32 new
links, one per object, in at most 65 successive journal events. The
remaining events may only create private objects or record checkpoints.
The server checks the entire interval and any intervening deliveries.
Every link must match the filter and pass the usual access checks. The
whole batch, including any new proofs, must fit one page. If any link is
hidden or fails these checks, use a snapshot. Never send a prefix as a
finished batch. A renewal due at this cut must check the full subscription
before extending the cursor. If that needs more than one scan, use a
snapshot.

For version 2, also use a snapshot if any link lacks required key
material. Version 3 may deliver that link as `Preparing`. Verify all of
its statements before committing the page. Withhold unavailable content
and dependent rows until ordinary delivery makes them available. A key
for the same signed revision on another live path remains usable.
Delivery advances the publication position even without a new journal
event.

Verify each path as usual, including the complete signed object revision.
Allow only new link IDs into existing collections. Require the same
audience keys and unchanged revisions for objects already in the view.
Reject direct grants, collection edits, caption edits and repeated objects.
Paths arrive in object order. Order their approvals by the sequence in
each signed statement. Starting with the previous policy head, require
each approval to name the exact current head, then advance it with that
statement's digest. Require the final head to equal the page's policy
head. Apply these checks on local replay too. Commit all rows and the
cursor together. The chain accounts for access changes. Only a fresh
checkpoint with matching proofs can certify complete coverage.

### Collection queries

A query specifies a single cut, collection lifetime and declaration.
A predicate compares one disclosed value for equality or an inclusive
ordered range. Missing values do not match. V1 restricts index-only queries
to the owner. Other authenticated readers require a live current-read
relation and current access to the named audience. Choose a fixed `limit`
of 1 through 2,048 candidates per page. Scan in object ID and incarnation
order, omitting dead lifetimes. Count mode omits all link IDs. Continue
until the cursor is absent even if a page has no matches. Each opaque
continuation binds the exact selection, limit, account and device. It
expires five minutes after issuance. A successful page with more candidates
issues a fresh continuation.

Each page rechecks access. Reject a future cut, an intervening
library-wide change, or an access or object lifetime change in the selected
audience. Filtered queries also restart on a change to the disclosed fields
of this relation in the selected collection. A title edit, a private caption
edit, a link in a different audience or a checkpoint can leave the selection
at the requested cut valid. Never join pages across cuts or return an
unchecked partial count. After a policy or cursor error, refresh the
authorized view and restart. Compare results against the owner's verified
history or a fully covered reader view.

# Realtime channel

One long-lived connection carries every space a device follows: new batches and keyring entries pushed as they commit, appends, and live editing. Live editing exists only here; everything else on the channel can also be done over HTTP.

## Connection

- **Transport.** WebTransport over HTTP/3 at the discovery document’s `realtime` URL, or WebSocket with subprotocol `fsync.v1`.
- **Framing.** Each message is a CBOR array. A request’s `id` is echoed in its reply; server pushes use `id` 0.
- **Keepalive.** Either side sends `PING` every 30 seconds; a connection silent for 90 seconds is closed.

```cddl
Message = [ type: tstr, id: uint, body: any ]
```

## Handshake

The connection is opened under an existing session (Sessions page). Until `WELCOME`, the server accepts nothing else.

| Step | Message | Direction | Body |
| --- | --- | --- | --- |
| 1 | `HELLO` | C → S | `Hello` |
| 2 | `CHALLENGE` | S → C | `Challenge` |
| 3 | `PROVE` | C → S | `Prove` |
| 4 | `WELCOME` | S → C | `Welcome` |

```cddl
Hello     = { session_token: tstr, client_nonce: bstr .size 32 }
Challenge = { server_nonce: bstr .size 32 }
Prove     = { mac: bstr .size 32 }   ; BLAKE3 MAC under the session key over
                                     ; "fsync connect v1", client_nonce, server_nonce
Welcome   = { expires: tstr }        ; when the session token expires
```

## Messages

| Message | Direction | What it does | Body | Reply |
| --- | --- | --- | --- | --- |
| `SUBSCRIBE` | C → S | Starts following spaces from given positions | `Subscribe` | Backlog as `KEYRING` and `BATCHES`, then pushes |
| `UNSUBSCRIBE` | C → S | Stops following spaces | `Unsubscribe` | — |
| `APPEND` | C → S | Appends one batch, as `POST .../log` does | `Batch` | `ACK` or `REJECT` |
| `KEYRING_APPEND` | C → S | As `POST /v1/keyring` does | `KeyringAppend` | `ACK` or `REJECT` |
| `BATCHES` | S → C | Delivers committed batches | `Batches` | — |
| `KEYRING` | S → C | Delivers new keyring entries | `Keyring` | — |
| `LIVE` | Both | Carries provisional edits and presence | `Live` | Relayed to the space’s other subscribers, never stored |
| `NOTIFY` | S → C | Hints that something changed | `Notify` | — |
| `PING`, `PONG` | Both | Keepalive | none | `PONG` |

```cddl
Subscribe   = { spaces: [+ [ space_id: bstr .size 16, seq: uint, keyring_n: uint ]] }
Unsubscribe = { spaces: [+ bstr .size 16] }
Ack         = { ? seq: uint, ? head: bstr .size 32 }
Reject      = { code: tstr, * tstr => any }      ; as a Problem (Errors page)
Batches     = { space_id: bstr .size 16, records: [+ LogRecord] }
Keyring     = { space_id: bstr .size 16, entries: [+ KeyringEntry] }
Live        = {
  space_id:  bstr .size 16,
  device_id: bstr .size 16,
  counter:   uint,                 ; increases by one per message from this device
  seq:       uint,                 ; the sender's verified log position
  head:      bstr .size 32,        ; and its head hash, for fork detection
  ct:        bstr,                 ; ops or presence, encrypted under K_live
  mac:       bstr .size 32         ; BLAKE3 MAC under the sender's live key
}
Notify      = { kind: tstr, ref: tstr }
```

`LogRecord`, `KeyringAppend`, `Batch` and `KeyringEntry` are defined on the Spaces and logs page and in the specification.

## Rules

- **Order.** Within a space, batches arrive in `seq` order with no gaps. After a reconnect the client subscribes again from the last position it verified.
- **The position in `SUBSCRIBE`** is what the truncation floor records for the device (specification 6.7).
- **Live messages are provisional.** A client never persists them, and discards them when the durable batch containing the same ops arrives or after 5 seconds. A live MAC shows the sender is a member of the space, not which member (specification 6.6).
- **Session expiry.** The connection ends when the session token expires unless the client sends a new `HELLO` with a refreshed token.

## Notifications

A notification is a hint to fetch over HTTP, never a source of truth.

| `kind` | `ref` | Fetch |
| --- | --- | --- |
| `enrollment_requested` | `enrollment_id` | `GET /v1/enrollments` |
| `invite_received` | `invite_id` | `GET /v1/me/invites` |
| `invite_accepted` | `invite_id` | `GET /v1/spaces/{space_id}/invites` |
| `space_added` | `space_id` | `GET /v1/spaces/{space_id}` |
| `spaces_changed` | Empty string | `GET /v1/spaces` to refresh access to server imports |
| `reset_started` | `account_id` | `GET /v1/me` |
| `master_blob_fetched` | `account_id` | `GET /v1/me` |
| `checkpoint_objection` | `space_id` | `GET /v1/spaces/{space_id}/checkpoints` |

# Errors

Every failed call returns an RFC 9457 problem document as `application/problem+json`. Clients act on `code`, never on `title` or `detail`. A client that does not know the kind in `type` handles the error by its `code`.

```ts
interface Problem {
  type: string               // urn:fsync:error:<code>, or urn:fsync:error:<code>:<kind> for a more specific reason
  title: string
  status: number
  code: string
  detail?: string
  retry_after?: number       // seconds; with lease_held and rate_limited
  keyring_n?: number         // with stale_keyring: the current keyring length
  seq?: number               // with head_conflict and bad_device_seq: the current value
  oldest_seq?: number        // with seq_truncated
  region?: string            // with wrong_region
  api?: string               // with wrong_region: the base URL to use
}
```

```json
{ "type": "urn:fsync:error:stale_keyring", "title": "Keyring has advanced",
  "status": 409, "code": "stale_keyring", "keyring_n": 42 }
```

| Code | HTTP | Meaning | What the client does |
| --- | --- | --- | --- |
| `invalid_request` | 400 | Malformed body, parameter or structure, or a limit exceeded | Fix the request |
| `unauthorized` | 401 | Token, MAC or device signature invalid | Open a new session |
| `signin_required` | 401 | A fresh ID token is needed | Sign in again |
| `not_member` | 403 | Account is not a member of the space | Stop |
| `key_not_held` | 403 | The device lacks the grant this action requires | Use a device that holds the membership key |
| `not_writer` | 403 | Account is not a writer or admin | Stop |
| `not_admin` | 403 | Needs an admin, or the checkpoint role | Stop |
| `invite_email_mismatch` | 403 | Signed-in email differs from the invited address | Sign in with the invited address |
| `quota_exceeded` | 403 | Owner, namespace or writer limit reached | Free space or tell the person |
| `not_found` | 404 | No such resource, or not visible to this caller | Stop |
| `stale_keyring` | 409 | Batch signed against an older keyring | Re-read the keyring, re-sign |
| `bad_device_seq` | 409 | `device_seq` does not continue the device’s sequence | Re-read the log, re-sign |
| `head_conflict` | 409 | A conditional commit found the log head had moved | Re-read and retry, or take a lease |
| `policy_changed` | 409 | A shared reference operation used an outdated access policy | Refresh membership and recheck access before retrying |
| `revision_conflict` | 409 | A reference update targeted an earlier revision | Reconcile the current revision with the local edit |
| `chain_conflict` | 409 | Account chain entry does not extend the current head | Re-read the chain, re-sign |
| `lease_held` | 409 | Another device holds a write lease | Retry after `retry_after` |
| `invite_used` | 409 | The invitation was already accepted or cancelled | Stop |
| `invite_expired` | 410 | The invitation has expired | Ask for a new one |
| `gone` | 410 | A referenced incarnation has retired | Stop using that incarnation, including after a restore |
| `cursor_expired` | 410 | A reference cursor can no longer resume the requested view | Restart the query, or suspend an expired feed and fetch a new authorized snapshot |
| `seq_truncated` | 410 | Requested position precedes the oldest retained batch | Load the newest checkpoint |
| `batch_too_large` | 413 | Batch over `max_batch_bytes` | Split it |
| `reservation_exceeded` | 413 | Upload larger than its reservation | Reserve more |
| `wrong_region` | 421 | Space is homed elsewhere | Repeat against `api` |
| `bad_chunk_id` | 422 | Uploaded bytes do not hash to the stated chunk ID | Re-encrypt and re-send |
| `missing_chunk` | 422 | An edge names a chunk the server does not hold | Upload it |
| `suite_rejected` | 422 | Structure uses a suite below the space’s minimum | Upgrade |
| `rate_limited` | 429 | Too many requests | Retry after `Retry-After` |
| `internal` | 500 | The server failed. The outcome is unknown | Back off, then repeat the same request |
| `unavailable` | 503 | Temporarily unavailable, for example at capacity or while the identity provider does not answer. Says nothing about the credentials | Repeat the same request after `Retry-After` |

Over the realtime channel, a `REJECT` message carries the same `code` and the same extra members.
