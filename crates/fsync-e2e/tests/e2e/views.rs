//! Spec 9 and 13.1. A real server and distinct devices use the application API.
use std::time::Duration;

use fsync_client::{
    KeyChoice, MetaValue, NodeInfo, PutOptions, PutSource, Role,
    views::{ViewDef, ViewField as F, ViewQuery, ViewRead, ViewSource, ViewValue as V},
};
use fsync_e2e::{Action, DeviceOpts, Matcher, TestEnv, calls, run_local};
use fsync_proto::api::ChunkUpload;
use fsync_proto::codec::{from_seq, from_slice};
use fsync_proto::log::Batch;
use fsync_proto::op::OpPlain;

use crate::sharing::invite_and_join;
use crate::util::{capture, put};

fn albums() -> ViewDef {
    ViewDef::filtered(
        "byArtist",
        1,
        vec![F::Meta("artist".into()), F::Meta("album".into())],
        vec![(F::Kind, "file".into())],
    )
}

fn by_path() -> ViewDef {
    ViewDef::new("private-folder-index", 1, vec![F::Name])
}

#[test]
fn local_view_tracks_offline_transactions_and_deleted_ancestors() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let d = env
            .account(
                &env.person("view-local@example.org"),
                "Local",
                DeviceOpts::default(),
            )
            .await;
        let s = d.sync.space("music").await.unwrap();
        d.flush().await;
        let artist = s.define_view(albums()).unwrap();
        assert!(
            s.define_view(ViewDef::new("byArtist", 1, vec![F::Modified]))
                .is_err()
        );
        let mut sub = s
            .view("byArtist")
            .unwrap()
            .subscribe(ViewQuery::prefix(vec!["BoC".into()]))
            .unwrap();
        assert!(sub.next().await.unwrap().rows.is_empty());
        d.net.set_offline(true);
        let mut tx = s.tx();
        let mut tracks = vec![];
        for (n, band, album) in [
            (1, "BoC", "Music"),
            (2, "BoC", "Music"),
            (3, "BoC", "Geogaddi"),
            (4, "Other", "Music"),
        ] {
            let node = tx
                .put(
                    &format!("/library/{n}.flac"),
                    PutSource::Bytes(vec![n]),
                    PutOptions {
                        meta: vec![
                            ("artist".to_string(), MetaValue::Text(band.to_string())),
                            ("album".to_string(), MetaValue::Text(album.to_string())),
                        ],
                        ..Default::default()
                    },
                )
                .await
                .unwrap();
            tracks.push(node);
        }
        tx.commit().await.unwrap();
        let changed = tokio::time::timeout(Duration::from_secs(2), sub.next())
            .await
            .unwrap()
            .unwrap();
        assert_eq!((changed.total, changed.matching), (4, 3));
        assert_eq!(changed.rows[0].name, "3.flac");
        assert!(
            changed.rows[1].id < changed.rows[2].id,
            "the node ID breaks ties"
        );
        assert!(
            artist.publish().await.is_err(),
            "a publication needs an exact verified cursor"
        );
        let q = ViewQuery {
            prefix: vec!["BoC".into()],
            start: Some(vec!["BoC".into(), "Music".into()]),
            limit: 1,
            ..ViewQuery::default()
        };
        let first = artist.query(q.clone()).await.unwrap();
        assert_eq!(first.matching, 2);
        let second = artist
            .query(ViewQuery {
                after: first.next,
                ..q
            })
            .await
            .unwrap();
        assert!(second.next.is_none());
        assert_ne!(first.rows[0].id, second.rows[0].id);
        tracks[0]
            .meta()
            .set("artist", MetaValue::Text("Changed".into()))
            .await
            .unwrap();
        assert_eq!(sub.next().await.unwrap().matching, 2);
        tracks[0]
            .meta()
            .set("notes", MetaValue::Text("n".repeat(2048)))
            .await
            .unwrap();
        let notes = s
            .define_view(ViewDef::new("byNotes", 1, vec![F::Meta("notes".into())]))
            .unwrap();
        assert!(notes.query(ViewQuery::default()).await.is_err());
        let library = s.node("/library").await.unwrap().unwrap();
        library.delete().await.unwrap();
        assert_eq!(sub.next().await.unwrap().total, 0);
        assert_eq!(notes.query(ViewQuery::default()).await.unwrap().total, 0);
        library.undelete().await.unwrap();
        assert_eq!(sub.next().await.unwrap().total, 4);
        assert!(notes.query(ViewQuery::default()).await.is_err());
        let v2 = s
            .define_view(ViewDef::new(
                "byArtist",
                2,
                vec![F::Meta("artist".into()), F::Name],
            ))
            .unwrap();
        assert!(s.define_view(albums()).is_err());
        assert_eq!(v2.definition().version(), 2);
        d.net.set_offline(false);
        d.flush().await;
    });
}

