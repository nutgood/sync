//! The regular read API returns whole physical segments. A segment digest
//! table inside the authenticated manifest lets the reader verify exactly
//! those bytes. Partial reads never require trusting the storage operator.

use std::collections::HashMap;
use std::ops::Range;

use fsync_proto::storage::{HEADER, SEG, segment_byte_range};

use super::{Kind, PREFIX, Plaintext};
use crate::consts::MAX_MANIFEST_BODY;
use crate::container::container_len;
use crate::{ChunkError, ChunkId, ChunkRef, ManifestError, ReadSpan, SealedChunk, chunk_id};

// Even with every chunk at the maximum size this fits the 4 MiB manifest
// ceiling. A continuation has the same bound. The root may still reference
// up to MAX_REFS continuations.
pub(crate) const REFS: usize = 1_800;
const OFFSET: u64 = PREFIX as u64 - HEADER;

fn count(len: u32) -> usize {
    (OFFSET + u64::from(len)).div_ceil(SEG) as usize
}

fn physical(len: u32, i: u32) -> Result<Range<usize>, ChunkError> {
    let r = segment_byte_range(container_len(u64::from(len)), Some(i), Some(i))
        .ok_or(ChunkError::BadRange)?;
    Ok(r.start as usize..r.end as usize)
}

/// Verifiers for all clear chunks referenced by an authenticated manifest.
/// The digest at each position covers the original bytes of that physical
/// segment, including any header and padding returned in the same response.
#[derive(Default)]
pub struct SegmentIndex {
    entries: HashMap<ChunkId, Vec<ChunkId>>,
}

impl SegmentIndex {
    pub(crate) fn add(&mut self, r: &ChunkRef, object: &SealedChunk) -> Result<(), ChunkError> {
        if let std::collections::hash_map::Entry::Vacant(entry) = self.entries.entry(r.id) {
            let mut digests = Vec::with_capacity(count(r.len));
            for i in 0..count(r.len) {
                let range = physical(r.len, i as u32)?;
                digests.push(chunk_id(
                    object.container.get(range).ok_or(ChunkError::BadRange)?,
                ));
            }
            entry.insert(digests);
        }
        Ok(())
    }

    // Keep the first pending ref after emitting a full continuation. Its ID
    // may also occur in the continuation just emitted.
    pub(crate) fn retain(&mut self, pending: &[ChunkRef]) {
        self.entries
            .retain(|id, _| pending.iter().any(|r| r.id == *id));
    }

    pub(super) fn encode(
        &self,
        body: Vec<u8>,
        refs: &[ChunkRef],
    ) -> Result<Vec<u8>, ManifestError> {
        if refs.len() > REFS || body.len() as u64 > MAX_MANIFEST_BODY {
            return Err(ManifestError::Limits);
        }
        let mut out = Vec::with_capacity(
            4 + body.len() + 32 * refs.iter().map(|r| count(r.len)).sum::<usize>(),
        );
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&body);
        for r in refs {
            let values = self.entries.get(&r.id).ok_or(ManifestError::Format)?;
            if values.len() != count(r.len) {
                return Err(ManifestError::Format);
            }
            for value in values {
                out.extend_from_slice(&value.0);
            }
        }
        Ok(out)
    }

    pub(super) fn split(bytes: &[u8]) -> Result<(&[u8], &[u8]), ManifestError> {
        let (len, rest) = bytes
            .split_first_chunk::<4>()
            .ok_or(ManifestError::Format)?;
        rest.split_at_checked(u32::from_le_bytes(*len) as usize)
            .ok_or(ManifestError::Format)
    }

    pub(super) fn append(
        &mut self,
        refs: &[ChunkRef],
        mut bytes: &[u8],
    ) -> Result<(), ManifestError> {
        if refs.len() > REFS || bytes.len() != 32 * refs.iter().map(|r| count(r.len)).sum::<usize>()
        {
            return Err(ManifestError::Format);
        }
        for r in refs {
            let (list, rest) = bytes.split_at(32 * count(r.len));
            bytes = rest;
            let values = list.as_chunks::<32>().0.iter().copied().map(ChunkId);
            match self.entries.entry(r.id) {
                std::collections::hash_map::Entry::Vacant(e) => {
                    e.insert(values.collect());
                }
                std::collections::hash_map::Entry::Occupied(e) => {
                    if values.ne(e.get().iter().copied()) {
                        return Err(ManifestError::Format);
                    }
                }
            }
        }
        Ok(())
    }

    /// Authenticate a bounded set of segments, then discard any header
    /// or final padding. The return value begins at the first data byte of
    /// the requested segments. Apply the span's skip and take after this.
    pub fn read<'a>(
        &self,
        scope: Plaintext,
        r: &ChunkRef,
        span: &ReadSpan,
        bytes: &'a [u8],
    ) -> Result<&'a [u8], ChunkError> {
        let first = span.first_segment;
        let last = span.last_segment;
        if r.len == 0
            || u64::from(r.len) > crate::consts::MAX_CHUNK
            || first > last
            || last as usize >= count(r.len)
            || r.id != span.id
        {
            return Err(ChunkError::BadRange);
        }
        let digests = self.entries.get(&r.id).ok_or(ChunkError::BadRange)?;
        let begin = physical(r.len, first)?.start;
        let end = physical(r.len, last)?.end;
        if bytes.len() != end - begin {
            return Err(ChunkError::LengthMismatch);
        }
        for i in first..=last {
            let range = physical(r.len, i)?;
            if digests.get(i as usize)
                != Some(&chunk_id(&bytes[range.start - begin..range.end - begin]))
            {
                return Err(ChunkError::IdMismatch);
            }
        }
        if first == 0
            && (bytes[..2] != [2, Kind::Data as u8]
                || bytes[2..6] != r.len.to_le_bytes()
                || bytes[6..PREFIX] != scope.0.0)
        {
            return Err(ChunkError::BadHeader);
        }
        let start = PREFIX.saturating_sub(begin);
        let stop = (PREFIX + r.len as usize).min(end) - begin;
        if bytes[stop..].iter().any(|b| *b != 0) {
            return Err(ChunkError::NonZeroPadding);
        }
        Ok(&bytes[start..stop])
    }
}

