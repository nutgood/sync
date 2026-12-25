//! Context string registry (crypto.md C-3, spec 4.5).
//!
//! Every context string of the protocol is a `const` here and nowhere else (C-0.6). Each has the
//! form `fsync <purpose> v<N>`; the set is prefix-free (C-2.5). Mode letters follow C-3:
//! **H** hash prefix, **M** MAC prefix, **K** KDF context, **S** signature message prefix,
//! **A** AEAD associated-data prefix.

/// ML-KEM `d‖z` from key seed (C-5.2). Mode K (64 B); owner: crypto.
pub const KEM_KEYGEN_MLKEM: &str = "fsync kem keygen mlkem768 v1";
/// ECDH scalar from key seed (C-5.2). Mode K (XOF); owner: crypto.
pub const KEM_KEYGEN_P384: &str = "fsync kem keygen p384 v1";
/// ephemeral ECDH scalar from encaps randomness (C-6.2). Mode K (XOF); owner: crypto.
pub const KEM_ENCAPS_P384: &str = "fsync kem encaps p384 v1";
/// ML-DSA ξ from key seed (C-5.3). Mode K; owner: crypto.
pub const SIG_KEYGEN_MLDSA: &str = "fsync sig keygen mldsa65 v1";
/// ECDSA scalar from key seed (C-5.3). Mode K (XOF); owner: crypto.
pub const SIG_KEYGEN_P384: &str = "fsync sig keygen p384 v1";
/// `kem_fingerprint` of a KEM public key, used only inside KEM-wrap AD (C-4.3, C-12.2). Not an identifier. Mode H; owner: crypto.
pub const KEM_FINGERPRINT: &str = "fsync kem key id v1";
/// signing-key fingerprint, display and caching only (C-4.3). Mode H; owner: crypto.
pub const SIG_FINGERPRINT: &str = "fsync sig key id v1";
/// `account_id`. Mode H; owner: spec; encoding.md E-4.
pub const ACCOUNT_ID: &str = "fsync account id v1";
/// `device_id` (first 16 B). Mode H; owner: encoding.md E-4.
pub const DEVICE_ID: &str = "fsync device id v1";
/// account `key_id` (generation-0 public key). Mode H; owner: encoding.md E-4.
pub const ACCOUNT_KEY_ID: &str = "fsync account key id v1";
/// `space_id`. Mode H; owner: spec; encoding.md E-4.
pub const SPACE_ID: &str = "fsync space id v1";
/// `mount_key_id`. Mode H; owner: encoding.md E-4.
pub const MOUNT_KEY_ID: &str = "fsync mount key id v1";
/// `link_id` (link member ID). Mode H; owner: encoding.md E-4.
pub const LINK_ID: &str = "fsync link id v1";
/// KEM-wrap AEAD key + nonce (C-12.1). Mode K (56 B); owner: crypto.
pub const KEM_WRAP_KEY: &str = "fsync kem wrap key v1";
/// KEM-wrap AD (C-12.2). Mode A; owner: crypto.
pub const KEM_WRAP_AD: &str = "fsync kem wrap v1";
/// symmetric-wrap AD (C-12.3). Mode A; owner: crypto.
pub const SYM_WRAP_AD: &str = "fsync sym wrap v1";
/// `K_op` (C-13.1). Mode K; owner: crypto.
pub const OP_KEY: &str = "fsync op key v1";
/// `K_fk(node)` (C-13.1). Mode K; owner: crypto.
pub const FILE_KEY_WRAP: &str = "fsync file key wrap v1";
/// `K_live` (C-13.1). Mode K; owner: crypto.
pub const LIVE_KEY: &str = "fsync live key v1";
/// live AEAD key (C-16). Mode K; owner: crypto.
pub const LIVE_ENC_KEY: &str = "fsync live enc key v1";
/// per-device live MAC key (C-16). Mode K; owner: crypto.
pub const LIVE_MAC_KEY: &str = "fsync live mac key v1";
/// `K_view(name, version)` (C-13.1). Mode K; owner: crypto.
pub const VIEW_KEY: &str = "fsync view key v1";
/// `K_meta` (C-13.1). Mode K; owner: crypto.
pub const META_KEY: &str = "fsync meta key v1";
/// `K_hist` history-wrap key (C-13.1). Mode K; owner: crypto.
pub const HISTORY_KEY: &str = "fsync history key v1";
/// `K_ckpt_e` (C-13.1). Mode K; owner: crypto (key), prolly-tree.md PT-2.3 (use).
pub const CHECKPOINT_KEY: &str = "fsync checkpoint key v1";
/// `CheckpointRoot` AEAD AD. Mode A; owner: prolly-tree.md PT-8.2.
pub const CHECKPOINT_ROOT: &str = "fsync checkpoint root v1";
/// `node_tag` (C-13.2). Mode M (STK); owner: crypto.
pub const NODE_TAG: &str = "fsync node tag v1";
/// published-view `name_tag` (C-13.2). Mode M (STK); owner: crypto.
pub const VIEW_NAME_TAG: &str = "fsync view name tag v1";
/// `K_state`, key for Prolly page / state hashes (C-13.2). Mode K (STK); owner: crypto (key), prolly-tree.md PT-2.1 (use).
pub const TREE_STATE_KEY: &str = "fsync tree state key v1";
/// `K_bound`, key for Prolly page boundaries (C-13.2). Mode K (STK); owner: crypto (key), prolly-tree.md PT-2.1 (use).
pub const TREE_BOUNDARY_KEY: &str = "fsync tree boundary key v1";
/// `tree_locality` upload hint (C-13.2). Mode M (STK, empty message); owner: prolly-tree.md PT-4.4.
pub const TREE_LOCALITY: &str = "fsync tree locality v1";
/// page hash over `PageBody` (= state hash of the root page). Mode M (`K_state`); owner: prolly-tree.md PT-3.6.
pub const PROLLY_PAGE: &str = "fsync prolly page v1";
/// boundary PRF. Mode M (`K_bound`); owner: prolly-tree.md PT-3.3.
pub const PROLLY_BOUNDARY: &str = "fsync prolly boundary v1";
/// milestone-1 opaque document state hash chain. Mode H; owner: prolly-tree.md PT-5.7.
pub const OPAQUE_DOC_STATE: &str = "fsync opaque doc state v1";
/// chunk `h` (C-14.1). Mode M (DK); owner: spec.
pub const CHUNK_MAC: &str = "fsync chunk v1";
/// chunk key `CK` (C-14.1). Mode K (DK); owner: spec.
pub const CHUNK_KEY: &str = "fsync chunk key v1";
/// `chunk_id`, `manifest_id` (C-14.3). Mode H; owner: spec.
pub const CHUNK_ID: &str = "fsync chunk id v1";
/// first Toeplitz hash key `TK_a` (C-13.3). Mode K (XOF 72 B, DK); owner: crypto (derivation), chunker.md C-3.2 (bit layout).
pub const CHUNKER_HASH_A: &str = "fsync chunker hash a v1";
/// second Toeplitz hash key `TK_b` (C-13.3). Mode K (XOF 72 B, DK); owner: crypto (derivation), chunker.md C-3.2 (bit layout).
pub const CHUNKER_HASH_B: &str = "fsync chunker hash b v1";
/// AES-256 chunker key `K_aes` (C-13.3). Mode K (DK); owner: crypto.
pub const CHUNKER_AES: &str = "fsync chunker aes v1";
/// root-manifest key `RK` (C-14.4). Mode K (FK); owner: chunker.md C-12.1.
pub const MANIFEST_KEY: &str = "fsync manifest key v1";
/// sub-manifest synthetic IV `hs` (C-14.4). Mode M (FK); owner: chunker.md C-12.2.
pub const MANIFEST_SUB_MAC: &str = "fsync manifest sub v1";
/// sub-manifest key `SK` (C-14.4). Mode K (FK); owner: chunker.md C-12.2.
pub const MANIFEST_SUB_KEY: &str = "fsync manifest sub key v1";
/// `edges_hash`. Mode H; owner: spec; encoding.md E-8.3 / chunker.md C-14.
pub const EDGES: &str = "fsync edges v1";
/// op AEAD associated data (C-15). Mode A; owner: spec; encoding.md (layout).
pub const OP_AD: &str = "fsync op v1";
/// `version_id` (spec 8.1). Mode H; owner: encoding.md E-8.2.
pub const VERSION_ID: &str = "fsync version id v1";
/// `TOMBSTONE_MARKER`. Mode H (empty message); owner: encoding.md E-8.2.
pub const TOMBSTONE: &str = "fsync tombstone v1";
/// `MOVED_MARKER`. Mode H (empty message); owner: encoding.md E-8.2.
pub const MOVED: &str = "fsync moved v1";
/// batch signature. Mode S; owner: spec; encoding.md E-10.1.
pub const BATCH_SIG: &str = "fsync batch v1";
/// `batch_id`, the inner hash of the log head (S-6). Mode H; owner: encoding.md E-10.3.
pub const BATCH_ID: &str = "fsync batch id v1";
/// log head chain (C-21). Mode H; owner: spec; encoding.md E-10.4.
pub const LOG_HEAD: &str = "fsync log head v1";
/// batch op Merkle leaf. Mode H; owner: encoding.md E-10.2.
pub const MERKLE_LEAF: &str = "fsync merkle leaf v1";
/// batch op Merkle inner node. Mode H; owner: encoding.md E-10.2.
pub const MERKLE_NODE: &str = "fsync merkle node v1";
/// Merkle root of an empty list. Mode H (empty message); owner: encoding.md E-10.2.
pub const MERKLE_EMPTY: &str = "fsync merkle empty v1";
/// keyring entry signature. Mode S; owner: spec; encoding.md E-3.2.
pub const KEYRING_SIG: &str = "fsync keyring v1";
/// keyring `prev` / `keyring_hash`. Mode H; owner: encoding.md E-3.3.
pub const KEYRING_ENTRY: &str = "fsync keyring entry v1";
/// account-chain entry signature. Mode S; owner: encoding.md E-3.2.
pub const CHAIN_SIG: &str = "fsync chain v1";
/// chain `prev` / head hash, `ChainAppendResponse.hash`. Mode H; owner: encoding.md E-3.3.
pub const CHAIN_ENTRY: &str = "fsync chain entry v1";
/// Document state hash (spec 6.7). Mode H. Owned by the document engine.
pub const DOC_STATE: &str = "fsync doc state v1";
/// Deterministic peer for a document after a history break. Mode H. Owned by the client.
pub const DOCUMENT_HISTORY_BREAK: &str = "fsync document history break v1";
/// Application schema marker key. Mode H. Owned by the client.
pub const METADATA_SCHEMA_NAME: &str = "fsync metadata schema name v1";
/// Canonical metadata schema fingerprint. Mode H. Owned by the client.
pub const METADATA_SCHEMA_FIELDS: &str = "fsync metadata schema fields v1";
/// Per-epoch event index token. Mode M. Owned by the client.
pub const EVENT_INDEX: &str = "fsync event index v1";
/// Local stream pin lookup key. Mode H. Owned by the client.
pub const LOCAL_STREAM_SELECTION: &str = "fsync local stream selection v1";
/// `ViewDef.code_hash` (spec 9.1). Mode H; owner: client.
pub const VIEW_CODE: &str = "fsync view code v1";
/// session proof signature (C-17.1). Mode S; owner: spec; crypto (layout).
pub const SESSION_SIG: &str = "fsync session v1";
/// session key (C-17.2). Mode K; owner: crypto.
pub const SESSION_KEY: &str = "fsync session key v1";
/// HTTP request MAC (C-17.3). Mode M; owner: spec; crypto (layout).
pub const REQUEST_MAC: &str = "fsync request v1";
/// realtime `PROVE` MAC (C-17.4). Mode M; owner: spec; crypto (layout).
pub const CONNECT_MAC: &str = "fsync connect v1";
/// live AEAD AD (C-16). Mode A; owner: crypto; encoding.md E-12.1.
pub const LIVE_AD: &str = "fsync live ad v1";
/// live message MAC (C-16). Mode M; owner: crypto; encoding.md E-12.1.
pub const LIVE_MAC: &str = "fsync live v1";
/// FSMK1 checksum (C-18.1). Mode H; owner: crypto.
pub const MASTER_CHECKSUM: &str = "fsync master key checksum v1";
/// master signing key seed (C-18.3). Mode K; owner: crypto.
pub const MASTER_SIG_SEED: &str = "fsync master sig seed v1";
/// master KEM key seed (C-18.3). Mode K; owner: crypto.
pub const MASTER_KEM_SEED: &str = "fsync master kem seed v1";
/// share-link KEM key seed (C-19). Mode K; owner: crypto.
pub const LINK_KEM_SEED: &str = "fsync link kem seed v1";
/// share-link signing key seed (C-19). Mode K; owner: crypto.
pub const LINK_SIG_SEED: &str = "fsync link sig seed v1";
/// share-link bearer token (C-19). Mode K; owner: crypto.
pub const LINK_BEARER: &str = "fsync link bearer v1";
/// stored bearer hash (C-19). Mode H; owner: crypto; encoding.md E-6.2.
pub const LINK_BEARER_HASH: &str = "fsync link bearer hash v1";
/// `K_inv` (C-20). Mode K; owner: crypto.
pub const INVITE_MAC_KEY: &str = "fsync invite mac key v1";
/// `Acceptance.mac` (C-20). Mode M; owner: crypto; encoding.md E-11.2 (input bytes).
pub const INVITE_ACCEPT_MAC: &str = "fsync invite accept v1";
/// `Acceptance.sig`. Mode S; owner: encoding.md E-3.2 / E-11.2.
pub const ACCEPTANCE_SIG: &str = "fsync invite acceptance v1";
/// metering grant signature (spec 14.5). Mode S; owner: encoding.md E-14.6.
pub const MANIFEST_GRANT_SIG: &str = "fsync manifest grant v1";
/// Signature binding a shared reference operation.
pub const REF_SIGNATURE: &str = "fsync reference operation v1";
/// Digest of a canonical graph statement.
pub const REF_RECORD: &str = "fsync reference record v1";
/// Ordered graph authority prefix.
pub const REF_CONTROL: &str = "fsync reference policy head v1";
/// Commitment to a retained delivery or envelope.
pub const REF_DELIVERY: &str = "fsync reference delivery v1";
/// Scoped checkpoint commitment.
pub const REF_COVERAGE: &str = "fsync reference coverage v1";
/// Associated data for a shared object descriptor.
pub const REF_DESCRIPTOR: &str = "fsync reference descriptor v1";
/// Associated data for encrypted relationship attributes.
pub const REF_ATTRIBUTE: &str = "fsync reference attribute v1";
/// Dedicated audience wrapping key derivation.
pub const REF_AUDIENCE: &str = "fsync reference audience v1";
/// safety numbers (C-22). Mode H; owner: crypto.
pub const SAFETY_NUMBER: &str = "fsync safety number v1";
/// device pairing code. Mode H; owner: client.md C-6.5.
pub const PAIRING_CODE: &str = "fsync pairing code v1";
/// local store record hash. Mode H; owner: client.md C-19.3.
pub const LOCAL_RECORD: &str = "fsync local record v1";
/// Client-only request fingerprint for resumable person signup (C-17.3). Mode H.
pub const SIGNUP_REQUEST: &str = "fsync signup request v1";
/// benchmark `node_id`s (PT-0.4); not used by the protocol. Mode H; owner: prolly-tree.md PT-11.2 (bench only).
pub const BENCH_NODE: &str = "fsync bench node v1";

