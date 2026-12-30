//! Configuration and client constants (client.md C-0.3, C-3.1).
//!
//! Several C-0.3 constants are used only by the C-10..C-14 modules (uploads, invitations,
//! checkpoints), which are filled in by the next implementation step.
#![allow(dead_code)]

/// HTTP timeout per request (C-2.2).
pub const HTTP_TIMEOUT_MS: u64 = 60_000;
/// Extra time added to a long-poll request's `wait` (C-0.3).
pub const LONG_POLL_MARGIN_MS: u64 = 15_000;
/// `wait=25` for long polls (C-15.4).
pub const LONG_POLL_WAIT_S: u64 = 25;
/// Realtime `PING` interval (C-15.2).
pub const RT_PING_INTERVAL_MS: u64 = 30_000;
/// Realtime connection declared dead after this silence (C-15.2).
pub const RT_DEAD_AFTER_MS: u64 = 90_000;
/// Backoff base (C-17.2).
pub const BACKOFF_BASE_MS: u64 = 500;
/// Backoff cap (C-17.2).
pub const BACKOFF_CAP_MS: u64 = 60_000;
/// Longest rate-limit delay to wait for one interactive transfer retry.
pub(crate) const TRANSFER_RETRY_AFTER_MS: u64 = 10_000;
/// Session refresh margin cap (C-7.3).
pub const SESSION_REFRESH_MARGIN_MS: u64 = 5 * 60_000;
/// Enrollment poll interval (C-18.2).
pub const ENROLLMENT_POLL_MS: u64 = 2_000;
/// How long an approval wait continues through temporary failures (C-18.2). A request
/// lives this long on the server, so a longer outage has outlasted it.
pub const ENROLLMENT_OUTAGE_MS: u64 = 15 * 60_000;
/// Maximum chunk IDs per `chunks/have` (C-10.2, C-22 SI-28).
pub const HAVE_SLICE_MAX: usize = 5_000;
/// Maximum ciphertext bytes per chunk upload request (C-10.2).
pub const UPLOAD_REQUEST_MAX: u64 = 32 << 20;
/// Consecutive `stale_keyring` answers before backing off (C-17).
pub const STALE_KEYRING_RETRIES: u32 = 5;
/// `head_conflict` retries before taking a lease (C-17).
pub const HEAD_CONFLICT_RETRIES: u32 = 3;
/// Chain append retries on `chain_conflict` (C-6.4).
pub const CHAIN_CONFLICT_RETRIES: u32 = 5;
/// Default invite lifetime (C-13).
pub const INVITE_TTL_MS: u64 = 7 * 86_400_000;
/// Warning threshold for new accounts (C-13.4).
pub const NEW_ACCOUNT_WARNING_MS: u64 = 30 * 86_400_000;
/// Checkpoint jitter upper bound (C-12.1).
pub const CHECKPOINT_JITTER_MS: u64 = 30_000;
/// Least time between two background snapshots of one document (C-12.2 step 1).
pub const SNAPSHOT_RETRY_MS: u64 = 30_000;
/// Space list refresh period (C-15.1).
pub const SPACE_LIST_REFRESH_MS: u64 = 5 * 60_000;
/// Discovery document refetch age (C-3.1).
pub const DISCOVERY_MAX_AGE_MS: u64 = 24 * 3_600_000;
/// Log page size (C-15.3).
pub const LOG_PAGE_LIMIT: u32 = 1000;
/// Maximum consecutive records verified and committed together (C-9.2).
pub const VERIFY_GROUP_RECORDS: usize = 256;
/// Maximum bytes of records verified and committed together (C-9.2).
pub const VERIFY_GROUP_BYTES: usize = 4 << 20;
/// Size limits of one `KeyringAppend` (C-8.5, server.md S-9.3).
pub const KEYRING_APPEND_MAX_ENTRIES: usize = 4096;
/// Size limits of one `KeyringAppend` (C-8.5).
pub const KEYRING_APPEND_MAX_BATCHES: usize = 256;
/// Size limits of one `KeyringAppend` (C-8.5).
pub const KEYRING_APPEND_MAX_BYTES: usize = 33_554_432;
/// Spaces per `SUBSCRIBE` message (C-15.2, server.md S-11.4).
pub const SUBSCRIBE_PER_MESSAGE: usize = 1_000;
/// Spaces per realtime connection (C-15.2).
pub const SUBSCRIBE_PER_CONNECTION: usize = 10_000;
/// Retry period of `quota_exceeded`-blocked intents (C-16.4).
pub const QUOTA_RETRY_MS: u64 = 15 * 60_000;
/// Periodic tick of the background loop (checkpoint cadence evaluation, C-12.1).
pub const TICK_MS: u64 = 60_000;
/// One stopped document replay must not turn into a tight allocation loop.
pub const DOCUMENT_RETRY_MS: u64 = 60_000;
/// Pages of `GET /v1/spaces` (C-15.1).
pub const SPACE_PAGE_LIMIT: u32 = 1000;
/// Most entries the server returns per `GET .../keyring` and `GET .../chain` response
/// (server.md S-10.5.4 "at most 10,000 (client repeats)"). The server may also stop early
/// (16 MiB, implementation note server-review-1), so the client asks again after the last
/// entry of every non-empty response (Implementation note client-22); the fake server
/// pages with this.
pub const SERVED_PAGE_MAX: usize = 10_000;
/// Items per page of the cursor-paged lists (`invites`, `me/invites`, `enrollments`; API
/// "Pagination"; the server caps `limit` at 1,000).
pub const LIST_PAGE_LIMIT: u32 = 1000;

