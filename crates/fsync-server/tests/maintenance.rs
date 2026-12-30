//! Scheduling of housekeeping, retention and truncation: which spaces a run visits, what
//! it costs, and that nothing due is missed across failures, restarts,
//! concurrent commits and policy changes. The rules themselves are tested in
//! storage_workers.rs. Every test also runs against PostgreSQL when asked,
//! see docs/postgresql.md. Each needs an empty disposable database.

use std::ops::Bound;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use fsync_server::config::{Keep, NoneTag, RetentionConfig, VersionRule, VersionsConfig};
use fsync_server::domain::refs::{NewVersion, insert_version};
use fsync_server::domain::{retention, truncation};
use fsync_server::store::tables::{
    self, AccountKind, AccountRow, AccountStatus, CheckpointRow, HeadRow, LogRow, MemberRow,
    PositionRow, SpaceRow, VersionIdRow, VersionRow,
};
use fsync_server::store::{ReadFn, WriteFn, WriteRetry};
use fsync_server::{
    ApiError, Clock, Config, DAY, DatabaseConfig, Dir, FsBlobStore, JwksVerifier, KeyRange,
    ManualClock, MemoryMailer, MetaStore, Ms, PostgresStore, ReadTx, Server, ServerDeps,
    SqliteStore, StaticManifestFetcher, StoreError, Table, Worker, WriteTx, run_read, run_write,
};
use serde_json::json;

const T0: Ms = 1_780_000_000_000;
const OWNER: [u8; 32] = [9; 32];
const NS: &str = "org.example.drive";

type Hook = Box<dyn FnMut(&dyn MetaStore) -> Result<(), StoreError> + Send>;

/// Counts transactions, and can run something else right before a write.
struct Probe {
    inner: Arc<dyn MetaStore>,
    reads: AtomicU64,
    fail_next_read: AtomicBool,
    writes: AtomicU64,
    hook: Mutex<Option<Hook>>,
}

impl MetaStore for Probe {
    fn postgres(&self) -> Option<&PostgresStore> {
        self.inner.postgres()
    }
    fn read(&self, f: &mut ReadFn<'_>) -> Result<(), StoreError> {
        self.reads.fetch_add(1, Relaxed);
        if self.fail_next_read.swap(false, Relaxed) {
            return Err(StoreError::Aborted);
        }
        self.inner.read(f)
    }
    fn write(&self, f: &mut WriteFn<'_>) -> Result<(), StoreError> {
        self.write_attempt(&mut WriteRetry::default(), f)
    }
    fn write_attempt(&self, retry: &mut WriteRetry, f: &mut WriteFn<'_>) -> Result<(), StoreError> {
        self.writes.fetch_add(1, Relaxed);
        if let Some(hook) = self.hook.lock().unwrap().as_mut() {
            hook(&*self.inner)?;
        }
        self.inner.write_attempt(retry, f)
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    clock: Arc<ManualClock>,
    db: Arc<Probe>,
    server: Server,
}

fn postgres() -> Arc<dyn MetaStore> {
    let cfg = DatabaseConfig {
        url_file: Some(
            std::env::var_os("FSYNC_TEST_DATABASE_URL_FILE")
                .expect("supply an empty disposable database")
                .into(),
        ),
        ca_file: std::env::var_os("FSYNC_TEST_DATABASE_CA_FILE").map(Into::into),
        ..Default::default()
    };
    Arc::new(PostgresStore::open(&cfg).unwrap())
}

impl Fixture {
    async fn new(postgres_backend: bool) -> Fixture {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("meta");
        let inner = tokio::task::spawn_blocking(move || {
            if postgres_backend {
                postgres()
            } else {
                Arc::new(SqliteStore::open(path).unwrap())
            }
        })
        .await
        .unwrap();
        Self::with_store(dir, inner).await
    }

    async fn with_store(dir: tempfile::TempDir, inner: Arc<dyn MetaStore>) -> Self {
        let db = Arc::new(Probe {
            inner,
            reads: Default::default(),
            fail_next_read: Default::default(),
            writes: Default::default(),
            hook: Mutex::default(),
        });
        let clock = ManualClock::new(T0);
        let server = server(&dir, &db, &clock, Config::default()).await;
        let f = Fixture {
            dir,
            clock,
            db,
            server,
        };
        let empty = f
            .read(|tx| tx.scan(Table::Space, KeyRange::all(), 1, Dir::Asc))
            .await;
        assert!(empty.is_empty(), "use an empty database for each test");
        f.write(|tx| {
            tables::account::T.put(
                tx,
                &tables::account::key(&OWNER),
                &AccountRow {
                    kind: AccountKind::Person,
                    owner: None,
                    issuer: String::new(),
                    subject: String::new(),
                    email: String::new(),
                    email_verified: true,
                    unverified_email: None,
                    plan: "standard".into(),
                    created_ms: T0,
                    status: AccountStatus::Active,
                    reset_requested_ms: None,
                    reset_effective_ms: None,
                    prior_reset_ms: None,
                    master_blob: vec![],
                    master_blob_updated_ms: 0,
                    quota_override: None,
                },
            )
        })
        .await;
        f
    }

