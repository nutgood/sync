# Crypto decisions (`fsync-crypto`)

Status: design for milestone 1. Owner: crypto area. Normative for every crate that uses
crypto. Section IDs (`C-n.m`) are stable; code cites them (`/// crypto.md C-9.2`).
"Spec" means `PROTOCOL.md`, Draft 0.3. "API" means its API reference.

---

## C-0 Conventions

- C-0.1 `||` is byte concatenation. `x[a..b]` is bytes `a` (inclusive) to `b` (exclusive).
- C-0.2 **Integers in every byte string this document defines are fixed-width unsigned
  big-endian**: `u8`, `u16_be`, `u32_be`, `u64_be`. Only exception: the chunk frame length
  prefix `u32_le(len(data))`, which spec 5.2 fixes (owned by chunker.md). Byte strings owned by
  other files (encoding.md preimages, prolly-tree.md AD) use their own stated byte order; crypto
  takes them as opaque bytes.
- C-0.3 IDs have fixed widths: `account_id` 32 B, `space_id` 16 B, `device_id` 16 B,
  `node_id` 16 B, `invite_id` 16 B, `version_id`/`manifest_id`/`chunk_id`/`key_id` 32 B,
  nonces in sessions and realtime 32 B. Crypto takes them as `&[u8; N]`, never as strings.
  `device_id` is not random: it is derived from the device's public keys by encoding.md E-4
  (`H(DEVICE_ID, u32le(len(dsig_public)) ‖ dsig_public ‖ dkem_public)[0..16]`), and verifiers
  recompute it. The account `key_id` is also encoding.md E-4's (hash of the generation-0 public
  key, stable across rotations). See C-4.3.
- C-0.4 Strings fed into crypto inputs are UTF-8 bytes, no NUL terminator, no normalization
  unless stated.
- C-0.5 "random" means bytes from `getrandom::fill` (C-23). A function that needs randomness
  returns `Result<_, CryptoError>` and never panics on RNG failure.
- C-0.6 All context strings have the form `fsync <purpose> v<N>` (spec 4.5), are listed
  once in C-3, and exist in code only as `const`s in `fsync_crypto::ctx`.

---

## C-1 Suite 1 and pinned references

### C-1.1 Suite identifier

| Suite byte | Name (discovery `suites[].name`) | Components |
| --- | --- | --- |
| `0x00` | reserved, invalid | — |
| `0x01` | `p384-mlkem768-mldsa65` | KEM: composite ML-KEM-768 + ECDH P-384 (C-6). Sig: composite ML-DSA-65 + ECDSA P-384 (C-7). AEAD: XChaCha20-Poly1305 (C-8). Hash/MAC/KDF: BLAKE3 (C-2). STREAM over XChaCha20-Poly1305, 64 KiB segments (C-9). |
| `0x02`–`0xFF` | unassigned | Decoders MUST reject with `CryptoError::UnsupportedSuite`. |

The spec's algorithm choices are kept (ML-KEM-768, ML-DSA-65, P-384). Both composites exist
as IETF-registered combinations, and their sizes match spec 4.1 exactly (C-4).

### C-1.2 Pinned documents (resolves spec 16 "Draft pinning")

| Topic | Pinned reference | Exact item used |
| --- | --- | --- |
| Composite signature | **RFC 10073** (Nov 2026, published from draft-ietf-lamps-pq-composite-sigs-19) | `id-MLDSA65-ECDSA-P384-SHA512`, OID 1.3.6.1.5.5.7.6.46, Label `COMPSIG-MLDSA65-ECDSA-P384-SHA512`, PH = SHA-512, ECDSA `ecdsa-with-SHA384` on secp384r1, Prefix `CompositeAlgorithmSignatures2025` |
| Composite KEM | **draft-ietf-lamps-pq-composite-kem-24** (4 Dec 2026, in RFC Editor queue) | `id-MLKEM768-ECDH-P384-SHA3-256`, OID 1.3.6.1.5.5.7.6.60, KEM combiner Label `MLKEM768-P384`, combiner SHA3-256 (its section 3.4) |
| ML-KEM | FIPS 203 | ML-KEM-768, `KeyGen_internal(d, z)`, `Encaps_internal(ek, m)` |
| ML-DSA | FIPS 204 | ML-DSA-65, `KeyGen_internal(ξ)`, pure `ML-DSA.Sign` with a context, hedged (C-7.4) |
| ECDH | SP 800-56A Rev 3, 5.7.1.2 | Shared secret Z = 48-byte big-endian x-coordinate |
| ECDSA | FIPS 186-5, RFC 6979 | P-384 with SHA-384, deterministic nonce (RFC 6979), low-S (C-7.5) |
| BLAKE3 | BLAKE3 spec (2020) | `hash`, `keyed_hash`, `derive_key`, XOF |
| AEAD | RFC 8439 + draft-irtf-cfrg-xchacha-03 | XChaCha20-Poly1305 |
| STREAM | Hoang, Reyhanitabar, Rogaway, Vizár, "Online AE and its Nonce-Reuse Misuse-Resistance" (CRYPTO 2015) | nonce = prefix ‖ counter ‖ last-flag; same layout as RustCrypto `StreamBE32` (C-9) |

If the composite-KEM RFC is published with a combiner or encoding different from -24, suite 1
stays on -24 and a new suite is defined. Suite 1 never changes meaning.

### C-1.3 Not chosen

- **CFRG hybrid KEMs** (draft-irtf-cfrg-hybrid-kems-12, draft-irtf-cfrg-concrete-hybrid-kems-04):
  no ML-KEM-768 + P-384 instance (only MLKEM768-P256, MLKEM768-X25519, MLKEM1024-P384).
  Using one would change the spec's algorithms.
- **ML-KEM-1024 / ML-DSA-87** (spec 16 asks): rejected for suite 1. ML-KEM-768 and ML-DSA-65
  are NIST category 3, which matches P-384's ~192-bit classical level. The larger sets would add
  ~400 B per wrap and ~1.3 KB per signature with no gain against the stated threat model. A
  future suite can choose them.

### C-1.4 Rust dependencies (exact; workspace `[workspace.dependencies]`)

| Crate | Version | Features | Use |
| --- | --- | --- | --- |
| `ml-kem` | `=0.3.8` | `default-features = false`, `["alloc", "zeroize", "hazmat"]` | `DecapsulationKey::<MlKem768>::from_seed`, `EncapsulationKey::new`, `encapsulate_deterministic` (needs `hazmat`), `Decapsulate` |
| `ml-dsa` | `=0.1.3` | `default-features = false`, `["alloc", "zeroize"]` | `SigningKey::<MlDsa65>::from_seed`, `ExpandedSigningKey::sign_internal`, `VerifyingKey::{encode, decode, verify_with_context}` |
| `p384` | `=0.14.0` | `default-features = false`, `["arithmetic", "ecdsa", "ecdh", "alloc"]` | `SecretKey::from_bytes`, `ecdh::diffie_hellman`, `ecdsa::{SigningKey, VerifyingKey, Signature}` (DER, `normalize_s`) |
| `sha2` | `=0.11.3` | `default-features = false` | SHA-512 pre-hash (C-7) |
| `sha3` | `=0.12.0` | `default-features = false` | SHA3-256 KEM combiner (C-6) |
| `chacha20poly1305` | `=0.11.0` | `default-features = false`, `["alloc", "zeroize"]` | `XChaCha20Poly1305` |
| `blake3` | `=1.8.9` | default + `["zeroize"]` | all hashing |
| `getrandom` | `=0.4.4` | wasm32 target only: `["wasm_js"]` | randomness |
| `zeroize` | `=1.9.2` | `["derive"]` | secrets |
| `subtle` | `=2.6.1` | `default-features = false` | constant-time compares |
| `thiserror` | `=2.0.21` | — | errors |

Verified in `/tmp/design-crypto/probe` on rustc 1.100.1: native build and tests pass, and
`cargo build --target wasm32-unknown-unknown` succeeds with only the `wasm_js` feature (no
RUSTFLAGS). The C-6/C-7 construction built on these crates reproduces the RFC 10073 Appendix E
vector for `id-MLDSA65-ECDSA-P384-SHA512` (verify `s` and `sWithContext`, and pk regenerated from
`sk`) and the draft-24 vector for `id-MLKEM768-ECDH-P384-SHA3-256` (decaps gives `k`).
`aes =0.9.4` belongs to chunker.md. `fsync-crypto` does not depend on `ciborium` or `serde`.

`sign_internal` in ml-dsa 0.1.3 is `pub` but marked "TODO: feature-gate". The exact `=` pin
protects us. Before any upgrade, C-7.4 says how to replace it with `sign_randomized`.

---

## C-2 BLAKE3 modes

Four functions. Every use in the protocol goes through them, with a context string from C-3.

- C-2.1 **Hash**: `H(ctx, m) = BLAKE3.hash(ctx || m)` (32 B).
- C-2.2 **MAC**: `MAC(K, ctx, m) = BLAKE3.keyed_hash(K, ctx || m)` (32 B). `K` is 32 B.
- C-2.3 **KDF**: `KDF(K, ctx, info) = BLAKE3.derive_key(context = ctx, key_material = K || info)`,
  32 B. `K` is always exactly 32 B, so `K || info` is unambiguous. `info` may be empty.
  The spec writes `KDF(DK, "ctx" || h)`. That notation means `KDF(DK, ctx, h)` here.
- C-2.4 **KDF-XOF**: `KDF_n(K, ctx, info)` = the first `n` bytes of the XOF output of
  `BLAKE3.Hasher::new_derive_key(ctx).update(K || info).finalize_xof()`.
  `KDF_32 = KDF`.
- C-2.5 Domain separation. Hash and MAC put `ctx` at the front of the message. KDF passes it
  as the BLAKE3 derive-key context string, so the string still begins the KDF input
  (spec 4.5). Message-prefix separation needs the context set to be **prefix-free**: no string
  in C-3 is a prefix of another. A unit test enforces this. Every string matches
  `^fsync [a-z0-9 ]+ v[1-9]$` and contains " v<digit>" only at its end. Version 10 and
  above are forbidden, so `v1` can never be a prefix of `v10`.
- C-2.6 Where a variable-length field is followed by another field, the encoding length-
  prefixes it. Every layout below is injective. Each has at most one unprefixed variable-length
  field, and it is last.
- C-2.7 Comparing MACs or hashes as secrets: `subtle::ConstantTimeEq` (or `blake3::Hash`'s
  constant-time `==`). Never `==` on slices.

---

## C-3 Context string registry

Mode: **H** hash prefix (C-2.1), **M** MAC prefix (C-2.2), **K** KDF context (C-2.3/2.4),
**S** signature message prefix (C-7.1), **A** AEAD associated-data prefix. "Spec" means the
string is given literally by the spec. "Owner" is the area that defines the bytes after the
prefix. "crypto" means this document defines everything.

