//! Named versions. The tag commits to a frontier, digest and its own encrypted
//! snapshot, independent of subsequent checkpoint snapshots (§§6.7, 8.4).

use fsync_chunk::edges_hash;
use fsync_crypto::wrap::{SYM_WRAP_LEN, sym_wrap};
use fsync_document::Replica;
use fsync_proto::codec::{
    Decode, DecodeError, Decoder, Encode, Encoder, Result as CodecResult, from_slice,
};
use fsync_proto::ids::Hash32;
use fsync_proto::op::{OpPlain, PayloadBody, SnapshotBody, SnapshotPlain, file_key_ad};
use fsync_tree::{MAX_FIELD, MAX_META_VALUE, SnapshotInput};

use super::{Content, Current, Document, Frontier, history, snapshot};
use crate::inner::{Inner, SpaceCell};
use crate::objects::{Stage, plain_op};
use crate::store::{JobChunk, UploadJob};
use crate::{BlobKind, ChunkId, Error, ManifestId, MetaValue, NodeId, VersionId, tree};

pub(super) const PREFIX: &str = "fsync.document.tag.";

fn field(name: &str) -> Result<String, Error> {
    if name.trim().is_empty() || name.contains('\0') || PREFIX.len() + name.len() > MAX_FIELD {
        return Err(Error::InvalidArgument(
            "Invalid document version name.".into(),
        ));
    }
    Ok(format!("{PREFIX}{name}"))
}

struct Tag {
    frontier: Frontier,
    state: [u8; 32],
    manifest: ManifestId,
    epoch: u32,
    wrap: [u8; SYM_WRAP_LEN],
    seq: u64,
}

impl Encode for Tag {
    fn encode(&self, e: &mut Encoder) {
        e.array(7);
        e.u64(1);
        e.bytes(&self.state);
        self.manifest.encode(e);
        self.epoch.encode(e);
        e.bytes(&self.wrap);
        e.u64(self.seq);
        e.array(self.frontier.len());
        for (&peer, &end) in &self.frontier {
            e.array(2);
            e.u64(peer);
            e.i64(i64::from(end));
        }
    }
}

impl Decode for Tag {
    fn decode(d: &mut Decoder<'_>) -> CodecResult<Self> {
        d.array_of(7)?;
        if d.u64()? != 1 {
            return Err(DecodeError::Invalid("document tag format"));
        }
        let state = d.fixed()?;
        let manifest = d.decode()?;
        let epoch = d.u32()?;
        let wrap = d.fixed()?;
        let seq = d.u64()?;
        let mut frontier = Frontier::new();
        for _ in 0..d.array()? {
            d.array_of(2)?;
            let peer = d.u64()?;
            let next = i32::try_from(d.u32()?).map_err(|_| DecodeError::OutOfRange)?;
            if peer == u64::MAX
                || next == 0
                || frontier
                    .last_key_value()
                    .is_some_and(|(&last, _)| last >= peer)
            {
                return Err(DecodeError::Invalid("document version vector"));
            }
            frontier.insert(peer, next);
        }
        Ok(Self {
            frontier,
            state,
            manifest,
            epoch,
            wrap,
            seq,
        })
    }
}

fn decode(value: &[u8]) -> Option<Tag> {
    let MetaValue::Bytes(bytes) = MetaValue::decode_bytes(value)? else {
        return None;
    };
    from_slice(&bytes).ok()
}

pub(super) fn epoch(value: &[u8]) -> Option<u32> {
    decode(value).map(|t| t.epoch)
}

pub(super) fn valid(replica: &Replica, value: &[u8]) -> Result<bool, Error> {
    let Some(tag) = decode(value) else {
        return Ok(false);
    };
    Ok(super::verdict(replica.version_hash(&tag.frontier))? == Some(tag.state))
}

pub(super) async fn version(
    inner: &Inner,
    cell: &SpaceCell,
    node: NodeId,
    current: &Current,
    name: &str,
) -> Result<Content, Error> {
    let value = current.record.meta.get(&format!("{PREFIX}{name}"));
    let archived;
    let prior;
    let (value, replica, source, node) = if let Some(value) = value {
        field(name)?;
        let replica = current
            .transition
            .as_ref()
            .filter(|_| {
                epoch(value).is_some_and(|e| e < snapshot::last_break_epoch(cell).unwrap_or(0))
            })
            .map_or(&current.replica, |(previous, _)| previous);
        (value, replica, cell.id, node)
    } else {
        archived = history::archived(inner, cell, node, &current.record)
            .await?
            .remove(name)
            .ok_or(Error::NotFound)?;
        prior =
            history::archived_replica(inner, archived.space, archived.node, archived.epoch).await?;
        if archived.tag.is_empty() {
            return Ok(prior.content().clone());
        }
        (&archived.tag, &prior, archived.space, archived.node)
    };
    let tag =
        decode(value).ok_or_else(|| Error::FaultyWriter("Invalid document version.".into()))?;
    // A locally available version avoids an object read, including offline.
    if let Some(hash) = super::verdict(replica.version_hash(&tag.frontier))? {
        if hash != tag.state {
            return Err(Error::FaultyWriter(
                "Document version digest mismatch.".into(),
            ));
        }
        return replica.version(&tag.frontier).map_err(super::engine);
    }
    let input = SnapshotInput {
        node,
        manifest_id: tag.manifest.0,
        at_seq: tag.seq,
        state: tag.state,
        fk_epoch: Some(tag.epoch),
        fk: Some(tag.wrap.to_vec()),
    };
    let origin = inner.space_cell(&source).ok_or(Error::KeyUnavailable)?;
    let saved = snapshot::open(inner, &origin, &input)
        .await?
        .filter(|r| r.content().frontier == tag.frontier)
        .ok_or_else(|| Error::FaultyWriter("Invalid document version snapshot.".into()))?;
    Ok(saved.content().clone())
}

