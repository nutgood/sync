//! Bulk build of a tree from node records (PT-3.12 `Builder` over the PT-5.1 maps): the
//! seq-0 tree of a promoted space (PT-8.7) and canonical reference builds.

use std::collections::BTreeMap;

use fsync_prolly::{Builder, PageSealer, Params, Root, SealedPage, TreeKeys};

use crate::keys;
use crate::{LeafSnapshotEdges, NodeId, NodeRecord, ROOT, TreeError};

/// Sorted `(key, value)` entries of a tree.
pub type Entries = Vec<(Vec<u8>, Vec<u8>)>;

/// The sorted entries of both maps for `records` (PT-5.1): one node-map entry per record and
/// one listing entry per listed record. Checks the state invariants a reducer preserves:
/// ROOT present, every record valid for its ID (PT-5.3, PT-5.4), every parent present, no
/// cycles, records within the 64 KiB limit.
pub fn entries(records: &BTreeMap<NodeId, NodeRecord>) -> Result<Entries, TreeError> {
    if !records.contains_key(&ROOT) {
        return Err(TreeError::Integrity("no ROOT record"));
    }
    let mut out = Vec::with_capacity(records.len() * 2);
    let mut listing = Vec::new();
    for (id, r) in records {
        r.check_for(*id)?;
        if let Some(p) = r.parent
            && !records.contains_key(&p)
        {
            return Err(TreeError::Integrity("parent record missing"));
        }
        let b = r.encode();
        if b.len() > crate::MAX_RECORD {
            return Err(TreeError::Integrity("record too large"));
        }
        out.push((keys::node_key(*id).to_vec(), b));
        if r.listed(*id)
            && let Some(k) = r.listing_key(*id)
        {
            listing.push((k, Vec::new()));
        }
    }
    check_acyclic(records)?;
    listing.sort();
    out.extend(listing);
    Ok(out)
}

/// Every parent chain reaches ROOT (iterative, memoized: `O(n)`).
fn check_acyclic(records: &BTreeMap<NodeId, NodeRecord>) -> Result<(), TreeError> {
    // 0 = unknown, 1 = on the current chain, 2 = reaches ROOT.
    let mut state: BTreeMap<NodeId, u8> = BTreeMap::new();
    state.insert(ROOT, 2);
    for start in records.keys() {
        let mut chain = Vec::new();
        let mut cur = *start;
        loop {
            match state.get(&cur).copied().unwrap_or(0) {
                2 => break,
                1 => return Err(TreeError::Integrity("cycle in parent chain")),
                _ => {
                    state.insert(cur, 1);
                    chain.push(cur);
                    cur = records
                        .get(&cur)
                        .and_then(|r| r.parent)
                        .ok_or(TreeError::Integrity("parent chain does not reach ROOT"))?;
                }
            }
        }
        for c in chain {
            state.insert(c, 2);
        }
    }
    Ok(())
}

/// Builds the canonical tree of `records` (PT-3.2) with `params` (`PARAMS_V1` for tree
/// format 1). With `sealer`, pages are sealed (PT-3.7) and returned with their edge lists
/// (PT-3.8, document snapshot leaf edges); without, the build is hash-only and the root has
/// no `page`.
pub fn build(
    keys: &TreeKeys,
    params: Params,
    sealer: Option<&dyn PageSealer>,
    records: &BTreeMap<NodeId, NodeRecord>,
) -> Result<(Root, Vec<SealedPage>), TreeError> {
    let es = entries(records)?;
    let mut b = Builder::new(keys, params, sealer, &LeafSnapshotEdges);
    let mut out = Vec::new();
    for (k, v) in &es {
        b.push(k, v, &mut out)?;
    }
    let root = b.finish(&mut out)?;
    Ok((root, out))
}
