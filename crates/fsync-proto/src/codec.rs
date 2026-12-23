//! FS-CBOR: the deterministic CBOR profile of encoding.md E-2, hand-written (E-2.1).
//!
//! The encoder always emits canonical bytes (shortest heads, definite lengths; callers write
//! map keys in canonical order, E-2.3). The decoder rejects every non-canonical input, so
//! decoding is injective and `encode(decode(b)) == b` for every accepted `b` (E-2.7).

use core::fmt;

/// Maximum nesting depth of a generic item (E-2.7).
pub const MAX_DEPTH: usize = 32;

/// Every decoding failure (encoding.md E-16.1).
#[derive(Debug, thiserror::Error, PartialEq, Eq, Clone)]
pub enum DecodeError {
    /// The input ended inside an item.
    #[error("unexpected end of input")]
    Truncated,
    /// A head argument was not in its shortest form (E-2.3 rule 1).
    #[error("non-shortest head")]
    NonCanonicalHead,
    /// A forbidden item: tag, float, simple value, indefinite length, reserved info (E-2.2).
    #[error("forbidden item (major {major}, info {info})")]
    Forbidden {
        /// Major type.
        major: u8,
        /// Additional information.
        info: u8,
    },
    /// The item has another type than the one required.
    #[error("expected {expected}")]
    UnexpectedType {
        /// The required type.
        expected: &'static str,
    },
    /// A text string is not valid UTF-8 (E-2.3 rule 4).
    #[error("invalid UTF-8")]
    InvalidUtf8,
    /// Map keys out of canonical order or duplicated (E-2.3 rule 3).
    #[error("map keys out of canonical order or duplicated")]
    KeyOrder,
    /// A key the structure does not define (strict structures, E-2.5).
    #[error("unknown key {0}")]
    UnknownKey(String),
    /// A required key is absent.
    #[error("missing key {0}")]
    MissingKey(&'static str),
    /// A fixed-size byte string has another length (E-2.6).
    #[error("wrong length: expected {expected}, got {got}")]
    WrongLength {
        /// Required length.
        expected: usize,
        /// Actual length.
        got: usize,
    },
    /// An integer outside the field's range (E-2.6).
    #[error("integer out of range")]
    OutOfRange,
    /// Bytes after the top-level item (E-2.3 rule 5) or after an embedded item (rule 6).
    #[error("trailing bytes")]
    TrailingBytes,
    /// Nesting deeper than [`MAX_DEPTH`] (E-2.7).
    #[error("nesting too deep")]
    TooDeep,
    /// An L1 rule violation (E-2.8).
    #[error("invalid value: {0}")]
    Invalid(&'static str),
}

/// Result of decoding.
pub type Result<T> = core::result::Result<T, DecodeError>;

const MAJOR_UINT: u8 = 0;
const MAJOR_NINT: u8 = 1;
const MAJOR_BYTES: u8 = 2;
const MAJOR_TEXT: u8 = 3;
const MAJOR_ARRAY: u8 = 4;
const MAJOR_MAP: u8 = 5;
const MAJOR_TAG: u8 = 6;
const MAJOR_SIMPLE: u8 = 7;

const FALSE: u8 = 0xf4;
const TRUE: u8 = 0xf5;
const NULL: u8 = 0xf6;

/// Canonical encoder (E-16.1).
#[derive(Default, Clone)]
pub struct Encoder {
    buf: Vec<u8>,
}

impl fmt::Debug for Encoder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Encoder({} bytes)", self.buf.len())
    }
}

impl Encoder {
    /// An empty encoder.
    pub fn new() -> Self {
        Encoder { buf: Vec::new() }
    }

    /// Preallocate space for a known-size message or sequence.
    pub fn with_capacity(capacity: usize) -> Self {
        Encoder {
            buf: Vec::with_capacity(capacity),
        }
    }

    fn head(&mut self, major: u8, v: u64) {
        let m = major << 5;
        if v < 24 {
            self.buf.push(m | v as u8);
        } else if v <= 0xff {
            self.buf.push(m | 24);
            self.buf.push(v as u8);
        } else if v <= 0xffff {
            self.buf.push(m | 25);
            self.buf.extend_from_slice(&(v as u16).to_be_bytes());
        } else if v <= 0xffff_ffff {
            self.buf.push(m | 26);
            self.buf.extend_from_slice(&(v as u32).to_be_bytes());
        } else {
            self.buf.push(m | 27);
            self.buf.extend_from_slice(&v.to_be_bytes());
        }
    }

