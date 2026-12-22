//! Identifier and chain hashes (crypto.md C-21) and safety numbers (C-22).
//!
//! encoding.md owns every preimage; these functions take already-encoded bytes. `device_id`,
//! account `key_id`, `mount_key_id`, `link_id` and the version markers are proto's `ids::`
//! functions built from [`hash::hash`] and the [`ctx`] constants.

use crate::{ctx, hash};

/// `account_id = H(ACCOUNT_ID, entry0)`, entry 0 complete incl. `sig` (spec 4.2).
pub fn account_id(entry0: &[u8]) -> [u8; 32] {
    hash::hash(ctx::ACCOUNT_ID, &[entry0])
}

/// `space_id = H(SPACE_ID, genesis)[0..16]`.
pub fn space_id(genesis: &[u8]) -> [u8; 16] {
    let h = hash::hash(ctx::SPACE_ID, &[genesis]);
    let mut out = [0u8; 16];
    out.copy_from_slice(&h[..16]);
    out
}

/// `H(CHAIN_ENTRY, cbor(entry))`, complete entry incl. `sig` (encoding.md E-3.3).
pub fn chain_entry_hash(entry: &[u8]) -> [u8; 32] {
    hash::hash(ctx::CHAIN_ENTRY, &[entry])
}

/// `H(KEYRING_ENTRY, cbor(entry))`, complete entry incl. `sig` (encoding.md E-3.3).
pub fn keyring_entry_hash(entry: &[u8]) -> [u8; 32] {
    hash::hash(ctx::KEYRING_ENTRY, &[entry])
}

/// `batch_id = H(BATCH_ID, cbor(batch))`, complete batch incl. `ops` and `sig` (S-6).
pub fn batch_id(batch: &[u8]) -> [u8; 32] {
    hash::hash(ctx::BATCH_ID, &[batch])
}

/// The log head before the first batch.
pub const LOG_HEAD_0: [u8; 32] = [0; 32];

/// `head_seq = H(LOG_HEAD, head_{seq-1} ‖ batch_id)` (encoding.md E-10.4). Proto's
/// `log::next_head` is the only caller.
pub fn log_head(prev: &[u8; 32], batch_id: &[u8; 32]) -> [u8; 32] {
    hash::hash(ctx::LOG_HEAD, &[prev, batch_id])
}

/// `H(MERKLE_LEAF, cbor(op))` (encoding.md E-10.2).
pub fn merkle_leaf(op: &[u8]) -> [u8; 32] {
    hash::hash(ctx::MERKLE_LEAF, &[op])
}

/// `H(MERKLE_NODE, l ‖ r)` (encoding.md E-10.2).
pub fn merkle_node(l: &[u8; 32], r: &[u8; 32]) -> [u8; 32] {
    hash::hash(ctx::MERKLE_NODE, &[l, r])
}

/// `H(MERKLE_EMPTY)`, the root of an empty list.
pub fn merkle_empty() -> [u8; 32] {
    hash::hash(ctx::MERKLE_EMPTY, &[])
}

/// `edges_hash = H(EDGES, edge list)` (encoding.md E-8.3).
pub fn edges_hash(edge_list: &[u8]) -> [u8; 32] {
    hash::hash(ctx::EDGES, &[edge_list])
}

/// `version_id = H(VERSION_ID, preimage)` (encoding.md E-8.2 owns the preimage).
pub fn version_id(preimage: &[u8]) -> [u8; 32] {
    hash::hash(ctx::VERSION_ID, &[preimage])
}

/// `ViewDef.code_hash = H(VIEW_CODE, source)` (spec 9.1).
pub fn view_code_hash(src: &[u8]) -> [u8; 32] {
    hash::hash(ctx::VIEW_CODE, &[src])
}

/// 30 digits for one account: `int_be(fp[5i..5i+5]) mod 100000` for `i in 0..6`, with
/// `fp = H(SAFETY_NUMBER, account_id)` (C-22).
fn safety_digits(account_id: &[u8; 32]) -> [u32; 6] {
    let fp = hash::hash(ctx::SAFETY_NUMBER, &[account_id]);
    let mut out = [0u32; 6];
    for (i, o) in out.iter_mut().enumerate() {
        let mut v = 0u64;
        for &b in &fp[5 * i..5 * i + 5] {
            v = (v << 8) | u64::from(b);
        }
        *o = (v % 100_000) as u32;
    }
    out
}

