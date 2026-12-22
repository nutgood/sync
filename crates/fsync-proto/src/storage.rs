//! Segment-range arithmetic for chunk reads (chunker.md C-10.1, C-10.5; API
//! `POST …/chunks/read`). The single definition used by server and client.

use core::ops::Range;

/// One sealed STREAM segment: 64 KiB plaintext + 16-byte tag.
pub const SEG: u64 = 65_552;
/// Container header (version, suite).
pub const HEADER: u64 = 2;

/// Number of segments the server assumes for a stored object of `container_len` bytes:
/// `ceil((C - HEADER) / SEG)`, 0 when `C <= HEADER` (C-10.1; arithmetic only).
pub fn segment_count(container_len: u64) -> u64 {
    if container_len <= HEADER {
        0
    } else {
        (container_len - HEADER).div_ceil(SEG)
    }
}

/// C-10.1: the byte range of segments `first..=last` of a stored object. A missing `first`
/// defaults to 0 and a missing `last` to `nseg - 1`. `None` (→ `invalid_request`) unless
/// `first <= last < nseg`.
pub fn segment_byte_range(
    container_len: u64,
    first: Option<u32>,
    last: Option<u32>,
) -> Option<Range<u64>> {
    let nseg = segment_count(container_len);
    if nseg == 0 {
        return None;
    }
    let f = u64::from(first.unwrap_or(0));
    let l = match last {
        Some(l) => u64::from(l),
        None => nseg - 1,
    };
    if f > l || l >= nseg {
        return None;
    }
    let start = if f == 0 { 0 } else { HEADER + f * SEG };
    // Saturating: for `container_len` near `u64::MAX` the unclamped end would overflow.
    let end = HEADER
        .saturating_add((l + 1).saturating_mul(SEG))
        .min(container_len);
    Some(start..end)
}

/// C-10.3: the segment bounds `(f, l)` covering data bytes `[x, y)` of a chunk (`y > x`).
/// Computed in `u128` so offsets near `u64::MAX` neither panic nor wrap.
pub fn segments_for(x: u64, y: u64) -> Option<(u64, u64)> {
    if y <= x {
        return None;
    }
    let seg = |v: u64, add: u128| ((u128::from(v) + add) / 65_536) as u64;
    Some((seg(x, 4), seg(y, 3)))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// chunker.md C-17.2 `segment_ranges` for the n = 200000 chunk (container 200770 B,
    /// nseg 4); chunker.md C-10.1.
    #[test]
    fn segment_ranges_c17_2() {
        let c = 200_770;
        assert_eq!(segment_count(c), 4);
        assert_eq!(segment_byte_range(c, Some(0), Some(0)), Some(0..65_554));
        assert_eq!(
            segment_byte_range(c, Some(1), Some(2)),
            Some(65_554..196_658)
        );
        assert_eq!(
            segment_byte_range(c, Some(3), Some(3)),
            Some(196_658..200_770)
        );
        assert_eq!(segment_byte_range(c, Some(0), Some(3)), Some(0..200_770));
        assert_eq!(segment_byte_range(c, None, None), Some(0..200_770));
        assert_eq!(segment_byte_range(c, Some(2), None), Some(131_106..200_770));
        assert_eq!(segment_byte_range(c, Some(2), Some(1)), None);
        assert_eq!(segment_byte_range(c, Some(0), Some(4)), None);
    }

    /// chunker.md C-10.1: tiny objects and the shape-free arithmetic.
    #[test]
    fn edges() {
        assert_eq!(segment_count(0), 0);
        assert_eq!(segment_count(2), 0);
        assert_eq!(segment_count(3), 1);
        assert_eq!(segment_byte_range(2, None, None), None);
        assert_eq!(segment_byte_range(23, None, None), Some(0..23));
        assert_eq!(
            segment_byte_range(2 + SEG, Some(0), Some(0)),
            Some(0..2 + SEG)
        );
        assert_eq!(
            segment_byte_range(3 + SEG, Some(1), None),
            Some(2 + SEG..3 + SEG)
        );
        assert_eq!(
            segment_byte_range(u64::MAX, Some(u32::MAX), Some(u32::MAX)).map(|r| r.start),
            Some(HEADER + u64::from(u32::MAX) * SEG)
        );
        assert_eq!(segments_for(0, 1), Some((0, 0)));
        assert_eq!(segments_for(65_532, 65_533), Some((1, 1)));
        assert_eq!(segments_for(5, 5), None);
        // no overflow at the top of the range
        assert_eq!(
            segments_for(0, u64::MAX),
            Some((0, ((u128::from(u64::MAX) + 3) / 65_536) as u64))
        );
        assert_eq!(
            segments_for(u64::MAX - 1, u64::MAX),
            Some((
                ((u128::from(u64::MAX) + 3) / 65_536) as u64,
                ((u128::from(u64::MAX) + 3) / 65_536) as u64
            ))
        );
        let end = segment_byte_range(u64::MAX, None, None).unwrap().end;
        assert_eq!(end, u64::MAX);
    }

    /// chunker.md C-17.2: when the chunker's vector file exists, check against it too.
    #[test]
    fn segment_ranges_vector_file() {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../testvectors/chunk-format.json"
        );
        let Ok(text) = std::fs::read_to_string(path) else {
            return; // produced by fsync-chunk; checked once it exists
        };
        let v: serde_json::Value = serde_json::from_str(&text).expect("chunk-format.json");
        let Some(sr) = v.get("segment_ranges") else {
            return;
        };
        let cl = sr
            .get("container_len")
            .and_then(|x| x.as_u64())
            .unwrap_or(200_770);
        if let Some(cases) = sr.get("cases").and_then(|c| c.as_array()) {
            for case in cases {
                let f = case.get("first").and_then(|x| x.as_u64()).map(|x| x as u32);
                let l = case.get("last").and_then(|x| x.as_u64()).map(|x| x as u32);
                let got = segment_byte_range(cl, f, l);
                match (case.get("start"), case.get("end")) {
                    (Some(s), Some(e)) => {
                        assert_eq!(
                            got,
                            Some(s.as_u64().unwrap()..e.as_u64().unwrap()),
                            "{case}"
                        )
                    }
                    _ => assert_eq!(got, None, "{case}"),
                }
            }
        }
    }
}
