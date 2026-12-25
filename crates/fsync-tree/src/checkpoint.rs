//! Checkpoints (spec 6.7; PT-8.1, PT-8.2, PT-8.5): the `CheckpointRoot` object named by the
//! checkpoint keyring entry's `manifest_id`, and incremental verification.

use fsync_chunk::plaintext::{Kind, Plaintext};
use fsync_crypto::secret::{AeadKey, ChunkKey};
use fsync_crypto::{aead, ctx, hash, suite};
use fsync_prolly::{
    MAX_LEVEL, PARAMS_V1, PageCache, PageHash, PageRef, PageStore, ProllyError, Reader, Root,
    TreeKeys,
};
use fsync_proto::codec::{Decoder, Encoder, MapDecoder};
use zeroize::Zeroizing;

use crate::{ChunkId, ManifestId, SpaceId, TreeError, TreeState};

/// `CheckpointRoot` format version (`"v": 1`).
pub const VERSION: u64 = 1;
/// First byte of a sealed `CheckpointRoot` object.
pub const OBJECT_VERSION: u8 = 0x01;
/// Bytes before the AEAD ciphertext: version, suite, 24-byte nonce.
pub const HEADER_LEN: usize = 2 + aead::NONCE_LEN;

/// PT-8.1 `CheckpointRoot`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CheckpointRoot {
    /// Log position `S`.
    pub seq: u64,
    /// The root page hash (PT-3.6).
    pub state_hash: PageHash,
    /// Root page `[chunk_id, ck, nonce]`.
    pub root: PageRef,
    /// Root page level.
    pub level: u8,
    /// Total leaf entries.
    pub count: u64,
}

impl CheckpointRoot {
    /// From a sealed tree root at `seq` (`root.page` must be set).
    pub fn from_root(seq: u64, root: &Root) -> Result<Self, TreeError> {
        Ok(CheckpointRoot {
            seq,
            state_hash: root.hash,
            root: root.page.clone().ok_or(ProllyError::Unsealed)?,
            level: root.level,
            count: root.count,
        })
    }

    /// The Prolly root this checkpoint names.
    pub fn to_root(&self) -> Root {
        Root {
            hash: self.state_hash,
            level: self.level,
            count: self.count,
            page: Some(self.root.clone()),
        }
    }

    /// A reader of this checkpoint's tree (tree format 1 parameters), fetching the root page
    /// through the `CheckpointRoot`'s ID (PT-4.1, PT-8.6).
    pub fn reader<S: PageStore>(
        &self,
        store: S,
        keys: TreeKeys,
        manifest_id: ManifestId,
        cache: PageCache,
    ) -> Reader<S> {
        Reader::new(
            store,
            keys,
            PARAMS_V1,
            self.to_root(),
            ChunkId(manifest_id.0),
            cache,
        )
    }

    /// Canonical CBOR (keys in encoded order: `v, seq, root, count, level, state_hash`).
    /// The plaintext holds the root `CK`, hence `Zeroizing`.
    pub fn encode(&self) -> Zeroizing<Vec<u8>> {
        let mut e = Encoder::new();
        e.map(6);
        e.text("v");
        e.u64(VERSION);
        e.text("seq");
        e.u64(self.seq);
        e.text("root");
        e.array(3);
        e.bytes(&self.root.id.0);
        e.bytes(self.root.ck.expose_secret());
        e.bytes(&self.root.nonce);
        e.text("count");
        e.u64(self.count);
        e.text("level");
        e.u64(u64::from(self.level));
        e.text("state_hash");
        e.bytes(&self.state_hash.0);
        Zeroizing::new(e.into_vec())
    }

    /// Strict decoding (PT-0.3): canonical, no unknown keys, `v == 1`, `level <= 63`.
    pub fn decode(b: &[u8]) -> Result<Self, TreeError> {
        let bad = |_| TreeError::CheckpointMismatch("CheckpointRoot decoding");
        let mut d = Decoder::new(b);
        let mut m = MapDecoder::strict(&mut d).map_err(bad)?;
        let v: u64 = m.req("v").map_err(bad)?;
        let seq: u64 = m.req("seq").map_err(bad)?;
        let root = m
            .req_with("root", |d| {
                d.array_of(3)?;
                let id: [u8; 32] = d.fixed()?;
                let ck: Zeroizing<[u8; 32]> = Zeroizing::new(d.fixed()?);
                let nonce: [u8; 19] = d.fixed()?;
                Ok(PageRef {
                    id: ChunkId(id),
                    ck: ChunkKey::from_bytes(*ck),
                    nonce,
                })
            })
            .map_err(bad)?;
        let count: u64 = m.req("count").map_err(bad)?;
        let level: u8 = m.req("level").map_err(bad)?;
        let state_hash: [u8; 32] = m.req("state_hash").map_err(bad)?;
        m.finish().map_err(bad)?;
        d.finish().map_err(bad)?;
        if v != VERSION {
            return Err(TreeError::CheckpointMismatch("CheckpointRoot version"));
        }
        if level > MAX_LEVEL {
            return Err(TreeError::CheckpointMismatch("CheckpointRoot level"));
        }
        Ok(CheckpointRoot {
            seq,
            state_hash: PageHash(state_hash),
            root,
            level,
            count,
        })
    }
}

