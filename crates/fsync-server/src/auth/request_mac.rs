//! Request MAC headers and checks (server.md S-7.3, crypto.md C-17.3).
//!
//! Headers: `Authorization: FSync <session_token>`, `FSync-Timestamp: <unix
//! seconds>`, `FSync-MAC: <B64 of 32 bytes>`. The MAC itself is computed and compared
//! only by `fsync_crypto::session::SessionKey::verify_request_mac` (S-18 P-9); this
//! module parses the headers and applies the 60-second window.

use axum::http::HeaderMap;
use fsync_crypto::secret::SessionKey;
use fsync_crypto::session::{MAX_CLOCK_SKEW_SECS, parse_timestamp, timestamp_in_window};
use fsync_proto::json::b64_decode;

use crate::clock::Ms;
use crate::error::ApiError;

pub const H_TIMESTAMP: &str = "fsync-timestamp";
pub const H_MAC: &str = "fsync-mac";
pub const H_ID_TOKEN: &str = "fsync-id-token";
/// Session scheme (case-sensitive, single space, S-7.1).
pub const SCHEME_SESSION: &str = "FSync ";
/// Link scheme (case-sensitive, single space, S-7.1).
pub const SCHEME_LINK: &str = "FSync-Link ";

/// Which credential the `Authorization` header carries.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthScheme {
    None,
    Session(String),
    Link(String),
    /// Present but neither scheme (or not visible ASCII).
    Other,
}

/// Classifies `Authorization` (S-7.1: `FSync` vs `FSync-Link`).
pub fn auth_scheme(headers: &HeaderMap) -> AuthScheme {
    let Some(v) = headers.get(axum::http::header::AUTHORIZATION) else {
        return AuthScheme::None;
    };
    let Ok(s) = v.to_str() else {
        return AuthScheme::Other;
    };
    if let Some(t) = s.strip_prefix(SCHEME_LINK) {
        AuthScheme::Link(t.to_string())
    } else if let Some(t) = s.strip_prefix(SCHEME_SESSION) {
        AuthScheme::Session(t.to_string())
    } else {
        AuthScheme::Other
    }
}

/// Parsed session headers (S-7.3 step 1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionHeaders {
    pub token: String,
    pub timestamp: u64,
    pub mac: [u8; 32],
}

fn header<'a>(h: &'a HeaderMap, name: &str) -> Option<&'a str> {
    let mut it = h.get_all(name).iter();
    let v = it.next()?;
    if it.next().is_some() {
        return None; // duplicated: ambiguous
    }
    v.to_str().ok()
}

impl SessionHeaders {
    /// Step 1: all three headers present, the token non-empty, the timestamp decimal
    /// unix seconds (no sign, no leading zero), the MAC strict B64 of exactly 32 bytes.
    pub fn parse(h: &HeaderMap) -> Result<Self, ApiError> {
        let AuthScheme::Session(token) = auth_scheme(h) else {
            return Err(ApiError::unauthorized());
        };
        if token.is_empty() || token.len() > 256 || token.contains(' ') {
            return Err(ApiError::unauthorized());
        }
        let timestamp = header(h, H_TIMESTAMP)
            .and_then(parse_timestamp)
            .ok_or_else(ApiError::unauthorized)?;
        let mac: [u8; 32] = header(h, H_MAC)
            .and_then(b64_decode)
            .and_then(|b| b.try_into().ok())
            .ok_or_else(ApiError::unauthorized)?;
        Ok(SessionHeaders {
            token,
            timestamp,
            mac,
        })
    }

    /// Step 2: `|now/1000 - timestamp| <= 60`.
    pub fn check_skew(&self, now_ms: Ms) -> Result<(), ApiError> {
        let now = u64::try_from(now_ms.div_euclid(1000)).unwrap_or(0);
        if timestamp_in_window(now, self.timestamp) {
            Ok(())
        } else {
            Err(ApiError::unauthorized().detail(format!(
                "timestamp more than {MAX_CLOCK_SKEW_SECS} s from the server clock"
            )))
        }
    }

