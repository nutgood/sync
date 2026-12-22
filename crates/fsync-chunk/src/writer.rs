//! Streaming object writer (chunker.md C-15.1, C-16.1).

use std::sync::Arc;

use fsync_crypto::secret::FileKey;
use fsync_proto::ids::{ChunkId, EdgesHash, ManifestId};

use crate::chunker::CutState;
use crate::consts::{INLINE_MAX, MAX_REFS};
use crate::data::{ChunkRef, SealedChunk, seal_data_chunk};
use crate::edges::{EdgeList, edges_hash};
use crate::error::{ChunkError, ManifestError};
use crate::keys::SpaceChunking;
use crate::manifest::{Content, Manifest, SubManifest, SubRef};

/// Result of one [`ObjectWriter::write`] call.
#[derive(Debug)]
pub struct WriteProgress {
    /// Bytes of the input consumed (a prefix; at most up to one chunk boundary).
    pub consumed: usize,
    /// Containers sealed by this call (0..=2: a data chunk, then possibly a sub-manifest).
    pub sealed: Vec<SealedChunk>,
}

/// Result of [`ObjectWriter::finish`].
#[derive(Debug)]
pub struct FinishedObject {
    /// Remaining containers: the last data chunk, the last sub-manifest, the root manifest
    /// (root always last).
    pub sealed: Vec<SealedChunk>,
    /// The root manifest's chunk ID.
    pub manifest_id: ManifestId,
    /// The root manifest.
    pub manifest: Manifest,
    /// The edge list (C-14.1), to register with the server.
    pub edges: Vec<ChunkId>,
    /// `edges_hash` of `edges` (C-14.2), for the version op.
    pub edges_hash: EdgesHash,
    /// Object size in bytes.
    pub size: u64,
}

/// Streams an object into sealed data chunks, sub-manifests and a root manifest (C-15.1,
/// C-16.1). Memory is bounded: at most one unsealed chunk (4 MiB), up to 40,000 pending
/// refs, and the edge list.
pub struct ObjectWriter {
    space: Arc<SpaceChunking>,
    fk: FileKey,
    cut: CutState,
    /// Bytes of the current, unterminated chunk.
    buf: Vec<u8>,
    /// Refs not yet in a sub-manifest (<= 40,000 between calls).
    pending: Vec<ChunkRef>,
    /// Sealed sub-manifests, in order.
    subs: Vec<SubRef>,
    /// Edges of sealed sub-manifests (sub ID, then its refs; C-14.1).
    edges: EdgeList,
    size: u64,
    /// After a failure every call fails the same way.
    failed: Option<ChunkError>,
}

impl core::fmt::Debug for ObjectWriter {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ObjectWriter")
            .field("size", &self.size)
            .field("pending_refs", &self.pending.len())
            .field("subs", &self.subs.len())
            .finish_non_exhaustive()
    }
}

impl ObjectWriter {
    /// A writer for one object version under a fresh `fk` (C-12.1: a fresh random FK per
    /// root manifest; the caller generates it with `FileKey::generate()`).
    pub fn new(space: Arc<SpaceChunking>, fk: FileKey) -> Self {
        ObjectWriter {
            space,
            fk,
            cut: CutState::new(),
            buf: Vec::new(),
            pending: Vec::new(),
            subs: Vec::new(),
            edges: EdgeList::default(),
            size: 0,
            failed: None,
        }
    }

    /// Bytes written so far.
    pub fn size(&self) -> u64 {
        self.size
    }

    /// Consumes a prefix of `input`, stopping after at most one chunk boundary, so the
    /// caller controls memory. Call again with the rest. Sealed containers are returned as
    /// soon as they exist; upload them in any order before registering edges.
    pub fn write(&mut self, input: &[u8]) -> Result<WriteProgress, ChunkError> {
        if let Some(e) = &self.failed {
            return Err(e.clone());
        }
        let r = self.write_inner(input);
        if let Err(e) = &r {
            self.failed = Some(e.clone());
        }
        r
    }

