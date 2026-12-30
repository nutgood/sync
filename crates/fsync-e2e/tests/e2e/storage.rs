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
    let store = if let Some(place) = row.placement {
        assert!(row.object.is_some());
        assert_eq!(
            st.blobs.len(key).await.unwrap(),
            None,
            "bytes leaked into the fallback store"
        );
        st.pools.resolve(place).unwrap()
    } else {
        assert!(
            st.cfg.storage_file.is_none(),
            "unnamed object in a named space"
        );
        st.blobs.clone()
    };
    assert_eq!(store.len(key).await.unwrap(), Some(row.size));
    let bytes = store.get_range(key, 0, row.size).await.unwrap().to_vec();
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

async fn relocate(
    st: &AppState,
    space: SpaceId,
    destination: &str,
    layout: fsync_server::pools::Layout,
) {
    use fsync_server::{
        Worker, Workers,
        pools::{Assignment, Change, ControlError, Layout, Stage},
        run_write,
    };
    let owner = run_read(st.meta.clone(), move |tx| {
        Ok::<_, StoreError>(
            tables::space::T
                .get(tx, &tables::space::key(&space.0))?
                .unwrap()
                .owner,
        )
    })
    .await
    .unwrap();
    let page = || {
        let st = st.clone();
        run_read(st.meta.clone(), move |tx| {
            let page = st
                .pools
                .account(tx, st.cfg.spaces, owner, None, st.now_ms())?;
            Ok::<_, ControlError>(
                page.spaces
                    .into_iter()
                    .find(|r| r.id == space.to_hex())
                    .unwrap(),
            )
        })
    };
    let send = |cmd: Change, revision: Option<String>| {
        let st = st.clone();
        run_write(st.meta.clone(), move |tx| {
            st.pools
                .change(tx, owner, space.0, revision.as_deref(), &cmd, st.now_ms())
        })
    };
    let dest = Assignment {
        pool: destination.into(),
        layout,
    };
    let current = page().await.unwrap();
    send(
        Change::Review {
            destination: Some(dest.clone()),
        },
        current.operation.map(|o| o.revision),
    )
    .await
    .unwrap();
    let workers = Workers::new(st.clone());
    workers.run(Worker::StorageMoves).await.unwrap();
    let preview = page().await.unwrap();
    assert_eq!(preview.assignment, current.assignment);
    let review = preview.operation.unwrap();
    assert_eq!(review.stage, Stage::Ready);
    if current
        .assignment
        .as_ref()
        .is_some_and(|a| a.pool == destination)
    {
        assert_eq!(review.planned_bytes, 0);
    } else {
        assert_eq!(review.planned_bytes, review.reviewed_bytes);
        if current.publication.is_none() && layout == Layout::Managed {
            assert!(review.planned_bytes > 4_000_000);
        }
    }
    let action = if let Some(visible) = preview.publication {
        // A legacy move request cannot silently disconnect an external tree.
        assert!(matches!(
            send(Change::Start, Some(review.revision.clone())).await,
            Err(ControlError::Invalid(_))
        ));
        let stale = Change::Disconnect {
            head: visible.head + 1,
            published: visible.published,
        };
        assert!(matches!(
            send(stale, Some(review.revision.clone())).await,
            Err(ControlError::Stale)
        ));
        Change::Disconnect {
            head: visible.head,
            published: visible.published,
        }
    } else {
        Change::Start
    };
    send(action, Some(review.revision)).await.unwrap();
    workers.run(Worker::StorageMoves).await.unwrap();
    let after = page().await.unwrap();
    assert_eq!(after.assignment, Some(dest));
    assert_eq!(after.confidentiality, current.confidentiality);
    let done = after.operation.unwrap();
    assert_eq!(done.stage, Stage::Complete, "{:?}", done.problem);
    assert_eq!(done.copied_bytes, review.planned_bytes);
}

// Run concurrent, then offline, reads against each managed placement.
// This also exercises PostgreSQL/FDB point-read batching for both modes.
async fn grouped_selection_reads(
    writer: &fsync_e2e::TestDevice,
    source: &fsync_client::Space,
    peer: &fsync_e2e::TestDevice,
    dest: &fsync_client::Space,
    mode: Confidentiality,
) {
    use fsync_e2e::{Matcher, calls};
    use futures::future::join_all;
    let names = (0..24)
        .map(|i| format!("/file-{i}.bin"))
        .collect::<Vec<_>>();
    let bytes = |s: &str| data(s, 64_000);
    source
        .put_many(
            names
                .iter()
                .map(|s| (s.clone(), PutSource::Bytes(bytes(s)), Default::default()))
                .collect(),
        )
        .await
        .unwrap();
    writer.flush().await;
    eventually(&[peer], "file selection", || async {
        dest.node(&names[23]).await.ok()?
    })
    .await;
    let mut files = Vec::new();
    for path in &names {
        files.push(dest.node(path).await.unwrap().unwrap());
    }
    peer.net.clear_calls();
    let batches = crate::util::capture(
        &peer.net,
        Matcher::any("/v1/spaces/{space_id}/chunks/read-batch"),
    );
    let all = join_all(files.iter().map(|node| node.read_all())).await;
    for (read, name) in all.into_iter().zip(&names) {
        assert!(read.unwrap() == bytes(name));
    }
    let singles = peer.net.count(calls::CHUNKS_READ);
    let groups = batches.borrow().len();
    let mut rows = 0;
    for request in batches.borrow().iter() {
        let group: fsync_proto::api::ReadBatch = serde_json::from_slice(&request.body).unwrap();
        assert!((2..=24).contains(&group.reads.len()));
        rows += group.reads.len();
    }
    eprintln!(
        "Selection {mode:?}: {singles} individual requests and {groups} groups for {rows} containers"
    );
    assert!(groups > 0 && singles + groups < 48);
    assert_eq!(singles + rows, 48);
    peer.net.set_offline(true);
    for (node, name) in files.iter().zip(&names) {
        assert!(node.read_all().await.unwrap() == bytes(name));
    }
    peer.net.set_offline(false);
}

async fn conformance(mut opts: TestOptions, mode: Confidentiality) {
    let policy = &mut opts.config.get_or_insert_with(Default::default).spaces;
    policy.allow_plaintext = true;
    policy.home = mode;
    policy.plaintext_login = mode == Confidentiality::Plaintext;
    let env = TestEnv::start(opts.clone()).await;
    let person = env.person("reader@example.org");
    let (desktop, peer) = if mode == Confidentiality::Plaintext {
        let a = env
            .device(&person, "Offline", DeviceOpts::http_only())
            .await;
        let b = env.device(&person, "Online", DeviceOpts::http_only()).await;
        let account = a.sync.sign_in_plaintext().await.unwrap();
        assert_eq!(account, b.sync.sign_in_plaintext().await.unwrap());
        assert!(a.sync.plaintext_only() && b.sync.plaintext_only());
        (a, b)
    } else {
        let a = env
            .account(&person, "Offline", DeviceOpts::http_only())
            .await;
        let b = env
            .second_device(&a, "Online", DeviceOpts::http_only(), KeyChoice::Primary)
            .await;
        (a, b)
    };
    let a = desktop.sync.home(HOME, mode).await.unwrap();
    let s = a.id();
    let base = data("original file", 51_000);
    let offline = data("desktop writes offline", 4_301_788);
    let web = data("online peer replaces", 1_000_012);
    let n = put(&a, FILE, &base).await;
    desktop.flush().await;
    let original = n.conflicts().await.unwrap()[0].id;
    let b = peer.sync.home(HOME, mode).await.unwrap();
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
    let a = desktop.sync.home(HOME, mode).await.unwrap();
    assert_eq!(a.id(), s);
    let n = a.node(FILE).await.unwrap().unwrap();
    assert!(n.read_all().await.unwrap() == offline);
    desktop.net.set_offline(false);
    desktop.flush().await;
    let peer = online_device.start(&env).await;
    let b = peer.sync.home(HOME, mode).await.unwrap();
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
    inspect_checkpoint(env.server.server().state(), mode, s, cp.clone()).await;
    let replica = b.doc("/Reports/Targets").await.unwrap();
    assert_eq!(replica.read().await.unwrap().text(), DRAFT);
    let st = env.server.server().state();
    if st.cfg.storage_file.is_some() {
        for target in ["archive", "library"] {
            relocate(st, s, target, fsync_server::pools::Layout::Managed).await;
            inspect_checkpoint(st, mode, s, cp.clone()).await;
            for (head, bytes) in heads.iter().zip([&offline, &web]) {
                inspect(st, mode, s, head.seq.unwrap(), head.id, bytes).await;
            }
            assert_eq!(peer.sync.home(HOME, mode).await.unwrap().id(), s);
        }
    }
    assert!(m.read_all().await.unwrap() == base);
    grouped_selection_reads(&desktop, &a, &peer, &b, mode).await;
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

/// Only ignored tests may opt into a network mount. Allocate a new child
/// under the caller's disposable mount and keep metadata on local disk.
struct Mounted {
    kind: &'static str,
    dir: tempfile::TempDir,
}

fn test_mount() -> Option<Mounted> {
    let path = std::env::var_os("FSYNC_TEST_MOUNT_PATH")?;
    let kind = match std::env::var("FSYNC_TEST_MOUNT").as_deref() {
        Ok("nfs") => "nfs",
        Ok("smb") => "smb",
        _ => panic!("choose the mounted storage type explicitly"),
    };
    Some(Mounted {
        kind,
        dir: tempfile::Builder::new()
            .prefix("sync-test-")
            .tempdir_in(path)
            .unwrap(),
    })
}

// Keep the server's ordinary store separate to catch fallback and cleanup mistakes.
fn disk_root(local: &tempfile::TempDir, mount: Option<&Mounted>) -> std::path::PathBuf {
    mount.map_or(local, |m| &m.dir).path().join("private")
}

fn pool_config(
    opts: &mut TestOptions,
    dir: &tempfile::TempDir,
    layout: &str,
    mount: Option<&Mounted>,
) {
    let cfg = opts.config.get_or_insert_with(Config::default);
    let driver = if let Some(mut s3) = cfg.s3.take() {
        assert!(mount.is_none());
        s3.sqlite = false;
        format!(
            "driver = \"s3\"\n[pools.library.config]\n{}",
            toml::to_string(&s3).unwrap()
        )
    } else {
        let path = disk_root(dir, mount);
        let medium = mount.map_or("local", |m| m.kind);
        std::fs::create_dir(&path).unwrap();
        format!(
            "driver = \"filesystem\"\nmount = \"{medium}\"\nroot = {:?}",
            path.canonicalize().unwrap()
        )
    };
    let archive = dir.path().join("archive");
    std::fs::create_dir(&archive).unwrap();
    let file = dir.path().join("storage.toml");
    std::fs::write(
        &file,
        format!(
            r#"[defaults]
e2ee = {{ pool = "library", layout = "{layout}" }}
plaintext = {{ pool = "library", layout = "{layout}" }}
[pools.archive]
driver = "filesystem"
mount = "local"
root = {archive:?}
[pools.library]
{driver}
"#
        ),
    )
    .unwrap();
    cfg.storage_file = Some(file);
}

async fn named_conformance(mut opts: TestOptions, mode: Confidentiality, mount: Option<Mounted>) {
    let dir = tempfile::tempdir().unwrap();
    pool_config(&mut opts, &dir, "managed", mount.as_ref());
    conformance(opts, mode).await;
}

#[cfg(target_os = "linux")]
#[test]
fn managed_disk_pool_e2ee() {
    run_local(named_conformance(
        TestOptions::default(),
        Confidentiality::E2ee,
        None,
    ));
}

#[cfg(target_os = "linux")]
#[test]
fn managed_disk_pool_plaintext() {
    run_local(named_conformance(
        TestOptions::default(),
        Confidentiality::Plaintext,
        None,
    ));
}

pub(crate) fn external_options() -> TestOptions {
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
    let mut foundationdb = fsync_server::store::FoundationConfig::default();
    if let Some(path) = std::env::var_os("FSYNC_TEST_FDB_CLUSTER_FILE") {
        foundationdb.cluster_file = Some(path.into());
        foundationdb.prefix =
            Some(hex::encode(fsync_crypto::rng::random32().unwrap())[..16].to_owned());
    }
    assert!(
        database.enabled()
            || foundationdb.enabled()
            || s3.as_ref().is_some_and(|s| s.sqlite)
            || std::env::var_os("FSYNC_TEST_MOUNT_PATH").is_some()
    );
    TestOptions {
        config: Some(Config {
            s3,
            database,
            foundationdb,
            ..Default::default()
        }),
        ..Default::default()
    }
}

#[test]
#[ignore = "use scripts/test-storage.py with disposable external stores"]
fn managed_external() {
    let opts = external_options();
    let mode = match std::env::var("FSYNC_TEST_PROFILE").as_deref() {
        Ok("plaintext") => Confidentiality::Plaintext,
        Ok("e2ee") => Confidentiality::E2ee,
        _ => panic!("set the test profile explicitly"),
    };
    if std::env::var("FSYNC_TEST_POOL").as_deref() == Ok("named") {
        run_local(named_conformance(opts, mode, test_mount()));
    } else {
        run_local(conformance(opts, mode));
    }
}

fn plaintext_login_options() -> TestOptions {
    let mut cfg = Config::default();
    cfg.spaces.home = Confidentiality::Plaintext;
    cfg.spaces.allow_plaintext = true;
    cfg.spaces.plaintext_login = true;
    TestOptions {
        config: Some(cfg),
        ..Default::default()
    }
}

/// Only the account's server-readable key is shared after sign-in on a new
/// device. Exercise both entry paths, local restart, isolation and revocation.
#[test]
fn plaintext_home_sign_in_cannot_unlock_a_vault() {
    use Confidentiality::{E2ee, Plaintext};
    use fsync_client::{AccountStatus, Error};
    use fsync_e2e::env::confirm_ceremony;
    run_local(async {
        let env = TestEnv::start(plaintext_login_options()).await;
        let person = env.person("subscriber@example.org");
        let primary = env.device(&person, "first", DeviceOpts::http_only()).await;
        assert_eq!(primary.sync.space_policy().unwrap().home, Plaintext);
        assert!(primary.sync.offer_plaintext_sign_in().await.unwrap());
        let account = primary.sync.sign_in_plaintext().await.expect("sign in");
        assert!(primary.sync.plaintext_only());
        assert!(matches!(
            primary
                .sync
                .create_space_with_confidentiality("vault", E2ee)
                .await,
            Err(Error::KeyUnavailable)
        ));
        let a = primary.sync.home(HOME, Plaintext).await.unwrap();
        let id = a.id();
        put(&a, FILE, b"plain content").await;
        primary.flush().await;
        drop(a);
        let primary = primary.restart(&env).await;
        assert!(primary.sync.plaintext_only());
        confirm_ceremony(&primary.sync).await;
        assert!(!primary.sync.plaintext_only());
        let vault = primary
            .sync
            .create_space_with_confidentiality("vault", E2ee)
            .await
            .unwrap();
        put(&vault, FILE, b"vault content").await;
        primary.flush().await;

        let fresh = env
            .device(&person, "new browser", DeviceOpts::http_only())
            .await;
        assert_eq!(
            fresh
                .sync
                .sign_in_plaintext()
                .await
                .expect("new OIDC device"),
            account
        );
        let key = fresh.sync.request_plaintext_access().await.unwrap();
        assert_eq!(primary.sync.request_plaintext_access().await.unwrap(), key);
        assert!(fresh.sync.master_key_ceremony().is_none());
        assert!(fresh.sync.plaintext_only());
        let b = fresh.sync.home(HOME, Plaintext).await.unwrap();
        assert_eq!(b.id(), id);
        let n = eventually(&[&fresh], "signed-in home", || async {
            b.node(FILE).await.ok()?
        })
        .await;
        assert_eq!(n.read_all().await.unwrap(), b"plain content");
        n.write(
            PutSource::Bytes(b"another device".to_vec()),
            Default::default(),
        )
        .await
        .unwrap();
        fresh.flush().await;
        drop((b, n));
        let fresh = fresh.restart(&env).await;
        assert!(fresh.sync.plaintext_only());
        assert!(matches!(
            fresh.sync.space_by_id(vault.id()).await,
            Err(Error::KeyUnavailable | Error::NotFound)
        ));
        assert!(
            fresh
                .sync
                .create_space_with_confidentiality("secret", E2ee)
                .await
                .is_err()
        );
        assert_eq!(
            vault
                .node(FILE)
                .await
                .unwrap()
                .unwrap()
                .read_all()
                .await
                .unwrap(),
            b"vault content"
        );

        let other = env
            .device(
                &env.person("other@example.org"),
                "unrelated",
                DeviceOpts::http_only(),
            )
            .await;
        assert_ne!(other.sync.sign_in_plaintext().await.unwrap(), account);
        assert_ne!(other.sync.request_plaintext_access().await.unwrap(), key);
        assert!(other.sync.space_by_id(id).await.is_err());
        let AccountStatus::Ready { device_id, .. } = fresh.sync.account_status() else {
            panic!("expected enrolled device")
        };
        primary
            .sync
            .devices()
            .revoke(device_id)
            .await
            .expect("revoke plaintext session");
        assert!(fresh.sync.request_plaintext_access().await.is_err());
        assert_eq!(primary.sync.request_plaintext_access().await.unwrap(), key);
        let a = primary.sync.space_by_id(id).await.unwrap();
        eventually(
            &[&primary],
            "fresh edit preserved after revocation",
            || async {
                (a.node(FILE).await.ok()??.read_all().await.ok()? == b"another device")
                    .then_some(())
            },
        )
        .await;
    });
}

/// A shared plaintext folder accepted in one browser opens in every browser signed in to
/// the account, whichever of them accepted, and offline after a restart.
#[test]
fn plaintext_invitation_reaches_every_signed_in_device() {
    use crate::sharing::{opts, wait_read};
    use fsync_client::{Delivery, Role};
    run_local(async {
        let env = TestEnv::start(plaintext_login_options()).await;
        let owner = env
            .device(
                &env.person("owner@example.org"),
                "owner",
                DeviceOpts::http_only(),
            )
            .await;
        owner.sync.sign_in_plaintext().await.unwrap();
        let person = env.person("reader@example.org");
        let mut browsers = Vec::new();
        for label in ["first", "second"] {
            let d = env.device(&person, label, DeviceOpts::http_only()).await;
            d.sync.sign_in_plaintext().await.unwrap();
            browsers.push(d);
        }
        for accepting in 0..browsers.len() {
            let space = owner
                .sync
                .create_space_with_confidentiality(
                    &format!("Shared {accepting}"),
                    Confidentiality::Plaintext,
                )
                .await
                .unwrap();
            put(&space, FILE, b"for every browser").await;
            owner.flush().await;
            let inv = space
                .share(
                    "/",
                    opts(&person.email, Role::Writer, true, Delivery::SelfDelivered),
                )
                .await
                .unwrap();
            let id = browsers[accepting]
                .sync
                .accept_invite(&inv.link, None)
                .await
                .unwrap();
            space
                .complete_invite_for(inv.invite_id, browsers[accepting].account())
                .await
                .unwrap();
            for d in &browsers {
                assert_eq!(wait_read(d, id, FILE).await, b"for every browser");
            }
            // Both can write through the shared key.
            let other = &browsers[1 - accepting];
            let s = other.sync.space_by_id(id).await.unwrap();
            put(&s, "/reply", b"from the other browser").await;
            other.flush().await;
            assert_eq!(
                wait_read(&browsers[accepting], id, "/reply").await,
                b"from the other browser"
            );
            drop(s);
            let d = browsers.remove(1 - accepting);
            d.net.set_offline(true);
            let d = d.restart(&env).await;
            let s = d.sync.space_by_id(id).await.unwrap();
            assert_eq!(s.verified_info().unwrap().role, Role::Writer);
            assert_eq!(
                crate::util::read(&s, FILE).await.unwrap(),
                b"for every browser"
            );
            drop(s);
            d.net.set_offline(false);
            browsers.insert(1 - accepting, d);
        }
    });
}

#[test]
fn legacy_operator_never_enrolls_a_plaintext_signer() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let p = env.person("subscriber@example.org");
        let d = env.device(&p, "first", DeviceOpts::http_only()).await;
        assert!(!d.sync.space_policy().unwrap().plaintext_login);
        assert!(d.sync.sign_in_plaintext().await.is_err());
        assert!(matches!(
            d.sync.account_status(),
            fsync_client::AccountStatus::NoAccount
        ));
    });
}