/// Ciphertext fetched per `chunks/read` group of a streaming read (C-10.4 step 4;
/// Implementation note client-21): the native budget equals `UPLOAD_REQUEST_MAX`.
#[cfg(not(target_arch = "wasm32"))]
pub const READ_GROUP_MAX: u64 = 32 << 20;
/// Ciphertext fetched per `chunks/read` group of a streaming read (C-10.4 step 4): a
/// browser keeps a quarter of the native budget in memory per open stream.
#[cfg(target_arch = "wasm32")]
pub const READ_GROUP_MAX: u64 = 8 << 20;
/// Tree page cache budget (C-11.1, PT-4.2).
#[cfg(not(target_arch = "wasm32"))]
pub const PAGE_CACHE_BYTES: usize = 64 << 20;
/// Tree page cache budget (C-11.1, PT-4.2).
#[cfg(target_arch = "wasm32")]
pub const PAGE_CACHE_BYTES: usize = 16 << 20;

/// When pending invitations are completed automatically (C-13.4).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum AutoComplete {
    /// Never automatically.
    Never,
    /// Self-delivered invites whose acceptance MAC verifies (default).
    #[default]
    VerifiedOnly,
    /// Every accepted invite.
    Always,
}

/// Which spaces are followed (C-15.1).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Follow {
    /// Spaces of `SyncConfig.namespace` (default).
    #[default]
    Namespace,
    /// Every space the device can open.
    All,
}

/// Background behaviour (C-3.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncPolicy {
    /// Required profile for named root lookups and new roots when the app
    /// does not pass an explicit mode. Never changes an existing space.
    /// Keep the E2EE default unless the user selected server-readable data.
    pub default_confidentiality: fsync_proto::Confidentiality,
    /// Write the Drive compact page extension. Enable only in a namespace
    /// where every reader supports it. Both page forms are always readable.
    pub compact_pages: bool,
    /// When sharing a node as a new space, keep its metadata with this nonempty
    /// prefix on the parent mount instead of the shared root. Descendant entries
    /// are unchanged. By default all metadata follows the shared root.
    pub mount_meta_prefix: Option<String>,
    /// Checkpoint every this many batches (default 1000, spec 6.7).
    pub checkpoint_every_batches: u64,
    /// Checkpoint at least this often (default 24 h).
    pub checkpoint_every_ms: u64,
    /// Invite completion policy.
    pub auto_complete_invites: AutoComplete,
    /// Which spaces to follow.
    pub follow: Follow,
    /// Realtime (default) or long-poll.
    pub use_realtime: bool,
    /// `Cache` blobs are evicted LRU beyond this many bytes (C-5.5, C-10.6; default 1 GiB).
    pub cache_limit_bytes: u64,
    /// Maximum combined size of distinct encrypted containers retained for
    /// offline pins. Independent of the ordinary read cache. Default 1 GiB.
    pub pin_limit_bytes: u64,
}

