//! API bodies: CBOR request bodies (E-14.1), the manifest grant (E-14.6), quota strings
//! (E-15.4) and every JSON request/response type (E-15, E-16.3 `api`).

use std::collections::BTreeMap;

use fsync_crypto::ctx;
use fsync_crypto::sig::{SigPublicKey, Signature};
use serde::{Deserialize, Serialize};

use crate::codec::{
    Bytes, Decode, DecodeError, Decoder, Encode, Encoder, MapDecoder, Result as DResult,
    encode_map_sorted, ensure, from_slice,
};
use crate::error::ErrorCode;
use crate::ids::{
    AccountId, ChunkId, DeviceId, EdgesHash, EntryHash, Hash32, Head, InviteId, KeyId, ManifestId,
    SpaceId,
};
use crate::json::{B64, Date, Time, b64_decode};
use crate::keyring::KeyringEntry;
pub use crate::keyring::Role;
use crate::log::Batch;

// ================================================================ CBOR bodies (E-14.1)

/// `POST /v1/spaces` body: `[genesis, epoch0]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SpaceCreate {
    /// Genesis entry.
    pub genesis: KeyringEntry,
    /// Epoch 0 entry.
    pub epoch0: KeyringEntry,
}

impl Encode for SpaceCreate {
    fn encode(&self, e: &mut Encoder) {
        e.array(2);
        self.genesis.encode(e);
        self.epoch0.encode(e);
    }
}

impl Decode for SpaceCreate {
    fn decode(d: &mut Decoder<'_>) -> DResult<Self> {
        d.array_of(2)?;
        Ok(SpaceCreate {
            genesis: d.decode()?,
            epoch0: d.decode()?,
        })
    }
}

impl SpaceCreate {
    /// The canonical bytes of the two entries (validated as `KeyringEntry`).
    pub fn split_raw(bytes: &[u8]) -> DResult<(&[u8], &[u8])> {
        let mut d = Decoder::new(bytes);
        d.array_of(2)?;
        let g = d.raw()?;
        let e = d.raw()?;
        d.finish()?;
        from_slice::<KeyringEntry>(g)?;
        from_slice::<KeyringEntry>(e)?;
        Ok((g, e))
    }
}

/// `POST /v1/keyring` / `KEYRING_APPEND` body (E-14.1). Unknown keys are ignored (E-2.5).
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct KeyringAppend {
    /// `space_id => head` it must still have.
    pub expect: BTreeMap<SpaceId, Head>,
    /// Batches committed with the entries.
    pub batches: Vec<Batch>,
    /// At least one entry.
    pub entries: Vec<KeyringEntry>,
    /// Lease held by the caller.
    pub lease_id: Option<String>,
}

impl KeyringAppend {
    /// Map keys in canonical order.
    pub const KEYS: &'static [&'static str] = &["expect", "batches", "entries", "lease_id"];
}

fn encode_expect(e: &mut Encoder, expect: &BTreeMap<SpaceId, Head>) {
    encode_map_sorted(e, expect.iter().map(|(k, v)| (k.to_cbor(), v.to_cbor())));
}

fn decode_expect(d: &mut Decoder<'_>) -> DResult<BTreeMap<SpaceId, Head>> {
    let mut out = BTreeMap::new();
    let mut it = d.map_entries()?;
    while let Some(r) = it.next_typed::<SpaceId, Head>() {
        let (k, v) = r?;
        out.insert(k, v);
    }
    Ok(out)
}

impl Encode for KeyringAppend {
    fn encode(&self, e: &mut Encoder) {
        let n = 1
            + usize::from(!self.expect.is_empty())
            + usize::from(!self.batches.is_empty())
            + usize::from(self.lease_id.is_some());
        e.map(n);
        if !self.expect.is_empty() {
            e.text("expect");
            encode_expect(e, &self.expect);
        }
        if !self.batches.is_empty() {
            e.text("batches");
            self.batches.encode(e);
        }
        e.text("entries");
        self.entries.encode(e);
        if let Some(l) = &self.lease_id {
            e.text("lease_id");
            e.text(l);
        }
    }
}

impl Decode for KeyringAppend {
    fn decode(d: &mut Decoder<'_>) -> DResult<Self> {
        let mut m = MapDecoder::lenient(d)?;
        let expect = m.opt_with("expect", decode_expect)?.unwrap_or_default();
        let batches = m.opt::<Vec<Batch>>("batches")?.unwrap_or_default();
        let entries: Vec<KeyringEntry> = m.req("entries")?;
        let lease_id = m.opt("lease_id")?;
        m.finish()?;
        ensure(
            !entries.is_empty(),
            "KeyringAppend needs at least one entry",
        )?;
        Ok(KeyringAppend {
            expect,
            batches,
            entries,
            lease_id,
        })
    }
}

/// A `KeyringAppend` whose entries and batches are kept as their canonical bytes
/// (server.md P-1), each validated as its type.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct KeyringAppendRaw<'a> {
    /// `space_id => head`.
    pub expect: BTreeMap<SpaceId, Head>,
    /// Canonical batch bytes, in request order.
    pub batches: Vec<&'a [u8]>,
    /// Canonical entry bytes, in request order.
    pub entries: Vec<&'a [u8]>,
    /// Lease.
    pub lease_id: Option<String>,
}

