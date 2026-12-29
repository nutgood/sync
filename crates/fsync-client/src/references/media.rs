//! Reference media reuse the existing upload, chunking and object formats.
//! A reader never receives a source-space capability, dedup key or signed URL.
use super::*;
use crate::{PutSource, objects};
use fsync_chunk::{
    ChunkId, Content, Manifest, SubManifest,
    container::{container_len, segment_byte_range},
    edge_list, edges_hash, open_data_segments,
    plaintext::Plaintext,
    plan_range,
};
use std::ops::Range;

impl Library {
    /// Upload a file once. References contain only an immutable manifest pointer.
    pub async fn create_file(
        &mut self,
        input: PutSource,
        media_type: &str,
        metadata: &[u8],
    ) -> Result<Endpoint, Error> {
        let object = Endpoint {
            id: random_id()?,
            incarnation: 1,
        };
        self.store_file(
            publisher::blank(object.clone()),
            input,
            media_type,
            metadata,
        )
        .await?;
        Ok(object)
    }

    /// Store a new file edition with a fresh file key. Existing album links stay put.
    pub async fn replace_file(
        &mut self,
        object: &Endpoint,
        input: PutSource,
        media_type: &str,
        metadata: &[u8],
    ) -> Result<Receipt, Error> {
        let mut rev = publisher::blank(object.clone());
        rev.previous = self.revision(object)?;
        self.store_file(rev, input, media_type, metadata).await
    }

    async fn store_file(
        &mut self,
        mut rev: Revision,
        input: PutSource,
        media_type: &str,
        metadata: &[u8],
    ) -> Result<Receipt, Error> {
        let source = self
            .graph
            .enrollment
            .as_ref()
            .ok_or_else(invalid)?
            .source
            .space;
        let epoch = self.epoch(source, true).await?;
        let cell = self.inner.space_cell(&source).ok_or(Error::NotFound)?;
        let keys = Deriver::new(&self.inner)
            .epoch_keys(&source, epoch.epoch)
            .ok_or(Error::KeyUnavailable)?;
        let obj = objects::chunk_object(
            &self.inner,
            &cell,
            &keys.dk,
            input,
            media_type,
            Some(epoch.epoch),
        )
        .await?;
        objects::upload::reference_media(&self.inner, &cell, &obj).await?;
        rev.media = Some(Media {
            manifest: obj.manifest_id,
            edges: obj.edges_hash,
            size: obj.size,
        });
        let file = (!self.readable()).then(|| obj.fk.expose_secret());
        let pending = self.edition(rev, metadata, file, None)?;
        self.submit(pending).await
    }

    async fn container(
        &self,
        obj: &SharedObject,
        chunk: ChunkId,
        range: Option<Window>,
    ) -> Result<Vec<u8>, Error> {
        let q = Fetch {
            library: self.scope.library,
            object: obj.object.clone(),
            revision: obj.revision,
            path: obj.path.clone(),
            via: Vec::new(),
            chunk,
            range,
        };
        let mut req = Req::new(Method::Post, "/v1/references/fetch")
            .cbor(q.to_cbor())
            .cancellable_read();
        // Saturated media readers return a temporary refusal. Keep the
        // exact edition and authorization path, and reauthorize each try.
        let mut backoff = crate::retry::Backoff::new();
        for _ in 0..2 {
            let error = match self.inner.api.send_ref(&mut req).await {
                Ok(response) => return Ok(response.body),
                Err(e) if e.code() == Some(&ErrorCode::Unavailable) => e,
                Err(e) => return Err(e),
            };
            let delay = error
                .problem()
                .and_then(|p| p.retry_after)
                .map_or_else(|| backoff.next_delay(), |s| s.saturating_mul(1000));
            if delay > crate::config::BACKOFF_CAP_MS {
                // Give the caller the requested delay instead of pinning
                // an interactive read or retrying before the requested time.
                return Err(error);
            }
            self.inner.host.clock.sleep_ms(delay).await;
        }
        Ok(self.inner.api.send_ref(&mut req).await?.body)
    }