/// First payload byte represented by a physical plaintext segment.
pub fn data_start(segment: u32) -> u64 {
    (u64::from(segment) * SEG).saturating_sub(OFFSET)
}

/// Plan the same logical range as C-10, using the contiguous payload of
/// the clear container in place of per-segment AEAD tags.
pub fn plan_range(refs: &[ChunkRef], range: Range<u64>) -> Vec<ReadSpan> {
    crate::read::plan_with(refs, range, |_, x, y| {
        let f = ((x + OFFSET) / SEG) as u32;
        let l = ((y + OFFSET - 1) / SEG) as u32;
        Some((f, l, data_start(f)))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consts::{MAX_CHUNK, MAX_MANIFEST_BYTES};
    use crate::{Content, Manifest, ManifestId, SubManifest};
    use fsync_proto::ids::SpaceId;

    #[test]
    fn ranges_verify_across_every_boundary_before_returning_data() {
        let scope = Plaintext(SpaceId([9; 16]));
        let input: Vec<_> = (0..MAX_CHUNK)
            .map(|i| (i.wrapping_mul(37) % 253) as u8)
            .collect();
        for n in [
            4096,
            65_531,
            65_532,
            65_533,
            131_087,
            1_111_111,
            input.len(),
        ] {
            let (r, c) = scope.data(&input[..n]).unwrap();
            let mut writing = SegmentIndex::default();
            writing.add(&r, &c).unwrap();
            let m = Manifest {
                size: n as u64,
                content: Content::Chunks(vec![r.clone()]),
                media_type: None,
            };
            let root = scope.manifest(&m, &writing, &[0x73; 32]).unwrap();
            let mut index = SegmentIndex::default();
            let opened = scope
                .read_manifest_indexed(ManifestId(root.id.0), &root.container, &mut index)
                .unwrap();
            assert_eq!(opened, m);
            for i in 0..=count(r.len) {
                let boundary = data_start(i as u32).min(n as u64);
                for x in [
                    boundary.saturating_sub(1),
                    boundary,
                    (boundary + 1).min(n as u64 - 1),
                ] {
                    for y in [(x + 1).min(n as u64), (x + 300).min(n as u64)] {
                        if x == y {
                            continue;
                        }
                        let spans = plan_range(std::slice::from_ref(&r), x..y);
                        let [span] = spans.as_slice() else {
                            panic!("one range")
                        };
                        assert!(span.last_segment - span.first_segment <= 1);
                        let range = segment_byte_range(
                            c.container.len() as u64,
                            Some(span.first_segment),
                            Some(span.last_segment),
                        )
                        .unwrap();
                        let mut served =
                            c.container[range.start as usize..range.end as usize].to_vec();
                        let data = index.read(scope, &r, span, &served).unwrap();
                        let start = span.skip as usize;
                        assert_eq!(
                            &data[start..start + span.take as usize],
                            &input[x as usize..y as usize]
                        );
                        assert!(index.read(scope, &r, span, &served[1..]).is_err());
                        served[0] ^= 1;
                        assert_eq!(
                            index.read(scope, &r, span, &served),
                            Err(ChunkError::IdMismatch)
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn worst_case_continuation_fits_and_a_conflicting_duplicate_is_rejected() {
        let scope = Plaintext(SpaceId([3; 16]));
        let (r, c) = scope.data(&vec![0x42; MAX_CHUNK as usize]).unwrap();
        let mut index = SegmentIndex::default();
        index.add(&r, &c).unwrap();
        let mut sm = SubManifest {
            refs: vec![r.clone(); REFS],
        };
        let (sr, packed) = scope.sub(&sm, &index).unwrap();
        assert!(packed.container.len() as u64 <= MAX_MANIFEST_BYTES);
        assert_eq!(scope.read_sub(&sr, &packed.container).unwrap(), sm);
        sm.refs.push(r.clone());
        assert!(scope.sub(&sm, &index).is_err());
        let mut list = index.encode(vec![], std::slice::from_ref(&r)).unwrap();
        list[4] ^= 1;
        let mut bad = list[4..].to_vec();
        bad.extend_from_slice(&list[4..]);
        bad[0] ^= 1;
        for n in [bad.len(), bad.len() - 1] {
            assert!(
                SegmentIndex::default()
                    .append(&sm.refs[..2], &bad[..n])
                    .is_err()
            );
        }
    }
}