/// PT-8.2 associated data: `"fsync checkpoint root v1" || space_id || u32_le(e) ||
/// u64_le(S) || state_hash`.
pub fn associated_data(space: SpaceId, epoch: u32, seq: u64, state_hash: &PageHash) -> Vec<u8> {
    let mut ad = Vec::with_capacity(ctx::CHECKPOINT_ROOT.len() + 16 + 4 + 8 + 32);
    ad.extend_from_slice(ctx::CHECKPOINT_ROOT.as_bytes());
    ad.extend_from_slice(&space.0);
    ad.extend_from_slice(&epoch.to_le_bytes());
    ad.extend_from_slice(&seq.to_le_bytes());
    ad.extend_from_slice(&state_hash.0);
    ad
}

/// `manifest_id = H("fsync chunk id v1" || object)` (PT-8.2, the spec 5.2 chunk ID
/// rule).
pub fn object_id(object: &[u8]) -> ManifestId {
    ManifestId(hash::hash(ctx::CHUNK_ID, &[object]))
}

fn seal_inner(
    k_ckpt: &AeadKey,
    space: SpaceId,
    epoch: u32,
    cp: &CheckpointRoot,
    nonce: [u8; 24],
) -> (ManifestId, Vec<u8>) {
    let pt = cp.encode();
    let ad = associated_data(space, epoch, cp.seq, &cp.state_hash);
    let mut object = Vec::with_capacity(HEADER_LEN + pt.len() + aead::TAG_LEN);
    object.push(OBJECT_VERSION);
    object.push(suite::SUITE_1.id());
    object.extend_from_slice(&nonce);
    object.extend(aead::seal(k_ckpt, &nonce, &ad, &pt));
    (object_id(&object), object)
}

/// PT-8.2: `0x01 || suite || nonce || XChaCha20-Poly1305(K_ckpt_e, nonce, CBOR(cp), ad)` with
/// a fresh random nonce, and its `manifest_id`. `k_ckpt` = `SpaceEpochKey::checkpoint_key()`
/// of epoch `e` (the newest `epoch` keyring entry before the checkpoint entry).
pub fn seal(
    k_ckpt: &AeadKey,
    space: SpaceId,
    epoch: u32,
    cp: &CheckpointRoot,
) -> Result<(ManifestId, Vec<u8>), TreeError> {
    let nonce = aead::random_nonce().map_err(|_| TreeError::Random)?;
    Ok(seal_inner(k_ckpt, space, epoch, cp, nonce))
}

/// Bind the clear root to its original space, epoch and signed manifest ID.
/// Its sequence and state hash are verified identically to an E2EE root.
pub fn seal_plaintext(
    scope: Plaintext,
    epoch: u32,
    cp: &CheckpointRoot,
) -> Result<(ManifestId, Vec<u8>), TreeError> {
    let mut payload = epoch.to_le_bytes().to_vec();
    payload.extend_from_slice(&cp.encode());
    let object = scope
        .pack(Kind::Checkpoint, &payload)
        .map_err(|_| TreeError::CheckpointMismatch("invalid checkpoint size"))?;
    Ok((ManifestId(object.id.0), object.container))
}

/// Independently read a server-readable root given a verified log entry.
pub fn open_plaintext(
    scope: Plaintext,
    epoch: u32,
    seq: u64,
    state_hash: &PageHash,
    id: ManifestId,
    object: &[u8],
) -> Result<CheckpointRoot, TreeError> {
    let bytes = scope
        .unpack(Kind::Checkpoint, ChunkId(id.0), object)
        .map_err(|_| TreeError::CheckpointMismatch("invalid plaintext checkpoint"))?;
    let pt = bytes
        .strip_prefix(&epoch.to_le_bytes())
        .ok_or(TreeError::CheckpointMismatch("wrong checkpoint epoch"))?;
    check_root(pt, seq, state_hash)
}

/// [`seal`] with a fixed nonce, for test vectors only (PT-10.2).
#[cfg(any(test, feature = "test-vectors"))]
pub fn seal_with_nonce(
    k_ckpt: &AeadKey,
    space: SpaceId,
    epoch: u32,
    cp: &CheckpointRoot,
    nonce: [u8; 24],
) -> (ManifestId, Vec<u8>) {
    seal_inner(k_ckpt, space, epoch, cp, nonce)
}

/// Opens a `CheckpointRoot` object (PT-8.2) and checks that its `seq` and `state_hash`
/// equal the keyring entry's. Any failure is [`TreeError::CheckpointMismatch`].
pub fn open(
    k_ckpt: &AeadKey,
    space: SpaceId,
    epoch: u32,
    seq: u64,
    state_hash: &PageHash,
    object: &[u8],
) -> Result<CheckpointRoot, TreeError> {
    if object.len() < HEADER_LEN + aead::TAG_LEN {
        return Err(TreeError::CheckpointMismatch("CheckpointRoot too short"));
    }
    if object[0] != OBJECT_VERSION {
        return Err(TreeError::CheckpointMismatch(
            "CheckpointRoot object version",
        ));
    }
    if object[1] != suite::SUITE_1.id() {
        return Err(TreeError::CheckpointMismatch("CheckpointRoot suite"));
    }
    let mut nonce = [0u8; 24];
    nonce.copy_from_slice(&object[2..HEADER_LEN]);
    let ad = associated_data(space, epoch, seq, state_hash);
    let pt = Zeroizing::new(
        aead::open(k_ckpt, &nonce, &ad, &object[HEADER_LEN..])
            .map_err(|_| TreeError::CheckpointMismatch("CheckpointRoot does not open"))?,
    );
    check_root(&pt, seq, state_hash)
}

