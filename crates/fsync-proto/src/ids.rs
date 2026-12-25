//! Identifiers (encoding.md E-4, E-16.2): fixed-size newtypes and their derivations.

use core::fmt;

use fsync_crypto::{ctx, hash};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::codec::{Decode, Decoder, Encode, Encoder, Result as DResult};
use crate::json::{hex_decode_fixed, hex_encode};

macro_rules! id_type {
    ($(#[$doc:meta])* $name:ident, $n:expr) => {
        $(#[$doc])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
        pub struct $name(pub [u8; $n]);

        impl $name {
            /// Size in bytes.
            pub const LEN: usize = $n;

            /// From a slice of exactly the right length.
            pub fn from_bytes(b: &[u8]) -> Option<Self> {
                b.try_into().ok().map($name)
            }

            /// The bytes.
            pub fn as_bytes(&self) -> &[u8; $n] {
                &self.0
            }

            /// Lowercase hex.
            pub fn to_hex(&self) -> String {
                hex_encode(&self.0)
            }

            /// Strict lowercase hex of exactly `2 * LEN` digits (E-15.2).
            pub fn from_hex(s: &str) -> Option<Self> {
                hex_decode_fixed::<$n>(s).map($name)
            }

            /// Whether every byte is zero.
            pub fn is_zero(&self) -> bool {
                self.0 == [0u8; $n]
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!(stringify!($name), "({})"), self.to_hex())
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.to_hex())
            }
        }

        impl From<[u8; $n]> for $name {
            fn from(b: [u8; $n]) -> Self {
                $name(b)
            }
        }

        impl AsRef<[u8]> for $name {
            fn as_ref(&self) -> &[u8] {
                &self.0
            }
        }

        impl Encode for $name {
            fn encode(&self, e: &mut Encoder) {
                e.bytes(&self.0);
            }
        }

        impl Decode for $name {
            fn decode(d: &mut Decoder<'_>) -> DResult<Self> {
                d.fixed::<$n>().map($name)
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, s: S) -> core::result::Result<S::Ok, S::Error> {
                s.serialize_str(&self.to_hex())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(d: D) -> core::result::Result<Self, D::Error> {
                let s = <std::borrow::Cow<'de, str>>::deserialize(d)?;
                $name::from_hex(&s).ok_or_else(|| {
                    serde::de::Error::custom(concat!(
                        "expected ",
                        stringify!($n),
                        "-byte lowercase hex"
                    ))
                })
            }
        }
    };
}

id_type!(
    /// `space_id` (16 B, E-4).
    SpaceId,
    16
);
id_type!(
    /// Random scope of a disclosed graph. Not derived from a namespace or path.
    LibraryId,
    16
);
id_type!(
    /// Random opaque alias local to a shared-reference library.
    RefId,
    16
);
id_type!(
    /// `device_id` (16 B, derived, E-4).
    DeviceId,
    16
);
id_type!(
    /// `node_id` (16 B, random, spec 7.1).
    NodeId,
    16
);
id_type!(
    /// `invite_id` (16 B, random).
    InviteId,
    16
);
id_type!(
    /// `account_id` (32 B, E-4).
    AccountId,
    32
);
id_type!(
    /// Account key ID (32 B, hash of the generation-0 public key, E-4).
    KeyId,
    32
);
id_type!(
    /// Member ID (32 B): an `account_id` for persons and machines, a `link_id` for links.
    MemberId,
    32
);
id_type!(
    /// `node_tag = MAC(STK, NODE_TAG, node_id)` (32 B).
    NodeTag,
    32
);
id_type!(
    /// `chunk_id` (32 B, spec 5.2).
    ChunkId,
    32
);
id_type!(
    /// `manifest_id` (32 B, the root container's chunk ID).
    ManifestId,
    32
);
id_type!(
    /// `version_id` (32 B, E-8.2).
    VersionId,
    32
);
id_type!(
    /// `batch_id` (32 B, E-10.3).
    BatchId,
    32
);
id_type!(
    /// Log head (32 B, E-10.4).
    Head,
    32
);
id_type!(
    /// Chain or keyring entry hash (32 B, E-3.3).
    EntryHash,
    32
);
id_type!(
    /// `edges_hash` (32 B, E-8.3).
    EdgesHash,
    32
);
id_type!(
    /// `mount_key_id` (32 B, E-4).
    MountKeyId,
    32
);
id_type!(
    /// Any other 32-byte hash (`prev`, Merkle roots, state hashes).
    Hash32,
    32
);

/// Link ID: the member ID of a link (E-4).
pub type LinkId = MemberId;

impl From<AccountId> for MemberId {
    fn from(a: AccountId) -> Self {
        MemberId(a.0)
    }
}

impl From<MemberId> for AccountId {
    fn from(m: MemberId) -> Self {
        AccountId(m.0)
    }
}

impl From<EntryHash> for Hash32 {
    fn from(h: EntryHash) -> Self {
        Hash32(h.0)
    }
}

impl From<Hash32> for EntryHash {
    fn from(h: Hash32) -> Self {
        EntryHash(h.0)
    }
}

/// Head of the empty log, seq 0 (E-10.4, E-17 issue 5).
pub const HEAD_0: Head = Head([0; 32]);

/// `H(ctx("fsync tombstone v1"))` (E-8.2).
pub const TOMBSTONE_MARKER: [u8; 32] = [
    0x1b, 0xd1, 0x01, 0x91, 0xbd, 0xb4, 0x9b, 0xda, 0x04, 0x2f, 0x36, 0x24, 0x0a, 0x4d, 0x8e, 0x82,
    0xf3, 0x6b, 0x36, 0x4c, 0x1c, 0x30, 0xc1, 0x0a, 0x8b, 0x29, 0xaa, 0x93, 0x4e, 0xcc, 0xcc, 0x03,
];

/// `H(ctx("fsync moved v1"))` (E-8.2).
pub const MOVED_MARKER: [u8; 32] = [
    0xb7, 0x91, 0xe9, 0x77, 0xa1, 0x39, 0x16, 0xa2, 0x72, 0x62, 0xa5, 0x41, 0x3a, 0xb6, 0xe3, 0xa2,
    0xa2, 0x48, 0xa1, 0xa9, 0x5e, 0x32, 0x08, 0x61, 0xe1, 0xe2, 0x3b, 0x94, 0x22, 0x13, 0xb2, 0x7a,
];

/// `account_id = H(ACCOUNT_ID, cbor(entry 0))`, entry 0 complete with `sig` (E-4).
pub fn account_id(entry0: &crate::chain::ChainEntry) -> AccountId {
    account_id_of_bytes(&entry0.to_cbor())
}

/// `account_id` from the canonical bytes of entry 0.
pub fn account_id_of_bytes(entry0: &[u8]) -> AccountId {
    AccountId(fsync_crypto::ids::account_id(entry0))
}

/// `device_id = H(DEVICE_ID, u32le(len(dsig)) || dsig || dkem)[0..16]` (E-4).
pub fn device_id(dsig_public: &[u8], dkem_public: &[u8]) -> DeviceId {
    let len = u32::try_from(dsig_public.len()).unwrap_or(u32::MAX);
    let h = hash::hash(
        ctx::DEVICE_ID,
        &[&len.to_le_bytes(), dsig_public, dkem_public],
    );
    let mut id = [0u8; 16];
    id.copy_from_slice(&h[..16]);
    DeviceId(id)
}

/// Account key ID `H(ACCOUNT_KEY_ID, public)` of the generation-0 public key (E-4).
pub fn key_id(public: &[u8]) -> KeyId {
    KeyId(hash::hash(ctx::ACCOUNT_KEY_ID, &[public]))
}

/// `space_id` = first 16 bytes of `H(SPACE_ID, cbor(genesis))` (E-4).
pub fn space_id(genesis: &crate::keyring::KeyringEntry) -> SpaceId {
    space_id_of_bytes(&genesis.to_cbor())
}

/// `space_id` from the canonical bytes of the genesis entry.
pub fn space_id_of_bytes(genesis: &[u8]) -> SpaceId {
    SpaceId(fsync_crypto::ids::space_id(genesis))
}

/// `mount_key_id = H(MOUNT_KEY_ID, mount_public)` (E-4).
pub fn mount_key_id(mount_public: &[u8]) -> MountKeyId {
    MountKeyId(hash::hash(ctx::MOUNT_KEY_ID, &[mount_public]))
}

/// `link_id = H(LINK_ID, kem_public)`; a link member's member ID (E-4).
pub fn link_id(kem_public: &[u8]) -> MemberId {
    MemberId(hash::hash(ctx::LINK_ID, &[kem_public]))
}

/// `version_id = H(VERSION_ID, node_tag || content || u32le(k) || parents...)` (E-8.2),
/// `sorted_parents` in the sorted order of `plain`.
pub fn version_id(
    node_tag: &NodeTag,
    content: &[u8; 32],
    sorted_parents: &[VersionId],
) -> VersionId {
    let mut pre = Vec::with_capacity(32 + 32 + 4 + 32 * sorted_parents.len());
    pre.extend_from_slice(&node_tag.0);
    pre.extend_from_slice(content);
    pre.extend_from_slice(&(sorted_parents.len() as u32).to_le_bytes());
    for p in sorted_parents {
        pre.extend_from_slice(&p.0);
    }
    VersionId(fsync_crypto::ids::version_id(&pre))
}

/// `edges_hash = H(EDGES, id_0 || ... || id_{k-1})` (E-8.3); no count prefix.
pub fn edges_hash(chunk_ids: &[ChunkId]) -> EdgesHash {
    let mut list = Vec::with_capacity(32 * chunk_ids.len());
    for c in chunk_ids {
        list.extend_from_slice(&c.0);
    }
    EdgesHash(fsync_crypto::ids::edges_hash(&list))
}

/// `chain_entry_hash(e) = H(CHAIN_ENTRY, cbor(e))` from canonical bytes (E-3.3).
pub fn chain_entry_hash(entry: &[u8]) -> EntryHash {
    EntryHash(fsync_crypto::ids::chain_entry_hash(entry))
}

/// `keyring_entry_hash(e) = H(KEYRING_ENTRY, cbor(e))` from canonical bytes (E-3.3).
pub fn keyring_entry_hash(entry: &[u8]) -> EntryHash {
    EntryHash(fsync_crypto::ids::keyring_entry_hash(entry))
}

/// `batch_id(b) = H(BATCH_ID, cbor(b))` from canonical bytes (E-10.3).
pub fn batch_id(batch: &[u8]) -> BatchId {
    BatchId(fsync_crypto::ids::batch_id(batch))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::json::hex_decode;

    fn h32(s: &str) -> [u8; 32] {
        hex_decode_fixed::<32>(s).unwrap()
    }

    /// encoding E-8.2: the marker constants equal their defining hashes.
    #[test]
    fn markers() {
        assert_eq!(TOMBSTONE_MARKER, hash::hash(ctx::TOMBSTONE, &[]));
        assert_eq!(MOVED_MARKER, hash::hash(ctx::MOVED, &[]));
        assert_eq!(
            TOMBSTONE_MARKER,
            h32("1bd10191bdb49bda042f36240a4d8e82f36b364c1c30c10a8b29aa934ecccc03")
        );
        assert_eq!(
            MOVED_MARKER,
            h32("b791e977a13916a27262a5413ab6e3a2a248a1a95e320861e1e23b942213b27a")
        );
    }

    /// encoding E-19.3: version IDs.
    #[test]
    fn version_ids() {
        let tag = NodeTag([0x88; 32]);
        let m = [0x22; 32];
        let a = version_id(&tag, &m, &[VersionId([0x0a; 32]), VersionId([0x0b; 32])]);
        assert_eq!(
            a.0,
            h32("7d28524c26bfef10f738364a643239943e31dc65d27c2e8055d43c544760b519")
        );
        let b = version_id(&tag, &m, &[]);
        assert_eq!(
            b.0,
            h32("84d22b1401f18e46713f41a15a67b1104b6f021561a5e2028f215e70c77366e1")
        );
        let t = version_id(&tag, &TOMBSTONE_MARKER, &[a]);
        assert_eq!(
            t.0,
            h32("094694b3fede6e8d2212ffdf0c1a7e2b96a57570a6802ac421ca922c3f1db95b")
        );
    }

    /// encoding E-19.7: edges hashes.
    #[test]
    fn edges() {
        assert_eq!(
            edges_hash(&[]).0,
            h32("4d8f6f59b2ce4ce6729ac2fd5e75434f94fdbaef98f5ef724e7ccad3eddb438c")
        );
        assert_eq!(
            edges_hash(&[ChunkId([1; 32]), ChunkId([2; 32])]).0,
            h32("a2f5a97fbbacc543d110959055cff3eb60d6b9b12a765222d18f15ceaee21fa9")
        );
    }

    /// encoding E-4: device_id matches crypto's derivation (crypto.md C-26 cross-crate test).
    #[test]
    fn device_id_matches_crypto() {
        let (id, keys) = fsync_crypto::device::DeviceKeys::generate().unwrap();
        let d = device_id(
            keys.sig.public_key().as_bytes(),
            keys.kem.public_key().as_bytes(),
        );
        assert_eq!(d.0, id);
    }

    /// encoding E-16.2: hex and CBOR forms of IDs.
    #[test]
    fn id_forms() {
        let s = SpaceId([0xa5; 16]);
        assert_eq!(s.to_hex(), "a5".repeat(16));
        assert_eq!(SpaceId::from_hex(&"a5".repeat(16)), Some(s));
        assert_eq!(SpaceId::from_hex(&"A5".repeat(16)), None);
        assert_eq!(SpaceId::from_hex(&"a5".repeat(15)), None);
        assert_eq!(s.to_cbor()[0], 0x50);
        assert_eq!(
            crate::codec::from_slice::<SpaceId>(&s.to_cbor()).unwrap(),
            s
        );
        assert!(crate::codec::from_slice::<SpaceId>(&hex_decode("4fa5a5").unwrap()).is_err());
        assert_eq!(
            serde_json::to_string(&s).unwrap(),
            format!("\"{}\"", "a5".repeat(16))
        );
        assert!(HEAD_0.is_zero());
    }
}
