# Decisions: Prolly tree, tree reducer, tree-at-scale benchmarks

Owner of crates `fsync-prolly` and `fsync-tree`, and of the benchmark plan for
`fsync-bench` (spec 16, "Tree at scale"). Normative for code in those crates. Cite
sections as `PT-<n>.<m>`.

Spec references are to `PROTOCOL.md` ("spec N.M") and its API
reference ("API: <page>"). Other decision files are cited as `crypto.md`, `encoding.md`,
`chunker.md`, `server.md`, `client.md`.

---

## PT-0 Conventions

- **PT-0.1 Notation.** `||` is concatenation. `u8(x)`, `u32_le(x)`, `u64_le(x)` are
  fixed-width little-endian integers (little-endian follows the only explicit choice in the
  spec, 5.2 `u32_le`). Strings in double quotes are their UTF-8 bytes, no terminator.
- **PT-0.2 Primitives** (provided by `fsync-crypto`, see PT-13):
  - `MAC(K, m)`: BLAKE3 keyed hash, 32 B. `m` always begins with a context string.
  - `KDF(K, ctx)`: derive a 32 B key from key `K` with context string `ctx` (the
    construction is crypto.md's; this file only names the contexts).
  - `H(m)`: plain BLAKE3, 32 B. `m` always begins with a context string.

  `MAC(K, "ctx" || m)` here is crypto.md C-2.2 `MAC(K, ctx, m)`, `KDF(K, "ctx")` is C-2.3
  `KDF(K, ctx, "")`, and `H("ctx" || m)` is C-2.1 `H(ctx, m)`: the same bytes. Code calls only
  the `fsync_crypto` functions (`hash::{hash, mac}`, `space::` methods, PT-13 C1–C3).
- **PT-0.3 CBOR.** "CBOR" means deterministic CBOR per RFC 8949 section 4.2.1 (core
  deterministic encoding): shortest-form heads, definite lengths, map keys sorted by the
  bytewise order of their encodings, no tags, no floats unless a structure says so.
  Decoders in this area are **strict**: they MUST reject non-shortest heads, indefinite
  lengths, duplicate map keys, unsorted map keys, tags, unknown map keys (unless a structure
  says otherwise) and trailing bytes. A practical test: decode, re-encode, compare bytes.
  **Codec.** `fsync-tree` encodes and decodes every CBOR map through
  `fsync_proto::codec` (encoding.md E-16.1), never with an ad hoc decoder: the
  integer-keyed maps `NodeRecord`, `Head`, `DocState`, `Snapshot` (PT-5.3) with
  `MapDecoder::req_int(u64)` / `opt_int(u64)` in ascending key order; maps with dynamic keys
  (`NodeRecord` member 6, `MetaBody.set`, PT-6.2) with `Decoder::map_entries()`, which yields
  raw key and value decoders and rejects out-of-order or duplicate keys by encoded-byte order;
  fixed text-keyed bodies (PT-6.1, PT-6.2) with `MapDecoder::req` / `opt`. Page plaintext
  (PT-3.5) has no maps and uses the prolly crate's own array codec.
- **PT-0.4 Context strings** introduced by this file (all `const` in `fsync_crypto::ctx`,
  spec 4.5 form). This file owns the tree strings; crypto.md registers every row in its C-3
  registry (and `ctx::ALL`, so the prefix-free test covers them), replacing its earlier
  `TREE_HASH_KEY` / `TREE_PAGE` rows:

  | Const name | String | Mode | Used in |
  | --- | --- | --- | --- |
  | `TREE_STATE_KEY` | `fsync tree state key v1` | K (STK) | PT-2.1 `K_state` (`SpaceTagKey::tree_state_key`) |
  | `TREE_BOUNDARY_KEY` | `fsync tree boundary key v1` | K (STK) | PT-2.1 `K_bound` (`SpaceTagKey::tree_boundary_key`) |
  | `PROLLY_PAGE` | `fsync prolly page v1` | M (`K_state`) | PT-3.6 page hash |
  | `PROLLY_BOUNDARY` | `fsync prolly boundary v1` | M (`K_bound`) | PT-3.3 boundary PRF |
  | `TREE_LOCALITY` | `fsync tree locality v1` | M (STK) | PT-4.4 upload locality hint |
  | `CHECKPOINT_KEY` | `fsync checkpoint key v1` | K (`SEK_e`) | PT-2.3 `K_ckpt` (`SpaceEpochKey::checkpoint_key`) |
  | `CHECKPOINT_ROOT` | `fsync checkpoint root v1` | A | PT-8.2 associated data |
  | `OPAQUE_DOC_STATE` | `fsync opaque doc state v1` | H | PT-5.7 fallback for opaque reducer inputs |
  | `BENCH_NODE` | `fsync bench node v1` | H | PT-11.2 benchmark `node_id`s (bench only; registered so the prefix-free test covers it) |

  Reused from the spec and chunker.md: `fsync chunk v1`, `fsync chunk key v1`,
  `fsync chunk id v1` (5.2), `fsync edges v1` (5.3). Reused from crypto.md:
  `fsync node tag v1` (`SpaceTagKey::node_tag`, PT-6).

---

## PT-1 Summary of decisions

| Topic | Decision | Section |
| --- | --- | --- |
| Boundary rule | Per entry: keyed PRF of `(level, key)` (BLAKE3 keyed with an STK-derived key), byte-weighted probability, plus min/max page bytes; decision local to a page | PT-3.3 |
| Page size | Target 4 KiB plaintext, min 1 KiB, max 16 KiB (+ last entry); benchmark 8 and 16 KiB variants before freezing | PT-3.4 |
| Page format | CBOR sequence of two items: hashed `PageBody` and unhashed `PageRefs` | PT-3.5 |
| State hash | `MAC(K_state, "fsync prolly page v1" || PageBody)` of the root page; children committed by their page hash, not by chunk ID, so the hash is independent of encryption and epoch | PT-3.6 |
| Page encryption | Spec 5.2 chunk format under the current epoch's DK via `fsync_chunk::seal_data_chunk`; the parent page carries the child's `chunk_id`, `CK` and 19-byte nonce prefix | PT-3.7 |
| Checkpoint `manifest_id` | Names a small `CheckpointRoot` object encrypted under `K_ckpt = KDF(SEK_e, ...)`; it holds the root page's `PageRef` (`chunk_id`, `CK`, nonce) | PT-8.1, PT-8.2 |
| Server view of pages | Internal pages are manifests whose edges are their child pages; reads name the parent page as `manifest_id` | PT-4.3 |
| Maps | One tree with node records, directory listings and an optional sealed application journal | PT-5.1 |
| Names | Bytewise UTF-8 order, no normalization, 1..1024 B, no NUL, no `/`, not `.` or `..` | PT-5.2 |
| Listing map contents | Only nodes that are not deleted and not moved out | PT-5.1 |
| Root node | `node_id = 0^16`, implicit kind folder, never moved, renamed or deleted | PT-5.4 |
| Delete | Tree `delete`/`restore` drive the `deleted` flag; `tombstone` only changes version heads | PT-7.4, PT-12 #1 |
| Head winner | Highest `(seq, op index in batch)` | PT-5.5 |
| Documents | The client supplies a verified digest of visible state and the owner-bound frontier | PT-5.7 |
| Partial sync | `PageStore` async trait (no `Send`), on-demand page reads, overlay for the log tail, LRU cache with pinned top levels | PT-4, PT-8.6 |
| Benchmarks | Parallel sorted bulk build to 1B nodes, on-disk segment page store, music and Drive shapes | PT-11 |

---

## PT-2 Keys

- **PT-2.1 Tree keys.** Derived from the space tag key STK (spec 4.3), which is fixed for the
  space's lifetime, so page boundaries and state hashes are stable across epochs:
  - `K_state = KDF(STK, "fsync tree state key v1")`: page hashes (PT-3.6).
    Computed only by `fsync_crypto` `SpaceTagKey::tree_state_key()`.
  - `K_bound = KDF(STK, "fsync tree boundary key v1")`: boundary PRF (PT-3.3).
    Computed only by `SpaceTagKey::tree_boundary_key()`.

  `fsync_tree::tree_keys(STK)` calls exactly these two crypto.md functions.

  Why STK and not DK: a DK change (every member removal) would change every boundary
  and force a full rewrite of the tree (about 350 GB at 1B nodes). Why keyed at all: so that
  page sizes, which the server sees, do not let it test guesses about key structure (names
  in a folder, folder sizes). See PT-3.14 for what keying does *not* protect against.
- **PT-2.2 Page encryption key.** Pages are 5.2 chunks under the DK of the newest epoch the
  writer holds when it seals the page (spec 4.4: new writes use the newest epoch). Readers
  never derive page keys: they read the `CK` and nonce prefix from the parent page (PT-3.7).
  The DK reaches the prolly crate only as a `fsync_chunk::SpaceChunking` (chunker.md
  C-16); `fsync-tree` caches one `Arc<SpaceChunking>` per DK (built with
  `SpaceChunking::new(&DedupKey)` the first time a DK is used, replaced when the DK changes).
- **PT-2.3 Checkpoint root key.** `K_ckpt_e = KDF(SEK_e, "fsync checkpoint key v1", "")`,
  a new derived key of the epoch (an addition to the spec 4.3 table, PT-12 #3), computed only
  by `fsync_crypto` `SpaceEpochKey::checkpoint_key() -> AeadKey`.
- **PT-2.4 Zeroization.** `K_state`, `K_bound`, `K_ckpt_e`, DK and every `CK` are held in
  `zeroize::Zeroizing` or types that zeroize on drop. Page hashes and chunk IDs are not
  secret.

---

## PT-3 The Prolly tree (crate `fsync-prolly`)

A generic, deterministic, content-defined B-tree over sorted byte-string keys with byte-string
values. It knows nothing about nodes, ops or records. `fsync-tree` instantiates it once
per space with `PARAMS_V1` (PT-3.4) and the keys of PT-2.1. [Published views](../views.md) use these parameters and tree keys too.
The epoch's `K_view(name, version)` provides the deduplication key for sealing their pages.

### PT-3.1 Entries

- A **leaf entry** is `(key, value)`. Keys are 1..=2048 bytes, values 0..=65536 bytes;
  larger input is an error (`ProllyError::KeyTooLarge` / `ValueTooLarge`), never truncated.
- Keys are ordered bytewise (lexicographic, a proper prefix sorts first) and unique.
- A **branch entry** describes one child page: `(key, hash, count, ref)` where `key` is the
  **last** key in the child's subtree, `hash` the child's page hash (PT-3.6), `count` the
  number of leaf entries in the child's subtree (≥ 1), and `ref` the child's storage
  reference `(chunk_id, CK, nonce)` (PT-3.7).
- **Weight** `w(e)` of an entry, used by the boundary rule and the size bounds:
  - leaf entry: the length in bytes of its CBOR encoding `[key, value]` (PT-3.5);
  - branch entry: `len(cbor([key, hash, count])) + 89`, where 89 is the encoded length of
    its `PageRef`, `1 + (2+32) + (2+32) + (1+19)` (PT-3.5). The constant makes the weight,
    and so the shape and state hash, independent of sealing (hash-only builds agree).

  Example: leaf entry with a 17 B key and a 3 B value: `1 + (1+17) + (1+3) = 23`.

### PT-3.2 Canonical shape

The shape is a pure function of the sorted leaf entries, the parameters and `K_bound`
(spec 7.1: "the same state always gives the same root"). This algorithm *defines* it; any
other algorithm (incremental, parallel) MUST produce identical pages.

```
chunk_level(E: [entry], level) -> [[entry]]      // E sorted by key
  pages = []; cur = []; size = 0
  for e in E:
    cur.push(e); size += w(e)
    if cut_after(level, e, size, len(cur)):
      pages.push(cur); cur = []; size = 0
  if cur != []: pages.push(cur)
  if pages == []: pages = [[]]                    // only an empty tree, level 0
  return pages

canonical(E0) -> root page
  level = 0; P = chunk_level(E0, 0)
  while len(P) > 1:
    E = [ (last_key(p), page_hash(p), count(p), ref(p)) for p in P ]
    level += 1; P = chunk_level(E, level)
  return P[0]
```

- The root is the only page of the first level that has exactly one page. A root at level
  ≥ 1 therefore has ≥ 2 entries. Height = root level + 1.
- An empty tree is one empty leaf page (level 0, no entries). `fsync-tree` never has
  an empty tree (PT-5.4).

### PT-3.3 Boundary rule

```
prf(level, key) = u64_le( MAC(K_bound, "fsync prolly boundary v1" || u8(level) || key)[0..8] )

natural(level, e) = (prf(level, e.key) as u128) * (D as u128) < (w(e) as u128) << 64
                    where D = TARGET - MIN

cut_after(level, e, size, n) =
     (level == 0 || n >= 2)
  && ( size >= MAX || (size >= MIN && natural(level, e)) )
```

- `size` is the sum of weights of the entries in the current page *including* `e`; `n` is
  their count. A cut after `e` makes `e` the last entry of its page.
- **Byte-weighted probability.** Each byte of weight is an independent trial with success
  probability `1/D`, so the expected page size is about `MIN + D = TARGET` regardless of
  whether entries are 60 B listing entries or 400 B records, at every level. Integer
  arithmetic only (no floats), so every implementation decides identically.
- **Level in the PRF.** The same key appears at several levels (a branch key is the last key
  of its child). Including `level` makes the decisions at different levels independent.
- **Locality.** The decision for a page depends only on that page's own entries (the state
  resets at every cut). This makes the shape check of PT-3.9 local to one page, and makes
  "restart at the start of the first affected page" valid for incremental updates
  (PT-3.11).
- **Progress.** `n >= 2` at levels ≥ 1 guarantees each level has at most `ceil(n/2)` pages, so
  the loop in PT-3.2 terminates even with 2 KiB keys.
- **Why a PRF per entry and not a rolling hash.** A boundary depends only on one entry's key,
  so inserting or deleting an entry changes at most the page it lands in and, through the
  size bounds, the pages up to the next natural boundary. A keyed BLAKE3 PRF makes each
  decision an independent coin flip to anyone without `K_bound`, so the server cannot recover
  the key from observed page sizes (the concern of spec 5.1). Cost: about 70 ns per entry
  measured (48 B input, x86-64), 140 s of CPU for 2 billion entries, parallelizable (PT-3.12).
- **Why on keys and not on values.** The PRF ignores values, so editing a record never moves a
  natural boundary; only the weight (and therefore the probability and the size bounds)
  sees the value's length. Spec 9.3's "rolling hash over entry keys" is read as "a keyed hash
  over entry keys"; PT-12 #14.

### PT-3.4 Parameters

```rust
pub struct Params { pub min: u32, pub target: u32, pub max: u32 }
pub const PARAMS_V1: Params = Params { min: 1024, target: 4096, max: 16384 };
```

- `PARAMS_V1` is part of tree format 1 (PT-3.5 `format = 1`). Changing it changes every state
  hash and needs a new format number and a `policy` bump.
- **Distribution.** Page plaintext ≈ `MIN + Exp(mean D=3072)` bytes, truncated at `MAX`;
  `P(forced cut) ≈ e^-5 ≈ 0.7%`. Page bytes ≤ `MAX − 1 + w(last entry)` (+1 entry at levels ≥ 1).
- **Justification of 4 KiB** (estimates for a 1B-node Drive, PT-11.3 shape; the benchmark
  replaces them with measurements):

  | Target | Records per leaf | Branch fan-out | Height at 1B | Leaf pages | Pages per checkpoint after 10^4 random ops | Edge registrations per checkpoint |
  | --- | --- | --- | --- | --- | --- | --- |
  | 4 KiB | ~14 | ~25–32 | 7 | ~81 M | ~75 k (~310 MB) | ~1.5 M |
  | 8 KiB | ~28 | ~50–64 | 6 | ~40 M | ~60 k (~500 MB) | ~2.5 M |
  | 16 KiB | ~56 | ~100–128 | 5 | ~20 M | ~50 k (~800 MB) | ~4.5 M |

  Checkpoint cost (spec 6.7, the dominant recurring cost) grows with page size: every
  touched leaf and every touched ancestor is rewritten whole, and every new internal page
  re-registers an edge to each of its children (PT-4.3). Read cost per lookup with a warm
  cache of the top levels is 2–3 uncached pages for every target in the table, so smaller
  pages cost about one more round trip cold and fewer bytes warm. 4 KiB is also the Dolt and
  noms default, and is small enough for wasm and phone memory budgets. Padmé adds ≤ 252 B
  (≤ 6%) to a 4 KiB page, the same ratio as at 8 or 16 KiB.
- **Freeze rule.** Before format 1 is frozen, run PT-11 with 4, 8 and 16 KiB. Keep 4 KiB unless
  8 KiB has at least 25% lower p50 cold page reads for "open path" at 1B nodes *and* at most
  40% more checkpoint bytes per op; record the decision in this file.

### PT-3.5 Page plaintext format

A page's plaintext is a CBOR sequence of exactly two items, `PageBody` then `PageRefs`:

```cddl
PageBody   = [ format: 1, level: uint, entries: LeafEntries / BranchEntries ]
LeafEntries   = [ * LeafEntry ]        ; level == 0
BranchEntries = [ + BranchEntry ]      ; level >= 1
LeafEntry   = [ key: bstr, value: bstr ]
BranchEntry = [ key: bstr, hash: bstr .size 32, count: uint ]

PageRefs   = [ * PageRef ]             ; level 0: [] (the single byte 0x80)
                                       ; level >= 1: one per BranchEntry, same order
PageRef    = [ chunk_id: bstr .size 32, ck: bstr .size 32, nonce: bstr .size 19 ]
                                       ; = ChunkRef {id, key, nonce} of chunker.md C-16 (no len)
```

- Arrays only, no maps, so there is no key-ordering question. `level` ≤ 63.
- The hashed part (`PageBody`) is a byte prefix of the plaintext, so hashing needs no
  re-encoding. `PageRefs` carries everything that depends on encryption (DK, epoch) and is
  excluded from the hash (PT-3.6).
- Values are opaque bytes to this crate; `fsync-tree` stores CBOR-encoded records in
  them (PT-5.3), i.e. a record is CBOR nested inside a `bstr`.
- **Implementation.** A hand-written encoder/decoder for this subset (array heads, `bstr`,
  `uint`) in `fsync-prolly::page` (hot path at 1B nodes); a test cross-checks it against
  `ciborium` on random pages.
- **Vector anchor.** The empty-space tree of PT-5.4 is one leaf page whose `PageBody` is the
  27 bytes `83 01 00 81 82 51 01 <16 × 00> 43 A1 02 00` and whose `PageRefs` is `80`.

### PT-3.6 Page hash and state hash

```
page_hash(page) = MAC(K_state, "fsync prolly page v1" || PageBody bytes)
state_hash      = page_hash(root page)
```

- A branch entry commits to its child by `page_hash`, so the root hash commits to the whole
  plaintext tree and is independent of which DK encrypted which page. Spec 7.1's "root hash,
  computed over page plaintext with a key derived from STK" is satisfied by hashing the
  `PageBody` part of the plaintext (PT-12 #4).
- Keyed with `K_state` (from STK) so the server, which sees `state_hash` in the checkpoint
  keyring entry, cannot confirm guesses about a space's contents.

### PT-3.7 Page encryption and references

- A page is sealed with the spec 5.2 chunk format under the writer's current DK, only through
  chunker.md: `(chunk_ref, sealed) = fsync_chunk::seal_data_chunk(&SpaceChunking,
  plaintext)` (C-9, C-16). Encryption is deterministic for a given DK and plaintext, so
  identical pages dedup within the space and two honest checkpointers holding the same DK
  write byte-identical pages. The `SpaceChunking` is the tree crate's cached one for that DK
  (PT-2.2).
- The parent stores `PageRef = (chunk_ref.id, chunk_ref.key, chunk_ref.nonce)` for each
  child; `chunk_ref.len` is dropped (the page plaintext length is authenticated inside the
  container frame, C-8.1). The nonce prefix `h[0..19]` cannot be recomputed from `CK`, so it
  must travel with the reference (chunker.md C-9.2, C-18.1). Pages are opened only with
  chunker.md's `open_data_chunk_unsized(id, key, nonce, container)` on the stored
  `(id, key, nonce)` (C-16.3, C-16.4; PT-13 K1). A reader needs
  only the root's `PageRef` (from the `CheckpointRoot`, PT-8.1) to read the whole tree,
  including pages sealed under older DKs. Consequences:
  - Consecutive checkpoints share every unchanged page, across DK rotations (spec 8.4
    "consecutive snapshots share unchanged nodes").
  - A member granted access without history (spec 4.4) can read the current tree through the
    newest checkpoint even though some pages are under an old DK. Those pages hold only
    current state, which that member is entitled to. Old checkpoints stay unreadable to them
    (their roots are under old `K_ckpt_e`).
  - A removed member cannot read pages sealed after the DK rotation (new DK, new `CK`s) and
    cannot open later `CheckpointRoot`s (new SEK). Pages they could read before stay readable
    to them, as spec 4.4 accepts.
- Pages are at most about 100 KiB, so a page is a single 64 KiB STREAM segment or two; well
  under `max_chunk_bytes`.
- **Never re-seal an unchanged page.** When producing a new tree from an old one, a branch
  entry for an unchanged child MUST copy the old `PageRef`. Verifiers rely on it (PT-8.5).

### PT-3.8 Page edges

Every page has an **edge list** (spec 5.3 sense), used by the server for refcounts and read
authorization (PT-4.3):

- Branch page: the child `chunk_id`s in entry order (duplicates impossible: distinct
  plaintexts).
- Leaf page: the distinct chunk IDs returned by a `LeafEdges` hook supplied by the user of
  the crate, in order of first appearance. `fsync-tree` returns each record's document
  snapshot `manifest_id` (PT-5.7); most leaves have an empty edge list.
- `edges_hash = H("fsync edges v1" || edge list)` with the edge-list encoding of
  chunker.md C-14.2 (concatenated 32 B IDs), computed by `fsync_chunk::edges_hash`.

### PT-3.9 Checks on every page read

A reader MUST verify each page before using it, and MUST treat any failure as an integrity
error (`ProllyError::Integrity`), never as "key absent":

1. Chunker.md C-9.4 checks with the parent's `PageRef`: AEAD/STREAM verification of every
   segment (spec 5.2) under `ck` and `nonce`, zero padding, and
   `H("fsync chunk id v1" || container) == chunk_id`. The container length is checked
   against the frame's authenticated length, not against an expected `len` (PT-13 K1).
2. Strict decoding (PT-0.3, PT-3.5): exactly two items, `format == 1`, entry shapes match
   `level`, `PageRefs` length rule.
3. `page_hash(page) ==` the hash the parent's branch entry (or the `CheckpointRoot`) gave;
   `level ==` parent level − 1 (or the `CheckpointRoot` level).
4. Keys strictly increasing; every key in `(previous sibling's key, parent entry key]`; last
   key `==` parent entry key; `count` equals the number of entries (leaf) or the sum of child
   counts (branch).
5. **Local canonicality:** for every entry but the last, `cut_after` is false; for the last
   entry `cut_after` is true unless the page is the rightmost page of its level (the reader
   knows this: it descended through the last entry of every ancestor). A root at level ≥ 1
   has ≥ 2 entries; an empty page is only valid as the root.

Checks 3–5 make a stored tree that is hash-consistent but not canonical detectable on any
page read, so incremental updates (PT-3.11) never build on a non-canonical page.

### PT-3.10 Reads

- `get(key)`: descend from the root, at each branch page take the first entry with
  `entry.key >= key`; if none, the key is absent. Reads `height` pages.
- `get_many(keys)` returns a value or `None` for each key in caller order.
  Keys can repeat. The reader sorts their positions, walks the tree one level
  at a time and groups up to 32 children of one parent per read. Up to four
  reads can run at once. Within each level, the reader reports the first
  error in key order. A branch error can therefore precede a leaf error for
  an earlier key. Verified pages stay in the cache for a retry.
- `range(lo, hi)` cursor: descend to `lo`, then walk leaves left to right; when it needs the
  next child pages of a branch page it fetches them in one `get_pages` call (siblings share a
  parent, so one `chunks/read` request, PT-4.3), up to 32 at a time.
  `with_read_hint(n)` limits how far ahead the reader fetches without
  limiting the result. If the caller reads past the hint, the reader
  uses the number of entries read so far as its next estimate.
- `count(lo, hi)`: uses branch `count`s; reads `O(height)` pages at each end of the range
  (used for "folder has N items", PT-7.9).

### PT-3.11 Incremental update

Input: a verified tree and a sorted mutation set `M: key → Some(value) | None`. Output: the
canonical tree of the mutated entries (PT-3.2), reusing every unchanged page, plus the list of
new pages in children-before-parents order. Algorithm, per level `ℓ` from 0 up, with `M_0 = M`:

1. Partition `M_ℓ` by the old page at level `ℓ` whose range contains each key (page `j` covers
   `(K_{j-1}, K_j]` where `K_j` is its branch key; keys above the level's last key belong to
   the last page). Only pages containing mutations, and the pages a run walks into, are read.
2. For each **run**, starting at the first affected old page `j`: reset the chunker (valid
   because the old cut before page `j` depends only on page `j-1`'s unchanged entries); feed
   the merge of page `j`'s old entries with its mutations; at the end of each old page `i`,
   if the chunker has just cut after that page's last old entry (state empty), and no
   mutation falls in page `i+1`, the run is **resynced**: stop; old pages after `i` are
   reused unchanged. Otherwise continue into page `i+1` (reading it even if unaffected).
   At the end of the level, flush the chunker.
3. Each run replaces old pages `j..=i` by new pages `p_1..p_k`. Emit
   `M_{ℓ+1}` = `{K_j..K_i → None}` then `{last_key(p) → BranchEntry(p)}` (a put overrides a
   delete of the same key).
4. Repeat for `ℓ+1` against the old parent pages, up to and including the old root level
   (where the run always covers the whole level, since it is one page).
5. **Grow:** if the old root level now has more than one page, apply `chunk_level` upward
   (PT-3.2) until a level has one page.
6. **Shrink:** while the resulting root has level ≥ 1 and exactly one entry, replace it by
   its only child (old or new page). This yields the canonical root: a level with one page
   produces exactly one single-entry page at every level above it. It covers every way the
   tree gets shorter, including a run that produced zero pages next to one untouched page.
7. If level 0 ends with no entries at all, the result is the empty leaf root.

Testing (MUST): property tests (`proptest`) with small parameters
(`Params { min: 64, target: 256, max: 1024 }`, deep trees) that `apply(build(A), M) ==
build(A ⊕ M)` page for page, including deleting everything but one key, growing from one
key, and long forced-cut runs.

### PT-3.12 Bulk build

- `Builder` (sync, streaming): `push(key, value)` in strictly increasing key order;
  one chunker per level; when a page closes it is encoded, hashed, optionally sealed, emitted
  to the caller, and its branch entry is pushed to the next level's chunker; `finish()`
  flushes from level 0 up and applies the root rule of PT-3.2. Memory: `O(height × MAX)`.
- Parallel build (benchmark only, in `fsync-bench`, PT-11.4): because a cut depends only
  on the current page, the work splits into (a) parallel: encode entries and compute `w` and
  `prf` per entry; (b) sequential: a scan over `(w, prf_hit)` pairs that places cuts (integer
  comparisons only, ~1 ns per entry); (c) parallel: encode, hash and seal each page; then
  repeat for the next level. It MUST give the same root as `Builder` (tested at 10^6 entries).

### PT-3.13 Diff

`diff(a, b)` yields `(key, Option<old>, Option<new>)` in key order by walking both trees and
skipping subtrees whose branch entries have equal `(key range, hash)`. Cost proportional to
the number of differing pages. Used by checkpoint verification (PT-8.5), local view
maintenance and the benchmark.

### PT-3.14 Chosen-key resistance (threat model, spec 2.1 "malicious collaborator")

- Keys are chosen by writers: `node_id`s are client-random and names are free text. Every
  member holds STK, so a malicious member can evaluate the boundary PRF and grind keys.
  Keying protects only against the server (and anyone else without STK).
- **Huge pages** (no natural cut): bounded by `MAX`; a page is never larger than
  `MAX + 2 entries` (≤ ~150 KiB with maximal keys and values).
- **Tiny pages** (cut everywhere): bounded by `MIN` (and `n ≥ 2` at branch levels).
- **Write amplification** (residual risk): a member can create a run of entries in a key range
  they dominate (e.g. one folder of their own, or `node_id`s with a common prefix) that
  never hits a natural cut, so every cut in the run is forced. An insert near the start of
  such a run shifts every later forced cut, so the run is rewritten up to its end (run
  length / `MAX` pages per level). The cost is proportional to the attacker's own node count
  in that range, which they pay for in log bytes and quota, and honest entries in the range
  interleave natural cuts with probability `w/D` each. No deterministic rule can remove this
  (the attacker controls every input of a contiguous run); clients MAY flag a writer whose
  entries produce forced-cut runs longer than 64 pages.
- The benchmark measures this case (PT-11.6 "adversarial run").

### PT-3.15 Limits (generic crate)

| Item | Limit |
| --- | --- |
| Key | 1..=2048 B |
| Value | ≤ 65,536 B |
| Level | ≤ 63 |
| Page plaintext | ≤ `MAX` + 2 maximal entries (decoder rejects > 262,144 B) |
| Mutations per `apply` | unbounded; memory is `O(|M| + pages touched)` |

---

## PT-4 Page storage, reads and caching

### PT-4.1 `PageStore` trait

```rust
/// Host-provided page source. Native `async fn` in trait; futures need not be `Send` (wasm).
pub trait PageStore {
    /// Fetch ciphertexts of `ids`, all children of (edge targets of) `via`.
    /// Returns them in request order. A missing page is `StoreError::NotFound`.
    async fn get_pages(&self, via: &ChunkId, ids: &[ChunkId]) -> Result<Vec<Vec<u8>>, StoreError>;
}

/// Host-provided sink for newly sealed pages (local replica, upload queue, benchmark store).
pub trait PageSink {
    async fn put_pages(&self, pages: &[SealedPage]) -> Result<(), StoreError>;
}
```

- `via` is the `chunk_id` of the parent page, or the `CheckpointRoot` ID for the root page,
  or the page's own ID for a locally built root with no `CheckpointRoot`. Local stores ignore
  it; the network store passes it as `manifest_id` (PT-4.3).
- Implementations in `fsync-prolly`: `MemPageStore` (tests, `HashMap`), and
  `CountingStore<S>` (wraps any store, counts calls, pages and bytes; used by tests and the
  benchmark). `fsync-client` implements the network store; `fsync-bench` implements
  the disk store (PT-11.5).

### PT-4.2 Cache

- `PageCache`: decoded, verified pages keyed by `ChunkId`, each with the `page_hash` it was
  verified against; LRU by decoded byte size with a budget chosen by the host
  (suggested: 64 MiB native, 16 MiB wasm and mobile). Pages at the root level and the level
  below it are pinned (never evicted; at 1B nodes this is < 100 pages).
- A cached page reached through a different parent with a different expected hash is a hit
  only if the hashes match; otherwise it is re-fetched and re-verified.
- Interior mutability is `core::cell::RefCell`; no borrow is held across an `.await`.
- The cache holds plaintext. Hosts that persist it (a "keep the whole tree" music player,
  spec 7.1) store ciphertext and re-verify on load, or encrypt at rest (client.md).

### PT-4.3 How the server sees pages (spec 10.3, 10.4; requirements on server.md)

- Every page is uploaded as a chunk (`PUT .../chunks`) under a reservation; tree pages count
  against quota as snapshot objects (spec 11.1).
- Every page with a non-empty edge list is a **manifest** in the server's sense, registered
  with its edge list and `edges_hash` (PT-3.8). Branch pages always qualify; leaf pages
  only when their records reference document snapshots.
- The `CheckpointRoot` (PT-8.1) is a manifest whose edge list is `[root page chunk_id]`, and is
  the `manifest_id` of the checkpoint keyring entry.
- **Reads.** `POST .../chunks/read` with `manifest_id = via` and `chunks = ids`. Reading the
  `CheckpointRoot` itself uses `manifest_id = chunk_id = its ID`.
- This requires server behavior that the API reference does not state (PT-12 #5; PT-13 S1–S4):
  a manifest that is an edge target of a live manifest of the space is itself readable and
  live in that space (transitively); a request may read a manifest's own chunk; edges of many
  manifests can be registered in one request; refcount release cascades through manifests.

### PT-4.4 Uploads

- Locality hint for every page and `CheckpointRoot` upload:
  `tree_locality = MAC(STK, "fsync tree locality v1")` (32 B). One constant per space so
  the packer stores a checkpoint's pages contiguously in upload order.
- Upload order: depth-first, parent before its new children (good read locality in packs);
  edge registration order: children before parents (bottom-up), then the `CheckpointRoot`,
  then the keyring entry (PT-8.3).

---

## PT-5 Tree state (spec 7.1; crate `fsync-tree`)

### PT-5.1 Tree maps and their keys

| Map | Key bytes | Value |
| --- | --- | --- |
| Node map | `0x01 || node_id (16)` | `NodeRecord` CBOR (PT-5.3) |
| Listing map | `0x02 || parent (16) || name (UTF-8) || 0x00 || node_id (16)` | empty `bstr` |
| Application journal | `0x03 0x02` followed by the private index and position | Sealed event fragment |

- The file maps share a Prolly tree. All node-map keys sort before listing
  keys. The optional application journal sorts after both. Its sealed keys
  start with `0x03 0x02`, followed by the private index, a zero terminator,
  four zero bytes, a big-endian `u64` sequence and a big-endian `u32` fragment
  index. An ordinary index is a 64-digit lowercase hex token. It binds the
  space, grant epoch, stream version and name (crypto C-13.1). Journal values
  retain the encrypted operation envelopes.
- Tree engine 2 groups previews by source file inside encrypted pages.
  The index for `fsync.derived.{node_id}.{slot}` (stream version 1) has
  98 ASCII bytes. It starts with `d`, the 32 lowercase hex digits of the
  node ID and one digit (`0` or `1`), followed by the usual 64-digit token.
  The length matters because an ordinary token can have the same prefix.
  See [journal.rs](../../../crates/fsync-tree/src/journal.rs).
- Only provisional local rows use the `0x03 0x01` prefix. Sealing or restoring
  a verified overlay containing such rows fails. Other prefixes remain
  reserved. This PoC extension requires readers with the same journal rules.
- Names cannot contain `0x00` (PT-5.2), so the terminator makes the listing key order exactly
  `(parent bytewise, name bytewise, node_id bytewise)`: `"ab"` sorts before `"abc"` because
  `0x00` is below every name byte.
- **Listing invariant.** The listing map holds exactly one entry per node that is not ROOT,
  not deleted and not moved out, under its current `parent` and `name`. Deleted and moved-out
  nodes are absent, so listing a folder returns exactly what is visible. A deleted folder's
  children stay listed under it (they are not themselves deleted) and are unreachable by path
  until it is restored.
- Spec 7.1 gives the listing map the value `()`. Kept: so "list a folder with sizes and kinds"
  costs one node-map lookup per child (child IDs are random, so these are scattered reads).
  The benchmark measures it (PT-11.6 R2b); PT-12 #13.

### PT-5.2 Names

A name is valid iff: it is a CBOR text string (valid UTF-8); 1..=1024 bytes; contains no
U+0000 and no `/` (U+002F); and is not `.` or `..`. No other rule, and **no Unicode
normalization**: names compare bytewise, and the reducer never depends on Unicode tables
(whose versions differ between clients). Clients SHOULD normalize names they create to NFC.
Folder listing order is bytewise UTF-8 order; applications sort for display.

### PT-5.3 Node record

Integer map keys (a record is stored once per node: at 1B nodes text keys would cost tens of
GB). Absent optional members are omitted, never `null`.

```cddl
NodeRecord = {
  ? 0: NodeId,              ; parent; absent only for ROOT
  ? 1: tstr,                ; name; absent only for ROOT
    2: uint,                ; kind: 0 folder, 1 file, 2 document, 3 mount, other values opaque
  ? 3: true,                ; deleted (present only when deleted)
  ? 4: SpaceId,             ; moved_to: present only when moved out of this space
  ? 5: SpaceId,             ; mount target: present iff kind == 3
  ? 6: { + tstr => bstr },  ; metadata fields (PT-7.5); absent when empty
  ? 7: [ + Head ],          ; version heads, sorted by version_id ascending; absent when none
  ? 8: DocState,            ; absent until the first accepted doc payload
}
NodeId  = bstr .size 16
SpaceId = bstr .size 16
OpPos   = [ seq: uint, idx: uint ]    ; log seq of the batch, index of the op in Batch.ops

Head = {
    0: bstr .size 32,       ; version_id
    1: OpPos,               ; position of the version / tombstone / moved op
    2: uint,                ; 0 version, 1 tombstone, 2 moved
  ? 3: bstr .size 32,       ; manifest_id (kind 0 only)
  ? 4: bstr .size 32,       ; edges_hash (kind 0 only)
  ? 5: uint,                ; fk_epoch: epoch of the K_fk that wraps fk
  ? 6: bstr .size 73,       ; fk: wrapped file key (crypto.md C-12.3 SymWrap, 73 B), bytes
                            ;   exactly as in the version payload's FkWrap
  ? 7: uint,                ; plaintext size
  ? 8: int,                 ; mtime, as in the version payload
  ? 9: tstr,                ; media type
  ? 10: SpaceId,            ; destination space (kind 2 only)
}

DocState = {
    0: tstr,                ; engine (from the payload header)
    1: uint,                ; engine_version (u32) of the last accepted payload
    2: bstr .size 32,       ; document state hash (PT-5.7)
    3: uint,                ; number of accepted payloads
    4: OpPos,               ; position of the last accepted payload
  ? 5: Snapshot,
}
Snapshot = {
    0: bstr .size 32,       ; manifest_id of the snapshot object
    1: uint,                ; at_seq: log position whose state it holds (SnapshotBody.seq)
    2: OpPos,               ; position of the snapshot op
  ? 3: uint,                ; fk_epoch
  ? 4: bstr .size 73,       ; fk (SymWrap under K_fk of fk_epoch, version_id := manifest_id)
}
```

- Why heads carry the wrapped file key, size, mtime and media type: after truncation
  (spec 6.7) the version op is gone, and a new client must still open and list the current
  content from the checkpoint alone. `edges_hash` lets readers still check spec 5.3.
  `parents` are not kept: heads are enough for the reducer (PT-5.5).
- The file key stays wrapped under `K_fk(node)` as in the version op (one key, one purpose):
  `FkWrap = bstr .size 73`, the crypto.md C-12.3 `SymWrap` (`0x01 || nonce(24) || ct(48)`)
  with `SymWrapAd::FileKey { space_id, epoch: fk_epoch, version_id }`; for a document
  `Snapshot` the AD's `version_id` is the snapshot's `manifest_id` (encoding.md E-9.3). The
  reducer stores the bytes verbatim and never opens them. `rewrap` ops replace it with a later
  epoch's wrap (PT-7.6).
- **Record limit.** The CBOR encoding of a record MUST NOT exceed 65,536 B. An op whose effect
  would make a record larger has no effect (`NoEffect::RecordTooLarge`); PT-12 #10.

### PT-5.4 The root node

- `ROOT = node_id 0^16`. The initial state of every space with no checkpoint is a tree whose
  only entry is `0x01 || 0^16 → {2: 0}` (record bytes `A1 02 00`); PT-3.5 gives its page.
- ROOT is never listed, has no parent or name, and cannot be moved, renamed, deleted,
  restored, created or tombstoned/moved out (those ops have no effect). `meta` ops on ROOT
  apply (space-wide metadata, e.g. which views a space publishes, spec 9.1). Version ops on
  ROOT apply (a promoted single file, PT-8.7).
- ROOT's kind is folder except in a space promoted from a non-folder node (PT-8.7).

### PT-5.5 Version heads (spec 8.2, 8.3)

For a `version`, `tombstone` or `moved` op with `version_id v` and `parents P` on node `n`:

- If `v` is already a head of `n`: no effect (`NoEffect::DuplicateVersion`).
- Otherwise `heads := sort_by_version_id( (heads \ P) ∪ {Head(v, pos, kind, ...)} )`. Parents
  that are not current heads are ignored. By induction over log order this gives exactly the
  versions without descendants, as long as writers list the heads they saw.
- **Winner** (spec 8.2: "highest log sequence number"): the head with the greatest
  `OpPos = (seq, idx)`, compared lexicographically. Ties on `seq` (two versions of one node in
  one batch) go to the later op in the batch (PT-12 #2).
- A node is **in conflict** iff it has more than one head.

### PT-5.6 Mounts as nodes

A node of kind 3 holds the child space ID in member 5. It is created only by a `mount` op
(PT-7.7), listed like any node, and resolved by the client into the child space
(client.md). The reducer allows ops on it like any node; giving it children in the parent space
is allowed but meaningless (clients SHOULD NOT).

### PT-5.7 Documents

The [supported Loro profile](../documents.md#merge-and-verification) uses
`TreeState::apply_document` with a digest computed by the verified client
fold. Hash the deterministic CBOR array of styled text runs, sorted string
fields, ordered string list and peer-sorted triples of peer ID, exclusive
counter and owning device using `DOC_STATE`. This binds the merge result and
the ownership needed to validate the next update. The full Loro history is
kept outside the node record. The client can recover it from a verified,
[self-contained snapshot](../document-checkpoints.md).

Calling the lower-level `TreeState::apply` with a raw `Input::Doc` still
computes the original opaque step under `OPAQUE_DOC_STATE`. This fallback
is used by synthetic tree tests and benchmarks. Its history-dependent
digest cannot substitute for a verified Loro digest in the SDK. The PoC
supersedes the milestone placeholder without a migration for those early
experimental document records.

---

## PT-6 Op payloads owned by this area

`encoding.md` owns `OpEnvelope`, the payload header and padding. This section owns the payload
**body** of kinds `tree` and `meta` (the bytes after the header). Bodies use text keys (they
are small and padded to 256 B anyway).

**Payload header of built-in kinds** (agreed with encoding.md E-9.2; PT-13 E3). Every non-doc
kind (`version`, `rewrap`, `meta`, `tree`, `mount`, `moved`, `tombstone`, `snapshot`, `view`,
`objection`) carries `engine = "fsync-tree"`. Writers use the current signed
policy version, initially 1. Before publishing a discard receipt or a
version-bound preview, raise `min_engine["fsync-tree"]` to 2. Preserve the other
entries and keep this minimum in later policies. The document engine has its
own version. See [the tree compatibility rule](../../../PROTOCOL.md#68-payloads-and-the-document-engine).
`doc_id` is the document's `node_id` for `doc` payloads and for
document `snapshot` payloads, and `null` for every other payload (including `tree` and `meta`;
their node is in the body). `doc` payloads carry their document engine (e.g. `"loro"`).
`PolicyBody.min_engine["fsync-tree"]` governs every `fsync-tree` payload, and
`min_engine[engine]` every `doc` payload of that engine (PT-7.1 rule 4, encoding.md E-9.2).

### PT-6.1 `tree` body

```cddl
TreeBody = CreateOp / MoveOp / RenameOp / DeleteOp / RestoreOp
CreateOp  = { "op": "create",  "node": NodeId, "parent": NodeId, "name": tstr, "kind": uint }
MoveOp    = { "op": "move",    "node": NodeId, "parent": NodeId, ? "name": tstr }
RenameOp  = { "op": "rename",  "node": NodeId, "name": tstr }
DeleteOp  = { "op": "delete",  "node": NodeId }
RestoreOp = { "op": "restore", "node": NodeId }
```

One action per op; the envelope's `node_tag` is `SpaceTagKey::node_tag(node)` =
`MAC(STK, "fsync node tag v1" || node)` (crypto.md C-13.2) of `"node"` (the node created
or acted on). Below, `MAC(STK, node)` abbreviates this. A move MAY rename in the same op
(common when a name collides).

### PT-6.2 `meta` body

```cddl
MetaBody = { "node": NodeId, "set": { + tstr => bstr / null } }
```

- Field names 1..=255 bytes; values ≤ 16,384 B; `null` removes the field. Values are opaque
  bytes to the reducer (applications put CBOR in them); they are stored verbatim, so there
  is no re-encoding ambiguity across implementations.
- The SDK reserves the `fsync.` prefix. Current conventions include the
  `fsync.space.name` text value on ROOT, `fsync.view.<name_tag>` publication
  descriptors, `fsync.document.tag.<name>` named snapshots,
  `fsync.document.boundary` for the empty boundary operation and
  `fsync.schema.v1.<name_hash>.<version>` typed metadata markers. Most use
  ordinary per-field ordering. Document history transitions also remove
  earlier tag descriptors (PT-7.8).
- `fsync.stream.v1` is a special root-only metadata operation. The client
  validates the complete signed event before the tree writes a journal
  record under PT-5.1. It never overwrites a node field with an event.
  This allows independent ordered streams and replay after checkpoint
  truncation. See [streams](../streams.md) for compaction and grant rules.

### PT-6.3 Inputs required from kinds owned elsewhere

The reducer consumes these decoded inputs; encoding.md defines their wire form (`plain` and
`ct` payloads). Each MUST provide at least the listed fields (PT-13 E4):

| Kind | Fields the reducer needs |
| --- | --- |
| `version` | node_id, version_id, parents, manifest_id, edges_hash; fk_epoch (the envelope epoch), fk (the 73-byte `FkWrap`); size, mtime, media type |
| `tombstone` | node_id, version_id, parents |
| `moved` | node_id, version_id, parents, destination space_id |
| `mount` | `MountBody = { name: tstr, parent: id16, node_id: id16, child_space: id16 }`: `node_id` is a fresh node (the mount node itself), plus `parent`, `name`, `child_space`; `MountPlain = { child_space: id16 }`; envelope `node_tag = MAC(STK, NODE_TAG, node_id)` of the new mount node (PT-7.1 rule 3) |
| `rewrap` | node_id, version_id, epoch, fk (73-byte `FkWrap`) |
| `doc` | doc_id (= node_id of the document node), engine, engine_version, the unpadded payload bytes |
| `snapshot` (document, header `doc_id` present, including ROOT) | `SnapshotBody = { seq: u64, state: h32, fk_wrap: FkWrap, node_id: id16 }` (encoding.md E-9.3): `node := SnapshotBody.node_id`, `at_seq := SnapshotBody.seq`, `state := SnapshotBody.state` (the PT-5.7 document state hash at `seq`), `fk := SnapshotBody.fk_wrap`, `fk_epoch :=` the envelope epoch; `manifest_id := SnapshotPlain.manifest_id` |
| `snapshot` (space-wide or object companion, null `doc_id`), `view`, `objection` | none: no effect on the tree |

**Input mapping (normative for client.md C-9.3, PT-13 L2).** Every op that passes the L3
checks of encoding.md E-9.3 (including the engine version rule, PT-7.1 rule 4) is passed to
the reducer in log order. Every operation consumes its position.

- `doc` → `Input::Doc(DocInput { node: header.doc_id, engine: header.engine, engine_version:
  header.engine_version, payload: the unpadded decrypted plaintext, header included })`
  (PT-5.7, PT-7.8). A `doc` op is never skipped: its `DocState` is part of the record, hence
  of the page plaintext and `state_hash`. For Loro the client first validates
  the update in a fresh engine and passes the resulting digest to `apply_document`.
- document `snapshot` → `Input::Snapshot`; space-wide `snapshot`, `view`, `objection` →
  `Input::NoTreeEffect` (the client still acts on them, e.g. records objections).
- an op failing L3 with the key held → `Input::Invalid(reason)` (PT-7.1).

---

## PT-7 The reducer

### PT-7.1 General rules

- **Order.** Ops apply in log order: batches by `seq`, ops by index in `Batch.ops`. The
  position `OpPos = (seq, idx)` is passed with every op. Only batches that passed spec 6.5
  verification reach the reducer.
- **Determinism.** The result of every op is a function of the tree state and the op alone.
  No clock, randomness, locale or local configuration.
- **No effect.** An op that fails a condition below leaves the state unchanged and returns
  `Outcome::NoEffect(reason)`. It is not an error and the client keeps applying the space
  (spec 7.1: "an op that had no effect remains in the log").
- Conditions common to every op, checked first, each → no effect:
  1. `ct` fails to decrypt **while the reader holds the key** (`Undecryptable`): the reader
     holds `SEK` of the op's epoch and AEAD opening fails. That is a faulty writer (the server
     cannot alter signed ops), and every key holder decides the same, so it is a
     deterministic no-effect (client.md `FaultyOp`). A **missing key** is different: see
     "Ops the reader cannot decrypt" below. It never produces `Undecryptable` and the op is
     never passed to `apply`.
  2. The body fails strict decoding (PT-0.3) or a field limit (`Malformed`).
  3. The envelope's `node_tag` differs from `MAC(STK, node)` for the node the op names
     (`TagMismatch`); keeps the server-visible tags honest for retention. For `mount` that
     node is the new mount node (`MountBody.node_id`, PT-6.3).
  4. **Engine version** (encoding.md E-9.2 is normative; this restates it). Let `V` =
     `PolicyBody.min_engine[engine]` of the newest `policy` keyring entry with index
     `< batch.keyring_len` (1 if none or the key is absent), where `engine` is the payload
     header's engine (`"fsync-tree"` for every non-doc kind, PT-6; the document engine
     for `doc`). A payload takes effect iff `engine_version <= V`, and is then interpreted
     with the semantics of **its own** `engine_version`. Both tree versions
     share the same restore operation (PT-7.4). A payload with `engine_version > V` has no effect
     (`EngineVersion`) on every client, including clients that implement that version, so
     new op semantics cannot make old and new clients diverge. There is no lower bound:
     payloads with `engine_version < V` still apply. This is exactly encoding.md's L3 check
     (E-9.3, `engine_version <= V`), which the client's `Input` builder applies (PT-13 L2).
     Kinds with no tree effect (`view`, `objection`, space `snapshot`) follow the same rule
     before the client acts on them. A client whose implemented version of the engine is
     `< V` MUST refuse to open the space (spec 6.8). `engine_version` is a `u32` everywhere
     (E-9.2, PT-9.2).
- **Ops the reader cannot decrypt** (spec 4.4 grant without history). A member whose first
  obtainable epoch is `f` does not hold `SEK_e` for `e < f`. Key availability is local, not a
  property of the log, so such ops MUST NOT be applied as no-effect (that would build a
  different tree from honest members'). Instead:
  - The client starts from the newest checkpoint whose `CheckpointRoot` it can open (the
    post-break checkpoint, PT-8.8) **even when the log before it is not truncated**, and
    applies only ops after that checkpoint (all in epochs `>= f`).
  - It MUST NOT verify, and MUST NOT object to, any checkpoint whose range `(S1, S2]`
    contains an op it cannot decrypt (PT-8.5); it neither rebases onto nor disputes it.
  - If no openable checkpoint exists yet, it has no verified tree for the space until one
    appears (client.md C-9.7).
- **Record lookups** read through the overlay, then the base tree (PT-8.6). A missing record
  that the state invariants guarantee (e.g. a parent on an ancestor walk) is
  `TreeError::Integrity`, not no-effect.
- **Record limit**: after computing the new record, PT-5.3's 64 KiB limit applies to every op.

Let `listed(r)` mean `r` is not ROOT, not deleted and has no `moved_to`; `L(r)` is its listing
key. "Update listing" means: if listed before, delete the old `L`; if listed after, put the
new `L` (a no-op when unchanged).

### PT-7.2 `create {node, parent, name, kind}`

No effect if: `node` exists (any state) (`NodeExists`); `parent` does not exist
(`UnknownParent`); name invalid (`InvalidName`); `kind == 3` (`InvalidKind`). Otherwise put
record `{0: parent, 1: name, 2: kind}` and its listing entry. Creating under a deleted or
moved-out parent is allowed (the node is then unreachable by path until the parent is
restored).

### PT-7.3 `move {node, parent, ?name}`

No effect if: `node == ROOT` (`IsRoot`); `node` or `parent` does not exist; name present and
invalid; or the **cycle check** fails:

```
a = parent; steps = 0
loop:
  if a == node: no effect (Cycle)            // includes parent == node
  if a == ROOT: ok
  a = record(a).parent; steps += 1
  if steps > MAX_WALK (4096): no effect (WalkLimit)
```

The walk follows `parent` regardless of deleted or moved state; it terminates because every
non-ROOT record's parent exists and the tree is acyclic (an invariant every op preserves; the
tree never removes records, PT-12 #9). `MAX_WALK` bounds the cost a hostile writer can impose
with a deep chain; honest trees are far shallower. Otherwise set `parent` (and `name`) and
update listing.

### PT-7.4 `rename`, `delete`, `restore`

- `rename {node, name}`: no effect if ROOT, unknown, or invalid name; else set name, update
  listing.
- `delete {node}`: no effect if ROOT, unknown, or already deleted (`AlreadyDeleted`); else set
  member 3, update listing (removes it). Descendants are not touched: O(1) for any subtree.
- `restore {node}`: no effect if unknown or not deleted (`NotDeleted`); else remove member 3,
  update listing (re-adds it under its *current* parent and name, if not moved out).
  Restore also clears `fsync.trash.discarded`. This includes version 1 restores
  accepted after the policy changed. A later deletion starts a new stay in Trash.
  Removed previews are recomputed on demand.
- An op on a deleted node applies and the node stays deleted (spec 7.1); likewise for
  moved-out nodes.
- **Tombstones are separate** (PT-12 #1): the `deleted` flag is driven only by tree
  `delete`/`restore`. A client deleting a node that has versions MUST put a `tombstone` (for
  server retention, spec 8.5) and a tree `delete` in the same batch; restoring puts a tree
  `restore` and, if the winning head is a tombstone, a `version` whose parent is it.

### PT-7.5 `meta {node, set}`

No effect if `node` is unknown. Otherwise, for each `(field, value)` in `set` (order
irrelevant: map keys are unique): `Some(v)` sets `meta[field] = v`, `null` removes it.
Last write in log order wins per field (spec 7.1) because ops apply in log order; no
timestamps are stored.

A metadata operation that names `fsync.trash.discarded` must come from
the owner, target a non-root node and use a batch whose tree minimum is at
least 2. This minimum applies to the signed policy for the batch. A version 1
metadata payload can also carry a receipt once the policy minimum reaches 2.
The client checks these conditions before reduction, even if the value is
`null`. A violation makes the entire operation `Malformed`, including
changes to other fields. A restore is a separate tree operation (PT-7.4).

Setting a non-null `fsync.trash.discarded` receipt on a deleted node also
removes all of that node's 98-byte derivative indexes from the journal, across
both slots and all sharing periods. Clearing the receipt, setting it on a live
node, and deleting a node without a receipt leave those indexes alone.

### PT-7.6 `version`, `tombstone`, `moved`, `rewrap`

- `version` / `tombstone` / `moved`: no effect if `node` unknown. `moved` on ROOT: no effect.
  Otherwise update heads per PT-5.5 with the fields of PT-6.3. `moved` additionally sets
  `moved_to = destination` (member 4) and updates listing (removes it). A `version` does not
  change `deleted`.
- `rewrap {node, version_id, epoch, fk}`: no effect if `node` unknown, `version_id` is not a
  current head of `node`, or that head has no `fk_epoch` or has `fk_epoch >= epoch`. Otherwise
  replace the head's `fk` and `fk_epoch`. (Non-head versions are not in the tree; their
  rewraps matter only to clients reading history from the log.)

### PT-7.7 `mount {node, parent, name, space}`

Fields from `MountBody` (PT-6.3): `node = node_id` (fresh), `parent`, `name`,
`space = child_space`. As `create` with `kind = 3` and member 5 = `space`, with the same
no-effect conditions (the `kind == 3` rule does not apply). Promotion (spec 7.5) appends a
`mount` op with a new `node_id` at X's parent and name, then `moved` ops for X and its live
descendants (PT-8.7 step 1).

### PT-7.8 `doc` and `snapshot`

- `doc` (node = header `doc_id`; every `doc` op passing L3 reaches the reducer, PT-6.3): no
  effect if the node is unknown, its kind is not 2 (`NotDocument`), or a `DocState`
  exists with a different `engine` (`EngineMismatch`). Otherwise
  the SDK supplies the verified digest (PT-5.7), increments `n`, sets
  `last = pos` and records the payload's engine version. Invalid updates
  advance only the operation position.
- Immediately before the first batch after a history-free grant, the
  verified client fold calls `restart_document`. Live documents receive
  new histories from visible content, hidden documents lose their shared
  histories and prior snapshot references are cleared. Named tag fields
  leave the tree. The batch advances the cursor. See
  [history boundaries](../document-checkpoints.md#grants-without-history).
- `snapshot` for a document (`at_seq` = `SnapshotBody.seq`, `state` = `SnapshotBody.state`,
  PT-6.3): no effect (`StaleSnapshot`) unless the node is a document with a
  `DocState`, `at_seq < pos.seq`, `at_seq >= DocState.last.seq`, `state == DocState.state`, and
  (if a snapshot exists) `at_seq >= Snapshot.at_seq`. Otherwise set `Snapshot`. So a snapshot is
  accepted only if no doc payload for that document landed between `at_seq` and the snapshot
  op; a checkpointer retries for documents that changed meanwhile.

### PT-7.9 Read operations

- `record(id)`: node-map `get`.
- `children(parent, after, limit)`: listing-map range over prefix `0x02 || parent`, returning
  `(name, node_id)` in key order. `count_children(parent)`: PT-3.10 `count`.
- `resolve(path)`: from ROOT, for each component, the first listing entry with prefix
  `0x02 || current || name || 0x00` (that is, the lowest `node_id` among same-named siblings,
  spec 7.1 "order them by node_id"); stop at a mount node and return it (the client continues
  in the child space). Cost per component: one listing seek (`height` pages cold).
- `ancestors(id)`: the parent walk of PT-7.3 (one node-map `get` per level).
- `path(id)`: ancestors plus names; `None` if any ancestor is deleted or moved out
  ("effectively deleted").

---

## PT-8 Checkpoints (spec 6.7)

### PT-8.1 Content

A checkpoint at log position `S` is the canonical tree of the reducer state after applying
every op with `seq <= S`. The checkpoint keyring entry carries
`CheckpointBody = {seq = S, head, edges_hash, state_hash, manifest_id}` (encoding.md E-6.3
defines its encoding). `state_hash` is the root page hash (PT-3.6). `edges_hash` is the
`CheckpointRoot`'s edge-list hash, `edges_hash([root page chunk_id])` =
`checkpoint::edges(cp).1` (PT-3.8, PT-4.3); the server requires it to equal
`mstate[owner, manifest_id].edges_hash` (server.md S-9.3.1). `manifest_id` names this object:

```cddl
CheckpointRoot = {
  "v": 1,
  "seq": uint,                   ; S
  "state_hash": bstr .size 32,
  "root": PageRef,               ; root page [chunk_id, ck, nonce] (PT-3.5)
  "level": uint,                 ; root page level
  "count": uint,                 ; total leaf entries
}
```

### PT-8.2 `CheckpointRoot` encryption

```
e        = the epoch of the newest `epoch` keyring entry with index < n,
           where n is the index of the checkpoint keyring entry
K        = K_ckpt_e = SpaceEpochKey::checkpoint_key() = KDF(SEK_e, "fsync checkpoint key v1", "")
nonce    = 24 random bytes
ad       = "fsync checkpoint root v1" || space_id (16) || u32_le(e) || u64_le(S) || state_hash (32)
object   = 0x01 (version) || suite (1 B, 0x01 for suite 1) || nonce || XChaCha20-Poly1305(K, nonce, CBOR(CheckpointRoot), ad)
manifest_id = H("fsync chunk id v1" || object)    ; the 5.2 chunk ID rule, so the server can verify it
```

- `e` needs no field: every verifier of the keyring knows it. Readers MUST check that the
  decrypted `seq` and `state_hash` equal the keyring entry's.
- A member who joined without history can open checkpoints signed in or after their first
  epoch; a removed member cannot open later ones.
- Not padded: its size is fixed except for the `uint`s.

### PT-8.3 Producing a checkpoint (checkpointer)

1. Hold a verified state at `S` (base checkpoint + overlay, PT-8.6), where every document is
   truncation-safe (PT-8.4).
2. `TreeState::checkpoint(cache, dk)`: run PT-3.11 with the overlay as mutations; seal new pages
   with `seal_data_chunk` under the current DK's cached `SpaceChunking` (PT-2.2, PT-3.7),
   copying `PageRef`s of unchanged children.
3. Build and seal the `CheckpointRoot` (PT-8.2) for the keyring index `n` the entry will take.
4. Upload new pages and the `CheckpointRoot` (PT-4.4), register edges bottom-up, then append
   the checkpoint keyring entry `{seq: S, head, edges_hash: checkpoint::edges(cp).1,
   state_hash, manifest_id}` (PT-8.1). If the keyring moved (`stale_keyring`), recompute `e`
   and re-seal the `CheckpointRoot` only (its edge list, and so `edges_hash`, is unchanged).
5. The new tree becomes the client's base; the overlay is cleared up to `S`.

### PT-8.4 Truncation safety of documents

A document record is **truncation-safe** iff it has no `DocState`, or it has a `Snapshot` with
`at_seq >= DocState.last.seq`. A checkpointer MUST NOT sign a checkpoint in which any document
is not truncation-safe, because the server may truncate the doc payloads behind it. Procedure
(client.md owns the loop): pick `S0`; write snapshots (PT-5.7) for documents changed since the
previous checkpoint; append them as `snapshot` ops with `SnapshotBody.seq = S0` (`at_seq`)
and `SnapshotBody.state` = the document's `DocState.state` at `S0`; checkpoint at the
resulting `S` if all were accepted (PT-7.8), else repeat for the rejected ones. Verifiers treat
an unsafe document record as a checkpoint mismatch (PT-8.5 step 5). Only records changed since
the previous checkpoint need checking, so this stays proportional to changes.

### PT-8.5 Incremental verification (spec 6.7)

Given a verified checkpoint `C1 = (S1, R1)` (root `PageRef`, hash `H1`) and the verified log
`(S1, S2]`, a verifier checks checkpoint entry `C2 = (S2, head2, E2, H2, M2)`
(`E2` = its `edges_hash`). **Precondition:** the verifier can decrypt every op in
`(S1, S2]` (PT-7.1 "Ops the reader cannot decrypt"); otherwise it skips the checkpoint
entirely: no verification result, no objection.

1. `S2 > S1` and `head2` equals the verified head chain at `S2`.
2. **Semantics:** fold `(S1, S2]` onto `C1` (PT-8.6) and compute the canonical root hash
   `H2'` (`TreeState::state_hash`, hashing only, no sealing). Require `H2' == H2`.
3. Fetch and open `M2` (PT-8.2); require `seq == S2`, `state_hash == H2`, and
   `checkpoint::edges(M2).1 == E2`.
4. **Storage:** walk `C2`'s stored tree from `M2.root` against `C1`'s with PT-3.13's diff, by
   hash. For each branch entry of a `C2` page: if `C1` has a branch entry with the same
   `(key, hash)` and the *same* `PageRef`, skip the subtree (it is `C1`'s verified page).
   Otherwise fetch the child and apply PT-3.9 (which checks it hashes to the entry's hash),
   recursively. An honest checkpointer reuses `PageRef`s (PT-3.7), so this reads only the
   new pages: cost proportional to the changes, not to the space.
5. Every document record that changed in `(S1, S2]` is truncation-safe (PT-8.4).

Any failure means the verifier SHOULD append an `objection` op naming the checkpoint (spec 6.7;
client.md). Steps 2 and 4 together establish that the stored pages are exactly the canonical
pages of the correct state.

### PT-8.6 Loading a checkpoint, folding the tail, partial sync

- **New client** (spec 6.7): verify the keyring; take the newest checkpoint without an
  objection; open its `CheckpointRoot`; build a `Reader` on its root (via = `manifest_id`);
  replay the log after `S` into the overlay, fetching the pages each op touches.
- **Member without history** (PT-7.1 "Ops the reader cannot decrypt"): MUST start from the
  newest checkpoint whose `CheckpointRoot` it can open (signed in an epoch `>= f`), even when
  the log is retained from genesis; replaying from genesis would skip undecryptable ops and
  build a different tree.
- **Overlay.** `TreeState` = base `Reader` (or the PT-5.4 initial tree) + overlay
  `BTreeMap<key, Option<value>>` of every key changed since the base. Reads check the overlay
  first; range scans merge the overlay with the base cursor. The client persists the overlay
  in its `LocalStore` (client.md) with the base `CheckpointRoot` ID and the position of the
  last applied op.
- Each op reads `O(1)` records except `move` (one per ancestor of the new parent), so applying
  an op costs about `(1 + depth) × height` page reads cold and close to zero warm (spec 7.1
  "depth times log of the tree size").
- **Local materialization.** A client that is not a checkpointer MAY periodically run
  PT-3.11 into its local store (sealing with DK, or hash-only) to keep the overlay small;
  the result is identical to what a checkpointer would compute.
- **Whole-tree clients** (music player): fetch every page once (`Reader::prefetch_all`), keep
  them in the local store, and keep applying the tail.

### PT-8.7 Promotion and the seq-0 checkpoint (spec 7.5)

The child space `S′` starts with a checkpoint at `seq = 0` built by the admin with `Builder`,
followed by version batches in `S′` that carry the heads:

1. **Seq-0 checkpoint: structure only.** X becomes `S′`'s ROOT record (X's kind and metadata,
   plus `fsync.space.name` as client.md C-14.2 sets it; no parent or name; X's name stays on
   the parent's mount node), and X's **live** descendants keep their `node_id`s, kinds,
   names and metadata, with `parent = ROOT` for X's direct children (agreed with client.md
   C-14.2 step 1). A descendant is live iff it is reachable from X through the listing map:
   it and every ancestor up to (excluding) X are not deleted and not moved out. This is
   what keeps every carried record's parent present in `S′` (a non-deleted node under a
   deleted folder is not reachable and is not carried). Deleted descendants, and everything
   below them, stay in the parent space behind their `moved` / tombstone history; no record
   in the seq-0 tree has the `deleted` flag. Records carry
   **no heads** (member 7 absent) and no `DocState`. Remove old document
   tags. Any configured parent-only fields of X stay on the mount. Nobody can verify the checkpoint against
   ops; it is trusted as the admin's genesis, and PT-3.9 checks still apply on every read.
   Its `CheckpointBody` is `{seq: 0, head: 0^32, edges_hash, state_hash, manifest_id}`.
2. **Version batches in `S′`.** `S′`'s entries in the request are exactly `[genesis,
   epoch 0, checkpoint]` (inherited members appear only in `GenesisBody.members`; no
   separate `member` entries, server.md S-9.3.3, client.md C-14.2). The same
   `KeyringAppend` carries, after them, one or more batches for `S′`, signed with
   `keyring_len = 3` and `seen = (0, HEAD_0)`. For each live document the
   client emits fresh Loro updates for visible content, including X when it
   becomes the child root. These batches also hold one `version` op per current head
   of kind version of X and of each live descendant (step 1): envelope `node_tag` under
   `S′`'s STK (ROOT's tag for X), the same `manifest_id` and `edges_hash` as the head, `parents = []` (so `version_id` is recomputed
   in `S′`), size, mtime and media type copied, and the FK re-wrapped under `S′` epoch 0:
   `sym_wrap(K_fk(node) of SEK′_0, FK, SymWrapAd::FileKey{space_id′, 0, version_id′})`.
   Tombstone and moved heads are not carried. Several batches are allowed within the
   request limits of server.md S-9.3: at most 256 batches and at most 33,554,432 bytes of
   encoded `KeyringAppend` (`len(cbor(KeyringAppend))`, entries and batches together, next
   to the 1..=4096 entries limit). A subtree whose heads do not fit within both limits
   cannot be promoted in one request: client.md C-8.5/C-14.2 checks both before sending and
   fails with `Error::TxTooLarge`.
3. **Why ops, not tree records.** The server authorizes reads and keeps content alive only
   through `space_manifest` references and manifest edges (server.md S-9.4.7). Leaf pages
   list only document-snapshot edges (PT-3.8), so heads inside the seq-0 tree would give `S′`
   no reference to the content: every `chunks/read` in `S′` would fail, and the content would
   be garbage-collected once the parent's superseded versions age out. Version ops in `S′`
   register the references; `check_manifest_ref` accepts them because the owner is the same
   and the signer is a member of both spaces.
4. **Order.** server.md S-9.3 commits a request's entries before its batches (step 6, then
   step 9 with `expected_keyring_len` = length after the entries, 3), so the checkpoint exists
   at seq 0 and the version batches land at `S′` seq 1, 2, …; the reducer applies them to the
   seq-0 tree (version ops on existing nodes, including ROOT, PT-5.4). The parent's `mount`,
   `moved` and tree `delete` batch is in the same request.

### PT-8.8 History break (spec 4.4)

After a grant without history, the new member can read nothing before the break, so: the
granting client MUST (client.md) append the `rewrap` ops and then write a checkpoint signed in
the new epoch, so the new member has a root they can open. Thanks to PT-3.7 this costs only the
pages the rewraps change plus a new `CheckpointRoot`, not a rewrite of the tree. Document
snapshots wrapped under old epochs remain unreadable to that member until a new snapshot is
written (PT-12 #7).

---

## PT-9 Public Rust APIs

### PT-9.1 `fsync-prolly`

```rust
#![forbid(unsafe_code)]
use core::ops::Bound;

pub use fsync_proto::ids::{ChunkId, ManifestId};   // the only definitions (encoding.md E-16.2)
use fsync_crypto::secret::{ChunkKey, MacKey};       // secret key types come only from crypto
use fsync_chunk::{ChunkRef, SpaceChunking};
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct PageHash(pub [u8; 32]);
/// PT-3.5 `PageRef`. Built from the `ChunkRef` returned by `seal_data_chunk` (len dropped).
#[derive(Clone)]
pub struct PageRef { pub id: ChunkId, pub ck: ChunkKey, pub nonce: [u8; 19] }   // ck zeroizes on drop
impl PageRef {
    pub fn from_chunk_ref(r: &ChunkRef) -> Self;
    /// `fsync_chunk::open_data_chunk_unsized(&id, &ck, &nonce, container)` (PT-3.9 check 1, PT-13 K1).
    pub fn open(&self, container: &[u8]) -> Result<Vec<u8>, ProllyError>;
}

pub struct TreeKeys { /* state, boundary: MacKey (zeroize on drop) */ }
impl TreeKeys { pub fn new(state: MacKey, boundary: MacKey) -> Self; }

#[derive(Clone, Copy, Debug)]
pub struct Params { pub min: u32, pub target: u32, pub max: u32 }
pub const PARAMS_V1: Params;
pub const FORMAT_V1: u64 = 1;

#[derive(Clone, Debug)]
pub struct Root { pub hash: PageHash, pub level: u8, pub count: u64, pub page: Option<PageRef> }

pub struct BranchEntry { pub key: Vec<u8>, pub hash: PageHash, pub count: u64, pub child: Option<PageRef> }
pub enum Page { Leaf(Vec<(Vec<u8>, Vec<u8>)>), Branch { level: u8, entries: Vec<BranchEntry> } }

pub mod page {
    pub fn encode(p: &super::Page) -> Result<(Vec<u8>, usize /* PageBody length */), super::ProllyError>;
    pub fn decode(plaintext: &[u8]) -> Result<super::Page, super::ProllyError>;
    pub fn hash(keys: &super::TreeKeys, body: &[u8]) -> super::PageHash;
    pub fn cut_after(keys: &super::TreeKeys, p: &super::Params, level: u8, key: &[u8],
                     weight: u32, size: u64, n: usize) -> bool;
    pub fn leaf_weight(key: &[u8], value: &[u8]) -> u32;
    pub fn branch_weight(key: &[u8], count: u64) -> u32;
}

pub struct SealedPage { pub r#ref: PageRef, pub level: u8, pub ciphertext: Vec<u8>,
                        pub edges: Vec<ChunkId>, pub edges_hash: [u8; 32] }

pub trait LeafEdges { fn edges(&self, key: &[u8], value: &[u8], out: &mut Vec<ChunkId>); }
pub struct NoEdges;
impl LeafEdges for NoEdges { /* nothing */ }

pub trait PageStore { async fn get_pages(&self, via: &ChunkId, ids: &[ChunkId]) -> Result<Vec<Vec<u8>>, StoreError>; }
pub trait PageSink  { async fn put_pages(&self, pages: &[SealedPage]) -> Result<(), StoreError>; }
pub struct MemPageStore { /* RefCell<HashMap<ChunkId, Vec<u8>>> */ }   // impl PageStore + PageSink
pub struct CountingStore<S> { /* inner, Cell counters */ }
impl<S> CountingStore<S> { pub fn stats(&self) -> StoreStats; pub fn reset(&self); }
pub struct StoreStats { pub calls: u64, pub pages: u64, pub bytes: u64 }

pub struct PageCache { /* lru::LruCache<ChunkId, Rc<VerifiedPage>>, byte budget, pinned set */ }
impl PageCache { pub fn new(budget_bytes: usize) -> Self; pub fn clear(&mut self); }

pub struct Reader<S: PageStore> { /* store, keys, params, RefCell<PageCache>, root, via */ }
impl<S: PageStore> Reader<S> {
    pub fn new(store: S, keys: TreeKeys, params: Params, root: Root, via: ChunkId, cache: PageCache) -> Self;
    pub fn empty(store: S, keys: TreeKeys, params: Params, cache: PageCache) -> Self;
    pub fn root(&self) -> &Root;
    pub async fn get(&self, key: &[u8]) -> Result<Option<Vec<u8>>, ProllyError>;
    pub async fn get_many<K: AsRef<[u8]>>(&self, keys: &[K]) -> Result<Vec<Option<Vec<u8>>>, ProllyError>;
    pub fn range<'a>(&'a self, lo: Bound<&[u8]>, hi: Bound<&[u8]>) -> Cursor<'a, S>;
    pub async fn count(&self, lo: Bound<&[u8]>, hi: Bound<&[u8]>) -> Result<u64, ProllyError>;
    pub async fn prefetch_all(&self, sink: &impl PageSink) -> Result<u64, ProllyError>;
    pub fn store(&self) -> &S;
}
pub struct Cursor<'a, S: PageStore> { /* stack of (page, index) */ }
impl<S: PageStore> Cursor<'_, S> {
    pub fn with_read_hint(self, entries: usize) -> Self;
    pub async fn next(&mut self) -> Result<Option<(Vec<u8>, Vec<u8>)>, ProllyError>;
}

pub type Mutations = alloc::collections::BTreeMap<Vec<u8>, Option<Vec<u8>>>;

/// PT-3.11. Hash-only: new pages are unsealed; children of new pages are new or old refs.
pub async fn apply<S: PageStore>(r: &Reader<S>, m: &Mutations) -> Result<Update, ProllyError>;
pub struct Update { pub root: Root, pub new_pages: Vec<NewPage> }      // children before parents
pub struct NewPage { pub level: u8, pub page: Page, pub hash: PageHash } // Branch children: Child::Old(PageRef) | Child::New(index)

/// Seal new pages bottom-up with `fsync_chunk::seal_data_chunk(chunking, ..)`, filling
/// PageRefs from the returned ChunkRefs; returns the root with `page` set.
pub fn seal(u: Update, chunking: &SpaceChunking, edges: &dyn LeafEdges)
    -> Result<(Root, Vec<SealedPage>), ProllyError>;

/// PT-3.12 streaming builder; `chunking = None` builds hash-only (no SealedPage output).
pub struct Builder<'k> { /* per-level chunkers */ }
impl<'k> Builder<'k> {
    pub fn new(keys: &'k TreeKeys, params: Params, chunking: Option<&'k SpaceChunking>,
               edges: &'k dyn LeafEdges) -> Self;
    pub fn push(&mut self, key: &[u8], value: &[u8], out: &mut Vec<SealedPage>) -> Result<(), ProllyError>;
    pub fn finish(self, out: &mut Vec<SealedPage>) -> Result<Root, ProllyError>;
}

/// PT-3.13
pub fn diff<'a, S: PageStore, T: PageStore>(a: &'a Reader<S>, b: &'a Reader<T>) -> Diff<'a, S, T>;
impl<S: PageStore, T: PageStore> Diff<'_, S, T> {
    pub async fn next(&mut self) -> Result<Option<(Vec<u8>, Option<Vec<u8>>, Option<Vec<u8>>)>, ProllyError>;
}
/// PT-8.5 step 4
pub async fn verify_stored<S: PageStore>(prev: &Reader<S>, next: &Reader<S>) -> Result<VerifyStats, ProllyError>;
pub struct VerifyStats { pub pages_fetched: u64, pub bytes_fetched: u64 }

#[derive(Debug, thiserror::Error)]
pub enum ProllyError {
    #[error("store: {0}")] Store(#[from] StoreError),
    #[error("page {0:?} failed integrity check: {1}")] Integrity(ChunkId, &'static str),
    #[error("key out of order")] KeyOrder,
    #[error("key too large")] KeyTooLarge,
    #[error("value too large")] ValueTooLarge,
}
#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("page not found: {0:?}")] NotFound(ChunkId),
    #[error("transport: {0}")] Transport(String),
}
```

### PT-9.2 `fsync-tree`

```rust
#![forbid(unsafe_code)]
pub use fsync_prolly::{PageStore, PageSink, PageHash, PageRef};
pub use fsync_proto::ids::{ChunkId, ManifestId, NodeId, SpaceId};   // only definitions; re-exported
use fsync_crypto::secret::{AeadKey, DedupKey, SpaceTagKey};          // crypto's secret types only
use fsync_chunk::SpaceChunking;
pub const ROOT: NodeId = NodeId([0; 16]);
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)] pub struct OpPos { pub seq: u64, pub idx: u32 }
pub mod kind { pub const FOLDER: u64 = 0; pub const FILE: u64 = 1; pub const DOCUMENT: u64 = 2; pub const MOUNT: u64 = 3; }

pub const ENGINE: &str = "fsync-tree";
pub const ENGINE_VERSION: u32 = 2;   // highest supported version, spaces start at 1
pub const MAX_NAME: usize = 1024; pub const MAX_FIELD: usize = 255; pub const MAX_META_VALUE: usize = 16384;
pub const MAX_RECORD: usize = 65536; pub const MAX_WALK: u32 = 4096;

pub struct NodeRecord {
    pub parent: Option<NodeId>, pub name: Option<String>, pub kind: u64, pub deleted: bool,
    pub moved_to: Option<SpaceId>, pub mount: Option<SpaceId>,
    pub meta: BTreeMap<String, Vec<u8>>, pub heads: Vec<Head>, pub doc: Option<DocState>,
}
impl NodeRecord {
    pub fn encode(&self) -> Vec<u8>;
    pub fn decode(b: &[u8]) -> Result<Self, TreeError>;
    pub fn winner(&self) -> Option<&Head>;
    pub fn in_conflict(&self) -> bool;
    pub fn listed(&self, id: NodeId) -> bool;
}
pub struct Head { pub version_id: [u8; 32], pub pos: OpPos, pub kind: HeadKind, pub manifest_id: Option<[u8; 32]>,
                  pub edges_hash: Option<[u8; 32]>, pub fk_epoch: Option<u32>, pub fk: Option<Vec<u8>>,
                  pub size: Option<u64>, pub mtime: Option<i64>, pub media_type: Option<String>,
                  pub dest: Option<SpaceId> }
pub enum HeadKind { Version, Tombstone, Moved }
pub struct DocState { pub engine: String, pub engine_version: u32, pub state: [u8; 32], pub n: u64,
                      pub last: OpPos, pub snapshot: Option<DocSnapshot> }
pub struct DocSnapshot { pub manifest_id: [u8; 32], pub at_seq: u64, pub pos: OpPos,
                         pub fk_epoch: Option<u32>, pub fk: Option<Vec<u8>> }

pub mod keys {
    pub fn node_key(id: NodeId) -> [u8; 17];
    pub fn listing_key(parent: NodeId, name: &str, id: NodeId) -> Vec<u8>;
    pub fn listing_prefix(parent: NodeId) -> [u8; 17];
    pub fn parse(key: &[u8]) -> Result<Key, TreeError>;  // Key::Node(id) | Key::Listing{parent, name, id}
    pub fn valid_name(name: &str) -> bool;
}

pub enum TreeOp {
    Create { node: NodeId, parent: NodeId, name: String, kind: u64 },
    Move { node: NodeId, parent: NodeId, name: Option<String> },
    Rename { node: NodeId, name: String },
    Delete { node: NodeId },
    Restore { node: NodeId },
}
pub struct MetaOp { pub node: NodeId, pub set: BTreeMap<String, Option<Vec<u8>>> }
pub mod payload {   // PT-6
    pub fn encode_tree(op: &super::TreeOp) -> Vec<u8>;
    pub fn decode_tree(body: &[u8]) -> Result<super::TreeOp, super::Malformed>;
    pub fn encode_meta(op: &super::MetaOp) -> Vec<u8>;
    pub fn decode_meta(body: &[u8]) -> Result<super::MetaOp, super::Malformed>;
}

/// One decrypted, decoded op. The client builds it from the envelope + payload (PT-6.3).
pub enum Input {
    Tree(TreeOp), Meta(MetaOp),
    Version(VersionInput), Mount(MountInput), Rewrap(RewrapInput),
    Doc(DocInput), Snapshot(SnapshotInput),
    NoTreeEffect,                 // view, objection, space snapshot (PT-6.3 input mapping)
    Invalid(NoEffect),            // undecryptable (key held), malformed, tag mismatch, engine version (PT-7.1)
}   // an op whose key the reader lacks is never turned into an Input (PT-7.1)
pub struct VersionInput { pub node: NodeId, pub version_id: [u8; 32], pub parents: Vec<[u8; 32]>, pub kind: HeadKind,
                          pub manifest_id: Option<[u8; 32]>, pub edges_hash: Option<[u8; 32]>,
                          pub fk_epoch: Option<u32>, pub fk: Option<Vec<u8>>, pub size: Option<u64>,
                          pub mtime: Option<i64>, pub media_type: Option<String>, pub dest: Option<SpaceId> }
pub struct MountInput { pub node: NodeId, pub parent: NodeId, pub name: String, pub space: SpaceId }
pub struct RewrapInput { pub node: NodeId, pub version_id: [u8; 32], pub epoch: u32, pub fk: Vec<u8> }
/// `doc` op: node = header.doc_id, payload = the unpadded decrypted plaintext, header included (PT-5.7, PT-6.3).
pub struct DocInput { pub node: NodeId, pub engine: String, pub engine_version: u32, pub payload: Vec<u8> }
/// Document `snapshot` op: at_seq = SnapshotBody.seq, state = SnapshotBody.state, fk = SnapshotBody.fk_wrap,
/// manifest_id = SnapshotPlain.manifest_id, fk_epoch = envelope epoch (PT-6.3, encoding.md E-9.3).
pub struct SnapshotInput { pub node: NodeId, pub manifest_id: [u8; 32], pub at_seq: u64, pub state: [u8; 32],
                           pub fk_epoch: Option<u32>, pub fk: Option<Vec<u8>> }

pub enum Outcome { Applied, NoEffect(NoEffect) }
pub enum NoEffect { Undecryptable, Malformed, TagMismatch, EngineVersion, NodeExists, UnknownNode,
                    UnknownParent, InvalidName, InvalidKind, IsRoot, Cycle, WalkLimit, AlreadyDeleted,
                    NotDeleted, DuplicateVersion, NotAHead, StaleRewrap, NotDocument, EngineMismatch,
                    StaleSnapshot, RecordTooLarge }

/// K_state and K_bound (PT-2.1): `TreeKeys::new(stk.tree_state_key(), stk.tree_boundary_key())`,
/// calling only crypto.md's `SpaceTagKey` methods.
pub fn tree_keys(stk: &SpaceTagKey) -> fsync_prolly::TreeKeys;
/// PT-2.2: one cached `Arc<SpaceChunking>` per DK (rebuilt only when the DK differs, `ct_eq`).
pub struct ChunkingCache { /* Option<(DedupKey, Arc<SpaceChunking>)> */ }
impl ChunkingCache { pub fn new() -> Self; pub fn get(&mut self, dk: &DedupKey) -> std::sync::Arc<SpaceChunking>; }
/// PT-5.7
pub fn opaque_doc_step(prev: &[u8; 32], payload: &[u8]) -> [u8; 32];

pub struct TreeState<S: PageStore> { /* Reader<S>, overlay: BTreeMap<Vec<u8>, Option<Vec<u8>>>, dirty: BTreeSet<Vec<u8>>, last: Option<OpPos> */ }
impl<S: PageStore> TreeState<S> {
    pub fn initial(store: S, keys: TreeKeys, cache: PageCache) -> Self;                       // PT-5.4
    pub fn from_checkpoint(reader: Reader<S>, seq: u64) -> Self;
    pub fn from_parts(reader: Reader<S>, overlay: Overlay, last: Option<OpPos>) -> Self;     // reload
    pub async fn apply(&mut self, pos: OpPos, input: Input) -> Result<Outcome, TreeError>;  // pos strictly increasing
    pub async fn record(&self, id: NodeId) -> Result<Option<NodeRecord>, TreeError>;
    pub async fn records_by_id(&self, ids: &[NodeId]) -> Result<Vec<Option<NodeRecord>>, TreeError>;
    pub async fn children(&self, parent: NodeId, after: Option<(&str, NodeId)>, limit: usize)
        -> Result<Vec<(String, NodeId)>, TreeError>;
    pub async fn count_children(&self, parent: NodeId) -> Result<u64, TreeError>;
    pub async fn resolve(&self, path: &[&str]) -> Result<Option<NodeId>, TreeError>;
    pub async fn path(&self, id: NodeId) -> Result<Option<Vec<String>>, TreeError>;
    pub fn overlay(&self) -> &Overlay;
    /// Keys changed (put or deleted in the overlay) since the previous call, with their current
    /// overlay value, in key order; clears the dirty set. For incremental persistence of the
    /// overlay (client.md C-11.2). `checkpoint` and `from_*` reset it.
    pub fn take_dirty(&mut self) -> Vec<(Vec<u8>, Option<Vec<u8>>)>;
    pub fn last_applied(&self) -> Option<OpPos>;
    pub async fn state_hash(&self) -> Result<PageHash, TreeError>;                         // hash-only PT-3.11
    /// PT-8.3 step 2, rebases. Seals with `seal(u, &chunking.get(dk), ..)` (PT-2.2, PT-3.7).
    pub async fn checkpoint(&mut self, chunking: &mut ChunkingCache, dk: &DedupKey)
        -> Result<CheckpointPages, TreeError>;
    pub async fn unsafe_documents(&self) -> Result<Vec<NodeId>, TreeError>;                // PT-8.4, overlay keys only
}
pub struct Overlay(pub BTreeMap<Vec<u8>, Option<Vec<u8>>>);
pub struct CheckpointPages { pub root: Root, pub pages: Vec<SealedPage> }

pub mod checkpoint {   // PT-8.1, PT-8.2, PT-8.5
    pub struct CheckpointRoot { pub seq: u64, pub state_hash: PageHash, pub root: PageRef, pub level: u8, pub count: u64 }
    /// `k_ckpt` = `SpaceEpochKey::checkpoint_key()` of epoch `e` (PT-2.3, PT-8.2).
    pub fn seal(k_ckpt: &AeadKey, space: SpaceId, epoch: u32, cp: &CheckpointRoot) -> (ManifestId, Vec<u8>);
    pub fn open(k_ckpt: &AeadKey, space: SpaceId, epoch: u32, seq: u64, state_hash: &PageHash,
                object: &[u8]) -> Result<CheckpointRoot, TreeError>;
    /// Edge list `[root.id]` and its edges_hash: the CheckpointBody `edges_hash` (PT-8.1).
    pub fn edges(cp: &CheckpointRoot) -> (Vec<ChunkId>, [u8; 32]);
    pub async fn verify_incremental<S: PageStore>(prev: &Reader<S>, folded: &TreeState<S>,
        next: &CheckpointRoot, next_reader: &Reader<S>) -> Result<VerifyReport, TreeError>;
}
pub struct LeafSnapshotEdges;   // impl LeafEdges: Snapshot manifest_ids of records (PT-3.8)

#[derive(Debug, thiserror::Error)]
pub enum TreeError {
    #[error(transparent)] Prolly(#[from] fsync_prolly::ProllyError),
    #[error("tree integrity: {0}")] Integrity(&'static str),
    #[error("op position not increasing")] Order,
    #[error("checkpoint mismatch: {0}")] CheckpointMismatch(&'static str),
    #[error("space requires tree engine version {0}")] UnsupportedEngine(u32),
}
pub struct Malformed;
```

API notes:

- `TreeState` is generic over the store; the client's FFI handle wraps it behind a concrete
  store type, so no generics reach the FFI edge (architecture.md).
- `apply` takes `&mut self` and is not reentrant; one task applies ops per space.
- Returned records are owned values; nothing borrows the cache across an `.await`.
- These signatures are normative for callers (client.md C-23.4): payload bodies are built
  with `payload::{encode_tree, encode_meta}` (there is no `codec` module here); overlay
  persistence uses `TreeState::take_dirty`.
- Type ownership: `ChunkId`, `ManifestId`, `NodeId`, `SpaceId` come only from
  `fsync_proto::ids` (re-exported by `fsync-prolly` and `fsync-tree`); secret key
  types (`ChunkKey`, `DedupKey`, `SpaceTagKey`, `SpaceEpochKey`, `AeadKey`, `MacKey`) only
  from `fsync_crypto::secret`. Neither crate defines its own.

---

## PT-10 Crates, dependencies, tests

### PT-10.1 Dependencies (workspace versions)

| Crate | Dependencies | Dev-dependencies |
| --- | --- | --- |
| `fsync-prolly` | `fsync-crypto`, `fsync-chunk`, `fsync-proto` (IDs only), `thiserror 2.0.21`, `zeroize 1.9.2`, `lru 0.19.2` | `proptest 1.12.0`, `pollster 1.0.3`, `ciborium 0.2.2` |
| `fsync-tree` | `fsync-prolly`, `fsync-proto` (CBOR codec E-16.1, incl. `MapDecoder::req_int`/`opt_int` and `Decoder::map_entries`, PT-0.3; IDs), `fsync-crypto`, `fsync-chunk`, `thiserror 2.0.21`, `zeroize 1.9.2` | `proptest 1.12.0`, `pollster 1.0.3` |
| `fsync-bench` (not portable) | `fsync-tree`, `fsync-prolly`, `fsync-chunk`, `fsync-crypto`, `fsync-proto`, `fsync-server = { workspace = true, features = ["testing"] }` (library; `testing::commit_batch`, server.md S-16.1, for W3), `rayon 1.12.0`, `clap 4.6.10` (`derive`), `pollster 1.0.3`, `hdrhistogram 7.6.0`, `memmap2 0.9.12`, `serde 1.0.230`, `serde_json 1.0.157` | — |

Probed in `/tmp/design-prolly`: the portable set (`blake3 1.8.9`, `chacha20poly1305 0.11.0`,
`ciborium`, `lru`, `thiserror`, `zeroize`, plus `getrandom 0.4` `wasm_js`) builds for
`wasm32-unknown-unknown`, including an `async fn` in a trait without `Send`. The bench set
builds natively. No `rand` crate: the generator is counter-based (PT-11.2).

### PT-10.2 Tests and vectors

- `testvectors/prolly.json` (generated by a `fsync-prolly` test with fixed `K_state`,
  `K_bound`, DK): boundary PRF values and cut decisions; pages of a 1,000-entry tree with
  `PARAMS_V1` and with tiny params; their `PageBody` hex, hashes, chunk IDs; root hash.
- `testvectors/tree.json` (`fsync-tree`): a fixed STK; the PT-5.4 initial state hash; a
  sequence of ~200 ops covering every rule and no-effect reason, with the outcome of each and
  the state hash after each; record encodings; a `CheckpointRoot` with fixed nonce.
  The separate `engine_2` sequence starts from the same initial state and records
  the private indexes and receipt after each step. It covers two sharing periods,
  both slots, a matching prefix in an ordinary stream, a second file, discard,
  a version 1 restore and a fresh deletion.
- Property tests: PT-3.11 incremental = canonical; reducer replay in one go = replay split
  across a checkpoint at a random position (checkpoint + fold = full replay); the listing
  invariant (PT-5.1) and acyclicity after every op; strict decoders reject every mutated
  encoding.
- Every rule cites its section, e.g. `/// spec 7.1 cycle rule, PT-7.3`.

---

## PT-11 Benchmark plan (`fsync-bench`, spec 16 "Tree at scale")

### PT-11.1 What is measured (spec 16)

| ID | Measurement | Sizes |
| --- | --- | --- |
| M1 | Page size: plaintext and ciphertext bytes per page (mean, p50, p90, p99, max) per level and map; pages per level; height; total bytes | 10M, 100M, 1B |
| M2 | Page reads per operation: open path (R1), list folder (R2), move ancestor check (R3), for three cache states | 10M, 100M, 1B |
| M3 | Checkpoint cost after K ops: pages written, bytes written, edges to register, time to compute and seal; verification pages and time | 10M, 100M, 1B; K = 10^3, 10^4, 10^5, 10^6 |
| M4 | Write rate one space sustains: batches/s and ops/s through the server commit path; through client verification (spec 6.5); through the reducer | log-independent of tree size for the server; 10M, 100M, 1B for the reducer |

Plus M5 page-size variants (targets 4, 8, 16 KiB at 10M and 100M, for the PT-3.4 freeze rule),
M6 adversarial forced-cut run (PT-3.14), M7 whole-tree download (bytes, pages, time to verify).

### PT-11.2 Deterministic generator

- Counter-based: `rnd(tag, i) = splitmix64(seed ^ splitmix64(tag) ^ splitmix64(i))`
  (`splitmix64` is the standard finalizer: `z += 0x9E3779B97F4A7C15; z = (z ^ (z>>30)) *
  0xBF58476D1CE4E5B9; z = (z ^ (z>>27)) * 0x94D049BB133111EB; z ^ (z>>31)`), `seed = 0xF070_5EED`.
  Any node's attributes are computable from its index in parallel, with no shared RNG state.
- `node_id(i) = H("fsync bench node v1" || u64_le(i))[0..16]` (`ctx::BENCH_NODE`, PT-0.4)
  for `i ≥ 1`; node 0 is ROOT.
- Fixed test keys: `STK = 0x11 × 32`, `DK = 0x22 × 32`, `SEK = 0x33 × 32`.
- Records are built with `fsync-tree`'s real `NodeRecord::encode`, with realistic field
  sizes: version heads with random 32 B IDs, a 73 B wrapped FK (crypto.md `SymWrap`), size,
  mtime, media type.

### PT-11.3 Tree shapes

Indices are assigned in BFS order, so each folder's children are a contiguous index range
`[first, first + k)`; the generator stores per folder `(first: u64, k: u32)` and per node
`parent_folder: u32` (≤ 4.5 GB at 1B nodes).

- **Music** (`--shape music`): ROOT → `Music`, `Playlists`. `Music` → artists (one flat folder:
  the stress case for listing; 280k children at 10M nodes). Artist → `1 + (rnd % 4) + [rnd % 8
  == 0] × (rnd % 20)` albums. Album → `8 + rnd % 9` tracks (plus `cover.jpg` with probability
  1/2). Track: kind file, 1 head (`audio/flac`, 5–60 MB), metadata fields `artist`, `album`,
  `title`, `track`, `year`, `genre`, `duration`, and `rating` for 20% of tracks
  (~150 B of values). `Playlists`: one document node (kind 2, `DocState` with a snapshot) per
  1,000 tracks. Names: pseudo-words from `rnd`, track names `NN <2–5 words>.flac`.
- **Drive** (`--shape drive`): each folder draws its child count `k` from this table (uniform
  within the bucket), each child is a folder with probability 0.08 (0 below depth 20):

  | P | k | P | k |
  | --- | --- | --- | --- |
  | 0.30 | 0–2 | 0.12 | 51–500 |
  | 0.30 | 3–10 | 0.025 | 501–5,000 |
  | 0.25 | 11–50 | 0.005 | 5,001–100,000 |

  ROOT draws from the 51–500 bucket. Generation stops at exactly N nodes (the last folders get
  fewer children). Files: 1 head (media type from a list of 20, size log-uniform 1 KB–2 GB);
  0.1% have 2 heads (conflict); 10% have 1–3 metadata fields (`starred`, `color`,
  `description` ≤ 200 B); 3% of nodes are deleted (trash: record kept, not listed);
  0.01% of folders are mounts. Names `<1–3 words>[ (n)].<ext>`, 8–40 B, with 1% duplicate
  names in a folder. Expected depth mean ~6, max ~20.

### PT-11.4 Bulk build (1B nodes)

1. Generate the shape arrays (sequential BFS over folders; ~1 min at 1B).
2. **Node map:** a vector of `(node_id: [u8; 16], i: u32)` (20 B; ~22 GB at 1B including
   padding), `par_sort_unstable`; then in parallel chunks of 1M entries, encode records and
   compute `w` and `prf`; sequential cut scan (PT-3.12); parallel encode/hash/seal of pages;
   pages go to the store writer in order.
3. **Listing map:** sort folders by `node_id` (`(node_id, folder ordinal)`, ~3 GB); for each
   folder in order, generate its children's listing keys from the index range, skip deleted
   ones, sort locally by `(name, node_id)`; same pipeline as step 2. The node map's last page
   is followed directly by the listing map's first entries in the same level-0 scan (one
   tree, PT-5.1).
