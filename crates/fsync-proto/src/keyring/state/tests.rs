use super::*;
use crate::codec::{Bytes, Encode};
use crate::ids::{Hash32, ManifestId};
use crate::keyring::{
    AccountKeyBody, InviteBody, InviteCreate, KeyWrap, MemberAdd, MemberBody, MemberWrap,
    PolicyBody, WrapType,
};
use crate::log::Batch;
use crate::testutil::*;

// ---------------------------------------------------------------- helpers

pub(crate) fn epoch_wraps(s: &KeyringState) -> Vec<MemberWrap> {
    s.members_at(s.len())
        .filter(|r| !r.inherited)
        .map(mw)
        .collect()
}

pub(crate) fn bridge_wraps(s: &KeyringState, e: u32) -> Vec<MemberWrap> {
    s.members_at(s.len())
        .filter(|r| !r.inherited && r.first_epoch < e)
        .map(mw)
        .collect()
}

fn next_epoch(s: &KeyringState) -> u32 {
    s.current_epoch().map_or(0, |e| e + 1)
}

/// A normal epoch with a history wrap (parent_wrap to `pm` when mounted).
fn plain_epoch(s: &KeyringState, pm: Option<&Bytes>, mount: Option<Bytes>) -> KeyringBody {
    let e = next_epoch(s);
    KeyringBody::Epoch(epoch_body(
        e,
        epoch_wraps(s),
        (e > 0).then(history_wrap),
        pm.map(parent_wrap),
        mount,
    ))
}

/// A history-break epoch (bridge parent_wrap to epoch e-1's parent key when mounted).
fn break_epoch(s: &KeyringState, pm: Option<&Bytes>, mount: Option<Bytes>) -> KeyringBody {
    let e = next_epoch(s);
    let bpw = s
        .parent_mount_at(s.len())
        .map(|p| parent_wrap(&p.mount_public));
    KeyringBody::Epoch(epoch_body(
        e,
        epoch_wraps(s),
        Some(history_bridge(bridge_wraps(s, e), bpw)),
        pm.map(parent_wrap),
        mount,
    ))
}

fn add(record: MemberRecord, wraps: Vec<KeyWrap>, invite: Option<InviteId>) -> KeyringBody {
    KeyringBody::Member(MemberBody::Add(MemberAdd {
        wraps,
        record,
        invite_id: invite,
    }))
}

fn sek(epoch: u32) -> KeyWrap {
    KeyWrap {
        r#type: WrapType::Sek,
        epoch,
        wrapped: fake_kem_wrap(),
    }
}

fn remove(a: &Account) -> KeyringBody {
    KeyringBody::Member(MemberBody::Remove {
        member: MemberId::from(a.id),
    })
}

fn invite(id: u8, role: Role, with_history: bool) -> KeyringBody {
    KeyringBody::Invite(InviteBody::Create(InviteCreate {
        role,
        email: "bob@example.org".into(),
        secret: None,
        expires: 2_000_000_000,
        invite_id: InviteId([id; 16]),
        with_history,
    }))
}

/// A grant of `a`'s current primary key (wrap contents are never opened here).
fn primary_grant(a: &Account) -> crate::chain::KeyGrant {
    crate::chain::KeyGrant {
        key_id: a.primary_key_id(),
        generation: a
            .state
            .current_generation(&a.primary_key_id())
            .unwrap()
            .generation,
        wrapped_private: fake_kem_wrap(),
    }
}

fn kind(e: &KeyringError) -> &'static str {
    match e {
        KeyringError::Malformed(_) => "Malformed",
        KeyringError::Stale { .. } => "Stale",
        KeyringError::WrongSpace => "WrongSpace",
        KeyringError::Signer(_) => "Signer",
        KeyringError::BadSignature => "BadSignature",
        KeyringError::NotAdmin => "NotAdmin",
        KeyringError::Suite => "Suite",
        KeyringError::Rule(_) => "Rule",
    }
}

/// Root space: genesis with `members` (first is the owner/signer) and epoch 0.
fn root(members: &[(&Account, Role)], chains: &Chains, mount_seed: u8) -> Space {
    let recs = members.iter().map(|(a, r)| a.record(*r, false)).collect();
    let mut s = Space::create(genesis_body(recs, None, mount_seed), members[0].0, chains).unwrap();
    let b = plain_epoch(&s.state, None, None);
    s.apply(b, members[0].0, chains).unwrap();
    s
}

/// Mounted child: genesis copying `parent`'s person/machine members, plus epoch 0.
fn child(parent: &Space, signer: &Account, chains: &Chains, mount_seed: u8) -> Space {
    let p = &parent.state;
    let recs: Vec<MemberRecord> = p
        .members_at(p.len())
        .filter(|r| r.kind != MemberKind::Link)
        .map(|r| MemberRecord {
            link: None,
            inherited: true,
            first_epoch: 0,
            ..r.clone()
        })
        .collect();
    let g = genesis_body(recs, Some(p.space_id()), mount_seed);
    let mut s = Space::create(g, signer, chains).unwrap();
    let pm = Bytes(p.mount_public_at(p.len()).0.as_bytes().to_vec());
    let b = plain_epoch(&s.state, Some(&pm), None);
    s.apply(b, signer, chains).unwrap();
    s
}

fn parent_mount(p: &Space) -> Bytes {
    Bytes(p.state.mount_public_at(p.state.len()).0.as_bytes().to_vec())
}

// ---------------------------------------------------------------- genesis and epoch 0

#[test]
fn confidentiality_is_canonical_signed_and_survives_snapshot() {
    let owner = Account::person(1);
    let chains = Chains::of(&[&owner]);
    let mut body = genesis_body(vec![owner.record(Role::Owner, false)], None, 0x31);
    let legacy = genesis_entry(body.clone(), &owner);
    let legacy_body = body.to_cbor();
    assert_eq!(legacy_body[0], 0xa5);
    let (old, _) = KeyringState::genesis(&legacy.to_cbor(), &chains).unwrap();
    assert_eq!(old.confidentiality(), Confidentiality::E2ee);
    assert_eq!(old.to_snapshot().last(), Some(&0xf6));
    body.confidentiality = Confidentiality::Plaintext;
    let public = genesis_entry(body.clone(), &owner);
    let mut extended = legacy_body;
    extended[0] = 0xa6;
    extended.extend_from_slice(b"\x6fconfidentiality\x69plaintext");
    assert_eq!(body.to_cbor(), extended);
    let (plain, _) = KeyringState::genesis(&public.to_cbor(), &chains).unwrap();
    assert_ne!(old.space_id(), plain.space_id());
    for original in [old, plain] {
        let restored = KeyringState::from_snapshot(&original.to_snapshot()).unwrap();
        assert_eq!(restored.confidentiality(), original.confidentiality());
        assert_eq!(restored.space_id(), original.space_id());
    }
    let mut changed = legacy;
    changed.body = public.body;
    assert!(KeyringState::genesis(&changed.to_cbor(), &chains).is_err());
    extended.truncate(extended.len() - 10);
    for bad in [&b"\x64e2ee"[..], b"\x67unknown", b"\xf6"] {
        let mut invalid = extended.clone();
        invalid.extend_from_slice(bad);
        assert!(from_slice::<GenesisBody>(&invalid).is_err());
    }
}

