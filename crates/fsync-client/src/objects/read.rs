//! Reads (client.md C-10.4): version choice, root and sub-manifests, the `edges_hash`
//! check, range planning, chunk fetches (whole chunks or segment ranges) with verification,
//! and the cache (C-10.6).

use futures::{FutureExt, StreamExt, future::LocalBoxFuture, stream::FuturesOrdered};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, VecDeque};
use std::rc::Rc;

use fsync_chunk::consts::{FRAME_LEN_PREFIX, SEGMENT};
use fsync_chunk::plaintext::{self, Plaintext, SegmentIndex};
use fsync_chunk::{
    ChunkRef, Content, Manifest, ReadSpan, SubManifest, chunk_id, edge_list, edges_hash,
    open_data_chunk, open_data_segments, plan_range,
};
use fsync_proto::ErrorCode;
use fsync_proto::api::{ChunkRead, ReadChunk, ReadRequest};
use fsync_proto::codec::from_seq;
use fsync_proto::ids::{ChunkId, ManifestId, NodeId, SpaceId, VersionId};

use crate::config::READ_GROUP_MAX;
use crate::error::Error;
use crate::events::Event;
use crate::host::{BlobKind, BlobWrite};
use crate::inner::Inner;
use crate::objects::{Material, read_batch::Transfer};

/// What a read reads.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Target {
    /// The winner head of the provisional layer (C-10.4 step 1).
    Head(NodeId, Option<VersionId>),
    /// A given version.
    Version(NodeId, VersionId),
}

/// A chunk this client can serve locally: `Cache`, then `Pending` (C-10.4 step 2).
async fn local(inner: &Inner, id: &ChunkId) -> Result<Option<Vec<u8>>, Error> {
    if let Some(b) = crate::objects::cache::get(inner, &id.0).await? {
        return Ok(Some(b));
    }
    Ok(inner.db.blob_get(BlobKind::Pending, &id.0).await?)
}

/// As [`local`], leaving out a cached or pinned copy that is damaged. A pending
/// copy is returned as it is, and fails verification if it is damaged.
async fn intact(inner: &Inner, id: &ChunkId) -> Result<Option<Vec<u8>>, Error> {
    if let Some(b) = crate::objects::cache::get_intact(inner, &id.0).await? {
        return Ok(Some(b));
    }
    Ok(inner.db.blob_get(BlobKind::Pending, &id.0).await?)
}

fn not_found(e: Error) -> Error {
    match e {
        Error::Server {
            code: ErrorCode::NotFound,
            ..
        } => Error::VersionGone,
        other => other,
    }
}

/// `POST .../chunks/read` under `manifest`; `not_found` → `VersionGone` (C-10.4 step 6).
async fn fetch(
    inner: &Inner,
    s: &SpaceId,
    base: Option<String>,
    manifest: &ManifestId,
    chunks: Vec<ReadChunk>,
    small: bool,
) -> Result<HashMap<ChunkId, Vec<u8>>, Error> {
    // Start an isolated request immediately. Only overlap with another
    // small read can open a collection window. Large streams and ranges
    // keep their original request pacing.
    let _slot = if small
        && let [chunk] = chunks.as_slice()
        && chunk.first_segment.is_none()
        && chunk.last_segment.is_none()
        && let Some(limit) = inner.api.instance()?.limits.read_batch.filter(|&n| n > 1)
    {
        let reads = &inner.small_reads;
        if let Some(first) = reads.first.try_lock() {
            Some(first)
        } else {
            match reads
                .get(
                    &inner.api,
                    *s,
                    base.clone(),
                    fsync_proto::api::WholeChunk {
                        manifest_id: *manifest,
                        chunk_id: chunk.chunk_id,
                    },
                    limit,
                )
                .await?
            {
                Transfer::Ready(bytes) => return Ok([(chunk.chunk_id, bytes)].into()),
                Transfer::Direct => None,
                Transfer::Retry(offline) => {
                    return reads
                        .retry(
                            &inner.api,
                            offline,
                            fetch_direct(inner, s, base, manifest, chunks),
                        )
                        .await;
                }
            }
        }
    } else {
        None
    };
    fetch_direct(inner, s, base, manifest, chunks).await
}

async fn fetch_direct(
    inner: &Inner,
    s: &SpaceId,
    base: Option<String>,
    manifest: &ManifestId,
    chunks: Vec<ReadChunk>,
) -> Result<HashMap<ChunkId, Vec<u8>>, Error> {
    let want: Vec<ChunkId> = chunks.iter().map(|c| c.chunk_id).collect();
    let body = inner
        .api
        .chunks_read(
            s,
            &ReadRequest {
                manifest_id: *manifest,
                via: None,
                chunks,
            },
            base,
        )
        .await
        .map_err(not_found)?;
    let mut out = HashMap::new();
    for r in from_seq::<ChunkRead>(&body) {
        let r = r.map_err(|e| Error::Protocol(format!("chunks/read: {e}")))?;
        out.insert(r.chunk_id, r.ciphertext.0);
    }
    if want.iter().any(|c| !out.contains_key(c)) {
        return Err(Error::Protocol(
            "chunks/read omitted a requested chunk".into(),
        ));
    }
    Ok(out)
}