4. Levels ≥ 1 from the branch entries emitted by level 0 (≤ 1/14 of the entries; in memory).
5. Check: at 10M, the parallel build's root equals `Builder`'s and a full replay of create
   ops through `TreeState` (equality of the three is a test, not only a benchmark).

Peak memory at 1B is ~40 GB; disk ~360 GB (PT-3.4 estimates). Expected wall time well under
an hour on 32 cores (I/O-bound; sealing is ~5 µs per 4 KiB page per core).

### PT-11.5 On-disk page store

- Directory per dataset: `seg-NNNNN.bin` append-only segment files of 4 GiB, written by one
  writer thread in emission order; `index.bin`: sorted fixed 48-byte records
  `chunk_id (32) || u32_le seg || u64_le offset || u32_le len`, memory-mapped (`memmap2`) and
  binary-searched on open; `meta.json`: shape, N, seed, params, root `PageRef`, height, counts,
  build time.
- Reads: `pread` (`std::os::unix::fs::FileExt::read_at`). Implements `PageStore` and
  `PageSink`; wrapped in `CountingStore`. The OS page cache is not dropped (needs root);
  "cold" means the `PageCache` is empty, and the report states that OS caching may hide disk
  latency. Latency is reported but page counts are the primary metric.

### PT-11.6 Workloads

