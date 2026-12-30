//! Errors and tamper reports (client.md C-3.10).

use fsync_crypto::CryptoError;
use fsync_proto::codec::{Decode, DecodeError, Decoder, Encode, Encoder, MapDecoder};
use fsync_proto::ids::{AccountId, InviteId, SpaceId};
use fsync_proto::{ErrorCode, Problem};

use crate::host::{HostError, StoreError};

/// Every failure of the public API (C-3.10).
#[derive(Clone, Debug, thiserror::Error)]
pub enum Error {
    /// The server could not be reached (transport error, timeout).
    #[error("offline")]
    Offline,
    /// A verification failed: the server (or something between) served data that no honest
    /// member signed (spec 2.3).
    #[error("tampering detected: {0:?}")]
    Tamper(TamperReport),
    /// The server answered with a problem document.
    #[error("server: {code:?}")]
    Server {
        /// The problem's code.
        code: ErrorCode,
        /// The full problem.
        problem: Box<Problem>,
    },
    /// The object does not exist.
    #[error("not found")]
    NotFound,
    /// The account or a writer limit is exhausted.
    #[error("quota exceeded")]
    QuotaExceeded,
    /// A transaction or keyring request exceeds the batch/request limits (C-3.7, C-8.5).
    #[error("transaction exceeds the batch limit")]
    TxTooLarge,
    /// This device holds no key for the space or epoch (C-8.4).
    #[error("no key for this space or epoch")]
    KeyUnavailable,
    /// This device cannot currently fit an otherwise valid document in memory.
    #[error("This device needs more memory to open the document. Close other apps and try again.")]
    DocumentMemory,
    /// The offline selection was removed while it was being saved.
    #[error("saving this offline copy was cancelled")]
    PinCancelled,
    /// This device's document engine stopped before the edit could be verified.
    #[error("Sync could not read a document on this device. Keep your local data and try again.")]
    DocumentEngine,
    /// The space requires a newer reducer. Leave local writes untouched.
    #[error("Update Sync before opening this space. Keep your local data.")]
    UnsupportedEngine,
    /// Retention removed the content of this version (C-10.4).
    #[error("version content no longer retained")]
    VersionGone,
    /// A writer registered an edge list that differs from its manifest (spec 5.3).
    #[error("faulty writer: {0}")]
    FaultyWriter(String),
    /// The master key ceremony has not been completed (C-6.8).
    #[error("master key not confirmed")]
    MasterKeyNotConfirmed,
    /// No account on this device.
    #[error("not signed in")]
    NoAccount,
    /// The caller passed something invalid.
    #[error("invalid argument: {0}")]
    InvalidArgument(String),
    /// The space is faulted after a tamper finding (C-9.4).
    #[error("space is faulted")]
    SpaceFaulted(SpaceId),
    /// [`crate::Space::share`] created the invitation, but the server may not have sent its
    /// email. Do not share again, which would create a second one: call
    /// [`crate::Space::resend_invite`] or [`crate::Space::cancel_invite`].
    #[error("the invitation was created, but its email may not have been sent: {cause}")]
    InviteNotSent {
        /// The space of the invitation, which `share` may have created for the path.
        space_id: SpaceId,
        /// The invitation.
        invite_id: InviteId,
        /// Why sending failed.
        cause: Box<Error>,
    },
    /// The local store failed.
    #[error("store: {0}")]
    Store(#[from] StoreError),
    /// A host callback failed.
    #[error("host: {0}")]
    Host(HostError),
    /// The platform RNG failed (C-2.7).
    #[error("randomness unavailable")]
    Rng,
    /// An undecodable server response that is not tamper, or an inconsistent local state.
    #[error("protocol: {0}")]
    Protocol(String),
}

impl From<HostError> for Error {
    fn from(e: HostError) -> Self {
        Error::Host(e)
    }
}

impl From<CryptoError> for Error {
    fn from(e: CryptoError) -> Self {
        match e {
            CryptoError::Rng => Error::Rng,
            other => Error::Protocol(format!("crypto: {other}")),
        }
    }
}

impl Error {
    pub(crate) const NAME_COLLISION: &str = "an item with that name already exists";

    /// The requested name is in use by another item in the destination.
    pub fn is_name_collision(&self) -> bool {
        matches!(self, Self::InvalidArgument(reason) if reason == Self::NAME_COLLISION)
    }

    pub(crate) fn is_document_stop(&self) -> bool {
        matches!(self, Self::DocumentMemory | Self::DocumentEngine)
    }

    /// A tamper error.
    pub(crate) fn tamper(report: TamperReport) -> Error {
        Error::Tamper(report)
    }

    /// The server code, if this is a server error.
    pub fn code(&self) -> Option<&ErrorCode> {
        match self {
            Error::Server { code, .. } => Some(code),
            _ => None,
        }
    }

