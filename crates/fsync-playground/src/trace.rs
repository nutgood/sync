//! A bounded journal of actual store and transport activity. Only the worker
//! retains SDK credentials. Never send request bodies, session rows or key
//! material across the worker boundary.
use serde_json::{Value, json};
use std::collections::VecDeque;
use std::ops::Bound;
use std::sync::{Arc, Mutex};

use fsync_server::store::{
    self, CounterRows, Dir, KeyRange, MetaStore, ReadFn, ReadTx, Rows, StoreError, Table,
    TableKind, WriteFn, WriteTx, sqlite::EmbeddedSqlite,
};

pub use fsync_server::http::REQUEST_ID as REQUEST;

#[derive(Default)]
struct Inner {
    id: u32,
    events: VecDeque<Value>,
    dropped: usize,
    counts: Vec<Value>,
}

#[derive(Clone, Default)]
pub struct Trace(Arc<Mutex<Inner>>);

impl Trace {
    pub fn record(&self, kind: &str, mut event: Value) -> u32 {
        let mut t = self.0.lock().unwrap();
        t.id += 1;
        event["id"] = json!(t.id);
        event["at"] = json!(js_sys::Date::now() as u64);
        event["kind"] = json!(kind);
        if let Ok(request) = REQUEST.try_with(|id| *id) {
            event["request"] = json!(request);
        }
        if t.events.len() >= 4096 {
            t.events.pop_front();
            t.dropped += 1;
        }
        t.events.push_back(event);
        t.id
    }

    /// Count a command and each nested HTTP dispatch separately. Limit the
    /// scope to individual polls: unrelated work can run during an await.
    pub async fn measured<F: Future>(&self, id: u32, future: F) -> F::Output {
        let mut future = std::pin::pin!(future);
        let mut counts = fsync_crypto::meter::Counts::default();
        let result = std::future::poll_fn(|cx| counts.during(|| future.as_mut().poll(cx))).await;
        let calls: Vec<_> = counts.entries().collect();
        if !calls.is_empty() {
            let mut t = self.0.lock().unwrap();
            let through = t.id;
            // The browser can already have drained the beginning of a
            // long request. Match its counters by ID when the poll ends.
            if t.counts.len() < 4096 {
                t.counts
                    .push(json!({"id":id, "through":through, "counts":calls}));
            }
        }
        result
    }

    /// The last recorded event. Read it together with the database so that
    /// the page can tell which events a snapshot already contains.
    pub fn position(&self) -> u32 {
        self.0.lock().unwrap().id
    }

    pub fn drain(&self) -> Value {
        let mut t = self.0.lock().unwrap();
        json!({"events": std::mem::take(&mut t.events), "dropped": std::mem::take(&mut t.dropped), "counts":std::mem::take(&mut t.counts)})
    }
}

/// Short content hashes allow comparing records without copying their
/// potentially large encoded values into the animation history.
pub fn digest(v: &[u8]) -> String {
    hex::encode(&blake3::hash(v).as_bytes()[..8])
}

fn project(value: &ciborium::Value, depth: usize) -> Value {
    use ciborium::Value as C;
    if depth > 3 {
        return json!("…");
    }
    match value {
        C::Bool(b) => json!(b),
        C::Integer(n) => json!(i64::try_from(*n).unwrap_or(i64::MAX)),
        C::Float(n) => json!(n),
        C::Bytes(b) if b.len() <= 32 => json!(hex::encode(b)),
        C::Bytes(b) => json!({"bytes": b.len(), "digest": digest(b)}),
        C::Text(s) => json!(s.chars().take(96).collect::<String>()),
        C::Array(items) if items.len() <= 8 => {
            Value::Array(items.iter().map(|v| project(v, depth + 1)).collect())
        }
        C::Array(items) => json!({"items":items.len()}),
        C::Map(m) => {
            let mut fields = serde_json::Map::new();
            for (k, v) in m.iter().take(28) {
                if let Some(name) = k.as_text() {
                    fields.insert(name.into(), project(v, depth + 1));
                }
            }
            Value::Object(fields)
        }
        _ => Value::Null,
    }
}

