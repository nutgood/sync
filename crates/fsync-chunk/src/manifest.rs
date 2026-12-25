//! Manifest body (chunker.md C-11, spec 5.3), manifest encryption and storage (C-12) and
//! limits (C-13).
//!
//! Bodies are FS-CBOR arrays (encoding.md E-2, chunker.md C-19 E-1) written and read with
//! `fsync_proto::codec`.

use fsync_crypto::chunk::{manifest_root_key, manifest_sub_key};
use fsync_crypto::secret::{AeadKey, ChunkKey, FileKey};
use fsync_proto::codec::{DecodeError, Decoder, Encoder};
use fsync_proto::ids::{ChunkId, ManifestId};
use zeroize::Zeroizing;

use crate::consts::{
    INLINE_MAX, MAX_CHUNK, MAX_MANIFEST_BODY, MAX_MANIFEST_BYTES, MAX_MEDIA_TYPE, MAX_REFS,
};
use crate::container;
use crate::data::{ChunkRef, SealedChunk, chunk_id};
use crate::error::ManifestError;

/// `format` of manifests and sub-manifests (C-11.1).
const FORMAT: u64 = 1;
const TAG_INLINE: u64 = 0;
const TAG_CHUNKS: u64 = 1;
const TAG_SUBS: u64 = 2;
/// Largest `sub_ref.size`: 40,000 refs of at most 4 MiB.
const MAX_SUB_SIZE: u64 = MAX_REFS as u64 * MAX_CHUNK;

/// Manifest content (C-11.1).
#[derive(Clone, PartialEq, Eq)]
pub enum Content {
    /// The object bytes themselves, at most `INLINE_MAX` (C-11.3).
    Inline(Vec<u8>),
    /// Data chunk refs in object order, 1..=40,000.
    Chunks(Vec<ChunkRef>),
    /// Sub-manifest refs in object order, 2..=40,000.
    Subs(Vec<SubRef>),
}

impl core::fmt::Debug for Content {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            // Inline bytes are user content; print only the length.
            Content::Inline(d) => write!(f, "Inline({} bytes)", d.len()),
            Content::Chunks(r) => f.debug_tuple("Chunks").field(r).finish(),
            Content::Subs(s) => f.debug_tuple("Subs").field(s).finish(),
        }
    }
}

/// A root manifest (C-11.1).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    /// Total plaintext bytes of the object.
    pub size: u64,
    /// Media type, 1..=255 bytes of UTF-8, or `None` (C-11.4).
    pub media_type: Option<String>,
    /// Content.
    pub content: Content,
}

/// A reference to a sub-manifest (C-11.1, C-12.2). `key` zeroizes on drop and is redacted
/// in `Debug`.
#[derive(Clone, Debug)]
pub struct SubRef {
    /// Sub-manifest container ID.
    pub id: ChunkId,
    /// `SK` (C-12.2).
    pub key: ChunkKey,
    /// Nonce prefix `hs[0..19]` (C-12.2).
    pub nonce: [u8; 19],
    /// Sub-manifest body bytes, 1..=4,128,764.
    pub len: u32,
    /// Object bytes covered by this sub-manifest.
    pub size: u64,
}

impl PartialEq for SubRef {
    fn eq(&self, o: &Self) -> bool {
        self.id == o.id
            && self.key.ct_eq(&o.key)
            && self.nonce == o.nonce
            && self.len == o.len
            && self.size == o.size
    }
}

impl Eq for SubRef {}

/// A sub-manifest (C-11.1): 1..=40,000 data chunk refs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SubManifest {
    /// Data chunk refs in object order.
    pub refs: Vec<ChunkRef>,
}

// ---------------------------------------------------------------- encoding

fn encode_chunk_ref(e: &mut Encoder, r: &ChunkRef) {
    e.array(4);
    e.bytes(&r.id.0);
    e.bytes(r.key.expose_secret());
    e.bytes(&r.nonce);
    e.u64(u64::from(r.len));
}

fn encode_sub_ref(e: &mut Encoder, r: &SubRef) {
    e.array(5);
    e.bytes(&r.id.0);
    e.bytes(r.key.expose_secret());
    e.bytes(&r.nonce);
    e.u64(u64::from(r.len));
    e.u64(r.size);
}

// ---------------------------------------------------------------- decoding

/// Maps codec errors: canonical-form violations (E-2.3) are `NonCanonical`; structural
/// mismatches are `Format`; the rest is `Cbor`.
fn dec(e: DecodeError) -> ManifestError {
    match e {
        DecodeError::NonCanonicalHead
        | DecodeError::TrailingBytes
        | DecodeError::Forbidden { .. }
        | DecodeError::KeyOrder => ManifestError::NonCanonical,
        DecodeError::UnexpectedType { .. } | DecodeError::WrongLength { .. } => {
            ManifestError::Format
        }
        _ => ManifestError::Cbor,
    }
}

