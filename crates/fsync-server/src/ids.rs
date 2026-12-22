//! Identifiers and wire formats (server.md S-2.2): strict `Hex` and `B64`, wire `Time`
//! (encoding.md E-15.3), server-minted opaque ids, session tokens and enrollment codes.

use fsync_proto::json::{self, Date, Time};

use crate::clock::Ms;

/// Errors from parsing wire identifiers and times. Callers map them to `invalid_request`.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WireError {
    #[error("invalid hex: {0}")]
    Hex(&'static str),
    #[error("invalid base64url")]
    B64,
    #[error("invalid time: {0}")]
    Time(&'static str),
}

/// Randomness failed (server.md S-2.2: "Failure is a 500").
#[derive(Debug, thiserror::Error)]
#[error("random source failed: {0}")]
pub struct RandomError(pub getrandom::Error);

/// `N` bytes from the OS random source.
pub fn random_bytes<const N: usize>() -> Result<[u8; N], RandomError> {
    let mut b = [0u8; N];
    getrandom::fill(&mut b).map_err(RandomError)?;
    Ok(b)
}

/// A uniformly random `u64` (helper for jitter and sampling).
pub fn random_u64() -> Result<u64, RandomError> {
    Ok(u64::from_le_bytes(random_bytes::<8>()?))
}

// ---------------------------------------------------------------------------------------
// Hex
// ---------------------------------------------------------------------------------------

/// Lowercase hex.
pub fn hex_encode(b: &[u8]) -> String {
    hex::encode(b)
}

/// Decodes lowercase hex of exactly `2 * N` digits (server.md S-2.2, encoding.md E-15.2:
/// uppercase and wrong lengths are rejected). Proto's parser (INT-5).
pub fn parse_hex<const N: usize>(s: &str) -> Result<[u8; N], WireError> {
    json::hex_decode_fixed::<N>(s).ok_or(WireError::Hex("not lowercase hex of the right length"))
}

/// Decodes lowercase hex of any even length.
pub fn parse_hex_vec(s: &str) -> Result<Vec<u8>, WireError> {
    json::hex_decode(s).ok_or(WireError::Hex("not lowercase hex of even length"))
}

// ---------------------------------------------------------------------------------------
// B64
// ---------------------------------------------------------------------------------------

/// base64url without padding (proto's encoder, INT-5).
pub fn b64_encode(b: &[u8]) -> String {
    json::b64_encode(b)
}

/// Strict base64url decoding: rejects padding, characters outside the alphabet, length
/// `mod 4 == 1` and non-zero unused trailing bits (server.md S-2.2, encoding.md E-15.2).
/// Proto's decoder (INT-5).
pub fn b64_decode(s: &str) -> Result<Vec<u8>, WireError> {
    json::b64_decode(s).ok_or(WireError::B64)
}

// ---------------------------------------------------------------------------------------
// Opaque ids, tokens, codes
// ---------------------------------------------------------------------------------------

/// Prefixes of server-minted opaque ids (server.md S-2.2).
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub enum IdPrefix {
    Session,
    Enrollment,
    Reservation,
    Lease,
}

impl IdPrefix {
    pub const fn as_str(self) -> &'static str {
        match self {
            IdPrefix::Session => "s",
            IdPrefix::Enrollment => "e",
            IdPrefix::Reservation => "r",
            IdPrefix::Lease => "l",
        }
    }
}

/// `<prefix>_<B64 of 16 random bytes>`.
pub fn mint_id(prefix: IdPrefix) -> Result<String, RandomError> {
    let r = random_bytes::<16>()?;
    Ok(format!("{}_{}", prefix.as_str(), b64_encode(&r)))
}

/// A new `session_token` (B64 of 32 random bytes, 43 chars) and its stored hash.
pub fn new_session_token() -> Result<(String, [u8; 32]), RandomError> {
    let token = b64_encode(&random_bytes::<32>()?);
    let h = token_hash(&token);
    Ok((token, h))
}

/// `token_hash = blake3::hash(token_ascii_bytes)`: only this is stored (server.md S-2.2).
pub fn token_hash(token: &str) -> [u8; 32] {
    *blake3::hash(token.as_bytes()).as_bytes()
}

/// Enrollment code `DDDD-DDDD`, uniform over 10^8: rejection-sample a `u32` below
/// 4,000,000,000, take it mod 10^8, zero-pad (server.md S-2.2).
pub fn enrollment_code() -> Result<String, RandomError> {
    enrollment_code_from(|| Ok(u32::from_le_bytes(random_bytes::<4>()?)))
}

fn enrollment_code_from(
    mut next: impl FnMut() -> Result<u32, RandomError>,
) -> Result<String, RandomError> {
    loop {
        let x = next()?;
        if x < 4_000_000_000 {
            let v = x % 100_000_000;
            return Ok(format!("{:04}-{:04}", v / 10_000, v % 10_000));
        }
    }
}

