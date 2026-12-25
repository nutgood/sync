//! A temporary failure of a SUBSCRIBE may cover a thousand spaces. Retry the
//! message on its original connection without polling every log over HTTP.

use super::*;
use fsync_proto::Problem;
use fsync_proto::realtime::{Subscribe, SubscribeSpace};

struct Batch {
    ids: Vec<SpaceId>,
    retry: Retry,
}

#[derive(Clone, Default)]
struct Retry {
    backoff: Backoff,
    unnamed_internal: bool,
}

#[derive(Default)]
pub(super) struct Subscriptions {
    sent: BTreeMap<u64, Batch>,
    // Break ties by request id, then first/second half. A slot stays
    // reserved while deferred, so a follow cannot duplicate it.
    waiting: BTreeMap<(u64, u64, bool), Batch>,
    next_retry: u64,
}

impl Subscriptions {
    pub(super) async fn add(&mut self, rt: &RtConn, cells: &[Rc<SpaceCell>]) -> Result<(), Error> {
        for chunk in cells.chunks(SUBSCRIBE_PER_MESSAGE) {
            self.send(rt, chunk, Retry::default()).await?;
        }
        Ok(())
    }

    async fn send(
        &mut self,
        rt: &RtConn,
        cells: &[Rc<SpaceCell>],
        retry: Retry,
    ) -> Result<(), Error> {
        let spaces = cells
            .iter()
            .map(|c| {
                let r = c.rec.borrow();
                SubscribeSpace {
                    space_id: c.id,
                    seq: r.seq,
                    keyring_n: r.keyring_n.max(0) as u32,
                }
            })
            .collect();
        let id = rt.next_id();
        rt.send(&Message::new(id, Frame::Subscribe(Subscribe { spaces })))
            .await?;
        self.sent.insert(
            id,
            Batch {
                ids: cells.iter().map(|c| c.id).collect(),
                retry,
            },
        );
        Ok(())
    }

    pub(super) fn ack(&mut self, id: u64) -> Option<Vec<SpaceId>> {
        self.sent.remove(&id).map(|b| b.ids)
    }

    /// Return only messages that need per-space reconciliation. Rate limits
    /// and temporary service failures leave the verified positions intact.
    pub(super) fn reject(&mut self, id: u64, problem: &Problem, now: u64) -> Option<Vec<SpaceId>> {
        let mut batch = self.sent.remove(&id)?;
        if !matches!(
            problem.code,
            ErrorCode::Unavailable | ErrorCode::RateLimited | ErrorCode::Internal
        ) {
            return Some(batch.ids);
        }
        let hinted = problem.retry_after.unwrap_or(0).saturating_mul(1000);
        let delay = hinted.max(batch.retry.backoff.next_delay());
        let due = now.saturating_add(delay);
        let named = problem
            .space_id
            .and_then(|space| batch.ids.iter().position(|s| *s == space));
        let anonymous = named.is_none() && problem.code == ErrorCode::Internal;
        let bisect = anonymous && batch.retry.unnamed_internal;
        batch.retry.unnamed_internal = anonymous;
        // A persistent error in one log must not silence the rest of a
        // shared request. Isolate a named space immediately. Bisect only
        // repeated unattributed internal errors, never a general overload.
        let separate = if batch.ids.len() <= 1 {
            None
        } else if let Some(i) = named {
            Some(vec![batch.ids.remove(i)])
        } else if bisect {
            Some(batch.ids.split_off(batch.ids.len() / 2))
        } else {
            None
        };
        let named_split = named.is_some() && separate.is_some();
        if let Some(ids) = separate {
            self.waiting.insert(
                (due, id, true),
                Batch {
                    ids,
                    retry: batch.retry.clone(),
                },
            );
        }
        // Removing a specific bad space is progress. Consecutive named
        // failures must not make unrelated spaces inherit a long backoff.
        let next = if named_split {
            batch.retry.backoff.reset();
            now.saturating_add(hinted)
        } else {
            due
        };
        self.waiting.insert((next, id, false), batch);
        None
    }

    pub(super) fn deadline(&self) -> Option<u64> {
        self.waiting
            .first_key_value()
            .map(|(&(at, _, _), _)| at.max(self.next_retry))
    }

