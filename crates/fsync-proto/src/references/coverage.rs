//! Canonical commitments for the current-read projection. A leaf commits to a
//! complete audience, including empty collections. Index-only relations never
//! grant a read and are deliberately outside these two maps.
use super::*;
use std::collections::BTreeMap;

record! {
    /// Publish filtered witnesses to an already committed checkpoint.
    Attest {
        /// Library in the signed statement.
        library: LibraryId,
        /// Event containing the checkpoint statement.
        cut: u64,
        /// Digest of that statement.
        record: Hash32,
        /// Paths only. The owner and reader compute the covered hashes independently.
        scopes: Vec<Scope>,
    }
}

/// Incremental input to one audience leaf. Keys have a deterministic order
/// independent of the server's choice of page boundaries or traversal order.
#[derive(Default)]
pub struct Coverage {
    sets: BTreeMap<(u8, RefId), Hash32>,
    heads: BTreeMap<RefId, Hash32>,
}

fn leaf(tag: &[u8], id: RefId, hashes: &[Hash32]) -> Hash32 {
    let body: Vec<_> = hashes.iter().flat_map(|h| h.0).collect();
    Hash32(hash::hash(ctx::REF_COVERAGE, &[tag, id.as_ref(), &body]))
}

impl Coverage {
    /// Bind a collection, including one with no current links.
    pub fn collection(&mut self, id: RefId, signed: Hash32) -> bool {
        self.sets
            .insert((0, id), leaf(b"album", id, &[signed]))
            .is_none()
    }
    /// Bind one approved link, its immutable declaration and latest caption.
    pub fn link(&mut self, id: RefId, signed: Hash32, policy: Hash32, attributes: Hash32) -> bool {
        self.sets
            .insert((1, id), leaf(b"link", id, &[signed, policy, attributes]))
            .is_none()
    }
    /// Bind one independent grant.
    pub fn direct(&mut self, id: RefId, signed: Hash32) -> bool {
        self.sets
            .insert((2, id), leaf(b"direct", id, &[signed]))
            .is_none()
    }
    /// Include the distinct current heads. A repeated object must agree.
    pub fn object(&mut self, id: RefId, signed: Hash32) -> bool {
        let h = leaf(b"object", id, &[signed]);
        self.heads.insert(id, h).is_none_or(|old| old == h)
    }

    fn commitments(&self, audience: &Epoch) -> (Hash32, Hash32) {
        let head = audience.digest();
        let bind = |tag: &[u8], values: Vec<Hash32>| {
            Hash32(hash::hash(
                ctx::REF_COVERAGE,
                &[
                    tag,
                    head.as_ref(),
                    &(values.len() as u64).to_be_bytes(),
                    root(&values).as_ref(),
                ],
            ))
        };
        (
            bind(b"sets", self.sets.values().copied().collect()),
            bind(b"heads", self.heads.values().copied().collect()),
        )
    }

    /// Produce one pair of proofs per audience, in space ID order. Both the
    /// cut and the library are bound by the enclosing signed statement.
    pub fn checkpoint(
        cut: u64,
        inputs: impl IntoIterator<Item = (Epoch, Self)>,
    ) -> Option<(Checkpoint, Vec<Scope>)> {
        let mut grouped = BTreeMap::new();
        for (epoch, items) in inputs {
            let pair = items.commitments(&epoch);
            if grouped.insert(epoch.space, (epoch, pair)).is_some() {
                return None;
            }
        }
        let (sets, heads): (Vec<_>, Vec<_>) = grouped.values().map(|(_, pair)| *pair).unzip();
        let (collections, sets) = Branch::prove_all(&sets)?;
        let (objects, heads) = Branch::prove_all(&heads)?;
        let proofs = grouped
            .into_values()
            .zip(sets)
            .zip(heads)
            .map(|(((audience, _), sets), heads)| Scope {
                audience,
                sets,
                heads,
            })
            .collect();
        Some((
            Checkpoint {
                cut,
                collections,
                objects,
            },
            proofs,
        ))
    }

    /// Verify a complete projected audience. Callers must first authenticate
    /// the checkpoint signer and pin both the cut and the actual keyring head.
    pub fn verifies(&self, expected: &Epoch, proof: &Scope, checkpoint: &Checkpoint) -> bool {
        let (sets, heads) = self.commitments(expected);
        proof.audience == *expected
            && proof.sets.index == proof.heads.index
            && proof.sets.count == proof.heads.count
            && proof.sets.verifies(sets, checkpoint.collections)
            && proof.heads.verifies(heads, checkpoint.objects)
    }
}
