//! Invitations (server.md S-9.9, S-10.7; spec 7.4).
//!
//! Invitations are created and cancelled by `invite` keyring entries and completed by
//! `member` entries (`domain::keyring`); these calls deliver the link by email, show it,
//! carry the invitee's acceptance to admin devices, and list invitations.

use fsync_proto::ErrorCode;
use fsync_proto::api::{
    AcceptanceInfo, InviteAdmin, InvitePublic, InviteStatus, MyInvite, Page, Role,
};
use fsync_proto::ids::{AccountId, DeviceId, InviteId, KeyId, SpaceId};
use fsync_proto::invite::Acceptance;

use crate::auth::{Principal, SessionCtx};
use crate::clock::Ms;
use crate::domain::keyring::{accounts_with_email, email_lc};
use crate::domain::state::{Need, authorize_space, wire_time};
use crate::domain::usage;
use crate::error::{ApiError, ApiResult};
use crate::http::Pagination;
use crate::hub::NotifyKind;
use crate::mail::messages;
use crate::ratelimit::{invite_day_rate, invite_minute_rate};
use crate::state::{AppState, Effect};
use crate::store::tables::{self, AcceptanceRec, AccountStatus, InviteRow};
use crate::store::{Dir, KeyRange, ReadTx, StoreError, run_read};

/// The status of an invite at `now` (S-9.9: pending/accepted past expiry read as
/// `expired`; the stored status is not changed).
pub fn status_at(row: &InviteRow, now: Ms) -> InviteStatus {
    let s = match row.status.as_str() {
        "accepted" => InviteStatus::Accepted,
        "completed" => InviteStatus::Completed,
        "cancelled" => InviteStatus::Cancelled,
        _ => InviteStatus::Pending,
    };
    if matches!(s, InviteStatus::Pending | InviteStatus::Accepted) && row.expires_ms <= now {
        InviteStatus::Expired
    } else {
        s
    }
}

/// Returns an accepted invite to `pending` when its acceptance can never be completed: the
/// device that signed it was removed or lost the key it named, or the account was reset,
/// which leaves its chain as it was. The invitee has to be able to accept again. An operator
/// hold ends, so it keeps the acceptance. The stored row keeps the old one until then.
fn reopen_stale(
    state: &AppState,
    tx: &mut (impl ReadTx + ?Sized),
    mut row: InviteRow,
) -> ApiResult<InviteRow> {
    if row.status != "accepted" {
        return Ok(row);
    }
    let Some(a) = &row.acceptance else {
        return Ok(row);
    };
    let acc: Acceptance = fsync_proto::from_slice(&a.raw)
        .map_err(|e| ApiError::internal(format!("stored acceptance: {e}")))?;
    let reset = tables::account::T
        .get(tx, &tables::account::key(&a.account_id))?
        .is_some_and(|x| x.status == AccountStatus::Reset);
    let usable = !reset
        && state
            .chains
            .load(tx, &a.account_id)?
            .is_none_or(|c| c.holds_key(&acc.device_id, &acc.account_key_id));
    if !usable {
        row.status = "pending".into();
        row.acceptance = None;
    }
    Ok(row)
}

/// S-10.7.1 / S-10.7.3 step 1: the stored status decides first (`cancelled`, `accepted`,
/// `completed` → `invite_used`), the expiry second (`invite_expired`). Unlike
/// [`status_at`] (listing), an accepted invite past its expiry is still `invite_used`.
fn check_usable(row: &InviteRow, now: Ms) -> ApiResult<()> {
    match row.status.as_str() {
        "cancelled" | "accepted" | "completed" => Err(ApiError::new(ErrorCode::InviteUsed)),
        _ if row.expires_ms <= now => Err(ApiError::new(ErrorCode::InviteExpired)),
        _ => Ok(()),
    }
}

