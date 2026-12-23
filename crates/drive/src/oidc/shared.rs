//! One-use login challenges for deployments without sticky sessions.
//! The random 32-byte browser proof exists only in the initiating tab and in
//! the two HTTP handlers. PostgreSQL holds an authenticated envelope, never
//! a browser proof, verifier, plaintext nonce or provider credential.
use fsync_crypto::{aead, secret::AeadKey};
use fsync_server::{Dir, KeyRange, StoreError, WriteTx, store::tables::MapTable};
use serde::Serialize;
use zeroize::Zeroizing;

use super::*;

const ATTEMPTS: MapTable<Pending> = MapTable::new(Table::Transient);
const INDEX: &[u8] = b"oidc/expiry/1/";
const LOGIN: &[u8] = b"oidc/login/1/";

#[derive(Serialize, Deserialize)]
struct Pending {
    created: Ms,
    // Like host::Registration, this is only the digest of a setup link.
    invitation: Option<[u8; 32]>,
    nonce: [u8; 24],
    ciphertext: Vec<u8>,
}

fn browser_key(proof: &str) -> Result<AeadKey, Denied> {
    let mut bytes = Zeroizing::new([0u8; 32]);
    hex::decode_to_slice(proof, &mut *bytes).map_err(|_| INVALID)?;
    AeadKey::from_slice(&*bytes).map_err(|_| INVALID)
}

fn key(binding: &[u8; 32], state: &str) -> Vec<u8> {
    [LOGIN, binding, &digest(state)].concat()
}

fn index(id: &[u8], created: Ms) -> Vec<u8> {
    let (binding, hash) = id[LOGIN.len()..].split_at(32);
    [
        INDEX,
        binding,
        &created.saturating_add(FLOW_MS).to_be_bytes(),
        hash,
    ]
    .concat()
}

fn context(id: &[u8], created: Ms, invitation: Option<[u8; 32]>) -> Vec<u8> {
    // Fixed length identifier and timestamp followed by either zero or 32 bytes.
    [
        id,
        &created.to_be_bytes(),
        invitation.as_slice().as_flattened(),
    ]
    .concat()
}

impl Pending {
    fn new(
        id: &[u8],
        created: Ms,
        invitation: Option<[u8; 32]>,
        proof: &str,
        challenge: &[u8],
    ) -> Result<Self, Denied> {
        let nonce = aead::random_nonce().map_err(|_| UNAVAILABLE)?;
        let ciphertext = aead::seal(
            &browser_key(proof)?,
            &nonce,
            &context(id, created, invitation),
            challenge,
        );
        Ok(Self {
            created,
            invitation,
            nonce,
            ciphertext,
        })
    }

    fn insert(&self, tx: &mut dyn WriteTx, id: &[u8]) -> Result<bool, StoreError> {
        // Count only the small expiry keys. Keep the same bounded limit per
        // provider and callback across all API replicas. Clear expired entries
        // even if no browser ever returned to redeem them.
        let scope = [INDEX, &id[LOGIN.len()..LOGIN.len() + 32]].concat();
        let end = [
            scope.as_slice(),
            &self.created.saturating_add(1).to_be_bytes(),
        ]
        .concat();
        let rows = tx.scan(
            Table::Transient,
            KeyRange::prefix(&scope, &mut Vec::new()),
            MAX_ATTEMPTS,
            Dir::Asc,
        )?;
        let mut active = rows.len();
        for (entry, _) in rows.into_iter().take_while(|(k, _)| *k < end) {
            let hash = entry
                .get(scope.len() + 8..)
                .filter(|v| v.len() == 32)
                .ok_or_else(|| {
                    StoreError::corrupt(Table::Transient, "invalid OIDC expiry index")
                })?;
            ATTEMPTS.delete(tx, &[&id[..id.len() - 32], hash].concat())?;
            tx.delete(Table::Transient, &entry)?;
            active -= 1;
        }
        if active >= MAX_ATTEMPTS || ATTEMPTS.exists(tx, id)? {
            return Ok(false);
        }
        ATTEMPTS.put(tx, id, self)?;
        tx.put(Table::Transient, &index(id, self.created), &[])?;
        Ok(true)
    }
}

struct Resumed {
    created: Ms,
    invitation: Option<[u8; 32]>,
    challenge: Zeroizing<Vec<u8>>,
}

fn take(
    tx: &mut dyn WriteTx,
    id: &[u8],
    secret: &AeadKey,
    now: Ms,
) -> Result<Option<Resumed>, StoreError> {
    let Some(row) = ATTEMPTS.get(tx, id)? else {
        return Ok(None);
    };
    let result = if now >= row.created.saturating_add(FLOW_MS) {
        None
    } else {
        let ad = context(id, row.created, row.invitation);
        let Ok(plain) = aead::open(secret, &row.nonce, &ad, &row.ciphertext) else {
            // A wrong browser proof must not consume the real login.
            return Ok(None);
        };
        Some(Resumed {
            created: row.created,
            invitation: row.invitation,
            challenge: Zeroizing::new(plain),
        })
    };
    ATTEMPTS.delete(tx, id)?;
    tx.delete(Table::Transient, &index(id, row.created))?;
    Ok(result)
}