/// Whole containers of `ids` under `manifest`: local blobs, else one `chunks/read`. Fetched
/// containers are returned unverified; callers open them (ID and tags) before caching.
async fn containers(
    inner: &Inner,
    s: &SpaceId,
    base: Option<String>,
    manifest: &ManifestId,
    ids: &[ChunkId],
    batchable: bool,
) -> Result<(HashMap<ChunkId, Vec<u8>>, Vec<ChunkId>), Error> {
    let mut out = HashMap::new();
    let mut missing = Vec::new();
    for id in ids {
        match intact(inner, id).await? {
            Some(b) => {
                out.insert(*id, b);
            }
            None => missing.push(*id),
        }
    }
    if !missing.is_empty() {
        let got = fetch(
            inner,
            s,
            base,
            manifest,
            missing
                .iter()
                .map(|c| ReadChunk {
                    chunk_id: *c,
                    first_segment: None,
                    last_segment: None,
                })
                .collect(),
            batchable,
        )
        .await?;
        out.extend(got);
    }
    Ok((out, missing))
}

/// An opened object: its root manifest and every data chunk ref in order.
pub(crate) struct Opened {
    batchable: bool,
    plaintext: Option<Plaintext>,
    segments: SegmentIndex,
    pub manifest_id: ManifestId,
    pub manifest: Manifest,
    pub refs: Vec<ChunkRef>,
}

impl Opened {
    fn spans(&self, range: std::ops::Range<u64>) -> VecDeque<ReadSpan> {
        match self.plaintext {
            Some(_) => plaintext::plan_range(&self.refs, range),
            None => plan_range(&self.refs, range),
        }
        .into()
    }
}

/// C-10.4 steps 2–3: root manifest (`Manifest::open_root` checks ID and tags), sub-manifests
/// (`SubManifest::open`), and the `edges_hash` check once per version per process; a mismatch
/// is `FaultyWriter` (spec 5.3) and the read fails.
pub(crate) async fn open_object(
    inner: &Inner,
    s: &SpaceId,
    base: Option<String>,
    m: &Material,
) -> Result<Opened, Error> {
    open_with(inner, s, base, m, None, false).await
}

pub(crate) async fn open_with(
    inner: &Inner,
    s: &SpaceId,
    base: Option<String>,
    m: &Material,
    pin: Option<&crate::pins::Sink<'_>>,
    interactive: bool,
) -> Result<Opened, Error> {
    let root_id = ChunkId(m.manifest_id.0);
    // A root is itself a single container even for a very large file.
    // Decide from the object's signed size and the caller's intent first.
    let batchable = !interactive && m.size <= SMALL_FILE;
    let (mut got, fetched) = containers(
        inner,
        s,
        base.clone(),
        &m.manifest_id,
        &[root_id],
        batchable,
    )
    .await?;
    let container = got
        .remove(&root_id)
        .ok_or_else(|| Error::Protocol("root manifest missing".into()))?;
    let mode = inner
        .space_cell(s)
        .ok_or(Error::NotFound)?
        .confidentiality()?;
    let plaintext = match mode {
        crate::Confidentiality::E2ee => None,
        crate::Confidentiality::Plaintext => Some(
            Plaintext::for_manifest(m.manifest_id, &container)
                .map_err(|e| Error::Protocol(format!("plaintext manifest: {e}")))?,
        ),
    };
    let mut segments = SegmentIndex::default();
    let manifest = match plaintext {
        Some(scope) => scope.read_manifest_indexed(m.manifest_id, &container, &mut segments),
        None => Manifest::open_root(&m.fk, &m.manifest_id, &container),
    }
    .map_err(|e| Error::Protocol(format!("root manifest: {e}")))?;
    if let Some(sink) = pin {
        if m.size != manifest.size {
            return Err(Error::FaultyWriter("file and manifest sizes differ".into()));
        }
        // Encrypted continuations begin at 40,000 references, beyond
        // the pin budget. Clear files may have smaller continuations.
        if plaintext.is_none() && matches!(manifest.content, Content::Subs(_)) {
            return Err(crate::pins::too_many());
        }
        sink.keep(inner, root_id, &container).await?;
    } else if !fetched.is_empty() {
        crate::objects::cache::put_verified_read(inner, &root_id.0, &container).await?;
    }
    let mut subs = Vec::new();
    let refs = match &manifest.content {
        Content::Inline(_) => Vec::new(),
        Content::Chunks(r) => r.clone(),
        Content::Subs(srefs) => {
            let ids: Vec<ChunkId> = srefs.iter().map(|r| r.id).collect();
            let mut all = Vec::new();
            for (batch, group) in ids.chunks(256).enumerate() {
                let (got, fetched) =
                    containers(inner, s, base.clone(), &m.manifest_id, group, false).await?;
                for (id, sr) in group.iter().zip(&srefs[batch * 256..]) {
                    let c = got
                        .get(id)
                        .ok_or_else(|| Error::Protocol("sub-manifest missing".into()))?;
                    let sm = match plaintext {
                        Some(scope) => scope.read_sub_indexed(sr, c, &mut segments),
                        None => SubManifest::open(sr, c),
                    }
                    .map_err(|e| Error::Protocol(format!("sub-manifest: {e}")))?;
                    if let Some(sink) = pin {
                        sink.keep(inner, *id, c).await?;
                    } else if fetched.contains(id) {
                        crate::objects::cache::put_verified_read(inner, &id.0, c).await?;
                    }
                    all.extend(sm.refs.iter().cloned());
                    subs.push(sm);
                }
            }
            all
        }
    };
    match plaintext {
        Some(scope) => scope.validate(&manifest, &subs),
        None => fsync_chunk::validate(&manifest, &subs),
    }
    .map_err(|e| Error::Protocol(format!("manifest: {e}")))?;
    let key = (*s, m.version_id);
    if !inner.edges_checked.borrow().contains(&key) {
        let el =
            edge_list(&manifest, &subs).map_err(|e| Error::Protocol(format!("edge list: {e}")))?;
        if edges_hash(&el) != m.edges_hash {
            inner.emit(Event::FaultyWriter {
                space: *s,
                version: m.version_id,
            });
            return Err(Error::FaultyWriter(format!(
                "version {} registered an edge list that differs from its manifest",
                m.version_id.to_hex()
            )));
        }
        inner.edges_checked.borrow_mut().insert(key);
    }
    Ok(Opened {
        batchable,
        plaintext,
        segments,
        manifest_id: m.manifest_id,
        manifest,
        refs,
    })
}

