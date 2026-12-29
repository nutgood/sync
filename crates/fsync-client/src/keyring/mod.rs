//! Keyrings: fetch, verify (proto `KeyringState` with the C-6.7 device validity), pin,
//! client-side L2 and anchor checks, and the item-1 commit (client.md C-8.1–C-8.3, C-5.3).

pub(crate) mod build;
pub(crate) mod change;
pub(crate) mod keys;

use std::rc::Rc;
use std::sync::Arc;

use fsync_proto::ErrorCode;
use fsync_proto::chain::state::AccountState;
use fsync_proto::codec::{DecodeError, Encode, from_slice, split_seq};
use fsync_proto::ids::{self, AccountId, EntryHash, HEAD_0, Head, MemberId, SpaceId};
use fsync_proto::keyring::state::{
    Applied, AppliedEntry, AtMinChainLen, KeyRefError, KeyringError, KeyringState, SignerError,
    check_key_ref_for, check_mounted_genesis_any,
};
use fsync_proto::keyring::{History, KeyringBody, KeyringEntry, MemberBody, MemberRecord};
use futures::future::LocalBoxFuture;

use crate::account::chain::{Validity, device_validity, fetch_chain, load_chain};
use crate::api::Auth;
use crate::error::{Error, TamperCheck, TamperReport};
use crate::host::WriteBatch;
use crate::inner::{Inner, KeyringView, SpaceCell};
use crate::keyring::keys::Deriver;
use crate::store::{
    BreakDuty, LastCheckpoint, SpaceRecord, anchor_check_key, epoch_key, keyring_key, put_rec,
    seq_key, table,
};

/// Maps a keyring verification failure to its tamper check (C-8.2 last paragraph).
pub(crate) fn keyring_check(e: &KeyringError) -> TamperCheck {
    match e {
        KeyringError::Malformed(DecodeError::Invalid(m)) if m.contains("never inherited") => {
            TamperCheck::KeyringRule
        }
        KeyringError::Malformed(_) | KeyringError::Suite => TamperCheck::NonCanonical,
        KeyringError::Stale { .. } => TamperCheck::KeyringChain,
        KeyringError::WrongSpace => TamperCheck::WrongSpace,
        KeyringError::Signer(SignerError::ChainTooShort { .. }) => TamperCheck::KeyringRule,
        KeyringError::Signer(_) => TamperCheck::DeviceNotValid,
        KeyringError::BadSignature => TamperCheck::KeyringSignature,
        KeyringError::NotAdmin => TamperCheck::KeyringAuthority,
        KeyringError::Rule(_) => TamperCheck::KeyringRule,
    }
}

fn tamper(s: &SpaceId, n: u32, check: TamperCheck, detail: impl Into<String>) -> Error {
    Error::tamper(TamperReport::space(*s, check, detail).at_n(n))
}

/// A signer lookup over the client's pinned chains (C-6.7).
fn lookup(inner: &Inner) -> AtMinChainLen<impl Fn(&AccountId) -> Option<Arc<AccountState>> + '_> {
    AtMinChainLen(move |a: &AccountId| inner.chain(a))
}

/// Rebuilds the keyring view of a space from table 6 at open (C-8.3: "restored ... or
/// rebuilt from table 6"). The chains it needs are loaded from the store.
pub(crate) async fn load_view(inner: &Inner, s: &SpaceId) -> Result<Option<KeyringView>, Error> {
    let rows = inner.db.scan_prefix(table::KEYRING, &s.0).await?;
    if rows.is_empty() {
        return Ok(None);
    }
    let corrupt = |m: String| Error::Store(crate::host::StoreError::Corrupt(m));
    let mut state: Option<KeyringState> = None;
    let mut entries = Vec::with_capacity(rows.len());
    for (_, raw) in rows {
        let req = match &state {
            None => KeyringState::genesis_signer_requirement(&raw),
            Some(st) => st.signer_requirement(&raw),
        }
        .map_err(|e| corrupt(format!("stored keyring: {e}")))?;
        load_chain(inner, &req.account).await?;
        let look = lookup(inner);
        match &mut state {
            None => {
                let (st, _) = KeyringState::genesis(&raw, &look)
                    .map_err(|e| corrupt(format!("stored keyring: {e}")))?;
                state = Some(st);
            }
            Some(st) => {
                st.apply(&raw, &look)
                    .map_err(|e| corrupt(format!("stored keyring: {e}")))?;
            }
        }
        let e: KeyringEntry = from_slice(&raw).map_err(|e| corrupt(format!("{e}")))?;
        entries.push(Rc::new(e));
    }
    let Some(state) = state else {
        return Ok(None);
    };
    if state.space_id() != *s {
        return Err(corrupt("stored keyring of another space".into()));
    }
    Ok(Some(KeyringView { state, entries }))
}

