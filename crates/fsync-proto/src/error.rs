//! Protocol error codes and the problem document (API Errors; encoding.md E-16.3 `error`).

use core::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::codec::{Decode, Decoder, Encode, Encoder, MapDecoder, Result as DResult};
use crate::ids::{AccountId, SpaceId};

/// Every `code` of the API Errors table, plus `internal` / `unavailable` (server.md SI-38).
/// Unknown codes are kept verbatim in [`ErrorCode::Other`] (clients ignore what they do not
/// know).
#[derive(Clone, PartialEq, Eq, Hash)]
pub enum ErrorCode {
    /// 400 `invalid_request`.
    InvalidRequest,
    /// 401 `unauthorized`.
    Unauthorized,
    /// 401 `signin_required`.
    SigninRequired,
    /// 403 `not_member`.
    NotMember,
    /// 403 `key_not_held`.
    KeyNotHeld,
    /// 403 `not_writer`.
    NotWriter,
    /// 403 `not_admin`.
    NotAdmin,
    /// 403 `invite_email_mismatch`.
    InviteEmailMismatch,
    /// 403 `quota_exceeded`.
    QuotaExceeded,
    /// 404 `not_found`.
    NotFound,
    /// 409 `stale_keyring`.
    StaleKeyring,
    /// 409 `bad_device_seq`.
    BadDeviceSeq,
    /// 409 `head_conflict`.
    HeadConflict,
    /// 409 policy_changed.
    PolicyChanged,
    /// 409 revision_conflict.
    RevisionConflict,
    /// 410 gone.
    Gone,
    /// 410 cursor_expired.
    CursorExpired,
    /// 409 `chain_conflict`.
    ChainConflict,
    /// 409 `lease_held`.
    LeaseHeld,
    /// 409 `invite_used`.
    InviteUsed,
    /// 410 `invite_expired`.
    InviteExpired,
    /// 410 `seq_truncated`.
    SeqTruncated,
    /// 413 `batch_too_large`.
    BatchTooLarge,
    /// 413 `reservation_exceeded`.
    ReservationExceeded,
    /// 421 `wrong_region`.
    WrongRegion,
    /// 422 `bad_chunk_id`.
    BadChunkId,
    /// 422 `missing_chunk`.
    MissingChunk,
    /// 422 `suite_rejected`.
    SuiteRejected,
    /// 429 `rate_limited`.
    RateLimited,
    /// 500 `internal` (server.md SI-38).
    Internal,
    /// 503 `unavailable` (server.md SI-38).
    Unavailable,
    /// A code this implementation does not know.
    Other(String),
}

const CODES: &[(ErrorCode, &str, u16)] = &[
    (ErrorCode::InvalidRequest, "invalid_request", 400),
    (ErrorCode::Unauthorized, "unauthorized", 401),
    (ErrorCode::SigninRequired, "signin_required", 401),
    (ErrorCode::NotMember, "not_member", 403),
    (ErrorCode::KeyNotHeld, "key_not_held", 403),
    (ErrorCode::NotWriter, "not_writer", 403),
    (ErrorCode::NotAdmin, "not_admin", 403),
    (ErrorCode::InviteEmailMismatch, "invite_email_mismatch", 403),
    (ErrorCode::QuotaExceeded, "quota_exceeded", 403),
    (ErrorCode::NotFound, "not_found", 404),
    (ErrorCode::StaleKeyring, "stale_keyring", 409),
    (ErrorCode::BadDeviceSeq, "bad_device_seq", 409),
    (ErrorCode::HeadConflict, "head_conflict", 409),
    (ErrorCode::PolicyChanged, "policy_changed", 409),
    (ErrorCode::RevisionConflict, "revision_conflict", 409),
    (ErrorCode::Gone, "gone", 410),
    (ErrorCode::CursorExpired, "cursor_expired", 410),
    (ErrorCode::ChainConflict, "chain_conflict", 409),
    (ErrorCode::LeaseHeld, "lease_held", 409),
    (ErrorCode::InviteUsed, "invite_used", 409),
    (ErrorCode::InviteExpired, "invite_expired", 410),
    (ErrorCode::SeqTruncated, "seq_truncated", 410),
    (ErrorCode::BatchTooLarge, "batch_too_large", 413),
    (ErrorCode::ReservationExceeded, "reservation_exceeded", 413),
    (ErrorCode::WrongRegion, "wrong_region", 421),
    (ErrorCode::BadChunkId, "bad_chunk_id", 422),
    (ErrorCode::MissingChunk, "missing_chunk", 422),
    (ErrorCode::SuiteRejected, "suite_rejected", 422),
    (ErrorCode::RateLimited, "rate_limited", 429),
    (ErrorCode::Internal, "internal", 500),
    (ErrorCode::Unavailable, "unavailable", 503),
];

impl ErrorCode {
    /// The wire `code`.
    pub fn as_str(&self) -> &str {
        if let ErrorCode::Other(s) = self {
            return s;
        }
        CODES
            .iter()
            .find(|(c, _, _)| c == self)
            .map(|(_, s, _)| *s)
            .unwrap_or("internal")
    }

