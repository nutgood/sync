//! Invitations (client.md C-13): creating (C-13.1) with the invite secret (C-13.2),
//! accepting (C-13.3), completing on an admin device (C-13.4) with the safety-number
//! warning and the completion policy, and cancelling (C-13.5).

use fsync_crypto::secret::{InviteSecret, MacKey};
use fsync_crypto::wrap::{kem_unwrap, kem_wrap};
use fsync_proto::api::{InviteAdmin, InviteStatus};
use fsync_proto::codec::{Bytes, Encode, from_slice};
use fsync_proto::ids::{AccountId, InviteId, KeyId, MemberId, SpaceId};
use fsync_proto::invite::{Acceptance, normalize_email};
use fsync_proto::json::{b64_decode, b64_encode};
use fsync_proto::keyring::{
    InviteBody, InviteCreate, KeyringBody, MemberKind, MemberRecord, MemberWrap, Role,
};
use fsync_proto::{Confidentiality, ErrorCode};
use zeroize::Zeroizing;

use crate::api::Auth;
use crate::config::{AutoComplete, INVITE_TTL_MS, NEW_ACCOUNT_WARNING_MS};
use crate::error::{Error, TamperCheck, TamperReport};
use crate::events::{Event, NewAccountWarning};
use crate::host::WriteBatch;
use crate::inner::Inner;
use crate::keyring::change::{Built, Draft, recipient};
use crate::store::{invite_secret_key, table};
use crate::{Invitation, InviteAdminView, ShareOptions};

/// The link of an invitation (C-13.1 step 5): `<origin>/invite/<hex(invite_id)>` and, when
/// self-delivered, `#<B64(I)>` (proto `invite::invite_url` for `https` origins).
pub(crate) fn link(origin: &str, id: &InviteId, secret: Option<&InviteSecret>) -> String {
    let origin = origin.trim_end_matches('/');
    match origin.strip_prefix("https://") {
        Some(host) => fsync_proto::invite::invite_url(host, id, secret),
        None => {
            let mut s = format!("{origin}/invite/{}", id.to_hex());
            if let Some(i) = secret {
                s.push('#');
                s.push_str(&b64_encode(i.expose_secret()));
            }
            s
        }
    }
}

/// Parses a link (or a bare hex ID) into the invitation and the optional secret `I`
/// (C-13.3 step 1).
pub(crate) fn parse(link_or_id: &str) -> Result<(InviteId, Option<InviteSecret>), Error> {
    let t = link_or_id.trim();
    if let Some(i) = InviteId::from_hex(t) {
        return Ok((i, None));
    }
    let bad = || Error::InvalidArgument("not an invitation link".into());
    let (main, frag) = match t.split_once('#') {
        Some((m, f)) => (m, Some(f)),
        None => (t, None),
    };
    let (_, id) = main.rsplit_once("/invite/").ok_or_else(bad)?;
    let id = InviteId::from_hex(id).ok_or_else(bad)?;
    let secret = match frag {
        None | Some("") => None,
        Some(f) => {
            let raw = Zeroizing::new(b64_decode(f).ok_or_else(bad)?);
            Some(InviteSecret::from_slice(&raw).map_err(|_| bad())?)
        }
    };
    Ok((id, secret))
}

// ------------------------------------------------------------------ C-13.1 creating

/// `Space::share` (C-3.8): promotes a non-root node first (C-14.2), then C-13.1.
pub(crate) async fn share(
    inner: &Inner,
    s: SpaceId,
    path: &str,
    opts: ShareOptions,
) -> Result<Invitation, Error> {
    inner.ready_identity()?;
    if path == "/" {
        return create(inner, s, opts).await;
    }
    let space = crate::Space {
        inner: inner.me.upgrade().ok_or(Error::NotFound)?,
        id: s,
    };
    space
        .node(path)
        .await?
        .ok_or(Error::NotFound)?
        .share(opts)
        .await
}

