//! Opt-in, owner-declared shared object references (shared-refs/1).
//!
//! Every record is a fixed-length deterministic CBOR array. The field order below is
//! the wire order. Commands are [tag, body]. Unknown fields, commands, unrecognized
//! disclosure modes and unsupported versions fail closed. Application identifiers,
//! table names and field names are deliberately absent.

use crate::Bytes;
use crate::codec::{Decode, DecodeError, Decoder, Encode, Encoder, Result as Decoded};
use crate::ids::{AccountId, DeviceId, EdgesHash, Hash32, LibraryId, ManifestId, RefId, SpaceId};
use fsync_crypto::{
    CryptoError, ctx, hash,
    sig::{SigKeyPair, SigPublicKey, Signature},
};

/// Exact minimum feature level supported by this implementation.
pub const VERSION: u16 = 1;
/// Largest canonical operation. Keep a single durable record below backend value limits.
pub const MAX_SIGNED_BYTES: usize = 64 * 1024;
/// An import is an array of new rows, still subject to [MAX_SIGNED_BYTES]
/// for the entire request. Each signed row has its own durable retry ID.
pub const MAX_IMPORT_ROWS: u16 = 32;
/// Maximum number of public fields per policy.
pub const MAX_FIELDS: usize = 16;
/// Maximum sealed or explicitly plaintext attribute body.
pub const MAX_ATTRIBUTES: usize = 8192;
/// Maximum descriptor length. File bytes live in the normal storage pool.
pub const MAX_DESCRIPTOR: usize = 32768;