| Rust const (`ctx::`) | String | Mode | Owner | Used for |
| --- | --- | --- | --- | --- |
| `KEM_KEYGEN_MLKEM` | `fsync kem keygen mlkem768 v1` | K (64 B) | crypto | ML-KEM `d‖z` from key seed (C-5.2) |
| `KEM_KEYGEN_P384` | `fsync kem keygen p384 v1` | K (XOF) | crypto | ECDH scalar from key seed (C-5.2) |
| `KEM_ENCAPS_P384` | `fsync kem encaps p384 v1` | K (XOF) | crypto | ephemeral ECDH scalar from encaps randomness (C-6.2) |
| `SIG_KEYGEN_MLDSA` | `fsync sig keygen mldsa65 v1` | K | crypto | ML-DSA ξ from key seed (C-5.3) |
| `SIG_KEYGEN_P384` | `fsync sig keygen p384 v1` | K (XOF) | crypto | ECDSA scalar from key seed (C-5.3) |
| `KEM_FINGERPRINT` | `fsync kem key id v1` | H | crypto | `kem_fingerprint` of a KEM public key, used only inside KEM-wrap AD (C-4.3, C-12.2). Not an identifier. |
| `SIG_FINGERPRINT` | `fsync sig key id v1` | H | crypto | signing-key fingerprint, display and caching only (C-4.3) |
| `ACCOUNT_ID` | `fsync account id v1` | H | spec; encoding.md E-4 | `account_id` |
| `DEVICE_ID` | `fsync device id v1` | H | encoding.md E-4 | `device_id` (first 16 B) |
| `ACCOUNT_KEY_ID` | `fsync account key id v1` | H | encoding.md E-4 | account `key_id` (generation-0 public key) |
| `SPACE_ID` | `fsync space id v1` | H | spec; encoding.md E-4 | `space_id` |
| `MOUNT_KEY_ID` | `fsync mount key id v1` | H | encoding.md E-4 | `mount_key_id` |
| `LINK_ID` | `fsync link id v1` | H | encoding.md E-4 | `link_id` (link member ID) |
| `KEM_WRAP_KEY` | `fsync kem wrap key v1` | K (56 B) | crypto | KEM-wrap AEAD key + nonce (C-12.1) |
| `KEM_WRAP_AD` | `fsync kem wrap v1` | A | crypto | KEM-wrap AD (C-12.2) |
| `SYM_WRAP_AD` | `fsync sym wrap v1` | A | crypto | symmetric-wrap AD (C-12.3) |
| `OP_KEY` | `fsync op key v1` | K | crypto | `K_op` (C-13.1) |
| `FILE_KEY_WRAP` | `fsync file key wrap v1` | K | crypto | `K_fk(node)` (C-13.1) |
| `LIVE_KEY` | `fsync live key v1` | K | crypto | `K_live` (C-13.1) |
| `LIVE_ENC_KEY` | `fsync live enc key v1` | K | crypto | live AEAD key (C-16) |
| `LIVE_MAC_KEY` | `fsync live mac key v1` | K | crypto | per-device live MAC key (C-16) |
| `VIEW_KEY` | `fsync view key v1` | K | crypto | `K_view(name, version)` (C-13.1) |
| `META_KEY` | `fsync meta key v1` | K | crypto | `K_meta` (C-13.1) |
| `HISTORY_KEY` | `fsync history key v1` | K | crypto | `K_hist` history-wrap key (C-13.1) |
| `CHECKPOINT_KEY` | `fsync checkpoint key v1` | K | crypto (key), prolly-tree.md PT-2.3 (use) | `K_ckpt_e` (C-13.1) |
| `CHECKPOINT_ROOT` | `fsync checkpoint root v1` | A | prolly-tree.md PT-8.2 | `CheckpointRoot` AEAD AD |
| `NODE_TAG` | `fsync node tag v1` | M (STK) | crypto | `node_tag` (C-13.2) |
| `VIEW_NAME_TAG` | `fsync view name tag v1` | M (STK) | crypto | published-view `name_tag` (C-13.2) |
| `TREE_STATE_KEY` | `fsync tree state key v1` | K (STK) | crypto (key), prolly-tree.md PT-2.1 (use) | `K_state`, key for Prolly page / state hashes (C-13.2) |
| `TREE_BOUNDARY_KEY` | `fsync tree boundary key v1` | K (STK) | crypto (key), prolly-tree.md PT-2.1 (use) | `K_bound`, key for Prolly page boundaries (C-13.2) |
| `TREE_LOCALITY` | `fsync tree locality v1` | M (STK, empty message) | prolly-tree.md PT-4.4 | `tree_locality` upload hint (C-13.2) |
| `PROLLY_PAGE` | `fsync prolly page v1` | M (`K_state`) | prolly-tree.md PT-3.6 | page hash over `PageBody` (= state hash of the root page) |
| `PROLLY_BOUNDARY` | `fsync prolly boundary v1` | M (`K_bound`) | prolly-tree.md PT-3.3 | boundary PRF |
| `OPAQUE_DOC_STATE` | `fsync opaque doc state v1` | H | prolly-tree.md PT-5.7 | fallback hash chain for raw tree inputs |
| `CHUNK_MAC` | `fsync chunk v1` | M (DK) | spec | chunk `h` (C-14.1) |
| `CHUNK_KEY` | `fsync chunk key v1` | K (DK) | spec | chunk key `CK` (C-14.1) |
| `CHUNK_ID` | `fsync chunk id v1` | H | spec | `chunk_id`, `manifest_id` (C-14.3) |
| `CHUNKER_HASH_A` | `fsync chunker hash a v1` | K (XOF 72 B, DK) | crypto (derivation), chunker.md C-3.2 (bit layout) | first Toeplitz hash key `TK_a` (C-13.3) |
| `CHUNKER_HASH_B` | `fsync chunker hash b v1` | K (XOF 72 B, DK) | crypto (derivation), chunker.md C-3.2 (bit layout) | second Toeplitz hash key `TK_b` (C-13.3) |
| `CHUNKER_AES` | `fsync chunker aes v1` | K (DK) | crypto | AES-256 chunker key `K_aes` (C-13.3) |
| `MANIFEST_KEY` | `fsync manifest key v1` | K (FK) | chunker.md C-12.1 | root-manifest key `RK` (C-14.4) |
| `MANIFEST_SUB_MAC` | `fsync manifest sub v1` | M (FK) | chunker.md C-12.2 | sub-manifest synthetic IV `hs` (C-14.4) |
| `MANIFEST_SUB_KEY` | `fsync manifest sub key v1` | K (FK) | chunker.md C-12.2 | sub-manifest key `SK` (C-14.4) |
| `EDGES` | `fsync edges v1` | H | spec; encoding.md E-8.3 / chunker.md C-14 | `edges_hash` |
| `OP_AD` | `fsync op v1` | A | spec; encoding.md (layout) | op AEAD associated data (C-15) |
| `VERSION_ID` | `fsync version id v1` | H | encoding.md E-8.2 | `version_id` (spec 8.1) |
| `TOMBSTONE` | `fsync tombstone v1` | H (empty message) | encoding.md E-8.2 | `TOMBSTONE_MARKER` |
| `MOVED` | `fsync moved v1` | H (empty message) | encoding.md E-8.2 | `MOVED_MARKER` |
| `BATCH_SIG` | `fsync batch v1` | S | spec; encoding.md E-10.1 | batch signature |
| `BATCH_ID` | `fsync batch id v1` | H | encoding.md E-10.3 | `batch_id`, the inner hash of the log head (S-6) |
| `LOG_HEAD` | `fsync log head v1` | H | spec; encoding.md E-10.4 | log head chain (C-21) |
| `MERKLE_LEAF` | `fsync merkle leaf v1` | H | encoding.md E-10.2 | batch op Merkle leaf |
| `MERKLE_NODE` | `fsync merkle node v1` | H | encoding.md E-10.2 | batch op Merkle inner node |
| `MERKLE_EMPTY` | `fsync merkle empty v1` | H (empty message) | encoding.md E-10.2 | Merkle root of an empty list |
| `KEYRING_SIG` | `fsync keyring v1` | S | spec; encoding.md E-3.2 | keyring entry signature |
| `KEYRING_ENTRY` | `fsync keyring entry v1` | H | encoding.md E-3.3 | keyring `prev` / `keyring_hash` |
| `CHAIN_SIG` | `fsync chain v1` | S | encoding.md E-3.2 | account-chain entry signature |
| `CHAIN_ENTRY` | `fsync chain entry v1` | H | encoding.md E-3.3 | chain `prev` / head hash, `ChainAppendResponse.hash` |
| `DOC_STATE` | `fsync doc state v1` | H | document engine | verified visible state and owner-bound frontier (§6.7) |
| `VIEW_CODE` | `fsync view code v1` | H | client | `ViewDef.code_hash` (spec 9.1) |
| `SESSION_SIG` | `fsync session v1` | S | spec; crypto (layout) | session proof signature (C-17.1) |
| `SESSION_KEY` | `fsync session key v1` | K | crypto | session key (C-17.2) |
| `REQUEST_MAC` | `fsync request v1` | M | spec; crypto (layout) | HTTP request MAC (C-17.3) |
| `CONNECT_MAC` | `fsync connect v1` | M | spec; crypto (layout) | realtime `PROVE` MAC (C-17.4) |
| `LIVE_AD` | `fsync live ad v1` | A | crypto; encoding.md E-12.1 | live AEAD AD (C-16) |
| `LIVE_MAC` | `fsync live v1` | M | crypto; encoding.md E-12.1 | live message MAC (C-16) |
| `MASTER_CHECKSUM` | `fsync master key checksum v1` | H | crypto | FSMK1 checksum (C-18.1) |
| `MASTER_SIG_SEED` | `fsync master sig seed v1` | K | crypto | master signing key seed (C-18.3) |
| `MASTER_KEM_SEED` | `fsync master kem seed v1` | K | crypto | master KEM key seed (C-18.3) |
| `LINK_KEM_SEED` | `fsync link kem seed v1` | K | crypto | share-link KEM key seed (C-19) |
| `LINK_SIG_SEED` | `fsync link sig seed v1` | K | crypto | share-link signing key seed (C-19) |
| `LINK_BEARER` | `fsync link bearer v1` | K | crypto | share-link bearer token (C-19) |
| `LINK_BEARER_HASH` | `fsync link bearer hash v1` | H | crypto; encoding.md E-6.2 | stored bearer hash (C-19) |
| `INVITE_MAC_KEY` | `fsync invite mac key v1` | K | crypto | `K_inv` (C-20) |
| `INVITE_ACCEPT_MAC` | `fsync invite accept v1` | M | crypto; encoding.md E-11.2 (input bytes) | `Acceptance.mac` (C-20) |
| `ACCEPTANCE_SIG` | `fsync invite acceptance v1` | S | encoding.md E-3.2 / E-11.2 | `Acceptance.sig` |
| `MANIFEST_GRANT_SIG` | `fsync manifest grant v1` | S | encoding.md E-14.6 | metering grant signature (spec 14.5) |
| `SAFETY_NUMBER` | `fsync safety number v1` | H | crypto | safety numbers (C-22) |
| `PAIRING_CODE` | `fsync pairing code v1` | H | client.md C-6.5 | device pairing code |
| `LOCAL_RECORD` | `fsync local record v1` | H | client.md C-19.3 | local store record hash |
| `SIGNUP_REQUEST` | `fsync signup request v1` | H | client.md C-17.3, implementation note client-24 | client-only idempotency key for a saved signup and its exact request body |
| `BENCH_NODE` | `fsync bench node v1` | H | prolly-tree.md PT-11.2 (bench only) | benchmark `node_id`s (PT-0.4); not used by the protocol |

Removed by the consistency round of 2026-12-16 and MUST NOT be reintroduced with another
meaning: `fsync tree hash key v1`, `fsync tree page v1`, `fsync batch hash v1`,
`fsync chain hash v1`, `fsync keyring hash v1`, `fsync acceptance v1`,
`fsync master wrap key v1`, `fsync master blob v1`, `fsync chunker hash expand v1`.
Not adopted from other files (deleted there by the same round): `fsync account key grant v1`,
`fsync account key recovery v1`, `fsync epoch wrap v1`, `fsync bridge wrap v1`,
`fsync mount wrap v1`, `fsync epoch meta v1`, `fsync history v1`,
`fsync bridge v1`, `fsync file key v1`, `fsync invite secret v1`,
`fsync invite key v1` (KEM and symmetric wraps use C-12.2/C-12.3 AD instead),
`fsync live mac v1`.

`ctx::ALL` lists every row above, `BENCH_NODE` included.

Another area that needs a new string adds a row here in the same PR, and the prefix-free test
must still pass.

---

## C-4 Encoded public objects and sizes

Spec 4.1 says every key and signature carries a suite identifier. `KeyringEntry` and `Batch`
have no suite field. So **every public key, KEM ciphertext, signature and wrap this crate
emits begins with its suite byte** (S-2). Any structure that also has a `suite` field MUST
carry the same value (encoding.md enforces this).

### C-4.1 Layouts (suite 1)

| Object | Layout | Length |
| --- | --- | --- |
| `KemPublicKey` | `0x01 ‖ mlkem_ek (1184, FIPS 203 ByteEncode) ‖ p384_point (97, SEC1 uncompressed, 0x04 ‖ X ‖ Y)` | 1282 |
| `KemCiphertext` | `0x01 ‖ mlkem_ct (1088) ‖ p384_ephemeral_point (97, uncompressed)` | 1186 |
| `SigPublicKey` | `0x01 ‖ mldsa_pk (1952, FIPS 204 pkEncode) ‖ p384_point (97, uncompressed)` | 2050 |
| `Signature` | `0x01 ‖ mldsa_sig (3309, FIPS 204 sigEncode) ‖ ecdsa_der (DER Ecdsa-Sig-Value, RFC 3279)` | 3318–3414 (typically 3412) |
| `KemWrap` | `KemCiphertext (1186) ‖ aead_ct (32 + 16)` | 1234 |
| `SymWrap` | `0x01 ‖ nonce (24) ‖ aead_ct (32 + 16)` | 73 |
| `KeySeed` (private, C-5.5) | 32 random or derived bytes | 32 |

Without the suite byte, the component bytes are exactly the RFC 10073 / draft-24
`SerializePublicKey`, `SerializeCiphertext` and `SerializeSignatureValue` outputs
(spec: ~1281, ~1185, ~2049, ~3.4 KB).

### C-4.2 Parsing rules (all MUST)

- Length exact for fixed objects. For `Signature`, `3318 ≤ len ≤ 3414`.
- First byte is a known suite, else `UnsupportedSuite`.
- P-384 points: exactly 97 bytes, first byte `0x04`, on the curve, not the identity. Compressed
  and hybrid SEC1 forms are rejected.
- ML-KEM `ek`: `EncapsulationKey::new` must succeed (FIPS 203 modulus check).
- ML-DSA `pk`: any 1952 bytes decode. Parsing is costly (expands A). Callers SHOULD cache parsed
  `SigPublicKey`s.
- `Signature` strictness: C-7.5.

### C-4.3 Key IDs

- `kem_fingerprint(pk) = H(KEM_FINGERPRINT, KemPublicKey bytes incl. suite byte)` (32 B). It
  names the exact public key a KEM wrap was made to and is used **only** inside the KEM-wrap AD
  (C-12.2, `recipient_fp`). It is not a protocol identifier and never appears in a structure.
- `sig_fingerprint(pk) = H(SIG_FINGERPRINT, SigPublicKey bytes)` (32 B). Display and cache
  lookups only.
- Protocol identifiers are encoding.md E-4's and are computed by proto's `ids::` functions
  with the C-3 contexts. Crypto does not define a second form:
  - account `key_id = H(ACCOUNT_KEY_ID, generation-0 KemPublicKey bytes incl. suite byte)`,
    stable across rotations. This is spec 4.2's account-key ID and `Acceptance.account_key_id`.
    A key at a given generation is named by `(key_id, generation)`; its public key comes from
    the account chain.
  - `device_id = H(DEVICE_ID, u32le(len(dsig_public)) ‖ dsig_public ‖ dkem_public)[0..16]`.
    Derived, not random; verifiers recompute it (encoding.md E-4 L1).
  - `mount_key_id = H(MOUNT_KEY_ID, mount_public)`, `link_id = H(LINK_ID, link kem_public)`.
  The `u32le` above is encoding.md's preimage, an allowed exception to C-0.2.

---

## C-5 Key generation from a seed

RFC 10073 §3.1.1 and draft-24 §3.1.1 explicitly allow deterministic generation from a seed
that is "cryptographically expanded to produce seeds for both components". Every composite key
pair in the protocol comes from one 32-byte **key seed**. That covers random keys, master-key
and share-link keys, and test vectors alike.

### C-5.1 P-384 scalar from an XOF (`p384_scalar(ctx, input)`)

```
R = XOF stream of BLAKE3.Hasher::new_derive_key(ctx).update(input).finalize_xof()
loop: b = next 48 bytes of R; c = int_be(b)
      if 1 <= c <= n-1: return c        // n = P-384 group order
```
Blocks are read one after another from one XOF stream. The probability that the first block
is rejected is < 2^-190. Implement it with `p384::SecretKey::from_bytes`, which rejects 0 and
values ≥ n, in a loop with no iteration cap. Termination is certain.

### C-5.2 KEM key pair from seed `s` (32 B)

```
mlkem_seed = KDF_64(s, KEM_KEYGEN_MLKEM, "")            // = d (32) || z (32)
(ek, dk)   = ML-KEM-768.KeyGen_internal(d, z)            // DecapsulationKey::from_seed(mlkem_seed)
x          = p384_scalar(KEM_KEYGEN_P384, s);  X = x·G
public     = 0x01 || ek || SEC1_uncompressed(X)
```

### C-5.3 Signing key pair from seed `s`

```
xi    = KDF(s, SIG_KEYGEN_MLDSA, "")                     // ξ
(pk, sk) = ML-DSA-65.KeyGen_internal(ξ)                  // SigningKey::from_seed(ξ)
y     = p384_scalar(SIG_KEYGEN_P384, s);  Y = y·G
public = 0x01 || pk || SEC1_uncompressed(Y)
```

### C-5.4 Seed sources

| Key pair | Seed |
| --- | --- |
| Device `DKem`, `DSig`; account keys `AKem`; space mount key; machine-account keys | 32 random bytes each, a fresh seed per key pair |
| Master signing key (spec 4.6) | `KDF(master_secret, MASTER_SIG_SEED, "")` (C-18.3) |
| Master KEM key | `KDF(master_secret, MASTER_KEM_SEED, "")` (C-18.3) |
| Share-link KEM / signing key (spec 7.6) | `KDF(link_secret, LINK_KEM_SEED / LINK_SIG_SEED, "")` (C-19) |

A seed MUST NOT be used for two key pairs, nor as both a KEM and a signing seed. The derivations
above guarantee this.

### C-5.5 Private-key representation

The private key of every composite key pair is its 32-byte seed. Wherever a private key is
stored or wrapped, the plaintext is that seed: `wrapped_private` in chain entries, the mount
private key (`EpochBody.mount_wrap`, C-12.3 `0x14`), the primary key in the master blob. The in-memory `KemKeyPair` /
`SigKeyPair` keep the expanded component keys too, for speed. Seed formats are not the
RFC/draft private-key encodings. Interoperable private-key export is not required (RFC 10073
§3.1.1).

---

## C-6 Hybrid KEM (composite ML-KEM-768 + ECDH P-384)

This is draft-ietf-lamps-pq-composite-kem-24 `id-MLKEM768-ECDH-P384-SHA3-256`, with the suite
byte envelope of C-4.

### C-6.1 Combiner (draft-24 §3.4)

```
ss = SHA3-256( mlkemSS (32) || tradSS (48) || tradCT (97) || tradPK (97) || "MLKEM768-P384" (13 ASCII) )
```
`tradSS` is ECDH Z (the x-coordinate, 48 B, big-endian). `tradCT` is the ephemeral public point.
`tradPK` is the recipient's P-384 point. Neither includes the suite byte.

### C-6.2 Encaps(pk) with randomness `(m, e)`, 32 B each

```
(mlkemCT, mlkemSS) = ML-KEM-768.Encaps_internal(ek, m)   // encapsulate_deterministic(m)
eph   = p384_scalar(KEM_ENCAPS_P384, e);  tradCT = SEC1_uncompressed(eph·G)
tradSS = x-coordinate(eph · X_recipient)
ss    = Combiner(...);   ct = 0x01 || mlkemCT || tradCT
```
In production `m` and `e` are fresh random bytes. The `test-vectors` feature exposes
`encapsulate_derand(m, e)`.

