//! Objects (client.md C-10): the local part of `put` (C-10.1), uploads (C-10.2), version
//! ops (C-10.3), reads (C-10.4), restore/resolve/delete/undelete (C-10.5) and the chunk
//! cache (C-10.6).
//!
//! Every write goes through a [`Stage`]: a fork of the provisional layer (C-11.2) onto which
//! the staged ops are applied as they are planned, so that path resolution inside a
//! transaction sees the transaction's own earlier operations (C-3.7). A stage becomes exactly
//! one outbox intent, hence one batch (spec 13.2).

pub(crate) mod cache;
pub(crate) mod read;
pub(crate) mod streaming;
pub(crate) mod upload;

use std::collections::{BTreeMap, HashMap};
use std::rc::Rc;

use fsync_chunk::{Content, ObjectWriter};
use fsync_crypto::secret::{DedupKey, FileKey};
use fsync_proto::codec::{Bytes, Encode};
use fsync_proto::ids::{
    self, AccountId, ChunkId, DeviceId, EdgesHash, ManifestId, NodeId, NodeTag, SpaceId,
    TOMBSTONE_MARKER, VersionId,
};
use fsync_proto::op::{
    OpPlain, PayloadBody, TombstoneBody, TombstonePlain, VersionBody, VersionPlain,
};
use fsync_tree::{MetaOp, OpPos, ROOT, TreeOp, TreeState, kind};

use crate::error::Error;
use crate::host::{BlobKind, BlobWrite, WriteBatch};
use crate::inner::{Inner, SpaceCell};
use crate::keyring::keys::{Deriver, EpochKeys};
use crate::log::build::{kind_name, plain_meta, plain_tree};
use crate::store::{
    JobChunk, PlainOp, UploadJob, VersionKindRec, VersionRecord, pending_obj_key, put_rec, table,
    version_idx_key, version_idx_value, version_key,
};
use crate::tree::{ClientPages, ProvTree, Walk, parse_path, terr};
use crate::{PutOptions, PutSource};

/// Media type of a version whose writer named none (C-10.1 step 5).
pub(crate) const DEFAULT_MEDIA_TYPE: &str = "application/octet-stream";
/// Bytes read from a source per `ObjectWriter::write` round (bounded memory, C-10.1).
const READ_BUF: usize = 1 << 20;

/// The key seq of a local (uncommitted) version record (C-5.1; Implementation note
/// client-12): `u64::MAX - intent_id`, above every committed seq and unique per intent.
pub(crate) fn local_seq(intent: u64) -> u64 {
    u64::MAX - intent
}

/// A fresh random node ID (never ROOT).
pub(crate) fn new_node_id() -> Result<NodeId, Error> {
    loop {
        let mut b = [0u8; 16];
        fsync_crypto::rng::fill(&mut b).map_err(|_| Error::Rng)?;
        let n = NodeId(b);
        if n != ROOT {
            return Ok(n);
        }
    }
}

/// The content of a version as needed to read or re-reference it (C-10.4, C-10.5).
#[derive(Clone)]
pub(crate) struct Material {
    pub version_id: VersionId,
    pub manifest_id: ManifestId,
    pub edges_hash: EdgesHash,
    pub fk: FileKey,
    pub name: String,
    pub size: u64,
    pub mtime: i64,
    pub media_type: String,
}

/// The content of a new version: a source to chunk under the space mutex, or an object
/// chunked before it was taken (C-10.1 step 3 outside the mutex), with the epoch whose DK
/// and chunking parameters it used.
pub(crate) enum Data {
    /// Chunked while staging.
    Source(PutSource),
    /// Chunked beforehand under epoch `.1`.
    Chunked(Chunked, u32),
}

impl From<PutSource> for Data {
    fn from(p: PutSource) -> Data {
        Data::Source(p)
    }
}