fn map_row(table: Table, key: &[u8], value: &[u8]) -> Value {
    use Table::*;
    let mut row = json!({"key":hex::encode(key),"bytes":value.len(),"digest":digest(value)});
    // Sensitive row types have explicit public projections. The database
    // contains e.g. session keys, wrapped master keys and replayable replies.
    let fields: &[&str] = match table {
        Account => &[
            "kind",
            "plan",
            "status",
            "quota_override",
            "created_ms",
            "reset_requested_ms",
            "reset_effective_ms",
            "master_blob_updated_ms",
        ],
        Session => &["account_id", "device_id", "created_ms", "expires_ms"],
        Enrollment => &[
            "device_label",
            "account_id",
            "device_id",
            "client_id",
            "namespace",
            "status",
            "requested_key",
            "expires_ms",
        ],
        Invite => &[
            "space_id",
            "role",
            "with_history",
            "expires_ms",
            "status",
            "inviter",
            "keyring_n",
        ],
        Idem => &["status", "content_type", "expires_ms"],
        Reference if matches!(key.first(), Some(1 | 5 | 6 | 7 | 8 | 16)) => &[
            "sequence",
            "revision",
            "generation",
            "event",
            "cut",
            "checkpoint",
            "published",
            "trashed",
            "purged",
            "audience",
            "closed",
            "grants",
            "epoch",
            "distributed_at",
        ],
        _ => &[],
    };
    if !fields.is_empty()
        && let Ok(ciborium::Value::Map(map)) =
            store::tables::decode_row::<ciborium::Value>(table, value)
    {
        let mut public = serde_json::Map::new();
        for (k, v) in map {
            if let Some(name) = k.as_text().filter(|k| fields.contains(k)) {
                public.insert(name.to_owned(), project(&v, 0));
            }
        }
        row["fields"] = Value::Object(public);
    }
    if table == Reference
        && let Some(&kind) = key.first()
    {
        // Discriminators in server/domain/references/db.rs. Origin and
        // deadline indexes don't start with the library ID.
        const NAMES: [&str; 36] = [
            "cursor",
            "library",
            "event",
            "receipt",
            "origin",
            "object",
            "album",
            "policy",
            "link",
            "by_object",
            "by_album",
            "by_policy",
            "by_audience",
            "media",
            "cleanup",
            "certificate",
            "direct",
            "direct_object",
            "direct_audience",
            "generation",
            "delivery",
            "wrap",
            "audiences",
            "paths",
            "proof",
            "publication",
            "deadline",
            "deadline_by_space",
            "closed",
            "archive",
            "generation_delivery",
            "last_publication",
            "control_change",
            "last_control",
            "last_annotation",
            "audience_cut",
        ];
        row["fields"]["record"] = json!(NAMES.get(kind as usize).unwrap_or(&"other"));
        if key.len() >= 17 && !matches!(kind, 0 | 4 | 26 | 27) {
            row["fields"]["library_id"] = json!(hex::encode(&key[1..17]));
            if matches!(kind, 5 | 6 | 7 | 8 | 16) && key.len() == 33 {
                row["fields"]["entity_id"] = json!(hex::encode(&key[17..]));
            }
        }
    }
    if table == Medge && value.len() == 32 {
        row["fields"] = json!({"chunk_id":hex::encode(value)});
    }
    // Project only metadata with a known, non-secret schema. Credentials,
    // invitations and idempotency responses may contain bearer secrets.
    if matches!(
        table,
        Space
            | SpaceHead
            | Log
            | Keyring
            | LogHead
            | Blob
            | OwnerChunk
            | Devseq
            | Devbatch
            | Position
            | Checkpoint
            | Lease
            | Member
            | Version
            | VersionId
            | Mstate
            | Reservation
            | OwnerChunkStaged
            | SpaceChunk
            | BlobDelete
            | ManifestDrop
            | NsManifest
            | SpaceByOwner
            | AccountSpace
    ) && let Ok(decoded) = store::tables::decode_row::<ciborium::Value>(table, value)
    {
        row["fields"] = project(&decoded, 0);
        if table == Space && row["fields"].is_object() && row["fields"]["confidentiality"].is_null()
        {
            row["fields"]["confidentiality"] = json!("e2ee (default)");
        }
    }
    fsync_crypto::meter::pause(|| crate::envelopes::summarize(table, value, &mut row));
    row
}