### C-6.3 Decaps(keypair, ct)

Parse `ct` (C-4.2). `mlkemSS = ML-KEM.Decaps(dk, mlkemCT)`, which rejects implicitly.
`tradSS = x(x_recipient · tradCT_point)`, and an invalid point is an error. Then compute
`ss = Combiner(...)` with `tradPK` = own P-384 public point. All errors map to
`CryptoError::InvalidCiphertext`. No partial secret leaks out. A wrong ciphertext usually
surfaces later as AEAD failure.

### C-6.4 Output

`KemSharedSecret` (32 B, zeroized). It is never used directly as a key except as KDF input
(C-12.1, C-17.2).

---

## C-7 Composite signature (ML-DSA-65 + ECDSA P-384, RFC 10073)

### C-7.1 Protocol message

For context `ctx` (a C-3 `S` row) and body bytes `B`, the signed message is
`M = ctx || B`. The RFC 10073 application context string is **empty** (`len(ctx_rfc) = 0`).
Domain separation comes from the `fsync … v1` prefix inside `M`.

### C-7.2 Sign (RFC 10073 §3.2)

```
M'       = "CompositeAlgorithmSignatures2025" || "COMPSIG-MLDSA65-ECDSA-P384-SHA512" || 0x00 || SHA-512(M)
mldsaSig = ML-DSA-65.Sign(sk, M', ctx = "COMPSIG-MLDSA65-ECDSA-P384-SHA512", rnd)    // C-7.4
ecSig    = ECDSA-P384-SHA384.Sign(y, M')    // RFC 6979 deterministic k, then normalize to low-S
sig      = 0x01 || mldsaSig (3309) || DER(ecSig)
```
`SHA-512(M)` is computed by streaming. Callers pass `B` as a list of parts.

### C-7.3 Verify (RFC 10073 §3.3, plus C-7.5)

Parse (C-4.2, C-7.5). Recompute `M'`. Require `ML-DSA-65.Verify(pk, M', mldsaSig,
ctx = Label)` and `ECDSA-P384-SHA384.Verify(Y, M', ecSig)`. Both must pass, otherwise
`BadSignature`.

### C-7.4 ML-DSA randomness

Signing is hedged, the FIPS 204 default. `rnd` = 32 random bytes. Implementation with
ml-dsa 0.1.3:
`expanded_key().sign_internal(&[&[0x00], &[33u8], LABEL, &M'], &rnd)`. This is exactly FIPS 204
Algorithm 2 (`M'' = 0 || len(ctx) || ctx || M'`). The probe asserted it is byte-equal to
`sign_deterministic(M', LABEL)` when `rnd = 0^32`. The `test-vectors` feature exposes
`sign_deterministic`, which sets `rnd = 0^32`. Signature test vectors use only that mode.
(Alternative if `sign_internal` disappears: `sign_randomized` with a `TryCryptoRng` adapter
over `getrandom`. The output distribution is the same.)

### C-7.5 Strict verification (profile of RFC 10073; S-3)

RFC 10073 composites are not SUF-CMA, because the ECDSA component is malleable. Here signatures
are hashed into IDs and chains (`account_id` hashes entry 0 including `sig`), so verifiers MUST
also reject:
- `ecdsa_der` that is not canonical DER. Rule: `Signature::from_der(b)?.to_der() == b`.
- high-S: `s > n/2`, i.e. `sig.normalize_s() != sig`.
- trailing bytes, wrong suite byte, `mldsaSig` that fails `sigDecode` (non-canonical hint).

Our signers always emit low-S. This profile rejects some valid RFC 10073 signatures; the RFC's
own `sWithContext` vector is high-S. The crate tests the RFC vectors through an internal
`verify_rfc10073(pk_raw, m, ctx_rfc, sig_raw)` without these extra checks.

---

## C-8 XChaCha20-Poly1305

- C-8.1 Key 32 B, nonce 24 B, tag 16 B appended (`ct = ciphertext || tag`). AD is given per use.
- C-8.2 Nonce rules. Exactly one of these holds for every key:
  1. **Random nonce**: 24 bytes from `getrandom` per encryption, for long-lived keys
     (`K_op`, `K_fk`, `K_meta`, history key, bridge key, `K_live_enc`, `K_ckpt`, `K_view`).
     192-bit random nonces make collisions negligible.
  2. **Derived nonce**: the key is single-use or content-derived, and the nonce comes from the
     same KDF output: KEM wrap (C-12.1), STREAM chunks (C-9, nonce prefix `h[0..19]`, key
     `CK` from `h`), sub-manifests (C-14.4, prefix `hs[0..19]`, key `SK` from `hs`).
  3. **Fixed nonce, single-plaintext key**: the root manifest (C-14.4): `RK` is derived from a
     fresh FK and seals exactly one body, prefix `0^19`.
- C-8.3 Open failures return `CryptoError::DecryptFailed` and no partial plaintext.

---

## C-9 STREAM (spec 4.1, 5.2)

### C-9.1 Parameters

`SEG = 65536` plaintext bytes per segment, `TAG = 16`. Inputs: key `K` (32 B), nonce prefix
`P` (19 B), associated data `AD` (same for every segment), plaintext `F` with `len(F) ≥ 1`.

### C-9.2 Construction

```
n = ceil(len(F) / SEG)                       // n >= 1; n <= 2^32 - 1
for i in 0..n:
    F_i   = F[i*SEG .. min((i+1)*SEG, len(F))]
    last  = 0x01 if i == n-1 else 0x00
    N_i   = P (19) || u32_be(i) (4) || last (1)          // 24 bytes
    C_i   = XChaCha20-Poly1305.Seal(K, N_i, AD, F_i)      // len(F_i) + 16
output = C_0 || C_1 || ... || C_{n-1}
len(output) = len(F) + 16*n
```
This is the RustCrypto `StreamBE32` layout: big-endian counter, then a flag byte `0x00`/`0x01`.
aead 0.6 has no `stream` module, so implement it directly (≈40 lines). An empty plaintext is
not allowed; chunk frames are ≥ 4 B.

### C-9.3 Decryption and ranged reads

The reader knows `len(F)`. For chunks, `len(F) = Padme(4 + data_len)` from the manifest. So it
knows `n` and the offset of every sealed segment: `i * (SEG + 16)` in the STREAM output. It
opens each requested segment with `last = (i == n-1)`. Readers MUST verify every tag they use
(spec 5.2). Truncation or reordering fails because the index and the last flag are part of the
nonce.

### C-9.4 Use in chunks

Spec 5.2 step 3: `ciphertext = version (0x01) || suite (0x01) || STREAM(CK, P = h[0..19],
AD = version || suite, frame)`. The 2-byte header is the AD of every segment, so a server
cannot flip the suite or version byte unnoticed by a segment reader (S-9). Check against API
`max_chunk_bytes = 4326434`: `2 + Padme(4 + 4 MiB) + 16 * 66 = 2 + 4325376 + 1056`. ✔

---

## C-10 Padmé (spec 5.2)

```
Padme(L):
  if L <= 2: return L                       // log2 undefined (L=0,1) or mask=0 (L=2)
  E = floor(log2 L)                         // = 63 - leading_zeros(L) for u64
  S = floor(log2 E) + 1                     // E >= 1 here
  mask = (1 << (E - S)) - 1                 // E - S >= 0 for all E >= 1
  return (L + mask) & !mask
```
Domain `u64`, with `L ≤ 2^62` (no overflow). Padme is idempotent and monotonic. Known answers
(from the probe): 0→0, 1→1, 2→2, 3→3, 4→4, 5→5, 7→7, 8→8, 9→10, 16→16, 17→18, 100→104,
1000→1024, 4100→4352, 65540→67584, 262148→270336, 1048580→1081344, 4194308→4325376.

---

## C-11 Padding to 256 B (spec 6.2 ops, 2.2 live ops)

**Withdrawn.** Crypto defines no padding for ops or live messages and has no `pad256`. The
former ISO 7816-4 scheme (`0x80 0x00*`) is not used. The only rule is encoding.md E-9.4: the
payload is two self-delimiting CBOR items followed by zero bytes, `u + p + 16 = 256m` with the
smallest `m ≥ 1` for writers, any `m` accepted by readers, trailing bytes checked to be `0x00`.
proto's `pad_payload` builds the padded plaintext and proto strips it after opening. Live
messages use the same zero-padding rule (encoding.md E-12.1). Crypto seals and opens the bytes
it is given (C-15, C-16). `CryptoError::BadPadding` is kept for proto's use only.

---

## C-12 Key wraps (spec 4.1 "Key wrap to a KEM key", 4.3, 4.4)

Every wrapped secret in suite 1 is exactly 32 bytes: SEK, bridge key, key seeds, STK, DK, FK,
invite MAC key. C-12.1/C-12.2 and C-12.3 are the only wrap constructions in the protocol. Other
files name the variant (`KemWrapAd::<Variant>{…}`, `SymWrapAd::<Variant>{…}`) and never build
wrap AD or `info` bytes themselves; there is no generic `SecretBox`.

### C-12.1 KEM wrap

```
kem_wrap(recipient_pk, secret32, ad):
  (kct, ss) = Encaps(recipient_pk)                        // C-6
  okm = KDF_56(ss, KEM_WRAP_KEY, "");  Kw = okm[0..32];  Nw = okm[32..56]
  out = kct (1186) || XChaCha20-Poly1305.Seal(Kw, Nw, AD = KemWrapAd(ad, recipient_pk), secret32)
kem_unwrap(keypair, wrap, ad): parse kct = wrap[0..1186]; ss = Decaps; derive; Open with the same AD.
```
`Kw` is used once (fresh `ss`), so the derived nonce is safe.

### C-12.2 KEM wrap associated data

```
KemWrapAd = KEM_WRAP_AD || u8 suite (0x01) || u8 purpose || recipient_fp (32, = kem_fingerprint(recipient_pk)) || fields
```

All integers are big-endian (C-0.2). `member` is the 32-byte member ID of encoding.md E-4
(`account_id` for persons and machines). `key_id` is the stable account key ID (C-4.3) and
`key_gen` / `generation` its generation. The `kem_wrap` API takes the typed enum; callers never
build these bytes.

| purpose | Variant | Wrapped secret | `fields` | Used in (encoding.md) | Spec |
| --- | --- | --- | --- | --- | --- |
| `0x01` | `EpochKeyToMember` | `SEK_e` | `space_id(16) ‖ u32_be(e) ‖ member(32) ‖ key_id(32) ‖ u32_be(key_gen)` | `EpochBody.wraps`, `KeyWrap` type `sek` | 7.3 epoch, 7.4 with history |
| `0x02` | `EpochKeyToLink` | `SEK_e` | `space_id ‖ u32_be(e) ‖ link_id(32)` | `EpochBody.wraps` / `KeyWrap` of a link member | 7.6 |
| `0x03` | `EpochKeyToParentMount` | `SEK_e` | `space_id ‖ u32_be(e) ‖ parent_space_id(16) ‖ mount_key_id(32)` | `ParentWrap.wrapped` | 7.5 |
| `0x04` | `BridgeKeyToMember` | bridge key of break epoch `e` | as `0x01` | `HistoryBridge.wraps`, `KeyWrap` type `bridge` | 4.4 |
| `0x05` | `BridgeKeyToLink` | bridge key | as `0x02` | `HistoryBridge.wraps` of a link | 4.4, 7.6 |
| `0x06` | `BridgeKeyToParentMount` | bridge key of break epoch `e` | as `0x03`; `mount_key_id` is the parent's mount key current before the break (C-13.4) | `HistoryBridge.parent_wrap.wrapped` | 4.4, 7.5 |
| `0x07` | `AccountKeyToDevice` | account-key seed | `account_id(32) ‖ key_id(32) ‖ u32_be(generation) ‖ device_id(16)` | `KeyGrant`, `HolderGrant`, `GrantKeyBody` | 4.2 `grants`, `wrapped_private` |
| `0x08` | `AccountKeyToPrimary` | account-key seed (recoverable key) | `account_id ‖ key_id ‖ u32_be(generation) ‖ u32_be(primary_generation)` | `wrapped_to_primary`, `RecoveryWrap.wrapped` | 4.2 `wrapped_to_primary` |
| `0x09` | `InviteMacKeyToAdmin` | `K_inv` | `space_id ‖ invite_id(16) ‖ member(32) ‖ key_id(32) ‖ u32_be(key_gen)` | `InviteCreate.secret` (C-20) | 7.4 Trust |
| `0x0A` | `AccountKeyToMaster` | primary account-key seed | `account_id ‖ key_id ‖ u32_be(generation)` | master blob (C-18.4) | 4.6 |
| `0x0B` | `ReferenceRecovery` | descriptor key | `binding(32)` | owner recovery | shared references |
| `0x0C` | `ReferenceGenerationRecovery` | distribution key | `binding(32)` | owner recovery | shared references |
| `0x0D` | `ReferenceCurrent` | current descriptor key | `binding(32)` | approved audience | shared references |
| `0x0E` | `ReferenceGeneration` | distribution key | `binding(32)` | approved audience | shared references |
| `0x0F` | `ServerShareToDevice` | native import audience key | `space_id(16) ‖ key_id(32) ‖ account_id(32) ‖ device_id(16)` | enrolled device | native imports |

`epoch`, `generation`, `key_gen` and `primary_generation` are `u32`. `generation` is the
generation of the wrapped key; `primary_generation` is the generation of the primary key the
wrap is made to. The recipient's exact public key is bound through `recipient_fp`, and the
recipient's identity through `member`/`link_id`/`mount_key_id`/`device_id`. Space, epoch and
recipient are bound as spec 4.1 requires. Purpose `0x09` was `InviteMacKeyToInviter` in an
earlier draft; it is redefined here before any release.

### C-12.3 Symmetric wrap

```
sym_wrap(K, secret32, ad):  N = random 24;  out = 0x01 || N || XChaCha20-Poly1305.Seal(K, N, AD, secret32)   // 73 B
SymWrapAd = SYM_WRAP_AD || u8 suite (0x01) || u8 purpose || fields
```

Every symmetric wrap of a 32-byte secret in the protocol is this 73-byte `SymWrap`, suite byte
first (encoding.md `bstr .size 73`).

| purpose | Variant | Key `K` | Wrapped | `fields` | Used in (encoding.md) | Spec |
| --- | --- | --- | --- | --- | --- | --- |
| `0x11` | `FileKey` | `K_fk(node)` of epoch `e` | FK | `space_id ‖ u32_be(e) ‖ version_id(32)` | `FkWrap` in version, rewrap and snapshot ops; for a `SnapshotBody`, `version_id := manifest_id` | 4.3, 8.1, `rewrap` |
| `0x12` | `MetaStk` | `K_meta` of epoch `e` | STK | `space_id ‖ u32_be(e)` | `EpochBody.stk_wrap` | 4.3 |
| `0x13` | `MetaDk` | `K_meta` | DK | `space_id ‖ u32_be(e)` | `EpochBody.dk_wrap` | 4.3 |
| `0x14` | `MetaMountSeed` | `K_meta` | mount key seed (C-5.5) | `space_id ‖ u32_be(e)` | `EpochBody.mount_wrap` | 4.3, 7.5 |
| `0x15` | `History` | `K_hist(SEK_e)` | `SEK_{e-1}` | `space_id ‖ u32_be(e)` | `HistoryWrap.box` | 4.4 |
| `0x16` | `Bridge` | bridge key `B_e` (random, used only here) | `SEK_{e-1}` | `space_id ‖ u32_be(e)` | `HistoryBridge.box` | 4.4 |
| `0x17` | `ReferenceAudience` | epoch key | audience seed | `binding(32)` | reference audience | shared references |
| `0x18` | `ReferenceRevision` | distribution key | descriptor key | `binding(32)` | object revision | shared references |

