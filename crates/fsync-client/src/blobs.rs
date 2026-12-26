//! Immutable, content-addressed objects for applications (§13.4).
//!
//! An object and its encrypted directory entry are committed in one batch.
//! A [BlobRef] is suitable for embedding in an application record. It contains
//! a wrapped key and metadata, so keep the descriptor private. A bare server
//! manifest ID does not confer read access. Chunking, integrity checks, local
//! pending reads, ranges and cache rules are shared with files.

use crate::{
    Error, ManifestId, PutSource, ReadStream, Space, SpaceId, VersionId,
    inner::{Inner, SpaceCell},
    keyring::keys::{Deriver, EpochKeys},
    log::build::plain_meta,
    objects::{
        self, Material, Stage,
        read::{Reader, StreamState, Target},
    },
    store::{PlainOp, UploadJob},
};
use fsync_crypto::{
    secret::{DedupKey, FileKey},
    wrap::{SYM_WRAP_LEN, sym_unwrap, sym_wrap},
};
use fsync_proto::{
    codec::{Decode, DecodeError, Decoder, Encode, Encoder, Result as CodecResult, from_slice},
    ids::{EdgesHash, Hash32},
    op::{OpEnvelope, OpPlain, PayloadBody, SnapshotBody, SnapshotPlain, file_key_ad},
};
use fsync_tree::{
    ROOT,
    journal::{Header, Stream},
};

pub(crate) const NAME: &str = "fsync.blobs";
pub(crate) const EVENT_MEDIA: &str = "application/vnd.fsync.event";

/// The immutable encrypted object catalogue belonging to a space.
pub struct Blobs(Space);

/// Portable descriptor. Encoded with the SDK's canonical CBOR codec.
#[derive(Clone, PartialEq, Eq)]
pub struct BlobRef {
    space: SpaceId,
    id: ManifestId,
    edges: EdgesHash,
    epoch: u32,
    wrap: [u8; SYM_WRAP_LEN],
    name: String,
    media: String,
    size: u64,
}

impl core::fmt::Debug for BlobRef {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("BlobRef")
            .field("id", &self.id)
            .field("size", &self.size)
            .finish_non_exhaustive()
    }
}
impl Encode for BlobRef {
    fn encode(&self, e: &mut Encoder) {
        e.array(9);
        e.u64(1);
        self.space.encode(e);
        self.id.encode(e);
        self.edges.encode(e);
        e.u64(self.epoch.into());
        e.bytes(&self.wrap);
        e.text(&self.name);
        e.text(&self.media);
        e.u64(self.size);
    }
}
impl Decode for BlobRef {
    fn decode(d: &mut Decoder<'_>) -> CodecResult<Self> {
        d.array_of(9)?;
        let invalid = DecodeError::Invalid("blob descriptor");
        if d.u64()? != 1 {
            return Err(invalid);
        }
        let r = Self {
            space: d.decode()?,
            id: d.decode()?,
            edges: d.decode()?,
            epoch: d.decode()?,
            wrap: d.fixed()?,
            name: d.text()?.to_owned(),
            media: d.text()?.to_owned(),
            size: d.u64()?,
        };
        if !valid(&r.name, &r.media) {
            return Err(invalid);
        }
        Ok(r)
    }
}
fn valid(name: &str, media: &str) -> bool {
    name.len() <= 1024
        && !name.contains('\0')
        && (1..=255).contains(&media.len())
        && !media.chars().any(char::is_control)
}
impl BlobRef {
    /// Address of the sealed root manifest.
    pub fn id(&self) -> ManifestId {
        self.id
    }
    /// Plaintext byte count.
    pub fn size(&self) -> u64 {
        self.size
    }
    /// Application-supplied display label, never a filesystem path.
    pub fn name(&self) -> &str {
        &self.name
    }
    /// Application-supplied media type. Treat as untrusted.
    pub fn media_type(&self) -> &str {
        &self.media
    }
    /// Serialize a descriptor for private storage.
    pub fn to_bytes(&self) -> Vec<u8> {
        self.to_cbor()
    }
    /// Parse a descriptor. The key wrap is checked at read time.
    pub fn from_bytes(b: &[u8]) -> Result<Self, Error> {
        from_slice(b)
            .map_err(|_| Error::InvalidArgument("Invalid encrypted blob descriptor".into()))
    }

