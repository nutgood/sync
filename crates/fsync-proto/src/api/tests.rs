use super::*;
use crate::codec::keys_canonical;
use crate::keyring::tests::e19_2_entry_suite1;
use fsync_crypto::secret::KeySeed;
use fsync_crypto::sig::SigKeyPair;
use serde_json::json;

fn rt<T: Serialize + for<'de> Deserialize<'de> + PartialEq + core::fmt::Debug>(v: &T) {
    let s = serde_json::to_string(v).unwrap();
    assert_eq!(&serde_json::from_str::<T>(&s).unwrap(), v, "{s}");
}

/// encoding E-15.4: quota strings.
#[test]
fn quotas() {
    assert_eq!(parse_quota("50GiB"), Some(53_687_091_200));
    assert_eq!(parse_quota("0B"), Some(0));
    assert_eq!(parse_quota("1KiB"), Some(1024));
    assert_eq!(parse_quota("51200MiB"), parse_quota("50GiB"));
    assert_eq!(parse_quota("16777215TiB"), Some(16_777_215u64 << 40));
    assert_eq!(parse_quota("16777216TiB"), None, "overflow");
    for bad in [
        "", "GiB", "01GiB", "1gib", "1 GiB", "1.5GiB", "1PiB", "-1B", "1",
    ] {
        assert_eq!(parse_quota(bad), None, "{bad}");
    }
}

fn manifest() -> AppManifest {
    serde_json::from_value(json!({
        "namespace": "org.example.music",
        "name": "Music",
        "description": "Your music library on every device.",
        "logo": "https://music.example.org/logo.svg",
        "metering": "none",
        "quota": "50GiB",
        "retention": { "versions": "none", "trash_days": 0 },
        "grant": { "key_id": "op-2026", "expires": "2027-12-31", "sig": "" }
    }))
    .unwrap()
}

/// encoding E-14.6: GrantSigned bytes, signature and validity window.
#[test]
fn grants() {
    assert!(keys_canonical(GrantSigned::KEYS));
    let mut m = manifest();
    let g = GrantSigned::from_manifest(&m).unwrap();
    assert_eq!(g.quota, Some(53_687_091_200));
    assert_eq!(g.metering, Metering::None);
    assert!(!g.trusted);
    assert_eq!(crate::from_slice::<GrantSigned>(&g.to_cbor()).unwrap(), g);
    let k = SigKeyPair::from_seed(&KeySeed::from_bytes([5; 32]));
    let sig = k.sign(GrantSigned::SIG_CTX, &[&g.to_cbor()]).unwrap();
    m.grant.as_mut().unwrap().sig = B64(sig.as_bytes().to_vec());
    let mk = MeteringKey {
        key_id: "op-2026".into(),
        suite: 1,
        public_key: B64(k.public_key().as_bytes().to_vec()),
    };
    let t = |s: &str| Time::parse(s).unwrap();
    assert_eq!(
        verify_grant(&m, &mk, k.public_key(), t("2027-12-31T23:59:59Z")),
        Ok(())
    );
    assert_eq!(
        verify_grant(&m, &mk, k.public_key(), t("2028-01-01T00:00:00Z")),
        Err(GrantError::Expired)
    );
    // "50GiB" and "51200MiB" are the same grant
    let mut m2 = m.clone();
    m2.quota = Some("51200MiB".into());
    assert_eq!(
        verify_grant(&m2, &mk, k.public_key(), t("2027-01-01T00:00:00Z")),
        Ok(())
    );
    let mut m3 = m.clone();
    m3.quota = Some("60GiB".into());
    assert_eq!(
        verify_grant(&m3, &mk, k.public_key(), t("2027-01-01T00:00:00Z")),
        Err(GrantError::BadSignature)
    );
    let mut m4 = m.clone();
    m4.grant.as_mut().unwrap().trusted = Some(true);
    assert_eq!(
        verify_grant(&m4, &mk, k.public_key(), t("2027-01-01T00:00:00Z")),
        Err(GrantError::BadSignature)
    );
    let mut mk2 = mk.clone();
    mk2.key_id = "other".into();
    assert_eq!(
        verify_grant(&m, &mk2, k.public_key(), t("2027-01-01T00:00:00Z")),
        Err(GrantError::WrongKey)
    );
    let mut m5 = m.clone();
    m5.grant = None;
    assert_eq!(
        verify_grant(&m5, &mk, k.public_key(), t("2027-01-01T00:00:00Z")),
        Err(GrantError::Malformed)
    );
    assert_eq!(crate::auth::grant_sig_input(&m), Some(g.to_cbor()));
}

