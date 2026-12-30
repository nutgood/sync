//! A space's immutable objects remain its recovery copy. This module
//! publishes an independent tree and imports external edits through Sync.
mod adoption;
pub(crate) mod sharing;
pub(super) mod sources;
pub(super) use adoption::check_imports;
pub(crate) mod protected;
mod receipts;
mod reconcile;
mod replica;
pub(super) mod restore;
pub(crate) mod review;
mod work;
pub(in crate::pools) use work::Passes;
pub(crate) use work::{idle, run, serve, wake};
pub(crate) mod tree;

use super::*;
use crate::{
    AppState, Ms,
    auth::Principal,
    domain::state::{ChainCache, Need, SpaceAuth, authorize_space},
    store::tables::{self as t, AccountKind, AccountStatus},
};
use fsync_proto::{
    ids::{AccountId, SpaceId},
    json::B64,
    native::{Publication, PublisherOffer, StorageIssue, StorageStatus},
};

const IDENTITY: &[u8] = b"native/identity/1/";
const STATE: &[u8] = b"native/status/1/";
/// Paths for the owner and operator. Never part of the polled state row.
const ISSUES: &[u8] = b"native/issues/1/";

#[derive(Default, Serialize, Deserialize)]
struct State {
    #[serde(default)]
    placement: u64,
    writer: Option<AccountId>,
    enabled: bool,
    #[serde(default)]
    due: Option<Ms>,
    #[serde(default)]
    lease: Option<[u8; 16]>,
    #[serde(default)]
    root: Option<String>,
    published: Option<u64>,
    #[serde(default)]
    listing: Option<tree::Digest>,
    checked_ms: Option<u64>,
    reason: Option<String>,
    /// Unchanged checks and failures in a row, for the pause before the next.
    #[serde(default)]
    quiet: u8,
    #[serde(default)]
    failures: u8,
    /// Revision covered by `listing`, which can be newer than `published`
    /// while some items need attention.
    #[serde(default)]
    scanned: Option<u64>,
    /// A pass has gone through the whole tree since this root was attached.
    #[serde(default)]
    passed: bool,
    /// An unconfirmed deletion or an item that isn't visible yet.
    #[serde(default)]
    waiting: bool,
    /// Items set aside by the last pass.
    #[serde(default)]
    attention: u64,
}

impl State {
    /// Later churn or one bad file must not take this back.
    fn ready(&self) -> bool {
        self.published.is_some() || self.passed
    }

    /// Every item of this revision was visible after the last pass.
    fn complete_at(&self, seq: u64) -> bool {
        self.published == Some(seq) && !self.waiting && self.attention == 0
    }
}

/// Only for the space owner and the operator. These are file names.
pub(super) fn add_issues(
    tx: &mut dyn ReadTx,
    space: &Space,
    status: &mut StorageStatus,
) -> Result<(), StoreError> {
    if status.layout == Layout::Native {
        let count = get::<State>(tx, STATE, space)?.map_or(0, |s| s.attention);
        if count > 0 {
            status.issues = get(tx, ISSUES, space)?.unwrap_or_default();
            status.issue_count = count;
        }
    }
    Ok(())
}

fn layout(tx: &mut (impl ReadTx + ?Sized), space: &Space) -> Result<Layout, StoreError> {
    Ok(get::<Assignment>(tx, BINDING, space)?
        .map(|a| a.layout)
        .unwrap_or_default())
}

fn require_plain(tx: &mut dyn ReadTx, space: &Space, auth: &SpaceAuth) -> ApiResult<()> {
    if auth.space.confidentiality != Confidentiality::Plaintext
        || layout(tx, space)? != Layout::Native
    {
        return Err(ApiError::invalid("a native plaintext space is required"));
    }
    Ok(())
}

fn require_primary(
    st: &AppState,
    tx: &mut dyn ReadTx,
    who: &Principal,
    owner: Account,
) -> ApiResult<()> {
    if let Principal::Session { session, .. } = who
        && st
            .chains
            .load(tx, &owner)?
            .is_some_and(|c| c.is_primary_holder(&fsync_proto::ids::DeviceId(session.device_id)))
    {
        return Ok(());
    }
    Err(ApiError::invalid(
        "Approve access on the owner's primary device.",
    ))
}

