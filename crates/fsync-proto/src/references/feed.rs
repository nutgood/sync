//! Library-wide feed and reader-scoped coverage statements.
use super::*;

record! {
    /// Owner-only lookup after losing a publisher or enrollment receipt.
    Locate {
        /// Source of the library. An album space cannot recover its source.
        source: SpaceId,
        /// Supported feature version.
        minimum: u16,
    }
}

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

choice! {
    /// Operations for the subscriber, each bounded to the advertised cut.
    FeedKind {
        /// Reauthorize the projection before use. Omission is never a source tombstone.
        1 => Snapshot,
        /// Complete replacements of changed current content for an unchanged policy.
        2 => Delta,
        /// The subscription is already at this cut and publication position.
        3 => Idle,
        /// One complete, consecutive set of new links into existing collections.
        /// Requires explicit negotiation on this request.
        4 => AddedLinks,
    }
}

record! {
    /// Current reader-visible audience and optional signed-root witness.
    Membership {
        /// Current keyring head.
        audience: Epoch,
        /// Only available for a complete audience projection.
        proof: Option<Scope>,
    }
}

record! {
    /// One authorized path. The first such path to an object carries its revision.
    FeedPath {
        /// Object in the referenced lifetime.
        object: Endpoint,
        /// Canonical current head.
        revision: Hash32,
        /// Omitted only after delivery within this window.
        item: Option<Signed>,
        /// Exact signed link or direct grant.
        approval: Signed,
        /// Signed declaration of a granting relation.
        policy: Option<Signed>,
        /// Newest signed annotation if it supersedes the link.
        attributes: Option<Signed>,
        /// Current authorized path.
        audience: Epoch,
        /// Scoped opening, absent for readable or preparing paths.
        material: Option<Material>,
    }
}

variants! {
    /// Length-delimited FS-CBOR. Records for other audiences must be omitted.
    Frame {
        /// Authorize one current audience.
        1 => Audience(Membership),
        /// Signed collection, including an empty collection.
        2 => Collection(Bytes),
        /// Encoded FeedPath.
        3 => Path(Bytes),
        /// Encoded [RepeatedPath]. Requires an explicit [FollowWithReferences] request.
        4 => Repeated(Bytes),
    }
}

record! {
    /// One part of a consistent logical window. The cursor is never an authorization.
    Page {
        /// Library bound to the request.
        library: LibraryId,
        /// Replacement, delta or idle.
        kind: FeedKind,
        /// Zero-based page index to detect gaps and replay.
        part: u32,
        /// Previously completed cut for a delta.
        base: u64,
        /// Last event included.
        cut: u64,
        /// Last envelope or checkpoint proof publication included.
        published: u64,
        /// Current control head.
        policy: Head,
        /// Owner checkpoint supplied on the first page if current.
        checkpoint: Option<Signed>,
        /// Authorized records only.
        frames: Vec<Frame>,
        /// Last page with no remaining reconciliation. Only this exposes a view.
        done: bool,
        /// Scan ended after the content moved. Follow the cursor through
        /// the closing delta before exposing any of these rows.
        catch_up: bool,
        /// Continuation bound to the session principal and subscription.
        cursor: Bytes,
    }
}

record! {
    /// A cursor may be acknowledged repeatedly, including after a lost response.
    Acknowledged {
        /// Window cut.
        cut: u64,
        /// Acknowledged part.
        part: u32,
    }
}

record! {
    /// Recover the membership evidence of a closed audience, as the library owner.
    Archive {
        /// Source library.
        library: LibraryId,
        /// Closed audience, never the source.
        space: SpaceId,
        /// Next entry index.
        start: u32,
    }
}

record! {
    /// Historical signed keyring entries. These cannot authorize a read.
    EvidencePage {
        /// Last active access head.
        last: Epoch,
        /// Contiguous prefix starting at the requested index.
        entries: Vec<Bytes>,
    }
}