All on a built dataset, single-threaded through `fsync-tree` (as a client would), with three
cache states: **cold** (empty `PageCache` per operation), **pinned** (only the PT-4.2 pinned
levels), **warm** (64 MiB LRU after 10,000 warm-up operations).

- **R1 open path:** 10,000 random live nodes (uniform), path computed from the generator,
  `resolve(path)` then `record(id)`. Report per-operation page reads and depth.
- **R2a list folder:** 10,000 random folders: `children(parent, None, 100)`; plus the largest
  folder fully. **R2b** the same with `record` for each returned child.
- **R3 move ancestor check:** 10,000 random `move` ops (random node to a random folder) applied
  to a throwaway overlay; page reads for the whole op (cycle walk, records, listing updates).
- **W1 reducer throughput:** a stream of 10^6 ops with the mix below, applied with `apply`
  (overlay, no sealing), warm cache; ops/s and page reads/op. Mix, Drive: 30% create (+1
  version op), 25% version, 10% rename, 10% move, 5% delete, 3% restore, 17% meta. Music: 60%
  meta, 20% create (+version), 10% version, 5% move, 5% delete.
- **W2 checkpoint:** after the first K ops of W1 (K = 10^3 … 10^6), `checkpoint(cache, dk)`: pages
  written per level, bytes (ciphertext), edges to register (sum of edge-list lengths of new
  manifests), time; then `verify_incremental` against the previous root: pages fetched, time.