/// Keep an authenticated copy of an object's content after [`open_with`] kept
/// its manifests. The same checks apply on local and remote hits, and only one
/// read group is in flight at a time.
pub(crate) async fn pin_content(
    inner: &Inner,
    space: SpaceId,
    base: Option<String>,
    opened: Opened,
    size: u64,
    sink: &crate::pins::Sink<'_>,
) -> Result<(), Error> {
    let mut reader = Reader::new(space, base, opened, (0, size));
    while !reader.done() {
        reader.next_group_with(inner, Some(sink)).await?;
    }
    Ok(())
}

/// An ordered, bounded window of local lookups and HTTP requests. Only
/// immutable data is prefetched. Output, pinning and cache writes are
/// ordered, so cancellation never drops a cache update.
struct Prepared {
    group: Vec<ReadSpan>,
    have: HashMap<ChunkId, Vec<u8>>,
    plan: HashMap<ChunkId, Option<(u32, u32)>>,
    fetched: HashMap<ChunkId, Vec<u8>>,
}

enum Incoming {
    Containers(Prepared),
    Verified {
        plain: Vec<Vec<u8>>,
        cache: Vec<(ChunkId, Vec<u8>)>,
    },
}

// Consecutive files on the same link can avoid an extra round trip
// each. Trust only substantial network responses for a few seconds, for
// one space and at most two initial groups. Each file then uses its own
// measurements, so the hint can never keep a slow stream running wide.
#[derive(Default)]
pub(crate) struct RecentRead(Cell<Option<(SpaceId, u64)>>);

impl RecentRead {
    pub(crate) fn reset(&self) {
        self.0.set(None);
    }

    fn record(&self, space: SpaceId, bytes: u64, ms: u64, now: u64) {
        if bytes >= 512 << 10 {
            let fast = bytes.saturating_mul(1_000) >= ms.saturating_mul(2 << 20);
            self.0.set(fast.then_some((space, now)));
        }
    }

    fn fresh(&self, space: SpaceId, now: u64) -> bool {
        self.0.get().is_some_and(|(id, when)| {
            id == space && now.checked_sub(when).is_some_and(|age| age < 10_000)
        })
    }
}

// A desktop can buffer many requests even when its link cannot complete
// them inside the per-request deadline. Begin with a small probe and size
// the outstanding bytes from actual network reads, excluding cache hits.
#[derive(Clone, Copy, Default)]
struct ReadPace(u64);

impl ReadPace {
    // The smallest positive estimate forces one group at the minimum size
    // and is replaced by the next measured rate, even on a very slow link.
    const REPROBE: Self = Self(1);

    fn sample(self, bytes: u64, ms: u64) -> Self {
        if bytes == 0 {
            return self;
        }
        let rate = (bytes.saturating_mul(1000) / ms.max(1)).max(1);
        // Concurrent requests each measure a share of the link. Keep the
        // best sample unless a response is starting to risk a timeout.
        if ms > crate::config::HTTP_TIMEOUT_MS / 3 {
            Self(rate)
        } else {
            Self(self.0.max(rate))
        }
    }

    fn window(self, capacity: usize, max: u64) -> (usize, u64) {
        if self.0 == 0 {
            // Even the two largest indivisible chunks can take more than
            // a minute together on a 1 Mbps connection. Probe with one group.
            return (1, 4 << 20);
        }
        // Aim for at most sixteen seconds of traffic in flight. take_group
        // can always include a single indivisible container, up to 4 MiB
        // plus framing, even on very slow connections.
        let budget = self.0.saturating_mul(16).min(max * capacity as u64);
        let min_width = if self.0 < 192 << 10 { 1 } else { 2 };
        let width = (budget.div_ceil(max) as usize).max(min_width).min(capacity);
        (width, (budget / width as u64).clamp(1 << 20, max))
    }
}

struct Source {
    pace: Cell<ReadPace>,
    s: SpaceId,
    base: Option<String>,
    opened: Opened,
}

pub(crate) struct Reader {
    source: Rc<Source>,
    spans: VecDeque<ReadSpan>,
    pending: FuturesOrdered<LocalBoxFuture<'static, Result<Incoming, Error>>>,
    prepared: VecDeque<Result<Incoming, Error>>,
    stream_bytes: u64,
    // Only the ordered consumer advances this range. Speculative reads can
    // finish or fail in any order. None means the stream used its one resume.
    resume: Option<std::ops::Range<u64>>,
    verifier: Option<Rc<dyn crate::ChunkVerifier>>,
}

const SMALL_FILE: u64 = 256 * 1024;

// Pause before asking again for what a lost connection left out.
const RESUME_MS: u64 = 750;

impl crate::ReadStream {
    /// Request an interactive read such as a preview. Start each fetch
    /// independently of bulk downloads. Set this before the first read.
    /// Byte-range requests already use the interactive path.
    #[must_use]
    pub fn interactive(mut self) -> Self {
        self.state.interactive = true;
        if let Some(reader) = self.state.reader.as_mut()
            && let Some(source) = Rc::get_mut(&mut reader.source)
        {
            source.opened.batchable = false;
        }
        self
    }

