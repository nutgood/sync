use super::*;
use crate::codec::keys_canonical;
use crate::json::{hex_decode, hex_encode};
use crate::testutil::*;

fn checkpoint() -> CheckpointBody {
    CheckpointBody {
        seq: 1000,
        head: Head([0x11; 32]),
        edges_hash: EdgesHash([0x33; 32]),
        state_hash: Hash32([0x44; 32]),
        manifest_id: ManifestId([0x22; 32]),
    }
}

pub(crate) fn e19_2_entry() -> KeyringEntry {
    KeyringEntry {
        n: 7,
        sig: Bytes(vec![0xee; 4]),
        body: KeyringBody::Checkpoint(checkpoint()),
        prev: Hash32([0x55; 32]),
        suite: 1,
        log_seq: 1000,
        log_head: Head([0x11; 32]),
        space_id: SpaceId([0xa5; 16]),
        device_id: DeviceId([0x77; 16]),
        account_id: AccountId([0x66; 32]),
    }
}

/// The E-19.2 entry with a suite-1 placeholder signature (decodable).
pub(crate) fn e19_2_entry_suite1() -> KeyringEntry {
    let mut e = e19_2_entry();
    e.sig = Bytes(vec![1, 0xee, 0xee, 0xee]);
    e
}

/// encoding E-16.1: every keyring structure's KEYS are canonical.
#[test]
fn keys_sorted() {
    for k in [
        KeyringEntry::KEYS,
        LinkKeys::KEYS,
        MemberRecord::KEYS,
        MemberWrap::KEYS,
        GenesisBody::KEYS,
        InviteCreate::KEYS,
        KeyWrap::KEYS,
        ParentWrap::KEYS,
        EpochBody::KEYS,
        AccountKeyBody::KEYS,
        PolicyBody::KEYS,
        CheckpointBody::KEYS,
        &["op", "wraps", "record", "invite_id"][..],
        &["box", "type", "wraps", "parent_wrap"][..],
    ] {
        assert!(keys_canonical(k), "{k:?}");
    }
}

/// encoding E-19.1: CheckpointBody, fully annotated, 183 bytes.
#[test]
fn e19_1_checkpoint_body() {
    let b = checkpoint().to_cbor();
    assert_eq!(b.len(), 183);
    assert_eq!(
        hex_encode(&b),
        "a5637365711903e86468656164582011111111111111111111111111111111111111111111111111111111111111116a65646765735f68617368582033333333333333333333333333333333333333333333333333333333333333336a73746174655f68617368582044444444444444444444444444444444444444444444444444444444444444446b6d616e69666573745f696458202222222222222222222222222222222222222222222222222222222222222222"
    );
    assert_eq!(from_slice::<CheckpointBody>(&b).unwrap(), checkpoint());
}

/// encoding E-19.2: checkpoint KeyringEntry signing input (414 B), entry layout (407 B)
/// and keyring_entry_hash.
#[test]
fn e19_2_entry_signing_input_and_hash() {
    let e = e19_2_entry();
    let si = e.signing_input();
    assert_eq!(si.len(), 414);
    assert_eq!(
        hex_encode(&si),
        "6673796e63206b657972696e67207631aa616e0764626f647958b7a5637365711903e86468656164582011111111111111111111111111111111111111111111111111111111111111116a65646765735f68617368582033333333333333333333333333333333333333333333333333333333333333336a73746174655f68617368582044444444444444444444444444444444444444444444444444444444444444446b6d616e69666573745f696458202222222222222222222222222222222222222222222222222222222222222222646b696e640764707265765820555555555555555555555555555555555555555555555555555555555555555565737569746501676c6f675f7365711903e8686c6f675f68656164582011111111111111111111111111111111111111111111111111111111111111116873706163655f696450a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5a5696465766963655f696450777777777777777777777777777777776a6163636f756e745f696458206666666666666666666666666666666666666666666666666666666666666666"
    );
    let b = e.to_cbor();
    assert_eq!(b.len(), 407);
    assert_eq!(
        &b[..13],
        &hex_decode("ab616e0763736967 44eeeeeeee".replace(' ', "").as_str()).unwrap()[..]
    );
    assert_eq!(&b[13..], &si[16 + 4..]);
    assert_eq!(
        hex_encode(&e.hash().0),
        "22d7db9b4a373c981ba17a638e92271399843cee941244845b66093ef6af59a5"
    );
    // the placeholder signature does not satisfy the suite rule (its first byte is 0xee),
    // so the layout entry is not decodable; with a suite-1 placeholder it is.
    assert!(from_slice::<KeyringEntry>(&b).is_err());
    let mut ok = e.clone();
    ok.sig = Bytes(vec![1, 0xee, 0xee, 0xee]);
    assert_eq!(from_slice::<KeyringEntry>(&ok.to_cbor()).unwrap(), ok);
}

