mod fixture;
mod reference;

use std::sync::atomic::AtomicUsize;

use fsync_crypto::sig::SigKeyPair;
use fsync_server::{
    Clock, Config, DatabaseConfig, MetaStore, PostgresStore, Server, ServerDeps, run_write,
    store::{CounterRows, KeyPages, ReadFn, Rows, StoreStats, WriteFn},
};
use tokio::sync::Barrier;

use super::*;
use fixture::*;

const NOW: Ms = 1_790_000_000_000;
const SECRET: u8 = 0xa7;
const NAMESPACES: [&str; 4] = ["org.books", "org.drive", "org.free", "org.trails"];

struct Fixed;
impl Clock for Fixed {
    fn now_ms(&self) -> Ms {
        NOW
    }
}

/// Counts the rows and requests of every read transaction.
#[derive(Default)]
struct Log {
    rows: AtomicUsize,
    requests: AtomicUsize,
    /// Pages of the account table, which only a full scan reads in order.
    scans: AtomicUsize,
    /// Hold account scans here to test what happens in the meantime.
    pause: Mutex<Option<Arc<(Barrier, Barrier)>>>,
}

impl Log {
    fn take(&self) -> (usize, usize, usize) {
        let take = |n: &AtomicUsize| n.swap(0, Ordering::SeqCst);
        (take(&self.rows), take(&self.requests), take(&self.scans))
    }
}

struct Spy {
    db: Arc<dyn MetaStore>,
    log: Arc<Log>,
}
impl MetaStore for Spy {
    fn postgres(&self) -> Option<&PostgresStore> {
        self.db.postgres()
    }
    fn stats(&self) -> DbResult<Option<StoreStats>> {
        self.db.stats()
    }
    fn read(&self, f: &mut ReadFn<'_>) -> DbResult<()> {
        self.db.read(&mut |tx| {
            f(&mut SpyTx {
                tx,
                log: &self.log,
                chains: Default::default(),
            })
        })
    }
    fn read_report(&self, f: &mut ReadFn<'_>) -> DbResult<()> {
        self.db.read_report(&mut |tx| {
            f(&mut SpyTx {
                tx,
                log: &self.log,
                chains: Default::default(),
            })
        })
    }
    fn write(&self, f: &mut WriteFn<'_>) -> DbResult<()> {
        self.db.write(f)
    }
}

struct SpyTx<'a> {
    tx: &'a mut dyn ReadTx,
    log: &'a Log,
    chains: std::collections::BTreeSet<Vec<u8>>,
}
impl SpyTx<'_> {
    fn count(&self, rows: usize) {
        self.log.rows.fetch_add(rows, Ordering::SeqCst);
        self.log.requests.fetch_add(1, Ordering::SeqCst);
    }
    fn page(&self, table: Table) {
        if table != Table::Account {
            return;
        }
        if self.log.scans.fetch_add(1, Ordering::SeqCst) == 0 {
            let pause = lock(&self.log.pause).take();
            if let Some(gate) = pause {
                let rt = tokio::runtime::Handle::current();
                rt.block_on(gate.0.wait());
                rt.block_on(gate.1.wait());
            }
        }
    }
}
impl ReadTx for SpyTx<'_> {
    fn prefetch(&mut self, keys: &mut dyn Iterator<Item = (Table, Vec<u8>)>) -> DbResult<()> {
        self.count(0);
        // Track the current group even on SQLite where prefetch is a no-op.
        let keys: Vec<_> = keys.collect();
        self.chains = keys
            .iter()
            .filter(|(t, _)| *t == Table::ChainState)
            .map(|(_, k)| k.clone())
            .collect();
        self.tx.prefetch(&mut keys.into_iter())
    }
    fn get(&mut self, t: Table, key: &[u8]) -> DbResult<Option<Vec<u8>>> {
        // Estimate the number of query groups. Oversized values may require a separate lookup.
        self.log.rows.fetch_add(1, Ordering::SeqCst);
        if t == Table::ChainState && !self.chains.remove(key) {
            self.log.requests.fetch_add(1, Ordering::SeqCst);
        }
        self.tx.get(t, key)
    }
    fn scan(&mut self, t: Table, r: KeyRange<'_>, limit: usize, dir: Dir) -> DbResult<Rows> {
        self.page(t);
        let rows = self.tx.scan(t, r, limit, dir)?;
        self.count(rows.len());
        Ok(rows)
    }
    fn prefix_keys(&mut self, t: Table, prefixes: &[Vec<u8>], n: usize) -> DbResult<KeyPages> {
        let pages = self.tx.prefix_keys(t, prefixes, n)?;
        self.count(pages.iter().map(Vec::len).sum());
        Ok(pages)
    }
    fn scan_capped(
        &mut self,
        t: Table,
        r: KeyRange<'_>,
        limit: usize,
        dir: Dir,
        bytes: usize,
    ) -> DbResult<Rows> {
        self.page(t);
        let rows = self.tx.scan_capped(t, r, limit, dir, bytes)?;
        self.count(rows.len());
        Ok(rows)
    }
    fn counter(&mut self, t: Table, key: &[u8]) -> DbResult<i64> {
        self.log.rows.fetch_add(1, Ordering::SeqCst);
        self.tx.counter(t, key)
    }
    fn scan_counters(
        &mut self,
        t: Table,
        r: KeyRange<'_>,
        limit: usize,
        dir: Dir,
    ) -> DbResult<CounterRows> {
        let rows = self.tx.scan_counters(t, r, limit, dir)?;
        self.count(rows.len());
        Ok(rows)
    }
}

