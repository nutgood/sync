//! Keys of the two maps (PT-5.1) and name validity (PT-5.2).
//!
//! | Map | Key bytes | Value |
//! | --- | --- | --- |
//! | Node map | `0x01 ‖ node_id (16)` | `NodeRecord` CBOR |
//! | Listing map | `0x02 ‖ parent (16) ‖ name ‖ 0x00 ‖ node_id (16)` | empty |

use core::ops::Bound;

use crate::{NodeId, TreeError};

/// Prefix byte of node-map keys.
pub const NODE_PREFIX: u8 = 0x01;
/// Prefix byte of listing-map keys.
pub const LISTING_PREFIX: u8 = 0x02;
/// Longest name in bytes (PT-5.2).
pub const MAX_NAME: usize = 1024;

/// A parsed tree key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Key {
    /// Application stream entry. The complete key is validated on parsing.
    Journal(crate::OpPos),
    /// Node map: `0x01 ‖ node_id`.
    Node(NodeId),
    /// Listing map: `0x02 ‖ parent ‖ name ‖ 0x00 ‖ node_id`.
    Listing {
        /// The folder.
        parent: NodeId,
        /// The child's name.
        name: String,
        /// The child.
        id: NodeId,
    },
}

/// `0x01 ‖ node_id` (PT-5.1).
pub fn node_key(id: NodeId) -> [u8; 17] {
    let mut k = [0u8; 17];
    k[0] = NODE_PREFIX;
    k[1..].copy_from_slice(&id.0);
    k
}

/// `0x02 ‖ parent ‖ name ‖ 0x00 ‖ node_id` (PT-5.1). Names never contain `0x00` (PT-5.2), so
/// the key order is exactly `(parent, name, node_id)` bytewise.
pub fn listing_key(parent: NodeId, name: &str, id: NodeId) -> Vec<u8> {
    let mut k = Vec::with_capacity(1 + 16 + name.len() + 1 + 16);
    k.push(LISTING_PREFIX);
    k.extend_from_slice(&parent.0);
    k.extend_from_slice(name.as_bytes());
    k.push(0);
    k.extend_from_slice(&id.0);
    k
}

/// `0x02 ‖ parent`: every listing key of `parent`'s children starts with it.
pub fn listing_prefix(parent: NodeId) -> [u8; 17] {
    let mut k = [0u8; 17];
    k[0] = LISTING_PREFIX;
    k[1..].copy_from_slice(&parent.0);
    k
}

/// `0x02 ‖ parent ‖ name ‖ 0x00`: the listing keys of `parent`'s children named `name`,
/// in `node_id` order (PT-7.9 `resolve`).
pub fn name_prefix(parent: NodeId, name: &str) -> Vec<u8> {
    let mut k = Vec::with_capacity(1 + 16 + name.len() + 1);
    k.push(LISTING_PREFIX);
    k.extend_from_slice(&parent.0);
    k.extend_from_slice(name.as_bytes());
    k.push(0);
    k
}

/// The exclusive upper bound of the keys starting with `prefix`: the prefix with its last
/// byte below `0xFF` incremented and the rest dropped; unbounded if every byte is `0xFF`.
pub fn prefix_end(prefix: &[u8]) -> Bound<Vec<u8>> {
    let mut v = prefix.to_vec();
    while let Some(last) = v.pop() {
        if last < 0xFF {
            v.push(last + 1);
            return Bound::Excluded(v);
        }
    }
    Bound::Unbounded
}

/// PT-5.2: 1..=1024 bytes of UTF-8, no U+0000, no `/`, not `.` or `..`. Bytewise, no
/// Unicode normalization.
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_NAME
        && name != "."
        && name != ".."
        && !name.bytes().any(|b| b == 0 || b == b'/')
}

fn id_at(b: &[u8]) -> NodeId {
    let mut a = [0u8; 16];
    a.copy_from_slice(&b[..16]);
    NodeId(a)
}

