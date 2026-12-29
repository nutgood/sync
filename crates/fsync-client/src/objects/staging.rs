//! A single ordered path from host input to durable ciphertext. Reading,
//! scanning, disk flushes and network requests have separate bounded queues.
//! Only a completed disk write can supply data to early upload.
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    rc::Rc,
};

use fsync_chunk::{Content, ObjectWriter, SealedChunk};
use fsync_crypto::secret::{DedupKey, FileKey};
use fsync_proto::ids::ChunkId;
use futures::{FutureExt, StreamExt, stream::FuturesOrdered};

use super::{Chunked, chunk_err, streaming};
use crate::host::{BlobKind, BlobWrite, StoreError, WriteBatch};
use crate::inner::{Inner, SpaceCell};
use crate::store::JobChunk;
use crate::{Error, LocalFuture, PutSource};

/// Deduplicated data may also belong to an older intent. Keep the
/// pending copy alive across input awaits and until the job rows exist.
/// Aborted writes release their holds on drop, even without an executor.
#[derive(Default)]
pub(crate) struct Staging {
    users: Rc<RefCell<HashMap<ChunkId, usize>>>,
    abandoned: Rc<RefCell<HashSet<ChunkId>>>,
    deleting: futures::lock::Mutex<()>,
}

pub(crate) struct Hold {
    users: Rc<RefCell<HashMap<ChunkId, usize>>>,
    ids: Vec<ChunkId>,
    abandoned: Option<Rc<RefCell<HashSet<ChunkId>>>>,
    file: Option<Rc<streaming::File>>,
}

impl Hold {
    /// The outbox now owns these containers, including after a restart.
    pub(super) fn committed(&mut self) {
        self.abandoned = None;
        self.file = None;
    }

    fn add(&mut self, id: ChunkId) {
        *self.users.borrow_mut().entry(id).or_default() += 1;
        self.ids.push(id);
    }
}

impl Drop for Hold {
    fn drop(&mut self) {
        if let Some(file) = &self.file {
            file.cancel();
        }
        let mut abandoned = self.abandoned.as_ref().map(|ids| ids.borrow_mut());
        let mut users = self.users.borrow_mut();
        for id in &self.ids {
            if let Some(n) = users.get_mut(id) {
                *n -= 1;
                if *n == 0 {
                    users.remove(id);
                    if let Some(ids) = &mut abandoned {
                        ids.insert(*id);
                    }
                }
            }
        }
    }
}

/// Check in-memory holds before the durable scan so that a writer moving
/// from one to the other is never missed. New stores wait for an already
/// started deletion, then recreate the container as needed.
pub(crate) async fn release_pending(inner: &Inner, mut ids: Vec<ChunkId>) -> Result<(), Error> {
    let _delete = inner.staging.deleting.lock().await;
    ids.retain(|id| !inner.staging.users.borrow().contains_key(id));
    if ids.is_empty() {
        return Ok(());
    }
    let jobs = super::upload::pending_referenced_set(inner).await?;
    let release: Vec<_> = ids
        .into_iter()
        .filter(|id| !jobs.contains(id))
        .map(|id| id.0)
        .collect();
    if !release.is_empty() {
        inner
            .db
            .blob_delete_many(BlobKind::Pending, &release)
            .await?;
    }
    Ok(())
}

/// Drop cannot await storage. Revisit abandoned groups after cancellation
/// and before the next write or sync, even without a running network loop.
/// If collection itself fails or is cancelled, keep the candidates for retry.
pub(crate) async fn reap(inner: &Inner) -> Result<(), Error> {
    struct Retry<'a>(&'a RefCell<HashSet<ChunkId>>, HashSet<ChunkId>);
    impl Drop for Retry<'_> {
        fn drop(&mut self) {
            if !self.1.is_empty() {
                self.0.borrow_mut().extend(self.1.drain());
            }
        }
    }
    let pending = &inner.staging.abandoned;
    if pending.borrow().is_empty() {
        return Ok(());
    }
    let mut batch = Retry(pending, pending.take());
    release_pending(inner, batch.1.iter().copied().collect()).await?;
    batch.1.clear();
    Ok(())
}

