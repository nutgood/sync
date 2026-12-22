//! Reducer inputs (PT-6.3, PT-9.2): one decrypted, decoded op.

use std::collections::BTreeMap;

use fsync_crypto::secret::SpaceTagKey;

use crate::record::HeadKind;
use crate::{Malformed, NoEffect, NodeId, SpaceId, payload};

/// A `tree` op (PT-6.1). One action per op.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum TreeOp {
    /// PT-7.2.
    Create {
        /// The new node.
        node: NodeId,
        /// Its parent.
        parent: NodeId,
        /// Its name (PT-5.2).
        name: String,
        /// 0 folder, 1 file, 2 document; 3 (mount) is refused; other values opaque.
        kind: u64,
    },
    /// PT-7.3; may rename in the same op.
    Move {
        /// The node.
        node: NodeId,
        /// New parent.
        parent: NodeId,
        /// New name, if renamed.
        name: Option<String>,
    },
    /// PT-7.4.
    Rename {
        /// The node.
        node: NodeId,
        /// New name.
        name: String,
    },
    /// PT-7.4.
    Delete {
        /// The node.
        node: NodeId,
    },
    /// PT-7.4.
    Restore {
        /// The node.
        node: NodeId,
    },
}

impl TreeOp {
    /// The node the op acts on (its `node_tag` names it, PT-6.1).
    pub fn node(&self) -> NodeId {
        match self {
            TreeOp::Create { node, .. }
            | TreeOp::Move { node, .. }
            | TreeOp::Rename { node, .. }
            | TreeOp::Delete { node }
            | TreeOp::Restore { node } => *node,
        }
    }
}

/// A `meta` op (PT-6.2): `Some(v)` sets a field, `None` removes it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MetaOp {
    /// The node.
    pub node: NodeId,
    /// Fields to set or remove; non-empty.
    pub set: BTreeMap<String, Option<Vec<u8>>>,
}

/// `version`, `tombstone` or `moved` op (PT-5.5, PT-6.3, PT-7.6).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VersionInput {
    /// The node (body `node_id`).
    pub node: NodeId,
    /// `plain.version_id`.
    pub version_id: [u8; 32],
    /// `plain.parents`.
    pub parents: Vec<[u8; 32]>,
    /// Which op kind.
    pub kind: HeadKind,
    /// `plain.manifest_id` (`Version` only, required).
    pub manifest_id: Option<[u8; 32]>,
    /// `plain.edges_hash` (`Version` only, required).
    pub edges_hash: Option<[u8; 32]>,
    /// The envelope epoch (with `fk`).
    pub fk_epoch: Option<u32>,
    /// The 73-byte `FkWrap` (with `fk_epoch`).
    pub fk: Option<Vec<u8>>,
    /// Plaintext size.
    pub size: Option<u64>,
    /// mtime.
    pub mtime: Option<i64>,
    /// Media type.
    pub media_type: Option<String>,
    /// Destination space (`Moved` only, required).
    pub dest: Option<SpaceId>,
}

/// `mount` op (PT-6.3, PT-7.7), from `MountBody`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MountInput {
    /// The fresh mount node (`MountBody.node_id`).
    pub node: NodeId,
    /// Parent.
    pub parent: NodeId,
    /// Name.
    pub name: String,
    /// `child_space`.
    pub space: SpaceId,
}

/// `rewrap` op (PT-7.6).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RewrapInput {
    /// The node.
    pub node: NodeId,
    /// The re-wrapped version.
    pub version_id: [u8; 32],
    /// The rewrap op's epoch.
    pub epoch: u32,
    /// The 73-byte `FkWrap`.
    pub fk: Vec<u8>,
}

/// `doc` op: node = header `doc_id`, payload = the unpadded decrypted plaintext, header
/// included (PT-5.7, PT-6.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocInput {
    /// The document node.
    pub node: NodeId,
    /// Header engine.
    pub engine: String,
    /// Header `engine_version`.
    pub engine_version: u32,
    /// The unpadded plaintext, header included.
    pub payload: Vec<u8>,
}