/// Whether `body` repeats the acceptance `row` already holds, so that a caller who lost the
/// first reply learns that it worked. Only the account that accepted can tell, and only while
/// the acceptance still leads, or led, to its membership. The signature may differ because
/// signing is randomized. Another device, key or link secret is another acceptance.
fn repeats(
    state: &AppState,
    tx: &mut (impl ReadTx + ?Sized),
    s: &SessionCtx,
    row: &InviteRow,
    body: &[u8],
    now: Ms,
) -> ApiResult<bool> {
    let Some(held) = row
        .acceptance
        .as_ref()
        .filter(|a| a.account_id == s.account_id)
    else {
        return Ok(false);
    };
    let current = match status_at(row, now) {
        InviteStatus::Accepted => true,
        InviteStatus::Completed => is_member(tx, &row.space_id, &s.account_id)?,
        _ => false,
    };
    if !current || !invited(s, row) {
        return Ok(false);
    }
    let Ok(acc) = fsync_proto::from_slice::<Acceptance>(body) else {
        return Ok(false);
    };
    let first: Acceptance = fsync_proto::from_slice(&held.raw)
        .map_err(|e| ApiError::internal(format!("stored acceptance: {e}")))?;
    Ok(acc.signed_body() == first.signed_body()
        && state.chains.load(tx, &s.account_id)?.is_some_and(|c| {
            c.device(&acc.device_id)
                .is_some_and(|d| acc.verify(&d.dsig_public).is_ok())
        }))
}

/// The verified email of the session equals the invited address (S-9.9).
fn invited(s: &SessionCtx, row: &InviteRow) -> bool {
    s.email
        .as_deref()
        .is_some_and(|e| email_lc(e) == row.email_lc)
}

fn is_member(
    tx: &mut (impl ReadTx + ?Sized),
    space: &[u8; 16],
    account: &[u8; 32],
) -> Result<bool, StoreError> {
    tables::member::T.exists(tx, &tables::member::key(space, account))
}

/// The delivery link `{public_url}/invite/{invite_id hex}` (S-9.9).
pub fn invite_link(public_url: &str, invite: &[u8; 16]) -> String {
    format!("{public_url}/invite/{}", hex::encode(invite))
}

fn role_of(row: &InviteRow) -> Role {
    Role::parse(&row.role).unwrap_or(Role::Reader)
}

/// The verified manifest's display name of `ns`, if any.
fn namespace_name(
    state: &AppState,
    tx: &mut (impl ReadTx + ?Sized),
    ns: &str,
    now: Ms,
) -> Result<Option<String>, StoreError> {
    let p = usage::policy(&state.metering, tx, ns, now)?;
    Ok(if p.verified {
        p.manifest.map(|m| m.manifest.name)
    } else {
        None
    })
}

/// The invite and its active space (`not_found` otherwise; S-10.7.2).
fn load_invite(
    state: &AppState,
    tx: &mut (impl ReadTx + ?Sized),
    invite: &[u8; 16],
) -> ApiResult<(InviteRow, tables::SpaceRow)> {
    let row = tables::invite::T
        .get(tx, &tables::invite::key(invite))?
        .ok_or_else(ApiError::not_found)?;
    let space = tables::space::T
        .get(tx, &tables::space::key(&row.space_id))?
        .filter(|s| s.status == "active")
        .ok_or_else(ApiError::not_found)?;
    Ok((reopen_stale(state, tx, row)?, space))
}

fn inviter_email(tx: &mut (impl ReadTx + ?Sized), row: &InviteRow) -> Result<String, StoreError> {
    Ok(tables::account::T
        .get(tx, &tables::account::key(&row.inviter))?
        .map(|a| a.email)
        .unwrap_or_default())
}

fn public_view(
    state: &AppState,
    tx: &mut (impl ReadTx + ?Sized),
    id: &[u8; 16],
    row: &InviteRow,
    space: &tables::SpaceRow,
    now: Ms,
) -> ApiResult<InvitePublic> {
    Ok(InvitePublic {
        invite_id: InviteId(*id),
        namespace: space.namespace.clone(),
        namespace_name: namespace_name(state, tx, &space.namespace, now)?,
        inviter_email: inviter_email(tx, row)?,
        role: role_of(row),
        expires_at: wire_time(row.expires_ms),
        status: status_at(row, now),
    })
}

