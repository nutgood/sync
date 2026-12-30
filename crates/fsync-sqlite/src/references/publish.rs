//! Persist a retry ID before dispatch. Advance the public ID map and retire
//! the draft atomically after a verified receipt. SDK cleanup is idempotent.
use super::*;
use fsync_client::references::{Admission, NewRow, Publication, Receipt};
use fsync_proto::ErrorCode;
use std::collections::BTreeSet;

/// One logical command. A source deletion includes its implicit link removals.
#[derive(Debug, Clone, Copy, Eq, PartialEq)]
pub enum Operation {
    /// Create one canonical asset.
    Create,
    /// Edit a canonical asset.
    Edit,
    /// Move a source to owner recovery.
    Trash,
    /// Approve an album audience.
    Collect,
    /// Update an album's name.
    Rename,
    /// Delete an album, preserving the assets.
    DeleteCollection,
    /// Add one association.
    Link,
    /// Update position and caption.
    Annotate,
    /// Remove only this association.
    Unlink,
}

/// Reason a draft could not safely advance. Local values remain in [Draft].
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Conflict {
    /// A different revision, incarnation or association is current.
    Changed = 1,
    /// The current collection role does not permit this edit.
    Permission = 2,
    /// The affected audience or policy needs attention.
    Policy = 3,
    /// The new album has no approved audience, or the space chosen for it
    /// was deleted. Use [Binding::bind_audience].
    Audience = 4,
    /// Another device linked the same pair with different attributes.
    Duplicate = 5,
}

impl Conflict {
    // A deleted space can never approve this album. Let the user pick
    // another one. The original choice was never published.
    fn of(d: &Draft, e: &fsync_client::Error) -> Option<Self> {
        let ended = matches!(e, fsync_client::Error::NotFound)
            || matches!(e.code(), Some(ErrorCode::Gone | ErrorCode::NotFound));
        if d.kind == Operation::Collect && ended {
            return Some(Self::Audience);
        }
        Self::server(e)
    }

    fn server(e: &fsync_client::Error) -> Option<Self> {
        match e.code() {
            Some(ErrorCode::PolicyChanged) => Some(Self::Policy),
            Some(ErrorCode::Gone | ErrorCode::RevisionConflict) => Some(Self::Changed),
            Some(ErrorCode::NotMember | ErrorCode::NotWriter | ErrorCode::NotAdmin) => {
                Some(Self::Permission)
            }
            _ if matches!(e, fsync_client::Error::NotFound) => Some(Self::Changed),
            _ => None,
        }
    }
}

/// Unpublished local values. A rejected caption stays recoverable when
/// its author loses the last path to the source.
#[derive(Clone, Eq, PartialEq)]
pub struct Draft {
    /// Why publication paused for this edit. Unrelated drafts can continue.
    pub conflict: Option<Conflict>,
    /// Local order, independent of server position.
    pub sequence: u64,
    /// Intended command.
    pub kind: Operation,
    /// Local asset key.
    pub asset: Option<Vec<u8>>,
    /// Local album key.
    pub album: Option<Vec<u8>>,
    /// Asset title or album name.
    pub label: Option<String>,
    /// Application revision, distinct from the protocol digest.
    pub revision: Option<Vec<u8>>,
    /// Link order.
    pub position: Option<i64>,
    /// Link caption.
    pub caption: Option<String>,
    /// Approved audience for a new album.
    pub audience: Option<SpaceId>,
    /// Stable SDK outbox key, once allocated.
    pub operation: Option<RefId>,
    target: Option<RefId>,
    expected: Option<Hash32>,
    record: Option<Hash32>,
    sent: bool,
}

/// A bounded publishing pass.
#[derive(Default, Clone, Copy, Debug, PartialEq, Eq)]
pub struct Published {
    /// Local commands accepted, including retries and already satisfied removals.
    pub accepted: usize,
    /// Drafts currently awaiting resolution, including earlier passes.
    pub conflicts: usize,
    /// Accepted edits blocked only on key delivery, including older jobs.
    pub deliveries: usize,
    /// Unpublished drafts remaining.
    pub pending: usize,
}

const SELECT:&str="SELECT seq,kind,action,album,asset,label,revision,position,caption,audience,
    target,expected,operation,record,sent,conflict FROM __fsync_ref_queue WHERE seq>?1 ORDER BY seq LIMIT ?2";

fn read(r: &rusqlite::Row<'_>) -> rusqlite::Result<Draft> {
    use Operation::*;
    let kind = match (r.get::<_, u8>(1)?, r.get::<_, u8>(2)?) {
        (1, 1) => Create,
        (1, 2) => Edit,
        (1, 3) => Trash,
        (2, 1) => Collect,
        (2, 2) => Rename,
        (2, 3) => DeleteCollection,
        (3, 1) => Link,
        (3, 2) => Annotate,
        (3, 3) => Unlink,
        _ => return Err(rusqlite::Error::InvalidQuery),
    };
    Ok(Draft {
        sequence: r.get(0)?,
        kind,
        album: r.get(3)?,
        asset: r.get(4)?,
        label: r.get(5)?,
        revision: r.get(6)?,
        position: r.get(7)?,
        caption: r.get(8)?,
        audience: r.get::<_, Option<_>>(9)?.map(SpaceId),
        target: r.get::<_, Option<_>>(10)?.map(RefId),
        expected: r.get::<_, Option<_>>(11)?.map(Hash32),
        operation: r.get::<_, Option<_>>(12)?.map(RefId),
        record: r.get::<_, Option<_>>(13)?.map(Hash32),
        sent: r.get(14)?,
        conflict: match r.get::<_, u8>(15)? {
            0 => None,
            1 => Some(Conflict::Changed),
            2 => Some(Conflict::Permission),
            3 => Some(Conflict::Policy),
            4 => Some(Conflict::Audience),
            5 => Some(Conflict::Duplicate),
            _ => return Err(rusqlite::Error::InvalidQuery),
        },
    })
}

impl Draft {
    fn album_id(&self) -> Result<&[u8]> {
        self.album.as_deref().ok_or(Error::InvalidChange)
    }
    fn asset_id(&self) -> Result<&[u8]> {
        self.asset.as_deref().ok_or(Error::InvalidChange)
    }
    // An unrecognized caption projects to NULL. Moving this row would
    // replace the original bytes with that placeholder. Require a caption
    // to explicitly replace them, or let the user undo the move.
    fn check_caption(&self, body: Option<&[u8]>) -> Result<()> {
        if self.caption.is_none()
            && body.is_some_and(|b| !b.is_empty() && payload::read_link(b).is_err())
        {
            return Err(Error::Stale);
        }
        Ok(())
    }

    fn payload(&self) -> Result<Vec<u8>> {
        use Operation::*;
        match self.kind {
            Create | Edit => payload::asset(
                self.label.clone(),
                self.revision.clone().ok_or(Error::InvalidChange)?,
            ),
            Collect | Rename => payload::album(self.label.clone()),
            Link | Annotate => payload::link(self.position, self.caption.clone()),
            Trash | DeleteCollection | Unlink => Ok(vec![]),
        }
    }
}