/// Document `snapshot` op: `at_seq = SnapshotBody.seq`, `state = SnapshotBody.state`,
/// `fk = SnapshotBody.fk_wrap`, `manifest_id = SnapshotPlain.manifest_id`,
/// `fk_epoch` = envelope epoch (PT-6.3, encoding.md E-9.3).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotInput {
    /// The document node.
    pub node: NodeId,
    /// Snapshot object.
    pub manifest_id: [u8; 32],
    /// Log position whose state it holds.
    pub at_seq: u64,
    /// Document state hash at `at_seq` (PT-5.7).
    pub state: [u8; 32],
    /// Epoch of the wrap.
    pub fk_epoch: Option<u32>,
    /// 73-byte `FkWrap`.
    pub fk: Option<Vec<u8>>,
}

/// One decrypted, decoded op, built by the client from the envelope and payload
/// (PT-6.3 input mapping). An op whose key the reader lacks is never turned into an `Input`
/// (PT-7.1 "Ops the reader cannot decrypt").
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Input {
    /// `tree`.
    Tree(TreeOp),
    /// `meta`.
    Meta(MetaOp),
    /// `version`, `tombstone`, `moved`.
    Version(VersionInput),
    /// `mount`.
    Mount(MountInput),
    /// `rewrap`.
    Rewrap(RewrapInput),
    /// `doc`.
    Doc(DocInput),
    /// Document `snapshot`.
    Snapshot(SnapshotInput),
    /// `view`, `objection`, space-wide `snapshot`.
    NoTreeEffect,
    /// Undecryptable with the key held, malformed, tag mismatch, engine version (PT-7.1).
    Invalid(NoEffect),
}

impl Input {
    /// A `tree` payload body with the envelope's `node_tag`: strict decoding (PT-7.1 rule 2,
    /// `Malformed`) then `node_tag == MAC(STK, node)` for the node acted on (rule 3,
    /// `TagMismatch`).
    pub fn from_tree_body(body: &[u8], node_tag: &[u8; 32], stk: &SpaceTagKey) -> Input {
        match payload::decode_tree(body) {
            Err(Malformed) => Input::Invalid(NoEffect::Malformed),
            Ok(op) => {
                if stk.node_tag(&op.node().0) != *node_tag {
                    Input::Invalid(NoEffect::TagMismatch)
                } else {
                    Input::Tree(op)
                }
            }
        }
    }

    /// A `meta` payload body with the envelope's `node_tag` (PT-7.1 rules 2 and 3).
    pub fn from_meta_body(body: &[u8], node_tag: &[u8; 32], stk: &SpaceTagKey) -> Input {
        match payload::decode_meta(body) {
            Err(Malformed) => Input::Invalid(NoEffect::Malformed),
            Ok(op) => {
                if stk.node_tag(&op.node.0) != *node_tag {
                    Input::Invalid(NoEffect::TagMismatch)
                } else {
                    Input::Meta(op)
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PT-7.1 rules 2 and 3: malformed body, tag mismatch, good op.
    #[test]
    fn from_body_checks() {
        let stk = SpaceTagKey::from_bytes([3; 32]);
        let op = TreeOp::Delete {
            node: NodeId([1; 16]),
        };
        let body = payload::encode_tree(&op);
        let tag = stk.node_tag(&[1; 16]);
        assert_eq!(Input::from_tree_body(&body, &tag, &stk), Input::Tree(op));
        assert_eq!(
            Input::from_tree_body(&body, &stk.node_tag(&[2; 16]), &stk),
            Input::Invalid(NoEffect::TagMismatch)
        );
        assert_eq!(
            Input::from_tree_body(&body[1..], &tag, &stk),
            Input::Invalid(NoEffect::Malformed)
        );
        let mut set = BTreeMap::new();
        set.insert("a".to_string(), None);
        let m = MetaOp {
            node: NodeId([1; 16]),
            set,
        };
        let body = payload::encode_meta(&m);
        assert_eq!(Input::from_meta_body(&body, &tag, &stk), Input::Meta(m));
        assert_eq!(
            Input::from_meta_body(&body, &[0; 32], &stk),
            Input::Invalid(NoEffect::TagMismatch)
        );
        assert_eq!(
            Input::from_meta_body(&[0xa0], &tag, &stk),
            Input::Invalid(NoEffect::Malformed)
        );
    }
}