    /// Initialize this read with a trusted local verifier. The verifier
    /// receives only full chunks. Keep small cacheable reads local so they
    /// do not need to pay the cost of starting a pool of helpers.
    pub async fn verify_with(
        &mut self,
        verifier: impl crate::ChunkVerifier + 'static,
    ) -> Result<(), Error> {
        if self.state.reader.is_none() && !self.state.done {
            self.state.init().await?;
        }
        let local_limit = self
            .state
            .inner
            .config
            .policy
            .cache_limit_bytes
            .min(16 << 20);
        if let Some(reader) = self.state.reader.as_mut()
            && reader.source.opened.plaintext.is_none()
            && reader.stream_bytes > local_limit
        {
            reader.verifier = Some(Rc::new(verifier));
        }
        Ok(())
    }
}

impl Reader {
    pub(crate) fn new(s: SpaceId, base: Option<String>, opened: Opened, range: (u64, u64)) -> Self {
        let spans = opened.spans(range.0..range.1);
        Reader {
            source: Rc::new(Source {
                pace: Cell::default(),
                s,
                base,
                opened,
            }),
            spans,
            pending: FuturesOrdered::new(),
            prepared: VecDeque::new(),
            stream_bytes: range.1.saturating_sub(range.0),
            resume: Some(range.0..range.1),
            verifier: None,
        }
    }

    /// Inline content (no data chunks).
    pub(crate) fn inline(&self) -> Option<&[u8]> {
        match &self.source.opened.manifest.content {
            Content::Inline(b) => Some(b),
            _ => None,
        }
    }

    pub(crate) fn done(&self) -> bool {
        self.spans.is_empty() && self.pending.is_empty() && self.prepared.is_empty()
    }

    fn take_group(&mut self, limit: u64) -> Vec<ReadSpan> {
        let mut group = Vec::new();
        let mut bytes = 0u64;
        while let Some(sp) = self.spans.front() {
            let r = &self.source.opened.refs[sp.chunk];
            let cost = fsync_chunk::container::container_len(u64::from(r.len));
            if !group.is_empty() && bytes + cost > limit {
                break;
            }
            bytes += cost;
            group.push(*sp);
            self.spans.pop_front();
        }
        group
    }

    /// Streams may own futures between calls. A dedicated pin or copy instead
    /// borrows the host, and consumes one group at a time.
    fn refill(&mut self, inner: &Rc<Inner>) {
        let pace = self.source.pace.get();
        let capacity = inner.host.stream_window;
        // Leave browser connections for sync and previews. A larger
        // window can leave minutes of data in flight after a sudden
        // bandwidth drop, even after cancelling the old requests.
        #[cfg(target_arch = "wasm32")]
        let capacity = capacity.min(3);
        if self.verifier.is_none()
            && self.source.opened.plaintext.is_none()
            && let Some(workers) = &inner.host.workers
        {
            self.verifier = workers.verifier(self.stream_bytes);
        }
        let cache = self.stream_bytes <= inner.config.policy.cache_limit_bytes;
        let max = READ_GROUP_MAX.min(super::upload::GROUP_BYTES);
        let (width, limit) =
            if pace.0 == 0 && inner.recent_read.fresh(self.source.s, inner.now_ms()) {
                (capacity.min(2), max)
            } else {
                pace.window(capacity, max)
            };
        while !self.spans.is_empty() && self.pending.len() + self.prepared.len() < width {
            let group = self.take_group(limit);
            let source = self.source.clone();
            let host = inner.clone();
            let verifier = self
                .verifier
                .as_ref()
                .filter(|_| {
                    group
                        .iter()
                        .all(|span| span.take == source.opened.refs[span.chunk].len)
                })
                .cloned();
            self.pending.push_back(
                async move {
                    let mut prepared = source.prepare(&host, group, false).await?;
                    if let Some(verifier) = verifier {
                        let (plain, replaced) =
                            source.verify(&host, &prepared, verifier.as_ref()).await?;
                        prepared.fetched.extend(replaced);
                        // Cache only requested, authenticated whole containers.
                        // Defer side effects until this group reaches the front.
                        let mut verified = Vec::new();
                        if cache {
                            for span in &prepared.group {
                                if let Some(bytes) = prepared.fetched.remove(&span.id) {
                                    verified.push((span.id, bytes));
                                }
                            }
                        }
                        return Ok(Incoming::Verified {
                            plain,
                            cache: verified,
                        });
                    }
                    Ok(Incoming::Containers(prepared))
                }
                .boxed_local(),
            );
        }
    }

    // Advance the lookups while an earlier group is being written. Waiting
    // until all its pieces have drained makes the browser fetch in waves.
    // Charge completed groups to the same window and deliver errors in order.
    fn prefetch(&mut self, inner: &Rc<Inner>) {
        self.refill(inner);
        while let Some(Some(result)) = self.pending.next().now_or_never() {
            self.prepared.push_back(result);
        }
    }

    async fn resume_after_disconnect(&mut self, inner: &Inner) -> Result<(), Error> {
        let Some(range) = self.resume.take() else {
            return Err(Error::Offline);
        };
        if range.end - range.start == self.stream_bytes {
            return Err(Error::Offline);
        }
        // A network change can strand a whole window sized for
        // the old link. Abort it, keep the exact same opened
        // manifest, and re-probe from the first undelivered byte.
        self.pending = FuturesOrdered::new();
        self.prepared.clear();
        self.spans = self.source.opened.spans(range);
        // The link may still be draining discarded requests.
        // Use the minimum window until a fresh sample arrives.
        self.source.pace.set(ReadPace::REPROBE);
        inner.recent_read.reset();
        let backoff = inner.host.clock.sleep_ms(RESUME_MS);
        if let Some(cancel) = inner.host.read_cancel() {
            use futures::future::{Either, select};
            futures::pin_mut!(backoff);
            if let Either::Left(_) = select(cancel, backoff).await {
                return Err(crate::host::HostError::Cancelled.into());
            }
        } else {
            backoff.await;
        }
        Ok(())
    }

