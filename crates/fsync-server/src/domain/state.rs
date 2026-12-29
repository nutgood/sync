//! Protocol state the server keeps (server.md S-8): loading verified `AccountState` and
//! `KeyringState` snapshots through caches, the space authorization helper, and the
//! space-deletion marking shared by `DELETE /v1/spaces/{id}` and account resets.
//!
//! Both snapshots are re-read inside each transaction: the snapshot row is the source of
//! truth; the caches are keyed by `(id, length, head hash)` so a stale entry is never used.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use fsync_proto::chain::state::AccountState;
use fsync_proto::codec::Decoder;
use fsync_proto::json::Time;
use fsync_proto::keyring::state::KeyringState;

use crate::auth::Principal;
use crate::clock::Ms;
use crate::error::ApiError;
use crate::store::tables::{self, HeadRow, MemberRow, SpaceRow};
use crate::store::{Dir, KeyRange, ReadTx, StoreError, Table, WriteTx};
use fsync_proto::ErrorCode;

/// Cache capacity (S-8: LRU of 1,024 entries).
pub const CACHE_CAPACITY: usize = 1024;

/// A wire `Time` from milliseconds (truncated toward the past, clamped at 0).
pub fn wire_time(ms: Ms) -> Time {
    Time(u64::try_from(ms.div_euclid(1000)).unwrap_or(0))
}

struct Lru<K, V> {
    map: HashMap<K, (u64, V)>,
    tick: u64,
}

impl<K: std::hash::Hash + Eq + Copy, V: Clone> Lru<K, V> {
    fn new() -> Self {
        Lru {
            map: HashMap::new(),
            tick: 0,
        }
    }

    fn get(&mut self, k: &K) -> Option<V> {
        self.tick += 1;
        let t = self.tick;
        self.map.get_mut(k).map(|(used, v)| {
            *used = t;
            v.clone()
        })
    }

    fn put(&mut self, k: K, v: V) {
        self.tick += 1;
        if self.map.len() >= CACHE_CAPACITY
            && !self.map.contains_key(&k)
            && let Some(oldest) = self
                .map
                .iter()
                .min_by_key(|(_, (u, _))| *u)
                .map(|(k, _)| *k)
        {
            self.map.remove(&oldest);
        }
        self.map.insert(k, (self.tick, v));
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    match m.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    }
}

/// `(account, len, head) → AccountState` (S-8).
type ChainKey = ([u8; 32], u32, [u8; 32]);

pub struct ChainCache(Mutex<Lru<ChainKey, Arc<AccountState>>>);

impl Default for ChainCache {
    fn default() -> Self {
        ChainCache(Mutex::new(Lru::new()))
    }
}

impl ChainCache {
    /// The verified chain state of `account` as stored in `tx`; `None` if the account has
    /// no chain.
    pub fn load(
        &self,
        tx: &mut (impl ReadTx + ?Sized),
        account: &[u8; 32],
    ) -> Result<Option<Arc<AccountState>>, StoreError> {
        let Some(row) = tables::chain_state::T.get(tx, &tables::chain_state::key(account))? else {
            return Ok(None);
        };
        let key = (*account, row.len, row.head);
        if let Some(s) = lock(&self.0).get(&key) {
            return Ok(Some(s));
        }
        let st = AccountState::from_snapshot(&row.state)
            .map_err(|e| StoreError::corrupt(Table::ChainState, e.to_string()))?;
        if st.len() != row.len || st.head_hash().0 != row.head || st.account_id().0 != *account {
            return Err(StoreError::corrupt(
                Table::ChainState,
                "snapshot does not match its row",
            ));
        }
        let st = Arc::new(st);
        lock(&self.0).put(key, st.clone());
        Ok(Some(st))
    }

