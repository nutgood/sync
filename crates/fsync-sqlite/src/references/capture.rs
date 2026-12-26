//! The application write and the draft share one SQLite transaction. Capture
//! triggers are connection-local. Metadata, assignments and the queue persist.
use super::*;

pub const INSTALL:&str="
CREATE TABLE __fsync_ref_state(
    singleton INTEGER PRIMARY KEY CHECK(singleton=1),
    device BLOB NOT NULL, policy BLOB NOT NULL, tables TEXT NOT NULL,
    publisher INTEGER NOT NULL, access INTEGER NOT NULL, session BLOB NOT NULL,
    applying INTEGER NOT NULL DEFAULT 0, ready INTEGER NOT NULL, verified INTEGER NOT NULL DEFAULT 0,
    position INTEGER NOT NULL DEFAULT 0, pages INTEGER NOT NULL DEFAULT 0,
    reset INTEGER NOT NULL DEFAULT 0, ack INTEGER NOT NULL DEFAULT 1,
    page_start INTEGER NOT NULL DEFAULT 0, page_base INTEGER NOT NULL DEFAULT 0,
    prior_cut INTEGER, format INTEGER NOT NULL DEFAULT 1
) STRICT;
CREATE TABLE __fsync_ref_expected(space BLOB PRIMARY KEY) STRICT;
CREATE TABLE __fsync_ref_map(
    kind INTEGER NOT NULL, local BLOB NOT NULL, alias BLOB NOT NULL,
    incarnation INTEGER NOT NULL, head BLOB NOT NULL, audience BLOB,
    active INTEGER NOT NULL, editable INTEGER NOT NULL, removable INTEGER NOT NULL,
    PRIMARY KEY(kind,local), UNIQUE(kind,alias,incarnation)
) STRICT, WITHOUT ROWID;
CREATE TABLE __fsync_ref_links(
    album BLOB NOT NULL, asset BLOB NOT NULL,
    token BLOB NOT NULL UNIQUE, head BLOB NOT NULL, active INTEGER NOT NULL,
    position INTEGER, caption TEXT,
    PRIMARY KEY(album,asset)
) STRICT, WITHOUT ROWID;
CREATE INDEX __fsync_ref_reverse ON __fsync_ref_links(asset,album);
CREATE TABLE __fsync_ref_queue(
    seq INTEGER PRIMARY KEY AUTOINCREMENT, kind INTEGER NOT NULL, action INTEGER NOT NULL,
    album BLOB, asset BLOB, label TEXT, revision BLOB, position INTEGER,
    caption TEXT, audience BLOB, target BLOB, expected BLOB, operation BLOB, record BLOB,
    sent INTEGER NOT NULL DEFAULT 0, conflict INTEGER NOT NULL DEFAULT 0, renewed BLOB
) STRICT;
CREATE INDEX __fsync_ref_conflicts ON __fsync_ref_queue(conflict,seq) WHERE conflict<>0;
CREATE INDEX __fsync_ref_pair ON __fsync_ref_queue(kind,album,asset,seq);
CREATE INDEX __fsync_ref_asset ON __fsync_ref_queue(asset,seq) WHERE kind=3;
CREATE INDEX __fsync_ref_drafts ON __fsync_ref_queue(target,expected);
CREATE TABLE __fsync_ref_delivery(
    operation BLOB PRIMARY KEY, record BLOB NOT NULL, attempts INTEGER NOT NULL DEFAULT 0
) STRICT;
CREATE INDEX __fsync_ref_retries ON __fsync_ref_delivery(attempts);
CREATE TABLE __fsync_ref_committed(operation BLOB PRIMARY KEY) STRICT;
CREATE TABLE __fsync_ref_preparing(
    seq INTEGER PRIMARY KEY,kind INTEGER NOT NULL,alias BLOB NOT NULL,revision BLOB NOT NULL,
    incarnation INTEGER NOT NULL,
    UNIQUE(kind,alias)
) STRICT;
CREATE TABLE __fsync_ref_private(
    kind INTEGER NOT NULL, alias BLOB NOT NULL, incarnation INTEGER NOT NULL,
    field TEXT NOT NULL, cell ANY,
    PRIMARY KEY(kind,alias,incarnation,field)
) STRICT, WITHOUT ROWID;
CREATE TABLE __fsync_ref_pages(seq INTEGER PRIMARY KEY, page BLOB NOT NULL) STRICT;
";

