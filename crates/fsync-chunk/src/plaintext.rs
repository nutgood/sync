//! Server-readable objects for spaces whose signed genesis selects plaintext.
//!
//! Each reference is authenticated by its parent, starting with the manifest ID
//! in a signed log operation. Verify the complete container before returning
//! even a partial read. Data chunks are bounded at 4 MiB. No key or secret is
//! encoded. The 16 bytes reserved for a first segment tag hold the space ID.

use fsync_crypto::secret::ChunkKey;
use fsync_proto::ids::SpaceId;

use crate::consts::{MAX_CHUNK, MAX_MANIFEST_BODY, MAX_MANIFEST_BYTES};
use crate::container::container_len;
use crate::{
    ChunkError, ChunkId, ChunkRef, Content, Manifest, ManifestError, ManifestId, SealedChunk,
    SubManifest, SubRef, chunk_id,
};

/// Authenticated namespace of a server-readable object.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Plaintext(pub SpaceId);

/// The type participates in the ID and prevents using a data chunk as metadata.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    /// File bytes.
    Data = 1,
    /// Root manifest with the same CBOR content alternatives as encrypted files.
    Manifest = 2,
    /// A continuation of a very large file's manifest.
    SubManifest = 3,
    /// Index page.
    Page = 4,
    /// A document snapshot.
    Snapshot = 5,
    /// The root of a signed tree checkpoint.
    Checkpoint = 6,
}

const PREFIX: usize = 2 + 4 + 16;

fn unused_key() -> ChunkKey {
    ChunkKey::from_bytes([0; 32])
}

fn reserved(key: &ChunkKey, nonce: &[u8; 19]) -> bool {
    key.ct_eq(&unused_key()) && *nonce == [0; 19]
}

impl Plaintext {
    /// Select the physical profile from the authenticated space, never from
    /// a header or a candidate object's contents.
    pub fn scope(mode: fsync_proto::Confidentiality, space: SpaceId) -> Option<Self> {
        match mode {
            fsync_proto::Confidentiality::E2ee => None,
            fsync_proto::Confidentiality::Plaintext => Some(Self(space)),
        }
    }

    /// A folder promotion reuses the exact signed manifest from its parent.
    /// Recover the original packing scope from that *authenticated* ID. The
    /// scope is never used to select the access policy or authorize storage.
    pub fn for_manifest(id: ManifestId, bytes: &[u8]) -> Result<Self, ManifestError> {
        if bytes.len() < PREFIX
            || bytes.len() as u64 > MAX_MANIFEST_BYTES
            || bytes[..2] != [2, Kind::Manifest as u8]
            || chunk_id(bytes).0 != id.0
        {
            return Err(ManifestError::IdMismatch);
        }
        Ok(Self(SpaceId(bytes[6..PREFIX].try_into().unwrap())))
    }

    /// Build an immutable, clear container. Preserve the existing upper bounds
    /// and accounting, including the padding policy, for both formats.
    pub fn pack(self, kind: Kind, bytes: &[u8]) -> Result<SealedChunk, ChunkError> {
        if bytes.is_empty() {
            return Err(ChunkError::Empty);
        }
        if bytes.len() as u64 > MAX_CHUNK {
            return Err(ChunkError::TooLarge);
        }
        let size = container_len(bytes.len() as u64) as usize;
        let mut container = Vec::with_capacity(size);
        container.extend_from_slice(&[2, kind as u8]);
        container.extend_from_slice(&(bytes.len() as u32).to_le_bytes());
        container.extend_from_slice(&self.0.0);
        container.extend_from_slice(bytes);
        container.resize(size, 0);
        Ok(SealedChunk {
            id: chunk_id(&container),
            container,
        })
    }

    /// Resolve an authenticated reference. The caller selects the expected
    /// space and type independently of any bytes returned by storage.
    pub fn unpack(self, kind: Kind, id: ChunkId, container: &[u8]) -> Result<&[u8], ChunkError> {
        if container.len() < PREFIX
            || container[..2] != [2, kind as u8]
            || container[6..PREFIX] != self.0.0
        {
            return Err(ChunkError::BadHeader);
        }
        let len = u32::from_le_bytes(container[2..6].try_into().unwrap()) as usize;
        if len == 0 || len as u64 > MAX_CHUNK || container_len(len as u64) != container.len() as u64
        {
            return Err(ChunkError::LengthMismatch);
        }
        if chunk_id(container) != id {
            return Err(ChunkError::IdMismatch);
        }
        if container[PREFIX + len..].iter().any(|b| *b != 0) {
            return Err(ChunkError::NonZeroPadding);
        }
        Ok(&container[PREFIX..PREFIX + len])
    }

    pub(crate) fn data(self, bytes: &[u8]) -> Result<(ChunkRef, SealedChunk), ChunkError> {
        let packed = self.pack(Kind::Data, bytes)?;
        let r = ChunkRef {
            id: packed.id,
            key: unused_key(),
            nonce: [0; 19],
            len: bytes.len() as u32,
        };
        Ok((r, packed))
    }

