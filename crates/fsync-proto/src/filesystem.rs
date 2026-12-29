//! Optional, server-readable filesystem spaces. These have their own typed
//! endpoints, identifiers and history. They never use the encrypted log,
//! content keys, authenticated sharing links or encrypted object store.
//! All calls require a current Sync session over a trusted TLS connection.
use serde::{Deserialize, Serialize};

/// Largest raw request or response. Larger transfers use consecutive ranges.
pub const PART: u32 = 4 * 1024 * 1024;
/// Maximum number of concurrent ranges per SDK transfer. A pipelined
/// upload may wait for up to this many parts (including its own).
pub const IN_FLIGHT: usize = 4;
/// Keep browser offsets and sizes exactly representable.
pub const MAX_SIZE: u64 = (1 << 53) - 1;
/// The root folder always has node ID zero.
pub const ROOT: u64 = 0;

/// Identifies one source while its file parts may arrive out of order.
/// Never reuse an attempt ID with different bytes.
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct UploadAttempt {
    /// First byte offset, as verified before starting this stream.
    pub start: u64,
    /// 16 random bytes encoded as 32 hex digits, unique to this attempt.
    pub id: String,
}

/// Valid configuration name and URL segment for a native space.
pub fn valid_space(s: &str) -> bool {
    (1..=64).contains(&s.len())
        && s.as_bytes()[0].is_ascii_lowercase()
        && s.bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || matches!(b, b'-' | b'_'))
}

/// Names are individual path components. Clients never send an OS path.
pub fn valid_name(name: &str) -> bool {
    !matches!(name, "." | "..")
        && (1..=255).contains(&name.len())
        && !name.contains(['/', '\\'])
        && !name.chars().any(char::is_control)
}

/// Effective access to the whole directory, granted by the operator.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Access {
    /// Read current and retained files.
    Reader,
    /// Also modify files, move to trash and restore.
    Editor,
    /// Also discard items permanently.
    Owner,
}

/// Which edits are recoverable.
#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum History {
    /// Snapshot each observed version, including externally written files.
    Full,
    /// Keep the prior version when replacing through Sync. Move deleted
    /// files directly to Trash. Never copy an existing library on import.
    #[default]
    Managed,
}

/// Space discovery. Never includes the host path or membership list.
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Space {
    /// Stable operator-assigned identifier.
    pub id: String,
    /// Display label.
    pub name: String,
    /// Access for the authenticated account.
    pub access: Access,
    /// Revision retention mode.
    pub history: History,
    /// Maximum number of prior file versions.
    pub keep: u32,
    /// Configured lifetime of directly deleted items, if any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trash_days: Option<u32>,
}

/// No special files or symlinks are exposed.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    /// Ordinary regular file.
    File,
    /// Ordinary directory.
    Folder,
}

/// Conditional target. Re-read on conflict, never blindly retry with a new revision.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Target {
    /// Server-issued stable node ID.
    pub node: u64,
    /// Last observed mutation of that node.
    pub revision: u64,
}

/// An ordinary file or directory. File names and contents are server-readable.
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    /// Stable ID of this indexed node.
    pub node: u64,
    /// Parent folder ID. Root is 0.
    pub parent: u64,
    /// Single file name.
    pub name: String,
    /// File or folder.
    pub kind: Kind,
    /// Compare-and-swap revision for mutation and read requests.
    pub revision: u64,
    /// Most recent content revision, unchanged on rename.
    pub version: u64,
    /// Bytes of ordinary data, zero for folders.
    pub size: u64,
    /// Filesystem modification time in Unix milliseconds.
    pub modified: i64,
    /// Time the item was removed from the live tree, if deleted.
    pub deleted: Option<i64>,
    /// Has a retained copy that can be restored after removal.
    pub recoverable: bool,
}
impl Entry {
    /// Conditional reference to this exact entry.
    pub fn target(&self) -> Target {
        Target {
            node: self.node,
            revision: self.revision,
        }
    }
}

/// A retained content version. It is independent of renames.
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub struct Version {
    /// Content revision.
    pub version: u64,
    /// Version size in bytes.
    pub size: u64,
    /// Original modification time.
    pub modified: i64,
}

