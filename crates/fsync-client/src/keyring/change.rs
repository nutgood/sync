//! Multi-space keyring requests (client.md C-8.5, C-14): drafts of entries per space, each
//! entry checked against proto's `KeyringState` as it is built, new epochs with the
//! `ParentWrap` target rule, and sending one `POST /v1/keyring` with the C-17 retries.

use std::collections::BTreeMap;
use std::rc::Rc;

use fsync_crypto::kem::KemPublicKey;
use fsync_crypto::secret::{BridgeKey, DedupKey, KeySeed};
use fsync_proto::ErrorCode;
use fsync_proto::codec::Encode;
use fsync_proto::ids::{AccountId, Hash32, Head, MemberId, SpaceId};
use fsync_proto::keyring::state::{AtMinChainLen, KeyringState, check_key_ref_for};
use fsync_proto::keyring::{KeyringBody, KeyringEntry, MemberKind, MemberRecord};
use fsync_proto::log::Batch;

use crate::account::chain::{fetch_chain, load_chain};
use crate::api::Auth;
use crate::error::Error;
use crate::inner::{Identity, Inner, SpaceCell};
use crate::keyring::build::{
    EpochPlan, Position, Recipient, Signer, encode_append, plan_epoch, sign_entry,
};
use crate::keyring::keys::Deriver;

/// Entries being built for one space (C-8.5): `n` chained from the verified pin, anchored
/// at the verified position, each applied to a copy of the verified `KeyringState`.
pub(crate) struct Draft {
    pub space: SpaceId,
    pub state: KeyringState,
    pub entries: Vec<KeyringEntry>,
    pub log_seq: u64,
    pub log_head: Head,
    /// The space exists on the server (gets an `expect` entry, C-8.5).
    pub exists: bool,
    /// The mount public key published by an epoch of this request.
    pub new_mount: Option<Vec<u8>>,
}

impl Draft {
    /// A draft on the verified keyring and position of `cell`.
    pub(crate) fn of(cell: &SpaceCell) -> Result<Draft, Error> {
        let view = cell.view().ok_or(Error::KeyUnavailable)?;
        let rec = cell.rec();
        Ok(Draft {
            space: cell.id,
            state: view.state.clone(),
            entries: Vec::new(),
            log_seq: rec.seq,
            log_head: rec.head,
            exists: true,
            new_mount: None,
        })
    }

    /// Signs `body` as the next entry and applies it to the draft state (so a rule
    /// violation is caught before anything is sent).
    pub(crate) fn push(
        &mut self,
        inner: &Inner,
        body: KeyringBody,
        id: &Identity,
    ) -> Result<(), Error> {
        let e = sign_entry(
            Position {
                space_id: self.space,
                n: self.state.len(),
                prev: Hash32(self.state.head_hash().0),
                log_seq: self.log_seq,
                log_head: self.log_head,
            },
            body,
            &signer(id),
        )?;
        let look = AtMinChainLen(|a: &AccountId| inner.chain(a));
        self.state
            .apply(&e.to_cbor(), &look)
            .map_err(|err| Error::Protocol(format!("built keyring entry rejected: {err}")))?;
        self.entries.push(e);
        Ok(())
    }

    /// The newest epoch in the draft.
    pub(crate) fn epoch(&self) -> Result<u32, Error> {
        self.state.current_epoch().ok_or(Error::KeyUnavailable)
    }

    /// Current member records (direct and inherited).
    pub(crate) fn members(&self) -> Vec<MemberRecord> {
        self.state.members_at(self.state.len()).cloned().collect()
    }
}

/// The keyring signer of this device.
pub(crate) fn signer(id: &Identity) -> Signer<'_> {
    Signer {
        account_id: id.account_id(),
        device_id: id.device_id(),
        dsig: &id.creds.keys.sig,
    }
}

/// The verified chain of `a`, fetched when not held or shorter than `min_len`.
pub(crate) async fn chain_of(
    inner: &Inner,
    a: &AccountId,
    min_len: u32,
) -> Result<std::sync::Arc<fsync_proto::chain::state::AccountState>, Error> {
    match load_chain(inner, a).await? {
        Some(c) if c.len() >= min_len => Ok(c),
        _ => fetch_chain(inner, a, Auth::Session).await,
    }
}

