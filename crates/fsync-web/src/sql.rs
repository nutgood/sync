//! Interactive SQLite workspace. Connections, typed values and schema
//! execution stay inside the worker. A handle is scoped to this login and
//! represents one exact application snapshot, including offline edits.

use fsync_client::{ByteSource, Error, Role, SpaceId};
use fsync_sqlite::{
    Conflict, Database, Error as SqlError, MAX_IMAGE_BYTES, Migration, Query, Schema,
    Value as Cell, params_from_iter,
};
use serde::Deserialize;
use serde_json::{Value, json};
use std::collections::BTreeMap;
#[cfg(not(feature = "drive"))]
use wasm_bindgen::JsCast;
use wasm_bindgen::JsValue;

const MAX_HANDLES: usize = 4;
#[derive(Default)]
struct Sessions {
    next: u32,
    open: BTreeMap<u32, (SpaceId, Database)>,
    preview: Option<(SpaceId, u32, Migration)>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "camelCase", deny_unknown_fields)]
pub(super) enum Action {
    Catalogue,
    Inspect {
        schema: Option<Schema>,
        /// Report a broken trigger as a warning instead of an error.
        existing: Option<bool>,
    },
    Open {
        name: String,
        schema: Schema,
        create: bool,
        seed: Option<String>,
        import: Option<bool>,
    },
    Close {
        handle: u32,
    },
    Pin {
        handle: u32,
        offline: bool,
    },
    Unpin {
        name: String,
        version: u32,
    },
    Refresh {
        handle: u32,
    },
    Run {
        handle: u32,
        sql: String,
        params: Option<Vec<Value>>,
        read: Option<bool>,
    },
    Resolve {
        handle: u32,
        index: usize,
        revision: Option<String>,
        guard: String,
    },
    Adjust {
        handle: u32,
        index: usize,
        guard: String,
        values: Vec<(String, Value)>,
    },
    PrepareMigration {
        handle: u32,
        schema: Schema,
        sql: String,
    },
    CommitMigration {
        handle: u32,
        token: String,
    },
    CancelMigration {
        handle: u32,
    },
    Publish {
        handle: u32,
        generation: u32,
        rows: bool,
    },
    History {
        handle: u32,
        before: Option<u64>,
    },
    Historical {
        handle: u32,
        through: u64,
        written: bool,
        draft: Option<String>,
        sql: String,
    },
    Export {
        handle: u32,
        through: Option<u64>,
        written: Option<bool>,
        draft: Option<String>,
    },
    Recover {
        handle: u32,
        index: usize,
        id: String,
        private: Option<bool>,
    },
}

fn invalid(message: &str) -> Error {
    Error::InvalidArgument(message.into())
}
fn error(e: SqlError) -> Error {
    match e {
        SqlError::Sync(e) => e,
        SqlError::Sql(rusqlite) => invalid(&rusqlite.to_string()),
        other => invalid(&other.to_string()),
    }
}
async fn load(transfer: JsValue) -> Result<Vec<u8>, Error> {
    let mut source = crate::host::Upload(transfer, 0);
    let mut bytes = Vec::new();
    let mut buf = vec![0u8; 256 * 1024];
    loop {
        let count = source.read(&mut buf).await?;
        if count == 0 {
            return Ok(bytes);
        }
        if bytes.len() + count > MAX_IMAGE_BYTES {
            return Err(invalid("Select a database no larger than 32 MiB."));
        }
        bytes.extend_from_slice(&buf[..count]);
    }
}

fn parameter(v: Value) -> Result<Cell, Error> {
    match v {
        Value::Null => Ok(Cell::Null),
        Value::Bool(b) => Ok(Cell::Integer(i64::from(b))),
        Value::Number(n) => n
            .as_i64()
            .map(Cell::Integer)
            .or_else(|| n.as_f64().map(Cell::Real))
            .ok_or_else(|| invalid("Invalid SQLite number")),
        Value::String(s) => Ok(Cell::Text(s)),
        Value::Object(m) if m.len() == 1 => {
            if let Some(n) = m.get("integer").and_then(Value::as_str) {
                return n
                    .parse::<i64>()
                    .map(Cell::Integer)
                    .map_err(|_| invalid("Invalid signed 64-bit integer"));
            }
            if let Some(s) = m.get("real").and_then(Value::as_str) {
                return s
                    .parse::<f64>()
                    .ok()
                    .filter(|x| x.is_finite())
                    .map(Cell::Real)
                    .ok_or_else(|| invalid("Invalid finite SQLite number"));
            }
            if let Some(b) = m.get("blob").and_then(Value::as_str) {
                return hex::decode(b)
                    .map(Cell::Blob)
                    .map_err(|_| invalid("Invalid hexadecimal BLOB"));
            }
            Err(invalid("Invalid SQL parameter"))
        }
        _ => Err(invalid("Invalid SQL parameter")),
    }
}

