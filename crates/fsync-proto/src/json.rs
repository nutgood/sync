//! JSON scalar encodings of the API Conventions page (encoding.md E-15.2, E-15.3):
//! `Hex`, `B64`, `Time` and `Date`, hand-written (no `hex`/`base64`/`chrono` dependency).

use core::fmt;

use serde::de::{self, Deserializer, Visitor};
use serde::{Deserialize, Serialize, Serializer};

// ---------------------------------------------------------------- Hex

const HEX: &[u8; 16] = b"0123456789abcdef";

/// Lowercase hex of `b`.
pub fn hex_encode(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len() * 2);
    for &x in b {
        s.push(HEX[(x >> 4) as usize] as char);
        s.push(HEX[(x & 15) as usize] as char);
    }
    s
}

fn hex_digit(c: u8) -> Option<u8> {
    match c {
        b'0'..=b'9' => Some(c - b'0'),
        b'a'..=b'f' => Some(c - b'a' + 10),
        _ => None,
    }
}

/// Strict lowercase hex decoding (E-15.2): even length, `[0-9a-f]` only; uppercase rejected.
pub fn hex_decode(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    if !b.len().is_multiple_of(2) {
        return None;
    }
    let mut out = Vec::with_capacity(b.len() / 2);
    for [hi, lo] in b.as_chunks::<2>().0 {
        out.push((hex_digit(*hi)? << 4) | hex_digit(*lo)?);
    }
    Some(out)
}

/// Strict hex decoding of exactly `N` bytes (`2N` digits).
pub fn hex_decode_fixed<const N: usize>(s: &str) -> Option<[u8; N]> {
    if s.len() != 2 * N {
        return None;
    }
    hex_decode(s)?.try_into().ok()
}

/// A fixed-size binary value carried as `Hex` in JSON (E-15.2).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Hex<const N: usize>(pub [u8; N]);

impl<const N: usize> fmt::Debug for Hex<N> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex_encode(&self.0))
    }
}

impl<const N: usize> Serialize for Hex<N> {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&hex_encode(&self.0))
    }
}

impl<'de, const N: usize> Deserialize<'de> for Hex<N> {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = <std::borrow::Cow<'de, str>>::deserialize(d)?;
        hex_decode_fixed::<N>(&s)
            .map(Hex)
            .ok_or_else(|| de::Error::custom(format!("expected {} lowercase hex digits", 2 * N)))
    }
}

/// A variable-length binary value carried as `Hex` in JSON.
#[derive(Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct HexBytes(pub Vec<u8>);

impl fmt::Debug for HexBytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&hex_encode(&self.0))
    }
}

impl Serialize for HexBytes {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&hex_encode(&self.0))
    }
}

impl<'de> Deserialize<'de> for HexBytes {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = <std::borrow::Cow<'de, str>>::deserialize(d)?;
        hex_decode(&s)
            .map(HexBytes)
            .ok_or_else(|| de::Error::custom("expected lowercase hex"))
    }
}

// ---------------------------------------------------------------- B64

const B64_ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

/// RFC 4648 section 5 base64url without padding.
pub fn b64_encode(b: &[u8]) -> String {
    let mut s = String::with_capacity(b.len().div_ceil(3) * 4);
    for c in b.chunks(3) {
        let n = (u32::from(c[0]) << 16)
            | (u32::from(*c.get(1).unwrap_or(&0)) << 8)
            | u32::from(*c.get(2).unwrap_or(&0));
        let chars = c.len() + 1;
        for i in 0..chars {
            s.push(B64_ALPHABET[((n >> (18 - 6 * i)) & 63) as usize] as char);
        }
    }
    s
}

fn b64_val(c: u8) -> Option<u32> {
    Some(u32::from(match c {
        b'A'..=b'Z' => c - b'A',
        b'a'..=b'z' => c - b'a' + 26,
        b'0'..=b'9' => c - b'0' + 52,
        b'-' => 62,
        b'_' => 63,
        _ => return None,
    }))
}

