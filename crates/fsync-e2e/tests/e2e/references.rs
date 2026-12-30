//! Shared objects across independent audiences, real accounts, clients and HTTP.
use crate::{sharing::invite_and_join, util::put};
use fsync_client::{
    Role,
    references::{Approval, Library, Path, ReadState, Recipient, Sharing},
};
use fsync_e2e::{DeviceOpts, TestDevice, TestEnv, run_local};
use fsync_proto::{ErrorCode, ids::Hash32};
use fsync_server::{Config, domain::references::measurement, testing::TestOptions};
use std::time::Duration;

fn options() -> TestOptions {
    let mut opts = if std::env::var("FSYNC_TEST_REFERENCES_EXTERNAL").as_deref() == Ok("disposable")
    {
        crate::storage::external_options()
    } else {
        TestOptions::default()
    };
    let config = opts.config.get_or_insert_with(Config::default);
    config.shared_refs = true;
    config.shared_ref_grants = true;
    opts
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

// The same suite runs with either kind of source. A readable grant takes
// effect at admission. Only an encrypted grant needs a second key delivery.
fn encrypted(lib: &Library) -> bool {
    let profile = TestEnv::default_confidentiality();
    assert_eq!(lib.scope().confidentiality, profile);
    profile == fsync_client::Confidentiality::E2ee
}

fn check_admitted(lib: &Library, state: ReadState, expected: &[u8]) {
    if encrypted(lib) {
        assert!(matches!(state, ReadState::Preparing));
    } else {
        assert_eq!(title(state), expected);
    }
}

fn title(state: ReadState) -> Vec<u8> {
    match state {
        ReadState::Available(obj) => obj.metadata,
        ReadState::Preparing => panic!("the object should be ready"),
    }
}

#[test]
fn recovered_audience_access_is_read_only_on_the_primary() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "app-audience").await;
        let app = env
            .second_device(
                &owner,
                "app",
                DeviceOpts::default(),
                fsync_client::KeyChoice::Own,
            )
            .await;
        let audience = app.sync.create_space("App album").await.unwrap();
        app.flush().await;
        owner.flush().await;
        owner.sync.space_by_id(audience.id()).await.unwrap();
        let lib = create(&owner).await;
        assert_eq!(lib.audience_role(audience.id()).unwrap(), Role::Reader);
    });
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
        assert_eq!(pending.deliveries(), encrypted(&lib));
        check_admitted(
            &lib,
            bob_lib.read(&photo, first, Some(&path)).await.unwrap(),
            b"Snow",
        );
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

use fsync_client::SpaceId;
use fsync_client::references::{Catalog, Subscription};

async fn follow(lib: &Library, sub: &mut Subscription, budget: u32) -> (usize, usize, usize) {
    let mut items = 0;
    let mut paths = 0;
    for page in 1..=64 {
        let result = lib.follow(sub, budget).await.unwrap();
        assert!(result.bytes <= budget as usize);
        items += result.items;
        paths += result.paths;
        if result.complete {
            return (items, paths, page);
        }
        assert_eq!(sub.catalog().is_some(), sub.retained().is_some());
    }
    panic!("feed didn't finish");
}

fn check(catalog: &Catalog, title: &[u8], captions: &[&[u8]]) {
    assert_eq!(catalog.objects.len(), 1);
    assert_eq!(
        catalog
            .objects
            .values()
            .next()
            .unwrap()
            .content
            .as_ref()
            .unwrap()
            .metadata,
        title
    );
    let mut actual = catalog
        .links
        .values()
        .map(|l| l.attributes.as_deref().unwrap())
        .collect::<Vec<_>>();
    actual.sort_unstable();
    assert_eq!(&actual, captions);
}

async fn space(owner: &TestDevice, name: &str, readers: &[&TestDevice]) -> SpaceId {
    let space = owner.sync.space(name).await.unwrap();
    put(&space, "/probe", name.as_bytes()).await;
    owner.flush().await;
    for d in readers {
        invite_and_join(owner, &space, "/", d, Role::Reader, "/probe").await;
    }
    space.id()
}

#[test]
fn one_feed_overlapping_albums_and_distinct_signed_heads() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "creator").await;
        let alice = device(&env, "alice").await;
        let bob = device(&env, "bob").await;
        let charlie = device(&env, "charlie").await;
        env.advance(Duration::from_secs(31 * 86_400));
        let family = space(&owner, "Family", &[&alice, &bob]).await;
        let vacation = space(&owner, "Vacation", &[&alice, &charlie]).await;
        let mut lib = create(&owner).await;
        let scope = lib.scope();
        let a = alice.sync.reference_library(scope).unwrap();
        let b = bob.sync.reference_library(scope).unwrap();
        let c = charlie.sync.reference_library(scope).unwrap();
        let mut aa = a.subscribe(None, [family, vacation]).await.unwrap();
        let mut bb = b.subscribe(None, [family]).await.unwrap();
        let mut cc = c.subscribe(None, [vacation]).await.unwrap();
        let policy = lib
            .declare(Sharing::CurrentAndFutureMembers, vec![])
            .await
            .unwrap();
        let photo = lib.create(b"Snow").await.unwrap();
        let _private = lib.create(b"Owner's note").await.unwrap();
        let f = lib.collection(family, b"Family album").await.unwrap();
        let v = lib.collection(vacation, b"Vacation album").await.unwrap();
        let k = lib
            .link(policy, &f, &photo, b"Family only", vec![])
            .await
            .unwrap();
        let t = lib
            .link(policy, &v, &photo, b"Vacation only", vec![])
            .await
            .unwrap();
        let vk = Path {
            kind: Recipient::Link,
            id: t.id,
        };
        lib.checkpoint().await.unwrap();
        let big = 131_072;
        assert_eq!(follow(&a, &mut aa, big).await, (1, 2, 1));
        assert_eq!(follow(&b, &mut bb, big).await, (1, 1, 1));
        assert_eq!(follow(&c, &mut cc, big).await, (1, 1, 1));
        for sub in [&aa, &bb, &cc] {
            assert!(sub.progress().verified);
        }
        check(
            aa.catalog().unwrap(),
            b"Snow",
            &[b"Family only", b"Vacation only"],
        );
        check(bb.catalog().unwrap(), b"Snow", &[b"Family only"]);
        check(cc.catalog().unwrap(), b"Snow", &[b"Vacation only"]);
        assert_eq!(bb.catalog().unwrap().collections.len(), 1);
        assert_eq!(
            cc.catalog().unwrap().collections[&v.id].metadata.as_deref(),
            Some(&b"Vacation album"[..])
        );
        assert!(a.follow(&mut aa, big).await.unwrap().idle);

        lib.update(&photo, b"First snow").await.unwrap();
        // One usable approval carries the new revision. Other live paths
        // and their album-specific attributes survive the delta.
        assert_eq!(follow(&a, &mut aa, big).await, (1, 1, 1));
        assert!(!aa.progress().verified);
        check(
            aa.catalog().unwrap(),
            b"First snow",
            &[b"Family only", b"Vacation only"],
        );
        lib.annotate(&k, b"Just us", vec![]).await.unwrap();
        lib.checkpoint().await.unwrap();
        for (reader, sub) in [(&a, &mut aa), (&b, &mut bb), (&c, &mut cc)] {
            follow(reader, sub, big).await;
            assert!(sub.progress().verified);
        }
        check(
            aa.catalog().unwrap(),
            b"First snow",
            &[b"Just us", b"Vacation only"],
        );
        check(bb.catalog().unwrap(), b"First snow", &[b"Just us"]);
        check(cc.catalog().unwrap(), b"First snow", &[b"Vacation only"]);

        let stale = lib
            .prepare_link(policy, &f, &photo, b"Stale", vec![])
            .await
            .unwrap();
        lib.unlink(&k).await.unwrap();
        lib.checkpoint().await.unwrap();
        assert_eq!(follow(&b, &mut bb, big).await, (0, 0, 1));
        assert!(bb.progress().verified);
        assert_eq!(bb.catalog().unwrap().collections.len(), 1);
        assert!(bb.catalog().unwrap().objects.is_empty());
        assert_eq!(follow(&a, &mut aa, big).await, (1, 1, 1));
        check(aa.catalog().unwrap(), b"First snow", &[b"Vacation only"]);
        lib.update(&photo, b"Thaw").await.unwrap();
        follow(&b, &mut bb, big).await;
        assert!(bb.catalog().unwrap().objects.is_empty());
        follow(&c, &mut cc, big).await;
        check(cc.catalog().unwrap(), b"Thaw", &[b"Vacation only"]);

        owner
            .sync
            .space_by_id(vacation)
            .await
            .unwrap()
            .remove_member(alice.account())
            .await
            .unwrap();
        owner.flush().await;
        follow(&a, &mut aa, big).await;
        assert!(aa.catalog().unwrap().objects.is_empty());
        assert!(!aa.progress().verified);
        lib.refresh().await.unwrap();
        if encrypted(&lib) {
            lib.refresh_access(&vk).await.unwrap();
        } else {
            assert_eq!(
                lib.provision(vacation, 1).await.unwrap(),
                Default::default()
            );
        }
        lib.checkpoint().await.unwrap();
        follow(&c, &mut cc, big).await;
        assert!(cc.progress().verified);
        check(cc.catalog().unwrap(), b"Thaw", &[b"Vacation only"]);
        charlie.net.set_offline(true);
        lib.trash(&photo).await.unwrap();
        lib.checkpoint().await.unwrap();
        charlie.net.set_offline(false);
        assert_eq!(follow(&c, &mut cc, big).await, (0, 0, 1));
        assert!(cc.progress().verified);
        let restored = lib.restore(&photo).await.unwrap();
        assert_ne!(restored, photo);
        assert!(lib.submit(stale).await.is_err());
        follow(&c, &mut cc, big).await;
        assert!(cc.catalog().unwrap().objects.is_empty());
        lib.checkpoint().await.unwrap();
        let mut after = b.subscribe(None, [family]).await.unwrap();
        follow(&b, &mut after, big).await;
        assert!(after.progress().verified);
        assert!(after.catalog().unwrap().objects.is_empty());
    });
}