    /// Another process on the same store.
    async fn restart(&mut self, cfg: Config) {
        self.server = server(&self.dir, &self.db, &self.clock, cfg).await;
    }

    async fn write<T: Send + 'static>(
        &self,
        f: impl FnMut(&mut dyn WriteTx) -> Result<T, StoreError> + Send + 'static,
    ) -> T {
        run_write(self.db.inner.clone(), f).await.unwrap()
    }

    async fn read<T: Send + 'static>(
        &self,
        f: impl FnMut(&mut dyn ReadTx) -> Result<T, StoreError> + Send + 'static,
    ) -> T {
        run_read(self.db.inner.clone(), f).await.unwrap()
    }

    async fn run(&self, w: Worker) -> Result<u64, ApiError> {
        self.server.workers().run(w).await.map(|r| r.count(w))
    }

    /// Runs one worker. Returns units of work, read and write transactions.
    async fn cost(&self, w: Worker) -> (u64, u64, u64) {
        self.db.reads.store(0, Relaxed);
        self.db.writes.store(0, Relaxed);
        let n = self.run(w).await.unwrap();
        (n, self.db.reads.load(Relaxed), self.db.writes.load(Relaxed))
    }

    fn advance(&self, ms: Ms) {
        self.clock.set(self.clock.now_ms() + ms);
    }

    async fn versions(&self, s: [u8; 16]) -> usize {
        self.read(move |tx| {
            let p = tables::version::prefix1(&s);
            let mut buf = Vec::new();
            tables::version::T.scan_keys(tx, KeyRange::prefix(&p, &mut buf), 10_000, Dir::Asc)
        })
        .await
        .len()
    }

    async fn oldest(&self, s: [u8; 16]) -> u64 {
        self.read(move |tx| tables::space_head::T.get(tx, &tables::space_head::key(&s)))
            .await
            .unwrap()
            .oldest_seq
    }

    /// Fail every write from the `n`th on.
    fn fail_after(&self, mut n: u32) {
        *self.db.hook.lock().unwrap() = Some(Box::new(move |_| {
            n = n.checked_sub(1).ok_or(StoreError::Aborted)?;
            Ok(())
        }));
    }

    fn recover(&self) {
        *self.db.hook.lock().unwrap() = None;
    }
}

async fn server(
    dir: &tempfile::TempDir,
    db: &Arc<Probe>,
    clock: &Arc<ManualClock>,
    mut cfg: Config,
) -> Server {
    cfg.data_dir = dir.path().to_path_buf();
    cfg.workers.enabled = false;
    cfg.oidc.dev_issuer = false;
    cfg.oidc.dev_test_endpoints = false;
    let deps = ServerDeps {
        clock: clock.clone(),
        meta: db.clone(),
        blobs: Arc::new(FsBlobStore::open(dir.path().join("blobs")).await.unwrap()),
        mailer: Arc::new(MemoryMailer::new()),
        manifests: Arc::new(StaticManifestFetcher::new()),
        id_tokens: Arc::new(JwksVerifier::new(&cfg.oidc, None).unwrap()),
    };
    Server::new(cfg, deps).await.unwrap()
}

fn id(n: u32) -> [u8; 16] {
    // Spread like random ids, so key order says nothing about age.
    let hash = blake3::hash(&n.to_be_bytes());
    *hash.as_bytes().first_chunk().unwrap()
}

/// A space with one uploaded file and one reading device, as an old server left it.
fn put_space(tx: &mut dyn WriteTx, s: &[u8; 16], ns: &str) -> Result<(), StoreError> {
    tables::space::T.put(
        tx,
        &tables::space::key(s),
        &SpaceRow {
            confidentiality: Default::default(),
            namespace: ns.into(),
            owner: OWNER,
            parent: None,
            region: "default".into(),
            status: "active".into(),
            created_ms: T0,
            deleted_ms: None,
            min_suite: 1,
        },
    )?;
    tables::space_by_owner::T.put(
        tx,
        &tables::space_by_owner::key(&OWNER, s),
        &tables::Empty {},
    )?;
    tables::space_head::T.put(
        tx,
        &tables::space_head::key(s),
        &HeadRow {
            seq: 1,
            head: [0; 32],
            oldest_seq: 1,
            keyring_len: 2,
            keyring_hash: [0; 32],
            epoch: 0,
        },
    )?;
    tables::member::T.put(
        tx,
        &tables::member::key(s, &OWNER),
        &MemberRow {
            kind: "person".into(),
            role: "owner".into(),
            checkpointer: false,
            key_id: None,
            inherited: false,
            expiry_ms: None,
            writer_limit: None,
            added_n: 0,
        },
    )?;
    tables::position::T.put(
        tx,
        &tables::position::key(s, &[1; 16]),
        &PositionRow {
            account_id: OWNER,
            seq: 1,
            at_ms: T0,
        },
    )?;
    put_version(tx, s, [1; 32], 1, "version", T0, false)
}