- **W3 server commit path:** the server library's batch-append entry point (the same function
  its HTTP handler calls, with SQLite and local files; PT-13 S5), one space, real composite
  signatures, ops of 256 B: batch sizes 1, 16, 256 and 3,900 ops (≈ 1 MiB); 1 and 8
  concurrent writer devices; 60 s per point; also at a prefilled log of 10^6 batches. Report
  batches/s, ops/s, commit latency p50/p99, and the share of time in signature verification.
  Also over HTTP on localhost for the 16- and 256-op points.
- **W4 client verification:** spec 6.5 checks per batch (head chain, signature, roles,
  device seq) over the W3 log: batches/s. Sustained rate = min(W3, W4, W1 in ops/s).
- **M6 adversarial run:** at 10M Drive, insert one folder of 10^6 children whose names are
  ground so that no natural cut occurs; measure page sizes in the run and pages rewritten per
  insert at the start of the run vs a normal folder.
- **M7 whole-tree:** `prefetch_all` with full PT-3.9 verification: pages, bytes, time.

### PT-11.7 CLI and outputs

```
fsync-bench build  --shape drive|music --nodes 1e9 --dir /data/bench/drive-1b [--target 4096]
fsync-bench reads  --dir ... [--ops 10000]
fsync-bench ops    --dir ... --k 1e3,1e4,1e5,1e6
fsync-bench commit --dir ... [--seconds 60]
fsync-bench report --results target/bench-results --out target/bench-report.md
```

