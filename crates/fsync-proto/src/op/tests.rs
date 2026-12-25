use super::*;
use crate::codec::{DecodeError, keys_canonical};
use crate::json::{hex_decode, hex_encode};
use fsync_crypto::secret::SpaceEpochKey;

fn h32(s: &str) -> [u8; 32] {
    crate::json::hex_decode_fixed::<32>(s).unwrap()
}

pub(crate) fn e19_tombstone_plain() -> TombstonePlain {
    TombstonePlain {
        parents: vec![VersionId(h32(
            "7d28524c26bfef10f738364a643239943e31dc65d27c2e8055d43c544760b519",
        ))],
        version_id: VersionId(h32(
            "094694b3fede6e8d2212ffdf0c1a7e2b96a57570a6802ac421ca922c3f1db95b",
        )),
    }
}

pub(crate) fn e19_envelope(ct: Vec<u8>, node_tag: [u8; 32]) -> OpEnvelope {
    OpEnvelope {
        ct: Bytes(ct),
        epoch: 3,
        nonce: [0xcc; 24],
        plain: OpPlain::Tombstone(e19_tombstone_plain()),
        suite: 1,
        version: 1,
        node_tag: NodeTag(node_tag),
    }
}

pub(crate) fn e19_payload() -> (PayloadHeader, PayloadBody) {
    (
        PayloadHeader::tree(OpKind::Tombstone),
        PayloadBody::Tombstone(TombstoneBody {
            node_id: NodeId([0x99; 16]),
        }),
    )
}

/// encoding E-16.1: KEYS of op structures.
#[test]
fn keys_sorted() {
    for k in [
        OpEnvelope::KEYS,
        VersionPlain::KEYS,
        RewrapPlain::KEYS,
        TombstonePlain::KEYS,
        MovedPlain::KEYS,
        MountPlain::KEYS,
        ViewPlain::KEYS,
        SnapshotPlain::KEYS,
        ObjectionPlain::KEYS,
        PayloadHeader::KEYS,
        VersionBody::KEYS,
        RewrapBody::KEYS,
        TombstoneBody::KEYS,
        MovedBody::KEYS,
        MountBody::KEYS,
        ObjectionBody::KEYS,
        ViewBody::KEYS,
        SnapshotBody::KEYS,
    ] {
        assert!(keys_canonical(k), "{k:?}");
    }
}

/// encoding E-19.4: tombstone plain (89 B), payload plaintext and padding (240 B), op AD
/// (229 B).
#[test]
fn e19_4_tombstone() {
    let p = e19_tombstone_plain().to_cbor();
    assert_eq!(p.len(), 89);
    assert_eq!(
        hex_encode(&p),
        "a267706172656e74738158207d28524c26bfef10f738364a643239943e31dc65d27c2e8055d43c544760b5196a76657273696f6e5f69645820094694b3fede6e8d2212ffdf0c1a7e2b96a57570a6802ac421ca922c3f1db95b"
    );
    let (h, b) = e19_payload();
    assert_eq!(h.to_cbor().len(), 57);
    assert_eq!(b.to_cbor().len(), 26);
    let padded = pad_payload(&h, &b);
    assert_eq!(padded.len(), 240);
    assert_eq!(
        hex_encode(&padded[..83]),
        "a466646f635f6964f666656e67696e656a6673796e632d747265656c7061796c6f61645f74797065096e656e67696e655f76657273696f6e01a1676e6f64655f69645099999999999999999999999999999999"
    );
    assert!(padded[83..].iter().all(|&x| x == 0));
    let env = e19_envelope(vec![], [0x88; 32]);
    let ad = env.ad(&SpaceId([0xa5; 16]));
    assert_eq!(ad.len(), 229);
    assert_eq!(
        hex_encode(&ad),
        "6673796e63206f70207631a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a7646b696e64096565706f636803656e6f6e63655818cccccccccccccccccccccccccccccccccccccccccccccccc65706c61696e5859a267706172656e74738158207d28524c26bfef10f738364a643239943e31dc65d27c2e8055d43c544760b5196a76657273696f6e5f69645820094694b3fede6e8d2212ffdf0c1a7e2b96a57570a6802ac421ca922c3f1db95b657375697465016776657273696f6e01686e6f64655f74616758208888888888888888888888888888888888888888888888888888888888888888"
    );
    // the E-19.4 envelope with a 256-byte ct decodes (version_id recomputes)
    let full = e19_envelope(vec![0xab; 256], [0x88; 32]);
    assert_eq!(from_slice::<OpEnvelope>(&full.to_cbor()).unwrap(), full);
}

