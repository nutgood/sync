//! Keep SQLite's AUTOINCREMENT high-water marks across logical rebuilds.
//! Reserve a random gap before local writes. The actual generated IDs are
//! ordinary SQLite values, so RETURNING, last_insert_rowid, triggers and
//! foreign keys see precisely the IDs another replica will receive.
use crate::{
    Error, Result,
    model::{Atom, Key},
    schema::Layout,
};
use rusqlite::{Connection, OptionalExtension, functions::FunctionFlags, params};
use std::collections::BTreeMap;

pub(crate) type Sequences = BTreeMap<usize, i64>;

/// Generate a positive random 63-bit SQLite key. Bind as an integer or use
/// `fsync_id()` in a local SQL statement. As with UUIDs a collision is
/// possible. A declared key collision remains an explicit insert conflict.
pub fn new_id() -> Result<i64> {
    let mut bytes = [0u8; 8];
    loop {
        fsync_crypto::rng::fill(&mut bytes).map_err(|_| Error::Sync(fsync_client::Error::Rng))?;
        let number = i64::from_be_bytes(bytes) & i64::MAX;
        if number != 0 {
            return Ok(number);
        }
    }
}
pub(crate) fn register(conn: &Connection) -> Result<()> {
    conn.create_scalar_function(
        "fsync_id",
        0,
        FunctionFlags::SQLITE_UTF8 | FunctionFlags::SQLITE_INNOCUOUS,
        |_| {
            new_id().map_err(|_| {
                rusqlite::Error::UserFunctionError("Cannot generate a SQLite row key".into())
            })
        },
    )?;
    Ok(())
}

pub(crate) fn advance(positions: &mut Sequences, layout: &Layout, key: &Key) {
    if layout.tables[key.table].autoincrement
        && let [Atom::Integer(id)] = key.values.as_slice()
        && *id > 0
    {
        let prev = positions.entry(key.table).or_default();
        *prev = (*prev).max(*id);
    }
}

pub(crate) fn merge(positions: &mut Sequences, layout: &Layout, moved: Sequences) -> Result<()> {
    for (table, next) in moved {
        if next <= 0 || !layout.tables.get(table).is_some_and(|t| t.autoincrement) {
            return Err(Error::InvalidChange);
        }
        let prev = positions.entry(table).or_default();
        *prev = (*prev).max(next);
    }
    Ok(())
}

pub(crate) fn read(db: &Connection, layout: &Layout) -> Result<Sequences> {
    let mut result = Sequences::new();
    for (i, table) in layout
        .tables
        .iter()
        .enumerate()
        .filter(|(_, t)| t.autoincrement)
    {
        let n = db
            .query_row(
                "SELECT seq FROM sqlite_sequence WHERE name=?",
                [&table.name],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
            .unwrap_or_default();
        if n > 0 {
            result.insert(i, n);
        }
    }
    Ok(result)
}

pub(crate) fn restore(db: &Connection, layout: &Layout, positions: &Sequences) -> Result<()> {
    for (i, table) in layout
        .tables
        .iter()
        .enumerate()
        .filter(|(_, t)| t.autoincrement)
    {
        let n = positions.get(&i).copied().unwrap_or_default();
        if db.execute(
            "UPDATE sqlite_sequence SET seq=max(seq,?) WHERE name=?",
            params![n, table.name],
        )? == 0
        {
            db.execute(
                "INSERT INTO sqlite_sequence(name,seq) VALUES(?,?)",
                params![table.name, n],
            )?;
        }
    }
    Ok(())
}

pub(crate) fn reserve(db: &Connection, layout: &Layout) -> Result<Sequences> {
    let mut prev = read(db, layout)?;
    for (i, t) in layout
        .tables
        .iter()
        .enumerate()
        .filter(|(_, t)| t.autoincrement)
    {
        let n = prev.entry(i).or_default();
        let room = (i64::MAX - *n) / 2;
        *n += new_id()? % room.clamp(1, 1 << 36);
        db.execute(
            "UPDATE sqlite_sequence SET seq=? WHERE name=?",
            params![*n, t.name],
        )?;
    }
    Ok(prev)
}

pub(crate) fn changes(db: &Connection, layout: &Layout, reserved: Sequences) -> Result<Sequences> {
    let mut changed = read(db, layout)?;
    changed.retain(|i, n| *n > reserved.get(i).copied().unwrap_or_default());
    Ok(changed)
}
