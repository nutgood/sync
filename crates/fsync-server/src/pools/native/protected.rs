//! Native E2EE is a read-only projection of sealed containers. A member
//! supplies the opaque live set because folder tombstones are encrypted.
//! References are revalidated on the server and cannot cross spaces.
use super::*;
use crate::domain::manifests;
use fsync_proto::{
    ids::{Head, ManifestId, NodeTag, VersionId},
    native::{Inventory, MAGIC, PAGE},
};
use std::io::{Seek, Write};
use tree::{Blocked, Checked, Digest, Failure, Revision, Staged, Tree};
use work::Lease;

pub(super) const INDEX: &[u8] = b"native/index/1/";
pub(super) const ITEM: &[u8] = b"native/opaque/1/";

#[derive(Serialize, Deserialize)]
struct Index {
    seq: u64,
    head: Head,
    after: Option<NodeTag>,
    complete: bool,
}

#[derive(Serialize, Deserialize, Clone)]
struct Published {
    version: VersionId,
    external: Revision,
    digest: Digest,
}

#[derive(Serialize, Deserialize, Clone)]
struct Pending {
    version: VersionId,
    digest: Digest,
}

#[derive(Serialize, Deserialize)]
struct Item {
    tag: NodeTag,
    seq: u64,
    version: VersionId,
    manifest: ManifestId,
    issued: Option<Published>,
    /// An interrupted conditional write leaves either issued or pending
    /// on disk. An inventory only changes the desired version.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending: Option<Pending>,
}

impl Item {
    fn recognized(&self, digest: &Digest) -> Checked<VersionId> {
        self.issued
            .as_ref()
            .filter(|p| &p.digest == digest)
            .map(|p| p.version)
            .or_else(|| {
                self.pending
                    .as_ref()
                    .filter(|p| &p.digest == digest)
                    .map(|p| p.version)
            })
            .ok_or(Failure::Protection)
    }
}

pub(crate) fn requested(
    tx: &mut (impl ReadTx + ?Sized),
    auth: &SpaceAuth,
    head: &t::HeadRow,
) -> Result<Option<u64>, StoreError> {
    if auth.space.confidentiality != Confidentiality::E2ee
        || !matches!(auth.role.as_str(), "owner" | "admin" | "writer")
        || layout(tx, &auth.space_id)? != Layout::Native
    {
        return Ok(None);
    }
    if get::<Index>(tx, INDEX, &auth.space_id)?
        .is_some_and(|index| index.seq == head.seq && index.head.0 == head.head && index.complete)
    {
        return Ok(None);
    }
    Ok(Some(head.seq))
}

fn key(space: &Space, tag: &NodeTag) -> Vec<u8> {
    [space.as_slice(), &tag.0].concat()
}