#[test]
fn encrypted_view_range_reuse_and_checkpoint_bootstrap() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let writer = env
            .account(
                &env.person("view-range@example.org"),
                "Writer",
                DeviceOpts::default(),
            )
            .await;
        let space = writer.sync.space("folders").await.unwrap();
        let index = space.define_view(by_path()).unwrap();
        // Many rows but few batches. Use sufficiently long names to require
        // multiple pages even if no natural boundary happens to land.
        for group in 0..8 {
            let mut tx = space.tx();
            for i in group * 64..(group + 1) * 64 {
                tx.mkdir(&format!("/folder-{i:04}-private-trip-and-recordings"))
                    .await
                    .unwrap();
            }
            tx.commit().await.unwrap();
        }
        writer.flush().await;
        let uploads = capture(&writer.net, Matcher::call(calls::CHUNKS_PUT));
        let announcements = capture(&writer.net, Matcher::call(calls::LOG_APPEND));
        let publication = index.publish().await.unwrap();
        writer.flush().await;
        assert_eq!(publication.entries, 512);
        assert!(publication.pages >= 5);
        assert!(space.pending().await.unwrap().is_empty());
        for request in uploads.borrow().iter().chain(announcements.borrow().iter()) {
            for secret in ["private-trip-and-recordings", "private-folder-index"] {
                assert!(
                    !request
                        .body
                        .windows(secret.len())
                        .any(|b| b == secret.as_bytes()),
                    "view plaintext appeared in request"
                );
            }
        }
        let batch: Batch = from_slice(&announcements.borrow()[0].body).unwrap();
        assert!(
            matches!(&batch.ops[0].plain, OpPlain::View(p) if p.manifest_id == publication.manifest_id)
        );
        assert!(matches!(batch.ops[1].plain, OpPlain::Meta));
        assert_eq!(batch.ops.len(), 2);
        let query = ViewQuery {
            start: Some(vec!["folder-0200".into()]),
            end: Some(vec!["folder-0210".into()]),
            limit: 3,
            ..Default::default()
        };
        let first = index.query(query.clone()).await.unwrap();
        assert_eq!(first.source, ViewSource::Published);
        assert_eq!(first.matching, 10);
        assert_eq!(first.rows.len(), 3);
        assert_eq!(
            first.rows[0].name,
            "folder-0200-private-trip-and-recordings"
        );
        let next = index
            .query(ViewQuery {
                after: first.next.clone(),
                ..query.clone()
            })
            .await
            .unwrap();
        assert_eq!(next.rows[0].name, "folder-0203-private-trip-and-recordings");
        // Publishing an unrelated (in this case empty) view does not stale the
        // first one. The paired metadata write affects only the space root.
        let empty = space.define_view(albums()).unwrap();
        let another = empty.publish().await.unwrap();
        writer.flush().await;
        let result = index.query(query.clone()).await.unwrap();
        assert_eq!(result.source, ViewSource::Published);
        assert_eq!(result.seq, another.seq + 1);
        let blank = empty
            .query(ViewQuery {
                read: ViewRead::Verify,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(blank.source, ViewSource::Verified);
        assert_eq!(blank.total, 0);
        let count = uploads.borrow().len();
        // Reusing the unmodified tree causes no additional page upload.
        assert_eq!(
            index.publish().await.unwrap().manifest_id,
            publication.manifest_id
        );
        writer.flush().await;
        assert_eq!(uploads.borrow().len(), count);
        let f = space
            .node("/folder-0500-private-trip-and-recordings")
            .await
            .unwrap()
            .unwrap();
        f.rename("folder-0500-renamed").await.unwrap();
        writer.flush().await;
        assert_eq!(
            index.query(query.clone()).await.unwrap().source,
            ViewSource::Outdated
        );
        let current = index.publish().await.unwrap();
        writer.flush().await;
        let changed: usize = uploads.borrow()[count..]
            .iter()
            .map(|r| from_seq::<ChunkUpload>(&r.body).count())
            .sum();
        assert!(
            changed > 0 && (changed as u64) < current.pages,
            "{changed} of {} pages",
            current.pages
        );
        let checkpoint = space.checkpoint_now().await.unwrap();
        assert_eq!(checkpoint.seq, current.seq + 1);
        env.advance(Duration::from_secs(91 * 86_400));
        env.server.run_maintenance_once().await;
        env.server.run_maintenance_once().await;
        writer.flush().await;
        let reader = env
            .second_device(&writer, "Cold", DeviceOpts::default(), KeyChoice::Primary)
            .await;
        let remote = reader.sync.space("folders").await.unwrap();
        reader.flush().await;
        assert!(reader.net.count(calls::CHECKPOINTS) > 0);
        let view = remote.define_view(by_path()).unwrap();
        let range = view.query(query.clone()).await.unwrap();
        assert_eq!(range.source, ViewSource::Published);
        assert!(
            range.pages > 0 && range.pages < current.pages,
            "{} of {} pages",
            range.pages,
            current.pages
        );
        assert_eq!(range.rows, first.rows);
        let verified = view
            .query(ViewQuery {
                read: ViewRead::Verify,
                ..query
            })
            .await
            .unwrap();
        assert_eq!(verified.source, ViewSource::Verified);
        assert_eq!(verified.rows, first.rows);
        reader.net.set_offline(true);
        let cached = view
            .query(ViewQuery {
                limit: 1,
                ..ViewQuery::prefix(vec!["folder-0200-private-trip-and-recordings".into()])
            })
            .await
            .unwrap();
        assert_eq!(cached.source, ViewSource::Published);
        assert_eq!(cached.rows[0], first.rows[0]);
    });
}