#[test]
#[ignore = "run scripts/test-storage-compat.sh to build the pinned legacy SDK"]
fn legacy_reader() {
    use fsync_e2e::env::TestDevice;
    use std::{fs, path::Path};
    use tokio::process::Command;

    async fn old(env: &TestEnv, dir: &Path, email: &str, plain: Option<SpaceId>) {
        fs::write(dir.join("token"), env.server.issue_id_token(email)).unwrap();
        let mut cmd = Command::new(std::env::var_os("FSYNC_LEGACY_READER").unwrap());
        cmd.current_dir(dir)
            .env("TEST_ORIGIN", &env.server.url)
            .env_remove("TEST_PLAINTEXT");
        if let Some(id) = plain {
            cmd.env("TEST_PLAINTEXT", id.to_hex());
        }
        let status = tokio::time::timeout(
            std::time::Duration::from_secs(90),
            cmd.kill_on_drop(true).status(),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(status.success(), "released client failed with {status}");
    }
    async fn check(d: &TestDevice, space: &fsync_client::Space, data: &[u8]) {
        eventually(&[d], "legacy and current client converge", || async {
            (space.node("/private").await.ok()??.read_all().await.ok()? == data).then_some(())
        })
        .await;
    }

    run_local(async {
        let dir = tempfile::tempdir().unwrap();
        // Use the same primary membership key in both spaces. This exercises
        // the old decoder itself, beyond refusal for lack of a new login grant.
        let mut opts = plaintext_login_options();
        opts.config.as_mut().unwrap().spaces.plaintext_login = false;
        let env = TestEnv::start(opts).await;
        let person = env.person("legacy@example.org");
        old(&env, dir.path(), &person.email, None).await;
        let modern = env
            .device(&person, "updated client", DeviceOpts::http_only())
            .await;
        let recovery = dir.path().join("recovery");
        modern
            .sync
            .recover(&fs::read_to_string(&recovery).unwrap())
            .await
            .unwrap();
        fs::remove_file(recovery).unwrap();
        let existing = modern
            .sync
            .space_with_confidentiality("original", Confidentiality::E2ee)
            .await
            .unwrap();
        check(&modern, &existing, b"from original client").await;
        put(&existing, "/private", b"from updated client").await;
        let clear = modern
            .sync
            .create_space_with_confidentiality("public", Confidentiality::Plaintext)
            .await
            .unwrap();
        put(&clear, "/public", b"server readable").await;
        modern.flush().await;
        old(&env, dir.path(), &person.email, Some(clear.id())).await;
        check(&modern, &existing, b"legacy still works").await;
        assert!(clear.node("/wrong").await.unwrap().is_none());
    });
}

#[test]
fn a_recovery_reader_cannot_cache_an_app_root_as_a_writable_home() {
    run_local(async {
        // Enabling selectable roots advertises the home-binding API.
        let mut config = Config::default();
        config.spaces.allow_plaintext = true;
        let env = TestEnv::start(TestOptions {
            config: Some(config),
            ..Default::default()
        })
        .await;
        let p = env.person("read-home@example.org");
        let primary = env.account(&p, "First", DeviceOpts::http_only()).await;
        let app = env
            .second_device(&primary, "App", DeviceOpts::http_only(), KeyChoice::Own)
            .await;
        let home = app.sync.home(HOME, Confidentiality::E2ee).await.unwrap();
        app.flush().await;
        let bound = primary.sync.home_settings().await.unwrap().home.unwrap();
        assert_eq!(bound.space_id, home.id());
        for _ in 0..2 {
            assert!(
                matches!(primary.sync.home(HOME, Confidentiality::E2ee).await,
                Err(fsync_client::Error::InvalidArgument(message)) if message.contains("read-only"))
            );
        }
        assert!(primary.sync.space_by_id(home.id()).await.is_ok());
    });
}

#[test]
fn concurrent_first_sign_ins_bind_one_home_and_keep_it_offline() {
    run_local(async {
        let env = TestEnv::start(plaintext_login_options()).await;
        let p = env.person("first@example.org");
        let a = env.device(&p, "Mac", DeviceOpts::http_only()).await;
        let b = env.device(&p, "browser", DeviceOpts::http_only()).await;
        a.sync.sign_in_plaintext().await.unwrap();
        b.sync.sign_in_plaintext().await.unwrap();
        let (left, right) = tokio::join!(
            a.sync.home(HOME, Confidentiality::Plaintext),
            b.sync.home(HOME, Confidentiality::Plaintext)
        );
        let home = left.unwrap();
        let id = home.id();
        assert_eq!(id, right.unwrap().id());
        assert_eq!(a.sync.spaces().await.unwrap().len(), 1);
        let assignment = b.sync.home_settings().await.unwrap().home.unwrap();
        assert_eq!(assignment.space_id, id);
        assert_eq!(assignment.confidentiality, Confidentiality::Plaintext);
        put(&home, FILE, b"offline home").await;
        a.flush().await;
        drop(home);
        a.net.set_offline(true);
        let a = a.restart(&env).await;
        let stored = a.sync.home(HOME, Confidentiality::E2ee).await.unwrap();
        assert_eq!(id, stored.id());
        assert_eq!(
            stored
                .node(FILE)
                .await
                .unwrap()
                .unwrap()
                .read_all()
                .await
                .unwrap(),
            b"offline home"
        );
    });
}

#[test]
fn enabling_plaintext_cannot_replace_an_older_encrypted_home() {
    run_local(async {
        let env = TestEnv::start(plaintext_login_options()).await;
        let p = env.person("older@example.org");
        let primary = env.account(&p, "original", DeviceOpts::http_only()).await;
        // Model the pre-extension API using its original five-field genesis.
        let old = primary
            .sync
            .space_with_confidentiality(HOME, Confidentiality::E2ee)
            .await
            .unwrap();
        put(&old, FILE, b"before upgrade").await;
        primary.flush().await;
        let fresh = env.device(&p, "fresh", DeviceOpts::http_only()).await;
        assert!(!fresh.sync.offer_plaintext_sign_in().await.unwrap());
        fresh.sync.sign_in_plaintext().await.unwrap();
        assert!(
            fresh
                .sync
                .home(HOME, Confidentiality::Plaintext)
                .await
                .is_err()
        );
        let info = primary.sync.home_settings().await.unwrap();
        assert!(info.existing && info.home.is_none());
        let bound = primary
            .sync
            .home(HOME, Confidentiality::Plaintext)
            .await
            .unwrap();
        assert_eq!(old.id(), bound.id());
        assert_eq!(bound.confidentiality().unwrap(), Confidentiality::E2ee);
        assert!(
            fresh
                .sync
                .home(HOME, Confidentiality::Plaintext)
                .await
                .is_err()
        );
        assert_eq!(primary.sync.spaces().await.unwrap().len(), 1);
        assert_eq!(
            primary
                .sync
                .home_settings()
                .await
                .unwrap()
                .home
                .unwrap()
                .space_id,
            old.id()
        );
    });
}

#[test]
fn recovering_all_user_devices_keeps_server_enrollment_available() {
    use fsync_e2e::env::confirm_ceremony;
    run_local(async {
        let env = TestEnv::start(plaintext_login_options()).await;
        let person = env.person("recovery-readable@example.org");
        let opts = || DeviceOpts {
            run: false,
            ..DeviceOpts::http_only()
        };
        let owner = env.device(&person, "owner", opts()).await;
        let account = owner.sync.sign_in_plaintext().await.unwrap();
        let ceremony = owner.sync.master_key_ceremony().unwrap();
        confirm_ceremony(&owner.sync).await;
        let reader = env.device(&person, "reader", opts()).await;
        assert_eq!(reader.sync.sign_in_plaintext().await.unwrap(), account);
        let devices = owner.sync.devices();
        assert_eq!(devices.list().await.unwrap().len(), 2);
        let all = devices.list_with_services().await.unwrap();
        assert_eq!(all.len(), 3);
        let issuer = all
            .iter()
            .find(|d| d.is_enrollment_service())
            .unwrap()
            .device_id;

        let recovered = env.device(&person, "recovered", opts()).await;
        let recovery = recovered.sync.recover(&ceremony.text).await.unwrap();
        assert_eq!(recovery.other_devices.len(), 2);
        assert!(recovery.other_devices.iter().all(|d| d.device_id != issuer));
        recovery.complete(&recovered.sync, vec![]).await.unwrap();
        confirm_ceremony(&recovered.sync).await;
        let remaining = recovered.sync.devices().list().await.unwrap();
        assert_eq!(remaining.len(), 1);
        assert!(remaining[0].this_device);
        let new_reader = env.device(&person, "new reader", opts()).await;
        assert_eq!(new_reader.sync.sign_in_plaintext().await.unwrap(), account);
        assert!(new_reader.sync.plaintext_only());
    });
}

#[test]
fn the_first_readable_browser_can_resume_removing_another_device() {
    use fsync_e2e::{Action, Matcher, calls};
    run_local(async {
        let env = TestEnv::start(plaintext_login_options()).await;
        let p = env.person("readable@example.org");
        let a = env
            .device(
                &p,
                "first",
                DeviceOpts {
                    run: false,
                    ..DeviceOpts::http_only()
                },
            )
            .await;
        a.sync.sign_in_plaintext().await.unwrap();
        let b = env
            .device(
                &p,
                "second",
                DeviceOpts {
                    run: false,
                    ..DeviceOpts::http_only()
                },
            )
            .await;
        b.sync.sign_in_plaintext().await.unwrap();
        assert!(a.sync.plaintext_only() && b.sync.plaintext_only());
        let devices = a.sync.devices();
        let fsync_client::AccountStatus::Ready {
            device_id: target, ..
        } = b.sync.account_status()
        else {
            panic!("expected the second browser to be enrolled")
        };
        assert!(
            devices
                .list()
                .await
                .unwrap()
                .iter()
                .any(|d| d.device_id == target && !d.this_device)
        );
        assert!(devices.can_remove());
        assert!(!devices.can_approve());
        assert!(!b.sync.devices().can_remove());
        // With just a lost reply the chain reread can finish the removal.
        // Disconnect before that reread to leave work for the next flush.
        let net = a.net.clone();
        let lost = a
            .net
            .on_http(Matcher::call(calls::CHAIN_APPEND), move |_, _| {
                net.set_offline(true);
                Action::Drop
            });
        assert!(devices.revoke(target).await.is_err());
        a.net.remove(lost);
        a.net.set_offline(false);
        assert!(devices.revocation_pending().await.unwrap());
        drop(devices);
        let a = a.stop().await.start(&env).await;
        let devices = a.sync.devices();
        assert!(a.sync.plaintext_only());
        assert!(a.sync.master_key_ceremony().is_some());
        assert!(devices.can_remove());
        assert!(devices.revocation_pending().await.unwrap());
        a.flush().await;
        assert!(!devices.revocation_pending().await.unwrap());
        assert!(
            devices
                .list()
                .await
                .unwrap()
                .iter()
                .all(|d| d.device_id != target)
        );
        assert!(b.sync.devices().removed().await.unwrap());
    })
}

/// A browser can refresh its device list after approval but before it has
/// finished pairing. An old, refused removal must never become actionable.
#[test]
fn a_pending_upgrade_cannot_replay_a_refused_removal() {
    use fsync_client::store::{RevokeDuty, meta_key, table};
    use fsync_client::{EnrollmentOutcome, LocalStore, WriteBatch};
    use fsync_proto::codec::Encode;

    run_local(async {
        let env = TestEnv::start(plaintext_login_options()).await;
        let person = env.person("pending@example.org");
        let primary = env
            .account(&person, "primary", DeviceOpts::http_only())
            .await;
        let fsync_client::AccountStatus::Ready {
            device_id: target, ..
        } = primary.sync.account_status()
        else {
            panic!("the account creator must be enrolled");
        };
        let quiet = DeviceOpts {
            run: false,
            ..DeviceOpts::http_only()
        };
        for flush_first in [true, false] {
            let browser = env.device(&person, "browser", quiet.clone()).await;
            browser.sync.sign_in_plaintext().await.unwrap();
            let request = browser
                .sync
                .request_enrollment(KeyChoice::Primary)
                .await
                .unwrap();
            let stopped = browser.stop().await;
            {
                // Older builds could leave an unsupported request in the store.
                let store = fsync_client_native::FileStore::open(stopped.dir.path()).unwrap();
                let mut batch = WriteBatch::default();
                let pending = RevokeDuty {
                    devices: vec![target],
                    put_blob: true,
                    primary_gen: 0,
                };
                batch.put(table::META, meta_key::REVOKE_DUTY, pending.to_cbor());
                store.commit(batch).await.unwrap();
            }
            primary
                .sync
                .devices()
                .approve(&request.enrollment_id, KeyChoice::Primary)
                .await
                .unwrap();
            let browser = stopped.start(&env).await;
            let devices = browser.sync.devices();
            devices.list().await.unwrap();
            assert!(browser.sync.plaintext_only());
            assert!(devices.revocation_pending().await.unwrap());
            if flush_first {
                browser.flush().await;
                assert!(!devices.revocation_pending().await.unwrap());
                let listed = devices.list().await.unwrap();
                assert!(listed.iter().any(|d| d.device_id == target));
            }
            assert!(!devices.can_remove());
            // The chain already shows approval. Replacing the recovery key
            // must not take the browser past its unfinished pairing.
            assert!(matches!(
                browser.sync.recovery().replace_master_key().await,
                Err(fsync_client::Error::InvalidArgument(_))
            ));
            assert!(browser.sync.master_key_ceremony().is_none());
            assert!(browser.sync.plaintext_only());
            assert!(matches!(
                devices.revoke(target).await,
                Err(fsync_client::Error::InvalidArgument(_))
            ));
            assert_eq!(
                browser.sync.await_enrollment().await.unwrap(),
                EnrollmentOutcome::Approved {
                    key: KeyChoice::Primary
                }
            );
            assert!(devices.can_remove());
            assert!(!devices.revocation_pending().await.unwrap());
            browser.sync.recovery().replace_master_key().await.unwrap();
            fsync_e2e::env::confirm_ceremony(&browser.sync).await;
            browser.flush().await;
            let listed = devices.list().await.unwrap();
            assert!(listed.iter().any(|d| d.device_id == target));
        }
    });
}

#[test]
fn device_approval_upgrades_in_place_without_discarding_plaintext_work() {
    use fsync_client::EnrollmentOutcome;
    run_local(async {
        let env = TestEnv::start(plaintext_login_options()).await;
        let p = env.person("approval@example.org");
        let a = env.account(&p, "primary", DeviceOpts::http_only()).await;
        let home = a.sync.home(HOME, Confidentiality::Plaintext).await.unwrap();
        let vault = a
            .sync
            .create_space_with_confidentiality("Vault", Confidentiality::E2ee)
            .await
            .unwrap();
        put(&vault, FILE, b"private").await;
        a.flush().await;
        let b = env.device(&p, "tablet", DeviceOpts::http_only()).await;
        b.sync.sign_in_plaintext().await.unwrap();
        let device = b.sync.account_status();
        let readable = b.sync.home(HOME, Confidentiality::Plaintext).await.unwrap();
        assert_eq!(readable.id(), home.id());
        let devices = b.sync.devices();
        let first = devices
            .list()
            .await
            .unwrap()
            .into_iter()
            .find(|d| !d.this_device)
            .unwrap()
            .device_id;
        assert!(!devices.can_remove());
        assert!(matches!(
            devices.revoke(first).await,
            Err(fsync_client::Error::InvalidArgument(_))
        ));
        assert!(!devices.revocation_pending().await.unwrap());
        drop(devices);
        let request = b.sync.request_enrollment(KeyChoice::Primary).await.unwrap();
        put(&readable, FILE, b"while waiting").await;
        a.sync
            .devices()
            .decline(&request.enrollment_id)
            .await
            .unwrap();
        assert_eq!(
            b.sync.await_enrollment().await.unwrap(),
            EnrollmentOutcome::Declined
        );
        assert_eq!(device, b.sync.account_status());
        assert!(b.sync.plaintext_only());
        assert!(b.sync.space_by_id(vault.id()).await.is_err());
        assert_eq!(
            readable
                .node(FILE)
                .await
                .unwrap()
                .unwrap()
                .read_all()
                .await
                .unwrap(),
            b"while waiting"
        );
        b.sync.request_enrollment(KeyChoice::Primary).await.unwrap();
        b.sync.cancel_enrollment().await.unwrap();
        assert_eq!(device, b.sync.account_status());
        assert!(b.sync.pending_upgrade().is_none());
        let request = b.sync.request_enrollment(KeyChoice::Primary).await.unwrap();
        drop(readable);
        let b = b.restart(&env).await;
        assert!(b.sync.plaintext_only());
        assert_eq!(
            b.sync.pending_upgrade().unwrap().enrollment_id,
            request.enrollment_id
        );
        a.sync
            .devices()
            .approve(&request.enrollment_id, KeyChoice::Primary)
            .await
            .unwrap();
        assert_eq!(
            b.sync.await_enrollment().await.unwrap(),
            EnrollmentOutcome::Approved {
                key: KeyChoice::Primary
            }
        );
        assert_eq!(device, b.sync.account_status());
        assert!(!b.sync.plaintext_only());
        assert!(b.sync.devices().can_remove());
        b.flush().await;
        assert!(
            b.sync
                .devices()
                .list()
                .await
                .unwrap()
                .iter()
                .any(|d| d.device_id == first)
        );
        let opened = b.sync.space_by_id(vault.id()).await.unwrap();
        eventually(&[&b], "newly approved vault", || async {
            (opened.node(FILE).await.ok()??.read_all().await.ok()? == b"private").then_some(())
        })
        .await;
        eventually(&[&a], "readable work preserved", || async {
            (home.node(FILE).await.ok()??.read_all().await.ok()? == b"while waiting").then_some(())
        })
        .await;
    });
}

#[test]
fn copy_between_profiles_is_explicit_version_bound_and_independent() {
    use fsync_client::{
        Confidentiality::{E2ee, Plaintext},
        document::{Edit, Style},
    };
    run_local(async {
        let env = TestEnv::start(plaintext_login_options()).await;
        let owner = env
            .account(
                &env.person("editor@example.org"),
                "Editor",
                DeviceOpts::http_only(),
            )
            .await;
        let a = owner.sync.home(HOME, Plaintext).await.unwrap();
        let b = owner
            .sync
            .create_space_with_confidentiality("vault", E2ee)
            .await
            .unwrap();
        for (src, dst) in [(&a, &b), (&b, &a)] {
            let source = src.confidentiality().unwrap();
            let destination = dst.confidentiality().unwrap();
            let folder = dst.node_by_id(fsync_tree::ROOT).await.unwrap().unwrap();
            let old = put(src, "/Original.bin", b"outdated text").await;
            let stale = old.read_snapshot().await.unwrap().0.version.unwrap();
            let payload = data("cover many pieces", 4_297_674);
            let file = put(src, "/Original.bin", &payload).await;
            let version = file.read_snapshot().await.unwrap().0.version.unwrap();
            assert!(
                file.copy_file_to(stale, &folder, "Copy.bin", destination)
                    .await
                    .is_err()
            );
            assert!(
                file.copy_file_to(version, &folder, "Copy.bin", source)
                    .await
                    .is_err()
            );
            assert!(dst.node("/Copy.bin").await.unwrap().is_none());
            let copy = file
                .copy_file_to(version, &folder, "Copy.bin", destination)
                .await
                .unwrap();
            assert_ne!(copy.id(), file.id());
            assert!(
                file.copy_file_to(version, &folder, "Copy.bin", destination)
                    .await
                    .is_err()
            );
            let original = src.doc("/Agenda").await.unwrap();
            let (stale, _) = original.read_revision().await.unwrap();
            original
                .edit(&[
                    Edit::Splice {
                        at: 0,
                        delete: 0,
                        insert: "Plan".into(),
                    },
                    Edit::Format {
                        start: 0,
                        end: 4,
                        style: Style::Bold,
                        enabled: true,
                    },
                    Edit::Field {
                        key: "owner".into(),
                        value: Some("Robin".into()),
                    },
                    Edit::InsertItem {
                        at: 0,
                        value: "Draft".into(),
                    },
                ])
                .await
                .unwrap();
            let (revision, base) = original.read_revision().await.unwrap();
            assert!(
                original
                    .copy_to(stale, &folder, "New agenda", destination)
                    .await
                    .is_err()
            );
            assert!(
                original
                    .copy_to(revision, &folder, "New agenda", source)
                    .await
                    .is_err()
            );
            let copied = original
                .copy_to(revision, &folder, "New agenda", destination)
                .await
                .unwrap();
            let saved = copied.read().await.unwrap();
            assert_eq!(saved.runs, base.runs);
            assert_eq!(saved.fields, base.fields);
            assert_eq!(saved.items, base.items);
            assert_ne!(saved.frontier, base.frontier);
            copied
                .edit_text_at(&saved.frontier, "New plan")
                .await
                .unwrap();
            owner.flush().await;
            assert!(copy.read_all().await.unwrap() == payload);
            assert_eq!(copied.read().await.unwrap().text(), "New plan");
            assert_eq!(original.read().await.unwrap(), base);
            assert_eq!(copy.versions().await.unwrap().len(), 1);
        }
    });
}

#[test]
fn identical_offline_files_survive_separate_upload_receipts() {
    run_local(async {
        let env = TestEnv::start(plaintext_login_options()).await;
        let user = env.person("revisions@example.org");
        let owner = env.account(&user, "Owner", DeviceOpts::http_only()).await;
        let home = owner
            .sync
            .home(HOME, Confidentiality::Plaintext)
            .await
            .unwrap();
        owner.flush().await;
        owner.net.set_offline(true);
        let payload = data("identical uploads", 1_100_000);
        for path in ["/First.odt", "/Second.odt"] {
            put(&home, path, &payload).await;
        }
        for path in ["/Empty.txt", "/Blank.txt"] {
            put(&home, path, b"").await;
        }
        drop(home);
        let owner = owner.restart(&env).await;
        owner.net.set_offline(false);
        owner.flush().await;
        let home = owner
            .sync
            .home(HOME, Confidentiality::Plaintext)
            .await
            .unwrap();
        assert!(home.pending().await.unwrap().is_empty());
        for path in ["/First.odt", "/Second.odt", "/Empty.txt", "/Blank.txt"] {
            let file = home.node(path).await.unwrap().unwrap();
            let bytes = file.read_all().await.unwrap();
            assert!(
                bytes
                    == if path.ends_with(".odt") {
                        &payload[..]
                    } else {
                        &[][..]
                    }
            );
        }
    });
}

#[cfg(target_os = "linux")]
fn native_options(dir: &tempfile::TempDir) -> TestOptions {
    native_options_on(dir, None)
}

#[cfg(target_os = "linux")]
fn native_options_on(dir: &tempfile::TempDir, mount: Option<&Mounted>) -> TestOptions {
    let mut opts = TestOptions::default();
    pool_config(&mut opts, dir, "native", mount);
    let policy = &mut opts.config.as_mut().unwrap().spaces;
    policy.allow_plaintext = true;
    policy.home = Confidentiality::Plaintext;
    policy.plaintext_login = true;
    opts
}

#[cfg(target_os = "linux")]
#[test]
fn native_approval() {
    use fsync_client::{Layout, Publication};
    run_local(async {
        let dir = tempfile::tempdir().unwrap();
        let opts = native_options(&dir);
        let env = TestEnv::start(opts.clone()).await;
        let person = env.person("owner@example.org");
        let device = env.device(&person, "Home", DeviceOpts::http_only()).await;
        device.sync.sign_in_plaintext().await.unwrap();
        let a = device
            .sync
            .home(HOME, Confidentiality::Plaintext)
            .await
            .unwrap();
        let waiting = a.storage_status().await.unwrap();
        assert_eq!(waiting.layout, Layout::Native);
        assert_eq!(waiting.state, Publication::AwaitingApproval);
        assert!(waiting.can_activate && waiting.writer.is_none());
        let active = a.enable_native().await.unwrap();
        let id = active.writer.unwrap();
        assert_eq!(active.state, Publication::Pending);
        assert_eq!(a.machine_members().unwrap()[0].account_id, id);
        assert!(!active.can_activate);
        assert_eq!(device.sync.machines().list().await.unwrap().len(), 1);
        let workers = fsync_server::Workers::new(env.server.server().state().clone());
        assert_eq!(
            workers
                .run(fsync_server::Worker::NativeFiles)
                .await
                .unwrap()
                .count(fsync_server::Worker::NativeFiles),
            1
        );
        let ready = a.storage_status().await.unwrap();
        assert_eq!(ready.state, Publication::Published, "{ready:?}");
        assert_eq!(ready.published, Some(ready.head));
        drop(workers);
        let other = env.person("vault@example.org");
        let vault = env.account(&other, "Vault", DeviceOpts::http_only()).await;
        let b = vault
            .sync
            .home("Vault", Confidentiality::E2ee)
            .await
            .unwrap();
        assert!(b.enable_native().await.is_err());
        assert!(b.storage_status().await.unwrap().writer.is_none());
        assert!(b.machine_members().unwrap().is_empty());
        drop((a, b));
        drop(vault.stop().await);
        let stopped = device.stop().await;
        let server = Rc::try_unwrap(env.server).unwrap_or_else(|_| panic!("server still borrowed"));
        let env = TestEnv {
            server: Rc::new(server.restart(opts).await.unwrap()),
        };
        let device = stopped.start(&env).await;
        let a = device
            .sync
            .home(HOME, Confidentiality::Plaintext)
            .await
            .unwrap();
        assert_eq!(a.storage_status().await.unwrap().writer, Some(id));
        let replicas = env
            .server
            .data_dir
            .path()
            .join("native-replicas")
            .join(a.id().to_hex());
        let first = replicas.join(id.to_hex());
        assert!(first.is_dir());
        assert_eq!(env.server.sweep_native_replicas().await.unwrap(), 0);
        let other = replicas.join("ab".repeat(32));
        std::fs::create_dir(&other).unwrap();
        std::fs::write(other.join("unrelated"), b"untouched").unwrap();
        let held = fsync_client_native::FileStore::open(&first).unwrap();
        device.sync.machines().revoke(id).await.unwrap();
        let revoked = a.storage_status().await.unwrap();
        assert_eq!(revoked.state, Publication::Paused);
        assert!(revoked.can_activate);
        assert!(revoked.writer.is_none());
        assert_eq!(env.server.sweep_native_replicas().await.unwrap(), 0);
        assert!(first.is_dir());
        drop(held);
        assert_eq!(env.server.sweep_native_replicas().await.unwrap(), 1);
        assert!(!first.exists());
        // A process stopped between moving a discarded store aside and
        // deleting it. The next sweep removes only that private store.
        let abandoned = first.with_extension("discarded");
        drop(fsync_client_native::FileStore::open(&abandoned).unwrap());
        assert_eq!(env.server.sweep_native_replicas().await.unwrap(), 1);
        assert!(!abandoned.exists());
        assert_eq!(
            std::fs::read(other.join("unrelated")).unwrap(),
            b"untouched"
        );
        let renewed = a.enable_native().await.unwrap().writer.unwrap();
        assert_ne!(id, renewed);
        put(&a, "/After.txt", b"new service").await;
        device.flush().await;
        let ready = published(&env, &a).await;
        assert_eq!(ready.writer, Some(renewed));
        assert_eq!(a.machine_members().unwrap()[0].account_id, renewed);
        assert_eq!(env.server.sweep_native_replicas().await.unwrap(), 0);
        assert!(replicas.join(renewed.to_hex()).is_dir());
    });
}

#[cfg(target_os = "linux")]
async fn restored_tree(
    env: &TestEnv,
    id: SpaceId,
    approve: Option<&str>,
) -> Result<fsync_server::pools::RestoreReview, fsync_server::StorageOpenError> {
    let st = env.server.server().state();
    fsync_server::pools::verify_native_restore(&st.cfg, st.meta.clone(), &id.to_hex(), approve)
        .await
}

#[cfg(target_os = "linux")]
async fn native_scan(env: &TestEnv, space: &fsync_client::Space) -> fsync_client::StorageStatus {
    use fsync_server::{Worker, Workers};
    // TestServer starts the listener asynchronously. Direct worker calls
    // must wait for PostgreSQL admission, especially with a warm SDK cache.
    let _ = space.storage_status().await.unwrap();
    // The longest default pause of an idle or failing tree.
    env.advance(std::time::Duration::from_secs(61));
    let workers = Workers::new(env.server.server().state().clone());
    // Another space (for instance the encrypted vault) may also be due.
    let count = workers
        .run(Worker::NativeFiles)
        .await
        .unwrap()
        .count(Worker::NativeFiles);
    assert!(count > 0, "expected a due scan");
    let checked = space.storage_status().await.unwrap();
    if checked.state == fsync_client::Publication::Published {
        assert!(checked.checked_ms.is_some_and(|t| t > 0));
    }
    checked
}

#[cfg(target_os = "linux")]
async fn published(env: &TestEnv, space: &fsync_client::Space) -> fsync_client::StorageStatus {
    let state = native_scan(env, space).await;
    assert_eq!(
        state.state,
        fsync_client::Publication::Published,
        "{state:?}"
    );
    assert_eq!(state.published, Some(state.head));
    state
}

/// Publication has to settle around files which Sync leaves alone, also
/// when both sides use such a name.
#[cfg(target_os = "linux")]
#[test]
fn native_nas_metadata_is_left_alone() {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    run_local(async {
        let temp = tempfile::tempdir().unwrap();
        let env = TestEnv::start(native_options(&temp)).await;
        let device = env
            .device(
                &env.person("metadata@example.org"),
                "Web",
                DeviceOpts::http_only(),
            )
            .await;
        device.sync.sign_in_plaintext().await.unwrap();
        let a = device
            .sync
            .home(HOME, Confidentiality::Plaintext)
            .await
            .unwrap();
        let root = temp
            .path()
            .join("private/spaces")
            .join(a.id().to_hex())
            .join("files");
        put(&a, "/Plans/a.txt", b"plan").await;
        device.flush().await;
        a.enable_native().await.unwrap();
        published(&env, &a).await;
        fs::create_dir_all(root.join("#recycle/old")).unwrap();
        fs::write(root.join("#recycle/old/b.txt"), b"deleted on the NAS").unwrap();
        fs::write(root.join("Plans/.DS_Store"), b"Finder").unwrap();
        fs::set_permissions(&root, fs::Permissions::from_mode(0o2770)).unwrap();
        // Drive has its own file under a name that is taken on the NAS.
        put(&a, "/Plans/.DS_Store", b"from Drive").await;
        put(&a, "/New/c.txt", b"new").await;
        device.flush().await;
        native_scan(&env, &a).await;
        published(&env, &a).await;
        device.flush().await;
        let mode = fs::metadata(root.join("New")).unwrap().permissions().mode();
        assert_eq!(mode & 0o7777, 0o2770);
        assert!(a.node("/#recycle").await.unwrap().is_none());
        let copies: Vec<_> = fs::read_dir(root.join("Plans"))
            .unwrap()
            .map(|e| fs::read(e.unwrap().path()).unwrap())
            .collect();
        assert!(copies.contains(&b"Finder".to_vec()));
        assert!(copies.contains(&b"from Drive".to_vec()));

        // The folder leaves Drive for good. The NAS keeps its own file.
        fs::write(root.join("New/.DS_Store"), b"Finder").unwrap();
        let folder = a.node("/New").await.unwrap().unwrap();
        folder.delete().await.unwrap();
        device.flush().await;
        for _ in 0..2 {
            published(&env, &a).await;
            device.flush().await;
            assert!(a.node("/New").await.unwrap().is_none());
            assert!(!root.join("New/c.txt").exists());
            assert_eq!(fs::read(root.join("New/.DS_Store")).unwrap(), b"Finder");
        }
        put(&a, "/New/d.txt", b"back").await;
        device.flush().await;
        native_scan(&env, &a).await;
        published(&env, &a).await;
        assert_eq!(fs::read(root.join("New/d.txt")).unwrap(), b"back");
        assert_eq!(
            fs::read(root.join("#recycle/old/b.txt")).unwrap(),
            b"deleted on the NAS"
        );
    });
}

#[cfg(target_os = "linux")]
#[test]
fn native_disk_roundtrip() {
    use fsync_client::Publication;
    use std::fs;
    run_local(async {
        let temp = tempfile::tempdir().unwrap();
        let opts = native_options(&temp);
        let env = TestEnv::start(opts.clone()).await;
        let device = env
            .device(
                &env.person("publisher@example.org"),
                "Web",
                DeviceOpts::http_only(),
            )
            .await;
        device.sync.sign_in_plaintext().await.unwrap();
        let a = device
            .sync
            .home(HOME, Confidentiality::Plaintext)
            .await
            .unwrap();
        let sid = a.id();
        let root = temp
            .path()
            .join("private/spaces")
            .join(sid.to_hex())
            .join("files");
        let original = data("report", 2_510_001);
        let n = put(&a, FILE, &original).await;
        device.flush().await;
        assert!(!root.exists());
        let writer = a.enable_native().await.unwrap().writer.unwrap();
        let state = published(&env, &a).await;
        let pdf = root.join(&FILE[1..]);
        assert!(fs::read(&pdf).unwrap() == original);
        assert_eq!(fs::read_dir(&root).unwrap().count(), 1);
        let first = state.head;
        assert_eq!(
            published(&env, &a).await.head,
            first,
            "re-imported own publication"
        );
        let id = n.id();
        fs::rename(&pdf, root.join("April.pdf")).unwrap();
        fs::write(root.join("April.pdf"), b"edited by NAS").unwrap();
        fs::create_dir(root.join("Photos")).unwrap();
        fs::write(root.join("Photos/Trip.jpg"), b"uploaded externally").unwrap();
        published(&env, &a).await;
        device.flush().await;
        assert_eq!(n.id(), a.node("/April.pdf").await.unwrap().unwrap().id());
        assert_eq!(n.read_all().await.unwrap(), b"edited by NAS");
        assert_eq!(n.conflicts().await.unwrap()[0].author, writer);
        assert_eq!(
            a.node("/Photos/Trip.jpg")
                .await
                .unwrap()
                .unwrap()
                .read_all()
                .await
                .unwrap(),
            b"uploaded externally"
        );
        fs::write(root.join("April.pdf"), b"second NAS edit").unwrap();
        n.write(
            PutSource::Bytes(b"web changed first".to_vec()),
            Default::default(),
        )
        .await
        .unwrap();
        device.flush().await;
        assert_eq!(
            a.storage_status().await.unwrap().state,
            Publication::Pending
        );
        published(&env, &a).await;
        device.flush().await;
        let conflicts = n.conflicts().await.unwrap();
        assert_eq!(conflicts.len(), 2);
        let mut copies = Vec::new();
        for h in &conflicts {
            copies.push(n.at(h.id).await.unwrap().read_all().await.unwrap());
        }
        assert!(copies.contains(&b"web changed first".to_vec()));
        assert!(copies.contains(&b"second NAS edit".to_vec()));
        let web = conflicts.iter().find(|c| c.author != writer).unwrap().id;
        n.resolve(web).await.unwrap();
        n.rename("April final.pdf").await.unwrap();
        device.flush().await;
        published(&env, &a).await;
        assert!(!root.join("April.pdf").exists());
        assert_eq!(
            fs::read(root.join("April final.pdf")).unwrap(),
            b"web changed first"
        );
        // Restart from a cold replica, without losing receipts.
        drop((n, a));
        let stopped = device.stop().await;
        let private = env
            .server
            .server()
            .state()
            .cfg
            .data_dir
            .join("native-replicas")
            .join(sid.to_hex());
        fs::rename(&private, private.with_file_name("offline-writer")).unwrap();
        let mut opts = opts;
        opts.initial_offset_ms = env.server.clock.offset_ms();
        let server = Rc::try_unwrap(env.server).unwrap_or_else(|_| panic!("server borrowed"));
        let env = TestEnv {
            server: Rc::new(server.restart(opts).await.unwrap()),
        };
        let device = stopped.start(&env).await;
        let a = device
            .sync
            .home(HOME, Confidentiality::Plaintext)
            .await
            .unwrap();
        let n = a.node_by_id(id).await.unwrap().unwrap();
        fs::write(root.join("April final.pdf"), b"changed during restart").unwrap();
        published(&env, &a).await;
        device.flush().await;
        assert_eq!(n.read_all().await.unwrap(), b"changed during restart");
        fs::remove_file(root.join("April final.pdf")).unwrap();
        std::os::unix::fs::symlink(temp.path(), root.join("unsupported")).unwrap();
        assert_eq!(native_scan(&env, &a).await.state, Publication::Failed);
        device.flush().await;
        assert!(a.node("/April final.pdf").await.unwrap().is_some());
        fs::remove_file(root.join("unsupported")).unwrap();
        // The first scan already saw that this file was missing.
        published(&env, &a).await;
        device.flush().await;
        assert!(a.node("/April final.pdf").await.unwrap().is_none());
        assert!(
            !n.restore_from_trash().await.unwrap(),
            "restored at original path"
        );
        device.flush().await;
        published(&env, &a).await;
        assert_eq!(
            fs::read(root.join("April final.pdf")).unwrap(),
            b"changed during restart"
        );
        fs::rename(&root, root.with_file_name("removed")).unwrap();
        fs::create_dir(&root).unwrap();
        for _ in 0..2 {
            assert_eq!(native_scan(&env, &a).await.state, Publication::Failed);
        }
        device.flush().await;
        assert_eq!(n.read_all().await.unwrap(), b"changed during restart");
    });
}

/// Regression: a server queued an import and lost its lease before sending it. After
/// another server imported newer files, the first one committed its old queue on top.
#[cfg(target_os = "linux")]
#[test]
fn native_failover_ignores_a_stale_queue() {
    use fsync_client::{Clock, Host, SyncConfig, Transport, TransportError};
    use std::fs;

    struct Cut;
    impl Transport for Cut {
        type Realtime = NoSocket;
        async fn http(
            &self,
            _: fsync_client::HttpRequest,
        ) -> Result<fsync_client::HttpResponse, TransportError> {
            Err(TransportError::Unavailable("cut".into()))
        }
        async fn connect_realtime(&self, _: &str) -> Result<NoSocket, TransportError> {
            Err(TransportError::Unsupported)
        }
    }
    struct NoSocket;
    impl fsync_client::RealtimeConnection for NoSocket {
        async fn send(&self, _: Vec<u8>) -> Result<(), TransportError> {
            Err(TransportError::Unsupported)
        }
        async fn recv(&self) -> Result<Option<Vec<u8>>, TransportError> {
            Ok(None)
        }
        async fn close(&self) {}
    }
    struct Fixed(u64);
    impl Clock for Fixed {
        fn now_unix_ms(&self) -> u64 {
            self.0
        }
        async fn sleep_ms(&self, _: u64) {}
    }

    run_local(async {
        let temp = tempfile::tempdir().unwrap();
        let env = TestEnv::start(native_options(&temp)).await;
        let person = env.person("failover@example.org");
        let device = env.device(&person, "Web", DeviceOpts::http_only()).await;
        device.sync.sign_in_plaintext().await.unwrap();
        let space = device
            .sync
            .home(HOME, Confidentiality::Plaintext)
            .await
            .unwrap();
        let id = space.id();
        let root = temp
            .path()
            .join("private/spaces")
            .join(id.to_hex())
            .join("files");
        let writer = space.enable_native().await.unwrap().writer.unwrap();
        published(&env, &space).await;
        fs::write(root.join("edited.txt"), b"first").unwrap();
        published(&env, &space).await;

        // Server A reads two changes, queues them and loses its connection.
        let state = env.server.server().state().clone();
        let first = state.cfg.data_dir.join("native-replicas").join(id.to_hex());
        {
            let mut cfg = SyncConfig::new(
                state.cfg.public_url.trim_end_matches('/'),
                DeviceOpts::default().namespace,
                "org.fsync.native.v1",
                "Native files",
            );
            cfg.allow_http = true;
            let store = fsync_client_native::FileStore::open(first.join(writer.to_hex())).unwrap();
            let clock = Fixed(state.now_ms() as u64);
            let sync = fsync_client::Sync::open(cfg, Host::new(Cut, store, clock))
                .await
                .unwrap();
            let replica = sync.space_by_id(id).await.unwrap();
            let bytes = |b: &[u8]| PutSource::Bytes(b.to_vec());
            replica
                .put("/new.txt", bytes(b"stale new file"), Default::default())
                .await
                .unwrap();
            replica
                .put("/edited.txt", bytes(b"stale edit"), Default::default())
                .await
                .unwrap();
            assert!(!sync.pending_writes().await.unwrap().is_empty());
        }

        // Server B takes over with its own data directory and a newer tree.
        let parked = first.with_file_name("server-a");
        fs::rename(&first, &parked).unwrap();
        fs::write(root.join("new.txt"), b"current new file").unwrap();
        fs::write(root.join("edited.txt"), b"current edit").unwrap();
        let state = published(&env, &space).await;

        // The lease returns to A with its old queue.
        fs::remove_dir_all(&first).unwrap();
        fs::rename(&parked, &first).unwrap();
        fs::write(root.join("later.txt"), b"found by A").unwrap();
        let back = published(&env, &space).await;
        assert!(back.head > state.head);
        device.flush().await;
        let mut names: Vec<_> = space
            .list("/")
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect();
        names.sort();
        assert_eq!(names, ["edited.txt", "later.txt", "new.txt"]);
        for (name, text) in [
            ("new.txt", "current new file"),
            ("edited.txt", "current edit"),
            ("later.txt", "found by A"),
        ] {
            let node = space.node(&format!("/{name}")).await.unwrap().unwrap();
            assert_eq!(node.read_all().await.unwrap(), text.as_bytes());
            assert!(node.conflicts().await.unwrap().len() <= 1, "{name}");
            assert_eq!(fs::read(root.join(name)).unwrap(), text.as_bytes());
        }
        assert_eq!(fs::read_dir(first).unwrap().count(), 1, "leftover replica");
    });
}

#[cfg(target_os = "linux")]
mod native_peer {
    use super::*;
    use object_store::{ObjectStoreExt, aws::AmazonS3, path::Path};
    use std::{fs, path::PathBuf};
    pub(super) enum Volume {
        Disk(PathBuf),
        Bucket(Box<AmazonS3>, String),
    }
    impl Volume {
        pub fn for_options(opts: &TestOptions, root: std::path::PathBuf) -> Self {
            let Some(cfg) = opts.config.as_ref().and_then(|c| c.s3.as_ref()) else {
                return Self::Disk(root.join("spaces"));
            };
            let secret = |file: &Option<PathBuf>| {
                fs::read_to_string(file.as_ref().unwrap())
                    .unwrap()
                    .trim()
                    .to_owned()
            };
            let store = object_store::aws::AmazonS3Builder::new()
                .with_endpoint(cfg.endpoint.as_ref().unwrap())
                .with_bucket_name(&cfg.bucket)
                .with_region(&cfg.region)
                .with_allow_http(cfg.allow_http)
                .with_access_key_id(secret(&cfg.access_key_id_file))
                .with_secret_access_key(secret(&cfg.secret_access_key_file))
                .build()
                .unwrap();
            Self::Bucket(Box::new(store), cfg.prefix.clone())
        }
        // Keep the source entirely outside the publisher's private prefix.
        pub fn independent(&self, id: SpaceId) -> (Self, String) {
            match self {
                Self::Disk(root) => {
                    let sibling = root.parent().unwrap().with_file_name("existing");
                    let path = sibling.join(format!("{id}/files"));
                    fs::create_dir_all(path.join("Reports")).unwrap();
                    (
                        Self::Disk(sibling),
                        path.canonicalize().unwrap().to_str().unwrap().into(),
                    )
                }
                Self::Bucket(s, prefix) => {
                    let sibling = format!("{prefix}-existing");
                    let path = format!("{sibling}/spaces/{id}/files");
                    (Self::Bucket(s.clone(), sibling), path)
                }
            }
        }
        pub async fn read(&self, id: SpaceId, path: &str) -> Option<Vec<u8>> {
            self.read_in(id, "files", path).await
        }
        pub async fn read_in(&self, id: SpaceId, tree: &str, path: &str) -> Option<Vec<u8>> {
            match self {
                Self::Disk(root) => match fs::read(root.join(format!("{id}/{tree}/{path}"))) {
                    Ok(bytes) => Some(bytes),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
                    Err(e) => panic!("read independent file: {e}"),
                },
                Self::Bucket(s, prefix) => {
                    let path = Path::parse(format!("{prefix}/spaces/{id}/{tree}/{path}")).unwrap();
                    match s.get(&path).await {
                        Ok(response) => Some(response.bytes().await.unwrap().to_vec()),
                        Err(object_store::Error::NotFound { .. }) => None,
                        Err(_) => panic!("failed independent bucket read"),
                    }
                }
            }
        }
        pub async fn write(&self, id: SpaceId, path: &str, bytes: Option<Vec<u8>>) {
            match self {
                Self::Disk(root) => {
                    let key = root.join(format!("{id}/files/{path}"));
                    if let Some(bytes) = bytes {
                        fs::write(key, bytes).unwrap();
                    } else {
                        fs::remove_file(key).unwrap();
                    }
                }
                Self::Bucket(s, prefix) => {
                    let key = Path::parse(format!("{prefix}/spaces/{id}/files/{path}")).unwrap();
                    if let Some(bytes) = bytes {
                        s.put(&key, bytes.into()).await.unwrap();
                    } else {
                        s.delete(&key).await.unwrap();
                    }
                }
            }
        }
    }
}

/// A prefix created by another S3 client can be replaced by an object
/// with exactly the same key. No private marker was present in this case.
#[cfg(target_os = "linux")]
async fn bucket_type_replacements(
    env: &TestEnv,
    space: &fsync_client::Space,
    device: &fsync_e2e::TestDevice,
    volume: &native_peer::Volume,
) {
    if !matches!(volume, native_peer::Volume::Bucket(..)) {
        return;
    }
    let id = space.id();
    use crate::util::read;
    for name in ["Made in Drive", "Kept"] {
        let path = format!("/{name}");
        if name == "Kept" {
            volume
                .write(id, "Kept/Child", Some(b"child".to_vec()))
                .await;
            published(env, space).await;
            device.flush().await;
            space
                .node("/Kept/Child")
                .await
                .unwrap()
                .unwrap()
                .delete()
                .await
                .unwrap();
        } else {
            space.mkdir(&path).await.unwrap();
        }
        device.flush().await;
        published(env, space).await;
        assert_eq!(
            volume.read_in(id, "directories", name).await,
            Some(Vec::new())
        );
        let folder = space.node(&path).await.unwrap().unwrap();
        volume.write(id, name, Some(b"outside".to_vec())).await;
        let first = native_scan(env, space).await;
        assert!(first.issues.is_empty(), "{first:?}");
        device.flush().await;
        assert_eq!(space.node(&path).await.unwrap().unwrap().id(), folder.id());
        assert!(volume.read_in(id, "directories", name).await.is_some());
        published(env, space).await;
        device.flush().await;
        assert_eq!(read(space, &path).await.unwrap(), b"outside");
        assert!(volume.read_in(id, "directories", name).await.is_none());
        space
            .node(&path)
            .await
            .unwrap()
            .unwrap()
            .delete()
            .await
            .unwrap();
        device.flush().await;
        published(env, space).await;
        assert!(volume.read(id, name).await.is_none());
    }

    // The folder holds a document and cannot safely be replaced. Once
    // reported, an identical listing should not reload its whole space.
    space.doc("/In use/Plan").await.unwrap();
    device.flush().await;
    published(env, space).await;
    volume
        .write(id, "In use", Some(b"replacement".to_vec()))
        .await;
    let rows = || {
        env.server
            .server()
            .state()
            .pools
            .view_rows
            .load(std::sync::atomic::Ordering::Relaxed)
    };
    let before = rows();
    for _ in 0..2 {
        let scan = native_scan(env, space).await;
        assert!(scan.issues.iter().any(|i| i.path == "In use"), "{scan:?}");
    }
    let after = rows();
    assert!(after > before);
    native_scan(env, space).await;
    assert_eq!(rows(), after, "unchanged collision");
    assert!(volume.read_in(id, "directories", "In use").await.is_some());
    space
        .node("/In use/Plan")
        .await
        .unwrap()
        .unwrap()
        .delete()
        .await
        .unwrap();
    device.flush().await;
    native_scan(env, space).await;
    published(env, space).await;
    device.flush().await;
    assert_eq!(read(space, "/In use").await.unwrap(), b"replacement");
    space
        .node("/In use")
        .await
        .unwrap()
        .unwrap()
        .delete()
        .await
        .unwrap();
    device.flush().await;
    published(env, space).await;
    // An unusable key below a marker also keeps the folder in place.
    // Wait for the object listing to change before loading the tree again.
    space.mkdir("/Blocked").await.unwrap();
    device.flush().await;
    published(env, space).await;
    let bad = r"Blocked/bad\name";
    volume.write(id, bad, Some(b"keep".to_vec())).await;
    volume.write(id, "Blocked", Some(b"new".to_vec())).await;
    for _ in 0..2 {
        let scan = native_scan(env, space).await;
        assert!(scan.issues.iter().any(|i| i.path == bad), "{scan:?}");
    }
    let after = rows();
    native_scan(env, space).await;
    assert_eq!(rows(), after, "unchanged unusable key");
    assert!(volume.read_in(id, "directories", "Blocked").await.is_some());
    assert_eq!(volume.read(id, bad).await.unwrap(), b"keep");
    volume.write(id, bad, None).await;
    native_scan(env, space).await;
    published(env, space).await;
    device.flush().await;
    assert_eq!(read(space, "/Blocked").await.unwrap(), b"new");
    space
        .node("/Blocked")
        .await
        .unwrap()
        .unwrap()
        .delete()
        .await
        .unwrap();
    device.flush().await;
    published(env, space).await;

    let mut previous = "Report";
    volume
        .write(id, previous, Some(previous.as_bytes().to_vec()))
        .await;
    published(env, space).await;
    device.flush().await;
    for next in ["Report/Final", "Report"] {
        volume.write(id, next, Some(next.as_bytes().to_vec())).await;
        // An ambiguous listing isn't evidence of a replacement.
        let collision = native_scan(env, space).await;
        assert!(collision.issues.iter().any(|issue| issue.path == "Report"));
        volume.write(id, previous, None).await;
        let first = native_scan(env, space).await;
        assert!(first.issues.is_empty(), "{first:?}");
        device.flush().await;
        assert_eq!(
            read(space, &format!("/{previous}")).await.unwrap(),
            previous.as_bytes()
        );
        published(env, space).await;
        device.flush().await;
        assert_eq!(
            read(space, &format!("/{next}")).await.unwrap(),
            next.as_bytes()
        );
        previous = next;
    }
    space
        .node("/Report")
        .await
        .unwrap()
        .unwrap()
        .delete()
        .await
        .unwrap();
    device.flush().await;
    published(env, space).await;
}

/// Drive can reuse a name before the next scan. Retire the old copy
/// before publishing the replacement and any of its children.
#[cfg(target_os = "linux")]
async fn drive_type_replacements(
    env: &TestEnv,
    space: &fsync_client::Space,
    device: &fsync_e2e::TestDevice,
    volume: &native_peer::Volume,
) {
    let id = space.id();
    let first = put(space, "/Swap", b"one").await;
    device.flush().await;
    published(env, space).await;
    assert_eq!(volume.read(id, "Swap").await.unwrap(), b"one");
    first.delete().await.unwrap();
    let folder = space.mkdir("/Swap").await.unwrap();
    put(space, "/Swap/sub/child", b"nested").await;
    device.flush().await;
    published(env, space).await;
    assert_eq!(volume.read(id, "Swap/sub/child").await.unwrap(), b"nested");
    folder.delete().await.unwrap();
    let last = put(space, "/Swap", b"two").await;
    device.flush().await;
    published(env, space).await;
    assert_eq!(volume.read(id, "Swap").await.unwrap(), b"two");
    last.delete().await.unwrap();
    device.flush().await;
    published(env, space).await;
}

/// No marker exists for these two prefixes. Removing the last object
/// through Drive must leave both folders in place across later scans.
#[cfg(target_os = "linux")]
async fn empty_bucket_folder(
    env: &TestEnv,
    space: &fsync_client::Space,
    device: &fsync_e2e::TestDevice,
    volume: &native_peer::Volume,
) {
    if !matches!(volume, native_peer::Volume::Bucket(..)) {
        return;
    }
    let id = space.id();
    let path = "Imports/Reports/Only.txt";
    volume.write(id, path, Some(b"only file".to_vec())).await;
    published(env, space).await;
    device.flush().await;
    let reports = space.node("/Imports/Reports").await.unwrap().unwrap();
    let file = space.node(&format!("/{path}")).await.unwrap().unwrap();
    file.delete().await.unwrap();
    device.flush().await;
    for pass in 0..4 {
        native_scan(env, space).await;
        device.flush().await;
        let current = space.node("/Imports/Reports").await.unwrap();
        assert_eq!(
            current.map(|n| n.id()),
            Some(reports.id()),
            "lost empty folder on pass {pass}"
        );
        assert!(volume.read(id, path).await.is_none());
    }
    published(env, space).await;
    restored_tree(env, id, None).await.unwrap();
    space
        .node("/Imports")
        .await
        .unwrap()
        .unwrap()
        .delete()
        .await
        .unwrap();
    device.flush().await;
    published(env, space).await;
}

#[cfg(target_os = "linux")]
async fn check_native_rows(env: &TestEnv, id: SpaceId, writing: usize) {
    use fsync_server::store::{Dir, KeyRange, Table};
    run_read(env.server.server().state().meta.clone(), move |tx| {
        // Servers released before the export journal decode every
        // native/path row as a receipt, including during a rolling update.
        let prefix = [b"native/path/1/".as_slice(), &id.0].concat();
        for (key, _) in tx.scan(
            Table::Host,
            KeyRange::prefix(&prefix, &mut Vec::new()),
            256,
            Dir::Asc,
        )? {
            assert_eq!(
                key.len(),
                prefix.len() + 32,
                "unexpected row beside a receipt"
            );
        }
        let prefix = [b"native/writing/1/".as_slice(), &id.0].concat();
        let rows = tx.scan(
            Table::Host,
            KeyRange::prefix(&prefix, &mut Vec::new()),
            256,
            Dir::Asc,
        )?;
        assert_eq!(rows.len(), writing);
        Ok::<_, StoreError>(())
    })
    .await
    .unwrap();
}

/// Lose the next response after the bytes reach the volume. The worker
/// signals that point before it checks the response channel. Let the scan
/// finish, then verify both the signal and the unfinished journal entry.
#[cfg(target_os = "linux")]
async fn interrupt_export(env: &TestEnv, space: &fsync_client::Space) {
    let id = space.id();
    let (mut landed, lose_reply) = env.server.pause_native_write(id.0);
    drop(lose_reply);
    let status = native_scan(env, space).await;
    assert_eq!(
        landed.try_recv(),
        Ok(()),
        "expected a file write: {status:?}"
    );
    check_native_rows(env, id, 1).await;
}

/// A storage service can lose the response after accepting our write.
/// A later edit, rename or deletion must not resurrect the old path or
/// introduce an extra head. Actual changes on the mount still import.
#[cfg(target_os = "linux")]
async fn interrupted_exports(
    env: &TestEnv,
    space: &fsync_client::Space,
    device: &fsync_e2e::TestDevice,
    volume: &native_peer::Volume,
) {
    let id = space.id();
    let count = space.list("/").await.unwrap().len();
    for change in ["delete", "rename", "edit", "outside"] {
        let name = format!("lost-{change}.txt");
        let path = format!("/{name}");
        if matches!(change, "edit" | "outside") {
            put(space, &path, b"base").await;
            device.flush().await;
            published(env, space).await;
        }
        let file = put(space, &path, b"intermediate").await;
        device.flush().await;
        interrupt_export(env, space).await;
        assert_eq!(volume.read(id, &name).await.unwrap(), b"intermediate");
        if change == "edit" {
            // Simulate a crash under the first journal format.
            use fsync_server::{
                run_write,
                store::{Dir, KeyRange, Table},
            };
            run_write(env.server.server().state().meta.clone(), move |tx| {
                let prefix = [b"native/writing/1/".as_slice(), &id.0].concat();
                let mut rows = tx.scan(
                    Table::Host,
                    KeyRange::prefix(&prefix, &mut Vec::new()),
                    2,
                    Dir::Asc,
                )?;
                let (key, value) = rows.pop().unwrap();
                let old = [
                    b"native/path/1/".as_slice(),
                    &id.0,
                    &key[prefix.len()..],
                    b"/writing",
                ]
                .concat();
                tx.put(Table::Host, &old, &value)?;
                tx.delete(Table::Host, &key)?;
                Ok::<_, StoreError>(())
            })
            .await
            .unwrap();
        }
        assert!(restored_tree(env, id, None).await.is_err());
        match change {
            "delete" => file.delete().await.unwrap(),
            "rename" => file.rename("renamed.txt").await.unwrap(),
            "edit" => {
                put(space, &path, b"latest").await;
            }
            _ => volume.write(id, &name, Some(b"outside".to_vec())).await,
        }
        device.flush().await;
        published(env, space).await;
        device.flush().await;
        check_native_rows(env, id, 0).await;
        if matches!(change, "delete" | "rename") {
            assert!(volume.read(id, &name).await.is_none(), "{change}");
            assert!(space.node(&path).await.unwrap().is_none(), "{change}");
        }
        if change != "delete" {
            let heads = file.conflicts().await.unwrap();
            if change == "outside" {
                // Both versions descend from the last acknowledged copy.
                // There is no evidence that the outside edit saw our write.
                let mut copies = Vec::new();
                for head in heads {
                    copies.push(file.at(head.id).await.unwrap().read_all().await.unwrap());
                }
                copies.sort();
                assert_eq!(copies, [b"intermediate".to_vec(), b"outside".to_vec()]);
                assert_eq!(
                    volume.read(id, &name).await.unwrap(),
                    file.read_all().await.unwrap()
                );
            } else {
                let (target, expected): (&str, &[u8]) = if change == "rename" {
                    ("renamed.txt", b"intermediate")
                } else {
                    (&name, b"latest")
                };
                assert_eq!(volume.read(id, target).await.unwrap(), expected);
                assert_eq!(file.read_all().await.unwrap(), expected);
                assert_eq!(heads.len(), 1, "{change}");
            }
            file.delete().await.unwrap();
            device.flush().await;
            published(env, space).await;
        }
        assert_eq!(space.list("/").await.unwrap().len(), count, "{change}");
        restored_tree(env, id, None).await.unwrap();
    }
}

#[cfg(target_os = "linux")]
async fn native_conformance(mut opts: TestOptions, mount: Option<Mounted>) {
    let temp = tempfile::tempdir().unwrap();
    let external = native_peer::Volume::for_options(&opts, disk_root(&temp, mount.as_ref()));
    pool_config(&mut opts, &temp, "native", mount.as_ref());
    let cfg = opts.config.as_mut().unwrap();
    cfg.spaces.allow_plaintext = true;
    cfg.spaces.plaintext_login = true;
    cfg.spaces.home = Confidentiality::Plaintext;
    let env = TestEnv::start(opts.clone()).await;
    let person = env.person("native@example.org");
    let desktop = env
        .device(&person, "Desktop", DeviceOpts::http_only())
        .await;
    let peer = env.device(&person, "Web", DeviceOpts::http_only()).await;
    desktop.sync.sign_in_plaintext().await.unwrap();
    peer.sync.sign_in_plaintext().await.unwrap();
    let a = desktop
        .sync
        .home(HOME, Confidentiality::Plaintext)
        .await
        .unwrap();
    let s = a.id();
    let original = data("original", 3_517_808);
    let external_bytes = data("bucket", 1_057_107);
    let offline = data("desktop", 187_853);
    let n = put(&a, FILE, &original).await;
    let node = n.id();
    desktop.flush().await;
    let writer = a.enable_native().await.unwrap().writer.unwrap();
    let path = &FILE[1..];
    published(&env, &a).await;
    assert!(external.read(s, path).await.unwrap() == original);
    let review = restored_tree(&env, s, None).await.unwrap();
    assert!(!review.rebind_required);
    assert_eq!(
        (review.files, review.folders, review.bytes),
        (1, 1, original.len() as u64)
    );
    let b = peer
        .sync
        .home(HOME, Confidentiality::Plaintext)
        .await
        .unwrap();
    peer.flush().await;
    let m = b.node_by_id(node).await.unwrap().unwrap();
    let original_id = m.conflicts().await.unwrap()[0].id;
    desktop.net.set_offline(true);
    n.write(PutSource::Bytes(offline.clone()), Default::default())
        .await
        .unwrap();
    external.write(s, path, Some(external_bytes.clone())).await;
    published(&env, &b).await;
    peer.flush().await;
    assert!(m.read_all().await.unwrap() == external_bytes);
    assert_eq!(m.conflicts().await.unwrap()[0].author, writer);
    desktop.net.set_offline(false);
    desktop.flush().await;
    peer.flush().await;
    let heads = m.conflicts().await.unwrap();
    assert_eq!(heads.len(), 2);
    assert!(heads.iter().all(|v| v.parents == [original_id]));
    let old = heads.iter().find(|h| h.author != writer).unwrap().id;
    assert!(m.at(old).await.unwrap().read_all().await.unwrap() == offline);
    m.restore(original_id).await.unwrap();
    peer.flush().await;
    published(&env, &b).await;
    assert!(external.read(s, path).await.unwrap() == original);
    // Ordinary spelling, including characters encoded in HTTP request URLs.
    let moved = "Reports/Été #1 + 50%.pdf";
    m.rename("Été #1 + 50%.pdf").await.unwrap();
    peer.flush().await;
    published(&env, &b).await;
    assert!(external.read(s, path).await.is_none());
    assert!(external.read(s, moved).await.unwrap() == original);
    external
        .write(s, "Reports/Office.txt", Some(b"external create".to_vec()))
        .await;
    published(&env, &b).await;
    peer.flush().await;
    let doc = b.node("/Reports/Office.txt").await.unwrap().unwrap();
    assert_eq!(doc.read_all().await.unwrap(), b"external create");
    doc.delete().await.unwrap();
    peer.flush().await;
    published(&env, &b).await;
    assert!(external.read(s, "Reports/Office.txt").await.is_none());
    drop((n, m, doc, a, b));
    let stopped = peer.stop().await;
    let saved_primary = desktop.stop().await;
    opts.initial_offset_ms = env.server.clock.offset_ms();
    let server = Rc::try_unwrap(env.server).unwrap_or_else(|_| panic!("server borrowed"));
    let env = TestEnv {
        server: Rc::new(server.restart(opts.clone()).await.unwrap()),
    };
    let peer = stopped.start(&env).await;
    let b = peer
        .sync
        .home(HOME, Confidentiality::Plaintext)
        .await
        .unwrap();
    let after = published(&env, &b).await;
    assert_eq!(after.writer, Some(writer));
    assert!(external.read(s, moved).await.unwrap() == original);
    assert!(
        b.node_by_id(node)
            .await
            .unwrap()
            .unwrap()
            .read_all()
            .await
            .unwrap()
            == original
    );
    external.write(s, moved, None).await;
    assert_eq!(
        native_scan(&env, &b).await.state,
        fsync_client::Publication::Pending
    );
    published(&env, &b).await;
    peer.flush().await;
    assert!(b.node(&format!("/{moved}")).await.unwrap().is_none());
    interrupted_exports(&env, &b, &peer, &external).await;
    empty_bucket_folder(&env, &b, &peer, &external).await;
    drive_type_replacements(&env, &b, &peer, &external).await;
    bucket_type_replacements(&env, &b, &peer, &external).await;
    let check = b"visible only after approving the new destination";
    let fresh = put(&b, "/Keep.txt", check).await;
    peer.flush().await;
    published(&env, &b).await;
    let st = env.server.server().state();
    use fsync_server::pools::Layout;
    relocate(st, s, "archive", Layout::Native).await;
    let archive = temp
        .path()
        .join("archive/spaces")
        .join(s.to_hex())
        .join("files/Keep.txt");
    assert_eq!(
        b.storage_status().await.unwrap().state,
        fsync_client::Publication::AwaitingApproval
    );
    assert!(!archive.exists());
    assert!(!b.storage_status().await.unwrap().can_activate);
    assert!(b.enable_native().await.is_err());
    let desktop = saved_primary.start(&env).await;
    let a = desktop
        .sync
        .home(HOME, Confidentiality::Plaintext)
        .await
        .unwrap();
    assert!(a.storage_status().await.unwrap().can_activate);
    assert_eq!(a.enable_native().await.unwrap().writer, Some(writer));
    published(&env, &b).await;
    assert_eq!(std::fs::read(&archive).unwrap(), check);
    assert_eq!(external.read(s, "Keep.txt").await.unwrap(), check);
    external
        .write(s, "Keep.txt", Some(b"detached".to_vec()))
        .await;
    published(&env, &b).await;
    peer.flush().await;
    assert_eq!(fresh.read_all().await.unwrap(), check);
    relocate(st, s, "archive", Layout::Managed).await;
    let detached = b.storage_status().await.unwrap();
    assert_eq!(detached.state, fsync_client::Publication::Managed);
    assert!(detached.writer.is_none());
    assert_eq!(env.server.sweep_native_replicas().await.unwrap(), 1);
    assert_eq!(env.server.sweep_native_replicas().await.unwrap(), 0);
    assert_eq!(std::fs::read(&archive).unwrap(), check);
    assert_eq!(fresh.read_all().await.unwrap(), check);
    // Back to the first pool, where another program kept using the old files.
    relocate(st, s, "library", Layout::Native).await;
    a.enable_native().await.unwrap();
    published(&env, &b).await;
    let tree = "placement-2/files";
    assert_eq!(external.read_in(s, tree, "Keep.txt").await.unwrap(), check);
    assert_eq!(external.read(s, "Keep.txt").await.unwrap(), b"detached");
    put(&b, "/Later.txt", b"after the return").await;
    peer.flush().await;
    published(&env, &b).await;
    assert_eq!(
        external.read_in(s, tree, "Later.txt").await.unwrap(),
        b"after the return"
    );
    assert!(external.read(s, "Later.txt").await.is_none());
    relocate(st, s, "archive", Layout::Managed).await;
    drop((fresh, a, b));
    drop(peer.stop().await);
    native_import(env, desktop, opts, external).await;
}

#[cfg(target_os = "linux")]
async fn native_import(
    env: TestEnv,
    desktop: fsync_e2e::TestDevice,
    mut opts: TestOptions,
    external: native_peer::Volume,
) {
    use fsync_client::Publication;
    use std::fs;
    let space = desktop
        .sync
        .create_space_with_confidentiality("Import", Confidentiality::Plaintext)
        .await
        .unwrap();
    let id = space.id();
    let (source, root) = external.independent(id);
    let path = "Reports/May.txt";
    source.write(id, path, Some(b"first".to_vec())).await;
    let config = opts.config.as_ref().unwrap().storage_file.clone().unwrap();
    let pristine = fs::read_to_string(&config).unwrap();
    let assigned = format!(
        "{pristine}\n[imports.{id}]\nname='Archive'\nowner='{}'\npool='library'\nroot={root:?}\n",
        desktop.account()
    );
    fs::write(&config, assigned).unwrap();
    drop(space);
    let stopped = desktop.stop().await;
    opts.initial_offset_ms = env.server.clock.offset_ms();
    let server = Rc::try_unwrap(env.server).unwrap_or_else(|_| panic!("server borrowed"));
    let env = TestEnv {
        server: Rc::new(server.restart(opts.clone()).await.unwrap()),
    };
    let desktop = stopped.start(&env).await;
    let space = desktop.sync.space_by_id(id).await.unwrap();
    let status = space.storage_status().await.unwrap();
    assert_eq!(status.import.as_deref(), Some("Archive"));
    assert!(space.enable_native().await.is_err());
    assert!(space.machine_members().unwrap().is_empty());
    let plan = space.review_native().await.unwrap();
    assert_eq!((plan.files, plan.folders, plan.bytes), (1, 1, 5));
    assert_eq!(plan, space.review_native().await.unwrap());
    assert!(space.list("/").await.unwrap().is_empty());
    // Same byte count and paths. The revision must also match.
    source.write(id, path, Some(b"later".to_vec())).await;
    assert!(space.adopt_native(plan).await.is_err());
    assert!(space.machine_members().unwrap().is_empty());
    assert_eq!(
        space.storage_status().await.unwrap().state,
        Publication::AwaitingApproval
    );
    let reviewed = space.review_native().await.unwrap();
    let result = space.adopt_native(reviewed).await.unwrap();
    assert_eq!(result.state, Publication::Pending);
    // Simulate another writer between the grant and the first publication.
    source.write(id, path, Some(b"accepted".to_vec())).await;
    let stale = native_scan(&env, &space).await;
    assert_eq!(stale.state, Publication::AwaitingApproval);
    assert!(stale.reason.unwrap().contains("Review"));
    assert!(space.list("/").await.unwrap().is_empty());
    assert_eq!(source.read(id, path).await.unwrap(), b"accepted");
    let plan = space.review_native().await.unwrap();
    assert_eq!(plan.bytes, 8);
    space.adopt_native(plan).await.unwrap();
    assert_eq!(space.machine_members().unwrap().len(), 1);
    published(&env, &space).await;
    desktop.flush().await;
    assert_eq!(
        space
            .node("/Reports/May.txt")
            .await
            .unwrap()
            .unwrap()
            .read_all()
            .await
            .unwrap(),
        b"accepted"
    );
    assert!(external.read(id, path).await.is_none());
    assert!(space.storage_status().await.unwrap().import.is_none());
    drop(space);
    let stopped = desktop.stop().await;
    opts.initial_offset_ms = env.server.clock.offset_ms();
    let server = Rc::try_unwrap(env.server).unwrap_or_else(|_| panic!("server borrowed"));
    let env = TestEnv {
        server: Rc::new(server.restart(opts.clone()).await.unwrap()),
    };
    let desktop = stopped.start(&env).await;
    let space = desktop.sync.space_by_id(id).await.unwrap();
    put(&space, "/Reports/June.txt", b"new file").await;
    desktop.flush().await;
    published(&env, &space).await;
    assert_eq!(
        source.read(id, "Reports/June.txt").await.unwrap(),
        b"new file"
    );
    assert!(external.read(id, "Reports/June.txt").await.is_none());
    // Omission must never fall back to an empty default root after approval.
    fs::write(config, pristine).unwrap();
    drop(space);
    drop(desktop.stop().await);
    let server = Rc::try_unwrap(env.server).unwrap_or_else(|_| panic!("server borrowed"));
    let error = server
        .restart(opts)
        .await
        .err()
        .expect("missing import must stop startup");
    assert!(error.to_string().contains("imported root"), "{error}");
    assert_eq!(source.read(id, path).await.unwrap(), b"accepted");
}

/// A server restarted during a NAS outage must keep serving everything else
/// and never write to the directory below the missing mount.
#[cfg(target_os = "linux")]
#[test]
fn an_offline_pool_only_affects_its_own_spaces() {
    use fsync_client::Publication;
    use std::{fs, time::Duration};
    run_local(async {
        let temp = tempfile::tempdir().unwrap();
        let mut opts = native_options(&temp);
        let cfg = opts.config.as_mut().unwrap();
        cfg.spaces.plaintext_login = false;
        let settings = cfg.storage_file.clone().unwrap();
        let text = fs::read_to_string(&settings).unwrap();
        let split = text.replace(
            r#"e2ee = { pool = "library""#,
            r#"e2ee = { pool = "archive""#,
        );
        assert_ne!(text, split);
        fs::write(&settings, split).unwrap();
        let env = TestEnv::start(opts.clone()).await;
        let person = env.person("outage@example.org");
        let device = env.account(&person, "Web", DeviceOpts::http_only()).await;
        let create = |name, mode| device.sync.create_space_with_confidentiality(name, mode);
        let nas = create("NAS", Confidentiality::Plaintext).await.unwrap();
        let vault = create("Vault", Confidentiality::E2ee).await.unwrap();
        let (nas_id, vault_id) = (nas.id(), vault.id());
        put(&nas, "/Before.txt", b"before").await;
        put(&vault, "/Before.txt", b"before").await;
        device.flush().await;
        nas.enable_native().await.unwrap();
        published(&env, &nas).await;
        drop((nas, vault));
        let device = device.stop().await;
        let root = temp.path().join("private");
        let detached = temp.path().join("detached");
        fs::rename(&root, &detached).unwrap();
        // An unmounted share leaves its empty mount point behind.
        fs::create_dir(&root).unwrap();
        opts.initial_offset_ms = env.server.clock.offset_ms();
        let server = Rc::try_unwrap(env.server).unwrap_or_else(|_| panic!("server borrowed"));
        let env = TestEnv {
            server: Rc::new(server.restart(opts).await.unwrap()),
        };
        let pools = &env.server.server().state().pools;
        assert_eq!(pools.health(), (1, 1));
        let device = device.start(&env).await;
        let vault = device.sync.space_by_id(vault_id).await.unwrap();
        // Small files travel in the signed log. These need the object store.
        let healthy = data("healthy", 1_500_000);
        let waiting = data("waiting", 1_500_000);
        put(&vault, "/During.txt", &healthy).await;
        device.flush().await;
        let nas = device.sync.space_by_id(nas_id).await.unwrap();
        let status = native_scan(&env, &nas).await;
        assert_eq!(status.state, Publication::Failed);
        assert!(status.reason.unwrap().contains("Check the mount"));
        put(&nas, "/During.txt", &waiting).await;
        let blocked = tokio::time::timeout(Duration::from_secs(2), device.sync.flush()).await;
        assert!(!matches!(blocked, Ok(Ok(_))), "wrote to a missing pool");
        assert!(fs::read_dir(&root).unwrap().next().is_none());
        // The mount returns without a restart of the server.
        fs::remove_dir(&root).unwrap();
        fs::rename(&detached, &root).unwrap();
        pools.check().await.unwrap();
        assert_eq!(pools.health(), (2, 0));
        device.flush().await;
        published(&env, &nas).await;
        let files = root.join(format!("spaces/{nas_id}/files"));
        assert_eq!(fs::read(files.join("Before.txt")).unwrap(), b"before");
        assert!(fs::read(files.join("During.txt")).unwrap() == waiting);
    });
}

#[cfg(target_os = "linux")]
#[test]
fn native_plaintext_disk() {
    run_local(native_conformance(TestOptions::default(), None));
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "use scripts/test-storage.py with disposable external stores"]
fn native_external() {
    if std::env::var("FSYNC_TEST_PROFILE").as_deref() == Ok("e2ee") {
        run_local(native_vault(external_options(), test_mount()));
    } else {
        run_local(native_conformance(external_options(), test_mount()));
    }
}

/// Drive's fast sender accepts the verified commit receipt without doing
/// a space pull. It must still supply the protected file list, including
/// when the server committed the bytes but the first response was lost.
#[cfg(target_os = "linux")]
#[test]
fn compact_protected_receipt() {
    use fsync_e2e::{Action, Matcher, calls};
    run_local(async {
        let dir = tempfile::tempdir().unwrap();
        let mut opts = TestOptions::default();
        pool_config(&mut opts, &dir, "native", None);
        let env = TestEnv::start(opts).await;
        let owner = env
            .account(
                &env.person("compact-vault@example.org"),
                "Desktop",
                DeviceOpts {
                    run: false,
                    ..DeviceOpts::http_only()
                },
            )
            .await;
        let vault = owner
            .sync
            .home("Vault", Confidentiality::E2ee)
            .await
            .unwrap();
        owner.flush().await;
        for (name, replay) in [("/first.txt", false), ("/second.txt", true)] {
            let file = put(&vault, name, b"private inline file").await;
            if replay {
                let dropped = owner
                    .net
                    .on_http(Matcher::call(calls::COMMIT), |_, response| {
                        assert_eq!(response.status, 200);
                        Action::Drop
                    });
                assert!(vault.flush().await.is_err());
                owner.net.remove(dropped);
            }
            owner.net.clear_calls();
            vault.flush().await.unwrap();
            assert_eq!(owner.net.count(calls::COMMIT), 1);
            assert_eq!(owner.net.count(calls::SPACE_GET), 0);
            let sent = owner
                .net
                .other_calls()
                .into_iter()
                .filter(|(_, path)| path.ends_with("/storage/inventory"))
                .count();
            assert_eq!(sent, 1);
            let status = published(&env, &vault).await;
            assert!(status.writer.is_none());
            let on_disk = disk_root(&dir, None)
                .join("spaces")
                .join(vault.id().to_string())
                .join("files")
                .join(file.protected_filename().unwrap());
            assert!(
                std::fs::read(on_disk)
                    .unwrap()
                    .starts_with(fsync_proto::native::MAGIC)
            );
        }
    });
}

#[cfg(target_os = "linux")]
async fn native_vault(mut opts: TestOptions, mount: Option<Mounted>) {
    use fsync_client::Publication;
    let temp = tempfile::tempdir().unwrap();
    let external = native_peer::Volume::for_options(&opts, disk_root(&temp, mount.as_ref()));
    pool_config(&mut opts, &temp, "native", mount.as_ref());
    let env = TestEnv::start(opts.clone()).await;
    let owner = env
        .account(
            &env.person("protected@example.org"),
            "Primary",
            DeviceOpts::http_only(),
        )
        .await;
    let a = owner
        .sync
        .home("Secret vault", Confidentiality::E2ee)
        .await
        .unwrap();
    let id = a.id();
    let bytes = data("sealed report", 4_535_211);
    let n = put(&a, FILE, &bytes).await;
    let tiny = put(&a, "/Tiny.txt", b"private inline file").await;
    owner.flush().await;
    let status = published(&env, &a).await;
    assert!(status.writer.is_none());
    assert!(a.machine_members().unwrap().is_empty());
    let name = n.protected_filename().unwrap();
    let inline = tiny.protected_filename().unwrap();
    let review = restored_tree(&env, id, None).await.unwrap();
    assert!(!review.rebind_required);
    assert_eq!((review.files, review.folders), (2, 0));
    assert_eq!(name.len(), 70);
    let sealed = external.read(id, &name).await.unwrap();
    assert!(sealed.starts_with(fsync_proto::native::MAGIC));
    assert!(external.read(id, &FILE[1..]).await.is_none());
    for needle in [&bytes[..32], NAME.as_bytes(), b"Reports"] {
        assert!(!sealed.windows(needle.len()).any(|win| win == needle));
    }
    let small = external.read(id, &inline).await.unwrap();
    assert!(!small.windows(7).any(|w| w == b"private"));
    owner.net.set_offline(true);
    let mut output = Vec::new();
    assert_eq!(
        n.read_protected_to(&sealed, &mut output).await.unwrap(),
        bytes.len() as u64
    );
    assert!(output == bytes);
    output.clear();
    tiny.read_protected_to(&small, &mut output).await.unwrap();
    assert_eq!(output, b"private inline file");
    assert!(
        tiny.read_protected_to(&sealed, &mut Vec::new())
            .await
            .is_err()
    );
    assert!(
        n.read_protected_to(&sealed[..sealed.len() - 1], &mut Vec::new())
            .await
            .is_err()
    );
    let mut corrupted = sealed.clone();
    *corrupted.last_mut().unwrap() ^= 1;
    assert!(
        n.read_protected_to(&corrupted, &mut Vec::new())
            .await
            .is_err()
    );
    owner.net.set_offline(false);
    external.write(id, &name, Some(corrupted.clone())).await;
    let late = put(&a, "/Later.txt", b"not held up").await;
    owner.flush().await;
    assert!(restored_tree(&env, id, None).await.is_err());
    let damaged = native_scan(&env, &a).await;
    assert_eq!(damaged.state, Publication::Failed);
    assert_eq!(damaged.issue_count, 1);
    assert_eq!(damaged.issues[0].path, name);
    assert!(external.read(id, &name).await.unwrap() == corrupted);
    let other = late.protected_filename().unwrap();
    assert!(external.read(id, &other).await.is_some());
    assert!(n.read_all().await.unwrap() == bytes);
    external.write(id, &name, None).await;
    published(&env, &a).await;
    assert!(external.read(id, &name).await.unwrap() == sealed);
    let folder = a.node("/Reports").await.unwrap().unwrap();
    folder.delete().await.unwrap();
    owner.flush().await;
    published(&env, &a).await;
    assert!(external.read(id, &name).await.is_none());
    assert!(external.read(id, &inline).await.unwrap() == small);
    folder.restore_from_trash().await.unwrap();
    owner.flush().await;
    published(&env, &a).await;
    assert!(external.read(id, &name).await.unwrap() == sealed);
    drop((a, n, late, tiny, folder));
    let saved = owner.stop().await;
    opts.initial_offset_ms = env.server.clock.offset_ms();
    let server = Rc::try_unwrap(env.server).unwrap_or_else(|_| panic!("server borrowed"));
    let env = TestEnv {
        server: Rc::new(server.restart(opts).await.unwrap()),
    };
    let owner = saved.start(&env).await;
    let a = owner
        .sync
        .home("Secret vault", Confidentiality::E2ee)
        .await
        .unwrap();
    published(&env, &a).await;
    let n = a.node(FILE).await.unwrap().unwrap();
    assert_eq!(n.protected_filename().unwrap(), name);
    assert!(n.read_all().await.unwrap() == bytes);
    relocate(
        env.server.server().state(),
        id,
        "archive",
        fsync_server::pools::Layout::Native,
    )
    .await;
    assert_eq!(
        a.storage_status().await.unwrap().state,
        Publication::Pending
    );
    owner.flush().await;
    let latest = published(&env, &a).await;
    assert!(latest.writer.is_none());
    let fresh = temp
        .path()
        .join("archive/spaces")
        .join(id.to_hex())
        .join("files")
        .join(&name);
    assert!(std::fs::read(fresh).unwrap() == sealed);
    assert!(external.read(id, &name).await.unwrap() == sealed);
}

#[cfg(target_os = "linux")]
/// A newer inventory must not turn a successful conditional write into
/// an outside modification. A lost write reply has the same disk state.
#[test]
fn native_sealed_save_overlaps_another_change() {
    use fsync_client::Publication;
    run_local(async {
        let dir = tempfile::tempdir().unwrap();
        let mut opts = TestOptions::default();
        let disk = native_peer::Volume::for_options(&opts, disk_root(&dir, None));
        pool_config(&mut opts, &dir, "native", None);
        let env = TestEnv::start(opts).await;
        let owner = env
            .account(
                &env.person("save@example.org"),
                "Desktop",
                DeviceOpts::http_only(),
            )
            .await;
        let space = owner
            .sync
            .home("Vault", Confidentiality::E2ee)
            .await
            .unwrap();
        let id = space.id();
        for (index, (remove, lost)) in [(false, false), (true, false), (false, true), (true, true)]
            .into_iter()
            .enumerate()
        {
            let path = format!("/Item {index}.txt");
            let file = put(&space, &path, b"base").await;
            owner.flush().await;
            published(&env, &space).await;
            let name = file.protected_filename().unwrap();
            let old = disk.read(id, &name).await.unwrap();

            let file = put(&space, &path, b"intermediate").await;
            owner.flush().await;
            let (landed, release) = env.server.pause_native_write(id.0);
            let change = async {
                tokio::time::timeout(std::time::Duration::from_secs(15), landed)
                    .await
                    .unwrap()
                    .unwrap();
                assert_ne!(disk.read(id, &name).await.unwrap(), old);
                if remove {
                    file.delete().await.unwrap();
                } else {
                    put(&space, &path, b"latest").await;
                }
                owner.flush().await;
                space.storage_status().await.unwrap();
                if lost {
                    drop(release);
                } else {
                    release.send(()).unwrap();
                }
            };
            tokio::join!(native_scan(&env, &space), change);
            let status = published(&env, &space).await;
            assert_eq!(status.issue_count, 0);
            let current = disk.read(id, &name).await;
            if remove {
                assert!(current.is_none());
            } else {
                let mut contents = Vec::new();
                file.read_protected_to(&current.unwrap(), &mut contents)
                    .await
                    .unwrap();
                assert_eq!(contents, b"latest");
            }
        }

        // An interrupted first publication has no earlier receipt. Only
        // the staged bytes should be recognized, even after a new edit.
        let path = "/New.txt";
        let file = put(&space, path, b"initial").await;
        owner.flush().await;
        let name = file.protected_filename().unwrap();
        let (landed, release) = env.server.pause_native_write(id.0);
        let change = async {
            tokio::time::timeout(std::time::Duration::from_secs(15), landed)
                .await
                .unwrap()
                .unwrap();
            let original = disk.read(id, &name).await.unwrap();
            put(&space, path, b"new").await;
            owner.flush().await;
            space.storage_status().await.unwrap();
            drop(release);
            original
        };
        let (_, original) = tokio::join!(native_scan(&env, &space), change);
        let foreign = b"changed outside Sync".to_vec();
        disk.write(id, &name, Some(foreign.clone())).await;
        let damaged = native_scan(&env, &space).await;
        assert_eq!(damaged.state, Publication::Failed);
        assert_eq!(damaged.issues[0].path, name);
        assert_eq!(disk.read(id, &name).await, Some(foreign));

        disk.write(id, &name, Some(original)).await;
        assert_eq!(published(&env, &space).await.issue_count, 0);
        let mut contents = Vec::new();
        file.read_protected_to(&disk.read(id, &name).await.unwrap(), &mut contents)
            .await
            .unwrap();
        assert_eq!(contents, b"new");
    });
}

#[cfg(target_os = "linux")]
#[test]
fn native_e2ee_disk() {
    run_local(native_vault(TestOptions::default(), None));
}

#[cfg(target_os = "linux")]
#[test]
#[ignore = "native folder batch and idle scan timing on disposable storage"]
fn native_batch() {
    use std::time::Instant;
    run_local(async {
        let dir = tempfile::tempdir().unwrap();
        let env = TestEnv::start(native_options(&dir)).await;
        let owner = env.person("batch@example.org");
        let device = env.device(&owner, "Desktop", DeviceOpts::http_only()).await;
        device.sync.sign_in_plaintext().await.unwrap();
        let space = device
            .sync
            .home(HOME, Confidentiality::Plaintext)
            .await
            .unwrap();
        space.enable_native().await.unwrap();
        let baseline = published(&env, &space).await;
        let root = disk_root(&dir, None)
            .join("spaces")
            .join(space.id().to_hex())
            .join("files");
        let count = std::env::var("FSYNC_TEST_BATCH_FILES")
            .ok()
            .map(|v| v.parse::<usize>().unwrap())
            .unwrap_or(100);
        assert!((1..=10_000).contains(&count));
        let folder = root.join("reports");
        std::fs::create_dir(&folder).unwrap();
        for i in 0..count {
            std::fs::write(
                folder.join(format!("item-{i}.bin")),
                data(&format!("file-{i}"), 4096),
            )
            .unwrap();
        }
        // Each folder needs its own commit, unlike files next to each other.
        let folders =
            std::env::var("FSYNC_TEST_BATCH_FOLDERS").map_or(0, |v| v.parse::<usize>().unwrap());
        assert!(folders <= 10_000);
        for i in 0..folders {
            let dir = root.join(format!("projects/{i}"));
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("note.txt"), format!("note {i}")).unwrap();
        }
        let start = Instant::now();
        let committed = published(&env, &space).await;
        assert!(committed.head > baseline.head);
        let import = start.elapsed();
        let start = Instant::now();
        for _ in 0..3 {
            let idle = published(&env, &space).await;
            assert_eq!(idle.head, committed.head);
        }
        let idle = start.elapsed() / 3;
        // Measure just the worker too. The previous timing includes two
        // authenticated status requests and the device's local work.
        let workers = fsync_server::Workers::new(env.server.server().state().clone());
        let start = Instant::now();
        for _ in 0..10 {
            env.advance(std::time::Duration::from_secs(61));
            let run = workers
                .run(fsync_server::Worker::NativeFiles)
                .await
                .unwrap();
            assert_eq!(run.count(fsync_server::Worker::NativeFiles), 1);
        }
        let scan = start.elapsed() / 10;
        assert_eq!(
            space.storage_status().await.unwrap().published,
            Some(committed.head)
        );
        device.flush().await;
        assert_eq!(space.list("/reports").await.unwrap().len(), count);
        let n = space.node("/reports/item-0.bin").await.unwrap().unwrap();
        assert_eq!(n.read_all().await.unwrap(), data("file-0", 4096));
        std::fs::write(folder.join("item-0.bin"), b"changed").unwrap();
        published(&env, &space).await;
        device.flush().await;
        assert_eq!(n.read_all().await.unwrap(), b"changed");
        println!(
            "NATIVE_BATCH files={count} folders={folders} bytes=4096 import_ms={:.2} idle_ms={:.2} scan_ms={:.2}",
            import.as_secs_f64() * 1000.,
            idle.as_secs_f64() * 1000.,
            scan.as_secs_f64() * 1000.
        );
    });
}

