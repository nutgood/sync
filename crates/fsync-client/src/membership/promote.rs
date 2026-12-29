//! Promotion (client.md C-14.2, spec 7.5): a node that is not a space root becomes the root
//! of a new mounted space `S'`, committed with the parent's `mount`/`moved`/`delete` batches
//! in one `POST /v1/keyring` (C-22 SI-21).

use std::collections::BTreeMap;

use fsync_crypto::kem::KemKeyPair;
use fsync_crypto::secret::{DedupKey, KeySeed, SpaceEpochKey, SpaceTagKey};
use fsync_proto::ErrorCode;
use fsync_proto::codec::{Bytes, Encode};
use fsync_proto::ids::{
    self, AccountId, EdgesHash, HEAD_0, Hash32, MOVED_MARKER, NodeId, NodeTag, SpaceId, VersionId,
};
use fsync_proto::keyring::state::{AtMinChainLen, KeyringState};
use fsync_proto::keyring::{CheckpointBody, GenesisBody, KeyringBody, MemberRecord, WrapUse};
use fsync_proto::log::Batch;
use fsync_proto::op::{
    MountBody, MountPlain, MovedBody, MovedPlain, OpPlain, PayloadBody, VersionBody, VersionPlain,
};
use fsync_tree::checkpoint::{self, CheckpointRoot};
use fsync_tree::{NodeRecord, PARAMS_V1, ROOT, TreeOp, kind, tree_keys};

use crate::error::Error;
use crate::host::{BlobKind, WriteBatch};
use crate::inner::{Identity, Inner, KeyringView, SpaceCell, SpaceState};
use crate::keyring::build::{
    EpochSecrets, Position, encode_append, epoch_body, parent_wrap, sign_entry,
};
use crate::keyring::change::signer;
use crate::keyring::keys::{Deriver, EpochKeys};
use crate::log::build::{build_batch, build_batch_in_epoch, plain_tree};
use crate::objects::{Material, plain_op};
use crate::store::{PlainOp, Promotion, SpaceRecord, put_rec, table};

/// What one attempt built.
struct Plan {
    body: Vec<u8>,
    child: SpaceId,
    child_batches: u64,
    reservation: Promotion,
    namespace: String,
    owner: AccountId,
}

/// Save a small receipt under the state lock before sending the request.
/// A timeout says nothing about whether the append will reach the server.
/// Each attempt at this exact head remains possible until that head changes.
async fn prepare(inner: &Inner, cell: &SpaceCell, attempt: Promotion) -> Result<(), Error> {
    let mut rec = cell.rec();
    let pending = rec.pending_promotion.get_or_insert_default();
    pending.retain(|p| p.base == rec.seq);
    pending.push(attempt);
    save(inner, cell, rec).await
}

/// A rejection rules out only this request. An earlier timed-out request
/// may still be in flight at the same head.
async fn reject(inner: &Inner, cell: &SpaceCell, attempt: &Promotion) -> Result<(), Error> {
    let mut rec = cell.rec();
    if let Some(pending) = &mut rec.pending_promotion {
        pending.retain(|p| p != attempt);
        if pending.is_empty() {
            rec.pending_promotion = None;
        }
    }
    save(inner, cell, rec).await
}

async fn save(inner: &Inner, cell: &SpaceCell, rec: SpaceRecord) -> Result<(), Error> {
    let mut b = WriteBatch::default();
    put_rec(&mut b, table::SPACE, cell.id.0.to_vec(), &rec);
    inner.db.commit(b).await?;
    *cell.rec.borrow_mut() = rec;
    Ok(())
}