#[test]
fn publication_queue_restarts_and_damaged_page_rebuilds_locally() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let writer = env
            .account(
                &env.person("view-queue@example.org"),
                "Owner",
                DeviceOpts::http_only(),
            )
            .await;
        let space = writer.sync.space("saved").await.unwrap();
        let sid = space.id();
        put(&space, "/draft.txt", b"example").await;
        writer.flush().await;
        writer.net.set_offline(true);
        let view = space.define_view(by_path()).unwrap();
        view.publish().await.unwrap();
        let pending = space.pending().await.unwrap();
        assert_eq!(pending.len(), 1);
        assert_eq!(pending[0].staged_files, 0);
        assert!(pending[0].pending_bytes > 0);
        drop((view, space));
        let writer = writer.restart(&env).await;
        let space = writer.sync.space_by_id(sid).await.unwrap();
        assert_eq!(space.pending().await.unwrap().len(), 1);
        writer.net.set_offline(false);
        writer.flush().await;
        assert!(space.pending().await.unwrap().is_empty());
        let reader = env
            .second_device(&writer, "Reader", DeviceOpts::default(), KeyChoice::Primary)
            .await;
        let remote = reader.sync.space("saved").await.unwrap();
        reader.flush().await;
        let reader_view = remote.define_view(by_path()).unwrap();
        reader
            .net
            .on_http(Matcher::call(calls::CHUNKS_READ), |_, resp| {
                let last = resp.body.last_mut().unwrap();
                *last ^= 1;
                Action::Done
            });
        let page = reader_view.query(ViewQuery::default()).await.unwrap();
        assert_eq!(page.source, ViewSource::Rebuilt);
        assert_eq!(page.rows[0].name, "draft.txt");
        // A network fault isn't a permanent objection to the writer's view.
        let retried = reader_view.query(ViewQuery::default()).await.unwrap();
        assert_eq!(retried.source, ViewSource::Published);
        assert_eq!(retried.rows, page.rows);
        assert!(retried.rows[0].manifest.is_some());
        let node = remote
            .node_by_id(retried.rows[0].id)
            .await
            .unwrap()
            .unwrap();
        assert_eq!(node.read_all().await.unwrap(), b"example");
    });
}

fn by_size(n: &NodeInfo) -> Option<Vec<V>> {
    Some(vec![V::Int(n.size? as i64)])
}

