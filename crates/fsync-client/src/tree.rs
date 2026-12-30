//! Tree integration (client.md C-11): the client's Prolly page store (C-11.1), the
//! verified tree with its persisted overlay (C-11.2), the provisional layer (outbox intents
//! applied over the verified tree, C-11.2), paths (C-11.3), space names (C-11.4) and mount
//! routing (C-11.5).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::rc::{Rc, Weak};

use fsync_prolly::{PARAMS_V1, PageCache, PageStore, Reader, StoreError as PageError};
use fsync_proto::api::{ChunkRead, ReadChunk, ReadRequest};
use fsync_proto::codec::{Decoder, from_seq};
use fsync_proto::ids::{ChunkId, ManifestId, NodeId, SpaceId};
use fsync_proto::op::{OpPlain, PayloadBody};
use fsync_tree::{
    HeadKind, Input, MountInput, OpPos, Overlay, StateParts, TreeState, VersionInput, payload,
    tree_keys,
};

use crate::config::PAGE_CACHE_BYTES;
use crate::error::Error;
use crate::host::{BlobKind, WriteBatch};
use crate::inner::{Inner, SpaceCell, SpaceState};
use crate::keyring::keys::EpochKeys;
use crate::store::{
    OpPosRecord, PlainOp, SpaceRecord, decode_overlay_value, encode_overlay_value, table,
    tree_overlay_key,
};

/// C-11.1: `Page` blob, else `Cache` blob, else one `chunks/read` via the parent page or
/// `CheckpointRoot`; fetched pages are stored as `Cache`. Returns ciphertext; the tree
/// crate opens and checks it.
pub(crate) struct ClientPages {
    inner: Weak<Inner>,
    space: SpaceId,
    scope: Option<fsync_chunk::plaintext::Plaintext>,
}

pub(crate) fn page_error(e: Error) -> PageError {
    PageError::Backend(Box::new(e))
}

/// A page or checkpoint root kept outside the evictable cache.
pub(crate) enum Local {
    Intact(Vec<u8>),
    Absent,
    /// Unreadable, or not the bytes its ID stands for.
    Damaged,
}

pub(crate) async fn local_page(
    inner: &Inner,
    id: &ChunkId,
) -> Result<Local, crate::host::StoreError> {
    match inner.db.blob_get(BlobKind::Page, &id.0).await {
        Ok(Some(v)) if fsync_chunk::chunk_id(&v) == *id => Ok(Local::Intact(v)),
        Ok(None) => Ok(Local::Absent),
        Ok(Some(_)) => Ok(Local::Damaged),
        Err(e) if e.unreadable() => Ok(Local::Damaged),
        Err(e) => Err(e),
    }
}

/// Store a verified copy of a damaged page. Never delete one without a copy
/// in hand: it may still be waiting for a checkpoint upload. Best effort, as
/// the caller can go on with the copy it has.
pub(crate) async fn replace_page(inner: &Inner, id: &ChunkId, bytes: &[u8]) -> bool {
    // Hosts skip a write if the blob exists.
    inner.db.blob_delete(BlobKind::Page, &id.0).await.is_ok()
        && inner
            .db
            .blob_put(BlobKind::Page, &id.0, bytes)
            .await
            .is_ok()
}

impl ClientPages {
    pub(crate) fn new(inner: &Inner, space: SpaceId, mode: fsync_proto::Confidentiality) -> Self {
        ClientPages {
            inner: inner.me.clone(),
            space,
            scope: fsync_chunk::plaintext::Plaintext::scope(mode, space),
        }
    }

    /// The client, while it is open.
    pub(crate) fn inner(&self) -> Option<Rc<Inner>> {
        self.inner.upgrade()
    }
}

impl PageStore for ClientPages {
    fn plaintext_scope(&self) -> Option<fsync_chunk::plaintext::Plaintext> {
        self.scope
    }

