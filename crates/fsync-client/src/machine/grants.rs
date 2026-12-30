//! A direct grant is a normal member add. Reuse the same keyring transaction and
//! descendant propagation as invitations, without minting an invitation.
use fsync_proto::chain::state::AccountState;
use fsync_proto::keyring::{MemberKind, MemberRecord};

use super::invalid;
use crate::account::chain::fetch_chain;
use crate::api::Auth;
use crate::inner::Inner;
use crate::membership::fallback::{Above, above};
use crate::{AccountId, Error, MemberId, Node, Role, Space, SpaceId};

/// The exact access requested for one registered service (spec 7.2 and 7.9).
/// Use [`Self::reader`] or [`Self::writer`] to start with current contents only.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MachineGrant {
    /// Reader or writer. An admin or owner grant is rejected before promotion.
    pub role: Role,
    /// Unix time in milliseconds. Rounded down to whole seconds for the keyring.
    pub expires_at_ms: u64,
    /// Include the retained history available to the person granting access.
    pub with_history: bool,
    /// Writers only. May this machine sign checkpoints?
    pub checkpointer: bool,
    /// Optional per-writer quota in bytes.
    pub byte_limit: Option<u64>,
}

crate::store::cbor_record!(MachineGrant {
    role: "role",
    byte_limit: "byte_limit",
    checkpointer: "checkpointer",
    with_history: "with_history",
    expires_at_ms: "expires_at_ms"
});

impl MachineGrant {
    /// Read access to the current contents and future changes until expiry.
    pub fn reader(expires_at_ms: u64) -> Self {
        Self {
            role: Role::Reader,
            expires_at_ms,
            with_history: false,
            checkpointer: false,
            byte_limit: None,
        }
    }

    /// Read and write access until expiry. Checkpoint signing requires explicit opt-in.
    pub fn writer(expires_at_ms: u64) -> Self {
        Self {
            role: Role::Writer,
            ..Self::reader(expires_at_ms)
        }
    }

    pub(super) fn validate(&self, now_s: u64) -> Result<(), Error> {
        match self.role {
            Role::Writer => {}
            Role::Reader if !self.checkpointer && self.byte_limit.is_none() => {}
            Role::Reader => {
                return Err(invalid(
                    "only writers can have checkpoint or writer allowances",
                ));
            }
            _ => return Err(invalid("a machine can only be a reader or writer")),
        }
        // HTTP Date has second precision. Allow for that uncertainty before
        // promoting a subtree, since promotion itself is a durable change.
        if self.expires_at_ms / 1000 <= now_s.saturating_add(1)
            || self.expires_at_ms > i64::MAX as u64
        {
            return Err(invalid("a machine grant requires a future expiry"));
        }
        Ok(())
    }
}

/// Active keyring record. The server rejects access at the stated expiry, even if
/// removal and key rotation have not been performed yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MachineMember {
    /// Machine account.
    pub account_id: AccountId,
    /// Access rights.
    pub role: Role,
    /// Expiry in Unix milliseconds.
    pub expires_at_ms: u64,
    /// Whether the role was inherited from a parent.
    pub inherited: bool,
    /// Whether this direct grant shares the history available to its grantor.
    /// For inherited access consult the parent grant (`None` here).
    /// A service can still hold keys from an earlier grant.
    pub with_history: Option<bool>,
    /// Permission to sign checkpoints.
    pub checkpointer: bool,
    /// Per-writer quota, if configured.
    pub byte_limit: Option<u64>,
}

impl MachineMember {
    fn of(m: &MemberRecord) -> Result<Self, Error> {
        let expiry = m
            .expires
            .ok_or_else(|| Error::Protocol("machine has no expiry".into()))?;
        Ok(Self {
            account_id: AccountId::from(m.member),
            role: m.role,
            expires_at_ms: expiry.saturating_mul(1000),
            byte_limit: m.byte_limit,
            checkpointer: m.checkpointer,
            inherited: m.inherited,
            with_history: (!m.inherited).then_some(m.first_epoch == 0),
        })
    }
}

