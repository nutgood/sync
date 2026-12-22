# Chunker and content format (`fsync-chunk`)

Decision record for spec sections 5.1 (keyed content-defined chunking), 5.2 (chunk format),
5.3 (manifest, edge list, `edges_hash`), 10.3 (segment-range reads) and the 16 open question
"Chunker details". Owner crate: `fsync-chunk`. Cite sections as `chunker.md C-n.m`.

Status: draft 3 (consistency-critic rounds 1-2 applied), written against spec draft 0.3.
Normative words follow RFC 2119. "Spec" means `PROTOCOL.md`; "API"
means its API reference half.

---

## C-0 Conventions

- C-0.1 All multi-byte integers are little-endian unless stated. `u32_le(x)` is 4 bytes. The one
  big-endian field is the STREAM segment counter `u32_be(i)` inside the nonce (C-8.4), which
  crypto.md C-9.2 defines.
  `a || b` is concatenation. `x[i..j]` is bytes `i` inclusive to `j` exclusive (Rust ranges).
  `>>` and `<<` are logical shifts on unsigned integers; bits shifted out are dropped.
- C-0.2 Bit `i` of a byte string `S` is `(S[i >> 3] >> (i & 7)) & 1` (LSB-first within each byte).
  Bit `r` of an integer is `(v >> r) & 1`.
- C-0.3 `MAC`, `KDF`, `HASH`, `STREAM` and `Padme` are the suite-1 primitives defined in
  `crypto.md` (see C-19). In this document:
  - `MAC(K, ctx || m)` = crypto.md MAC (BLAKE3 keyed) with context string `ctx` and message `m`.
  - `KDF(K, ctx || info)` = crypto.md KDF, 32-byte output.
  - `KDF_n(K, ctx, info)` = crypto.md C-2.4 KDF-XOF, the first `n` bytes
    (`fsync_crypto::hash::kdf_xof`).
  - `HASH(ctx || m)` = BLAKE3 plain hash of `ctx || m`, 32 bytes.
  These are written exactly as spec 5.2 writes them, so `h = MAC(DK, "fsync chunk v1" || data)`
  means "the crypto.md MAC of `data` under key DK with context `fsync chunk v1`".
- C-0.4 Every context string below is ASCII, has the form `fsync <purpose> v1` (spec 4.5),
  and MUST be a `const` in `fsync_crypto::ctx` (architecture.md). The set in C-2.2 is
  prefix-free.

---

## C-1 Research findings (spec 16, "Chunker details")

Both papers were read in full: Alexeev, Percival, Zhang, "Chunking Attacks on File Backup Services
using Content-Defined Chunking" (ePrint 2025/532 = arXiv 2504.02095, 23 pp.) and Truong, Merz,
Scarlata, Günther, Paterson, "Breaking and Fixing Content-Defined Chunking" (CCS 2025, ePrint
2025/558, full text via the Internet Archive copy of the ePrint PDF).

- C-1.1 **What they break.** Every deployed keyed CDC (Borg buzhash with secret table, Restic
  Rabin polynomial with secret irreducible modulus, Tarsnap, Bupstash, Duplicacy secret gear
  tables) makes the cut decision an algebraically simple (mostly GF(2)- or ring-linear) function
  of key and window. Observed exact chunk lengths of known or chosen plaintext give linear
  equations in the key; Truong et al. recover Restic's key from about 64 MiB of chosen data, and
  Borg's from one known chunk. APZ show the same class (Tarsnap, Borg, Restic) and add
  "post-parameter" attacks: once the chunker is known, chunk lengths fingerprint files (two
  compressed Tarsnap chunk lengths identified each of 10,000 songs) and a partially chosen file
  `p || secret || s` leaks the secret at about `|alphabet|` times the passive rate.
- C-1.2 **The fix they prove.** Truong et al. define FSWC-RoR security: for a w-local chunker
  (decision depends only on the last `w` bytes), an adaptive chosen-window adversary cannot tell
  the decisions from independent Bernoulli(1/λ) coins. Their construction Chk-PHTE is "rolling
  universal hash, then block cipher, cut iff the low log2(λ) bits of the cipher output are zero",
  with bound
  `Adv ≤ Adv_PRF(E) + q²·ε/(2λ)` where `ε` is the hash's collision probability for two distinct
  windows (Theorem 4.5; Section 4.3 states any rolling UHF can replace the polynomial hash).
  Theorem 4.3: then the chunk lengths (except the last) are indistinguishable from
  `min(minL + Geom(1/λ), maxL)` regardless of the plaintext. They measure 57-104% slowdown from
  adding AES.
- C-1.3 **Our design is an instance of Chk-PHTE.** Spec 5.1 = universal hash (two independent
  64-bit Toeplitz hashes, 128-bit output) then AES-256 then "low 20 bits zero", w = 64, λ = 2^20.
  A random 64×512 Toeplitz matrix is a universal family with `ε = 2^-64` (Krawczyk 1994); two
  independent keys give `ε = 2^-128`. For `q = 2^50` windows (1 PiB under one DK) the hash term is
  `2^100 · 2^-128 / 2^21 = 2^-49`. The AES-256 PRF/PRP switching term `q²/2^129` is also
  negligible. A single 64-bit hash would NOT suffice (`q = 2^32` windows already gives a
  constant term), which justifies the spec's two hashes.
- C-1.4 **Difference from their canonical driver.** Their `f_Chk` (Fig. 1) resets the window at
  each chunk start and only ingests bytes after `minL`, so the first decision of every chunk is on
  an empty window (a constant, key-dependent bit: with probability 2^-20 every chunk is exactly
  `minL`). Ours tests only full 64-byte windows that lie entirely inside the chunk (C-6), which is
  the "window = last w bytes" model the proof assumes. No change in the bound.
- C-1.5 **What still leaks (record for the spec authors; no change made).**
  1. Equality. The decision is a deterministic function of the window, and chunk IDs are a
     deterministic function of chunk bytes under one DK. Equal windows give equal decisions and
     equal chunks give equal IDs (inherent to dedup; spec 2.2, 5.1 "What still leaks").
  2. Confirmation-of-file and learn-the-remaining-information (Harnik et al. 2010 style), which is
     NOT listed in spec 2.2. Say the server can cause a victim to store chosen files *in the same
     space*, for example by an auto-saved attachment. It then learns whether a candidate file
     shares a chunk with content the space already holds: the `have` answer, or an upload that
     dedups. For a small templated document (one chunk, < 256 KiB) holding a low-entropy secret,
     each injected candidate is one guess. This is the dedup oracle, not a chunker weakness. It
     is bounded by "per space" and by DK rotation on member removal. Recommend adding it to
     spec 2.2.
  3. Regular data. A window that repeats (e.g. 64 zero bytes) gives the same decision at every
     position, so long runs chunk at exactly 256 KiB (probability 2^-20 per key) or 4 MiB. That
     reveals one key-dependent bit per distinct repeating pattern. This is accepted by spec 5.1.
  4. Last-chunk length and total size (Theorem 4.3 excludes the last chunk). This is accepted by
     spec 2.2 via Padmé.
  5. Members hold DK, so a member colluding with the server can fingerprint that space's content,
     which the member can read anyway. Removal rotates DK (spec 4.3), so content written after
     removal is chunked under a fresh key.
- C-1.6 **Consequences imposed on other areas** (see C-19): a child or promoted space MUST get a
  fresh random DK and never copy the parent's. Otherwise the invitee of the child learns the
  parent's chunker and chunk keys, which breaks spec 2.3. Padding (5.2) and packing (10.2) are
  defence in depth only, as both papers note.

---

## C-2 Constants and context strings

### C-2.1 Constants (`fsync_chunk::consts`)

| Name | Value | Meaning |
| --- | --- | --- |
| `WINDOW` | 64 | Bytes per hashed window |
| `MIN_CHUNK` | 262_144 | Smallest candidate cut length (256 KiB) |
| `MAX_CHUNK` | 4_194_304 | Forced cut length (4 MiB) |
| `CUT_BITS` | 20 | Low bits that must be zero |
| `CUT_MASK` | 0x000F_FFFF | `(1 << 20) - 1` |
| `SEGMENT` | 65_536 | STREAM plaintext segment |
| `TAG` | 16 | Poly1305 tag per segment |
| `HEADER` | 2 | Container header (version, suite) |
| `CONTAINER_VERSION` | 1 | Container format byte |
| `SUITE_1` | 1 | Suite byte for `p384-mlkem768-mldsa65` |
| `NONCE_PREFIX` | 19 | Bytes of nonce prefix |
| `FRAME_LEN_PREFIX` | 4 | `u32_le(len)` at the start of a frame |
| `MAX_CHUNK_CIPHERTEXT` | 4_326_434 | `container_len(4_194_304)`; equals API `max_chunk_bytes` |
| `INLINE_MAX` | 4_095 | Largest inline object ("under 4 KiB") |
| `MAX_MANIFEST_BYTES` | 4_194_304 | Largest manifest container (API `max_manifest_bytes`) |
| `MAX_MANIFEST_BODY` | 4_128_764 | Largest body whose container fits in 4 MiB (C-13.1) |
| `MAX_REFS` | 40_000 | Most refs in one manifest or sub-manifest (C-13.2) |
| `MAX_EDGES` | 16_777_216 | Longest edge list (C-14.1) per object; server.md S-9.4.2 step 5 limit (C-13.2) |
| `MAX_MEDIA_TYPE` | 255 | Bytes of UTF-8 in `media_type` |

