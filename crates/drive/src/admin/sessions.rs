//! Single-server tickets die with the process. Cluster tickets are
//! short-lived and usable only on nodes with matching operator policy.
use std::sync::Mutex;

use fsync_server::{Dir, KeyRange, MetaStore, Table, WriteTx, run_read, store::tables::MapTable};
use serde::{Deserialize, Serialize};

use super::*;

const PREFIX: &[u8] = b"admin/session/1/";
const SESSIONS: MapTable<Session> = MapTable::new(Table::Transient);

pub(super) struct Sessions {
    db: Arc<dyn MetaStore>,
    mode: Mode,
}

enum Mode {
    Local(Mutex<HashMap<Id, Session>>),
    Shared(Id),
}

#[derive(Serialize, Deserialize)]
struct Session {
    label: String,
    expires: Ms,
    idle: Ms,
}

impl Session {
    fn valid(&self, now: Ms) -> bool {
        self.expires > now && self.idle > now
    }
    fn operator(&self, key: Id) -> Operator {
        Operator {
            key,
            label: self.label.clone(),
        }
    }
    fn touch(&mut self, key: Id, now: Ms) -> Operator {
        // Concurrent requests can arrive in a different order at the database.
        self.idle = self.idle.max(now.saturating_add(IDLE));
        self.operator(key)
    }
}

fn ticket(policy: &Id, key: &Id) -> Vec<u8> {
    [PREFIX, policy, key].concat()
}

fn insert(
    tx: &mut dyn WriteTx,
    id: &[u8],
    session: &Session,
    now: Ms,
) -> std::result::Result<(), StoreError> {
    // Bound the total across policy changes as well as across replicas.
    let rows = SESSIONS.scan(
        tx,
        KeyRange::prefix(PREFIX, &mut Vec::new()),
        MAX_SESSIONS,
        Dir::Asc,
    )?;
    let mut active = Vec::new();
    for (key, entry) in rows {
        if entry.valid(now) {
            active.push((entry.idle, key));
        } else {
            SESSIONS.delete(tx, &key)?;
        }
    }
    // An authorized operator must be able to recover from an abandoned tab.
    if active.len() >= MAX_SESSIONS
        && let Some((_, key)) = active.into_iter().min()
    {
        SESSIONS.delete(tx, &key)?;
    }
    SESSIONS.put(tx, id, session)
}

impl Sessions {
    pub(super) fn new(
        state: &AppState,
        admin_url: &str,
        key: Option<&blake3::Hash>,
        oidc: Option<&sso::Policy>,
    ) -> std::result::Result<Self, Failure> {
        let mode = if state.cfg.cluster {
            let policy = serde_json::to_vec(&(
                &state.cfg.public_url,
                admin_url,
                key.map(blake3::Hash::as_bytes),
                oidc.map(sso::Policy::binding),
            ))?;
            Mode::Shared(*blake3::hash(&policy).as_bytes())
        } else {
            Mode::Local(Mutex::default())
        };
        Ok(Self {
            db: state.meta.clone(),
            mode,
        })
    }

    pub(super) async fn issue(
        &self,
        op: Operator,
        now: Ms,
        expires: Ms,
        event: journal::Event,
    ) -> Result<()> {
        let session = Session {
            label: op.label,
            expires,
            idle: now.saturating_add(IDLE),
        };
        match &self.mode {
            Mode::Local(entries) => {
                run_write(self.db.clone(), move |tx| event.record(tx)).await?;
                let mut entries = entries.lock().map_err(|_| UNAVAILABLE)?;
                entries.retain(|_, s| s.valid(now));
                if entries.len() >= MAX_SESSIONS
                    && let Some(key) = entries
                        .iter()
                        .min_by_key(|(_, s)| s.idle)
                        .map(|(key, _)| *key)
                {
                    entries.remove(&key);
                }
                entries.insert(op.key, session);
            }
            Mode::Shared(policy) => {
                let id = ticket(policy, &op.key);
                run_write(self.db.clone(), move |tx| {
                    insert(tx, &id, &session, now)?;
                    event.record(tx)
                })
                .await?;
            }
        }
        Ok(())
    }

    pub(super) async fn authorize(&self, key: Id, now: Ms) -> Result<Operator> {
        match &self.mode {
            Mode::Local(entries) => {
                let mut entries = entries.lock().map_err(|_| UNAVAILABLE)?;
                entries.retain(|_, s| s.valid(now));
                Ok(entries.get_mut(&key).ok_or(UNAUTHORIZED)?.touch(key, now))
            }
            Mode::Shared(policy) => {
                let id = ticket(policy, &key);
                run_write(self.db.clone(), move |tx| {
                    let mut s = SESSIONS
                        .get(tx, &id)?
                        .filter(|s| s.valid(now))
                        .ok_or(UNAUTHORIZED)?;
                    let op = s.touch(key, now);
                    SESSIONS.put(tx, &id, &s)?;
                    Ok(op)
                })
                .await
            }
        }
    }