/// C-10.1 step 3 before the space mutex is taken: a host stream (a browser stream, mobile
/// storage) can take arbitrarily long, and the space's commits, pushes and other writes
/// must not wait for it. Chunks under the newest epoch known now; the stage re-chunks from
/// the local `Pending` blobs in the rare case the epoch changed meanwhile.
pub(crate) async fn prechunk(
    inner: &Inner,
    cell: &SpaceCell,
    data: PutSource,
    opts: &PutOptions,
) -> Result<Data, Error> {
    prechunk_file(inner, cell, data, opts, None, None).await
}

pub(crate) async fn prechunk_file(
    inner: &Inner,
    cell: &SpaceCell,
    data: PutSource,
    opts: &PutOptions,
    streaming_node: Option<NodeId>,
    tails: Option<&mut PendingTails>,
) -> Result<Data, Error> {
    let view = cell.view().ok_or(Error::KeyUnavailable)?;
    let e = view.state.current_epoch().ok_or(Error::KeyUnavailable)?;
    let keys = Deriver::new(inner)
        .epoch_keys(&cell.id, e)
        .ok_or(Error::KeyUnavailable)?;
    let media_type = media_type_of(opts);
    let stream = streaming_node
        .and_then(|n| streaming::Stream::start(inner, cell, e, keys.stk.node_tag(&n.0)));
    let obj = chunk_stream(inner, cell, &keys.dk, data, &media_type, stream, tails).await?;
    Ok(Data::Chunked(obj, keys.epoch))
}

fn media_type_of(opts: &PutOptions) -> String {
    opts.media_type
        .clone()
        .unwrap_or_else(|| DEFAULT_MEDIA_TYPE.to_string())
}

/// Staged ops of one intent (C-3.7, C-10.1), applied to a fork of the provisional layer.
pub(crate) struct Stage {
    pub space: SpaceId,
    pub state: TreeState<ClientPages>,
    seq: u64,
    pub ops: Vec<PlainOp>,
    pub uploads: Vec<UploadJob>,
    /// `(op index, record)` of local versions (C-10.1 step 6).
    pub versions: Vec<(u32, VersionRecord)>,
    pub pending_bytes: u64,
    pub keys: Rc<EpochKeys>,
    pub account: AccountId,
    pub device: DeviceId,
    /// C-2.12 `debug_put_with_edges`: register this edge list (and its hash) instead of the
    /// manifest's.
    pub debug_edges: Option<Vec<ChunkId>>,
    /// `SpaceCell::prov_gen` when the stage forked the layer.
    prov_gen: u64,
}

impl Stage {
    /// A stage over the provisional layer `prov`, sealing under the newest epoch.
    pub(crate) fn new(inner: &Inner, cell: &SpaceCell, prov: &ProvTree) -> Result<Stage, Error> {
        let id = inner.ready_identity()?;
        let view = cell.view().ok_or(Error::KeyUnavailable)?;
        let e = view.state.current_epoch().ok_or(Error::KeyUnavailable)?;
        let keys = Deriver::new(inner)
            .epoch_keys(&cell.id, e)
            .ok_or(Error::KeyUnavailable)?;
        Ok(Stage {
            space: cell.id,
            state: prov.state.fork(),
            seq: prov.next_seq,
            ops: Vec::new(),
            uploads: Vec::new(),
            versions: Vec::new(),
            pending_bytes: 0,
            keys,
            account: id.account_id(),
            device: id.device_id(),
            debug_edges: None,
            prov_gen: cell.prov_gen.get(),
        })
    }

    /// `node_tag = MAC(STK, node_id)` (C-10.1 step 4).
    pub(crate) fn node_tag(&self, n: &NodeId) -> NodeTag {
        NodeTag(self.keys.stk.node_tag(&n.0))
    }

    /// Appends an op and applies it to the staged tree.
    pub(crate) async fn push(&mut self, op: PlainOp) -> Result<(), Error> {
        let idx = self.ops.len() as u32;
        if let Some(input) = crate::tree::plain_input(&op) {
            self.state
                .apply(OpPos { seq: self.seq, idx }, input)
                .await
                .map_err(terr)?;
        }
        self.ops.push(op);
        Ok(())
    }