/// A committed mutation. Clients may refresh both affected directories or
/// re-list from scratch when a change cursor has expired.
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Change {
    /// Monotonic per-space cursor.
    pub revision: u64,
    /// Affected node.
    pub node: u64,
    /// Original parent, absent for a create.
    pub from: Option<u64>,
    /// Updated parent, absent for a deletion.
    pub to: Option<u64>,
    /// The node was removed from Trash permanently.
    pub purged: bool,
}

/// A bounded read. A missing version means current contents. All requests
/// in the same download must refer to the same observed target.
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Read {
    /// Node and revision.
    pub target: Target,
    /// Optional retained content version.
    pub version: Option<u64>,
    /// Zero-based byte offset.
    pub offset: u64,
    /// Exact number of bytes to read, at most [PART].
    pub length: u32,
}

/// Read-only preflight for a legacy library. Blockers cannot be carried
/// into a normal space by attaching the live directory alone.
#[derive(Clone, Debug, Default, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct MigrationReview {
    /// Visible regular files.
    pub files: u64,
    /// Visible directories excluding the root.
    pub folders: u64,
    /// Logical size of visible files.
    pub bytes: u64,
    /// Explicit read-only grants.
    pub readers: u64,
    /// Explicit write grants.
    pub editors: u64,
    /// Retained prior versions, excluding current file snapshots.
    pub versions: u64,
    /// Top-level entries in Trash.
    pub trash: u64,
    /// Pending uploads across all devices.
    pub uploads: u64,
    /// Recovery, deferred cleanup and capture work.
    pub pending: u64,
    /// Items excluded from the current library, including ignored directories.
    pub ignored: u64,
    /// Unrepresentable files or names.
    pub unsupported: u64,
    /// Listing and catalog disagree. Wait for reconciliation.
    pub changed: bool,
}

impl MigrationReview {
    /// A clean result still requires a backup and an explicit import.
    pub fn blocked(&self) -> bool {
        self.changed
            || [
                self.readers,
                self.editors,
                self.versions,
                self.trash,
                self.uploads,
                self.pending,
                self.ignored,
                self.unsupported,
            ]
            .into_iter()
            .any(|n| n != 0)
    }
}

/// Storage accounting for the owner. Sizes describe logical bytes. Available
/// capacity also depends on the mount, snapshots and other applications.
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct Usage {
    /// Number of indexed files in the live tree.
    pub files: u64,
    /// Bytes of indexed files in the live tree.
    pub bytes: u64,
    /// Number of directly deleted items.
    pub trash_items: u64,
    /// File bytes held by physical Trash roots, including their children.
    pub trash_bytes: u64,
    /// Remove Trash after this many days. None disables automatic purging.
    pub trash_days: Option<u32>,
    /// Retained copies, including the current version in full mode.
    pub history_bytes: u64,
    /// Configured logical quota for version copies.
    pub max_history_bytes: Option<u64>,
    /// Current files awaiting a full-history snapshot.
    pub pending_files: u64,
    /// Bytes reserved for unfinished uploads.
    pub staged_bytes: u64,
    /// Reservation ceiling shared by the space.
    pub max_staged_bytes: u64,
    /// Bytes currently available on the backing filesystem.
    pub available_bytes: u64,
    /// Headroom reserved for other users of the filesystem.
    pub min_free_bytes: u64,
    /// Private entries awaiting a retry of recovery or cleanup.
    pub deferred: u64,
}

/// Unfinished upload owned by the requesting device.
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct PendingUpload {
    /// Device-bound handle.
    pub upload: String,
    /// Original destination.
    pub parent: u64,
    /// Original file name.
    pub name: String,
    /// Reserved total bytes.
    pub size: u64,
    /// Durably received prefix length.
    pub offset: u64,
    /// Reservation expiry as Unix milliseconds.
    pub expires: i64,
    /// Conditional replacement, if requested.
    pub replace: Option<Target>,
    /// Requested modification time, if supplied.
    pub modified: Option<i64>,
}