/// C-8.1: fetches entries after the pin (`after = keyring_n - 1`), checks the first one is
/// the pinned entry, and verifies and commits the rest. Called with the space mutex held.
/// Returns whether the pin advanced.
///
/// The server returns at most [`SERVED_PAGE_MAX`](crate::config::SERVED_PAGE_MAX) entries per
/// response and stops early before 16 MiB (server.md S-10.5.4 "client repeats",
/// implementation note server-review-1), so a short response is not the end: another
/// request follows after its last entry until a response is empty. The settled prefix of
/// every page is committed as it arrives; an unsettled tail (a removal run or history-less
/// add whose epoch is on the next page) is carried over.
pub(crate) async fn fetch_keyring(inner: &Inner, cell: &SpaceCell) -> Result<bool, Error> {
    let s = cell.id;
    let rec = cell.rec();
    let mut after = if rec.keyring_n >= 1 {
        Some((rec.keyring_n - 1) as u32)
    } else {
        None
    };
    let mut first_page = true;
    let mut carry: Vec<Vec<u8>> = Vec::new();
    let mut advanced = false;
    loop {
        let body = inner.api.keyring_get(&s, after, cell.base()).await?;
        let raw = split_seq(&body).map_err(|e| {
            tamper(
                &s,
                0,
                TamperCheck::NonCanonical,
                format!("keyring response: {e}"),
            )
        })?;
        if raw.is_empty() && !(first_page && rec.keyring_n >= 0) {
            // An empty response ends the server's tail. A removal run or a history-less
            // add commits atomically with its epoch (server.md S-9.3 step 8), so a tail
            // that ends pending withholds that epoch (C-8.2: `KeyringRule`).
            if let Some(b) = carry.first() {
                let n = from_slice::<KeyringEntry>(b).map(|e| e.n).unwrap_or(0);
                return Err(tamper(
                    &s,
                    n,
                    TamperCheck::KeyringRule,
                    "removal run or history-less member add served without its epoch",
                ));
            }
            return Ok(advanced);
        }
        if let Some(last) = raw.last() {
            let e: KeyringEntry = from_slice(last)
                .map_err(|e| tamper(&s, 0, TamperCheck::NonCanonical, format!("entry: {e}")))?;
            if after.is_some_and(|x| e.n <= x) {
                return Err(tamper(
                    &s,
                    e.n,
                    TamperCheck::NonCanonical,
                    "keyring response does not advance past `after`",
                ));
            }
            after = Some(e.n);
        }
        let mut new: &[&[u8]] = &raw;
        if first_page && rec.keyring_n >= 0 {
            // Step 2: the first entry is the pinned one; empty = rollback.
            let pinned = rec.keyring_n as u32;
            let Some(first) = raw.first() else {
                return Err(tamper(
                    &s,
                    pinned,
                    TamperCheck::KeyringRollback,
                    "server returned no entry at the pinned index",
                ));
            };
            let e: KeyringEntry = from_slice(first).map_err(|e| {
                tamper(&s, pinned, TamperCheck::NonCanonical, format!("entry: {e}"))
            })?;
            if e.n != pinned || ids::keyring_entry_hash(first) != rec.keyring_hash {
                return Err(tamper(
                    &s,
                    pinned,
                    TamperCheck::KeyringFork,
                    format!("entry {} differs from the pinned entry {pinned}", e.n),
                ));
            }
            new = &raw[1..];
        }
        first_page = false;
        let mut owned = std::mem::take(&mut carry);
        owned.extend(new.iter().map(|b| b.to_vec()));
        let (adv, pending) = commit_entries(inner, cell, &owned).await?;
        advanced |= adv;
        if let Some(n) = pending {
            // Entries from `n` on are verified but not settled yet.
            for b in owned {
                let e: KeyringEntry = from_slice(&b)
                    .map_err(|e| tamper(&s, n, TamperCheck::NonCanonical, format!("entry: {e}")))?;
                if e.n >= n {
                    carry.push(b);
                }
            }
        }
    }
}

