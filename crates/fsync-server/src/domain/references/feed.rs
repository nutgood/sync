//! A cursor is a continuation, never an ACL. Changes to the reader's
//! authority require replacement. Unrelated changes and content edits
//! are reconciled in bounded pages before exposing the final projection.
use super::*;
use crate::store::{K, Table};
use fsync_proto::references::Scope as Proof;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const CURSOR_PREFIX: &[u8] = b"references/1/";
const TTL: Ms = 86_400_000;
const CURSORS: Table = Table::Transient;
pub(super) const CHANGE_LIMIT: usize = 64;
const SCAN_LIMIT: usize = 128;
const PAGE_LIMIT: usize = 1_048_576;
const COMPLETE: u8 = 3;

fn expired() -> ApiError {
    ApiError::new(ErrorCode::CursorExpired)
}

// Keep one ordered change per target, regardless of how often it was
// edited. Moving the old entry later cannot lose an update: a continuation
// always visits later positions before exposing a completed view.
#[derive(Serialize, Deserialize)]
struct Target {
    album: bool,
    id: RefId,
    #[serde(default)]
    detail: Option<Detail>,
}

// Publication positions are monotonic. One target can coalesce several
// updates, so retain the last content change and the last two *different*
// caption targets. A lagging reader falls back to all paths when necessary.
#[derive(Serialize, Deserialize, Default)]
struct Detail {
    content: u64,
    caption: u64,
    other: u64,
    link: Option<RefId>,
}

#[derive(Clone, Serialize, Deserialize, Default)]
struct Delta {
    albums: Vec<RefId>,
    objects: Vec<RefId>,
    #[serde(default)]
    first_ready: BTreeSet<RefId>,
    #[serde(default)]
    captions: BTreeMap<RefId, RefId>,
}

fn slot(id: LibraryId, n: u64) -> K {
    key(PUBLICATION, id).u64(n)
}

fn touch(
    tx: &mut dyn WriteTx,
    id: LibraryId,
    lib: &mut Library,
    album: bool,
    alias: RefId,
    annotation: Option<RefId>,
) -> DbResult<()> {
    let pointer = key(LAST_PUBLICATION, id)
        .id(&[u8::from(album)])
        .id(&alias.0);
    let mut details = Detail::default();
    if let Some(n) = cbor::<u64>(tx, pointer.clone())? {
        let old = slot(id, n);
        if !album {
            let previous: Target = load(tx, old.clone())?.ok_or_else(bad)?;
            if previous.album || previous.id != alias {
                return Err(bad());
            }
            details = previous.detail.unwrap_or(Detail {
                content: n,
                caption: n,
                other: n,
                link: None,
            });
        }
        tx.delete(T, old.as_slice())?;
    }
    lib.published = lib.published.checked_add(1).ok_or(StoreError::TooLarge)?;
    if let Some(link) = annotation {
        if details.link != Some(link) {
            details.other = details.caption;
            details.link = Some(link);
        }
        details.caption = lib.published;
    } else {
        details.content = lib.published;
    }
    let target = Target {
        album,
        id: alias,
        detail: (!album).then_some(details),
    };
    put(tx, slot(id, lib.published), &target)?;
    put_cbor(tx, pointer, &lib.published)
}

// Store one latest control position per affected space. A zero space is
// a global invalidation (membership, source or policy changes). A moved
// position remains ahead of every cursor that hasn't checked that change.
// Return the previous sequence at this key so a multi-space deletion can
// prove continuity with its predecessor.
pub(super) fn control(
    tx: &mut (impl WriteTx + ?Sized),
    id: LibraryId,
    lib: &mut Library,
    space: Option<SpaceId>,
) -> DbResult<Option<u64>> {
    // Queries use journal cuts. The feed's policy sequence below omits
    // content edits and cannot be compared directly to a journal cut.
    let cut = lib.cut.checked_add(1).ok_or(StoreError::TooLarge)?;
    if lib.query_floor == 0 || space.is_none() {
        lib.query_floor = cut;
    } else if let Some(audience) = space {
        put_cbor(tx, audience_cut(id, audience), &cut)?;
    }
    let space = space.unwrap_or_default();
    let pointer = key(LAST_CONTROL, id).id(&space.0);
    let prior = cbor::<u64>(tx, pointer.clone())?;
    if let Some(old) = prior {
        tx.delete(T, key(CONTROL_CHANGE, id).u64(old).as_slice())?;
    }
    let next = lib.sequence.checked_add(1).ok_or(StoreError::TooLarge)?;
    put_cbor(tx, key(CONTROL_CHANGE, id).u64(next), &space)?;
    put_cbor(tx, pointer, &next)?;
    Ok(prior)
}