    async fn next_stream_group(&mut self, inner: &Rc<Inner>) -> Result<Vec<Vec<u8>>, Error> {
        let prepared = loop {
            self.refill(inner);
            let next = match self.prepared.pop_front() {
                Some(result) => result,
                None => self.pending.next().await.ok_or(Error::NotFound)?,
            };
            match next {
                Ok(group) => break group,
                Err(Error::Offline) if self.source.pace.get().0 > 0 => {
                    self.resume_after_disconnect(inner).await?;
                }
                Err(error) => return Err(error),
            }
        };
        // A sequential transfer larger than the entire opportunistic cache
        // would evict every small file and its own first chunks. Explicit pins
        // and bounded previews retain their normal caching policy.
        let cache = self.stream_bytes <= inner.config.policy.cache_limit_bytes;
        let source = self.source.clone();
        let deliver = async move {
            match prepared {
                Incoming::Containers(prepared) => source.open(inner, prepared, None, cache).await,
                Incoming::Verified { plain, cache } => {
                    if !cache.is_empty() {
                        let entries: Vec<_> = cache
                            .iter()
                            .map(|(id, bytes)| BlobWrite { id: &id.0, bytes })
                            .collect();
                        super::cache::put_optional_group(inner, &entries).await?;
                    }
                    Ok(plain)
                }
            }
        };
        // Committing this group's verified cache entries can take longer
        // than the next fetch. Keep polling the bounded window, including
        // verifier workers, without starting a second cache commit. Results
        // (including failures) are still consumed strictly in stream order.
        futures::pin_mut!(deliver);
        let pieces = std::future::poll_fn(|cx| {
            use std::task::Poll;
            if let Poll::Ready(done) = deliver.as_mut().poll(cx) {
                return Poll::Ready(done);
            }
            if inner.host.stream_window > 1 {
                self.refill(inner);
                while let Poll::Ready(Some(result)) = self.pending.poll_next_unpin(cx) {
                    self.prepared.push_back(result);
                }
            }
            Poll::Pending
        })
        .await?;
        if let Some(range) = &mut self.resume {
            range.start += pieces.iter().map(|piece| piece.len() as u64).sum::<u64>();
        }
        Ok(pieces)
    }

    pub(crate) async fn next_group(&mut self, inner: &Inner) -> Result<Vec<Vec<u8>>, Error> {
        self.next_group_with(inner, None).await
    }

    async fn next_group_with(
        &mut self,
        inner: &Inner,
        pin: Option<&crate::pins::Sink<'_>>,
    ) -> Result<Vec<Vec<u8>>, Error> {
        let mut resumed = false;
        let prepared = loop {
            let (_, limit) = self.source.pace.get().window(1, READ_GROUP_MAX);
            let group = self.take_group(limit);
            match self
                .source
                .prepare(inner, group.clone(), pin.is_some())
                .await
            {
                // One lost request must not fail a large selection. Ask once
                // more, in smaller groups, unless nothing arrived before it.
                Err(Error::Offline) if !resumed && pin.is_some_and(|sink| sink.progressed()) => {
                    resumed = true;
                    for span in group.into_iter().rev() {
                        self.spans.push_front(span);
                    }
                    self.source.pace.set(ReadPace::REPROBE);
                    inner.recent_read.reset();
                    inner.host.clock.sleep_ms(RESUME_MS).await;
                }
                result => break result?,
            }
        };
        self.source.open(inner, prepared, pin, true).await
    }
}

impl Source {
    /// Whole chunks when the read needs more than half of the chunk, else its
    /// first through last segments (C-10.4, C-20.3 E-10).
    fn whole(&self, sp: &ReadSpan) -> bool {
        let len = u64::from(self.opened.refs[sp.chunk].len);
        u64::from(sp.take) * 2 > len
    }

    fn read_chunk(&self, r: &ChunkRef, bytes: &[u8]) -> Result<Vec<u8>, fsync_chunk::ChunkError> {
        match self.opened.plaintext {
            Some(scope) => scope.read_data(r, bytes).map(<[u8]>::to_vec),
            None => open_data_chunk(r, bytes),
        }
    }