/// Every context string of C-3, `BENCH_NODE` included (for the prefix-free test).
pub const ALL: &[&str] = &[
    KEM_KEYGEN_MLKEM,
    KEM_KEYGEN_P384,
    KEM_ENCAPS_P384,
    SIG_KEYGEN_MLDSA,
    SIG_KEYGEN_P384,
    KEM_FINGERPRINT,
    SIG_FINGERPRINT,
    ACCOUNT_ID,
    DEVICE_ID,
    ACCOUNT_KEY_ID,
    SPACE_ID,
    MOUNT_KEY_ID,
    LINK_ID,
    KEM_WRAP_KEY,
    KEM_WRAP_AD,
    SYM_WRAP_AD,
    OP_KEY,
    FILE_KEY_WRAP,
    LIVE_KEY,
    LIVE_ENC_KEY,
    LIVE_MAC_KEY,
    VIEW_KEY,
    META_KEY,
    HISTORY_KEY,
    CHECKPOINT_KEY,
    CHECKPOINT_ROOT,
    NODE_TAG,
    VIEW_NAME_TAG,
    TREE_STATE_KEY,
    TREE_BOUNDARY_KEY,
    TREE_LOCALITY,
    PROLLY_PAGE,
    PROLLY_BOUNDARY,
    OPAQUE_DOC_STATE,
    CHUNK_MAC,
    CHUNK_KEY,
    CHUNK_ID,
    CHUNKER_HASH_A,
    CHUNKER_HASH_B,
    CHUNKER_AES,
    MANIFEST_KEY,
    MANIFEST_SUB_MAC,
    MANIFEST_SUB_KEY,
    EDGES,
    OP_AD,
    VERSION_ID,
    TOMBSTONE,
    MOVED,
    BATCH_SIG,
    BATCH_ID,
    LOG_HEAD,
    MERKLE_LEAF,
    MERKLE_NODE,
    MERKLE_EMPTY,
    KEYRING_SIG,
    KEYRING_ENTRY,
    CHAIN_SIG,
    CHAIN_ENTRY,
    DOC_STATE,
    DOCUMENT_HISTORY_BREAK,
    METADATA_SCHEMA_NAME,
    METADATA_SCHEMA_FIELDS,
    EVENT_INDEX,
    LOCAL_STREAM_SELECTION,
    VIEW_CODE,
    SESSION_SIG,
    SESSION_KEY,
    REQUEST_MAC,
    CONNECT_MAC,
    LIVE_AD,
    LIVE_MAC,
    MASTER_CHECKSUM,
    MASTER_SIG_SEED,
    MASTER_KEM_SEED,
    LINK_KEM_SEED,
    LINK_SIG_SEED,
    LINK_BEARER,
    LINK_BEARER_HASH,
    INVITE_MAC_KEY,
    INVITE_ACCEPT_MAC,
    ACCEPTANCE_SIG,
    MANIFEST_GRANT_SIG,
    REF_SIGNATURE,
    REF_RECORD,
    REF_CONTROL,
    REF_DELIVERY,
    REF_COVERAGE,
    REF_DESCRIPTOR,
    REF_ATTRIBUTE,
    REF_AUDIENCE,
    SAFETY_NUMBER,
    PAIRING_CODE,
    LOCAL_RECORD,
    SIGNUP_REQUEST,
    BENCH_NODE,
];

