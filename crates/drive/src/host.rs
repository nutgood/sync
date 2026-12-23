//! Private Drive records in the same transaction store as Sync. Keys in the
//! host extension have a fixed prefix. Only digests of login and invite
//! secrets are stored. Expiry keys make reclamation independent of user count.
use std::{path::Path, sync::Arc};

use fsync_server::{
    Ms,
    auth::session,
    store::{
        Dir, KeyRange, MetaStore, StoreError, Table, WriteTx, run_read, run_write, tables::MapTable,
    },
};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::{Failure, identity::token};

pub type Db = Arc<dyn MetaStore>;
pub const TEXT: MapTable<String> = MapTable::new(Table::Host);
pub const INVITES: MapTable<Registration> = MapTable::new(Table::Host);
pub const TOKENS: MapTable<LoginToken> = MapTable::new(Table::Host);
pub const USERS: &[u8] = b"user/";
pub const REGISTRATION: &[u8] = b"invite/";
const SALT: &[u8] = b"instance";
const FIRST: &[u8] = b"bootstrap";
const LOGIN: &[u8] = b"login/";
const EXPIRY: &[u8] = b"expire/";

#[derive(Serialize, Deserialize)]
pub struct Registration {
    pub issued: Ms,
    pub expires: Ms,
    pub bootstrap: bool,
    #[serde(default)]
    pub label: String,
}

#[derive(Serialize, Deserialize)]
pub struct LoginToken {
    /// Absent on login grants created before additional browser clients.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub client_id: Option<String>,
    pub issuer: String,
    pub subject: String,
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unverified_email: Option<String>,
    pub expires: Ms,
    pub issued: Ms,
}

pub fn allowed(
    tx: &mut (impl fsync_server::ReadTx + ?Sized),
    login: &LoginToken,
) -> Result<bool, StoreError> {
    use fsync_server::store::tables::{self, AccountStatus};
    let key = tables::identity::key(&login.issuer, &login.subject);
    let Some(binding) = tables::identity::T.get(tx, &key)? else {
        return Ok(true);
    };
    let id = binding.account_id;
    Ok(tables::account::T
        .get(tx, &tables::account::key(&id))?
        .is_some_and(|a| a.status == AccountStatus::Active)
        && !session::invalidated(tx, &id, None, login.issued)?)
}

pub fn login_key(hash: &[u8]) -> Vec<u8> {
    [LOGIN, hash].concat()
}
pub fn invite_key(hash: &[u8]) -> Vec<u8> {
    [REGISTRATION, hash].concat()
}
pub fn user_key(name: &str) -> Vec<u8> {
    [USERS, name.as_bytes()].concat()
}

fn expiry_key(key: &[u8], expires: Ms) -> Vec<u8> {
    [EXPIRY, &expires.to_be_bytes(), key].concat()
}

pub fn expire(tx: &mut dyn WriteTx, now: Ms) -> Result<(), StoreError> {
    let end = expiry_key(&[], now.saturating_add(1));
    for (index, _) in tx.scan(Table::Host, KeyRange::between(EXPIRY, &end), 128, Dir::Asc)? {
        let key = index
            .get(EXPIRY.len() + 8..)
            .filter(|k| k.starts_with(LOGIN) || k.starts_with(REGISTRATION))
            .ok_or_else(|| StoreError::corrupt(Table::Host, "invalid expiry key"))?;
        tx.delete(Table::Host, key)?;
        tx.delete(Table::Host, &index)?;
    }
    Ok(())
}

pub fn save_token(tx: &mut dyn WriteTx, hash: &[u8], row: &LoginToken) -> Result<(), StoreError> {
    let key = login_key(hash);
    TOKENS.put(tx, &key, row)?;
    tx.put(Table::Host, &expiry_key(&key, row.expires), &[])
}

pub fn forget_token(tx: &mut dyn WriteTx, hash: &[u8]) -> Result<(), StoreError> {
    let key = login_key(hash);
    if let Some(row) = TOKENS.get(tx, &key)? {
        TOKENS.delete(tx, &key)?;
        tx.delete(Table::Host, &expiry_key(&key, row.expires))?;
    }
    Ok(())
}