pub(super) fn record_change(
    tx: &mut dyn WriteTx,
    id: LibraryId,
    lib: &mut Library,
    action: &Action,
) -> DbResult<()> {
    if action.controls_access() {
        let space = match action {
            Action::Collect(c) => Some(c.audience.space),
            Action::Link(l) => Some(l.audience.space),
            Action::Grant(g) => Some(g.audience.space),
            Action::Certify(c) => Some(c.audience.space),
            Action::DeleteCollection(c) | Action::Unlink(LinkKey { collection: c, .. }) => Some(
                load::<Album>(tx, alias(ALBUM, id, c.id))?
                    .ok_or_else(bad)?
                    .audience,
            ),
            Action::Revoke(r) => {
                let row = load::<Association>(tx, alias(DIRECT, id, r.id))?.ok_or_else(bad)?;
                Some(grant(tx, id, row.event)?.audience.space)
            }
            Action::Trash(t) => return removals::record(tx, id, lib, &t.object),
            // A new policy or a restored incarnation has no associations, and
            // only an already hidden object can be purged.
            Action::Declare(_) | Action::Restore(_) | Action::Purge(_) => Some(lib.source),
            _ => None,
        };
        control(tx, id, lib, space)?;
    }
    match action {
        Action::Update(r) => touch(tx, id, lib, false, r.object.id, None),
        Action::Annotate(a) => touch(tx, id, lib, false, a.key.object.id, Some(a.key.id)),
        Action::Refresh(r) => touch(tx, id, lib, false, r.object.id, None),
        Action::Collect(c) if c.previous.is_some() => touch(tx, id, lib, true, c.endpoint.id, None),
        _ => Ok(()),
    }
}

pub(super) fn publish(
    tx: &mut dyn WriteTx,
    id: LibraryId,
    lib: &mut Library,
    object: Option<RefId>,
) -> DbResult<()> {
    if let Some(object) = object {
        touch(tx, id, lib, false, object, None)?;
    } else {
        lib.published = lib.published.checked_add(1).ok_or(StoreError::TooLarge)?;
    }
    put(tx, key(LIBRARY, id), lib)
}

fn proof_key(id: LibraryId, space: SpaceId) -> K {
    key(PROOF, id).id(&space.0)
}

/// Store only the newest audience witness. A duplicate request is harmless.
/// The roots themselves are signed, and checked against actual rows by readers.
pub fn attest(
    state: &AppState,
    tx: &mut dyn WriteTx,
    p: &Principal,
    q: &Attest,
) -> ApiResult<Receipt> {
    if !state.cfg.shared_refs || q.scopes.is_empty() || q.scopes.len() > 24 {
        return Err(ApiError::invalid("invalid audience batch"));
    }
    let req = Request {
        state,
        principal: p,
        id: q.library,
        now: state.now_ms(),
    };
    let id = req.id;
    let mut lib = req.library(tx)?;
    req.owner(tx, &lib)?;
    if lib.cut != q.cut || lib.checkpoint != Some(q.cut) {
        return Err(changed());
    }
    let proof = signed(tx, id, q.cut)?.statement;
    if proof.digest() != q.record || !matches!(proof.action, Action::Checkpoint(_)) {
        return Err(conflict());
    }
    let mut changed_proofs = false;
    for scope in &q.scopes {
        let space = scope.audience.space;
        if cbor::<LibraryId>(tx, origin(space))? != Some(id)
            || req.owner_epoch(tx, space)? != scope.audience
            || scope.sets.count != scope.heads.count
            || scope.sets.index != scope.heads.index
            || scope.sets.index >= scope.sets.count
            || scope.sets.siblings.len() > 32
            || scope.heads.siblings.len() > 32
        {
            return Err(changed());
        }
        let k = proof_key(id, space);
        let body = [q.cut.to_be_bytes().as_slice(), &scope.to_cbor()].concat();
        if let Some(previous) = tx.get(T, k.as_slice())? {
            if previous == body {
                continue;
            }
            if previous.starts_with(&q.cut.to_be_bytes()) {
                return Err(conflict());
            }
        }
        tx.put(T, k.as_slice(), &body)?;
        changed_proofs = true;
    }
    if changed_proofs {
        publish(tx, id, &mut lib, None)?;
    }
    Ok(Receipt {
        operation: proof.operation,
        record: q.record,
        policy: lib.head(),
        cut: lib.cut,
        existing: None,
    })
}

#[derive(Clone, Serialize, Deserialize)]
struct Cursor {
    account: [u8; 32],
    device: [u8; 16],
    library: LibraryId,
    namespace: String,
    version: u16,
    filter: Option<RefId>,
    chain: u32,
    expires: Ms,
    cut: u64,
    published: u64,
    sequence: u64,
    #[serde(default)]
    digest: Hash32,
    #[serde(default)]
    checked: u64,
    base: u64,
    delta: Option<Delta>,
    stage: u8,
    index: usize,
    last: Vec<u8>,
    object: Option<(RefId, Hash32)>,
    part: u32,
    ack: bool,
    // When every audience was last authorized, and progress on doing it again.
    #[serde(default)]
    renewed: Ms,
    #[serde(default)]
    renewal: Option<Renewal>,
}

// The earliest expiry found so far. It replaces the cursor's own bound only
// once the pass has visited every audience.
#[derive(Serialize, Deserialize, Clone)]
struct Renewal {
    after: Vec<u8>,
    // The deadline is relative to the first page, even after a long pause.
    // An older unfinished pass has no start time. Renew it again early.
    #[serde(default)]
    started: Ms,
    expires: Ms,
}

