//! Batches, the Merkle root over ops, batch IDs and the log head chain (E-10), the static
//! batch verifier (E-21.3) and the stateful log checks of spec 6.4 / 6.5 as pure functions.

use fsync_crypto::sig::{SigKeyPair, SigPublicKey, Signature};
use fsync_crypto::suite::Suite;
use fsync_crypto::{CryptoError, ctx};

use crate::chain::suite_byte_ok;
use crate::codec::{
    Bytes, Decode, DecodeError, Decoder, Encode, Encoder, MapDecoder, Result as DResult, ensure,
    from_slice,
};
use crate::ids::{self, AccountId, BatchId, DeviceId, HEAD_0, Hash32, Head, SpaceId};
use crate::keyring::state::{KeyringState, SignerError};
use crate::op::OpEnvelope;

/// `max_batch_bytes` (spec 6.3): `len(cbor(batch)) <= 1 MiB`.
pub const MAX_BATCH_BYTES: usize = 1 << 20;

/// `leaf_i = H(MERKLE_LEAF, cbor(ops[i]))` (E-10.2).
pub fn merkle_leaf(op_cbor: &[u8]) -> [u8; 32] {
    fsync_crypto::ids::merkle_leaf(op_cbor)
}

/// RFC 6962-shaped Merkle tree hash (E-10.2): `MTH([]) = H(MERKLE_EMPTY)`, `MTH([x]) = x`,
/// else `node(MTH(L[..k]), MTH(L[k..]))` with `k` the largest power of two `< n`.
pub fn merkle_root(leaves: &[[u8; 32]]) -> [u8; 32] {
    match leaves.len() {
        0 => fsync_crypto::ids::merkle_empty(),
        1 => leaves[0],
        n => {
            let mut k = 1usize;
            while k * 2 < n {
                k *= 2;
            }
            let l = merkle_root(&leaves[..k]);
            let r = merkle_root(&leaves[k..]);
            fsync_crypto::ids::merkle_node(&l, &r)
        }
    }
}

/// `head_seq = H(LOG_HEAD, head_{seq-1} || batch_id)` (E-10.4). The only head function.
pub fn next_head(prev: &Head, batch: &BatchId) -> Head {
    Head(fsync_crypto::ids::log_head(&prev.0, &batch.0))
}

/// `head_seq` from the previous head and the canonical batch bytes (server.md P-7).
pub fn log_head(prev: &Head, batch_bytes: &[u8]) -> Head {
    next_head(prev, &ids::batch_id(batch_bytes))
}

/// A batch (E-10.1, spec 6.3, plus `suite`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Batch {
    /// At least one op.
    pub ops: Vec<OpEnvelope>,
    /// Composite signature over `ctx("fsync batch v1") || cbor(batch \ {ops, sig})`.
    pub sig: Bytes,
    /// Merkle root over the ops (E-10.2).
    pub root: Hash32,
    /// Suite.
    pub suite: u8,
    /// Log position the signer had verified; 0 = empty log.
    pub seen_seq: u64,
    /// Space.
    pub space_id: SpaceId,
    /// Signing device.
    pub device_id: DeviceId,
    /// Head at `seen_seq`; `HEAD_0` when `seen_seq = 0`.
    pub seen_head: Head,
    /// Signing account.
    pub account_id: AccountId,
    /// This device's batch counter in this space; first is 1.
    pub device_seq: u64,
    /// Number of keyring entries the signer had verified (>= 2).
    pub keyring_len: u32,
}

impl Batch {
    /// Signing context (E-3.2).
    pub const SIG_CTX: &'static str = ctx::BATCH_SIG;

