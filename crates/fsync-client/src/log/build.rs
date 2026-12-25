//! Building and signing batches (client.md C-9.5) from an intent's plaintext ops (C-16.1).

use fsync_crypto::wrap::sym_wrap;
use fsync_proto::codec::{Bytes, Decoder, Encode};
use fsync_proto::ids::{NodeId, NodeTag, SpaceId};
use fsync_proto::log::Batch;
use fsync_proto::op::{
    ENVELOPE_VERSION, EnvelopeFields, OpKind, OpPlain, PayloadBody, PayloadHeader, file_key_ad,
};
use fsync_tree::{MetaOp, TreeOp, payload};

use crate::error::Error;
use crate::inner::{Identity, KeyringView};
use crate::keyring::keys::EpochKeys;
use crate::store::{PlainOp, SpaceRecord};

/// Wire names of op kinds in `PlainOp.kind` (C-16.1).
pub(crate) fn kind_name(k: OpKind) -> &'static str {
    match k {
        OpKind::Version => "version",
        OpKind::Rewrap => "rewrap",
        OpKind::Meta => "meta",
        OpKind::Tree => "tree",
        OpKind::Doc => "doc",
        OpKind::View => "view",
        OpKind::Mount => "mount",
        OpKind::Moved => "moved",
        OpKind::Tombstone => "tombstone",
        OpKind::Snapshot => "snapshot",
        OpKind::Objection => "objection",
    }
}

/// Parses [`kind_name`].
pub(crate) fn parse_kind(s: &str) -> Option<OpKind> {
    OpKind::ALL.into_iter().find(|k| kind_name(*k) == s)
}

/// A `tree` op (PT-6.1).
#[allow(dead_code)] // tree ops are written by the C-10/C-11 modules
pub(crate) fn plain_tree(op: &TreeOp) -> PlainOp {
    PlainOp {
        fk: None,
        body: Bytes(payload::encode_tree(op)),
        kind: "tree".into(),
        plain: Bytes(Vec::new()),
        node_id: Some(op.node()),
    }
}

/// A `meta` op (PT-6.2).
pub(crate) fn plain_meta(op: &MetaOp) -> PlainOp {
    PlainOp {
        fk: None,
        body: Bytes(payload::encode_meta(op)),
        kind: "meta".into(),
        plain: Bytes(Vec::new()),
        node_id: Some(op.node),
    }
}

/// A batch ready to send.
pub(crate) struct Built {
    pub batch: Batch,
    pub bytes: Vec<u8>,
    pub epoch: u32,
}

/// C-9.5 steps 1–5: seal each op under `K_op(e*)`, set `device_seq = space.device_seq + 1`
/// and `seen = (space.seq, space.head)`, Merkle root, sign, encode, check the size.
pub(crate) fn build_batch(
    space: &SpaceId,
    view: &KeyringView,
    keys: &EpochKeys,
    id: &Identity,
    rec: &SpaceRecord,
    ops: &[PlainOp],
    max_batch_bytes: u64,
) -> Result<Built, Error> {
    // Step 1.
    let epoch = view
        .state
        .current_epoch()
        .ok_or_else(|| Error::Protocol("keyring without an epoch".into()))?;
    if keys.epoch != epoch {
        return Err(Error::Protocol(
            "signing keys are not the newest epoch".into(),
        ));
    }
    build_batch_in_epoch(space, view, keys, id, rec, ops, max_batch_bytes)
}

