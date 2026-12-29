//! `ApiError`, `ErrorCode` -> HTTP mapping and Problem rendering (server.md S-7.9).
//!
//! Every failure of every call is an RFC 9457 problem document served as
//! `application/problem+json` (API Errors). The same [`Problem`] is the body of a realtime
//! `REJECT` (S-11.3); [`ApiError::problem`] gives it to the realtime layer.

use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use fsync_proto::ids::{AccountId, SpaceId};
use fsync_proto::{ErrorCode, Problem};

use crate::blob::BlobError;
use crate::ids::RandomError;
use crate::store::StoreError;

/// Media type of every error response.
pub const PROBLEM_JSON: &str = "application/problem+json";

/// Fixed title of each code (S-7.9 table).
pub fn title(code: &ErrorCode) -> &'static str {
    match code {
        ErrorCode::InvalidRequest => "Invalid request",
        ErrorCode::Unauthorized => "Unauthorized",
        ErrorCode::SigninRequired => "Sign-in required",
        ErrorCode::NotMember => "Not a member",
        ErrorCode::KeyNotHeld => "Account key not held",
        ErrorCode::NotWriter => "Not a writer",
        ErrorCode::NotAdmin => "Not an admin",
        ErrorCode::InviteEmailMismatch => "Invitation email mismatch",
        ErrorCode::QuotaExceeded => "Quota exceeded",
        ErrorCode::NotFound => "Not found",
        ErrorCode::StaleKeyring => "Keyring has advanced",
        ErrorCode::BadDeviceSeq => "Device sequence mismatch",
        ErrorCode::HeadConflict => "Log head has moved",
        ErrorCode::PolicyChanged => "Access policy changed",
        ErrorCode::RevisionConflict => "Revision changed",
        ErrorCode::Gone => "Incarnation retired",
        ErrorCode::CursorExpired => "A replacement snapshot is required",
        ErrorCode::ChainConflict => "Account chain has advanced",
        ErrorCode::LeaseHeld => "Write lease held",
        ErrorCode::InviteUsed => "Invitation already used",
        ErrorCode::InviteExpired => "Invitation expired",
        ErrorCode::SeqTruncated => "Log position truncated",
        ErrorCode::BatchTooLarge => "Batch too large",
        ErrorCode::ReservationExceeded => "Reservation exceeded",
        ErrorCode::WrongRegion => "Wrong region",
        ErrorCode::BadChunkId => "Chunk ID mismatch",
        ErrorCode::MissingChunk => "Missing chunk",
        ErrorCode::SuiteRejected => "Suite rejected",
        ErrorCode::RateLimited => "Rate limited",
        ErrorCode::Internal => "Internal error",
        ErrorCode::Unavailable => "Temporarily unavailable",
        ErrorCode::Other(_) => "Error",
    }
}

/// Every code the server emits (S-7.9), in table order.
pub const ALL_CODES: &[ErrorCode] = &[
    ErrorCode::InvalidRequest,
    ErrorCode::Unauthorized,
    ErrorCode::SigninRequired,
    ErrorCode::NotMember,
    ErrorCode::KeyNotHeld,
    ErrorCode::NotWriter,
    ErrorCode::NotAdmin,
    ErrorCode::InviteEmailMismatch,
    ErrorCode::QuotaExceeded,
    ErrorCode::NotFound,
    ErrorCode::StaleKeyring,
    ErrorCode::BadDeviceSeq,
    ErrorCode::HeadConflict,
    ErrorCode::PolicyChanged,
    ErrorCode::RevisionConflict,
    ErrorCode::Gone,
    ErrorCode::CursorExpired,
    ErrorCode::ChainConflict,
    ErrorCode::LeaseHeld,
    ErrorCode::InviteUsed,
    ErrorCode::InviteExpired,
    ErrorCode::SeqTruncated,
    ErrorCode::BatchTooLarge,
    ErrorCode::ReservationExceeded,
    ErrorCode::WrongRegion,
    ErrorCode::BadChunkId,
    ErrorCode::MissingChunk,
    ErrorCode::SuiteRejected,
    ErrorCode::RateLimited,
    ErrorCode::Internal,
    ErrorCode::Unavailable,
];

/// A failed call: the problem document plus an optional `Retry-After` header.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApiError {
    problem: Box<Problem>,
    retry_after_header: Option<u64>,
}

impl std::fmt::Display for ApiError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.problem.fmt(f)
    }
}

