//! Metadata values (client.md C-3.5): one deterministic CBOR data item per field, stored as
//! the bytes of a `meta` op field (the tree treats them as opaque bytes, PT-7.5).

use fsync_proto::codec::{Decoder, Encoder, from_slice};

/// A metadata field value (C-3.5). No float variant in M1 (encoding.md E-2.2).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MetaValue {
    /// CBOR bool.
    Bool(bool),
    /// CBOR int.
    Int(i64),
    /// CBOR tstr.
    Text(String),
    /// CBOR bstr.
    Bytes(Vec<u8>),
    /// CBOR array of these.
    List(Vec<MetaValue>),
}

/// Nesting limit of lists (proto's item depth limit is 32).
const MAX_DEPTH: usize = 16;

impl MetaValue {
    fn encode_into(&self, e: &mut Encoder) {
        match self {
            MetaValue::Bool(b) => e.bool(*b),
            MetaValue::Int(i) => e.i64(*i),
            MetaValue::Text(t) => e.text(t),
            MetaValue::Bytes(b) => e.bytes(b),
            MetaValue::List(l) => {
                e.array(l.len());
                for v in l {
                    v.encode_into(e);
                }
            }
        }
    }

    /// The canonical encoding.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut e = Encoder::new();
        self.encode_into(&mut e);
        e.into_vec()
    }

    fn decode_from(d: &mut Decoder<'_>, depth: usize) -> Option<MetaValue> {
        if depth > MAX_DEPTH {
            return None;
        }
        Some(match d.peek_major().ok()? {
            0 | 1 => MetaValue::Int(d.i64().ok()?),
            2 => MetaValue::Bytes(d.bytes().ok()?.to_vec()),
            3 => MetaValue::Text(d.text().ok()?.to_string()),
            4 => {
                let n = d.array().ok()?;
                let mut v = Vec::with_capacity(n.min(256));
                for _ in 0..n {
                    v.push(Self::decode_from(d, depth + 1)?);
                }
                MetaValue::List(v)
            }
            7 => MetaValue::Bool(d.bool().ok()?),
            _ => return None,
        })
    }

    /// Strict decoding of one item; anything else (maps, null, floats, trailing bytes,
    /// non-canonical) is `None` (the field reads as absent).
    pub fn decode_bytes(b: &[u8]) -> Option<MetaValue> {
        // Canonical-form check through proto's generic decoder first.
        from_slice::<fsync_proto::codec::Raw>(b).ok()?;
        let mut d = Decoder::new(b);
        let v = Self::decode_from(&mut d, 0)?;
        d.finish().ok()?;
        Some(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// client.md C-3.5: every variant round-trips through deterministic CBOR.
    #[test]
    fn roundtrip() {
        for v in [
            MetaValue::Bool(true),
            MetaValue::Int(-5),
            MetaValue::Int(i64::MAX),
            MetaValue::Text("héllo".into()),
            MetaValue::Bytes(vec![0, 1, 2]),
            MetaValue::List(vec![MetaValue::Int(1), MetaValue::List(vec![])]),
        ] {
            assert_eq!(MetaValue::decode_bytes(&v.to_bytes()), Some(v));
        }
    }

    /// client.md C-3.5: anything else decodes as absent (maps, null, floats, non-canonical,
    /// trailing bytes).
    #[test]
    fn rejects_others() {
        assert_eq!(MetaValue::decode_bytes(&[0xa0]), None); // map
        assert_eq!(MetaValue::decode_bytes(&[0xf6]), None); // null
        assert_eq!(MetaValue::decode_bytes(&[0xf9, 0x3c, 0x00]), None); // float
        assert_eq!(MetaValue::decode_bytes(&[0x18, 0x01]), None); // non-shortest
        assert_eq!(MetaValue::decode_bytes(&[0x01, 0x01]), None); // trailing
        assert_eq!(MetaValue::decode_bytes(&[]), None);
    }
}
