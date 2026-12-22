//! Payload bodies of kinds `tree` and `meta` (PT-6.1, PT-6.2). Text-keyed deterministic
//! CBOR, encoded and strictly decoded through `fsync_proto::codec` (PT-0.3).
//!
//! Canonical key order is by encoded bytes, so shorter keys first: `"op" < "kind" < "name" <
//! "node" < "parent"` and `"set" < "node"`.

use std::collections::BTreeMap;

use fsync_proto::codec::{Decoder, Encoder, MapDecoder, Result as DResult, encode_map_sorted};

use crate::record::valid_field;
use crate::{MAX_META_VALUE, Malformed, MetaOp, NodeId, TreeOp};

/// PT-6.1 encoding of a `tree` body.
pub fn encode_tree(op: &TreeOp) -> Vec<u8> {
    let mut e = Encoder::new();
    match op {
        TreeOp::Create {
            node,
            parent,
            name,
            kind,
        } => {
            e.map(5);
            e.text("op");
            e.text("create");
            e.text("kind");
            e.u64(*kind);
            e.text("name");
            e.text(name);
            e.text("node");
            e.bytes(&node.0);
            e.text("parent");
            e.bytes(&parent.0);
        }
        TreeOp::Move { node, parent, name } => {
            e.map(3 + usize::from(name.is_some()));
            e.text("op");
            e.text("move");
            if let Some(n) = name {
                e.text("name");
                e.text(n);
            }
            e.text("node");
            e.bytes(&node.0);
            e.text("parent");
            e.bytes(&parent.0);
        }
        TreeOp::Rename { node, name } => {
            e.map(3);
            e.text("op");
            e.text("rename");
            e.text("name");
            e.text(name);
            e.text("node");
            e.bytes(&node.0);
        }
        TreeOp::Delete { node } | TreeOp::Restore { node } => {
            e.map(2);
            e.text("op");
            e.text(if matches!(op, TreeOp::Delete { .. }) {
                "delete"
            } else {
                "restore"
            });
            e.text("node");
            e.bytes(&node.0);
        }
    }
    e.into_vec()
}

fn decode_tree_inner(d: &mut Decoder<'_>) -> DResult<Option<TreeOp>> {
    let mut m = MapDecoder::strict(d)?;
    let op: String = m.req("op")?;
    let r = match op.as_str() {
        "create" => {
            let kind = m.req("kind")?;
            let name = m.req("name")?;
            let node = m.req("node")?;
            let parent = m.req("parent")?;
            TreeOp::Create {
                node,
                parent,
                name,
                kind,
            }
        }
        "move" => {
            let name = m.opt("name")?;
            let node = m.req("node")?;
            let parent = m.req("parent")?;
            TreeOp::Move { node, parent, name }
        }
        "rename" => {
            let name = m.req("name")?;
            let node = m.req("node")?;
            TreeOp::Rename { node, name }
        }
        "delete" => TreeOp::Delete {
            node: m.req("node")?,
        },
        "restore" => TreeOp::Restore {
            node: m.req("node")?,
        },
        _ => return Ok(None),
    };
    m.finish()?;
    Ok(Some(r))
}

/// Strict PT-6.1 decoding of a `tree` body (exactly one item, no trailing bytes, no unknown
/// keys, canonical). Name validity (PT-5.2) is a reducer rule (`InvalidName`), not checked
/// here.
pub fn decode_tree(body: &[u8]) -> Result<TreeOp, Malformed> {
    let mut d = Decoder::new(body);
    let op = decode_tree_inner(&mut d)
        .map_err(|_| Malformed)?
        .ok_or(Malformed)?;
    d.finish().map_err(|_| Malformed)?;
    Ok(op)
}

/// PT-6.2 encoding of a `meta` body.
pub fn encode_meta(op: &MetaOp) -> Vec<u8> {
    let mut e = Encoder::new();
    e.map(2);
    e.text("set");
    encode_map_sorted(
        &mut e,
        op.set.iter().map(|(k, v)| {
            let mut ke = Encoder::new();
            ke.text(k);
            let mut ve = Encoder::new();
            match v {
                Some(b) => ve.bytes(b),
                None => ve.null(),
            }
            (ke.into_vec(), ve.into_vec())
        }),
    );
    e.text("node");
    e.bytes(&op.node.0);
    e.into_vec()
}

