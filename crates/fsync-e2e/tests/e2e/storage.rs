//! One conformance case against real clients, HTTP, a restarted server and
//! independent reads of the committed objects. No fixture holds production data.
use std::rc::Rc;

use crate::util::{data, put};
use fsync_chunk::{ChunkId, Content, plaintext::Plaintext};
use fsync_client::{Confidentiality, KeyChoice, PutSource, SpaceId, VersionId};
use fsync_e2e::{DeviceOpts, TestEnv, eventually, run_local};
use fsync_proto::{
    from_slice,
    log::Batch,
    op::{OpPlain, PayloadBody, decode_plaintext_op},
};
use fsync_server::{
    AppState, BlobKey, Config, DatabaseConfig, StoreError, blob::S3Config, run_read, store::tables,
    testing::TestOptions,
};

const HOME: &str = "My drive";
const FILE: &str = "/Reports/April-271836.pdf";
const NAME: &str = "April-271836.pdf";

async fn object(st: &AppState, id: ChunkId) -> Vec<u8> {
    let row = run_read(st.meta.clone(), move |tx| {
        tables::blob::T.get(tx, &tables::blob::key(&id.0))
    })
    .await
    .unwrap()
    .unwrap();
    let key = BlobKey(row.object.unwrap_or(id.0));
    assert_eq!(st.blobs.len(key).await.unwrap(), Some(row.size));
    let bytes = st.blobs.get_range(key, 0, row.size).await.unwrap().to_vec();
    assert_eq!(fsync_chunk::chunk_id(&bytes), id);
    bytes
}

// No sync client or key material in this reader. Compare the profile against
// what a storage operator can actually recover from the committed rows.
async fn inspect(
    st: &AppState,
    mode: Confidentiality,
    space: SpaceId,
    seq: u64,
    version: VersionId,
    expected: &[u8],
) {
    let log = run_read(st.meta.clone(), move |tx| {
        tables::log::T.get(tx, &tables::log::key(&space.0, seq))
    })
    .await
    .unwrap()
    .unwrap();
    let batch: Batch = from_slice(&log.batch).unwrap();
    let (env, v) = batch
        .ops
        .iter()
        .find_map(|op| match &op.plain {
            OpPlain::Version(v) if v.version_id == version => Some((op, v)),
            _ => None,
        })
        .unwrap();
    let root = object(st, ChunkId(v.manifest_id.0)).await;
    let scope = Plaintext(space);
    let named = log.batch.windows(NAME.len()).any(|x| x == NAME.as_bytes());
    if mode == Confidentiality::E2ee {
        assert!(!named);
        assert!(decode_plaintext_op(env).is_err());
        assert!(scope.read_manifest(v.manifest_id, &root).is_err());
        assert!(!root.windows(32).any(|w| w == &expected[..32]));
        // Check each live data object too. This is a small isolated fixture.
        let ids = run_read(st.meta.clone(), move |tx| {
            let keys = tables::blob::T.scan_keys(
                tx,
                fsync_server::KeyRange::all(),
                128,
                fsync_server::Dir::Asc,
            )?;
            Ok::<_, StoreError>(keys)
        })
        .await
        .unwrap();
        assert!(ids.len() > 1 && ids.len() < 128);
        for raw in ids {
            let bytes = object(st, ChunkId(raw.try_into().unwrap())).await;
            assert!(!bytes.windows(32).any(|w| w == &expected[..32]));
            assert!(bytes.starts_with(&fsync_chunk::consts::HEADER_BYTES));
        }
        return;
    }
    let (_, PayloadBody::Version(body)) = decode_plaintext_op(env).unwrap() else {
        panic!("expected version")
    };
    assert_eq!(body.name, NAME);
    assert!(named);
    let m = scope.read_manifest(v.manifest_id, &root).unwrap();
    let ids = fsync_chunk::edge_list(&m, &[]).unwrap();
    assert_eq!(fsync_chunk::edges_hash(&ids), v.edges_hash);
    let Content::Chunks(refs) = m.content else {
        panic!("expected chunked content")
    };
    let mut raw = Vec::new();
    for r in refs {
        let container = object(st, r.id).await;
        raw.extend_from_slice(scope.read_data(&r, &container).unwrap());
    }
    assert_eq!(blake3::hash(&raw), blake3::hash(expected));
}

const DRAFT: &str = "Quarterly targets · 東京 · 629182";