/// Longest invitation lifetime the server accepts (server.md S-9.3.1 `invite`:
/// `expires` in `(now, now + 90 days]`).
pub(crate) const MAX_INVITE_LIFETIME_MS: u64 = 90 * 86_400_000;

/// The server's invite email rule (server.md S-9.3.1): 3..=254 bytes with exactly one `@`.
pub(crate) fn check_invite_email(email: &str) -> Result<(), Error> {
    if !(3..=254).contains(&email.len()) || email.bytes().filter(|b| *b == b'@').count() != 1 {
        return Err(Error::InvalidArgument("invalid email".into()));
    }
    Ok(())
}

/// C-13.1 steps 1–5 on space `s`.
pub(crate) async fn create(
    inner: &Inner,
    s: SpaceId,
    opts: ShareOptions,
) -> Result<Invitation, Error> {
    let id = inner.ready_identity()?;
    if opts.role == Role::Owner {
        return Err(Error::InvalidArgument(
            "invites cannot grant ownership".into(),
        ));
    }
    let email = normalize_email(&opts.to_email).to_string();
    // The server's invite rules (server.md S-9.3.1 `invite`): checked before anything is
    // signed or sent, so a bad input is `InvalidArgument` and not a server rejection.
    check_invite_email(&email)?;
    let lifetime = opts.expires_in_ms.unwrap_or(INVITE_TTL_MS);
    if lifetime == 0 || lifetime > MAX_INVITE_LIFETIME_MS {
        return Err(Error::InvalidArgument(
            "an invitation expires within 90 days".into(),
        ));
    }
    // Step 1.
    let mut b = [0u8; 16];
    fsync_crypto::rng::fill(&mut b).map_err(|_| Error::Rng)?;
    let invite_id = InviteId(b);
    let secret = match opts.delivery {
        crate::Delivery::SelfDelivered => Some(InviteSecret::generate()?),
        crate::Delivery::Instance => None,
    };
    // `expires` is compared with the server's clock (`(now, now + 90 days]`): computed in
    // server time (C-7.2 offset), rounded down to whole seconds and kept above `now`.
    let session = inner.api.sessions.current(&inner.api).await?;
    let server_now = session.server_now(inner.now_ms());
    // A minute of margin at the maximum for the error of the offset estimate.
    let lifetime = lifetime.min(MAX_INVITE_LIFETIME_MS - 60_000);
    let expires_ms = (server_now + lifetime).max(server_now / 1000 * 1000 + 1000);
    // Step 3 comes first: once the entry is sent it may be committed even if no answer
    // arrives, and nothing else can recover the link. A refused invitation leaves an unused
    // row, like a saved share link.
    if let Some(i) = &secret {
        let mut b = WriteBatch::default();
        b.put(
            table::INVITE_SECRET,
            invite_secret_key(&s, &invite_id),
            i.expose_secret().to_vec(),
        );
        inner.db.commit(b).await?;
    }
    // Step 2.
    let k_inv = secret.as_ref().map(|i| i.mac_key());
    crate::keyring::change::run(inner, s, false, async |inner, _| {
        let cell = inner.space_cell(&s).ok_or(Error::NotFound)?;
        let mut d = Draft::of(&cell)?;
        let me = MemberId::from(id.account_id());
        if !cell.view().is_some_and(|v| {
            v.local_member(inner, &me)
                .is_some_and(|m| m.role.is_admin())
        }) {
            return Err(Error::InvalidArgument("only admins invite".into()));
        }
        let wraps = match &k_inv {
            None => None,
            Some(k) => Some(secret_wraps(inner, &d, &s, &invite_id, k).await?),
        };
        d.push(
            inner,
            KeyringBody::Invite(InviteBody::Create(InviteCreate {
                role: opts.role,
                email: email.clone(),
                secret: wraps,
                expires: expires_ms / 1000,
                invite_id,
                with_history: opts.with_history,
            })),
            &id,
        )?;
        Ok(Built {
            drafts: vec![d],
            batches: Vec::new(),
        })
    })
    .await?;
    // Step 4. The invitation exists by now, so a failure must not look like one to repeat.
    if opts.delivery == crate::Delivery::Instance {
        inner
            .api
            .invite_send(&s, &invite_id)
            .await
            .map_err(|e| Error::InviteNotSent {
                space_id: s,
                invite_id,
                cause: Box::new(e),
            })?;
    }
    Ok(Invitation {
        invite_id,
        space_id: s,
        link: link(inner.config.origin(), &invite_id, secret.as_ref()),
    })
}

