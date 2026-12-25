//! Transaction-level tests of the storage state machine (server.md S-9.4; spec 10.1,
//! 10.3, 10.4, 8.5, 11.2).

use std::sync::Arc;

use fsync_crypto::chunk::chunk_id;
use fsync_proto::api::{EdgesRequest, EdgesState};
use fsync_proto::ids::{ChunkId, EdgesHash};

use super::*;
use crate::clock::DAY;
use crate::store::tables::{MemberRow, ReservationRow, SpaceRow};
use crate::store::{MetaStore, SqliteStore, run_read, run_write};

const O: [u8; 32] = [0x0A; 32];
const W: [u8; 32] = [0x0B; 32];
const S: [u8; 16] = [0x51; 16];
const S2: [u8; 16] = [0x52; 16];
const NS: &str = "org.example.app";
const T0: Ms = 1_780_000_000_000;

struct Env {
    store: Arc<dyn MetaStore>,
    _dir: tempfile::TempDir,
}

impl Env {
    fn new() -> Env {
        let dir = tempfile::tempdir().unwrap();
        let store = SqliteStore::open(dir.path().join("m.sqlite3")).unwrap();
        Env {
            store: Arc::new(store),
            _dir: dir,
        }
    }

    async fn w<T: Send + 'static>(
        &self,
        f: impl FnMut(&mut dyn WriteTx) -> Result<T, ApiError> + Send + 'static,
    ) -> Result<T, ApiError> {
        run_write(self.store.clone(), f).await
    }

    async fn counter(&self, t: CounterTable, key: Vec<u8>) -> i64 {
        run_read(self.store.clone(), move |tx| {
            Ok::<_, ApiError>(t.get(tx, &key)?)
        })
        .await
        .unwrap()
    }

    async fn ns_used(&self) -> i64 {
        self.counter(tables::ns_used::T, tables::ns_used::key(&O, NS))
            .await
    }

    async fn writer_used(&self) -> i64 {
        self.counter(tables::writer_used::T, tables::writer_used::key(&S, &W))
            .await
    }

    async fn chunk_ref(&self, c: [u8; 32]) -> i64 {
        self.counter(tables::chunk_ref::T, tables::chunk_ref::key(&O, &c))
            .await
    }

    async fn row(&self, c: [u8; 32]) -> Option<OwnerChunkRow> {
        run_read(self.store.clone(), move |tx| {
            Ok::<_, ApiError>(tables::owner_chunk::T.get(tx, &tables::owner_chunk::key(&O, &c))?)
        })
        .await
        .unwrap()
    }

    async fn mstate(&self, m: [u8; 32]) -> Option<MStateRow> {
        run_read(self.store.clone(), move |tx| {
            Ok::<_, ApiError>(tables::mstate::T.get(tx, &tables::mstate::key(&O, &m))?)
        })
        .await
        .unwrap()
    }

    /// A reservation of `bytes` for (S, W).
    async fn reservation(&self, id: &'static str, bytes: u64, expires_ms: Ms) {
        self.w(move |tx| {
            tables::reservation::T.put(
                tx,
                &tables::reservation::key(id),
                &ReservationRow {
                    space_id: S,
                    owner: O,
                    namespace: NS.into(),
                    writer: W,
                    bytes,
                    consumed: 0,
                    expires_ms,
                },
            )?;
            add_u64(
                tx,
                tables::acct_reserved::T,
                &tables::acct_reserved::key(&O),
                bytes,
            )?;
            add_u64(
                tx,
                tables::ns_reserved::T,
                &tables::ns_reserved::key(&O, NS),
                bytes,
            )?;
            add_u64(
                tx,
                tables::writer_reserved::T,
                &tables::writer_reserved::key(&S, &W),
                bytes,
            )?;
            Ok(())
        })
        .await
        .unwrap();
    }

    async fn stage(&self, ct: &[u8], now: Ms) -> Result<bool, ApiError> {
        let c = chunk_id(ct);
        let size = ct.len() as u64;
        self.w(move |tx| {
            stage_chunk(
                tx,
                &StageCtx {
                    placement: None,
                    reservation_id: "r1".into(),
                    space_id: S,
                    writer: W,
                },
                &c,
                size,
                now,
            )
        })
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn edges(
        &self,
        space: [u8; 16],
        m: [u8; 32],
        offset: u64,
        ids: &[[u8; 32]],
        fin: bool,
        hash: Option<[u8; 32]>,
        now: Ms,
    ) -> Result<Result<EdgesResponse, ApiError>, ApiError> {
        let req = EdgesRequest {
            offset,
            chunk_ids: ids.iter().copied().map(ChunkId).collect(),
            r#final: fin,
            edges_hash: hash.map(EdgesHash),
        };
        self.w(move |tx| register_edges_tx(tx, &O, &space, &m, &req, &W, now))
            .await
    }

    async fn drop_all(&self, now: Ms) {
        loop {
            let keys = run_read(self.store.clone(), |tx| {
                Ok::<_, ApiError>(tables::manifest_drop::T.scan_keys(
                    tx,
                    KeyRange::all(),
                    100,
                    Dir::Asc,
                )?)
            })
            .await
            .unwrap();
            if keys.is_empty() {
                return;
            }
            for k in keys {
                let key = tables::manifest_drop::decode_key(&k).unwrap();
                loop {
                    let step =
                        self.w(move |tx| {
                            Ok(drop_manifest_step(tx, &key.owner, &key.manifest_id, now)?)
                        })
                        .await
                        .unwrap();
                    if !matches!(step, DropStep::Progress(_)) {
                        break;
                    }
                }
            }
        }
    }
}

