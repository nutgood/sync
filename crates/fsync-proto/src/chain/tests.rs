use super::*;
use crate::codec::{DecodeError, keys_canonical};
use crate::testutil::*;
use fsync_crypto::kem::KemKeyPair;

fn entry() -> (ChainEntry, Dev) {
    let dev = Dev::new(1);
    let primary = KemKeyPair::from_seed(&seed(2));
    let master = SigKeyPair::from_seed(&seed(3));
    (
        entry0(create_body(&dev, &primary, Some(&master), None), &dev),
        dev,
    )
}

fn reencode(e: &ChainEntry) -> Result<ChainEntry> {
    from_slice::<ChainEntry>(&e.to_cbor())
}

/// encoding E-16.1: every chain structure's KEYS are in canonical order.
#[test]
fn keys_sorted() {
    for k in [
        ChainEntry::KEYS,
        DeviceKeys::KEYS,
        PrimaryKey::KEYS,
        CreateBody::KEYS,
        EnrollDeviceBody::KEYS,
        KeyGrant::KEYS,
        AddKeyBody::KEYS,
        HolderGrant::KEYS,
        GrantKeyBody::KEYS,
        RotateKeyBody::KEYS,
        RecoveryWrap::KEYS,
        RemoveDeviceBody::KEYS,
        RegisterMachineBody::KEYS,
        RevokeMachineBody::KEYS,
        MasterKeyBody::KEYS,
    ] {
        assert!(keys_canonical(k), "{k:?}");
    }
}

/// encoding E-5.1: round trip, signed body excludes sig, signing input, hash.
#[test]
fn entry_roundtrip_and_hashes() {
    let (e, dev) = entry();
    let b = e.to_cbor();
    let d = from_slice::<ChainEntry>(&b).unwrap();
    assert_eq!(d, e);
    assert_eq!(d.to_cbor(), b);
    assert_eq!(b[0], 0xa8);
    assert_eq!(e.signed_body()[0], 0xa7);
    assert_eq!(
        e.signing_input(),
        [b"fsync chain v1".as_slice(), &e.signed_body()].concat()
    );
    assert_eq!(
        e.hash().0,
        fsync_crypto::hash::hash(ctx::CHAIN_ENTRY, &[&b])
    );
    let sig = e.signature().unwrap();
    dev.sig
        .public_key()
        .verify(ChainEntry::SIG_CTX, &[&e.signed_body()], &sig)
        .unwrap();
    // E-4: account_id over the complete entry 0
    assert_eq!(
        e.derived_account_id().0,
        fsync_crypto::hash::hash(ctx::ACCOUNT_ID, &[&b])
    );
}

/// encoding E-5.1 L1: kind create iff n = 0; entry 0 zero account_id/prev; signer is the
/// created device.
#[test]
fn entry0_rules() {
    let (e, dev) = entry();
    let mut x = e.clone();
    x.n = 1;
    x.account_id = AccountId([1; 32]);
    assert_eq!(
        reencode(&x).err(),
        Some(DecodeError::Invalid("kind create iff n = 0"))
    );
    let mut x = e.clone();
    x.account_id = AccountId([1; 32]);
    assert!(reencode(&x).is_err());
    let mut x = e.clone();
    x.prev = Hash32([1; 32]);
    assert!(reencode(&x).is_err());
    let mut x = e.clone();
    x.signer = Signer::Device(DeviceId([9; 16]));
    assert!(reencode(&x).is_err());
    let mut x = e.clone();
    x.signer = Signer::Master;
    assert!(reencode(&x).is_err());
    // a non-create entry at n = 0
    let x = ChainEntry {
        n: 0,
        sig: e.sig.clone(),
        body: ChainBody::RemoveDevice(RemoveDeviceBody { device_id: dev.id }),
        prev: Hash32::default(),
        suite: 1,
        signer: Signer::Device(dev.id),
        account_id: AccountId([1; 32]),
    };
    assert!(reencode(&x).is_err());
    // n >= 1 needs a non-zero account_id
    let mut x = x;
    x.n = 1;
    x.account_id = AccountId::default();
    assert!(reencode(&x).is_err());
}