/// C-13.2: `K_inv` KEM-wrapped to the account key of every person admin and the owner,
/// direct or inherited, at the state before the invite entry, sorted by member; public keys
/// from each admin's verified chain (C-8.3).
async fn secret_wraps(
    inner: &Inner,
    d: &Draft,
    s: &SpaceId,
    invite: &InviteId,
    k: &MacKey,
) -> Result<Vec<MemberWrap>, Error> {
    let mut out = Vec::new();
    for r in d.members() {
        if r.kind != MemberKind::Person || !r.role.is_admin() {
            continue;
        }
        let rc = recipient(&d.state, inner, &r).await?;
        let mut w = MemberWrap {
            key_id: r.key_id,
            member: r.member,
            key_gen: r.key_gen,
            wrapped: Bytes::default(),
        };
        let ad = w.invite_ad(s, invite);
        w.wrapped = Bytes(kem_wrap(&rc.public, k.expose_secret(), &ad)?);
        out.push(w);
    }
    out.sort_by_key(|w| w.member);
    if out.is_empty() {
        return Err(Error::Protocol("a space without admins".into()));
    }
    Ok(out)
}

/// C-13.1 step 4 again, for an instance-delivered invitation that is still pending.
pub(crate) async fn resend(inner: &Inner, s: SpaceId, invite: InviteId) -> Result<(), Error> {
    inner.ready_identity()?;
    let cell = inner.space_cell(&s).ok_or(Error::NotFound)?;
    cell.check_not_faulted()?;
    let find = || {
        cell.view()
            .and_then(|v| v.state.invite_at(v.state.len(), &invite))
    };
    let info = match find() {
        Some(i) => i,
        // Its entry can be committed without this device having read it back.
        None => {
            crate::sync_loop::catch_up(inner, &cell).await?;
            find().ok_or(Error::NotFound)?
        }
    };
    if info.invite.secret.is_some() {
        // The server does not know the secret, and an acceptance without it is refused.
        return Err(Error::InvalidArgument(
            "share the link of this invitation yourself, the server cannot send it".into(),
        ));
    }
    if !info.is_open() {
        return Err(Error::InvalidArgument(
            "the invitation is already cancelled or completed".into(),
        ));
    }
    inner.api.invite_send(&s, &invite).await
}

/// C-13.5: a further `invite` entry with the cancel marker.
pub(crate) async fn cancel(inner: &Inner, s: SpaceId, invite: InviteId) -> Result<(), Error> {
    let id = inner.ready_identity()?;
    crate::keyring::change::run(inner, s, false, async |inner, _| {
        let cell = inner.space_cell(&s).ok_or(Error::NotFound)?;
        let mut d = Draft::of(&cell)?;
        let info = d
            .state
            .invite_at(d.state.len(), &invite)
            .ok_or(Error::NotFound)?;
        if !info.is_open() {
            return Err(Error::InvalidArgument(
                "the invitation is already cancelled or completed".into(),
            ));
        }
        d.push(
            inner,
            KeyringBody::Invite(InviteBody::Cancel { invite_id: invite }),
            &id,
        )?;
        Ok(Built {
            drafts: vec![d],
            batches: Vec::new(),
        })
    })
    .await?;
    let mut b = WriteBatch::default();
    b.delete(table::INVITE_SECRET, invite_secret_key(&s, &invite));
    inner.db.commit(b).await?;
    Ok(())
}

