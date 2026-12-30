//! Version DAG, heads, conflicts and the restore/resolve/delete/undelete builders (client.md
//! C-10.3, C-10.5, spec 8).
//!
//! Version records are written by log verification (C-9.3) into tables 10 and 11, and as
//! local records (seq `u64::MAX`) by staged writes (C-10.1 step 6). Heads come from the
//! provisional layer (C-11.2), so local versions rank above committed ones (C-10.4 step 1).

use fsync_crypto::secret::FileKey;
use fsync_crypto::wrap::sym_unwrap;
use fsync_proto::ids::{AccountId, DeviceId, NodeId, SpaceId, VersionId};
use fsync_proto::op::file_key_ad;
use fsync_tree::{Head, HeadKind, NodeRecord, ROOT, TreeOp, TreeState};

use crate::error::Error;
use crate::inner::Inner;
use crate::keyring::keys::Deriver;
use crate::objects::{Material, Stage};
use crate::store::{
    VersionKindRec, VersionRecord, parse_version_idx_value, table, version_idx_key, version_key,
};
use crate::tree::{ClientPages, terr};
use crate::{VersionInfo, VersionKind};

/// The record of `v` in tables 10/11, if this replica has it.
pub(crate) async fn record_of(
    inner: &Inner,
    s: &SpaceId,
    v: &VersionId,
) -> Result<Option<VersionRecord>, Error> {
    // A receipt can move a staged row to its log position between these
    // two reads. The provisional tree has no wrapped file key to fall back
    // to. Follow the move once, keeping the requested version fixed.
    let key = version_idx_key(s, v);
    let mut previous = None;
    for _ in 0..2 {
        let Some(loc) = inner.db.get(table::VERSION_IDX, &key).await? else {
            break;
        };
        if previous.as_ref() == Some(&loc) {
            break;
        }
        let (node, seq, idx) = parse_version_idx_value(&loc)
            .ok_or_else(|| Error::Store(crate::host::StoreError::Corrupt("version_idx".into())))?;
        if let Some(row) = inner
            .db
            .get_rec::<VersionRecord>(table::VERSION, &version_key(s, &node, seq, idx))
            .await?
            && row.node_id == node
            && row.version_id == *v
        {
            return Ok(Some(row));
        }
        previous = Some(loc);
    }
    Ok(None)
}

/// Every version record of `node` (committed and local), as `(key seq, op index, record)`.
pub(crate) async fn records_of(
    inner: &Inner,
    s: &SpaceId,
    node: &NodeId,
) -> Result<Vec<(u64, u32, VersionRecord)>, Error> {
    let mut prefix = s.0.to_vec();
    prefix.extend_from_slice(&node.0);
    let mut out = Vec::new();
    for (k, v) in inner.db.scan_prefix(table::VERSION, &prefix).await? {
        if k.len() != 16 + 16 + 8 + 4 {
            continue;
        }
        let seq = u64::from_be_bytes(k[32..40].try_into().unwrap_or([0; 8]));
        let idx = u32::from_be_bytes(k[40..44].try_into().unwrap_or([0; 4]));
        let r: VersionRecord = fsync_proto::from_slice(&v)
            .map_err(|e| Error::Store(crate::host::StoreError::Corrupt(format!("version: {e}"))))?;
        out.push((seq, idx, r));
    }
    Ok(out)
}

/// The file key of a head from the tree record (C-10.4 step 1): `sym_unwrap(K_fk(SEK_{fk_epoch},
/// node), head.fk, FileKey{space, fk_epoch, version_id})`.
pub(crate) fn head_fk(
    inner: &Inner,
    s: &SpaceId,
    node: &NodeId,
    h: &Head,
) -> Result<FileKey, Error> {
    let (Some(e), Some(w)) = (h.fk_epoch, h.fk.as_ref()) else {
        return Err(Error::KeyUnavailable);
    };
    let keys = Deriver::new(inner)
        .epoch_keys(s, e)
        .ok_or(Error::KeyUnavailable)?;
    let fk = sym_unwrap(
        &keys.sek.file_key_wrap_key(&node.0),
        w,
        &file_key_ad(s, e, &VersionId(h.version_id)),
    )
    .map_err(|_| Error::KeyUnavailable)?;
    Ok(FileKey::from_slice(&fk[..])?)
}