/// The recipient of a member record (C-8.5): persons and machines through the public key
/// of `(key_id, key_gen)` in their verified chain after the C-8.2 account-key reference
/// check; links through `LinkKeys.kem_public`.
pub(crate) async fn recipient(
    state: &KeyringState,
    inner: &Inner,
    r: &MemberRecord,
) -> Result<Recipient, Error> {
    let profile = state.confidentiality();
    if r.kind == MemberKind::Server {
        if profile != fsync_proto::Confidentiality::Plaintext || state.parent().is_some() {
            return Err(Error::InvalidArgument(
                "Only a plaintext import can be shared with this server.".into(),
            ));
        }
        let offer = inner.api.server_recipient(state.space_id(), false).await?;
        if offer.space_id != state.space_id()
            || fsync_proto::ids::key_id(&offer.public.0) != r.key_id
        {
            return Err(Error::Protocol(
                "The server recipient changed during approval.".into(),
            ));
        }
        return Ok(Recipient {
            member: r.member,
            key_id: r.key_id,
            key_gen: 0,
            public: KemPublicKey::from_bytes(&offer.public.0)?,
            link: false,
        });
    }
    if r.kind == MemberKind::Link {
        let l = r
            .link
            .as_ref()
            .ok_or_else(|| Error::Protocol("link record without keys".into()))?;
        return Ok(Recipient {
            member: r.member,
            key_id: r.key_id,
            key_gen: 0,
            public: KemPublicKey::from_bytes(&l.kem_public)?,
            link: true,
        });
    }
    let a = AccountId::from(r.member);
    let chain = chain_of(inner, &a, r.chain_len).await?;
    let pk = check_key_ref_for(profile, &chain, &a, &r.key_id, r.key_gen, r.chain_len, None)
        .map_err(|e| Error::Protocol(format!("member key reference: {e}")))?;
    Ok(Recipient {
        member: r.member,
        key_id: r.key_id,
        key_gen: r.key_gen,
        public: pk.clone(),
        link: false,
    })
}

/// The bridge keys this device holds for break epochs `<= upto` of `s` (C-14.1 "per bridge
/// key B_b the admin holds").
pub(crate) fn held_bridges(
    inner: &Inner,
    s: &SpaceId,
    state: &KeyringState,
    upto: u32,
) -> Vec<(u32, BridgeKey)> {
    let d = Deriver::new(inner);
    (1..=upto)
        .filter(|b| state.is_history_break(*b))
        .filter_map(|b| d.bridge_key_of(s, b).map(|k| (b, k)))
        .collect()
}

/// How a new epoch changes the keys (C-14.1, C-14.3, C-14.4).
#[derive(Clone, Copy, Debug)]
pub(crate) struct EpochKind {
    /// A new DK (removals and rotations); history-less grants carry the DK forward.
    pub new_dk: bool,
    /// A `HistoryBridge` (history-less grants) instead of a `HistoryWrap`.
    pub bridge: bool,
}

/// Appends a new epoch to `draft` (always with a new mount pair: every membership epoch
/// rotates it, C-22 SI-12/SI-33). `parent_new_mount` is the parent's new mount public from
/// an earlier draft of the same request (C-8.5 target rule 1).
pub(crate) async fn push_epoch(
    inner: &Inner,
    id: &Identity,
    draft: &mut Draft,
    kind: EpochKind,
    parent_new_mount: Option<Vec<u8>>,
) -> Result<(), Error> {
    let s = draft.space;
    let prev_e = draft.epoch()?;
    let prev = Deriver::new(inner)
        .epoch_keys(&s, prev_e)
        .ok_or(Error::KeyUnavailable)?;
    let e = prev_e + 1;
    let mut recipients = Vec::new();
    let mut bridge = Vec::new();
    for r in draft.members() {
        if r.inherited {
            continue;
        }
        let rc = recipient(&draft.state, inner, &r).await?;
        if r.first_epoch < e {
            bridge.push(rc.clone());
        }
        recipients.push(rc);
    }
    let parent = match draft.state.parent() {
        None => None,
        Some(p) => Some((p, parent_target(inner, draft, &p, parent_new_mount)?)),
    };
    let bridge_parent_mount = match (kind.bridge, draft.state.parent()) {
        (true, Some(_)) => Some(
            draft
                .state
                .parent_mount_at(draft.state.len())
                .map(|w| w.mount_public.0.clone())
                .ok_or_else(|| Error::Protocol("mounted space without a parent wrap".into()))?,
        ),
        _ => None,
    };
    let (body, secrets) = plan_epoch(
        &s,
        EpochPlan {
            epoch: e,
            prev_sek: &prev.sek,
            stk: prev.stk.clone(),
            dk: if kind.new_dk {
                DedupKey::generate()?
            } else {
                prev.dk.clone()
            },
            mount_seed: KeySeed::generate()?,
            new_mount: true,
            recipients,
            bridge: kind.bridge.then_some(bridge),
            parent,
            bridge_parent_mount,
        },
    )?;
    let mount = body.mount_public.as_ref().map(|m| m.0.clone());
    draft.push(inner, KeyringBody::Epoch(body), id)?;
    draft.new_mount = mount;
    drop(secrets);
    Ok(())
}

