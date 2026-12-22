//! The streaming parser of `PUT /v1/spaces/{space_id}/chunks` (server.md S-10.6.3 step 2-3,
//! SI-15; spec 5.2, 10.1, 11.2 step 4).
//!
//! The body is a CBOR sequence of `ChunkUpload = [chunk_id: bstr .size 32, locality: bstr
//! .size 32, ciphertext: bstr]`. The parser is a pure state machine over the body bytes:
//! it reads each item's definite-length heads with a minimal head parser, hashes the
//! ciphertext as it arrives (`BLAKE3("fsync chunk id v1" || ciphertext)`), hashes the
//! whole body for the request MAC, and tells the caller which bytes to spool and which
//! items verified. At the first failure it stops parsing and only drains (and hashes) the
//! rest of the body, up to a cap beyond which it aborts.

use std::collections::HashSet;

use bytes::Bytes;
use fsync_crypto::chunk::ChunkIdHasher;
use fsync_crypto::session::BodyHasher;
use fsync_proto::ErrorCode;

use crate::error::ApiError;

/// `max_chunk_bytes` (API discovery limits; spec 15.1, chunker.md K-1).
pub const MAX_CHUNK_BYTES: u64 = 4_326_434;
/// Most items in one upload body (server.md implementation note server-storage-1).
pub const MAX_ITEMS: u64 = 65_536;
/// Largest item framing: `0x83`, two `bstr .size 32` (34 B each), a 9-byte bstr head.
pub const MAX_FRAMING: u64 = 1 + 34 + 34 + 9;
/// Slack after the budget for the item in flight and trailing garbage (S-10.6.3 step 3).
pub const DRAIN_SLACK: u64 = 1 << 20;

/// The body cap: `budget + max_chunk_bytes + 1 MiB` plus the framing of the most items
/// a request may carry.
pub fn body_cap(budget: u64) -> u64 {
    budget
        .saturating_add(MAX_CHUNK_BYTES)
        .saturating_add(DRAIN_SLACK)
        .saturating_add(MAX_FRAMING * MAX_ITEMS)
}

/// What the caller must do with the bytes fed so far, in order.
#[derive(Debug)]
pub enum Step {
    /// Append these ciphertext bytes to the spool (they belong to the current item).
    Spool(Bytes),
    /// The current item verified. `spooled`: its bytes are the last `len` spooled bytes
    /// (`false` for a repeat of a chunk already verified in this request).
    Verified {
        chunk_id: [u8; 32],
        len: u64,
        spooled: bool,
    },
    /// The first failure; nothing after it is staged.
    Failed { chunk_id: [u8; 32], error: ApiError },
}

/// The body exceeded the cap: nothing is staged (S-10.6.3 step 3).
#[derive(Debug)]
pub struct Abort(pub ApiError);

struct Item {
    chunk_id: [u8; 32],
    len: u64,
    remaining: u64,
    hasher: ChunkIdHasher,
    spool: bool,
}

/// The upload body state machine.
pub struct UploadParser {
    budget: u64,
    cap: u64,
    running: u64,
    total: u64,
    items: u64,
    head: Vec<u8>,
    cur: Option<Item>,
    failure: Option<ApiError>,
    seen: HashSet<[u8; 32]>,
    body: BodyHasher,
}

/// Fixed prefix of an item head: array(3), bstr(32) ...
const ARRAY3: u8 = 0x83;
const BSTR32: [u8; 2] = [0x58, 0x20];
/// Offsets inside the head buffer.
const LOCALITY_AT: usize = 35;
const LEN_AT: usize = 69;

impl UploadParser {
    /// A parser for a reservation with `budget` bytes left.
    pub fn new(budget: u64) -> Self {
        UploadParser {
            budget,
            cap: body_cap(budget),
            running: 0,
            total: 0,
            items: 0,
            head: Vec::with_capacity(LEN_AT + 9),
            cur: None,
            failure: None,
            seen: HashSet::new(),
            body: BodyHasher::new(),
        }
    }

    /// Whether a failure stopped parsing.
    pub fn failed(&self) -> bool {
        self.failure.is_some()
    }

    /// Body bytes seen so far.
    pub fn total(&self) -> u64 {
        self.total
    }

    fn fail(&mut self, chunk_id: [u8; 32], error: ApiError, out: &mut Vec<Step>) {
        self.failure = Some(error.clone());
        self.cur = None;
        self.head.clear();
        out.push(Step::Failed { chunk_id, error });
    }

    fn head_chunk_id(&self) -> [u8; 32] {
        let mut id = [0u8; 32];
        if self.head.len() >= 3 + 32 {
            id.copy_from_slice(&self.head[3..35]);
        }
        id
    }