    /// Writes `chain_state` for `st` and primes the cache.
    pub fn store(
        &self,
        tx: &mut (impl WriteTx + ?Sized),
        st: &AccountState,
    ) -> Result<(), StoreError> {
        let account = st.account_id().0;
        let row = tables::ChainStateRow {
            len: st.len(),
            head: st.head_hash().0,
            state: st.to_snapshot(),
        };
        tables::chain_state::T.put(tx, &tables::chain_state::key(&account), &row)?;
        lock(&self.0).put((account, row.len, row.head), Arc::new(st.clone()));
        Ok(())
    }
}

/// A service account as recorded in its owner's signed chain.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MachineRegistration {
    pub account: [u8; 32],
    pub label: String,
    pub revoked: bool,
}

/// The registrations in a raw `chain_state` value. Reports cover far more
/// accounts than the cache holds, so skip its entries and do not parse public
/// keys (a P-384 decompression each). Never use this to authorize a request.
pub fn machine_registrations(
    account: &[u8; 32],
    value: &[u8],
) -> Result<Vec<MachineRegistration>, StoreError> {
    let row: tables::ChainStateRow = tables::decode_row(Table::ChainState, value)?;
    let parse = || -> fsync_proto::codec::Result<_> {
        // The layout of AccountState::to_snapshot, with machines at the end.
        let mut d = Decoder::new(&row.state);
        d.array_of(10)?;
        let header = (d.u64()?, d.u32()?, d.fixed()?, d.fixed()?);
        // Primary, machine owner, master, entries, devices and keys.
        for _ in 0..6 {
            d.skip()?;
        }
        let mut out = Vec::new();
        for _ in 0..d.array()? {
            d.array_of(4)?;
            let account = d.fixed()?;
            let label = d.text()?.to_owned();
            d.skip()?;
            let revoked = !d.peek_null()?;
            d.skip()?;
            out.push(MachineRegistration {
                account,
                label,
                revoked,
            });
        }
        d.finish()?;
        Ok((header, out))
    };
    let (header, machines) =
        parse().map_err(|e| StoreError::corrupt(Table::ChainState, e.to_string()))?;
    if header != (1, row.len, row.head, *account) {
        return Err(StoreError::corrupt(
            Table::ChainState,
            "snapshot does not match its row",
        ));
    }
    Ok(machines)
}

/// `(space, len, hash) → KeyringState` (S-8).
type KeyringKey = ([u8; 16], u32, [u8; 32]);

pub struct KeyringCache(Mutex<Lru<KeyringKey, Arc<KeyringState>>>);

impl Default for KeyringCache {
    fn default() -> Self {
        KeyringCache(Mutex::new(Lru::new()))
    }
}

impl KeyringCache {
    /// The verified keyring state of `space` as stored in `tx` (`space_head` gives the
    /// length and newest hash); `None` if the space has none.
    pub fn load(
        &self,
        tx: &mut (impl ReadTx + ?Sized),
        space: &[u8; 16],
    ) -> Result<Option<Arc<KeyringState>>, StoreError> {
        let Some(head) = tables::space_head::T.get(tx, &tables::space_head::key(space))? else {
            return Ok(None);
        };
        let key = (*space, head.keyring_len, head.keyring_hash);
        if let Some(s) = lock(&self.0).get(&key) {
            return Ok(Some(s));
        }
        let Some(raw) = tables::keyring_state::T.get(tx, &tables::keyring_state::key(space))?
        else {
            return Ok(None);
        };
        let st = KeyringState::from_snapshot(&raw)
            .map_err(|e| StoreError::corrupt(Table::KeyringState, e.to_string()))?;
        if st.len() != head.keyring_len || st.head_hash().0 != head.keyring_hash {
            return Err(StoreError::corrupt(
                Table::KeyringState,
                "snapshot does not match space_head",
            ));
        }
        let st = Arc::new(st);
        lock(&self.0).put(key, st.clone());
        Ok(Some(st))
    }

    /// Writes `keyring_state` for `st` (the caller updates `space_head`) and primes the
    /// cache.
    pub fn store(
        &self,
        tx: &mut (impl WriteTx + ?Sized),
        space: &[u8; 16],
        st: &KeyringState,
    ) -> Result<(), StoreError> {
        tables::keyring_state::T.put(tx, &tables::keyring_state::key(space), &st.to_snapshot())?;
        lock(&self.0).put((*space, st.len(), st.head_hash().0), Arc::new(st.clone()));
        Ok(())
    }
}