    /// Step 4: constant-time MAC comparison over method, target (path and query exactly
    /// as received), body hash and timestamp.
    pub fn verify(
        &self,
        key: &SessionKey,
        method: &str,
        target: &str,
        body_hash: &[u8; 32],
    ) -> Result<(), ApiError> {
        key.verify_request_mac(method, target, body_hash, self.timestamp, &self.mac)
            .map_err(|_| ApiError::unauthorized())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use fsync_crypto::session::body_hash;
    use fsync_proto::json::b64_encode;

    fn headers(auth: &str, ts: &str, mac: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("authorization", HeaderValue::from_str(auth).unwrap());
        h.insert(H_TIMESTAMP, HeaderValue::from_str(ts).unwrap());
        h.insert(H_MAC, HeaderValue::from_str(mac).unwrap());
        h
    }

    /// server.md S-7.3 step 1: malformed headers are `unauthorized`.
    #[test]
    fn parse_rejects_malformed() {
        let mac = b64_encode(&[7u8; 32]);
        assert!(SessionHeaders::parse(&headers("FSync tok", "1700000000", &mac)).is_ok());
        for (a, t, m) in [
            ("fsync tok", "1700000000", mac.as_str()), // scheme is case-sensitive
            ("FSync  tok", "1700000000", &mac),        // double space
            ("FSync-Link tok", "1700000000", &mac),
            ("FSync tok", "+1700000000", &mac),
            ("FSync tok", "01700000000", &mac),
            ("FSync tok", "17e8", &mac),
            ("FSync tok", "1700000000", "AAAA"), // 3 bytes
            ("FSync tok", "1700000000", &format!("{mac}=")), // padding
        ] {
            assert!(
                SessionHeaders::parse(&headers(a, t, m)).is_err(),
                "{a:?} {t:?} {m:?}"
            );
        }
        let mut h = headers("FSync tok", "1700000000", &mac);
        h.append(H_MAC, HeaderValue::from_str(&mac).unwrap());
        assert!(SessionHeaders::parse(&h).is_err(), "duplicated MAC header");
        h = HeaderMap::new();
        assert!(SessionHeaders::parse(&h).is_err());
    }

    /// server.md S-7.3 step 2 / spec API Conventions: a timestamp more than 60 s from the
    /// server clock is rejected, 60 s exactly is accepted.
    #[test]
    fn skew_window_60s() {
        let mut s = SessionHeaders {
            token: "t".into(),
            timestamp: 1_000_000,
            mac: [0; 32],
        };
        assert!(s.check_skew(1_000_060_999).is_ok());
        assert!(s.check_skew(1_000_061_000).is_err());
        assert!(s.check_skew(999_940_000).is_ok());
        assert!(s.check_skew(999_939_999).is_err());
        s.timestamp = u64::MAX;
        assert!(s.check_skew(0).is_err());
    }

    /// crypto.md C-17.3: the MAC binds method, target, body hash and timestamp.
    #[test]
    fn mac_binds_request() {
        let key = SessionKey::from_bytes([9u8; 32]);
        let bh = body_hash(b"{}");
        let mac = key.request_mac("POST", "/v1/x?a=1", &bh, 42);
        let s = SessionHeaders {
            token: "t".into(),
            timestamp: 42,
            mac,
        };
        assert!(s.verify(&key, "POST", "/v1/x?a=1", &bh).is_ok());
        assert!(s.verify(&key, "PUT", "/v1/x?a=1", &bh).is_err());
        assert!(s.verify(&key, "POST", "/v1/x?a=2", &bh).is_err());
        assert!(
            s.verify(&key, "POST", "/v1/x?a=1", &body_hash(b"{ }"))
                .is_err()
        );
        let other = SessionKey::from_bytes([8u8; 32]);
        assert!(s.verify(&other, "POST", "/v1/x?a=1", &bh).is_err());
    }
}