// ------------------------------------------------------------------ C-13.3 accepting

/// `Sync::accept_invite` (C-13.3).
pub(crate) async fn accept(
    inner: &Inner,
    link_or_id: &str,
    key: Option<KeyId>,
) -> Result<SpaceId, Error> {
    // Step 1.
    let (invite, secret) = parse(link_or_id)?;
    // Step 2.
    let public = inner.api.invite_public(&invite).await?;
    let unusable =
        || Error::InvalidArgument(format!("the invitation is {:?}", public.status).to_lowercase());
    // An earlier attempt may have succeeded without its reply arriving. Only the server
    // knows who accepted, so repeat the acceptance.
    let repeat = matches!(
        public.status,
        InviteStatus::Accepted | InviteStatus::Completed
    );
    if !repeat && public.status != InviteStatus::Pending {
        return Err(unusable());
    }
    // Step 3.
    let id = inner.ready_identity()?;
    // Step 4.
    let mine = inner
        .api
        .my_invites()
        .await?
        .into_iter()
        .find(|m| m.invite_id == invite)
        .ok_or(Error::NotFound)?;
    let s = mine.space_id;
    // Step 5: the chosen key, else for a plaintext space the key every plaintext sign-in of
    // the account holds, else the primary if held, else this device's own key.
    let chain = crate::account::onboard::own_chain(inner).await?;
    let held = |k: &KeyId| {
        chain.holds_key(&id.device_id(), k)
            && chain
                .current_generation(k)
                .is_some_and(|g| id.akey(k, g.generation).is_some())
    };
    let account_key_id = match key {
        Some(k) if held(&k) => k,
        Some(_) => {
            return Err(Error::InvalidArgument(
                "this device does not hold that account key".into(),
            ));
        }
        None => {
            let p = chain.primary_key_id();
            // The server states the profile. If it lies, the admin device refuses the key
            // under the signed genesis before wrapping anything to it.
            let clear = mine.confidentiality == Some(Confidentiality::Plaintext);
            let shared = chain
                .keys()
                .find(|k| clear && k.plaintext_only() && held(&k.key_id))
                .map(|k| k.key_id);
            if let Some(k) = shared {
                k
            } else if held(&p) {
                p
            } else {
                chain
                    .keys()
                    // Never the plaintext key where the space is, or may be, encrypted.
                    .filter(|k| !k.plaintext_only())
                    .map(|k| k.key_id)
                    .find(|k| held(k))
                    .ok_or(Error::KeyUnavailable)?
            }
        }
    };
    // Step 6.
    let acc = build_acceptance(
        &id,
        invite,
        s,
        account_key_id,
        secret.as_ref().map(|i| i.mac_key()),
    )?;
    let idem = crate::retry::idempotency_key()?;
    match inner.api.invite_accept(&invite, acc.to_cbor(), idem).await {
        Err(Error::Server {
            code: ErrorCode::InviteUsed,
            ..
        }) if repeat => return Err(unusable()),
        Err(Error::Server { problem, .. }) if problem.kind() == Some("already_member") => {
            return Err(Error::InvalidArgument(
                "this account already has access, an administrator can change its role".into(),
            ));
        }
        result => result?,
    }
    // Step 7: follow the space once listed.
    inner.wake(crate::inner::Wake::Refresh);
    Ok(s)
}

/// An `Acceptance` (C-13.3 step 6): `mac` first (over `mac_input()`), then `sig` with
/// proto's `Acceptance::sign`, which covers `mac`.
pub(crate) fn build_acceptance(
    id: &crate::inner::Identity,
    invite: InviteId,
    s: SpaceId,
    account_key_id: KeyId,
    k_inv: Option<MacKey>,
) -> Result<Acceptance, Error> {
    let mut acc = Acceptance {
        mac: None,
        sig: Bytes::default(),
        suite: 1,
        space_id: s,
        device_id: id.device_id(),
        invite_id: invite,
        account_id: id.account_id(),
        account_key_id,
    };
    if let Some(k) = k_inv {
        acc.mac = Some(fsync_crypto::invite::acceptance_mac(&k, &acc.mac_input()));
    }
    acc.sign(&id.creds.keys.sig)?;
    Ok(acc)
}