/// The content of version `v` of `node` (C-10.4 step 1): from its `VersionRecord`, else from
/// the tree head (history behind a checkpoint). Tombstones and moved markers have none.
pub(crate) async fn material(
    inner: &Inner,
    s: &SpaceId,
    state: &TreeState<impl fsync_prolly::PageStore>,
    node: NodeId,
    v: VersionId,
) -> Result<Material, Error> {
    if let Some(r) = record_of(inner, s, &v).await?
        && r.node_id == node
    {
        if r.kind != VersionKindRec::Content {
            return Err(Error::InvalidArgument("that version has no content".into()));
        }
        let (Some(m), Some(eh)) = (r.manifest_id, r.edges_hash) else {
            return Err(Error::Protocol("content version without a manifest".into()));
        };
        let fk = match r.fk {
            Some(fk) => FileKey::from_bytes(fk),
            None => {
                let rec = state.record(node).await.map_err(terr)?;
                let h = rec
                    .as_ref()
                    .and_then(|r| r.heads.iter().find(|h| h.version_id == v.0))
                    .ok_or(Error::KeyUnavailable)?;
                head_fk(inner, s, &node, h)?
            }
        };
        return Ok(Material {
            version_id: v,
            manifest_id: m,
            edges_hash: eh,
            fk,
            name: r.name,
            size: r.size,
            mtime: i64::try_from(r.mtime_ms).unwrap_or(i64::MAX),
            media_type: r.media_type,
        });
    }
    let rec = state
        .record(node)
        .await
        .map_err(terr)?
        .ok_or(Error::NotFound)?;
    let h = rec
        .heads
        .iter()
        .find(|h| h.version_id == v.0)
        .ok_or(Error::NotFound)?;
    head_material(inner, s, &node, &rec, h)
}

/// Material of a tree head (no local record).
fn head_material(
    inner: &Inner,
    s: &SpaceId,
    node: &NodeId,
    rec: &NodeRecord,
    h: &Head,
) -> Result<Material, Error> {
    if h.kind != HeadKind::Version {
        return Err(Error::InvalidArgument("that version has no content".into()));
    }
    let (Some(m), Some(eh)) = (h.manifest_id, h.edges_hash) else {
        return Err(Error::Protocol("content head without a manifest".into()));
    };
    Ok(Material {
        version_id: VersionId(h.version_id),
        manifest_id: fsync_proto::ids::ManifestId(m),
        edges_hash: fsync_proto::ids::EdgesHash(eh),
        fk: head_fk(inner, s, node, h)?,
        name: rec.name.clone().unwrap_or_default(),
        size: h.size.unwrap_or(0),
        mtime: h.mtime.unwrap_or(0),
        media_type: h.media_type.clone().unwrap_or_default(),
    })
}

fn kind_of(r: &VersionRecord) -> VersionKind {
    match r.kind {
        VersionKindRec::Content => VersionKind::Content {
            size: r.size,
            media_type: r.media_type.clone(),
            name: r.name.clone(),
            mtime_ms: r.mtime_ms,
        },
        VersionKindRec::Tombstone => VersionKind::Tombstone,
        VersionKindRec::Moved => VersionKind::Moved {
            to: r.moved_to.unwrap_or_default(),
        },
    }
}

fn info_of(r: &VersionRecord, heads: &[Head]) -> VersionInfo {
    VersionInfo {
        id: r.version_id,
        parents: r.parents.clone(),
        seq: (r.seq != u64::MAX).then_some(r.seq),
        author: r.author,
        device: r.device,
        kind: kind_of(r),
        is_head: heads.iter().any(|h| h.version_id == r.version_id.0),
    }
}

/// A head this replica has no record of (behind a checkpoint): author unknown (zeros).
fn info_of_head(rec: &NodeRecord, h: &Head) -> VersionInfo {
    VersionInfo {
        id: VersionId(h.version_id),
        parents: Vec::new(),
        seq: Some(h.pos.seq),
        author: AccountId::default(),
        device: DeviceId::default(),
        kind: match h.kind {
            HeadKind::Version => VersionKind::Content {
                size: h.size.unwrap_or(0),
                media_type: h.media_type.clone().unwrap_or_default(),
                name: rec.name.clone().unwrap_or_default(),
                mtime_ms: u64::try_from(h.mtime.unwrap_or(0)).unwrap_or(0),
            },
            HeadKind::Tombstone => VersionKind::Tombstone,
            HeadKind::Moved => VersionKind::Moved {
                to: h.dest.unwrap_or_default(),
            },
        },
        is_head: true,
    }
}

