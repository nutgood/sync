//! Explicit schema migration. The original database keeps its own history.
use crate::{
    Database, Error, Layout, Params, Projection, Query, Result, Schema, Table,
    model::{Model, Revision, baseline},
    sequence,
    sql::Engine,
};
use fsync_client::Space;
use rusqlite::{config::DbConfig, limits::Limit};

/// A validated, frozen copy of the visible rows in a later schema. Creating
/// it has no outbox effect. Drop to cancel, query to preview, or call
/// [Migration::commit] to persist exactly these rows as one transaction.
pub struct Migration {
    source: Space,
    name: String,
    generation: u32,
    schema: Schema,
    tables: Vec<Table>,
    view: Projection,
    bytes: Vec<u8>,
    revision: Revision,
    problem: Option<String>,
}

impl Database {
    /// Prepare the next schema generation locally. The SQL script reads
    /// `previous.table_name` from a read-only copy of the visible source
    /// and writes normal target tables. No source triggers run. Target
    /// triggers are disabled during the copy to avoid duplicate side effects.
    /// Foreign keys are validated after the complete mapping succeeds.
    /// Existing clients may continue to work in the older generation. Any
    /// later changes there are independent of this frozen copy.
    ///
    /// The copy can still be queried if a target trigger cannot run, but
    /// [Migration::commit] refuses to start a new version with it.
    pub fn prepare_migration(&self, schema: Schema, script: &str) -> Result<Migration> {
        if schema.version <= self.schema().version {
            return Err(Error::Schema("Choose a higher schema version".into()));
        }
        if self.needs_publication() {
            return Err(Error::NewMembers);
        }
        let layout = Layout::compile(&schema)?;
        let problem = schema.problem()?;
        let image = self.export_sqlite()?;
        let engine = transform(&layout, &image, script)?;
        let rows = engine.read_all(&layout)?;
        let sequences = sequence::read(&engine.conn, &layout)?;
        let bytes = baseline::encode(&layout, self.current, &rows, &sequences)?;
        let mut model = Model::default();
        let revision = model.apply_event(&layout, self.log.device_id()?, self.current, &bytes)?;
        let view = Projection::build(&layout, &model)?;
        Ok(Migration {
            source: self.log.space().clone(),
            name: self.name.clone(),
            generation: self.current,
            schema,
            tables: layout.tables,
            view,
            bytes,
            revision,
            problem,
        })
    }

    /// Prepare and commit a local data mapping in one call. Interactive clients
    /// can inspect [Self::prepare_migration] first. Neither API advertises SQL.
    pub async fn migrate(&self, schema: Schema, script: &str) -> Result<Self> {
        self.prepare_migration(schema, script)?.commit().await
    }
}

fn transform(layout: &Layout, source: &[u8], script: &str) -> Result<Engine> {
    let mut engine = Engine::new(&layout.schema.ddl)?;
    let db = &mut engine.conn;
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_TRIGGER, false)?;
    db.set_db_config(DbConfig::SQLITE_DBCONFIG_ENABLE_FKEY, false)?;
    // ATTACH is only enabled here, for this fixed in-memory schema. Neither
    // application SQL nor the source image can select a filesystem location.
    db.set_limit(Limit::SQLITE_LIMIT_ATTACHED, 1)?;
    db.execute_batch("ATTACH ':memory:' AS previous")?;
    db.deserialize_read_exact("previous", source, source.len(), true)?;
    db.set_limit(Limit::SQLITE_LIMIT_ATTACHED, 0)?;
    let tx = engine.conn.unchecked_transaction()?;
    engine.batch(script)?;
    if tx.is_autocommit() {
        return Err(Error::Constraint("Migration was rolled back".into()));
    }
    engine.validate_foreign_keys()?;
    tx.commit()?;
    Ok(engine)
}

impl Migration {
    /// Reviewed target schema.
    pub fn schema(&self) -> &Schema {
        &self.schema
    }
    /// Available target tables.
    pub fn tables(&self) -> &[Table] {
        &self.tables
    }
    /// Number of rows after the transformation.
    pub fn rows(&self) -> usize {
        self.view.visible.len()
    }
    /// Logical payload size before encryption.
    pub fn bytes(&self) -> usize {
        self.bytes.len()
    }
    /// Stable digest to bind an interactive confirmation to this exact copy.
    pub fn token(&self) -> String {
        blake3::hash(&self.bytes).to_hex().to_string()
    }
    /// Inspect the result using the new schema including views.
    pub fn query(&self, sql: &str, params: impl Params) -> Result<Query> {
        self.view.db.one(sql, params, true)
    }
    /// Fail early if [Self::commit] would refuse to start a new version
    /// because a trigger cannot run. An earlier client may already have
    /// saved this version, which stays available to resume.
    pub async fn check(&self) -> Result<()> {
        let Some(problem) = &self.problem else {
            return Ok(());
        };
        let db = Database::open(&self.source, &self.name, self.schema.clone()).await?;
        if db.model.seen.is_empty() {
            return Err(Error::Schema(problem.clone()));
        }
        Ok(())
    }
    /// Persist once or resume the same migration after an interrupted launch.
    /// An already initialized target with a different baseline is untouched.
    /// A new target must pass [Schema::inspect]. One that an earlier client
    /// saved without this check still opens.
    pub async fn commit(self) -> Result<Database> {
        let mut db = Database::open(&self.source, &self.name, self.schema).await?;
        if db.history_generation() != self.generation || db.needs_publication() {
            return Err(Error::NewMembers);
        }
        if db.model.seen.contains(&self.revision) {
            return Ok(db);
        }
        if !db.model.seen.is_empty() {
            return Err(Error::AlreadyInitialized);
        }
        if let Some(problem) = self.problem {
            return Err(Error::Schema(problem));
        }
        db.start(&self.bytes).await?;
        Ok(db)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn transformation_has_only_one_read_only_source_and_defers_foreign_keys() {
        let mut old = Engine::new("CREATE TABLE source(id TEXT PRIMARY KEY,n INTEGER);").unwrap();
        old.batch("INSERT INTO source VALUES('a',4),('b',2)")
            .unwrap();
        let image = old.conn.serialize("main").unwrap().to_vec();
        let layout=Layout::compile(&Schema::new("CREATE TABLE destination(id TEXT PRIMARY KEY,v INT);
          CREATE TABLE related(k TEXT REFERENCES destination);
          CREATE TRIGGER side_effect AFTER INSERT ON destination BEGIN INSERT INTO related VALUES(new.id);END;").version(2)).unwrap();
        let run = |script: &str| transform(&layout, &image, script);
        for rejected in [
            "DELETE FROM previous.source",
            "INSERT INTO previous.source VALUES('t',1)",
            "DETACH DATABASE previous",
            "ATTACH DATABASE ':memory:' AS other",
            "INSERT INTO related VALUES('orphan')",
            "CREATE TABLE extra(k)",
            "BEGIN",
            "PRAGMA writable_schema=1",
        ] {
            assert!(run(rejected).is_err(), "allowed {rejected}");
        }
        let db=run("INSERT INTO related VALUES('a'); INSERT INTO destination SELECT id,n*10 FROM previous.source;").unwrap();
        assert_eq!(
            db.conn
                .query_row("SELECT sum(v) FROM destination", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            60
        );
        assert_eq!(
            db.conn
                .query_row("SELECT count(*) FROM related", [], |r| r.get::<_, i64>(0))
                .unwrap(),
            1
        );
    }
}