/// What a space call needs (S-8 `authorize_space`).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Need {
    Read,
    /// Includes read-only members, but requires an actual holder grant.
    Member,
    Write,
    Admin,
    Owner,
}

/// The result of [`authorize_space`].
#[derive(Clone, Debug)]
pub struct SpaceAuth {
    /// Read access via a recoverable app key on a primary holder.
    pub via_primary: bool,
    pub space_id: [u8; 16],
    pub space: SpaceRow,
    pub head: Option<HeadRow>,
    /// `reader | writer | admin | owner` (a link reads as `reader`).
    pub role: String,
    /// Role admin/owner or the member's checkpointer flag (spec 7.2); false for links.
    pub checkpointer: bool,
    /// The caller's member row (`None` for links).
    pub member: Option<MemberRow>,
}

/// Role rank for comparisons.
pub fn role_rank(role: &str) -> u8 {
    match role {
        "reader" => 1,
        "writer" => 2,
        "admin" => 3,
        "owner" => 4,
        _ => 0,
    }
}

/// The small rows needed by each space check. Authorize after fetching,
/// in the same transaction. A missing row has the usual access semantics.
pub(crate) fn space_keys(space: &[u8; 16], member: &[u8; 32]) -> [(Table, Vec<u8>); 3] {
    [
        (Table::Space, tables::space::key(space)),
        (Table::SpaceHead, tables::space_head::key(space)),
        (Table::Member, tables::member::key(space, member)),
    ]
}

/// No fallback for a person with an explicit grant, even if their current
/// device lacks its key. Machines and unapproved devices cannot use the
/// audience. Keep space discovery and authorization on the same predicate.
fn membership(
    chain: &AccountState,
    tx: &mut (impl ReadTx + ?Sized),
    row: &SpaceRow,
    account: &[u8; 32],
    device: &[u8; 16],
    space: &[u8; 16],
    now: Ms,
) -> Result<Option<MemberRow>, StoreError> {
    if let Some(m) = tables::member::T.get(tx, &tables::member::key(space, account))? {
        return Ok(match m.kind.as_str() {
            "person" => Some(m),
            "machine" if m.expiry_ms.is_none_or(|e| e > now) => Some(m),
            _ => None,
        });
    }
    #[cfg(not(target_arch = "wasm32"))]
    if chain.account_id().0 == *account {
        return crate::pools::native::sharing::member(
            tx,
            space,
            row,
            chain,
            &fsync_proto::ids::DeviceId(*device),
        );
    }
    #[cfg(target_arch = "wasm32")]
    let _ = (chain, device, row);
    Ok(None)
}

fn reads_via_primary(chain: &AccountState, device: &[u8; 16], member: &MemberRow) -> bool {
    member.kind == "person"
        && member.key_id.is_some_and(|key| {
            chain.reads_via_primary(
                &fsync_proto::ids::DeviceId(*device),
                &fsync_proto::ids::KeyId(key),
            )
        })
}

fn holds_membership(chain: &AccountState, device: &[u8; 16], member: &MemberRow) -> bool {
    let device = fsync_proto::ids::DeviceId(*device);
    if member.kind == "server" {
        return chain.server_share_holder(&device);
    }
    member
        .key_id
        .is_some_and(|k| chain.holds_key(&device, &fsync_proto::ids::KeyId(k)))
}