/// spec 6.1 / encoding E-4: space_id = H(SPACE_ID, genesis)[..16]; genesis Applied;
/// queries at prefixes.
#[test]
fn genesis_and_epoch0() {
    let o = Account::person(1);
    let a = Account::person(2);
    let chains = Chains::of(&[&o, &a]);
    let recs = vec![o.record(Role::Owner, false), a.record(Role::Writer, false)];
    let g = genesis_entry(genesis_body(recs.clone(), None, 0x31), &o);
    let gb = g.to_cbor();
    let (st, ap) = KeyringState::genesis(&gb, &chains).unwrap();
    assert_eq!(st.space_id(), ids::space_id_of_bytes(&gb));
    assert_eq!(st.space_id(), ids::space_id(&g));
    assert_eq!(st.owner(), o.id);
    assert_eq!(st.namespace(), "org.example.drive");
    assert!(!st.pending_epoch());
    match ap.applied {
        Applied::Genesis {
            owner,
            parent,
            members,
            ..
        } => {
            assert_eq!(owner, o.id);
            assert_eq!(parent, None);
            assert_eq!(members.len(), 2);
        }
        _ => panic!(),
    }
    let mut s = Space {
        state: st,
        entries: vec![gb],
        log_seq: 0,
        log_head: HEAD_0,
    };
    // entry 1 must be epoch 0
    let e = s.expect_err(invite(1, Role::Writer, true), &o, &chains);
    assert_eq!(
        e,
        KeyringError::Rule("entry 1 must be epoch 0, and epoch 0 only entry 1")
    );
    // epoch 0 must wrap to exactly the non-inherited members (E-2.9 item 3)
    let bad = KeyringBody::Epoch(epoch_body(0, vec![mw(&recs[0])], None, None, None));
    assert!(matches!(
        s.expect_err(bad, &o, &chains),
        KeyringError::Rule(_)
    ));
    let mut wrong_gen = epoch_wraps(&s.state);
    wrong_gen[0].key_gen = 1;
    let bad = KeyringBody::Epoch(epoch_body(0, wrong_gen, None, None, None));
    assert!(matches!(
        s.expect_err(bad, &o, &chains),
        KeyringError::Rule(_)
    ));
    // epoch numbers start at 0
    let bad = KeyringBody::Epoch(epoch_body(
        1,
        epoch_wraps(&s.state),
        Some(history_wrap()),
        None,
        None,
    ));
    assert!(matches!(
        s.expect_err(bad, &o, &chains),
        KeyringError::Rule(_)
    ));
    // a parent_wrap without a parent (E-2.9 item 5)
    let bad = KeyringBody::Epoch(epoch_body(
        0,
        epoch_wraps(&s.state),
        None,
        Some(parent_wrap(&kem_public(9))),
        None,
    ));
    assert!(matches!(
        s.expect_err(bad, &o, &chains),
        KeyringError::Rule(_)
    ));
    let ok = plain_epoch(&s.state, None, None);
    let ap = s.apply(ok, &o, &chains).unwrap();
    assert!(
        matches!(ap.applied, Applied::Epoch { epoch: 0, ref recipients, .. } if recipients.len() == 2)
    );
    assert_eq!(s.state.epoch_at(2), Some((0, 1)));
    assert_eq!(s.state.epoch_at(1), None);
    assert_eq!(s.state.current_epoch(), Some(0));
    assert_eq!(s.state.epoch_entry(0), Some(1));
    assert_eq!(s.state.role_at(2, &MemberId::from(o.id)), Some(Role::Owner));
    assert_eq!(
        s.state.role_at(2, &MemberId::from(a.id)),
        Some(Role::Writer)
    );
    assert!(s.state.is_checkpointer_at(2, &MemberId::from(o.id)));
    assert!(!s.state.is_checkpointer_at(2, &MemberId::from(a.id)));
    assert_eq!(s.state.min_chain_len(&a.id, 1), 1);
    assert_eq!(s.state.min_chain_len(&a.id, 0), 0);
    assert_eq!(
        s.state.mount_public_at(2).1,
        ids::mount_key_id(&kem_public(0x31))
    );
    assert_eq!(s.state.hash_at(0), ids::keyring_entry_hash(&s.entries[0]));
    assert_eq!(s.state.kind_at(1), Some(KeyringKind::Epoch));
}

/// spec 7.3 / encoding E-6.4: genesis signer is the owner or a genesis admin; signature,
/// signer lookup and suite.
#[test]
fn genesis_signer_rules() {
    let o = Account::person(1);
    let a = Account::person(2);
    let w = Account::person(3);
    let x = Account::person(4);
    let chains = Chains::of(&[&o, &a, &w]);
    let recs = || {
        vec![
            o.record(Role::Owner, false),
            a.record(Role::Admin, false),
            w.record(Role::Writer, false),
        ]
    };
    assert!(
        KeyringState::genesis(
            &genesis_entry(genesis_body(recs(), None, 1), &a).to_cbor(),
            &chains
        )
        .is_ok()
    );
    assert_eq!(
        KeyringState::genesis(
            &genesis_entry(genesis_body(recs(), None, 1), &w).to_cbor(),
            &chains
        )
        .unwrap_err(),
        KeyringError::NotAdmin
    );
    assert_eq!(
        KeyringState::genesis(
            &genesis_entry(genesis_body(recs(), None, 1), &x).to_cbor(),
            &chains
        )
        .unwrap_err(),
        KeyringError::Signer(SignerError::UnknownAccount)
    );
    let mut e = genesis_entry(genesis_body(recs(), None, 1), &o);
    e.sig.0[77] ^= 1;
    assert_eq!(
        KeyringState::genesis(&e.to_cbor(), &chains).unwrap_err(),
        KeyringError::BadSignature
    );
    // a device of another account
    let mut e = genesis_entry(genesis_body(recs(), None, 1), &o);
    e.device_id = a.dev.id;
    e.sign_deterministic(&a.dev.sig);
    assert_eq!(
        KeyringState::genesis(&e.to_cbor(), &chains).unwrap_err(),
        KeyringError::Signer(SignerError::DeviceNotValid)
    );
    // min_suite 2 is not supported
    let mut g = genesis_body(recs(), None, 1);
    g.min_suite = 2;
    assert_eq!(
        KeyringState::genesis(&genesis_entry(g, &o).to_cbor(), &chains).unwrap_err(),
        KeyringError::Suite
    );
    // an invalid mount key
    let mut g = genesis_body(recs(), None, 1);
    g.mount_public.0[3] ^= 0xff;
    g.mount_public.0[1250] ^= 0xff;
    assert!(matches!(
        KeyringState::genesis(&genesis_entry(g, &o).to_cbor(), &chains).unwrap_err(),
        KeyringError::Malformed(_)
    ));
    // a non-genesis entry
    let s = root(&[(&o, Role::Owner)], &chains, 1);
    assert_eq!(
        KeyringState::genesis(&s.entries[1], &chains).unwrap_err(),
        KeyringError::Stale { expected_n: 0 }
    );
}

/// spec 7.3: who may sign: admins as of n-1; checkpoint by a checkpointer; account-key by
/// the member it concerns.
#[test]
fn who_may_sign() {
    let o = Account::person(1);
    let w = Account::person(2);
    let x = Account::person(3);
    let chains = Chains::of(&[&o, &w, &x]);
    let mut s = root(&[(&o, Role::Owner), (&w, Role::Writer)], &chains, 1);
    assert_eq!(
        s.expect_err(invite(1, Role::Reader, true), &w, &chains),
        KeyringError::NotAdmin
    );
    assert_eq!(
        s.expect_err(invite(1, Role::Reader, true), &x, &chains),
        KeyringError::NotAdmin
    );
    let cp = KeyringBody::Checkpoint(crate::keyring::CheckpointBody {
        seq: 0,
        head: HEAD_0,
        edges_hash: crate::ids::EdgesHash([1; 32]),
        state_hash: Hash32([2; 32]),
        manifest_id: ManifestId([3; 32]),
    });
    assert_eq!(
        s.expect_err(cp.clone(), &w, &chains),
        KeyringError::NotAdmin
    );
    // promote w to checkpointer, then w may checkpoint
    let mut rec = w.record(Role::Writer, false);
    rec.checkpointer = true;
    s.apply(
        KeyringBody::Member(MemberBody::Change { record: rec }),
        &o,
        &chains,
    )
    .unwrap();
    s.apply(cp, &w, &chains).unwrap();
    assert_eq!(s.state.checkpoints().count(), 1);
    // account-key by the member itself
    let ak = KeyringBody::AccountKey(AccountKeyBody {
        key_id: w.primary_key_id(),
        public: Bytes(w.primary.public_key().as_bytes().to_vec()),
        key_gen: 0,
        chain_len: 1,
    });
    s.apply(ak.clone(), &w, &chains).unwrap();
    assert_eq!(s.expect_err(ak, &x, &chains), KeyringError::NotAdmin);
}

/// encoding E-21.2: position, space and suite checks; atomicity.
#[test]
fn position_space_suite() {
    let o = Account::person(1);
    let chains = Chains::of(&[&o]);
    let mut s = root(&[(&o, Role::Owner)], &chains, 1);
    let pol = KeyringBody::Policy(PolicyBody::default());
    let mut e = s.next_entry(pol.clone(), &o);
    e.n = 5;
    e.sign_deterministic(&o.dev.sig);
    assert_eq!(
        s.state.apply(&e.to_cbor(), &chains).unwrap_err(),
        KeyringError::Stale { expected_n: 2 }
    );
    let mut e = s.next_entry(pol.clone(), &o);
    e.prev = Hash32([9; 32]);
    e.sign_deterministic(&o.dev.sig);
    assert_eq!(
        s.state.apply(&e.to_cbor(), &chains).unwrap_err(),
        KeyringError::Stale { expected_n: 2 }
    );
    let mut e = s.next_entry(pol.clone(), &o);
    e.space_id = SpaceId([9; 16]);
    e.sign_deterministic(&o.dev.sig);
    assert_eq!(
        s.state.apply(&e.to_cbor(), &chains).unwrap_err(),
        KeyringError::WrongSpace
    );
    let mut e = s.next_entry(pol.clone(), &o);
    e.suite = 0;
    e.sig.0[0] = 0;
    assert_eq!(
        s.state.apply(&e.to_cbor(), &chains).unwrap_err(),
        KeyringError::Suite
    );
    // replay of an applied entry
    assert!(matches!(
        s.state.apply(&s.entries[1].clone(), &chains),
        Err(KeyringError::Stale { .. })
    ));
    // log anchors never go backwards
    s.log_seq = 5;
    s.log_head = Head([5; 32]);
    s.apply(pol.clone(), &o, &chains).unwrap();
    s.log_seq = 4;
    s.log_head = Head([4; 32]);
    assert!(matches!(
        s.expect_err(pol.clone(), &o, &chains),
        KeyringError::Rule(_)
    ));
    s.log_seq = 5;
    s.log_head = Head([6; 32]);
    assert!(matches!(
        s.expect_err(pol, &o, &chains),
        KeyringError::Rule(_)
    ));
    assert_eq!(s.state.log_anchor(2), (5, Head([5; 32])));
}