fn token_key(token: &Bytes) -> K {
    K::new().id(CURSOR_PREFIX).id(&token.0)
}
fn session(p: &Principal) -> ApiResult<([u8; 32], [u8; 16])> {
    match p {
        Principal::Session { session, .. } => Ok((session.account_id, session.device_id)),
        _ => Err(ApiError::unauthorized()),
    }
}
impl Cursor {
    fn load(
        req: &Request<'_>,
        tx: &mut dyn WriteTx,
        token: &Bytes,
        lib: &Library,
    ) -> ApiResult<Self> {
        if token.0.len() != 40 {
            return Err(expired());
        }
        let raw = tx
            .get(CURSORS, token_key(token).as_slice())?
            .ok_or_else(expired)?;
        let c: Self = tables::decode_row(CURSORS, &raw)?;
        if session(req.principal)? != (c.account, c.device)
            || c.library != req.id
            || c.namespace != lib.namespace
            || c.version != VERSION
            || c.checked < c.sequence
            || c.checked > lib.sequence
            || c.digest.is_zero()
            || c.expires <= req.now
            || req
                .state
                .chains
                .load(tx, &c.account)?
                .is_none_or(|s| s.len() != c.chain)
        {
            return Err(expired());
        }
        Ok(c)
    }
    fn save(&self, tx: &mut dyn WriteTx, token: &Bytes) -> DbResult<()> {
        tx.put(
            CURSORS,
            token_key(token).as_slice(),
            &tables::encode_row(CURSORS, self)?,
        )
    }
    fn issue(&self, tx: &mut dyn WriteTx) -> ApiResult<Bytes> {
        let random = crate::ids::random_bytes::<32>()?;
        let token = Bytes([self.expires.to_be_bytes().as_slice(), &random].concat());
        self.save(tx, &token)?;
        Ok(token)
    }
    fn next_stage(&mut self) {
        self.last.clear();
        let Some(d) = &self.delta else {
            self.stage += 1;
            return;
        };
        if self.stage != 0 {
            self.index += 1;
            let end = if self.stage == 1 {
                d.albums.len()
            } else {
                d.objects.len()
            };
            if self.index < end {
                return;
            }
        }
        self.index = 0;
        self.stage += 1;
        if self.stage == 1 && d.albums.is_empty() {
            self.stage = 2;
        }
        if self.stage == 2 && d.objects.is_empty() {
            self.stage = COMPLETE;
        }
    }
    fn prefix(&self) -> K {
        match self.stage {
            0 => key(AUDIENCES, self.library),
            1 => match &self.delta {
                Some(d) => alias(ALBUM, self.library, d.albums[self.index]),
                None => match self.filter {
                    Some(album) => alias(ALBUM, self.library, album),
                    None => key(ALBUM, self.library),
                },
            },
            _ => match &self.delta {
                Some(d) => {
                    let object = d.objects[self.index];
                    match d.captions.get(&object) {
                        Some(&link) => path_key(self.library, object, Recipient::Link, link),
                        None => alias(PATHS, self.library, object),
                    }
                }
                None => key(PATHS, self.library),
            },
        }
    }
}

/// Remove a bounded page of expired cursors, oldest first across libraries.
pub fn expire_cursors(tx: &mut dyn WriteTx, now: Ms, limit: usize) -> DbResult<usize> {
    let mut buf = Vec::new();
    let rows = tx.scan(
        CURSORS,
        KeyRange::prefix(CURSOR_PREFIX, &mut buf),
        tx.maintenance_page(limit.clamp(1, 256)).max(1),
        Dir::Asc,
    )?;
    let mut n = 0;
    for (k, _) in rows {
        let until = Ms::from_be_bytes(
            k.get(CURSOR_PREFIX.len()..CURSOR_PREFIX.len() + 8)
                .ok_or_else(bad)?
                .try_into()
                .map_err(|_| bad())?,
        );
        if until > now {
            break;
        }
        tx.delete(CURSORS, &k)?;
        n += 1;
    }
    Ok(n)
}

/// Acknowledging never advances a cursor that has not been durably applied.
pub fn acknowledge(
    state: &AppState,
    tx: &mut dyn WriteTx,
    p: &Principal,
    q: &Acknowledge,
) -> ApiResult<Acknowledged> {
    if !state.cfg.shared_ref_grants {
        return Err(ApiError::not_found());
    }
    let req = Request {
        state,
        principal: p,
        id: q.library,
        now: state.now_ms(),
    };
    req.account()?;
    let lib = req.library(tx)?;
    let mut c = Cursor::load(&req, tx, &q.cursor, &lib)?;
    if !c.ack {
        c.ack = true;
        c.save(tx, &q.cursor)?;
    }
    Ok(Acknowledged {
        cut: c.cut,
        part: c.part,
    })
}

fn hidden(err: ApiError) -> ApiResult<Option<Frame>> {
    match err.code() {
        ErrorCode::NotMember | ErrorCode::KeyNotHeld | ErrorCode::NotFound | ErrorCode::Gone => {
            Ok(None)
        }
        _ => Err(err),
    }
}

