//! One reader cursor per subscription. Long scans are split at a stable
//! (journal cut, publication counter) pair. A cursor is a continuation, never
//! an ACL. Logical removals invalidate the previous view before its replacement.
use super::*;
use crate::store::{K, Table};
use fsync_proto::references::Scope as Proof;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};

const CURSOR_PREFIX: &[u8] = b"references/1/";
const TTL: Ms = 86_400_000;
const CURSORS: Table = Table::Transient;
const CHANGE_LIMIT: u64 = 64;
const SCAN_LIMIT: usize = 128;
const PAGE_LIMIT: usize = 1_048_576;
const COMPLETE: u8 = 3;

fn expired() -> ApiError {
    ApiError::new(ErrorCode::CursorExpired)
}

// A ring bounds catch-up work for wrap-only changes (there is no new signed
// mutation for a delayed delivery). Older windows fall back to a snapshot.
fn slot(id: LibraryId, n: u64) -> K {
    key(PUBLICATION, id).u64(n % CHANGE_LIMIT)
}
pub(super) fn publish(
    tx: &mut dyn WriteTx,
    id: LibraryId,
    lib: &mut Library,
    object: Option<RefId>,
) -> DbResult<()> {
    lib.published = lib.published.checked_add(1).ok_or(StoreError::TooLarge)?;
    put_cbor(tx, slot(id, lib.published), &object)?;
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
            || space_epoch(&req.auth(tx, space, Need::Owner)?)? != scope.audience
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

#[derive(Serialize, Deserialize)]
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
    base: u64,
    delta: Option<Vec<RefId>>,
    stage: u8,
    index: usize,
    last: Vec<u8>,
    object: Option<RefId>,
    part: u32,
    ack: bool,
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
        if self.stage == 2 {
            self.index += 1;
            if self
                .delta
                .as_ref()
                .is_some_and(|ids| self.index < ids.len())
            {
                return;
            }
        }
        self.stage += 1;
        if self.delta.is_some() {
            if self.stage == 1 {
                self.stage = 2;
            }
            if self.delta.as_ref().is_some_and(Vec::is_empty) {
                self.stage = COMPLETE;
            }
        }
    }
    fn prefix(&self) -> K {
        match self.stage {
            0 => key(AUDIENCES, self.library),
            1 => match self.filter {
                Some(album) => alias(ALBUM, self.library, album),
                None => key(ALBUM, self.library),
            },
            _ => match &self.delta {
                Some(ids) => alias(PATHS, self.library, ids[self.index]),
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
        let epoch = space_epoch(&auth)?;
        self.epochs.insert(space, Some(epoch.clone()));
        Ok(epoch)
    }

    fn frame(
        &mut self,
        tx: &mut dyn WriteTx,
        c: &Cursor,
        k: &[u8],
        v: &[u8],
    ) -> ApiResult<Option<Frame>> {
        let id = c.library;
        Ok(Some(match c.stage {
            0 => {
                let space = decode::<SpaceId>(v)?;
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
                if album.closed {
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
                let item = (c.object != Some(object.id))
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
                Frame::Path(Bytes(
                    FeedPath {
                        object,
                        revision: obj.revision,
                        item,
                        approval,
                        policy,
                        attributes,
                        audience,
                        material,
                    }
                    .to_cbor(),
                ))
            }
        }))
    }

    fn fill(
        &mut self,
        tx: &mut dyn WriteTx,
        c: &mut Cursor,
        page: &mut Page,
        budget: usize,
    ) -> ApiResult<()> {
        let mut bytes = page.to_cbor().len() + 50;
        let mut left = tx.maintenance_page(SCAN_LIMIT).clamp(1, SCAN_LIMIT);
        while c.stage < COMPLETE && left > 0 {
            let prefix = c.prefix();
            let mut buf = Vec::new();
            let mut range = KeyRange::prefix(prefix.as_slice(), &mut buf);
            if !c.last.is_empty() {
                range = range.with_start(std::ops::Bound::Excluded(&c.last));
            }
            let requested = left;
            let rows = tx.scan(T, range, requested, Dir::Asc)?;
            let ended = rows.len() < requested;
            for (k, v) in rows {
                left -= 1;
                if let Some(frame) = self.frame(tx, c, &k, &v).or_else(hidden)? {
                    let size = frame.to_cbor().len();
                    if bytes + size > budget {
                        if page.frames.is_empty() {
                            return Err(ApiError::new(ErrorCode::BatchTooLarge));
                        }
                        return Ok(());
                    }
                    bytes += size;
                    if c.stage == 2 {
                        c.object = Some(k.get(17..33).and_then(RefId::from_bytes).ok_or_else(bad)?);
                    }
                    page.frames.push(frame);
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

// No access changes in a delta. The journal identifies the changed objects,
// the publication ring identifies additional now-readable objects. Fetch
// their current state through the exact same authority path as a snapshot.
fn changes(tx: &mut dyn WriteTx, lib: &Library, c: &Cursor) -> DbResult<Option<Vec<RefId>>> {
    if c.sequence != lib.sequence
        || lib.cut.saturating_sub(c.cut) > CHANGE_LIMIT
        || lib.published.saturating_sub(c.published) > CHANGE_LIMIT
    {
        return Ok(None);
    }
    let mut ids = BTreeSet::new();
    for n in c.cut + 1..=lib.cut {
        match signed(tx, c.library, n)?.statement.action {
            Action::Update(r) => {
                ids.insert(r.object.id);
            }
            Action::Annotate(a) => {
                ids.insert(a.key.object.id);
            }
            Action::Refresh(r) => {
                ids.insert(r.object.id);
            }
            Action::Checkpoint(_) => (),
            Action::Collect(_) => return Ok(None),
            _ => return Err(bad()),
        }
    }
    for n in c.published + 1..=lib.published {
        if let Some(object) = cbor::<Option<RefId>>(tx, slot(c.library, n))?.ok_or_else(bad)? {
            ids.insert(object);
        }
    }
    Ok(Some(ids.into_iter().collect()))
}

/// One bounded page. A changed control head forces a new authorized snapshot,
/// never a list of removed foreign albums. If a cut changes during pagination
/// the subscriber must restart and suspend the previous projection.
pub fn follow(
    state: &AppState,
    tx: &mut dyn WriteTx,
    p: &Principal,
    q: &Follow,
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
    let prior = q
        .cursor
        .as_ref()
        .map(|token| Cursor::load(&req, tx, token, &lib))
        .transpose()?;
    let mut delta = None;
    let mut base = 0;
    if let Some(c) = &prior {
        if c.filter != q.filter || c.cut > lib.cut || c.published > lib.published {
            return Err(expired());
        }
        let same = (c.cut, c.published) == (lib.cut, lib.published);
        if c.stage == COMPLETE {
            if same {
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
                    cursor: q.cursor.clone().ok_or_else(expired)?,
                });
            }
            delta = changes(tx, &lib, c)?;
            if delta.is_some() {
                base = c.cut;
            }
        } else if !same {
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
            expires: req.now.saturating_add(TTL),
            cut: lib.cut,
            published: lib.published,
            sequence: lib.sequence,
            base,
            delta,
            stage: 0,
            index: 0,
            last: Vec::new(),
            object: None,
            part: 0,
            ack: false,
        },
    };
    let checkpoint = (c.part == 0 && c.filter.is_none() && lib.checkpoint == Some(lib.cut))
        .then(|| signed(tx, id, lib.cut))
        .transpose()?;
    let mut page = Page {
        library: id,
        kind: if c.delta.is_some() {
            FeedKind::Delta
        } else {
            FeedKind::Snapshot
        },
        part: c.part,
        base: c.base,
        cut: c.cut,
        published: c.published,
        policy: lib.head(),
        checkpoint,
        frames: Vec::new(),
        done: false,
        cursor: Bytes(Vec::new()),
    };
    let budget = (q.budget as usize).min(PAGE_LIMIT);
    let mut scan = Scan {
        req: &req,
        lib: &lib,
        epochs: BTreeMap::new(),
        expires: c.expires,
    };
    scan.fill(tx, &mut c, &mut page, budget)?;
    c.expires = scan.expires;
    page.done = c.stage == COMPLETE;
    page.cursor = c.issue(tx)?;
    if page.to_cbor().len() > budget {
        return Err(ApiError::new(ErrorCode::BatchTooLarge));
    }
    Ok(page)
}