Each command appends JSON lines to `target/bench-results/<command>.jsonl` (raw, not committed).
`report` renders them to a new file and never overwrites one (bench-4).

### PT-11.8 `docs/impl/benchmarks.md` format

Header: date, git commit, `rustc` version, CPU model, cores, RAM, disk, kernel, all recorded
when a run starts (bench-4); tree format, params and generator seed of each measured
dataset, as its build recorded them (bench-5). Numbers: integers with thousands
separators; times with 3 significant digits and units; bytes in B, KiB, MiB, GiB (powers of 1024). Then these tables, one
row per (shape, N) unless stated:

```
## 1. Tree shape and page sizes (M1)
| Shape | Nodes | Leaf entries | Height | Pages (leaf / branch) | Plaintext B/page mean · p50 · p90 · p99 · max | Ciphertext B/page mean | Total ciphertext | Build time |

## 2. Page reads per operation (M2)
| Shape | Nodes | Operation | Cache | Operations (warm-up) | Pages/op mean · p50 · p99 · max | KiB/op mean | Latency p50 · p99 |
(Operation ∈ open path, list 100, list largest, list 100 + records, move; Cache ∈ cold, pinned, warm)

## 3. Checkpoint cost (M3)
| Shape | Nodes | K ops | Pages written (L0 / L1 / L≥2) | Bytes written | Bytes/op | Edges to register | Seal time | Verify pages | Verify time |

## 4. Write rate (M4)
| Path | Ops/batch | Writers | Log prefill | Measured | Batches/s | Ops/s | Latency p50 · p99 | Sig verify share |
(Path ∈ server in-process, server HTTP, client verify, reducer warm @ 10M/100M/1B)

## 5. Page-size variants (M5)
| Target | Nodes | Height | Opens cold · warm | Open path pages cold · warm | Checkpoint bytes/op @ K=1e4 | Edges/op | Pages total |

## 6. Adversarial run (M6) and whole tree (M7)
| Case | Pages | Max page B | Pages rewritten per insert | Bytes | Time |
```

