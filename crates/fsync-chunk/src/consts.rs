//! Constants (chunker.md C-2.1).

/// Bytes per hashed window (C-4.1).
pub const WINDOW: usize = 64;
/// Smallest candidate cut length, 256 KiB (C-6.2).
pub const MIN_CHUNK: u64 = 262_144;
/// Forced cut length, 4 MiB (C-6.3).
pub const MAX_CHUNK: u64 = 4_194_304;
/// Low bits of the AES output that must be zero for a cut (C-5).
pub const CUT_BITS: u32 = 20;
/// `(1 << CUT_BITS) - 1` (C-5).
pub const CUT_MASK: u32 = 0x000F_FFFF;
/// STREAM plaintext segment (C-8.2).
pub const SEGMENT: u64 = 65_536;
/// Poly1305 tag per segment (C-8.4).
pub const TAG: u64 = 16;
/// Container header length: version, suite (C-8.3).
pub const HEADER: u64 = 2;
/// Container format byte (C-8.3).
pub const CONTAINER_VERSION: u8 = 1;
/// Suite byte for `p384-mlkem768-mldsa65` (C-8.3).
pub const SUITE_1: u8 = 1;
/// Bytes of STREAM nonce prefix (C-8.4).
pub const NONCE_PREFIX: usize = 19;
/// `u32_le(len)` at the start of a frame (C-8.1).
pub const FRAME_LEN_PREFIX: u64 = 4;
/// `container_len(MAX_CHUNK)`; equals the API `max_chunk_bytes` (C-8.5).
pub const MAX_CHUNK_CIPHERTEXT: u64 = 4_326_434;
/// Largest inline object, "under 4 KiB" (C-11.3).
pub const INLINE_MAX: u64 = 4_095;
/// Largest manifest container, API `max_manifest_bytes` (C-13.1).
pub const MAX_MANIFEST_BYTES: u64 = 4_194_304;
/// Largest manifest body whose container fits in [`MAX_MANIFEST_BYTES`] (C-13.1).
pub const MAX_MANIFEST_BODY: u64 = 4_128_764;
/// Most refs in one manifest or sub-manifest (C-13.2).
pub const MAX_REFS: usize = 40_000;
/// Longest edge list of one object (C-13.2, C-14.1; server.md S-9.4.2 step 5).
pub const MAX_EDGES: usize = 16_777_216;
/// Bytes of UTF-8 in `media_type` (C-11.5 step 6).
pub const MAX_MEDIA_TYPE: usize = 255;

/// The 2-byte container header, also the STREAM associated data (C-8.3, C-8.4).
pub const HEADER_BYTES: [u8; 2] = [CONTAINER_VERSION, SUITE_1];

#[cfg(test)]
mod tests {
    use super::*;
    use fsync_proto::storage;

    /// chunker.md C-10.5: the shared range arithmetic uses the same constants.
    #[test]
    fn proto_storage_constants_agree() {
        assert_eq!(SEGMENT + TAG, storage::SEG);
        assert_eq!(HEADER, storage::HEADER);
        assert_eq!(SEGMENT as usize, fsync_crypto::stream::SEGMENT_LEN);
        assert_eq!(TAG as usize, fsync_crypto::stream::TAG_LEN);
    }

    /// chunker.md C-2.1 / C-8.3: header bytes match crypto's chunk header.
    #[test]
    fn header_matches_crypto() {
        assert_eq!(HEADER_BYTES, fsync_crypto::chunk::header());
        assert_eq!(CUT_MASK, (1u32 << CUT_BITS) - 1);
        assert!(MIN_CHUNK >= WINDOW as u64);
    }

    /// chunker.md C-2.2: the context strings exist in `fsync_crypto::ctx` with the
    /// exact values (spec 4.5).
    #[test]
    fn context_strings() {
        use fsync_crypto::ctx;
        assert_eq!(ctx::CHUNKER_HASH_A, "fsync chunker hash a v1");
        assert_eq!(ctx::CHUNKER_HASH_B, "fsync chunker hash b v1");
        assert_eq!(ctx::CHUNKER_AES, "fsync chunker aes v1");
        assert_eq!(ctx::CHUNK_MAC, "fsync chunk v1");
        assert_eq!(ctx::CHUNK_KEY, "fsync chunk key v1");
        assert_eq!(ctx::CHUNK_ID, "fsync chunk id v1");
        assert_eq!(ctx::MANIFEST_KEY, "fsync manifest key v1");
        assert_eq!(ctx::MANIFEST_SUB_MAC, "fsync manifest sub v1");
        assert_eq!(ctx::MANIFEST_SUB_KEY, "fsync manifest sub key v1");
        assert_eq!(ctx::EDGES, "fsync edges v1");
    }
}