// ---------------------------------------------------------------------------------------
// Wire time (encoding.md E-15.3)
// ---------------------------------------------------------------------------------------

/// Largest representable second: 9999-12-31T23:59:59Z.
pub const MAX_WIRE_SECS: i64 = 253_402_300_799;

/// Formats `ms` as `YYYY-MM-DDTHH:MM:SSZ`, truncating milliseconds toward the past
/// (server.md S-2.2, encoding.md E-15.3). Values outside 1970..=9999 are clamped to the
/// range (the server never produces such times from a sane clock). Proto's `Time`
/// (INT-5).
pub fn format_time(ms: Ms) -> String {
    wire_secs(ms).to_rfc3339().unwrap_or_default()
}

/// Formats a date `YYYY-MM-DD` of the UTC day containing `ms`.
pub fn format_date(ms: Ms) -> String {
    let mut t = format_time(ms);
    t.truncate(10);
    t
}

fn wire_secs(ms: Ms) -> Time {
    let secs = ms.div_euclid(1000).clamp(0, MAX_WIRE_SECS);
    Time(u64::try_from(secs).unwrap_or(0))
}

/// Parses a wire `Time`: `YYYY-MM-DDTHH:MM:SS[.f{1,9}]Z`, `T` and `Z` uppercase, no other
/// offsets, years 1970..=9999; the fraction is truncated to seconds (encoding.md E-15.3).
/// Returns milliseconds (`s * 1000`). Proto's `Time::parse` (INT-5).
pub fn parse_time(s: &str) -> Result<Ms, WireError> {
    let t = Time::parse(s).ok_or(WireError::Time("not an RFC 3339 UTC time"))?;
    secs_ms(t.0)
}

/// Parses a `Date` `YYYY-MM-DD` (encoding.md E-15.3) to the ms of its 00:00:00Z.
pub fn parse_date(s: &str) -> Result<Ms, WireError> {
    let d = Date::parse(s).ok_or(WireError::Time("expected YYYY-MM-DD"))?;
    secs_ms(d.start().0)
}