/// encoding E-19.11: SnapshotBody, 156 bytes; the old three-key form fails.
#[test]
fn e19_11_snapshot_body() {
    let mut fk = [0x0f; 73];
    fk[0] = 1;
    let s = SnapshotBody {
        seq: 1000,
        state: Hash32([0x44; 32]),
        fk_wrap: fk,
        node_id: NodeId([0x99; 16]),
    };
    let b = s.to_cbor();
    assert_eq!(b.len(), 156);
    assert_eq!(
        hex_encode(&b),
        "a4637365711903e86573746174655820444444444444444444444444444444444444444444444444444444444444444467666b5f777261705849010f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f0f676e6f64655f69645099999999999999999999999999999999"
    );
    let mut w = s.clone();
    w.node_id = NodeId([0; 16]);
    let wb = w.to_cbor();
    assert_eq!(&wb[..wb.len() - 16], &b[..b.len() - 16]);
    let mut e = Encoder::new();
    e.map(3);
    e.text("seq");
    e.u64(1000);
    e.text("fk_wrap");
    e.bytes(&fk);
    e.text("node_id");
    e.bytes(&[0x99; 16]);
    assert_eq!(
        from_slice::<SnapshotBody>(&e.into_vec()).err(),
        Some(DecodeError::MissingKey("state"))
    );
}

/// encoding E-9.4: minimal padding; readers accept longer zero padding but not non-zero.
#[test]
fn padding_rules() {
    assert_eq!(padding_for(87), 153);
    assert_eq!(padding_for(0), 240);
    assert_eq!(padding_for(240), 0);
    assert_eq!(padding_for(241), 255);
    for u in 0..2000 {
        let p = padding_for(u);
        assert_eq!((u + p + 16) % 256, 0);
        assert!(p < 256);
    }
    let (h, b) = e19_payload();
    let mut padded = pad_payload(&h, &b);
    assert_eq!(
        unpad_payload(&padded, OpKind::Tombstone).unwrap(),
        (h.clone(), b.clone())
    );
    padded.extend_from_slice(&[0; 256]);
    assert!(unpad_payload(&padded, OpKind::Tombstone).is_ok());
    let last = padded.len() - 1;
    padded[last] = 1;
    assert!(unpad_payload(&padded, OpKind::Tombstone).is_err());
    // wrong kind for the body
    assert!(unpad_payload(&pad_payload(&h, &b), OpKind::Moved).is_err());
}

/// encoding E-9.2 / E-9.3 L3 header rules.
#[test]
fn header_rules() {
    let (h, b) = e19_payload();
    let mut x = h.clone();
    x.payload_type = OpKind::Moved;
    assert!(check_header(&x, &b, OpKind::Tombstone).is_err());
    let mut x = h.clone();
    x.engine = "loro".into();
    assert!(check_header(&x, &b, OpKind::Tombstone).is_err());
    let mut x = h.clone();
    x.doc_id = Some(NodeId([1; 16]));
    assert!(check_header(&x, &b, OpKind::Tombstone).is_err());
    // doc payloads name their document
    let doc = PayloadBody::Doc(Bytes(vec![1, 2]));
    let dh = PayloadHeader {
        doc_id: None,
        engine: "loro".into(),
        payload_type: OpKind::Doc,
        engine_version: 1,
    };
    assert!(check_header(&dh, &doc, OpKind::Doc).is_err());
    let dh = PayloadHeader {
        doc_id: Some(NodeId([5; 16])),
        ..dh
    };
    assert!(check_header(&dh, &doc, OpKind::Doc).is_ok());
    // doc payloads use the loro engine (E-9.2)
    for engine in [TREE_ENGINE, "anything", ""] {
        let bad = PayloadHeader {
            engine: engine.into(),
            ..dh.clone()
        };
        assert!(check_header(&bad, &doc, OpKind::Doc).is_err(), "{engine}");
        let mut v = bad.to_cbor();
        v.extend(doc.to_cbor());
        v.resize(v.len() + padding_for(v.len()), 0);
        assert!(unpad_payload(&v, OpKind::Doc).is_err(), "{engine}");
    }
    // snapshots
    let snap = |node: [u8; 16]| {
        PayloadBody::Snapshot(SnapshotBody {
            seq: 1,
            state: Hash32([1; 32]),
            fk_wrap: [1; 73],
            node_id: NodeId(node),
        })
    };
    let sh = PayloadHeader::tree(OpKind::Snapshot);
    assert!(check_header(&sh, &snap([0; 16]), OpKind::Snapshot).is_ok());
    assert!(check_header(&sh, &snap([3; 16]), OpKind::Snapshot).is_err());
    let root = PayloadHeader {
        doc_id: Some(NodeId::default()),
        ..sh.clone()
    };
    assert!(check_header(&root, &snap([0; 16]), OpKind::Snapshot).is_ok());
    assert!(check_header(&root, &snap([3; 16]), OpKind::Snapshot).is_err());
    let dsh = PayloadHeader {
        doc_id: Some(NodeId([3; 16])),
        ..sh.clone()
    };
    assert!(check_header(&dsh, &snap([3; 16]), OpKind::Snapshot).is_ok());
    // engine version rule: no lower bound
    let mut v = PayloadHeader::tree(OpKind::Tree);
    assert!(v.takes_effect(1));
    v.engine_version = 2;
    assert!(!v.takes_effect(1));
    assert!(v.takes_effect(3));
}