    /// The server's problem, if this is a server error.
    pub fn problem(&self) -> Option<&Problem> {
        match self {
            Error::Server { problem, .. } => Some(problem),
            _ => None,
        }
    }

    /// Whether the outcome of a state-changing request is unknown (C-17.1): transport
    /// errors and `internal`/`unavailable`.
    pub(crate) fn outcome_unknown(&self) -> bool {
        match self {
            Error::Offline => true,
            Error::Server { code, .. } => {
                matches!(code, ErrorCode::Internal | ErrorCode::Unavailable)
            }
            _ => false,
        }
    }

    /// Whether the server could not be reached or could not serve the request for now.
    /// Says nothing about this device or its rights, so local data stays usable and the
    /// same request can be sent again. A refusal or a failed verification is never temporary.
    pub fn is_temporary(&self) -> bool {
        self.outcome_unknown() || self.code() == Some(&ErrorCode::RateLimited)
    }

    pub(crate) fn server(problem: Problem) -> Error {
        Error::Server {
            code: problem.code.clone(),
            problem: Box::new(problem),
        }
    }
}

/// Which verification failed (C-3.10).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum TamperCheck {
    /// spec 6.5 step 1.
    HeadChain,
    /// spec 6.5 step 2 (Merkle root).
    MerkleRoot,
    /// spec 6.5 step 2 (signature).
    BatchSignature,
    /// spec 6.5 step 2 (device validity, C-6.7).
    DeviceNotValid,
    /// spec 6.5 step 3.
    RoleAtKeyring,
    /// spec 6.5 step 3a: an op's epoch is not the newest epoch at `keyring_len`.
    EpochAtKeyring,
    /// spec 6.5 step 4.
    KeyringAnchor,
    /// spec 6.5 step 5.
    DeviceSeq,
    /// spec 6.5 step 6.
    SeenHead,
    /// A log view does not extend the pinned `(seq, head)` (spec 6.5).
    NotExtending,
    /// The server position is below the pinned seq.
    LogRollback,
    /// Keyring `prev` chain.
    KeyringChain,
    /// Keyring entry signature.
    KeyringSignature,
    /// Keyring who-may-sign (spec 7.3).
    KeyringAuthority,
    /// Keyring shorter than pinned.
    KeyringRollback,
    /// Keyring diverges from the pin, or keyring/log fork (C-8.2 anchor check).
    KeyringFork,
    /// Any other keyring rule (C-8.2).
    KeyringRule,
    /// Account chain `prev` chain / entry 0 account ID.
    ChainChain,
    /// Account chain signature.
    ChainSignature,
    /// Account chain who-may-sign.
    ChainAuthority,
    /// Account chain shorter than pinned.
    ChainRollback,
    /// Account chain diverges from the pin.
    ChainFork,
    /// Non-canonical bytes or another encoding.md L1 failure in served data.
    NonCanonical,
    /// `space_id` mismatch (replay).
    WrongSpace,
    /// Our own `device_seq` used by a batch we did not sign.
    DeviceSeqCollision,
    /// A server response contradicts what the client computed.
    ServerResponse,
}

const CHECKS: &[(TamperCheck, &str)] = &[
    (TamperCheck::HeadChain, "head_chain"),
    (TamperCheck::MerkleRoot, "merkle_root"),
    (TamperCheck::BatchSignature, "batch_signature"),
    (TamperCheck::DeviceNotValid, "device_not_valid"),
    (TamperCheck::RoleAtKeyring, "role_at_keyring"),
    (TamperCheck::EpochAtKeyring, "epoch_at_keyring"),
    (TamperCheck::KeyringAnchor, "keyring_anchor"),
    (TamperCheck::DeviceSeq, "device_seq"),
    (TamperCheck::SeenHead, "seen_head"),
    (TamperCheck::NotExtending, "not_extending"),
    (TamperCheck::LogRollback, "log_rollback"),
    (TamperCheck::KeyringChain, "keyring_chain"),
    (TamperCheck::KeyringSignature, "keyring_signature"),
    (TamperCheck::KeyringAuthority, "keyring_authority"),
    (TamperCheck::KeyringRollback, "keyring_rollback"),
    (TamperCheck::KeyringFork, "keyring_fork"),
    (TamperCheck::KeyringRule, "keyring_rule"),
    (TamperCheck::ChainChain, "chain_chain"),
    (TamperCheck::ChainSignature, "chain_signature"),
    (TamperCheck::ChainAuthority, "chain_authority"),
    (TamperCheck::ChainRollback, "chain_rollback"),
    (TamperCheck::ChainFork, "chain_fork"),
    (TamperCheck::NonCanonical, "non_canonical"),
    (TamperCheck::WrongSpace, "wrong_space"),
    (TamperCheck::DeviceSeqCollision, "device_seq_collision"),
    (TamperCheck::ServerResponse, "server_response"),
];

