//! Opt-in structural benchmark, separate from the full device/network test.
//! Generate signed fixture rows for a readable library. Use the production
//! reference indexes, access predicate, receipt log, tombstone and cleanup.
//! Excludes account bootstrap, HTTP, key delivery and client projection.
use super::*;
use crate::store::{MetaStore, SqliteStore, run_read, run_write};
use fsync_crypto::sig::SigKeyPair;
use fsync_proto::ids::{DeviceId, EntryHash};
use std::{collections::VecDeque, ops::Bound, sync::Arc, time::Instant};

const ID: LibraryId = LibraryId([1; 16]);
const OWNER: AccountId = AccountId([2; 32]);
const POLICY: RefId = RefId([3; 16]);
const BATCH: usize = 128;
type Db = Arc<dyn MetaStore>;

fn alias_id(tag: u8, n: usize) -> RefId {
    // Repeatable, scattered keys to exercise page splits and random seeks.
    let mut b = [tag; 16];
    b[8..].copy_from_slice(&(n as u64).wrapping_mul(0x9e37_79b9_7f4a_7c15).to_be_bytes());
    RefId(b)
}

fn endpoint_at(tag: u8, n: usize) -> Endpoint {
    Endpoint {
        id: alias_id(tag, n),
        incarnation: 1,
    }
}

fn audience() -> Epoch {
    Epoch {
        space: SpaceId([4; 16]),
        length: 1,
        hash: Hash32([7; 32]),
        epoch: 1,
    }
}

fn initial() -> Library {
    Library {
        owner: OWNER,
        source: SpaceId([5; 16]),
        namespace: "bench".into(),
        readable: true,
        retention: 604_800_000,
        sequence: 0,
        digest: Hash32::default(),
        cut: 0,
        query_floor: 0,
        checkpoint: None,
        published: 0,
    }
}

#[derive(Clone, Copy)]
struct Size {
    albums: usize,
    objects: usize,
    hot: usize,
}

impl Size {
    // A rectangular graph plus one especially crowded album and one
    // especially popular photo. The two outliers do not share an edge.
    fn links(self) -> usize {
        self.albums * self.objects + 2 * self.hot
    }
    fn pairs(self) -> impl Iterator<Item = (usize, usize)> {
        (0..self.albums)
            .flat_map(move |a| (0..self.objects).map(move |o| (a, o)))
            .chain((0..self.hot).map(move |i| (self.albums, self.objects + 1 + i)))
            .chain((0..self.hot).map(move |i| (self.albums + 1 + i, self.objects)))
    }
}

struct Input {
    head: Head,
    number: usize,
    relation: Hash32,
    revisions: Vec<Hash32>,
}

impl Input {
    fn next(&mut self, action: Action) -> Statement {
        self.number += 1;
        let s = Statement {
            minimum: VERSION,
            library: ID,
            operation: alias_id(6, self.number),
            author: Author {
                account: OWNER,
                device: DeviceId([8; 16]),
                chain_length: 1,
                chain_hash: EntryHash([9; 32]),
            },
            expires_ms: 4_102_444_800_000,
            policy: self.head.clone(),
            action,
        };
        if s.action.controls_access() {
            self.head = self.head.advance(s.digest()).unwrap();
        }
        s
    }

    fn seed(&mut self, size: Size) -> Vec<Statement> {
        let mut source = audience();
        source.space = initial().source;
        let mut rows = vec![self.next(Action::Enroll(Enrollment {
            instance: "https://sync.example".into(),
            namespace: "bench".into(),
            source,
            readable: true,
            retention_ms: initial().retention,
            migration: Hash32([3; 32]),
        }))];
        let policy = self.next(Action::Declare(Policy {
            id: POLICY,
            access: Access::ReadCurrent,
            fields: vec![],
        }));
        self.relation = policy.digest();
        rows.push(policy);
        for i in 0..=size.albums + size.hot {
            rows.push(self.next(Action::Collect(Collection {
                endpoint: endpoint_at(10, i),
                audience: audience(),
                previous: None,
                metadata: Bytes(vec![9; 16]),
            })));
        }
        for i in 0..=size.objects + size.hot {
            let s = self.next(Action::Create(Revision {
                object: endpoint_at(11, i),
                previous: Hash32::default(),
                media: None,
                descriptor: Bytes(vec![10; 48]),
                recovery: Bytes::default(),
                distribution: None,
            }));
            self.revisions.push(s.digest());
            rows.push(s);
        }
        rows
    }

