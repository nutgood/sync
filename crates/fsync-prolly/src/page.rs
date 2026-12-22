//! Page plaintext format, weights, boundary rule and page hash (PT-3.1, PT-3.3, PT-3.5,
//! PT-3.6).
//!
//! A hand-written strict encoder/decoder for the CBOR subset of PT-3.5 (array heads,
//! `bstr`, `uint`): shortest heads, definite lengths, no other major types, no trailing
//! bytes (PT-0.3).

use fsync_crypto::ctx;

use crate::params::{
    FORMAT_V1, MAX_KEY, MAX_LEVEL, MAX_PAGE_PLAINTEXT, MAX_VALUE, PageHash, Params, TreeKeys,
};
use crate::seal::{NONCE_LEN, PageRef};
use crate::{ChunkId, ProllyError};
use fsync_crypto::secret::ChunkKey;

/// Encoded length of a `PageRef` (PT-3.1): `1 + (2+32) + (2+32) + (1+19)`.
pub const PAGE_REF_LEN: u32 = 89;

/// One branch entry (PT-3.1): the child's last key, page hash, leaf count and storage
/// reference (`None` in hash-only builds).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BranchEntry {
    /// Last key in the child's subtree.
    pub key: Vec<u8>,
    /// The child's page hash.
    pub hash: PageHash,
    /// Number of leaf entries in the child's subtree (>= 1).
    pub count: u64,
    /// The child's storage reference.
    pub child: Option<PageRef>,
}

/// A decoded page (PT-3.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Page {
    /// Level 0: sorted `(key, value)` entries.
    Leaf(Vec<(Vec<u8>, Vec<u8>)>),
    /// Level >= 1: sorted branch entries (at least one).
    Branch {
        /// Page level, 1..=63.
        level: u8,
        /// Entries.
        entries: Vec<BranchEntry>,
    },
}

impl Page {
    /// Page level.
    pub fn level(&self) -> u8 {
        match self {
            Page::Leaf(_) => 0,
            Page::Branch { level, .. } => *level,
        }
    }

    /// Number of entries in this page.
    pub fn len(&self) -> usize {
        match self {
            Page::Leaf(e) => e.len(),
            Page::Branch { entries, .. } => entries.len(),
        }
    }

    /// Whether the page has no entries (only the empty tree's root).
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Key of entry `i`.
    pub fn key(&self, i: usize) -> &[u8] {
        match self {
            Page::Leaf(e) => &e[i].0,
            Page::Branch { entries, .. } => &entries[i].key,
        }
    }

    /// Last key, if any.
    pub fn last_key(&self) -> Option<&[u8]> {
        (!self.is_empty()).then(|| self.key(self.len() - 1))
    }

    /// Leaf entries in the subtree (sum of child counts for branch pages).
    pub fn count(&self) -> u64 {
        match self {
            Page::Leaf(e) => e.len() as u64,
            Page::Branch { entries, .. } => {
                entries.iter().fold(0u64, |a, e| a.saturating_add(e.count))
            }
        }
    }

    /// Weight of entry `i` (PT-3.1).
    pub fn weight(&self, i: usize) -> u32 {
        match self {
            Page::Leaf(e) => leaf_weight(&e[i].0, &e[i].1),
            Page::Branch { entries, .. } => branch_weight(&entries[i].key, entries[i].count),
        }
    }
}

// ---------------------------------------------------------------- weights and boundaries

/// Length of a CBOR head carrying `n`.
pub(crate) fn head_len(n: u64) -> u64 {
    match n {
        0..=23 => 1,
        24..=0xff => 2,
        0x100..=0xffff => 3,
        0x1_0000..=0xffff_ffff => 5,
        _ => 9,
    }
}

fn sat_u32(x: u64) -> u32 {
    u32::try_from(x).unwrap_or(u32::MAX)
}

/// PT-3.1 leaf weight: `len(cbor([key, value]))`.
pub fn leaf_weight(key: &[u8], value: &[u8]) -> u32 {
    let (k, v) = (key.len() as u64, value.len() as u64);
    sat_u32(1 + head_len(k) + k + head_len(v) + v)
}