    async fn get_pages(&self, via: &ChunkId, ids: &[ChunkId]) -> Result<Vec<Vec<u8>>, PageError> {
        let inner = self
            .inner
            .upgrade()
            .ok_or_else(|| PageError::Transport("client closed".into()))?;
        let terr = |e: crate::host::StoreError| page_error(e.into());
        let mut out: Vec<Option<Vec<u8>>> = Vec::with_capacity(ids.len());
        let mut missing = Vec::new();
        let mut damaged = BTreeSet::new();
        for id in ids {
            let mut v = match local_page(&inner, id).await.map_err(terr)? {
                Local::Intact(v) => Some(v),
                Local::Absent => None,
                Local::Damaged => {
                    damaged.insert(*id);
                    None
                }
            };
            if v.is_none() {
                v = crate::objects::cache::get_intact(&inner, &id.0)
                    .await
                    .map_err(page_error)?;
                if let Some(v) = &v
                    && damaged.contains(id)
                {
                    replace_page(&inner, id, v).await;
                }
            }
            if v.is_none() {
                missing.push(*id);
            }
            out.push(v);
        }
        if !missing.is_empty() {
            let base = inner
                .space_cell(&self.space)
                .and_then(|c| c.page_fetch_base());
            let req = ReadRequest {
                manifest_id: ManifestId(via.0),
                via: None,
                chunks: missing
                    .iter()
                    .map(|c| ReadChunk {
                        chunk_id: *c,
                        first_segment: None,
                        last_segment: None,
                    })
                    .collect(),
            };
            let body = inner
                .api
                .chunks_read(&self.space, &req, base)
                .await
                .map_err(|e| match e {
                    Error::Server { ref code, .. } if *code == fsync_proto::ErrorCode::NotFound => {
                        PageError::NotFound(missing[0])
                    }
                    other => page_error(other),
                })?;
            let mut got: HashMap<ChunkId, Vec<u8>> = HashMap::new();
            for r in from_seq::<ChunkRead>(&body) {
                let r = r.map_err(|e| PageError::Transport(format!("chunks/read: {e}")))?;
                got.insert(r.chunk_id, r.ciphertext.0);
            }
            for (slot, id) in out.iter_mut().zip(ids) {
                if slot.is_none() {
                    let v = got.remove(id).ok_or(PageError::NotFound(*id))?;
                    // Pages are opened (ID, tags) by the tree crate before use; a chunk
                    // whose ID does not match is never cached.
                    if fsync_chunk::chunk_id(&v) != *id {
                        return Err(PageError::Transport("chunks/read: wrong page".into()));
                    }
                    if !(damaged.contains(id) && replace_page(&inner, id, &v).await) {
                        crate::objects::cache::put_optional(&inner, &id.0, &v)
                            .await
                            .map_err(page_error)?;
                    }
                    *slot = Some(v);
                }
            }
        }
        out.into_iter()
            .zip(ids)
            .map(|(v, id)| v.ok_or(PageError::NotFound(*id)))
            .collect()
    }
}

/// The verified tree of a space (C-11.2).
pub(crate) struct VerifiedTree {
    pub state: TreeState<ClientPages>,
}

impl VerifiedTree {
    /// Overlay rows changed since the last call, as table 19 writes (C-5.3 item 2).
    pub(crate) fn persist_dirty(&mut self, space: &SpaceId, b: &mut WriteBatch) {
        for (k, v) in self.state.take_dirty() {
            b.put(
                table::TREE_OVERLAY,
                tree_overlay_key(space, &k),
                encode_overlay_value(v.as_deref()),
            );
        }
    }

    /// The last applied position as stored in `SpaceRecord.tree_last`.
    pub(crate) fn last_record(&self) -> Option<OpPosRecord> {
        self.state.last_applied().map(|p| OpPosRecord(p.seq, p.idx))
    }

    pub(crate) fn pending_docs(&self) -> Vec<NodeId> {
        self.state.pending_documents().iter().copied().collect()
    }
}