/// C-8.5 `ParentWrap` target: the parent's new mount key from this request; else the newer
/// of the parent's current mount key in this device's verified view and the key named by
/// the newest `ParentWrap` of the space itself. The view of someone who lost access to the
/// parent stops there, while the space moved on to later keys with every parent rotation.
fn parent_target(
    inner: &Inner,
    draft: &Draft,
    p: &SpaceId,
    parent_new_mount: Option<Vec<u8>>,
) -> Result<Vec<u8>, Error> {
    if let Some(m) = parent_new_mount {
        return Ok(m);
    }
    let named = draft
        .state
        .parent_mount_at(draft.state.len())
        .map(|w| w.mount_public.0.clone());
    let current = inner
        .space_cell(p)
        .and_then(|c| c.view())
        .filter(|pv| {
            // A key the view lacks is newer than the view: it was checked against the
            // parent when its entry was accepted.
            named
                .as_ref()
                .is_none_or(|k| pv.state.mount_keys().any(|(_, pk, _)| pk.as_bytes() == k))
        })
        .map(|pv| {
            let (key, _) = pv.state.mount_public_at(pv.state.len());
            key.as_bytes().to_vec()
        });
    current
        .or(named)
        .ok_or_else(|| Error::Protocol("mounted space without a parent wrap".into()))
}

/// Mounted descendants of `s` known locally (C-14.5), parents before children. Faulted
/// descendants are included: a membership change must name every one (the server rejects
/// omissions), so `run` fails early with `SpaceFaulted` for one instead of sending a
/// request that is sure to be refused.
pub(crate) fn descendants(inner: &Inner, s: &SpaceId) -> Vec<SpaceId> {
    // Each space has one parent. Group once, in SpaceId order, so a wide
    // sharing tree does not scan every space again for each leaf. Exclude
    // the root even in a corrupt cycle (callers lock each ID exactly once).
    let mut children: BTreeMap<SpaceId, Vec<SpaceId>> = BTreeMap::new();
    for c in inner.spaces.borrow().values() {
        if c.id != *s
            && !c.mount_deleted.get()
            && let Some(parent) = c.rec.borrow().parent
        {
            children.entry(parent).or_default().push(c.id);
        }
    }
    let mut out = Vec::new();
    let mut frontier = vec![*s];
    while let Some(p) = frontier.pop() {
        if let Some(kids) = children.remove(&p) {
            frontier.extend_from_slice(&kids);
            out.extend(kids);
        }
    }
    out
}

/// One built request.
pub(crate) struct Built {
    pub drafts: Vec<Draft>,
    pub batches: Vec<Batch>,
}

impl crate::Space {
    /// Enable permanent deletion and file-bound previews. Only the owner
    /// raises the minimum. After this, every reader and writer (including
    /// service clients) needs tree engine 2. Repeated calls are inexpensive.
    /// Ordinary reads and writes do not upgrade a space.
    pub async fn enable_tree_v2(&self) -> Result<(), Error> {
        use fsync_proto::op::TREE_ENGINE;
        let cell = self.check_writable()?;
        let view = cell.view().ok_or(Error::KeyUnavailable)?;
        if view.state.min_engine_at(view.state.len(), TREE_ENGINE) >= 2 {
            return Ok(());
        }
        let id = self.inner.ready_identity()?;
        if view.state.owner() != id.account_id() {
            return Err(Error::InvalidArgument(
                "The owner needs to enable version 2 of this space.".into(),
            ));
        }
        run(&self.inner, self.id, false, async |inner, _| {
            let mut draft = Draft::of(&cell)?;
            let mut policy = draft.state.current_policy();
            if policy.min_engine.get(TREE_ENGINE).copied().unwrap_or(1) >= 2 {
                return Ok(Built {
                    drafts: vec![],
                    batches: vec![],
                });
            }
            policy.min_engine.insert(TREE_ENGINE.to_owned(), 2);
            draft.push(inner, KeyringBody::Policy(policy), &id)?;
            Ok(Built {
                drafts: vec![draft],
                batches: vec![],
            })
        })
        .await?;
        // Callers go on to write under the new engine, which needs the verified entry.
        if cell
            .view()
            .is_none_or(|v| v.state.min_engine_at(v.state.len(), TREE_ENGINE) < 2)
        {
            return Err(Error::Offline);
        }
        Ok(())
    }
}

/// Sends a built request (C-8.5): entries in draft order, `expect` for every existing space.
async fn send(inner: &Inner, b: &Built, lease: Option<String>) -> Result<(), Error> {
    let mut entries = Vec::new();
    let mut expect = BTreeMap::new();
    for d in &b.drafts {
        entries.extend(d.entries.iter().cloned());
        if d.exists && !d.entries.is_empty() {
            expect.insert(d.space, d.log_head);
        }
    }
    let body = encode_append(entries, b.batches.clone(), expect, lease)?;
    inner.api.keyring_append(body).await.map(|_| ())
}