/// PT-3.1 branch weight: `len(cbor([key, hash, count])) + 89`.
pub fn branch_weight(key: &[u8], count: u64) -> u32 {
    let k = key.len() as u64;
    sat_u32(1 + head_len(k) + k + 34 + head_len(count) + u64::from(PAGE_REF_LEN))
}

/// PT-3.3 boundary PRF:
/// `u64_le(MAC(K_bound, "fsync prolly boundary v1" || u8(level) || key)[0..8])`.
pub fn prf(keys: &TreeKeys, level: u8, key: &[u8]) -> u64 {
    let m = keys.boundary.mac(ctx::PROLLY_BOUNDARY, &[&[level], key]);
    let mut b = [0u8; 8];
    b.copy_from_slice(&m[..8]);
    u64::from_le_bytes(b)
}

/// PT-3.3 `natural`: `prf * D < weight << 64` in 128-bit integers.
pub fn natural(prf: u64, weight: u32, d: u32) -> bool {
    u128::from(prf) * u128::from(d) < u128::from(weight) << 64
}

/// PT-3.3 `cut_after(level, e, size, n)`. `size` includes `weight` (the entry's own
/// weight) and `n` counts the entry. The PRF is evaluated only when it matters.
pub fn cut_after(
    keys: &TreeKeys,
    p: &Params,
    level: u8,
    key: &[u8],
    weight: u32,
    size: u64,
    n: usize,
) -> bool {
    if level != 0 && n < 2 {
        return false;
    }
    if size >= u64::from(p.max) {
        return true;
    }
    if size < u64::from(p.min) {
        return false;
    }
    natural(prf(keys, level, key), weight, p.d())
}

/// PT-3.6 `page_hash = MAC(K_state, "fsync prolly page v1" || PageBody)`.
pub fn hash(keys: &TreeKeys, body: &[u8]) -> PageHash {
    PageHash(keys.state.mac(ctx::PROLLY_PAGE, &[body]))
}

/// `PageBody` of the empty leaf page: `83 01 00 80`.
pub(crate) const EMPTY_BODY: [u8; 4] = [0x83, 0x01, 0x00, 0x80];

/// Hash of the empty tree (one empty leaf page, PT-3.2).
pub fn empty_hash(keys: &TreeKeys) -> PageHash {
    hash(keys, &EMPTY_BODY)
}

// ---------------------------------------------------------------- encoder

pub(crate) fn put_head(out: &mut Vec<u8>, major: u8, n: u64) {
    let m = major << 5;
    match n {
        0..=23 => out.push(m | n as u8),
        24..=0xff => {
            out.push(m | 24);
            out.push(n as u8);
        }
        0x100..=0xffff => {
            out.push(m | 25);
            out.extend_from_slice(&(n as u16).to_be_bytes());
        }
        0x1_0000..=0xffff_ffff => {
            out.push(m | 26);
            out.extend_from_slice(&(n as u32).to_be_bytes());
        }
        _ => {
            out.push(m | 27);
            out.extend_from_slice(&n.to_be_bytes());
        }
    }
}

pub(crate) fn put_bstr(out: &mut Vec<u8>, b: &[u8]) {
    put_head(out, 2, b.len() as u64);
    out.extend_from_slice(b);
}

/// Streaming page encoder shared by `encode`, the builder and the updater: entries are
/// appended one by one and the result is checked against the PT-3.15 limits.
pub(crate) struct BodyWriter {
    pub(crate) out: Vec<u8>,
}

impl BodyWriter {
    pub(crate) fn new(level: u8, n: usize, capacity: usize) -> Self {
        let mut out = Vec::with_capacity(capacity + 16);
        out.push(0x83);
        put_head(&mut out, 0, FORMAT_V1);
        put_head(&mut out, 0, u64::from(level));
        put_head(&mut out, 4, n as u64);
        BodyWriter { out }
    }