    /// A node's record in the staged tree.
    pub(crate) async fn record(&self, n: NodeId) -> Result<Option<fsync_tree::NodeRecord>, Error> {
        self.state.record(n).await.map_err(terr)
    }

    /// Resolves an existing folder path in the staged tree, creating the missing folders
    /// (C-10.1 step 1). A component that is not a folder is an error; one that is a mount
    /// cannot be crossed inside one intent (C-11.5: the child space has its own batches).
    pub(crate) async fn folders(&mut self, comps: &[&str]) -> Result<NodeId, Error> {
        let mut cur = ROOT;
        for name in comps {
            match self.state.lookup(cur, name).await.map_err(terr)? {
                Some(id) => {
                    let r = self
                        .record(id)
                        .await?
                        .ok_or_else(|| Error::Protocol("listed node without record".into()))?;
                    match r.kind {
                        kind::FOLDER => cur = id,
                        kind::MOUNT => {
                            return Err(Error::InvalidArgument(format!(
                                "{name:?} is a mounted space; write through that space"
                            )));
                        }
                        _ => {
                            return Err(Error::InvalidArgument(format!(
                                "{name:?} is not a folder"
                            )));
                        }
                    }
                }
                None => {
                    let node = new_node_id()?;
                    self.push(plain_tree(&TreeOp::Create {
                        node,
                        parent: cur,
                        name: (*name).to_string(),
                        kind: kind::FOLDER,
                    }))
                    .await?;
                    cur = node;
                }
            }
        }
        Ok(cur)
    }

    /// `mkdir -p` (C-3.5): the folder at `path`, created with its parents.
    pub(crate) async fn mkdir(&mut self, path: &str) -> Result<NodeId, Error> {
        let comps = parse_path(path)?;
        self.folders(&comps).await
    }

    /// C-10.1 steps 1–5 for `path`: folders, the file node, the chunked object and the
    /// `version` op, then the metadata ops. Returns the node.
    pub(crate) async fn put(
        &mut self,
        inner: &Inner,
        cell: &SpaceCell,
        path: &str,
        data: impl Into<Data>,
        opts: PutOptions,
    ) -> Result<NodeId, Error> {
        let comps = parse_path(path)?;
        let Some((name, parent_comps)) = comps.split_last() else {
            return Err(Error::InvalidArgument("cannot write the space root".into()));
        };
        for (f, _) in &opts.meta {
            check_field(f)?;
        }
        let parent = self.folders(parent_comps).await?;
        let node = match crate::tree::child_of_kind(&self.state, parent, name, kind::FILE).await? {
            Some(n) => n,
            None => {
                let n = new_node_id()?;
                self.push(plain_tree(&TreeOp::Create {
                    node: n,
                    parent,
                    name: (*name).to_string(),
                    kind: kind::FILE,
                }))
                .await?;
                n
            }
        };
        self.write_version(inner, cell, node, name, data, opts)
            .await?;
        Ok(node)
    }

