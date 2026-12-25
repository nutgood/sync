//! Recovery across a checkpoint upgrade, including process restarts.

use crate::{Error, PutOptions, PutSource};
use pollster::block_on;

/// Prepare a checkpoint now, then publish it after the log has grown.
async fn stage(b: &crate::Sync, id: fsync_proto::ids::SpaceId) -> super::Prepared {
    let inner = &b.inner;
    let cell = inner.space_cell(&id).unwrap();
    let mut st = cell.state.lock().await;
    let p = super::prepare(inner, &cell, &mut st, None).await.unwrap();
    let keys = super::any_keys(inner, &cell).unwrap();
    super::upload(
        inner,
        &crate::objects::upload::Target::of(&cell),
        keys.stk.tree_locality(),
        &p,
    )
    .await
    .unwrap();
    p
}

async fn publish(
    b: &crate::Sync,
    id: fsync_proto::ids::SpaceId,
    p: super::Prepared,
) -> crate::CheckpointInfo {
    let inner = &b.inner;
    let cell = inner.space_cell(&id).unwrap();
    assert!(cell.rec().seq > p.seq);
    let (n, body) =
        super::checkpoint_request(&cell, &inner.ready_identity().unwrap(), &p, None).unwrap();
    inner.api.keyring_append(body).await.unwrap();
    crate::sync_loop::catch_up(inner, &cell).await.unwrap();
    crate::CheckpointInfo {
        keyring_n: n,
        seq: p.seq,
        signed_at_ms: inner.now_ms(),
        objections: 0,
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum History {
    Retained,
    Anchored,
    Expired,
    NeverSent,
    RetiredReplay,
    PartialStale,
    PartialDeviceSeq,
    PriorGap,
    PriorComplete,
    InPrefix,
    InTail,
    AtBoundary,
}

/// Closing before verifying a POST leaves a signed intent on disk.
/// A replacement checkpoint can cover the write before we return.
fn sent_across_checkpoint(history: History, conflicted: bool) {
    let truncated = history != History::Retained;
    let anchored = history == History::Anchored;
    let late = matches!(
        history,
        History::InPrefix | History::InTail | History::AtBoundary
    );
    let partial = matches!(history, History::PartialStale | History::PartialDeviceSeq);
    let prior = matches!(history, History::PriorGap | History::PriorComplete);
    let never = history == History::NeverSent;
    use crate::store::{memory::MemoryStore, table};
    use crate::testing::flows::{open, problem_resp, second_device, server, signed_up};

    let email = "resume@example.org";
    let srv = server();
    let store = MemoryStore::new();
    let a = open(&srv, &store, email, "laptop");
    signed_up(&a);
    let s = block_on(a.create_space("files")).unwrap();
    let id = s.id();
    let put = |space: &crate::Space, path: &str, value| {
        block_on(space.put(path, PutSource::Bytes(vec![value]), PutOptions::default())).unwrap()
    };
    put(&s, "/before", 1);
    block_on(a.flush()).unwrap();
    let c1 = block_on(s.checkpoint_now()).unwrap();
    let b = second_device(&srv, &a, email);
    let remote = block_on(b.space_by_id(id)).unwrap();
    put(&s, "/draft", 2);
    block_on(a.flush()).unwrap();
    block_on(b.flush()).unwrap();
    let position = a.inner.space_cell(&id).unwrap().rec();
    assert_eq!(position.tree_base.unwrap().seq, c1.seq);
    assert!(position.seq > c1.seq);

    put(&s, if never { "/new/draft" } else { "/draft" }, 3);
    srv.set_intercept(|req| {
        (req.method == crate::host::Method::Post && req.url.ends_with("/log"))
            .then(|| problem_resp(fsync_proto::ErrorCode::Unavailable))
    });
    assert!(block_on(s.flush()).is_err());
    srv.set_intercept(|_| None);
    let signed = block_on(crate::outbox::intents(&a.inner, &id))
        .unwrap()
        .remove(0)
        .signed
        .unwrap();
    if conflicted {
        block_on(block_on(remote.node("/draft")).unwrap().unwrap().delete()).unwrap();
        block_on(b.flush()).unwrap();
    }
    let mut delayed = None;
    if matches!(history, History::InPrefix | History::InTail) {
        put(&remote, "/between", 7);
        block_on(b.flush()).unwrap();
    }
    if history == History::InTail {
        delayed = Some(block_on(stage(&b, id)));
    }
    let mut accepted = None;
    if never {
        put(&remote, "/different", 6);
        put(&s, "/new/draft", 8);
        put(&s, "/new/other", 9);
    } else {
        // The peer receives the write but the laptop never sees the reply.
        block_on(
            a.inner
                .api
                .log_append(&id, signed.bytes.0.clone(), None, false, None),
        )
        .unwrap();
        let state = srv.state.borrow();
        let log = &state.spaces[&id].log;
        accepted = Some((log.len() as u64, log.last().unwrap().0));
    }
    put(&s, "/queued", 4);
    drop((s, a));

    block_on(b.flush()).unwrap();
    if anchored {
        block_on(remote.checkpoint_now()).unwrap();
    }
    if matches!(history, History::InPrefix | History::AtBoundary) {
        delayed = Some(block_on(stage(&b, id)));
    }
    put(&remote, "/later", 5);
    block_on(b.flush()).unwrap();
    let c2 = match delayed {
        Some(p) => block_on(publish(&b, id, p)),
        None => block_on(remote.checkpoint_now()).unwrap(),
    };
    let before = srv.log_len(&id);
    srv.truncate(
        &id,
        if truncated {
            c2.seq + 1
        } else {
            position.seq + 1
        },
    );
    let fail = store.clone();
    let inject = std::rc::Rc::new(std::cell::Cell::new(!truncated && !conflicted));
    let once = inject.clone();
    let hide = std::rc::Rc::new(std::cell::Cell::new(partial));
    let hidden = hide.clone();
    srv.set_tamper(move |req, resp| {
        if req.url.contains("/log?after=") && once.replace(false) {
            fail.fail_next_commit();
        }
        if req.url.ends_with("/checkpoints") {
            let mut list: fsync_proto::api::Checkpoints =
                serde_json::from_slice(&resp.body).unwrap();
            if hidden.replace(false) {
                list.checkpoints.clear();
            } else {
                list.checkpoints.retain(|c| c.keyring_n == c2.keyring_n);
            }
            resp.body = serde_json::to_vec(&list).unwrap();
        }
    });
    let a = open(&srv, &store, email, "laptop");
    let cell = a.inner.space_cell(&id).unwrap();
    if inject.get() {
        assert!(matches!(
            block_on(crate::sync_loop::catch_up(&a.inner, &cell)),
            Err(Error::Store(_))
        ));
        assert!(!inject.get());
        assert_eq!(cell.rec().seq, position.seq);
        assert_eq!(block_on(a.pending_writes()).unwrap()[0].1.state, "sent");
        assert_eq!(
            block_on(a.inner.db.scan_prefix(table::OWN_BATCH, &id.0))
                .unwrap()
                .len(),
            1
        );
    }
    if late {
        // Stop after the tree is committed but before reading the tail.
        srv.set_intercept(|req| {
            req.url
                .contains("/log?after=")
                .then(|| problem_resp(fsync_proto::ErrorCode::Unavailable))
        });
        assert!(block_on(crate::sync_loop::catch_up(&a.inner, &cell)).is_err());
        assert_eq!(cell.rec().seq, c2.seq);
        assert_eq!(cell.rec().base_seq, c2.seq);
        assert_eq!(block_on(a.pending_writes()).unwrap()[0].1.state, "sent");
        srv.set_intercept(|_| None);
    } else if prior {
        // Reconstruct the old client's on-disk state. It installed the newer
        // tree but did not process the write, even when the log was available.
        use crate::store::{own_batch_key, seq_key};
        let key = own_batch_key(&id, signed.device_seq);
        let saved = block_on(a.inner.db.get(table::OWN_BATCH, &key))
            .unwrap()
            .unwrap();
        let mut hide = crate::host::WriteBatch::default();
        hide.delete(table::OWN_BATCH, key.clone());
        block_on(a.inner.db.commit(hide)).unwrap();
        block_on(crate::sync_loop::catch_up(&a.inner, &cell)).unwrap();
        let mut restore = crate::host::WriteBatch::default();
        restore.put(table::OWN_BATCH, key, saved);
        if history == History::PriorComplete {
            let (seq, head) = accepted.unwrap();
            restore.put(table::LOG_HEAD, seq_key(&id, seq), head.0.to_vec());
        }
        block_on(a.inner.db.commit(restore)).unwrap();
        assert_eq!(cell.rec().base_seq, c2.seq);
    } else if history == History::RetiredReplay || partial {
        // A worker can retry before its first pull. The server has already
        // deleted the old replay row and rejected the old keyring length.
        let once = std::rc::Rc::new(std::cell::Cell::new(true));
        let next = once.clone();
        srv.set_intercept(move |req| {
            (req.method == crate::host::Method::Post
                && req.url.ends_with("/log")
                && next.replace(false))
            .then(|| {
                if history == History::PartialDeviceSeq {
                    let mut resp = problem_resp(fsync_proto::ErrorCode::BadDeviceSeq);
                    let mut problem: fsync_proto::Problem =
                        serde_json::from_slice(&resp.body).unwrap();
                    problem.seq = Some(signed.device_seq);
                    resp.body = serde_json::to_vec(&problem).unwrap();
                    resp
                } else {
                    problem_resp(fsync_proto::ErrorCode::StaleKeyring)
                }
            })
        });
        let pass = block_on(crate::outbox::flush_space(
            &a.inner,
            &cell,
            &mut crate::retry::Backoff::new(),
        ))
        .unwrap();
        assert!(!once.get());
        srv.set_intercept(|_| None);
        if partial {
            assert!(!hide.get());
            assert!(matches!(pass, crate::outbox::Flushed::RetryAfter(_)));
            let row = block_on(crate::outbox::intents(&a.inner, &id))
                .unwrap()
                .remove(0);
            assert!(row.signed.as_ref() == Some(&signed));
            assert_eq!(cell.rec().seq, position.seq);
        }
    } else {
        block_on(crate::sync_loop::catch_up(&a.inner, &cell)).unwrap();
    }
    // Shutdown between installing the base and retrying the sent write.
    drop((a, cell));
    let a = open(&srv, &store, email, "laptop");
    let cell = a.inner.space_cell(&id).unwrap();
    block_on(a.flush()).unwrap();
    assert_eq!(cell.rec().tree_base.unwrap().seq, c2.seq);
    assert!(
        block_on(a.inner.db.scan_prefix(table::OWN_BATCH, &id.0))
            .unwrap()
            .is_empty()
    );
    block_on(a.flush()).unwrap();
    block_on(b.flush()).unwrap();
    assert_eq!(srv.log_len(&id), before + 1);
    let queued = block_on(remote.node("/queued")).unwrap().unwrap();
    assert_eq!(block_on(queued.read_all()).unwrap(), [4]);
    drop((cell, a));

    let a = open(&srv, &store, email, "laptop");
    let rows = block_on(a.pending_writes()).unwrap();
    let expired = truncated
        && (!anchored || conflicted)
        && !matches!(
            history,
            History::PriorComplete | History::InTail | History::AtBoundary
        );
    if conflicted || expired {
        assert_eq!(rows.len(), if never { 3 } else { 1 });
        for (_, row) in &rows {
            // These are the two fields an old client checks before retry.
            let raw: crate::store::Intent = block_on(
                a.inner
                    .db
                    .get_rec(table::OUTBOX, &crate::store::outbox_key(&id, row.intent)),
            )
            .unwrap()
            .unwrap();
            assert!(raw.signed.is_none());
            assert_eq!(raw.blocked.as_deref(), Some("write_conflict"));
        }
        if never {
            for ((_, row), byte) in rows[1..].iter().zip([8, 9]) {
                assert!(row.recovery_only);
                assert_eq!(
                    row.blocked.as_ref().unwrap().as_str(),
                    "dependency_unavailable"
                );
                assert_eq!(
                    block_on(a.export_pending_files(id, row.intent)).unwrap()[0].1,
                    [byte]
                );
                block_on(a.discard_pending_write(id, row.intent)).unwrap();
            }
        }
        let reason = if expired {
            crate::outbox::CONFIRMATION_EXPIRED
        } else {
            crate::outbox::WRITE_CONFLICT
        };
        assert_eq!(rows[0].1.blocked.as_ref().unwrap().as_str(), reason);
        let row = &rows[0].1;
        assert!(row.recovery_only);
        block_on(a.retry_blocked()).unwrap();
        block_on(a.flush()).unwrap();
        assert_eq!(
            block_on(a.export_pending_files(id, row.intent)).unwrap()[0].1,
            [3]
        );
        assert_eq!(srv.log_len(&id), before + 1);
        let archive = crate::store::archived_signature_key(&id, row.intent);
        assert_eq!(
            block_on(a.inner.db.get(table::META, &archive))
                .unwrap()
                .is_some(),
            expired
        );
        block_on(a.discard_pending_write(id, row.intent)).unwrap();
        assert!(
            block_on(a.inner.db.get(table::META, &archive))
                .unwrap()
                .is_none()
        );
        let s = block_on(a.space_by_id(id)).unwrap();
        put(&s, "/after-discard", 7);
        block_on(a.flush()).unwrap();
        assert_eq!(srv.log_len(&id), before + 2);
        assert!(block_on(a.pending_writes()).unwrap().is_empty());
    } else {
        assert!(rows.is_empty());
        assert!(
            block_on(a.inner.db.scan_prefix(table::PENDING_OBJ, &id.0))
                .unwrap()
                .is_empty()
        );
        let s = block_on(a.space_by_id(id)).unwrap();
        let draft = block_on(s.node("/draft")).unwrap().unwrap();
        assert_eq!(block_on(draft.read_all()).unwrap(), [3]);
    }
}

#[test]
fn released_base_settles_skipped_own_upload() {
    for conflicted in [false, true] {
        sent_across_checkpoint(History::Retained, conflicted);
    }
}

#[test]
fn truncated_log_does_not_duplicate_an_upload() {
    for conflicted in [false, true] {
        sent_across_checkpoint(History::Anchored, conflicted);
        sent_across_checkpoint(History::Expired, conflicted);
    }
}

#[test]
fn truncated_log_with_no_delivery_or_retired_replay_still_accepts_new_writes() {
    sent_across_checkpoint(History::NeverSent, false);
    sent_across_checkpoint(History::RetiredReplay, false);
}

#[test]
fn a_partial_pull_does_not_release_a_sent_slot() {
    sent_across_checkpoint(History::PartialStale, false);
    sent_across_checkpoint(History::PartialDeviceSeq, false);
}

#[test]
fn earlier_client_already_installed_the_newer_checkpoint() {
    sent_across_checkpoint(History::PriorGap, false);
    sent_across_checkpoint(History::PriorComplete, false);
}

#[test]
fn restart_after_install_before_the_publishing_anchor() {
    sent_across_checkpoint(History::InPrefix, false);
    sent_across_checkpoint(History::InTail, false);
    sent_across_checkpoint(History::AtBoundary, false);
}
