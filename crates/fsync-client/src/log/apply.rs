//! Applying the ops of a verified batch (client.md C-9.3): key availability, opening,
//! the engine-version rule and dispatch into the tree reducer's `Input`s.

use fsync_crypto::wrap::sym_unwrap;
use fsync_proto::ids::{AccountId, DeviceId, NodeTag, SpaceId, VersionId};
use fsync_proto::log::Batch;
use fsync_proto::op::{
    OpEnvelope, OpKind, OpPlain, OpenError, PayloadBody, TREE_ENGINE, check_node_tag, file_key_ad,
    payload_bytes,
};
use fsync_tree::{
    DocInput, HeadKind, Input, MountInput, NoEffect, RewrapInput, SnapshotInput, VersionInput,
};

use crate::events::Event;
use crate::inner::KeyringView;
use crate::keyring::keys::EpochKeys;
use crate::log::verify::Stop;
use crate::store::{VersionKindRec, VersionRecord};

/// One decoded op, ready for the reducer.
pub(crate) struct DecodedOp {
    pub index: u32,
    pub input: Input,
    /// A version record to write (version/tombstone/moved ops that opened).
    pub version: Option<VersionRecord>,
    pub event: Option<Event>,
}

/// The tree engine version this client implements (spec 6.8).
pub(crate) const ENGINE_VERSION: u32 = fsync_tree::ENGINE_VERSION;

/// C-9.3 step 1a, refusal part: the current policy requires a newer tree engine.
pub(crate) fn unsupported_engine(view: &KeyringView) -> bool {
    view.state.min_engine_at(view.state.len(), TREE_ENGINE) > ENGINE_VERSION
        || view
            .state
            .min_engine_at(view.state.len(), fsync_proto::op::DOC_ENGINE)
            > 1
}

fn faulty(space: SpaceId, seq: u64, index: u32, reason: &str) -> Option<Event> {
    Some(Event::FaultyOp {
        space,
        seq,
        index,
        reason: reason.to_string(),
    })
}

/// C-9.3 for every op of `batch` at `seq`. `keys` is the epoch the batch's ops use
/// (already checked to be the newest at `keyring_len`, C-9.2 step 3a).
pub(crate) fn decode_ops(
    inner: &crate::inner::Inner,
    space: &SpaceId,
    view: &KeyringView,
    keys: Option<&EpochKeys>,
    batch: &Batch,
    seq: u64,
) -> Result<Vec<DecodedOp>, Stop> {
    if unsupported_engine(view) {
        return Err(Stop::UnsupportedEngine);
    }
    // Step 0: key availability (never an effect, never a no-effect).
    let Some(keys) = keys else {
        return Err(Stop::KeyUnavailable);
    };
    let codec = keys.payloads();
    let mut out = Vec::with_capacity(batch.ops.len());
    for (i, env) in batch.ops.iter().enumerate() {
        let index = i as u32;
        out.push(decode_one(
            space, view, keys, &codec, batch, seq, index, env,
        ));
    }
    validate_stream_batch(inner, view, keys, batch, seq, &mut out)?;
    Ok(out)
}

