use pollster::block_on;

use super::*;
use crate::objects::tests::setup;
use crate::testing::flows::second_device;
use fsync_proto::op::{OpKind, PayloadBody, PayloadHeader};
use fsync_tree::ROOT;

const USER: &str = "sara@example.org";

fn active(first: &Space, second: &Space) {
    for space in [first, second] {
        space.inner.live.subscribed(vec![space.id()]);
    }
}

async fn pop(space: &Space, data: &[u8]) -> Live {
    assert!(space.set_presence(ROOT, Some(data.to_vec())).await.unwrap());
    space.inner.live.next(&space.inner).unwrap()
}

async fn deliver(space: &Space, frame: &Live) {
    space
        .inner
        .live
        .receive(&space.inner, frame.clone())
        .await
        .unwrap();
}

#[test]
fn live_frames_are_authenticated_scoped_and_replay_checked() {
    let (srv, sync, origin) = setup(USER);
    let guest = second_device(&srv, &sync, USER);
    block_on(async {
        let remote = guest.space_by_id(origin.id()).await.unwrap();
        assert!(!origin.set_presence(ROOT, Some(vec![1])).await.unwrap());
        active(&origin, &remote);
        let one = pop(&origin, b"a").await;
        let mut bad = one.clone();
        bad.ct.0[1] ^= 1;
        deliver(&remote, &bad).await;
        assert!(remote.presence(ROOT).unwrap().is_empty());
        assert_eq!(
            sequence(
                &guest.inner,
                table::LIVE_COUNTER,
                origin.id(),
                one.device_id
            )
            .await
            .unwrap(),
            0
        );
        deliver(&remote, &one).await;
        assert_eq!(remote.presence(ROOT).unwrap()[0].data, b"a");
        assert!(remote.presence(NodeId([9; 16])).unwrap().is_empty());
        srv.clock.advance(INTERVAL_MS);
        let two = pop(&origin, b"b").await;
        assert_eq!(two.counter, one.counter + 1);
        deliver(&remote, &two).await;
        deliver(&remote, &one).await;
        assert_eq!(remote.presence(ROOT).unwrap()[0].data, b"b");
        guest.inner.live.disconnect(&guest.inner);
        guest.inner.live.guard.replace(ReplayGuard::new());
        active(&origin, &remote);
        deliver(&remote, &two).await;
        assert!(remote.presence(ROOT).unwrap().is_empty());
        srv.clock.advance(INTERVAL_MS);
        let three = pop(&origin, b"").await;
        deliver(&remote, &three).await;
        assert_eq!(remote.presence(ROOT).unwrap()[0].data, b"");
        srv.clock.advance(PRESENCE_MS - 1);
        assert_eq!(remote.presence(ROOT).unwrap().len(), 1);
        srv.clock.advance(1);
        assert!(remote.presence(ROOT).unwrap().is_empty());
        deliver(&remote, &three).await;
        assert!(remote.presence(ROOT).unwrap().is_empty());
    });
}

#[test]
fn live_queue_bounds_coalescing_and_close() {
    let (srv, _sync, space) = setup(USER);
    block_on(async {
        let inner = &space.inner;
        inner.live.subscribed(vec![space.id()]);
        assert!(
            space
                .set_presence(ROOT, Some(vec![0; MAX_PRESENCE_BYTES + 1]))
                .await
                .is_err()
        );
        for i in 0..MAX_QUEUE {
            let id = NodeId([i as u8; 16]);
            assert!(space.set_presence(id, Some(vec![i as u8])).await.unwrap());
        }
        assert_eq!(inner.live.outgoing.borrow().len(), MAX_QUEUE);
        assert!(
            !space
                .set_presence(NodeId([255; 16]), Some(vec![]))
                .await
                .unwrap()
        );
        assert!(space.set_presence(ROOT, None).await.unwrap());
        assert_eq!(inner.live.outgoing.borrow().len(), MAX_QUEUE);
        let first = inner.live.next(inner).unwrap();
        assert_eq!(first.counter, 2);
        assert!(inner.live.next(inner).is_none());
        srv.clock.advance(PRESENCE_MS);
        assert!(inner.live.next(inner).is_none());
        assert_eq!(inner.live.outgoing.borrow().len(), 0);
        assert!(space.set_presence(ROOT, Some(vec![1])).await.unwrap());
        inner.live.disconnect(inner);
        assert!(inner.live.next(inner).is_none());
        assert!(!space.set_presence(ROOT, None).await.unwrap());
    });
}

#[test]
fn document_ops_are_checked_and_expire_without_becoming_durable() {
    let (srv, sync, origin) = setup(USER);
    let guest = second_device(&srv, &sync, USER);
    block_on(async {
        let remote = guest.space_by_id(origin.id()).await.unwrap();
        active(&origin, &remote);
        let mut events = guest.events();
        let data = PayloadBody::Doc(Bytes(vec![1, 2, 3]));
        let mut h = PayloadHeader::tree(OpKind::Doc);
        assert!(origin.live_op(&h, &data).is_err());
        h.doc_id = Some(ROOT);
        h.engine = fsync_proto::op::DOC_ENGINE.into();
        h.engine_version = 2;
        assert!(origin.live_op(&h, &data).is_err());
        h.engine_version = 1;
        let op = origin.live_op(&h, &data).unwrap();
        let mut ops = LiveOps {
            ops: vec![op],
            until_device_seq: origin.next_live_sequence().unwrap(),
        };
        assert!(origin.send_live_ops(ops.clone()).await.unwrap());
        let frame = sync.inner.live.next(&sync.inner).unwrap();
        deliver(&remote, &frame).await;
        assert_eq!(remote.live_ops().unwrap()[0].ops, ops);
        srv.clock.advance(INTERVAL_MS);
        assert!(origin.send_live_ops(ops.clone()).await.unwrap());
        deliver(&remote, &sync.inner.live.next(&sync.inner).unwrap()).await;
        assert_eq!(remote.live_ops().unwrap().len(), 2);
        assert!(matches!(events.try_next(), Some(Event::LiveChanged { .. })));
        assert!(events.try_next().is_none());
        ops.ops[0].payload.0.push(0);
        assert!(origin.send_live_ops(ops.clone()).await.is_err());
        ops.ops[0].payload.0.pop();
        ops.ops[0].node_tag.0[0] ^= 1;
        assert!(origin.send_live_ops(ops.clone()).await.is_err());
        srv.clock.advance(LIVE_OP_MS);
        assert!(remote.live_ops().unwrap().is_empty());
        assert!(matches!(events.try_next(), Some(Event::LiveChanged { .. })));
        assert!(guest.inner.live.updates.borrow().is_empty());
    });
}