#[test]
fn interrupted_feed_requires_all_pages_and_rechecks_scopes() {
    use fsync_proto::{
        Encode, from_slice,
        references::{Frame, Page},
    };
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "creator").await;
        let bob = device(&env, "bob").await;
        env.advance(Duration::from_secs(31 * 86_400));
        let family = space(&owner, "Family", &[&bob]).await;
        let mut lib = create(&owner).await;
        let scope = lib.scope();
        let b = bob.sync.reference_library(scope).unwrap();
        let policy = lib
            .declare(Sharing::CurrentAndFutureMembers, vec![])
            .await
            .unwrap();
        let photo = lib.create(b"One photo").await.unwrap();
        let mut albums = vec![];
        let mut links = vec![];
        for i in 0..8 {
            let f = lib
                .collection(family, format!("Album {i}").as_bytes())
                .await
                .unwrap();
            links.push(
                lib.link(policy, &f, &photo, &vec![b'i'; 1024], vec![])
                    .await
                    .unwrap(),
            );
            albums.push(f);
        }
        lib.checkpoint().await.unwrap();
        let mut sub = Subscription::new(scope, None, [family]);
        let mut stored: Vec<Vec<u8>> = vec![];
        // A single signed path must fit, including any key material.
        // A caller setting a smaller budget must get a size error, never a
        // truncated path or a loop that cannot progress.
        let mut tiny = Subscription::new(scope, None, [family]);
        assert_eq!(
            b.follow(&mut tiny, 1024).await.unwrap_err().code(),
            Some(&ErrorCode::BatchTooLarge)
        );
        // Without envelopes the same paths fit on much smaller pages.
        // Still exercise replay across pages and repeated policies within one.
        let budget = if encrypted(&lib) { 32_768 } else { 16_384 };
        let mut items = 0;
        for _ in 0..20 {
            let stats = sub
                .poll_with(&b, budget, |page| {
                    assert_eq!(page.sequence, stored.len() as u64);
                    assert_eq!(page.catalog.is_some(), page.progress.complete);
                    assert_eq!(page.replace, stored.is_empty());
                    stored.push(page.page.to_vec());
                    Ok::<_, fsync_client::Error>(())
                })
                .await
                .unwrap();
            items += stats.items;
            if stats.complete {
                break;
            }
            assert!(sub.catalog().is_none());
            if stored.len() == 2 {
                // Simulate loss of the entire foreground process between pages.
                sub = Subscription::new(scope, None, [family]);
                for (n, raw) in stored.iter().enumerate() {
                    sub.replay(&b, n as u64, raw).await.unwrap();
                }
                sub.acknowledge(&b).await.unwrap();
            }
        }
        assert!(stored.len() > 3);
        assert!(sub.progress().verified);
        assert_eq!(items, 1);
        assert_eq!(sub.catalog().unwrap().links.len(), 8);
        // The first path in each page is self-contained, even on page N.
        // Reconstruct a legacy-format journal and replay it offline through
        // exactly the same authorization and checkpoint checks.
        let mut expanded = Subscription::new(scope, None, [family]);
        let mut substitutions = 0;
        for (n, raw) in stored.iter().enumerate() {
            let mut page: Page = from_slice(raw).unwrap();
            let mut records = fsync_proto::references::PageRecords::default();
            for frame in &mut page.frames {
                if matches!(frame, Frame::Path(_) | Frame::Repeated(_)) {
                    if matches!(frame, Frame::Repeated(_)) {
                        assert!(
                            fsync_proto::references::PageRecords::default()
                                .decode_path(frame)
                                .is_none()
                        );
                        substitutions += 1;
                    }
                    let path = records.decode_path(frame).unwrap();
                    assert!(path.policy.is_some());
                    assert_eq!(path.material.is_some(), encrypted(&lib));
                    *frame = Frame::Path(fsync_proto::Bytes(path.to_cbor()));
                }
            }
            expanded
                .replay(&b, n as u64, &page.to_cbor())
                .await
                .unwrap();
        }
        assert!(substitutions > 0);
        assert!(expanded.progress().verified);
        assert_eq!(expanded.catalog().unwrap().links.len(), 8);
        // Missing transport page, missing association, incorrect or missing proof.
        let mut gap = Subscription::new(scope, None, [family]);
        gap.replay(&b, 0, &stored[0]).await.unwrap();
        assert!(gap.replay(&b, 1, &stored[2]).await.is_err());
        assert!(gap.catalog().is_none());
        for attack in 0..3 {
            let mut replay = Subscription::new(scope, None, [family]);
            let mut rejected = false;
            let mut edited = false;
            for (n, raw) in stored.iter().enumerate() {
                let mut page: Page = from_slice(raw).unwrap();
                match attack {
                    0 if !edited && n >= 2 => {
                        if let Some(i) =
                            page.frames.iter().position(|f| matches!(f, Frame::Path(_)))
                        {
                            page.frames.remove(i);
                            edited = true;
                        }
                    }
                    1 | 2 if n == 0 => {
                        for frame in &mut page.frames {
                            if let Frame::Audience(m) = frame {
                                edited = true;
                                if attack == 1 {
                                    m.proof.as_mut().unwrap().sets.count = 0;
                                } else {
                                    m.proof = None;
                                }
                            }
                        }
                    }
                    _ => (),
                }
                if replay.replay(&b, n as u64, &page.to_cbor()).await.is_err() {
                    rejected = true;
                    break;
                }
            }
            assert!(edited);
            assert_eq!(rejected, attack != 2);
            assert!(!replay.progress().verified);
        }
        // A narrower filter must never claim complete coverage of the whole audience.
        let mut one = b.subscribe(Some(albums[0].id), [family]).await.unwrap();
        assert_eq!(follow(&b, &mut one, 65536).await, (1, 1, 1));
        assert!(!one.progress().verified);
        assert_eq!(one.catalog().unwrap().collections.len(), 1);

        let mut durable = b.subscribe(None, [family]).await.unwrap();
        assert!(!b.follow(&mut durable, budget).await.unwrap().complete);
        drop(durable);
        let mut durable = b.subscribe(None, [family]).await.unwrap();
        assert_eq!(durable.progress().part, 0);
        assert!(durable.catalog().is_none());
        lib.unlink(&links[0]).await.unwrap();
        lib.checkpoint().await.unwrap();
        // The stale cut must be discarded and replaced. An absent row midway
        // through refresh cannot delete the owner's object.
        assert_eq!(follow(&b, &mut durable, budget).await.1, 7);
        assert!(durable.progress().verified);
        env.advance(Duration::from_secs(86_401));
        assert_eq!(follow(&b, &mut durable, 262144).await, (1, 7, 1));
        assert!(durable.progress().verified);
        let mut reloaded = b.subscribe(None, [family]).await.unwrap();
        assert!(reloaded.progress().verified);
        assert!(b.follow(&mut reloaded, 65536).await.unwrap().idle);
        assert_eq!(reloaded.catalog().unwrap().links.len(), 7);
    });
}

#[test]
fn grant_expiry_bounds_writes_even_before_owner_housekeeping() {
    use fsync_client::machine::MachineGrant;
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = env
            .account(
                &env.person("owner@drive.invalid"),
                "owner",
                DeviceOpts {
                    run: false,
                    ..Default::default()
                },
            )
            .await;
        let s = owner.sync.space("Automation").await.unwrap();
        put(&s, "/probe", b"ok").await;
        owner.flush().await;
        let (machine, account) = crate::machines::service(&env, &owner).await;
        let deadline = env.clock(0).now_ms() + 120_000;
        let g = MachineGrant {
            with_history: true,
            ..MachineGrant::reader(deadline)
        };
        s.delegate_machine(account, g).await.unwrap();
        machine.flush().await.unwrap();
        let mut lib = create(&owner).await;
        let photo = lib.create(b"One").await.unwrap();
        let grant = lib.grant(&photo, s.id()).await.unwrap();
        let initial = lib.revision(&photo).unwrap();
        let safe = owner.sync.space("Another audience").await.unwrap();
        let rel = lib
            .declare(Sharing::CurrentAndFutureMembers, vec![])
            .await
            .unwrap();
        let album = lib.collection(safe.id(), b"Family").await.unwrap();
        let unaffected = lib.create(b"Elsewhere").await.unwrap();
        let key = lib
            .link(rel, &album, &unaffected, b"Before", vec![])
            .await
            .unwrap();
        // One interrupted rotation covers two independent audiences. The
        // expiring link sorts first, followed by a healthy direct grant.
        let expired_album = lib.collection(s.id(), b"Expiring").await.unwrap();
        let partial = lib.create(b"Before interruption").await.unwrap();
        lib.link(rel, &expired_album, &partial, b"Shared", vec![])
            .await
            .unwrap();
        let surviving = lib.grant(&partial, safe.id()).await.unwrap();
        let interrupted = lib.prepare_update(&partial, b"After interruption").unwrap();
        let accepted = lib.authorize(&interrupted).await.unwrap();
        let offline = lib.prepare_update(&unaffected, b"Independent").unwrap();
        assert!(offline.statement().expires_ms > deadline);
        let pending = lib.prepare_update(&photo, b"Two").unwrap();
        assert_eq!(pending.statement().expires_ms, deadline / 1000 * 1000);
        let m = machine.reference_library(lib.scope()).unwrap();
        let mut reader = m.subscribe(None, [s.id()]).await.unwrap();
        assert_eq!(follow(&m, &mut reader, 65536).await, (2, 2, 1));
        assert_eq!(
            title(m.read(&photo, initial, Some(&grant)).await.unwrap()),
            b"One"
        );
        env.advance(Duration::from_secs(121));
        // The admission already succeeded. Replaying the receipt is safe,
        // but releasing previously withheld keys to the expired path is not.
        let cut = lib.position();
        assert_eq!(lib.authorize(&interrupted).await.unwrap(), accepted);
        assert_eq!(lib.position(), cut);
        let replay = lib.submit(interrupted).await;
        if encrypted(&lib) {
            // Repair only the surviving grant. This adds one key refresh
            // to the journal, leaving the original object revision intact.
            assert_eq!(replay.unwrap_err().code(), Some(&ErrorCode::PolicyChanged));
            assert_eq!(lib.position(), cut + 1);
        } else {
            assert_eq!(replay.unwrap(), accepted);
            assert_eq!(lib.position(), cut);
        }
        assert_eq!(lib.revision(&partial).unwrap(), accepted.record);
        assert_eq!(
            title(
                lib.read(&partial, accepted.record, Some(&surviving))
                    .await
                    .unwrap()
            ),
            b"After interruption"
        );
        assert_eq!(
            lib.submit(pending).await.unwrap_err().code(),
            Some(&ErrorCode::PolicyChanged)
        );
        assert!(lib.prepare_update(&photo, b"Too late").is_err());
        lib.submit(offline).await.unwrap();
        lib.update(&unaffected, b"Still available").await.unwrap();
        lib.annotate(&key, b"Updated caption", vec![])
            .await
            .unwrap();
        lib.rename_collection(&album, b"New name").await.unwrap();
        assert!(lib.prepare_update(&photo, b"Still expired").is_err());
        assert_eq!(
            lib.pending().await.unwrap().len(),
            1 + usize::from(encrypted(&lib))
        );
        assert!(matches!(
            m.read(&photo, initial, Some(&grant)).await,
            Err(e) if e.code() == Some(&ErrorCode::NotFound)
        ));
        assert_eq!(follow(&m, &mut reader, 65536).await, (0, 0, 1));
        assert!(reader.catalog().unwrap().objects.is_empty());
    });
}

#[test]
fn a_late_album_label_restores_unchanged_links_in_a_custom_projection() {
    use crate::sharing::{opts, wait_read};
    use fsync_client::Delivery;
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "creator").await;
        let guest = device(&env, "guest").await;
        env.advance(Duration::from_secs(31 * 86_400));
        let s = owner.sync.space("Family").await.unwrap();
        put(&s, "/probe", b"ok").await;
        owner.flush().await;
        let mut lib = create(&owner).await;
        let policy = lib
            .declare(Sharing::CurrentAndFutureMembers, vec![])
            .await
            .unwrap();
        let album = lib.collection(s.id(), b"Family").await.unwrap();

        // The reader gets the new key, but the album label was written
        // before they joined. A later link already uses the new key.
        let inv = s
            .share(
                "/",
                opts(
                    &guest.person.email,
                    Role::Reader,
                    false,
                    Delivery::SelfDelivered,
                ),
            )
            .await
            .unwrap();
        guest.sync.accept_invite(&inv.link, None).await.unwrap();
        assert_eq!(wait_read(&guest, s.id(), "/probe").await, b"ok");
        lib.refresh().await.unwrap();
        let photo = lib.create(b"First").await.unwrap();
        let link = lib
            .link(policy, &album, &photo, b"Caption", vec![])
            .await
            .unwrap();
        let reader = guest.sync.reference_library(lib.scope()).unwrap();
        let mut view = Subscription::new(reader.scope(), None, [s.id()]);
        let big = 1_048_576;
        view.poll_with(&reader, big, |_| Ok::<_, fsync_client::Error>(()))
            .await
            .unwrap();
        let before = view.catalog().unwrap();
        assert_eq!(
            before.collections[&album.id].metadata.is_none(),
            encrypted(&lib)
        );
        assert!(before.objects[&photo.id].content.is_some());
        let revision = before.links[&link.id].revision;

        let label = lib
            .prepare_collection_label(&album, b"Family album")
            .unwrap();
        lib.submit(label).await.unwrap();
        let page = view
            .poll_with(&reader, big, |part| {
                assert!(!part.replace && !part.added_links);
                assert_eq!(part.changed_rows(policy).is_none(), encrypted(&lib));
                let after = part.catalog.unwrap();
                assert!(after.rows(policy).all(|row| row.available()));
                assert_eq!(after.links[&link.id].revision, revision);
                assert_eq!(
                    after.collections[&album.id].metadata.as_deref(),
                    Some(&b"Family album"[..])
                );
                Ok::<_, fsync_client::Error>(())
            })
            .await
            .unwrap();
        assert!(page.complete && !page.idle);
        assert_eq!(page.paths, 0);
    });
}

#[test]
fn rejected_offline_caption_and_no_history_rejoin() {
    use crate::sharing::{opts, wait_read};
    use fsync_client::Delivery;
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "creator").await;
        let bob = device(&env, "bob").await;
        env.advance(Duration::from_secs(31 * 86_400));
        let s = owner.sync.space("Family").await.unwrap();
        put(&s, "/probe", b"ok").await;
        owner.flush().await;
        let family = invite_and_join(&owner, &s, "/", &bob, Role::Writer, "/probe").await;
        let mut lib = create(&owner).await;
        let mut b = bob.sync.reference_library(lib.scope()).unwrap();
        let policy = lib
            .declare(Sharing::CurrentAndFutureMembers, vec![])
            .await
            .unwrap();
        let photo = lib.create(b"Before").await.unwrap();
        let first = lib.revision(&photo).unwrap();
        let f = lib.collection(family, b"Family album").await.unwrap();
        let k = lib
            .link(policy, &f, &photo, b"Old caption", vec![])
            .await
            .unwrap();
        let path = Path {
            kind: Recipient::Link,
            id: k.id,
        };
        lib.checkpoint().await.unwrap();
        let mut sub = b.subscribe(None, [family]).await.unwrap();
        follow(&b, &mut sub, 65536).await;
        assert!(sub.prepare_removal(&b, k.id).is_err());
        let update = sub
            .prepare_annotation(&b, k.id, b"Caption from writer", vec![])
            .unwrap();
        let receipt = b.submit(update).await.unwrap();
        lib.refresh().await.unwrap();
        lib.checkpoint().await.unwrap();
        follow(&b, &mut sub, 65536).await;
        assert_eq!(sub.catalog().unwrap().links[&k.id].revision, receipt.record);
        check(sub.catalog().unwrap(), b"Before", &[b"Caption from writer"]);
        bob.net.set_offline(true);
        let draft = sub.prepare_annotation(&b, k.id, b"Draft", vec![]).unwrap();
        b.stage(&draft).await.unwrap();
        s.remove_member(bob.account()).await.unwrap();
        owner.flush().await;
        lib.refresh().await.unwrap();
        lib.provision(family, 5).await.unwrap();
        lib.update(&photo, b"After").await.unwrap();
        lib.annotate(&k, b"New caption", vec![]).await.unwrap();
        bob.net.set_offline(false);
        assert!(b.submit(draft).await.is_err());
        assert_eq!(b.pending().await.unwrap().len(), 1);
        follow(&b, &mut sub, 65536).await;
        assert!(sub.catalog().unwrap().objects.is_empty());
        fsync_e2e::eventually(&[&bob], "removed before rejoin", || async {
            (!bob
                .sync
                .spaces()
                .await
                .ok()?
                .iter()
                .any(|v| v.space_id == family))
            .then_some(())
        })
        .await;
        // A retained offline probe predating removal cannot demonstrate
        // successful re-enrollment. Wait for a file from the new epoch.
        put(&s, "/rejoined", b"new").await;
        owner.flush().await;
        let inv = s
            .share(
                "/",
                opts(
                    &bob.person.email,
                    Role::Reader,
                    false,
                    Delivery::SelfDelivered,
                ),
            )
            .await
            .unwrap();
        bob.sync.accept_invite(&inv.link, None).await.unwrap();
        assert_eq!(wait_read(&bob, family, "/rejoined").await, b"new");
        lib.refresh().await.unwrap();
        let current = lib.revision(&photo).unwrap();
        assert!(b.read(&photo, first, Some(&path)).await.is_err());
        check_admitted(
            &lib,
            b.read(&photo, current, Some(&path)).await.unwrap(),
            b"After",
        );
        let mut work = 0;
        for _ in 0..5 {
            let result = lib.provision(family, 1).await.unwrap();
            work += result.collections + result.annotations + result.deliveries;
            if !result.more {
                break;
            }
        }
        assert_eq!(work, if encrypted(&lib) { 3 } else { 0 });
        assert!(!lib.provision(family, 1).await.unwrap().more);
        lib.checkpoint().await.unwrap();
        follow(&b, &mut sub, 65536).await;
        assert!(sub.progress().verified);
        check(sub.catalog().unwrap(), b"After", &[b"New caption"]);
        assert_eq!(
            sub.catalog().unwrap().collections[&f.id]
                .metadata
                .as_deref(),
            Some(&b"Family album"[..])
        );
        assert!(
            sub.prepare_annotation(&b, k.id, b"Read only now", vec![])
                .is_err()
        );
        assert_eq!(b.pending().await.unwrap().len(), 1);
    });
}

