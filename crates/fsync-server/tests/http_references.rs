//! Shared-refs/1 over real, MAC-authenticated HTTP sessions. These server-side
//! cases use opaque descriptor fixtures. SDK tests exercise the actual keys.
mod common;
mod storage_util;
mod support;

use common::{Acct, H, R, Sess};
use fsync_proto::{
    Bytes, Decode, Encode, from_slice,
    ids::{AccountId, DeviceId, Hash32, LibraryId, MemberId, RefId, SpaceId},
    keyring::Role,
    references::*,
};
use fsync_server::{
    Config,
    domain::references::{
        cleanup_page,
        measurement::{CLEANUP, GENERATION_DELIVERY},
    },
    run_write,
    testing::TestOptions,
};
use support::{NS, Sp, keyring_append, space_create};

const ID: LibraryId = LibraryId([1; 16]);
const REL: RefId = RefId([2; 16]);
const COMMIT: &str = "/v1/references/commit";
const HISTORY: &str = "/v1/references/history";

fn result<T: Decode>(r: R) -> T {
    assert_eq!(r.status, 200, "{:?}", r.json());
    assert_eq!(r.headers["cache-control"], "private, no-store");
    from_slice(&r.body).unwrap()
}

fn epoch(space: &Sp) -> Epoch {
    Epoch {
        space: SpaceId(space.id),
        length: space.len(),
        epoch: space.epoch.unwrap(),
        hash: Hash32(space.hash),
    }
}

fn collection(i: u8) -> Endpoint {
    Endpoint {
        id: RefId([i; 16]),
        incarnation: 1,
    }
}
fn photo(incarnation: u64) -> Endpoint {
    Endpoint {
        id: RefId([7; 16]),
        incarnation,
    }
}
fn rev(n: u64) -> Revision {
    Revision {
        object: photo(n),
        previous: Hash32::default(),
        media: None,
        descriptor: Bytes(vec![1; 80]),
        recovery: Bytes(vec![9; fsync_crypto::wrap::KEM_WRAP_LEN]),
        distribution: None,
    }
}
fn attrs() -> Attributes {
    Attributes {
        body: Bytes::default(),
        public: vec![],
    }
}

async fn scope(h: &H, owner: &Acct, session: &Sess, others: &[(&Acct, Role)]) -> Sp {
    let (mut sp, g) = Sp::genesis(owner, others);
    let e = sp.epoch(owner, false);
    h.scbor(session, "/v1/spaces", space_create(&g, &e))
        .await
        .ok();
    sp
}

struct Graph {
    h: H,
    owner: Acct,
    session: Sess,
    reader: Acct,
    other: Sess,
    album: Sp,
    head: Head,
    policy: Hash32,
    revision: Hash32,
    serial: u64,
}

