//! A connection's session ends when it should, and a request's effects reach other
//! connections even if its client is gone (server.md S-2.3, S-11.2, S-11.5).
use super::*;
use fsync_server::{ApiError, Table, run_write, store::tables};

/// Sends a request that has to wait for the writer, closes its connection, then lets it
/// commit.
async fn disconnected(h: &H, s: &Sess, method: &str, target: &str, body: &[u8]) {
    let writer = h.hold_writer().await;
    let conn = h
        .raw(s, method, target, body, "content-type: application/cbor")
        .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    drop(conn);
    tokio::time::sleep(Duration::from_millis(300)).await;
    drop(writer);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_commit_is_published_after_its_client_disconnects() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let mut sp = create(&h, &a, &s, &[]).await;
    let mut w = Ws::login(&h, &s).await;
    assert!(is_ack(&w.subscribe(2, &sp, 0, sp.len() - 1).await, 2));
    let batch = sp.batch(&a, vec![tree_op(1, sp.cur_epoch())]);
    let target = format!("/v1/spaces/{}/log", sp.hex());
    disconnected(&h, &s, "POST", &target, &batch).await;
    assert!(matches!(w.recv().await.frame, Frame::Batches(b) if b.records.len() == 1));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_logout_closes_the_socket_after_its_client_disconnects() {
    let h = H::start().await;
    let (_, s) = person(&h, "alice@example.org").await;
    let mut w = Ws::login(&h, &s).await;
    disconnected(&h, &s, "DELETE", "/v1/sessions/current", b"").await;
    assert_eq!(w.closed_with().await, Some(4401));
    assert_eq!(h.sget(&s, "/v1/me").await.status, 401);
}

/// S-11.5: a removal committed while an earlier keyring entry is still being delivered is
/// either delivered too or ends the connection, never silently dropped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_removal_behind_another_entry_is_not_silent() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let (b, bs) = person(&h, "bob@example.org").await;
    let (c, _) = person(&h, "carol@example.org").await;
    let mut sp = create(&h, &a, &s, &[(&b, Role::Writer)]).await;
    let mut own = create(&h, &b, &bs, &[]).await;
    let mut w = Ws::login(&h, &bs).await;
    assert!(is_ack(&w.subscribe(2, &sp, 0, sp.len() - 1).await, 2));
    // Bob's connection is busy: its append waits for the space's sequencer.
    let busy = h.srv.server().state().hub.lock_spaces(&[own.id]).await;
    let batch = own.batch(&b, vec![tree_op(1, own.cur_epoch())]);
    w.send(5, Frame::Append(fsync_proto::from_slice(&batch).unwrap()))
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let add = sp.add_member(record(&c, Role::Reader, false), &a, None);
    let post = |entries| keyring_append(entries, vec![], vec![], None);
    h.scbor(&s, "/v1/keyring", post(vec![add])).await.ok();
    let removal = vec![sp.remove_member(MemberId(b.id), &a), sp.epoch(&a, true)];
    h.scbor(&s, "/v1/keyring", post(removal)).await.ok();
    drop(busy);
    let mut entries = 0;
    loop {
        match w.next(Duration::from_secs(5)).await {
            Some(Got::Msg(m)) => {
                if let Frame::Keyring(k) = m.frame {
                    entries += k.entries.len();
                }
                if entries == 3 {
                    break;
                }
            }
            Some(Got::Closed(code)) => {
                assert_eq!(code, Some(1001));
                break;
            }
            None => panic!("{entries} of 3 entries, then an open and silent connection"),
        }
    }
}

/// S-11.2: requests queued before the session expired are not accepted after it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn queued_messages_do_not_outlive_the_session() {
    let h = H::start().await;
    let (a, s) = person(&h, "alice@example.org").await;
    let mut sp = create(&h, &a, &s, &[]).await;
    let mut w = Ws::login(&h, &s).await;
    let busy = h.srv.server().state().hub.lock_spaces(&[sp.id]).await;
    for id in 10..30 {
        let batch = sp.batch(&a, vec![tree_op(1, sp.cur_epoch())]);
        sp.committed(&batch);
        w.send(id, Frame::Append(fsync_proto::from_slice(&batch).unwrap()))
            .await;
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    h.advance_secs(3601);
    drop(busy);
    loop {
        match w.next(Duration::from_secs(5)).await {
            Some(Got::Msg(m)) => assert!(
                matches!(&m.frame, Frame::Reject(_)),
                "{} after expiry",
                m.frame.type_str()
            ),
            Some(Got::Closed(code)) => {
                assert_eq!(code, Some(4401));
                break;
            }
            None => panic!("still open after expiry"),
        }
    }
}

/// S-11.2: a session that cannot be read is not a session that ended.
#[tokio::test]
async fn a_store_failure_during_the_handshake_is_not_a_logout() {
    let h = H::start().await;
    let (_, s) = person(&h, "alice@example.org").await;
    let hello = |s: &Sess| {
        Frame::Hello(Hello {
            client_nonce: common::rand32(),
            session_token: s.token.clone(),
        })
    };
    let mut live = Ws::login(&h, &s).await;
    let key = tables::session::key(&fsync_server::ids::token_hash(&s.token));
    run_write(h.srv.server().state().meta.clone(), move |tx| {
        assert!(tx.get(Table::Session, &key)?.is_some());
        tx.put(Table::Session, &key, b"unreadable")?;
        Ok::<_, ApiError>(())
    })
    .await
    .unwrap();
    let mut new = Ws::open(&h).await;
    new.send(1, hello(&s)).await;
    live.send(9, hello(&s)).await;
    for w in [&mut new, &mut live] {
        assert!(matches!(w.recv().await.frame, Frame::Reject(_)));
        assert_eq!(w.closed_with().await, Some(1001));
    }
    // A token nobody issued still is.
    let mut unknown = Ws::open(&h).await;
    let mut s = s;
    s.token = fsync_proto::json::b64_encode(&common::rand32());
    unknown.send(1, hello(&s)).await;
    assert_eq!(unknown.closed_with().await, Some(4401));
}