/// Builds and sends a keyring request touching `root` and, with `with_descendants`, every
/// mounted descendant of it known locally (C-8.5, C-14.5, C-17.4). The space set is
/// recomputed on every attempt and passed to `build` (descendants only, parents before
/// children), so a descendant learned by the omission refresh is included in the rebuilt
/// request. Space mutexes are taken in ascending `SpaceId` order while building and
/// sending; `head_conflict` / `stale_keyring` catch up and rebuild; after
/// `HEAD_CONFLICT_RETRIES` an admin takes a lease on the first space; an unknown outcome
/// is settled by re-reading the keyring. On success every space is caught up (the client
/// verifies its own entries like anyone's). Losing the connection after the commit is not a
/// failure of the change: the local view then stays behind until the next refresh.
pub(crate) async fn run(
    inner: &Inner,
    root: SpaceId,
    with_descendants: bool,
    mut build: impl AsyncFnMut(&Inner, &[SpaceId]) -> Result<Built, Error>,
) -> Result<(), Error> {
    let mut conflicts = 0u32;
    let mut lease: Option<String> = None;
    let mut omission_retry = false;
    let mut spaces: Vec<SpaceId>;
    loop {
        let descs = if with_descendants {
            descendants(inner, &root)
        } else {
            Vec::new()
        };
        spaces = vec![root];
        spaces.extend(descs.iter().copied());
        let mut sorted = spaces.clone();
        sorted.sort();
        sorted.dedup();
        let cells: Vec<Rc<SpaceCell>> = sorted.iter().filter_map(|s| inner.space_cell(s)).collect();
        for c in &cells {
            c.check_not_faulted()?;
        }
        let mut guards = Vec::with_capacity(cells.len());
        for c in &cells {
            guards.push(c.state.lock().await);
        }
        let built = build(inner, &descs).await?;
        if built.drafts.is_empty() && built.batches.is_empty() {
            return Ok(());
        }
        let first = built
            .drafts
            .iter()
            .find_map(|d| d.entries.first().map(|e| (d.space, e.hash())));
        let r = send(inner, &built, lease.take()).await;
        drop(guards);
        match r {
            Ok(()) => break,
            Err(Error::Server { code, .. })
                if matches!(code, ErrorCode::HeadConflict | ErrorCode::StaleKeyring) =>
            {
                conflicts += 1;
                for c in &cells {
                    crate::sync_loop::catch_up(inner, c).await?;
                }
                if conflicts > crate::config::HEAD_CONFLICT_RETRIES + 1 {
                    return Err(Error::server(fsync_proto::Problem::new(
                        code,
                        "keyring request kept conflicting",
                    )));
                }
                if conflicts >= crate::config::HEAD_CONFLICT_RETRIES
                    && let Some(c) = cells.first()
                {
                    lease = Some(inner.api.lease(&c.id, c.base()).await?.lease_id);
                }
            }
            Err(Error::Server {
                code: ErrorCode::InvalidRequest,
                ..
            }) if !omission_retry => {
                // C-14.5: the server rejects a request that omits a descendant; refresh the
                // space list once, catch the descendants up and rebuild.
                omission_retry = true;
                crate::sync_loop::refresh_spaces(inner).await?;
                for c in &cells {
                    crate::sync_loop::catch_up(inner, c).await?;
                }
                if with_descendants {
                    for d in descendants(inner, &root) {
                        if let Some(c) = inner.space_cell(&d) {
                            crate::sync_loop::catch_up(inner, &c).await?;
                        }
                    }
                }
            }
            Err(e) if e.outcome_unknown() => {
                for c in &cells {
                    crate::sync_loop::catch_up(inner, c).await?;
                }
                let committed = first.is_some_and(|(s, h)| {
                    inner
                        .space_cell(&s)
                        .and_then(|c| c.view())
                        .is_some_and(|v| (0..v.state.len()).any(|n| v.state.hash_at(n).0 == h.0))
                });
                if committed {
                    break;
                }
                return Err(e);
            }
            Err(e) => return Err(e),
        }
    }
    // Parents before children, so cross-space checks see the parent's new mount key first
    // (C-8.2).
    for s in &spaces {
        if let Some(c) = inner.space_cell(s) {
            match crate::sync_loop::catch_up(inner, &c).await {
                Ok(()) => {}
                Err(e) if crate::membership::transient(&e) => {
                    inner.wake(crate::inner::Wake::Refresh);
                    break;
                }
                Err(e) => return Err(e),
            }
        }
    }
    Ok(())
}

/// Whether `m` is a direct (non-inherited) member of the draft.
pub(crate) fn direct_member(d: &Draft, m: &MemberId) -> Option<MemberRecord> {
    d.state
        .member_at(d.state.len(), m)
        .filter(|r| !r.inherited)
        .cloned()
}
