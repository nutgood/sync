//! Recovery across a checkpoint upgrade, including process restarts.

use crate::store::{SignedBatch, memory::MemoryStore, table};
use crate::testing::fake::FakeServer;
use crate::testing::flows::{open, problem_resp, second_device, server, signed_up};
use crate::{Error, PutOptions, PutSource};
use fsync_proto::ids::{Head, SpaceId};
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
    ParentDiscarded,
    Orphan,
    LaterEdit,
    RetiredReplay,
    PartialStale,
    PartialDeviceSeq,
    PriorGap,
    PriorComplete,
    InPrefix,
    InTail,
    AtBoundary,
}

const EMAIL: &str = "resume@example.org";

fn put(space: &crate::Space, path: &str, value: u8) {
    block_on(space.put(path, PutSource::Bytes(vec![value]), PutOptions::default())).unwrap();
}

struct Trial {
    history: History,
    conflicted: bool,
    srv: FakeServer,
    store: MemoryStore,
    peer: crate::Sync,
    id: SpaceId,
    previous: u64,
    checkpoint: crate::CheckpointInfo,
    accepted: Option<(u64, Head)>,
    intent: u64,
    signed: SignedBatch,
    before: usize,
}

impl Trial {
    fn open(&self) -> crate::Sync {
        open(&self.srv, &self.store, EMAIL, "laptop")
    }