`EpochBody` carries `stk_wrap`, `dk_wrap` and `mount_wrap` (73 B each) instead of a CBOR
secrets box. The mount wrap holds the 32-byte seed of the mount key pair current after the
entry (C-5.5).

---

## C-13 Space key schedule (spec 4.3, 4.4)

### C-13.1 From `SEK_e` (32 random bytes per epoch)

The [application journal](../../../crates/fsync-client/src/streams.rs)
uses one additional keyed index in the PoC. Let `g` be the epoch of the most
recent grant without history at the event, or zero before the first such
grant. Compute `MAC(SEK_g, "fsync event index v1", space_id ‖ u32_be(g) ‖ u32_be(version) ‖ utf8(name))`.
This fixes the index across ordinary key rotations. A history boundary starts
a new index. Journal entries retain the original encrypted operation
envelopes. The index identifies a stream within a sharing period and exposes
grouping and positions to a reader of that checkpoint.

| Key | Definition | Use |
| --- | --- | --- |
| `K_op` | `KDF(SEK_e, OP_KEY, "")` | AEAD key for op `ct` (C-15) |
| `K_fk(node)` | `KDF(SEK_e, FILE_KEY_WRAP, node_id(16))` | sym-wrap FK (C-12.3 `0x11`) |
| `K_live` | `KDF(SEK_e, LIVE_KEY, "")` | **root only**. Derives `K_live_enc` and per-device MAC keys (C-16, S-7) |
| `K_view(name, version)` | `KDF(SEK_e, VIEW_KEY, u32_be(version) ‖ utf8(name))` | deduplication key for [published view pages](../views.md) |
| `K_meta` | `KDF(SEK_e, META_KEY, "")` | sym-wrap STK, DK and mount seed in the epoch entry |
| `K_hist` | `KDF(SEK_e, HISTORY_KEY, "")` | history wrap of `SEK_{e-1}` |
| `K_ckpt_e` | `KDF(SEK_e, CHECKPOINT_KEY, "")` | AEAD key of the `CheckpointRoot` object (prolly-tree.md PT-2.3, PT-8.2; random nonce) |
| bridge key `B_e` | 32 random bytes | wraps `SEK_{e-1}` in a history-break epoch. KEM-wrapped to pre-break members and links (`HistoryBridge.wraps`) and to the parent's pre-break mount key (`HistoryBridge.parent_wrap`, C-13.4) |

`SEK_e` itself is never used as an AEAD or MAC key.

### C-13.2 From STK (space tag key, 32 random bytes, fixed for the space)

- `node_tag(node_id) = MAC(STK, NODE_TAG, node_id(16))` (32 B). Space-wide ops use 32 zero bytes
  (spec 6.2). This is also the chunk `locality` hint.
- `view_name_tag(name, version) = MAC(STK, VIEW_NAME_TAG, u32_be(version) ‖ utf8(name))`.
- `K_state = tree_state_key() = KDF(STK, TREE_STATE_KEY, "")`,
  `K_bound = tree_boundary_key() = KDF(STK, TREE_BOUNDARY_KEY, "")`.
  These come from STK, not DK, so the tree's shape and state hash survive a DK rotation.
  prolly-tree.md owns their use: page hash `MAC(K_state, PROLLY_PAGE, PageBody)` (PT-3.6),
  boundary PRF `MAC(K_bound, PROLLY_BOUNDARY, u8(level) ‖ key)` (PT-3.3).
- `tree_locality() = MAC(STK, TREE_LOCALITY, "")` (32 B), the upload locality hint of pages and
  `CheckpointRoot` objects (prolly-tree.md PT-4.4).
- prolly-tree.md's `tree_keys(STK)` calls only these `SpaceTagKey` methods.

### C-13.3 From DK (dedup key, 32 random bytes; new in any epoch that removes a member or link)

- `h(data) = MAC(DK, CHUNK_MAC, data)` and `CK = KDF(DK, CHUNK_KEY, h)` (spec 5.2 literally).
- Chunker keys (spec 5.1), the only definition (chunker.md C-3 uses it):
  ```
  TK_a  = KDF_72(DK, CHUNKER_HASH_A, "")     // hash::kdf_xof, 72 B
  TK_b  = KDF_72(DK, CHUNKER_HASH_B, "")     // hash::kdf_xof, 72 B
  K_aes = KDF(DK, CHUNKER_AES, "")           // 32 B, AES-256
  ```
  `n = 72` for both Toeplitz rows. chunker.md C-3.2 owns how the 72 bytes become the 575-bit
  Toeplitz key (bit/word layout). There is no intermediate seed and no expand step.

### C-13.4 History breaks and mounted descendants (spec 4.4, 7.5; added)

A grant without history must not let the new member read the history of the space's mounted
descendants. A mount seed opens every `ParentWrap` made to it, so the following MUST hold.

1. **New mount pair at every break.** An epoch entry that follows a `MemberAdd` without
   history carries a fresh mount key pair: non-null `mount_public` and a new seed in
   `mount_wrap`, as a removal epoch does. Rule (encoding.md E-6.4, E-2.9 item 5, checked by
   `KeyringState::apply` on every space; server.md K4/K7): every epoch entry whose `history`
   is a `HistoryBridge`, and every epoch entry that ends a removal run, has a non-null
   `mount_public`.
   Carrying the old seed forward under the new `K_meta` would hand the new member the old
   mount seed, and with it every older `ParentWrap` of every descendant. The same applies to
   the break epoch of each descendant in step 2, so that its own descendants are covered
   recursively.
2. **Descendants break too.** In the same `KeyringAppend`, every mounted descendant `D` gets
   its inherited `MemberAdd` immediately followed by a history-break epoch `d+1` of `D`:
   fresh `SEK_{d+1}`, STK and DK carried forward (re-wrapped under the new `K_meta`, C-12.3
   `0x12`/`0x13`), fresh mount pair (step 1), `parent_wrap` = `SEK_{d+1}` to the parent's
   **new** mount key (`EpochKeyToParentMount`, `0x03`), and a `HistoryBridge` whose `box` is
   `SEK_d` under a fresh bridge key `B_{d+1}` (`SymWrapAd::Bridge`, `0x16`).
3. **Bridge to the parent mount.** `HistoryBridge.parent_wrap: ParentWrap / null`
   (encoding.md E-6.3) holds
   `kem_wrap(prev_mount_pk, B_{d+1}, KemWrapAd::BridgeKeyToParentMount{space_id: D, epoch: d+1,
   parent_space_id, mount_key_id: ids::mount_key_id(prev_mount_pk)})`, where `prev_mount_pk`
   is the parent's mount public key current immediately before the parent's break epoch
   (that is, before this `KeyringAppend`; if the parent does not break in this append, its
   current mount key). It is non-null iff the genesis `parent` is non-null. `HistoryBridge.wraps`
   still covers the direct pre-break members (E-6.4).
4. **Recovery by pre-break inherited members.** They hold the parent's pre-break epoch keys,
   hence the old mount seed (`mount_wrap`, `0x14`), so they unwrap `B_{d+1}` with
   `BridgeKeyToParentMount` and then `SEK_d = sym_unwrap(B_{d+1}, box, Bridge{D, d+1})`,
   and walk older epochs of `D` as usual (client.md C-8.4 step 3). The new member holds only
   the parent's new mount seed, which opens `D`'s epochs from `d+1` on and nothing earlier.

---

## C-14 Chunk and manifest crypto (spec 5.2, 5.3)

- C-14.1 `h = MAC(DK, CHUNK_MAC, data)` and `CK = KDF(DK, CHUNK_KEY, h)`. `data` is the chunk's
  plaintext bytes before framing.
- C-14.2 STREAM nonce prefix `P = h[0..19]`. Key `CK`. AD = 2-byte header (C-9.4).
- C-14.3 `chunk_id = H(CHUNK_ID, ciphertext)`, over the full ciphertext including the 2-byte
  header. The server recomputes it on upload.
- C-14.4 Manifest keys ("encrypted under a key derived from FK, using STREAM"). chunker.md
  C-12.1/C-12.2 is normative; crypto provides exactly these two functions:
  ```
  manifest_root_key(FK)          = (RK = KDF(FK, MANIFEST_KEY, ""), prefix = 0^19)
  manifest_sub_key(FK, sub_body) = (SK = KDF(FK, MANIFEST_SUB_KEY, hs), prefix = hs[0..19])
                                   where hs = MAC(FK, MANIFEST_SUB_MAC, sub_body)
  ```
  The root key seals exactly one body (FK is fresh per root manifest, chunker.md C-12.1), so the
  fixed zero prefix is safe. Sub-manifests are synthetic-IV style: equal bodies give equal
  bytes, different bodies give different keys. The root carries each `SK` and prefix, so readers
  need only FK. Framing and padding are those of data chunks (chunker.md C-8).
  `manifest_id = chunk_id` of the root container.
- C-14.5 FK is 32 random bytes per object version (spec 4.3) and encrypts exactly one manifest
  tree. A key/nonce pair never covers two different plaintexts.

---

## C-15 Op encryption (spec 6.2)

`ct = XChaCha20-Poly1305.Seal(K_op(epoch), nonce = OpEnvelope.nonce (24 random), AD, padded)`,
where `padded` is the plaintext exactly as proto's `pad_payload` returns it (encoding.md E-9.4,
zero padding; C-11). Crypto does not pad or unpad.
`AD = OP_AD || space_id || cbor(envelope \ {ct})` exactly as encoding.md E-7 (nonce
included), built only by `OpEnvelope::ad` (D-2). Crypto only takes `ad: &[u8]`. Callers seal and open
ops only through proto's `op::seal_op(k_op, space_id, envelope_fields, header, body) ->
OpEnvelope` and `op::open_op(k_op, space_id, env) -> (PayloadHeader, PayloadBody)`
(encoding.md E-16), which wrap `OpEnvelope::ad`, `pad_payload` and `aead::seal`/`aead::open`.

---

## C-16 Live messages (spec 6.6, API Realtime `Live`)

```
K_live_enc        = KDF(K_live, LIVE_ENC_KEY, "")
K_live_mac(dev)   = KDF(K_live, LIVE_MAC_KEY, device_id(16))
hdr               = space_id(16) || u32_be(epoch) || device_id(16) || u64_be(counter)
nonce             = 24 random bytes
ct  (Live.ct)     = nonce || XChaCha20-Poly1305.Seal(K_live_enc, nonce, LIVE_AD || hdr, padded)
mac (Live.mac)    = MAC(K_live_mac(device_id), LIVE_MAC, hdr || u64_be(seq) || head(32) || ct)
```
- `padded` is `cbor(LivePlain)` followed by zero bytes, padded by proto with the encoding.md
  E-9.4 rule (as E-12.1 states); crypto neither pads nor unpads (C-11).
- `epoch` is the newest epoch the sender holds. encoding.md E-12 adds `epoch` to `Live`
  (its E-17 issue 6), so receivers use it directly; the epoch trial of S-8 is not needed.
- encoding.md E-12.1 states the same bytes.
- `counter` is per `(space_id, device_id)` (not per connection) and starts at 1
  (encoding.md E-12.1). Receivers verify `mac` (constant time) before decrypting, and drop a
  message whose `counter` is not greater than the last one seen for that
  `(space_id, device_id)` pair.
- Spec 6.6 limit: any member can compute any device's live MAC key. The MAC proves only
  membership.

---

## C-17 Sessions (spec 14.2, 12.1; API Sessions, Conventions, Realtime)

### C-17.1 Session signature (`SessionProveRequest.sig`)

```
B = u16_be(len(api)) || utf8(api) || account_id(32) || device_id(16) || kem_ciphertext (1186)
    || client_nonce(32) || server_nonce(32)
sig = Sign(DSig, SESSION_SIG, B)          // C-7
```
`api` is the discovery document's `api` string, byte for byte, as the client fetched it. The
server uses its own configured `api` value. `kem_ciphertext` is the full `KemCiphertext` from
`POST /v1/sessions`, including the suite byte.

### C-17.2 Session key

```
(ss) = Decaps(DKem, kem_ciphertext)
K_sess = KDF(ss, SESSION_KEY, account_id(32) || device_id(16) || client_nonce(32) || server_nonce(32))
```
The server keeps `K_sess` for the token's lifetime and never logs it.

### C-17.3 Request MAC (`FSync-MAC` header)

```
body_hash = BLAKE3.hash(body)              // plain BLAKE3, no context (S-11); empty body -> BLAKE3("")
m = u16_be(len(method)) || method || u32_be(len(target)) || target || body_hash(32) || u64_be(timestamp)
FSync-MAC = base64url_nopad( MAC(K_sess, REQUEST_MAC, m) )
```
- `method`: the request method token exactly as sent (e.g. `GET`, `PUT`).
- `target`: the HTTP request-target in origin-form exactly as sent on the wire: absolute path
  plus, if present, `?` and the query, with no normalization or decoding. It includes any path
  prefix of the `api` base URL. For HTTP/2 and HTTP/3 it is `:path`.
- `timestamp`: the integer value of `FSync-Timestamp` (decimal unix seconds, no sign, no
  leading zeros). The server rejects `|now - timestamp| > 60`.
- Verification is constant-time. If the body is streamed, the server MUST finish hashing and
  verify the MAC before any side effect commits (D-4).

### C-17.4 Realtime PROVE (`Prove.mac`)

`mac = MAC(K_sess, CONNECT_MAC, client_nonce(32) || server_nonce(32))`. No TLS exporter in
version 1 (S-4).

---

## C-18 Master key (spec 4.6)

### C-18.1 Format FSMK1

- Secret `M`: 32 random bytes. Checksum `c = H(MASTER_CHECKSUM, M)[0..5]`.
- Payload `p = M || c` (37 B = 296 bits). Then append **4 zero bits** at the end: 300 bits.
  Read MSB-first in 5-bit groups to get 60 symbols.
- Crockford alphabet, by value 0–31: `0123456789ABCDEFGHJKMNPQRSTVWXYZ`.
- Display: `FSMK1-` followed by 15 groups of 4 symbols joined by `-`, upper case. 80 characters.

### C-18.2 Parsing

1. Remove every ASCII whitespace character and `-`. Uppercase ASCII.
2. If the length is 65 and the input starts with `FSMK1`, drop the prefix. If the length is 60,
   take it as the payload. Anything else is `BadMasterKeyFormat`.
3. Map payload symbols: `O`→`0`; `I` and `L`→`1`. Any `U` or symbol outside the alphabet is
   `BadMasterKeyFormat`.
4. Decode the 300 bits. The last 4 bits MUST be zero (`BadMasterKeyFormat`).
5. Recompute the checksum and compare in constant time (`BadMasterKeyChecksum`).

Known answer: `M = 00 01 02 … 1f` gives checksum `c433b50e8c` and
`FSMK1-000G-40R4-0M30-E209-185G-R38E-1W81-24GK-2GAH-C5RR-34D1-P70X-3RFW-8CXN-1T60`.
`M = 00…00` gives `FSMK1-0000-0000-0000-0000-0000-0000-0000-0000-0000-0000-0000-0000-0003-JFP9-QYM0`.

### C-18.3 What it derives

- `master_sig_seed = KDF(M, MASTER_SIG_SEED, "")`, then `SigKeyPair::from_seed` (C-5.3). Its
  public key is `master_public` in chain entries `create` and `master-key`. It signs chain entries
  with `signer = "master"` under `CHAIN_SIG`.
- `master_kem_seed = KDF(M, MASTER_KEM_SEED, "")`, then `KemKeyPair::from_seed` (C-5.2). Its
  public key is `master_kem_public` in encoding.md `CreateBody` and `MasterKeyBody`
  (`bstr / null`, null only for machine accounts, like `master_public`). The master blob is a
  KEM wrap to it (C-18.4), so **re-wrapping needs only the public key**: any device that holds
  the primary key can write a new blob without the master key.
- There is no symmetric master wrap key (the former `K_master_wrap` is withdrawn).

### C-18.4 Master blob (`AccountCreateRequest.master_blob`, `MasterBlob.blob`, `MasterBlobPut.blob`)

```
offset  0: u8 format = 0x01
        1: u8 suite  = 0x01
        2: account_id (32)
       34: key_id (32)                  // stable account key ID of the primary key (C-4.3, encoding.md E-4)
       66: u32_be generation            // generation of the wrapped primary key
       70: kem_wrap(master_kem_public, primary_seed (32),
                    KemWrapAd::AccountKeyToMaster{account_id, key_id, generation})   // 1234 B
