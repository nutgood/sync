//! Shared objects across independent audiences, real accounts, clients and HTTP.
use crate::{sharing::invite_and_join, util::put};
use fsync_client::{
    Role,
    references::{Approval, Library, Path, ReadState, Recipient, Sharing},
};
use fsync_e2e::{DeviceOpts, TestDevice, TestEnv, run_local};
use fsync_proto::{ErrorCode, ids::Hash32};
use fsync_server::{Config, testing::TestOptions};
use std::time::Duration;

fn options() -> TestOptions {
    TestOptions {
        config: Some(Config {
            shared_refs: true,
            shared_ref_grants: true,
            ..Default::default()
        }),
        ..Default::default()
    }
}

async fn device(env: &TestEnv, name: &str) -> TestDevice {
    env.account(
        &env.person(&format!("{name}@example.org")),
        name,
        DeviceOpts::default(),
    )
    .await
}

async fn create(owner: &TestDevice) -> Library {
    let source = owner.sync.space("Private library").await.unwrap();
    owner
        .sync
        .create_reference_library(
            &source,
            Approval {
                migration: Hash32([9; 32]),
                confidentiality: source.confidentiality().unwrap(),
                retention_ms: 86_400_000,
            },
        )
        .await
        .unwrap()
}

fn title(state: ReadState) -> Vec<u8> {
    match state {
        ReadState::Available(obj) => obj.metadata,
        ReadState::Preparing => panic!("the object should be ready"),
    }
}

#[test]
fn publication_is_two_phase_and_restartable() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let bob = device(&env, "bob").await;
        env.advance(Duration::from_secs(31 * 86_400));
        let audience = owner.sync.space("Family").await.unwrap();
        put(&audience, "/member", b"Family").await;
        owner.flush().await;
        let space = invite_and_join(&owner, &audience, "/", &bob, Role::Reader, "/member").await;
        let mut lib = create(&owner).await;
        let scope = lib.scope();
        let bob_lib = bob.sync.reference_library(scope).unwrap();
        let rel = lib
            .declare(Sharing::CurrentAndFutureMembers, vec![])
            .await
            .unwrap();
        let photo = lib.create(b"Snow").await.unwrap();
        let family = lib.collection(space, b"Family").await.unwrap();
        let pending = lib
            .prepare_link(rel, &family, &photo, b"Private caption", vec![])
            .await
            .unwrap();
        let fsync_proto::references::Action::Link(link) = &pending.statement().action else {
            panic!()
        };
        let key = link.key.clone();
        let path = Path {
            kind: Recipient::Link,
            id: key.id,
        };
        let first = lib.revision(&photo).unwrap();
        lib.authorize(&pending).await.unwrap();
        assert!(matches!(
            bob_lib.read(&photo, first, Some(&path)).await.unwrap(),
            ReadState::Preparing
        ));
        drop(lib);
        drop(audience);
        let owner = owner.restart(&env).await;
        let mut lib = owner.sync.reference_library(scope).unwrap();
        let mut items = lib.pending().await.unwrap();
        assert_eq!(items.len(), 1);
        lib.submit(items.pop().unwrap()).await.unwrap();
        assert!(lib.pending().await.unwrap().is_empty());
        assert_eq!(
            title(bob_lib.read(&photo, first, Some(&path)).await.unwrap()),
            b"Snow"
        );
        let v2 = lib.update(&photo, b"First snow").await.unwrap();
        let v3 = lib.update(&photo, b"Winter").await.unwrap();
        assert_eq!(v2.policy, v3.policy);
        assert_eq!(
            title(bob_lib.read(&photo, v3.record, Some(&path)).await.unwrap()),
            b"Winter"
        );
        assert!(bob_lib.read(&photo, first, Some(&path)).await.is_err());
        assert!(bob_lib.read(&photo, v3.record, None).await.is_err());
        let old = lib.prepare_update(&photo, b"Offline edit").unwrap();
        lib.unlink(&key).await.unwrap();
        assert!(bob_lib.read(&photo, v3.record, Some(&path)).await.is_err());
        assert_eq!(
            lib.submit(old).await.unwrap_err().code(),
            Some(&ErrorCode::PolicyChanged)
        );
        assert_eq!(lib.pending().await.unwrap().len(), 1);
        assert_eq!(
            title(lib.read(&photo, v3.record, None).await.unwrap()),
            b"Winter"
        );
    });
}

