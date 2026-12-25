//! A single home per account and namespace. Only a stable space ID is
//! materialized here. The root name and any user content stay in the tree.
//! Claiming a new root is atomic with committing its signed genesis.

use crate::auth::SessionCtx;
use crate::config::is_valid_namespace;
use crate::domain::commit::Caller;
use crate::domain::state::{Need, authorize_space};
use crate::error::{ApiError, ApiResult};
use crate::state::AppState;
use crate::store::{
    Dir, KeyRange, ReadTx, StoreError, Table, WriteTx, run_read,
    tables::{self, AccountKind, SpaceRow},
};
use fsync_proto::api::{HomeRoot, HomeSettings};
use fsync_proto::ids::SpaceId;

pub(crate) fn key(owner: &[u8; 32], namespace: &str) -> Vec<u8> {
    [b"space/home/1/".as_slice(), owner, namespace.as_bytes()].concat()
}

fn check(session: &SessionCtx, namespace: &str) -> ApiResult<()> {
    if session.kind != AccountKind::Person {
        return Err(ApiError::unauthorized());
    }
    if !is_valid_namespace(namespace) {
        return Err(ApiError::invalid("invalid namespace"));
    }
    Ok(())
}

fn current(
    tx: &mut (impl ReadTx + ?Sized),
    session: &SessionCtx,
    ns: &str,
) -> ApiResult<Option<HomeRoot>> {
    check(session, ns)?;
    read_binding(tx, &session.account_id, ns)
}

fn read_binding(
    tx: &mut (impl ReadTx + ?Sized),
    owner: &[u8; 32],
    ns: &str,
) -> ApiResult<Option<HomeRoot>> {
    let Some(raw) = tx.get(Table::Host, &key(owner, ns))? else {
        return Ok(None);
    };
    let space_id =
        SpaceId::from_bytes(&raw).ok_or_else(|| ApiError::internal("invalid home binding"))?;
    let row = tables::space::T
        .get(tx, &tables::space::key(&space_id.0))?
        .filter(|r| {
            r.owner == *owner && r.namespace == ns && r.parent.is_none() && r.status == "active"
        })
        .ok_or_else(|| ApiError::internal("home binding does not match its root"))?;
    Ok(Some(HomeRoot {
        space_id,
        confidentiality: row.confidentiality,
    }))
}

// Only the initial adoption path needs an owner scan. Bound the work and
// require explicit adoption if an exceptionally large account is ambiguous.
fn occupied(tx: &mut (impl ReadTx + ?Sized), owner: &[u8; 32], ns: &str) -> ApiResult<bool> {
    const LIMIT: usize = 1024;
    let prefix = tables::space_by_owner::prefix1(owner);
    let mut buf = Vec::new();
    let range = KeyRange::prefix(&prefix, &mut buf);
    let ids = tables::space_by_owner::T.scan_keys(tx, range, LIMIT, Dir::Asc)?;
    if ids.len() == LIMIT {
        return Ok(true);
    }
    let keys = ids
        .iter()
        .map(|id| {
            tables::space_by_owner::decode_key(id).map(|row| tables::space::key(&row.space_id))
        })
        .collect::<Result<Vec<_>, _>>()?;
    tx.prefetch(&mut keys.iter().map(|k| (Table::Space, k.clone())))?;
    for k in keys {
        if tables::space::T.get(tx, &k)?.is_some_and(|r| {
            r.owner == *owner && r.namespace == ns && r.status == "active" && r.parent.is_none()
        }) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub async fn sign_in_options(
    st: &AppState,
    id: &crate::auth::VerifiedIdentity,
    ns: String,
) -> ApiResult<fsync_proto::api::SignInOptions> {
    if !is_valid_namespace(&ns) {
        return Err(ApiError::invalid("invalid namespace"));
    }
    let id = id.clone();
    let state = st.clone();
    run_read(st.meta.clone(), move |tx| {
        let account = super::accounts::bound_account(tx, &id)?;
        let policy = state.pools.policy(tx, state.cfg.spaces, account.as_ref())?;
        let existing_home = if let Some(account) = account {
            if let Some(home) = read_binding(tx, &account, &ns)? {
                Some(home.confidentiality)
            } else if occupied(tx, &account, &ns)? {
                // A legacy root defaults to its existing approval flow. Only
                // a signed-in, authorized device can identify and bind it.
                Some(fsync_proto::Confidentiality::E2ee)
            } else {
                None
            }
        } else {
            None
        };
        Ok(fsync_proto::api::SignInOptions {
            policy,
            registered: account.is_some(),
            existing_home,
        })
    })
    .await
}

pub async fn settings(st: &AppState, session: &SessionCtx, ns: String) -> ApiResult<HomeSettings> {
    let state = st.clone();
    let session = session.clone();
    run_read(st.meta.clone(), move |tx| {
        session.require_current(&state, tx, state.now_ms())?;
        let home = current(tx, &session, &ns)?;
        Ok(HomeSettings {
            policy: state
                .pools
                .policy(tx, state.cfg.spaces, Some(&session.account_id))?,
            home,
            existing: home.is_some() || occupied(tx, &session.account_id, &ns)?,
        })
    })
    .await
}

pub(super) fn reserve(
    tx: &mut (impl WriteTx + ?Sized),
    session: &SessionCtx,
    ns: &str,
    id: SpaceId,
) -> ApiResult<()> {
    if current(tx, session, ns)?.is_some() || occupied(tx, &session.account_id, ns)? {
        return Err(ApiError::invalid(
            "Choose an existing home before creating another root.",
        ));
    }
    tx.put(Table::Host, &key(&session.account_id, ns), &id.0)?;
    Ok(())
}

pub async fn adopt(
    st: &AppState,
    caller: Caller,
    ns: String,
    requested: HomeRoot,
) -> ApiResult<HomeRoot> {
    let state = st.clone();
    let receipt = crate::idempotency::receipt();
    st.write_effects(move |tx| {
        let session = caller.ctx()?;
        let now = state.now_ms();
        session.require_current(&state, tx, now)?;
        let existing = current(tx, session, &ns)?;
        let auth = authorize_space(
            &state.chains,
            tx,
            &caller.principal,
            requested.space_id.0,
            Need::Owner,
            now,
        )?;
        let s = auth.space;
        if s.owner != session.account_id
            || s.parent.is_some()
            || s.namespace != ns
            || s.confidentiality != requested.confidentiality
        {
            return Err(ApiError::invalid(
                "Choose an owned root of this namespace and profile.",
            ));
        }
        if existing.is_some_and(|current| current != requested) {
            return Err(ApiError::invalid("This namespace already has a home."));
        }
        tx.put(
            Table::Host,
            &key(&session.account_id, &ns),
            &requested.space_id.0,
        )?;
        receipt.json(tx, &requested)?;
        Ok((requested, vec![]))
    })
    .await
}

pub(super) fn release(
    tx: &mut (impl WriteTx + ?Sized),
    row: &SpaceRow,
    id: &[u8; 16],
) -> Result<(), StoreError> {
    if row.parent.is_none() {
        let k = key(&row.owner, &row.namespace);
        if tx.get(Table::Host, &k)?.as_deref() == Some(id) {
            tx.delete(Table::Host, &k)?;
        }
    }
    Ok(())
}
