//! Data chunks (chunker.md C-9, spec 5.2) and segment-range reads (C-10.2).

use fsync_crypto::chunk::nonce_prefix;
use fsync_crypto::secret::ChunkKey;
use fsync_proto::ids::ChunkId;
use zeroize::Zeroizing;

use crate::consts::{FRAME_LEN_PREFIX, HEADER, HEADER_BYTES, MAX_CHUNK, SEGMENT};
use crate::container::{self, open_segments, segment_byte_range};
use crate::error::ChunkError;
use crate::keys::SpaceChunking;

/// `HASH("fsync chunk id v1" || container)` (C-8.6); wraps crypto's `chunk::chunk_id`.
pub fn chunk_id(container: &[u8]) -> ChunkId {
    ChunkId(fsync_crypto::chunk::chunk_id(container))
}

/// What a reader needs to open a data chunk (C-9, C-11.1 `chunk_ref`). `key` is crypto's
/// `ChunkKey` (zeroizes on drop, `Debug` redacts).
#[derive(Clone, Debug)]
pub struct ChunkRef {
    /// `chunk_id` of the container.
    pub id: ChunkId,
    /// `CK`.
    pub key: ChunkKey,
    /// STREAM nonce prefix `h[0..19]` (C-9.2).
    pub nonce: [u8; 19],
    /// Data bytes, `1 ..= MAX_CHUNK`.
    pub len: u32,
}

impl PartialEq for ChunkRef {
    fn eq(&self, o: &Self) -> bool {
        self.id == o.id && self.key.ct_eq(&o.key) && self.nonce == o.nonce && self.len == o.len
    }
}

impl Eq for ChunkRef {}

/// A sealed container and its ID, ready for `PUT …/chunks`.
#[derive(Clone, PartialEq, Eq)]
pub struct SealedChunk {
    /// `chunk_id(container)`.
    pub id: ChunkId,
    /// The ciphertext container (C-8).
    pub container: Vec<u8>,
}

impl core::fmt::Debug for SealedChunk {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("SealedChunk")
            .field("id", &self.id)
            .field("len", &self.container.len())
            .finish()
    }
}

/// Seals one data chunk under the space's DK (C-9): `h = MAC(DK, chunk, data)`,
/// `CK = KDF(DK, chunk key, h)`, prefix `h[0..19]`, container, `chunk_id`. Deterministic
/// (C-9.1). `data` must be `1 ..= MAX_CHUNK` bytes.
pub fn seal_data_chunk(
    space: &SpaceChunking,
    data: &[u8],
) -> Result<(ChunkRef, SealedChunk), ChunkError> {
    let (ck, nonce) = data_material(space, data)?;
    let container = container::seal(&ck.as_aead_key(), &nonce, data)?;
    let id = chunk_id(&container);
    Ok((
        ChunkRef {
            id,
            key: ck,
            nonce,
            len: data.len() as u32,
        },
        SealedChunk { id, container },
    ))
}

pub(crate) fn data_material(
    space: &SpaceChunking,
    data: &[u8],
) -> Result<(ChunkKey, [u8; 19]), ChunkError> {
    if data.is_empty() {
        return Err(ChunkError::Empty);
    }
    if data.len() as u64 > MAX_CHUNK {
        return Err(ChunkError::TooLarge);
    }
    let dk = space.dedup_key();
    let h = Zeroizing::new(dk.chunk_mac(data));
    Ok((dk.chunk_key(&h), nonce_prefix(&h)))
}

/// Opens a whole data chunk (C-9.4): `|container| = container_len(r.len)`,
/// `chunk_id(container) = r.id`, then C-8.8 with `(r.key, r.nonce)`. No DK needed (C-9.3).
pub fn open_data_chunk(r: &ChunkRef, container: &[u8]) -> Result<Vec<u8>, ChunkError> {
    let len = u64::from(r.len);
    if len == 0 || len > MAX_CHUNK || container.len() as u64 != container::container_len(len) {
        return Err(ChunkError::LengthMismatch);
    }
    if chunk_id(container) != r.id {
        return Err(ChunkError::IdMismatch);
    }
    container::open(&r.key.as_aead_key(), &r.nonce, Some(len), container)
}