/// Measure publication independently from a writer's durable acknowledgement.
/// Exercise multiple windows, mixed inline data, a replacement and no-op replay.
#[cfg(target_os = "linux")]
#[test]
fn native_selection_export() {
    use std::time::Instant;
    run_local(async {
        let dir = tempfile::tempdir().unwrap();
        let env = TestEnv::start(native_options(&dir)).await;
        let owner = env.person("export@example.org");
        let device = env.device(&owner, "Desktop", DeviceOpts::http_only()).await;
        device.sync.sign_in_plaintext().await.unwrap();
        let space = device
            .sync
            .home(HOME, Confidentiality::Plaintext)
            .await
            .unwrap();
        space.enable_native().await.unwrap();
        let baseline = published(&env, &space).await;
        let root = disk_root(&dir, None)
            .join("spaces")
            .join(space.id().to_hex())
            .join("files");
        let source = |i| data(&format!("file-{i}"), if i == 0 { 0 } else { 64_000 });
        let files = (0..24)
            .map(|i| {
                (
                    format!("/item-{i}.bin"),
                    PutSource::Bytes(source(i)),
                    Default::default(),
                )
            })
            .collect();
        let start = Instant::now();
        space.put_many(files).await.unwrap();
        device.flush().await;
        let sync = start.elapsed();
        let start = Instant::now();
        let committed = published(&env, &space).await;
        let publish = start.elapsed();
        assert!(committed.head > baseline.head);
        assert_eq!(std::fs::read_dir(&root).unwrap().count(), 24);
        let mut identities = Vec::new();
        for i in 0..24 {
            let path = root.join(format!("item-{i}.bin"));
            assert_eq!(std::fs::read(&path).unwrap(), source(i));
            identities.push(std::fs::metadata(path).unwrap().modified().unwrap());
        }
        space
            .put(
                "/item-12.bin",
                PutSource::Bytes(source(25)),
                Default::default(),
            )
            .await
            .unwrap();
        device.flush().await;
        let changed = published(&env, &space).await;
        assert!(changed.head > committed.head);
        assert_eq!(published(&env, &space).await.head, changed.head);
        for (i, identity) in identities.into_iter().enumerate() {
            let path = root.join(format!("item-{i}.bin"));
            if i == 12 {
                assert_eq!(std::fs::read(path).unwrap(), source(25));
            } else {
                assert_eq!(
                    std::fs::metadata(path).unwrap().modified().unwrap(),
                    identity
                );
            }
        }
        println!(
            "NATIVE_EXPORT files=24 sync_ms={:.2} publish_ms={:.2}",
            sync.as_secs_f64() * 1000.,
            publish.as_secs_f64() * 1000.
        );
    });
}