    pub(super) async fn retry_due(
        &mut self,
        inner: &Inner,
        rt: &RtConn,
        reserved: &mut BTreeSet<SpaceId>,
        now: u64,
    ) -> Result<(), Error> {
        while self.deadline().is_some_and(|at| at <= now) {
            let (_, batch) = self.waiting.pop_first().unwrap();
            // The outbox can make progress during the wait. Read the latest
            // verified positions and omit spaces we no longer follow.
            let cells: Vec<_> = batch
                .ids
                .into_iter()
                .filter_map(|id| {
                    let cell = inner
                        .space_cell(&id)
                        .filter(|c| c.rec.borrow().followed && !c.is_faulted());
                    if cell.is_none() {
                        reserved.remove(&id);
                    }
                    cell
                })
                .collect();
            if !cells.is_empty() {
                self.send(rt, &cells, batch.retry).await?;
                // Limit retries to ten per second on a connection, even
                // after bisection or a browser resuming from a long sleep.
                self.next_retry = now.saturating_add(100);
                break;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::objects::tests::setup;
    use fsync_proto::ids::NodeId;
    use pollster::block_on;

    #[test]
    fn a_named_failure_leaves_other_spaces_live_and_respects_retry_after() {
        let (server, sync, first) = setup("split@drive.invalid");
        server.enable_realtime();
        block_on(async {
            let other = sync.create_space("second").await.unwrap();
            sync.flush().await.unwrap();
            let inner = &sync.inner;
            let rt = connect(inner).await.unwrap().unwrap().rt;
            let mut pending = Subscriptions::default();
            let mut reserved = BTreeSet::from([first.id(), other.id()]);
            let mut failure = Problem::new(ErrorCode::Internal, "bad row");
            failure.space_id = Some(first.id());
            failure.retry_after = Some(2);
            server
                .state
                .borrow_mut()
                .reject_subscriptions
                .push_back(failure.clone());
            pending.add(&rt, &followed(inner)).await.unwrap();
            let msg = rt.recv().await.unwrap().unwrap();
            let Frame::Reject(problem) = msg.frame else {
                panic!("expected REJECT")
            };
            assert!(pending.reject(msg.id, &problem, 0).is_none());
            assert_eq!(pending.deadline(), Some(2000));
            pending
                .retry_due(inner, &rt, &mut reserved, 2000)
                .await
                .unwrap();
            let ack = rt.recv().await.unwrap().unwrap();
            assert!(matches!(ack.frame, Frame::Ack(_)));
            assert_eq!(pending.ack(ack.id), Some(vec![other.id()]));
            assert_eq!(pending.deadline(), Some(2100));
            server
                .state
                .borrow_mut()
                .reject_subscriptions
                .push_back(failure);
            pending
                .retry_due(inner, &rt, &mut reserved, 2100)
                .await
                .unwrap();
            let failed = rt.recv().await.unwrap().unwrap();
            let Frame::Reject(problem) = failed.frame else {
                panic!("expected REJECT")
            };
            assert!(pending.reject(failed.id, &problem, 2100).is_none());
            assert_eq!(pending.deadline(), Some(4100));
            let state = server.state.borrow();
            assert_eq!(state.subscriptions.len(), 3);
            assert_eq!(state.subscriptions[2].2.len(), 1);
            assert_eq!(state.subscriptions[2].2[0].space_id, first.id());
        });
    }

    #[test]
    fn named_failures_reset_the_remaining_batch_but_keep_the_retry_hint() {
        let mut pending = Subscriptions::default();
        let ids = (0..20u128)
            .map(|n| SpaceId(n.to_be_bytes()))
            .collect::<Vec<_>>();
        let mut batch = Batch {
            ids: ids.clone(),
            retry: Retry::default(),
        };
        let mut now = 0;
        for id in 1..=12 {
            let mut problem = Problem::new(ErrorCode::Internal, "missing log");
            problem.space_id = Some(batch.ids[0]);
            let hint = if id == 6 { 60 } else { 0 };
            problem.retry_after = Some(hint);
            pending.sent.insert(id, batch);
            assert!(pending.reject(id, &problem, now).is_none());
            now += hint * 1000;
            batch = pending.waiting.remove(&(now, id, false)).unwrap();
            assert_eq!(batch.ids, ids[id as usize..]);
            now += 100;
        }
        assert_eq!(pending.waiting.len(), 12);
        assert!(pending.waiting.values().all(|b| b.ids.len() == 1));
    }

    #[test]
    fn only_repeated_unnamed_internal_errors_bisect_the_request() {
        let ids = (0..1000)
            .map(|n: u128| SpaceId(n.to_be_bytes()))
            .collect::<Vec<_>>();
        let mut pending = Subscriptions::default();
        pending.sent.insert(
            1,
            Batch {
                ids: ids.clone(),
                retry: Retry::default(),
            },
        );
        let mut now = 0;
        for (id, code) in [
            (1, ErrorCode::Internal),
            (2, ErrorCode::Unavailable),
            (3, ErrorCode::RateLimited),
            (4, ErrorCode::Internal),
        ] {
            assert!(
                pending
                    .reject(id, &Problem::new(code, "busy"), now)
                    .is_none()
            );
            assert_eq!(pending.waiting.len(), 1);
            let ((due, ..), batch) = pending.waiting.pop_first().unwrap();
            assert!(due > now);
            now = due;
            assert_eq!(batch.ids, ids);
            pending.sent.insert(id + 1, batch);
        }
        let mut problem = Problem::new(ErrorCode::Internal, "unknown");
        problem.retry_after = Some(60);
        assert!(pending.reject(5, &problem, now).is_none());
        assert_eq!(pending.waiting.len(), 2);
        let due = now + 60_000;
        assert_eq!(pending.waiting[&(due, 5, false)].ids, ids[..500]);
        assert_eq!(pending.waiting[&(due, 5, true)].ids, ids[500..]);
        for (id, half) in [6, 7].into_iter().zip(ids.chunks(500)) {
            let (_, batch) = pending.waiting.pop_first().unwrap();
            pending.sent.insert(id, batch);
            let rejected = Problem::new(ErrorCode::SeqTruncated, "truncated");
            assert_eq!(pending.reject(id, &rejected, due).unwrap(), half);
        }
        assert_eq!(pending.deadline(), None);
    }

    #[test]
    fn deferred_request_uses_current_positions_and_frees_dropped_slots() {
        let (server, sync, first) = setup("positions@drive.invalid");
        server.enable_realtime();
        block_on(async {
            let other = sync.create_space("second").await.unwrap();
            sync.flush().await.unwrap();
            let inner = &sync.inner;
            let rt = connect(inner).await.unwrap().unwrap().rt;
            let mut pending = Subscriptions::default();
            let mut reserved = BTreeSet::from([first.id(), other.id()]);
            let mut busy = Problem::new(ErrorCode::Unavailable, "busy");
            busy.retry_after = Some(2);
            server
                .state
                .borrow_mut()
                .reject_subscriptions
                .push_back(busy);
            pending.add(&rt, &followed(inner)).await.unwrap();
            let msg = rt.recv().await.unwrap().unwrap();
            let Frame::Reject(problem) = msg.frame else {
                panic!("expected REJECT")
            };
            let now = inner.now_ms();
            assert!(pending.reject(msg.id, &problem, now).is_none());
            assert_eq!(pending.deadline(), Some(now + 2000));
            let mut tx = first.tx();
            tx.meta_set(NodeId([0; 16]), "changed", crate::MetaValue::Bool(true));
            tx.commit().await.unwrap();
            sync.flush().await.unwrap();
            inner
                .space_cell(&other.id())
                .unwrap()
                .rec
                .borrow_mut()
                .followed = false;
            pending
                .retry_due(inner, &rt, &mut reserved, now + 1999)
                .await
                .unwrap();
            assert_eq!(server.state.borrow().subscriptions.len(), 1);
            pending
                .retry_due(inner, &rt, &mut reserved, now + 2000)
                .await
                .unwrap();
            let ack = rt.recv().await.unwrap().unwrap();
            assert!(matches!(ack.frame, Frame::Ack(_)));
            assert_eq!(pending.ack(ack.id), Some(vec![first.id()]));
            assert_eq!(pending.deadline(), None);
            assert_eq!(reserved, BTreeSet::from([first.id()]));
            let state = server.state.borrow();
            let attempts = &state.subscriptions;
            assert_eq!(attempts.len(), 2);
            assert_eq!(attempts[1].2.len(), 1);
            assert_eq!(attempts[1].2[0].seq, 2);
        });
    }
}
