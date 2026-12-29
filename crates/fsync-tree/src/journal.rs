//! A third, opt-in map for application streams (Draft 0.3 §13.4).
//!
//! Verified keys are ordered by (private stream index, log position). Values stay opaque to the
//! tree, except for the canonical record framing. An entry may span several meta
//! ops, all in the same signed batch. The client checks the complete batch and
//! signer before dispatch. A checkpoint therefore covers application data even
//! after the original log has been removed.

use core::ops::Bound;
use std::collections::BTreeMap;

use fsync_prolly::PageStore;
use fsync_proto::codec::{DecodeError, Decoder, Encode, Encoder};
use fsync_proto::ids::{AccountId, DeviceId};
use fsync_proto::op::{OpEnvelope, OpPlain};

use crate::{MetaOp, NodeId, OpPos, ROOT, TreeError, TreeState, keys};

/// Root metadata field reserved for the application event envelope.
pub const FIELD: &str = "fsync.stream.v1";
/// Bytes of application data per op (leaves room for headers under 16 KiB).
pub const PART_BYTES: usize = 15 * 1024;
/// Upper bound even on instances allowing unusually large batches.
pub const MAX_PARTS: usize = 64;
/// Only sealed entries may enter a checkpoint. A separate prefix for
/// provisional plaintext catches older drafts with a plaintext journal.
pub(crate) const PROVISIONAL: [u8; 2] = [3, 1];
pub(crate) const PREFIX: [u8; 2] = [3, 2];

/// An application stream. Names are exact, case-sensitive UTF-8.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Stream {
    name: String,
    version: u32,
}

impl Stream {
    /// Reserved, versioned last-value stream for recomputable file data.
    pub fn derivative(node: NodeId, slot: u32) -> Option<Self> {
        if slot > 1 {
            return None;
        }
        Self::new(&format!("fsync.derived.{}.{slot}", node.to_hex()), 1)
    }

    /// The source of a derived stream, before sealing.
    pub fn source(&self) -> Option<(NodeId, u32)> {
        let (name, slot) = self.name.strip_prefix("fsync.derived.")?.split_once('.')?;
        let node = NodeId::from_hex(name)?;
        let slot = match slot {
            "0" => 0,
            "1" => 1,
            _ => return None,
        };
        (Self::derivative(node, slot).as_ref() == Some(self)).then_some((node, slot))
    }

    /// The encrypted index groups all sharing periods of a derivative
    /// under its file, so one discard can remove them without old keys.
    /// The event payload and the sharing-period token remain sealed.
    pub fn index(&self, token: &[u8; 32]) -> Self {
        let mut index = Self::sealed(token);
        if let Some((node, slot)) = self.source() {
            index.name = format!("d{}{slot}{}", node.to_hex(), index.name);
        }
        index
    }

    fn is_derivative_index(&self) -> bool {
        self.version == 0 && self.name.len() == 98
    }

    /// A nonzero version names a distinct wire and reducer contract.
    pub fn new(name: &str, version: u32) -> Option<Self> {
        if name.is_empty() || name.len() > 192 || name.contains('\0') || version == 0 {
            return None;
        }
        Some(Self {
            name: name.to_owned(),
            version,
        })
    }

    /// Application-defined name.
    pub fn name(&self) -> &str {
        &self.name
    }

    /// Format/reducer version.
    pub fn version(&self) -> u32 {
        self.version
    }

    /// A keyed, non-guessable index for encrypted records in a sharing
    /// period. Version zero is internal and cannot name an application.
    pub fn sealed(token: &[u8; 32]) -> Self {
        Self {
            name: fsync_proto::ids::Hash32(*token).to_hex(),
            version: 0,
        }
    }

    fn stored(name: &str, version: u32) -> Option<Self> {
        if version == 0
            && (name.len() == 64
                || name.len() == 98
                    && name.starts_with('d')
                    && matches!(name.as_bytes()[33], b'0' | b'1'))
            && name
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        {
            return Some(Self {
                name: name.into(),
                version,
            });
        }
        Self::new(name, version)
    }

    fn prefix(&self) -> Vec<u8> {
        let prefix = if self.version == 0 {
            PREFIX
        } else {
            PROVISIONAL
        };
        [
            prefix.as_slice(),
            self.name.as_bytes(),
            &[0],
            &self.version.to_be_bytes(),
        ]
        .concat()
    }