    /// Map keys in canonical order.
    pub const KEYS: &'static [&'static str] = &[
        "ops",
        "sig",
        "root",
        "suite",
        "seen_seq",
        "space_id",
        "device_id",
        "seen_head",
        "account_id",
        "device_seq",
        "keyring_len",
    ];

    fn encode_fields(&self, e: &mut Encoder, full: bool) {
        e.map(if full { 11 } else { 9 });
        if full {
            e.text("ops");
            self.ops.encode(e);
            e.text("sig");
            self.sig.encode(e);
        }
        e.text("root");
        self.root.encode(e);
        e.text("suite");
        e.u64(u64::from(self.suite));
        e.text("seen_seq");
        e.u64(self.seen_seq);
        e.text("space_id");
        self.space_id.encode(e);
        e.text("device_id");
        self.device_id.encode(e);
        e.text("seen_head");
        self.seen_head.encode(e);
        e.text("account_id");
        self.account_id.encode(e);
        e.text("device_seq");
        e.u64(self.device_seq);
        e.text("keyring_len");
        e.u64(u64::from(self.keyring_len));
    }

    /// `cbor(batch \ {ops, sig})` (E-3.2).
    pub fn signed_body(&self) -> Vec<u8> {
        let mut e = Encoder::new();
        self.encode_fields(&mut e, false);
        e.into_vec()
    }

    /// Signs with `key` (after `root` is set) and stores the signature.
    pub fn sign(&mut self, key: &SigKeyPair) -> core::result::Result<(), CryptoError> {
        let sig = key.sign(Self::SIG_CTX, &[&self.signed_body()])?;
        self.sig = Bytes(sig.as_bytes().to_vec());
        Ok(())
    }

    /// Deterministic signature for test vectors only.
    #[cfg(any(test, feature = "test-vectors"))]
    pub fn sign_deterministic(&mut self, key: &SigKeyPair) {
        let sig = key.sign_deterministic(Self::SIG_CTX, &[&self.signed_body()]);
        self.sig = Bytes(sig.as_bytes().to_vec());
    }

    /// `ctx || signed_body` for vectors only; never pass it to crypto (E-3.2).
    #[cfg(any(test, feature = "test-vectors"))]
    pub fn signing_input(&self) -> Vec<u8> {
        [Self::SIG_CTX.as_bytes(), &self.signed_body()].concat()
    }

    /// `batch_id = H(BATCH_ID, cbor(batch))` (E-10.3).
    pub fn id(&self) -> BatchId {
        ids::batch_id(&self.to_cbor())
    }

    /// Merkle root over `ops` (E-10.2).
    pub fn compute_root(ops: &[OpEnvelope]) -> Hash32 {
        let leaves: Vec<[u8; 32]> = ops.iter().map(|o| merkle_leaf(&o.to_cbor())).collect();
        Hash32(merkle_root(&leaves))
    }

    /// Sets `root` from `ops`.
    pub fn set_root(&mut self) {
        self.root = Batch::compute_root(&self.ops);
    }
}

impl Encode for Batch {
    fn encode(&self, e: &mut Encoder) {
        self.encode_fields(e, true);
    }
}

impl Decode for Batch {
    fn decode(d: &mut Decoder<'_>) -> DResult<Self> {
        let mut m = MapDecoder::strict(d)?;
        let (ops, leaves) = m.req_with("ops", |d| {
            let n = d.array()?;
            let mut ops = Vec::with_capacity(n.min(256));
            let mut leaves = Vec::with_capacity(n.min(256));
            for _ in 0..n {
                let raw = d.raw()?;
                leaves.push(merkle_leaf(raw));
                ops.push(from_slice::<OpEnvelope>(raw)?);
            }
            Ok((ops, leaves))
        })?;
        let sig: Bytes = m.req("sig")?;
        let root: Hash32 = m.req("root")?;
        let suite: u8 = m.req("suite")?;
        let seen_seq: u64 = m.req("seen_seq")?;
        let space_id: SpaceId = m.req("space_id")?;
        let device_id: DeviceId = m.req("device_id")?;
        let seen_head: Head = m.req("seen_head")?;
        let account_id: AccountId = m.req("account_id")?;
        let device_seq: u64 = m.req("device_seq")?;
        let keyring_len: u32 = m.req("keyring_len")?;
        m.finish()?;
        // L1 (E-10.1, E-2.8)
        ensure(
            !ops.is_empty(),
            "a batch has at least one op (E-17 issue 22)",
        )?;
        ensure(
            root.0 == merkle_root(&leaves),
            "Merkle root does not match the ops (E-10.2)",
        )?;
        ensure(suite_byte_ok(&sig, suite), "suite byte mismatch (E-2.8)")?;
        ensure(
            ops.iter().all(|o| o.suite == suite),
            "every op has the batch's suite (E-2.8)",
        )?;
        ensure(keyring_len >= 2, "keyring_len must be at least 2")?;
        ensure(device_seq >= 1, "device_seq starts at 1")?;
        if seen_seq == 0 {
            ensure(
                seen_head == HEAD_0,
                "seen_head must be HEAD_0 when seen_seq = 0",
            )?;
        }
        Ok(Batch {
            ops,
            sig,
            root,
            suite,
            seen_seq,
            space_id,
            device_id,
            seen_head,
            account_id,
            device_seq,
            keyring_len,
        })
    }
}

/// A log record `[seq, head, batch]` (E-10.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LogRecord {
    /// Position.
    pub seq: u64,
    /// Head at `seq`.
    pub head: Head,
    /// The batch.
    pub batch: Batch,
}

impl Encode for LogRecord {
    fn encode(&self, e: &mut Encoder) {
        e.array(3);
        e.u64(self.seq);
        self.head.encode(e);
        self.batch.encode(e);
    }
}