    /// HTTP status of the API Errors table. Unknown codes map to 400.
    pub fn http_status(&self) -> u16 {
        CODES
            .iter()
            .find(|(c, _, _)| c == self)
            .map(|(_, _, s)| *s)
            .unwrap_or(400)
    }

    /// Parses a wire code; unknown codes become [`ErrorCode::Other`].
    pub fn parse(s: &str) -> Self {
        CODES
            .iter()
            .find(|(_, n, _)| *n == s)
            .map(|(c, _, _)| c.clone())
            .unwrap_or_else(|| ErrorCode::Other(s.to_string()))
    }

    /// The problem `type` URI: `urn:fsync:error:<code>`.
    pub fn type_uri(&self) -> String {
        format!("urn:fsync:error:{}", self.as_str())
    }
}

impl fmt::Debug for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ErrorCode({})", self.as_str())
    }
}

impl fmt::Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl Serialize for ErrorCode {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ErrorCode {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = <std::borrow::Cow<'de, str>>::deserialize(d)?;
        Ok(ErrorCode::parse(&s))
    }
}

/// RFC 9457 problem document (API Errors), also the CBOR body of realtime `REJECT`
/// (E-13.2, lenient: unknown keys ignored).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Problem {
    /// `urn:fsync:error:<code>`.
    #[serde(rename = "type")]
    pub r#type: String,
    /// Human-readable title.
    pub title: String,
    /// HTTP status.
    pub status: u16,
    /// Machine-readable code; clients act on it.
    pub code: ErrorCode,
    /// Detail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    /// Seconds; with `lease_held` and `rate_limited`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub retry_after: Option<u64>,
    /// With `stale_keyring`: the current keyring **length** (E-17 issue 4).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyring_n: Option<u32>,
    /// With `head_conflict` and `bad_device_seq`: the current value.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    /// With `seq_truncated`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub oldest_seq: Option<u64>,
    /// With `wrong_region`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub region: Option<String>,
    /// With `wrong_region`: the base URL to use.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api: Option<String>,
    /// Extension (server.md SI-47).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<AccountId>,
    /// Extension: the space a `REJECT` of a `SUBSCRIBE` refers to (server.md S-11.3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub space_id: Option<SpaceId>,
}

impl Problem {
    /// A problem with `type` and `status` derived from `code`.
    pub fn new(code: ErrorCode, title: impl Into<String>) -> Self {
        Problem {
            r#type: code.type_uri(),
            title: title.into(),
            status: code.http_status(),
            code,
            detail: None,
            retry_after: None,
            keyring_n: None,
            seq: None,
            oldest_seq: None,
            region: None,
            api: None,
            account_id: None,
            space_id: None,
        }
    }

    /// Sets `detail`.
    pub fn with_detail(mut self, d: impl Into<String>) -> Self {
        self.detail = Some(d.into());
        self
    }

    /// The kind of an `unauthorized` answer to the identity whose account was reset. Only
    /// this proves that a reset took effect. Any other refusal can be temporary.
    pub const ACCOUNT_RESET: &'static str = "account_reset";

    /// The specific problem below `code`, taken from the end of `type`.
    pub fn kind(&self) -> Option<&str> {
        self.r#type
            .strip_prefix(&self.code.type_uri())?
            .strip_prefix(':')
    }

    /// Canonical CBOR key order of the `REJECT` body (E-13.2, plus the extensions).
    pub const KEYS: &'static [&'static str] = &[
        "api",
        "seq",
        "code",
        "type",
        "title",
        "detail",
        "region",
        "status",
        "space_id",
        "keyring_n",
        "account_id",
        "oldest_seq",
        "retry_after",
    ];
}

impl fmt::Display for Problem {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({}): {}", self.code, self.status, self.title)?;
        if let Some(d) = &self.detail {
            write!(f, ": {d}")?;
        }
        Ok(())
    }
}

impl std::error::Error for Problem {}