    fn key(&self, pos: OpPos) -> Vec<u8> {
        let mut key = self.prefix();
        key.extend_from_slice(&pos.seq.to_be_bytes());
        key.extend_from_slice(&pos.idx.to_be_bytes());
        key
    }
}

/// Position encoded in a supported stream key.
pub(crate) fn parse_key(key: &[u8]) -> Result<OpPos, TreeError> {
    let bad = TreeError::Integrity("invalid application stream key");
    let sealed = key.starts_with(&PREFIX);
    let Some(rest) = key
        .strip_prefix(if sealed {
            &PREFIX[..]
        } else {
            &PROVISIONAL[..]
        })
        .filter(|v| v.len() >= 18)
    else {
        return Err(bad);
    };
    let (name, suffix) = rest.split_at(rest.len() - 17);
    let version = u32::from_be_bytes(
        suffix[1..5]
            .try_into()
            .map_err(|_| TreeError::Integrity("stream version"))?,
    );
    if sealed != (version == 0)
        || suffix[0] != 0
        || core::str::from_utf8(name)
            .ok()
            .and_then(|s| Stream::stored(s, version))
            .is_none()
    {
        return Err(bad);
    }
    let seq = u64::from_be_bytes(
        suffix[5..13]
            .try_into()
            .map_err(|_| TreeError::Integrity("stream position"))?,
    );
    let idx = u32::from_be_bytes(
        suffix[13..]
            .try_into()
            .map_err(|_| TreeError::Integrity("stream index"))?,
    );
    if seq == 0 || idx as usize >= MAX_PARTS {
        return Err(bad);
    }
    Ok(OpPos { seq, idx })
}

/// Shared header. The actor must match the verified batch signer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Header {
    /// Stream and application schema version.
    pub stream: Stream,
    /// Account that signed this entry.
    pub account: AccountId,
    /// Device that signed this entry.
    pub device: DeviceId,
    /// Stable random ID assigned before the first upload.
    pub id: [u8; 16],
    /// Number of body fragments in the batch.
    pub parts: u32,
    /// Nonzero only for a compacted state that subsumes earlier complete entries.
    pub through: u64,
    /// The single marker has a companion object snapshot in this batch.
    pub object: bool,
    /// Optional sharing-period guard for sensitive offline writes.
    pub guard: Option<u32>,
}

impl Header {
    /// Frame a fragment. The client submits all fragments as a single signed batch.
    pub fn op(&self, index: u32, data: &[u8]) -> MetaOp {
        let mut e = Encoder::new();
        let extended = self.object || self.guard.is_some();
        e.array(if extended { 11 } else { 9 });
        e.text(&self.stream.name);
        e.u64(self.stream.version.into());
        self.account.encode(&mut e);
        self.device.encode(&mut e);
        e.bytes(&self.id);
        e.u64(index.into());
        e.u64(self.parts.into());
        e.u64(self.through);
        e.bytes(data);
        if extended {
            self.object.encode(&mut e);
            self.guard.encode(&mut e);
        }
        MetaOp {
            node: ROOT,
            set: BTreeMap::from([(FIELD.to_owned(), Some(e.into_vec()))]),
        }
    }

    /// Decode exactly one framed fragment.
    pub fn decode(value: &[u8]) -> Result<(Self, u32, &[u8]), DecodeError> {
        let mut d = Decoder::new(value);
        let count = d.array()?;
        if count != 9 && count != 11 {
            return Err(DecodeError::Invalid("stream header length"));
        }
        let stream = Stream::stored(d.text()?, d.decode()?)
            .ok_or(DecodeError::Invalid("stream name or version"))?;
        let account = d.decode()?;
        let device = d.decode()?;
        let id = d.fixed()?;
        let index: u32 = d.decode()?;
        let parts: u32 = d.decode()?;
        let through = d.u64()?;
        let data = d.bytes()?;
        let (object, guard) = if count == 11 {
            (d.decode()?, d.decode()?)
        } else {
            (false, None)
        };
        d.finish()?;
        if index >= parts
            || parts as usize > MAX_PARTS
            || (object && parts != 1)
            || (stream.version != 0
                && (data.len() > PART_BYTES || (index + 1 < parts && data.len() != PART_BYTES)))
            || (stream.version == 0 && (value.len() > crate::MAX_RECORD || guard.is_some()))
            || (index > 0 && data.is_empty())
        {
            return Err(DecodeError::Invalid("invalid application stream segment"));
        }
        Ok((
            Self {
                stream,
                account,
                device,
                id,
                parts,
                through,
                object,
                guard,
            },
            index,
            data,
        ))
    }

