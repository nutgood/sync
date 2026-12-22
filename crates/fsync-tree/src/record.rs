//! Node records (PT-5.3): integer-keyed deterministic CBOR, strict decoding through
//! `fsync_proto::codec` (PT-0.3).

use std::collections::BTreeMap;

use fsync_proto::codec::{
    Decode, DecodeError, Decoder, Encode, Encoder, MapDecoder, Result as DResult,
    encode_map_sorted, from_slice,
};

use crate::keys::valid_name;
use crate::{
    FK_WRAP_LEN, MAX_FIELD, MAX_META_VALUE, MAX_RECORD, NodeId, OpPos, ROOT, SpaceId, TreeError,
    kind,
};

/// Kind of a version head (PT-5.3 `Head` member 2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HeadKind {
    /// `version` op (0).
    Version,
    /// `tombstone` op (1).
    Tombstone,
    /// `moved` op (2).
    Moved,
}

impl HeadKind {
    /// The CBOR value.
    pub fn code(self) -> u64 {
        match self {
            HeadKind::Version => 0,
            HeadKind::Tombstone => 1,
            HeadKind::Moved => 2,
        }
    }

    /// From the CBOR value.
    pub fn from_code(c: u64) -> Option<Self> {
        match c {
            0 => Some(HeadKind::Version),
            1 => Some(HeadKind::Tombstone),
            2 => Some(HeadKind::Moved),
            _ => None,
        }
    }
}

/// A version head (PT-5.3, PT-5.5).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Head {
    /// `version_id` (member 0).
    pub version_id: [u8; 32],
    /// Position of the version / tombstone / moved op (member 1).
    pub pos: OpPos,
    /// Member 2.
    pub kind: HeadKind,
    /// Member 3, kind `Version` only.
    pub manifest_id: Option<[u8; 32]>,
    /// Member 4, kind `Version` only.
    pub edges_hash: Option<[u8; 32]>,
    /// Member 5: epoch of the `K_fk` that wraps `fk`.
    pub fk_epoch: Option<u32>,
    /// Member 6: the 73-byte `FkWrap`, verbatim.
    pub fk: Option<Vec<u8>>,
    /// Member 7: plaintext size.
    pub size: Option<u64>,
    /// Member 8: mtime as in the version payload.
    pub mtime: Option<i64>,
    /// Member 9: media type.
    pub media_type: Option<String>,
    /// Member 10, kind `Moved` only: destination space.
    pub dest: Option<SpaceId>,
}

/// A document snapshot reference (PT-5.3 `Snapshot`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocSnapshot {
    /// `manifest_id` of the snapshot object (member 0).
    pub manifest_id: [u8; 32],
    /// Log position whose state it holds (`SnapshotBody.seq`, member 1).
    pub at_seq: u64,
    /// Position of the snapshot op (member 2).
    pub pos: OpPos,
    /// Member 3.
    pub fk_epoch: Option<u32>,
    /// Member 4: 73-byte `FkWrap`.
    pub fk: Option<Vec<u8>>,
}

/// Document state (PT-5.3 `DocState`, PT-5.7).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DocState {
    /// Engine from the payload header (member 0).
    pub engine: String,
    /// `engine_version` of the last accepted payload (member 1).
    pub engine_version: u32,
    /// Document state hash (member 2, PT-5.7).
    pub state: [u8; 32],
    /// Number of accepted payloads (member 3).
    pub n: u64,
    /// Position of the last accepted payload (member 4).
    pub last: OpPos,
    /// Member 5.
    pub snapshot: Option<DocSnapshot>,
}