/// The safety number of a pair of accounts (C-22; spec 4.2, 7.4): the lexicographically
/// smaller `account_id`'s 30 digits, then the other's, as 12 groups of 5 digits separated
/// by single spaces. Symmetric in its arguments.
pub fn safety_number(a: &[u8; 32], b: &[u8; 32]) -> String {
    let (first, second) = if a <= b { (a, b) } else { (b, a) };
    let groups: Vec<String> = safety_digits(first)
        .iter()
        .chain(safety_digits(second).iter())
        .map(|g| format!("{g:05}"))
        .collect();
    groups.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn h(s: &str) -> [u8; 32] {
        hex::decode(s).unwrap().try_into().unwrap()
    }

    /// encoding.md E-8.2 markers (C-21 TOMBSTONE_MARKER, MOVED_MARKER).
    #[test]
    fn markers() {
        assert_eq!(
            hash::hash(ctx::TOMBSTONE, &[]),
            h("1bd10191bdb49bda042f36240a4d8e82f36b364c1c30c10a8b29aa934ecccc03")
        );
        assert_eq!(
            hash::hash(ctx::MOVED, &[]),
            h("b791e977a13916a27262a5413ab6e3a2a248a1a95e320861e1e23b942213b27a")
        );
    }

    /// encoding.md E-19.7 / E-8.3 edges vectors.
    #[test]
    fn edges() {
        assert_eq!(
            edges_hash(&[]),
            h("4d8f6f59b2ce4ce6729ac2fd5e75434f94fdbaef98f5ef724e7ccad3eddb438c")
        );
        let list = [[1u8; 32], [2u8; 32]].concat();
        assert_eq!(
            edges_hash(&list),
            h("a2f5a97fbbacc543d110959055cff3eb60d6b9b12a765222d18f15ceaee21fa9")
        );
    }

    /// encoding.md E-19.3 version IDs (preimage node_tag ‖ content ‖ u32le(k) ‖ parents).
    #[test]
    fn version_ids() {
        let pre = |content: [u8; 32], parents: &[[u8; 32]]| {
            let mut v = [0x88u8; 32].to_vec();
            v.extend_from_slice(&content);
            v.extend_from_slice(&(parents.len() as u32).to_le_bytes());
            for p in parents {
                v.extend_from_slice(p);
            }
            v
        };
        let v1 = version_id(&pre([0x22; 32], &[[0x0a; 32], [0x0b; 32]]));
        assert_eq!(
            v1,
            h("7d28524c26bfef10f738364a643239943e31dc65d27c2e8055d43c544760b519")
        );
        assert_eq!(
            version_id(&pre([0x22; 32], &[])),
            h("84d22b1401f18e46713f41a15a67b1104b6f021561a5e2028f215e70c77366e1")
        );
        assert_eq!(
            version_id(&pre(hash::hash(ctx::TOMBSTONE, &[]), &[v1])),
            h("094694b3fede6e8d2212ffdf0c1a7e2b96a57570a6802ac421ca922c3f1db95b")
        );
    }

    /// encoding.md E-19.2 keyring entry hash.
    #[test]
    fn keyring_entry() {
        let signing_input = hex::decode("6673796e63206b657972696e67207631aa616e0764626f647958b7a5637365711903e86468656164582011111111111111111111111111111111111111111111111111111111111111116a65646765735f68617368582033333333333333333333333333333333333333333333333333333333333333336a73746174655f68617368582044444444444444444444444444444444444444444444444444444444444444446b6d616e69666573745f696458202222222222222222222222222222222222222222222222222222222222222222646b696e640764707265765820555555555555555555555555555555555555555555555555555555555555555565737569746501676c6f675f7365711903e8686c6f675f68656164582011111111111111111111111111111111111111111111111111111111111111116873706163655f696450a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5696465766963655f696450777777777777777777777777777777776a6163636f756e745f696458206666666666666666666666666666666666666666666666666666666666666666").unwrap();
        assert_eq!(signing_input.len(), 414);
        assert_eq!(&signing_input[..16], ctx::KEYRING_SIG.as_bytes());
        let mut entry = hex::decode("ab616e0763736967 44eeeeeeee".replace(' ', "")).unwrap();
        entry.extend_from_slice(&signing_input[20..]);
        assert_eq!(entry.len(), 407);
        assert_eq!(
            keyring_entry_hash(&entry),
            h("22d7db9b4a373c981ba17a638e92271399843cee941244845b66093ef6af59a5")
        );
    }

    /// encoding.md E-19.5 Merkle and E-19.6 batch ID / head vectors.
    #[test]
    fn merkle_and_head() {
        assert_eq!(
            merkle_empty(),
            h("bba09d458d679dec7853fd21dc77835bd9eac5b15193b72a4b0c29b970f9b84c")
        );
        let l0 = h("abf60189ce958ea1476f8a04a872a1c14e4c45a4844463e6cdf49436bdb7458d");
        let l1 = h("f188458e94469b69b8199dec46477d574f7df7f453551cfada61d77002d0ddf2");
        let l2 = h("a1cca4bf1bf9f5f4096d3086fccc81376798de6ede0e7fea46d28201c4cdb4b3");
        let r01 = merkle_node(&l0, &l1);
        assert_eq!(
            r01,
            h("eabd79b2fbfb3cbd9635ee091527ce5508671c35b46b126a3b2bbe730a67031e")
        );
        assert_eq!(
            merkle_node(&r01, &l2),
            h("a8fe503b35c86382c13726a3fe6f78f51ccad830800332375c214126e964db89")
        );
        let b = batch_id(&[0xa0]);
        assert_eq!(
            b,
            h("b69414d223462338aeaa402885082749777445861eea523e8229e6f31a6b6bc0")
        );
        assert_eq!(
            log_head(&LOG_HEAD_0, &b),
            h("e84f4844762526d5c1c6223fefca89876ba902dd24ec968354cca0b641eef6b5")
        );
        assert_eq!(merkle_leaf(b"x"), hash::hash(ctx::MERKLE_LEAF, &[b"x"]));
    }

    /// crypto.md C-21: each identifier hash uses its own context; space_id is 16 bytes.
    #[test]
    fn id_contexts() {
        let x = b"bytes";
        assert_eq!(account_id(x), hash::hash(ctx::ACCOUNT_ID, &[x]));
        assert_eq!(space_id(x)[..], hash::hash(ctx::SPACE_ID, &[x])[..16]);
        assert_eq!(chain_entry_hash(x), hash::hash(ctx::CHAIN_ENTRY, &[x]));
        assert_eq!(view_code_hash(x), hash::hash(ctx::VIEW_CODE, &[x]));
        let all = [
            account_id(x),
            chain_entry_hash(x),
            keyring_entry_hash(x),
            batch_id(x),
            merkle_leaf(x),
            edges_hash(x),
            version_id(x),
            view_code_hash(x),
        ];
        for i in 0..all.len() {
            for j in i + 1..all.len() {
                assert_ne!(all[i], all[j]);
            }
        }
    }

    /// crypto.md C-22 (spec 4.2, 7.4): format, symmetry, digit formula.
    #[test]
    fn safety_numbers() {
        let a = [1u8; 32];
        let b = [2u8; 32];
        let s = safety_number(&a, &b);
        assert_eq!(s, safety_number(&b, &a));
        let groups: Vec<&str> = s.split(' ').collect();
        assert_eq!(groups.len(), 12);
        assert!(
            groups
                .iter()
                .all(|g| g.len() == 5 && g.bytes().all(|c| c.is_ascii_digit()))
        );
        let fp = hash::hash(ctx::SAFETY_NUMBER, &[&a]);
        let v = u64::from_be_bytes([0, 0, 0, fp[0], fp[1], fp[2], fp[3], fp[4]]) % 100_000;
        assert_eq!(groups[0], format!("{v:05}"));
        let fpb = hash::hash(ctx::SAFETY_NUMBER, &[&b]);
        let vb =
            u64::from_be_bytes([0, 0, 0, fpb[25], fpb[26], fpb[27], fpb[28], fpb[29]]) % 100_000;
        assert_eq!(groups[11], format!("{vb:05}"));
        assert_ne!(safety_number(&a, &b), safety_number(&a, &[3u8; 32]));
    }
}