    /// Unsigned integer (major 0).
    pub fn u64(&mut self, v: u64) {
        self.head(MAJOR_UINT, v);
    }

    /// Signed integer: major 0 when non-negative, else major 1.
    pub fn i64(&mut self, v: i64) {
        if v >= 0 {
            self.head(MAJOR_UINT, v as u64);
        } else {
            // -1 - v never overflows for v < 0.
            self.head(MAJOR_NINT, (-1 - v) as u64);
        }
    }

    /// `true` / `false`.
    pub fn bool(&mut self, v: bool) {
        self.buf.push(if v { TRUE } else { FALSE });
    }

    /// `null`.
    pub fn null(&mut self) {
        self.buf.push(NULL);
    }

    /// Byte string.
    pub fn bytes(&mut self, v: &[u8]) {
        self.head(MAJOR_BYTES, v.len() as u64);
        self.buf.extend_from_slice(v);
    }

    /// Byte-string head only; the caller appends exactly `len` bytes (streaming).
    pub fn bytes_head(&mut self, len: u64) {
        self.head(MAJOR_BYTES, len);
    }

    /// Text string.
    pub fn text(&mut self, v: &str) {
        self.head(MAJOR_TEXT, v.len() as u64);
        self.buf.extend_from_slice(v.as_bytes());
    }

    /// Array head; the caller writes `len` items.
    pub fn array(&mut self, len: usize) {
        self.head(MAJOR_ARRAY, len as u64);
    }

    /// Map head; the caller writes `len` key/value pairs in canonical key order.
    pub fn map(&mut self, len: usize) {
        self.head(MAJOR_MAP, len as u64);
    }

    /// `bstr .cbor T`: the canonical encoding of `v` as a byte string (E-2.3 rule 6).
    pub fn embedded<T: Encode + ?Sized>(&mut self, v: &T) {
        let inner = v.to_cbor();
        self.bytes(&inner);
    }

    /// Appends an already-canonical item verbatim.
    pub fn raw(&mut self, canonical_item: &[u8]) {
        self.buf.extend_from_slice(canonical_item);
    }

    /// Current length of the output.
    pub fn len(&self) -> usize {
        self.buf.len()
    }

    /// Whether nothing has been written.
    pub fn is_empty(&self) -> bool {
        self.buf.is_empty()
    }

    /// The encoded bytes.
    pub fn into_vec(self) -> Vec<u8> {
        self.buf
    }
}

/// Writes a map with dynamic keys: sorts entries by encoded key bytes (E-2.3 rule 3).
/// Duplicate keys are a programming error (debug assertion); in release builds the first of
/// equal keys is kept so the output stays canonical.
pub fn encode_map_sorted(e: &mut Encoder, entries: impl IntoIterator<Item = (Vec<u8>, Vec<u8>)>) {
    let mut v: Vec<(Vec<u8>, Vec<u8>)> = entries.into_iter().collect();
    v.sort_by(|a, b| a.0.cmp(&b.0));
    let before = v.len();
    v.dedup_by(|a, b| a.0 == b.0);
    debug_assert_eq!(before, v.len(), "duplicate map keys");
    e.map(v.len());
    for (k, val) in v {
        e.raw(&k);
        e.raw(&val);
    }
}

/// A value with a canonical FS-CBOR encoding.
pub trait Encode {
    /// Writes the canonical encoding.
    fn encode(&self, e: &mut Encoder);
    /// The canonical encoding as bytes.
    fn to_cbor(&self) -> Vec<u8> {
        let mut e = Encoder::new();
        self.encode(&mut e);
        e.into_vec()
    }
}

/// A value decodable from FS-CBOR with every check of E-2.
pub trait Decode: Sized {
    /// Decodes one item, consuming exactly its bytes.
    fn decode(d: &mut Decoder<'_>) -> Result<Self>;

    /// Decodes exactly one canonical item filling `bytes` (server.md P-1 name for
    /// [`from_slice`]).
    fn decode_canonical(bytes: &[u8]) -> Result<Self> {
        from_slice(bytes)
    }
}

/// Strict decoder over a byte slice (E-16.1).
#[derive(Clone)]
pub struct Decoder<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl fmt::Debug for Decoder<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Decoder({}/{})", self.pos, self.buf.len())
    }
}

struct Head {
    major: u8,
    info: u8,
    arg: u64,
}

