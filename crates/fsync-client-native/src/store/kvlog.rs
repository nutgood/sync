//! The `kv.log` file format of [`FileStore`](super::FileStore) (client.md C-19.3).
//!
//! ```text
//! file    = magic records*
//! magic   = "FSKVLOG1"
//! record  = u32le(len(payload)) || payload || check
//! check   = first 16 bytes of H(LOCAL_RECORD; payload)
//! payload = deterministic CBOR [* [table: uint, key: bstr, value: bstr / null]]
//! ```
//!
//! One record per commit; a `null` value is a delete. Payloads are decoded with the strict
//! FS-CBOR decoder of `fsync-proto`, so a payload that is not canonical is rejected.

use fsync_crypto::{ctx, hash};
use fsync_proto::codec::{DecodeError, Decoder, Encoder};

/// File magic (C-19.3).
pub const MAGIC: &[u8; 8] = b"FSKVLOG1";
/// Length of the `check` trailer.
pub const CHECK_LEN: usize = 16;
/// Length of the `u32le` length prefix.
pub const LEN_PREFIX: usize = 4;
/// Largest payload a record can carry (`u32` length prefix).
pub const MAX_PAYLOAD: usize = u32::MAX as usize;

/// One change of a record: `(table, key, value)`, `None` = delete.
pub type Entry = (u8, Vec<u8>, Option<Vec<u8>>);

/// `check = H(LOCAL_RECORD; payload)[0..16]` (C-19.3, context string of C-0.2).
pub fn record_check(payload: &[u8]) -> [u8; CHECK_LEN] {
    let h = hash::hash(ctx::LOCAL_RECORD, &[payload]);
    let mut out = [0u8; CHECK_LEN];
    out.copy_from_slice(&h[..CHECK_LEN]);
    out
}

/// Deterministic CBOR payload of one record. Entries are written in the given order.
pub fn encode_payload<'a, I>(entries: I) -> Vec<u8>
where
    I: IntoIterator<Item = (u8, &'a [u8], Option<&'a [u8]>)>,
    I::IntoIter: ExactSizeIterator,
{
    let it = entries.into_iter();
    let mut e = Encoder::new();
    e.array(it.len());
    for (table, key, value) in it {
        e.array(3);
        e.u64(u64::from(table));
        e.bytes(key);
        match value {
            Some(v) => e.bytes(v),
            None => e.null(),
        }
    }
    e.into_vec()
}

/// Decodes a payload (strict FS-CBOR: non-canonical input is an error).
pub fn decode_payload(payload: &[u8]) -> Result<Vec<Entry>, DecodeError> {
    let mut d = Decoder::new(payload);
    let n = d.array()?;
    // Each entry needs at least 4 bytes; refuse absurd counts before allocating.
    let mut out = Vec::with_capacity(n.min(payload.len() / 4));
    for _ in 0..n {
        d.array_of(3)?;
        let table = d.u8()?;
        let key = d.bytes()?.to_vec();
        let value = if d.peek_null()? {
            d.null()?;
            None
        } else {
            Some(d.bytes()?.to_vec())
        };
        out.push((table, key, value));
    }
    d.finish()?;
    Ok(out)
}

/// `u32le(len) || payload || check`. `None` when the payload exceeds [`MAX_PAYLOAD`].
pub fn frame_record(payload: &[u8]) -> Option<Vec<u8>> {
    let len = u32::try_from(payload.len()).ok()?;
    let mut out = Vec::with_capacity(LEN_PREFIX + payload.len() + CHECK_LEN);
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(payload);
    out.extend_from_slice(&record_check(payload));
    Some(out)
}

/// What the replay found at one offset of the file.
#[derive(Debug, PartialEq, Eq)]
pub enum Step<'a> {
    /// A record whose check verifies; `next` is the offset after it.
    Record {
        /// The payload bytes.
        payload: &'a [u8],
        /// Offset of the next record.
        next: usize,
    },
    /// The file ends here.
    End,
    /// A record that runs past the end of the file, or whose check fails and which is the
    /// last thing in the file: a torn final write. The file is truncated here.
    TornTail,
    /// A record whose check fails although more bytes follow it: corruption in the middle
    /// of the file (client.md "Implementation note client-native-1").
    Corrupt,
}