fn fixed<const N: usize>(d: &mut Decoder<'_>) -> Result<[u8; N], ManifestError> {
    d.fixed::<N>().map_err(dec)
}

fn key(d: &mut Decoder<'_>) -> Result<ChunkKey, ManifestError> {
    let b = d.bytes().map_err(dec)?;
    if b.len() != 32 {
        return Err(ManifestError::Format);
    }
    ChunkKey::from_slice(b).map_err(|_| ManifestError::Format)
}

fn decode_chunk_ref(d: &mut Decoder<'_>) -> Result<ChunkRef, ManifestError> {
    d.array_of(4).map_err(dec)?;
    let id = ChunkId(fixed::<32>(d)?);
    let key = key(d)?;
    let nonce = fixed::<19>(d)?;
    let len = d.u64().map_err(dec)?;
    if len == 0 || len > MAX_CHUNK {
        return Err(ManifestError::Limits);
    }
    Ok(ChunkRef {
        id,
        key,
        nonce,
        len: len as u32,
    })
}

fn decode_sub_ref(d: &mut Decoder<'_>) -> Result<SubRef, ManifestError> {
    d.array_of(5).map_err(dec)?;
    let id = ChunkId(fixed::<32>(d)?);
    let key = key(d)?;
    let nonce = fixed::<19>(d)?;
    let len = d.u64().map_err(dec)?;
    let size = d.u64().map_err(dec)?;
    if len == 0 || len > MAX_MANIFEST_BODY || size == 0 || size > MAX_SUB_SIZE {
        return Err(ManifestError::Limits);
    }
    Ok(SubRef {
        id,
        key,
        nonce,
        len: len as u32,
        size,
    })
}

fn decode_refs(d: &mut Decoder<'_>) -> Result<Vec<ChunkRef>, ManifestError> {
    let n = d.array().map_err(dec)?;
    if n == 0 || n > MAX_REFS {
        return Err(ManifestError::Limits);
    }
    let mut refs = Vec::with_capacity(n);
    for _ in 0..n {
        refs.push(decode_chunk_ref(d)?);
    }
    Ok(refs)
}

// ---------------------------------------------------------------- validation

fn sum_lens(refs: &[ChunkRef]) -> u64 {
    // <= 40,000 * 4 MiB, no overflow.
    refs.iter().map(|r| u64::from(r.len)).sum()
}

fn check_media_type(m: &Option<String>) -> Result<(), ManifestError> {
    match m {
        Some(t) if t.is_empty() || t.len() > MAX_MEDIA_TYPE => Err(ManifestError::Limits),
        _ => Ok(()),
    }
}

pub(crate) fn check_refs(refs: &[ChunkRef]) -> Result<(), ManifestError> {
    if refs.is_empty() || refs.len() > MAX_REFS {
        return Err(ManifestError::Limits);
    }
    if refs
        .iter()
        .any(|r| r.len == 0 || u64::from(r.len) > MAX_CHUNK)
    {
        return Err(ManifestError::Limits);
    }
    Ok(())
}

/// C-11.5 steps 2-4 and 6 on a root manifest, plus the step 5 checks visible in the root.
pub(crate) fn check_root(m: &Manifest) -> Result<(), ManifestError> {
    check_media_type(&m.media_type)?;
    match &m.content {
        Content::Inline(data) => {
            if data.len() as u64 > INLINE_MAX || m.size > INLINE_MAX {
                return Err(ManifestError::InlineTooLarge);
            }
            if data.len() as u64 != m.size {
                return Err(ManifestError::SizeMismatch);
            }
        }
        Content::Chunks(refs) => {
            check_refs(refs)?;
            if sum_lens(refs) != m.size {
                return Err(ManifestError::SizeMismatch);
            }
        }
        Content::Subs(subs) => {
            if subs.len() < 2 || subs.len() > MAX_REFS {
                return Err(ManifestError::Limits);
            }
            if subs.iter().any(|s| {
                s.len == 0
                    || u64::from(s.len) > MAX_MANIFEST_BODY
                    || s.size == 0
                    || s.size > MAX_SUB_SIZE
            }) {
                return Err(ManifestError::Limits);
            }
            // <= 40,000 * MAX_SUB_SIZE < 2^64.
            let total: u64 = subs.iter().map(|s| s.size).sum();
            if total != m.size {
                return Err(ManifestError::SizeMismatch);
            }
        }
    }
    Ok(())
}

/// Full C-11.5 validation of a root manifest and its opened sub-manifests (in order; empty
/// unless the content is `Subs`): steps 2-6, including "every sub except the last has
/// exactly 40,000 refs" and `Σ len = sub.size`.
pub fn validate(m: &Manifest, subs: &[SubManifest]) -> Result<(), ManifestError> {
    validate_width(m, subs, MAX_REFS)
}