#[cfg(target_os = "linux")]
#[test]
fn native_restore_requires_complete_reviews_for_each_space() {
    use fsync_client::Publication;
    use std::fs;
    run_local(async {
        let dir = tempfile::tempdir().unwrap();
        let env = TestEnv::start(native_options(&dir)).await;
        let device = env
            .account(
                &env.person("recovery@example.org"),
                "Laptop",
                DeviceOpts::http_only(),
            )
            .await;
        let home = device
            .sync
            .home(HOME, Confidentiality::Plaintext)
            .await
            .unwrap();
        let vault = device
            .sync
            .create_space_with_confidentiality("Private", Confidentiality::E2ee)
            .await
            .unwrap();
        let text = b"Paired backup";
        let a = put(&home, FILE, text).await;
        let b = put(&vault, "/Private.pdf", text).await;
        device.flush().await;
        let writer = home.enable_native().await.unwrap().writer.unwrap();
        let plain = published(&env, &home).await;
        let protected = published(&env, &vault).await;
        let root = |id: SpaceId| {
            disk_root(&dir, None)
                .join("spaces")
                .join(id.to_hex())
                .join("files")
        };
        let folder = root(home.id());
        let other = root(vault.id());
        let saved = dir.path().join("old-files");
        fs::rename(&folder, &saved).unwrap();
        assert!(restored_tree(&env, home.id(), None).await.is_err());
        assert!(!folder.exists(), "verification cannot create a new root");
        fs::create_dir_all(folder.join("Reports")).unwrap();
        let pdf = folder.join(&FILE[1..]);
        let expected = saved.join(&FILE[1..]);
        assert!(
            restored_tree(&env, home.id(), None).await.is_err(),
            "missing file"
        );
        fs::write(&pdf, b"Fake snapshot").unwrap();
        assert!(
            restored_tree(&env, home.id(), None).await.is_err(),
            "changed bytes"
        );
        fs::copy(&expected, &pdf).unwrap();
        fs::create_dir(folder.join("Extra")).unwrap();
        assert!(
            restored_tree(&env, home.id(), None).await.is_err(),
            "additional entry"
        );
        fs::remove_dir(folder.join("Extra")).unwrap();
        let pending = folder.with_file_name("publication").join("intent");
        fs::write(&pending, b"Unfinished publication").unwrap();
        assert!(restored_tree(&env, home.id(), None).await.is_err());
        assert_eq!(fs::read(&pending).unwrap(), b"Unfinished publication");
        fs::remove_file(pending).unwrap();
        let stale = restored_tree(&env, home.id(), None).await.unwrap();
        assert!(stale.rebind_required && !stale.approved);
        fs::rename(&pdf, dir.path().join("saved")).unwrap();
        fs::copy(&expected, &pdf).unwrap();
        assert!(
            restored_tree(&env, home.id(), Some(&stale.fingerprint))
                .await
                .is_err()
        );
        assert_eq!(native_scan(&env, &home).await.state, Publication::Failed);
        let opaque = b.protected_filename().unwrap();
        let sealed = fs::read(other.join(&opaque)).unwrap();
        fs::rename(&other, dir.path().join("old-vault")).unwrap();
        fs::create_dir(&other).unwrap();
        fs::write(other.join(&opaque), &sealed).unwrap();
        let plan = restored_tree(&env, home.id(), None).await.unwrap();
        let vault_plan = restored_tree(&env, vault.id(), None).await.unwrap();
        assert!(
            restored_tree(&env, vault.id(), Some(&plan.fingerprint))
                .await
                .is_err()
        );
        for (space, review) in [(home.id(), plan), (vault.id(), vault_plan)] {
            assert!(review.rebind_required);
            let approve = Some(review.fingerprint.as_str());
            assert!(restored_tree(&env, space, approve).await.unwrap().approved);
            assert!(restored_tree(&env, space, approve).await.is_err());
            assert!(
                !restored_tree(&env, space, None)
                    .await
                    .unwrap()
                    .rebind_required
            );
        }
        let attached = published(&env, &home).await;
        assert_eq!(attached.head, plain.head);
        assert_eq!(attached.writer, Some(writer));
        assert_eq!(published(&env, &vault).await.head, protected.head);
        device.flush().await;
        assert_eq!(a.read_all().await.unwrap(), text);
        assert_eq!(b.read_all().await.unwrap(), text);
        assert_eq!(fs::read(other.join(opaque)).unwrap(), sealed);
        fs::write(pdf, b"New external revision").unwrap();
        published(&env, &home).await;
        device.flush().await;
        assert_eq!(a.read_all().await.unwrap(), b"New external revision");
    });
}