impl Decode for LogRecord {
    fn decode(d: &mut Decoder<'_>) -> DResult<Self> {
        d.array_of(3)?;
        Ok(LogRecord {
            seq: d.u64()?,
            head: d.decode()?,
            batch: d.decode()?,
        })
    }
}

/// Splits one `LogRecord` into `(seq, head, batch bytes)` without decoding the batch, so
/// callers can pass the exact bytes to [`verify_batch_static`].
pub fn split_log_record(bytes: &[u8]) -> DResult<(u64, Head, &[u8])> {
    let mut d = Decoder::new(bytes);
    d.array_of(3)?;
    let seq = d.u64()?;
    let head: Head = d.decode()?;
    let b = d.raw()?;
    d.finish()?;
    Ok((seq, head, b))
}

/// Encodes a log record from already-canonical batch bytes (server storage is byte for
/// byte).
pub fn log_record_bytes(seq: u64, head: &Head, batch_bytes: &[u8]) -> Vec<u8> {
    let mut e = Encoder::new();
    e.array(3);
    e.u64(seq);
    head.encode(&mut e);
    e.raw(batch_bytes);
    e.into_vec()
}

/// Why a batch failed the static checks (E-21.3).
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum BatchError {
    /// L1 (E-2.9 item 1) → `invalid_request` / client `NonCanonical`.
    #[error("malformed batch: {0}")]
    Malformed(DecodeError),
    /// `len(cbor(batch)) > 1 MiB` → `batch_too_large`.
    #[error("batch larger than 1 MiB")]
    TooLarge,
    /// `batch.space_id` is not the target space → `invalid_request` / client `WrongSpace`.
    #[error("batch names another space")]
    WrongSpace,
    /// Unsupported suite or below `min_suite` → `suite_rejected`.
    #[error("suite rejected")]
    Suite,
    /// → `unauthorized` / client `BatchSignature`.
    #[error("bad signature")]
    BadSignature,
    /// Device validity → `unauthorized` / client `DeviceNotValid`.
    #[error("signer: {0}")]
    Signer(SignerError),
    /// `keyring_len` beyond the verifier's keyring (client: fetch the keyring and retry).
    #[error("batch keyring_len {keyring_len} is ahead of the verified keyring")]
    KeyringAhead {
        /// The batch's `keyring_len`.
        keyring_len: u32,
    },
    /// Not a writer at prefix `keyring_len` → `not_writer` / client `RoleAtKeyring`.
    #[error("account is not a writer at the batch's keyring_len")]
    NotWriter,
}

impl From<DecodeError> for BatchError {
    fn from(e: DecodeError) -> Self {
        BatchError::Malformed(e)
    }
}

/// E-21.3: size limit, canonical decoding and every batch L1 rule (ops, root, op padding,
/// plain/kind, `version_id`, suite equality), `space_id`, suite supported and
/// `>= min_suite`, then the composite signature with the key `key` returns for
/// `(account_id, device_id, keyring_len)`.
pub fn verify_batch_static(
    bytes: &[u8],
    space: &SpaceId,
    min_suite: u8,
    key: impl FnOnce(&AccountId, &DeviceId, u32) -> Result<SigPublicKey, BatchError>,
) -> Result<Batch, BatchError> {
    if bytes.len() > MAX_BATCH_BYTES {
        return Err(BatchError::TooLarge);
    }
    let b: Batch = from_slice(bytes)?;
    if b.space_id != *space {
        return Err(BatchError::WrongSpace);
    }
    Suite::from_id(b.suite).map_err(|_| BatchError::Suite)?;
    if b.suite < min_suite {
        return Err(BatchError::Suite);
    }
    let pk = key(&b.account_id, &b.device_id, b.keyring_len)?;
    let sig = Signature::from_bytes(&b.sig).map_err(|_| BatchError::BadSignature)?;
    pk.verify(Batch::SIG_CTX, &[&b.signed_body()], &sig)
        .map_err(|_| BatchError::BadSignature)?;
    Ok(b)
}

// ---------------------------------------------------------------- stateful checks (6.4 / 6.5)