pub(crate) fn validate_width(
    m: &Manifest,
    subs: &[SubManifest],
    limit: usize,
) -> Result<(), ManifestError> {
    check_root(m)?;
    match &m.content {
        Content::Subs(srefs) => {
            if subs.len() != srefs.len() {
                return Err(ManifestError::SubStructure);
            }
            for (k, (sr, sm)) in srefs.iter().zip(subs).enumerate() {
                check_refs(&sm.refs)?;
                if sm.refs.len() > limit || (k + 1 < srefs.len() && sm.refs.len() != limit) {
                    return Err(ManifestError::SubStructure);
                }
                if sum_lens(&sm.refs) != sr.size {
                    return Err(ManifestError::SizeMismatch);
                }
            }
        }
        _ => {
            if !subs.is_empty() {
                return Err(ManifestError::SubStructure);
            }
        }
    }
    Ok(())
}

fn root_aead(fk: &FileKey) -> (AeadKey, [u8; 19]) {
    manifest_root_key(fk)
}

impl Manifest {
    /// The deterministic CBOR body (C-11.1).
    pub fn encode(&self) -> Vec<u8> {
        let mut e = Encoder::new();
        e.array(4);
        e.u64(FORMAT);
        e.u64(self.size);
        match &self.media_type {
            Some(t) => e.text(t),
            None => e.null(),
        }
        e.array(2);
        match &self.content {
            Content::Inline(data) => {
                e.u64(TAG_INLINE);
                e.bytes(data);
            }
            Content::Chunks(refs) => {
                e.u64(TAG_CHUNKS);
                e.array(refs.len());
                for r in refs {
                    encode_chunk_ref(&mut e, r);
                }
            }
            Content::Subs(subs) => {
                e.u64(TAG_SUBS);
                e.array(subs.len());
                for s in subs {
                    encode_sub_ref(&mut e, s);
                }
            }
        }
        e.into_vec()
    }

    /// Decodes and validates a root body: C-11.5 steps 1-4 and 6 (and the parts of step 5
    /// visible without the sub-manifests).
    pub fn decode(body: &[u8]) -> Result<Self, ManifestError> {
        let mut d = Decoder::new(body);
        d.array_of(4).map_err(dec)?;
        if d.u64().map_err(dec)? != FORMAT {
            return Err(ManifestError::Format);
        }
        let size = d.u64().map_err(dec)?;
        let media_type = if d.peek_null().map_err(dec)? {
            d.null().map_err(dec)?;
            None
        } else {
            Some(d.text().map_err(dec)?.to_owned())
        };
        d.array_of(2).map_err(dec)?;
        let content = match d.u64().map_err(dec)? {
            TAG_INLINE => {
                let data = d.bytes().map_err(dec)?;
                if data.len() as u64 > INLINE_MAX {
                    return Err(ManifestError::InlineTooLarge);
                }
                Content::Inline(data.to_vec())
            }
            TAG_CHUNKS => Content::Chunks(decode_refs(&mut d)?),
            TAG_SUBS => {
                let n = d.array().map_err(dec)?;
                if !(2..=MAX_REFS).contains(&n) {
                    return Err(ManifestError::Limits);
                }
                let mut subs = Vec::with_capacity(n);
                for _ in 0..n {
                    subs.push(decode_sub_ref(&mut d)?);
                }
                Content::Subs(subs)
            }
            _ => return Err(ManifestError::Format),
        };
        d.finish().map_err(dec)?;
        let m = Manifest {
            size,
            media_type,
            content,
        };
        check_root(&m)?;
        // Step 1: re-encodes to the identical bytes.
        if *Zeroizing::new(m.encode()) != body {
            return Err(ManifestError::NonCanonical);
        }
        Ok(m)
    }

    /// Seals the root manifest under `RK = KDF(FK, manifest key)` with a zero nonce prefix
    /// (C-12.1). The caller MUST use a fresh FK per distinct body (C-12.1). Validates the
    /// manifest first so writers never produce a body readers reject.
    pub fn seal_root(&self, fk: &FileKey) -> Result<SealedChunk, ManifestError> {
        check_root(self)?;
        let body = Zeroizing::new(self.encode());
        if body.len() as u64 > MAX_MANIFEST_BODY {
            return Err(ManifestError::TooLarge);
        }
        let (rk, prefix) = root_aead(fk);
        let container = container::seal(&rk, &prefix, &body)?;
        Ok(SealedChunk {
            id: chunk_id(&container),
            container,
        })
    }

