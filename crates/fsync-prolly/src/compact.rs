//! Optional Drive storage envelope. This runs after v1 key ordering, page
//! boundaries and hashing. Only the input to the chunk sealer changes.
//! Branches can refer to any mixture of old and compact children.

use miniz_oxide::{
    deflate::compress_to_vec,
    inflate::{
        TINFLStatus,
        core::{
            DecompressorOxide, decompress, inflate_flags::TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
        },
    },
};
use zeroize::Zeroizing;

use crate::{MAX_PAGE_PLAINTEXT, PageRef, PageSealer, ProllyError, container_len};

// PageBody always starts with a CBOR array, so the leading zero is unambiguous.
// Version 1 carries the LE u32 expanded length and exactly one raw DEFLATE stream.
const PREFIX: &[u8] = b"\x00FSP";
const VERSION: u8 = 1;
const HEADER: usize = PREFIX.len() + 1 + 4;
const LEVEL: u8 = 4;
const V1_BODY: &[u8] = b"\x83\x01";

/// An opt-in storage extension for deployments where every reader understands
/// compact pages. Leaves v1 pages as-is unless the padded encrypted result is
/// smaller. The default sealer for SpaceChunking continues to write v1.
#[derive(Clone)]
pub struct CompactPages<S>(pub S);

impl<S: PageSealer> PageSealer for CompactPages<S> {
    fn seal_page(&self, plaintext: &[u8]) -> Result<(PageRef, Vec<u8>), ProllyError> {
        if plaintext.len() > MAX_PAGE_PLAINTEXT {
            return Err(ProllyError::Seal("page exceeds logical size limit"));
        }
        if !plaintext.starts_with(V1_BODY) {
            return Err(ProllyError::Seal("expected a v1 page"));
        }
        let compressed = Zeroizing::new(compress_to_vec(plaintext, LEVEL));
        let len = HEADER + compressed.len();
        if container_len(len as u64) >= container_len(plaintext.len() as u64) {
            return self.0.seal_page(plaintext);
        }
        let mut payload = Zeroizing::new(Vec::with_capacity(len));
        payload.extend_from_slice(PREFIX);
        payload.push(VERSION);
        payload.extend_from_slice(&(plaintext.len() as u32).to_le_bytes());
        payload.extend_from_slice(&compressed);
        self.0.seal_page(&payload)
    }
}