/// Loads (or initializes) the verified tree of a space from `SpaceRecord.tree_base`, table
/// 19 and `tree_last` (C-11.2). `keys` supplies STK (any epoch's; STK never rotates).
pub(crate) async fn load_tree(
    inner: &Inner,
    space: &SpaceId,
    rec: &SpaceRecord,
    keys: &EpochKeys,
) -> Result<VerifiedTree, Error> {
    let store = ClientPages::new(inner, *space, keys.confidentiality);
    let tk = tree_keys(&keys.stk);
    let cache = PageCache::new(PAGE_CACHE_BYTES);
    let rows = inner.db.scan_prefix(table::TREE_OVERLAY, &space.0).await?;
    if rows.is_empty() && rec.tree_last.is_none() && rec.tree_base.is_none() {
        return Ok(VerifiedTree {
            state: TreeState::initial(store, tk, cache),
        });
    }
    let mut overlay = BTreeMap::new();
    for (k, v) in rows {
        let key = k[16..].to_vec();
        let val = decode_overlay_value(&v)
            .map_err(|e| Error::Store(crate::host::StoreError::Corrupt(format!("overlay: {e}"))))?;
        overlay.insert(key, val);
    }
    let parts = StateParts {
        base_pos: None,
        overlay: Overlay(overlay),
        last: rec.tree_last.map(|p| OpPos { seq: p.0, idx: p.1 }),
        pending_documents: rec.pending_docs.iter().copied().collect::<BTreeSet<_>>(),
    };
    if let Some(base) = &rec.tree_base {
        // C-12.3: the checkpoint base, read through its `CheckpointRoot`.
        return crate::checkpoint::load_base(inner, space, base, parts).await;
    }
    let reader = Reader::empty(store, tk, PARAMS_V1, cache);
    let state = TreeState::from_parts(reader, parts)
        .map_err(|e| Error::Store(crate::host::StoreError::Corrupt(format!("tree: {e}"))))?;
    Ok(VerifiedTree { state })
}

/// Reads a text metadata field of the space root from the verified tree (C-11.4
/// `fsync.space.name`). Values are deterministic CBOR (C-3.5 `MetaValue`).
pub(crate) async fn root_meta_text(
    tree: &VerifiedTree,
    field: &str,
) -> Result<Option<String>, Error> {
    let rec = tree
        .state
        .record(fsync_tree::ROOT)
        .await
        .map_err(|e| Error::Protocol(format!("tree: {e}")))?;
    let Some(rec) = rec else {
        return Ok(None);
    };
    let Some(v) = rec.meta.get(field) else {
        return Ok(None);
    };
    Ok(match crate::meta::MetaValue::decode_bytes(v) {
        Some(crate::meta::MetaValue::Text(t)) => Some(t),
        _ => None,
    })
}

// ------------------------------------------------------------------ provisional layer (C-11.2)

/// The provisional layer (C-11.2): a fork of the verified tree with every outbox intent's
/// ops applied in intent order at `OpPos { seq: space.seq + k, idx }` for the k-th intent.
/// Reads, path resolution, `versions`, `conflicts` and `list` use it.
pub(crate) struct ProvTree {
    pub state: TreeState<ClientPages>,
    /// The provisional seq a new (staged) intent would get.
    pub next_seq: u64,
}

/// The reducer input of one of this client's own plaintext ops (C-11.2), or `None` for ops
/// without a visible tree effect here (`rewrap`, `objection`, ...). The `fk` of a local
/// version is not wrapped yet (C-9.5), so its head carries none; reads take the file key
/// from the local `VersionRecord` (C-10.4 step 1).
pub(crate) fn plain_input(op: &PlainOp) -> Option<Input> {
    let kind = crate::log::build::parse_kind(&op.kind)?;
    let plain = OpPlain::from_plain_bytes(kind, &op.plain).ok()?;
    let mut d = Decoder::new(&op.body);
    let body = PayloadBody::decode_kind(kind, &mut d).ok()?;
    d.finish().ok()?;
    match (plain, body) {
        (OpPlain::Tree, PayloadBody::Tree(raw)) => {
            payload::decode_tree(raw.as_bytes()).ok().map(Input::Tree)
        }
        (OpPlain::Meta, PayloadBody::Meta(raw)) => {
            payload::decode_meta(raw.as_bytes()).ok().map(Input::Meta)
        }
        (OpPlain::Doc, body @ PayloadBody::Doc(_)) => {
            let header = crate::log::build::header(kind, op.node_id);
            Some(Input::Doc(fsync_tree::DocInput {
                node: header.doc_id?,
                payload: fsync_proto::op::payload_bytes(&header, &body),
                engine: header.engine,
                engine_version: header.engine_version,
            }))
        }
        (OpPlain::Version(p), PayloadBody::Version(b)) => Some(Input::Version(VersionInput {
            node: b.node_id,
            version_id: p.version_id.0,
            parents: p.parents.iter().map(|x| x.0).collect(),
            kind: HeadKind::Version,
            manifest_id: Some(p.manifest_id.0),
            edges_hash: Some(p.edges_hash.0),
            fk_epoch: None,
            fk: None,
            size: Some(b.size),
            mtime: Some(b.mtime),
            media_type: Some(b.media_type),
            dest: None,
        })),
        (OpPlain::Tombstone(p), PayloadBody::Tombstone(b)) => Some(Input::Version(marker_input(
            b.node_id,
            p.version_id.0,
            &p.parents,
            HeadKind::Tombstone,
            None,
        ))),
        (OpPlain::Moved(p), PayloadBody::Moved(b)) => Some(Input::Version(marker_input(
            b.node_id,
            p.version_id.0,
            &p.parents,
            HeadKind::Moved,
            Some(b.dest_space),
        ))),
        (OpPlain::Mount(_), PayloadBody::Mount(b)) => Some(Input::Mount(MountInput {
            node: b.node_id,
            parent: b.parent,
            name: b.name,
            space: b.child_space,
        })),
        _ => None,
    }
}