#[test]
fn reader_checks_projected_rows_and_cannot_publish() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let writer = env
            .account(
                &env.person("view-writer@example.org"),
                "Writer",
                DeviceOpts::default(),
            )
            .await;
        let guest = env
            .account(
                &env.person("view-guest@example.org"),
                "Guest",
                DeviceOpts::default(),
            )
            .await;
        let space = writer.sync.space("notes").await.unwrap();
        put(&space, "/draft.txt", b"example").await;
        writer.flush().await;
        env.advance(Duration::from_secs(31 * 86_400));
        let sid = invite_and_join(&writer, &space, "/", &guest, Role::Reader, "/draft.txt").await;
        // A faulty writer claims to run the same program but publishes a bogus key.
        let bad = space
            .define_view(ViewDef::custom("notes", 1, 1, b"by-size", |_| {
                Some(vec![V::Int(99)])
            }))
            .unwrap();
        bad.publish().await.unwrap();
        writer.flush().await;
        guest.flush().await;
        let remote = guest.sync.space_by_id(sid).await.unwrap();
        let good = remote
            .define_view(ViewDef::custom("notes", 1, 1, b"by-size", by_size))
            .unwrap();
        assert!(good.publish().await.is_err());
        let sampled = good.query(ViewQuery::default()).await.unwrap();
        assert_eq!(sampled.source, ViewSource::Rebuilt);
        assert_eq!(sampled.rows[0].key, vec![V::Int(7)]);
        // The faulty index omits the correct key entirely, so querying it in
        // isolation cannot find a sample. The earlier rejection must stick.
        let again = good
            .query(ViewQuery::prefix(vec![V::Int(7)]))
            .await
            .unwrap();
        assert_eq!(again.source, ViewSource::Rebuilt);
        assert_eq!(again.rows, sampled.rows);
        assert_eq!(
            good.query(ViewQuery {
                read: ViewRead::Verify,
                ..Default::default()
            })
            .await
            .unwrap()
            .source,
            ViewSource::Rebuilt
        );
        // A changed program with a distinct hash is handled locally.
        let observer = env
            .second_device(
                &writer,
                "Observer",
                DeviceOpts::default(),
                KeyChoice::Primary,
            )
            .await;
        let seen = observer.sync.space("notes").await.unwrap();
        let incompatible = seen
            .define_view(ViewDef::new("notes", 1, vec![F::Name]))
            .unwrap();
        assert_eq!(
            incompatible
                .query(ViewQuery::default())
                .await
                .unwrap()
                .source,
            ViewSource::Incompatible
        );
        // A complete omission cannot be detected by spot checking. A full
        // comparison must still reject it and return the missing file.
        let omitted = space
            .define_view(ViewDef::custom("empty", 1, 1, b"by-size", |_| None))
            .unwrap();
        omitted.publish().await.unwrap();
        writer.flush().await;
        guest.flush().await;
        let check = remote
            .define_view(ViewDef::custom("empty", 1, 1, b"by-size", by_size))
            .unwrap();
        let rebuilt = check
            .query(ViewQuery {
                read: ViewRead::Verify,
                ..Default::default()
            })
            .await
            .unwrap();
        assert_eq!(rebuilt.source, ViewSource::Rebuilt);
        assert_eq!(rebuilt.rows, sampled.rows);
    });
}

#[test]
fn checkpoint_between_staging_and_publication_cannot_certify_a_stale_index() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let quiet = || DeviceOpts {
            run: false,
            ..DeviceOpts::http_only()
        };
        let publisher = env
            .account(&env.person("view-race@example.org"), "Publisher", quiet())
            .await;
        let source = publisher.sync.space("project").await.unwrap();
        put(&source, "/a", b"a").await;
        publisher.flush().await;
        let editor = env
            .second_device(&publisher, "Editor", quiet(), KeyChoice::Primary)
            .await;
        let concurrent = editor.sync.space_by_id(source.id()).await.unwrap();
        editor.flush().await;
        let view = source.define_view(by_path()).unwrap();
        let staged = view.publish().await.unwrap();
        assert_eq!(staged.entries, 1);
        put(&concurrent, "/zz-new", b"new").await;
        editor.flush().await;
        let checkpoint = concurrent.checkpoint_now().await.unwrap();
        assert_eq!(checkpoint.seq, staged.seq + 1);
        env.advance(Duration::from_secs(91 * 86_400));
        env.server.run_maintenance_once().await;
        env.server.run_maintenance_once().await;
        publisher.flush().await;
        let cold = env
            .second_device(&publisher, "Cold", quiet(), KeyChoice::Primary)
            .await;
        for device in [&cold, &publisher, &editor] {
            device.flush().await;
            let space = device.sync.space_by_id(source.id()).await.unwrap();
            let result = space
                .define_view(by_path())
                .unwrap()
                .query(ViewQuery::default())
                .await
                .unwrap();
            assert_eq!(result.published_seq, Some(staged.seq));
            assert_eq!(result.seq, checkpoint.seq + 1);
            assert_eq!(result.source, ViewSource::Outdated);
            assert_eq!(
                result
                    .rows
                    .iter()
                    .map(|row| row.name.as_str())
                    .collect::<Vec<_>>(),
                ["a", "zz-new"]
            );
        }
        assert!(cold.net.count(calls::CHECKPOINTS) > 0);
        let page = cold
            .sync
            .space_by_id(source.id())
            .await
            .unwrap()
            .log()
            .read(0, 8)
            .await
            .unwrap();
        assert_eq!(page.base, checkpoint.seq);
        assert!(matches!(
            page.entries[0].batch.ops[0].plain,
            OpPlain::View(_)
        ));
    });
}
