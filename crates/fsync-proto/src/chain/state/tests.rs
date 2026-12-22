use super::*;
use crate::chain::{
    AddKeyBody, EnrollDeviceBody, GrantKeyBody, HolderGrant, KeyGrant, MasterKeyBody, RecoveryWrap,
    RegisterMachineBody, RemoveDeviceBody, RevokeMachineBody, RotateKeyBody,
};
use crate::codec::Encode;
use crate::ids::Hash32;
use crate::testutil::*;
use fsync_crypto::sig::SigKeyPair;

fn enroll(a: &Account, d: &Dev, grants: Vec<KeyGrant>) -> ChainBody {
    ChainBody::EnrollDevice(EnrollDeviceBody {
        device: d.keys("second"),
        grants,
        client_id: "org.example.app".into(),
    })
    .clone_with_account(a)
}

trait CloneWith {
    fn clone_with_account(self, a: &Account) -> Self;
}
impl CloneWith for ChainBody {
    fn clone_with_account(self, _a: &Account) -> Self {
        self
    }
}

fn primary_grant(a: &Account) -> KeyGrant {
    KeyGrant {
        key_id: a.primary_key_id(),
        generation: a
            .state
            .current_generation(&a.primary_key_id())
            .unwrap()
            .generation,
        wrapped_private: fake_kem_wrap(),
    }
}

fn add_key(
    label: &str,
    kem_seed: u8,
    holders: &[DeviceId],
    recoverable: bool,
) -> (ChainBody, KeyId) {
    let pk = kem_public(kem_seed);
    let key_id = ids::key_id(&pk);
    let mut holders = holders.to_vec();
    holders.sort();
    (
        ChainBody::AddKey(AddKeyBody {
            label: label.into(),
            grants: holders
                .iter()
                .map(|d| HolderGrant {
                    device_id: *d,
                    wrapped_private: fake_kem_wrap(),
                })
                .collect(),
            key_id,
            public: pk,
            recoverable,
            wrapped_to_primary: recoverable.then(fake_kem_wrap),
        }),
        key_id,
    )
}

/// spec 4.2 / encoding E-4: account_id = H(ACCOUNT_ID, entry 0); entry 0 signed by its
/// first device; a bad signature is Unauthorized.
#[test]
fn genesis_rules() {
    let a = Account::person(1);
    assert_eq!(a.id, ids::account_id_of_bytes(&a.entries[0]));
    assert_eq!(a.state.len(), 1);
    assert!(a.state.device_current(&a.dev.id));
    assert!(a.state.is_primary_holder(&a.dev.id));
    assert!(a.state.master_public().is_some());
    assert!(a.state.machine_owner().is_none());
    // tampered signature
    let mut e: ChainEntry = crate::codec::from_slice(&a.entries[0]).unwrap();
    e.sig.0[100] ^= 1;
    assert!(matches!(
        AccountState::genesis(&e.to_cbor()),
        Err(ChainError::Unauthorized)
    ));
    // tampered body (label) without re-signing
    let mut e: ChainEntry = crate::codec::from_slice(&a.entries[0]).unwrap();
    if let ChainBody::Create(c) = &mut e.body {
        c.device.label = "evil".into();
    }
    assert!(matches!(
        AccountState::genesis(&e.to_cbor()),
        Err(ChainError::Unauthorized)
    ));
    // an entry that is not entry 0
    let mut b = a;
    let e1 = b.next_entry(
        ChainBody::RemoveDevice(RemoveDeviceBody {
            device_id: DeviceId([1; 16]),
        }),
        Signer::Device(b.dev.id),
        &b.dev.sig,
    );
    assert!(matches!(
        AccountState::genesis(&e1.to_cbor()),
        Err(ChainError::Stale { expected_n: 0 })
    ));
    assert!(matches!(
        b.state.apply(&b.entries[0].clone()),
        Err(ChainError::Stale { .. })
    ));
}