pub(crate) async fn accept(
    st: &AppState,
    principal: Principal,
    space: Space,
    page: Inventory,
) -> ApiResult<bool> {
    if page.files.len() > PAGE
        || (!page.complete && page.files.len() != PAGE)
        || page.files.windows(2).any(|w| w[0].tag >= w[1].tag)
        || page
            .after
            .is_some_and(|after| page.files.first().is_none_or(|f| f.tag <= after))
    {
        return Err(ApiError::invalid(
            "expected a page of distinct sorted file tags",
        ));
    }
    let ctx = st.clone();
    let now = st.now_ms();
    let complete = page.complete;
    let accepted = run_write(st.meta.clone(), move |tx| {
        let auth = authorize_space(
            &ctx.chains,
            tx,
            &principal,
            space,
            Need::Write,
            ctx.now_ms(),
        )?;
        if auth.space.confidentiality != Confidentiality::E2ee
            || layout(tx, &space)? != Layout::Native
        {
            return Err(ApiError::invalid("expected an encrypted native space"));
        }
        let current = auth.head.ok_or_else(ApiError::not_found)?;
        if current.seq != page.seq || current.head != page.head.0 {
            return Ok(false);
        }
        let mut index = get::<Index>(tx, INDEX, &space)?
            .filter(|i| i.seq == page.seq && i.head == page.head)
            .unwrap_or(Index {
                seq: page.seq,
                head: page.head,
                after: None,
                complete: false,
            });
        if index.complete {
            return Ok(true);
        }
        let through = page.files.last().map(|f| f.tag);
        if index.after != page.after {
            // Receipt lost or another device sent the identical sorted prefix.
            return Ok(through.is_some() && through <= index.after);
        }
        tx.prefetch(&mut page.files.iter().map(|f| {
            (
                Table::VersionId,
                t::version_id::key(&space, &f.tag.0, &f.version.0),
            )
        }))?;
        let refs = page
            .files
            .iter()
            .map(|f| {
                let pos = t::version_id::T
                    .get(tx, &t::version_id::key(&space, &f.tag.0, &f.version.0))?
                    .ok_or_else(|| ApiError::invalid("version outside this space"))?;
                Ok::<_, ApiError>((f, t::version::key(&space, &f.tag.0, pos.seq, pos.op)))
            })
            .collect::<ApiResult<Vec<_>>>()?;
        tx.prefetch(&mut refs.iter().map(|(_, k)| (Table::Version, k.clone())))?;
        for (file, k) in refs {
            let manifest = t::version::T
                .get(tx, &k)?
                .filter(|v| v.kind == "version" && !v.superseded && v.version_id == file.version.0)
                .and_then(|v| v.manifest_id)
                .ok_or_else(|| ApiError::invalid("inventory version is not a current file"))?;
            let id = key(&space, &file.tag);
            let (issued, pending) = get::<Item>(tx, ITEM, &id)?
                .map(|item| (item.issued, item.pending))
                .unwrap_or_default();
            put(
                tx,
                ITEM,
                &id,
                &Item {
                    tag: file.tag,
                    seq: page.seq,
                    version: file.version,
                    manifest: ManifestId(manifest),
                    issued,
                    pending,
                },
            )?;
        }
        index.after = through;
        index.complete = page.complete;
        put(tx, INDEX, &space, &index)?;
        if page.complete {
            let mut state = get::<State>(tx, STATE, &space)?.unwrap_or_default();
            if state.writer.is_some() {
                return Err(ApiError::invalid(
                    "a protected space cannot have a native writer",
                ));
            }
            state.enabled = true;
            if state.lease.is_none() {
                state.schedule(tx, &space, Some(now))?;
            }
        }
        Ok(true)
    })
    .await?;
    if accepted && complete {
        st.kicks.kick(crate::Worker::NativeFiles);
    }
    Ok(accepted)
}

pub(super) fn head(tx: &mut dyn ReadTx, space: &Space) -> Checked<Option<u64>> {
    let Some(index) = get::<Index>(tx, INDEX, space)?.filter(|v| v.complete) else {
        return Ok(None);
    };
    let current = t::space_head::T
        .get(tx, &t::space_head::key(space))?
        .ok_or(Failure::Identity)?;
    Ok((index.seq == current.seq && index.head.0 == current.head).then_some(index.seq))
}

/// Check that this is a completed publication for the restored head.
pub(super) fn issued(
    space: &Space,
    seq: u64,
    row: &[u8],
    value: &[u8],
) -> Result<(String, Digest), StoreError> {
    let item: Item = decode_row(Table::Host, value)?;
    let issued = item
        .issued
        .filter(|p| p.version == item.version && !p.external.folder)
        .ok_or_else(|| invalid("missing protected file receipt"))?;
    if item.pending.is_some() || item.seq != seq || row != [ITEM, &key(space, &item.tag)].concat() {
        return Err(invalid("stale protected file receipt"));
    }
    Ok((format!("{}.fsync", item.tag), issued.digest))
}

