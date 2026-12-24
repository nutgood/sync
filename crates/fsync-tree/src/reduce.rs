//! The reducer (PT-7): applies one op in log order to a [`TreeState`].
//!
//! Every op reads what it needs through the overlay and the base, computes its writes into a
//! buffer, and commits them only if it takes effect. A failed condition is
//! `Outcome::NoEffect` and leaves the state unchanged; a store or integrity error leaves it
//! unchanged too (nothing is committed and the position does not advance).

use std::collections::BTreeMap;

use fsync_prolly::PageStore;

use crate::keys::{self, valid_name};
use crate::payload::meta_valid;
use crate::record::{DocSnapshot, DocState, Head, HeadKind, NodeRecord};
use crate::{
    DocInput, FK_WRAP_LEN, Input, MAX_RECORD, MAX_WALK, MetaOp, MountInput, NoEffect, NodeId,
    OpPos, Outcome, ROOT, RewrapInput, SnapshotInput, TreeError, TreeOp, TreeState, VersionInput,
    kind, opaque_doc_step,
};

type Writes = BTreeMap<Vec<u8>, Option<Vec<u8>>>;
/// `Ok(())` = applied; `Err(reason)` = no effect.
type Step = Result<(), NoEffect>;

macro_rules! need {
    ($cond:expr, $reason:expr) => {
        if !$cond {
            return Ok(Err($reason));
        }
    };
}

/// Encodes `rec` under `id` into `w`, enforcing the 65,536-byte record limit (PT-5.3).
fn put_record(w: &mut Writes, id: NodeId, rec: &NodeRecord) -> Step {
    let b = rec.encode();
    if b.len() > MAX_RECORD {
        return Err(NoEffect::RecordTooLarge);
    }
    w.insert(keys::node_key(id).to_vec(), Some(b));
    Ok(())
}

/// "Update listing" (PT-7.1): delete the old listing key if listed before, put the new one
/// if listed after (nothing when unchanged).
fn update_listing(w: &mut Writes, id: NodeId, old: Option<&NodeRecord>, new: &NodeRecord) {
    let old_key = old.filter(|r| r.listed(id)).and_then(|r| r.listing_key(id));
    let new_key = Some(new)
        .filter(|r| r.listed(id))
        .and_then(|r| r.listing_key(id));
    if old_key == new_key {
        return;
    }
    if let Some(k) = old_key {
        w.insert(k, None);
    }
    if let Some(k) = new_key {
        w.insert(k, Some(Vec::new()));
    }
}

/// Writes a changed record and its listing (record limit first, so nothing is written on
/// `RecordTooLarge`).
fn write(w: &mut Writes, id: NodeId, old: Option<&NodeRecord>, new: &NodeRecord) -> Step {
    put_record(w, id, new)?;
    update_listing(w, id, old, new);
    Ok(())
}

fn fk_ok(fk: &Option<Vec<u8>>, epoch: &Option<u32>) -> bool {
    fk.is_some() == epoch.is_some() && fk.as_ref().is_none_or(|f| f.len() == FK_WRAP_LEN)
}

/// Field consistency of a version input with its kind (PT-5.3 `Head` rules, PT-6.3).
fn version_input_ok(v: &VersionInput) -> bool {
    if !fk_ok(&v.fk, &v.fk_epoch) {
        return false;
    }
    match v.kind {
        HeadKind::Version => v.manifest_id.is_some() && v.edges_hash.is_some() && v.dest.is_none(),
        HeadKind::Tombstone | HeadKind::Moved => {
            let content = v.manifest_id.is_some()
                || v.edges_hash.is_some()
                || v.fk.is_some()
                || v.size.is_some()
                || v.mtime.is_some()
                || v.media_type.is_some();
            !content && (v.kind == HeadKind::Moved) == v.dest.is_some()
        }
    }
}

impl<S: PageStore> TreeState<S> {
    /// Applies one op at `pos` (PT-7). Positions MUST be strictly increasing and after the
    /// base checkpoint ([`TreeError::Order`]). Conditions that fail give
    /// `Outcome::NoEffect` and leave the state unchanged (spec 7.1: the op stays in the log).
    /// On `Err`, nothing changed and the position did not advance.
    pub async fn apply(&mut self, pos: OpPos, input: Input) -> Result<Outcome, TreeError> {
        self.apply_inner(pos, input, None).await
    }