    async fn prepare(
        &self,
        inner: &Inner,
        group: Vec<ReadSpan>,
        pin: bool,
    ) -> Result<Prepared, Error> {
        // Local whole chunks first; the rest in one request, one entry per distinct chunk
        // (repeated content can reference the same chunk from several spans). A chunk is
        // fetched as segments only when every span of it wants the same segment range.
        let mut have: HashMap<ChunkId, Vec<u8>> = HashMap::new();
        let mut plan: HashMap<ChunkId, Option<(u32, u32)>> = HashMap::new();
        let mut order: Vec<ChunkId> = Vec::new();
        for sp in &group {
            if !plan.contains_key(&sp.id) {
                order.push(sp.id);
            }
            let want = if pin || self.whole(sp) {
                None
            } else {
                Some((sp.first_segment, sp.last_segment))
            };
            match plan.get(&sp.id) {
                None => {
                    plan.insert(sp.id, want);
                }
                Some(prev) if *prev != want => {
                    plan.insert(sp.id, None);
                }
                Some(_) => {}
            }
        }
        // Probe distinct IDs together. In a browser, a cold serial probe
        // would wait for two IndexedDB transactions per chunk before
        // even issuing the HTTP read. Keep request and output order stable.
        let mut probes = futures::stream::iter(order)
            .map(|id| async move { (id, local(inner, &id).await) })
            .buffered(8);
        let mut req = Vec::new();
        while let Some((id, found)) = probes.next().await {
            if let Some(b) = found? {
                have.insert(id, b);
                continue;
            }
            let seg = plan[&id];
            req.push(ReadChunk {
                chunk_id: id,
                first_segment: seg.map(|s| s.0),
                last_segment: seg.map(|s| s.1),
            });
        }
        let fetched = if req.is_empty() {
            HashMap::new()
        } else {
            let started = inner.now_ms();
            let fetched = fetch(
                inner,
                &self.s,
                self.base.clone(),
                &self.opened.manifest_id,
                req,
                self.opened.batchable &&
                    matches!(self.opened.refs.as_slice(), [one] if u64::from(one.len) <= SMALL_FILE),
            )
            .await
            .inspect_err(|_| inner.recent_read.reset())?;
            let now = inner.now_ms();
            let elapsed = now.saturating_sub(started);
            let bytes = fetched.values().map(|b| b.len() as u64).sum();
            inner.recent_read.record(self.s, bytes, elapsed, now);
            self.pace.set(self.pace.get().sample(bytes, elapsed));
            fetched
        };
        Ok(Prepared {
            group,
            have,
            plan,
            fetched,
        })
    }

    /// A second chance for a local chunk that failed to open. If its bytes no
    /// longer match its ID, drop the damaged copy and get another one, which
    /// the caller has to verify. `None` if the bytes are intact, so that the
    /// file itself is at fault, or if they belong to a pending write.
    async fn replacement(
        &self,
        inner: &Inner,
        id: ChunkId,
        damaged: &[u8],
    ) -> Result<Option<Vec<u8>>, Error> {
        if chunk_id(damaged) == id {
            return Ok(None);
        }
        super::cache::discard_damaged(inner, &id.0).await?;
        if let Some(bytes) = intact(inner, &id).await? {
            return Ok((chunk_id(&bytes) == id).then_some(bytes));
        }
        let whole = ReadChunk {
            chunk_id: id,
            first_segment: None,
            last_segment: None,
        };
        let base = self.base.clone();
        let manifest = &self.opened.manifest_id;
        Ok(fetch(inner, &self.s, base, manifest, vec![whole], false)
            .await?
            .remove(&id))
    }

    // Each full span still needs its own authenticated ref,
    // even when several spans point to the same ciphertext.
    // Also returns verified replacements of damaged local chunks.
    async fn verify(
        &self,
        inner: &Inner,
        prepared: &Prepared,
        verifier: &dyn crate::ChunkVerifier,
    ) -> Result<(Vec<Vec<u8>>, HashMap<ChunkId, Vec<u8>>), Error> {
        let invalid = |e| Error::Protocol(format!("data chunk: {e}"));
        let replaced = RefCell::new(HashMap::new());
        let mut work = futures::stream::iter(&prepared.group)
            .map(|span| async {
                let reference = &self.opened.refs[span.chunk];
                let container = prepared
                    .have
                    .get(&span.id)
                    .or_else(|| prepared.fetched.get(&span.id))
                    .ok_or_else(|| Error::Protocol("chunk missing".into()))?;
                if let Some(data) = verifier.verify(reference, container).await
                    && data.len() == reference.len as usize
                {
                    return Ok(data);
                }
                let failed = match open_data_chunk(reference, container) {
                    Ok(data) => return Ok(data),
                    Err(e) => invalid(e),
                };
                if !prepared.have.contains_key(&span.id) {
                    return Err(failed);
                }
                let bytes = self
                    .replacement(inner, span.id, container)
                    .await?
                    .ok_or(failed)?;
                let data = open_data_chunk(reference, &bytes).map_err(invalid)?;
                replaced.borrow_mut().insert(span.id, bytes);
                Ok(data)
            })
            .buffered(4);
        let mut out = Vec::with_capacity(prepared.group.len());
        while let Some(piece) = work.next().await {
            out.push(piece?);
        }
        drop(work);
        Ok((out, replaced.into_inner()))
    }