fn put_version(
    tx: &mut dyn WriteTx,
    s: &[u8; 16],
    node: [u8; 32],
    seq: u64,
    kind: &str,
    at: Ms,
    superseded: bool,
) -> Result<(), StoreError> {
    let version_id = *blake3::hash(&seq.to_be_bytes()).as_bytes();
    tables::version::T.put(
        tx,
        &tables::version::key(s, &node, seq, 0),
        &VersionRow {
            derivatives: vec![],
            author: None,
            kind: kind.into(),
            version_id,
            parents: vec![],
            manifest_id: None,
            committed_ms: at,
            superseded,
        },
    )?;
    tables::version_id::T.put(
        tx,
        &tables::version_id::key(s, &node, &version_id),
        &VersionIdRow { seq, op: 0 },
    )
}

/// What a commit of one operation does to the rows retention reads.
fn commit(
    tx: &mut dyn WriteTx,
    s: &[u8; 16],
    node: [u8; 32],
    kind: &'static str,
    parent: Option<u64>,
    now: Ms,
) -> Result<u64, StoreError> {
    let hk = tables::space_head::key(s);
    let mut head = tables::space_head::T.get(tx, &hk)?.unwrap();
    head.seq += 1;
    let hash = |seq: u64| *blake3::hash(&seq.to_be_bytes()).as_bytes();
    let v = NewVersion {
        kind,
        node_tag: node,
        version_id: hash(head.seq),
        parents: parent.map(hash).into_iter().collect(),
        manifest_id: None,
        author: [1; 32],
    };
    insert_version(tx, s, head.seq, 0, &v, now)?;
    tables::log::T.put(
        tx,
        &tables::log::key(s, head.seq),
        &LogRow {
            head: [0; 32],
            committed_ms: now,
            account_id: OWNER,
            device_id: [1; 16],
            batch: vec![0; 10],
        },
    )?;
    tables::space_head::T.put(tx, &hk, &head)?;
    Ok(head.seq)
}

fn put_checkpoint(
    tx: &mut dyn WriteTx,
    s: &[u8; 16],
    n: u32,
    seq: u64,
    at: Ms,
) -> Result<(), StoreError> {
    tables::checkpoint::T.put(
        tx,
        &tables::checkpoint::key(s, n),
        &CheckpointRow {
            seq,
            head: [0; 32],
            manifest_id: [0; 32],
            state_hash: [0; 32],
            signed_ms: at,
            released: false,
        },
    )
}

fn rules(rules: &[(Keep, Option<u32>)], trash_days: u32) -> RetentionConfig {
    RetentionConfig {
        versions: VersionsConfig::Rules(
            rules
                .iter()
                .map(|&(keep, for_days)| VersionRule { keep, for_days })
                .collect(),
        ),
        trash_days,
    }
}