impl std::error::Error for ApiError {}

impl ApiError {
    /// A problem for `code` with its fixed title and status.
    pub fn new(code: ErrorCode) -> Self {
        let t = title(&code);
        ApiError {
            problem: Box::new(Problem::new(code, t)),
            retry_after_header: None,
        }
    }

    pub fn with_detail(code: ErrorCode, detail: impl Into<String>) -> Self {
        Self::new(code).detail(detail)
    }

    pub fn invalid(detail: impl Into<String>) -> Self {
        Self::with_detail(ErrorCode::InvalidRequest, detail)
    }

    pub fn unauthorized() -> Self {
        Self::new(ErrorCode::Unauthorized)
    }

    pub fn not_found() -> Self {
        Self::new(ErrorCode::NotFound)
    }

    /// `internal` (500). The detail is logged, never sent (S-7.9).
    pub fn internal(log: impl std::fmt::Display) -> Self {
        tracing::error!("internal error: {log}");
        Self::new(ErrorCode::Internal)
    }

    /// `unavailable` (503) with `Retry-After: 1` (S-7.9, exhausted conflicts).
    pub fn unavailable() -> Self {
        let mut e = Self::new(ErrorCode::Unavailable);
        e.retry_after_header = Some(1);
        e
    }

    /// `rate_limited` / `lease_held` with `retry_after` (member and header, S-7.9).
    pub fn retry_after(mut self, secs: u64) -> Self {
        self.problem.retry_after = Some(secs);
        self.retry_after_header = Some(secs);
        self
    }

    pub fn detail(mut self, d: impl Into<String>) -> Self {
        self.problem.detail = Some(d.into());
        self
    }

    /// A more specific problem type below the one of the code. Clients which
    /// only know `code` treat the failure as before.
    pub fn kind(mut self, name: &str) -> Self {
        self.problem.r#type = format!("{}:{name}", self.problem.code.type_uri());
        self
    }

    /// `stale_keyring`: the current keyring length (SI-5).
    pub fn keyring_n(mut self, n: u32) -> Self {
        self.problem.keyring_n = Some(n);
        self
    }

    /// `head_conflict` / `bad_device_seq`.
    pub fn seq(mut self, s: u64) -> Self {
        self.problem.seq = Some(s);
        self
    }

    /// `seq_truncated`.
    pub fn oldest_seq(mut self, s: u64) -> Self {
        self.problem.oldest_seq = Some(s);
        self
    }

    /// SI-47: the bound account of an identity.
    pub fn account_id(mut self, a: [u8; 32]) -> Self {
        self.problem.account_id = Some(AccountId(a));
        self
    }

    /// S-11.3: the space a failed `SUBSCRIBE` refers to.
    pub fn space_id(mut self, s: [u8; 16]) -> Self {
        self.problem.space_id = Some(SpaceId(s));
        self
    }

    pub fn code(&self) -> &ErrorCode {
        &self.problem.code
    }

    pub fn status(&self) -> StatusCode {
        StatusCode::from_u16(self.problem.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR)
    }

    /// The problem document (also the realtime `REJECT` body).
    pub fn problem(&self) -> &Problem {
        &self.problem
    }

    pub fn into_problem(self) -> Problem {
        *self.problem
    }

    /// The `Retry-After` header value, if any.
    pub fn retry_after_header(&self) -> Option<u64> {
        self.retry_after_header
    }
}

impl From<ErrorCode> for ApiError {
    fn from(c: ErrorCode) -> Self {
        ApiError::new(c)
    }
}

impl From<StoreError> for ApiError {
    fn from(e: StoreError) -> Self {
        match e {
            StoreError::TooLarge => ApiError::new(ErrorCode::BatchTooLarge),
            StoreError::Conflict
            | StoreError::PoolBusy
            | StoreError::Interrupted
            | StoreError::Superseded => ApiError::unavailable(),
            other => ApiError::internal(format!("store: {other}")),
        }
    }
}

impl From<BlobError> for ApiError {
    fn from(e: BlobError) -> Self {
        match e {
            BlobError::Unavailable(_) => ApiError::unavailable(),
            _ => ApiError::internal(format!("blob: {e}")),
        }
    }
}