/// Called only after successful chunk authentication. The untrusted length
/// cannot cause an allocation larger than a single legal logical page.
pub(crate) fn expand(
    id: fsync_proto::ids::ChunkId,
    plaintext: Vec<u8>,
) -> Result<Vec<u8>, ProllyError> {
    if !plaintext.starts_with(PREFIX) {
        return Ok(plaintext);
    }
    let payload = Zeroizing::new(plaintext);
    let bad = |reason| ProllyError::Integrity(id, reason);
    if payload.len() <= HEADER {
        return Err(bad("truncated compact page"));
    }
    let version = payload[PREFIX.len()];
    if version > VERSION {
        return Err(ProllyError::UnsupportedCompactVersion(version));
    }
    if version != VERSION {
        return Err(bad("invalid compact page version"));
    }
    let len = u32::from_le_bytes(payload[HEADER - 4..HEADER].try_into().unwrap()) as usize;
    if !(V1_BODY.len()..=MAX_PAGE_PLAINTEXT).contains(&len)
        || container_len(payload.len() as u64) >= container_len(len as u64)
    {
        return Err(bad("invalid compact page length"));
    }
    let stream = &payload[HEADER..];
    let mut out = Zeroizing::new(vec![0; len]);
    let (status, read, written) = decompress(
        &mut DecompressorOxide::new(),
        stream,
        &mut out,
        0,
        TINFL_FLAG_USING_NON_WRAPPING_OUTPUT_BUF,
    );
    if status != TINFLStatus::Done
        || read != stream.len()
        || written != len
        || !out.starts_with(V1_BODY)
    {
        return Err(bad("invalid compact page"));
    }
    Ok(core::mem::take(&mut *out))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tests::{Map, block, build_into, dk, keys, page_ids, reader, scan};
    use crate::{MemPageStore, Mutations, NoEdges, PARAMS_V1, Page, apply, page, seal};

    fn logical() -> Vec<u8> {
        page::encode(&Page::Leaf(vec![(b"photo".to_vec(), vec![0x61; 4096])]))
            .unwrap()
            .0
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn deterministic_storage_and_v1_fallback() {
        let bytes = logical();
        let sealer = CompactPages(dk(7));
        let (r, sealed) = sealer.seal_page(&bytes).unwrap();
        assert!(sealed.len() < sealer.0.seal_page(&bytes).unwrap().1.len());
        assert_eq!(
            (r.clone(), sealed.clone()),
            sealer.seal_page(&bytes).unwrap()
        );
        assert_eq!(r.open(&sealed).unwrap(), bytes);
        // The browser smoke test pins the same fixture across architectures.
        assert_eq!(
            hex::encode(r.id.0),
            "1966eeccfdc991825ec51f7b60ccf12007720df10b1babf914da11be2a9bf459"
        );
        let empty = page::encode(&Page::Leaf(vec![])).unwrap().0;
        assert_eq!(
            sealer.0.seal_page(&empty).unwrap(),
            sealer.seal_page(&empty).unwrap()
        );
        assert!(sealer.seal_page(&[0; 9]).is_err());
        let mut huge = bytes;
        huge.resize(MAX_PAGE_PLAINTEXT + 1, 42);
        assert!(sealer.seal_page(&huge).is_err());
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn invalid_envelopes_fail_even_under_authentic_seals() {
        let bytes = logical();
        let sealer = CompactPages(dk(8));
        let (r, sealed) = sealer.seal_page(&bytes).unwrap();
        let raw = fsync_chunk::open_data_chunk_unsized(&r.id, &r.ck, &r.nonce, &sealed).unwrap();
        assert!(raw.starts_with(PREFIX));
        let reject = |payload: &[u8]| {
            let (r, c) = sealer.0.seal_page(payload).unwrap();
            assert!(matches!(r.open(&c), Err(ProllyError::Integrity(..))));
        };
        for len in PREFIX.len()..raw.len() {
            reject(&raw[..len]);
        }
        let mut trailing = raw.clone();
        trailing.push(0);
        reject(&trailing);
        let mut unknown = raw.clone();
        unknown[PREFIX.len()] += 1;
        let (future, mut ciphertext) = sealer.0.seal_page(&unknown).unwrap();
        assert!(matches!(
            future.open(&ciphertext),
            Err(ProllyError::UnsupportedCompactVersion(2))
        ));
        ciphertext[10] ^= 1;
        assert!(matches!(
            future.open(&ciphertext),
            Err(ProllyError::Integrity(..))
        ));
        unknown[PREFIX.len()] = 0;
        reject(&unknown);
        for len in [
            0,
            1,
            bytes.len() - 1,
            bytes.len() + 1,
            MAX_PAGE_PLAINTEXT + 1,
            u32::MAX as usize,
        ] {
            let mut bad = raw.clone();
            bad[HEADER - 4..HEADER].copy_from_slice(&(len as u32).to_le_bytes());
            reject(&bad);
        }
        let mut nested = raw[..HEADER].to_vec();
        nested.extend_from_slice(&compress_to_vec(&vec![0; bytes.len()], LEVEL));
        reject(&nested);
        let mut damaged = sealed;
        damaged[10] ^= 1;
        assert!(r.open(&damaged).is_err());
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn mixed_storage_preserves_order_hash_cuts_and_old_page_refs() {
        let k = keys();
        let store = MemPageStore::new();
        let v1 = dk(7);
        let p = PARAMS_V1;
        let compact = CompactPages(&v1);
        let mut m: Map = (0..1200u32)
            .map(|i| (i.to_be_bytes().to_vec(), vec![(i % 199) as u8; 160]))
            .collect();
        let legacy = build_into(&store, &k, p, &v1, &m);
        let packed = build_into(&store, &k, p, &compact, &m);
        assert_eq!(
            (legacy.hash, legacy.level, legacy.count),
            (packed.hash, packed.level, packed.count)
        );
        assert_ne!(legacy.page, packed.page);
        let ra = reader(&store, &k, p, &legacy);
        let rb = reader(&store, &k, p, &packed);
        assert_eq!(scan(&ra).unwrap(), scan(&rb).unwrap());
        let old = page_ids(&ra);
        assert_eq!(old.len(), page_ids(&rb).len());
        let mut edits = Mutations::new();
        let key = 999u32.to_be_bytes().to_vec();
        edits.insert(key.clone(), Some(vec![23; 65536]));
        m.insert(key, vec![23; 65536]);
        let update = block(apply(&ra, &edits)).unwrap();
        let (new, pages) = seal(update, &compact, &NoEdges).unwrap();
        store.insert_sealed(&pages);
        let rm = reader(&store, &k, p, &new);
        assert_eq!(new.hash, build_into(&store, &k, p, &v1, &m).hash);
        assert_eq!(scan(&rm).unwrap(), m.into_iter().collect::<Vec<_>>());
        let ids = page_ids(&rm);
        assert!(ids.intersection(&old).count() > 0);
        assert_eq!(ids.difference(&old).count(), pages.len());
    }
}