// Retire staged but undispatched work using the same durable cleanup queue
// as a confirmed receipt. Never erase the identity of an uncertain request.
fn retire(db: &Connection, seq: u64) -> Result<()> {
    db.prepare_cached(
        "INSERT INTO __fsync_ref_committed SELECT operation
        FROM __fsync_ref_queue WHERE seq=?1 AND operation IS NOT NULL AND sent=0",
    )?
    .execute([seq])?;
    if db
        .prepare_cached("DELETE FROM __fsync_ref_queue WHERE seq=?1 AND sent=0")?
        .execute([seq])?
        != 1
    {
        return Err(Error::Stale);
    }
    Ok(())
}

// Undoing a local change should neither publish a transient grant nor
// require resolving an unwanted caption first. Keep independent unlinks:
// an asset deletion may itself be rejected on a concurrent source edit.
fn remove_prior(db: &Connection, d: &Draft, kind: u8) -> Result<()> {
    if kind != 3 {
        let (field, id) = if kind == 1 {
            ("asset", d.asset_id()?)
        } else {
            ("album", d.album_id()?)
        };
        let matching = format!("kind=3 AND {field}=?1 AND seq<?2 AND action!=3 AND sent=0");
        db.prepare_cached(&format!(
            "INSERT INTO __fsync_ref_committed SELECT operation
            FROM __fsync_ref_queue WHERE {matching} AND operation IS NOT NULL"
        ))?
        .execute(params![id, d.sequence])?;
        db.prepare_cached(&format!("DELETE FROM __fsync_ref_queue WHERE {matching}"))?
            .execute(params![id, d.sequence])?;
    }
    loop {
        let prior = db
            .prepare_cached(
                "SELECT seq,action,sent FROM __fsync_ref_queue
            WHERE kind=?1 AND album IS ?2 AND asset IS ?3 AND seq<?4
            ORDER BY seq DESC LIMIT 1",
            )?
            .query_row(params![kind, d.album, d.asset, d.sequence], |r| {
                Ok((
                    r.get::<_, u64>(0)?,
                    r.get::<_, u8>(1)?,
                    r.get::<_, bool>(2)?,
                ))
            })
            .optional()?;
        match prior {
            Some((seq, 2, false)) => retire(db, seq)?,
            Some((seq, 1, false)) => {
                retire(db, seq)?;
                retire(db, d.sequence)?;
                break;
            }
            _ => break,
        }
    }
    Ok(())
}

fn coalesce(db: &Connection, d: &Draft) -> Result<()> {
    use Operation::*;
    let kind = match d.kind {
        Create | Collect | Link => return Ok(()),
        Edit | Trash => 1,
        Rename | DeleteCollection => 2,
        Annotate | Unlink => 3,
    };
    if matches!(d.kind, Trash | DeleteCollection | Unlink) {
        return remove_prior(db, d, kind);
    }
    // A move of a link with an unreadable caption can be repaired by
    // explicitly supplying a caption. Keep the same identity and base:
    // prepare() still checks for a real revision conflict before sending.
    let repair =
        d.kind == Annotate && d.caption.is_some() && d.target.is_some() && d.expected.is_some();
    // Only adjacent edits of the same link and revision are superseded.
    // A second move can already be waiting behind the blocked first one.
    // Inspect the nearest draft before testing whether it is safe to drop.
    let mut previous = db.prepare_cached(
        "SELECT seq,action FROM (SELECT * FROM __fsync_ref_queue
          WHERE kind=?1 AND album IS ?2 AND asset IS ?3 AND seq<?4
          ORDER BY seq DESC LIMIT 1)
          WHERE operation IS NULL AND sent=0
          AND (conflict IN (0,4) OR (?7 AND action=2 AND conflict=1 AND caption IS NULL))
          AND (action=1 OR (action=2 AND target IS ?5 AND expected IS ?6))",
    )?;
    let mut before = d.sequence;
    while let Some((seq, action)) = previous
        .query_row(
            params![
                kind,
                d.album,
                d.asset,
                before,
                d.target.as_ref().map(|x| x.as_ref()),
                d.expected.as_ref().map(|x| x.as_ref()),
                repair
            ],
            |r| Ok((r.get::<_, u64>(0)?, r.get::<_, u8>(1)?)),
        )
        .optional()?
    {
        if action == 1 {
            // Creation must still precede its dependent links. Only fold
            // a direct edit into it, never a repair of an existing link.
            if before == d.sequence {
                db.prepare_cached(
                    "UPDATE __fsync_ref_queue SET label=?2,revision=?3,position=?4,caption=?5 WHERE seq=?1",
                )?
                .execute(params![seq, d.label, d.revision, d.position, d.caption])?;
                db.prepare_cached("DELETE FROM __fsync_ref_queue WHERE seq=?1")?
                    .execute([d.sequence])?;
            }
            break;
        }
        // Keep the last edit in order. Moving a later edit before a queued
        // removal in another album would publish it to the former audience.
        db.prepare_cached("DELETE FROM __fsync_ref_queue WHERE seq=?1")?
            .execute([seq])?;
        if !repair {
            break;
        }
        before = seq;
    }
    Ok(())
}

pub(super) fn validate(db: &Connection, mut start: u64) -> Result<()> {
    let mut changed = false;
    loop {
        // Materialize a bounded batch before mutating the queue it visits.
        let rows = db
            .prepare_cached(SELECT)?
            .query_map(params![start, 128], read)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let more = rows.len() == 128;
        for row in rows {
            if let Some(id) = &row.asset {
                checked_id(id)?;
            }
            if let Some(id) = &row.album {
                checked_id(id)?;
            }
            row.payload()?;
            coalesce(db, &row)?;
            start = row.sequence;
            changed = true;
        }
        if !more {
            break;
        }
    }
    if changed {
        db.execute("UPDATE __fsync_ref_state SET verified=0", [])?;
    }
    Ok(())
}

impl Binding {
    /// Read drafts in local order, including previously rejected changes.
    pub fn drafts(&self, after: u64, limit: u32) -> Result<Vec<Draft>> {
        self.live()?;
        Ok(self
            .engine
            .conn
            .prepare_cached(SELECT)?
            .query_map(params![after, limit], read)?
            .collect::<rusqlite::Result<_>>()?)
    }

    fn link_endpoints(&self, lib: &Library, d: &Draft) -> Result<(Endpoint, Endpoint)> {
        let db = &self.engine.conn;
        let (object, head) = projection::endpoint(db, 1, d.asset_id()?)?;
        let (collection, _) = projection::endpoint(db, 2, d.album_id()?)?;
        let space = db
            .prepare_cached(
                "SELECT audience FROM __fsync_ref_map
                    WHERE kind=2 AND local=?1 AND active=1",
            )?
            .query_row([d.album_id()?], |r| r.get::<_, [u8; 16]>(0))?;
        if lib.revision(&object)? != head || lib.collection_audience(&collection)? != SpaceId(space)
        {
            return Err(Error::Stale);
        }
        Ok((collection, object))
    }