macro_rules! record {
    ($(#[$doc:meta])* $name:ident { $($(#[$note:meta])* $field:ident: $ty:ty),+ $(,)? }) => {
        $(#[$doc])*
        #[derive(Clone, Debug, Eq, PartialEq)]
        pub struct $name { $($(#[$note])* pub $field: $ty),+ }
        impl Encode for $name {
            fn encode(&self, e: &mut Encoder) {
                e.array([$(stringify!($field)),+].len());
                $(self.$field.encode(e);)+
            }
        }
        impl Decode for $name {
            fn decode(d: &mut Decoder<'_>) -> Decoded<Self> {
                d.array_of([$(stringify!($field)),+].len())?;
                Ok(Self { $($field: d.decode()?),+ })
            }
        }
    }
}

macro_rules! choice {
    ($(#[$doc:meta])* $name:ident { $($(#[$note:meta])* $tag:literal => $variant:ident),+ $(,)? }) => {
        $(#[$doc])*
        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        #[repr(u8)]
        pub enum $name { $($(#[$note])* $variant = $tag),+ }
        impl Encode for $name {
            fn encode(&self, e: &mut Encoder) { (*self as u8).encode(e); }
        }
        impl Decode for $name {
            fn decode(d: &mut Decoder<'_>) -> Decoded<Self> {
                match d.u8()? {
                    $($tag => Ok(Self::$variant),)+
                    _ => Err(DecodeError::Invalid(stringify!($name))),
                }
            }
        }
    }
}

macro_rules! variants {
    ($(#[$doc:meta])* $name:ident { $($(#[$note:meta])* $tag:literal => $variant:ident($ty:ty)),+ $(,)? }) => {
        $(#[$doc])*
        #[derive(Clone, Debug, Eq, PartialEq)]
        pub enum $name { $($(#[$note])* $variant($ty)),+ }
        impl Encode for $name {
            fn encode(&self, e: &mut Encoder) {
                e.array(2);
                match self {
                    $(Self::$variant(v) => { e.u64($tag); v.encode(e); })+
                }
            }
        }
        impl Decode for $name {
            fn decode(d: &mut Decoder<'_>) -> Decoded<Self> {
                d.array_of(2)?;
                match d.u8()? {
                    $($tag => Ok(Self::$variant(d.decode()?)),)+
                    _ => Err(DecodeError::Invalid(stringify!($name))),
                }
            }
        }
    }
}

mod coverage;
mod delivery;
mod feed;
mod query;
mod records;
mod validation;
pub use coverage::*;
pub use delivery::*;
pub use feed::*;
pub use query::*;
pub use records::*;
pub use validation::audience_deadline;

record! {
    /// Verified prefix of the library control log.
    Head {
        /// Number of committed control changes.
        sequence: u64,
        /// Hash of the ordered prefix.
        digest: Hash32,
    }
}

record! {
    /// A verified audience keyring head at the point of approval.
    Epoch {
        /// Origin of this keyring.
        space: SpaceId,
        /// Number of signed entries.
        length: u32,
        /// Hash of the last entry.
        hash: Hash32,
        /// Current membership epoch.
        epoch: u32,
    }
}

record! {
    /// A single lifetime. Earlier lifetimes are never reused.
    Endpoint {
        /// Random library-local alias.
        id: RefId,
        /// Starts at one. Increments on restore.
        incarnation: u64,
    }
}

record! {
    /// The account device that signed a statement.
    Author {
        /// Account identity.
        account: AccountId,
        /// Signing device.
        device: DeviceId,
        /// Verified signing-account prefix, including its current recovery generation.
        chain_length: u32,
        /// Last verified account-chain entry in that prefix.
        chain_hash: crate::ids::EntryHash,
    }
}

record! {
    /// Opt-in by the source owner. This does not affect ordinary Sync tables.
    Enrollment {
        /// Canonical API origin, including the base path if configured.
        instance: String,
        /// Exact namespace of the source and all enrolled audiences.
        namespace: String,
        /// Library source and administrative scope.
        source: Epoch,
        /// True only for an explicitly server-readable source.
        readable: bool,
        /// Owner recovery interval after trashing.
        retention_ms: u64,
        /// Digest of the verified adapter migration plan.
        migration: Hash32,
    }
}

choice! {
    /// Explicit behavior of a disclosed link. Both deletion rules are unlink in v1.
    Access {
        /// Index only. The reader must be independently authorized at both endpoints.
        0 => Index,
        /// Allow this audience, including future members, to see the current object.
        1 => ReadCurrent,
    }
}

choice! {
    /// Permitted comparisons for an explicitly disclosed signed integer.
    Comparison {
        /// Only equality.
        0 => Equal,
        /// Equality and ordered comparisons.
        1 => Ordered,
    }
}

record! {
    /// A signed integer projection. No user-facing name is sent.
    Field {
        /// Opaque field identifier.
        id: RefId,
        /// Inclusive lower bound.
        low: i64,
        /// Inclusive upper bound.
        high: i64,
        /// Permitted operations.
        comparison: Comparison,
    }
}

record! {
    /// Signed immutable disclosure declaration. A new version needs a new random alias.
    Policy {
        /// Policy identity, never reused.
        id: RefId,
        /// Whether a link may convey access.
        access: Access,
        /// Explicit public projections sorted by opaque ID. Empty by default.
        fields: Vec<Field>,
    }
}

record! {
    /// An explicitly disclosed integer.
    Value {
        /// Policy field.
        field: RefId,
        /// Public value checked against the signed bounds.
        value: i64,
    }
}

record! {
    /// A link-local revision. The encrypted part does not become an index.
    Attributes {
        /// Caption, position and other private data, sealed in encrypted libraries.
        body: Bytes,
        /// Values of declared fields only, strictly sorted by field ID.
        public: Vec<Value>,
    }
}

record! {
    /// Registration in the common administrative scope.
    Collection {
        /// Stable collection identity.
        endpoint: Endpoint,
        /// Audience approved for the collection, including future members.
        audience: Epoch,
        /// The prior collection statement, for an in-place label or epoch change.
        /// An initial approval has no predecessor. The audience space cannot change.
        previous: Option<Hash32>,
        /// Album-local descriptor. Protected under its audience epoch.
        metadata: Bytes,
    }
}

record! {
    /// An owner-certified dedicated key used only to receive distribution material.
    Certificate {
        /// Exact audience head.
        audience: Epoch,
        /// Dedicated wrapping public key.
        public: Bytes,
        /// Audience-protected seed. Never contains the audience epoch key.
        private: Bytes,
    }
}

record! {
    /// Object storage reference. The edge set is validated once at acceptance.
    Media {
        /// Root container.
        manifest: ManifestId,
        /// Exact transitive chunk membership.
        edges: EdgesHash,
        /// Original content length.
        size: u64,
    }
}

record! {
    /// One canonical revision, independent of album count.
    Revision {
        /// Target lifetime.
        object: Endpoint,
        /// Prior signed revision digest. Zero on creation.
        previous: Hash32,
        /// Immutable bytes. Metadata-only objects need no manifest.
        media: Option<Media>,
        /// Shared fields and authorized media key, sealed for encrypted libraries.
        descriptor: Bytes,
        /// Dedicated owner recovery wrap. Empty on a readable source.
        recovery: Bytes,
        /// Reader delivery commitment, if distribution is active.
        distribution: Option<Distribution>,
    }
}

record! {
    /// Identity and both endpoint incarnations of one link.
    LinkKey {
        /// Unique add identifier.
        id: RefId,
        /// Immutable policy alias.
        policy: RefId,
        /// Exact collection lifetime.
        collection: Endpoint,
        /// Exact object lifetime.
        object: Endpoint,
    }
}

record! {
    /// Both the object and audience owner approve this association.
    Link {
        /// Association to create.
        key: LinkKey,
        /// Exact policy statement.
        policy_hash: Hash32,
        /// Exact collection authority at approval.
        audience: Epoch,
        /// Current signed object revision.
        revision: Hash32,
        /// Initial link-local fields.
        attributes: Attributes,
        /// Commitment to a current-only envelope for an encrypted grant.
        delivery: Option<Hash32>,
    }
}

record! {
    /// Update a caption or disclosed ordering without rewriting an object.
    ChangeAttributes {
        /// Exact target.
        key: LinkKey,
        /// Current keyring of the collection.
        audience: Epoch,
        /// Prior link or attribute operation digest.
        previous: Hash32,
        /// Replacement fields.
        attributes: Attributes,
    }
}

record! {
    /// Owner action on an object. Restore signs a fresh private revision.
    Lifecycle {
        /// Lifetime being changed.
        object: Endpoint,
        /// Expected last live revision.
        revision: Hash32,
    }
}

record! {
    /// Start a new lifetime after a signed tombstone.
    Restore {
        /// Expected trash operation digest.
        tombstone: Hash32,
        /// Fresh private version under the next incarnation.
        revision: Revision,
    }
}

record! {
    /// An independent current-read grant through a separately approved audience.
    Direct {
        /// Independent grant ID.
        id: RefId,
        /// Exact lifetime of the object.
        object: Endpoint,
        /// Current revision at approval.
        revision: Hash32,
        /// Exact direct audience. Does not imply membership in any album.
        audience: Epoch,
        /// Current-only commitment for an encrypted source.
        delivery: Option<Hash32>,
    }
}

record! {
    /// Retire exactly one independent grant.
    RemoveDirect {
        /// Independent grant ID.
        id: RefId,
        /// Target lifetime.
        object: Endpoint,
    }
}

variants! {
    /// Commands with durable receipts. All grant operations need explicit opt-in.
    Action {
        /// Create a new library.
        1 => Enroll(Enrollment),
        /// Disclose a new immutable relation.
        2 => Declare(Policy),
        /// Retire a disclosure and every associated link.
        3 => Withdraw(RefId),
        /// Create an independently managed collection.
        4 => Collect(Collection),
        /// Invalidate the collection and all incident links.
        5 => DeleteCollection(Endpoint),
        /// Register a single canonical object.
        6 => Create(Revision),
        /// Replace the current descriptor.
        7 => Update(Revision),
        /// End this lifetime immediately.
        8 => Trash(Lifecycle),
        /// Start a new, private lifetime.
        9 => Restore(Restore),
        /// End owner recovery after retention.
        10 => Purge(Lifecycle),
        /// Add one association.
        11 => Link(Link),
        /// Retire one precise association.
        12 => Unlink(LinkKey),
        /// Update link-local fields.
        13 => Annotate(ChangeAttributes),
        /// Certify a fresh audience wrapping key.
        14 => Certify(Certificate),
        /// Add an independent grant.
        15 => Grant(Direct),
        /// Remove a direct grant.
        16 => Revoke(RemoveDirect),
        /// Provide a fresh current-only commitment after a policy change.
        17 => Refresh(Replacement),
        /// Attest a reader-scoped graph cut.
        18 => Checkpoint(Checkpoint),
    }
}

record! {
    /// All fields, including the author and deadline, are signed as one unit.
    Statement {
        /// Required feature level. Unknown levels cannot be applied.
        minimum: u16,
        /// Exact administrative scope.
        library: LibraryId,
        /// Signing account and device.
        author: Author,
        /// Random retry token scoped to account and library.
        operation: RefId,
        /// Expected authority history before this action.
        policy: Head,
        /// Absolute acceptance deadline in Unix milliseconds.
        expires_ms: u64,
        /// Command and preconditions.
        action: Action,
    }
}

record! {
    /// A single, canonical, authenticated mutation.
    Signed {
        /// Exact command.
        statement: Statement,
        /// Suite 1 device signature in the reference-operation domain.
        signature: Bytes,
    }
}

record! {
    /// Persisted in the same transaction as the change.
    Receipt {
        /// Original operation ID.
        operation: RefId,
        /// Digest of the accepted statement.
        record: Hash32,
        /// Control head after this mutation.
        policy: Head,
        /// Library change number at acceptance.
        cut: u64,
        /// Original association for a repeated live pair.
        existing: Option<RefId>,
    }
}

record! {
    /// Resolve an uncertain grant before resending any approval or key.
    /// This carries only an owner-scoped idempotency key and its digest.
    WithdrawLink {
        /// Owner's library.
        library: LibraryId,
        /// Uncertain link operation on this device.
        operation: RefId,
        /// Digest of the exact statement that must no longer be admitted.
        record: Hash32,
    }
}

record! {
    /// Idempotent resolution of an interrupted link request.
    Withdrawal {
        /// If it already committed, the original receipt. The owner still
        /// needs a signed unlink for that association.
        accepted: Option<Receipt>,
    }
}

impl Head {
    /// The empty control log.
    pub const ZERO: Self = Self {
        sequence: 0,
        digest: Hash32([0; 32]),
    };

    /// Commit the next signed authority change or authenticated keyring transition.
    pub fn advance(&self, record: Hash32) -> Option<Self> {
        Some(Self {
            sequence: self.sequence.checked_add(1)?,
            digest: Hash32(hash::hash(
                ctx::REF_CONTROL,
                &[&self.to_cbor(), record.as_ref()],
            )),
        })
    }
}

impl Statement {
    /// Stable digest. Randomized signature bytes do not alter a retry's identity.
    pub fn digest(&self) -> Hash32 {
        Hash32(hash::hash(ctx::REF_RECORD, &[&self.to_cbor()]))
    }

    /// Device-sign an operation. Authorization still requires a verified current chain.
    pub fn sign(self, key: &SigKeyPair) -> Result<Signed, CryptoError> {
        let signature = key.sign(ctx::REF_SIGNATURE, &[&self.to_cbor()])?;
        Ok(Signed {
            statement: self,
            signature: Bytes(signature.as_bytes().to_vec()),
        })
    }
}

impl Signed {
    /// Check enrollment and actual primary-key possession at the signed account
    /// prefix. Self-enrollment alone does not authorize reference publication.
    pub fn verify_author(&self, chain: &crate::chain::state::AccountState) -> bool {
        let a = &self.statement.author;
        let Some(last) = a.chain_length.checked_sub(1) else {
            return false;
        };
        a.account == chain.account_id()
            && chain.hash_at(last) == Some(a.chain_hash)
            && chain.device_valid(&a.device, a.chain_length)
            && chain
                .generation_at(&chain.primary_key_id(), a.chain_length)
                .and_then(|key| key.holders.get(&a.device))
                .is_some_and(|n| *n <= last)
            && chain
                .device(&a.device)
                .is_some_and(|device| device.enrolled_n <= last && self.verify(&device.dsig_public))
    }

    /// Verify against a device key from an independently verified account chain.
    pub fn verify(&self, key: &SigPublicKey) -> bool {
        self.statement.valid()
            && self.to_cbor().len() <= MAX_SIGNED_BYTES
            && Signature::from_bytes(&self.signature.0).is_ok_and(|sig| {
                key.verify(ctx::REF_SIGNATURE, &[&self.statement.to_cbor()], &sig)
                    .is_ok()
            })
    }
}

impl Epoch {
    /// Policy log entry for a side effect of an existing signed keyring transition.
    pub fn digest(&self) -> Hash32 {
        Hash32(hash::hash(ctx::REF_RECORD, &[b"epoch", &self.to_cbor()]))
    }
}

#[cfg(test)]
mod tests;

impl Action {
    /// The canonical edition created by this operation, if any.
    pub fn revision(&self) -> Option<&Revision> {
        match self {
            Self::Create(v) | Self::Update(v) => Some(v),
            Self::Restore(v) => Some(&v.revision),
            _ => None,
        }
    }
}
