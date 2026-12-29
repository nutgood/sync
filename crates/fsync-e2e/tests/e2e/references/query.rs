use super::*;
use fsync_client::{
    Error,
    references::{Comparison, Field, NewRow, Predicate, RefId, Value},
};
use fsync_e2e::{Action, Matcher};
use fsync_proto::{
    Encode, from_slice,
    references::{LinkPage, SelectLinks},
};

const QUERY: &str = "/v1/references/query";
const ORDER: RefId = RefId([7; 16]);
const FLAG: RefId = RefId([8; 16]);

fn fields() -> Vec<Field> {
    vec![
        Field {
            id: ORDER,
            low: -100,
            high: 100,
            comparison: Comparison::Ordered,
        },
        Field {
            id: FLAG,
            low: 0,
            high: 1,
            comparison: Comparison::Equal,
        },
    ]
}

fn position(value: i64) -> Vec<Value> {
    vec![Value {
        field: ORDER,
        value,
    }]
}

fn between(low: i64, high: i64) -> Predicate {
    Predicate {
        field: ORDER,
        low,
        high: Some(high),
    }
}

async fn between_pages<T>(
    reader: &fsync_e2e::TestDevice,
    query: impl Future<Output = T>,
    edit: impl Future<Output = ()>,
) -> T {
    let mut first = reader.net.hold(Matcher::any(QUERY));
    let (out, ()) = futures::join!(query, async {
        first.arrived().await;
        let mut second = reader.net.hold(Matcher::any(QUERY));
        first.release();
        second.arrived().await;
        edit.await;
        second.release();
    });
    out
}