impl From<RandomError> for ApiError {
    fn from(e: RandomError) -> Self {
        ApiError::internal(format!("randomness: {e}"))
    }
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        let status = self.status();
        let body = match serde_json::to_vec(&*self.problem) {
            Ok(b) => b,
            Err(_) => b"{\"code\":\"internal\"}".to_vec(),
        };
        let mut resp = (status, body).into_response();
        resp.headers_mut()
            .insert(header::CONTENT_TYPE, HeaderValue::from_static(PROBLEM_JSON));
        if let Some(s) = self.retry_after_header {
            resp.headers_mut()
                .insert(header::RETRY_AFTER, HeaderValue::from(s));
        }
        resp
    }
}

/// `Result` of an API operation.
pub type ApiResult<T> = Result<T, ApiError>;

#[cfg(test)]
mod tests {
    use super::*;

    /// server.md S-7.9: every code has its fixed status and title and renders as
    /// `application/problem+json` with `type`, `title`, `status`, `code`.
    #[tokio::test]
    async fn every_code_renders_as_problem() {
        let expected: &[(&str, u16)] = &[
            ("invalid_request", 400),
            ("unauthorized", 401),
            ("signin_required", 401),
            ("not_member", 403),
            ("key_not_held", 403),
            ("not_writer", 403),
            ("not_admin", 403),
            ("invite_email_mismatch", 403),
            ("quota_exceeded", 403),
            ("not_found", 404),
            ("stale_keyring", 409),
            ("bad_device_seq", 409),
            ("head_conflict", 409),
            ("policy_changed", 409),
            ("revision_conflict", 409),
            ("gone", 410),
            ("cursor_expired", 410),
            ("chain_conflict", 409),
            ("lease_held", 409),
            ("invite_used", 409),
            ("invite_expired", 410),
            ("seq_truncated", 410),
            ("batch_too_large", 413),
            ("reservation_exceeded", 413),
            ("wrong_region", 421),
            ("bad_chunk_id", 422),
            ("missing_chunk", 422),
            ("suite_rejected", 422),
            ("rate_limited", 429),
            ("internal", 500),
            ("unavailable", 503),
        ];
        assert_eq!(expected.len(), ALL_CODES.len());
        for (code, (name, status)) in ALL_CODES.iter().zip(expected) {
            let e = ApiError::new(code.clone());
            assert_eq!(e.status().as_u16(), *status, "{name}");
            let resp = e.into_response();
            assert_eq!(resp.status().as_u16(), *status);
            assert_eq!(resp.headers()[header::CONTENT_TYPE], PROBLEM_JSON);
            let body = axum::body::to_bytes(resp.into_body(), 1 << 16)
                .await
                .unwrap();
            let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(v["code"], *name);
            assert_eq!(v["status"], *status);
            assert_eq!(v["type"], format!("urn:fsync:error:{name}"));
            assert_eq!(v["title"], title(code));
            assert!(v.get("detail").is_none());
        }
    }

    /// server.md S-7.9: `retry_after` is both a member and the `Retry-After` header;
    /// exhausted store conflicts are `unavailable` with `Retry-After: 1`; extras render.
    #[tokio::test]
    async fn extras_and_retry_after() {
        let r = ApiError::new(ErrorCode::RateLimited)
            .retry_after(7)
            .into_response();
        assert_eq!(r.headers()[header::RETRY_AFTER], "7");
        let b = axum::body::to_bytes(r.into_body(), 1 << 16).await.unwrap();
        let v: serde_json::Value = serde_json::from_slice(&b).unwrap();
        assert_eq!(v["retry_after"], 7);

        for error in [
            StoreError::Conflict,
            StoreError::PoolBusy,
            StoreError::Interrupted,
        ] {
            let r = ApiError::from(error).into_response();
            assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
            assert_eq!(r.headers()[header::RETRY_AFTER], "1");
        }

        let e = ApiError::new(ErrorCode::StaleKeyring)
            .keyring_n(42)
            .seq(3)
            .oldest_seq(2)
            .account_id([0xab; 32])
            .space_id([0xcd; 16]);
        let v = serde_json::to_value(e.problem()).unwrap();
        assert_eq!(v["keyring_n"], 42);
        assert_eq!(v["seq"], 3);
        assert_eq!(v["oldest_seq"], 2);
        assert_eq!(v["account_id"], hex::encode([0xab; 32]));
        assert_eq!(v["space_id"], hex::encode([0xcd; 16]));

        // Backend errors never leak their detail.
        let e = ApiError::from(StoreError::Backend("secret path".into()));
        assert_eq!(e.code(), &ErrorCode::Internal);
        assert!(e.problem().detail.is_none());
    }
}