struct Host {
    admin: Service,
    log: Arc<Log>,
    issuer: Arc<SigKeyPair>,
    _dir: tempfile::TempDir,
}

impl Host {
    async fn new(database: DatabaseConfig) -> Self {
        Self::with_store(database, None).await
    }

    async fn with_store(database: DatabaseConfig, store: Option<Arc<dyn MetaStore>>) -> Self {
        use fsync_proto::json::b64_encode;
        let dir = tempfile::tempdir().unwrap();
        // Replicas have to agree on who can waive metering.
        let seed = fsync_crypto::secret::KeySeed::from_bytes([9; 32]);
        let issuer = Arc::new(SigKeyPair::from_seed(&seed));
        let mut cfg = Config {
            data_dir: dir.path().to_path_buf(),
            ..Default::default()
        };
        cfg.metering.keys = vec![fsync_server::config::MeteringKey {
            key_id: "test".into(),
            suite: 1,
            public_key: b64_encode(issuer.public_key().as_bytes()),
        }];
        let mut deps = ServerDeps::from_config(&cfg).await.unwrap();
        if let Some(meta) = store {
            deps.meta = meta;
        } else if database.enabled() {
            // Several replicas and test runs share this database without
            // its paired volume. The directory never reads an object.
            let options = database.clone();
            deps.meta = tokio::task::spawn_blocking(move || {
                Arc::new(PostgresStore::open(&options).unwrap())
            })
            .await
            .unwrap();
            cfg.database = database;
        }
        let log = Arc::new(Log::default());
        deps.clock = Arc::new(Fixed);
        deps.meta = Arc::new(Spy {
            db: deps.meta,
            log: log.clone(),
        });
        let state = Server::new(cfg, deps).await.unwrap().state().clone();
        let sessions =
            super::sessions::Sessions::new(&state, "http://localhost", None, None).unwrap();
        let admin = Arc::new(Admin {
            login: Value::Null,
            drive_url: String::new(),
            apps: vec![],
            key: None,
            oidc: None,
            limiter: RateLimiter::new(&Default::default(), state.clock.clone()),
            sessions,
            directory: Cache::default(),
            storage_checks: Arc::new(tokio::sync::Semaphore::new(2)),
            started: NOW,
            state,
        });
        Self {
            admin,
            log,
            issuer,
            _dir: dir,
        }
    }

    async fn postgres(pool_size: u32) -> Self {
        let host = Self::new(DatabaseConfig {
            url_file: Some(
                std::env::var_os("FSYNC_TEST_DATABASE_URL_FILE")
                    .expect("supply a disposable test database")
                    .into(),
            ),
            ca_file: std::env::var_os("FSYNC_TEST_DATABASE_CA_FILE").map(Into::into),
            pool_size,
            ..Default::default()
        })
        .await;
        let empty = host.read(|tx, _| {
            Ok(tx
                .scan(Table::Account, KeyRange::all(), 1, Dir::Asc)?
                .is_empty())
        });
        assert!(empty.await, "use a database without accounts");
        host
    }

    async fn read<T: Send + 'static>(
        &self,
        mut f: impl FnMut(&mut dyn ReadTx, &AppState) -> DbResult<T> + Send + 'static,
    ) -> T {
        let state = self.admin.state.clone();
        run_read(state.meta.clone(), move |tx| f(tx, &state))
            .await
            .unwrap()
    }

    async fn write(&self, mut f: impl FnMut(&mut dyn fsync_server::WriteTx) + Send + 'static) {
        run_write::<_, StoreError, _>(self.admin.state.meta.clone(), move |tx| {
            f(tx);
            Ok(())
        })
        .await
        .unwrap();
    }

    async fn list(&self, filter: Filter) -> Value {
        list(State(self.admin.clone()), Query(filter))
            .await
            .unwrap()
            .0
    }

    async fn summary(&self, refresh: bool) -> Value {
        let filter = Filter {
            refresh,
            ..Default::default()
        };
        summary(State(self.admin.clone()), Query(filter))
            .await
            .unwrap()
            .0
    }

    async fn detail(&self, id: Id) -> Result<Value> {
        detail(State(self.admin.clone()), Path(hex::encode(id)))
            .await
            .map(|v| v.0)
    }

    /// Leave a shared test database as it was found.
    async fn clear(&self) {
        if self.admin.state.cfg.database.enabled() {
            for table in [
                Table::Account,
                Table::ChainState,
                Table::DeviceSignin,
                Table::Session,
                Table::SessionByDevice,
                Table::Space,
                Table::SpaceByOwner,
                Table::Member,
                Table::AccountSpace,
                Table::NsSpaces,
                Table::NsUsed,
                Table::NsReserved,
                Table::NsManifest,
                Table::Due,
            ] {
                self.write(move |tx| tx.delete_range(table, KeyRange::all()).unwrap())
                    .await;
            }
        }
    }

    /// A small directory with every kind and state the console displays.
    async fn seed(&self) {
        let (chain, issuer) = (Chain::new(), self.issuer.clone());
        self.write(move |tx| {
            populate(tx, &chain, &issuer);
        })
        .await;
    }
}

