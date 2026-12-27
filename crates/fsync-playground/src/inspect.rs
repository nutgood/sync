//! Run user SELECT statements against a separate projection of the visible
//! playback frame. It contains only the same redacted rows as the inspector.
//! Never give a query handle to the server or a client's actual connection.
use crate::{Result, sql};
use fsync_server::store::Table;
use fsync_sqlite::Query;
use rusqlite::{
    Connection,
    fallible_iterator::FallibleIterator,
    hooks::{AuthAction, AuthContext, Authorization},
    limits::Limit,
    params,
};
use serde_json::{Value, json};

pub fn query(input: &str) -> Result<Value> {
    let data: Value = serde_json::from_str(input)?;
    let text = data["sql"].as_str().ok_or("Enter a query")?;
    let mut conn = Connection::open_in_memory()?;
    conn.execute_batch("PRAGMA temp_store=MEMORY;
        CREATE TABLE tables (id INTEGER PRIMARY KEY, name TEXT, kind TEXT, rows INTEGER);
        CREATE TABLE records (tbl TEXT, key TEXT, bytes INTEGER, digest TEXT, n INTEGER, fields TEXT, PRIMARY KEY (tbl,key)) WITHOUT ROWID;
        CREATE TABLE events (id INTEGER PRIMARY KEY, at_ms INTEGER, kind TEXT, request INTEGER, device TEXT, method TEXT, path TEXT, status INTEGER, bytes INTEGER, ok INTEGER);
        CREATE TABLE ops (event_id INTEGER, tbl TEXT, op TEXT, key TEXT, delta INTEGER, rows INTEGER);")?;
    let tx = conn.transaction()?;
    {
        let mut description = tx.prepare("INSERT INTO tables VALUES (?1,?2,?3,?4)")?;
        let mut row = tx.prepare("INSERT INTO records VALUES (?1,?2,?3,?4,?5,?6)")?;
        for &t in Table::ALL {
            let name = t.name();
            let table = &data["tables"][name];
            let Some(rows) = table["rows"].as_array() else {
                continue;
            };
            description.execute(params![
                t.id() as i64,
                name,
                if table["counter"] == true {
                    "counter"
                } else {
                    "map"
                },
                rows.len() as i64
            ])?;
            for r in rows {
                row.execute(params![
                    name,
                    r["key"].as_str(),
                    r["bytes"].as_i64(),
                    r["digest"].as_str(),
                    r["count"].as_i64(),
                    r.get("fields").map(Value::to_string)
                ])?;
            }
            // Only compiled-in table names are interpolated.
            tx.execute_batch(&format!("CREATE VIEW \"{name}\" AS SELECT key, bytes, digest, n, fields FROM records WHERE tbl='{name}';"))?;
        }
        let mut event = tx.prepare("INSERT INTO events VALUES (?1,?2,?3,?4,?5,?6,?7,?8,?9,?10)")?;
        let mut op = tx.prepare("INSERT INTO ops VALUES (?1,?2,?3,?4,?5,?6)")?;
        for e in data["events"].as_array().into_iter().flatten() {
            event.execute(params![
                e["id"].as_i64(),
                e["at"].as_i64(),
                e["kind"].as_str(),
                e["request"].as_i64(),
                e["device"].as_str(),
                e["method"].as_str(),
                e["path"].as_str(),
                e["status"].as_i64(),
                e["bytes"].as_i64(),
                e["ok"].as_bool()
            ])?;
            for c in e["ops"].as_array().into_iter().flatten() {
                op.execute(params![
                    e["id"].as_i64(),
                    c["table"].as_str(),
                    c["op"].as_str(),
                    c["key"].as_str(),
                    c["delta"].as_i64(),
                    c["rows"].as_i64()
                ])?;
            }
        }
    }
    tx.commit()?;
    conn.execute_batch("PRAGMA query_only=ON;")?;
    for (limit, n) in [
        (Limit::SQLITE_LIMIT_ATTACHED, 0),
        (Limit::SQLITE_LIMIT_SQL_LENGTH, 32768),
        (Limit::SQLITE_LIMIT_LENGTH, 262144),
        (Limit::SQLITE_LIMIT_VDBE_OP, 100000),
        (Limit::SQLITE_LIMIT_EXPR_DEPTH, 48),
        (Limit::SQLITE_LIMIT_COMPOUND_SELECT, 16),
        (Limit::SQLITE_LIMIT_COLUMN, 40),
        (Limit::SQLITE_LIMIT_WORKER_THREADS, 0),
    ] {
        conn.set_limit(limit, n)?;
    }
    let mut budget = 5000;
    conn.progress_handler(
        1000,
        Some(move || {
            budget -= 1;
            budget <= 0
        }),
    )?;
    conn.authorizer(Some(|ctx: AuthContext<'_>| {
        use AuthAction::*;
        match ctx.action {
            Select | Read { .. } | Recursive => Authorization::Allow,
            Function { function_name }
                if ![
                    "load_extension",
                    "readfile",
                    "writefile",
                    "edit",
                    "fts3_tokenizer",
                ]
                .iter()
                .any(|name| name.eq_ignore_ascii_case(function_name)) =>
            {
                Authorization::Allow
            }
            _ => Authorization::Deny,
        }
    }))?;
    let mut statements = rusqlite::Batch::new(&conn, text);
    let mut stmt = statements.next()?.ok_or("Enter a SELECT statement")?;
    if !stmt.readonly() || statements.next()?.is_some() {
        return Err("Enter one read-only SELECT statement".into());
    }
    let mut q = Query {
        columns: stmt.column_names().map(str::to_owned).collect(),
        ..Default::default()
    };
    let mut rows = stmt.query([])?;
    let mut used = 0;
    while let Some(r) = rows.next()? {
        let mut cells = Vec::new();
        for i in 0..q.columns.len() {
            let cell = r.get::<_, fsync_sqlite::Value>(i)?;
            used += match &cell {
                fsync_sqlite::Value::Text(t) => t.len(),
                fsync_sqlite::Value::Blob(b) => b.len(),
                _ => 8,
            };
            if used > 2 * 1024 * 1024 {
                return Err("Reduce the result size with LIMIT".into());
            }
            cells.push(cell);
        }
        q.rows.push(cells);
        if q.rows.len() > 100 {
            break;
        }
    }
    Ok(json!({"result":sql::grid(q)}))
}
