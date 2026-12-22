//! §6.6: two regular clients, the real realtime relay and a cold restart.
use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use fsync_client::{KeyChoice, LiveOps, MetaValue, Role, Space};
use fsync_e2e::{Action, DeviceOpts, TestEnv, eventually, run_local};
use fsync_proto::codec::{Raw, from_slice};
use fsync_proto::op::{OpKind, PayloadBody, PayloadHeader};
use fsync_proto::realtime::{Frame, Message};
use fsync_tree::{MetaOp, ROOT, payload};

use crate::sharing::invite_and_join;
use crate::util::put;

async fn present(from: &Space, to: &Space, value: &[u8]) {
    eventually(
        &[],
        "encrypted presence reaches the other device",
        || async {
            let peers = to.presence(ROOT).ok()?;
            if peers.len() == 1 && peers[0].data == value {
                return Some(());
            }
            // Also covers startup, when SUBSCRIBE may still await its ACK.
            from.set_presence(ROOT, Some(value.to_vec())).await.unwrap();
            None
        },
    )
    .await;
}

fn selection(space: &Space, value: &MetaValue) -> LiveOps {
    let raw = payload::encode_meta(&MetaOp {
        node: ROOT,
        set: [("live.color".into(), Some(value.to_bytes()))].into(),
    });
    let op = space
        .live_op(
            &PayloadHeader::tree(OpKind::Meta),
            &PayloadBody::Meta(Raw::from_bytes(&raw).unwrap()),
        )
        .unwrap();
    LiveOps {
        ops: vec![op],
        until_device_seq: space.next_live_sequence().unwrap(),
    }
}

#[test]
fn presence_is_encrypted_volatile_and_provisional_ops_follow_signed_commits() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = env.person("alice@example.org");
        let first = env.account(&owner, "Desk", DeviceOpts::default()).await;
        let space = first.sync.space("live").await.unwrap();
        let child = put(&space, "/one", b"body").await;
        first.flush().await;
        let second = env
            .second_device(&first, "Laptop", DeviceOpts::default(), KeyChoice::Primary)
            .await;
        let local = second.sync.space_by_id(space.id()).await.unwrap();
        second.flush().await;
        let sent = Rc::new(RefCell::new(Vec::new()));
        let frames = sent.clone();
        first.net.on_rt_out(move |wire| {
            if let Ok(Message {
                id,
                frame: Frame::Live(frame),
            }) = from_slice::<Message>(wire)
            {
                assert_eq!(id, 0);
                frames.borrow_mut().push((frame.counter, wire.clone()));
            }
            Action::Keep
        });
        let secret = b"private cursor abb207";
        let original = second.sync.debug_state(space.id()).await.unwrap().seq;
        present(&space, &local, secret).await;
        assert!(space.presence(ROOT).unwrap().is_empty());
        assert!(local.presence(child.id()).unwrap().is_empty());
        assert!(!sent.borrow().is_empty());
        assert!(
            sent.borrow()
                .iter()
                .all(|(_, wire)| !wire.windows(secret.len()).any(|w| w == secret))
        );
        assert!(space.set_presence(ROOT, None).await.unwrap());
        eventually(&[], "explicit leave", || async {
            local.presence(ROOT).ok()?.is_empty().then_some(())
        })
        .await;
        present(&space, &local, secret).await;
        env.advance(Duration::from_millis(6_001));
        assert!(local.presence(ROOT).unwrap().is_empty());

        let value = MetaValue::Text("cobalt".into());
        let provisional = selection(&space, &value);
        assert!(space.send_live_ops(provisional.clone()).await.unwrap());
        eventually(&[], "provisional operation", || async {
            (local.live_ops().ok()?.first()?.ops == provisional).then_some(())
        })
        .await;
        let root = local.node("/").await.unwrap().unwrap();
        assert_eq!(root.meta().get("live.color").await.unwrap(), None);
        assert_eq!(
            second.sync.debug_state(space.id()).await.unwrap().seq,
            original
        );
        space
            .node("/")
            .await
            .unwrap()
            .unwrap()
            .meta()
            .set("live.color", value.clone())
            .await
            .unwrap();
        first.flush().await;
        eventually(
            &[],
            "signed batch supersedes the advisory value",
            || async {
                (root.meta().get("live.color").await.ok()?? == value
                    && local.live_ops().ok()?.is_empty())
                .then_some(())
            },
        )
        .await;
        let never_committed = selection(&space, &MetaValue::Bool(false));
        assert!(space.send_live_ops(never_committed).await.unwrap());
        eventually(&[], "second provisional operation", || async {
            (!local.live_ops().ok()?.is_empty()).then_some(())
        })
        .await;
        env.advance(Duration::from_millis(5_001));
        assert!(local.live_ops().unwrap().is_empty());
        assert_eq!(root.meta().get("live.color").await.unwrap(), Some(value));
        present(&space, &local, secret).await;
        let counters: Vec<_> = sent.borrow().iter().map(|(n, _)| *n).collect();
        assert_eq!(counters[0], 1);
        assert!(counters.windows(2).all(|w| w[1] > w[0]));

        let id = space.id();
        drop((root, local, space, child));
        let first = first.restart(&env).await;
        let second = second.restart(&env).await;
        let space = first.sync.space_by_id(id).await.unwrap();
        let local = second.sync.space_by_id(id).await.unwrap();
        assert!(local.presence(ROOT).unwrap().is_empty());
        assert!(local.live_ops().unwrap().is_empty());
        present(&space, &local, b"after restart").await;
        assert!(sent.borrow().last().unwrap().0 > *counters.last().unwrap());
    });
}

#[test]
fn read_only_member_can_share_presence_but_removal_ends_access() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = env
            .account(
                &env.person("owner@example.org"),
                "Owner",
                DeviceOpts::default(),
            )
            .await;
        let guest = env
            .account(
                &env.person("reader@example.org"),
                "Reader",
                DeviceOpts::default(),
            )
            .await;
        env.advance(Duration::from_secs(31 * 86_400));
        let space = owner.sync.space("shared").await.unwrap();
        put(&space, "/test", b"invitation probe").await;
        owner.flush().await;
        let id = invite_and_join(&owner, &space, "/", &guest, Role::Reader, "/test").await;
        let read_only = guest.sync.space_by_id(id).await.unwrap();
        present(&read_only, &space, b"reader").await;
        present(&space, &read_only, b"owner").await;
        assert!(
            read_only
                .send_live_ops(selection(&space, &MetaValue::Bool(true)))
                .await
                .is_err()
        );
        space.remove_member(guest.account()).await.unwrap();
        guest.flush().await;
        assert!(space.presence(ROOT).unwrap().is_empty());
        assert!(read_only.presence(ROOT).is_err());
        assert!(
            read_only
                .set_presence(ROOT, Some(b"removed".to_vec()))
                .await
                .is_err()
        );
        assert!(read_only.live_ops().is_err());
        assert!(
            space
                .set_presence(ROOT, Some(b"new epoch".to_vec()))
                .await
                .is_ok()
        );
    });
}