#[test]
fn committed_update_repairs_only_the_surviving_direct_grant() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let alice = device(&env, "alice").await;
        let bob = device(&env, "bob").await;
        env.advance(Duration::from_secs(31 * 86_400));
        let family = space(&owner, "Family", &[&alice, &bob]).await;
        let independent = space(&owner, "Personal", &[&alice]).await;
        let mut lib = create(&owner).await;
        let a = alice.sync.reference_library(lib.scope()).unwrap();
        let b = bob.sync.reference_library(lib.scope()).unwrap();
        let policy = lib
            .declare(Sharing::CurrentAndFutureMembers, vec![])
            .await
            .unwrap();
        let photo = lib.create(b"Before").await.unwrap();
        let f = lib.collection(family, b"Family album").await.unwrap();
        let k = lib
            .link(policy, &f, &photo, b"Caption", vec![])
            .await
            .unwrap();
        let path = Path {
            kind: Recipient::Link,
            id: k.id,
        };
        let direct = lib.grant(&photo, independent).await.unwrap();
        let pending = lib.prepare_update(&photo, b"During").unwrap();
        let approved = lib.authorize(&pending).await.unwrap();
        lib.unlink(&k).await.unwrap();
        assert_eq!(lib.submit(pending).await.unwrap(), approved);
        assert!(lib.pending().await.unwrap().is_empty());
        assert!(b.read(&photo, approved.record, Some(&path)).await.is_err());
        assert_eq!(
            title(
                a.read(&photo, approved.record, Some(&direct))
                    .await
                    .unwrap()
            ),
            b"During"
        );
        let after = lib.update(&photo, b"After").await.unwrap();
        assert_eq!(
            title(a.read(&photo, after.record, Some(&direct)).await.unwrap()),
            b"After"
        );
        lib.revoke(&direct).await.unwrap();
        assert!(a.read(&photo, after.record, Some(&direct)).await.is_err());
    });
}

#[test]
fn enrollment_and_duplicate_survive_lost_replies() {
    use fsync_e2e::{Action, Matcher};
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let source = owner.sync.space("Photos").await.unwrap();
        let id = source.id();
        let approval = Approval {
            migration: Hash32([42; 32]),
            confidentiality: source.confidentiality().unwrap(),
            retention_ms: 86_400_000,
        };
        let commit = Matcher::any("/v1/references/commit");
        let lost = owner.net.on_http(commit.clone(), |_, _| Action::Drop);
        assert!(
            owner
                .sync
                .create_reference_library(&source, approval)
                .await
                .is_err()
        );
        owner.net.remove(lost);
        drop(source);
        let owner = owner.restart(&env).await;
        let source = owner.sync.space_by_id(id).await.unwrap();
        let (original, pending) = owner.sync.reference_enrollment(id).await.unwrap().unwrap();
        assert_eq!(original.pending().await.unwrap()[0].id(), pending.id());
        let mismatch = Approval {
            migration: Hash32([43; 32]),
            ..approval
        };
        assert!(
            owner
                .sync
                .create_reference_library(&source, mismatch)
                .await
                .is_err()
        );
        let mut lib = owner
            .sync
            .create_reference_library(&source, approval)
            .await
            .unwrap();
        assert_eq!(lib.scope(), original.scope());
        assert!(lib.pending().await.unwrap().is_empty());
        let again = owner
            .sync
            .create_reference_library(&source, approval)
            .await
            .unwrap();
        assert_eq!(lib.scope(), again.scope());

        let rel = lib.declare(Sharing::IndexOnly, vec![]).await.unwrap();
        let photo = lib.create(b"First snow").await.unwrap();
        let album = lib.collection(id, b"Family").await.unwrap();
        let key = lib.link(rel, &album, &photo, b"", vec![]).await.unwrap();
        let duplicate = lib
            .prepare_link(rel, &album, &photo, b"", vec![])
            .await
            .unwrap();
        let lost = owner.net.on_http(commit, |_, _| Action::Drop);
        assert!(lib.submit(duplicate).await.is_err());
        owner.net.remove(lost);
        lib.unlink(&key).await.unwrap();
        let retry = lib.pending().await.unwrap().pop().unwrap();
        assert_eq!(lib.submit(retry).await.unwrap().existing, Some(key.id));
        assert!(lib.link_revision(&key).is_err());
        assert!(lib.pending().await.unwrap().is_empty());
    });
}

#[test]
fn space_checkpoints_do_not_change_access_or_invalidate_staged_edits() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let bob = device(&env, "bob").await;
        env.advance(Duration::from_secs(31 * 86_400));
        let family = owner.sync.space("Family").await.unwrap();
        let source = owner.sync.space("Private library").await.unwrap();
        put(&family, "/check", b"Family").await;
        put(&source, "/note", b"Private").await;
        owner.flush().await;
        let space = invite_and_join(&owner, &family, "/", &bob, Role::Reader, "/check").await;
        let mut lib = create(&owner).await;
        let reader = bob.sync.reference_library(lib.scope()).unwrap();
        let policy = lib
            .declare(Sharing::CurrentAndFutureMembers, vec![])
            .await
            .unwrap();
        let album = lib.collection(space, b"Family").await.unwrap();
        let photo = lib.create(b"Snow").await.unwrap();
        let link = lib
            .link(policy, &album, &photo, b"Caption", vec![])
            .await
            .unwrap();
        let path = Path {
            kind: Recipient::Link,
            id: link.id,
        };
        let first = lib.revision(&photo).unwrap();
        let head = lib.refresh().await.unwrap();
        let edit = lib.prepare_update(&photo, b"First snow").unwrap();
        for s in [&family, &source] {
            put(s, "/checkpoint", b"Independent").await;
            owner.flush().await;
            s.checkpoint_now().await.unwrap();
            assert_eq!(lib.refresh().await.unwrap(), head);
            assert_eq!(
                title(reader.read(&photo, first, Some(&path)).await.unwrap()),
                b"Snow"
            );
        }
        let updated = lib.submit(edit).await.unwrap();
        assert_eq!(head, updated.policy);
        assert_eq!(
            title(
                reader
                    .read(&photo, updated.record, Some(&path))
                    .await
                    .unwrap()
            ),
            b"First snow"
        );
        lib.checkpoint().await.unwrap();
    });
}

#[test]
fn offline_owner_can_prepare_edits_after_failure_or_restart() {
    use fsync_client::Error;
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let mut lib = create(&owner).await;
        let scope = lib.scope();
        let photo = lib.create(b"Snow").await.unwrap();
        let revision = lib.revision(&photo).unwrap();
        let head = lib.refresh().await.unwrap();
        owner.net.set_offline(true);
        assert!(lib.refresh().await.is_err());
        assert_eq!(lib.revision(&photo).unwrap(), revision);
        let staged = lib.prepare_update(&photo, b"First snow").unwrap();
        lib.stage(&staged).await.unwrap();
        drop(lib);
        let owner = owner.restart(&env).await;
        owner.net.set_offline(true);
        let mut lib = owner.sync.reference_library(scope).unwrap();
        assert!(matches!(lib.revision(&photo), Err(Error::KeyUnavailable)));
        assert_eq!(lib.open_local().await.unwrap(), head);
        assert!(lib.refresh().await.is_err());
        assert_eq!(lib.revision(&photo).unwrap(), revision);
        lib.prepare_update(&photo, b"Another draft").unwrap();
        let saved = lib.pending().await.unwrap().pop().unwrap();
        assert_eq!(saved.record(), staged.record());
        owner.net.set_offline(false);
        let receipt = lib.submit(saved).await.unwrap();
        assert_eq!(
            title(lib.read(&photo, receipt.record, None).await.unwrap()),
            b"First snow"
        );
    });
}

#[test]
fn deleting_an_audience_preserves_other_paths_and_cold_owner_replay() {
    use fsync_client::KeyChoice;
    use fsync_server::workers::storage::purge_space;
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let bob = device(&env, "bob").await;
        env.advance(Duration::from_secs(31 * 86_400));
        let a = owner.sync.space("Family").await.unwrap();
        let b = owner.sync.space("Vacation").await.unwrap();
        put(&a, "/member", b"Family").await;
        put(&b, "/member", b"Vacation").await;
        owner.flush().await;
        let family = invite_and_join(&owner, &a, "/", &bob, Role::Writer, "/member").await;
        let vacation = invite_and_join(&owner, &b, "/", &bob, Role::Reader, "/member").await;
        let mut lib = create(&owner).await;
        let scope = lib.scope();
        let rel = lib
            .declare(Sharing::CurrentAndFutureMembers, vec![])
            .await
            .unwrap();
        let photo = lib.create(b"One").await.unwrap();
        let f = lib.collection(family, b"Family").await.unwrap();
        let v = lib.collection(vacation, b"Vacation").await.unwrap();
        let k = lib.link(rel, &f, &photo, b"Family", vec![]).await.unwrap();
        lib.link(rel, &v, &photo, b"Vacation", vec![])
            .await
            .unwrap();
        let mut reader = bob.sync.reference_library(scope).unwrap();
        let mut sub = reader.subscribe(None, [family, vacation]).await.unwrap();
        follow(&reader, &mut sub, 65536).await;
        let change = sub
            .prepare_annotation(&reader, k.id, b"Writer", vec![])
            .unwrap();
        reader.submit(change).await.unwrap();
        lib.refresh().await.unwrap();
        // One closure must clean multiple albums and the direct index,
        // while preserving access to the same object through Vacation.
        lib.grant(&photo, family).await.unwrap();
        for _ in 0..3 {
            let other = lib.collection(family, b"Sibling").await.unwrap();
            lib.link(rel, &other, &photo, b"Other", vec![])
                .await
                .unwrap();
        }
        let old = lib.prepare_update(&photo, b"Stale").unwrap();
        a.delete().await.unwrap();
        lib.refresh().await.unwrap();
        assert_eq!(
            lib.submit(old).await.unwrap_err().code(),
            Some(&ErrorCode::PolicyChanged)
        );
        assert!(lib.prepare_collection_label(&f, b"Closed").is_err());
        assert!(lib.provision(family, 1).await.is_err());
        lib.update(&photo, b"Two").await.unwrap();
        lib.checkpoint().await.unwrap();
        let mut remaining = reader.subscribe(None, [vacation]).await.unwrap();
        follow(&reader, &mut remaining, 65536).await;
        check(remaining.catalog().unwrap(), b"Two", &[b"Vacation"]);
        assert!(remaining.progress().verified);
        let state = env.server.server().state();
        {
            use fsync_server::{
                domain::references::cleanup_page,
                run_read, run_write,
                store::{Dir, KeyRange, Table},
            };
            for _ in 0..32 {
                let now = state.now_ms();
                run_write(state.meta.clone(), move |tx| cleanup_page(tx, now, 1))
                    .await
                    .unwrap();
            }
            let all = run_read(state.meta.clone(), |tx| {
                tx.scan(Table::Reference, KeyRange::all(), 1000, Dir::Asc)
            })
            .await
            .unwrap();
            let rows = |tag| all.iter().filter(|(key, _)| key[0] == tag).count();
            for tag in [14, 17, 18] {
                assert_eq!(rows(tag), 0, "tag {tag}");
            }
            for tag in [9, 10, 11, 12, 23] {
                assert_eq!(rows(tag), 1, "tag {tag}");
            }
        }
        assert!(purge_space(state, family.0).await.unwrap() > 0);
        let cold = env
            .second_device(&owner, "Cold", DeviceOpts::default(), KeyChoice::Primary)
            .await;
        let mut replay = cold.sync.reference_library(scope).unwrap();
        replay.refresh().await.unwrap();
        replay.update(&photo, b"Three").await.unwrap();
        replay.checkpoint().await.unwrap();
        follow(&reader, &mut remaining, 65536).await;
        check(remaining.catalog().unwrap(), b"Three", &[b"Vacation"]);
        assert!(remaining.progress().verified);
        drop(replay);
        let cold = cold.restart(&env).await;
        cold.net.set_offline(true);
        let mut replay = cold.sync.reference_library(scope).unwrap();
        replay.open_local().await.unwrap();
        let tombstone = replay.prepare_trash(&photo).unwrap();
        cold.net.set_offline(false);
        replay.submit(tombstone).await.unwrap();
        replay.checkpoint().await.unwrap();
        follow(&reader, &mut remaining, 65536).await;
        assert!(remaining.catalog().unwrap().objects.is_empty());
        let source = lib.enrollment().unwrap().source.space;
        owner
            .sync
            .space_by_id(source)
            .await
            .unwrap()
            .delete()
            .await
            .unwrap();
        assert!(purge_space(state, source.0).await.unwrap() > 0);
        // The cluster-wide query key predates every library and must survive
        // deletion. Read two rows to catch any leftover evidence after it.
        let only_cursor_key = fsync_server::run_read(state.meta.clone(), |tx| {
            use fsync_server::store::{Dir, KeyRange, Table};
            tx.scan(Table::Reference, KeyRange::all(), 2, Dir::Asc)
                .map(|rows| rows.len() == 1 && rows[0].0.as_slice() == b"\x00query/1")
        })
        .await
        .unwrap();
        assert!(
            only_cursor_key,
            "library and retained audience evidence must be gone"
        );
        // The independent audience survives and may start another library.
        owner
            .sync
            .create_reference_library(
                &b,
                Approval {
                    migration: Hash32([33; 32]),
                    confidentiality: b.confidentiality().unwrap(),
                    retention_ms: 86_400_000,
                },
            )
            .await
            .unwrap();
    });
}

