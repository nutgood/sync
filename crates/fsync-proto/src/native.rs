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
    /// Last sequence known to be fully visible externally.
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
}

/// Public part of a dedicated service identity. Never a private key or a session.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct PublisherOffer {
    /// Requested space.
    pub space_id: SpaceId,
    /// Self-signed machine registration.
    pub registration: B64,
}

/// The owner has made a direct grant for this particular writer.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Activate {
    /// Must match both the prepared registration and the space's keyring.
    pub writer: AccountId,
}