/// A node record (PT-5.3). Absent optional members are omitted, never `null`.
#[derive(Clone, Debug, PartialEq, Eq, Default)]
pub struct NodeRecord {
    /// Member 0; absent only for ROOT.
    pub parent: Option<NodeId>,
    /// Member 1; absent only for ROOT.
    pub name: Option<String>,
    /// Member 2: 0 folder, 1 file, 2 document, 3 mount, other values opaque.
    pub kind: u64,
    /// Member 3 (`true` when present).
    pub deleted: bool,
    /// Member 4: present only when moved out of this space.
    pub moved_to: Option<SpaceId>,
    /// Member 5: mount target, present iff `kind == 3`.
    pub mount: Option<SpaceId>,
    /// Member 6: metadata fields; absent when empty.
    pub meta: BTreeMap<String, Vec<u8>>,
    /// Member 7: version heads sorted by `version_id`; absent when empty.
    pub heads: Vec<Head>,
    /// Member 8.
    pub doc: Option<DocState>,
}

// ---------------------------------------------------------------- encoding

impl Encode for OpPos {
    fn encode(&self, e: &mut Encoder) {
        e.array(2);
        e.u64(self.seq);
        e.u64(u64::from(self.idx));
    }
}

impl Decode for OpPos {
    fn decode(d: &mut Decoder<'_>) -> DResult<Self> {
        d.array_of(2)?;
        let seq = d.u64()?;
        let idx = d.u32()?;
        Ok(OpPos { seq, idx })
    }
}

fn count<T>(o: &Option<T>) -> usize {
    usize::from(o.is_some())
}

impl Encode for Head {
    fn encode(&self, e: &mut Encoder) {
        let n = 3
            + count(&self.manifest_id)
            + count(&self.edges_hash)
            + count(&self.fk_epoch)
            + count(&self.fk)
            + count(&self.size)
            + count(&self.mtime)
            + count(&self.media_type)
            + count(&self.dest);
        e.map(n);
        e.u64(0);
        e.bytes(&self.version_id);
        e.u64(1);
        self.pos.encode(e);
        e.u64(2);
        e.u64(self.kind.code());
        if let Some(m) = &self.manifest_id {
            e.u64(3);
            e.bytes(m);
        }
        if let Some(h) = &self.edges_hash {
            e.u64(4);
            e.bytes(h);
        }
        if let Some(x) = self.fk_epoch {
            e.u64(5);
            e.u64(u64::from(x));
        }
        if let Some(fk) = &self.fk {
            e.u64(6);
            e.bytes(fk);
        }
        if let Some(s) = self.size {
            e.u64(7);
            e.u64(s);
        }
        if let Some(t) = self.mtime {
            e.u64(8);
            e.i64(t);
        }
        if let Some(m) = &self.media_type {
            e.u64(9);
            e.text(m);
        }
        if let Some(s) = &self.dest {
            e.u64(10);
            e.bytes(&s.0);
        }
    }
}

/// `bstr .size 73`.
struct Fk(Vec<u8>);

impl Decode for Fk {
    fn decode(d: &mut Decoder<'_>) -> DResult<Self> {
        let b: [u8; FK_WRAP_LEN] = d.fixed()?;
        Ok(Fk(b.to_vec()))
    }
}

impl Head {
    /// Structural rules of PT-5.3 beyond the CDDL types: manifest and edges hash only on
    /// `Version` heads, a destination only on `Moved` heads, `fk` and `fk_epoch` together,
    /// `fk` exactly 73 bytes.
    pub(crate) fn check(&self) -> Result<(), &'static str> {
        if self.kind != HeadKind::Version
            && (self.manifest_id.is_some() || self.edges_hash.is_some())
        {
            return Err("manifest on a non-version head");
        }
        if (self.kind == HeadKind::Moved) != self.dest.is_some() {
            return Err("destination iff moved head");
        }
        if self.fk.is_some() != self.fk_epoch.is_some() {
            return Err("fk and fk_epoch together");
        }
        if self.fk.as_ref().is_some_and(|f| f.len() != FK_WRAP_LEN) {
            return Err("fk length");
        }
        Ok(())
    }
}

