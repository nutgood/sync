//! Append changes in the same transaction as the operation. No bearer
//! values, password hashes, invite links, key material or file names.
use axum::extract::Query;
use fsync_server::store::{Dir, KeyRange, ReadTx, Table, WriteTx, run_read, tables::MapTable};
use serde::{Deserialize, Serialize};
use std::ops::Bound;

use super::*;

const EVENTS: MapTable<Event> = MapTable::new(Table::Host);
const PREFIX: &[u8] = b"audit/";

#[derive(Serialize, Deserialize)]
pub(super) struct Event {
    id: String,
    at: Ms,
    actor: String,
    action: String,
    account: Option<String>,
    detail: String,
}

impl Event {
    pub(super) fn new(
        op: &Operator,
        at: Ms,
        action: &str,
        account: Option<Id>,
        detail: String,
    ) -> Result<Self> {
        let nonce = fsync_server::ids::random_bytes::<8>().map_err(|_| UNAVAILABLE)?;
        Ok(Self {
            id: hex::encode([at.to_be_bytes(), nonce].concat()),
            at,
            actor: format!("{} · {}", op.label, hex::encode(&op.key[..4])),
            action: action.to_owned(),
            account: account.map(hex::encode),
            detail,
        })
    }
    pub(super) fn record(&self, tx: &mut dyn WriteTx) -> std::result::Result<(), StoreError> {
        EVENTS.put(tx, &[PREFIX, self.id.as_bytes()].concat(), self)
    }
}

pub(super) fn recent(
    tx: &mut dyn ReadTx,
    before: Option<&str>,
    limit: usize,
) -> std::result::Result<Vec<Event>, StoreError> {
    let end = before.map(|s| [PREFIX, s.as_bytes()].concat());
    let mut bound = Vec::new();
    let mut range = KeyRange::prefix(PREFIX, &mut bound);
    if let Some(key) = &end {
        range.end = Bound::Excluded(key);
    }
    Ok(EVENTS
        .scan(tx, range, limit, Dir::Desc)?
        .into_iter()
        .map(|(_, e)| e)
        .collect())
}

#[derive(Deserialize)]
pub(super) struct Cursor {
    before: Option<String>,
}

pub(super) async fn list(State(admin): State<Service>, Query(cursor): Query<Cursor>) -> Reply {
    if let Some(before) = cursor.before.as_deref() {
        parse::<16>(before)?;
    }
    let mut events = run_read(admin.state.meta.clone(), move |tx| {
        recent(tx, cursor.before.as_deref(), 51)
    })
    .await?;
    let more = events.len() > 50;
    events.truncate(50);
    Ok(Json(json!({"events":events,"more":more})))
}