    /// The laptop closes before verifying its POST. Create a second
    /// checkpoint and let the server release the first base.
    fn start(history: History, conflicted: bool) -> Self {
        let never = matches!(history, History::NeverSent | History::ParentDiscarded);
        let srv = server();
        let store = MemoryStore::new();
        let a = open(&srv, &store, EMAIL, "laptop");
        signed_up(&a);
        let s = block_on(a.create_space("files")).unwrap();
        let id = s.id();
        put(&s, "/before", 1);
        block_on(a.flush()).unwrap();
        let c1 = block_on(s.checkpoint_now()).unwrap();
        let b = second_device(&srv, &a, EMAIL);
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
        let sent = block_on(crate::outbox::intents(&a.inner, &id))
            .unwrap()
            .remove(0);
        let signed = sent.signed.unwrap();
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
        } else if history == History::LaterEdit {
            put(&remote, "/different", 6);
            put(&s, "/draft", 8);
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
        if history == History::Orphan {
            // Model an older profile with a stale own-batch pointer. Keep the
            // signed log entry and its device counter but drop the local job.
            let mut stale = crate::host::WriteBatch::default();
            stale.delete(table::OUTBOX, crate::store::outbox_key(&id, sent.id));
            for m in sent.uploads {
                stale.delete(table::PENDING_OBJ, crate::store::pending_obj_key(&id, &m));
            }
            block_on(a.inner.db.commit(stale)).unwrap();
        }
        put(&s, "/queued", 4);
        drop((s, a));

        block_on(b.flush()).unwrap();
        if history == History::Anchored {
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
        let truncated = !matches!(history, History::Retained | History::Orphan);
        let before = srv.log_len(&id);
        srv.truncate(
            &id,
            if truncated {
                c2.seq + 1
            } else {
                position.seq + 1
            },
        );
        Self {
            history,
            conflicted,
            srv,
            store,
            peer: b,
            id,
            previous: position.seq,
            checkpoint: c2,
            accepted,
            intent: sent.id,
            signed,
            before,
        }
    }

    /// Model the state on the first reconnect. Stop after installing
    /// the new base or after the first retry to exercise crash recovery.
    fn reconnect(&self) {
        let (srv, id, history) = (&self.srv, self.id, self.history);
        let keyring_n = self.checkpoint.keyring_n;
        let slot = self.signed.device_seq;
        let partial = matches!(history, History::PartialStale | History::PartialDeviceSeq);
        let fail = self.store.clone();
        let inject = std::rc::Rc::new(std::cell::Cell::new(
            history == History::Retained && !self.conflicted,
        ));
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
                    list.checkpoints.retain(|c| c.keyring_n == keyring_n);
                }
                resp.body = serde_json::to_vec(&list).unwrap();
            }
        });
        let a = self.open();
        let cell = a.inner.space_cell(&id).unwrap();
        if inject.get() {
            assert!(matches!(
                block_on(crate::sync_loop::catch_up(&a.inner, &cell)),
                Err(Error::Store(_))
            ));
            assert!(!inject.get());
            assert_eq!(cell.rec().seq, self.previous);
            assert_eq!(block_on(a.pending_writes()).unwrap()[0].1.state, "sent");
            assert_eq!(
                block_on(a.inner.db.scan_prefix(table::OWN_BATCH, &id.0))
                    .unwrap()
                    .len(),
                1
            );
        }
        if matches!(
            history,
            History::InPrefix | History::InTail | History::AtBoundary
        ) {
            // Stop after the tree is committed but before reading the tail.
            srv.set_intercept(|req| {
                req.url
                    .contains("/log?after=")
                    .then(|| problem_resp(fsync_proto::ErrorCode::Unavailable))
            });
            assert!(block_on(crate::sync_loop::catch_up(&a.inner, &cell)).is_err());
            assert_eq!(cell.rec().seq, self.checkpoint.seq);
            assert_eq!(cell.rec().base_seq, self.checkpoint.seq);
            assert_eq!(block_on(a.pending_writes()).unwrap()[0].1.state, "sent");
            srv.set_intercept(|_| None);
        } else if matches!(history, History::PriorGap | History::PriorComplete) {
            // Reconstruct the old client's on-disk state. It installed the newer
            // tree but did not process the write, even when the log was available.
            use crate::store::{own_batch_key, seq_key};
            let key = own_batch_key(&id, slot);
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
                let (seq, head) = self.accepted.unwrap();
                restore.put(table::LOG_HEAD, seq_key(&id, seq), head.0.to_vec());
            }
            block_on(a.inner.db.commit(restore)).unwrap();
            assert_eq!(cell.rec().base_seq, self.checkpoint.seq);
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
                        problem.seq = Some(slot);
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
                assert!(row.signed.as_ref() == Some(&self.signed));
                assert_eq!(cell.rec().seq, self.previous);
            }
        } else {
            block_on(crate::sync_loop::catch_up(&a.inner, &cell)).unwrap();
        }
        if history == History::ParentDiscarded {
            // Discard the missing creator before the worker validates its
            // dependents. A second restart must not stall /queued.
            block_on(a.discard_pending_write(id, self.intent)).unwrap();
        }
    }

    /// Restart and require every independent write exactly once.
    fn resume(&self) -> usize {
        let (id, history) = (self.id, self.history);
        let a = self.open();
        let cell = a.inner.space_cell(&id).unwrap();
        block_on(a.flush()).unwrap();
        assert_eq!(cell.rec().tree_base.unwrap().seq, self.checkpoint.seq);
        assert!(
            block_on(a.inner.db.scan_prefix(table::OWN_BATCH, &id.0))
                .unwrap()
                .is_empty()
        );
        block_on(a.flush()).unwrap();
        block_on(self.peer.flush()).unwrap();
        let remote = block_on(self.peer.space_by_id(id)).unwrap();
        let expected = self.before + 1 + usize::from(history == History::LaterEdit);
        assert_eq!(self.srv.log_len(&id), expected);
        if history == History::LaterEdit {
            let draft = block_on(remote.node("/draft")).unwrap().unwrap();
            assert_eq!(block_on(draft.read_all()).unwrap(), [8]);
            assert_eq!(block_on(draft.conflicts()).unwrap().len(), 2);
        }
        let queued = block_on(remote.node("/queued")).unwrap().unwrap();
        assert_eq!(block_on(queued.read_all()).unwrap(), [4]);
        expected
    }

    /// Reopen once more before comparing the durable queue and exports.
    fn verify(&self, expected: usize) {
        let (id, history) = (self.id, self.history);
        let never = matches!(history, History::NeverSent | History::ParentDiscarded);
        let a = self.open();
        let rows = block_on(a.pending_writes()).unwrap();
        let expired = match history {
            History::Retained
            | History::Orphan
            | History::PriorComplete
            | History::InTail
            | History::AtBoundary => false,
            History::Anchored => self.conflicted,
            _ => true,
        };
        if self.conflicted || expired {
            let discarded = history == History::ParentDiscarded;
            assert_eq!(
                rows.len(),
                if never { 3 - usize::from(discarded) } else { 1 }
            );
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
                for ((_, row), byte) in rows[usize::from(!discarded)..].iter().zip([8, 9]) {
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
            if discarded {
                assert!(block_on(a.pending_writes()).unwrap().is_empty());
                return;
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
            assert_eq!(self.srv.log_len(&id), expected);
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
            assert_eq!(self.srv.log_len(&id), expected + 1);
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
}

fn sent_across_checkpoint(history: History, conflicted: bool) {
    let trial = Trial::start(history, conflicted);
    trial.reconnect();
    let expected = trial.resume();
    trial.verify(expected);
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

#[test]
fn discarding_a_parent_before_its_dependents_does_not_hold_up_later_writes() {
    sent_across_checkpoint(History::ParentDiscarded, false);
}

#[test]
fn dangling_own_pointer_does_not_prevent_retained_log_replay() {
    sent_across_checkpoint(History::Orphan, false);
}

#[test]
fn a_later_save_of_an_existing_file_survives_an_expired_parent_version() {
    sent_across_checkpoint(History::LaterEdit, false);
}

#[test]
fn keeping_a_recovery_copy_publishes_it_independently_of_the_expired_upload() {
    let trial = Trial::start(History::LaterEdit, false);
    trial.reconnect();
    let before = trial.resume();
    block_on(async {
        let id = trial.id;
        let client = trial.open();
        let space = client.space_by_id(id).await.unwrap();
        let file = space.node("/draft").await.unwrap().unwrap();
        let local = file
            .versions()
            .await
            .unwrap()
            .into_iter()
            .find(|v| v.seq.is_none())
            .unwrap();
        assert!(!local.is_head);
        assert_eq!(
            file.at(local.id).await.unwrap().read_all().await.unwrap(),
            [3]
        );
        let restored = file.restore(local.id).await.unwrap();
        // The old job can be discarded, even before the new one is sent.
        let pending = client.pending_writes().await.unwrap();
        assert_eq!(pending.len(), 2);
        assert!(pending[0].1.recovery_only);
        assert_eq!(pending[1].1.staged_files, 1);
        client
            .discard_pending_write(id, trial.intent)
            .await
            .unwrap();
        drop((client, space, file));
        let reopened = trial.open();
        reopened.flush().await.unwrap();
        assert!(reopened.pending_writes().await.unwrap().is_empty());
        assert_eq!(trial.srv.log_len(&id), before + 1);
        trial.peer.flush().await.unwrap();
        let remote = trial
            .peer
            .space_by_id(id)
            .await
            .unwrap()
            .node("/draft")
            .await
            .unwrap()
            .unwrap();
        let versions = remote.conflicts().await.unwrap();
        assert_eq!(versions.len(), 1);
        assert_eq!(versions[0].id, restored);
        assert_eq!(versions[0].parents.len(), 2);
        assert_eq!(remote.read_all().await.unwrap(), [3]);
    });
}