/// spec 7.3 / E-2.9 item 2 / E-6.4: a removal run is immediately followed by one epoch with
/// a new mount key that no longer wraps to the removed members.
#[test]
fn removal_runs() {
    let o = Account::person(1);
    let a = Account::person(2);
    let b = Account::person(3);
    let chains = Chains::of(&[&o, &a, &b]);
    let mut s = root(
        &[(&o, Role::Owner), (&a, Role::Writer), (&b, Role::Reader)],
        &chains,
        1,
    );
    // removing the owner or a non-member
    assert!(matches!(
        s.expect_err(remove(&o), &o, &chains),
        KeyringError::Rule(_)
    ));
    assert!(matches!(
        s.expect_err(remove(&Account::person(9)), &o, &chains),
        KeyringError::Rule(_)
    ));
    let ap = s.apply(remove(&a), &o, &chains).unwrap();
    assert!(
        matches!(ap.applied, Applied::MemberRemove { ref before } if !before.inherited && before.role == Role::Writer)
    );
    assert!(s.state.pending_epoch());
    assert_eq!(
        s.state.member_at(s.state.len(), &MemberId::from(a.id)),
        None
    );
    assert!(s.state.member_at(2, &MemberId::from(a.id)).is_some());
    // anything but a removal or an epoch → Rule
    assert!(matches!(
        s.expect_err(invite(1, Role::Reader, true), &o, &chains),
        KeyringError::Rule(_)
    ));
    // the run continues
    s.apply(remove(&b), &o, &chains).unwrap();
    // epoch without a new mount key → Rule (E-2.9 item 5)
    let bad = plain_epoch(&s.state, None, None);
    assert!(matches!(
        s.expect_err(bad, &o, &chains),
        KeyringError::Rule(_)
    ));
    // epoch still wrapping to a removed member → Rule
    let mut wraps = epoch_wraps(&s.state);
    wraps.push(mw(&a.record(Role::Writer, false)));
    wraps.sort_by_key(|w| w.member);
    let bad = KeyringBody::Epoch(epoch_body(
        1,
        wraps,
        Some(history_wrap()),
        None,
        Some(kem_public(2)),
    ));
    assert!(matches!(
        s.expect_err(bad, &o, &chains),
        KeyringError::Rule(_)
    ));
    let ok = plain_epoch(&s.state, None, Some(kem_public(2)));
    let ap = s.apply(ok, &o, &chains).unwrap();
    assert!(
        matches!(ap.applied, Applied::Epoch { mount_rotated: true, ref recipients, .. } if recipients == &vec![MemberId::from(o.id)])
    );
    assert!(!s.state.pending_epoch());
    assert_eq!(
        s.state.mount_public_at(s.state.len()).1,
        ids::mount_key_id(&kem_public(2))
    );
    assert_eq!(
        s.state.mount_public_at(2).1,
        ids::mount_key_id(&kem_public(1))
    );
    assert_eq!(s.state.mount_keys().count(), 2);
}

/// encoding E-6.4 / E-2.9 item 3: epoch wraps use the member's current key, as updated by
/// account-key entries (spec 7.3).
#[test]
fn account_key_updates_wrap_target() {
    let o = Account::person(1);
    let a = Account::person(2);
    let chains = Chains::of(&[&o, &a]);
    let mut s = root(&[(&o, Role::Owner), (&a, Role::Writer)], &chains, 1);
    let ak = KeyringBody::AccountKey(AccountKeyBody {
        key_id: KeyId([7; 32]),
        public: kem_public(7),
        key_gen: 3,
        chain_len: 1,
    });
    let ap = s.apply(ak, &a, &chains).unwrap();
    assert!(matches!(ap.applied, Applied::AccountKey { key_gen: 3, .. }));
    assert_eq!(
        s.state.key_at(s.state.len(), &MemberId::from(a.id)),
        Some((KeyId([7; 32]), 3))
    );
    // an epoch with the old key → Rule
    let mut old = vec![
        mw(&o.record(Role::Owner, false)),
        mw(&a.record(Role::Writer, false)),
    ];
    old.sort_by_key(|w| w.member);
    let bad = KeyringBody::Epoch(epoch_body(1, old, Some(history_wrap()), None, None));
    assert!(matches!(
        s.expect_err(bad, &o, &chains),
        KeyringError::Rule(_)
    ));
    let ok = plain_epoch(&s.state, None, None);
    s.apply(ok, &o, &chains).unwrap();
}

/// encoding E-6.4 / E-2.9 items 4, 6 / E-19.12: MemberAdd classification by wraps, bridge
/// recipient sets, mount rotation.
#[test]
fn member_add_classes() {
    for c in member_add_cases() {
        let got = run_case(&c);
        assert_eq!(got, c.expect, "case {}", c.name);
    }
}

/// encoding E-19.10 / E-17 issues 34, 37, 42, 47: promotion epoch 0 with empty wraps.
#[test]
fn promotion_epoch0() {
    for c in promotion_cases() {
        let got = run_case(&c);
        assert_eq!(got, c.expect, "case {}", c.name);
    }
}

/// encoding E-6.4 (E-2.9 item 6): invites: unique IDs, classification agreement, role,
/// single completion, cancellation; prefix views.
#[test]
fn invites() {
    let o = Account::person(1);
    let b = Account::person(3);
    let c = Account::person(4);
    let chains = Chains::of(&[&o, &b, &c]);
    let mut s = root(&[(&o, Role::Owner)], &chains, 1);
    let ap = s.apply(invite(1, Role::Writer, true), &o, &chains).unwrap();
    assert!(matches!(
        ap.applied,
        Applied::InviteCreate {
            with_history: true,
            has_secret: false,
            ..
        }
    ));
    assert!(matches!(
        s.expect_err(invite(1, Role::Reader, true), &o, &chains),
        KeyringError::Rule(_)
    ));
    let id = InviteId([1; 16]);
    // wraps [] with with_history = true → Rule (E-19.12)
    let mut rb = b.record(Role::Writer, false);
    rb.first_epoch = 1;
    assert!(matches!(
        s.expect_err(add(rb.clone(), vec![], Some(id)), &o, &chains),
        KeyringError::Rule(_)
    ));
    // role differs from the invite
    let rr = b.record(Role::Reader, false);
    assert!(matches!(
        s.expect_err(add(rr, vec![sek(0)], Some(id)), &o, &chains),
        KeyringError::Rule(_)
    ));
    // unknown invite
    assert!(matches!(
        s.expect_err(
            add(
                b.record(Role::Writer, false),
                vec![sek(0)],
                Some(InviteId([9; 16]))
            ),
            &o,
            &chains
        ),
        KeyringError::Rule(_)
    ));
    let k_before = s.state.len();
    s.apply(
        add(b.record(Role::Writer, false), vec![sek(0)], Some(id)),
        &o,
        &chains,
    )
    .unwrap();
    let inv = s.state.invite_at(s.state.len(), &id).unwrap();
    assert_eq!(inv.completed_by, Some(MemberId::from(b.id)));
    assert!(s.state.invite_at(k_before, &id).unwrap().is_open());
    assert!(s.state.invite_at(2, &id).is_none());
    // completed invites cannot be reused or cancelled
    assert!(matches!(
        s.expect_err(
            add(c.record(Role::Writer, false), vec![sek(0)], Some(id)),
            &o,
            &chains
        ),
        KeyringError::Rule(_)
    ));
    assert!(matches!(
        s.expect_err(
            KeyringBody::Invite(InviteBody::Cancel { invite_id: id }),
            &o,
            &chains
        ),
        KeyringError::Rule(_)
    ));
    // cancel another
    s.apply(invite(2, Role::Reader, false), &o, &chains)
        .unwrap();
    let id2 = InviteId([2; 16]);
    s.apply(
        KeyringBody::Invite(InviteBody::Cancel { invite_id: id2 }),
        &o,
        &chains,
    )
    .unwrap();
    assert!(!s.state.invite_at(s.state.len(), &id2).unwrap().is_open());
    assert!(matches!(
        s.expect_err(
            KeyringBody::Invite(InviteBody::Cancel { invite_id: id2 }),
            &o,
            &chains
        ),
        KeyringError::Rule(_)
    ));
    assert_eq!(s.state.invites_at(s.state.len()).count(), 2);
}

