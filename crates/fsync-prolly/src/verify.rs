//! Checks on every page read (PT-3.9 checks 2-5). Check 1 is [`crate::PageRef::open`].

use crate::page::{self, Page};
use crate::params::{PageHash, Params, TreeKeys};
use crate::{ChunkId, ProllyError};

/// A decoded page that passed the context-free PT-3.9 checks (strict decoding, hash, key
/// order, count, canonicality of every entry but the last). The context checks
/// ([`check_context`]) run on every use, including cache hits.
#[derive(Debug)]
pub(crate) struct VerifiedPage {
    /// Chunk ID (all zero for the in-memory empty tree).
    pub id: ChunkId,
    pub hash: PageHash,
    /// Decoded page; branch entries always carry `Some(child)`.
    pub page: Page,
    /// Leaf entries in the subtree.
    pub count: u64,
    /// Whether `cut_after` holds for the last entry (PT-3.9 check 5).
    pub last_cuts: bool,
    /// Approximate decoded size, for the cache budget.
    pub mem: usize,
}

impl VerifiedPage {
    pub(crate) fn level(&self) -> u8 {
        self.page.level()
    }

    /// The in-memory empty tree (one empty leaf, PT-3.2).
    pub(crate) fn empty(keys: &TreeKeys) -> Self {
        VerifiedPage {
            id: ChunkId([0; 32]),
            hash: page::empty_hash(keys),
            page: Page::Leaf(Vec::new()),
            count: 0,
            last_cuts: false,
            mem: 64,
        }
    }
}

/// What the parent (or the root) says about a page (PT-3.9 checks 3-5).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Expect<'a> {
    pub hash: PageHash,
    pub level: u8,
    pub count: u64,
    /// Parent entry key (the page's last key); `None` for the root.
    pub key: Option<&'a [u8]>,
    /// Previous sibling's key (exclusive lower bound); `None` if unbounded.
    pub lo: Option<&'a [u8]>,
    /// Rightmost page of its level (descended through last entries only).
    pub rightmost: bool,
    /// The root page.
    pub root: bool,
}

/// PT-3.9 checks 2-5 on freshly opened plaintext.
pub(crate) fn verify_plaintext(
    keys: &TreeKeys,
    params: &Params,
    id: ChunkId,
    plaintext: &[u8],
    ex: &Expect<'_>,
) -> Result<VerifiedPage, ProllyError> {
    let bad = |why| ProllyError::Integrity(id, why);
    // Check 2: strict decoding.
    let (pg, body_len) = page::decode_inner(plaintext).map_err(bad)?;
    // Check 3: hash and level.
    let h = page::hash(keys, &plaintext[..body_len]);
    if h != ex.hash {
        return Err(bad("page hash mismatch"));
    }
    if pg.level() != ex.level {
        return Err(bad("page level mismatch"));
    }
    // Check 4: keys strictly increasing; count.
    let n = pg.len();
    for i in 1..n {
        if pg.key(i - 1) >= pg.key(i) {
            return Err(bad("keys not strictly increasing"));
        }
    }
    let count = match &pg {
        Page::Leaf(es) => es.len() as u64,
        Page::Branch { entries, .. } => {
            let mut c = 0u64;
            for e in entries {
                c = c.checked_add(e.count).ok_or(bad("count overflow"))?;
            }
            c
        }
    };
    // Check 5: local canonicality.
    let level = pg.level();
    let mut size = 0u64;
    let mut last_cuts = false;
    let mut mem = 64usize;
    for i in 0..n {
        let w = pg.weight(i);
        size += u64::from(w);
        let cut = page::cut_after(keys, params, level, pg.key(i), w, size, i + 1);
        if i + 1 < n {
            if cut {
                return Err(bad("not canonical: cut inside page"));
            }
        } else {
            last_cuts = cut;
        }
        mem += w as usize + 48;
    }
    let vp = VerifiedPage {
        id,
        hash: h,
        page: pg,
        count,
        last_cuts,
        mem,
    };
    check_context(&vp, ex)?;
    Ok(vp)
}

/// The PT-3.9 checks that depend on where the page was reached from.
pub(crate) fn check_context(vp: &VerifiedPage, ex: &Expect<'_>) -> Result<(), ProllyError> {
    let bad = |why| ProllyError::Integrity(vp.id, why);
    if vp.hash != ex.hash {
        return Err(bad("page hash mismatch"));
    }
    if vp.level() != ex.level {
        return Err(bad("page level mismatch"));
    }
    if vp.count != ex.count {
        return Err(bad("entry count mismatch"));
    }
    let n = vp.page.len();
    if n == 0 {
        // Only the empty tree's root may be empty (PT-3.9 check 5).
        if !ex.root {
            return Err(bad("empty non-root page"));
        }
        return Ok(());
    }
    if ex.root && vp.level() >= 1 && n < 2 {
        return Err(bad("root branch page with one entry"));
    }
    if let Some(k) = ex.key
        && vp.page.key(n - 1) != k
    {
        return Err(bad("last key differs from parent entry key"));
    }
    if let Some(lo) = ex.lo
        && vp.page.key(0) <= lo
    {
        return Err(bad("key not above previous sibling's key"));
    }
    if !ex.rightmost && !vp.last_cuts {
        return Err(bad("not canonical: no cut after last entry"));
    }
    Ok(())
}