pub fn clean(db: &Connection) -> Result<()> {
    if !db.is_autocommit() || db.query_row("SELECT EXISTS(SELECT 1 FROM pragma_database_list WHERE name NOT IN ('main','temp')) OR
        EXISTS(SELECT 1 FROM sqlite_temp_schema WHERE lower(name) GLOB '__fsync_ref_*') OR
        EXISTS(SELECT 1 FROM sqlite_schema WHERE type IN ('view','trigger') AND lower(name) GLOB '__fsync_ref_*')",[],|r|r.get::<_,bool>(0))? {
        return Err(Error::Schema("Use a dedicated connection with no attached databases or reserved views and triggers".into()));
    }
    Ok(())
}

// The pilot schema before version 1 did not track the retained cut,
// withdrawal state or private columns. Never open it as a fresh journal.
pub fn verify_format(db: &Connection) -> Result<()> {
    if !db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('__fsync_ref_state','main') WHERE name='format')",
        [],|r|r.get::<_,bool>(0),
    )? || !db.query_row(
        "SELECT EXISTS(SELECT 1 FROM main.__fsync_ref_state WHERE singleton=1 AND format=1)",
        [],|r|r.get::<_,bool>(0),
    )? {
        return Err(Error::Schema("Unsupported shared reference projection format. Keep this database and its drafts for migration.".into()));
    }
    Ok(())
}

const LOCAL: &str = "(SELECT applying=0 FROM __fsync_ref_state)";
const OWNER: &str = "(SELECT publisher FROM __fsync_ref_state)";

