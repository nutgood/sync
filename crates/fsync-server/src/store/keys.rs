//! Order-preserving key codec (server.md S-4.1, amended by Implementation note
//! server-store-1).
//!
//! A key is the concatenation of its components:
//!
//! | Component | Encoding |
//! | --- | --- |
//! | `id16`, `id32` | the raw 16 or 32 bytes |
//! | `u16`, `u32`, `u64` | big-endian, fixed width |
//! | `ms` | the `Ms` value as `u64` big-endian (values are >= 0) |
//! | `str` | UTF-8 bytes, every `0x00` replaced by `0x00 0xFF`, then the terminator `0x00 0x00` |
//!
//! The two-byte `str` terminator (server-store-1) makes the encoding prefix-free: with a
//! one-byte `0x00` terminator, `str("a")` = `61 00` would be a prefix of
//! `str("a\0")` = `61 00 FF 00`, so a prefix scan for one string would return rows of
//! another, and a following fixed-width component starting with `0xFF` would be
//! ambiguous to decode. Byte order still equals component-wise order.

use super::{StoreError, Table};
use crate::clock::Ms;

/// Key builder (server.md S-4.1).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct K(Vec<u8>);

impl K {
    pub fn new() -> K {
        K(Vec::with_capacity(64))
    }

    /// Raw bytes (`id16`, `id32` or any fixed-width component).
    pub fn id(mut self, b: &[u8]) -> K {
        self.0.extend_from_slice(b);
        self
    }

    pub fn u16(mut self, v: u16) -> K {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }

    pub fn u32(mut self, v: u32) -> K {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }

    pub fn u64(mut self, v: u64) -> K {
        self.0.extend_from_slice(&v.to_be_bytes());
        self
    }

    /// `Ms` as `u64` big-endian. Negative values (never produced by a sane clock) are
    /// clamped to 0 so that the order of valid times is preserved.
    pub fn ms(self, v: Ms) -> K {
        self.u64(u64::try_from(v).unwrap_or(0))
    }

    /// Escaped, terminated string.
    pub fn str(mut self, s: &str) -> K {
        for &b in s.as_bytes() {
            if b == 0 {
                self.0.extend_from_slice(&[0x00, 0xFF]);
            } else {
                self.0.push(b);
            }
        }
        self.0.extend_from_slice(&[0x00, 0x00]);
        self
    }

    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }

    pub fn into_vec(self) -> Vec<u8> {
        self.0
    }
}

impl From<K> for Vec<u8> {
    fn from(k: K) -> Vec<u8> {
        k.0
    }
}

/// Inverse of [`K`]. Every read fails with `StoreError::Corrupt` on truncated or
/// malformed input.
#[derive(Clone, Debug)]
pub struct KeyReader<'a> {
    table: &'static str,
    rest: &'a [u8],
}

impl<'a> KeyReader<'a> {
    pub fn new(t: Table, key: &'a [u8]) -> Self {
        KeyReader {
            table: t.name(),
            rest: key,
        }
    }

    fn err(&self, msg: &str) -> StoreError {
        StoreError::Corrupt {
            table: self.table,
            msg: format!("key: {msg}"),
        }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], StoreError> {
        if self.rest.len() < n {
            return Err(self.err("truncated"));
        }
        let (a, b) = self.rest.split_at(n);
        self.rest = b;
        Ok(a)
    }

    /// A fixed-width raw component.
    pub fn id<const N: usize>(&mut self) -> Result<[u8; N], StoreError> {
        let b = self.take(N)?;
        let mut out = [0u8; N];
        out.copy_from_slice(b);
        Ok(out)
    }

    pub fn u16(&mut self) -> Result<u16, StoreError> {
        Ok(u16::from_be_bytes(self.id::<2>()?))
    }

    pub fn u32(&mut self) -> Result<u32, StoreError> {
        Ok(u32::from_be_bytes(self.id::<4>()?))
    }

    pub fn u64(&mut self) -> Result<u64, StoreError> {
        Ok(u64::from_be_bytes(self.id::<8>()?))
    }

    pub fn ms(&mut self) -> Result<Ms, StoreError> {
        let v = self.u64()?;
        Ms::try_from(v).map_err(|_| self.err("ms out of range"))
    }

    pub fn str(&mut self) -> Result<String, StoreError> {
        let mut out = Vec::new();
        let mut i = 0;
        loop {
            let Some(&b) = self.rest.get(i) else {
                return Err(self.err("unterminated string"));
            };
            if b != 0 {
                out.push(b);
                i += 1;
                continue;
            }
            match self.rest.get(i + 1) {
                Some(0x00) => {
                    self.rest = &self.rest[i + 2..];
                    break;
                }
                Some(0xFF) => {
                    out.push(0);
                    i += 2;
                }
                Some(_) => return Err(self.err("invalid string escape")),
                None => return Err(self.err("unterminated string")),
            }
        }
        String::from_utf8(out).map_err(|_| self.err("string is not UTF-8"))
    }