impl Graph {
    async fn start(mut options: TestOptions) -> Self {
        let cfg = options.config.get_or_insert_with(Config::default);
        cfg.shared_refs = true;
        let h = H::start_with(options).await;
        let owner = h.create_person("owner@example.org").await;
        let session = h.session(&owner).await;
        let reader = h.create_person("reader@example.org").await;
        let other = h.session(&reader).await;
        let source = scope(&h, &owner, &session, &[]).await;
        let album = scope(&h, &owner, &session, &[(&reader, Role::Reader)]).await;
        let mut g = Self {
            h,
            owner,
            session,
            reader,
            other,
            album,
            head: Head::ZERO,
            policy: Hash32::default(),
            revision: Hash32::default(),
            serial: 0,
        };
        g.commit(Action::Enroll(Enrollment {
            instance: g.h.url(""),
            namespace: NS.into(),
            source: epoch(&source),
            readable: false,
            retention_ms: 60_000,
            migration: Hash32([91; 32]),
        }))
        .await;
        g.policy = g
            .commit(Action::Declare(Policy {
                id: REL,
                access: Access::Index,
                fields: vec![],
            }))
            .await
            .record;
        g.revision = g.commit(Action::Create(rev(1))).await.record;
        g.create_album(3).await;
        g
    }
    async fn create_album(&mut self, i: u8) {
        self.commit(Action::Collect(Collection {
            endpoint: collection(i),
            previous: None,
            audience: epoch(&self.album),
            metadata: Bytes::default(),
        }))
        .await;
    }
    fn sign(&mut self, action: Action) -> Signed {
        self.serial += 1;
        Statement {
            minimum: VERSION,
            library: ID,
            author: Author {
                account: AccountId(self.owner.id),
                device: DeviceId(self.owner.dev.id),
                chain_length: self.owner.len,
                chain_hash: fsync_proto::ids::EntryHash(self.owner.head),
            },
            operation: RefId((self.serial as u128).to_be_bytes()),
            policy: self.head.clone(),
            expires_ms: self.h.now_ms() as u64 + 1_800_000,
            action,
        }
        .sign(&self.owner.dev.sig)
        .unwrap()
    }
    async fn send(&self, op: &Signed) -> R {
        self.h.scbor(&self.session, COMMIT, op.to_cbor()).await
    }
    async fn commit(&mut self, action: Action) -> Receipt {
        let op = self.sign(action);
        let r: Receipt = result(self.send(&op).await);
        self.head = r.policy.clone();
        assert_eq!(r.record, op.statement.digest());
        r
    }
    async fn reject(&mut self, action: Action, code: &str) {
        let op = self.sign(action);
        let r = self.send(&op).await;
        assert_eq!(r.code(), code, "{:?}", r.json());
    }
    fn link(&self, link: u8, album: u8, incarnation: u64) -> Link {
        Link {
            key: LinkKey {
                id: RefId([link; 16]),
                policy: REL,
                collection: collection(album),
                object: photo(incarnation),
            },
            policy_hash: self.policy,
            audience: epoch(&self.album),
            revision: self.revision,
            attributes: attrs(),
            delivery: None,
        }
    }
    fn life(&self, n: u64) -> Lifecycle {
        Lifecycle {
            object: photo(n),
            revision: self.revision,
        }
    }
    async fn cleanup(&self, limit: usize) -> usize {
        let now = self.h.now_ms();
        run_write(self.h.srv.server().state().meta.clone(), move |tx| {
            cleanup_page(tx, now, limit)
        })
        .await
        .unwrap()
    }
    async fn history(&self) -> Journal {
        result(
            self.h
                .scbor(
                    &self.session,
                    HISTORY,
                    History {
                        library: ID,
                        after: 0,
                        budget: 1_048_576,
                    }
                    .to_cbor(),
                )
                .await,
        )
    }
}

#[tokio::test]
async fn default_install_cannot_enroll() {
    let h = H::start().await;
    let acct = h.create_person("owner@example.org").await;
    let s = h.session(&acct).await;
    h.scbor(&s, COMMIT, vec![]).await.expect(404, "not_found");
    let mut cfg = Config::default();
    assert!(
        cfg.apply_space_policy(|k| (k == "FSYNC_SHARED_REF_GRANTS").then(|| "true".into()))
            .is_err()
    );
}

#[tokio::test]
async fn addition_formats_are_only_valid_on_follow() {
    let g = Graph::start(TestOptions::default()).await;
    for version in [
        FollowWithReferences::ADDITIONS,
        FollowWithReferences::PREPARING,
    ] {
        let bytes = FollowWithReferences {
            version,
            request: Follow {
                library: ID,
                minimum: VERSION,
                filter: None,
                cursor: None,
                budget: 1_048_576,
            },
        }
        .to_cbor();
        g.h.scbor(&g.session, "/v1/references/compact", bytes)
            .await
            .expect(400, "invalid_request");
    }
}

