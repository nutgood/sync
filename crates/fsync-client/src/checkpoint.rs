//! Checkpoints (client.md C-12): when (C-12.1), writing (C-12.2), loading a checkpoint base
//! (C-12.3), verifying other members' checkpoints with rebase or objection (C-12.4), and
//! bootstrapping a space from one (C-9.7).

pub(crate) mod pending;
#[cfg(test)]
mod receipt_tests;
pub(crate) mod rules;
#[cfg(test)]
mod rules_tests;

use std::rc::Rc;

use fsync_prolly::{
    PARAMS_V1, PageCache, PageHash, PageSink, Reader, SealedPage, StoreError as PageError,
};
use fsync_proto::ErrorCode;
use fsync_proto::api::{CheckpointInfo, ChunkRead, ReadChunk, ReadRequest, SpaceSummary};
use fsync_proto::codec::from_seq;
use fsync_proto::ids::{ChunkId, ManifestId, MemberId, SpaceId};
use fsync_proto::keyring::KeyringBody;
use fsync_proto::op::{ObjectionBody, ObjectionPlain, OpPlain, PayloadBody};
use fsync_tree::checkpoint::{self, CheckpointRoot};
use fsync_tree::{OpPos, StateParts, TreeState, tree_keys};

use crate::config::PAGE_CACHE_BYTES;
use crate::document::history::{self, Scope};
use crate::error::{Error, TamperCheck, TamperReport};
use crate::events::Event;
use crate::host::{BlobKind, WriteBatch};
use crate::inner::{Inner, KeyringView, SpaceCell, SpaceState, SpaceStatus};
use crate::keyring::keys::{Deriver, EpochKeys};
use crate::log::receipts::Receipts;
use crate::store::{Intent, TreeBase, outbox_key, put_rec, seq_key, table};
use crate::tree::{ClientPages, Local, VerifiedTree};

/// One checkpoint eligible for C-9.7 step 1, with its epoch `e(c)`.
#[derive(Clone, Debug)]
pub(crate) struct Candidate {
    pub info: CheckpointInfo,
    pub epoch: u32,
    edges_hash: [u8; 32],
}

/// C-9.7 step 1: the listed checkpoints usable as a base, newest first. Each must be the
/// verified keyring entry `keyring_n` with the same `seq`, `head`, `manifest_id` and
/// `state_hash` (`KeyringRule` otherwise); entries not verified yet are skipped. Only
/// checkpoints at or after `min_seq` whose epoch is `>= f` qualify. Without objections
/// first; if every candidate has objections, all of them and `disputed = true`.
pub(crate) fn choose(
    s: &SpaceId,
    view: &KeyringView,
    items: &[CheckpointInfo],
    min_seq: u64,
    f: u32,
) -> Result<(Vec<Candidate>, bool), Error> {
    let mut all = Vec::new();
    for it in items {
        if it.keyring_n >= view.state.len() {
            continue;
        }
        let body = view
            .state
            .checkpoints()
            .find(|(n, _)| *n == it.keyring_n)
            .map(|(_, b)| b);
        let Some(body) = body else {
            return Err(Error::tamper(
                TamperReport::space(
                    *s,
                    TamperCheck::KeyringRule,
                    "listed checkpoint is not a checkpoint entry of the verified keyring",
                )
                .at_n(it.keyring_n),
            ));
        };
        if body.seq != it.seq
            || body.head != it.head
            || body.manifest_id != it.manifest_id
            || body.state_hash != it.state_hash
        {
            return Err(Error::tamper(
                TamperReport::space(
                    *s,
                    TamperCheck::KeyringRule,
                    "listed checkpoint differs from its verified keyring entry",
                )
                .at_n(it.keyring_n),
            ));
        }
        if it.seq < min_seq {
            continue;
        }
        let Some((epoch, _)) = view.state.epoch_at(it.keyring_n) else {
            continue;
        };
        if epoch < f {
            continue;
        }
        all.push(Candidate {
            info: it.clone(),
            epoch,
            edges_hash: body.edges_hash.0,
        });
    }
    all.sort_by_key(|c| core::cmp::Reverse(c.info.keyring_n));
    let clean: Vec<Candidate> = all
        .iter()
        .filter(|c| c.info.objections.is_empty())
        .cloned()
        .collect();
    if clean.is_empty() {
        let disputed = !all.is_empty();
        Ok((all, disputed))
    } else {
        Ok((clean, false))
    }
}

/// The `CheckpointRoot` object `m`: a kept `Page` blob, else one `chunks/read` of the
/// manifest's own chunk (server.md SI-8), checked against its ID and kept as a `Page` blob
/// while it is the base (C-5.5).
async fn checkpoint_object(inner: &Inner, s: &SpaceId, m: &ManifestId) -> Result<Vec<u8>, Error> {
    let id = ChunkId(m.0);
    // A damaged copy must not look like a checkpoint to object to.
    let local = crate::tree::local_page(inner, &id).await?;
    if let Local::Intact(v) = local {
        return Ok(v);
    }
    let bytes = fetch_object(inner, s, m).await?;
    if matches!(local, Local::Damaged) {
        crate::tree::replace_page(inner, &id, &bytes).await;
    } else {
        inner.db.blob_put(BlobKind::Page, &m.0, &bytes).await?;
    }
    Ok(bytes)
}

/// Download and check one immutable manifest's own chunk. The caller decides
/// whether to retain it as a checkpoint page or ordinary document cache.
pub(crate) async fn fetch_object(
    inner: &Inner,
    s: &SpaceId,
    m: &ManifestId,
) -> Result<Vec<u8>, Error> {
    let base = inner.space_cell(s).and_then(|c| c.page_fetch_base());
    let req = ReadRequest {
        manifest_id: *m,
        via: None,
        chunks: vec![ReadChunk {
            chunk_id: ChunkId(m.0),
            first_segment: None,
            last_segment: None,
        }],
    };
    let body = inner.api.chunks_read(s, &req, base).await?;
    for r in from_seq::<ChunkRead>(&body) {
        let r = r.map_err(|e| Error::Protocol(format!("chunks/read: {e}")))?;
        if r.chunk_id.0 == m.0 {
            if checkpoint::object_id(&r.ciphertext.0) != *m {
                return Err(Error::Protocol(
                    "Snapshot object does not match its ID".into(),
                ));
            }
            return Ok(r.ciphertext.0);
        }
    }
    Err(Error::Protocol("chunks/read omitted the snapshot".into()))
}

/// C-12.3: opens the `CheckpointRoot` of a verified checkpoint entry
/// `(seq, manifest_id, state_hash)` sealed under epoch `epoch`.
async fn open_root(
    inner: &Inner,
    s: &SpaceId,
    keys: &EpochKeys,
    seq: u64,
    manifest_id: &ManifestId,
    state_hash: &[u8; 32],
) -> Result<CheckpointRoot, Error> {
    let obj = checkpoint_object(inner, s, manifest_id).await?;
    verified_root(keys, *s, seq, PageHash(*state_hash), *manifest_id, &obj)
        .map_err(|e| Error::Protocol(format!("checkpoint: {e}")))
}

fn verified_root(
    keys: &EpochKeys,
    space: SpaceId,
    seq: u64,
    hash: PageHash,
    id: ManifestId,
    object: &[u8],
) -> Result<CheckpointRoot, fsync_tree::TreeError> {
    match keys.plaintext(space) {
        Some(scope) => checkpoint::open_plaintext(scope, keys.epoch, seq, &hash, id, object),
        None => checkpoint::open(
            &keys.sek.checkpoint_key(),
            space,
            keys.epoch,
            seq,
            &hash,
            object,
        ),
    }
}