/// API "Who may sign" enroll-device: a primary holder approving; a self-enrollment with no
/// grants; master; others rejected.
#[test]
fn enroll_device_authority() {
    let mut a = Account::person(1);
    let d2 = Dev::new(2);
    let g = primary_grant(&a);
    let r = a.append(enroll(&a, &d2, vec![g])).unwrap();
    assert_eq!(r.kind, ChainKind::EnrollDevice);
    assert!(a.state.holds_key(&d2.id, &a.primary_key_id()));
    assert!(a.state.is_primary_holder(&d2.id));
    let grants: Vec<_> = a.state.grants_to(&d2.id).collect();
    assert_eq!(grants.len(), 1);
    assert_eq!(grants[0].0, a.primary_key_id());
    assert_eq!(a.state.enrolled_by(1), Some(d2.id));

    // self-enrollment, no grants
    let d3 = Dev::new(3);
    let e = a.next_entry(enroll(&a, &d3, vec![]), Signer::Device(d3.id), &d3.sig);
    let r = a.apply_entry(&e).unwrap();
    assert!(r.self_enrollment);
    assert!(a.state.device_current(&d3.id));
    assert!(!a.state.is_primary_holder(&d3.id));

    // self-enrollment with grants → Unauthorized
    let d4 = Dev::new(4);
    let e = a.next_entry(
        enroll(&a, &d4, vec![primary_grant(&a)]),
        Signer::Device(d4.id),
        &d4.sig,
    );
    assert_eq!(a.apply_entry(&e).unwrap_err(), ChainError::Unauthorized);

    // d3 (not a primary holder) approves d4 → Unauthorized (spec 4.2 Authority)
    let e = a.next_entry(enroll(&a, &d4, vec![]), Signer::Device(d3.id), &d3.sig);
    assert_eq!(a.apply_entry(&e).unwrap_err(), ChainError::Unauthorized);

    // master enrolls (recovery)
    let m = SigKeyPair::from_seed(&seed(1u8.wrapping_add(0x20)));
    let e = a.next_entry(enroll(&a, &d4, vec![primary_grant(&a)]), Signer::Master, &m);
    a.apply_entry(&e).unwrap();
    assert!(a.state.is_primary_holder(&d4.id));

    // a device cannot be enrolled twice
    let e = a.next_entry(
        enroll(&a, &d4, vec![]),
        Signer::Device(a.dev.id),
        &a.dev.sig,
    );
    assert_eq!(
        a.apply_entry(&e).unwrap_err(),
        ChainError::Rule("device already enrolled")
    );

    // grant of a stale generation → Rule
    let d5 = Dev::new(5);
    let mut g = primary_grant(&a);
    g.generation = 7;
    let e = a.next_entry(
        enroll(&a, &d5, vec![g]),
        Signer::Device(a.dev.id),
        &a.dev.sig,
    );
    assert!(matches!(
        a.apply_entry(&e).unwrap_err(),
        ChainError::Rule(_)
    ));

    // master may only sign enroll-device and master-key
    let e = a.next_entry(
        ChainBody::RemoveDevice(RemoveDeviceBody { device_id: d3.id }),
        Signer::Master,
        &m,
    );
    assert_eq!(a.apply_entry(&e).unwrap_err(), ChainError::Unauthorized);
}

/// spec 4.2: machine accounts have no master key; master entries are rejected.
#[test]
fn machine_account() {
    let owner = Account::person(1);
    let mut m = Account::machine(9, owner.id);
    assert_eq!(m.state.machine_owner(), Some(owner.id));
    assert!(m.state.master_public().is_none());
    let k = SigKeyPair::from_seed(&seed(0x55));
    let e = m.next_entry(
        ChainBody::EnrollDevice(EnrollDeviceBody {
            device: Dev::new(10).keys("x"),
            grants: vec![],
            client_id: "c".into(),
        }),
        Signer::Master,
        &k,
    );
    assert_eq!(m.apply_entry(&e).unwrap_err(), ChainError::Unauthorized);
    let r = m.append(ChainBody::MasterKey(MasterKeyBody {
        master_public: Bytes(k.public_key().as_bytes().to_vec()),
        master_kem_public: Some(kem_public(3)),
    }));
    assert_eq!(
        r.unwrap_err(),
        ChainError::Rule("machine accounts have no master key")
    );
}