// A checkpoint may replace the log. Verify its physical representation
// independently, including the referenced page and document image.
async fn inspect_checkpoint(
    st: &AppState,
    mode: Confidentiality,
    space: SpaceId,
    cp: fsync_client::CheckpointInfo,
) {
    use fsync_chunk::plaintext::Kind;
    use fsync_tree::{ManifestId, PageHash, checkpoint};

    let row = run_read(st.meta.clone(), move |tx| {
        tables::checkpoint::T.get(tx, &tables::checkpoint::key(&space.0, cp.keyring_n))
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(cp.seq, row.seq);
    let scope = Plaintext(space);
    let bytes = object(st, ChunkId(row.manifest_id)).await;
    let id = ManifestId(row.manifest_id);
    let opened =
        checkpoint::open_plaintext(scope, 0, row.seq, &PageHash(row.state_hash), id, &bytes);
    if mode == Confidentiality::Plaintext {
        let root = opened.unwrap();
        assert!(
            checkpoint::open_plaintext(scope, 1, row.seq, &root.state_hash, id, &bytes).is_err()
        );
        assert!(
            checkpoint::open_plaintext(scope, 0, row.seq + 1, &root.state_hash, id, &bytes)
                .is_err()
        );
        let mut page = object(st, root.root.id).await;
        assert!(root.root.open(&page).is_err());
        let contents = root.root.open_in(Some(scope), &page).unwrap();
        assert!(contents.windows(NAME.len()).any(|w| w == NAME.as_bytes()));
        page[25] ^= 1;
        assert!(root.root.open_in(Some(scope), &page).is_err());
    } else {
        assert!(opened.is_err());
        assert_eq!(bytes[0], checkpoint::OBJECT_VERSION);
    }
    let mut found = 0;
    for seq in 1..=row.seq {
        let row = run_read(st.meta.clone(), move |tx| {
            tables::log::T.get(tx, &tables::log::key(&space.0, seq))
        })
        .await
        .unwrap()
        .unwrap();
        let batch: Batch = from_slice(&row.batch).unwrap();
        for op in &batch.ops {
            let OpPlain::Snapshot(p) = &op.plain else {
                continue;
            };
            found += 1;
            let id = ChunkId(p.manifest_id.0);
            let packed = object(st, id).await;
            let image = scope.unpack(Kind::Snapshot, id, &packed);
            if mode == Confidentiality::Plaintext {
                let (_, PayloadBody::Snapshot(desc)) = decode_plaintext_op(op).unwrap() else {
                    panic!("snapshot")
                };
                let replica =
                    fsync_document::Replica::restore(image.unwrap(), desc.state.0).unwrap();
                assert_eq!(replica.content().text(), DRAFT);
            } else {
                assert!(image.is_err() && decode_plaintext_op(op).is_err());
                assert!(packed.starts_with(&fsync_chunk::consts::HEADER_BYTES));
            }
        }
    }
    assert!(found > 0);
}

async fn conformance(mut opts: TestOptions, mode: Confidentiality) {
    opts.config
        .get_or_insert_with(Default::default)
        .spaces
        .allow_plaintext = true;
    let env = TestEnv::start(opts.clone()).await;
    let person = env.person("reader@example.org");
    let desktop = env
        .account(&person, "Offline", DeviceOpts::http_only())
        .await;
    let peer = env
        .second_device(
            &desktop,
            "Online",
            DeviceOpts::http_only(),
            KeyChoice::Primary,
        )
        .await;
    let a = desktop
        .sync
        .space_with_confidentiality(HOME, mode)
        .await
        .unwrap();
    let s = a.id();
    let base = data("original file", 51_000);
    let offline = data("desktop writes offline", 4_301_788);
    let web = data("online peer replaces", 1_000_012);
    let n = put(&a, FILE, &base).await;
    desktop.flush().await;
    let original = n.conflicts().await.unwrap()[0].id;
    let b = peer
        .sync
        .space_with_confidentiality(HOME, mode)
        .await
        .unwrap();
    assert_eq!(b.id(), s);
    let m = eventually(&[&peer], "initial file", || async {
        b.node(FILE).await.ok()?
    })
    .await;
    assert_eq!(n.id(), m.id());
    assert!(m.read_all().await.unwrap() == base);

    desktop.net.set_offline(true);
    n.write(PutSource::Bytes(offline.clone()), Default::default())
        .await
        .unwrap();
    assert!(n.read_all().await.unwrap() == offline);
    m.write(PutSource::Bytes(web.clone()), Default::default())
        .await
        .unwrap();
    peer.flush().await;
    assert!(m.read_all().await.unwrap() == web);
    drop((n, m, a, b));
    let offline_device = desktop.stop().await;
    let online_device = peer.stop().await;
    let server =
        Rc::try_unwrap(env.server).unwrap_or_else(|_| panic!("clients still hold the old server"));
    let env = TestEnv {
        server: Rc::new(server.restart(opts).await.unwrap()),
    };
    let desktop = offline_device.start(&env).await;
    let a = desktop
        .sync
        .space_with_confidentiality(HOME, mode)
        .await
        .unwrap();
    assert_eq!(a.id(), s);
    let n = a.node(FILE).await.unwrap().unwrap();
    assert!(n.read_all().await.unwrap() == offline);
    desktop.net.set_offline(false);
    desktop.flush().await;
    let peer = online_device.start(&env).await;
    let b = peer
        .sync
        .space_with_confidentiality(HOME, mode)
        .await
        .unwrap();
    let m = b.node(FILE).await.unwrap().unwrap();
    eventually(&[&peer], "both edits after restart", || async {
        (m.conflicts().await.ok()?.len() == 2).then_some(())
    })
    .await;
    let heads = n.conflicts().await.unwrap();
    assert_eq!(heads, m.conflicts().await.unwrap());
    assert_eq!(heads.len(), 2);
    for (head, bytes) in heads.iter().zip([&offline, &web]) {
        assert_eq!(head.parents, [original]);
        let received = m.at(head.id).await.unwrap().read_all().await.unwrap();
        assert_eq!(blake3::hash(&received), blake3::hash(bytes));
        inspect(
            env.server.server().state(),
            mode,
            s,
            head.seq.unwrap(),
            head.id,
            bytes,
        )
        .await;
    }
    let mut range = m.read(Some((65_530, 77_000)));
    assert!(range.read_to_end().await.unwrap() == offline[65_530..77_000]);
    assert!(m.restore_if_heads(original, &[heads[0].id]).await.is_err());
    m.resolve(heads[1].id).await.unwrap();
    peer.flush().await;
    desktop.flush().await;
    assert!(n.read_all().await.unwrap() == web);
    n.restore(original).await.unwrap();
    desktop.flush().await;
    peer.flush().await;
    assert!(m.read_all().await.unwrap() == base);
    assert_eq!(m.conflicts().await.unwrap().len(), 1);

    let doc = a.doc("/Reports/Targets").await.unwrap();
    doc.edit(&[fsync_client::document::Edit::Splice {
        at: 0,
        delete: 0,
        insert: DRAFT.into(),
    }])
    .await
    .unwrap();
    desktop.flush().await;
    let cp = a.checkpoint_now().await.unwrap();
    peer.flush().await;
    inspect_checkpoint(env.server.server().state(), mode, s, cp).await;
    let replica = b.doc("/Reports/Targets").await.unwrap();
    assert_eq!(replica.read().await.unwrap().text(), DRAFT);
    assert!(m.read_all().await.unwrap() == base);
}

#[test]
fn managed_disk_e2ee() {
    run_local(conformance(TestOptions::default(), Confidentiality::E2ee));
}

#[test]
fn managed_disk_plaintext() {
    run_local(conformance(
        TestOptions::default(),
        Confidentiality::Plaintext,
    ));
}

#[test]
#[ignore = "use scripts/test-storage.py with disposable PostgreSQL and RustFS"]
fn managed_external() {
    let mut s3 = None;
    S3Config::apply_env(&mut s3, |key| {
        let suffix = key.strip_prefix("FSYNC_S3_")?;
        std::env::var(format!("FSYNC_TEST_S3_{suffix}")).ok()
    })
    .unwrap();
    let database = DatabaseConfig {
        url_file: std::env::var_os("FSYNC_TEST_DATABASE_URL_FILE").map(Into::into),
        ..Default::default()
    };
    assert!(database.enabled() || s3.as_ref().is_some_and(|s| s.sqlite));
    let opts = TestOptions {
        config: Some(Config {
            s3,
            database,
            ..Default::default()
        }),
        ..Default::default()
    };
    let mode = match std::env::var("FSYNC_TEST_PROFILE").as_deref() {
        Ok("plaintext") => Confidentiality::Plaintext,
        Ok("e2ee") => Confidentiality::E2ee,
        _ => panic!("set the test profile explicitly"),
    };
    run_local(conformance(opts, mode));
}