Close with "Findings": the PT-3.4 freeze decision, the sustained write rate per space, and
whether spec 7.1's cost claims hold.

---

## PT-12 Spec issues

1. **Two delete mechanisms.** 7.1 has tree `delete`/`restore`; 8.3 has `tombstone` ops and
   "restoring it appends a version whose parent is the tombstone". *Resolution:* the tree's
   `deleted` flag follows tree ops only; tombstones only change version heads (and drive
   server retention). Clients emit both in one batch (PT-7.4). Coupling them in the reducer
   would make a folder (no versions) behave differently from a file and makes trash state
   depend on DAG details.
2. **Winner ties.** 8.2 picks "the head with the highest log sequence number"; two versions of
   one node in one batch share a `seq`. *Resolution:* compare `(seq, op index)`.
3. **Checkpoint root key missing.** 6.7/7.3 put a plaintext `manifest_id` in the checkpoint
   entry, but no key is defined to decrypt what it names, and 5.2 chunk keys come from data
   the reader does not have. *Resolution:* `CheckpointRoot` object under a new epoch key
   `K_ckpt_e` (PT-2.3, PT-8.2), epoch implied by the keyring position. crypto.md adds
   `SpaceEpochKey::checkpoint_key()` to its C-13.1 table.
4. **"Root hash computed over page plaintext".** If it covered child chunk IDs/CKs, the state
   hash would depend on DK and on which epoch sealed each page, breaking "same state, same
   root" across DK rotations. *Resolution:* hash the `PageBody` part only (PT-3.5, PT-3.6).
5. **Reading pages through the storage API.** `chunks/read` authorizes by "an op referencing
   the manifest" and "an edge to each chunk"; a tree page is neither referenced by an op nor a
   direct edge of the checkpoint's manifest (a full edge list would be ~85M IDs per checkpoint
   at 1B nodes). Same gap for spec 5.3 sub-manifests. *Resolution:* pages form a manifest
   hierarchy (PT-4.3); server.md must define transitive liveness/readability, self-reads,
   bulk edge registration (a checkpoint registers ~10^3–10^5 manifests) and cascading release.
6. **Nonce of 5.2 chunks.** The nonce uses `h`, but the manifest body (5.3) lists only
   `chunk_id, CK, length`, and `h[0..19]` cannot be recovered from `CK`. *Resolution*
   (agreed with chunker.md C-9.2, C-18.1): every reference carries the 19-byte nonce prefix;
   `PageRef = [chunk_id, ck, nonce]` (PT-3.5), so the branch-entry weight adds 89 B
   (PT-3.1). `PageRef` omits chunker.md's `len` (see PT-13 K1).
7. **History breaks hide the tree.** A member granted without history cannot read tree ops or
   checkpoints from before the break, and 4.4's `rewrap` ops carry only file keys, not names or
   structure. *Resolution:* a checkpoint in the new epoch is required after a history break
   (PT-8.8), cheap thanks to child CKs in parents. Document snapshots under old epochs also need
   re-snapshotting (no rewrap targets them).
8. **Doc snapshots vs checkpoint position.** 6.7 says records point at document snapshots and
   the log behind a checkpoint may be truncated, but a snapshot written for seq `S` lands in the
   log after `S`. *Resolution:* `snapshot` ops carry `at_seq` (`SnapshotBody.seq`) and the
   document `state` (`SnapshotBody.state`, encoding.md E-9.3) and are accepted only if they cover
   every payload so far; checkpoints require truncation-safe documents (PT-7.8, PT-8.4).
9. **No purge.** Records of deleted nodes stay in the tree forever (there is no op to remove
   them after retention empties the trash). Kept for milestone 1: it also guarantees ancestor
   walks terminate. A future `purge` op needs a rule for subtrees.
10. **Unbounded records.** "Clients MUST keep all heads" (8.2) vs a hostile writer creating
    millions of concurrent heads or huge metadata. *Resolution:* 64 KiB record limit; an op that
    would exceed it has no effect, deterministically.
11. **Names.** The spec sets no rules. *Resolution:* PT-5.2 (bytewise, no normalization, no NUL,
    no `/`, not `.`/`..`, ≤ 1024 B).
12. **Unknown nodes and parents.** Unspecified. *Resolution:* no effect (PT-7); `create` on an
    existing `node_id` has no effect, so cross-space moves (7.8) MUST use a fresh `node_id` in the
    destination (client.md).
13. **Listing value `()`.** Listing with kinds/sizes costs one random record read per child.
    Kept as specified; measured (R2b). A summary value would double the writes of every version
    op.
14. **9.3 "rolling hash over entry keys".** A rolling hash over a window of keys is unnecessary
    and weaker (its decisions are correlated, the spec 5.1 concern). The tree uses a keyed PRF per
    key (PT-3.3). Published views use the same boundary rule.
15. **Rewrap at scale.** 4.4 requires one `rewrap` op per live node at a history break: 10^9 ops
    at 1B nodes. Noted for the benchmark write-rate results; no change.
16. **Leakage of page structure.** 7.1 says the server sees only page sizes; it also sees the
    page edge graph (tree shape: fan-out, height, which pages a checkpoint replaced, hence
    roughly how many keys changed). This is not folder structure (2.3): boundaries are keyed and
    node map keys are random. Accepted; noted.
17. **Move of ROOT / into itself.** Covered by "no effect" (PT-7.3).
18. **Document state hash.** The supported profile commits to normalized
    visible state and the owner-bound frontier. The engine supplies this
    digest to the reducer (PT-5.7).
19. **`node_tag` of tree ops.** Unspecified which node a move's tag names, and whether a mismatch
    matters. *Resolution:* the node acted on; mismatch → no effect (PT-7.1).
20. **Engine-version DoS.** If clients stopped on any newer-version payload, one writer could
    halt a space forever. *Resolution:* newer-than-policy payloads have no effect for everyone
    (PT-7.1 rule 4).
21. **Checkpoint `manifest_id` naming.** 7.3 says "snapshot `manifest_id`", 6.7 "root", the API
    "root of the space's tree". All mean the `CheckpointRoot` ID here.
22. **Checkpoint cost at scale.** At 1B nodes with random `node_id`s, each op touches a random
    leaf, so a checkpoint after 10^4 ops rewrites ~75k pages (~310 MB) and registers ~1.5M edges
    (estimate). The benchmark quantifies this; mitigations to consider afterwards: longer cadence
    for very large spaces, splitting by sharing subtrees (7.1 "Throughput"), smaller pages.
23. **Promotion needs log references** (spec 7.5). A seq-0 checkpoint alone gives the new space
    no server-visible reference to the promoted content, which would then be unreadable and
    eventually collected. *Resolution:* heads move to version ops in `S′` batches committed in
    the promotion request (PT-8.7). Large subtrees are bounded by the request limits (256
    batches and 33,554,432 bytes of encoded `KeyringAppend`, server.md S-9.3).
24. **Key availability is local** (spec 4.4). Ops in epochs a member cannot decrypt are
    neither applied nor treated as no-effect; such members start from an openable checkpoint
    and do not judge checkpoints covering them (PT-7.1, PT-8.5, PT-8.6).

---

## PT-13 Dependencies on other areas

**crypto.md**
- C1. `hash::{hash, mac, kdf}` per C-2.1–C-2.3 (PT-0.2 maps the notation).
- C2. Registers every PT-0.4 row as a `const` in `fsync_crypto::ctx` and in `ctx::ALL`
  (C-3), replacing `TREE_HASH_KEY` / `TREE_PAGE` with `TREE_STATE_KEY`, `PROLLY_PAGE`,
  `PROLLY_BOUNDARY`; this file owns the tree strings.
- C3. `SpaceEpochKey::checkpoint_key() -> AeadKey` = `KDF(SEK_e, CHECKPOINT_KEY, "")` in C-13.1;
  `SpaceTagKey::{tree_state_key, tree_boundary_key} -> MacKey` (`KDF(STK, TREE_STATE_KEY, "")`,
  `KDF(STK, TREE_BOUNDARY_KEY, "")`) and `SpaceTagKey::node_tag` in C-13.2. `tree_keys(STK)`
  calls only these.