### C-2.2 Context strings (add to `fsync_crypto::ctx`)

| Const | String | Used in |
| --- | --- | --- |
| `CHUNKER_HASH_A` | `fsync chunker hash a v1` | C-3 |
| `CHUNKER_HASH_B` | `fsync chunker hash b v1` | C-3 |
| `CHUNKER_AES` | `fsync chunker aes v1` | C-3 |
| `CHUNK_MAC` | `fsync chunk v1` | C-9 (spec 5.2) |
| `CHUNK_KEY` | `fsync chunk key v1` | C-9 (spec 5.2) |
| `CHUNK_ID` | `fsync chunk id v1` | C-8.6 (spec 5.2) |
| `MANIFEST_KEY` | `fsync manifest key v1` | C-12.1 |
| `MANIFEST_SUB_MAC` | `fsync manifest sub v1` | C-12.2 |
| `MANIFEST_SUB_KEY` | `fsync manifest sub key v1` | C-12.2 |
| `EDGES` | `fsync edges v1` | C-14 (spec 5.3) |

---

## C-3 Chunker key derivation (from DK)

For a space's dedup key `DK` (32 B):

```
TK_a  = KDF_72(DK, "fsync chunker hash a v1", "")    ; 72 B, empty info
TK_b  = KDF_72(DK, "fsync chunker hash b v1", "")    ; 72 B, empty info
K_aes = KDF(DK, "fsync chunker aes v1", "")          ; 32 B, AES-256 key
```

- C-3.1 This is crypto.md C-13.3 with `n = 72` (crypto.md C-3 records that length).
  `KDF_72` is crypto.md C-2.4: the first 72 bytes of
  `blake3::Hasher::new_derive_key(ctx).update(DK).finalize_xof()`. The crate calls
  the crypto.md C-26 `space` wrappers `DedupKey::chunker_hash_key_a(&self) -> Zeroizing<[u8; 72]>`,
  `DedupKey::chunker_hash_key_b(&self) -> Zeroizing<[u8; 72]>` and
  `DedupKey::chunker_aes_key(&self) -> Zeroizing<[u8; 32]>` (crypto.md's signatures are
  normative; they are built on `fsync_crypto::hash::kdf_xof`). It does not call `blake3` for any
  key derivation. There is no intermediate seed and no separate "expand" context string.
- C-3.2 The Toeplitz key `K` for hash `x ∈ {a, b}` is the 575-bit string `K_i = bit i of TK_x`,
  `i ∈ [0, 575)`. Bit 575 (bit 7 of `TK_x[71]`) is ignored. As nine `u64` words:
  `kw[j] = u64_le(TK_x[8j..8j+8])`, `j = 0..9`, then `kw[8] &= 0x7FFF_FFFF_FFFF_FFFF`.
- C-3.3 A new DK gives new `TK_a`, `TK_b` and `K_aes` (spec 5.1 "A new DK gives a new chunker").
  All derived material, the Toeplitz tables included, is secret and MUST be zeroized on drop.

---

## C-4 The Toeplitz hash

### C-4.1 Definition (normative)

A window is 64 bytes `w[0..64]`. `w[0]` is the oldest byte and `w[63]` is the newest, i.e. the
byte just before the candidate cut. Its 512 input bits are `x_p` for `p ∈ [0, 512)`,
`x_{8i+m} = (w[i] >> m) & 1`. So `p = 0` is the LSB of the oldest byte and `p = 511` is the MSB of
the newest.

The 64-bit Toeplitz hash under the 575-bit key `K` is the `u64` `T_K(w)` whose bit `r`
(`r ∈ [0, 64)`) is

```
T_K(w)_r = XOR over p in [0,512) of ( x_p AND K_{r - p + 511} )
```

This is the 64×512 matrix `M[r][p] = K[r − p + 511]`. It is constant along diagonals (Toeplitz),
and all 575 key bits are used. `h_a = T_{K_a}(w)` and `h_b = T_{K_b}(w)`.

### C-4.2 Rolling form (normative equivalence, informative algorithm)

Treat `K` as a 576-bit unsigned integer (bit `i` = `K_i`, bit 575 = 0). Define the 576-bit state

```
A(w) = XOR over p with x_p = 1 of ( K >> (511 - p) )
```

Then `T_K(w) = A(w) mod 2^64` (bit `r` of `K >> (511−p)` is `K_{r+511−p}`). Bits 64..575 of `A`
are auxiliary state. Precompute two tables per key:

```
NEW[b] = XOR over m in [0,8) with bit m of b set of ( K >> (7 - m) )            ; 576-bit, 9 words
OLD[b] = ( XOR over m in [0,8) with bit m of b set of ( K >> (511 - m) ) ) >> 8  ; < 2^63, 1 word
```

When the window slides by one byte (`w' = w[1..64] || b_new`, `b_old = w[0]`):

```
A(w') = (A(w) >> 8)  XOR  OLD[b_old]  XOR  NEW[b_new]
```

Proof: bit `q ≥ 8` of `w` becomes bit `q − 8` of `w'`, and `K >> (511 − (q−8)) = (K >> (511−q)) >> 8`.
Bits `q < 8` (the byte `b_old`) leave: their shifted terms `(K >> (511−q)) >> 8` are cancelled by
`OLD`. New bits `p = 504 + m` contribute `K >> (7 − m)`, which is `NEW`. ∎  `A(0^64) = 0`, so
starting from `A = 0` and rolling in 64 bytes with `b_old = 0` yields `A(window)`.

Word-level update (both hashes, `a: [u64; 9]`):

```
for j in 0..8 { a[j] = (a[j] >> 8) | (a[j+1] << 56); }   a[8] >>= 8;
for j in 0..9 { a[j] ^= NEW[b_new][j]; }                  a[0] ^= OLD[b_old];
h = a[0]
```

Table size: (256 × 9 + 256) × 8 B = 20 KiB per key, 40 KiB total. Cost: about 30 simple 64-bit
ops per hash per byte; no multiplication, no secret-indexed branch.

- C-4.3 Implementations MUST include a test that, for at least 10,000 consecutive positions of
  pseudo-random data and the all-zero and all-0xFF windows, the rolling value equals the
  bit-by-bit definition of C-4.1 (`/// chunker.md C-4.1`).
- C-4.4 Rejected alternative: the LFSR-generated Toeplitz (Krawczyk), which is the Rabin
  fingerprint modulo a secret irreducible degree-64 polynomial as in Restic. It rolls in about
  6 ops but needs deterministic irreducible-polynomial generation. Its bound is weaker,
  `ε ≈ 7·2^-58` per hash. Measured, it is 2.6-4× faster as a hash natively, so the native
  chunker would be about 2.5× faster (estimated 400-600 MB/s). On wasm the chunker is AES-bound
  (C-7.4), so it would gain nothing there. Rejected: native speed is already above upload
  bandwidth, and the full random Toeplitz is the literal reading of spec 5.1 with the stronger
  bound and trivial key generation.

---

## C-5 Cut decision

For window `w` (C-4.1):

```
B = u64_le(h_a) || u64_le(h_b)                  ; 16 bytes, h_a = T_{K_a}(w), h_b = T_{K_b}(w)
C = AES-256-Encrypt(K_aes, B)                   ; one block, FIPS-197, no mode
cut(w) = ( u32_le(C[0..4]) & 0x000F_FFFF ) == 0
```

- C-5.1 "Low 20 bits" are the 20 least significant bits of `C` read as a little-endian integer:
  all of `C[0]`, all of `C[1]` and the low nibble of `C[2]`.
- C-5.2 `cut` depends only on the 64 bytes of `w` and on the keys (64-locality, C-1.2).

---

## C-6 Chunking algorithm (normative)

Input: object bytes `D` of length `n`. Output: chunk lengths `L_0, L_1, …` with sum `n`.

```
a = 0
while a < n:
    r = n - a
    L = none
    for l in MIN_CHUNK ..= min(MAX_CHUNK - 1, r):     ; candidate chunk length
        if cut( D[a+l-64 .. a+l] ):                    ; the 64 bytes ending at the candidate cut
            L = l; break
    if L is none: L = min(r, MAX_CHUNK)
    emit L; a = a + L
```

- C-6.1 **Cut position.** A cut at length `l` means the chunk is `D[a .. a+l]`: the cut is after
  byte `a + l − 1`, and the window is the last 64 bytes of that chunk.
- C-6.2 **Minimum.** Candidate lengths start at exactly `MIN_CHUNK`, so the shortest
  content-defined chunk is 262,144 B. "No cut is tested in the first 256 KiB" means no length
  `< 262,144` is tested. Implementations MUST NOT hash or encrypt anything for windows ending
  before `a + MIN_CHUNK`. Because `MIN_CHUNK ≥ 64`, every tested window lies inside the current
  chunk. The window therefore never needs bytes from the previous chunk, and whether state
  "resets" is unobservable. Implementations restart the rolling state at chunk byte
  `MIN_CHUNK − 64` (C-7.1).
- C-6.3 **Maximum.** If no candidate in `[MIN_CHUNK, MAX_CHUNK − 1]` cuts, the chunk is
  `MAX_CHUNK` bytes (forced). Length `MAX_CHUNK` is never tested.