/// A reader of the checkpoint's tree, read through the `CheckpointRoot` (PT-4.1).
fn reader(
    inner: &Inner,
    s: &SpaceId,
    keys: &EpochKeys,
    cp: &CheckpointRoot,
    manifest_id: &ManifestId,
) -> Reader<ClientPages> {
    Reader::new(
        ClientPages::new(inner, *s, keys.confidentiality),
        tree_keys(&keys.stk),
        PARAMS_V1,
        cp.to_root(),
        ChunkId(manifest_id.0),
        PageCache::new(PAGE_CACHE_BYTES),
    )
}

/// C-11.2 reload of a verified tree whose base is the checkpoint `base`: the base reader
/// and the persisted overlay `parts` (with `base_pos = (base.seq, u32::MAX)`).
pub(crate) async fn load_base(
    inner: &Inner,
    s: &SpaceId,
    base: &TreeBase,
    mut parts: StateParts,
) -> Result<VerifiedTree, Error> {
    let view = inner
        .space_cell(s)
        .and_then(|c| c.view())
        .ok_or(Error::KeyUnavailable)?;
    let state_hash = view
        .state
        .checkpoints()
        .find(|(_, b)| b.seq == base.seq && b.manifest_id == base.cp_id)
        .map(|(_, b)| b.state_hash.0)
        .ok_or_else(|| {
            Error::Store(crate::host::StoreError::Corrupt(
                "tree base is not a verified checkpoint".into(),
            ))
        })?;
    let keys = Deriver::new(inner)
        .epoch_keys(s, base.epoch)
        .ok_or(Error::KeyUnavailable)?;
    let cp = open_root(inner, s, &keys, base.seq, &base.cp_id, &state_hash).await?;
    parts.base_pos = Some(OpPos {
        seq: base.seq,
        idx: u32::MAX,
    });
    let state = TreeState::from_parts(reader(inner, s, &keys, &cp, &base.cp_id), parts)
        .map_err(|e| Error::Store(crate::host::StoreError::Corrupt(format!("tree: {e}"))))?;
    Ok(VerifiedTree { state })
}

/// C-9.7 step 3 / C-12.3 for one candidate: opens its root and reads the root page.
async fn load_candidate(inner: &Inner, s: &SpaceId, c: &Candidate) -> Result<VerifiedTree, Error> {
    let keys = Deriver::new(inner)
        .epoch_keys(s, c.epoch)
        .ok_or(Error::KeyUnavailable)?;
    let cp = open_root(
        inner,
        s,
        &keys,
        c.info.seq,
        &c.info.manifest_id,
        &c.info.state_hash.0,
    )
    .await?;
    if checkpoint::edges(&cp).1 != c.edges_hash {
        return Err(Error::Protocol("checkpoint: edges hash mismatch".into()));
    }
    let state = TreeState::from_checkpoint(
        reader(inner, s, &keys, &cp, &c.info.manifest_id),
        c.info.seq,
    );
    // The root page must be readable and genuine before the base is adopted.
    state
        .record(fsync_tree::ROOT)
        .await
        .map_err(crate::tree::terr)?
        .ok_or_else(|| Error::Protocol("checkpoint: missing root record".into()))?;
    Ok(VerifiedTree { state })
}

/// C-9.7 steps 1–3: adopts the newest eligible checkpoint as the space's base (`f` = the
/// first obtainable epoch). Returns `false`, with status `KeyUnavailable`, when there is
/// none this device can open yet; it is retried on the next catch-up. Called with the
/// space mutex held. Pending intents need no work (step 4): unsigned ones are signed
/// against the new position, sent ones are settled by the log.
pub(crate) async fn bootstrap(
    inner: &Inner,
    cell: &SpaceCell,
    st: &mut SpaceState,
    f: u32,
) -> Result<bool, Error> {
    adopt(inner, cell, st, f, Start::Newest).await
}

/// Promotion writes the directory structure at sequence zero and the
/// files in the log. When the entire log is both present and readable,
/// replay it just as in an ordinary space so the device sees its versions.
pub(crate) async fn bootstrap_promoted(
    inner: &Inner,
    cell: &SpaceCell,
    st: &mut SpaceState,
    f: u32,
    oldest: u64,
) -> Result<bool, Error> {
    let start = if f == 0 && oldest <= 1 {
        Start::Promotion
    } else {
        Start::Newest
    };
    adopt(inner, cell, st, f, start).await
}

enum Start {
    Newest,
    Promotion,
    Replace(TreeBase),
}

/// A checkpoint can disappear during maintenance without a new keyring entry
/// or log position. Only reuse a positive answer for an unchanged idle space,
/// for at most 30 seconds and until the next page fetch.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct RetentionCheck {
    base: TreeBase,
    seq: u64,
    oldest: u64,
    keyring_n: u32,
}

/// A retained log suffix can still depend on pages of a released checkpoint.
/// Only replace the pinned base if it has actually disappeared from the list.
pub(crate) async fn recover_base(
    inner: &Inner,
    cell: &SpaceCell,
    st: &mut SpaceState,
    base: TreeBase,
    summary: &SpaceSummary,
) -> Result<(), Error> {
    let check = RetentionCheck {
        base,
        seq: summary.seq,
        oldest: summary.oldest_seq,
        keyring_n: summary.keyring_n,
    };
    let now = inner.now_ms();
    let idle = cell.rec.borrow().seq == summary.seq;
    if idle
        && cell.retained_base.get().is_some_and(|(prev, at)| {
            prev == check && now.checked_sub(at).is_some_and(|age| age < 30_000)
        })
    {
        return Ok(());
    }
    cell.retained_base.set(None);
    let f = Deriver::new(inner)
        .first_obtainable(&cell.id)
        .ok_or(Error::KeyUnavailable)?;
    if !adopt(inner, cell, st, f, Start::Replace(base)).await? {
        return Err(Error::KeyUnavailable);
    }
    if idle && cell.rec.borrow().tree_base == Some(base) {
        cell.retained_base.set(Some((check, now)));
    }
    Ok(())
}

async fn adopt(
    inner: &Inner,
    cell: &SpaceCell,
    st: &mut SpaceState,
    f: u32,
    start: Start,
) -> Result<bool, Error> {
    let pinned = match start {
        Start::Replace(base) => Some(base),
        _ => None,
    };
    let s = cell.id;
    let Some(view) = cell.view() else {
        return Ok(false);
    };
    let list = inner.api.checkpoints(&s, cell.base()).await?;
    let rec = cell.rec();
    let min_seq = pinned.map_or(rec.seq, |base| base.seq + 1);
    let (mut cands, disputed) = choose(&s, &view, &list.checkpoints, min_seq, f)?;
    if matches!(start, Start::Promotion) && !disputed {
        // Keep the usual order as fallback if sequence zero was released
        // or this device cannot load it.
        cands.sort_by_key(|c| c.info.seq != 0);
    }
    if let Some(base) = pinned {
        if list
            .checkpoints
            .iter()
            .any(|c| c.seq == base.seq && c.manifest_id == base.cp_id)
        {
            return Ok(true);
        }
        // Never exchange a verified position for a disputed replacement.
        if disputed {
            return Err(Error::Protocol(
                "released checkpoint has only disputed replacements".into(),
            ));
        }
    }
    let mut last_failure = None;
    for c in &cands {
        if cell.rec.borrow().objections.contains(&c.info.keyring_n) {
            continue;
        }
        let tree = match load_candidate(inner, &s, c).await {
            Ok(t) => t,
            Err(Error::KeyUnavailable) => continue,
            // Not openable although verified (C-9.7 step 3): object (C-12.4 step 3) and
            // try the previous eligible one.
            Err(Error::Protocol(m)) if m.starts_with("checkpoint:") => {
                object(inner, cell, c.info.keyring_n, &m).await?;
                last_failure = Some(Error::Protocol(m));
                continue;
            }
            Err(
                e @ (Error::VersionGone
                | Error::Protocol(_)
                | Error::Server {
                    code: ErrorCode::NotFound,
                    ..
                }),
            ) => {
                last_failure = Some(e);
                continue;
            }
            // A network or storage error is not evidence against this checkpoint.
            Err(e) => return Err(e),
        };
        let extension = if pinned.is_some() {
            verify_replacement_head(inner, cell, &view, c, f).await?
        } else {
            skipped_prefix(inner, cell, &view, c.info.seq).await?
        };
        if pinned.is_some() && c.info.seq <= rec.seq {
            rebase(
                inner,
                cell,
                st,
                tree,
                Some(TreeBase {
                    seq: c.info.seq,
                    cp_id: c.info.manifest_id,
                    epoch: c.epoch,
                }),
                Scope::Base,
            )
            .await?;
        } else {
            install(inner, cell, st, c, tree, extension).await?;
        }
        *cell.status.borrow_mut() = if disputed {
            SpaceStatus::Disputed
        } else {
            SpaceStatus::Ok
        };
        if disputed {
            inner.emit(crate::events::Event::CheckpointObjection {
                space: s,
                keyring_n: c.info.keyring_n,
            });
        }
        return Ok(true);
    }
    if let Some(e) = last_failure {
        return Err(e);
    }
    *cell.status.borrow_mut() = SpaceStatus::KeyUnavailable;
    Ok(false)
}