- C4. `aead::{seal, open}` (XChaCha20-Poly1305 with AD); suite 1 byte value `0x01`.
- C5. `wrap::SYM_WRAP_LEN = 73` and `SymWrapAd::FileKey` (C-12.3) define `FkWrap` (PT-5.3).
- C6. Secret types (`ChunkKey`, `DedupKey`, `SpaceTagKey`, `SpaceEpochKey`, `AeadKey`, `MacKey`)
  come only from `fsync_crypto::secret`.

**encoding.md**
- E1. Deterministic CBOR rules = PT-0.3 (RFC 8949 4.2.1), strict decoding.
- E2. `OpEnvelope.kind` values for `tree`, `meta`, `version`, `rewrap`, `doc`, `view`, `mount`,
  `moved`, `tombstone`, `snapshot`, `objection`; payload header and padding removal.
- E3. Every non-doc payload (`version`, `rewrap`, `meta`, `tree`, `mount`, `moved`,
  `tombstone`, `snapshot`, `view`, `objection`) has header `engine = "fsync-tree"`,
  version 1 or 2 under PT-6. `doc_id` = the document `node_id` for `doc` and document `snapshot`
  payloads, `null` for all others (E-9.2 and the E-19.4 vector updated to match). The `tree`
  and `meta` bodies are PT-6.1 / PT-6.2.
- E4. The payloads (plain + ct) of the other kinds provide the fields of PT-6.3;
  `SnapshotBody = { seq: u64, state: h32, fk_wrap: FkWrap, node_id: id16 }` (E-9.3), where
  `seq` is PT's `at_seq` and `state` is the PT-5.7 document state hash for a document
  snapshot (present `doc_id`, including ROOT). A whole-space reference has
  null `doc_id`. The object companion case is specified in E-9.3. See also
  `MountBody = { name, parent, node_id, child_space }`
  with `node_id` the fresh mount node, `MountPlain = { child_space }`, and the `mount`
  envelope's `node_tag` = `MAC(STK, NODE_TAG, node_id)` of that new node (E-8.1, E-9.3).
  `FkWrap = bstr .size 73` (crypto.md `SymWrap`, `SymWrapAd::FileKey`; `version_id :=
  manifest_id` for a `SnapshotBody`).
- E5. `CheckpointBody = {seq, head, edges_hash, state_hash, manifest_id}` (E-6.3), with
  `edges_hash = checkpoint::edges(cp).1`; `PolicyBody.min_engine["fsync-tree"]` applies
  to every non-doc payload (PT-7.1 rule 4). The engine version rule is E-9.2's (normative): a
  payload takes effect iff `engine_version <= V` and is interpreted with its own version's
  semantics; there is no `>= V` check. `engine_version` is `u32`.
- E6. `codec` (E-16.1) provides `MapDecoder::req_int(u64)` / `opt_int(u64)` and
  `Decoder::map_entries()` (raw key/value decoders, rejecting out-of-order or duplicate keys
  by encoded-byte order); PT-0.3 decodes every tree map through them.

**chunker.md**
- K1. Pages are sealed and opened only with chunker.md C-16:
  `seal_data_chunk(&SpaceChunking, data) -> (ChunkRef, SealedChunk)` (the `PageRef` is
  `(ref.id, ref.key, ref.nonce)`, `ref.len` dropped) and
  `open_data_chunk_unsized(id: &ChunkId, key: &ChunkKey, nonce: &[u8; 19], container: &[u8])`
  (C-16.3, C-16.4), which takes the length from the authenticated frame and checks
  `chunk_id`. Pages are never opened with `open_data_chunk` (the 3-field `PageRef` has no
  `len`). `SpaceChunking::new(&DedupKey)` is cached once per DK by the tree crate (PT-2.2).
  `ChunkRef.key` uses crypto's `ChunkKey`.
- K2. `edges_hash(list)` per C-14.2 (concatenated 32 B IDs).

**server.md**
- S1. A manifest that is an edge target of a live manifest of the space is live and readable in
  that space (transitively); pending manifests become live when a live manifest gains an edge to
  them.