/// API JSON examples and the E-15.5 additive members.
#[test]
fn json_types() {
    // AccountCreateRequest: discriminated by `kind` (E-15.5, server.md SI-9)
    let p: AccountCreateRequest = serde_json::from_value(json!({
        "id_token": "t", "entry": "AQ", "master_blob": "Ag"
    }))
    .unwrap();
    assert!(matches!(p, AccountCreateRequest::Person { .. }));
    let m: AccountCreateRequest =
        serde_json::from_value(json!({ "kind": "machine", "entry": "AQ" })).unwrap();
    assert!(matches!(m, AccountCreateRequest::Machine { .. }));
    assert!(
        serde_json::from_value::<AccountCreateRequest>(json!({ "kind": "person", "entry": "AQ" }))
            .is_err()
    );
    assert!(serde_json::from_value::<AccountCreateRequest>(json!({ "entry": "AQ" })).is_err());
    // an object with `kind` is the machine form: any other kind is rejected, even when the
    // person members are all present (E-15.5)
    for kind in ["person", "Machine", ""] {
        assert!(
            serde_json::from_value::<AccountCreateRequest>(json!({
                "kind": kind, "id_token": "x", "entry": "AA", "master_blob": "AA"
            }))
            .is_err(),
            "{kind}"
        );
    }
    assert!(
        serde_json::from_value::<AccountCreateRequest>(json!({
            "kind": null, "id_token": "x", "entry": "AA", "master_blob": "AA"
        }))
        .is_err()
    );
    assert!(
        serde_json::from_value::<AccountCreateRequest>(json!({ "id_token": "x", "entry": "AA" }))
            .is_err()
    );
    rt(&p);
    rt(&m);
    // Me: kind defaults to person; owner always serialized
    let me: Me = serde_json::from_value(json!({
        "account_id": "9c".repeat(32), "issuer": "https://sync.example.org/oidc", "subject": "u_1842",
        "email": "alice@example.org", "plan": "standard",
        "created_at": "2026-11-02T14:10:00Z", "reset": null
    }))
    .unwrap();
    assert_eq!(me.kind, AccountKind::Person);
    assert_eq!(me.owner, None);
    let v = serde_json::to_value(&me).unwrap();
    assert_eq!(v["owner"], serde_json::Value::Null);
    assert_eq!(v["kind"], "person");
    rt(&me);
    // additive account_id members: always serialized, optional when decoding
    let e: EnrollmentCreateResponse = serde_json::from_value(json!({
        "enrollment_id": "e_51ab", "code": "4827-1930", "expires_at": "2026-12-16T20:15:00Z"
    }))
    .unwrap();
    assert_eq!(e.account_id, None);
    assert!(
        serde_json::to_value(&e)
            .unwrap()
            .get("account_id")
            .is_some()
    );
    let mb: MasterBlob = serde_json::from_value(json!({
        "blob": "AQID", "updated_at": "2026-12-16T20:15:00Z", "account_id": "11".repeat(32)
    }))
    .unwrap();
    assert_eq!(mb.account_id, Some(AccountId([0x11; 32])));
    // ReadRequest.via omitted when absent; limit 64
    let r = ReadRequest {
        manifest_id: ManifestId([1; 32]),
        via: None,
        chunks: vec![ReadChunk {
            chunk_id: ChunkId([2; 32]),
            first_segment: Some(1),
            last_segment: None,
        }],
    };
    let v = serde_json::to_value(&r).unwrap();
    assert!(v.get("via").is_none());
    assert!(v["chunks"][0].get("last_segment").is_none());
    rt(&r);
    let mut r2 = r.clone();
    r2.via = Some(vec![ManifestId([3; 32]); 65]);
    assert!(!r2.via_ok());
    r2.via = Some(vec![ManifestId([3; 32]); 64]);
    assert!(r2.via_ok());
    // SpaceSummary example
    let s: Page<SpaceSummary> = serde_json::from_value(json!({
        "items": [
            { "space_id": "a3".repeat(16), "namespace": "org.example.drive", "owner": "9c".repeat(32),
              "parent": null, "role": "admin", "checkpointer": true,
              "seq": 1842, "head": "00".repeat(32), "keyring_n": 42, "keyring_hash": "01".repeat(32),
              "oldest_seq": 1001, "region": "default", "unknown_member": 1 }
        ],
        "next": "abc"
    }))
    .unwrap();
    assert_eq!(s.items[0].role, Role::Admin);
    rt(&s);
    // Discovery example
    let d: InstanceDocument = serde_json::from_value(json!({
      "versions": ["1"], "api": "https://sync.example.org",
      "realtime": "https://sync.example.org/v1/realtime", "profile": "small",
      "issuers": ["https://sync.example.org/oidc"],
      "suites": [{ "id": 1, "name": "p384-mlkem768-mldsa65" }], "regions": ["default"],
      "limits": { "max_batch_bytes": 1048576, "max_chunk_bytes": 4326434,
        "max_manifest_bytes": 4194304, "edge_slice": 5000, "min_pack_bytes": 0 },
      "metering_keys": [ { "key_id": "op-2026", "suite": 1, "public_key": "AQ" } ]
    }))
    .unwrap();
    assert_eq!(d.limits.max_chunk_bytes, 4_326_434);
    rt(&d);
    assert_eq!(d.spaces, None);
    let mut future = serde_json::to_value(&d).unwrap();
    future["new_feature"] = json!(1);
    future["limits"]["max_extra"] = json!(1);
    future["spaces"] = json!({ "new_feature": true, "allow_plaintext": true });
    let parsed: InstanceDocument = serde_json::from_value(future).unwrap();
    assert_eq!(
        parsed.spaces,
        Some(SpacePolicy {
            allow_plaintext: true,
            ..SpacePolicy::default()
        })
    );
    // Namespace info with retention "none"
    let n: NamespaceInfo = serde_json::from_value(json!({
        "manifest": manifest(), "verified": true, "trusted": false, "metering": "none",
        "retention": { "versions": "none", "trash_days": 0 }, "fetched_at": "2026-12-16T09:30:00Z"
    }))
    .unwrap();
    assert!(matches!(n.retention.versions, RetentionVersions::None(_)));
    rt(&n);
    rt(&Retention::default());
    assert_eq!(
        serde_json::to_value(Retention::default()).unwrap()["versions"][2]["for_days"],
        serde_json::Value::Null
    );
    // uploads, edges, problems in failures
    let u: UploadResponse = serde_json::from_value(json!({
        "staged": ["61".repeat(32)], "failed": { "chunk_id": "d4".repeat(32), "code": "bad_chunk_id" }
    }))
    .unwrap();
    assert_eq!(u.failed.as_ref().unwrap().code, ErrorCode::BadChunkId);
    rt(&u);
    let er = EdgesRequest {
        offset: 0,
        chunk_ids: vec![],
        r#final: true,
        edges_hash: Some(EdgesHash([1; 32])),
    };
    assert_eq!(serde_json::to_value(&er).unwrap()["final"], true);
    rt(&er);
    rt(&EdgesResponse {
        state: EdgesState::Ready,
        received: 1024,
    });
    // invites
    let ia = InviteAdmin {
        invite_id: InviteId([1; 16]),
        email: "a@b.org".into(),
        role: Role::Writer,
        with_history: true,
        expires_at: Time(1),
        status: InviteStatus::Accepted,
        acceptance: Some(AcceptanceInfo {
            account_id: AccountId([2; 32]),
            account_key_id: KeyId([3; 32]),
            accepted_at: Time(2),
            account_created_at: Time(3),
            account_reset_at: None,
            raw: B64(vec![1]),
        }),
    };
    rt(&ia);
    assert_eq!(
        serde_json::to_value(&ia).unwrap()["acceptance"]["account_reset_at"],
        serde_json::Value::Null
    );
    rt(&Checkpoints {
        checkpoints: vec![CheckpointInfo {
            keyring_n: 40,
            seq: 1000,
            head: Head([1; 32]),
            manifest_id: ManifestId([2; 32]),
            state_hash: Hash32([3; 32]),
            signed_at: Time(5),
            objections: vec![ObjectionInfo {
                seq: 1001,
                account_id: AccountId([4; 32]),
            }],
        }],
        oldest_seq: 1001,
    });
    // malformed IDs are rejected
    assert!(
        serde_json::from_value::<SpaceCreateResponse>(json!({ "space_id": "A3".repeat(16) }))
            .is_err()
    );
    assert!(serde_json::from_value::<SessionProveRequest>(json!({ "sig": "AQ==" })).is_err());
    let _ = DeviceId::default();
}

