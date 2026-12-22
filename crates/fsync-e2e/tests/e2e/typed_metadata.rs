//! Typed metadata is app-local validation of ordinary encrypted metadata.
use std::time::Duration;

use fsync_client::{
    KeyChoice, MetaValue as V, PutOptions, PutSource,
    metadata::{Diagnostic, MetaSchema, MetaType as T},
};
use fsync_e2e::{DeviceOpts, Matcher, TestEnv, calls, run_local};
use fsync_proto::op::PayloadBody;

use crate::util::capture;

fn manual() -> DeviceOpts {
    DeviceOpts {
        run: false,
        ..DeviceOpts::http_only()
    }
}

fn schema() -> MetaSchema {
    MetaSchema::new("org.example.tracks", 1)
        .required("artist", T::Text)
        .optional("rating", T::Int)
        .optional("tags", T::Text.list())
        .optional("published", T::Bool)
        .optional("artwork", T::Bytes)
}

fn fields() -> PutOptions {
    PutOptions {
        meta: vec![
            ("artist".into(), V::Text("Private stage name".into())),
            ("rating".into(), V::Int(4)),
            ("tags".into(), V::List(vec![V::Text("unreleased".into())])),
            ("published".into(), V::Bool(false)),
            ("artwork".into(), V::Bytes(vec![1, 2, 3])),
        ],
        ..Default::default()
    }
}

#[test]
fn typed_writes_are_atomic_offline_and_preserve_foreign_raw_fields() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let device = env
            .account(&env.person("typed-meta@example.org"), "Laptop", manual())
            .await;
        let space = device.sync.space("tracks").await.unwrap();
        let sid = space.id();
        let foreign = device
            .sync
            .space("foreign")
            .await
            .unwrap()
            .define_metadata(schema())
            .unwrap();
        device.flush().await;
        let cursor = space.log().read(0, 1).await.unwrap().through;
        device.net.set_offline(true);
        let music = space.define_metadata(schema()).unwrap();
        assert!(music.validate(&fields().meta).is_ok());
        assert!(
            music
                .put("/invalid", PutSource::Bytes(vec![]), PutOptions::default())
                .await
                .is_err()
        );
        assert!(space.pending().await.unwrap().is_empty());
        let track = music
            .put("/track.flac", PutSource::Bytes(b"audio".to_vec()), fields())
            .await
            .unwrap();
        let nid = track.id();
        assert!(track.typed_meta(&foreign).is_err());
        let typed = track.typed_meta(&music).unwrap();
        let initial = typed.inspect().await.unwrap();
        assert!(initial.is_valid());
        assert_eq!(initial.fields.len(), 5);
        assert_eq!(initial.written, Some(music.revision()));
        assert_eq!(track.meta().all().await.unwrap().len(), 5);
        assert_eq!(space.pending().await.unwrap().len(), 1);
        assert!(typed.remove("artist").await.is_err());
        assert!(typed.set("unknown", V::Int(3)).await.is_err());
        assert!(typed.get("unknown").await.is_err());
        assert!(
            typed
                .set("artwork", V::Bytes(vec![0; 16384]))
                .await
                .is_err()
        );
        assert!(
            typed
                .patch([("rating", Some(V::Int(1))), ("rating", None)])
                .await
                .is_err()
        );
        assert!(
            typed
                .patch([
                    ("rating", Some(V::Int(2))),
                    (
                        "tags",
                        Some(V::List(vec![V::Text("valid".into()), V::Int(1)]))
                    ),
                ])
                .await
                .is_err()
        );
        assert_eq!(typed.inspect().await.unwrap(), initial);
        assert_eq!(space.pending().await.unwrap().len(), 1);
        typed
            .patch([("rating", Some(V::Int(5))), ("tags", None)])
            .await
            .unwrap();
        assert_eq!(typed.get("tags").await.unwrap(), None);
        assert_eq!(space.pending().await.unwrap().len(), 2);
        drop((space, music, typed, track, foreign));

        let device = device.restart(&env).await;
        let space = device.sync.space_by_id(sid).await.unwrap();
        let track = space.node_by_id(nid).await.unwrap().unwrap();
        let music = space.define_metadata(schema()).unwrap();
        let typed = track.typed_meta(&music).unwrap();
        assert_eq!(typed.get("rating").await.unwrap(), Some(V::Int(5)));
        let requests = capture(&device.net, Matcher::call(calls::LOG_APPEND));
        device.net.set_offline(false);
        device.flush().await;
        assert_eq!(requests.borrow().len(), 2);
        for r in requests.borrow().iter() {
            for secret in [
                "org.example.tracks",
                "Private stage name",
                "unreleased",
                "fsync.schema.v1.",
            ] {
                assert!(
                    !r.body
                        .windows(secret.len())
                        .any(|part| part == secret.as_bytes())
                );
            }
        }
        let log = space.log().read(cursor, 3).await.unwrap();
        assert_eq!(log.entries.len(), 2);
        let patch = &log.entries[1];
        assert_eq!(patch.batch.ops.len(), 1);
        let (_, PayloadBody::Meta(bytes)) = space.log().open(patch, 0).unwrap() else {
            panic!("expected metadata")
        };
        let op = fsync_tree::payload::decode_meta(bytes.as_bytes()).unwrap();
        assert_eq!(op.node, nid);
        assert_eq!(op.set.len(), 3, "rating, tags removal and revision");
        assert_eq!(op.set["tags"], None);
        assert_eq!(track.versions().await.unwrap().len(), 1);
        let cp = space.checkpoint_now().await.unwrap();
        env.advance(Duration::from_secs(91 * 86_400));
        env.server.run_maintenance_once().await;
        env.server.run_maintenance_once().await;
        device.flush().await;

        let reader = env
            .second_device(&device, "New device", manual(), KeyChoice::Primary)
            .await;
        let remote = reader.sync.space_by_id(sid).await.unwrap();
        reader.flush().await;
        assert_eq!(remote.log().read(0, 1).await.unwrap().base, cp.seq);
        let raw = remote.node_by_id(nid).await.unwrap().unwrap();
        assert!(raw.typed_meta(&music).is_err());
        let there = raw
            .typed_meta(&remote.define_metadata(schema()).unwrap())
            .unwrap();
        assert_eq!(there.read().await.unwrap(), typed.read().await.unwrap());

        // An older application can still write whatever it understands.
        raw.meta().remove("artist").await.unwrap();
        raw.meta()
            .set("foreign", V::Text("kept".into()))
            .await
            .unwrap();
        raw.meta()
            .set("tags", V::List(vec![V::Text("ok".into()), V::Bool(false)]))
            .await
            .unwrap();
        reader.flush().await;
        device.flush().await;
        let report = typed.inspect().await.unwrap();
        assert!(
            matches!(report.diagnostics.as_slice(), [Diagnostic::Missing(field), Diagnostic::WrongType{path,expected:T::Text,..}] if field=="artist" && path=="tags[1]")
        );
        assert!(!report.fields.contains_key("foreign"));
        assert!(typed.read().await.is_err());
        assert!(
            typed.remove("tags").await.is_err(),
            "artist would still be missing"
        );
        typed
            .patch([
                ("tags", None),
                ("artist", Some(V::Text("Nora Vale".into()))),
            ])
            .await
            .unwrap();
        device.flush().await;
        reader.flush().await;
        assert_eq!(
            raw.meta().get("foreign").await.unwrap(),
            Some(V::Text("kept".into()))
        );
        assert_eq!(there.read().await.unwrap(), typed.read().await.unwrap());
        assert_eq!(track.versions().await.unwrap().len(), 1);
    });
}