// ------------------------------------------------------------------ C-13.4 completing

/// What steps 1–4 established about an accepted invitation.
struct Checked {
    record: MemberRecord,
    with_history: bool,
    mac_verified: bool,
    has_secret: bool,
    warning: Option<NewAccountWarning>,
}

/// Why an accepted invitation is not completed here.
enum NotHere {
    /// No `K_inv` wrap for this device (C-13.4 step 3): leave it, no event.
    NoKey,
    /// A failed check: leave it (with the event already emitted).
    Failed(Error),
}

/// `K_inv` from the invite's `secret` wraps, if this device holds a wrapped key.
fn unwrap_k_inv(
    id: &crate::inner::Identity,
    s: &SpaceId,
    invite: &InviteId,
    wraps: &[MemberWrap],
) -> Option<MacKey> {
    let me = MemberId::from(id.account_id());
    let w = wraps.iter().find(|w| w.member == me)?;
    let kp = id.akey(&w.key_id, w.key_gen)?;
    let k = kem_unwrap(&kp, &w.wrapped, &w.invite_ad(s, invite)).ok()?;
    MacKey::from_slice(&k[..]).ok()
}

fn substitution(inner: &Inner, s: &SpaceId, why: &str) -> NotHere {
    let rep = TamperReport::space(*s, TamperCheck::ServerResponse, why);
    inner.emit(Event::Tamper {
        space: Some(*s),
        report: rep.clone(),
    });
    NotHere::Failed(Error::Tamper(rep))
}