struct Scan<'a> {
    req: &'a Request<'a>,
    lib: &'a Library,
    epochs: BTreeMap<SpaceId, Option<Epoch>>,
    head: Option<(RefId, Hash32)>,
    usable: bool,
    records: Option<PageRecords>,
    expires: Ms,
}
impl Scan<'_> {
    fn member(&mut self, tx: &mut dyn WriteTx, space: SpaceId) -> ApiResult<Epoch> {
        if let Some(epoch) = self.epochs.get(&space) {
            return epoch.clone().ok_or_else(ApiError::not_found);
        }
        let auth = match self.req.auth(tx, space, Need::Read) {
            Ok(auth) => auth,
            Err(error) => {
                self.epochs.insert(space, None);
                return Err(error);
            }
        };
        if auth.space.namespace != self.lib.namespace
            || auth.space.owner != self.lib.owner.0
            || (auth.space.confidentiality == fsync_proto::Confidentiality::Plaintext)
                != self.lib.readable
        {
            return Err(changed());
        }
        if let Some(expiry) = auth.member.as_ref().and_then(|m| m.expiry_ms) {
            self.expires = self.expires.min(expiry);
        }
        let epoch = self.req.space_epoch(tx, &auth)?;
        self.epochs.insert(space, Some(epoch.clone()));
        Ok(epoch)
    }

    fn frame(
        &mut self,
        tx: &mut dyn WriteTx,
        c: &Cursor,
        k: &[u8],
        v: &[u8],
        first_ready: bool,
    ) -> ApiResult<Option<Frame>> {
        let id = c.library;
        Ok(Some(match c.stage {
            0 => {
                let space = decode::<Epoch>(v)?.space;
                if let Some(album) = c.filter
                    && !load::<Album>(tx, alias(ALBUM, id, album))?
                        .is_some_and(|a| !a.closed && a.audience == space)
                {
                    return Ok(None);
                }
                let audience = self.member(tx, space)?;
                let proof = if c.filter.is_none() && self.lib.checkpoint == Some(c.cut) {
                    tx.get(T, proof_key(id, space).as_slice())?
                        .filter(|row| row.starts_with(&c.cut.to_be_bytes()))
                        .map(|row| decode::<Proof>(&row[8..]))
                        .transpose()?
                } else {
                    None
                };
                Frame::Audience(Membership { audience, proof })
            }
            1 => {
                let album: Album = tables::decode_row(T, v)?;
                if album.closed
                    || c.filter
                        .is_some_and(|filter| k.get(17..) != Some(filter.as_ref()))
                {
                    return Ok(None);
                }
                self.member(tx, album.audience)?;
                Frame::Collection(Bytes(signed(tx, id, album.event)?.to_cbor()))
            }
            _ => {
                let path = decode::<Path>(v)?;
                let (_, row, object, space) = mutate::active_path(tx, id, &path)?;
                if path_key(id, object.id, path.kind, path.id).as_slice() != k {
                    return Err(bad().into());
                }
                let audience = self.member(tx, space)?;
                let approval = signed(tx, id, row.event)?;
                let policy = match &approval.statement.action {
                    Action::Link(l) => {
                        if c.filter.is_some_and(|album| album != l.key.collection.id) {
                            return Ok(None);
                        }
                        let p = mutate::relation(tx, id, l.key.policy)?;
                        Some(signed(tx, id, p.event)?)
                    }
                    Action::Grant(_) if c.filter.is_none() => None,
                    Action::Grant(_) => return Ok(None),
                    _ => return Err(bad().into()),
                };
                let obj = mutate::live_object(tx, id, &object)?;
                self.head = Some((object.id, obj.revision));
                let item = (c.object != self.head)
                    .then(|| signed(tx, id, obj.event))
                    .transpose()?;
                let attributes = (row.attributes != row.event)
                    .then(|| signed(tx, id, row.attributes))
                    .transpose()?;
                let material = if self.lib.readable {
                    None
                } else {
                    self.req.material(tx, &obj, &row, &path, &audience)?
                };
                self.usable = self.lib.readable || material.is_some();
                if first_ready && !self.usable && c.object == self.head {
                    // We signaled this revision is preparing. Omitted paths
                    // must never seed the page's reference table.
                    return Ok(None);
                }
                let evidence = FeedPath {
                    object,
                    revision: obj.revision,
                    item,
                    approval,
                    policy,
                    attributes,
                    audience,
                    material,
                };
                match &mut self.records {
                    Some(records) => records.encode_path(evidence),
                    None => Frame::Path(Bytes(evidence.to_cbor())),
                }
            }
        }))
    }

    fn fill(
        &mut self,
        tx: &mut dyn WriteTx,
        c: &mut Cursor,
        page: &mut Page,
        budget: usize,
        require_ready: bool,
    ) -> ApiResult<()> {
        // Allow room for the frame array's length prefix to grow.
        let mut bytes = page.to_cbor().len() + 2;
        let mut left = tx.maintenance_page(SCAN_LIMIT).clamp(1, SCAN_LIMIT);
        'targets: while c.stage < COMPLETE && left > 0 {
            let first_ready = c.stage == 2
                && c.delta
                    .as_ref()
                    .is_some_and(|d| d.first_ready.contains(&d.objects[c.index]));
            let prefix = c.prefix();
            let mut buf = Vec::new();
            let mut range = KeyRange::prefix(prefix.as_slice(), &mut buf);
            if !c.last.is_empty() {
                range = range.with_start(std::ops::Bound::Excluded(&c.last));
            }
            let requested = if first_ready { left.min(8) } else { left };
            let rows = tx.scan(T, range, requested, Dir::Asc)?;
            let ended = rows.len() < requested;
            for (k, v) in rows {
                left -= 1;
                if let Some(frame) = self.frame(tx, c, &k, &v, first_ready).or_else(hidden)? {
                    if require_ready && c.stage == 2 && !self.usable {
                        // A version 2 reader needs a snapshot for this delivery.
                        return Ok(());
                    }
                    let size = frame.to_cbor().len();
                    if bytes + size > budget {
                        if page.frames.is_empty() {
                            return Err(ApiError::new(ErrorCode::BatchTooLarge));
                        }
                        return Ok(());
                    }
                    bytes += size;
                    if c.stage == 2 {
                        c.object = self.head;
                    }
                    page.frames.push(frame);
                    if first_ready && self.usable {
                        c.next_stage();
                        continue 'targets;
                    }
                }
                c.last = k;
            }
            if ended {
                c.next_stage();
            }
        }
        Ok(())
    }
}