impl KeyringAppend {
    /// Decodes keeping the raw bytes of each entry and batch.
    pub fn decode_raw(bytes: &[u8]) -> DResult<KeyringAppendRaw<'_>> {
        fn raws<'a, T: Decode>(d: &mut Decoder<'a>) -> DResult<Vec<&'a [u8]>> {
            let n = d.array()?;
            let mut v = Vec::with_capacity(n.min(256));
            for _ in 0..n {
                let r = d.raw()?;
                from_slice::<T>(r)?;
                v.push(r);
            }
            Ok(v)
        }
        let mut d = Decoder::new(bytes);
        let mut m = MapDecoder::lenient(&mut d)?;
        let expect = m.opt_with("expect", decode_expect)?.unwrap_or_default();
        let batches = m.opt_with("batches", raws::<Batch>)?.unwrap_or_default();
        let entries = m.req_with("entries", raws::<KeyringEntry>)?;
        let lease_id = m.opt("lease_id")?;
        m.finish()?;
        d.finish()?;
        ensure(
            !entries.is_empty(),
            "KeyringAppend needs at least one entry",
        )?;
        Ok(KeyringAppendRaw {
            expect,
            batches,
            entries,
            lease_id,
        })
    }
}

/// `PUT …/chunks` sequence item: `[chunk_id, locality, ciphertext]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChunkUpload {
    /// Chunk ID.
    pub chunk_id: ChunkId,
    /// Node tag of the object the chunk belongs to.
    pub locality: Hash32,
    /// Ciphertext.
    pub ciphertext: Bytes,
}

impl ChunkUpload {
    /// Append a borrowed container directly to a sequence without cloning it.
    pub fn encode_borrowed(e: &mut Encoder, id: ChunkId, locality: Hash32, ciphertext: &[u8]) {
        e.array(3);
        id.encode(e);
        locality.encode(e);
        e.bytes(ciphertext);
    }
}

impl Encode for ChunkUpload {
    fn encode(&self, e: &mut Encoder) {
        Self::encode_borrowed(e, self.chunk_id, self.locality, &self.ciphertext.0);
    }
}

impl Decode for ChunkUpload {
    fn decode(d: &mut Decoder<'_>) -> DResult<Self> {
        d.array_of(3)?;
        Ok(ChunkUpload {
            chunk_id: d.decode()?,
            locality: d.decode()?,
            ciphertext: d.decode()?,
        })
    }
}

/// `POST …/chunks/read` sequence item: `[chunk_id, ciphertext]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ChunkRead {
    /// Chunk ID.
    pub chunk_id: ChunkId,
    /// Ciphertext (or the requested segment range).
    pub ciphertext: Bytes,
}

impl Encode for ChunkRead {
    fn encode(&self, e: &mut Encoder) {
        e.array(2);
        self.chunk_id.encode(e);
        self.ciphertext.encode(e);
    }
}

impl Decode for ChunkRead {
    fn decode(d: &mut Decoder<'_>) -> DResult<Self> {
        d.array_of(2)?;
        Ok(ChunkRead {
            chunk_id: d.decode()?,
            ciphertext: d.decode()?,
        })
    }
}

/// Encodes the head of a `ChunkRead` item whose ciphertext of `len` bytes the caller
/// streams right after it: `[chunk_id, bstr head]`.
pub fn chunk_read_prefix(chunk_id: &ChunkId, len: u64) -> Vec<u8> {
    let mut e = Encoder::new();
    e.array(2);
    chunk_id.encode(&mut e);
    e.bytes_head(len);
    e.into_vec()
}

// ================================================================ quota (E-15.4)

/// `^(0|[1-9][0-9]*)(B|KiB|MiB|GiB|TiB)$`, value `n * 1024^k`, must fit in `u64`.
pub fn parse_quota(s: &str) -> Option<u64> {
    let digits_end = s.bytes().take_while(u8::is_ascii_digit).count();
    let (num, unit) = s.split_at(digits_end);
    if num.is_empty() || (num.len() > 1 && num.starts_with('0')) {
        return None;
    }
    let k = match unit {
        "B" => 0,
        "KiB" => 1,
        "MiB" => 2,
        "GiB" => 3,
        "TiB" => 4,
        _ => return None,
    };
    let n: u64 = num.parse().ok()?;
    n.checked_mul(1u64.checked_shl(10 * k)?)
}

// ================================================================ manifest grant (E-14.6)

/// `Metering` (API Conventions).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum Metering {
    /// Counts toward the account quota.
    #[default]
    Account,
    /// Unmetered.
    None,
}

impl Metering {
    /// Wire string.
    pub fn as_str(self) -> &'static str {
        match self {
            Metering::Account => "account",
            Metering::None => "none",
        }
    }
}

/// The signed bytes of a manifest grant (E-14.6).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GrantSigned {
    /// Manifest `quota` parsed; null if absent.
    pub quota: Option<u64>,
    /// `MeteringKey.key_id`.
    pub key_id: String,
    /// `Grant.expires`, byte for byte.
    pub expires: String,
    /// `Grant.trusted`, false if absent.
    pub trusted: bool,
    /// Manifest `metering`, `account` if absent.
    pub metering: Metering,
    /// Manifest `namespace`.
    pub namespace: String,
}

impl GrantSigned {
    /// Signing context.
    pub const SIG_CTX: &'static str = ctx::MANIFEST_GRANT_SIG;