#[test]
fn a_single_cleanup_page_preserves_a_restored_photo_and_its_new_link() {
    use fsync_server::{
        domain::references::cleanup_page,
        run_read, run_write,
        store::{Dir, KeyRange, Table},
    };
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "reader").await;
        env.advance(Duration::from_secs(31 * 86_400));
        let family = space(&owner, "Family", &[&guest]).await;
        let mut lib = create(&owner).await;
        let policy = lib
            .declare(Sharing::CurrentAndFutureMembers, vec![])
            .await
            .unwrap();
        let album = lib.collection(family, b"Family").await.unwrap();
        let first = lib.create(b"First").await.unwrap();
        lib.link(policy, &album, &first, b"Original", vec![])
            .await
            .unwrap();
        lib.update(&first, b"Second").await.unwrap();
        lib.update(&first, b"Third").await.unwrap();
        lib.trash(&first).await.unwrap();
        let restored = lib.restore(&first).await.unwrap();
        lib.link(policy, &album, &restored, b"Restored", vec![])
            .await
            .unwrap();
        lib.checkpoint().await.unwrap();

        // Multiple retired prefixes belong to the old incarnation. All
        // their rows fit in one page, including any already-empty jobs.
        let state = env.server.server().state();
        let queued = || {
            run_read(state.meta.clone(), |tx| {
                tx.scan(
                    Table::Reference,
                    KeyRange::prefix(&measurement::CLEANUP, &mut Vec::new()),
                    9,
                    Dir::Asc,
                )
            })
        };
        assert!(queued().await.unwrap().len() > 1);
        let now = state.now_ms();
        let n = run_write(state.meta.clone(), move |tx| cleanup_page(tx, now, 128))
            .await
            .unwrap();
        assert!(n > 0);
        assert!(queued().await.unwrap().is_empty());
        let reader = guest.sync.reference_library(lib.scope()).unwrap();
        let mut view = reader.subscribe(None, [family]).await.unwrap();
        follow(&reader, &mut view, 1_048_576).await;
        assert!(view.progress().verified);
        check(view.catalog().unwrap(), b"Third", &[b"Restored"]);
    });
}

#[test]
fn retired_envelopes_do_not_outlive_their_paths_or_generations() {
    use fsync_server::{
        AppState,
        domain::references::cleanup_page,
        run_read, run_write,
        store::{Dir, KeyRange, Table},
    };
    async fn rows(state: &AppState) -> (usize, usize, usize) {
        // Drain in tiny batches. Some jobs are empty after a foreground unlink.
        for _ in 0..16 {
            let now = state.now_ms();
            run_write(state.meta.clone(), move |tx| cleanup_page(tx, now, 1))
                .await
                .unwrap();
        }
        let all = run_read(state.meta.clone(), |tx| {
            tx.scan(Table::Reference, KeyRange::all(), 1000, Dir::Asc)
        })
        .await
        .unwrap();
        let count = |tag| all.iter().filter(|(key, _)| key[0] == tag).count();
        assert_eq!(count(14), 0);
        (count(20), count(21), count(30))
    }
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let state = env.server.server().state();
        let space = owner.sync.space("Family").await.unwrap();
        let mut lib = create(&owner).await;
        let rel = lib
            .declare(Sharing::CurrentAndFutureMembers, vec![])
            .await
            .unwrap();
        let album = lib.collection(space.id(), b"Family").await.unwrap();
        let photo = lib.create(b"First").await.unwrap();
        let k = lib
            .link(rel, &album, &photo, b"Portrait", vec![])
            .await
            .unwrap();
        // A readable library must never create any of the three indexes.
        let key = usize::from(encrypted(&lib));
        assert_eq!(rows(state).await, (key, 0, 0));
        lib.update(&photo, b"Second").await.unwrap();
        lib.update(&photo, b"Third").await.unwrap();
        assert_eq!(rows(state).await, (0, key, key));
        let path = Path {
            kind: Recipient::Link,
            id: k.id,
        };
        if encrypted(&lib) {
            lib.refresh_access(&path).await.unwrap();
            lib.refresh_access(&path).await.unwrap();
        } else {
            assert!(matches!(
                lib.refresh_access(&path).await,
                Err(fsync_client::Error::InvalidArgument(_))
            ));
        }
        // One current replacement and one generation opening. The next
        // rotation collects both superseded entries.
        assert_eq!(rows(state).await, (key, key, key));
        lib.update(&photo, b"Fourth").await.unwrap();
        assert_eq!(rows(state).await, (0, key, key));
        lib.unlink(&k).await.unwrap();
        assert_eq!(rows(state).await, (0, key, 0));
        lib.link(rel, &album, &photo, b"Portrait", vec![])
            .await
            .unwrap();
        lib.update(&photo, b"Fifth").await.unwrap();
        lib.trash(&photo).await.unwrap();
        env.advance(Duration::from_secs(86401));
        lib.purge(&photo).await.unwrap();
        assert_eq!(rows(state).await, (0, 0, 0));
    });
}

#[test]
fn another_publisher_recovers_abandoned_link_generation_refresh_and_grant() {
    use fsync_client::KeyChoice;
    use fsync_e2e::{Action as Network, Matcher};
    use fsync_proto::references::Action;
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let bob = device(&env, "bob").await;
        env.advance(Duration::from_secs(31 * 86_400));
        let s = owner.sync.space("Family").await.unwrap();
        put(&s, "/probe", b"Hello").await;
        owner.flush().await;
        let space = invite_and_join(&owner, &s, "/", &bob, Role::Reader, "/probe").await;
        let mut a = create(&owner).await;
        let rel = a
            .declare(Sharing::CurrentAndFutureMembers, vec![])
            .await
            .unwrap();
        let f = a.collection(space, b"Family").await.unwrap();
        let photo = a.create(b"One").await.unwrap();
        let reader = bob.sync.reference_library(a.scope()).unwrap();
        let other = env
            .second_device(&owner, "Backup", DeviceOpts::default(), KeyChoice::Primary)
            .await;
        let mut b = other.sync.reference_library(a.scope()).unwrap();

        let draft = a
            .prepare_link(rel, &f, &photo, b"Caption", vec![])
            .await
            .unwrap();
        let Action::Link(link) = &draft.statement().action else {
            panic!()
        };
        let path = Path {
            kind: Recipient::Link,
            id: link.key.id,
        };
        let first = a.revision(&photo).unwrap();
        a.authorize(&draft).await.unwrap();
        check_admitted(
            &a,
            reader.read(&photo, first, Some(&path)).await.unwrap(),
            b"One",
        );
        let keys = encrypted(&a);
        assert_eq!(
            b.provision(space, 8).await.unwrap().deliveries,
            usize::from(keys)
        );
        assert_eq!(
            title(reader.read(&photo, first, Some(&path)).await.unwrap()),
            b"One"
        );

        a.refresh().await.unwrap();
        let edit = a.prepare_update(&photo, b"Two").unwrap();
        a.authorize(&edit).await.unwrap();
        b.refresh().await.unwrap();
        let replacement = b.prepare_update(&photo, b"Three").unwrap();
        let Action::Update(rev) = &replacement.statement().action else {
            panic!()
        };
        assert_eq!(
            rev.distribution.as_ref().map(|d| d.rotate),
            keys.then_some(true)
        );
        let third = b.submit(replacement).await.unwrap().record;
        assert_eq!(
            title(reader.read(&photo, third, Some(&path)).await.unwrap()),
            b"Three"
        );
        let normal = b.prepare_update(&photo, b"Four").unwrap();
        let Action::Update(rev) = &normal.statement().action else {
            panic!()
        };
        assert_eq!(
            rev.distribution.as_ref().map(|d| d.rotate),
            keys.then_some(false)
        );
        // A signed offline edit can race a refresh by the other publisher.
        a.refresh().await.unwrap();
        if keys {
            a.refresh_access(&path).await.unwrap();
        } else {
            assert_eq!(a.provision(space, 8).await.unwrap(), Default::default());
        }
        let fourth = b.submit(normal).await.unwrap().record;
        assert_eq!(
            title(reader.read(&photo, fourth, Some(&path)).await.unwrap()),
            b"Four"
        );
        let next = b.prepare_update(&photo, b"After repair").unwrap();
        let Action::Update(rev) = &next.statement().action else {
            panic!()
        };
        assert_eq!(
            rev.distribution.as_ref().map(|d| d.rotate),
            keys.then_some(true)
        );
        let fifth = b.submit(next).await.unwrap().record;
        assert_eq!(
            title(reader.read(&photo, fifth, Some(&path)).await.unwrap()),
            b"After repair"
        );

        let commit = Matcher::any("/v1/references/commit");
        a.refresh().await.unwrap();
        if keys {
            let lost = owner.net.on_http(commit.clone(), |_, _| Network::Drop);
            assert!(a.refresh_access(&path).await.is_err());
            owner.net.remove(lost);
        }
        // A lost refresh reply does not hide a healthy generation.
        assert_eq!(b.provision(space, 8).await.unwrap().deliveries, 0);
        assert_eq!(
            title(reader.read(&photo, fifth, Some(&path)).await.unwrap()),
            b"After repair"
        );

        a.refresh().await.unwrap();
        let lost = owner.net.on_http(commit, |_, _| Network::Drop);
        assert!(a.grant(&photo, space).await.is_err());
        owner.net.remove(lost);
        let direct = a
            .pending()
            .await
            .unwrap()
            .iter()
            .find_map(|p| match &p.statement().action {
                Action::Grant(g) => Some(Path {
                    kind: Recipient::Direct,
                    id: g.id,
                }),
                _ => None,
            })
            .unwrap();
        assert_eq!(
            b.provision(space, 8).await.unwrap().deliveries,
            usize::from(keys)
        );
        assert_eq!(
            title(reader.read(&photo, fifth, Some(&direct)).await.unwrap()),
            b"After repair"
        );
        assert_eq!(b.provision(space, 8).await.unwrap().deliveries, 0);
        // A cold handle checks the server once and does not rotate or republish
        // healthy paths during a second reconciliation.
        let mut fresh = other.sync.reference_library(a.scope()).unwrap();
        let status = fresh.provision(space, 8).await.unwrap();
        assert!(!status.more);
        assert_eq!(status.deliveries, 0);
    });
}