fn granted(
    chains: &ChainCache,
    tx: &mut dyn ReadTx,
    space: &Space,
    owner: Account,
    writer: Account,
    now: Ms,
) -> Result<bool, StoreError> {
    if !chains
        .load(tx, &owner)?
        .is_some_and(|c| c.machine_registered(&AccountId(writer)))
        || !t::account::T
            .get(tx, &t::account::key(&owner))?
            .is_some_and(|a| a.status == AccountStatus::Active && a.kind == AccountKind::Person)
        || !t::account::T
            .get(tx, &t::account::key(&writer))?
            .is_some_and(|a| {
                a.kind == AccountKind::Machine
                    && a.status == AccountStatus::Active
                    && a.owner == Some(owner)
            })
    {
        return Ok(false);
    }
    Ok(t::member::T
        .get(tx, &t::member::key(space, &writer))?
        .is_some_and(|m| {
            m.kind == "machine"
                && m.role == "writer"
                && !m.inherited
                && m.expiry_ms.is_some_and(|at| at > now)
        }))
}

// Revocation in the owner chain takes effect even if the client that
// revoked the service has not yet removed its space membership.
fn revoked(
    chains: &ChainCache,
    tx: &mut dyn ReadTx,
    owner: Account,
    writer: AccountId,
) -> Result<bool, StoreError> {
    Ok(chains.load(tx, &owner)?.is_some_and(|chain| {
        chain
            .machines()
            .any(|(id, machine)| *id == writer && machine.revoked_n.is_some())
    }))
}

/// A child space publishes outside its parent. Splitting an imported path
/// would remove the original from the operator's tree on the next export.
pub(super) fn imported(tx: &mut (impl ReadTx + ?Sized), space: &Space) -> Result<bool, StoreError> {
    Ok(adoption::binding(tx, space)?.is_some())
}

pub(super) fn report(
    chains: &ChainCache,
    tx: &mut dyn ReadTx,
    space: Space,
    row: &t::SpaceRow,
    head: u64,
    now: Ms,
) -> Result<(StorageStatus, Option<tree::Place>), StoreError> {
    let layout = layout(tx, &space)?;
    let native = layout == Layout::Native;
    let mut state = if native {
        get::<State>(tx, STATE, &space)?.unwrap_or_default()
    } else {
        State::default()
    };
    let plain = row.confidentiality == Confidentiality::Plaintext;
    if let Some(writer) = state.writer
        && revoked(chains, tx, row.owner, writer)?
    {
        state.writer = None;
    }
    let publication = if !native {
        Publication::Managed
    } else if plain && !state.enabled {
        Publication::AwaitingApproval
    } else if plain
        && !match state.writer {
            Some(id) => granted(chains, tx, &space, row.owner, id.0, now)?,
            None => false,
        }
    {
        Publication::Paused
    } else if state.reason.is_some() {
        Publication::Failed
    } else if state.complete_at(head) {
        Publication::Published
    } else {
        Publication::Pending
    };
    let binding = if native && plain && row.parent.is_none() {
        adoption::binding(tx, &space)?
    } else {
        None
    };
    // Only a persisted identity tells us which directory actually opened.
    // The move counter also advances on visits to an unused pool.
    let place = state
        .root
        .as_deref()
        .filter(|_| state.enabled && binding.is_none())
        .and_then(|identity| tree::Place::of(identity).ok());
    let ready = state.ready();
    Ok((
        StorageStatus {
            space_id: SpaceId(space),
            confidentiality: row.confidentiality,
            layout,
            head,
            published: state.published,
            checked_ms: state.checked_ms,
            state: publication,
            reason: state.reason,
            writer: state.writer,
            can_activate: false,
            import: None,
            imported: binding.is_some(),
            server_sharing: sharing::status(tx, &space, ready, binding.as_ref())?,
            issues: Vec::new(),
            issue_count: 0,
        },
        place,
    ))
}