    /// A new content version of `node` (C-10.1 steps 2–5): parents = the current winner head
    /// (one parent; other heads stay alive, spec 8.2).
    pub(crate) async fn write_version(
        &mut self,
        inner: &Inner,
        cell: &SpaceCell,
        node: NodeId,
        name: &str,
        data: impl Into<Data>,
        opts: PutOptions,
    ) -> Result<VersionId, Error> {
        let rec = self.record(node).await?.ok_or(Error::NotFound)?;
        if rec.deleted || rec.moved_to.is_some() {
            return Err(Error::NotFound);
        }
        if !matches!(rec.kind, kind::FILE | kind::DOCUMENT) {
            return Err(Error::InvalidArgument("only files have content".into()));
        }
        for (f, _) in &opts.meta {
            check_field(f)?;
        }
        let parents: Vec<VersionId> = rec
            .winner()
            .map(|h| VersionId(h.version_id))
            .into_iter()
            .collect();
        let media_type = media_type_of(&opts);
        let mut obj = match data.into() {
            Data::Source(d) => chunk_source(inner, cell, &self.keys.dk, d, &media_type).await?,
            Data::Chunked(o, e) if e == self.keys.epoch => o,
            Data::Chunked(o, _) => rechunk(inner, cell, &self.keys, o, &media_type).await?,
        };
        if let Some(e) = self.debug_edges.take() {
            obj.edges_hash = fsync_chunk::edges_hash(&e);
            obj.edges = e;
        }
        let node_tag = self.node_tag(&node);
        self.uploads.push(UploadJob {
            edges: obj.edges.clone(),
            chunks: obj.order.clone(),
            locality: node_tag.0,
            uploaded: 0,
            edges_done: false,
            edges_hash: obj.edges_hash,
            manifest_id: obj.manifest_id,
        });
        self.pending_bytes += obj.order.iter().map(|c| c.1).sum::<u64>();
        let mtime = opts.mtime_ms.unwrap_or_else(|| inner.now_ms());
        let m = Material {
            version_id: VersionId::default(),
            manifest_id: obj.manifest_id,
            edges_hash: obj.edges_hash,
            fk: obj.fk,
            name: name.to_string(),
            size: obj.size,
            mtime: i64::try_from(mtime).unwrap_or(i64::MAX),
            media_type,
        };
        let v = self.version_op(node, parents, &m).await?;
        for (f, val) in opts.meta {
            self.meta(node, &f, Some(val.to_bytes())).await?;
        }
        Ok(v)
    }

    /// A `version` op (C-10.3) of `m` with `parents`, plus its local record.
    pub(crate) async fn version_op(
        &mut self,
        node: NodeId,
        mut parents: Vec<VersionId>,
        m: &Material,
    ) -> Result<VersionId, Error> {
        parents.sort();
        parents.dedup();
        let node_tag = self.node_tag(&node);
        let version_id = ids::version_id(&node_tag, &m.manifest_id.0, &parents);
        let plain = OpPlain::Version(VersionPlain {
            parents: parents.clone(),
            edges_hash: m.edges_hash,
            version_id,
            manifest_id: m.manifest_id,
        });
        // C-16.1 / Implementation note client-2: fk_wrap is a zero placeholder until
        // signing (C-9.5 step 2).
        let body = PayloadBody::Version(VersionBody {
            name: m.name.clone(),
            size: m.size,
            mtime: m.mtime,
            fk_wrap: [0; fsync_crypto::wrap::SYM_WRAP_LEN],
            node_id: node,
            media_type: m.media_type.clone(),
        });
        let idx = self.ops.len() as u32;
        self.push(PlainOp {
            fk: Some(*m.fk.expose_secret()),
            body: Bytes(body.to_cbor()),
            kind: kind_name(plain.kind()).into(),
            plain: Bytes(plain.to_plain_bytes()),
            node_id: Some(node),
        })
        .await?;
        self.versions.push((
            idx,
            VersionRecord {
                fk: Some(*m.fk.expose_secret()),
                seq: u64::MAX,
                kind: VersionKindRec::Content,
                name: m.name.clone(),
                size: m.size,
                author: self.account,
                device: self.device,
                node_id: node,
                parents,
                moved_to: None,
                mtime_ms: u64::try_from(m.mtime).unwrap_or(0),
                edges_hash: Some(m.edges_hash),
                media_type: m.media_type.clone(),
                version_id,
                manifest_id: Some(m.manifest_id),
            },
        ));
        Ok(version_id)
    }

    /// A `tombstone` op (C-10.3) superseding `parents` (at least one).
    pub(crate) async fn tombstone(
        &mut self,
        node: NodeId,
        mut parents: Vec<VersionId>,
    ) -> Result<VersionId, Error> {
        parents.sort();
        parents.dedup();
        if parents.is_empty() {
            return Err(Error::InvalidArgument("a tombstone needs a head".into()));
        }
        let version_id = ids::version_id(&self.node_tag(&node), &TOMBSTONE_MARKER, &parents);
        let plain = OpPlain::Tombstone(TombstonePlain {
            parents: parents.clone(),
            version_id,
        });
        let body = PayloadBody::Tombstone(TombstoneBody { node_id: node });
        let idx = self.ops.len() as u32;
        self.push(plain_op(&plain, &body, Some(node))).await?;
        self.versions.push((
            idx,
            self.marker_record(node, version_id, parents, VersionKindRec::Tombstone, None),
        ));
        Ok(version_id)
    }