/// An application event must occupy exactly one complete batch. Author fields
/// inside encrypted metadata are claims until checked against the signed batch.
fn validate_stream_batch(
    inner: &crate::inner::Inner,
    view: &KeyringView,
    keys: &EpochKeys,
    batch: &Batch,
    seq: u64,
    ops: &mut [DecodedOp],
) -> Result<(), Stop> {
    use fsync_tree::journal::{FIELD, Header};
    let reserved =
        |op: &DecodedOp| matches!(&op.input, Input::Meta(meta) if meta.set.contains_key(FIELD));
    if !ops.iter().any(reserved) {
        return Ok(());
    }
    let space = batch.space_id;
    let epoch = crate::streams::period(view, keys.epoch);
    let parsed = (|| {
        let Input::Meta(first) = &ops.first()?.input else {
            return None;
        };
        let (header, _, data) = Header::from_op(first)?;
        // Version zero is the local sealed index. No wire operation may
        // construct it directly, or forge its author or history guard.
        if header.stream.version() == 0
            || header.device != batch.device_id
            || header.account != batch.account_id
            || header.through > batch.seen_seq
            || header.guard.is_some_and(|e| e != epoch)
        {
            return None;
        }
        let catalog = header.stream.name() == crate::blobs::NAME;
        if header.stream.source().is_some()
            && (!header.object
                || header.guard.is_none()
                || view.state.min_engine_at(batch.keyring_len, TREE_ENGINE) < 2)
        {
            return None;
        }
        if catalog && (header.stream.version() != 1 || header.through != 0) {
            return None;
        }
        let companion = if header.object || catalog {
            if ops.len() != 2 || header.parts != 1 || !matches!(ops[1].input, Input::NoTreeEffect) {
                return None;
            }
            let snapshot = batch.ops.get(1)?;
            let reference =
                crate::blobs::BlobRef::signed(space, keys, data, snapshot, batch.seen_seq).ok()?;
            if !catalog && !reference.validate_event() {
                return None;
            }
            Some(snapshot)
        } else {
            if header.parts as usize != ops.len() {
                return None;
            }
            None
        };
        for op in ops.iter().take(header.parts as usize) {
            let Input::Meta(m) = &op.input else {
                return None;
            };
            let (h, index, _) = Header::from_op(m)?;
            if index != op.index || h != header {
                return None;
            }
        }
        Some((header, companion))
    })();
    if let Some((header, companion)) = parsed {
        let slot = crate::streams::slot(inner, space, epoch, &header.stream)
            .ok_or(Stop::KeyUnavailable)?;
        for op in ops.iter_mut().take(header.parts as usize) {
            op.input = Input::Meta(header.retain(
                slot.clone(),
                op.index,
                &batch.ops[op.index as usize],
                companion,
            ));
        }
    } else {
        for op in ops.iter_mut().filter(|o| reserved(o)) {
            op.input = Input::Invalid(NoEffect::Malformed);
            op.event = faulty(space, seq, op.index, "invalid application event batch");
        }
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn decode_one(
    space: &SpaceId,
    view: &KeyringView,
    keys: &EpochKeys,
    codec: &fsync_proto::op::PayloadCodec,
    batch: &Batch,
    seq: u64,
    index: u32,
    env: &OpEnvelope,
) -> DecodedOp {
    let invalid = |reason: NoEffect, why: &str| DecodedOp {
        index,
        input: Input::Invalid(reason),
        version: None,
        event: faulty(*space, seq, index, why),
    };
    // Step 1: open.
    let (header, body) = match codec.decode(space, env) {
        Ok(x) => x,
        Err(OpenError::Aead(_)) => return invalid(NoEffect::Undecryptable, "undecryptable"),
        Err(OpenError::Payload(_)) => return invalid(NoEffect::Malformed, "malformed payload"),
    };
    // Step 1a: engine version (no FaultyOp: a newer writer is not faulty).
    let v = view.state.min_engine_at(batch.keyring_len, &header.engine);
    if !header.takes_effect(v) {
        return DecodedOp {
            index,
            input: Input::Invalid(NoEffect::EngineVersion),
            version: None,
            event: None,
        };
    }
    // L3 node tag (tree/meta check it inside their input builders).
    if !matches!(env.kind(), OpKind::Tree | OpKind::Meta)
        && !check_node_tag(env, &header, &body, &keys.stk)
    {
        return invalid(NoEffect::TagMismatch, "node_tag does not match");
    }
    let tag = &env.node_tag.0;
    let e = env.epoch;
    match (&env.plain, body) {
        (OpPlain::Tree, PayloadBody::Tree(raw)) => op(
            index,
            Input::from_tree_body(raw.as_bytes(), tag, &keys.stk),
            space,
            seq,
        ),
        (OpPlain::Meta, PayloadBody::Meta(raw)) => {
            let input = Input::from_meta_body(raw.as_bytes(), tag, &keys.stk);
            if let Input::Meta(meta) = &input
                && meta.set.contains_key(crate::trash::FIELD)
                && (v < 2
                    || batch.account_id != view.state.owner()
                    || meta.node == fsync_tree::ROOT)
            {
                return invalid(NoEffect::Malformed, "invalid trash marker");
            }
            op(index, input, space, seq)
        }
        (OpPlain::Version(p), PayloadBody::Version(b)) => {
            let fk = match sym_unwrap(
                &keys.sek.file_key_wrap_key(&b.node_id.0),
                &b.fk_wrap,
                &file_key_ad(space, e, &p.version_id),
            ) {
                Ok(fk) => fk,
                Err(_) => return invalid(NoEffect::Undecryptable, "file key does not unwrap"),
            };
            let rec = VersionRecord {
                fk: Some(*fk),
                seq,
                kind: VersionKindRec::Content,
                name: b.name.clone(),
                size: b.size,
                author: batch.account_id,
                device: batch.device_id,
                node_id: b.node_id,
                parents: p.parents.clone(),
                moved_to: None,
                mtime_ms: u64::try_from(b.mtime).unwrap_or(0),
                edges_hash: Some(p.edges_hash),
                media_type: b.media_type.clone(),
                version_id: p.version_id,
                manifest_id: Some(p.manifest_id),
            };
            DecodedOp {
                index,
                input: Input::Version(VersionInput {
                    node: b.node_id,
                    version_id: p.version_id.0,
                    parents: p.parents.iter().map(|x| x.0).collect(),
                    kind: HeadKind::Version,
                    manifest_id: Some(p.manifest_id.0),
                    edges_hash: Some(p.edges_hash.0),
                    fk_epoch: Some(e),
                    fk: Some(b.fk_wrap.to_vec()),
                    size: Some(b.size),
                    mtime: Some(b.mtime),
                    media_type: Some(b.media_type),
                    dest: None,
                }),
                version: Some(rec),
                event: None,
            }
        }
        (OpPlain::Tombstone(p), PayloadBody::Tombstone(b)) => DecodedOp {
            index,
            input: Input::Version(head_only(
                b.node_id,
                p.version_id,
                &p.parents,
                HeadKind::Tombstone,
                None,
            )),
            version: Some(marker_record(
                b.node_id,
                p.version_id,
                &p.parents,
                VersionKindRec::Tombstone,
                None,
                seq,
                batch.account_id,
                batch.device_id,
            )),
            event: None,
        },
        (OpPlain::Moved(p), PayloadBody::Moved(b)) => DecodedOp {
            index,
            input: Input::Version(head_only(
                b.node_id,
                p.version_id,
                &p.parents,
                HeadKind::Moved,
                Some(b.dest_space),
            )),
            version: Some(marker_record(
                b.node_id,
                p.version_id,
                &p.parents,
                VersionKindRec::Moved,
                Some(b.dest_space),
                seq,
                batch.account_id,
                batch.device_id,
            )),
            event: None,
        },
        (OpPlain::Rewrap(p), PayloadBody::Rewrap(b)) => {
            if sym_unwrap(
                &keys.sek.file_key_wrap_key(&b.node_id.0),
                &b.fk_wrap,
                &file_key_ad(space, e, &p.version_id),
            )
            .is_err()
            {
                return invalid(NoEffect::Undecryptable, "file key does not unwrap");
            }
            DecodedOp {
                index,
                input: Input::Rewrap(RewrapInput {
                    node: b.node_id,
                    version_id: p.version_id.0,
                    epoch: e,
                    fk: b.fk_wrap.to_vec(),
                }),
                version: None,
                event: None,
            }
        }
        (OpPlain::Mount(_), PayloadBody::Mount(b)) => DecodedOp {
            index,
            input: Input::Mount(MountInput {
                node: b.node_id,
                parent: b.parent,
                name: b.name,
                space: b.child_space,
            }),
            version: None,
            event: None,
        },
        (OpPlain::Doc, body @ PayloadBody::Doc(_)) => {
            let Some(doc) = header.doc_id else {
                return invalid(NoEffect::Malformed, "doc payload without doc_id");
            };
            let payload = payload_bytes(&header, &body);
            DecodedOp {
                index,
                input: Input::Doc(DocInput {
                    node: doc,
                    engine: header.engine.clone(),
                    engine_version: header.engine_version,
                    payload,
                }),
                version: None,
                event: None,
            }
        }
        (OpPlain::Snapshot(p), PayloadBody::Snapshot(b)) => {
            if header.doc_id.is_none() {
                return DecodedOp {
                    index,
                    input: Input::NoTreeEffect,
                    version: None,
                    event: None,
                };
            }
            if p.edges_hash != fsync_chunk::edges_hash(&[]) {
                return invalid(
                    NoEffect::Malformed,
                    "document snapshots must be self-contained",
                );
            }
            DecodedOp {
                index,
                input: Input::Snapshot(SnapshotInput {
                    node: b.node_id,
                    manifest_id: p.manifest_id.0,
                    at_seq: b.seq,
                    state: b.state.0,
                    fk_epoch: Some(e),
                    fk: Some(b.fk_wrap.to_vec()),
                }),
                version: None,
                event: None,
            }
        }
        (OpPlain::Objection(p), PayloadBody::Objection(_)) => DecodedOp {
            index,
            input: Input::NoTreeEffect,
            version: None,
            event: Some(Event::CheckpointObjection {
                space: *space,
                keyring_n: p.checkpoint_n,
            }),
        },
        (OpPlain::View(_), PayloadBody::View(_)) => DecodedOp {
            index,
            input: Input::NoTreeEffect,
            version: None,
            event: None,
        },
        // `open_op` enforces kind agreement; any other combination is malformed.
        _ => invalid(NoEffect::Malformed, "payload kind"),
    }
}

fn op(index: u32, input: Input, space: &SpaceId, seq: u64) -> DecodedOp {
    let event = match &input {
        Input::Invalid(NoEffect::Malformed) => faulty(*space, seq, index, "malformed payload"),
        Input::Invalid(NoEffect::TagMismatch) => {
            faulty(*space, seq, index, "node_tag does not match")
        }
        _ => None,
    };
    DecodedOp {
        index,
        input,
        version: None,
        event,
    }
}

fn head_only(
    node: fsync_proto::ids::NodeId,
    version_id: VersionId,
    parents: &[VersionId],
    kind: HeadKind,
    dest: Option<SpaceId>,
) -> VersionInput {
    VersionInput {
        node,
        version_id: version_id.0,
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

#[allow(clippy::too_many_arguments)]
fn marker_record(
    node: fsync_proto::ids::NodeId,
    version_id: VersionId,
    parents: &[VersionId],
    kind: VersionKindRec,
    moved_to: Option<SpaceId>,
    seq: u64,
    author: AccountId,
    device: DeviceId,
) -> VersionRecord {
    VersionRecord {
        fk: None,
        seq,
        kind,
        name: String::new(),
        size: 0,
        author,
        device,
        node_id: node,
        parents: parents.to_vec(),
        moved_to,
        mtime_ms: 0,
        edges_hash: None,
        media_type: String::new(),
        version_id,
        manifest_id: None,
    }
}

/// The node tag of a node under a space's STK (C-10.1 step 4).
#[allow(dead_code)]
pub(crate) fn node_tag(keys: &EpochKeys, node: &fsync_proto::ids::NodeId) -> NodeTag {
    NodeTag(keys.stk.node_tag(&node.0))
}