    /// Read a bounded byte window of an exact edition. The service verifies
    /// authority on every manifest, submanifest and requested segment. No
    /// local pin or cache can quietly turn this into an unrestricted lookup.
    pub async fn read_range(
        &self,
        obj: &SharedObject,
        range: Range<u64>,
    ) -> Result<Vec<u8>, Error> {
        self.supported(obj.path.is_some())?;
        let media = obj.media.as_ref().ok_or(Error::NotFound)?;
        if range.start > range.end
            || range.end > media.size
            || (range.end - range.start) > 32 * 1024 * 1024
        {
            return Err(Error::InvalidArgument(
                "range outside file or over 32 MiB".into(),
            ));
        }
        let root = self.container(obj, ChunkId(media.manifest.0), None).await?;
        let plain = if self.readable() {
            Some(Plaintext::for_manifest(media.manifest, &root).map_err(|_| invalid())?)
        } else {
            None
        };
        let m = match plain {
            Some(scope) => scope.read_manifest(media.manifest, &root),
            None => Manifest::open_root(
                obj.file.as_ref().ok_or(Error::KeyUnavailable)?,
                &media.manifest,
                &root,
            ),
        }
        .map_err(|_| invalid())?;
        if m.size != media.size {
            return Err(invalid());
        }
        let mut subs = Vec::new();
        if let Content::Subs(index) = &m.content {
            for sr in index {
                let sealed = self.container(obj, sr.id, None).await?;
                let sub = match plain {
                    Some(scope) => scope.read_sub(sr, &sealed),
                    None => SubManifest::open(sr, &sealed),
                }
                .map_err(|_| invalid())?;
                subs.push(sub);
            }
        }
        match plain {
            Some(scope) => scope.validate(&m, &subs),
            None => fsync_chunk::validate(&m, &subs),
        }
        .map_err(|_| invalid())?;
        if edges_hash(&edge_list(&m, &subs).map_err(|_| invalid())?) != media.edges {
            return Err(invalid());
        }
        let refs = match m.content {
            Content::Inline(bytes) => {
                return bytes
                    .get(range.start as usize..range.end as usize)
                    .map(<[u8]>::to_vec)
                    .ok_or_else(invalid);
            }
            Content::Chunks(refs) => refs,
            Content::Subs(_) => subs.into_iter().flat_map(|s| s.refs).collect(),
        };
        let expected = (range.end - range.start) as usize;
        let mut out = Vec::with_capacity(expected);
        for span in plan_range(&refs, range) {
            let r = &refs[span.chunk];
            let slice = segment_byte_range(
                container_len(r.len.into()),
                Some(span.first_segment),
                Some(span.last_segment),
            )
            .ok_or_else(invalid)?;
            let data = if let Some(scope) = plain {
                // Plaintext containers use the full chunk for integrity checks.
                let bytes = self.container(obj, r.id, None).await?;
                let raw = scope.read_data(r, &bytes).map_err(|_| invalid())?;
                let start = (u64::from(span.first_segment) * fsync_chunk::consts::SEGMENT)
                    .saturating_sub(fsync_chunk::consts::FRAME_LEN_PREFIX);
                raw.get(start as usize..).ok_or_else(invalid)?.to_vec()
            } else {
                let bytes = self
                    .container(
                        obj,
                        r.id,
                        Some(Window {
                            start: slice.start,
                            end: slice.end,
                        }),
                    )
                    .await?;
                open_data_segments(r, span.first_segment, span.last_segment, &bytes)
                    .map_err(|_| invalid())?
                    .1
            };
            let start = span.skip as usize;
            out.extend_from_slice(
                data.get(start..start + span.take as usize)
                    .ok_or_else(invalid)?,
            );
        }
        if out.len() != expected {
            return Err(invalid());
        }
        Ok(out)
    }
}