impl<'a> Decoder<'a> {
    /// A decoder positioned at the start of `buf`.
    pub fn new(buf: &'a [u8]) -> Self {
        Decoder { buf, pos: 0 }
    }

    /// Whether every byte has been consumed.
    pub fn is_at_end(&self) -> bool {
        self.pos >= self.buf.len()
    }

    /// Requires that every byte has been consumed (else [`DecodeError::TrailingBytes`]).
    pub fn finish(&self) -> Result<()> {
        if self.is_at_end() {
            Ok(())
        } else {
            Err(DecodeError::TrailingBytes)
        }
    }

    /// Current offset.
    pub fn position(&self) -> usize {
        self.pos
    }

    fn remaining(&self) -> usize {
        self.buf.len().saturating_sub(self.pos)
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8]> {
        if self.remaining() < n {
            return Err(DecodeError::Truncated);
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    /// Reads and validates one head, without consuming string contents.
    fn read_head(&mut self) -> Result<Head> {
        let b = self.take(1)?[0];
        let major = b >> 5;
        let info = b & 0x1f;
        if major == MAJOR_TAG {
            return Err(DecodeError::Forbidden { major, info });
        }
        if major == MAJOR_SIMPLE {
            return match info {
                20..=22 => Ok(Head {
                    major,
                    info,
                    arg: u64::from(info),
                }),
                _ => Err(DecodeError::Forbidden { major, info }),
            };
        }
        let arg = match info {
            0..=23 => u64::from(info),
            24 => {
                let v = u64::from(self.take(1)?[0]);
                if v < 24 {
                    return Err(DecodeError::NonCanonicalHead);
                }
                v
            }
            25 => {
                let s = self.take(2)?;
                let v = u64::from(u16::from_be_bytes([s[0], s[1]]));
                if v <= 0xff {
                    return Err(DecodeError::NonCanonicalHead);
                }
                v
            }
            26 => {
                let s = self.take(4)?;
                let v = u64::from(u32::from_be_bytes([s[0], s[1], s[2], s[3]]));
                if v <= 0xffff {
                    return Err(DecodeError::NonCanonicalHead);
                }
                v
            }
            27 => {
                let s = self.take(8)?;
                let mut a = [0u8; 8];
                a.copy_from_slice(s);
                let v = u64::from_be_bytes(a);
                if v <= 0xffff_ffff {
                    return Err(DecodeError::NonCanonicalHead);
                }
                v
            }
            _ => return Err(DecodeError::Forbidden { major, info }),
        };
        Ok(Head { major, info, arg })
    }

    fn peek_byte(&self) -> Result<u8> {
        self.buf
            .get(self.pos)
            .copied()
            .ok_or(DecodeError::Truncated)
    }

    /// The major type of the next item, without consuming it.
    pub fn peek_major(&self) -> Result<u8> {
        Ok(self.peek_byte()? >> 5)
    }

    fn expect_head(&mut self, major: u8, expected: &'static str) -> Result<u64> {
        let start = self.pos;
        let h = self.read_head()?;
        if h.major != major {
            self.pos = start;
            return Err(DecodeError::UnexpectedType { expected });
        }
        Ok(h.arg)
    }

    /// Unsigned integer.
    pub fn u64(&mut self) -> Result<u64> {
        self.expect_head(MAJOR_UINT, "unsigned integer")
    }

    /// Unsigned integer that fits in `u32`.
    pub fn u32(&mut self) -> Result<u32> {
        u32::try_from(self.u64()?).map_err(|_| DecodeError::OutOfRange)
    }

    /// Unsigned integer that fits in `u16`.
    pub fn u16(&mut self) -> Result<u16> {
        u16::try_from(self.u64()?).map_err(|_| DecodeError::OutOfRange)
    }

    /// Unsigned integer that fits in `u8`.
    pub fn u8(&mut self) -> Result<u8> {
        u8::try_from(self.u64()?).map_err(|_| DecodeError::OutOfRange)
    }

    /// Integer in `-2^63 ..= 2^63-1` (major 0 or 1).
    pub fn i64(&mut self) -> Result<i64> {
        let start = self.pos;
        let h = self.read_head()?;
        match h.major {
            MAJOR_UINT => i64::try_from(h.arg).map_err(|_| DecodeError::OutOfRange),
            MAJOR_NINT => {
                let a = i64::try_from(h.arg).map_err(|_| DecodeError::OutOfRange)?;
                Ok(-1 - a)
            }
            _ => {
                self.pos = start;
                Err(DecodeError::UnexpectedType {
                    expected: "integer",
                })
            }
        }
    }

    fn simple(&mut self, want: u8, expected: &'static str) -> Result<()> {
        let start = self.pos;
        let h = self.read_head()?;
        if h.major == MAJOR_SIMPLE && h.info == want {
            Ok(())
        } else {
            self.pos = start;
            Err(DecodeError::UnexpectedType { expected })
        }
    }

    /// `true` / `false`.
    pub fn bool(&mut self) -> Result<bool> {
        match self.peek_byte()? {
            TRUE => self.simple(21, "bool").map(|_| true),
            _ => self.simple(20, "bool").map(|_| false),
        }
    }

    /// `null`.
    pub fn null(&mut self) -> Result<()> {
        self.simple(22, "null")
    }

    /// Whether the next item is `null` (not consumed).
    pub fn peek_null(&self) -> Result<bool> {
        Ok(self.peek_byte()? == NULL)
    }

    /// Byte string.
    pub fn bytes(&mut self) -> Result<&'a [u8]> {
        let len = self.expect_head(MAJOR_BYTES, "byte string")?;
        let len = usize::try_from(len).map_err(|_| DecodeError::Truncated)?;
        self.take(len)
    }

    /// `bstr .size N`.
    pub fn fixed<const N: usize>(&mut self) -> Result<[u8; N]> {
        let b = self.bytes()?;
        let arr: [u8; N] = b.try_into().map_err(|_| DecodeError::WrongLength {
            expected: N,
            got: b.len(),
        })?;
        Ok(arr)
    }

    /// Text string (valid UTF-8).
    pub fn text(&mut self) -> Result<&'a str> {
        let len = self.expect_head(MAJOR_TEXT, "text string")?;
        let len = usize::try_from(len).map_err(|_| DecodeError::Truncated)?;
        let b = self.take(len)?;
        core::str::from_utf8(b).map_err(|_| DecodeError::InvalidUtf8)
    }

