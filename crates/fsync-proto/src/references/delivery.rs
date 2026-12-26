//! Delivery commitments and scoped inclusion proofs. No reader wrap in a staged operation.
use super::*;

record! {
    /// A publisher can reuse a generation only under unchanged authority.
    Distribution {
        /// Random generation of this object lifetime.
        generation: RefId,
        /// Commitment to a single descriptor-key wrap for this revision.
        wrap: Hash32,
        /// Commitment to this generation's envelopes. Repeated so a reader
        /// never needs a historical descriptor to verify a stable edition.
        root: Hash32,
        /// True only for the first use of a fresh generation.
        rotate: bool,
        /// Owner-only recovery of the generation key.
        recovery: Bytes,
    }
}

choice! {
    /// Disjoint approval types.
    Recipient {
        /// A read-current link.
        1 => Link,
        /// An independent audience.
        2 => Direct,
    }
}

record! {
    /// Exact approval target. Every path identifies a single authority decision.
    Path {
        /// Origin of authority.
        kind: Recipient,
        /// Link or independent approval ID.
        id: RefId,
    }
}

record! {
    /// A replacement commitment after a change in the effective delivery set.
    Replacement {
        /// Target approval.
        path: Path,
        /// Object lifetime.
        object: Endpoint,
        /// Current revision.
        revision: Hash32,
        /// Current verified keyring.
        audience: Epoch,
        /// Commitment to the replacement current-only envelope.
        delivery: Hash32,
    }
}

record! {
    /// A current or generation key wrapped for exactly one authorization path.
    Envelope {
        /// Exact link or independent grant.
        path: Path,
        /// Exact destination epoch.
        audience: Epoch,
        /// Digest of the approved certificate.
        certificate: Hash32,
        /// Dedicated KEM wrap, or empty in the readable profile.
        sealed: Bytes,
    }
}

record! {
    /// An inclusion proof. No neighboring object, path or audience identifier is needed.
    Branch {
        /// Zero-based leaf position.
        index: u32,
        /// Number of leaves.
        count: u32,
        /// Neighboring hashes from the leaf toward the root.
        siblings: Vec<Hash32>,
    }
}

record! {
    /// One envelope and its proof. Current-only commitments use a single leaf.
    Opening {
        /// Committed delivery data.
        envelope: Envelope,
        /// Proof of membership in the exact signed commitment.
        branch: Branch,
    }
}

record! {
    /// Second phase of release. Each envelope is independently resumable.
    Delivery {
        /// Original library.
        library: LibraryId,
        /// Accepted mutation that committed to this material.
        operation: RefId,
        /// Statement digest at authorization.
        record: Hash32,
        /// Revision wrap matching the accepted commitment.
        wrap: Option<Bytes>,
        /// At most one path per request.
        opening: Option<Opening>,
    }
}

/// Bound the write transaction as well as the encoded request size.
pub const MAX_DELIVERY_PATHS: usize = 32;

record! {
    /// Several independently verified openings for one accepted operation.
    /// The batch is atomic and idempotent. Only the first item carries a wrap.
    DeliveryBatch {
        /// Receipt identity, optional wrap and first path.
        first:Delivery,
        /// Further paths under exactly the same signed commitment.
        additional:Vec<Opening>,
    }
}

impl Path {
    /// Deterministic delivery order, with direct and link identifiers disjoint.
    pub fn order(&self) -> (u8, RefId) {
        (self.kind as u8, self.id)
    }
}

impl Envelope {
    /// Domain-separated commitment to this path, epoch and wrap.
    pub fn digest(&self) -> Hash32 {
        committed(&self.to_cbor())
    }
}

/// Commit to delivery bytes before giving the reader material to the service.
pub fn committed(bytes: &[u8]) -> Hash32 {
    Hash32(hash::hash(ctx::REF_DELIVERY, &[bytes]))
}

/// Typed leaves are domain-separated by their caller. Internal nodes use the Sync tree.
pub fn root(leaves: &[Hash32]) -> Hash32 {
    match leaves {
        [] => Hash32(fsync_crypto::ids::merkle_empty()),
        [only] => *only,
        _ => {
            let (left, right) = leaves.split_at(split(leaves.len()));
            join(root(left), root(right))
        }
    }
}

fn split(n: usize) -> usize {
    // Largest power of two strictly smaller than n, including odd-sized final subtrees.
    1usize << (n - 1).ilog2()
}

fn join(left: Hash32, right: Hash32) -> Hash32 {
    Hash32(fsync_crypto::ids::merkle_node(&left.0, &right.0))
}