#[test]
fn snapshot_catches_up_during_continuous_unrelated_edits() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "creator").await;
        let bob = device(&env, "bob").await;
        env.advance(Duration::from_secs(31 * 86_400));
        let family = space(&owner, "Family", &[&bob]).await;
        let mut lib = create(&owner).await;
        let scope = lib.scope();
        let b = bob.sync.reference_library(scope).unwrap();
        let policy = lib
            .declare(Sharing::CurrentAndFutureMembers, vec![])
            .await
            .unwrap();
        let photo = lib.create(b"One photo").await.unwrap();
        let private = lib.create(b"Owner only").await.unwrap();
        let mut albums = vec![];
        let mut links = vec![];
        for i in 0..8 {
            let f = lib
                .collection(family, format!("Album {i}").as_bytes())
                .await
                .unwrap();
            links.push(lib.link(policy, &f, &photo, b"old", vec![]).await.unwrap());
            albums.push(f);
        }
        lib.checkpoint().await.unwrap();
        let mut busy = Subscription::new(scope, None, [family]);
        let budget = 32768;
        let mut changed = false;
        for page in 0..32 {
            let stats = b.follow(&mut busy, budget).await.unwrap();
            if stats.complete {
                break;
            }
            assert!(busy.catalog().is_none());
            lib.update(&private, format!("draft {page}").as_bytes())
                .await
                .unwrap();
            if !changed && stats.paths > 0 {
                lib.update(&photo, b"Live").await.unwrap();
                lib.rename_collection(&albums[0], b"Name").await.unwrap();
                lib.annotate(&links[0], b"new", vec![]).await.unwrap();
                changed = true;
            }
        }
        assert!(changed && busy.progress().complete);
        assert!(!busy.progress().verified);
        let catalog = busy.catalog().unwrap();
        check(
            catalog,
            b"Live",
            &[
                b"new", b"old", b"old", b"old", b"old", b"old", b"old", b"old",
            ],
        );
        assert_eq!(
            catalog.collections[&albums[0].id].metadata.as_deref(),
            Some(&b"Name"[..])
        );
        lib.checkpoint().await.unwrap();
        follow(&b, &mut busy, budget).await;
        assert!(busy.progress().verified);

        // More than one batch of distinct changed objects. A publisher moves
        // one not-yet-replayed record to a later slot during catch-up.
        for n in 0..66 {
            let unshared = lib.create(b"private").await.unwrap();
            lib.update(&unshared, format!("unrelated {n}").as_bytes())
                .await
                .unwrap();
        }
        lib.update(&photo, b"Latest").await.unwrap();
        let part = b.follow(&mut busy, budget).await.unwrap();
        assert!(!part.complete && part.items == 0);
        assert!(busy.retained().is_some());
        assert_eq!(busy.catalog().unwrap().links.len(), 8);
        lib.update(&photo, b"Moved").await.unwrap();
        lib.checkpoint().await.unwrap();
        let (items, paths, _) = follow(&b, &mut busy, budget).await;
        assert_eq!((items, paths), (1, 1));
        assert_eq!(busy.catalog().unwrap().links.len(), 8);
        assert!(busy.progress().verified);
        assert_eq!(
            busy.catalog().unwrap().objects[&photo.id]
                .content
                .as_ref()
                .unwrap()
                .metadata,
            b"Moved"
        );
        let resumed = b.subscribe(None, [family]).await.unwrap();
        assert!(resumed.progress().verified);
        assert_eq!(resumed.catalog().unwrap().objects.len(), 1);
    });
}

#[test]
fn another_owner_device_recovers_enrollment_and_only_unsent_approvals_can_be_abandoned() {
    use fsync_client::KeyChoice;
    use fsync_e2e::{Action, Matcher};
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let bob = device(&env, "guest").await;
        env.advance(Duration::from_secs(31 * 86400));
        let source = owner.sync.space("Source").await.unwrap();
        put(&source, "/member", b"ok").await;
        owner.flush().await;
        invite_and_join(&owner, &source, "/", &bob, Role::Reader, "/member").await;
        let approval = Approval {
            migration: Hash32([44; 32]),
            confidentiality: source.confidentiality().unwrap(),
            retention_ms: 86_400_000,
        };
        let (local, draft) = owner
            .sync
            .prepare_reference_library(&source, approval)
            .await
            .unwrap();
        local.stage(&draft).await.unwrap();
        let lost = owner
            .net
            .on_http(Matcher::any("/v1/references/locate"), |_, _| Action::Drop);
        assert!(
            owner
                .sync
                .abandon_reference_enrollment(&source, draft.id())
                .await
                .is_err()
        );
        owner.net.remove(lost);
        assert!(
            owner
                .sync
                .reference_enrollment(source.id())
                .await
                .unwrap()
                .is_some()
        );
        owner
            .sync
            .abandon_reference_enrollment(&source, draft.id())
            .await
            .unwrap();
        assert!(local.pending().await.unwrap().is_empty());
        assert!(
            owner
                .sync
                .reference_enrollment(source.id())
                .await
                .unwrap()
                .is_none()
        );
        let next = Approval {
            retention_ms: 172_800_000,
            ..approval
        };
        let lost = owner
            .net
            .on_http(Matcher::any("/v1/references/commit"), |_, _| Action::Drop);
        assert!(
            owner
                .sync
                .create_reference_library(&source, next)
                .await
                .is_err()
        );
        owner.net.remove(lost);
        let (lib, op) = owner
            .sync
            .reference_enrollment(source.id())
            .await
            .unwrap()
            .unwrap();
        assert!(
            owner
                .sync
                .abandon_reference_enrollment(&source, op.id())
                .await
                .is_err()
        );
        let foreign = bob.sync.space_by_id(source.id()).await.unwrap();
        assert!(bob.sync.recover_reference_library(&foreign).await.is_err());
        let other = env
            .second_device(&owner, "Backup", DeviceOpts::default(), KeyChoice::Primary)
            .await;
        let s = other.sync.space_by_id(source.id()).await.unwrap();
        assert!(
            other
                .sync
                .reference_enrollment(s.id())
                .await
                .unwrap()
                .is_none()
        );
        let recovered = other
            .sync
            .recover_reference_library(&s)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(recovered.scope(), lib.scope());
        assert_eq!(recovered.enrollment().unwrap().migration, next.migration);
        assert_eq!(
            other
                .sync
                .create_reference_library(&s, approval)
                .await
                .err()
                .expect("conflicting migration")
                .code(),
            Some(&ErrorCode::PolicyChanged)
        );
        let mut retry = other.sync.create_reference_library(&s, next).await.unwrap();
        assert_eq!(retry.scope(), lib.scope());
        retry.create(b"New after recovery").await.unwrap();
        assert!(retry.pending().await.unwrap().is_empty());
    });
}

#[test]
fn alternating_handles_resume_local_history_without_forcing_new_generations() {
    use fsync_e2e::{Action as Network, Matcher};
    use fsync_proto::references::{Action, History};
    use std::{cell::RefCell, rc::Rc};
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let family = owner.sync.space("Family").await.unwrap();
        let mut a = create(&owner).await;
        let rel = a
            .declare(Sharing::CurrentAndFutureMembers, vec![])
            .await
            .unwrap();
        let f = a.collection(family.id(), b"Album").await.unwrap();
        let photo = a.create(b"One").await.unwrap();
        a.link(rel, &f, &photo, b"caption", vec![]).await.unwrap();
        a.update(&photo, b"Two").await.unwrap();
        let mut b = owner.sync.reference_library(a.scope()).unwrap();
        b.open_local().await.unwrap();
        let requests = Rc::new(RefCell::new(vec![]));
        let received = requests.clone();
        let capture = owner
            .net
            .on_http(Matcher::any("/v1/references/history"), move |req, _| {
                let history: History = fsync_proto::from_slice(&req.body).unwrap();
                received.borrow_mut().push(history.after);
                Network::Keep
            });
        for n in 0..4 {
            b.create(b"Private").await.unwrap();
            requests.borrow_mut().clear();
            a.refresh().await.unwrap();
            assert_eq!(requests.borrow().as_slice(), &[b.position()]);
            let next = a.prepare_update(&photo, &[n]).unwrap();
            let Action::Update(rev) = &next.statement().action else {
                panic!()
            };
            assert_eq!(
                rev.distribution.as_ref().map(|d| d.rotate),
                encrypted(&a).then_some(false)
            );
            a.submit(next).await.unwrap();
        }
        owner.net.remove(capture);
    });
}

mod query;
mod scale;
mod sql;

#[test]
fn unrelated_import_does_not_restart_or_expand_a_reader_snapshot() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let bob = device(&env, "reader").await;
        env.advance(Duration::from_secs(31 * 86400));
        let family = space(&owner, "Family", &[&bob]).await;
        let vacation = owner.sync.space("Vacation").await.unwrap();
        let mut lib = create(&owner).await;
        let relation = lib
            .declare(Sharing::CurrentAndFutureMembers, vec![])
            .await
            .unwrap();
        let album = lib.collection(family, b"Family").await.unwrap();
        let mut visible = vec![];
        for i in 0..8 {
            let photo = lib.create(&[i]).await.unwrap();
            let link = lib
                .link(relation, &album, &photo, b"Seen", vec![])
                .await
                .unwrap();
            visible.push(link);
        }
        lib.checkpoint().await.unwrap();
        let b = bob.sync.reference_library(lib.scope()).unwrap();
        let mut sub = Subscription::new(lib.scope(), None, [family]);
        let budget = 32768;
        let mut other = None;
        let mut private = vec![];
        let mut received = (0, 0);
        for i in 0..24 {
            let p = b.follow(&mut sub, budget).await.unwrap();
            received.0 += p.items;
            received.1 += p.paths;
            if p.complete {
                break;
            }
            assert!(sub.catalog().is_none());
            if other.is_none() {
                other = Some(lib.collection(vacation.id(), b"Vacation").await.unwrap());
            }
            let item = lib.create(&[i + 10]).await.unwrap();
            private.push(
                lib.link(
                    relation,
                    other.as_ref().unwrap(),
                    &item,
                    b"Unrelated",
                    vec![],
                )
                .await
                .unwrap(),
            );
        }
        assert!(private.len() > 1);
        assert_eq!(received, (8, 8));
        assert_eq!(sub.catalog().unwrap().objects.len(), 8);
        assert_eq!(sub.catalog().unwrap().collections.len(), 1);
        assert!(!sub.progress().verified);
        lib.unlink(&private[0]).await.unwrap();
        let independent = lib.grant(&private[1].object, vacation.id()).await.unwrap();
        lib.revoke(&independent).await.unwrap();
        lib.delete_collection(other.as_ref().unwrap())
            .await
            .unwrap();
        lib.checkpoint().await.unwrap();
        let (items, paths, _) = follow(&b, &mut sub, budget).await;
        assert_eq!((items, paths), (0, 0));
        assert!(sub.progress().verified);
        // A single new photo in an existing album fits one page, even
        // when a fresh snapshot of the album would take several pages.
        let added = lib.create(b"One more").await.unwrap();
        lib.link(relation, &album, &added, b"New", vec![])
            .await
            .unwrap();
        lib.checkpoint().await.unwrap();
        let first = b.follow(&mut sub, budget).await.unwrap();
        assert!(first.complete);
        assert_eq!((first.items, first.paths), (1, 1));
        assert_eq!(sub.catalog().unwrap().links.len(), 9);
        assert!(sub.catalog().unwrap().objects.contains_key(&added.id));
        assert!(sub.progress().verified);
        // A removal in the visible audience must force a fresh view.
        lib.unlink(&visible[0]).await.unwrap();
        let first = b.follow(&mut sub, budget).await.unwrap();
        assert!(!first.complete && sub.catalog().is_none());
        follow(&b, &mut sub, budget).await;
        assert_eq!(sub.catalog().unwrap().links.len(), 8);
        assert!(
            !sub.catalog()
                .unwrap()
                .objects
                .contains_key(&visible[0].object.id)
        );
    });
}

#[test]
fn added_links_commit_and_replay_as_one_verified_page() {
    use fsync_client::references::NewRow;
    use fsync_proto::{
        Encode, from_slice,
        references::{FeedKind, Frame, MAX_IMPORT_ROWS, Page},
    };
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "reader").await;
        env.advance(Duration::from_secs(31 * 86400));
        let family = space(&owner, "Family", &[&guest]).await;
        let mut lib = create(&owner).await;
        let policy = lib
            .declare(Sharing::CurrentAndFutureMembers, vec![])
            .await
            .unwrap();
        let collection = lib.collection(family, b"Family").await.unwrap();
        let original = lib.create(b"Starting photo").await.unwrap();
        let first = lib
            .link(policy, &collection, &original, b"Old", vec![])
            .await
            .unwrap();
        lib.checkpoint().await.unwrap();
        let b = guest.sync.reference_library(lib.scope()).unwrap();
        let new = || Subscription::new(b.scope(), None, [family]);
        let mut view = new();
        let mut initial = vec![];
        let big = 1_048_576;
        let base = view
            .poll_with(&b, big, |part| {
                initial = part.page.to_vec();
                Ok::<_, fsync_client::Error>(())
            })
            .await
            .unwrap();
        assert!(base.verified);
        let mut rows = Vec::new();
        for i in 0..MAX_IMPORT_ROWS {
            rows.push(NewRow::Link {
                policy,
                collection: collection.clone(),
                object: lib.create(&i.to_be_bytes()).await.unwrap(),
                attributes: b"New".to_vec(),
                public: vec![],
            });
        }
        let mut rest = &rows[..];
        while rest.len() > 1 {
            let group = lib.prepare_import(rest).await.unwrap().unwrap();
            let result = lib.publish_import(&group).await.unwrap().unwrap();
            result.delivery.unwrap();
            rest = &rest[result.receipts.len()..];
        }
        if let [NewRow::Link { object, .. }] = rest {
            lib.link(policy, &collection, object, b"New", vec![])
                .await
                .unwrap();
        }
        lib.checkpoint().await.unwrap();
        let mut batch = vec![];
        let part = view
            .poll_guarded(
                &b,
                big,
                || panic!("a proven addition must not suspend an existing view"),
                |part| {
                    assert!(part.added_links && !part.replace);
                    assert_eq!(part.changed_rows(policy).unwrap().count(), 2 * rows.len());
                    batch = part.page.to_vec();
                    Ok::<_, fsync_client::Error>(())
                },
            )
            .await
            .unwrap();
        assert!(part.complete && part.verified);
        assert_eq!((part.items, part.paths), (rows.len(), rows.len()));
        assert_eq!(view.catalog().unwrap().links.len(), rows.len() + 1);
        assert!(b.follow(&mut view, big).await.unwrap().idle);

        // Offline replay enforces the same chain as a live response. A
        // missing link must fail even without a signed checkpoint.
        guest.net.set_offline(true);
        let mut replay = new();
        replay.replay(&b, 0, &initial).await.unwrap();
        assert_eq!(replay.replay(&b, 1, &batch).await.unwrap(), part);
        let page = from_slice::<Page>(&batch).unwrap();
        assert_eq!(page.kind, FeedKind::AddedLinks);
        for variant in 0..4 {
            let mut damaged = page.clone();
            damaged.checkpoint = None;
            damaged.frames.retain(|f| !matches!(f, Frame::Audience(_)));
            match variant {
                0 => {
                    damaged.frames.pop();
                }
                1 => damaged.done = false,
                2 => damaged.policy.digest = Hash32([7; 32]),
                _ => damaged.kind = FeedKind::Delta,
            }
            let mut replay = new();
            replay.replay(&b, 0, &initial).await.unwrap();
            assert!(replay.replay(&b, 1, &damaged.to_cbor()).await.is_err());
            assert!(replay.catalog().is_none());
        }
        guest.net.set_offline(false);
        // If the entire batch cannot fit, do not send an unverifiable prefix.
        let mut small = new();
        small.replay(&b, 0, &initial).await.unwrap();
        let page = small
            .poll_with(&b, 32_768, |part| {
                assert!(part.replace && !part.added_links);
                Ok::<_, fsync_client::Error>(())
            })
            .await
            .unwrap();
        assert!(!page.complete && small.catalog().is_none());
        // One removal among additions must replace the prior view.
        lib.unlink(&first).await.unwrap();
        let extra = lib.create(b"Another").await.unwrap();
        lib.link(policy, &collection, &extra, b"Last", vec![])
            .await
            .unwrap();
        view.poll_with(&b, big, |part| {
            assert!(part.replace && !part.added_links);
            Ok::<_, fsync_client::Error>(())
        })
        .await
        .unwrap();
        assert!(!view.catalog().unwrap().links.contains_key(&first.id));
    });
}