/// Build one portable container from immutable, verified generations.
/// No file or space encryption keys are involved in publication.
async fn package(lease: &Lease, item: &Item, scratch: &std::path::Path) -> Checked<Staged> {
    let space = lease.space;
    let owner = lease.owner;
    let manifest = item.manifest.0;
    let ids = run_read(lease.st.meta.clone(), move |tx| {
        if t::space_manifest::T.get(tx, &t::space_manifest::key(&space, &manifest))? <= 0 {
            return Err(Failure::Changed);
        }
        let mut ids = vec![manifest];
        ids.extend(manifests::edge_list(tx, &owner, &manifest)?);
        Ok::<_, Failure>(ids)
    })
    .await?;
    let mut stage = Staged::new(scratch)?;
    let mut hash = blake3::Hasher::new();
    let mut append = |bytes: &[u8]| -> Checked<()> {
        stage.file.write_all(bytes)?;
        hash.update(bytes);
        stage.size += bytes.len() as u64;
        Ok(())
    };
    append(MAGIC)?;
    append(&space)?;
    append(&item.tag.0)?;
    append(&item.version.0)?;
    append(&manifest)?;
    for group in ids.chunks(PAGE) {
        lease.fence().await?;
        let group = group.to_vec();
        let chunks = run_read(lease.st.meta.clone(), move |tx| {
            tx.prefetch(&mut group.iter().map(|id| (Table::Blob, t::blob::key(id))))?;
            group
                .iter()
                .map(|id| {
                    let row = t::blob::T
                        .get(tx, &t::blob::key(id))?
                        .ok_or(Failure::Changed)?;
                    Ok::<_, Failure>((*id, row))
                })
                .collect::<Checked<Vec<_>>>()
        })
        .await?;
        for (id, row) in chunks {
            let key = crate::BlobKey(row.object.unwrap_or(id));
            let store = match row.placement {
                Some(target) => lease
                    .st
                    .pools
                    .resolve(target)
                    .map_err(|_| Failure::Unavailable)?,
                None => lease.st.blobs.clone(),
            };
            let bytes = store
                .get_range(key, 0, row.size)
                .await
                .map_err(|_| Failure::Unavailable)?;
            if bytes.len() as u64 != row.size || fsync_crypto::chunk::chunk_id(&bytes) != id {
                return Err(Failure::Protection);
            }
            append(&id)?;
            append(
                &u32::try_from(bytes.len())
                    .map_err(|_| Failure::Unsupported)?
                    .to_be_bytes(),
            )?;
            append(&bytes)?;
        }
    }
    stage.digest = *hash.finalize().as_bytes();
    stage.file.rewind()?;
    Ok(stage)
}

async fn prepare(
    lease: &Lease,
    seq: u64,
    item: &Item,
    prior: Option<Published>,
    digest: Digest,
) -> Checked<()> {
    let space = lease.space;
    let id = key(&space, &item.tag);
    let version = item.version;
    lease
        .prepare(move |tx| {
            if head(tx, &space)? != Some(seq) {
                return Err(Failure::Changed);
            }
            let mut current = get::<Item>(tx, ITEM, &id)?.ok_or(Failure::Changed)?;
            if current.seq != seq || current.version != version {
                return Err(Failure::Changed);
            }
            // Promote a recovered write before starting the next one. A second
            // interruption must not erase the receipt for what is on disk.
            current.issued = prior.clone();
            current.pending = Some(Pending { version, digest });
            put(tx, ITEM, &id, &current)?;
            Ok(())
        })
        .await
}

async fn ack(lease: &Lease, seq: u64, tag: NodeTag, next: Option<Published>) -> Checked<()> {
    let space = lease.space;
    lease
        .commit(move |tx| {
            let id = key(&space, &tag);
            let mut item = get::<Item>(tx, ITEM, &id)?.ok_or(Failure::Changed)?;
            if let Some(v) = &next {
                // The lease still identifies the writer. Record what landed
                // without changing the version requested by a newer inventory.
                item.issued = Some(v.clone());
                item.pending = None;
                put(tx, ITEM, &id, &item)?;
            } else {
                if item.seq >= seq || head(tx, &space)? != Some(seq) {
                    return Err(Failure::Changed);
                }
                tx.delete(Table::Host, &[ITEM, &id].concat())?;
            }
            Ok(())
        })
        .await
}