    fn marker_record(
        &self,
        node: NodeId,
        version_id: VersionId,
        parents: Vec<VersionId>,
        kind: VersionKindRec,
        moved_to: Option<SpaceId>,
    ) -> VersionRecord {
        VersionRecord {
            fk: None,
            seq: u64::MAX,
            kind,
            name: String::new(),
            size: 0,
            author: self.account,
            device: self.device,
            node_id: node,
            parents,
            moved_to,
            mtime_ms: 0,
            edges_hash: None,
            media_type: String::new(),
            version_id,
            manifest_id: None,
        }
    }

    /// One `meta` op setting (or removing, `None`) a field (C-3.6).
    pub(crate) async fn meta(
        &mut self,
        node: NodeId,
        field: &str,
        value: Option<Vec<u8>>,
    ) -> Result<(), Error> {
        let mut set = BTreeMap::new();
        set.insert(field.to_string(), value);
        self.push(plain_meta(&MetaOp { node, set })).await
    }

    /// A `tree` op.
    pub(crate) async fn tree(&mut self, op: TreeOp) -> Result<(), Error> {
        self.push(plain_tree(&op)).await
    }

    /// Commits the stage as one intent (C-10.1 step 6): `outbox` intent, `pending_obj` jobs,
    /// local `VersionRecord`s and their `version_idx` rows, in one commit. The caller holds
    /// the space mutex, so provisional positions follow intent order. Returns the intent ID.
    pub(crate) async fn commit(
        self,
        inner: &Inner,
        cell: &SpaceCell,
        label: String,
    ) -> Result<u64, Error> {
        let s = self.space;
        let uploads: Vec<ManifestId> = self.uploads.iter().map(|j| j.manifest_id).collect();
        let jobs = self.uploads;
        let versions = self.versions;
        let state = self.state;
        let next_seq = self.seq + 1;
        let gen0 = self.prov_gen;
        let id = crate::outbox::enqueue(
            inner,
            &s,
            label,
            self.ops,
            uploads,
            self.pending_bytes,
            |intent| {
                let mut b = WriteBatch::default();
                for j in &jobs {
                    put_rec(
                        &mut b,
                        table::PENDING_OBJ,
                        pending_obj_key(&s, &j.manifest_id),
                        j,
                    );
                }
                let seq = local_seq(intent);
                for (idx, v) in &versions {
                    put_rec(
                        &mut b,
                        table::VERSION,
                        version_key(&s, &v.node_id, seq, *idx),
                        v,
                    );
                    b.put(
                        table::VERSION_IDX,
                        version_idx_key(&s, &v.version_id),
                        version_idx_value(&v.node_id, seq, *idx),
                    );
                }
                b
            },
        )
        .await?;
        // C-11.2 without a rebuild per write: the stage's fork already holds the layer plus
        // this intent at the next provisional position, so it becomes the layer, unless the
        // layer changed since the stage forked it (only `enqueue`'s own invalidation may
        // have happened); then the next read rebuilds from the outbox.
        if cell.prov_gen.get() == gen0.wrapping_add(1) {
            *cell.prov.borrow_mut() =
                Some(std::rc::Rc::new(crate::tree::ProvTree { state, next_seq }));
        } else {
            crate::tree::invalidate(cell);
        }
        Ok(id)
    }
}

/// An op from its plain and body.
pub(crate) fn plain_op(plain: &OpPlain, body: &PayloadBody, node: Option<NodeId>) -> PlainOp {
    PlainOp {
        fk: None,
        body: Bytes(body.to_cbor()),
        kind: kind_name(plain.kind()).into(),
        plain: Bytes(plain.to_plain_bytes()),
        node_id: node,
    }
}

