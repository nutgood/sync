//! Local interchange with ordinary standalone SQLite databases.
//! This is an explicit user import/export path, never the sync wire format.
use crate::{Database, Error, Result, Schema, model::Rows, schema::Layout, sql::Engine};

impl Schema {
    /// Read the DDL of a standalone local SQLite image for review. This does
    /// not execute the extracted SQL. Only accept schemas you trust. Choose
    /// column policies before you open the destination.
    pub fn from_sqlite(bytes: &[u8]) -> Result<Self> {
        let source = Engine::image(bytes)?;
        crate::references::unbound(&source.conn)?;
        let mut stmt=source.conn.prepare(
            "SELECT sql FROM sqlite_schema WHERE sql IS NOT NULL AND name NOT GLOB 'sqlite_*'
             ORDER BY CASE type WHEN 'table' THEN 1 WHEN 'index' THEN 2 WHEN 'view' THEN 3 ELSE 4 END, rowid"
        )?;
        let mut ddl = String::new();
        let mut records = stmt.query([])?;
        while let Some(row) = records.next()? {
            let sql: String = row.get(0)?;
            let end = terminator(&sql);
            if ddl.len() + sql.len() + end.len() > 256 * 1024 {
                return Err(Error::Schema("Schema exceeds 256 KiB".into()));
            }
            ddl.push_str(&sql);
            ddl.push_str(end);
        }
        if ddl.is_empty() {
            return Err(Error::Schema("No SQLite tables found".into()));
        }
        Ok(Self::new(ddl))
    }
}

/// How to end a stored statement. SQLite keeps a comment that follows a view
/// or an index, which would swallow a plain semicolon. Only change the text
/// in that case. It is part of the schema fingerprint, and a schema that
/// already imports correctly must keep matching its existing database.
fn terminator(sql: &str) -> &'static str {
    let bytes = sql.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        let rest = &bytes[i..];
        let (skip, end, unterminated): (usize, &[u8], _) = match rest[0] {
            b'-' if rest.starts_with(b"--") => (2, b"\n", "\n;\n"),
            b'/' if rest.starts_with(b"/*") => (2, b"*/", "*/;\n"),
            // A doubled quote reads as two adjacent strings.
            b'\'' => (1, b"'", ";\n"),
            b'"' => (1, b"\"", ";\n"),
            b'`' => (1, b"`", ";\n"),
            b'[' => (1, b"]", ";\n"),
            _ => {
                i += 1;
                continue;
            }
        };
        let Some(n) = rest[skip..].windows(end.len()).position(|w| w == end) else {
            return unterminated;
        };
        i += skip + n + end.len();
    }
    ";\n"
}

fn read_source(layout: &Layout, bytes: &[u8]) -> Result<(Rows, crate::sequence::Sequences)> {
    let source = Engine::image(bytes)?;
    crate::references::unbound(&source.conn)?;
    // Schema names were chosen locally. Require an actual base table and
    // fail if a file substitutes a view, virtual table, or shadow table.
    for table in &layout.tables {
        let plain:bool=source.conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM pragma_table_list WHERE schema='main' AND name=? AND type='table')",
            [&table.name],|r|r.get(0))?;
        if !plain {
            return Err(Error::Schema(format!("Missing base table {}", table.name)));
        }
    }
    Ok((
        source.imported_rows(layout)?,
        crate::sequence::read(&source.conn, layout)?,
    ))
}

impl Database {
    /// Import into a new, empty generation. The entire image's logical contents
    /// must fit one event. A failed import leaves the projection untouched.
    /// Incoming triggers are never invoked during row import. Fails without
    /// saving anything if [Schema::inspect] would.
    pub async fn import_sqlite(&mut self, bytes: &[u8]) -> Result<usize> {
        self.recover().await?;
        if !self.model.seen.is_empty() {
            return Err(Error::Schema(
                "Import into a new database generation".into(),
            ));
        }
        let (rows, sequences) = read_source(&self.layout, bytes)?;
        let n = rows.len();
        self.start_rows(&rows, &sequences).await?;
        Ok(n)
    }

    /// Export the current *visible* rows and schema in a normal SQLite file.
    /// The returned bytes are plaintext and omit sync metadata and history.
    /// Resolve outstanding conflicts before using this as a complete backup.
    pub fn export_sqlite(&self) -> Result<Vec<u8>> {
        self.view.export_sqlite(&self.layout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{model::Model, projection::Projection};
    use fsync_client::DeviceId;

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn import_ordinary_image_and_rebuild_without_replaying_sql() {
        let ddl="CREATE TABLE albums(title TEXT, bytes BLOB); CREATE TABLE copies(value TEXT);
                 CREATE TRIGGER t AFTER INSERT ON albums BEGIN INSERT INTO copies VALUES (new.title); END;";
        let mut source = Engine::new(ddl).unwrap();
        source
            .batch("INSERT INTO albums VALUES ('a', x'ff10'),('b',x'abcd')")
            .unwrap();
        let image = source.conn.serialize("main").unwrap().to_vec();
        let schema = Schema::from_sqlite(&image).unwrap();
        let layout = Layout::compile(&schema).unwrap();
        let (rows, _) = read_source(&layout, &image).unwrap();
        assert_eq!(rows.len(), 4);
        let mut model = Model::default();
        let a = DeviceId([2; 16]);
        let changes = model
            .diff(&layout, a, &Rows::new(), &rows)
            .unwrap()
            .unwrap()
            .encode()
            .unwrap();
        model.apply(&layout, a, &changes).unwrap();
        let view = Projection::build(&layout, &model).unwrap();
        assert_eq!(view.visible, rows);
        assert!(Schema::from_sqlite(&image[..80]).is_err());
        assert!(Schema::from_sqlite(b"not an image").is_err());
    }

    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn import_statements_that_end_in_a_comment() {
        let mut source = Engine::new("").unwrap();
        for sql in [
            "CREATE TABLE t(a TEXT DEFAULT '-- not a comment', \"/*\" INT)",
            "CREATE INDEX i ON t(a) -- by name",
            "CREATE VIEW v AS SELECT a FROM t -- newest first",
            "CREATE VIEW w AS SELECT a FROM v /* unfinished",
            "CREATE VIEW x AS SELECT a /* done */ FROM w",
        ] {
            source.conn.execute_batch(sql).unwrap();
        }
        let image = source.conn.serialize("main").unwrap().to_vec();
        let schema = Schema::from_sqlite(&image).unwrap();
        assert_eq!(schema.inspect().unwrap().len(), 1, "{}", schema.ddl);
        let copy = Engine::new(&schema.ddl).unwrap();
        assert_eq!(
            copy.conn
                .query_row("SELECT count(*) FROM sqlite_schema", [], |r| r
                    .get::<_, i64>(0))
                .unwrap(),
            5
        );
    }

    // Existing databases are bound to a fingerprint of this exact text.
    #[cfg_attr(target_arch = "wasm32", wasm_bindgen_test::wasm_bindgen_test)]
    #[cfg_attr(not(target_arch = "wasm32"), test)]
    fn imported_schemas_keep_their_fingerprint() {
        for sql in [
            "CREATE TABLE t(a TEXT DEFAULT '-- it''s')",
            "CREATE TABLE t(a) -- first\n, b)",
            "CREATE VIEW v AS SELECT 1 /* note */",
            "CREATE VIEW v AS SELECT [--], `/*`, 4-2, 4/2 FROM t",
        ] {
            assert_eq!(terminator(sql), ";\n", "{sql}");
        }
    }
}