/// Opens a data chunk referenced without a length, e.g. a Prolly `PageRef` (C-16.3, C-16.4).
/// Checks, in order: `chunk_id(container) = id`; shape; header; every tag;
/// `1 <= len <= MAX_CHUNK` and `container_len(len) = |container|` for the frame prefix
/// `len`; zero padding.
pub fn open_data_chunk_unsized(
    id: &ChunkId,
    key: &ChunkKey,
    nonce: &[u8; 19],
    container: &[u8],
) -> Result<Vec<u8>, ChunkError> {
    if chunk_id(container) != *id {
        return Err(ChunkError::IdMismatch);
    }
    container::open(&key.as_aead_key(), nonce, None, container)
}

/// Opens the bytes the server returned for segments `first ..= last` of the chunk `r`
/// (C-10.1, C-10.2). Returns `(data_offset, data)`: the data bytes held by those segments
/// and the offset of the first one within the chunk. Checks the response length, the
/// header and length prefix when `first = 0`, every tag with the right `last` flag, and
/// that padding bytes are zero. Cannot check `chunk_id` (C-10.4).
pub fn open_data_segments(
    r: &ChunkRef,
    first: u32,
    last: u32,
    bytes: &[u8],
) -> Result<(u64, Vec<u8>), ChunkError> {
    let len = u64::from(r.len);
    if len == 0 || len > MAX_CHUNK {
        return Err(ChunkError::LengthMismatch);
    }
    let clen = container::container_len(len);
    let nseg = container::shape(clen)?.nseg;
    let range = segment_byte_range(clen, Some(first), Some(last)).ok_or(ChunkError::BadRange)?;
    if bytes.len() as u64 != range.end - range.start {
        return Err(ChunkError::LengthMismatch);
    }
    let sealed = if first == 0 {
        if bytes[..HEADER as usize] != HEADER_BYTES {
            return Err(ChunkError::BadHeader);
        }
        &bytes[HEADER as usize..]
    } else {
        bytes
    };
    let frame = open_segments(&r.key.as_aead_key(), &r.nonce, nseg, first, sealed)?;
    // Frame offset of the first returned byte; data byte d is frame byte d + 4 (C-10.3).
    let fstart = u64::from(first) * SEGMENT;
    let fend = fstart + frame.len() as u64;
    let data_start = fstart.max(FRAME_LEN_PREFIX);
    let data_end = fend.min(FRAME_LEN_PREFIX + len);
    if first == 0 {
        let p = u64::from(u32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]));
        if p != len {
            return Err(ChunkError::LengthMismatch);
        }
    }
    // Padding: frame bytes at or after 4 + len.
    let pad_from = (FRAME_LEN_PREFIX + len).clamp(fstart, fend);
    if frame[(pad_from - fstart) as usize..]
        .iter()
        .any(|&b| b != 0)
    {
        return Err(ChunkError::NonZeroPadding);
    }
    if data_end <= data_start {
        // Only padding in these segments (possible for the last segments of large chunks).
        return Ok((len, Vec::new()));
    }
    let data = frame[(data_start - fstart) as usize..(data_end - fstart) as usize].to_vec();
    Ok((data_start - FRAME_LEN_PREFIX, data))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunker::tests::keys;
    use crate::consts::SEGMENT;
    use crate::container::{container_len, segments_for};
    use crate::keys::tests::tv;
    use fsync_crypto::secret::DedupKey;

    /// spec 5.2 / chunker.md C-9: h, CK, prefix and container follow the formulas;
    /// deterministic for a DK and data (C-9.1); readers need only the ref (C-9.3).
    #[test]
    fn seal_data_chunk_c9() {
        let s = keys();
        let dk = DedupKey::from_bytes(core::array::from_fn(|i| i as u8));
        let data = tv("data", 70_000);
        let (r, sealed) = seal_data_chunk(&s, &data).unwrap();
        let h = fsync_crypto::hash::mac(dk.expose_secret(), fsync_crypto::ctx::CHUNK_MAC, &[&data]);
        let ck = fsync_crypto::hash::kdf(dk.expose_secret(), fsync_crypto::ctx::CHUNK_KEY, &[&h]);
        assert_eq!(r.key.expose_secret(), &*ck);
        assert_eq!(r.nonce[..], h[..19]);
        assert_eq!(r.len, 70_000);
        assert_eq!(sealed.id, r.id);
        assert_eq!(
            r.id.0,
            fsync_crypto::hash::hash(fsync_crypto::ctx::CHUNK_ID, &[&sealed.container])
        );
        assert_eq!(sealed.container.len() as u64, container_len(70_000));
        let (r2, sealed2) = seal_data_chunk(&s, &data).unwrap();
        assert_eq!(r, r2);
        assert_eq!(sealed, sealed2);
        assert_eq!(open_data_chunk(&r, &sealed.container).unwrap(), data);
        assert_eq!(
            open_data_chunk_unsized(&r.id, &r.key, &r.nonce, &sealed.container).unwrap(),
            data
        );
        // A different DK gives a different chunk (spec 5.1, 5.2).
        let other = SpaceChunking::new(&DedupKey::from_bytes([7; 32]));
        assert_ne!(seal_data_chunk(&other, &data).unwrap().0.id, r.id);
        // Bounds.
        assert_eq!(seal_data_chunk(&s, &[]).unwrap_err(), ChunkError::Empty);
        assert_eq!(
            seal_data_chunk(&s, &vec![0; MAX_CHUNK as usize + 1]).unwrap_err(),
            ChunkError::TooLarge
        );
        let (rmax, smax) = seal_data_chunk(&s, &vec![3; MAX_CHUNK as usize]).unwrap();
        assert_eq!(
            smax.container.len() as u64,
            crate::consts::MAX_CHUNK_CIPHERTEXT
        );
        assert_eq!(
            open_data_chunk(&rmax, &smax.container).unwrap().len(),
            MAX_CHUNK as usize
        );
    }

    /// chunker.md C-9.4 / C-16.3: reader checks for full chunks reject a substituted,
    /// truncated, tampered or mislabelled container.
    #[test]
    fn open_data_chunk_rejects_c9_4() {
        let s = keys();
        let (r, sc) = seal_data_chunk(&s, &tv("a", 5000)).unwrap();
        let (r2, sc2) = seal_data_chunk(&s, &tv("b", 5000)).unwrap();
        // The server answers with another valid chunk of the same length.
        assert_eq!(
            open_data_chunk(&r, &sc2.container),
            Err(ChunkError::IdMismatch)
        );
        assert_eq!(
            open_data_chunk_unsized(&r.id, &r.key, &r.nonce, &sc2.container),
            Err(ChunkError::IdMismatch)
        );
        // Right ID but wrong key (a lying manifest): tag fails.
        let bad = ChunkRef {
            key: r2.key.clone(),
            ..r.clone()
        };
        assert_eq!(
            open_data_chunk(&bad, &sc.container),
            Err(ChunkError::Auth { segment: 0 })
        );
        // Wrong length in the ref.
        let bad = ChunkRef {
            len: 4999,
            ..r.clone()
        };
        assert_eq!(
            open_data_chunk(&bad, &sc.container),
            Err(ChunkError::LengthMismatch)
        );
        let bad = ChunkRef {
            len: 0,
            ..r.clone()
        };
        assert_eq!(
            open_data_chunk(&bad, &sc.container),
            Err(ChunkError::LengthMismatch)
        );
        // Truncated / tampered.
        assert_eq!(
            open_data_chunk(&r, &sc.container[..sc.container.len() - 1]),
            Err(ChunkError::LengthMismatch)
        );
        let mut t = sc.container.clone();
        t[100] ^= 1;
        assert_eq!(open_data_chunk(&r, &t), Err(ChunkError::IdMismatch));
        assert_eq!(
            open_data_chunk_unsized(&r.id, &r.key, &r.nonce, &t),
            Err(ChunkError::IdMismatch)
        );
        // Wrong nonce prefix with the right id.
        assert_eq!(
            open_data_chunk_unsized(&r.id, &r.key, &[0; 19], &sc.container),
            Err(ChunkError::Auth { segment: 0 })
        );
        // C-16.3: a non-container object (e.g. CheckpointRoot) under its own id fails shape.
        let blob = vec![1u8, 1, 9, 9, 9];
        assert_eq!(
            open_data_chunk_unsized(&chunk_id(&blob), &r.key, &r.nonce, &blob),
            Err(ChunkError::BadShape)
        );
    }

    /// chunker.md C-8.8 / C-16.3 (adversarial): arbitrary bytes of many lengths, including
    /// every valid container length, never panic and never open.
    #[test]
    fn garbage_never_opens_c16_3() {
        let s = keys();
        let (r, _) = seal_data_chunk(&s, &[9; 100]).unwrap();
        for n in (0usize..200).chain([65_554, 65_570, 131_106, 200_770]) {
            let g = tv("garbage", n);
            let id = chunk_id(&g);
            assert!(open_data_chunk_unsized(&id, &r.key, &r.nonce, &g).is_err());
            let mut hdr = g.clone();
            if hdr.len() >= 2 {
                hdr[..2].copy_from_slice(&HEADER_BYTES);
            }
            assert!(open_data_chunk_unsized(&chunk_id(&hdr), &r.key, &r.nonce, &hdr).is_err());
            for f in 0..3 {
                for l in f..3 {
                    assert!(open_data_segments(&r, f, l, &g).is_err());
                }
            }
        }
    }

    /// spec 10.3 / chunker.md C-10.1..C-10.3: segment-range reads of every (first, last)
    /// pair return exactly the covered data, and any data range maps to segments holding it.
    #[test]
    fn segment_reads_c10() {
        let s = keys();
        let data = tv("seg", 200_000);
        let (r, sc) = seal_data_chunk(&s, &data).unwrap();
        let c = &sc.container;
        let nseg = 4u32;
        for f in 0..nseg {
            for l in f..nseg {
                let range = segment_byte_range(c.len() as u64, Some(f), Some(l)).unwrap();
                let bytes = &c[range.start as usize..range.end as usize];
                let (off, got) = open_data_segments(&r, f, l, bytes).unwrap();
                let lo = (u64::from(f) * SEGMENT).saturating_sub(4);
                let hi = ((u64::from(l) + 1) * SEGMENT - 4).min(200_000);
                assert_eq!(off, lo);
                assert_eq!(got, data[lo as usize..hi as usize], "{f}..={l}");
            }
        }
        // C-10.3: any [x, y) is inside the segments segments_for returns.
        for (x, y) in [
            (0u32, 1u32),
            (65_531, 65_533),
            (65_532, 131_068),
            (199_999, 200_000),
        ] {
            let (f, l) = segments_for(200_000, x, y).unwrap();
            let range = segment_byte_range(c.len() as u64, Some(f), Some(l)).unwrap();
            let (off, got) =
                open_data_segments(&r, f, l, &c[range.start as usize..range.end as usize]).unwrap();
            assert!(off <= u64::from(x) && off + got.len() as u64 >= u64::from(y));
            assert_eq!(
                got[(u64::from(x) - off) as usize..(u64::from(y) - off) as usize],
                data[x as usize..y as usize]
            );
        }
    }

    /// chunker.md C-10.2: segment reads reject wrong response lengths, bad ranges, a bad
    /// header, a lying length prefix, reordered or tampered segments, wrong last flags.
    #[test]
    fn segment_reads_reject_c10_2() {
        let s = keys();
        let (r, sc) = seal_data_chunk(&s, &tv("seg", 200_000)).unwrap();
        let c = &sc.container;
        let seg = SEGMENT as usize + 16;
        let s1 = &c[2 + seg..2 + 2 * seg];
        let s2 = &c[2 + 2 * seg..2 + 3 * seg];
        assert!(open_data_segments(&r, 1, 1, s1).is_ok());
        // Wrong response length (short, long).
        assert_eq!(
            open_data_segments(&r, 1, 1, &s1[..seg - 1]),
            Err(ChunkError::LengthMismatch)
        );
        assert_eq!(
            open_data_segments(&r, 1, 2, s1),
            Err(ChunkError::LengthMismatch)
        );
        // Invalid ranges (C-10.1).
        assert_eq!(open_data_segments(&r, 2, 1, s1), Err(ChunkError::BadRange));
        assert_eq!(open_data_segments(&r, 0, 4, c), Err(ChunkError::BadRange));
        // Segment 2's bytes answered for segment 1 (replayed / out of order).
        assert_eq!(
            open_data_segments(&r, 1, 1, s2),
            Err(ChunkError::Auth { segment: 1 })
        );
        // Header must be checked when first = 0.
        let mut t = c[..2 + seg].to_vec();
        t[1] = 2;
        assert_eq!(open_data_segments(&r, 0, 0, &t), Err(ChunkError::BadHeader));
        // The last segment read as non-last is impossible: last is derived from ref.len,
        // so a ref with a larger len (more segments) fails the tag of the real last segment.
        let lying = ChunkRef {
            len: 200_000 + 70_000,
            ..r.clone()
        };
        let clen = container_len(u64::from(lying.len));
        let range = segment_byte_range(clen, Some(3), Some(3)).unwrap();
        assert_eq!(range.end - range.start, seg as u64);
        // Real segment 3 is shorter than a full one: length mismatch.
        assert_eq!(
            open_data_segments(&lying, 3, 3, &c[2 + 3 * seg..]),
            Err(ChunkError::LengthMismatch)
        );
        // Ref length off by one within the same container size: prefix check catches it.
        let off = ChunkRef {
            len: 199_999,
            ..r.clone()
        };
        assert_eq!(container_len(199_999), c.len() as u64);
        assert_eq!(
            open_data_segments(&off, 0, 0, &c[..2 + seg]),
            Err(ChunkError::LengthMismatch)
        );
        // ...and the padding check catches it on the last segment.
        assert_eq!(
            open_data_segments(&off, 3, 3, &c[2 + 3 * seg..]),
            Err(ChunkError::NonZeroPadding)
        );
    }

    /// chunker.md C-10.3: a trailing segment that holds only padding returns no data.
    #[test]
    fn padding_only_segment() {
        let s = keys();
        // 4 + len = 4_194_308 -> F = 4_325_376 = 66 segments; data ends in segment 64 and
        // segment 65 is all padding.
        let n = 4_194_304usize;
        let (r, sc) = seal_data_chunk(&s, &vec![5u8; n]).unwrap();
        let clen = sc.container.len() as u64;
        let nseg = crate::container::shape(clen).unwrap().nseg;
        assert_eq!(nseg, 66);
        let range = segment_byte_range(clen, Some(65), Some(65)).unwrap();
        let bytes = &sc.container[range.start as usize..range.end as usize];
        assert_eq!(
            open_data_segments(&r, 65, 65, bytes).unwrap(),
            (n as u64, vec![])
        );
        let range = segment_byte_range(clen, Some(64), Some(65)).unwrap();
        let bytes = &sc.container[range.start as usize..range.end as usize];
        assert_eq!(
            open_data_segments(&r, 64, 65, bytes).unwrap(),
            (n as u64 - 4, vec![5u8; 4])
        );
    }
}