total 1304 bytes
```

- The header fields are in clear, so a recovering device with only an ID token can open the blob
  (S-12). They are authenticated because the wrap's AD repeats them (C-12.2 `0x0A`); a header
  that does not match the AD fails as `DecryptFailed`.
- **Writing.** A device writes a new blob (`PUT /v1/me/master-blob`) after every primary
  `rotate-key` entry it appends, and after every `master-key` entry. Any device holding the
  primary key at its current generation can do it, using the chain's current
  `master_kem_public`. The master key is never needed to write a blob, so revoking a device
  does not force a new master key (spec 4.6 leaves replacing the master key to the person).
- **Opening (recovery).** The device derives both master key pairs from `M`, unwraps with the AD
  built from the header, then, after verifying the account chain, MUST check: `account_id`
  matches; the chain's current `master_public` and `master_kem_public` equal the derived ones;
  `key_id` is the primary key; `generation` is its current generation; and
  `KemKeyPair::from_seed(seed).public_key()` equals the chain's public key for
  `(key_id, generation)`. Any failure: the blob is stale or forged and is not used.

---

## C-19 Share links (spec 7.6, 14.2; API Conventions "Link")

- Link secret `L`: 32 random bytes in the URL fragment, encoded base64url without padding.
- `link_kem = KemKeyPair::from_seed(KDF(L, LINK_KEM_SEED, ""))`: the link member's KEM key.
  Wraps use purposes `0x02` and `0x05`.
- `link_sig = SigKeyPair::from_seed(KDF(L, LINK_SIG_SEED, ""))`, write links only.
- `bearer = KDF(L, LINK_BEARER, "")` (32 B). Header: `Authorization: FSync-Link <base64url_nopad(bearer)>`.
- `bearer_hash = H(LINK_BEARER_HASH, bearer)` (32 B). This is the value stored in the link's
  `member` keyring entry. The server hashes the presented bearer and looks it up. Knowing the bearer
  or its hash reveals nothing about `L`, so it does not reveal the KEM key either.

---

## C-20 Invitation secret (spec 7.4 "Trust"; API `Acceptance.mac`)

- The inviter's client creates `I` (32 random bytes) and puts it in the link fragment:
  `https://<instance>/invite/<invite_id hex>#<base64url_nopad(I)>`.
- `K_inv = KDF(I, INVITE_MAC_KEY, "")`.
- `InviteCreate.secret: [+ MemberWrap] / null` (encoding.md E-6.3). Non-null for self-delivered
  links. It holds KEM wraps of **`K_inv`** (never `I`) to the account key of **every person
  admin and the owner, direct or inherited**, in the membership state at the moment the invite
  entry is signed. One `MemberWrap` per such member, sorted by `member`, unique; `key_id` /
  `key_gen` are the member's record (as updated by `account-key` entries). Each wrap is
  `kem_wrap(account_key_pk(key_id, key_gen), K_inv,
  InviteMacKeyToAdmin{space_id, invite_id, member, key_id, key_gen})`. The recipient set is a
  writer rule, not a validity rule (encoding.md E-6.4): verifiers do not reject an entry whose
  set differs, and an admin left out simply cannot complete the invite. There is no
  `K_invite`, no `InviteSecret` box and no secret readable by plain members (S-10).
- `Acceptance.mac = MAC(K_inv, INVITE_ACCEPT_MAC, cbor(acceptance \ {mac, sig}))`. The input
  bytes are exactly what proto's `Acceptance::mac_input()` returns (encoding.md E-11.2);
  `invite::acceptance_mac` takes them as `&[u8]`.
- `Acceptance.sig = Sign(DSig, ACCEPTANCE_SIG, cbor(acceptance \ {sig}))`, with
  `ACCEPTANCE_SIG = "fsync invite acceptance v1"`. The signed part includes `mac` when
  present (encoding.md E-3.2, E-11.2).
- Completion rule (client.md C-13.2/C-13.4 MUST): if `InviteCreate.secret` is non-null, an admin
  device completes the invitation only if it can unwrap `K_inv` from the wrap addressed to its
  own account and the `mac` verifies in constant time. It MUST NOT complete it otherwise; an
  absent `mac` counts as a failure. A device that cannot unwrap (for example an admin added
  after the invite was signed) leaves the invite to other admins or cancels it. Invites with
  `secret = null` (instance-sent) follow the safety-number path (C-22).
- Every admin listed in `secret` knows `K_inv`. Admins can already add members, so this gives
  them nothing new while they are admins. A listed admin who is later removed or demoted still
  knows `K_inv`; with the server it could forge an acceptance that a remaining admin would
  complete. So when a listed admin is removed or demoted, the remaining admin devices SHOULD
  cancel and reissue pending secret-bearing invites (D-5).

---

## C-21 Identifier and chain hashes (preimage encodings deferred)

Crypto provides the hash functions. **encoding.md owns the exact preimage bytes**. Each row has
an `ids::` function that takes already-encoded bytes.

| Value | Formula | Preimage owner |
| --- | --- | --- |
| `account_id` (32) | `H(ACCOUNT_ID, entry0)`. `entry0` = complete encoded ChainEntry 0 incl. `sig` | encoding.md |
| `space_id` (16) | `H(SPACE_ID, genesis)[0..16]`. `genesis` = complete encoded genesis KeyringEntry | encoding.md |
| chain `prev` / head / `ChainAppendResponse.hash` | `H(CHAIN_ENTRY, cbor(entry))`, complete entry incl. `sig` | encoding.md E-3.3 |
| keyring `prev` / `keyring_hash` | `H(KEYRING_ENTRY, cbor(entry))`, complete entry incl. `sig` | encoding.md E-3.3 |
| `batch_id` | `H(BATCH_ID, cbor(batch))`, complete Batch incl. `ops` and `sig` | encoding.md E-10.3 (S-6) |
| log head | `head_seq = H(LOG_HEAD, head_{seq-1} (32) ‖ batch_id (32))`, `HEAD_0 = 0^32`, first batch `seq = 1` | encoding.md E-10.4; computed only through proto's `log::next_head` |
| batch `root` | Merkle over ops with `MERKLE_LEAF` / `MERKLE_NODE`; `MERKLE_EMPTY` for an empty list | encoding.md E-10.2 |
| `device_id`, account `key_id`, `mount_key_id`, `link_id` | C-4.3 | encoding.md E-4 (proto `ids::`) |
| `TOMBSTONE_MARKER`, `MOVED_MARKER` | `H(TOMBSTONE)`, `H(MOVED)` | encoding.md E-8.2 |
| `chunk_id` / `manifest_id` | `H(CHUNK_ID, ciphertext)` | crypto (C-14.3) |
| `edges_hash` | `H(EDGES, edge list)`. Recommended edge list: concatenated 32-B chunk IDs in manifest order | chunker.md |
| `version_id` | `H(VERSION_ID, node_tag ‖ manifest_id-or-marker ‖ parents)` | encoding.md |
| `node_tag` | `MAC(STK, NODE_TAG, node_id)` | crypto (C-13.2) |
| `kem_fingerprint`, `sig_fingerprint` | C-4.3 | crypto |
| `bearer_hash` | C-19 | crypto |
| doc state hash | `H(DOC_STATE, canonical visible content and owner-bound vector)` | prolly-tree.md PT-5.7 |
| manifest grant signature | `Sign(metering key, MANIFEST_GRANT_SIG, grant bytes)` | encoding.md (API "Status": undefined) |
| `ViewDef.code_hash` | `H(VIEW_CODE, source)` | client |

Five additional PoC domains are part of the [context registry](../../../crates/fsync-crypto/src/ctx.rs).
The client uses them for document copies, metadata, retained events and local pin selection.

- [Document history](../../../crates/fsync-client/src/document/history.rs)
  uses `H("fsync document history break v1", space_id ‖ node_id ‖ u32_be(epoch))`.
  The first eight bytes in big-endian order seed deterministic peer selection.
- [Metadata](../../../crates/fsync-client/src/metadata/mod.rs) uses
  `H("fsync metadata schema name v1", utf8(name))` in the marker key.
  The definition hash is `H("fsync metadata schema fields v1", fields)`,
  where `fields` is the canonical CBOR array of name-sorted tuples of field
  name, required flag, list depth and type tag.
- [Retained events](../../../crates/fsync-client/src/streams.rs) index a stream with
  `MAC(SEK, "fsync event index v1", space_id ‖ u32_be(epoch) ‖ u32_be(version) ‖ utf8(name))`.
- [Offline pins](../../../crates/fsync-client/src/pins/applications.rs) use the local key
  `space_id ‖ H("fsync local stream selection v1", u32_be(version) ‖ utf8(name))`.

Signature inputs (`BATCH_SIG`, `KEYRING_SIG`, `CHAIN_SIG`, `ACCEPTANCE_SIG`): `M = ctx || B`,
with `B = cbor(S \ {sig})` (encoding.md E-3.2). For `Batch`, every field except `ops` and `sig`;
for `Acceptance`, every field except `sig` (so `mac` is signed).

---

## C-22 Safety numbers (spec 4.2, 7.4)

`fp(account_id) = H(SAFETY_NUMBER, account_id)`. Digits per account: for `i` in `0..6`,
`int_be(fp[5i .. 5i+5]) mod 100000`, zero-padded to 5 digits, giving 30 digits. A pair's safety
number is the lexicographically smaller `account_id`'s 30 digits, then the other's: 60 digits,
shown as 12 groups of 5. Both sides compute the same string. The only entry point is
`ids::safety_number(a, b)` (C-26); there is no crate-root `safety_number`.

---

## C-23 Randomness

- Use only `getrandom::fill`. The wasm32 target enables `getrandom/wasm_js` in the workspace.
  No `rand` and no thread RNG. Failure gives `CryptoError::Rng`.
- Random values: key seeds, SEK, STK, DK, FK, bridge keys, link/invite/master secrets, AEAD
  random nonces, KEM `m`/`e`, ML-DSA `rnd`, session nonces (`client_nonce`; the server uses its
  own RNG for `server_nonce`). IDs such as `node_id` and `invite_id` are random too, but other
  crates draw them with `rng::fill`. `device_id` is derived, not random (C-4.3).

---

## C-24 Zeroization and side channels

- Secret newtypes: `KeySeed`, `SpaceEpochKey`, `SpaceTagKey`, `DedupKey`, `FileKey`, `ChunkKey`,
  `BridgeKey`, `AeadKey`, `MacKey`, `LiveRoot`, `SessionKey`, `KemSharedSecret`, `MasterKey`,
  `LinkSecret`, `InviteSecret`, `BearerToken`. Each wraps `zeroize::Zeroizing<[u8; 32]>`, derives
  `ZeroizeOnDrop`, has a redacted `Debug` (`"<redacted>"`), and has no `Display`, `Copy`,
  `PartialEq` or `serde`. Equality is `ct_eq`. Bytes are exposed only through `expose_secret(&self) -> &[u8; 32]`.
- `KemKeyPair` and `SigKeyPair` hold component keys whose crates zeroize on drop. That needs
  `ml-kem/zeroize` and `ml-dsa/zeroize`; `p384::SecretKey` always zeroizes. Their seeds are
  `KeySeed`.
- Unwrapped secrets come back as the typed newtype. The FSMK1 display string is
  `Zeroizing<String>`. Intermediate buffers that hold secrets (KDF output, `okm`, decrypted wraps)
  are `Zeroizing`. Decrypted content, such as op payloads and chunk data, is returned as plain
  `Vec<u8>`. Content is not key material, and zeroizing it is the caller's choice.
- Constant-time: MAC/tag/checksum compares (C-2.7), AEAD (crate), ML-KEM decaps (crate,
  implicit rejection), scalar operations (crate). Our code never branches on secret bytes. The
  only exception is the C-5.1 rejection loop, which runs once except with probability < 2^-190.
- No secret ever goes into an error value, log, or panic message.

---

## C-25 Errors

```rust
#[derive(Debug, thiserror::Error, PartialEq, Eq, Clone, Copy)]
pub enum CryptoError {
    #[error("unsupported suite {0}")]                 UnsupportedSuite(u8),
    #[error("bad length for {what}: {got}")]         BadLength { what: &'static str, got: usize },
    #[error("invalid public key")]                    InvalidPublicKey,
    #[error("invalid ciphertext")]                    InvalidCiphertext,
    #[error("malformed signature")]                   MalformedSignature,
    #[error("signature verification failed")]         BadSignature,
    #[error("decryption failed")]                     DecryptFailed,
    #[error("bad padding")]                           BadPadding,
    #[error("bad MAC")]                               BadMac,
    #[error("master key: bad format")]                BadMasterKeyFormat,
    #[error("master key: bad checksum")]              BadMasterKeyChecksum,
    #[error("randomness unavailable")]                Rng,
}
```
proto maps these to protocol codes: signature failures → `unauthorized` / tampering, suite →
`suite_rejected`, server chunk-ID mismatch → `bad_chunk_id`.

---

## C-26 Public Rust API (`fsync-crypto`, lib `fsync_crypto`)

`#![forbid(unsafe_code)]`, `no_std` is not required. No generics at the edge. The types are
owned and FFI-friendly. The signatures below are normative in shape. Small ergonomic additions
are allowed if they are documented here.

