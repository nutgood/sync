//! Membership changes (client.md C-14): adding members with or without history
//! (C-14.1) including history-break duties (C-5.3 item 5), promotion of a node to its own
//! space (C-14.2), removal of members and links (C-14.3), device revocation and recovery
//! completion (C-14.4), mounted descendants (C-14.5) and share links (C-14.6).

use std::rc::Rc;

use fsync_crypto::kem::KemKeyPair;
use fsync_crypto::master::{MasterBlobHeader, seal_blob};
use fsync_crypto::secret::LinkSecret;
use fsync_crypto::wrap::{KemWrapAd, kem_wrap};
use fsync_proto::ErrorCode;
use fsync_proto::chain::state::AccountState;
use fsync_proto::chain::{ChainBody, HolderGrant, RecoveryWrap, RotateKeyBody};
use fsync_proto::codec::Bytes;
use fsync_proto::ids::{self, DeviceId, Hash32, KeyId, MemberId, SpaceId, VersionId};
use fsync_proto::keyring::{
    AccountKeyBody, KeyringBody, LinkKeys, MemberAdd, MemberBody, MemberKind, MemberRecord, Role,
    WrapType,
};
use fsync_proto::op::{OpPlain, PayloadBody, RewrapBody, RewrapPlain};

use crate::account::build::{EntrySigner, append_entry, remove_device_body};
use crate::api::Auth;
use crate::error::Error;
use crate::host::WriteBatch;
use crate::inner::{Identity, Inner, SpaceCell, SpaceState};
use crate::keyring::build::key_wrap;
use crate::keyring::change::{
    Built, Draft, EpochKind, descendants, direct_member, held_bridges, push_epoch, recipient,
};
use crate::keyring::keys::Deriver;
use crate::store::{BreakDuty, PlainOp, RevokeDuty, SpaceRecord, meta_key, put_rec, table};
use crate::{MasterKeyCeremony, RevokeOutcome, ShareLink};

pub(crate) mod fallback;
pub(crate) mod link;
pub(crate) mod promote;

pub(crate) use link::{LinkIdentity, open_link};

/// Catches `s` and its known descendants up so drafts start from verified state (C-14.5).
async fn prepare(inner: &Inner, s: &SpaceId) -> Result<(), Error> {
    match prepare_reachable(inner, s).await? {
        None => Ok(()),
        Some(d) => Err(not_nested_admin(&d)),
    }
}

/// As [`prepare`]; returns the first descendant this account is not a member of (any more).
async fn prepare_reachable(inner: &Inner, s: &SpaceId) -> Result<Option<SpaceId>, Error> {
    let cell = inner.space_cell(s).ok_or(Error::NotFound)?;
    crate::sync_loop::catch_up(inner, &cell).await?;
    // S-9.13 deletes a whole subtree. A second device may have missed the
    // notification. Keep its verified data, but use only active mounts as
    // the server does when checking membership changes (C-14.5).
    let mut deleted = std::collections::BTreeSet::new();
    for d in descendants(inner, s) {
        if let Some(c) = inner.space_cell(&d) {
            if c.rec.borrow().parent.is_some_and(|p| deleted.contains(&p)) {
                deleted.insert(d);
                continue;
            }
            match crate::sync_loop::catch_up(inner, &c).await {
                Err(e) if e.code() == Some(&ErrorCode::NotFound) => {
                    // Missing log or object data is not a deleted space. Confirm
                    // absence on the space resource itself. An active mount still
                    // has to be present in the server's atomic membership check.
                    match inner.api.space_get(&d, c.base()).await {
                        Err(confirm) if confirm.code() == Some(&ErrorCode::NotFound) => {
                            c.mount_deleted.set(true);
                            inner.wake(crate::inner::Wake::Refresh);
                            deleted.insert(d);
                        }
                        Ok(_) => return Err(e),
                        Err(confirm) => return Err(confirm),
                    }
                }
                Err(e)
                    if matches!(e.code(), Some(ErrorCode::NotMember | ErrorCode::KeyNotHeld)) =>
                {
                    return Ok(Some(d));
                }
                r => r?,
            }
        }
    }
    Ok(None)
}

/// The draft of `d`'s parent in this request, for the C-8.5 target rule 1.
fn parent_mount(drafts: &[Draft], inner: &Inner, d: &SpaceId) -> Option<Vec<u8>> {
    let p = inner.space_cell(d)?.rec.borrow().parent?;
    drafts
        .iter()
        .find(|x| x.space == p)
        .and_then(|x| x.new_mount.clone())
}

/// Whether this device can sign admin entries of the draft's space.
fn signs_as_admin(inner: &Inner, d: &Draft, id: &Identity) -> bool {
    d.state
        .member_at(d.state.len(), &MemberId::from(id.account_id()))
        .is_some_and(|m| {
            m.role.is_admin()
                && inner
                    .chain(&id.account_id())
                    .is_some_and(|chain| chain.holds_key(&id.device_id(), &m.key_id))
        })
}

fn admin_check(inner: &Inner, d: &Draft, id: &Identity) -> Result<(), Error> {
    if signs_as_admin(inner, d, id) {
        Ok(())
    } else {
        Err(Error::InvalidArgument(
            "only admins change membership".into(),
        ))
    }
}

/// A change of a space needs entries signed in the spaces mounted beneath it, where a
/// nearer direct grant can leave an admin of the space with less (note client-28).
fn not_nested_admin(d: &SpaceId) -> Error {
    Error::InvalidArgument(format!(
        "This change also has to update the nested space {}, where you are not an admin on \
         this device. Ask one of its admins to make you an admin there, or to make this change.",
        d.to_hex()
    ))
}

/// The draft of the descendant `d`, for entries this device has to sign there.
fn nested_draft(inner: &Inner, cell: &SpaceCell, id: &Identity) -> Result<Draft, Error> {
    let draft = Draft::of(cell)?;
    if signs_as_admin(inner, &draft, id) {
        Ok(draft)
    } else {
        Err(not_nested_admin(&cell.id))
    }
}

/// An admin of `s` has to be one in every space mounted beneath it (spec 7.5), or could not
/// sign any change of `s`. Refuses to make `grant.member` an admin of `s` while a nearer
/// direct grant gives them less somewhere: raising that grant is a decision about another
/// space. `adding` also counts the descendants that receive an inherited record.
fn check_admin_reach(
    inner: &Inner,
    s: &SpaceId,
    descs: &[SpaceId],
    grant: &MemberRecord,
    adding: bool,
) -> Result<(), Error> {
    for d in descs {
        let Some(view) = inner.space_cell(d).and_then(|c| c.view()) else {
            continue;
        };
        let role = match view.state.member_at(view.state.len(), &grant.member) {
            Some(r) if !r.inherited => Some(r.role),
            None if !adding => None,
            _ => nearest_grant(inner, s, d, &grant.member, Some(grant)).map(|g| g.role),
        };
        if !role.is_some_and(Role::is_admin) {
            return Err(Error::InvalidArgument(format!(
                "Make them an admin of the nested space {} first. They have less access there, \
                 and an admin of this space also manages the spaces nested inside it.",
                d.to_hex()
            )));
        }
    }
    Ok(())
}

// ------------------------------------------------------------- C-14.5 inherited access

