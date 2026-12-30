//! What a service keeps when its direct grant of a mounted space expires while a wider
//! grant above still covers that space (Implementation note client-27). The direct record
//! gives way to an ordinary inherited copy, so later changes above still reach it.

use fsync_proto::ErrorCode;
use fsync_proto::ids::{MemberId, SpaceId};
use fsync_proto::keyring::{KeyringBody, MemberAdd, MemberBody, MemberRecord};

use super::{ROTATE, admin_check, nearest_grant, parent_mount, prepare};
use crate::error::Error;
use crate::inner::Inner;
use crate::keyring::change::{Built, Draft, direct_member, push_epoch};

/// Mounts are at most 16 deep. The bound only stops a corrupt parent cycle.
const DEPTH: usize = 64;

/// The access that a member's direct record of a mounted space hides.
pub(crate) enum Above {
    /// None, or none that this device can see. A parent without a record of the member
    /// ends the search, since an admin may have removed it there.
    None,
    /// The nearest direct grant above, which has not expired.
    Live(MemberRecord),
    /// Not known yet. A nearer expired grant has to be settled first, or the parent has
    /// not been verified.
    Unsettled,
}

/// Looks up the verified keyrings above `s`. `now` is in Unix seconds.
pub(crate) fn above(inner: &Inner, s: &SpaceId, member: &MemberId, now: u64) -> Above {
    let mut lapsed = false;
    for p in parents(inner, s) {
        let Some(cell) = inner.space_cell(&p).filter(|c| c.rec.borrow().followed) else {
            return Above::None;
        };
        let Some(view) = cell.view().filter(|_| !cell.is_faulted()) else {
            return Above::Unsettled;
        };
        match view.state.member_at(view.state.len(), member) {
            None => return Above::None,
            Some(r) if r.inherited => {}
            // The server refuses a record that expires before it is written.
            Some(r) if r.expires.is_some_and(|t| t <= now.saturating_add(1)) => lapsed = true,
            Some(_) if lapsed => return Above::Unsettled,
            Some(r) => return Above::Live(r.clone()),
        }
    }
    Above::None
}

/// The spaces `s` is mounted beneath, nearest first.
pub(crate) fn parents(inner: &Inner, s: &SpaceId) -> Vec<SpaceId> {
    let mut out = Vec::new();
    let mut cur = *s;
    while out.len() < DEPTH
        && let Some(p) = inner.space_cell(&cur).and_then(|c| c.rec.borrow().parent)
    {
        out.push(p);
        cur = p;
    }
    out
}

/// Like [`above`], after verifying the spaces it reads, so it does not follow a grant
/// removed since.
pub(crate) async fn verified_above(
    inner: &Inner,
    s: &SpaceId,
    member: &MemberId,
    now: u64,
) -> Result<Above, Error> {
    for p in parents(inner, s) {
        let Some(cell) = inner
            .space_cell(&p)
            .filter(|c| c.rec.borrow().followed && !c.is_faulted())
        else {
            break;
        };
        match crate::sync_loop::catch_up(inner, &cell).await {
            Ok(()) => {}
            // A former member of the parent only has an old copy of its keyring.
            Err(Error::NotFound) => return Ok(Above::None),
            Err(e) if matches!(e.code(), Some(ErrorCode::NotMember | ErrorCode::NotFound)) => {
                return Ok(Above::None);
            }
            Err(e) => return Err(e),
        }
        let copied = cell.view().is_some_and(|v| {
            v.state
                .member_at(v.state.len(), member)
                .is_some_and(|r| r.inherited)
        });
        if !copied && !matches!(above(inner, s, member, now), Above::Unsettled) {
            break;
        }
    }
    Ok(above(inner, s, member, now))
}

/// Replaces the direct record of `member` in `s`, and the copies beneath that follow it,
/// with inherited copies of `grant` as returned by [`above`]. One request removes, rotates
/// and adds, so the member never gets more than `grant` or loses the space in between.
///
/// A rotation is enough even if `grant` has no retained history. Every epoch reachable
/// from the new one was already wrapped to the member or is covered by `grant`: the break
/// that starts a current-only record in `s` still separates it from older epochs.
///
/// `check` runs on the record being replaced. [`Error::NotFound`] means that it or `grant`
/// changed and nothing was sent. A server from before this rule refuses the request.
pub(crate) async fn fall_back(
    inner: &Inner,
    s: SpaceId,
    member: MemberId,
    grant: MemberRecord,
    now: u64,
    check: impl Fn(&MemberRecord) -> Result<(), Error>,
) -> Result<(), Error> {
    let id = inner.ready_identity()?;
    prepare(inner, &s).await?;
    let copy = MemberRecord {
        inherited: true,
        first_epoch: 0,
        link: None,
        ..grant.clone()
    };
    crate::keyring::change::run(inner, s, true, async |inner, descs| {
        let cell = inner.space_cell(&s).ok_or(Error::NotFound)?;
        let d0 = Draft::of(&cell)?;
        admin_check(inner, &d0, &id)?;
        check(&direct_member(&d0, &member).ok_or(Error::NotFound)?)?;
        if !matches!(above(inner, &s, &member, now), Above::Live(r) if r == grant) {
            return Err(Error::NotFound);
        }
        let mut drafts: Vec<Draft> = Vec::new();
        let mut replace = vec![d0];
        for d in descs {
            let Some(c) = inner.space_cell(d) else {
                continue;
            };
            let dd = Draft::of(&c)?;
            // A nearer direct grant keeps its own subtree.
            if dd
                .state
                .member_at(dd.state.len(), &member)
                .is_some_and(|r| r.inherited)
                && nearest_grant(inner, &s, d, &member, None).is_none()
            {
                replace.push(dd);
            }
        }
        for mut d in replace {
            d.push(
                inner,
                KeyringBody::Member(MemberBody::Remove { member }),
                &id,
            )?;
            let mount = parent_mount(&drafts, inner, &d.space);
            push_epoch(inner, &id, &mut d, ROTATE, mount).await?;
            d.push(
                inner,
                KeyringBody::Member(MemberBody::Add(MemberAdd {
                    wraps: Vec::new(),
                    record: copy.clone(),
                    invite_id: None,
                })),
                &id,
            )?;
            drafts.push(d);
        }
        Ok(Built {
            drafts,
            batches: Vec::new(),
        })
    })
    .await
}