fn person_record(m: u8, role: Role) -> MemberRecord {
    MemberRecord {
        kind: MemberKind::Person,
        link: None,
        role,
        key_id: KeyId([m; 32]),
        member: MemberId([m; 32]),
        expires: None,
        key_gen: 0,
        chain_len: 1,
        inherited: false,
        byte_limit: None,
        first_epoch: 0,
        checkpointer: role.is_admin(),
    }
}

fn reject(r: &MemberRecord) -> bool {
    from_slice::<MemberRecord>(&r.to_cbor()).is_err()
}

/// encoding E-6.2 L1 MemberRecord rules.
#[test]
fn member_record_rules() {
    let ok = person_record(1, Role::Admin);
    assert!(!reject(&ok));
    let mut r = ok.clone();
    r.checkpointer = false;
    assert!(reject(&r), "admins hold the checkpoint role");
    let mut r = person_record(1, Role::Owner);
    r.kind = MemberKind::Machine;
    r.expires = Some(1);
    assert!(reject(&r), "owner must be a person");
    let mut r = person_record(1, Role::Writer);
    r.kind = MemberKind::Machine;
    assert!(reject(&r), "machine needs expires");
    r.expires = Some(5);
    assert!(!reject(&r));
    r.checkpointer = true;
    assert!(!reject(&r), "a machine writer can sign checkpoints");
    r.role = Role::Reader;
    assert!(reject(&r), "a reader cannot sign checkpoints");
    let mut r = person_record(1, Role::Writer);
    r.inherited = true;
    r.first_epoch = 3;
    assert!(reject(&r), "inherited => first_epoch 0 (E-17 issue 37)");
    r.first_epoch = 0;
    assert!(!reject(&r));
    // links
    let kp = kem_public(9);
    let lid = ids::link_id(&kp);
    let link = MemberRecord {
        kind: MemberKind::Link,
        link: Some(LinkKeys {
            kem_public: kp.clone(),
            sig_public: None,
            bearer_hash: Hash32([3; 32]),
        }),
        role: Role::Reader,
        key_id: KeyId(lid.0),
        member: lid,
        expires: None,
        key_gen: 0,
        chain_len: 0,
        inherited: false,
        byte_limit: None,
        first_epoch: 0,
        checkpointer: false,
    };
    assert!(!reject(&link));
    let mut r = link.clone();
    r.inherited = true;
    assert!(reject(&r), "links are never inherited (E-17 issue 42)");
    let mut r = link.clone();
    r.member = MemberId([1; 32]);
    assert!(reject(&r));
    let mut r = link.clone();
    r.chain_len = 1;
    assert!(reject(&r));
    let mut r = link.clone();
    r.link = None;
    assert!(reject(&r));
    let mut r = person_record(1, Role::Reader);
    r.link = link.link.clone();
    assert!(reject(&r));
}

/// encoding E-6.6 namespace syntax.
#[test]
fn namespaces() {
    for ok in [
        "org.example.music",
        "a.b",
        "x-1.y2",
        &format!("{}.b", "a".repeat(63)),
    ] {
        assert!(namespace_valid(ok), "{ok}");
    }
    for bad in [
        "",
        "org",
        "Org.fsync",
        "org..fsync",
        ".org.fsync",
        "org.fsync.",
        "-a.b",
        "a-.b",
        "a_b.c",
        "a.b c",
        &format!("{}.b", "a".repeat(64)),
        &format!("{}.bb", "a.".repeat(126)),
    ] {
        assert!(!namespace_valid(bad), "{bad}");
    }
}

/// encoding E-6.3 / E-6.4 L1: genesis members sorted, one owner, parent ⇔ inherited.
#[test]
fn genesis_rules() {
    let g = GenesisBody {
        confidentiality: crate::Confidentiality::E2ee,
        parent: None,
        members: vec![person_record(1, Role::Owner), person_record(2, Role::Admin)],
        min_suite: 1,
        namespace: "org.example.app".into(),
        mount_public: kem_public(1),
    };
    assert_eq!(from_slice::<GenesisBody>(&g.to_cbor()).unwrap(), g);
    let mut x = g.clone();
    x.members.reverse();
    assert!(from_slice::<GenesisBody>(&x.to_cbor()).is_err());
    let mut x = g.clone();
    x.members[1].role = Role::Owner;
    assert!(from_slice::<GenesisBody>(&x.to_cbor()).is_err());
    let mut x = g.clone();
    x.members[0].role = Role::Admin;
    assert!(from_slice::<GenesisBody>(&x.to_cbor()).is_err());
    let mut x = g.clone();
    x.parent = Some(SpaceId([1; 16]));
    assert!(
        from_slice::<GenesisBody>(&x.to_cbor()).is_err(),
        "parent ⇒ all inherited"
    );
    for m in &mut x.members {
        m.inherited = true;
    }
    assert!(from_slice::<GenesisBody>(&x.to_cbor()).is_ok());
    let mut x = g.clone();
    x.namespace = "bad".into();
    assert!(from_slice::<GenesisBody>(&x.to_cbor()).is_err());
    let mut x = g.clone();
    x.members.clear();
    assert!(from_slice::<GenesisBody>(&x.to_cbor()).is_err());
}