fn env_of(plain: OpPlain, tag: [u8; 32]) -> OpEnvelope {
    OpEnvelope {
        ct: Bytes(vec![0; 256]),
        epoch: 0,
        nonce: [1; 24],
        plain,
        suite: 1,
        version: 1,
        node_tag: NodeTag(tag),
    }
}

/// encoding E-7 / E-8 / E-9.4 L1 envelope rules (E-19.9: len(ct) = 255).
#[test]
fn envelope_rules() {
    let ok = |e: &OpEnvelope| from_slice::<OpEnvelope>(&e.to_cbor());
    let base = e19_envelope(vec![0xab; 256], [0x88; 32]);
    for len in [0usize, 255, 257, 100] {
        let mut x = base.clone();
        x.ct = Bytes(vec![0; len]);
        assert!(ok(&x).is_err(), "ct len {len}");
    }
    let mut x = base.clone();
    x.ct = Bytes(vec![0; 512]);
    assert!(ok(&x).is_ok());
    let mut x = base.clone();
    x.version = 2;
    assert!(ok(&x).is_err());
    // version_id recomputation (E-8.2)
    let mut x = base.clone();
    x.node_tag = NodeTag([0x89; 32]);
    assert_eq!(
        ok(&x).err(),
        Some(DecodeError::Invalid(
            "version_id does not recompute (E-8.2)"
        ))
    );
    // a tombstone needs a head
    let mut tp = e19_tombstone_plain();
    tp.parents.clear();
    tp.version_id = ids::version_id(&NodeTag([0x88; 32]), &TOMBSTONE_MARKER, &[]);
    let x = env_of(OpPlain::Tombstone(tp), [0x88; 32]);
    assert!(ok(&x).is_err());
    // moved may have no parents
    let tag = NodeTag([0x88; 32]);
    let mp = MovedPlain {
        parents: vec![],
        version_id: ids::version_id(&tag, &MOVED_MARKER, &[]),
    };
    assert!(ok(&env_of(OpPlain::Moved(mp), tag.0)).is_ok());
    // unsorted parents
    let ps = vec![VersionId([2; 32]), VersionId([1; 32])];
    let vp = VersionPlain {
        version_id: ids::version_id(&tag, &[7; 32], &ps),
        parents: ps,
        edges_hash: EdgesHash([1; 32]),
        manifest_id: ManifestId([7; 32]),
    };
    assert!(ok(&env_of(OpPlain::Version(vp.clone()), tag.0)).is_err());
    let mut vp2 = vp.clone();
    vp2.parents.reverse();
    vp2.version_id = ids::version_id(&tag, &[7; 32], &vp2.parents);
    assert!(ok(&env_of(OpPlain::Version(vp2.clone()), tag.0)).is_ok());
    // node_tag rules of E-8.1
    assert!(ok(&env_of(OpPlain::Tree, [0; 32])).is_err());
    assert!(ok(&env_of(OpPlain::Tree, [1; 32])).is_ok());
    let view = ViewPlain {
        name_tag: Hash32([1; 32]),
        edges_hash: EdgesHash([1; 32]),
        manifest_id: ManifestId([1; 32]),
    };
    assert!(ok(&env_of(OpPlain::View(view.clone()), [1; 32])).is_err());
    assert!(ok(&env_of(OpPlain::View(view), [0; 32])).is_ok());
    let obj = OpPlain::Objection(ObjectionPlain { checkpoint_n: 4 });
    assert!(ok(&env_of(obj, [0; 32])).is_ok());
    let snap = SnapshotPlain {
        edges_hash: EdgesHash([1; 32]),
        manifest_id: ManifestId([1; 32]),
    };
    assert!(ok(&env_of(OpPlain::Snapshot(snap.clone()), [0; 32])).is_ok());
    assert!(ok(&env_of(OpPlain::Snapshot(snap), [3; 32])).is_ok());
    // plain must be empty for meta/tree/doc, and decode as the kind's plain otherwise
    let mut e = Encoder::new();
    e.map(8);
    e.text("ct");
    e.bytes(&[0; 256]);
    e.text("kind");
    e.u64(4);
    e.text("epoch");
    e.u64(0);
    e.text("nonce");
    e.bytes(&[1; 24]);
    e.text("plain");
    e.bytes(&[0xf6]);
    e.text("suite");
    e.u64(1);
    e.text("version");
    e.u64(1);
    e.text("node_tag");
    e.bytes(&[1; 32]);
    assert!(from_slice::<OpEnvelope>(&e.into_vec()).is_err());
    // unknown kind
    let mut b = env_of(OpPlain::Tree, [1; 32]).to_cbor();
    let pos = b
        .windows(5)
        .position(|w| w == [0x64, b'k', b'i', b'n', b'd'])
        .unwrap();
    b[pos + 5] = 12;
    assert!(from_slice::<OpEnvelope>(&b).is_err());
    // every kind round-trips
    for p in [
        OpPlain::Version(vp2),
        OpPlain::Rewrap(RewrapPlain {
            version_id: VersionId([1; 32]),
        }),
        OpPlain::Meta,
        OpPlain::Doc,
        OpPlain::Mount(MountPlain {
            child_space: SpaceId([4; 16]),
        }),
    ] {
        let x = env_of(p, tag.0);
        assert_eq!(ok(&x).unwrap(), x);
    }
}