// Bounded current heads, never old ciphertext. A long gap takes several
// deltas. Policy changes invalidate the cursor independently of this index.
fn changes(tx: &mut dyn WriteTx, lib: &Library, c: &Cursor) -> DbResult<(Delta, u64)> {
    let mut end = Vec::new();
    let prefix = key(PUBLICATION, c.library);
    let start = slot(c.library, c.published);
    let range = KeyRange::prefix(prefix.as_slice(), &mut end)
        .with_start(std::ops::Bound::Excluded(start.as_slice()));
    let rows = tx.scan(T, range, CHANGE_LIMIT + 1, Dir::Asc)?;
    let mut objects = BTreeSet::new();
    let mut albums = BTreeSet::new();
    let mut delta = Delta::default();
    let mut through = c.published;
    let more = rows.len() > CHANGE_LIMIT;
    for (k, v) in rows.into_iter().take(CHANGE_LIMIT) {
        let target: Target = tables::decode_row(T, &v)?;
        let n = u64::from_be_bytes(k.get(17..).ok_or_else(bad)?.try_into().map_err(|_| bad())?);
        if n <= through || n > lib.published {
            return Err(bad());
        }
        through = n;
        if target.album {
            albums.insert(target.id);
        } else {
            objects.insert(target.id);
            if let Some(detail) = target.detail {
                if detail.caption <= c.published {
                    // A content-only change needs one independently
                    // reauthorized, usable path, never all album proofs.
                    delta.first_ready.insert(target.id);
                } else if detail.content <= c.published
                    && detail.other <= c.published
                    && let Some(link) = detail.link
                {
                    // A caption alone is visible only through this link.
                    delta.captions.insert(target.id, link);
                }
            }
        }
    }
    delta.objects = objects.into_iter().collect();
    delta.albums = albums.into_iter().collect();
    Ok((delta, if more { through } else { lib.published }))
}

/// Keep scanning across ordinary edits. Always reauthorize returned rows.
/// Expose the final view only after all intervening changes are reconciled.
pub fn follow(
    state: &AppState,
    tx: &mut dyn WriteTx,
    p: &Principal,
    q: &Follow,
    reuse: bool,
) -> ApiResult<Page> {
    follow_inner(state, tx, p, q, Mode::Follow, reuse)
}

enum Mode {
    Follow,
    Additions(u16),
    Compact,
}

pub(crate) fn follow_additions(
    state: &AppState,
    tx: &mut dyn WriteTx,
    p: &Principal,
    q: &Follow,
    version: u16,
) -> ApiResult<Page> {
    follow_inner(state, tx, p, q, Mode::Additions(version), true)
}

/// Rebuild a complete subscriber's local journal under unchanged authority.
/// Validate the previous cursor and carry its expiry through the first
/// snapshot page so a genuine access change cannot look like housekeeping.
pub fn compact(
    state: &AppState,
    tx: &mut dyn WriteTx,
    p: &Principal,
    q: &Follow,
    reuse: bool,
) -> ApiResult<Page> {
    follow_inner(state, tx, p, q, Mode::Compact, reuse)
}

