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
            if ddl.len() + sql.len() + 2 > 256 * 1024 {
                return Err(Error::Schema("Schema exceeds 256 KiB".into()));
            }
            ddl.push_str(&sql);
            ddl.push_str(";\n");
        }
        if ddl.is_empty() {
            return Err(Error::Schema("No SQLite tables found".into()));
        }
        Ok(Self::new(ddl))
    }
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
    /// Incoming triggers are never invoked during row import.
    pub async fn import_sqlite(&mut self, bytes: &[u8]) -> Result<usize> {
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
}