/// C-8.1 step 3: a server summary below the pin, or at it with another hash.
pub(crate) fn check_summary_keyring(
    s: &SpaceId,
    rec: &SpaceRecord,
    keyring_n: u32,
    keyring_hash: &EntryHash,
) -> Result<(), Error> {
    if rec.keyring_n < 0 {
        return Ok(());
    }
    let pinned = rec.keyring_n as u32;
    if keyring_n < pinned {
        return Err(tamper(
            s,
            pinned,
            TamperCheck::KeyringRollback,
            format!("server reports keyring_n {keyring_n} below the pinned {pinned}"),
        ));
    }
    if keyring_n == pinned && *keyring_hash != rec.keyring_hash {
        return Err(tamper(
            s,
            pinned,
            TamperCheck::KeyringFork,
            "server reports another hash at the pinned index",
        ));
    }
    Ok(())
}

/// Verifies entries pushed by the realtime channel (`KEYRING`): entries at or below the
/// pin must equal the verified ones (fork otherwise); the rest are verified.
pub(crate) async fn apply_pushed(
    inner: &Inner,
    cell: &SpaceCell,
    raw: Vec<Vec<u8>>,
) -> Result<bool, Error> {
    let s = cell.id;
    let rec = cell.rec();
    let mut new = Vec::new();
    for b in raw {
        let e: KeyringEntry = from_slice(&b)
            .map_err(|e| tamper(&s, 0, TamperCheck::NonCanonical, format!("entry: {e}")))?;
        if i64::from(e.n) <= rec.keyring_n {
            let view = cell.view();
            let known = view.as_ref().map(|v| v.state.hash_at(e.n));
            if known != Some(ids::keyring_entry_hash(&b)) {
                return Err(tamper(
                    &s,
                    e.n,
                    TamperCheck::KeyringFork,
                    "pushed entry differs from the verified one",
                ));
            }
            continue;
        }
        if new.is_empty() && i64::from(e.n) != rec.keyring_n + 1 {
            // A gap after the pin (e.g. a lagged connection): read the tail instead.
            return fetch_keyring(inner, cell).await;
        }
        new.push(b);
    }
    if new.is_empty() {
        return Ok(false);
    }
    // Backlog pushes are split at 1,000 entries (server.md S-11.4), so a push may end
    // inside a removal run; the whole tail is then read over HTTP, where ending pending is
    // tamper.
    match commit_entries(inner, cell, &new).await? {
        (advanced, None) => Ok(advanced),
        (_, Some(_)) => fetch_keyring(inner, cell).await,
    }
}

/// Result of verifying a run of entries without committing.
pub(crate) struct Verified {
    /// View after the last settled entry (no pending removal run / history-less add).
    pub view: KeyringView,
    /// Entries (raw) that settled, with their effects.
    pub settled: Vec<(Vec<u8>, AppliedEntry)>,
}