impl Branch {
    /// Build all paths together, hashing each internal node once. Siblings are
    /// appended on the way back up in the same order as `prove`.
    pub fn prove_all(leaves: &[Hash32]) -> Option<(Hash32, Vec<Self>)> {
        fn walk(leaves: &[Hash32], paths: &mut [Branch]) -> Hash32 {
            if leaves.len() <= 1 {
                return root(leaves);
            }
            let k = split(leaves.len());
            let (left, right) = paths.split_at_mut(k);
            let l = walk(&leaves[..k], left);
            let r = walk(&leaves[k..], right);
            for p in left {
                p.siblings.push(r);
            }
            for p in right {
                p.siblings.push(l);
            }
            join(l, r)
        }
        let count = u32::try_from(leaves.len()).ok()?;
        let mut paths = (0..count)
            .map(|index| Self {
                index,
                count,
                siblings: Vec::new(),
            })
            .collect::<Vec<_>>();
        Some((walk(leaves, &mut paths), paths))
    }

    /// Construct a proof for one leaf without exposing siblings' contents.
    pub fn prove(leaves: &[Hash32], index: usize) -> Option<Self> {
        let count = u32::try_from(leaves.len()).ok()?;
        leaves.get(index)?;
        let mut siblings = Vec::new();
        let (mut part, mut at) = (leaves, index);
        while part.len() > 1 {
            let (left, right) = part.split_at(split(part.len()));
            if at < left.len() {
                siblings.push(root(right));
                part = left;
            } else {
                siblings.push(root(left));
                at -= left.len();
                part = right;
            }
        }
        siblings.reverse();
        Some(Self {
            index: index as u32,
            count,
            siblings,
        })
    }

    /// Verify the exact branch and reject extra hashes, short paths and invalid indices.
    pub fn verifies(&self, leaf: Hash32, expected: Hash32) -> bool {
        if self.index >= self.count || self.siblings.len() > 32 {
            return false;
        }
        let mut at = self.index as usize;
        let mut n = self.count as usize;
        let mut left = Vec::new();
        while n > 1 {
            let k = split(n);
            left.push(at < k);
            if at < k {
                n = k;
            } else {
                n -= k;
                at -= k;
            }
        }
        if left.len() != self.siblings.len() {
            return false;
        }
        self.siblings
            .iter()
            .zip(left.into_iter().rev())
            .fold(leaf, |h, (other, first)| {
                if first {
                    join(h, *other)
                } else {
                    join(*other, h)
                }
            })
            == expected
    }
}

record! {
    /// Half-open byte range within the one authorized stored container.
    Window {
        /// First byte.
        start: u64,
        /// First byte after the response.
        end: u64,
    }
}

record! {
    /// Resolve one exact path to a current revision, independent of feed state.
    ReadCurrent {
        /// Exact library.
        library: LibraryId,
        /// Exact lifetime.
        object: Endpoint,
        /// Expected revision.
        revision: Hash32,
        /// One approval. Omit only when authorized as the owner.
        path: Option<Path>,
    }
}

record! {
    /// Proof and reader material for one path. No cross-album disclosure.
    Material {
        /// Owner-certified audience key.
        certificate: Signed,
        /// Current-only redelivery after a membership change.
        replacement: Option<Signed>,
        /// Committed envelope for this approval.
        opening: Opening,
        /// Descriptor key wrap for generation-based access.
        wrap: Option<Bytes>,
    }
}

record! {
    /// Authenticated path records for a current object. No historical object data.
    Evidence {
        /// Original add or independent grant.
        approval: Signed,
        /// Immutable disclosure for an album link.
        policy: Option<Signed>,
        /// Album lifetime and designated audience.
        collection: Option<Signed>,
        /// Current audience head.
        audience: Epoch,
        /// Absent while preparing, and in a readable space.
        material: Option<Material>,
    }
}

record! {
    /// Current-revision read. No historical lookup and no space credential.
    Current {
        /// Authenticated revision.
        revision: Signed,
        /// Omitted for owner access.
        path: Option<Evidence>,
    }
}

record! {
    /// Publisher-side durable operation. This container is never sent to the server.
    Staged {
        /// First-phase mutation without reader keys.
        operation: Signed,
        /// Second-phase wrapped descriptor key for this edition.
        wrap: Option<Bytes>,
        /// Independently resumable sealed path envelopes.
        openings: Vec<Opening>,
    }
}

record! {
    /// Owner-only delivery check for up to 64 paths at one verified cut.
    Inspection {
        /// Enrolled library.
        library: LibraryId,
        /// Expected journal position.
        cut: u64,
        /// Verified audience.
        audience: Epoch,
        /// Paths in request order.
        paths: Vec<Path>,
    }
}

record! {
    /// Advisory delivery state. This conveys no authority or key material.
    Readiness {
        /// Journal position observed.
        cut: u64,
        /// Whether all material is present for each requested path.
        ready: Vec<bool>,
    }
}