#[tokio::test]
async fn only_approved_disclosure_is_indexed() {
    let mut g = Graph::start(TestOptions::default()).await;
    let mut add = g.link(8, 3, 1);
    add.attributes.public.push(Value {
        field: RefId([42; 16]),
        value: 10,
    });
    g.reject(Action::Link(add), "invalid_request").await;
    g.reject(
        Action::Declare(Policy {
            id: RefId([9; 16]),
            access: Access::ReadCurrent,
            fields: vec![],
        }),
        "not_found",
    )
    .await;
    let first = g.link(8, 3, 1);
    let op = g.sign(Action::Link(first.clone()));
    g.h.scbor(&g.other, COMMIT, op.to_cbor())
        .await
        .expect(401, "unauthorized");
    let accepted: Receipt = result(g.send(&op).await);
    g.head = accepted.policy.clone();
    assert_eq!(result::<Receipt>(g.send(&op).await), accepted);
    let duplicate = g.commit(Action::Link(g.link(9, 3, 1))).await;
    assert_eq!(duplicate.existing, Some(first.key.id));
    assert_eq!(duplicate.cut, accepted.cut);
    let mut changed = op.statement.clone();
    changed.expires_ms += 1;
    let replay = changed.sign(&g.owner.dev.sig).unwrap();
    g.send(&replay).await.expect(409, "revision_conflict");
    let history = History {
        library: ID,
        after: 0,
        budget: 1_048_576,
    };
    g.h.scbor(&g.other, HISTORY, history.to_cbor())
        .await
        .expect(404, "not_found");
    g.commit(Action::Unlink(first.key.clone())).await;
    g.reject(Action::Link(first), "revision_conflict").await;
    assert_eq!(g.history().await.changes.len(), 6);
}

async fn interrupted_cascade(mut g: Graph) {
    for i in 4..=6 {
        g.create_album(i).await;
    }
    for i in 3..=6 {
        g.commit(Action::Link(g.link(10 + i, i, 1))).await;
    }
    let stale = g.sign(Action::Link(g.link(30, 3, 1)));
    let deleted = g.commit(Action::Trash(g.life(1))).await;
    g.send(&stale).await.expect(409, "policy_changed");
    g.reject(Action::Unlink(g.link(13, 3, 1).key), "gone").await;
    assert_eq!(g.cleanup(1).await, 1);
    g.revision = g
        .commit(Action::Restore(Restore {
            tombstone: deleted.record,
            revision: rev(2),
        }))
        .await
        .record;
    g.reject(Action::Link(g.link(30, 3, 1)), "gone").await;
    let current = g.link(31, 3, 2);
    g.commit(Action::Link(current.clone())).await;
    for _ in 0..6 {
        assert!(g.cleanup(1).await <= 1);
    }
    let dup = g.commit(Action::Link(g.link(32, 3, 2))).await;
    assert_eq!(dup.existing, Some(current.key.id));
    g.commit(Action::DeleteCollection(collection(3))).await;
    g.reject(Action::Link(g.link(33, 3, 2)), "gone").await;
    g.commit(Action::Link(g.link(34, 4, 2))).await;
    g.commit(Action::Withdraw(REL)).await;
    g.reject(Action::Link(g.link(35, 5, 2)), "gone").await;
    let tombstone = g.commit(Action::Trash(g.life(2))).await.record;
    g.reject(Action::Purge(g.life(2)), "invalid_request").await;
    g.h.advance_secs(61);
    g.reject(
        Action::Restore(Restore {
            tombstone,
            revision: rev(3),
        }),
        "gone",
    )
    .await;
    g.commit(Action::Purge(g.life(2))).await;
    g.reject(Action::Create(rev(1)), "revision_conflict").await;
}

#[tokio::test]
async fn retired_lifetime_cannot_affect_restored_copy() {
    interrupted_cascade(Graph::start(TestOptions::default()).await).await;
}