impl Document {
    /// List shared versions and any private pre-grant versions retained on
    /// this device, in UTF-8 key order.
    pub async fn tags(&self) -> Result<Vec<String>, Error> {
        let cell = self.0.space.cell()?;
        cell.check_not_faulted()?;
        let prov = tree::prov(&self.0.space.inner, &cell).await?;
        let record = super::live(&prov.state, self.0.id).await?;
        let mut labels: Vec<_> = record
            .meta
            .iter()
            .filter_map(|(k, v)| {
                let name = k.strip_prefix(PREFIX)?;
                field(name).ok()?;
                decode(v)?;
                Some(name.to_owned())
            })
            .collect();
        labels.extend(
            history::archived(&self.0.space.inner, &cell, self.0.id, &record)
                .await?
                .into_keys(),
        );
        labels.sort_unstable();
        Ok(labels)
    }

    /// Read an immutable historical revision without changing the active one.
    pub async fn at_tag(&self, name: &str) -> Result<Content, Error> {
        let cell = self.0.space.cell()?;
        let mut st = cell.state.lock().await;
        let current = self.current(&cell, &mut st).await?;
        version(&self.0.space.inner, &cell, self.0.id, &current, name).await
    }

    /// Name the current revision and stage its snapshot and metadata
    /// in one durable batch. Empty and already-used names are rejected.
    pub async fn tag(&self, name: &str) -> Result<(), Error> {
        let field = field(name)?;
        let cell = self.0.space.check_writable()?;
        let node = self.0.id;
        let inner = &self.0.space.inner;
        let mut st = cell.state.lock().await;
        history::before_tag(inner, &cell).await?;
        let current = self.current(&cell, &mut st).await?;
        if current.record.meta.contains_key(&field)
            || history::archived(inner, &cell, node, &current.record)
                .await?
                .contains_key(name)
        {
            return Err(Error::InvalidArgument(
                "This document version already exists.".into(),
            ));
        }
        let mut stage = Stage::new(inner, &cell, &current.prov)?;
        let sealed = snapshot::seal(&cell, &current.replica)?;
        let manifest = sealed.manifest_id;
        let key = sealed.key.expose_secret();
        let tag = Tag {
            frontier: current.replica.content().frontier.clone(),
            state: current.replica.state_hash(),
            seq: current.prov.next_seq.saturating_sub(1),
            manifest,
            epoch: stage.keys.epoch,
            wrap: sym_wrap(
                &stage.keys.sek.file_key_wrap_key(&node.0),
                key,
                &file_key_ad(&cell.id, stage.keys.epoch, &VersionId(manifest.0)),
            )?,
        };
        let value = MetaValue::Bytes(tag.to_cbor()).to_bytes();
        if value.len() > MAX_META_VALUE {
            return Err(Error::InvalidArgument(
                "This document has too many peers for a named version.".into(),
            ));
        }
        let edges = edges_hash(&[]);
        let mut op = plain_op(
            &OpPlain::Snapshot(SnapshotPlain {
                manifest_id: manifest,
                edges_hash: edges,
            }),
            &PayloadBody::Snapshot(SnapshotBody {
                seq: tag.seq,
                state: Hash32(tag.state),
                node_id: node,
                fk_wrap: tag.wrap,
            }),
            Some(node),
        );
        op.fk = Some(*key);
        stage.push(op).await?;
        stage.meta(node, &field, Some(value.clone())).await?;
        if stage
            .record(node)
            .await?
            .is_none_or(|r| r.meta.get(&field) != Some(&value))
        {
            return Err(Error::InvalidArgument(
                "No room for another document version.".into(),
            ));
        }
        crate::check_tx_size(inner, &stage.ops)?;
        inner
            .db
            .blob_put(BlobKind::Pending, &manifest.0, &sealed.object)
            .await?;
        let bytes = sealed.object.len() as u64;
        stage.pending_bytes += bytes;
        stage.uploads.push(UploadJob {
            chunks: vec![JobChunk(ChunkId(manifest.0), bytes)],
            manifest_id: manifest,
            locality: stage.keys.stk.tree_locality(),
            edges: vec![],
            edges_hash: edges,
            uploaded: 0,
            edges_done: false,
        });
        stage
            .commit(inner, &cell, format!("Save document version {name}"))
            .await?;
        Ok(())
    }
}