    /// Map keys in canonical order.
    pub const KEYS: &'static [&'static str] = &[
        "quota",
        "key_id",
        "expires",
        "trusted",
        "metering",
        "namespace",
    ];

    /// From a manifest with a grant. `None` without a grant or with an unparsable quota.
    pub fn from_manifest(m: &AppManifest) -> Option<GrantSigned> {
        let g = m.grant.as_ref()?;
        let quota = match &m.quota {
            None => None,
            Some(q) => Some(parse_quota(q)?),
        };
        Some(GrantSigned {
            quota,
            key_id: g.key_id.clone(),
            expires: g.expires.clone(),
            trusted: g.trusted.unwrap_or(false),
            metering: m.metering.unwrap_or_default(),
            namespace: m.namespace.clone(),
        })
    }
}

impl Encode for GrantSigned {
    fn encode(&self, e: &mut Encoder) {
        e.map(6);
        e.text("quota");
        self.quota.encode(e);
        e.text("key_id");
        e.text(&self.key_id);
        e.text("expires");
        e.text(&self.expires);
        e.text("trusted");
        e.bool(self.trusted);
        e.text("metering");
        e.text(self.metering.as_str());
        e.text("namespace");
        e.text(&self.namespace);
    }
}

impl Decode for GrantSigned {
    fn decode(d: &mut Decoder<'_>) -> DResult<Self> {
        let mut m = MapDecoder::strict(d)?;
        let quota = m.req("quota")?;
        let key_id = m.req("key_id")?;
        let expires = m.req("expires")?;
        let trusted = m.req("trusted")?;
        let metering = match m.req::<String>("metering")?.as_str() {
            "account" => Metering::Account,
            "none" => Metering::None,
            _ => return Err(DecodeError::Invalid("unknown metering")),
        };
        let namespace = m.req("namespace")?;
        m.finish()?;
        Ok(GrantSigned {
            quota,
            key_id,
            expires,
            trusted,
            metering,
            namespace,
        })
    }
}

/// Why a grant is not valid.
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum GrantError {
    /// No grant, unparsable quota or `expires`.
    #[error("malformed grant")]
    Malformed,
    /// `key_id` or suite does not match the metering key.
    #[error("grant names another metering key")]
    WrongKey,
    /// Signature invalid.
    #[error("bad grant signature")]
    BadSignature,
    /// `now >= expires + 1 day`.
    #[error("grant expired")]
    Expired,
}

/// Verifies a manifest's grant against a metering key (E-14.6): `key_id` and suite match,
/// signature over `ctx || cbor(GrantSigned)`, and `now < expires + 1 day`.
pub fn verify_grant(
    m: &AppManifest,
    key: &MeteringKey,
    pk: &SigPublicKey,
    now: Time,
) -> Result<(), GrantError> {
    let g = m.grant.as_ref().ok_or(GrantError::Malformed)?;
    let signed = GrantSigned::from_manifest(m).ok_or(GrantError::Malformed)?;
    if g.key_id != key.key_id || pk.as_bytes().first() != Some(&key.suite) {
        return Err(GrantError::WrongKey);
    }
    let date = Date::parse(&g.expires).ok_or(GrantError::Malformed)?;
    let sig = Signature::from_bytes(&g.sig.0).map_err(|_| GrantError::BadSignature)?;
    if sig.as_bytes().first() != Some(&key.suite) {
        return Err(GrantError::WrongKey);
    }
    pk.verify(GrantSigned::SIG_CTX, &[&signed.to_cbor()], &sig)
        .map_err(|_| GrantError::BadSignature)?;
    if now >= date.valid_until() {
        return Err(GrantError::Expired);
    }
    Ok(())
}

// ================================================================ JSON types (E-15)

/// `Page<T>`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Page<T> {
    /// Items.
    pub items: Vec<T>,
    /// Cursor for `after`, present when more remain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
}

/// `Suite` of the discovery document.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SuiteInfo {
    /// Suite number.
    pub id: u8,
    /// Suite name.
    pub name: String,
}

/// Discovery `limits`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    /// Largest batch.
    pub max_batch_bytes: u64,
    /// Largest chunk ciphertext.
    pub max_chunk_bytes: u64,
    /// Largest manifest.
    pub max_manifest_bytes: u64,
    /// Most chunk IDs per edge slice.
    pub edge_slice: u64,
    /// Optional number of complete manifests per grouped registration.
    /// Absence selects the original single-manifest endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edge_batch: Option<u16>,
    /// Optional bound on the entire CBOR body of a conditional small commit.
    /// Absence selects the staged upload and ordinary log append.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_bytes: Option<u32>,
    /// Optional number of independently authorized whole chunks per read.
    /// Older peers omit this limit and continue to use single-manifest reads.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_batch: Option<u16>,
    /// Opt-in disclosed graph feature level. Omitted unless indexing is enabled.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_refs: Option<u16>,
    /// Whether the same version also permits current-read grants.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_ref_grants: Option<u16>,
    /// Maximum number of independently signed new rows per import request.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_ref_batch: Option<u16>,
    /// Version of the optional page-local policy and certificate references.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_ref_pages: Option<u16>,
    /// Fixed at 2 for readers that require complete key delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_ref_additions: Option<u16>,
    /// Highest follow wrapper supported for links still awaiting key delivery.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_ref_preparing: Option<u16>,
    /// Version of the optional, collection-scoped comparison endpoint.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_ref_query: Option<u16>,
    /// Smallest pack (informative).
    pub min_pack_bytes: u64,
}

/// A metering key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeteringKey {
    /// Key ID.
    pub key_id: String,
    /// Suite.
    pub suite: u8,
    /// Composite signature public key.
    pub public_key: B64,
}