#[tokio::test]
async fn keyring_and_authority_history_advance_together() {
    let mut g = Graph::start(TestOptions::default()).await;
    let pending = g.sign(Action::Link(g.link(9, 3, 1)));
    let rm = g.album.remove_member(MemberId(g.reader.id), &g.owner);
    let rotate = g.album.epoch(&g.owner, true);
    g.h.scbor(
        &g.session,
        "/v1/keyring",
        keyring_append(vec![rm, rotate], vec![], vec![], None),
    )
    .await
    .ok();
    let history = g.history().await;
    assert_eq!(
        history.changes.last(),
        Some(&Change::Keyring(epoch(&g.album)))
    );
    assert_eq!(
        history.policy,
        g.head.advance(epoch(&g.album).digest()).unwrap()
    );
    g.send(&pending).await.expect(409, "policy_changed");
    g.head = history.policy;
    let mut same = pending.statement.clone();
    same.policy = g.head.clone();
    g.send(&same.sign(&g.owner.dev.sig).unwrap())
        .await
        .expect(409, "policy_changed");
    let mut edit = rev(1);
    edit.previous = g.revision;
    let before = g.head.clone();
    g.revision = g.commit(Action::Update(edit.clone())).await.record;
    assert_eq!(g.head, before);
    g.reject(Action::Update(edit), "revision_conflict").await;
    g.commit(Action::Link(g.link(10, 3, 1))).await;
}

#[tokio::test]
async fn concurrent_delete_and_link_serialize() {
    let mut g = Graph::start(TestOptions::default()).await;
    let remove = g.sign(Action::Trash(g.life(1)));
    let add = g.sign(Action::Link(g.link(8, 3, 1)));
    let (a, b) = tokio::join!(g.send(&remove), g.send(&add));
    assert!(matches!((a.status, b.status), (200, 409) | (409, 200)));
    g.head = g.history().await.policy;
    if a.status == 409 {
        g.commit(Action::Trash(g.life(1))).await;
    }
    g.reject(Action::Link(g.link(9, 3, 1)), "gone").await;
}

#[tokio::test]
async fn cleanup_packs_short_jobs_within_one_library_and_one_row_budget() {
    use fsync_server::{StoreError, run_read, store::Table};
    let g = Graph::start(TestOptions::default()).await;
    let db = g.h.srv.server().state().meta.clone();
    let job = |id: u8, n: u64| {
        [
            &CLEANUP[..],
            &[id; 16],
            &n.to_be_bytes(),
            &GENERATION_DELIVERY,
        ]
        .concat()
    };
    run_write(db.clone(), move |tx| {
        let batches = [(2, 1, 2), (2, 2, 2), (2, 3, 1), (3, 1, 3)]
            .into_iter()
            .chain((1..=9).map(|event| (4, event, 1)))
            .chain([(5, 1, 75), (5, 2, 75)]);
        for (id, event, count) in batches {
            let prefix = [
                &GENERATION_DELIVERY[..],
                &[id; 16],
                &u64::to_be_bytes(event),
            ]
            .concat();
            tx.put(Table::Reference, &job(id, event), &prefix)?;
            for i in 0..count {
                tx.put(Table::Reference, &[&prefix[..], &[i]].concat(), b"expired")?;
            }
        }
        Ok::<_, StoreError>(())
    })
    .await
    .unwrap();
    assert_eq!(g.cleanup(3).await, 3);
    run_read(db.clone(), move |tx| {
        assert!(tx.get(Table::Reference, &job(2, 1))?.is_none());
        assert!(tx.get(Table::Reference, &job(2, 2))?.is_some());
        Ok::<_, StoreError>(())
    })
    .await
    .unwrap();
    assert_eq!(g.cleanup(128).await, 2);
    assert_eq!(g.cleanup(128).await, 3);
    assert_eq!(g.cleanup(128).await, 8);
    assert_eq!(g.cleanup(128).await, 1);
    assert_eq!(g.cleanup(usize::MAX).await, 128);
    assert_eq!(g.cleanup(128).await, 22);
    assert_eq!(g.cleanup(128).await, 0);
}

