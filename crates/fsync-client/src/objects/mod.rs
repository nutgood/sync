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
pub(crate) mod read_batch;
pub(crate) mod reservations;
mod staging;
pub(crate) mod streaming;
pub(crate) mod upload;

use staging::{ChunkSink, chunk_stream};
pub(crate) use staging::{PendingTails, Staging, chunk_source, reap, release_pending};

use std::collections::BTreeMap;
use std::rc::Rc;

use fsync_crypto::secret::FileKey;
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
use crate::host::WriteBatch;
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
    Chunked(Chunked, u32, Option<NodeId>),
}

impl From<PutSource> for Data {
    fn from(p: PutSource) -> Data {
        Data::Source(p)
    }
}

/// Only path-based upserts may need a fresh node for the upload locality.
/// Re-resolve at commit. A concurrent create wins over our speculative ID.
pub(crate) enum Destination<'a> {
    Path(&'a str),
    Node(NodeId),
    Stream(NodeId),
}

async fn upload_node(inner: &Inner, cell: &SpaceCell, path: &str) -> Result<Option<NodeId>, Error> {
    let components = parse_path(path)?;
    let (name, parents) = components
        .split_last()
        .ok_or_else(|| Error::InvalidArgument("cannot write the space root".into()))?;
    let tree = crate::tree::prov(inner, cell).await?;
    match crate::tree::walk(&tree.state, parents).await? {
        Walk::Found(parent) => {
            crate::tree::child_of_kind(&tree.state, parent, name, kind::FILE).await
        }
        Walk::Missing { .. } => Ok(None),
        Walk::Mount { .. } => Err(Error::InvalidArgument(
            "cannot cross a mount in one write".into(),
        )),
    }
}

/// C-10.1 step 3 before the space mutex is taken. An open input must
/// never block commits or pulls. Recheck the epoch in the final stage.
pub(crate) async fn prechunk(
    inner: &Inner,
    cell: &SpaceCell,
    data: PutSource,
    opts: &PutOptions,
    dest: Destination<'_>,
    tails: Option<&mut PendingTails>,
) -> Result<Data, Error> {
    for (field, _) in &opts.meta {
        check_field(field)?;
    }
    let mut create = None;
    let plan = streaming::Start::plan(inner, cell, &data, matches!(dest, Destination::Stream(_)));
    let target = match plan {
        None => None,
        Some(start) => {
            let node = match dest {
                Destination::Node(n) | Destination::Stream(n) => n,
                Destination::Path(path) => match upload_node(inner, cell, path).await? {
                    Some(n) => n,
                    None => *create.insert(new_node_id()?),
                },
            };
            Some((start, node))
        }
    };
    let view = cell.view().ok_or(Error::KeyUnavailable)?;
    let e = view.state.current_epoch().ok_or(Error::KeyUnavailable)?;
    let keys = Deriver::new(inner)
        .epoch_keys(&cell.id, e)
        .ok_or(Error::KeyUnavailable)?;
    let stream = target.map(|(start, node)| start.begin(cell, e, keys.stk.node_tag(&node.0)));
    let obj = chunk_stream(
        inner,
        cell,
        &keys.dk,
        data,
        &media_type_of(opts),
        stream,
        tails,
    )
    .await?;
    Ok(Data::Chunked(obj, keys.epoch, create))
}

fn media_type_of(opts: &PutOptions) -> String {
    opts.media_type
        .clone()
        .unwrap_or_else(|| DEFAULT_MEDIA_TYPE.to_string())
}

/// Application objects have no visible file node. Their locality is the
/// same zero tag in the speculative upload and in the durable outbox job.
pub(crate) async fn chunk_object(
    inner: &Inner,
    cell: &SpaceCell,
    dk: &fsync_crypto::secret::DedupKey,
    source: PutSource,
    media: &str,
    early_epoch: Option<u32>,
) -> Result<Chunked, Error> {
    let stream = early_epoch.and_then(|epoch| {
        streaming::Start::plan(inner, cell, &source, false)
            .map(|plan| plan.begin(cell, epoch, [0; 32]))
    });
    chunk_stream(inner, cell, dk, source, media, stream, None).await
}