/// API "Who may sign": add-key by any enrolled device; grant-key / rotate-key by a holder.
#[test]
fn keys_lifecycle() {
    let mut a = Account::person(1);
    let d2 = Dev::new(2);
    a.append(enroll(&a, &d2, vec![])).unwrap();
    // d2 adds its own key, recoverable
    let (body, k) = add_key("own", 0x61, &[d2.id], true);
    let e = a.next_entry(body.clone(), Signer::Device(d2.id), &d2.sig);
    a.apply_entry(&e).unwrap();
    assert!(a.state.holds_key(&d2.id, &k));
    assert!(!a.state.holds_key(&a.dev.id, &k));
    let info = a.state.key(&k).unwrap();
    assert!(info.recoverable && !info.primary);
    assert_eq!(info.current().wrapped_to_primary.as_ref().unwrap().1, 0);
    // duplicate key
    let e = a.next_entry(body, Signer::Device(d2.id), &d2.sig);
    assert_eq!(
        a.apply_entry(&e).unwrap_err(),
        ChainError::Rule("key already exists")
    );
    // grant-key by a non-holder → Unauthorized
    let gk = ChainBody::GrantKey(GrantKeyBody {
        key_id: k,
        device_id: a.dev.id,
        generation: 0,
        wrapped_private: fake_kem_wrap(),
    });
    assert_eq!(a.append(gk.clone()).unwrap_err(), ChainError::Unauthorized);
    // by the holder → ok
    let e = a.next_entry(gk.clone(), Signer::Device(d2.id), &d2.sig);
    a.apply_entry(&e).unwrap();
    assert!(a.state.holds_key(&a.dev.id, &k));
    // again → already holds
    let e = a.next_entry(gk, Signer::Device(d2.id), &d2.sig);
    assert!(matches!(
        a.apply_entry(&e).unwrap_err(),
        ChainError::Rule(_)
    ));
    // rotate own key: generation 1, wrapped_to_primary required (recoverable)
    let pk1 = kem_public(0x62);
    let a_dev = a.dev.id;
    let rot = |g: u32, w: Option<Bytes>, rewraps: Vec<RecoveryWrap>| {
        ChainBody::RotateKey(RotateKeyBody {
            grants: {
                let mut v = vec![
                    HolderGrant {
                        device_id: d2.id,
                        wrapped_private: fake_kem_wrap(),
                    },
                    HolderGrant {
                        device_id: a_dev,
                        wrapped_private: fake_kem_wrap(),
                    },
                ];
                v.sort_by_key(|g| g.device_id);
                v
            },
            key_id: k,
            public: pk1.clone(),
            rewraps,
            generation: g,
            wrapped_to_primary: w,
        })
    };
    assert!(matches!(
        a.append(rot(2, Some(fake_kem_wrap()), vec![])).unwrap_err(),
        ChainError::Rule(_)
    ));
    assert!(matches!(
        a.append(rot(1, None, vec![])).unwrap_err(),
        ChainError::Rule(_)
    ));
    let rw = RecoveryWrap {
        key_id: k,
        wrapped: fake_kem_wrap(),
        generation: 0,
    };
    assert!(matches!(
        a.append(rot(1, Some(fake_kem_wrap()), vec![rw]))
            .unwrap_err(),
        ChainError::Rule("rewraps only in a primary rotation")
    ));
    let before = a.state.len();
    a.append(rot(1, Some(fake_kem_wrap()), vec![])).unwrap();
    assert_eq!(a.state.len(), before + 1);
    assert_eq!(a.state.current_generation(&k).unwrap().generation, 1);
    // generation_at: as of the prefix before the rotation, generation 0
    assert_eq!(a.state.generation_at(&k, before).unwrap().generation, 0);
    assert_eq!(a.state.generation_at(&k, before + 1).unwrap().generation, 1);
}

