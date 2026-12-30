//! Time subscription recovery independently of authentication and log transfer.

use super::*;
use fsync_server::store::{DatabaseActivity, tables::position};
use futures_util::future::join_all;
use std::time::Instant;
use storage_util::{NS, put_member, r, seed_space, w};

// Include all metadata writers on the two replicas, even background work.
// This is a transaction counter, not a count of client requests retried.
fn activity(replica: &H) -> DatabaseActivity {
    replica
        .srv
        .server()
        .state()
        .meta
        .cluster_store()
        .unwrap()
        .activity()
}

fn conflicts(writer: &H, reader: &H) -> u64 {
    activity(writer).conflicts + activity(reader).conflicts
}

fn changes(replica: &H, before: &DatabaseActivity) -> String {
    let after = activity(replica);
    format!(
        "attempts={} conflicts={} failures={} timeouts={}",
        after.attempts - before.attempts,
        after.conflicts - before.conflicts,
        after.failures - before.failures,
        after.timeouts - before.timeouts,
    )
}

fn report_backend(writer: &H) {
    let backend = if writer.srv.server().state().meta.postgres().is_some() {
        "postgres"
    } else {
        "foundationdb"
    };
    println!("REPLICAS database={backend}");
}

/// Measure the authenticated inventory read that precedes a subscription.
/// Seed at one replica and compare every ID returned through the other.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "reconnect inventory with disposable PostgreSQL or FoundationDB and S3"]
async fn list_spaces_across_replicas() {
    let (writer, reader) = H::cluster_pair().await;
    report_backend(&writer);
    let (owner, session) = person(&writer, "inventory@example.org").await;
    let mut expected = Vec::new();
    for _ in 0..1_000 {
        expected.push(SpaceId(seed_space(&writer, &owner, NS).await).to_hex());
    }
    expected.sort_unstable();
    for trial in 0..=5 {
        let start = Instant::now();
        let response = reader.sget(&session, "/v1/spaces?limit=1000").await;
        let ms = start.elapsed().as_secs_f64() * 1000.0;
        let page = response.ok();
        assert!(page.get("next").is_none());
        let ids = page["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["space_id"].as_str().unwrap())
            .collect::<Vec<_>>();
        assert_eq!(ids, expected);
        println!(
            "INVENTORY trial={trial} spaces={} list_ms={ms:.2}",
            ids.len()
        );
    }
}

/// Exercise the handoff from backlog to pushes with active writes in the
/// first and last pages, and on both sides of the usual page boundary.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "concurrent reconnects with disposable PostgreSQL or FoundationDB and S3"]
async fn subscribe_while_appending_across_replicas() {
    let _ = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::WARN)
        .try_init();
    let (writer, reader) = H::cluster_pair().await;
    report_backend(&writer);
    let (a, s) = person(&writer, "owner@example.org").await;
    let mut idle = Vec::new();
    for _ in 0..999 {
        idle.push(SubscribeSpace {
            space_id: SpaceId(seed_space(&writer, &a, NS).await),
            seq: 0,
            keyring_n: 1,
        });
    }
    for index in [0, 255, 256, 999] {
        let (mut hot, mut socket) = create_with_owner_socket(&writer, &reader, &a, &s).await;
        let id = SpaceId(hot.id);
        let mut spaces = idle.clone();
        spaces.insert(
            index,
            SubscribeSpace {
                space_id: id,
                seq: 0,
                keyring_n: hot.len() - 1,
            },
        );
        let writing = activity(&writer);
        let reading = activity(&reader);
        let start = Instant::now();
        let (ack, expected) = tokio::join!(
            async {
                socket.send(4, Frame::Subscribe(Subscribe { spaces })).await;
                let reply = socket.recv().await;
                assert!(
                    is_ack(&reply, 4),
                    "expected ACK, got {:?} at index {index} after {:?}, reader [{}], writer [{}]",
                    reply.frame,
                    start.elapsed(),
                    changes(&reader, &reading),
                    changes(&writer, &writing),
                );
                start.elapsed()
            },
            async {
                let mut expected = Vec::new();
                for n in 1..=32 {
                    expected.push(commit(&writer, &s, &mut hot, &a, n).await);
                }
                expected
            }
        );
        let count = conflicts(&writer, &reader) - writing.conflicts - reading.conflicts;
        let mut received = Vec::new();
        while received.len() < expected.len() {
            let frame = socket.recv().await.frame;
            let Frame::Batches(batch) = frame else {
                panic!("expected BATCHES, got {}", frame.type_str())
            };
            assert_eq!(batch.space_id, id);
            for record in batch.records {
                assert_eq!(record.seq, received.len() as u64 + 1);
                received.push(record.batch.to_cbor());
            }
        }
        assert_eq!(received, expected);
        // A duplicate still queued after the last page would displace this push.
        let last = commit(&writer, &s, &mut hot, &a, 33).await;
        let Frame::Batches(live) = socket.recv().await.frame else {
            panic!("expected a live push")
        };
        assert_eq!(live.space_id, id);
        assert_eq!(live.records.len(), 1);
        assert_eq!(live.records[0].seq, 33);
        assert_eq!(live.records[0].batch.to_cbor(), last);
        println!(
            "LIVE index={index} records=33 db_conflicts={count} ack_ms={:.2}",
            ack.as_secs_f64() * 1000.0
        );
    }
}