    /// Parse a reserved op. Other root metadata remains ordinary tree metadata.
    pub fn from_op(op: &MetaOp) -> Option<(Self, u32, &[u8])> {
        if op.node != ROOT || op.set.len() != 1 {
            return None;
        }
        Self::decode(op.set.get(FIELD)?.as_ref()?).ok()
    }

    /// Retain the exact encrypted envelopes. The visible framing only
    /// contains sequence/fragment information and an opaque stream index.
    pub fn retain(
        &self,
        slot: Stream,
        index: u32,
        meta: &OpEnvelope,
        snapshot: Option<&OpEnvelope>,
    ) -> MetaOp {
        let mut e = Encoder::new();
        meta.encode(&mut e);
        if let Some(extra) = snapshot {
            extra.encode(&mut e);
        }
        Self {
            stream: slot,
            account: AccountId::default(),
            device: DeviceId::default(),
            id: [0; 16],
            parts: self.parts,
            through: self.through,
            object: snapshot.is_some(),
            guard: None,
        }
        .op(index, &e.into_vec())
    }
}

/// Preserve an external manifest across checkpoint and log garbage
/// collection without disclosing a stream name, descriptor or file key.
pub(crate) fn manifest(value: &[u8]) -> Option<[u8; 32]> {
    let (h, _, bytes) = Header::decode(value).ok()?;
    // The source version owns replaceable objects. Keeping them reachable
    // from checkpoints would defeat retirement and make a missing preview
    // prevent publication of an otherwise complete checkpoint.
    if h.stream.version() != 0 || !h.object || h.stream.is_derivative_index() {
        return None;
    }
    let mut d = Decoder::new(bytes);
    d.skip().ok()?;
    let snapshot: OpEnvelope = d.decode().ok()?;
    d.finish().ok()?;
    if let OpPlain::Snapshot(p) = snapshot.plain {
        Some(p.manifest_id.0)
    } else {
        None
    }
}

/// One complete record, at its log sequence number.
pub type Record = (u64, Header, Vec<u8>);

impl<S: PageStore> TreeState<S> {
    pub(crate) async fn remove_derivatives(
        &self,
        node: NodeId,
        writes: &mut BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    ) -> Result<(), TreeError> {
        let prefix = [PREFIX.as_slice(), b"d", node.to_hex().as_bytes()].concat();
        let mut end = prefix.clone();
        *end.last_mut().unwrap() += 1;
        let mut start = Bound::Included(prefix);
        loop {
            let rows = self.scan(start, Bound::Excluded(end.clone()), 128).await?;
            let Some((last, _)) = rows.last() else { break };
            start = Bound::Excluded(last.clone());
            let more = rows.len() == 128;
            for (key, _) in rows {
                // A regular 64-character token can start with the same
                // prefix. Only the longer, reserved derivative keys match.
                if key.len() == PREFIX.len() + 98 + 17 {
                    writes.insert(key, None);
                }
            }
            if !more {
                break;
            }
        }
        Ok(())
    }

    /// Complete records *after* the given cursor. Gaps for unrelated writes are normal.
    pub async fn stream_page(
        &self,
        stream: &Stream,
        after: u64,
        limit: usize,
    ) -> Result<Vec<Record>, TreeError> {
        self.check_base().await?;
        let mut res = Vec::new();
        let Some(start) = after.checked_add(1) else {
            return Ok(res);
        };
        let mut from = Bound::Included(stream.key(OpPos { seq: start, idx: 0 }));
        let end = keys::prefix_end(&stream.prefix());
        let bad = || TreeError::Integrity("invalid application stream record");
        let mut pending: Option<Record> = None;
        let mut expected = 0;
        while res.len() < limit {
            // Each part is a row, and large ones fill a page each. Read the rest of an
            // open record together. Its rows complete only one record, so this never
            // returns more than `limit`.
            let rest = pending.as_ref().map_or(0, |(_, h, _)| h.parts - expected);
            let n = (limit - res.len()).max(rest as usize).min(128);
            let rows = self.scan(from.clone(), end.clone(), n).await?;
            if rows.is_empty() {
                break;
            }
            for (key, value) in rows {
                let pos = parse_key(&key)?;
                let (header, i, chunk) = Header::decode(&value).map_err(|_| bad())?;
                if stream != &header.stream || i != expected || i != pos.idx {
                    return Err(bad());
                }
                let (seq, h, buf) =
                    pending.get_or_insert_with(|| (pos.seq, header.clone(), vec![]));
                if *h != header || *seq != pos.seq {
                    return Err(bad());
                }
                buf.extend_from_slice(chunk);
                expected += 1;
                if expected == h.parts {
                    res.push(pending.take().ok_or_else(bad)?);
                    expected = 0;
                }
                from = Bound::Excluded(key);
            }
        }
        if pending.is_some() {
            return Err(bad());
        }
        Ok(res)
    }