/// Metadata field names (C-3.6): non-empty, at most `MAX_FIELD` bytes, `fsync.` reserved.
pub(crate) fn check_field(field: &str) -> Result<(), Error> {
    if field.starts_with("fsync.") {
        return Err(Error::InvalidArgument(
            "metadata fields starting with fsync. are reserved".into(),
        ));
    }
    if field.is_empty() || field.len() > fsync_tree::MAX_FIELD {
        return Err(Error::InvalidArgument("invalid metadata field name".into()));
    }
    Ok(())
}

/// A chunked object (C-10.1 step 3) whose sealed containers are `Pending` blobs.
pub(crate) struct Chunked {
    pub manifest_id: ManifestId,
    pub edges: Vec<ChunkId>,
    pub edges_hash: EdgesHash,
    pub size: u64,
    pub fk: FileKey,
    /// Upload order (C-10.1 step 4): data chunks in edge order, sub-manifests, the root.
    pub order: Vec<JobChunk>,
}

/// C-10.1 step 3: a fresh FK, the selected DK's `SpaceChunking`, the source streamed through
/// `ObjectWriter` with every sealed container written as a `Pending` blob.
pub(crate) async fn chunk_source(
    inner: &Inner,
    cell: &SpaceCell,
    dk: &DedupKey,
    data: PutSource,
    media_type: &str,
) -> Result<Chunked, Error> {
    chunk_stream(inner, cell, dk, data, media_type, None, None).await
}

async fn chunk_stream(
    inner: &Inner,
    cell: &SpaceCell,
    dk: &DedupKey,
    data: PutSource,
    media_type: &str,
    stream: Option<streaming::Stream>,
    tails: Option<&mut PendingTails>,
) -> Result<Chunked, Error> {
    let mut sink = ChunkSink::new(inner, cell, dk)?;
    sink.stream = stream;
    match data {
        PutSource::Bytes(b) => sink.write(&b).await?,
        #[cfg(target_arch = "wasm32")]
        PutSource::Scanned(mut source) => {
            use futures::{FutureExt, StreamExt, stream::FuturesOrdered};
            // Each strict IndexedDB commit can require a disk flush. Start
            // the network probe promptly, then amortize each flush across
            // a bounded group. At most two groups can be queued, including
            // the one we're filling. Each can overshoot by one container.
            let mut writes = FuturesOrdered::new();
            let mut group = Vec::new();
            let mut bytes = 0;
            let budget = match inner.host.stream_window {
                1..=2 => 2 << 20,
                3..=4 => 4 << 20,
                _ => 8 << 20,
            };
            let mut limit = if sink.stream.is_some() {
                2 << 20
            } else {
                budget
            };
            let mut first = Some(cell.obj_chunking.borrow_mut().get(dk).scanner_material());
            let mut pipeline = sink.w.pipeline(source.sealer());
            let mut stored = |group: Vec<fsync_chunk::SealedChunk>| {
                if let Some(stream) = &mut sink.stream {
                    for chunk in group {
                        stream.push(inner, chunk);
                    }
                }
            };
            let tail = loop {
                let block = source.next_block(first.take().as_deref()).await?;
                let cuts = block
                    .candidates
                    .as_deref()
                    .filter(|_| !block.bytes.is_empty());
                let sealed = match cuts {
                    Some(cuts) => pipeline.push(&block.bytes, cuts).await,
                    None => pipeline.flush().await,
                }
                .map_err(chunk_err)?;
                for chunk in sealed {
                    if sink
                        .lens
                        .insert(chunk.id, chunk.container.len() as u64)
                        .is_some()
                    {
                        continue;
                    }
                    bytes += chunk.container.len();
                    group.push(chunk);
                    if bytes >= limit {
                        writes.push_back(store_pending(inner, std::mem::take(&mut group)));
                        bytes = 0;
                        limit = budget;
                    }
                    // Start each write now. Only durable groups are
                    // eligible for early network staging.
                    while let Some(Some(r)) = writes.next().now_or_never() {
                        stored(r?);
                    }
                    if writes.len() >= 2
                        && let Some(r) = writes.next().await
                    {
                        stored(r?);
                    }
                }
                if cuts.is_none() {
                    break block.bytes;
                }
            };
            drop(pipeline);
            if !group.is_empty() {
                writes.push_back(store_pending(inner, group));
            }
            while let Some(r) = writes.next().await {
                stored(r?);
            }
            // A scanner can become unavailable between any two blocks.
            // Continue serially after flushing all earlier containers.
            let mut rest = tail;
            while !rest.is_empty() {
                sink.write(&rest).await?;
                rest = source.next_block(None).await?.bytes;
            }
        }
        PutSource::Reader(mut r) => {
            let mut buf = vec![0u8; READ_BUF];
            loop {
                let n = r.read(&mut buf).await?;
                if n == 0 {
                    break;
                }
                sink.write(&buf[..n]).await?;
            }
        }
    }
    sink.finish(media_type, tails).await
}