/// A sample of entries omitted by a directory scan.
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
pub struct Skipped {
    /// One path component, never the configured host path.
    pub name: String,
    /// Why this name was skipped.
    pub reason: SkipReason,
}

/// Classification for a skipped entry.
#[derive(Clone, Copy, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(rename_all = "camelCase")]
pub enum SkipReason {
    /// Excluded by the operator's ignore patterns.
    Ignored,
    /// Symlink, special file, hard link, nested mount or oversize file.
    Unsupported,
    /// Busy, changed during enumeration, or could not be read.
    Unavailable,
}

/// Authenticated metadata actions. All node numbers are scoped to the
/// selected space. A conflict leaves the request unapplied or recoverable.
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(tag = "op", rename_all = "camelCase", deny_unknown_fields)]
pub enum Action {
    /// Report blockers to importing this library as a native space. Owner
    /// only. Repeat while the reply says that the check is running.
    ReviewMigration,
    /// Request storage and retention information. Owner only.
    Usage,
    /// List incomplete upload reservations for this device.
    Uploads,
    /// Read one page ordered by stable node number.
    List {
        /// Folder to scan, ignored for Trash.
        #[serde(default)]
        parent: u64,
        /// List directly deleted entries.
        #[serde(default)]
        trash: bool,
        /// Exclusive node cursor.
        #[serde(default)]
        after: u64,
    },
    /// Read changes after a cursor. Older cursors may require a re-list.
    Changes {
        /// Last processed change.
        after: u64,
    },
    /// Return all retained versions, newest first.
    Versions {
        /// Current view of the node.
        target: Target,
    },
    /// Create a new directory exclusively.
    Mkdir {
        /// Existing parent node.
        parent: u64,
        /// Single component.
        name: String,
    },
    /// Move or rename an existing entry without overwriting another.
    Move {
        /// Source at the observed revision.
        target: Target,
        /// Destination parent.
        parent: u64,
        /// New name.
        name: String,
    },
    /// Remove a file or folder, retaining its observed versions.
    Delete {
        /// Observed revision.
        target: Target,
    },
    /// Restore from Trash or copy an old revision over the current file.
    Restore {
        /// Observed revision.
        target: Target,
        /// Historical content, or the last version for Trash.
        version: Option<u64>,
        /// Choose a new parent for a removed item.
        parent: Option<u64>,
        /// Choose a new name if the original is taken.
        name: Option<String>,
    },
    /// Permanently discard a removed item, owner only.
    Purge {
        /// The exact deleted entry.
        target: Target,
    },
    /// Discard exactly the items seen in a Trash listing, owner only. A
    /// later deletion causes a conflict. Changes outside Trash do not.
    EmptyTrash {
        /// Space cursor returned by the first page of the Trash listing.
        revision: u64,
    },
    /// Create a private staging file, bound to the issuing account and device.
    Begin {
        /// Destination folder.
        parent: u64,
        /// File name, never a path.
        name: String,
        /// Declared length.
        size: u64,
        /// Original modification time in Unix milliseconds, when known.
        modified: Option<i64>,
        /// Required for a replacement. Omit for an exclusive create.
        replace: Option<Target>,
    },
    /// Get the byte offset for retrying an interrupted upload.
    UploadStatus {
        /// Opaque handle returned by Begin.
        upload: String,
    },
    /// Verify a reselected local file against an unfinished upload. The
    /// last block ends at the current durable offset, even when not aligned.
    UploadChecksums {
        /// Opaque handle returned by Begin.
        upload: String,
        /// Start of a block aligned to PART.
        offset: u64,
        /// Expected current durable prefix length from Uploads.
        through: u64,
    },
    /// Publish an upload. A rejected conditional replace leaves the upload
    /// staged so the caller can rescue it by choosing a different file name.
    Finish {
        /// Opaque handle returned by Begin.
        upload: String,
        /// Optional new name for an exclusive conflict copy.
        #[serde(rename = "copyAs")]
        copy_as: Option<String>,
    },
    /// Abandon the calling device's unfinished upload.
    Cancel {
        /// Opaque handle returned by Begin.
        upload: String,
    },
}