/// The outbox sends only one unverified batch per space. Do not modify
/// durable state until its entire extension matches the checkpoint head.
#[derive(Default)]
struct Extension {
    device_seq: u64,
    own: Option<OwnWrite>,
    expired: Option<Intent>,
    orphan: Option<u64>,
    heads: std::collections::BTreeMap<u64, fsync_proto::ids::Head>,
}

struct OwnWrite {
    id: u64,
    device_seq: u64,
    seq: u64,
    ops: Vec<crate::log::apply::DecodedOp>,
}

impl OwnWrite {
    /// We cannot replay the reducer against a base whose pages were
    /// released. Only release staged files still provable at their exact
    /// positions in the new tree. A compacted document or a superseded
    /// upload stays exportable rather than assuming the edit took effect.
    async fn visible(
        &self,
        tree: &VerifiedTree,
        intent: &Intent,
        offset: usize,
    ) -> Result<bool, Error> {
        use crate::tree::terr;
        if crate::document::has_draft(intent) {
            return Ok(false);
        }
        if intent.uploads.is_empty() {
            return Ok(true);
        }
        for (i, local) in intent.ops.iter().enumerate() {
            if local.kind != "version" {
                continue;
            }
            let index = (offset + i) as u32;
            let Some(v) = self
                .ops
                .get(offset + i)
                .filter(|op| op.index == index)
                .and_then(|op| op.version.as_ref())
            else {
                return Ok(false);
            };
            let pos = OpPos {
                seq: self.seq,
                idx: index,
            };
            if tree.state.path(v.node_id).await.map_err(terr)?.is_none()
                || !tree
                    .state
                    .record(v.node_id)
                    .await
                    .map_err(terr)?
                    .is_some_and(|r| {
                        r.heads.iter().any(|h| {
                            h.pos == pos
                                && h.version_id == v.version_id.0
                                && h.manifest_id == v.manifest_id.map(|id| id.0)
                        })
                    })
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    async fn settle(
        self,
        inner: &Inner,
        s: SpaceId,
        tree: &VerifiedTree,
        b: &mut WriteBatch,
        receipts: &mut Receipts,
    ) -> Result<(), Error> {
        for op in &self.ops {
            crate::log::receipts::record_version(b, &s, self.seq, op);
        }
        let intents =
            crate::log::receipts::matching_intents(inner, b, &s, self.device_seq, self.id).await?;
        let mut offset = 0;
        for intent in intents {
            let visible = self.visible(tree, &intent, offset).await?;
            offset += intent.ops.len();
            if visible {
                receipts.confirm(inner, b, s, &intent, self.seq).await?;
            } else {
                receipts.retain(b, s, intent, crate::outbox::WRITE_CONFLICT);
            }
        }
        Ok(())
    }
}

/// When the server has removed a log prefix, the first keyring entry
/// after signing bounds the positions at which it could accept the write.
/// If only one record is missing through that signed anchor, verify our
/// exact stored bytes as usual. Never infer success from a POST reply.
async fn skipped_prefix(
    inner: &Inner,
    cell: &SpaceCell,
    view: &KeyringView,
    through: u64,
) -> Result<Extension, Error> {
    use crate::log::verify::{GroupCtx, Outcome, verify_record};
    use crate::store::{OwnBatch, own_batch_key};
    let s = cell.id;
    let rec = cell.rec();
    let mut extension = Extension::default();
    if through <= rec.seq || rec.device_seq == 0 {
        return Ok(extension);
    }
    let Some(row) = inner
        .db
        .get_rec::<OwnBatch>(table::OWN_BATCH, &own_batch_key(&s, rec.device_seq))
        .await?
    else {
        return Ok(extension);
    };
    let Some(intent) = inner
        .db
        .get_rec::<Intent>(table::OUTBOX, &outbox_key(&s, row.intent_id))
        .await?
    else {
        extension.orphan = Some(rec.device_seq);
        return Ok(extension);
    };
    let Some(signed) = &intent.signed else {
        extension.orphan = Some(rec.device_seq);
        return Ok(extension);
    };
    if signed.keyring_len >= view.state.len() {
        return Ok(extension);
    }
    let (seq, head) = view.state.log_anchor(signed.keyring_len);
    if seq <= rec.seq || seq > through {
        // No earlier possible slot, or the batch may still appear in the
        // suffix. In the latter case resolve only after verifying that tail.
        return Ok(extension);
    }
    if seq == rec.seq + 1 {
        if fsync_proto::log::log_head(&rec.head, &signed.bytes.0) == head {
            let me = inner.identity.borrow().as_ref().map(|i| i.device_id());
            let mut ctx = GroupCtx::new(s, rec, me);
            let Outcome::Verified(record) =
                verify_record(inner, &mut ctx, view, seq, head, &signed.bytes.0).await?
            else {
                return Err(Error::Protocol("cannot verify last anchored write".into()));
            };
            if record.own_intent != Some(intent.id) {
                return Err(Error::Protocol(
                    "anchored batch has no matching write".into(),
                ));
            }
            let ops = decode_extension(inner, &s, view, &record)?;
            extension.own = Some(OwnWrite {
                id: intent.id,
                device_seq: record.batch.device_seq,
                seq,
                ops,
            });
        }
    } else {
        extension.expired = Some(intent);
    }
    Ok(extension)
}

fn decode_extension(
    inner: &Inner,
    s: &SpaceId,
    view: &KeyringView,
    record: &crate::log::verify::VerifiedRecord,
) -> Result<Vec<crate::log::apply::DecodedOp>, Error> {
    let epoch = record.batch.ops.first().map_or(0, |op| op.epoch);
    let keys = Deriver::new(inner).epoch_keys(s, epoch);
    crate::log::apply::decode_ops(inner, s, view, keys.as_deref(), &record.batch, record.seq)
        .map_err(|stop| match stop {
            crate::log::verify::Stop::KeyUnavailable => Error::KeyUnavailable,
            _ => Error::Protocol("cannot decode checkpoint log extension".into()),
        })
}

/// A returning member may lack the history between two grants. Only cross
/// that gap if the current key is available and the verified keyring shows
/// a break at the first obtainable epoch. Even a direct grant can have
/// first_epoch zero when the granting admin has limited history.
pub(crate) fn can_rejoin(inner: &Inner, cell: &SpaceCell, f: u32) -> Result<bool, Error> {
    let Some(view) = cell.view() else {
        return Ok(false);
    };
    // A shared link can start after a history break too. Its viewer has
    // no account grant to renew and must follow ordinary replacement.
    if f == 0 || inner.link.borrow().is_some() || !view.state.is_history_break(f) {
        return Ok(false);
    }
    let me = MemberId::from(inner.ready_identity()?.account_id());
    Ok(view
        .state
        .member_at(view.state.len(), &me)
        .is_some_and(|record| f >= record.first_epoch)
        && view
            .state
            .current_epoch()
            .is_some_and(|epoch| Deriver::new(inner).epoch_keys(&cell.id, epoch).is_some()))
}

/// Unlike a cold bootstrap, the log still extends our verified position. Check
/// that extension in scratch space without reading any pages from the old tree.
async fn verify_replacement_head(
    inner: &Inner,
    cell: &SpaceCell,
    view: &KeyringView,
    c: &Candidate,
    f: u32,
) -> Result<Extension, Error> {
    use crate::log::verify::{GroupCtx, Outcome, verify_record};
    let s = cell.id;
    let returning = can_rejoin(inner, cell, f)?;
    let me = inner.identity.borrow().as_ref().map(|i| i.device_id());
    let mut ctx = GroupCtx::new(s, cell.rec(), me);
    let mut own = None;
    while ctx.rec.seq < c.info.seq {
        let after = ctx.rec.seq;
        let body = inner
            .api
            .log_get(&s, after, crate::config::LOG_PAGE_LIMIT, None, cell.base())
            .await?;
        for (seq, head, bytes) in crate::sync_loop::parse_log(&s, &body)? {
            match verify_record(inner, &mut ctx, view, seq, head, &bytes).await? {
                Outcome::Verified(record) => {
                    // Preserve the entire verified chain through the new
                    // checkpoint, including batches from the gap. Only
                    // their payloads may be unavailable. Own writes still
                    // need their exact decoded operations for receipts.
                    let decoded = decode_extension(inner, &s, view, &record);
                    match (record.own_intent, decoded) {
                        (Some(id), Ok(ops)) => {
                            own = Some(OwnWrite {
                                id,
                                device_seq: record.batch.device_seq,
                                seq,
                                ops,
                            });
                        }
                        (None, Ok(_)) => {}
                        (None, Err(Error::KeyUnavailable))
                            if returning
                                && record.batch.ops.first().is_some_and(|op| op.epoch < f) => {}
                        (_, Err(e)) => return Err(e),
                    }
                    ctx.advance(&record);
                }
                Outcome::Skip => continue,
                Outcome::Stop(_) => {
                    return Err(Error::Protocol(
                        "cannot verify checkpoint log extension".into(),
                    ));
                }
            }
            if seq == c.info.seq {
                break;
            }
        }
        if ctx.rec.seq == after {
            return Err(Error::Protocol("missing checkpoint log extension".into()));
        }
    }
    if crate::keyring::verified_head(inner, &s, &ctx.rec, c.info.seq).await? != Some(c.info.head) {
        return Err(Error::tamper(
            TamperReport::space(
                s,
                TamperCheck::KeyringFork,
                "replacement checkpoint differs from verified log",
            )
            .at_n(c.info.keyring_n),
        ));
    }
    Ok(Extension {
        device_seq: ctx.rec.device_seq,
        own,
        expired: None,
        orphan: None,
        heads: ctx.heads,
    })
}

/// C-9.7 step 2: the new position and base, committed together; rows of the old range
/// (`dev_seq`, overlay, `batch_log`, satisfied anchor checks) are dropped.
async fn install(
    inner: &Inner,
    cell: &SpaceCell,
    st: &mut SpaceState,
    c: &Candidate,
    tree: VerifiedTree,
    extension: Extension,
) -> Result<(), Error> {
    let s = cell.id;
    let mut rec = cell.rec();
    rec.device_seq = rec.device_seq.max(extension.device_seq);
    rec.seq = c.info.seq;
    rec.head = c.info.head;
    rec.base_seq = c.info.seq;
    rec.tree_base = Some(TreeBase {
        seq: c.info.seq,
        cp_id: c.info.manifest_id,
        epoch: c.epoch,
    });
    rec.tree_last = None;
    rec.pending_docs = Vec::new();
    let mut b = WriteBatch::default();
    let mut receipts = Receipts::default();
    let folded = crate::document::fold::Fold::default();
    history::keep_replaced(inner, cell, &tree.state, &folded, Scope::Base, &mut b).await?;
    if !rules::current(inner, cell).await? {
        let (next, seq) = (&tree.state, rec.seq);
        history::settle_restored(inner, cell, next, &folded, seq, &mut receipts, &mut b).await?;
    }
    for t in [table::DEV_SEQ, table::TREE_OVERLAY, table::BATCH_LOG] {
        for (k, _) in inner.db.scan_prefix(t, &s.0).await? {
            b.delete(t, k);
        }
    }
    for (k, _) in inner.db.scan_prefix(table::ANCHOR_CHECK, &s.0).await? {
        let at = k
            .get(16..24)
            .and_then(|x| <[u8; 8]>::try_from(x).ok())
            .map(u64::from_be_bytes);
        if at.is_some_and(|q| q <= c.info.seq) {
            b.delete(table::ANCHOR_CHECK, k);
        }
    }
    // Keep the record-by-record evidence for a sent write that is
    // absent from a fully verified extension, including across restart.
    for (seq, head) in extension.heads {
        b.put(table::LOG_HEAD, seq_key(&s, seq), head.0.to_vec());
    }
    if c.info.seq > 0 {
        b.put(
            table::LOG_HEAD,
            seq_key(&s, c.info.seq),
            c.info.head.0.to_vec(),
        );
    }
    if let Some(slot) = extension.orphan {
        b.delete(table::OWN_BATCH, crate::store::own_batch_key(&s, slot));
    }
    if let Some(intent) = extension.expired {
        receipts.expire(inner, &mut b, s, &mut rec, intent).await?;
    }
    if let Some(write) = extension.own {
        write.settle(inner, s, &tree, &mut b, &mut receipts).await?;
    }
    put_rec(&mut b, table::SPACE, s.0.to_vec(), &rec);
    rules::mark(&mut b, &s, &rec);
    st.tree = None;
    crate::log::commit_tree(inner, cell, b).await?;
    *cell.rec.borrow_mut() = rec;
    st.tree = Some(tree);
    crate::tree::invalidate(cell);
    rules::replayed(inner, cell);
    let finished = receipts.finish(inner, s).await;
    inner.wake(crate::inner::Wake::Outbox(s));
    let seq = c.info.seq;
    inner.emit(crate::events::Event::SpaceUpdated { space: s, seq });
    finished
}

// ------------------------------------------------------------------ objections (C-12.4)

/// C-12.4 step 3 failure: a writer enqueues one `objection` op naming the checkpoint entry;
/// the index joins `SpaceRecord.objections`; everyone emits `CheckpointObjection` (spec 6.7
/// "clients MUST report").
pub(crate) async fn object(
    inner: &Inner,
    cell: &SpaceCell,
    n: u32,
    reason: &str,
) -> Result<(), Error> {
    let s = cell.id;
    let mut rec = cell.rec();
    if rec.objections.contains(&n) {
        return Ok(());
    }
    let writer = match (inner.identity.borrow().as_ref(), cell.view()) {
        (Some(id), Some(v)) => v
            .local_member(inner, &MemberId::from(id.account_id()))
            .is_some_and(|m| m.role.can_write()),
        _ => false,
    };
    rec.objections.push(n);
    let mut b = WriteBatch::default();
    put_rec(&mut b, table::SPACE, s.0.to_vec(), &rec);
    inner.db.commit(b).await?;
    *cell.rec.borrow_mut() = rec;
    if writer {
        let plain = OpPlain::Objection(ObjectionPlain { checkpoint_n: n });
        let body = PayloadBody::Objection(ObjectionBody {
            reason: reason.chars().take(200).collect(),
            checkpoint_n: n,
        });
        crate::outbox::enqueue(
            inner,
            &s,
            format!("objection to checkpoint {n}"),
            vec![crate::objects::plain_op(&plain, &body, None)],
            Vec::new(),
            0,
            |_| WriteBatch::default(),
        )
        .await?;
    }
    inner.emit(Event::CheckpointObjection {
        space: s,
        keyring_n: n,
    });
    Ok(())
}

// ------------------------------------------------------------------ folding and rebasing

/// A fresh state on the space's current base with an empty overlay: the initial tree, or
/// the base checkpoint (C-11.2 "Rebase", C-12.4 step 2 "scratch").
async fn base_state(inner: &Inner, cell: &SpaceCell) -> Result<TreeState<ClientPages>, Error> {
    let s = cell.id;
    let rec = cell.rec();
    match &rec.tree_base {
        None => {
            let keys = any_keys(inner, cell)?;
            Ok(TreeState::initial(
                ClientPages::new(inner, s, keys.confidentiality),
                tree_keys(&keys.stk),
                PageCache::new(PAGE_CACHE_BYTES),
            ))
        }
        Some(base) => {
            let (cp, keys) = open_entry(inner, cell, base.seq, &base.cp_id, base.epoch).await?;
            Ok(TreeState::from_checkpoint(
                reader(inner, &s, &keys, &cp, &base.cp_id),
                base.seq,
            ))
        }
    }
}

/// Keys of any obtainable epoch (for STK, which never rotates).
fn any_keys(inner: &Inner, cell: &SpaceCell) -> Result<Rc<EpochKeys>, Error> {
    let view = cell.view().ok_or(Error::KeyUnavailable)?;
    let cur = view.state.current_epoch().ok_or(Error::KeyUnavailable)?;
    let d = Deriver::new(inner);
    (0..=cur)
        .rev()
        .find_map(|e| d.epoch_keys(&cell.id, e))
        .ok_or(Error::KeyUnavailable)
}

/// Opens the `CheckpointRoot` of a verified checkpoint entry `(seq, manifest_id)` sealed
/// under `epoch`; the state hash comes from the verified entry.
async fn open_entry(
    inner: &Inner,
    cell: &SpaceCell,
    seq: u64,
    m: &ManifestId,
    epoch: u32,
) -> Result<(CheckpointRoot, Rc<EpochKeys>), Error> {
    let view = cell.view().ok_or(Error::KeyUnavailable)?;
    let sh = view
        .state
        .checkpoints()
        .find(|(_, b)| b.seq == seq && b.manifest_id == *m)
        .map(|(_, b)| b.state_hash.0)
        .ok_or_else(|| Error::Protocol("not a verified checkpoint".into()))?;
    let keys = Deriver::new(inner)
        .epoch_keys(&cell.id, epoch)
        .ok_or(Error::KeyUnavailable)?;
    let cp = open_root(inner, &cell.id, &keys, seq, m, &sh).await?;
    Ok((cp, keys))
}

/// Folds the retained verified log `(from, to]` from `batch_log` onto `state` (C-11.2
/// "Rebase", C-12.4 step 2): the same op decoding as live verification (C-9.3).
async fn fold(
    inner: &Inner,
    cell: &SpaceCell,
    view: &KeyringView,
    state: &mut TreeState<ClientPages>,
    from: u64,
    to: u64,
    scope: Scope,
) -> Result<crate::document::fold::Fold, Error> {
    let mut documents = crate::document::fold::Fold::default();
    let s = cell.id;
    if to <= from {
        return Ok(documents);
    }
    let mut log = rules::Retained::new(cell, from, to, scope);
    while let Some(rows) = log.next(inner).await? {
        for (seq, batch) in rows {
            let epoch = batch.ops.first().map(|o| o.epoch).unwrap_or(0);
            let keys = Deriver::new(inner).epoch_keys(&s, epoch);
            let ops = crate::log::apply::decode_ops(inner, &s, view, keys.as_deref(), &batch, seq)
                .map_err(|_| Error::KeyUnavailable)?;
            documents
                .before_batch(inner, cell, state, seq, epoch)
                .await?;
            for op in ops {
                documents
                    .apply(
                        inner,
                        cell,
                        state,
                        OpPos { seq, idx: op.index },
                        batch.device_id,
                        op.input,
                    )
                    .await?;
            }
        }
    }
    Ok(documents)
}

/// The outcome of verifying one checkpoint entry.
enum Verdict {
    /// Verified: rebase onto it.
    Good(CheckpointRoot, Rc<EpochKeys>),
    /// Verified false: object.
    Bad(String),
    /// No verdict now (keys missing, range not covered): leave it.
    Skip,
}

/// C-12.4 steps 1–2 for checkpoint entry `n` (`body`), against the current base.
async fn verify_entry(
    inner: &Inner,
    cell: &SpaceCell,
    n: u32,
    body: &fsync_proto::keyring::CheckpointBody,
) -> Result<Verdict, Error> {
    let s = cell.id;
    let rec = cell.rec();
    let view = cell.view().ok_or(Error::KeyUnavailable)?;
    let base_seq = rec.tree_base.map(|b| b.seq).unwrap_or(0);
    // Step 1: the head the entry names is the verified head at S2.
    let h = crate::keyring::verified_head(inner, &s, &rec, body.seq).await?;
    if h != Some(body.head) {
        return Err(Error::tamper(
            TamperReport::space(
                s,
                TamperCheck::KeyringFork,
                "checkpoint entry names a head that is not the verified head",
            )
            .at_n(n),
        ));
    }
    let Some((e, _)) = view.state.epoch_at(n) else {
        return Ok(Verdict::Skip);
    };
    let Some(keys) = Deriver::new(inner).epoch_keys(&s, e) else {
        return Ok(Verdict::Skip);
    };
    // Step 2: fold (base, S2] onto the base in a scratch state.
    let mut scratch = match base_state(inner, cell).await {
        Ok(x) => x,
        Err(Error::KeyUnavailable) => return Ok(Verdict::Skip),
        Err(e) => return Err(e),
    };
    match fold(
        inner,
        cell,
        &view,
        &mut scratch,
        base_seq,
        body.seq,
        Scope::Suffix,
    )
    .await
    {
        Ok(_) => {}
        Err(Error::KeyUnavailable) | Err(Error::Protocol(_)) => return Ok(Verdict::Skip),
        Err(e) => return Err(e),
    }
    let got = scratch.state_hash().await.map_err(crate::tree::terr)?;
    if got.0 != body.state_hash.0 {
        return Ok(Verdict::Bad(
            "state hash differs from the verified log".into(),
        ));
    }
    let obj = checkpoint_object(inner, &s, &body.manifest_id).await?;
    let cp = match verified_root(
        &keys,
        s,
        body.seq,
        PageHash(body.state_hash.0),
        body.manifest_id,
        &obj,
    ) {
        Ok(cp) => cp,
        Err(e) => return Ok(Verdict::Bad(format!("CheckpointRoot: {e}"))),
    };
    if checkpoint::edges(&cp).1 != body.edges_hash.0 {
        return Ok(Verdict::Bad(
            "edges_hash differs from the CheckpointRoot".into(),
        ));
    }
    let next = reader(inner, &s, &keys, &cp, &body.manifest_id);
    // A fold that ends exactly at S2 is required (`Usage` otherwise; no verdict).
    if scratch
        .last_applied()
        .max(scratch.base_pos())
        .map_or(0, |p| p.seq)
        != body.seq
    {
        return Ok(Verdict::Skip);
    }
    match checkpoint::verify_incremental(scratch.reader(), &scratch, &cp, &next).await {
        Ok(_) => Ok(Verdict::Good(cp, keys)),
        Err(e) => verification_failure(e),
    }
}

fn verification_failure(error: fsync_tree::TreeError) -> Result<Verdict, Error> {
    use fsync_prolly::ProllyError;
    use fsync_tree::TreeError;

    match error {
        TreeError::CheckpointMismatch(m) => Ok(Verdict::Bad(m.into())),
        TreeError::Usage(_) | TreeError::Prolly(ProllyError::UnsupportedCompactVersion(_)) => {
            Ok(Verdict::Skip)
        }
        e => Err(crate::tree::terr(e)),
    }
}

#[test]
fn future_compact_version_neither_rebases_nor_objects() {
    let future = || fsync_prolly::ProllyError::UnsupportedCompactVersion(2).into();
    assert!(matches!(verification_failure(future()), Ok(Verdict::Skip)));
    assert!(matches!(
        crate::tree::terr(future()),
        Error::Protocol(message) if message.contains("update Drive")
    ));
    assert!(matches!(
        verification_failure(fsync_tree::TreeError::CheckpointMismatch("invalid page")),
        Ok(Verdict::Bad(_))
    ));
}

/// Rebase (C-11.2, C-12.2 step 7, C-12.3): the verified tree becomes checkpoint `(seq, m)`
/// plus the retained tail `(seq, space.seq]` folded onto it; `tree_base`, the overlay rows,
/// `tree_last` and `batch_log` rows `<= seq` change in one commit. The base may
/// also be the one it had, to fold the tail again (C-12.5). `scope` says where the
/// result can differ from the stored tree if that is not known to be equal.
async fn rebase(
    inner: &Inner,
    cell: &SpaceCell,
    st: &mut SpaceState,
    mut t: VerifiedTree,
    base: Option<TreeBase>,
    scope: Scope,
) -> Result<(), Error> {
    let s = cell.id;
    let mut rec = cell.rec();
    let view = cell.view().ok_or(Error::KeyUnavailable)?;
    let base_seq = base.map_or(0, |b| b.seq);
    let documents = fold(inner, cell, &view, &mut t.state, base_seq, rec.seq, scope).await?;
    let mut b = WriteBatch::default();
    let mut receipts = Receipts::default();
    let upgrade = !rules::current(inner, cell).await?;
    if upgrade || scope == Scope::Base {
        history::keep_replaced(inner, cell, &t.state, &documents, scope, &mut b).await?;
    }
    if upgrade {
        let (next, seq) = (&t.state, rec.seq);
        history::settle_restored(inner, cell, next, &documents, seq, &mut receipts, &mut b).await?;
    }
    documents.persist(&mut b, s);
    b.delete_range(
        table::TREE_OVERLAY,
        s.0.to_vec(),
        crate::store::prefix_end(&s.0).unwrap_or_default(),
    );
    t.persist_dirty(&s, &mut b);
    b.delete_range(
        table::BATCH_LOG,
        seq_key(&s, 0),
        seq_key(&s, base_seq.saturating_add(1)),
    );
    rec.tree_base = base;
    rec.tree_last = t.last_record();
    rec.pending_docs = t.pending_docs();
    put_rec(&mut b, table::SPACE, s.0.to_vec(), &rec);
    rules::mark(&mut b, &s, &rec);
    st.tree = None;
    crate::log::commit_tree(inner, cell, b).await?;
    *cell.rec.borrow_mut() = rec;
    st.tree = Some(t);
    crate::tree::invalidate(cell);
    rules::replayed(inner, cell);
    inner.pins.wake();
    receipts.finish(inner, s).await
}

/// [`process`] after records were verified. The log and the tree are good even
/// if a document stops the replay of a checkpoint. That is returned apart from
/// other errors, so that it does not hold back edits. The status shows it, and
/// neither records nor writes repeat the replay for a minute.
pub(crate) async fn process_verified(
    inner: &Inner,
    cell: &SpaceCell,
    st: &mut SpaceState,
) -> Result<Option<Error>, Error> {
    if cell.recent_checkpoint_stop(inner.now_ms()).is_some() {
        return Ok(None);
    }
    match process(inner, cell, st).await {
        Err(e) if e.is_document_stop() => Ok(Some(e)),
        r => r.map(|()| None),
    }
}

/// C-12.4 for every verified checkpoint entry after the base and within the verified log,
/// in keyring order: verified ones become the base (own checkpoints too, C-12.2 step 7),
/// false ones are objected to. Called with the space mutex held, after keyring and log
/// verification.
pub(crate) async fn process(
    inner: &Inner,
    cell: &SpaceCell,
    st: &mut SpaceState,
) -> Result<(), Error> {
    // Verification needs the same history as a rebuild. While this device
    // waits for missing data, let refresh own the retry schedule. Otherwise
    // each later checkpoint can repeat the failed replay on every write.
    if cell.is_faulted()
        || !crate::log::ensure_tree(inner, cell, st).await?
        || !rules::current(inner, cell).await?
    {
        return Ok(());
    }
    let Some(view) = cell.view() else {
        return Ok(());
    };
    let s = cell.id;
    let entries: Vec<(u32, fsync_proto::keyring::CheckpointBody)> = view
        .state
        .checkpoints()
        .map(|(n, b)| (n, b.clone()))
        .collect();
    for (n, body) in entries {
        let rec = cell.rec();
        let base_seq = rec.tree_base.map(|b| b.seq).unwrap_or(0);
        let is_base = rec
            .tree_base
            .is_some_and(|b| b.seq == body.seq && b.cp_id == body.manifest_id);
        if is_base
            || body.seq <= base_seq
            || body.seq > rec.seq
            || rec.objections.contains(&n)
            || inner.ckpt_seen.borrow().contains(&(s, n))
        {
            continue;
        }
        let r = async {
            match verify_entry(inner, cell, n, &body).await? {
                Verdict::Good(cp, keys) => {
                    let state = TreeState::from_checkpoint(
                        reader(inner, &s, &keys, &cp, &body.manifest_id),
                        cp.seq,
                    );
                    let base = TreeBase {
                        seq: cp.seq,
                        cp_id: body.manifest_id,
                        epoch: keys.epoch,
                    };
                    // Verified against a replay, so nothing differs.
                    let tree = VerifiedTree { state };
                    rebase(inner, cell, st, tree, Some(base), Scope::Suffix).await?;
                }
                Verdict::Bad(why) => object(inner, cell, n, &why).await?,
                Verdict::Skip => return Ok(false),
            }
            Ok(true)
        }
        .await;
        // The space mutex serializes verification. Remember the entry only
        // once it finishes so dropping this future leaves it eligible.
        if matches!(r, Ok(true)) {
            inner.ckpt_seen.borrow_mut().insert((s, n));
            continue;
        }
        match r {
            Err(e @ (Error::Offline | Error::Store(_) | Error::Tamper(_))) => return Err(e),
            // A gap in the retained log also rules out every later
            // checkpoint until refresh can replay the missing history.
            _ if cell.rebuild_failed.get().is_some() => break,
            // This device stopped, which says nothing about the checkpoint.
            // Show it and leave the entry for the delayed retry.
            Err(e) if e.is_document_stop() => {
                inner.checkpoint_wait(cell, Some(&e));
                return Err(e);
            }
            _ => {}
        }
    }
    inner.checkpoint_wait(cell, None);
    Ok(())
}

// ------------------------------------------------------------------ writing (C-12.2)

impl PageSink for ClientPages {
    /// Pages sealed by this client for its own checkpoints are `Page` blobs (C-11.1).
    async fn put_pages(&self, pages: &[SealedPage]) -> Result<(), PageError> {
        let inner = self
            .inner()
            .ok_or_else(|| PageError::Transport("client closed".into()))?;
        for p in pages {
            inner
                .db
                .blob_put(BlobKind::Page, &p.r#ref.id.0, &p.ciphertext)
                .await
                .map_err(|e| crate::tree::page_error(e.into()))?;
        }
        Ok(())
    }
}

/// Whether this account holds the checkpoint role at the current keyring (C-12.1).
pub(crate) fn may_checkpoint(inner: &Inner, cell: &SpaceCell) -> bool {
    let Some(id) = inner.identity.borrow().clone() else {
        return false;
    };
    cell.view().is_some_and(|v| {
        v.local_member(inner, &MemberId::from(id.account_id()))
            .is_some_and(|m| m.checkpointer || m.role.is_admin())
    })
}

/// A prepared checkpoint: entry fields and what to upload.
pub(crate) struct Prepared {
    pub seq: u64,
    pub head: fsync_proto::ids::Head,
    pub manifest_id: ManifestId,
    pub object: Vec<u8>,
    pub edges_hash: [u8; 32],
    pub state_hash: [u8; 32],
    pub root_page: ChunkId,
    pub pages: Vec<SealedPage>,
}

/// C-12.2 steps 1–3 under the space mutex: seal new pages (stored as `Page` blobs), the
/// `CheckpointRoot` under `K_ckpt(SEK_e)` with `e` the newest epoch before the entry.
async fn prepare(
    inner: &Inner,
    cell: &SpaceCell,
    st: &mut SpaceState,
    fake_state_hash: Option<[u8; 32]>,
) -> Result<Prepared, Error> {
    let s = cell.id;
    if !crate::log::ensure_tree(inner, cell, st).await? {
        return Err(Error::KeyUnavailable);
    }
    let view = cell.view().ok_or(Error::KeyUnavailable)?;
    let rec = cell.rec();
    let e = view.state.current_epoch().ok_or(Error::KeyUnavailable)?;
    let keys = Deriver::new(inner)
        .epoch_keys(&s, e)
        .ok_or(Error::KeyUnavailable)?;
    let SpaceState { tree, chunking } = st;
    let t = tree.as_mut().ok_or(Error::KeyUnavailable)?;
    // Step 1: PT-8.4. A checkpoint must never truncate unsnapshotted edits.
    if !t
        .state
        .unsafe_documents()
        .await
        .map_err(crate::tree::terr)?
        .is_empty()
    {
        return Err(Error::InvalidArgument(
            "documents changed since their last snapshot; checkpoint skipped".into(),
        ));
    }
    // Step 2.
    let scope = keys.plaintext(s);
    let encrypted;
    let sealer: &dyn fsync_prolly::PageSealer = match &scope {
        Some(scope) => scope,
        None => {
            encrypted = chunking.get(&keys.dk);
            &*encrypted
        }
    };
    let pages = if inner.config.policy.compact_pages {
        t.state
            .seal_checkpoint_with(&fsync_prolly::CompactPages(sealer))
            .await
    } else {
        t.state.seal_checkpoint_with(sealer).await
    }
    .map_err(crate::tree::terr)?;
    let store = ClientPages::new(inner, s, keys.confidentiality);
    store
        .put_pages(&pages.pages)
        .await
        .map_err(|e| Error::Protocol(e.to_string()))?;
    // Step 3.
    let mut cp = CheckpointRoot::from_root(rec.seq, &pages.root).map_err(crate::tree::terr)?;
    if let Some(f) = fake_state_hash {
        cp.state_hash = PageHash(f);
    }
    let (manifest_id, object) = match scope {
        Some(scope) => checkpoint::seal_plaintext(scope, e, &cp),
        None => checkpoint::seal(&keys.sek.checkpoint_key(), s, e, &cp),
    }
    .map_err(crate::tree::terr)?;
    inner
        .db
        .blob_put(BlobKind::Page, &manifest_id.0, &object)
        .await?;
    let (_, edges_hash) = checkpoint::edges(&cp);
    Ok(Prepared {
        seq: rec.seq,
        head: rec.head,
        manifest_id,
        object,
        edges_hash,
        state_hash: cp.state_hash.0,
        root_page: cp.root.id,
        pages: pages.pages,
    })
}

/// C-12.2 step 4 (PT-4.4): `chunks/have`, `PUT` of the new pages parent before children,
/// then the `CheckpointRoot`; edges bottom-up for every new page with a non-empty edge list,
/// then the `CheckpointRoot`'s `[root page]`. `locality = tree_locality(STK)`.
pub(crate) async fn upload(
    inner: &Inner,
    t: &crate::objects::upload::Target,
    locality: [u8; 32],
    p: &Prepared,
) -> Result<(), Error> {
    use crate::objects::upload::{have, put_group, register_edges};
    let mut ids: Vec<ChunkId> = p.pages.iter().rev().map(|x| x.r#ref.id).collect();
    ids.push(ChunkId(p.manifest_id.0));
    let held = have(inner, t, &ids).await?;
    // Borrowed from `p` (no second copy of the pages, PORT-7); held pages are skipped
    // before their bytes are touched.
    let mut group: Vec<(ChunkId, [u8; 32], &[u8])> = Vec::new();
    let mut bytes = 0u64;
    let items = p
        .pages
        .iter()
        .rev()
        .map(|x| (x.r#ref.id, x.ciphertext.as_slice()))
        .chain(std::iter::once((
            ChunkId(p.manifest_id.0),
            p.object.as_slice(),
        )));
    for (id, ct) in items {
        if held.contains(&id) {
            continue;
        }
        if !group.is_empty() && bytes + ct.len() as u64 > crate::config::UPLOAD_REQUEST_MAX {
            put_group(inner, t, &group).await?;
            group.clear();
            bytes = 0;
        }
        bytes += ct.len() as u64;
        group.push((id, locality, ct));
    }
    if !group.is_empty() {
        put_group(inner, t, &group).await?;
    }
    for page in &p.pages {
        if !page.edges.is_empty() {
            register_edges(
                inner,
                t,
                &ManifestId(page.r#ref.id.0),
                &page.edges,
                &fsync_proto::ids::EdgesHash(page.edges_hash),
            )
            .await?;
        }
    }
    register_edges(
        inner,
        t,
        &p.manifest_id,
        &[p.root_page],
        &fsync_proto::ids::EdgesHash(p.edges_hash),
    )
    .await
}

/// Sign the prepared tree and the current log anchor as distinct positions.
fn checkpoint_request(
    cell: &SpaceCell,
    id: &crate::inner::Identity,
    p: &Prepared,
    lease: Option<String>,
) -> Result<(u32, Vec<u8>), Error> {
    let s = cell.id;
    let view = cell.view().ok_or(Error::KeyUnavailable)?;
    let rec = cell.rec();
    let entry = crate::keyring::build::sign_entry(
        crate::keyring::build::Position {
            space_id: s,
            n: view.state.len(),
            prev: fsync_proto::ids::Hash32(view.state.head_hash().0),
            log_seq: rec.seq,
            log_head: rec.head,
        },
        KeyringBody::Checkpoint(fsync_proto::keyring::CheckpointBody {
            seq: p.seq,
            head: p.head,
            edges_hash: fsync_proto::ids::EdgesHash(p.edges_hash),
            state_hash: fsync_proto::ids::Hash32(p.state_hash),
            manifest_id: p.manifest_id,
        }),
        &crate::keyring::build::Signer {
            account_id: id.account_id(),
            device_id: id.device_id(),
            dsig: &id.creds.keys.sig,
        },
    )?;
    let n = entry.n;
    let mut expect = std::collections::BTreeMap::new();
    expect.insert(s, rec.head);
    let body = crate::keyring::build::encode_append(vec![entry], Vec::new(), expect, lease)?;
    Ok((n, body))
}

/// C-12.2: writes a checkpoint of the space at its verified position, retrying
/// `head_conflict`/`stale_keyring` after catching up and taking a lease (admins) after
/// `HEAD_CONFLICT_RETRIES`; the entry is verified from the server like any other and the
/// state rebased onto it (step 7). `fake_state_hash` is the C-2.12 test hook.
pub(crate) async fn write(
    inner: &Inner,
    cell: &SpaceCell,
    fake_state_hash: Option<[u8; 32]>,
) -> Result<crate::CheckpointInfo, Error> {
    write_when_ready(
        inner,
        cell,
        Reason::Requested(fake_state_hash),
        Mode::Foreground,
    )
    .await?
    .ok_or_else(|| Error::Protocol("foreground checkpoint was deferred".into()))
}

/// The checkpoint owed by the history-break duty at `key`, if it still is.
pub(crate) async fn write_duty(
    inner: &Inner,
    cell: &SpaceCell,
    key: &[u8],
    mode: Mode,
) -> Result<(), Error> {
    write_when_ready(inner, cell, Reason::Duty(key), mode)
        .await
        .map(|_| ())
}

/// Whether a checkpoint may wait for the outbox.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// Settle document edits and snapshots first.
    Foreground,
    /// The sync loop also services remote changes and shutdown, and the
    /// outbox worker cannot wait for itself. Leave a snapshot to the worker,
    /// which tries again as soon as it lands.
    Background,
}

enum Reason<'a> {
    Requested(Option<[u8; 32]>),
    Cadence,
    Duty(&'a [u8]),
}

impl Reason<'_> {
    /// Another attempt or member may have written the checkpoint meanwhile.
    async fn holds(&self, inner: &Inner, cell: &SpaceCell) -> Result<bool, Error> {
        Ok(match self {
            Reason::Requested(_) => true,
            Reason::Cadence => due(inner, &cell.rec()),
            Reason::Duty(key) => inner
                .db
                .get(crate::store::table::BREAK_DUTY, key)
                .await?
                .is_some(),
        })
    }
}

/// `None` when the checkpoint was deferred or is no longer needed. The
/// verified tree alone decides whether it is safe: local drafts, blocked
/// writes and running uploads are not part of it.
async fn write_when_ready(
    inner: &Inner,
    cell: &SpaceCell,
    reason: Reason<'_>,
    mode: Mode,
) -> Result<Option<crate::CheckpointInfo>, Error> {
    let background = mode == Mode::Background;
    let s = cell.id;
    let id = inner.ready_identity()?;
    if !may_checkpoint(inner, cell) {
        return Err(Error::InvalidArgument(
            "this account does not hold the checkpoint role here".into(),
        ));
    }
    use crate::document::snapshot::{self, Progress};
    let _attempt = if background {
        let Some(attempt) = cell.checkpoint.try_lock() else {
            return Ok(None);
        };
        attempt
    } else {
        let attempt = cell.checkpoint.lock().await;
        snapshot::settle_pending(inner, cell).await?;
        attempt
    };
    let fake_state_hash = match reason {
        Reason::Requested(fake) => fake,
        _ => None,
    };
    let mut previous = None;
    let mut conflicts = 0u32;
    let mut lease: Option<String> = None;
    loop {
        cell.check_not_faulted()?;
        let mut st = cell.state.lock().await;
        if !reason.holds(inner, cell).await? {
            return Ok(None);
        }
        let requested = matches!(reason, Reason::Requested(_));
        if !rules::refresh(inner, cell, &mut st, requested).await? {
            return Err(Error::InvalidArgument(
                "This device cannot replay its local history, so it cannot vouch for a checkpoint."
                    .into(),
            ));
        }
        let progress = snapshot::stage(inner, cell, &mut st, previous, background).await?;
        if !matches!(progress, Progress::Safe) {
            // Sending and then verifying the signed snapshot requires this
            // same space lock. Recheck the tree after concurrent edits.
            drop(st);
            if background {
                // Staging woke the outbox worker. Keep the due time.
                return Ok(None);
            }
            crate::outbox::settle(inner, cell).await?;
            if let Progress::Submitted(node, state) = progress {
                previous = Some((node, state));
            }
            continue;
        }
        let p = prepare(inner, cell, &mut st, fake_state_hash).await?;
        let keys = any_keys(inner, cell)?;
        crate::checkpoint::upload(
            inner,
            &crate::objects::upload::Target::of(cell),
            keys.stk.tree_locality(),
            &p,
        )
        .await?;
        // Step 5.
        let (n, body) = checkpoint_request(cell, &id, &p, lease.take())?;
        let r = inner.api.keyring_append(body).await;
        match r {
            Ok(_) => {}
            Err(Error::Server { code, .. })
                if matches!(code, ErrorCode::HeadConflict | ErrorCode::StaleKeyring) =>
            {
                drop(st);
                conflicts += 1;
                crate::sync_loop::catch_up(inner, cell).await?;
                if conflicts >= crate::config::HEAD_CONFLICT_RETRIES {
                    // Step 6: an admin takes a lease; a plain checkpointer gives up.
                    let admin = cell.view().is_some_and(|v| {
                        v.state
                            .role_at(v.state.len(), &MemberId::from(id.account_id()))
                            .is_some_and(|r| r.is_admin())
                    });
                    if !admin || conflicts > crate::config::HEAD_CONFLICT_RETRIES + 1 {
                        return Err(Error::server(fsync_proto::Problem::new(
                            code,
                            "checkpoint kept conflicting",
                        )));
                    }
                    lease = Some(inner.api.lease(&s, cell.base()).await?.lease_id);
                }
                continue;
            }
            Err(e) if e.outcome_unknown() => {
                // C-17.1: re-read the keyring; if the entry is there, it committed.
                drop(st);
                crate::sync_loop::catch_up(inner, cell).await?;
                let committed = cell.view().is_some_and(|v| {
                    v.state
                        .checkpoints()
                        .any(|(_, b)| b.manifest_id == p.manifest_id)
                });
                if !committed {
                    return Err(e);
                }
                return Ok(Some(crate::CheckpointInfo {
                    keyring_n: n,
                    seq: p.seq,
                    signed_at_ms: inner.now_ms(),
                    objections: 0,
                }));
            }
            Err(e) => return Err(e),
        }
        // Step 7: verified from the server like anyone's; then rebased.
        let r = crate::keyring::fetch_keyring(inner, cell).await;
        crate::log::guard(inner, cell, r).await?;
        match process(inner, cell, &mut st).await {
            // It is published. The status shows that verification is pending.
            Err(e) if e.is_document_stop() => {}
            r => r?,
        }
        drop(st);
        inner.ckpt_due.borrow_mut().remove(&s);
        cell.snapshots.borrow_mut().clear();
        return Ok(Some(crate::CheckpointInfo {
            keyring_n: n,
            seq: p.seq,
            signed_at_ms: inner.now_ms(),
            objections: 0,
        }));
    }
}

// ------------------------------------------------------------------ cadence (C-12.1)

/// C-12.1: whether the space is due, given the newest verified checkpoint `last`.
pub(crate) fn due(inner: &Inner, rec: &crate::store::SpaceRecord) -> bool {
    let Some(last) = rec.last_ckpt else {
        return false;
    };
    let p = &inner.config.policy;
    rec.seq > last.seq
        && (rec.seq - last.seq >= p.checkpoint_every_batches
            || inner.now_ms().saturating_sub(last.at_ms) >= p.checkpoint_every_ms)
}

/// C-12.1 evaluation for one space (after each verified commit and every 60 s): when the
/// condition first holds, wait `CHECKPOINT_JITTER` and re-check, then checkpoint.
pub(crate) async fn tick(inner: &Inner, cell: &SpaceCell, mode: Mode) -> Result<(), Error> {
    let s = cell.id;
    if cell.is_faulted()
        || !matches!(*cell.status.borrow(), SpaceStatus::Ok)
        || !may_checkpoint(inner, cell)
        || !due(inner, &cell.rec())
    {
        inner.ckpt_due.borrow_mut().remove(&s);
        return Ok(());
    }
    let now = inner.now_ms();
    let at = *inner.ckpt_due.borrow_mut().entry(s).or_insert_with(|| {
        let j = fsync_crypto::rng::u32().map(u64::from).unwrap_or(0);
        now + j * crate::config::CHECKPOINT_JITTER_MS / (u64::from(u32::MAX) + 1)
    });
    if now < at || mode == Mode::Background && cell.checkpoint.try_lock().is_none() {
        return Ok(());
    }
    // Re-check after the jitter: another member may have checkpointed.
    crate::sync_loop::catch_up(inner, cell).await?;
    if !due(inner, &cell.rec()) {
        inner.ckpt_due.borrow_mut().remove(&s);
        return Ok(());
    }
    match write_when_ready(inner, cell, Reason::Cadence, mode).await {
        Ok(_) => Ok(()),
        Err(Error::InvalidArgument(_)) => {
            inner.ckpt_due.borrow_mut().remove(&s);
            Ok(())
        }
        Err(e) => Err(e),
    }
}