- C-6.4 **End of input.** The last chunk is whatever remains, `1 ≤ L ≤ MAX_CHUNK`, and may be
  shorter than `MIN_CHUNK`. Testing `l = r` is harmless (it ends the chunk where the data ends
  anyway), so a streaming implementation that does not know `n` in advance gives identical
  output.
- C-6.5 **Small objects.** If `n ≤ MIN_CHUNK` the object is one chunk of `n` bytes (spec 5.1).
  Objects with `n ≤ INLINE_MAX` are stored inline instead (C-11.3), so data chunks always have
  `len ≥ 1`. When the reference writer chunks, `len ≥ 4096` for the only chunk of a one-chunk
  object.
- C-6.6 **Expected sizes** (random data, verified by simulation over 4 GiB): mean
  `MIN + 2^20·(1 − e^{−3.75}) ≈ 1.226 MiB`; forced cuts `e^{−3.75} ≈ 2.35%`. The spec's "average
  near 1 MiB" is approximate (C-18.4).
- C-6.7 **Determinism.** Chunk boundaries depend only on `DK` and `D`. They do not depend on
  write sizes, the platform, or the batch size of C-7.2. Inserting or deleting bytes changes only
  boundaries until the first cut whose 64-byte window and preceding-cut distance are unaffected
  (standard CDC resynchronization).

---

## C-7 Performance strategy

- C-7.1 **Skip.** At the start of each chunk, skip `MIN_CHUNK − 64` bytes with no work (just
  buffer them). Set `A_a = A_b = 0`. Roll in the next 63 bytes with `b_old = 0`, with no test.
  Then, for each further byte, roll (with `b_old` = the byte 64 positions earlier, or 0 while that
  falls before the restart point) and test. About 20% of input bytes (`0.25/1.226`) are never
  hashed. The chunker makes about 0.8 AES calls per input byte, not 1.
- C-7.2 **Batching.** Compute `(h_a, h_b)` for up to 64 consecutive positions into a block array.
  Encrypt them with one `BlockCipherEncrypt::encrypt_blocks` call so that AES-NI/ARMv8 pipelines
  8 blocks and the soft fixslice backend processes 4 at a time. Then scan for the first cut. Work
  past a cut inside a batch (≤ 63 blocks per chunk) is discarded. Results MUST equal the
  unbatched algorithm.
- C-7.3 **Backends.** Crate `aes = 0.9.4` selects AES-NI (x86/x86-64) or ARMv8 crypto
  extensions at runtime (no `unsafe` in our crate) and otherwise uses the constant-time
  fixslice soft backend. That is the backend on `wasm32`, where `cpubits` already selects 64-bit
  fixslice. Workspace MUST NOT set `aes_compact` or `aes_backend="soft"`.
- C-7.4 **Measured** (scratch prototype of exactly C-4/C-5/C-6/C-7; AMD Ryzen 9 9950X; wasm
  under Node/V8):

  | Path | Native, generic build | Native, `target-cpu=native` | wasm32 |
  | --- | --- | --- | --- |
  | Two Toeplitz hashes, per tested byte | 153 MB/s | 266 MB/s | ~100 MB/s |
  | AES-256, 1 block per tested byte | 749 MB/s | 1,790 MB/s | ~17 MB/s |
  | Whole chunker (incl. skip) | 162 MB/s | 192 MB/s | ~20 MB/s |

  The native chunker is above typical upload bandwidth. Web clients are AES-bound at about
  20 MB/s, so a 1 GB file takes about 50 s. Hosts SHOULD run object writing off the UI thread
  (e.g. a Web Worker); the crate itself stays single-threaded. The spec's "roughly half the
  throughput of FastCDC" is optimistic (C-18.5).
- C-7.5 Side channels. AES is constant-time on all backends. Toeplitz table lookups are indexed
  by plaintext bytes, not key bits; the table contents are secret but the access pattern reveals
  only data to a co-resident local attacker. This is acceptable on clients. The cut branch reveals
  cut positions, which the server learns anyway.

---

## C-8 Ciphertext container (all chunks, manifests and sub-manifests)

Every blob this crate uploads, whether a data chunk, root manifest or sub-manifest, is a
container:

- C-8.1 **Frame.** For payload `P` (always `|P| ≥ 1`: data chunks have `len ≥ 1`, and manifest
  bodies are at least 7 bytes) and
  `L = 4 + |P|`: `frame = u32_le(|P|) || P || zeros`, total length `F = Padme(L)`.
  `Padme` is crypto.md's. For `L ≥ 4` it is the spec 5.2 formula
  (`E = floor(log2 L)`, `S = floor(log2 E) + 1`, `mask = (1 << (E − S)) − 1`,
  `Padme(L) = (L + mask) & !mask`). Frames always have `L ≥ 4`, so the formula's undefined
  `L < 4` cases never arise (C-18.8).
- C-8.2 **Segments.** `nseg = ceil(F / 65536)` (≥ 1). Segment `i` is
  `frame[i·65536 .. min((i+1)·65536, F)]`. Segments `0..nseg−1` are full and the last has
  1 to 65,536 bytes.
- C-8.3 **Header.** `hdr = [CONTAINER_VERSION = 0x01, suite = 0x01]`.
- C-8.4 **Sealing.** `ct_i = XChaCha20-Poly1305-Seal(key, nonce_i, ad = hdr, segment_i)` where
  `nonce_i = prefix19 || u32_be(i) || flag`, `flag = 0x01` if `i = nseg − 1` else `0x00`
  (24 bytes; RustCrypto `StreamBE32` layout). `ct_i` is the segment ciphertext followed by its
  16-byte tag. Container `= hdr || ct_0 || … || ct_{nseg−1}`. This is exactly crypto.md C-9.2
  STREAM with `P = prefix19`, `AD = hdr`, and crypto.md C-9.2 is the only normative definition of
  the nonce. The `container` module MUST call `fsync_crypto::stream::seal` and
  `fsync_crypto::stream::open_segment` (crypto.md C-26) and MUST NOT implement its own
  STREAM or nonce construction. Binding `hdr` as associated data lets a reader of a segment range
  (which does not receive the header, C-10) still authenticate version and suite.
- C-8.5 **Length.** `container_len(|P|) = 2 + F + 16·nseg`. Examples:
  `container_len(1) = 23`, `container_len(262_144) = 270_418`,
  `container_len(4_194_304) = 4_326_434` (= API `max_chunk_bytes`, which confirms the 2-byte header,
  64 KiB plaintext segments and Padmé frame).
- C-8.6 **ID.** `chunk_id = HASH("fsync chunk id v1" || container)` (spec 5.2 step 4).
  `manifest_id` and sub-manifest IDs are computed identically (spec 5.3 "stored as a chunk").
- C-8.7 **Shape check** (keyless, client-side). A length `C` is a valid container length
  iff `C ≥ 23`, writing `C − 2 = q·65552 + rem`:
  if `rem = 0` then `nseg = q ≥ 1` and the last segment is full; else `rem ≥ 17` and `nseg = q + 1`.
  Then `F = C − 2 − 16·nseg`, and `F ≥ 5` and `Padme(F) = F`. Every Padmé output is a fixed
  point, checked for all `L < 2^20`. Not every stored chunk is a container: the `CheckpointRoot`
  object (prolly-tree.md PT-8.2, `0x01 || suite || nonce || AEAD`, no Padmé frame) is a valid
  chunk that fails this check. Therefore the server MUST NOT reject an upload because of its
  container shape or header bytes. It rejects only on `chunk_id` mismatch and on length
  `> max_chunk_bytes` (server.md, S-1). Clients use `shape` when they open a container whose
  payload length they do not know (C-12.5, C-16.3).
- C-8.8 **Opening** (reader MUST): check header `= (0x01, 0x01)` (and suite ≥ the space's minimum
  suite); check the length against the expected `container_len` (C-9.4); verify every segment tag
  with the correct `last` flag; check `u32_le(frame[0..4])` equals the expected payload length;
  check that every padding byte is zero. Any failure is an error. Partial plaintext MUST NOT be
  released before its own segment's tag verifies.

---

## C-9 Data chunks (spec 5.2)

For chunk bytes `data` (`1 ≤ len ≤ MAX_CHUNK`), under the space's `DK`:

```
h      = MAC(DK, "fsync chunk v1" || data)          ; 32 B
CK     = KDF(DK, "fsync chunk key v1" || h)         ; 32 B
prefix = h[0..19]                                        ; 19 B
container = seal(CK, prefix, data)                       ; C-8
chunk_id  = HASH("fsync chunk id v1" || container)
ref = ChunkRef { id: chunk_id, key: CK, nonce: prefix, len: len(data) }
```

- C-9.1 Deterministic: same DK and same `data` give the same container and ID wherever the bytes
  sit (spec 5.2). Key and nonce are both functions of `h`, so a (key, nonce) pair never covers two
  different plaintexts unless the MAC collides.
- C-9.2 The reader needs the nonce prefix but holds only the manifest. CK cannot be inverted to
  `h`, and DK may belong to another space. So the manifest's `ChunkRef` carries the 19-byte prefix
  (C-11.2, C-18.1).