#[tokio::test]
async fn cleanup_splits_failed_jobs_and_drains_expired_cursors() {
    use fsync_server::{
        StoreError, run_read,
        store::{Dir, KeyRange, Table},
        workers::Worker,
    };
    let g = Graph::start(TestOptions::default()).await;
    let db = g.h.srv.server().state().meta.clone();
    let now = g.h.now_ms();
    let cursor = |when: i64, n: u64| {
        [
            b"references/1/".as_slice(),
            &when.to_be_bytes(),
            &n.to_be_bytes(),
        ]
        .concat()
    };
    let job = |id: u8| {
        [
            &CLEANUP[..],
            &[id; 16],
            &1u64.to_be_bytes(),
            &GENERATION_DELIVERY,
        ]
        .concat()
    };
    run_write(db.clone(), move |tx| {
        for i in 0..1000 {
            tx.put(Table::Transient, &cursor(now - 1, i), b"expired")?;
        }
        tx.put(Table::Transient, &cursor(now + 100_000, 0), b"future")?;
        // A bad middle job must roll back the batch without hiding the
        // valid work on either side of it in the same library.
        tx.put(Table::Reference, &job(2), b"malformed")?;
        for event in [0u64, 2] {
            let key = [
                &CLEANUP[..],
                &[2; 16],
                &event.to_be_bytes(),
                &GENERATION_DELIVERY,
            ]
            .concat();
            let prefix = [&GENERATION_DELIVERY[..], &[2; 16], &event.to_be_bytes()].concat();
            tx.put(Table::Reference, &key, &prefix)?;
            tx.put(Table::Reference, &[&prefix[..], &[0]].concat(), b"expired")?;
        }
        for id in [3, 4] {
            let prefix = [&GENERATION_DELIVERY[..], &[id; 16], &1u64.to_be_bytes()].concat();
            tx.put(Table::Reference, &job(id), &prefix)?;
            for i in 0..300u64 {
                tx.put(
                    Table::Reference,
                    &[&prefix[..], &i.to_be_bytes()].concat(),
                    b"old delivery",
                )?;
            }
        }
        Ok::<_, StoreError>(())
    })
    .await
    .unwrap();
    assert!(
        run_write(db.clone(), move |tx| cleanup_page(tx, now, 128))
            .await
            .is_err()
    );
    run_read(db.clone(), |tx| {
        let rows = tx.scan(
            Table::Reference,
            KeyRange::prefix(&GENERATION_DELIVERY, &mut Vec::new()),
            1024,
            Dir::Asc,
        )?;
        assert_eq!(rows.len(), 602);
        let key = [
            &GENERATION_DELIVERY[..],
            &[2; 16],
            &0u64.to_be_bytes(),
            &[0],
        ]
        .concat();
        assert!(tx.get(Table::Reference, &key)?.is_some());
        Ok::<_, StoreError>(())
    })
    .await
    .unwrap();
    assert!(g.h.srv.workers.run(Worker::SharedReferences).await.is_err());
    run_read(db.clone(), move |tx| {
        let mut end = Vec::new();
        let cursors = tx.scan(
            Table::Transient,
            KeyRange::prefix(b"references/1/", &mut end),
            1024,
            Dir::Asc,
        )?;
        assert_eq!(
            cursors,
            vec![(cursor(now + 100_000, 0), b"future".to_vec())]
        );
        assert!(tx.get(Table::Reference, &job(2))?.is_some());
        for id in [3, 4] {
            assert!(tx.get(Table::Reference, &job(id))?.is_none());
        }
        assert!(
            tx.scan(
                Table::Reference,
                KeyRange::prefix(&GENERATION_DELIVERY, &mut end),
                1,
                Dir::Asc
            )?
            .is_empty()
        );
        Ok::<_, StoreError>(())
    })
    .await
    .unwrap();
    run_write(db, move |tx| tx.delete(Table::Reference, &job(2)))
        .await
        .unwrap();
    g.h.srv.workers.run(Worker::SharedReferences).await.unwrap();
}

