//! Local IDs are stable across loss and recovery of access. A restored
//! incarnation is a new lifetime. Neither a label nor the local PK is an alias.
use super::*;

pub(super) fn endpoint(db: &Connection, kind: u8, local: &[u8]) -> Result<(Endpoint, Hash32)> {
    db.prepare_cached("SELECT alias,incarnation,head FROM __fsync_ref_map WHERE kind=?1 AND local=?2 AND active=1")?
        .query_row(params![kind,local],|r|Ok((Endpoint{id:RefId(r.get(0)?),incarnation:r.get(1)?},Hash32(r.get(2)?))))
        .optional()?.ok_or(Error::Stale)
}

pub(super) fn association(db: &Connection, album: &[u8], asset: &[u8]) -> Result<(RefId, Hash32)> {
    db.prepare_cached(
        "SELECT token,head FROM __fsync_ref_links WHERE album=?1 AND asset=?2 AND active=1",
    )?
    .query_row(params![album, asset], |r| {
        Ok((RefId(r.get(0)?), Hash32(r.get(1)?)))
    })
    .optional()?
    .ok_or(Error::Stale)
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum Projection {
    Replace,
    Edit,
    AddLinks,
}

fn local_id(db: &Connection, kind: u8, ep: &Endpoint, create: bool) -> Result<Vec<u8>> {
    let row=db.prepare_cached("SELECT local FROM __fsync_ref_map WHERE kind=?1 AND alias=?2 AND incarnation=?3 AND (active=1 OR ?4)")?
        .query_row(params![kind,ep.id.as_ref(),ep.incarnation,create],|r|r.get::<_,Vec<u8>>(0)).optional()?;
    match row {
        Some(id) => Ok(id),
        None if create => Ok(random_id()?.as_ref().to_vec()),
        None => Err(Error::InvalidChange),
    }
}

pub(super) fn bind(
    db: &Connection,
    lib: &Library,
    local: &[u8],
    ep: &Endpoint,
    head: Hash32,
    audience: Option<SpaceId>,
) -> Result<()> {
    let kind = if audience.is_some() { 2 } else { 1 };
    let role = audience.map(|space| lib.audience_role(space)).transpose()?;
    db.prepare_cached("INSERT INTO __fsync_ref_map(kind,local,alias,incarnation,head,audience,active,editable,removable)
        VALUES(?1,?2,?3,?4,?5,?6,1,?7,?8)
        ON CONFLICT(kind,local) DO UPDATE SET alias=excluded.alias,incarnation=excluded.incarnation,
        head=excluded.head,audience=excluded.audience,active=1,editable=excluded.editable,removable=excluded.removable")?
        .execute(params![kind,local,ep.id.as_ref(),ep.incarnation,head.as_ref(),audience.as_ref().map(|id|id.as_ref()),role.is_some_and(|r|r.can_write()),role.is_some_and(|r|r.is_admin())])?;
    Ok(())
}

pub(super) fn bind_link(
    db: &Connection,
    album: &[u8],
    asset: &[u8],
    token: RefId,
    head: Hash32,
    position: Option<i64>,
    caption: Option<&str>,
) -> Result<()> {
    db.prepare_cached("INSERT INTO __fsync_ref_links(album,asset,token,head,active,position,caption)
         VALUES(?1,?2,?3,?4,1,?5,?6) ON CONFLICT(album,asset) DO UPDATE SET
            token=excluded.token,head=excluded.head,active=1,position=excluded.position,caption=excluded.caption")?
        .execute(params![album,asset,token.as_ref(),head.as_ref(),position,caption])?;
    Ok(())
}

/// Kind of row waiting for the current audience's access material.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PreparingKind {
    /// Shared object metadata.
    Object = 1,
    /// Album name.
    Collection = 2,
    /// Link fields or a missing endpoint.
    Link = 3,
}

/// A verified alias whose local row cannot be populated yet.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Preparing {
    /// Position in this projection. Start at zero after each new cut.
    pub sequence: u64,
    /// The application table this row will populate.
    pub kind: PreparingKind,
    /// Public identifier, independent of the application primary key.
    pub alias: RefId,
    /// Signed head awaiting delivery.
    pub revision: Hash32,
}

impl Binding {
    /// List unavailable rows without hiding unrelated, ready albums.
    pub fn preparing(&self, after: u64, limit: u32) -> Result<Vec<Preparing>> {
        let tx = self.engine.conn.unchecked_transaction()?;
        self.ready()?;
        let result=tx.prepare_cached(
            "SELECT seq,kind,alias,revision FROM __fsync_ref_preparing WHERE seq>?1 ORDER BY seq LIMIT ?2"
        )?.query_map(params![after,limit],|row|{
            let kind=match row.get::<_,u8>(1)?{
                1=>PreparingKind::Object,
                2=>PreparingKind::Collection,
                3=>PreparingKind::Link,
                _=>return Err(rusqlite::Error::InvalidQuery),
            };
            Ok(Preparing{sequence:row.get(0)?,kind,alias:RefId(row.get(2)?),revision:Hash32(row.get(3)?)})
        })?.collect::<rusqlite::Result<Vec<_>>>()?;
        tx.commit()?;
        Ok(result)
    }

    // A refresh can run between local edits or while sending several of
    // them. Reapply only drafts for the exact link and base in this view.
    // Never resurrect a removed link or apply a caption to its replacement.
    // If the current head is our own unacknowledged edit, the feed has
    // caught up before the receipt. Keep later local edits to that base
    // visible too. Only the receipt can advance their durable precondition.
    pub(super) fn overlay(&self, token: Option<RefId>) -> Result<()> {
        if self.publisher {
            return Ok(());
        }
        let db = &self.engine.conn;
        let [_, _, links] = self.tables.names();
        let mut query = db.prepare_cached(
            "SELECT m.album,m.asset,q.action,q.position,q.caption
             FROM __fsync_ref_queue q JOIN __fsync_ref_links m
                ON m.token=q.target AND m.active=1
                AND (q.action=3 OR m.head IN (q.expected,q.renewed)
                    OR (q.sent=0 AND EXISTS (
                        SELECT 1 FROM __fsync_ref_queue prior
                        WHERE prior.target=q.target AND prior.expected=q.expected
                            AND prior.seq<q.seq AND prior.sent=1
                            AND prior.kind=3 AND prior.action=2 AND prior.record=m.head
                            AND prior.position IS m.position AND prior.caption IS m.caption)))
             WHERE (?1 IS NULL OR m.token=?1) AND q.kind=3 ORDER BY q.seq",
        )?;
        let mut edit=db.prepare_cached(&format!(
            "UPDATE OR ABORT main.{links} SET position=?3,caption=?4 WHERE album_id=?1 AND asset_id=?2"
        ))?;
        let mut remove = db.prepare_cached(&format!(
            "DELETE FROM main.{links} WHERE album_id=?1 AND asset_id=?2"
        ))?;
        let mut rows = query.query([token.as_ref().map(|x| x.as_ref())])?;
        while let Some(row) = rows.next()? {
            let album = row.get_ref(0)?;
            let asset = row.get_ref(1)?;
            match row.get::<_, u8>(2)? {
                2 => edit.execute(params![album, asset, row.get_ref(3)?, row.get_ref(4)?])?,
                3 => remove.execute(params![album, asset])?,
                _ => return Err(Error::InvalidChange),
            };
        }
        Ok(())
    }

    // Apply only a completely validated replacement or a complete publisher
    // journal. Withhold just the rows that lack current access and any joins
    // that depend on them. Do not retain the previous revision of those rows.
    pub(super) fn project<'a>(
        &self,
        lib: &Library,
        rows: impl Iterator<Item = std::result::Result<Row<'a>, fsync_client::Error>>,
    ) -> Result<bool> {
        self.apply_rows(lib, rows, Projection::Replace)
    }

    pub(super) fn apply_rows<'a>(
        &self,
        lib: &Library,
        rows: impl Iterator<Item = std::result::Result<Row<'a>, fsync_client::Error>>,
        mode: Projection,
    ) -> Result<bool> {
        let incremental = mode != Projection::Replace;
        let db = &self.engine.conn;
        let [assets, albums, links] = self.tables.names();
        if incremental {
            db.execute("UPDATE __fsync_ref_state SET applying=1", [])?;
        } else {
            db.execute_batch(
                "DELETE FROM __fsync_ref_preparing;
            UPDATE __fsync_ref_state SET applying=1;
            UPDATE __fsync_ref_map SET active=2 WHERE active=1;
            UPDATE __fsync_ref_links SET active=2;",
            )?;
        }
        let mut edit_asset = db.prepare_cached(&format!(
            "UPDATE OR ABORT main.{assets} SET title=?2,revision=?3 WHERE id=?1"
        ))?;
        let mut add_asset = db.prepare_cached(&format!(
            "INSERT OR ABORT INTO main.{assets}(id,title,revision) VALUES(?1,?2,?3)"
        ))?;
        let mut edit_album = db.prepare_cached(&format!(
            "UPDATE OR ABORT main.{albums} SET name=?2 WHERE id=?1"
        ))?;
        let mut add_album = db.prepare_cached(&format!(
            "INSERT OR ABORT INTO main.{albums}(id,name) VALUES(?1,?2)"
        ))?;
        let mut edit_link=db.prepare_cached(&format!("UPDATE OR ABORT main.{links} SET position=?3,caption=?4 WHERE album_id=?1 AND asset_id=?2"))?;
        let mut add_link=db.prepare_cached(&format!("INSERT OR ABORT INTO main.{links}(album_id,asset_id,position,caption) VALUES(?1,?2,?3,?4)"))?;
        let mut waiting = db.prepare_cached(
            "INSERT INTO __fsync_ref_preparing(kind,alias,revision,incarnation) VALUES(?1,?2,?3,?4)",
        )?;
        let mut withheld = std::collections::BTreeSet::new();
        let mut renewed = 0;
        for entry in rows {
            match entry? {
                Row::Object {
                    object,
                    revision,
                    metadata: Some(data),
                } => {
                    // Only an authenticated addition or a full replacement
                    // can introduce an object or reactivate its local ID.
                    let id = local_id(db, 1, object, mode != Projection::Edit)?;
                    let (title, value) = payload::read_asset(&data)?;
                    let args = params![id, title, value];
                    if edit_asset.execute(args)? == 0 {
                        add_asset.execute(args)?;
                    }
                    bind(db, lib, &id, object, revision, None)?;
                }
                Row::Collection {
                    collection,
                    revision,
                    audience,
                    metadata: Some(data),
                } => {
                    let id = local_id(db, 2, collection, !incremental)?;
                    let name = payload::read_album(&data)?;
                    let args = params![id, name];
                    if edit_album.execute(args)? == 0 {
                        add_album.execute(args)?;
                    }
                    bind(db, lib, &id, collection, revision, Some(audience))?;
                }
                Row::Link {
                    key,
                    revision,
                    previous,
                    attributes,
                    malformed,
                    public,
                } => {
                    if !public.is_empty() || key.policy != self.policy {
                        return Err(Error::InvalidChange);
                    }
                    if (attributes.is_none() && !malformed)
                        || withheld.contains(&(1, key.object.id))
                        || withheld.contains(&(2, key.collection.id))
                    {
                        waiting.execute(params![3, key.id.as_ref(), revision.as_ref(), 0])?;
                        continue;
                    }
                    let album = local_id(db, 2, &key.collection, false)?;
                    let asset = local_id(db, 1, &key.object, false)?;
                    let (position, caption) = payload::show_link(attributes.as_deref());
                    if !self.publisher
                        && let Some(prior) = previous
                    {
                        // Match an adjacent renewal against the committed
                        // image or the exact signed predecessor sent by us.
                        // In the latter case only *later unsent* edits can
                        // move. The dispatch itself still needs a receipt.
                        // A different association never inherits this proof.
                        renewed += db
                            .prepare_cached(
                                "UPDATE __fsync_ref_queue AS draft SET renewed=?1
                             WHERE target=?2 AND kind=3 AND action=2 AND conflict IN (0,3)
                             AND ((coalesce(renewed,expected)=?3 AND EXISTS
                                 (SELECT 1 FROM __fsync_ref_links WHERE token=?2 AND head=?3
                                  AND position IS ?4 AND caption IS ?5))
                                OR (sent=0 AND EXISTS
                                 (SELECT 1 FROM __fsync_ref_queue sent_draft
                                  WHERE sent_draft.target=?2 AND sent_draft.sent=1
                                    AND sent_draft.kind=3 AND sent_draft.action=2
                                    AND sent_draft.record=?3 AND sent_draft.seq<draft.seq
                                    AND sent_draft.expected=draft.expected
                                    AND sent_draft.position IS ?4 AND sent_draft.caption IS ?5)))",
                            )?
                            .execute(params![
                                revision.as_ref(),
                                key.id.as_ref(),
                                prior.as_ref(),
                                position,
                                caption
                            ])?;
                    }
                    // A new association between the same two endpoints is
                    // a new lifetime, including its device-only columns.
                    db.prepare_cached(&format!("DELETE FROM main.{links}
                        WHERE album_id=?1 AND asset_id=?2 AND EXISTS
                        (SELECT 1 FROM __fsync_ref_links WHERE album=?1 AND asset=?2 AND token!=?3)"))?
                        .execute(params![album,asset,key.id.as_ref()])?;
                    let args = params![album, asset, position, caption];
                    if edit_link.execute(args)? == 0 {
                        add_link.execute(args)?;
                    }
                    let base = if self.publisher {
                        (None, None)
                    } else {
                        (position, caption.as_deref())
                    };
                    bind_link(db, &album, &asset, key.id, revision, base.0, base.1)?;
                }
                Row::Object {
                    object,
                    revision,
                    metadata: None,
                } => {
                    waiting.execute(params![
                        1,
                        object.id.as_ref(),
                        revision.as_ref(),
                        object.incarnation
                    ])?;
                    withheld.insert((1, object.id));
                }
                Row::Collection {
                    collection,
                    revision,
                    metadata: None,
                    ..
                } => {
                    waiting.execute(params![
                        2,
                        collection.id.as_ref(),
                        revision.as_ref(),
                        collection.incarnation
                    ])?;
                    withheld.insert((2, collection.id));
                }
            }
        }
        if renewed != 0 {
            // Only unsent operations can be retired here. A dispatched
            // operation must be replayed with its original bytes until the
            // server definitely accepts or rejects it.
            db.execute_batch("
                INSERT OR IGNORE INTO __fsync_ref_committed
                    SELECT operation FROM __fsync_ref_queue
                    WHERE renewed IS NOT NULL AND sent=0 AND operation IS NOT NULL;
                UPDATE __fsync_ref_queue SET expected=renewed,renewed=NULL,operation=NULL,record=NULL
                    WHERE renewed IS NOT NULL AND sent=0;")?;
        }
        if incremental {
            self.overlay(None)?;
            db.execute("UPDATE __fsync_ref_state SET applying=0", [])?;
            return Ok(true);
        }
        self.preserve_private_columns()?;
        self.overlay(None)?;
        // Losing access only withdraws a row from the local view. Capture is
        // disabled and the permanent identity map survives later re-admission.
        db.execute_batch(&format!("
            DELETE FROM main.{links} WHERE (album_id,asset_id) IN
                (SELECT album,asset FROM __fsync_ref_links WHERE active=2);
            -- An authorized but still preparing link can be absent from
            -- the app tables across a restart. Retain only the committed
            -- image needed to compare drafts when the new key arrives.
            UPDATE __fsync_ref_links SET active=0 WHERE active=2
                AND EXISTS (SELECT 1 FROM __fsync_ref_preparing WHERE kind=3 AND alias=token)
                AND EXISTS (SELECT 1 FROM __fsync_ref_queue WHERE kind=3 AND action=2
                    AND conflict IN (0,3) AND target=token AND coalesce(renewed,expected)=head);
            DELETE FROM __fsync_ref_links WHERE active=2;
            DELETE FROM main.{assets} WHERE id IN (SELECT local FROM __fsync_ref_map WHERE kind=1 AND active=2);
            DELETE FROM main.{albums} WHERE id IN (SELECT local FROM __fsync_ref_map WHERE kind=2 AND active=2);
            UPDATE __fsync_ref_map SET active=0,editable=0,removable=0 WHERE active=2;
            UPDATE __fsync_ref_state SET applying=0;"))?;
        Ok(true)
    }

    /// Reconcile owner changes from other publishers. Local unpublished rows
    /// have priority and must be sent or explicitly resolved first.
    pub async fn refresh(&mut self, lib: &mut Library) -> Result<Status> {
        self.check(lib)?;
        if !self.publisher {
            return Err(OWNER_ONLY);
        }
        if self.status()?.pending != 0 {
            return Err(Error::Policy(
                "Publish or resolve the pending drafts before replacing the local view",
            ));
        }
        lib.refresh().await?;
        let db = &self.engine.conn;
        let tx = db.unchecked_transaction()?;
        self.check(lib)?;
        let ready = self.project(lib, lib.rows(self.policy)?)?;
        tx.execute(
            "UPDATE __fsync_ref_state SET ready=?1,verified=0,position=?2",
            params![ready, lib.position()],
        )?;
        tx.commit()?;
        self.status()
    }
}

// Withhold stale shared values while keys are being prepared. Save only
// application-defined columns, preserving SQLite storage classes (including
// NULL) and restoring only to the exact same lifetime. Permanent withdrawals
// remove saved values along with the rest of the projection.
impl Binding {
    fn preserve_private_columns(&self) -> Result<()> {
        use crate::schema::ident;
        let db = &self.engine.conn;
        if !db.query_row(
            "SELECT EXISTS(SELECT 1 FROM __fsync_ref_preparing)
            OR EXISTS(SELECT 1 FROM __fsync_ref_private)",
            [],
            |r| r.get::<_, bool>(0),
        )? {
            return Ok(());
        }
        let mut fields = db.prepare_cached("SELECT name FROM pragma_table_xinfo(?1,'main')")?;
        let specs: [(&str, &[&str]); 3] = [
            (&self.tables.assets, &["id", "title", "revision"]),
            (&self.tables.albums, &["id", "name"]),
            (
                &self.tables.links,
                &["asset_id", "album_id", "position", "caption"],
            ),
        ];
        for (i, (name, shared)) in specs.into_iter().enumerate() {
            let kind = i + 1;
            let table = ident(name);
            let (mapping, match_local, alias, lifetime) = if kind == 3 {
                (
                    "__fsync_ref_links m",
                    "r.asset_id=m.asset AND r.album_id=m.album",
                    "m.token",
                    "0",
                )
            } else {
                (
                    "__fsync_ref_map m",
                    "r.id=m.local AND m.kind=?1",
                    "m.alias",
                    "m.incarnation",
                )
            };
            let mut columns = fields.query([name])?;
            while let Some(row) = columns.next()? {
                let field: String = row.get(0)?;
                if shared.iter().any(|key| field.eq_ignore_ascii_case(key)) {
                    continue;
                }
                let col = ident(&field);
                let args = params![kind, field];
                db.execute(
                    &format!(
                        "INSERT INTO __fsync_ref_private
                    SELECT ?1,{alias},{lifetime},?2,r.{col}
                    FROM main.{table} r JOIN {mapping} ON {match_local}
                    JOIN __fsync_ref_preparing w ON w.kind=?1 AND w.alias={alias}
                        AND w.incarnation={lifetime} WHERE m.active=2"
                    ),
                    args,
                )?;
                db.execute(
                    &format!(
                        "UPDATE OR ABORT main.{table} AS r SET {col}=saved.cell
                    FROM {mapping} JOIN __fsync_ref_private saved ON saved.kind=?1
                        AND saved.alias={alias} AND saved.incarnation={lifetime} AND saved.field=?2
                    WHERE m.active=1 AND {match_local}"
                    ),
                    args,
                )?;
            }
        }
        db.execute(
            "DELETE FROM __fsync_ref_private AS saved WHERE NOT EXISTS
            (SELECT 1 FROM __fsync_ref_preparing w WHERE w.kind=saved.kind
                AND w.alias=saved.alias AND w.incarnation=saved.incarnation)",
            [],
        )?;
        Ok(())
    }
}