/// encoding E-6.3: invite, member, epoch, history, policy bodies.
#[test]
fn bodies() {
    let c = InviteBody::Create(InviteCreate {
        role: Role::Writer,
        email: "a@b.org".into(),
        secret: None,
        expires: 100,
        invite_id: InviteId([1; 16]),
        with_history: true,
    });
    assert_eq!(from_slice::<InviteBody>(&c.to_cbor()).unwrap(), c);
    let x = InviteBody::Cancel {
        invite_id: InviteId([1; 16]),
    };
    assert_eq!(from_slice::<InviteBody>(&x.to_cbor()).unwrap(), x);
    let mut bad = c.clone();
    if let InviteBody::Create(i) = &mut bad {
        i.role = Role::Owner;
    }
    assert!(from_slice::<InviteBody>(&bad.to_cbor()).is_err());
    let mut bad = c.clone();
    if let InviteBody::Create(i) = &mut bad {
        i.email = "ab".into();
    }
    assert!(from_slice::<InviteBody>(&bad.to_cbor()).is_err());
    let mut bad = c.clone();
    if let InviteBody::Create(i) = &mut bad {
        i.secret = Some(vec![]);
    }
    assert!(
        from_slice::<InviteBody>(&bad.to_cbor()).is_err(),
        "[+ MemberWrap]"
    );

    let add = MemberBody::Add(MemberAdd {
        wraps: vec![
            KeyWrap {
                r#type: WrapType::Sek,
                epoch: 1,
                wrapped: fake_kem_wrap(),
            },
            KeyWrap {
                r#type: WrapType::Bridge,
                epoch: 1,
                wrapped: fake_kem_wrap(),
            },
        ],
        record: person_record(3, Role::Writer),
        invite_id: None,
    });
    assert_eq!(from_slice::<MemberBody>(&add.to_cbor()).unwrap(), add);
    let mut bad = add.clone();
    if let MemberBody::Add(a) = &mut bad {
        a.wraps.reverse();
    }
    assert!(
        from_slice::<MemberBody>(&bad.to_cbor()).is_err(),
        "sorted by (epoch, type)"
    );
    let mut bad = add.clone();
    if let MemberBody::Add(a) = &mut bad {
        a.record.role = Role::Owner;
        a.record.checkpointer = true;
    }
    assert!(
        from_slice::<MemberBody>(&bad.to_cbor()).is_err(),
        "owner only in genesis"
    );
    for m in [
        MemberBody::Remove {
            member: MemberId([3; 32]),
        },
        MemberBody::Change {
            record: person_record(3, Role::Reader),
        },
    ] {
        assert_eq!(from_slice::<MemberBody>(&m.to_cbor()).unwrap(), m);
    }

    let mp = kem_public(4);
    let e = epoch_body(
        2,
        vec![
            mw(&person_record(1, Role::Owner)),
            mw(&person_record(2, Role::Admin)),
        ],
        Some(history_bridge(vec![], Some(parent_wrap(&mp)))),
        Some(parent_wrap(&mp)),
        Some(kem_public(5)),
    );
    assert_eq!(from_slice::<EpochBody>(&e.to_cbor()).unwrap(), e);
    assert!(e.is_break());
    let mut bad = e.clone();
    bad.wraps.reverse();
    assert!(from_slice::<EpochBody>(&bad.to_cbor()).is_err());
    let mut bad = e.clone();
    bad.epoch = 0;
    assert!(
        from_slice::<EpochBody>(&bad.to_cbor()).is_err(),
        "history null iff epoch 0"
    );
    let mut bad = e.clone();
    bad.history = None;
    assert!(from_slice::<EpochBody>(&bad.to_cbor()).is_err());
    let mut bad = e.clone();
    bad.parent_wrap.as_mut().unwrap().mount_key_id = MountKeyId([0; 32]);
    assert!(
        from_slice::<EpochBody>(&bad.to_cbor()).is_err(),
        "mount_key_id recomputed (E-2.9 item 8)"
    );
    let w = epoch_body(1, vec![], Some(history_wrap()), None, None);
    assert_eq!(from_slice::<EpochBody>(&w.to_cbor()).unwrap(), w);

    let mut p = PolicyBody::default();
    p.min_engine.insert("loro".into(), 1);
    p.min_engine.insert("fsync-tree".into(), 2);
    let b = p.to_cbor();
    assert_eq!(from_slice::<PolicyBody>(&b).unwrap(), p);
    // keys sorted by encoding: "loro" (4) before "fsync-tree" (10)
    let pos_l = b.windows(4).position(|w| w == b"loro").unwrap();
    let pos_f = b.windows(5).position(|w| w == b"fsync").unwrap();
    assert!(pos_l < pos_f);
}