fn hash_of(ids: &[[u8; 32]]) -> [u8; 32] {
    let v: Vec<ChunkId> = ids.iter().copied().map(ChunkId).collect();
    fsync_proto::ids::edges_hash(&v).0
}

fn ct(tag: u8, len: usize) -> Vec<u8> {
    let mut v = vec![tag; len];
    v[0] = 1;
    v
}

/// Stages chunks `a`, `b` and a manifest chunk `m`; returns their ids.
async fn three(env: &Env) -> ([u8; 32], [u8; 32], [u8; 32]) {
    env.reservation("r1", 10_000, T0 + DAY).await;
    let (a, b, m) = (ct(1, 100), ct(2, 200), ct(3, 300));
    for x in [&a, &b, &m] {
        assert!(env.stage(x, T0).await.unwrap());
    }
    (chunk_id(&a), chunk_id(&b), chunk_id(&m))
}

#[tokio::test]
async fn grouped_edges_are_atomic_bounded_and_replayable() {
    use fsync_proto::api::CompleteEdges;
    use fsync_proto::ids::ManifestId;
    let env = Env::new();
    let (a, b, m) = three(&env).await;
    let n = ct(4, 400);
    env.stage(&n, T0).await.unwrap();
    let n = chunk_id(&n);
    let item = |manifest, chunks: &[[u8; 32]]| CompleteEdges {
        manifest_id: ManifestId(manifest),
        chunk_ids: chunks.iter().copied().map(ChunkId).collect(),
        edges_hash: EdgesHash(hash_of(chunks)),
    };
    let send = |items| {
        let request = EdgeBatch { items };
        env.w(move |tx| register_batch_tx(tx, &O, &S, &request, &W, T0))
    };
    let first = item(m, &[a, b]);
    let second = item(n, &[a]);
    let mut bad = second.clone();
    bad.edges_hash = EdgesHash(hash_of(&[b]));
    for items in [
        vec![],
        vec![first.clone(), bad],
        vec![first.clone(), first.clone()],
        vec![item(m, &vec![a; EDGE_BATCH_REFERENCES]), second.clone()],
        (0..=EDGE_BATCH).map(|i| item([i as u8; 32], &[])).collect(),
    ] {
        assert_eq!(
            send(items).await.unwrap_err().code(),
            &ErrorCode::InvalidRequest
        );
        assert!(env.mstate(m).await.is_none());
        assert!(env.mstate(n).await.is_none());
        assert_eq!(env.chunk_ref(a).await, 0);
        assert_eq!(env.chunk_ref(b).await, 0);
    }
    assert_eq!(
        send(vec![first.clone(), item(n, &[[42; 32]])])
            .await
            .unwrap_err()
            .code(),
        &ErrorCode::MissingChunk
    );
    assert!(env.mstate(m).await.is_none());
    for _ in 0..2 {
        let result = send(vec![first.clone(), second.clone()]).await.unwrap();
        assert_eq!(
            result.items,
            [
                EdgesResponse {
                    state: EdgesState::Ready,
                    received: 2
                },
                EdgesResponse {
                    state: EdgesState::Ready,
                    received: 1
                },
            ]
        );
        assert_eq!(env.chunk_ref(a).await, 2);
        assert_eq!(env.chunk_ref(b).await, 1);
        assert_eq!(env.writer_used().await, 1000);
    }
    let request = EdgeBatch { items: vec![first] };
    let err = env
        .w(move |tx| register_batch_tx(tx, &O, &S2, &request, &W, T0))
        .await
        .unwrap_err();
    assert_eq!(err.code(), &ErrorCode::MissingChunk);
}