    /// Apply a validated engine update. The digest covers the normalized visible
    /// document and its owner-bound version vector (§6.7), independent of export bytes.
    pub async fn apply_document(
        &mut self,
        pos: OpPos,
        doc: DocInput,
        state: [u8; 32],
    ) -> Result<Outcome, TreeError> {
        self.apply_inner(pos, Input::Doc(doc), Some(state)).await
    }

    /// Apply the verified history boundary immediately before the first
    /// batch of a new sharing epoch. The batch itself advances the cursor.
    /// A hidden document has no shareable content. Its earlier snapshot
    /// and private tag names must not be reachable from the new checkpoint.
    pub async fn restart_document(
        &mut self,
        node: NodeId,
        seq: u64,
        digest: Option<[u8; 32]>,
    ) -> Result<(), TreeError> {
        if self.last.is_some_and(|p| p.seq >= seq) || self.floor.is_some_and(|p| p.seq >= seq) {
            return Err(TreeError::Order);
        }
        let mut record = self
            .record(node)
            .await?
            .ok_or(TreeError::Integrity("missing document"))?;
        if record.kind != kind::DOCUMENT {
            return Err(TreeError::Integrity("invalid document boundary"));
        }
        record
            .meta
            .retain(|k, _| !k.starts_with("fsync.document.tag."));
        if let (Some(old), Some(state)) = (&mut record.doc, digest) {
            old.state = state;
            old.n = 1;
            old.last = OpPos { seq, idx: 0 };
            old.snapshot = None;
        } else {
            record.doc = None;
        }
        let mut writes = Writes::new();
        put_record(&mut writes, node, &record)
            .map_err(|_| TreeError::Integrity("document boundary too large"))?;
        self.commit(writes);
        Ok(())
    }

    async fn apply_inner(
        &mut self,
        pos: OpPos,
        input: Input,
        doc_hash: Option<[u8; 32]>,
    ) -> Result<Outcome, TreeError> {
        if self.last.is_some_and(|l| pos <= l) || self.floor.is_some_and(|f| pos <= f) {
            return Err(TreeError::Order);
        }
        self.check_base().await?;
        let mut w = Writes::new();
        let step = match input {
            Input::Tree(op) => self.tree_op(op, &mut w).await?,
            Input::Meta(op) if op.set.contains_key(crate::journal::FIELD) => {
                if self.stream_op(pos, &op, &mut w).await? {
                    Ok(())
                } else {
                    Err(NoEffect::Malformed)
                }
            }
            Input::Meta(op) => self.meta_op(op, &mut w).await?,
            Input::Version(v) => self.version_op(pos, v, &mut w).await?,
            Input::Mount(m) => self.mount_op(m, &mut w).await?,
            Input::Rewrap(r) => self.rewrap_op(r, &mut w).await?,
            Input::Doc(d) => self.doc_op(pos, d, doc_hash, &mut w).await?,
            Input::Snapshot(s) => self.snapshot_op(pos, s, &mut w).await?,
            Input::NoTreeEffect => Ok(()),
            Input::Invalid(reason) => Err(reason),
        };
        self.last = Some(pos);
        Ok(match step {
            Ok(()) => {
                self.commit(w);
                Outcome::Applied
            }
            Err(r) => Outcome::NoEffect(r),
        })
    }

    async fn tree_op(&self, op: TreeOp, w: &mut Writes) -> Result<Step, TreeError> {
        match op {
            TreeOp::Create {
                node,
                parent,
                name,
                kind: k,
            } => self.create(node, parent, name, k, None, w).await,
            TreeOp::Move { node, parent, name } => self.move_node(node, parent, name, w).await,
            TreeOp::Rename { node, name } => {
                need!(node != ROOT, NoEffect::IsRoot);
                let Some(old) = self.record(node).await? else {
                    return Ok(Err(NoEffect::UnknownNode));
                };
                need!(valid_name(&name), NoEffect::InvalidName);
                let mut new = old.clone();
                new.name = Some(name);
                Ok(write(w, node, Some(&old), &new))
            }
            TreeOp::Delete { node } => {
                need!(node != ROOT, NoEffect::IsRoot);
                let Some(old) = self.record(node).await? else {
                    return Ok(Err(NoEffect::UnknownNode));
                };
                need!(!old.deleted, NoEffect::AlreadyDeleted);
                let mut new = old.clone();
                new.deleted = true;
                Ok(write(w, node, Some(&old), &new))
            }
            TreeOp::Restore { node } => {
                need!(node != ROOT, NoEffect::IsRoot);
                let Some(old) = self.record(node).await? else {
                    return Ok(Err(NoEffect::UnknownNode));
                };
                need!(old.deleted, NoEffect::NotDeleted);
                let mut new = old.clone();
                new.deleted = false;
                // An older writer may restore without an explicit metadata
                // removal. A later delete starts a fresh stay in Trash.
                new.meta.remove("fsync.trash.discarded");
                Ok(write(w, node, Some(&old), &new))
            }
        }
    }