/// C-14.2 steps 1–7 for node `x` of `parent`; returns `S'`. Retries `head_conflict` after
/// catching up, with a lease (admins) after `HEAD_CONFLICT_RETRIES`.
pub(crate) async fn promote(inner: &Inner, parent: SpaceId, x: NodeId) -> Result<SpaceId, Error> {
    let id = inner.ready_identity()?;
    let pcell = inner.space_cell(&parent).ok_or(Error::NotFound)?;
    pcell.check_not_faulted()?;
    crate::outbox::settle(inner, &pcell).await?;
    let mut conflicts = 0u32;
    let mut lease: Option<String> = None;
    loop {
        let covered = crate::sync_loop::catch_up_covered(inner, &pcell).await?;
        let mut st = pcell.state.lock().await;
        if !covered {
            return Err(Error::server(fsync_proto::Problem::new(
                ErrorCode::Unavailable,
                "waiting for a previous promotion",
            )));
        }
        if let Some(child) = recovered_mount(&pcell, &st, x).await? {
            drop(st);
            if inner.space_cell(&child).is_none() {
                crate::sync_loop::refresh_spaces(inner).await?;
            }
            let ccell = inner.space_cell(&child).ok_or(Error::NotFound)?;
            crate::sync_loop::catch_up(inner, &ccell).await?;
            if ccell
                .view()
                .is_some_and(|v| v.state.parent() == Some(parent))
            {
                return Ok(child);
            }
            return Err(Error::NotFound);
        }
        if pcell.recovered_mounts.borrow().contains_key(&x) {
            // The original mount is no longer visible. Fail closed even if
            // a different item now occupies the same path.
            return Err(Error::NotFound);
        }
        if !crate::outbox::active_intents(inner, &parent)
            .await?
            .is_empty()
        {
            return Err(Error::InvalidArgument(
                "finish pending writes before sharing".into(),
            ));
        }
        let plan = build(inner, &pcell, &mut st, x, &id, lease.take()).await?;
        prepare(inner, &pcell, plan.reservation.clone()).await?;
        match inner.api.keyring_append(plan.body).await {
            Ok(_) => {}
            Err(Error::Server { code, .. })
                if matches!(code, ErrorCode::HeadConflict | ErrorCode::StaleKeyring) =>
            {
                reject(inner, &pcell, &plan.reservation).await?;
                drop(st);
                conflicts += 1;
                if conflicts > crate::config::HEAD_CONFLICT_RETRIES + 1 {
                    return Err(Error::server(fsync_proto::Problem::new(
                        code,
                        "promotion kept conflicting",
                    )));
                }
                if conflicts >= crate::config::HEAD_CONFLICT_RETRIES {
                    lease = Some(inner.api.lease(&parent, pcell.base()).await?.lease_id);
                }
                continue;
            }
            Err(e) if e.outcome_unknown() => {
                // Keep new signatures behind the probe. A failed probe
                // leaves the receipt for the next verified pull.
                if inner.api.space_get(&plan.child, None).await.is_err() {
                    return Err(e);
                }
            }
            Err(e) => {
                // A malformed reply or a local error is not proof of rejection.
                if matches!(
                    e,
                    Error::Server { .. } | Error::QuotaExceeded | Error::TxTooLarge
                ) {
                    reject(inner, &pcell, &plan.reservation).await?;
                }
                return Err(e);
            }
        }

        // C-5.3 item 3. Use the sequence that was actually signed, and
        // preserve any verified child a concurrent listing already found.
        let mut prec = pcell.rec();
        prec.device_seq = prec.device_seq.max(plan.reservation.through);
        let installing = inner.install_lock.lock().await;
        let mut b = WriteBatch::default();
        prec.pending_promotion = None;
        put_rec(&mut b, table::SPACE, parent.0.to_vec(), &prec);
        let (ccell, added) = if let Some(cell) = inner.space_cell(&plan.child) {
            (cell, false)
        } else {
            let mut rec = SpaceRecord::new(plan.namespace, plan.owner, Some(parent));
            rec.device_seq = plan.child_batches;
            put_rec(&mut b, table::SPACE, plan.child.0.to_vec(), &rec);
            (SpaceCell::new(plan.child, rec), true)
        };
        inner.db.commit(b).await?;
        *pcell.rec.borrow_mut() = prec;
        if added {
            inner.spaces.borrow_mut().insert(plan.child, ccell.clone());
        }
        drop(installing);
        drop(st);
        if let Err(e) = async {
            crate::sync_loop::catch_up(inner, &pcell).await?;
            crate::sync_loop::catch_up(inner, &ccell).await
        }
        .await
        {
            // The append succeeded, but a follow-up read failed.
            pcell
                .recovered_mounts
                .borrow_mut()
                .insert(x, (plan.reservation.mount, plan.child));
            return Err(e);
        }
        if added {
            inner.wake(crate::inner::Wake::Followed);
            inner.emit(crate::events::Event::SpaceAdded { space: plan.child });
        } else if !ccell.rec.borrow().followed {
            // Account-wide reconciliation can discover a child before
            // namespace-scoped listing. Let the listing decide whether to follow.
            inner.wake(crate::inner::Wake::Refresh);
        }
        return Ok(plan.child);
    }
}