impl Default for SyncPolicy {
    fn default() -> Self {
        SyncPolicy {
            default_confidentiality: fsync_proto::Confidentiality::E2ee,
            compact_pages: false,
            mount_meta_prefix: None,
            checkpoint_every_batches: 1000,
            checkpoint_every_ms: 86_400_000,
            auto_complete_invites: AutoComplete::VerifiedOnly,
            follow: Follow::Namespace,
            use_realtime: true,
            cache_limit_bytes: 1 << 30,
            pin_limit_bytes: 1 << 30,
        }
    }
}

/// Opening configuration (C-3.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncConfig {
    /// Origin of the instance, e.g. `https://sync.example.org`.
    pub instance: String,
    /// The app's namespace (reverse DNS, spec 14.3).
    pub namespace: String,
    /// OAuth client ID, sent at enrollment.
    pub client_id: String,
    /// This device's label.
    pub device_label: String,
    /// Permit an `http://` instance (tests only).
    pub allow_http: bool,
    /// Background behaviour.
    pub policy: SyncPolicy,
}

impl SyncConfig {
    /// A configuration with the default policy.
    pub fn new(
        instance: impl Into<String>,
        namespace: impl Into<String>,
        client_id: impl Into<String>,
        device_label: impl Into<String>,
    ) -> Self {
        SyncConfig {
            instance: instance.into(),
            namespace: namespace.into(),
            client_id: client_id.into(),
            device_label: device_label.into(),
            allow_http: false,
            policy: SyncPolicy::default(),
        }
    }

    /// `instance` without a trailing `/`.
    pub(crate) fn origin(&self) -> &str {
        self.instance.trim_end_matches('/')
    }

    /// Checks the instance URL scheme and the namespace syntax.
    pub(crate) fn validate(&self) -> Result<(), crate::Error> {
        let o = self.origin();
        let ok = o.starts_with("https://") || (self.allow_http && o.starts_with("http://"));
        if !ok {
            return Err(crate::Error::InvalidArgument(
                "instance must be an https:// origin".into(),
            ));
        }
        if !fsync_proto::keyring::namespace_valid(&self.namespace) {
            return Err(crate::Error::InvalidArgument("invalid namespace".into()));
        }
        if self.device_label.len() > fsync_proto::chain::MAX_LABEL {
            return Err(crate::Error::InvalidArgument(
                "device label longer than 128 bytes".into(),
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_instance_scheme() {
        let mut c = SyncConfig::new("http://x.test", "org.example.app", "c", "d");
        assert!(c.validate().is_err());
        c.allow_http = true;
        assert!(c.validate().is_ok());
        let c = SyncConfig::new("https://x.test/", "org.example.app", "c", "d");
        assert_eq!(c.origin(), "https://x.test");
        assert!(c.validate().is_ok());
        let c = SyncConfig::new("https://x.test", "Bad", "c", "d");
        assert!(c.validate().is_err());
    }

    #[test]
    fn default_policy() {
        let p = SyncPolicy::default();
        assert_eq!(p.checkpoint_every_batches, 1000);
        assert_eq!(p.checkpoint_every_ms, 86_400_000);
        assert!(p.use_realtime);
    }
}