fn cell(c: &Cell) -> Value {
    match c {
        Cell::Null => Value::Null,
        Cell::Text(s) => json!(s),
        Cell::Real(x) if !x.is_finite() => json!({"real":x.to_string()}),
        Cell::Real(x) => json!(x),
        Cell::Integer(i) if i.unsigned_abs() > (1u64 << 53) - 1 => json!({"integer":i.to_string()}),
        Cell::Integer(i) => json!(i),
        Cell::Blob(bytes) => {
            json!({"bytes":bytes.len(),"blob":hex::encode(&bytes[..bytes.len().min(256)])})
        }
    }
}
fn cells(row: &[Cell]) -> Vec<Value> {
    row.iter().map(cell).collect()
}

fn results(query: Query) -> Value {
    let shown: Vec<_> = query.rows.iter().take(250).map(|row| cells(row)).collect();
    json!({"columns":query.columns, "total":query.rows.len(),"rows":shown, "writable":query.writable})
}

// Applications get actual query values, including entire BLOBs. Only the
// inspector and conflict/migration previews truncate cells and rows. Binary
// parameters and results live in an array alongside the JSON message.
fn query_results(query: Query, _transfer: &JsValue) -> Result<Value, Error> {
    #[cfg(feature = "drive")]
    return Ok(results(query));

    #[cfg(not(feature = "drive"))]
    {
        let buffers = _transfer
            .dyn_ref::<js_sys::Array>()
            .ok_or_else(|| invalid("Missing SQLite buffers"))?;
        let rows = query
            .rows
            .iter()
            .map(|row| {
                Value::Array(
                    row.iter()
                        .map(|c| match c {
                            Cell::Blob(bytes) => {
                                let index =
                                    buffers.push(&js_sys::Uint8Array::from(bytes.as_slice())) - 1;
                                json!({"buffer":index})
                            }
                            _ => cell(c),
                        })
                        .collect(),
                )
            })
            .collect::<Vec<_>>();
        Ok(
            json!({"columns":query.columns, "total":rows.len(),"rows":rows, "writable":query.writable}),
        )
    }
}

fn binding(v: Value, _transfer: &JsValue) -> Result<Cell, Error> {
    #[cfg(not(feature = "drive"))]
    if let Some(index) = v.get("buffer").and_then(Value::as_u64) {
        let bytes = _transfer
            .dyn_ref::<js_sys::Array>()
            .and_then(|list| u32::try_from(index).ok().map(|i| list.get(i)))
            .and_then(|v| v.dyn_into::<js_sys::Uint8Array>().ok())
            .ok_or_else(|| invalid("Missing SQLite parameter"))?;
        return Ok(Cell::Blob(bytes.to_vec()));
    }
    parameter(v)
}

fn conflict(c: &Conflict) -> Value {
    match c {
        Conflict::Cell {
            row,
            column,
            alternatives,
        } => {
            let values: Vec<_> = alternatives
                .iter()
                .map(|(r, v)| json!({"id":r.id(),"device":r.device(),"initial":r.is_initial(),"values":[cell(v)]}))
                .collect();
            json!({"kind":"cell","table":row.table,"key":cells(&row.key),"column":column,"options":values})
        }
        Conflict::Insert { row, alternatives } | Conflict::Key { row, alternatives } => {
            let values: Vec<_> = alternatives
                .iter()
                .map(|(r, v)| json!({"id":r.id(),"device":r.device(),"initial":r.is_initial(),"values":cells(v)}))
                .collect();
            let kind = if matches!(c, Conflict::Key { .. }) {
                "key"
            } else {
                "insert"
            };
            json!({"kind":kind,"table":row.table,"key":cells(&row.key),"options":values})
        }
        Conflict::Constraint {
            row,
            values,
            reason,
        } => {
            json!({"kind":"constraint","table":row.table,"key":cells(&row.key),"reason":reason,"values":cells(values)})
        }
    }
}