fn marker_input(
    node: NodeId,
    version_id: [u8; 32],
    parents: &[fsync_proto::ids::VersionId],
    kind: HeadKind,
    dest: Option<SpaceId>,
) -> VersionInput {
    VersionInput {
        node,
        version_id,
        parents: parents.iter().map(|x| x.0).collect(),
        kind,
        manifest_id: None,
        edges_hash: None,
        fk_epoch: None,
        fk: None,
        size: None,
        mtime: None,
        media_type: None,
        dest,
    }
}

fn tree_err(e: fsync_tree::TreeError) -> Error {
    match e {
        fsync_tree::TreeError::Prolly(fsync_prolly::ProllyError::Store(PageError::NotFound(_))) => {
            Error::VersionGone
        }
        fsync_tree::TreeError::Prolly(fsync_prolly::ProllyError::Store(PageError::Backend(
            source,
        ))) => match source.downcast::<Error>() {
            Ok(e) => *e,
            Err(e) => Error::Protocol(format!("tree backend: {e}")),
        },
        other => Error::Protocol(format!("tree: {other}")),
    }
}

/// Maps a tree error (C-11).
pub(crate) fn terr(e: fsync_tree::TreeError) -> Error {
    tree_err(e)
}

/// Builds the provisional layer from the verified tree and the outbox (C-11.2). Called with
/// the space mutex held; `None` when no epoch key is obtainable yet.
pub(crate) async fn build_prov(
    inner: &Inner,
    cell: &SpaceCell,
    st: &mut SpaceState,
) -> Result<Option<Rc<ProvTree>>, Error> {
    if !crate::log::ensure_tree(inner, cell, st).await? {
        return Ok(None);
    }
    let Some(t) = st.tree.as_ref() else {
        return Ok(None);
    };
    let mut state = t.state.fork();
    let rec = cell.rec();
    let floor = t
        .state
        .last_applied()
        .max(t.state.base_pos())
        .map(|p| p.seq)
        .unwrap_or(0);
    let mut seq = rec.seq.max(floor);
    for intent in crate::outbox::active_intents(inner, &cell.id).await? {
        seq += 1;
        for (i, op) in intent.ops.iter().enumerate() {
            if let Some(input) = plain_input(op) {
                // Ops without effect (spec 7.1) leave the layer unchanged.
                state
                    .apply(OpPos { seq, idx: i as u32 }, input)
                    .await
                    .map_err(tree_err)?;
            }
        }
    }
    let p = Rc::new(ProvTree {
        state,
        next_seq: seq + 1,
    });
    *cell.prov.borrow_mut() = Some(p.clone());
    Ok(Some(p))
}

/// Drops the cached provisional layer; the next read rebuilds it (after a verified commit,
/// a new or cancelled intent, a rebase).
pub(crate) fn invalidate(cell: &SpaceCell) {
    *cell.prov.borrow_mut() = None;
    cell.prov_gen.set(cell.prov_gen.get().wrapping_add(1));
    cell.views.invalidate();
}

/// The last committed provisional layer, built (under the space mutex) if there is none.
pub(crate) async fn prov(inner: &Inner, cell: &SpaceCell) -> Result<Rc<ProvTree>, Error> {
    cell.check_engine()?;
    if let Some(p) = cell.prov.borrow().clone() {
        return Ok(p);
    }
    let mut st = cell.state.lock().await;
    prov_locked(inner, cell, &mut st).await
}

/// As [`prov`] for callers already holding the space mutex.
pub(crate) async fn prov_locked(
    inner: &Inner,
    cell: &SpaceCell,
    st: &mut SpaceState,
) -> Result<Rc<ProvTree>, Error> {
    cell.check_engine()?;
    // An interrupted fold takes the verified tree out of memory until
    // its group is durable. Readers that need both layers must reload
    // that last good tree even if the old provisional copy is cached.
    if st.tree.is_some()
        && let Some(p) = cell.prov.borrow().clone()
    {
        return Ok(p);
    }
    build_prov(inner, cell, st)
        .await?
        .ok_or(Error::KeyUnavailable)
}