fn count_row(key: &[u8], n: i64) -> Value {
    json!({"key":hex::encode(key), "count":n, "bytes":8})
}

fn bound(b: Bound<&[u8]>) -> Value {
    match b {
        Bound::Included(k) => json!({"key":hex::encode(k),"inclusive":true}),
        Bound::Excluded(k) => json!({"key":hex::encode(k),"inclusive":false}),
        Bound::Unbounded => Value::Null,
    }
}

pub struct Database {
    db: EmbeddedSqlite,
    trace: Trace,
}

impl Database {
    pub fn new(trace: Trace) -> Result<Self, StoreError> {
        Ok(Self {
            db: EmbeddedSqlite::open()?,
            trace,
        })
    }

    /// An independent read snapshot. Bypass tracing so opening the inspector
    /// itself never changes the displayed protocol activity.
    pub fn snapshot(&self) -> Result<Value, StoreError> {
        let mut out = serde_json::Map::new();
        self.db.read(&mut |tx| {
            for &t in Table::ALL {
                let mut list = Vec::new();
                let mut start: Option<Vec<u8>> = None;
                loop {
                    let range = start.as_deref().map_or_else(KeyRange::all, KeyRange::after);
                    let last = match t.kind() {
                        TableKind::Map => {
                            let rows = tx.scan(t, range, 512, Dir::Asc)?;
                            list.extend(rows.iter().map(|(k, v)| map_row(t, k, v)));
                            rows.last()
                                .filter(|_| rows.len() == 512)
                                .map(|(k, _)| k.clone())
                        }
                        TableKind::Counter => {
                            let rows = tx.scan_counters(t, range, 512, Dir::Asc)?;
                            list.extend(rows.iter().map(|(k, n)| count_row(k, *n)));
                            rows.last()
                                .filter(|_| rows.len() == 512)
                                .map(|(k, _)| k.clone())
                        }
                    };
                    if last.is_none() {
                        break;
                    }
                    start = last;
                }
                out.insert(
                    t.name().into(),
                    json!({"id": t.id(), "counter":t.kind()==TableKind::Counter,
                        "components":t.key_components(), "rows":list}),
                );
            }
            Ok(())
        })?;
        Ok(Value::Object(out))
    }

    fn finish(
        &self,
        write: bool,
        ops: Vec<Value>,
        result: Result<(), StoreError>,
    ) -> Result<(), StoreError> {
        self.trace
            .record("tx", json!({"write":write,"ok":result.is_ok(),"ops":ops}));
        result
    }
}

impl MetaStore for Database {
    fn read(&self, f: &mut ReadFn<'_>) -> Result<(), StoreError> {
        let mut ops = Vec::new();
        let result = self
            .db
            .read(&mut |tx| f(&mut Observed { tx, ops: &mut ops }));
        self.finish(false, ops, result)
    }
    fn write(&self, f: &mut WriteFn<'_>) -> Result<(), StoreError> {
        let mut ops = Vec::new();
        let result = self
            .db
            .write(&mut |tx| f(&mut Observed { tx, ops: &mut ops }));
        self.finish(true, ops, result)
    }
}

/// Statements are recorded inside the transaction, then published together
/// with its outcome. Do not issue any extra reads on the transaction.
struct Observed<'a, T: ?Sized> {
    tx: &'a mut T,
    ops: &'a mut Vec<Value>,
}

