//! Expiry and opt-in namespace-wide grants, spec 7.9. Policies are local to
//! the granting replica. The signed keyring remains the source of truth.
use std::rc::Rc;

use fsync_proto::codec::{Encode, from_slice};
use fsync_proto::keyring::{KeyringBody, MemberBody, MemberKind};

use super::grants::{now_s, record};
use super::{MachineGrant, Machines, invalid};
use crate::account::chain::{fetch_chain, load_chain};
use crate::api::Auth;
use crate::inner::{Inner, KeyringView, SpaceCell};
use crate::store::{SecretRecord, put_secret, table};
use crate::{AccountId, Error, MemberId, SpaceId, StoreError, WriteBatch};

/// Effects of a completed maintenance pass. An interrupted pass can be resumed
/// from the verified chain, keyrings and local namespace policy.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Maintenance {
    /// New direct grants, by space ID and machine account ID.
    pub granted: Vec<(SpaceId, AccountId)>,
    /// Removed direct grants, by space ID and machine account ID. Removes rotate
    /// the epoch in that space and its mounted descendants.
    pub removed: Vec<(SpaceId, AccountId)>,
}

fn prefix(inner: &Inner, owner: AccountId) -> Vec<u8> {
    [
        b"machine-policy-v1\0".as_slice(),
        &owner.0,
        inner.config.namespace.as_bytes(),
        b"\0",
    ]
    .concat()
}

fn key(inner: &Inner, owner: AccountId, machine: AccountId) -> Vec<u8> {
    let mut key = prefix(inner, owner);
    key.extend(machine.0);
    key
}

struct Policy {
    grant: MachineGrant,
    since: u64,
}
crate::store::cbor_record!(Policy {
    grant: "grant",
    since: "since"
});

fn expiry_key(owner: AccountId, machine: AccountId, space: SpaceId) -> Vec<u8> {
    [
        b"machine-expiry-v1\0".as_slice(),
        &owner.0,
        &machine.0,
        &space.0,
    ]
    .concat()
}

async fn policies(inner: &Inner, owner: AccountId) -> Result<Vec<(AccountId, Policy)>, Error> {
    let p = prefix(inner, owner);
    let mut out = Vec::new();
    for (k, raw) in inner.db.scan_prefix(table::SECRETS, &p).await? {
        let corrupt = || StoreError::Corrupt("machine namespace policy".into());
        let account = k
            .get(p.len()..)
            .and_then(AccountId::from_bytes)
            .ok_or_else(corrupt)?;
        let secret: SecretRecord = from_slice(&raw).map_err(|_| corrupt())?;
        let policy = match secret.kind.as_str() {
            "machine-policy" => Policy {
                grant: from_slice(&secret.data).map_err(|_| corrupt())?,
                since: 0,
            },
            "machine-policy-v2" => from_slice(&secret.data).map_err(|_| corrupt())?,
            _ => return Err(corrupt().into()),
        };
        out.push((account, policy));
    }
    Ok(out)
}

impl Machines {
    /// Delegate the configured namespace from this device. This
    /// includes every verified root owned by this account, including future
    /// roots discovered during sync. Existing grants retain their scope and
    /// rights. An explicitly removed grant is never silently re-created.
    ///
    /// The policy is stored first, then applied. If interrupted, call [`Self::maintain`]
    /// or run normal sync. [`Self::stop_namespace`] cancels future grants.
    pub async fn delegate_namespace(
        &self,
        machine: AccountId,
        grant: MachineGrant,
    ) -> Result<Maintenance, Error> {
        let inner = &self.inner;
        {
            let _lock = inner.account_lock.lock().await;
            let owner = inner.ready_identity()?.account_id();
            let chain = fetch_chain(inner, &owner, Auth::Session).await?;
            // Verify eligibility and expiry before recording a standing permission.
            record(inner, &chain, machine, grant).await?;
            let mut batch = WriteBatch::default();
            put_secret(
                &mut batch,
                &key(inner, owner, machine),
                "machine-policy-v2",
                Policy {
                    grant,
                    since: now_s(inner).await?,
                }
                .to_cbor(),
            );
            inner.db.commit(batch).await?;
        }
        self.maintain().await
    }

