//! Admission and leader fencing. An election retires the old ticket in
//! the same transaction that names its successor. Every serving transaction
//! reads that ticket with ordinary conflict checking. Neither OS clocks nor
//! the assumed version rate provide mutual exclusion.

use super::*;
use crate::{Replica, ReplicaSample, store::DatabaseActivity};
use bytes::Bytes;
use std::{
    net::SocketAddr,
    sync::{
        Arc, RwLock,
        atomic::{AtomicU64, Ordering::Relaxed},
    },
    time::{Duration, Instant},
};
use tokio::sync::broadcast;

const MEMBER: u8 = 0xd0;
const GATE: u8 = 0xd1;
const BEAT: u8 = 0xd2;
const LEADER: u8 = 0xd3;
const SAMPLE: u8 = 0xd4;
// Versions normally advance at about a million per second. A jump can
// cause early re-admission, never a second owner of the same ticket.
const EXPIRE: i64 = 8_000_000;
const LOCAL_LEASE: Duration = Duration::from_secs(4);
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
    attempts: AtomicU64,
    commits: AtomicU64,
    conflicts: AtomicU64,
    failures: AtomicU64,
    interruptions: AtomicU64,
    micros: AtomicU64,
    pub(super) reclaimed: AtomicU64,
}

impl Shared {
    pub(super) fn record(&self, elapsed: Duration, result: &Result<()>) {
        self.attempts.fetch_add(1, Relaxed);
        self.micros.fetch_add(elapsed.as_micros() as u64, Relaxed);
        let metric = match result {
            Ok(_) => &self.commits,
            Err(StoreError::Aborted) => return,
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
            failures: s.failures.load(Relaxed),
            timeouts: s.interruptions.load(Relaxed),
            write_us: s.micros.load(Relaxed),
            reclaimed_generations: s.reclaimed.load(Relaxed),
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

    /// A read version obtained after the join commit is an upper bound
    /// on the version at which every peer can see the new member.
    pub(crate) fn live_barrier(&self) -> Result<i64> {
        read_version(&self.begin()?)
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
        self.retry(|tx| {
            let version = read_version(tx)?;
            if get(tx, &self.key(SCHEMA, &[]))?.as_deref() != Some(FORMAT) {
                return Err(invalid("unsupported FoundationDB metadata format"));
            }
            let mut leader = self.leader(tx)?;
            let mut peers = Vec::new();
            let mut min_peer_version = i64::MAX;
            let mut found = false;
            for (m, last) in self.members(tx)? {
                let id = m.id.to_be_bytes();
                let old = previous == Some(m.nonce);
                if old || version.saturating_sub(last) > EXPIRE {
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
                    return Err(invalid(
                        "an incompatible server already holds this deployment",
                    ));
                };
                if other.addr == own.addr {
                    return Err(invalid("another replica advertises this LIVE address"));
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
            tx.set(&self.key(BEAT, &key), &version.to_be_bytes());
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
        for (member, last) in self.members(&tx)? {
            if version.saturating_sub(last) > EXPIRE {
                continue;
            }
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
