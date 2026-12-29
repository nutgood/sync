//! Admission and leader fencing. An election retires the old ticket in
//! the same transaction that names its successor. Every serving transaction
//! reads that ticket with ordinary conflict checking. Neither OS clocks nor
//! the assumed version rate provide mutual exclusion.

use super::*;
use crate::{Replica, ReplicaSample, store::DatabaseActivity};
use bytes::Bytes;
use std::{
    net::SocketAddr,
    sync::Mutex,
    sync::{
        Arc, RwLock,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
use tokio::sync::broadcast;

const MEMBER: u8 = 0xd0;
pub(super) const GATE: u8 = 0xd1;
const BEAT: u8 = 0xd2;
const LEADER: u8 = 0xd3;
const SAMPLE: u8 = 0xd4;
const HIGH_WATER: u8 = 0xda;

fn regressed() -> StoreError {
    invalid(
        "restored FoundationDB version is behind the source. Advance the isolated destination past the source backup version before opening Sync",
    )
}
// Both the database clock and a local observation must expire. Neither
// elapsed time nor a version jump alone can cancel a peer's registration.
const EXPIRE: i64 = 8_000_000;
// Leave room for an ordinary database recovery between two pulses. The
// local lease still ends before another replica can expire our gate.
const LOCAL_LEASE: Duration = Duration::from_millis(7500);
pub(crate) const CONTROL_TIMEOUT_MS: i32 = 6000;
pub(crate) const MAX_NODES: usize = 128;

#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct Peer {
    pub id: i32,
    pub addr: SocketAddr,
    #[serde(with = "serde_bytes")]
    pub certificate: Vec<u8>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct Member {
    id: i32,
    nonce: [u8; 16],
    // Absence always denotes an exclusive deployment.
    peer: Option<Peer>,
}

pub(crate) struct Admission {
    pub(super) credits: super::rates::Credits,
    member: Member,
    pub live: broadcast::Sender<Bytes>,
}

impl Admission {
    pub fn new(endpoint: Option<(SocketAddr, Vec<u8>)>) -> Result<Arc<Self>> {
        let nonce =
            crate::ids::random_bytes::<16>().map_err(|_| invalid("replica id unavailable"))?;
        let id = (i32::from_be_bytes(nonce[..4].try_into().unwrap()) & i32::MAX).max(1);
        let peer = endpoint.map(|(addr, certificate)| Peer {
            id,
            addr,
            certificate,
        });
        Ok(Arc::new(Self {
            member: Member { id, nonce, peer },
            credits: Default::default(),
            live: broadcast::channel(128).0,
        }))
    }
    pub fn id(&self) -> i32 {
        self.member.id
    }
}

pub(crate) struct Pulse {
    pub version: i64,
    pub leader: bool,
    pub peers: Vec<Peer>,
    pub min_peer_version: i64,
}

#[derive(Default)]
enum Binding {
    // Operator commands and server initialization run without a listener.
    #[default]
    Initial,
    Active(Arc<Admission>, Instant),
    Offline(Option<[u8; 16]>),
}

#[derive(Default)]
pub(super) struct Shared {
    binding: RwLock<Binding>,
    attempts_to_join: Mutex<Vec<[u8; 16]>>,
    observed: Mutex<HashMap<[u8; 16], (i64, Instant)>>,
    attempts: AtomicU64,
    commits: AtomicU64,
    conflicts: AtomicU64,
    local_waits: AtomicU64,
    failures: AtomicU64,
    interruptions: AtomicU64,
    micros: AtomicU64,
    pub(super) reclaimed: AtomicU64,
    traffic_commits: AtomicU64,
    traffic_grants: AtomicU64,
    prepaid_grants: AtomicU64,
}

impl Shared {
    pub(super) fn record_traffic(&self, granted: usize, prepaid: bool) {
        if granted != 0 {
            self.traffic_grants.fetch_add(granted as u64, Relaxed);
            if prepaid {
                self.prepaid_grants.fetch_add(granted as u64, Relaxed);
            } else {
                self.traffic_commits.fetch_add(1, Relaxed);
            }
        }
    }

    /// `local_miss` marks an attempt that gave way to another write of this process. It
    /// says nothing about the database and is not one of its conflicts.
    pub(super) fn record(&self, elapsed: Duration, result: &Result<()>, local_miss: bool) {
        self.micros.fetch_add(elapsed.as_micros() as u64, Relaxed);
        if local_miss && matches!(result, Err(StoreError::Conflict)) {
            self.local_waits.fetch_add(1, Relaxed);
            return;
        }
        self.attempts.fetch_add(1, Relaxed);
        let metric = match result {
            Ok(_) => &self.commits,
            Err(e) if e.is_rejection() => return,
            Err(StoreError::Conflict) => &self.conflicts,
            Err(StoreError::Interrupted) => {
                self.interruptions.fetch_add(1, Relaxed);
                &self.failures
            }
            Err(_) => &self.failures,
        };
        metric.fetch_add(1, Relaxed);
    }

    fn binding(&self) -> Result<Option<Arc<Admission>>> {
        match &*self.binding.read().map_err(|_| StoreError::Interrupted)? {
            Binding::Initial => Ok(None),
            Binding::Active(a, until) if Instant::now() < *until => Ok(Some(a.clone())),
            _ => Err(StoreError::Interrupted),
        }
    }
}

fn encode<T: serde::Serialize>(row: &T) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    ciborium::into_writer(row, &mut out).map_err(|_| invalid("replica encoding failed"))?;
    Ok(out)
}

fn decode<T: serde::de::DeserializeOwned>(v: &[u8]) -> Result<T> {
    ciborium::from_reader(v).map_err(|_| invalid("invalid FoundationDB replica record"))
}

fn read_version(tx: &Transaction) -> Result<i64> {
    block_on(tx.get_read_version()).map_err(classify)
}

fn stamp(bytes: &[u8]) -> Result<i64> {
    Ok(i64::from_be_bytes(
        bytes
            .try_into()
            .map_err(|_| invalid("invalid lease version"))?,
    ))
}

impl FoundationStore {
    pub(crate) fn activity(&self) -> DatabaseActivity {
        let s = &self.shared;
        DatabaseActivity {
            attempts: s.attempts.load(Relaxed),
            commits: s.commits.load(Relaxed),
            conflicts: s.conflicts.load(Relaxed),
            local_waits: s.local_waits.load(Relaxed),
            failures: s.failures.load(Relaxed),
            timeouts: s.interruptions.load(Relaxed),
            write_us: s.micros.load(Relaxed),
            reclaimed_generations: s.reclaimed.load(Relaxed),
            traffic_commits: s.traffic_commits.load(Relaxed),
            traffic_grants: s.traffic_grants.load(Relaxed),
            prepaid_grants: s.prepaid_grants.load(Relaxed),
            ..Default::default()
        }
    }

    pub(crate) fn offline(&self) {
        let mut state = self
            .shared
            .binding
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let previous = match &*state {
            Binding::Active(old, _) => Some(old.member.nonce),
            Binding::Offline(id) => *id,
            Binding::Initial => None,
        };
        *state = Binding::Offline(previous);
    }

    pub(crate) fn bind(&self, admission: &Arc<Admission>, start: Instant) -> Result<()> {
        let until = start + LOCAL_LEASE;
        if Instant::now() >= until {
            return Err(StoreError::Interrupted);
        }
        let mut state = self
            .shared
            .binding
            .write()
            .map_err(|_| StoreError::Interrupted)?;
        match &*state {
            Binding::Initial => {}
            Binding::Offline(previous) if *previous != Some(admission.member.nonce) => {}
            Binding::Active(previous, old_until)
                if Arc::ptr_eq(previous, admission) && Instant::now() < *old_until => {}
            // Never revive a session after a stalled executor, even when
            // the heartbeat itself eventually succeeded in the database.
            _ => return Err(StoreError::Interrupted),
        }
        *state = Binding::Active(admission.clone(), until);
        Ok(())
    }

    pub(crate) fn current(&self) -> Result<Arc<Admission>> {
        self.shared.binding()?.ok_or(StoreError::Interrupted)
    }

    pub(super) fn fence(&self, tx: &Transaction) -> Result<Option<Arc<Admission>>> {
        let admission = self.shared.binding()?;
        if let Some(a) = &admission {
            let gate = tx.get(&self.key(GATE, &a.id().to_be_bytes()), false);
            let schema = tx.get(&self.key(SCHEMA, &[]), false);
            if block_on(gate).map_err(classify)?.as_deref() != Some(&a.member.nonce[..])
                || block_on(schema).map_err(classify)?.as_deref() != Some(FORMAT)
            {
                return Err(StoreError::Interrupted);
            }
        }
        Ok(admission)
    }

    pub(super) fn recheck(&self, admission: &Option<Arc<Admission>>) -> Result<()> {
        match (admission, self.shared.binding()?) {
            (Some(old), Some(now)) if Arc::ptr_eq(&now, old) => Ok(()),
            (None, None) => Ok(()),
            _ => Err(StoreError::Interrupted),
        }
    }

    fn leader(&self, tx: &Transaction) -> Result<Option<i32>> {
        get(tx, &self.key(LEADER, &[]))?
            .map(|b| {
                Ok(i32::from_be_bytes(
                    b.as_slice()
                        .try_into()
                        .map_err(|_| invalid("invalid leader"))?,
                ))
            })
            .transpose()
    }

    fn members(&self, tx: &Transaction) -> Result<Vec<(Member, i64)>> {
        let (lo, hi) = prefix_range(&self.key(MEMBER, &[]));
        let rows = range(tx, lo, hi, MAX_NODES + 1, false)?;
        if rows.len() > MAX_NODES {
            return Err(invalid("replica registry is full"));
        }
        let mut reads = Vec::with_capacity(rows.len());
        for (key, bytes) in rows {
            let m: Member = decode(&bytes)?;
            if key[TABLE_START..] != m.id.to_be_bytes()
                || m.peer.as_ref().is_some_and(|p| p.id != m.id)
            {
                return Err(invalid("inconsistent replica identity"));
            }
            // Read-only heartbeat observations do not contend. A decision
            // to evict below always re-reads with a conflict range.
            reads.push((tx.get(&self.key(BEAT, &m.id.to_be_bytes()), true), m));
        }
        reads
            .into_iter()
            .map(|(read, m)| {
                let bytes = block_on(read)
                    .map_err(classify)?
                    .ok_or(StoreError::Interrupted)?;
                Ok((m, stamp(&bytes)?))
            })
            .collect()
    }

    /// Remember even an admission whose commit acknowledgement got lost.
    /// A new session can retire our attempts immediately without evicting
    /// a different process that happens to share an address or numeric id.
    fn remember(&self, nonce: [u8; 16]) -> Result<Vec<[u8; 16]>> {
        let mut attempts = self
            .shared
            .attempts_to_join
            .lock()
            .map_err(|_| StoreError::Interrupted)?;
        if !attempts.contains(&nonce) {
            if attempts.len() == MAX_NODES {
                attempts.remove(0);
            }
            attempts.push(nonce);
        }
        Ok(attempts.clone())
    }

    pub(crate) fn leave(&self) -> Result<()> {
        self.offline();
        let attempts = self
            .shared
            .attempts_to_join
            .lock()
            .map_err(|_| StoreError::Interrupted)?
            .clone();
        self.retry(|tx| {
            let leader = self.leader(tx)?;
            for (member, _) in self.members(tx)? {
                if !attempts.contains(&member.nonce) {
                    continue;
                }
                let id = member.id.to_be_bytes();
                if get(tx, &self.key(GATE, &id))?.as_deref() != Some(&member.nonce[..]) {
                    return Err(StoreError::Interrupted);
                }
                for tag in [GATE, MEMBER, BEAT, SAMPLE] {
                    tx.clear(&self.key(tag, &id));
                }
                if leader == Some(member.id) {
                    tx.clear(&self.key(LEADER, &[]));
                }
            }
            Ok(())
        })
    }

    // Versions can jump on database recovery. Do not evict a peer until
    // its heartbeat was also observed unchanged for a full local interval.
    fn observe(&self, members: &[(Member, i64)], version: i64) -> Result<Vec<[u8; 16]>> {
        let mut observed = self
            .shared
            .observed
            .lock()
            .map_err(|_| StoreError::Interrupted)?;
        let mut expired = Vec::new();
        let now = Instant::now();
        let mut retained = HashMap::new();
        for (member, beat) in members {
            if *beat > version {
                return Err(regressed());
            }
            let nonce = member.nonce;
            let start = observed
                .get(&nonce)
                .filter(|(last, _)| last == beat)
                .map_or(now, |(_, at)| *at);
            retained.insert(nonce, (*beat, start));
            if version - *beat > EXPIRE && now.duration_since(start) >= Duration::from_secs(8) {
                expired.push(nonce);
            }
        }
        *observed = retained;
        Ok(expired)
    }

    pub(super) fn check_clock(&self, tx: &Transaction) -> Result<i64> {
        let version = read_version(tx)?;
        let last = block_on(tx.get(&self.key(HIGH_WATER, &[]), true)).map_err(classify)?;
        if let Some(bytes) = last {
            let v = i64::from_le_bytes(
                bytes
                    .as_ref()
                    .try_into()
                    .map_err(|_| invalid("invalid version watermark"))?,
            );
            if version < v {
                return Err(regressed());
            }
        }
        Ok(version)
    }

    /// A read version obtained after the join commit is an upper bound
    /// on the version at which every peer can see the new member.
    pub(crate) fn live_barrier(&self) -> Result<i64> {
        read_version(&self.begin()?)
    }

    /// A lost reply to a renewal can only trigger a fresh pulse after a
    /// successful independent read of this exact, still-live admission.
    /// Never retry a join with an uncertain outcome or replay a user write.
    pub(crate) fn renew(&self, a: &Admission, workers: bool) -> Result<Pulse> {
        self.confirm_renewal(a, self.pulse(a, false, workers))
    }

    fn confirm_renewal(&self, a: &Admission, result: Result<Pulse>) -> Result<Pulse> {
        if matches!(result, Err(StoreError::Interrupted)) {
            let tx = self.begin()?;
            if self
                .fence(&tx)?
                .is_some_and(|active| active.member.nonce == a.member.nonce)
            {
                return Err(StoreError::Conflict);
            }
        }
        result
    }

    pub(crate) fn pulse(&self, a: &Admission, joining: bool, workers: bool) -> Result<Pulse> {
        let previous = match &*self
            .shared
            .binding
            .read()
            .map_err(|_| StoreError::Interrupted)?
        {
            Binding::Offline(id) if joining => *id,
            Binding::Initial if joining => None,
            Binding::Active(bound, until)
                if !joining && Instant::now() < *until && a.member.nonce == bound.member.nonce =>
            {
                None
            }
            _ => return Err(StoreError::Interrupted),
        };
        let attempted = if joining {
            self.remember(a.member.nonce)?
        } else {
            Vec::new()
        };
        self.retry_with_timeout(CONTROL_TIMEOUT_MS, |tx| {
            let version = self.check_clock(tx)?;
            if get(tx, &self.key(SCHEMA, &[]))?.as_deref() != Some(FORMAT) {
                return Err(invalid("unsupported FoundationDB metadata format"));
            }
            let mut leader = self.leader(tx)?;
            let mut peers = Vec::new();
            let mut min_peer_version = i64::MAX;
            let mut found = false;
            let members = self.members(tx)?;
            let expired = self.observe(&members, version)?;
            for (m, last) in members {
                let id = m.id.to_be_bytes();
                let old = previous == Some(m.nonce) || attempted.contains(&m.nonce);
                if m.nonce != a.member.nonce && (old || expired.contains(&m.nonce)) {
                    if get(tx, &self.key(BEAT, &id))?.as_deref() != Some(&last.to_be_bytes()[..]) {
                        return Err(StoreError::Conflict);
                    }
                    for t in [GATE, MEMBER, BEAT, SAMPLE] {
                        tx.clear(&self.key(t, &id));
                    }
                    if leader == Some(m.id) {
                        tx.clear(&self.key(LEADER, &[]));
                        leader = None;
                    }
                    continue;
                }
                if m.nonce == a.member.nonce {
                    found = true;
                    continue;
                }
                if m.id == a.id() {
                    return Err(invalid("duplicate replica identifier"));
                }
                let (Some(other), Some(own)) = (m.peer, &a.member.peer) else {
                    return Err(StoreError::Superseded);
                };
                if other.addr == own.addr {
                    return Err(StoreError::Superseded);
                }
                min_peer_version = min_peer_version.min(last);
                peers.push(other);
            }
            let key = a.id().to_be_bytes();
            if joining {
                if found || peers.len() >= MAX_NODES {
                    return Err(invalid("replica cannot be admitted"));
                }
                tx.set(&self.key(MEMBER, &key), &encode(&a.member)?);
                tx.set(&self.key(GATE, &key), &a.member.nonce);
            } else if !found
                || get(tx, &self.key(GATE, &key))?.as_deref() != Some(&a.member.nonce[..])
            {
                return Err(StoreError::Interrupted);
            }
            let beat = self.key(BEAT, &key);
            if !joining {
                // A delayed renewal whose acknowledgement was lost cannot
                // overwrite the heartbeat of a later successful attempt.
                let (lo, hi) = prefix_range(&beat);
                tx.add_conflict_range(&lo, &hi, foundationdb::options::ConflictRangeType::Read)
                    .map_err(classify)?;
            }
            tx.set(&beat, &version.to_be_bytes());
            tx.atomic_op(
                &self.key(HIGH_WATER, &[]),
                &version.to_le_bytes(),
                foundationdb::options::MutationType::Max,
            );
            if workers && leader.is_none() {
                tx.set(&self.key(LEADER, &[]), &key);
                leader = Some(a.id());
            }
            Ok(Pulse {
                version,
                leader: leader == Some(a.id()),
                peers,
                min_peer_version,
            })
        })
    }

    pub(crate) fn report(&self, id: i32, body: &str) -> Result<()> {
        if body.len() > 90_000 || self.current()?.id() != id {
            return Err(StoreError::Interrupted);
        }
        self.retry(|tx| {
            if self.fence(tx)?.is_none_or(|a| a.id() != id) {
                return Err(StoreError::Interrupted);
            }
            let version = read_version(tx)?;
            tx.set(
                &self.key(SAMPLE, &id.to_be_bytes()),
                &[&version.to_be_bytes()[..], body.as_bytes()].concat(),
            );
            Ok(())
        })
    }

    pub(crate) fn replicas(&self, local: i32) -> Result<Vec<Replica>> {
        let tx = self.begin()?;
        self.fence(&tx)?;
        let version = read_version(&tx)?;
        let leader = self.leader(&tx)?;
        let (lo, hi) = prefix_range(&self.key(SAMPLE, &[]));
        let samples: HashMap<_, _> = range(&tx, lo, hi, MAX_NODES, false)?.into_iter().collect();
        let mut replicas = Vec::new();
        // Show all registered peers until their gate is actually revoked.
        // Version jumps alone are insufficient evidence of departure.
        for (member, _) in self.members(&tx)? {
            let id = member.id;
            let sample = samples
                .get(&self.key(SAMPLE, &id.to_be_bytes()))
                .and_then(|v| {
                    let (at, body) = v.split_first_chunk::<8>()?;
                    let age = version.saturating_sub(i64::from_be_bytes(*at)).max(0) / 1000;
                    let sample: ReplicaSample = serde_json::from_slice(body).ok()?;
                    Some((age, sample))
                });
            let (age_ms, sample) = sample.unzip();
            replicas.push(Replica {
                id,
                local: local == id,
                leader: leader == Some(id),
                age_ms,
                sample,
            });
        }
        Ok(replicas)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires FSYNC_TEST_FDB_CLUSTER_FILE"]
    fn a_restore_must_advance_past_persisted_versions() -> Result<()> {
        let store = super::super::tests::open()?;
        let future = read_version(&store.begin()?)? + 1_000_000_000_000;
        let key = store.key(HIGH_WATER, &[]);
        store.retry(|tx| {
            tx.set(&key, &future.to_le_bytes());
            Ok(())
        })?;
        let cfg = FoundationConfig {
            cluster_file: Some(
                std::env::var_os("FSYNC_TEST_FDB_CLUSTER_FILE")
                    .unwrap()
                    .into(),
            ),
            prefix: Some(hex::encode(&store.root[3..])),
            ..Default::default()
        };
        assert!(matches!(FoundationStore::open(&cfg),
            Err(StoreError::Backend(m)) if m.contains("Advance the isolated destination")));
        assert!(
            store
                .pulse(Admission::new(None)?.as_ref(), true, true)
                .is_err()
        );
        store.retry(|tx| {
            tx.clear(&key);
            Ok(())
        })?;
        let a = Admission::new(None)?;
        store.pulse(&a, true, true)?;
        store.bind(&a, Instant::now())?;
        store.retry(|tx| {
            tx.set(
                &store.key(BEAT, &a.id().to_be_bytes()),
                &future.to_be_bytes(),
            );
            Ok(())
        })?;
        assert!(matches!(store.pulse(&a, false, true),
            Err(StoreError::Backend(m)) if m.contains("behind the source")));
        Ok(())
    }

    #[test]
    #[ignore = "requires FSYNC_TEST_FDB_CLUSTER_FILE"]
    fn missed_admission_replies_and_repeated_reconnects_retire_all_owned_nonces() -> Result<()> {
        let store = super::super::tests::open()?;
        for _ in 0..5 {
            // A committed join with a lost response has no local binding.
            assert!(
                store
                    .pulse(Admission::new(None)?.as_ref(), true, true)?
                    .leader
            );
            store.offline();
            let a = Admission::new(None)?;
            assert!(store.pulse(&a, true, true)?.leader);
            store.bind(&a, Instant::now())?;
            assert_eq!(store.members(&store.begin()?)?.len(), 1);
            store.offline();
            assert!(store.bind(&a, Instant::now()).is_err());
        }
        store.leave()?;
        assert!(store.members(&store.begin()?)?.is_empty());
        assert_eq!(store.leader(&store.begin()?)?, None);
        Ok(())
    }

    #[test]
    #[ignore = "requires FSYNC_TEST_FDB_CLUSTER_FILE"]
    fn version_jump_alone_cannot_expire_a_live_peer() -> Result<()> {
        let db = super::super::tests::open()?;
        let a = Admission::new(None)?;
        let b = Admission::new(None)?;
        let v = db.pulse(&a, true, true)?.version;
        db.bind(&a, Instant::now())?;
        let member = b.member.clone();
        assert!(
            db.observe(&[(member.clone(), v)], v + EXPIRE * 100)?
                .is_empty()
        );
        let past = Instant::now() - Duration::from_secs(9);
        db.shared
            .observed
            .lock()
            .unwrap()
            .insert(member.nonce, (v, past));
        assert!(db.observe(&[(member.clone(), v)], v + 1000)?.is_empty());
        assert!(
            db.observe(&[(member.clone(), v + 1)], v + EXPIRE * 100)?
                .is_empty()
        );
        db.shared
            .observed
            .lock()
            .unwrap()
            .insert(member.nonce, (v + 1, past));
        assert_eq!(
            db.observe(&[(member.clone(), v + 1)], v + EXPIRE * 100)?,
            vec![member.nonce]
        );
        Ok(())
    }

    #[test]
    #[ignore = "requires FSYNC_TEST_FDB_CLUSTER_FILE"]
    fn ambiguous_renewal_requires_a_fresh_gate_read() -> Result<()> {
        let db = super::super::tests::open()?;
        let a = Admission::new(None)?;
        db.pulse(&a, true, true)?;
        db.bind(&a, Instant::now())?;
        let uncertain = || Err(classify(FdbError::from_code(1021)));
        db.pulse(&a, false, true)?;
        assert!(matches!(
            db.confirm_renewal(&a, uncertain()),
            Err(StoreError::Conflict)
        ));
        assert!(db.renew(&a, true)?.leader);
        db.retry(|tx| {
            tx.clear(&db.key(GATE, &a.id().to_be_bytes()));
            Ok(())
        })?;
        assert!(matches!(
            db.confirm_renewal(&a, uncertain()),
            Err(StoreError::Interrupted)
        ));
        Ok(())
    }

    #[test]
    fn application_tables_leave_room_for_replica_keys_and_owner_indexes() {
        for t in Table::ALL {
            assert!((1..0x50).contains(&t.id()), "{}", t.name());
            assert!(t.id() | 0x80 < MEMBER);
        }
    }

    #[test]
    #[ignore = "requires FSYNC_TEST_FDB_CLUSTER_FILE"]
    fn elapsed_local_lease_requires_a_new_session() -> Result<()> {
        let store = super::super::tests::open()?;
        let a = Admission::new(None)?;
        store.pulse(&a, true, true)?;
        *store.shared.binding.write().unwrap() = Binding::Active(a.clone(), Instant::now());
        assert!(store.current().is_err());
        assert!(store.pulse(&a, false, true).is_err());
        assert!(store.bind(&a, Instant::now()).is_err());
        store.offline();
        assert!(store.bind(&a, Instant::now()).is_err());
        let b = Admission::new(None)?;
        assert!(store.pulse(&b, true, true)?.leader);
        store.bind(&b, Instant::now())?;
        assert_eq!(store.current()?.id(), b.id());
        Ok(())
    }
}

#[cfg(test)]
mod metrics {
    use super::*;

    #[test]
    fn local_waits_and_rejections_are_not_database_trouble() {
        let shared = Shared::default();
        let totals = || {
            [
                &shared.attempts,
                &shared.commits,
                &shared.conflicts,
                &shared.local_waits,
                &shared.failures,
                &shared.interruptions,
            ]
            .map(|n| n.load(Relaxed))
        };
        let record = |result, local| shared.record(Duration::ZERO, &result, local);
        record(Err(StoreError::Conflict), true);
        assert_eq!(totals(), [0, 0, 0, 1, 0, 0]);
        record(Ok(()), false);
        record(Err(StoreError::Conflict), false);
        assert_eq!(totals(), [2, 1, 1, 1, 0, 0]);
        for rejected in [
            StoreError::TooLarge,
            StoreError::Superseded,
            StoreError::Aborted,
        ] {
            record(Err(rejected), false);
        }
        assert_eq!(totals(), [5, 1, 1, 1, 0, 0]);
        record(Err(StoreError::Interrupted), false);
        record(Err(StoreError::PoolBusy), false);
        assert_eq!(totals(), [7, 1, 1, 1, 2, 1]);
    }
}