    pub(crate) async fn stream_op(
        &self,
        pos: OpPos,
        op: &MetaOp,
        writes: &mut BTreeMap<Vec<u8>, Option<Vec<u8>>>,
    ) -> Result<bool, TreeError> {
        let Some((header, index, _)) = Header::from_op(op) else {
            return Ok(false);
        };
        if pos.idx != index || header.through >= pos.seq {
            return Ok(false);
        }
        // A writer's state replaces *only* the observed prefix. Edits by
        // concurrent writers, including ones already in this overlay, survive.
        if header.through != 0 && index == 0 {
            let mut start = Bound::Included(header.stream.prefix());
            let finish = Bound::Excluded(header.stream.key(OpPos {
                seq: header.through + 1,
                idx: 0,
            }));
            loop {
                let rows = self.scan(start.clone(), finish.clone(), 128).await?;
                if rows.is_empty() {
                    break;
                }
                for (key, _) in rows {
                    start = Bound::Excluded(key.clone());
                    writes.insert(key, None);
                }
            }
        }
        writes.insert(header.stream.key(pos), op.set[FIELD].clone());
        Ok(true)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Input, Outcome, tree_keys};
    use fsync_prolly::PageCache;

    #[test]
    fn streams_are_ordered_paged_and_separate_from_listing() {
        pollster::block_on(async {
            let store = crate::tests::new_store();
            let key = fsync_crypto::secret::SpaceTagKey::from_bytes([19; 32]);
            let mut t = TreeState::initial(store, tree_keys(&key), PageCache::new(1024));
            let stream = Stream::new("trip.notes", 1).unwrap();
            let mut head = Header {
                stream: stream.clone(),
                account: AccountId([0; 32]),
                device: DeviceId([0; 16]),
                id: [2; 16],
                parts: 1,
                through: 0,
                object: false,
                guard: None,
            };
            for seq in 1..=5 {
                assert_eq!(
                    t.apply(OpPos { seq, idx: 0 }, Input::Meta(head.op(0, &[seq as u8])))
                        .await
                        .unwrap(),
                    Outcome::Applied
                );
            }
            assert_eq!(t.stream_page(&stream, 1, 2).await.unwrap().len(), 2);
            assert!(
                t.stream_page(&Stream::new("trip.notes", 2).unwrap(), 0, 1)
                    .await
                    .unwrap()
                    .is_empty()
            );
            head.through = 3;
            head.parts = 2;
            t.apply(
                OpPos { seq: 6, idx: 0 },
                Input::Meta(head.op(0, &vec![2; PART_BYTES])),
            )
            .await
            .unwrap();
            t.apply(OpPos { seq: 6, idx: 1 }, Input::Meta(head.op(1, &[7])))
                .await
                .unwrap();
            let page = t.stream_page(&stream, 0, 10).await.unwrap();
            assert_eq!(page.iter().map(|x| x.0).collect::<Vec<_>>(), [4, 5, 6]);
            assert_eq!(page[2].2.len(), PART_BYTES + 1);
            assert_eq!(t.stream_page(&stream, 5, 1).await.unwrap(), &page[2..]);
            assert!(t.unsafe_documents().await.unwrap().is_empty());
            assert_eq!(t.records(None, 20).await.unwrap().len(), 1);
            assert!(t.record(ROOT).await.unwrap().unwrap().meta.is_empty());
            // A provisional journal, or one loaded from a plaintext draft,
            // must never be published as a checkpoint.
            let dk = fsync_crypto::secret::DedupKey::from_bytes([3; 32]);
            assert!(matches!(
                t.seal_checkpoint(&mut crate::ChunkingCache::new(), &dk)
                    .await,
                Err(TreeError::Integrity("unsealed application journal"))
            ));
        });
    }
}
