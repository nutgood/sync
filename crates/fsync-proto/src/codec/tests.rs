use super::*;

fn hex(s: &str) -> Vec<u8> {
    crate::json::hex_decode(&s.replace(' ', "")).expect("hex")
}

/// Test-only generic item used for the round-trip property (E-2.7 fuzz target
/// `codec_roundtrip`).
#[derive(Debug, Clone, PartialEq)]
enum Value {
    U(u64),
    N(i64),
    B(Vec<u8>),
    T(String),
    A(Vec<Value>),
    M(Vec<(Value, Value)>),
    Bool(bool),
    Null,
}

impl Decode for Value {
    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        let start = d.clone();
        // validate the whole item first (depth, key order)
        d.clone().skip()?;
        let mut d2 = start;
        let v = match d2.peek_major()? {
            0 => Value::U(d2.u64()?),
            1 => Value::N(d2.i64()?),
            2 => Value::B(d2.bytes()?.to_vec()),
            3 => Value::T(d2.text()?.to_string()),
            4 => {
                let n = d2.array()?;
                let mut v = Vec::new();
                for _ in 0..n {
                    v.push(Value::decode(&mut d2)?);
                }
                Value::A(v)
            }
            5 => {
                let mut v = Vec::new();
                let mut it = d2.map_entries()?;
                while let Some(r) = it.next_typed::<Value, Value>() {
                    v.push(r?);
                }
                Value::M(v)
            }
            _ => {
                if d2.peek_null()? {
                    d2.null()?;
                    Value::Null
                } else {
                    Value::Bool(d2.bool()?)
                }
            }
        };
        *d = d2;
        Ok(v)
    }
}

impl Encode for Value {
    fn encode(&self, e: &mut Encoder) {
        match self {
            Value::U(v) => e.u64(*v),
            Value::N(v) => e.i64(*v),
            Value::B(v) => e.bytes(v),
            Value::T(v) => e.text(v),
            Value::A(v) => v.encode(e),
            Value::M(v) => {
                e.map(v.len());
                for (k, x) in v {
                    k.encode(e);
                    x.encode(e);
                }
            }
            Value::Bool(b) => e.bool(*b),
            Value::Null => e.null(),
        }
    }
}

/// encoding E-2.3 rule 1: shortest heads at every boundary, both directions.
#[test]
fn shortest_heads() {
    let cases: &[(u64, &str)] = &[
        (0, "00"),
        (23, "17"),
        (24, "1818"),
        (255, "18ff"),
        (256, "190100"),
        (65535, "19ffff"),
        (65536, "1a00010000"),
        (u32::MAX as u64, "1affffffff"),
        (1 << 32, "1b0000000100000000"),
        (u64::MAX, "1bffffffffffffffff"),
    ];
    for (v, h) in cases {
        assert_eq!(v.to_cbor(), hex(h), "{v}");
        assert_eq!(from_slice::<u64>(&hex(h)).unwrap(), *v);
    }
    // non-shortest forms are rejected (E-19.9: `18 05` for 5)
    for h in [
        "1805",
        "190005",
        "19 00ff",
        "1a0000ffff",
        "1b00000000ffffffff",
    ] {
        let b = hex(&h.replace(' ', ""));
        assert_eq!(
            from_slice::<u64>(&b),
            Err(DecodeError::NonCanonicalHead),
            "{h}"
        );
    }
}

/// encoding E-2.2: negative integers only in -2^63..-1.
#[test]
fn negative_ints() {
    assert_eq!((-1i64).to_cbor(), hex("20"));
    assert_eq!((-25i64).to_cbor(), hex("3818"));
    assert_eq!(i64::MIN.to_cbor(), hex("3b7fffffffffffffff"));
    assert_eq!(
        from_slice::<i64>(&hex("3b7fffffffffffffff")).unwrap(),
        i64::MIN
    );
    assert_eq!(
        from_slice::<i64>(&hex("3b8000000000000000")),
        Err(DecodeError::OutOfRange)
    );
    assert_eq!(
        from_slice::<i64>(&hex("1b8000000000000000")),
        Err(DecodeError::OutOfRange)
    );
    // a uint field rejects a negative integer
    assert!(matches!(
        from_slice::<u64>(&hex("20")),
        Err(DecodeError::UnexpectedType { .. })
    ));
    // generic skip rejects out-of-range negatives too
    assert_eq!(
        Raw::from_bytes(&hex("3b8000000000000000")),
        Err(DecodeError::OutOfRange)
    );
}

