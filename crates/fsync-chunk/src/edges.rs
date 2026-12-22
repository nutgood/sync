//! Edge list and `edges_hash` (chunker.md C-14, spec 5.3, 10.4).

use std::collections::HashSet;

use fsync_crypto::{ctx, hash::Hasher};
use fsync_proto::ids::{ChunkId, EdgesHash};

use crate::consts::MAX_EDGES;
use crate::error::{ChunkError, ManifestError};
use crate::manifest::{Content, Manifest, SubManifest};

/// An edge list under construction: distinct IDs in first-occurrence order (C-14.1).
pub(crate) struct EdgeList {
    ids: Vec<ChunkId>,
    seen: HashSet<ChunkId>,
    /// `MAX_EDGES`; lowered only by tests.
    pub(crate) cap: usize,
}

impl Default for EdgeList {
    fn default() -> Self {
        EdgeList {
            ids: Vec::new(),
            seen: HashSet::new(),
            cap: MAX_EDGES,
        }
    }
}

impl EdgeList {
    /// Appends `id` unless already present. Fails with `TooLarge` if the list would
    /// exceed `MAX_EDGES` (C-13.2).
    pub(crate) fn push(&mut self, id: ChunkId) -> Result<(), ChunkError> {
        if self.seen.contains(&id) {
            return Ok(());
        }
        if self.ids.len() >= self.cap {
            return Err(ChunkError::TooLarge);
        }
        self.seen.insert(id);
        self.ids.push(id);
        Ok(())
    }

    pub(crate) fn into_vec(self) -> Vec<ChunkId> {
        self.ids
    }
}

/// The edge list of an object (C-14.1): `inline` gives `[]`; `chunks` gives the refs' IDs;
/// `subs` gives, per sub in order, the sub's ID then its refs' IDs. Only the first
/// occurrence of each ID is kept; the root `manifest_id` is not included. `subs` are the
/// opened sub-manifests in order (empty unless the content is `Subs`).
pub fn edge_list(m: &Manifest, subs: &[SubManifest]) -> Result<Vec<ChunkId>, ManifestError> {
    let mut e = EdgeList::default();
    let push = |e: &mut EdgeList, id| e.push(id).map_err(|_| ManifestError::Limits);
    match &m.content {
        Content::Inline(_) => {
            if !subs.is_empty() {
                return Err(ManifestError::SubStructure);
            }
        }
        Content::Chunks(refs) => {
            if !subs.is_empty() {
                return Err(ManifestError::SubStructure);
            }
            for r in refs {
                push(&mut e, r.id)?;
            }
        }
        Content::Subs(srefs) => {
            if srefs.len() != subs.len() {
                return Err(ManifestError::SubStructure);
            }
            for (sr, sm) in srefs.iter().zip(subs) {
                push(&mut e, sr.id)?;
                for r in &sm.refs {
                    push(&mut e, r.id)?;
                }
            }
        }
    }
    Ok(e.into_vec())
}

/// `edges_hash = HASH("fsync edges v1" || id_0 || ... || id_{k-1})` (C-14.2): raw
/// 32-byte IDs, no count, no CBOR. Equals `fsync_proto::ids::edges_hash`.
pub fn edges_hash(edges: &[ChunkId]) -> EdgesHash {
    let mut h = Hasher::new(ctx::EDGES);
    for id in edges {
        h.update(&id.0);
    }
    EdgesHash(h.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::manifest::tests::{fk, synth_ref};

    /// chunker.md C-14.2 / encoding.md E-8.3: the empty list hashes the context alone; the
    /// encoding equals proto's.
    #[test]
    fn edges_hash_c14_2() {
        assert_eq!(
            edges_hash(&[]).to_hex(),
            "4d8f6f59b2ce4ce6729ac2fd5e75434f94fdbaef98f5ef724e7ccad3eddb438c"
        );
        let ids: Vec<ChunkId> = (0..5).map(|i| synth_ref(i, 1).id).collect();
        assert_eq!(edges_hash(&ids), fsync_proto::ids::edges_hash(&ids));
        let mut cat = b"fsync edges v1".to_vec();
        for i in &ids {
            cat.extend_from_slice(&i.0);
        }
        assert_eq!(edges_hash(&ids).0, *blake3::hash(&cat).as_bytes());
        // Order matters.
        let mut rev = ids.clone();
        rev.reverse();
        assert_ne!(edges_hash(&rev), edges_hash(&ids));
    }

    /// chunker.md C-14.1: inline is empty; chunks dedup in first-occurrence order; subs
    /// interleave sub IDs with their refs; the root ID is not included.
    #[test]
    fn edge_list_c14_1() {
        let inline = Manifest {
            size: 1,
            media_type: None,
            content: Content::Inline(vec![1]),
        };
        assert!(edge_list(&inline, &[]).unwrap().is_empty());
        let r = |i| synth_ref(i, 10);
        let dup = Manifest {
            size: 40,
            media_type: None,
            content: Content::Chunks(vec![r(0), r(1), r(0), r(2)]),
        };
        assert_eq!(
            edge_list(&dup, &[]).unwrap(),
            vec![r(0).id, r(1).id, r(2).id]
        );
        let s0 = SubManifest {
            refs: vec![r(0), r(1)],
        };
        let s1 = SubManifest {
            refs: vec![r(1), r(2)],
        };
        let (sr0, _) = s0.seal(&fk()).unwrap();
        let (sr1, _) = s1.seal(&fk()).unwrap();
        let m = Manifest {
            size: 40,
            media_type: None,
            content: Content::Subs(vec![sr0.clone(), sr1.clone()]),
        };
        assert_eq!(
            edge_list(&m, &[s0.clone(), s1.clone()]).unwrap(),
            vec![sr0.id, r(0).id, r(1).id, sr1.id, r(2).id]
        );
        // Mismatched subs.
        assert_eq!(
            edge_list(&m, std::slice::from_ref(&s0)),
            Err(ManifestError::SubStructure)
        );
        assert_eq!(edge_list(&dup, &[s0]), Err(ManifestError::SubStructure));
        assert_eq!(edge_list(&inline, &[s1]), Err(ManifestError::SubStructure));
    }

    /// chunker.md C-13.2: the edge list is capped at MAX_EDGES (checked on append).
    #[test]
    fn edge_cap_c13_2() {
        assert_eq!(EdgeList::default().cap, MAX_EDGES);
        assert_eq!(MAX_EDGES, 16_777_216);
        let mut e = EdgeList {
            cap: 3,
            ..EdgeList::default()
        };
        for i in 0..3u8 {
            e.push(ChunkId([i; 32])).unwrap();
        }
        // A duplicate is free; a new ID beyond the cap fails.
        e.push(ChunkId([1; 32])).unwrap();
        assert_eq!(e.push(ChunkId([9; 32])), Err(ChunkError::TooLarge));
        assert_eq!(e.into_vec().len(), 3);
    }
}
