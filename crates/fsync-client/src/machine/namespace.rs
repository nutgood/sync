//! Expiry and opt-in namespace-wide grants, spec 7.9. Policies are local to
//! the granting replica. The signed keyring remains the source of truth.
use std::rc::Rc;

use fsync_proto::codec::{Encode, from_slice};
use fsync_proto::keyring::{KeyringBody, MemberBody, MemberKind, MemberRecord};

use super::grants::{now_s, record};
use super::{MachineGrant, Machines, invalid};
use crate::account::chain::{fetch_chain, load_chain};
use crate::api::Auth;
use crate::inner::{Inner, KeyringView, SpaceCell};
use crate::membership::fallback::{Above, parents, verified_above};
use crate::store::{SecretRecord, put_secret, table};
use crate::{AccountId, Error, MemberId, SpaceId, StoreError, WriteBatch, membership};

/// Effects of a completed maintenance pass. An interrupted pass can be resumed
/// from the verified chain, keyrings and local namespace policy.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Maintenance {
    /// New direct grants, by space ID and machine account ID.
    pub granted: Vec<(SpaceId, AccountId)>,
    /// Direct grants extended to a renewed policy's expiry with their other rights
    /// unchanged, by space ID and machine account ID.
    pub renewed: Vec<(SpaceId, AccountId)>,
    /// Removed direct grants, by space ID and machine account ID. Removes rotate
    /// the epoch in that space and its mounted descendants.
    pub removed: Vec<(SpaceId, AccountId)>,
    /// Expired direct grants replaced by the live grant of a parent space, by space ID and
    /// machine account ID. The machine now inherits exactly the parent's access.
    pub inherited: Vec<(SpaceId, AccountId)>,
}

/// How far a standing policy reaches in one owned root, from the verified local state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NamespaceRoot {
    /// The root space.
    pub space_id: SpaceId,
    /// What the policy has done there.
    pub access: NamespaceAccess,
}

/// See [`NamespaceRoot`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NamespaceAccess {
    /// A direct grant lasts at least as long as the policy. Its other rights can be
    /// narrower, see [`Space::machine_members`](crate::Space::machine_members).
    Current,
    /// The direct grant keeps its own earlier expiry. It allows more than the policy, or
    /// an admin changed it after the policy was set.
    Kept {
        /// When it ends, in Unix milliseconds.
        expires_at_ms: u64,
    },
    /// No access, and the policy will not restore it. An admin removed the grant, or it
    /// ended after a change that overrides the policy.
    Ended,
    /// The policy still has to be applied. [`Machines::maintain`] and normal sync retry.
    Pending,
    /// This device cannot verify or administer the root now.
    Unavailable,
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