/// encoding E-2.6: u8/u32 ranges.
#[test]
fn ranges() {
    assert_eq!(
        from_slice::<u8>(&hex("190100")),
        Err(DecodeError::OutOfRange)
    );
    assert_eq!(
        from_slice::<u32>(&hex("1b0000000100000000")),
        Err(DecodeError::OutOfRange)
    );
    assert_eq!(from_slice::<u32>(&hex("1affffffff")).unwrap(), u32::MAX);
}

/// encoding E-2.2 / E-19.9: forbidden items: tags, floats, undefined, simple values,
/// indefinite lengths, reserved info 28-30, break.
#[test]
fn forbidden_items() {
    for h in [
        "c0",
        "c074",
        "f90000",
        "fa00000000",
        "fb0000000000000000",
        "f7",
        "f0",
        "f820",
        "9f01ff",
        "bfff",
        "5f4100ff",
        "7f6100ff",
        "1c",
        "1d",
        "1e",
        "ff",
        "3f",
    ] {
        let r = Raw::from_bytes(&hex(h));
        assert!(
            matches!(r, Err(DecodeError::Forbidden { .. })),
            "{h}: {r:?}"
        );
    }
    assert!(matches!(
        from_slice::<Vec<u64>>(&hex("9f01ff")),
        Err(DecodeError::Forbidden { major: 4, info: 31 })
    ));
}

/// encoding E-2.3 rule 4: invalid UTF-8 text rejected (E-19.9 `62 c3 28`).
#[test]
fn invalid_utf8() {
    assert_eq!(
        from_slice::<String>(&hex("62c328")),
        Err(DecodeError::InvalidUtf8)
    );
    assert_eq!(
        Raw::from_bytes(&hex("62c328")),
        Err(DecodeError::InvalidUtf8)
    );
    assert_eq!(from_slice::<String>(&hex("62c3a9")).unwrap(), "é");
}

/// encoding E-2.3 rule 5: trailing bytes after the top-level item.
#[test]
fn trailing_bytes() {
    assert_eq!(
        from_slice::<u64>(&hex("0101")),
        Err(DecodeError::TrailingBytes)
    );
    assert_eq!(from_slice::<u64>(&hex("")), Err(DecodeError::Truncated));
}

/// encoding E-2.3 rule 6: embedded items contain exactly one item.
#[test]
fn embedded_exactly_one() {
    let mut e = Encoder::new();
    e.embedded(&5u64);
    let b = e.into_vec();
    assert_eq!(b, hex("4105"));
    let mut d = Decoder::new(&b);
    assert_eq!(d.embedded::<u64>().unwrap(), 5);
    let bad = hex("420505");
    let mut d = Decoder::new(&bad);
    assert_eq!(d.embedded::<u64>(), Err(DecodeError::TrailingBytes));
}

/// encoding E-2.6: fixed sizes (E-19.9: `bstr .size 32` of 31 bytes).
#[test]
fn fixed_sizes() {
    let mut b = vec![0x58, 31];
    b.extend_from_slice(&[0u8; 31]);
    assert_eq!(
        from_slice::<[u8; 32]>(&b),
        Err(DecodeError::WrongLength {
            expected: 32,
            got: 31
        })
    );
    let v = [7u8; 32];
    assert_eq!(from_slice::<[u8; 32]>(&v.to_cbor()).unwrap(), v);
}

/// encoding E-2.7: counts larger than the remaining input are rejected before allocating.
#[test]
fn huge_counts_rejected() {
    for h in [
        "9bffffffffffffffff",
        "bbffffffffffffffff",
        "5bffffffffffffffff",
        "9a00010000",
        "a2",
    ] {
        let r = Raw::from_bytes(&hex(h));
        assert_eq!(r, Err(DecodeError::Truncated), "{h}");
    }
    assert_eq!(
        from_slice::<Vec<u8>>(&hex("9a00010000")),
        Err(DecodeError::Truncated)
    );
}

/// encoding E-2.7: nesting depth 32.
#[test]
fn depth_limit() {
    let mut ok = vec![0x81u8; 31];
    ok.push(0x00);
    assert!(Raw::from_bytes(&ok).is_ok());
    let mut deep = vec![0x81u8; 32];
    deep.push(0x00);
    assert_eq!(Raw::from_bytes(&deep), Err(DecodeError::TooDeep));
    // 10_000 levels never overflow the stack
    let mut very = vec![0x81u8; 10_000];
    very.push(0);
    assert_eq!(Raw::from_bytes(&very), Err(DecodeError::TooDeep));
}