/// C-8.2 per-entry checks for `raw` (entries after the current view, in order).
/// `cross_checks` enables the checks that read the parent's keyring (disabled for the
/// nested verification of a parent).
pub(crate) fn verify_entries<'a>(
    inner: &'a Inner,
    s: SpaceId,
    base: Option<KeyringView>,
    raw: &'a [Vec<u8>],
    cross_checks: bool,
) -> LocalBoxFuture<'a, Result<Verified, Error>> {
    Box::pin(async move {
        let mut cur = base.clone();
        let mut settled_view = base;
        let mut settled: Vec<(Vec<u8>, AppliedEntry)> = Vec::new();
        let mut run: Vec<(Vec<u8>, AppliedEntry)> = Vec::new();
        for b in raw {
            let entry: KeyringEntry = from_slice(b).map_err(|e| {
                let check = keyring_check(&KeyringError::Malformed(e.clone()));
                tamper(&s, 0, check, format!("entry: {e}"))
            })?;
            let n = entry.n;
            // Signer device validity (C-6.7, with k = n).
            let req = match &cur {
                None => KeyringState::genesis_signer_requirement(b),
                Some(v) => v.state.signer_requirement(b),
            }
            .map_err(|e| tamper(&s, n, keyring_check(&e), format!("entry: {e}")))?;
            match device_validity(inner, &req.account, &req.device, req.min_chain_len).await? {
                Validity::Valid(_) => {}
                Validity::ChainTooShort => {
                    return Err(tamper(
                        &s,
                        n,
                        TamperCheck::KeyringRule,
                        "chain shorter than the keyring requires",
                    ));
                }
                Validity::NotValid => {
                    return Err(tamper(
                        &s,
                        n,
                        TamperCheck::DeviceNotValid,
                        "signing device not valid at this keyring prefix",
                    ));
                }
            }
            let look = lookup(inner);
            // A signer whose device does not hold the named key in the pinned chain may
            // have been granted it later: refetch that chain once (proto `KeyNotHeld`).
            let applied0 = match &cur {
                None => KeyringState::genesis(b, &look).map(|_| ()),
                Some(v) => v.state.clone().apply(b, &look).map(|_| ()),
            };
            if let Err(KeyringError::Signer(SignerError::KeyNotHeld)) = applied0 {
                fetch_chain(inner, &req.account, Auth::Session).await?;
            }
            let (state, applied) = match &cur {
                None => {
                    let (st, a) = KeyringState::genesis(b, &look)
                        .map_err(|e| tamper(&s, n, keyring_check(&e), format!("{e}")))?;
                    if st.space_id() != s {
                        return Err(tamper(
                            &s,
                            n,
                            TamperCheck::WrongSpace,
                            "genesis of another space",
                        ));
                    }
                    (st, a)
                }
                Some(v) => {
                    let mut st = v.state.clone();
                    let a = st
                        .apply(b, &look)
                        .map_err(|e| tamper(&s, n, keyring_check(&e), format!("{e}")))?;
                    (st, a)
                }
            };
            let mut entries = cur.map(|v| v.entries).unwrap_or_default();
            entries.push(Rc::new(entry.clone()));
            let view = KeyringView { state, entries };
            // Client L2 checks (C-8.2).
            check_key_refs(view.state.confidentiality(), inner, &s, &entry, &applied).await?;
            if cross_checks {
                check_parent_rules(inner, &s, &view, &entry).await?;
            }
            run.push((b.clone(), applied));
            if !view.state.pending_epoch() {
                settled.append(&mut run);
                settled_view = Some(view.clone());
            }
            cur = Some(view);
        }
        let view = settled_view.ok_or_else(|| {
            // Nothing settled and no base: the genesis itself cannot be pending, so this
            // only happens for an empty input.
            Error::Protocol("no keyring entries".into())
        })?;
        Ok(Verified { view, settled })
    })
}