/// Point lookup for a version-bound read. A version on another node is
/// not part of this node's history.
pub(crate) async fn at(
    inner: &Inner,
    space: &SpaceId,
    state: &TreeState<ClientPages>,
    node: NodeId,
    id: VersionId,
) -> Result<VersionInfo, Error> {
    if let Some(r) = record_of(inner, space, &id).await?
        && r.node_id == node
    {
        let current = state.record(node).await.map_err(terr)?;
        if current.as_ref().is_some_and(crate::trash::discarded) {
            return Err(Error::VersionGone);
        }
        let heads = current.as_ref().map_or(&[][..], |r| r.heads.as_slice());
        return Ok(info_of(&r, heads));
    }
    // A checkpoint head may lack a version row. Also preserve the
    // distinction between unavailable history and an unknown version.
    let all = versions(inner, space, state, node).await?;
    if let Some(info) = all.iter().find(|x| x.id == id) {
        return Ok(info.clone());
    }
    let first = Deriver::new(inner).first_obtainable(space);
    if first.is_none_or(|f| f > 0) && all.iter().any(|x| x.parents.contains(&id)) {
        return Err(Error::KeyUnavailable);
    }
    Err(Error::NotFound)
}

/// The known version DAG of `node`, newest first (C-3.6 `Node::versions`).
pub(crate) async fn versions(
    inner: &Inner,
    s: &SpaceId,
    state: &TreeState<ClientPages>,
    node: NodeId,
) -> Result<Vec<VersionInfo>, Error> {
    let current = state.record(node).await.map_err(terr)?;
    if current.as_ref().is_some_and(crate::trash::discarded) {
        return Ok(Vec::new());
    }
    let heads = current.as_ref().map_or(&[][..], |r| r.heads.as_slice());
    let mut recs = records_of(inner, s, &node).await?;
    recs.sort_by_key(|r| core::cmp::Reverse((r.0, r.1)));
    let mut out: Vec<VersionInfo> = recs.iter().map(|(_, _, r)| info_of(r, heads)).collect();
    if let Some(rec) = current {
        for h in &rec.heads {
            if !out.iter().any(|v| v.id.0 == h.version_id) {
                out.push(info_of_head(&rec, h));
            }
        }
    }
    Ok(out)
}

/// Current heads, the winner (greatest position, spec 8.2) first (C-3.6 `Node::conflicts`).
pub(crate) async fn heads(
    inner: &Inner,
    s: &SpaceId,
    state: &TreeState<ClientPages>,
    node: NodeId,
) -> Result<Vec<VersionInfo>, Error> {
    let Some(rec) = state.record(node).await.map_err(terr)? else {
        return Err(Error::NotFound);
    };
    let mut hs = rec.heads.clone();
    hs.sort_by_key(|h| core::cmp::Reverse(h.pos));
    let mut out = Vec::with_capacity(hs.len());
    for h in &hs {
        match record_of(inner, s, &VersionId(h.version_id)).await? {
            Some(r) => out.push(info_of(&r, &rec.heads)),
            None => out.push(info_of_head(&rec, h)),
        }
    }
    Ok(out)
}

/// Every current head's ID.
pub(crate) fn head_ids(rec: &NodeRecord) -> Vec<VersionId> {
    rec.heads.iter().map(|h| VersionId(h.version_id)).collect()
}

/// `restore(v)` (C-10.5, spec 8.3): a version op with `parents` = every current head and the
/// content of `v`. Published versions need only a reference.
pub(crate) async fn restore(
    inner: &Inner,
    stage: &mut Stage,
    node: NodeId,
    v: VersionId,
) -> Result<VersionId, Error> {
    let rec = stage.record(node).await?.ok_or(Error::NotFound)?;
    if crate::trash::discarded(&rec) {
        return Err(Error::VersionGone);
    }
    let m = material(inner, &stage.space, &stage.state, node, v).await?;
    stage.restore_version(inner, node, head_ids(&rec), m).await
}

/// `resolve(keep)` (C-10.5): `keep` MUST be a head; restore with `parents` = every head.
pub(crate) async fn resolve(
    inner: &Inner,
    stage: &mut Stage,
    node: NodeId,
    keep: VersionId,
) -> Result<VersionId, Error> {
    let rec = stage.record(node).await?.ok_or(Error::NotFound)?;
    if !rec.heads.iter().any(|h| h.version_id == keep.0) {
        return Err(Error::InvalidArgument(
            "the kept version is not a head".into(),
        ));
    }
    restore(inner, stage, node, keep).await
}