/// Creation defaults. Older installations advertise no policy and only
/// support E2EE creation. A policy never changes an existing signed profile.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct SpacePolicy {
    /// Profile offered for a new home after a user signs in.
    pub home: crate::Confidentiality,
    /// Allow new encrypted roots.
    pub allow_e2ee: bool,
    /// Allow new server-readable roots.
    pub allow_plaintext: bool,
    /// Provision a separate account key for plaintext access after sign-in.
    pub plaintext_login: bool,
}

impl Default for SpacePolicy {
    fn default() -> Self {
        Self {
            home: crate::Confidentiality::E2ee,
            allow_e2ee: true,
            allow_plaintext: false,
            plaintext_login: false,
        }
    }
}

impl SpacePolicy {
    /// Whether this operator permits creating a root in the requested profile.
    pub fn allows(self, profile: crate::Confidentiality) -> bool {
        match profile {
            crate::Confidentiality::E2ee => self.allow_e2ee,
            crate::Confidentiality::Plaintext => self.allow_plaintext,
        }
    }

    /// Reject incompatible defaults before opening storage.
    pub fn valid(self) -> bool {
        self.allows(self.home) && (!self.plaintext_login || self.allow_plaintext)
    }
}

/// Storage options visible to the verified OIDC subject before device
/// enrollment. No space IDs, names, device details or credentials.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignInOptions {
    /// Settings for new roots.
    pub policy: SpacePolicy,
    /// This identity has already created an account.
    pub registered: bool,
    /// An assigned home, or the requirement for normal approval when a
    /// pre-extension account has roots with no recorded binding.
    pub existing_home: Option<crate::Confidentiality>,
}

/// A home is an owned, unmounted root of one application namespace.
/// Clients verify the root and its profile from the signed keyring.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HomeRoot {
    /// Stable root identity.
    pub space_id: SpaceId,
    /// Advisory until verified against the signed genesis.
    pub confidentiality: crate::Confidentiality,
}

/// Per-account, per-namespace home selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HomeSettings {
    /// Policy for new roots.
    pub policy: SpacePolicy,
    /// Stable binding if this account has already chosen a home.
    pub home: Option<HomeRoot>,
    /// Unbound pre-upgrade roots may require normal encrypted enrollment.
    /// They must be resolved before automatically creating a home.
    pub existing: bool,
}

/// `GET /.well-known/fsync.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceDocument {
    /// Protocol major versions.
    pub versions: Vec<String>,
    /// Base URL.
    pub api: String,
    /// The public creation policy. Never selects a decoder or overrides a
    /// user's local choice. A missing policy is the legacy encrypted profile.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub spaces: Option<SpacePolicy>,
    /// Realtime URL.
    pub realtime: String,
    /// `single-node` / `small` / `hosted` (informative).
    pub profile: String,
    /// Accepted OIDC issuers.
    pub issuers: Vec<String>,
    /// Accepted suites.
    pub suites: Vec<SuiteInfo>,
    /// Regions.
    pub regions: Vec<String>,
    /// Limits.
    pub limits: Limits,
    /// Metering keys.
    pub metering_keys: Vec<MeteringKey>,
}

/// `POST /v1/sessions` request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCreateRequest {
    /// Omitted by machine accounts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id_token: Option<String>,
    /// Account.
    pub account_id: AccountId,
    /// Device.
    pub device_id: DeviceId,
    /// 32 random bytes.
    pub client_nonce: B64,
}

/// `POST /v1/sessions` response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionCreateResponse {
    /// Session ID.
    pub session_id: String,
    /// 32 random bytes.
    pub server_nonce: B64,
    /// KEM ciphertext to the device's DKem.
    pub kem_ciphertext: B64,
}

/// `POST /v1/sessions/{id}/prove` request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionProveRequest {
    /// Session proof signature (crypto.md C-17.1).
    pub sig: B64,
}

/// `POST /v1/sessions/{id}/prove` response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionProveResponse {
    /// Token.
    pub session_token: String,
    /// Expiry.
    pub expires_at: Time,
}

/// The only value of `AccountCreateRequest::Machine::kind`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum MachineTag {
    /// `"machine"`.
    #[serde(rename = "machine")]
    Machine,
}

/// `POST /v1/accounts` request (E-15.5). Serialized untagged. Deserialization is
/// discriminated by the `kind` member: an object with `kind` is the machine form and its
/// `kind` MUST be `"machine"`; otherwise it is the person form (`id_token` and
/// `master_blob` required).
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum AccountCreateRequest {
    /// `{kind: "machine", entry}` (server.md SI-9).
    Machine {
        /// Always `machine`.
        kind: MachineTag,
        /// ChainEntry 0.
        entry: B64,
    },
    /// `{id_token, entry, master_blob}`.
    Person {
        /// ID token.
        id_token: String,
        /// ChainEntry 0.
        entry: B64,
        /// Master blob (E-5.4).
        master_blob: B64,
    },
}

impl<'de> Deserialize<'de> for AccountCreateRequest {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        // `Some(None)` is a present `kind: null`, which is the machine form with a wrong kind.
        fn present<'de, D: serde::Deserializer<'de>>(
            d: D,
        ) -> Result<Option<Option<String>>, D::Error> {
            Option::<String>::deserialize(d).map(Some)
        }
        #[derive(Deserialize)]
        struct Raw {
            #[serde(default, deserialize_with = "present")]
            kind: Option<Option<String>>,
            #[serde(default)]
            id_token: Option<String>,
            entry: B64,
            #[serde(default)]
            master_blob: Option<B64>,
        }
        let r = Raw::deserialize(d)?;
        match r.kind {
            Some(Some(k)) if k == "machine" => Ok(AccountCreateRequest::Machine {
                kind: MachineTag::Machine,
                entry: r.entry,
            }),
            Some(_) => Err(D::Error::custom("account kind must be \"machine\"")),
            None => Ok(AccountCreateRequest::Person {
                id_token: r
                    .id_token
                    .ok_or_else(|| D::Error::missing_field("id_token"))?,
                entry: r.entry,
                master_blob: r
                    .master_blob
                    .ok_or_else(|| D::Error::missing_field("master_blob"))?,
            }),
        }
    }
}