impl<T: ReadTx + ?Sized> Observed<'_, T> {
    fn page(
        &mut self,
        t: Table,
        r: KeyRange<'_>,
        limit: usize,
        dir: Dir,
        keys: impl Iterator<Item = Vec<u8>>,
    ) {
        let keys: Vec<_> = keys.map(hex::encode).collect();
        self.ops.push(
            json!({"op":"scan","table":t.name(),"from":bound(r.start),"to":bound(r.end),
            "limit":limit,"direction":format!("{dir:?}"),"rows":keys.len(),"keys":keys}),
        );
    }
}

impl<T: ReadTx + ?Sized> ReadTx for Observed<'_, T> {
    fn get(&mut self, t: Table, key: &[u8]) -> Result<Option<Vec<u8>>, StoreError> {
        let result = self.tx.get(t, key)?;
        self.ops.push(json!({"op":"get","table":t.name(),"key":hex::encode(key),"rows":usize::from(result.is_some()),"bytes":result.as_ref().map(Vec::len)}));
        Ok(result)
    }
    fn scan(
        &mut self,
        t: Table,
        r: KeyRange<'_>,
        limit: usize,
        dir: Dir,
    ) -> Result<Rows, StoreError> {
        let rows = self.tx.scan(t, r, limit, dir)?;
        self.page(t, r, limit, dir, rows.iter().map(|v| v.0.clone()));
        Ok(rows)
    }
    fn scan_capped(
        &mut self,
        t: Table,
        r: KeyRange<'_>,
        limit: usize,
        dir: Dir,
        bytes: usize,
    ) -> Result<Rows, StoreError> {
        let rows = self.tx.scan_capped(t, r, limit, dir, bytes)?;
        self.page(t, r, limit, dir, rows.iter().map(|v| v.0.clone()));
        Ok(rows)
    }
    fn counter(&mut self, t: Table, key: &[u8]) -> Result<i64, StoreError> {
        let n = self.tx.counter(t, key)?;
        self.ops.push(json!({"op":"counter","table":t.name(),"key":hex::encode(key),"count":n,"rows":usize::from(n!=0)}));
        Ok(n)
    }
    fn scan_counters(
        &mut self,
        t: Table,
        r: KeyRange<'_>,
        limit: usize,
        dir: Dir,
    ) -> Result<CounterRows, StoreError> {
        let rows = self.tx.scan_counters(t, r, limit, dir)?;
        self.page(t, r, limit, dir, rows.iter().map(|v| v.0.clone()));
        Ok(rows)
    }
}

impl<T: WriteTx + ?Sized> WriteTx for Observed<'_, T> {
    fn put(&mut self, t: Table, key: &[u8], value: &[u8]) -> Result<(), StoreError> {
        self.tx.put(t, key, value)?;
        self.ops.push(json!({"op":"put","table":t.name(),"key":hex::encode(key),"value":map_row(t,key,value)}));
        Ok(())
    }
    fn delete(&mut self, t: Table, key: &[u8]) -> Result<(), StoreError> {
        self.tx.delete(t, key)?;
        self.ops
            .push(json!({"op":"delete","table":t.name(),"key":hex::encode(key)}));
        Ok(())
    }
    fn delete_range(&mut self, t: Table, r: KeyRange<'_>) -> Result<(), StoreError> {
        self.tx.delete_range(t, r)?;
        self.ops
            .push(json!({"op":"range","table":t.name(),"from":bound(r.start),"to":bound(r.end)}));
        Ok(())
    }
    fn add(&mut self, t: Table, key: &[u8], delta: i64) -> Result<(), StoreError> {
        self.tx.add(t, key, delta)?;
        self.ops
            .push(json!({"op":"add","table":t.name(),"key":hex::encode(key),"delta":delta}));
        Ok(())
    }
}