    pub(crate) fn leaf(&mut self, key: &[u8], value: &[u8]) {
        self.out.push(0x82);
        put_bstr(&mut self.out, key);
        put_bstr(&mut self.out, value);
    }

    pub(crate) fn branch(&mut self, key: &[u8], hash: &PageHash, count: u64) {
        self.out.push(0x83);
        put_bstr(&mut self.out, key);
        put_bstr(&mut self.out, &hash.0);
        put_head(&mut self.out, 0, count);
    }
}

/// Appends the `PageRefs` item: `[]` for leaves, one `PageRef` per branch entry.
pub(crate) fn put_refs<'a>(out: &mut Vec<u8>, refs: impl ExactSizeIterator<Item = &'a PageRef>) {
    // Reserve up front so the buffer never reallocates (leaving a stale copy of CKs in
    // freed memory) after the first CK is written (PT-2.4).
    out.reserve(9 + refs.len() * (1 + 34 + 34 + 1 + NONCE_LEN));
    put_head(out, 4, refs.len() as u64);
    for r in refs {
        out.push(0x83);
        put_bstr(out, &r.id.0);
        put_bstr(out, r.ck.expose_secret());
        put_bstr(out, &r.nonce);
    }
}

fn check_encodable(p: &Page) -> Result<(), ProllyError> {
    match p {
        Page::Leaf(es) => {
            for (k, v) in es {
                check_kv(k, v)?;
            }
        }
        Page::Branch { level, entries } => {
            if *level == 0 || *level > MAX_LEVEL {
                return Err(ProllyError::InvalidPage("branch level must be 1..=63"));
            }
            if entries.is_empty() {
                return Err(ProllyError::InvalidPage("branch page without entries"));
            }
            for e in entries {
                check_key(&e.key)?;
                if e.count == 0 {
                    return Err(ProllyError::InvalidPage("branch count must be >= 1"));
                }
            }
        }
    }
    for i in 1..p.len() {
        if p.key(i - 1) >= p.key(i) {
            return Err(ProllyError::KeyOrder);
        }
    }
    Ok(())
}

pub(crate) fn check_key(k: &[u8]) -> Result<(), ProllyError> {
    if k.is_empty() {
        return Err(ProllyError::EmptyKey);
    }
    if k.len() > MAX_KEY {
        return Err(ProllyError::KeyTooLarge);
    }
    Ok(())
}

pub(crate) fn check_kv(k: &[u8], v: &[u8]) -> Result<(), ProllyError> {
    check_key(k)?;
    if v.len() > MAX_VALUE {
        return Err(ProllyError::ValueTooLarge);
    }
    Ok(())
}

/// The `PageBody` bytes of `p` (the hashed part, PT-3.5). Branch children need no
/// reference here.
pub fn encode_body(p: &Page) -> Result<Vec<u8>, ProllyError> {
    check_encodable(p)?;
    let mut w = BodyWriter::new(p.level(), p.len(), 64);
    match p {
        Page::Leaf(es) => es.iter().for_each(|(k, v)| w.leaf(k, v)),
        Page::Branch { entries, .. } => entries
            .iter()
            .for_each(|e| w.branch(&e.key, &e.hash, e.count)),
    }
    if w.out.len() > MAX_PAGE_PLAINTEXT {
        return Err(ProllyError::InvalidPage("page larger than 262144 bytes"));
    }
    Ok(w.out)
}

/// The full page plaintext `PageBody || PageRefs` (PT-3.5) and the `PageBody` length.
/// Every branch entry must carry its child reference ([`ProllyError::Unsealed`]).
pub fn encode(p: &Page) -> Result<(Vec<u8>, usize), ProllyError> {
    let mut out = encode_body(p)?;
    let body_len = out.len();
    match p {
        Page::Leaf(_) => out.push(0x80),
        Page::Branch { entries, .. } => {
            let refs = entries
                .iter()
                .map(|e| e.child.as_ref().ok_or(ProllyError::Unsealed))
                .collect::<Result<Vec<_>, _>>()?;
            put_refs(&mut out, refs.into_iter());
        }
    }
    if out.len() > MAX_PAGE_PLAINTEXT {
        return Err(ProllyError::InvalidPage("page larger than 262144 bytes"));
    }
    Ok((out, body_len))
}