/// encoding E-16.3 seal_op / open_op (crypto.md C-15): AD binds space and every envelope
/// field; failures are L3.
#[test]
fn seal_open() {
    let sek = SpaceEpochKey::from_bytes([7; 32]);
    let k = sek.op_key();
    let space = SpaceId([0xa5; 16]);
    let (h, b) = e19_payload();
    let tp = e19_tombstone_plain();
    let fields = EnvelopeFields {
        epoch: 3,
        plain: OpPlain::Tombstone(tp.clone()),
        suite: 1,
        version: 1,
        node_tag: NodeTag([0x88; 32]),
    };
    let env = seal_op(&k, &space, fields.clone(), &h, &b).unwrap();
    let clear = PayloadCodec::Plaintext
        .encode(&space, fields.clone(), &h, &b)
        .unwrap();
    let clear: OpEnvelope = from_slice(&clear.to_cbor()).unwrap();
    assert_eq!(clear.ct.len(), env.ct.len());
    assert_eq!(decode_plaintext_op(&clear).unwrap(), (h.clone(), b.clone()));
    assert!(decode_plaintext_op(&env).is_err());
    assert!(open_op(&k, &space, &clear).is_err());
    let mut overlong = clear.clone();
    overlong.ct.0.extend([0; PAD_BLOCK]);
    assert!(decode_plaintext_op(&overlong).is_err());
    let mut invalid = clear;
    invalid.nonce[0] = 1;
    assert!(decode_plaintext_op(&invalid).is_err());
    assert_eq!(env.ct.len(), 256);
    let rt: OpEnvelope = from_slice(&env.to_cbor()).unwrap();
    assert_eq!(open_op(&k, &space, &rt).unwrap(), (h.clone(), b.clone()));
    assert!(matches!(
        open_op(&k, &SpaceId([1; 16]), &env),
        Err(OpenError::Aead(_))
    ));
    let mut t = env.clone();
    t.epoch = 4;
    assert!(matches!(open_op(&k, &space, &t), Err(OpenError::Aead(_))));
    let mut t = env.clone();
    t.nonce[0] ^= 1;
    assert!(open_op(&k, &space, &t).is_err());
    let other = SpaceEpochKey::from_bytes([8; 32]).op_key();
    assert!(open_op(&other, &space, &env).is_err());
    // kind mismatch at seal time
    let mut f2 = fields.clone();
    f2.plain = OpPlain::Tree;
    assert_eq!(
        seal_op(&k, &space, f2, &h, &b).unwrap_err(),
        SealError::KindMismatch
    );
    // deterministic with a fixed nonce
    let a1 = seal_op_with_nonce(&k, &space, fields.clone(), &h, &b, [0xcc; 24]).unwrap();
    let a2 = seal_op_with_nonce(&k, &space, fields, &h, &b, [0xcc; 24]).unwrap();
    assert_eq!(a1, a2);
    // a payload whose header names another kind is an L3 failure
    let mut bad_h = h.clone();
    bad_h.payload_type = OpKind::Moved;
    let padded = {
        let mut v = bad_h.to_cbor();
        v.extend(b.to_cbor());
        let p = padding_for(v.len());
        v.resize(v.len() + p, 0);
        v
    };
    let mut env2 = e19_envelope(vec![], [0x88; 32]);
    env2.ct = Bytes(aead::seal(&k, &env2.nonce, &env2.ad(&space), &padded));
    assert!(matches!(
        open_op(&k, &space, &env2),
        Err(OpenError::Payload(_))
    ));
    // rewrap body must name plain.version_id
    let rp = RewrapPlain {
        version_id: VersionId([1; 32]),
    };
    let rb = PayloadBody::Rewrap(RewrapBody {
        fk_wrap: [1; 73],
        node_id: NodeId([2; 16]),
        version_id: VersionId([2; 32]),
    });
    let env3 = seal_op(
        &k,
        &space,
        EnvelopeFields {
            epoch: 0,
            plain: OpPlain::Rewrap(rp),
            suite: 1,
            version: 1,
            node_tag: NodeTag([2; 32]),
        },
        &PayloadHeader::tree(OpKind::Rewrap),
        &rb,
    )
    .unwrap();
    assert!(matches!(
        open_op(&k, &space, &env3),
        Err(OpenError::Payload(_))
    ));
    // objection body must name plain.checkpoint_n (Implementation note proto-2)
    let objection = |plain_n: u32, body_n: u32| {
        seal_op(
            &k,
            &space,
            EnvelopeFields {
                epoch: 0,
                plain: OpPlain::Objection(ObjectionPlain {
                    checkpoint_n: plain_n,
                }),
                suite: 1,
                version: 1,
                node_tag: NodeTag([0; 32]),
            },
            &PayloadHeader::tree(OpKind::Objection),
            &PayloadBody::Objection(ObjectionBody {
                reason: "bad checkpoint".into(),
                checkpoint_n: body_n,
            }),
        )
        .unwrap()
    };
    assert!(open_op(&k, &space, &objection(4, 4)).is_ok());
    assert!(matches!(
        open_op(&k, &space, &objection(4, 5)),
        Err(OpenError::Payload(_))
    ));
}