// ------------------------------------------------------------------ paths (C-11.3)

/// Parses a path (C-11.3): UTF-8, starts with `/`, `/`-separated, no empty component, no
/// `.` or `..`, no NUL; `"/"` is the root (no components). Names compare byte for byte.
pub(crate) fn parse_path(path: &str) -> Result<Vec<&str>, Error> {
    let bad = |m: &str| Error::InvalidArgument(format!("invalid path {path:?}: {m}"));
    let rest = path
        .strip_prefix('/')
        .ok_or_else(|| bad("must start with /"))?;
    if rest.is_empty() {
        return Ok(Vec::new());
    }
    let comps: Vec<&str> = rest.split('/').collect();
    for c in &comps {
        if c.is_empty() {
            return Err(bad("empty component"));
        }
        if *c == "." || *c == ".." {
            return Err(bad("`.` and `..` are not allowed"));
        }
        if c.as_bytes().contains(&0) {
            return Err(bad("NUL in a name"));
        }
        if !fsync_tree::keys::valid_name(c) {
            return Err(bad("invalid name"));
        }
    }
    Ok(comps)
}

/// Where a path walk stopped.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Walk {
    /// Every component resolved; the final node.
    Found(NodeId),
    /// Component `at` is missing under `parent`.
    Missing { parent: NodeId, at: usize },
    /// Component `at - 1` is a mount node of `child`; the rest continues in the child space.
    Mount {
        node: NodeId,
        child: SpaceId,
        at: usize,
    },
}

/// Resolves `comps` from ROOT (C-11.3): each component is the listed (non-deleted) child
/// with that exact name, the lowest `node_id` among duplicates (`TreeState::lookup`).
/// Stops at a mount node (C-11.5).
pub(crate) async fn walk(state: &TreeState<ClientPages>, comps: &[&str]) -> Result<Walk, Error> {
    let mut cur = fsync_tree::ROOT;
    for (i, name) in comps.iter().enumerate() {
        match state.lookup(cur, name).await.map_err(tree_err)? {
            None => return Ok(Walk::Missing { parent: cur, at: i }),
            Some(id) => cur = id,
        }
        let r = state
            .record(cur)
            .await
            .map_err(tree_err)?
            .ok_or_else(|| Error::Protocol("listed node without record".into()))?;
        if r.kind == fsync_tree::kind::MOUNT
            && let Some(child) = r.mount
        {
            return Ok(Walk::Mount {
                node: cur,
                child,
                at: i + 1,
            });
        }
    }
    Ok(Walk::Found(cur))
}

/// The first listed child of `parent` named `name` whose kind is `kind` (lowest `node_id`).
pub(crate) async fn child_of_kind(
    state: &TreeState<ClientPages>,
    parent: NodeId,
    name: &str,
    kind: u64,
) -> Result<Option<NodeId>, Error> {
    let Some(first) = state.lookup(parent, name).await.map_err(tree_err)? else {
        return Ok(None);
    };
    let mut cand = first;
    loop {
        let r = state.record(cand).await.map_err(tree_err)?;
        if r.as_ref().is_some_and(|r| r.kind == kind) {
            return Ok(Some(cand));
        }
        let next = state
            .children(parent, Some((name, cand)), 1)
            .await
            .map_err(tree_err)?;
        match next.first() {
            Some((n, id)) if n == name => cand = *id,
            _ => return Ok(None),
        }
    }
}

// A walk keeps at most one batch of decoded records in addition to its
// output. Empty listing seeks need only their 17-byte prefixes, so we
// can share reads across more parents without holding more records.
const RECORD_BATCH: usize = 512;
const LISTING_BATCH: usize = 1024;