/// encoding E-6.4 / E-2.9 item 7: MemberChange keeps member, kind, inherited; owner role is
/// fixed.
#[test]
fn member_change_rules() {
    let o = Account::person(1);
    let a = Account::person(2);
    let chains = Chains::of(&[&o, &a]);
    let mut s = root(&[(&o, Role::Owner), (&a, Role::Writer)], &chains, 1);
    let change = |r: MemberRecord| KeyringBody::Member(MemberBody::Change { record: r });
    let mut r = a.record(Role::Admin, false);
    let ap = s.apply(change(r.clone()), &o, &chains).unwrap();
    assert!(
        matches!(ap.applied, Applied::MemberChange { ref before, ref after } if before.role == Role::Writer && after.role == Role::Admin)
    );
    r.inherited = true;
    assert!(matches!(
        s.expect_err(change(r), &o, &chains),
        KeyringError::Rule(_)
    ));
    let mut r = a.record(Role::Writer, false);
    r.kind = MemberKind::Machine;
    r.expires = Some(9);
    assert!(matches!(
        s.expect_err(change(r), &o, &chains),
        KeyringError::Rule(_)
    ));
    let mut r = o.record(Role::Admin, false);
    r.checkpointer = true;
    assert!(matches!(
        s.expect_err(change(r), &o, &chains),
        KeyringError::Rule(_)
    ));
    let mut r = a.record(Role::Owner, false);
    r.checkpointer = true;
    // MemberChange decodes owner records; apply refuses to grant it
    assert!(matches!(
        s.expect_err(change(r), &o, &chains),
        KeyringError::Rule(_)
    ));
    assert!(matches!(
        s.expect_err(
            change(Account::person(9).record(Role::Reader, false)),
            &o,
            &chains
        ),
        KeyringError::Rule(_)
    ));
}

/// encoding E-9.2 (min_engine_at), checkpoint anchors.
#[test]
fn policy_and_checkpoints() {
    let o = Account::person(1);
    let chains = Chains::of(&[&o]);
    let mut s = root(&[(&o, Role::Owner)], &chains, 1);
    assert_eq!(s.state.min_engine_at(s.state.len(), "fsync-tree"), 1);
    let mut p = PolicyBody::default();
    p.min_engine.insert("fsync-tree".into(), 2);
    s.apply(KeyringBody::Policy(p), &o, &chains).unwrap();
    assert_eq!(s.state.min_engine_at(3, "fsync-tree"), 2);
    assert_eq!(s.state.min_engine_at(2, "fsync-tree"), 1);
    assert_eq!(s.state.min_engine_at(3, "loro"), 1);
    s.apply(KeyringBody::Policy(PolicyBody::default()), &o, &chains)
        .unwrap();
    assert_eq!(
        s.state.min_engine_at(4, "fsync-tree"),
        1,
        "replaces entirely"
    );
    let cp = |seq: u64, head: Head| {
        KeyringBody::Checkpoint(crate::keyring::CheckpointBody {
            seq,
            head,
            edges_hash: crate::ids::EdgesHash([1; 32]),
            state_hash: Hash32([2; 32]),
            manifest_id: ManifestId([3; 32]),
        })
    };
    s.log_seq = 10;
    s.log_head = Head([10; 32]);
    assert!(matches!(
        s.expect_err(cp(11, Head([1; 32])), &o, &chains),
        KeyringError::Rule(_)
    ));
    assert!(matches!(
        s.expect_err(cp(10, Head([1; 32])), &o, &chains),
        KeyringError::Rule(_)
    ));
    assert!(matches!(
        s.expect_err(cp(0, Head([1; 32])), &o, &chains),
        KeyringError::Rule(_)
    ));
    s.apply(cp(10, Head([10; 32])), &o, &chains).unwrap();
    s.apply(cp(7, Head([7; 32])), &o, &chains).unwrap();
}

/// spec 6.5 step 2 / client.md C-6.7: L(A, k) and device validity at the minimum chain
/// length; the server policy requires a current device.
#[test]
fn device_validity_at_min_chain_len() {
    let o = Account::person(1);
    let mut a = Account::person(2);
    let d2 = Dev::new(0x12);
    // a has a second device holding the primary key, enrolled at n 1 by the first device
    a.append(crate::chain::ChainBody::EnrollDevice(
        crate::chain::EnrollDeviceBody {
            device: d2.keys("2"),
            grants: vec![primary_grant(&a)],
            client_id: "c".into(),
        },
    ))
    .unwrap();
    let chains = Chains::of(&[&o, &a]);
    let mut s = root(&[(&o, Role::Owner), (&a, Role::Admin)], &chains, 1);
    // a's record has chain_len 2 now (record built after the enrollment)
    assert_eq!(s.state.min_chain_len(&a.id, s.state.len()), 2);
    // d2 signs: valid (never removed)
    let mut signer = Account {
        id: a.id,
        state: a.state.clone(),
        entries: a.entries.clone(),
        dev: Dev::new(0x12),
        primary: fsync_crypto::kem::KemKeyPair::from_seed(&seed(2)),
        master: None,
    };
    s.apply(invite(1, Role::Reader, true), &signer, &chains)
        .unwrap();
    // remove d2 at chain index 2; L = 2 → removed_n (2) >= L (2): still valid for the client
    a.append(crate::chain::ChainBody::RemoveDevice(
        crate::chain::RemoveDeviceBody { device_id: d2.id },
    ))
    .unwrap();
    signer.state = a.state.clone();
    let chains = Chains::of(&[&o, &a]);
    s.apply(invite(2, Role::Reader, true), &signer, &chains)
        .unwrap();
    // but not for the server (current device only)
    let e = s.next_entry(invite(3, Role::Reader, true), &signer);
    assert_eq!(
        s.state
            .clone()
            .apply(&e.to_cbor(), &ServerChains(&chains))
            .unwrap_err(),
        KeyringError::Signer(SignerError::DeviceNotValid)
    );
    // a's account-key raises L to 3: d2 (removed at 2) is no longer valid
    let ak = KeyringBody::AccountKey(AccountKeyBody {
        key_id: a.primary_key_id(),
        public: Bytes(a.primary.public_key().as_bytes().to_vec()),
        key_gen: 0,
        chain_len: 3,
    });
    s.apply(ak, &a, &chains).unwrap();
    assert_eq!(s.state.min_chain_len(&a.id, s.state.len()), 3);
    assert_eq!(
        s.expect_err(invite(4, Role::Reader, true), &signer, &chains),
        KeyringError::Signer(SignerError::DeviceNotValid)
    );
    // a chain shorter than L → ChainTooShort (client fetches, then retries)
    let short = Chains::of(&[&o, &Account::person(2)]);
    assert_eq!(
        s.expect_err(invite(4, Role::Reader, true), &a, &short),
        KeyringError::Signer(SignerError::ChainTooShort { need: 3 })
    );
    let req = s
        .state
        .signer_requirement(&s.next_entry(invite(4, Role::Reader, true), &a).to_cbor())
        .unwrap();
    assert_eq!((req.account, req.min_chain_len), (a.id, 3));
}

/// encoding E-6.2 / E-2.9 item 9: account-key references against the subject's chain.
#[test]
fn key_refs() {
    let mut a = Account::person(2);
    let p = a.primary_key_id();
    let pk = a.primary.public_key().as_bytes().to_vec();
    assert!(check_key_ref(&a.state, &a.id, &p, 0, 1, Some(&pk)).is_ok());
    assert_eq!(
        check_key_ref(&a.state, &a.id, &p, 0, 0, None).unwrap_err(),
        KeyRefError::UnknownGeneration,
        "generation must be introduced before chain_len"
    );
    assert_eq!(
        check_key_ref(&a.state, &a.id, &p, 0, 2, None).unwrap_err(),
        KeyRefError::ChainTooShort {
            chain_len: 2,
            have: 1
        }
    );
    assert_eq!(
        check_key_ref(&a.state, &a.id, &KeyId([1; 32]), 0, 1, None).unwrap_err(),
        KeyRefError::UnknownKey
    );
    assert_eq!(
        check_key_ref(&a.state, &a.id, &p, 1, 1, None).unwrap_err(),
        KeyRefError::UnknownGeneration
    );
    assert_eq!(
        check_key_ref(&a.state, &a.id, &p, 0, 1, Some(&[1, 2])).unwrap_err(),
        KeyRefError::PublicMismatch
    );
    assert_eq!(
        check_key_ref(&a.state, &AccountId([1; 32]), &p, 0, 1, None).unwrap_err(),
        KeyRefError::NotSubject
    );
    // after a rotation, generation 0 stays referable at its prefix
    a.append(crate::chain::ChainBody::RotateKey(
        crate::chain::RotateKeyBody {
            grants: vec![crate::chain::HolderGrant {
                device_id: a.dev.id,
                wrapped_private: fake_kem_wrap(),
            }],
            key_id: p,
            public: kem_public(0x66),
            rewraps: vec![],
            generation: 1,
            wrapped_to_primary: None,
        },
    ))
    .unwrap();
    assert!(check_key_ref(&a.state, &a.id, &p, 0, 2, Some(&pk)).is_ok());
    let k = check_key_ref(&a.state, &a.id, &p, 1, 2, None).unwrap();
    assert_eq!(k.as_bytes(), kem_public(0x66).as_slice());
}