```rust
pub mod suite {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)] #[repr(u8)]
    pub enum Suite { P384MlKem768MlDsa65 = 1 }
    impl Suite { pub const fn id(self) -> u8; pub const fn name(self) -> &'static str;
                 pub fn from_id(id: u8) -> Result<Suite, CryptoError>; }
    pub const SUITE_1: Suite = Suite::P384MlKem768MlDsa65;
}

pub mod ctx { pub const OP_KEY: &str = "fsync op key v1"; /* … every row of C-3 … */
              pub const ALL: &[&str] = &[/* every const, for the prefix-free test */]; }

pub mod hash {
    pub fn hash(ctx: &'static str, parts: &[&[u8]]) -> [u8; 32];                          // C-2.1
    pub fn mac(key: &[u8; 32], ctx: &'static str, parts: &[&[u8]]) -> [u8; 32];           // C-2.2
    pub fn kdf(key: &[u8; 32], ctx: &'static str, info: &[&[u8]]) -> Zeroizing<[u8; 32]>;  // C-2.3
    pub fn kdf_xof(key: &[u8; 32], ctx: &'static str, info: &[&[u8]], out: &mut [u8]);     // C-2.4
    pub fn plain_hash(data: &[u8]) -> [u8; 32];         // only for request body_hash (C-17.3)
    pub struct Hasher;      // streaming H: new(ctx), new_plain(), update(&mut self,&[u8]), finalize(self)->[u8;32]
    pub struct MacHasher;   // streaming MAC: new(key,ctx), update, finalize, verify(self,&[u8;32])->bool (CT)
    pub fn ct_eq(a: &[u8], b: &[u8]) -> bool;
}

pub mod secret {   // C-24 newtypes; each: from_bytes([u8;32]) , generate()->Result<Self>, expose_secret(), ct_eq()
    pub struct KeySeed; pub struct AeadKey; pub struct MacKey; pub struct SpaceEpochKey; pub struct SpaceTagKey;
    pub struct DedupKey; pub struct FileKey; pub struct ChunkKey; pub struct BridgeKey; pub struct LiveRoot;
    pub struct SessionKey; pub struct KemSharedSecret; pub struct MasterKey; pub struct LinkSecret;
    pub struct InviteSecret; pub struct BearerToken;
}

pub mod kem {
    pub const PUBLIC_KEY_LEN: usize = 1282; pub const CIPHERTEXT_LEN: usize = 1186;
    #[derive(Clone)] pub struct KemPublicKey { /* bytes + parsed components */ }
    impl KemPublicKey {
        pub fn from_bytes(b: &[u8]) -> Result<Self, CryptoError>;     // C-4.2
        pub fn as_bytes(&self) -> &[u8];                               // 1282
        pub fn fingerprint(&self) -> [u8; 32];                         // C-4.3 kem_fingerprint (wrap AD only)
        pub fn encapsulate(&self) -> Result<(KemCiphertext, KemSharedSecret), CryptoError>;
        #[cfg(feature = "test-vectors")]
        pub fn encapsulate_derand(&self, m: &[u8; 32], e: &[u8; 32]) -> (KemCiphertext, KemSharedSecret);
    }
    #[derive(Clone)] pub struct KemCiphertext(/* Box<[u8; 1186]> */);
    impl KemCiphertext { pub fn from_bytes(b: &[u8]) -> Result<Self, CryptoError>; pub fn as_bytes(&self) -> &[u8]; }
    pub struct KemKeyPair { /* seed, ml-kem dk, p384 SecretKey, public */ }
    impl KemKeyPair {
        pub fn generate() -> Result<Self, CryptoError>;
        pub fn from_seed(seed: &KeySeed) -> Self;                      // C-5.2
        pub fn seed(&self) -> &KeySeed;
        pub fn public_key(&self) -> &KemPublicKey;
        pub fn decapsulate(&self, ct: &KemCiphertext) -> Result<KemSharedSecret, CryptoError>;
    }
}

pub mod sig {
    pub const PUBLIC_KEY_LEN: usize = 2050; pub const SIGNATURE_MAX_LEN: usize = 3414;
    #[derive(Clone)] pub struct SigPublicKey;
    impl SigPublicKey {
        pub fn from_bytes(b: &[u8]) -> Result<Self, CryptoError>;
        pub fn as_bytes(&self) -> &[u8];
        pub fn fingerprint(&self) -> [u8; 32];                         // C-4.3 sig_fingerprint (display only)
        pub fn verify(&self, ctx: &'static str, body: &[&[u8]], sig: &Signature) -> Result<(), CryptoError>; // C-7.3/7.5
    }
    #[derive(Clone, Debug, PartialEq, Eq)] pub struct Signature(/* Vec<u8> */);
    impl Signature { pub fn from_bytes(b: &[u8]) -> Result<Self, CryptoError>; pub fn as_bytes(&self) -> &[u8]; }
    pub struct SigKeyPair;
    impl SigKeyPair {
        pub fn generate() -> Result<Self, CryptoError>;
        pub fn from_seed(seed: &KeySeed) -> Self;                      // C-5.3
        pub fn seed(&self) -> &KeySeed;
        pub fn public_key(&self) -> &SigPublicKey;
        pub fn sign(&self, ctx: &'static str, body: &[&[u8]]) -> Result<Signature, CryptoError>;   // hedged
        #[cfg(feature = "test-vectors")]
        pub fn sign_deterministic(&self, ctx: &'static str, body: &[&[u8]]) -> Signature;
    }
}

pub mod aead {
    pub fn seal(key: &AeadKey, nonce: &[u8; 24], ad: &[u8], pt: &[u8]) -> Vec<u8>;
    pub fn open(key: &AeadKey, nonce: &[u8; 24], ad: &[u8], ct: &[u8]) -> Result<Vec<u8>, CryptoError>;
    pub fn random_nonce() -> Result<[u8; 24], CryptoError>;
}

pub mod stream {
    pub const SEGMENT_LEN: usize = 65536; pub const TAG_LEN: usize = 16;
    pub fn segment_count(pt_len: u64) -> u32;
    pub fn sealed_len(pt_len: u64) -> u64;
    pub fn seal(key: &AeadKey, prefix: &[u8; 19], ad: &[u8], pt: &[u8]) -> Vec<u8>;
    pub fn open(key: &AeadKey, prefix: &[u8; 19], ad: &[u8], ct: &[u8]) -> Result<Vec<u8>, CryptoError>;
    pub fn open_segment(key: &AeadKey, prefix: &[u8; 19], ad: &[u8], index: u32, last: bool,
                        sealed_segment: &[u8]) -> Result<Vec<u8>, CryptoError>;
    pub struct StreamSealer;   // new(key, prefix, ad, total_pt_len) ; seal_next(&mut self, seg:&[u8]) -> Result<Vec<u8>> ; enforces sizes
}

pub mod pad {
    pub fn padme(len: u64) -> u64;                                     // C-10 (no pad256: C-11 withdrawn)
}

pub mod device {                                                       // C-4.3, C-5.4
    pub struct DeviceKeys { pub kem: KemKeyPair, pub sig: SigKeyPair }
    impl DeviceKeys {
        /// Fresh seeds; returns the derived device_id (encoding.md E-4), not a random one.
        pub fn generate() -> Result<([u8; 16], DeviceKeys), CryptoError>;
        pub fn from_seeds(kem: &KeySeed, sig: &KeySeed) -> DeviceKeys;
        pub fn device_id(&self) -> [u8; 16];   // H(DEVICE_ID, u32le(len(dsig)) || dsig || dkem)[0..16]
    }
}

pub mod wrap {
    pub enum KemWrapAd {                                               // C-12.2
        EpochKeyToMember { space_id: [u8; 16], epoch: u32, member: [u8; 32], key_id: [u8; 32], key_gen: u32 },
        EpochKeyToLink { space_id: [u8; 16], epoch: u32, link_id: [u8; 32] },
        EpochKeyToParentMount { space_id: [u8; 16], epoch: u32, parent_space_id: [u8; 16], mount_key_id: [u8; 32] },
        BridgeKeyToMember { space_id: [u8; 16], epoch: u32, member: [u8; 32], key_id: [u8; 32], key_gen: u32 },
        BridgeKeyToLink { space_id: [u8; 16], epoch: u32, link_id: [u8; 32] },
        BridgeKeyToParentMount { space_id: [u8; 16], epoch: u32, parent_space_id: [u8; 16], mount_key_id: [u8; 32] },
        AccountKeyToDevice { account_id: [u8; 32], key_id: [u8; 32], generation: u32, device_id: [u8; 16] },
        AccountKeyToPrimary { account_id: [u8; 32], key_id: [u8; 32], generation: u32, primary_generation: u32 },
        InviteMacKeyToAdmin { space_id: [u8; 16], invite_id: [u8; 16], member: [u8; 32], key_id: [u8; 32], key_gen: u32 },
        AccountKeyToMaster { account_id: [u8; 32], key_id: [u8; 32], generation: u32 },
        ReferenceRecovery { binding: [u8; 32] },
        ReferenceGenerationRecovery { binding: [u8; 32] },
        ReferenceCurrent { binding: [u8; 32] },
        ReferenceGeneration { binding: [u8; 32] },
        ServerShareToDevice { space_id: [u8; 16], key_id: [u8; 32], account_id: [u8; 32], device_id: [u8; 16] },
    }
    pub enum SymWrapAd {                                               // C-12.3
        FileKey { space_id: [u8; 16], epoch: u32, version_id: [u8; 32] },
        MetaStk { space_id: [u8; 16], epoch: u32 }, MetaDk { space_id: [u8; 16], epoch: u32 },
        MetaMountSeed { space_id: [u8; 16], epoch: u32 },
        History { space_id: [u8; 16], epoch: u32 }, Bridge { space_id: [u8; 16], epoch: u32 },
        ReferenceAudience { binding: [u8; 32] }, ReferenceRevision { binding: [u8; 32] },
    }
    pub const KEM_WRAP_LEN: usize = 1234; pub const SYM_WRAP_LEN: usize = 73;
    pub fn kem_wrap(to: &KemPublicKey, secret: &[u8; 32], ad: &KemWrapAd) -> Result<Vec<u8>, CryptoError>;
    pub fn kem_unwrap(kp: &KemKeyPair, wrap: &[u8], ad: &KemWrapAd) -> Result<Zeroizing<[u8; 32]>, CryptoError>;
    pub fn sym_wrap(key: &AeadKey, secret: &[u8; 32], ad: &SymWrapAd) -> Result<[u8; 73], CryptoError>;
    pub fn sym_unwrap(key: &AeadKey, wrap: &[u8], ad: &SymWrapAd) -> Result<Zeroizing<[u8; 32]>, CryptoError>;
}

pub mod space {                                                        // C-13
    impl SpaceEpochKey {
        pub fn op_key(&self) -> AeadKey; pub fn file_key_wrap_key(&self, node_id: &[u8; 16]) -> AeadKey;
        pub fn live_root(&self) -> LiveRoot; pub fn view_key(&self, name: &str, version: u32) -> AeadKey;
        pub fn meta_key(&self) -> AeadKey; pub fn history_key(&self) -> AeadKey;
        pub fn checkpoint_key(&self) -> AeadKey;                       // K_ckpt_e = KDF(SEK_e, CHECKPOINT_KEY, "")
    }
    impl SpaceTagKey {
        pub fn node_tag(&self, node_id: &[u8; 16]) -> [u8; 32];
        pub fn view_name_tag(&self, name: &str, version: u32) -> [u8; 32];
        pub fn tree_state_key(&self) -> MacKey; pub fn tree_boundary_key(&self) -> MacKey;   // K_state, K_bound
        pub fn tree_locality(&self) -> [u8; 32];                       // MAC(STK, TREE_LOCALITY, "")
    }
    impl DedupKey {
        pub fn chunk_mac(&self, data: &[u8]) -> [u8; 32];             // h  (streaming variant: chunk_mac_hasher())
        pub fn chunk_key(&self, h: &[u8; 32]) -> ChunkKey;            // CK
        pub fn chunker_hash_key_a(&self) -> Zeroizing<[u8; 72]>;      // TK_a = KDF_72(DK, CHUNKER_HASH_A, "")
        pub fn chunker_hash_key_b(&self) -> Zeroizing<[u8; 72]>;      // TK_b = KDF_72(DK, CHUNKER_HASH_B, "")
        pub fn chunker_aes_key(&self) -> Zeroizing<[u8; 32]>;         // K_aes
    }
    impl BridgeKey { pub fn as_aead_key(&self) -> AeadKey; }
}

pub mod chunk {                                                        // C-14 (crypto parts only)
    pub const FORMAT_VERSION: u8 = 1;
    pub fn nonce_prefix(h: &[u8; 32]) -> [u8; 19];
    pub fn chunk_id(ciphertext: &[u8]) -> [u8; 32];                    // + ChunkIdHasher for streaming
    pub fn manifest_root_key(fk: &FileKey) -> (AeadKey, [u8; 19]);                 // (RK, 0^19), C-14.4
    pub fn manifest_sub_key(fk: &FileKey, sub_body: &[u8]) -> (AeadKey, [u8; 19]); // (SK, hs[0..19]), C-14.4
    impl ChunkKey { pub fn as_aead_key(&self) -> AeadKey; }
}

pub mod live {                                                         // C-16
    pub struct LiveHeader { pub space_id: [u8; 16], pub epoch: u32, pub device_id: [u8; 16], pub counter: u64 }
    pub fn seal(root: &LiveRoot, h: &LiveHeader, padded: &[u8]) -> Result<Vec<u8>, CryptoError>; // nonce||ct; input padded by proto
    pub fn open(root: &LiveRoot, h: &LiveHeader, ct: &[u8]) -> Result<Vec<u8>, CryptoError>;      // still padded; proto strips
    pub fn mac(root: &LiveRoot, h: &LiveHeader, seq: u64, head: &[u8; 32], ct: &[u8]) -> [u8; 32];
    pub fn verify_mac(root: &LiveRoot, h: &LiveHeader, seq: u64, head: &[u8; 32], ct: &[u8], mac: &[u8; 32]) -> Result<(), CryptoError>;
}

pub mod session {                                                      // C-17
    pub struct SessionTranscript<'a> { pub api: &'a str, pub account_id: [u8; 32], pub device_id: [u8; 16],
        pub kem_ciphertext: &'a KemCiphertext, pub client_nonce: [u8; 32], pub server_nonce: [u8; 32] }
    pub fn sign_session(dsig: &SigKeyPair, t: &SessionTranscript) -> Result<Signature, CryptoError>;
    pub fn verify_session(dsig_pub: &SigPublicKey, t: &SessionTranscript, sig: &Signature) -> Result<(), CryptoError>;
    pub fn session_key(ss: &KemSharedSecret, account_id: &[u8; 32], device_id: &[u8; 16],
                       client_nonce: &[u8; 32], server_nonce: &[u8; 32]) -> SessionKey;
    pub fn body_hash(body: &[u8]) -> [u8; 32];                         // + BodyHasher (streaming)
    impl SessionKey {
        pub fn request_mac(&self, method: &str, target: &str, body_hash: &[u8; 32], timestamp: u64) -> [u8; 32];
        pub fn verify_request_mac(&self, method: &str, target: &str, body_hash: &[u8; 32], timestamp: u64, mac: &[u8]) -> Result<(), CryptoError>;
        pub fn connect_mac(&self, client_nonce: &[u8; 32], server_nonce: &[u8; 32]) -> [u8; 32];
        pub fn verify_connect_mac(&self, client_nonce: &[u8; 32], server_nonce: &[u8; 32], mac: &[u8]) -> Result<(), CryptoError>;
    }
}

pub mod master {                                                       // C-18
    impl MasterKey {
        pub fn parse(s: &str) -> Result<MasterKey, CryptoError>;
        pub fn to_display_string(&self) -> Zeroizing<String>;
        pub fn signing_key_pair(&self) -> SigKeyPair;                  // master_public
        pub fn kem_key_pair(&self) -> KemKeyPair;                      // master_kem_public
    }
    pub struct MasterBlobHeader { pub account_id: [u8; 32], pub key_id: [u8; 32], pub generation: u32 }
    pub const MASTER_BLOB_LEN: usize = 1304;
    /// Needs only the public key: any primary holder re-wraps (C-18.4).
    pub fn seal_blob(master_kem_public: &KemPublicKey, h: &MasterBlobHeader, primary_seed: &KeySeed) -> Result<Vec<u8>, CryptoError>;
    /// Unwraps with the AD built from the header. The caller then does the C-18.4 chain checks
    /// (derived public key == chain public key for (key_id, generation)).
    pub fn open_blob(mk: &MasterKey, blob: &[u8]) -> Result<(MasterBlobHeader, KeySeed), CryptoError>;
}

pub mod link {                                                         // C-19
    impl LinkSecret { pub fn kem_key_pair(&self) -> KemKeyPair; pub fn sig_key_pair(&self) -> SigKeyPair;
                      pub fn bearer(&self) -> BearerToken; }
    pub fn bearer_hash(bearer: &[u8; 32]) -> [u8; 32];
}

pub mod invite {                                                       // C-20
    impl InviteSecret { pub fn mac_key(&self) -> MacKey; }            // K_inv = KDF(I, INVITE_MAC_KEY, "")
    /// `mac_input` = proto's `Acceptance::mac_input()` = cbor(acceptance \ {mac, sig}).
    pub fn acceptance_mac(key: &MacKey, mac_input: &[u8]) -> [u8; 32];
    pub fn verify_acceptance_mac(key: &MacKey, mac_input: &[u8], mac: &[u8]) -> Result<(), CryptoError>;
    // K_inv is wrapped/unwrapped with wrap::kem_wrap / kem_unwrap and KemWrapAd::InviteMacKeyToAdmin.
    // Acceptance.sig: SigKeyPair::sign(ctx::ACCEPTANCE_SIG, &[proto signing input]).
}

pub mod ids {                                                          // C-21, C-22
    pub fn account_id(entry0: &[u8]) -> [u8; 32];   pub fn space_id(genesis: &[u8]) -> [u8; 16];
    pub fn chain_entry_hash(entry: &[u8]) -> [u8; 32];   // H(CHAIN_ENTRY, ..)
    pub fn keyring_entry_hash(entry: &[u8]) -> [u8; 32]; // H(KEYRING_ENTRY, ..)
    pub fn batch_id(batch: &[u8]) -> [u8; 32];      pub fn log_head(prev: &[u8; 32], batch_id: &[u8; 32]) -> [u8; 32];
    pub const LOG_HEAD_0: [u8; 32] = [0; 32];
    pub fn merkle_leaf(op: &[u8]) -> [u8; 32];      pub fn merkle_node(l: &[u8; 32], r: &[u8; 32]) -> [u8; 32];
    pub fn merkle_empty() -> [u8; 32];
    pub fn edges_hash(edge_list: &[u8]) -> [u8; 32]; pub fn version_id(preimage: &[u8]) -> [u8; 32];
    pub fn view_code_hash(src: &[u8]) -> [u8; 32];
    // proto wraps these with its newtypes; proto's log::next_head is the only caller of log_head.
    // device_id, key_id, mount_key_id, link_id, version_id and markers are proto ids:: functions
    // built from hash::hash and the C-3 consts (encoding.md E-4, E-8.2).
    pub fn safety_number(a: &[u8; 32], b: &[u8; 32]) -> String;       // 60 digits, "12345 67890 …"
}

pub mod rng { pub fn fill(buf: &mut [u8]) -> Result<(), CryptoError>; pub fn random32() -> Result<[u8; 32], CryptoError>;
              pub fn u32() -> Result<u32, CryptoError>; }   // uniform, 4 bytes from fill (client.md retry jitter)
```