const PEOPLE: usize = 1100;

/// Include the boundary ids, which have no lower or upper neighbor.
fn person_id(n: usize) -> Id {
    match n {
        0 => [0; 32],
        1 => [0xff; 32],
        n => id(b'P', n),
    }
}

fn populate(tx: &mut dyn fsync_server::WriteTx, chain: &Chain, issuer: &SigKeyPair) {
    manifest(tx, "org.books", None);
    manifest(tx, "org.free", Some(issuer));
    let mut services = 0;
    for n in 0..PEOPLE {
        let owner = person_id(n);
        let mut row = person(n);
        match n % 11 {
            1 => {
                row.issuer = "urn:drive:local".into();
                row.email = String::new();
            }
            2 => {
                row.email_verified = false;
                row.unverified_email = Some(format!("claimed{n}@example.net"));
            }
            3 => row.status = AccountStatus::Suspended,
            4 => row.status = AccountStatus::Reset,
            5 => row.quota_override = Some(5 << 30),
            _ => {}
        }
        account(tx, owner, &row);
        if n % 13 == 12 {
            continue; // No chain, spaces or usage.
        }
        let machines: Vec<_> = (0..n % 4)
            .map(|i| {
                services += 1;
                (id(b'M', services), format!("Robot {services}"), i == 1)
            })
            .collect();
        let listed: Vec<_> = machines
            .iter()
            .map(|(id, label, revoked)| (*id, label.as_str(), *revoked))
            .collect();
        chain.put(tx, owner, &listed);
        signin(tx, owner, chain.device, NOW - 100_000 + n as Ms);
        let first = short(b'S', n * 10);
        for i in 0..n % 5 {
            let ns = NAMESPACES[(n + i) % 3];
            space(tx, short(b'S', n * 10 + i), owner, ns, i != 3);
            if n % 3 != 0 {
                used(tx, owner, ns, (n * 1000 + i) as i64, (n % 7) as i64);
            }
        }
        for (i, (machine_id, _, _)) in machines.iter().enumerate() {
            // One registered service has never been created.
            if n % 50 == 3 && i == 0 {
                continue;
            }
            account(tx, *machine_id, &machine(n + i, owner));
            session(tx, *machine_id, short(b'D', n), services * 4 + i, NOW + 1);
            if n % 5 != 0 {
                let expires = (i == 2).then_some(NOW);
                member(tx, first, *machine_id, "machine", "writer", expires);
            }
        }
        // Share with a neighbor. Some grants have expired or are links.
        if n % 5 > 0 {
            let peer = person_id((n * 17 + 5) % PEOPLE);
            if peer != owner {
                let expires = (n % 9 == 0).then_some(NOW);
                member(tx, first, peer, "person", "reader", expires);
            }
            member(tx, first, id(b'L', n), "link", "reader", None);
        }
        for i in 0..n % 3 {
            let expires = if i == 0 { NOW + 1000 } else { NOW };
            session(tx, owner, chain.device, 1_000_000 + n * 3 + i, expires);
        }
    }
    // One account exceeds every page size of the batched index reads.
    for i in 0..700 {
        let ns = format!("org.many.n{:03}", i % 300);
        space(tx, short(b'X', i), person_id(7), &ns, true);
        used(tx, person_id(7), &ns, 1, 0);
        session(tx, person_id(7), chain.device, 2_000_000 + i, NOW + 5);
    }
    // Usage can outlive its spaces, and even the account.
    used(tx, person_id(12), "org.trails", 77, 5);
    used(tx, id(b'?', 1), "org.trails", 1000, 1);
    used(tx, id(b'?', 2), "org.gone", 5, 0);
}

fn all(kind: &str, status: &str, q: &str, namespace: &str) -> Filter {
    Filter {
        kind: kind.into(),
        status: status.into(),
        q: q.into(),
        namespace: namespace.into(),
        limit: Some(100),
        ..Default::default()
    }
}