/// The writer of [`chunk_source`]: plaintext in, sealed containers out as `Pending` blobs.
struct ChunkSink<'a> {
    inner: &'a Inner,
    fk: FileKey,
    w: ObjectWriter,
    lens: HashMap<ChunkId, u64>,
    stream: Option<streaming::Stream>,
}

impl<'a> ChunkSink<'a> {
    fn new(inner: &'a Inner, cell: &SpaceCell, dk: &DedupKey) -> Result<ChunkSink<'a>, Error> {
        let fk = FileKey::generate()?;
        let chunking = cell.obj_chunking.borrow_mut().get(dk);
        Ok(ChunkSink {
            inner,
            w: ObjectWriter::new(chunking, fk.clone()),
            fk,
            lens: HashMap::new(),
            stream: None,
        })
    }

    fn stored(&mut self, chunk: fsync_chunk::SealedChunk) {
        if let Some(stream) = &mut self.stream {
            stream.push(self.inner, chunk);
        }
    }

    async fn write(&mut self, b: &[u8]) -> Result<(), Error> {
        let mut off = 0;
        while off < b.len() {
            let p = self.w.write(&b[off..]).map_err(chunk_err)?;
            off += p.consumed;
            for chunk in p.sealed {
                if self
                    .lens
                    .insert(chunk.id, chunk.container.len() as u64)
                    .is_some()
                {
                    continue;
                }
                self.inner
                    .db
                    .blob_put(BlobKind::Pending, &chunk.id.0, &chunk.container)
                    .await?;
                self.stored(chunk);
            }
        }
        Ok(())
    }

    async fn finish(
        self,
        media_type: &str,
        tails: Option<&mut PendingTails>,
    ) -> Result<Chunked, Error> {
        let ChunkSink {
            inner,
            fk,
            w,
            mut lens,
            stream: _,
        } = self;
        let f = w.finish(Some(media_type.to_string())).map_err(chunk_err)?;
        let subs: Vec<ChunkId> = match &f.manifest.content {
            Content::Subs(s) => s.iter().map(|r| r.id).collect(),
            _ => Vec::new(),
        };
        for sc in &f.sealed {
            lens.insert(sc.id, sc.container.len() as u64);
        }
        if let Some(tails) = tails {
            tails.append(inner, f.sealed).await?;
        } else {
            store_pending(inner, f.sealed).await?;
        }
        let mut order = Vec::with_capacity(f.edges.len() + 1);
        for c in f.edges.iter().filter(|c| !subs.contains(c)) {
            order.push(JobChunk(*c, lens.get(c).copied().unwrap_or(0)));
        }
        for c in &subs {
            order.push(JobChunk(*c, lens.get(c).copied().unwrap_or(0)));
        }
        let root = ChunkId(f.manifest_id.0);
        order.push(JobChunk(root, lens.get(&root).copied().unwrap_or(0)));
        if order.iter().any(|c| c.1 == 0) {
            return Err(Error::Protocol(
                "chunk writer did not return a container".into(),
            ));
        }
        Ok(Chunked {
            manifest_id: f.manifest_id,
            edges: f.edges,
            edges_hash: f.edges_hash,
            size: f.size,
            fk,
            order,
        })
    }
}

/// Make all containers durable before any intent can reference them.
async fn store_pending(
    inner: &Inner,
    group: Vec<fsync_chunk::SealedChunk>,
) -> Result<Vec<fsync_chunk::SealedChunk>, Error> {
    let values: Vec<_> = group
        .iter()
        .map(|c| BlobWrite {
            id: &c.id.0,
            bytes: &c.container,
        })
        .collect();
    inner
        .db
        .commit_blobs(BlobKind::Pending, &values, WriteBatch::default())
        .await?;
    Ok(group)
}

/// Final chunks and manifests of sibling files can share one disk flush.
/// A selection is staged only after the last group has become durable.
#[derive(Default)]
pub(crate) struct PendingTails {
    group: Vec<fsync_chunk::SealedChunk>,
    bytes: usize,
}

impl PendingTails {
    async fn append(
        &mut self,
        inner: &Inner,
        chunks: Vec<fsync_chunk::SealedChunk>,
    ) -> Result<(), Error> {
        for chunk in chunks {
            let size = chunk.container.len();
            if self.group.len() >= 48 || self.bytes + size > 2 * 1024 * 1024 {
                self.flush(inner).await?;
            }
            self.bytes += size;
            self.group.push(chunk);
        }
        Ok(())
    }