    fn ad(&self) -> fsync_crypto::wrap::SymWrapAd {
        file_key_ad(&self.space, self.epoch, &VersionId(self.id.0))
    }

    fn key(&self, keys: &EpochKeys) -> Result<FileKey, Error> {
        if keys.epoch != self.epoch {
            return Err(Error::KeyUnavailable);
        }
        let fk = sym_unwrap(&keys.sek.file_key_wrap_key(&ROOT.0), &self.wrap, &self.ad())
            .map_err(|_| Error::KeyUnavailable)?;
        Ok(FileKey::from_bytes(*fk))
    }

    fn wrap_at(&mut self, keys: &EpochKeys, fk: &[u8; 32]) -> Result<(), Error> {
        self.epoch = keys.epoch;
        self.wrap = sym_wrap(&keys.sek.file_key_wrap_key(&ROOT.0), fk, &self.ad())?;
        Ok(())
    }

    fn snapshot(&self, seq: u64, fk: &[u8; 32]) -> PlainOp {
        let mut op = objects::plain_op(
            &OpPlain::Snapshot(SnapshotPlain {
                manifest_id: self.id,
                edges_hash: self.edges,
            }),
            &PayloadBody::Snapshot(SnapshotBody {
                seq,
                state: Hash32(self.id.0),
                node_id: ROOT,
                fk_wrap: self.wrap,
            }),
            None,
        );
        op.fk = Some(*fk);
        op
    }

    pub(crate) fn validate_event(&self) -> bool {
        self.name.is_empty()
            && self.media == EVENT_MEDIA
            && self.size <= crate::streams::MAX_ENTRY_BYTES as u64
    }

    pub(crate) fn event_material(
        &self,
        inner: &crate::inner::Inner,
        space: SpaceId,
    ) -> Result<Material, Error> {
        if self.space != space || !self.validate_event() {
            return Err(Error::FaultyWriter(
                "Invalid application event descriptor".into(),
            ));
        }
        let keys = Deriver::new(inner)
            .epoch_keys(&space, self.epoch)
            .ok_or(Error::KeyUnavailable)?;
        Ok(self.material(self.key(&keys)?))
    }

    pub(crate) fn material(&self, fk: FileKey) -> Material {
        Material {
            version_id: VersionId(self.id.0),
            manifest_id: self.id,
            edges_hash: self.edges,
            fk,
            name: self.name.clone(),
            size: self.size,
            mtime: 0,
            media_type: self.media.clone(),
        }
    }

    /// Verify both signed envelopes. Only the signed snapshot is
    /// authoritative for FK and epoch. Older clients could sign a descriptor
    /// prepared in a different epoch after reconnecting.
    pub(crate) fn signed(
        space: SpaceId,
        keys: &EpochKeys,
        bytes: &[u8],
        companion: &OpEnvelope,
        seen: u64,
    ) -> Result<Self, Error> {
        let bad = || Error::FaultyWriter("Invalid signed application object".into());
        let mut r = Self::from_bytes(bytes).map_err(|_| bad())?;
        let OpPlain::Snapshot(plain) = &companion.plain else {
            return Err(bad());
        };
        let (header, PayloadBody::Snapshot(body)) = keys
            .payloads()
            .decode(&space, companion)
            .map_err(|_| bad())?
        else {
            return Err(bad());
        };
        if r.space != space
            || r.id != plain.manifest_id
            || r.edges != plain.edges_hash
            || body.state.0 != r.id.0
            || body.node_id != ROOT
            || body.seq > seen
            || header.doc_id.is_some()
            || companion.node_tag != Default::default()
            || companion.epoch != keys.epoch
            || r.epoch > keys.epoch
        {
            return Err(bad());
        }
        let mut authoritative = r.clone();
        authoritative.epoch = keys.epoch;
        authoritative.wrap = body.fk_wrap;
        let fk = authoritative.key(keys).map_err(|_| bad())?;
        if r.epoch == keys.epoch {
            if r.key(keys).map_err(|_| bad())?.expose_secret() != fk.expose_secret() {
                return Err(bad());
            }
        } else {
            r = authoritative;
        }
        Ok(r)
    }
}