/// The authorization helper used by every space-scoped call (server.md S-8):
/// 1. space missing or deleted → `not_found`;
/// 2. link: must be this space's link member, `Need::Read` only (else `not_found`);
/// 3. session: member row missing → `not_member`; machine member expired → `not_member`;
/// 4. for reads only, a primary holder may read recoverable app spaces.
///    Otherwise the device must hold the membership key at its current generation
///    → else `key_not_held`;
/// 5. `Write`: writer/admin/owner else `not_writer`; `Admin`: admin/owner else
///    `not_admin`; `Owner`: the genesis owner else `not_admin`.
pub fn authorize_space(
    chains: &ChainCache,
    tx: &mut (impl ReadTx + ?Sized),
    p: &Principal,
    space_id: [u8; 16],
    need: Need,
    now: Ms,
) -> Result<SpaceAuth, ApiError> {
    match p {
        Principal::Session { session, .. } => {
            let account = &session.account_id;
            let chain = (Table::ChainState, tables::chain_state::key(account));
            tx.prefetch(&mut space_keys(&space_id, account).into_iter().chain([chain]))?;
        }
        Principal::Link { link_id, .. } => {
            tx.prefetch(&mut space_keys(&space_id, link_id).into_iter())?;
        }
        _ => {}
    }
    let space = tables::space::T
        .get(tx, &tables::space::key(&space_id))?
        .filter(|s| s.status == "active")
        .ok_or_else(ApiError::not_found)?;
    let head = tables::space_head::T.get(tx, &tables::space_head::key(&space_id))?;
    match p {
        Principal::Link {
            space_id: ls,
            link_id,
            ..
        } => {
            if *ls != space_id || need != Need::Read {
                return Err(ApiError::not_found());
            }
            let m = tables::member::T.get(tx, &tables::member::key(&space_id, link_id))?;
            if !m.is_some_and(|m| m.kind == "link") {
                return Err(ApiError::not_found());
            }
            Ok(SpaceAuth {
                via_primary: false,
                space_id,
                space,
                head,
                role: "reader".into(),
                checkpointer: false,
                member: None,
            })
        }
        Principal::Session { session, .. } => {
            let chain = chains
                .load(tx, &session.account_id)?
                .ok_or_else(ApiError::unauthorized)?;
            let member = membership(
                &chain,
                tx,
                &space,
                &session.account_id,
                &session.device_id,
                &space_id,
                now,
            )?
            .filter(|m| m.kind != "server" || session.kind == tables::AccountKind::Person)
            .ok_or_else(|| ApiError::new(ErrorCode::NotMember))?;
            if !holds_membership(&chain, &session.device_id, &member) {
                if need != Need::Read || !reads_via_primary(&chain, &session.device_id, &member) {
                    return Err(ApiError::new(ErrorCode::KeyNotHeld));
                }
                // The account may own the space, but this device can only
                // read it through its primary key. Never grant owner rights.
                return Ok(SpaceAuth {
                    via_primary: true,
                    space_id,
                    space,
                    head,
                    role: "reader".into(),
                    checkpointer: false,
                    member: Some(MemberRow {
                        role: "reader".into(),
                        checkpointer: false,
                        ..member
                    }),
                });
            }
            let role = if space.owner == session.account_id {
                "owner".to_string()
            } else {
                member.role.clone()
            };
            let rank = role_rank(&role);
            match need {
                Need::Read | Need::Member => {}
                Need::Write if rank < 2 => return Err(ApiError::new(ErrorCode::NotWriter)),
                Need::Admin if rank < 3 => return Err(ApiError::new(ErrorCode::NotAdmin)),
                Need::Owner if space.owner != session.account_id => {
                    return Err(ApiError::new(ErrorCode::NotAdmin));
                }
                _ => {}
            }
            let checkpointer = rank >= 3 || member.checkpointer;
            Ok(SpaceAuth {
                via_primary: false,
                space_id,
                space,
                head,
                role,
                checkpointer,
                member: Some(member),
            })
        }
        _ => Err(ApiError::unauthorized()),
    }
}

/// Whether `space` is listed for this device (S-10.5.2): active, the account is a
/// person/machine member, the device holds the membership key, and (machine) not
/// expired.
pub fn space_visible_to_device(
    chain: &AccountState,
    tx: &mut (impl ReadTx + ?Sized),
    account: &[u8; 32],
    device: &[u8; 16],
    space_id: &[u8; 16],
    now: Ms,
) -> Result<Option<SpaceRow>, StoreError> {
    let Some(space) = tables::space::T
        .get(tx, &tables::space::key(space_id))?
        .filter(|s| s.status == "active")
    else {
        return Ok(None);
    };
    let member = membership(chain, tx, &space, account, device, space_id, now)?;
    Ok(member
        .filter(|m| holds_membership(chain, device, m) || reads_via_primary(chain, device, m))
        .map(|_| space))
}