impl Decode for Head {
    fn decode(d: &mut Decoder<'_>) -> DResult<Self> {
        let mut m = MapDecoder::strict(d)?;
        let version_id = m.req_int(0)?;
        let pos = m.req_int(1)?;
        let kind =
            HeadKind::from_code(m.req_int(2)?).ok_or(DecodeError::Invalid("unknown head kind"))?;
        let manifest_id = m.opt_int(3)?;
        let edges_hash = m.opt_int(4)?;
        let fk_epoch = m.opt_int(5)?;
        let fk = m.opt_int::<Fk>(6)?.map(|f| f.0);
        let size = m.opt_int(7)?;
        let mtime = m.opt_int(8)?;
        let media_type = m.opt_int(9)?;
        let dest = m.opt_int(10)?;
        m.finish()?;
        let h = Head {
            version_id,
            pos,
            kind,
            manifest_id,
            edges_hash,
            fk_epoch,
            fk,
            size,
            mtime,
            media_type,
            dest,
        };
        h.check().map_err(DecodeError::Invalid)?;
        Ok(h)
    }
}

impl Encode for DocSnapshot {
    fn encode(&self, e: &mut Encoder) {
        e.map(3 + count(&self.fk_epoch) + count(&self.fk));
        e.u64(0);
        e.bytes(&self.manifest_id);
        e.u64(1);
        e.u64(self.at_seq);
        e.u64(2);
        self.pos.encode(e);
        if let Some(x) = self.fk_epoch {
            e.u64(3);
            e.u64(u64::from(x));
        }
        if let Some(fk) = &self.fk {
            e.u64(4);
            e.bytes(fk);
        }
    }
}

impl Decode for DocSnapshot {
    fn decode(d: &mut Decoder<'_>) -> DResult<Self> {
        let mut m = MapDecoder::strict(d)?;
        let manifest_id = m.req_int(0)?;
        let at_seq = m.req_int(1)?;
        let pos = m.req_int(2)?;
        let fk_epoch = m.opt_int(3)?;
        let fk = m.opt_int::<Fk>(4)?.map(|f| f.0);
        m.finish()?;
        if fk.is_some() != fk_epoch.is_some() {
            return Err(DecodeError::Invalid("fk and fk_epoch together"));
        }
        Ok(DocSnapshot {
            manifest_id,
            at_seq,
            pos,
            fk_epoch,
            fk,
        })
    }
}

impl Encode for DocState {
    fn encode(&self, e: &mut Encoder) {
        e.map(5 + count(&self.snapshot));
        e.u64(0);
        e.text(&self.engine);
        e.u64(1);
        e.u64(u64::from(self.engine_version));
        e.u64(2);
        e.bytes(&self.state);
        e.u64(3);
        e.u64(self.n);
        e.u64(4);
        self.last.encode(e);
        if let Some(s) = &self.snapshot {
            e.u64(5);
            s.encode(e);
        }
    }
}

impl Decode for DocState {
    fn decode(d: &mut Decoder<'_>) -> DResult<Self> {
        let mut m = MapDecoder::strict(d)?;
        let engine = m.req_int(0)?;
        let engine_version = m.req_int(1)?;
        let state = m.req_int(2)?;
        let n = m.req_int(3)?;
        let last = m.req_int(4)?;
        let snapshot = m.opt_int(5)?;
        m.finish()?;
        Ok(DocState {
            engine,
            engine_version,
            state,
            n,
            last,
            snapshot,
        })
    }
}

/// Member 6: `{ + tstr => bstr }`, field names 1..=255 bytes, values <= 16,384 bytes.
struct MetaMap(BTreeMap<String, Vec<u8>>);

impl Decode for MetaMap {
    fn decode(d: &mut Decoder<'_>) -> DResult<Self> {
        let mut out = BTreeMap::new();
        let entries = d.map_entries()?;
        for item in entries {
            let (mut kd, mut vd) = item?;
            let k = kd.text()?;
            kd.finish()?;
            let v = vd.bytes()?;
            vd.finish()?;
            if !valid_field(k) {
                return Err(DecodeError::Invalid("metadata field name"));
            }
            if v.len() > MAX_META_VALUE {
                return Err(DecodeError::Invalid("metadata value too large"));
            }
            out.insert(k.to_string(), v.to_vec());
        }
        if out.is_empty() {
            return Err(DecodeError::Invalid("empty metadata map"));
        }
        Ok(MetaMap(out))
    }
}