    /// Array head; the count is checked against the remaining input (E-2.7).
    pub fn array(&mut self) -> Result<usize> {
        let n = self.expect_head(MAJOR_ARRAY, "array")?;
        if n > self.remaining() as u64 {
            return Err(DecodeError::Truncated);
        }
        Ok(n as usize)
    }

    /// Array head that must have exactly `n` items.
    pub fn array_of(&mut self, n: usize) -> Result<()> {
        let got = self.array()?;
        if got != n {
            return Err(DecodeError::WrongLength { expected: n, got });
        }
        Ok(())
    }

    /// Map head; the count is checked against the remaining input (E-2.7).
    pub fn map(&mut self) -> Result<usize> {
        let n = self.expect_head(MAJOR_MAP, "map")?;
        if n.saturating_mul(2) > self.remaining() as u64 {
            return Err(DecodeError::Truncated);
        }
        Ok(n as usize)
    }

    fn skip_depth(&mut self, depth: usize) -> Result<()> {
        if depth > MAX_DEPTH {
            return Err(DecodeError::TooDeep);
        }
        let h = self.read_head()?;
        match h.major {
            MAJOR_UINT => Ok(()),
            MAJOR_NINT => {
                if h.arg > i64::MAX as u64 {
                    return Err(DecodeError::OutOfRange);
                }
                Ok(())
            }
            MAJOR_BYTES => {
                let len = usize::try_from(h.arg).map_err(|_| DecodeError::Truncated)?;
                self.take(len).map(|_| ())
            }
            MAJOR_TEXT => {
                let len = usize::try_from(h.arg).map_err(|_| DecodeError::Truncated)?;
                let b = self.take(len)?;
                core::str::from_utf8(b)
                    .map(|_| ())
                    .map_err(|_| DecodeError::InvalidUtf8)
            }
            MAJOR_ARRAY => {
                if h.arg > self.remaining() as u64 {
                    return Err(DecodeError::Truncated);
                }
                for _ in 0..h.arg {
                    self.skip_depth(depth + 1)?;
                }
                Ok(())
            }
            MAJOR_MAP => {
                if h.arg.saturating_mul(2) > self.remaining() as u64 {
                    return Err(DecodeError::Truncated);
                }
                let mut last: Option<&'a [u8]> = None;
                for _ in 0..h.arg {
                    let ks = self.pos;
                    self.skip_depth(depth + 1)?;
                    let key = &self.buf[ks..self.pos];
                    if let Some(prev) = last
                        && key <= prev
                    {
                        return Err(DecodeError::KeyOrder);
                    }
                    last = Some(key);
                    self.skip_depth(depth + 1)?;
                }
                Ok(())
            }
            MAJOR_SIMPLE => Ok(()),
            _ => Err(DecodeError::Forbidden {
                major: h.major,
                info: h.info,
            }),
        }
    }