    async fn open(
        &self,
        inner: &Inner,
        prepared: Prepared,
        pin: Option<&crate::pins::Sink<'_>>,
        cache: bool,
    ) -> Result<Vec<Vec<u8>>, Error> {
        let Prepared {
            group,
            mut have,
            plan,
            mut fetched,
        } = prepared;
        // Segment ranges opened once per chunk.
        let mut segs: HashMap<ChunkId, Vec<u8>> = HashMap::new();
        let mut uses: HashMap<ChunkId, usize> = HashMap::new();
        for sp in &group {
            *uses.entry(sp.id).or_default() += 1;
        }
        let mut out = Vec::with_capacity(group.len());
        // Keep newly verified whole containers until this bounded group
        // is complete. Never cache a partial range or an unverified body.
        let cache = cache && pin.is_none();
        let mut verified = Vec::new();
        for sp in &group {
            let r = &self.opened.refs[sp.chunk];
            let data_start = match self.opened.plaintext {
                Some(_) => plaintext::data_start(sp.first_segment),
                None => (u64::from(sp.first_segment) * SEGMENT).saturating_sub(FRAME_LEN_PREFIX),
            };
            let x = (data_start + u64::from(sp.skip)) as usize;
            let y = x + sp.take as usize;
            if let Some(b) = have.get(&sp.id) {
                let invalid = |e| Error::Protocol(format!("data chunk: {e}"));
                let plain = match self.read_chunk(r, b) {
                    Ok(plain) => plain,
                    Err(e) => {
                        let bytes = self
                            .replacement(inner, sp.id, b)
                            .await?
                            .ok_or_else(|| invalid(e))?;
                        let plain = self.read_chunk(r, &bytes).map_err(invalid)?;
                        if cache {
                            verified.push(sp.id);
                        }
                        have.insert(sp.id, bytes);
                        plain
                    }
                };
                if let Some(sink) = pin {
                    sink.keep(inner, sp.id, &have[&sp.id]).await?;
                } else {
                    out.push(take_plain(plain, x, y)?);
                }
            } else if plan.get(&sp.id).copied().flatten().is_some() {
                let data = match segs.entry(sp.id) {
                    std::collections::hash_map::Entry::Occupied(o) => o.into_mut(),
                    std::collections::hash_map::Entry::Vacant(v) => {
                        let b = fetched
                            .remove(&sp.id)
                            .ok_or_else(|| Error::Protocol("segment range missing".into()))?;
                        let data = match self.opened.plaintext {
                            Some(scope) => self
                                .opened
                                .segments
                                .read(scope, r, sp, &b)
                                .map(<[u8]>::to_vec),
                            None => open_data_segments(r, sp.first_segment, sp.last_segment, &b)
                                .map(|(_, data)| data),
                        }
                        .map_err(|e| Error::Protocol(format!("data segments: {e}")))?;
                        v.insert(data)
                    }
                };
                let skip = sp.skip as usize;
                out.push(slice(data, skip, skip + sp.take as usize)?);
            } else {
                let b = fetched
                    .remove(&sp.id)
                    .ok_or_else(|| Error::Protocol("chunk missing".into()))?;
                let plain = self
                    .read_chunk(r, &b)
                    .map_err(|e| Error::Protocol(format!("data chunk: {e}")))?;
                if let Some(sink) = pin {
                    sink.keep(inner, sp.id, &b).await?;
                } else {
                    if cache {
                        verified.push(sp.id);
                    }
                    out.push(take_plain(plain, x, y)?);
                }
                have.insert(sp.id, b);
            }
            if let Some(n) = uses.get_mut(&sp.id) {
                *n -= 1;
                if *n == 0 {
                    if !cache {
                        have.remove(&sp.id);
                    }
                    segs.remove(&sp.id);
                }
            }
        }
        if !verified.is_empty() {
            let entries: Vec<_> = verified
                .iter()
                .map(|id| BlobWrite {
                    id: &id.0,
                    bytes: &have[id],
                })
                .collect();
            super::cache::put_optional_group(inner, &entries).await?;
        }
        Ok(out)
    }
}

// A sequential download consumes the entire verified allocation. Only
// ranges need a smaller copy to avoid retaining the rest of the chunk.
fn take_plain(b: Vec<u8>, x: usize, y: usize) -> Result<Vec<u8>, Error> {
    if x == 0 && y == b.len() {
        Ok(b)
    } else {
        slice(&b, x, y)
    }
}

fn slice(b: &[u8], x: usize, y: usize) -> Result<Vec<u8>, Error> {
    b.get(x..y)
        .map(<[u8]>::to_vec)
        .ok_or_else(|| Error::Protocol("chunk shorter than its reference".into()))
}

/// State of a [`crate::ReadStream`].
pub(crate) struct StreamState {
    pub inner: Rc<Inner>,
    pub space: SpaceId,
    pub target: Target,
    pub range: Option<(u64, u64)>,
    pub interactive: bool,
    pub reader: Option<Reader>,
    pub ready: VecDeque<Vec<u8>>,
    pub done: bool,
}

impl StreamState {
    async fn init(&mut self) -> Result<(), Error> {
        let inner = &self.inner;
        let cell = inner.space_cell(&self.space).ok_or(Error::NotFound)?;
        let prov = crate::tree::prov(inner, &cell).await?;
        let (node, v) = match self.target {
            Target::Version(n, v) => (n, v),
            Target::Head(n, expected) => {
                let rec = prov
                    .state
                    .record(n)
                    .await
                    .map_err(crate::tree::terr)?
                    .ok_or(Error::NotFound)?;
                if rec.mount.is_some() {
                    return Err(Error::NotFound);
                }
                let w = rec.winner().ok_or(Error::NotFound)?;
                if w.kind != fsync_tree::HeadKind::Version {
                    return Err(Error::NotFound);
                }
                // Seeking opens multiple streams. Check the requested
                // revision in the same snapshot that resolves the head.
                // A link must never gain access to history on replacement.
                if let Some(id) = expected
                    && (id != VersionId(w.version_id)
                        || prov
                            .state
                            .path(n)
                            .await
                            .map_err(crate::tree::terr)?
                            .is_none())
                {
                    return Err(Error::NotFound);
                }
                (n, VersionId(w.version_id))
            }
        };
        let m = crate::versions::material(inner, &self.space, &prov.state, node, v).await?;
        let size = m.size;
        let opened = open_with(inner, &self.space, cell.base(), &m, None, self.interactive).await?;
        let (a, b) = match self.range {
            None => (0, size),
            Some((a, b)) => (a.min(size), b.min(size)),
        };
        let r = Reader::new(self.space, cell.base(), opened, (a, b.max(a)));
        if let Some(bytes) = r.inline() {
            let (a, b) = (a as usize, (b.max(a) as usize).min(bytes.len()));
            if a < b {
                self.ready.push_back(bytes[a..b].to_vec());
            }
            self.done = true;
            return Ok(());
        }
        self.reader = Some(r);
        Ok(())
    }