/// C-10.1 step 3: a fresh FK, the selected DK's `SpaceChunking`, the source streamed through
/// `ObjectWriter` with every sealed container written as a `Pending` blob.
pub(crate) async fn chunk_source(
    inner: &Inner,
    cell: &SpaceCell,
    dk: &DedupKey,
    data: PutSource,
    media_type: &str,
) -> Result<Chunked, Error> {
    chunk_stream(inner, cell, dk, data, media_type, None, None).await
}

pub(super) async fn chunk_stream(
    inner: &Inner,
    cell: &SpaceCell,
    dk: &DedupKey,
    data: PutSource,
    media_type: &str,
    stream: Option<streaming::Stream>,
    tails: Option<&mut PendingTails>,
) -> Result<Chunked, Error> {
    reap(inner).await?;
    let temporary = stream.as_ref().and_then(|s| s.temporary.clone());
    let prepare = async {
        let mut sink = ChunkSink::new(inner, cell, dk, stream)?;
        let data = match &inner.host.workers {
            Some(workers) => workers.prepare(data),
            None => data,
        };
        match data {
            PutSource::Bytes(b) => sink.write(&b).await?,
            PutSource::Scanned(mut source) => {
                let mut first = Some(cell.obj_chunking.borrow_mut().get(dk).scanner_material());
                let mut pipeline = sink.w.pipeline(source.sealer());
                let mut rest = loop {
                    let block = source.next_block(first.take().as_deref()).await?;
                    let Some(cuts) = block
                        .candidates
                        .as_deref()
                        .filter(|_| !block.bytes.is_empty())
                    else {
                        sink.pending
                            .push(pipeline.flush().await.map_err(chunk_err)?)
                            .await?;
                        break block.bytes;
                    };
                    sink.pending
                        .push(pipeline.push(&block.bytes, cuts).await.map_err(chunk_err)?)
                        .await?;
                    inner.transfers.prepared(block.bytes.len());
                };
                // A helper can stop between any two blocks. Flush its earlier
                // seals before switching to the same writer's serial state.
                drop(pipeline);
                while !rest.is_empty() {
                    sink.write(&rest).await?;
                    rest = source.next_block(None).await?.bytes;
                }
            }
            PutSource::Reader(mut reader) => {
                let mut buf = vec![0u8; fsync_chunk::chunker::SCAN_BLOCK];
                loop {
                    let n = reader.read(&mut buf).await?;
                    if n == 0 {
                        break;
                    }
                    let block = buf.get(..n).ok_or_else(|| {
                        Error::InvalidArgument(
                            "byte source returned more than the requested size".into(),
                        )
                    })?;
                    sink.write(block).await?;
                }
            }
        }
        sink.finish(media_type, tails).await
    };
    // Short-lived callers get upload overlap even without Sync::run. A
    // local commit never waits for the network. The outbox rechecks any
    // interrupted request with have() just like after a restart.
    let result = match temporary {
        Some(queue) => queue.drive(inner, prepare).await,
        None => prepare.await,
    };
    if result.is_err() {
        let _ = reap(inner).await;
    }
    result
}

type Write<'a> = LocalFuture<'a, Result<Vec<SealedChunk>, Error>>;

struct PendingWrites<'a> {
    inner: &'a Inner,
    hold: Hold,
    stream: Option<streaming::Stream>,
    lens: HashMap<ChunkId, u64>,
    writes: FuturesOrdered<Write<'a>>,
    group: Vec<SealedChunk>,
    bytes: usize,
    limit: usize,
}

impl<'a> PendingWrites<'a> {
    fn budget(inner: &Inner) -> usize {
        match inner.host.stream_window {
            1..=2 => 2 << 20,
            3..=4 => 4 << 20,
            _ => 8 << 20,
        }
    }