#[test]
fn interactive_reads_bypass_groups_and_bad_members_are_isolated() {
    use fsync_e2e::{Action, Matcher, calls};
    use fsync_proto::api::{ReadBatch, ReadRequest};
    use futures::future::join_all;
    use std::cell::Cell;
    run_local(async {
        let env = TestEnv::start(TestOptions::default()).await;
        let writer = env
            .account(
                &env.person("selection@example.org"),
                "Writer",
                DeviceOpts::http_only(),
            )
            .await;
        let viewer = env
            .second_device(
                &writer,
                "Reader",
                DeviceOpts::http_only(),
                KeyChoice::Primary,
            )
            .await;
        let home = writer.sync.space("Photos").await.unwrap();
        let rows: Vec<_> = (0..14)
            .map(|i| {
                let name = format!("/photo-{i}");
                let size = if i == 3 || i == 4 { 350_000 } else { 64_000 };
                let bytes = data(&name, size);
                (name, bytes)
            })
            .collect();
        home.put_many(
            rows.iter()
                .map(|(name, bytes)| {
                    (
                        name.clone(),
                        PutSource::Bytes(bytes.clone()),
                        Default::default(),
                    )
                })
                .collect(),
        )
        .await
        .unwrap();
        writer.flush().await;
        let space = viewer.sync.space("Photos").await.unwrap();
        assert_eq!(space.id(), home.id());
        eventually(&[&viewer], "all photos", || async {
            space.node(&rows[13].0).await.ok()?
        })
        .await;
        let mut files = Vec::new();
        for (name, _) in &rows {
            files.push(space.node(name).await.unwrap().unwrap());
        }
        let group = Matcher::any("/v1/spaces/{space_id}/chunks/read-batch");
        let mut first = viewer.net.hold(Matcher::call(calls::CHUNKS_READ));
        let (first_read, ()) = futures::join!(files[0].read_all(), async {
            first.arrived().await;
            // None of these reads, including their root manifests, may
            // wait behind other selections or enter a collection window.
            let no_group = viewer
                .net
                .on_http(group.clone(), |_, _| panic!("unexpected grouping"));
            let mut first_preview = files[1].read(None).interactive();
            let mut next_preview = files[2].read(None).interactive();
            let mut first_range = files[5].read(Some((20, 2000)));
            let mut next_range = files[6].read(Some((90, 120)));
            let (a, b, c, d, e, f) = futures::join!(
                first_preview.read_to_end(),
                next_preview.read_to_end(),
                files[3].read_all(),
                files[4].read_all(),
                first_range.read_to_end(),
                next_range.read_to_end(),
            );
            assert!(a.unwrap() == rows[1].1 && b.unwrap() == rows[2].1);
            assert!(c.unwrap() == rows[3].1 && d.unwrap() == rows[4].1);
            assert!(e.unwrap() == rows[5].1[20..2000] && f.unwrap() == rows[6].1[90..120]);
            viewer.net.remove(no_group);
            // Drop the first grouped response and consistently fail only
            // its first manifest on the original route.
            let bad = Rc::new(Cell::new(None));
            let capture = bad.clone();
            viewer.net.on_http(group, move |req, _| {
                if capture.get().is_some() {
                    return Action::Done;
                }
                let batch: ReadBatch = serde_json::from_slice(&req.body).unwrap();
                capture.set(Some(batch.reads[0].manifest_id));
                Action::Drop
            });
            let missing = bad.clone();
            viewer
                .net
                .on_http(Matcher::call(calls::CHUNKS_READ), move |req, _| {
                    let read: ReadRequest = serde_json::from_slice(&req.body).unwrap();
                    if Some(read.manifest_id) == missing.get() {
                        Action::Drop
                    } else {
                        Action::Keep
                    }
                });
            let replies = join_all(files[7..].iter().map(|n| n.read_all())).await;
            assert!(bad.get().is_some());
            let mut errors = 0;
            for (result, (_, expected)) in replies.into_iter().zip(&rows[7..]) {
                match result {
                    Ok(data) => assert!(data == *expected),
                    Err(fsync_client::Error::Offline) => errors += 1,
                    Err(e) => panic!("unexpected read error: {e}"),
                }
            }
            assert_eq!(errors, 1);
            first.release();
        });
        assert!(first_read.unwrap() == rows[0].1);
    });
}