    fn write_inner(&mut self, input: &[u8]) -> Result<WriteProgress, ChunkError> {
        let cut = self.cut.next_cut(&self.space, input);
        let consumed = cut.unwrap_or(input.len());
        self.size = self
            .size
            .checked_add(consumed as u64)
            .ok_or(ChunkError::TooLarge)?;
        self.buf.extend_from_slice(&input[..consumed]);
        let mut sealed = Vec::new();
        if cut.is_some() {
            let (r, sc) = seal_data_chunk(&self.space, &self.buf)?;
            self.buf.clear();
            sealed.push(sc);
            if let Some(sub) = self.add_ref(r)? {
                sealed.push(sub);
            }
        }
        Ok(WriteProgress { consumed, sealed })
    }

    /// C-16.1: when pending refs reach 40,001, refs `[0, 40000)` become the next
    /// sub-manifest.
    fn add_ref(&mut self, r: ChunkRef) -> Result<Option<SealedChunk>, ChunkError> {
        self.pending.push(r);
        if self.pending.len() > MAX_REFS {
            let rest = self.pending.split_off(MAX_REFS);
            let full = core::mem::replace(&mut self.pending, rest);
            return self.seal_sub(full).map(Some);
        }
        Ok(None)
    }

    /// Seals a sub-manifest and appends its ID, then its refs' IDs, to the edge list
    /// (C-14.1), failing with `TooLarge` past `MAX_EDGES` (C-13.2) or past 40,000 subs.
    fn seal_sub(&mut self, refs: Vec<ChunkRef>) -> Result<SealedChunk, ChunkError> {
        if self.subs.len() >= MAX_REFS {
            return Err(ChunkError::TooLarge);
        }
        let sm = SubManifest { refs };
        let (sr, sc) = sm.seal(&self.fk)?;
        self.edges.push(sr.id)?;
        for r in &sm.refs {
            self.edges.push(r.id)?;
        }
        self.subs.push(sr);
        Ok(sc)
    }

    /// Ends the object: seals the last data chunk and sub-manifest, chooses the content
    /// kind (C-11.3: inline up to 4,095 bytes, else chunks up to 40,000 refs, else subs),
    /// seals the root (C-12.1) and computes the edge list and `edges_hash` (C-14).
    /// `media_type` must be 1..=255 bytes when present (C-11.5 step 6).
    pub fn finish(mut self, media_type: Option<String>) -> Result<FinishedObject, ChunkError> {
        if let Some(e) = self.failed.take() {
            return Err(e);
        }
        if let Some(t) = &media_type
            && (t.is_empty() || t.len() > crate::consts::MAX_MEDIA_TYPE)
        {
            return Err(ManifestError::Limits.into());
        }
        let mut sealed = Vec::new();
        let content = if self.size <= INLINE_MAX {
            // No chunk can be cut before MIN_CHUNK bytes, so everything is in `buf`.
            debug_assert!(self.pending.is_empty() && self.subs.is_empty());
            Content::Inline(core::mem::take(&mut self.buf))
        } else {
            if !self.buf.is_empty() {
                let (r, sc) = seal_data_chunk(&self.space, &self.buf)?;
                self.buf.clear();
                sealed.push(sc);
                if let Some(sub) = self.add_ref(r)? {
                    sealed.push(sub);
                }
            }
            if self.subs.is_empty() {
                let refs = core::mem::take(&mut self.pending);
                for r in &refs {
                    self.edges.push(r.id)?;
                }
                Content::Chunks(refs)
            } else {
                let rest = core::mem::take(&mut self.pending);
                if !rest.is_empty() {
                    sealed.push(self.seal_sub(rest)?);
                }
                Content::Subs(core::mem::take(&mut self.subs))
            }
        };
        let manifest = Manifest {
            size: self.size,
            media_type,
            content,
        };
        let root = manifest.seal_root(&self.fk)?;
        let manifest_id = ManifestId(root.id.0);
        sealed.push(root);
        let edges = core::mem::take(&mut self.edges).into_vec();
        let edges_hash = edges_hash(&edges);
        Ok(FinishedObject {
            sealed,
            manifest_id,
            manifest,
            edges,
            edges_hash,
            size: self.size,
        })
    }