    /// Opens a root manifest (C-12.5): `chunk_id(container) = id`, at most 4 MiB (C-13.1),
    /// C-8.8 with `(RK, 0^19)` and the length from the container's own shape, then
    /// [`decode`](Self::decode). Sub-manifests and `edges_hash` are checked by the caller
    /// ([`SubManifest::open`], [`validate`], [`crate::edge_list`]).
    pub fn open_root(
        fk: &FileKey,
        id: &ManifestId,
        container: &[u8],
    ) -> Result<Self, ManifestError> {
        if container.len() as u64 > MAX_MANIFEST_BYTES {
            return Err(ManifestError::TooLarge);
        }
        if chunk_id(container).0 != id.0 {
            return Err(ManifestError::IdMismatch);
        }
        let (rk, prefix) = root_aead(fk);
        let body = Zeroizing::new(container::open(&rk, &prefix, None, container)?);
        if body.len() as u64 > MAX_MANIFEST_BODY {
            return Err(ManifestError::TooLarge);
        }
        Manifest::decode(&body)
    }
}

impl SubManifest {
    /// The deterministic CBOR body (C-11.1).
    pub fn encode(&self) -> Vec<u8> {
        let mut e = Encoder::new();
        e.array(2);
        e.u64(FORMAT);
        e.array(self.refs.len());
        for r in &self.refs {
            encode_chunk_ref(&mut e, r);
        }
        e.into_vec()
    }

    /// Decodes and validates a sub-manifest body (C-11.5 steps 1, 2, 4).
    pub fn decode(body: &[u8]) -> Result<Self, ManifestError> {
        let mut d = Decoder::new(body);
        d.array_of(2).map_err(dec)?;
        if d.u64().map_err(dec)? != FORMAT {
            return Err(ManifestError::Format);
        }
        let refs = decode_refs(&mut d)?;
        d.finish().map_err(dec)?;
        let s = SubManifest { refs };
        if *Zeroizing::new(s.encode()) != body {
            return Err(ManifestError::NonCanonical);
        }
        Ok(s)
    }

    /// Seals a sub-manifest synthetic-IV style (C-12.2): `hs = MAC(FK, manifest sub,
    /// body)`, `SK = KDF(FK, manifest sub key, hs)`, prefix `hs[0..19]`.
    pub fn seal(&self, fk: &FileKey) -> Result<(SubRef, SealedChunk), ManifestError> {
        check_refs(&self.refs)?;
        let body = Zeroizing::new(self.encode());
        if body.len() as u64 > MAX_MANIFEST_BODY {
            return Err(ManifestError::TooLarge);
        }
        let (sk, prefix) = manifest_sub_key(fk, &body);
        let container = container::seal(&sk, &prefix, &body)?;
        let id = chunk_id(&container);
        // AeadKey is always 32 bytes, so this cannot fail.
        let key = ChunkKey::from_slice(sk.expose_secret()).map_err(|_| ManifestError::Format)?;
        Ok((
            SubRef {
                id,
                key,
                nonce: prefix,
                len: body.len() as u32,
                size: sum_lens(&self.refs),
            },
            SealedChunk { id, container },
        ))
    }

