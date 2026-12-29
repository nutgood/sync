# Encoding decisions (`fsync-proto`: codec and protocol structures)

Status: design contract for milestone 1. Owner: encoding area. Cite sections as `E-<n>[.<m>]`.
Normative words as in spec 1.4. "Spec" is `PROTOCOL.md` sections 1-16;
"API" is its "API reference" half. Where this file and the spec disagree, E-17 lists the
disagreement and the resolution; code follows this file.

Contents: E-1 scope · E-2 CBOR profile and codec · E-3 conventions for preimages, hashes and
signing inputs · E-4 identifiers · E-5 account chain · E-6 keyring · E-7 op envelope · E-8 op
`plain` fields · E-9 op payloads (inside `ct`) and padding · E-10 batch, Merkle root, log head ·
E-11 invitations and acceptance · E-12 live messages · E-13 realtime frames · E-14 other API CBOR
bodies, session and request MACs, manifest grants · E-15 JSON encodings · E-16 Rust API of
`fsync-proto` · E-17 spec issues · E-18 dependencies on other areas · E-19 worked examples
and test vectors · E-20 context strings introduced here · E-21 shared verification state
machines (account chain, keyring, batch, plain).

Cryptographic byte layouts (KEM-wrap and symmetric-wrap associated data, session proof,
request and connect MACs, live-message crypto, master blob, link bearer hash, acceptance MAC
key) are owned by crypto.md and are **normative byte for byte** there; this file names the
crypto.md variant or function to use and never builds those bytes itself.

---

## E-1 Scope

This file pins, for every structure the server or a client signs, hashes, encrypts, or sends:

- the byte encoding (deterministic CBOR, E-2) and the exact CDDL (field names, types, sizes);
- the exact preimage of every hash, MAC, signature and AEAD associated data that is built from
  protocol structures (E-3);
- the validity rules a decoder MUST enforce, split into layers (E-2.8).

Out of scope here (owned elsewhere, see E-18): the internals of primitives (composite
signature byte format, KEM wrap construction, KDF derivations) in `crypto.md`; chunk format,
manifest body and edge-list *contents* in `chunker.md`; Prolly page format, `tree`/`meta` op
bodies and node records in `prolly-tree.md`; server and client state machines in `server.md` /
`client.md`.

---

## E-2 CBOR profile ("FS-CBOR") and codec

### E-2.1 Decision: hand-written codec, no CBOR crate

`fsync-proto` contains its own CBOR encoder and strict decoder in module `codec`
(~600 lines plus tests). No CBOR crate is a dependency.

Rationale:

- `ciborium` 0.2 does not emit canonical output by itself (map order follows the serializer),
  and its decoder accepts non-shortest integers, indefinite lengths, duplicate keys and tags.
  Hashes and signatures over such input would be ambiguous.
- `minicbor` derive encodes maps with integer keys only (`#[n(i)]`), which contradicts the
  API's text-keyed CDDL (`ChainEntry`, `Acceptance`, realtime frames), and its decoder does not
  reject non-canonical input either.
- The subset we need (E-2.2) is small. A hand-written codec gives one exact rule set for both
  directions, zero dependencies, trivially builds on `wasm32-unknown-unknown`, and lets every
  decoder reject non-canonical bytes so that `decode` is injective and `encode(decode(b)) == b`
  for every accepted `b`.

### E-2.2 Allowed data items

Only these CBOR items exist in Sync v1 (RFC 8949 major types):

| Item | Encoding | CDDL |
| --- | --- | --- |
| Unsigned integer 0..2^64-1 | major 0 | `uint` |
| Negative integer -2^63..-1 | major 1 (only where CDDL says `int`) | `int` |
| Byte string | major 2, definite length | `bstr` |
| Text string | major 3, definite length, valid UTF-8 | `tstr` |
| Array | major 4, definite length | `[...]` |
| Map | major 5, definite length | `{...}` |
| `false`, `true`, `null` | `0xf4`, `0xf5`, `0xf6` | `bool`, `null` |

Forbidden, and a decoder MUST reject them: tags (major 6), floats, `undefined` and every other
simple value, indefinite-length items, the reserved additional-info values 28-30, and the
"break" byte.

### E-2.3 Deterministic encoding rules (RFC 8949 section 4.2.1, restricted)

1. **Shortest heads.** The argument of every head (integer value, string length, array or map
   count) uses the shortest form: values 0-23 in the initial byte, 24-255 in 1 extra byte,
   256-65535 in 2, up to 2^32-1 in 4, else 8 bytes (big-endian, as RFC 8949 requires).
2. **Definite lengths only.**
3. **Map keys** are sorted by the bytewise lexicographic order of their encodings, with no
   duplicates. For text keys shorter than 24 bytes (every key in this file) this means: shorter
   key first, then bytewise. Every CDDL map in this file is written **in canonical order**, so
   the order in which fields appear below is the order on the wire. (CDDL that the API writes
   in another order, e.g. `Acceptance`, is still encoded in canonical order.)
4. **Text strings** are encoded as given (no Unicode normalization); they MUST be valid UTF-8.
5. **No trailing bytes** after the top-level item, except in a CBOR sequence
   (`application/cbor-seq`, RFC 8742), which is a plain concatenation of items.
6. **Embedded CBOR** (`bstr .cbor T`, used for `body` and `plain`) contains exactly one
   canonical item of type `T` and nothing else.

### E-2.4 Absent vs null

- In **signed or hashed structures** every field is always present. A field that may have no
  value is typed `T / null` and is encoded as `null` when empty. There are no optional (`?`)
  keys in signed structures, except `Acceptance.mac` which the API defines as optional (E-11.2).
- In **unsigned structures** (realtime frame bodies other than `Batch`/`KeyringEntry`,
  `KeyringAppend`, `Ack`, `Reject`), optional keys use `?` and encoders omit them when empty;
  decoders MUST accept both an absent key and (for list-valued keys) an empty list.

### E-2.5 Unknown keys

- Signed, hashed or encrypted structures (everything in E-5 to E-12 and E-14.6):
  decoders MUST reject unknown keys. A new field needs a new kind value or a new `v<N>`
  context string.
- Unsigned frame bodies (E-13) and `KeyringAppend`: decoders MUST ignore unknown keys
  (API Conventions: "clients MUST ignore members they do not know"), but the map MUST still be
  canonically ordered.

### E-2.6 Fixed-size fields and integer ranges

- `bstr .size N` MUST have exactly N bytes. `id16 = bstr .size 16`, `h32 = bstr .size 32`.
- `u8`, `u32` fields MUST be within range; `u64` is any `uint`.
- Byte strings whose length is fixed by the suite (public keys, signatures, KEM ciphertexts,
  wraps) are `bstr` here; their exact lengths are checked by `fsync-crypto` (E-18.1).

### E-2.7 Decoder robustness

- Maximum nesting depth 32. An array or map count larger than the number of remaining input
  bytes MUST be rejected before allocating.
- Decoders MUST NOT panic on any input (fuzz target `codec_roundtrip`: for every input, either
  `Err`, or `Ok(v)` with `encode(v) == input`).

### E-2.8 Validity layers

A decoded structure is checked in three layers. Implementations MUST keep the layers separate
because they have different consequences.

| Layer | What | Who checks | On failure |
| --- | --- | --- | --- |
| L1 structural | E-2 rules, CDDL of E-5..E-14, every rule marked "(L1)" below | Server and client | Server: reject with `invalid_request`. Client: tampering (a server MUST never deliver it) |
| L2 authority | Signatures, hash chains, roles, sequences (spec 4.2, 6.4, 6.5, 7.3) | Server and client | Server: the specific code. Client: tampering, stop the space (spec 6.5) |
| L3 content | Everything inside an op's `ct` (E-9) | Client only | The op is **rejected as a whole and has no effect**; it is not tampering, because the server cannot check it. Every client MUST reach the same decision (spec 6.8) |

The server MUST enforce every L1 rule on every structure it accepts, including the batch
`root` (E-10.2), op padding granularity (E-9.4), `version_id` recomputation and kind/`plain`
consistency (E-8.1, E-8.2), and the suite rule below. Otherwise a malicious writer could
commit a batch that every client must treat as tampering, wedging the space. It also enforces
the server-checkable L2 rules of E-2.9. Both sides run the same code: proto's validators of
E-21.

A client that finds an L1 failure in a structure **served by the server** (a committed batch,
keyring entry or chain entry) treats it as tampering (client.md `NonCanonical` /
`KeyringRule`), not as a faulty op: the server was required to reject it.

**Suite rule (L1).** Every structure with a `suite` field (`ChainEntry`, `KeyringEntry`,
`Batch`, `OpEnvelope`, `Acceptance`) MUST have `suite` equal to the leading suite byte
(crypto.md C-4) of every signature, public key, KEM wrap and symmetric wrap it contains,
including those inside its embedded `body`/`plain`. In addition: `KeyringEntry.suite >=`
the genesis `min_suite`; `Batch.suite >= min_suite`; every op in a batch has
`op.suite = Batch.suite`. (crypto.md C-4 assigns this equality to this file.) Bytes a
structure does not contain (e.g. the signer's public key, which lives in the account chain)
are not covered.

### E-2.9 Server-enforced checklist (added; referenced by server.md S-9.2 / S-9.3.1)

The server MUST reject (`invalid_request` unless another code is named in server.md) any
batch or keyring entry that fails one of the following. Each is implemented once in proto
(E-21) and run by server and client alike.

1. Every L1 rule of this file: canonical CBOR (E-2), CDDL and fixed sizes, every rule marked
   (L1), embedded `body`/`plain` decoding as their kind, `version_id` recomputation (E-8.2),
   `plain` matching `kind` (E-8.1), `len(ct)` a positive multiple of 256 (E-9.4), batch
   `root` (E-10.2), the suite rule (E-2.8), MemberRecord rules (E-6.2), list sorting
   (E-6.4).
2. Removal adjacency (E-6.4): a run of one or more `member` removals is immediately followed
   by exactly one `epoch` entry (the next entry of that space, same `KeyringAppend`), whose
   `mount_public` is non-null.
3. Epoch recipients (E-6.4): `EpochBody.wraps` covers exactly the members with
   `inherited = false` (persons, machines, links) in the state after entry n-1, with
   `key_id`/`key_gen` equal to each member's current record (as updated by `account-key`
   entries). That set may be empty (e.g. epoch 0 of a promoted space whose genesis members
   are all inherited), and then `wraps = []`.
4. Bridge set (E-6.4): `HistoryBridge.wraps` covers exactly the members with
   `inherited = false` and `first_epoch < epoch` (persons, machines, links), with matching
   `key_id`/`key_gen`; possibly empty. Inherited members never get bridge wraps; they
   recover through `HistoryBridge.parent_wrap` (item 5, E-6.5).
5. `EpochBody.parent_wrap` and `HistoryBridge.parent_wrap` are each non-null iff the genesis
   `parent` is non-null. **Every epoch entry whose `history` is a `HistoryBridge`, and every
   epoch entry that ends a removal run, has a non-null `mount_public`** (E-6.4, E-17
   issues 35, 46). This single-space rule covers the epoch after a direct history-less
   `MemberAdd` and a descendant's break epoch after an inherited copy of one alike.
   `HistoryBridge.parent_wrap.mount_public` equals `EpochBody.parent_wrap.mount_public` of
   epoch `e-1` of the same space (E-6.4, E-17 issue 36).

6. The remaining secret-free L2 rules that `KeyringState::apply` (E-21.2) runs anyway: epoch
   numbers consecutive, the `MemberAdd` classification rules of E-6.4 (history-less iff
   `wraps = []`; break-epoch adjacency; the current-epoch `sek` wrap of a with-history add;
   `wraps = []` iff the named invite has `with_history = false`; inherited adds carry no
   wraps and no invite), who-may-sign. (Added beyond the critic's list because the server
   and client share `apply`; a stricter server only prevents wedging.)
7. `MemberChange` keeps the `inherited` value of the member's existing record (E-6.4). The
   directness of a `MemberRemove` is the `inherited` flag of the removed member's record as
   of entry n-1 (`Applied::MemberRemove { before }`, E-21.2); there is no flag in the body.
8. `ParentWrap.mount_key_id = ids::mount_key_id(ParentWrap.mount_public)` (L1, E-6.3), for
   both `EpochBody.parent_wrap` and `HistoryBridge.parent_wrap`. Whether `mount_public` is the
   parent's real mount key is not server-checkable here (the parent is another space); it is
   a client L2 rule for members of both spaces (E-6.4), and the server's cross-space checks
   are server.md's.