/// spec 6.5 step 3: the batch author's role at prefix keyring_len.
#[test]
fn batch_author() {
    let o = Account::person(1);
    let w = Account::person(2);
    let r = Account::person(3);
    let chains = Chains::of(&[&o, &w, &r]);
    let s = root(
        &[(&o, Role::Owner), (&w, Role::Writer), (&r, Role::Reader)],
        &chains,
        1,
    );
    let b = |acc: &Account, kl: u32| Batch {
        ops: vec![],
        sig: Bytes::default(),
        root: Hash32::default(),
        suite: 1,
        seen_seq: 0,
        space_id: s.state.space_id(),
        device_id: acc.dev.id,
        seen_head: HEAD_0,
        account_id: acc.id,
        device_seq: 1,
        keyring_len: kl,
    };
    assert_eq!(s.state.check_batch_author(&b(&o, 2)), Ok(()));
    assert_eq!(s.state.check_batch_author(&b(&w, 2)), Ok(()));
    assert_eq!(
        s.state.check_batch_author(&b(&r, 2)),
        Err(BatchError::NotWriter)
    );
    assert_eq!(
        s.state.check_batch_author(&b(&Account::person(9), 2)),
        Err(BatchError::NotWriter)
    );
    assert_eq!(
        s.state.check_batch_author(&b(&w, 3)),
        Err(BatchError::KeyringAhead { keyring_len: 3 })
    );
    assert_eq!(
        s.state.check_batch_author(&b(&w, 0)),
        Err(BatchError::KeyringAhead { keyring_len: 0 })
    );
}

/// spec 7.3: persisted (n, hash) pins; encoding E-21 snapshots.
#[test]
fn pins_and_snapshots() {
    let o = Account::person(1);
    let a = Account::person(2);
    let chains = Chains::of(&[&o, &a]);
    let mut s = root(&[(&o, Role::Owner), (&a, Role::Writer)], &chains, 1);
    let pin = s.state.pin();
    s.apply(invite(1, Role::Writer, true), &o, &chains).unwrap();
    s.apply(remove(&a), &o, &chains).unwrap();
    assert!(s.state.pending_epoch());
    assert_eq!(s.state.extends(&pin), Ok(()));
    let snap = s.state.to_snapshot();
    let t = KeyringState::from_snapshot(&snap).unwrap();
    assert_eq!(t.to_snapshot(), snap);
    assert!(t.pending_epoch());
    assert_eq!(
        (t.len(), t.head_hash(), t.space_id()),
        (s.state.len(), s.state.head_hash(), s.state.space_id())
    );
    assert_eq!(t.invites_at(t.len()).count(), 1);
    // the restored state continues identically
    let mut u = Space {
        state: t,
        entries: s.entries.clone(),
        log_seq: 0,
        log_head: HEAD_0,
    };
    let ep = plain_epoch(&u.state, None, Some(kem_public(2)));
    u.apply(ep.clone(), &o, &chains).unwrap();
    s.apply(ep, &o, &chains).unwrap();
    assert_eq!(u.state.head_hash(), s.state.head_hash());
    // fork detection
    let mut other = root(&[(&o, Role::Owner), (&a, Role::Writer)], &chains, 1);
    other
        .apply(invite(7, Role::Writer, true), &o, &chains)
        .unwrap();
    assert!(matches!(
        other.state.extends(&s.state.pin()),
        Err(PinError::Rollback { .. })
    ));
    let p2 = Pin {
        n: 2,
        hash: s.state.hash_at(2),
    };
    assert!(matches!(
        other.state.extends(&p2),
        Err(PinError::Fork { at: 2 })
    ));
    assert!(KeyringState::from_snapshot(&snap[1..]).is_err());
}

// ---------------------------------------------------------------- E-19 scenarios

/// One state-machine vector (E-19.10, E-19.12).
pub(crate) struct Case {
    pub name: &'static str,
    /// Account chains (entry bytes), for signer lookup.
    pub chains: Vec<Vec<Vec<u8>>>,
    /// Parent keyring entries (for `check_mounted_genesis`), if any.
    pub parent: Vec<Vec<u8>>,
    /// Entries applied first (must succeed); the first is the genesis.
    pub setup: Vec<Vec<u8>>,
    /// `apply` (or `genesis` when setup is empty) / `check_mounted_genesis`.
    pub op: &'static str,
    /// The entry under test.
    pub entry: Vec<u8>,
    /// Expected outcome.
    pub expect: String,
}

fn chains_from(c: &[Vec<Vec<u8>>]) -> Chains {
    let mut out = Chains::default();
    for entries in c {
        let (mut st, _) = AccountState::genesis(&entries[0]).expect("chain");
        for e in &entries[1..] {
            st.apply(e).expect("chain entry");
        }
        out.0.insert(st.account_id(), Arc::new(st));
    }
    out
}

fn replay(entries: &[Vec<u8>], chains: &Chains) -> KeyringState {
    let (mut st, _) = KeyringState::genesis(&entries[0], chains).expect("setup genesis");
    for e in &entries[1..] {
        st.apply(e, chains).expect("setup entry");
    }
    st
}

/// Runs a case from its bytes alone and describes the outcome.
pub(crate) fn run_case(c: &Case) -> String {
    let chains = chains_from(&c.chains);
    match c.op {
        "check_mounted_genesis" => {
            let parent = replay(&c.parent, &chains);
            let e: KeyringEntry = crate::codec::from_slice(&c.entry).expect("genesis");
            let KeyringBody::Genesis(g) = &e.body else {
                return "not a genesis".into();
            };
            match check_mounted_genesis(g, &parent, parent.len()) {
                Ok(()) => "ok".into(),
                Err(_) => "Err".into(),
            }
        }
        _ => {
            let r = if c.setup.is_empty() {
                KeyringState::genesis(&c.entry, &chains)
            } else {
                let mut st = replay(&c.setup, &chains);
                st.apply(&c.entry, &chains).map(|a| (st, a))
            };
            match r {
                Ok((st, a)) => match a.applied {
                    Applied::Epoch { recipients, .. } => format!(
                        "ok recipients={} pending={}",
                        recipients.len(),
                        st.pending_epoch()
                    ),
                    _ => format!("ok pending={}", st.pending_epoch()),
                },
                Err(e) => format!("Err({})", kind(&e)),
            }
        }
    }
}

fn case(
    name: &'static str,
    chains: &[&Account],
    parent: Option<&Space>,
    setup: &Space,
    entry: &KeyringEntry,
    expect: &str,
) -> Case {
    Case {
        name,
        chains: chains.iter().map(|a| a.entries.clone()).collect(),
        parent: parent.map(|p| p.entries.clone()).unwrap_or_default(),
        setup: setup.entries.clone(),
        op: "apply",
        entry: entry.to_cbor(),
        expect: expect.into(),
    }
}