/// Strict base64url decoding (E-15.2): rejects padding, characters outside the alphabet,
/// length `mod 4 = 1`, and non-zero unused trailing bits.
pub fn b64_decode(s: &str) -> Option<Vec<u8>> {
    let b = s.as_bytes();
    if b.len() % 4 == 1 {
        return None;
    }
    let mut out = Vec::with_capacity(b.len() / 4 * 3 + 2);
    for c in b.chunks(4) {
        let mut n = 0u32;
        for (i, &x) in c.iter().enumerate() {
            n |= b64_val(x)? << (18 - 6 * i);
        }
        let bytes = c.len() - 1;
        let full = n.to_be_bytes();
        out.extend_from_slice(&full[1..1 + bytes]);
        // unused trailing bits must be zero
        let used_bits = 8 * bytes as u32;
        let total_bits = 6 * c.len() as u32;
        if total_bits > used_bits {
            let mask = (1u32 << (total_bits - used_bits)) - 1;
            let shift = 24 - total_bits;
            if (n >> shift) & mask != 0 {
                return None;
            }
        }
    }
    Some(out)
}

/// Binary carried as `B64` in JSON (E-15.2).
#[derive(Clone, PartialEq, Eq, Hash, Default)]
pub struct B64(pub Vec<u8>);

impl fmt::Debug for B64 {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "B64({} B)", self.0.len())
    }
}

impl Serialize for B64 {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&b64_encode(&self.0))
    }
}

impl<'de> Deserialize<'de> for B64 {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = <std::borrow::Cow<'de, str>>::deserialize(d)?;
        b64_decode(&s)
            .map(B64)
            .ok_or_else(|| de::Error::custom("expected unpadded base64url"))
    }
}

impl From<Vec<u8>> for B64 {
    fn from(v: Vec<u8>) -> Self {
        B64(v)
    }
}

// ---------------------------------------------------------------- Time

/// Days since 1970-01-01 of a civil date (proleptic Gregorian; Howard Hinnant's algorithm).
fn days_from_civil(y: i64, m: u32, d: u32) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let m = i64::from(m);
    let doy = (153 * (if m > 2 { m - 3 } else { m + 9 }) + 2) / 5 + i64::from(d) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 { mp + 3 } else { mp - 9 } as u32;
    (if m <= 2 { y + 1 } else { y }, m, d)
}

fn days_in_month(y: i64, m: u32) -> u32 {
    match m {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        _ => {
            if (y % 4 == 0 && y % 100 != 0) || y % 400 == 0 {
                29
            } else {
                28
            }
        }
    }
}

/// Latest representable time: 9999-12-31T23:59:59Z.
pub const MAX_TIME: u64 = 253_402_300_799;

/// API `Time`: seconds since the Unix epoch, UTC, as RFC 3339 `YYYY-MM-DDTHH:MM:SSZ`
/// (E-15.3).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default)]
pub struct Time(pub u64);

fn digits(b: &[u8]) -> Option<u32> {
    let mut v = 0u32;
    for &c in b {
        if !c.is_ascii_digit() {
            return None;
        }
        v = v * 10 + u32::from(c - b'0');
    }
    Some(v)
}

fn parse_date(b: &[u8]) -> Option<(i64, u32, u32)> {
    if b.len() != 10 || b[4] != b'-' || b[7] != b'-' {
        return None;
    }
    let y = i64::from(digits(&b[0..4])?);
    let m = digits(&b[5..7])?;
    let d = digits(&b[8..10])?;
    if !(1970..=9999).contains(&y) || !(1..=12).contains(&m) || d < 1 || d > days_in_month(y, m) {
        return None;
    }
    Some((y, m, d))
}

impl Time {
    /// A checked constructor: `None` past [`MAX_TIME`] (E-15.3 range 1970..=9999). Use it
    /// for times taken from untrusted input (e.g. a CBOR `time` or `expires`).
    pub fn new(secs: u64) -> Option<Time> {
        (secs <= MAX_TIME).then_some(Time(secs))
    }

    /// Whether the value is representable in RFC 3339 (E-15.3), i.e. `<= MAX_TIME`.
    pub fn in_range(self) -> bool {
        self.0 <= MAX_TIME
    }

    /// Formats as `YYYY-MM-DDTHH:MM:SSZ`; `None` past [`MAX_TIME`] (never clamped, so a
    /// formatted time always denotes the stored instant).
    pub fn to_rfc3339(self) -> Option<String> {
        if !self.in_range() {
            return None;
        }
        let t = self.0 as i64;
        let (y, m, d) = civil_from_days(t.div_euclid(86_400));
        let s = t.rem_euclid(86_400);
        Some(format!(
            "{y:04}-{m:02}-{d:02}T{:02}:{:02}:{:02}Z",
            s / 3600,
            (s / 60) % 60,
            s % 60
        ))
    }