fn secs_ms(secs: u64) -> Result<Ms, WireError> {
    i64::try_from(secs)
        .ok()
        .and_then(|s| s.checked_mul(1000))
        .ok_or(WireError::Time("out of range"))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// server.md S-2.2: Hex is lowercase with exact length.
    #[test]
    fn hex_strict() {
        assert_eq!(parse_hex::<2>("00ff"), Ok([0, 255]));
        assert!(parse_hex::<2>("00FF").is_err(), "uppercase rejected");
        assert!(parse_hex::<2>("00f").is_err());
        assert!(parse_hex::<2>("00ff00").is_err(), "wrong length");
        assert!(parse_hex::<2>("0g00").is_err());
        assert!(parse_hex::<2>("+0ff").is_err());
        assert!(parse_hex_vec("abc").is_err());
        assert_eq!(parse_hex_vec(""), Ok(vec![]));
        let id = [0xabu8; 16];
        assert_eq!(parse_hex::<16>(&hex_encode(&id)), Ok(id));
        assert_eq!(hex_encode(&id).len(), 32);
    }

    /// server.md S-2.2: B64 decoding MUST reject padding and non-canonical trailing bits.
    #[test]
    fn b64_strict() {
        assert_eq!(b64_decode("AQ"), Ok(vec![1]));
        assert_eq!(b64_decode(""), Ok(vec![]));
        assert_eq!(b64_decode("-_8"), Ok(vec![0xfb, 0xff]));
        assert!(b64_decode("AQ==").is_err(), "padding");
        assert!(b64_decode("AR").is_err(), "non-zero trailing bits");
        assert!(b64_decode("A").is_err(), "len mod 4 == 1");
        assert!(b64_decode("+/8").is_err(), "standard alphabet");
        assert!(b64_decode("AQ\n").is_err());
        for n in 0..40 {
            let v: Vec<u8> = (0..n).map(|i| (i * 37 + 11) as u8).collect();
            assert_eq!(b64_decode(&b64_encode(&v)), Ok(v));
        }
    }

    /// server.md S-2.2: opaque ids `<prefix>_<B64 16 random>`; session tokens 43 chars,
    /// stored as BLAKE3 of the ASCII token.
    #[test]
    fn opaque_ids_and_tokens() {
        for (p, c) in [
            (IdPrefix::Session, "s_"),
            (IdPrefix::Enrollment, "e_"),
            (IdPrefix::Reservation, "r_"),
            (IdPrefix::Lease, "l_"),
        ] {
            let id = mint_id(p).unwrap();
            assert!(id.starts_with(c));
            assert_eq!(b64_decode(&id[2..]).unwrap().len(), 16);
        }
        assert_ne!(
            mint_id(IdPrefix::Session).unwrap(),
            mint_id(IdPrefix::Session).unwrap()
        );
        let (tok, h) = new_session_token().unwrap();
        assert_eq!(tok.len(), 43);
        assert_eq!(b64_decode(&tok).unwrap().len(), 32);
        assert_eq!(h, *blake3::hash(tok.as_bytes()).as_bytes());
        assert_eq!(token_hash(&tok), h);
    }

    /// server.md S-2.2: enrollment code `DDDD-DDDD` by rejection sampling below 4e9.
    #[test]
    fn enrollment_code_sampling() {
        let code = enrollment_code().unwrap();
        assert_eq!(code.len(), 9);
        assert_eq!(&code[4..5], "-");
        assert!(
            code.bytes()
                .enumerate()
                .all(|(i, c)| i == 4 || c.is_ascii_digit())
        );

        // Values >= 4e9 are rejected, the next sample is used.
        let mut seq = vec![u32::MAX, 4_000_000_000, 12_345_678].into_iter();
        let c = enrollment_code_from(|| Ok(seq.next().unwrap())).unwrap();
        assert_eq!(c, "1234-5678");
        let mut seq = vec![3_999_999_999u32].into_iter();
        assert_eq!(
            enrollment_code_from(|| Ok(seq.next().unwrap())).unwrap(),
            "9999-9999"
        );
        let mut seq = vec![300_000_007u32].into_iter();
        assert_eq!(
            enrollment_code_from(|| Ok(seq.next().unwrap())).unwrap(),
            "0000-0007"
        );
    }

    /// encoding.md E-15.3: emitted as `YYYY-MM-DDTHH:MM:SSZ`, ms truncated toward the past.
    #[test]
    fn time_format() {
        assert_eq!(format_time(0), "1970-01-01T00:00:00Z");
        assert_eq!(format_time(999), "1970-01-01T00:00:00Z");
        assert_eq!(format_time(1_700_000_000_999), "2023-11-14T22:13:20Z");
        assert_eq!(format_time(951_782_400_000), "2000-02-29T00:00:00Z");
        assert_eq!(
            format_time(MAX_WIRE_SECS * 1000 + 999),
            "9999-12-31T23:59:59Z"
        );
        assert_eq!(format_time(-1), "1970-01-01T00:00:00Z", "clamped");
        assert_eq!(format_time(i64::MAX), "9999-12-31T23:59:59Z", "clamped");
        assert_eq!(format_date(1_700_000_000_999), "2023-11-14");
    }

    /// encoding.md E-15.3: accepted with optional 1-9 digit fraction, `Z` only, years
    /// 1970..9999.
    #[test]
    fn time_parse() {
        assert_eq!(parse_time("1970-01-01T00:00:00Z"), Ok(0));
        assert_eq!(parse_time("2023-11-14T22:13:20Z"), Ok(1_700_000_000_000));
        assert_eq!(parse_time("2023-11-14T22:13:20.9Z"), Ok(1_700_000_000_000));
        assert_eq!(
            parse_time("2023-11-14T22:13:20.123456789Z"),
            Ok(1_700_000_000_000)
        );
        assert_eq!(parse_time("2000-02-29T00:00:00Z"), Ok(951_782_400_000));
        assert_eq!(parse_time("9999-12-31T23:59:59Z"), Ok(MAX_WIRE_SECS * 1000));
        for bad in [
            "2023-11-14T22:13:20.1234567890Z",
            "2023-11-14T22:13:20.Z",
            "2023-11-14T22:13:20",
            "2023-11-14T22:13:20z",
            "2023-11-14t22:13:20Z",
            "2023-11-14 22:13:20Z",
            "2023-11-14T22:13:20+00:00",
            "2023-11-14T22:13:60Z",
            "2023-11-14T24:00:00Z",
            "2023-02-29T00:00:00Z",
            "1900-02-29T00:00:00Z",
            "1969-12-31T23:59:59Z",
            "2023-13-01T00:00:00Z",
            "2023-00-01T00:00:00Z",
            "2023-01-00T00:00:00Z",
            "+023-01-01T00:00:00Z",
            "2023-1-01T00:00:00Z",
            "2023-11-14T22:13:20.1a3Z",
            "",
        ] {
            assert!(parse_time(bad).is_err(), "{bad}");
        }
        assert_eq!(
            parse_date("2026-12-16"),
            Ok(parse_time("2026-12-16T00:00:00Z").unwrap())
        );
        assert!(parse_date("2026-12-16T").is_err());
        assert!(parse_date("2026-02-30").is_err());
    }

    /// Round trip over a wide range of days, including leap years.
    #[test]
    fn time_round_trip() {
        let mut s: i64 = 0;
        while s <= MAX_WIRE_SECS {
            let ms = s * 1000;
            assert_eq!(parse_time(&format_time(ms)), Ok(ms));
            s += 86_400 * 37 + 3_661;
        }
        for days in 0..(400 * 366) {
            let ms = days * 86_400_000;
            assert_eq!(parse_date(&format_date(ms)), Ok(ms));
        }
    }
}