    /// The next piece of plaintext (C-3.6 `ReadStream::next`).
    pub(crate) async fn next(&mut self) -> Option<Result<Vec<u8>, Error>> {
        if let Some(p) = self.ready.pop_front() {
            if let Some(r) = self.reader.as_mut() {
                r.prefetch(&self.inner);
            }
            return Some(Ok(p));
        }
        if self.done {
            return None;
        }
        if self.reader.is_none() {
            if let Err(e) = self.init().await {
                self.done = true;
                return Some(Err(e));
            }
            if let Some(p) = self.ready.pop_front() {
                return Some(Ok(p));
            }
            if self.done {
                return None;
            }
        }
        let inner = self.inner.clone();
        loop {
            if let Some(p) = self.ready.pop_front() {
                return Some(Ok(p));
            }
            let Some(r) = self.reader.as_mut() else {
                self.done = true;
                return None;
            };
            if r.done() {
                self.done = true;
                return None;
            }
            match r.next_stream_group(&inner).await {
                Ok(pieces) => self
                    .ready
                    .extend(pieces.into_iter().filter(|p| !p.is_empty())),
                Err(e) => {
                    self.reader = None;
                    self.done = true;
                    return Some(Err(e));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::tests::setup;
    use fsync_chunk::{SpaceChunking, seal_data_chunk};
    use fsync_crypto::secret::DedupKey;
    use pollster::block_on;

    #[test]
    fn only_recent_network_data_from_the_same_space_can_skip_the_probe() {
        let hint = RecentRead::default();
        let s = SpaceId([1; 16]);
        hint.record(s, 64 << 10, 1, 100);
        assert!(!hint.fresh(s, 100));
        hint.record(s, 1 << 20, 200, 300);
        assert!(hint.fresh(s, 5_000));
        assert!(!hint.fresh(SpaceId([2; 16]), 500));
        assert!(!hint.fresh(s, 299));
        assert!(!hint.fresh(s, 10_300));
        hint.record(s, 1 << 20, 2_000, 10_520);
        assert!(!hint.fresh(s, 10_521));
        hint.record(s, 1 << 20, 200, 10_722);
        hint.reset();
        assert!(!hint.fresh(s, 10_723));
    }

    #[test]
    fn cold_download_expands_on_success_and_slows_after_a_long_read() {
        let cold = ReadPace::default();
        assert_eq!(cold.window(8, 8 << 20), (1, 4 << 20));
        assert_eq!(ReadPace::REPROBE.window(8, 8 << 20), (1, 1 << 20));
        assert_eq!(
            ReadPace::REPROBE.sample(768 << 10, 30).window(8, 8 << 20),
            (8, 8 << 20)
        );
        assert_eq!(
            cold.sample(0, 1).window(8, 8 << 20),
            cold.window(8, 8 << 20)
        );
        let narrow = cold.sample(4 << 20, 34_000);
        assert_eq!(narrow.window(8, 8 << 20).0, 1);
        assert!(narrow.window(1, READ_GROUP_MAX).1 <= 2 << 20);
        let slow = cold.sample(2 << 20, 6_000);
        let (width, limit) = slow.window(8, 8 << 20);
        assert_eq!(width, 2);
        assert!(limit < 3 << 20);
        assert_eq!(slow.window(1, 8 << 20).0, 1);
        let fast = slow.sample(1 << 20, 20);
        assert_eq!(fast.window(8, 8 << 20), (8, 8 << 20));
        assert_eq!(fast.window(2, 8 << 20), (2, 8 << 20));
        assert_eq!(
            fast.sample(8 << 20, 7_000).window(8, 8 << 20),
            fast.window(8, 8 << 20)
        );
        assert_eq!(fast.sample(4 << 20, 33_000).window(8, 8 << 20).0, 1);
    }

    #[test]
    fn completed_prefetches_keep_their_slots_and_order() {
        let (_, sync, space) = setup("prefetch@example.org");
        let inner = &sync.inner;
        let width = inner.host.stream_window;
        // Use two repeated containers, so even many groups cost just two
        // entries in the fake store. The halves differ to expose reordering.
        let keys = SpaceChunking::new(&DedupKey::from_bytes([3; 32]));
        let mut refs = Vec::new();
        for byte in [1, 2] {
            let (r, sealed) = seal_data_chunk(&keys, &vec![byte; 1 << 20]).unwrap();
            block_on(
                inner
                    .db
                    .blob_put(BlobKind::Pending, &r.id.0, &sealed.container),
            )
            .unwrap();
            refs.extend(std::iter::repeat_n(r, width * 5));
        }
        let size = (refs.len() as u64) << 20;
        let opened = Opened {
            batchable: false,
            plaintext: None,
            segments: SegmentIndex::default(),
            manifest_id: ManifestId([1; 32]),
            manifest: Manifest {
                size,
                media_type: None,
                content: Content::Chunks(refs.clone()),
            },
            refs,
        };
        let mut reader = Reader::new(space.id(), None, opened, (0, size));
        // Exercise the full window even though all chunks in this fixture are local.
        reader
            .source
            .pace
            .set(ReadPace::default().sample(1 << 20, 20));
        let mut count = 0;
        while !reader.done() {
            for _ in 0..8 {
                reader.prefetch(inner);
                assert!(reader.pending.len() + reader.prepared.len() <= width);
            }
            if count == 0 {
                assert_eq!(reader.prepared.len(), width);
                assert!(!reader.spans.is_empty());
            }
            for bytes in block_on(reader.next_stream_group(inner)).unwrap() {
                assert_eq!(bytes.len(), 1 << 20);
                assert_eq!(bytes[0], if count < width * 5 { 1 } else { 2 });
                count += 1;
            }
        }
        assert_eq!(count, width * 10);
    }
}