fn catalog_header(account: crate::AccountId, device: crate::DeviceId) -> Result<Header, Error> {
    let mut id = [0; 16];
    fsync_crypto::rng::fill(&mut id).map_err(|_| Error::Rng)?;
    Ok(Header {
        stream: Stream::new(NAME, 1).expect("valid blob index name"),
        account,
        device,
        id,
        parts: 1,
        through: 0,
        object: true,
        guard: None,
    })
}

/// Application inputs are read before taking the space mutex. Catalogue
/// objects use the space DK and may need re-chunking after a rotation.
/// Private journal objects always use a fresh, independent DK.
pub(crate) struct Prepared {
    object: objects::Chunked,
    catalogue_epoch: Option<u32>,
}

pub(crate) async fn prepare_event(
    inner: &Inner,
    cell: &SpaceCell,
    data: &[u8],
    guarded: bool,
) -> Result<Prepared, Error> {
    // A history-free grant leaves the deduplication key intact. Never share
    // deterministic chunks between private events or with ordinary files.
    let dk = DedupKey::generate()?;
    // Guarded work (including SQLite) must pass the outbox history check
    // before any bytes are sent. It still benefits from the common workers
    // and bounded storage pipeline.
    let epoch = if guarded {
        None
    } else {
        cell.view().and_then(|v| v.state.current_epoch())
    };
    let object = objects::chunk_object(
        inner,
        cell,
        &dk,
        PutSource::Bytes(data.to_vec()),
        EVENT_MEDIA,
        epoch,
    )
    .await?;
    Ok(Prepared {
        object,
        catalogue_epoch: None,
    })
}

/// A hidden large event and a listed immutable blob share the same object
/// codec. Only an explicit catalogue header creates a public API blob.
pub(crate) async fn stage_object(
    inner: &Inner,
    cell: &SpaceCell,
    stage: &mut Stage,
    header: Header,
    name: &str,
    prepared: Prepared,
    media: &str,
) -> Result<BlobRef, Error> {
    let obj = match prepared.catalogue_epoch {
        Some(epoch) if epoch != stage.keys.epoch => {
            objects::rechunk(inner, cell, &stage.keys, prepared.object, media).await?
        }
        _ => prepared.object,
    };
    let mut r = BlobRef {
        space: cell.id,
        id: obj.manifest_id,
        edges: obj.edges_hash,
        epoch: stage.keys.epoch,
        wrap: [0; SYM_WRAP_LEN],
        name: name.into(),
        media: media.into(),
        size: obj.size,
    };
    r.wrap_at(&stage.keys, obj.fk.expose_secret())?;
    stage.push(plain_meta(&header.op(0, &r.to_bytes()))).await?;
    stage
        .push(r.snapshot(cell.rec().seq, obj.fk.expose_secret()))
        .await?;
    stage.pending_bytes += obj.order.iter().map(|c| c.1).sum::<u64>();
    stage.holds.push(obj.hold);
    stage.uploads.push(UploadJob {
        edges: obj.edges,
        chunks: obj.order,
        locality: [0; 32],
        uploaded: 0,
        edges_done: false,
        edges_hash: r.edges,
        manifest_id: r.id,
    });
    Ok(r)
}

/// A queued object can cross an epoch boundary between staging and signing.
/// Rebuild its embedded catalogue descriptor alongside the snapshot FK.
pub(crate) fn refresh_descriptor(
    space: SpaceId,
    keys: &EpochKeys,
    ops: &[PlainOp],
) -> Result<Option<PlainOp>, Error> {
    let [marker, object] = ops else {
        return Ok(None);
    };
    if marker.kind != "meta" || object.kind != "snapshot" || object.node_id.is_some() {
        return Ok(None);
    }
    let Some(fsync_tree::Input::Meta(m)) = crate::tree::plain_input(marker) else {
        return Ok(None);
    };
    let Some((h, _, bytes)) = Header::from_op(&m) else {
        return Ok(None);
    };
    if !h.object && h.stream.name() != NAME {
        return Ok(None);
    }
    let mut r = BlobRef::from_bytes(bytes)?;
    if r.space != space {
        return Err(Error::InvalidArgument(
            "Application object belongs to another space".into(),
        ));
    }
    if r.epoch == keys.epoch {
        return Ok(None);
    }
    r.wrap_at(keys, object.fk.as_ref().ok_or(Error::KeyUnavailable)?)?;
    Ok(Some(plain_meta(&h.op(0, &r.to_bytes()))))
}