/// Every space id in the mount tree rooted at `root` (root first, breadth-first).
pub fn space_tree(
    tx: &mut (impl ReadTx + ?Sized),
    root: [u8; 16],
) -> Result<Vec<[u8; 16]>, StoreError> {
    // A broad level typically consists of many leaves. Resolve their
    // first pages together, retaining parent order and bounding the
    // number of keys in flight. Each full page resumes independently.
    const PARENTS: usize = 256;
    const FIRST: usize = 32;
    const NEXT: usize = 1000;
    let mut out = vec![root];
    let mut seen = std::collections::HashSet::from([root]);
    let mut i = 0;
    while i < out.len() {
        let end = (i + PARENTS).min(out.len());
        let prefixes: Vec<_> = out[i..end]
            .iter()
            .map(tables::space_child::prefix1)
            .collect();
        let pages = tx.prefix_keys(tables::space_child::TABLE, &prefixes, FIRST)?;
        for (prefix, mut keys) in prefixes.into_iter().zip(pages) {
            let mut limit = FIRST;
            loop {
                for key in &keys {
                    let child = tables::space_child::decode_key(key)?.child_id;
                    if seen.insert(child) {
                        out.push(child);
                    }
                }
                if keys.len() < limit {
                    break;
                }
                let mut upper = Vec::new();
                let range = KeyRange::prefix(&prefix, &mut upper)
                    .with_start(std::ops::Bound::Excluded(keys.last().unwrap().as_slice()));
                limit = NEXT;
                keys = tables::space_child::T.scan_keys(tx, range, limit, Dir::Asc)?;
            }
        }
        i = end;
    }
    Ok(out)
}

/// Marks `root` and every descendant deleted (S-9.13): `status = deleted`,
/// `deleted_ms = now`, `ns_spaces -= 1` for each space that was active. Returns the spaces
/// that changed (publish `SpaceEvent::Deleted` for each after commit).
pub fn mark_space_tree_deleted(
    tx: &mut (impl WriteTx + ?Sized),
    root: [u8; 16],
    now: Ms,
) -> Result<Vec<[u8; 16]>, StoreError> {
    let mut changed = Vec::new();
    for s in space_tree(tx, root)? {
        let k = tables::space::key(&s);
        let Some(mut row) = tables::space::T.get(tx, &k)? else {
            continue;
        };
        if row.status != "active" {
            continue;
        }
        #[cfg(not(target_arch = "wasm32"))]
        if row.parent.is_none() && row.confidentiality == fsync_proto::Confidentiality::Plaintext {
            crate::pools::native::deleted(tx, &s)?;
        }
        super::home::release(tx, &row, &s)?;
        super::references::keyring_changed(tx, s, None)?;
        row.status = "deleted".into();
        row.deleted_ms = Some(now);
        tables::space::T.put(tx, &k, &row)?;
        tables::ns_spaces::T.add(tx, &tables::ns_spaces::key(&row.namespace), -1)?;
        changed.push(s);
    }
    Ok(changed)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_time_truncates() {
        assert_eq!(wire_time(1_999).0, 1);
        assert_eq!(wire_time(-5).0, 0);
    }

    #[test]
    fn lru_evicts_oldest() {
        let mut l: Lru<u32, u32> = Lru::new();
        for i in 0..CACHE_CAPACITY as u32 {
            l.put(i, i);
        }
        assert_eq!(l.get(&0), Some(0)); // touch 0
        l.put(9999, 1);
        assert_eq!(l.map.len(), CACHE_CAPACITY);
        assert!(l.get(&0).is_some());
        assert!(l.get(&1).is_none(), "least recently used evicted");
    }
}