/// `GET /v1/invites/{invite_id}` (S-10.7.2): Public.
pub async fn get(state: &AppState, invite: [u8; 16]) -> ApiResult<InvitePublic> {
    let st = state.clone();
    run_read(state.meta.clone(), move |tx| {
        let now = st.now_ms();
        let (row, space) = load_invite(&st, tx, &invite)?;
        public_view(&st, tx, &invite, &row, &space, now)
    })
    .await
}

/// `POST /v1/spaces/{space_id}/invites/{invite_id}/send` (S-10.7.1; spec 7.4 step 2).
pub async fn send(
    state: &AppState,
    p: &Principal,
    space: [u8; 16],
    invite: [u8; 16],
) -> ApiResult<()> {
    let st = state.clone();
    let p = p.clone();
    // Validation in a read transaction first, so the per-invite rate limit is only
    // charged for sends that would be performed.
    let st2 = st.clone();
    let p2 = p.clone();
    run_read(state.meta.clone(), move |tx| {
        let now = st2.now_ms();
        check_send(&st2, tx, &p2, space, invite, now).map(|_| ())
    })
    .await?;
    let key = format!("inv:{}", hex::encode(invite));
    state
        .limits()
        .check_many(&[
            (&format!("{key}:m"), invite_minute_rate()),
            (&format!("{key}:d"), invite_day_rate()),
        ])
        .await?;
    let receipt = crate::idempotency::receipt();
    state
        .write_effects(move |tx| {
            let now = st.now_ms();
            let (mut row, sp) = check_send(&st, tx, &p, space, invite, now)?;
            row.sent_count = row.sent_count.saturating_add(1);
            row.last_sent_ms = Some(now);
            tables::invite::T.put(tx, &tables::invite::key(&invite), &row)?;
            let inviter = inviter_email(tx, &row)?;
            let name = namespace_name(&st, tx, &sp.namespace, now)?.unwrap_or(sp.namespace.clone());
            let mut fx = vec![Effect::Mail(messages::invitation(
                &row.email,
                &inviter,
                &name,
                &invite_link(&st.cfg.public_url, &invite),
            ))];
            for a in accounts_with_email(tx, &row.email_lc)? {
                fx.push(Effect::notify(
                    a,
                    NotifyKind::InviteReceived,
                    hex::encode(invite),
                ));
            }
            receipt.empty(tx, 202)?;
            Ok::<_, ApiError>(((), fx))
        })
        .await
}

fn check_send(
    state: &AppState,
    tx: &mut (impl ReadTx + ?Sized),
    p: &Principal,
    space: [u8; 16],
    invite: [u8; 16],
    now: Ms,
) -> ApiResult<(InviteRow, tables::SpaceRow)> {
    let a = authorize_space(&state.chains, tx, p, space, Need::Admin, now)?;
    let row = tables::invite::T
        .get(tx, &tables::invite::key(&invite))?
        .filter(|r| r.space_id == space)
        .ok_or_else(ApiError::not_found)?;
    let row = reopen_stale(state, tx, row)?;
    check_usable(&row, now)?;
    Ok((row, a.space))
}