/// `delete()` (C-10.5): a `tombstone` with `parents` = every head (if any), then always a
/// `tree` delete; both carry the node's `node_tag`. One intent with nothing else, so the batch
/// is free while over quota (server.md S-9.5.4).
pub(crate) async fn delete(stage: &mut Stage, node: NodeId) -> Result<(), Error> {
    if node == fsync_tree::ROOT {
        return Err(Error::InvalidArgument(
            "the space root cannot be deleted".into(),
        ));
    }
    let rec = stage.record(node).await?.ok_or(Error::NotFound)?;
    if rec.deleted {
        return Err(Error::InvalidArgument("already deleted".into()));
    }
    let heads = head_ids(&rec);
    if !heads.is_empty() {
        stage.tombstone(node, heads).await?;
    }
    stage.tree(TreeOp::Delete { node }).await
}

/// `undelete()` (C-10.5): `tree` restore; if the head is a tombstone, also a version whose
/// only parent is the tombstone and whose content is the newest content version before it.
pub(crate) async fn undelete(inner: &Inner, stage: &mut Stage, node: NodeId) -> Result<(), Error> {
    restore_from_trash(inner, stage, node, None)
        .await
        .map(|_| ())
}

pub(crate) async fn restore_from_trash(
    inner: &Inner,
    stage: &mut Stage,
    node: NodeId,
    new_name: Option<&str>,
) -> Result<bool, Error> {
    let rec = stage.record(node).await?.ok_or(Error::NotFound)?;
    let orphan = crate::trash::orphan(&stage.state, &rec).await?;
    if !rec.deleted && !orphan {
        return Err(Error::InvalidArgument("not deleted".into()));
    }
    if rec.mount.is_none() && crate::trash::discarded(&rec) {
        return Err(Error::VersionGone);
    }
    if rec.moved_to.is_some() || node == ROOT {
        return Err(Error::InvalidArgument(
            "cannot restore a moved item or space root".into(),
        ));
    }
    let parent = rec.parent.ok_or(Error::NotFound)?;
    let original = rec.name.as_deref().ok_or(Error::NotFound)?;
    let name = new_name.unwrap_or(original);
    // path checks the entire chain, including ancestors promoted to mounts.
    let relocated = stage.state.path(parent).await.map_err(terr)?.is_none();
    let destination = if relocated { ROOT } else { parent };
    crate::directory::check_target(stage, destination, name, None).await?;

    if !orphan {
        stage.tree(TreeOp::Restore { node }).await?;
    }
    if relocated {
        stage
            .tree(TreeOp::Move {
                node,
                parent: ROOT,
                name: (name != original).then(|| name.to_owned()),
            })
            .await?;
    } else if name != original {
        stage
            .tree(TreeOp::Rename {
                node,
                name: name.to_owned(),
            })
            .await?;
    }
    restore_content(inner, stage, node, &rec).await?;
    Ok(relocated)
}

async fn restore_content(
    inner: &Inner,
    stage: &mut Stage,
    node: NodeId,
    rec: &NodeRecord,
) -> Result<(), Error> {
    let Some(w) = rec.winner() else {
        return Ok(());
    };
    if w.kind != HeadKind::Tombstone {
        return Ok(());
    }
    let tomb = VersionId(w.version_id);
    // The newest content version before the tombstone: walk its parents' records.
    let t = record_of(inner, &stage.space, &tomb).await?;
    let mut best: Option<(u64, u32, VersionRecord)> = None;
    let candidates = match &t {
        Some(t) => t.parents.clone(),
        None => Vec::new(),
    };
    for p in candidates {
        let mut cur = Some(p);
        let mut guard = 0;
        while let Some(v) = cur.take() {
            guard += 1;
            if guard > 10_000 {
                break;
            }
            let Some(r) = record_of(inner, &stage.space, &v).await? else {
                break;
            };
            if r.kind == VersionKindRec::Content {
                let key = (r.seq, 0u32);
                if best.as_ref().is_none_or(|b| (b.0, b.1) < key) {
                    best = Some((key.0, key.1, r));
                }
                break;
            }
            cur = r.parents.first().copied();
        }
    }
    let Some((_, _, r)) = best else {
        return Err(Error::VersionGone);
    };
    let m = material(inner, &stage.space, &stage.state, node, r.version_id).await?;
    stage.restore_version(inner, node, vec![tomb], m).await?;
    Ok(())
}