/// A failed stateful log check (spec 6.4 server commit rules, 6.5 client verification).
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum LogCheckError {
    /// Recomputed head differs (spec 6.5 step 1) → client `HeadChain`.
    #[error("head chain mismatch")]
    HeadChain,
    /// `keyring_len` differs from the current keyring length (spec 6.4 step 2) →
    /// `stale_keyring` with `keyring_n = expected`.
    #[error("stale keyring (current length {expected})")]
    StaleKeyring {
        /// Current keyring length.
        expected: u32,
    },
    /// Keyring anchoring (spec 6.5 step 4) → client `KeyringAnchor`.
    #[error("keyring anchor violated")]
    KeyringAnchor,
    /// `device_seq` does not continue (6.4 step 3 / 6.5 step 5) → `bad_device_seq`.
    #[error("device_seq does not continue (last {last})")]
    DeviceSeq {
        /// Last accepted `device_seq` (0 if none).
        last: u64,
    },
    /// `seen_seq` / `seen_head` (6.5 step 6) → client `SeenHead` / server `invalid_request`.
    #[error("seen_seq/seen_head mismatch")]
    SeenHead,
    /// An op not under the newest epoch at the batch's keyring prefix (spec 4.4) → client
    /// `EpochAtKeyring` / server `invalid_request`.
    #[error("op epoch is not the newest epoch")]
    Epoch,
}

/// Spec 6.5 step 1: the head of `batch_bytes` at `seq` given the previous head.
pub fn check_head(prev: &Head, batch_bytes: &[u8], served: &Head) -> Result<Head, LogCheckError> {
    let h = next_head(prev, &ids::batch_id(batch_bytes));
    if h == *served {
        Ok(h)
    } else {
        Err(LogCheckError::HeadChain)
    }
}

/// Spec 6.4 step 2: `keyring_len` equals the current keyring length.
pub fn check_keyring_current(b: &Batch, keyring_len_now: u32) -> Result<(), LogCheckError> {
    if b.keyring_len == keyring_len_now {
        Ok(())
    } else {
        Err(LogCheckError::StaleKeyring {
            expected: keyring_len_now,
        })
    }
}

/// Spec 6.5 step 4 (client.md C-9.2 step 4, exact anchoring): with `E_j` the verified
/// keyring entries, (a) if `keyring_len >= 1`, `E_{keyring_len-1}.log_seq < seq`; (b) if the
/// verifier holds more entries, `E_{keyring_len}.log_seq >= seq`.
pub fn check_anchors(k: &KeyringState, b: &Batch, seq: u64) -> Result<(), LogCheckError> {
    let kl = b.keyring_len;
    if kl >= 1 && kl <= k.len() && k.log_anchor(kl - 1).0 >= seq {
        return Err(LogCheckError::KeyringAnchor);
    }
    if k.len() > kl && k.log_anchor(kl).0 < seq {
        return Err(LogCheckError::KeyringAnchor);
    }
    Ok(())
}

/// Spec 6.4 step 3 / 6.5 step 5: `device_seq = last + 1` (`last = 0` when the device has no
/// batch yet). `any_start` accepts any value when the verifier bootstrapped from a
/// checkpoint and has not seen the device (client.md C-9.2 step 5).
pub fn check_device_seq(
    b: &Batch,
    last: Option<u64>,
    any_start: bool,
) -> Result<(), LogCheckError> {
    match last {
        Some(l) if l.checked_add(1) == Some(b.device_seq) => Ok(()),
        None if any_start || b.device_seq == 1 => Ok(()),
        _ => Err(LogCheckError::DeviceSeq {
            last: last.unwrap_or(0),
        }),
    }
}

/// Spec 6.5 step 6 / server.md S-9.2 step 10: `seen_seq` precedes the batch's position and
/// `seen_head` equals the head at `seen_seq` (`HEAD_0` for 0). `head_at` returns `None`
/// for a position the caller no longer knows (checkpoint bootstrap), which skips the head
/// comparison.
pub fn check_seen(
    b: &Batch,
    seq: u64,
    head_at: impl Fn(u64) -> Option<Head>,
) -> Result<(), LogCheckError> {
    if b.seen_seq >= seq {
        return Err(LogCheckError::SeenHead);
    }
    let expect = if b.seen_seq == 0 {
        Some(HEAD_0)
    } else {
        head_at(b.seen_seq)
    };
    match expect {
        Some(h) if h != b.seen_head => Err(LogCheckError::SeenHead),
        _ => Ok(()),
    }
}

/// Spec 4.4: every op uses the newest epoch at the batch's keyring prefix. A
/// `keyring_len` beyond the known keyring fails as `Epoch` (the epoch at that prefix is
/// unknown) instead of being checked against the newest known epoch.
pub fn check_epoch(k: &KeyringState, b: &Batch) -> Result<(), LogCheckError> {
    if b.keyring_len > k.len() {
        return Err(LogCheckError::Epoch);
    }
    let e = k
        .epoch_at(b.keyring_len)
        .map(|(e, _)| e)
        .ok_or(LogCheckError::Epoch)?;
    if b.ops.iter().all(|o| o.epoch == e) {
        Ok(())
    } else {
        Err(LogCheckError::Epoch)
    }
}

#[cfg(test)]
mod tests;