    fn link(&mut self, n: usize, album: usize, object: usize) -> Statement {
        self.next(Action::Link(Link {
            key: LinkKey {
                id: alias_id(12, n),
                policy: POLICY,
                collection: endpoint_at(10, album),
                object: endpoint_at(11, object),
            },
            policy_hash: self.relation,
            audience: audience(),
            revision: self.revisions[object],
            attributes: Attributes {
                body: Bytes(vec![42; 24]),
                public: vec![],
            },
            delivery: None,
        }))
    }
}

fn apply(tx: &mut dyn WriteTx, lib: &mut Library, op: &Signed) -> ApiResult<()> {
    let s = &op.statement;
    assert_eq!(s.policy, lib.head());
    let record = s.digest();
    let event = lib.cut + 1;
    match &s.action {
        Action::Enroll(e) => put_cbor(tx, audience_key(ID, lib.source), &e.source)?,
        Action::Declare(_) => put(
            tx,
            alias(RELATION, ID, POLICY),
            &Relation {
                event,
                grants: true,
                closed: false,
            },
        )?,
        Action::Collect(c) => {
            put(
                tx,
                alias(ALBUM, ID, c.endpoint.id),
                &Album {
                    generation: 1,
                    event,
                    audience: c.audience.space,
                    closed: false,
                },
            )?;
            put_cbor(
                tx,
                key(BY_AUDIENCE, ID)
                    .id(&c.audience.space.0)
                    .id(&c.endpoint.id.0),
                &c.endpoint,
            )?;
        }
        Action::Create(r) => put(
            tx,
            alias(OBJECT, ID, r.object.id),
            &Object {
                generation: 1,
                revision: record,
                event,
                trashed: None,
                purged: false,
                distribution: None,
                distributed_at: 0,
                distributed_by: 0,
                generation_root: None,
                individual: false,
                deadline: None,
            },
        )?,
        Action::Link(l) => {
            assert_eq!(
                mutate::live_object(tx, ID, &l.key.object)?.revision,
                l.revision
            );
            assert_eq!(
                mutate::live_album(tx, ID, &l.key.collection)?.audience,
                l.audience.space
            );
            let rel = mutate::relation(tx, ID, l.key.policy)?;
            assert_eq!(
                mutate::insert_association(tx, ID, &l.key, event, record, rel.grants, None)?,
                None
            );
        }
        Action::Trash(t) => mutate::trash(tx, ID, t, event, record, 123)?,
        _ => unreachable!(),
    }
    feed::record_change(tx, ID, lib, &s.action)?;
    lib.append(
        tx,
        ID,
        Change::Operation(Bytes(op.to_cbor())),
        s.action.controls_access().then_some(record),
    )?;
    put_cbor(
        tx,
        key(RECEIPT, ID).id(&OWNER.0).id(&s.operation.0),
        &Receipt {
            operation: s.operation,
            record,
            policy: lib.head(),
            cut: event,
            existing: None,
        },
    )?;
    Ok(())
}

fn report(phase: &str, n: usize, started: Instant, detail: serde_json::Value) {
    eprintln!(
        "REFINDEX {}",
        serde_json::json!({"phase":phase,"n":n,"elapsedMs":started.elapsed().as_secs_f64()*1e3,"detail":detail})
    );
}