fn follow_inner(
    state: &AppState,
    tx: &mut dyn WriteTx,
    p: &Principal,
    q: &Follow,
    mode: Mode,
    reuse: bool,
) -> ApiResult<Page> {
    if !state.cfg.shared_ref_grants {
        return Err(ApiError::not_found());
    }
    if q.minimum != VERSION || q.budget < 1024 || q.filter.is_some_and(|id| id.is_zero()) {
        return Err(ApiError::invalid(
            "unsupported reference feed or invalid budget",
        ));
    }
    let req = Request {
        state,
        principal: p,
        id: q.library,
        now: state.now_ms(),
    };
    req.account()?;
    let lib = req.library(tx)?;
    let id = req.id;
    let (account, device) = session(p)?;
    let mut prior = q
        .cursor
        .as_ref()
        .map(|token| Cursor::load(&req, tx, token, &lib))
        .transpose()?;
    let mut delta = None;
    let mut base = 0;
    let mut published = lib.published;
    let mut expires = req.now.saturating_add(TTL);
    let mut renewed = req.now;
    let mut renewal = None;
    let budget = (q.budget as usize).min(PAGE_LIMIT);
    if matches!(mode, Mode::Compact) {
        let old = prior.take().ok_or_else(expired)?;
        if old.filter != q.filter
            || old.stage != COMPLETE
            || old.cut > lib.cut
            || old.published > lib.published
            || old.sequence != lib.sequence
            || old.digest != lib.digest
            // A replacement snapshot must keep the previous expiry. Let
            // the ordinary feed renew it first, using the same cursor.
            || old.renewal_due(req.now)
        {
            return Err(expired());
        }
        expires = old.expires;
        renewed = old.renewed;
    }
    if let Some(c) = &mut prior {
        if c.filter != q.filter || c.cut > lib.cut || c.published > lib.published {
            return Err(expired());
        }
        if reuse && !c.ack {
            // The next request acknowledges the last durable page. Do not
            // count an uncommitted response or discard the retry cursor.
            c.ack = true;
            c.save(tx, q.cursor.as_ref().ok_or_else(expired)?)?;
        }
        let unchanged = c.check_access(tx, &req, &lib)?;
        if unchanged && c.checked != lib.sequence {
            return c.check_page(tx);
        }
        let same = (c.cut, c.published) == (lib.cut, lib.published);
        if c.stage == COMPLETE {
            let checked = c.renewed;
            let resuming = c.renewal.is_some();
            let extended = unchanged && c.renew(tx, &req, &lib)?;
            if unchanged && c.renewal.is_some() {
                return c.check_page(tx);
            }
            // Finish a continuation with a real page, even when a membership
            // expiry keeps the cursor's original bound in place.
            if same && !extended && !resuming {
                if c.renewed != checked {
                    c.save(tx, q.cursor.as_ref().ok_or_else(expired)?)?;
                }
                return Ok(Page {
                    library: id,
                    kind: FeedKind::Idle,
                    part: c.part,
                    base: c.cut,
                    cut: lib.cut,
                    published: lib.published,
                    policy: lib.head(),
                    checkpoint: None,
                    frames: Vec::new(),
                    done: true,
                    catch_up: false,
                    cursor: q.cursor.clone().ok_or_else(expired)?,
                });
            }
            if !unchanged
                && let Mode::Additions(version) = mode
                && let Some(page) = c.added_page(tx, &req, &lib, budget, version)?
            {
                return Ok(page);
            }
            if unchanged {
                let (targets, through) = changes(tx, &lib, c)?;
                published = through;
                delta = Some(targets);
                base = c.cut;
                expires = c.expires;
                renewed = c.renewed;
                renewal = c.renewal.take();
            }
        } else if !unchanged {
            return Err(expired());
        }
    }
    let mut c = match prior {
        Some(mut c) if c.stage != COMPLETE => {
            c.part = c.part.checked_add(1).ok_or_else(expired)?;
            c.ack = false;
            c
        }
        _ => Cursor {
            account,
            device,
            library: id,
            namespace: lib.namespace.clone(),
            version: VERSION,
            filter: q.filter,
            chain: req
                .state
                .chains
                .load(tx, &account)?
                .ok_or_else(ApiError::unauthorized)?
                .len(),
            expires,
            cut: lib.cut,
            published,
            sequence: lib.sequence,
            digest: lib.digest,
            checked: lib.sequence,
            base,
            delta,
            stage: 0,
            index: 0,
            last: Vec::new(),
            object: None,
            part: 0,
            ack: false,
            renewed,
            renewal,
        },
    };
    let mut page = c.page(tx, &req, &lib, budget, reuse, None)?;
    page.cursor = c.issue(tx)?;
    Ok(page)
}

impl Cursor {
    fn added_page(
        &self,
        tx: &mut dyn WriteTx,
        req: &Request<'_>,
        lib: &Library,
        budget: usize,
        version: u16,
    ) -> ApiResult<Option<Page>> {
        let Some(added) = self.additions(tx, lib)? else {
            return Ok(None);
        };
        let expected = added.objects.len();
        let mut next = Self {
            cut: lib.cut,
            base: self.cut,
            published: lib.published,
            sequence: lib.sequence,
            checked: lib.sequence,
            digest: lib.digest,
            delta: Some(added),
            stage: 0,
            index: 0,
            last: Vec::new(),
            object: None,
            part: 0,
            ack: false,
            ..self.clone()
        };
        let mut page = match next.page(tx, req, lib, budget, true, Some(version)) {
            Ok(page) => page,
            Err(e) if e.code() == &ErrorCode::BatchTooLarge => return Ok(None),
            Err(e) => return Err(e),
        };
        // A filtered or partial page cannot prove that no removal
        // intervened. Fall back before issuing any cursor.
        let paths = page
            .frames
            .iter()
            .filter(|f| matches!(f, Frame::Path(_) | Frame::Repeated(_)));
        if !page.done || paths.count() != expected {
            return Ok(None);
        }
        // A reader may see new links on every visit. Renew the whole
        // subscription here too, after accounting for every transition.
        // Start afresh if an earlier renewal belonged to the old head.
        // Never extend access using only the audiences in the new paths.
        if next.renewal_due(req.now) {
            next.renewal = None;
            next.renew(tx, req, lib)?;
            if next.renewal.is_some() {
                // The membership scan did not fit this transaction.
                return Ok(None);
            }
        }
        page.cursor = next.issue(tx)?;
        Ok(Some(page))
    }