#[tokio::test]
async fn index_queries_enforce_declarations_and_both_endpoints() {
    const QUERY: &str = "/v1/references/query";
    let mut g = Graph::start(TestOptions::default()).await;
    let add = g.link(8, 3, 1);
    let record = g.commit(Action::Link(add.clone())).await;
    let mut q = SelectLinks {
        minimum: VERSION,
        library: ID,
        policy: REL,
        collection: collection(3),
        cut: record.cut,
        predicate: None,
        count_only: false,
        limit: QUERY_ROWS as u16,
        cursor: None,
    };
    for limit in [0, QUERY_ROWS as u16 + 1] {
        let invalid = SelectLinks { limit, ..q.clone() };
        g.h.scbor(&g.session, QUERY, invalid.to_cbor())
            .await
            .expect(400, "invalid_request");
    }
    let listed: LinkPage = result(g.h.scbor(&g.session, QUERY, q.to_cbor()).await);
    assert_eq!(listed.links, [add.key.id]);
    assert_eq!(listed.matched, 1);
    assert!(listed.next.is_none());
    q.count_only = true;
    let count: LinkPage = result(g.h.scbor(&g.session, QUERY, q.to_cbor()).await);
    assert!(count.links.is_empty());
    assert_eq!(count.matched, 1);
    // The reader belongs to this album. The index declaration does
    // not confer permission to learn about the owner's source objects.
    g.h.scbor(&g.other, QUERY, q.to_cbor())
        .await
        .expect(404, "not_found");
    q.predicate = Some(Predicate {
        field: RefId([7; 16]),
        low: 0,
        high: None,
    });
    g.h.scbor(&g.other, QUERY, q.to_cbor())
        .await
        .expect(404, "not_found");
    g.h.scbor(&g.session, QUERY, q.to_cbor())
        .await
        .expect(400, "invalid_request");
    q.predicate = None;
    q.minimum = VERSION + 1;
    g.h.scbor(&g.session, QUERY, q.to_cbor())
        .await
        .expect(400, "invalid_request");
    q.minimum = VERSION;
    let closed = g.commit(Action::Unlink(add.key)).await;
    g.h.scbor(&g.session, QUERY, q.to_cbor())
        .await
        .expect(409, "policy_changed");
    q.cut = closed.cut;
    let empty: LinkPage = result(g.h.scbor(&g.session, QUERY, q.to_cbor()).await);
    assert_eq!(empty.matched, 0);
}

#[tokio::test]
async fn a_clock_step_back_cannot_end_the_recovery_window() {
    use std::sync::atomic::Ordering;
    let mut g = Graph::start(TestOptions::default()).await;
    let tombstone = g.commit(Action::Trash(g.life(1))).await.record;
    let clock = g.h.srv.clock.offset_handle();
    clock.fetch_sub(600_000, Ordering::SeqCst);
    g.reject(Action::Purge(g.life(1)), "invalid_request").await;
    g.revision = g
        .commit(Action::Restore(Restore {
            tombstone,
            revision: rev(2),
        }))
        .await
        .record;
    // The full interval still applies from the recorded deletion.
    g.commit(Action::Trash(g.life(2))).await;
    clock.fetch_add(59_000, Ordering::SeqCst);
    g.reject(Action::Purge(g.life(2)), "invalid_request").await;
    clock.fetch_add(2_000, Ordering::SeqCst);
    g.commit(Action::Purge(g.life(2))).await;
}

#[tokio::test]
async fn an_ended_audience_is_gone_even_before_its_first_use() {
    let mut g = Graph::start(TestOptions::default()).await;
    let unused = scope(&g.h, &g.owner, &g.session, &[]).await;
    let mine = scope(&g.h, &g.reader, &g.other, &[]).await;
    let bind = |i, space: &Sp| {
        Action::Collect(Collection {
            endpoint: collection(i),
            previous: None,
            audience: epoch(space),
            metadata: Bytes::default(),
        })
    };
    let pending = g.sign(bind(4, &unused));
    g.h.sdelete(&g.session, &format!("/v1/spaces/{}", unused.hex()))
        .await;
    g.send(&pending).await.expect(410, "gone");
    g.reject(bind(5, &unused), "gone").await;
    // A space of another owner is still refused as before.
    g.reject(bind(6, &mine), "not_member").await;
    g.create_album(7).await;
}