/// C-13.4 steps 1–4 for one listed invitation.
async fn check(
    inner: &Inner,
    s: &SpaceId,
    it: &InviteAdmin,
) -> Result<Result<Checked, NotHere>, Error> {
    let id = inner.ready_identity()?;
    let cell = inner.space_cell(s).ok_or(Error::NotFound)?;
    let view = cell.view().ok_or(Error::KeyUnavailable)?;
    let Some(ai) = &it.acceptance else {
        return Ok(Err(NotHere::Failed(Error::InvalidArgument(
            "the invitation has not been accepted".into(),
        ))));
    };
    // Step 1.
    let raw = ai.raw.0.clone();
    let acc: Acceptance = match from_slice(&raw) {
        Ok(a) => a,
        Err(_) => return Ok(Err(substitution(inner, s, "undecodable acceptance"))),
    };
    if acc.account_id != ai.account_id
        || acc.account_key_id != ai.account_key_id
        || acc.space_id != *s
        || acc.invite_id != it.invite_id
    {
        return Ok(Err(substitution(
            inner,
            s,
            "acceptance does not match its listing",
        )));
    }
    let Some(info) = view.state.invite_at(view.state.len(), &it.invite_id) else {
        return Ok(Err(NotHere::Failed(Error::NotFound)));
    };
    if !info.is_open() {
        return Ok(Err(NotHere::Failed(Error::InvalidArgument(
            "the invitation is cancelled or completed".into(),
        ))));
    }
    if info.invite.expires.saturating_mul(1000) <= inner.now_ms() {
        return Ok(Err(NotHere::Failed(Error::InvalidArgument(
            "the invitation expired".into(),
        ))));
    }
    // Step 2: fetch and pin the invitee's chain (C-6.2: resumes from any pin with the
    // rollback/fork checks), so a device enrolled or key rotated since an earlier pin is
    // seen; then a current device holding the key, and the signature.
    let chain = crate::account::chain::fetch_chain(inner, &acc.account_id, Auth::Session).await?;
    let signed = chain
        .device(&acc.device_id)
        .is_some_and(|d| acc.verify(&d.dsig_public).is_ok())
        && chain.device_held_key(&acc.device_id, &acc.account_key_id, 0);
    if !signed {
        return Ok(Err(substitution(
            inner,
            s,
            "acceptance signature or device not valid",
        )));
    }
    if view.state.confidentiality() == Confidentiality::E2ee
        && chain
            .key(&acc.account_key_id)
            .is_some_and(|k| k.plaintext_only())
    {
        return Ok(Err(substitution(
            inner,
            s,
            "acceptance names a plaintext key for an encrypted space",
        )));
    }
    // A genuine acceptance outlived by its device: the invitee removed the device before
    // this one could complete it. Never completed, since a removed device may be in other
    // hands, but no sign of tampering either.
    if !chain.holds_key(&acc.device_id, &acc.account_key_id) {
        return Ok(Err(NotHere::Failed(Error::InvalidArgument(
            "the device that accepted was removed; the invitee needs to accept again".into(),
        ))));
    }
    // Step 3.
    let has_secret = info.invite.secret.is_some();
    let mut mac_verified = false;
    if let Some(wraps) = &info.invite.secret {
        let Some(k) = unwrap_k_inv(&id, s, &it.invite_id, wraps) else {
            return Ok(Err(NotHere::NoKey));
        };
        let ok = acc.mac.is_some_and(|m| {
            fsync_crypto::invite::verify_acceptance_mac(&k, &acc.mac_input(), &m).is_ok()
        });
        if !ok {
            return Ok(Err(substitution(
                inner,
                s,
                "acceptance MAC missing or wrong (possible substitution)",
            )));
        }
        mac_verified = true;
    }
    // Step 4: spec 7.4 accepted risk.
    let now = inner.now_ms();
    let created = ai.account_created_at.0.saturating_mul(1000);
    let reset = ai.account_reset_at.map(|t| t.0.saturating_mul(1000));
    let recent = |t: u64| now.saturating_sub(t) < NEW_ACCOUNT_WARNING_MS;
    let warning = (recent(created) || reset.is_some_and(recent)).then(|| NewAccountWarning {
        safety_number: crate::safety_number(&id.account_id(), &acc.account_id),
        account_created_ms: created,
        account_reset_ms: reset,
    });
    let g = chain
        .current_generation(&acc.account_key_id)
        .ok_or_else(|| Error::Protocol("accepted key not in the chain".into()))?;
    let record = MemberRecord {
        kind: MemberKind::Person,
        link: None,
        role: info.invite.role,
        key_id: acc.account_key_id,
        member: MemberId::from(acc.account_id),
        expires: None,
        key_gen: g.generation,
        chain_len: chain.len(),
        inherited: false,
        byte_limit: None,
        first_epoch: 0,
        checkpointer: info.invite.role.is_admin(),
    };
    Ok(Ok(Checked {
        record,
        with_history: info.invite.with_history,
        mac_verified,
        has_secret,
        warning,
    }))
}

async fn checked_acceptance(inner: &Inner, s: SpaceId, invite: InviteId) -> Result<Checked, Error> {
    let cell = inner.space_cell(&s).ok_or(Error::NotFound)?;
    crate::sync_loop::catch_up(inner, &cell).await?;
    let list = inner.api.invites_admin(&s).await?;
    let it = list
        .into_iter()
        .find(|i| i.invite_id == invite)
        .ok_or(Error::NotFound)?;
    if it.status != InviteStatus::Accepted {
        return Err(Error::InvalidArgument(format!(
            "the invitation is {:?}",
            it.status
        )));
    }
    match check(inner, &s, &it).await? {
        Err(NotHere::NoKey) => Err(Error::KeyUnavailable),
        Err(NotHere::Failed(e)) => Err(e),
        Ok(c) => Ok(c),
    }
}

pub(crate) async fn recipient_account(
    inner: &Inner,
    s: SpaceId,
    invite: InviteId,
) -> Result<AccountId, Error> {
    Ok(AccountId::from(
        checked_acceptance(inner, s, invite).await?.record.member,
    ))
}