/// encoding E-6.1 L1: genesis anchors and zero fields; later entries carry the space ID;
/// `log_seq = 0` ⇒ `HEAD_0`; suite rule; unknown kind; unknown key (E-19.9).
#[test]
fn entry_rules() {
    let mut e = e19_2_entry();
    e.sig = Bytes(vec![1, 2]);
    let ok = |e: &KeyringEntry| from_slice::<KeyringEntry>(&e.to_cbor());
    assert!(ok(&e).is_ok());
    let mut x = e.clone();
    x.space_id = SpaceId::default();
    assert!(ok(&x).is_err());
    let mut x = e.clone();
    x.log_seq = 0;
    assert!(ok(&x).is_err());
    x.log_head = HEAD_0;
    assert!(ok(&x).is_ok());
    let mut x = e.clone();
    x.n = 0;
    assert!(ok(&x).is_err(), "kind genesis iff n = 0");
    let mut x = e.clone();
    x.suite = 2;
    assert!(ok(&x).is_err());
    // unknown key in a KeyringEntry (E-19.9)
    let mut b = e.to_cbor();
    b[0] = 0xac;
    b.push(0x6c);
    b.extend_from_slice(b"zzzzzzzzzzzz");
    b.push(0);
    assert!(matches!(
        from_slice::<KeyringEntry>(&b),
        Err(DecodeError::UnknownKey(_))
    ));
    // unknown kind 8
    let mut b = e.to_cbor();
    let pos = b
        .windows(6)
        .position(|w| w == [0x64, b'k', b'i', b'n', b'd', 0x07])
        .unwrap();
    b[pos + 5] = 0x08;
    assert!(from_slice::<KeyringEntry>(&b).is_err());
    // suite rule inside bodies: a symmetric wrap with another suite byte
    let mut body = epoch_body(0, vec![], None, None, None);
    body.dk_wrap[0] = 2;
    let mut x = e.clone();
    x.body = KeyringBody::Epoch(body);
    assert!(ok(&x).is_err());
}

/// encoding E-6.5: wrap AD helpers.
#[test]
fn wrap_ads() {
    let s = SpaceId([1; 16]);
    let r = person_record(2, Role::Writer);
    let w = mw(&r);
    assert_eq!(
        w.ad(&s, 3, MemberKind::Person, WrapUse::Epoch),
        KemWrapAd::EpochKeyToMember {
            space_id: s.0,
            epoch: 3,
            member: r.member.0,
            key_id: r.key_id.0,
            key_gen: 0
        }
    );
    assert!(matches!(
        w.ad(&s, 3, MemberKind::Link, WrapUse::Bridge),
        KemWrapAd::BridgeKeyToLink { .. }
    ));
    assert!(matches!(
        w.invite_ad(&s, &InviteId([4; 16])),
        KemWrapAd::InviteMacKeyToAdmin { .. }
    ));
    let k = KeyWrap {
        r#type: WrapType::Bridge,
        epoch: 5,
        wrapped: Bytes::default(),
    };
    assert_eq!(
        k.ad(&s, &r),
        w.ad(&s, 5, MemberKind::Person, WrapUse::Bridge)
    );
    let p = parent_wrap(&kem_public(7));
    assert!(matches!(
        p.ad(&s, 1, &SpaceId([9; 16]), WrapUse::Bridge),
        KemWrapAd::BridgeKeyToParentMount { .. }
    ));
    assert!(p.mount_key().is_ok());
    let e = epoch_body(1, vec![], Some(history_bridge(vec![], None)), None, None);
    assert!(matches!(e.history_ad(&s), SymWrapAd::Bridge { .. }));
    assert!(matches!(e.stk_ad(&s), SymWrapAd::MetaStk { epoch: 1, .. }));
    assert!(matches!(e.dk_ad(&s), SymWrapAd::MetaDk { .. }));
    assert!(matches!(e.mount_ad(&s), SymWrapAd::MetaMountSeed { .. }));
}
