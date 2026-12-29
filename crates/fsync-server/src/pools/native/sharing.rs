//! An imported tree can have one owner-signed grant to everyone on this
//! server. The zero subject indexes it, but is never a login or a bearer.
//! The audience key can only open this space's wraps. Each edit still has
//! the author's own device signature. No per-user fan-out or roster export.
use super::*;
use fsync_crypto::{
    kem::KemKeyPair,
    secret::KeySeed,
    wrap::{KemWrapAd, kem_wrap},
};
use fsync_proto::{
    chain::state::AccountState,
    ids::{self, DeviceId},
    keyring::{MemberRecord, Role, SERVER_MEMBER},
    native::{ServerAccess, ServerGrant, ServerRecipient, ServerSharing},
};
use zeroize::Zeroizing;

const KEY: &[u8] = b"native/server-key/1/";

/// Read a page of memberships in one metadata round trip, even when
/// the same user can see many server-wide imports.
pub(crate) fn membership_keys(space: &Space) -> [(Table, Vec<u8>); 2] {
    [
        (Table::Member, t::member::key(space, &SERVER_MEMBER.0)),
        (Table::Host, [adoption::IMPORT, space].concat()),
    ]
}

fn signed(
    tx: &mut (impl ReadTx + ?Sized),
    space: &Space,
) -> Result<Option<t::MemberRow>, StoreError> {
    Ok(t::member::T
        .get(tx, &t::member::key(space, &SERVER_MEMBER.0))?
        .filter(|m| m.kind == "server" && !m.inherited && !m.checkpointer))
}

fn role(m: &t::MemberRow) -> Option<ServerAccess> {
    Role::parse(&m.role).and_then(ServerAccess::for_role)
}

pub(super) fn status(
    tx: &mut dyn ReadTx,
    space: &Space,
    published: bool,
    binding: Option<&adoption::Binding>,
) -> Result<Option<ServerSharing>, StoreError> {
    let Some(binding) = binding.filter(|b| b.pending.is_none()) else {
        return Ok(None);
    };
    let grant = signed(tx, space)?;
    if !published && grant.is_none() {
        return Ok(None);
    }
    Ok(Some(ServerSharing {
        limit: binding.limit,
        access: grant.as_ref().and_then(role).unwrap_or_default(),
        can_manage: false,
    }))
}

/// An operator can limit or pause an approved grant. Raising the ceiling
/// cannot create a new grant or promote someone beyond the signed role.
pub(in crate::pools) fn set_limit(
    tx: &mut dyn WriteTx,
    space: &Space,
    previous: ServerAccess,
    next: ServerAccess,
    access: ServerAccess,
) -> Result<String, ControlError> {
    let mut binding = adoption::binding(tx, space)?
        .filter(|b| b.pending.is_none())
        .ok_or(ControlError::Invalid(
            "Choose a published plaintext import.",
        ))?;
    let state = get::<State>(tx, STATE, space)?.unwrap_or_default();
    let current =
        status(tx, space, state.published.is_some(), Some(&binding))?.ok_or(ControlError::Stale)?;
    if binding.limit != previous || current.access != access {
        return Err(ControlError::Stale);
    }
    binding.limit = next;
    put(tx, adoption::IMPORT, space, &binding)?;
    Ok(format!(
        "Server sharing limit for {} · {previous:?} to {next:?} · owner grant {access:?}",
        hex::encode(space)
    ))
}

/// Called only in the absence of an explicit record. Recheck the approved
/// binding and the operator's latest limit in the same transaction as use.
pub(crate) fn member(
    tx: &mut (impl ReadTx + ?Sized),
    space: &Space,
    row: &t::SpaceRow,
    chain: &AccountState,
    device: &DeviceId,
) -> Result<Option<t::MemberRow>, StoreError> {
    if row.confidentiality != Confidentiality::Plaintext
        || row.parent.is_some()
        || !chain.server_share_holder(device)
    {
        return Ok(None);
    }
    let Some(m) = signed(tx, space)? else {
        return Ok(None);
    };
    let Some(access) = role(&m) else {
        return Ok(None);
    };
    if !adoption::binding(tx, space)?.is_some_and(|b| b.pending.is_none() && access <= b.limit) {
        return Ok(None);
    }
    Ok(Some(m))
}

fn key(tx: &mut (impl ReadTx + ?Sized), space: &Space) -> ApiResult<Option<KemKeyPair>> {
    let Some(bytes) = tx.get(Table::Host, &[KEY, space].concat())? else {
        return Ok(None);
    };
    let seed = KeySeed::from_slice(&Zeroizing::new(bytes)).map_err(|_| ApiError::unavailable())?;
    Ok(Some(KemKeyPair::from_seed(&seed)))
}

fn recipient_for(space: Space, pair: &KemKeyPair) -> ServerRecipient {
    ServerRecipient {
        space_id: SpaceId(space),
        public: B64(pair.public_key().as_bytes().to_vec()),
    }
}