    /// Check a ticket without extending its idle time.
    pub(super) async fn observe(&self, key: Id, now: Ms) -> Result<Operator> {
        match &self.mode {
            Mode::Local(entries) => {
                let entries = entries.lock().map_err(|_| UNAVAILABLE)?;
                let session = entries.get(&key).filter(|s| s.valid(now));
                Ok(session.ok_or(UNAUTHORIZED)?.operator(key))
            }
            Mode::Shared(policy) => {
                let id = ticket(policy, &key);
                run_read(self.db.clone(), move |tx| {
                    let session = SESSIONS.get(tx, &id)?.filter(|s| s.valid(now));
                    Ok(session.ok_or(UNAUTHORIZED)?.operator(key))
                })
                .await
            }
        }
    }

    pub(super) async fn logout(&self, key: Id, event: journal::Event) -> Result<()> {
        let id = match &self.mode {
            Mode::Local(entries) => {
                entries.lock().map_err(|_| UNAVAILABLE)?.remove(&key);
                None
            }
            Mode::Shared(policy) => Some(ticket(policy, &key)),
        };
        run_write(self.db.clone(), move |tx| {
            if let Some(id) = &id {
                SESSIONS.delete(tx, id)?;
            }
            event.record(tx)
        })
        .await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fsync_server::SqliteStore;

    async fn issue(store: &Sessions, key: u8, now: Ms, provider_expiry: Ms) {
        let operator = Operator {
            key: [key; 32],
            label: "test".into(),
        };
        let event = journal::Event::new(&operator, now, "Sign in", None, "Test".into()).unwrap();
        store
            .issue(operator, now, provider_expiry, event)
            .await
            .unwrap();
    }

    #[tokio::test]
    async fn shared_tickets_expire_revoke_and_require_the_same_operator_configuration() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(SqliteStore::open(dir.path().join("test.db")).unwrap());
        let replica = |binding| Sessions {
            db: db.clone(),
            mode: Mode::Shared([binding; 32]),
        };
        let a = replica(9);
        let b = replica(9);
        let other = replica(8);
        issue(&a, 1, 1, LIFETIME).await;
        assert!(other.authorize([1; 32], 2).await.is_err());
        b.authorize([1; 32], IDLE).await.unwrap();
        assert!(a.authorize([1; 32], 2 * IDLE).await.is_err());
        issue(&b, 2, 2, 100).await;
        a.authorize([2; 32], 99).await.unwrap();
        assert!(b.authorize([2; 32], 100).await.is_err());
        issue(&b, 3, 3, LIFETIME).await;
        let op = a.authorize([3; 32], 4).await.unwrap();
        assert_eq!(op.label, "test");
        let event = journal::Event::new(&op, 5, "Sign out", None, "Test".into()).unwrap();
        a.logout(op.key, event).await.unwrap();
        assert!(b.authorize([3; 32], 6).await.is_err());
    }

    #[tokio::test]
    async fn background_requests_never_extend_the_idle_time() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(SqliteStore::open(dir.path().join("test.db")).unwrap());
        for mode in [Mode::Local(Mutex::default()), Mode::Shared([7; 32])] {
            let store = Sessions {
                db: db.clone(),
                mode,
            };
            issue(&store, 1, 0, LIFETIME).await;
            for now in [1, IDLE / 2, IDLE - 1] {
                let op = store.observe([1; 32], now).await.unwrap();
                assert_eq!(op.label, "test");
            }
            assert!(store.observe([1; 32], IDLE).await.is_err());
            assert!(store.authorize([1; 32], IDLE).await.is_err());
            // Real activity still counts, up to the end of the session.
            issue(&store, 2, 0, 2 * IDLE).await;
            store.authorize([2; 32], IDLE - 1).await.unwrap();
            store.observe([2; 32], 2 * IDLE - 2).await.unwrap();
            assert!(store.observe([2; 32], 2 * IDLE - 1).await.is_err());
            assert!(store.observe([3; 32], 1).await.is_err());
        }
    }

    #[tokio::test]
    async fn ticket_limit_evicts_the_least_recently_used_operator_globally() {
        let dir = tempfile::tempdir().unwrap();
        let db = Arc::new(SqliteStore::open(dir.path().join("test.db")).unwrap());
        let store = Sessions {
            db,
            mode: Mode::Shared([42; 32]),
        };
        for i in 0..MAX_SESSIONS {
            issue(&store, i as u8, i as Ms, LIFETIME).await;
        }
        store.authorize([0; 32], 100).await.unwrap();
        issue(&store, 100, 101, LIFETIME).await;
        store.authorize([0; 32], 102).await.unwrap();
        store.authorize([100; 32], 102).await.unwrap();
        assert!(store.authorize([1; 32], 102).await.is_err());
    }
}