    async fn prepare(&self, lib: &mut Library, d: &Draft) -> Result<Pending> {
        use Operation::*;
        let db = &self.engine.conn;
        let data = d.payload()?;
        if !self.publisher {
            let sub = self.subscription.as_ref().ok_or(Error::Stale)?;
            let link = d.target.ok_or(Error::Stale)?;
            let current = sub
                .catalog()
                .and_then(|c| c.links.get(&link))
                .ok_or(Error::Stale)?;
            if current.key.policy != self.policy
                || (d.kind == Annotate && Some(current.revision) != d.expected)
            {
                return Err(Error::Stale);
            }
            return Ok(match d.kind {
                Annotate => {
                    d.check_caption(current.attributes.as_deref())?;
                    sub.prepare_annotation(lib, link, &data, vec![])?
                }
                Unlink => sub.prepare_removal(lib, link)?,
                _ => return Err(OWNER_ONLY),
            });
        }
        let asset = || projection::endpoint(db, 1, d.asset_id()?);
        let album = || projection::endpoint(db, 2, d.album_id()?);
        Ok(match d.kind {
            Create => lib.prepare_create(&data)?,
            Edit | Trash => {
                let (ep, head) = asset()?;
                if lib.revision(&ep)? != head {
                    return Err(Error::Stale);
                }
                if d.kind == Edit {
                    lib.prepare_current_update(&ep, &data).await?
                } else {
                    lib.prepare_trash(&ep)?
                }
            }
            Collect => {
                let space = d.audience.ok_or(Error::Policy(
                    "Choose an audience for the new album before publishing",
                ))?;
                lib.prepare_collection(space, &data).await?
            }
            Rename | DeleteCollection => {
                let (ep, head) = album()?;
                // Delete targets a specific incarnation regardless of label
                // revisions, including those produced by key rotation.
                if d.kind == Rename && !lib.unchanged_metadata(head, lib.collection_revision(&ep)?)
                {
                    return Err(Error::Stale);
                }
                if d.kind == Rename {
                    lib.prepare_collection_label(&ep, &data)?
                } else {
                    lib.prepare_delete_collection(&ep)?
                }
            }
            Link => {
                let (collection, object) = self.link_endpoints(lib, d)?;
                lib.prepare_link(self.policy, &collection, &object, &data, vec![])
                    .await?
            }
            Annotate | Unlink => {
                let (id, head) = projection::association(db, d.album_id()?, d.asset_id()?)?;
                let key = LinkKey {
                    id,
                    policy: self.policy,
                    collection: album()?.0,
                    object: asset()?.0,
                };
                if d.target.is_some_and(|target| target != id)
                    || (d.kind == Annotate
                        && (d.expected.is_some_and(|expected| expected != head)
                            || !lib.unchanged_metadata(head, lib.link_revision(&key)?)))
                {
                    return Err(Error::Stale);
                }
                if d.kind == Annotate {
                    if d.caption.is_none() {
                        d.check_caption(lib.link_attributes(&key)?.as_deref())?;
                    }
                    lib.prepare_annotation(&key, &data, vec![])?
                } else {
                    lib.prepare_unlink(&key)?
                }
            }
        })
    }

    async fn staged(&self, lib: &mut Library, d: &Draft) -> Result<Pending> {
        if let Some(id) = d.operation {
            if let Some(p) = lib.staged(id).await? {
                if Some(p.record()) != d.record {
                    return Err(Error::InvalidChange);
                }
                return Ok(p);
            }
            if d.sent {
                return Err(Error::MissingDependency);
            }
        }
        let p = self.prepare(lib, d).await?;
        {
            let tx = self.engine.conn.unchecked_transaction()?;
            self.check(lib)?;
            let n = tx.execute(
                "UPDATE __fsync_ref_queue SET operation=?1,record=?2 WHERE seq=?3 AND sent=0",
                params![p.id().as_ref(), p.record().as_ref(), d.sequence],
            )?;
            if n != 1 {
                return Err(Error::Stale);
            }
            tx.commit()?;
        }
        lib.stage(&p).await?;
        Ok(p)
    }

    fn accept(
        &self,
        lib: &Library,
        d: &Draft,
        p: &Pending,
        r: &Receipt,
        delivered: bool,
    ) -> Result<bool> {
        let db = &self.engine.conn;
        let tx = db.unchecked_transaction()?;
        self.check(lib)?;
        let result = self.accept_row(lib, d, p, r, delivered)?;
        tx.commit()?;
        Ok(result)
    }

