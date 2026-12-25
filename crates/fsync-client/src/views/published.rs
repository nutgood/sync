//! Encrypted partial reads and one-batch publication (spec 9.3).
use std::ops::Bound::{Excluded, Included};
use std::rc::Rc;

use fsync_crypto::secret::DedupKey;
use fsync_prolly::{
    Builder, MAX_LEVEL, NoEdges, PARAMS_V1, PageCache, PageHash, PageRef, PageSealer, ProllyError,
    Reader, Root, SealedPage, SpaceChunking, TreeKeys,
};
use fsync_proto::codec::{
    Decode, DecodeError, Decoder, Encode, Encoder, Result as CodecResult, from_slice,
};
use fsync_proto::ids::{ChunkId, EdgesHash, Hash32, ManifestId};
use fsync_proto::log::{Batch, split_log_record};
use fsync_proto::op::{OpPlain, PayloadBody, ViewBody, ViewPlain};
use fsync_tree::{NodeRecord, ROOT, keys::node_key, payload, tree_keys};

use super::{Bounds, Publication, Rows, View, ViewDef, ViewPage, ViewRead, ViewSource, decode_row};
use crate::config::PAGE_CACHE_BYTES;
use crate::inner::SpaceCell;
use crate::keyring::keys::{Deriver, EpochKeys};
use crate::objects::{Stage, plain_op};
use crate::store::{JobChunk, UploadJob, seq_key, table};
use crate::tree::{ClientPages, ProvTree, terr};
use crate::{BlobKind, Error, MetaValue, StoreError, tree};

// The root is itself a manifest. The view op keeps it alive. In the same batch,
// a small encrypted root metadata field makes the descriptor discoverable even
// after a checkpoint and truncation. It contains no decryption key.
struct Descriptor {
    seq: u64,
    epoch: u32,
    code_hash: [u8; 32],
    manifest: ManifestId,
    edges_hash: EdgesHash,
    // The standard chunk MAC for re-deriving the root CK and nonce using K_view.
    chunk_mac: [u8; 32],
    hash: PageHash,
    level: u8,
    count: u64,
}

impl Encode for Descriptor {
    fn encode(&self, e: &mut Encoder) {
        e.array(10);
        e.u64(1);
        e.u64(self.seq);
        self.epoch.encode(e);
        e.bytes(&self.code_hash);
        self.manifest.encode(e);
        self.edges_hash.encode(e);
        e.bytes(&self.chunk_mac);
        e.bytes(&self.hash.0);
        self.level.encode(e);
        e.u64(self.count);
    }
}

impl Decode for Descriptor {
    fn decode(d: &mut Decoder<'_>) -> CodecResult<Self> {
        d.array_of(10)?;
        if d.u64()? != 1 {
            return Err(DecodeError::Invalid("view format"));
        }
        let desc = Self {
            seq: d.u64()?,
            epoch: d.u32()?,
            code_hash: d.fixed()?,
            manifest: d.decode()?,
            edges_hash: d.decode()?,
            chunk_mac: d.fixed()?,
            hash: PageHash(d.fixed()?),
            level: d.u8()?,
            count: d.u64()?,
        };
        if desc.level > MAX_LEVEL {
            return Err(DecodeError::Invalid("view depth"));
        }
        Ok(desc)
    }
}

impl Descriptor {
    fn from_meta(v: &[u8]) -> Option<Self> {
        let MetaValue::Bytes(bytes) = MetaValue::decode_bytes(v)? else {
            return None;
        };
        from_slice(&bytes).ok()
    }

    fn root(&self, k: Option<&DedupKey>) -> Result<Root, Error> {
        let mut nonce = [0; fsync_prolly::NONCE_LEN];
        nonce.copy_from_slice(&self.chunk_mac[..fsync_prolly::NONCE_LEN]);
        let id = ChunkId(self.manifest.0);
        let page = match k {
            Some(k) => PageRef {
                id,
                ck: k.chunk_key(&self.chunk_mac),
                nonce,
            },
            None if self.chunk_mac == [0; 32] => PageRef::plaintext(id),
            None => return Err(invalid()),
        };
        Ok(Root {
            hash: self.hash,
            level: self.level,
            count: self.count,
            page: Some(page),
        })
    }
}