    /// Checks the head bytes received so far; `Ok(Some(len))` once complete.
    fn parse_head(&self) -> Result<Option<u64>, &'static str> {
        let h = &self.head;
        for (i, &b) in h.iter().enumerate().take(LEN_AT) {
            let want = match i {
                0 => Some(ARRAY3),
                1 | LOCALITY_AT => Some(BSTR32[0]),
                2 | 36 => Some(BSTR32[1]),
                _ => None,
            };
            if want.is_some_and(|w| w != b) {
                return Err(match i {
                    0 => "each item must be a definite array of 3",
                    _ => "chunk_id and locality must be 32-byte byte strings",
                });
            }
        }
        let Some(&lb) = h.get(LEN_AT) else {
            return Ok(None);
        };
        if lb >> 5 != 2 {
            return Err("ciphertext must be a byte string");
        }
        let extra = match lb & 0x1f {
            n @ 0..=23 => return Ok(Some(u64::from(n))),
            24 => 1,
            25 => 2,
            26 => 4,
            27 => 8,
            _ => return Err("ciphertext must have a definite length"),
        };
        if h.len() < LEN_AT + 1 + extra {
            return Ok(None);
        }
        let mut v = 0u64;
        for &b in &h[LEN_AT + 1..LEN_AT + 1 + extra] {
            v = (v << 8) | u64::from(b);
        }
        let min = match extra {
            1 => 24,
            2 => 1 << 8,
            4 => 1 << 16,
            _ => 1 << 32,
        };
        if v < min {
            return Err("non-canonical byte string length");
        }
        Ok(Some(v))
    }

    /// Feeds the next body bytes.
    pub fn feed(&mut self, data: Bytes) -> Result<Vec<Step>, Abort> {
        let mut out = Vec::new();
        self.body.update(&data);
        self.total = self.total.saturating_add(data.len() as u64);
        if self.total > self.cap {
            let e = self.failure.clone().unwrap_or_else(|| {
                ApiError::invalid("upload body larger than the reservation allows")
            });
            return Err(Abort(e));
        }
        let mut i = 0usize;
        while i < data.len() && self.failure.is_none() {
            if let Some(item) = self.cur.as_mut() {
                let take = usize::try_from(item.remaining)
                    .unwrap_or(usize::MAX)
                    .min(data.len() - i);
                let part = data.slice(i..i + take);
                item.hasher.update(&part);
                item.remaining -= take as u64;
                if item.spool && take > 0 {
                    out.push(Step::Spool(part));
                }
                i += take;
                if item.remaining == 0 {
                    self.end_item(&mut out);
                }
                continue;
            }
            // Reading an item head, one byte at a time until its length is known.
            self.head.push(data[i]);
            i += 1;
            match self.parse_head() {
                Ok(None) => {}
                Ok(Some(len)) => self.start_item(len, &mut out),
                Err(msg) => {
                    let id = self.head_chunk_id();
                    self.fail(id, ApiError::invalid(msg), &mut out);
                }
            }
        }
        Ok(out)
    }

    fn start_item(&mut self, len: u64, out: &mut Vec<Step>) {
        let chunk_id = self.head_chunk_id();
        self.head.clear();
        if self.items >= MAX_ITEMS {
            return self.fail(
                chunk_id,
                ApiError::invalid(format!("at most {MAX_ITEMS} chunks per upload")),
                out,
            );
        }
        if len > MAX_CHUNK_BYTES {
            return self.fail(
                chunk_id,
                ApiError::invalid(format!(
                    "chunk larger than max_chunk_bytes ({MAX_CHUNK_BYTES})"
                )),
                out,
            );
        }
        if self.running.saturating_add(len) > self.budget {
            // Spec 11.2 step 4: "MUST reject any upload whose length exceeds its
            // reservation".
            return self.fail(chunk_id, ApiError::new(ErrorCode::ReservationExceeded), out);
        }
        self.items += 1;
        self.running += len;
        let spool = !self.seen.contains(&chunk_id);
        self.cur = Some(Item {
            chunk_id,
            len,
            remaining: len,
            hasher: ChunkIdHasher::new(),
            spool,
        });
        if len == 0 {
            self.end_item(out);
        }
    }

    fn end_item(&mut self, out: &mut Vec<Step>) {
        let Some(item) = self.cur.take() else {
            return;
        };
        // Spec 5.2 / 10.1: "MUST recompute each chunk_id from the received bytes and
        // reject a mismatch with bad_chunk_id".
        if item.hasher.finalize() != item.chunk_id {
            return self.fail(item.chunk_id, ApiError::new(ErrorCode::BadChunkId), out);
        }
        self.seen.insert(item.chunk_id);
        out.push(Step::Verified {
            chunk_id: item.chunk_id,
            len: item.len,
            spooled: item.spool,
        });
    }

    /// End of body: a truncated item is a failure. Returns the final steps and the body
    /// hash for the request MAC.
    pub fn finish(mut self) -> (Vec<Step>, [u8; 32]) {
        let mut out = Vec::new();
        if self.failure.is_none() && (self.cur.is_some() || !self.head.is_empty()) {
            let id = match &self.cur {
                Some(c) => c.chunk_id,
                None => self.head_chunk_id(),
            };
            self.fail(id, ApiError::invalid("truncated upload item"), &mut out);
        }
        (out, self.body.finalize())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fsync_crypto::chunk::chunk_id;
    use fsync_crypto::session::body_hash;

    fn item(ct: &[u8]) -> Vec<u8> {
        item_with_id(&chunk_id(ct), ct)
    }

    fn item_with_id(id: &[u8; 32], ct: &[u8]) -> Vec<u8> {
        use fsync_proto::api::ChunkUpload;
        use fsync_proto::codec::{Bytes as CBytes, Encode};
        use fsync_proto::ids::{ChunkId, Hash32};
        ChunkUpload {
            chunk_id: ChunkId(*id),
            locality: Hash32([7; 32]),
            ciphertext: CBytes(ct.to_vec()),
        }
        .to_cbor()
    }

    /// Feeds `body` in pieces of `step` bytes.
    fn run(budget: u64, body: &[u8], step: usize) -> (Vec<Step>, [u8; 32], Option<Abort>) {
        let mut p = UploadParser::new(budget);
        let mut steps = Vec::new();
        for piece in body.chunks(step.max(1)) {
            match p.feed(Bytes::copy_from_slice(piece)) {
                Ok(s) => steps.extend(s),
                Err(a) => return (steps, [0; 32], Some(a)),
            }
        }
        let (s, h) = p.finish();
        steps.extend(s);
        (steps, h, None)
    }

    fn verified(steps: &[Step]) -> Vec<[u8; 32]> {
        steps
            .iter()
            .filter_map(|s| match s {
                Step::Verified { chunk_id, .. } => Some(*chunk_id),
                _ => None,
            })
            .collect()
    }

    fn failure(steps: &[Step]) -> Option<(String, [u8; 32])> {
        steps.iter().find_map(|s| match s {
            Step::Failed { chunk_id, error } => {
                Some((error.code().as_str().to_string(), *chunk_id))
            }
            _ => None,
        })
    }

    fn spooled(steps: &[Step]) -> Vec<u8> {
        steps
            .iter()
            .filter_map(|s| match s {
                Step::Spool(b) => Some(b.to_vec()),
                _ => None,
            })
            .flatten()
            .collect()
    }

    /// S-10.6.3 step 2: items parse whatever the framing of the body pieces, the
    /// ciphertext is spooled, and the body hash equals BLAKE3 of the whole body.
    #[test]
    fn parses_any_split() {
        let a = vec![1u8; 300];
        let b = vec![2u8; 70_000];
        let mut body = item(&a);
        body.extend(item(&b));
        body.extend(item(&[]));
        for step in [1, 7, 69, 70, 4096, body.len()] {
            let (steps, h, abort) = run(1 << 20, &body, step);
            assert!(abort.is_none());
            assert_eq!(
                verified(&steps),
                vec![chunk_id(&a), chunk_id(&b), chunk_id(&[])]
            );
            assert!(failure(&steps).is_none());
            let mut both = a.clone();
            both.extend(&b);
            assert_eq!(spooled(&steps), both);
            assert_eq!(h, body_hash(&body));
        }
    }

    /// spec 5.2 / 10.1: a chunk whose bytes do not hash to its ID is `bad_chunk_id`;
    /// the stream stops there and the rest is only drained.
    #[test]
    fn bad_chunk_id_stops_the_stream() {
        let good = item(&[5u8; 100]);
        let bad = item_with_id(&[9u8; 32], &[6u8; 100]);
        let after = item(&[7u8; 100]);
        let body = [good.clone(), bad, after].concat();
        let (steps, h, abort) = run(1 << 20, &body, 33);
        assert!(abort.is_none());
        assert_eq!(verified(&steps).len(), 1);
        assert_eq!(failure(&steps), Some(("bad_chunk_id".into(), [9u8; 32])));
        assert_eq!(h, body_hash(&body), "the drained body is still hashed");
    }

    /// spec 11.2 step 4: an item that does not fit the reservation budget is
    /// `reservation_exceeded`; earlier items stay verified.
    #[test]
    fn reservation_budget() {
        let a = [1u8; 600];
        let b = [2u8; 500];
        let body = [item(&a), item(&b)].concat();
        let (steps, _, _) = run(1000, &body, 64);
        assert_eq!(verified(&steps), vec![chunk_id(&a)]);
        assert_eq!(failure(&steps).unwrap().0, "reservation_exceeded");
        // Exactly the budget is fine.
        let (steps, _, _) = run(1100, &body, 64);
        assert_eq!(verified(&steps).len(), 2);
    }

    /// API: a chunk over max_chunk_bytes is `invalid_request` (from its head, before any
    /// of its bytes).
    #[test]
    fn oversized_chunk() {
        let mut head = vec![ARRAY3, 0x58, 0x20];
        head.extend([3u8; 32]);
        head.extend([0x58, 0x20]);
        head.extend([0u8; 32]);
        head.extend([0x5a]);
        head.extend((MAX_CHUNK_BYTES as u32 + 1).to_be_bytes());
        let (steps, _, _) = run(u64::MAX / 4, &head, 5);
        assert_eq!(failure(&steps), Some(("invalid_request".into(), [3u8; 32])));
    }

    /// Adversarial framing: wrong shapes, indefinite lengths, non-canonical heads,
    /// truncation and trailing garbage are `invalid_request`.
    #[test]
    fn malformed_items() {
        let good = item(&[1u8; 40]);
        let mut cases: Vec<(&str, Vec<u8>)> = Vec::new();
        // Array of 2.
        let mut b = good.clone();
        b[0] = 0x82;
        cases.push(("array2", b));
        // Indefinite array.
        let mut b = good.clone();
        b[0] = 0x9f;
        cases.push(("indefinite array", b));
        // chunk_id of 31 bytes.
        let mut b = good.clone();
        b[2] = 0x1f;
        cases.push(("short id", b));
        // Text string locality.
        let mut b = good.clone();
        b[35] = 0x78;
        cases.push(("text locality", b));
        // Indefinite ciphertext.
        let mut b = good[..LEN_AT].to_vec();
        b.push(0x5f);
        b.extend([0x41, 1, 0xff]);
        cases.push(("indefinite bstr", b));
        // Non-canonical length: 40 encoded with a 2-byte head.
        let mut b = good[..LEN_AT].to_vec();
        b.extend([0x59, 0x00, 40]);
        b.extend([1u8; 40]);
        cases.push(("non-canonical", b));
        // Truncated ciphertext / truncated head.
        cases.push(("truncated body", good[..good.len() - 1].to_vec()));
        cases.push(("truncated head", good[..20].to_vec()));
        // Trailing byte after a good item.
        let mut b = good.clone();
        b.push(0x00);
        cases.push(("trailing", b));
        // Integer instead of a ciphertext.
        let mut b = good[..LEN_AT].to_vec();
        b.push(0x01);
        cases.push(("int ciphertext", b));
        for (name, body) in cases {
            for step in [1, 3, body.len().max(1)] {
                let (steps, _, abort) = run(1 << 20, &body, step);
                assert!(abort.is_none(), "{name}");
                assert_eq!(
                    failure(&steps).map(|f| f.0),
                    Some("invalid_request".to_string()),
                    "{name} step {step}"
                );
            }
        }
    }

    /// S-10.6.3 step 3: after a failure the body is drained up to the cap; beyond it the
    /// upload aborts with the failure's code.
    #[test]
    fn drain_cap_aborts() {
        let budget = 1000;
        let mut p = UploadParser::new(budget);
        let bad = item_with_id(&[1u8; 32], &[0u8; 10]);
        let steps = p.feed(Bytes::from(bad)).ok().unwrap();
        assert_eq!(failure(&steps).unwrap().0, "bad_chunk_id");
        let junk = Bytes::from(vec![0u8; 1 << 20]);
        let mut aborted = None;
        for _ in 0..16 {
            if let Err(a) = p.feed(junk.clone()) {
                aborted = Some(a);
                break;
            }
        }
        let a = aborted.expect("abort past the cap");
        assert_eq!(a.0.code().as_str(), "bad_chunk_id");
        assert!(body_cap(budget) < 16 << 20);
    }

    /// A chunk repeated in one request is verified again but spooled once.
    #[test]
    fn repeats_are_not_spooled_twice() {
        let a = [4u8; 50];
        let body = [item(&a), item(&a)].concat();
        let (steps, _, _) = run(1000, &body, 10);
        let flags: Vec<bool> = steps
            .iter()
            .filter_map(|s| match s {
                Step::Verified { spooled, .. } => Some(*spooled),
                _ => None,
            })
            .collect();
        assert_eq!(flags, vec![true, false]);
        assert_eq!(spooled(&steps).len(), 50);
    }

    /// The per-request item limit stops the stream with `invalid_request`.
    #[test]
    fn item_limit() {
        let mut p = UploadParser::new(u64::MAX / 4);
        p.items = MAX_ITEMS;
        let steps = p.feed(Bytes::from(item(&[1, 2, 3]))).ok().unwrap();
        assert_eq!(failure(&steps).unwrap().0, "invalid_request");
    }
}