    fn new(inner: &'a Inner, stream: Option<streaming::Stream>) -> Self {
        Self {
            inner,
            hold: Hold {
                users: inner.staging.users.clone(),
                abandoned: Some(inner.staging.abandoned.clone()),
                file: stream.as_ref().map(streaming::Stream::file),
                ids: Vec::new(),
            },
            // Send the first throughput probe without waiting for a full group.
            limit: if stream.is_some() {
                2 << 20
            } else {
                Self::budget(inner)
            },
            stream,
            lens: HashMap::new(),
            writes: FuturesOrdered::new(),
            group: Vec::new(),
            bytes: 0,
        }
    }

    fn stored(&mut self, group: Vec<SealedChunk>) {
        if let Some(stream) = &mut self.stream {
            for chunk in group {
                stream.push(self.inner, chunk);
            }
        }
    }

    async fn push(&mut self, sealed: Vec<SealedChunk>) -> Result<(), Error> {
        for chunk in sealed {
            if self
                .lens
                .insert(chunk.id, chunk.container.len() as u64)
                .is_some()
            {
                continue;
            }
            self.hold.add(chunk.id);
            self.bytes += chunk.container.len();
            self.group.push(chunk);
            if self.bytes >= self.limit {
                let group = std::mem::take(&mut self.group);
                self.writes
                    .push_back(Box::pin(store_pending(self.inner, group)));
                self.bytes = 0;
                self.limit = Self::budget(self.inner);
            }
            // Start storage now. At most two groups are live, including
            // the one being filled. A group can overshoot by one container.
            while let Some(Some(done)) = self.writes.next().now_or_never() {
                self.stored(done?);
            }
            if self.writes.len() >= 2
                && let Some(done) = self.writes.next().await
            {
                self.stored(done?);
            }
        }
        Ok(())
    }

    async fn finish(
        mut self,
        tail: Vec<SealedChunk>,
        tails: Option<&mut PendingTails>,
    ) -> Result<(HashMap<ChunkId, u64>, Hold), Error> {
        while let Some(done) = self.writes.next().await {
            self.stored(done?);
        }
        // Never stream the final tail or root, even if there is room in
        // the network queue. A small file needs just one durable commit.
        for chunk in tail {
            if self
                .lens
                .insert(chunk.id, chunk.container.len() as u64)
                .is_none()
            {
                self.hold.add(chunk.id);
                self.group.push(chunk);
            }
        }
        if let Some(tails) = tails {
            tails.append(self.inner, self.group).await?;
        } else if !self.group.is_empty() {
            store_pending(self.inner, self.group).await?;
        }
        Ok((self.lens, self.hold))
    }
}

pub(super) struct ChunkSink<'a> {
    fk: FileKey,
    w: ObjectWriter,
    pending: PendingWrites<'a>,
}

impl<'a> ChunkSink<'a> {
    pub(super) fn new(
        inner: &'a Inner,
        cell: &SpaceCell,
        dk: &DedupKey,
        stream: Option<streaming::Stream>,
    ) -> Result<Self, Error> {
        let fk = FileKey::generate()?;
        let chunking = cell.obj_chunking.borrow_mut().get(dk);
        let w = match cell.confidentiality()? {
            crate::Confidentiality::E2ee => ObjectWriter::new(chunking, fk.clone()),
            crate::Confidentiality::Plaintext => ObjectWriter::plaintext(
                chunking,
                fsync_chunk::plaintext::Plaintext(cell.id),
                fsync_crypto::rng::random32()?,
            ),
        };
        Ok(Self {
            w,
            fk,
            pending: PendingWrites::new(inner, stream),
        })
    }

    pub(super) async fn write(&mut self, mut b: &[u8]) -> Result<(), Error> {
        while !b.is_empty() {
            let p = self.w.write(b).map_err(chunk_err)?;
            self.pending.inner.transfers.prepared(p.consumed);
            b = &b[p.consumed..];
            self.pending.push(p.sealed).await?;
        }
        Ok(())
    }