// ---------------------------------------------------------------- decoder

struct Rd<'a> {
    b: &'a [u8],
    pos: usize,
}

type DResult<T> = Result<T, &'static str>;

impl<'a> Rd<'a> {
    fn byte(&mut self) -> DResult<u8> {
        let x = *self.b.get(self.pos).ok_or("truncated")?;
        self.pos += 1;
        Ok(x)
    }

    fn take(&mut self, n: u64) -> DResult<&'a [u8]> {
        let n = usize::try_from(n).map_err(|_| "truncated")?;
        let end = self.pos.checked_add(n).ok_or("truncated")?;
        let s = self.b.get(self.pos..end).ok_or("truncated")?;
        self.pos = end;
        Ok(s)
    }

    /// A strict head: definite, shortest form.
    fn head(&mut self) -> DResult<(u8, u64)> {
        let ib = self.byte()?;
        let major = ib >> 5;
        let ai = ib & 0x1f;
        let v = match ai {
            0..=23 => u64::from(ai),
            24 => {
                let v = u64::from(self.byte()?);
                if v < 24 {
                    return Err("non-shortest head");
                }
                v
            }
            25 => {
                let s = self.take(2)?;
                let v = u64::from(u16::from_be_bytes([s[0], s[1]]));
                if v <= 0xff {
                    return Err("non-shortest head");
                }
                v
            }
            26 => {
                let s = self.take(4)?;
                let v = u64::from(u32::from_be_bytes([s[0], s[1], s[2], s[3]]));
                if v <= 0xffff {
                    return Err("non-shortest head");
                }
                v
            }
            27 => {
                let s = self.take(8)?;
                let mut a = [0u8; 8];
                a.copy_from_slice(s);
                let v = u64::from_be_bytes(a);
                if v <= 0xffff_ffff {
                    return Err("non-shortest head");
                }
                v
            }
            31 => return Err("indefinite length"),
            _ => return Err("reserved additional info"),
        };
        Ok((major, v))
    }

    fn array(&mut self) -> DResult<u64> {
        match self.head()? {
            (4, n) => Ok(n),
            _ => Err("expected array"),
        }
    }

    fn array_of(&mut self, n: u64) -> DResult<()> {
        if self.array()? != n {
            return Err("wrong array length");
        }
        Ok(())
    }

    fn uint(&mut self) -> DResult<u64> {
        match self.head()? {
            (0, n) => Ok(n),
            _ => Err("expected uint"),
        }
    }

    fn bstr(&mut self) -> DResult<&'a [u8]> {
        match self.head()? {
            (2, n) => self.take(n),
            _ => Err("expected bstr"),
        }
    }

    fn fixed<const N: usize>(&mut self) -> DResult<[u8; N]> {
        let b = self.bstr()?;
        b.try_into().map_err(|_| "wrong bstr length")
    }

    fn key(&mut self) -> DResult<Vec<u8>> {
        let k = self.bstr()?;
        if k.is_empty() || k.len() > MAX_KEY {
            return Err("key length out of range");
        }
        Ok(k.to_vec())
    }

    /// Entry count of an array whose entries each encode to at least `min_entry` bytes,
    /// rejected as truncated when the remaining bytes cannot hold that many entries.
    fn bounded_len(&mut self, min_entry: u64) -> DResult<usize> {
        let n = self.array()?;
        let left = (self.b.len() - self.pos) as u64;
        if n.saturating_mul(min_entry) > left {
            return Err("truncated");
        }
        Ok(n as usize)
    }
}