/// `Space::complete_invite` (C-13.4): `confirm = true` completes after the host showed the
/// safety number, except that a secret-bearing invite needs a verified MAC (no override).
pub(crate) async fn complete(
    inner: &Inner,
    s: SpaceId,
    invite: InviteId,
    confirm: bool,
    expected: Option<AccountId>,
) -> Result<(), Error> {
    let c = checked_acceptance(inner, s, invite).await?;
    if expected.is_some_and(|account| account != AccountId::from(c.record.member)) {
        return Err(Error::InvalidArgument("invite recipient changed".into()));
    }
    if !confirm && !auto(inner, &c) {
        inner.emit(Event::InviteAwaitingConfirmation {
            space: s,
            invite,
            warning: c.warning,
        });
        return Ok(());
    }
    finish(inner, s, invite, c, crate::checkpoint::Mode::Foreground).await
}

/// C-13.4 step 5: whether the policy completes without confirmation.
fn auto(inner: &Inner, c: &Checked) -> bool {
    match inner.config.policy.auto_complete_invites {
        AutoComplete::VerifiedOnly => c.mac_verified && c.warning.is_none(),
        AutoComplete::Always => c.warning.is_none() && (!c.has_secret || c.mac_verified),
        AutoComplete::Never => false,
    }
}

/// Step 6: apply the signed grant to this space and its descendants.
/// In the background, a deferred invitation stays accepted. Recheck its
/// status and the policy on the next tick.
async fn finish(
    inner: &Inner,
    s: SpaceId,
    invite: InviteId,
    c: Checked,
    mode: crate::checkpoint::Mode,
) -> Result<(), Error> {
    crate::membership::add_member_checked(
        inner,
        s,
        c.record,
        c.with_history,
        Some(invite),
        mode,
        |_| Ok(()),
    )
    .await
    .map(|_| ())
}

/// Every accepted invitation of the spaces this account administers (C-13.4 triggers:
/// `NOTIFY invite_accepted`, the space-list refresh): completed per policy, else
/// `InviteAwaitingConfirmation` once per invitation.
pub(crate) async fn complete_pending(inner: &Inner) -> Result<(), Error> {
    poll_invites(inner, Poll::All).await
}

/// Between full refreshes, retry invitations that may still need our signature.
/// A notification or a space-list refresh always checks the server, even if the
/// local keyring has not caught up with another administrator's invitation.
pub(crate) async fn retry_pending(inner: &Inner) -> Result<(), Error> {
    poll_invites(inner, Poll::KnownOpen).await
}

enum Poll {
    All,
    KnownOpen,
}