/// C-9.5 with the ops sealed under `keys.epoch`, whatever the newest epoch is. Only
/// [`build_batch`] (newest epoch) and the C-2.12 test hook use it.
pub(crate) fn build_batch_in_epoch(
    space: &SpaceId,
    view: &KeyringView,
    keys: &EpochKeys,
    id: &Identity,
    rec: &SpaceRecord,
    ops: &[PlainOp],
    max_batch_bytes: u64,
) -> Result<Built, Error> {
    let epoch = keys.epoch;
    let keyring_len = view.state.len();
    if ops.is_empty() {
        return Err(Error::InvalidArgument(
            "an intent needs at least one op".into(),
        ));
    }
    // Step 2.
    let codec = keys.payloads();
    let marker = crate::blobs::refresh_descriptor(*space, keys, ops)?;
    let mut sealed = Vec::with_capacity(ops.len());
    for (index, original) in ops.iter().enumerate() {
        let o = if index == 0 {
            marker.as_ref().unwrap_or(original)
        } else {
            original
        };
        let kind = parse_kind(&o.kind)
            .ok_or_else(|| Error::Protocol(format!("unknown op kind {}", o.kind)))?;
        let plain = OpPlain::from_plain_bytes(kind, &o.plain)
            .map_err(|e| Error::Protocol(format!("intent plain: {e}")))?;
        let mut d = Decoder::new(&o.body);
        let mut body = PayloadBody::decode_kind(kind, &mut d)
            .map_err(|e| Error::Protocol(format!("intent body: {e}")))?;
        d.finish()
            .map_err(|e| Error::Protocol(format!("intent body: {e}")))?;
        // The wrapped FK is built now, under the epoch the batch is signed in.
        let vid = plain.version_id();
        match (&mut body, o.fk.as_ref(), vid) {
            (PayloadBody::Version(b), Some(fk), Some(v)) => {
                b.fk_wrap = sym_wrap(
                    &keys.sek.file_key_wrap_key(&b.node_id.0),
                    fk,
                    &file_key_ad(space, epoch, &v),
                )?;
            }
            (PayloadBody::Rewrap(b), Some(fk), Some(v)) => {
                b.fk_wrap = sym_wrap(
                    &keys.sek.file_key_wrap_key(&b.node_id.0),
                    fk,
                    &file_key_ad(space, epoch, &v),
                )?;
            }
            (PayloadBody::Snapshot(b), Some(fk), _) => {
                let OpPlain::Snapshot(s) = &plain else {
                    return Err(Error::Protocol("missing snapshot descriptor".into()));
                };
                b.fk_wrap = sym_wrap(
                    &keys.sek.file_key_wrap_key(&b.node_id.0),
                    fk,
                    &file_key_ad(space, epoch, &fsync_proto::ids::VersionId(s.manifest_id.0)),
                )?;
            }
            (PayloadBody::Version(_) | PayloadBody::Rewrap(_) | PayloadBody::Snapshot(_), _, _) => {
                return Err(Error::Protocol("object op without a file key".into()));
            }
            _ => {}
        }
        let node_tag = match o.node_id {
            Some(n) => NodeTag(keys.stk.node_tag(&n.0)),
            None => NodeTag::default(),
        };
        let mut payload = header(kind, o.node_id);
        if payload.engine == fsync_proto::op::TREE_ENGINE {
            let version = view.state.min_engine_at(keyring_len, &payload.engine);
            if version > fsync_tree::ENGINE_VERSION {
                return Err(Error::InvalidArgument(
                    "Update Sync to write to this space.".into(),
                ));
            }
            payload.engine_version = version.max(1);
        }
        let env = codec
            .encode(
                space,
                EnvelopeFields {
                    epoch,
                    plain,
                    suite: 1,
                    version: ENVELOPE_VERSION,
                    node_tag,
                },
                &payload,
                &body,
            )
            .map_err(|e| match e {
                fsync_proto::op::SealError::Rng(_) => Error::Rng,
                other => Error::Protocol(format!("seal: {other}")),
            })?;
        sealed.push(env);
    }
    // Steps 3–4.
    let mut batch = Batch {
        root: Batch::compute_root(&sealed),
        ops: sealed,
        sig: Bytes::default(),
        suite: 1,
        seen_seq: rec.seq,
        space_id: *space,
        device_id: id.device_id(),
        seen_head: rec.head,
        account_id: id.account_id(),
        device_seq: rec.device_seq + 1,
        keyring_len,
    };
    batch.sign(&id.creds.keys.sig)?;
    let bytes = batch.to_cbor();
    // Step 5.
    if bytes.len() as u64 > max_batch_bytes {
        return Err(Error::TxTooLarge);
    }
    Ok(Built {
        batch,
        bytes,
        epoch,
    })
}

pub(crate) fn header(kind: OpKind, node: Option<NodeId>) -> PayloadHeader {
    let mut h = PayloadHeader::tree(kind);
    match kind {
        OpKind::Doc => {
            h.engine = fsync_proto::op::DOC_ENGINE.to_string();
            h.doc_id = node;
        }
        OpKind::Snapshot => h.doc_id = node,
        _ => {}
    }
    h
}

/// Root of a space (PT-5.4).
#[allow(dead_code)]
pub(crate) const ROOT: NodeId = fsync_tree::ROOT;