/// Read a page of names and their records together. The provisional tree is
/// immutable for the walk, so every name must point to the same live child.
pub(crate) async fn visit_children(
    state: &TreeState<ClientPages>,
    parent: NodeId,
    after: Option<(&str, NodeId)>,
    mut remaining: usize,
    mut visit: impl FnMut(String, NodeId, fsync_tree::NodeRecord),
) -> Result<(), Error> {
    let mut cursor = after.map(|(name, id)| (name.to_owned(), id));
    while remaining > 0 {
        let count = remaining.min(RECORD_BATCH);
        let rows = state
            .children(
                parent,
                cursor.as_ref().map(|(n, id)| (n.as_str(), *id)),
                count,
            )
            .await
            .map_err(tree_err)?;
        if rows.is_empty() {
            break;
        }
        remaining -= rows.len();
        let done = rows.len() < count || remaining == 0;
        if !done {
            cursor = rows.last().cloned();
        }
        let ids: Vec<_> = rows.iter().map(|(_, id)| *id).collect();
        let records = state.records_by_id(&ids).await.map_err(tree_err)?;
        for ((name, id), record) in rows.into_iter().zip(records) {
            let record = record.ok_or(Error::NotFound)?;
            if record.parent != Some(parent)
                || record.name.as_deref() != Some(name.as_str())
                || record.deleted
                || record.moved_to.is_some()
            {
                return Err(Error::Protocol("directory and node record disagree".into()));
            }
            visit(name, id, record);
        }
        if done {
            break;
        }
    }
    Ok(())
}

/// A listing starts at a key that no entry can equal. Looking up several
/// such keys together warms the first page of each range, even for empty
/// folders. The normal scan still merges the overlay and checks the entries.
async fn prefetch_listings<S: PageStore>(
    state: &TreeState<S>,
    parents: impl Iterator<Item = NodeId>,
) -> Result<(), Error> {
    let prefixes: Vec<_> = parents.map(fsync_tree::keys::listing_prefix).collect();
    if prefixes.len() > 1 {
        state
            .reader()
            .get_many(&prefixes)
            .await
            .map_err(|e| tree_err(e.into()))?;
    }
    Ok(())
}

/// Fetch a bounded prefix of a breadth-first queue, in order. Offline
/// selections and Trash descend into folders only. Only keep one batch of
/// records in memory, even when a single folder has thousands of children.
pub(crate) async fn walk_records<S: PageStore>(
    state: &TreeState<S>,
    queue: impl Iterator<Item = NodeId>,
) -> Result<Vec<Option<fsync_tree::NodeRecord>>, Error> {
    let ids: Vec<_> = queue.take(RECORD_BATCH).collect();
    let records = state.records_by_id(&ids).await.map_err(tree_err)?;
    let folders = ids.into_iter().zip(&records).filter_map(|(id, rec)| {
        let rec = rec.as_ref()?;
        (rec.kind == fsync_tree::kind::FOLDER && rec.mount.is_none()).then_some(id)
    });
    prefetch_listings(state, folders).await?;
    Ok(records)
}

/// Every live node below (and excluding) `root`, parents before children.
pub(crate) async fn live_descendants(
    state: &TreeState<ClientPages>,
    root: NodeId,
) -> Result<Vec<(NodeId, fsync_tree::NodeRecord)>, Error> {
    let mut out = Vec::new();
    let mut queue = std::collections::VecDeque::from([root]);
    while !queue.is_empty() {
        let parents: Vec<_> = queue.drain(..queue.len().min(LISTING_BATCH)).collect();
        prefetch_listings(state, parents.iter().copied()).await?;
        for parent in parents {
            visit_children(state, parent, None, usize::MAX, |_, id, record| {
                // Only a mount stops traversal. The reducer can list children
                // under opaque kinds and even under files (PT-7.2).
                if record.kind != fsync_tree::kind::MOUNT {
                    queue.push_back(id);
                }
                out.push((id, record));
            })
            .await?;
        }
    }
    Ok(out)
}

/// The kind of a record as the API shows it (C-3.5).
pub(crate) fn node_kind(k: u64) -> crate::NodeKind {
    match k {
        fsync_tree::kind::FOLDER => crate::NodeKind::Folder,
        fsync_tree::kind::FILE => crate::NodeKind::File,
        fsync_tree::kind::DOCUMENT => crate::NodeKind::Document,
        fsync_tree::kind::MOUNT => crate::NodeKind::Mount,
        other => crate::NodeKind::Other(other),
    }
}

/// The path of a node (C-11.3): `None` if unknown or effectively deleted.
pub(crate) async fn path_of(
    state: &TreeState<ClientPages>,
    id: NodeId,
) -> Result<Option<String>, Error> {
    Ok(state
        .path(id)
        .await
        .map_err(tree_err)?
        .map(|names| format!("/{}", names.join("/"))))
}