// Generate a bounded number of batches in advance. Only signing runs in
// parallel. The database sees the exact order of the signed control chain.
async fn insert(
    db: &Db,
    key: &Arc<SigKeyPair>,
    rows: impl Iterator<Item = Statement>,
    workers: usize,
    phase: &str,
) {
    let started = Instant::now();
    let mut queue = VecDeque::new();
    let mut rows = rows.peekable();
    let mut n = 0;
    let mut total_bytes = 0;
    let mut tx_ms = 0.0;
    let mut reported = 0;
    while rows.peek().is_some() || !queue.is_empty() {
        while queue.len() < workers && rows.peek().is_some() {
            let key = key.clone();
            let work = rows.by_ref().take(BATCH).collect::<Vec<_>>();
            queue.push_back(tokio::task::spawn_blocking(move || {
                work.into_iter()
                    .map(|s| {
                        let op = s.sign(&key).unwrap();
                        assert!(op.verify(key.public_key()));
                        op
                    })
                    .collect::<Vec<_>>()
            }));
        }
        let ops = queue.pop_front().unwrap().await.unwrap();
        n += ops.len();
        total_bytes += ops.iter().map(|op| op.to_cbor().len()).sum::<usize>();
        let at = Instant::now();
        run_write(db.clone(), move |tx| -> ApiResult<()> {
            let mut lib = load::<Library>(tx, crate::domain::references::db::key(LIBRARY, ID))?
                .unwrap_or_else(initial);
            for op in &ops {
                apply(tx, &mut lib, op)?;
            }
            Ok(())
        })
        .await
        .unwrap();
        tx_ms += at.elapsed().as_secs_f64() * 1000.;
        if n / 100_000 > reported {
            reported = n / 100_000;
            report(
                "progress",
                n,
                started,
                serde_json::json!({"writerMs":tx_ms,"table":phase}),
            );
        }
    }
    report(
        phase,
        n,
        started,
        serde_json::json!({"signedBytes":total_bytes,"writerMs":tx_ms}),
    );
}

async fn scan(db: &Db, which: u8, ep: Endpoint, expect: usize, phase: &str) {
    let started = Instant::now();
    let prefix = endpoint(which, ID, &ep).as_slice().to_vec();
    let mut after = None;
    let mut pages = 0;
    let mut n = 0;
    loop {
        let from = after.take();
        let prefix = prefix.clone();
        let (count, next) = run_read(db.clone(), move |tx| -> DbResult<_> {
            let mut end = vec![];
            let all = KeyRange::prefix(&prefix, &mut end);
            let range = from
                .as_deref()
                .map_or(all, |k| all.with_start(Bound::Excluded(k)));
            let rows = tx.scan(T, range, BATCH, Dir::Asc)?;
            for (_, v) in &rows {
                assert!(!decode::<RefId>(v)?.is_zero());
            }
            Ok((rows.len(), rows.last().map(|(k, _)| k.clone())))
        })
        .await
        .unwrap();
        pages += 1;
        n += count;
        if count < BATCH {
            break;
        }
        after = next;
    }
    assert_eq!(n, expect);
    report(phase, n, started, serde_json::json!({"pages":pages}));
}

// Same read transactions, page limit and lifetime checks as the HTTP
// route. Excludes session validation, cursor sealing and transport.
async fn count_album(db: &Db, size: Size, cut: u64) {
    let policy = Policy {
        id: POLICY,
        access: Access::ReadCurrent,
        fields: vec![],
    };
    let q = SelectLinks {
        minimum: VERSION,
        library: ID,
        collection: endpoint_at(10, size.albums),
        policy: POLICY,
        cut,
        predicate: None,
        count_only: true,
        limit: QUERY_ROWS as u16,
        cursor: None,
    };
    let mut count = 0;
    let mut pages = 0;
    let mut after: Option<Vec<u8>> = None;
    let start = Instant::now();
    loop {
        let q = q.clone();
        let policy = policy.clone();
        let (page, next) = run_read(db.clone(), move |tx| {
            query::select(tx, &q, &policy, after.as_deref())
        })
        .await
        .unwrap();
        assert!(page.links.is_empty());
        count += usize::from(page.matched);
        pages += 1;
        if next.is_none() {
            break;
        }
        after = next;
    }
    assert_eq!(count, size.hot);
    assert_eq!(pages, count.div_ceil(QUERY_ROWS));
    report(
        "countAlbum",
        count,
        start,
        serde_json::json!({"pages":pages}),
    );
}