/// encoding E-4 (L1): device_id and key_id are recomputed by verifiers.
#[test]
fn derived_ids_checked() {
    let (e, _) = entry();
    let ChainBody::Create(c) = &e.body else {
        unreachable!()
    };
    let mut c2 = c.clone();
    c2.device.device_id = DeviceId([7; 16]);
    assert_eq!(
        from_slice::<CreateBody>(&c2.to_cbor()).err(),
        Some(DecodeError::Invalid(
            "device_id is not derived from the device keys (E-4)"
        ))
    );
    let mut c2 = c.clone();
    c2.primary.key_id = KeyId([7; 32]);
    assert!(from_slice::<CreateBody>(&c2.to_cbor()).is_err());
    let add = AddKeyBody {
        label: "x".into(),
        grants: vec![HolderGrant {
            device_id: c.device.device_id,
            wrapped_private: fake_kem_wrap(),
        }],
        key_id: KeyId([1; 32]),
        public: kem_public(5),
        recoverable: false,
        wrapped_to_primary: None,
    };
    assert!(from_slice::<AddKeyBody>(&add.to_cbor()).is_err());
}

/// encoding E-5.2 L1 body rules: master keys null iff machine; add-key recoverable;
/// master-key needs a KEM key; labels; sorted grants.
#[test]
fn body_rules() {
    let (e, _) = entry();
    let ChainBody::Create(c) = &e.body else {
        unreachable!()
    };
    let mut c2 = c.clone();
    c2.machine_owner = Some(AccountId([1; 32]));
    assert!(from_slice::<CreateBody>(&c2.to_cbor()).is_err());
    let mut c2 = c.clone();
    c2.master_kem_public = None;
    assert!(from_slice::<CreateBody>(&c2.to_cbor()).is_err());
    let mut c2 = c.clone();
    c2.device.label = "x".repeat(129);
    assert!(from_slice::<CreateBody>(&c2.to_cbor()).is_err());
    c2.device.label = "x".repeat(128);
    assert!(from_slice::<CreateBody>(&c2.to_cbor()).is_ok());

    let pk = kem_public(5);
    let mut add = AddKeyBody {
        label: "x".into(),
        grants: vec![
            HolderGrant {
                device_id: DeviceId([2; 16]),
                wrapped_private: fake_kem_wrap(),
            },
            HolderGrant {
                device_id: DeviceId([1; 16]),
                wrapped_private: fake_kem_wrap(),
            },
        ],
        key_id: ids::key_id(&pk),
        public: pk,
        recoverable: true,
        wrapped_to_primary: None,
    };
    assert!(
        from_slice::<AddKeyBody>(&add.to_cbor()).is_err(),
        "recoverable needs a wrap"
    );
    add.wrapped_to_primary = Some(fake_kem_wrap());
    assert!(
        from_slice::<AddKeyBody>(&add.to_cbor()).is_err(),
        "unsorted grants"
    );
    add.grants.reverse();
    assert!(from_slice::<AddKeyBody>(&add.to_cbor()).is_ok());
    add.grants.clear();
    assert!(
        from_slice::<AddKeyBody>(&add.to_cbor()).is_err(),
        "[+ HolderGrant]"
    );

    let mk = MasterKeyBody {
        master_public: Bytes(vec![1]),
        master_kem_public: None,
    };
    assert!(from_slice::<MasterKeyBody>(&mk.to_cbor()).is_err());

    let en = EnrollDeviceBody {
        device: c.device.clone(),
        grants: vec![
            KeyGrant {
                key_id: KeyId([2; 32]),
                generation: 0,
                wrapped_private: fake_kem_wrap(),
            },
            KeyGrant {
                key_id: KeyId([2; 32]),
                generation: 0,
                wrapped_private: fake_kem_wrap(),
            },
        ],
        client_id: "c".into(),
    };
    assert!(
        from_slice::<EnrollDeviceBody>(&en.to_cbor()).is_err(),
        "duplicate grants"
    );
}

