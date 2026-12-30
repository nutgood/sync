//! Row structs and typed accessors per table (server.md S-4.3 to S-4.5).
//!
//! Every table of S-4.4 has a module here named after it, containing:
//!
//! - `TABLE`: the [`Table`];
//! - `T`: a typed handle ([`MapTable`] for CBOR rows, [`RawTable`] for raw protocol bytes,
//!   [`FixedTable`] for raw fixed-size values, [`CounterTable`] for counters);
//! - `key(..)`: the S-4.1 key of a row from its components, `prefix1(..)` the key prefix
//!   of the first component (for scans), `Key` + `decode_key(..)` the inverse.
//!
//! Map values are CBOR (ciborium) of the row structs, serde default field naming; byte
//! fields are CBOR byte strings; unknown fields are ignored on read; new optional fields
//! MUST be `#[serde(default)]` (S-4.3). Protocol structures are stored as the exact
//! canonical bytes received (S-4.2) and are opaque to this layer.

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

use super::{CounterRows, Dir, K, KeyRange, KeyReader, ReadTx, Rows, StoreError, Table, WriteTx};
use crate::clock::Ms;

// ---------------------------------------------------------------------------------------
// CBOR value codec (S-4.3)
// ---------------------------------------------------------------------------------------

/// CBOR-encodes a row (S-4.3).
pub fn encode_row<V: Serialize>(t: Table, v: &V) -> Result<Vec<u8>, StoreError> {
    let mut out = Vec::new();
    ciborium::into_writer(v, &mut out)
        .map_err(|e| StoreError::Backend(format!("encoding {} row: {e}", t.name())))?;
    Ok(out)
}

/// Decodes a CBOR row; a malformed value or trailing bytes are `Corrupt`.
pub fn decode_row<V: DeserializeOwned>(t: Table, bytes: &[u8]) -> Result<V, StoreError> {
    let mut rd = bytes;
    let v = ciborium::from_reader(&mut rd).map_err(|e| StoreError::corrupt(t, e.to_string()))?;
    if !rd.is_empty() {
        return Err(StoreError::corrupt(t, "trailing bytes after value"));
    }
    Ok(v)
}

// ---------------------------------------------------------------------------------------
// Typed handles
// ---------------------------------------------------------------------------------------

/// A Map table whose values are CBOR-encoded `V`.
pub struct MapTable<V> {
    pub table: Table,
    deadline: Option<fn(&V) -> Option<Ms>>,
}

impl<V> Clone for MapTable<V> {
    fn clone(&self) -> Self {
        *self
    }
}
impl<V> Copy for MapTable<V> {}

impl<V: Serialize + DeserializeOwned> MapTable<V> {
    pub const fn new(table: Table) -> Self {
        MapTable {
            table,
            deadline: None,
        }
    }

    const fn indexed(mut self, deadline: fn(&V) -> Option<Ms>) -> Self {
        self.deadline = Some(deadline);
        self
    }

    pub(crate) fn due(&self, v: &V) -> Option<Ms> {
        self.deadline.and_then(|f| f(v))
    }

    pub fn get(
        &self,
        tx: &mut (impl ReadTx + ?Sized),
        key: &[u8],
    ) -> Result<Option<V>, StoreError> {
        match tx.get(self.table, key)? {
            Some(b) => Ok(Some(decode_row(self.table, &b)?)),
            None => Ok(None),
        }
    }

    pub fn exists(&self, tx: &mut (impl ReadTx + ?Sized), key: &[u8]) -> Result<bool, StoreError> {
        Ok(tx.get(self.table, key)?.is_some())
    }

    pub fn put(
        &self,
        tx: &mut (impl WriteTx + ?Sized),
        key: &[u8],
        v: &V,
    ) -> Result<(), StoreError> {
        let b = encode_row(self.table, v)?;
        tx.put(self.table, key, &b)?;
        if let Some(at) = self.due(v) {
            super::deadlines::schedule(tx, self.table, key, at)?;
        }
        Ok(())
    }

    pub fn delete(&self, tx: &mut (impl WriteTx + ?Sized), key: &[u8]) -> Result<(), StoreError> {
        tx.delete(self.table, key)
    }

    pub fn delete_range(
        &self,
        tx: &mut (impl WriteTx + ?Sized),
        r: KeyRange<'_>,
    ) -> Result<(), StoreError> {
        tx.delete_range(self.table, r)
    }

    pub fn scan(
        &self,
        tx: &mut (impl ReadTx + ?Sized),
        r: KeyRange<'_>,
        limit: usize,
        dir: Dir,
    ) -> Result<Vec<(Vec<u8>, V)>, StoreError> {
        tx.scan(self.table, r, limit, dir)?
            .into_iter()
            .map(|(k, v)| Ok((k, decode_row(self.table, &v)?)))
            .collect()
    }

    /// See [`ReadTx::scan_capped`]. A short page may have hit the byte limit.
    pub fn scan_capped(
        &self,
        tx: &mut (impl ReadTx + ?Sized),
        r: KeyRange<'_>,
        limit: usize,
        dir: Dir,
        bytes: usize,
    ) -> Result<Vec<(Vec<u8>, V)>, StoreError> {
        tx.scan_capped(self.table, r, limit, dir, bytes)?
            .into_iter()
            .map(|(k, v)| Ok((k, decode_row(self.table, &v)?)))
            .collect()
    }

    /// Keys only (values are not decoded).
    pub fn scan_keys(
        &self,
        tx: &mut (impl ReadTx + ?Sized),
        r: KeyRange<'_>,
        limit: usize,
        dir: Dir,
    ) -> Result<Vec<Vec<u8>>, StoreError> {
        Ok(tx
            .scan(self.table, r, limit, dir)?
            .into_iter()
            .map(|(k, _)| k)
            .collect())
    }
}

/// A Map table whose values are raw bytes (protocol structures, S-4.2).
#[derive(Copy, Clone, Debug)]
pub struct RawTable {
    pub table: Table,
}

impl RawTable {
    pub const fn new(table: Table) -> Self {
        RawTable { table }
    }

    pub fn get(
        &self,
        tx: &mut (impl ReadTx + ?Sized),
        key: &[u8],
    ) -> Result<Option<Vec<u8>>, StoreError> {
        tx.get(self.table, key)
    }

    pub fn put(
        &self,
        tx: &mut (impl WriteTx + ?Sized),
        key: &[u8],
        v: &[u8],
    ) -> Result<(), StoreError> {
        tx.put(self.table, key, v)
    }

    pub fn delete(&self, tx: &mut (impl WriteTx + ?Sized), key: &[u8]) -> Result<(), StoreError> {
        tx.delete(self.table, key)
    }