macro_rules! backends {
    ($($(#[$doc:meta])* $name:ident, $postgres:ident;)*) => {$(
        $(#[$doc])*
        #[tokio::test]
        async fn $name() {
            cases::$name(Fixture::new(false).await).await;
        }
        #[tokio::test]
        #[ignore = "requires an empty disposable PostgreSQL database"]
        async fn $postgres() {
            cases::$name(Fixture::new(true).await).await;
        }
    )*};
}

backends! {
    idle_expiry_queues_share_a_read, postgres_idle_expiry_queues_share_a_read;
    /// An upgraded store is searched once. Idle spaces never cause a write.
    idle_spaces_cost_nothing, postgres_idle_spaces_cost_nothing;
    versions_expire_on_time_without_commits, postgres_versions_expire_on_time_without_commits;
    a_damaged_space_does_not_stop_the_others, postgres_a_damaged_space_does_not_stop_the_others;
    interrupted_passes_resume, postgres_interrupted_passes_resume;
    commits_behind_the_cursor_are_not_missed, postgres_commits_behind_the_cursor_are_not_missed;
    every_policy_source_reaches_idle_spaces, postgres_every_policy_source_reaches_idle_spaces;
    truncation_follows_windows_devices_and_members, postgres_truncation_follows_windows_devices_and_members;
    old_checkpoints_are_found_and_leftovers_released, postgres_old_checkpoints_are_found_and_leftovers_released;
}

#[cfg(feature = "foundationdb")]
#[tokio::test]
#[ignore = "requires a disposable FoundationDB cluster and a fresh subspace"]
async fn foundationdb_idle_expiry_queues_share_a_read() {
    use fsync_server::store::{FoundationConfig, FoundationStore};

    let db = tokio::task::spawn_blocking(|| {
        FoundationStore::open(&FoundationConfig {
            cluster_file: Some(
                std::env::var_os("FSYNC_TEST_FDB_CLUSTER_FILE")
                    .unwrap()
                    .into(),
            ),
            prefix: Some(std::env::var("FSYNC_TEST_FDB_PREFIX").unwrap()),
            ..Default::default()
        })
        .unwrap()
    })
    .await
    .unwrap();
    let f = Fixture::with_store(tempfile::tempdir().unwrap(), Arc::new(db)).await;
    cases::idle_expiry_queues_share_a_read(f).await;
}

mod cases {
    use super::*;

    pub async fn idle_expiry_queues_share_a_read(f: Fixture) {
        // Finish any upgrade work, then add leases behind the cursor.
        f.run(Worker::Housekeeping).await.unwrap();
        f.write(|tx| {
            for i in 1..=2 {
                tables::lease::T.put(
                    tx,
                    &tables::lease::key(&id(i)),
                    &tables::LeaseRow {
                        lease_id: i.to_string(),
                        account_id: OWNER,
                        device_id: [1; 16],
                        expires_ms: T0 + Ms::from(i) * 100,
                    },
                )?;
            }
            Ok(())
        })
        .await;
        // One read for the four expiry queues and one for idempotency.
        f.advance(99);
        assert_eq!(f.cost(Worker::Housekeeping).await, (0, 2, 0));
        f.advance(1);
        assert_eq!(f.cost(Worker::Housekeeping).await, (1, 3, 1));
        assert_eq!(f.cost(Worker::Housekeeping).await, (0, 2, 0));

        // A failed shared probe falls back to independent queue reads.
        f.advance(100);
        f.db.fail_next_read.store(true, Relaxed);
        assert_eq!(f.run(Worker::Housekeeping).await.unwrap(), 1);
        assert_eq!(f.cost(Worker::Housekeeping).await, (0, 2, 0));
    }

    pub async fn idle_spaces_cost_nothing(f: Fixture) {
        f.write(|tx| {
            for i in 0..3_000 {
                put_space(tx, &id(i), NS)?;
                // History the default policy keeps forever, one version a month.
                if i % 10 == 0 {
                    put_version(tx, &id(i), [2; 32], 1, "version", T0 - 900 * DAY, true)?;
                    put_version(tx, &id(i), [2; 32], 2, "version", T0 - 800 * DAY, false)?;
                }
                // The newest checkpoint of an idle space stays, already truncated to.
                if i % 10 == 1 {
                    put_checkpoint(tx, &id(i), 2, 0, T0 - 100 * DAY)?;
                }
            }
            // One space of each kind with something to do.
            put_version(tx, &id(7), [3; 32], 2, "version", T0 - 900 * DAY, true)?;
            put_version(tx, &id(7), [3; 32], 3, "version", T0 - 900 * DAY + 1, true)?;
            put_version(tx, &id(7), [3; 32], 4, "version", T0 - 800 * DAY, false)?;
            put_checkpoint(tx, &id(8), 2, 1, T0 - 7 * DAY)
        })
        .await;
        let (n, _, writes) = f.cost(Worker::Retention).await;
        assert_eq!(n, 1);
        assert!(writes < 10, "{writes} writes for one active space");
        let (n, _, writes) = f.cost(Worker::Truncation).await;
        assert_eq!((n, f.oldest(id(8)).await), (0, 2));
        assert!(writes < 10, "{writes} writes for one active space");
        for w in [Worker::Retention, Worker::Truncation] {
            f.advance(DAY / 24);
            let (n, reads, writes) = f.cost(w).await;
            assert_eq!((n, writes), (0, 0));
            assert!(reads < 10, "{reads} reads for idle spaces");
        }
        // The weekly audit only reads and records its own progress.
        f.advance(8 * DAY);
        let (n, reads, writes) = f.cost(Worker::Retention).await;
        assert_eq!(n, 0);
        assert!(reads < 30 && writes < 6, "{reads} reads, {writes} writes");
        // Uploads alone do not schedule retention either.
        let now = f.clock.now_ms();
        f.write(move |tx| commit(tx, &id(20), [5; 32], "version", None, now))
            .await;
        assert_eq!(f.cost(Worker::Retention).await.2, 0);
    }

    pub async fn versions_expire_on_time_without_commits(f: Fixture) {
        f.write(|tx| put_space(tx, &id(1), NS)).await;
        assert_eq!(f.run(Worker::Retention).await.unwrap(), 0);
        f.write(|tx| {
            let v = commit(tx, &id(1), [2; 32], "version", None, T0)?;
            commit(tx, &id(1), [2; 32], "tombstone", Some(v), T0 + 5)
        })
        .await;
        f.advance(5);
        // Visited once for the commit, then left alone for the whole trash period.
        assert_eq!(f.cost(Worker::Retention).await.2, 1);
        f.advance(30 * DAY - 1);
        let sweep = f.cost(Worker::Retention).await;
        assert_eq!(sweep.0, 0);
        assert_eq!(f.cost(Worker::Retention).await.2, 0);
        f.advance(1);
        assert_eq!(f.run(Worker::Retention).await.unwrap(), 2);
        assert_eq!(f.versions(id(1)).await, 1);
        // A deleted space gives up its slot.
        let now = f.clock.now_ms();
        f.write(move |tx| {
            commit(tx, &id(1), [1; 32], "version", Some(1), now)?;
            fsync_server::domain::state::mark_space_tree_deleted(tx, id(1), now)
        })
        .await;
        assert_eq!(f.cost(Worker::Retention).await.2, 1);
        assert_eq!(f.cost(Worker::Retention).await.2, 0);
        assert_eq!(f.versions(id(1)).await, 2);
    }

    pub async fn a_damaged_space_does_not_stop_the_others(f: Fixture) {
        let damaged = tables::version::key(&id(5), &[2; 32], 1, 0);
        let key = damaged.clone();
        f.write(move |tx| {
            for i in 0..40 {
                put_space(tx, &id(i), NS)?;
                put_version(tx, &id(i), [2; 32], 2, "tombstone", T0 - 31 * DAY, false)?;
                put_checkpoint(tx, &id(i), 2, 1, T0 - 8 * DAY)?;
            }
            tx.put(
                Table::Checkpoint,
                &tables::checkpoint::key(&id(6), 2),
                b"bad",
            )?;
            tx.put(Table::Version, &key, b"bad")
        })
        .await;
        for w in [Worker::Retention, Worker::Truncation] {
            assert!(f.run(w).await.is_err(), "the failure is reported");
            // Deferred, so the next run is clean and does not try again yet.
            assert_eq!(f.cost(w).await.2, 0);
        }
        for i in 0..40 {
            assert_eq!(f.versions(id(i)).await, if i == 5 { 3 } else { 1 });
            assert_eq!(f.oldest(id(i)).await, if i == 6 { 1 } else { 2 });
        }
        f.write(move |tx| {
            tx.delete(Table::Version, &damaged)?;
            put_checkpoint(tx, &id(6), 2, 1, T0 - 8 * DAY)
        })
        .await;
        f.advance(60_000);
        assert_eq!(f.run(Worker::Retention).await.unwrap(), 1);
        f.run(Worker::Truncation).await.unwrap();
        assert_eq!(f.oldest(id(6)).await, 2);
    }

    /// Version tables larger than one page, with removals throughout.
    fn put_large(tx: &mut dyn WriteTx, s: &[u8; 16], nodes: u32) -> Result<(), StoreError> {
        put_space(tx, s, NS)?;
        for i in 0..nodes {
            let node = *blake3::hash(&i.to_be_bytes()).as_bytes();
            let old = T0 - 900 * DAY;
            put_version(tx, s, node, 2, "version", old, true)?;
            put_version(tx, s, node, 3, "version", old + 1, i % 2 == 0)?;
            put_version(tx, s, node, 4, "version", old + 2, false)?;
        }
        Ok(())
    }

    pub async fn interrupted_passes_resume(mut f: Fixture) {
        f.write(|tx| put_large(tx, &id(1), 2_000)).await;
        let expect = 1 + 3 * 2_000 - 1_000;
        // The first run finds the space and removes two of six pages. Then the
        // process loses its database, including for the backoff.
        f.fail_after(4);
        assert!(f.run(Worker::Retention).await.is_err());
        f.recover();
        let partial = f.versions(id(1)).await;
        assert!(expect < partial && partial < 6_001, "{partial} left");
        async fn cursor(f: &Fixture) -> Option<tables::RetentionCursorRow> {
            f.read(|tx| tables::retention_cursor::T.get(tx, &id(1)))
                .await
        }
        let saved = cursor(&f).await.expect("saved position");
        assert!(saved.seq.is_some() && !saved.after.is_empty());
        // The next leader continues there.
        f.restart(Config::default()).await;
        let removed = f.run(Worker::Retention).await.unwrap();
        assert_eq!(removed as usize, partial - expect);
        assert_eq!(f.versions(id(1)).await, expect);
        assert_eq!(cursor(&f).await, None);
        assert_eq!(f.cost(Worker::Retention).await.2, 0);

        // A cursor of an older server has no proof of what it covered.
        let old = saved.after.clone();
        f.write(move |tx| {
            let mut last = tables::version::key(&id(1), &[0; 32], 1, 0);
            last[20] = 1;
            let node = tables::version::decode_key(&last)?.node_tag;
            put_version(tx, &id(1), node, 1, "tombstone", T0 - 31 * DAY, false)?;
            retention::touch(tx, &id(1), T0)?;
            #[derive(serde::Serialize)]
            struct Old {
                #[serde(with = "serde_bytes")]
                after: Vec<u8>,
                pass_started_ms: Ms,
            }
            let row = Old {
                after: old.clone(),
                pass_started_ms: T0,
            };
            let row = tables::encode_row(Table::RetentionCursor, &row)?;
            tx.put(Table::RetentionCursor, &id(1), &row)
        })
        .await;
        assert_eq!(f.run(Worker::Retention).await.unwrap(), 1);
    }

    pub async fn commits_behind_the_cursor_are_not_missed(f: Fixture) {
        f.write(|tx| put_large(tx, &id(1), 1_000)).await;
        // Supersede a version of the first node right before the last write. The pass
        // has already kept its only older version.
        let first = [0; 32];
        f.write(move |tx| {
            put_version(tx, &id(1), first, 0, "version", T0 - 900 * DAY, true)?;
            put_version(tx, &id(1), first, 1, "version", T0 - 900 * DAY, false)
        })
        .await;
        let mut writes = 0;
        *f.db.hook.lock().unwrap() = Some(Box::new(move |db| {
            writes += 1;
            // Sweep: slot and progress twice. Then three pages.
            if writes != 6 {
                return Ok(());
            }
            db.write(&mut |tx| {
                commit(tx, &id(1), first, "version", Some(1), T0)?;
                Ok(())
            })
        }));
        assert_eq!(f.run(Worker::Retention).await.unwrap(), 500);
        f.recover();
        let before = f.versions(id(1)).await;
        assert_eq!(f.run(Worker::Retention).await.unwrap(), 1);
        assert_eq!(f.versions(id(1)).await, before - 1);
        assert_eq!(f.cost(Worker::Retention).await.2, 0);
    }

    pub async fn every_policy_source_reaches_idle_spaces(mut f: Fixture) {
        const NOTES: &str = "org.example.notes";
        f.write(|tx| {
            for (i, ns) in [(1, NS), (2, NOTES), (3, NS)] {
                put_space(tx, &id(i), ns)?;
                for seq in 2..=5 {
                    let at = T0 - DAY * (6 - seq as Ms);
                    put_version(tx, &id(i), [2; 32], seq, "version", at, seq < 5)?;
                }
            }
            Ok(())
        })
        .await;
        async fn counts(f: &Fixture) -> (usize, usize, usize) {
            (
                f.versions(id(1)).await,
                f.versions(id(2)).await,
                f.versions(id(3)).await,
            )
        }
        assert_eq!(f.run(Worker::Retention).await.unwrap(), 0);
        assert_eq!(counts(&f).await, (5, 5, 5));

        // A namespace manifest.
        let manifest = |days: u32| {
            json!({"namespace": NOTES, "name": "Notes", "retention":
                {"versions": [{"keep": "all", "for_days": days}], "trash_days": 1}})
            .to_string()
        };
        let install = |json: String, at: Ms| {
            move |tx: &mut dyn WriteTx| {
                tables::ns_manifest::T.put(
                    tx,
                    &tables::ns_manifest::key(NOTES),
                    &tables::NsRow {
                        fetched_ms: Some(at),
                        attempt_ms: at,
                        manifest_json: Some(json.clone()),
                        verified: true,
                        grant_sig_ok: false,
                    },
                )
            }
        };
        f.write(install(manifest(4), T0)).await;
        assert_eq!(f.run(Worker::Retention).await.unwrap(), 1);
        assert_eq!(counts(&f).await, (5, 4, 5));
        // A refresh without a change costs nothing. The next version expires in a day.
        f.write(install(manifest(4), T0 + 1)).await;
        assert_eq!(f.cost(Worker::Retention).await.2, 0);

        // The account's plan.
        let mut cfg = Config::default();
        let mut short = cfg.plans.plan[0].clone();
        short.name = "short".into();
        short.retention = Some(rules(&[(Keep::All, Some(3))], 1));
        cfg.plans.plan.push(short);
        f.restart(cfg.clone()).await;
        assert_eq!(f.run(Worker::Retention).await.unwrap(), 0);
        f.write(|tx| {
            let k = tables::account::key(&OWNER);
            let mut row = tables::account::T.get(tx, &k)?.unwrap();
            row.plan = "short".into();
            tables::account::T.put(tx, &k, &row)?;
            retention::plan_changed(tx, &OWNER, T0)
        })
        .await;
        assert_eq!(f.run(Worker::Retention).await.unwrap(), 5);
        assert_eq!(counts(&f).await, (3, 3, 3));
        assert_eq!(f.cost(Worker::Retention).await.2, 0);

        // The configuration.
        cfg.plans.plan[1].retention = Some(RetentionConfig {
            versions: VersionsConfig::None(NoneTag::None),
            trash_days: 0,
        });
        f.restart(cfg).await;
        assert_eq!(f.run(Worker::Retention).await.unwrap(), 3);
        assert_eq!(counts(&f).await, (2, 2, 2));
    }

    pub async fn truncation_follows_windows_devices_and_members(f: Fixture) {
        let s = id(1);
        let guest = [8; 32];
        f.write(move |tx| {
            put_space(tx, &s, NS)?;
            let mut member = tables::member::T
                .get(tx, &tables::member::key(&s, &OWNER))?
                .unwrap();
            member.role = "reader".into();
            tables::member::T.put(tx, &tables::member::key(&s, &guest), &member)?;
            for _ in 0..9 {
                commit(tx, &s, [2; 32], "moved", None, T0)?;
            }
            Ok(())
        })
        .await;
        f.run(Worker::Truncation).await.unwrap();
        let position = |account: [u8; 32], device: u8, seq: u64| {
            let now = f.clock.now_ms();
            f.write(move |tx| {
                truncation::record_position(tx, &s, &account, &[device; 16], seq, now)
            })
        };
        let checkpoint = |n: u32, seq: u64| {
            let now = f.clock.now_ms();
            f.write(move |tx| {
                put_checkpoint(tx, &s, n, seq, now)?;
                truncation::touch(tx, &s, now)
            })
        };
        position(OWNER, 1, 6).await;
        checkpoint(2, 8).await;
        position(guest, 2, 2).await;
        assert_eq!(f.cost(Worker::Truncation).await.2, 1);
        f.advance(7 * DAY - 1);
        f.run(Worker::Truncation).await.unwrap();
        assert_eq!(f.oldest(s).await, 1, "verification window");
        assert_eq!(f.cost(Worker::Truncation).await.2, 0);
        f.advance(1);
        f.run(Worker::Truncation).await.unwrap();
        assert_eq!(f.oldest(s).await, 3, "held by the guest");
        // Presenting the same position again changes nothing.
        position(guest, 2, 2).await;
        position(OWNER, 1, 7).await;
        assert_eq!(f.cost(Worker::Truncation).await.2, 0);
        // Catching up does, once.
        position(guest, 2, 4).await;
        f.run(Worker::Truncation).await.unwrap();
        assert_eq!(f.oldest(s).await, 5);
        // So does losing the membership.
        let now = f.clock.now_ms();
        f.write(move |tx| {
            tables::member::T.delete(tx, &tables::member::key(&s, &guest))?;
            truncation::hasten(tx, &s, now)
        })
        .await;
        f.run(Worker::Truncation).await.unwrap();
        assert_eq!(f.oldest(s).await, 8, "held by the owner");
        // And 90 days without a sign of the device. Strictly more, spec 6.7.
        f.advance(90 * DAY);
        f.run(Worker::Truncation).await.unwrap();
        assert_eq!(f.oldest(s).await, 8);
        f.advance(1);
        f.run(Worker::Truncation).await.unwrap();
        assert_eq!(f.oldest(s).await, 9);
        assert_eq!(
            f.cost(Worker::Truncation).await.2,
            0,
            "nothing left to wait for"
        );
        // An objection is final. The space does not wait for the window.
        checkpoint(3, 10).await;
        f.write(move |tx| {
            tables::objection::T.put(
                tx,
                &tables::objection::key(&s, 3, 10, &OWNER),
                &tables::Empty {},
            )
        })
        .await;
        assert_eq!(f.cost(Worker::Truncation).await.2, 1);
        f.advance(8 * DAY);
        f.run(Worker::Truncation).await.unwrap();
        assert_eq!(f.oldest(s).await, 9);
    }

    pub async fn old_checkpoints_are_found_and_leftovers_released(f: Fixture) {
        f.write(|tx| {
            for i in 0..3 {
                put_space(tx, &id(i), NS)?;
            }
            // Found long ago by an older server.
            put_checkpoint(tx, &id(0), 2, 1, T0 - 8 * DAY)?;
            // Still in its window.
            put_checkpoint(tx, &id(1), 2, 1, T0 - 6 * DAY)?;
            // Stopped between truncation and release.
            put_checkpoint(tx, &id(2), 2, 0, T0 - 30 * DAY)?;
            put_checkpoint(tx, &id(2), 3, 1, T0 - 20 * DAY)?;
            let k = tables::space_head::key(&id(2));
            let mut head = tables::space_head::T.get(tx, &k)?.unwrap();
            head.oldest_seq = 2;
            tables::space_head::T.put(tx, &k, &head)
        })
        .await;
        assert_eq!(f.run(Worker::Truncation).await.unwrap(), 1, "one released");
        assert_eq!(f.oldest(id(0)).await, 2);
        assert_eq!(f.oldest(id(1)).await, 1);
        f.advance(DAY);
        f.run(Worker::Truncation).await.unwrap();
        assert_eq!(f.oldest(id(1)).await, 2);
    }
}

fn option(name: &str, fallback: u32) -> u32 {
    std::env::var(format!("FSYNC_BENCH_{name}"))
        .map_or(fallback, |v| v.parse().expect("expected a number"))
}

/// The cost of hourly maintenance at rest. FSYNC_BENCH_SPACES (default one
/// million) idle spaces, of which FSYNC_BENCH_ACTIVE (default 1,000) then
/// receive a commit and a checkpoint. Prints one JSON line per run. Compare
/// `writes` with the number of spaces, which was the cost of every run
/// before spaces were scheduled individually.
///
/// FSYNC_TEST_DATABASE_URL_FILE=/private/test-uri cargo test --release \
///   -p fsync-server --test maintenance -- --ignored --exact --nocapture \
///   postgres_maintenance_at_scale
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "benchmark, requires an empty disposable PostgreSQL database"]
async fn postgres_maintenance_at_scale() {
    at_scale(Fixture::new(true).await).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "benchmark"]
async fn sqlite_maintenance_at_scale() {
    at_scale(Fixture::new(false).await).await;
}

async fn at_scale(f: Fixture) {
    let (spaces, active) = (option("SPACES", 1_000_000), option("ACTIVE", 1_000));
    assert!(active * 2 <= spaces);
    let started = Instant::now();
    for start in (0..spaces).step_by(2_000) {
        f.write(move |tx| {
            // A bulk load, not a pattern for a live server.
            for i in start..(start + 2_000).min(spaces) {
                put_space(tx, &id(i), NS)?;
            }
            Ok(())
        })
        .await;
    }
    println!(
        "{}",
        json!({"phase": "load", "spaces": spaces, "seconds": started.elapsed().as_secs_f64()})
    );
    let measure = |phase: &'static str, w: Worker| {
        let f = &f;
        async move {
            let started = Instant::now();
            let (work, reads, writes) = f.cost(w).await;
            let seconds = started.elapsed().as_secs_f64();
            println!(
                "{}",
                json!({"phase": phase, "worker": w.name(), "work": work, "reads": reads,
                       "writes": writes, "seconds": seconds})
            );
            (work, reads, writes)
        }
    };
    let both = [Worker::Retention, Worker::Truncation];
    for w in both {
        let (work, _, writes) = measure("first sweep", w).await;
        assert_eq!(work, 0);
        assert!(writes <= u64::from(spaces) / 1_000 + 4, "only its progress");
    }
    f.advance(DAY / 24);
    for w in both {
        let (work, reads, writes) = measure("idle", w).await;
        assert_eq!((work, writes), (0, 0));
        assert!(reads < 10);
    }
    let now = f.clock.now_ms();
    for i in 0..active {
        // Half replace a file, half delete one.
        let s = id(i * (spaces / active));
        f.write(move |tx| {
            let kind = if i % 2 == 0 { "version" } else { "tombstone" };
            let seq = commit(tx, &s, [1; 32], kind, Some(1), now)?;
            put_checkpoint(tx, &s, 2, seq, now)?;
            truncation::touch(tx, &s, now)?;
            truncation::record_position(tx, &s, &OWNER, &[1; 16], seq, now)
        })
        .await;
    }
    for w in both {
        let (_, _, writes) = measure("after commits", w).await;
        assert_eq!(writes, u64::from(active), "one per active space");
    }
    f.advance(DAY / 24);
    for w in both {
        assert_eq!(measure("idle again", w).await.2, 0);
    }
    // The window ends, then the trash period. Both include weekly audits.
    f.advance(7 * DAY);
    let (work, _, _) = measure("window over", Worker::Truncation).await;
    assert_eq!(work, u64::from(active), "one log record each");
    f.advance(25 * DAY);
    let (work, _, _) = measure("trash over", Worker::Retention).await;
    assert_eq!(work, u64::from(active / 2) * 2);
    for i in 0..active {
        let s = id(i * (spaces / active));
        assert_eq!(f.oldest(s).await, 3);
        assert_eq!(f.versions(s).await, if i % 2 == 0 { 2 } else { 0 });
    }
    let left = f
        .read(|tx| {
            let range = KeyRange::new(Bound::Included(&[27]), Bound::Excluded(&[28]));
            Ok(tx.scan(Table::Due, range, 1, Dir::Asc)?.len())
        })
        .await;
    assert_eq!(left, 0, "no truncation is waiting");
}