impl Space {
    /// Access application objects without creating a file or visible tree node.
    pub fn blobs(&self) -> Blobs {
        Blobs(self.clone())
    }
}

impl Blobs {
    /// Stage an object with a private label and content type. Returns after
    /// the local ciphertext and its upload intent have been stored durably.
    pub async fn put(&self, name: &str, data: PutSource, media: &str) -> Result<BlobRef, Error> {
        if !valid(name, media) {
            return Err(Error::InvalidArgument(
                "Invalid object label or media type".into(),
            ));
        }
        let cell = self.0.check_writable()?;
        let inner = &self.0.inner;
        let epoch = cell
            .view()
            .and_then(|v| v.state.current_epoch())
            .ok_or(Error::KeyUnavailable)?;
        let keys = Deriver::new(inner)
            .epoch_keys(&cell.id, epoch)
            .ok_or(Error::KeyUnavailable)?;
        let object =
            objects::chunk_object(inner, &cell, &keys.dk, data, media, Some(epoch)).await?;
        let prepared = Prepared {
            object,
            catalogue_epoch: Some(epoch),
        };
        self.0
            .staged(
                "store application blob".into(),
                async |inner, cell, stage| {
                    let h = catalog_header(stage.account, stage.device)?;
                    stage_object(inner, cell, stage, h, name, prepared, media).await
                },
            )
            .await
    }

    /// List descriptors in log order. A caller with a stored [BlobRef] can
    /// read directly without scanning this catalogue.
    pub async fn list(&self) -> Result<Vec<BlobRef>, Error> {
        let reader = self.0.stream(NAME, 1)?.reader().await?;
        catalogue(&reader, self.0.id).await
    }

    /// Fetch by sealed manifest address. The catalogue supplies the wrapped key.
    pub async fn get_by_id(
        &self,
        id: ManifestId,
        range: Option<(u64, u64)>,
    ) -> Result<ReadStream, Error> {
        let descriptor = self
            .list()
            .await?
            .into_iter()
            .find(|x| x.id == id)
            .ok_or(Error::NotFound)?;
        self.get(&descriptor, range).await
    }

    /// Open all or part of an object. The half-open range is clamped to its length.
    pub async fn get(&self, r: &BlobRef, range: Option<(u64, u64)>) -> Result<ReadStream, Error> {
        let cell = self.0.cell()?;
        cell.check_not_faulted()?;
        if r.space != cell.id {
            return Err(Error::KeyUnavailable);
        }
        let inner = &self.0.inner;
        let keys = Deriver::new(inner).epoch_keys(&r.space, r.epoch);
        let replacement;
        let (r, fk) = if let Some(k) = keys {
            (r, r.key(&k)?)
        } else {
            // A durable application record can still embed an older wrap.
            // Match all immutable fields before accepting a current wrap.
            replacement = self
                .list()
                .await?
                .into_iter()
                .find(|x| {
                    x.id == r.id
                        && x.space == r.space
                        && x.edges == r.edges
                        && x.name == r.name
                        && x.media == r.media
                        && x.size == r.size
                        && x.epoch > r.epoch
                })
                .ok_or(Error::KeyUnavailable)?;
            let current = Deriver::new(inner)
                .epoch_keys(&replacement.space, replacement.epoch)
                .ok_or(Error::KeyUnavailable)?;
            (&replacement, replacement.key(&current)?)
        };
        self.open(r, fk, range).await
    }

    pub(crate) async fn event(&self, r: &BlobRef) -> Result<Vec<u8>, Error> {
        if r.space != self.0.id || !r.validate_event() {
            return Err(Error::FaultyWriter(
                "Invalid application event descriptor".into(),
            ));
        }
        let keys = Deriver::new(&self.0.inner)
            .epoch_keys(&r.space, r.epoch)
            .ok_or(Error::KeyUnavailable)?;
        let mut stream = self.open(r, r.key(&keys)?, None).await?;
        let mut buffer = Vec::with_capacity(r.size as usize);
        while let Some(bytes) = stream.next().await {
            let bytes = bytes?;
            if bytes.len() > (r.size as usize).saturating_sub(buffer.len()) {
                return Err(Error::FaultyWriter(
                    "Application object exceeds its size".into(),
                ));
            }
            buffer.extend_from_slice(&bytes);
        }
        if buffer.len() as u64 != r.size {
            return Err(Error::FaultyWriter("Incomplete application object".into()));
        }
        Ok(buffer)
    }

