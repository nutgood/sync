//! Time subscription recovery independently of authentication and log transfer.

use super::*;
use fsync_server::store::tables::position;
use futures_util::future::join_all;
use std::time::Instant;
use storage_util::{NS, put_member, r, seed_space, w};

/// Two API replicas, eight different accounts, the same thousand spaces.
/// Seed space and membership rows directly, then exercise authentication,
/// WebSocket subscription and durable position updates through the API.
#[tokio::test(flavor = "multi_thread", worker_threads = 6)]
#[ignore = "reconnect benchmark with disposable PostgreSQL or FoundationDB and S3"]
async fn subscribe_across_replicas() {
    let (writer, reader) = H::cluster_pair().await;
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
            for (client, time) in elapsed.iter().enumerate() {
                println!(
                    "RECONNECT spaces={count} clients={width} trial={trial} client={client} ack_ms={:.2}",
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