#[test]
fn queries_require_live_access_and_signed_coverage() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "creator").await;
        let alice = device(&env, "alice").await;
        env.advance(Duration::from_secs(31 * 86_400));
        let family = space(&owner, "Family", &[&alice]).await;
        let colleagues = space(&owner, "Colleagues", &[]).await;
        let mut lib = create(&owner).await;
        let policy = lib
            .declare(Sharing::CurrentAndFutureMembers, fields())
            .await
            .unwrap();
        let album = lib.collection(family, b"Summer").await.unwrap();
        let one = lib.create(b"First").await.unwrap();
        let two = lib.create(b"Second").await.unwrap();
        let k = lib
            .link(policy, &album, &one, b"Sun", position(-1))
            .await
            .unwrap();
        let other = lib
            .link(policy, &album, &two, b"Rain", vec![])
            .await
            .unwrap();
        let winter = lib.collection(family, b"Winter").await.unwrap();
        let elsewhere = lib
            .link(policy, &winter, &one, b"Snow", position(-1))
            .await
            .unwrap();
        let office = lib.collection(colleagues, b"Office").await.unwrap();
        let a = alice.sync.reference_library(lib.scope()).unwrap();
        let mut sub = a.subscribe(None, [family]).await.unwrap();
        follow(&a, &mut sub, 262144).await;
        assert!(sub.links_in(&a, &album, policy).count().await.is_err());
        lib.checkpoint().await.unwrap();
        follow(&a, &mut sub, 262144).await;
        let q = sub.links_in(&a, &album, policy);
        assert_eq!(q.count().await.unwrap(), 2);
        assert_eq!(q.matching(between(-1, 0)).list().await.unwrap(), [k]);
        // Apps which own the durable cursor (including the SQLite
        // adapter) can query once their own checkpoint is complete.
        let mut manual = Subscription::new(a.scope(), None, [family]);
        while !manual
            .poll_with::<Error>(&a, 262144, |_| Ok(()))
            .await
            .unwrap()
            .complete
        {}
        assert_eq!(
            manual.links_in(&a, &album, policy).count().await.unwrap(),
            2
        );
        assert!(manual.links_in(&lib, &album, policy).count().await.is_err());
        assert!(manual.acknowledge(&lib).await.is_err());
        // A different audience, title, another album's caption and a
        // checkpoint can all advance between page one and page two.
        let q = sub.links_in(&a, &album, policy).page_size(1);
        let count = between_pages(&alice, q.count(), async {
            let unrelated = lib.create(b"Whiteboard").await.unwrap();
            lib.link(policy, &office, &unrelated, b"Work", vec![])
                .await
                .unwrap();
            lib.update(&one, b"New title").await.unwrap();
            lib.annotate(&elsewhere, b"New snow", position(8))
                .await
                .unwrap();
            lib.checkpoint().await.unwrap();
        })
        .await
        .unwrap();
        assert_eq!(count, 2);
        // Even an identical scope cannot transfer a subscription between devices.
        assert!(sub.links_in(&lib, &album, policy).count().await.is_err());
        let rule = alice.net.on_http(Matcher::any(QUERY), |_, _| {
            panic!("unapproved filter transmitted")
        });
        for f in [
            Predicate {
                field: FLAG,
                low: 0,
                high: Some(0),
            },
            Predicate {
                field: RefId([1; 16]),
                low: 0,
                high: None,
            },
            between(-101, 0),
            between(3, 1),
        ] {
            assert!(matches!(
                sub.links_in(&a, &album, policy).matching(f).count().await,
                Err(Error::InvalidArgument(_))
            ));
        }
        alice.net.remove(rule);
        // An encrypted caption alone does not affect a public filter.
        lib.annotate(&other, b"Storm", vec![]).await.unwrap();
        assert_eq!(
            sub.links_in(&a, &album, policy)
                .matching(between(-1, 0))
                .page_size(1)
                .count()
                .await
                .unwrap(),
            1
        );
        let filtered = sub
            .links_in(&a, &album, policy)
            .page_size(1)
            .matching(between(-1, 0));
        let err = between_pages(&alice, filtered.count(), async {
            lib.annotate(&other, b"Sun too", position(0)).await.unwrap();
        })
        .await
        .unwrap_err();
        assert_eq!(err.code(), Some(&ErrorCode::PolicyChanged));
        // A new sort position changes a filtered result only.
        assert_eq!(
            sub.links_in(&a, &album, policy)
                .page_size(1)
                .count()
                .await
                .unwrap(),
            2
        );
        lib.checkpoint().await.unwrap();
        follow(&a, &mut sub, 262144).await;
        let f = Predicate {
            field: ORDER,
            low: 0,
            high: None,
        };
        assert_eq!(
            sub.links_in(&a, &album, policy)
                .matching(f)
                .list()
                .await
                .unwrap(),
            [other]
        );
        // The network cannot invent output, reorder identities or pass off
        // a truncated match set as a validated response.
        for n in 0..4 {
            alice.net.on_http(Matcher::any(QUERY), move |_, resp| {
                let mut page: LinkPage = from_slice(&resp.body).unwrap();
                match n {
                    0 => page.links.reverse(),
                    1 => {
                        page.links.pop();
                        page.matched -= 1;
                    }
                    2 => page.cut -= 1,
                    _ => page.links[1] = page.links[0],
                }
                resp.body = page.to_cbor();
                Action::Done
            });
            assert!(matches!(
                sub.links_in(&a, &album, policy).list().await,
                Err(Error::Protocol(_))
            ));
        }
        let mut gate = alice.net.hold(Matcher::any(QUERY));
        let query = sub.links_in(&a, &album, policy);
        let (reply, _) = futures::join!(query.count(), async {
            gate.arrived().await;
            owner
                .sync
                .space_by_id(family)
                .await
                .unwrap()
                .remove_member(alice.account())
                .await
                .unwrap();
            owner.flush().await;
            gate.release();
        });
        assert!(reply.is_err());
        follow(&a, &mut sub, 262144).await;
        assert!(sub.links_in(&a, &album, policy).list().await.is_err());
        // Membership changes move the signed head even for the owner.
        assert_eq!(
            lib.links_in(&album, policy)
                .count()
                .await
                .unwrap_err()
                .code(),
            Some(&ErrorCode::PolicyChanged)
        );
        lib.refresh().await.unwrap();
        assert_eq!(lib.links_in(&album, policy).count().await.unwrap(), 2);
        lib.trash(&one).await.unwrap();
        assert_eq!(lib.links_in(&album, policy).count().await.unwrap(), 1);
        let fresh = lib.restore(&one).await.unwrap();
        assert_eq!(lib.links_in(&album, policy).count().await.unwrap(), 1);
        let new = lib
            .link(policy, &album, &fresh, b"New", position(5))
            .await
            .unwrap();
        assert_eq!(
            lib.links_in(&album, policy)
                .matching(between(1, 9))
                .list()
                .await
                .unwrap()
                .as_slice(),
            std::slice::from_ref(&new)
        );
        lib.unlink(&new).await.unwrap();
        assert_eq!(lib.links_in(&album, policy).count().await.unwrap(), 1);
    });
}

