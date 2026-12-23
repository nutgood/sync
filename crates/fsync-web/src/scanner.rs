//! Compute candidate positions inside an independent file slice. Reuse the
//! already compiled browser module and the portable chunker's exact scanner.

use wasm_bindgen::prelude::*;

#[wasm_bindgen]
pub struct FileScanner(fsync_chunk::BoundaryScanner);

#[wasm_bindgen]
impl FileScanner {
    #[wasm_bindgen(constructor)]
    pub fn new(keys: &mut [u8]) -> Result<Self, JsError> {
        let scanner = keys
            .as_ref()
            .try_into()
            .map(fsync_chunk::BoundaryScanner::from_material);
        keys.fill(0);
        scanner
            .map(Self)
            .map_err(|_| JsError::new("Invalid scanner material"))
    }

    pub fn scan(&self, block: &[u8], first: bool) -> Option<Vec<u32>> {
        self.0.candidates(block, first)
    }
}

#[wasm_bindgen]
pub fn seal_upload(key: &mut [u8], nonce: &[u8], data: &[u8]) -> Option<Vec<u8>> {
    let key_bytes = key
        .as_ref()
        .try_into()
        .map(fsync_crypto::secret::ChunkKey::from_bytes);
    key.fill(0);
    fsync_chunk::container::seal(&key_bytes.ok()?.as_aead_key(), nonce.try_into().ok()?, data).ok()
}