    /// Parses `YYYY-MM-DDTHH:MM:SS[.f{1,9}]Z` (E-15.3): uppercase `T` and `Z` only, no other
    /// offsets, years 1970..=9999; a fraction is truncated to seconds.
    pub fn parse(s: &str) -> Option<Time> {
        let b = s.as_bytes();
        if b.len() < 20 || b[10] != b'T' || b[13] != b':' || b[16] != b':' {
            return None;
        }
        let (y, m, d) = parse_date(&b[0..10])?;
        let hh = digits(&b[11..13])?;
        let mm = digits(&b[14..16])?;
        let ss = digits(&b[17..19])?;
        if hh > 23 || mm > 59 || ss > 59 {
            return None;
        }
        let rest = &b[19..];
        match rest {
            [b'Z'] => {}
            [b'.', frac @ .., b'Z'] if (1..=9).contains(&frac.len()) => {
                digits(frac)?;
            }
            _ => return None,
        }
        let days = days_from_civil(y, m, d);
        let secs = days * 86_400 + i64::from(hh * 3600 + mm * 60 + ss);
        u64::try_from(secs).ok().map(Time)
    }
}

impl fmt::Debug for Time {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl fmt::Display for Time {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.to_rfc3339() {
            Some(t) => f.write_str(&t),
            None => write!(f, "<out-of-range time {}s>", self.0),
        }
    }
}

impl Serialize for Time {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self.to_rfc3339() {
            Some(t) => s.serialize_str(&t),
            None => Err(serde::ser::Error::custom(
                "time past 9999-12-31T23:59:59Z is not representable (E-15.3)",
            )),
        }
    }
}

impl<'de> Deserialize<'de> for Time {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        struct V;
        impl Visitor<'_> for V {
            type Value = Time;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("an RFC 3339 UTC time")
            }
            fn visit_str<E: de::Error>(self, v: &str) -> Result<Time, E> {
                Time::parse(v).ok_or_else(|| E::custom("invalid time"))
            }
        }
        d.deserialize_str(V)
    }
}

/// A calendar date `YYYY-MM-DD` (`Grant.expires`, E-15.3).
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Date {
    /// Year, 1970..=9999.
    pub y: u16,
    /// Month, 1..=12.
    pub m: u8,
    /// Day of month.
    pub d: u8,
}

impl Date {
    /// Parses `YYYY-MM-DD` strictly.
    pub fn parse(s: &str) -> Option<Date> {
        let (y, m, d) = parse_date(s.as_bytes())?;
        Some(Date {
            y: y as u16,
            m: m as u8,
            d: d as u8,
        })
    }

    /// 00:00:00Z of this date.
    pub fn start(self) -> Time {
        Time(
            (days_from_civil(i64::from(self.y), u32::from(self.m), u32::from(self.d)) * 86_400)
                as u64,
        )
    }

    /// End of a grant's validity: `expires + 1 day, 00:00:00Z` (E-14.6). A grant is valid
    /// while `now < valid_until()`.
    pub fn valid_until(self) -> Time {
        Time(self.start().0 + 86_400)
    }
}

impl fmt::Display for Date {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}-{:02}-{:02}", self.y, self.m, self.d)
    }
}

impl fmt::Debug for Date {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(self, f)
    }
}

impl Serialize for Date {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_string())
    }
}