    /// Unread bytes.
    pub fn rest(&self) -> &'a [u8] {
        self.rest
    }

    /// Fails unless every byte was consumed.
    pub fn finish(self) -> Result<(), StoreError> {
        if self.rest.is_empty() {
            Ok(())
        } else {
            Err(self.err("trailing bytes"))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// server.md S-4.1: fixed-width big-endian integers and raw ids.
    #[test]
    fn fixed_width_components() {
        let k = K::new()
            .id(&[7u8; 16])
            .u16(0x0102)
            .u32(0x0304_0506)
            .u64(0x0708_090a_0b0c_0d0e)
            .ms(1_700_000_000_000)
            .into_vec();
        assert_eq!(k.len(), 16 + 2 + 4 + 8 + 8);
        assert_eq!(&k[16..18], &[1, 2]);
        assert_eq!(&k[18..22], &[3, 4, 5, 6]);
        let mut r = KeyReader::new(Table::Log, &k);
        assert_eq!(r.id::<16>().unwrap(), [7u8; 16]);
        assert_eq!(r.u16().unwrap(), 0x0102);
        assert_eq!(r.u32().unwrap(), 0x0304_0506);
        assert_eq!(r.u64().unwrap(), 0x0708_090a_0b0c_0d0e);
        assert_eq!(r.ms().unwrap(), 1_700_000_000_000);
        r.finish().unwrap();
        assert_eq!(K::new().ms(-5).into_vec(), vec![0u8; 8]);
    }

    /// server.md S-4.1 / server-store-1: string escape and terminator.
    #[test]
    fn string_encoding() {
        assert_eq!(K::new().str("").into_vec(), [0, 0]);
        assert_eq!(K::new().str("ab").into_vec(), [b'a', b'b', 0, 0]);
        assert_eq!(K::new().str("a\0b").into_vec(), [b'a', 0, 0xFF, b'b', 0, 0]);
        for s in [
            "",
            "a",
            "a\0",
            "\0\0",
            "héllo",
            "x\0\0y",
            "org.example.drive",
        ] {
            let k = K::new().str(s).id(&[0xFF; 4]).str(s).into_vec();
            let mut r = KeyReader::new(Table::Idem, &k);
            assert_eq!(r.str().unwrap(), s);
            assert_eq!(r.id::<4>().unwrap(), [0xFF; 4]);
            assert_eq!(r.str().unwrap(), s);
            r.finish().unwrap();
        }
    }

    /// server.md S-4.1: byte order of encoded keys equals component-wise order.
    #[test]
    fn order_preserving() {
        let strs = [
            "", "\0", "\0\0", "\0a", "a", "a\0", "a\0\0", "a\0b", "aa", "ab", "b", "é",
        ];
        for a in strs {
            for b in strs {
                for (x, y) in [(0u32, 0u32), (0, 1), (1, 0), (0x00FF, 0x0100)] {
                    let ka = K::new().str(a).u32(x).into_vec();
                    let kb = K::new().str(b).u32(y).into_vec();
                    let want = (a.as_bytes(), x).cmp(&(b.as_bytes(), y));
                    assert_eq!(ka.cmp(&kb), want, "{a:?},{x} vs {b:?},{y}");
                }
            }
        }
        let nums = [0u64, 1, 255, 256, 65_535, u64::MAX - 1, u64::MAX];
        for a in nums {
            for b in nums {
                assert_eq!(
                    K::new().u64(a).into_vec().cmp(&K::new().u64(b).into_vec()),
                    a.cmp(&b)
                );
            }
        }
    }

    /// server-store-1: the encoding of one string is never a prefix of another's, so a
    /// prefix scan for `email` cannot match rows of `email\0...`.
    #[test]
    fn string_encoding_is_prefix_free() {
        let strs = ["", "\0", "a", "a\0", "a\0\0", "ab", "a\u{ff}"];
        for a in strs {
            for b in strs {
                if a != b {
                    let ka = K::new().str(a).into_vec();
                    let kb = K::new().str(b).id(&[0xFF, 0x00, 0x00]).into_vec();
                    assert!(!kb.starts_with(&ka), "{a:?} prefix of {b:?}");
                }
            }
        }
    }

    /// Adversarial key bytes are rejected, never panic.
    #[test]
    fn malformed_keys() {
        let r = |b: &[u8]| KeyReader::new(Table::Identity, b).str();
        assert!(r(b"abc").is_err(), "unterminated");
        assert!(r(b"abc\0").is_err(), "half terminator");
        assert!(r(b"a\0\x01").is_err(), "bad escape");
        assert!(r(&[0xC3, 0x28, 0, 0]).is_err(), "invalid UTF-8");
        assert!(matches!(
            r(b"x"),
            Err(StoreError::Corrupt {
                table: "identity",
                ..
            })
        ));
        assert!(KeyReader::new(Table::Log, &[1, 2, 3]).u32().is_err());
        assert!(KeyReader::new(Table::Log, &[0xFF; 8]).ms().is_err());
        let mut rd = KeyReader::new(Table::Log, &[0, 0, 0, 1, 9]);
        assert_eq!(rd.u32().unwrap(), 1);
        assert_eq!(rd.rest(), &[9]);
        assert!(rd.finish().is_err(), "trailing bytes");
        // Fuzz-ish: random bytes never panic.
        let mut x: u32 = 12345;
        for _ in 0..2000 {
            let n = (x % 12) as usize;
            let bytes: Vec<u8> = (0..n)
                .map(|_| {
                    x = x.wrapping_mul(1_103_515_245).wrapping_add(12_345);
                    (x >> 16) as u8 % 4
                })
                .collect();
            let mut rd = KeyReader::new(Table::Idem, &bytes);
            let _ = rd.str().and_then(|_| rd.str());
        }
    }
}