/// The direct grant that `d`, mounted beneath `s`, inherits `member`'s access from: the
/// nearest direct record above `d`, no higher than `s`. `at_s` is the record this request
/// leaves in `s` (`None` after a removal). Implementation note client-27.
fn nearest_grant(
    inner: &Inner,
    s: &SpaceId,
    d: &SpaceId,
    member: &MemberId,
    at_s: Option<&MemberRecord>,
) -> Option<MemberRecord> {
    let mut cur = *d;
    // Mounts are at most 16 deep. The bound only stops a corrupt parent cycle.
    for _ in 0..=64 {
        cur = inner.space_cell(&cur)?.rec.borrow().parent?;
        if cur == *s {
            return at_s.cloned();
        }
        let view = inner.space_cell(&cur)?.view()?;
        let r = view.state.member_at(view.state.len(), member);
        if let Some(r) = r.filter(|r| !r.inherited) {
            return Some(r.clone());
        }
    }
    None
}

/// `held` with the rights of `grant`, keeping the key reference of `held`.
fn with_rights_of(held: &MemberRecord, grant: &MemberRecord) -> MemberRecord {
    MemberRecord {
        role: grant.role,
        expires: grant.expires,
        byte_limit: grant.byte_limit,
        checkpointer: grant.checkpointer,
        ..held.clone()
    }
}

/// The server refuses to write a service record whose expiry has passed.
fn lapsed(inner: &Inner, r: &MemberRecord) -> bool {
    r.expires.is_some_and(|t| t <= inner.now_ms() / 1000)
}

/// Changes a direct record of `s` and the copies that inherit from it (C-14.5). `edit`
/// checks and updates the current record on every attempt, under the space locks.
/// Descendants beneath a nearer direct grant keep that grant's rights.
async fn change_member(
    inner: &Inner,
    s: SpaceId,
    member: MemberId,
    edit: impl Fn(&SpaceCell, &mut MemberRecord) -> Result<(), Error>,
) -> Result<(), Error> {
    let id = inner.ready_identity()?;
    prepare(inner, &s).await?;
    crate::keyring::change::run(inner, s, true, async |inner, descs| {
        let cell = inner.space_cell(&s).ok_or(Error::NotFound)?;
        let mut d0 = Draft::of(&cell)?;
        admin_check(inner, &d0, &id)?;
        let mut r = direct_member(&d0, &member).ok_or(Error::NotFound)?;
        let was_admin = r.role.is_admin();
        edit(&cell, &mut r)?;
        if r.role.is_admin() && !was_admin {
            check_admin_reach(inner, &s, descs, &r, false)?;
        }
        let change = |record| KeyringBody::Member(MemberBody::Change { record });
        d0.push(inner, change(r.clone()), &id)?;
        let mut drafts = vec![d0];
        for d in descs {
            let Some(c) = inner.space_cell(d) else {
                continue;
            };
            let view = c.view().ok_or(Error::KeyUnavailable)?;
            let Some(held) = view.state.member_at(view.state.len(), &member).cloned() else {
                continue;
            };
            let Some(grant) = nearest_grant(inner, &s, d, &member, Some(&r)) else {
                continue;
            };
            let next = with_rights_of(&held, &grant);
            // The server expects an entry in every space that follows `s`. One beneath a
            // nearer grant needs it only to undo rights an older client copied there.
            let undo = next != held && !lapsed(inner, &next);
            if held.inherited && (grant == r || undo) {
                let mut dd = nested_draft(inner, &c, &id)?;
                dd.push(inner, change(next), &id)?;
                drafts.push(dd);
            }
        }
        Ok(Built {
            drafts,
            batches: Vec::new(),
        })
    })
    .await
}

/// A server from before note server-spaces-3 wants every inherited record removed with the
/// ancestor's, also beneath a nearer direct grant.
fn wants_every_copy(e: &Error) -> bool {
    e.code() == Some(&ErrorCode::InvalidRequest)
        && e.problem()
            .and_then(|p| p.detail.as_deref())
            .is_some_and(|d| {
                d.contains("omits the mounted space")
                    || d.contains("no matching change in an ancestor")
            })
}

// ------------------------------------------------------------------ C-14.1 adding members

/// Adds `record` (a person, machine or link; direct) to `s` (C-14.1): with history, a
/// `MemberAdd` carrying the current `sek` and every bridge key this device holds; without,
/// a history-less add (`first_epoch = e* + 1`, `wraps = []`) and a history-break epoch.
/// Persons and machines also get inherited adds in every mounted descendant (each followed,
/// without history, by its own break epoch). One `POST /v1/keyring`.
pub(crate) async fn add_member(
    inner: &Inner,
    s: SpaceId,
    record: MemberRecord,
    with_history: bool,
    invite_id: Option<fsync_proto::ids::InviteId>,
) -> Result<(), Error> {
    add_member_checked(
        inner,
        s,
        record,
        with_history,
        invite_id,
        crate::checkpoint::Mode::Foreground,
        |_| Ok(()),
    )
    .await
    .map(|_| ())
}