/// encoding E-14.1: KeyringAppend (lenient, expect map with id16 keys), SpaceCreate,
/// ChunkUpload/ChunkRead, raw decoding for the server (server.md P-1).
#[test]
fn cbor_bodies() {
    assert!(keys_canonical(KeyringAppend::KEYS));
    let e = e19_2_entry_suite1();
    let mut ka = KeyringAppend {
        entries: vec![e.clone()],
        ..Default::default()
    };
    ka.expect.insert(SpaceId([2; 16]), Head([2; 32]));
    ka.expect.insert(SpaceId([1; 16]), Head([1; 32]));
    ka.lease_id = Some("l_77c0".into());
    let b = ka.to_cbor();
    assert_eq!(crate::from_slice::<KeyringAppend>(&b).unwrap(), ka);
    let raw = KeyringAppend::decode_raw(&b).unwrap();
    assert_eq!(raw.entries, vec![e.to_cbor().as_slice()]);
    assert_eq!(raw.expect, ka.expect);
    assert_eq!(raw.lease_id.as_deref(), Some("l_77c0"));
    // empty entries rejected; absent optional keys fine
    let empty = KeyringAppend::default();
    assert!(crate::from_slice::<KeyringAppend>(&empty.to_cbor()).is_err());
    let minimal = KeyringAppend {
        entries: vec![e.clone()],
        ..Default::default()
    };
    assert_eq!(minimal.to_cbor()[0], 0xa1);
    assert_eq!(
        crate::from_slice::<KeyringAppend>(&minimal.to_cbor()).unwrap(),
        minimal
    );
    // unknown keys ignored (E-2.5)
    let mut enc = Encoder::new();
    enc.map(2);
    enc.text("entries");
    vec![e.clone()].encode(&mut enc);
    enc.text("zzzzzzzzzz");
    enc.u64(1);
    assert!(crate::from_slice::<KeyringAppend>(&enc.into_vec()).is_ok());
    // a malformed embedded entry is rejected by decode_raw
    let mut bad = e.clone();
    bad.sig = Bytes(vec![2]);
    let kb = KeyringAppend {
        entries: vec![bad],
        ..Default::default()
    }
    .to_cbor();
    assert!(KeyringAppend::decode_raw(&kb).is_err());
    // SpaceCreate
    let sc = SpaceCreate {
        genesis: e.clone(),
        epoch0: e.clone(),
    };
    let sb = sc.to_cbor();
    assert_eq!(crate::from_slice::<SpaceCreate>(&sb).unwrap(), sc);
    let (g, e0) = SpaceCreate::split_raw(&sb).unwrap();
    assert_eq!(g, e.to_cbor().as_slice());
    assert_eq!(e0, g);
    // chunks
    let cu = ChunkUpload {
        chunk_id: ChunkId([1; 32]),
        locality: Hash32([2; 32]),
        ciphertext: Bytes(vec![1, 2, 3]),
    };
    assert_eq!(crate::from_slice::<ChunkUpload>(&cu.to_cbor()).unwrap(), cu);
    let cr = ChunkRead {
        chunk_id: ChunkId([1; 32]),
        ciphertext: Bytes(vec![9; 300]),
    };
    let crb = cr.to_cbor();
    assert_eq!(crate::from_slice::<ChunkRead>(&crb).unwrap(), cr);
    let mut streamed = chunk_read_prefix(&cr.chunk_id, 300);
    streamed.extend_from_slice(&[9; 300]);
    assert_eq!(streamed, crb);
    let seq = crate::codec::to_seq(&[cu.clone(), cu.clone()]);
    let items: Vec<ChunkUpload> = crate::codec::from_seq(&seq)
        .collect::<Result<_, _>>()
        .unwrap();
    assert_eq!(items.len(), 2);
    assert_eq!(b64_str_fixed::<2>("AQI"), Some([1, 2]));
    assert_eq!(b64_fixed::<2>(&B64(vec![1])), None);
}

#[test]
fn compact_commit_keeps_signed_bytes_and_bounds_work() {
    let file = CommitFile {
        manifest: Bytes(vec![1, 2, 3]),
        parts: vec![Bytes(vec![0xff, 0])],
    };
    let mut request = CommitRequest {
        batch: Bytes(vec![7, 0, 0xfe]),
        files: vec![],
    };
    for n in [0, 1, usize::from(EDGE_BATCH)] {
        request.files = vec![file.clone(); n];
        let encoded = request.to_cbor();
        assert_eq!(from_slice::<CommitRequest>(&encoded).unwrap(), request);
        assert!(from_slice::<CommitRequest>(&encoded[..encoded.len() - 1]).is_err());
    }
    request.files.push(file);
    assert!(from_slice::<CommitRequest>(&request.to_cbor()).is_err());
    request.files.truncate(2);
    request.files[1].parts = vec![Bytes(vec![0]); COMMIT_OBJECTS - 2];
    assert!(from_slice::<CommitRequest>(&request.to_cbor()).is_err());
    let mut encoded = Encoder::new();
    encoded.array(2);
    encoded.bytes(&[1]);
    encoded.array(usize::MAX);
    assert!(from_slice::<CommitRequest>(&encoded.into_vec()).is_err());
}