    pub fn delete_range(
        &self,
        tx: &mut (impl WriteTx + ?Sized),
        r: KeyRange<'_>,
    ) -> Result<(), StoreError> {
        tx.delete_range(self.table, r)
    }

    pub fn scan(
        &self,
        tx: &mut (impl ReadTx + ?Sized),
        r: KeyRange<'_>,
        limit: usize,
        dir: Dir,
    ) -> Result<Rows, StoreError> {
        tx.scan(self.table, r, limit, dir)
    }
}

/// A key and a fixed-size value.
pub type KeyedValue<const N: usize> = (Vec<u8>, [u8; N]);

/// A Map table whose values are exactly `N` raw bytes (e.g. `medge`: a chunk id).
#[derive(Copy, Clone, Debug)]
pub struct FixedTable<const N: usize> {
    pub table: Table,
}

impl<const N: usize> FixedTable<N> {
    pub const fn new(table: Table) -> Self {
        FixedTable { table }
    }

    fn check(&self, b: Vec<u8>) -> Result<[u8; N], StoreError> {
        <[u8; N]>::try_from(b.as_slice()).map_err(|_| {
            StoreError::corrupt(self.table, format!("expected {N} bytes, got {}", b.len()))
        })
    }

    pub fn get(
        &self,
        tx: &mut (impl ReadTx + ?Sized),
        key: &[u8],
    ) -> Result<Option<[u8; N]>, StoreError> {
        tx.get(self.table, key)?.map(|b| self.check(b)).transpose()
    }

    pub fn put(
        &self,
        tx: &mut (impl WriteTx + ?Sized),
        key: &[u8],
        v: &[u8; N],
    ) -> Result<(), StoreError> {
        tx.put(self.table, key, v)
    }

    pub fn delete(&self, tx: &mut (impl WriteTx + ?Sized), key: &[u8]) -> Result<(), StoreError> {
        tx.delete(self.table, key)
    }

    pub fn delete_range(
        &self,
        tx: &mut (impl WriteTx + ?Sized),
        r: KeyRange<'_>,
    ) -> Result<(), StoreError> {
        tx.delete_range(self.table, r)
    }

    pub fn scan(
        &self,
        tx: &mut (impl ReadTx + ?Sized),
        r: KeyRange<'_>,
        limit: usize,
        dir: Dir,
    ) -> Result<Vec<KeyedValue<N>>, StoreError> {
        tx.scan(self.table, r, limit, dir)?
            .into_iter()
            .map(|(k, v)| Ok((k, self.check(v)?)))
            .collect()
    }
}

/// A Counter table (S-3.2).
#[derive(Copy, Clone, Debug)]
pub struct CounterTable {
    pub table: Table,
}

impl CounterTable {
    pub const fn new(table: Table) -> Self {
        CounterTable { table }
    }

    /// 0 when absent.
    pub fn get(&self, tx: &mut (impl ReadTx + ?Sized), key: &[u8]) -> Result<i64, StoreError> {
        tx.counter(self.table, key)
    }

    /// Atomic ADD; a counter reaching 0 is deleted (S-3.1).
    pub fn add(
        &self,
        tx: &mut (impl WriteTx + ?Sized),
        key: &[u8],
        delta: i64,
    ) -> Result<(), StoreError> {
        tx.add(self.table, key, delta)
    }

    pub fn delete(&self, tx: &mut (impl WriteTx + ?Sized), key: &[u8]) -> Result<(), StoreError> {
        tx.delete(self.table, key)
    }

    pub fn delete_range(
        &self,
        tx: &mut (impl WriteTx + ?Sized),
        r: KeyRange<'_>,
    ) -> Result<(), StoreError> {
        tx.delete_range(self.table, r)
    }

    pub fn scan(
        &self,
        tx: &mut (impl ReadTx + ?Sized),
        r: KeyRange<'_>,
        limit: usize,
        dir: Dir,
    ) -> Result<CounterRows, StoreError> {
        tx.scan_counters(self.table, r, limit, dir)
    }
}

// ---------------------------------------------------------------------------------------
// serde helper for `Vec<[u8; 32]>` as an array of byte strings
// ---------------------------------------------------------------------------------------

mod vec_bytes32 {
    use serde::de::{SeqAccess, Visitor};
    use serde::ser::SerializeSeq;
    use serde::{Deserializer, Serializer};

    pub fn serialize<S: Serializer>(v: &[[u8; 32]], s: S) -> Result<S::Ok, S::Error> {
        let mut seq = s.serialize_seq(Some(v.len()))?;
        for item in v {
            seq.serialize_element(serde_bytes::Bytes::new(item))?;
        }
        seq.end()
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<Vec<[u8; 32]>, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Vec<[u8; 32]>;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("an array of 32-byte byte strings")
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut a: A) -> Result<Self::Value, A::Error> {
                let mut out = Vec::with_capacity(a.size_hint().unwrap_or(0).min(1024));
                while let Some(b) = a.next_element::<serde_bytes::ByteArray<32>>()? {
                    out.push(b.into_array());
                }
                Ok(out)
            }
        }
        d.deserialize_seq(V)
    }
}

// ---------------------------------------------------------------------------------------
// Row structs (S-4.5)
// ---------------------------------------------------------------------------------------

/// `{}`: the empty CBOR map `0xa0` (S-4.3).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Empty {}

/// `blob_delete` value. The default is the same `{}` that older servers write.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobDeleteRow {
    /// The recovery window of a file that moved to a pool has passed. Without it, the
    /// record comes from an install and says nothing about such a file.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub expired: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccountKind {
    Person,
    Machine,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum AccountStatus {
    Active,
    /// An operator hold. Leaves the account chain and all encrypted data intact.
    Suspended,
    Reset,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountRow {
    pub kind: AccountKind,
    #[serde(with = "serde_bytes")]
    pub owner: Option<[u8; 32]>,
    /// "" for machine accounts.
    pub issuer: String,
    pub subject: String,
    /// From the newest verified ID token.
    pub email: String,
    pub email_verified: bool,
    /// A private display hint for the operator. Never part of a public profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unverified_email: Option<String>,
    pub plan: String,
    pub created_ms: Ms,
    pub status: AccountStatus,
    pub reset_requested_ms: Option<Ms>,
    pub reset_effective_ms: Option<Ms>,
    /// `identity_reset` at creation time (InviteAdmin).
    pub prior_reset_ms: Option<Ms>,
    #[serde(with = "serde_bytes")]
    pub master_blob: Vec<u8>,
    pub master_blob_updated_ms: Ms,
    /// Operator quota override in bytes. None follows the plan.
    #[serde(default)]
    pub quota_override: Option<u64>,
}

/// `identity` value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityRow {
    #[serde(with = "serde_bytes")]
    pub account_id: [u8; 32],
}