#[tokio::test]
async fn a_contributor_must_sign_with_the_chain_their_membership_names() {
    let mut g = Graph::start(TestOptions::default()).await;
    // Grow the contributor's chain before the owner adds them.
    let first = fsync_proto::ids::EntryHash(g.reader.head);
    let more = g.reader.entry(
        common::add_key_body(&g.reader.dev.id),
        fsync_proto::chain::Signer::Device(DeviceId(g.reader.dev.id)),
        &g.reader.dev.sig,
    );
    g.h.append(&g.other, &mut g.reader, more).await.ok();
    assert_eq!(g.reader.len, 2);
    g.album = scope(&g.h, &g.owner, &g.session, &[(&g.reader, Role::Writer)]).await;
    g.create_album(4).await;
    let link = g.link(9, 4, 1);
    let previous = g.commit(Action::Link(link.clone())).await.record;
    let mut op = g
        .sign(Action::Annotate(ChangeAttributes {
            key: link.key,
            audience: link.audience,
            previous,
            attributes: attrs(),
        }))
        .statement;
    op.author = Author {
        account: AccountId(g.reader.id),
        device: DeviceId(g.reader.dev.id),
        chain_length: 1,
        chain_hash: first,
    };
    // No reader or owner replay would accept evidence older than the
    // membership, so it cannot become part of the journal either.
    let stale = op.clone().sign(&g.reader.dev.sig).unwrap();
    g.h.scbor(&g.other, COMMIT, stale.to_cbor())
        .await
        .expect(409, "policy_changed");
    op.author.chain_length = 2;
    op.author.chain_hash = fsync_proto::ids::EntryHash(g.reader.head);
    // With current evidence the index-only policy is what refuses this edit.
    let current = op.sign(&g.reader.dev.sig).unwrap();
    g.h.scbor(&g.other, COMMIT, current.to_cbor())
        .await
        .expect(404, "not_found");
}