pub fn clear_bootstrap(tx: &mut dyn WriteTx) -> Result<(), StoreError> {
    if let Some(hash) = tx.get(Table::Host, FIRST)? {
        remove_invite(tx, &hash)?;
        tx.delete(Table::Host, FIRST)?;
    }
    Ok(())
}

pub fn save_invite(
    tx: &mut dyn WriteTx,
    hash: &[u8],
    row: &Registration,
) -> Result<(), StoreError> {
    if row.bootstrap {
        clear_bootstrap(tx)?;
        tx.put(Table::Host, FIRST, hash)?;
    }
    let key = invite_key(hash);
    INVITES.put(tx, &key, row)?;
    tx.put(Table::Host, &expiry_key(&key, row.expires), &[])
}

pub fn remove_invite(tx: &mut dyn WriteTx, hash: &[u8]) -> Result<bool, StoreError> {
    let key = invite_key(hash);
    let Some(row) = INVITES.get(tx, &key)? else {
        return Ok(false);
    };
    INVITES.delete(tx, &key)?;
    tx.delete(Table::Host, &expiry_key(&key, row.expires))?;
    if row.bootstrap {
        tx.delete(Table::Host, FIRST)?;
    }
    Ok(true)
}

pub async fn initialize(db: Db, dir: &Path) -> Result<String, Failure> {
    if let Some(salt) = run_read(db.clone(), |tx| TEXT.get(tx, SALT)).await? {
        return Ok(salt);
    }
    let fresh = token()?;
    let path = dir.join("drive.sqlite3");
    Ok(run_write::<_, StoreError, _>(db, move |tx| {
        if let Some(salt) = TEXT.get(tx, SALT)? {
            return Ok(salt);
        }
        let salt = if path
            .try_exists()
            .map_err(|e| StoreError::Backend(e.to_string()))?
        {
            import_local(tx, &path)
                .map_err(|e| StoreError::Backend(format!("cannot import local accounts: {e}")))?
        } else {
            fresh.clone()
        };
        TEXT.put(tx, SALT, &salt)?;
        Ok(salt)
    })
    .await?)
}

/// Upgrade a pre-integration SQLite directory. Leave the old file unmodified
/// for backup. The instance salt is the commit marker for the entire import.
fn import_local(tx: &mut dyn WriteTx, path: &Path) -> Result<String, Failure> {
    let mut db = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    let old = db.transaction()?;
    let salt: String = old.query_row("SELECT salt FROM instance WHERE id = 1", [], |r| r.get(0))?;
    if let Some(origin) = old
        .query_row("SELECT origin FROM public_origin WHERE id = 1", [], |r| {
            r.get::<_, String>(0)
        })
        .optional()?
    {
        TEXT.put(tx, b"origin", &origin)?;
    }
    for row in old
        .prepare("SELECT name, phc FROM users")?
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
    {
        let (name, phc) = row?;
        TEXT.put(tx, &user_key(&name), &phc)?;
    }
    for row in old
        .prepare("SELECT hash, expires, bootstrap FROM invites")?
        .query_map([], |r| Ok((r.get::<_, [u8; 32]>(0)?, r.get(1)?, r.get(2)?)))?
    {
        let (hash, expires, bootstrap) = row?;
        save_invite(
            tx,
            &hash,
            &Registration {
                label: String::new(),
                issued: 0,
                expires,
                bootstrap,
            },
        )?;
    }
    for row in old
        .prepare("SELECT hash, name, expires FROM tokens")?
        .query_map([], |r| {
            Ok((r.get::<_, [u8; 32]>(0)?, r.get::<_, String>(1)?, r.get(2)?))
        })?
    {
        let (hash, subject, expires) = row?;
        save_token(
            tx,
            &hash,
            &LoginToken {
                client_id: None,
                issuer: format!("urn:drive:{salt}"),
                email: Some(format!("{subject}@drive.invalid")),
                unverified_email: None,
                subject,
                expires,
                issued: 0,
            },
        )?;
    }
    old.commit()?;
    Ok(salt)
}