    /// PT-7.2 `create` and PT-7.7 `mount` (`mount = Some(space)`, kind 3).
    async fn create(
        &self,
        node: NodeId,
        parent: NodeId,
        name: String,
        k: u64,
        mount: Option<crate::SpaceId>,
        w: &mut Writes,
    ) -> Result<Step, TreeError> {
        need!(self.record(node).await?.is_none(), NoEffect::NodeExists);
        need!(
            self.record(parent).await?.is_some(),
            NoEffect::UnknownParent
        );
        need!(valid_name(&name), NoEffect::InvalidName);
        need!((k == kind::MOUNT) == mount.is_some(), NoEffect::InvalidKind);
        let rec = NodeRecord {
            parent: Some(parent),
            name: Some(name),
            kind: k,
            mount,
            ..Default::default()
        };
        Ok(write(w, node, None, &rec))
    }

    /// PT-7.3 `move` with the cycle check.
    async fn move_node(
        &self,
        node: NodeId,
        parent: NodeId,
        name: Option<String>,
        w: &mut Writes,
    ) -> Result<Step, TreeError> {
        need!(node != ROOT, NoEffect::IsRoot);
        let Some(old) = self.record(node).await? else {
            return Ok(Err(NoEffect::UnknownNode));
        };
        need!(
            self.record(parent).await?.is_some(),
            NoEffect::UnknownParent
        );
        if let Some(n) = &name {
            need!(valid_name(n), NoEffect::InvalidName);
        }
        // spec 7.1: a move that would make a node its own ancestor has no effect. The walk
        // follows `parent` regardless of deleted or moved state.
        let mut a = parent;
        let mut steps: u32 = 0;
        loop {
            need!(a != node, NoEffect::Cycle);
            if a == ROOT {
                break;
            }
            let r = self
                .record(a)
                .await?
                .ok_or(TreeError::Integrity("missing ancestor record"))?;
            a = r
                .parent
                .ok_or(TreeError::Integrity("non-ROOT record without parent"))?;
            steps += 1;
            need!(steps <= MAX_WALK, NoEffect::WalkLimit);
        }
        let mut new = old.clone();
        new.parent = Some(parent);
        if let Some(n) = name {
            new.name = Some(n);
        }
        Ok(write(w, node, Some(&old), &new))
    }

    /// PT-7.5 `meta`: last write in log order wins per field.
    async fn meta_op(&self, op: MetaOp, w: &mut Writes) -> Result<Step, TreeError> {
        need!(meta_valid(&op), NoEffect::Malformed);
        let Some(old) = self.record(op.node).await? else {
            return Ok(Err(NoEffect::UnknownNode));
        };
        if old.deleted
            && op
                .set
                .get("fsync.trash.discarded")
                .is_some_and(Option::is_some)
        {
            self.remove_derivatives(op.node, w).await?;
        }
        let mut new = old.clone();
        for (k, v) in op.set {
            match v {
                Some(v) => {
                    new.meta.insert(k, v);
                }
                None => {
                    new.meta.remove(&k);
                }
            }
        }
        Ok(write(w, op.node, Some(&old), &new))
    }

    /// PT-7.6 `version` / `tombstone` / `moved`: version heads (PT-5.5).
    async fn version_op(
        &self,
        pos: OpPos,
        v: VersionInput,
        w: &mut Writes,
    ) -> Result<Step, TreeError> {
        need!(version_input_ok(&v), NoEffect::Malformed);
        let Some(old) = self.record(v.node).await? else {
            return Ok(Err(NoEffect::UnknownNode));
        };
        need!(
            !(v.node == ROOT && v.kind != HeadKind::Version),
            NoEffect::IsRoot
        );
        need!(
            !old.heads.iter().any(|h| h.version_id == v.version_id),
            NoEffect::DuplicateVersion
        );
        let mut new = old.clone();
        new.heads.retain(|h| !v.parents.contains(&h.version_id));
        new.heads.push(Head {
            version_id: v.version_id,
            pos,
            kind: v.kind,
            manifest_id: v.manifest_id,
            edges_hash: v.edges_hash,
            fk_epoch: v.fk_epoch,
            fk: v.fk,
            size: v.size,
            mtime: v.mtime,
            media_type: v.media_type,
            dest: v.dest,
        });
        new.heads.sort_by_key(|h| h.version_id);
        if v.kind == HeadKind::Moved {
            new.moved_to = v.dest;
        }
        Ok(write(w, v.node, Some(&old), &new))
    }