/// `POST /v1/invites/{invite_id}/accept` (S-10.7.3; spec 7.4 step 3).
pub async fn accept(
    state: &AppState,
    session: &SessionCtx,
    invite: [u8; 16],
    body: Vec<u8>,
) -> ApiResult<()> {
    let st = state.clone();
    let s = session.clone();
    let receipt = crate::idempotency::receipt();
    state
        .write_effects(move |tx| {
            let now = st.now_ms();
            // 1.
            let (mut row, space) = load_invite(&st, tx, &invite)?;
            if let Err(used) = check_usable(&row, now) {
                if repeats(&st, tx, &s, &row, &body, now)? {
                    receipt.empty(tx, 202)?;
                    return Ok(((), Vec::new()));
                }
                return Err(used);
            }
            // 2. The verified email of the session equals the invited address.
            if !invited(&s, &row) {
                return Err(ApiError::new(ErrorCode::InviteEmailMismatch));
            }
            // 3.
            let acc: Acceptance = fsync_proto::from_slice(&body)
                .map_err(|d| ApiError::invalid(format!("acceptance: {d}")))?;
            if acc.invite_id != InviteId(invite)
                || acc.space_id != SpaceId(row.space_id)
                || acc.account_id != AccountId(s.account_id)
            {
                return Err(ApiError::invalid(
                    "the acceptance names another invite, space or account",
                ));
            }
            // 4.
            let chain = st
                .chains
                .load(tx, &s.account_id)?
                .ok_or_else(ApiError::unauthorized)?;
            let dev: DeviceId = acc.device_id;
            let key: KeyId = acc.account_key_id;
            if !chain.device_current(&dev)
                || !chain.holds_key(&dev, &key)
                || (space.confidentiality == fsync_proto::Confidentiality::E2ee
                    && chain.key(&key).is_some_and(|k| k.plaintext_only()))
            {
                return Err(ApiError::new(ErrorCode::KeyNotHeld));
            }
            let pk = chain
                .device(&dev)
                .map(|d| d.dsig_public.clone())
                .ok_or_else(|| ApiError::new(ErrorCode::KeyNotHeld))?;
            if acc.verify(&pk).is_err() {
                return Err(ApiError::unauthorized().detail("bad acceptance signature"));
            }
            if acc.suite < space.min_suite {
                return Err(ApiError::new(ErrorCode::SuiteRejected));
            }
            // No admin device could complete it: a member is changed, not added.
            if is_member(tx, &row.space_id, &s.account_id)? {
                return Err(
                    ApiError::invalid("this account is already a member of the space")
                        .kind("already_member"),
                );
            }
            // 5.
            row.status = "accepted".into();
            row.acceptance = Some(AcceptanceRec {
                raw: body.clone(),
                account_id: s.account_id,
                account_key_id: key.0,
                accepted_ms: now,
            });
            tables::invite::T.put(tx, &tables::invite::key(&invite), &row)?;
            let mut fx = Vec::new();
            for (subject, m) in members(tx, &row.space_id)? {
                let admin = subject == space.owner || m.role == "admin" || m.role == "owner";
                if admin && m.kind == "person" {
                    fx.push(Effect::notify(
                        subject,
                        NotifyKind::InviteAccepted,
                        hex::encode(invite),
                    ));
                }
            }
            receipt.empty(tx, 202)?;
            Ok::<_, ApiError>(((), fx))
        })
        .await
}

fn members(
    tx: &mut (impl ReadTx + ?Sized),
    space: &[u8; 16],
) -> Result<Vec<([u8; 32], tables::MemberRow)>, StoreError> {
    let prefix = tables::member::prefix1(space);
    let mut out = Vec::new();
    let mut after: Option<Vec<u8>> = None;
    loop {
        let mut buf = Vec::new();
        let mut r = KeyRange::prefix(&prefix, &mut buf);
        if let Some(a) = &after {
            r = r.with_start(std::ops::Bound::Excluded(a.as_slice()));
        }
        let rows = tables::member::T.scan(tx, r, 1000, Dir::Asc)?;
        for (k, m) in &rows {
            out.push((tables::member::decode_key(k)?.subject_id, m.clone()));
        }
        if rows.len() < 1000 {
            return Ok(out);
        }
        after = rows.last().map(|(k, _)| k.clone());
    }
}

/// Invite ids under `prefix` of an index whose last component is the invite id, after the
/// cursor, at most `limit + 1`.
fn invite_ids(
    tx: &mut (impl ReadTx + ?Sized),
    t: tables::MapTable<tables::Empty>,
    prefix: &[u8],
    after: Option<[u8; 16]>,
    limit: usize,
) -> Result<Vec<[u8; 16]>, StoreError> {
    let mut buf = Vec::new();
    let mut r = KeyRange::prefix(prefix, &mut buf);
    let start: Option<Vec<u8>> = after.map(|a| [prefix, &a[..]].concat());
    if let Some(s) = &start {
        r = r.with_start(std::ops::Bound::Excluded(s.as_slice()));
    }
    let keys = t.scan_keys(tx, r, limit + 1, Dir::Asc)?;
    Ok(keys
        .iter()
        .filter_map(|k| k.get(k.len().saturating_sub(16)..))
        .filter_map(|s| <[u8; 16]>::try_from(s).ok())
        .collect())
}