#[cfg(target_os = "linux")]
mod import_review;
#[cfg(target_os = "linux")]
mod isolation;
#[cfg(target_os = "linux")]
mod renames;
#[cfg(target_os = "linux")]
mod server_sharing;

/// Regression: a plaintext sign-in cut at either chain append, or right after one of them,
/// continues with the same device after a restart and opens the shared home.
#[test]
fn interrupted_plaintext_sign_in_resumes() {
    use fsync_client::AccountStatus;
    run_local(async {
        for (passed, reply_lost) in [(0, false), (0, true), (1, false), (1, true)] {
            let env = TestEnv::start(plaintext_login_options()).await;
            let p = env.person("cut@example.org");
            let a = env.device(&p, "first", DeviceOpts::http_only()).await;
            let account = a.sync.sign_in_plaintext().await.unwrap();
            let home = a.sync.home(HOME, Confidentiality::Plaintext).await.unwrap();
            a.flush().await;
            let b = env.device(&p, "second", DeviceOpts::http_only()).await;
            if reply_lost {
                let (seen, link) = (std::cell::Cell::new(0), b.net.clone());
                b.net.on_http(
                    fsync_e2e::Matcher::call(fsync_e2e::calls::CHAIN_APPEND),
                    move |_, _| {
                        seen.set(seen.get() + 1);
                        if seen.get() <= passed {
                            return fsync_e2e::Action::Keep;
                        }
                        link.set_offline(true);
                        fsync_e2e::Action::Drop
                    },
                );
            } else {
                crate::accounts::cut_append(&b.net, passed);
            }
            assert!(b.sync.sign_in_plaintext().await.is_err());
            assert_eq!(b.sync.account_status(), AccountStatus::NoAccount);
            let b = b.restart(&env).await;
            b.net.clear_rules();
            b.net.set_offline(false);
            assert_eq!(b.sync.sign_in_plaintext().await.unwrap(), account);
            assert!(b.sync.plaintext_only());
            let same = b.sync.home(HOME, Confidentiality::Plaintext).await.unwrap();
            assert_eq!(same.id(), home.id());
            let devices = a.sync.devices().list().await.unwrap();
            let added = devices.iter().filter(|d| d.label == "second").count();
            assert_eq!(added, 1, "cut after {passed}, reply lost: {reply_lost}");
        }
    });
}