fn state(handle: u32, db: &Database) -> Value {
    let s = db.status();
    let conflicts: Vec<_> = db
        .conflicts()
        .iter()
        .take(64)
        .map(|c| {
            let mut value = conflict(c);
            value["guard"] = json!(c.token());
            value
        })
        .collect();
    let rejected: Vec<_> = db
        .rejected()
        .iter()
        .take(64)
        .map(|c| {
            json!({
                "seq":c.seq,"device":c.device,"id":format!("{}:{}",c.device,hex::encode(c.id)),
                "reason":c.reason.message(),"pending":c.pending,"bytes":c.bytes
            })
        })
        .collect();
    let blocked = db
        .blocked()
        .iter()
        .rev()
        .take(64)
        .map(|draft| {
            json!({
                "id":draft_id(draft),"created":draft.created_ms,"intent":draft.intent.to_string()
            })
        })
        .collect::<Vec<_>>();
    let pin = db.pin_status().map(|pin| {
        json!({
            "bytes":pin.bytes, "events":pin.events,"state":crate::session::pin_state(pin.state)
        })
    });
    json!({"handle":handle, "pin":pin, "transactions":s.transactions,"rows":s.rows,"pending":s.pending,"through":s.through,
        "blocked":blocked,"blockedCount":s.blocked,"historyCount":db.history_len(), "needsPublication":db.needs_publication(),"floor":db.history_floor(),"generation":db.history_generation(),
        "newerCopies":db.newer_copies(), "mayAwaitPublication":db.may_await_publication(),
        "conflicts":conflicts,"conflictCount":s.conflicts, "rejected":rejected,"rejectedCount":s.rejected})
}

fn draft_id(d: &fsync_sqlite::BlockedEntry) -> String {
    format!("{}:{}", d.device, hex::encode(d.id))
}

fn draft<'a>(db: &'a Database, id: &str) -> Result<&'a fsync_sqlite::BlockedEntry, Error> {
    db.blocked()
        .iter()
        .find(|d| draft_id(d) == id)
        .ok_or_else(|| invalid("Refresh and select the private draft again."))
}

async fn adjust(
    db: &mut Database,
    index: usize,
    guard: &str,
    values: Vec<(String, Value)>,
    transfer: &JsValue,
) -> Result<(), Error> {
    let item = db
        .conflicts()
        .get(index)
        .filter(|c| c.token() == guard)
        .cloned()
        .ok_or_else(|| invalid("The conflict changed. Review the row again."))?;
    let mut inputs = BTreeMap::new();
    for (name, value) in values {
        if inputs.insert(name, binding(value, transfer)?).is_some() {
            return Err(invalid("Supply each column only once."));
        }
    }
    match item {
        Conflict::Constraint { row, .. } => {
            let params = inputs
                .iter_mut()
                .map(|(name, value)| (name.as_str(), std::mem::replace(value, Cell::Null)))
                .collect::<Vec<_>>();
            db.repair(&row, &params).await.map_err(error)?;
        }
        Conflict::Insert { row, .. } => {
            let table = db
                .tables()
                .iter()
                .find(|t| t.name == row.table)
                .ok_or_else(|| invalid("Unknown table"))?;
            let mut key = row.key.clone();
            for col in &table.columns {
                if col.key > 0
                    && let Some(v) = inputs.remove(&col.name)
                {
                    key[col.key - 1] = v;
                }
            }
            if !inputs.is_empty() {
                return Err(invalid("Only primary key columns can be changed here."));
            }
            db.move_insert(&row, &key).await.map_err(error)?;
        }
        _ => return Err(invalid("Choose a value to keep.")),
    }
    Ok(())
}