/// PT-6.2: field names are 1..=255 bytes.
pub(crate) fn valid_field(name: &str) -> bool {
    !name.is_empty() && name.len() <= MAX_FIELD
}

/// `? 3: true`.
struct True;

impl Decode for True {
    fn decode(d: &mut Decoder<'_>) -> DResult<Self> {
        if d.bool()? {
            Ok(True)
        } else {
            Err(DecodeError::Invalid("deleted flag must be true"))
        }
    }
}

struct Heads(Vec<Head>);

impl Decode for Heads {
    fn decode(d: &mut Decoder<'_>) -> DResult<Self> {
        let v: Vec<Head> = d.decode()?;
        if v.is_empty() {
            return Err(DecodeError::Invalid("empty heads array"));
        }
        if v.windows(2).any(|w| w[0].version_id >= w[1].version_id) {
            return Err(DecodeError::Invalid("heads not sorted by version_id"));
        }
        Ok(Heads(v))
    }
}

impl Encode for NodeRecord {
    fn encode(&self, e: &mut Encoder) {
        let n = count(&self.parent)
            + count(&self.name)
            + 1
            + usize::from(self.deleted)
            + count(&self.moved_to)
            + count(&self.mount)
            + usize::from(!self.meta.is_empty())
            + usize::from(!self.heads.is_empty())
            + count(&self.doc);
        e.map(n);
        if let Some(p) = &self.parent {
            e.u64(0);
            e.bytes(&p.0);
        }
        if let Some(name) = &self.name {
            e.u64(1);
            e.text(name);
        }
        e.u64(2);
        e.u64(self.kind);
        if self.deleted {
            e.u64(3);
            e.bool(true);
        }
        if let Some(s) = &self.moved_to {
            e.u64(4);
            e.bytes(&s.0);
        }
        if let Some(s) = &self.mount {
            e.u64(5);
            e.bytes(&s.0);
        }
        if !self.meta.is_empty() {
            e.u64(6);
            encode_map_sorted(
                e,
                self.meta.iter().map(|(k, v)| {
                    let mut ke = Encoder::new();
                    ke.text(k);
                    let mut ve = Encoder::new();
                    ve.bytes(v);
                    (ke.into_vec(), ve.into_vec())
                }),
            );
        }
        if !self.heads.is_empty() {
            e.u64(7);
            let mut hs: Vec<&Head> = self.heads.iter().collect();
            hs.sort_by_key(|h| h.version_id);
            e.array(hs.len());
            for h in hs {
                h.encode(e);
            }
        }
        if let Some(d) = &self.doc {
            e.u64(8);
            d.encode(e);
        }
    }
}

impl Decode for NodeRecord {
    fn decode(d: &mut Decoder<'_>) -> DResult<Self> {
        let mut m = MapDecoder::strict(d)?;
        let parent = m.opt_int(0)?;
        let name: Option<String> = m.opt_int(1)?;
        let kind = m.req_int(2)?;
        let deleted = m.opt_int::<True>(3)?.is_some();
        let moved_to = m.opt_int(4)?;
        let mount = m.opt_int(5)?;
        let meta = m.opt_int::<MetaMap>(6)?.map(|x| x.0).unwrap_or_default();
        let heads = m.opt_int::<Heads>(7)?.map(|x| x.0).unwrap_or_default();
        let doc = m.opt_int(8)?;
        m.finish()?;
        let r = NodeRecord {
            parent,
            name,
            kind,
            deleted,
            moved_to,
            mount,
            meta,
            heads,
            doc,
        };
        r.check_shape().map_err(DecodeError::Invalid)?;
        Ok(r)
    }
}