/// Two API replicas, eight different accounts, the same thousand spaces.
/// Seed space and membership rows directly, then exercise authentication,
/// WebSocket subscription and durable position updates through the API.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "reconnect benchmark with disposable PostgreSQL or FoundationDB and S3"]
async fn subscribe_across_replicas() {
    let (writer, reader) = H::cluster_pair().await;
    report_backend(&writer);
    let (owner, session) = person(&writer, "owner@example.org").await;
    let mut clients = vec![(owner, session)];
    for i in 1..8 {
        clients.push(person(&writer, &format!("reader{i}@example.org")).await);
    }
    let mut spaces = Vec::new();
    for _ in 0..1_000 {
        spaces.push(SubscribeSpace {
            space_id: SpaceId(seed_space(&writer, &clients[0].0, NS).await),
            seq: 0,
            keyring_n: 1,
        });
    }
    // Clients reconnect in space ID order. Every device presents the
    // same page boundaries, including when it connects to a different API.
    spaces.sort_unstable_by_key(|s| s.space_id.0);
    for page in spaces.chunks(16) {
        let ids = page.iter().map(|s| s.space_id.0).collect::<Vec<_>>();
        let members = clients[1..]
            .iter()
            .map(|(a, _)| (a.id, a.primary_key_id().0))
            .collect::<Vec<_>>();
        w(&writer, move |tx| {
            for space in &ids {
                for (account, key) in &members {
                    put_member(tx, space, account, "reader", *key, None)?;
                }
            }
            Ok(())
        })
        .await;
    }

    for (count, width) in [(20, 1), (1_000, 1), (1_000, 8)] {
        // Round zero populates missing device positions and warms the caches.
        for trial in 0..=5 {
            let sockets = join_all(clients[..width].iter().enumerate().map(|(index, (_, s))| {
                Ws::login(if index % 2 == 0 { &reader } else { &writer }, s)
            }))
            .await;
            let payload = Message::new(
                3,
                Frame::Subscribe(Subscribe {
                    spaces: spaces[..count].to_vec(),
                }),
            )
            .to_cbor();
            let before = conflicts(&writer, &reader);
            let start = Instant::now();
            let elapsed = join_all(sockets.into_iter().map(|mut socket| {
                let bytes = payload.clone();
                async move {
                    socket.raw(bytes).await;
                    let reply = socket.recv_with_timeout(Duration::from_secs(45)).await;
                    assert!(is_ack(&reply, 3), "expected ACK, got {:?}", reply.frame);
                    start.elapsed()
                }
            }))
            .await;
            let count_conflicts = conflicts(&writer, &reader) - before;
            for (client, time) in elapsed.iter().enumerate() {
                println!(
                    "RECONNECT spaces={count} clients={width} trial={trial} client={client} db_conflicts={count_conflicts} ack_ms={:.2}",
                    time.as_secs_f64() * 1_000.0
                );
            }
        }
    }

    // Check every device position from the other replica.
    for (a, _) in clients {
        let account = a.id;
        let device = a.dev.id;
        let ids = spaces.iter().map(|s| s.space_id.0).collect::<Vec<_>>();
        r(&writer, move |tx| {
            tx.prefetch(
                &mut ids
                    .iter()
                    .map(|id| (position::TABLE, position::key(id, &device))),
            )?;
            for id in &ids {
                let pos = position::T.get(tx, &position::key(id, &device))?.unwrap();
                assert_eq!(pos.account_id, account);
                assert_eq!(pos.seq, 0);
            }
            Ok(())
        })
        .await;
    }
}