/// Compare every value with a direct evaluation of the complete tables.
async fn agrees_with_reference(host: &Host) {
    let (users, namespaces) = host.read(reference::snapshot).await;
    let users = Arc::new(users);
    let view = host.summary(true).await;
    assert_eq!(view["namespaces"], json!(namespaces));
    let mut totals = Totals {
        namespaces: namespaces.len(),
        ..Default::default()
    };
    users.values().for_each(|u| totals.add(u));
    assert_eq!(view["totals"], json!(totals));
    let mut largest: Vec<_> = users
        .values()
        .filter(|u| u.kind == AccountKind::Person && u.status != AccountStatus::Reset)
        .collect();
    largest.sort_by_key(|u| {
        (
            std::cmp::Reverse(u.stored),
            std::cmp::Reverse(u.created),
            u.id,
        )
    });
    let largest: Vec<_> = largest.into_iter().take(5).map(compact).collect();
    assert_eq!(view["largest"], json!(largest));

    let some = hex::encode(person_id(40));
    let mut selections = 0;
    for kind in ["", "person", "machine", "other"] {
        for status in ["", "active", "suspended", "revoked", "reset"] {
            for (q, ns) in [
                ("", ""),
                (" ROBOT 1", ""),
                ("user9", ""),
                ("claimed", ""),
                (&some, ""),
                ("nobody", ""),
                ("", "org.free"),
                ("", "org.trails"),
                ("", "org.many.n299"),
                ("robot", "org.drive"),
                ("", "org.missing"),
            ] {
                let mut filter = all(kind, status, q, ns);
                let page = host.list(filter.clone()).await;
                filter.normalize();
                let mut expected: Vec<_> = users
                    .values()
                    .filter(|u| {
                        matches(u, &filter) && (ns.is_empty() || u.namespaces.contains_key(ns))
                    })
                    .collect();
                expected.sort_by_key(|u| (std::cmp::Reverse(u.created), u.id));
                let context = format!("kind={kind} status={status} q={q} namespace={ns}");
                assert_eq!(page["total"], expected.len(), "{context}");
                selections += usize::from(!expected.is_empty());
                let expected: Vec<_> = expected.into_iter().take(100).map(compact).collect();
                assert_eq!(page["users"], json!(expected), "{context}");
            }
        }
    }
    assert!(selections > 50);

    for user in users.values().step_by(9).chain([
        &users[&person_id(0)],
        &users[&person_id(1)],
        &users[&person_id(7)],
        &users[&person_id(12)],
    ]) {
        let view = host.detail(user.id).await.unwrap();
        assert_eq!(view["user"], compact(user));
        assert_eq!(view["grants"], json!(user.grants));
        let owner = user.owner.map(|id| compact(&users[&id]));
        assert_eq!(view["owner"], json!(owner));
        let services: Vec<_> = users
            .values()
            .filter(|u| u.owner == Some(user.id))
            .map(compact)
            .collect();
        assert_eq!(view["services"], json!(services));
        assert_eq!(
            view["sessions"].as_array().unwrap().len() as u64,
            user.sessions
        );
        for (item, (name, a)) in view["namespaces"]
            .as_array()
            .unwrap()
            .iter()
            .zip(&user.namespaces)
        {
            let ns = &namespaces[name];
            assert_eq!(
                *item,
                json!({"name":name,"owned":a.owned,"shared":a.shared,"used":a.used,"reserved":a.reserved,
                    "metered":ns.metered,"verified":ns.verified,"limit":ns.cap})
            );
        }
        assert_eq!(
            view["namespaces"].as_array().unwrap().len(),
            user.namespaces.len()
        );
    }
    assert_eq!(host.detail(id(b'?', 1)).await.unwrap_err().0, 404);
}