#[test]
fn index_queries_page_candidates_and_bind_the_cursor_to_the_filter() {
    use fsync_proto::references::Action as SignedAction;
    use std::{cell::RefCell, rc::Rc};
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "publisher").await;
        let family = space(&owner, "Family", &[]).await;
        let mut lib = create(&owner).await;
        let policy = lib.declare(Sharing::IndexOnly, fields()).await.unwrap();
        let album = lib.collection(family, b"Private index").await.unwrap();
        assert_eq!(lib.links_in(&album, policy).count().await.unwrap(), 0);
        const PAGE: usize = 64;
        let n = PAGE + 2;
        let rows: Vec<_> = (0..n).map(|_| NewRow::Object(b"Title".to_vec())).collect();
        let mut photos = Vec::new();
        while photos.len() < n {
            if photos.len() + 1 == n {
                photos.push(lib.create(b"Title").await.unwrap());
                break;
            }
            let group = lib
                .prepare_import(&rows[photos.len()..])
                .await
                .unwrap()
                .unwrap();
            for pending in group.operations() {
                photos.push(
                    pending
                        .statement()
                        .action
                        .revision()
                        .unwrap()
                        .object
                        .clone(),
                );
            }
            lib.publish_import(&group)
                .await
                .unwrap()
                .unwrap()
                .delivery
                .unwrap();
        }
        photos.sort_by_key(|p| p.id);
        let links: Vec<_> = photos
            .into_iter()
            .enumerate()
            .map(|(i, object)| NewRow::Link {
                policy,
                collection: album.clone(),
                object,
                attributes: vec![],
                public: position(i as i64),
            })
            .collect();
        let mut keys = Vec::new();
        while keys.len() < n {
            if let [NewRow::Link { object, public, .. }] = &links[keys.len()..] {
                keys.push(
                    lib.link(policy, &album, object, b"", public.clone())
                        .await
                        .unwrap(),
                );
                break;
            }
            let group = lib
                .prepare_import(&links[keys.len()..])
                .await
                .unwrap()
                .unwrap();
            for pending in group.operations() {
                let SignedAction::Link(link) = &pending.statement().action else {
                    panic!("expected link")
                };
                keys.push(link.key.clone());
            }
            lib.publish_import(&group)
                .await
                .unwrap()
                .unwrap()
                .delivery
                .unwrap();
        }
        assert_eq!(lib.links_in(&album, policy).list().await.unwrap(), keys);
        let first = Rc::new(RefCell::new(None));
        let capture = first.clone();
        let rule = owner.net.on_http(Matcher::any(QUERY), move |req, resp| {
            let q: SelectLinks = from_slice(&req.body).unwrap();
            let page: LinkPage = from_slice(&resp.body).unwrap();
            assert!(q.count_only && page.links.is_empty());
            if q.cursor.is_none() {
                assert_eq!(page.matched, 0);
                let cursor = page.next.unwrap();
                assert_eq!(cursor.0.len(), 72);
                *capture.borrow_mut() = Some(cursor);
            } else {
                assert_eq!(q.cursor, *capture.borrow());
                assert_eq!(page.matched, 2);
                assert!(page.next.is_none());
            }
            Action::Keep
        });
        let last = between(PAGE as i64, 100);
        assert_eq!(
            lib.links_in(&album, policy)
                .page_size(PAGE as u16)
                .matching(last.clone())
                .count()
                .await
                .unwrap(),
            2
        );
        owner.net.remove(rule);
        assert_eq!(
            lib.links_in(&album, policy)
                .page_size(PAGE as u16)
                .matching(last.clone())
                .list()
                .await
                .unwrap(),
            keys[PAGE..]
        );
        let again = first.borrow().clone().unwrap();
        for i in 0..5 {
            if i == 4 {
                env.advance(Duration::from_secs(301));
            }
            let mut token = again.clone();
            if i == 3 {
                token.0[32] ^= 1;
            }
            owner.net.on_http(Matcher::any(QUERY), move |_, resp| {
                let mut page: LinkPage = from_slice(&resp.body).unwrap();
                assert!(page.next.is_some());
                page.next = Some(token.clone());
                resp.body = page.to_cbor();
                Action::Done
            });
            let q = lib.links_in(&album, policy).page_size(PAGE as u16);
            let err = match i {
                0 => q.count().await.unwrap_err(),
                1 => q.matching(last.clone()).list().await.unwrap_err(),
                2 => q
                    .page_size(63)
                    .matching(last.clone())
                    .count()
                    .await
                    .unwrap_err(),
                _ => q.matching(last.clone()).count().await.unwrap_err(),
            };
            assert_eq!(err.code(), Some(&ErrorCode::CursorExpired));
        }
        // Three pages take longer than a cursor lifetime in total. Each
        // fresh continuation still has a full idle window.
        let server = env.server.clone();
        let rule = owner.net.on_http(Matcher::any(QUERY), move |req, _| {
            assert_eq!(from_slice::<SelectLinks>(&req.body).unwrap().limit, 24);
            server.clock.advance(Duration::from_secs(170));
            Action::Keep
        });
        assert_eq!(
            lib.links_in(&album, policy)
                .page_size(24)
                .list()
                .await
                .unwrap(),
            keys
        );
        owner.net.remove(rule);
    })
}