/// `POST /v1/accounts` response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountCreateResponse {
    /// The account.
    pub account_id: AccountId,
}

/// Receipt from `POST /v1/me/plaintext`. The client verifies the grant,
/// signer and public key against the ordinary signed account chain.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlaintextAccess {
    /// Logged-in account.
    pub account_id: AccountId,
    /// Only this session's device receives a grant.
    pub device_id: DeviceId,
    /// Dedicated, non-primary account key.
    pub key_id: KeyId,
    /// Sessionless signer for future grants.
    pub issuer: DeviceId,
}

/// Account kind (E-15.5).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum AccountKind {
    /// A person.
    #[default]
    Person,
    /// A machine account.
    Machine,
}

/// Pending reset.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResetInfo {
    /// Requested.
    pub requested_at: Time,
    /// Takes effect.
    pub effective_at: Time,
}

/// `GET /v1/me`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Me {
    /// Account.
    pub account_id: AccountId,
    /// OIDC issuer.
    pub issuer: String,
    /// OIDC subject.
    pub subject: String,
    /// Email.
    pub email: String,
    /// Plan.
    pub plan: String,
    /// Created.
    pub created_at: Time,
    /// Pending reset.
    pub reset: Option<ResetInfo>,
    /// Account kind (server.md SI-22); person when absent.
    #[serde(default)]
    pub kind: AccountKind,
    /// Owner of a machine account; null for persons.
    #[serde(default)]
    pub owner: Option<AccountId>,
}

/// `POST /v1/accounts/{id}/chain` response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChainAppendResponse {
    /// Index.
    pub n: u32,
    /// `chain_entry_hash`.
    pub hash: EntryHash,
}

/// `requested_key` / manifest `key`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum KeyChoice {
    /// A key of its own.
    Own,
    /// The primary key.
    Primary,
}

/// `POST /v1/enrollments` request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollmentCreateRequest {
    /// ID token.
    pub id_token: String,
    /// Derived device ID.
    pub device_id: DeviceId,
    /// DKem public key.
    pub dkem_public: B64,
    /// DSig public key.
    pub dsig_public: B64,
    /// OAuth client ID.
    pub client_id: String,
    /// Namespace.
    pub namespace: String,
    /// Requested key.
    pub requested_key: KeyChoice,
    /// Label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_label: Option<String>,
}

/// `POST /v1/enrollments` response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollmentCreateResponse {
    /// ID.
    pub enrollment_id: String,
    /// Code to show.
    pub code: String,
    /// Expiry.
    pub expires_at: Time,
    /// The account (server.md SI-47); always serialized by the server.
    #[serde(default)]
    pub account_id: Option<AccountId>,
}

/// Enrollment status.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EnrollmentStatus {
    /// Waiting.
    Pending,
    /// Approved by an `enroll-device` entry.
    Approved,
    /// Declined.
    Declined,
}

/// An enrollment request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Enrollment {
    /// ID.
    pub enrollment_id: String,
    /// Device.
    pub device_id: DeviceId,
    /// DKem public key.
    pub dkem_public: B64,
    /// DSig public key.
    pub dsig_public: B64,
    /// OAuth client ID.
    pub client_id: String,
    /// Namespace.
    pub namespace: String,
    /// Requested key.
    pub requested_key: KeyChoice,
    /// Label.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device_label: Option<String>,
    /// Code.
    pub code: String,
    /// Status.
    pub status: EnrollmentStatus,
    /// Created.
    pub created_at: Time,
    /// Expiry.
    pub expires_at: Time,
    /// The account (server.md SI-47); always serialized by the server.
    #[serde(default)]
    pub account_id: Option<AccountId>,
}

/// `{id_token}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct IdTokenRequest {
    /// ID token.
    pub id_token: String,
}

/// `POST /v1/recovery/master-blob` response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MasterBlob {
    /// The blob (E-5.4).
    pub blob: B64,
    /// Last replaced.
    pub updated_at: Time,
    /// The account (server.md SI-47); always serialized by the server.
    #[serde(default)]
    pub account_id: Option<AccountId>,
}

/// `PUT /v1/me/master-blob` request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MasterBlobPut {
    /// The blob.
    pub blob: B64,
}

/// `POST /v1/me/reset` response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResetResponse {
    /// Requested.
    pub requested_at: Time,
    /// Takes effect.
    pub effective_at: Time,
}

/// `VersionRule.keep`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Keep {
    /// Every version.
    All,
    /// One per day.
    Daily,
    /// One per month.
    Monthly,
}

/// A retention rule.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionRule {
    /// What to keep.
    pub keep: Keep,
    /// For how long; null = without limit.
    pub for_days: Option<u32>,
}

/// The keyword `"none"`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum NoneKeyword {
    /// `"none"`.
    #[serde(rename = "none")]
    None,
}

/// `Retention.versions`: `"none" | VersionRule[]`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum RetentionVersions {
    /// `"none"`.
    None(NoneKeyword),
    /// Rules.
    Rules(Vec<VersionRule>),
}