    fn accept_row(
        &self,
        lib: &Library,
        d: &Draft,
        p: &Pending,
        r: &Receipt,
        delivered: bool,
    ) -> Result<bool> {
        let db = &self.engine.conn;
        let head = p.record();
        if r.operation != p.id() || r.record != head {
            return Err(Error::InvalidChange);
        }
        if !self.publisher {
            // The last feed may still precede this receipt. Keep the accepted
            // value and any later edits visible until it catches up.
            db.execute("UPDATE __fsync_ref_state SET applying=1, verified=0", [])?;
            self.overlay(Some(d.target.ok_or(Error::InvalidChange)?))?;
            db.execute("UPDATE __fsync_ref_state SET applying=0", [])?;
        }
        let mut duplicate = None;
        match &p.statement().action {
            Action::Create(a) | Action::Update(a) => {
                projection::bind(db, lib, d.asset_id()?, &a.object, head, None)?
            }
            Action::Collect(c) => projection::bind(
                db,
                lib,
                d.album_id()?,
                &c.endpoint,
                head,
                Some(c.audience.space),
            )?,
            Action::Link(l) => {
                let mut key = l.key.clone();
                if let Some(existing) = r.existing {
                    key.id = existing;
                }
                let album = d.album_id()?;
                let asset = d.asset_id()?;
                match lib.link_revision(&key) {
                    Ok(current) => {
                        let revision = if r.existing.is_some() {
                            if lib.link_attributes(&key)?.as_deref()
                                != Some(d.payload()?.as_slice())
                            {
                                duplicate = Some((key.id, current));
                            }
                            current
                        } else {
                            head
                        };
                        projection::bind_link(db, album, asset, key.id, revision, None, None)?;
                        // Edits to an insert captured before its alias was
                        // assigned now have an exact signed base. Stop at
                        // the next lifetime of this local pair.
                        db.execute("UPDATE __fsync_ref_queue SET target=?1,expected=?2
                            WHERE kind=3 AND album=?3 AND asset=?4 AND seq>?5 AND action!=1
                              AND seq<coalesce((SELECT min(seq) FROM __fsync_ref_queue
                                  WHERE kind=3 AND album=?3 AND asset=?4 AND action=1 AND seq>?5),9223372036854775807)",
                            params![key.id.as_ref(),revision.as_ref(),album,asset,d.sequence])?;
                    }
                    Err(err)
                        if matches!(err, fsync_client::Error::NotFound)
                            || err.code() == Some(&ErrorCode::Gone) =>
                    {
                        // A receipt proves acceptance at its own cut, not
                        // continued existence. A lost response can arrive
                        // after the original or a duplicate was unlinked.
                        let [_, _, links] = self.tables.names();
                        db.execute("UPDATE __fsync_ref_state SET applying=1", [])?;
                        db.execute(&format!("DELETE FROM main.{links} WHERE album_id=?1 AND asset_id=?2 AND NOT EXISTS
                            (SELECT 1 FROM __fsync_ref_queue WHERE kind=3 AND action=1 AND album=?1 AND asset=?2 AND seq>?3)"),
                            params![album,asset,d.sequence])?;
                        db.execute(
                            "DELETE FROM __fsync_ref_links WHERE token=?1",
                            [key.id.as_ref()],
                        )?;
                        db.execute("UPDATE __fsync_ref_state SET applying=0", [])?;
                    }
                    Err(err) => return Err(err.into()),
                }
            }
            Action::Annotate(a) => {
                // A reader can lose access after sending a caption. Only
                // advance the original mapping, never recreate a deleted path.
                let base = if self.publisher
                    && let Some(original) = d.expected
                    && lib.unchanged_metadata(original, a.previous)
                {
                    original
                } else {
                    a.previous
                };
                db.execute(
                    "UPDATE __fsync_ref_links SET head=?1,position=?4,caption=?5 WHERE token=?2 AND head=?3",
                    params![head.as_ref(), a.key.id.as_ref(), base.as_ref(),
                        d.position.filter(|_|!self.publisher),d.caption.as_deref().filter(|_|!self.publisher)],
                )?;
                db.execute("UPDATE __fsync_ref_queue SET expected=?1 WHERE target=?2 AND expected=?3 AND seq>?4",
                    params![head.as_ref(),a.key.id.as_ref(),base.as_ref(),d.sequence])?;
            }
            Action::Unlink(_) | Action::Trash(_) | Action::DeleteCollection(_) => {
                finish_removal(db, d)?;
            }
            _ => return Err(Error::InvalidChange),
        }
        let removed = if let Some((id, revision)) = duplicate {
            // Idempotent admission did not apply the incoming attributes.
            // Keep them as a proposed annotation for explicit resolution.
            db.execute(
                "UPDATE __fsync_ref_queue SET operation=NULL,record=NULL,sent=0,
                conflict=?4,action=2,target=?5,expected=?6
                WHERE seq=?1 AND operation=?2 AND record=?3 AND sent=1",
                params![
                    d.sequence,
                    p.id().as_ref(),
                    head.as_ref(),
                    Conflict::Duplicate as u8,
                    id.as_ref(),
                    revision.as_ref()
                ],
            )?
        } else {
            db.execute(
                "DELETE FROM __fsync_ref_queue WHERE seq=?1 AND operation=?2 AND record=?3 AND sent=1",
                params![d.sequence, p.id().as_ref(), head.as_ref()],
            )?
        };
        if removed != 1 {
            return Err(Error::Stale);
        }
        if self.publisher {
            db.execute(
                "UPDATE __fsync_ref_state SET position=max(position,?1)",
                [r.cut],
            )?;
        }
        if delivered {
            db.execute(
                "INSERT INTO __fsync_ref_committed VALUES(?1)",
                [p.id().as_ref()],
            )?;
        } else {
            db.execute(
                "INSERT INTO __fsync_ref_delivery(operation,record) VALUES(?1,?2)",
                params![p.id().as_ref(), head.as_ref()],
            )?;
        }
        Ok(duplicate.is_none())
    }

    async fn cleanup(&self, lib: &Library) -> Result<()> {
        loop {
            self.check(lib)?;
            let db = &self.engine.conn;
            let ids = db
                .prepare_cached("SELECT operation FROM __fsync_ref_committed LIMIT 64")?
                .query_map([], |r| Ok(RefId(r.get(0)?)))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            if ids.is_empty() {
                return Ok(());
            }
            lib.discard_many(&ids).await?;
            let tx = db.unchecked_transaction()?;
            self.check(lib)?;
            for id in &ids {
                db.prepare_cached("DELETE FROM __fsync_ref_committed WHERE operation=?1")?
                    .execute([id.as_ref()])?;
            }
            tx.commit()?;
            if ids.len() < 64 {
                return Ok(());
            }
        }
    }

    // Include pending collection deletions even when no associated links
    // have reached the projection on this particular owner device.
    fn held_collections(&self) -> Result<BTreeSet<(RefId, u64)>> {
        Ok(self
            .engine
            .conn
            .prepare_cached(
                "SELECT m.alias,m.incarnation FROM __fsync_ref_queue q
            JOIN __fsync_ref_map m ON m.kind=2 AND m.local=q.album AND m.active=1
            WHERE q.kind=2 AND q.action=3",
            )?
            .query_map([], |r| Ok((RefId(r.get(0)?), r.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?)
    }

    // These jobs have receipts. Never re-prepare or supersede them as
    // ordinary local edits. Try each at most once per pass, oldest first.
    async fn retry_deliveries(&self, lib: &mut Library, limit: usize) -> Result<()> {
        self.check(lib)?;
        let db = &self.engine.conn;
        let jobs=db.prepare_cached("SELECT operation,record FROM __fsync_ref_delivery ORDER BY attempts,rowid LIMIT ?1")?
            .query_map([limit.min(64)],|r|Ok((RefId(r.get(0)?),Hash32(r.get(1)?))))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        if jobs.is_empty() {
            return Ok(());
        }
        let held = self.held_collections()?;
        for (id, record) in jobs {
            self.check(lib)?;
            let p = lib.staged(id).await?.ok_or(Error::MissingDependency)?;
            if p.record() != record {
                return Err(Error::InvalidChange);
            }
            if self.pending_removal(&p)? {
                db.execute(
                    "UPDATE __fsync_ref_delivery SET attempts=attempts+1 WHERE operation=?1",
                    [id.as_ref()],
                )?;
                continue;
            }
            // The same SQL transaction that applied the removal retired
            // this exact path. A lost key delivery is no longer necessary.
            let withdrawn = if let Action::Link(link) = &p.statement().action {
                !db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM __fsync_ref_links WHERE token=?1)",
                    [link.key.id.as_ref()],
                    |r| r.get::<_, bool>(0),
                )?
            } else {
                false
            };
            let delivery = if withdrawn {
                Ok(())
            } else {
                let Publication::Committed { delivery, .. } =
                    lib.publish_retained_except(&p, &held).await?
                else {
                    return Err(Error::InvalidChange);
                };
                delivery
            };
            let tx = db.unchecked_transaction()?;
            self.check(lib)?;
            if delivery.is_ok() {
                db.execute(
                    "DELETE FROM __fsync_ref_delivery WHERE operation=?1",
                    [id.as_ref()],
                )?;
                db.execute(
                    "INSERT INTO __fsync_ref_committed VALUES(?1)",
                    [id.as_ref()],
                )?;
            } else {
                db.execute(
                    "UPDATE __fsync_ref_delivery SET attempts=attempts+1 WHERE operation=?1",
                    [id.as_ref()],
                )?;
            }
            tx.commit()?;
            delivery_result(delivery)?;
        }
        self.cleanup(lib).await
    }

    fn waiting_for_prior(&self, d: &Draft) -> Result<bool> {
        // A parent depends on earlier changes to its incident links. A link
        // depends on both parents and on earlier changes to this exact pair.
        // Separate captions on the same photo remain independent. An
        // existing link's caption also has its own revision, independent
        // of a conflicting rename of its collection.
        Ok(self
            .engine
            .conn
            .prepare_cached(
                "SELECT EXISTS(SELECT 1 FROM __fsync_ref_queue WHERE seq<?1 AND (
                (kind=3 AND (?2 IS NULL OR album=?2) AND (?3 IS NULL OR asset=?3)
                    AND NOT (?4 AND action=3 AND sent=0))
                OR (kind=1 AND asset=?3 AND NOT (?5 AND action=2))
                OR (kind=2 AND album=?2 AND NOT (?6 AND action=2))))",
            )?
            .query_row(
                params![
                    d.sequence,
                    d.album,
                    d.asset,
                    matches!(d.kind, Operation::Trash | Operation::DeleteCollection),
                    d.kind == Operation::Unlink,
                    matches!(d.kind, Operation::Unlink | Operation::Annotate)
                ],
                |r| r.get(0),
            )?)
    }

