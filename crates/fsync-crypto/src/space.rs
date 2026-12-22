//! Space key schedule (crypto.md C-13; spec 4.3, 4.4, 5.1, 5.2).

use zeroize::Zeroizing;

use crate::ctx;
use crate::hash::{self, MacHasher};
use crate::secret::{
    AeadKey, BridgeKey, ChunkKey, DedupKey, LiveRoot, MacKey, SpaceEpochKey, SpaceTagKey,
};

impl SpaceEpochKey {
    /// `K_op = KDF(SEK_e, OP_KEY, "")` (C-13.1).
    pub fn op_key(&self) -> AeadKey {
        AeadKey::from_zeroizing(hash::kdf(self.expose_secret(), ctx::OP_KEY, &[]))
    }

    /// `K_fk(node) = KDF(SEK_e, FILE_KEY_WRAP, node_id)` (C-13.1).
    pub fn file_key_wrap_key(&self, node_id: &[u8; 16]) -> AeadKey {
        AeadKey::from_zeroizing(hash::kdf(
            self.expose_secret(),
            ctx::FILE_KEY_WRAP,
            &[node_id],
        ))
    }

    /// `K_live = KDF(SEK_e, LIVE_KEY, "")`, a KDF root only (C-13.1, C-16).
    pub fn live_root(&self) -> LiveRoot {
        LiveRoot::from_zeroizing(hash::kdf(self.expose_secret(), ctx::LIVE_KEY, &[]))
    }

    /// `K_view(name, version) = KDF(SEK_e, VIEW_KEY, u32_be(version) ‖ utf8(name))` (C-13.1).
    pub fn view_key(&self, name: &str, version: u32) -> AeadKey {
        AeadKey::from_zeroizing(hash::kdf(
            self.expose_secret(),
            ctx::VIEW_KEY,
            &[&version.to_be_bytes(), name.as_bytes()],
        ))
    }

    /// `K_meta = KDF(SEK_e, META_KEY, "")` (C-13.1).
    pub fn meta_key(&self) -> AeadKey {
        AeadKey::from_zeroizing(hash::kdf(self.expose_secret(), ctx::META_KEY, &[]))
    }

    /// `K_hist = KDF(SEK_e, HISTORY_KEY, "")` (C-13.1).
    pub fn history_key(&self) -> AeadKey {
        AeadKey::from_zeroizing(hash::kdf(self.expose_secret(), ctx::HISTORY_KEY, &[]))
    }

    /// `K_ckpt_e = KDF(SEK_e, CHECKPOINT_KEY, "")` (C-13.1, prolly-tree.md PT-2.3).
    pub fn checkpoint_key(&self) -> AeadKey {
        AeadKey::from_zeroizing(hash::kdf(self.expose_secret(), ctx::CHECKPOINT_KEY, &[]))
    }
}

impl SpaceTagKey {
    /// `node_tag = MAC(STK, NODE_TAG, node_id)` (C-13.2). Space-wide ops use 32 zero bytes.
    pub fn node_tag(&self, node_id: &[u8; 16]) -> [u8; 32] {
        hash::mac(self.expose_secret(), ctx::NODE_TAG, &[node_id])
    }

    /// `MAC(STK, VIEW_NAME_TAG, u32_be(version) ‖ utf8(name))` (C-13.2).
    pub fn view_name_tag(&self, name: &str, version: u32) -> [u8; 32] {
        hash::mac(
            self.expose_secret(),
            ctx::VIEW_NAME_TAG,
            &[&version.to_be_bytes(), name.as_bytes()],
        )
    }

    /// `K_state = KDF(STK, TREE_STATE_KEY, "")` (C-13.2).
    pub fn tree_state_key(&self) -> MacKey {
        MacKey::from_zeroizing(hash::kdf(self.expose_secret(), ctx::TREE_STATE_KEY, &[]))
    }

    /// `K_bound = KDF(STK, TREE_BOUNDARY_KEY, "")` (C-13.2).
    pub fn tree_boundary_key(&self) -> MacKey {
        MacKey::from_zeroizing(hash::kdf(self.expose_secret(), ctx::TREE_BOUNDARY_KEY, &[]))
    }

    /// `tree_locality = MAC(STK, TREE_LOCALITY, "")` (C-13.2, prolly-tree.md PT-4.4).
    pub fn tree_locality(&self) -> [u8; 32] {
        hash::mac(self.expose_secret(), ctx::TREE_LOCALITY, &[])
    }
}

impl DedupKey {
    /// `h = MAC(DK, CHUNK_MAC, data)` (C-13.3, C-14.1, spec 5.2 step 2).
    pub fn chunk_mac(&self, data: &[u8]) -> [u8; 32] {
        hash::mac(self.expose_secret(), ctx::CHUNK_MAC, &[data])
    }

    /// Streaming form of [`chunk_mac`](Self::chunk_mac).
    pub fn chunk_mac_hasher(&self) -> MacHasher {
        MacHasher::new(self.expose_secret(), ctx::CHUNK_MAC)
    }

    /// `CK = KDF(DK, CHUNK_KEY, h)` (C-14.1).
    pub fn chunk_key(&self, h: &[u8; 32]) -> ChunkKey {
        ChunkKey::from_zeroizing(hash::kdf(self.expose_secret(), ctx::CHUNK_KEY, &[h]))
    }

    /// `TK_a = KDF_72(DK, CHUNKER_HASH_A, "")` (C-13.3).
    pub fn chunker_hash_key_a(&self) -> Zeroizing<[u8; 72]> {
        let mut out = Zeroizing::new([0u8; 72]);
        hash::kdf_xof(self.expose_secret(), ctx::CHUNKER_HASH_A, &[], out.as_mut());
        out
    }