async fn resolve(db: &Db, first: usize, n: usize, allowed: bool) {
    let mut us = Vec::with_capacity(n);
    let started = Instant::now();
    for i in 0..n {
        let before = Instant::now();
        run_read(db.clone(), move |tx| -> ApiResult<()> {
            let path = Path {
                kind: Recipient::Link,
                id: alias_id(12, first + i),
            };
            let result = mutate::active_path(tx, ID, &path);
            if allowed {
                result?;
            } else {
                assert!(matches!(result,Err(ref e) if e.code()==&ErrorCode::Gone));
            }
            Ok(())
        })
        .await
        .unwrap();
        us.push(before.elapsed().as_secs_f64() * 1e6);
    }
    us.sort_by(f64::total_cmp);
    report(
        if allowed { "accessible" } else { "blocked" },
        n,
        started,
        serde_json::json!({"medianUs":us[n/2],"p95Us":us[n*95/100]}),
    );
}

fn read_size(name: &str, default: usize) -> usize {
    std::env::var(name)
        .map(|s| s.parse::<usize>().expect("positive integer"))
        .unwrap_or(default)
}

#[tokio::test]
#[ignore = "opt-in large signed metadata and reverse index workload"]
async fn hot_collection_and_object() {
    let size = Size {
        albums: read_size("FSYNC_REF_INDEX_ALBUMS", 1000),
        objects: read_size("FSYNC_REF_INDEX_OBJECTS", 2000),
        hot: read_size("FSYNC_REF_INDEX_HOT", 50_000),
    };
    let workers = read_size("FSYNC_REF_INDEX_WORKERS", 8);
    assert!((1..=64).contains(&workers));
    assert!(size.hot > 0 && size.albums > 0 && size.objects > 0);
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("refs.sqlite3");
    let db: Db = Arc::new(SqliteStore::open(&file).unwrap());
    let signer = Arc::new(SigKeyPair::generate().unwrap());
    let mut input = Input {
        number: 0,
        head: Head::ZERO,
        relation: Hash32::default(),
        revisions: vec![],
    };
    insert(
        &db,
        &signer,
        input.seed(size).into_iter(),
        workers,
        "endpoints",
    )
    .await;
    let rows = size
        .pairs()
        .enumerate()
        .map(|(n, (album, object))| input.link(n, album, object));
    insert(&db, &signer, rows, workers, "links").await;
    let overall = Instant::now();
    drop(db);
    let on_disk = std::fs::metadata(&file).unwrap().len();
    let db: Db = Arc::new(SqliteStore::open(&file).unwrap());
    report(
        "reopen",
        size.links(),
        overall,
        serde_json::json!({"bytes":on_disk}),
    );
    let hot = endpoint_at(11, size.objects);
    scan(&db, BY_ALBUM, endpoint_at(10, 0), size.objects, "album").await;
    scan(&db, BY_OBJECT, endpoint_at(11, 0), size.albums, "object").await;
    scan(
        &db,
        BY_ALBUM,
        endpoint_at(10, size.albums),
        size.hot,
        "hotAlbum",
    )
    .await;
    scan(&db, BY_OBJECT, hot.clone(), size.hot, "hotObject").await;
    count_album(&db, size, input.number as u64).await;
    let first = size.links() - size.hot;
    resolve(&db, first, size.hot.min(1024), true).await;
    let command = input.next(Action::Trash(Lifecycle {
        object: hot.clone(),
        revision: input.revisions[size.objects],
    }));
    let at = Instant::now();
    let op = command.sign(&signer).unwrap();
    assert!(op.verify(signer.public_key()));
    let signed_ms = at.elapsed().as_secs_f64() * 1e3;
    let bytes = op.to_cbor().len();
    run_write(db.clone(), move |tx| -> ApiResult<()> {
        let mut lib = load::<Library>(tx, key(LIBRARY, ID))?.unwrap();
        apply(tx, &mut lib, &op)
    })
    .await
    .unwrap();
    report(
        "trash",
        size.hot,
        at,
        serde_json::json!({"signedMs":signed_ms,"bytes":bytes,"events":1}),
    );
    // Every sampled path must already reject access before the worker runs.
    resolve(&db, first, size.hot.min(1024), false).await;
    scan(&db, BY_OBJECT, hot.clone(), size.hot, "backlog").await;
    let at = Instant::now();
    let (mut work, mut pages) = (0, 0);
    loop {
        let n = run_write(db.clone(), |tx| cleanup::page(tx, 123, BATCH))
            .await
            .unwrap();
        if n == 0 {
            break;
        }
        work += n;
        pages += 1;
        assert!(pages <= size.hot + 4);
    }
    assert_eq!(work, size.hot);
    report("cleanup", work, at, serde_json::json!({"pages":pages}));
    scan(&db, BY_OBJECT, hot, 0, "reclaimed").await;
    scan(
        &db,
        BY_ALBUM,
        endpoint_at(10, size.albums + 1),
        0,
        "otherIndex",
    )
    .await;
    resolve(&db, 0, 1, true).await;
}