    /// Skips one canonical item of any type (maps are checked for key order).
    pub fn skip(&mut self) -> Result<()> {
        self.skip_depth(1)
    }

    /// The bytes of the next item (validated as canonical), consumed.
    pub fn raw(&mut self) -> Result<&'a [u8]> {
        let start = self.pos;
        self.skip()?;
        Ok(&self.buf[start..self.pos])
    }

    /// The bytes of the next item without consuming it.
    pub fn peek_raw(&self) -> Result<&'a [u8]> {
        let mut probe = self.clone();
        probe.raw()
    }

    /// `bstr .cbor T`: decodes exactly one canonical `T` filling the byte string.
    pub fn embedded<T: Decode>(&mut self) -> Result<T> {
        let b = self.bytes()?;
        from_slice(b)
    }

    /// Iterates over the entries of a map with dynamic keys (E-16.1).
    pub fn map_entries(&mut self) -> Result<MapEntries<'a, '_>> {
        let remaining = self.map()?;
        Ok(MapEntries {
            d: self,
            remaining,
            last_key: None,
        })
    }

    /// Decodes a value of type `T`.
    pub fn decode<T: Decode>(&mut self) -> Result<T> {
        T::decode(self)
    }
}

/// Iterator over a map's entries (E-16.1). Each item is a pair of decoders over exactly the
/// key's and the value's bytes; callers decode them fully and call [`Decoder::finish`]
/// (or use [`MapEntries::next_typed`], which does both).
pub struct MapEntries<'a, 'd> {
    d: &'d mut Decoder<'a>,
    remaining: usize,
    last_key: Option<&'a [u8]>,
}

impl fmt::Debug for MapEntries<'_, '_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "MapEntries({} left)", self.remaining)
    }
}

impl<'a> MapEntries<'a, '_> {
    fn next_raw(&mut self) -> Option<Result<(&'a [u8], &'a [u8])>> {
        if self.remaining == 0 {
            return None;
        }
        self.remaining -= 1;
        let r = (|| {
            let k = self.d.raw()?;
            if let Some(prev) = self.last_key
                && k <= prev
            {
                return Err(DecodeError::KeyOrder);
            }
            self.last_key = Some(k);
            let v = self.d.raw()?;
            Ok((k, v))
        })();
        if r.is_err() {
            self.remaining = 0;
        }
        Some(r)
    }

    /// Decodes the next entry as `(K, V)`, each consuming its item fully.
    pub fn next_typed<K: Decode, V: Decode>(&mut self) -> Option<Result<(K, V)>> {
        self.next_raw()
            .map(|r| r.and_then(|(k, v)| Ok((from_slice(k)?, from_slice(v)?))))
    }

    /// Requires that every entry has been read (else [`DecodeError::TrailingBytes`]).
    pub fn finish(mut self) -> Result<()> {
        match self.next_raw() {
            None => Ok(()),
            Some(Err(e)) => Err(e),
            Some(Ok(_)) => Err(DecodeError::TrailingBytes),
        }
    }

    /// Entries not yet read.
    pub fn len(&self) -> usize {
        self.remaining
    }

    /// Whether every entry has been read.
    pub fn is_empty(&self) -> bool {
        self.remaining == 0
    }
}

impl<'a> Iterator for MapEntries<'a, '_> {
    type Item = Result<(Decoder<'a>, Decoder<'a>)>;
    fn next(&mut self) -> Option<Self::Item> {
        self.next_raw()
            .map(|r| r.map(|(k, v)| (Decoder::new(k), Decoder::new(v))))
    }
}

fn text_key(key: &str) -> Vec<u8> {
    let mut e = Encoder::new();
    e.text(key);
    e.into_vec()
}

fn int_key(key: u64) -> Vec<u8> {
    let mut e = Encoder::new();
    e.u64(key);
    e.into_vec()
}