pub(super) async fn save(
    server: &AppState,
    binding: &[u8; 32],
    state: &str,
    proof: &str,
    attempt: Attempt,
) -> Result<(), Denied> {
    let id = key(binding, state);
    let pending = Pending::new(
        &id,
        attempt.created,
        attempt.invitation,
        proof,
        &attempt.challenge.suspend().map_err(denied)?,
    )?;
    let saved = run_write(server.meta.clone(), move |tx| pending.insert(tx, &id))
        .await
        .map_err(|_| STORAGE)?;
    saved.then_some(()).ok_or(LIMITED)
}

pub(super) async fn consume(
    server: &AppState,
    provider: &Provider,
    state: &str,
    browser: &str,
) -> Result<Attempt, Denied> {
    let id = key(&provider.binding, state);
    let secret = browser_key(browser)?;
    let now = server.now_ms();
    let row = run_write(server.meta.clone(), move |tx| take(tx, &id, &secret, now))
        .await
        .map_err(|_| STORAGE)?
        .ok_or(INVALID)?;
    // No provider I/O during the transaction. At most one callback gets here.
    Ok(Attempt {
        created: row.created,
        invitation: row.invitation,
        proof: blake3::hash(browser.as_bytes()),
        challenge: provider
            .client
            .resume(&row.challenge)
            .await
            .map_err(denied)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use fsync_server::{MetaStore, SqliteStore};
    use tokio::task::JoinSet;

    const NOW: Ms = 1_700_000_000_000;
    const SAMPLE: &[u8] = b"test provider verifier and nonce";

    fn db() -> (tempfile::TempDir, Arc<dyn MetaStore>) {
        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(SqliteStore::open(tmp.path().join("coordination.db")).unwrap());
        (tmp, store)
    }

    #[tokio::test]
    async fn one_callback_wins_and_a_different_browser_or_origin_cannot_spend_it() {
        let (_dir, db) = db();
        let browser = token().unwrap();
        let pending = browser.clone();
        let id = key(&[1; 32], "state");
        let copy = id.clone();
        let row = Pending::new(&id, NOW, Some([24; 32]), &browser, SAMPLE).unwrap();
        run_write::<_, StoreError, _>(db.clone(), move |tx| {
            assert!(row.insert(tx, &copy)?);
            let wire = tx.get(Table::Transient, &copy)?.unwrap();
            for marker in [pending.as_bytes(), SAMPLE] {
                assert!(!wire.windows(marker.len()).any(|v| v == marker));
            }
            assert!(take(tx, &copy, &browser_key(&token().unwrap()).unwrap(), NOW + 1)?.is_none());
            assert!(
                take(
                    tx,
                    &key(&[2; 32], "state"),
                    &browser_key(&pending).unwrap(),
                    NOW + 1
                )?
                .is_none()
            );
            assert!(
                take(
                    tx,
                    &key(&[1; 32], "another"),
                    &browser_key(&pending).unwrap(),
                    NOW + 1
                )?
                .is_none()
            );
            Ok(())
        })
        .await
        .unwrap();

        let mut callbacks = JoinSet::new();
        for _ in 0..8 {
            let db = db.clone();
            let proof = browser_key(&browser).unwrap();
            let id = id.clone();
            callbacks.spawn(async move {
                run_write(db, move |tx| take(tx, &id, &proof, NOW + 2))
                    .await
                    .unwrap()
            });
        }
        let mut count = 0;
        while let Some(result) = callbacks.join_next().await {
            if let Some(data) = result.unwrap() {
                assert_eq!(data.created, NOW);
                assert_eq!(data.invitation, Some([24; 32]));
                assert_eq!(&**data.challenge, SAMPLE);
                count += 1;
            }
        }
        assert_eq!(count, 1);
        fsync_server::run_read::<_, StoreError, _>(db, |tx| {
            assert!(
                tx.scan(Table::Transient, KeyRange::all(), 1, Dir::Asc)?
                    .is_empty()
            );
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn capacity_and_expiry_are_per_callback() {
        let (_dir, db) = db();
        run_write::<_, StoreError, _>(db, move |tx| {
            let proof = token().unwrap();
            let id = key(&[1; 32], "first");
            let row = Pending::new(&id, NOW, None, &proof, SAMPLE).unwrap();
            assert!(row.insert(tx, &id)?);
            assert!(take(tx, &id, &browser_key(&proof).unwrap(), NOW + FLOW_MS)?.is_none());
            // Populate the full index directly. Only the bound and cleanup
            // matter here, not sealing hundreds of identical test payloads.
            for i in 0..MAX_ATTEMPTS {
                let k = key(&[1; 32], &i.to_string());
                ATTEMPTS.put(tx, &k, &row)?;
                tx.put(Table::Transient, &index(&k, NOW), &[])?;
            }
            assert!(!row.insert(tx, &id)?);
            let other = key(&[2; 32], "first");
            assert!(
                Pending::new(&other, NOW, None, &proof, SAMPLE)
                    .unwrap()
                    .insert(tx, &other)?
            );
            let later = Pending::new(&id, NOW + FLOW_MS, None, &proof, SAMPLE).unwrap();
            assert!(later.insert(tx, &id)?);
            assert_eq!(
                tx.scan(Table::Transient, KeyRange::all(), 8, Dir::Asc)?
                    .len(),
                4
            );
            Ok(())
        })
        .await
        .unwrap();
    }
}