/// Staged ops of one intent (C-3.7, C-10.1), applied to a fork of the provisional layer.
pub(crate) struct Stage {
    pub space: SpaceId,
    pub state: TreeState<ClientPages>,
    seq: u64,
    pub ops: Vec<PlainOp>,
    pub uploads: Vec<UploadJob>,
    pub holds: Vec<staging::Hold>,
    /// `(op index, record)` of local versions (C-10.1 step 6).
    pub versions: Vec<(u32, VersionRecord)>,
    pub pending_bytes: u64,
    pub discard_base_head: Option<fsync_proto::ids::Head>,
    pub derivative: Option<crate::store::Derivative>,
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
            holds: Vec::new(),
            versions: Vec::new(),
            pending_bytes: 0,
            discard_base_head: None,
            derivative: None,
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
        let data = data.into();
        let parent = self.folders(parent_comps).await?;
        let node = match crate::tree::child_of_kind(&self.state, parent, name, kind::FILE).await? {
            Some(n) => n,
            None => {
                let n = match &data {
                    Data::Chunked(_, _, Some(n)) => *n,
                    _ => new_node_id()?,
                };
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
        self.write_version_after(inner, cell, (node, name), data, opts, None)
            .await
    }

    pub(crate) async fn write_version_after(
        &mut self,
        inner: &Inner,
        cell: &SpaceCell,
        (node, name): (NodeId, &str),
        data: impl Into<Data>,
        opts: PutOptions,
        base: Option<VersionId>,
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
        let parents: Vec<VersionId> = base
            .or_else(|| rec.winner().map(|h| VersionId(h.version_id)))
            .into_iter()
            .collect();
        let media_type = media_type_of(&opts);
        let mut obj = match data.into() {
            Data::Source(d) => chunk_source(inner, cell, &self.keys.dk, d, &media_type).await?,
            Data::Chunked(o, e, _) if e == self.keys.epoch => o,
            Data::Chunked(o, _, _) => rechunk(inner, cell, &self.keys, o, &media_type).await?,
        };
        if let Some(e) = self.debug_edges.take() {
            obj.edges_hash = fsync_chunk::edges_hash(&e);
            obj.edges = e;
        }
        let mtime =
            i64::try_from(opts.mtime_ms.unwrap_or_else(|| inner.now_ms())).unwrap_or(i64::MAX);
        let m = self.stage_upload(node, obj, name.to_string(), mtime, media_type);
        let v = self.version_op(node, parents, &m).await?;
        for (f, val) in opts.meta {
            self.meta(node, &f, Some(val.to_bytes())).await?;
        }
        Ok(v)
    }

    fn stage_upload(
        &mut self,
        node: NodeId,
        obj: Chunked,
        name: String,
        mtime: i64,
        media_type: String,
    ) -> Material {
        self.pending_bytes += obj.order.iter().map(|c| c.1).sum::<u64>();
        self.holds.push(obj.hold);
        self.uploads.push(UploadJob {
            edges: obj.edges,
            chunks: obj.order,
            locality: self.node_tag(&node).0,
            uploaded: 0,
            edges_done: false,
            edges_hash: obj.edges_hash,
            manifest_id: obj.manifest_id,
        });
        Material {
            version_id: VersionId::default(),
            manifest_id: obj.manifest_id,
            edges_hash: obj.edges_hash,
            fk: obj.fk,
            name,
            size: obj.size,
            mtime,
            media_type,
        }
    }

    /// A recovered draft can outlive the upload reservation and its server
    /// manifest. Give the user's explicit restore its own durable job and
    /// fresh manifest. Discarding either intent must leave the other readable.
    pub(crate) async fn restore_version(
        &mut self,
        inner: &Inner,
        node: NodeId,
        parents: Vec<VersionId>,
        mut m: Material,
    ) -> Result<VersionId, Error> {
        if inner
            .db
            .get(
                table::PENDING_OBJ,
                &pending_obj_key(&self.space, &m.manifest_id),
            )
            .await?
            .is_some()
        {
            let cell = inner.space_cell(&self.space).ok_or(Error::NotFound)?;
            let obj = copy_material(inner, &cell, &self.keys, &m).await?;
            m = self.stage_upload(node, obj, m.name, m.mtime, m.media_type);
        }
        self.version_op(node, parents, &m).await
    }

    /// A `version` op (C-10.3) of `m` with `parents`, plus its local record.
    async fn version_op(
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
        let id = crate::outbox::enqueue_guarded(
            inner,
            &s,
            label,
            self.ops,
            uploads,
            self.pending_bytes,
            self.discard_base_head,
            self.derivative,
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
        for mut hold in self.holds {
            hold.committed();
        }
        // C-11.2 without a rebuild per write: the stage's fork already holds the layer plus
        // this intent at the next provisional position, so it becomes the layer, unless the
        // layer changed since the stage forked it (only `enqueue`'s own invalidation may
        // have happened); then the next read rebuilds from the outbox.
        if self.discard_base_head.is_none() && cell.prov_gen.get() == gen0.wrapping_add(1) {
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
    pub hold: staging::Hold,
    pub manifest_id: ManifestId,
    pub edges: Vec<ChunkId>,
    pub edges_hash: EdgesHash,
    pub size: u64,
    pub fk: FileKey,
    /// Upload order (C-10.1 step 4): data chunks in edge order, sub-manifests, the root.
    pub order: Vec<JobChunk>,
}

/// An object chunked under an older epoch, chunked again under `keys` (the epoch changed
/// between [`prechunk`] and staging): its plaintext is read back from the local `Pending`
/// blobs (opened and checked like any read, C-10.4) and the old blobs not reused are
/// deleted.
pub(crate) async fn rechunk(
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
    let new = copy_material(inner, cell, keys, &m).await?;
    drop(old.hold);
    reap(inner).await?;
    Ok(new)
}

/// Stream a local object through the same checked reader and bounded writer
/// as an ordinary put. Data chunks can deduplicate across both jobs.
async fn copy_material(
    inner: &Inner,
    cell: &SpaceCell,
    keys: &EpochKeys,
    m: &Material,
) -> Result<Chunked, Error> {
    let opened = read::open_object(inner, &cell.id, cell.base(), m).await?;
    let mut r = read::Reader::new(cell.id, cell.base(), opened, (0, m.size));
    let mut sink = ChunkSink::new(inner, cell, &keys.dk, None)?;
    if let Some(bytes) = r.inline() {
        sink.write(bytes).await?;
    }
    while !r.done() {
        for piece in r.next_group(inner).await? {
            sink.write(&piece).await?;
        }
    }
    sink.finish(&m.media_type, None).await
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
mod repair_tests;
#[cfg(test)]
pub(crate) mod tests;