    /// Opens a sub-manifest (C-12.5): `chunk_id(container) = r.id`,
    /// `|container| = container_len(r.len)`, C-8.8 with `(r.key, r.nonce)`, decode, and
    /// `Σ len = r.size` (C-11.5 step 5).
    pub fn open(r: &SubRef, container: &[u8]) -> Result<Self, ManifestError> {
        let len = u64::from(r.len);
        if len == 0 || len > MAX_MANIFEST_BODY {
            return Err(ManifestError::Limits);
        }
        if chunk_id(container) != r.id {
            return Err(ManifestError::IdMismatch);
        }
        let body = Zeroizing::new(container::open(
            &r.key.as_aead_key(),
            &r.nonce,
            Some(len),
            container,
        )?);
        let s = SubManifest::decode(&body)?;
        if sum_lens(&s.refs) != r.size {
            return Err(ManifestError::SizeMismatch);
        }
        Ok(s)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::chunker::tests::keys;
    use crate::data::seal_data_chunk;
    use crate::error::ChunkError;

    /// Synthetic ref `i` of C-17.3 (test-only plain BLAKE3).
    pub(crate) fn synth_ref(i: u32, len: u32) -> ChunkRef {
        let h = |tag: &[u8]| {
            let mut x = blake3::Hasher::new();
            x.update(tag);
            x.update(&i.to_le_bytes());
            *x.finalize().as_bytes()
        };
        let mut nonce = [0u8; 19];
        nonce.copy_from_slice(&h(b"tv-nonce")[..19]);
        ChunkRef {
            id: ChunkId(h(b"tv-id")),
            key: ChunkKey::from_bytes(h(b"tv-key")),
            nonce,
            len,
        }
    }

    pub(crate) fn fk() -> FileKey {
        FileKey::from_bytes(core::array::from_fn(|i| 0x40 + i as u8))
    }

    fn chunks_manifest(refs: Vec<ChunkRef>) -> Manifest {
        Manifest {
            size: sum_lens(&refs),
            media_type: Some("audio/flac".into()),
            content: Content::Chunks(refs),
        }
    }

    /// chunker.md C-11.1 / C-17.3: the empty object body is `84 01 00 f6 82 00 40`.
    #[test]
    fn empty_body_c11_1() {
        let m = Manifest {
            size: 0,
            media_type: None,
            content: Content::Inline(vec![]),
        };
        assert_eq!(m.encode(), [0x84, 0x01, 0x00, 0xf6, 0x82, 0x00, 0x40]);
        assert_eq!(Manifest::decode(&m.encode()).unwrap(), m);
    }

    /// chunker.md C-11.1: round trips of every content kind; chunk_ref is 4 fields and
    /// sub_ref 5, so neither kind parses as the other (C-11.3).
    #[test]
    fn round_trips_c11_1() {
        let m = chunks_manifest((0..5).map(|i| synth_ref(i, 1000 + i)).collect());
        let b = m.encode();
        assert_eq!(Manifest::decode(&b).unwrap(), m);
        let s = SubManifest {
            refs: (0..3).map(|i| synth_ref(i, 7)).collect(),
        };
        let sb = s.encode();
        assert_eq!(SubManifest::decode(&sb).unwrap(), s);
        assert_eq!(Manifest::decode(&sb), Err(ManifestError::Format));
        assert_eq!(SubManifest::decode(&b), Err(ManifestError::Format));
        let (sr, _) = s.seal(&fk()).unwrap();
        let m2 = Manifest {
            size: 42,
            media_type: None,
            content: Content::Subs(vec![sr.clone(), sr]),
        };
        assert_eq!(Manifest::decode(&m2.encode()).unwrap(), m2);
    }

    /// chunker.md C-11.5: reader validation rejects every malformed body with the right
    /// error (steps 1-6).
    #[test]
    fn decode_rejects_c11_5() {
        let empty = [0x84u8, 0x01, 0x00, 0xf6, 0x82, 0x00, 0x40];
        let cases: Vec<(Vec<u8>, ManifestError)> = vec![
            // step 1: non-shortest uint, trailing bytes, truncation, indefinite length
            (
                vec![0x84, 0x01, 0x18, 0x00, 0xf6, 0x82, 0x00, 0x40],
                ManifestError::NonCanonical,
            ),
            ([&empty[..], &[0x00]].concat(), ManifestError::NonCanonical),
            (empty[..6].to_vec(), ManifestError::Cbor),
            (
                vec![0x9f, 0x01, 0x00, 0xf6, 0x82, 0x00, 0x40, 0xff],
                ManifestError::NonCanonical,
            ),
            // step 1: invalid UTF-8 media type
            (
                vec![0x84, 0x01, 0x00, 0x61, 0xff, 0x82, 0x00, 0x40],
                ManifestError::Cbor,
            ),
            // step 2: format, tag, array lengths, types
            (
                vec![0x84, 0x02, 0x00, 0xf6, 0x82, 0x00, 0x40],
                ManifestError::Format,
            ),
            (
                vec![0x84, 0x01, 0x00, 0xf6, 0x82, 0x03, 0x40],
                ManifestError::Format,
            ),
            (vec![0x83, 0x01, 0x00, 0xf6], ManifestError::Format),
            (
                vec![0x84, 0x01, 0x00, 0xf6, 0x83, 0x00, 0x40, 0x00],
                ManifestError::Format,
            ),
            (
                vec![0x84, 0x01, 0x00, 0xf5, 0x82, 0x00, 0x40],
                ManifestError::Format,
            ),
            (
                vec![0x84, 0x01, 0x00, 0xf6, 0x82, 0x00, 0x60],
                ManifestError::Format,
            ),
            // step 3: inline size mismatch
            (
                vec![0x84, 0x01, 0x01, 0xf6, 0x82, 0x00, 0x40],
                ManifestError::SizeMismatch,
            ),
            // step 4: empty chunks
            (
                vec![0x84, 0x01, 0x01, 0xf6, 0x82, 0x01, 0x80],
                ManifestError::Limits,
            ),
            // step 6: empty media type
            (
                vec![0x84, 0x01, 0x00, 0x60, 0x82, 0x00, 0x40],
                ManifestError::Limits,
            ),
        ];
        for (b, e) in cases {
            assert_eq!(Manifest::decode(&b), Err(e.clone()), "{}", hex::encode(&b));
        }
        // step 3: inline larger than 4095.
        let m = Manifest {
            size: 4096,
            media_type: None,
            content: Content::Inline(vec![0; 4096]),
        };
        assert_eq!(
            Manifest::decode(&m.encode()),
            Err(ManifestError::InlineTooLarge)
        );
        assert_eq!(m.seal_root(&fk()), Err(ManifestError::InlineTooLarge));
        // step 4: Σ len ≠ size, len 0, len > 4 MiB, > 40,000 refs.
        let mut m = chunks_manifest(vec![synth_ref(0, 10)]);
        m.size = 11;
        assert_eq!(
            Manifest::decode(&m.encode()),
            Err(ManifestError::SizeMismatch)
        );
        for len in [0u32, MAX_CHUNK as u32 + 1] {
            let m = chunks_manifest(vec![synth_ref(0, len)]);
            assert_eq!(Manifest::decode(&m.encode()), Err(ManifestError::Limits));
        }
        let m = chunks_manifest((0..=MAX_REFS as u32).map(|i| synth_ref(i, 1)).collect());
        assert_eq!(Manifest::decode(&m.encode()), Err(ManifestError::Limits));
        // step 5: one sub; Σ sub.size ≠ size; sub.len over the limit.
        let (sr, _) = SubManifest {
            refs: vec![synth_ref(0, 5)],
        }
        .seal(&fk())
        .unwrap();
        let one = Manifest {
            size: 5,
            media_type: None,
            content: Content::Subs(vec![sr.clone()]),
        };
        assert_eq!(Manifest::decode(&one.encode()), Err(ManifestError::Limits));
        let two = Manifest {
            size: 11,
            media_type: None,
            content: Content::Subs(vec![sr.clone(), sr.clone()]),
        };
        assert_eq!(
            Manifest::decode(&two.encode()),
            Err(ManifestError::SizeMismatch)
        );
        let big = SubRef {
            len: MAX_MANIFEST_BODY as u32 + 1,
            ..sr.clone()
        };
        let m = Manifest {
            size: 10,
            media_type: None,
            content: Content::Subs(vec![big, sr]),
        };
        assert_eq!(Manifest::decode(&m.encode()), Err(ManifestError::Limits));
        // step 6: media type longer than 255 bytes.
        let mut m = chunks_manifest(vec![synth_ref(0, 10)]);
        m.media_type = Some("a".repeat(256));
        assert_eq!(Manifest::decode(&m.encode()), Err(ManifestError::Limits));
        m.media_type = Some("a".repeat(255));
        assert!(Manifest::decode(&m.encode()).is_ok());
        // Wrong-size id / nonce fields.
        let mut b = chunks_manifest(vec![synth_ref(0, 10)]).encode();
        let pos = b.iter().position(|&x| x == 0x58).unwrap(); // first bstr(32) head
        b[pos + 1] = 31;
        assert!(Manifest::decode(&b).is_err());
    }

    /// chunker.md C-11.5 step 1 (adversarial): every truncation and every single-byte
    /// mutation of valid root and sub bodies is rejected or decodes to a manifest that
    /// re-encodes to exactly the mutated bytes; nothing panics. Huge claimed counts are
    /// rejected without allocation.
    #[test]
    fn mutations_never_panic_c11_5() {
        let (sr, _) = SubManifest {
            refs: vec![synth_ref(0, 5)],
        }
        .seal(&fk())
        .unwrap();
        let bodies = [
            chunks_manifest(vec![synth_ref(0, 10), synth_ref(1, 20)]).encode(),
            Manifest {
                size: 10,
                media_type: Some("text/plain".into()),
                content: Content::Subs(vec![sr.clone(), sr]),
            }
            .encode(),
            Manifest {
                size: 3,
                media_type: None,
                content: Content::Inline(vec![1, 2, 3]),
            }
            .encode(),
        ];
        for b in &bodies {
            for cut in 0..b.len() {
                assert!(Manifest::decode(&b[..cut]).is_err());
                assert!(SubManifest::decode(&b[..cut]).is_err());
            }
            for i in 0..b.len() {
                for delta in [1u8, 0x80, 0xff] {
                    let mut t = b.clone();
                    t[i] = t[i].wrapping_add(delta);
                    if let Ok(m) = Manifest::decode(&t) {
                        assert_eq!(m.encode(), t);
                    }
                    if let Ok(m) = SubManifest::decode(&t) {
                        assert_eq!(m.encode(), t);
                    }
                }
            }
        }
        // Array heads claiming 2^32 - 1 refs / subs with a short input.
        let huge_chunks = [
            0x84, 0x01, 0x01, 0xf6, 0x82, 0x01, 0x9a, 0xff, 0xff, 0xff, 0xff,
        ];
        assert!(Manifest::decode(&huge_chunks).is_err());
        let huge_subs = [
            0x84, 0x01, 0x01, 0xf6, 0x82, 0x02, 0x9a, 0xff, 0xff, 0xff, 0xff,
        ];
        assert!(Manifest::decode(&huge_subs).is_err());
        assert!(SubManifest::decode(&[0x82, 0x01, 0x9a, 0xff, 0xff, 0xff, 0xff]).is_err());
        // size = u64::MAX with chunks whose lengths cannot sum to it.
        let mut m = chunks_manifest(vec![synth_ref(0, 10)]);
        m.size = u64::MAX;
        assert_eq!(
            Manifest::decode(&m.encode()),
            Err(ManifestError::SizeMismatch)
        );
    }

    /// chunker.md C-12.5 (replayed / substituted): a sub-manifest of another object, or a
    /// root replayed under another FK, does not open.
    #[test]
    fn replayed_manifests_c12_5() {
        let a = SubManifest {
            refs: vec![synth_ref(0, 5)],
        };
        let (sra, sca) = a.seal(&fk()).unwrap();
        let (srb, _) = a.seal(&FileKey::from_bytes([1; 32])).unwrap();
        // Same body under another FK: different key and nonce, so a different container.
        assert_ne!(srb.id, sra.id);
        assert_eq!(
            SubManifest::open(&srb, &sca.container),
            Err(ManifestError::IdMismatch)
        );
        // A ref claiming sra's id with another object's key cannot open it.
        let forged = SubRef {
            id: sra.id,
            ..srb.clone()
        };
        assert_eq!(
            SubManifest::open(&forged, &sca.container),
            Err(ManifestError::Container(Box::new(ChunkError::Auth {
                segment: 0
            })))
        );
    }

    /// chunker.md C-11.5: readers MUST NOT reject chunks shorter than MIN_CHUNK.
    #[test]
    fn short_chunks_accepted_c11_5() {
        let m = chunks_manifest(vec![synth_ref(0, 1), synth_ref(1, 2), synth_ref(2, 3)]);
        assert!(Manifest::decode(&m.encode()).is_ok());
    }

    /// chunker.md C-12.1: root manifest under RK = KDF(FK, manifest key), zero prefix;
    /// open checks the ID, every tag and the body.
    #[test]
    fn root_seal_open_c12_1() {
        let s = keys();
        let (r, _) = seal_data_chunk(&s, &[1, 2, 3]).unwrap();
        let m = chunks_manifest(vec![r]);
        let sealed = m.seal_root(&fk()).unwrap();
        let body = m.encode();
        let (rk, p) = manifest_root_key(&fk());
        assert_eq!(p, [0; 19]);
        assert_eq!(sealed.container, container::seal(&rk, &p, &body).unwrap());
        let id = ManifestId(sealed.id.0);
        assert_eq!(
            Manifest::open_root(&fk(), &id, &sealed.container).unwrap(),
            m
        );
        // Deterministic re-seal of the identical body (a retry) gives identical bytes.
        assert_eq!(m.seal_root(&fk()).unwrap(), sealed);
        // Wrong FK, wrong id, tampering, truncation.
        let other = FileKey::from_bytes([1; 32]);
        assert_eq!(
            Manifest::open_root(&other, &id, &sealed.container),
            Err(ManifestError::Container(Box::new(ChunkError::Auth {
                segment: 0
            })))
        );
        assert_eq!(
            Manifest::open_root(&fk(), &ManifestId([0; 32]), &sealed.container),
            Err(ManifestError::IdMismatch)
        );
        let mut t = sealed.container.clone();
        t[5] ^= 1;
        assert_eq!(
            Manifest::open_root(&fk(), &ManifestId(chunk_id(&t).0), &t),
            Err(ManifestError::Container(Box::new(ChunkError::Auth {
                segment: 0
            })))
        );
        let cut = &sealed.container[..sealed.container.len() - 1];
        assert_eq!(
            Manifest::open_root(&fk(), &ManifestId(chunk_id(cut).0), cut),
            Err(ManifestError::Container(Box::new(ChunkError::BadShape)))
        );
        // C-13.1: a container larger than 4 MiB is rejected before anything else.
        let huge = vec![0u8; MAX_MANIFEST_BYTES as usize + 1];
        assert_eq!(
            Manifest::open_root(&fk(), &ManifestId(chunk_id(&huge).0), &huge),
            Err(ManifestError::TooLarge)
        );
        // A well-formed container whose body is not a manifest.
        let junk = container::seal(&rk, &p, b"not cbor").unwrap();
        assert_eq!(
            Manifest::open_root(&fk(), &ManifestId(chunk_id(&junk).0), &junk),
            Err(ManifestError::Format)
        );
        // A sub-manifest container is not a root (different key and body shape).
        let sub = SubManifest {
            refs: vec![synth_ref(0, 3)],
        };
        let (_, sc) = sub.seal(&fk()).unwrap();
        assert!(Manifest::open_root(&fk(), &ManifestId(sc.id.0), &sc.container).is_err());
    }

    /// chunker.md C-12.2: sub-manifests are sealed synthetic-IV style from FK; open checks
    /// the ID, length, tags, body and Σ len = sub.size.
    #[test]
    fn sub_seal_open_c12_2() {
        let sub = SubManifest {
            refs: (0..10).map(|i| synth_ref(i, 100)).collect(),
        };
        let (sr, sc) = sub.seal(&fk()).unwrap();
        let body = sub.encode();
        let (sk, p) = manifest_sub_key(&fk(), &body);
        assert!(sr.key.as_aead_key().ct_eq(&sk));
        assert_eq!(sr.nonce, p);
        assert_eq!(sr.len as usize, body.len());
        assert_eq!(sr.size, 1000);
        assert_eq!(
            sc.container.len() as u64,
            container::container_len(body.len() as u64)
        );
        assert_eq!(SubManifest::open(&sr, &sc.container).unwrap(), sub);
        // Same body twice: identical (synthetic IV); a different body: different key/nonce.
        assert_eq!(sub.seal(&fk()).unwrap().0, sr);
        let sub2 = SubManifest {
            refs: (0..10).map(|i| synth_ref(i, 101)).collect(),
        };
        let (sr2, sc2) = sub2.seal(&fk()).unwrap();
        assert_ne!(sr2.nonce, sr.nonce);
        // Substituted container, wrong size, wrong len, tampered.
        assert_eq!(
            SubManifest::open(&sr, &sc2.container),
            Err(ManifestError::IdMismatch)
        );
        let lying = SubRef {
            size: 999,
            ..sr.clone()
        };
        assert_eq!(
            SubManifest::open(&lying, &sc.container),
            Err(ManifestError::SizeMismatch)
        );
        let lying = SubRef {
            len: sr.len + 100,
            ..sr.clone()
        };
        assert_eq!(
            SubManifest::open(&lying, &sc.container),
            Err(ManifestError::Container(Box::new(
                ChunkError::LengthMismatch
            )))
        );
        let lying = SubRef {
            len: 0,
            ..sr.clone()
        };
        assert_eq!(
            SubManifest::open(&lying, &sc.container),
            Err(ManifestError::Limits)
        );
        // Empty and oversize sub-manifests cannot be sealed.
        assert_eq!(
            SubManifest { refs: vec![] }.seal(&fk()),
            Err(ManifestError::Limits)
        );
        assert!(
            SubManifest {
                refs: (0..=MAX_REFS as u32).map(|i| synth_ref(i, 1)).collect()
            }
            .seal(&fk())
            .is_err()
        );
        // Sub body decode errors.
        assert_eq!(
            SubManifest::decode(&[0x82, 0x01, 0x80]),
            Err(ManifestError::Limits)
        );
        assert_eq!(
            SubManifest::decode(&[0x82, 0x02, 0x80]),
            Err(ManifestError::Format)
        );
        assert_eq!(
            SubManifest::decode(&[&body[..], &[0]].concat()),
            Err(ManifestError::NonCanonical)
        );
    }

    /// chunker.md C-11.5 step 5: full validation with sub-manifests.
    #[test]
    fn validate_subs_c11_5() {
        let full = SubManifest {
            refs: (0..MAX_REFS as u32).map(|i| synth_ref(i, 1)).collect(),
        };
        let last = SubManifest {
            refs: vec![synth_ref(7, 3)],
        };
        let (fr, _) = full.seal(&fk()).unwrap();
        let (lr, _) = last.seal(&fk()).unwrap();
        let m = Manifest {
            size: MAX_REFS as u64 + 3,
            media_type: None,
            content: Content::Subs(vec![fr.clone(), lr.clone()]),
        };
        assert!(validate(&m, &[full.clone(), last.clone()]).is_ok());
        // Missing or extra subs.
        assert_eq!(
            validate(&m, std::slice::from_ref(&full)),
            Err(ManifestError::SubStructure)
        );
        let chunks = chunks_manifest(vec![synth_ref(0, 1)]);
        assert_eq!(
            validate(&chunks, std::slice::from_ref(&last)),
            Err(ManifestError::SubStructure)
        );
        assert!(validate(&chunks, &[]).is_ok());
        // A non-last sub with 39,999 refs.
        let short = SubManifest {
            refs: full.refs[..MAX_REFS - 1].to_vec(),
        };
        let (sr, _) = short.seal(&fk()).unwrap();
        let m2 = Manifest {
            size: MAX_REFS as u64 - 1 + 3,
            media_type: None,
            content: Content::Subs(vec![sr, lr.clone()]),
        };
        assert_eq!(
            validate(&m2, &[short, last.clone()]),
            Err(ManifestError::SubStructure)
        );
        // Σ len of a sub ≠ its sub.size.
        let wrong = SubManifest {
            refs: vec![synth_ref(7, 4)],
        };
        assert_eq!(
            validate(&m, &[full, wrong]),
            Err(ManifestError::SizeMismatch)
        );
    }
}