/// Retention policy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Retention {
    /// Version rules.
    pub versions: RetentionVersions,
    /// Days in trash.
    pub trash_days: u32,
}

impl Default for Retention {
    /// The protocol default: all for 30 days, daily for 365, monthly forever; trash 30.
    fn default() -> Self {
        Retention {
            versions: RetentionVersions::Rules(vec![
                VersionRule {
                    keep: Keep::All,
                    for_days: Some(30),
                },
                VersionRule {
                    keep: Keep::Daily,
                    for_days: Some(365),
                },
                VersionRule {
                    keep: Keep::Monthly,
                    for_days: None,
                },
            ]),
            trash_days: 30,
        }
    }
}

/// API `Grant` in a manifest.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestGrant {
    /// Metering key ID.
    pub key_id: String,
    /// `YYYY-MM-DD`, signed byte for byte.
    pub expires: String,
    /// Trusted status.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trusted: Option<bool>,
    /// Signature (E-14.6).
    pub sig: B64,
}

/// API `Manifest` (an application's manifest).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppManifest {
    /// Namespace.
    pub namespace: String,
    /// Display name.
    pub name: String,
    /// Description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Logo URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub logo: Option<String>,
    /// Homepage.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub homepage: Option<String>,
    /// OAuth client IDs.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_ids: Option<Vec<String>>,
    /// Requested key.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<KeyChoice>,
    /// Retention.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retention: Option<Retention>,
    /// Quota string (E-15.4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota: Option<String>,
    /// Metering.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metering: Option<Metering>,
    /// Grant.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub grant: Option<ManifestGrant>,
}

/// `GET /v1/namespaces/{namespace}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamespaceInfo {
    /// Manifest as last fetched; null when it could not be fetched.
    pub manifest: Option<AppManifest>,
    /// Fetched from the namespace's domain and names this namespace.
    pub verified: bool,
    /// Carries a valid grant of trusted status.
    pub trusted: bool,
    /// Effective metering.
    pub metering: Metering,
    /// Effective retention.
    pub retention: Retention,
    /// Fetch time.
    pub fetched_at: Option<Time>,
}

/// `Usage.account`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountUsage {
    /// Used.
    pub used: u64,
    /// Reserved.
    pub reserved: u64,
    /// Quota.
    pub quota: u64,
    /// Plan.
    pub plan: String,
}

/// One namespace row.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NamespaceUsage {
    /// Namespace.
    pub namespace: String,
    /// Used.
    pub used: u64,
    /// Cap; null = none.
    pub quota: Option<u64>,
    /// Metering.
    pub metering: Metering,
}

/// `GET /v1/me/usage`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Usage {
    /// Account totals.
    pub account: AccountUsage,
    /// Per namespace.
    pub namespaces: Vec<NamespaceUsage>,
}

/// One writer of a space.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct WriterUsage {
    /// Writer.
    pub account_id: AccountId,
    /// Bytes written.
    pub bytes: u64,
    /// Limit; null = none.
    pub limit: Option<u64>,
}

/// `GET /v1/spaces/{id}/usage`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpaceUsage {
    /// Writers.
    pub writers: Vec<WriterUsage>,
}

/// `POST /v1/spaces` response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpaceCreateResponse {
    /// The derived space ID.
    pub space_id: SpaceId,
}

/// `SpaceSummary`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpaceSummary {
    /// A native encrypted pool is waiting for a verified live-file inventory
    /// at this sequence. Omitted on legacy and managed spaces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inventory_at: Option<u64>,
    /// Space.
    pub space_id: SpaceId,
    /// Namespace.
    pub namespace: String,
    /// Owner account.
    pub owner: AccountId,
    /// Parent space.
    pub parent: Option<SpaceId>,
    /// Caller's role.
    pub role: Role,
    /// Caller holds the checkpoint role.
    pub checkpointer: bool,
    /// Newest log position.
    pub seq: u64,
    /// Head at `seq`.
    pub head: Head,
    /// Newest keyring index (E-6.1).
    pub keyring_n: u32,
    /// Its hash.
    pub keyring_hash: EntryHash,
    /// Oldest retained batch.
    pub oldest_seq: u64,
    /// Region.
    pub region: String,
}

/// A page from `GET /v1/spaces`. Background sync can request a partial
/// page so an unavailable space does not look like lost membership.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpacePage {
    /// Readable spaces and the cursor across both groups.
    #[serde(flatten)]
    pub page: Page<SpaceSummary>,
    /// Optional refresh hint for account key maintenance. Only a verified
    /// account chain authorizes changes.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_chain_len: Option<u32>,
    /// Authorized spaces whose log position is unavailable. Returned
    /// only for `partial=true`. Each entry counts toward the page limit.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub unavailable: Vec<SpaceId>,
}

/// A space in `KeyringAppendResponse`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyringPosition {
    /// Space.
    pub space_id: SpaceId,
    /// Newest index.
    pub keyring_n: u32,
    /// Its hash.
    pub keyring_hash: EntryHash,
}

/// A batch in `KeyringAppendResponse`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchPosition {
    /// Space.
    pub space_id: SpaceId,
    /// Position.
    pub seq: u64,
    /// Head.
    pub head: Head,
}

/// `POST /v1/keyring` response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct KeyringAppendResponse {
    /// Spaces that received entries.
    pub spaces: Vec<KeyringPosition>,
    /// Batches committed.
    pub batches: Vec<BatchPosition>,
}