    /// PT-7.6 `rewrap`: replace a head's wrapped file key with a later epoch's.
    async fn rewrap_op(&self, r: RewrapInput, w: &mut Writes) -> Result<Step, TreeError> {
        need!(r.fk.len() == FK_WRAP_LEN, NoEffect::Malformed);
        let Some(old) = self.record(r.node).await? else {
            return Ok(Err(NoEffect::UnknownNode));
        };
        let Some(i) = old.heads.iter().position(|h| h.version_id == r.version_id) else {
            return Ok(Err(NoEffect::NotAHead));
        };
        need!(
            old.heads[i].fk_epoch.is_some_and(|e| e < r.epoch),
            NoEffect::StaleRewrap
        );
        let mut new = old.clone();
        new.heads[i].fk_epoch = Some(r.epoch);
        new.heads[i].fk = Some(r.fk);
        Ok(write(w, r.node, Some(&old), &new))
    }

    /// PT-7.7 `mount`: as `create` with kind 3 and member 5.
    async fn mount_op(&self, m: MountInput, w: &mut Writes) -> Result<Step, TreeError> {
        self.create(m.node, m.parent, m.name, kind::MOUNT, Some(m.space), w)
            .await
    }

    /// PT-7.8: the client supplies the engine's verified digest. Keep the
    /// opaque reducer available for the original tree-only vectors.
    async fn doc_op(
        &self,
        pos: OpPos,
        d: DocInput,
        hash: Option<[u8; 32]>,
        w: &mut Writes,
    ) -> Result<Step, TreeError> {
        let Some(old) = self.record(d.node).await? else {
            return Ok(Err(NoEffect::UnknownNode));
        };
        need!(old.kind == kind::DOCUMENT, NoEffect::NotDocument);
        if let Some(ds) = &old.doc {
            need!(ds.engine == d.engine, NoEffect::EngineMismatch);
        }
        let mut new = old.clone();
        let prev = old.doc.as_ref();
        new.doc = Some(DocState {
            engine: d.engine,
            engine_version: d.engine_version,
            state: hash
                .unwrap_or_else(|| opaque_doc_step(&prev.map_or([0; 32], |s| s.state), &d.payload)),
            n: prev.map_or(0, |s| s.n).saturating_add(1),
            last: pos,
            snapshot: prev.and_then(|s| s.snapshot.clone()),
        });
        Ok(write(w, d.node, Some(&old), &new))
    }

    /// PT-7.8 document `snapshot`: accepted only if it covers every payload so far.
    async fn snapshot_op(
        &self,
        pos: OpPos,
        s: SnapshotInput,
        w: &mut Writes,
    ) -> Result<Step, TreeError> {
        need!(fk_ok(&s.fk, &s.fk_epoch), NoEffect::Malformed);
        let Some(old) = self.record(s.node).await? else {
            return Ok(Err(NoEffect::UnknownNode));
        };
        need!(old.kind == kind::DOCUMENT, NoEffect::NotDocument);
        let Some(ds) = &old.doc else {
            return Ok(Err(NoEffect::StaleSnapshot));
        };
        need!(
            s.at_seq < pos.seq
                && s.at_seq >= ds.last.seq
                && s.state == ds.state
                && ds.snapshot.as_ref().is_none_or(|x| s.at_seq >= x.at_seq),
            NoEffect::StaleSnapshot
        );
        let mut new = old.clone();
        if let Some(nd) = new.doc.as_mut() {
            nd.snapshot = Some(DocSnapshot {
                manifest_id: s.manifest_id,
                at_seq: s.at_seq,
                pos,
                fk_epoch: s.fk_epoch,
                fk: s.fk,
            });
        }
        Ok(write(w, s.node, Some(&old), &new))
    }
}
