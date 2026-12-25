//! A space's immutable objects remain its recovery copy. This module
//! publishes an independent tree and imports external edits through Sync.
pub(crate) mod protected;
mod receipts;
mod reconcile;
mod replica;
mod work;
pub(crate) use work::{run, wake};
pub(crate) mod tree;

use super::*;
use crate::{
    AppState, Ms,
    auth::Principal,
    domain::state::{Need, SpaceAuth, authorize_space},
    store::tables::{self as t, AccountKind, AccountStatus},
};
use fsync_proto::{
    ids::{AccountId, SpaceId},
    json::B64,
    native::{Publication, PublisherOffer, StorageStatus},
};

const IDENTITY: &[u8] = b"native/identity/1/";
const STATE: &[u8] = b"native/status/1/";

#[derive(Default, Serialize, Deserialize)]
struct State {
    writer: Option<AccountId>,
    enabled: bool,
    #[serde(default)]
    due: Option<Ms>,
    #[serde(default)]
    lease: Option<[u8; 16]>,
    #[serde(default)]
    root: Option<String>,
    published: Option<u64>,
    checked_ms: Option<u64>,
    reason: Option<String>,
}

fn layout(tx: &mut dyn ReadTx, space: &Space) -> Result<Layout, StoreError> {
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

fn granted(
    tx: &mut dyn ReadTx,
    space: &Space,
    owner: Account,
    writer: Account,
    now: Ms,
) -> Result<bool, StoreError> {
    if !t::account::T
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

pub(crate) async fn status(
    st: &AppState,
    principal: Principal,
    space: Space,
) -> ApiResult<StorageStatus> {
    let st = st.clone();
    run_read(st.meta.clone(), move |tx| {
        let now = st.now_ms();
        let auth = authorize_space(&st.chains, tx, &principal, space, Need::Read, now)?;
        let layout = layout(tx, &space)?;
        let confidentiality = auth.space.confidentiality;
        let head = auth.head.map_or(0, |h| h.seq);
        let state = get::<State>(tx, STATE, &space)?.unwrap_or_default();
        let native = layout == Layout::Native;
        let plain = confidentiality == Confidentiality::Plaintext;
        let can_activate = native && plain && !state.enabled && auth.role == "owner";
        let publication = if !native {
            Publication::Managed
        } else if plain && !state.enabled {
            Publication::AwaitingApproval
        } else if plain
            && !match state.writer {
                Some(id) => granted(tx, &space, auth.space.owner, id.0, now)?,
                None => false,
            }
        {
            Publication::Paused
        } else if state.reason.is_some() {
            Publication::Failed
        } else if state.published == Some(head) {
            Publication::Published
        } else {
            Publication::Pending
        };
        Ok(StorageStatus {
            space_id: SpaceId(space),
            confidentiality,
            layout,
            head,
            published: state.published,
            checked_ms: state.checked_ms,
            state: publication,
            reason: state.reason,
            writer: state.writer,
            can_activate,
        })
    })
    .await
}

/// Generation never holds a transaction open. Concurrent prepares all return
/// the one winning public identity. The owner must still register and grant it.
pub(crate) async fn prepare(
    st: &AppState,
    principal: Principal,
    space: Space,
) -> ApiResult<PublisherOffer> {
    let ctx = st.clone();
    let who = principal.clone();
    let (owner, ns, prior) = run_read(st.meta.clone(), move |tx| {
        let auth = authorize_space(&ctx.chains, tx, &who, space, Need::Owner, ctx.now_ms())?;
        require_plain(tx, &space, &auth)?;
        let old = get::<replica::Identity>(tx, IDENTITY, &space)?;
        Ok::<_, ApiError>((
            auth.space.owner,
            auth.space.namespace,
            old.map(|i| i.registration),
        ))
    })
    .await?;
    let offer = move |bytes| PublisherOffer {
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
        if let Some(saved) = get::<replica::Identity>(tx, IDENTITY, &space)? {
            return Ok(offer(saved.registration));
        }
        put(tx, IDENTITY, &space, &proposed)?;
        let state = State {
            writer: Some(proposed.writer),
            ..Default::default()
        };
        put(tx, STATE, &space, &state)?;
        Ok(offer(proposed.registration.clone()))
    })
    .await
}

pub(crate) async fn activate(
    st: &AppState,
    principal: Principal,
    space: Space,
    writer: AccountId,
) -> ApiResult<StorageStatus> {
    let ctx = st.clone();
    let who = principal.clone();
    let scheduled = st.now_ms();
    run_write(st.meta.clone(), move |tx| {
        let now = ctx.now_ms();
        let auth = authorize_space(&ctx.chains, tx, &who, space, Need::Owner, now)?;
        require_plain(tx, &space, &auth)?;
        let mut state = get::<State>(tx, STATE, &space)?.unwrap_or_default();
        if state.writer != Some(writer) || !granted(tx, &space, auth.space.owner, writer.0, now)? {
            return Err(ApiError::invalid(
                "grant the dedicated native writer direct write access first",
            ));
        }
        if !state.enabled {
            state.enabled = true;
            state.schedule(tx, &space, Some(scheduled))?;
        }
        Ok::<_, ApiError>(())
    })
    .await?;
    st.kicks.kick(crate::Worker::NativeFiles);
    status(st, principal, space).await
}
