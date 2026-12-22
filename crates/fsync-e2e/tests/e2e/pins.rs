//! §13.1: a selection stays on this device through remote edits and eviction.
use std::time::Duration;

use fsync_client::{Delivery, KeyChoice, PinState, Role, document::Edit};
use fsync_e2e::{DeviceOpts, TestEnv, calls, eventually, run_local};
use fsync_tree::ROOT;

use crate::sharing::opts;
use crate::util::{data, put, read};

#[test]
fn cold_checkpoint_pinned_folder_tracks_push_and_survives_cache_loss() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = env.person("owner@example.org");
        let writer = env.account(&owner, "Desk", DeviceOpts::default()).await;
        let space = writer.sync.space("files").await.unwrap();
        let map = data("map", 1_500_000);
        let updated = data("map v2", 1_640_000);
        put(&space, "/trip/map.bin", &map).await;
        put(&space, "/unrelated/outside", b"not selected").await;
        writer.flush().await;
        space.checkpoint_now().await.unwrap();
        // Force the next device to join from a checkpoint instead of replaying
        // the whole tree into its local overlay.
        env.advance(Duration::from_secs(91 * 86_400));
        env.server.run_maintenance_once().await;
        env.server.run_maintenance_once().await;
        writer.flush().await;
        let reader = env
            .second_device(&writer, "Laptop", DeviceOpts::default(), KeyChoice::Primary)
            .await;
        let local = reader.sync.space_by_id(space.id()).await.unwrap();
        reader.flush().await;
        assert!(reader.net.count(calls::CHECKPOINTS) > 0);
        let pin = local.pin("/trip", true).await.unwrap().unwrap();
        assert_eq!(
            (pin.files, pin.bytes, pin.state),
            (1, map.len() as u64, PinState::Ready)
        );
        assert!(writer.sync.pins().unwrap().is_empty());

        put(&space, "/trip/map.bin", &updated).await;
        put(&space, "/trip/notes", b"new child").await;
        space
            .node("/trip")
            .await
            .unwrap()
            .unwrap()
            .rename("journey")
            .await
            .unwrap();
        writer.flush().await;
        // No reader flush, explicit refresh or ordinary read. A push and the
        // background pin worker must update the protected copy by themselves.
        eventually(&[], "pin follows the pushed subtree", || async {
            let item = reader.sync.pins().ok()?.into_iter().next()?;
            (item.state == PinState::Ready
                && item.node == pin.node
                && item.files == 2
                && item.bytes == updated.len() as u64 + 9)
                .then_some(())
        })
        .await;
        drop(local);
        let stopped = reader.stop().await;
        stopped.net.set_offline(true);
        // Simulate complete LRU eviction in the stopped test device. Only the
        // separate protected blobs can serve the file and its checkpoint path.
        let cache = stopped.dir.path().join("blobs/c");
        std::fs::remove_dir_all(cache).unwrap();
        let reads = stopped.net.count(calls::CHUNKS_READ);
        let reader = stopped
            .start_with(
                &env,
                DeviceOpts {
                    run: false,
                    ..DeviceOpts::default()
                },
            )
            .await;
        let local = reader.sync.space_by_id(space.id()).await.unwrap();
        assert_eq!(reader.sync.pins().unwrap()[0].state, PinState::Ready);
        assert_eq!(local.list("/journey").await.unwrap().len(), 2);
        assert_eq!(
            read(&local, "/journey/map.bin").await.as_deref(),
            Some(&updated[..])
        );
        assert_eq!(
            read(&local, "/journey/notes").await.as_deref(),
            Some(&b"new child"[..])
        );
        assert_eq!(reader.net.count(calls::CHUNKS_READ), reads);
        local.pin_node(pin.node, false).await.unwrap();
        assert_eq!(reader.sync.pin_usage().0, 0);
        assert!(read(&local, "/journey/map.bin").await.is_none());
    });
}

fn quiet() -> DeviceOpts {
    DeviceOpts {
        run: false,
        ..DeviceOpts::http_only()
    }
}