/// Regression: the approval of an in-place upgrade is found after its request expired.
/// The server refuses another request for a device that already holds the primary key.
#[test]
fn late_plaintext_upgrade_is_completed() {
    use fsync_client::EnrollmentOutcome;
    run_local(async {
        let env = TestEnv::start(plaintext_login_options()).await;
        let p = env.person("late@example.org");
        let a = env.account(&p, "primary", DeviceOpts::http_only()).await;
        let b = env.device(&p, "tablet", DeviceOpts::http_only()).await;
        b.sync.sign_in_plaintext().await.unwrap();
        let first = b.sync.request_enrollment(KeyChoice::Primary).await.unwrap();
        env.advance(std::time::Duration::from_secs(16 * 60));
        assert!(b.sync.pending_upgrade().is_none());
        let request = b.sync.request_enrollment(KeyChoice::Primary).await.unwrap();
        assert_ne!(request.enrollment_id, first.enrollment_id, "not approved");
        a.sync
            .devices()
            .approve(&request.enrollment_id, KeyChoice::Primary)
            .await
            .unwrap();
        env.advance(std::time::Duration::from_secs(16 * 60));
        let b = b.restart(&env).await;
        assert!(b.sync.plaintext_only());
        let again = b.sync.request_enrollment(KeyChoice::Primary).await.unwrap();
        assert_eq!(again.enrollment_id, request.enrollment_id);
        assert_eq!(
            b.sync.await_enrollment().await.unwrap(),
            EnrollmentOutcome::Approved {
                key: KeyChoice::Primary
            }
        );
        assert!(!b.sync.plaintext_only());
    });
}