/// encoding E-5.2: a primary rotation re-wraps exactly every recoverable key (E-17 issue
/// 16), at its current generation, sorted by key_id.
#[test]
fn primary_rotation_rewraps() {
    let mut a = Account::person(1);
    let (b1, k1) = add_key("r1", 0x71, &[a.dev.id], true);
    let (b2, _k2) = add_key("apart", 0x72, &[a.dev.id], false);
    a.append(b1).unwrap();
    a.append(b2).unwrap();
    let p = a.primary_key_id();
    let dev_id = a.dev.id;
    let mk = |rewraps: Vec<RecoveryWrap>, w: Option<Bytes>| {
        ChainBody::RotateKey(RotateKeyBody {
            grants: vec![HolderGrant {
                device_id: dev_id,
                wrapped_private: fake_kem_wrap(),
            }],
            key_id: p,
            public: kem_public(0x73),
            rewraps,
            generation: 1,
            wrapped_to_primary: w,
        })
    };
    let rw = RecoveryWrap {
        key_id: k1,
        wrapped: fake_kem_wrap(),
        generation: 0,
    };
    assert!(matches!(
        a.append(mk(vec![], None)).unwrap_err(),
        ChainError::Rule(_)
    ));
    assert!(matches!(
        a.append(mk(vec![rw.clone()], Some(fake_kem_wrap())))
            .unwrap_err(),
        ChainError::Rule(_)
    ));
    let mut bad = rw.clone();
    bad.generation = 1;
    assert!(matches!(
        a.append(mk(vec![bad], None)).unwrap_err(),
        ChainError::Rule(_)
    ));
    a.append(mk(vec![rw], None)).unwrap();
    assert_eq!(a.state.current_generation(&p).unwrap().generation, 1);
    assert_eq!(
        a.state
            .key(&k1)
            .unwrap()
            .current()
            .wrapped_to_primary
            .as_ref()
            .unwrap()
            .1,
        1,
        "recoverable key now wrapped to primary generation 1"
    );
}

/// spec 4.2 / 6.5 step 2: remove-device by the primary holder or the device itself; a
/// removed device cannot sign; device_valid at a minimum chain length (client.md C-6.7).
#[test]
fn remove_device_and_validity() {
    let mut a = Account::person(1);
    let d2 = Dev::new(2);
    let d3 = Dev::new(3);
    a.append(enroll(&a, &d2, vec![])).unwrap(); // n 1
    let e = a.next_entry(enroll(&a, &d3, vec![]), Signer::Device(d3.id), &d3.sig);
    a.apply_entry(&e).unwrap(); // n 2
    // d3 (not primary) removes d2 → Unauthorized
    let e = a.next_entry(
        ChainBody::RemoveDevice(RemoveDeviceBody { device_id: d2.id }),
        Signer::Device(d3.id),
        &d3.sig,
    );
    assert_eq!(a.apply_entry(&e).unwrap_err(), ChainError::Unauthorized);
    // d3 removes itself → ok (n 3)
    let e = a.next_entry(
        ChainBody::RemoveDevice(RemoveDeviceBody { device_id: d3.id }),
        Signer::Device(d3.id),
        &d3.sig,
    );
    a.apply_entry(&e).unwrap();
    assert!(!a.state.device_current(&d3.id));
    assert_eq!(a.state.device(&d3.id).unwrap().removed_n, Some(3));
    assert!(a.state.device_valid(&d3.id, 3));
    assert!(a.state.device_valid(&d3.id, 0));
    assert!(!a.state.device_valid(&d3.id, 4));
    assert!(!a.state.device_valid(&DeviceId([0; 16]), 0));
    // the removed device can no longer sign
    let (b, _) = add_key("x", 0x77, &[a.dev.id], false);
    let e = a.next_entry(b, Signer::Device(d3.id), &d3.sig);
    assert_eq!(a.apply_entry(&e).unwrap_err(), ChainError::Unauthorized);
    // primary holder removes d2 (n 4); removing again → Rule
    a.append(ChainBody::RemoveDevice(RemoveDeviceBody {
        device_id: d2.id,
    }))
    .unwrap();
    assert!(matches!(
        a.append(ChainBody::RemoveDevice(RemoveDeviceBody {
            device_id: d2.id
        }))
        .unwrap_err(),
        ChainError::Rule(_)
    ));
    // grants to a removed device → Rule
    let (b, _) = add_key("y", 0x78, &[d2.id], false);
    assert!(matches!(a.append(b).unwrap_err(), ChainError::Rule(_)));
}