#[test]
fn promotion_preserves_offline_roots_and_explicit_descendants_after_restart() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = env
            .account(&env.person("owner@example.org"), "Desk", quiet())
            .await;
        let guest = env
            .account(&env.person("guest@example.org"), "Guest", quiet())
            .await;
        env.advance(Duration::from_secs(31 * 86_400));
        let space = owner.sync.space("files").await.unwrap();
        let parent = space.id();
        let map = data("map", 1_500_000);
        put(&space, "/trip/map.bin", &map).await;
        put(&space, "/photo", b"photo bytes").await;
        for (name, text) in [("/trip/plan", "Day one"), ("/notes", "Pack light")] {
            space
                .doc(name)
                .await
                .unwrap()
                .edit(&[Edit::Splice {
                    at: 0,
                    delete: 0,
                    insert: text.into(),
                }])
                .await
                .unwrap();
        }
        owner.flush().await;
        let descendant = space.pin("/trip/map.bin", true).await.unwrap().unwrap();
        for path in ["/trip", "/photo", "/notes"] {
            space.pin(path, true).await.unwrap().unwrap();
        }
        for (path, files, documents) in [("/trip", 1, 1), ("/photo", 1, 0), ("/notes", 0, 1)] {
            let invite = space
                .share(
                    path,
                    opts(
                        &guest.person.email,
                        Role::Writer,
                        true,
                        Delivery::SelfDelivered,
                    ),
                )
                .await
                .unwrap();
            owner.flush().await;
            let pins = owner.sync.pins().unwrap();
            assert_eq!(pins.len(), 4, "{path} {pins:?}");
            let root = pins
                .iter()
                .find(|p| p.space == invite.space_id && p.node == ROOT)
                .unwrap();
            assert_eq!(
                (root.files, root.documents, root.state),
                (files, documents, PinState::Ready)
            );
            if path == "/trip" {
                assert!(
                    pins.iter()
                        .any(|p| p.space == invite.space_id && p.node == descendant.node)
                );
            }
        }
        assert!(owner.sync.pins().unwrap().iter().all(|p| p.space != parent));
        drop(space);
        let stopped = owner.stop().await;
        stopped.net.set_offline(true);
        let cache = stopped.dir.path().join("blobs/c");
        if cache.exists() {
            std::fs::remove_dir_all(cache).unwrap();
        }
        let reads = stopped.net.count(calls::CHUNKS_READ);
        let owner = stopped.start_with(&env, quiet()).await;
        let space = owner.sync.space_by_id(parent).await.unwrap();
        assert_eq!(
            read(&space, "/trip/map.bin").await.as_deref(),
            Some(&map[..])
        );
        assert_eq!(
            read(&space, "/photo").await.as_deref(),
            Some(&b"photo bytes"[..])
        );
        for (path, text) in [("/trip/plan", "Day one"), ("/notes", "Pack light")] {
            let doc = space.doc(path).await.unwrap();
            assert_eq!(doc.read().await.unwrap().text(), text);
        }
        assert_eq!(owner.net.count(calls::CHUNKS_READ), reads);
        let pins = owner.sync.pins().unwrap();
        assert_eq!(pins.len(), 4);
        for pin in pins {
            assert_eq!(pin.state, PinState::Ready);
            let child = owner.sync.space_by_id(pin.space).await.unwrap();
            child.pin_node(pin.node, false).await.unwrap();
        }
        assert_eq!(owner.sync.pin_usage().0, 0);
    });
}

#[test]
fn remote_promotion_retains_the_path_through_a_cold_parent_checkpoint() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = env
            .account(&env.person("owner@example.org"), "Desk", quiet())
            .await;
        let guest = env
            .account(&env.person("guest@example.org"), "Guest", quiet())
            .await;
        let space = owner.sync.space("files").await.unwrap();
        let path = "/travel/2026/trip/map";
        put(&space, path, b"directions").await;
        owner.flush().await;
        space.checkpoint_now().await.unwrap();
        env.advance(Duration::from_secs(91 * 86_400));
        env.server.run_maintenance_once().await;
        env.server.run_maintenance_once().await;
        owner.flush().await;
        let reader = env
            .second_device(&owner, "Laptop", quiet(), KeyChoice::Primary)
            .await;
        reader.flush().await;
        let local = reader.sync.space_by_id(space.id()).await.unwrap();
        let pin = local.pin(path, true).await.unwrap().unwrap();
        let invite = space
            .share(
                "/travel/2026/trip",
                opts(
                    &guest.person.email,
                    Role::Writer,
                    true,
                    Delivery::SelfDelivered,
                ),
            )
            .await
            .unwrap();
        owner.flush().await;
        reader.flush().await;
        reader.flush().await;
        let pins = reader.sync.pins().unwrap();
        assert_eq!(pins.len(), 1);
        assert_eq!(
            (pins[0].space, pins[0].node, pins[0].state),
            (invite.space_id, pin.node, PinState::Ready)
        );
        // Refresh the child and its original parent independently. The
        // protected route must survive both child edits and a new base.
        put(&space, path, b"new directions").await;
        owner.flush().await;
        reader.flush().await;
        space
            .node("/travel/2026")
            .await
            .unwrap()
            .unwrap()
            .rename("2027")
            .await
            .unwrap();
        owner.flush().await;
        space.checkpoint_now().await.unwrap();
        reader.flush().await;
        let path = "/travel/2027/trip/map";
        assert_eq!(reader.sync.pins().unwrap()[0].state, PinState::Ready);
        drop(local);
        let stopped = reader.stop().await;
        stopped.net.set_offline(true);
        std::fs::remove_dir_all(stopped.dir.path().join("blobs/c")).unwrap();
        let reads = stopped.net.count(calls::CHUNKS_READ);
        let reader = stopped.start_with(&env, quiet()).await;
        let child = reader.sync.space_by_id(invite.space_id).await.unwrap();
        assert_eq!(
            read(&child, "/map").await.as_deref(),
            Some(&b"new directions"[..])
        );
        let local = reader.sync.space_by_id(space.id()).await.unwrap();
        assert_eq!(
            read(&local, path).await.as_deref(),
            Some(&b"new directions"[..])
        );
        assert_eq!(reader.net.count(calls::CHUNKS_READ), reads);
    });
}