/// PT-6.2 field limits: a non-empty set, names 1..=255 bytes, values <= 16,384 bytes.
pub(crate) fn meta_valid(op: &MetaOp) -> bool {
    !op.set.is_empty()
        && op
            .set
            .iter()
            .all(|(k, v)| valid_field(k) && v.as_ref().is_none_or(|b| b.len() <= MAX_META_VALUE))
}

type MetaSet = BTreeMap<String, Option<Vec<u8>>>;

fn decode_set(d: &mut Decoder<'_>) -> DResult<MetaSet> {
    let mut out = BTreeMap::new();
    for item in d.map_entries()? {
        let (mut kd, mut vd) = item?;
        let k = kd.text()?;
        kd.finish()?;
        let v = if vd.peek_null()? {
            vd.null()?;
            None
        } else {
            Some(vd.bytes()?.to_vec())
        };
        vd.finish()?;
        out.insert(k.to_string(), v);
    }
    Ok(out)
}

/// Strict PT-6.2 decoding of a `meta` body, including its field limits.
pub fn decode_meta(body: &[u8]) -> Result<MetaOp, Malformed> {
    let mut d = Decoder::new(body);
    let r = (|| -> DResult<MetaOp> {
        let mut m = MapDecoder::strict(&mut d)?;
        let set = m.req_with("set", decode_set)?;
        let node: NodeId = m.req("node")?;
        m.finish()?;
        Ok(MetaOp { node, set })
    })()
    .map_err(|_| Malformed)?;
    d.finish().map_err(|_| Malformed)?;
    if !meta_valid(&r) {
        return Err(Malformed);
    }
    Ok(r)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id(b: u8) -> NodeId {
        NodeId([b; 16])
    }

    fn all_tree_ops() -> Vec<TreeOp> {
        vec![
            TreeOp::Create {
                node: id(1),
                parent: id(0),
                name: "a".into(),
                kind: 1,
            },
            TreeOp::Move {
                node: id(1),
                parent: id(2),
                name: None,
            },
            TreeOp::Move {
                node: id(1),
                parent: id(2),
                name: Some("b".into()),
            },
            TreeOp::Rename {
                node: id(1),
                name: "c".into(),
            },
            TreeOp::Delete { node: id(1) },
            TreeOp::Restore { node: id(1) },
        ]
    }

    fn meta_op() -> MetaOp {
        let mut set = BTreeMap::new();
        set.insert("color".to_string(), Some(vec![0x63, b'r', b'e', b'd']));
        set.insert("x".to_string(), None);
        set.insert("fsync.space.name".to_string(), Some(vec![0x61, b'S']));
        MetaOp { node: id(3), set }
    }

    /// PT-6.1: round trip and canonical bytes for every tree op.
    #[test]
    fn tree_round_trip_pt_6_1() {
        for op in all_tree_ops() {
            let b = encode_tree(&op);
            assert_eq!(decode_tree(&b).unwrap(), op);
        }
        let b = encode_tree(&TreeOp::Delete { node: id(1) });
        let mut want = vec![0xa2, 0x62, b'o', b'p', 0x66];
        want.extend_from_slice(b"delete");
        want.extend_from_slice(&[0x64, b'n', b'o', b'd', b'e', 0x50]);
        want.extend_from_slice(&[1; 16]);
        assert_eq!(b, want);
    }

    /// PT-6.2: round trip, canonical key order.
    #[test]
    fn meta_round_trip_pt_6_2() {
        let op = meta_op();
        let b = encode_meta(&op);
        assert_eq!(decode_meta(&b).unwrap(), op);
        assert_eq!(&b[..5], &[0xa2, 0x63, b's', b'e', b't']);
        // "x" (1 char) sorts before "color" before "fsync.space.name".
        let px = b.windows(2).position(|w| w == [0x61, b'x']).unwrap();
        let pc = b.windows(2).position(|w| w == [0x65, b'c']).unwrap();
        let pf = b.windows(2).position(|w| w == [0x70, b'f']).unwrap();
        assert!(px < pc && pc < pf);
    }

    /// PT-0.3, PT-7.1 rule 2: every single-byte mutation, truncation or extension of a valid
    /// body is either rejected or decodes to an op whose canonical encoding is the mutated
    /// bytes (strict decoding is injective).
    #[test]
    fn mutations_rejected_or_canonical() {
        let mut bodies: Vec<Vec<u8>> = all_tree_ops().iter().map(encode_tree).collect();
        bodies.push(encode_meta(&meta_op()));
        for (j, b) in bodies.iter().enumerate() {
            let is_meta = j == bodies.len() - 1;
            for i in 0..b.len() {
                for flip in [0x01u8, 0x20, 0x80, 0xff] {
                    let mut m = b.clone();
                    m[i] ^= flip;
                    if is_meta {
                        if let Ok(op) = decode_meta(&m) {
                            assert_eq!(encode_meta(&op), m);
                        }
                    } else if let Ok(op) = decode_tree(&m) {
                        assert_eq!(encode_tree(&op), m);
                    }
                }
            }
            for n in 0..b.len() {
                assert!(decode_tree(&b[..n]).is_err() && decode_meta(&b[..n]).is_err());
            }
            let mut t = b.clone();
            t.push(0);
            assert!(decode_tree(&t).is_err() && decode_meta(&t).is_err());
        }
    }

    fn map(entries: &[(&str, Vec<u8>)]) -> Vec<u8> {
        let mut e = Encoder::new();
        e.map(entries.len());
        for (k, v) in entries {
            e.text(k);
            e.raw(v);
        }
        e.into_vec()
    }

    fn t(s: &str) -> Vec<u8> {
        let mut e = Encoder::new();
        e.text(s);
        e.into_vec()
    }

    fn b(x: &[u8]) -> Vec<u8> {
        let mut e = Encoder::new();
        e.bytes(x);
        e.into_vec()
    }

    /// PT-6.1 / PT-0.3: unknown op, unknown keys, missing keys, wrong sizes, unsorted keys.
    #[test]
    fn tree_rejects() {
        let node = b(&[1; 16]);
        let ok = map(&[("op", t("delete")), ("node", node.clone())]);
        assert!(decode_tree(&ok).is_ok());
        let cases = [
            map(&[("op", t("purge")), ("node", node.clone())]),
            map(&[("op", t("delete"))]),
            map(&[("op", t("delete")), ("node", b(&[1; 15]))]),
            map(&[
                ("op", t("delete")),
                ("name", t("a")),
                ("node", node.clone()),
            ]),
            map(&[("node", node.clone()), ("op", t("delete"))]),
            map(&[
                ("op", t("delete")),
                ("node", node.clone()),
                ("extra", t("x")),
            ]),
            map(&[("op", b(b"delete")), ("node", node.clone())]),
            map(&[
                ("op", t("create")),
                ("name", t("a")),
                ("node", node.clone()),
                ("parent", node.clone()),
            ]),
            // negative kind
            map(&[
                ("op", t("create")),
                ("kind", vec![0x20]),
                ("name", t("a")),
                ("node", node.clone()),
                ("parent", node.clone()),
            ]),
            vec![0x80],
            vec![],
        ];
        for c in cases {
            assert_eq!(decode_tree(&c), Err(Malformed), "{c:02x?}");
        }
    }

    /// PT-6.2 limits: empty set, field name lengths, value size, value types.
    #[test]
    fn meta_limits() {
        let node = b(&[1; 16]);
        let set = |entries: &[(&str, Vec<u8>)]| map(entries);
        let body = |s: Vec<u8>| map(&[("set", s), ("node", node.clone())]);
        assert!(decode_meta(&body(set(&[("a", b(b"v"))]))).is_ok());
        assert!(decode_meta(&body(set(&[("a", vec![0xf6])]))).is_ok());
        assert!(decode_meta(&body(set(&[("a", b(&[0; MAX_META_VALUE]))]))).is_ok());
        let long = "f".repeat(255);
        assert!(decode_meta(&body(set(&[(long.as_str(), b(b""))]))).is_ok());
        for bad in [
            set(&[]),
            set(&[("", b(b"v"))]),
            set(&[("f".repeat(256).as_str(), b(b"v"))]),
            set(&[("a", b(&[0; MAX_META_VALUE + 1]))]),
            set(&[("a", t("text"))]),
            set(&[("a", vec![0x01])]),
            set(&[("b", b(b"")), ("a", b(b""))]),
            set(&[("a", b(b"")), ("a", b(b""))]),
        ] {
            assert_eq!(
                decode_meta(&body(bad.clone())),
                Err(Malformed),
                "{bad:02x?}"
            );
        }
        // Integer field key.
        let mut e = Encoder::new();
        e.map(1);
        e.u64(1);
        e.bytes(b"v");
        assert_eq!(decode_meta(&body(e.into_vec())), Err(Malformed));
        // Wrong order of top-level keys.
        let wrong = map(&[("node", node.clone()), ("set", set(&[("a", b(b""))]))]);
        assert_eq!(decode_meta(&wrong), Err(Malformed));
    }
}