/// E-19.10 promotion epoch 0 cases.
pub(crate) fn promotion_cases() -> Vec<Case> {
    let o = Account::person(1);
    let a = Account::person(2);
    let chains = Chains::of(&[&o, &a]);
    let accts = [&o, &a];
    let p = root(&[(&o, Role::Owner), (&a, Role::Admin)], &chains, 0x31);
    let pm = parent_mount(&p);
    let inh = |acc: &Account, r: Role| acc.record(r, true);
    let g = genesis_body(
        vec![inh(&o, Role::Owner), inh(&a, Role::Admin)],
        Some(p.state.space_id()),
        0x32,
    );
    let s = Space::create(g.clone(), &a, &chains).unwrap();
    let mut out = Vec::new();

    let e0 = |wraps: Vec<MemberWrap>, pw: Option<crate::keyring::ParentWrap>| {
        s.next_entry(KeyringBody::Epoch(epoch_body(0, wraps, None, pw, None)), &a)
    };
    let ok = e0(vec![], Some(parent_wrap(&pm)));
    // E-19.10: every epoch-0 body with empty wraps begins with these bytes
    let KeyringBody::Epoch(body) = &ok.body else {
        unreachable!()
    };
    assert_eq!(
        &body.to_cbor()[..14],
        &[
            0xa8, 0x65, b'e', b'p', b'o', b'c', b'h', 0x00, 0x65, b'w', b'r', b'a', b'p', b's'
        ][..]
    );
    assert_eq!(body.to_cbor()[14], 0x80);
    out.push(case(
        "epoch0_empty_wraps",
        &accts,
        None,
        &s,
        &ok,
        "ok recipients=0 pending=false",
    ));
    out.push(case(
        "epoch0_wrap_to_inherited",
        &accts,
        None,
        &s,
        &e0(vec![mw(&inh(&o, Role::Owner))], Some(parent_wrap(&pm))),
        "Err(Rule)",
    ));
    out.push(case(
        "epoch0_no_parent_wrap",
        &accts,
        None,
        &s,
        &e0(vec![], None),
        "Err(Rule)",
    ));
    let mut bad = parent_wrap(&pm);
    bad.mount_key_id = MountKeyId([0x77; 32]);
    out.push(case(
        "epoch0_bad_mount_key_id",
        &accts,
        None,
        &s,
        &e0(vec![], Some(bad)),
        "Err(Malformed)",
    ));

    let empty = Space {
        state: s.state.clone(),
        entries: vec![],
        log_seq: 0,
        log_head: HEAD_0,
    };
    let gcase = |name: &'static str, g: GenesisBody, expect: &str| Case {
        name,
        chains: accts.iter().map(|x| x.entries.clone()).collect(),
        parent: vec![],
        setup: vec![],
        op: "apply",
        entry: genesis_entry(g, &a).to_cbor(),
        expect: expect.into(),
    };
    let mut g1 = g.clone();
    g1.members.iter_mut().for_each(|m| {
        if m.member == MemberId::from(o.id) {
            m.first_epoch = 3;
        }
    });
    out.push(gcase(
        "genesis_inherited_first_epoch_3",
        g1,
        "Err(Malformed)",
    ));
    // S' without a parent: O direct, epoch 0 with wraps [] → Rule
    let g2 = genesis_body(vec![o.record(Role::Owner, false)], None, 0x33);
    let s2 = Space::create(g2, &o, &chains).unwrap();
    let e = s2.next_entry(
        KeyringBody::Epoch(epoch_body(0, vec![], None, None, None)),
        &o,
    );
    out.push(case(
        "root_epoch0_empty_wraps",
        &accts,
        None,
        &s2,
        &e,
        "Err(Rule)",
    ));
    let mut g3 = g.clone();
    g3.members.iter_mut().for_each(|m| {
        if m.member == MemberId::from(a.id) {
            m.inherited = false;
        }
    });
    out.push(gcase("genesis_parent_direct_member", g3, "Err(Malformed)"));
    // an added inherited link record
    let kp = kem_public(0x44);
    let lid = ids::link_id(&kp);
    let mut g4 = g.clone();
    g4.members.push(MemberRecord {
        kind: MemberKind::Link,
        link: Some(crate::keyring::LinkKeys {
            kem_public: kp,
            sig_public: None,
            bearer_hash: Hash32([1; 32]),
        }),
        role: Role::Reader,
        key_id: KeyId(lid.0),
        member: lid,
        expires: None,
        key_gen: 0,
        chain_len: 0,
        inherited: true,
        byte_limit: None,
        first_epoch: 0,
        checkpointer: false,
    });
    g4.members.sort_by_key(|m| m.member);
    out.push(gcase("genesis_inherited_link", g4, "Err(Malformed)"));
    // check_mounted_genesis
    out.push(Case {
        name: "check_mounted_genesis_ok",
        chains: accts.iter().map(|x| x.entries.clone()).collect(),
        parent: p.entries.clone(),
        setup: vec![],
        op: "check_mounted_genesis",
        entry: genesis_entry(g.clone(), &a).to_cbor(),
        expect: "ok".into(),
    });
    let mut g5 = g.clone();
    g5.members.iter_mut().for_each(|m| {
        if m.member == MemberId::from(a.id) {
            m.role = Role::Reader;
            m.checkpointer = false;
        }
    });
    out.push(Case {
        name: "check_mounted_genesis_role_differs",
        chains: accts.iter().map(|x| x.entries.clone()).collect(),
        parent: p.entries.clone(),
        setup: vec![],
        op: "check_mounted_genesis",
        entry: genesis_entry(g5, &o).to_cbor(),
        expect: "Err".into(),
    });
    let _ = empty;
    out
}

/// E-19.12 MemberAdd classification and mount rotation cases.
pub(crate) fn member_add_cases() -> Vec<Case> {
    let o = Account::person(1);
    let b = Account::person(3);
    let chains = Chains::of(&[&o, &b]);
    let accts = [&o, &b];
    let t = root(&[(&o, Role::Owner)], &chains, 0x41);
    let d = child(&t, &o, &chains, 0x42);
    let mut out = Vec::new();

    let mut rb = b.record(Role::Writer, false);
    rb.first_epoch = 1;
    let add_hl = t.next_entry(add(rb.clone(), vec![], None), &o);
    out.push(case(
        "t_historyless_add",
        &accts,
        None,
        &t,
        &add_hl,
        "ok pending=true",
    ));
    let mut t1 = Space {
        state: t.state.clone(),
        entries: t.entries.clone(),
        log_seq: 0,
        log_head: HEAD_0,
    };
    t1.apply_entry(&add_hl, &chains).unwrap();
    let e_ok = t1.next_entry(break_epoch(&t1.state, None, Some(kem_public(0x43))), &o);
    out.push(case(
        "t_break_epoch",
        &accts,
        None,
        &t1,
        &e_ok,
        "ok recipients=2 pending=false",
    ));
    let e_nomount = t1.next_entry(break_epoch(&t1.state, None, None), &o);
    out.push(case(
        "t_break_epoch_no_mount",
        &accts,
        None,
        &t1,
        &e_nomount,
        "Err(Rule)",
    ));
    let e_wrap = t1.next_entry(plain_epoch(&t1.state, None, Some(kem_public(0x43))), &o);
    out.push(case(
        "t_history_wrap_after_historyless",
        &accts,
        None,
        &t1,
        &e_wrap,
        "Err(Rule)",
    ));
    let inv_after = t1.next_entry(invite(5, Role::Reader, true), &o);
    out.push(case(
        "t_other_entry_after_historyless",
        &accts,
        None,
        &t1,
        &inv_after,
        "Err(Rule)",
    ));

    let mut rb0 = rb.clone();
    rb0.first_epoch = 0;
    out.push(case(
        "t_historyless_first_epoch_0",
        &accts,
        None,
        &t,
        &t.next_entry(add(rb0, vec![], None), &o),
        "Err(Rule)",
    ));
    let bridge_only = vec![KeyWrap {
        r#type: WrapType::Bridge,
        epoch: 0,
        wrapped: fake_kem_wrap(),
    }];
    out.push(case(
        "t_bridge_wrap_only",
        &accts,
        None,
        &t,
        &t.next_entry(add(b.record(Role::Writer, false), bridge_only, None), &o),
        "Err(Rule)",
    ));
    out.push(case(
        "t_with_history",
        &accts,
        None,
        &t,
        &t.next_entry(add(b.record(Role::Writer, false), vec![sek(0)], None), &o),
        "ok pending=false",
    ));
    out.push(case(
        "t_sek_for_future_epoch",
        &accts,
        None,
        &t,
        &t.next_entry(
            add(b.record(Role::Writer, false), vec![sek(0), sek(1)], None),
            &o,
        ),
        "Err(Rule)",
    ));
    let mut ti = Space {
        state: t.state.clone(),
        entries: t.entries.clone(),
        log_seq: 0,
        log_head: HEAD_0,
    };
    ti.apply(invite(1, Role::Writer, true), &o, &chains)
        .unwrap();
    out.push(case(
        "t_invite_with_history_but_no_wraps",
        &accts,
        None,
        &ti,
        &ti.next_entry(add(rb.clone(), vec![], Some(InviteId([1; 16]))), &o),
        "Err(Rule)",
    ));

    // D: inherited add of B, then a bridge epoch
    let rbi = b.record(Role::Writer, true);
    let dadd = d.next_entry(add(rbi.clone(), vec![], None), &o);
    out.push(case(
        "d_inherited_add",
        &accts,
        Some(&t),
        &d,
        &dadd,
        "ok pending=false",
    ));
    let mut d1 = Space {
        state: d.state.clone(),
        entries: d.entries.clone(),
        log_seq: 0,
        log_head: HEAD_0,
    };
    d1.apply_entry(&dadd, &chains).unwrap();
    let pm = parent_mount(&t);
    let e = d1.next_entry(break_epoch(&d1.state, Some(&pm), None), &o);
    out.push(case(
        "d_break_epoch_no_mount",
        &accts,
        Some(&t),
        &d1,
        &e,
        "Err(Rule)",
    ));
    let e = d1.next_entry(
        break_epoch(&d1.state, Some(&pm), Some(kem_public(0x45))),
        &o,
    );
    out.push(case(
        "d_break_epoch",
        &accts,
        Some(&t),
        &d1,
        &e,
        "ok recipients=0 pending=false",
    ));
    // bridge parent_wrap to another key than epoch e-1's (E-2.9 item 5)
    let mut body = match break_epoch(&d1.state, Some(&pm), Some(kem_public(0x45))) {
        KeyringBody::Epoch(b) => b,
        _ => unreachable!(),
    };
    if let Some(crate::keyring::History::Bridge {
        parent_wrap: pw, ..
    }) = &mut body.history
    {
        *pw = Some(parent_wrap(&kem_public(0x46)));
    }
    let e = d1.next_entry(KeyringBody::Epoch(body), &o);
    out.push(case(
        "d_bridge_parent_key_differs",
        &accts,
        Some(&t),
        &d1,
        &e,
        "Err(Rule)",
    ));
    out.push(case(
        "d_inherited_add_with_wraps",
        &accts,
        Some(&t),
        &d,
        &d.next_entry(add(rbi, vec![sek(0)], None), &o),
        "Err(Rule)",
    ));
    // an inherited add in a root space
    out.push(case(
        "t_inherited_add_without_parent",
        &accts,
        None,
        &t,
        &t.next_entry(add(b.record(Role::Writer, true), vec![], None), &o),
        "Err(Rule)",
    ));
    out
}