async fn reconcile(
    lease: &Lease,
    tree: &Tree,
    seq: u64,
    item: Item,
    paths: &mut tree::Snapshot,
) -> Checked<()> {
    let path = format!("{}.fsync", item.tag);
    let existing = paths.get(&path);
    if item.seq != seq {
        if let Some(current) = existing
            && (item.issued.is_some() || item.pending.is_some())
        {
            if current.folder {
                return Err(Failure::Protection);
            }
            let digest =
                if let Some(issued) = item.issued.as_ref().filter(|p| *current == p.external) {
                    issued.digest
                } else {
                    let actual = tree.read(&path, current).await?.digest;
                    item.recognized(&actual)?;
                    actual
                };
            lease.fence().await?;
            tree.change(&path, Some((current, digest)), None).await?;
            paths.remove(&path);
        }
        return ack(lease, seq, item.tag, None).await;
    }
    if let (Some(ext), Some(prior)) = (existing, item.issued.as_ref())
        && item.pending.is_none()
        && item.version == prior.version
        && *ext == prior.external
    {
        return Ok(());
    }
    let data = package(lease, &item, tree.scratch()).await?;
    let expected = if let Some(ext) = existing {
        if ext.folder {
            return Err(Failure::Protection);
        }
        let actual = tree.read(&path, ext).await?.digest;
        if actual == data.digest {
            // Includes a previous publication interrupted before its ack.
            return ack(
                lease,
                seq,
                item.tag,
                Some(Published {
                    version: item.version,
                    external: ext.clone(),
                    digest: actual,
                }),
            )
            .await;
        }
        Some(Published {
            version: item.recognized(&actual)?,
            external: ext.clone(),
            digest: actual,
        })
    } else {
        None
    };
    prepare(lease, seq, &item, expected.clone(), data.digest).await?;
    let base = expected.as_ref().map(|p| (&p.external, p.digest));
    let revision = tree
        .change(&path, base, Some(&data))
        .await?
        .ok_or(Failure::Changed)?;
    #[cfg(feature = "testing")]
    lease.after_write().await?;
    paths.insert(path, revision.clone());
    ack(
        lease,
        seq,
        item.tag,
        Some(Published {
            version: item.version,
            external: revision,
            digest: data.digest,
        }),
    )
    .await
}

/// A damaged or unreadable copy only holds up its own file.
pub(super) async fn publish(lease: &Lease) -> Checked<reconcile::Scan> {
    let space = lease.space;
    let current = || run_read(lease.st.meta.clone(), move |tx| head(tx, &space));
    let Some(seq) = current().await? else {
        return Ok(reconcile::Scan::untracked(None));
    };
    let tree = Tree::open(lease).await?;
    let first = lease.listing(tree.list()).await?;
    let problems = first.problems;
    let mut files = first.files;
    let mut blocked = Blocked::default();
    let mut waiting = false;
    let mut after = None::<Vec<u8>>;
    loop {
        let rows = run_read(lease.st.meta.clone(), move |tx| {
            if head(tx, &space)? != Some(seq) {
                return Err(Failure::Changed);
            }
            let prefix = [ITEM, &space].concat();
            let mut end = vec![];
            let mut range = KeyRange::prefix(&prefix, &mut end);
            if let Some(key) = &after {
                range = range.with_start(std::ops::Bound::Excluded(key));
            }
            Ok(tx.scan(Table::Host, range, PAGE, Dir::Asc)?)
        })
        .await?;
        after = rows.last().map(|(k, _)| k.clone());
        let done = rows.len() < PAGE;
        for (_, value) in rows {
            let item: Item = decode_row(Table::Host, &value)?;
            let path = format!("{}.fsync", item.tag);
            let result = if problems.covers(&path) {
                Err(Failure::Protection)
            } else if (item.issued.is_some() || item.pending.is_some())
                && !files.contains_key(&path)
                && first.unsettled.contains("")
            {
                // Don't replace or forget a copy which may still be there.
                waiting = true;
                continue;
            } else {
                reconcile(lease, &tree, seq, item, &mut files).await
            };
            if let Err(why) = result {
                if !why.local() {
                    return Err(why);
                }
                tree.check().await?;
                // A newer inventory makes the rest of this pass obsolete.
                if current().await? != Some(seq) {
                    return Err(Failure::Changed);
                }
                blocked.insert(path, Some(why));
            }
        }
        if done {
            break;
        }
    }
    let last = tree.list().await?;
    let visible = files
        .iter()
        .all(|(path, ext)| blocked.covers(path) || last.files.get(path) == Some(ext));
    if blocked.is_empty() && !waiting && !visible {
        return Err(Failure::Changed);
    }
    Ok(reconcile::Scan {
        waiting: waiting || !blocked.is_empty() || !visible,
        issues: blocked
            .issues()
            .map(|(path, why)| (path.to_owned(), why))
            .collect(),
        ..reconcile::Scan::untracked(Some(seq))
    })
}