    // A staged row is replaced only when its precondition was explicitly
    // rejected. Unknown results and delivery errors never reach this method.
    fn pause(&self, d: &Draft, id: Option<RefId>, reason: Option<Conflict>) -> Result<()> {
        let db = &self.engine.conn;
        let tx = db.unchecked_transaction()?;
        self.live()?;
        let changed = db.execute(
            "UPDATE __fsync_ref_queue SET operation=NULL,record=NULL,sent=0,conflict=?1,
                expected=coalesce(renewed,expected),renewed=NULL,
                audience=CASE WHEN ?1=4 THEN NULL ELSE audience END
                WHERE seq=?2 AND operation IS ?3 AND conflict=0",
            params![
                reason.map_or(0, |r| r as u8),
                d.sequence,
                id.as_ref().map(|x| x.as_ref())
            ],
        )?;
        if changed != 1 {
            return Err(Error::Stale);
        }
        if let Some(id) = id {
            db.execute(
                "INSERT INTO __fsync_ref_committed VALUES(?1)",
                [id.as_ref()],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Retry a rejected edit against the same target. For owner metadata
    /// the signed history may now prove an unchanged key renewal. The
    /// original base is still required, including after a retry.
    pub fn retry(&mut self, draft: &Draft) -> Result<()> {
        let db = &self.engine.conn;
        let tx = db.unchecked_transaction()?;
        self.live()?;
        let retryable = match draft.conflict {
            Some(Conflict::Permission | Conflict::Policy | Conflict::Duplicate) => true,
            Some(Conflict::Changed) => {
                self.publisher && matches!(draft.kind, Operation::Rename | Operation::Annotate)
            }
            _ => false,
        };
        if draft.operation.is_some()
            || !retryable
            || self.drafts(draft.sequence.saturating_sub(1), 1)?.first() != Some(draft)
        {
            return Err(Error::Stale);
        }
        db.execute(
            "UPDATE __fsync_ref_queue SET conflict=0 WHERE seq=?1",
            [draft.sequence],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// Explicitly discard the exact unpublished values the caller reviewed.
    /// Never discard a dispatched operation with an unknown outcome. Readers
    /// may discard individual drafts. A publisher must include every remaining
    /// draft, because rebuilding from the verified journal also rolls back
    /// unsent parent inserts and their dependent joins. This can remove local
    /// columns attached to a discarded insert. Save private data first.
    pub async fn discard_drafts(&mut self, lib: &mut Library, observed: &[Draft]) -> Result<()> {
        self.check(lib)?;
        if observed.is_empty() {
            return Ok(());
        }
        if self.publisher {
            lib.refresh().await?;
        }
        let db = &self.engine.conn;
        let tx = db.unchecked_transaction()?;
        self.check(lib)?;
        if self.publisher && self.status()?.pending != observed.len() {
            return Err(Error::Stale);
        }
        let [assets, albums, links] = self.tables.names();
        for draft in observed {
            if draft.operation.is_some()
                || draft.sent
                || self.drafts(draft.sequence.saturating_sub(1), 1)?.first() != Some(draft)
            {
                return Err(Error::Stale);
            }
            db.execute(
                "DELETE FROM __fsync_ref_queue WHERE seq=?1",
                [draft.sequence],
            )?;
            if !self.publisher
                && let Some(id) = draft.target
            {
                db.execute(
                    "DELETE FROM __fsync_ref_links WHERE token=?1 AND active=0
                    AND NOT EXISTS (SELECT 1 FROM __fsync_ref_queue WHERE target=?1 AND action=2)",
                    [id.as_ref()],
                )?;
            }
        }
        if self.publisher {
            db.execute("UPDATE __fsync_ref_state SET applying=1", [])?;
            for draft in observed {
                match draft.kind {
                    Operation::Create => db.execute(
                        &format!("DELETE FROM main.{assets} WHERE id=?1"),
                        [draft.asset_id()?],
                    )?,
                    Operation::Collect => db.execute(
                        &format!("DELETE FROM main.{albums} WHERE id=?1"),
                        [draft.album_id()?],
                    )?,
                    Operation::Link => db.execute(
                        &format!("DELETE FROM main.{links} WHERE album_id=?1 AND asset_id=?2"),
                        params![draft.album_id()?, draft.asset_id()?],
                    )?,
                    _ => 0,
                };
            }
            self.project(lib, lib.rows(self.policy)?)?;
            tx.execute(
                "UPDATE __fsync_ref_state SET ready=1,verified=0,position=?1",
                [lib.position()],
            )?;
        } else if self.validated && self.live()? {
            // A receipt can be newer than the latest feed. Restore only
            // the requested targets from their exact accepted local base,
            // then apply any remaining edits to those same associations.
            db.execute("UPDATE __fsync_ref_state SET applying=1,verified=0", [])?;
            for draft in observed {
                let token = draft.target.ok_or(Error::InvalidChange)?;
                db.prepare_cached(&format!("INSERT OR ABORT INTO main.{links}
                    (album_id,asset_id,position,caption)
                    SELECT album,asset,position,caption FROM __fsync_ref_links WHERE token=?1 AND active=1
                    ON CONFLICT(album_id,asset_id) DO UPDATE SET
                      position=excluded.position,caption=excluded.caption"))?.execute([token.as_ref()])?;
                self.overlay(Some(token))?;
            }
            db.execute("UPDATE __fsync_ref_state SET applying=0", [])?;
        } else {
            // Without a trusted base, withhold old local values until replay
            // is replaced by a fresh, complete view.
            tx.execute(
                "UPDATE __fsync_ref_state SET ready=0,verified=0,reset=1,ack=1",
                [],
            )?;
            self.subscription = None;
            self.validated = false;
        }
        tx.commit()?;
        Ok(())
    }

    /// Publish up to the requested number of independent drafts in order.
    /// A rejected item remains available through [Self::drafts]. The publisher
    /// retries a changed policy once only after refreshing and checking the
    /// original target. Lost replies retry the same signed operation.
    pub async fn flush(&mut self, lib: &mut Library, limit: usize) -> Result<Published> {
        self.cleanup(lib).await?;
        let defer_deliveries = self.engine.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM __fsync_ref_queue WHERE action=3)",
            [],
            |r| r.get::<_, bool>(0),
        )?;
        let held = if defer_deliveries {
            self.held_collections()?
        } else {
            self.retry_deliveries(lib, limit).await?;
            BTreeSet::new()
        };
        let mut accepted = 0;
        let mut attempted = 0;
        let mut cursor = 0;
        let mut skipped = false;
        let mut refresh = true;
        while attempted < limit {
            let Some(mut d) = self.drafts(cursor, 1)?.pop() else {
                break;
            };
            cursor = d.sequence;
            if d.conflict.is_some() || (skipped && self.waiting_for_prior(&d)?) {
                skipped = true;
                continue;
            }
            if self.publisher
                && !skipped
                && !d.sent
                && d.operation.is_none()
                && matches!(
                    d.kind,
                    Operation::Create | Operation::Collect | Operation::Link
                )
                && (limit - attempted).min(lib.import_limit()) >= 2
            {
                if refresh {
                    lib.refresh().await?;
                    refresh = false;
                }
                match self
                    .import_rows(lib, &d, (limit - attempted).min(lib.import_limit()))
                    .await?
                {
                    Group::Single => {}
                    Group::RetryIndividually => {
                        // Re-read the now dispatched drafts and their exact
                        // operation IDs. Do not consume the caller's row budget.
                        cursor = d.sequence - 1;
                        continue;
                    }
                    Group::Accepted { count, last } => {
                        cursor = last;
                        accepted += count;
                        attempted += count;
                        if attempted % 64 < count {
                            self.cleanup(lib).await?;
                        }
                        continue;
                    }
                }
            }
            attempted += 1;
            let mut retried = false;
            loop {
                if d.kind == Operation::Collect && d.audience.is_none() && !d.sent {
                    self.pause(&d, d.operation, Some(Conflict::Audience))?;
                    skipped = true;
                    break;
                }
                if !d.sent {
                    if self.publisher {
                        if refresh {
                            lib.refresh().await?;
                            refresh = false;
                        }
                    } else {
                        // A page describes all waiting links. While skipping
                        // drafts that need keys, reuse it until a dispatch
                        // can change the reader's view.
                        if refresh {
                            let page = self.follow(lib, 1_048_576).await?;
                            if !page.complete {
                                return Err(Error::Policy(
                                    "Finish refreshing the shared view before sending an edit",
                                ));
                            }
                            refresh = false;
                        }
                        if d.kind == Operation::Annotate {
                            // A preparing link has not yet presented the
                            // new caption. Keep the draft pending instead
                            // of treating a temporary absence as a change.
                            if let Some(id) = d.target
                                && self.engine.conn.query_row(
                                "SELECT EXISTS(SELECT 1 FROM __fsync_ref_preparing WHERE kind=3 AND alias=?1)",
                                [id.as_ref()], |r|r.get::<_,bool>(0))? {
                                // No dispatch was attempted. A caller
                                // with a budget of one can still send an
                                // unrelated edit while this key is missing.
                                attempted -= 1;
                                skipped = true;
                                break;
                            }
                            // A verified renewal can take effect on a
                            // rejected dispatch, even with an idle feed.
                            let current = self
                                .drafts(d.sequence.saturating_sub(1), 1)?
                                .pop()
                                .ok_or(Error::Stale)?;
                            if d.expected != current.expected && current.operation.is_none() {
                                d.operation = None;
                                d.record = None;
                            }
                            d.expected = current.expected;
                            if d != current {
                                return Err(Error::Stale);
                            }
                        }
                    }
                    if self.already_removed(lib, &d)? {
                        accepted += 1;
                        break;
                    }
                }
                let p = match self.staged(lib, &d).await {
                    Ok(p) => p,
                    Err(e) if !d.sent => {
                        let conflict = match &e {
                            Error::Stale => Some(Conflict::Changed),
                            Error::Sync(error) => Conflict::of(&d, error),
                            _ => None,
                        };
                        if let Some(reason) = conflict {
                            self.pause(&d, d.operation, Some(reason))?;
                            skipped = true;
                            break;
                        }
                        return Err(e);
                    }
                    Err(e) => return Err(e),
                };
                self.check(lib)?;
                if d.sent
                    && d.kind == Operation::Link
                    && let Some(removal) = self.superseding_removal(&d)?
                {
                    if let Some(unlink) = self.undo_link(lib, &d, &p, &removal).await? {
                        d = unlink;
                        refresh = false;
                        continue;
                    }
                    break;
                }
                let changed = self.engine.conn.execute(
                    "UPDATE __fsync_ref_queue SET sent=1 WHERE seq=?1 AND operation=?2 AND record=?3 AND conflict=0",
                    params![d.sequence, p.id().as_ref(), p.record().as_ref()],
                )?;
                if changed != 1 {
                    return Err(Error::Stale);
                }
                if !self.publisher {
                    refresh = true;
                }
                // Replaying a committed add can repair every missing path
                // for its object. Hold that repair behind the user's pending
                // removals, even when the cancelled add belongs to another
                // album in the same interrupted import.
                let publication =
                    if defer_deliveries && p.deliveries() && self.pending_removal(&p)? {
                        match lib.admit(&p).await? {
                            Admission::Rejected(e) => Publication::Rejected(e),
                            Admission::Accepted(receipt) => {
                                if self.accept(lib, &d, &p, &receipt, receipt.existing.is_some())? {
                                    accepted += 1;
                                } else {
                                    skipped = true;
                                }
                                break;
                            }
                        }
                    } else {
                        lib.publish_retained_except(&p, &held).await?
                    };
                match publication {
                    Publication::Rejected(e) => {
                        let Some(reason) = Conflict::of(&d, &e) else {
                            return Err(e.into());
                        };
                        if matches!(d.kind, Operation::Rename | Operation::Annotate)
                            && self.superseding_removal(&d)?.is_some()
                        {
                            let db = &self.engine.conn;
                            let tx = db.unchecked_transaction()?;
                            self.check(lib)?;
                            if db.execute(
                                "DELETE FROM __fsync_ref_queue WHERE seq=?1 AND operation=?2",
                                params![d.sequence, p.id().as_ref()],
                            )? != 1
                            {
                                return Err(Error::Stale);
                            }
                            db.execute(
                                "INSERT INTO __fsync_ref_committed VALUES(?1)",
                                [p.id().as_ref()],
                            )?;
                            tx.commit()?;
                            break;
                        }
                        let retry = !retried
                            && (reason == Conflict::Policy
                                || (e.code() == Some(&ErrorCode::RevisionConflict)
                                    && matches!(d.kind, Operation::Rename | Operation::Annotate))
                                || (e.code() == Some(&ErrorCode::Gone)
                                    && matches!(
                                        d.kind,
                                        Operation::Unlink
                                            | Operation::Trash
                                            | Operation::DeleteCollection
                                    )));
                        self.pause(&d, Some(p.id()), (!retry).then_some(reason))?;
                        if retry {
                            retried = true;
                            refresh = true;
                            d.operation = None;
                            d.record = None;
                            d.sent = false;
                            continue;
                        }
                        skipped = true;
                    }
                    Publication::Committed { receipt, delivery } => {
                        if self.accept(lib, &d, &p, &receipt, delivery.is_ok())? {
                            accepted += 1;
                        } else {
                            skipped = true;
                        }
                        delivery_result(delivery)?;
                    }
                }
                break;
            }
            // The SQLite receipt is already durable. On cancellation the
            // next pass drains these IDs before processing another draft.
            if attempted.is_multiple_of(64) {
                self.cleanup(lib).await?;
            }
        }
        self.cleanup(lib).await?;
        if defer_deliveries {
            self.retry_deliveries(lib, limit).await?;
        }
        let status = self.status()?;
        Ok(Published {
            accepted,
            deliveries: status.deliveries,
            conflicts: status.conflicts,
            pending: status.pending,
        })
    }
}

// A blocked audience cannot hold up unrelated editing. Unexpected errors,
// including transport failures, are reported after preserving the receipt.
fn delivery_result(result: std::result::Result<(), fsync_client::Error>) -> Result<()> {
    match result {
        Ok(()) => Ok(()),
        Err(e)
            if matches!(
                e.code(),
                Some(ErrorCode::PolicyChanged | ErrorCode::Gone | ErrorCode::RevisionConflict)
            ) =>
        {
            Ok(())
        }
        Err(e) => Err(e.into()),
    }
}

impl Binding {
    // The publisher has a verified, complete journal. A reader instead needs
    // coverage for the specific album. Provisional omission alone is never
    // a receipt for a queued removal.
    fn already_removed(&self, lib: &Library, d: &Draft) -> Result<bool> {
        use Operation::*;
        let db = &self.engine.conn;
        let absent = |result: std::result::Result<Hash32, fsync_client::Error>| match result {
            Ok(_) => Ok(false),
            Err(e)
                if matches!(e, fsync_client::Error::NotFound)
                    || e.code() == Some(&ErrorCode::Gone) =>
            {
                Ok(true)
            }
            Err(e) => Err(Error::Sync(e)),
        };
        let ended = match d.kind {
            Trash if self.publisher => {
                absent(lib.revision(&projection::endpoint(db, 1, d.asset_id()?)?.0))?
            }
            DeleteCollection if self.publisher => {
                absent(lib.collection_revision(&projection::endpoint(db, 2, d.album_id()?)?.0))?
            }
            Unlink => {
                let Some(id) = d.target else { return Ok(false) };
                if self.publisher {
                    let collection = projection::endpoint(db, 2, d.album_id()?)?.0;
                    let object = projection::endpoint(db, 1, d.asset_id()?)?.0;
                    absent(lib.link_revision(&LinkKey {
                        id,
                        policy: self.policy,
                        collection,
                        object,
                    }))?
                } else {
                    let catalog = self
                        .subscription
                        .as_ref()
                        .and_then(Subscription::catalog)
                        .ok_or(Error::Stale)?;
                    let space = db
                        .query_row(
                            "SELECT audience FROM __fsync_ref_map WHERE kind=2 AND local=?1",
                            [d.album_id()?],
                            |r| r.get::<_, [u8; 16]>(0),
                        )
                        .optional()?;
                    !catalog.links.contains_key(&id)
                        && space.is_some_and(|s| catalog.verified.contains(&SpaceId(s)))
                }
            }
            _ => false,
        };
        if !ended {
            return Ok(false);
        }
        let tx = db.unchecked_transaction()?;
        self.check(lib)?;
        if d.sent || self.drafts(d.sequence - 1, 1)?.first() != Some(d) {
            return Err(Error::Stale);
        }
        retire(db, d.sequence)?;
        finish_removal(db, d)?;
        if self.publisher {
            db.execute(
                "UPDATE __fsync_ref_state SET position=max(position,?1)",
                [lib.position()],
            )?;
        }
        tx.commit()?;
        Ok(true)
    }
}

// Retire a tombstone's remaining child unlinks only once the parent lifetime
// has ended. A future re-insertion with the same local key is independent.
fn finish_removal(db: &Connection, d: &Draft) -> Result<()> {
    let (kind, field, id) = match d.kind {
        Operation::Unlink => {
            db.execute(
                "DELETE FROM __fsync_ref_links WHERE token=?1",
                [d.target.ok_or(Error::InvalidChange)?.as_ref()],
            )?;
            return Ok(());
        }
        Operation::Trash => (1, "asset", d.asset_id()?),
        Operation::DeleteCollection => (2, "album", d.album_id()?),
        _ => return Err(Error::InvalidChange),
    };
    let old = format!("kind=3 AND action=3 AND {field}=?1 AND seq<?2 AND sent=0");
    db.execute(
        &format!(
            "INSERT INTO __fsync_ref_committed SELECT operation
        FROM __fsync_ref_queue WHERE {old} AND operation IS NOT NULL"
        ),
        params![id, d.sequence],
    )?;
    db.execute(
        &format!("DELETE FROM __fsync_ref_queue WHERE {old}"),
        params![id, d.sequence],
    )?;
    db.execute(
        &format!("DELETE FROM __fsync_ref_links WHERE {field}=?1"),
        [id],
    )?;
    db.execute(
        "UPDATE __fsync_ref_map SET active=0 WHERE kind=?1 AND local=?2",
        params![kind, id],
    )?;
    Ok(())
}

impl Binding {
    fn superseding_removal(&self, d: &Draft) -> Result<Option<Draft>> {
        let seq = self
            .engine
            .conn
            .prepare_cached(
                "SELECT min(seq) FROM __fsync_ref_queue WHERE
            action=3 AND seq>?1 AND ((kind=1 AND asset=?2) OR (kind=2 AND album=?3)
            OR (kind=3 AND album=?3 AND asset=?2))",
            )?
            .query_row(params![d.sequence, d.asset, d.album], |r| {
                r.get::<_, Option<u64>>(0)
            })?;
        let Some(seq) = seq else { return Ok(None) };
        let found = self
            .drafts(seq - 1, 1)?
            .pop()
            .filter(|r| r.sequence == seq)
            .ok_or(Error::Stale)?;
        Ok(Some(found))
    }

    // The user removed an association while an earlier grant's result
    // was unknown. Resolve the outstanding RPC without replaying the add.
    // If admission won, replace its queue slot with the exact unlink so a
    // later parent conflict can never hold the revocation back.
    async fn undo_link(
        &self,
        lib: &mut Library,
        d: &Draft,
        p: &Pending,
        removal: &Draft,
    ) -> Result<Option<Draft>> {
        let Action::Link(link) = &p.statement().action else {
            return Err(Error::InvalidChange);
        };
        let receipt = lib.withdraw_link(p).await?;
        if receipt.is_none() {
            // A successful withdrawal proves only that this add did not
            // commit. An independent publisher can still own the pair.
            // Accepted receipts already refresh the verified journal.
            lib.refresh().await?;
        }
        let live = lib.association(link.key.policy, &link.key.collection, &link.key.object);
        let committed =
            receipt.as_ref().is_some_and(|r| r.existing.is_none()) && live == Some(&link.key);
        let db = &self.engine.conn;
        let tx = db.unchecked_transaction()?;
        self.check(lib)?;
        if self.drafts(d.sequence - 1, 1)?.first() != Some(d)
            || self.superseding_removal(d)?.as_ref() != Some(removal)
        {
            return Err(Error::Stale);
        }
        if removal.kind == Operation::Unlink {
            retire(db, removal.sequence)?;
        }
        db.execute(
            "INSERT INTO __fsync_ref_committed VALUES(?1)",
            [p.id().as_ref()],
        )?;
        let next = if committed {
            projection::bind_link(
                db,
                d.album_id()?,
                d.asset_id()?,
                link.key.id,
                p.record(),
                None,
                None,
            )?;
            db.execute(
                "UPDATE __fsync_ref_queue SET action=3, operation=NULL, record=NULL,
                sent=0, target=?2, expected=?3, position=NULL, caption=NULL WHERE seq=?1",
                params![d.sequence, link.key.id.as_ref(), p.record().as_ref()],
            )?;
            self.drafts(d.sequence - 1, 1)?.pop()
        } else {
            // Never undo another publisher's association. Restore its
            // signed values unless a later local add or parent deletion
            // already determines what the user sees.
            if removal.kind == Operation::Unlink
                && let Some(key) = live
                && !db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM __fsync_ref_queue WHERE seq>?3 AND
                     ((kind=1 AND asset=?2 AND action=3) OR (kind=2 AND album=?1 AND action=3)
                     OR (kind=3 AND asset=?2 AND album=?1 AND action=1)))",
                    params![d.album_id()?, d.asset_id()?, removal.sequence],
                    |r| r.get::<_, bool>(0),
                )?
            {
                let attributes = lib.link_attributes(key)?;
                if attributes.is_none() && !lib.malformed_link(key)? {
                    return Err(fsync_client::Error::KeyUnavailable.into());
                }
                let (position, caption) = payload::show_link(attributes.as_deref());
                let [_, _, links] = self.tables.names();
                db.execute("UPDATE __fsync_ref_state SET applying=1", [])?;
                db.execute(
                    &format!(
                        "INSERT INTO main.{links}(album_id,asset_id,position,caption)
                    VALUES(?1,?2,?3,?4)"
                    ),
                    params![d.album_id()?, d.asset_id()?, position, caption],
                )?;
                projection::bind_link(
                    db,
                    d.album_id()?,
                    d.asset_id()?,
                    key.id,
                    lib.link_revision(key)?,
                    None,
                    None,
                )?;
                db.execute("UPDATE __fsync_ref_state SET applying=0", [])?;
            }
            db.execute("DELETE FROM __fsync_ref_queue WHERE seq=?1", [d.sequence])?;
            None
        };
        tx.commit()?;
        Ok(next)
    }

    // A prior interrupted delivery must not race ahead of a new revocation.
    // Drain it only after resolving the object's affected paths.
    fn pending_removal(&self, p: &Pending) -> Result<bool> {
        let object = match &p.statement().action {
            Action::Link(l) => &l.key.object,
            Action::Update(r) => &r.object,
            _ => return Ok(false),
        };
        Ok(self
            .engine
            .conn
            .prepare_cached(
                "SELECT EXISTS(
            SELECT 1 FROM __fsync_ref_map m JOIN __fsync_ref_queue q
              ON q.asset=m.local OR (q.kind=2 AND (
                EXISTS(SELECT 1 FROM __fsync_ref_links l WHERE l.album=q.album AND l.asset=m.local)
                OR EXISTS(SELECT 1 FROM __fsync_ref_queue a WHERE a.kind=3 AND a.action=1 AND a.sent=1
                  AND a.album=q.album AND a.asset=m.local)))
            WHERE m.kind=1 AND m.alias=?1 AND m.incarnation=?2 AND m.active=1 AND q.action=3)",
            )?
            .query_row(params![object.id.as_ref(), object.incarnation], |r| {
                r.get(0)
            })?)
    }
}

enum Group {
    Single,
    RetryIndividually,
    Accepted { count: usize, last: u64 },
}

impl Binding {
    // Only untouched, independent additions participate. Every ambiguous
    // result goes back through the original, per-operation retry and undo
    // paths. Never reconstruct the batch from changes made after a crash.
    async fn import_rows(&self, lib: &mut Library, first: &Draft, limit: usize) -> Result<Group> {
        let drafts = self.drafts(first.sequence - 1, limit as u32)?;
        let mut rows = Vec::new();
        for d in &drafts {
            if d.kind != first.kind || d.sent || d.operation.is_some() || d.conflict.is_some() {
                break;
            }
            rows.push(match d.kind {
                Operation::Create => NewRow::Object(d.payload()?),
                Operation::Collect => {
                    let Some(space) = d.audience else { break };
                    NewRow::Collection(space, d.payload()?)
                }
                Operation::Link => {
                    let (collection, object) = match self.link_endpoints(lib, d) {
                        Ok(pair) => pair,
                        Err(Error::Stale) => break,
                        Err(Error::Sync(e)) if Conflict::server(&e).is_some() => break,
                        Err(e) => return Err(e),
                    };
                    NewRow::Link {
                        policy: self.policy,
                        collection,
                        object,
                        attributes: d.payload()?,
                        public: vec![],
                    }
                }
                _ => break,
            });
        }
        let group = match lib.prepare_import(&rows).await {
            Ok(Some(group)) => group,
            Ok(None) => return Ok(Group::Single),
            Err(e)
                if Conflict::of(first, &e).is_some()
                    || matches!(e, fsync_client::Error::KeyUnavailable) =>
            {
                return Ok(Group::Single);
            }
            Err(e) => return Err(e.into()),
        };
        let pending = group.operations();
        let db = &self.engine.conn;
        {
            let tx = db.unchecked_transaction()?;
            self.check(lib)?;
            for (p, d) in pending.iter().zip(&drafts) {
                if tx
                    .prepare_cached(
                        "UPDATE __fsync_ref_queue SET operation=?1,record=?2
                     WHERE seq=?3 AND operation IS NULL AND sent=0 AND conflict=0",
                    )?
                    .execute(params![p.id().as_ref(), p.record().as_ref(), d.sequence])?
                    != 1
                {
                    return Err(Error::Stale);
                }
            }
            tx.commit()?;
        }
        lib.stage_import(&group).await?;
        {
            let tx = db.unchecked_transaction()?;
            self.check(lib)?;
            for (p, d) in pending.iter().zip(&drafts) {
                if tx
                    .prepare_cached(
                        "UPDATE __fsync_ref_queue SET sent=1
                     WHERE seq=?1 AND operation=?2 AND record=?3 AND sent=0 AND conflict=0",
                    )?
                    .execute(params![d.sequence, p.id().as_ref(), p.record().as_ref()])?
                    != 1
                {
                    return Err(Error::Stale);
                }
            }
            tx.commit()?;
        }
        let Some(result) = lib.publish_import(&group).await? else {
            return Ok(Group::RetryIndividually);
        };
        let tx = db.unchecked_transaction()?;
        self.check(lib)?;
        for ((p, d), receipt) in pending.iter().zip(&drafts).zip(&result.receipts) {
            if !self.accept_row(lib, d, p, receipt, result.delivery.is_ok())? {
                return Err(Error::InvalidChange);
            }
        }
        tx.commit()?;
        delivery_result(result.delivery)?;
        let count = pending.len();
        Ok(Group::Accepted {
            count,
            last: drafts[count - 1].sequence,
        })
    }
}