#[test]
fn added_links_renew_an_aging_cursor_even_if_every_poll_brings_a_photo() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "reader").await;
        env.advance(Duration::from_secs(31 * 86400));
        let family = space(&owner, "Family", &[&guest]).await;
        let mut lib = create(&owner).await;
        let policy = lib
            .declare(Sharing::CurrentAndFutureMembers, vec![])
            .await
            .unwrap();
        let album = lib.collection(family, b"Family").await.unwrap();
        let first = lib.create(b"First").await.unwrap();
        lib.link(policy, &album, &first, b"Caption", vec![])
            .await
            .unwrap();
        lib.checkpoint().await.unwrap();
        let reader = guest.sync.reference_library(lib.scope()).unwrap();
        let mut views = [None, Some(album.id)]
            .map(|filter| Subscription::new(reader.scope(), filter, [family]));
        let big = 1_048_576;
        for view in &mut views {
            let snapshot = view
                .poll_with(&reader, big, |_| Ok::<_, fsync_client::Error>(()))
                .await
                .unwrap();
            assert!(snapshot.complete);
            assert_eq!((snapshot.items, snapshot.paths), (1, 1));
        }
        // Each reader opens the app twice a day. Neither polls an idle
        // library. Polls 2 and 4 must renew even when proofs are absent.
        for n in 1..=5u8 {
            env.advance(Duration::from_secs(11 * 3600));
            let photo = lib.create(&[n]).await.unwrap();
            lib.link(policy, &album, &photo, b"Caption", vec![])
                .await
                .unwrap();
            if n != 2 {
                lib.checkpoint().await.unwrap();
            }
            for (index, view) in views.iter_mut().enumerate() {
                let step = view
                    .poll_guarded(
                        &reader,
                        big,
                        || panic!("view {index}, poll {n} suspended a current view"),
                        |p| {
                            assert!(p.added_links && !p.replace);
                            Ok::<_, fsync_client::Error>(())
                        },
                    )
                    .await
                    .unwrap();
                assert!(step.complete);
                assert_eq!((step.items, step.paths), (1, 1));
                assert_eq!(view.catalog().unwrap().links.len(), usize::from(n) + 1);
            }
        }
    });
}

#[test]
fn added_links_keep_the_view_while_a_new_photo_waits_for_delivery() {
    use fsync_e2e::{Action, Matcher};
    use fsync_proto::{from_slice, references::FollowWithReferences};
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "reader").await;
        let old = device(&env, "older").await;
        env.advance(Duration::from_secs(31 * 86400));
        let family = space(&owner, "Family", &[&guest, &old]).await;
        old.net
            .on_http(Matcher::any("/.well-known/fsync.json"), |_, resp| {
                let mut doc: fsync_proto::api::InstanceDocument =
                    serde_json::from_slice(&resp.body).unwrap();
                // V2 readers check for exactly 2, even on an upgraded server.
                assert_eq!(
                    doc.limits.shared_ref_additions,
                    Some(FollowWithReferences::ADDITIONS)
                );
                assert_eq!(
                    doc.limits.shared_ref_preparing.take(),
                    Some(FollowWithReferences::PREPARING)
                );
                resp.body = serde_json::to_vec(&doc).unwrap();
                Action::Done
            });
        let old = old.restart(&env).await;
        let mut lib = create(&owner).await;
        let policy = lib
            .declare(Sharing::CurrentAndFutureMembers, vec![])
            .await
            .unwrap();
        let album = lib.collection(family, b"Family").await.unwrap();
        let one = lib.create(b"One").await.unwrap();
        lib.link(policy, &album, &one, b"First", vec![])
            .await
            .unwrap();
        lib.checkpoint().await.unwrap();
        let reader = guest.sync.reference_library(lib.scope()).unwrap();
        let mut view = reader.subscribe(None, [family]).await.unwrap();
        let big = 1_048_576;
        assert!(reader.follow(&mut view, big).await.unwrap().verified);
        let legacy = old.sync.reference_library(lib.scope()).unwrap();
        let mut prior = legacy.subscribe(None, [family]).await.unwrap();
        assert!(legacy.follow(&mut prior, big).await.unwrap().verified);
        let mut custom = Subscription::new(reader.scope(), None, [family]);
        custom
            .poll_with(&reader, big, |_| Ok::<_, fsync_client::Error>(()))
            .await
            .unwrap();
        let two = lib.create(b"Two").await.unwrap();
        let draft = lib
            .prepare_link(policy, &album, &two, b"Second", vec![])
            .await
            .unwrap();
        lib.authorize(&draft).await.unwrap();
        let page = reader.follow(&mut view, big).await.unwrap();
        assert_eq!(view.stored_pages(), 2);
        assert!(page.complete && !page.verified);
        assert_eq!((page.items, page.paths), (1, 1));
        custom
            .poll_with(&reader, big, |part| {
                assert!(part.added_links);
                let catalog = part.catalog.unwrap();
                assert_eq!(
                    catalog.rows(policy).all(|row| row.available()),
                    !encrypted(&lib)
                );
                Ok::<_, fsync_client::Error>(())
            })
            .await
            .unwrap();
        drop(view);
        let mut view = reader.subscribe(None, [family]).await.unwrap();
        let catalog = view.catalog().unwrap();
        assert_eq!(catalog.links.len(), 2);
        assert!(catalog.objects[&one.id].content.is_some());
        assert_eq!(catalog.objects[&two.id].content.is_none(), encrypted(&lib));
        // V2 still requires a snapshot if delivery is incomplete.
        let calls = crate::util::capture(&old.net, Matcher::any("/v1/references/follow"));
        let page = legacy.follow(&mut prior, big).await.unwrap();
        assert_eq!(
            from_slice::<FollowWithReferences>(&calls.borrow()[0].body)
                .unwrap()
                .version,
            FollowWithReferences::ADDITIONS
        );
        assert_eq!(page.items, if encrypted(&lib) { 2 } else { 1 });
        lib.submit(draft).await.unwrap();
        lib.checkpoint().await.unwrap();
        let delivery = reader.follow(&mut view, big).await.unwrap();
        assert!(delivery.complete && delivery.verified);
        assert!(delivery.items <= 1);
        if encrypted(&lib) {
            // The object becomes readable, but its link did not change.
            // Rebuild both rows, even in a custom store without SQLite.
            let applied = custom
                .poll_with(&reader, big, |part| {
                    assert!(!part.replace);
                    assert!(part.changed_rows(policy).is_none());
                    let catalog = part.catalog.unwrap();
                    assert_eq!(catalog.rows(policy).count(), 5);
                    assert!(catalog.rows(policy).all(|row| row.available()));
                    Ok::<_, fsync_client::Error>(())
                })
                .await
                .unwrap();
            assert!(applied.complete && !applied.idle);
        }
        let catalog = view.catalog().unwrap();
        assert!(catalog.objects[&two.id].content.is_some());
        assert_eq!(catalog.links.len(), 2);
        if encrypted(&lib) {
            // The pending photo's delivery and a different addition
            // arrive in the same poll interval. Neither may be lost.
            let three = lib.create(b"Three").await.unwrap();
            let draft = lib
                .prepare_link(policy, &album, &three, b"Third", vec![])
                .await
                .unwrap();
            lib.authorize(&draft).await.unwrap();
            assert_eq!(reader.follow(&mut view, big).await.unwrap().items, 1);
            assert!(view.catalog().unwrap().objects[&three.id].content.is_none());
            lib.submit(draft).await.unwrap();
            let four = lib.create(b"Four").await.unwrap();
            lib.link(policy, &album, &four, b"Fourth", vec![])
                .await
                .unwrap();
            assert_eq!(follow(&reader, &mut view, big).await, (4, 4, 1));
            let catalog = view.catalog().unwrap();
            assert!(catalog.objects[&three.id].content.is_some());
            assert!(catalog.objects[&four.id].content.is_some());
        }
    });
}

#[test]
fn added_links_replace_the_view_when_a_batch_cannot_account_for_every_change() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "reader").await;
        env.advance(Duration::from_secs(31 * 86400));
        let family = space(&owner, "Family", &[&guest]).await;
        let travel = space(&owner, "Trips", &[&guest]).await;
        let hidden = space(&owner, "Private", &[]).await;
        let mut lib = create(&owner).await;
        let policy = lib
            .declare(Sharing::CurrentAndFutureMembers, vec![])
            .await
            .unwrap();
        let home = lib.collection(family, b"Home").await.unwrap();
        let trips = lib.collection(travel, b"Trips").await.unwrap();
        let other = lib.collection(hidden, b"Personal").await.unwrap();
        let secret = lib.create(b"Personal photo").await.unwrap();
        let one = lib.create(b"One").await.unwrap();
        lib.link(policy, &home, &one, b"First", vec![])
            .await
            .unwrap();
        lib.checkpoint().await.unwrap();
        let reader = guest.sync.reference_library(lib.scope()).unwrap();
        let mut view = Subscription::new(reader.scope(), None, [family, travel]);
        let big = 1_048_576;
        view.poll_with(&reader, big, |_| Ok::<_, fsync_client::Error>(()))
            .await
            .unwrap();
        for round in 0..4u8 {
            let next = lib.create(&[round]).await.unwrap();
            match round {
                0 => {
                    lib.update(&secret, b"Private edit").await.unwrap();
                }
                1 => {
                    lib.link(policy, &other, &secret, b"Hidden", vec![])
                        .await
                        .unwrap();
                }
                2 => {
                    lib.link(policy, &trips, &next, b"Trip", vec![])
                        .await
                        .unwrap();
                }
                _ => {
                    owner
                        .sync
                        .space_by_id(travel)
                        .await
                        .unwrap()
                        .remove_member(guest.account())
                        .await
                        .unwrap();
                    owner.flush().await;
                    lib.refresh().await.unwrap();
                }
            }
            lib.link(policy, &home, &next, b"New", vec![])
                .await
                .unwrap();
            let mut suspended = false;
            let page = view
                .poll_guarded(
                    &reader,
                    big,
                    || {
                        suspended = true;
                        Ok(())
                    },
                    |p| {
                        assert!(p.replace && !p.added_links, "round {round}");
                        Ok::<_, fsync_client::Error>(())
                    },
                )
                .await
                .unwrap();
            assert!(suspended && page.complete);
            let catalog = view.catalog().unwrap();
            let visible = usize::from(round) + 2;
            assert_eq!(catalog.objects.len(), visible);
            assert!(!catalog.objects.contains_key(&secret.id));
            assert_eq!(catalog.links.len(), visible + usize::from(round == 2));
            assert_eq!(catalog.collections.contains_key(&trips.id), round != 3);
        }
    });
}