#[tokio::test]
async fn expiring_audiences_bound_an_object_without_reading_all_its_paths() {
    // One album beyond the lookup budget needs the complete scan instead.
    for (albums, exhausted) in [(3, false), (DEADLINE_LOOKUPS + 1, true)] {
        let dir = tempfile::tempdir().unwrap();
        let db: Db = Arc::new(SqliteStore::open(dir.path().join("refs.sqlite3")).unwrap());
        let signer = Arc::new(SigKeyPair::generate().unwrap());
        let size = Size {
            albums,
            objects: 2,
            hot: 1,
        };
        let mut input = Input {
            number: 0,
            head: Head::ZERO,
            relation: Hash32::default(),
            revisions: vec![],
        };
        let mut rows = input.seed(size);
        rows.push(input.link(0, 1, 0));
        rows.push(input.link(1, 1, 1));
        let trash = Action::Trash(Lifecycle {
            object: endpoint_at(11, 1),
            revision: input.revisions[1],
        });
        rows.push(input.next(trash));
        insert(&db, &signer, rows.into_iter(), 4, "deadline").await;
        run_write(db.clone(), move |tx| -> ApiResult<()> {
            let shared = endpoint_at(11, 0);
            assert_eq!(next_deadline(tx, ID, &shared, 1000)?, Some(None));
            set_deadline(tx, ID, audience().space, Some(500))?;
            // Belongs to nothing this object is shared with.
            set_deadline(tx, ID, SpaceId([77; 16]), Some(400))?;
            assert_eq!(object_deadline(tx, ID, &shared)?, 500);
            let found = next_deadline(tx, ID, &shared, 1000)?;
            assert_eq!(found, (!exhausted).then_some(Some(500)));
            assert_eq!(next_deadline(tx, ID, &shared, 500)?, Some(None));
            // Neither a retired incarnation nor an unshared object is bound.
            for other in [endpoint_at(11, 1), endpoint_at(11, 2)] {
                assert_eq!(object_deadline(tx, ID, &other)?, u64::MAX);
                let found = next_deadline(tx, ID, &other, 1000)?;
                assert_eq!(found, (!exhausted).then_some(None));
            }
            Ok(())
        })
        .await
        .unwrap();
    }
}