    /// Local standing permissions for the configured namespace. Each is
    /// effective only while the registration and expiry still permit it.
    pub async fn namespace_grants(&self) -> Result<Vec<(AccountId, MachineGrant)>, Error> {
        let owner = self.inner.ready_identity()?.account_id();
        Ok(policies(&self.inner, owner)
            .await?
            .into_iter()
            .map(|(id, p)| (id, p.grant))
            .collect())
    }

    /// Stop granting future roots from this replica. Existing grants remain
    /// until removed, expired or revoked via [`Self::revoke`].
    pub async fn stop_namespace(&self, machine: AccountId) -> Result<(), Error> {
        let inner = &self.inner;
        let _lock = inner.account_lock.lock().await;
        let owner = inner.ready_identity()?.account_id();
        let mut batch = WriteBatch::default();
        batch.delete(table::SECRETS, key(inner, owner, machine));
        inner.db.commit(batch).await?;
        Ok(())
    }

    /// Discover and verify followed spaces before reconciling standing grants
    /// and rotating expired or revoked direct memberships. The background loop
    /// also runs this work on its periodic tick.
    pub async fn maintain(&self) -> Result<Maintenance, Error> {
        let inner = &self.inner;
        inner.ready_identity()?;
        crate::sync_loop::refresh_spaces(inner).await?;
        let cells = followed(inner);
        let mut interrupted = None;
        for cell in cells {
            match crate::sync_loop::catch_up(inner, &cell).await {
                Ok(()) => {}
                Err(e @ Error::Store(_)) => return Err(e),
                Err(e) => {
                    interrupted.get_or_insert(e);
                }
            }
        }
        let result = maintain(inner).await?;
        interrupted.map_or(Ok(result), Err)
    }
}

fn followed(inner: &Inner) -> Vec<Rc<SpaceCell>> {
    inner
        .spaces
        .borrow()
        .values()
        .filter(|c| c.rec.borrow().followed && !c.is_faulted())
        .cloned()
        .collect()
}

/// Use the verified addition's index to distinguish expiration from an
/// intentional removal. An old receipt never authorizes a later grant.
fn last_add(view: &KeyringView, member: MemberId) -> Option<(u32, u64)> {
    view.entries.iter().rev().find_map(|e| match &e.body {
        KeyringBody::Member(MemberBody::Add(a)) if a.record.member == member => {
            Some((e.n, a.record.expires.unwrap_or(u64::MAX)))
        }
        _ => None,
    })
}