pub(crate) async fn status(
    st: &AppState,
    principal: Principal,
    space: Space,
) -> ApiResult<StorageStatus> {
    let st = st.clone();
    run_read(st.meta.clone(), move |tx| {
        let now = st.now_ms();
        let auth = authorize_space(&st.chains, tx, &principal, space, Need::Read, now)?;
        let (mut result, _) = report(
            &st.chains,
            tx,
            space,
            &auth.space,
            auth.head.map_or(0, |h| h.seq),
            now,
        )?;
        if auth.role == "owner" {
            add_issues(tx, &space, &mut result)?;
        }
        let inactive = matches!(
            result.state,
            Publication::AwaitingApproval | Publication::Paused
        );
        if auth.role == "owner"
            && (inactive || result.server_sharing.is_some())
            && let Principal::Session { session, .. } = &principal
        {
            let primary = st.chains.load(tx, &auth.space.owner)?.is_some_and(|c| {
                c.is_primary_holder(&fsync_proto::ids::DeviceId(session.device_id))
            });
            if let Some(sharing) = &mut result.server_sharing {
                sharing.can_manage = primary;
            }
            result.can_activate = inactive && primary;
            if result.can_activate {
                result.import =
                    adoption::proposal(&st, tx, &space, auth.space.owner)?.map(|s| s.name);
            }
        }
        Ok(result)
    })
    .await
}

fn reusable(
    st: &AppState,
    tx: &mut dyn ReadTx,
    space: &Space,
    owner: Account,
) -> Result<Option<replica::Identity>, StoreError> {
    let Some(saved) = get::<replica::Identity>(tx, IDENTITY, space)? else {
        return Ok(None);
    };
    if revoked(&st.chains, tx, owner, saved.writer)? {
        Ok(None)
    } else {
        Ok(Some(saved))
    }
}

/// Generation never holds a transaction open. Concurrent prepares all return
/// the one winning public identity. The owner must still register and grant it.
pub(crate) async fn prepare(
    st: &AppState,
    principal: Principal,
    space: Space,
    importing: bool,
) -> ApiResult<PublisherOffer> {
    let ctx = st.clone();
    let who = principal.clone();
    let (owner, ns, prior, placement) = run_read(st.meta.clone(), move |tx| {
        let auth = authorize_space(&ctx.chains, tx, &who, space, Need::Owner, ctx.now_ms())?;
        require_plain(tx, &space, &auth)?;
        require_primary(&ctx, tx, &who, auth.space.owner)?;
        adoption::require_review(&ctx, tx, &space, &auth, importing)?;
        let old = reusable(&ctx, tx, &space, auth.space.owner)?;
        Ok::<_, ApiError>((
            auth.space.owner,
            auth.space.namespace,
            old.map(|i| i.registration),
            get::<State>(tx, STATE, &space)?
                .unwrap_or_default()
                .placement,
        ))
    })
    .await?;
    let offer = move |bytes| PublisherOffer {
        placement,
        space_id: SpaceId(space),
        registration: B64(bytes),
    };
    if let Some(bytes) = prior {
        return Ok(offer(bytes));
    }
    let proposed = replica::generate(st.clone(), space, ns, owner).await?;
    let ctx = st.clone();
    run_write(st.meta.clone(), move |tx| {
        let auth = authorize_space(
            &ctx.chains,
            tx,
            &principal,
            space,
            Need::Owner,
            ctx.now_ms(),
        )?;
        require_plain(tx, &space, &auth)?;
        let mut state = get::<State>(tx, STATE, &space)?.unwrap_or_default();
        require_primary(&ctx, tx, &principal, auth.space.owner)?;
        adoption::require_review(&ctx, tx, &space, &auth, importing)?;
        if state.placement != placement {
            return Err(ApiError::invalid("storage changed during review"));
        }
        if let Some(saved) = reusable(&ctx, tx, &space, owner)? {
            return Ok(offer(saved.registration));
        }
        put(tx, IDENTITY, &space, &proposed)?;
        // Keep the root identity and publication receipts. Never replay the
        // old service's credentials, local state or unsent work as its replacement.
        state.writer = Some(proposed.writer);
        state.enabled = false;
        state.lease = None;
        state.schedule(tx, &space, None)?;
        Ok(offer(proposed.registration.clone()))
    })
    .await
}

