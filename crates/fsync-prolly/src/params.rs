//! Tree keys, parameters, page hashes and roots (PT-2.1, PT-3.4, PT-3.6, PT-9.1).

use core::fmt;

use fsync_crypto::secret::MacKey;

use crate::ProllyError;
use crate::seal::PageRef;

/// Tree format number written in every `PageBody` (PT-3.5).
pub const FORMAT_V1: u64 = 1;

/// Largest key in bytes (PT-3.1, PT-3.15).
pub const MAX_KEY: usize = 2048;
/// Largest value in bytes (PT-3.1, PT-3.15).
pub const MAX_VALUE: usize = 65536;
/// Highest page level (PT-3.5).
pub const MAX_LEVEL: u8 = 63;
/// Largest page plaintext a decoder accepts (PT-3.15).
pub const MAX_PAGE_PLAINTEXT: usize = 262_144;
/// Largest `Params::max` accepted, so that every canonical page (at most `max - 1` plus two
/// maximal entries, PT-3.14) stays below [`MAX_PAGE_PLAINTEXT`]. Implementation note prolly-1.
pub const MAX_PARAMS_MAX: u32 = 65536;

/// The 32-byte keyed page hash (PT-3.6). Not secret.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PageHash(pub [u8; 32]);

impl fmt::Debug for PageHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PageHash(")?;
        for b in self.0 {
            write!(f, "{b:02x}")?;
        }
        f.write_str(")")
    }
}

/// `K_state` and `K_bound` (PT-2.1). Both zeroize on drop; `Debug` redacts.
#[derive(Clone, Debug)]
pub struct TreeKeys {
    pub(crate) state: MacKey,
    pub(crate) boundary: MacKey,
}

impl TreeKeys {
    /// `state` = `K_state` (page hashes, PT-3.6), `boundary` = `K_bound` (boundary PRF,
    /// PT-3.3). `fsync-tree` builds them with `SpaceTagKey::{tree_state_key,
    /// tree_boundary_key}`.
    pub fn new(state: MacKey, boundary: MacKey) -> Self {
        TreeKeys { state, boundary }
    }
}

/// Page-size parameters (PT-3.4), in bytes of entry weight.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Params {
    /// No natural cut while the page weight is below `min`.
    pub min: u32,
    /// Expected page weight, `min + D` with `D = target - min`.
    pub target: u32,
    /// Forced cut once the page weight reaches `max`.
    pub max: u32,
}

/// Tree format 1 parameters (PT-3.4).
pub const PARAMS_V1: Params = Params {
    min: 1024,
    target: 4096,
    max: 16384,
};

impl Params {
    /// Checks `1 <= max <= 65536` and `min <= target <= max` (implementation note prolly-1).
    pub fn validate(&self) -> Result<(), ProllyError> {
        if self.max == 0 || self.max > MAX_PARAMS_MAX {
            return Err(ProllyError::InvalidParams("max must be 1..=65536"));
        }
        if self.min > self.target || self.target > self.max {
            return Err(ProllyError::InvalidParams("need min <= target <= max"));
        }
        Ok(())
    }

    /// `D = target - min` (PT-3.3).
    pub(crate) fn d(&self) -> u32 {
        self.target - self.min
    }
}

/// A tree root (PT-9.1): the root page's hash (the state hash, PT-3.6), its level, the
/// total number of leaf entries, and its storage reference (`None` for a hash-only root,
/// or the in-memory empty tree of [`crate::Reader::empty`]).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Root {
    /// `page_hash(root page)` = state hash (PT-3.6).
    pub hash: PageHash,
    /// Root page level; height is `level + 1` (PT-3.2).
    pub level: u8,
    /// Number of leaf entries in the tree.
    pub count: u64,
    /// Storage reference of the root page.
    pub page: Option<PageRef>,
}

impl Root {
    /// The empty tree: one empty leaf page (PT-3.2), with no storage reference.
    pub fn empty(keys: &TreeKeys) -> Self {
        Root {
            hash: crate::page::empty_hash(keys),
            level: 0,
            count: 0,
            page: None,
        }
    }

    /// Whether this is the empty tree.
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PT-3.4: `PARAMS_V1` values are part of tree format 1.
    #[test]
    fn params_v1_values() {
        assert_eq!(
            PARAMS_V1,
            Params {
                min: 1024,
                target: 4096,
                max: 16384
            }
        );
        assert_eq!(PARAMS_V1.d(), 3072);
        PARAMS_V1.validate().unwrap();
        assert_eq!(FORMAT_V1, 1);
    }

    /// Implementation note prolly-1: parameter ranges.
    #[test]
    fn params_validation() {
        for bad in [
            Params {
                min: 0,
                target: 0,
                max: 0,
            },
            Params {
                min: 10,
                target: 5,
                max: 20,
            },
            Params {
                min: 10,
                target: 30,
                max: 20,
            },
            Params {
                min: 1,
                target: 2,
                max: 65537,
            },
        ] {
            assert!(matches!(bad.validate(), Err(ProllyError::InvalidParams(_))));
        }
        Params {
            min: 64,
            target: 256,
            max: 1024,
        }
        .validate()
        .unwrap();
    }

    /// PT-2.4: tree keys do not print their bytes.
    #[test]
    fn keys_redacted() {
        let k = TreeKeys::new(MacKey::from_bytes([7; 32]), MacKey::from_bytes([8; 32]));
        let s = format!("{k:?}");
        assert!(s.contains("redacted"));
        assert!(!s.contains("07"));
    }
}