    /// Test hook: appends a synthetic ref as if a chunk of `r.len` bytes had been written.
    #[cfg(test)]
    pub(crate) fn push_synthetic(
        &mut self,
        r: ChunkRef,
    ) -> Result<Option<SealedChunk>, ChunkError> {
        debug_assert!(self.buf.is_empty());
        self.size += u64::from(r.len);
        let res = self.add_ref(r);
        if let Err(e) = &res {
            self.failed = Some(e.clone());
        }
        res
    }

    #[cfg(test)]
    pub(crate) fn set_edge_cap(&mut self, cap: usize) {
        self.edges.cap = cap;
    }
}

/// Writes all of `data` with an [`ObjectWriter`] (tests and vectors).
#[cfg(test)]
pub(crate) fn write_all(
    space: &Arc<SpaceChunking>,
    fk: FileKey,
    data: &[u8],
    media_type: Option<String>,
) -> Result<(Vec<SealedChunk>, FinishedObject), ChunkError> {
    let mut w = ObjectWriter::new(Arc::clone(space), fk);
    let mut out = Vec::new();
    let mut rest = data;
    while !rest.is_empty() {
        let p = w.write(rest)?;
        out.extend(p.sealed);
        rest = &rest[p.consumed..];
    }
    let f = w.finish(media_type)?;
    Ok((out, f))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::chunker::chunk_lengths;
    use crate::chunker::tests::keys;
    use crate::consts::{MAX_CHUNK, MIN_CHUNK};
    use crate::data::open_data_chunk;
    use crate::edges::edge_list;
    use crate::keys::tests::tv;
    use crate::manifest::tests::{fk, synth_ref};
    use crate::manifest::validate;
    use std::collections::HashMap;

    /// Reads an object back from its containers (the C-12.5 reader procedure).
    fn read_back(f: &FinishedObject, store: &HashMap<ChunkId, Vec<u8>>) -> Vec<u8> {
        let m =
            Manifest::open_root(&fk(), &f.manifest_id, &store[&ChunkId(f.manifest_id.0)]).unwrap();
        assert_eq!(m, f.manifest);
        let mut subs = Vec::new();
        let refs: Vec<ChunkRef> = match &m.content {
            Content::Inline(d) => return d.clone(),
            Content::Chunks(r) => r.clone(),
            Content::Subs(srs) => {
                for sr in srs {
                    subs.push(SubManifest::open(sr, &store[&sr.id]).unwrap());
                }
                subs.iter().flat_map(|s| s.refs.clone()).collect()
            }
        };
        validate(&m, &subs).unwrap();
        assert_eq!(edge_list(&m, &subs).unwrap(), f.edges);
        let mut out = Vec::new();
        for r in &refs {
            out.extend(open_data_chunk(r, &store[&r.id]).unwrap());
        }
        out
    }

    fn store_of(a: &[SealedChunk], b: &[SealedChunk]) -> HashMap<ChunkId, Vec<u8>> {
        a.iter()
            .chain(b)
            .map(|s| (s.id, s.container.clone()))
            .collect()
    }

    /// chunker.md C-11.3 / C-6.5: up to 4,095 bytes is inline (no data chunks, empty edge
    /// list); 4,096 is one chunk.
    #[test]
    fn inline_threshold_c11_3() {
        let s = keys();
        for n in [0usize, 1, 4095] {
            let data = tv("inline", n);
            let (out, f) = write_all(&s, fk(), &data, None).unwrap();
            assert!(out.is_empty());
            assert_eq!(f.sealed.len(), 1);
            assert_eq!(f.manifest.content, Content::Inline(data.clone()));
            assert!(f.edges.is_empty());
            assert_eq!(f.edges_hash, edges_hash(&[]));
            assert_eq!(f.size, n as u64);
            assert_eq!(read_back(&f, &store_of(&out, &f.sealed)), data);
        }
        let data = tv("inline", 4096);
        let (out, f) = write_all(&s, fk(), &data, Some("text/plain".into())).unwrap();
        assert!(out.is_empty());
        assert_eq!(f.sealed.len(), 2);
        let Content::Chunks(refs) = &f.manifest.content else {
            panic!("chunks")
        };
        assert_eq!(refs.len(), 1);
        assert_eq!(refs[0].len, 4096);
        assert_eq!(f.edges, vec![refs[0].id]);
        assert_eq!(read_back(&f, &store_of(&out, &f.sealed)), data);
    }

    /// chunker.md C-15.1 / C-16.1: streaming write equals C-6 chunking; `write` stops after
    /// at most one boundary; output reads back.
    #[test]
    fn streaming_write_c16_1() {
        let s = keys();
        let data = tv("writer", 9 << 20);
        let want = chunk_lengths(&s, &data);
        let mut w = ObjectWriter::new(Arc::clone(&s), fk());
        let mut out = Vec::new();
        let mut rest = &data[..];
        let mut step = 1usize;
        while !rest.is_empty() {
            let piece = &rest[..rest.len().min(step)];
            let p = w.write(piece).unwrap();
            assert!(p.sealed.len() <= 1);
            if p.consumed < piece.len() {
                assert_eq!(p.sealed.len(), 1);
            }
            out.extend(p.sealed);
            rest = &rest[p.consumed..];
            step = step * 3 + 1;
            if step > 3 << 20 {
                step = 7;
            }
        }
        assert_eq!(w.size(), data.len() as u64);
        let f = w.finish(Some("audio/flac".into())).unwrap();
        let Content::Chunks(refs) = &f.manifest.content else {
            panic!("chunks")
        };
        assert_eq!(refs.iter().map(|r| r.len).collect::<Vec<_>>(), want);
        assert_eq!(read_back(&f, &store_of(&out, &f.sealed)), data);
        assert_eq!(f.edges_hash, edges_hash(&f.edges));
        assert_eq!(f.sealed.last().unwrap().id.0, f.manifest_id.0);
        // Deterministic chunk IDs (spec 5.2): a second writer under another FK gives the
        // same data chunks but another manifest.
        let (out2, f2) = write_all(&s, FileKey::from_bytes([3; 32]), &data, None).unwrap();
        assert_eq!(out2.len() + f2.sealed.len(), out.len() + f.sealed.len());
        assert_eq!(f2.edges, f.edges);
        assert_ne!(f2.manifest_id, f.manifest_id);
    }

    /// chunker.md C-14.1: repeated content dedups in the edge list.
    #[test]
    fn repeated_content_dedups_c14_1() {
        let s = keys();
        let b = (0u8..=255).find(|&b| !s.cut_decision(&[b; 64])).unwrap();
        let data = vec![b; 3 * MAX_CHUNK as usize + 10];
        let (out, f) = write_all(&s, fk(), &data, None).unwrap();
        let Content::Chunks(refs) = &f.manifest.content else {
            panic!("chunks")
        };
        assert_eq!(refs.len(), 4);
        assert_eq!(refs[0].id, refs[1].id);
        assert_eq!(f.edges, vec![refs[0].id, refs[3].id]);
        assert_eq!(read_back(&f, &store_of(&out, &f.sealed)), data);
    }

    /// chunker.md C-11.3 / C-16.1: 40,001 refs split into subs of 40,000 + 1 with edges sub
    /// ID first; more subs as needed; every non-last sub is full.
    #[test]
    fn sub_manifest_split_c16_1() {
        for (n, nsubs) in [(40_000u32, 0usize), (40_001, 2), (80_001, 3)] {
            let mut w = ObjectWriter::new(keys(), fk());
            let mut out = Vec::new();
            for i in 0..n {
                let len = if i + 1 == n { 12_345 } else { 1_048_576 };
                if let Some(sc) = w.push_synthetic(synth_ref(i, len)).unwrap() {
                    out.push(sc);
                }
            }
            let f = w.finish(None).unwrap();
            let store = store_of(&out, &f.sealed);
            let m = Manifest::open_root(&fk(), &f.manifest_id, &store[&ChunkId(f.manifest_id.0)])
                .unwrap();
            match &m.content {
                Content::Chunks(r) => {
                    assert_eq!(nsubs, 0);
                    assert_eq!(r.len(), n as usize);
                    assert_eq!(f.edges.len(), n as usize);
                }
                Content::Subs(srs) => {
                    assert_eq!(srs.len(), nsubs);
                    let subs: Vec<SubManifest> = srs
                        .iter()
                        .map(|sr| SubManifest::open(sr, &store[&sr.id]).unwrap())
                        .collect();
                    validate(&m, &subs).unwrap();
                    assert_eq!(edge_list(&m, &subs).unwrap(), f.edges);
                    assert_eq!(f.edges.len(), n as usize + nsubs);
                    assert_eq!(f.edges[0], srs[0].id);
                    assert_eq!(f.edges[MAX_REFS + 1], srs[1].id);
                }
                Content::Inline(_) => panic!("inline"),
            }
            assert_eq!(m.size, u64::from(n - 1) * 1_048_576 + 12_345);
        }
    }

    /// chunker.md C-13.2: the writer fails with TooLarge when the edge list would exceed
    /// MAX_EDGES, before sealing the root, and stays failed.
    #[test]
    fn too_many_edges_c13_2() {
        let mut w = ObjectWriter::new(keys(), fk());
        w.set_edge_cap(100);
        let mut err = None;
        for i in 0..=MAX_REFS as u32 {
            if let Err(e) = w.push_synthetic(synth_ref(i, 1)) {
                err = Some(e);
                break;
            }
        }
        assert_eq!(err, Some(ChunkError::TooLarge));
        assert_eq!(w.write(&[1]).unwrap_err(), ChunkError::TooLarge);
        assert_eq!(w.finish(None).unwrap_err(), ChunkError::TooLarge);
    }

    /// chunker.md C-11.5 step 6: the writer refuses an invalid media type.
    #[test]
    fn media_type_limits() {
        let s = keys();
        for bad in ["".to_string(), "x".repeat(256)] {
            assert_eq!(
                write_all(&s, fk(), b"abc", Some(bad)).unwrap_err(),
                ChunkError::Manifest(ManifestError::Limits)
            );
        }
        assert!(write_all(&s, fk(), b"abc", Some("x".repeat(255))).is_ok());
    }

    /// chunker.md C-6.5: an object just over the inline limit and up to MIN_CHUNK is one
    /// chunk; MIN_CHUNK + 1 can be two.
    #[test]
    fn small_objects_one_chunk_c6_5() {
        let s = keys();
        let data = tv("small", MIN_CHUNK as usize);
        let (out, f) = write_all(&s, fk(), &data, None).unwrap();
        assert!(out.is_empty());
        let Content::Chunks(refs) = &f.manifest.content else {
            panic!("chunks")
        };
        assert_eq!(refs.len(), 1);
    }

    /// Empty writes are harmless.
    #[test]
    fn empty_write() {
        let mut w = ObjectWriter::new(keys(), fk());
        let p = w.write(&[]).unwrap();
        assert_eq!(p.consumed, 0);
        assert!(p.sealed.is_empty());
        let f = w.finish(None).unwrap();
        assert_eq!(
            f.manifest.encode(),
            [0x84, 0x01, 0x00, 0xf6, 0x82, 0x00, 0x40]
        );
    }
}