/// `identity_reset` value: last reset that took effect.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdentityResetRow {
    pub effective_ms: Ms,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChainStateRow {
    pub len: u32,
    #[serde(with = "serde_bytes")]
    pub head: [u8; 32],
    /// Opaque `AccountState` snapshot (S-8).
    #[serde(with = "serde_bytes")]
    pub state: Vec<u8>,
}

/// `device_signin` value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceSigninRow {
    pub last_id_token_ms: Ms,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollmentRow {
    #[serde(with = "serde_bytes")]
    pub account_id: [u8; 32],
    #[serde(with = "serde_bytes")]
    pub device_id: [u8; 16],
    #[serde(with = "serde_bytes")]
    pub dkem_public: Vec<u8>,
    #[serde(with = "serde_bytes")]
    pub dsig_public: Vec<u8>,
    pub client_id: String,
    pub namespace: String,
    pub requested_key: String,
    pub device_label: Option<String>,
    pub code: String,
    /// pending | approved | declined
    pub status: String,
    pub created_ms: Ms,
    pub expires_ms: Ms,
}

/// A 32-byte secret stored in a row (session MAC keys, KEM shared secrets). Serialized
/// exactly like `#[serde(with = "serde_bytes")] [u8; 32]` (a CBOR byte string), but its
/// `Debug` is redacted, so logging a row never leaks it, and it is zeroized on drop.
#[derive(Clone, PartialEq, Eq, zeroize::Zeroize, zeroize::ZeroizeOnDrop)]
pub struct SecretKey32([u8; 32]);

impl SecretKey32 {
    pub const fn new(b: [u8; 32]) -> Self {
        SecretKey32(b)
    }

    /// The secret bytes.
    pub fn expose(&self) -> &[u8; 32] {
        &self.0
    }
}

impl From<[u8; 32]> for SecretKey32 {
    fn from(b: [u8; 32]) -> Self {
        SecretKey32(b)
    }
}

impl std::fmt::Debug for SecretKey32 {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("<redacted>")
    }
}

impl Serialize for SecretKey32 {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        serde_bytes::serialize(&self.0, s)
    }
}

impl<'de> Deserialize<'de> for SecretKey32 {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let b: [u8; 32] = serde_bytes::deserialize(d)?;
        Ok(SecretKey32(b))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingSessionRow {
    #[serde(with = "serde_bytes")]
    pub account_id: [u8; 32],
    #[serde(with = "serde_bytes")]
    pub device_id: [u8; 16],
    #[serde(with = "serde_bytes")]
    pub client_nonce: [u8; 32],
    #[serde(with = "serde_bytes")]
    pub server_nonce: [u8; 32],
    #[serde(with = "serde_bytes")]
    pub kem_ciphertext: Vec<u8>,
    pub shared_secret: SecretKey32,
    pub created_ms: Ms,
    /// Verified email of the ID token, if one was presented.
    pub email: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionRow {
    pub session_id: String,
    #[serde(with = "serde_bytes")]
    pub account_id: [u8; 32],
    #[serde(with = "serde_bytes")]
    pub device_id: [u8; 16],
    pub session_key: SecretKey32,
    pub created_ms: Ms,
    pub expires_ms: Ms,
    pub email: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpaceRow {
    /// Materialized from the signed genesis for queries. Legacy rows are encrypted.
    #[serde(default, skip_serializing_if = "encrypted_profile")]
    pub confidentiality: fsync_proto::Confidentiality,
    pub namespace: String,
    #[serde(with = "serde_bytes")]
    pub owner: [u8; 32],
    #[serde(with = "serde_bytes")]
    pub parent: Option<[u8; 16]>,
    pub region: String,
    /// active | deleted
    pub status: String,
    pub created_ms: Ms,
    pub deleted_ms: Option<Ms>,
    pub min_suite: u8,
}

fn encrypted_profile(profile: &fsync_proto::Confidentiality) -> bool {
    *profile == fsync_proto::Confidentiality::E2ee
}

/// `space_head` value (spec 10.6 `(space,"head")`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeadRow {
    pub seq: u64,
    #[serde(with = "serde_bytes")]
    pub head: [u8; 32],
    pub oldest_seq: u64,
    pub keyring_len: u32,
    #[serde(with = "serde_bytes")]
    pub keyring_hash: [u8; 32],
    pub epoch: u32,
}

/// `keyring` value (spec 10.6 `(space,"keyring",n)`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyringRow {
    #[serde(with = "serde_bytes")]
    pub hash: [u8; 32],
    pub committed_ms: Ms,
    #[serde(with = "serde_bytes")]
    pub account_id: [u8; 32],
    /// Raw `KeyringEntry` bytes (S-4.2).
    #[serde(with = "serde_bytes")]
    pub entry: Vec<u8>,
}

/// `log` value (spec 10.6 `(space,"log",seq,part)`, unsplit).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogRow {
    #[serde(with = "serde_bytes")]
    pub head: [u8; 32],
    pub committed_ms: Ms,
    #[serde(with = "serde_bytes")]
    pub account_id: [u8; 32],
    #[serde(with = "serde_bytes")]
    pub device_id: [u8; 16],
    /// Raw `Batch` bytes (S-4.2).
    #[serde(with = "serde_bytes")]
    pub batch: Vec<u8>,
}

/// `log_head` value: head after batch `seq`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogHeadRow {
    #[serde(with = "serde_bytes")]
    pub head: [u8; 32],
}

/// `devseq` value (spec 10.6 `(space,"devseq",device)`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevseqRow {
    pub device_seq: u64,
}

/// `devbatch` value (idempotent append, S-9.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DevbatchRow {
    pub seq: u64,
    #[serde(with = "serde_bytes")]
    pub head: [u8; 32],
    #[serde(with = "serde_bytes")]
    pub batch_hash: [u8; 32],
}

/// `member` value (materialized keyring state).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemberRow {
    /// person | machine | link | server
    pub kind: String,
    /// reader | writer | admin | owner
    pub role: String,
    pub checkpointer: bool,
    /// `None` for links.
    #[serde(with = "serde_bytes")]
    pub key_id: Option<[u8; 32]>,
    pub inherited: bool,
    pub expiry_ms: Option<Ms>,
    pub writer_limit: Option<u64>,
    pub added_n: u32,
}

/// `link_token` value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LinkTokenRow {
    #[serde(with = "serde_bytes")]
    pub space_id: [u8; 16],
    #[serde(with = "serde_bytes")]
    pub link_id: [u8; 32],
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LeaseRow {
    pub lease_id: String,
    #[serde(with = "serde_bytes")]
    pub account_id: [u8; 32],
    #[serde(with = "serde_bytes")]
    pub device_id: [u8; 16],
    pub expires_ms: Ms,
}