9. **Account-key references** (E-6.2, E-17 issue 43): for every person or machine
   `MemberRecord` in a genesis entry, a `MemberAdd` or a `MemberChange`, and for every
   `AccountKeyBody`, `keyring::state::check_key_ref` (E-21.2) against the subject's
   current `AccountState` succeeds. Not part of `apply` (it needs another account's chain);
   the server runs it in S-9.3.1, the client in C-8.2 (as `KeyringRule`).
10. **Mounted genesis membership** (E-6.4, E-17 issue 47): a genesis with non-null `parent`
    lists exactly the parent's current person and machine members as inherited copies
    (`keyring::state::check_mounted_genesis`, E-21.2). Cross-space: the server runs it in
    S-9.3.1 (genesis with parent); clients that can read the parent's keyring run it as L2.

Rules that need secrets (a wrap opens, the DK is new, the mount seed matches) remain
client-only L2.

---

## E-3 Conventions for preimages, hashes and signing inputs

### E-3.1 Notation

- `||` concatenation. `ctx("...")` the ASCII bytes of a context string, no terminator, no
  length prefix (spec 4.5). Every context string has the form `fsync <purpose> v<N>`.
- `u32le(x)`, `u64le(x)`: fixed-width unsigned little-endian (as spec 5.2's `u32_le`).
- `cbor(X)`: canonical encoding of X per E-2.
- `cbor(X \ {f, g})`: canonical encoding of the map X with keys `f`, `g` removed (the map count
  in the head is reduced accordingly). This is how "every field above" and "except ops" are
  realized.
- `H(m)`: BLAKE3-256 (plain mode) of m. `MAC(k, m)`: BLAKE3 keyed mode, 32 B output.
  `H(ctx("x") || m)`, `MAC(k, ctx("x") || m)` and `KDF(k, "x", info)` are exactly crypto.md
  C-2.1/C-2.2/C-2.3 `H(x, m)`, `MAC(k, x, m)`, `KDF(k, x, info)`.
- `u32_be`, `u64_be`: big-endian, used only inside crypto.md-owned layouts (crypto.md C-0.2).
- Hash preimages that combine raw fields use only fixed-width fields, plus at most one trailing
  variable-length field, so no length prefixes are needed. Lists of fixed-width items are
  `u32le(count) || items`.

### E-3.2 Signature inputs

Every composite signature in v1 is over `M = ctx(<signing context>) || cbor(S \ {sig})`, where S
is the structure that carries the `sig` field. `M` is passed unchanged to
`fsync_crypto` composite `sign`/`verify` (E-18.1).

| Structure | Signing context | Fields excluded from `cbor` |
| --- | --- | --- |
| `ChainEntry` (E-5.1) | `fsync chain v1` | `sig` |
| `KeyringEntry` (E-6.1) | `fsync keyring v1` | `sig` |
| `Batch` (E-10.1) | `fsync batch v1` | `sig`, `ops` |
| `Acceptance` (E-11.2) | `fsync invite acceptance v1` | `sig` (so `mac` is signed when present) |
| Manifest grant (E-14.6) | `fsync manifest grant v1` | (no `sig` field; see E-14.6) |

The session proof signature is not built from CBOR: it is crypto.md C-17.1 (E-14.4).

Because L1 decoding is injective, verifiers MAY either re-encode the decoded structure or slice
the received bytes; both give the same `M`.

API shape: crypto.md's `SigKeyPair::sign(ctx, parts)` / `SigPublicKey::verify(ctx, parts, sig)`
prepend the context themselves. Proto therefore exposes, per structure, `signed_body()`
= `cbor(S \ {sig})` (or `\ {sig, ops}` for `Batch`) and the context `const SIG_CTX`.
**Production code everywhere** (server and client) signs and verifies only as

```rust
let sig = key.sign(X::SIG_CTX, &[&x.signed_body()])?;      // crypto prepends ctx
pk.verify(X::SIG_CTX, &[&x.signed_body()], &sig)?;
```

or through the proto helpers that do exactly this internally: `X::sign(&mut self,
&SigKeyPair)` for `ChainEntry`, `KeyringEntry`, `Batch` and `Acceptance` (fills `sig`),
`Acceptance::verify(&self, &SigPublicKey)`, `chain::AccountState::apply`,
`keyring::KeyringState::apply` and `log::verify_batch_static` (E-16.3, E-21).

`signing_input()` returns the full `M = ctx || signed_body` and exists only under
`#[cfg(any(test, feature = "test-vectors"))]` for E-19.2 and similar vectors. It MUST NOT be
passed to crypto `sign`/`verify`: crypto would prepend the context again and sign
`ctx || ctx || body`, which no verifier accepts.

### E-3.3 Structure hashes

The hash of a stored structure always covers its **full canonical encoding, signature
included**:

| Name | Definition |
| --- | --- |
| `chain_entry_hash(e)` | `H(ctx("fsync chain entry v1") || cbor(e))` |
| `keyring_entry_hash(e)` | `H(ctx("fsync keyring entry v1") || cbor(e))` |
| `batch_id(b)` | `H(ctx("fsync batch id v1") || cbor(b))` (E-10.3) |

This requires non-malleable signatures (E-18.1, E-17 issue 15).

### E-3.4 Wraps (SecretBox removed)

Every 32-byte secret this file stores is wrapped by crypto.md, never by this file:

- **Symmetric:** crypto.md C-12.3 `SymWrap = 0x01 || nonce (24) || ct (48)`, exactly 73 B,
  built by `fsync_crypto::wrap::sym_wrap(key, secret, &SymWrapAd::<Variant>{…})`.
  CDDL: `SymWrap = bstr .size 73`.
- **To a KEM key:** crypto.md C-12.1 `KemWrap` (1234 B in suite 1), built by
  `fsync_crypto::wrap::kem_wrap(&KemPublicKey, &secret, &KemWrapAd::<Variant>{…})`.
  The associated data is defined only by crypto.md C-12.2 (big-endian fields); this file
  only names the variant and where each field comes from. CDDL: `bstr` (length checked by
  crypto).

The former `SecretBox` (nonce || ct without suite byte) and its context strings are deleted.
`EpochSecrets` is replaced by three separate wraps (E-6.3).

---

## E-4 Identifiers

| Identifier | Size | Definition | Rust type |
| --- | --- | --- | --- |
| `account_id` | 32 | `H(ctx("fsync account id v1") || cbor(chain entry 0))`, entry 0 complete with `sig` (spec 4.2) | `AccountId` |
| `device_id` | 16 | first 16 B of `H(ctx("fsync device id v1") || u32le(len(dsig_public)) || dsig_public || dkem_public)` | `DeviceId` |
| `key_id` (account key) | 32 | `H(ctx("fsync account key id v1") || public)` of the **generation-0** public key; stable across rotations | `KeyId` |
| `space_id` | 16 | first 16 B of `H(ctx("fsync space id v1") || cbor(genesis KeyringEntry))`, genesis complete with `sig` and with its `space_id` field all-zero (spec 6.1, E-17 issue 1) | `SpaceId` |
| `mount_key_id` | 32 | `H(ctx("fsync mount key id v1") || mount_public)` | `MountKeyId` |
| `link_id` | 32 | `H(ctx("fsync link id v1") || link kem_public)`; a link member's member ID | `LinkId` (= `MemberId`) |
| `node_id` | 16 | random (spec 7.1) | `NodeId` |
| `node_tag` | 32 | `MAC(STK, "fsync node tag v1", node_id)` (crypto.md C-13.2 `SpaceTagKey::node_tag`) | `NodeTag` |
| `invite_id` | 16 | random | `InviteId` |
| `chunk_id`, `manifest_id` | 32 | spec 5.2 (chunker.md) | `ChunkId`, `ManifestId` |
| `version_id` | 32 | E-8.2 | `VersionId` |
| `batch_id` | 32 | E-10.3 | `BatchId` |
| log `head` | 32 | E-10.4 | `Head` |
| `edges_hash` | 32 | E-8.3 | `EdgesHash` |

Verifiers MUST recompute `device_id` from the keys in the chain entry that introduces a device
(L1 for the chain) and `key_id` from `public` in `create`/`add-key` (L1).

A member of a space is named by a 32-byte **member ID**: the `account_id` for persons and
machine accounts, the `link_id` for links.

---

## E-5 Account chain

### E-5.1 `ChainEntry` (follows API "The chain entry")

```cddl
; canonical order
ChainEntry = {
  n:          u32,                     ; index; 0 creates the account
  sig:        bstr,                    ; composite signature, E-3.2
  body:       bstr .cbor ChainBody,    ; body of `kind`, E-5.2
  kind:       ChainKind,
  prev:       h32,                     ; chain_entry_hash(entry n-1); all zero in entry 0
  suite:      u8,                      ; 1 in v1
  signer:     id16 / "master",         ; a device_id, or the account's master signing key
  account_id: h32,                     ; all zero in entry 0; the account_id otherwise
}
ChainKind = "create" / "enroll-device" / "add-key" / "grant-key" / "rotate-key" /
            "remove-device" / "register-machine" / "revoke-machine" / "master-key"
```

- Signing input: `ctx("fsync chain v1") || cbor(entry \ {sig})`.
- `prev` of entry n (n >= 1) is `chain_entry_hash(entry n-1)` (E-3.3).
- L1: `kind = "create"` iff `n = 0`; in entry 0 `account_id` and `prev` are all zero and
  `signer` is the `device_id` in the `create` body; `body` decodes as the kind's body.
- Signer key: for a `device_id`, that device's `dsig_public` as current in the chain before this
  entry (for `create` and for a self-enrolling `enroll-device`, the keys in the body itself);
  for `"master"`, the `master_public` current before this entry.
- `ChainAppendResponse.hash` (API) is `chain_entry_hash` in Hex.

### E-5.2 Chain bodies

Account keys have generations; `create` and `add-key` introduce generation 0, each `rotate-key`
sets generation `previous + 1` (L2). `wrapped_private` values are opaque outputs of
crypto.md's KEM wrap, with the `KemWrapAd` variants of E-5.3.

```cddl
DeviceKeys = {
  label:       tstr .size (0..128),
  device_id:   id16,          ; E-4, recomputed by verifiers
  dkem_public: bstr,          ; hybrid KEM public key (crypto.md)
  dsig_public: bstr,          ; composite signature public key (crypto.md)
}

CreateBody = {                ; kind "create", entry 0 only
  device:            DeviceKeys,  ; the first device; it signs entry 0
  primary:           { key_id: h32, public: bstr },   ; primary account key, generation 0
  machine_owner:     h32 / null,  ; owner account_id for an account of kind machine (spec 4.2, 7.9)
  master_public:     bstr / null, ; master signing public key (spec 4.6); null iff machine account
  master_kem_public: bstr / null, ; master KEM public key (E-5.4); null iff machine account
}

EnrollDeviceBody = {          ; kind "enroll-device"
  device:    DeviceKeys,
  grants:    [* KeyGrant],    ; sorted by key_id, unique; may be empty (self-enrollment)
  client_id: tstr,            ; OAuth client ID of the application
}
KeyGrant = {                  ; one account key wrapped to the new device's dkem_public
  key_id:          h32,
  generation:      u32,       ; MUST be the key's current generation
  wrapped_private: bstr,
}

AddKeyBody = {                ; kind "add-key"
  label:              tstr .size (0..128),
  grants:             [+ HolderGrant],   ; first holders; sorted by device_id, unique
  key_id:             h32,               ; = H(ctx(account key id) || public)
  public:             bstr,
  recoverable:        bool,
  wrapped_to_primary: bstr / null,       ; non-null iff recoverable (E-5.3)
}
HolderGrant = { device_id: id16, wrapped_private: bstr }

GrantKeyBody = {              ; kind "grant-key"
  key_id:          h32,
  device_id:       id16,
  generation:      u32,       ; current generation
  wrapped_private: bstr,
}

RotateKeyBody = {             ; kind "rotate-key"
  grants:             [+ HolderGrant],    ; every remaining holder; sorted by device_id
  key_id:             h32,
  public:             bstr,               ; new public key of this generation
  rewraps:            [* RecoveryWrap],   ; E-17 issue 16; non-empty only when key_id is the primary key
  generation:         u32,                ; previous + 1
  wrapped_to_primary: bstr / null,        ; non-null iff this key is recoverable (not for the primary)
}
RecoveryWrap = {              ; a recoverable key's private half, re-wrapped to the new primary public key
  key_id:     h32,
  wrapped:    bstr,
  generation: u32,            ; that key's current generation
}

RemoveDeviceBody     = { device_id: id16 }
RegisterMachineBody  = { label: tstr .size (0..128), account_id: h32 }
RevokeMachineBody    = { account_id: h32 }
MasterKeyBody        = { master_public: bstr, master_kem_public: bstr / null }
                       ; master_kem_public MUST be non-null (L1): machine accounts have no master key
```

- `rewraps` MUST contain exactly one entry for every recoverable account key (not removed) when
  the primary key rotates, sorted by `key_id` (L2, checkable from the chain).
- `HolderGrant` and `KeyGrant` carry the key's private half (its 32-byte seed, crypto.md
  C-5.5) for the stated generation.
- L1 (`create`): `master_public` and `master_kem_public` are both null iff `machine_owner` is
  non-null.

### E-5.3 Associated data for account-key wraps

Every wrap is `fsync_crypto::wrap::kem_wrap(recipient, seed, &ad)` with the crypto.md
C-12.2 variant below (field encodings, purpose bytes and the `recipient_key_id` prefix are
crypto.md's):

| Wrap | Recipient | `KemWrapAd` |
| --- | --- | --- |
| `KeyGrant`, `HolderGrant`, `GrantKeyBody` | device `dkem_public` | `AccountKeyToDevice { account_id, key_id, generation, device_id }` |
| `wrapped_to_primary`, `RecoveryWrap.wrapped` | primary key public at its current generation `pg` | `AccountKeyToPrimary { account_id, key_id, generation, primary_generation: pg }` |
| master blob (E-5.4) | `master_kem_public` | `AccountKeyToMaster { account_id, key_id, generation }` (primary key) |

`account_id` is the real account ID (no wrap occurs in entry 0). `generation` is the wrapped
key's generation.

### E-5.4 Master KEM key and master blob (added)

- The master key `M` (crypto.md C-18) derives, besides the master signing key, a KEM pair
  `KemKeyPair::from_seed(KDF(M, "fsync master kem seed v1", ""))`. Its public key is
  `master_kem_public` in `create` and `master-key` entries; the current one is the newest.
- The master blob (`AccountCreateRequest.master_blob`, `MasterBlob.blob`,
  `MasterBlobPut.blob`) is
  `0x01 || 0x01 || account_id (32) || key_id (32) || u32_be(generation) ||
  kem_wrap(master_kem_public, primary_seed, AccountKeyToMaster{account_id, key_id, generation})`
  (crypto.md C-18.4 owns the layout; `key_id`/`generation` are the primary key's).
- Because wrapping needs only the public key, **any device holding the primary key** writes a
  new blob (`PUT /v1/me/master-blob`) after every primary `rotate-key`, and after every
  `master-key` entry. Devices never hold `M`; replacing the master key stays the person's
  choice (spec 4.6).

---

## E-6 Keyring

### E-6.1 `KeyringEntry` (spec 7.3, plus `suite`)

```cddl
; canonical order
KeyringEntry = {
  n:          u32,                      ; index; genesis is 0
  sig:        bstr,                     ; composite DSig, E-3.2
  body:       bstr .cbor KeyringBody,   ; body of `kind`, E-6.3
  kind:       KeyringKind,
  prev:       h32,                      ; keyring_entry_hash(entry n-1); all zero for genesis
  suite:      u8,                       ; E-17 issue 2
  log_seq:    u64,                      ; log position the signer had verified; 0 = empty log
  log_head:   h32,                      ; head at log_seq (E-10.4); HEAD_0 when log_seq = 0
  space_id:   id16,                     ; all zero in genesis (E-17 issue 1)
  device_id:  id16,                     ; signing device
  account_id: h32,                      ; signing account
}
KeyringKind = &( genesis: 1, invite: 2, member: 3, epoch: 4, account-key: 5, policy: 6, checkpoint: 7 )
```

- Signing input: `ctx("fsync keyring v1") || cbor(entry \ {sig})`.
- `prev` = `keyring_entry_hash(entry n-1)`. `KeyringAppendResponse.keyring_hash` and
  `SpaceSummary.keyring_hash` are `keyring_entry_hash` of the newest entry.
- L1: `kind = genesis` iff `n = 0`; genesis has `prev`, `space_id` all zero, `log_seq = 0`,
  `log_head = HEAD_0`; every later entry has `space_id` = the derived space ID; `suite` >= the
  genesis `min_suite` and equal to every suite byte inside (E-2.8); `body` decodes as its kind.
- `keyring_n` (API `SpaceSummary`, `Subscribe`, `AckSpace`, `KeyringAppendResponse`) is an
  **index** (`n` of the newest entry); `Batch.keyring_len` is a **length** (number of
  entries, `= keyring_n + 1`). Exception: `Problem.keyring_n` (with `stale_keyring`) is the
  current keyring **length**, as the API Errors page says. See E-17 issue 4.

### E-6.2 Common keyring types

```cddl
role       = "reader" / "writer" / "admin"
time       = uint            ; seconds since 1970-01-01T00:00:00Z (UTC)
MemberKind = "link" / "person" / "machine" / "server"

; "server" is the all-users grant on an imported plaintext root. It uses
; the all-zero member ID and a nonzero key ID. It is a direct reader or
; writer with key_gen, chain_len and first_epoch set to zero. It cannot
; checkpoint, expire, inherit access or have a byte limit.

; Membership record: the state of one member. Used in genesis and member entries.
MemberRecord = {
  kind:         MemberKind,
  link:         LinkKeys / null,    ; non-null iff kind = "link"
  role:         role / "owner",     ; "owner" only in genesis, exactly once
  key_id:       h32,                ; account key the space keys are wrapped to; = member for links
  member:       h32,                ; member ID (E-4)
  expires:      time / null,        ; MUST be non-null for kind "machine" (spec 7.9)
  key_gen:      u32,                ; generation of key_id wrapped to; 0 for links
  chain_len:    u32,                ; account chain length the signer verified; feeds L(A, k)
                                    ; below; 0 for links
  inherited:    bool,               ; copied from a parent space (spec 7.4 step 5, 7.5)
  byte_limit:   uint / null,        ; per-writer byte limit (spec 11.3); null = none
  first_epoch:  u32,                ; first epoch this member can read
  checkpointer: bool,               ; holds the checkpoint role (spec 7.2); true for admins/owner
}
LinkKeys = {
  kem_public:  bstr,                ; link's derived KEM public key (spec 7.6)
  sig_public:  bstr / null,         ; derived signing public key; non-null iff a write link
  bearer_hash: h32,                 ; H("fsync link bearer hash v1" || bearer), computed only
                                    ; by fsync_crypto::link::bearer_hash (crypto.md C-19)
}

; KEM wrap of a 32-byte secret (SEK_e, a bridge key, an invite MAC key) to a member's
; account key (or link KEM key)
MemberWrap = {
  key_id:  h32,
  member:  h32,
  key_gen: u32,
  wrapped: bstr,                    ; KemWrapAd variant: E-6.5
}
```

**Minimum chain length** (spec 6.5 step 2, device validity). For an account `A` and a keyring
prefix of `k` entries, `L(A, k)` is the `chain_len` of the newest entry among entries
`0..k-1` that is a `MemberAdd` or `MemberChange` whose record has `member = A`, an
`account-key` entry signed by `A` (`AccountKeyBody.chain_len`), or the genesis entry if its
`members` contain `A` (that record's `chain_len`); 0 if there is none. A device of `A`
removed at chain index `r` is valid for a structure evaluated at prefix `k` iff `r >= L(A, k)`
(client.md C-6.7). `KeyringState::min_chain_len(A, k)` (E-21.2) is the only implementation.

L1 rules on `MemberRecord`: `role = "admin"` and `role = "owner"` require `kind = "person"`;
`kind = "machine"` requires `role` in {reader, writer} and non-null `expires`; `kind = "link"`
requires `member = link_id(link.kem_public)`, `key_id = member`, `key_gen = 0`, `chain_len = 0`;
admins and the owner have `checkpointer = true`. Readers must have
`checkpointer = false`, including machine readers. A writer may receive
this role explicitly. `inherited = true` requires
`first_epoch = 0` (E-17 issue 37: epoch numbers of the space the record was copied from mean
nothing here, and inherited members never receive epoch or bridge wraps); `kind = "link"`
requires `inherited = false` (**links are never inherited**, E-17 issue 42: a link reads
only the one space it was created for).

**Account-key references** (E-17 issue 43; E-2.9 item 9). For a `MemberRecord` of kind
person or machine (subject = `member`) and for an `AccountKeyBody` (subject = the signing
account), with the subject's verified chain `C`:

- `chain_len` MUST NOT exceed `C.len()`;
- `(key_id, key_gen)` MUST be a generation present in `C` at prefix `chain_len`: `key_id`
  exists and its generation `key_gen` was introduced by an entry with index
  `< chain_len`;
- `AccountKeyBody.public` MUST equal that generation's public key.

Every KEM wrap to a person or machine member (`MemberWrap`, `KeyWrap`, the
`InviteCreate.secret` wraps) takes the public key from the verified chain, through
`check_key_ref` (E-21.2), which returns `C`'s public key of `(key_id, key_gen)`; never from
`AccountKeyBody.public` or any other keyring field. The rule needs another account's chain,
so it is not in `KeyringState::apply`: the server enforces it at commit with the subject's
current `AccountState` (`invalid_request`), and the client checks it as L2 (`KeyringRule`)
when it fetches the subject's chain for C-6.7 device validity or for wrapping. Because the
server checks against the current chain, which only grows, a served record never names a
`chain_len` the server cannot supply.

### E-6.3 Keyring bodies

```cddl
KeyringBody = GenesisBody / InviteBody / MemberBody / EpochBody /
              AccountKeyBody / PolicyBody / CheckpointBody     ; selected by `kind`

; kind 1
GenesisBody = {
  parent:       id16 / null,        ; parent space if mounted
  members:      [+ MemberRecord],   ; initial members, sorted by member, unique; exactly one
                                    ; with role "owner" (the owner account, billed); E-17 issue 10
  min_suite:    u8,
  namespace:    tstr,               ; E-6.6
  mount_public: bstr,               ; mount KEM public key; MUST be freshly generated
}

; kind 2
InviteBody = InviteCreate / InviteCancel
InviteCreate = {
  op:           "create",
  role:         role,
  email:        tstr .size (3..254),     ; invited address, E-11.1
  secret:       [+ MemberWrap] / null,   ; non-null for self-delivered links (spec 7.4 Trust):
                                         ; K_inv wrapped to every admin, E-11.1, E-6.5
  expires:      time,                    ; default now + 7 days
  invite_id:    id16,
  with_history: bool,
}
InviteCancel = { op: "cancel", invite_id: id16 }

; kind 3
MemberBody = MemberAdd / MemberRemove / MemberChange
MemberAdd = {
  op:        "add",
  wraps:     [* KeyWrap],                ; with history: SEK of the current epoch (required) and
                                         ; every bridge key; [] = history-less (E-6.4)
  record:    MemberRecord,
  invite_id: id16 / null,                ; the invitation this completes; null for direct adds
                                         ; without invitation (machines, links, server.md
                                         ; SI-40) and for inherited additions
}
KeyWrap = {                              ; sorted by (epoch, type), unique
  type:    "sek" / "bridge",             ; SEK_epoch, or the bridge key of history-break `epoch`
  epoch:   u32,
  wrapped: bstr,                         ; KemWrapAd: E-6.5 (EpochKeyTo* / BridgeKeyTo*)
}
MemberRemove = { op: "remove", member: h32 }
MemberChange = { op: "change", record: MemberRecord }   ; full replacement of an existing
                                                        ; member's record; same member and kind

; kind 4
SymWrap = bstr .size 73                  ; crypto.md C-12.3, E-3.4

EpochBody = {
  epoch:        u32,                     ; previous + 1; 0 in the first epoch entry
  wraps:        [* MemberWrap],          ; SEK_e to every non-inherited member, E-6.4;
                                         ; sorted, unique; empty iff that set is empty
  dk_wrap:      SymWrap,                 ; DK of this epoch under K_meta(SEK_e), E-6.5
  history:      History / null,          ; null iff epoch = 0
  stk_wrap:     SymWrap,                 ; STK under K_meta(SEK_e), E-6.5
  mount_wrap:   SymWrap,                 ; 32-B seed of the current mount key pair (crypto.md
                                         ; C-5.5) under K_meta(SEK_e), E-6.5
  parent_wrap:  ParentWrap / null,       ; non-null iff genesis.parent non-null
  mount_public: bstr / null,             ; new mount public key, or null = unchanged (E-17 issue 9);
                                         ; non-null in every epoch that ends a removal run or
                                         ; has a HistoryBridge (E-6.4, E-17 issues 35, 46)
}
History = HistoryWrap / HistoryBridge
HistoryWrap   = { box: SymWrap, type: "wrap" }            ; SEK_{e-1} under K_hist(SEK_e)
HistoryBridge = {                                        ; SEK_{e-1} under random bridge key BK_e
  box:          SymWrap,
  type:         "bridge",
  wraps:        [* MemberWrap],          ; BK_e to each non-inherited pre-break member (E-6.4);
                                         ; sorted, unique; may be empty
  parent_wrap:  ParentWrap / null,       ; BK_e to the parent mount key of epoch e-1's
                                         ; parent_wrap (E-6.4, E-6.5); non-null iff
                                         ; genesis.parent non-null. Inherited members recover
                                         ; pre-break epochs through it (E-17 issue 36)
}
ParentWrap = {                           ; a secret KEM-wrapped to a parent mount key
  wrapped:      bstr,                    ; SEK_e (EpochBody) or BK_e (HistoryBridge), E-6.5
  mount_key_id: h32,                     ; = ids::mount_key_id(mount_public) (L1)
  mount_public: bstr,                    ; the parent mount public key wrapped to (E-17 issue 38);
                                         ; suite byte = entry suite (E-2.8)
}

; kind 5
AccountKeyBody = {                       ; signed by the member it concerns
  key_id:    h32,
  public:    bstr,                       ; the member's new account key public half; MUST equal
                                         ; the chain's key of (key_id, key_gen) (E-6.2)
  key_gen:   u32,
  chain_len: u32,                        ; minimum account-chain length from now on (spec 7.3)
}

; kind 6
PolicyBody = { min_engine: { * tstr => u32 } }   ; engine name => minimum engine_version (E-9.2)
                                                 ; replaces the previous policy entirely

; kind 7
CheckpointBody = {
  seq:         u64,
  head:        h32,                      ; head at seq
  edges_hash:  h32,                      ; of the root manifest (E-17 issue 11)
  state_hash:  h32,                      ; tree root hash (spec 6.7, prolly-tree.md)
  manifest_id: h32,                      ; root of the space's tree at seq
}
```

### E-6.4 List rules for keyring bodies (L1 unless marked L2)

"(L2, server)" marks the rules of E-2.9 that the server also enforces.

- `GenesisBody.members`, `EpochBody.wraps`, `HistoryBridge.wraps`, `InviteCreate.secret`:
  sorted ascending by `member`, no duplicates.
- (L2, server) `EpochBody.wraps` covers exactly the members (persons, machines, links) with
  `inherited = false` in the membership state after entry n-1 (inherited members read through
  `parent_wrap` of the space they inherit from; E-17 issue 18). Each wrap's
  `key_id`/`key_gen` equal the member's record, updated by any `account-key` entry for that
  member. **This set may be empty**, and then `wraps = []`: epoch 0 of a promoted space,
  whose genesis members are all inherited, is the usual case (E-17 issue 34). Emptiness is
  governed only by this exactness rule; there is no separate non-empty rule.
- (L2, server) `HistoryBridge.wraps` covers exactly the members (persons, machines, links)
  with `inherited = false` and `first_epoch < epoch` in the state after entry n-1, with the
  same `key_id`/`key_gen` rule; possibly empty. Inherited members never receive bridge
  wraps: they recover the pre-break epochs through `HistoryBridge.parent_wrap` (E-17
  issues 36, 37).
- (L1) `GenesisBody.members`: if `parent` is non-null, every record has `inherited = true`
  (and so no record is a link, E-6.2); if `parent` is null, every record has
  `inherited = false`.
- (L2, server) A run of one or more `member` removals MUST be immediately followed by one
  `epoch` entry (the next entry of the space, in the same `KeyringAppend`), with a non-null
  `mount_public`. (L2, client) that epoch carries a new DK (spec 4.3, 7.7).
- (L2, server; `apply`) **Mount rotation** (E-2.9 item 5, E-17 issue 46): every `epoch`
  entry whose `history` is a `HistoryBridge`, and every `epoch` entry that ends a removal
  run, has a non-null `mount_public`. This is checked within one space, so it also covers a
  descendant's break epoch after an inherited history-less add, which `apply` cannot
  classify as such (the bridge alone triggers the rule).
- (L2, server) `EpochBody.parent_wrap` is non-null iff the genesis `parent` is non-null; the
  same holds for `HistoryBridge.parent_wrap` in every epoch that has a `HistoryBridge`.
- (L2, server) `HistoryBridge.parent_wrap.mount_public` equals
  `EpochBody.parent_wrap.mount_public` of epoch `e-1` of the same space (byte equality,
  secret-free, checked by `KeyringState::apply`). So exactly the readers of epoch `e-1`
  through the parent (holders of that parent mount seed) can open the bridge. When the break
  is the propagation of a parent's history-less add (below), that key is the parent's mount
  key current before the parent's break epoch, as E-17 issue 36 requires.
- (L2, client only, members of both spaces) **Parent key genuineness** (E-17 issue 45;
  client.md C-8.2, SI-32). `EpochBody.parent_wrap.mount_public` MUST be the parent's
  genesis `mount_public` or some `EpochBody.mount_public` in the parent's verified keyring
  (if absent, the client refetches the parent's keyring once and re-checks), and MUST NOT be
  older, in the parent's keyring order, than the key named by this space's previous
  `ParentWrap` (the newest earlier `EpochBody.parent_wrap`). `HistoryBridge.parent_wrap
  .mount_public` MUST equal epoch `e-1`'s `EpochBody.parent_wrap.mount_public` (the
  server-checked rule above). Failure → `KeyringRule`. This check is deterministic: it
  depends only on the two verified keyrings, not on which entries shared a request or on
  the child's log anchor. Freshness beyond it rests on the rule that every parent mount
  rotation re-keys all descendants in the same request (client.md C-14.1, C-14.3). The
  server checks only the L1 rule of E-2.9 item 8; a member of S′ alone cannot check this
  either and skips it (spec 7.5).
- `InviteCreate.secret` (writer rule, not a validity rule): wraps to the account key of every
  person member with role `admin` or `owner`, direct or inherited, as of the state after entry
  n-1, with that member's `key_id`/`key_gen`. Verifiers do not reject an entry whose set
  differs: an admin left out simply cannot complete the invite (E-11.1). No verifier (server
  or client, L1 or L2) checks this set.
- (L2, server per E-2.9 item 6; `apply`) **`MemberAdd` classification** (E-17 issue 44).
  A `MemberAdd` is classified **only by its `wraps`**, never by the invite alone:
  - A **direct** `MemberAdd` (`record.inherited = false`) with `wraps = []` is a
    **`MemberAdd` without history** (history-less), whether or not it names an invite.
    Its `record.first_epoch` MUST equal the next epoch (current epoch at entry n-1, plus
    1), and it MUST be immediately followed (the next entry of the space, same
    `KeyringAppend`) by that `epoch` entry, whose `history` is a `HistoryBridge` and whose
    `mount_public` is non-null (a new mount key pair, as after a removal; E-17 issue 35).
  - A direct `MemberAdd` with non-empty `wraps` is **with history**: `wraps` MUST contain a
    `KeyWrap` of type `sek` for the epoch current at entry n-1.
  - When `invite_id` is non-null, `wraps = []` iff the named invite (held by
    `KeyringState`) has `with_history = false`.
  - An **inherited** `MemberAdd` (`record.inherited = true`) has `wraps = []` and
    `invite_id = null`; it is neither class (its break epoch, if any, is the cross-space
    rule below).
  `KeyringState::pending_epoch()` is true after a history-less add until its epoch is
  applied, as after a removal run (E-21.2).
- (L2, cross-space; server.md S-9.3.2) **Propagation applies only to members of kind person
  and machine; links are never inherited** (E-17 issue 42). In the same `KeyringAppend`,
  for every direct person or machine add, every mounted descendant D without a record of
  the subject (server.md note server-spaces-3) receives an inherited
  `MemberAdd` for the same subject (`inherited = true`, `first_epoch = 0`, `wraps = []`,
  `invite_id = null`), and when the ancestor's add is without history that inherited add is
  immediately followed by a history-break `epoch` entry of D: new SEK, DK carried forward,
  non-null `mount_public` (enforced within D by the mount-rotation rule above),
  `parent_wrap` to the parent's **new** mount key, and a `HistoryBridge` per the rules
  above. Because D's own new mount key is in turn the parent key of D's children, the rule
  applies recursively. `KeyringState::apply` of D alone cannot tell whether the ancestor add
  had history; the server checks the presence and adjacency of D's break epoch across the
  request (S-9.3.2) and members of both spaces check it as client L2. A link added to T
  stays in T only: no copy goes to D (a link client does not follow mounts in M1). Removing
  a link from T is a removal run in T like any other (new mount key in T's epoch), and the
  writer re-keys every mounted descendant in the same request as for any parent mount
  rotation (client.md C-14.3), although D has no inherited record to remove.
- (L2, cross-space; server.md S-9.3.1 genesis with parent; client L2 when the parent's
  keyring is readable) **Mounted genesis membership** (E-17 issue 47). A `GenesisBody` with
  non-null `parent` P MUST list exactly P's current person and machine members (direct or
  inherited in P; P's links excluded and kept on P), each with `inherited = true`,
  `first_epoch = 0`, and the same `member`, `kind`, `role`, `key_id`, `key_gen`,
  `chain_len`, `checkpointer`, `byte_limit` and `expires` as P's record (`link = null`).
  P's owner thus appears with role `owner`, satisfying "exactly one owner". Otherwise the
  server answers `invalid_request` and the client raises `KeyringRule`. One implementation:
  `keyring::state::check_mounted_genesis` (E-21.2). The server checks against P's state at
  the genesis's position in the request; a client accepts if the copy matches P at some
  prefix of P's verified keyring (refetching P once if none matches), since S′'s keyring
  does not record which P prefix was current.
- (L2, `apply`) `MemberChange.record.inherited` equals the `inherited` of the member's
  existing record (and `member`, `kind` are unchanged). The directness of a `MemberRemove`
  is the `inherited` of the removed member's record as of entry n-1; the body has no flag
  (E-17 issue 39).
- (L2, cross-account; server at commit, client when it holds the chain) **Account-key
  references** of genesis members, person and machine `MemberAdd`/`MemberChange` records
  and `AccountKeyBody` follow E-6.2 (`check_key_ref`, E-21.2; E-2.9 item 9; E-17 issue 43).
- `PolicyBody.min_engine` keys are canonical map keys (sorted).
- Genesis signer (L2): the owner or a genesis member with role `admin`.

### E-6.5 Encryption details of keyring bodies

`e` is `EpochBody.epoch` (for `KeyWrap`, `KeyWrap.epoch`); `space_id` is the real (derived)
space ID. `K_meta`, `K_hist` are crypto.md C-13.1 keys of `SEK_e`. Every construction is a
crypto.md call; the variants and their byte layouts are crypto.md C-12.2/C-12.3 (big-endian):

| Field | Construction |
| --- | --- |
| `EpochBody.stk_wrap` | `sym_wrap(K_meta(SEK_e), STK, SymWrapAd::MetaStk{space_id, epoch: e})` (0x12) |
| `EpochBody.dk_wrap` | `sym_wrap(K_meta(SEK_e), DK_e, SymWrapAd::MetaDk{space_id, epoch: e})` (0x13) |
| `EpochBody.mount_wrap` | `sym_wrap(K_meta(SEK_e), mount_seed, SymWrapAd::MetaMountSeed{space_id, epoch: e})` (0x14) |
| `HistoryWrap.box` | `sym_wrap(K_hist(SEK_e), SEK_{e-1}, SymWrapAd::History{space_id, epoch: e})` (0x15) |
| `HistoryBridge.box` | `sym_wrap(BK_e, SEK_{e-1}, SymWrapAd::Bridge{space_id, epoch: e})` (0x16), `BK_e` 32 random bytes |
| `MemberWrap.wrapped` in `EpochBody.wraps`, `KeyWrap` type `sek` — person or machine member | `kem_wrap(account key, SEK_e, KemWrapAd::EpochKeyToMember{space_id, epoch: e, member, key_id, key_gen})` |
| same — link member | `kem_wrap(link kem_public, SEK_e, KemWrapAd::EpochKeyToLink{space_id, epoch: e, link_id: member})` |
| `MemberWrap.wrapped` in `HistoryBridge.wraps`, `KeyWrap` type `bridge` — person or machine | `kem_wrap(account key, BK_e, KemWrapAd::BridgeKeyToMember{space_id, epoch: e, member, key_id, key_gen})` |
| same — link member | `kem_wrap(link kem_public, BK_e, KemWrapAd::BridgeKeyToLink{space_id, epoch: e, link_id: member})` |
| `EpochBody.parent_wrap.wrapped` | `kem_wrap(ParentWrap.mount_public, SEK_e, KemWrapAd::EpochKeyToParentMount{space_id, epoch: e, parent_space_id, mount_key_id})` (0x03) |
| `HistoryBridge.parent_wrap.wrapped` | `kem_wrap(ParentWrap.mount_public, BK_e, KemWrapAd::BridgeKeyToParentMount{space_id, epoch: e, parent_space_id, mount_key_id})` (0x06); `mount_public` = that of epoch `e-1`'s `EpochBody.parent_wrap` (E-6.4) |
| `InviteCreate.secret[i].wrapped` | `kem_wrap(admin account key, K_inv, KemWrapAd::InviteMacKeyToAdmin{space_id, invite_id, member, key_id, key_gen})` (E-11.1) |

For `MemberAdd.wraps` the member, `key_id` and `key_gen` are those of `MemberAdd.record`.
"account key" in the rows above is the public key of `(key_id, key_gen)` taken from the
member's verified chain (`check_key_ref`, E-6.2, E-21.2), never from the keyring body.
In both `ParentWrap` rows, `parent_space_id` is the genesis `parent` and `mount_key_id` is
`ParentWrap.mount_key_id` (= `ids::mount_key_id(ParentWrap.mount_public)`, L1).

**Which parent key a writer wraps to** (E-17 issue 38). For `EpochBody.parent_wrap`: the
parent's current mount public key if the writer can read the parent's keyring (it MUST then
use it); otherwise the newest `ParentWrap.mount_public` in this space's own keyring (a member
of S′ alone can thus rotate S′, spec 7.5). For `HistoryBridge.parent_wrap`: always epoch
`e-1`'s `EpochBody.parent_wrap.mount_public` (E-6.4).

**How inherited members read pre-break epochs.** An inherited member reads epoch `e` of S′
through the parent mount seed that `EpochBody.parent_wrap` targets. Across a history break
at `e`, it opens `HistoryBridge.parent_wrap` with the mount seed of epoch `e-1`'s parent key
(obtained from the parent's `mount_wrap` of an epoch it can read), gets `BK_e`, then
`SEK_{e-1}`, and continues down through `HistoryWrap`s. A member added to the parent without
history gets only the parent's new mount seed (the parent's break epoch rotates it, E-6.4),
so it opens neither the old `ParentWrap`s of D nor D's bridge.

The current mount public key of a space is the newest non-null `EpochBody.mount_public`, or
`GenesisBody.mount_public` if none. `mount_wrap` holds the 32-byte seed (crypto.md C-5.5) of
the mount key pair current after this epoch entry; `KemKeyPair::from_seed(seed)` MUST give
that public key (L2, client). `mount_key_id` is E-4's.

### E-6.6 Namespace syntax (spec 14.3)

`namespace` is lowercase ASCII, length 1..253, at least two labels separated by `.`; each label
1..63 chars of `[a-z0-9-]`, not starting or ending with `-`. (L1)

---

## E-7 Op envelope (spec 6.2)

```cddl
; canonical order
OpEnvelope = {
  ct:       bstr,             ; XChaCha20-Poly1305(K_op(SEK_epoch), nonce, AD, padded plaintext)
  kind:     OpKind,
  epoch:    u32,              ; epoch whose K_op encrypts ct
  nonce:    bstr .size 24,    ; random
  plain:    bstr,             ; h'' or bstr .cbor <Kind>Plain, E-8
  suite:    u8,
  version:  1,                ; envelope format version
  node_tag: h32,              ; MAC(STK, node_id); all zero for space-wide ops (E-8.1)
}
OpKind = &( version: 1, rewrap: 2, meta: 3, tree: 4, doc: 5, view: 6, mount: 7,
            moved: 8, tombstone: 9, snapshot: 10, objection: 11 )
```

- **AD** = `ctx("fsync op v1") || space_id || cbor(envelope \ {ct})` ("every field above"
  in spec 6.2 = all fields except `ct`).
- L1: `len(ct)` is a positive multiple of 256 (E-9.4); `plain` matches `kind` (E-8);
  `suite` >= the space's `min_suite` and equal to the batch's `suite` (E-2.8);
  `version_id` recomputes (E-8.2).

---

## E-8 Op `plain` fields

### E-8.1 Table

`plain` carries only what the server needs for retention, GC, quota and truncation (spec 6.2).

| kind | `plain` | `node_tag` |
| --- | --- | --- |
| 1 `version` | `VersionPlain` | the node's tag |
| 2 `rewrap` | `RewrapPlain` | the node's tag |
| 3 `meta` | `h''` (empty) | the node's tag (prolly-tree.md for multi-node ops) |
| 4 `tree` | `h''` | tag of the node the op primarily touches (prolly-tree.md) |
| 5 `doc` | `h''` | the document node's tag |
| 6 `view` | `ViewPlain` | zero |
| 7 `mount` | `MountPlain` | `MAC(STK, NODE_TAG, node_id)` of the **new** mount node (`MountBody.node_id`) |
| 8 `moved` | `MovedPlain` | the node's tag |
| 9 `tombstone` | `TombstonePlain` | the node's tag |
| 10 `snapshot` | `SnapshotPlain` | the document node's tag, or zero for a whole-space snapshot |
| 11 `objection` | `ObjectionPlain` | zero |

```cddl
VersionPlain = {
  parents:     [* h32],      ; version IDs superseded; sorted ascending, unique
  edges_hash:  h32,          ; E-8.3
  version_id:  h32,          ; E-8.2
  manifest_id: h32,
}
RewrapPlain    = { version_id: h32 }
TombstonePlain = { parents: [+ h32], version_id: h32 }   ; sorted, unique
MovedPlain     = { parents: [* h32], version_id: h32 }   ; sorted, unique; empty for a node
                                                         ; without versions (folders etc.)
MountPlain     = { child_space: id16 }
ViewPlain      = { name_tag: h32, edges_hash: h32, manifest_id: h32 }   ; name_tag = MAC(STK, ...) spec 9.3
SnapshotPlain  = { edges_hash: h32, manifest_id: h32 }
ObjectionPlain = { checkpoint_n: u32 }                   ; keyring index of the disputed checkpoint
```

### E-8.2 `version_id` and markers (spec 8.1, 8.3)

```
version_id = H( ctx("fsync version id v1") || node_tag || content
                || u32le(len(parents)) || parents[0] || ... || parents[k-1] )
```

with `parents` in the sorted order of `plain`, and `content`:

| kind | `content` (32 B) |
| --- | --- |
| `version` | `manifest_id` |
| `tombstone` | `TOMBSTONE_MARKER = H(ctx("fsync tombstone v1"))` = `1bd10191bdb49bda042f36240a4d8e82f36b364c1c30c10a8b29aa934ecccc03` |
| `moved` | `MOVED_MARKER = H(ctx("fsync moved v1"))` = `b791e977a13916a27262a5413ab6e3a2a248a1a95e320861e1e23b942213b27a` |

The server MUST recompute `version_id` (L1). `node_tag` is the envelope's. A `moved` op on a
node that has no version heads has empty `parents`, so
`version_id = H(ctx("fsync version id v1") || node_tag || MOVED_MARKER || u32le(0))`.
A `tombstone` always names at least one head; a writer deleting a node without heads emits
only the `tree` delete (prolly-tree.md PT-7.4).

### E-8.3 Edge list and `edges_hash` (spec 5.3)

```
edges_hash = H( ctx("fsync edges v1") || id_0 || id_1 || ... || id_{k-1} )
```

Each `id_i` is a 32-byte chunk ID; no count prefix (fixed width). An empty edge list (inline
object) gives `H(ctx("fsync edges v1"))` =
`4d8f6f59b2ce4ce6729ac2fd5e75434f94fdbaef98f5ef724e7ccad3eddb438c`. The `chunk_ids` of
`EdgesRequest` slices, concatenated in `offset` order, are exactly this list. Which IDs are in
the list and in what order is chunker.md's decision (E-18.2).

---

## E-9 Op payloads (inside `ct`) and padding

### E-9.1 Plaintext layout

```
padded_plaintext = cbor(PayloadHeader) || cbor(PayloadBody) || 0x00 * p
ct               = XChaCha20-Poly1305(K_op(SEK_epoch), nonce, AD (E-7), padded_plaintext)
```

The plaintext begins with the payload header (spec 6.2, 6.8). It is two concatenated CBOR
items followed by zero padding.

### E-9.2 Payload header

```cddl
PayloadHeader = {
  doc_id:         id16 / null,     ; the document's node_id for doc and document snapshot
                                   ; payloads; null for every other payload
  engine:         tstr,            ; "fsync-tree" for every non-doc kind; "loro" for doc payloads
  payload_type:   OpKind,          ; MUST equal the envelope kind
  engine_version: u32,             ; 1 or 2 for "fsync-tree", Loro binary format major (1) for "loro"
}
```

- Non-doc kinds (`version`, `rewrap`, `meta`, `tree`, `mount`, `moved`, `tombstone`,
  `snapshot`, `view`, `objection`) carry `engine = "fsync-tree"`. Writers use
  version 1 by default. Once a signed policy requires version 2, writers use
  version 2. Both versions remain readable on a version 2 client. A `doc` payload has a non-null `doc_id`. A document `snapshot`
  has a present `doc_id` equal to the body's `node_id`, including the
  all-zero ID for a promoted document root. Other payloads have null `doc_id`.
- **Engine version rule** (spec 6.8; normative here, prolly-tree.md PT-7.1 rule 4 cites
  it): let `V` = `PolicyBody.min_engine[engine]` of the newest `policy` entry with index
  `< batch.keyring_len` of the op's batch, or 1 if there is none or it has no such key
  (`KeyringState::min_engine_at(batch.keyring_len, engine)`, E-21.2). A payload **takes
  effect iff `engine_version <= V`**, and it is interpreted with the semantics of **its own**
  `engine_version` (not V's). A payload with `engine_version > V` has no effect on every
  client (L3). There is **no lower bound**: a payload with `engine_version < V` is not
  rejected for its version. A client whose implemented version of that engine is `< V`
  MUST refuse to open the space. `min_engine["fsync-tree"]` thus applies to every
  non-doc payload. `engine_version` is `u32` everywhere (header, Rust types, policy).

### E-9.3 Payload bodies

```cddl
PayloadBody = VersionBody / RewrapBody / MetaBody / TreeBody / DocBody / ViewBody /
              MountBody / MovedBody / TombstoneBody / SnapshotBody / ObjectionBody

FkWrap = bstr .size 73        ; SymWrap (E-3.4): sym_wrap(K_fk(node_id) of the op's epoch, FK,
                              ;   SymWrapAd::FileKey{space_id, epoch, version_id}) (crypto.md 0x11);
                              ; for a SnapshotBody, version_id := the snapshot's manifest_id

VersionBody = {               ; spec 8.1
  name:       tstr,           ; node name at this version
  size:       uint,           ; plaintext size in bytes
  mtime:      int,            ; milliseconds since the Unix epoch, UTC
  fk_wrap:    FkWrap,
  node_id:    id16,
  media_type: tstr,           ; e.g. "audio/flac"; "" if unknown
}
RewrapBody    = { fk_wrap: FkWrap, node_id: id16, version_id: h32 }   ; under the rewrap op's epoch
TombstoneBody = { node_id: id16 }
MovedBody     = { node_id: id16, dest_space: id16 }
MountBody     = { name: tstr, parent: id16, node_id: id16, child_space: id16 }
                ; node_id: a fresh node_id for the new mount node (kind 3); parent, name: its
                ; place in the tree (prolly-tree.md PT-6.3, PT-7.7); child_space = MountPlain's
ObjectionBody = { reason: tstr, checkpoint_n: u32 }
ViewBody      = { seq: u64, name: tstr, version: u32, code_hash: h32 } ; root in ViewPlain
SnapshotBody  = {             ; E-17 issue 40
  seq:     u64,               ; prolly-tree.md's at_seq: the log position whose state it holds
  state:   h32,               ; document digest, tree hash or object manifest ID (below)
  fk_wrap: FkWrap,            ; version_id in the FkWrap AD = SnapshotPlain.manifest_id
  node_id: id16,              ; the document node; all zero for a whole-space snapshot
}
DocBody       = bstr          ; one bounded, single-peer Loro update (client.md C-9.3)
MetaBody      = any           ; one CBOR item, defined by prolly-tree.md
TreeBody      = any           ; one CBOR item, defined by prolly-tree.md
```

L3 (client) checks: header decodes and `payload_type = kind`; `engine` is the one E-9.2
prescribes for the kind and `doc_id` is null or set as E-9.2 says; `engine_version <= V`
(E-9.2 engine version rule; no lower bound); body decodes per kind; the `node_id` of the
body, where present, satisfies `node_tag = MAC(STK, NODE_TAG, node_id)`.
A snapshot with null `doc_id` instead requires zero `node_tag` and zero
`node_id`. `RewrapBody.version_id = plain.version_id`, and
`MountBody.child_space = plain.child_space`. Check that the `fk_wrap`
opens when applicable. A failed check rejects that operation (E-2.8).

Snapshot interpretation in the PoC depends on the signed batch.

- A document reference uses a present `doc_id` and the PT-5.7 document
  digest at `seq`. A promoted document at ROOT has the normal MAC of its
  all-zero ID. Its sealed object is self-contained and has no child edges.
- A whole-space snapshot has null `doc_id` and the tree `state_hash` at
  `seq`. A signed keyring checkpoint still uses its separate E-6.3 format.
- [Application streams](../streams.md) reuse a null-`doc_id` snapshot as
  the second operation of a two-operation object batch. Here `state` equals
  the immutable manifest ID and `seq` may not exceed the batch's `seen_seq`.
  The client verifies the marker, manifest, edges, epoch and signed file-key
  wrap together. See [BlobRef::signed](../../../crates/fsync-client/src/blobs.rs).
  This extension assigns no new endpoint or operation number.

### E-9.4 Padding (spec 6.2 "multiple of 256 B")

- Let `u = len(cbor(PayloadHeader) || cbor(PayloadBody))`. Writers MUST choose
  `p` so that `u + p + 16 = 256 * m` with the smallest `m >= 1`. Writers MAY use a larger `m`
  to hide sizes; the reference client does not.
- Server (L1): `len(ct) mod 256 = 0` and `len(ct) >= 256`.
- Reader (L3) removal: decode exactly one `PayloadHeader` item, then exactly one body item;
  every remaining byte MUST be `0x00`. Readers MUST NOT require minimal padding.

---

## E-10 Batch, Merkle root, log head

### E-10.1 `Batch` (spec 6.3, plus `suite`)

```cddl
; canonical order
Batch = {
  ops:         [+ OpEnvelope],   ; at least one op
  sig:         bstr,
  root:        h32,              ; E-10.2
  suite:       u8,
  seen_seq:    u64,              ; 0 = empty log
  space_id:    id16,
  device_id:   id16,
  seen_head:   h32,              ; head at seen_seq; HEAD_0 when seen_seq = 0
  account_id:  h32,
  device_seq:  u64,              ; first batch of a device in a space is 1
  keyring_len: u32,              ; number of keyring entries the signer had verified (>= 2)
}
```

- Signing input: `ctx("fsync batch v1") || cbor(batch \ {ops, sig})`.
- Size limit (spec 6.3, `max_batch_bytes`): `len(cbor(batch)) <= 1 MiB`.
- L1: `ops` non-empty; `root` correct; every op L1-valid.

### E-10.2 Merkle root over ops (RFC 6962 shape)

```
leaf_i          = H( ctx("fsync merkle leaf v1") || cbor(ops[i]) )
node(l, r)      = H( ctx("fsync merkle node v1") || l || r )
MTH([])         = H( ctx("fsync merkle empty v1") )           ; defined, never valid in a Batch
MTH([x])        = x
MTH(L), n >= 2  = node( MTH(L[0..k]), MTH(L[k..n]) ),  k = largest power of two < n
root            = MTH([leaf_0, ..., leaf_{n-1}])
```

`cbor(ops[i])` is the exact op encoding inside the batch. Odd counts need no duplication: the
split rule handles them (3 leaves: `node(node(l0, l1), l2)`).

### E-10.3 Batch ID

`batch_id = H(ctx("fsync batch id v1") || cbor(batch))`, the full batch including `ops`
and `sig`. It is the "BLAKE3(batch)" of spec 6.4 step 4 (E-17 issue 3) and the identity used
for idempotent appends.

### E-10.4 Log head (spec 6.4 step 4)

```
HEAD_0     = 32 zero bytes                      ; head of the empty log, seq 0
head_seq   = H( ctx("fsync log head v1") || head_{seq-1} || batch_id(batch_seq) ),  seq >= 1
```

The first batch of a space has `seq = 1`.

### E-10.5 Records carrying batches

```cddl
LogRecord = [ seq: u64, head: h32, batch: Batch ]   ; API, unchanged; batch embedded as a map
```

### E-10.6 Write links

A write link signs batches with its link signing key: `account_id = link_id`,
`device_id = link_id[0..16]`, `device_seq` counted per link. (Write links are outside milestone
1 but the encoding is fixed here.)

---

## E-11 Invitations

### E-11.1 Invite link and secret

- Link: `https://<instance>/invite/<invite_id as Hex>`; when self-delivered, append
  `#<B64(I)>` where `I` is 32 random bytes, the invite secret of crypto.md C-20 (spec 7.4
  Trust).
- `K_inv = KDF(I, "fsync invite mac key v1", "")` (crypto.md C-20). `I` itself is never
  stored in the keyring. `InviteCreate.secret` holds KEM wraps of **`K_inv`** (not `I`) to the
  account key of every person admin and the owner, direct or inherited, at the moment the
  invite entry is signed, sorted by `member`, purpose
  `InviteMacKeyToAdmin{space_id, invite_id, member, key_id, key_gen}` (E-6.5). Ordinary
  members (readers, writers, links) cannot obtain `K_inv`, so a reader colluding with the
  server cannot forge an acceptance (crypto.md S-10, E-17 issue 12).
- Completion rule (crypto.md C-20): for an invite with non-null `secret`, an admin device
  completes it only if it can unwrap `K_inv` from a wrap addressed to its account and the
  acceptance `mac` verifies (absent `mac` = failure); otherwise it leaves the invite to
  another admin or cancels it.
- `email` is stored as entered after trimming ASCII whitespace; the server compares it with the
  verified email claim case-insensitively in ASCII.

### E-11.2 `Acceptance` (API, POST /v1/invites/{id}/accept)

```cddl
; canonical order (API lists the same fields in another order)
Acceptance = {
  ? mac:          h32,     ; present iff the invite has a secret
  sig:            bstr,
  suite:          u8,
  space_id:       id16,
  device_id:      id16,    ; a device that holds account_key_id
  invite_id:      id16,
  account_id:     h32,
  account_key_id: h32,
}
```

- `mac = MAC(K_inv, "fsync invite accept v1", cbor(acceptance \ {mac, sig}))`,
  `K_inv = KDF(I, "fsync invite mac key v1", "")`. Computed only by
  `fsync_crypto::invite::acceptance_mac(&K_inv, &acceptance.mac_input())`, where proto's
  `Acceptance::mac_input()` returns exactly `cbor(acceptance \ {mac, sig})`.
- `sig = Sign(DSig, "fsync invite acceptance v1", cbor(acceptance \ {sig}))`; the signed
  part includes `mac` when present. Proto: `Acceptance::signed_body()`; crypto.md's
  `ACCEPTANCE_SIG` constant carries this string.
- The admin device wraps to `account_key_id` at the generation current in the account chain it
  verified; that chain length becomes `MemberRecord.chain_len`.

---

## E-12 Live messages (spec 6.6, API `Live`)

```cddl
; canonical order
Live = {
  ct:        bstr,          ; nonce || AEAD under K_live_enc of `epoch`, E-12.1
  mac:       h32,
  seq:       u64,           ; sender's verified log position
  head:      h32,           ; head at seq
  epoch:     u32,           ; E-17 issue 6
  counter:   u64,           ; +1 per message from this device in this space; starts at 1
  space_id:  id16,
  device_id: id16,
}
LivePlain = LiveOps / LivePresence
LiveOps = {
  ops:              [+ LiveOp],
  type:             "ops",
  until_device_seq: u64,    ; device_seq of the durable batch that will carry these ops
}
LiveOp = { kind: OpKind, payload: bstr, node_tag: h32 }   ; payload = cbor(PayloadHeader) || cbor(PayloadBody), unpadded
LivePresence = { data: bstr, type: "presence" }           ; application-defined bytes
```

### E-12.1 Live cryptography

The cryptography is crypto.md C-16, with `epoch` taken from the `Live.epoch` field (receivers
use it directly; no trial decryption):

```
K_live           = KDF(SEK_epoch, "fsync live key v1", "")                 ; crypto.md C-13.1
K_live_enc       = KDF(K_live, "fsync live enc key v1", "")
K_live_mac(dev)  = KDF(K_live, "fsync live mac key v1", device_id)
hdr              = space_id (16) || u32_be(epoch) || device_id (16) || u64_be(counter)
ct  (Live.ct)    = nonce (24, random) || XChaCha20-Poly1305.Seal(K_live_enc, nonce,
                     "fsync live ad v1" || hdr, cbor(LivePlain) || 0x00 * p)
mac (Live.mac)   = MAC(K_live_mac(device_id), "fsync live v1",
                     hdr || u64_be(seq) || head (32) || ct)
```

- `p` is chosen as in E-9.4 (zero padding, smallest) so that `len(ct) - 24` is a multiple of
  256; readers decode exactly one `LivePlain` item and require the rest to be `0x00`.
- `counter` is per `(space_id, device_id)` and starts at 1 (not per connection).
- Receivers verify `mac` in constant time before decrypting, and drop (never apply) a message
  whose MAC, AEAD, padding or counter (must exceed the last one seen for
  `(space_id, device_id)`) fails. They discard its ops when a batch from the same device with
  `device_seq >= until_device_seq` commits, or after 5 s.
- Proto provides `Live::header() -> fsync_crypto::live::LiveHeader` and calls only
  `fsync_crypto::live::{seal, open, mac, verify_mac}`.

---

## E-13 Realtime frames (API "Realtime channel")

### E-13.1 Framing

Each WebSocket binary message (or WebTransport stream message) carries exactly one CBOR item:

```cddl
Message = [ type: MsgType, id: u64, body: any ]
MsgType = "HELLO" / "CHALLENGE" / "PROVE" / "WELCOME" / "SUBSCRIBE" / "UNSUBSCRIBE" /
          "APPEND" / "KEYRING_APPEND" / "ACK" / "REJECT" / "BATCHES" / "KEYRING" /
          "LIVE" / "NOTIFY" / "PING" / "PONG"
```

- Client requests use `id >= 1`, unique per connection; replies echo the request `id`;
  server pushes use `id = 0`. `LIVE` uses `id = 0` in both directions.
- `PING`/`PONG` body is `null`.
- The whole frame is canonical CBOR (L1); unknown keys in unsigned bodies are ignored (E-2.5).

### E-13.2 Bodies

```cddl
; canonical order within each map
Hello     = { client_nonce: bstr .size 32, session_token: tstr }
Challenge = { server_nonce: bstr .size 32 }
Prove     = { mac: h32 }                             ; E-13.3 (crypto.md C-17.4)
Welcome   = { expires: tstr }                        ; Time (E-15.3)

Subscribe   = { spaces: [+ [ space_id: id16, seq: u64, keyring_n: u32 ]] }
              ; seq: last verified log position (0 = none); keyring_n: index of the newest
              ; verified keyring entry (a client MUST hold and verify genesis before subscribing)
Unsubscribe = { spaces: [+ id16] }

; APPEND body: Batch (E-10.1). KEYRING_APPEND body: KeyringAppend (E-14.1).
Ack = {                                  ; reply to APPEND: seq and head; to KEYRING_APPEND: spaces and batches
  ? seq:     u64,
  ? head:    h32,
  ? spaces:  [* AckSpace],
  ? batches: [* AckBatch],
}
AckSpace = { space_id: id16, keyring_n: u32, keyring_hash: h32 }
AckBatch = { seq: u64, head: h32, space_id: id16 }

Reject = {                               ; Problem (API Errors) in CBOR; only `code` required
  ? api: tstr, ? seq: u64, code: tstr, ? type: tstr, ? title: tstr, ? detail: tstr,
  ? region: tstr, ? status: uint, ? keyring_n: u32, ? oldest_seq: u64, ? retry_after: uint,
  * tstr => any
}

Batches = { records: [+ LogRecord], space_id: id16 }
Keyring = { entries: [+ KeyringEntry], space_id: id16 }
; LIVE body: Live (E-12)
Notify  = { ref: tstr, kind: tstr }      ; IDs in `ref` as Hex; enrollment_id as given
```

### E-13.3 Connect MAC (spec 12.1)

Normative in crypto.md C-17.4:
`Prove.mac = MAC(K_sess, "fsync connect v1", client_nonce (32) || server_nonce (32))`,
computed only by `fsync_crypto::session::SessionKey::connect_mac` (proto's
`auth::connect_mac` forwards to it). No TLS exporter in v1; `Prove` has no
`channel_binding` key (an unknown key sent by a peer is ignored, E-2.5).

---

## E-14 Other API CBOR bodies, session and request MACs, manifest grants

### E-14.1 API CBOR bodies (unchanged from the API, written canonically)

```cddl
SpaceCreate   = [ genesis: KeyringEntry, epoch0: KeyringEntry ]
KeyringAppend = {
  ? expect:   { * id16 => h32 },   ; space_id => head it must still have
  ? batches:  [* Batch],
  entries:    [+ KeyringEntry],    ; a genesis entry here creates that space (promotion, spec 7.5)
  ? lease_id: tstr,
}
ChunkUpload = [ chunk_id: h32, locality: h32, ciphertext: bstr ]
ChunkRead   = [ chunk_id: h32, ciphertext: bstr ]
```

Sequences (`application/cbor-seq`): `GET .../chain` (ChainEntry), `GET .../keyring`
(KeyringEntry), `GET .../log` (LogRecord), `PUT .../chunks` (ChunkUpload),
`POST .../chunks/read` (ChunkRead).

### E-14.2 Times in CBOR

Every time in a CBOR structure is `time = uint` seconds since the Unix epoch (UTC), except
`VersionBody.mtime` (ms, `int`) and `Welcome.expires` (API: `tstr`, E-15.3 format).

### E-14.3 Request MAC (API Conventions "Who may call")

Normative byte for byte in crypto.md C-17.3 (raw length-prefixed concatenation, big-endian,
no CBOR): `FSync-MAC = B64(MAC(K_sess, "fsync request v1", u16_be(len(method)) ||
method || u32_be(len(target)) || target || body_hash || u64_be(timestamp)))`. Proto's
`auth::request_mac` / `auth::verify_request_mac` only forward to
`fsync_crypto::session::SessionKey::{request_mac, verify_request_mac}`.

### E-14.4 Session proof signature (spec 14.2, API `SessionProveRequest`)

Normative byte for byte in crypto.md C-17.1 (raw length-prefixed concatenation, no CBOR;
`SessionSigned` is deleted). Proto's `auth::sign_session` / `auth::verify_session` only
forward to `fsync_crypto::session::{sign_session, verify_session}` with a
`SessionTranscript`.

### E-14.5 Ops and keyring entries from links and machines

No change: machine accounts use their own `account_id`/`device_id`; links per E-10.6.

### E-14.6 Manifest grant (spec 14.5; API Status: "undefined")

```cddl
GrantSigned = {                  ; canonical order
  quota:     uint / null,        ; manifest `quota` parsed (E-15.4), null if absent
  key_id:    tstr,               ; MeteringKey.key_id
  expires:   tstr,               ; Grant.expires, "YYYY-MM-DD", byte for byte
  trusted:   bool,               ; Grant.trusted, false if absent
  metering:  "account" / "none", ; manifest `metering`, "account" if absent
  namespace: tstr,               ; manifest `namespace`
}
```

`Grant.sig = B64(composite signature by the metering key over
ctx("fsync manifest grant v1") || cbor(GrantSigned))`, suite `MeteringKey.suite`. A grant
is valid until `expires` + 1 day, 00:00:00Z.

---

## E-15 JSON encodings (API Conventions)

### E-15.1 General

- serde + serde_json 1.0.157. Field names exactly as in the API (snake_case).
- `?` members: `Option<T>` with `#[serde(default, skip_serializing_if = "Option::is_none")]`.
  `T | null` members: `Option<T>`, always serialized (as `null`).
- Unknown members are ignored (no `deny_unknown_fields`).
- `Bytes` and other counts: JSON integers, `u64`.

### E-15.2 `Hex` and `B64`

- `Hex`: lowercase `[0-9a-f]`, even length; fixed-size IDs require exactly `2 * size` digits.
  Decoders MUST reject uppercase.
- `B64`: RFC 4648 section 5 base64url, no `=` padding. Decoders MUST reject padding, characters
  outside the alphabet, length `mod 4 = 1`, and non-zero unused trailing bits.
- Hand-written (no `hex`/`base64` crate dependency), in `fsync_proto::json`.

### E-15.3 `Time` and dates

- `Time` emitted as `YYYY-MM-DDTHH:MM:SSZ` (UTC, no fraction). Accepted on input: the same,
  optionally with `.` and 1-9 fraction digits (truncated to seconds); `T` and `Z` uppercase
  only; no other offsets. Range years 1970..9999. Rust: `Time(u64)` seconds, hand-written
  civil-date conversion (no `chrono`/`time` dependency).
- `Grant.expires`: `Date`, `YYYY-MM-DD`.

### E-15.4 Quota strings (`Manifest.quota`)

Grammar `^(0|[1-9][0-9]*)(B|KiB|MiB|GiB|TiB)$`, value `n * 1024^k`, MUST fit in `u64`.
`"50GiB"` = 53687091200.

### E-15.5 Additive JSON members (added; server.md SI-9, SI-22, SI-47, S-9.4.7)

Members the API does not define but server and client both rely on (E-17 issue 48). They
live in the shared `api` types (E-16.3), so neither side can omit them:

| Type | Member | JSON | Rust | Rule |
| --- | --- | --- | --- | --- |
| `EnrollmentCreateResponse` | `account_id` | `Hex` (32 B) | `Option<AccountId>` | always serialized by the server; `#[serde(default)]` when decoding (SI-47) |
| `Enrollment` | `account_id` | `Hex` (32 B) | `Option<AccountId>` | same (SI-47) |
| `MasterBlob` | `account_id` | `Hex` (32 B) | `Option<AccountId>` | same (SI-47) |
| `Problem` | `account_id`, `space_id` | `Hex` | `Option<..>` | E-16.3 `error` (SI-47, S-11.3) |
| `ReadRequest` | `via` | `Hex[]` (32 B each), ≤ 64 | `Option<Vec<ManifestId>>` | omitted when absent (`skip_serializing_if`); more than 64 → `invalid_request` (S-9.4.7) |
| `Me` | `kind` | `"person" \| "machine"` | `AccountKind` | always serialized (SI-22); `#[serde(default)]` = person when decoding |
| `Me` | `owner` | `Hex \| null` | `Option<AccountId>` | always serialized; non-null iff `kind = "machine"` (SI-22) |
| `AccountCreateRequest` | machine form | `{kind: "machine", entry: B64}` | enum variant | untagged enum: person form `{id_token, entry, master_blob}`, machine form `{kind: "machine", entry}` (SI-9) |

`AccountCreateRequest` decoding: an object with `kind` is the machine form (`kind` MUST be
`"machine"`); otherwise the person form, whose three members are required. The variants are
listed machine first so serde's untagged matching cannot read a machine body as a person
body.

---

## E-16 Rust API of `fsync-proto` (codec and types)

Dependencies: `fsync-crypto` (path), `blake3 = "1.8.9"`, `serde = { version = "1.0.230",
features = ["derive"] }`, `serde_json = "1.0.157"`, `thiserror = "2.0.21"`. Probed: builds
native and `wasm32-unknown-unknown`.

### E-16.1 `codec`

```rust
pub mod codec {
    #[derive(Debug, thiserror::Error, PartialEq, Eq)]
    pub enum DecodeError {
        #[error("unexpected end of input")] Truncated,
        #[error("non-shortest head")] NonCanonicalHead,
        #[error("forbidden item (major {major}, info {info})")] Forbidden { major: u8, info: u8 },
        #[error("expected {expected}")] UnexpectedType { expected: &'static str },
        #[error("invalid UTF-8")] InvalidUtf8,
        #[error("map keys out of canonical order or duplicated")] KeyOrder,
        #[error("unknown key {0}")] UnknownKey(String),
        #[error("missing key {0}")] MissingKey(&'static str),
        #[error("wrong length: expected {expected}, got {got}")] WrongLength { expected: usize, got: usize },
        #[error("integer out of range")] OutOfRange,
        #[error("trailing bytes")] TrailingBytes,
        #[error("nesting too deep")] TooDeep,
        #[error("invalid value: {0}")] Invalid(&'static str),   // L1 rule violations
    }
    pub type Result<T> = core::result::Result<T, DecodeError>;

    pub struct Encoder { /* buf: Vec<u8> */ }
    impl Encoder {
        pub fn new() -> Self;
        pub fn u64(&mut self, v: u64);
        pub fn i64(&mut self, v: i64);
        pub fn bool(&mut self, v: bool);
        pub fn null(&mut self);
        pub fn bytes(&mut self, v: &[u8]);
        pub fn text(&mut self, v: &str);
        pub fn array(&mut self, len: usize);          // head only
        pub fn map(&mut self, len: usize);            // head only; caller writes keys in canonical order
        pub fn embedded<T: Encode + ?Sized>(&mut self, v: &T); // bstr .cbor T
        pub fn raw(&mut self, canonical_item: &[u8]); // already-canonical item
        pub fn into_vec(self) -> Vec<u8>;
    }

    pub struct Decoder<'a> { /* buf, pos, depth */ }
    impl<'a> Decoder<'a> {
        pub fn new(buf: &'a [u8]) -> Self;
        pub fn is_at_end(&self) -> bool;
        pub fn u64(&mut self) -> Result<u64>;
        pub fn u32(&mut self) -> Result<u32>;
        pub fn u8(&mut self) -> Result<u8>;
        pub fn i64(&mut self) -> Result<i64>;
        pub fn bool(&mut self) -> Result<bool>;
        pub fn null(&mut self) -> Result<()>;
        pub fn peek_null(&self) -> Result<bool>;
        pub fn bytes(&mut self) -> Result<&'a [u8]>;
        pub fn fixed<const N: usize>(&mut self) -> Result<[u8; N]>;
        pub fn text(&mut self) -> Result<&'a str>;
        pub fn array(&mut self) -> Result<usize>;      // count, checked against remaining input
        pub fn map(&mut self) -> Result<usize>;
        pub fn skip(&mut self) -> Result<()>;           // one canonical item
        pub fn raw(&mut self) -> Result<&'a [u8]>;      // bytes of the next item
        pub fn embedded<T: Decode>(&mut self) -> Result<T>; // bstr .cbor T, fully consumed
        /// Maps with dynamic keys (E-16.1 rules below): reads the map head, then yields one
        /// (key, value) pair per entry as sub-decoders over exactly that item's bytes.
        pub fn map_entries(&mut self) -> Result<MapEntries<'a, '_>>;
    }

    /// Iterator over a map's entries. Each `next()` checks that the encoded key bytes are
    /// strictly greater (bytewise, E-2.3 rule 3) than the previous key's, else
    /// `Err(KeyOrder)` (covers out-of-order and duplicate keys); the caller decodes the key
    /// and the value from the yielded decoders and must consume each fully (checked on the
    /// next `next()`, else `TrailingBytes`). Dropping it early leaves the parent decoder
    /// positioned after the entries already read; call `finish()` to require exhaustion.
    pub struct MapEntries<'a, 'd> { /* d, remaining, last_key: &'a [u8] */ }
    impl<'a, 'd> Iterator for MapEntries<'a, 'd> {
        type Item = Result<(Decoder<'a> /* key */, Decoder<'a> /* value */)>;
    }
    impl<'a, 'd> MapEntries<'a, 'd> { pub fn finish(self) -> Result<()>; }

    /// Decodes a map whose fields are requested in canonical key order.
    pub struct MapDecoder<'a, 'd> { /* d, remaining, last_key, lenient */ }
    impl<'a, 'd> MapDecoder<'a, 'd> {
        pub fn strict(d: &'d mut Decoder<'a>) -> Result<Self>;   // unknown keys => UnknownKey
        pub fn lenient(d: &'d mut Decoder<'a>) -> Result<Self>;  // unknown keys skipped
        pub fn req<T: Decode>(&mut self, key: &'static str) -> Result<T>;
        pub fn opt<T: Decode>(&mut self, key: &'static str) -> Result<Option<T>>; // key may be absent
        pub fn req_int<T: Decode>(&mut self, key: u64) -> Result<T>;              // uint key (major 0)
        pub fn opt_int<T: Decode>(&mut self, key: u64) -> Result<Option<T>>;
        pub fn finish(self) -> Result<()>;                        // no keys left (strict)
    }
    // Encoder side: Encoder::map(len) then keys in canonical order; for dynamic keys,
    // `encode_map_sorted(e, entries: impl IntoIterator<Item = (Vec<u8> /* key cbor */, Vec<u8> /* value cbor */)>)`
    // sorts by encoded key bytes and rejects duplicates (debug_assert).
    pub fn encode_map_sorted(e: &mut Encoder, entries: impl IntoIterator<Item = (Vec<u8>, Vec<u8>)>);

    pub trait Encode {
        fn encode(&self, e: &mut Encoder);
        fn to_cbor(&self) -> Vec<u8> { let mut e = Encoder::new(); self.encode(&mut e); e.into_vec() }
    }
    pub trait Decode: Sized {
        fn decode(d: &mut Decoder<'_>) -> Result<Self>;
    }
    // Option<T>: encodes/decodes `T / null`. Vec<T>: array. [u8; N]: bstr .size N.
    // Bytes (Vec<u8> newtype): bstr. String: tstr. bool, u8, u32, u64, i64: as named.

    pub fn from_slice<T: Decode>(bytes: &[u8]) -> Result<T>;            // exactly one item
    pub fn from_seq<T: Decode>(bytes: &[u8]) -> SeqIter<'_, T>;         // cbor-seq
    pub struct SeqIter<'a, T> { /* ... */ }
    impl<'a, T: Decode> Iterator for SeqIter<'a, T> { type Item = Result<T>; }
}
```

Rules for implementers: every struct has `const KEYS: &[&str]` in canonical order and a unit
test asserting it is sorted by (length, bytes); `encode` writes keys in that order; `decode`
calls `req`/`opt` in that order. `MapDecoder::req` peeks the next key: equal → decode;
smaller → unknown key (strict: error, lenient: skip); larger or end → `MissingKey`.

Integer and dynamic keys (E-17 issue 41). Every map in every crate (`fsync-proto`,
`fsync-tree`, `fsync-prolly`, client local records) is decoded through these three
entry points and no other, so canonical order is enforced in one place:

- **Fixed text keys:** `MapDecoder::req`/`opt` (all E-5..E-14 structures).
- **Fixed integer keys:** `MapDecoder::req_int`/`opt_int`, in ascending key order (for
  `uint` keys, bytewise order of the encoding equals numeric order); a struct with integer
  keys has `const KEYS: &[u64]` sorted ascending, with the same unit test. Used by
  prolly-tree.md's `NodeRecord`, `Head`, `DocState`, `Snapshot` (PT-5.3) and any client
  record with integer keys. A struct MUST NOT mix text and integer keys.
- **Dynamic keys:** `Decoder::map_entries` (and `encode_map_sorted` to write), e.g.
  `PolicyBody.min_engine` (`tstr => u32`), `KeyringAppend.expect` (`id16 => h32`), the
  `MetaBody` `set` map of prolly-tree.md, client maps keyed by IDs. Lenient structures that
  ignore unknown keys also use `MapDecoder::lenient`, which applies the same order check
  to skipped keys.

### E-16.2 `ids`

```rust
pub mod ids {
    // All: Copy, Eq, Ord, Hash, Debug (hex), Encode/Decode as bstr .size N,
    // serde as Hex; from_bytes(&[u8]) -> Option<Self>, as_bytes(), to_hex(), from_hex().
    pub struct SpaceId(pub [u8; 16]);   pub struct DeviceId(pub [u8; 16]);
    pub struct NodeId(pub [u8; 16]);    pub struct InviteId(pub [u8; 16]);
    pub struct AccountId(pub [u8; 32]); pub struct KeyId(pub [u8; 32]);
    pub struct MemberId(pub [u8; 32]);  // account_id or link_id
    pub struct NodeTag(pub [u8; 32]);   pub struct ChunkId(pub [u8; 32]);
    pub struct ManifestId(pub [u8; 32]); pub struct VersionId(pub [u8; 32]);
    pub struct BatchId(pub [u8; 32]);   pub struct Head(pub [u8; 32]);
    pub struct EntryHash(pub [u8; 32]); pub struct EdgesHash(pub [u8; 32]);
    pub struct MountKeyId(pub [u8; 32]); pub struct Hash32(pub [u8; 32]);
    pub const HEAD_0: Head = Head([0; 32]);
    pub const TOMBSTONE_MARKER: [u8; 32]; pub const MOVED_MARKER: [u8; 32]; // E-8.2 values

    pub fn account_id(entry0: &crate::chain::ChainEntry) -> AccountId;
    pub fn device_id(dsig_public: &[u8], dkem_public: &[u8]) -> DeviceId;
    pub fn key_id(public: &[u8]) -> KeyId;
    pub fn space_id(genesis: &crate::keyring::KeyringEntry) -> SpaceId;
    pub fn mount_key_id(mount_public: &[u8]) -> MountKeyId;
    pub fn link_id(kem_public: &[u8]) -> MemberId;
    pub fn version_id(node_tag: &NodeTag, content: &[u8; 32], sorted_parents: &[VersionId]) -> VersionId;
    pub fn edges_hash(chunk_ids: &[ChunkId]) -> EdgesHash;
}
```

### E-16.3 Structures

Module and type names (fields as in the CDDL, Rust snake_case identical to the CBOR keys;
`T / null` → `Option<T>`; opaque `bstr` → `Bytes`; `kind` + `body` pairs are exposed as an enum
while the raw `body` bytes are kept for hashing):

```rust
pub mod chain {
    pub struct ChainEntry { pub n: u32, pub sig: Bytes, pub body: ChainBody, pub prev: Hash32,
        pub suite: u8, pub signer: Signer, pub account_id: AccountId }
    pub enum Signer { Device(DeviceId), Master }
    pub enum ChainBody { Create(CreateBody), EnrollDevice(EnrollDeviceBody), AddKey(AddKeyBody),
        GrantKey(GrantKeyBody), RotateKey(RotateKeyBody), RemoveDevice(RemoveDeviceBody),
        RegisterMachine(RegisterMachineBody), RevokeMachine(RevokeMachineBody), MasterKey(MasterKeyBody) }
    impl ChainBody { pub fn kind(&self) -> &'static str; }
    pub struct DeviceKeys; pub struct PrimaryKey; pub struct KeyGrant; pub struct HolderGrant; pub struct RecoveryWrap;
    impl ChainEntry {
        pub const SIG_CTX: &'static str;           // fsync_crypto::ctx::CHAIN_SIG
        pub fn signed_body(&self) -> Vec<u8>;      // cbor(entry \ {sig}), E-3.2
        pub fn sign(&mut self, key: &SigKeyPair) -> Result<(), CryptoError>; // sig = key.sign(SIG_CTX, &[&signed_body()])
        #[cfg(any(test, feature = "test-vectors"))]
        pub fn signing_input(&self) -> Vec<u8>;    // ctx || signed_body; vectors only, never to crypto (E-3.2)
        pub fn hash(&self) -> EntryHash;           // E-3.3
    }
    // Wrap AD helpers return crypto.md types; no byte building in proto (E-5.3):
    impl KeyGrant    { pub fn ad(&self, account: &AccountId, device: &DeviceId) -> fsync_crypto::wrap::KemWrapAd; }
    impl HolderGrant { pub fn ad(&self, account: &AccountId, key: &KeyId, generation: u32) -> KemWrapAd; }
    pub fn primary_wrap_ad(account: &AccountId, key: &KeyId, generation: u32, primary_gen: u32) -> KemWrapAd;
    pub fn master_wrap_ad(account: &AccountId, primary_key: &KeyId, generation: u32) -> KemWrapAd;
    pub mod state;   // AccountState, E-21.1
}
pub mod keyring {
    pub struct KeyringEntry { pub n: u32, pub sig: Bytes, pub body: KeyringBody, pub prev: Hash32,
        pub suite: u8, pub log_seq: u64, pub log_head: Head, pub space_id: SpaceId,
        pub device_id: DeviceId, pub account_id: AccountId }
    #[repr(u8)] pub enum KeyringKind { Genesis = 1, Invite = 2, Member = 3, Epoch = 4,
        AccountKey = 5, Policy = 6, Checkpoint = 7 }
    pub enum KeyringBody { Genesis(GenesisBody), Invite(InviteBody), Member(MemberBody),
        Epoch(EpochBody), AccountKey(AccountKeyBody), Policy(PolicyBody), Checkpoint(CheckpointBody) }
    pub enum InviteBody { Create(InviteCreate), Cancel { invite_id: InviteId } }
    pub enum MemberBody { Add(MemberAdd), Remove { member: MemberId }, Change { record: MemberRecord } }
    pub enum History { Wrap { r#box: [u8; 73] },
        Bridge { r#box: [u8; 73], wraps: Vec<MemberWrap> /* may be empty */, parent_wrap: Option<ParentWrap> } }
    pub enum Role { Reader, Writer, Admin, Owner }  pub enum MemberKind { Person, Machine, Link }
    pub enum WrapType { Sek, Bridge }
    pub struct GenesisBody; pub struct InviteCreate /* secret: Option<Vec<MemberWrap>> */;
    pub struct MemberAdd; pub struct MemberRecord; pub struct LinkKeys; pub struct KeyWrap;
    pub struct MemberWrap; pub struct EpochBody /* stk_wrap, dk_wrap, mount_wrap: [u8; 73] */;
    pub struct ParentWrap { pub wrapped: Bytes, pub mount_key_id: MountKeyId, pub mount_public: Bytes }
    pub struct AccountKeyBody; pub struct PolicyBody; pub struct CheckpointBody;
    // EpochBody.wraps: Vec<MemberWrap>, possibly empty (E-6.3)
    impl KeyringEntry { pub const SIG_CTX: &'static str; pub fn signed_body(&self) -> Vec<u8>;
                        pub fn sign(&mut self, key: &SigKeyPair) -> Result<(), CryptoError>;
                        #[cfg(any(test, feature = "test-vectors"))] pub fn signing_input(&self) -> Vec<u8>;
                        pub fn hash(&self) -> EntryHash; }
    // E-6.5: each returns the crypto.md variant for that row; callers pass it to
    // fsync_crypto::wrap::{kem_wrap, kem_unwrap, sym_wrap, sym_unwrap}.
    pub enum WrapUse { Epoch, Bridge }
    impl MemberWrap {
        pub fn ad(&self, space: &SpaceId, epoch: u32, kind: MemberKind, used: WrapUse) -> KemWrapAd; // EpochKeyTo*/BridgeKeyTo*
        pub fn invite_ad(&self, space: &SpaceId, invite: &InviteId) -> KemWrapAd;                    // InviteMacKeyToAdmin
    }
    impl KeyWrap    { pub fn ad(&self, space: &SpaceId, record: &MemberRecord) -> KemWrapAd; }
    impl ParentWrap { pub fn ad(&self, space: &SpaceId, epoch: u32, parent: &SpaceId, used: WrapUse) -> KemWrapAd; // EpochKeyToParentMount / BridgeKeyToParentMount
                      pub fn mount_key(&self) -> Result<KemPublicKey, CryptoError>; }
    impl EpochBody  { pub fn stk_ad(&self, s: &SpaceId) -> SymWrapAd; pub fn dk_ad(&self, s: &SpaceId) -> SymWrapAd;
                      pub fn mount_ad(&self, s: &SpaceId) -> SymWrapAd; pub fn history_ad(&self, s: &SpaceId) -> SymWrapAd; }
    pub mod state;   // KeyringState, E-21.2
}
pub mod op {
    #[repr(u8)] pub enum OpKind { Version = 1, Rewrap = 2, Meta = 3, Tree = 4, Doc = 5, View = 6,
        Mount = 7, Moved = 8, Tombstone = 9, Snapshot = 10, Objection = 11 }
    pub struct OpEnvelope { pub ct: Bytes, pub epoch: u32, pub nonce: [u8; 24], pub plain: OpPlain,
        pub suite: u8, pub version: u8, pub node_tag: NodeTag }   // kind = plain.kind()
    pub enum OpPlain { Version(VersionPlain), Rewrap(RewrapPlain), Meta, Tree, Doc, View(ViewPlain),
        Mount(MountPlain), Moved(MovedPlain), Tombstone(TombstonePlain), Snapshot(SnapshotPlain),
        Objection(ObjectionPlain) }
    impl OpEnvelope { pub fn ad(&self, space: &SpaceId) -> Vec<u8>; pub fn kind(&self) -> OpKind; }
    pub struct PayloadHeader { pub doc_id: Option<NodeId>, pub engine: String,
        pub payload_type: OpKind, pub engine_version: u32 }
    pub enum PayloadBody { Version(VersionBody), Rewrap(RewrapBody), Meta(Raw), Tree(Raw), Doc(Bytes),
        View(ViewBody), Mount(MountBody), Moved(MovedBody), Tombstone(TombstoneBody),
        Snapshot(SnapshotBody), Objection(ObjectionBody) }  // Raw = one canonical CBOR item, unparsed
    pub fn pad_payload(header: &PayloadHeader, body: &PayloadBody) -> Vec<u8>;   // E-9.4, minimal
    pub fn unpad_payload(plaintext: &[u8], kind: OpKind) -> Result<(PayloadHeader, PayloadBody), DecodeError>;
    /// Every envelope field except `ct` and `nonce`; `kind` is `plain.kind()`.
    pub struct EnvelopeFields { pub epoch: u32, pub plain: OpPlain, pub suite: u8, pub version: u8, pub node_tag: NodeTag }
    /// Builds an op: random nonce (crypto aead::random_nonce), `pad_payload(header, body)`,
    /// `ct = aead::seal(k_op, nonce, OpEnvelope::ad(space), padded)`. Checks
    /// `header.payload_type == plain.kind()` (else `Err(SealError::KindMismatch)`).
    pub fn seal_op(k_op: &AeadKey, space: &SpaceId, fields: EnvelopeFields, header: &PayloadHeader,
        body: &PayloadBody) -> Result<OpEnvelope, SealError>;
    /// Opens an op: `aead::open` with `OpEnvelope::ad(space)`, then `unpad_payload(pt, env.kind())`.
    /// Both failures are L3 (the op has no effect, E-2.8); the engine version rule and the
    /// node_tag/fk_wrap checks of E-9.3 stay with the caller (they need keyring and STK).
    pub fn open_op(k_op: &AeadKey, space: &SpaceId, env: &OpEnvelope) -> Result<(PayloadHeader, PayloadBody), OpenError>;
    pub enum SealError { Rng(CryptoError), KindMismatch }
    pub enum OpenError { Aead(CryptoError), Payload(DecodeError) }
    pub const TREE_ENGINE: &str = "fsync-tree";   // E-9.2
    pub fn file_key_ad(space: &SpaceId, epoch: u32, version: &VersionId) -> SymWrapAd; // SymWrapAd::FileKey
}
pub mod plain { pub fn server_view(op: &OpEnvelope) -> Result<PlainInfo, DecodeError>; } // E-21.4
pub mod log {
    pub struct Batch { pub ops: Vec<OpEnvelope>, pub sig: Bytes, pub root: Hash32, pub suite: u8,
        pub seen_seq: u64, pub space_id: SpaceId, pub device_id: DeviceId, pub seen_head: Head,
        pub account_id: AccountId, pub device_seq: u64, pub keyring_len: u32 }
    impl Batch { pub const SIG_CTX: &'static str; pub fn signed_body(&self) -> Vec<u8>;
                 pub fn sign(&mut self, key: &SigKeyPair) -> Result<(), CryptoError>;  // after `root` is set
                 #[cfg(any(test, feature = "test-vectors"))] pub fn signing_input(&self) -> Vec<u8>;
                 pub fn id(&self) -> BatchId;
                 pub fn compute_root(ops: &[OpEnvelope]) -> Hash32; }
    pub fn verify_batch_static(..);   // E-21.3
    pub fn merkle_root(leaves: &[[u8; 32]]) -> [u8; 32];
    pub fn merkle_leaf(op_cbor: &[u8]) -> [u8; 32];
    pub fn next_head(prev: &Head, batch: &BatchId) -> Head;
    pub struct LogRecord { pub seq: u64, pub head: Head, pub batch: Batch }
}
pub mod invite { pub struct Acceptance; impl Acceptance {
        pub const SIG_CTX: &'static str;                // "fsync invite acceptance v1"
        pub fn signed_body(&self) -> Vec<u8>;           // cbor(acceptance \ {sig})
        pub fn sign(&mut self, key: &SigKeyPair) -> Result<(), CryptoError>; // after `mac` is set
        pub fn verify(&self, pk: &SigPublicKey) -> Result<(), CryptoError>;  // pk.verify(SIG_CTX, &[&signed_body()], &sig)
        #[cfg(any(test, feature = "test-vectors"))] pub fn signing_input(&self) -> Vec<u8>;
        pub fn mac_input(&self) -> Vec<u8>; }           // cbor(acceptance \ {mac, sig}) -> crypto invite::acceptance_mac
    pub fn invite_url(instance: &str, id: &InviteId, secret: Option<&[u8; 32]>) -> String; }
pub mod live { pub struct Live; pub enum LivePlain { Ops(LiveOps), Presence { data: Bytes } }
    pub struct LiveOp; impl Live { pub fn header(&self) -> fsync_crypto::live::LiveHeader; }
    pub fn pad_live(p: &LivePlain) -> Vec<u8>; pub fn unpad_live(pt: &[u8]) -> Result<LivePlain, DecodeError>; }
pub mod auth {   // E-13.3, E-14.3, E-14.4: forwarders to fsync_crypto::session only
    pub fn request_mac(k: &SessionKey, method: &str, target: &str, body_hash: &[u8; 32], ts: u64) -> [u8; 32];
    pub fn verify_request_mac(k: &SessionKey, method: &str, target: &str, body_hash: &[u8; 32], ts: u64, mac: &[u8]) -> Result<(), CryptoError>;
    pub fn connect_mac(k: &SessionKey, client_nonce: &[u8; 32], server_nonce: &[u8; 32]) -> [u8; 32];
    pub fn sign_session(..); pub fn verify_session(..);   // SessionTranscript, crypto.md C-17.1
}
pub mod realtime {
    pub enum Frame { Hello(Hello), Challenge(Challenge), Prove(Prove), Welcome(Welcome),
        Subscribe(Subscribe), Unsubscribe(Unsubscribe), Append(Batch), KeyringAppend(KeyringAppend),
        Ack(Ack), Reject(Problem), Batches(Batches), Keyring(KeyringPush), Live(Live),
        Notify(Notify), Ping, Pong }
    pub struct Message { pub id: u64, pub frame: Frame }   // Encode/Decode as [type, id, body]
    pub struct Prove { pub mac: [u8; 32] }
}
pub mod api {  // CBOR bodies (E-14.1) and JSON types (E-15)
    pub struct SpaceCreate { pub genesis: KeyringEntry, pub epoch0: KeyringEntry }
    pub struct KeyringAppend { pub expect: BTreeMap<SpaceId, Head>, pub batches: Vec<Batch>,
        pub entries: Vec<KeyringEntry>, pub lease_id: Option<String> }
    pub struct ChunkUpload; pub struct ChunkRead; pub struct GrantSigned;
    pub fn parse_quota(s: &str) -> Option<u64>;
    // JSON (serde): InstanceDocument, SuiteInfo, Limits, MeteringKey, SessionCreateRequest,
    // SessionCreateResponse, SessionProveRequest, SessionProveResponse, AccountCreateRequest,
    // AccountCreateResponse, Me, ResetInfo, ChainAppendResponse, EnrollmentCreateRequest,
    // EnrollmentCreateResponse, Enrollment, EnrollmentStatus, KeyChoice, IdTokenRequest,
    // MasterBlob, MasterBlobPut, ResetResponse, AppManifest (API `Manifest`), ManifestGrant
    // (API `Grant`), Retention, VersionRule, NamespaceInfo, Usage, AccountUsage, NamespaceUsage,
    // SpaceUsage, WriterUsage, SpaceCreateResponse, SpaceSummary, KeyringAppendResponse,
    // KeyringPosition, BatchPosition, LogAppendResponse, Lease, Checkpoints, CheckpointInfo,
    // ObjectionInfo, InviteStatus, InvitePublic, InviteSendRequest, InviteAdmin, AcceptanceInfo,
    // MyInvite, ReservationRequest, Reservation, HaveRequest, HaveResponse, UploadResponse,
    // UploadFailure, EdgesRequest, EdgesResponse, EdgesState, ReadRequest, ReadChunk, Page<T>,
    // Role, Metering.
    //
    // Additive members (E-15.5, E-17 issue 48); other fields as in the API:
    pub enum AccountKind { Person, Machine }            // JSON "person" | "machine"
    #[serde(untagged)]
    pub enum AccountCreateRequest {
        Machine { kind: MachineTag /* only "machine" */, entry: B64 },          // server.md SI-9
        Person { id_token: String, entry: B64, master_blob: B64 },
    }
    pub struct EnrollmentCreateResponse { pub enrollment_id: String, pub code: String,
        pub expires_at: Time, #[serde(default)] pub account_id: Option<AccountId> }   // SI-47
    pub struct Enrollment { /* API fields */ #[serde(default)] pub account_id: Option<AccountId> } // SI-47
    pub struct MasterBlob { pub blob: B64, pub updated_at: Time,
        #[serde(default)] pub account_id: Option<AccountId> }                       // SI-47
    pub struct Me { /* API fields */ #[serde(default)] pub kind: AccountKind,       // SI-22
        pub owner: Option<AccountId> }                                              // null for persons
    pub struct ReadRequest { pub manifest_id: ManifestId,
        #[serde(default, skip_serializing_if = "Option::is_none")] pub via: Option<Vec<ManifestId>>, // ≤ 64, S-9.4.7
        pub chunks: Vec<ChunkRange> }
    // The server always serializes the three `account_id` members (`Some`); `Option` only
    // keeps decoding of responses from servers without the extension lenient.
}
pub mod json { pub struct Hex<const N: usize>(pub [u8; N]); pub struct HexBytes(pub Vec<u8>);
    pub struct B64(pub Vec<u8>); pub struct Time(pub u64); pub struct Date { pub y: u16, pub m: u8, pub d: u8 } }
pub mod error {
    pub enum ErrorCode { InvalidRequest, Unauthorized, SigninRequired, NotMember, KeyNotHeld,
        NotWriter, NotAdmin, InviteEmailMismatch, QuotaExceeded, NotFound, StaleKeyring,
        BadDeviceSeq, HeadConflict, ChainConflict, LeaseHeld, InviteUsed, InviteExpired,
        SeqTruncated, BatchTooLarge, ReservationExceeded, WrongRegion, BadChunkId, MissingChunk,
        SuiteRejected, RateLimited, Internal, Unavailable, Other(String) }   // Internal 500, Unavailable 503 (server.md SI-38)
    impl ErrorCode { pub fn as_str(&self) -> &str; pub fn http_status(&self) -> u16; pub fn parse(s: &str) -> Self; }
    pub struct Problem { pub r#type: String, pub title: String, pub status: u16, pub code: ErrorCode,
        pub detail: Option<String>, pub retry_after: Option<u64>, pub keyring_n: Option<u32>,
        pub seq: Option<u64>, pub oldest_seq: Option<u64>, pub region: Option<String>, pub api: Option<String>,
        pub account_id: Option<AccountId>,   // extension, server.md SI-47 (JSON Hex, CBOR h32)
        pub space_id: Option<SpaceId> }      // extension, REJECT of a SUBSCRIBE that fails for one space,
                                             // server.md S-11.3 (JSON Hex, CBOR id16)
    // Problem: serde JSON (application/problem+json) and Encode/Decode (REJECT body, lenient).
}
```

`ErrorCode::http_status` follows the API Errors table; `type` is
`urn:fsync:error:<code>`.

---

## E-17 Spec issues and resolutions

1. **`space_id` is circular.** 6.1 hashes the genesis entry, but 7.3's entry contains
   `space_id`. *Resolution:* genesis carries an all-zero `space_id` (as the API does for
   `ChainEntry.account_id` in entry 0); `space_id` is derived from the complete genesis encoding
   and every later entry carries it. Genesis is still bound to its space because the space ID
   *is* its hash, and entry 1's `prev` and signature bind the real ID.
2. **Batch and KeyringEntry have no suite** although 4.1 says every signature and stored
   structure carries one. *Resolution:* add `suite: u8` to both, signed.
3. **`BLAKE3(batch)` (6.4) has no context string**, contrary to 4.5 for identifier hashes.
   *Resolution:* `batch_id = H(ctx("fsync batch id v1") || cbor(batch))`; the head formula is
   otherwise unchanged.
4. **`keyring_len` is called a length (6.3, 6.4) but used as an index (6.5 steps 3-4); the API
   uses `keyring_n` as an index.** *Resolution:* `keyring_len` = number of entries; 6.4 step 2
   compares it with the current number of entries; 6.5 step 3 evaluates roles in the state
   after entries `0..keyring_len-1`; 6.5 step 4 requires `keyring_len >= i + 1` for every entry
   `i` whose `log_seq < seq` of the batch (the conservative reading of "at least the index").
   `keyring_n` in `SpaceSummary`, `Subscribe`, `AckSpace` and `KeyringAppendResponse` is an
   index. **Amended:** `Problem.keyring_n` (sent with `stale_keyring`) is the current keyring
   **length**, as the API Errors page says (server.md SI-5).
5. **`head_0` undefined.** *Resolution:* `HEAD_0` = 32 zero bytes; first `seq` is 1. (Not bound
   to `space_id`, which would be circular for genesis' `log_head`; batches bind `space_id`
   through their signature and `batch_id`.)
6. **API `Live` has no epoch**, so a receiver cannot pick `K_live` after a rotation.
   *Resolution:* add `epoch: u32` (MAC-covered and in the AEAD AD through crypto.md C-16's
   `hdr`; receivers use it directly).
7. **12.2 says KEYRING_APPEND replies `ACK`, whose API body `{? seq, ? head}` cannot report
   several spaces** (API `KeyringAppendResponse` does). *Resolution:* `Ack` gains optional
   `spaces` and `batches` mirroring `KeyringAppendResponse`.
8. **12.1 `PROVE {sig}` vs API `Prove {mac}`; the TLS exporter is in the spec but not the API.**
   *Resolution (revised):* `Prove = { mac }` as the API says; the MAC is crypto.md C-17.4
   with no TLS exporter in v1. The earlier `channel_binding` field is deleted.
9. **The mount key pair never rotates.** A member removed from a parent keeps its mount private
   key, and every later epoch of every child is wrapped to that key, so the removed member reads
   future child content, violating 7.7. *Resolution:* `EpochBody.mount_public` (new key pair,
   seed in `EpochBody.mount_wrap`); MUST be non-null in an epoch that follows a removal, and
   children's epoch entries in the same transaction wrap to the new key.
10. **Genesis lacks members.** 6.1 says the space ID binds "the owner and first admins", and in
    promotion (7.5) the signer is a parent admin who need not be the owner; with only an owner
    in genesis nobody else could sign entry 1 (7.3 "admin as of entry n-1"). The owner's
    account key (4.2 "every membership names the account key") is also missing.
    *Resolution:* `GenesisBody.members` lists initial members including exactly one `owner`
    record (with key ID, generation, chain length); for promotion it holds the copied parent
    person and machine members as `inherited` (links stay on the parent, issues 42, 47).
11. **Checkpoint entry lacks `edges_hash`.** 10.4 step 2 needs it for every manifest an op or
    entry makes live. *Resolution:* added to `CheckpointBody` (and to `view`/`snapshot` plain).
12. **Invite secret verification.** 7.4 says the invite entry "commits" to the link secret and
    the admin device checks a MAC under it, but the admin device completing the invite may not
    be the inviter's and a hash commitment does not let it verify a MAC; 7.3 says "optional
    verification key", which in plaintext would let the server forge the MAC. *Resolution
    (revised):* the invite entry holds `K_inv = KDF(I, "fsync invite mac key v1", "")`
    KEM-wrapped to the account key of every person admin and the owner, direct or inherited,
    when the entry is signed (`InviteCreate.secret: [+ MemberWrap] / null`, purpose
    `InviteMacKeyToAdmin`). Every admin can complete; readers and writers cannot forge an
    acceptance even with the server's help. The earlier `K_invite(SEK_e)` box, readable by every
    member, is deleted (crypto.md S-10).
13. **Kind encodings differ:** `ChainEntry.kind` is `tstr` (API) while `KeyringEntry.kind` and
    `OpEnvelope.kind` are `u8` (spec). *Resolution:* keep each as specified.
14. **Session lifetime:** 14.2 and the Sessions page say 1 hour; 15.1 says 24 hours. Not an
    encoding matter; flagged for server.md (this file assumes 1 hour has no encoding impact).
15. **Signature malleability.** ECDSA signatures are malleable (`s` vs `n - s`). Since
    `account_id`, `space_id`, `prev` and `batch_id` hash the signature, a third party could
    produce a different but valid encoding. *Resolution:* crypto.md MUST emit low-S ECDSA and
    verifiers MUST reject high-S (E-18.1). ML-DSA is strongly unforgeable.
16. **Primary rotation strands recoverable keys.** Recoverable keys are wrapped to the primary
    public key (4.2) but rotating the primary (required after removing a device, 4.2/4.6) does
    not re-wrap them. *Resolution:* `RotateKeyBody.rewraps` for primary rotations.
17. **Machine accounts' chains** have no place for their owner (4.2 "an owner account") nor a
    rule for the master key. *Resolution:* `CreateBody.machine_owner`; `master_public` null for
    machine accounts.
18. **Wraps for inherited members are ambiguous** (15.3 "per member account, plus one wrap to the
    parent"). *Resolution:* epoch wraps go to non-inherited members only; inherited members read
    through `parent_wrap`.
19. **Request MAC body hash** uses plain `BLAKE3(body)` (API) without a context string. It is
    an input to a MAC that has its own context, not an identifier; kept as the API says.
20. **Padding placement** is unspecified ("ciphertext MUST be padded"). *Resolution:* E-9.4.
21. **Tombstone "fixed marker" and "moved, shaped like a tombstone" are unspecified.**
    *Resolution:* E-8.2 markers; the destination space of a move is in `ct`, not `plain`
    (the server does not need it; 6.2 "only fields the server needs").
22. **Empty batches** are not addressed. *Resolution:* forbidden (`ops: [+ ...]`); the empty
    Merkle root is defined only for totality.
23. **14.1 path typo:** `/.well-known/fsync`.json; the API's `/.well-known/fsync.json`
    is used.
24. **Manifest grant signed bytes** are undefined (API Status). *Resolution:* E-14.6; `quota`
    is signed as parsed bytes so `"50GiB"` and `"51200MiB"` are the same grant.
25. **Op ciphertext AD** says "every field above"; resolved as `cbor(envelope \ {ct})`, i.e.
    including `nonce`.
26. **`Subscribe.keyring_n`** cannot express "no entries" as an index. *Resolution:* a client
    must hold and verify genesis (it needs it to verify `space_id`) before subscribing.
27. **API `Acceptance`** names no key generation. *Resolution:* the admin uses the generation
    current at the chain length it verified (recorded in `MemberRecord.key_gen`/`chain_len`).
28. **Version `ct` contents** (8.1) lack the node ID, needed to derive `K_fk(node)` from an op
    alone. *Resolution:* `VersionBody.node_id`, checked against `node_tag`.
29. **Live ops matching durable batches** (6.6 "discard when the durable batch containing them
    commits") has no matching key. *Resolution:* `LiveOps.until_device_seq`.
30. **The master blob cannot follow a primary rotation** if it is encrypted symmetrically under
    the master key, which devices do not keep (4.2 requires a primary rotation on every device
    removal; 4.6 makes replacing the master key the person's choice). *Resolution:* a master
    KEM pair (`master_kem_public` in `create`/`master-key`, E-5.4); any primary holder
    re-wraps.
31. **The mount op lacked the new node's place.** Promotion (7.5) replaces node X by a new
    mount node; the reducer needs `parent` and `name`. *Resolution:* `MountBody` carries
    `name`, `parent`, a fresh `node_id`; `node_tag` is that new node's tag.
32. **Moved ops on nodes without versions.** Promotion moves folders, which have no heads.
    *Resolution:* `MovedPlain.parents` may be empty; tombstones still need a head.
33. **Minimum chain length** (6.5 step 2) is not defined precisely. *Resolution:* `L(A, k)`,
    E-6.2, counting `A`'s genesis member record too (client.md C-6.7 agrees).
34. **Promotion epoch 0 has no recipients.** Every genesis member of a promoted space is
    inherited (7.5), so epoch 0 wraps to nobody, but `EpochBody.wraps` was `[+ MemberWrap]`,
    so the L1 decoder rejected every promotion. *Resolution:* `wraps: [* MemberWrap]` (and
    `HistoryBridge.wraps` likewise); emptiness follows only from the exactness rule (E-6.4,
    E-2.9 item 3). Vector E-19.10.
35. **Access without history leaked descendants' history (4.4).** A history-less add kept the
    mount key pair, re-wrapped under the new `K_meta`; the new member then unwrapped the old
    mount seed from `SEK_{e*+1}` and with it every `ParentWrap` of every descendant epoch.
    *Resolution:* the epoch after a `MemberAdd` without history MUST have a non-null
    `mount_public`, like a removal epoch; each mounted descendant gets, after its inherited
    add, its own history-break epoch with a new mount key and `parent_wrap` to the parent's
    new key (E-6.4, E-2.9 item 5; server.md K4/K9, S-9.3.2).
36. **Inherited members could not cross a descendant's history break.** Bridge wraps went to
    members by `first_epoch`, and crypto's `BridgeKeyToParentMount` had no field.
    *Resolution:* `HistoryBridge.parent_wrap: ParentWrap / null` wraps `BK_e` with
    `BridgeKeyToParentMount` to the parent mount key of epoch `e-1`'s `parent_wrap`, i.e.
    the parent key current before the parent's break epoch when the break is propagated.
    Its readers are exactly the readers of epoch `e-1` through the parent (E-6.5). The
    critic's wording ("the parent's previous mount key") is made precise as "epoch `e-1`'s
    parent key" because that is checkable within one space (byte equality in `apply`) and
    is the same key whenever descendants follow every parent mount rotation, which E-6.4
    and client.md C-14.3/C-14.4 require.
37. **`first_epoch` of inherited records was unpinned**, so bridge recipient sets for
    inherited members were ambiguous. *Resolution:* `inherited = true` ⇒ `first_epoch = 0`
    (L1, E-6.2); bridge wraps go only to non-inherited members with `first_epoch < epoch`.
38. **A member of S′ alone could not write `parent_wrap`** (it cannot read the parent's
    keyring to learn its mount key), contradicting 7.5. *Resolution:* `ParentWrap` carries
    `mount_public` (L1: `mount_key_id = ids::mount_key_id(mount_public)`); writers who cannot
    read the parent reuse the newest one in S′'s keyring; members of both spaces check it
    against the parent (client L2, E-6.4).
39. **`MemberRemove` has no inherited flag**, so directness of a removal was undefined.
    *Resolution:* no new field; directness is the removed record's `inherited` as of entry
    n-1, and `MemberChange` must keep `inherited` (E-6.4, E-21.2).
40. **The snapshot payload lacked the state the reducer needs** (prolly-tree.md PT-6.3,
    PT-7.8 `StaleSnapshot`). *Resolution:* `SnapshotBody.state: h32`; `seq` is PT's `at_seq`
    (E-9.3). Vector E-19.11.
41. **Maps with integer or dynamic keys had no canonical decoder** (prolly-tree.md records,
    `min_engine`, `expect`, `MetaBody.set`). *Resolution:* `MapDecoder::req_int/opt_int` and
    `Decoder::map_entries` (E-16.1), the only map decoders in every crate.
42. **Inherited links collided with the server's link table.** Propagation copied every
    member, links included, into descendants and promotion genesis, but a link bearer maps
    to one space (server.md `link_token`, API "its one space"). *Resolution:* links are
    never inherited: L1 `kind = "link"` ⇒ `inherited = false` (E-6.2), which also makes the
    server's "inherited link in a genesis" rejection (`invalid_request`) a plain L1 check;
    propagation and promotion genesis cover person and machine members only (E-6.4). A link
    client does not follow mounts in M1. *Remaining gap (for server.md):* removing a link
    from T rotates T's mount key, but D then has no inherited removal, so neither
    `pending_epoch()` nor S-9.3.2's propagation rule forces D's re-key epoch; only the
    writer (client.md C-14.3) does it. The removed link would keep reading D's current
    epoch through T's old mount seed if a writer omitted D's epoch. server.md S-9.3.2 should
    require, for every non-null `mount_public` in T in a request, an epoch of each mounted
    descendant later in the same request whose `parent_wrap` names that key.
43. **Account-key references were unchecked** (`MemberRecord.{key_id, key_gen, chain_len}`,
    `AccountKeyBody`), yet client.md C-6.7 treats a `chain_len` the server cannot supply as
    tamper, so a hostile admin could wedge a space. *Resolution:* E-6.2 pins the rule
    (generation present at prefix `chain_len`, `chain_len <= ` chain length,
    `AccountKeyBody.public` = chain key); wraps always take the key from the chain; one
    helper `check_key_ref` (E-21.2), run by the server at commit (E-2.9 item 9) and by the
    client as L2. The resolution's "present at prefix `chain_len`" is implemented literally
    (introduced before `chain_len`), not as "current at `chain_len`", so a `MemberChange`
    that copies an older record stays valid; the public key is that generation's (the
    resolution's `AccountState::generation_at` is `generation_at(key_id, chain_len)` only
    when `key_gen` is current there, so callers use `check_key_ref`, which looks up the
    exact generation).
44. **History-less adds were defined through the invite**, leaving direct adds without an
    invite (machines, links, server.md SI-40) unclassified. *Resolution:* classification by
    `wraps` only (E-6.4): direct `wraps = []` ⇒ history-less (`first_epoch` = next epoch,
    adjacent break epoch); non-empty ⇒ must include the current-epoch `sek` wrap; with an
    invite, `wraps = []` iff `with_history = false`. `pending_epoch()` covers it (E-21.2).
45. **The `ParentWrap` freshness check was not deterministic** ("current at the entry's
    anchor"). *Resolution:* client.md's monotone form (E-6.4): genuine parent key, not older
    than the previous `ParentWrap`'s, bridge key = epoch `e-1`'s; client L2 only.
46. **Descendant break epochs could keep their mount key** because `apply` on D cannot
    classify an inherited add. *Resolution:* a single-space rule, in `apply`: every epoch
    with a `HistoryBridge`, and every epoch ending a removal run, has a non-null
    `mount_public` (E-6.4, E-2.9 item 5).
47. **Promotion genesis membership was unchecked** (spec 7.5 step 1). *Resolution:* exact
    copy of the parent's current person and machine members (E-6.4); server enforces,
    clients that read the parent check as L2; the L1 part (`parent` ⇒ all inherited, no
    parent ⇒ none inherited) is in `apply`. *Deviation:* the critic asks the client to check
    "the same" as the server, but S′'s keyring does not say which prefix of P was current
    at promotion, so an exact-prefix check would not be deterministic across clients. The
    client therefore accepts a copy that matches P at **some** prefix of P's verified
    keyring (`check_mounted_genesis_any`, E-21.2); the server checks the exact prefix.
48. **Additive JSON members were undefined in proto** (`account_id` in enrollment and
    master-blob responses, `ReadRequest.via`, `Me.kind/owner`, machine
    `AccountCreateRequest`). *Resolution:* E-15.5 and E-16.3 `api`.

---

## E-18 Dependencies on other areas

### E-18.1 crypto.md

- Hosts every context string of E-20 as a `const` in `fsync_crypto::ctx`.
- Composite signature: `SigKeyPair::sign(ctx, parts)` / `SigPublicKey::verify(ctx, parts,
  sig)` over `M = ctx || signed_body` (E-3.2). Signatures MUST be non-malleable: low-S ECDSA on
  signing, high-S rejected on verifying (E-17 issue 15). `ACCEPTANCE_SIG` is renamed to the
  string `fsync invite acceptance v1`.
- KEM wrap: the typed API `kem_wrap(&KemPublicKey, &[u8; 32], &KemWrapAd)` / `kem_unwrap`
  of crypto.md C-12.2 is the only definition of the associated data. This file needs these
  variants (all fields big-endian, `member` 32 B):
  `EpochKeyToMember`/`BridgeKeyToMember {space_id, epoch, member, key_id, key_gen}`;
  `EpochKeyToLink`/`BridgeKeyToLink {space_id, epoch, link_id}`;
  `EpochKeyToParentMount`/`BridgeKeyToParentMount {space_id, epoch, parent_space_id,
  mount_key_id}`; `AccountKeyToDevice {account_id, key_id, generation, device_id}`;
  `AccountKeyToPrimary {account_id, key_id, generation, primary_generation}`;
  `AccountKeyToMaster {account_id, key_id, generation}`;
  `InviteMacKeyToAdmin {space_id, invite_id, member, key_id, key_gen}` (replaces
  `InviteMacKeyToInviter`).
- Symmetric wrap: `sym_wrap` / `sym_unwrap` with `SymWrapAd::{FileKey, MetaStk, MetaDk,
  MetaMountSeed, History, Bridge}` (C-12.3), 73 B output.
- XChaCha20-Poly1305 `aead::seal(key, nonce, ad, pt)` / `open`, used for op `ct` (E-9.1).
- Derived keys from `SEK_e` (C-13.1): `K_op`, `K_fk(node_id)`, `K_live`, `K_view`, `K_meta`,
  `K_hist`. Live keys per C-16. `K_inv = KDF(I, INVITE_MAC_KEY, "")` (C-20);
  `invite::acceptance_mac(&K_inv, mac_input: &[u8])` and `verify_acceptance_mac` take the
  canonical bytes of proto's `Acceptance::mac_input()` (replacing `AcceptanceMacInput`).
  `node_tag = MAC(STK, NODE_TAG, node_id)` (C-13.2).
- Master key (C-18.3/C-18.4): new `MASTER_KEM_SEED = "fsync master kem seed v1"`,
  `MasterKey::kem_key_pair()`, blob per E-5.4 (replacing `K_master_wrap`/`MASTER_BLOB_AD`);
  `seal_blob` takes `master_kem_public`, `open_blob` takes the `MasterKey`.
- Sessions, request MAC, connect MAC (C-17.1/C-17.3/C-17.4), live crypto (C-16), link bearer
  and `bearer_hash` (C-19): normative in crypto.md; proto only forwards.
- Byte formats and lengths of `dkem_public`, `dsig_public`, `mount_public`, the 32-byte key
  seeds (C-5.5), link keys and the session key.
- `BridgeKeyToParentMount` (0x06) is used by `HistoryBridge.parent_wrap` (E-6.3, E-6.5,
  E-17 issue 36); crypto.md C-12.2 keeps it and documents this use.
- C-20: the recipient set of `InviteCreate.secret` is a writer rule only (E-6.4); crypto.md's
  "Verifiers (L2) check that the list covers exactly those members" sentence is deleted, and
  no verifier checks it.
- `seal_op`/`open_op` (E-16.3) use `aead::random_nonce`, `aead::seal`/`open` and
  `SpaceEpochKey::op_key()`; crypto adds nothing for them. `rng::u32()` (C-26) is crypto's.
- The live-message replay rule is E-12.1's: `counter` per `(space_id, device_id)`, from 1;
  receivers drop `counter <=` the last seen for that pair.
- D-8: the non-null `mount_public` rule for descendant break epochs is now enforced within
  one space by `apply` (every `HistoryBridge` epoch rotates the mount key, E-6.4, E-17
  issue 46); the "should extend" note is obsolete.

### E-18.2 chunker.md

- The edge list's contents and order (assumed: chunk IDs of data chunks and sub-manifests in
  manifest order, duplicates removed keeping the first occurrence, excluding the manifest's own
  chunk); E-8.3 fixes only the byte encoding and hash.
- FK-derived manifest key; `FkWrap` (E-9.3) is how FK reaches readers.

### E-18.3 prolly-tree.md

- `TreeBody` and `MetaBody` CDDL (one CBOR item each), and the `node_tag` choice for multi-node
  tree/meta ops.
- PT-6 / PT-13 E3 must say `doc_id = null` for `tree` and `meta` payloads (E-9.2; the
  critic's resolution), with `engine = "fsync-tree"` and version 1 or 2 (PT-6).
- PT-6.3 `mount` fields = `MountBody` (E-9.3); PT-5.3 `Head.fk` and PT-11.2 use the 73-byte
  `FkWrap`.
- That a checkpoint root is addressed by one `manifest_id` with an `edges_hash` (E-6.3,
  E-17 issue 11); if pages are referenced differently, `CheckpointBody` must change here.
- `state_hash` definition, and the document state hash (PT-5.7) carried in
  `SnapshotBody.state` (E-9.3): PT-6.3 takes `at_seq := SnapshotBody.seq` and
  `state := SnapshotBody.state`. A whole-space snapshot uses the tree hash.
  The application object companion uses its manifest ID (E-9.3).
- Engine version (E-9.2, normative): PT-7.1 rule 4 cites it, drops the "`< V` rejected" /
  "effect only when `== V`" text, and uses `u32` for `ENGINE_VERSION`,
  `DocState.engine_version` and `DocInput.engine_version`. The client's Input builder applies
  exactly the E-9.3 check `engine_version <= V`.
- Maps with integer keys (`NodeRecord`, `Head`, `DocState`, `Snapshot`) and dynamic keys
  (`MetaBody.set`) are decoded only through E-16.1 (`req_int`/`opt_int`, `map_entries`);
  `fsync-tree` and `fsync-prolly` depend on no CBOR crate (PT-10.1's "ciborium
  through proto" note is stale: proto has no CBOR dependency, E-2.1).

### E-18.4 server.md

- Enforce the E-2.9 checklist (every L1 rule, the suite rule, and the server-checkable L2
  rules) through proto's E-21 validators, plus the 1 MiB batch limit on `len(cbor(batch))`.
  S-9.3 step 8 must require removal adjacency (the epoch is the next entry of that space), not
  merely a later epoch.
- Store and return structures byte for byte; compute `batch_id`, heads and entry hashes as here.
- Check `KeyringEntry.log_head` and `Batch.seen_head` against its own heads when retained.
- Ack shapes (E-13.2); `Prove = {mac}` with no `channel_binding` handling; request MAC,
  session proof and connect MAC through crypto.md C-17 only; grant verification (E-14.6).
- `Problem.keyring_n` is a length (E-17 issue 4).
- Use `chain::AccountState`, `keyring::KeyringState`, `log::verify_batch_static` and
  `plain::server_view` (E-21), which replace the P-2..P-5 proposals. `verify_batch_static`
  has the E-21.3 signature `(bytes, space, min_suite, key_fn)`.
- `tombstone` parents non-empty, `moved` parents possibly empty (E-8.1, E-17 issue 32); the
  check lives only in `verify_batch_static` and S-9.2.1 B4 adds no stricter rule.
- K7 should also cite the `HistoryBridge.parent_wrap.mount_public` = epoch `e-1`'s
  `EpochBody.parent_wrap.mount_public` equality (E-6.4, E-2.9 item 5), which `apply` checks
  and the server therefore enforces; without it a client would flag tamper on an entry the
  server accepted.
- `ErrorCode::{Internal, Unavailable}` and `Problem.{account_id, space_id}` (E-16.3).
- P-11 cites E-15.5 / E-16.3 for `EnrollmentCreateResponse.account_id`,
  `Enrollment.account_id`, `MasterBlob.account_id`, `ReadRequest.via`, `Me.kind/owner` and
  the untagged `AccountCreateRequest` (E-17 issue 48).
- S-9.3.1 runs `keyring::state::check_key_ref` (E-2.9 item 9) for genesis members, person
  and machine `member` adds and changes, and `account-key`, with the subject's current
  `AccountState` (`invalid_request`); and `check_mounted_genesis` (E-2.9 item 10) for a
  genesis with parent (E-17 issues 43, 47).
- K9 cites the E-6.4 classification by `wraps` (direct `wraps = []` ⇒ history-less, with or
  without invite); `pending_epoch()` covers history-less adds (E-17 issue 44). K4 cites the
  single-space mount-rotation rule (every `HistoryBridge` epoch and every removal-run epoch
  has non-null `mount_public`, E-2.9 item 5) and keeps the cross-space presence/adjacency
  check of S-9.3.2; SI-53's "should extend" note is obsolete (E-17 issue 46).
- S-9.3.2 and S-9.3.3 propagate and copy person and machine members only; links are never
  inherited (L1, E-6.2; E-17 issue 42). Open point: enforce a descendant re-key epoch after
  every mount rotation of T in the request (needed for link removals, E-17 issue 42).

### E-18.5 client.md

- L3 op rejection semantics (E-2.8, E-9.3); live message handling (E-12); invite secret flow
  (E-11: unwrap `K_inv` from `InviteCreate.secret`, then crypto's `acceptance_mac`); the E-6.4
  L2 rules in the keyring verifier; E-17 issue 4 semantics in batch verification.
- An L1 failure in a served structure (including a `version_id` mismatch) is tamper
  (`NonCanonical`/`KeyringRule`), not `FaultyOp` (E-2.8); C-9.3 must be adjusted.
- `ChainVerifier`/`KeyringVerifier` of C-23.2 are `chain::AccountState` and
  `keyring::KeyringState` (E-21); device validity is the `SignerLookup` callback (E-21.2).
- Signatures (C-6.4, C-8.5, C-9.2, C-9.5, C-13.2-C-13.4): only
  `key.sign(X::SIG_CTX, &[&x.signed_body()])` / `X::sign(&SigKeyPair)` and
  `pk.verify(X::SIG_CTX, &[&x.signed_body()], &sig)` / `Acceptance::verify` /
  the E-21 state machines; never `signing_input()` (E-3.2).
- C-9.5 step 2 calls `op::seal_op(k_op, space_id, EnvelopeFields{..}, header, body)`; C-9.3
  opens with `op::open_op` (E-16.3).
- C-8.2 adds, for members of both spaces, the client L2 parent-key genuineness check in
  client.md's monotone form, now the E-6.4 text (genuine parent key, refetch once, not older
  than the previous `ParentWrap`'s; bridge key = epoch `e-1`'s; E-17 issue 45), and the
  descendant history-break check after an ancestor's history-less add (E-6.4). It adds no
  check of the `InviteCreate.secret` recipient set.
- C-8.2 also runs, as client L2 (`KeyringRule`): `check_key_ref` (E-6.2) whenever it fetches
  a subject's chain for C-6.7 or for wrapping, and `check_mounted_genesis` when it can read
  the parent's keyring (E-17 issues 43, 47). Every KEM wrap to a member (C-13.2, C-14.1)
  takes the public key from `check_key_ref`, i.e. from the verified chain.
- C-8.2/C-14.1 cite the E-6.4 classification by `wraps` (E-17 issue 44); the mount-rotation
  rule for `HistoryBridge` epochs is now in `apply`, so SI-33/C-23.7's "should extend" notes
  are obsolete (E-17 issue 46).
- C-14.2 copies only the parent's person and machine members into S′'s genesis; C-14.6
  documents that a link does not follow mounts in M1 and its add is not propagated to
  descendants (E-17 issue 42).
- C-23.2 cites E-15.5 / E-16.3 for the additive JSON members (E-17 issue 48).
- C-8.4 step 3 reads bridge keys for inherited members from `HistoryBridge.parent_wrap`
  (`BridgeKeyToParentMount`, E-6.5); C-8.5 fills `HistoryBridge.wraps` with non-inherited
  members only and `parent_wrap` per E-6.5 ("Which parent key a writer wraps to").
- C-14.1 without history: new `mount_public` in the break epoch, and for every mounted
  descendant an inherited add followed by that descendant's history-break epoch, rewrap ops
  and a post-break checkpoint (E-6.4, E-17 issue 35). C-14.2: inherited genesis records have
  `first_epoch = 0` (E-6.2).
- `L(A, k)` (E-6.2) counts `A`'s genesis member record; client.md C-6.7 agrees and calls
  `KeyringState::min_chain_len`.
- Names: proto's `chain::DeviceKeys` is the wire record of public halves (E-5.2);
  `fsync_crypto::device::DeviceKeys` is the single private-key type, and the client wraps
  its ID in proto's `ids::DeviceId`. `chain::state::AccountState` is proto's; the client's
  public enum is `AccountStatus`.

---

## E-19 Worked examples and test vectors

All values below are produced by a scratch encoder written to this spec; the `fsync-proto`
test `encoding_vectors` MUST reproduce them and writes them to `testvectors/encoding.json`.
Fixed byte patterns: `11*32` means 32 bytes of `0x11`.

### E-19.1 `CheckpointBody` (fully annotated)

`{seq: 1000, head: 11*32, edges_hash: 33*32, state_hash: 44*32, manifest_id: 22*32}`, 183 bytes:

```
a5                                   map(5)
  63 736571                          "seq"
  19 03e8                            1000
  64 68656164                        "head"
  58 20 1111...11 (32 B)             bstr(32)
  6a 65646765735f68617368            "edges_hash"
  58 20 3333...33 (32 B)
  6a 73746174655f68617368            "state_hash"
  58 20 4444...44 (32 B)
  6b 6d616e69666573745f6964          "manifest_id"
  58 20 2222...22 (32 B)
```

Hex:
```
a5637365711903e86468656164582011111111111111111111111111111111111111111111111111111111111111116a65646765735f68617368582033333333333333333333333333333333333333333333333333333333333333336a73746174655f68617368582044444444444444444444444444444444444444444444444444444444444444446b6d616e69666573745f696458202222222222222222222222222222222222222222222222222222222222222222
```

### E-19.2 Checkpoint `KeyringEntry` signing input and hash

Entry: `n = 7, kind = 7, body = E-19.1 bytes, prev = 55*32, suite = 1, log_seq = 1000,
log_head = 11*32, space_id = a5*16, device_id = 77*16, account_id = 66*32`.
Signing input (`ctx("fsync keyring v1") || cbor(entry \ {sig})`), 414 bytes:

```
6673796e63206b657972696e67207631aa616e0764626f647958b7a5637365711903e86468656164582011111111111111111111111111111111111111111111111111111111111111116a65646765735f68617368582033333333333333333333333333333333333333333333333333333333333333336a73746174655f68617368582044444444444444444444444444444444444444444444444444444444444444446b6d616e69666573745f696458202222222222222222222222222222222222222222222222222222222222222222646b696e640764707265765820555555555555555555555555555555555555555555555555555555555555555565737569746501676c6f675f7365711903e8686c6f675f68656164582011111111111111111111111111111111111111111111111111111111111111116873706163655f696450a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5696465766963655f696450777777777777777777777777777777776a6163636f756e745f696458206666666666666666666666666666666666666666666666666666666666666666
```

With a placeholder `sig = h'eeeeeeee'` (layout only; not a valid signature) the entry is 407
bytes, starting `ab 61 6e 07 63 736967 44 eeeeeeee 64 626f6479 58 b7 a5 ...` (the rest equals the
signing input after its 16-byte context and the `aa 616e07` prefix), and
`keyring_entry_hash = 22d7db9b4a373c981ba17a638e92271399843cee941244845b66093ef6af59a5`.

### E-19.3 Version IDs

`node_tag = 88*32`, `manifest_id = 22*32`:

| Case | `version_id` |
| --- | --- |
| parents `[0a*32, 0b*32]` | `7d28524c26bfef10f738364a643239943e31dc65d27c2e8055d43c544760b519` |
| no parents | `84d22b1401f18e46713f41a15a67b1104b6f021561a5e2028f215e70c77366e1` |
| tombstone, parents `[7d2852...b519]` | `094694b3fede6e8d2212ffdf0c1a7e2b96a57570a6802ac421ca922c3f1db95b` |

### E-19.4 Tombstone op: plain, payload plaintext, AD

`TombstonePlain {parents: [7d28...b519], version_id: 0946...b95b}` (89 bytes):
```
a267706172656e74738158207d28524c26bfef10f738364a643239943e31dc65d27c2e8055d43c544760b5196a76657273696f6e5f69645820094694b3fede6e8d2212ffdf0c1a7e2b96a57570a6802ac421ca922c3f1db95b
```

Payload: header `{doc_id: null, engine: "fsync-tree", payload_type: 9, engine_version: 1}`
(57 B) then body `{node_id: 99*16}` (26 B); `u = 83`, padded plaintext length `240`
(`240 + 16 = 256`), i.e. 157 zero bytes follow:
```
a466646f635f6964f666656e67696e656a6673796e632d747265656c7061796c6f61645f74797065096e656e67696e655f76657273696f6e01a1676e6f64655f69645099999999999999999999999999999999
```

AD for this op with `space_id = a5*16`, `epoch = 3`, `nonce = cc*24`, `suite = 1`, `version = 1`,
`node_tag = 88*32` (229 bytes):
```
6673796e63206f70207631a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a7646b696e64096565706f636803656e6f6e63655818cccccccccccccccccccccccccccccccccccccccccccccccc65706c61696e5859a267706172656e74738158207d28524c26bfef10f738364a643239943e31dc65d27c2e8055d43c544760b5196a76657273696f6e5f69645820094694b3fede6e8d2212ffdf0c1a7e2b96a57570a6802ac421ca922c3f1db95b657375697465016776657273696f6e01686e6f64655f74616758208888888888888888888888888888888888888888888888888888888888888888
```

### E-19.5 Merkle root

Three envelopes equal to E-19.4's fields with `ct = ab*256` and `node_tag = 00*32`, `01*32`,
`02*32` respectively (each 464 bytes, starting `a8 62 6374 59 0100 abab...`):

| | value |
| --- | --- |
| leaf 0 | `abf60189ce958ea1476f8a04a872a1c14e4c45a4844463e6cdf49436bdb7458d` |
| leaf 1 | `f188458e94469b69b8199dec46477d574f7df7f453551cfada61d77002d0ddf2` |
| leaf 2 | `a1cca4bf1bf9f5f4096d3086fccc81376798de6ede0e7fea46d28201c4cdb4b3` |
| root of [op0] | `abf60189...b7458d` (= leaf 0) |
| root of [op0, op1] | `eabd79b2fbfb3cbd9635ee091527ce5508671c35b46b126a3b2bbe730a67031e` |
| root of [op0, op1, op2] | `a8fe503b35c86382c13726a3fe6f78f51ccad830800332375c214126e964db89` |
| `MTH([])` | `bba09d458d679dec7853fd21dc77835bd9eac5b15193b72a4b0c29b970f9b84c` |

### E-19.6 Head and batch ID (function vectors; input is not a valid batch)

- `H(ctx("fsync batch id v1") || a0)` = `b69414d223462338aeaa402885082749777445861eea523e8229e6f31a6b6bc0`
- `head_1 = H(ctx("fsync log head v1") || HEAD_0 || that)` =
  `e84f4844762526d5c1c6223fefca89876ba902dd24ec968354cca0b641eef6b5`

### E-19.7 Edges

- empty list: `4d8f6f59b2ce4ce6729ac2fd5e75434f94fdbaef98f5ef724e7ccad3eddb438c`
- `[01*32, 02*32]`: `a2f5a97fbbacc543d110959055cff3eb60d6b9b12a765222d18f15ceaee21fa9`

### E-19.8 Realtime frames

- `["SUBSCRIBE", 7, {spaces: [[a5*16, 1842, 42]]}]`:
  `836953554253435249424507a166737061636573818350a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5190732182a`
- `["PING", 0, null]`: `836450494e4700f6`

### E-19.9 Required negative vectors (generated by the test, MUST be rejected by `from_slice`)

Non-shortest uint (`18 05` for 5); indefinite array (`9f 01 ff`); map with keys out of order
(`a2 64 68656164 .. 63 736571 ..`); duplicate key; tag `c0`; float `f9 0000`; `undefined`
`f7`; invalid UTF-8 text `62 c3 28`; trailing byte after a valid item; `bstr .size 32` field
of 31 bytes; an unknown key in a `KeyringEntry`; an op with `len(ct) = 255`; an embedded `body`
with trailing bytes.

### E-19.10 Promotion epoch 0 with empty `wraps` (state-machine vector, E-17 issue 34)

Generated by the test with deterministic keys (`SigKeyPair`/`KemKeyPair::from_seed` of
fixed seeds; signatures with `sign_deterministic`), written to `testvectors/encoding.json`
as `promotion_epoch0`. Setup: parent space P (genesis members O as owner and A as admin,
both direct, + epoch 0); S′ genesis with `parent = P`, `members = [O as owner, A as admin]`,
both `inherited = true`, `first_epoch = 0`, other fields copied from P's records (so
`check_mounted_genesis` passes), signed by A.

Every `EpochBody` with `epoch = 0` and empty `wraps` begins with the bytes
`a8 65 65706f6368 00 65 7772617073 80` (`map(8)`, `"epoch"`, `0`, `"wraps"`, `[]`).

| Case | Expected from `KeyringState::apply` |
| --- | --- |
| epoch 0 with `wraps = []`, `history = null`, `parent_wrap` to P's mount key (`mount_public` = P's, `mount_key_id` recomputed) | `Ok`, `Applied::Epoch { recipients: [], .. }` |
| same, `wraps = [wrap to O]` | `Err(Rule)`: O is inherited (E-6.4 exactness) |
| same, `parent_wrap = null` | `Err(Rule)` (E-2.9 item 5) |
| same, `parent_wrap.mount_key_id` ≠ `ids::mount_key_id(mount_public)` | `Err(Malformed)` (E-2.9 item 8) |
| genesis with O's record `inherited = true, first_epoch = 3` | `Err(Malformed)` (E-6.2) |
| S′ without a parent, genesis member O direct, epoch 0 `wraps = []` | `Err(Rule)`: O is non-inherited |
| genesis with `parent = P` and A's record `inherited = false` | `Err(Malformed)` (E-6.4 genesis L1, E-17 issue 47) |
| genesis with `parent = P` and an added link record (`inherited = true`) | `Err(Malformed)` (E-6.2: links are never inherited, E-17 issue 42) |
| `check_mounted_genesis(genesis, P, P.len())` with A's role `reader` instead of P's `admin` | `Err` (E-6.4, E-17 issue 47) |

### E-19.12 `MemberAdd` classification and mount rotation (state-machine vector, E-17 issues 44, 46)

Same generator and file (`member_add_classes`). Setup: root space T (genesis owner O, epoch 0),
plus child D of T (genesis with O inherited, epoch 0). B is a person account.

| Case | Expected from `KeyringState::apply` / `pending_epoch()` |
| --- | --- |
| T: direct add of B, `invite_id = null`, `wraps = []`, `first_epoch = 1` | `Ok`; `pending_epoch() = true` |
| then T: epoch 1 with `HistoryBridge`, non-null `mount_public` | `Ok`; `pending_epoch() = false` |
| same, epoch 1 with `mount_public = null` | `Err(Rule)` (mount rotation) |
| same, epoch 1 with `HistoryWrap` | `Err(Rule)` (history-less add needs a bridge) |
| T: direct add of B, `wraps = []`, `first_epoch = 0` | `Err(Rule)` (`first_epoch` = next epoch) |
| T: direct add of B, `wraps = [bridge wrap only]` | `Err(Rule)` (missing current-epoch `sek` wrap) |
| T: direct add of B naming an invite with `with_history = true`, `wraps = []` | `Err(Rule)` |
| D: inherited add of B (`wraps = []`), then epoch 1 with `HistoryBridge` and `mount_public = null` | `Err(Rule)` on the epoch (mount rotation, single-space) |
| D: inherited add of B with non-empty `wraps` | `Err(Rule)` |

### E-19.11 `SnapshotBody` (E-17 issue 40)

`{seq: 1000, state: 44*32, fk_wrap: 01 || 0f*72, node_id: 99*16}` (layout only; the
`fk_wrap` is not a real wrap), 156 bytes; keys in canonical order `seq`, `state`, `fk_wrap`,
`node_id`:

```
a4637365711903e86573746174655820444444444444444444444444444444444444444444444444444444444444444467666b5f777261705849010f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f676e6f64655f69645099999999999999999999999999999999
```

The whole-space variant (`node_id: 00*16`) differs only in the last 16 bytes. Negative:
the old three-key form `{seq, fk_wrap, node_id}` MUST fail with `MissingKey("state")`.

---

## E-20 Context strings introduced or fixed by this file

To be added to `fsync_crypto::ctx` (names suggested; strings normative). Strings from the
spec are marked (spec). Strings whose bytes-after-the-prefix crypto.md owns are listed there,
not here (see the note below the table).

| String | Use |
| --- | --- |
| `fsync account id v1` (spec) | E-4 |
| `fsync device id v1` | E-4 |
| `fsync account key id v1` | E-4 |
| `fsync space id v1` (spec) | E-4 |
| `fsync mount key id v1` | E-4 |
| `fsync link id v1` | E-4 |
| `fsync chain v1` | ChainEntry signing input |
| `fsync chain entry v1` | chain entry hash |
| `fsync keyring v1` (spec) | KeyringEntry signing input |
| `fsync keyring entry v1` | keyring entry hash |
| `fsync op v1` (spec) | op AD |
| `fsync version id v1` | E-8.2 |
| `fsync tombstone v1` | E-8.2 marker |
| `fsync moved v1` | E-8.2 marker |
| `fsync edges v1` (spec) | E-8.3 |
| `fsync batch v1` (spec) | Batch signing input |
| `fsync batch id v1` | E-10.3 |
| `fsync log head v1` (spec) | E-10.4 |
| `fsync merkle leaf v1` | E-10.2 |
| `fsync merkle node v1` | E-10.2 |
| `fsync merkle empty v1` | E-10.2 |
| `fsync invite acceptance v1` | Acceptance signing context (crypto.md `ACCEPTANCE_SIG`) |
| `fsync manifest grant v1` | E-14.6 |

Used here but defined by crypto.md (C-3), listed for reference: `fsync link bearer hash v1`
(`LinkKeys.bearer_hash = H("fsync link bearer hash v1" || bearer)`, computed only by
`fsync_crypto::link::bearer_hash`), `fsync link bearer v1` (KDF for the bearer, C-19),
`fsync kem wrap v1` / `fsync sym wrap v1` (every wrap AD, E-3.4),
`fsync history key v1` (`K_hist`), `fsync meta key v1` (`K_meta`),
`fsync file key wrap v1` (`K_fk`), `fsync node tag v1`,
`fsync invite mac key v1` (`K_inv`), `fsync invite accept v1` (Acceptance MAC),
`fsync live key v1`, `fsync live enc key v1`, `fsync live mac key v1`,
`fsync live ad v1`, `fsync live v1` (E-12.1), `fsync connect v1` (spec, C-17.4),
`fsync request v1` (API, C-17.3), `fsync session v1` (spec, C-17.1).

New KDF context requested from crypto.md (E-5.4): `fsync master kem seed v1`.

Deleted (no longer used anywhere): `fsync account key grant v1`, `fsync account key
recovery v1`, `fsync epoch meta v1`, `fsync history v1`, `fsync bridge v1`,
`fsync epoch wrap v1`, `fsync bridge wrap v1`, `fsync mount wrap v1`,
`fsync invite secret v1`, `fsync invite key v1`, `fsync file key v1`,
`fsync live mac v1`.

---

## E-21 Shared verification state machines (added)

architecture.md assigns the account-chain, keyring and spec 6.5 batch verification to
`fsync-proto`. This section is the **one** API for them. server.md (P-2..P-5) and client.md
(C-6.3, C-8.2, C-8.3, C-23.2 `ChainVerifier`/`KeyringVerifier`) use only these types; the
who-may-sign and L2 logic exists once.

Common properties:

- **Incremental.** `apply` takes one entry's canonical bytes and is atomic: on `Err` the state
  is unchanged.
- **Cloneable** (`Clone`, cheap enough for the server's per-request copy; inner vectors are
  `Arc`-shared where large).
- **Snapshot-encodable.** `to_snapshot() -> Vec<u8>` / `from_snapshot(&[u8]) -> Result<Self,
  DecodeError>`: FS-CBOR `[format: 1, len, head_hash, ...]`. The format is internal to proto
  (not a protocol structure) and versioned by its first element; a reader that does not know
  the format rebuilds by replaying entries. Callers check `len`/`head_hash` against their
  stored rows before trusting a snapshot.
- **Prefix queries.** Every attribute is stored with the entry index that set it, so queries
  take a prefix length `k` (entries `0..k-1`, `1 <= k <= len`) and answer as of that prefix.
- **Deterministic.** No clock and no randomness. Time-based rules (invite and machine expiry,
  `expires` ranges) are not part of `apply`; the server applies them from `Applied`
  (server.md S-9.3.1), and clients do not apply them to verification (spec 6.8).

### E-21.1 `chain::AccountState`

```rust
pub mod chain::state {
    #[derive(Clone)] pub struct AccountState { /* account_id, len, head, devices, keys, master, machines */ }

    pub struct DeviceInfo { pub device_id: DeviceId, pub dkem_public: KemPublicKey, pub dsig_public: SigPublicKey,
        pub label: String, pub client_id: Option<String>, pub enrolled_n: u32, pub removed_n: Option<u32> }
    pub struct KeyGeneration { pub generation: u32, pub public: KemPublicKey, pub introduced_n: u32,
        pub holders: BTreeMap<DeviceId, u32 /* n of the grant */>, pub wrapped_to_primary: Option<(Bytes, u32 /* pg */)> }
    pub struct KeyInfo { pub key_id: KeyId, pub label: String, pub recoverable: bool, pub primary: bool,
        pub generations: Vec<KeyGeneration> /* ascending */ }
    pub struct ChainApplied { pub n: u32, pub hash: EntryHash, pub kind: ChainKind, pub signer: Signer,
        pub change: ChainChange /* the decoded body, plus derived ids */ }

    pub enum ChainError {
        Malformed(DecodeError),          // L1 → invalid_request / client NonCanonical
        Stale { expected_n: u32 },       // n or prev mismatch → chain_conflict / client ChainFork
        Unauthorized,                    // signer may not sign this kind, removed device, bad signature
        Suite,                           // suite rule (E-2.8) or unsupported suite
        Rule(&'static str),              // other L2 rule (generations, rewraps, grants, ...)
    }

    impl AccountState {
        pub fn genesis(entry0: &[u8]) -> Result<(AccountState, ChainApplied), ChainError>;   // account_id derived (E-4)
        pub fn apply(&mut self, entry: &[u8]) -> Result<ChainApplied, ChainError>;
        // identity
        pub fn account_id(&self) -> AccountId; pub fn len(&self) -> u32; pub fn head_hash(&self) -> EntryHash;
        pub fn machine_owner(&self) -> Option<AccountId>;            // Some ⇒ machine account
        pub fn master_public(&self) -> Option<&SigPublicKey>; pub fn master_kem_public(&self) -> Option<&KemPublicKey>;
        // devices
        pub fn device(&self, d: &DeviceId) -> Option<&DeviceInfo>;
        pub fn device_current(&self, d: &DeviceId) -> bool;          // enrolled, not removed (server rule)
        pub fn device_valid(&self, d: &DeviceId, min_chain_len: u32) -> bool; // enrolled, and removed_n is None or >= L (client.md C-6.7)
        pub fn devices(&self) -> impl Iterator<Item = &DeviceInfo>;
        // account keys
        pub fn key(&self, k: &KeyId) -> Option<&KeyInfo>;
        pub fn key_exists(&self, k: &KeyId) -> bool;
        pub fn current_generation(&self, k: &KeyId) -> Option<&KeyGeneration>;
        pub fn generation_at(&self, k: &KeyId, len: u32) -> Option<&KeyGeneration>; // current as of chain prefix `len`
        pub fn holds_key(&self, d: &DeviceId, k: &KeyId) -> bool;    // at the current generation
        pub fn primary_key_id(&self) -> KeyId; pub fn is_primary_holder(&self, d: &DeviceId) -> bool;
        pub fn grants_to(&self, d: &DeviceId) -> impl Iterator<Item = (KeyId, u32, &[u8], KemWrapAd)>; // for unwrapping
        // machines
        pub fn machine_registered(&self, m: &AccountId) -> bool;     // registered and not revoked
        pub fn to_snapshot(&self) -> Vec<u8>; pub fn from_snapshot(b: &[u8]) -> Result<Self, DecodeError>;
    }
}
```

`apply` checks, in order: L1 (E-5, E-2.8 suite rule, `device_id`/`key_id` recomputation);
`n = len` and `prev = head_hash` (`Stale`); signer key (E-5.1) and the API "Who may sign"
table (`Unauthorized`); composite signature; the L2 rules of E-5.2 (generation sequence,
`rewraps` completeness, grants only to current devices, `KeyGrant.generation` current).

### E-21.2 `keyring::KeyringState`

```rust
pub mod keyring::state {
    /// Device validity is the caller's policy: the server requires a current device
    /// (`AccountState::device_current`), the client applies client.md C-6.7
    /// (`AccountState::device_valid(d, min_chain_len)`). Both are provided by proto as
    /// `CurrentDevices<F>` and `AtMinChainLen<F>` over an `F: Fn(&AccountId) -> Option<Arc<AccountState>>`.
    pub trait SignerLookup {
        fn signer_key(&self, account: &AccountId, device: &DeviceId, min_chain_len: u32)
            -> Result<SigPublicKey, SignerError>;
    }
    pub enum SignerError { UnknownAccount, ChainTooShort { need: u32 }, DeviceNotValid }

    #[derive(Clone)] pub struct KeyringState { /* versioned members, epochs, invites, policy, checkpoints */ }

    pub struct SignerRequirement { pub account: AccountId, pub device: DeviceId, pub min_chain_len: u32 }

    pub enum Applied {
        Genesis { space_id: SpaceId, owner: AccountId, namespace: String, min_suite: u8,
                  parent: Option<SpaceId>, members: Vec<MemberRecord> },
        InviteCreate { invite_id: InviteId, email: String, role: Role, with_history: bool,
                       expires: u64, has_secret: bool },
        InviteCancel { invite_id: InviteId },
        MemberAdd { record: MemberRecord, invite_id: Option<InviteId> },
        MemberRemove { before: MemberRecord },   // before.inherited = directness of the removal (E-6.4)
        MemberChange { before: MemberRecord, after: MemberRecord },   // after.inherited == before.inherited
        Epoch { epoch: u32, recipients: Vec<MemberId> /* may be empty */, history_break: bool,
                bridge_recipients: Vec<MemberId>, mount_rotated: bool,
                parent_mount_key_id: Option<MountKeyId>,           // EpochBody.parent_wrap
                bridge_parent_mount_key_id: Option<MountKeyId> },  // HistoryBridge.parent_wrap
        AccountKey { account_id: AccountId, key_id: KeyId, key_gen: u32, chain_len: u32 },
        Policy { min_engine: BTreeMap<String, u32> },
        Checkpoint(CheckpointBody),
    }
    pub struct AppliedEntry { pub n: u32, pub hash: EntryHash, pub account_id: AccountId,
        pub device_id: DeviceId, pub log_seq: u64, pub log_head: Head, pub applied: Applied }

    pub enum KeyringError {
        Malformed(DecodeError),          // L1, E-2.9 items 1 and 8 → invalid_request / client NonCanonical
        Stale { expected_n: u32 },       // n or prev mismatch → stale_keyring / client KeyringFork
        WrongSpace,                      // space_id mismatch → invalid_request
        Signer(SignerError),             // device validity → unauthorized / client DeviceNotValid (or fetch and retry)
        BadSignature,                    // → unauthorized
        NotAdmin,                        // who-may-sign (spec 7.3) → not_admin / client KeyringRule
        Suite,                           // E-2.8 suite rule → suite_rejected
        Rule(&'static str),              // L2 rules of E-6.4 / E-2.9 items 2-7 → invalid_request / client KeyringRule
    }

    impl KeyringState {
        pub fn signer_requirement(&self, entry: &[u8]) -> Result<SignerRequirement, KeyringError>; // lets an
                                         // async caller fetch chains before apply (client.md C-6.7)
        pub fn genesis(entry: &[u8], s: &dyn SignerLookup) -> Result<(KeyringState, AppliedEntry), KeyringError>;
        pub fn apply(&mut self, entry: &[u8], s: &dyn SignerLookup) -> Result<AppliedEntry, KeyringError>;
        pub fn pending_epoch(&self) -> bool;  // a removal run, or a history-less MemberAdd (E-6.4), awaits
                                              // its epoch; the server rejects a request that ends with
                                              // this true; the client does not pin past it
        // identity and position
        pub fn space_id(&self) -> SpaceId; pub fn len(&self) -> u32; pub fn head_hash(&self) -> EntryHash;
        pub fn hash_at(&self, n: u32) -> EntryHash; pub fn log_anchor(&self, n: u32) -> (u64, Head);
        pub fn owner(&self) -> AccountId; pub fn namespace(&self) -> &str; pub fn min_suite(&self) -> u8;
        pub fn parent(&self) -> Option<SpaceId>;
        // membership at prefix k
        pub fn member_at(&self, k: u32, m: &MemberId) -> Option<&MemberRecord>;
        pub fn members_at(&self, k: u32) -> impl Iterator<Item = &MemberRecord>;
        pub fn role_at(&self, k: u32, m: &MemberId) -> Option<Role>;           // direct or inherited; Owner for the owner
        pub fn is_checkpointer_at(&self, k: u32, m: &MemberId) -> bool;
        pub fn key_at(&self, k: u32, m: &MemberId) -> Option<(KeyId, u32)>;    // (key_id, key_gen) wraps target
        pub fn min_chain_len(&self, a: &AccountId, k: u32) -> u32;             // L(A, k), E-6.2
        // epochs and mount keys
        pub fn epoch_at(&self, k: u32) -> Option<(u32 /* epoch */, u32 /* entry n */)>;
        pub fn epoch_entry(&self, e: u32) -> Option<u32>;
        pub fn mount_public_at(&self, k: u32) -> (&KemPublicKey, MountKeyId);
        pub fn parent_mount_at(&self, k: u32) -> Option<&ParentWrap>;    // newest EpochBody.parent_wrap in 0..k-1:
                                         // the key writers who cannot read the parent wrap to (E-6.5),
                                         // and the key the next HistoryBridge.parent_wrap must use (E-6.4)
        // invites, policy, checkpoints
        pub fn invite_at(&self, k: u32, id: &InviteId) -> Option<InviteInfo>;  // create body, n, cancelled, completed_by
        pub fn invites_at(&self, k: u32) -> impl Iterator<Item = InviteInfo>;
        pub fn min_engine_at(&self, k: u32, engine: &str) -> u32;               // V of E-9.2 (1 if unset)
        pub fn checkpoints(&self) -> impl Iterator<Item = (u32, &CheckpointBody)>;
        // batch authority (spec 6.5 step 3)
        pub fn check_batch_author(&self, b: &Batch) -> Result<(), BatchError>;  // 1 <= keyring_len <= len; role at prefix
                                                                                 // keyring_len is writer/admin/owner (machines: writer)
        pub fn to_snapshot(&self) -> Vec<u8>; pub fn from_snapshot(b: &[u8]) -> Result<Self, DecodeError>;
    }

    /// Cross-account and cross-space checks (E-2.9 items 9, 10). Not part of `apply`; the
    /// server runs them at commit, the client as L2 (`KeyringRule`).
    pub enum KeyRefError { ChainTooShort { chain_len: u32, have: u32 }, UnknownKey,
        UnknownGeneration, PublicMismatch, NotSubject }
    /// E-6.2 account-key reference: `chain_len <= chain.len()`, generation `key_gen` of
    /// `key_id` introduced at an index `< chain_len`, and (`public = Some`, AccountKeyBody)
    /// equality with that generation's key. `chain` MUST be the subject's
    /// (`chain.account_id() == subject`, else `NotSubject`). Returns the public key every
    /// KEM wrap to this member uses.
    pub fn check_key_ref<'a>(chain: &'a AccountState, subject: &AccountId, key_id: &KeyId,
        key_gen: u32, chain_len: u32, public: Option<&[u8]>) -> Result<&'a KemPublicKey, KeyRefError>;
    /// E-6.4 mounted genesis membership: `genesis` lists exactly the person and machine
    /// members of `parent` at prefix `parent_k`, as inherited copies with `first_epoch = 0`
    /// and the same member, kind, role, key_id, key_gen, chain_len, checkpointer,
    /// byte_limit, expires. The server passes the parent's state at the genesis's position
    /// in the request. The client cannot know that prefix from S′'s keyring alone, so it
    /// accepts iff the check passes for **some** `parent_k` in `1..=parent.len()`
    /// (`check_mounted_genesis_any`): deterministic, because the parent's keyring is
    /// append-only and verified, and the server has enforced the exact prefix.
    pub fn check_mounted_genesis(genesis: &GenesisBody, parent: &KeyringState, parent_k: u32)
        -> Result<(), &'static str>;
    pub fn check_mounted_genesis_any(genesis: &GenesisBody, parent: &KeyringState) -> Result<(), &'static str>;
}
```

`apply` checks, in order: L1 (E-6, E-2.9 item 1); `n = len`, `prev = head_hash` (`Stale`);
`space_id` (`WrongSpace`); suite rule; signer key through `SignerLookup` with
`min_chain_len = L(signer, n)`; composite signature; who-may-sign (spec 7.3: admin or owner,
direct or inherited, as of prefix `n`; `checkpoint` by a checkpointer; `account-key` by the
member it concerns; genesis per E-6.4); then every L2 rule of E-6.4 that needs no secret
(E-2.9 items 2-7: removal adjacency, exact epoch and bridge recipient sets (possibly
empty), `parent_wrap` presence and the bridge `parent_wrap.mount_public` equality, non-null
`mount_public` in every epoch that has a `HistoryBridge` or ends a removal run, the
`MemberAdd` classification by `wraps` (history-less adds: `first_epoch` = next epoch and
adjacent break epoch; with-history adds: current-epoch `sek` wrap; invite `with_history`
agreement; inherited adds without wraps or invite), `MemberChange` keeping `inherited`,
plus the epoch sequence; item 8 and the genesis `parent` ⇔ `inherited` rule are L1 and fail
as `Malformed`). `pending_epoch()` is true while a removal run **or a history-less
`MemberAdd`** awaits its epoch. Rules needing secrets (wraps open, new DK, mount seed
matches) are the client's, after `apply`. Rules needing another space's keyring (parent key
genuineness of `EpochBody.parent_wrap.mount_public`; a descendant's history break after an
ancestor's history-less add; mounted genesis membership) are client L2 for members of both
spaces and, for the last two, the server's checks (server.md S-9.3.2, S-9.3.1 via
`check_mounted_genesis`). Rules needing another account's chain (`check_key_ref`, E-6.2)
are run by the server at commit and by the client as L2; on `ChainTooShort` the client
first fetches the subject's chain (C-6.2) and fails with `KeyringRule` only if the server
cannot supply `chain_len` entries.
Server-only rules that need other accounts or the clock (subject account exists and its kind,
machine registered by the signer, invite status and expiry) stay in server.md S-9.3.1,
driven by `Applied`.

### E-21.3 `log::verify_batch_static`

```rust
pub mod log {
    pub enum BatchError { Malformed(DecodeError), Suite, BadSignature, Signer(SignerError),
        KeyringAhead { keyring_len: u32 }, NotWriter }
    /// Canonical decoding and every batch L1 rule (E-2.9 item 1: ops, root, op padding,
    /// plain/kind, version_id, suite equality, suite >= min_suite), then the composite
    /// signature with the key returned by `key` for (account_id, device_id, keyring_len).
    pub fn verify_batch_static(bytes: &[u8], space: &SpaceId, min_suite: u8,
        key: impl FnOnce(&AccountId, &DeviceId, u32) -> Result<SigPublicKey, BatchError>)
        -> Result<Batch, BatchError>;
}
```

Server (server.md S-9.2 step 6): `key` = current device of the session account
(`AccountState::device_current`), then `KeyringState::check_batch_author`. Client (client.md
C-9.2 steps 1-3): `key` = device valid at `L(A, keyring_len)` via `SignerLookup`, after
fetching the keyring if `keyring_len > len` (`KeyringAhead`), then `check_batch_author`.
Stateful checks (head chain, `device_seq`, `seen_seq`, anchors, current epoch, lease, quota)
stay with each side.

### E-21.4 `plain::server_view`

```rust
pub mod plain {
    pub struct PlainInfo {
        pub kind: OpKind, pub node_tag: NodeTag, pub epoch: u32,
        pub version_id: Option<VersionId>,          // version, rewrap, tombstone, moved
        pub parents: Vec<VersionId>,                // version, tombstone, moved (sorted)
        pub manifest: Option<(ManifestId, EdgesHash)>,             // version
        pub other_manifest_refs: Vec<(ManifestId, EdgesHash)>,    // snapshot, view
        pub child_space: Option<SpaceId>,           // mount
        pub checkpoint_n: Option<u32>,              // objection
    }
    pub fn server_view(op: &OpEnvelope) -> Result<PlainInfo, DecodeError>;
}
```

Exactly the server-visible fields of E-8.1. A `moved` op's destination space is inside `ct`
(E-17 issue 21) and is not available to the server.

---

## Implementation note proto-1 (fsync-proto, milestone 1)

Resolutions implemented where E-1..E-21 were silent or ambiguous, and additions to the E-16
surface. Nothing below changes a byte that E-2..E-14 define; every E-19 vector reproduces.

1. **Who may sign `enroll-device` (E-21.1).** The API table ("a holder of every granted
   key") and spec 4.2 ("Holders of the primary key also add ... any device"; "a device
   holding only another key can affect nothing outside it") are both applied: an
   `enroll-device` signed by an *existing* device requires that device to be current, to
   hold the primary key, and to hold every granted key. `master` may sign it with any
   grants; the new device itself only with `grants = []`. Further L2 rules of
   `AccountState::apply`: device IDs are never re-enrolled; `grant-key` to a device that
   already holds the current generation, `register-machine` of the account itself or of a
   registered machine, `revoke-machine` of an unregistered one, and `master-key` in a
   machine account are `Rule`. Holder grants (`add-key`, `rotate-key`, `grant-key`) go only
   to current devices; `rotate-key` does not require the grant set to equal the previous
   holders (spec 4.2 lets a rotation drop holders). Chains have no minimum suite:
   `ChainError::Suite` means "suite not supported".
2. **Keyring L2 additions in `KeyringState::apply` (secret-free, deterministic, run by both
   sides).** Entry 1 is `epoch` 0 and epoch 0 is only entry 1 (API "first two keyring
   entries"); `(log_seq, log_head)` never goes backwards (same `log_seq` ⇒ same head;
   client.md C-8.2, server S-9.3 step 6.2b); a `checkpoint` has `seq <= log_seq`,
   `seq = log_seq ⇒ head = log_head`, `seq = 0 ⇒ head = HEAD_0`; invite IDs are unique per
   keyring, `cancel` names an open invite; an add naming an invite needs an open invite, a
   person record and the invite's role (server S-9.3.1 checks the same, so this only
   prevents wedging); inherited adds only in mounted spaces; `KeyWrap`s of a with-history
   add have `epoch <=` the current epoch and `bridge` wraps name a history-break epoch; a
   `MemberChange` cannot grant or take the `owner` role. Public keys (`mount_public`,
   `LinkKeys`, `ParentWrap.mount_public`, `AccountKeyBody.public`) must parse and every KEM
   wrap must be `KEM_WRAP_LEN` bytes, as `Malformed` (E-2.6 lengths "checked by crypto",
   applied at verification time so a server never stores an unopenable wrap).
   `account-key` updates the member's current record (`key_id`, `key_gen`, `chain_len`),
   which E-6.4's "as updated by account-key entries" requires for the wrap exactness rules.
3. **Additional L1 checks at decode** (each follows from a CDDL comment): `Batch.keyring_len
   >= 2`, `device_seq >= 1`, `seen_seq = 0 ⇒ seen_head = HEAD_0`; `KeyringEntry.log_seq = 0
   ⇒ log_head = HEAD_0` and non-genesis `space_id` non-zero; `ChainEntry.account_id`
   non-zero after entry 0; `Live.counter >= 1`; E-8.1 node tags: zero for `view` and
   `objection`, non-zero for the node-scoped kinds, either for `snapshot`; non-empty
   `InviteCreate.secret` when present (`[+ MemberWrap]`) and `add-key`/`rotate-key` grants.
4. **`KeyWrap` order "(epoch, type)"**: `type` compares as `sek < bridge`, the order of
   their canonical encodings (and of `WrapType`'s declaration).
5. **`check_mounted_genesis`** also requires the parent's namespace (spec 6.1 MUST).
6. **API additions.** `Decode::decode_canonical` (= `from_slice`, server P-1);
   `KeyringAppend::decode_raw`, `SpaceCreate::split_raw`, `log::split_log_record`,
   `log::log_record_bytes`, `realtime::{split_message, message_bytes, batches_body,
   keyring_body}`, `api::chunk_read_prefix` (byte-for-byte storage without re-encoding);
   `log::log_head(prev, batch_bytes)`; `BatchError::{TooLarge, WrongSpace}` (1 MiB limit and
   the space check inside `verify_batch_static`); pure stateful log checks
   `log::{check_head, check_keyring_current, check_anchors, check_device_seq, check_seen,
   check_epoch}` with `LogCheckError` (spec 6.4 steps 2-3, 6.5 steps 1, 4-6, spec 4.4);
   `pin::{Pin, LogPin, PinError}` with `AccountState/KeyringState::{pin, extends}` (spec 4.2,
   6.5, 7.3 TOFU pins); `live::{seal_live, open_live, LiveError}`;
   `op::{check_header, check_node_tag, payload_bytes, padding_for, seal_op_with_nonce}`;
   `invite::{parse_invite_url, normalize_email, emails_match}`; `api::{verify_grant,
   GrantError, MeteringKey}`; `auth::{request_mac_header, verify_request_mac_header,
   verify_connect_mac, grant_sig_input}`; `KeyringState::{current_epoch, is_history_break,
   mount_keys, kind_at, genesis_signer_requirement}`; `AccountState::{entry, hash_at,
   enrolled_by, keys, machines}`; `KeyGeneration.wraps` (per-holder wrapped seeds, used by
   `grants_to`); `ChainApplied` carries the decoded `body` and `self_enrollment` instead of
   a separate `ChainChange`; `fsync_proto::cbor` aliases `codec`. The account ID of an
   entry 0 is `ChainEntry::derived_account_id()` (the field `account_id` is zero there).
7. **`unpad_payload` / `open_op` checks.** `unpad_payload` applies the E-9.2 header rules
   (`payload_type = kind`, `engine = fsync-tree` for non-doc kinds, `doc_id` presence
   and equality with a document snapshot's `node_id`); `open_op` adds
   `RewrapBody.version_id = plain.version_id` and `MountBody.child_space =
   plain.child_space`. The node-tag rule is `op::check_node_tag(env, header, body, stk)`
   (a `doc` payload is checked against `header.doc_id`); the engine version rule is
   `PayloadHeader::takes_effect(V)` with `V = KeyringState::min_engine_at`.
8. **Codec.** `MapDecoder` enforces order for every key it reads or skips, so an
   out-of-order map is always rejected, though sometimes as `MissingKey` rather than
   `KeyOrder`. Generic items (`skip`, `Raw`) enforce depth 32; typed decoders have a static
   depth far below it. `Vec<T>` decoding never preallocates more than 256 elements.
   `Problem` (REJECT) decodes leniently and fills `type`/`title`/`status` from `code` when
   absent.
9. **Vectors.** `testvectors/encoding.json` holds every E-19 value, the E-19.9 negative
   vectors (each with the type it must fail to decode as), and the E-19.10 / E-19.12
   state-machine cases as hex entries (a deduplicated `pool` referenced by index: account
   chains, parent keyring, setup entries, the entry under test, expected outcome). The test
   regenerates the file's content, requires equality, and replays every case from the
   file's bytes. The file is written only with `FSYNC_REGEN_VECTORS=1` (crypto-2 policy).
   The E-19.2 layout entry (placeholder `sig = h'eeeeeeee'`) is not decodable because its
   first signature byte violates the suite rule; the vector keeps it as layout only.
10. **E-17 issue 4 in `check_anchors`.** Implemented as client.md C-9.2 step 4 (exact
    anchoring): (a) `E_{keyring_len-1}.log_seq < seq`, (b) when more entries are verified,
    `E_{keyring_len}.log_seq >= seq`.

## Implementation note proto-2 (fsync-proto, review hardening)

1. **`ObjectionBody.checkpoint_n = ObjectionPlain.checkpoint_n` (E-9.3 L3).** E-9.3's L3
   list binds `RewrapBody.version_id` and `MountBody.child_space` to their plain fields but
   omits the objection: the server acts on `PlainInfo.checkpoint_n` (E-21.4) and clients on
   the body, so a mismatch would let them disagree about the disputed checkpoint. `open_op`
   rejects it (L3, like the other two equalities); every client reaches the same decision.
2. **Doc payload engine.** `check_header` (hence `unpad_payload` and `open_op`) requires
   `engine = "loro"` (`op::DOC_ENGINE`) for `doc` payloads, as E-9.2 prescribes.
3. **`AccountCreateRequest` (E-15.5)** is deserialized by the presence of `kind`: a present
   `kind` (including `null`) must be `"machine"`, otherwise the body is rejected; without
   `kind`, `id_token` and `master_blob` are required.
4. **`Time` range (E-15.3).** `Time::new` is the checked constructor; `to_rfc3339` returns
   `None` and JSON serialization fails above `9999-12-31T23:59:59Z` instead of clamping.
5. **`LogPin::check(server_seq, head_at_pinned)`** takes the head at the pinned seq as a
   required `Head`: extension (spec 6.5) is undecidable without it.
6. **`log::check_epoch`** fails with `Epoch` when `keyring_len` exceeds the known keyring
   (no clamping); `check_device_seq` fails on `u64` overflow.
7. **Fuzzing (E-2.7).** `fsync_proto::fuzz::codec_roundtrip(&[u8])` is the
   `codec_roundtrip` target body (every top-level decoder, splitter, payload/padding and
   text parser; panics only on a non-injective decode). The crate's tests drive it with a
   seeded mutation fuzzer over valid encodings of every top-level structure plus random
   inputs up to 4 KiB (`FUZZ_ITERS` sets the count); a cargo-fuzz wrapper is not checked in
   because the toolchain (nightly, libfuzzer) is not part of the workspace build.
8. **`KeyringState` clone** is O(1): its collections are `Arc`-shared and copied on write.

## Implementation note proto-3 (fsync-proto, final review SEC-1 and SEC-4)

1. **encoding-SEC-1: signers must hold the key their membership names (spec 2, spec 4.2
   "Authority", API "Authorization").** `device_valid` (C-6.7) accepts any device in the
   chain, including one a malicious server self-enrolled (`enroll-device`, no grants,
   E-5.1), which would then sign the member's keyring entries (an epoch with a
   server-chosen SEK) and batches. Every verifier now also checks key holding:
   `SignerLookup::check_key_held(account, device, key_id, key_gen, L)`, where
   `(key_id, key_gen)` is the signer's member record at prefix `k` (`n` for keyring
   entries, the genesis record for `n = 0`, `keyring_len` for batches).
   `KeyringState::genesis`/`apply` call it after the signature and who-may-sign checks
   (failure `KeyringError::Signer(SignerError::KeyNotHeld)`; client `DeviceNotValid`,
   server `unauthorized`). Policies: `CurrentDevices` (server) requires the device to hold
   the key's current generation, which is `>= key_gen` (the server's `key_not_held`);
   `AtMinChainLen` (client) uses `AccountState::device_held_key`: the device was granted
   generation `key_gen` or a later one at some point in the append-only chain, the
   time-tolerant form matching C-6.7's removal rule, so every client decides alike.
   `KeyringState::member_signer_key(k, account, device, lookup)` combines both checks for
   batch verifiers (spec 6.5 step 2); `SignerRequirement.key` names the key so an
   asynchronous caller can fetch a chain whose pinned prefix predates the `grant-key`.
2. **encoding-SEC-4: inherited records change only from above (spec 7.5 "cannot be
   removed there").** A `MemberRemove` or `MemberChange` whose record as of entry n-1 has
   `inherited = true` must be signed by the space's owner or by an account whose own
   record at n-1 is an inherited admin; otherwise `Rule`. Such changes only mirror an
   ancestor's change (S-9.3.2), whose signer is an admin of the ancestor and hence an
   inherited admin (or the owner) here. Limitation: an account that was a direct admin of
   S′ before becoming an admin of an ancestor keeps its direct record in S′ (S-9.3.2 adds
   no inherited copy over an existing record), so it cannot propagate inherited changes
   into S′; another ancestor admin or the owner must sign them.
3. **Pre-verified signatures (server.md server-review-1, DOS-2).** `SignerLookup` has a
   default method `sig_preverified(entry, pk) -> bool` (default `false`). When it returns
   true for the exact entry bytes and the signer key that `signer_key` returned,
   `genesis`/`apply` skip only the signature check; signer lookup, who-may-sign, key
   holding and every rule still run. The server uses it so its single writer does not
   repeat the signature checks its read-only pre-check already did.