impl NodeRecord {
    /// The canonical CBOR encoding (PT-5.3).
    pub fn encode(&self) -> Vec<u8> {
        Encode::to_cbor(self)
    }

    /// Strict decoding (PT-0.3): non-canonical bytes, unknown members, wrong sizes and
    /// broken PT-5.3 rules are [`TreeError::Integrity`]. The 65,536-byte limit applies.
    pub fn decode(b: &[u8]) -> Result<Self, TreeError> {
        if b.len() > MAX_RECORD {
            return Err(TreeError::Integrity("record too large"));
        }
        from_slice(b).map_err(|_| TreeError::Integrity("record decoding"))
    }

    /// Rules that do not depend on the node's ID: parent and name together, a valid name,
    /// mount target iff kind 3, head and snapshot shapes.
    fn check_shape(&self) -> Result<(), &'static str> {
        if self.parent.is_some() != self.name.is_some() {
            return Err("parent and name together");
        }
        if self.name.as_deref().is_some_and(|n| !valid_name(n)) {
            return Err("invalid name");
        }
        if (self.kind == kind::MOUNT) != self.mount.is_some() {
            return Err("mount target iff kind 3");
        }
        for h in &self.heads {
            h.check()?;
        }
        Ok(())
    }

    /// The rules for the record stored under `id` (PT-5.3, PT-5.4): parent and name absent
    /// exactly for ROOT, no self-parent, ROOT never deleted or moved out.
    pub fn check_for(&self, id: NodeId) -> Result<(), TreeError> {
        self.check_shape().map_err(TreeError::Integrity)?;
        if id == ROOT {
            if self.parent.is_some() || self.deleted || self.moved_to.is_some() {
                return Err(TreeError::Integrity("ROOT record has parent or is removed"));
            }
        } else if self.parent.is_none() {
            return Err(TreeError::Integrity("non-ROOT record without parent"));
        } else if self.parent == Some(id) {
            return Err(TreeError::Integrity("record is its own parent"));
        }
        Ok(())
    }

    /// The winning head (spec 8.2, PT-5.5): greatest `(seq, idx)`.
    pub fn winner(&self) -> Option<&Head> {
        self.heads.iter().max_by_key(|h| h.pos)
    }

    /// More than one head (spec 8.2).
    pub fn in_conflict(&self) -> bool {
        self.heads.len() > 1
    }

    /// `listed(r)` (PT-7.1): not ROOT, not deleted, not moved out.
    pub fn listed(&self, id: NodeId) -> bool {
        id != ROOT && !self.deleted && self.moved_to.is_none()
    }

    /// The listing key of this record under `id`, if it has a parent and name.
    pub(crate) fn listing_key(&self, id: NodeId) -> Option<Vec<u8>> {
        match (&self.parent, &self.name) {
            (Some(p), Some(n)) => Some(crate::keys::listing_key(*p, n, id)),
            _ => None,
        }
    }

    /// The ROOT record of a new space: `{2: 0}` (PT-5.4).
    pub fn root() -> Self {
        NodeRecord {
            kind: kind::FOLDER,
            ..Default::default()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn full_record() -> NodeRecord {
        let mut meta = BTreeMap::new();
        meta.insert("zz".to_string(), vec![1, 2]);
        meta.insert("a".to_string(), vec![]);
        meta.insert("fsync.space.name".to_string(), vec![0x63, b'a', b'b', b'c']);
        NodeRecord {
            parent: Some(NodeId([1; 16])),
            name: Some("file.txt".into()),
            kind: kind::DOCUMENT,
            deleted: true,
            moved_to: Some(SpaceId([9; 16])),
            mount: None,
            meta,
            heads: vec![
                Head {
                    version_id: [1; 32],
                    pos: OpPos { seq: 5, idx: 0 },
                    kind: HeadKind::Version,
                    manifest_id: Some([2; 32]),
                    edges_hash: Some([3; 32]),
                    fk_epoch: Some(0),
                    fk: Some(vec![0x01; 73]),
                    size: Some(123_456),
                    mtime: Some(-5),
                    media_type: Some("text/plain".into()),
                    dest: None,
                },
                Head {
                    version_id: [7; 32],
                    pos: OpPos { seq: 9, idx: 3 },
                    kind: HeadKind::Moved,
                    manifest_id: None,
                    edges_hash: None,
                    fk_epoch: None,
                    fk: None,
                    size: None,
                    mtime: None,
                    media_type: None,
                    dest: Some(SpaceId([4; 16])),
                },
            ],
            doc: Some(DocState {
                engine: "loro".into(),
                engine_version: 1,
                state: [8; 32],
                n: 3,
                last: OpPos { seq: 4, idx: 1 },
                snapshot: Some(DocSnapshot {
                    manifest_id: [5; 32],
                    at_seq: 4,
                    pos: OpPos { seq: 6, idx: 0 },
                    fk_epoch: Some(2),
                    fk: Some(vec![0x01; 73]),
                }),
            }),
        }
    }

    /// PT-5.4: the ROOT record is `A1 02 00`.
    #[test]
    fn root_record_bytes() {
        assert_eq!(NodeRecord::root().encode(), [0xa1, 0x02, 0x00]);
        let r = NodeRecord::decode(&[0xa1, 0x02, 0x00]).unwrap();
        assert_eq!(r, NodeRecord::root());
        r.check_for(ROOT).unwrap();
        assert!(r.check_for(NodeId([1; 16])).is_err());
    }

    /// PT-5.3 / PT-0.3: round trip; decode then re-encode gives the same bytes.
    #[test]
    fn round_trip() {
        let r = full_record();
        let b = r.encode();
        let d = NodeRecord::decode(&b).unwrap();
        assert_eq!(d, r);
        assert_eq!(d.encode(), b);
        d.check_for(NodeId([2; 16])).unwrap();
    }

    /// PT-5.3: metadata keys are sorted by encoded bytes (length first), heads by version_id.
    #[test]
    fn canonical_member_order() {
        let r = full_record();
        let b = r.encode();
        let pa = b.windows(2).position(|w| w == [0x61, b'a']).unwrap();
        let pz = b.windows(3).position(|w| w == [0x62, b'z', b'z']).unwrap();
        let pf = b
            .windows(6)
            .position(|w| w == [0x70, b'f', b's', b'y', b'n', b'c'])
            .unwrap();
        assert!(pa < pz && pz < pf);
        let mut rev = r.clone();
        rev.heads.reverse();
        assert_eq!(rev.encode(), b, "encode sorts heads");
    }

    /// PT-0.3: every single-byte mutation of a canonical record either fails decoding or
    /// decodes to a record whose encoding is exactly the mutated bytes.
    #[test]
    fn strict_decoding_mutations() {
        let b = full_record().encode();
        for i in 0..b.len() {
            for flip in [0x01u8, 0x80, 0xff] {
                let mut m = b.clone();
                m[i] ^= flip;
                if let Ok(r) = NodeRecord::decode(&m) {
                    assert_eq!(r.encode(), m, "byte {i} flip {flip:#x}");
                }
            }
        }
        // Truncation and trailing bytes.
        for n in 0..b.len() {
            assert!(NodeRecord::decode(&b[..n]).is_err());
        }
        let mut t = b.clone();
        t.push(0);
        assert!(NodeRecord::decode(&t).is_err());
    }

    /// PT-0.3, PT-5.3: specific non-canonical or invalid encodings are rejected.
    #[test]
    fn rejects_invalid() {
        let bad: &[&[u8]] = &[
            // kind missing
            &[0xa0],
            // non-shortest kind
            &[0xa1, 0x02, 0x18, 0x00],
            // deleted = false
            &[0xa2, 0x02, 0x00, 0x03, 0xf4],
            // unknown member 9
            &[0xa2, 0x02, 0x00, 0x09, 0x00],
            // unsorted members
            &[0xa2, 0x03, 0xf5, 0x02, 0x00],
            // duplicate member
            &[0xa2, 0x02, 0x00, 0x02, 0x00],
            // null optional
            &[0xa2, 0x02, 0x00, 0x04, 0xf6],
            // indefinite map
            &[0xbf, 0x02, 0x00, 0xff],
            // tag
            &[0xc0, 0xa1, 0x02, 0x00],
            // kind 3 without mount target
            &[0xa1, 0x02, 0x03],
            // empty metadata map
            &[0xa2, 0x02, 0x00, 0x06, 0xa0],
            // empty heads array
            &[0xa2, 0x02, 0x00, 0x07, 0x80],
            // text key
            &[0xa1, 0x61, 0x02, 0x00],
        ];
        for b in bad {
            assert!(NodeRecord::decode(b).is_err(), "{b:02x?}");
        }
        // Parent without name.
        let mut r = NodeRecord::root();
        r.parent = Some(NodeId([1; 16]));
        assert!(NodeRecord::decode(&r.encode()).is_err());
        // Invalid name.
        r.name = Some("a/b".into());
        assert!(NodeRecord::decode(&r.encode()).is_err());
        // Mount target on kind 0.
        let mut r = NodeRecord::root();
        r.mount = Some(SpaceId([1; 16]));
        assert!(NodeRecord::decode(&r.encode()).is_err());
        // fk of wrong length.
        let mut r = full_record();
        r.heads[0].fk = Some(vec![1; 72]);
        assert!(NodeRecord::decode(&r.encode()).is_err());
        // fk without epoch.
        let mut r = full_record();
        r.heads[0].fk_epoch = None;
        assert!(NodeRecord::decode(&r.encode()).is_err());
        // Manifest on tombstone head.
        let mut r = full_record();
        r.heads[1].kind = HeadKind::Tombstone;
        r.heads[1].dest = None;
        r.heads[1].manifest_id = Some([0; 32]);
        assert!(NodeRecord::decode(&r.encode()).is_err());
        // Duplicate heads.
        let mut r = full_record();
        r.heads[1].version_id = r.heads[0].version_id;
        assert!(NodeRecord::decode(&r.encode()).is_err());
        // Oversized metadata value.
        let mut r = NodeRecord::root();
        r.meta.insert("x".into(), vec![0; MAX_META_VALUE + 1]);
        assert!(NodeRecord::decode(&r.encode()).is_err());
        // Field name too long.
        let mut r = NodeRecord::root();
        r.meta.insert("x".repeat(256), vec![]);
        assert!(NodeRecord::decode(&r.encode()).is_err());
    }

    /// spec 8.2 / PT-5.5: the winner is the head with the greatest (seq, idx).
    #[test]
    fn winner_and_conflict() {
        let mut r = full_record();
        assert!(r.in_conflict());
        assert_eq!(r.winner().unwrap().version_id, [7; 32]);
        r.heads[0].pos = OpPos { seq: 9, idx: 4 };
        assert_eq!(r.winner().unwrap().version_id, [1; 32]);
        r.heads.truncate(1);
        assert!(!r.in_conflict());
        assert!(NodeRecord::root().winner().is_none());
    }

    /// PT-7.1 `listed`.
    #[test]
    fn listed_rule() {
        let mut r = full_record();
        let id = NodeId([2; 16]);
        assert!(!r.listed(id));
        r.deleted = false;
        assert!(!r.listed(id));
        r.moved_to = None;
        assert!(r.listed(id));
        assert!(!r.listed(ROOT));
    }

    /// PT-5.4 and PT-5.3 per-ID rules.
    #[test]
    fn check_for_rules() {
        let mut r = full_record();
        r.deleted = false;
        assert!(r.check_for(NodeId([1; 16])).is_err(), "own parent");
        let mut root = NodeRecord::root();
        root.deleted = true;
        assert!(root.check_for(ROOT).is_err());
    }
}