- C-9.3 Readers MUST NOT require DK to read; everything they need is in the `ChunkRef`.
- C-9.4 **Reader checks for a full chunk:** `|container| = container_len(ref.len)`; C-8.8 with
  key `ref.key`, prefix `ref.nonce`; `HASH(ctx || container) = ref.id` (MUST; cheap and pins the
  server's answer to the manifest).

---

## C-10 Segment-range reads (spec 10.3, API `POST …/chunks/read`)

- C-10.1 Segment-range serving applies only when a request gives segment bounds. A request with
  no bounds returns the whole stored object, whatever its shape (container or not, C-8.7), which
  the client can hash against `chunk_id`. For a request with bounds on an object of stored
  length `C`, the server computes `nseg = ceil((C − 2) / 65552)` by arithmetic only, with no
  shape validation (for a valid container this equals the C-8.7 `nseg`). With
  `first_segment = f`, `last_segment = l` (a missing one defaults to `0` or `nseg − 1`), it MUST
  require `f ≤ l < nseg` (else `invalid_request`) and return exactly `object[start .. end]` with

  ```
  start = 0                         if f = 0          ; includes the 2-byte header
        = 2 + f·65552               otherwise
  end   = min(2 + (l+1)·65552, C)
  ```

  The single definition is `fsync_proto::storage::segment_byte_range(container_len, first,
  last)` with the constants `fsync_proto::storage::{SEG = 65_552, HEADER = 2}` (C-10.5).
  The server (which does not depend on this crate, server.md S-1.1) calls it for S-10.6.5, and
  this crate re-exports it as `fsync_chunk::container::segment_byte_range`.
- C-10.2 The client derives `nseg`, `F` and the expected byte count from `ref.len` alone. It MUST
  check that the response length equals `end − start`. It opens each segment `i ∈ [f, l]` with
  `nonce_i` and `last = (i = nseg − 1)` and `ad = (0x01, 0x01)`. If `f = 0` it MUST check the
  header bytes and the `u32_le` length prefix. Padding bytes it receives MUST be zero.
- C-10.3 Data offset mapping: data byte `d` is frame byte `d + 4`, so segment `i` holds data bytes
  `[max(0, i·65536 − 4), min((i+1)·65536 − 4, len))`. To read data range `[x, y)` of a chunk
  (`y > x`) request `f = (x + 4) / 65536`, `l = (y + 3) / 65536` (integer division).
- C-10.4 Segment reads cannot check `chunk_id`; the AEAD tags under the manifest's key provide
  integrity (spec 10.3 step 5).
- C-10.5 **Owner of the range arithmetic.** C-10.1 is wire-visible and computed by both server
  and client, so it lives in `fsync-proto` (a dependency of both), not in this crate:

  ```rust
  // fsync_proto::storage
  pub const SEG: u64 = 65_552;    // 64 KiB plaintext segment + 16 B tag (= SEGMENT + TAG)
  pub const HEADER: u64 = 2;      // container header (version, suite)
  /// C-10.1. A missing `first` defaults to 0 and a missing `last` to `nseg - 1`, where
  /// `nseg = ceil((container_len - HEADER) / SEG)` (0 when `container_len <= HEADER`).
  /// `None` (map to `invalid_request`) unless `first <= last < nseg`.
  pub fn segment_byte_range(container_len: u64, first: Option<u32>, last: Option<u32>)
      -> Option<core::ops::Range<u64>>;
  ```

  Its only test vector set is C-17.2 `segment_ranges`, which proto's tests and this crate's
  tests both check. `consts::HEADER` here is the same value; a test asserts
  `consts::SEGMENT + consts::TAG == storage::SEG` and `consts::HEADER == storage::HEADER`.

---

## C-11 Manifest body (spec 5.3)

### C-11.1 CDDL (deterministic CBOR per encoding.md; all structures are arrays)

```cddl
manifest = [
  format:     1,
  size:       uint,                 ; total plaintext bytes of the object (u64)
  media_type: tstr / null,          ; UTF-8, 1..=255 bytes when present
  content:    inline / chunks / subs,
]
inline = [0, data: bstr]             ; |data| = size <= 4095
chunks = [1, refs: [+ chunk_ref]]    ; 1..=40000 refs, in object order
subs   = [2, subs: [2* sub_ref]]     ; 2..=40000, in object order

chunk_ref = [
  id:    bstr .size 32,             ; chunk_id
  key:   bstr .size 32,             ; CK
  nonce: bstr .size 19,             ; h[0..19]
  len:   uint,                      ; data bytes, 1..=4194304
]

sub_ref = [
  id:    bstr .size 32,             ; sub-manifest container ID
  key:   bstr .size 32,             ; sub-manifest key (C-12.2)
  nonce: bstr .size 19,             ; sub-manifest nonce prefix (C-12.2)
  len:   uint,                      ; sub-manifest body bytes, 1..=4128764
  size:  uint,                      ; object bytes covered by this sub-manifest
]

sub_manifest = [
  format: 1,
  refs:   [+ chunk_ref],            ; 1..=40000
]
```

- C-11.2 `chunk_ref.nonce` is an addition to the spec's "chunk_id, CK and data length" (C-18.1).
- C-11.3 **Content choice (writer rule; exact, for byte-identical output).** `size ≤ 4095` gives
  `inline` (an empty object is `[0, h'']`). Otherwise, with `N` data chunks from C-6,
  `N ≤ 40000` gives `chunks`, and `N > 40000` gives `subs`. Sub-manifest `k` holds refs
  `[40000·k, min(40000·(k+1), N))`; every sub-manifest except the last has exactly 40,000 refs.
  The two manifest kinds have different array lengths (4 and 2), so neither parses as the other.
- C-11.4 **media_type** is the content's media type (RFC 6838 `type/subtype[;params]`) or `null`.
  Writers SHOULD lowercase type and subtype. The version op's `ct` also carries a media type
  (spec 8.1); that one is authoritative for display (C-18.10).
- C-11.5 **Reader validation (MUST; reject the manifest as faulty on failure):**
  1. The body decodes as deterministic CBOR and re-encodes to the identical bytes (encoding.md).
     No trailing bytes. `tstr` is valid UTF-8.
  2. `format = 1`; the content tag is 0, 1 or 2; the array lengths are exact.
  3. inline: `|data| = size ≤ 4095`.
  4. chunks: `1 ≤ count ≤ 40000`; each `1 ≤ len ≤ 4194304`; `Σ len = size`; `size ≥ 1`.
  5. subs: `2 ≤ count ≤ 40000`; each `1 ≤ sub.len ≤ 4128764`; `Σ sub.size = size`; each opened
     sub-manifest passes 1, 2 and 4 with `Σ len = sub.size`. Every sub except the last has
     exactly 40,000 refs.
  6. `media_type` is absent (null) or 1..=255 bytes.

  Readers MUST NOT reject chunks shorter than `MIN_CHUNK` (they cannot check cut points without
  the writer's DK). The `edges_hash` check (C-14) is in addition to these checks.

---

## C-12 Manifest encryption and storage

The body (C-11) is the container payload (C-8): the same frame, Padmé, segments, header and
`chunk_id`. A manifest is never content-defined-chunked; one manifest is exactly one container.

- C-12.1 **Root manifest.** `RK = KDF(FK, "fsync manifest key v1")`, nonce
  `prefix = 19 zero bytes`, `root = seal(RK, 0^19, body)`, and `manifest_id = chunk_id(root)`.
  The zero prefix is safe because RK is used for exactly one plaintext. Writers MUST generate a
  fresh random FK (crypto RNG, 32 B) for every root manifest they build and MUST NOT seal two
  different bodies under one FK. Re-sealing the identical body (a retry) is harmless because it
  gives identical bytes. Restore, rewrap and move reuse an FK only together with its existing
  manifest (spec 8.3, 4.4, 7.5).
- C-12.2 **Sub-manifests** (synthetic-IV style, safe even if bodies repeat):

  ```
  hs     = MAC(FK, "fsync manifest sub v1" || sub_body)
  SK     = KDF(FK, "fsync manifest sub key v1" || hs)
  prefix = hs[0..19]
  sub    = seal(SK, prefix, sub_body);   sub_id = chunk_id(sub)
  sub_ref = [sub_id, SK, prefix, |sub_body|, Σ ref.len]
  ```

  Keys still "derive from FK" (spec 5.3). The root carries `SK` and the prefix, as for data
  chunks, so readers in any space need only FK.
- C-12.3 Manifests carry no node, space or epoch data (spec 5.3). Data chunk keys come from the
  origin space's DK, but readers use the keys stored in the manifest, so a manifest is readable
  from any space that holds FK.
- C-12.4 The writer uploads every data chunk, every sub-manifest and the root with
  `PUT …/chunks` as ordinary chunks (`locality` = node tag; client.md).
- C-12.5 **Reader procedure** (MUST): fetch the container `manifest_id` (C-19 S-3) and check
  `chunk_id = manifest_id`. Open it with `RK` and `0^19` (C-8.8, expected length from its own
  shape; there is no external length). Decode and validate (C-11.5). For `subs`, fetch each
  `sub.id`, check `chunk_id`, check `|container| = container_len(sub.len)`, open with
  `(sub.key, sub.nonce)`, then validate. Recompute the edge list and `edges_hash` (C-14) and
  compare with the version op's. On mismatch, flag a faulty or malicious writer (spec 5.3).

---

## C-13 Limits and splitting

- C-13.1 "A manifest is at most 4 MiB" applies to the container (what the server stores and
  the size `max_manifest_bytes` describes): `container_len(|body|) ≤ 4_194_304`. This holds iff
  `|body| ≤ 4_128_764` (max frame 4,128,768 = 63 full segments). Writers MUST NOT produce more.
  Readers MUST reject a larger root or sub container.
- C-13.2 `MAX_REFS = 40_000` guarantees C-13.1 by construction. The worst-case `chunk_ref` is
  94 B (1 + 34 + 34 + 20 + 5) and the worst-case `sub_ref` is 103 B, so a full root plus header is
  under 4.13 MB (≈ 3.80 MB container). One manifest covers up to 40,000 × 4 MiB = 156 GiB, about
  48 GiB at the average chunk size. Two levels could address 1.6·10^9 chunks (6.1 PiB), but the
  edge list caps objects first, and deeper nesting is not defined.
  Writers MUST fail with `TooLarge` when the edge list (C-14.1: distinct data-chunk IDs plus
  sub-manifest IDs) would exceed `MAX_EDGES = 16,777,216` entries, the server's limit (server.md
  S-9.4.2 step 5). That allows at most 16,776,796 distinct data chunks (plus 420 subs), about
  20 TiB at the average chunk size and 64 TiB at most. `ObjectWriter` checks this as each edge is
  appended, so it fails before uploading the edge registration (and before the root is sealed),
  not at it.

---

## C-14 Edge list and `edges_hash` (spec 5.3, 10.4)

- C-14.1 **Edge list.** The edge list is the sequence of distinct 32-byte IDs produced by this
  traversal, keeping only the first occurrence of each ID:
  - `inline`: empty.
  - `chunks`: `refs[0].id, refs[1].id, …`.
  - `subs`: for each sub in order, `sub.id`, then that sub-manifest's `refs[*].id` in order.

  The root `manifest_id` itself is not in the list. Data chunks reached through sub-manifests are
  in the list, because spec 10.3 requires "an edge to each chunk" read under `manifest_id`.
  Duplicates are removed because the server's edge set (`(manifest_id, "edge", chunk_id)`)
  has set semantics, and repeated content (e.g. two identical 4 MiB runs) would otherwise
  double-count refcounts.
- C-14.2 **Encoding.** `edges_hash = HASH("fsync edges v1" || id_0 || id_1 || … || id_{k−1})`,
  the raw concatenation of the 32-byte IDs with no count and no CBOR. This is injective because
  the items are fixed-width and the context is fixed. The empty list hashes the context string
  alone. The API sends the same list as hex strings in `offset` order, and the server rebuilds the
  same concatenation.
- C-14.3 Readers recompute the list from the decrypted manifest(s) by C-14.1, which is fully
  determined by the manifest, so any two implementations agree.

---

## C-15 Object write and read flows (informative summary for client.md)

- C-15.1 Write: `ObjectWriter::new(space, fk)`, then `write` until the input is exhausted
  (sealed data chunks and sub-manifests stream out), then `finish(media_type)` gives the root
  container, `manifest_id`, edge list, `edges_hash` and `size`. The client asks `have` for all
  IDs (root included), reserves `Σ container_len` of the missing ones, uploads, registers edges,
  and appends the `version` op.
- C-15.2 Read: open the manifest (C-12.5), plan the reads with `plan_range` (C-16), request whole
  chunks or segment ranges (C-10), and open them.

---

## C-16 Public Rust API of `fsync-chunk`

Crate metadata: edition 2024, `#![forbid(unsafe_code)]`, `no threads`, builds on
`wasm32-unknown-unknown`.

Dependencies (workspace):
`fsync-crypto` (`hash::{mac, kdf, kdf_xof, hash}`, `stream::{seal, open_segment,
segment_count, sealed_len}`, `pad::padme`, `ctx`, and every secret key type from
`fsync_crypto::secret`), `fsync-proto` (deterministic CBOR codec; `ChunkId` and
`ManifestId` from `fsync_proto::ids`; `storage::{segment_byte_range, SEG, HEADER}`, C-10.5),
`aes = { version = "0.9.4", features = ["zeroize"] }`, `blake3 = "1.8.9"` (test-data generator
of C-17 only; no protocol hashing or key derivation),
`zeroize = { version = "1.9.2", features = ["derive"] }`, `thiserror = "2.0.21"`.
Dev: `serde_json = "1.0.157"`, `hex = "0.4.3"` (vectors).

Type sources (normative): secret keys come only from `fsync_crypto::secret`
(`DedupKey`, `FileKey`, `ChunkKey`, `AeadKey`); this crate defines no key newtype of its own.
`ChunkId` and `ManifestId` come only from `fsync_proto::ids`; this crate uses and
re-exports them and does not define its own.

```rust
use fsync_crypto::secret::{AeadKey, ChunkKey, DedupKey, FileKey};
use fsync_proto::ids::{ChunkId, ManifestId};
pub use fsync_proto::ids::{ChunkId, ManifestId};   // re-export for callers

pub mod consts { /* C-2.1 */ }

// ---- keys ----------------------------------------------------------------
/// DK-derived chunking material (C-3). Secret; zeroized on drop; Debug redacts.
/// Callers (client, fsync-prolly / fsync-tree) cache one Arc per DK.
pub struct SpaceChunking { /* DedupKey, Toeplitz tables a/b, Aes256 */ }
impl SpaceChunking {
    pub fn new(dk: &DedupKey) -> std::sync::Arc<SpaceChunking>;
    /// C-4.1 + C-5, for tests and vectors.
    pub fn window_hashes(&self, window: &[u8; 64]) -> (u64, u64);
    pub fn cut_decision(&self, window: &[u8; 64]) -> bool;
}

// ---- boundaries only -------------------------------------------------------
/// Streaming boundary finder (C-6/C-7). Keeps a 64-byte history; never buffers data.
pub struct Chunker { /* Arc<SpaceChunking>, bytes_in_chunk, ring[64], a[9], b[9] */ }
impl Chunker {
    pub fn new(keys: std::sync::Arc<SpaceChunking>) -> Self;
    /// Continue the current chunk with `input`. `Some(n)`: the chunk ends after
    /// `input[..n]` (n >= 1) and the chunker has reset; call again with `input[n..]`.
    /// `None`: all of `input` belongs to the current chunk.
    pub fn next_cut(&mut self, input: &[u8]) -> Option<usize>;
    /// Bytes in the current (unterminated) chunk.
    pub fn pending(&self) -> u64;
}
/// Convenience: all chunk lengths of `data` (C-6).
pub fn chunk_lengths(keys: &SpaceChunking, data: &[u8]) -> Vec<u32>;

// ---- container (C-8, C-10) -------------------------------------------------
pub mod container {
    pub fn container_len(payload_len: u64) -> u64;
    pub struct Shape { pub nseg: u32, pub frame_len: u64 }
    /// Keyless shape check (C-8.7), for clients (the server never checks shape).
    pub fn shape(container_len: u64) -> Result<Shape, ShapeError>;
    /// C-10.1/C-10.5: re-export; the definition is in fsync-proto (server uses it there).
    pub use fsync_proto::storage::{segment_byte_range, SEG};
    /// C-10.3: segments needed for data bytes [x, y) of a chunk of `len` data bytes.
    pub fn segments_for(len: u32, x: u32, y: u32) -> (u32, u32);
    /// Frame + header around fsync_crypto::stream::seal(key, prefix, ad = hdr, frame) (C-8.4).
    pub fn seal(key: &AeadKey, prefix: &[u8; 19], payload: &[u8]) -> Vec<u8>;
    /// Opens segment by segment with fsync_crypto::stream::open_segment (C-8.8).
    /// `None` = payload length unknown: taken from shape() and the frame prefix (C-16.3).
    pub fn open(key: &AeadKey, prefix: &[u8; 19], expected_payload_len: Option<u64>,
                container: &[u8]) -> Result<Vec<u8>, ChunkError>;
}
/// HASH("fsync chunk id v1" || container) (C-8.6); wraps fsync_crypto::chunk::chunk_id.
pub fn chunk_id(container: &[u8]) -> ChunkId;

// ---- data chunks (C-9) -----------------------------------------------------
/// `key` is crypto's ChunkKey (zeroizes on drop, Debug redacts).
#[derive(Clone)]
pub struct ChunkRef { pub id: ChunkId, pub key: ChunkKey, pub nonce: [u8; 19], pub len: u32 }
pub struct SealedChunk { pub id: ChunkId, pub container: Vec<u8> }
pub fn seal_data_chunk(space: &SpaceChunking, data: &[u8]) -> Result<(ChunkRef, SealedChunk), ChunkError>;
pub fn open_data_chunk(r: &ChunkRef, container: &[u8]) -> Result<Vec<u8>, ChunkError>;
/// For references that carry (id, key, nonce) but no length, e.g. a Prolly PageRef (C-16.3).
pub fn open_data_chunk_unsized(id: &ChunkId, key: &ChunkKey, nonce: &[u8; 19], container: &[u8])
    -> Result<Vec<u8>, ChunkError>;
/// Opens bytes returned for segments [first, last] (C-10.2); returns (data_offset, data).
pub fn open_data_segments(r: &ChunkRef, first: u32, last: u32, bytes: &[u8])
    -> Result<(u64, Vec<u8>), ChunkError>;

// ---- manifests (C-11..C-14) ------------------------------------------------
pub enum Content { Inline(Vec<u8>), Chunks(Vec<ChunkRef>), Subs(Vec<SubRef>) }
pub struct Manifest { pub size: u64, pub media_type: Option<String>, pub content: Content }
#[derive(Clone)]
pub struct SubRef { pub id: ChunkId, pub key: ChunkKey, pub nonce: [u8; 19], pub len: u32, pub size: u64 }
pub struct SubManifest { pub refs: Vec<ChunkRef> }
impl Manifest {
    pub fn encode(&self) -> Vec<u8>;                                   // C-11.1
    pub fn decode(body: &[u8]) -> Result<Self, ManifestError>;          // C-11.5 steps 1-4, 6
    pub fn seal_root(&self, fk: &FileKey) -> Result<SealedChunk, ManifestError>; // C-12.1
    pub fn open_root(fk: &FileKey, id: &ManifestId, container: &[u8]) -> Result<Self, ManifestError>;
}
impl SubManifest {
    pub fn encode(&self) -> Vec<u8>;
    pub fn decode(body: &[u8]) -> Result<Self, ManifestError>;
    pub fn seal(&self, fk: &FileKey) -> Result<(SubRef, SealedChunk), ManifestError>; // C-12.2
    pub fn open(r: &SubRef, container: &[u8]) -> Result<Self, ManifestError>;
}
/// C-14.1. `subs` must be the opened sub-manifests in order (empty unless Content::Subs).
pub fn edge_list(m: &Manifest, subs: &[SubManifest]) -> Result<Vec<ChunkId>, ManifestError>;
/// C-14.2.
pub fn edges_hash(edges: &[ChunkId]) -> [u8; 32];
/// Full C-11.5 validation including sub-manifest structure.
pub fn validate(m: &Manifest, subs: &[SubManifest]) -> Result<(), ManifestError>;

// ---- streaming writer (C-15) ----------------------------------------------
pub struct ObjectWriter { /* Arc<SpaceChunking>, FileKey, Chunker, chunk buffer (<= 4 MiB),
                              pending refs, sealed sub refs, edge list + seen set, size */ }
pub struct WriteProgress { pub consumed: usize, pub sealed: Vec<SealedChunk> } // 0..=2 items
pub struct FinishedObject {
    pub sealed: Vec<SealedChunk>,   // remaining data chunk / last sub-manifest / root (root last)
    pub manifest_id: ManifestId,
    pub manifest: Manifest,
    pub edges: Vec<ChunkId>,
    pub edges_hash: [u8; 32],
    pub size: u64,
}
impl ObjectWriter {
    pub fn new(space: std::sync::Arc<SpaceChunking>, fk: FileKey) -> Self;
    /// Consumes a prefix of `input`, stopping after at most one chunk boundary, so the caller
    /// controls memory (at most one unsealed chunk plus returned containers).
    pub fn write(&mut self, input: &[u8]) -> Result<WriteProgress, ChunkError>;
    pub fn finish(self, media_type: Option<String>) -> Result<FinishedObject, ChunkError>;
}

// ---- read planning ---------------------------------------------------------
pub struct ReadSpan { pub chunk: usize, pub id: ChunkId, pub first_segment: u32,
                      pub last_segment: u32, pub skip: u32, pub take: u32 }
/// Map object byte range to per-chunk segment requests (C-10.3). `refs` = the object's
/// chunk refs in order (concatenated across sub-manifests).
pub fn plan_range(refs: &[ChunkRef], range: core::ops::Range<u64>) -> Vec<ReadSpan>;

#[derive(Debug, thiserror::Error)]
pub enum ChunkError { Empty, TooLarge, BadHeader, BadShape, LengthMismatch, Auth { segment: u32 },
                      NonZeroPadding, IdMismatch, Manifest(#[from] ManifestError) }
#[derive(Debug, thiserror::Error)]
pub enum ManifestError { Cbor, NonCanonical, Format, Limits, SizeMismatch, InlineTooLarge,
                         SubStructure, TooLarge, Container(Box<ChunkError>), IdMismatch }
```

- C-16.1 `ObjectWriter` behaviour: data is buffered until `Chunker` reports a cut, then the chunk
  is sealed (C-9). When pending refs reach 40,001, refs `[0, 40000)` are sealed as the next
  sub-manifest and emitted, and their IDs are appended to the edge list (sub ID first). At
  `finish`: `size ≤ 4095` gives inline. No chunk can be sealed before `MIN_CHUNK` bytes, so
  this choice never conflicts. With no subs, the result is `chunks`; with subs, the remaining
  refs are sealed as the last sub and the result is `subs`. The root is sealed last. Appending
  an edge that would make the edge list longer than `MAX_EDGES` fails with
  `ChunkError::TooLarge` (C-13.2).
- C-16.2 Key material is held only in `fsync_crypto::secret` types, which zeroize on drop
  and redact in `Debug`; `ChunkRef`, `SubRef` and `SpaceChunking` therefore zeroize their keys on
  drop, and their own `Debug` impls redact keys. No API takes generics at the edge; every
  output is owned. `container::seal/open` take `AeadKey`; callers holding a `ChunkKey` pass
  `ck.as_aead_key()` (crypto.md C-26 `chunk`).
- C-16.3 `open_data_chunk_unsized` (and `container::open` with `None`) is for references without
  a length. It checks, in order: `chunk_id(container) = id`; `container::shape(|container|)`
  succeeds (C-8.7); header `= (0x01, 0x01)`; every segment tag (C-8.8); with `len =
  u32_le(frame[0..4])`, `1 ≤ len ≤ MAX_CHUNK` and `container_len(len) = |container|`; padding
  bytes are zero. Any failure is an error. The `chunk_id` check is what pins the content, so it
  is MUST here (C-9.4 also requires it for sized refs).
- C-16.4 **Prolly pages** (prolly-tree.md PT-3.5/PT-3.7/PT-9). Pages are sealed only with
  `seal_data_chunk(&SpaceChunking, page_plaintext)` and opened only with
  `open_data_chunk_unsized(id, ck, nonce, container)` (C-16.3). So a page
  is a data chunk under DK: `h`, `CK`, nonce prefix `h[0..19]` and `chunk_id` exactly as C-9.
  The tree builds `PageRef = [chunk_id, ck, nonce]` (CBOR `[bstr .size 32, bstr .size 32,
  bstr .size 19]`) from the returned `ChunkRef` (`id`, `key`, `nonce`) and drops `len`. The tree
  crate caches one `Arc<SpaceChunking>` per DK. Page sizes are always within `1..=MAX_CHUNK`.

---

## C-17 Test vectors (generated by tests in `fsync-chunk`, checked on every run)

Generator for test data: `tv(label, n)` = the first `n` bytes of
`blake3::Hasher::new().update(label.as_bytes()).finalize_xof()` (test-only, not a protocol hash).
Fixed keys: `DK = 00 01 … 1f`, `FK = 40 41 … 5f` (32 bytes each, byte `i` = start + i).

- C-17.1 `testvectors/chunker.json`:
  - `derived`: `TK_a` (72 B), `TK_b` (72 B), `K_aes` (32 B), hex, per C-3.
  - `windows`: for windows `00×64`, `ff×64`, `00 01 … 3f`, `tv("fsync tv window", 64)`, and the
    first cutting window found in `tv("fsync tv random 20MiB", 20 MiB)`: give `h_a`, `h_b`
    (16 hex digits, big-endian display of the u64), `aes_out` (32 hex digits, the 16-byte block),
    and `cut`.
  - `streams`: each with `label`, `len`, `blake3` of the data, and `chunk_lengths`:
    `tv("fsync tv random 20MiB", 20_971_520)`; `00×20_971_520`;
    `tv("fsync tv random 100KiB", 102_400)` → `[102400]`;
    `tv("fsync tv min+1", 262_145)`;
    `tv("fsync tv random 20MiB", …)` with one byte `0x5a` inserted at offset 5,000,000.
  - A test asserts that streaming (`Chunker` fed in pieces of 1, 63, 4096 and 1,000,003 bytes)
    gives the same lengths.
- C-17.2 `testvectors/chunk-format.json`:
  - `padme`: `L → Padme(L)` for `L ∈ {4, 5, 8, 63, 64, 65, 104, 1004, 4096, 4100, 65535, 65536, 65537,
    100004, 200004, 262148, 1048580, 3158077, 4194308}`. Expected values:
    4, 5, 8, 64, 64, 72, 104, 1024, 4096, 4352, 65536, 65536, 67584, 100352, 200704, 270336,
    1081344, 3211264, 4325376.
  - `chunks`: for `n ∈ {1, 59, 60, 61, 4092, 4096, 65531, 65532, 65533, 200000, 262144, 4194304}`,
    with data `tv("fsync tv chunk", n)` under DK: `h`, `ck`, `nonce`, `frame_len`, `nseg`,
    `container_len` (expected 23, 82, 82, 90, 4114, 4370, 65554, 65554, 67618, 200770, 270418,
    4326434), `container` (full hex if `container_len ≤ 4114`, else `container_blake3`), and
    `chunk_id`.
  - `segment_ranges` for the `n = 200000` chunk (`nseg = 4`, `container_len = 200770`):
    `(f, l) → (start, end)` for `(0,0)`, `(1,2)`, `(3,3)`, `(0,3)`, `(none,none)` (= `(0,3)`),
    `(2,none)` (= `(2,3)`), and `invalid` for `(2,1)` and `(0,4)`; plus `segments_for` cases
    `(x, y)`. This is the only vector set for `fsync_proto::storage::segment_byte_range`
    (C-10.5); the proto and chunker test suites both check it.
  - `shape`: valid and invalid container lengths: 22 invalid; 23 valid; `2 + 65552 + 16`
    invalid (`rem = 16`); 4,326,434 valid; 4,326,435 invalid.
- C-17.3 `testvectors/manifest.json` (under FK):
  - empty object (`size 0`, `media_type null`): `body` hex (expected `84 01 00 f6 82 00 40`),
    `container` hex, `manifest_id`, `edges []`, `edges_hash` (= HASH of the context alone).
  - inline `tv("fsync tv inline", 4095)`, media `"application/octet-stream"`.
  - the 20 MiB random stream under DK, media `"audio/flac"`: `body` hex, `manifest_id`, `edges`,
    `edges_hash`.
  - synthetic refs (no data, plain BLAKE3, test-only): ref `i` has `id = blake3(b"tv-id" || u32_le(i))`,
    `key = blake3(b"tv-key" || u32_le(i))`, `nonce = blake3(b"tv-nonce" || u32_le(i))[0..19]`,
    `len = 1_048_576`, except the last, which has `12_345`:
    - `dup`: chunks `[r0, r1, r0, r2]` gives the edge list `[r0, r1, r2]`.
    - `split`: 40,001 refs give `subs` with 2 sub-manifests (40,000 + 1). Record both `sub_id`s,
      `manifest_id`, `edges` count (40,003), and `edges_hash`.
  - `invalid` bodies with the expected error: non-shortest uint, `format = 2`, inline 4,096 bytes,
    empty `chunks`, `Σ len ≠ size`, `subs` with one entry, a non-last sub with 39,999 refs, and
    trailing bytes.
- C-17.4 All vectors use the C-3 derivation (`KDF_72`, no expand step) and the C-8.4 nonce
  layout `prefix19 || u32_be(i) || flag`. Any `chunker.json`, `chunk-format.json` or
  `manifest.json` produced from an earlier draft (seed/expand derivation or `u32_le` counter) is
  invalid and MUST be regenerated. `chunk-format.json` also carries one multi-segment case whose
  per-segment nonces are listed in hex, so the counter byte order is visible.

---

## C-18 Spec issues

1. **Chunk nonce is unrecoverable by readers.** In spec 5.2 the nonce is `h[0..19]` and nothing
   stores it. Spec 5.3 says the manifest carries only `chunk_id, CK, len`, and a reader without
   the origin space's DK cannot compute `h`. *Resolution:* `chunk_ref` also carries the 19-byte
   prefix (C-9.2, C-11.1), at 20 B per chunk. Deriving the nonce from CK instead would also be
   safe but contradicts 5.2 step 3, and the manifest change is the smaller deviation.
2. **Manifest encryption is underspecified.** The spec gives no nonce, and the root and
   sub-manifests share one FK. *Resolution:* C-12. The root uses `KDF(FK, manifest key)` with a
   zero prefix and a MUST that FKs are not reused across different bodies. Sub-manifests use a
   synthetic-IV derivation from FK.
3. **"Low 20 bits" and cut position are not defined bit-exactly**, nor is whether a cut at exactly
   256 KiB is allowed. *Resolution:* C-5.1 (little-endian) and C-6 (candidate lengths
   `[262144, 4194303]`, forced at 4194304).
4. **The average is not "near 1 MiB".** With a 2^-20 cut rate after a 256 KiB skip and a 4 MiB
   cap, the mean is 1.226 MiB (simulated: 1.225 MiB over 3,339 chunks). *Resolution:* keep the
   normative rule (20 bits). The 15.1 "average 1 MiB" is descriptive. If an exact 1 MiB mean is
   wanted, the spec should change the rule, not implementations.
5. **Cost claim.** "One AES call per byte, roughly half the throughput of FastCDC" is optimistic.
   Only positions past 256 KiB are evaluated (0.8 calls per byte). A literal random Toeplitz pair
   costs about as much as AES-NI. Measured: 160-190 MB/s native, about 20 MB/s on wasm (C-7.4).
   *Resolution:* none needed for correctness. Record the numbers in spec 5.1/16.
6. **"Toeplitz" vs "rolling".** A random-key Toeplitz hash over a sliding window does not roll in
   O(1) by "shifting the key". It needs a (window + output)-bit state (576 bits).
   *Resolution:* C-4.2 exact rolling form. The LFSR variant was rejected (C-4.4).
7. **STREAM nonce byte order** ("u32 segment index") and the last-flag encoding are unspecified.
   *Resolution (crypto.md C-9.2, normative):* `nonce_i = h[0..19] || u32_be(i) || flag`, flag
   byte `0x00`/`0x01` (RustCrypto `StreamBE32`). Associated data = the 2-byte header (C-8.4).
   An earlier draft of this document wrongly wrote `u32_le` and attributed it to crypto.md.
8. **Padmé is undefined for `L < 4`** (`log2 0`). This is irrelevant to frames (`L ≥ 4`) and left
   to crypto.md.
9. **Edge list content is underspecified:** order, duplicates, nested chunks of sub-manifests,
   whether the manifest's own ID is included, the empty list for inline objects, and the hash
   input encoding. *Resolution:* C-14.
10. **Media type is stored twice** (manifest 5.3 and version op `ct` 8.1). *Resolution:* keep both.
    The manifest's describes the content (shared across restores and spaces), and the version
    op's is authoritative for display.
11. **4 MiB manifest limit is ambiguous** (body or stored bytes). *Resolution:* the container,
    enforced through `MAX_REFS = 40_000` (C-13).
12. **Reading the manifest itself.** API `chunks/read` requires "an edge to each chunk", but the
    root manifest is not its own edge. *Resolution:* server.md must allow
    `chunk_id = manifest_id` in a read under that `manifest_id` (C-19 S-3).
13. **Segment-range response bytes are unspecified** (whether the header is included).
    *Resolution:* C-10.1.
14. **Threat-model gap** (C-1.5 item 2): within-space dedup is a confirmation-of-file oracle for
    a server that can inject files. Recommend listing it in spec 2.2.
15. **Child spaces and DK** (C-1.6): spec 7.5 does not say a promoted or child space gets a fresh
    DK. It MUST, or the invitee learns the parent's chunker and chunk keys (spec 2.3).
16. **No largest-object limit in the spec.** Neither spec 5.3 nor the API limits bound the edge
    list, but server.md S-9.4.2 step 5 rejects more than 16,777,216 edges. A writer following
    only the spec could build and upload an object that cannot be registered. *Resolution:*
    `MAX_EDGES` (C-2.1, C-13.2), enforced by writers. Recommend the spec state it, for example as
    an API limit `max_edges` next to `max_manifest_bytes`.

---

## C-19 Dependencies on other areas

**crypto.md**
- K-1 `MAC(K, ctx || m)`, `KDF(K, ctx || info) → 32 B` and `HASH(ctx || m)` exist with these
  argument shapes, matching spec 5.2's notation. The chunker's context strings (C-2.2) are added to
  `fsync_crypto::ctx`.
- K-2 STREAM is crypto.md C-9.2, used through `fsync_crypto::stream::{seal, open_segment}`:
  XChaCha20-Poly1305 per 64 KiB segment, nonce `prefix19 || u32_be(i) || flag` (`0x01` last,
  else `0x00`), and an associated-data parameter. This crate passes `ad = hdr` (C-8.4, crypto.md
  C-9.4) and has no STREAM code of its own.
- K-3 `Padme(L)` for `L ≥ 4` is the spec 5.2 formula (C-8.1).
- K-4 Key types come only from `fsync_crypto::secret`: `DedupKey`, `FileKey`, `ChunkKey`,
  `AeadKey` (crypto.md C-26). This crate has no `Key32`. Random FK via `FileKey::generate()`.
- K-5 Chunker keys are crypto.md C-13.3 with `n = 72` (C-3): `TK_a = KDF_72(DK, CHUNKER_HASH_A,
  "")`, `TK_b = KDF_72(DK, CHUNKER_HASH_B, "")`, `K_aes = KDF(DK, CHUNKER_AES, "")`. crypto.md C-3
  records `n = 72` for the two Toeplitz rows.
- K-6 Manifest keys are C-12.1/C-12.2, exposed by crypto.md C-14.4 / C-26 as
  `chunk::manifest_root_key(fk) -> (RK, 0^19)` and `chunk::manifest_sub_key(fk, sub_body) ->
  (SK, hs[0..19])`; `MANIFEST_KEY`, `MANIFEST_SUB_MAC` and `MANIFEST_SUB_KEY` are in crypto.md's
  C-3 registry. This crate calls those functions.
- K-7 Chunker key wrappers have crypto.md's signatures: `DedupKey::chunker_hash_key_a/b(&self) ->
  Zeroizing<[u8; 72]>` and `chunker_aes_key(&self) -> Zeroizing<[u8; 32]>` (C-3.1).

**encoding.md**
- E-1 Deterministic CBOR (RFC 8949 4.2 core): shortest-form integers and lengths, definite
  lengths, no tags, no floats. The decoder rejects non-canonical input and trailing bytes. This
  crate uses only arrays, uint, bstr, tstr and null (C-11.1). If encoding.md mandates maps for
  all protocol structures, manifests are exempt: they are encrypted, client-only and size-critical.
- E-2 `edges_hash` input is raw concatenated 32-byte IDs, not CBOR (C-14.2).
- E-3 `ChunkId` / `ManifestId` (and `NodeId`, `SpaceId`) are newtypes defined only in
  `fsync_proto::ids`, lowercase hex in JSON. This crate imports and re-exports them, and
  `fsync-prolly` and `fsync-tree` re-export the same types.
- E-4 `fsync_proto::storage` (new module, owned by encoding.md) holds `SEG = 65_552`,
  `HEADER = 2` and `segment_byte_range(container_len, first: Option<u32>, last: Option<u32>)
  -> Option<Range<u64>>` exactly as C-10.5. Server and this crate both call it; its test vectors
  are C-17.2 `segment_ranges`.

**server.md**
- S-1 Verify `chunk_id` = C-8.6 (server.md S-10.6 / P-8 `ChunkIdHasher`, the streaming form of
  crypto.md C-26 `chunk::chunk_id`, which `fsync_chunk::chunk_id` wraps; the server does not
  depend on this crate, server.md S-1.1). Reject > `max_chunk_bytes`
  (4,326,434). The server MUST NOT reject an upload by container shape or header bytes
  (C-8.7). Non-container chunks such as the `CheckpointRoot` (prolly-tree.md PT-8.2) are
  valid. server.md already does this.
- S-2 Serve segment ranges exactly as C-10.1 by calling
  `fsync_proto::storage::segment_byte_range` (C-10.5), only when the request gives segment
  bounds. Without bounds, return the whole object. server.md S-10.6.5 calls the proto function
  and does not restate the arithmetic; the server does not depend on `fsync-chunk`
  (server.md S-1.1).
- S-3 Allow reading the root manifest container itself under its own `manifest_id`, and keep the
  root container alive (refcounted) while the manifest is pending or live. The root ID is not
  in the edge list (C-14.1).
- S-4 Edge registration accepts an empty list (inline objects). The server MAY reject a list with
  duplicate IDs (`invalid_request`), since C-14.1 never produces one.
- S-5 Sub-manifests are ordinary edges; the server cannot and need not tell them from data chunks.
- S-6 The total edge list limit of server.md S-9.4.2 step 5 (`received <= 16,777,216`) equals
  `MAX_EDGES` (C-2.1, C-13.2). If either changes, both change. The value is not in the spec's
  API limits (C-18.16).

**client.md**
- L-1 A fresh random FK per new root manifest (C-12.1). A fresh random DK for every new space,
  child and promoted spaces included (C-1.6). DK rotation follows spec 4.3, and after rotation
  the writer chunks with the new DK, so dedup against older chunks is lost (expected).
- L-2 Readers run the full C-12.5 check, including `edges_hash`, before trusting an object's
  content, and report a mismatch as writer fault.
- L-3 Web hosts run object writing in a Worker (C-7.4).
- L-4 The C-16 signatures are normative for callers: `ObjectWriter::new(Arc<SpaceChunking>, fk)`,
  `write`, `finish(media_type)`, `open_data_chunk(&ChunkRef, ..)`, `Manifest::open_root`,
  `SubManifest::open`. Keys are `fsync_crypto::secret` types, and IDs are `fsync_proto::ids`.

**prolly-tree.md**
- P-1 Pages are sealed only with `fsync_chunk::seal_data_chunk` and opened only with
  `fsync_chunk::open_data_chunk_unsized` (C-16.3, C-16.4). The tree
  crate caches one `Arc<SpaceChunking>` per DK. `PageRef = [chunk_id: bstr .size 32, ck: bstr
  .size 32, nonce: bstr .size 19]` in `PageRefs` and in `CheckpointRoot.root`, built from the
  returned `ChunkRef`. The PT-3.1 branch weight is `len(cbor([key, hash, count])) + 89`, where
  89 = 1 + 34 + 34 + 20 bytes of `PageRef` CBOR. The nonce prefix cannot be recovered from CK
  (C-9.2), so it MUST be carried. Secret key types come from `fsync_crypto::secret`
  (`ChunkKey`, `DedupKey`), and `ChunkId` comes from `fsync_proto::ids`.
- P-2 The `CheckpointRoot` object (PT-8.2) is not a C-8 container. This is allowed (C-8.7). If it
  is a manifest for GC, its edge list SHOULD use C-14.2 encoding.
- P-3 Pages carry no length (`PageRef` has 3 fields), so they are opened only with
  `open_data_chunk_unsized` (C-16.3, C-16.4), which takes the length from the container and
  checks `chunk_id`.

---

## C-20 Not decided here

- Locality hints, reservation sizing policy and upload ordering (client.md).
- Packs and compaction (milestone 2).
- Any chunker for Prolly pages (prolly-tree.md; spec 9.3 uses a separate keyed rolling hash over
  entry keys).

---

## Implementation note chunk-1 (fsync-chunk, milestone 1)

Resolutions implemented where C-0..C-20 were silent, and small deviations from the C-16
sketch. Nothing below changes a byte defined above; `testvectors/{chunker,chunk-format,
manifest}.json` are generated by `fsync-chunk` and checked on every run.

1. **API deviations from C-16.**
   - `container::seal` returns `Result<Vec<u8>, ChunkError>`: payloads must be
     `1..=MAX_CHUNK` bytes (`Empty` / `TooLarge`), so no public function panics on caller data.
   - `container::segments_for(len, x, y)` returns `Option<(u32, u32)>`: `None` unless
     `x < y <= len`.
   - `edges_hash` returns `fsync_proto::ids::EdgesHash` (the type `VersionPlain` uses;
     `.0` is the `[u8; 32]`), and `FinishedObject.edges_hash` has that type. It equals
     `fsync_proto::ids::edges_hash` (tested).
   - `ChunkError::BadRange`: `open_data_segments` with `(first, last)` that fails C-10.1.
   - Additions: `SpaceChunking::cut_block(&[u8; 64]) -> [u8; 16]` (the C-5 AES block, for
     vectors), `container::frame_len`, `ObjectWriter::size()`, re-export of `EdgesHash`.
2. **Error mapping (C-11.5, used by the C-17.3 `invalid` vectors).** `NonCanonical`: a
   non-shortest head, indefinite length/forbidden item, trailing bytes, or a body that does not
   re-encode identically. `Format`: wrong `format`, content tag, array length, item type, or
   fixed-size `bstr` length. `Limits`: counts (refs, subs), `len` / `sub.len` / `sub.size`
   ranges, and `media_type` of 0 or more than 255 bytes. `Cbor`: truncation, invalid UTF-8.
   `InlineTooLarge` is checked before `SizeMismatch`. A non-last sub with fewer than 40,000
   refs, or subs that do not match the root, is `SubStructure` (from `validate`/`edge_list`).
   `Manifest::open_root` / `SubManifest::open` map container failures to
   `Container(Box<ChunkError>)` and an ID mismatch to `IdMismatch`.
3. **Implied reader checks made explicit.** `Manifest::decode` rejects a `sub_ref` with
   `size = 0` or `size > 40,000 · MAX_CHUNK` (`Limits`); both are implied by C-11.5 step 5.
   `container::open(.., None, ..)` rejects containers longer than `MAX_CHUNK_CIPHERTEXT` with
   `TooLarge` before decrypting (C-16.3 requires `len <= MAX_CHUNK`, and `container_len` is
   monotonic). `open_data_chunk` checks length, then `chunk_id`, then C-8.8 (all MUST, C-9.4).
4. **Writer details (C-16.1).** `seal_root` and `SubManifest::seal` validate before sealing,
   so a writer cannot emit a body readers reject. `finish` rejects an invalid `media_type`
   with `ChunkError::Manifest(Limits)`. The writer fails with `TooLarge` if a 40,001st
   sub-manifest would be needed (C-11.1 caps `subs` at 40,000; reachable only with massive
   dedup, since `MAX_EDGES` normally binds first). After any error the writer stays failed.
   Every sealed data chunk is returned, including repeats of earlier content; deduplication
   of uploads is the client's `have` step.
5. **Segment reads (C-10.2).** `open_data_segments` returns `(data_offset, data)`. For segments
   that hold only padding (the last segments of large chunks, e.g. segment 65 of a 4 MiB chunk)
   it checks that the padding is zero and returns `(len, [])`.
6. **Vector definitions (C-17).** "First cutting window" (C-17.1) is the 64-byte window ending
   at the first content-defined cut of the 20 MiB stream, i.e. the end of its first non-last
   chunk shorter than `MAX_CHUNK` (`end_offset` is recorded). Streams record their generator
   (`{"tv": label}`, `{"zeros": n}`, or an `insert`). In C-17.3, synthetic ref lengths are
   by list position (the last position has 12,345). Large bodies (the `split` sub-manifests and
   the "non-last sub with 39,999 refs" subs) are recorded as BLAKE3 hashes of their bodies;
   that case has `"check": "validate"` because its root body decodes and only `validate`
   (with the subs) rejects it. `chunk-format.json` `segment_ranges.cases` omit `first`/`last`
   when absent and carry `start`/`end` or `invalid: true`, the format proto's test reads.
7. **Measured throughput (C-7.4)** with `cargo run --release -p fsync-chunk --example
   throughput` (256 MiB random data, AMD Ryzen 9 9950X, generic `x86_64` build, AES-NI
   detected at runtime): chunker 209.5 MB/s; full `ObjectWriter` (chunking, chunk MAC,
   STREAM, chunk IDs, manifest) 174.5 MB/s. The wasm32 figure of C-7.4 was not re-measured
   (the crate builds for `wasm32-unknown-unknown`; no harness without `unsafe` exports exists
   yet).