/// (L2, client) account-key references (C-8.2): checked against the subject's chain
/// whenever this client holds it.
async fn check_key_refs(
    profile: fsync_proto::Confidentiality,
    inner: &Inner,
    s: &SpaceId,
    entry: &KeyringEntry,
    applied: &AppliedEntry,
) -> Result<(), Error> {
    let mut refs: Vec<(AccountId, MemberRecord)> = Vec::new();
    let mut ak: Option<(AccountId, fsync_proto::keyring::AccountKeyBody)> = None;
    match (&applied.applied, &entry.body) {
        (Applied::Genesis { members, .. }, _) => {
            for m in members {
                if m.kind.is_account() {
                    refs.push((AccountId::from(m.member), m.clone()));
                }
            }
        }
        (Applied::MemberAdd { record, .. }, _) if record.kind.is_account() => {
            refs.push((AccountId::from(record.member), record.clone()));
        }
        (Applied::MemberChange { after, .. }, _) if after.kind.is_account() => {
            refs.push((AccountId::from(after.member), after.clone()));
        }
        (Applied::AccountKey { account_id, .. }, KeyringBody::AccountKey(b)) => {
            ak = Some((*account_id, b.clone()));
        }
        _ => {}
    }
    let n = entry.n;
    for (a, r) in refs {
        check_one_ref(
            profile,
            inner,
            s,
            n,
            &a,
            &r.key_id,
            r.key_gen,
            r.chain_len,
            None,
        )
        .await?;
    }
    if let Some((a, b)) = ak {
        check_one_ref(
            profile,
            inner,
            s,
            n,
            &a,
            &b.key_id,
            b.key_gen,
            b.chain_len,
            Some(&b.public),
        )
        .await?;
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn check_one_ref(
    profile: fsync_proto::Confidentiality,
    inner: &Inner,
    s: &SpaceId,
    n: u32,
    a: &AccountId,
    key_id: &fsync_proto::ids::KeyId,
    key_gen: u32,
    chain_len: u32,
    public: Option<&[u8]>,
) -> Result<(), Error> {
    let Some(mut chain) = load_chain(inner, a).await? else {
        // A subject whose chain the client never needs is not fetched for this alone.
        return Ok(());
    };
    for attempt in 0..2 {
        match check_key_ref_for(profile, &chain, a, key_id, key_gen, chain_len, public) {
            Ok(_) => return Ok(()),
            Err(KeyRefError::ChainTooShort { .. }) if attempt == 0 => {
                chain = fetch_chain(inner, a, Auth::Session).await?;
            }
            Err(e) => {
                return Err(tamper(
                    s,
                    n,
                    TamperCheck::KeyringRule,
                    format!("account-key reference: {e}"),
                ));
            }
        }
    }
    Err(tamper(
        s,
        n,
        TamperCheck::KeyringRule,
        "account-key reference beyond the served chain",
    ))
}

/// Whether the server says that this device cannot read the space.
pub(crate) fn unreadable(e: &Error) -> bool {
    matches!(e, Error::NotFound)
        || matches!(
            e.code(),
            Some(ErrorCode::NotMember | ErrorCode::NotFound | ErrorCode::KeyNotHeld)
        )
}

/// The parent's keyring view, refreshed once from the server into a scratch state when
/// `refresh` (C-8.2: "refetch P's keyring once"). `None` when this device cannot read the
/// parent, including one its account was removed from: the known view then stops at the
/// removal and says nothing about later entries.
async fn parent_view(
    inner: &Inner,
    p: &SpaceId,
    refresh: bool,
) -> Result<Option<KeyringView>, Error> {
    let Some(cell) = inner.space_cell(p) else {
        return Ok(None);
    };
    let Some(v) = cell.view() else {
        return Ok(None);
    };
    if !refresh {
        return Ok(Some((*v).clone()));
    }
    match refreshed_parent(inner, &cell, &v).await {
        Err(e) if unreadable(&e) => Ok(None),
        r => r.map(Some),
    }
}

/// Reads the parent's keyring after `known` up to its end. A failed request is an error: it
/// proves nothing about the child, whose entry is verified again on the next sync. A
/// response that contradicts `known` or does not verify ends the read at the last verified
/// entry (the parent's own verification reports its problems).
async fn refreshed_parent(
    inner: &Inner,
    cell: &SpaceCell,
    known: &KeyringView,
) -> Result<KeyringView, Error> {
    let p = cell.id;
    let mut view = known.clone();
    let mut base = cell.base();
    let mut redirected = false;
    // C-8.1: `after = keyring_n - 1`, so the first served entry is the pinned one.
    let mut after = known.state.len().checked_sub(2);
    let mut pinned = true;
    let mut carry: Vec<Vec<u8>> = Vec::new();
    loop {
        let body = match inner.api.keyring_get(&p, after, base.clone()).await {
            // The parent's own sync stores the new address (C-17.4).
            Err(Error::Server {
                code: ErrorCode::WrongRegion,
                problem,
            }) if !redirected => {
                redirected = true;
                base = Some(crate::sync_loop::region_base(inner, problem.api.clone())?);
                continue;
            }
            r => r?,
        };
        let Ok(raw) = split_seq(&body) else {
            return Ok(view);
        };
        let mut new: &[&[u8]] = &raw;
        if pinned {
            pinned = false;
            if raw
                .first()
                .is_none_or(|f| ids::keyring_entry_hash(f) != known.state.head_hash())
            {
                return Ok(view);
            }
            new = &raw[1..];
        } else if raw.is_empty() {
            // Responses are capped, so only an empty one is the end (C-8.1).
            return Ok(view);
        }
        let mut page = std::mem::take(&mut carry);
        page.extend(new.iter().map(|b| b.to_vec()));
        let ver = match verify_entries(inner, p, Some(view.clone()), &page, false).await {
            Ok(ver) => ver,
            Err(Error::Tamper(_)) => return Ok(view),
            Err(e) => return Err(e),
        };
        // A removal run may continue in the next response.
        carry = page.split_off(ver.settled.len());
        view = ver.view;
        after = Some(view.state.len() - 1 + carry.len() as u32);
    }
}

/// (L2, client only) checks that read the parent's keyring (C-8.2): genesis copies the
/// parent's membership (C-22 SI-36) and every `ParentWrap.mount_public` is a genuine,
/// non-regressing mount key of the parent (C-22 SI-32).
async fn check_parent_rules(
    inner: &Inner,
    s: &SpaceId,
    view: &KeyringView,
    entry: &KeyringEntry,
) -> Result<(), Error> {
    let n = entry.n;
    match &entry.body {
        KeyringBody::Genesis(g) => {
            let Some(p) = g.parent else {
                return Ok(());
            };
            let Some(pv) = parent_view(inner, &p, false).await? else {
                return Ok(());
            };
            if check_mounted_genesis_any(g, &pv.state).is_ok() {
                return Ok(());
            }
            let Some(pv) = parent_view(inner, &p, true).await? else {
                return Ok(());
            };
            check_mounted_genesis_any(g, &pv.state).map_err(|m| {
                tamper(
                    s,
                    n,
                    TamperCheck::KeyringRule,
                    format!("mounted genesis: {m}"),
                )
            })
        }
        KeyringBody::Epoch(b) => {
            let Some(p) = view.state.parent() else {
                return Ok(());
            };
            let Some(mut pv) = parent_view(inner, &p, false).await? else {
                return Ok(());
            };
            // Keys named by this entry: the epoch's own parent wrap and the bridge's.
            let mut named: Vec<&[u8]> = Vec::new();
            if let Some(pw) = &b.parent_wrap {
                named.push(&pw.mount_public);
            }
            if let Some(History::Bridge {
                parent_wrap: Some(bpw),
                ..
            }) = &b.history
            {
                // The bridge names the key of epoch e-1's EpochBody.parent_wrap.
                let prev = b
                    .epoch
                    .checked_sub(1)
                    .and_then(|e| keys::epoch_body(view, e))
                    .and_then(|(_, pb)| pb.parent_wrap.as_ref());
                match prev {
                    Some(ppw) if ppw.mount_public == bpw.mount_public => {}
                    _ => {
                        return Err(tamper(
                            s,
                            n,
                            TamperCheck::KeyringRule,
                            "bridge parent wrap does not name the previous epoch's parent key",
                        ));
                    }
                }
                named.push(&bpw.mount_public);
            }
            if named.is_empty() {
                return Ok(());
            }
            let index_of = |pv: &KeyringView, k: &[u8]| {
                pv.state
                    .mount_keys()
                    .position(|(_, pk, _)| pk.as_bytes() == k)
            };
            if named.iter().any(|k| index_of(&pv, k).is_none()) {
                // A member of S' alone cannot check these keys (spec 7.5). The entry's
                // signature and its signer's role in S' were checked like any other.
                let Some(fresh) = parent_view(inner, &p, true).await? else {
                    return Ok(());
                };
                pv = fresh;
            }
            // Previous ParentWrap of S (entries before this one).
            let prev_key = view.entries[..view.entries.len() - 1]
                .iter()
                .rev()
                .find_map(|e| match &e.body {
                    KeyringBody::Epoch(eb) => {
                        eb.parent_wrap.as_ref().map(|w| w.mount_public.0.clone())
                    }
                    _ => None,
                });
            if let Some(pw) = &b.parent_wrap {
                let Some(i) = index_of(&pv, &pw.mount_public) else {
                    return Err(tamper(
                        s,
                        n,
                        TamperCheck::KeyringRule,
                        "parent wrap names no mount key of the parent",
                    ));
                };
                if let Some(pk) = prev_key
                    && let Some(j) = index_of(&pv, &pk)
                    && i < j
                {
                    return Err(tamper(
                        s,
                        n,
                        TamperCheck::KeyringRule,
                        "parent wrap names an older parent mount key",
                    ));
                }
            }
            for k in named {
                if index_of(&pv, k).is_none() {
                    return Err(tamper(
                        s,
                        n,
                        TamperCheck::KeyringRule,
                        "parent wrap names no mount key of the parent",
                    ));
                }
            }
            Ok(())
        }
        _ => Ok(()),
    }
}

/// The head this client verified at `seq` (`HEAD_0` at 0), if within `[base_seq, seq]`.
pub(crate) async fn verified_head(
    inner: &Inner,
    s: &SpaceId,
    rec: &SpaceRecord,
    seq: u64,
) -> Result<Option<Head>, Error> {
    if seq == 0 {
        return Ok(Some(HEAD_0));
    }
    if seq > rec.seq || seq < rec.base_seq {
        return Ok(None);
    }
    if seq == rec.seq {
        return Ok(Some(rec.head));
    }
    match inner.db.get(table::LOG_HEAD, &seq_key(s, seq)).await? {
        Some(v) => Head::from_bytes(&v)
            .map(Some)
            .ok_or_else(|| Error::Store(crate::host::StoreError::Corrupt("log head".into()))),
        None => Ok(None),
    }
}

/// Verifies `raw` (new entries in order) and commits the settled prefix in one batch
/// (C-5.3 item 1): keyring rows, pin, epoch keys, anchor checks, break duties.
/// The unsettled tail (a removal run or history-less add without its epoch) is verified
/// but not committed; see [`commit_entries`] for callers that must know about it.
#[cfg_attr(not(test), allow(dead_code))]
pub(crate) async fn verify_and_commit(
    inner: &Inner,
    cell: &SpaceCell,
    raw: &[Vec<u8>],
) -> Result<bool, Error> {
    Ok(commit_entries(inner, cell, raw).await?.0)
}

/// As [`verify_and_commit`]; also returns the index of the first entry left unsettled at
/// the end of `raw`, if any.
pub(crate) async fn commit_entries(
    inner: &Inner,
    cell: &SpaceCell,
    raw: &[Vec<u8>],
) -> Result<(bool, Option<u32>), Error> {
    let s = cell.id;
    if raw.is_empty() {
        return Ok((false, None));
    }
    let base = cell.view().map(|v| (*v).clone());
    let ver = verify_entries(inner, s, base, raw, true).await?;
    let pending = match raw.get(ver.settled.len()) {
        None => None,
        Some(b) => Some(
            from_slice::<KeyringEntry>(b)
                .map(|e| e.n)
                .map_err(|e| tamper(&s, 0, TamperCheck::NonCanonical, format!("entry: {e}")))?,
        ),
    };
    if ver.settled.is_empty() {
        return Ok((false, pending));
    }
    let mut rec = cell.rec();
    let mut b = WriteBatch::default();
    let me = inner.identity.borrow().as_ref().map(|i| i.device_id());
    // Duties created by this commit, by epoch: written after the loop so a checkpoint
    // later in the same run settles them too.
    let mut new_duties: std::collections::BTreeMap<u32, BreakDuty> = Default::default();
    let mut access_changed = false;
    for (bytes, applied) in &ver.settled {
        let n = applied.n;
        b.put(table::KEYRING, keyring_key(&s, n), bytes.clone());
        // Client anchor check (C-8.2, C-22 SI-24).
        if applied.log_seq <= rec.seq && applied.log_seq >= rec.base_seq {
            let h = verified_head(inner, &s, &rec, applied.log_seq).await?;
            if h != Some(applied.log_head) {
                return Err(tamper(
                    &s,
                    n,
                    TamperCheck::KeyringFork,
                    format!(
                        "entry anchored at seq {} names another head than the verified log",
                        applied.log_seq
                    ),
                ));
            }
        } else if applied.log_seq > rec.seq {
            b.put(
                table::ANCHOR_CHECK,
                anchor_check_key(&s, applied.log_seq, n),
                applied.log_head.0.to_vec(),
            );
        }
        match &applied.applied {
            Applied::MemberAdd { .. }
            | Applied::MemberRemove { .. }
            | Applied::MemberChange { .. } => {
                access_changed = true;
            }
            Applied::Genesis {
                owner,
                namespace,
                parent,
                ..
            } => {
                access_changed = true;
                rec.owner = *owner;
                rec.namespace = namespace.clone();
                rec.parent = *parent;
            }
            Applied::Epoch {
                epoch,
                history_break: true,
                ..
            } if Some(applied.device_id) == me => {
                // C-5.3 item 5: a history break signed by this device leaves rewrap and
                // post-break checkpoint obligations, durable here; the rewrap intents are
                // written by `membership::run_duties_for` right after (Implementation note
                // client-13).
                new_duties.insert(
                    *epoch,
                    BreakDuty {
                        state: "rewrap".into(),
                        intents: Vec::new(),
                        anchor_seq: applied.log_seq,
                    },
                );
            }
            Applied::AccountKey { account_id, .. } => {
                // C-14.4 step 5: an admin rotates the epoch within 60 s of verifying another
                // member's `account-key` entry, once per entry.
                let my = inner.identity.borrow().as_ref().map(|i| i.account_id());
                if let Some(my) = my
                    && *account_id != my
                    && ver
                        .view
                        .state
                        .role_at(ver.view.state.len(), &MemberId::from(my))
                        .is_some_and(|r| r.is_admin())
                {
                    // Durable in this commit (Implementation note client-21), so a restart
                    // or a failed attempt never drops the rotation.
                    let j = fsync_crypto::rng::u32().map(u64::from).unwrap_or(0);
                    let at = inner.now_ms() + j * 60_000 / (u64::from(u32::MAX) + 1);
                    b.put(
                        table::META,
                        crate::store::rotation_key(&s, n),
                        crate::store::encode_uint(at),
                    );
                }
            }
            Applied::Checkpoint(c) => {
                if rec.last_ckpt.is_none_or(|l| c.seq >= l.seq) {
                    rec.last_ckpt = Some(LastCheckpoint {
                        seq: c.seq,
                        at_ms: inner.now_ms(),
                        keyring_n: n,
                    });
                }
                // A checkpoint whose epoch is >= a duty's epoch satisfies it.
                if let Some((ce, _)) = ver.view.state.epoch_at(n) {
                    for (k, _) in inner.db.scan_prefix(table::BREAK_DUTY, &s.0).await? {
                        if k.len() == 20 {
                            let e = u32::from_be_bytes([k[16], k[17], k[18], k[19]]);
                            if e <= ce {
                                b.delete(table::BREAK_DUTY, k);
                            }
                        }
                    }
                    new_duties.retain(|e, _| *e > ce);
                }
                // Verifying the checkpoint against the local tree and rebasing (C-12.4)
                // happen once the log covers it (`checkpoint::process`).
            }
            _ => {}
        }
    }
    for (e, d) in &new_duties {
        put_rec(&mut b, table::BREAK_DUTY, epoch_key(&s, *e), d);
    }
    let last = &ver.settled[ver.settled.len() - 1].1;
    rec.keyring_n = i64::from(last.n);
    rec.keyring_hash = last.hash;
    if rec.last_ckpt.is_none() {
        rec.last_ckpt = Some(LastCheckpoint {
            seq: 0,
            at_ms: inner.now_ms(),
            keyring_n: 0,
        });
    }
    // Epoch keys made obtainable by these entries (C-8.4: persisted in the same commit).
    let view = Rc::new(ver.view);
    let mut d = Deriver::new(inner).with_pending(s, view.clone());
    d.load_server_key(&s, &view).await?;
    let mut newly = Vec::new();
    if let Some(cur) = view.state.current_epoch() {
        for e in 0..=cur {
            if let Some(k) = d.epoch_keys(&s, e)
                && !k.persisted.get()
            {
                b.put(
                    table::EPOCH_KEY,
                    epoch_key(&s, e),
                    k.sek.expose_secret().to_vec(),
                );
                newly.push(k);
            }
        }
    }
    put_rec(&mut b, table::SPACE, s.0.to_vec(), &rec);
    inner.db.commit(b).await?;
    for k in newly {
        k.persisted.set(true);
    }
    *cell.rec.borrow_mut() = rec;
    *cell.view.borrow_mut() = Some(view);
    inner.refresh_engine_status(cell);
    if access_changed {
        inner.emit(crate::events::Event::SpaceAccessChanged { space: s });
    }
    Ok((true, pending))
}

/// Loads persisted epoch keys of a space (table 9) into the cache at open.
pub(crate) async fn load_epoch_keys(inner: &Inner, cell: &SpaceCell) -> Result<(), Error> {
    let Some(view) = cell.view() else {
        return Ok(());
    };
    for (k, v) in inner.db.scan_prefix(table::EPOCH_KEY, &cell.id.0).await? {
        if k.len() != 20 {
            continue;
        }
        let e = u32::from_be_bytes([k[16], k[17], k[18], k[19]]);
        let Some((_, body)) = keys::epoch_body(&view, e) else {
            continue;
        };
        let sek = fsync_crypto::secret::SpaceEpochKey::from_slice(&v)?;
        let ek = keys::EpochKeys::open(&cell.id, view.state.confidentiality(), body, sek)
            .map_err(|_| Error::Store(crate::host::StoreError::Corrupt("epoch key".into())))?;
        ek.persisted.set(true);
        inner
            .sek_cache
            .borrow_mut()
            .insert((cell.id, e), Rc::new(ek));
    }
    Ok(())
}

/// Whether a member body adds `me`.
#[allow(dead_code)]
pub(crate) fn adds_member(e: &KeyringEntry, me: &MemberId) -> bool {
    matches!(&e.body, KeyringBody::Member(MemberBody::Add(a)) if a.record.member == *me)
}

/// Encodes an entry (helper for tests and builders).
#[allow(dead_code)]
pub(crate) fn entry_bytes(e: &KeyringEntry) -> Vec<u8> {
    e.to_cbor()
}

#[cfg(test)]
mod tests;