    /// Read one file chunk through its manifest reference.
    pub fn read_data<'a>(self, r: &ChunkRef, bytes: &'a [u8]) -> Result<&'a [u8], ChunkError> {
        if !reserved(&r.key, &r.nonce) {
            return Err(ChunkError::BadHeader);
        }
        let data = self.unpack(Kind::Data, r.id, bytes)?;
        if data.len() != r.len as usize {
            return Err(ChunkError::LengthMismatch);
        }
        Ok(data)
    }

    fn metadata(self, kind: Kind, body: Vec<u8>) -> Result<SealedChunk, ManifestError> {
        if body.len() as u64 > MAX_MANIFEST_BODY {
            return Err(ManifestError::TooLarge);
        }
        Ok(self.pack(kind, &body)?)
    }

    pub(crate) fn manifest(self, m: &Manifest) -> Result<SealedChunk, ManifestError> {
        crate::manifest::check_root(m)?;
        self.metadata(Kind::Manifest, m.encode())
    }

    pub(crate) fn sub(self, m: &SubManifest) -> Result<(SubRef, SealedChunk), ManifestError> {
        crate::manifest::check_refs(&m.refs)?;
        let body = m.encode();
        let len = body.len() as u32;
        let packed = self.metadata(Kind::SubManifest, body)?;
        let r = SubRef {
            id: packed.id,
            key: unused_key(),
            nonce: [0; 19],
            len,
            size: m.refs.iter().map(|r| u64::from(r.len)).sum(),
        };
        Ok((r, packed))
    }

    /// Decode a manifest without any client keys. As for encrypted files,
    /// callers verify the edge list against the signed operation before use.
    pub fn read_manifest(self, id: ManifestId, bytes: &[u8]) -> Result<Manifest, ManifestError> {
        if bytes.len() as u64 > MAX_MANIFEST_BYTES {
            return Err(ManifestError::TooLarge);
        }
        let m = Manifest::decode(self.unpack(Kind::Manifest, ChunkId(id.0), bytes)?)?;
        match &m.content {
            Content::Inline(_) => {}
            Content::Chunks(refs) if refs.iter().all(|r| reserved(&r.key, &r.nonce)) => {}
            Content::Subs(refs) if refs.iter().all(|r| reserved(&r.key, &r.nonce)) => {}
            _ => return Err(ManifestError::Format),
        }
        Ok(m)
    }

    /// Decode and check a continuation, including the aggregate size.
    pub fn read_sub(self, r: &SubRef, bytes: &[u8]) -> Result<SubManifest, ManifestError> {
        if bytes.len() as u64 > MAX_MANIFEST_BYTES || !reserved(&r.key, &r.nonce) {
            return Err(ManifestError::Format);
        }
        let body = self.unpack(Kind::SubManifest, r.id, bytes)?;
        if body.len() != r.len as usize {
            return Err(ManifestError::SizeMismatch);
        }
        let m = SubManifest::decode(body)?;
        if m.refs.iter().any(|r| !reserved(&r.key, &r.nonce)) {
            return Err(ManifestError::Format);
        }
        if m.refs.iter().map(|r| u64::from(r.len)).sum::<u64>() != r.size {
            return Err(ManifestError::SizeMismatch);
        }
        Ok(m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ObjectWriter, chunker::tests::keys, manifest::tests::fk};
    use std::collections::HashMap;

    #[test]
    fn manifests_open_without_a_key_and_have_the_same_size_limits() {
        let scope = Plaintext(SpaceId([7; 16]));
        for size in [0, 4095, 4096, 65536, 4_194_304, 4_194_305] {
            let source = vec![0x41; size];
            let mut w = ObjectWriter::plaintext(keys(), scope);
            let mut out = Vec::new();
            let mut rest = &source[..];
            while !rest.is_empty() {
                let result = w.write(rest).unwrap();
                out.extend(result.sealed);
                rest = &rest[result.consumed..];
            }
            let end = w.finish(None).unwrap();
            out.extend(end.sealed);
            let root = out.pop().unwrap().container;
            assert!(Manifest::open_root(&fk(), &end.manifest_id, &root).is_err());
            let root = scope.read_manifest(end.manifest_id, &root).unwrap();
            assert_eq!(crate::edge_list(&root, &[]).unwrap(), end.edges);
            let store: HashMap<_, _> = out.iter().map(|v| (v.id, &v.container)).collect();
            let bytes = match root.content {
                Content::Inline(b) => b,
                Content::Chunks(refs) => {
                    let sub = SubManifest { refs };
                    let (sr, packed) = scope.sub(&sub).unwrap();
                    assert_eq!(scope.read_sub(&sr, &packed.container).unwrap(), sub);
                    sub.refs
                        .iter()
                        .flat_map(|r| {
                            let b = store[&r.id];
                            assert!(crate::open_data_chunk(r, b).is_err());
                            scope.read_data(r, b).unwrap()
                        })
                        .copied()
                        .collect()
                }
                Content::Subs(_) => unreachable!(),
            };
            assert_eq!(bytes.len(), size);
            assert!(bytes == source);
        }
    }

    #[test]
    fn verify_type_space_length_contents_and_padding_before_use() {
        let scope = Plaintext(SpaceId([17; 16]));
        let bytes = vec![1; 10000];
        let (r, packed) = scope.data(&bytes).unwrap();
        let mut b = packed.container;
        assert_eq!(scope.read_data(&r, &b).unwrap(), bytes);
        assert!(Plaintext(SpaceId([18; 16])).read_data(&r, &b).is_err());
        assert!(scope.unpack(Kind::Page, r.id, &b).is_err());
        assert!(scope.read_data(&r, &b[..PREFIX - 1]).is_err());
        for i in [0, 1, 2, 6, PREFIX, b.len() - 1] {
            b[i] ^= 1;
            assert!(scope.read_data(&r, &b).is_err());
            b[i] ^= 1;
        }
        *b.last_mut().unwrap() = 3;
        assert_eq!(
            scope.unpack(Kind::Data, chunk_id(&b), &b),
            Err(ChunkError::NonZeroPadding)
        );
    }
}
