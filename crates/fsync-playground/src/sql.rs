//! A pair of real application databases, separate from the server database.
//! Keep handles open: a local transaction must observe exactly the snapshot
//! shown to its author, even if a background sync has already pulled changes.
use crate::{Device, Playground, Result, files};
use base64::{Engine, engine::general_purpose::STANDARD};
use fsync_sqlite::{Conflict, Database, Query, Revision, Schema, Value as Cell};
use serde_json::{Value, json};

fn cell(value: &Cell) -> Value {
    match value {
        Cell::Null => Value::Null,
        Cell::Integer(n) if n.unsigned_abs() > 9_007_199_254_740_991 => json!(n.to_string()),
        Cell::Integer(n) => json!(n),
        Cell::Real(n) => json!(n),
        Cell::Text(t) => json!(t.chars().take(1024).collect::<String>()),
        Cell::Blob(b) => json!({"bytes":b.len(),"digest":crate::trace::digest(b)}),
    }
}
fn cells(row: &[Cell]) -> Vec<Value> {
    row.iter().map(cell).collect()
}

pub(crate) fn grid(q: Query) -> Value {
    let more = q.rows.len() > 100 || q.columns.len() > 40;
    let rows = q
        .rows
        .iter()
        .take(100)
        .map(|r| cells(&r[..r.len().min(40)]))
        .collect::<Vec<_>>();
    json!({"columns":&q.columns[..q.columns.len().min(40)],"rows":rows,"more":more})
}

fn options<T>(choices: &[(Revision, T)], f: impl Fn(&T) -> Value) -> Vec<Value> {
    choices
        .iter()
        .map(|(rev, v)| json!({"device":rev.device(),"value":f(v)}))
        .collect()
}

fn conflict(c: &Conflict) -> Value {
    let mut entry = match c {
        Conflict::Cell {
            row,
            column,
            alternatives,
        } => {
            json!({"kind":"cell","table":row.table,"key":cells(&row.key),"column":column,"options":options(alternatives,cell)})
        }
        Conflict::Insert { row, alternatives } | Conflict::Key { row, alternatives } => {
            let kind = if matches!(c, Conflict::Insert { .. }) {
                "insert"
            } else {
                "key"
            };
            json!({"kind":kind,"table":row.table,"key":cells(&row.key),"options":options(alternatives,|v|Value::Array(cells(v)))})
        }
        Conflict::Constraint {
            row,
            values,
            reason,
        } => {
            json!({"kind":"constraint","table":row.table,"key":cells(&row.key),"values":cells(values),"reason":reason})
        }
    };
    entry["token"] = json!(c.token());
    entry
}

async fn resolve(db: &mut Database, c: &Value) -> Result<()> {
    // Another resolution can move every later conflict up the list.
    // Match the exact alternatives the user saw, including their order.
    let stale = "This conflict has changed. Check the current choices and try again.";
    let token = c["token"].as_str().ok_or(stale)?;
    let choice = usize::try_from(c["choice"].as_u64().unwrap_or(0))?;
    let item = db
        .conflicts()
        .iter()
        .take(64)
        .find(|conflict| conflict.token() == token)
        .ok_or(stale)?
        .clone();
    let row = match &item {
        Conflict::Cell { row, .. }
        | Conflict::Insert { row, .. }
        | Conflict::Key { row, .. }
        | Conflict::Constraint { row, .. } => row,
    };
    if c["discard"] == true {
        db.discard(row).await?;
        return Ok(());
    }
    match item {
        Conflict::Cell {
            row,
            column,
            alternatives,
        } => {
            let value = if let Some(text) = c["text"].as_str() {
                Cell::Text(text.to_owned())
            } else {
                alternatives.get(choice).ok_or("Pick a value")?.1.clone()
            };
            db.resolve(&row, &column, value).await?;
        }
        Conflict::Insert { row, alternatives } => {
            if c["combine"] == true {
                db.combine(&row).await?;
            } else {
                db.choose(&row, alternatives.get(choice).ok_or("Pick an insert")?.0)
                    .await?;
            }
        }
        Conflict::Key { row, alternatives } => {
            db.resolve_key(&row, alternatives.get(choice).ok_or("Pick a key")?.0)
                .await?
        }
        Conflict::Constraint { .. } => {
            return Err(
                "Repair the conflicting rows with SQL or discard the suppressed row".into(),
            );
        }
    }
    Ok(())
}

impl Playground {
    pub(super) async fn sql(&self, d: &Device, c: &Value, op: &str) -> Result<Value> {
        let mut handle = d.sql.lock().await;
        if op == "sql-open" {
            let space = self.selected(d, c).await?;
            let schema = serde_json::from_value::<Schema>(c["schema"].clone())?;
            let name = c["name"].as_str().unwrap_or("music");
            let mut db = Database::open(&space, name, schema).await?;
            if db.status().transactions == 0 {
                if c["base64"].is_string() {
                    db.import_sqlite(&files::bytes(c)?).await?;
                } else if let Some(seed) = c["seed"].as_str().filter(|s| !s.trim().is_empty()) {
                    db.batch(seed).await?;
                }
            }
            *handle = Some(db);
        }
        let db = handle
            .as_mut()
            .ok_or("Open an application database first")?;
        let mut out = json!({});
        let sql = c["sql"].as_str().unwrap_or("");
        let q = match op {
            "sql-open" => None,
            "sql-refresh" => {
                db.refresh().await?;
                None
            }
            "sql-resolve" => {
                resolve(db, c).await?;
                None
            }
            "sql-run" => Some(db.batch(sql).await?),
            "sql-query" => Some(db.query(sql, [])?),
            "sql-at" => {
                let seq = c["seq"].as_u64().ok_or("Choose a sequence")?;
                let past = if c["author"] == true {
                    db.as_written(seq).await?
                } else {
                    db.at(seq).await?
                };
                out["historical"] = json!(past.through());
                Some(past.query(sql, [])?)
            }
            "sql-history" => {
                let changes = db.history(None, 50).await?;
                out["history"]=json!(changes.iter().map(|v|json!({"seq":v.seq,"device":v.device,"changes":v.changes,"bytes":v.bytes,"generation":v.generation,"authored":v.authored})).collect::<Vec<_>>());
                None
            }
            "sql-export" => return Ok(json!({"base64":STANDARD.encode(db.export_sqlite()?)})),
            "sql-publish" => {
                out["published"] = json!(db.publish_current().await?);
                None
            }
            _ => return Err("Unknown database command".into()),
        };
        if let Some(result) = q {
            out["result"] = grid(result)
        }
        let status = db.status();
        out["name"] = json!(db.name());
        out["tables"] = json!(db.tables().iter().map(|t| &t.name).collect::<Vec<_>>());
        out["status"] = json!({"seq":status.through,"pending":status.pending,"transactions":status.transactions,"rows":status.rows,
            "blocked":status.blocked,"rejected":status.rejected,"conflicts":status.conflicts});
        out["conflicts"] = json!(
            db.conflicts()
                .iter()
                .take(64)
                .map(conflict)
                .collect::<Vec<_>>()
        );
        if let Some(sql) = c["view"].as_str() {
            match db.query(sql, []) {
                Ok(result) => out["view"] = grid(result),
                Err(e) => out["viewError"] = json!(e.to_string()),
            }
        }
        self.trace.record(
            "sql",
            json!({"device":d.wire.link.device,"op":op,"status":out["status"]}),
        );
        Ok(out)
    }
}
