//! Persist a retry ID before dispatch. Advance the public ID map and retire
//! the draft atomically after a verified receipt. SDK cleanup is idempotent.
use super::*;
use fsync_client::references::{Publication, Receipt};
use fsync_proto::ErrorCode;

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

/// Unpublished local values. A rejected caption stays recoverable when
/// its author loses the last path to the source.
pub struct Draft {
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
    /// Local commands accepted, including retries.
    pub accepted: usize,
    /// Accepted edits blocked only on key delivery, including older jobs.
    pub deliveries: usize,
    /// Unpublished drafts remaining.
    pub pending: usize,
}

const SELECT:&str="SELECT seq,kind,action,album,asset,label,revision,position,caption,audience,
    target,expected,operation,record,sent FROM __fsync_ref_queue WHERE seq>?1 ORDER BY seq LIMIT ?2";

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
    })
}

impl Draft {
    fn album_id(&self) -> Result<&[u8]> {
        self.album.as_deref().ok_or(Error::InvalidChange)
    }
    fn asset_id(&self) -> Result<&[u8]> {
        self.asset.as_deref().ok_or(Error::InvalidChange)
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

// Normalize edits before any bytes leave this device. In particular, undoing
// an accidental grant must never send both a grant and its removal. A staged
// operation has an independent durable identity and is never folded away.
fn coalesce(db: &Connection, d: &Draft) -> Result<()> {
    use Operation::*;
    let kind = match d.kind {
        Create | Collect | Link => return Ok(()),
        Edit | Trash => 1,
        Rename | DeleteCollection => 2,
        Annotate | Unlink => 3,
    };
    let removing = matches!(d.kind, Trash | DeleteCollection | Unlink);
    if removing && kind != 3 {
        let (field, id) = if kind == 1 {
            ("asset", d.asset_id()?)
        } else {
            ("album", d.album_id()?)
        };
        // The parent tombstone already invalidates published relationships.
        // Suppress both unsent additions and edits to those relationships.
        db.prepare_cached(&format!("DELETE FROM __fsync_ref_queue WHERE kind=3 AND {field}=?1 AND seq<?2 AND operation IS NULL"))?
            .execute(params![id,d.sequence])?;
    }
    let Some((seq, action)) = db
        .prepare_cached(
            "SELECT seq,action FROM (SELECT * FROM __fsync_ref_queue
          WHERE kind=?1 AND album IS ?2 AND asset IS ?3 AND seq<?4
          ORDER BY seq DESC LIMIT 1)
          WHERE operation IS NULL AND (action=1 OR (action=2 AND target IS ?5 AND expected IS ?6))",
        )?
        .query_row(
            params![
                kind,
                d.album,
                d.asset,
                d.sequence,
                d.target.as_ref().map(|x| x.as_ref()),
                d.expected.as_ref().map(|x| x.as_ref())
            ],
            |r| Ok((r.get::<_, u64>(0)?, r.get::<_, u8>(1)?)),
        )
        .optional()?
    else {
        return Ok(());
    };
    if action == 2 || removing {
        // Keep the last edit in order. Moving a later edit before a queued
        // removal in another album would publish it to the former audience.
        db.prepare_cached("DELETE FROM __fsync_ref_queue WHERE seq=?1")?
            .execute([seq])?;
    } else {
        // Creation must still precede its dependent links. Keep its identity
        // and audience assignment, replacing just the local values.
        db.prepare_cached(
            "UPDATE __fsync_ref_queue SET label=?2,revision=?3,position=?4,caption=?5 WHERE seq=?1",
        )?
        .execute(params![seq, d.label, d.revision, d.position, d.caption])?;
    }
    if action == 1 {
        db.prepare_cached("DELETE FROM __fsync_ref_queue WHERE seq=?1")?
            .execute([d.sequence])?;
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
            if Some(current.revision) != d.expected || current.key.policy != self.policy {
                return Err(Error::Stale);
            }
            return Ok(match d.kind {
                Annotate => sub.prepare_annotation(lib, link, &data, vec![])?,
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
                    lib.prepare_update(&ep, &data)?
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
                if lib.collection_revision(&ep)? != head {
                    return Err(Error::Stale);
                }
                if d.kind == Rename {
                    lib.prepare_collection_label(&ep, &data)?
                } else {
                    lib.prepare_delete_collection(&ep)?
                }
            }
            Link => {
                let (object, head) = asset()?;
                let (collection, label) = album()?;
                if lib.revision(&object)? != head || lib.collection_revision(&collection)? != label
                {
                    return Err(Error::Stale);
                }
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
                if lib.link_revision(&key)? != head {
                    return Err(Error::Stale);
                }
                if d.kind == Annotate {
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
    ) -> Result<()> {
        let db = &self.engine.conn;
        let tx = db.unchecked_transaction()?;
        self.check(lib)?;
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
                let (id, revision) = if let Some(existing) = r.existing {
                    let mut key = l.key.clone();
                    key.id = existing;
                    (existing, lib.link_revision(&key)?)
                } else {
                    (l.key.id, head)
                };
                projection::bind_link(db, d.album_id()?, d.asset_id()?, id, revision)?;
            }
            Action::Annotate(a) => {
                // A reader can lose access after sending a caption. Only
                // advance the original mapping, never recreate a deleted path.
                db.execute(
                    "UPDATE __fsync_ref_links SET head=?1 WHERE token=?2 AND head=?3",
                    params![head.as_ref(), a.key.id.as_ref(), a.previous.as_ref()],
                )?;
                db.execute("UPDATE __fsync_ref_queue SET expected=?1 WHERE target=?2 AND expected=?3 AND seq>?4",
                    params![head.as_ref(),a.key.id.as_ref(),a.previous.as_ref(),d.sequence])?;
            }
            Action::Unlink(k) => {
                db.execute(
                    "DELETE FROM __fsync_ref_links WHERE token=?1",
                    [k.id.as_ref()],
                )?;
            }
            Action::Trash(t) => {
                db.execute(
                    "DELETE FROM __fsync_ref_links WHERE asset=?1",
                    [d.asset_id()?],
                )?;
                db.execute(
                    "UPDATE __fsync_ref_map SET active=0 WHERE kind=1 AND alias=?1",
                    [t.object.id.as_ref()],
                )?;
            }
            Action::DeleteCollection(c) => {
                db.execute(
                    "DELETE FROM __fsync_ref_links WHERE album=?1",
                    [d.album_id()?],
                )?;
                db.execute(
                    "UPDATE __fsync_ref_map SET active=0 WHERE kind=2 AND alias=?1",
                    [c.id.as_ref()],
                )?;
            }
            _ => return Err(Error::InvalidChange),
        }
        let removed = db.execute(
            "DELETE FROM __fsync_ref_queue WHERE seq=?1 AND operation=?2 AND record=?3 AND sent=1",
            params![d.sequence, p.id().as_ref(), head.as_ref()],
        )?;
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
        tx.commit()?;
        Ok(())
    }

    async fn cleanup(&self, lib: &Library) -> Result<()> {
        loop {
            self.check(lib)?;
            let next = self
                .engine
                .conn
                .query_row(
                    "SELECT operation FROM __fsync_ref_committed LIMIT 1",
                    [],
                    |r| Ok(RefId(r.get(0)?)),
                )
                .optional()?;
            let Some(id) = next else {
                return Ok(());
            };
            lib.discard(id).await?;
            self.engine.conn.execute(
                "DELETE FROM __fsync_ref_committed WHERE operation=?1",
                [id.as_ref()],
            )?;
        }
    }

    // These jobs have receipts. Never re-prepare or supersede them as
    // ordinary local edits. Try each at most once per pass, oldest first.
    async fn retry_deliveries(&self, lib: &mut Library, limit: usize) -> Result<()> {
        self.check(lib)?;
        let db = &self.engine.conn;
        let jobs=db.prepare_cached("SELECT operation,record FROM __fsync_ref_delivery ORDER BY attempts,rowid LIMIT ?1")?
            .query_map([limit.min(64)],|r|Ok((RefId(r.get(0)?),Hash32(r.get(1)?))))?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for (id, record) in jobs {
            self.check(lib)?;
            let p = lib.staged(id).await?.ok_or(Error::MissingDependency)?;
            if p.record() != record {
                return Err(Error::InvalidChange);
            }
            let Publication::Committed { delivery, .. } = lib.publish_retained(&p).await? else {
                return Err(Error::InvalidChange);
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

    /// Publish up to the requested number of pending commands in order.
    /// Lost replies retry the same signed operation. A conflict preserves
    /// that draft and all subsequent work for explicit resolution.
    pub async fn flush(&mut self, lib: &mut Library, limit: usize) -> Result<Published> {
        self.cleanup(lib).await?;
        self.retry_deliveries(lib, limit).await?;
        let mut accepted = 0;
        while accepted < limit {
            let Some(d) = self.drafts(0, 1)?.pop() else {
                break;
            };
            if d.operation.is_none() || !d.sent {
                if self.publisher {
                    if accepted == 0 {
                        lib.refresh().await?;
                    }
                } else if !self.follow(lib, 1_048_576).await?.complete {
                    return Err(Error::Policy(
                        "Finish refreshing the shared view before sending an edit",
                    ));
                }
            }
            let p = self.staged(lib, &d).await?;
            self.check(lib)?;
            let changed = self.engine.conn.execute(
                "UPDATE __fsync_ref_queue SET sent=1 WHERE seq=?1 AND operation=?2 AND record=?3",
                params![d.sequence, p.id().as_ref(), p.record().as_ref()],
            )?;
            if changed != 1 {
                return Err(Error::Stale);
            }
            match lib.publish_retained(&p).await? {
                Publication::Rejected(err) => return Err(err.into()),
                Publication::Committed { receipt, delivery } => {
                    self.accept(lib, &d, &p, &receipt, delivery.is_ok())?;
                    delivery_result(delivery)?;
                }
            }
            self.cleanup(lib).await?;
            accepted += 1;
        }
        let status = self.status()?;
        Ok(Published {
            accepted,
            deliveries: status.deliveries,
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