fn parse_after(p: &Pagination) -> ApiResult<Option<[u8; 16]>> {
    p.after
        .as_deref()
        .map(|a| crate::http::parse_hex::<16>(a, "after"))
        .transpose()
}

/// `GET /v1/spaces/{space_id}/invites` (S-10.7.4): admin; `Page<InviteAdmin>` by id.
pub async fn list_space(
    state: &AppState,
    p: &Principal,
    space: [u8; 16],
    page: Pagination,
) -> ApiResult<Page<InviteAdmin>> {
    let after = parse_after(&page)?;
    let st = state.clone();
    let p = p.clone();
    let limit = page.limit;
    let rows = run_read(state.meta.clone(), move |tx| {
        let now = st.now_ms();
        authorize_space(&st.chains, tx, &p, space, Need::Admin, now)?;
        let ids = invite_ids(
            tx,
            tables::invite_by_space::T,
            &tables::invite_by_space::prefix1(&space),
            after,
            limit,
        )?;
        let mut out = Vec::with_capacity(ids.len());
        for id in ids {
            let Some(row) = tables::invite::T.get(tx, &tables::invite::key(&id))? else {
                continue;
            };
            let row = reopen_stale(&st, tx, row)?;
            let acceptance = match &row.acceptance {
                Some(a) => {
                    let acct = tables::account::T.get(tx, &tables::account::key(&a.account_id))?;
                    Some(AcceptanceInfo {
                        account_id: AccountId(a.account_id),
                        account_key_id: KeyId(a.account_key_id),
                        accepted_at: wire_time(a.accepted_ms),
                        account_created_at: wire_time(acct.as_ref().map_or(0, |x| x.created_ms)),
                        account_reset_at: acct
                            .as_ref()
                            .and_then(|x| x.prior_reset_ms)
                            .map(wire_time),
                        raw: fsync_proto::json::B64(a.raw.clone()),
                    })
                }
                None => None,
            };
            out.push((
                hex::encode(id),
                InviteAdmin {
                    invite_id: InviteId(id),
                    email: row.email.clone(),
                    role: role_of(&row),
                    with_history: row.with_history,
                    expires_at: wire_time(row.expires_ms),
                    status: status_at(&row, now),
                    acceptance,
                },
            ));
        }
        Ok::<_, ApiError>(out)
    })
    .await?;
    Ok(page.page(rows))
}

/// `GET /v1/me/invites` (S-10.7.5): invites addressed to the session's verified email in
/// active spaces, all statuses, by id.
pub async fn list_mine(
    state: &AppState,
    session: &SessionCtx,
    page: Pagination,
) -> ApiResult<Page<MyInvite>> {
    let after = parse_after(&page)?;
    let Some(email) = session.email.as_deref().map(email_lc) else {
        return Ok(Page {
            items: Vec::new(),
            next: None,
        });
    };
    let st = state.clone();
    let limit = page.limit;
    let rows = run_read(state.meta.clone(), move |tx| {
        let now = st.now_ms();
        let prefix = crate::store::K::new().str(&email).into_vec();
        let mut out = Vec::new();
        let mut cursor = after;
        loop {
            let ids = invite_ids(tx, tables::invite_by_email::T, &prefix, cursor, limit)?;
            let n = ids.len();
            for id in &ids {
                let Ok((row, space)) = load_invite(&st, tx, id) else {
                    continue;
                };
                let v = public_view(&st, tx, id, &row, &space, now)?;
                out.push((
                    hex::encode(id),
                    MyInvite {
                        invite_id: v.invite_id,
                        namespace: v.namespace,
                        namespace_name: v.namespace_name,
                        inviter_email: v.inviter_email,
                        role: v.role,
                        expires_at: v.expires_at,
                        status: v.status,
                        space_id: SpaceId(row.space_id),
                        confidentiality: Some(space.confidentiality),
                    },
                ));
                if out.len() > limit {
                    return Ok::<_, ApiError>(out);
                }
            }
            if n <= limit {
                return Ok(out);
            }
            cursor = ids.last().copied();
        }
    })
    .await?;
    Ok(page.page(rows))
}

