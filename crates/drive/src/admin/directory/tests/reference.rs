//! The original implementation, which collected complete tables. Kept as the
//! specification of every reported value, and as a baseline for benchmarks.
use std::collections::HashMap;

use super::*;

pub type Snapshot = (BTreeMap<Id, User>, BTreeMap<String, Namespace>);

/// Apply a visitor to a bounded page at a time, never collecting raw rows.
fn each(
    tx: &mut dyn ReadTx,
    table: Table,
    mut visit: impl FnMut(&[u8], &[u8]) -> DbResult<()>,
) -> DbResult<()> {
    let mut after = None::<Vec<u8>>;
    let size = if table == Table::Account { 32 } else { 512 };
    loop {
        let rows = tx.scan(
            table,
            after.as_deref().map_or_else(KeyRange::all, KeyRange::after),
            size,
            Dir::Asc,
        )?;
        for (key, value) in &rows {
            visit(key, value)?;
        }
        if rows.len() < size {
            return Ok(());
        }
        after = rows.last().map(|r| r.0.clone());
    }
}

pub fn snapshot(tx: &mut dyn ReadTx, state: &AppState) -> DbResult<Snapshot> {
    let now = state.now_ms();
    let mut users = BTreeMap::new();
    let mut namespaces = BTreeMap::<String, Namespace>::new();
    each(tx, Table::Account, |k, v| {
        let id = t::account::decode_key(k)?.account_id;
        let row: t::AccountRow = t::decode_row(Table::Account, v)?;
        users.insert(id, Reader::new(state, now).user(id, row));
        Ok(())
    })?;
    let owners: std::collections::BTreeSet<_> =
        users.values().filter_map(|r: &User| r.owner).collect();
    for id in owners {
        let held = users
            .get(&id)
            .is_none_or(|u| u.status != AccountStatus::Active);
        if let Some(chain) = state.chains.load(tx, &id)? {
            for (machine, reg) in chain.machines() {
                if let Some(user) = users.get_mut(&machine.0) {
                    user.name.clone_from(&reg.label);
                    user.revoked = reg.revoked_n.is_some();
                    user.owner_suspended = held;
                }
            }
        }
    }
    let mut spaces = HashMap::new();
    each(tx, Table::Space, |key, v| {
        let row: t::SpaceRow = t::decode_row(Table::Space, v)?;
        if row.status == "active" {
            let id = t::space::decode_key(key)?.space_id;
            if let Some(user) = users.get_mut(&row.owner) {
                user.spaces += 1;
                user.namespaces
                    .entry(row.namespace.clone())
                    .or_default()
                    .owned += 1;
            }
            namespaces.entry(row.namespace.clone()).or_default().spaces += 1;
            spaces.insert(id, (row.owner, row.namespace));
        }
        Ok(())
    })?;
    each(tx, Table::Member, |key, v| {
        let member: t::MemberRow = t::decode_row(Table::Member, v)?;
        if member.kind == "link" || member.expiry_ms.is_some_and(|exp| exp <= now) {
            return Ok(());
        }
        let k = t::member::decode_key(key)?;
        if let Some((owner, ns)) = spaces.get(&k.space_id)
            && *owner != k.subject_id
            && let Some(user) = users.get_mut(&k.subject_id)
        {
            user.namespaces.entry(ns.clone()).or_default().shared += 1;
            if user.kind == AccountKind::Machine && !user.revoked {
                user.grants.push(json!({"space":hex::encode(k.space_id),"namespace":ns,"role":member.role,
                    "limit":member.writer_limit,"checkpoint":member.checkpointer,"inherited":member.inherited,"expires":member.expiry_ms}));
            }
        }
        Ok(())
    })?;
    for table in [Table::NsUsed, Table::NsReserved] {
        let mut after = None::<Vec<u8>>;
        loop {
            let rows = tx.scan_counters(
                table,
                after.as_deref().map_or_else(KeyRange::all, KeyRange::after),
                512,
                Dir::Asc,
            )?;
            let more = rows.len() == 512;
            for (key, n) in rows {
                let (id, ns) = if table == Table::NsUsed {
                    let k = t::ns_used::decode_key(&key)?;
                    (k.owner, k.namespace)
                } else {
                    let k = t::ns_reserved::decode_key(&key)?;
                    (k.owner, k.namespace)
                };
                let count = n.max(0) as u64;
                let total = namespaces.entry(ns.clone()).or_default();
                if table == Table::NsUsed {
                    total.used = total.used.saturating_add(count)
                } else {
                    total.reserved = total.reserved.saturating_add(count)
                }
                if let Some(user) = users.get_mut(&id) {
                    let access = user.namespaces.entry(ns).or_default();
                    if table == Table::NsUsed {
                        access.used = count;
                    } else {
                        access.reserved = count;
                    }
                }
                after = Some(key);
            }
            if !more {
                break;
            }
        }
    }
    for (ns, summary) in namespaces.iter_mut() {
        let policy = usage::policy(&state.metering, tx, ns, now)?;
        summary.metered = usage::metered(&policy);
        summary.verified = policy.verified;
        summary.trusted = policy.trusted;
        summary.fetched = policy.fetched_ms;
        summary.cap = policy.manifest_quota;
    }
    for user in users.values_mut() {
        for (ns, access) in &user.namespaces {
            let total = namespaces.entry(ns.clone()).or_default();
            match user.kind {
                AccountKind::Person => total.people += 1,
                AccountKind::Machine => total.services += 1,
            }
            user.stored = user.stored.saturating_add(access.used);
            if total.metered {
                user.used = user.used.saturating_add(access.used);
                user.reserved = user.reserved.saturating_add(access.reserved);
            }
        }
    }
    each(tx, Table::DeviceSignin, |key, v| {
        let signed: t::DeviceSigninRow = t::decode_row(Table::DeviceSignin, v)?;
        if let Some(user) = users.get_mut(&t::device_signin::decode_key(key)?.account_id) {
            user.last_seen = user.last_seen.max(Some(signed.last_id_token_ms));
        }
        Ok(())
    })?;
    each(tx, Table::Session, |_, v| {
        let session: t::SessionRow = t::decode_row(Table::Session, v)?;
        if let Some(user) = users.get_mut(&session.account_id) {
            user.last_seen = user.last_seen.max(Some(session.created_ms));
            if session.expires_ms > now {
                user.sessions += 1;
            }
        }
        Ok(())
    })?;
    Ok((users, namespaces))
}
