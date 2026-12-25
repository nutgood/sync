//! Page encryption and references (PT-3.7, PT-13 K1; spec 5.2, chunker.md C-9, C-16.3,
//! C-16.4).
//!
//! An E2EE page is a spec 5.2 data chunk under the writer's DK. E2EE pages are sealed with
//! `fsync_chunk::seal_data_chunk(&SpaceChunking, plaintext)` (through the
//! [`PageSealer`] impl of `SpaceChunking`) and opened only with
//! `fsync_chunk::open_data_chunk_unsized(id, ck, nonce, container)` ([`PageRef::open`]).

use core::fmt;
use std::rc::Rc;
use std::sync::Arc;

use fsync_chunk::plaintext::{Kind, Plaintext};
use fsync_chunk::{ChunkError, ChunkRef, SpaceChunking};
use fsync_crypto::secret::ChunkKey;
use fsync_proto::ids::ChunkId;

use crate::ProllyError;
use crate::params::MAX_PAGE_PLAINTEXT;

/// Bytes of a chunk nonce prefix (chunker.md C-2.1 `NONCE_PREFIX`).
pub const NONCE_LEN: usize = 19;

/// PT-3.5 `PageRef = [chunk_id, ck, nonce]`: everything a reader needs to fetch and open a
/// child page (chunker.md `ChunkRef` without `len`). `ck` zeroizes on drop; `Debug` redacts it.
#[derive(Clone)]
pub struct PageRef {
    /// `chunk_id` of the sealed page.
    pub id: ChunkId,
    /// The chunk key `CK`.
    pub ck: ChunkKey,
    /// The STREAM nonce prefix `h[0..19]`.
    pub nonce: [u8; NONCE_LEN],
}

impl PartialEq for PageRef {
    fn eq(&self, other: &Self) -> bool {
        self.id == other.id && self.nonce == other.nonce && self.ck.ct_eq(&other.ck)
    }
}
impl Eq for PageRef {}

impl fmt::Debug for PageRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PageRef")
            .field("id", &self.id)
            .field("ck", &self.ck)
            .finish_non_exhaustive()
    }
}

/// `container_len(|P|)` of chunker.md C-8.5.
pub fn container_len(payload_len: u64) -> u64 {
    fsync_chunk::container::container_len(payload_len)
}

fn chunk_error_reason(e: &ChunkError) -> &'static str {
    match e {
        ChunkError::IdMismatch => "chunk id mismatch",
        ChunkError::BadShape => "bad container shape",
        ChunkError::BadHeader => "bad container header",
        ChunkError::Auth { .. } => "page decryption failed",
        ChunkError::NonZeroPadding => "non-zero padding",
        ChunkError::LengthMismatch => "frame length mismatch",
        ChunkError::TooLarge => "page container too large",
        ChunkError::Empty => "empty chunk",
        _ => "chunk open failed",
    }
}

impl PageRef {
    /// From the `ChunkRef` returned by `seal_data_chunk` (`len` dropped, PT-3.7).
    pub fn from_chunk_ref(r: &ChunkRef) -> Self {
        PageRef {
            id: r.id,
            ck: r.key.clone(),
            nonce: r.nonce,
        }
    }

    /// Opens a page container with `fsync_chunk::open_data_chunk_unsized(&id, &ck,
    /// &nonce, container)` (PT-3.9 check 1, PT-13 K1): `chunk_id`, shape, header, every
    /// segment tag, length prefix against the authenticated frame, zero padding. Containers
    /// larger than a maximal page (PT-3.15) are rejected before hashing. A compact
    /// storage envelope is expanded to the original v1 page after authentication. Future envelope
    /// versions yield [`ProllyError::UnsupportedCompactVersion`].
    pub fn open(&self, container: &[u8]) -> Result<Vec<u8>, ProllyError> {
        self.open_in(None, container)
    }

    /// Open under an explicitly authenticated profile, including compact pages.
    pub fn open_in(
        &self,
        scope: Option<Plaintext>,
        container: &[u8],
    ) -> Result<Vec<u8>, ProllyError> {
        if container.len() as u64 > container_len(MAX_PAGE_PLAINTEXT as u64) {
            return Err(ProllyError::Integrity(self.id, "page container too large"));
        }
        let payload = match scope {
            Some(scope) => {
                if !self.ck.ct_eq(&ChunkKey::from_bytes([0; 32])) || self.nonce != [0; NONCE_LEN] {
                    return Err(ProllyError::Integrity(
                        self.id,
                        "invalid plaintext page reference",
                    ));
                }
                scope
                    .unpack(Kind::Page, self.id, container)
                    .map(<[u8]>::to_vec)
            }
            None => {
                fsync_chunk::open_data_chunk_unsized(&self.id, &self.ck, &self.nonce, container)
            }
        }
        .map_err(|e| ProllyError::Integrity(self.id, chunk_error_reason(&e)))?;
        crate::compact::expand(self.id, payload)
    }

