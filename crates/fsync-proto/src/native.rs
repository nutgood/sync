//! Optional publication of regular space contents for external readers.
//! Neither pool credentials nor a host path is part of the client contract.
use crate::{
    Confidentiality,
    ids::{AccountId, SpaceId},
    json::B64,
};
use serde::{Deserialize, Serialize};

/// Operator-selected projection of the durable object store.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Layout {
    /// Immutable chunks and manifests, with no public tree.
    #[default]
    Managed,
    /// A second, independently readable representation of each live file.
    Native,
}

/// Native publication is tracked separately from a successful Sync commit.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Publication {
    /// There is no external projection.
    Managed,
    /// The owner needs to grant access to the external writer.
    AwaitingApproval,
    /// A newer revision exists or a scan has yet to complete.
    Pending,
    /// All regular files at this head were reconciled.
    Published,
    /// External access has been paused.
    Paused,
    /// The last attempt was unsuccessful. A retry is scheduled.
    Failed,
}

/// The operator's limit or the owner's signed grant for one imported root.
/// The server suspends a grant that exceeds its limit.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServerAccess {
    /// Disabled. Imports are private by default.
    #[default]
    Off,
    /// Everyone with an enrolled personal device may read.
    Reader,
    /// People may also sign their own edits.
    Writer,
}

impl ServerAccess {
    /// The corresponding keyring role. Never grants administrative access.
    pub fn role(self) -> Option<crate::keyring::Role> {
        use crate::keyring::Role;
        match self {
            Self::Off => None,
            Self::Reader => Some(Role::Reader),
            Self::Writer => Some(Role::Writer),
        }
    }

    /// Interpret only roles supported by server sharing.
    pub fn for_role(role: crate::keyring::Role) -> Option<Self> {
        use crate::keyring::Role;
        match role {
            Role::Reader => Some(Self::Reader),
            Role::Writer => Some(Self::Writer),
            _ => None,
        }
    }
}

/// Sharing of an approved native import, separate from its publication.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerSharing {
    /// Operator limit. Setting a limit never grants access by itself.
    pub limit: ServerAccess,
    /// Current owner-signed grant, including a suspended grant.
    pub access: ServerAccess,
    /// Whether the caller can sign a grant or revoke one.
    pub can_manage: bool,
}

/// The public recipient of a single server grant. This is not a bearer.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ServerRecipient {
    /// Imported space.
    pub space_id: SpaceId,
    /// Fresh KEM public key. Its digest must match the signed member record.
    pub public: B64,
}

/// Device-specific delivery of the dedicated audience key.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ServerGrant {
    /// Key ID of the owner-signed server member.
    pub key_id: crate::ids::KeyId,
    /// Sealed to the session device and bound to this account, space and grant.
    pub wrapped: B64,
}

/// One item which could not sync. It stays unchanged on both sides, and
/// everything else in the space continues.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageIssue {
    /// Relative path. Characters that a path can't hold are escaped, and
    /// only the end of a very long path is kept.
    pub path: String,
    /// What the owner or operator can do about it.
    pub reason: String,
}

/// Information available to authenticated members of a space.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct StorageStatus {
    /// Space this status describes.
    pub space_id: SpaceId,
    /// Profile from the space genesis.
    pub confidentiality: Confidentiality,
    /// Physical layout.
    pub layout: Layout,
    /// Last durable log sequence.
    pub head: u64,
    /// Last sequence known to be fully visible externally. Kept while a
    /// later check waits for some items.
    pub published: Option<u64>,
    /// Wall clock of last completed external check, in Unix milliseconds.
    pub checked_ms: Option<u64>,
    /// Current projection state.
    pub state: Publication,
    /// A safe diagnostic, without any file name or host secret.
    pub reason: Option<String>,
    /// The explicit writer for native plaintext.
    pub writer: Option<AccountId>,
    /// The caller owns the space and can approve access to a plaintext tree.
    pub can_activate: bool,
    /// Operator's label for an existing tree. Only the primary owner
    /// receives this field, and only before approving the initial import.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import: Option<String>,
    /// True once this space is bound to an operator's existing folder.
    /// Members may not promote its items to separate child spaces.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub imported: bool,
    /// Present for an imported root after its first successful publication.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub server_sharing: Option<ServerSharing>,
    /// Items that need attention, up to a server limit. These are file
    /// names, so only the owner and the operator receive them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub issues: Vec<StorageIssue>,
    /// All affected items, including those left out of `issues`.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub issue_count: u64,
}

fn is_zero(n: &u64) -> bool {
    *n == 0
}