/// Reads the record at `off` of `file` (which starts with the magic).
pub fn step(file: &[u8], off: usize) -> Step<'_> {
    if off >= file.len() {
        return Step::End;
    }
    let rest = &file[off..];
    if rest.len() < LEN_PREFIX {
        return Step::TornTail;
    }
    let mut lb = [0u8; LEN_PREFIX];
    lb.copy_from_slice(&rest[..LEN_PREFIX]);
    // Compared in u64: on 32-bit targets `LEN_PREFIX + len + CHECK_LEN` could wrap for a
    // length prefix near `u32::MAX` (a corrupt or hostile file).
    let len64 = u64::from(u32::from_le_bytes(lb));
    let total64 = len64 + (LEN_PREFIX + CHECK_LEN) as u64;
    if (rest.len() as u64) < total64 {
        return Step::TornTail;
    }
    // `total64 <= rest.len()`, so both fit in usize.
    let (Ok(len), Ok(total)) = (usize::try_from(len64), usize::try_from(total64)) else {
        return Step::TornTail;
    };
    let payload = &rest[LEN_PREFIX..LEN_PREFIX + len];
    let check = &rest[LEN_PREFIX + len..total];
    if check == record_check(payload) {
        Step::Record {
            payload,
            next: off + total,
        }
    } else if rest.len() == total {
        Step::TornTail
    } else {
        Step::Corrupt
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// client.md C-19.3: payload is `[* [table, key, value / null]]` in deterministic CBOR.
    #[test]
    fn payload_bytes() {
        let p = encode_payload([(1u8, &b"k"[..], Some(&b"v"[..])), (2, &b""[..], None)]);
        assert_eq!(hex::encode(&p), "828301416b4176830240f6");
        assert_eq!(
            decode_payload(&p).unwrap(),
            vec![(1, b"k".to_vec(), Some(b"v".to_vec())), (2, vec![], None)]
        );
    }

    /// client.md C-19.3 adversarial: non-canonical, truncated, trailing and mistyped payloads
    /// are rejected by the strict decoder.
    #[test]
    fn payload_rejects_malformed() {
        let good = encode_payload([(1u8, &b"k"[..], Some(&b"v"[..]))]);
        // Truncated.
        assert!(decode_payload(&good[..good.len() - 1]).is_err());
        // Trailing byte.
        let mut t = good.clone();
        t.push(0);
        assert_eq!(decode_payload(&t), Err(DecodeError::TrailingBytes));
        // Non-shortest table head (0x18 0x01 instead of 0x01).
        let nc = [0x81, 0x83, 0x18, 0x01, 0x41, 0x6b, 0x41, 0x76];
        assert_eq!(decode_payload(&nc), Err(DecodeError::NonCanonicalHead));
        // Indefinite-length array.
        assert!(decode_payload(&[0x9f, 0xff]).is_err());
        // Table beyond u8.
        let big = [0x81, 0x83, 0x19, 0x01, 0x00, 0x41, 0x6b, 0xf6];
        assert!(decode_payload(&big).is_err());
        // Text key instead of bstr.
        let txt = [0x81, 0x83, 0x01, 0x61, 0x6b, 0xf6];
        assert!(decode_payload(&txt).is_err());
        // Inner array of length 2.
        let short = [0x81, 0x82, 0x01, 0x41, 0x6b];
        assert!(decode_payload(&short).is_err());
        // Huge claimed count with no data.
        assert!(decode_payload(&[0x9b, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff]).is_err());
    }

    /// client.md C-19.3: `record = u32le(len) || payload || check`.
    #[test]
    fn record_framing_and_steps() {
        let p = encode_payload([(1u8, &b"a"[..], Some(&b"b"[..]))]);
        let r = frame_record(&p).unwrap();
        assert_eq!(&r[..4], &(p.len() as u32).to_le_bytes());
        assert_eq!(&r[4..4 + p.len()], &p[..]);
        assert_eq!(&r[4 + p.len()..], &record_check(&p));

        let mut file = MAGIC.to_vec();
        file.extend_from_slice(&r);
        file.extend_from_slice(&r);
        let s = step(&file, 8);
        assert_eq!(
            s,
            Step::Record {
                payload: &p,
                next: 8 + r.len()
            }
        );
        assert_eq!(step(&file, 8 + 2 * r.len()), Step::End);
        // Torn: any strict prefix of the final record.
        for cut in 1..r.len() {
            assert_eq!(
                step(&file[..8 + r.len() + cut], 8 + r.len()),
                Step::TornTail
            );
        }
        // Tampered final record: torn tail. Tampered middle record: corrupt.
        let mut f2 = file.clone();
        let last = f2.len() - 1;
        f2[last] ^= 1;
        assert_eq!(step(&f2, 8 + r.len()), Step::TornTail);
        let mut f3 = file.clone();
        f3[8 + 5] ^= 1;
        assert_eq!(step(&f3, 8), Step::Corrupt);
    }

    /// Adversarial: a length prefix near `u32::MAX` never overflows or panics; it is a
    /// record running past the end of the file.
    #[test]
    fn huge_length_prefix_is_torn() {
        for len in [u32::MAX, u32::MAX - 4, u32::MAX - 19, 0xFFFF_FFF0] {
            let mut file = MAGIC.to_vec();
            file.extend_from_slice(&len.to_le_bytes());
            file.extend_from_slice(&[0u8; 64]);
            assert_eq!(step(&file, 8), Step::TornTail, "{len:#x}");
        }
    }
}