impl<'de> Deserialize<'de> for Date {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = <std::borrow::Cow<'de, str>>::deserialize(d)?;
        Date::parse(&s).ok_or_else(|| de::Error::custom("expected YYYY-MM-DD"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// encoding E-15.2: Hex is lowercase, even length; uppercase rejected.
    #[test]
    fn hex_rules() {
        assert_eq!(hex_encode(&[0xab, 0x01]), "ab01");
        assert_eq!(hex_decode("ab01"), Some(vec![0xab, 1]));
        assert_eq!(hex_decode("AB01"), None);
        assert_eq!(hex_decode("abc"), None);
        assert_eq!(hex_decode("zz"), None);
        assert_eq!(hex_decode_fixed::<2>("ab01"), Some([0xab, 1]));
        assert_eq!(hex_decode_fixed::<2>("ab0102"), None);
        let h: Hex<2> = serde_json::from_str("\"ab01\"").unwrap();
        assert_eq!(h.0, [0xab, 1]);
        assert!(serde_json::from_str::<Hex<2>>("\"AB01\"").is_err());
        assert!(serde_json::from_str::<Hex<2>>("\"ab\"").is_err());
        assert_eq!(serde_json::to_string(&h).unwrap(), "\"ab01\"");
    }

    /// encoding E-15.2: base64url without padding; strict decoding.
    #[test]
    fn b64_rules() {
        // RFC 4648 section 10 vectors, base64url unpadded
        let v: &[(&str, &str)] = &[
            ("", ""),
            ("f", "Zg"),
            ("fo", "Zm8"),
            ("foo", "Zm9v"),
            ("foob", "Zm9vYg"),
            ("fooba", "Zm9vYmE"),
            ("foobar", "Zm9vYmFy"),
        ];
        for (p, e) in v {
            assert_eq!(b64_encode(p.as_bytes()), *e);
            assert_eq!(b64_decode(e).unwrap(), p.as_bytes());
        }
        assert_eq!(b64_encode(&[0xfb, 0xff]), "-_8");
        assert_eq!(b64_decode("-_8"), Some(vec![0xfb, 0xff]));
        assert_eq!(b64_decode("Zg=="), None, "padding");
        assert_eq!(b64_decode("Zm9vY"), None, "len mod 4 = 1");
        assert_eq!(b64_decode("Zh"), None, "non-zero trailing bits");
        assert_eq!(b64_decode("Zm9"), None, "non-zero trailing bits (2 B)");
        assert_eq!(b64_decode("Zm+v"), None, "standard alphabet");
        assert_eq!(b64_decode("Zm/v"), None);
        for n in 0..70usize {
            let data: Vec<u8> = (0..n).map(|i| (i * 37 + 11) as u8).collect();
            assert_eq!(b64_decode(&b64_encode(&data)).unwrap(), data);
        }
    }

    /// encoding E-15.3: Time format, fractions truncated, offsets rejected, range.
    #[test]
    fn time_rules() {
        assert_eq!(Time(0).to_rfc3339().unwrap(), "1970-01-01T00:00:00Z");
        let t = Time::parse("2026-12-16T21:00:00Z").unwrap();
        assert_eq!(t.to_rfc3339().unwrap(), "2026-12-16T21:00:00Z");
        assert_eq!(t.0, 1_797_454_800);
        assert_eq!(Time::parse("2026-12-16T21:00:00.999999999Z"), Some(t));
        assert_eq!(Time::parse("2026-12-16T21:00:00.5Z"), Some(t));
        assert_eq!(Time::parse("2026-12-16T21:00:00.Z"), None);
        assert_eq!(Time::parse("2026-12-16T21:00:00.1234567890Z"), None);
        assert_eq!(Time::parse("2026-12-16t21:00:00Z"), None);
        assert_eq!(Time::parse("2026-12-16T21:00:00z"), None);
        assert_eq!(Time::parse("2026-12-16T21:00:00+00:00"), None);
        assert_eq!(Time::parse("1969-12-31T23:59:59Z"), None);
        assert_eq!(Time::parse("2026-02-29T00:00:00Z"), None);
        assert!(Time::parse("2024-02-29T00:00:00Z").is_some());
        assert_eq!(Time::parse("2026-12-16T24:00:00Z"), None);
        assert_eq!(Time::parse("9999-12-31T23:59:59Z"), Some(Time(MAX_TIME)));
        for t in [0u64, 59, 86_399, 951_782_400, 1_797_454_800, MAX_TIME] {
            assert_eq!(Time::parse(&Time(t).to_rfc3339().unwrap()), Some(Time(t)));
        }
        // out of range: never clamped; serialization fails
        assert_eq!(Time::new(MAX_TIME), Some(Time(MAX_TIME)));
        assert_eq!(Time::new(MAX_TIME + 1), None);
        assert_eq!(Time(MAX_TIME + 1).to_rfc3339(), None);
        assert_eq!(Time(u64::MAX).to_rfc3339(), None);
        assert!(serde_json::to_string(&Time(u64::MAX)).is_err());
        assert!(format!("{:?}", Time(u64::MAX)).contains("out-of-range"));
        let j = serde_json::to_string(&t).unwrap();
        assert_eq!(j, "\"2026-12-16T21:00:00Z\"");
        assert_eq!(serde_json::from_str::<Time>(&j).unwrap(), t);
    }

    /// encoding E-15.3, E-14.6: dates and grant validity.
    #[test]
    fn date_rules() {
        let d = Date::parse("2027-12-31").unwrap();
        assert_eq!(d.to_string(), "2027-12-31");
        assert_eq!(
            d.valid_until().to_rfc3339().unwrap(),
            "2028-01-01T00:00:00Z"
        );
        assert_eq!(Date::parse("2027-13-01"), None);
        assert_eq!(Date::parse("2027-1-01"), None);
    }
}