/// API "Who may sign": machines registered and revoked by a primary holder; master-key by a
/// primary holder or master.
#[test]
fn machines_and_master() {
    let mut a = Account::person(1);
    let d2 = Dev::new(2);
    let e = a.next_entry(enroll(&a, &d2, vec![]), Signer::Device(d2.id), &d2.sig);
    a.apply_entry(&e).unwrap();
    let m = AccountId([0x99; 32]);
    let reg = ChainBody::RegisterMachine(RegisterMachineBody {
        label: "nas".into(),
        account_id: m,
    });
    let e = a.next_entry(reg.clone(), Signer::Device(d2.id), &d2.sig);
    assert_eq!(a.apply_entry(&e).unwrap_err(), ChainError::Unauthorized);
    a.append(reg.clone()).unwrap();
    assert!(a.state.machine_registered(&m));
    assert!(matches!(a.append(reg).unwrap_err(), ChainError::Rule(_)));
    a.append(ChainBody::RevokeMachine(RevokeMachineBody {
        account_id: m,
    }))
    .unwrap();
    assert!(!a.state.machine_registered(&m));
    assert!(matches!(
        a.append(ChainBody::RevokeMachine(RevokeMachineBody {
            account_id: m
        }))
        .unwrap_err(),
        ChainError::Rule(_)
    ));
    // master-key by master
    let old = SigKeyPair::from_seed(&seed(1u8.wrapping_add(0x20)));
    let new = SigKeyPair::from_seed(&seed(0x44));
    let mkb = |k: &SigKeyPair| {
        ChainBody::MasterKey(MasterKeyBody {
            master_public: Bytes(k.public_key().as_bytes().to_vec()),
            master_kem_public: Some(kem_public(0x45)),
        })
    };
    let e = a.next_entry(mkb(&new), Signer::Master, &old);
    a.apply_entry(&e).unwrap();
    assert_eq!(a.state.master_public().unwrap(), new.public_key());
    // the old master key no longer signs
    let e = a.next_entry(mkb(&old), Signer::Master, &old);
    assert_eq!(a.apply_entry(&e).unwrap_err(), ChainError::Unauthorized);
    // a non-primary device cannot replace it
    let e = a.next_entry(mkb(&old), Signer::Device(d2.id), &d2.sig);
    assert_eq!(a.apply_entry(&e).unwrap_err(), ChainError::Unauthorized);
    // the primary holder can
    a.append(mkb(&old)).unwrap();
}

/// encoding E-21.1: position checks (Stale), atomicity, account_id binding.
#[test]
fn stale_and_atomic() {
    let mut a = Account::person(1);
    let d2 = Dev::new(2);
    let body = enroll(&a, &d2, vec![]);
    let mut e = a.next_entry(body.clone(), Signer::Device(a.dev.id), &a.dev.sig);
    e.n = 5;
    e.sign_deterministic(&a.dev.sig);
    let (len, head) = (a.state.len(), a.state.head_hash());
    assert_eq!(
        a.apply_entry(&e).unwrap_err(),
        ChainError::Stale { expected_n: 1 }
    );
    let mut e = a.next_entry(body.clone(), Signer::Device(a.dev.id), &a.dev.sig);
    e.prev = Hash32([7; 32]);
    e.sign_deterministic(&a.dev.sig);
    assert_eq!(
        a.apply_entry(&e).unwrap_err(),
        ChainError::Stale { expected_n: 1 }
    );
    let mut e = a.next_entry(body.clone(), Signer::Device(a.dev.id), &a.dev.sig);
    e.account_id = AccountId([7; 32]);
    e.sign_deterministic(&a.dev.sig);
    assert!(matches!(
        a.apply_entry(&e).unwrap_err(),
        ChainError::Malformed(_)
    ));
    assert_eq!((a.state.len(), a.state.head_hash()), (len, head));
    // replay of an applied entry
    let e = a.next_entry(body, Signer::Device(a.dev.id), &a.dev.sig);
    a.apply_entry(&e).unwrap();
    assert_eq!(
        a.state.apply(&e.to_cbor()).unwrap_err(),
        ChainError::Stale { expected_n: 2 }
    );
    // bad signature
    let mut e = a.next_entry(
        ChainBody::RemoveDevice(RemoveDeviceBody { device_id: d2.id }),
        Signer::Device(a.dev.id),
        &a.dev.sig,
    );
    e.sig.0[50] ^= 0x10;
    assert_eq!(
        a.state.apply(&e.to_cbor()).unwrap_err(),
        ChainError::Unauthorized
    );
    // unsupported suite (all suite bytes consistent, suite 2)
    let mut e = a.next_entry(
        ChainBody::RemoveDevice(RemoveDeviceBody { device_id: d2.id }),
        Signer::Device(a.dev.id),
        &a.dev.sig,
    );
    e.suite = 2;
    e.sig.0[0] = 2;
    assert_eq!(a.state.apply(&e.to_cbor()).unwrap_err(), ChainError::Suite);
    // an invalid KEM key in an enroll body → Malformed
    let mut keys = Dev::new(6).keys("x");
    keys.dkem_public.0[5] ^= 0xff;
    keys.dkem_public.0[1200] ^= 0xff;
    keys.device_id = ids::device_id(&keys.dsig_public, &keys.dkem_public);
    let e = a.next_entry(
        ChainBody::EnrollDevice(EnrollDeviceBody {
            device: keys,
            grants: vec![],
            client_id: "c".into(),
        }),
        Signer::Device(a.dev.id),
        &a.dev.sig,
    );
    assert!(matches!(
        a.state.apply(&e.to_cbor()).unwrap_err(),
        ChainError::Malformed(_)
    ));
}