/// spec 10.1 / 11.2 steps 4-5 (S-9.4.3): a new chunk is charged to the owner's namespace
/// and the writer, the reservation is consumed and released; re-sending is harmless (no
/// charge, reservation still consumed by its size).
#[tokio::test]
async fn staging_charges_new_chunks_only() {
    let env = Env::new();
    env.reservation("r1", 1000, T0 + DAY).await;
    let a = ct(1, 300);
    assert!(env.stage(&a, T0).await.unwrap());
    assert_eq!(env.ns_used().await, 300);
    assert_eq!(env.writer_used().await, 300);
    assert!(!env.stage(&a, T0 + 5).await.unwrap(), "re-send: not new");
    assert_eq!(env.ns_used().await, 300);
    let reserved = env
        .counter(tables::acct_reserved::T, tables::acct_reserved::key(&O))
        .await;
    assert_eq!(reserved, 400, "both sends consumed the reservation");
    // spec 11.2 step 4: beyond the reservation.
    let e = env.stage(&ct(2, 500), T0).await.unwrap_err();
    assert_eq!(e.code(), &ErrorCode::ReservationExceeded);
    // An expired reservation stages nothing.
    let e = env.stage(&ct(3, 10), T0 + DAY).await.unwrap_err();
    assert_eq!(e.code(), &ErrorCode::ReservationExceeded);
    // A re-sent staged chunk restarts its 7-day window.
    assert_eq!(env.row(chunk_id(&a)).await.unwrap().staged_ms, T0 + 5);
}