pub(crate) async fn activate(
    st: &AppState,
    principal: Principal,
    space: Space,
    approved: fsync_proto::native::Activate,
) -> ApiResult<StorageStatus> {
    let fsync_proto::native::Activate {
        writer,
        placement,
        import,
    } = approved;
    let ctx = st.clone();
    let who = principal.clone();
    let scheduled = st.now_ms();
    run_write(st.meta.clone(), move |tx| {
        let now = ctx.now_ms();
        let auth = authorize_space(&ctx.chains, tx, &who, space, Need::Owner, now)?;
        require_plain(tx, &space, &auth)?;
        let mut state = get::<State>(tx, STATE, &space)?.unwrap_or_default();
        if state.placement != placement
            || state.writer != Some(writer)
            || !granted(&ctx.chains, tx, &space, auth.space.owner, writer.0, now)?
        {
            return Err(ApiError::invalid(
                "grant the dedicated native writer direct write access first",
            ));
        }
        require_primary(&ctx, tx, &who, auth.space.owner)?;
        let source = adoption::require_review(&ctx, tx, &space, &auth, import.is_some())?;
        if let (Some(source), Some(plan)) = (source, import.as_ref()) {
            // Listing a large source again would outlast this request. The
            // lease holder compares it with the plan before importing.
            if !review::approved(tx, &space, &source, placement, plan)? {
                return Err(ApiError::invalid(
                    "The source changed. Review the import again.",
                ));
            }
            adoption::pin(tx, &source, plan)?;
            review::forget(tx, &space)?;
        }
        if !state.enabled || state.lease.is_none() {
            state.reason = None;
            state.failures = 0;
            state.quiet = 0;
            state.enabled = true;
            state.schedule(tx, &space, Some(scheduled))?;
        }
        Ok::<_, ApiError>(())
    })
    .await?;
    st.kicks.kick(crate::Worker::NativeFiles);
    status(st, principal, space).await
}

/// A layout move is metadata-only for an existing pool. Keep the verified
/// Sync log and all ordinary files intact. Old path baselines and approvals
/// belong exclusively to the old root. A new plaintext target must ask again.
pub(super) fn detach(
    tx: &mut dyn WriteTx,
    space: &Space,
    reviewed_head: u64,
    reviewed_publication: Option<u64>,
    now: Ms,
) -> Result<(), ControlError> {
    let old = get::<State>(tx, STATE, space)?.unwrap_or_default();
    let head = t::space_head::T
        .get(tx, &t::space_head::key(space))?
        .map_or(0, |h| h.seq);
    if head != reviewed_head || old.published != reviewed_publication {
        return Err(ControlError::Stale);
    }
    if old.lease.is_some() && old.due.is_some_and(|until| until > now) {
        return Err(ControlError::Invalid(
            "A scan is running. Wait for it to finish, then confirm again.",
        ));
    }
    let mut fresh = State {
        placement: old
            .placement
            .checked_add(1)
            .ok_or_else(|| invalid("placement overflow"))?,
        writer: old.writer,
        due: old.due,
        ..State::default()
    };
    fresh.schedule(tx, space, None)?;
    sharing::detach(tx, space)?;
    adoption::detach(tx, space)?;
    sources::detach(tx, space, None)?;
    review::forget(tx, space)?;
    clear_index(tx, space)?;
    Ok(())
}

/// Deleting a space (including an account reset) must never delete the
/// operator's files or strand a claim that prevents the server restarting.
pub(crate) fn deleted(tx: &mut (impl WriteTx + ?Sized), space: &Space) -> Result<(), StoreError> {
    let mut until = None;
    if let Some(mut state) = get::<State>(tx, STATE, space)? {
        until = state.lease.take().and(state.due);
        state.enabled = false;
        state.schedule(tx, space, None)?;
    }
    tx.delete(Table::Host, &[ISSUES, space].concat())?;
    sources::detach(tx, space, until)?;
    review::forget(tx, space)?;
    if adoption::binding(tx, space)?.is_some() {
        sharing::forget(tx, space)?;
        adoption::detach(tx, space)?;
        let subject = fsync_proto::keyring::SERVER_MEMBER.0;
        t::account_space::T.delete(tx, &t::account_space::key(&subject, space))?;
    }
    Ok(())
}

fn clear_index(tx: &mut dyn WriteTx, space: &Space) -> Result<(), StoreError> {
    tx.delete(Table::Host, &[protected::INDEX, space].concat())?;
    tx.delete(Table::Host, &[ISSUES, space].concat())?;
    for kind in [protected::ITEM, receipts::RECEIPT, receipts::WRITING] {
        let prefix = [kind, space].concat();
        tx.delete_range(Table::Host, KeyRange::prefix(&prefix, &mut Vec::new()))?;
    }
    Ok(())
}