    pub(crate) async fn flush(&mut self, inner: &Inner) -> Result<(), Error> {
        if !self.group.is_empty() {
            store_pending(inner, std::mem::take(&mut self.group)).await?;
            self.bytes = 0;
        }
        Ok(())
    }
}

/// An object chunked under an older epoch, chunked again under `keys` (the epoch changed
/// between [`prechunk`] and staging): its plaintext is read back from the local `Pending`
/// blobs (opened and checked like any read, C-10.4) and the old blobs not reused are
/// deleted.
async fn rechunk(
    inner: &Inner,
    cell: &SpaceCell,
    keys: &EpochKeys,
    old: Chunked,
    media_type: &str,
) -> Result<Chunked, Error> {
    let m = Material {
        version_id: VersionId(old.manifest_id.0),
        manifest_id: old.manifest_id,
        edges_hash: old.edges_hash,
        fk: old.fk.clone(),
        name: String::new(),
        size: old.size,
        mtime: 0,
        media_type: media_type.to_string(),
    };
    let opened = crate::objects::read::open_object(inner, &cell.id, cell.base(), &m).await?;
    let mut r = crate::objects::read::Reader::new(cell.id, cell.base(), opened, (0, old.size));
    let mut plain: Vec<u8> = Vec::new();
    if let Some(b) = r.inline() {
        plain.extend_from_slice(b);
    }
    let mut sink = ChunkSink::new(inner, cell, &keys.dk)?;
    if !plain.is_empty() {
        sink.write(&plain).await?;
    }
    while !r.done() {
        for piece in r.next_group(inner).await? {
            sink.write(&piece).await?;
        }
    }
    let new = sink.finish(media_type, None).await?;
    for c in &old.order {
        if !new.order.iter().any(|n| n.0 == c.0) {
            inner.db.blob_delete(BlobKind::Pending, &c.0.0).await?;
        }
    }
    Ok(new)
}

fn chunk_err(e: fsync_chunk::ChunkError) -> Error {
    match e {
        fsync_chunk::ChunkError::TooLarge => Error::InvalidArgument("object too large".into()),
        other => Error::Protocol(format!("chunker: {other}")),
    }
}

/// Resolves a walk result of a write path to this space (C-11.5: mounts are crossed by the
/// caller with the child's handle).
pub(crate) fn expect_found(w: Walk) -> Result<NodeId, Error> {
    match w {
        Walk::Found(n) => Ok(n),
        Walk::Missing { .. } => Err(Error::NotFound),
        Walk::Mount { .. } => Err(Error::InvalidArgument(
            "the path crosses a mounted space".into(),
        )),
    }
}

#[cfg(test)]
pub(crate) mod tests;