    // Read a short, gap-free suffix of the existing owner journal. Only a
    // signed link can advance authority here. Even one membership event,
    // annotation, update or removal requires the ordinary replacement.
    fn additions(&self, tx: &mut dyn WriteTx, lib: &Library) -> DbResult<Option<Delta>> {
        let id = self.library;
        let count = lib.cut - self.cut;
        let limit = u64::from(MAX_IMPORT_ROWS);
        if self.checked != self.sequence
            || !(1..=limit).contains(&(lib.sequence - self.sequence))
            || !(1..=2 * limit + 1).contains(&count)
        {
            return Ok(None);
        }
        let prefix = key(EVENT, id);
        let start = event_key(id, self.cut);
        let mut upper = Vec::new();
        let range = KeyRange::prefix(prefix.as_slice(), &mut upper)
            .with_start(std::ops::Bound::Excluded(start.as_slice()));
        let rows = tx.scan_capped(T, range, count as usize, Dir::Asc, PAGE_LIMIT)?;
        if rows.len() as u64 != count {
            return Ok(None);
        }
        let mut head = Head {
            sequence: self.sequence,
            digest: self.digest,
        };
        let mut links = BTreeMap::new();
        for (offset, (k, data)) in rows.into_iter().enumerate() {
            if k != event_key(id, self.cut + offset as u64 + 1).as_slice() {
                return Err(bad());
            }
            let Change::Operation(bytes) = decode::<Change>(&data)? else {
                return Ok(None);
            };
            let op = decode::<Signed>(&bytes.0)?.statement;
            if op.policy != head || op.library != id {
                return Ok(None);
            }
            match &op.action {
                Action::Create(_) | Action::Checkpoint(_) => {}
                Action::Link(l) if self.filter.is_none_or(|a| a == l.key.collection.id) => {
                    if links.insert(l.key.object.id, l.key.id).is_some() {
                        return Ok(None);
                    }
                    head = head.advance(op.digest()).ok_or_else(bad)?;
                }
                _ => return Ok(None),
            }
        }
        if head != lib.head() {
            return Ok(None);
        }
        // Deliveries also advance independently of the journal. Never move
        // past a pending change to an older item or collection.
        let (other, through) = changes(tx, lib, self)?;
        if through != lib.published
            || !other.albums.is_empty()
            || other.objects.iter().any(|id| !links.contains_key(id))
        {
            return Ok(None);
        }
        Ok(Some(Delta {
            objects: links.keys().copied().collect(),
            captions: links,
            ..Default::default()
        }))
    }

    fn page(
        &mut self,
        tx: &mut dyn WriteTx,
        req: &Request<'_>,
        lib: &Library,
        budget: usize,
        reuse: bool,
        additions: Option<u16>,
    ) -> ApiResult<Page> {
        let kind = if additions.is_some() {
            FeedKind::AddedLinks
        } else if self.delta.is_some() {
            FeedKind::Delta
        } else {
            FeedKind::Snapshot
        };
        let id = self.library;
        let checkpoint = (self.part == 0
            && self.published == lib.published
            && self.filter.is_none()
            && lib.checkpoint == Some(lib.cut))
        .then(|| signed(tx, id, lib.cut))
        .transpose()?;
        // Same authority and expiry. Reuse the already verified memberships
        // unless new scoped proofs need to be delivered.
        if self.part == 0 && self.delta.is_some() && checkpoint.is_none() {
            self.next_stage();
        }
        let mut page = Page {
            library: id,
            kind,
            part: self.part,
            base: self.base,
            cut: self.cut,
            published: self.published,
            policy: Head {
                sequence: self.sequence,
                digest: self.digest,
            },
            checkpoint,
            frames: Vec::new(),
            done: false,
            catch_up: false,
            // Reserve the exact encoded length. Issue a real cursor only
            // after the budget and any link batch checks have passed.
            cursor: Bytes(vec![0; 40]),
        };
        let mut scan = Scan {
            req,
            lib,
            epochs: BTreeMap::new(),
            head: None,
            usable: false,
            records: reuse.then(PageRecords::default),
            expires: self.expires,
        };
        scan.fill(
            tx,
            self,
            &mut page,
            budget,
            additions == Some(FollowWithReferences::ADDITIONS),
        )?;
        self.expires = scan.expires;
        let caught_up = self.cut == lib.cut && self.published == lib.published;
        page.done = self.stage == COMPLETE && caught_up;
        page.catch_up = self.stage == COMPLETE && !caught_up;
        if page.to_cbor().len() > budget {
            return Err(ApiError::new(ErrorCode::BatchTooLarge));
        }
        Ok(page)
    }