/// E-21 common properties: a clone shares every collection (O(1)); applying to the clone
/// copies on write and leaves the original untouched.
#[test]
fn clone_is_shared_until_written() {
    let o = Account::person(1);
    let chains = Chains::of(&[&o]);
    let s = root(&[(&o, Role::Owner)], &chains, 1);
    let mut c = Space {
        state: s.state.clone(),
        entries: s.entries.clone(),
        log_seq: s.log_seq,
        log_head: s.log_head,
    };
    assert!(Arc::ptr_eq(&s.state.entries, &c.state.entries));
    assert!(Arc::ptr_eq(&s.state.members, &c.state.members));
    assert!(Arc::ptr_eq(&s.state.epochs, &c.state.epochs));
    assert!(Arc::ptr_eq(&s.state.policies, &c.state.policies));
    c.apply(KeyringBody::Policy(PolicyBody::default()), &o, &chains)
        .unwrap();
    assert_eq!(c.state.len(), s.state.len() + 1);
    assert_eq!(s.state.len(), 2);
    assert_eq!(s.state.policies.len(), 0);
    assert_eq!(c.state.policies.len(), 1);
    // untouched collections stay shared
    assert!(Arc::ptr_eq(&s.state.members, &c.state.members));
    assert!(Arc::ptr_eq(&s.state.epochs, &c.state.epochs));
    assert!(!Arc::ptr_eq(&s.state.entries, &c.state.entries));
}

// ---------------------------------------------------------------- final review SEC-1, SEC-4

/// `a` signing with another of its devices.
fn via(a: &Account, d: Dev) -> Account {
    Account {
        id: a.id,
        state: a.state.clone(),
        entries: a.entries.clone(),
        dev: d,
        primary: fsync_crypto::kem::KemKeyPair::from_seed(&seed(0x99)),
        master: None,
    }
}

/// `enroll-device` of `d` signed by `d` itself with no grants (E-5.1 self-enrollment; the
/// server can append this to any chain).
fn self_enroll(a: &mut Account, d: &Dev) {
    let e = a.next_entry(
        crate::chain::ChainBody::EnrollDevice(crate::chain::EnrollDeviceBody {
            device: d.keys("srv"),
            grants: vec![],
            client_id: "c".into(),
        }),
        crate::chain::Signer::Device(d.id),
        &d.sig,
    );
    a.apply_entry(&e).unwrap();
}

/// SEC-1 (spec 2: the server MUST NOT forge committed data; spec 4.2 "Authority": "A device
/// holding only another key can affect nothing outside it"; API "Authorization"): a device
/// the server self-enrolled into admin A's chain holds no key the membership names, so it
/// cannot sign A's keyring entries (an epoch with a server-chosen SEK), a genesis, or a
/// batch, under either policy. Once granted the named key it can.
#[test]
fn self_enrolled_device_cannot_sign_for_member() {
    let o = Account::person(1);
    let mut a = Account::person(2);
    let b = Account::person(3);
    let srv = Dev::new(0x66);
    self_enroll(&mut a, &srv);
    let chains = Chains::of(&[&o, &a, &b]);
    let mut s = root(
        &[(&o, Role::Owner), (&a, Role::Admin), (&b, Role::Writer)],
        &chains,
        1,
    );
    let forger = via(&a, Dev::new(0x66));
    let not_held = KeyringError::Signer(SignerError::KeyNotHeld);
    // keyring entries: epoch (attacker-chosen SEK), invite
    let ep = plain_epoch(&s.state, None, None);
    assert_eq!(s.expect_err(ep.clone(), &forger, &chains), not_held);
    assert_eq!(
        s.expect_err(ep.clone(), &forger, &ServerChains(&chains)),
        not_held
    );
    assert_eq!(
        s.expect_err(invite(1, Role::Reader, true), &forger, &chains),
        not_held
    );
    // the requirement names the key the device must hold
    let req = s
        .state
        .signer_requirement(&s.next_entry(ep.clone(), &forger).to_cbor())
        .unwrap();
    assert_eq!(req.key, Some((a.primary_key_id(), 0)));
    // genesis of a space owned by A, signed by the self-enrolled device
    let g = genesis_body(vec![a.record(Role::Owner, false)], None, 9);
    assert_eq!(
        Space::create(g.clone(), &forger, &chains).err(),
        Some(not_held.clone())
    );
    let req =
        KeyringState::genesis_signer_requirement(&genesis_entry(g, &forger).to_cbor()).unwrap();
    assert_eq!(req.key, Some((a.primary_key_id(), 0)));
    // batches (spec 6.5 step 2): member_signer_key at keyring_len
    let k = s.state.len();
    assert_eq!(
        s.state.member_signer_key(k, &a.id, &srv.id, &chains).err(),
        Some(SignerError::KeyNotHeld)
    );
    assert!(
        s.state
            .member_signer_key(k, &a.id, &a.dev.id, &chains)
            .is_ok()
    );
    // a non-member holds no key the (absent) membership names
    let x = Account::person(9);
    let chains_x = Chains::of(&[&o, &a, &b, &x]);
    assert_eq!(
        s.state
            .member_signer_key(k, &x.id, &x.dev.id, &chains_x)
            .err(),
        Some(SignerError::KeyNotHeld)
    );
    // once a holder grants it the primary key, the device may sign
    a.append(crate::chain::ChainBody::GrantKey(
        crate::chain::GrantKeyBody {
            key_id: a.primary_key_id(),
            device_id: srv.id,
            generation: 0,
            wrapped_private: fake_kem_wrap(),
        },
    ))
    .unwrap();
    let chains = Chains::of(&[&o, &a, &b]);
    let forger = via(&a, Dev::new(0x66));
    assert!(
        s.state
            .member_signer_key(k, &a.id, &srv.id, &chains)
            .is_ok()
    );
    s.apply(ep, &forger, &chains).unwrap();
}

/// SEC-1: key holding is checked against the named `key_gen`, time-tolerantly for the client
/// (a device granted that generation or a later one, like C-6.7's removal rule), currently
/// for the server (current holder of the current generation).
#[test]
fn signer_key_generation() {
    let o = Account::person(1);
    let mut a = Account::person(2);
    let d2 = Dev::new(0x12);
    a.append(crate::chain::ChainBody::EnrollDevice(
        crate::chain::EnrollDeviceBody {
            device: d2.keys("2"),
            grants: vec![primary_grant(&a)],
            client_id: "c".into(),
        },
    ))
    .unwrap();
    let chains = Chains::of(&[&o, &a]);
    let mut s = root(&[(&o, Role::Owner), (&a, Role::Admin)], &chains, 1);
    // rotate the primary to generation 1 for the first device only
    a.append(crate::chain::ChainBody::RotateKey(
        crate::chain::RotateKeyBody {
            grants: vec![crate::chain::HolderGrant {
                device_id: a.dev.id,
                wrapped_private: fake_kem_wrap(),
            }],
            key_id: a.primary_key_id(),
            public: kem_public(0x73),
            rewraps: vec![],
            generation: 1,
            wrapped_to_primary: None,
        },
    ))
    .unwrap();
    let chains = Chains::of(&[&o, &a]);
    let signer = via(&a, Dev::new(0x12));
    // the record still names generation 0, which d2 held: the client accepts
    s.apply(invite(1, Role::Reader, true), &signer, &chains)
        .unwrap();
    // the server requires the current generation
    assert_eq!(
        s.expect_err(
            invite(2, Role::Reader, true),
            &signer,
            &ServerChains(&chains)
        ),
        KeyringError::Signer(SignerError::KeyNotHeld)
    );
    // A's account-key moves the record to generation 1, which d2 never held
    let ak = KeyringBody::AccountKey(AccountKeyBody {
        key_id: a.primary_key_id(),
        public: kem_public(0x73),
        key_gen: 1,
        chain_len: a.state.len(),
    });
    s.apply(ak, &a, &chains).unwrap();
    assert_eq!(
        s.expect_err(invite(2, Role::Reader, true), &signer, &chains),
        KeyringError::Signer(SignerError::KeyNotHeld)
    );
    s.apply(invite(2, Role::Reader, true), &a, &chains).unwrap();
}