/// spec 4.2: clients persist the highest (n, hash) and reject a shorter or diverging chain.
#[test]
fn pins() {
    let mut a = Account::person(1);
    let p0 = a.state.pin();
    assert_eq!(p0.n, 0);
    let d2 = Dev::new(2);
    a.append(enroll(&a, &d2, vec![])).unwrap();
    assert_eq!(a.state.extends(&p0), Ok(()));
    let p1 = a.state.pin();
    // a fork: another chain with the same entry 0 but a different entry 1
    let mut b = Account::person(1);
    b.append(enroll(&b, &Dev::new(3), vec![])).unwrap();
    assert_eq!(b.id, a.id);
    assert!(matches!(
        b.state.extends(&p1),
        Err(PinError::Fork { at: 1 })
    ));
    // rollback: a shorter chain
    let c = Account::person(1);
    assert!(matches!(
        c.state.extends(&p1),
        Err(PinError::Rollback { .. })
    ));
}

/// encoding E-21: snapshot round trip preserves every query and allows continuing.
#[test]
fn snapshot_roundtrip() {
    let mut a = Account::person(1);
    let d2 = Dev::new(2);
    a.append(enroll(&a, &d2, vec![primary_grant(&a)])).unwrap();
    let (b, k) = add_key("own", 0x61, &[d2.id], true);
    a.append(b).unwrap();
    a.append(ChainBody::RegisterMachine(RegisterMachineBody {
        label: "m".into(),
        account_id: AccountId([5; 32]),
    }))
    .unwrap();
    let snap = a.state.to_snapshot();
    let s = AccountState::from_snapshot(&snap).unwrap();
    assert_eq!(s.to_snapshot(), snap);
    assert_eq!(
        (s.len(), s.head_hash(), s.account_id()),
        (a.state.len(), a.state.head_hash(), a.id)
    );
    assert!(s.holds_key(&d2.id, &k));
    assert!(s.is_primary_holder(&d2.id));
    assert!(s.machine_registered(&AccountId([5; 32])));
    assert_eq!(
        s.grants_to(&d2.id).count(),
        a.state.grants_to(&d2.id).count()
    );
    // continue applying on the restored state
    let mut restored = Account {
        id: a.id,
        state: s,
        entries: a.entries.clone(),
        dev: Dev::new(1),
        primary: fsync_crypto::kem::KemKeyPair::from_seed(&seed(0x41)),
        master: None,
    };
    restored
        .append(ChainBody::RemoveDevice(RemoveDeviceBody {
            device_id: d2.id,
        }))
        .unwrap();
    // corrupt snapshots fail cleanly
    assert!(AccountState::from_snapshot(&snap[..snap.len() - 1]).is_err());
    let mut bad = snap.clone();
    bad[1] = 2; // format 2
    assert!(AccountState::from_snapshot(&bad).is_err());
}