#[test]
fn migration_detects_schema_collisions_and_late_old_writers() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = env
            .account(
                &env.person("schema-upgrade@example.org"),
                "Desktop",
                manual(),
            )
            .await;
        let space = owner.sync.space("music").await.unwrap();
        let one = space.define_metadata(schema()).unwrap();
        let item = one
            .put("/track", PutSource::Bytes(vec![1]), fields())
            .await
            .unwrap();
        owner.flush().await;
        let peer = env
            .second_device(&owner, "Offline", manual(), KeyChoice::Primary)
            .await;
        let second = peer.sync.space_by_id(space.id()).await.unwrap();
        peer.flush().await;
        let remote = second.node_by_id(item.id()).await.unwrap().unwrap();
        let old = remote
            .typed_meta(&second.define_metadata(schema()).unwrap())
            .unwrap();
        peer.net.set_offline(true);
        old.set("rating", V::Int(3)).await.unwrap();
        let wrong = space
            .define_metadata(schema().optional("extra", T::Text))
            .unwrap();
        let wrong = item.typed_meta(&wrong).unwrap();
        assert!(matches!(
            wrong.inspect().await.unwrap().diagnostics.as_slice(),
            [Diagnostic::Conflict(1)]
        ));
        assert!(wrong.remove("extra").await.is_err());

        let next = || {
            MetaSchema::new("org.example.tracks", 2)
                .required("artist", T::Text)
                .required("rating", T::Text)
        };
        let new = item
            .typed_meta(&space.define_metadata(next()).unwrap())
            .unwrap();
        assert!(matches!(
            new.inspect().await.unwrap().diagnostics.first(),
            Some(Diagnostic::Version {
                expected: 2,
                found: 1
            })
        ));
        assert!(new.set("rating", V::Text("good".into())).await.is_err());
        assert!(
            new.migrate(
                &schema().optional("different", T::Bytes),
                [("rating", Some(V::Text("good".into())))]
            )
            .await
            .is_err()
        );
        new.migrate(
            one.definition(),
            [("rating", Some(V::Text("good".into()))), ("tags", None)],
        )
        .await
        .unwrap();
        assert!(item.typed_meta(&one).unwrap().read().await.is_err());
        assert_eq!(item.meta().get("tags").await.unwrap(), None);
        assert_eq!(
            item.meta().get("published").await.unwrap(),
            Some(V::Bool(false))
        );
        owner.flush().await;

        peer.net.set_offline(false);
        peer.flush().await;
        owner.flush().await;
        let mixed = new.inspect().await.unwrap();
        assert_eq!(mixed.written.unwrap().version, 2);
        assert!(mixed.diagnostics.contains(&Diagnostic::MixedVersions));
        assert!(matches!(
            mixed.diagnostics.last(),
            Some(Diagnostic::WrongType {
                expected: T::Text,
                ..
            })
        ));
        assert!(old.set("rating", V::Int(4)).await.is_err());
        new.set("rating", V::Text("excellent".into()))
            .await
            .unwrap();
        owner.flush().await;
        peer.flush().await;
        let current = remote
            .typed_meta(&second.define_metadata(next()).unwrap())
            .unwrap();
        assert_eq!(current.read().await.unwrap(), new.read().await.unwrap());
        assert_eq!(
            current.get("rating").await.unwrap(),
            Some(V::Text("excellent".into()))
        );
        assert_eq!(item.versions().await.unwrap().len(), 1);
    });
}