/// Strictly decodes page plaintext (PT-3.5, PT-3.9 check 2): exactly the two items
/// `PageBody`, `PageRefs`; `format == 1`; `level <= 63`; entry shapes match the level
/// (non-empty branch entries with 32-byte hashes and counts >= 1, keys 1..=2048 B,
/// values <= 65536 B); `PageRefs` is `[]` for leaves and one well-formed `PageRef` per
/// branch entry; no trailing bytes. Returns the page and the `PageBody` length.
/// Key order and canonicality are checked by readers (PT-3.9 checks 3-5).
pub fn decode_parts(plaintext: &[u8]) -> Result<(Page, usize), ProllyError> {
    decode_inner(plaintext).map_err(ProllyError::Malformed)
}

/// [`decode_parts`] without the body length.
pub fn decode(plaintext: &[u8]) -> Result<Page, ProllyError> {
    decode_parts(plaintext).map(|(p, _)| p)
}

/// Smallest encoding of a leaf entry: `82`, a 1-byte key (`41 xx`), an empty value (`40`).
const MIN_LEAF_ENTRY: u64 = 4;
/// Smallest encoding of a branch entry in `PageBody`: `83`, a 1-byte key (2), the hash
/// (`58 20` + 32), a count (1). (Its `PageRef` is not counted, so a page whose `PageRefs`
/// are missing still reports the count mismatch.)
const MIN_BRANCH_ENTRY: u64 = 1 + 2 + 34 + 1;
/// Upper bound on the up-front `Vec` reservation while decoding; larger pages grow the
/// vector as entries actually decode.
const MAX_INITIAL_CAPACITY: usize = 1024;

pub(crate) fn decode_inner(plaintext: &[u8]) -> DResult<(Page, usize)> {
    if plaintext.len() > MAX_PAGE_PLAINTEXT {
        return Err("page larger than 262144 bytes");
    }
    let mut r = Rd {
        b: plaintext,
        pos: 0,
    };
    r.array_of(3)?;
    if r.uint()? != FORMAT_V1 {
        return Err("unknown page format");
    }
    let level = r.uint()?;
    if level > u64::from(MAX_LEVEL) {
        return Err("level above 63");
    }
    let level = level as u8;
    let n = r.bounded_len(if level == 0 {
        MIN_LEAF_ENTRY
    } else {
        MIN_BRANCH_ENTRY
    })?;
    let page = if level == 0 {
        let mut es = Vec::with_capacity(n.min(MAX_INITIAL_CAPACITY));
        for _ in 0..n {
            r.array_of(2)?;
            let k = r.key()?;
            let v = r.bstr()?;
            if v.len() > MAX_VALUE {
                return Err("value too large");
            }
            es.push((k, v.to_vec()));
        }
        Page::Leaf(es)
    } else {
        if n == 0 {
            return Err("branch page without entries");
        }
        let mut es = Vec::with_capacity(n.min(MAX_INITIAL_CAPACITY));
        for _ in 0..n {
            r.array_of(3)?;
            let key = r.key()?;
            let hash = PageHash(r.fixed::<32>()?);
            let count = r.uint()?;
            if count == 0 {
                return Err("branch count is zero");
            }
            es.push(BranchEntry {
                key,
                hash,
                count,
                child: None,
            });
        }
        Page::Branch { level, entries: es }
    };
    let body_len = r.pos;
    let nrefs = r.array()?;
    match &page {
        Page::Leaf(_) => {
            if nrefs != 0 {
                return Err("leaf page with page refs");
            }
        }
        Page::Branch { .. } => {}
    }
    if let Page::Branch { entries, .. } = &page
        && nrefs != entries.len() as u64
    {
        return Err("page refs count mismatch");
    }
    let mut page = page;
    if let Page::Branch { entries, .. } = &mut page {
        for e in entries.iter_mut() {
            r.array_of(3)?;
            let id = ChunkId(r.fixed::<32>()?);
            let ck = ChunkKey::from_slice(r.bstr()?).map_err(|_| "wrong bstr length")?;
            let nonce = r.fixed::<NONCE_LEN>()?;
            e.child = Some(PageRef { id, ck, nonce });
        }
    }
    if r.pos != plaintext.len() {
        return Err("trailing bytes");
    }
    Ok((page, body_len))
}

#[cfg(test)]
mod tests;