impl TamperCheck {
    /// Stable name (used in the persisted fault record).
    pub fn as_str(self) -> &'static str {
        CHECKS
            .iter()
            .find(|(c, _)| *c == self)
            .map(|(_, s)| *s)
            .unwrap_or("server_response")
    }

    /// Parses [`TamperCheck::as_str`].
    pub fn parse(s: &str) -> Option<TamperCheck> {
        CHECKS.iter().find(|(_, n)| *n == s).map(|(c, _)| *c)
    }
}

/// A tamper finding (C-3.10, C-9.4).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TamperReport {
    /// Space concerned.
    pub space: Option<SpaceId>,
    /// Account concerned (chain findings).
    pub account: Option<AccountId>,
    /// Which check failed.
    pub check: TamperCheck,
    /// Log position concerned.
    pub seq: Option<u64>,
    /// Keyring index concerned.
    pub keyring_n: Option<u32>,
    /// Human-readable detail.
    pub detail: String,
}

impl TamperReport {
    /// A report about a space.
    pub(crate) fn space(space: SpaceId, check: TamperCheck, detail: impl Into<String>) -> Self {
        TamperReport {
            space: Some(space),
            account: None,
            check,
            seq: None,
            keyring_n: None,
            detail: detail.into(),
        }
    }

    /// A report about an account chain.
    pub(crate) fn account(
        account: AccountId,
        check: TamperCheck,
        detail: impl Into<String>,
    ) -> Self {
        TamperReport {
            space: None,
            account: Some(account),
            check,
            seq: None,
            keyring_n: None,
            detail: detail.into(),
        }
    }

    pub(crate) fn at_seq(mut self, seq: u64) -> Self {
        self.seq = Some(seq);
        self
    }

    pub(crate) fn at_n(mut self, n: u32) -> Self {
        self.keyring_n = Some(n);
        self
    }
}

// Persisted as `SpaceRecord.fault` (C-5.2): a CBOR map with fixed text keys in canonical
// order (shorter keys first, then bytewise).
impl Encode for TamperReport {
    fn encode(&self, e: &mut Encoder) {
        e.map(6);
        e.text("seq");
        self.seq.encode(e);
        e.text("check");
        e.text(self.check.as_str());
        e.text("space");
        self.space.encode(e);
        e.text("detail");
        e.text(&self.detail);
        e.text("account");
        self.account.encode(e);
        e.text("keyring_n");
        match self.keyring_n {
            Some(n) => e.u64(u64::from(n)),
            None => e.null(),
        }
    }
}

impl Decode for TamperReport {
    fn decode(d: &mut Decoder<'_>) -> Result<Self, DecodeError> {
        let mut m = MapDecoder::strict(d)?;
        let seq: Option<u64> = m.req("seq")?;
        let check: String = m.req("check")?;
        let space: Option<SpaceId> = m.req("space")?;
        let detail: String = m.req("detail")?;
        let account: Option<AccountId> = m.req("account")?;
        let keyring_n: Option<u32> = m.req("keyring_n")?;
        m.finish()?;
        let check =
            TamperCheck::parse(&check).ok_or(DecodeError::Invalid("unknown tamper check"))?;
        Ok(TamperReport {
            space,
            account,
            check,
            seq,
            keyring_n,
            detail,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fsync_proto::codec::from_slice;

    /// client.md C-5.2: `SpaceRecord.fault` round-trips through canonical CBOR.
    #[test]
    fn tamper_report_roundtrip() {
        for &(c, _) in CHECKS {
            let r = TamperReport {
                space: Some(SpaceId([1; 16])),
                account: None,
                check: c,
                seq: Some(7),
                keyring_n: Some(3),
                detail: "x".into(),
            };
            let b = r.to_cbor();
            assert_eq!(from_slice::<TamperReport>(&b).unwrap(), r);
            assert_eq!(TamperCheck::parse(c.as_str()), Some(c));
        }
    }

    #[test]
    fn tamper_report_rejects_unknown_check() {
        let r = TamperReport::space(SpaceId([1; 16]), TamperCheck::HeadChain, "d");
        let mut b = r.to_cbor();
        let pos = b
            .windows(10)
            .position(|w| w == b"head_chain")
            .expect("present");
        b[pos] = b'x';
        assert!(from_slice::<TamperReport>(&b).is_err());
    }

    #[test]
    fn outcome_unknown_classification() {
        assert!(Error::Offline.outcome_unknown());
        let p = Problem::new(ErrorCode::Internal, "x");
        assert!(Error::server(p).outcome_unknown());
        let p = Problem::new(ErrorCode::NotWriter, "x");
        assert!(!Error::server(p).outcome_unknown());
    }
}