#[test]
fn added_links_require_negotiation_and_respect_the_collection_filter() {
    use fsync_client::HttpResponse;
    use fsync_e2e::{Action, Matcher, Pre};
    use fsync_proto::{
        from_slice,
        references::{FollowWithReferences, VERSION},
    };
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "reader").await;
        env.advance(Duration::from_secs(31 * 86400));
        let family = space(&owner, "Family", &[&guest]).await;
        let mut lib = create(&owner).await;
        let policy = lib
            .declare(Sharing::CurrentAndFutureMembers, vec![])
            .await
            .unwrap();
        let album = lib.collection(family, b"Family").await.unwrap();
        let other = lib.collection(family, b"Trip").await.unwrap();
        let photo = lib.create(b"Starting photo").await.unwrap();
        lib.link(policy, &album, &photo, b"Start", vec![])
            .await
            .unwrap();
        let reader = guest.sync.reference_library(lib.scope()).unwrap();
        let mut view = reader.subscribe(Some(album.id), [family]).await.unwrap();
        let big = 1_048_576;
        let route = Matcher::any("/v1/references/follow");
        let calls = crate::util::capture(&guest.net, route.clone());
        let versions = || {
            calls
                .take()
                .iter()
                .map(|q| from_slice::<FollowWithReferences>(&q.body).unwrap().version)
                .collect::<Vec<_>>()
        };
        assert_eq!(follow(&reader, &mut view, big).await, (1, 1, 1));
        assert_eq!(versions(), [VERSION]);
        let new = lib.create(b"Next photo").await.unwrap();
        lib.link(policy, &album, &new, b"New", vec![])
            .await
            .unwrap();
        // Discovery reached an upgraded replica but the next request
        // went to a server that only understands version 1.
        guest.net.on_request(route.clone(), |_| {
            let error = fsync_server::error::ApiError::invalid("unsupported reference page format");
            Some(Pre::Respond(HttpResponse {
                status: 400,
                headers: vec![("content-type".into(), "application/problem+json".into())],
                body: serde_json::to_vec(error.problem()).unwrap(),
            }))
        });
        assert_eq!(follow(&reader, &mut view, big).await, (2, 2, 1));
        assert_eq!(versions(), [FollowWithReferences::PREPARING, VERSION]);
        lib.link(policy, &other, &new, b"Other", vec![])
            .await
            .unwrap();
        assert_eq!(follow(&reader, &mut view, big).await, (2, 2, 1));
        assert_eq!(view.catalog().unwrap().links.len(), 2);
        let last = lib.create(b"Last").await.unwrap();
        lib.link(policy, &album, &last, b"New", vec![])
            .await
            .unwrap();
        assert_eq!(follow(&reader, &mut view, big).await, (1, 1, 1));
        drop(view);
        drop(reader);

        // Rolling back discovery leaves previously accepted pages readable.
        // V1 still replaces the view for the next addition.
        guest
            .net
            .on_http(Matcher::any("/.well-known/fsync.json"), |_, resp| {
                let mut doc: fsync_proto::api::InstanceDocument =
                    serde_json::from_slice(&resp.body).unwrap();
                assert_eq!(
                    doc.limits.shared_ref_additions.take(),
                    Some(FollowWithReferences::ADDITIONS)
                );
                assert_eq!(
                    doc.limits.shared_ref_preparing.take(),
                    Some(FollowWithReferences::PREPARING)
                );
                resp.body = serde_json::to_vec(&doc).unwrap();
                Action::Done
            });
        let guest = guest.restart(&env).await;
        let reader = guest.sync.reference_library(lib.scope()).unwrap();
        let mut view = reader.subscribe(Some(album.id), [family]).await.unwrap();
        assert_eq!(view.catalog().unwrap().links.len(), 3);
        let next = lib.create(b"After rollback").await.unwrap();
        lib.link(policy, &album, &next, b"Next", vec![])
            .await
            .unwrap();
        let calls = crate::util::capture(&guest.net, route);
        assert_eq!(follow(&reader, &mut view, big).await, (4, 4, 1));
        assert_eq!(
            from_slice::<FollowWithReferences>(&calls.borrow()[0].body)
                .unwrap()
                .version,
            VERSION
        );
    });
}

#[test]
fn cancelling_a_journal_read_keeps_the_verified_graph() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let mut lib = create(&owner).await;
        let relation = lib.declare(Sharing::IndexOnly, vec![]).await.unwrap();
        let photo = lib.create(b"Before").await.unwrap();
        let cut = lib.position();
        let revision = lib.revision(&photo).unwrap();
        owner.net.set_offline(true);
        {
            let mut pending = std::pin::pin!(lib.refresh());
            assert!(futures::poll!(&mut pending).is_pending());
        }
        assert_eq!(lib.position(), cut);
        assert!(lib.policy(relation).is_some());
        assert_eq!(lib.revision(&photo).unwrap(), revision);
        let edit = lib.prepare_update(&photo, b"After").unwrap();
        owner.net.set_offline(false);
        lib.submit(edit).await.unwrap();
        assert_ne!(lib.revision(&photo).unwrap(), revision);
    })
}

#[test]
fn grouped_generation_delivery_is_idempotent_and_captions_are_scoped() {
    use fsync_e2e::{Action, Matcher};
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "guest").await;
        let relative = device(&env, "relative").await;
        env.advance(Duration::from_secs(31 * 86400));
        let family = space(&owner, "Family", &[&guest, &relative]).await;
        let trip = space(&owner, "Vacation", &[&guest]).await;
        let mut lib = create(&owner).await;
        let policy = lib
            .declare(Sharing::CurrentAndFutureMembers, vec![])
            .await
            .unwrap();
        let photo = lib.create(b"Start").await.unwrap();
        let f = lib.collection(family, b"Family").await.unwrap();
        let v = lib.collection(trip, b"Vacation").await.unwrap();
        let fa = lib.link(policy, &f, &photo, b"F", vec![]).await.unwrap();
        let va = lib.link(policy, &v, &photo, b"V", vec![]).await.unwrap();
        let reader = guest.sync.reference_library(lib.scope()).unwrap();
        let other = relative.sync.reference_library(lib.scope()).unwrap();
        let mut both = reader.subscribe(None, [family, trip]).await.unwrap();
        let mut single = other.subscribe(None, [family]).await.unwrap();
        follow(&reader, &mut both, 65536).await;
        follow(&other, &mut single, 65536).await;
        let pending = lib.prepare_update(&photo, b"Shared").unwrap();
        owner.net.take_traffic();
        let lost = owner
            .net
            .on_http(Matcher::any("/v1/references/deliver-batch"), |_, _| {
                Action::Drop
            });
        let cut = lib.position();
        let fsync_client::references::Publication::Committed { receipt, delivery } =
            lib.publish_retained(&pending).await.unwrap()
        else {
            panic!()
        };
        owner.net.remove(lost);
        let keys = encrypted(&lib);
        assert_eq!(pending.deliveries(), keys);
        assert_eq!(owner.net.take_traffic().deliveries, u64::from(keys));
        assert_eq!(delivery.is_err(), keys);
        assert_eq!(receipt.cut, cut + 1);
        assert_eq!(follow(&reader, &mut both, 65536).await, (1, 1, 1));
        assert_eq!(lib.submit(pending).await.unwrap(), receipt);
        assert!(reader.follow(&mut both, 65536).await.unwrap().idle);
        assert_eq!(follow(&other, &mut single, 65536).await, (1, 1, 1));
        check(both.catalog().unwrap(), b"Shared", &[b"F", b"V"]);
        lib.annotate(&va, b"V1", vec![]).await.unwrap();
        lib.annotate(&va, b"V2", vec![]).await.unwrap();
        assert_eq!(follow(&reader, &mut both, 65536).await, (1, 1, 1));
        assert_eq!(follow(&other, &mut single, 65536).await, (0, 0, 1));
        check(single.catalog().unwrap(), b"Shared", &[b"F"]);
        check(both.catalog().unwrap(), b"Shared", &[b"F", b"V2"]);
        lib.annotate(&fa, b"Family", vec![]).await.unwrap();
        lib.annotate(&va, b"Trip", vec![]).await.unwrap();
        lib.update(&photo, b"Sunset").await.unwrap();
        lib.checkpoint().await.unwrap();
        assert_eq!(follow(&reader, &mut both, 65536).await, (1, 2, 1));
        check(both.catalog().unwrap(), b"Sunset", &[b"Family", b"Trip"]);
        assert!(both.progress().verified);
        follow(&other, &mut single, 65536).await;
        check(single.catalog().unwrap(), b"Sunset", &[b"Family"]);
        assert!(single.progress().verified);
    })
}

#[test]
fn a_connected_reader_renews_its_cursor_only_up_to_its_own_expiry() {
    use fsync_client::machine::MachineGrant;
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let s = owner.sync.space("Automation").await.unwrap();
        put(&s, "/probe", b"ok").await;
        owner.flush().await;
        let (machine, account) = crate::machines::service(&env, &owner).await;
        let hour = 3_600_000;
        let g = MachineGrant {
            with_history: true,
            ..MachineGrant::reader(env.clock(0).now_ms() + 30 * hour)
        };
        s.delegate_machine(account, g).await.unwrap();
        machine.flush().await.unwrap();
        let mut lib = create(&owner).await;
        let photo = lib.create(b"One").await.unwrap();
        lib.grant(&photo, s.id()).await.unwrap();
        let m = machine.reference_library(lib.scope()).unwrap();
        let mut sub = m.subscribe(None, [s.id()]).await.unwrap();
        assert_eq!(follow(&m, &mut sub, 65536).await, (1, 1, 1));
        // The first renewal reaches the end of the membership. The second
        // finds nothing to extend. Neither replaces the local journal.
        for pages in [2, 2] {
            env.advance(Duration::from_secs(13 * 3600));
            assert_eq!(follow(&m, &mut sub, 65536).await, (0, 0, 1));
            assert_eq!(sub.stored_pages(), pages);
            assert_eq!(sub.catalog().unwrap().objects.len(), 1);
            assert!(m.follow(&mut sub, 65536).await.unwrap().idle);
        }
        env.advance(Duration::from_secs(5 * 3600));
        follow(&m, &mut sub, 65536).await;
        assert!(sub.catalog().unwrap().objects.is_empty());
    });
}

#[test]
fn a_filtered_subscription_is_not_limited_by_another_albums_expiry() {
    use fsync_client::machine::MachineGrant;
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let (machine, account) = crate::machines::service(&env, &owner).await;
        let mut lib = create(&owner).await;
        let mut album_for = async |name: &str, hours: u64| {
            let s = owner.sync.space(name).await.unwrap();
            put(&s, "/probe", b"ok").await;
            owner.flush().await;
            s.delegate_machine(
                account,
                MachineGrant {
                    with_history: true,
                    ..MachineGrant::reader(env.clock(0).now_ms() + hours * 3_600_000)
                },
            )
            .await
            .unwrap();
            let album = lib.collection(s.id(), name.as_bytes()).await.unwrap();
            (s.id(), album)
        };
        let (space, album) = album_for("Selected", 48).await;
        let (other, _) = album_for("Unrelated", 14).await;
        machine.flush().await.unwrap();
        let policy = lib
            .declare(Sharing::CurrentAndFutureMembers, vec![])
            .await
            .unwrap();
        let first = lib.create(b"First").await.unwrap();
        lib.link(policy, &album, &first, b"First", vec![])
            .await
            .unwrap();
        let m = machine.reference_library(lib.scope()).unwrap();
        let mut sub = m.subscribe(Some(album.id), [space]).await.unwrap();
        let mut all = m.subscribe(None, [space, other]).await.unwrap();
        let budget = 1_048_576;
        for view in [&mut sub, &mut all] {
            assert_eq!(follow(&m, view, budget).await, (1, 1, 1));
        }
        assert_eq!(sub.catalog().unwrap().collections.len(), 1);
        assert_eq!(all.catalog().unwrap().collections.len(), 2);
        // Both cursors need renewal. Only the full view includes the
        // group whose membership ends an hour after this addition.
        env.advance(Duration::from_secs(13 * 3600));
        let next = lib.create(b"Next").await.unwrap();
        lib.link(policy, &album, &next, b"Next", vec![])
            .await
            .unwrap();
        for view in [&mut sub, &mut all] {
            assert_eq!(follow(&m, view, budget).await, (1, 1, 1));
            assert_eq!(view.stored_pages(), 2);
            assert_eq!(view.catalog().unwrap().links.len(), 2);
        }
        env.advance(Duration::from_secs(2 * 3600));
        assert!(m.follow(&mut sub, budget).await.unwrap().idle);
        assert_eq!(sub.catalog().unwrap().collections.len(), 1);
        assert_eq!(follow(&m, &mut all, budget).await, (2, 2, 1));
        let catalog = all.catalog().unwrap();
        assert_eq!(catalog.collections.len(), 1);
        assert!(catalog.collections.contains_key(&album.id));
    });
}

/// Journal maintenance and cursor renewal can be due on the same poll.
#[test]
fn renewal_precedes_compaction_of_a_readers_journal() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let guest = device(&env, "guest").await;
        env.advance(Duration::from_secs(31 * 86_400));
        let audience = space(&owner, "Family", &[&guest]).await;
        let mut lib = create(&owner).await;
        let photo = lib.create(b"First").await.unwrap();
        lib.grant(&photo, audience).await.unwrap();
        let reader = guest.sync.reference_library(lib.scope()).unwrap();
        let mut sub = reader.subscribe(None, [audience]).await.unwrap();
        let budget = 65536;
        assert_eq!(follow(&reader, &mut sub, budget).await, (1, 1, 1));
        env.advance(Duration::from_secs(11 * 3600));
        assert!(reader.follow(&mut sub, budget).await.unwrap().idle);
        for n in 0..64 {
            lib.update(&photo, format!("Change {n}").as_bytes())
                .await
                .unwrap();
            assert!(reader.follow(&mut sub, budget).await.unwrap().complete);
        }
        assert_eq!(sub.stored_pages(), 65);
        // At hour 22 the old bound is still valid. Renew before replacing
        // the journal. Only the following poll should compact it.
        env.advance(Duration::from_secs(11 * 3600));
        assert!(reader.follow(&mut sub, budget).await.unwrap().complete);
        assert_eq!(sub.stored_pages(), 66);
        env.advance(Duration::from_secs(11 * 3600));
        assert!(reader.follow(&mut sub, budget).await.unwrap().complete);
        assert_eq!(sub.stored_pages(), 1);
        assert_eq!(sub.catalog().unwrap().objects.len(), 1);
        assert!(reader.follow(&mut sub, budget).await.unwrap().idle);
    });
}

