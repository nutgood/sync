//! Library-wide feed and reader-scoped coverage statements.
use super::*;

record! {
    /// Owner-signed commitments to both authenticated maps at one cut.
    Checkpoint {
        /// Last covered event.
        cut: u64,
        /// Root of collection-to-live-link sets, grouped by audience.
        collections: Hash32,
        /// Root of the corresponding distinct current object heads.
        objects: Hash32,
    }
}

record! {
    /// A filtered audience proof. No names or foreign audiences are disclosed.
    Scope {
        /// Current audience verified by this reader.
        audience: Epoch,
        /// Commitment to its collection, policy and live relationship sets.
        sets: Branch,
        /// Commitment to the corresponding object heads.
        heads: Branch,
    }
}

record! {
    /// One library subscription, including every enrolled audience of the reader.
    Follow {
        /// Subscription identity.
        library: LibraryId,
        /// Client protocol capability.
        minimum: u16,
        /// Optional restriction to a particular collection.
        filter: Option<RefId>,
        /// Untrusted opaque continuation, never a source of authority.
        cursor: Option<Bytes>,
        /// Maximum encoded response size.
        budget: u32,
    }
}

record! {
    /// Confirm durable application of the page.
    Acknowledge {
        /// Target library.
        library: LibraryId,
        /// Server checkpoint token.
        cursor: Bytes,
    }
}

record! {
    /// Request for one current payload container. Does not authorize another read.
    Fetch {
        /// Exact library.
        library: LibraryId,
        /// Exact object lifetime.
        object: Endpoint,
        /// Exact revision observed by the caller.
        revision: Hash32,
        /// Exact live path. Only the owner may omit this.
        path: Option<Path>,
        /// Intervening submanifests between the root and requested container.
        via: Vec<ManifestId>,
        /// Optional half-open byte window of the stored container.
        range: Option<Window>,
        /// Root or transitive member of this revision only.
        chunk: crate::ids::ChunkId,
    }
}

variants! {
    /// One committed event, returned in full only to the library owner.
    Change {
        /// Canonical signed action, including both approval scopes where needed.
        1 => Operation(Bytes),
        /// Authenticated keyring change, independently verified against Sync.
        2 => Keyring(Epoch),
        /// Terminal origin or audience deletion.
        3 => Closed(SpaceId),
    }
}

record! {
    /// Owner-only history request. The first event follows the given cut.
    History {
        /// Target library.
        library: LibraryId,
        /// Last event already applied.
        after: u64,
        /// Maximum encoded response bytes.
        budget: u32,
    }
}

record! {
    /// Owner-only page at a consistent cut.
    Journal {
        /// Maximum change number visible at the time of the read.
        cut: u64,
        /// Corresponding policy head.
        policy: Head,
        /// Ordered events starting immediately after the requested cut.
        changes: Vec<Change>,
    }
}

impl Change {
    /// The control-log input for a verified terminal space deletion.
    pub fn closed_digest(space: SpaceId) -> Hash32 {
        Hash32(hash::hash(ctx::REF_RECORD, &[b"closed", space.as_ref()]))
    }
}