fn describe_key(k: &[u8]) -> String {
    let mut d = Decoder::new(k);
    if let Ok(s) = d.text()
        && d.is_at_end()
    {
        return s.to_string();
    }
    let mut d = Decoder::new(k);
    if let Ok(v) = d.u64()
        && d.is_at_end()
    {
        return v.to_string();
    }
    let mut s = String::from("0x");
    for b in k {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// Decodes a map whose fields are requested in canonical key order (E-16.1).
pub struct MapDecoder<'a, 'd> {
    d: &'d mut Decoder<'a>,
    remaining: usize,
    last_key: Option<&'a [u8]>,
    lenient: bool,
}

impl fmt::Debug for MapDecoder<'_, '_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "MapDecoder({} left, lenient {})",
            self.remaining, self.lenient
        )
    }
}

enum Probe {
    Found,
    Absent,
}

impl<'a, 'd> MapDecoder<'a, 'd> {
    /// Unknown keys are an error ([`DecodeError::UnknownKey`]).
    pub fn strict(d: &'d mut Decoder<'a>) -> Result<Self> {
        let remaining = d.map()?;
        Ok(MapDecoder {
            d,
            remaining,
            last_key: None,
            lenient: false,
        })
    }

    /// Unknown keys are skipped (still checked for canonical order).
    pub fn lenient(d: &'d mut Decoder<'a>) -> Result<Self> {
        let remaining = d.map()?;
        Ok(MapDecoder {
            d,
            remaining,
            last_key: None,
            lenient: true,
        })
    }

    /// Advances to `target` if present: consumes the key, leaving the decoder on its value.
    fn seek(&mut self, target: &[u8]) -> Result<Probe> {
        loop {
            if self.remaining == 0 {
                return Ok(Probe::Absent);
            }
            let k = self.d.peek_raw()?;
            if let Some(prev) = self.last_key
                && k <= prev
            {
                return Err(DecodeError::KeyOrder);
            }
            match k.cmp(target) {
                core::cmp::Ordering::Equal => {
                    self.d.raw()?;
                    self.last_key = Some(k);
                    self.remaining -= 1;
                    return Ok(Probe::Found);
                }
                core::cmp::Ordering::Less => {
                    if !self.lenient {
                        return Err(DecodeError::UnknownKey(describe_key(k)));
                    }
                    self.d.raw()?;
                    self.last_key = Some(k);
                    self.d.skip()?;
                    self.remaining -= 1;
                }
                core::cmp::Ordering::Greater => return Ok(Probe::Absent),
            }
        }
    }

    /// Required text key.
    pub fn req<T: Decode>(&mut self, key: &'static str) -> Result<T> {
        match self.seek(&text_key(key))? {
            Probe::Found => T::decode(self.d),
            Probe::Absent => Err(DecodeError::MissingKey(key)),
        }
    }

    /// Optional text key.
    pub fn opt<T: Decode>(&mut self, key: &'static str) -> Result<Option<T>> {
        match self.seek(&text_key(key))? {
            Probe::Found => T::decode(self.d).map(Some),
            Probe::Absent => Ok(None),
        }
    }