/// SEC-4 (spec 7.5 "The parent's admins are inherited admins of S′ and cannot be removed
/// there"; spec 7.3 clients verify the whole keyring; E-6.4): a direct admin of S′ cannot
/// remove or change an inherited member; an inherited admin or the owner can (they mirror
/// an ancestor's change, S-9.3.2). Direct members stay under the direct admins' control.
#[test]
fn inherited_members_changed_only_from_above() {
    let o = Account::person(1);
    let alice = Account::person(2);
    let bob = Account::person(3);
    let carol = Account::person(4);
    let dave = Account::person(5);
    let chains = Chains::of(&[&o, &alice, &bob, &carol, &dave]);
    let t = root(
        &[
            (&o, Role::Owner),
            (&alice, Role::Admin),
            (&bob, Role::Admin),
        ],
        &chains,
        1,
    );
    let pm = parent_mount(&t);
    let mut d = child(&t, &o, &chains, 2);
    // Carol and Dave: direct members of the child only (with history)
    let cur = d.state.current_epoch().unwrap();
    let mut rc = carol.record(Role::Admin, false);
    rc.first_epoch = cur;
    d.apply(add(rc, vec![sek(cur)], None), &o, &chains).unwrap();
    let mut rd = dave.record(Role::Writer, false);
    rd.first_epoch = cur;
    d.apply(add(rd.clone(), vec![sek(cur)], None), &o, &chains)
        .unwrap();
    let rule_err = |e: KeyringError| matches!(e, KeyringError::Rule(m) if m.contains("spec 7.5"));
    // Carol (direct admin) removes or demotes Alice (inherited admin) → Rule
    assert!(rule_err(d.expect_err(remove(&alice), &carol, &chains)));
    let demoted = MemberRecord {
        role: Role::Reader,
        checkpointer: false,
        ..alice.record(Role::Admin, true)
    };
    let change = |r: MemberRecord| KeyringBody::Member(MemberBody::Change { record: r });
    assert!(rule_err(d.expect_err(
        change(demoted.clone()),
        &carol,
        &chains
    )));
    // ... but manages direct members
    let mut rd2 = rd.clone();
    rd2.role = Role::Reader;
    d.apply(change(rd2), &carol, &chains).unwrap();
    // an inherited admin (Bob) mirrors the parent's change of Alice
    d.apply(change(demoted), &bob, &chains).unwrap();
    // the owner mirrors the parent's removal of Alice
    let ap = d.apply(remove(&alice), &o, &chains).unwrap();
    assert!(matches!(ap.applied, Applied::MemberRemove { ref before } if before.inherited));
    let e = plain_epoch(&d.state, Some(&pm), Some(kem_public(0x31)));
    d.apply(e, &o, &chains).unwrap();
    // Carol may still remove the direct member Dave
    d.apply(remove(&dave), &carol, &chains).unwrap();
}

/// A lookup that reports the signature of one exact entry as already verified
/// (`SignerLookup::sig_preverified`, server.md implementation note server-review-1).
struct Preverified<'a> {
    chains: &'a Chains,
    entry: Vec<u8>,
}

impl SignerLookup for Preverified<'_> {
    fn signer_key(
        &self,
        account: &AccountId,
        device: &DeviceId,
        min_chain_len: u32,
    ) -> Result<SigPublicKey, SignerError> {
        self.chains.signer_key(account, device, min_chain_len)
    }

    fn check_key_held(
        &self,
        account: &AccountId,
        device: &DeviceId,
        key_id: &KeyId,
        key_gen: u32,
        min_chain_len: u32,
    ) -> Result<(), SignerError> {
        self.chains
            .check_key_held(account, device, key_id, key_gen, min_chain_len)
    }

    fn sig_preverified(&self, entry: &[u8], _pk: &SigPublicKey) -> bool {
        entry == self.entry.as_slice()
    }
}

/// `sig_preverified` skips only the signature check of the exact bytes it names: by
/// default a bad signature is `BadSignature`; another entry is still verified; signer
/// lookup, who-may-sign and key holding still apply to a pre-verified entry.
#[test]
fn preverified_signature_skips_only_the_signature() {
    let o = Account::person(1);
    let a = Account::person(2);
    let w = Account::person(3);
    let x = Account::person(4);
    let chains = Chains::of(&[&o, &a, &w]);
    let recs = || {
        vec![
            o.record(Role::Owner, false),
            a.record(Role::Admin, false),
            w.record(Role::Writer, false),
        ]
    };
    let mut e = genesis_entry(genesis_body(recs(), None, 1), &o);
    e.sig.0[77] ^= 1;
    let bad = e.to_cbor();
    assert_eq!(
        KeyringState::genesis(&bad, &chains).unwrap_err(),
        KeyringError::BadSignature
    );
    let pre = Preverified {
        chains: &chains,
        entry: bad.clone(),
    };
    assert!(KeyringState::genesis(&bad, &pre).is_ok());
    // Other bytes are verified as usual.
    let mut e2 = genesis_entry(genesis_body(recs(), None, 1), &a);
    e2.sig.0[5] ^= 1;
    assert_eq!(
        KeyringState::genesis(&e2.to_cbor(), &pre).unwrap_err(),
        KeyringError::BadSignature
    );
    // Who may sign still applies.
    let wb = genesis_entry(genesis_body(recs(), None, 1), &w).to_cbor();
    let pre = Preverified {
        chains: &chains,
        entry: wb.clone(),
    };
    assert_eq!(
        KeyringState::genesis(&wb, &pre).unwrap_err(),
        KeyringError::NotAdmin
    );
    // Signer lookup still applies.
    let xb = genesis_entry(genesis_body(recs(), None, 1), &x).to_cbor();
    let pre = Preverified {
        chains: &chains,
        entry: xb.clone(),
    };
    assert_eq!(
        KeyringState::genesis(&xb, &pre).unwrap_err(),
        KeyringError::Signer(SignerError::UnknownAccount)
    );
}

#[test]
fn server_grant_is_owner_only_scoped_and_verified_at_the_signed_prefix() {
    let owner = Account::person(1);
    let admin = Account::person(2);
    let mut person = Account::person(3);
    let machine = Account::machine(4, owner.id);
    let reader = Account::person(5);
    let pending = Dev::new(6);
    self_enroll(&mut person, &pending);
    let chains = Chains::of(&[&owner, &admin, &person, &machine, &reader]);
    let rec = MemberRecord::server(KeyId([9; 32]), Role::Writer);
    let grant = add(rec.clone(), vec![sek(0)], None);
    let mut vault = root(&[(&owner, Role::Owner)], &chains, 1);
    vault.expect_err(grant.clone(), &owner, &chains);
    let mut genesis = genesis_body(
        vec![
            owner.record(Role::Owner, false),
            admin.record(Role::Admin, false),
            reader.record(Role::Reader, false),
        ],
        None,
        2,
    );
    genesis.confidentiality = Confidentiality::Plaintext;
    let mut s = Space::create(genesis, &owner, &chains).unwrap();
    s.apply(plain_epoch(&s.state, None, None), &owner, &chains)
        .unwrap();
    s.expect_err(grant.clone(), &admin, &chains);
    for invalid in [
        MemberRecord {
            role: Role::Admin,
            checkpointer: true,
            ..rec.clone()
        },
        MemberRecord {
            inherited: true,
            ..rec.clone()
        },
        MemberRecord {
            member: MemberId::from(person.id),
            ..rec.clone()
        },
        MemberRecord {
            checkpointer: true,
            ..rec.clone()
        },
        MemberRecord {
            first_epoch: 1,
            ..rec.clone()
        },
    ] {
        s.expect_err(add(invalid, vec![sek(0)], None), &owner, &chains);
    }
    s.apply(grant, &owner, &chains).unwrap();
    let space_id = s.state.space_id();
    let batch = |a: &Account, k: u32| Batch {
        ops: vec![],
        sig: Bytes::default(),
        root: Hash32::default(),
        suite: 1,
        seen_seq: 0,
        space_id,
        device_id: a.dev.id,
        seen_head: HEAD_0,
        account_id: a.id,
        device_seq: 1,
        keyring_len: k,
    };
    let b = batch(&person, 3);
    let denied = Err(BatchError::NotWriter);
    assert_eq!(
        s.state
            .check_batch_author_for(&batch(&person, 2), &person.state),
        denied
    );
    assert_eq!(s.state.check_batch_author_for(&b, &person.state), Ok(()));
    assert_eq!(s.state.check_batch_author_for(&b, &admin.state), denied);
    assert_eq!(
        s.state.check_batch_author_for(
            &Batch {
                device_id: pending.id,
                ..b.clone()
            },
            &person.state
        ),
        denied
    );
    assert_eq!(
        s.state
            .check_batch_author_for(&batch(&machine, 3), &machine.state),
        denied
    );
    assert_eq!(
        s.state
            .check_batch_author_for(&batch(&reader, 3), &reader.state),
        denied
    );
    assert_eq!(s.state.role_at(3, &MemberId::from(person.id)), None);
    let change = KeyringBody::Member(MemberBody::Change {
        record: MemberRecord {
            role: Role::Reader,
            ..rec.clone()
        },
    });
    s.expect_err(change.clone(), &admin, &chains);
    s.apply(change, &owner, &chains).unwrap();
    let restored = KeyringState::from_snapshot(&s.state.to_snapshot()).unwrap();
    assert_eq!(
        restored.check_batch_author_for(&batch(&person, 4), &person.state),
        denied
    );
    assert_eq!(restored.check_batch_author_for(&b, &person.state), Ok(()));
    let remove = KeyringBody::Member(MemberBody::Remove { member: rec.member });
    s.expect_err(remove.clone(), &admin, &chains);
    s.apply(remove, &owner, &chains).unwrap();
    s.apply(
        plain_epoch(&s.state, None, Some(kem_public(77))),
        &owner,
        &chains,
    )
    .unwrap();
    assert!(s.state.server_access_at(6).is_none());
    assert!(s.state.server_access_at(3).is_some());
}