/// Use the same clock as signed requests, including the server offset.
pub(super) async fn now_s(inner: &Inner) -> Result<u64, Error> {
    let session = inner.api.sessions.current(&inner.api).await?;
    Ok(session.timestamp(inner.now_ms()))
}

pub(super) async fn record(
    inner: &Inner,
    owner: &AccountState,
    account: AccountId,
    grant: MachineGrant,
) -> Result<MemberRecord, Error> {
    grant.validate(now_s(inner).await?)?;
    if owner.machine_owner().is_some() || !owner.machine_registered(&account) {
        return Err(invalid("service is not registered in your account"));
    }
    let machine = fetch_chain(inner, &account, Auth::Session).await?;
    if machine.machine_owner() != Some(owner.account_id()) {
        return Err(invalid("service belongs to another account"));
    }
    let key_id = machine.primary_key_id();
    let primary = machine
        .current_generation(&key_id)
        .ok_or(Error::KeyUnavailable)?;
    Ok(MemberRecord {
        kind: MemberKind::Machine,
        link: None,
        role: grant.role,
        key_id,
        key_gen: primary.generation,
        member: MemberId::from(account),
        expires: Some(grant.expires_at_ms / 1000),
        chain_len: machine.len(),
        inherited: false,
        byte_limit: grant.byte_limit,
        first_epoch: 0,
        checkpointer: grant.checkpointer,
    })
}

async fn authorize(
    inner: &Inner,
    account: AccountId,
    grant: MachineGrant,
) -> Result<MemberRecord, Error> {
    let owner = inner.ready_identity()?.account_id();
    let chain = fetch_chain(inner, &owner, Auth::Session).await?;
    record(inner, &chain, account, grant).await
}

impl Space {
    /// Grant direct access and propagate inherited access to mounted descendants.
    /// A no-history grant uses the normal rewrap and checkpoint duties. Run the
    /// owner's sync loop or flush it before starting the machine.
    pub async fn delegate_machine(
        &self,
        account: AccountId,
        grant: MachineGrant,
    ) -> Result<(), Error> {
        let _guard = self.inner.account_lock.lock().await;
        let record = authorize(&self.inner, account, grant).await?;
        crate::membership::add_member(&self.inner, self.id, record, grant.with_history, None).await
    }

    /// Inspect machine grants on the local, verified keyring.
    pub fn machine_members(&self) -> Result<Vec<MachineMember>, Error> {
        self.inner.ready_identity()?;
        let cell = self.cell()?;
        cell.check_not_faulted()?;
        let view = cell.view().ok_or(Error::KeyUnavailable)?;
        view.state
            .members_at(view.state.len())
            .filter(|m| m.kind == MemberKind::Machine)
            .map(MachineMember::of)
            .collect()
    }

    /// The live grant of a parent space that a direct machine grant here takes the place
    /// of, with the parent's rights. The machine gets this access once its own grant
    /// expires and an admin device has cleaned it up. Removing the direct grant instead
    /// ends its access here. `None` without a direct grant or a visible live grant above.
    pub fn machine_access_above(&self, account: AccountId) -> Result<Option<MachineMember>, Error> {
        let direct = self
            .machine_members()?
            .iter()
            .any(|m| m.account_id == account && !m.inherited);
        let now = self.inner.now_ms() / 1000;
        match above(&self.inner, &self.id, &MemberId::from(account), now) {
            Above::Live(r) if direct => MachineMember::of(&r).map(Some),
            _ => Ok(None),
        }
    }
}

impl Node {
    /// Grant only this file or subtree. An ordinary node is promoted to a space first.
    /// A machine never receives access to the containing parent.
    pub async fn delegate_machine(
        &self,
        account: AccountId,
        grant: MachineGrant,
    ) -> Result<SpaceId, Error> {
        let inner = &self.space.inner;
        let _guard = inner.account_lock.lock().await;
        let record = authorize(inner, account, grant).await?;
        let target = self.share_target().await?;
        crate::membership::add_member(inner, target, record, grant.with_history, None).await?;
        Ok(target)
    }
}