    /// Clear pages are authenticated by the reference chain to a signed root.
    /// Reserve the legacy key and nonce fields without assigning any key.
    pub fn plaintext(id: ChunkId) -> Self {
        Self {
            id,
            ck: ChunkKey::from_bytes([0; 32]),
            nonce: [0; NONCE_LEN],
        }
    }
}

/// Seals page plaintext as a spec 5.2 data chunk (PT-3.7). Encryption is deterministic
/// for a given DK and plaintext, so identical pages dedup. Implemented by
/// `fsync_chunk::SpaceChunking` (the cached per-DK chunking of PT-2.2).
pub trait PageSealer {
    /// Returns the page's reference and its container bytes.
    fn seal_page(&self, plaintext: &[u8]) -> Result<(PageRef, Vec<u8>), ProllyError>;
}

impl PageSealer for Plaintext {
    fn seal_page(&self, plaintext: &[u8]) -> Result<(PageRef, Vec<u8>), ProllyError> {
        let page = self
            .pack(Kind::Page, plaintext)
            .map_err(|e| ProllyError::Seal(chunk_error_reason(&e)))?;
        Ok((PageRef::plaintext(page.id), page.container))
    }
}

impl PageSealer for SpaceChunking {
    /// `fsync_chunk::seal_data_chunk(self, plaintext)` (C-9, C-16.4).
    fn seal_page(&self, plaintext: &[u8]) -> Result<(PageRef, Vec<u8>), ProllyError> {
        let (r, sealed) = fsync_chunk::seal_data_chunk(self, plaintext).map_err(|e| {
            ProllyError::Seal(match e {
                ChunkError::Empty => "empty page",
                ChunkError::TooLarge => "page larger than MAX_CHUNK",
                _ => "seal_data_chunk failed",
            })
        })?;
        Ok((PageRef::from_chunk_ref(&r), sealed.container))
    }
}

impl<T: PageSealer + ?Sized> PageSealer for &T {
    fn seal_page(&self, plaintext: &[u8]) -> Result<(PageRef, Vec<u8>), ProllyError> {
        (**self).seal_page(plaintext)
    }
}

impl<T: PageSealer + ?Sized> PageSealer for Arc<T> {
    fn seal_page(&self, plaintext: &[u8]) -> Result<(PageRef, Vec<u8>), ProllyError> {
        (**self).seal_page(plaintext)
    }
}

