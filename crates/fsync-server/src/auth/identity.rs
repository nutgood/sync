//! Identity boundary shared by the embedded and networked servers.
use crate::blob::BoxFut;
use crate::clock::Ms;

/// A verified identity (S-7.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedIdentity {
    pub issuer: String,
    pub subject: String,
    /// Only when `email_verified` is true.
    pub email: Option<String>,
    /// An optional private display hint. It has no authority in the protocol.
    pub unverified_email: Option<String>,
    /// Token issuance, checked again in the session write transaction
    /// against operator requests for a fresh sign-in.
    pub issued_ms: Ms,
    pub exp_ms: Ms,
    /// The token's `aud` values and `azp`: the OAuth client IDs it was issued to (spec
    /// 14.2 "which application it is"; SPEC-3).
    pub audiences: Vec<String>,
    pub azp: Option<String>,
}

impl VerifiedIdentity {
    /// Whether the token was issued to OAuth client `client_id` (`aud` or `azp`).
    pub fn issued_to(&self, client_id: &str) -> bool {
        self.azp.as_deref() == Some(client_id) || self.audiences.iter().any(|a| a == client_id)
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum IdTokenError {
    #[error("malformed token")]
    Malformed,
    #[error("algorithm not accepted")]
    Algorithm,
    #[error("issuer not trusted")]
    UntrustedIssuer,
    #[error("no key for this token")]
    UnknownKey,
    #[error("signature or claims invalid: {0}")]
    Invalid(String),
    #[error("token expired or not yet valid")]
    Expired,
    #[error("fetching issuer keys: {0}")]
    Fetch(String),
}

pub trait IdTokenVerifier: Send + Sync + 'static {
    fn verify<'a>(
        &'a self,
        token: &'a str,
        now: Ms,
    ) -> BoxFut<'a, Result<VerifiedIdentity, IdTokenError>>;
}