/// HTML escaping for the invite page.
fn esc(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '&' => "&amp;".into(),
            '<' => "&lt;".into(),
            '>' => "&gt;".into(),
            '"' => "&quot;".into(),
            '\'' => "&#39;".into(),
            c => c.to_string(),
        })
        .collect()
}

/// `GET /invite/{invite_id}` (S-10.7.6): a static page; not part of the protocol.
pub fn page_html(v: Option<&InvitePublic>) -> String {
    let body = match v {
        Some(v) => {
            let status = serde_json::to_value(v.status)
                .ok()
                .and_then(|x| x.as_str().map(str::to_string))
                .unwrap_or_default();
            format!(
                "<h1>Invitation</h1>\n<p>{} invited you to <b>{}</b> as {}.</p>\n<p>Status: {}. Expires: {}.</p>\n<p>Open this invitation in the application.</p>",
                esc(&v.inviter_email),
                esc(v.namespace_name.as_deref().unwrap_or(&v.namespace)),
                esc(v.role.as_str()),
                esc(&status),
                esc(&v.expires_at.to_rfc3339().unwrap_or_default()),
            )
        }
        None => "<h1>Invitation not found</h1>".to_string(),
    };
    html(&body)
}

/// The invitation may exist, but could not be read.
pub fn unavailable_html() -> String {
    html("<h1>Temporarily unavailable</h1>\n<p>Open this invitation again in a moment.</p>")
}

fn html(body: &str) -> String {
    format!(
        "<!doctype html>\n<html><head><meta charset=\"utf-8\"><title>Sync invitation</title></head>\n<body>\n{body}\n</body></html>\n"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(status: &str, exp: Ms) -> InviteRow {
        InviteRow {
            space_id: [1; 16],
            email: "A@b.c".into(),
            email_lc: "a@b.c".into(),
            role: "writer".into(),
            with_history: true,
            expires_ms: exp,
            self_delivered: false,
            status: status.into(),
            inviter: [2; 32],
            keyring_n: 2,
            acceptance: None,
            sent_count: 0,
            last_sent_ms: None,
        }
    }

    /// server.md S-9.9: pending/accepted past expiry read as expired; other statuses
    /// are kept.
    #[test]
    fn status_expiry() {
        assert_eq!(status_at(&row("pending", 10), 5), InviteStatus::Pending);
        assert_eq!(status_at(&row("pending", 10), 10), InviteStatus::Expired);
        assert_eq!(status_at(&row("accepted", 10), 11), InviteStatus::Expired);
        assert_eq!(
            status_at(&row("completed", 10), 11),
            InviteStatus::Completed
        );
        assert_eq!(
            status_at(&row("cancelled", 10), 11),
            InviteStatus::Cancelled
        );
    }

    /// server.md S-10.7.1 / S-10.7.3 step 1: the stored status wins over expiry, so an
    /// accepted invite past its expiry is `invite_used`, not `invite_expired`.
    #[test]
    fn usable_checks_status_before_expiry() {
        let code = |r: &InviteRow, now| check_usable(r, now).map_err(|e| e.code().clone());
        assert_eq!(code(&row("pending", 10), 5), Ok(()));
        assert_eq!(code(&row("pending", 10), 10), Err(ErrorCode::InviteExpired));
        for st in ["accepted", "completed", "cancelled"] {
            assert_eq!(code(&row(st, 10), 5), Err(ErrorCode::InviteUsed));
            assert_eq!(code(&row(st, 10), 11), Err(ErrorCode::InviteUsed));
        }
    }

    #[test]
    fn link_and_page_escape() {
        assert_eq!(
            invite_link("https://x.org", &[0xab; 16]),
            format!("https://x.org/invite/{}", "ab".repeat(16))
        );
        let v = InvitePublic {
            invite_id: InviteId([0; 16]),
            namespace: "org.example.app".into(),
            namespace_name: Some("<script>".into()),
            inviter_email: "a@b".into(),
            role: Role::Writer,
            expires_at: fsync_proto::json::Time(0),
            status: InviteStatus::Pending,
        };
        let h = page_html(Some(&v));
        assert!(h.contains("&lt;script&gt;"));
        assert!(!h.contains("<script>"));
    }
}