fn field(tag: &Hash32) -> String {
    format!("fsync.view.{}", hex::encode(tag.0))
}

// The ordinary chunk algorithm derives a distinct key and nonce per page.
// Its deduplication scope is this view version in this epoch, never file data.
fn key(keys: &EpochKeys, def: &ViewDef) -> DedupKey {
    DedupKey::from_bytes(*keys.sek.view_key(def.name(), def.version()).expose_secret())
}

fn build_root(
    rows: &Rows,
    keys: &TreeKeys,
    sealer: Option<&dyn PageSealer>,
) -> Result<(Root, Vec<SealedPage>), Error> {
    let mut pages = vec![];
    let mut builder = Builder::new(keys, PARAMS_V1, sealer, &NoEdges);
    for (k, v) in rows {
        builder.push(k, v, &mut pages).map_err(page_error)?;
    }
    let root = builder.finish(&mut pages).map_err(page_error)?;
    Ok((root, pages))
}

fn page_error(e: ProllyError) -> Error {
    terr(e.into())
}
fn invalid() -> Error {
    Error::Protocol("Inconsistent published view.".into())
}

impl View {
    /// Commit a publication to the local queue. It reflects one verified log
    /// position, so earlier writes in this space must have finished syncing.
    /// Normal outbox retries, crash recovery and cancellation apply.
    pub async fn publish(&self) -> Result<Publication, Error> {
        let inner = &self.space.inner;
        let cell = self.space.check_writable()?;
        let mut st = cell.state.lock().await;
        let snapshot = tree::prov_locked(inner, &cell, &mut st).await?;
        let seq = cell.rec.borrow().seq;
        if snapshot.next_seq != seq.saturating_add(1) {
            return Err(Error::InvalidArgument(
                "Wait for changes in this space to sync, then publish again.".into(),
            ));
        }
        let data = self.rows(&snapshot).await?;
        let mut stage = Stage::new(inner, &cell, &snapshot)?;
        let def = self.definition();
        let keys = stage.keys.clone();
        let tag = Hash32(keys.stk.view_name_tag(def.name(), def.version()));
        let tk = tree_keys(&keys.stk);
        let scope = keys.plaintext(self.space.id);
        let dk = scope.is_none().then(|| key(&keys, def));
        let (root, pages) = match &dk {
            Some(k) => build_root(&data, &tk, Some(&SpaceChunking::new(k)))?,
            None => build_root(&data, &tk, scope.as_ref().map(|s| s as &dyn PageSealer))?,
        };
        let top = pages.last().ok_or_else(invalid)?;
        let root_plain = top
            .r#ref
            .open_in(scope, &top.ciphertext)
            .map_err(page_error)?;
        let desc = Descriptor {
            seq,
            epoch: keys.epoch,
            code_hash: self.index.code_hash,
            manifest: ManifestId(top.r#ref.id.0),
            edges_hash: EdgesHash(top.edges_hash),
            chunk_mac: dk.map_or([0; 32], |k| k.chunk_mac(&root_plain)),
            hash: root.hash,
            level: root.level,
            count: root.count,
        };
        let body = PayloadBody::View(ViewBody {
            seq,
            name: def.name().to_owned(),
            version: def.version(),
            code_hash: Hash32(desc.code_hash),
        });
        let plain = OpPlain::View(ViewPlain {
            name_tag: tag,
            manifest_id: desc.manifest,
            edges_hash: desc.edges_hash,
        });
        stage.push(plain_op(&plain, &body, None)).await?;
        let field = field(&tag);
        let value = MetaValue::Bytes(desc.to_cbor()).to_bytes();
        stage.meta(ROOT, &field, Some(value.clone())).await?;
        let root_record = stage
            .state
            .record(ROOT)
            .await
            .map_err(terr)?
            .ok_or_else(invalid)?;
        if root_record.meta.get(&field) != Some(&value) {
            return Err(Error::InvalidArgument(
                "No room for another view on this space.".into(),
            ));
        }
        crate::check_tx_size(inner, &stage.ops)?;
        let n_pages = pages.len() as u64;
        let mut chunks = vec![];
        // Builder emits children before parents. Group leaves with the next
        // branch, and register each branch's own edges before its parent's.
        for p in pages {
            let id = p.r#ref.id;
            let bytes = p.ciphertext.len() as u64;
            inner
                .db
                .blob_put(BlobKind::Pending, &id.0, &p.ciphertext)
                .await?;
            stage.pending_bytes += bytes;
            chunks.push(JobChunk(id, bytes));
            if !p.edges.is_empty() || id.0 == desc.manifest.0 {
                stage.uploads.push(UploadJob {
                    chunks: std::mem::take(&mut chunks),
                    manifest_id: ManifestId(id.0),
                    locality: tag.0,
                    edges: p.edges,
                    edges_hash: EdgesHash(p.edges_hash),
                    uploaded: 0,
                    edges_done: false,
                });
            }
        }
        let bytes = stage.pending_bytes;
        stage
            .commit(inner, &cell, format!("Publish view {}", def.name()))
            .await?;
        Ok(Publication {
            seq,
            entries: desc.count,
            pages: n_pages,
            bytes,
            manifest_id: desc.manifest,
        })
    }

    pub(super) async fn query_published(
        &self,
        cell: &SpaceCell,
        snapshot: &Rc<ProvTree>,
        bounds: &Bounds,
        seq: u64,
        read: ViewRead,
    ) -> Result<ViewPage, Error> {
        let def = self.definition();
        let current = cell
            .view()
            .and_then(|v| v.state.current_epoch())
            .ok_or(Error::KeyUnavailable)?;
        let keys = Deriver::new(&self.space.inner)
            .epoch_keys(&cell.id, current)
            .ok_or(Error::KeyUnavailable)?;
        let tag = Hash32(keys.stk.view_name_tag(def.name(), def.version()));
        let root = snapshot
            .state
            .record(ROOT)
            .await
            .map_err(terr)?
            .ok_or_else(invalid)?;
        let Some(meta) = root.meta.get(&field(&tag)) else {
            return self
                .local(snapshot, bounds, seq, None, ViewSource::Local)
                .await;
        };
        let Some(d) = Descriptor::from_meta(meta) else {
            return self
                .local(snapshot, bounds, seq, None, ViewSource::Rebuilt)
                .await;
        };
        let origin = if d.code_hash != self.index.code_hash {
            ViewSource::Incompatible
        } else if self.index.rejected.get() == Some((d.seq, d.manifest)) {
            ViewSource::Rebuilt
        } else if snapshot.next_seq != seq.saturating_add(1) || !self.fresh(d.seq, seq, tag).await?
        {
            // A concurrent writer may have appended between computing the
            // publication and delivery of the signed batch.
            ViewSource::Outdated
        } else {
            match self.read_index(snapshot, bounds, &d, tag, read).await {
                Ok(result) => return Ok(ViewPage { seq, ..result }),
                Err(
                    e @ (Error::Tamper(_)
                    | Error::SpaceFaulted(_)
                    | Error::Store(_)
                    | Error::Host(_)),
                ) => return Err(e),
                // An unavailable or inconsistent published index is never
                // authoritative. Rebuild from verified tree data on this device.
                Err(_) => ViewSource::Rebuilt,
            }
        };
        self.local(snapshot, bounds, seq, Some(d.seq), origin).await
    }

    async fn batch(&self, seq: u64) -> Result<Option<Batch>, Error> {
        let inner = &self.space.inner;
        let s = self.space.id;
        let Some(raw) = inner.db.get(table::BATCH_LOG, &seq_key(&s, seq)).await? else {
            return Ok(None);
        };
        let corrupt = || Error::Store(StoreError::Corrupt("View log record".into()));
        let (position, _, bytes) = split_log_record(&raw).map_err(|_| corrupt())?;
        let batch: Batch = from_slice(bytes).map_err(|_| corrupt())?;
        if position != seq || batch.space_id != s {
            return Err(corrupt());
        }
        Ok(Some(batch))
    }

    /// A view publication cannot change another view's rows. Check its paired
    /// metadata write as well, since writers can submit arbitrary batches.
    fn publication_metadata(&self, batch: &Batch) -> Option<Vec<u8>> {
        let [view, meta] = batch.ops.as_slice() else {
            return None;
        };
        let (OpPlain::View(plain), OpPlain::Meta) = (&view.plain, &meta.plain) else {
            return None;
        };
        let id = self.space.id;
        let keys = Deriver::new(&self.space.inner).epoch_keys(&id, meta.epoch)?;
        let (_, PayloadBody::Meta(raw)) = keys.payloads().decode(&id, meta).ok()? else {
            return None;
        };
        let mut op = payload::decode_meta(raw.as_bytes()).ok()?;
        if op.node != ROOT || op.set.len() != 1 {
            return None;
        }
        op.set.remove(&field(&plain.name_tag))?
    }

    async fn fresh(&self, covered: u64, through: u64, tag: Hash32) -> Result<bool, Error> {
        let Some(published) = covered.checked_add(1) else {
            return Ok(false);
        };
        // Bound the work even when a writer supplies an ancient descriptor.
        // Missing, truncated, or unrelated log entries require a local rebuild.
        if published > through || through - published > 64 {
            return Ok(false);
        }
        for seq in published..through {
            let Some(batch) = self.batch(seq + 1).await? else {
                return Ok(false);
            };
            // Only other views can intervene. An announcement for this same
            // tag here would put its publication after the claimed cursor,
            // even if a checkpoint has already absorbed the intervening edit.
            if self.publication_metadata(&batch).is_none()
                || matches!(&batch.ops[0].plain, OpPlain::View(p) if p.name_tag == tag)
            {
                return Ok(false);
            }
        }
        Ok(true)
    }

    // If the log entry is still resident, require a matching announcement in
    // the same verified batch. After truncation a verified checkpoint contains
    // the encrypted descriptor, so a cold client needs only its root record.
    async fn check_announcement(
        &self,
        snapshot: &ProvTree,
        seq: u64,
        d: &Descriptor,
        tag: Hash32,
    ) -> Result<(), Error> {
        let inner = &self.space.inner;
        let s = self.space.id;
        let expected = MetaValue::Bytes(d.to_cbor()).to_bytes();
        let Some(batch) = self.batch(seq).await? else {
            // The current root includes the overlay, where a delayed batch
            // might have written this descriptor. Require the checkpoint at
            // the exact expected announcement position to contain it already.
            if snapshot.state.base_pos().map(|p| p.seq) != Some(seq) {
                return Err(invalid());
            }
            let bytes = snapshot
                .state
                .reader()
                .get(&node_key(ROOT))
                .await
                .map_err(page_error)?
                .ok_or_else(invalid)?;
            let base = NodeRecord::decode(&bytes).map_err(terr)?;
            base.check_for(ROOT).map_err(terr)?;
            return (base.meta.get(&field(&tag)) == Some(&expected))
                .then_some(())
                .ok_or_else(invalid);
        };
        if self.publication_metadata(&batch) != Some(expected) {
            return Err(invalid());
        }
        let announcement = &batch.ops[0];
        let OpPlain::View(plain) = &announcement.plain else {
            return Err(invalid());
        };
        let keys = Deriver::new(inner)
            .epoch_keys(&s, announcement.epoch)
            .ok_or(Error::KeyUnavailable)?;
        let (_, PayloadBody::View(body)) = keys
            .payloads()
            .decode(&s, announcement)
            .map_err(|_| invalid())?
        else {
            return Err(invalid());
        };
        if plain.name_tag != tag
            || plain.manifest_id != d.manifest
            || plain.edges_hash != d.edges_hash
            || body.seq != d.seq
            || body.version != self.definition().version()
            || body.name != self.definition().name()
            || body.code_hash.0 != d.code_hash
        {
            return Err(invalid());
        }
        Ok(())
    }

    async fn read_index(
        &self,
        snapshot: &Rc<ProvTree>,
        b: &Bounds,
        d: &Descriptor,
        tag: Hash32,
        read: ViewRead,
    ) -> Result<ViewPage, Error> {
        let seq = d.seq.checked_add(1).ok_or_else(invalid)?;
        self.check_announcement(snapshot, seq, d, tag).await?;
        let inner = &self.space.inner;
        let keys = Deriver::new(inner)
            .epoch_keys(&self.space.id, d.epoch)
            .ok_or(Error::KeyUnavailable)?;
        let tk = tree_keys(&keys.stk);
        let def = self.definition();
        let dk = keys
            .plaintext(self.space.id)
            .is_none()
            .then(|| key(&keys, def));
        let root = d.root(dk.as_ref())?;
        let origin = if read == ViewRead::Verify {
            let local = self.rows(snapshot).await?;
            let (expected, _) = build_root(&local, &tk, None)?;
            if expected.hash != root.hash
                || expected.count != root.count
                || expected.level != root.level
            {
                self.index.rejected.set(Some((d.seq, d.manifest)));
                return Err(invalid());
            }
            ViewSource::Verified
        } else {
            ViewSource::Published
        };
        let reader = Reader::new(
            ClientPages::new(inner, self.space.id, keys.confidentiality),
            tk,
            PARAMS_V1,
            root,
            ChunkId(d.manifest.0),
            PageCache::new(PAGE_CACHE_BYTES),
        );
        let hi = Excluded(b.hi.as_slice());
        let matching = reader
            .count(Included(&b.lo), hi)
            .await
            .map_err(page_error)?;
        let start = b
            .after
            .as_deref()
            .map_or(Included(b.lo.as_slice()), Excluded);
        let mut cursor = reader.range(start, hi);
        let mut rows = Vec::new();
        let mut last = None;
        let mut next = None;
        while let Some((raw, value)) = cursor.next().await.map_err(page_error)? {
            if rows.len() >= b.limit {
                next = last;
                break;
            }
            let row = decode_row(&value)?;
            if row.key.len() != def.fields() || row.entry_key()? != raw {
                return Err(invalid());
            }
            last = Some(raw);
            rows.push(row);
        }
        if matching > d.count
            || matching < rows.len() as u64
            || (b.after.is_none() && rows.len() as u64 != matching.min(b.limit as u64))
        {
            return Err(invalid());
        }
        // Verify both ends of every returned page and one sample per 32
        // intervening rows. No file content is downloaded by this check.
        for (i, row) in rows.iter().enumerate() {
            if i % 32 != 0 && i + 1 != rows.len() {
                continue;
            }
            let actual = snapshot.state.record(row.id).await.map_err(terr)?;
            let projected = actual
                .map(|actual| def.row(row.id, actual))
                .transpose()?
                .flatten();
            if projected.as_ref() != Some(row)
                || snapshot.state.path(row.id).await.map_err(terr)?.is_none()
            {
                self.index.rejected.set(Some((d.seq, d.manifest)));
                return Err(invalid());
            }
        }
        Ok(ViewPage {
            rows,
            next,
            total: d.count,
            matching,
            seq,
            published_seq: Some(d.seq),
            source: origin,
            pages: reader.fetched().0,
        })
    }
}