#[test]
fn a_large_library_finishes_renewal_before_reporting_idle() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = env
            .account(
                &env.person("creator@example.org"),
                "creator",
                DeviceOpts {
                    run: false,
                    ..Default::default()
                },
            )
            .await;
        let s = owner.sync.space("Shared").await.unwrap();
        put(&s, "/probe", b"ok").await;
        owner.flush().await;
        let (guest, account) = crate::machines::service(&env, &owner).await;
        s.delegate_machine(
            account,
            fsync_client::machine::MachineGrant {
                with_history: true,
                ..fsync_client::machine::MachineGrant::reader(
                    env.clock(0).now_ms() + (12 + 48) * 3_600_000,
                )
            },
        )
        .await
        .unwrap();
        guest.flush().await.unwrap();
        let visible = s.id();
        let mut lib = create(&owner).await;
        let album = lib.collection(visible, b"Shared").await.unwrap();
        let policy = lib
            .declare(Sharing::CurrentAndFutureMembers, vec![])
            .await
            .unwrap();
        let photo = lib.create(b"Photo").await.unwrap();
        lib.grant(&photo, visible).await.unwrap();
        // The source also counts as an audience. Go one beyond a full page.
        for n in 1..128 {
            let s = owner
                .sync
                .create_space(&format!("Private {n}"))
                .await
                .unwrap();
            lib.collection(s.id(), b"Private").await.unwrap();
        }
        let reader = guest.reference_library(lib.scope()).unwrap();
        let mut sub = reader.subscribe(None, [visible]).await.unwrap();
        let budget = 1_048_576;
        follow(&reader, &mut sub, budget).await;
        assert_eq!(sub.catalog().unwrap().objects.len(), 1);
        // A link to this audience fits in one page despite the private
        // albums. This poll happens before renewal is due.
        let early = lib.create(b"Early").await.unwrap();
        let pages = sub.stored_pages();
        lib.link(policy, &album, &early, b"Early", vec![])
            .await
            .unwrap();
        assert_eq!(follow(&reader, &mut sub, budget).await, (1, 1, 1));
        assert_eq!(sub.stored_pages(), pages + 1);
        // The new link fits, but renewing all audiences takes two scans.
        // A single addition page cannot replace the missing access checks.
        env.advance(Duration::from_secs(12 * 3600));
        let next = lib.create(b"Next").await.unwrap();
        lib.link(policy, &album, &next, b"Next", vec![])
            .await
            .unwrap();
        let first = reader.follow(&mut sub, budget).await.unwrap();
        assert!(!first.complete && sub.retained().is_none());
        assert_eq!(sub.stored_pages(), 1);
        follow(&reader, &mut sub, budget).await;
        assert_eq!(sub.catalog().unwrap().objects.len(), 3);
        // Use the replacement as hour zero. The grant has 48 hours left.
        env.advance(Duration::from_secs(12 * 3600));
        let first = reader.follow(&mut sub, budget).await.unwrap();
        assert!(
            !first.complete && !first.idle,
            "an authorization page is still due"
        );
        assert!(sub.retained().is_some());
        // Sleep between authorization pages, then reopen the durable journal.
        drop(sub);
        env.advance(Duration::from_secs(3 * 3600));
        let mut sub = reader.subscribe(None, [visible]).await.unwrap();
        assert!(sub.retained().is_some());
        lib.update(&photo, b"Later").await.unwrap();
        follow(&reader, &mut sub, budget).await;
        // Hours 26 and 37. The first pass expires at 36, not 39.
        env.advance(Duration::from_secs(11 * 3600));
        assert!(!reader.follow(&mut sub, budget).await.unwrap().complete);
        follow(&reader, &mut sub, budget).await;
        env.advance(Duration::from_secs(11 * 3600));
        assert!(reader.follow(&mut sub, budget).await.unwrap().idle);
        assert_eq!(sub.catalog().unwrap().objects.len(), 3);
        // Start another pass at hour 38, then let the grant expire at
        // hour 48 while a continuation page is still due.
        env.advance(Duration::from_secs(3600));
        assert!(!reader.follow(&mut sub, budget).await.unwrap().complete);
        assert!(sub.retained().is_some());
        env.advance(Duration::from_secs(11 * 3600));
        reader.follow(&mut sub, budget).await.unwrap();
        assert!(sub.retained().is_none());
        follow(&reader, &mut sub, budget).await;
        assert!(sub.catalog().unwrap().objects.is_empty());
    });
}

#[test]
fn lost_maintenance_replies_leave_no_outbox_rows() {
    use fsync_e2e::{Action, Matcher};
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let family = space(&owner, "Family", &[]).await;
        let mut lib = create(&owner).await;
        lib.collection(family, b"Family").await.unwrap();
        let photo = lib.create(b"One").await.unwrap();
        let draft = lib.prepare_update(&photo, b"Two").unwrap();
        lib.stage(&draft).await.unwrap();
        let commit = || Matcher::any("/v1/references/commit");
        if encrypted(&lib) {
            let lost = owner.net.on_http(commit(), |_, _| Action::Drop);
            assert!(lib.certify(family).await.is_err());
            owner.net.remove(lost);
            assert_eq!(lib.pending().await.unwrap().len(), 2);
            lib.provision(family, 8).await.unwrap();
            assert_eq!(lib.pending().await.unwrap().len(), 1);
        }
        let lost = owner.net.on_http(commit(), |_, _| Action::Drop);
        assert!(lib.checkpoint().await.is_err());
        owner.net.remove(lost);
        assert_eq!(lib.pending().await.unwrap().len(), 2);
        lib.checkpoint().await.unwrap();
        // Only the user's own edit is left.
        let left = lib.pending().await.unwrap();
        assert_eq!(left.len(), 1);
        assert_eq!(left[0].id(), draft.id());
    });
}

/// Replaced media stays on the server until the object is purged. See the
/// storage cost in docs/impl/references.md before changing this.
#[test]
fn replaced_media_is_held_once_per_manifest_until_purge() {
    use fsync_client::PutSource;
    use fsync_server::{StoreError, run_read, store};
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let mut lib = create(&owner).await;
        let held = async || {
            let db = env.server.server().state().meta.clone();
            run_read(db, |tx| {
                let mut end = Vec::new();
                let range = store::KeyRange::prefix(&measurement::MEDIA, &mut end);
                let rows = tx.scan(store::Table::Reference, range, 64, store::Dir::Asc)?;
                Ok::<_, StoreError>(rows.len())
            })
            .await
            .unwrap()
        };
        let file = |tag: u8| PutSource::Bytes(vec![tag; 70_000]);
        let photo = lib
            .create_file(file(1), "image/jpeg", b"One")
            .await
            .unwrap();
        let blobs = env.server.blob_count().await;
        for tag in [2, 3] {
            lib.replace_file(&photo, file(tag), "image/jpeg", b"Next")
                .await
                .unwrap();
        }
        lib.update(&photo, b"New title").await.unwrap();
        assert_eq!(held().await, 3);
        env.advance(Duration::from_secs(8 * 86_400));
        env.server.run_maintenance_once().await;
        assert!(env.server.blob_count().await > blobs);
        lib.trash(&photo).await.unwrap();
        env.advance(Duration::from_secs(86_401));
        lib.purge(&photo).await.unwrap();
        env.server.run_maintenance_once().await;
        assert_eq!(held().await, 0);
    });
}

#[test]
fn a_busy_reference_read_retries_only_temporary_refusals() {
    use fsync_client::{HttpResponse, ProtoErrorCode, PutSource};
    use fsync_e2e::{Matcher, Pre};
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "owner").await;
        let mut lib = create(&owner).await;
        let data = b"An exact version";
        let photo = lib
            .create_file(PutSource::Bytes(data.to_vec()), "image/jpeg", b"One")
            .await
            .unwrap();
        let revision = lib.revision(&photo).unwrap();
        let ReadState::Available(item) = lib.read(&photo, revision, None).await.unwrap() else {
            panic!()
        };
        let fetch = Matcher::any("/v1/references/fetch");
        let temporary = |status| {
            owner.net.on_request(fetch.clone(), move |_| {
                Some(Pre::Respond(HttpResponse {
                    status,
                    headers: vec![("retry-after".into(), "0".into())],
                    body: vec![],
                }))
            })
        };
        let requests = crate::util::capture(&owner.net, fetch.clone());
        for status in [503, 429] {
            temporary(status);
            assert_eq!(lib.read_range(&item, 0..8).await.unwrap(), &data[..8]);
            let mut sent = requests.borrow_mut();
            assert!(sent.len() >= 2);
            assert_eq!(sent[0].body, sent[1].body);
            sent.clear();
        }
        temporary(429);
        temporary(403);
        assert_eq!(
            lib.read_range(&item, 0..8).await.unwrap_err().code(),
            Some(&ProtoErrorCode::NotMember)
        );
        assert_eq!(requests.borrow().len(), 2);
        requests.borrow_mut().clear();
        // The two refusals share one budget. Alternating between them
        // must not start a fresh retry loop.
        temporary(503);
        temporary(429);
        temporary(503);
        assert_eq!(
            lib.read_range(&item, 0..8).await.unwrap_err().code(),
            Some(&ProtoErrorCode::Unavailable)
        );
        assert_eq!(requests.borrow().len(), 3);
    });
}

#[test]
fn a_shared_read_survives_a_concurrent_storage_move() {
    use bytes::Bytes;
    use fsync_client::PutSource;
    use fsync_server::{
        AppState, BlobError, BlobKey, BlobStore, blob::BoxFut, run_write, store::tables,
        testing::TestServer,
    };
    use std::sync::{Arc, OnceLock, atomic::*};

    /// Moves each chunk to a new location while it is being read.
    struct Moving {
        store: Arc<dyn BlobStore>,
        state: Arc<OnceLock<AppState>>,
        moves: Arc<AtomicU64>,
    }
    impl BlobStore for Moving {
        fn shared(&self) -> bool {
            true
        }
        fn put(&self, key: BlobKey, data: Bytes) -> BoxFut<'_, Result<(), BlobError>> {
            self.store.put(key, data)
        }
        fn len(&self, key: BlobKey) -> BoxFut<'_, Result<Option<u64>, BlobError>> {
            self.store.len(key)
        }
        fn delete(&self, key: BlobKey) -> BoxFut<'_, Result<(), BlobError>> {
            self.store.delete(key)
        }
        fn get_range(
            &self,
            key: BlobKey,
            offset: u64,
            len: u64,
        ) -> BoxFut<'_, Result<Bytes, BlobError>> {
            Box::pin(async move {
                let data = self.store.get_range(key, offset, len).await?;
                let Some(state) = self.state.get() else {
                    return Ok(data);
                };
                let size = self.store.len(key).await?.unwrap();
                let whole = self.store.get_range(key, 0, size).await?;
                let n = self.moves.fetch_add(1, Ordering::SeqCst);
                let mut next = [0xee; 32];
                next[..8].copy_from_slice(&n.to_be_bytes());
                self.store.put(BlobKey(next), whole).await?;
                run_write(state.meta.clone(), move |tx| {
                    let rows = tables::blob::T.scan(
                        tx,
                        fsync_server::store::KeyRange::all(),
                        1024,
                        fsync_server::store::Dir::Asc,
                    )?;
                    for (at, mut row) in rows {
                        if row.object == Some(key.0) {
                            row.object = Some(next);
                            tables::blob::T.put(tx, &at, &row)?;
                        }
                    }
                    Ok::<_, fsync_server::StoreError>(())
                })
                .await
                .unwrap();
                Ok(data)
            })
        }
    }

    run_local(async {
        let state = Arc::new(OnceLock::new());
        let moves = Arc::new(AtomicU64::new(0));
        let mut opts = options();
        let config = opts.config.get_or_insert_with(Config::default);
        config.spaces.allow_plaintext = true;
        let server = TestServer::with_blob_layer(opts, |store| {
            Arc::new(Moving {
                store,
                state: state.clone(),
                moves: moves.clone(),
            })
        })
        .await
        .unwrap();
        let env = TestEnv {
            server: std::rc::Rc::new(server),
        };
        let owner = device(&env, "owner").await;
        let mut lib = create(&owner).await;
        let content = crate::util::data("Moving", 200_000);
        let photo = lib
            .create_file(PutSource::Bytes(content.clone()), "image/jpeg", b"One")
            .await
            .unwrap();
        let revision = lib.revision(&photo).unwrap();
        let ReadState::Available(item) = lib.read(&photo, revision, None).await.unwrap() else {
            panic!()
        };
        assert!(state.set(env.server.server().state().clone()).is_ok());
        assert_eq!(lib.read_range(&item, 0..200_000).await.unwrap(), content);
        assert!(moves.load(Ordering::SeqCst) > 1);
    });
}