/// Names the signed grant that an explicit renewal may extend. Any later change to the
/// grant, by this or another admin, takes precedence over the policy.
fn renewal_key(owner: AccountId, machine: AccountId, space: SpaceId) -> Vec<u8> {
    [
        b"machine-renewal-v1\0".as_slice(),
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
    /// Calling this again with a later expiry renews the delegation. A current
    /// grant that allows no more than `grant` is extended in place and listed in
    /// [`Maintenance::renewed`]. A broader one keeps its own expiry. Once it lapses
    /// and this replica has removed it, `grant` replaces it.
    ///
    /// The policy is stored first, then applied. If interrupted, call [`Self::maintain`]
    /// or run normal sync. [`Self::stop_namespace`] cancels future grants.
    pub async fn delegate_namespace(
        &self,
        machine: AccountId,
        grant: MachineGrant,
    ) -> Result<Maintenance, Error> {
        let inner = &self.inner;
        inner.ready_identity()?;
        // A renewal names the exact grants it extends, so read them first. A space
        // that cannot be read now does not stop the policy from being recorded.
        let mut interrupted = match crate::sync_loop::refresh_spaces(inner).await {
            Err(e @ Error::Store(_)) => return Err(e),
            r => r.err(),
        };
        interrupted = interrupted.or(catch_up_all(inner).await?);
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
            let member = MemberId::from(machine);
            for c in followed(inner) {
                let Some(view) = c.view() else { continue };
                if owned_root(inner, &view, owner)
                    && view.state.member_at(view.state.len(), &member).is_some()
                    && let Some(g) = last_grant(&view, member)
                {
                    put_secret(
                        &mut batch,
                        &renewal_key(owner, machine, c.id),
                        "machine-renewal",
                        g.changed_n.to_cbor(),
                    );
                }
            }
            inner.db.commit(batch).await?;
        }
        let result = maintain(inner, crate::checkpoint::Mode::Foreground).await?;
        interrupted.map_or(Ok(result), Err)
    }

    /// What a standing policy of this replica has reached so far, for each owned root it
    /// covers. This also shows the effect of a renewal that returned an error. Empty
    /// without a current policy.
    pub async fn namespace_coverage(
        &self,
        machine: AccountId,
    ) -> Result<Vec<NamespaceRoot>, Error> {
        let inner = &self.inner;
        let owner = inner.ready_identity()?.account_id();
        let now = inner.now_ms() / 1000;
        let Some((_, policy)) = policies(inner, owner)
            .await?
            .into_iter()
            .find(|(id, p)| *id == machine && p.grant.expires_at_ms / 1000 > now)
        else {
            return Ok(Vec::new());
        };
        let cells: Vec<_> = inner.spaces.borrow().values().cloned().collect();
        let mut out = Vec::new();
        for c in cells {
            {
                let rec = c.rec.borrow();
                if !rec.followed
                    || rec.owner != owner
                    || rec.parent.is_some()
                    || rec.namespace != inner.config.namespace
                {
                    continue;
                }
            }
            let access = match c
                .view()
                .filter(|v| !c.is_faulted() && administers(inner, v))
            {
                None => NamespaceAccess::Unavailable,
                Some(view) => {
                    let (last, plan) = plan(inner, owner, machine, &policy, c.id, &view).await?;
                    match (plan, last) {
                        (Plan::Current, _) => NamespaceAccess::Current,
                        (Plan::Keep { .. }, Some(g)) if g.expires > now => NamespaceAccess::Kept {
                            expires_at_ms: g.expires.saturating_mul(1000),
                        },
                        // The next pass removes the expired grant first.
                        (Plan::Keep { replace: true }, _) | (Plan::Extend | Plan::Grant, _) => {
                            NamespaceAccess::Pending
                        }
                        (Plan::Keep { .. } | Plan::Ended, _) => NamespaceAccess::Ended,
                    }
                }
            };
            out.push(NamespaceRoot {
                space_id: c.id,
                access,
            });
        }
        Ok(out)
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
        let interrupted = catch_up_all(inner).await?;
        let result = maintain(inner, crate::checkpoint::Mode::Foreground).await?;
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

/// Verify every followed space. Returns the first failure that is not a storage error,
/// after trying the others.
async fn catch_up_all(inner: &Inner) -> Result<Option<Error>, Error> {
    let mut interrupted = None;
    for cell in followed(inner) {
        match crate::sync_loop::catch_up(inner, &cell).await {
            Ok(()) => {}
            Err(e @ Error::Store(_)) => return Err(e),
            Err(e) => {
                interrupted.get_or_insert(e);
            }
        }
    }
    Ok(interrupted)
}

/// Whether a standing policy of `owner` covers this space.
fn owned_root(inner: &Inner, view: &KeyringView, owner: AccountId) -> bool {
    let signed = &view.state;
    signed.owner() == owner
        && signed.parent().is_none()
        && signed.namespace() == inner.config.namespace
}

/// Whether this device can sign membership changes of the space.
fn administers(inner: &Inner, view: &KeyringView) -> bool {
    inner.ready_identity().is_ok_and(|id| {
        view.local_member(inner, &MemberId::from(id.account_id()))
            .is_some_and(|m| m.role.is_admin())
    })
}

/// What a standing policy does in one owned root.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Plan {
    /// The current grant already lasts as long as the policy.
    Current,
    /// Leave the current grant to its own expiry. `replace`: the policy then grants its
    /// own rights.
    Keep { replace: bool },
    /// Extend the current grant.
    Extend,
    /// Add a grant.
    Grant,
    /// The last grant ended in a way the policy must not undo.
    Ended,
}

/// Decides from the verified keyring and this replica's receipts, without side effects.
async fn plan(
    inner: &Inner,
    owner: AccountId,
    account: AccountId,
    policy: &Policy,
    space: SpaceId,
    view: &KeyringView,
) -> Result<(Option<LastGrant>, Plan), Error> {
    let member = MemberId::from(account);
    let Some(last) = last_grant(view, member) else {
        return Ok((None, Plan::Grant));
    };
    let named = |s: Option<SecretRecord>, n: u32| s.is_some_and(|s| s.data.0 == n.to_cbor());
    let renews = last.expires < policy.grant.expires_at_ms / 1000 && {
        let secret = inner.db.secret(&renewal_key(owner, account, space)).await?;
        named(secret, last.changed_n)
    };
    // Renew only under an explicit policy created after expiry or naming this grant.
    let replace = last.expires <= policy.since || renews;
    let plan = match view.state.member_at(view.state.len(), &member) {
        Some(_) if last.expires >= policy.grant.expires_at_ms / 1000 => Plan::Current,
        // Extending a grant with broader rights would grant those for longer than
        // requested. The policy replaces it after it expires.
        Some(current) if renews && within(current, &policy.grant) => Plan::Extend,
        Some(_) => Plan::Keep { replace },
        // If the old removal was not observed here as an expiry, the owner can still
        // grant that root individually.
        None if replace => {
            let secret = inner.db.secret(&expiry_key(owner, account, space)).await?;
            if named(secret, last.added_n) {
                Plan::Grant
            } else {
                Plan::Ended
            }
        }
        None => Plan::Ended,
    };
    Ok((Some(last), plan))
}

/// The newest signed grant of a member, which may have ended since.
#[derive(Clone, Copy, PartialEq, Eq)]
struct LastGrant {
    /// Entry of the addition. Distinguishes expiration from an intentional
    /// removal. An old receipt never authorizes a later grant.
    added_n: u32,
    /// Entry that last set its rights, which is `added_n` until a change.
    changed_n: u32,
    /// Its current expiry in Unix seconds.
    expires: u64,
}

fn last_grant(view: &KeyringView, member: MemberId) -> Option<LastGrant> {
    let mut changed = None;
    view.entries.iter().rev().find_map(|e| match &e.body {
        KeyringBody::Member(MemberBody::Change { record }) if record.member == member => {
            changed.get_or_insert((e.n, record.expires));
            None
        }
        KeyringBody::Member(MemberBody::Add(a)) if a.record.member == member => {
            let (changed_n, expires) = changed.unwrap_or((e.n, a.record.expires));
            Some(LastGrant {
                added_n: e.n,
                changed_n,
                expires: expires.unwrap_or(u64::MAX),
            })
        }
        _ => None,
    })
}

/// Whether `r` allows nothing that `grant` does not, apart from its expiry.
fn within(r: &MemberRecord, grant: &MachineGrant) -> bool {
    let limited = match (r.byte_limit, grant.byte_limit) {
        (_, None) => true,
        (Some(have), Some(most)) => have <= most,
        (None, Some(_)) => false,
    };
    // A direct grant starts at epoch 0 only when it includes retained history.
    let history = r.first_epoch > 0 || grant.with_history;
    let role = !r.role.can_write() || (grant.role.can_write() && limited);
    role && history && (!r.checkpointer || grant.checkpointer)
}

/// Outcome for an expired direct grant.
enum Fallback {
    /// Nothing above covers the space. Remove the grant.
    Uncovered,
    /// The machine now inherits the grant above.
    Inherited,
    /// Another device has to finish, or the grant changed.
    Left,
}

/// Lets a live grant above take the place of an expired direct one. That grant was given
/// for the space and everything beneath it, and a direct one only overrides it until it
/// ends. An admin who removed the direct grant is respected, since none is left to expire.
async fn fall_back(
    inner: &Inner,
    chain: &fsync_proto::chain::state::AccountState,
    s: SpaceId,
    account: AccountId,
    now: u64,
) -> Result<Fallback, Error> {
    let member = MemberId::from(account);
    if parents(inner, &s).is_empty() {
        return Ok(Fallback::Uncovered);
    }
    let grant = match verified_above(inner, &s, &member, now).await? {
        Above::None => return Ok(Fallback::Uncovered),
        // Only the account that registered the machine can sign its records.
        _ if !chain.machine_registered(&account) => return Ok(Fallback::Left),
        Above::Unsettled => {
            return Err(invalid("a parent space's access has to be updated first"));
        }
        Above::Live(grant) => grant,
    };
    let lapsed = |m: &MemberRecord| {
        if m.kind == MemberKind::Machine && m.expires.is_some_and(|t| t <= now) {
            Ok(())
        } else {
            Err(Error::NotFound)
        }
    };
    match membership::fallback::fall_back(inner, s, member, grant, now, lapsed).await {
        Ok(()) => Ok(Fallback::Inherited),
        Err(Error::NotFound) => Ok(Fallback::Left),
        Err(e) => Err(e),
    }
}

/// Reconcile verified spaces only. Never grant based on a server-supplied
/// space summary, which has no signature. Holding the same lock as revoke and
/// stop_namespace makes either one a barrier against a concurrent auto-grant.
pub(crate) async fn maintain(
    inner: &Inner,
    mode: crate::checkpoint::Mode,
) -> Result<Maintenance, Error> {
    let mut result = Maintenance::default();
    let _lock = inner.account_lock.lock().await;
    let owner = inner.ready_identity()?.account_id();
    let mut direct = Vec::new();
    let mut roots = Vec::new();
    for c in followed(inner) {
        let Some(view) = c.view() else { continue };
        let signed = &view.state;
        if c.is_faulted() || !administers(inner, &view) {
            continue;
        }
        for m in signed.members_at(signed.len()) {
            if m.kind == MemberKind::Machine && !m.inherited {
                direct.push((c.id, AccountId::from(m.member), m.expires));
            }
        }
        if owned_root(inner, &view, owner) {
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
    // A grant falls back to the one above, so settle that one first.
    direct.sort_by_key(|(s, _, _)| parents(inner, s).len());
    for (s, account, expires) in direct {
        // Another admin may own the registration. Only remove it before expiry
        // if our own signed chain actually records a revocation.
        let revoked = chain
            .machines()
            .any(|(id, m)| *id == account && m.revoked_n.is_some());
        if revoked || expires.is_some_and(|t| t <= now) {
            if !revoked {
                match fall_back(inner, &chain, s, account, now).await {
                    Ok(Fallback::Uncovered) => {}
                    Ok(Fallback::Inherited) => {
                        result.inherited.push((s, account));
                        continue;
                    }
                    Ok(Fallback::Left) => continue,
                    Err(e @ Error::Store(_)) => return Err(e),
                    Err(e) => {
                        // The expired record gives no access. Keep it until the
                        // access above can take its place.
                        interrupted.get_or_insert(e);
                        continue;
                    }
                }
            }
            let addition = inner
                .space_cell(&s)
                .and_then(|cell| cell.view())
                .and_then(|view| last_grant(&view, MemberId::from(account)));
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
                        && let Some(ended) = addition
                        && ended.expires <= now
                    {
                        let mut batch = WriteBatch::default();
                        put_secret(
                            &mut batch,
                            &expiry_key(owner, account, s),
                            "machine-expiry",
                            ended.added_n.to_cbor(),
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
    for (account, policy) in grants {
        let grant = policy.grant;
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
            let until = grant.expires_at_ms / 1000;
            let (previous, plan) = plan(inner, owner, account, &policy, cell.id, &view).await?;
            let unchanged = |c: &SpaceCell| {
                let v = c.view().ok_or(Error::KeyUnavailable)?;
                if last_grant(&v, member) != previous {
                    return Err(invalid("this machine already had a grant"));
                }
                Ok(())
            };
            if plan == Plan::Extend {
                match crate::membership::extend_machine(inner, cell.id, member, until, unchanged)
                    .await
                {
                    Ok(()) => result.renewed.push((cell.id, account)),
                    Err(e @ Error::Store(_)) => return Err(e),
                    // Someone changed or removed this grant first.
                    Err(Error::InvalidArgument(_) | Error::NotFound)
                        if cell
                            .view()
                            .is_some_and(|v| last_grant(&v, member) != previous) => {}
                    Err(e) => {
                        interrupted.get_or_insert(e);
                    }
                }
                continue;
            }
            if plan != Plan::Grant {
                continue;
            }
            let r = match record(inner, &chain, account, grant).await {
                Ok(record) => record,
                Err(e @ Error::Store(_)) => return Err(e),
                Err(e) => {
                    interrupted.get_or_insert(e);
                    break;
                }
            };
            match crate::membership::add_member_checked(
                inner,
                cell.id,
                r,
                grant.with_history,
                None,
                mode,
                unchanged,
            )
            .await
            {
                Err(Error::InvalidArgument(_))
                    if cell
                        .view()
                        .is_some_and(|v| last_grant(&v, member) != previous) =>
                {
                    continue;
                }
                Ok(true) => result.granted.push((cell.id, account)),
                Ok(false) => continue,
                Err(e @ Error::Store(_)) => return Err(e),
                Err(e) => {
                    interrupted.get_or_insert(e);
                }
            }
        }
    }
    interrupted.map_or(Ok(result), Err)
}
