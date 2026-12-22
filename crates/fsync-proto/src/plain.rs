//! The server's view of an op's `plain` fields (E-21.4; server.md S-18 P-5).

use crate::codec::DecodeError;
use crate::ids::{EdgesHash, ManifestId, NodeTag, SpaceId, VersionId};
use crate::op::{OpEnvelope, OpKind, OpPlain};

/// Exactly the server-visible fields of E-8.1.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlainInfo {
    /// Kind.
    pub kind: OpKind,
    /// Node tag.
    pub node_tag: NodeTag,
    /// Epoch.
    pub epoch: u32,
    /// `version`, `rewrap`, `tombstone`, `moved`.
    pub version_id: Option<VersionId>,
    /// `version`, `tombstone`, `moved` (sorted).
    pub parents: Vec<VersionId>,
    /// `version`: its manifest and `edges_hash`.
    pub manifest: Option<(ManifestId, EdgesHash)>,
    /// `snapshot`, `view`: other manifest references.
    pub other_manifest_refs: Vec<(ManifestId, EdgesHash)>,
    /// `mount`.
    pub child_space: Option<SpaceId>,
    /// `objection`: keyring index of the disputed checkpoint.
    pub checkpoint_n: Option<u32>,
}

/// Extracts the server-visible fields. Envelopes are validated when decoded (E-2.9), so
/// this cannot fail for a decoded envelope; the `Result` keeps the E-21.4 signature.
pub fn server_view(op: &OpEnvelope) -> Result<PlainInfo, DecodeError> {
    let mut v = PlainInfo {
        kind: op.kind(),
        node_tag: op.node_tag,
        epoch: op.epoch,
        version_id: op.plain.version_id(),
        parents: Vec::new(),
        manifest: None,
        other_manifest_refs: Vec::new(),
        child_space: None,
        checkpoint_n: None,
    };
    match &op.plain {
        OpPlain::Version(p) => {
            v.parents = p.parents.clone();
            v.manifest = Some((p.manifest_id, p.edges_hash));
        }
        OpPlain::Tombstone(p) => v.parents = p.parents.clone(),
        OpPlain::Moved(p) => v.parents = p.parents.clone(),
        OpPlain::View(p) => v.other_manifest_refs.push((p.manifest_id, p.edges_hash)),
        OpPlain::Snapshot(p) => v.other_manifest_refs.push((p.manifest_id, p.edges_hash)),
        OpPlain::Mount(p) => v.child_space = Some(p.child_space),
        OpPlain::Objection(p) => v.checkpoint_n = Some(p.checkpoint_n),
        OpPlain::Rewrap(_) | OpPlain::Meta | OpPlain::Tree | OpPlain::Doc => {}
    }
    Ok(v)
}
