//! Read planning: object byte ranges to per-chunk segment requests (chunker.md C-10.3,
//! C-15.2, C-16).

use core::ops::Range;

use fsync_proto::ids::ChunkId;

use crate::consts::{FRAME_LEN_PREFIX, SEGMENT};
use crate::container::segments_for;
use crate::data::ChunkRef;

/// One per-chunk read of a planned range.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReadSpan {
    /// Index of the chunk in the `refs` passed to [`plan_range`].
    pub chunk: usize,
    /// Its `chunk_id`.
    pub id: ChunkId,
    /// First segment to request (C-10.3).
    pub first_segment: u32,
    /// Last segment to request (inclusive).
    pub last_segment: u32,
    /// Bytes to skip in the data that [`crate::open_data_segments`] returns for
    /// `first_segment ..= last_segment`.
    pub skip: u32,
    /// Bytes to take after `skip`.
    pub take: u32,
}

/// Maps the object byte range `range` to per-chunk segment requests (C-10.3). `refs` are
/// the object's chunk refs in order (concatenated across sub-manifests). The range is
/// clipped to the object; an empty result means nothing to read.
pub fn plan_range(refs: &[ChunkRef], range: Range<u64>) -> Vec<ReadSpan> {
    plan_with(refs, range, |len, x, y| {
        let (f, l) = segments_for(len, x as u32, y as u32)?;
        Some((
            f,
            l,
            (u64::from(f) * SEGMENT).saturating_sub(FRAME_LEN_PREFIX),
        ))
    })
}

pub(crate) fn plan_with(
    refs: &[ChunkRef],
    range: Range<u64>,
    segments: impl Fn(u32, u64, u64) -> Option<(u32, u32, u64)>,
) -> Vec<ReadSpan> {
    let mut out = Vec::new();
    if range.start >= range.end {
        return out;
    }
    let mut off = 0u64;
    for (k, r) in refs.iter().enumerate() {
        let len = u64::from(r.len);
        let end = off.saturating_add(len);
        if end <= range.start {
            off = end;
            continue;
        }
        if off >= range.end {
            break;
        }
        let x = range.start.max(off) - off;
        let y = range.end.min(end) - off;
        // x < y <= len <= MAX_CHUNK, so these fit in u32.
        if let Some((f, l, data_start)) = segments(r.len, x, y) {
            out.push(ReadSpan {
                chunk: k,
                id: r.id,
                first_segment: f,
                last_segment: l,
                skip: (x - data_start) as u32,
                take: (y - x) as u32,
            });
        }
        off = end;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunker::tests::keys;
    use crate::container::segment_byte_range;
    use crate::data::{open_data_segments, seal_data_chunk};
    use crate::keys::tests::tv;

    /// chunker.md C-10.3 / spec 10.3: planned segment reads reproduce any object range,
    /// across chunk boundaries, and are clipped to the object.
    #[test]
    fn plan_range_c10_3() {
        let s = keys();
        let data = tv("plan", 500_000);
        let parts = [200_000usize, 70_000, 1, 229_999];
        let mut refs = Vec::new();
        let mut containers = Vec::new();
        let mut o = 0;
        for p in parts {
            let (r, sc) = seal_data_chunk(&s, &data[o..o + p]).unwrap();
            refs.push(r);
            containers.push(sc.container);
            o += p;
        }
        let read = |range: Range<u64>| {
            let mut got = Vec::new();
            for sp in plan_range(&refs, range) {
                let c = &containers[sp.chunk];
                let br = segment_byte_range(
                    c.len() as u64,
                    Some(sp.first_segment),
                    Some(sp.last_segment),
                )
                .unwrap();
                let (_, d) = open_data_segments(
                    &refs[sp.chunk],
                    sp.first_segment,
                    sp.last_segment,
                    &c[br.start as usize..br.end as usize],
                )
                .unwrap();
                assert_eq!(sp.id, refs[sp.chunk].id);
                got.extend_from_slice(&d[sp.skip as usize..(sp.skip + sp.take) as usize]);
            }
            got
        };
        for (a, b) in [
            (0u64, 1u64),
            (0, 500_000),
            (65_531, 65_533),
            (199_999, 270_001),
            (270_000, 270_001),
            (123_456, 400_000),
            (499_999, 500_000),
        ] {
            assert_eq!(read(a..b), data[a as usize..b as usize], "{a}..{b}");
        }
        // Clipped and empty ranges.
        assert_eq!(read(499_000..900_000), data[499_000..]);
        assert!(plan_range(&refs, 600_000..700_000).is_empty());
        assert!(plan_range(&refs, 10..10).is_empty());
        #[allow(clippy::reversed_empty_ranges)]
        let rev = 10..5;
        assert!(plan_range(&refs, rev).is_empty());
        assert!(plan_range(&[], 0..10).is_empty());
        // A range inside one segment requests only that segment.
        let p = plan_range(&refs, 70_000..70_010);
        assert_eq!(p.len(), 1);
        assert_eq!((p[0].first_segment, p[0].last_segment), (1, 1));
        assert_eq!(p[0].skip, 70_000 - 65_532);
        assert_eq!(p[0].take, 10);
    }
}