/// spec 10.4 steps 1-2 (S-9.4.2): slices in order, every chunk must exist
/// (`missing_chunk`), atomic refcount ADD, idempotent resend, final check against
/// `edges_hash`.
#[tokio::test]
async fn edge_registration_spec_10_4() {
    let env = Env::new();
    let (a, b, m) = three(&env).await;
    let h = hash_of(&[a, b, a]);
    // offset 0 needs edges_hash; offset > 0 first is out of order.
    let e = env.edges(S, m, 0, &[a], false, None, T0).await.unwrap_err();
    assert_eq!(e.code(), &ErrorCode::InvalidRequest);
    let e = env
        .edges(S, m, 1, &[a], false, Some(h), T0)
        .await
        .unwrap_err();
    assert_eq!(e.code(), &ErrorCode::InvalidRequest);
    // A missing chunk fails the whole slice (nothing created).
    let e = env
        .edges(S, m, 0, &[a, [9; 32]], false, Some(h), T0)
        .await
        .unwrap_err();
    assert_eq!(e.code(), &ErrorCode::MissingChunk);
    assert!(env.mstate(m).await.is_none());
    // Slice 1.
    let r = env
        .edges(S, m, 0, &[a, b], false, Some(h), T0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((r.state, r.received), (EdgesState::Pending, 2));
    assert_eq!(env.chunk_ref(a).await, 1);
    // Resend of slice 1: idempotent; with different ids: invalid.
    let r = env
        .edges(S, m, 0, &[a, b], false, Some(h), T0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(r.received, 2);
    assert_eq!(env.chunk_ref(a).await, 1, "a resend adds no reference");
    let e = env
        .edges(S, m, 0, &[b, a], false, Some(h), T0)
        .await
        .unwrap_err();
    assert_eq!(e.code(), &ErrorCode::InvalidRequest);
    // Gap.
    let e = env.edges(S, m, 3, &[a], true, None, T0).await.unwrap_err();
    assert_eq!(e.code(), &ErrorCode::InvalidRequest);
    // A different edges_hash for the same manifest.
    let e = env
        .edges(S, m, 0, &[a], false, Some([7; 32]), T0)
        .await
        .unwrap_err();
    assert_eq!(e.code(), &ErrorCode::InvalidRequest);
    // Final slice.
    let r = env
        .edges(S, m, 2, &[a], true, None, T0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((r.state, r.received), (EdgesState::Ready, 3));
    assert_eq!(env.chunk_ref(a).await, 2);
    assert!(env.mstate(m).await.unwrap().complete);
    // Complete: resending the last slice is fine, a new slice is not.
    let r = env
        .edges(S, m, 2, &[a], true, None, T0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(r.state, EdgesState::Ready);
    let e = env.edges(S, m, 3, &[b], true, None, T0).await.unwrap_err();
    assert_eq!(e.code(), &ErrorCode::InvalidRequest);
    // Self-edge.
    let e = env
        .edges(S, a, 0, &[a], true, Some(hash_of(&[a])), T0)
        .await
        .unwrap_err();
    assert_eq!(e.code(), &ErrorCode::InvalidRequest);
}

/// spec 10.4 step 2 (S-9.4.2 step 6): a list that does not match `edges_hash` is
/// `invalid_request`; the final slice is not applied, and the drop worker rolls back the
/// earlier slices (refcounts back to 0, chunks marked, bytes uncounted, spec 8.5).
#[tokio::test]
async fn edges_hash_mismatch_rolls_back() {
    let env = Env::new();
    let (a, b, m) = three(&env).await;
    let wrong = hash_of(&[b, a]);
    env.edges(S, m, 0, &[a], false, Some(wrong), T0)
        .await
        .unwrap()
        .unwrap();
    let r = env.edges(S, m, 1, &[b], true, None, T0).await.unwrap();
    assert_eq!(r.unwrap_err().code(), &ErrorCode::InvalidRequest);
    assert_eq!(env.chunk_ref(b).await, 0, "the final slice was not applied");
    assert_eq!(env.chunk_ref(a).await, 1);
    // While the rollback is queued, the manifest is being dismantled.
    let e = env
        .edges(S, m, 0, &[a], false, Some(wrong), T0)
        .await
        .unwrap_err();
    assert_eq!(e.code(), &ErrorCode::Unavailable);
    env.drop_all(T0 + 10).await;
    assert_eq!(env.chunk_ref(a).await, 0);
    assert!(env.mstate(m).await.is_none());
    assert_eq!(env.row(a).await.unwrap().del_ms, Some(T0 + 10));
    assert_eq!(env.row(m).await.unwrap().del_ms, Some(T0 + 10));
    // a and m marked: only b (staged) still counts.
    assert_eq!(env.ns_used().await, 200);
    // Registration can start over.
    let h = hash_of(&[a, b]);
    let r = env
        .edges(S, m, 0, &[a, b], true, Some(h), T0 + 20)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(r.state, EdgesState::Ready);
    // spec 10.4 step 1 "clear any deletion mark": a and the manifest chunk count again.
    assert_eq!(env.row(a).await.unwrap().del_ms, None);
    assert_eq!(env.row(m).await.unwrap().del_ms, None);
    assert_eq!(env.ns_used().await, 600);
}

/// S-9.4.2 step 6 (SI-51): a manifest chunk larger than `max_manifest_bytes` is
/// `invalid_request` at finalize; an empty final slice registers an edge-less manifest.
#[tokio::test]
async fn manifest_size_and_edgeless() {
    let env = Env::new();
    env.reservation("r1", 5_000_000, T0 + DAY).await;
    let big = ct(4, MAX_MANIFEST_BYTES as usize + 1);
    env.stage(&big, T0).await.unwrap();
    let bm = chunk_id(&big);
    let r = env
        .edges(S, bm, 0, &[], true, Some(hash_of(&[])), T0)
        .await
        .unwrap();
    assert_eq!(r.unwrap_err().code(), &ErrorCode::InvalidRequest);
    let small = ct(5, 64);
    env.stage(&small, T0).await.unwrap();
    let sm = chunk_id(&small);
    let r = env
        .edges(S, sm, 0, &[], true, Some(hash_of(&[])), T0)
        .await
        .unwrap()
        .unwrap();
    assert_eq!((r.state, r.received), (EdgesState::Ready, 0));
    // The manifest's own chunk must be stored.
    let e = env
        .edges(S, [0xEE; 32], 0, &[], true, Some(hash_of(&[])), T0)
        .await
        .unwrap_err();
    assert_eq!(e.code(), &ErrorCode::MissingChunk);
}

/// spec 10.4 step 3 / S-9.4.4: a referenced manifest is live; spec 8.5: removing the last
/// reference queues the drop, which removes its edges and marks its chunks (bytes stop
/// counting at once); a new reference before the drop starts revives it.
#[tokio::test]
async fn ref_unref_and_drop_spec_8_5() {
    let env = Env::new();
    let (a, b, m) = three(&env).await;
    env.edges(S, m, 0, &[a, b], true, Some(hash_of(&[a, b])), T0)
        .await
        .unwrap()
        .unwrap();
    env.w(move |tx| {
        check_manifest_ref(tx, &O, &S, &m, Some(&hash_of(&[a, b])), &W, T0)?;
        ref_manifest(tx, &O, &S, &m)?;
        Ok(())
    })
    .await
    .unwrap();
    let st = env.mstate(m).await.unwrap();
    assert!(st.live);
    // Unref → drop queued; revived by a new reference before the worker runs.
    let queued = env
        .w(move |tx| Ok(unref_manifest(tx, &O, &S, &m, T0)?))
        .await
        .unwrap();
    assert!(queued);
    env.w(move |tx| {
        check_manifest_ref(tx, &O, &S, &m, None, &W, T0)?;
        ref_manifest(tx, &O, &S, &m)?;
        Ok(())
    })
    .await
    .unwrap();
    env.drop_all(T0).await;
    assert!(env.mstate(m).await.is_some(), "revived");
    assert_eq!(env.chunk_ref(a).await, 1);
    // Unref for good: the drop removes edges, marks the chunks and the manifest chunk.
    env.w(move |tx| Ok(unref_manifest(tx, &O, &S, &m, T0 + 1)?))
        .await
        .unwrap();
    assert_eq!(
        env.ns_used().await,
        600,
        "still counted until the drop runs"
    );
    env.drop_all(T0 + 2).await;
    assert!(env.mstate(m).await.is_none());
    for c in [a, b, m] {
        assert_eq!(env.row(c).await.unwrap().del_ms, Some(T0 + 2));
    }
    assert_eq!(env.ns_used().await, 0);
    assert_eq!(env.writer_used().await, 0);
    // A dropped manifest can no longer be referenced.
    let e = env
        .w(move |tx| Ok(check_manifest_ref(tx, &O, &S, &m, None, &W, T0)))
        .await
        .unwrap()
        .unwrap_err();
    assert_eq!(e.code(), &ErrorCode::MissingChunk);
}

/// S-9.2 step 12: incomplete → `missing_chunk`; a wrong `edges_hash` → `invalid_request`
/// (spec 5.3); a manifest registered in another space of the same owner may be referenced
/// only by a member of that space (spec 10.4 "member of both spaces").
#[tokio::test]
async fn check_manifest_ref_rules() {
    let env = Env::new();
    let (a, b, m) = three(&env).await;
    let h = hash_of(&[a, b]);
    env.edges(S, m, 0, &[a], false, Some(h), T0)
        .await
        .unwrap()
        .unwrap();
    let chk = |space: [u8; 16], hash: Option<[u8; 32]>, who: [u8; 32]| {
        let store = env.store.clone();
        async move {
            run_write(store, move |tx| {
                Ok::<_, ApiError>(check_manifest_ref(
                    tx,
                    &O,
                    &space,
                    &m,
                    hash.as_ref(),
                    &who,
                    T0,
                ))
            })
            .await
            .unwrap()
        }
    };
    assert_eq!(
        chk(S, Some(h), W).await.unwrap_err().code(),
        &ErrorCode::MissingChunk
    );
    env.edges(S, m, 1, &[b], true, None, T0)
        .await
        .unwrap()
        .unwrap();
    assert!(chk(S, Some(h), W).await.is_ok());
    assert_eq!(
        chk(S, Some([1; 32]), W).await.unwrap_err().code(),
        &ErrorCode::InvalidRequest
    );
    // From S2: W must be a current member of S (where M is registered).
    assert_eq!(
        chk(S2, None, W).await.unwrap_err().code(),
        &ErrorCode::MissingChunk
    );
    env.w(|tx| {
        tables::space::T.put(
            tx,
            &tables::space::key(&S),
            &SpaceRow {
                confidentiality: Default::default(),
                namespace: NS.into(),
                owner: O,
                parent: None,
                region: "default".into(),
                status: "active".into(),
                created_ms: T0,
                deleted_ms: None,
                min_suite: 1,
            },
        )?;
        tables::member::T.put(
            tx,
            &tables::member::key(&S, &W),
            &MemberRow {
                kind: "person".into(),
                role: "writer".into(),
                checkpointer: false,
                key_id: Some([1; 32]),
                inherited: false,
                expiry_ms: None,
                writer_limit: None,
                added_n: 2,
            },
        )?;
        Ok(())
    })
    .await
    .unwrap();
    assert!(chk(S2, None, W).await.is_ok());
    assert_eq!(
        chk(S2, None, [0x77; 32]).await.unwrap_err().code(),
        &ErrorCode::MissingChunk
    );
}

/// S-9.4.5 cascade (SI-12): dropping a manifest drops nested manifests (sub-manifests,
/// Prolly pages) that nothing else references; a pending manifest that is an edge of
/// another manifest is protected while referenced.
#[tokio::test]
async fn drop_cascades_through_nested_manifests() {
    let env = Env::new();
    env.reservation("r1", 10_000, T0 + DAY).await;
    let (leaf, child, root) = (ct(1, 50), ct(2, 60), ct(3, 70));
    for x in [&leaf, &child, &root] {
        env.stage(x, T0).await.unwrap();
    }
    let (l, c, r) = (chunk_id(&leaf), chunk_id(&child), chunk_id(&root));
    env.edges(S, c, 0, &[l], true, Some(hash_of(&[l])), T0)
        .await
        .unwrap()
        .unwrap();
    env.edges(S, r, 0, &[c], true, Some(hash_of(&[c])), T0)
        .await
        .unwrap()
        .unwrap();
    env.w(move |tx| Ok(ref_manifest(tx, &O, &S, &r)?))
        .await
        .unwrap();
    assert_eq!(env.chunk_ref(c).await, 1);
    env.w(move |tx| Ok(unref_manifest(tx, &O, &S, &r, T0 + 1)?))
        .await
        .unwrap();
    env.drop_all(T0 + 1).await;
    assert!(env.mstate(r).await.is_none());
    assert!(env.mstate(c).await.is_none(), "cascaded");
    for x in [l, c, r] {
        assert_eq!(env.chunk_ref(x).await, 0);
        assert!(env.row(x).await.unwrap().del_ms.is_some());
    }
    assert_eq!(env.ns_used().await, 0);
}

/// S-9.4.7 / spec 10.3 step 2: readable directly, through `via`, or by the upward search;
/// not readable otherwise.
#[tokio::test]
async fn readable_paths() {
    let env = Env::new();
    env.reservation("r1", 10_000, T0 + DAY).await;
    let (leaf, child, root) = (ct(1, 50), ct(2, 60), ct(3, 70));
    for x in [&leaf, &child, &root] {
        env.stage(x, T0).await.unwrap();
    }
    let (l, c, r) = (chunk_id(&leaf), chunk_id(&child), chunk_id(&root));
    env.edges(S, c, 0, &[l], true, Some(hash_of(&[l])), T0)
        .await
        .unwrap()
        .unwrap();
    env.edges(S, r, 0, &[c], true, Some(hash_of(&[c])), T0)
        .await
        .unwrap()
        .unwrap();
    let rd = |space: [u8; 16], m: [u8; 32], via: Vec<[u8; 32]>| {
        let store = env.store.clone();
        async move {
            run_read(store, move |tx| {
                Ok::<_, ApiError>(readable(tx, &O, &space, &m, &via)?)
            })
            .await
            .unwrap()
        }
    };
    assert!(!rd(S, c, vec![]).await, "nothing referenced yet");
    env.w(move |tx| Ok(ref_manifest(tx, &O, &S, &r)?))
        .await
        .unwrap();
    assert!(rd(S, r, vec![]).await);
    assert!(rd(S, c, vec![r]).await, "via");
    assert!(rd(S, c, vec![]).await, "upward search");
    assert!(!rd(S, c, vec![c]).await || rd(S, c, vec![]).await);
    assert!(!rd(S2, c, vec![r]).await, "another space");
    assert!(!rd(S, [0x44; 32], vec![]).await);
}

/// S-12.2: owner row deletion uncharges a counted row and queues the physical delete when
/// no owner remains.
#[tokio::test]
async fn owner_row_deletion() {
    let env = Env::new();
    env.reservation("r1", 1000, T0 + DAY).await;
    let a = ct(1, 100);
    env.stage(&a, T0).await.unwrap();
    let c = chunk_id(&a);
    let queued = env
        .w(move |tx| Ok(delete_owner_row(tx, &O, &c, 0)?))
        .await
        .unwrap();
    assert!(queued);
    assert_eq!(env.ns_used().await, 0);
    assert!(env.row(c).await.is_none());
    let (blob, del) = run_read(env.store.clone(), move |tx| {
        Ok::<_, ApiError>((
            tables::blob::T.exists(tx, &tables::blob::key(&c))?,
            tables::blob_delete::T.exists(tx, &tables::blob_delete::key(&c))?,
        ))
    })
    .await
    .unwrap();
    assert!(!blob && del);
}

/// Counter helpers never go negative (`writer_used` of a purged space).
#[tokio::test]
async fn clamped_release() {
    let env = Env::new();
    env.w(|tx| {
        add_u64(tx, tables::ns_used::T, &tables::ns_used::key(&O, NS), 10)?;
        sub_clamped(tx, tables::ns_used::T, &tables::ns_used::key(&O, NS), 25)?;
        sub_clamped(
            tx,
            tables::writer_used::T,
            &tables::writer_used::key(&S, &W),
            5,
        )?;
        Ok(())
    })
    .await
    .unwrap();
    assert_eq!(env.ns_used().await, 0);
    assert_eq!(env.writer_used().await, 0);
    // A refcount that would go negative is corruption, not silently clamped.
    let e = env
        .w(|tx| Ok(chunk_ref_add(tx, &O, &[1; 32], -1, T0)?))
        .await
        .unwrap_err();
    assert_eq!(e.code(), &ErrorCode::Internal);
}