/// `POST /v1/spaces/{id}/log` response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct LogAppendResponse {
    /// Position.
    pub seq: u64,
    /// Head.
    pub head: Head,
}

/// `POST /v1/spaces/{id}/lease` response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Lease {
    /// Lease ID.
    pub lease_id: String,
    /// Expiry.
    pub expires_at: Time,
}

/// An objection to a checkpoint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectionInfo {
    /// Log position of the objection op.
    pub seq: u64,
    /// Objecting account.
    pub account_id: AccountId,
}

/// A retained checkpoint.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointInfo {
    /// Index of the checkpoint entry.
    pub keyring_n: u32,
    /// Position.
    pub seq: u64,
    /// Head.
    pub head: Head,
    /// Root manifest.
    pub manifest_id: ManifestId,
    /// State hash.
    pub state_hash: Hash32,
    /// When the entry was committed.
    pub signed_at: Time,
    /// Objections.
    pub objections: Vec<ObjectionInfo>,
}

/// `GET /v1/spaces/{id}/checkpoints`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Checkpoints {
    /// Checkpoints.
    pub checkpoints: Vec<CheckpointInfo>,
    /// Oldest retained batch.
    pub oldest_seq: u64,
}

/// Invitation status.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum InviteStatus {
    /// Sent, not accepted.
    Pending,
    /// Waiting for an admin device.
    Accepted,
    /// Member entry committed.
    Completed,
    /// Cancelled.
    Cancelled,
    /// Expired.
    Expired,
}

/// `GET /v1/invites/{id}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InvitePublic {
    /// Invitation.
    pub invite_id: InviteId,
    /// Namespace.
    pub namespace: String,
    /// From the verified manifest.
    pub namespace_name: Option<String>,
    /// Inviter.
    pub inviter_email: String,
    /// Role.
    pub role: Role,
    /// Expiry.
    pub expires_at: Time,
    /// Status.
    pub status: InviteStatus,
}

/// `POST …/invites/{id}/send` request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct InviteSendRequest {
    /// Language of the email.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locale: Option<String>,
}

/// An acceptance as shown to admins.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AcceptanceInfo {
    /// Accepting account.
    pub account_id: AccountId,
    /// Account key.
    pub account_key_id: KeyId,
    /// Accepted.
    pub accepted_at: Time,
    /// Account created.
    pub account_created_at: Time,
    /// Last reset.
    pub account_reset_at: Option<Time>,
    /// The signed `Acceptance`.
    pub raw: B64,
}

/// `GET /v1/spaces/{id}/invites` item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct InviteAdmin {
    /// Invitation.
    pub invite_id: InviteId,
    /// Address.
    pub email: String,
    /// Role.
    pub role: Role,
    /// With history.
    pub with_history: bool,
    /// Expiry.
    pub expires_at: Time,
    /// Status.
    pub status: InviteStatus,
    /// The acceptance, when accepted.
    pub acceptance: Option<AcceptanceInfo>,
}

/// `GET /v1/me/invites` item.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct MyInvite {
    /// Invitation.
    pub invite_id: InviteId,
    /// Namespace.
    pub namespace: String,
    /// From the verified manifest.
    pub namespace_name: Option<String>,
    /// Inviter.
    pub inviter_email: String,
    /// Role.
    pub role: Role,
    /// Expiry.
    pub expires_at: Time,
    /// Status.
    pub status: InviteStatus,
    /// Space.
    pub space_id: SpaceId,
    /// The space's profile, so the invitee can choose an account key. Absent from older
    /// servers. A hint only: the admin device checks the key against the signed genesis.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub confidentiality: Option<crate::Confidentiality>,
}

/// `POST …/reservations` request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReservationRequest {
    /// Bytes to reserve.
    pub bytes: u64,
}

/// `POST …/reservations` response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Reservation {
    /// ID.
    pub reservation_id: String,
    /// Bytes.
    pub bytes: u64,
    /// Expiry.
    pub expires_at: Time,
}

/// Most chunk IDs in one `HaveRequest`.
pub const MAX_HAVE: usize = 5000;

/// `POST …/chunks/have` request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HaveRequest {
    /// At most 5,000.
    pub chunk_ids: Vec<ChunkId>,
}

/// `POST …/chunks/have` response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct HaveResponse {
    /// Already held.
    pub have: Vec<ChunkId>,
}

/// Upper bound on a small commit, including the signed batch, manifest
/// ciphertexts, data and CBOR framing. Larger writes use the streaming API.
pub const COMMIT_BYTES: u32 = 256 * 1024;
/// Limit the number of storage operations independently of total bytes.
pub const COMMIT_OBJECTS: usize = 48;

/// One manifest followed by the distinct objects in its complete edge list,
/// in first occurrence order. Inline files need only the manifest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitFile {
    /// Stored manifest bytes.
    pub manifest: Bytes,
    /// Stored parts, in edge order.
    pub parts: Vec<Bytes>,
}

/// POST /v1/spaces/{id}/commit. The server computes IDs and edge hashes
/// from the supplied bytes and checks them against the signed operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommitRequest {
    /// Exact canonical batch, including its signature and seen position.
    pub batch: Bytes,
    /// New files only. An event or counter can use an empty list.
    pub files: Vec<CommitFile>,
}

impl Encode for CommitRequest {
    fn encode(&self, e: &mut Encoder) {
        e.array(2);
        self.batch.encode(e);
        e.array(self.files.len());
        for file in &self.files {
            e.array(2);
            file.manifest.encode(e);
            file.parts.encode(e);
        }
    }
}