/// A read-only listing, bound to the exact source, space and entry revisions.
/// The ticket carries no authority without the owner's authenticated grant.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ImportPlan {
    /// Destination.
    pub space_id: SpaceId,
    /// Public display label supplied by the operator.
    pub name: String,
    /// Regular files to add.
    pub files: u64,
    /// Directories to add, excluding the root.
    pub folders: u64,
    /// Total size of regular files in bytes.
    pub bytes: u64,
    /// Opaque identifier of the reviewed listing.
    pub ticket: String,
}

/// A check that finishes within this time is repeated right before approval,
/// so that a stale dialog cannot register a writer. A slower one is not. The
/// server always compares the reviewed listing again before importing.
pub const QUICK_REVIEW_MS: u64 = 10_000;

/// Progress of the read-only check behind an [`ImportPlan`]. It runs on the
/// server and continues without the client that started it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportReview {
    /// Destination.
    pub space_id: SpaceId,
    /// Public display label supplied by the operator.
    pub name: String,
    /// Identifies this run, so that a late request cannot stop another one.
    pub id: String,
    /// Whether the check still runs, and how it ended.
    pub state: ReviewState,
    /// Regular files found so far.
    pub files: u64,
    /// Directories found so far, excluding the root.
    pub folders: u64,
    /// Total size of the files found so far in bytes.
    pub bytes: u64,
    /// Items the import leaves out, by the rule that matched. A folder
    /// counts once with everything inside it. These never contain a path.
    #[serde(default)]
    pub skipped: Vec<SkippedItems>,
    /// Time from the start to the latest sign of progress.
    pub elapsed_ms: u64,
    /// Present once the check is ready. Approve exactly this plan.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub plan: Option<ImportPlan>,
    /// Why the check failed or, while it runs, why it had to start over.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

/// State of an import check.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReviewState {
    /// Listing the source.
    Running,
    /// The server running it stopped or lost its database. Start it again.
    Interrupted,
    /// Complete. The plan can be approved.
    Ready,
    /// The source cannot be imported in its current state.
    Failed,
    /// Stopped on request.
    Cancelled,
}

/// Items with a name that belongs to a NAS or a desktop program.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SkippedItems {
    /// The fixed name or pattern, such as `@eaDir` or `.nfs*`.
    pub name: String,
    /// Matching files and folders.
    pub count: u64,
}

/// Controls the check of an offered source. No variant changes any file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "action", rename_all = "snake_case", deny_unknown_fields)]
pub enum ReviewCommand {
    /// Join a running check or start one. A recent result of a slow check
    /// is returned as it is.
    Start,
    /// Join a running check or discard the last result and start again.
    Restart,
    /// Stop a check, by its ID.
    Cancel {
        /// [`ImportReview::id`].
        id: String,
    },
}

/// Public part of a dedicated service identity. Never a private key or a session.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PublisherOffer {
    /// Opaque placement revision. An in-flight approval cannot authorize
    /// publication on a different disk or bucket after a pool move.
    pub placement: u64,
    /// Requested space.
    pub space_id: SpaceId,
    /// Self-signed machine registration.
    pub registration: B64,
}

/// The owner has made a direct grant for this particular writer.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Activate {
    /// Opaque placement revision. An in-flight approval cannot authorize
    /// publication on a different disk or bucket after a pool move.
    pub placement: u64,
    /// Must match both the prepared registration and the space's keyring.
    pub writer: AccountId,
    /// Required for existing data and forbidden for an ordinary empty root.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import: Option<ImportPlan>,
}

/// A current encrypted file. Both values are already part of the signed
/// log envelope. Names, node IDs, hierarchy and keys remain with members.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProtectedFile {
    /// Opaque space-scoped file tag.
    pub tag: crate::ids::NodeTag,
    /// Winner of the verified version DAG at this head.
    pub version: crate::ids::VersionId,
}

/// A sorted page of the live file set at a verified encrypted head.
/// The server checks these references against the existing version index.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Inventory {
    /// Log sequence.
    pub seq: u64,
    /// Head digest. An obsolete page cannot replace a newer listing.
    pub head: crate::ids::Head,
    /// Last tag on the preceding page. Absent on the first page.
    pub after: Option<crate::ids::NodeTag>,
    /// The final page makes the inventory eligible for publication.
    pub complete: bool,
    /// Entries in ascending tag order.
    pub files: Vec<ProtectedFile>,
}

/// Maximum entries per transaction.
pub const PAGE: usize = 256;

/// Magic and format version of an encrypted native file. The header is
/// followed by the space ID, node tag, version ID, manifest ID and a sequence
/// of (chunk ID, u32 big-endian length, unmodified sealed container) records.
pub const MAGIC: &[u8; 8] = b"FSYNCN1\0";