pub fn install(db: &Connection, tables: &Tables) -> Result<()> {
    // Additive upgrade for a version-one binding with existing drafts.
    // A missing proof is never interpreted as permission to rebase.
    if !db.query_row(
        "SELECT EXISTS(SELECT 1 FROM pragma_table_info('__fsync_ref_queue','main') WHERE name='renewed')",
        [],|r|r.get::<_,bool>(0),
    )? {
        db.execute("ALTER TABLE main.__fsync_ref_queue ADD COLUMN renewed BLOB", [])?;
    }
    let [assets, albums, links] = tables.names();
    for (table, kind, label, revision, key) in [
        (&assets, 1, "NEW.title", "NEW.revision", "asset"),
        (&albums, 2, "NEW.name", "NULL", "album"),
    ] {
        db.execute_batch(&format!("
        CREATE TEMP TRIGGER __fsync_ref_capture_key_{kind}
        BEFORE UPDATE ON main.{table} WHEN {LOCAL} AND OLD.id IS NOT NEW.id
        BEGIN SELECT RAISE(ABORT,'Shared reference IDs are immutable'); END;
        CREATE TEMP TRIGGER __fsync_ref_capture_add_{kind}
        AFTER INSERT ON main.{table} WHEN {LOCAL}
        BEGIN
          SELECT CASE WHEN NOT {OWNER} THEN RAISE(ABORT,'Cannot add a source in a shared view') END;
          INSERT INTO __fsync_ref_queue(kind,action,{key},label,revision) VALUES({kind},1,NEW.id,{label},{revision});
        END;
        CREATE TEMP TRIGGER __fsync_ref_capture_edit_{kind}
        AFTER UPDATE ON main.{table} WHEN {LOCAL} AND ({label} IS NOT {old_label} OR {revision} IS NOT {old_revision})
        BEGIN
          SELECT CASE WHEN NOT {OWNER} THEN RAISE(ABORT,'Cannot edit a shared source') END;
          INSERT INTO __fsync_ref_queue(kind,action,{key},label,revision) VALUES({kind},2,NEW.id,{label},{revision});
        END;
        CREATE TEMP TRIGGER __fsync_ref_capture_remove_{kind}
        AFTER DELETE ON main.{table} WHEN {LOCAL}
        BEGIN
          SELECT CASE WHEN NOT {OWNER} THEN RAISE(ABORT,'Cannot delete a shared source') END;
          INSERT INTO __fsync_ref_queue(kind,action,{key}) VALUES({kind},3,OLD.id);
        END;",
        old_label=label.replace("NEW.","OLD."),old_revision=revision.replace("NEW.","OLD.")))?;
    }
    // In a foreign-key cascade the deleted parent has already disappeared.
    // Only an independent DELETE from the join table emits an unlink.
    db.execute_batch(&format!("
    CREATE TEMP TRIGGER __fsync_ref_capture_key_3
    BEFORE UPDATE ON main.{links} WHEN {LOCAL}
      AND (OLD.asset_id IS NOT NEW.asset_id OR OLD.album_id IS NOT NEW.album_id)
    BEGIN SELECT RAISE(ABORT,'Remove a link and add a new one to change its endpoints'); END;
    CREATE TEMP TRIGGER __fsync_ref_capture_add_3
    AFTER INSERT ON main.{links} WHEN {LOCAL}
    BEGIN
      SELECT CASE WHEN NOT {OWNER} THEN RAISE(ABORT,'Only the publisher can authorize a new link') END;
      INSERT INTO __fsync_ref_queue(kind,action,album,asset,position,caption)
        VALUES(3,1,NEW.album_id,NEW.asset_id,NEW.position,NEW.caption);
    END;
    CREATE TEMP TRIGGER __fsync_ref_capture_edit_3
    AFTER UPDATE ON main.{links} WHEN {LOCAL} AND (NEW.position IS NOT OLD.position OR NEW.caption IS NOT OLD.caption)
    BEGIN
      SELECT CASE WHEN NOT {OWNER} AND NOT EXISTS(SELECT 1 FROM __fsync_ref_map
        WHERE kind=2 AND local=OLD.album_id AND editable AND active=1)
        THEN RAISE(ABORT,'This album requires write access') END;
      INSERT INTO __fsync_ref_queue(kind,action,album,asset,position,caption,target,expected)
        VALUES(3,2,NEW.album_id,NEW.asset_id,NEW.position,NEW.caption,
        (SELECT token FROM __fsync_ref_links WHERE album=NEW.album_id AND asset=NEW.asset_id),
        (SELECT head FROM __fsync_ref_links WHERE album=NEW.album_id AND asset=NEW.asset_id));
    END;
    CREATE TEMP TRIGGER __fsync_ref_capture_remove_3
    AFTER DELETE ON main.{links} WHEN {LOCAL}
      AND EXISTS(SELECT 1 FROM {assets} WHERE id=OLD.asset_id)
      AND EXISTS(SELECT 1 FROM {albums} WHERE id=OLD.album_id)
    BEGIN
      SELECT CASE WHEN NOT {OWNER} AND NOT EXISTS(SELECT 1 FROM __fsync_ref_map
        WHERE kind=2 AND local=OLD.album_id AND removable AND active=1)
        THEN RAISE(ABORT,'Removing a link requires album administration') END;
      INSERT INTO __fsync_ref_queue(kind,action,album,asset,target,expected)
        VALUES(3,3,OLD.album_id,OLD.asset_id,
        (SELECT token FROM __fsync_ref_links WHERE album=OLD.album_id AND asset=OLD.asset_id),
        (SELECT head FROM __fsync_ref_links WHERE album=OLD.album_id AND asset=OLD.asset_id));
    END;"))?;
    Ok(())
}

pub fn seed(db: &Connection, plan: &Plan) -> Result<()> {
    let [assets, albums, links] = plan.tables.names();
    db.execute(
        &format!(
            "INSERT INTO __fsync_ref_queue(kind,action,asset,label,revision)
        SELECT 1,1,id,title,revision FROM main.{assets} ORDER BY id"
        ),
        [],
    )?;
    let mut insert = db.prepare(&format!(
        "INSERT INTO __fsync_ref_queue(kind,action,album,label,audience)
        SELECT 2,1,id,name,?1 FROM main.{albums} WHERE id=?2"
    ))?;
    for (key, audience) in &plan.audiences {
        if insert.execute(params![audience.as_ref(), key])? != 1 {
            return Err(Error::Stale);
        }
    }
    db.execute(
        &format!(
            "INSERT INTO __fsync_ref_queue(kind,action,album,asset,position,caption)
        SELECT 3,1,album_id,asset_id,position,caption FROM main.{links} ORDER BY album_id,asset_id"
        ),
        [],
    )?;
    Ok(())
}

#[cfg(test)]
#[test]
fn unknown_projection_versions_leave_the_outbox_untouched() {
    let db = Connection::open_in_memory().unwrap();
    db.execute_batch(INSTALL).unwrap();
    db.execute_batch(
        "
        INSERT INTO __fsync_ref_state(singleton,device,policy,tables,publisher,access,session,ready)
        VALUES(1,x'01',x'02','{}',1,1,x'03',1);
        INSERT INTO __fsync_ref_queue(kind,action,label) VALUES(1,1,'Draft');
    ",
    )
    .unwrap();
    verify_format(&db).unwrap();
    for ddl in [
        "UPDATE __fsync_ref_state SET format=2",
        "ALTER TABLE __fsync_ref_state DROP COLUMN format",
    ] {
        db.execute_batch(ddl).unwrap();
        assert!(
            matches!(verify_format(&db), Err(Error::Schema(message)) if message.contains("format"))
        );
        let row: String = db
            .query_row("SELECT label FROM __fsync_ref_queue", [], |r| r.get(0))
            .unwrap();
        assert_eq!(row, "Draft");
    }
}