/// `position` value: truncation floor (spec 6.7).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PositionRow {
    #[serde(with = "serde_bytes")]
    pub account_id: [u8; 32],
    pub seq: u64,
    pub at_ms: Ms,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointRow {
    pub seq: u64,
    #[serde(with = "serde_bytes")]
    pub head: [u8; 32],
    #[serde(with = "serde_bytes")]
    pub manifest_id: [u8; 32],
    #[serde(with = "serde_bytes")]
    pub state_hash: [u8; 32],
    pub signed_ms: Ms,
    pub released: bool,
}

/// `version` value (spec 10.6 `(space,"node",node_tag,seq)`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionRow {
    /// version | tombstone | moved
    pub kind: String,
    #[serde(with = "serde_bytes")]
    pub version_id: [u8; 32],
    #[serde(with = "vec_bytes32")]
    pub parents: Vec<[u8; 32]>,
    #[serde(with = "serde_bytes")]
    pub manifest_id: Option<[u8; 32]>,
    pub committed_ms: Ms,
    pub superseded: bool,
    /// Optional replaceable attachments. Absent on existing installations.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub derivatives: Vec<DerivativeRow>,
    /// Account that signed the version, kept after its log row is truncated.
    /// Absent in rows of older servers.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "serde_bytes")]
    pub author: Option<[u8; 32]>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DerivativeRow {
    pub slot: u8,
    #[serde(with = "serde_bytes")]
    pub manifest_id: [u8; 32],
}

/// `version_id` value.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionIdRow {
    pub seq: u64,
    pub op: u16,
}

/// `retention_cursor` value: a retention pass over one space in progress.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RetentionCursorRow {
    #[serde(with = "serde_bytes")]
    pub after: Vec<u8>,
    pub pass_started_ms: Ms,
    /// Log head when the pass started. Absent in cursors of older servers,
    /// which cannot be resumed.
    #[serde(default)]
    pub seq: Option<u64>,
    /// Digest of the policy applied so far.
    #[serde(default, with = "serde_bytes")]
    pub policy: Vec<u8>,
    /// Earliest future removal among the nodes already evaluated.
    #[serde(default)]
    pub next_ms: Option<Ms>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptanceRec {
    /// Raw `Acceptance` bytes (S-4.2).
    #[serde(with = "serde_bytes")]
    pub raw: Vec<u8>,
    #[serde(with = "serde_bytes")]
    pub account_id: [u8; 32],
    #[serde(with = "serde_bytes")]
    pub account_key_id: [u8; 32],
    pub accepted_ms: Ms,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteRow {
    #[serde(with = "serde_bytes")]
    pub space_id: [u8; 16],
    pub email: String,
    pub email_lc: String,
    pub role: String,
    pub with_history: bool,
    pub expires_ms: Ms,
    /// Has a verification key.
    pub self_delivered: bool,
    /// pending | accepted | completed | cancelled
    pub status: String,
    #[serde(with = "serde_bytes")]
    pub inviter: [u8; 32],
    pub keyring_n: u32,
    pub acceptance: Option<AcceptanceRec>,
    pub sent_count: u32,
    pub last_sent_ms: Option<Ms>,
}

/// `blob` value: the physical object.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobRow {
    pub size: u64,
    pub owners: u32,
    /// File stores use the logical chunk id. Shared stores use an immutable,
    /// unique physical key for the lifetime of this allocation.
    #[serde(default, skip_serializing_if = "Option::is_none", with = "serde_bytes")]
    pub object: Option<[u8; 32]>,
    /// Location of this immutable generation. Absent for the original store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<crate::pools::Target>,
}

/// An uncommitted upload can only become live while its intent is pending.
/// Fencing the intent or retiring a live allocation makes deletion final.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectReapRow {
    pub pending: bool,
    /// Failed DELETEs so far. The deadline in the key already includes the
    /// resulting backoff.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub attempts: u32,
    /// Location of this immutable generation. Absent for the original store.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub placement: Option<crate::pools::Target>,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

/// `owner_chunk` value (spec 10.6 `(chunk,"loc")` + `(chunk,"del")`, per owner). Counted
/// against quota iff `del_ms` is `None`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct OwnerChunkRow {
    pub size: u64,
    #[serde(with = "serde_bytes")]
    pub space_id: [u8; 16],
    pub namespace: String,
    #[serde(with = "serde_bytes")]
    pub writer: [u8; 32],
    pub staged_ms: Ms,
    pub del_ms: Option<Ms>,
}

/// `mstate` value (spec 10.6 `(manifest,"state")`, per owner).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MStateRow {
    #[serde(with = "serde_bytes")]
    pub edges_hash: [u8; 32],
    pub received: u32,
    pub complete: bool,
    pub live: bool,
    /// Registered through this space.
    #[serde(with = "serde_bytes")]
    pub space_id: [u8; 16],
    pub created_ms: Ms,
}