/// A photo can belong to two albums, or reach a second group by direct
/// grant. Other readers keep their verified pages across both deletions.
#[test]
fn trashing_photos_only_restarts_readers_in_their_audiences() {
    run_local(async {
        let env = TestEnv::start(options()).await;
        let owner = device(&env, "creator").await;
        let alice = device(&env, "alice").await;
        let bob = device(&env, "bob").await;
        env.advance(Duration::from_secs(31 * 86_400));
        let family = space(&owner, "Family", &[&alice]).await;
        let colleagues = space(&owner, "Colleagues", &[&bob]).await;
        let friends = space(&owner, "Friends", &[]).await;
        let mut lib = create(&owner).await;
        let policy = lib
            .declare(Sharing::CurrentAndFutureMembers, vec![])
            .await
            .unwrap();
        let album = lib.collection(family, b"Summer").await.unwrap();
        let office = lib.collection(colleagues, b"Office").await.unwrap();
        let shared = lib.collection(friends, b"Shared").await.unwrap();
        for i in 0..3 {
            let photo = lib.create(&[i]).await.unwrap();
            lib.link(policy, &album, &photo, b"Sun", vec![])
                .await
                .unwrap();
        }
        let first = lib.create(b"First").await.unwrap();
        let second = lib.create(b"Second").await.unwrap();
        for p in [&first, &second] {
            lib.link(policy, &office, p, b"Work", vec![]).await.unwrap();
        }
        lib.link(policy, &shared, &first, b"One", vec![])
            .await
            .unwrap();
        lib.grant(&second, friends).await.unwrap();
        lib.checkpoint().await.unwrap();
        let a = alice.sync.reference_library(lib.scope()).unwrap();
        let b = bob.sync.reference_library(lib.scope()).unwrap();
        let mut outside = a.subscribe(None, [family]).await.unwrap();
        let mut inside = b.subscribe(None, [colleagues]).await.unwrap();
        follow(&a, &mut outside, 65536).await;
        follow(&b, &mut inside, 65536).await;
        assert_eq!(
            inside.links_in(&b, &office, policy).count().await.unwrap(),
            2
        );

        let page = outside.links_in(&a, &album, policy).page_size(1);
        let count = between_pages(&alice, page.count(), async {
            lib.trash(&first).await.unwrap();
            lib.trash(&second).await.unwrap();
        })
        .await;
        assert_eq!(count.unwrap(), 3);
        assert!(inside.links_in(&b, &office, policy).count().await.is_err());
        lib.checkpoint().await.unwrap();
        let (items, paths, _) = follow(&a, &mut outside, 65536).await;
        assert_eq!((items, paths), (0, 0));
        assert_eq!(outside.catalog().unwrap().objects.len(), 3);
        follow(&b, &mut inside, 65536).await;
        assert!(inside.catalog().unwrap().objects.is_empty());
        assert_eq!(
            inside.links_in(&b, &office, policy).count().await.unwrap(),
            0
        );

        // A later removal can never hide an intervening membership change,
        // even when the last affected groups are unrelated to the reader.
        let third = lib.create(b"Third").await.unwrap();
        lib.link(policy, &office, &third, b"Work", vec![])
            .await
            .unwrap();
        lib.grant(&third, friends).await.unwrap();
        owner
            .sync
            .space_by_id(colleagues)
            .await
            .unwrap()
            .remove_member(bob.account())
            .await
            .unwrap();
        owner.flush().await;
        lib.refresh().await.unwrap();
        lib.trash(&third).await.unwrap();
        lib.checkpoint().await.unwrap();
        let stale = outside
            .links_in(&a, &album, policy)
            .count()
            .await
            .unwrap_err();
        assert_eq!(stale.code(), Some(&ErrorCode::PolicyChanged));
        let (items, paths, _) = follow(&a, &mut outside, 65536).await;
        assert_eq!((items, paths), (3, 3));
    });
}