    async fn open(
        &self,
        r: &BlobRef,
        fk: FileKey,
        range: Option<(u64, u64)>,
    ) -> Result<ReadStream, Error> {
        let cell = self.0.cell()?;
        cell.check_not_faulted()?;
        let inner = &self.0.inner;
        let m = r.material(fk);
        let version = m.version_id;
        let opened =
            objects::read::open_with(inner, &r.space, cell.base(), &m, None, range.is_some())
                .await?;
        if opened.manifest.size != r.size || opened.manifest.media_type.as_deref() != Some(&r.media)
        {
            return Err(Error::FaultyWriter(
                "Blob descriptor differs from manifest".into(),
            ));
        }
        let (a, b) = range.unwrap_or((0, r.size));
        let a = a.min(r.size);
        let b = b.min(r.size).max(a);
        let reader = Reader::new(cell.id, cell.base(), opened, (a, b));
        let mut ready = std::collections::VecDeque::new();
        let done = if let Some(bytes) = reader.inline() {
            if a < b {
                ready.push_back(bytes[a as usize..b as usize].to_vec());
            }
            true
        } else {
            a == b
        };
        Ok(ReadStream {
            state: StreamState {
                inner: inner.clone(),
                space: r.space,
                target: Target::Version(ROOT, version),
                range,
                interactive: range.is_some(),
                reader: Some(reader),
                ready,
                done,
            },
        })
    }
}

async fn catalogue(
    reader: &crate::streams::StreamReader,
    space: SpaceId,
) -> Result<Vec<BlobRef>, Error> {
    let mut after = 0;
    let mut out = Vec::new();
    let mut positions = std::collections::BTreeMap::new();
    loop {
        let page = reader.read(after, 64).await?;
        if page.is_empty() {
            return Ok(out);
        }
        for event in page {
            after = event.seq;
            let r = BlobRef::from_bytes(&event.data)?;
            if r.space != space {
                return Err(Error::FaultyWriter("Blob belongs to another space".into()));
            }
            if let Some(&index) = positions.get(&r.id) {
                let old: &BlobRef = &out[index];
                if old.size != r.size
                    || old.name != r.name
                    || old.edges != r.edges
                    || old.media != r.media
                {
                    return Err(Error::FaultyWriter(
                        "Conflicting immutable blob descriptors".into(),
                    ));
                }
                out[index] = r;
            } else {
                positions.insert(r.id, out.len());
                out.push(r);
            }
        }
    }
}

/// Reissue just the immutable catalogue, once per manifest. Hidden event
/// objects never appear in this stream, even for large SQL snapshots.
pub(crate) async fn rewraps(
    inner: &Inner,
    cell: &SpaceCell,
    verified: &crate::tree::VerifiedTree,
) -> Result<Vec<Vec<PlainOp>>, Error> {
    let identity = inner.ready_identity()?;
    let keys = Deriver::new(inner);
    let view = cell.view().ok_or(Error::KeyUnavailable)?;
    let epoch = view.state.current_epoch().ok_or(Error::KeyUnavailable)?;
    let current = keys
        .epoch_keys(&cell.id, epoch)
        .ok_or(Error::KeyUnavailable)?;
    let space = Space {
        id: cell.id,
        inner: verified
            .state
            .reader()
            .store()
            .inner()
            .ok_or(Error::KeyUnavailable)?,
    };
    let catalog = space.stream(NAME, 1)?;
    let reader = catalog.on_verified(cell, verified)?;
    let mut batches = Vec::new();
    for mut r in catalogue(&reader, cell.id).await? {
        if r.epoch >= epoch {
            continue;
        }
        let original = keys
            .epoch_keys(&cell.id, r.epoch)
            .ok_or(Error::KeyUnavailable)?;
        let fk = r.key(&original)?;
        r.wrap_at(&current, fk.expose_secret())?;
        let header = catalog_header(identity.account_id(), identity.device_id())?;
        let ops = vec![
            plain_meta(&header.op(0, &r.to_bytes())),
            r.snapshot(cell.rec().seq, fk.expose_secret()),
        ];
        crate::check_tx_size(inner, &ops)?;
        batches.push(ops);
    }
    Ok(batches)
}