/// Reconcile verified spaces only. Never grant based on a server-supplied
/// space summary, which has no signature. Holding the same lock as revoke and
/// stop_namespace makes either one a barrier against a concurrent auto-grant.
pub(crate) async fn maintain(inner: &Inner) -> Result<Maintenance, Error> {
    let mut result = Maintenance::default();
    let _lock = inner.account_lock.lock().await;
    let owner = inner.ready_identity()?.account_id();
    let me = MemberId::from(owner);
    let mut direct = Vec::new();
    let mut roots = Vec::new();
    for c in followed(inner) {
        let Some(view) = c.view() else { continue };
        let signed = &view.state;
        if c.is_faulted()
            || !signed
                .role_at(signed.len(), &me)
                .is_some_and(crate::Role::is_admin)
        {
            continue;
        }
        for m in signed.members_at(signed.len()) {
            if m.kind == MemberKind::Machine && !m.inherited {
                direct.push((c.id, AccountId::from(m.member), m.expires));
            }
        }
        if signed.owner() == owner
            && signed.parent().is_none()
            && signed.namespace() == inner.config.namespace
        {
            roots.push(c);
        }
    }
    let registered_here = load_chain(inner, &owner)
        .await?
        .is_some_and(|c| c.machines().next().is_some());
    if !registered_here && direct.is_empty() {
        return Ok(result);
    }
    let grants = policies(inner, owner).await?;
    if grants.is_empty() && direct.is_empty() {
        return Ok(result);
    }
    let chain = fetch_chain(inner, &owner, Auth::Session).await?;
    let now = now_s(inner).await?;
    let mut interrupted = None;
    for (s, account, expires) in direct {
        // Another admin may own the registration. Only remove it before expiry
        // if our own signed chain actually records a revocation.
        let revoked = chain
            .machines()
            .any(|(id, m)| *id == account && m.revoked_n.is_some());
        if revoked || expires.is_some_and(|t| t <= now) {
            let addition = inner
                .space_cell(&s)
                .and_then(|cell| cell.view())
                .and_then(|view| last_add(&view, MemberId::from(account)));
            let removed =
                crate::membership::remove_member_checked(inner, s, MemberId::from(account), |m| {
                    if m.kind == MemberKind::Machine
                        && !m.inherited
                        && (revoked || m.expires.is_some_and(|t| t <= now))
                    {
                        Ok(())
                    } else {
                        Err(Error::NotFound)
                    }
                })
                .await;
            match removed {
                Ok(()) => {
                    // Only this replica's confirmed expiration cleanup is
                    // eligible for renewal. Another admin might have removed
                    // it deliberately while this device was disconnected.
                    if !revoked
                        && chain.machine_registered(&account)
                        && let Some((n, expired)) = addition
                        && expired <= now
                    {
                        let mut batch = WriteBatch::default();
                        put_secret(
                            &mut batch,
                            &expiry_key(owner, account, s),
                            "machine-expiry",
                            n.to_cbor(),
                        );
                        inner.db.commit(batch).await?;
                    }
                    result.removed.push((s, account));
                }
                Err(Error::NotFound) => {}
                Err(e @ Error::Store(_)) => return Err(e),
                Err(e) => {
                    // A failed rotation must not indefinitely block unrelated
                    // spaces. Surface it after all other removals have run.
                    interrupted.get_or_insert(e);
                }
            }
        }
    }
    for (account, Policy { grant, since }) in grants {
        if grant.expires_at_ms / 1000 <= now || !chain.machine_registered(&account) {
            let mut batch = WriteBatch::default();
            batch.delete(table::SECRETS, key(inner, owner, account));
            inner.db.commit(batch).await?;
            continue;
        }
        if grant.expires_at_ms / 1000 <= now.saturating_add(1) {
            continue;
        }
        let member = MemberId::from(account);
        for cell in &roots {
            let Some(view) = cell.view() else { continue };
            if view.state.member_at(view.state.len(), &member).is_some() {
                continue;
            }
            let previous = last_add(&view, member);
            if let Some((n, expires)) = previous {
                // Renew only under an explicit policy created after expiry.
                // If the old removal was not observed here as an expiry,
                // the owner can still grant that root individually.
                if expires > since
                    || inner
                        .db
                        .secret(&expiry_key(owner, account, cell.id))
                        .await?
                        .is_none_or(|s| s.data.0 != n.to_cbor())
                {
                    continue;
                }
            }
            let r = match record(inner, &chain, account, grant).await {
                Ok(record) => record,
                Err(e @ Error::Store(_)) => return Err(e),
                Err(e) => {
                    interrupted.get_or_insert(e);
                    break;
                }
            };
            let check = |c: &SpaceCell| {
                let v = c.view().ok_or(Error::KeyUnavailable)?;
                if last_add(&v, member) != previous {
                    return Err(invalid("this machine already had a grant"));
                }
                Ok(())
            };
            match crate::membership::add_member_checked(
                inner,
                cell.id,
                r,
                grant.with_history,
                None,
                check,
            )
            .await
            {
                Err(Error::InvalidArgument(_))
                    if cell
                        .view()
                        .is_some_and(|v| last_add(&v, member) != previous) =>
                {
                    continue;
                }
                Ok(()) => result.granted.push((cell.id, account)),
                Err(e @ Error::Store(_)) => return Err(e),
                Err(e) => {
                    interrupted.get_or_insert(e);
                }
            }
        }
    }
    interrupted.map_or(Ok(result), Err)
}