impl Decode for CommitRequest {
    fn decode(d: &mut Decoder<'_>) -> DResult<Self> {
        d.array_of(2)?;
        let batch = d.decode()?;
        let count = d.array()?;
        ensure(count <= usize::from(EDGE_BATCH), "too many commit files")?;
        let mut left = COMMIT_OBJECTS - count;
        let mut files = Vec::with_capacity(count);
        for _ in 0..count {
            d.array_of(2)?;
            let manifest = d.decode()?;
            let n = d.array()?;
            ensure(n <= left, "too many commit objects")?;
            left -= n;
            let mut parts = Vec::with_capacity(n);
            for _ in 0..n {
                parts.push(d.decode()?);
            }
            files.push(CommitFile { manifest, parts });
        }
        Ok(Self { batch, files })
    }
}

/// One committed log record and a fresh account total for the caller.
/// The client verifies the record as it would a log pull before retiring
/// any pending write. A replay may refer to an already compacted record.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CommitResponse {
    /// Position in the log.
    pub seq: u64,
    /// Log head at this position.
    pub head: Head,
    /// Exact batch at this position, if it is still in the log.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub record: Option<B64>,
    /// Like the space summary, request a protected file listing only for
    /// this verified position. Managed and plaintext stores omit this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub inventory_at: Option<u64>,
    /// Never disclose the space owner's totals to another writer.
    pub account: AccountUsage,
}

/// The chunk that stopped an upload stream.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadFailure {
    /// Chunk.
    pub chunk_id: ChunkId,
    /// Error code.
    pub code: ErrorCode,
}

/// `PUT …/chunks` response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadResponse {
    /// Accepted, in order.
    pub staged: Vec<ChunkId>,
    /// The failure, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub failed: Option<UploadFailure>,
}

/// `POST …/manifests/{id}/edges` request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgesRequest {
    /// Index of the first ID.
    pub offset: u64,
    /// At most `limits.edge_slice`.
    pub chunk_ids: Vec<ChunkId>,
    /// Last slice.
    #[serde(rename = "final")]
    pub r#final: bool,
    /// Required when `offset` is 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edges_hash: Option<EdgesHash>,
}

/// Maximum number of complete manifests in one metadata transaction.
pub const EDGE_BATCH: u16 = 24;
/// Total references across the group. Large jobs use ordinary slices.
pub const EDGE_BATCH_REFERENCES: usize = 256;

/// One complete registration for a small file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CompleteEdges {
    /// A staged manifest in the requested space.
    pub manifest_id: crate::ids::ManifestId,
    /// Ordered references, including repeated chunks.
    pub chunk_ids: Vec<ChunkId>,
    /// Commitment to the ordered list.
    pub edges_hash: EdgesHash,
}

/// Atomic registration of complete manifests from a single space.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EdgeBatch {
    /// Ordered inputs. One entry per manifest.
    pub items: Vec<CompleteEdges>,
}

/// Returned only after every registration has committed.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgeBatchResult {
    /// One acknowledgement per input, in order.
    pub items: Vec<EdgesResponse>,
}

/// Edge registration state.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum EdgesState {
    /// More slices expected.
    Pending,
    /// Complete and checked.
    Ready,
}

/// `POST …/manifests/{id}/edges` response.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EdgesResponse {
    /// State.
    pub state: EdgesState,
    /// IDs received so far.
    pub received: u64,
}

/// Most `via` entries in a `ReadRequest` (server.md S-9.4.7).
pub const MAX_VIA: usize = 64;

/// Maximum number of whole containers in one multi-manifest read.
pub const READ_BATCH: u16 = 24;
/// Maximum sum of container lengths in a successful grouped response.
pub const READ_BATCH_BYTES: u64 = 8 * 1024 * 1024;

/// One whole container directly reachable from the supplied manifest.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WholeChunk {
    /// A manifest referenced by the requested space.
    pub manifest_id: ManifestId,
    /// That manifest itself or one of its direct edges.
    pub chunk_id: ChunkId,
}

/// `POST …/chunks/read-batch`. The response is an ordered sequence of
/// `ChunkRead`, including repeats, only after all items pass authorization.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReadBatch {
    /// At most [READ_BATCH] entries, in requested output order.
    pub reads: Vec<WholeChunk>,
}

/// One chunk of a `ReadRequest`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadChunk {
    /// Chunk.
    pub chunk_id: ChunkId,
    /// Default 0.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first_segment: Option<u32>,
    /// Default: last segment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_segment: Option<u32>,
}

/// `POST …/chunks/read` request.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReadRequest {
    /// Manifest.
    pub manifest_id: ManifestId,
    /// Path of parent manifests (E-15.5), at most 64.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<Vec<ManifestId>>,
    /// Chunks.
    pub chunks: Vec<ReadChunk>,
}

impl ReadRequest {
    /// The E-15.5 limit on `via` (more than 64 → `invalid_request`).
    pub fn via_ok(&self) -> bool {
        self.via.as_ref().is_none_or(|v| v.len() <= MAX_VIA)
    }
}

/// Decodes a B64 field into exactly `N` bytes.
pub fn b64_fixed<const N: usize>(b: &B64) -> Option<[u8; N]> {
    b.0.as_slice().try_into().ok()
}

/// Decodes a B64 string into exactly `N` bytes.
pub fn b64_str_fixed<const N: usize>(s: &str) -> Option<[u8; N]> {
    b64_decode(s)?.try_into().ok()
}

#[cfg(test)]
mod tests;