impl<T: PageSealer + ?Sized> PageSealer for Rc<T> {
    fn seal_page(&self, plaintext: &[u8]) -> Result<(PageRef, Vec<u8>), ProllyError> {
        (**self).seal_page(plaintext)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fsync_crypto::secret::DedupKey;
    use fsync_crypto::{chunk as cchunk, ctx, hash, pad, stream};

    fn sealer() -> Arc<SpaceChunking> {
        SpaceChunking::new(&DedupKey::from_bytes(core::array::from_fn(|i| i as u8)))
    }

    /// chunker.md C-8.5 container lengths.
    #[test]
    fn container_len_examples() {
        assert_eq!(container_len(1), 23);
        assert_eq!(container_len(262_144), 270_418);
        assert_eq!(container_len(4_194_304), 4_326_434);
    }

    /// PT-3.7 / spec 5.2: a sealed page is exactly the 5.2 chunk of its plaintext,
    /// recomputed here from the crypto primitives; deterministic per DK and plaintext.
    #[test]
    fn seal_matches_spec_5_2() {
        let dk = DedupKey::from_bytes(core::array::from_fn(|i| i as u8));
        let data = b"\x83\x01\x00\x80\x80";
        let (r, c) = sealer().seal_page(data).unwrap();
        let h = hash::mac(dk.expose_secret(), ctx::CHUNK_MAC, &[data]);
        assert_eq!(r.nonce, h[..19]);
        assert_eq!(
            r.ck.expose_secret(),
            &*hash::kdf(dk.expose_secret(), ctx::CHUNK_KEY, &[&h])
        );
        let mut frame = 5u32.to_le_bytes().to_vec();
        frame.extend_from_slice(data);
        frame.resize(pad::padme(9) as usize, 0);
        let mut want = cchunk::header().to_vec();
        want.extend(stream::seal(&r.ck.as_aead_key(), &r.nonce, &[1, 1], &frame));
        assert_eq!(c, want);
        assert_eq!(r.id.0, hash::hash(ctx::CHUNK_ID, &[&c]));
        assert_eq!(c.len() as u64, container_len(data.len() as u64));
        let (r2, c2) = sealer().seal_page(data).unwrap();
        assert_eq!(r, r2);
        assert_eq!(c, c2);
        assert_eq!(r.open(&c).unwrap(), data);
    }

    /// PT-3.9 check 1 (chunker.md C-16.3): tampering anywhere is an integrity error.
    #[test]
    fn open_rejects_tampering() {
        let data: Vec<u8> = (0..70_000u32).map(|i| (i % 251) as u8).collect();
        let (r, c) = sealer().seal_page(&data).unwrap();
        assert_eq!(r.open(&c).unwrap(), data);
        for pos in [0usize, 1, 2, 100, 65_000, c.len() - 1] {
            let mut t = c.clone();
            t[pos] ^= 1;
            assert!(matches!(
                r.open(&t),
                Err(ProllyError::Integrity(_, "chunk id mismatch"))
            ));
        }
        assert!(r.open(&c[..c.len() - 1]).is_err());
        let mut ext = c.clone();
        ext.push(0);
        assert!(r.open(&ext).is_err());
        assert!(r.open(&[]).is_err());
    }

    /// PT-3.9 check 1: a container whose chunk ID matches but whose key, nonce or inner
    /// structure is wrong is rejected (AEAD, header, shape, length prefix, padding).
    #[test]
    fn open_checks_beyond_chunk_id() {
        let (r, c) = sealer().seal_page(b"page bytes").unwrap();
        let mut wrong = r.clone();
        wrong.ck = ChunkKey::from_bytes([9; 32]);
        assert!(matches!(
            wrong.open(&c),
            Err(ProllyError::Integrity(_, "page decryption failed"))
        ));
        let mut wrong = r.clone();
        wrong.nonce[0] ^= 1;
        assert!(wrong.open(&c).is_err());

        // Hand-built containers with a correct ID for the given bytes.
        let build = |hdr: [u8; 2], frame: &[u8]| -> (PageRef, Vec<u8>) {
            let mut cont = hdr.to_vec();
            cont.extend(stream::seal(&r.ck.as_aead_key(), &r.nonce, &hdr, frame));
            let id = ChunkId(cchunk::chunk_id(&cont));
            (
                PageRef {
                    id,
                    ck: r.ck.clone(),
                    nonce: r.nonce,
                },
                cont,
            )
        };
        // 9 data bytes: frame 13 -> Padme 14, one padding byte.
        let good_frame = {
            let mut f = 9u32.to_le_bytes().to_vec();
            f.extend_from_slice(b"pagebytes");
            f.resize(pad::padme(13) as usize, 0);
            f
        };
        assert_eq!(good_frame.len(), 14);
        let (gr, gc) = build([1, 1], &good_frame);
        assert_eq!(gr.open(&gc).unwrap(), b"pagebytes");
        let (br, bc) = build([2, 1], &good_frame);
        assert!(matches!(
            br.open(&bc),
            Err(ProllyError::Integrity(_, "bad container header"))
        ));
        let mut f = good_frame.clone();
        *f.last_mut().unwrap() = 1;
        let (br, bc) = build([1, 1], &f);
        assert!(matches!(
            br.open(&bc),
            Err(ProllyError::Integrity(_, "non-zero padding"))
        ));
        for bad_len in [0u32, 2, 11, 100] {
            let mut f = good_frame.clone();
            f[..4].copy_from_slice(&bad_len.to_le_bytes());
            let (br, bc) = build([1, 1], &f);
            assert!(br.open(&bc).is_err(), "len {bad_len}");
        }
        let mut f = good_frame.clone();
        f.push(0);
        let (br, bc) = build([1, 1], &f);
        assert!(matches!(
            br.open(&bc),
            Err(ProllyError::Integrity(_, "bad container shape"))
        ));
    }

    /// PT-3.15 / C-16.3: empty and oversized inputs.
    #[test]
    fn seal_limits() {
        assert!(matches!(sealer().seal_page(&[]), Err(ProllyError::Seal(_))));
        let r = sealer().seal_page(b"x").unwrap().0;
        let huge = vec![0u8; container_len(MAX_PAGE_PLAINTEXT as u64) as usize + 1];
        assert!(matches!(
            r.open(&huge),
            Err(ProllyError::Integrity(_, "page container too large"))
        ));
    }

    /// PT-3.7: `PageRef` is the `ChunkRef` without `len`.
    #[test]
    fn from_chunk_ref() {
        let s = sealer();
        let (cr, sc) = fsync_chunk::seal_data_chunk(&s, b"abc").unwrap();
        let (pr, ct) = s.seal_page(b"abc").unwrap();
        assert_eq!(PageRef::from_chunk_ref(&cr), pr);
        assert_eq!(sc.container, ct);
        // Through Arc / & / Rc.
        assert_eq!(s.clone().seal_page(b"abc").unwrap().0, pr);
        let by_ref: &SpaceChunking = &s;
        assert_eq!(
            <&SpaceChunking as PageSealer>::seal_page(&by_ref, b"abc")
                .unwrap()
                .0,
            pr
        );
        assert_eq!(Rc::new(s.clone()).seal_page(b"abc").unwrap().0, pr);
    }

    /// PT-2.4: the chunk key is not printed.
    #[test]
    fn page_ref_debug_redacts() {
        let r = sealer().seal_page(b"abc").unwrap().0;
        let s = format!("{r:?}");
        assert!(s.contains("redacted"));
    }
}