/// The browser that created a server-readable account already holds a
/// primary grant. An invitation can reach it before the recovery check.
#[test]
fn confirming_recovery_opens_an_idle_invited_vault() {
    confirm_invited_vault(false);
}

#[test]
fn confirming_a_replacement_opens_an_idle_invited_vault() {
    confirm_invited_vault(true);
}

fn confirm_invited_vault(replace: bool) {
    use crate::sharing::opts;
    use fsync_client::{Delivery, Role};
    use fsync_e2e::{Action, env::confirm_ceremony};
    use fsync_proto::realtime::{Frame, Message};

    run_local(async {
        let env = TestEnv::start(plaintext_login_options()).await;
        let owner = env
            .account(
                &env.person("owner@example.org"),
                "owner",
                DeviceOpts::http_only(),
            )
            .await;
        let space = owner
            .sync
            .create_space_with_confidentiality("Shared vault", Confidentiality::E2ee)
            .await
            .unwrap();
        put(&space, FILE, b"shared").await;
        owner.flush().await;
        let reader = env
            .device(
                &env.person("reader@example.org"),
                "reader",
                DeviceOpts::default(),
            )
            .await;
        reader.sync.sign_in_plaintext().await.unwrap();
        reader
            .sync
            .home(HOME, Confidentiality::Plaintext)
            .await
            .unwrap();
        let invite = space
            .share(
                "/",
                opts(
                    &reader.person.email,
                    Role::Reader,
                    true,
                    Delivery::SelfDelivered,
                ),
            )
            .await
            .unwrap();
        let id = reader.sync.accept_invite(&invite.link, None).await.unwrap();
        let delivered = Rc::new(std::cell::Cell::new(false));
        let seen = delivered.clone();
        reader.net.on_rt_in(move |bytes| {
            if let Ok(Message {
                frame: Frame::Batches(batch),
                ..
            }) = fsync_proto::from_slice::<Message>(bytes)
                && batch.space_id == id
            {
                seen.set(true);
            }
            Action::Keep
        });
        space
            .complete_invite_for(invite.invite_id, reader.account())
            .await
            .unwrap();
        reader.flush().await;
        let position = || {
            reader
                .sync
                .followed_spaces()
                .unwrap()
                .into_iter()
                .find(|s| s.space_id == id)
                .map(|s| s.seq)
        };
        eventually(&[], "backlog delivered while locked", || async {
            (delivered.get() && position() == Some(0)).then_some(())
        })
        .await;
        let ceremony = if replace {
            reader.sync.recovery().replace_master_key().await.unwrap()
        } else {
            reader.sync.master_key_ceremony().unwrap()
        };
        let mut wrong = fsync_e2e::env::ceremony_answers(&ceremony);
        wrong[0].1.clear();
        assert!(reader.sync.confirm_master_key(&wrong).await.is_err());
        let blocked = reader.sync.space_by_id(id).await;
        if replace {
            assert!(matches!(
                blocked,
                Err(fsync_client::Error::MasterKeyNotConfirmed)
            ));
        } else {
            assert!(matches!(blocked, Err(fsync_client::Error::KeyUnavailable)));
        }
        confirm_ceremony(&reader.sync).await;
        let head = space.verified_info().unwrap().seq;
        eventually(&[], "invited vault after recovery check", || async {
            (position() == Some(head)).then_some(())
        })
        .await;
        let vault = reader.sync.space_by_id(id).await.unwrap();
        let file = vault.node(FILE).await.unwrap().unwrap();
        assert_eq!(file.read_all().await.unwrap(), b"shared");
    });
}

/// The device is already following its readable home when access changes.
/// A vault with no new writes must become visible without a manual flush.
async fn unlock_idle_vault(realtime: bool) {
    let env = TestEnv::start(plaintext_login_options()).await;
    let p = env.person("idle-vault@example.org");
    let a = env.account(&p, "primary", DeviceOpts::http_only()).await;
    a.sync.home(HOME, Confidentiality::Plaintext).await.unwrap();
    let vault = a
        .sync
        .create_space_with_confidentiality("Vault", Confidentiality::E2ee)
        .await
        .unwrap();
    put(&vault, FILE, b"private").await;
    a.flush().await;
    let b = env
        .device(
            &p,
            "tablet",
            DeviceOpts {
                realtime,
                ..DeviceOpts::default()
            },
        )
        .await;
    let polling = Rc::new(std::cell::Cell::new(false));
    if !realtime {
        let active = polling.clone();
        b.net.on_request(
            fsync_e2e::Matcher::call(fsync_e2e::calls::LOG_GET),
            move |req| {
                if fsync_e2e::net::query_u64(&req.url, "wait").is_some() {
                    active.set(true);
                }
                None
            },
        );
    }
    b.sync.sign_in_plaintext().await.unwrap();
    b.sync.home(HOME, Confidentiality::Plaintext).await.unwrap();
    eventually(&[], "running sync session", || async {
        (if realtime {
            b.sync.status().realtime
        } else {
            polling.get()
        })
        .then_some(())
    })
    .await;
    let request = b.sync.request_primary_access().await.unwrap().unwrap();
    b.sync.withdraw_enrollment().await.unwrap();
    a.sync
        .devices()
        .approve(&request.enrollment_id, KeyChoice::Primary)
        .await
        .unwrap();
    b.flush().await;
    // The local membership can already be known, but the device must
    // wait for an explicit unlock before it can open the vault.
    assert!(b.sync.plaintext_only());
    assert!(matches!(
        b.sync.space_by_id(vault.id()).await,
        Err(fsync_client::Error::KeyUnavailable)
    ));
    assert!(b.sync.request_primary_access().await.unwrap().is_none());
    let head = vault.verified_info().unwrap().seq;
    eventually(&[], "first pull after unlocking", || async {
        b.sync
            .followed_spaces()
            .unwrap()
            .into_iter()
            .find(|space| space.space_id == vault.id() && space.seq == head)
    })
    .await;
    let unlocked = b.sync.space_by_id(vault.id()).await.unwrap();
    let file = unlocked.node(FILE).await.unwrap().unwrap();
    assert_eq!(file.read_all().await.unwrap(), b"private");
}

#[test]
fn unlock_idle_vault_with_websocket() {
    run_local(unlock_idle_vault(true));
}

#[test]
fn unlock_idle_vault_with_long_poll() {
    run_local(unlock_idle_vault(false));
}

/// An offline withdrawal stops the wait locally. A late grant must not
/// unlock anything until the user asks again, even after the code expires.
#[test]
fn withdrawn_upgrade_can_finish_after_a_late_approval() {
    run_local(async {
        let env = TestEnv::start(plaintext_login_options()).await;
        let p = env.person("withdrawn@example.org");
        let a = env.account(&p, "primary", DeviceOpts::http_only()).await;
        let b = env
            .device(
                &p,
                "tablet",
                DeviceOpts {
                    run: false,
                    ..DeviceOpts::http_only()
                },
            )
            .await;
        b.sync.sign_in_plaintext().await.unwrap();
        let original = b.sync.account_status();
        let request = b.sync.request_primary_access().await.unwrap().unwrap();
        b.net.set_offline(true);
        assert_eq!(
            b.sync.request_primary_access().await.unwrap().as_ref(),
            Some(&request)
        );
        assert_eq!(
            b.sync.withdraw_enrollment().await.unwrap().as_deref(),
            Some(request.enrollment_id.as_str())
        );
        a.sync
            .devices()
            .approve(&request.enrollment_id, KeyChoice::Primary)
            .await
            .unwrap();
        assert!(b.sync.request_primary_access().await.is_err());
        assert!(b.sync.plaintext_only());
        b.net.set_offline(false);
        env.advance(std::time::Duration::from_secs(16 * 60));
        let b = b.restart(&env).await;
        b.flush().await;
        assert!(b.sync.plaintext_only());
        assert!(b.sync.pending_upgrade().is_none());
        assert!(b.sync.request_primary_access().await.unwrap().is_none());
        assert!(!b.sync.plaintext_only());
        assert!(b.sync.holds_primary_key().await.unwrap());
        assert_eq!(b.sync.account_status(), original);
        assert!(a.sync.devices().pending().await.unwrap().is_empty());
        let b = b.restart(&env).await;
        assert!(!b.sync.plaintext_only());
        assert!(b.sync.holds_primary_key().await.unwrap());
        assert_eq!(b.sync.account_status(), original);
    });
}

#[test]
fn refusing_an_upgrade_does_not_grant_access() {
    use fsync_client::HttpResponse;
    use fsync_e2e::{Matcher, Pre, calls};
    use fsync_proto::{ErrorCode, Problem};

    run_local(async {
        let env = TestEnv::start(plaintext_login_options()).await;
        let p = env.person("refused@example.org");
        let a = env.account(&p, "primary", DeviceOpts::http_only()).await;
        let b = env.device(&p, "tablet", DeviceOpts::http_only()).await;
        b.sync.sign_in_plaintext().await.unwrap();
        b.net.on_request(Matcher::call(calls::ENROLL_CREATE), |_| {
            let problem = Problem::new(ErrorCode::InvalidRequest, "Invalid request");
            Some(Pre::Respond(HttpResponse {
                status: 400,
                headers: vec![],
                body: serde_json::to_vec(&problem).unwrap(),
            }))
        });
        let error = b.sync.request_primary_access().await.unwrap_err();
        assert_eq!(error.code(), Some(&ErrorCode::InvalidRequest));
        assert!(b.sync.plaintext_only());
        assert!(!b.sync.holds_primary_key().await.unwrap());
        assert!(b.sync.pending_upgrade().is_none());
        b.net.clear_rules();
        let request = b.sync.request_primary_access().await.unwrap().unwrap();
        a.sync
            .devices()
            .decline(&request.enrollment_id)
            .await
            .unwrap();
        b.sync.withdraw_enrollment().await.unwrap();
        let next = b.sync.request_primary_access().await.unwrap().unwrap();
        assert_ne!(request.enrollment_id, next.enrollment_id);
        assert!(b.sync.plaintext_only());
    });
}