impl Encode for Problem {
    fn encode(&self, e: &mut Encoder) {
        let n = 4
            + usize::from(self.api.is_some())
            + usize::from(self.seq.is_some())
            + usize::from(self.detail.is_some())
            + usize::from(self.region.is_some())
            + usize::from(self.space_id.is_some())
            + usize::from(self.keyring_n.is_some())
            + usize::from(self.account_id.is_some())
            + usize::from(self.oldest_seq.is_some())
            + usize::from(self.retry_after.is_some());
        e.map(n);
        if let Some(v) = &self.api {
            e.text("api");
            e.text(v);
        }
        if let Some(v) = self.seq {
            e.text("seq");
            e.u64(v);
        }
        e.text("code");
        e.text(self.code.as_str());
        e.text("type");
        e.text(&self.r#type);
        e.text("title");
        e.text(&self.title);
        if let Some(v) = &self.detail {
            e.text("detail");
            e.text(v);
        }
        if let Some(v) = &self.region {
            e.text("region");
            e.text(v);
        }
        e.text("status");
        e.u64(u64::from(self.status));
        if let Some(v) = &self.space_id {
            e.text("space_id");
            v.encode(e);
        }
        if let Some(v) = self.keyring_n {
            e.text("keyring_n");
            e.u64(u64::from(v));
        }
        if let Some(v) = &self.account_id {
            e.text("account_id");
            v.encode(e);
        }
        if let Some(v) = self.oldest_seq {
            e.text("oldest_seq");
            e.u64(v);
        }
        if let Some(v) = self.retry_after {
            e.text("retry_after");
            e.u64(v);
        }
    }
}

impl Decode for Problem {
    /// Lenient (E-2.5): only `code` is required; `type`, `title` and `status` default from it.
    fn decode(d: &mut Decoder<'_>) -> DResult<Self> {
        let mut m = MapDecoder::lenient(d)?;
        let api = m.opt::<String>("api")?;
        let seq = m.opt::<u64>("seq")?;
        let code = ErrorCode::parse(&m.req::<String>("code")?);
        let r#type = m.opt::<String>("type")?;
        let title = m.opt::<String>("title")?;
        let detail = m.opt::<String>("detail")?;
        let region = m.opt::<String>("region")?;
        let status = m.opt::<u16>("status")?;
        let space_id = m.opt::<SpaceId>("space_id")?;
        let keyring_n = m.opt::<u32>("keyring_n")?;
        let account_id = m.opt::<AccountId>("account_id")?;
        let oldest_seq = m.opt::<u64>("oldest_seq")?;
        let retry_after = m.opt::<u64>("retry_after")?;
        m.finish()?;
        Ok(Problem {
            r#type: r#type.unwrap_or_else(|| code.type_uri()),
            title: title.unwrap_or_default(),
            status: status.unwrap_or_else(|| code.http_status()),
            code,
            detail,
            retry_after,
            keyring_n,
            seq,
            oldest_seq,
            region,
            api,
            account_id,
            space_id,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::codec::{from_slice, keys_canonical};

    /// API Errors table: every code and status; SI-38 additions.
    #[test]
    fn codes_and_statuses() {
        assert_eq!(CODES.len(), 31);
        for (c, s, st) in CODES {
            assert_eq!(c.as_str(), *s);
            assert_eq!(ErrorCode::parse(s), *c);
            assert_eq!(c.http_status(), *st);
        }
        assert_eq!(ErrorCode::parse("nope"), ErrorCode::Other("nope".into()));
        assert_eq!(ErrorCode::Other("nope".into()).as_str(), "nope");
        assert_eq!(
            ErrorCode::StaleKeyring.type_uri(),
            "urn:fsync:error:stale_keyring"
        );
    }

    /// API Errors example JSON round-trips; unknown members ignored (E-15.1).
    #[test]
    fn problem_json() {
        let j = r#"{ "type": "urn:fsync:error:stale_keyring", "title": "Keyring has advanced",
            "status": 409, "code": "stale_keyring", "keyring_n": 42, "future": 1 }"#;
        let p: Problem = serde_json::from_str(j).unwrap();
        assert_eq!(p.code, ErrorCode::StaleKeyring);
        assert_eq!(p.keyring_n, Some(42));
        let out = serde_json::to_value(&p).unwrap();
        assert_eq!(out["keyring_n"], 42);
        assert!(out.get("detail").is_none());
        assert_eq!(p.kind(), None);
        let mut p = Problem::new(ErrorCode::InvalidRequest, "Invalid request");
        assert_eq!(p.kind(), None);
        p.r#type.push_str(":file_owner");
        assert_eq!(p.kind(), Some("file_owner"));
        assert_eq!(from_slice::<Problem>(&p.to_cbor()).unwrap(), p);
        p.r#type = "about:blank".into();
        assert_eq!(p.kind(), None);
    }

    /// encoding E-13.2 Reject: canonical key order, lenient decoding, extensions.
    #[test]
    fn problem_cbor() {
        assert!(keys_canonical(Problem::KEYS));
        let mut p = Problem::new(ErrorCode::LeaseHeld, "lease held");
        p.retry_after = Some(3);
        p.space_id = Some(SpaceId([1; 16]));
        p.account_id = Some(AccountId([2; 32]));
        p.seq = Some(9);
        let b = p.to_cbor();
        assert_eq!(from_slice::<Problem>(&b).unwrap(), p);
        // minimal: only code
        let mut e = Encoder::new();
        e.map(1);
        e.text("code");
        e.text("rate_limited");
        let q: Problem = from_slice(&e.into_vec()).unwrap();
        assert_eq!(q.status, 429);
        assert_eq!(q.r#type, "urn:fsync:error:rate_limited");
        // unknown keys ignored, but order still enforced
        let mut e = Encoder::new();
        e.map(2);
        e.text("code");
        e.text("rate_limited");
        e.text("zzzz_unknown");
        e.u64(1);
        assert!(from_slice::<Problem>(&e.into_vec()).is_ok());
        let mut e = Encoder::new();
        e.map(2);
        e.text("zzzz_unknown");
        e.u64(1);
        e.text("code");
        e.text("rate_limited");
        assert!(from_slice::<Problem>(&e.into_vec()).is_err());
    }
}
