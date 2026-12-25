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
        /// Root or transitive member of this revision only.
        chunk: crate::ids::ChunkId,
    }
}