    pub(super) async fn finish(
        self,
        media_type: &str,
        tails: Option<&mut PendingTails>,
    ) -> Result<Chunked, Error> {
        let Self { fk, w, pending } = self;
        let f = w.finish(Some(media_type.to_string())).map_err(chunk_err)?;
        let (lens, hold) = pending.finish(f.sealed, tails).await?;
        let subs: Vec<ChunkId> = match &f.manifest.content {
            Content::Subs(s) => s.iter().map(|r| r.id).collect(),
            _ => Vec::new(),
        };
        let mut order = Vec::with_capacity(f.edges.len() + 1);
        for c in f.edges.iter().filter(|c| !subs.contains(c)) {
            order.push(JobChunk(*c, lens.get(c).copied().unwrap_or(0)));
        }
        for c in &subs {
            order.push(JobChunk(*c, lens.get(c).copied().unwrap_or(0)));
        }
        let root = ChunkId(f.manifest_id.0);
        order.push(JobChunk(root, lens.get(&root).copied().unwrap_or(0)));
        if order.iter().any(|c| c.1 == 0) {
            return Err(Error::Protocol(
                "chunk writer did not return a container".into(),
            ));
        }
        Ok(Chunked {
            hold,
            manifest_id: f.manifest_id,
            edges: f.edges,
            edges_hash: f.edges_hash,
            size: f.size,
            fk,
            order,
        })
    }
}

/// Make all containers durable before any intent can reference them.
async fn store_pending(
    inner: &Inner,
    group: Vec<fsync_chunk::SealedChunk>,
) -> Result<Vec<fsync_chunk::SealedChunk>, Error> {
    // A hold is already registered for every member of this batch.
    // Only synchronize with prior deletes. Stores can overlap each other.
    drop(inner.staging.deleting.lock().await);
    let values: Vec<_> = group
        .iter()
        .map(|c| BlobWrite {
            id: &c.id.0,
            bytes: &c.container,
        })
        .collect();
    // Keep the target relative to the cache size before the write. If both
    // in-flight groups hit the same quota they can share the eviction.
    let cached = inner.cache_lru.borrow().total();
    let commit = || {
        inner
            .db
            .commit_blobs(BlobKind::Pending, &values, WriteBatch::default())
    };
    match commit().await {
        Err(StoreError::QuotaExceeded) if cached != 0 => {
            // Each group can overshoot its budget by one container. Only
            // sacrifice recoverable copies. Never drop a pin or a queued
            // upload, and fail before publication if the retry still fails.
            let reserve = 2
                * (PendingWrites::budget(inner) as u64 + fsync_chunk::consts::MAX_CHUNK_CIPHERTEXT);
            if cached < reserve {
                inner.pins.release_partials();
            }
            super::cache::evict_to(inner, cached.saturating_sub(reserve)).await?;
            commit().await?;
        }
        other => other?,
    }
    Ok(group)
}

/// Final chunks and manifests of sibling files can share one disk flush.
/// A selection is staged only after the last group has become durable.
#[derive(Default)]
pub(crate) struct PendingTails {
    group: Vec<fsync_chunk::SealedChunk>,
    bytes: usize,
}

impl PendingTails {
    async fn append(
        &mut self,
        inner: &Inner,
        chunks: Vec<fsync_chunk::SealedChunk>,
    ) -> Result<(), Error> {
        for chunk in chunks {
            let size = chunk.container.len();
            if self.group.len() >= 48 || self.bytes + size > 2 * 1024 * 1024 {
                self.flush(inner).await?;
            }
            self.bytes += size;
            self.group.push(chunk);
        }
        Ok(())
    }

    pub(crate) async fn flush(&mut self, inner: &Inner) -> Result<(), Error> {
        if !self.group.is_empty() {
            store_pending(inner, std::mem::take(&mut self.group)).await?;
            self.bytes = 0;
        }
        Ok(())
    }
}