async fn file_across_paths(mut opts: TestOptions, profile: fsync_client::Confidentiality) {
    use fsync_client::{Confidentiality, PutSource};
    let cfg = opts.config.get_or_insert_with(Default::default);
    cfg.shared_refs = true;
    cfg.shared_ref_grants = true;
    cfg.spaces.allow_plaintext = true;
    let env = TestEnv::start(opts).await;
    let owner = device(&env, "owner").await;
    let alice = device(&env, "alice").await;
    let bob = device(&env, "bob").await;
    let charlie = device(&env, "charlie").await;
    env.advance(Duration::from_secs(31 * 86_400));
    let source = owner
        .sync
        .space_with_confidentiality("Private library", profile)
        .await
        .unwrap();
    let family = owner
        .sync
        .space_with_confidentiality("Family", profile)
        .await
        .unwrap();
    let vacation = owner
        .sync
        .space_with_confidentiality("Vacation", profile)
        .await
        .unwrap();
    let direct = owner
        .sync
        .space_with_confidentiality("Private audience", profile)
        .await
        .unwrap();
    put(&source, "/note", b"Never part of the photo descriptor").await;
    for s in [&family, &vacation, &direct] {
        put(s, "/member", b"Probe").await;
    }
    owner.flush().await;
    for (s, d) in [
        (&family, &alice),
        (&family, &bob),
        (&vacation, &alice),
        (&vacation, &charlie),
        (&direct, &bob),
    ] {
        invite_and_join(&owner, s, "/", d, Role::Reader, "/member").await;
    }
    let mut lib = owner
        .sync
        .create_reference_library(
            &source,
            Approval {
                migration: Hash32([9; 32]),
                confidentiality: profile,
                retention_ms: 86_400_000,
            },
        )
        .await
        .unwrap();
    let a = alice.sync.reference_library(lib.scope()).unwrap();
    let b = bob.sync.reference_library(lib.scope()).unwrap();
    let c = charlie.sync.reference_library(lib.scope()).unwrap();
    let rel = lib
        .declare(Sharing::CurrentAndFutureMembers, vec![])
        .await
        .unwrap();
    let f = lib.collection(family.id(), b"Family").await.unwrap();
    let v = lib.collection(vacation.id(), b"Vacation").await.unwrap();
    let content = crate::util::data("Ski holiday", 2_600_013);
    let object = lib
        .create_file(PutSource::Bytes(content.clone()), "image/jpeg", b"Snow")
        .await
        .unwrap();
    let first = lib.revision(&object).unwrap();
    let fkey = lib
        .link(rel, &f, &object, b"Grandma", vec![])
        .await
        .unwrap();
    let vkey = lib.link(rel, &v, &object, b"Cabin", vec![]).await.unwrap();
    let fp = Path {
        kind: Recipient::Link,
        id: fkey.id,
    };
    let vp = Path {
        kind: Recipient::Link,
        id: vkey.id,
    };
    for (reader, path) in [(&a, &fp), (&a, &vp), (&b, &fp), (&c, &vp)] {
        assert_eq!(
            title(reader.read(&object, first, Some(path)).await.unwrap()),
            b"Snow"
        );
    }
    assert!(b.read(&object, first, Some(&vp)).await.is_err());
    assert!(c.read(&object, first, Some(&fp)).await.is_err());
    assert!(bob.sync.space_by_id(source.id()).await.is_err());
    let ReadState::Available(before) = b.read(&object, first, Some(&fp)).await.unwrap() else {
        panic!()
    };
    for w in [
        71_002..132_017,
        0..3,
        345_123..1_826_338,
        2_600_010..2_600_013,
    ] {
        let actual = b.read_range(&before, w.clone()).await.unwrap();
        assert_eq!(actual, content[w.start as usize..w.end as usize]);
    }
    let edit = lib.update(&object, b"First snow").await.unwrap();
    assert!(b.read_range(&before, 0..40).await.is_err());
    let ReadState::Available(after) = b.read(&object, edit.record, Some(&fp)).await.unwrap() else {
        panic!()
    };
    assert_eq!(
        before.media, after.media,
        "metadata edit reused original bytes"
    );
    assert_eq!(after.metadata, b"First snow");
    lib.annotate(&fkey, b"New caption", vec![]).await.unwrap();
    assert_eq!(lib.revision(&object).unwrap(), edit.record);
    lib.unlink(&fkey).await.unwrap();
    assert!(b.read_range(&after, 0..40).await.is_err());
    assert!(b.read(&object, edit.record, Some(&fp)).await.is_err());
    assert_eq!(
        title(a.read(&object, edit.record, Some(&vp)).await.unwrap()),
        b"First snow"
    );
    let v2 = lib
        .replace_file(
            &object,
            PutSource::Bytes(b"New file".to_vec()),
            "text/plain",
            b"Winter",
        )
        .await
        .unwrap();
    assert!(b.read(&object, v2.record, Some(&fp)).await.is_err());
    let dp = lib.grant(&object, direct.id()).await.unwrap();
    let locked = lib.declare(Sharing::IndexOnly, vec![]).await.unwrap();
    let k = lib
        .link(locked, &f, &object, b"Index", vec![])
        .await
        .unwrap();
    let index = Path {
        kind: Recipient::Link,
        id: k.id,
    };
    assert!(b.read(&object, v2.record, Some(&index)).await.is_err());
    assert_eq!(
        title(b.read(&object, v2.record, Some(&dp)).await.unwrap()),
        b"Winter"
    );
    lib.revoke(&dp).await.unwrap();
    assert!(b.read(&object, v2.record, Some(&dp)).await.is_err());
    vacation.remove_member(alice.account()).await.unwrap();
    lib.refresh().await.unwrap();
    assert!(a.read(&object, v2.record, Some(&vp)).await.is_err());
    if profile == Confidentiality::E2ee {
        assert!(matches!(
            c.read(&object, v2.record, Some(&vp)).await.unwrap(),
            ReadState::Preparing
        ));
        lib.refresh_access(&vp).await.unwrap();
    }
    let ReadState::Available(now) = c.read(&object, v2.record, Some(&vp)).await.unwrap() else {
        panic!()
    };
    assert_eq!(c.read_range(&now, 0..8).await.unwrap(), b"New file");
    let pending = lib
        .prepare_link(rel, &f, &object, b"Outdated", vec![])
        .await
        .unwrap();
    charlie.net.set_offline(true);
    lib.trash(&object).await.unwrap();
    charlie.net.set_offline(false);
    assert!(c.read_range(&now, 0..8).await.is_err());
    let restored = lib.restore(&object).await.unwrap();
    assert_eq!(restored.incarnation, 2);
    let current = lib.revision(&restored).unwrap();
    assert_eq!(
        title(lib.read(&restored, current, None).await.unwrap()),
        b"Winter"
    );
    assert!(c.read(&restored, current, Some(&vp)).await.is_err());
    assert!(lib.submit(pending).await.is_err());
}

#[test]
fn encrypted_file_across_paths() {
    run_local(file_across_paths(
        options(),
        fsync_client::Confidentiality::E2ee,
    ));
}

#[test]
fn readable_file_across_paths() {
    run_local(file_across_paths(
        options(),
        fsync_client::Confidentiality::Plaintext,
    ));
}