/// Exercise the same API and session on each side of an actual standby
/// promotion, including a replica which only joined after promotion.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "use scripts/test-postgres-failover.py --references with disposable storage"]
async fn promotion_preserves_album_cursors() {
    use std::{env, fs, path::PathBuf, time::Duration};
    use tokio::time::{sleep, timeout};
    const QUERY: &str = "/v1/references/query";

    async fn ready(h: &H) {
        timeout(Duration::from_secs(40), async {
            while !h.srv.server().state().serving() {
                sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("waiting for API readmission");
    }

    let root = PathBuf::from(
        env::var_os("FSYNC_TEST_FAILOVER_DIR").expect("use the promotion test script"),
    );
    let promoted = root.join("promoted");
    assert!(!root.join("writing").exists() && !promoted.exists());
    let mut opts = H::cluster_options();
    let cfg = opts.config.as_mut().unwrap();
    cfg.shared_refs = true;
    cfg.database.partitions = Some(
        env::var("FSYNC_TEST_DATABASE_PARTITIONS")
            .unwrap()
            .parse()
            .unwrap(),
    );
    let mut g = Graph::start(opts.clone()).await;
    let peer = H::start_with(opts.clone()).await;
    ready(&peer).await;
    let mut receipt = g.commit(Action::Link(g.link(11, 3, 1))).await;
    for n in [8, 9] {
        let mut revision = rev(1);
        revision.object.id = RefId([n; 16]);
        let mut link = g.link(n + 4, 3, 1);
        link.key.object = revision.object.clone();
        link.revision = g.commit(Action::Create(revision)).await.record;
        receipt = g.commit(Action::Link(link)).await;
    }
    let mut q = SelectLinks {
        minimum: VERSION,
        library: ID,
        policy: REL,
        collection: collection(3),
        cut: receipt.cut,
        predicate: None,
        count_only: false,
        limit: 1,
        cursor: None,
    };
    let first: LinkPage = result(g.h.scbor(&g.session, QUERY, q.to_cbor()).await);
    assert_eq!(first.links, [RefId([11; 16])]);
    q.cursor = Some(first.next.unwrap());
    fs::write(root.join("writing"), b"ready").unwrap();
    timeout(Duration::from_secs(60), async {
        while !promoted.exists() {
            sleep(Duration::from_millis(25)).await;
        }
    })
    .await
    .expect("waiting for standby promotion");
    let new = H::start_with(opts).await;
    for h in [&new, &peer, &g.h] {
        ready(h).await;
    }

    // Resume the same pre-failover position on both API generations, and
    // then exchange their next tokens in opposite directions.
    for (second, third) in [(&new, &peer), (&g.h, &new)] {
        let middle: LinkPage = result(second.scbor(&g.session, QUERY, q.to_cbor()).await);
        assert_eq!(middle.links, [RefId([12; 16])]);
        let last = SelectLinks {
            cursor: Some(middle.next.unwrap()),
            ..q.clone()
        };
        let page: LinkPage = result(third.scbor(&g.session, QUERY, last.to_cbor()).await);
        assert_eq!(page.links, [RefId([13; 16])]);
        assert!(page.next.is_none());
    }
    let stats = serde_json::json!({"acknowledged": 3, "verified":3, "cross_replica_resumes":4, "api_replicas":3});
    fs::write(root.join("result.json"), stats.to_string()).unwrap();
}

/// Chunk responses that nobody reads keep their read-ahead for as long as the connection
/// lasts. That must not stop reference fetches.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unread_chunk_responses_do_not_block_fetches() {
    use std::time::Duration;
    let g = Graph::start(TestOptions::default()).await;
    let (h, s, space) = (&g.h, &g.session, g.album.id);
    let mut ids = Vec::new();
    for i in 0..12 {
        let (chunk, id) = storage_util::chunk(i, (4 << 20) - 100);
        storage_util::upload(h, s, &space, &[&chunk]).await;
        ids.push(id);
    }
    let (manifest, id) = storage_util::chunk(99, 60);
    storage_util::upload(h, s, &space, &[&manifest]).await;
    storage_util::register(h, s, &space, &id, &ids).await;
    storage_util::make_live(h, g.owner.id, space, id).await;
    let chunks: Vec<_> = ids
        .iter()
        .map(|id| serde_json::json!({"chunk_id": hex::encode(id)}))
        .collect();
    let body = serde_json::json!({"manifest_id": hex::encode(id), "chunks": chunks}).to_string();
    let target = format!("/v1/spaces/{}/chunks/read", hex::encode(space));
    let json = "content-type: application/json";
    let mut unread = Vec::new();
    for _ in 0..8 {
        let conn = h.raw(s, "POST", &target, body.as_bytes(), json).await;
        // The response has started.
        let mut first = [0; 1];
        let started = tokio::time::timeout(Duration::from_secs(10), conn.peek(&mut first));
        assert_eq!(started.await.unwrap().unwrap(), 1);
        unread.push(conn);
    }
    let q = Fetch {
        library: ID,
        object: photo(1),
        revision: g.revision,
        path: None,
        via: vec![],
        range: None,
        chunk: fsync_proto::ids::ChunkId([5; 32]),
    };
    let fetch = h.scbor(s, "/v1/references/fetch", q.to_cbor());
    let r = tokio::time::timeout(Duration::from_secs(4), fetch)
        .await
        .expect("fetch is waiting for other clients");
    // It got its turn. This revision has no stored chunk.
    r.expect(404, "not_found");
    drop(unread);
}