/// A retry may reuse a committed mount, never a different object that
/// happens to have taken the same path while the caller was offline.
async fn recovered_mount(
    cell: &SpaceCell,
    st: &SpaceState,
    node: NodeId,
) -> Result<Option<SpaceId>, Error> {
    let candidate = cell.recovered_mounts.borrow().get(&node).copied();
    let (Some(tree), Some((mount, child))) = (st.tree.as_ref(), candidate) else {
        return Ok(None);
    };
    if tree
        .state
        .record(node)
        .await
        .map_err(crate::tree::terr)?
        .is_some_and(|r| r.moved_to == Some(child))
        && tree
            .state
            .record(mount)
            .await
            .map_err(crate::tree::terr)?
            .is_some_and(|r| r.mount == Some(child))
        && tree
            .state
            .path(mount)
            .await
            .map_err(crate::tree::terr)?
            .is_some()
    {
        return Ok(Some(child));
    }
    Ok(None)
}

fn pos(space: SpaceId, n: u32, prev: Hash32) -> Position {
    Position {
        space_id: space,
        n,
        prev,
        log_seq: 0,
        log_head: HEAD_0,
    }
}

/// One attempt (C-14.2 steps 1–6) under the parent's mutex.
async fn build(
    inner: &Inner,
    pcell: &SpaceCell,
    st: &mut SpaceState,
    x: NodeId,
    id: &Identity,
    lease: Option<String>,
) -> Result<Plan, Error> {
    let parent = pcell.id;
    if x == ROOT {
        return Err(Error::InvalidArgument("the root is already a space".into()));
    }
    if !crate::log::ensure_tree(inner, pcell, st).await? {
        return Err(Error::KeyUnavailable);
    }
    let pview = pcell.view().ok_or(Error::KeyUnavailable)?;
    let prec = pcell.rec();
    let me = fsync_proto::ids::MemberId::from(id.account_id());
    if !pview
        .local_member(inner, &me)
        .is_some_and(|m| m.role.is_admin())
    {
        return Err(Error::InvalidArgument("only admins promote nodes".into()));
    }
    let t = st.tree.as_ref().ok_or(Error::KeyUnavailable)?;
    // Step 1: X and its live descendants.
    let xr = t
        .state
        .record(x)
        .await
        .map_err(crate::tree::terr)?
        .ok_or(Error::NotFound)?;
    if !xr.listed(x) {
        return Err(Error::NotFound);
    }
    let mut d: Vec<(NodeId, NodeRecord)> = vec![(x, xr.clone())];
    d.extend(crate::tree::live_descendants(&t.state, x).await?);
    if d.iter().any(|(_, r)| r.kind == kind::MOUNT) {
        return Err(Error::InvalidArgument(
            "A subtree containing another mounted space cannot be promoted".into(),
        ));
    }
    let members: Vec<MemberRecord> = pview
        .state
        .members_at(pview.state.len())
        .filter(|r| r.kind.is_account())
        .map(|r| MemberRecord {
            inherited: true,
            first_epoch: 0,
            link: None,
            ..r.clone()
        })
        .collect();
    // Step 2: genesis', epoch 0', checkpoint'.
    let secrets = EpochSecrets {
        sek: SpaceEpochKey::generate()?,
        stk: SpaceTagKey::generate()?,
        dk: DedupKey::generate()?,
        mount_seed: KeySeed::generate()?,
    };
    let mount = KemKeyPair::from_seed(&secrets.mount_seed);
    let sg = signer(id);
    let genesis = sign_entry(
        pos(SpaceId::default(), 0, Hash32::default()),
        KeyringBody::Genesis(GenesisBody {
            confidentiality: pview.state.confidentiality(),
            parent: Some(parent),
            members,
            min_suite: 1,
            namespace: pview.state.namespace().to_string(),
            mount_public: Bytes(mount.public_key().as_bytes().to_vec()),
        }),
        &sg,
    )?;
    let child = ids::space_id(&genesis);
    let mut e0 = epoch_body(&child, 0, &secrets, &[], None, None)?;
    let pmount = pview
        .state
        .mount_public_at(pview.state.len())
        .0
        .as_bytes()
        .to_vec();
    e0.parent_wrap = Some(parent_wrap(
        &child,
        0,
        &parent,
        &pmount,
        secrets.sek.expose_secret(),
        WrapUse::Epoch,
    )?);
    let epoch0 = sign_entry(
        pos(child, 1, Hash32(genesis.hash().0)),
        KeyringBody::Epoch(e0),
        &sg,
    )?;
    // Step 3: the seq-0 tree (structure, names, metadata; no heads).
    let mut records: BTreeMap<NodeId, NodeRecord> = BTreeMap::new();
    let name = xr.name.clone().unwrap_or_default();
    let mut root = NodeRecord {
        parent: None,
        name: None,
        kind: xr.kind,
        deleted: false,
        moved_to: None,
        mount: None,
        meta: xr.meta.clone(),
        heads: Vec::new(),
        doc: None,
    };
    // The mount and its parent-only attributes must be created in the same
    // transaction, even when sharing is interrupted after promotion.
    let mut mount_meta = BTreeMap::new();
    if let Some(prefix) = inner
        .config
        .policy
        .mount_meta_prefix
        .as_deref()
        .filter(|s| !s.is_empty())
    {
        root.meta.retain(|key, value| {
            if key.starts_with(prefix) {
                mount_meta.insert(key.clone(), Some(value.clone()));
                false
            } else {
                true
            }
        });
    }
    root.meta.insert(
        crate::SPACE_NAME_FIELD.to_string(),
        crate::MetaValue::Text(name.clone()).to_bytes(),
    );
    records.insert(ROOT, root);
    for (n, r) in d.iter().skip(1) {
        let p = r.parent.map(|p| if p == x { ROOT } else { p });
        records.insert(
            *n,
            NodeRecord {
                parent: p,
                heads: Vec::new(),
                doc: None,
                deleted: false,
                moved_to: None,
                ..r.clone()
            },
        );
    }
    // A promoted document begins a new causal history. A shared recipient
    // must not recover private drafts or old tags from its initial CRDT.
    for record in records.values_mut() {
        if record.kind == kind::DOCUMENT {
            record
                .meta
                .retain(|k, _| !k.starts_with("fsync.document.tag."));
        }
    }
    let scope = fsync_chunk::plaintext::Plaintext::scope(pview.state.confidentiality(), child);
    let chunking;
    let sealer: &dyn fsync_prolly::PageSealer = match &scope {
        Some(scope) => scope,
        None => {
            chunking = fsync_chunk::SpaceChunking::new(&secrets.dk);
            &*chunking
        }
    };
    let (root_ref, pages) =
        fsync_tree::build::build(&tree_keys(&secrets.stk), PARAMS_V1, Some(sealer), &records)
            .map_err(crate::tree::terr)?;
    let cp = CheckpointRoot::from_root(0, &root_ref).map_err(crate::tree::terr)?;
    let (cp_id, cp_obj) = match scope {
        Some(scope) => checkpoint::seal_plaintext(scope, 0, &cp),
        None => checkpoint::seal(&secrets.sek.checkpoint_key(), child, 0, &cp),
    }
    .map_err(crate::tree::terr)?;
    for p in &pages {
        inner
            .db
            .blob_put(BlobKind::Page, &p.r#ref.id.0, &p.ciphertext)
            .await?;
    }
    inner.db.blob_put(BlobKind::Page, &cp_id.0, &cp_obj).await?;
    let (_, edges_hash) = checkpoint::edges(&cp);
    // Uploaded and registered through the parent's paths (S' does not exist yet).
    crate::checkpoint::upload(
        inner,
        &crate::objects::upload::Target::of(pcell),
        secrets.stk.tree_locality(),
        &crate::checkpoint::Prepared {
            seq: 0,
            head: HEAD_0,
            manifest_id: cp_id,
            object: cp_obj,
            edges_hash,
            state_hash: cp.state_hash.0,
            root_page: cp.root.id,
            pages,
        },
    )
    .await?;
    let ckpt = sign_entry(
        pos(child, 2, Hash32(epoch0.hash().0)),
        KeyringBody::Checkpoint(CheckpointBody {
            seq: 0,
            head: HEAD_0,
            edges_hash: EdgesHash(edges_hash),
            state_hash: Hash32(cp.state_hash.0),
            manifest_id: cp_id,
        }),
        &sg,
    )?;
    // The child's verified view of its three entries, and its epoch-0 keys.
    let look = AtMinChainLen(|a: &AccountId| inner.chain(a));
    let (mut cstate, _) = KeyringState::genesis(&genesis.to_cbor(), &look)
        .map_err(|e| Error::Protocol(format!("built genesis rejected: {e}")))?;
    for e in [&epoch0, &ckpt] {
        cstate
            .apply(&e.to_cbor(), &look)
            .map_err(|err| Error::Protocol(format!("built entry rejected: {err}")))?;
    }
    let cview = KeyringView {
        state: cstate,
        entries: [&genesis, &epoch0, &ckpt]
            .iter()
            .map(|e| std::rc::Rc::new((*e).clone()))
            .collect(),
    };
    let ckeys = EpochKeys {
        confidentiality: pview.state.confidentiality(),
        epoch: 0,
        sek: secrets.sek.clone(),
        stk: secrets.stk.clone(),
        dk: secrets.dk.clone(),
        mount_seed: secrets.mount_seed.clone(),
        persisted: core::cell::Cell::new(false),
    };
    let max = inner.api.instance()?.limits.max_batch_bytes;
    // Step 5: S' version batches (one op per content head, parents = []).
    let mut cops: Vec<PlainOp> = Vec::new();
    for (n, r) in &d {
        let cn = if *n == x { ROOT } else { *n };
        if r.doc.is_some() {
            let source = crate::document::snapshot::load(inner, pcell, &t.state, *n).await?;
            let (_, updates) = source.fresh_copy(id.device_id(), None).map_err(|e| {
                Error::InvalidArgument(format!("Could not copy the current document: {e}"))
            })?;
            for update in updates {
                cops.push(plain_op(
                    &OpPlain::Doc,
                    &PayloadBody::Doc(Bytes(update)),
                    Some(cn),
                ));
            }
        }
        let tag = NodeTag(secrets.stk.node_tag(&cn.0));
        let mut seen = Vec::new();
        for h in &r.heads {
            if h.kind != fsync_tree::HeadKind::Version {
                continue;
            }
            let m =
                crate::versions::material(inner, &parent, &t.state, *n, VersionId(h.version_id))
                    .await?;
            if seen.contains(&m.manifest_id) {
                continue;
            }
            seen.push(m.manifest_id);
            cops.push(version_op(cn, tag, &m, r.name.clone().unwrap_or_default()));
        }
    }
    let mut crec = SpaceRecord::new(
        pview.state.namespace().to_string(),
        pview.state.owner(),
        Some(parent),
    );
    let mut batches: Vec<Batch> = Vec::new();
    for group in pack(cops, max) {
        let b = build_batch_in_epoch(&child, &cview, &ckeys, id, &crec, &group, max)?;
        crec.device_seq += 1;
        batches.push(b.batch);
    }
    let child_batches = batches.len() as u64;
    // Step 4: parent batches: mount, moved for every node of D, tree delete of X.
    let pe = pview.state.current_epoch().ok_or(Error::KeyUnavailable)?;
    let pkeys = Deriver::new(inner)
        .epoch_keys(&parent, pe)
        .ok_or(Error::KeyUnavailable)?;
    let mut pops: Vec<PlainOp> = Vec::new();
    let mount_node = crate::objects::new_node_id()?;
    pops.push(plain_op(
        &OpPlain::Mount(MountPlain { child_space: child }),
        &PayloadBody::Mount(MountBody {
            name: name.clone(),
            parent: xr.parent.unwrap_or(ROOT),
            node_id: mount_node,
            child_space: child,
        }),
        Some(mount_node),
    ));
    if !mount_meta.is_empty() {
        pops.push(crate::log::build::plain_meta(&fsync_tree::MetaOp {
            node: mount_node,
            set: mount_meta,
        }));
    }
    for (n, r) in &d {
        let mut parents: Vec<VersionId> = r.heads.iter().map(|h| VersionId(h.version_id)).collect();
        parents.sort();
        let tag = NodeTag(pkeys.stk.node_tag(&n.0));
        pops.push(plain_op(
            &OpPlain::Moved(MovedPlain {
                version_id: ids::version_id(&tag, &MOVED_MARKER, &parents),
                parents,
            }),
            &PayloadBody::Moved(MovedBody {
                node_id: *n,
                dest_space: child,
            }),
            Some(*n),
        ));
    }
    pops.push(plain_tree(&TreeOp::Delete { node: x }));
    let mut prec2 = prec.clone();
    for group in pack(pops, max) {
        let b = build_batch(&parent, &pview, &pkeys, id, &prec2, &group, max)?;
        prec2.device_seq += 1;
        batches.push(b.batch);
    }
    // Mount is always the first parent operation.
    let reservation = Promotion {
        base: prec.seq,
        node: x,
        child,
        mount: mount_node,
        first: batches[child_batches as usize].id(),
        through: prec2.device_seq,
    };
    // Step 6: one request, `expect` on the parent only.
    let mut expect = BTreeMap::new();
    expect.insert(parent, prec.head);
    let body = encode_append(vec![genesis, epoch0, ckpt], batches, expect, lease)?;
    Ok(Plan {
        body,
        child,
        child_batches,
        reservation,
        namespace: pview.state.namespace().to_string(),
        owner: pview.state.owner(),
    })
}

/// A `version` op of `m` on `node` with no parents (C-14.2 step 5).
fn version_op(node: NodeId, tag: NodeTag, m: &Material, name: String) -> PlainOp {
    let version_id = ids::version_id(&tag, &m.manifest_id.0, &[]);
    let plain = OpPlain::Version(VersionPlain {
        parents: Vec::new(),
        edges_hash: m.edges_hash,
        version_id,
        manifest_id: m.manifest_id,
    });
    let body = PayloadBody::Version(VersionBody {
        name: if m.name.is_empty() {
            name
        } else {
            m.name.clone()
        },
        size: m.size,
        mtime: m.mtime,
        fk_wrap: [0; fsync_crypto::wrap::SYM_WRAP_LEN],
        node_id: node,
        media_type: m.media_type.clone(),
    });
    let mut op = plain_op(&plain, &body, Some(node));
    op.fk = Some(*m.fk.expose_secret());
    op
}

/// Splits ops into consecutive groups that fit one batch (C-3.7 estimate).
fn pack(ops: Vec<PlainOp>, max: u64) -> Vec<Vec<PlainOp>> {
    let mut out: Vec<Vec<PlainOp>> = Vec::new();
    for op in ops {
        let fits = out
            .last()
            .is_some_and(|g| crate::tx_estimate(g) + crate::op_estimate(&op) <= max);
        if !fits {
            out.push(Vec::new());
        }
        if let Some(g) = out.last_mut() {
            g.push(op);
        }
    }
    out
}