Cargo features: `test-vectors`, off by default. It exposes the derandomized functions plus
`sym_wrap_with_nonce` and `kem_wrap_derand(m, e)` for vector generation. Never enable it in
release builds of client or server.

---

## C-27 Tests and test vectors

- `testvectors/crypto-*.json`, generated by `fsync-crypto` tests and checked on every run
  (architecture.md). Files: `crypto-blake3-ctx.json` (one H/MAC/KDF/XOF sample per C-3 row, fixed
  inputs), `crypto-keygen.json` (seeds → `KemPublicKey`, `SigPublicKey`, fingerprints,
  `DeviceKeys::device_id`, master KEM/sig public keys),
  `crypto-kem.json` (`encapsulate_derand` → ct, ss; decaps), `crypto-sig.json` (deterministic
  signatures and negatives: high-S, non-canonical DER, trailing byte, wrong suite),
  `crypto-wrap.json` (each purpose), `crypto-stream.json` (lengths 1, 65535, 65536, 65537, 131072,
  4325376; truncation and reorder negatives), `crypto-padme.json`,
  `crypto-master.json` (FSMK1 round trips, typos, `O/I/L` mapping, bad pad bits, bad checksum,
  blob wrapped to `master_kem_public`), `crypto-session.json` (signature body, key, request and connect MACs), `crypto-live.json`,
  `crypto-link.json`, `crypto-invite.json`, `crypto-safety.json`.
- External vectors, checked in verbatim under `testvectors/external/`: RFC 10073 Appendix E for
  `id-MLDSA65-ECDSA-P384-SHA512` (verify `s`, `sWithContext` with the RFC ctx through
  `verify_rfc10073`; regenerate pk from `sk`), and draft-24 Appendix for
  `id-MLKEM768-ECDH-P384-SHA3-256` (`dk` = 64-B seed ‖ ECPrivateKey DER; decaps `c` → `k`).
- Known answers already computed by the design probe, which every implementation MUST reproduce:
  - `KDF(00..1f, OP_KEY, "") = fb3f0f5cf52c875d9ad29da6c14a711f02af39235271c90118a6052c2a885aed`.
  - `KemKeyPair::from_seed(00..1f)`: ML-KEM ek begins `57060b9b47cc02e1`, P-384 point begins
    `047aa80747dc48beec`,
    `kem_fingerprint = b5cb96b9f4cdfd18064bbf286685abdba84427085fa4e47415de72af20ef1d25`
    (computed with `fsync kem key id v1`, unchanged by the rename).
  - `SigKeyPair::from_seed(00..1f)`: ML-DSA pk begins `1cc0c11eb0dbb603`, P-384 point begins
    `040faf2ef988f87d3c`.
  - FSMK1 and Padmé: C-18.2 and C-10.
- Cross-crate agreement: `DeviceKeys::device_id` equals proto `ids::device_id` on the
  `crypto-keygen.json` keys; `ids::batch_id`, `chain_entry_hash`, `keyring_entry_hash` reproduce
  encoding.md E-19 vectors; `chunker_hash_key_a/b` reproduce chunker.md's C-17 vectors.
- Unit tests: `ctx::ALL` is unique and prefix-free and matches the C-2.5 regex. It contains
  every C-3 row, including the strings of encoding.md E-20, chunker.md C-2.2, prolly-tree.md
  PT-0.4 and client.md C-0.2, and none of the withdrawn strings listed under C-3. Every MUST here
  has a test citing `crypto.md C-x` and the spec section. The wasm build runs in CI
  (`cargo build --target wasm32-unknown-unknown -p fsync-crypto`).

---

## C-28 Dependencies on other areas

- **D-1 encoding.md** defines the exact bytes `B = cbor(S \ {sig})` for every signature
  (E-3.2: `BATCH_SIG` without `ops`/`sig`; `KEYRING_SIG`; `CHAIN_SIG`; `ACCEPTANCE_SIG` =
  `fsync invite acceptance v1`, `mac` included; `MANIFEST_GRANT_SIG`). It also defines the
  complete-entry encodings hashed for `account_id`, `space_id`, `CHAIN_ENTRY`/`KEYRING_ENTRY`
  hashes and `batch_id` (E-3.3, E-10.3), the identifier preimages of E-4 (`device_id`, account
  `key_id`, `mount_key_id`, `link_id`), the `version_id` preimage and markers, and the Merkle
  shape. Keys, signatures and wraps are CBOR byte strings holding exactly the C-4 bytes (suite
  byte included). Each structure's `suite` field equals the suite byte of every key and
  signature in it.
- **D-2 encoding.md** defines the op AD (E-7: `OP_AD || space_id || cbor(envelope \ {ct})`,
  nonce included, built by `OpEnvelope::ad`) and the zero padding (E-9.4,
  `pad_payload`). Its structures hold only C-12 wraps, named by variant:
  - `KemWrap` (1234 B) fields: `MemberWrap.wrapped`, `KeyWrap.wrapped`, `ParentWrap.wrapped`,
    `KeyGrant`/`HolderGrant`/`GrantKeyBody.wrapped_private`, `wrapped_to_primary`,
    `RecoveryWrap.wrapped`, `InviteCreate.secret[*].wrapped`, each with the C-12.2 variant in
    its "Used in" column. The KEM rows of E-5.3/E-6.5, the `*_wrap_info` functions and their
    context strings are replaced by "crypto `KemWrapAd::<Variant>{…}`".
  - `SymWrap` (73 B) fields: `FkWrap = bstr .size 73`, `EpochBody.stk_wrap`/`dk_wrap`/
    `mount_wrap` (replacing `meta`/`EpochSecrets`), `HistoryWrap.box`, `HistoryBridge.box`.
    `SecretBox` and its four context strings are deleted.
  - `InviteCreate.secret: [+ MemberWrap] / null` (C-20); `InviteSecret` and `K_invite` are
    deleted. `CreateBody` and `MasterKeyBody` gain `master_kem_public: bstr / null` (C-18.3).
  - `Acceptance::mac_input()` returns `cbor(acceptance \ {mac, sig})` (C-20).
- **D-3 chunker.md** owns the chunk version byte (`0x01`), framing (`u32_le` + Padme), the
  STREAM call with AD = 2-byte header (C-9.4), the `edges_hash` edge list, the Toeplitz bit
  layout (C-3.2) and manifest keying (C-12.1/C-12.2). Its C-3 derivation and C-2.2 string set
  must match C-13.3 and C-3 here (`KDF_72` via `hash::kdf_xof`; no `CHUNKER_HASH_EXPAND`, no
  `seed_a`/`seed_b`). It calls `DedupKey::chunker_hash_key_a/b`, `chunker_aes_key`,
  `chunk::manifest_root_key` and `chunk::manifest_sub_key`.
- **D-4 server.md** verifies request MACs over the raw request-target and the full-body BLAKE3
  before committing side effects (relevant for streamed `PUT …/chunks`), with a ±60 s window. It
  verifies session signatures with its configured `api` string, keeps `K_sess` in memory or
  encrypted at rest, looks up link bearers by `bearer_hash`, uses `KemPublicKey::encapsulate` for
  sessions, `chunk::chunk_id` for uploads, and the strict verify (C-7.5) for every signature. It
  rejects a timestamp outside the window with `unauthorized`. On `POST /v1/enrollments`
  (S-10.3.5) it rejects a `device_id` that does not equal the derivation from the submitted keys
  with `invalid_request`; chain appends get the same check through proto's `AccountState`.
- **D-5 client.md** stores key seeds (C-5.5); gets `device_id` from `DeviceKeys::generate()`
  (derived, C-4.3); computes account `key_id` with proto `ids::key_id` (C-18.1 step 3); builds
  `InviteCreate.secret` as C-20 and applies the C-20 completion rule (C-13.2/C-13.4), calling
  only `invite::acceptance_mac` / `verify_acceptance_mac` over `Acceptance::mac_input()`;
  SHOULD cancel and reissue pending secret-bearing invites when a listed admin is removed or
  demoted (C-20); re-wraps the master blob to `master_kem_public` after every primary rotation
  (C-18.4), so the C-14.4 step 3 fallback and `RevokeOutcome.new_master_key` go away; runs the
  FSMK1 UI (spec 4.6), shows safety numbers (C-22), draws random IDs with `rng`; computes the
  log head only through proto's `log::next_head`; uses 73-B `FkWrap`.
- **D-6 prolly-tree.md** gets `K_state`, `K_bound` and `tree_locality` from `SpaceTagKey`
  (`tree_state_key`, `tree_boundary_key`, `tree_locality`), `K_ckpt_e` from
  `SpaceEpochKey::checkpoint_key`, and uses `PROLLY_PAGE`, `PROLLY_BOUNDARY`, `CHECKPOINT_ROOT`
  and `OPAQUE_DOC_STATE` from `ctx`. Its `tree_keys(STK)` calls only these. Pages are encrypted
  as chunks under DK (C-14). PT-5.3 `Head.fk` and the PT-11.2 bench use the 73-B `FkWrap`.
- **D-7 proto** uses `HEAD_0 = 0^32`, first `seq = 1`, and `log::next_head(prev, batch)` =
  `ids::log_head(prev, ids::batch_id(cbor(batch)))` (encoding.md E-10.3/E-10.4, S-6).
- **D-8 History breaks with mounts (C-13.4; consistency round 2).** encoding.md E-6.3 adds
  `parent_wrap: ParentWrap / null` to `HistoryBridge` (`BridgeKeyToParentMount`, `0x06`);
  E-6.4 and E-2.9 item 5 state the single-space rule "every epoch entry whose `history` is a
  `HistoryBridge`, and every epoch entry that ends a removal run, has a non-null
  `mount_public`", enforced by proto's `KeyringState::apply` (consistency round 3). It covers
  both the break after a direct `MemberAdd` without history and each descendant's break after
  an inherited one (C-13.4 step 1), so clients check it through `apply` (client.md C-8.2).
  server.md K4 cites it and keeps the cross-space presence/adjacency check of S-9.3.2.
  client.md C-14.1 appends each descendant's break epoch, its `rewrap` ops and a post-break
  checkpoint, and C-8.4 step 3 reads the bridge key from `HistoryBridge.parent_wrap`.
- **D-9 API names (consistency round 2).** Crypto's signatures are the reference and callers
  follow them: `DedupKey::chunker_hash_key_a/b(&self) -> Zeroizing<[u8; 72]>` (chunker.md
  C-3.1, not a `&mut [u8; 72]` out-parameter); `ids::safety_number` (client.md C-6.6);
  `rng::u32()` (client.md C-17.2 jitter); `device::DeviceKeys` as the only device-key type
  (S-25); `SpaceTagKey::tree_state_key` (no `tree_hash_key`). Crypto has no `AccountState`;
  that name is proto's `chain::AccountState`, and client.md's own enum is `AccountStatus`.
  Proto's `op::seal_op` / `op::open_op` (encoding.md E-16) build the AD with
  `OpEnvelope::ad`, pad with `pad_payload` and call only `aead::seal` / `aead::open` with
  `SEK_e.op_key()` (C-15).

---

## C-29 Spec issues and resolutions

- **S-1 Draft pinning (spec 4.1, 16).** Resolved in C-1.2. Signature: RFC 10073 (published),
  `id-MLDSA65-ECDSA-P384-SHA512`. KEM: draft-ietf-lamps-pq-composite-kem-24,
  `id-MLKEM768-ECDH-P384-SHA3-256`. The 768/65 parameter sets stay (C-1.3). The CFRG
  hybrid-KEM drafts have no ML-KEM-768 + P-384 instance, so the LAMPS composite is the only
  standards-track combiner for the spec's choice.
- **S-2 Suite on every key and signature (4.1) vs structures without a suite field (6.3, 7.3).**
  Resolution: keys, ciphertexts, signatures and wraps carry a leading suite byte (C-4). Sizes are
  spec size + 1 (1282 / 1186 / 2050 / ≤ 3414).
- **S-3 Signature malleability.** RFC 10073 composites are EUF-CMA only (its §9.2.2), and
  signatures are hashed into `account_id`, chain and keyring hashes and log heads. Resolution:
  low-S, canonical DER, and an exact-length profile (C-7.5). Our verifier rejects some valid
  RFC 10073 signatures. That is acceptable, because only our signers produce protocol signatures.
- **S-4 TLS exporter in PROVE (12.1) vs API `Prove = {mac}`.** Browsers cannot read the exporter,
  and a server cannot tell whether one was included, which would invite downgrade. Resolution: no
  exporter in version 1 (C-17.4). The MAC key never travels, and a TLS man-in-the-middle is outside
  spec 2.1's network attacker. Spec 12.1 also calls the field `sig`. It is a MAC, named `mac` as in
  the API.
- **S-5 Session signature names "the instance" (14.2) vs "the instance's api URL" (API).** Use the
  `api` URL bytes (C-17.1). This does not conflict with 3.3, because session signatures are
  ephemeral and never stored or moved. 14.2 omits the context string and the API names it; the API
  is followed.