    /// `TK_b = KDF_72(DK, CHUNKER_HASH_B, "")` (C-13.3).
    pub fn chunker_hash_key_b(&self) -> Zeroizing<[u8; 72]> {
        let mut out = Zeroizing::new([0u8; 72]);
        hash::kdf_xof(self.expose_secret(), ctx::CHUNKER_HASH_B, &[], out.as_mut());
        out
    }

    /// `K_aes = KDF(DK, CHUNKER_AES, "")` (C-13.3).
    pub fn chunker_aes_key(&self) -> Zeroizing<[u8; 32]> {
        hash::kdf(self.expose_secret(), ctx::CHUNKER_AES, &[])
    }
}

impl BridgeKey {
    /// The bridge key used directly as the AEAD key of its single symmetric wrap
    /// (C-12.3 `0x16`, C-13.1).
    pub fn as_aead_key(&self) -> AeadKey {
        AeadKey::from_zeroizing(self.zeroizing_copy())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn k() -> [u8; 32] {
        core::array::from_fn(|i| i as u8)
    }

    /// crypto.md C-13.1 (spec 4.3): every SEK-derived key is KDF(SEK, ctx, info) with its own
    /// context, and all differ (every key has one purpose, spec 4).
    #[test]
    fn epoch_schedule() {
        let sek = SpaceEpochKey::from_bytes(k());
        assert_eq!(
            sek.op_key().expose_secret(),
            &*hash::kdf(&k(), ctx::OP_KEY, &[])
        );
        assert_eq!(
            hex::encode(sek.op_key().expose_secret()),
            "fb3f0f5cf52c875d9ad29da6c14a711f02af39235271c90118a6052c2a885aed"
        );
        let node = [9u8; 16];
        assert_eq!(
            sek.file_key_wrap_key(&node).expose_secret(),
            &*hash::kdf(&k(), ctx::FILE_KEY_WRAP, &[&node])
        );
        assert_eq!(
            sek.view_key("v", 3).expose_secret(),
            &*hash::kdf(&k(), ctx::VIEW_KEY, &[&[0, 0, 0, 3], b"v"])
        );
        let keys = [
            *sek.op_key().expose_secret(),
            *sek.file_key_wrap_key(&node).expose_secret(),
            *sek.file_key_wrap_key(&[8; 16]).expose_secret(),
            *sek.live_root().expose_secret(),
            *sek.view_key("v", 3).expose_secret(),
            *sek.view_key("v", 4).expose_secret(),
            *sek.meta_key().expose_secret(),
            *sek.history_key().expose_secret(),
            *sek.checkpoint_key().expose_secret(),
            k(),
        ];
        for i in 0..keys.len() {
            for j in i + 1..keys.len() {
                assert_ne!(keys[i], keys[j], "{i} == {j}");
            }
        }
    }

    /// crypto.md C-13.2 (spec 4.3 node_tag = MAC(STK, node_id)).
    #[test]
    fn tag_key_schedule() {
        let stk = SpaceTagKey::from_bytes(k());
        let node = [1u8; 16];
        assert_eq!(
            stk.node_tag(&node),
            hash::mac(&k(), ctx::NODE_TAG, &[&node])
        );
        assert_ne!(stk.node_tag(&node), stk.node_tag(&[2u8; 16]));
        assert_eq!(
            stk.view_name_tag("n", 1),
            hash::mac(&k(), ctx::VIEW_NAME_TAG, &[&[0, 0, 0, 1], b"n"])
        );
        assert_eq!(
            stk.tree_state_key().expose_secret(),
            &*hash::kdf(&k(), ctx::TREE_STATE_KEY, &[])
        );
        assert_eq!(
            stk.tree_boundary_key().expose_secret(),
            &*hash::kdf(&k(), ctx::TREE_BOUNDARY_KEY, &[])
        );
        assert!(!stk.tree_state_key().ct_eq(&stk.tree_boundary_key()));
        assert_eq!(
            stk.tree_locality(),
            hash::mac(&k(), ctx::TREE_LOCALITY, &[])
        );
    }

    /// crypto.md C-13.3 (spec 5.1 "derived from DK with separate context strings", 5.2).
    #[test]
    fn dedup_schedule() {
        let dk = DedupKey::from_bytes(k());
        let h = dk.chunk_mac(b"data");
        assert_eq!(h, hash::mac(&k(), ctx::CHUNK_MAC, &[b"data"]));
        let mut s = dk.chunk_mac_hasher();
        s.update(b"da");
        s.update(b"ta");
        assert!(s.verify(&h));
        assert_eq!(
            dk.chunk_key(&h).expose_secret(),
            &*hash::kdf(&k(), ctx::CHUNK_KEY, &[&h])
        );
        let a = dk.chunker_hash_key_a();
        let b = dk.chunker_hash_key_b();
        assert_ne!(a[..], b[..]);
        let mut x = [0u8; 72];
        hash::kdf_xof(&k(), ctx::CHUNKER_HASH_A, &[], &mut x);
        assert_eq!(a[..], x[..]);
        assert_eq!(
            *dk.chunker_aes_key(),
            *hash::kdf(&k(), ctx::CHUNKER_AES, &[])
        );
    }

    /// crypto.md C-13.1: bridge key is used as-is for its single wrap.
    #[test]
    fn bridge_key() {
        let b = BridgeKey::from_bytes([3; 32]);
        assert_eq!(b.as_aead_key().expose_secret(), &[3; 32]);
    }
}