impl Action {
    /// Whether to attach a device-scoped idempotency key for safe replay.
    pub fn mutates(&self) -> bool {
        !matches!(
            self,
            Self::List { .. }
                | Self::Changes { .. }
                | Self::Versions { .. }
                | Self::UploadStatus { .. }
                | Self::UploadChecksums { .. }
                | Self::Uploads
                | Self::ReviewMigration
                | Self::Usage
        )
    }
}

/// Response to an authenticated native metadata action or part upload.
#[derive(Clone, Debug, Deserialize, Serialize, Eq, PartialEq)]
#[serde(tag = "kind", rename_all = "camelCase")]
pub enum Reply {
    /// Library migration preflight. Never includes paths or account IDs.
    Migration {
        /// Summary from the active library.
        review: MigrationReview,
        /// Whether a directory-only import would strand data or access.
        blocked: bool,
        /// The check is still walking the library. The totals are partial.
        /// Send the same action again for the result.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        running: bool,
    },
    /// Storage statistics visible to the owner.
    Usage {
        /// Usage and limits for this space.
        usage: Usage,
    },
    /// Resumable uploads for the calling device.
    Uploads {
        /// Active uploads, soonest expiry first.
        uploads: Vec<PendingUpload>,
    },
    /// A folder page.
    Page {
        /// Space change cursor.
        revision: u64,
        /// Last change to this listing alone. Pages with the same scope
        /// belong to one snapshot, even while other folders change. Older
        /// servers omit it, so compare `revision` instead.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        scope: Option<u64>,
        /// Visible items.
        entries: Vec<Entry>,
        /// Exclusive cursor for the next page.
        next: Option<u64>,
        /// Entries skipped because they were not safe, ordinary files.
        skipped: u64,
        /// At most 32 supported names skipped on the first page.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        notices: Vec<Skipped>,
    },
    /// A page of invalidations in commit order.
    Changes {
        /// Latest revision included.
        revision: u64,
        /// Read again for the remaining changes.
        more: bool,
        /// The requested cursor predates the available history.
        reset: bool,
        /// Changes since the previous cursor.
        changes: Vec<Change>,
    },
    /// Available historical bytes.
    Versions {
        /// Retained versions.
        versions: Vec<Version>,
    },
    /// Resulting entry.
    Entry {
        /// Refreshed metadata.
        entry: Entry,
    },
    /// Handle and next resumable offset.
    Upload {
        /// Upload ID. Authority also requires the original session identity.
        upload: String,
        /// Persisted prefix length.
        offset: u64,
    },
    /// Checksums for validating a durable prefix after a browser restart.
    Checksums {
        /// Up to 16 SHA-256 digests in lowercase hex. Each covers a
        /// consecutive PART-byte block, except for the last short block.
        checksums: Vec<String>,
    },
    /// Completed action with no entry.
    Done,
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ordinary_paths_are_not_part_of_the_protocol() {
        for name in ["", ".", "..", "/a", "a/b", "a\\b", "a\0b", "two\nlines"] {
            assert!(!valid_name(name));
        }
        assert!(valid_name("潮汐 2026.jpg"));
        assert!(valid_name(".hidden"));
        assert!(valid_space("photos-2"));
        for bad in ["-no", "..", "private/file", "%2f", "One", ""] {
            assert!(!valid_space(bad));
        }
    }
    #[test]
    fn typed_actions_reject_unknown_mutation_fields() {
        let create = r#"{"op":"begin","parent":0,"name":"picture.jpg","size":1048576}"#;
        assert!(matches!(
            serde_json::from_str::<Action>(create),
            Ok(Action::Begin { replace: None, .. })
        ));
        let typo =
            r#"{"op":"begin","parent":0,"name":"picture.jpg","size":1048576,"overwrite":true}"#;
        assert!(serde_json::from_str::<Action>(typo).is_err());
        let finish = r#"{"op":"finish","upload":"abc","copyAs":"picture (copy).jpg"}"#;
        assert_eq!(
            serde_json::from_str::<Action>(finish).unwrap(),
            Action::Finish {
                upload: "abc".to_owned(),
                copy_as: Some("picture (copy).jpg".to_owned())
            }
        );
    }
}