async fn resolve(
    db: &mut Database,
    index: usize,
    id: Option<&str>,
    guard: &str,
) -> Result<(), Error> {
    let missing = || invalid("The conflict changed. Refresh and select a value again.");
    let item = db.conflicts().get(index).ok_or_else(missing)?.clone();
    if guard != item.token() {
        return Err(missing());
    }
    match item {
        Conflict::Cell {
            row,
            column,
            alternatives,
        } => {
            let (_, value) = alternatives
                .into_iter()
                .find(|(r, _)| Some(r.id().as_str()) == id)
                .ok_or_else(missing)?;
            db.resolve(&row, &column, value).await.map_err(error)?;
        }
        Conflict::Key { row, alternatives } => {
            let (r, _) = alternatives
                .into_iter()
                .find(|(r, _)| Some(r.id().as_str()) == id)
                .ok_or_else(missing)?;
            db.resolve_key(&row, r).await.map_err(error)?;
        }
        Conflict::Insert { row, .. } if id == Some("combine") => {
            db.combine(&row).await.map_err(error)?;
        }
        Conflict::Insert { row, alternatives } => {
            let (r, _) = alternatives
                .into_iter()
                .find(|(r, _)| Some(r.id().as_str()) == id)
                .ok_or_else(missing)?;
            db.choose(&row, r).await.map_err(error)?;
        }
        Conflict::Constraint { row, .. } if id.is_none() => {
            db.discard(&row).await.map_err(error)?;
        }
        _ => return Err(missing()),
    }
    Ok(())
}

impl Sessions {
    async fn keep(
        &mut self,
        space: SpaceId,
        db: Database,
        recovered: bool,
    ) -> Result<Value, Error> {
        let handle = self
            .next
            .checked_add(1)
            .ok_or_else(|| invalid("Reopen the client to continue"))?;
        self.next = handle;
        let mut value = state(handle, &db);
        value["tables"] = json!(db.tables());
        value["recovered"] = json!(recovered);
        value["listed"] = json!(db.listed().await.map_err(error)?);
        self.open.insert(handle, (space, db));
        while self.open.len() > MAX_HANDLES {
            self.open.pop_first();
        }
        Ok(value)
    }
}

#[derive(Default)]
pub(crate) struct Databases(futures::lock::Mutex<Sessions>);