    /// Required text key whose value the caller decodes with `f`.
    pub fn req_with<T>(
        &mut self,
        key: &'static str,
        f: impl FnOnce(&mut Decoder<'a>) -> Result<T>,
    ) -> Result<T> {
        match self.seek(&text_key(key))? {
            Probe::Found => f(self.d),
            Probe::Absent => Err(DecodeError::MissingKey(key)),
        }
    }

    /// Optional text key whose value the caller decodes with `f`.
    pub fn opt_with<T>(
        &mut self,
        key: &'static str,
        f: impl FnOnce(&mut Decoder<'a>) -> Result<T>,
    ) -> Result<Option<T>> {
        match self.seek(&text_key(key))? {
            Probe::Found => f(self.d).map(Some),
            Probe::Absent => Ok(None),
        }
    }

    /// Required integer key (major 0).
    pub fn req_int<T: Decode>(&mut self, key: u64) -> Result<T> {
        match self.seek(&int_key(key))? {
            Probe::Found => T::decode(self.d),
            Probe::Absent => Err(DecodeError::MissingKey("<integer key>")),
        }
    }

    /// Optional integer key (major 0).
    pub fn opt_int<T: Decode>(&mut self, key: u64) -> Result<Option<T>> {
        match self.seek(&int_key(key))? {
            Probe::Found => T::decode(self.d).map(Some),
            Probe::Absent => Ok(None),
        }
    }

    /// Ends the map: strict maps must have no keys left; lenient maps skip the rest.
    pub fn finish(self) -> Result<()> {
        let MapDecoder {
            d,
            mut remaining,
            mut last_key,
            lenient,
        } = self;
        while remaining > 0 {
            let k = d.peek_raw()?;
            if let Some(prev) = last_key
                && k <= prev
            {
                return Err(DecodeError::KeyOrder);
            }
            if !lenient {
                return Err(DecodeError::UnknownKey(describe_key(k)));
            }
            d.raw()?;
            last_key = Some(k);
            d.skip()?;
            remaining -= 1;
        }
        Ok(())
    }
}

/// Decodes exactly one item filling `bytes` (E-2.3 rule 5).
pub fn from_slice<T: Decode>(bytes: &[u8]) -> Result<T> {
    let mut d = Decoder::new(bytes);
    let v = T::decode(&mut d)?;
    d.finish()?;
    Ok(v)
}

/// Iterates a CBOR sequence (`application/cbor-seq`, RFC 8742).
pub fn from_seq<T: Decode>(bytes: &[u8]) -> SeqIter<'_, T> {
    SeqIter {
        d: Decoder::new(bytes),
        failed: false,
        _t: core::marker::PhantomData,
    }
}

/// Splits a CBOR sequence into the raw bytes of its items (each validated as canonical).
pub fn split_seq(bytes: &[u8]) -> Result<Vec<&[u8]>> {
    let mut d = Decoder::new(bytes);
    let mut out = Vec::new();
    while !d.is_at_end() {
        out.push(d.raw()?);
    }
    Ok(out)
}

/// Encodes items as a CBOR sequence.
pub fn to_seq<'x, T: Encode + 'x>(items: impl IntoIterator<Item = &'x T>) -> Vec<u8> {
    let mut e = Encoder::new();
    for it in items {
        it.encode(&mut e);
    }
    e.into_vec()
}

/// Iterator returned by [`from_seq`]; stops after the first error.
pub struct SeqIter<'a, T> {
    d: Decoder<'a>,
    failed: bool,
    _t: core::marker::PhantomData<T>,
}

impl<T> fmt::Debug for SeqIter<'_, T> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "SeqIter({:?})", self.d)
    }
}

impl<T: Decode> Iterator for SeqIter<'_, T> {
    type Item = Result<T>;
    fn next(&mut self) -> Option<Result<T>> {
        if self.failed || self.d.is_at_end() {
            return None;
        }
        let r = self.d.raw().and_then(from_slice::<T>);
        if r.is_err() {
            self.failed = true;
        }
        Some(r)
    }
}

// ---- primitive impls ----

macro_rules! uint_impl {
    ($t:ty, $m:ident) => {
        impl Encode for $t {
            fn encode(&self, e: &mut Encoder) {
                e.u64(u64::from(*self));
            }
        }
        impl Decode for $t {
            fn decode(d: &mut Decoder<'_>) -> Result<Self> {
                d.$m()
            }
        }
    };
}
uint_impl!(u8, u8);
uint_impl!(u16, u16);
uint_impl!(u32, u32);
uint_impl!(u64, u64);

impl Encode for i64 {
    fn encode(&self, e: &mut Encoder) {
        e.i64(*self);
    }
}
impl Decode for i64 {
    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        d.i64()
    }
}

impl Encode for bool {
    fn encode(&self, e: &mut Encoder) {
        e.bool(*self);
    }
}
impl Decode for bool {
    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        d.bool()
    }
}

impl Encode for String {
    fn encode(&self, e: &mut Encoder) {
        e.text(self);
    }
}
impl Encode for str {
    fn encode(&self, e: &mut Encoder) {
        e.text(self);
    }
}
impl Decode for String {
    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        d.text().map(str::to_string)
    }
}

impl<const N: usize> Encode for [u8; N] {
    fn encode(&self, e: &mut Encoder) {
        e.bytes(self);
    }
}
impl<const N: usize> Decode for [u8; N] {
    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        d.fixed::<N>()
    }
}

impl<T: Encode> Encode for Option<T> {
    fn encode(&self, e: &mut Encoder) {
        match self {
            Some(v) => v.encode(e),
            None => e.null(),
        }
    }
}
impl<T: Decode> Decode for Option<T> {
    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        if d.peek_null()? {
            d.null()?;
            Ok(None)
        } else {
            T::decode(d).map(Some)
        }
    }
}