    // Check membership, policy and source barriers before advancing. A reader
    // outside every affected audience can continue a verified snapshot.
    fn check_access(
        &mut self,
        tx: &mut dyn WriteTx,
        req: &Request<'_>,
        lib: &Library,
    ) -> ApiResult<bool> {
        if self.checked == lib.sequence {
            return Ok(true);
        }
        let barrier = key(LAST_CONTROL, self.library).id(&SpaceId::default().0);
        let Some(barrier) = cbor::<u64>(tx, barrier)? else {
            return Ok(false);
        };
        let mut affected = if barrier > self.checked {
            let position = removals::Position {
                sequence: barrier,
                cut: lib.query_floor,
            };
            let Some(affected) = removals::since(tx, self.library, position, self.checked)? else {
                return Ok(false);
            };
            affected
        } else {
            BTreeSet::new()
        };
        let prefix = key(CONTROL_CHANGE, self.library);
        let start = prefix.clone().u64(self.checked);
        let mut end = Vec::new();
        let range = KeyRange::prefix(prefix.as_slice(), &mut end)
            .with_start(std::ops::Bound::Excluded(start.as_slice()));
        let rows = tx.scan(T, range, CHANGE_LIMIT, Dir::Asc)?;
        if rows.is_empty() {
            return Ok(false);
        }
        let mut through = self.checked;
        for (k, v) in rows {
            let sequence =
                u64::from_be_bytes(k.get(17..).ok_or_else(bad)?.try_into().map_err(|_| bad())?);
            if sequence <= through || sequence > lib.sequence {
                return Err(bad().into());
            }
            let space = decode::<SpaceId>(&v)?;
            if !space.is_zero() {
                affected.insert(space);
            } else if sequence != barrier {
                // Only the exact global barrier checked above may be crossed.
                return Ok(false);
            }
            through = sequence;
        }
        // Up to 64 changed spaces and 64 removal targets. Fetch their
        // small rows together, then authorize in this same transaction.
        let account = req.account()?;
        tx.prefetch(
            &mut affected
                .iter()
                .flat_map(|space| super::super::state::space_keys(&space.0, &account.0)),
        )?;
        for space in affected {
            match req.auth(tx, space, Need::Read) {
                Ok(_) => return Ok(false),
                Err(e) => {
                    hidden(e)?;
                }
            }
        }
        self.checked = through;
        Ok(true)
    }

    fn renewal_due(&self, now: Ms) -> bool {
        self.renewal.is_some() || now.saturating_sub(self.renewed) >= TTL / 2
    }

    // A connected reader keeps its place. Once half the lifetime has passed,
    // authorize every audience again in bounded steps, then extend the bound
    // to the earliest membership expiry. The caller has already established
    // that no access change separates these steps. The old bound applies until
    // the last one, so it still covers any membership that ends in between.
    fn renew(&mut self, tx: &mut dyn WriteTx, req: &Request<'_>, lib: &Library) -> ApiResult<bool> {
        if !self.renewal_due(req.now) {
            return Ok(false);
        }
        let pass = self.renewal.take().unwrap_or(Renewal {
            after: Vec::new(),
            started: req.now,
            expires: req.now.saturating_add(TTL),
        });
        let mut scan = Scan {
            req,
            lib,
            epochs: BTreeMap::new(),
            head: None,
            usable: false,
            records: None,
            expires: pass.expires,
        };
        if let Some(album) = self.filter {
            // Match the snapshot filter. Other audiences cannot shorten the
            // lifetime of a view that does not include them.
            if let Some(a) = load::<Album>(tx, alias(ALBUM, self.library, album))?
                && !a.closed
                && let Err(e) = scan.member(tx, a.audience)
            {
                hidden(e)?;
            }
        } else {
            let prefix = key(AUDIENCES, self.library);
            let mut end = Vec::new();
            let mut range = KeyRange::prefix(prefix.as_slice(), &mut end);
            if !pass.after.is_empty() {
                range = range.with_start(std::ops::Bound::Excluded(&pass.after));
            }
            let limit = tx.maintenance_page(SCAN_LIMIT).clamp(1, SCAN_LIMIT);
            let rows = tx.scan(T, range, limit, Dir::Asc)?;
            let last = (rows.len() == limit)
                .then(|| rows.last().map(|(k, _)| k.clone()))
                .flatten();
            for (_, v) in rows {
                if let Err(e) = scan.member(tx, decode::<Epoch>(&v)?.space) {
                    hidden(e)?;
                }
            }
            if let Some(after) = last {
                self.renewal = Some(Renewal {
                    after,
                    started: pass.started,
                    expires: scan.expires,
                });
                return Ok(false);
            }
        }
        // A membership can be what bounds this cursor. Checking again on every
        // poll would not extend it.
        self.renewed = pass.started;
        let extended = scan.expires > self.expires;
        self.expires = scan.expires;
        Ok(extended)
    }

    // Checking or renewing access needs another batch. Advance only the
    // opaque continuation. A blank page cannot complete or attest the view.
    fn check_page(&mut self, tx: &mut dyn WriteTx) -> ApiResult<Page> {
        if self.stage == COMPLETE {
            self.delta = Some(Delta::default());
            self.base = self.cut;
            self.part = 0;
        } else {
            self.part = self.part.checked_add(1).ok_or_else(expired)?;
        }
        self.ack = false;
        Ok(Page {
            library: self.library,
            kind: if self.delta.is_some() {
                FeedKind::Delta
            } else {
                FeedKind::Snapshot
            },
            part: self.part,
            base: self.base,
            cut: self.cut,
            published: self.published,
            policy: Head {
                sequence: self.sequence,
                digest: self.digest,
            },
            checkpoint: None,
            frames: vec![],
            done: false,
            catch_up: self.stage == COMPLETE,
            cursor: self.issue(tx)?,
        })
    }
}