/// Parses a tree key. Reserved prefixes (`0x00`, `0x03..=0xFF`), wrong lengths, a missing
/// terminator and invalid names are [`TreeError::Integrity`] (PT-5.1).
pub fn parse(key: &[u8]) -> Result<Key, TreeError> {
    match key.first() {
        Some(&NODE_PREFIX) => {
            if key.len() != 17 {
                return Err(TreeError::Integrity("node key length"));
            }
            Ok(Key::Node(id_at(&key[1..])))
        }
        Some(&LISTING_PREFIX) => {
            // 1 + 16 + name (>= 1) + 1 + 16
            if key.len() < 35 || key.len() > 34 + MAX_NAME {
                return Err(TreeError::Integrity("listing key length"));
            }
            let parent = id_at(&key[1..17]);
            let t = key.len() - 17;
            if key[t] != 0 {
                return Err(TreeError::Integrity("listing key terminator"));
            }
            let name = core::str::from_utf8(&key[17..t])
                .map_err(|_| TreeError::Integrity("listing name not UTF-8"))?;
            if !valid_name(name) {
                return Err(TreeError::Integrity("listing name invalid"));
            }
            Ok(Key::Listing {
                parent,
                name: name.to_string(),
                id: id_at(&key[t + 1..]),
            })
        }
        Some(&3) => crate::journal::parse_key(key).map(Key::Journal),
        _ => Err(TreeError::Integrity("reserved key prefix")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(b: u8) -> NodeId {
        NodeId([b; 16])
    }

    /// PT-5.1: key layouts and round trip.
    #[test]
    fn layouts() {
        let k = node_key(id(7));
        assert_eq!(k[0], 1);
        assert_eq!(&k[1..], &[7; 16]);
        assert_eq!(parse(&k).unwrap(), Key::Node(id(7)));
        let l = listing_key(id(1), "ab", id(2));
        assert_eq!(l.len(), 1 + 16 + 2 + 1 + 16);
        assert_eq!(&l[..17], &listing_prefix(id(1)));
        assert_eq!(&l[17..20], b"ab\0");
        assert_eq!(
            parse(&l).unwrap(),
            Key::Listing {
                parent: id(1),
                name: "ab".into(),
                id: id(2)
            }
        );
        assert!(l.starts_with(&name_prefix(id(1), "ab")));
    }

    /// PT-5.1: all node keys sort before all listing keys; listing order is
    /// (parent, name, node_id) and `"ab"` sorts before `"abc"`.
    #[test]
    fn ordering() {
        assert!(node_key(id(0xff)).as_slice() < listing_key(id(0), "a", id(0)).as_slice());
        let a = listing_key(id(1), "ab", id(0xff));
        let b = listing_key(id(1), "abc", id(0));
        assert!(a < b);
        let c = listing_key(id(1), "ab", id(0));
        assert!(c < a);
        let d = listing_key(id(0), "zzz", id(0xff));
        assert!(d < c);
    }

    /// PT-5.2 name rules: bytewise, no normalization.
    #[test]
    fn names_pt_5_2() {
        for ok in [
            "a",
            "...",
            ". ",
            "a.b",
            "日本",
            &"x".repeat(1024),
            "e\u{301}",
            "\u{e9}",
        ] {
            assert!(valid_name(ok), "{ok:?}");
        }
        for bad in ["", ".", "..", "a/b", "/", "a\0b", &"x".repeat(1025)] {
            assert!(!valid_name(bad), "{bad:?}");
        }
        // 1024 bytes, not characters.
        assert!(!valid_name(&"é".repeat(513)));
        assert!(valid_name(&"é".repeat(512)));
    }

    /// PT-5.1: reserved prefixes and malformed keys are integrity errors.
    #[test]
    fn parse_rejects() {
        for bad in [
            vec![],
            vec![0x00; 17],
            vec![0x03; 17],
            vec![0xff; 40],
            vec![0x01; 16],
            vec![0x01; 18],
        ] {
            assert!(matches!(parse(&bad), Err(TreeError::Integrity(_))));
        }
        let mut l = listing_key(id(1), "ab", id(2));
        l[19] = 1; // terminator
        assert!(parse(&l).is_err());
        let l = listing_key(id(1), "a/b", id(2));
        assert!(parse(&l).is_err());
        let l = listing_key(id(1), ".", id(2));
        assert!(parse(&l).is_err());
        let mut l = listing_key(id(1), "ab", id(2));
        l[17] = 0xff; // not UTF-8
        assert!(parse(&l).is_err());
        // Empty name: too short.
        let mut l = vec![2u8];
        l.extend_from_slice(&[1; 16]);
        l.push(0);
        l.extend_from_slice(&[2; 16]);
        assert!(parse(&l).is_err());
    }

    #[test]
    fn prefix_end_bounds() {
        assert_eq!(prefix_end(&[2, 5]), Bound::Excluded(vec![2, 6]));
        assert_eq!(prefix_end(&[2, 0xff]), Bound::Excluded(vec![3]));
        assert_eq!(prefix_end(&[0xff, 0xff]), Bound::Unbounded);
    }
}