impl<T: Encode> Encode for Vec<T> {
    fn encode(&self, e: &mut Encoder) {
        e.array(self.len());
        for v in self {
            v.encode(e);
        }
    }
}
impl<T: Decode> Decode for Vec<T> {
    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        let n = d.array()?;
        // Never trust the count for allocation beyond a small bound (E-2.7).
        let mut v = Vec::with_capacity(n.min(256));
        for _ in 0..n {
            v.push(T::decode(d)?);
        }
        Ok(v)
    }
}

impl<T: Encode + ?Sized> Encode for &T {
    fn encode(&self, e: &mut Encoder) {
        (**self).encode(e);
    }
}

/// An opaque byte string (`bstr`), the CBOR counterpart of `Vec<u8>`.
#[derive(Clone, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Bytes(pub Vec<u8>);

impl Bytes {
    /// The bytes.
    pub fn as_slice(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for Bytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "h'")?;
        for b in self.0.iter().take(16) {
            write!(f, "{b:02x}")?;
        }
        if self.0.len() > 16 {
            write!(f, "…({} B)", self.0.len())?;
        }
        write!(f, "'")
    }
}

impl core::ops::Deref for Bytes {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.0
    }
}

impl From<Vec<u8>> for Bytes {
    fn from(v: Vec<u8>) -> Self {
        Bytes(v)
    }
}

impl From<&[u8]> for Bytes {
    fn from(v: &[u8]) -> Self {
        Bytes(v.to_vec())
    }
}

impl Encode for Bytes {
    fn encode(&self, e: &mut Encoder) {
        e.bytes(&self.0);
    }
}
impl Decode for Bytes {
    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        d.bytes().map(|b| Bytes(b.to_vec()))
    }
}

/// One canonical CBOR item kept as its encoded bytes (`any` in CDDL).
#[derive(Clone, PartialEq, Eq, Hash)]
pub struct Raw(Vec<u8>);

impl Raw {
    /// Wraps bytes after checking they are exactly one canonical item.
    pub fn from_bytes(b: &[u8]) -> Result<Self> {
        let mut d = Decoder::new(b);
        d.skip()?;
        d.finish()?;
        Ok(Raw(b.to_vec()))
    }

    /// Encodes a value as a raw item.
    pub fn of<T: Encode + ?Sized>(v: &T) -> Self {
        Raw(v.to_cbor())
    }

    /// The canonical bytes.
    pub fn as_bytes(&self) -> &[u8] {
        &self.0
    }

    /// Decodes the item as `T`.
    pub fn decode<T: Decode>(&self) -> Result<T> {
        from_slice(&self.0)
    }
}

impl fmt::Debug for Raw {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Raw({:?})", Bytes(self.0.clone()))
    }
}

impl Encode for Raw {
    fn encode(&self, e: &mut Encoder) {
        e.raw(&self.0);
    }
}
impl Decode for Raw {
    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        d.raw().map(|b| Raw(b.to_vec()))
    }
}

/// The `null` item as a unit value (`PING`/`PONG` bodies).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Null;

impl Encode for Null {
    fn encode(&self, e: &mut Encoder) {
        e.null();
    }
}
impl Decode for Null {
    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        d.null().map(|_| Null)
    }
}

/// Whether `keys` is in canonical order (shorter first, then bytewise; E-2.3 rule 3).
/// Used by the `KEYS` unit test of every structure (E-16.1).
pub fn keys_canonical(keys: &[&str]) -> bool {
    keys.windows(2)
        .all(|w| text_key(w[0]).as_slice() < text_key(w[1]).as_slice())
}

/// Whether integer `keys` are strictly ascending (E-16.1).
pub fn int_keys_canonical(keys: &[u64]) -> bool {
    keys.windows(2).all(|w| w[0] < w[1])
}

/// L1 helper: `items` strictly ascending by `key` (sorted, unique).
pub(crate) fn sorted_unique_by<T, K: Ord>(items: &[T], key: impl Fn(&T) -> K) -> bool {
    items.windows(2).all(|w| key(&w[0]) < key(&w[1]))
}

/// L1 helper: `Invalid(msg)` unless `cond`.
pub(crate) fn ensure(cond: bool, msg: &'static str) -> Result<()> {
    if cond {
        Ok(())
    } else {
        Err(DecodeError::Invalid(msg))
    }
}

#[cfg(test)]
mod tests;