/// encoding E-2.3 rule 3: canonical key order and no duplicates, even in skipped maps
/// (E-19.9 keys out of order, duplicate key).
#[test]
fn key_order_generic() {
    // {"seq": 1, "head": 2} canonical
    assert!(Raw::from_bytes(&hex("a263736571016468656164 02".replace(' ', "").as_str())).is_ok());
    // reversed
    assert_eq!(
        Raw::from_bytes(&hex("a2646865616402636573710 1".replace(' ', "").as_str())),
        Err(DecodeError::KeyOrder)
    );
    // duplicate
    assert_eq!(
        Raw::from_bytes(&hex("a2636173710163617371 02".replace(' ', "").as_str())),
        Err(DecodeError::KeyOrder)
    );
}

struct Two {
    seq: u64,
    head: Option<u64>,
}
impl Decode for Two {
    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        let mut m = MapDecoder::strict(d)?;
        let seq = m.req("seq")?;
        let head = m.opt("head")?;
        m.finish()?;
        Ok(Two { seq, head })
    }
}
struct TwoLenient {
    seq: u64,
}
impl Decode for TwoLenient {
    fn decode(d: &mut Decoder<'_>) -> Result<Self> {
        let mut m = MapDecoder::lenient(d)?;
        let seq = m.req("seq")?;
        m.finish()?;
        Ok(TwoLenient { seq })
    }
}

/// encoding E-16.1 MapDecoder: missing keys, unknown keys (strict vs lenient), order.
#[test]
fn map_decoder_rules() {
    let t: Two = from_slice(&hex("a26373657101646865616402")).unwrap();
    assert_eq!((t.seq, t.head), (1, Some(2)));
    let t: Two = from_slice(&hex("a16373657101")).unwrap();
    assert_eq!(t.head, None);
    assert_eq!(
        from_slice::<Two>(&hex("a164686561640 2".replace(' ', "").as_str())).err(),
        Some(DecodeError::MissingKey("seq"))
    );
    // unknown key "ab" (shorter, sorts first) in strict map
    assert_eq!(
        from_slice::<Two>(&hex("a2626162006373657101")).err(),
        Some(DecodeError::UnknownKey("ab".into()))
    );
    // unknown trailing key "zzzzz"
    assert_eq!(
        from_slice::<Two>(&hex("a263736571016 57a7a7a7a7a00"
            .replace(' ', "")
            .as_str()))
        .err(),
        Some(DecodeError::UnknownKey("zzzzz".into()))
    );
    // lenient skips both but keeps order rules
    let l: TwoLenient = from_slice(&hex("a3626162006373657101657a7a7a7a7a00")).unwrap();
    assert_eq!(l.seq, 1);
    // out of order: rejected (as a missing key here, since "seq" is requested first)
    assert!(from_slice::<TwoLenient>(&hex("a2657a7a7a7a7a006373657101")).is_err());
    // an out-of-order optional key is caught by finish()
    assert_eq!(
        from_slice::<Two>(&hex("a2646865616402636573710 1".replace(' ', "").as_str())).err(),
        Some(DecodeError::MissingKey("seq"))
    );
    struct OptOnly(Option<u64>, Option<u64>);
    impl Decode for OptOnly {
        fn decode(d: &mut Decoder<'_>) -> Result<Self> {
            let mut m = MapDecoder::lenient(d)?;
            let a = m.opt("seq")?;
            let b = m.opt("head")?;
            m.finish()?;
            Ok(OptOnly(a, b))
        }
    }
    assert_eq!(
        from_slice::<OptOnly>(&hex("a26468656164026373657101")).err(),
        Some(DecodeError::KeyOrder)
    );
    let o: OptOnly = from_slice(&hex("a26373657101646865616402")).unwrap();
    assert_eq!((o.0, o.1), (Some(1), Some(2)));
    // integer keys
    struct I(u64, Option<u64>);
    impl Decode for I {
        fn decode(d: &mut Decoder<'_>) -> Result<Self> {
            let mut m = MapDecoder::strict(d)?;
            let a = m.req_int(0)?;
            let b = m.opt_int(7)?;
            m.finish()?;
            Ok(I(a, b))
        }
    }
    let i: I = from_slice(&hex("a200010702")).unwrap();
    assert_eq!((i.0, i.1), (1, Some(2)));
    assert!(from_slice::<I>(&hex("a207020001")).is_err());
    assert_eq!(
        from_slice::<I>(&hex("a200010802")).err(),
        Some(DecodeError::UnknownKey("8".into()))
    );
}