impl Databases {
    pub(crate) async fn dispatch(
        &self,
        s: fsync_client::Space,
        action: Action,
        transfer: JsValue,
    ) -> Result<Value, Error> {
        let space = s.id();
        let info = s.verified_info()?;
        let reader = info.role == Role::Reader;
        if info.fault.is_some() {
            return Err(Error::SpaceFaulted(space));
        }
        let mut sessions = self.0.lock().await;
        // The SDK exposes long-lived application handles. Never evict one
        // implicitly or initialize a database that the caller cannot use.
        if !cfg!(feature = "drive")
            && sessions.open.len() >= MAX_HANDLES
            && matches!(action, Action::Open { .. } | Action::CommitMigration { .. })
        {
            return Err(invalid("Close a database before opening another one."));
        }
        let handle = match &action {
            Action::Unpin { name, version } => {
                // Local removal works without rediscovering or executing
                // the descriptor and even if the data will no longer fit.
                s.stream(&format!("org.fsync.sqlite/{name}"), *version)?
                    .pin(false)
                    .await?;
                return Ok(Value::Null);
            }
            Action::Catalogue => {
                return Ok(Value::Array(Database::catalogue(&s).await.map_err(error)?.into_iter().map(|d|{
                    json!({"name":d.name,"schema":d.schema,"fingerprint":hex::encode(&d.schema.fingerprint()[..5])})
                }).collect()));
            }
            Action::Inspect { schema, existing } => {
                let schema = if let Some(schema) = schema {
                    schema.clone()
                } else {
                    // File DDL is displayed for review. No extracted SQL executes here.
                    let bytes = load(transfer).await?;
                    let schema = Schema::from_sqlite(&bytes).map_err(error)?;
                    return Ok(json!({"schema":schema,"tables":[]}));
                };
                if existing.unwrap_or(false) {
                    let tables = schema.tables().map_err(error)?;
                    let warning = schema.problem().map_err(error)?;
                    return Ok(json!({"schema":schema,"tables":tables,"warning":warning}));
                }
                let tables = schema.inspect().map_err(error)?;
                return Ok(json!({"schema":schema,"tables":tables}));
            }
            Action::Open {
                name,
                schema,
                create,
                seed,
                import,
            } => {
                let importing = import.unwrap_or(false);
                if *create && reader {
                    return Err(invalid("Read-only space"));
                }
                if *create
                    && Database::catalogue(&s)
                        .await
                        .map_err(error)?
                        .iter()
                        .any(|d| d.name == *name && d.schema.version == schema.version)
                {
                    return Err(invalid(
                        "This database name and version are already in use.",
                    ));
                }
                if (seed.is_some() || importing) && !*create {
                    return Err(invalid("Only a new database can be initialized"));
                }
                let mut db = Database::open(&s, name, schema.clone())
                    .await
                    .map_err(error)?;
                // A lost or discarded catalogue entry must never force a
                // second import over existing data. Reopen it for review and
                // let the user restore discovery explicitly.
                let recovered = *create && db.status().transactions > 0;
                if *create && !recovered {
                    if importing {
                        let bytes = load(transfer).await?;
                        db.import_sqlite(&bytes).await.map_err(error)?;
                    } else if let Some(sql) = seed {
                        db.initialize(sql).await.map_err(error)?;
                    }
                    db.publish_schema().await.map_err(error)?;
                }
                return sessions.keep(space, db, recovered).await;
            }
            Action::Close { handle } | Action::CancelMigration { handle } => {
                if sessions
                    .preview
                    .as_ref()
                    .is_some_and(|(id, h, _)| *id == space && h == handle)
                {
                    sessions.preview = None;
                }
                if matches!(action, Action::Close { .. })
                    && sessions
                        .open
                        .get(handle)
                        .is_some_and(|(id, _)| *id == space)
                {
                    sessions.open.remove(handle);
                }
                return Ok(Value::Null);
            }
            Action::CommitMigration { handle, token } => {
                if reader {
                    return Err(invalid("Read-only space"));
                }
                if !sessions.open.contains_key(handle)
                    || !sessions.preview.as_ref().is_some_and(|(id, h, m)| {
                        *id == space && h == handle && &m.token() == token
                    })
                {
                    return Err(invalid("Preview this migration again before saving."));
                }
                let (_, _, plan) = sessions
                    .preview
                    .take()
                    .ok_or_else(|| invalid("Preview this migration again."))?;
                let db = plan.commit().await.map_err(error)?;
                db.publish_schema().await.map_err(error)?;
                let descriptor = json!({"name":db.name(),"schema":db.schema()});
                let opened = sessions.keep(space, db, false).await?;
                return Ok(json!({"descriptor":descriptor, "db":opened}));
            }
            Action::PrepareMigration {
                handle,
                schema,
                sql,
            } => {
                if reader {
                    return Err(invalid("Read-only space"));
                }
                sessions.preview = None;
                let (_, db) = sessions
                    .open
                    .get(handle)
                    .filter(|(id, _)| *id == space)
                    .ok_or_else(|| invalid("Open the database again."))?;
                if Database::catalogue(&s)
                    .await
                    .map_err(error)?
                    .iter()
                    .any(|d| d.name == db.name() && d.schema.version == schema.version)
                {
                    return Err(invalid(
                        "That version already exists. Choose a higher version.",
                    ));
                }
                let plan = db.prepare_migration(schema.clone(), sql).map_err(error)?;
                plan.check().await.map_err(error)?;
                let mut tables = Vec::new();
                let mut example = None;
                for t in plan.tables() {
                    let name = format!("\"{}\"", t.name.replace('"', "\"\""));
                    let count = plan
                        .query(&format!("SELECT count(*) FROM {name}"), [])
                        .map_err(error)?;
                    let Some(Cell::Integer(n)) = count.rows.first().and_then(|r| r.first()) else {
                        return Err(invalid("Unable to count the new rows."));
                    };
                    tables.push(json!({"name":t.name,"rows":n}));
                    if *n > 0
                        && example.is_none()
                        && let Ok(q) = plan.query(&format!("SELECT * FROM {name} LIMIT 4"), [])
                    {
                        example = Some(json!({"table":t.name,"query":results(q)}));
                    }
                }
                let out = json!({"token":plan.token(),"rows":plan.rows(),"bytes":plan.bytes(),"tables":tables,"example":example,
                    "conflicts":db.status().conflicts, "rejected":db.status().rejected});
                sessions.preview = Some((space, *handle, plan));
                return Ok(out);
            }
            Action::Refresh { handle }
            | Action::Pin { handle, .. }
            | Action::Run { handle, .. }
            | Action::Resolve { handle, .. }
            | Action::Adjust { handle, .. }
            | Action::Recover { handle, .. }
            | Action::Publish { handle, .. }
            | Action::History { handle, .. }
            | Action::Historical { handle, .. }
            | Action::Export { handle, .. } => *handle,
        };
        let (_, db) = sessions
            .open
            .get_mut(&handle)
            .filter(|(id, _)| *id == space)
            .ok_or_else(|| invalid("Open the database again."))?;
        let with_listing = matches!(action, Action::Publish { .. } | Action::Refresh { .. });
        match action {
            Action::Pin { offline, .. } => {
                db.pin(offline).await.map_err(error)?;
            }
            Action::Refresh { .. } => {
                db.refresh().await.map_err(error)?;
            }
            Action::Publish {
                generation, rows, ..
            } => {
                if reader {
                    return Err(invalid("Read-only space"));
                }
                if db.history_generation() != generation || rows != db.needs_publication() {
                    return Err(invalid(
                        "Sharing changed. Refresh and review the current copy.",
                    ));
                }
                if rows {
                    db.publish_current().await.map_err(error)?;
                }
                db.publish_schema().await.map_err(error)?;
            }
            Action::Run {
                sql, params, read, ..
            } => {
                let bindings = params
                    .map(|p| {
                        p.into_iter()
                            .map(|v| binding(v, &transfer))
                            .collect::<Result<Vec<_>, _>>()
                    })
                    .transpose()?;
                let q = if reader || read.unwrap_or(false) {
                    db.query(&sql, params_from_iter(bindings.unwrap_or_default()))
                } else if let Some(bindings) = bindings {
                    db.execute(&sql, params_from_iter(bindings)).await
                } else {
                    db.batch(&sql).await
                }
                .map_err(error)?;
                return Ok(json!({"state":state(handle,db),"query":query_results(q, &transfer)?}));
            }
            Action::Resolve { .. } | Action::Adjust { .. } if reader => {
                return Err(invalid("Read-only space"));
            }
            Action::Adjust {
                index,
                guard,
                values,
                ..
            } => adjust(db, index, &guard, values, &transfer).await?,
            Action::Resolve {
                index,
                revision,
                guard,
                ..
            } => resolve(db, index, revision.as_deref(), &guard).await?,
            Action::History { before, .. } => {
                let mut page = vec![];
                for change in db.history(before, 12).await.map_err(error)? {
                    page.push(json!({
                        "seq":change.seq, "device":change.device, "generation":change.generation,
                        "changes":change.changes, "bytes":change.bytes,"authored":change.authored,
                        "rejected":change.rejected.map(|reason|reason.message())
                    }));
                }
                return Ok(Value::Array(page));
            }
            Action::Historical {
                through,
                written,
                sql,
                draft: requested,
                ..
            } => {
                let version = if let Some(id) = requested {
                    db.as_drafted(draft(db, &id)?).await
                } else if written {
                    db.as_written(through).await
                } else {
                    db.at(through).await
                }
                .map_err(error)?;
                let q = version.query(&sql, []).map_err(error)?;
                return Ok(
                    json!({"query":query_results(q, &transfer)?,"rows":version.rows(),"rejected":version.rejected().len(),"conflicts":version.conflicts().len()}),
                );
            }
            Action::Export { .. } | Action::Recover { .. } => {
                let bytes = if let Action::Recover {
                    id,
                    private: Some(true),
                    ..
                } = &action
                {
                    db.blocked_data(draft(db, id)?).await.map_err(error)?
                } else if let Action::Export {
                    draft: Some(id), ..
                } = &action
                {
                    db.as_drafted(draft(db, id)?)
                        .await
                        .map_err(error)?
                        .export_sqlite()
                        .map_err(error)?
                } else if let Action::Recover { index, id, .. } = action {
                    let row = db
                        .rejected()
                        .get(index)
                        .filter(|c| format!("{}:{}", c.device, hex::encode(c.id)) == id)
                        .ok_or_else(|| invalid("Refresh and select the change again."))?;
                    db.rejected_data(row).await.map_err(error)?
                } else if let Action::Export {
                    through: Some(through),
                    written,
                    ..
                } = action
                {
                    (if written == Some(true) {
                        db.as_written(through).await
                    } else {
                        db.at(through).await
                    })
                    .map_err(error)?
                    .export_sqlite()
                    .map_err(error)?
                } else {
                    db.export_sqlite().map_err(error)?
                };
                for chunk in bytes.chunks(256 * 1024) {
                    crate::host::receive(&transfer, chunk).await?;
                }
                return Ok(Value::Null);
            }
            _ => return Err(invalid("Unknown database command")),
        }
        let mut snapshot = state(handle, db);
        if with_listing {
            snapshot["listed"] = json!(db.listed().await.map_err(error)?);
        }
        Ok(snapshot)
    }
}