#[tokio::test(flavor = "multi_thread")]
async fn values_and_filters_match_a_complete_evaluation() {
    let host = Host::new(DatabaseConfig::default()).await;
    host.seed().await;
    agrees_with_reference(&host).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn pages_cover_every_match_once_beyond_one_window() {
    let host = Host::new(DatabaseConfig::default()).await;
    host.seed().await;
    let (users, _) = host.read(reference::snapshot).await;
    let mut expected: Vec<_> = users
        .values()
        .map(|u| (std::cmp::Reverse(u.created), u.id))
        .collect();
    expected.sort();
    let expected: Vec<_> = expected
        .into_iter()
        .map(|(_, id)| hex::encode(id))
        .collect();
    assert!(expected.len() > scan::WINDOW + MAX_PAGE);
    host.log.take();
    let mut found = Vec::new();
    let mut page = all("", "", "", "");
    page.limit = Some(70);
    loop {
        let view = host.list(page.clone()).await;
        assert_eq!(view["total"], expected.len());
        let rows = view["users"].as_array().unwrap();
        found.extend(rows.iter().map(|u| u["id"].as_str().unwrap().to_owned()));
        if rows.len() < 70 {
            break;
        }
        page.offset += 70;
    }
    assert_eq!(found, expected);
    // Two windows, each of them read once.
    let (_, _, pages) = host.log.take();
    assert!(
        pages <= 2 * (expected.len() / 512 + 2),
        "{pages} account pages"
    );
    page.offset = usize::MAX;
    assert_eq!(host.list(page.clone()).await["users"], json!([]));

    // Deep selections use several passes with a smaller buffer.
    for (offset, room) in [(0, 300), (scan::WINDOW + 3, 499), (scan::WINDOW, 2101)] {
        page.offset = offset;
        let filter = page.clone();
        let window = host
            .read(move |tx, state| scan::select(tx, state, &filter, &AtomicBool::new(false), room))
            .await;
        let ids: Vec<_> = window.ids.iter().map(hex::encode).collect();
        let end = expected.len().min(window.start + scan::WINDOW + MAX_PAGE);
        assert_eq!(ids, expected[window.start..end]);
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn inspecting_an_account_ignores_the_size_of_the_directory() {
    let host = Host::new(DatabaseConfig::default()).await;
    let chain = Arc::new(Chain::new());
    let (owner, bot, device) = (person_id(3), id(b'M', 3), chain.device);
    let first = chain.clone();
    host.write(move |tx| {
        account(tx, owner, &person(3));
        account(tx, bot, &machine(3, owner));
        first.put(tx, owner, &[(bot, "Backup", false)]);
        for i in 0..5 {
            space(tx, short(b'S', i), owner, NAMESPACES[i % 3], true);
        }
        used(tx, owner, "org.drive", 10, 1);
        member(tx, short(b'S', 0), bot, "machine", "writer", None);
        session(tx, owner, device, 1, NOW + 1);
    })
    .await;
    host.log.take();
    let before = host.detail(owner).await.unwrap();
    let small = host.log.take();
    let service = host.detail(bot).await.unwrap();
    assert_eq!(service["owner"]["id"], hex::encode(owner));
    assert_eq!(service["user"]["name"], "Backup");
    assert_eq!(service["grants"][0]["role"], "writer");
    host.log.take();
    host.write(move |tx| {
        for n in 100..2100 {
            account(tx, id(b'P', n), &person(n));
            space(tx, short(b'S', n), id(b'P', n), "org.drive", true);
            used(tx, id(b'P', n), "org.drive", 9, 9);
            session(tx, id(b'P', n), device, n, NOW + 1);
        }
    })
    .await;
    let after = host.detail(owner).await.unwrap();
    let large = host.log.take();
    assert_eq!(before, after);
    assert_eq!(large.2, 0, "read the account table in order");
    // An unrelated account must not add rows to any index probe.
    assert!(large.0 <= small.0, "{small:?} became {large:?}");
    assert!(large.1 <= small.1 + 2, "{small:?} became {large:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn batches_do_not_query_each_service_or_device() {
    let host = Host::new(DatabaseConfig::default()).await;
    let chain = Chain::new();
    let owner = person_id(3);
    host.write(move |tx| {
        account(tx, owner, &person(3));
        let bots: Vec<_> = (0..200).map(|i| (id(b'M', i), "Bot", false)).collect();
        chain.put(tx, owner, &bots);
        for (i, (bot, ..)) in bots.iter().enumerate() {
            account(tx, *bot, &machine(i, owner));
            space(tx, short(b'S', i), owner, "org.drive", true);
            member(tx, short(b'S', i), *bot, "machine", "writer", None);
            session(tx, *bot, short(b'D', i), i, NOW + 1);
            signin(tx, *bot, short(b'D', i), NOW);
            used(tx, *bot, "org.drive", 1, 1);
        }
    })
    .await;
    host.log.take();
    let view = host.detail(owner).await.unwrap();
    assert_eq!(view["services"].as_array().unwrap().len(), 200);
    let (_, requests, _) = host.log.take();
    assert!(requests < 60, "{requests} requests for 200 services");
}

#[tokio::test(flavor = "multi_thread")]
async fn sparse_services_batch_chains_and_resume_long_namespace_lists() {
    let host = Host::new(DatabaseConfig::default()).await;
    let chain = Chain::new();
    host.write(move |tx| {
        for n in 0..200 {
            let owner = id(b'P', n);
            account(tx, owner, &person(n));
            let bot = id(b'M', n);
            account(tx, bot, &machine(n, owner));
            chain.put(tx, owner, &[(bot, "Archive", n % 2 == 0)]);
            used(tx, bot, "org.drive", n as i64 + 1, 1);
            // Account for the initial prefix chunk, one full follow-up page
            // and a partial page on both usage indexes.
            if n == 7 {
                for i in 0..600 {
                    used(tx, bot, &format!("org.demo{i}"), 2, 3);
                }
            }
        }
    })
    .await;
    host.log.take();
    let users = host
        .read(|tx, state| {
            let ids: Vec<_> = (0..200).map(|n| id(b'M', n)).collect();
            scan::view(tx, state, NOW, &ids)
        })
        .await;
    assert_eq!(users.len(), 200);
    for (n, user) in users.iter().enumerate() {
        assert_eq!(user.name, "Archive");
        assert_eq!(user.revoked, n % 2 == 0);
        assert_eq!(user.stored, n as u64 + 1 + if n == 7 { 1200 } else { 0 });
        assert_eq!(user.namespaces["org.drive"].reserved, 1);
    }
    assert_eq!(users[7].namespaces.len(), 601);
    assert_eq!(users[7].namespaces["org.demo599"].reserved, 3);
    let (_, requests, _) = host.log.take();
    assert!(
        requests < 100,
        "{requests} query groups for 200 unrelated services"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_service_is_only_named_and_revoked_by_its_own_owner() {
    let host = Host::new(DatabaseConfig::default()).await;
    let chain = Chain::new();
    let bot = id(b'M', 0);
    host.write(move |tx| {
        for n in 0..4 {
            account(tx, person_id(n), &person(n));
        }
        account(tx, bot, &machine(0, person_id(2)));
        account(tx, id(b'M', 1), &machine(1, person_id(3)));
        chain.put(tx, person_id(2), &[(bot, "Real", false)]);
        chain.put(
            tx,
            person_id(3),
            &[(bot, "Forged", true), (id(b'M', 1), "Other", false)],
        );
    })
    .await;
    assert_eq!(
        host.list(all("machine", "", "forged", "")).await["total"],
        0
    );
    assert_eq!(host.summary(true).await["totals"]["services"], 2);
    let view = host.detail(bot).await.unwrap();
    assert_eq!(view["user"]["name"], "Real");
    assert_eq!(view["user"]["revoked"], false);
    let other = host.detail(person_id(3)).await.unwrap();
    assert_eq!(other["services"].as_array().unwrap().len(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn private_rows_never_leave_the_transaction() {
    let host = Host::new(DatabaseConfig::default()).await;
    host.seed().await;
    let mut text = host.summary(true).await.to_string();
    text += &host.list(all("", "", "", "")).await.to_string();
    text += &host.detail(person_id(7)).await.unwrap().to_string();
    // The master blob and session key as hexadecimal or a JSON array.
    for private in ["a7a7a7a7", "167,167,167", "master", "session_key"] {
        assert!(!text.contains(private), "exposed {private}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn cached_results_are_bounded_and_cleared_by_changes() {
    let host = Host::new(DatabaseConfig::default()).await;
    host.write(|tx| {
        for n in 2..40 {
            account(tx, person_id(n), &person(n));
        }
    })
    .await;
    let people = all("person", "", "", "");
    assert_eq!(host.list(people.clone()).await["total"], 38);
    assert_eq!(host.summary(false).await["totals"]["people"], 38);
    host.write(|tx| account(tx, person_id(50), &person(50)))
        .await;
    host.log.take();
    // The next page and an equivalent filter reuse the selection.
    let mut next = all("person", "unknown", "  ", "");
    next.offset = 30;
    assert_eq!(host.list(next).await["users"].as_array().unwrap().len(), 8);
    assert_eq!(host.summary(false).await["totals"]["people"], 38);
    assert_eq!(host.log.take().2, 0);
    // A refresh of the summary also updates the following list.
    assert_eq!(host.summary(true).await["totals"]["people"], 39);
    assert_eq!(host.list(people.clone()).await["total"], 39);
    host.write(|tx| account(tx, person_id(51), &person(51)))
        .await;
    host.admin.directory.invalidate();
    assert_eq!(host.summary(false).await["totals"]["people"], 40);
    assert_eq!(host.list(people).await["total"], 40);

    for n in 0..WINDOWS * 2 {
        host.list(all("", "", &format!("user{n}"), "")).await;
    }
    host.list(all("", "", &"x".repeat(MAX_FILTER + 1), ""))
        .await;
    let shared = &host.admin.directory.shared;
    assert_eq!(lock(&shared.windows).len(), WINDOWS);
    assert!(lock(&shared.windows).iter().all(|(f, _)| f.q.len() < 10));
}

fn pause(host: &Host) -> Arc<(Barrier, Barrier)> {
    let gate = Arc::new((Barrier::new(2), Barrier::new(2)));
    host.log.take();
    *lock(&host.log.pause) = Some(gate.clone());
    gate
}

#[tokio::test(flavor = "multi_thread")]
async fn concurrent_refreshes_share_scans_and_never_cache_an_older_state() {
    let host = Arc::new(Host::new(DatabaseConfig::default()).await);
    host.write(|tx| account(tx, person_id(2), &person(2))).await;
    let gate = pause(&host);
    let first = tokio::spawn({
        let host = host.clone();
        async move { host.summary(true).await }
    });
    gate.0.wait().await;
    // The snapshot of the running scan predates this account.
    host.write(|tx| account(tx, person_id(3), &person(3))).await;
    host.admin.directory.invalidate();
    let waiting: Vec<_> = (0..20)
        .map(|_| {
            let host = host.clone();
            tokio::spawn(async move { host.summary(true).await })
        })
        .collect();
    tokio::time::sleep(Duration::from_millis(100)).await;
    // Inspecting an account does not wait for the scan.
    host.detail(person_id(3)).await.unwrap();
    gate.1.wait().await;
    first.await.unwrap();
    for view in waiting {
        assert_eq!(view.await.unwrap()["totals"]["people"], 2);
    }
    // Two pages per scan. Everyone waiting shared the second scan.
    assert_eq!(host.log.take().2, 4);
    assert_eq!(host.summary(false).await["totals"]["people"], 2);
}

#[test]
fn a_refresh_only_reuses_an_earlier_result_after_a_slow_scan() {
    let now = Instant::now();
    let entry = |started: u64, finished: u64| Entry {
        generation: 3,
        started: now - Duration::from_secs(started),
        finished: now - Duration::from_secs(finished),
        value: Arc::new(()),
    };
    let asked = Some(now - Duration::from_secs(1));
    assert!(entry(3, 2).usable(3, None));
    assert!(!entry(3, 2).usable(4, None));
    assert!(!entry(3, 2).usable(3, asked));
    assert!(entry(1, 0).usable(3, asked));
    assert!(entry(30, 2).usable(3, asked));
    assert!(!entry(30, 2).usable(4, asked));
    assert!(!entry(50, 20).usable(3, asked));
}

#[tokio::test(flavor = "multi_thread")]
async fn an_abandoned_search_stops_and_keeps_its_place_until_then() {
    let host = Arc::new(Host::new(DatabaseConfig::default()).await);
    host.write(|tx| {
        for n in 2..1600 {
            account(tx, person_id(n), &person(n));
        }
    })
    .await;
    let gate = pause(&host);
    let first = tokio::spawn({
        let host = host.clone();
        async move { host.list(all("", "", "user1", "")).await }
    });
    gate.0.wait().await;
    first.abort();
    assert!(first.await.unwrap_err().is_cancelled());
    let second = tokio::spawn({
        let host = host.clone();
        async move { host.list(all("", "", "user2@", "")).await }
    });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(host.log.scans.load(Ordering::SeqCst), 1);
    gate.1.wait().await;
    assert_eq!(second.await.unwrap()["total"], 1);
    // One page of the first search, then four and an empty one.
    assert_eq!(host.log.take().2, 6);
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "requires FSYNC_TEST_DATABASE_URL_FILE pointing to an empty, disposable PostgreSQL database"]
async fn live_postgres_values_match_and_changes_reach_other_replicas() {
    let host = Host::postgres(4).await;
    let replica = Host::postgres(4).await;
    host.seed().await;
    agrees_with_reference(&host).await;
    // A change on one replica is visible at once for a single account.
    let user = person_id(6);
    assert_eq!(
        replica.detail(user).await.unwrap()["user"]["status"],
        "active"
    );
    host.write(move |tx| {
        let mut row = person(6);
        row.status = AccountStatus::Suspended;
        account(tx, user, &row);
    })
    .await;
    assert_eq!(
        replica.detail(user).await.unwrap()["user"]["status"],
        "suspended"
    );
    assert_eq!(replica.summary(true).await, host.summary(true).await);
    host.clear().await;
}

/// Peak memory in KiB since the last reset, as reported by Linux.
fn peak() -> u64 {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    status
        .lines()
        .find_map(|l| l.strip_prefix("VmHWM:"))
        .and_then(|v| v.split_whitespace().next()?.parse().ok())
        .unwrap_or(0)
}

async fn measure<T>(host: &Host, label: &str, work: impl Future<Output = T>) -> T {
    let _ = std::fs::write("/proc/self/clear_refs", "5");
    let base = peak();
    host.log.take();
    let started = Instant::now();
    let result = work.await;
    let took = started.elapsed();
    let grown = peak().saturating_sub(base) / 1024;
    let (rows, requests, _) = host.log.take();
    eprintln!("{label:<34} {took:>10.1?} {grown:>6} MiB {rows:>9} rows {requests:>7} read groups");
    result
}

/// One service per ten people, three spaces and one shared space each.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark. Uses SQLite or a disposable PostgreSQL or FoundationDB instance"]
async fn benchmark_large_directory() {
    let people: usize =
        std::env::var("FSYNC_BENCH_ACCOUNTS").map_or(10_000, |v| v.parse().unwrap());
    #[cfg(feature = "foundationdb")]
    let hosted = std::env::var_os("FSYNC_TEST_FDB_CLUSTER_FILE").map(|file| {
        tokio::task::spawn_blocking(move || {
            use fsync_server::store::{FoundationConfig, FoundationStore};
            let config = FoundationConfig {
                cluster_file: Some(file.into()),
                prefix: Some(hex::encode(&fsync_crypto::rng::random32().unwrap()[..8])),
                ..Default::default()
            };
            Arc::new(FoundationStore::open(&config).unwrap()) as Arc<dyn MetaStore>
        })
    });
    #[cfg(not(feature = "foundationdb"))]
    let hosted = None::<tokio::task::JoinHandle<Arc<dyn MetaStore>>>;
    let fdb = hosted.is_some();
    let host = if let Some(store) = hosted {
        Host::with_store(DatabaseConfig::default(), Some(store.await.unwrap())).await
    } else if std::env::var_os("FSYNC_TEST_DATABASE_URL_FILE").is_some() {
        Host::postgres(4).await
    } else {
        Host::new(DatabaseConfig::default()).await
    };
    let chain = Arc::new(Chain::new());
    for start in (0..people).step_by(500) {
        let chain = chain.clone();
        host.write(move |tx| {
            for n in start..people.min(start + 500) {
                let owner = id(b'P', n);
                account(tx, owner, &person(n));
                let bot = id(b'M', n);
                let bots = [(bot, "Nightly backup", n % 100 == 0)];
                let bots = if n % 10 == 0 { &bots[..] } else { &[] };
                chain.put(tx, owner, bots);
                for (i, ns) in NAMESPACES[..3].iter().enumerate() {
                    space(tx, short(b'S', n * 3 + i), owner, ns, true);
                    used(tx, owner, ns, (n * 1000 + i) as i64 + 1, 0);
                }
                let peer = id(b'P', (n + 1) % people);
                member(tx, short(b'S', n * 3), peer, "person", "reader", None);
                for (bot, ..) in bots {
                    account(tx, *bot, &machine(n, owner));
                    member(tx, short(b'S', n * 3), *bot, "machine", "writer", None);
                }
                session(tx, owner, chain.device, n * 2, NOW + 1);
                session(tx, owner, chain.device, n * 2 + 1, NOW - 1);
                signin(tx, owner, chain.device, NOW - 1);
            }
        })
        .await;
    }
    let backend = if fdb {
        "FoundationDB"
    } else if host.admin.state.cfg.database.enabled() {
        "PostgreSQL"
    } else {
        "SQLite"
    };
    eprintln!("{backend}, {people} people");
    let h = &host;
    let user = id(b'P', people / 2 / 10 * 10);
    // Fill connection and allocator caches before measuring.
    h.detail(user).await.unwrap();
    measure(h, "one account", h.detail(user)).await.unwrap();
    let overview = measure(h, "summary", h.summary(true)).await;
    let users = measure(h, "list, first page", h.list(all("person", "", "", ""))).await;
    assert_eq!(overview["totals"]["people"], people);
    assert_eq!(users["total"], people);
    let mut page = all("person", "", "", "");
    page.offset = 100;
    measure(h, "list, second page", h.list(page)).await;
    measure(h, "list, search", h.list(all("person", "", "user77", ""))).await;
    measure(h, "services", h.list(all("machine", "active", "", ""))).await;
    measure(
        h,
        "list, namespace",
        h.list(all("person", "", "", "org.drive")),
    )
    .await;
    measure(
        h,
        "list, unknown namespace",
        h.list(all("person", "", "", "none")),
    )
    .await;
    if fdb {
        // The old all-in-memory single snapshot is not a valid baseline
        // for a directory beyond the native transaction lifetime.
        return;
    }
    let (users, _) = measure(
        h,
        "previous snapshot, any request",
        h.read(reference::snapshot),
    )
    .await;
    assert_eq!(users.len(), people + people.div_ceil(10));
    drop(users);
    host.clear().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn restore_renews_an_overdue_reset_window() {
    use crate::admin::actions::{Change, update};
    use fsync_server::domain::accounts::RESET_DELAY_MS;

    let host = Host::new(DatabaseConfig::default()).await;
    let id = person_id(2);
    let requested = NOW - 9 * 86_400_000;
    host.write(move |tx| {
        let mut row = person(2);
        row.status = AccountStatus::Suspended;
        row.reset_requested_ms = Some(requested);
        row.reset_effective_ms = Some(requested + RESET_DELAY_MS);
        account(tx, id, &row);
    })
    .await;
    let _ = update(
        State(host.admin.clone()),
        Extension(Operator {
            key: [1; 32],
            label: "Operator".into(),
        }),
        Path(hex::encode(id)),
        Json(Change::Restore),
    )
    .await
    .unwrap();
    let row = host
        .read(move |tx, _| t::account::T.get(tx, &id))
        .await
        .unwrap();
    assert_eq!(row.status, AccountStatus::Active);
    assert_eq!(row.reset_requested_ms, Some(requested));
    assert_eq!(row.reset_effective_ms, Some(NOW + RESET_DELAY_MS));
    assert_eq!(
        host.detail(id).await.unwrap()["user"]["resetAt"],
        NOW + RESET_DELAY_MS
    );
}