fn check_root(pt: &[u8], seq: u64, state_hash: &PageHash) -> Result<CheckpointRoot, TreeError> {
    let cp = CheckpointRoot::decode(pt)?;
    if cp.seq != seq {
        return Err(TreeError::CheckpointMismatch("CheckpointRoot seq"));
    }
    if cp.state_hash != *state_hash {
        return Err(TreeError::CheckpointMismatch("CheckpointRoot state_hash"));
    }
    Ok(cp)
}

/// The `CheckpointRoot`'s edge list `[root page chunk_id]` and its `edges_hash`: the
/// `CheckpointBody.edges_hash` (PT-8.1, PT-4.3).
pub fn edges(cp: &CheckpointRoot) -> (Vec<ChunkId>, [u8; 32]) {
    let list = vec![cp.root.id];
    let h = fsync_chunk::edges_hash(&list).0;
    (list, h)
}

/// What incremental verification read.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct VerifyReport {
    /// The verified state hash.
    pub state_hash: PageHash,
    /// Pages fetched by step 4 (both trees).
    pub pages_fetched: u64,
    /// Ciphertext bytes fetched by step 4.
    pub bytes_fetched: u64,
}

/// PT-8.5 steps 2, 4 and 5 (spec 6.7 "incremental verification"), for a checkpoint `next`
/// (already opened with [`open`] against its keyring entry, step 3) given:
///
/// - `prev`: the verified previous checkpoint's tree `C1`;
/// - `folded`: `C1` with the verified log `(S1, S2]` folded on (PT-8.6), every op up to and
///   including `S2`'s last one applied and nothing after (local materializations in between
///   are fine: [`TreeState::pending_documents`] keeps step 5 complete);
/// - `next_reader`: a reader of `next`'s stored tree (e.g. [`CheckpointRoot::reader`]).
///
/// Step 1 (`S2 > S1`, `head2`) and step 3's `edges_hash` comparison with the keyring entry
/// are the caller's (keyring data). The caller MUST skip verification if it cannot decrypt
/// every op in `(S1, S2]` (PT-7.1).
///
/// Step 2: `folded.state_hash() == next.state_hash`. Step 4: `next`'s stored pages are
/// walked against `prev` by hash and `PageRef`, reading only new pages (PT-3.9 on each).
/// Step 5: every document changed in `(S1, S2]` is truncation-safe (PT-8.4). A mismatch is
/// [`TreeError::CheckpointMismatch`] (the client SHOULD then object). Store failures and
/// unsupported envelopes yield [`TreeError::Prolly`] (no verdict). Caller mistakes yield
/// [`TreeError::Usage`] (no verdict) when `folded` is
/// not folded exactly to `next.seq`, or `next_reader` not on `next`'s root.
pub async fn verify_incremental<S: PageStore>(
    prev: &Reader<S>,
    folded: &TreeState<S>,
    next: &CheckpointRoot,
    next_reader: &Reader<S>,
) -> Result<VerifyReport, TreeError> {
    // Caller preconditions (no verdict): the fold ends exactly at S2 and the reader is on
    // the checkpoint's root.
    let through = folded.last_applied().max(folded.base_pos());
    if through.map_or(0, |p| p.seq) != next.seq {
        return Err(TreeError::Usage(
            "folded state is not at the checkpoint seq",
        ));
    }
    let r = next_reader.root();
    if r.hash != next.state_hash
        || r.level != next.level
        || r.count != next.count
        || r.page.as_ref() != Some(&next.root)
    {
        return Err(TreeError::Usage("reader is not on the checkpoint root"));
    }
    // Step 2: semantics.
    if folded.state_hash().await? != next.state_hash {
        return Err(TreeError::CheckpointMismatch("state hash"));
    }
    // Step 4: storage.
    let stats = fsync_prolly::verify_stored(prev, next_reader)
        .await
        .map_err(|e| match e {
            ProllyError::Store(_) | ProllyError::UnsupportedCompactVersion(_) => {
                TreeError::Prolly(e)
            }
            _ => TreeError::CheckpointMismatch("stored tree fails page checks"),
        })?;
    // Step 5: truncation safety.
    if !folded.unsafe_documents().await?.is_empty() {
        return Err(TreeError::CheckpointMismatch(
            "document not truncation-safe",
        ));
    }
    Ok(VerifyReport {
        state_hash: next.state_hash,
        pages_fetched: stats.pages_fetched,
        bytes_fetched: stats.bytes_fetched,
    })
}