/// Recheck local consent against the verified keyring after catch-up and on
/// every rebuild, while the same space locks protect the append. Returns
/// false only when a background grant must wait for local document work.
pub(crate) async fn add_member_checked(
    inner: &Inner,
    s: SpaceId,
    record: MemberRecord,
    with_history: bool,
    invite_id: Option<fsync_proto::ids::InviteId>,
    mode: crate::checkpoint::Mode,
    check: impl Fn(&SpaceCell) -> Result<(), Error>,
) -> Result<bool, Error> {
    let id = inner.ready_identity()?;
    let with_descs = record.kind.is_account();
    if with_descs {
        prepare(inner, &s).await?;
    } else {
        let cell = inner.space_cell(&s).ok_or(Error::NotFound)?;
        crate::sync_loop::catch_up(inner, &cell).await?;
    }
    if !with_history {
        // Old drafts and tag snapshots must settle under their original
        // epoch before this device signs a boundary for the space.
        let mut spaces = vec![s];
        if with_descs {
            spaces.extend(descendants(inner, &s));
        }
        for space in spaces {
            let cell = inner.space_cell(&space).ok_or(Error::NotFound)?;
            if mode == crate::checkpoint::Mode::Background {
                // A draft may sit behind a large file. Keep processing
                // remote changes and shutdown while the worker sends it.
                if crate::document::snapshot::has_pending(inner, &cell).await? {
                    return Ok(false);
                }
            } else {
                crate::document::snapshot::settle_pending(inner, &cell).await?;
            }
        }
    }
    crate::keyring::change::run(inner, s, with_descs, async |inner, descs| {
        let cell = inner.space_cell(&s).ok_or(Error::NotFound)?;
        check(&cell)?;
        let mut d0 = Draft::of(&cell)?;
        admin_check(inner, &d0, &id)?;
        if let Some(held) = d0.state.member_at(d0.state.len(), &record.member) {
            // The server refuses the acceptance of a member, unless they joined afterwards.
            return Err(Error::InvalidArgument(
                match (invite_id.is_some(), held.inherited) {
                    (true, true) => {
                        "already a member through a parent folder, change their role there \
                         and cancel this invitation"
                    }
                    (true, false) => {
                        "already a member, change their role and cancel this invitation"
                    }
                    _ => "already a member",
                }
                .into(),
            ));
        }
        if record.role.is_admin() {
            check_admin_reach(inner, &s, descs, &record, true)?;
        }
        let e = d0.epoch()?;
        let mut rec = record.clone();
        rec.inherited = false;
        if with_history {
            rec.first_epoch = 0;
            let rc = recipient(&d0.state, inner, &rec).await?;
            let keys = Deriver::new(inner)
                .epoch_keys(&s, e)
                .ok_or(Error::KeyUnavailable)?;
            let mut wraps = vec![key_wrap(
                &s,
                &rc,
                WrapType::Sek,
                e,
                keys.sek.expose_secret(),
            )?];
            for (b, bk) in held_bridges(inner, &s, &d0.state, e) {
                wraps.push(key_wrap(&s, &rc, WrapType::Bridge, b, bk.expose_secret())?);
            }
            wraps.sort_by_key(|w| (w.epoch, w.r#type));
            d0.push(
                inner,
                KeyringBody::Member(MemberBody::Add(MemberAdd {
                    wraps,
                    record: rec.clone(),
                    invite_id,
                })),
                &id,
            )?;
        } else {
            rec.first_epoch = e + 1;
            d0.push(
                inner,
                KeyringBody::Member(MemberBody::Add(MemberAdd {
                    wraps: Vec::new(),
                    record: rec.clone(),
                    invite_id,
                })),
                &id,
            )?;
            push_epoch(
                inner,
                &id,
                &mut d0,
                EpochKind {
                    new_dk: false,
                    bridge: true,
                },
                None,
            )
            .await?;
        }
        let mut drafts = vec![d0];
        if rec.kind.is_account() {
            for d in descs {
                let Some(c) = inner.space_cell(d) else {
                    continue;
                };
                let view = c.view().ok_or(Error::KeyUnavailable)?;
                if view
                    .state
                    .member_at(view.state.len(), &rec.member)
                    .is_some()
                {
                    continue;
                }
                let mut dd = nested_draft(inner, &c, &id)?;
                // Usually `rec`. A nearer direct grant applies where an older client
                // removed the copy beneath it.
                let grant = nearest_grant(inner, &s, d, &rec.member, Some(&rec))
                    .unwrap_or_else(|| rec.clone());
                let inherited = MemberRecord {
                    inherited: true,
                    first_epoch: 0,
                    link: None,
                    ..grant
                };
                dd.push(
                    inner,
                    KeyringBody::Member(MemberBody::Add(MemberAdd {
                        wraps: Vec::new(),
                        record: inherited,
                        invite_id: None,
                    })),
                    &id,
                )?;
                if !with_history {
                    let pm = parent_mount(&drafts, inner, d);
                    push_epoch(
                        inner,
                        &id,
                        &mut dd,
                        EpochKind {
                            new_dk: false,
                            bridge: true,
                        },
                        pm,
                    )
                    .await?;
                }
                drafts.push(dd);
            }
        }
        Ok(Built {
            drafts,
            batches: Vec::new(),
        })
    })
    .await?;
    Ok(true)
}

// ------------------------------------------------------------------ C-14.3 removal, rotation

/// Removes a direct member or link of `s` (C-14.3): a removal entry and one epoch with a new
/// SEK, DK and mount pair and a `HistoryWrap`; every mounted descendant gets the inherited
/// removal (persons and machines) and its own new epoch wrapped to the parent's new mount.
/// A descendant beneath another direct grant of the member keeps the access of that grant.
pub(crate) async fn remove_member(
    inner: &Inner,
    s: SpaceId,
    member: MemberId,
) -> Result<(), Error> {
    remove_member_checked(inner, s, member, |_| Ok(())).await
}

/// A grant may have been renewed or removed by another admin while preparing
/// a rotation. Evaluate automated removals against the actual record replaced.
pub(crate) async fn remove_member_checked(
    inner: &Inner,
    s: SpaceId,
    member: MemberId,
    check: impl Fn(&MemberRecord) -> Result<(), Error>,
) -> Result<(), Error> {
    match remove_copies(inner, s, member, &check, false).await {
        // Revocation must not wait for a server upgrade. Repeat it the older way, which
        // also ends the narrower grant's access to spaces mounted beneath it.
        Err(e) if wants_every_copy(&e) => remove_copies(inner, s, member, &check, true).await,
        r => r,
    }
}

async fn remove_copies(
    inner: &Inner,
    s: SpaceId,
    member: MemberId,
    check: &impl Fn(&MemberRecord) -> Result<(), Error>,
    every: bool,
) -> Result<(), Error> {
    let id = inner.ready_identity()?;
    prepare(inner, &s).await?;
    crate::keyring::change::run(inner, s, true, async |inner, descs| {
        let cell = inner.space_cell(&s).ok_or(Error::NotFound)?;
        let mut d0 = Draft::of(&cell)?;
        admin_check(inner, &d0, &id)?;
        let Some(r) = d0.state.member_at(d0.state.len(), &member).cloned() else {
            return Err(Error::NotFound);
        };
        check(&r)?;
        if r.inherited {
            return Err(Error::InvalidArgument(
                "an inherited member is removed in the space where it is direct".into(),
            ));
        }
        if r.role == Role::Owner {
            return Err(Error::InvalidArgument("the owner cannot be removed".into()));
        }
        d0.push(
            inner,
            KeyringBody::Member(MemberBody::Remove { member }),
            &id,
        )?;
        push_epoch(inner, &id, &mut d0, ROTATE, None).await?;
        let mut drafts = vec![d0];
        for d in descs {
            let Some(c) = inner.space_cell(d) else {
                continue;
            };
            let mut dd = nested_draft(inner, &c, &id)?;
            let held = dd.state.member_at(dd.state.len(), &member).cloned();
            if let Some(held) = held.filter(|x| r.kind.is_account() && x.inherited) {
                let grant = nearest_grant(inner, &s, d, &member, None).filter(|_| !every);
                let next = grant.map(|g| with_rights_of(&held, &g));
                let body = match next {
                    Some(next) if next == held => None,
                    Some(next) if !lapsed(inner, &next) => {
                        Some(MemberBody::Change { record: next })
                    }
                    _ => Some(MemberBody::Remove { member }),
                };
                if let Some(body) = body {
                    dd.push(inner, KeyringBody::Member(body), &id)?;
                }
            }
            let pm = parent_mount(&drafts, inner, d);
            push_epoch(inner, &id, &mut dd, ROTATE, pm).await?;
            drafts.push(dd);
        }
        Ok(Built {
            drafts,
            batches: Vec::new(),
        })
    })
    .await
}

/// A rotation epoch (C-14.3, C-14.4): new SEK, DK and mount pair, `HistoryWrap`.
const ROTATE: EpochKind = EpochKind {
    new_dk: true,
    bridge: false,
};

/// An epoch rotation of `s` and its descendants without membership change (C-14.4 step 5:
/// admins rotate after another member's `account-key` entry), optionally preceded by
/// `first` entries in `s` (this account's own `account-key`, C-14.4 step 4).
///
/// Rotating `s` without a space beneath it would leave that space readable with the old
/// mount key, so an account that is not an admin everywhere below cannot rotate. Its
/// `first` entries are then sent alone. Like a writer's, its `account-key` entry makes the
/// other admins rotate (step 5), and the owner is an admin everywhere.
pub(crate) async fn rotate(
    inner: &Inner,
    s: SpaceId,
    first: Vec<KeyringBody>,
    with_epoch: bool,
) -> Result<(), Error> {
    let id = inner.ready_identity()?;
    let mut with_epoch = with_epoch;
    if with_epoch {
        match prepare_reachable(inner, &s).await? {
            None => {}
            Some(d) if first.is_empty() => return Err(not_nested_admin(&d)),
            Some(_) => with_epoch = false,
        }
    } else {
        let cell = inner.space_cell(&s).ok_or(Error::NotFound)?;
        crate::sync_loop::catch_up(inner, &cell).await?;
    }
    crate::keyring::change::run(inner, s, with_epoch, async |inner, descs| {
        let cell = inner.space_cell(&s).ok_or(Error::NotFound)?;
        let mut d0 = Draft::of(&cell)?;
        for b in &first {
            d0.push(inner, b.clone(), &id)?;
        }
        let mut nested = Vec::new();
        let mut epoch = with_epoch;
        for c in descs.iter().filter_map(|d| inner.space_cell(d)) {
            let dd = Draft::of(&c)?;
            if signs_as_admin(inner, &dd, &id) {
                nested.push(dd);
            } else if first.is_empty() {
                return Err(not_nested_admin(&c.id));
            } else {
                epoch = false;
            }
        }
        let mut drafts = Vec::new();
        if epoch {
            admin_check(inner, &d0, &id)?;
            push_epoch(inner, &id, &mut d0, ROTATE, None).await?;
            drafts.push(d0);
            for mut dd in nested {
                let pm = parent_mount(&drafts, inner, &dd.space);
                push_epoch(inner, &id, &mut dd, ROTATE, pm).await?;
                drafts.push(dd);
            }
        } else {
            drafts.push(d0);
        }
        Ok(Built {
            drafts,
            batches: Vec::new(),
        })
    })
    .await
}

/// Sets a direct writer's per-writer byte limit (spec 7.3 `member` change: "An admin MAY
/// set a per-writer byte limit in the writer's `member` keyring entry"; spec 11.3), copied
/// to its inherited records in mounted descendants like a role change. `None` removes it.
pub(crate) async fn set_writer_limit(
    inner: &Inner,
    s: SpaceId,
    member: MemberId,
    limit: Option<u64>,
) -> Result<(), Error> {
    change_member(inner, s, member, |_, r| {
        if r.role == Role::Owner {
            return Err(Error::InvalidArgument(
                "the owner's writes are limited by the quota, not a writer limit".into(),
            ));
        }
        // Spec 7.3: the limit is a writer's; removing a stale one is allowed for any role.
        if limit.is_some() && r.role != Role::Writer {
            return Err(Error::InvalidArgument(
                "a byte limit applies to writers only".into(),
            ));
        }
        r.byte_limit = limit;
        Ok(())
    })
    .await
}

/// Extends a service's current direct grant and its inherited copies to `expires` (Unix
/// seconds) without changing its other rights. `check` runs like in [`add_member_checked`].
pub(crate) async fn extend_machine(
    inner: &Inner,
    s: SpaceId,
    member: MemberId,
    expires: u64,
    check: impl Fn(&SpaceCell) -> Result<(), Error>,
) -> Result<(), Error> {
    change_member(inner, s, member, |cell, r| {
        check(cell)?;
        if r.kind != MemberKind::Machine || r.expires.is_none_or(|t| t >= expires) {
            return Err(Error::InvalidArgument("nothing to extend".into()));
        }
        r.expires = Some(expires);
        Ok(())
    })
    .await
}

/// Changes the role of a direct member (spec 7.3 `member` change), and of its inherited
/// copies in the descendants.
pub(crate) async fn set_role(
    inner: &Inner,
    s: SpaceId,
    member: MemberId,
    role: Role,
) -> Result<(), Error> {
    if role == Role::Owner {
        return Err(Error::InvalidArgument(
            "ownership cannot be transferred".into(),
        ));
    }
    change_member(inner, s, member, |_, r| {
        if r.role == Role::Owner {
            return Err(Error::InvalidArgument(
                "the owner's role cannot change".into(),
            ));
        }
        if role.is_admin() && r.kind != MemberKind::Person {
            return Err(Error::InvalidArgument("only persons can be admins".into()));
        }
        // Spec 7.2: admins hold the checkpoint role; a writer holds it only when an admin
        // chose it, never a reader. Demoting an admin drops it (it was implied by the role,
        // not chosen); a writer→writer change keeps the choice.
        r.checkpointer = match role {
            Role::Reader => false,
            _ if role.is_admin() => true,
            _ if r.role.is_admin() => false,
            _ => r.checkpointer,
        };
        r.role = role;
        Ok(())
    })
    .await
}

/// C-14.4 step 5: an admin that verified another member's `account-key` entry rotates the
/// epoch within 60 s, once per entry. The rotation is owed by a `meta` row written in the
/// commit that verified the entry (Implementation note client-21) and run here: the rows of
/// a space are deleted once a rotation succeeds, or once an epoch entry later than theirs
/// is verified (any admin's rotation satisfies them), or when the rotation can no longer be
/// done by this device (not admin, faulted, not a member). A transient failure (C-17.4)
/// keeps them for the next run.
pub(crate) async fn run_rotations(inner: &Inner) -> Result<(), Error> {
    let now = inner.now_ms();
    let prefix = meta_key::ROTATION_PREFIX;
    let rows = inner.db.scan_prefix(table::META, prefix).await?;
    let mut by_space: std::collections::BTreeMap<SpaceId, Vec<(Vec<u8>, u32, u64)>> =
        Default::default();
    for (k, v) in rows {
        let Some((s, n)) = crate::store::parse_rotation_key(&k) else {
            continue;
        };
        let at: u64 = fsync_proto::from_slice(&v).map_err(|e| {
            Error::Store(crate::host::StoreError::Corrupt(format!("rotation: {e}")))
        })?;
        by_space.entry(s).or_default().push((k, n, at));
    }
    for (s, rows) in by_space {
        let settled = |inner: &Inner| -> Vec<Vec<u8>> {
            // Rows whose entry is followed by a verified epoch need nothing more.
            let last_epoch_n = inner
                .space_cell(&s)
                .and_then(|c| c.view())
                .and_then(|v| v.state.epoch_at(v.state.len()).map(|(_, n)| n));
            rows.iter()
                .filter(|(_, n, _)| last_epoch_n.is_some_and(|e| e > *n))
                .map(|(k, _, _)| k.clone())
                .collect()
        };
        let done = settled(inner);
        if done.len() == rows.len() {
            delete_rows(inner, done).await?;
            continue;
        }
        if !rows.iter().any(|(_, _, at)| *at <= now) {
            continue;
        }
        let drop_all = match inner.space_cell(&s) {
            None => true,
            Some(c) if c.is_faulted() => true,
            Some(_) => match rotate(inner, s, Vec::new(), true).await {
                Ok(()) => true,
                Err(Error::Store(e)) => return Err(Error::Store(e)),
                Err(e) if transient(&e) => false,
                Err(_) => true,
            },
        };
        let keys = if drop_all {
            rows.iter().map(|(k, _, _)| k.clone()).collect()
        } else {
            settled(inner)
        };
        delete_rows(inner, keys).await?;
    }
    Ok(())
}

async fn delete_rows(inner: &Inner, keys: Vec<Vec<u8>>) -> Result<(), Error> {
    let mut b = WriteBatch::default();
    for k in keys {
        b.delete(table::META, k);
    }
    inner.db.commit(b).await?;
    Ok(())
}

// ------------------------------------------------------------------ break duties (C-5.3 item 5)

/// The `rewrap` stage of this device's history-break duties for `cell` (C-14.1, C-5.3 item
/// 5), under the space mutex: one `rewrap` op per content head of every live node (from the
/// verified tree), FK wrapped under the epoch it will be signed in, packed into as few
/// intents as fit `max_batch_bytes`; the intents and the duty's move to `"checkpoint"`
/// commit together. A duty of a space this device can no longer write in is dropped.
pub(crate) async fn run_duties_for(
    inner: &Inner,
    cell: &SpaceCell,
    st: &mut SpaceState,
) -> Result<(), Error> {
    let s = cell.id;
    let rows = inner.db.scan_prefix(table::BREAK_DUTY, &s.0).await?;
    if rows.is_empty() {
        return Ok(());
    }
    let writer = writer_here(inner, cell);
    for (k, v) in rows {
        let duty: BreakDuty = fsync_proto::from_slice(&v)
            .map_err(|e| Error::Store(crate::host::StoreError::Corrupt(format!("duty: {e}"))))?;
        if !writer || cell.is_faulted() {
            let mut b = WriteBatch::default();
            b.delete(table::BREAK_DUTY, k);
            inner.db.commit(b).await?;
            continue;
        }
        if duty.state != "rewrap" || cell.rec().seq < duty.anchor_seq {
            continue;
        }
        if !crate::log::ensure_tree(inner, cell, st).await? {
            continue;
        }
        let view = cell.view().ok_or(Error::KeyUnavailable)?;
        let cur = view.state.current_epoch().ok_or(Error::KeyUnavailable)?;
        let Some(t) = st.tree.as_ref() else {
            continue;
        };
        let mut nodes = vec![(
            fsync_tree::ROOT,
            t.state
                .record(fsync_tree::ROOT)
                .await
                .map_err(crate::tree::terr)?
                .unwrap_or_default(),
        )];
        nodes.extend(crate::tree::live_descendants(&t.state, fsync_tree::ROOT).await?);
        let mut ops: Vec<PlainOp> = Vec::new();
        for (node, rec) in &nodes {
            for h in &rec.heads {
                if h.kind != fsync_tree::HeadKind::Version || h.fk_epoch.is_some_and(|e| e >= cur) {
                    continue;
                }
                let v = VersionId(h.version_id);
                let fk = match crate::versions::record_of(inner, &s, &v).await? {
                    Some(r) if r.fk.is_some() => {
                        fsync_crypto::secret::FileKey::from_bytes(r.fk.unwrap_or_default())
                    }
                    _ => match crate::versions::head_fk(inner, &s, node, h) {
                        Ok(fk) => fk,
                        Err(_) => continue,
                    },
                };
                let plain = OpPlain::Rewrap(RewrapPlain { version_id: v });
                let body = PayloadBody::Rewrap(RewrapBody {
                    fk_wrap: [0; fsync_crypto::wrap::SYM_WRAP_LEN],
                    node_id: *node,
                    version_id: v,
                });
                let mut op = crate::objects::plain_op(&plain, &body, Some(*node));
                op.fk = Some(*fk.expose_secret());
                ops.push(op);
            }
        }
        if ops.is_empty()
            && let Some(marker) = crate::document::history::marker(cell, &t.state).await?
        {
            ops.push(marker);
        }
        let max = inner.api.instance()?.limits.max_batch_bytes;
        let mut groups: Vec<Vec<PlainOp>> = Vec::new();
        for op in ops {
            let fits = groups
                .last()
                .is_some_and(|g| crate::tx_estimate(g) + crate::op_estimate(&op) <= max);
            if !fits {
                groups.push(Vec::new());
            }
            if let Some(g) = groups.last_mut() {
                g.push(op);
            }
        }
        // Each blob marker and its signed object reference form one batch.
        // Never rewrap historical application events as public catalogue objects.
        groups.extend(crate::blobs::rewraps(inner, cell, t).await?);
        let anchor = duty.anchor_seq;
        let key = k.clone();
        crate::outbox::enqueue_many(
            inner,
            &s,
            groups
                .into_iter()
                .map(|g| ("rewrap after a history break".to_string(), g))
                .collect(),
            move |ids| {
                let mut b = WriteBatch::default();
                put_rec(
                    &mut b,
                    table::BREAK_DUTY,
                    key,
                    &BreakDuty {
                        state: "checkpoint".into(),
                        intents: ids,
                        anchor_seq: anchor,
                    },
                );
                b
            },
        )
        .await?;
    }
    Ok(())
}

fn writer_here(inner: &Inner, cell: &SpaceCell) -> bool {
    let Some(id) = inner.identity.borrow().clone() else {
        return false;
    };
    cell.view().is_some_and(|v| {
        v.local_member(inner, &MemberId::from(id.account_id()))
            .is_some_and(|m| m.role.can_write())
    })
}

/// Every space's duties: the `rewrap` stage (under each space's mutex) and the `checkpoint`
/// stage once none of the rewrap intents remain in the outbox (C-5.3 item 5: a checkpoint
/// ignoring the cadence; its verified entry deletes the duty). Run at open, after syncs
/// and periodically.
pub(crate) async fn run_duties(inner: &Inner, mode: crate::checkpoint::Mode) -> Result<(), Error> {
    let rows = inner
        .db
        .scan(table::BREAK_DUTY, &[], None, usize::MAX)
        .await?;
    let mut spaces: Vec<SpaceId> = rows
        .iter()
        .filter_map(|(k, _)| SpaceId::from_bytes(k.get(..16)?))
        .collect();
    spaces.dedup();
    for s in spaces {
        run_space_duties(inner, &s, mode).await?;
    }
    Ok(())
}

/// [`run_duties`] of one space.
pub(crate) async fn run_space_duties(
    inner: &Inner,
    s: &SpaceId,
    mode: crate::checkpoint::Mode,
) -> Result<(), Error> {
    let Some(cell) = inner.space_cell(s) else {
        return Ok(());
    };
    {
        let mut st = cell.state.lock().await;
        run_duties_for(inner, &cell, &mut st).await?;
    }
    for (k, v) in inner.db.scan_prefix(table::BREAK_DUTY, &s.0).await? {
        let duty: BreakDuty = fsync_proto::from_slice(&v)
            .map_err(|e| Error::Store(crate::host::StoreError::Corrupt(format!("duty: {e}"))))?;
        if duty.state != "checkpoint" {
            continue;
        }
        let mut pending = false;
        for i in &duty.intents {
            if inner
                .db
                .get(table::OUTBOX, &crate::store::outbox_key(s, *i))
                .await?
                .is_some()
            {
                pending = true;
            }
        }
        if pending {
            continue;
        }
        if !crate::checkpoint::may_checkpoint(inner, &cell) {
            // No checkpoint role any more: dropped and logged.
            let mut b = WriteBatch::default();
            b.delete(table::BREAK_DUTY, k);
            inner.db.commit(b).await?;
            continue;
        }
        if let Err(Error::Store(e)) = crate::checkpoint::write_duty(inner, &cell, &k, mode).await {
            return Err(Error::Store(e));
        }
    }
    Ok(())
}

// ------------------------------------------------------------------ C-14.6 share links

pub(crate) fn link_key(space: SpaceId, link: MemberId) -> Vec<u8> {
    [b"share-link\0".as_slice(), &space.0, &link.0].concat()
}

pub(crate) async fn saved_link(
    inner: &Inner,
    space: SpaceId,
    member: MemberId,
) -> Result<Option<ShareLink>, Error> {
    let Some(row) = inner.db.secret(&link_key(space, member)).await? else {
        return Ok(None);
    };
    let secret = LinkSecret::from_slice(&row.data)?;
    if ids::link_id(secret.kem_key_pair().public_key().as_bytes()) != member {
        return Err(crate::StoreError::Corrupt("saved link identity mismatch".into()).into());
    }
    Ok(Some(ShareLink {
        url: link::link_url(inner.config.origin(), &space, &secret),
        space_id: space,
        member,
    }))
}

/// C-14.6: add a link member with history to that space only (never inherited).
pub(crate) async fn share_link(
    inner: &Inner,
    target: SpaceId,
    save: bool,
) -> Result<ShareLink, Error> {
    let secret = LinkSecret::generate()?;
    let kem = secret.kem_key_pair();
    let bearer = secret.bearer();
    let kem_public = kem.public_key().as_bytes().to_vec();
    let link_id = ids::link_id(&kem_public);
    let record = MemberRecord {
        kind: MemberKind::Link,
        link: Some(LinkKeys {
            kem_public: Bytes(kem_public),
            sig_public: None,
            bearer_hash: Hash32(fsync_crypto::link::bearer_hash(bearer.expose_secret())),
        }),
        role: Role::Reader,
        key_id: KeyId(link_id.0),
        member: link_id,
        expires: None,
        key_gen: 0,
        chain_len: 0,
        inherited: false,
        byte_limit: None,
        first_epoch: 0,
        checkpointer: false,
    };
    if save {
        let mut b = WriteBatch::default();
        crate::store::put_secret(
            &mut b,
            &link_key(target, link_id),
            "share-link",
            secret.expose_secret().to_vec(),
        );
        inner.db.commit(b).await?;
    }
    add_member(inner, target, record, true, None).await?;
    Ok(ShareLink {
        url: link::link_url(inner.config.origin(), &target, &secret),
        space_id: target,
        member: link_id,
    })
}

// ------------------------------------------------------------------ C-14.4 revocation

/// `devices().revoke(d)` (C-14.4).
pub(crate) async fn revoke_device(inner: &Inner, device: DeviceId) -> Result<RevokeOutcome, Error> {
    let _g = inner.account_lock.lock().await;
    revoke_devices(inner, &[device]).await
}

/// `Recovery::complete` (C-18.4 step 7): C-14.4 for every removed device, then a new master
/// key; returns its ceremony. The new key is saved before the first removal, so both parts
/// finish after an interruption. The current key keeps recovering the account until then:
/// the revocation uploads a blob for it like any other.
pub(crate) async fn complete_recovery(
    inner: &Inner,
    remove: Vec<DeviceId>,
) -> Result<MasterKeyCeremony, Error> {
    use crate::account::onboard;
    let _g = inner.account_lock.lock().await;
    let id = inner.ready_identity()?;
    let owed = onboard::load_replacement(inner).await?.is_some();
    let task = onboard::prepare_master_key(inner, &id).await?;
    if let Err(e) = revoke_devices(inner, &remove).await {
        // Refused before anything was removed: no new key is owed either.
        if !owed && !revocation_pending(inner).await? {
            onboard::drop_replacement(inner).await?;
        }
        return Err(e);
    }
    onboard::issue_master_key(inner, &id, &task).await
}

/// Errors after which an owed keyring change is retried later rather than dropped
/// (C-17.4: transport, `internal`/`unavailable`, `rate_limited`, conflicts and leases).
pub(crate) fn transient(e: &Error) -> bool {
    e.is_temporary()
        || matches!(
            e.code(),
            Some(ErrorCode::HeadConflict | ErrorCode::StaleKeyring | ErrorCode::LeaseHeld)
        )
}

async fn load_revoke_duty(inner: &Inner) -> Result<Option<RevokeDuty>, Error> {
    Ok(inner.db.get_rec(table::META, meta_key::REVOKE_DUTY).await?)
}

/// Whether a revocation is not finished yet.
pub(crate) async fn revocation_pending(inner: &Inner) -> Result<bool, Error> {
    Ok(load_revoke_duty(inner).await?.is_some())
}

async fn save_revoke_duty(inner: &Inner, d: Option<&RevokeDuty>) -> Result<(), Error> {
    let mut b = WriteBatch::default();
    match d {
        Some(d) => put_rec(&mut b, table::META, meta_key::REVOKE_DUTY.to_vec(), d),
        None => b.delete(table::META, meta_key::REVOKE_DUTY.to_vec()),
    }
    inner.db.commit(b).await?;
    Ok(())
}

/// A pairing approval can appear in the chain before the browser finishes
/// enrollment locally. Only the browser that created a server-readable
/// account already has a primary grant and a pending recovery ceremony.
pub(crate) fn can_remove(inner: &Inner, chain: &AccountState, device: &DeviceId) -> bool {
    (!inner.plaintext_only() || inner.master_pending.borrow().is_some())
        && chain.is_primary_holder(device)
}

/// C-14.4 for `devices`: the duty is made durable first (merged with one still pending),
/// then run; see [`run_revoke`].
async fn revoke_devices(inner: &Inner, devices: &[DeviceId]) -> Result<RevokeOutcome, Error> {
    let id = inner.ready_identity()?;
    if devices.contains(&id.device_id()) {
        return Err(Error::InvalidArgument(
            "a device cannot revoke itself".into(),
        ));
    }
    let chain = crate::account::onboard::own_chain(inner).await?;
    if !can_remove(inner, &chain, &id.device_id()) {
        return Err(Error::InvalidArgument(
            "Use a device with the primary account key to remove another device.".into(),
        ));
    }
    for d in devices {
        if chain.device(d).is_none() {
            return Err(Error::NotFound);
        }
    }
    let primary_gen = chain
        .current_generation(&chain.primary_key_id())
        .map(|g| g.generation)
        .ok_or_else(|| Error::Protocol("no primary key".into()))?;
    let mut duty = load_revoke_duty(inner).await?.unwrap_or(RevokeDuty {
        devices: Vec::new(),
        put_blob: true,
        primary_gen,
    });
    for d in devices {
        if !duty.devices.contains(d) {
            duty.devices.push(*d);
        }
    }
    duty.devices.sort();
    duty.put_blob = true;
    save_revoke_duty(inner, Some(&duty)).await?;
    run_revoke(inner, &id, duty, devices).await
}

/// Resumes a revocation left unfinished (C-14.4; Implementation note client-21): run from
/// `periodic()` and `flush()`. Only store errors are returned.
pub(crate) async fn resume_revocation(inner: &Inner) -> Result<(), Error> {
    let Ok(id) = inner.ready_identity() else {
        return Ok(());
    };
    let Some(_guard) = inner.account_lock.try_lock() else {
        // The foreground owner of the account is already doing its work.
        return Ok(());
    };
    let mut pending = load_revoke_duty(inner).await?;
    if pending.as_ref().is_some_and(|d| !d.devices.is_empty()) {
        // Old clients could save a removal they were never allowed to
        // sign. Discard it before looking for the app's real rotation
        // work. An app rotation by itself has no removal targets.
        let chain = crate::account::chain::load_chain(inner, &id.account_id()).await?;
        let Some(chain) = chain else {
            return Ok(());
        };
        if !can_remove(inner, &chain, &id.device_id()) {
            save_revoke_duty(inner, None).await?;
            pending = None;
        }
    }
    let duty = match pending {
        Some(duty) => duty,
        None => match app_rotation_duty(inner, &id).await {
            Ok(Some(duty)) => duty,
            Err(Error::Store(e)) => return Err(Error::Store(e)),
            _ => return Ok(()),
        },
    };
    match run_revoke(inner, &id, duty, &[]).await {
        Err(Error::Store(e)) => Err(Error::Store(e)),
        _ => Ok(()),
    }
}

/// Use the signed chain to identify work left for another device. A
/// recoverable app generation is also exposed to the old primary until
/// the first primary rotation after removal, even if enrolled in between.
fn rotations_due(chain: &AccountState) -> Vec<KeyId> {
    let primary = chain.primary_key_id();
    let last_removal = chain
        .devices()
        .filter_map(|d| {
            d.removed_n
                .filter(|_| chain.device_held_key(&d.device_id, &primary, 0))
        })
        .max();
    let safe_primary = last_removal.and_then(|removed| {
        chain
            .key(&primary)?
            .generations
            .iter()
            .find(|g| g.introduced_n > removed)
            .map(|g| g.introduced_n)
    });
    let mut order: Vec<_> = chain
        .keys()
        .filter(|k| {
            if k.plaintext_only() {
                return false;
            }
            let current = k.current();
            current.holders.keys().any(|d| !chain.device_current(d))
                || (k.recoverable
                    && !k.primary
                    && last_removal.is_some()
                    && safe_primary.is_none_or(|n| current.introduced_n < n))
        })
        .map(|k| k.key_id)
        .collect();
    order.sort_by_key(|k| (*k != primary, *k));
    order
}

/// A primary reader may lack permission to sign an app rotation.
/// The app itself finishes it, including reconciliation after a crash.
async fn app_rotation_duty(inner: &Inner, id: &Identity) -> Result<Option<RevokeDuty>, Error> {
    let me = id.device_id();
    let Some(mut chain) = inner.chain(&id.account_id()) else {
        return Ok(None);
    };
    let now = inner.now_ms();
    let hint = inner.account_hint.get();
    let needs_refresh = hint.is_some_and(|(len, _)| len > chain.len());
    // Older servers omit the hint. Poll at most once per minute, only
    // for devices holding an app key, including when realtime is idle.
    let stale = hint.is_none_or(|(_, at)| now.saturating_sub(at) >= 60_000);
    if needs_refresh
        || (stale
            && chain
                .keys()
                .any(|k| !k.primary && !k.plaintext_only() && chain.holds_key(&me, &k.key_id)))
    {
        chain = crate::account::onboard::own_chain(inner).await?;
        inner.account_hint.set(Some((chain.len(), now)));
    }
    let primary = chain.primary_key_id();
    let due = rotations_due(&chain);
    if due.contains(&primary) || !due.iter().any(|key| chain.holds_key(&me, key)) {
        return Ok(None);
    }
    let duty = RevokeDuty {
        devices: Vec::new(),
        put_blob: false,
        primary_gen: chain
            .current_generation(&primary)
            .ok_or_else(|| Error::Protocol("no primary key".into()))?
            .generation,
    };
    save_revoke_duty(inner, Some(&duty)).await?;
    Ok(Some(duty))
}

/// C-14.4 steps 1–4 for the devices of `duty`, under the account lock. Every step is
/// derived from the verified chain and keyrings, so re-running it after any interruption
/// finishes what is left: step 1 skips devices already removed, step 2 rotates the keys a
/// removed device still holds at their current generation, step 3 is owed while the
/// primary generation is above the duty's, and step 4 posts an `account-key` entry in every
/// space of the account whose record for it is stale. The duty is deleted once all of it
/// is done; a transient failure leaves it for the next resumption and is returned.
async fn run_revoke(
    inner: &Inner,
    id: &Rc<Identity>,
    mut duty: RevokeDuty,
    requested: &[DeviceId],
) -> Result<RevokeOutcome, Error> {
    let account = id.account_id();
    let me = id.device_id();
    let devices = duty.devices.clone();
    // Step 1.
    let mut chain = crate::account::onboard::own_chain(inner).await?;
    for d in &devices {
        if !chain.device_current(d) {
            continue;
        }
        chain = append_entry(
            inner,
            &account,
            Auth::Session,
            &EntrySigner::Device(me, &id.creds.keys.sig),
            |_| Ok(remove_device_body(d)),
        )
        .await?;
    }
    // Step 2: keys a removed device holds at their current generation; primary first.
    let primary = chain.primary_key_id();
    let mut unrotated = Vec::new();
    let mut without_holder = Vec::new();
    for k in rotations_due(&chain) {
        let info = chain
            .key(&k)
            .ok_or_else(|| Error::Protocol("unknown account key".into()))?;
        let cur = info.current();
        // An app must wait for a fresh primary before making a new copy.
        // Do not let a background app duty take over a primary rotation.
        if (k == primary && !duty.put_blob)
            || (k != primary
                && info.recoverable
                && chain
                    .current_generation(&primary)
                    .is_some_and(|g| g.holders.keys().any(|d| !chain.device_current(d))))
        {
            continue;
        }
        let Some(old) = id
            .akey(&k, cur.generation)
            .filter(|_| chain.holds_key(&me, &k))
        else {
            // A previous, unrelated removal can still need another
            // holder's help. Report only what the caller just removed.
            if requested.iter().any(|d| {
                cur.holders.contains_key(d)
                    || (info.recoverable
                        && !info.primary
                        && chain.device_held_key(d, &primary, 0)
                        && chain
                            .device(d)
                            .and_then(|device| device.removed_n)
                            .is_some_and(|n| cur.introduced_n < n))
            }) {
                unrotated.push(k);
                if !cur.holders.keys().any(|d| chain.device_current(d)) {
                    without_holder.push(k);
                }
            }
            continue;
        };
        let new_kp = Rc::new(KemKeyPair::generate()?);
        let nk = new_kp.clone();
        chain = append_entry(
            inner,
            &account,
            Auth::Session,
            &EntrySigner::Device(me, &id.creds.keys.sig),
            |c| rotate_body(c, id, &k, &old, &nk, &devices),
        )
        .await?;
        let g = chain
            .current_generation(&k)
            .filter(|g| g.public == *new_kp.public_key())
            .map(|g| g.generation)
            .ok_or_else(|| Error::Protocol("rotation not in the chain".into()))?;
        let mut b = WriteBatch::default();
        crate::account::put_akey(&mut b, &k, g, &new_kp);
        inner.db.commit(b).await?;
        id.akeys.borrow_mut().insert((k, g), new_kp.clone());
    }
    // Step 3: a new master blob for a new primary seed (any primary holder, C-22 SI-10).
    let pg = chain
        .current_generation(&primary)
        .map(|g| g.generation)
        .ok_or_else(|| Error::Protocol("no primary key".into()))?;
    if duty.put_blob && pg > duty.primary_gen {
        if let Some(kp) = id.akey(&primary, pg) {
            let mk = chain
                .master_kem_public()
                .ok_or_else(|| Error::Protocol("account without a master KEM key".into()))?;
            let blob = seal_blob(
                mk,
                &MasterBlobHeader {
                    account_id: account.0,
                    key_id: primary.0,
                    generation: pg,
                },
                kp.seed(),
            )?;
            inner.api.master_blob_put(blob).await?;
        }
        duty.put_blob = false;
        save_revoke_duty(inner, Some(&duty)).await?;
    }
    // Step 4, over every space of the account (not only the followed ones).
    let incomplete_spaces = reconcile_account_keys(inner, id, &chain).await?;
    if incomplete_spaces.is_empty() {
        save_revoke_duty(inner, None).await?;
    }
    unrotated.sort();
    let unrecoverable = chain
        .keys()
        .filter(|k| {
            chain.reads_via_primary(&me, &k.key_id)
                && id.akey(&k.key_id, k.current().generation).is_none()
        })
        .map(|k| k.key_id)
        .collect();
    Ok(RevokeOutcome {
        unrotated,
        without_holder,
        unrecoverable,
        incomplete_spaces,
    })
}

/// C-14.4 step 4 (spec 4.2, 7.3): pages through every space of the account (`GET
/// /v1/spaces` without a namespace filter), verifies each keyring, and wherever this
/// account's record names a key generation older than the chain's current one, or a chain
/// length at which a removed device is still valid (C-6.7), appends an `account-key` entry
/// {current generation and public, `chain_len` = own chain length}; where the generation
/// changed and this account is a direct admin, the same request carries an epoch rotation
/// of the space and its descendants. Keys this device does not hold at their current
/// generation are left to a holder. Spaces that fail are skipped and the walk goes on; the
/// first transient failure (C-17.4) is returned at the end. Other failures are
/// reported as incomplete. In both cases the duty stays durable until a clean pass.
async fn reconcile_account_keys(
    inner: &Inner,
    id: &Rc<Identity>,
    chain: &fsync_proto::chain::state::AccountState,
) -> Result<Vec<SpaceId>, Error> {
    let account = id.account_id();
    let mut all = Vec::new();
    let mut after: Option<String> = None;
    loop {
        let page = inner
            .api
            .spaces_page(None, after.as_deref(), crate::config::SPACE_PAGE_LIMIT)
            .await?;
        all.extend(page.items);
        match page.next {
            Some(n) => after = Some(n),
            None => break,
        }
    }
    let mut first_err: Option<Error> = None;
    let mut incomplete = Vec::new();
    for sum in all {
        match reconcile_space(inner, id, chain, &account, &sum).await {
            Ok(()) => {}
            Err(Error::Store(e)) => return Err(Error::Store(e)),
            Err(e) if transient(&e) => {
                first_err.get_or_insert(e);
            }
            Err(_) => incomplete.push(sum.space_id),
        }
    }
    match first_err {
        Some(e) => Err(e),
        None => Ok(incomplete),
    }
}

async fn reconcile_space(
    inner: &Inner,
    id: &Rc<Identity>,
    chain: &fsync_proto::chain::state::AccountState,
    account: &fsync_proto::ids::AccountId,
    sum: &fsync_proto::api::SpaceSummary,
) -> Result<(), Error> {
    let s = sum.space_id;
    let cell = if let Some(c) = inner.space_cell(&s) {
        c
    } else {
        // A space outside the followed set is tracked so we can verify and
        // extend its keyring. A listing or promotion may already have added it.
        let _listing = inner.list_lock.lock().await;
        let _installing = inner.install_lock.lock().await;
        if let Some(c) = inner.space_cell(&s) {
            c
        } else {
            let mut r = SpaceRecord::new(sum.namespace.clone(), sum.owner, sum.parent);
            r.followed = false;
            let mut b = WriteBatch::default();
            put_rec(&mut b, table::SPACE, s.0.to_vec(), &r);
            inner.db.commit(b).await?;
            let c = SpaceCell::new(s, r);
            inner.spaces.borrow_mut().insert(s, c.clone());
            c
        }
    };
    cell.check_not_faulted()?;
    if cell.rec().keyring_n < i64::from(sum.keyring_n) || cell.view().is_none() {
        let _state = cell.state.lock().await;
        let r = crate::keyring::fetch_keyring(inner, &cell).await;
        crate::log::guard(inner, &cell, r).await?;
    }
    let Some(v) = cell.view() else {
        return Err(Error::KeyUnavailable);
    };
    let Some(r) = v
        .state
        .member_at(v.state.len(), &MemberId::from(*account))
        .cloned()
    else {
        return Ok(());
    };
    let Some(cur) = chain.current_generation(&r.key_id) else {
        return Err(Error::KeyUnavailable);
    };
    let rotated = r.key_gen < cur.generation;
    let removed_valid = chain
        .devices()
        .any(|d| d.removed_n.is_some_and(|n| n >= r.chain_len));
    if !rotated && !removed_valid {
        return Ok(());
    }
    if !chain.holds_key(&id.device_id(), &r.key_id) {
        // A reader without a direct grant cannot update this membership.
        return Ok(());
    }
    if id.akey(&r.key_id, cur.generation).is_none() {
        return Err(Error::KeyUnavailable);
    }
    let body = KeyringBody::AccountKey(AccountKeyBody {
        key_id: r.key_id,
        public: Bytes(cur.public.as_bytes().to_vec()),
        key_gen: cur.generation,
        chain_len: chain.len(),
    });
    let admin = r.role.is_admin() && !r.inherited && rotated;
    rotate(inner, s, vec![body], admin).await
}

/// A `rotate-key` of `k` (C-14.4 step 2): a fresh pair, generation + 1, grants to every
/// remaining holder, `wrapped_to_primary` for a recoverable non-primary key, and for the
/// primary the `rewraps` of every recoverable key (encoding.md E-5.2).
fn rotate_body(
    c: &fsync_proto::chain::state::AccountState,
    id: &Identity,
    k: &KeyId,
    old: &KemKeyPair,
    new: &KemKeyPair,
    removed: &[DeviceId],
) -> Result<ChainBody, Error> {
    let account = id.account_id();
    let info = c
        .key(k)
        .ok_or_else(|| Error::Protocol("unknown account key".into()))?;
    let cur = info.current();
    if old.public_key() != &cur.public {
        return Err(Error::Protocol(
            "account key changed during rotation".into(),
        ));
    }
    let generation = cur.generation + 1;
    let seed = new.seed().expose_secret();
    let mut grants = Vec::new();
    for d in cur.holders.keys() {
        if removed.contains(d) || !c.device_current(d) {
            continue;
        }
        let dev = c
            .device(d)
            .ok_or_else(|| Error::Protocol("holder without device".into()))?;
        grants.push(HolderGrant {
            device_id: *d,
            wrapped_private: Bytes(kem_wrap(
                &dev.dkem_public,
                seed,
                &KemWrapAd::AccountKeyToDevice {
                    account_id: account.0,
                    key_id: k.0,
                    generation,
                    device_id: d.0,
                },
            )?),
        });
    }
    grants.sort_by_key(|g| g.device_id);
    let primary_id = c.primary_key_id();
    let (rewraps, wrapped_to_primary) = if *k == primary_id {
        // The signed chain requires exactly one entry per recoverable key.
        // Repair broken recovery copies from a verified local grant if
        // available. Otherwise preserve the opaque copy and report the
        // missing key, without blocking revocation of every other device.
        let mut rw = Vec::new();
        for r in c.keys().filter(|x| x.recoverable && !x.primary) {
            let rc = r.current();
            let kp = id
                .akey(&r.key_id, rc.generation)
                .filter(|kp| kp.public_key() == &rc.public)
                .or_else(|| crate::account::app_key(c, r, old).map(Rc::new));
            let wrapped = if let Some(pair) = kp {
                Bytes(kem_wrap(
                    new.public_key(),
                    pair.seed().expose_secret(),
                    &KemWrapAd::AccountKeyToPrimary {
                        account_id: account.0,
                        key_id: r.key_id.0,
                        generation: rc.generation,
                        primary_generation: generation,
                    },
                )?)
            } else {
                rc.wrapped_to_primary
                    .as_ref()
                    .ok_or_else(|| Error::Protocol("missing recovery copy".into()))?
                    .0
                    .clone()
            };
            rw.push(RecoveryWrap {
                key_id: r.key_id,
                wrapped,
                generation: rc.generation,
            });
        }
        rw.sort_by_key(|r| r.key_id);
        (rw, None)
    } else if info.recoverable {
        let p = c
            .current_generation(&primary_id)
            .ok_or_else(|| Error::Protocol("no primary key".into()))?;
        (
            Vec::new(),
            Some(Bytes(kem_wrap(
                &p.public,
                seed,
                &KemWrapAd::AccountKeyToPrimary {
                    account_id: account.0,
                    key_id: k.0,
                    generation,
                    primary_generation: p.generation,
                },
            )?)),
        )
    } else {
        (Vec::new(), None)
    };
    Ok(ChainBody::RotateKey(RotateKeyBody {
        grants,
        key_id: *k,
        public: Bytes(new.public_key().as_bytes().to_vec()),
        rewraps,
        generation,
        wrapped_to_primary,
    }))
}

#[cfg(test)]
mod tests;