- **S-6 `head = BLAKE3(ctx ‖ head_prev ‖ BLAKE3(batch))` (6.4).** The inner hash has no context,
  contrary to 4.5. Resolution (encoding.md E-10.3/E-10.4): inner hash =
  `batch_id = H(BATCH_ID, cbor(batch))` over the full batch including `ops` and `sig`;
  `HEAD_0` = 32 zero bytes; the first batch has `seq = 1`. (Earlier drafts here used
  `fsync batch hash v1`; withdrawn.)
- **S-7 `K_live` (4.3 "encrypts live messages") vs 6.6 (MAC key derived from `K_live` and the
  device ID), and "every key has exactly one purpose" (4).** Resolution: `K_live` is a pure KDF
  root that derives `K_live_enc` and per-device MAC keys (C-16).
- **S-8 `Live` has no epoch or nonce field (API Realtime).** Resolution: a random nonce is
  prepended to `ct`. encoding.md E-12 adds `epoch`, so no trial decryption is needed.
- **S-9 STREAM nonce (5.2) `h[0..19] ‖ u32 ‖ last flag`.** 19 + 4 + 1 = 24 is consistent. Byte
  order and flag encoding were unspecified. Resolution: big-endian counter, flag `0x00`/`0x01`
  (C-9). The segment AD was unspecified. Resolution: the 2-byte chunk header, which authenticates
  it for ranged reads.
- **S-10 Invite "optional verification key" (7.3 table) vs "commit to it … MAC under that secret"
  (7.4) and `Acceptance.mac: bstr .size 32`.** A MAC cannot be checked without the secret, and
  spec 7.4 step 4 is run by "an admin device", possibly after the inviter left. Resolution
  (consistency round 2026-12-16, C-20): keep the 32-B MAC; `InviteCreate.secret` holds KEM wraps
  of `K_inv` to every person admin and the owner, direct or inherited, at signing time
  (`InviteMacKeyToAdmin`). A device that cannot unwrap MUST NOT complete. Rejected: a secret
  readable by every member (encoding.md's former `K_invite(SEK_e)` box), because a reader
  colluding with the server could forge an acceptance and get a substituted account added,
  possibly as writer or admin; and wrapping only to the inviter, which strands invites when the
  inviter is away. Admins can add members anyway, so giving them `K_inv` adds no power. Residual
  risk, added here beyond the critic's resolution: an admin removed or demoted while an invite is
  pending still knows `K_inv` (C-20 SHOULD: cancel and reissue). An asymmetric verification key
  would avoid that but contradicts the 32-B `mac`.
- **S-11 Request MAC body hash (API Conventions: "the BLAKE3 hash of the body").** It is taken
  literally: unkeyed `BLAKE3(body)` with no context. It is a MAC input component, not an
  identifier, and the MAC input itself starts with `REQUEST_MAC`. Spec 14.2 omits "path with
  query" and the context, so the API's fuller list is followed. Streaming bodies need the server
  to verify before committing (D-4).
- **S-12 Recovery needs the blob's binding data before a session exists (4.6; API
  `POST /v1/recovery/master-blob` is ID-token only).** Resolution: `account_id`, `key_id` and
  `generation` are in clear in the blob header and authenticated through the KEM-wrap AD
  (C-18.4). The blob is a KEM wrap to the master KEM key, so any primary holder can re-wrap it
  after a primary rotation without the master key (spec 4.2 rotates on every device removal;
  spec 4.6 leaves replacing the master key to the person). Related API gap
  for server.md and client.md: recovery's `enroll-device` entry needs the chain head (`prev`), but
  `GET /v1/accounts/{id}/chain` is Session-only.
- **S-13 FSMK1: 37 B = 296 bits vs 60 symbols = 300 bits (4.6).** Resolution: 4 trailing zero
  bits that MUST be zero on decode. The spec's example string is not a valid key: its last symbol
  `A` sets the pad bits, and its checksum is arbitrary. The spec does not define the checksum
  context: `MASTER_CHECKSUM`.
- **S-14 Padmé undefined for L ≤ 2 (log2 of 0 or 1).** Resolution: `Padme(L) = L` for `L ≤ 2`
  (C-10). Chunk frames are ≥ 4 B, so this never applies to chunks.
- **S-15 Manifest key "derived from FK" (5.3) and its STREAM nonce are unspecified.** Resolution:
  chunker.md C-12.1/C-12.2, exposed as C-14.4 (`RK` with zero prefix for the root, synthetic-IV
  `SK` for sub-manifests). The earlier indexed `KDF_51` form is withdrawn.
- **S-16 Op padding scheme unspecified (6.2).** Resolution: encoding.md E-9.4 zero padding after
  the two self-delimiting CBOR items, ciphertext including the tag a multiple of 256. The earlier
  ISO/IEC 7816-4 scheme of C-11 is withdrawn.
- **S-17 KEM-wrap construction unspecified (16).** Resolution: C-12. Per-purpose AD binds space,
  epoch and recipient (4.1), or account, key, generation and device for account-chain grants.
- **S-18 Signature contexts missing** for ChainEntry, Acceptance and manifest grants (the API
  "Status" says the grant bytes are undefined). Resolution: `CHAIN_SIG`, `ACCEPTANCE_SIG` and
  `MANIFEST_GRANT_SIG` (C-3). encoding.md defines the bodies.
- **S-19 Private-key format of wrapped keys** (`wrapped_private`, mount private key) is unspecified.
  Resolution: the 32-byte seed (C-5.5). RFC 10073 §3.1.1 and draft-24 §3.1.1 explicitly allow
  seed-expanded key generation.
- **S-20 (not crypto; flagged for server.md) Session token lifetime.** 1 hour in spec 14.2 and the
  API Sessions page, 24 hours in 15.1. Suggest 1 hour, since two sources agree.
- **S-21 13.3 "recovery key that wraps the account root key"** is informative and superseded by
  4.6. The master key is used, and no separate recovery key exists.
- **S-22 Consistency round 2026-12-16 (applied here).** Context renames: `CHAIN_ENTRY`,
  `KEYRING_ENTRY`, `BATCH_ID`, `ACCEPTANCE_SIG` = `fsync invite acceptance v1`,
  `TREE_STATE_KEY`, `PROLLY_PAGE`, `PROLLY_BOUNDARY`; `kem_key_id` became `kem_fingerprint`
  (wrap AD only) and identifiers follow encoding.md E-4 (derived `device_id`, stable account
  `key_id`); KEM-wrap AD variants extended (C-12.2); 73-B `SymWrap` everywhere (C-12.3);
  chunker keys `KDF_72` (C-13.3); manifest keys per chunker.md (C-14.4); master blob is a KEM
  wrap (C-18); invite `K_inv` wrapped to admins (C-20); no crypto padding (C-11). All other
  files' strings are registered in C-3.
- **S-25 `DeviceKeys` lives in crypto (C-26 `device`).** `fsync_crypto::device::DeviceKeys`
  is the single `DeviceKeys` type; client.md has none of its own (C-6.1, C-23.1). Crypto
  returns the raw 16-byte derived ID; client wraps it in proto's `DeviceId`. The derivation duplicates proto's
  `ids::device_id`; a shared vector test (C-27) keeps them equal.

---

## Implementation note crypto-1 (fsync-crypto, milestone 1)

Resolutions implemented where C-1..C-27 were silent, plus the C-26 ergonomic additions
(documented here as C-26 requires). Nothing below changes a byte defined above.

1. **Error mapping.** C-7.5 violations (high-S, non-canonical DER, trailing bytes after the DER,
   ML-DSA part that fails `sigDecode` or does not re-encode to the same bytes) are
   `MalformedSignature`; an out-of-range length is `BadLength`; an unknown leading byte is
   `UnsupportedSuite` (checked before the length). Every object parser checks the suite byte
   first. A master blob whose `format` byte is not `0x01`, or whose header suite byte differs from
   the wrap's suite byte, is `InvalidCiphertext` (C-25 has no format variant).
2. **Preconditions that panic (programming errors, never network input).** `stream::seal` with an
   empty plaintext (C-9.2 forbids it) or more than `(2^32-1)·65536` bytes; `aead::seal` above the
   RFC 8439 `P_MAX` (2^38-64 B); `SessionKey::request_mac` with a method over 65535 bytes. The
   verifying counterparts (`stream::open`, `open_segment`, `verify_request_mac`) never panic and
   return errors instead. `stream::segment_count(0) = 0` and `sealed_len(0) = 0`.
3. **STREAM layout on open.** `stream::open` infers `n` from the ciphertext length (all segments
   but the last are 65552 B; the last is 17..=65552 B) and rejects any other length.
   `open_segment` requires exactly 65552 B for a non-last segment and rejects index `2^32-1`.
   `StreamSealer::new` takes the total length and `seal_next` enforces each segment's size.
4. **Additions to the C-26 surface.** `Suite::from_name`; every secret newtype also has
   `from_slice(&[u8]) -> Result` and `Clone` (zeroizing); `MacKey::{mac, mac_hasher}`;
   `KemPublicKey`/`SigPublicKey`/`KemCiphertext` implement `PartialEq`/`Eq` (public bytes) and a
   fingerprint-only `Debug`; `sig::SIGNATURE_MIN_LEN = 3318`; `KemWrapAd::{purpose, to_bytes}`,
   `SymWrapAd::{purpose, to_bytes}` (the exact AD bytes, for vectors and debugging);
   `aead::{NONCE_LEN, TAG_LEN, MAX_PLAINTEXT_LEN}`; `stream::{segment_nonce,
   SEALED_SEGMENT_LEN, MAX_SEGMENTS, MAX_PLAINTEXT_LEN}` and `StreamSealer::{segment_count,
   remaining, is_finished, next_segment_len}`; `chunk::{header(), ChunkIdHasher}`;
   `device::device_id_of(dsig_public, dkem_public)`; `live::{HEADER_LEN, LiveHeader::to_bytes,
   ReplayGuard}` (the C-16 receiver rule: accept only `counter >` last accepted per
   `(space_id, device_id)`, counter 0 never valid); `session::{SessionTranscript::body,
   BodyHasher, MAX_CLOCK_SKEW_SECS = 60, parse_timestamp, timestamp_in_window}`
   (`parse_timestamp` accepts only the C-17.3 form: ASCII digits, no sign, no leading zero);
   `master::{PREFIX, SYMBOLS, DISPLAY_LEN, PAYLOAD_LEN, MASTER_BLOB_FORMAT, blob_header,
   MasterKey::{payload, signing_seed, kem_seed}}` (`payload()` is the 37-byte QR form
   client.md asks for). `test-vectors` (and `cfg(test)`) additionally expose
   `master::seal_blob_derand` and `live::seal_with_nonce`.
5. **FSMK1 constant time.** Symbol encode/decode and ASCII upper-casing are branch-free
   (`subtle`); only the final validity flag, the separator test and the length are branched on.
6. **Vectors.** Besides the C-27 files, `testvectors/crypto-space.json` holds the C-13/C-14 key
   schedule (SEK, STK, DK, FK derivations incl. `chunker_hash_key_a/b`) for cross-crate checks.
   A missing vector file is written by the test; an existing one must match exactly; set
   `FSYNC_REGEN_VECTORS=1` to rewrite after an intentional change. External vectors are
   `testvectors/external/rfc10073-mldsa65-ecdsa-p384-sha512.json` and
   `testvectors/external/draft-ietf-lamps-pq-composite-kem-24-mlkem768-ecdh-p384-sha3-256.json`
   (the documents' JSON values verbatim, line-wrap whitespace removed). The RFC's `s` is low-S
   and also passes the strict suite-1 path (`verify("", [m])`); `sWithContext` is high-S and is
   rejected by `Signature::from_bytes`, as C-7.5 predicts.
7. **Workspace pins.** `[workspace.dependencies]` pins `ml-kem`, `ml-dsa`, `p384`,
   `chacha20poly1305`, `sha2`, `sha3`, `subtle` with `=` and `default-features = false`
   (C-1.4); the crate enables the C-1.4 features itself (plus `sha3/zeroize` for the combiner
   state).

## Implementation note crypto-2 (fsync-crypto, review hardening)

Supersedes the listed points of crypto-1.

1. **Vectors (replaces crypto-1 §6 sentence 3).** A missing `testvectors/crypto-*.json` file is
   a test failure, never silently written. Files are written only with
   `FSYNC_REGEN_VECTORS=1`; otherwise each must exist and match exactly.
2. **External KEM vector.** The draft-24 vector runs through the production
   `KemKeyPair::decapsulate` (key pair built from the draft's raw seed and scalar by a
   test-only constructor), so the combiner argument order is pinned by an external answer.
3. **Workspace pins (extends crypto-1 §7).** `blake3 =1.8.9`, `getrandom =0.4.4`,
   `zeroize =1.9.2` and `thiserror =2.0.21` are also exact pins, as C-1.4 lists. These match
   the lock file, so nothing resolves differently.
4. **Padmé outside the domain (C-10).** `padme` stays total with the C-26 signature. It applies
   the C-10 formula whenever `L + mask` fits in a u64, and returns `L` unchanged when it would
   overflow (only `L > 2^64 - 2^57`). The result is therefore `>= L` for every u64, and the
   function stays monotonic and idempotent. Inside `L <= 2^62` this changes nothing.
5. **`live::ReplayGuard` bounds (C-16, spec 6.6).** Any member can MAC under any device id, so
   callers must call `check` only for device ids in the space's current device set. The table
   is capped (default 65536 pairs, `with_capacity`); new pairs beyond the cap are refused
   (fail closed). The single-node relay requires the authenticated session's
   device ID. Without that enforcement a member could impersonate another
   device and advance a recipient's provisional counter.
   The helper exposes `reset(space_id, device_id)` and `forget_space`. The
   current SDK persists per-device counters across commits and epoch changes
   (client.md C-15.2). It has no automatic reset mechanism. See [the replay
   issue](../spec-issues.md#66-live-path).
6. **Zeroization (C-24).** ML-KEM and ML-DSA seeds, the hedging `rnd`, the P-384 candidate
   scalar block, the combiner digest, the unwrapped primary seed and `as_aead_key` copies are
   built in place and wiped, never copied by value. Values the ml-kem API takes by value
   (`DecapsulationKey::from_seed`) are passed as a copy, and the local buffer is wiped.

## Implementation note crypto-3 (fsync-crypto, mobile target checks)

1. **Mobile cross-checks (architecture.md "every target", C-1.4).** On aarch64, the `blake3`
   build script compiles `c/blake3_neon.c` with cc-rs. That needs NDK clang for Android and
   `xcrun` for iOS, so `cargo check --target aarch64-linux-android` fails on a plain Linux
   host. The Rust code is not at fault. The crate feature `blake3-pure` (= `blake3/pure`)
   drops the C/NEON backend. Output stays byte-identical (C-2): the test
   `hash::tests::multi_chunk_known_answer_is_backend_independent` pins a 16 KiB+1 answer and
   runs under both backends. Check-only commands, next to the wasm build of C-27:

   ```
   rustup target add aarch64-linux-android aarch64-apple-ios
   cargo check -p fsync-crypto --target aarch64-linux-android --features blake3-pure
   cargo check -p fsync-crypto --target aarch64-apple-ios --features blake3-pure
   cargo test -p fsync-crypto --features blake3-pure
   ```

   Dependent crates forward it with `--features fsync-crypto/blake3-pure`. Release mobile
   builds leave the feature off and use the platform toolchain: NDK with
   `CC_aarch64_linux_android` set for Android, and Xcode on macOS for iOS. A full link still
   needs those toolchains.
