//! Errors and op outcomes (prolly-tree.md PT-7.1, PT-9.2).

/// Errors of the tree crate. A failed op condition is never an error: it is
/// [`Outcome::NoEffect`] (PT-7.1).
#[derive(Debug, thiserror::Error)]
pub enum TreeError {
    /// The Prolly tree or its page store failed (an `Integrity` inside means a page failed
    /// a PT-3.9 check).
    #[error(transparent)]
    Prolly(#[from] fsync_prolly::ProllyError),
    /// Tree content that the state invariants rule out: a malformed key or record, a
    /// missing record the invariants guarantee (PT-5.1, PT-7.1 "record lookups").
    #[error("tree integrity: {0}")]
    Integrity(&'static str),
    /// `apply` called with a position not after the previous one (PT-7.1 "Order").
    #[error("op position not increasing")]
    Order,
    /// A checkpoint does not match the state it claims (PT-8.2, PT-8.5).
    #[error("checkpoint mismatch: {0}")]
    CheckpointMismatch(&'static str),
    /// The space's policy requires a newer tree engine than this crate (spec 6.8).
    #[error("space requires tree engine version {0}")]
    UnsupportedEngine(u32),
    /// The system random number generator failed (`CheckpointRoot` nonce, PT-8.2).
    #[error("random number generator failed")]
    Random,
    /// The caller broke an API precondition (e.g. a checkpoint with unsafe documents, a
    /// rebase onto another state, a fold not at the checkpoint's position). Never a verdict
    /// about a checkpoint: a client MUST NOT object because of it.
    #[error("API misuse: {0}")]
    Usage(&'static str),
}

/// Why an op had no effect (PT-7). Deterministic: every client holding the keys reaches the
/// same reason for the same op and state. Only the state change is normative; the reason is
/// informative.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum NoEffect {
    /// `ct` failed to decrypt although the reader holds the key (PT-7.1 rule 1).
    Undecryptable,
    /// The body failed strict decoding or a field limit (PT-7.1 rule 2).
    Malformed,
    /// The envelope's `node_tag` is not `MAC(STK, node)` (PT-7.1 rule 3).
    TagMismatch,
    /// `engine_version` above the policy minimum (PT-7.1 rule 4).
    EngineVersion,
    /// `create`/`mount` of an existing node (PT-7.2).
    NodeExists,
    /// The node does not exist.
    UnknownNode,
    /// The parent does not exist (PT-7.2, PT-7.3).
    UnknownParent,
    /// The name breaks PT-5.2.
    InvalidName,
    /// `create` with kind 3 (mount) (PT-7.2).
    InvalidKind,
    /// The op cannot act on ROOT (PT-5.4).
    IsRoot,
    /// The move would make the node its own ancestor (spec 7.1, PT-7.3).
    Cycle,
    /// The ancestor walk exceeded `MAX_WALK` (PT-7.3).
    WalkLimit,
    /// `delete` of a deleted node (PT-7.4).
    AlreadyDeleted,
    /// `restore` of a node that is not deleted (PT-7.4).
    NotDeleted,
    /// The version is already a head (PT-5.5).
    DuplicateVersion,
    /// `rewrap` of a version that is not a current head (PT-7.6).
    NotAHead,
    /// `rewrap` to an epoch not after the head's (PT-7.6).
    StaleRewrap,
    /// `doc`/`snapshot` on a node that is not a document (PT-7.8).
    NotDocument,
    /// `doc` payload of another engine than the document's (PT-7.8).
    EngineMismatch,
    /// Document snapshot not covering every payload so far (PT-7.8).
    StaleSnapshot,
    /// The new record would exceed 65,536 bytes (PT-5.3).
    RecordTooLarge,
}

impl NoEffect {
    /// Stable name of the reason (test vectors, logs).
    pub fn as_str(&self) -> &'static str {
        match self {
            NoEffect::Undecryptable => "Undecryptable",
            NoEffect::Malformed => "Malformed",
            NoEffect::TagMismatch => "TagMismatch",
            NoEffect::EngineVersion => "EngineVersion",
            NoEffect::NodeExists => "NodeExists",
            NoEffect::UnknownNode => "UnknownNode",
            NoEffect::UnknownParent => "UnknownParent",
            NoEffect::InvalidName => "InvalidName",
            NoEffect::InvalidKind => "InvalidKind",
            NoEffect::IsRoot => "IsRoot",
            NoEffect::Cycle => "Cycle",
            NoEffect::WalkLimit => "WalkLimit",
            NoEffect::AlreadyDeleted => "AlreadyDeleted",
            NoEffect::NotDeleted => "NotDeleted",
            NoEffect::DuplicateVersion => "DuplicateVersion",
            NoEffect::NotAHead => "NotAHead",
            NoEffect::StaleRewrap => "StaleRewrap",
            NoEffect::NotDocument => "NotDocument",
            NoEffect::EngineMismatch => "EngineMismatch",
            NoEffect::StaleSnapshot => "StaleSnapshot",
            NoEffect::RecordTooLarge => "RecordTooLarge",
        }
    }
}

/// Result of applying one op (PT-7.1). Both outcomes advance the applied position; an op
/// that had no effect stays in the log (spec 7.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Outcome {
    /// The op was applied. Also returned for `Input::NoTreeEffect` (the tree is unchanged
    /// by design; the client acts on the op).
    Applied,
    /// The op had no effect.
    NoEffect(NoEffect),
}

impl Outcome {
    /// Stable name (`"Applied"` or the [`NoEffect`] reason).
    pub fn as_str(&self) -> &'static str {
        match self {
            Outcome::Applied => "Applied",
            Outcome::NoEffect(n) => n.as_str(),
        }
    }
}

/// A `tree` or `meta` body failed strict decoding or a field limit (PT-0.3, PT-6). Maps to
/// [`NoEffect::Malformed`].
#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
#[error("malformed payload body")]
pub struct Malformed;