async fn poll_invites(inner: &Inner, poll: Poll) -> Result<(), Error> {
    let Ok(id) = inner.ready_identity() else {
        return Ok(());
    };
    let me = MemberId::from(id.account_id());
    let cells: Vec<_> = inner.spaces.borrow().values().cloned().collect();
    for cell in cells {
        if cell.is_faulted() || !cell.rec.borrow().followed {
            continue;
        }
        let needs_check = cell.view().is_some_and(|v| {
            v.local_member(inner, &me)
                .is_some_and(|m| m.role.is_admin())
                && match poll {
                    Poll::All => true,
                    Poll::KnownOpen => {
                        let now = inner.now_ms();
                        v.state
                            .open_invites()
                            .any(|info| info.invite.expires.saturating_mul(1000) > now)
                    }
                }
        });
        if !needs_check {
            continue;
        }
        let list = match inner.api.invites_admin(&cell.id).await {
            Ok(l) => l,
            Err(Error::Store(e)) => return Err(Error::Store(e)),
            Err(_) => continue,
        };
        // C-13.4 step 1 needs the invite entry in the verified keyring: a notification can
        // overtake this device's own verification of the entry it just appended.
        let unknown = list.iter().any(|it| {
            it.status == InviteStatus::Accepted
                && cell
                    .view()
                    .is_none_or(|v| v.state.invite_at(v.state.len(), &it.invite_id).is_none())
        });
        if unknown && let Err(Error::Store(e)) = crate::sync_loop::catch_up(inner, &cell).await {
            return Err(Error::Store(e));
        }
        for it in list {
            let key = (cell.id, it.invite_id);
            if it.status != InviteStatus::Accepted {
                // An invitation open again after its device was removed is reported anew
                // once it has another acceptance.
                inner.awaiting.borrow_mut().remove(&key);
                continue;
            }
            match check(inner, &cell.id, &it).await {
                Ok(Ok(c)) => {
                    if auto(inner, &c) {
                        if let Err(Error::Store(e)) = finish(
                            inner,
                            cell.id,
                            it.invite_id,
                            c,
                            crate::checkpoint::Mode::Background,
                        )
                        .await
                        {
                            return Err(Error::Store(e));
                        }
                    } else if inner.awaiting.borrow_mut().insert(key) {
                        inner.emit(Event::InviteAwaitingConfirmation {
                            space: cell.id,
                            invite: it.invite_id,
                            warning: c.warning,
                        });
                    }
                }
                Ok(Err(_)) => {}
                Err(Error::Store(e)) => return Err(Error::Store(e)),
                Err(_) => {}
            }
        }
    }
    Ok(())
}

/// `Space::invites` (C-3.5): the admin list with `completable_here` (C-23.7: this device
/// holds a wrap of `K_inv`, or the invite is instance-delivered).
pub(crate) async fn admin_views(inner: &Inner, s: SpaceId) -> Result<Vec<InviteAdminView>, Error> {
    let id = inner.ready_identity()?;
    let cell = inner.space_cell(&s).ok_or(Error::NotFound)?;
    cell.check_not_faulted()?;
    let list = inner.api.invites_admin(&s).await?;
    // The listing supplies acceptance status. Only a signed creation entry
    // can tell the admin which account, permission and history they will
    // actually grant. Catch up if another device created the invitation.
    let mut view = cell.view();
    if list.iter().any(|i| {
        view.as_ref()
            .is_none_or(|v| v.state.invite_at(v.state.len(), &i.invite_id).is_none())
    }) {
        crate::sync_loop::catch_up(inner, &cell).await?;
        view = cell.view();
    }
    Ok(list
        .into_iter()
        .filter_map(|i| {
            let info = view
                .as_ref()
                .and_then(|v| v.state.invite_at(v.state.len(), &i.invite_id))?;
            let completable_here = match &info.invite.secret {
                Some(w) => unwrap_k_inv(&id, &s, &i.invite_id, w).is_some(),
                None => true,
            };
            let status = if info.completed_n.is_some() {
                InviteStatus::Completed
            } else if info.cancelled_n.is_some() {
                InviteStatus::Cancelled
            } else {
                i.status
            };
            Some(InviteAdminView {
                invite_id: i.invite_id,
                email: info.invite.email,
                role: info.invite.role,
                with_history: info.invite.with_history,
                self_delivered: info.invite.secret.is_some(),
                status: serde_json::to_value(status)
                    .ok()
                    .and_then(|v| v.as_str().map(str::to_string))
                    .unwrap_or_default(),
                completable_here,
            })
        })
        .collect())
}

/// The stored secret `I` of an invitation this device created (C-13.1 step 3), to show the
/// link again.
pub(crate) async fn stored_link(
    inner: &Inner,
    s: SpaceId,
    invite: InviteId,
) -> Result<Option<String>, Error> {
    let Some(v) = inner
        .db
        .get(table::INVITE_SECRET, &invite_secret_key(&s, &invite))
        .await?
    else {
        return Ok(None);
    };
    let i = InviteSecret::from_slice(&v)?;
    Ok(Some(link(inner.config.origin(), &invite, Some(&i))))
}

#[cfg(test)]
pub(crate) mod tests;