/// encoding E-2.8 suite rule: entry suite equals the suite byte of sig and of every key and
/// wrap in the body.
#[test]
fn suite_rule() {
    let (e, _) = entry();
    let mut x = e.clone();
    x.suite = 2;
    assert_eq!(
        reencode(&x).err(),
        Some(DecodeError::Invalid("suite byte mismatch (E-2.8)"))
    );
    let mut x = e.clone();
    if let ChainBody::Create(c) = &mut x.body {
        c.master_kem_public.as_mut().unwrap().0[0] = 2;
    }
    assert!(reencode(&x).is_err());
    let mut x = e.clone();
    x.sig.0[0] = 2;
    assert!(reencode(&x).is_err());
}

/// encoding E-2.5 / E-19.9: unknown keys and embedded trailing bytes are rejected.
#[test]
fn strict_decoding() {
    let (e, _) = entry();
    // unknown key appended to the entry map
    let mut b = e.to_cbor();
    b[0] = 0xa9;
    b.extend_from_slice(&[0x6b]);
    b.extend_from_slice(b"zzzzzzzzzzz");
    b.push(0);
    assert_eq!(
        from_slice::<ChainEntry>(&b).err(),
        Some(DecodeError::UnknownKey("zzzzzzzzzzz".into()))
    );
    // body with a trailing byte
    let mut body = e.body.to_body_bytes();
    body.push(0);
    let mut enc = Encoder::new();
    enc.map(8);
    enc.text("n");
    enc.u64(0);
    enc.text("sig");
    e.sig.encode(&mut enc);
    enc.text("body");
    enc.bytes(&body);
    enc.text("kind");
    enc.text("create");
    enc.text("prev");
    e.prev.encode(&mut enc);
    enc.text("suite");
    enc.u64(1);
    enc.text("signer");
    e.signer.encode(&mut enc);
    enc.text("account_id");
    e.account_id.encode(&mut enc);
    assert_eq!(
        from_slice::<ChainEntry>(&enc.into_vec()).err(),
        Some(DecodeError::TrailingBytes)
    );
    // unknown kind
    let mut b = e.to_cbor();
    let pos = b.windows(6).position(|w| w == b"create").unwrap();
    b[pos..pos + 6].copy_from_slice(b"creatf");
    assert!(from_slice::<ChainEntry>(&b).is_err());
    // signer text other than "master"
    let mut enc = Encoder::new();
    enc.text("mastex");
    assert!(from_slice::<Signer>(&enc.into_vec()).is_err());
    assert_eq!(
        from_slice::<Signer>(&Signer::Master.to_cbor()).unwrap(),
        Signer::Master
    );
    // truncated
    let b = e.to_cbor();
    for cut in [1, 10, b.len() / 2, b.len() - 1] {
        assert!(from_slice::<ChainEntry>(&b[..cut]).is_err());
    }
}

/// encoding E-5.3: wrap AD helpers produce the crypto.md variants.
#[test]
fn wrap_ads() {
    let a = AccountId([1; 32]);
    let k = KeyId([2; 32]);
    let d = DeviceId([3; 16]);
    let g = KeyGrant {
        key_id: k,
        generation: 4,
        wrapped_private: Bytes::default(),
    };
    assert_eq!(
        g.ad(&a, &d),
        KemWrapAd::AccountKeyToDevice {
            account_id: a.0,
            key_id: k.0,
            generation: 4,
            device_id: d.0
        }
    );
    assert_eq!(
        primary_wrap_ad(&a, &k, 1, 2),
        KemWrapAd::AccountKeyToPrimary {
            account_id: a.0,
            key_id: k.0,
            generation: 1,
            primary_generation: 2
        }
    );
    assert_eq!(
        master_wrap_ad(&a, &k, 3),
        KemWrapAd::AccountKeyToMaster {
            account_id: a.0,
            key_id: k.0,
            generation: 3
        }
    );
    let h = HolderGrant {
        device_id: d,
        wrapped_private: Bytes::default(),
    };
    assert_eq!(h.ad(&a, &k, 4), g.ad(&a, &d));
}