- S2. `chunks/read` allows `chunk_id == manifest_id` (reading the manifest's own chunk).
- S3. A bulk call to register edge lists of many manifests at once (a checkpoint registers one
  per new branch page, plus the `CheckpointRoot`), children before parents.
- S4. Releasing a manifest's last reference decrements its children's refcounts and cascades into
  child manifests whose count reaches zero; the server keeps the pages of every retained
  checkpoint (those listed by `GET .../checkpoints`) and of `snapshot` ops naming a
  `CheckpointRoot` (space versions, spec 8.4).
- S5. `fsync-server` exposes, as a library, the in-process batch-append function its HTTP
  handler uses, with a SQLite `MetaStore` and local-file `BlobStore` in a given directory
  (for W3). Provided as `testing::commit_batch` (S-16.1) behind the server's `testing`
  feature, which `fsync-bench` enables (PT-10.1).
- S6. S-9.3.1 `checkpoint` requires `CheckpointBody.edges_hash == mstate[owner,
  manifest_id].edges_hash`, else `invalid_request` (PT-8.1).
- S7. Promotion (PT-8.7): S-9.3 commits a request's entries (step 6) before its batches
  (step 9, `expected_keyring_len` = the space's length after the request's entries), so
  batches for a new space `S′` with `seen = (0, HEAD_0)` and `keyring_len = 3` commit at `S′`
  seq 1, 2, … after its entries, which are exactly `[genesis, epoch 0, seq-0 checkpoint]`
  (inherited members only in `GenesisBody.members`, no `member` entries; S-9.3.3);
  `check_manifest_ref` accepts their `version` ops for manifests of the same owner. Request
  limits, stated together in S-9.3: 1..=4096 entries, 0..=256 batches, and at most
  33,554,432 bytes of encoded `KeyringAppend` (the `POST /v1/keyring` body limit and the
  realtime KEYRING_APPEND limit, S-11.1).

**client.md**
- L1. Owns checkpoint cadence and the PT-8.4 snapshot loop, objections, and the post-history-break
  checkpoint (PT-8.8).
- L2. Builds `Input` from envelopes (decrypt, decode, tag check, and exactly encoding.md
  E-9.3's L3 engine version check `engine_version <= V`, PT-7.1 rule 4) and calls
  `TreeState::apply` in log order for **every** op, per PT-6.3's input mapping: each `doc` op
  passing L3 becomes `Input::Doc{node: doc_id, engine, engine_version, payload: unpadded
  plaintext}`, a document `snapshot` becomes `Input::Snapshot`, and `view`, `objection` and a
  space-wide `snapshot` become `Input::NoTreeEffect`. Supported Loro inputs
  use `apply_document` after validation. The client also handles document
  snapshots and the pre-batch history transition (PT-7.8).
  Persists the overlay and base root in `LocalStore`.
- L3. Implements `PageStore` over `chunks/read` with `via` as `manifest_id`, and `PageSink` into
  `LocalStore` plus the upload queue (reservations, locality PT-4.4). Pages are sealed and
  opened by the prolly crate (PT-3.7, `PageRef = [chunk_id, ck, nonce]`); the client's page
  store (C-11.1) only moves ciphertext and passes a `ChunkingCache` and the newest DK to
  `TreeState::checkpoint`.
- L4. Emits `tombstone` + tree `delete` together (PT-7.4); uses fresh `node_id`s for cross-space
  moves; normalizes new names to NFC.
- L5. Undecryptable vs missing key (PT-7.1): an AEAD failure with the key held is
  `Input::Invalid(Undecryptable)` (C-9.3 `FaultyOp`); an op in an epoch the member cannot
  obtain is never applied. Such a member bootstraps from the newest openable checkpoint even
  when the log is not truncated (C-9.7) and neither verifies nor objects to checkpoints whose
  range contains such ops (C-12.4).
- L6. Checkpoint entries include `edges_hash = checkpoint::edges(cp).1` (C-12.2 step 5,
  C-23.2).
- L7. Promotion (C-14.2 steps 1–5) follows PT-8.7: the seq-0 tree holds X as ROOT plus X's
  live descendants only, and carries no heads; the `S′` entries are `[genesis, epoch 0,
  checkpoint]` and the `S′` batches use `keyring_len = 3`; the
  `KeyringAppend` carries `S′` batches of `version` ops re-issuing every head with
  `parents = []` and FKs re-wrapped under `S′` epoch 0; `MountBody` carries the fresh mount
  `node_id`, `parent`, `name`. Before sending, the client computes `len(cbor(KeyringAppend))`
  and fails with `Error::TxTooLarge` if it exceeds 33,554,432 bytes or the request has more
  than 256 batches (C-8.5/C-14.2). Rewrap batches after a history break (C-14.1, PT-8.8)
  are ordinary log appends, not part of a `KeyringAppend`.
- L8. Calls the PT-9 signatures as written (`payload::encode_tree`, `TreeState::take_dirty`,
  `checkpoint::seal(&AeadKey, ..)`, `TreeState::checkpoint(&mut ChunkingCache, &DedupKey)`,
  not `checkpoint(&chunking)`); `FkWrap` and `Head.fk` are 73 B; `DocInput.engine_version`
  is `u32`.
- L9. "Live descendant" in C-14.2 step 1 means reachable from X through the listing map
  (PT-8.7 step 1): a non-deleted node below a deleted (or moved-out) descendant is not
  carried, otherwise its record's parent would be missing in `S′` (`TreeError::Integrity` on
  the first ancestor walk). If C-14.2 reads "not deleted" per node only, it must adopt this
  definition.

---

## Implementation note prolly-1 (fsync-prolly, milestone 1)

Resolutions implemented in `crates/fsync-prolly` where PT-3, PT-4 and PT-9.1 were
silent, and deviations from the PT-9.1 sketch. Nothing here changes a byte defined above;
`testvectors/prolly.json` is generated by `fsync-prolly` and checked on every run.

1. **API deviations and additions (PT-9.1).**
   - `ProllyError` gains `EmptyKey` (PT-3.1: keys are 1..=2048 B), `Malformed(&'static str)`
     (`page::decode` called outside a read; reads report `Integrity`), `InvalidPage` (a page to
     encode breaks PT-3.5/PT-3.15, or a tree taller than 64 levels), `InvalidParams`,
     `Unsealed` (a hash-only root or page cannot be read or encoded with `PageRefs`) and
     `Seal` (`seal_data_chunk` refused the plaintext).
   - `Params::validate()`: `1 <= max <= 65536` (`MAX_PARAMS_MAX`) and `min <= target <= max`.
     With `max <= 65536`, every canonical page (at most `max - 1` plus two maximal entries)
     stays under the 262,144-byte decoder limit of PT-3.15, so a writer cannot build a page
     readers reject. Checked by `Builder::push`/`finish`, `apply` and every read.
   - Sealing goes through a trait `PageSealer { fn seal_page(&self, plaintext) ->
     (PageRef, container) }`, implemented for `fsync_chunk::SpaceChunking` as
     `seal_data_chunk` (and for `&T`, `Arc<T>`, `Rc<T>`). `seal(u, &dyn PageSealer, edges)` and
     `Builder::new(keys, params, Option<&dyn PageSealer>, edges)`: PT-9.1 call sites that pass
     `&SpaceChunking` or `&Arc<SpaceChunking>` compile unchanged. `PageRef::open` calls only
     `open_data_chunk_unsized` (PT-13 K1), after rejecting containers longer than
     `container_len(262_144)` without hashing them.
   - `NewPage` has a `children: Vec<Child>` field (one per branch entry,
     `Child::Old(PageRef) | Child::New(index)`); its `page`'s branch entries carry
     `Some(ref)` for old children and `None` for new ones. `Update` invariant: `root.page ==
     None` exactly when the root is `new_pages.last()`. `apply` on `Reader::empty` whose result
     is empty emits the empty leaf as a new page, so `seal` can always set `root.page`.
   - Added: `page::{encode_body, decode_parts (returns the PageBody length), prf, natural,
     empty_hash}`, `page_edges`, `Reader::{fetched, clear_cache, via, keys, params,
     prefetch_all_with}`, `Builder::{len, pending_bytes}`, `PageCache::{len, bytes}`,
     `DEFAULT_BUDGET_NATIVE/SMALL`, `MemPageStore` helpers, `PageStore`/`PageSink` impls for
     `&S` and `Rc<S>`, `DiffEntry`.
   - `prefetch_all(sink)` has no leaf-edge hook in PT-9.1, so it emits leaf pages with the
     `NoEdges` edge list; `prefetch_all_with(sink, &dyn LeafEdges)` gives real leaf edges.
     Both verify every page and bypass the cache.
   - `VerifyStats` counts pages and bytes fetched by both readers (the `prev` pages read to
     find matches included).
2. **PT-3.9 on cache hits.** A cached page is a hit only for the same `(ChunkId, hash)`
   (PT-4.2). The context-free checks (check 1, decoding, hash, key order, canonicality of
   every entry but the last) run once per fetch; the context checks (level, count, last key
   `==` parent key, first key `>` previous sibling's key, cut after the last entry unless
   rightmost, root rules) run on every use, including cache hits, because the same verified
   page can be referenced from another position by a hostile tree. The decoder also enforces
   the PT-3.15 key and value limits, branch `count >= 1`, and bounds array counts by the
   remaining input.
3. **PT-3.11 details.**
   - **Identical pages.** A page produced by a run whose last key and hash equal those of a
     page the run replaces keeps that page's old `PageRef` and is not emitted, and the
     delete/put pair for its key is dropped from `M_{ℓ+1}`. So no-op mutations (deleting an
     absent key, putting an equal value) produce no new page, as PT-3.7 "never re-seal an
     unchanged page" requires.
   - **Shrink** (step 6) reads an unchanged old page through its old parent (located from the
     old root), so `via` is always a real parent (PT-4.1).
   - Pages read during one `apply` are memoized (memory `O(|M| + pages touched)`, PT-3.15) and
     verified like every read.
   - Observation, no change: in step 2 the clause "and no mutation falls in page `i+1`" is
     not needed for correctness (when the chunker is empty after page `i`, restarting a run at
     `i+1` is equivalent); it is implemented as written.
4. **PT-3.13 / PT-8.5 step 4.** `verify_stored` skips a `next` subtree only when `(hash,
   level, PageRef)` all equal a `prev` subtree at the same position; it never expands a `prev`
   subtree that lies entirely before the current `next` item and stops when `next` is
   exhausted, so `prev` pages are read only to find matches.
5. **Vectors (PT-10.2).** `testvectors/prolly.json`: `K_state = 00..1f`, `K_bound =
   20..3f`, `DK = 40..5f`; PRF values (decimal `u64` plus the full MAC) for several keys and
   levels; `cut_after` decisions under `PARAMS_V1` and `{64, 256, 1024}`; leaf and branch
   weights; the empty tree and the PT-3.5 anchor page (plaintext, hash, `CK`, nonce, chunk ID,
   container); a 1,000-entry tree (key `"entry/{i:05}"`, value `(i % 256)` repeated
   `(i % 7) · 11` times) under both parameter sets with every page's `PageBody`, hash, `CK`,
   nonce, chunk ID and container length in emission order; and an incremental update of each
   tree (root and new page IDs).

## Implementation note prolly-2 (fsync-prolly, review hardening)

1. **PT-8.5 step 4 always reads `next`'s root page.** The page hash covers the root page body
   but not the `CheckpointRoot.count` around it, nor the root-only rules of PT-3.9 check 5
   (a root at level ≥ 1 has ≥ 2 entries) when the root reuses a page from below `prev`'s
   root. When `verify_stored` would skip `next`'s root because it matches a `prev` subtree by
   `(hash, level, PageRef)`, it still fetches and checks that one page against `next`'s
   `CheckpointRoot` (count, level, root rule). Without this, a checkpointer could reuse the
   previous root with a wrong `count`: verification would pass with zero reads and every
   later read of the checkpoint would fail with an integrity error. Cost: at most one page.
2. **Strict decoder allocation bound.** An array's claimed entry count is rejected as
   truncated when the remaining bytes cannot hold that many minimum-size entries (4 B per leaf
   entry, 38 B per branch entry in `PageBody`), and the initial `Vec` reservation is capped at
   1,024 entries, so a hostile page cannot reserve tens of MB before failing.
3. **PT-2.4 for page plaintext.** Opened and encoded page plaintext (which, for branch pages,
   contains every child `CK`) is held in `Zeroizing<Vec<u8>>`, and `PageRefs` encoding
   reserves its full size up front so the buffer is not reallocated after a `CK` is written.

## Implementation note tree-1 (fsync-tree, milestone 1)

Resolutions implemented in `crates/fsync-tree` where PT-5 to PT-9 were silent, and
deviations from the PT-9.2 sketch. No byte defined above changes; `testvectors/tree.json` is
generated by `fsync-tree` and checked on every run.

1. **API deviations and additions (PT-9.2).**
   - `checkpoint::seal` returns `Result<(ManifestId, Vec<u8>), TreeError>`: the 24-byte nonce
     comes from `aead::random_nonce()`, which can fail; the new `TreeError::Random` reports it
     instead of panicking. `checkpoint::seal_with_nonce` (feature `test-vectors`) is for vectors.
   - `TreeState::checkpoint` needs `S: Clone` (the rebased `Reader` takes a clone of the store;
     use `Rc<_>`/`&_` stores). The rebased base reads its root page through the root page's own
     ID (PT-4.1) with a fresh `PageCache` (`set_cache_budget`, default 64 MiB native / 16 MiB
     wasm). The caller MUST make the returned pages readable from the store before the next
     read; `TreeState::checkpoint_to(.., sink)` puts them into a `PageSink` first.
     `checkpoint` does not refuse unsafe documents (local materialization, PT-8.6, uses it);
     checkpointers check `unsafe_documents()` first (PT-8.4).
   - Added: `TreeState::{initial_with_params (tests/benchmarks only), fork (provisional layer,
     client.md C-11.2: shares the base `Reader` through an `Rc`, copies the overlay), reader,
     lookup, ancestors, checkpoint_to, set_cache_budget}`; `Input::{from_tree_body,
     from_meta_body}` (strict body decoding, PT-7.1 rule 2, then the `node_tag` check, rule 3);
     `TreeOp::node`; `check_min_engine(V)` (spec 6.8 refusal, `UnsupportedEngine`);
     `checkpoint::{CheckpointRoot::{from_root, to_root, reader, encode, decode},
     associated_data, object_id, VerifyReport}`; `build::{entries, build}` (records → sorted
     entries of both maps → `Builder`, for the PT-8.7 seq-0 tree; checks ROOT present, parents
     present, acyclic, per-ID record rules); `NoEffect::as_str`, `Outcome::as_str`;
     `FK_WRAP_LEN`.
   - `Input::NoTreeEffect` returns `Outcome::Applied` (the tree is unchanged by design).
   - `TreeState::from_checkpoint(reader, seq)` refuses (`TreeError::Order`) any position with
     `seq <= S`; `apply` refuses positions not after the last applied one. On `Err` (store or
     integrity failure) nothing is committed and the position does not advance, so the op can be
     retried.
2. **Strict record decoding (PT-0.3, PT-5.3).** Besides the CDDL types: member 3 must be `true`;
   members 6 and 7 non-empty when present; metadata names 1..=255 B and values ≤ 16,384 B; heads
   strictly sorted by `version_id`; parent and name present together and the name valid
   (PT-5.2); member 5 present iff kind 3; `Head`: members 3/4 only on kind 0, member 10 iff kind
   2, `fk` (73 B) and `fk_epoch` together; `Snapshot`: `fk`/`fk_epoch` together. Per node ID
   (`NodeRecord::check_for`): parent absent exactly for ROOT, no self-parent, ROOT never
   deleted or moved out. Any violation read from a page is `TreeError::Integrity`.
3. **Reducer details.**
   - Input shapes (PT-6.3, applied before the node lookup, `Malformed`): `version` needs
     `manifest_id` and `edges_hash` and no `dest`; `tombstone` and `moved` carry no content
     fields (manifest, edges hash, fk, size, mtime, media type); `moved` needs `dest`,
     `tombstone` has none; `fk` and `fk_epoch` together, `fk` 73 B (also `rewrap`, `snapshot`);
     a directly built `MetaOp` is checked against PT-6.2 limits like a decoded body.
   - Reason codes (informative only, the state change is what is normative): `restore` of ROOT
     is `IsRoot` (PT-5.4); `snapshot` of an unknown node is `UnknownNode` and of a non-document
     `NotDocument`, otherwise `StaleSnapshot` (PT-7.8 names only `StaleSnapshot`).
   - Check order per op follows the order PT-7.2 to PT-7.8 list the conditions; for `version`
     ops: `Malformed`, `UnknownNode`, `IsRoot` (tombstone/moved on ROOT), `DuplicateVersion`.
   - Listing updates write nothing when the listing key is unchanged; `DocState.n` saturates.
4. **Reads.** `ancestors` and `path` walk without a depth limit (honest create chains may be
   deeper than `MAX_WALK`) but detect cycles with a visited set (`TreeError::Integrity`; only
   a hostile seq-0 tree can contain one). A listing entry with a non-empty value, or a key with
   a reserved prefix, is `TreeError::Integrity` when a read meets it.
5. **`H_plain` (PT-5.7)** is computed with `fsync_crypto::hash::plain_hash` (exactly
   BLAKE3 of the input), whose doc comment in crypto.md restricts it to the request
   `body_hash`; the bytes are those PT-5.7 defines.
6. **PT-8.5.** `checkpoint::verify_incremental` also requires `next_reader`'s root to equal
   `next` (hash, level, count, `PageRef`). Page check failures in step 4 are
   `CheckpointMismatch`; store failures (`NotFound`, transport) stay `TreeError::Prolly` (no
   verdict). Steps 1 and 3's `edges_hash` comparison use keyring data and are the caller's.
7. **Vectors (PT-10.2).** `testvectors/tree.json`: STK = `60..7f`, its `K_state`/`K_bound`;
   the initial state hash (= the PT-3.5 anchor page hash); 200 ops (a script reaching every
   outcome, then a SplitMix64 filler with seed `0x5eed`), each with input, `tree`/`meta` body
   and `node_tag`, outcome and state hash after it; final record encodings; a `WalkLimit`
   chain of 4,098 folders; a checkpoint of the final state (DK = `80..9f`, SEK = `a0..bf`,
   space `5c^16`, epoch 3, nonce `c0..d7`) with the `CheckpointRoot` CBOR, AD, sealed object,
   `manifest_id` and `edges_hash`.

## Implementation note tree-2 (fsync-tree, review hardening)

Supersedes the `checkpoint` items of tree-1 item 1. No byte changes; `testvectors/tree.json`
is unchanged.

1. **Checkpoint API (PT-8.3, PT-9.2).** `TreeState::checkpoint` is removed: it rebased onto
   pages stored nowhere, so a catch-up after `head_conflict` (client.md C-12.2 step 6) read
   an unreadable base. Replaced by:
   - `seal_checkpoint(&self, cache, dk) -> CheckpointPages`: PT-8.3 step 2 without changing
     the state. The client uploads, appends the entry, and once it is verified calls
     `rebase(reader)` with `CheckpointRoot::reader(.., manifest_id, ..)` (C-12.2 step 7).
   - `rebase(&mut self, reader)`: the reader's root hash MUST equal `state_hash()`
     (`TreeError::Usage` otherwise); clears the overlay; base position = last applied op.
   - `checkpoint_to(cache, dk, sink)`: seal, store into `sink`, rebase.
   - `seal_checkpoint` and `checkpoint_to` refuse with `TreeError::Usage` while
     `unsafe_documents()` is non-empty (PT-8.4 MUST NOT sign).
   - `materialize_to(cache, dk, sink)`: PT-8.6 local materialization, allowed with unsafe
     documents.
2. **PT-8.4 across rebases.** A rebase moves documents that are not truncation-safe into
   `pending_documents()`; `unsafe_documents()` checks the overlay plus the pending set
   (re-reading each record), so a local materialization never hides an unsafe document
   from the checkpointer or from `verify_incremental` step 5.
3. **Reload (client.md C-11.2).** `from_parts(reader, StateParts { base_pos, overlay, last,
   pending_documents }) -> Result<Self, TreeError>`. `base_pos` (`TreeState::base_pos()`,
   `(S, u32::MAX)` for a checkpoint at `S`) is the floor below which `apply` refuses
   positions (`Order`), so an op already in the base is never applied twice. `last <
   base_pos` is `Order`. Persist all four fields with `tree_base`.
4. **PT-5.1 reserved prefixes.** For a nonempty base the first key must be
   ROOT's record. If a key follows the listing range, validate the first
   journal key and reject any key at or beyond `0x03 0x03`. This preserves
   the previous cost for file-only spaces. Reads still validate interior
   keys as they encounter them.
5. **PT-8.5 preconditions.** `verify_incremental` requires `folded` to be folded exactly to
   `next.seq` (`max(last_applied, base_pos).seq == next.seq`; batches are non-empty,
   encoding.md E-10.1) and `next_reader` to be on `next`'s root. Violations are the new
   `TreeError::Usage` (a caller mistake, never a verdict): clients MUST NOT object on it.

## Implementation note bench-1 (fsync-bench, milestone 1)

Resolutions implemented in `crates/fsync-bench` where PT-11 was silent, inconsistent or
not implementable as written. No protocol byte changes; the generator is pinned by
`testvectors/bench.json` (generated and checked by `fsync-bench`, same regeneration
policy as crypto-2). Results: `docs/impl/benchmarks.md`.

1. **Disk store (PT-11.5).** `index.bin` has the specified 48-byte records but is read into
   memory and binary-searched instead of `memmap2`-mapped: the workspace forbids `unsafe`
   and `memmap2::Mmap::map` is `unsafe`. (4.3 GB of index at 1B nodes; loading takes
   seconds.) `memmap2` is therefore not a dependency. Pages put after opening (checkpoints,
   materializations) go to `scratch.bin`, truncated on every open. Results default to
   `target/bench-results/<command>.jsonl`; the runs used `bench-data/results` (flag
   `--results`).
2. **Generator details (PT-11.2, PT-11.3).**
   - Attribute tags are the constants of `datagen::tag`; sub-attributes use
     `rnd(tag ^ ((j + 1) << 40), i)`. Sizes are integer log-uniform
     (`(1000 << e) + r % (1000 << e)`, `e = r % 21`), no floats, so every platform builds the
     same bytes. Drive buckets use `rnd % 1000` per mille; folders `rnd % 10000 < 800`;
     mounts `rnd % 10000 == 0` among folders (a mount gets no children); deleted
     `rnd % 100 < 3`; duplicates copy the previous sibling's name with probability 1/100
     (chained); ` (n)` suffix with probability 1/20.
   - If the BFS queue would run dry before `N` nodes, the last queued folder gets at least
     one child and that child is a folder (keeps "exactly N nodes").
   - **Music:** counts are keyed by artist ordinal (`albums`) and `artist << 8 | album`
     (`tracks`, `cover`), not node index, so the number of artists `A` is the smallest whose
     full tree reaches `N` (playlists = `max(1, tracks / 1000)`); the BFS then truncates the
     last level at `N`. 196k artists at 10M (PT-11.3's "280k" was an estimate).
   - **Depth.** With BFS numbering truncated at `N`, the PT-11.3 table gives ~30 subfolders
     per folder, so the Drive tree is shallow: depth mean 4.2, max 5 at 10M (not "mean ~6,
     max ~20"). The generator is kept as specified; R1 reports the depth it measured.
   - **Replay definition.** Node `i`'s record is exactly what these reducer inputs produce:
     batch `seq = 2i`: `create` (or `mount`) at index 0, one `version` per head (parents
     `[]`, `fk_epoch` 0, 73-byte `FkWrap`), one `meta` with every field, one `doc` (documents,
     engine `"loro"`), `delete` (trash); a document's `snapshot` at `(2i + 1, 0)` with
     `at_seq = 2i`. A dataset is a checkpoint at `seq = 2N + 1`. PT-11.4 step 5 replays these
     ops through `TreeState` and compares state hashes (done at 10M for both shapes).
3. **Cache states (PT-11.6).** *Pinned* is `PageCache::new(0)`: only the PT-4.2 pinned
   levels (root and the level below) survive, also within one operation. *Cold* clears the
   cache before each operation but caches within it (64 MiB). Before measuring `move`, the
   base runs its once-per-base PT-5.1 check (tree-2 item 4), so each forked move pays only
   for its own reads.
4. **R1.** "Path computed from the generator" can name a node that `resolve` does not return:
   same-named siblings (the 1% duplicates, and chance collisions of pseudo-words, frequent
   among Music artist and album names) resolve to the lowest `node_id` (spec 7.1), which may
   lead elsewhere or nowhere. The read cost is measured either way; the counts are reported.
5. **W1 stream.** One batch per item at `seq = 2N + 2 + j`; a *create* item carries its
   `version` op at index 1 (Drive creates are folders with probability 8% and then carry no
   version). Targets are uniform over all existing nodes (base and created); `version`
   targets files and lists the node's current heads as parents; `restore` takes the lowest
   node deleted by the stream, else a base trash node. K counts items.
6. **W2.** Each checkpoint covers the first K items since the dataset root (cumulative, not
   chained) and is verified with `verify_incremental` against the dataset root. Because
   `seal_checkpoint` memoizes the state hash in-process, step 2 is free inside
   `verify_incremental`; the table reports the hash-only PT-3.11 time separately (that is a
   verifier's step-2 cost).
7. **W3 (PT-11.6) batch sizes.** E-9.4 pads every `ct` to at least 256 bytes, so an op
   envelope is ~360 bytes and "3,900 ops ≈ 1 MiB" does not fit `MAX_BATCH_BYTES`; the largest
   point is the largest op count whose batch is at most 1 MiB (`commit::max_ops_per_batch`).
   Batches are pre-signed (in parallel, excluded from the timing) with
   `seen = (0, HEAD_0)`, always valid under S-9.2 step 10, and `keyring_len = 2`; each point
   is calibrated for 1/20 of its duration first. Accounts, sessions and the space are set up
   over HTTP with the dev issuer (S-13.1); the owner's `quota_override` is set as
   `TestServer::set_account_quota` does (S-16), and truncation and workers are disabled. The
   8 writer devices belong to 8 person accounts (writers in genesis). "Sig verify share" is
   the mean single-thread composite verification time of the point's batches divided by
   the mean commit latency. The prefill round uses 1-op batches from all writers.
8. **W4** runs the spec 6.5 checks with `fsync_proto` (`check_head`,
   `verify_batch_static` with `AtMinChainLen` over the writers' verified chains,
   `check_batch_author`, `check_anchors`, `check_device_seq`, `check_seen`, `check_epoch`)
   over the first 4,096 batches each W3 point committed, single-threaded.
9. **M6.** Names `adv NNNNNNN <salt>` are ground until the listing entry is not a natural
   cut at level 0 (the attacker evaluates the PRF with STK-derived `K_bound`, PT-3.14); the
   folder and its children are created through the reducer and materialized
   (`materialize_to`); "pages rewritten per insert" counts every new page (all levels) of a
   `seal_checkpoint` after one `create` named `! first` (sorts first) in the run, and in the
   dataset's largest honest folder.

## Implementation note bench-2 (PT-3.4 freeze rule: measured, keep 4 KiB)

PT-3.4 asks to record the page-size decision here after running PT-11 with 4, 8 and
16 KiB targets (variants: `min = target/4`, `max = 4·target`; `docs/impl/benchmarks.md`
section 5). Drive shape, 4 / 8 / 16 KiB:

| | 10M | 100M | 1B |
| --- | --- | --- | --- |
| Open path cold p50 pages | 34 / 27 / 23 | 49 / 40 / 33 | 66 / 54 / – |
| Checkpoint bytes per op at K = 10^4 | 14.6 / 22.0 / 34.5 KiB | 22.4 / 35.6 / 57.8 KiB | 30.0 / 48.1 / – KiB |

At 1B, the size the rule names, 8 KiB saves 18.2% of cold open-path page reads (rule:
≥ 25%) and costs 60% more checkpoint bytes per op (rule: ≤ 40%). It fails both conditions,
as it does at 10M (21%, +51%) and 100M (18%, +59%). 16 KiB was not built at 1B. **Decision:
keep `PARAMS_V1` = {1024, 4096, 16384} for tree format 1.**

## Implementation note bench-3 (fsync-bench, review fixes)

Changes to bench-1 after review; generator bytes are pinned again by `testvectors/bench.json`
(Music entries regenerated, Drive unchanged).

1. **Music names (PT-11.3, replaces part of bench-1 item 2).** Pseudo-word names drawn
   from 32 syllables collide constantly in the flat `Music` folder (a ninth of the artists
   had one of 32 one-syllable names), so ~30–50% of R1 paths resolved to another artist.
   An artist is now `<1–2 words> <ordinal word of the artist>` and an album
   `<1–3 words> <ordinal word of the album index>`; the ordinal word writes the number in
   base 32 with one syllable per digit, least significant first (the syllable set is
   uniquely decodable), so names are unique in every Music folder.
2. **R1 (replaces bench-1 item 4).** An open whose generated path resolves to another
   node or to none (Drive's specified 1% duplicate names and chance collisions) is a
   different operation, so it is counted in the notes but not measured; further draws
   replace it until the point has measured `--ops` opens.
3. **W3 / W4 `seen` (replaces part of bench-1 item 7).** Every batch of a point is signed
   with `seen = (seq₀, head(seq₀))`, the log head when the point starts (valid for all of
   its batches), so the server's S-9.2 step 10 and the client's spec 6.5 step 6 perform the
   real `log_head` lookup once the log is not empty. `max_ops_per_batch` sizes the batch with
   the largest header integers.
4. **Sig verify column.** For the server it is the fraction of one core spent verifying
   composite signatures at the measured rate (`verify µs × batches/s`); per-batch latency
   includes queueing behind the space sequencer and is not a service time. For W4 it is
   the share of the verifier's single-thread time.
5. **W3 prefill.** The 10^6-batch prefill commits through the same in-process path with the
   server's data directory moved to a tmpfs (`--prefill-dir`), where `fsync` is free
   (~1,900 instead of ~160 batches/s). The server is stopped, the directory (SQLite database
   and WAL, blobs, dev issuer key) is copied back to the NVMe directory, and the server is
   restarted on the same address. The log head is checked to be unchanged. The log content
   is identical; only the measured rounds run with `synchronous = FULL` on disk.
6. **Disk store.** `DiskWriter::with_segment_limit` makes the 4 GiB segment size a
   parameter, so tests can exercise rollover.

## Implementation note bench-4 (fsync-bench, attributable results)

1. **Environment (PT-11.8).** Every command that measures first appends its start time, git
   checkout (`-dirty` with uncommitted changes), a hash of its executable, build profile,
   compiler, machine and the file system of `--dir` to `env.jsonl`. Each later record names
   that run. `report` renders these instead of inspecting its own host. It merges identical
   environments, lists several separately and then marks each row with the one it came from.
   It refuses records that name no run.
2. **Commit rounds (W3, W4).** A commit record stores its round: 0 on a fresh log, 1 after
   the prefill. The latest record of a path, round, batch size and writer count wins, so a
   rerun replaces the earlier rounds and an interrupted run cannot shift them.
3. **Output (PT-11.7).** `report` requires `--out` and refuses an existing file.
   `docs/impl/benchmarks.md` contains findings and edits that no results file holds.

## Implementation note bench-5 (fsync-bench, visible sample sizes)

1. **Smaller reruns (replaces part of bench-4 item 2).** The latest record of a point wins
   only over records of the same requested size. For reads this means operation count
   and warm-up. For reducer and checkpoint trials it includes the item count, warm-up
   and sorted list of checkpoint points (K). Each checkpoint uses the caches left by
   earlier points in that run. For commits the seconds, prefill and verification cap
   must match. Other sizes keep their own row, and the tables show each size. M6 case names include the size
   of the run. The M5 table uses the largest sample. A build without `--verify` does not
   replace a verified build with the same root.
2. **Tree parameters (PT-11.8).** The header lists the tree format, page sizes and seed that
   each dataset's build recorded. Datasets without a build record say so. `report` refuses
   builds of one dataset with different values or root hashes, because its other records do not say which
   build they measured.
3. **Older records** without a warm-up, K series, requested size or tree format still load and show
   "not recorded".

## Implementation note prolly-3 (opt-in compact checkpoint pages)

[CompactPages](../../../crates/fsync-prolly/src/compact.rs) operates on a
complete logical v1 page after the ordinary cuts and hashes. Before sealing, the
writer may replace that page with the bytes `00 46 53 50 01`, the original
length as a little-endian u32, and exactly one raw DEFLATE stream. The current
writer uses miniz_oxide level 4. Keep the original v1 page unless this saves
at least one step of padded ciphertext. The logical tree stays the same.
Encrypted object IDs and ancestor references may change.

Authenticate the chunk before expanding. The initial zero distinguishes the
envelope from a CBOR array. Reject an invalid length, an expanded size above
262,144 bytes, a non-saving envelope, incomplete or trailing input, a length
mismatch or a non-v1 body. Handle a newer envelope version as unsupported.
Run normal v1 page checks on the result. A tree may mix both forms.

This extension requires compatible readers. Generic writers stay on v1.
The [Drive measurements](../drive-storage.md) cover savings, length disclosure
and the distinction between logical entries and stored bytes.