/// `manifest_drop` value: GC work queue.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestDropRow {
    pub enqueued_ms: Ms,
    pub next_index: u32,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReservationRow {
    #[serde(with = "serde_bytes")]
    pub space_id: [u8; 16],
    #[serde(with = "serde_bytes")]
    pub owner: [u8; 32],
    pub namespace: String,
    #[serde(with = "serde_bytes")]
    pub writer: [u8; 32],
    pub bytes: u64,
    pub consumed: u64,
    pub expires_ms: Ms,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NsRow {
    pub fetched_ms: Option<Ms>,
    pub attempt_ms: Ms,
    pub manifest_json: Option<String>,
    pub verified: bool,
    pub grant_sig_ok: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdemRow {
    #[serde(with = "serde_bytes")]
    pub req_hash: [u8; 32],
    pub status: u16,
    pub content_type: String,
    #[serde(with = "serde_bytes")]
    pub body: Vec<u8>,
    pub at_ms: Ms,
}

// ---------------------------------------------------------------------------------------
// Per-table modules (S-4.4)
// ---------------------------------------------------------------------------------------

macro_rules! comp_arg {
    (id16) => {
        &[u8; 16]
    };
    (id32) => {
        &[u8; 32]
    };
    (u16) => {
        u16
    };
    (u32) => {
        u32
    };
    (u64) => {
        u64
    };
    (ms) => {
        Ms
    };
    (str) => {
        &str
    };
}

macro_rules! comp_field {
    (id16) => {
        [u8; 16]
    };
    (id32) => {
        [u8; 32]
    };
    (u16) => {
        u16
    };
    (u32) => {
        u32
    };
    (u64) => {
        u64
    };
    (ms) => {
        Ms
    };
    (str) => {
        String
    };
}

macro_rules! comp_push {
    (id16, $k:expr, $v:expr) => {
        $k.id(&$v[..])
    };
    (id32, $k:expr, $v:expr) => {
        $k.id(&$v[..])
    };
    (u16, $k:expr, $v:expr) => {
        $k.u16($v)
    };
    (u32, $k:expr, $v:expr) => {
        $k.u32($v)
    };
    (u64, $k:expr, $v:expr) => {
        $k.u64($v)
    };
    (ms, $k:expr, $v:expr) => {
        $k.ms($v)
    };
    (str, $k:expr, $v:expr) => {
        $k.str($v)
    };
}

macro_rules! comp_read {
    (id16, $r:expr) => {
        $r.id::<16>()?
    };
    (id32, $r:expr) => {
        $r.id::<32>()?
    };
    (u16, $r:expr) => {
        $r.u16()?
    };
    (u32, $r:expr) => {
        $r.u32()?
    };
    (u64, $r:expr) => {
        $r.u64()?
    };
    (ms, $r:expr) => {
        $r.ms()?
    };
    (str, $r:expr) => {
        $r.str()?
    };
}

macro_rules! comp_ref {
    (id16, $e:expr) => {
        &$e
    };
    (id32, $e:expr) => {
        &$e
    };
    (u16, $e:expr) => {
        $e
    };
    (u32, $e:expr) => {
        $e
    };
    (u64, $e:expr) => {
        $e
    };
    (ms, $e:expr) => {
        $e
    };
    (str, $e:expr) => {
        &$e
    };
}

macro_rules! handle_ty {
    (map ($row:ty)) => { MapTable<$row> };
    (raw) => { RawTable };
    (fixed32) => { FixedTable<32> };
    (counter) => { CounterTable };
}

macro_rules! tables {
    ($(
        $(#[doc = $doc:literal])*
        $m:ident: $t:ident, $vk:ident $(($row:ty))?,
            [$f1:ident: $c1:ident $(, $f:ident: $c:ident)*] $(, due = $due:expr)?;
    )*) => {$(
        $(#[doc = $doc])*
        pub mod $m {
            #[allow(unused_imports)]
            use super::*;

            pub const TABLE: Table = Table::$t;
            pub const T: handle_ty!($vk $(($row))?) = <handle_ty!($vk $(($row))?)>::new(TABLE)$(.indexed($due))?;

            /// The S-4.1 key of a row.
            pub fn key($f1: comp_arg!($c1) $(, $f: comp_arg!($c))*) -> Vec<u8> {
                let k = K::new();
                let k = comp_push!($c1, k, $f1);
                $( let k = comp_push!($c, k, $f); )*
                k.into_vec()
            }

            /// Key prefix of every row whose first component is the given one.
            pub fn prefix1($f1: comp_arg!($c1)) -> Vec<u8> {
                comp_push!($c1, K::new(), $f1).into_vec()
            }

            /// Decoded key components.
            #[derive(Clone, Debug, PartialEq, Eq)]
            pub struct Key {
                pub $f1: comp_field!($c1),
                $( pub $f: comp_field!($c), )*
            }

            impl Key {
                pub fn encode(&self) -> Vec<u8> {
                    key(comp_ref!($c1, self.$f1) $(, comp_ref!($c, self.$f))*)
                }
            }

            /// Inverse of [`key`]; malformed keys are `Corrupt`.
            pub fn decode_key(bytes: &[u8]) -> Result<Key, StoreError> {
                let mut r = KeyReader::new(TABLE, bytes);
                let $f1 = comp_read!($c1, r);
                $( let $f = comp_read!($c, r); )*
                r.finish()?;
                Ok(Key { $f1 $(, $f)* })
            }
        }
    )*

        impl Table {
            /// The ordered S-4.1 key components for metadata inspection.
            /// Opaque tables define their own key layouts.
            pub const fn key_components(self) -> &'static [(&'static str, &'static str)] {
                match self {
                    $( Table::$t => &[
                        (stringify!($f1), stringify!($c1)),
                        $((stringify!($f), stringify!($c)),)*
                    ], )*
                    Table::Reference | Table::Due | Table::Transient | Table::Host => &[],
                }
            }
        }
    };
}

tables! {
    // Accounts and sessions
    account: Account, map(AccountRow), [account_id: id32], due = |row| match row.status {
        AccountStatus::Active => row.reset_effective_ms,
        AccountStatus::Reset => row.reset_effective_ms.map(|ms| ms.saturating_add(crate::domain::accounts::RESET_SPACES_AFTER_MS)),
        AccountStatus::Suspended => None,
    };
    identity: Identity, map(IdentityRow), [issuer: str, subject: str];
    /// Last reset that took effect.
    identity_reset: IdentityReset, map(IdentityResetRow), [issuer: str, subject: str];
    /// Raw `ChainEntry`.
    chain: Chain, raw, [account_id: id32, n: u32];
    chain_state: ChainState, map(ChainStateRow), [account_id: id32];
    device_signin: DeviceSignin, map(DeviceSigninRow), [account_id: id32, device_id: id16];
    email_index: EmailIndex, map(Empty), [email_lc: str, account_id: id32];
    enrollment: Enrollment, map(EnrollmentRow), [enrollment_id: str],
        due = |r| Some(r.expires_ms.saturating_add(crate::DAY));
    enrollment_by_account: EnrollmentByAccount, map(Empty), [account_id: id32, enrollment_id: str];
    pending_session: PendingSession, map(PendingSessionRow), [session_id: str],
        due = |r| Some(r.created_ms.saturating_add(crate::auth::session::PENDING_TTL_MS + 1));
    session: Session, map(SessionRow), [token_hash: id32], due = |r| Some(r.expires_ms);
    session_by_device: SessionByDevice, map(Empty),
        [account_id: id32, device_id: id16, token_hash: id32];

    // Spaces, keyrings, logs
    space: Space, map(SpaceRow), [space_id: id16], due = |row| {
        row.deleted_ms.filter(|_| row.status == "deleted")
            .map(|ms|ms.saturating_add(crate::workers::storage::PURGE_AFTER_MS))
    };
    /// Spec 10.6 `(space,"head")`.
    space_head: SpaceHead, map(HeadRow), [space_id: id16];
    /// Spec 10.6 `(space,"keyring",n)`.
    keyring: Keyring, map(KeyringRow), [space_id: id16, n: u32];
    /// Raw proto `KeyringState` snapshot (S-8).
    keyring_state: KeyringState, raw, [space_id: id16];
    /// Spec 10.6 `(space,"log",seq,part)`, unsplit.
    log: Log, map(LogRow), [space_id: id16, seq: u64];
    /// Head after batch `seq`; survives truncation, deleted only at space purge.
    log_head: LogHead, map(LogHeadRow), [space_id: id16, seq: u64];
    /// Spec 10.6 `(space,"devseq",device)`.
    devseq: Devseq, map(DevseqRow), [space_id: id16, device_id: id16];
    devbatch: Devbatch, map(DevbatchRow), [space_id: id16, device_id: id16, device_seq: u64];
    member: Member, map(MemberRow), [space_id: id16, subject_id: id32];
    account_space: AccountSpace, map(Empty), [account_id: id32, space_id: id16];
    space_child: SpaceChild, map(Empty), [parent_id: id16, child_id: id16];
    space_by_owner: SpaceByOwner, map(Empty), [owner: id32, space_id: id16];
    link_token: LinkToken, map(LinkTokenRow), [token_hash: id32];
    link_token_by_space: LinkTokenBySpace, map(Empty), [space_id: id16, token_hash: id32];
    lease: Lease, map(LeaseRow), [space_id: id16], due = |r| Some(r.expires_ms);
    /// Truncation floor (spec 6.7).
    position: Position, map(PositionRow), [space_id: id16, device_id: id16];
    checkpoint: Checkpoint, map(CheckpointRow), [space_id: id16, keyring_n: u32];
    objection: Objection, map(Empty),
        [space_id: id16, checkpoint_n: u32, seq: u64, account_id: id32];
    /// Spec 10.6 `(space,"node",node_tag,seq)`.
    version: Version, map(VersionRow), [space_id: id16, node_tag: id32, seq: u64, op: u16];
    version_id: VersionId, map(VersionIdRow), [space_id: id16, node_tag: id32, version_id: id32];
    retention_cursor: RetentionCursor, map(RetentionCursorRow), [space_id: id16];
    /// Bytes accepted under the 11.4 allowance that UTC day.
    overquota_day: OverquotaDay, counter, [space_id: id16, day: u32];
    invite: Invite, map(InviteRow), [invite_id: id16];
    invite_by_space: InviteBySpace, map(Empty), [space_id: id16, invite_id: id16];
    invite_by_email: InviteByEmail, map(Empty), [email_lc: str, invite_id: id16];

    // Storage and accounting
    /// Physical object.
    blob: Blob, map(BlobRow), [chunk_id: id32];
    owner_chunk: OwnerChunk, map(OwnerChunkRow), [owner: id32, chunk_id: id32];
    chunk_owner: ChunkOwner, map(Empty), [chunk_id: id32, owner: id32];
    /// Refcount (spec 10.6 `(chunk,"ref")`, per owner).
    chunk_ref: ChunkRef, counter, [owner: id32, chunk_id: id32];
    owner_chunk_staged: OwnerChunkStaged, map(Empty), [staged_ms: ms, owner: id32, chunk_id: id32];
    owner_chunk_del: OwnerChunkDel, map(Empty), [del_ms: ms, owner: id32, chunk_id: id32];
    /// Chunk reachable from the space (have-query scope).
    space_chunk: SpaceChunk, map(Empty), [space_id: id16, chunk_id: id32];
    chunk_space: ChunkSpace, map(Empty), [chunk_id: id32, space_id: id16];
    /// Spec 10.6 `(manifest,"state")`, per owner.
    mstate: Mstate, map(MStateRow), [owner: id32, manifest_id: id32];
    mstate_pending: MstatePending, map(Empty), [created_ms: ms, owner: id32, manifest_id: id32];
    /// Number of spaces S with `space_manifest(S,M) > 0`.
    mroot: Mroot, counter, [owner: id32, manifest_id: id32];
    /// Raw 32-byte chunk id at position `index` of M's edge list.
    medge: Medge, fixed32, [owner: id32, manifest_id: id32, index: u32];
    /// Occurrences of C in M's edge list.
    medge_set: MedgeSet, counter, [owner: id32, manifest_id: id32, chunk_id: id32];
    /// `medge_set` reversed (upward search, S-9.4.7).
    medge_rev: MedgeRev, counter, [owner: id32, chunk_id: id32, manifest_id: id32];
    /// Retained references in S (spec 10.6 `(space,"manifest",id)`).
    space_manifest: SpaceManifest, counter, [space_id: id16, manifest_id: id32];
    manifest_space: ManifestSpace, map(Empty), [owner: id32, manifest_id: id32, space_id: id16];
    manifest_drop: ManifestDrop, map(ManifestDropRow), [owner: id32, manifest_id: id32];
    blob_delete: BlobDelete, map(BlobDeleteRow), [chunk_id: id32];
    object_reap: ObjectReap, map(ObjectReapRow), [after_ms: ms, object: id32];
    reservation: Reservation, map(ReservationRow), [reservation_id: str];
    reservation_by_space: ReservationBySpace, map(Empty), [space_id: id16, reservation_id: str];
    reservation_expiry: ReservationExpiry, map(Empty), [expires_ms: ms, reservation_id: str];
    ns_used: NsUsed, counter, [owner: id32, namespace: str];
    ns_reserved: NsReserved, counter, [owner: id32, namespace: str];
    acct_reserved: AcctReserved, counter, [owner: id32];
    /// Spec 10.6 `(account,"writer",space)`.
    writer_used: WriterUsed, counter, [space_id: id16, writer: id32];
    writer_reserved: WriterReserved, counter, [space_id: id16, writer: id32];

    // Namespaces and misc
    ns_manifest: NsManifest, map(NsRow), [namespace: str];
    /// Active spaces in the namespace.
    ns_spaces: NsSpaces, counter, [namespace: str];
    idem: Idem, map(IdemRow), [scope: str, idem_key: str];
    idem_expiry: IdemExpiry, map(Empty), [at_ms: ms, scope: str, idem_key: str];
}

/// Disclosed graph and its signed history.
pub mod reference {
    use super::*;
    pub const TABLE: Table = Table::Reference;
    pub const T: RawTable = RawTable::new(TABLE);
}

/// Secondary time indexes and per-table backfill cursors.
pub mod due {
    use super::*;
    pub const TABLE: Table = Table::Due;
    pub const T: RawTable = RawTable::new(TABLE);
}

/// Private, short-lived coordination data shared by API processes.
pub mod transient {
    use super::*;
    pub const TABLE: Table = Table::Transient;
    pub const T: RawTable = RawTable::new(TABLE);
}

/// Application-owned rows. The embedding host defines the key and value encodings.
pub mod host {
    use super::*;
    pub const TABLE: Table = Table::Host;
    pub const T: RawTable = RawTable::new(TABLE);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::TableKind;

    /// server.md S-4.4: every table has a module whose handle has the table's kind.
    #[test]
    fn handles_match_table_kinds() {
        let handles: Vec<(Table, TableKind)> = vec![
            (host::T.table, TableKind::Map),
            (transient::T.table, TableKind::Map),
            (due::T.table, TableKind::Map),
            (account::T.table, TableKind::Map),
            (identity::T.table, TableKind::Map),
            (identity_reset::T.table, TableKind::Map),
            (chain::T.table, TableKind::Map),
            (chain_state::T.table, TableKind::Map),
            (device_signin::T.table, TableKind::Map),
            (email_index::T.table, TableKind::Map),
            (enrollment::T.table, TableKind::Map),
            (enrollment_by_account::T.table, TableKind::Map),
            (pending_session::T.table, TableKind::Map),
            (session::T.table, TableKind::Map),
            (session_by_device::T.table, TableKind::Map),
            (space::T.table, TableKind::Map),
            (space_head::T.table, TableKind::Map),
            (keyring::T.table, TableKind::Map),
            (keyring_state::T.table, TableKind::Map),
            (log::T.table, TableKind::Map),
            (devseq::T.table, TableKind::Map),
            (devbatch::T.table, TableKind::Map),
            (member::T.table, TableKind::Map),
            (account_space::T.table, TableKind::Map),
            (space_child::T.table, TableKind::Map),
            (space_by_owner::T.table, TableKind::Map),
            (link_token::T.table, TableKind::Map),
            (lease::T.table, TableKind::Map),
            (position::T.table, TableKind::Map),
            (checkpoint::T.table, TableKind::Map),
            (objection::T.table, TableKind::Map),
            (version::T.table, TableKind::Map),
            (version_id::T.table, TableKind::Map),
            (retention_cursor::T.table, TableKind::Map),
            (overquota_day::T.table, TableKind::Counter),
            (invite::T.table, TableKind::Map),
            (invite_by_space::T.table, TableKind::Map),
            (invite_by_email::T.table, TableKind::Map),
            (blob::T.table, TableKind::Map),
            (owner_chunk::T.table, TableKind::Map),
            (chunk_owner::T.table, TableKind::Map),
            (chunk_ref::T.table, TableKind::Counter),
            (owner_chunk_staged::T.table, TableKind::Map),
            (owner_chunk_del::T.table, TableKind::Map),
            (space_chunk::T.table, TableKind::Map),
            (chunk_space::T.table, TableKind::Map),
            (mstate::T.table, TableKind::Map),
            (mstate_pending::T.table, TableKind::Map),
            (mroot::T.table, TableKind::Counter),
            (medge::T.table, TableKind::Map),
            (medge_set::T.table, TableKind::Counter),
            (space_manifest::T.table, TableKind::Counter),
            (manifest_space::T.table, TableKind::Map),
            (manifest_drop::T.table, TableKind::Map),
            (blob_delete::T.table, TableKind::Map),
            (object_reap::T.table, TableKind::Map),
            (reservation::T.table, TableKind::Map),
            (reservation_by_space::T.table, TableKind::Map),
            (link_token_by_space::T.table, TableKind::Map),
            (reservation_expiry::T.table, TableKind::Map),
            (ns_used::T.table, TableKind::Counter),
            (ns_reserved::T.table, TableKind::Counter),
            (acct_reserved::T.table, TableKind::Counter),
            (writer_used::T.table, TableKind::Counter),
            (writer_reserved::T.table, TableKind::Counter),
            (ns_manifest::T.table, TableKind::Map),
            (ns_spaces::T.table, TableKind::Counter),
            (idem::T.table, TableKind::Map),
            (idem_expiry::T.table, TableKind::Map),
            (medge_rev::T.table, TableKind::Counter),
            (log_head::T.table, TableKind::Map),
            (reference::T.table, TableKind::Map),
        ];
        assert_eq!(handles.len(), Table::ALL.len());
        let mut seen = std::collections::HashSet::new();
        for (t, kind) in handles {
            assert_eq!(t.kind(), kind, "{}", t.name());
            assert!(seen.insert(t));
        }
    }

    /// server.md S-4.1: generated key functions and their inverses.
    #[test]
    fn key_round_trips() {
        let s = [1u8; 16];
        let a = [2u8; 32];
        let k = version::key(&s, &a, 42, 7);
        assert_eq!(
            Table::Version.key_components(),
            [
                ("space_id", "id16"),
                ("node_tag", "id32"),
                ("seq", "u64"),
                ("op", "u16")
            ]
        );
        assert!(Table::Reference.key_components().is_empty());
        assert_eq!(k.len(), 16 + 32 + 8 + 2);
        let d = version::decode_key(&k).unwrap();
        assert_eq!(
            d,
            version::Key {
                space_id: s,
                node_tag: a,
                seq: 42,
                op: 7
            }
        );
        assert_eq!(d.encode(), k);
        assert!(k.starts_with(&version::prefix1(&s)));

        let k = idem_expiry::key(5_000, "acct:x", "key\0y");
        let d = idem_expiry::decode_key(&k).unwrap();
        assert_eq!(d.at_ms, 5_000);
        assert_eq!(d.scope, "acct:x");
        assert_eq!(d.idem_key, "key\0y");
        assert_eq!(d.encode(), k);

        let k = invite_by_email::key("a@b.c", &[0xFF; 16]);
        assert_eq!(
            invite_by_email::decode_key(&k).unwrap().invite_id,
            [0xFF; 16]
        );
        // Truncated / extended keys are corrupt.
        assert!(version::decode_key(&k[..10]).is_err());
        let mut long = version::key(&s, &a, 1, 1);
        long.push(0);
        assert!(matches!(
            version::decode_key(&long),
            Err(StoreError::Corrupt {
                table: "version",
                ..
            })
        ));
    }

    /// server.md S-4.3: `{}` is the empty CBOR map `0xa0`.
    #[test]
    fn empty_value_is_a0() {
        assert_eq!(encode_row(Table::EmailIndex, &Empty {}).unwrap(), [0xa0]);
        let _: Empty = decode_row(Table::EmailIndex, &[0xa0]).unwrap();
        // Unknown fields are ignored on read (S-4.3).
        let mut m = Vec::new();
        ciborium::into_writer(&serde_json::json!({"x": 1}), &mut m).unwrap();
        let _: Empty = decode_row(Table::EmailIndex, &m).unwrap();
    }

    pub(crate) fn sample_account() -> AccountRow {
        AccountRow {
            kind: AccountKind::Person,
            owner: None,
            issuer: "https://issuer".into(),
            subject: "sub".into(),
            email: "a@b.c".into(),
            email_verified: true,
            unverified_email: None,
            plan: "standard".into(),
            created_ms: 1_700_000_000_000,
            status: AccountStatus::Active,
            reset_requested_ms: None,
            reset_effective_ms: None,
            prior_reset_ms: Some(5),
            master_blob: vec![1, 2, 3],
            master_blob_updated_ms: 1_700_000_000_001,
            quota_override: None,
        }
    }

    /// server.md S-4.3: rows round-trip, fixed arrays are byte strings, new optional
    /// fields default when absent, unknown fields are ignored.
    #[test]
    fn rows_round_trip_and_evolve() {
        let row = sample_account();
        let b = encode_row(Table::Account, &row).unwrap();
        assert_eq!(decode_row::<AccountRow>(Table::Account, &b).unwrap(), row);

        // `quota_override` absent (older value) -> None; unknown member ignored.
        let mut v: ciborium::Value = ciborium::from_reader(&b[..]).unwrap();
        if let ciborium::Value::Map(m) = &mut v {
            m.retain(|(k, _)| k.as_text() != Some("quota_override"));
            m.push((
                ciborium::Value::Text("future_field".into()),
                ciborium::Value::Integer(9.into()),
            ));
        }
        let mut b2 = Vec::new();
        ciborium::into_writer(&v, &mut b2).unwrap();
        assert_eq!(decode_row::<AccountRow>(Table::Account, &b2).unwrap(), row);

        let mut vr = VersionRow {
            derivatives: vec![],
            author: None,
            kind: "version".into(),
            version_id: [9; 32],
            parents: vec![[1; 32], [2; 32]],
            manifest_id: Some([3; 32]),
            committed_ms: 77,
            superseded: false,
        };
        let b = encode_row(Table::Version, &vr).unwrap();
        assert_eq!(decode_row::<VersionRow>(Table::Version, &b).unwrap(), vr);
        // Rows of older servers have no author, and stay byte for byte the same.
        let v: ciborium::Value = ciborium::from_reader(&b[..]).unwrap();
        assert!(
            v.as_map()
                .unwrap()
                .iter()
                .all(|(k, _)| k.as_text() != Some("author"))
        );
        vr.author = Some([4; 32]);
        let named = encode_row(Table::Version, &vr).unwrap();
        assert_eq!(
            decode_row::<VersionRow>(Table::Version, &named).unwrap(),
            vr
        );
        // Byte strings (major type 2, 0x58 0x20 = 32 bytes), not arrays of ints.
        let needle = [0x58u8, 0x20, 9, 9, 9];
        assert!(b.windows(needle.len()).any(|w| w == needle));
    }

    /// Adversarial values: tampered, truncated, wrong types, wrong array lengths,
    /// trailing bytes are all `Corrupt`, never a panic.
    #[test]
    fn corrupt_values_are_rejected() {
        let b = encode_row(Table::Account, &sample_account()).unwrap();
        for cut in [0, 1, b.len() / 2, b.len() - 1] {
            assert!(matches!(
                decode_row::<AccountRow>(Table::Account, &b[..cut]),
                Err(StoreError::Corrupt {
                    table: "account",
                    ..
                })
            ));
        }
        let mut trailing = b.clone();
        trailing.push(0);
        assert!(decode_row::<AccountRow>(Table::Account, &trailing).is_err());
        // Wrong length for a fixed array.
        let mut m = Vec::new();
        ciborium::into_writer(
            &ciborium::Value::Map(vec![(
                ciborium::Value::Text("account_id".into()),
                ciborium::Value::Bytes(vec![0; 31]),
            )]),
            &mut m,
        )
        .unwrap();
        assert!(decode_row::<IdentityRow>(Table::Identity, &m).is_err());
        // Missing required field.
        assert!(decode_row::<IdentityRow>(Table::Identity, &[0xa0]).is_err());
        // Wrong enum string.
        let mut row = ciborium::Value::serialized(&sample_account()).unwrap();
        if let ciborium::Value::Map(m) = &mut row {
            for (k, v) in m.iter_mut() {
                if k.as_text() == Some("kind") {
                    *v = ciborium::Value::Text("robot".into());
                }
            }
        }
        let mut b3 = Vec::new();
        ciborium::into_writer(&row, &mut b3).unwrap();
        assert!(decode_row::<AccountRow>(Table::Account, &b3).is_err());
        // Random garbage never panics.
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        for len in 0..300 {
            let g: Vec<u8> = (0..len)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    x as u8
                })
                .collect();
            let _ = decode_row::<InviteRow>(Table::Invite, &g);
            let _ = decode_row::<VersionRow>(Table::Version, &g);
        }
    }

    /// Review fix: session secrets are redacted in `Debug` and encode exactly like a
    /// `serde_bytes` `[u8; 32]` (CBOR byte string), so the on-disk format is unchanged.
    #[test]
    fn session_secrets_redacted_and_encoded_as_bytes() {
        let row = SessionRow {
            session_id: "s".into(),
            account_id: [1; 32],
            device_id: [2; 16],
            session_key: SecretKey32::new([0xAB; 32]),
            created_ms: 1,
            expires_ms: 2,
            email: None,
        };
        let dbg = format!("{row:?}");
        assert!(dbg.contains("session_key: <redacted>"), "{dbg}");
        assert!(!dbg.contains("171"), "{dbg}");
        let p = PendingSessionRow {
            account_id: [1; 32],
            device_id: [2; 16],
            client_nonce: [3; 32],
            server_nonce: [4; 32],
            kem_ciphertext: vec![5],
            shared_secret: [0xCD; 32].into(),
            created_ms: 1,
            email: None,
        };
        let dbg = format!("{p:?}");
        assert!(
            dbg.contains("shared_secret: <redacted>") && !dbg.contains("205"),
            "{dbg}"
        );

        #[derive(Serialize)]
        struct Plain(#[serde(with = "serde_bytes")] [u8; 32]);
        let mut a = Vec::new();
        ciborium::into_writer(&SecretKey32::new([7; 32]), &mut a).unwrap();
        let mut b = Vec::new();
        ciborium::into_writer(&Plain([7; 32]), &mut b).unwrap();
        assert_eq!(a, b);
        assert_eq!(&a[..2], &[0x58, 0x20]);
        let back: SessionRow =
            decode_row(Table::Session, &encode_row(Table::Session, &row).unwrap()).unwrap();
        assert_eq!(back, row);
        assert_eq!(back.session_key.expose(), &[0xAB; 32]);
        // Wrong length is rejected.
        let mut short = Vec::new();
        ciborium::into_writer(&serde_bytes::Bytes::new(&[1; 31]), &mut short).unwrap();
        assert!(ciborium::from_reader::<SecretKey32, _>(&short[..]).is_err());
    }
}