#[cfg(test)]
mod tests {
    use super::ALL;
    use std::collections::BTreeSet;

    /// Strings withdrawn or not adopted by the consistency round (crypto.md C-3). They MUST NOT
    /// be reintroduced.
    const WITHDRAWN: &[&str] = &[
        "fsync tree hash key v1",
        "fsync tree page v1",
        "fsync batch hash v1",
        "fsync chain hash v1",
        "fsync keyring hash v1",
        "fsync acceptance v1",
        "fsync master wrap key v1",
        "fsync master blob v1",
        "fsync chunker hash expand v1",
        "fsync account key grant v1",
        "fsync account key recovery v1",
        "fsync epoch wrap v1",
        "fsync bridge wrap v1",
        "fsync mount wrap v1",
        "fsync epoch meta v1",
        "fsync history v1",
        "fsync bridge v1",
        "fsync file key v1",
        "fsync invite secret v1",
        "fsync invite key v1",
        "fsync live mac v1",
    ];

    fn matches_form(s: &str) -> bool {
        // ^fsync [a-z0-9 ]+ v[1-9]$, with " v<digit>" only at the end (C-2.5).
        let Some(rest) = s.strip_prefix("fsync ") else {
            return false;
        };
        let b = rest.as_bytes();
        if b.len() < 4 {
            return false;
        }
        let (purpose, ver) = b.split_at(b.len() - 3);
        if ver[0] != b' ' || ver[1] != b'v' || !(b'1'..=b'9').contains(&ver[2]) {
            return false;
        }
        if purpose.is_empty()
            || !purpose
                .iter()
                .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == b' ')
        {
            return false;
        }
        // " v<digit>" must not occur inside the purpose.
        !purpose
            .windows(3)
            .any(|w| w[0] == b' ' && w[1] == b'v' && w[2].is_ascii_digit())
            && !(purpose.len() >= 2 && purpose[0] == b'v' && purpose[1].is_ascii_digit())
    }

    /// crypto.md C-2.5 / C-27 and spec 4.5: every context string has the form
    /// `fsync <purpose> v<N>`, N in 1..=9.
    #[test]
    fn all_match_form() {
        for s in ALL {
            assert!(matches_form(s), "bad context string form: {s:?}");
        }
        assert!(!matches_form("fsync x v10"));
        assert!(!matches_form("fsync x v1 y v1"));
        assert!(!matches_form("fsync X v1"));
    }

    /// crypto.md C-2.5 / C-27: unique and prefix-free (message-prefix domain separation).
    #[test]
    fn unique_and_prefix_free() {
        let set: BTreeSet<&str> = ALL.iter().copied().collect();
        assert_eq!(set.len(), ALL.len(), "duplicate context string");
        for a in ALL {
            for b in ALL {
                if a != b {
                    assert!(!b.starts_with(a), "{a:?} is a prefix of {b:?}");
                }
            }
        }
    }

    /// crypto.md C-3 / C-27: none of the withdrawn strings is registered.
    #[test]
    fn no_withdrawn_strings() {
        for w in WITHDRAWN {
            assert!(!ALL.contains(w), "withdrawn string registered: {w}");
        }
    }

    /// crypto.md C-27: `ctx::ALL` contains every context string defined in any decisions doc
    /// (encoding.md E-20, chunker.md C-2.2, prolly-tree.md PT-0.4, client.md C-0.2, ...).
    /// Scans `docs/impl/decisions/*.md` for `fsync <purpose> v<N>`; every hit is either
    /// registered or in the withdrawn list.
    #[test]
    fn every_doc_string_registered() {
        let dir = concat!(env!("CARGO_MANIFEST_DIR"), "/../../docs/impl/decisions");
        let Ok(rd) = std::fs::read_dir(dir) else {
            // Docs not shipped with the crate (e.g. packaged build): nothing to scan.
            return;
        };
        let mut found = BTreeSet::new();
        for e in rd.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("md") {
                continue;
            }
            let text = std::fs::read_to_string(&p).expect("read doc");
            let mut rest = text.as_str();
            while let Some(i) = rest.find("fsync ") {
                let tail = &rest[i..];
                // Longest run of [a-z0-9 ] after the prefix, then cut back to the last " v<digit>".
                let run: String = tail["fsync ".len()..]
                    .chars()
                    .take_while(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == ' ')
                    .collect();
                let cand = format!("fsync {run}");
                // Find the first " v<digit>" followed by a non-alphanumeric (end of string).
                let bytes = cand.as_bytes();
                let mut end = None;
                for k in "fsync".len()..bytes.len().saturating_sub(2) {
                    if bytes[k] == b' '
                        && bytes[k + 1] == b'v'
                        && bytes[k + 2].is_ascii_digit()
                        && (k + 3 == bytes.len() || !bytes[k + 3].is_ascii_alphanumeric())
                    {
                        end = Some(k + 3);
                        break;
                    }
                }
                if let Some(end) = end {
                    found.insert(cand[..end].to_string());
                }
                rest = &rest[i + "fsync ".len()..];
            }
        }
        assert!(!found.is_empty());
        for s in &found {
            assert!(
                ALL.contains(&s.as_str()) || WITHDRAWN.contains(&s.as_str()),
                "context string in decision docs but not in ctx: {s:?}"
            );
        }
    }
}
