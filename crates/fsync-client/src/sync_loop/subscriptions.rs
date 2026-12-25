//! A temporary failure of a SUBSCRIBE may cover a thousand spaces. Retry the
//! message on its original connection without polling every log over HTTP.

use super::*;
use fsync_proto::Problem;
use fsync_proto::realtime::{Subscribe, SubscribeSpace};

struct Batch {
    ids: Vec<SpaceId>,
    backoff: Backoff,
}

#[derive(Default)]
pub(super) struct Subscriptions {
    sent: BTreeMap<u64, Batch>,
    // Order ties by the original request id. A slot stays reserved while a
    // batch is deferred, so a follow notification cannot duplicate it.
    waiting: BTreeMap<(u64, u64), Batch>,
}

impl Subscriptions {
    pub(super) async fn add(&mut self, rt: &RtConn, cells: &[Rc<SpaceCell>]) -> Result<(), Error> {
        for chunk in cells.chunks(SUBSCRIBE_PER_MESSAGE) {
            self.send(rt, chunk, Backoff::new()).await?;
        }
        Ok(())
    }

    async fn send(
        &mut self,
        rt: &RtConn,
        cells: &[Rc<SpaceCell>],
        backoff: Backoff,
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
                backoff,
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
        let delay = hinted.max(batch.backoff.next_delay());
        self.waiting.insert((now.saturating_add(delay), id), batch);
        None
    }

    pub(super) fn deadline(&self) -> Option<u64> {
        self.waiting.first_key_value().map(|(&(at, _), _)| at)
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
                self.send(rt, &cells, batch.backoff).await?;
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