/// encoding E-9.3 node-tag rule (L3) with crypto's SpaceTagKey::node_tag.
#[test]
fn node_tag_rule() {
    let stk = fsync_crypto::secret::SpaceTagKey::from_bytes([3; 32]);
    let node = NodeId([0x99; 16]);
    let tag = stk.node_tag(&node.0);
    let (h, b) = e19_payload();
    let env = e19_envelope(vec![], tag);
    assert!(check_node_tag(&env, &h, &b, &stk));
    let env = e19_envelope(vec![], [0x88; 32]);
    assert!(!check_node_tag(&env, &h, &b, &stk));
    let doc = PayloadBody::Doc(Bytes(vec![]));
    let dh = PayloadHeader {
        doc_id: Some(node),
        engine: "loro".into(),
        payload_type: OpKind::Doc,
        engine_version: 1,
    };
    assert!(check_node_tag(&e19_envelope(vec![], tag), &dh, &doc, &stk));
    let ws = PayloadBody::Snapshot(SnapshotBody {
        seq: 0,
        state: Hash32([0; 32]),
        fk_wrap: [1; 73],
        node_id: NodeId([0; 16]),
    });
    let sh = PayloadHeader::tree(OpKind::Snapshot);
    assert!(check_node_tag(
        &e19_envelope(vec![], [0; 32]),
        &sh,
        &ws,
        &stk
    ));
    assert!(!check_node_tag(&e19_envelope(vec![], tag), &sh, &ws, &stk));
    assert!(matches!(
        file_key_ad(&SpaceId([1; 16]), 2, &VersionId([3; 32])),
        SymWrapAd::FileKey { epoch: 2, .. }
    ));
    let _ = hex_decode("00");
}