fn allowed(
    st: &AppState,
    tx: &mut (impl ReadTx + ?Sized),
    space: &Space,
) -> ApiResult<ServerAccess> {
    let source = st.pools.imports.resolve(tx, space)?;
    let binding = adoption::binding(tx, space)?
        .filter(|b| b.pending.is_none() && source.as_ref().is_some_and(|s| b.matches(space, s)))
        .ok_or_else(|| ApiError::invalid("Choose an approved native import."))?;
    let placement = get::<Assignment>(tx, BINDING, space)?;
    let state = get::<State>(tx, STATE, space)?.unwrap_or_default();
    if state.published.is_none()
        || !placement.is_some_and(|a| a.layout == Layout::Native)
        || binding.limit == ServerAccess::Off
    {
        return Err(ApiError::invalid(
            "Wait for publication and allow server sharing in Sync Admin.",
        ));
    }
    Ok(binding.limit)
}

/// The initial offer carries no authority. The owner signs its fingerprint
/// and the role in the ordinary keyring append, checked again below.
pub(crate) async fn prepare(
    st: &AppState,
    principal: Principal,
    space: Space,
) -> ApiResult<ServerRecipient> {
    let ctx = st.clone();
    run_write(st.meta.clone(), move |tx| {
        let a = authorize_space(
            &ctx.chains,
            tx,
            &principal,
            space,
            Need::Owner,
            ctx.now_ms(),
        )?;
        require_primary(&ctx, tx, &principal, a.space.owner)?;
        require_plain(tx, &space, &a)?;
        allowed(&ctx, tx, &space)?;
        if signed(tx, &space)?.is_some() {
            return Err(ApiError::invalid("This import already has a server grant."));
        }
        let pair = if let Some(pair) = key(tx, &space)? {
            pair
        } else {
            let pair = KemKeyPair::generate().map_err(|_| ApiError::unavailable())?;
            tx.put(
                Table::Host,
                &[KEY, &space].concat(),
                pair.seed().expose_secret(),
            )?;
            pair
        };
        Ok(recipient_for(space, &pair))
    })
    .await
}

/// Admins need the same public recipient when rotating an epoch, even
/// during an operator pause. Only the owner can request a pending key.
pub(crate) async fn recipient(
    st: &AppState,
    principal: Principal,
    space: Space,
) -> ApiResult<ServerRecipient> {
    let ctx = st.clone();
    run_read(st.meta.clone(), move |tx| {
        let a = authorize_space(
            &ctx.chains,
            tx,
            &principal,
            space,
            Need::Admin,
            ctx.now_ms(),
        )?;
        require_plain(tx, &space, &a)?;
        if signed(tx, &space)?.is_none() {
            require_primary(&ctx, tx, &principal, a.space.owner)?;
            allowed(&ctx, tx, &space)?;
        }
        let pair = key(tx, &space)?.ok_or_else(ApiError::not_found)?;
        Ok(recipient_for(space, &pair))
    })
    .await
}

pub(crate) fn check(
    st: &AppState,
    tx: &mut (impl ReadTx + ?Sized),
    space: &Space,
    record: &MemberRecord,
    signer: &AccountState,
    device: &DeviceId,
) -> ApiResult<()> {
    let limit = allowed(st, tx, space)?;
    let pair = key(tx, space)?.ok_or_else(ApiError::not_found)?;
    if !signer.is_primary_holder(device)
        || !ServerAccess::for_role(record.role).is_some_and(|a| a <= limit)
        || record.key_id != ids::key_id(pair.public_key().as_bytes())
    {
        return Err(ApiError::invalid(
            "Review the server access limit and recipient on the owner's primary device.",
        ));
    }
    Ok(())
}

/// No raw credential is returned. The wrap only opens on the requesting
/// enrolled personal device. A public link or machine cannot redeem it.
pub(crate) async fn grant(
    st: &AppState,
    principal: Principal,
    space: Space,
) -> ApiResult<ServerGrant> {
    let ctx = st.clone();
    run_read(st.meta.clone(), move |tx| {
        let Principal::Session { session, .. } = &principal else {
            return Err(ApiError::unauthorized());
        };
        let a = authorize_space(&ctx.chains, tx, &principal, space, Need::Read, ctx.now_ms())?;
        let m = a
            .member
            .filter(|m| m.kind == "server")
            .ok_or_else(ApiError::not_found)?;
        let chain = ctx
            .chains
            .load(tx, &session.account_id)?
            .ok_or_else(ApiError::unauthorized)?;
        let device = chain
            .device(&DeviceId(session.device_id))
            .ok_or_else(ApiError::unauthorized)?;
        let pair = key(tx, &space)?.ok_or_else(ApiError::unavailable)?;
        let key_id = ids::key_id(pair.public_key().as_bytes());
        if m.key_id != Some(key_id.0) {
            return Err(ApiError::unavailable());
        }
        let ad = KemWrapAd::ServerShareToDevice {
            space_id: space,
            key_id: key_id.0,
            account_id: session.account_id,
            device_id: session.device_id,
        };
        let wrapped = kem_wrap(&device.dkem_public, pair.seed().expose_secret(), &ad)
            .map_err(|_| ApiError::unavailable())?;
        Ok(ServerGrant {
            key_id,
            wrapped: B64(wrapped),
        })
    })
    .await
}

pub(crate) fn forget(tx: &mut (impl WriteTx + ?Sized), space: &Space) -> Result<(), StoreError> {
    tx.delete(Table::Host, &[KEY, space].concat())
}

pub(super) fn detach(tx: &mut dyn WriteTx, space: &Space) -> Result<(), ControlError> {
    if signed(tx, space)?.is_some() {
        return Err(ControlError::Invalid(
            "Ask the owner to turn off server sharing in Drive before disconnecting.",
        ));
    }
    forget(tx, space)?;
    Ok(())
}
