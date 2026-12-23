//! Worker entry point. Use the same ID, length and tag checks as an
//! ordinary read. The worker knows neither the space nor the file key.
use fsync_chunk::{ChunkRef, open_data_chunk};
use fsync_crypto::secret::ChunkKey;
use fsync_proto::ids::ChunkId;
use wasm_bindgen::prelude::*;

#[wasm_bindgen]
pub fn verify_download(
    id: &[u8],
    key: &mut [u8],
    nonce: &[u8],
    len: u32,
    sealed: &[u8],
) -> Option<Vec<u8>> {
    let secret = key.as_ref().try_into().map(ChunkKey::from_bytes);
    key.fill(0);
    let reference = ChunkRef {
        id: ChunkId(id.try_into().ok()?),
        key: secret.ok()?,
        nonce: nonce.try_into().ok()?,
        len,
    };
    open_data_chunk(&reference, sealed).ok()
}