/// encoding E-16.1 map_entries / encode_map_sorted: dynamic keys sorted bytewise.
#[test]
fn dynamic_maps() {
    let mut e = Encoder::new();
    encode_map_sorted(
        &mut e,
        vec![
            ("bb".to_string().to_cbor(), 2u32.to_cbor()),
            ("a".to_string().to_cbor(), 1u32.to_cbor()),
            ("ab".to_string().to_cbor(), 3u32.to_cbor()),
        ],
    );
    let b = e.into_vec();
    let mut d = Decoder::new(&b);
    let mut it = d.map_entries().unwrap();
    let mut got = Vec::new();
    while let Some(r) = it.next_typed::<String, u32>() {
        got.push(r.unwrap());
    }
    assert_eq!(
        got,
        vec![("a".into(), 1), ("ab".into(), 3), ("bb".into(), 2)]
    );
    // out-of-order dynamic map
    let bad = hex("a2626262016161 02".replace(' ', "").as_str());
    let mut d = Decoder::new(&bad);
    let mut it = d.map_entries().unwrap();
    assert!(it.next_typed::<String, u32>().unwrap().is_ok());
    assert_eq!(
        it.next_typed::<String, u32>().unwrap().err(),
        Some(DecodeError::KeyOrder)
    );
    // finish() requires exhaustion
    let mut d = Decoder::new(&b);
    let it = d.map_entries().unwrap();
    assert_eq!(it.finish(), Err(DecodeError::TrailingBytes));
}

/// encoding E-14.1: CBOR sequences.
#[test]
fn sequences() {
    let b = to_seq(&[1u64, 2, 300]);
    let v: Vec<u64> = from_seq::<u64>(&b).collect::<Result<_>>().unwrap();
    assert_eq!(v, vec![1, 2, 300]);
    assert_eq!(split_seq(&b).unwrap().len(), 3);
    let mut bad = b.clone();
    bad.push(0x18);
    let r: Vec<Result<u64>> = from_seq::<u64>(&bad).collect();
    assert_eq!(r.len(), 4);
    assert!(r[3].is_err());
}

/// encoding E-2.7: decoders never panic; every accepted input re-encodes to itself.
#[test]
fn roundtrip_property() {
    // deterministic xorshift over many random short inputs
    let mut s: u64 = 0x9e3779b97f4a7c15;
    let mut accepted = 0;
    for _ in 0..200_000 {
        s ^= s << 13;
        s ^= s >> 7;
        s ^= s << 17;
        let len = (s % 12) as usize;
        let mut buf = Vec::with_capacity(len);
        let mut t = s;
        for _ in 0..len {
            t = t
                .wrapping_mul(6364136223846793005)
                .wrapping_add(1442695040888963407);
            buf.push((t >> 56) as u8);
        }
        if let Ok(v) = from_slice::<Value>(&buf) {
            accepted += 1;
            assert_eq!(v.to_cbor(), buf, "{buf:02x?}");
        }
        let _ = from_slice::<Two>(&buf);
        let _ = from_slice::<Vec<String>>(&buf);
    }
    assert!(accepted > 1000);
}

/// encoding E-2.2: bool and null.
#[test]
fn simple_values() {
    assert_eq!(true.to_cbor(), hex("f5"));
    assert!(!from_slice::<bool>(&hex("f4")).unwrap());
    assert!(from_slice::<bool>(&hex("f6")).is_err());
    assert_eq!(from_slice::<Option<u64>>(&hex("f6")).unwrap(), None);
    assert_eq!(None::<u64>.to_cbor(), hex("f6"));
    assert!(matches!(
        from_slice::<bool>(&hex("f7")),
        Err(DecodeError::Forbidden { .. })
    ));
}

/// encoding E-16.1: KEYS helpers.
#[test]
fn keys_helpers() {
    assert!(keys_canonical(&["n", "sig", "body", "kind", "prev"]));
    assert!(!keys_canonical(&["sig", "n"]));
    assert!(int_keys_canonical(&[0, 1, 5]));
    assert!(!int_keys_canonical(&[1, 1]));
}
