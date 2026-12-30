# Add encrypted sync to an existing SQLite app

For a browser application, start with the
[standalone SQLite example](transfers.md#sqlite-and-application-blobs).
It includes typed parameters, a counter merge rule and offline refresh.

Use [`fsync-sqlite`](../../crates/fsync-sqlite/src/lib.rs) when
devices need to edit the same data independently and reconcile later. Your
app keeps its SQL queries, tables, indexes, views and supported triggers.
It routes writes through a `Database` handle and decides how concurrent
changes to each column should merge.

This guide assumes the default encrypted space. A
[server-readable space](../space-storage.md#application-api) uses the
same merge rules, but the operator can read the application records.
To share one row through several collections with different readers,
see [shared object references](references.md#bind-an-existing-sqlite-app).
That extension requires explicit approval to disclose relationships.

**Import once, then use the handle as the source of truth.** Each device
runs SQLite in memory. The durable record is a sequence of encrypted
logical transactions in a Sync space. The adapter does not watch an existing
database file, replicate a WAL or observe writes through another connection.
A second writable copy of the old database will diverge.

[Run the demo](#try-it-before-changing-your-app) ·
[Design the schema](#1-pick-the-space-identity-and-schema) ·
[Import](#2-import-a-snapshot-and-switch-the-write-path) ·
[Edit offline](#3-route-writes-through-the-handle) ·
[Resolve conflicts](#4-reconcile-conflicts-without-losing-rows) ·
[Recover history](#5-recover-a-change-that-lost-to-a-delete) ·
[Share](#6-share-schemas-and-current-rows-separately) ·
[Recover private drafts](#recover-private-drafts-on-the-writing-device) ·
[Migrate](#7-migrate-to-a-new-schema-version) ·
[Check limits](#8-budget-for-the-device)

If one object must appear in collections with different memberships, see
[One photo in two albums](references.md). The optional shared reference
adapter gives the owner explicit control over what the server can index.
Keep it in a separate database from ordinary space-wide replication.

## Try it before changing your app

From the workspace root, run the
[music library example](../../crates/fsync-e2e/examples/sqlite.rs).

```sh
cargo run --quiet --locked --release -p fsync-e2e --example sqlite
```

It starts a temporary server and enrolls two real clients. Each changes
the same song offline. The phone restarts while disconnected, then both
clients sync. Eight plays become thirteen, the tags and notes merge, and
the app resolves two titles. A new tablet opens the library after checkpoint
and log pruning. See the [expected values and export option](sqlite-example.md).

To try the [Svelte workspace](../../drive/src/database/AppData.svelte),
[start Drive](../../README.md) and open **App data** in the sidebar.

1. Choose **Try trip planner**. Under **SQL**, run
   `SELECT name, votes, notes FROM stops ORDER BY day`.
2. Choose **Try a merge → Run merge**. This writes a real fourth stop and
   edits it through two independent handles on this device. Look for five
   votes, both tags and both text additions. Choose **Review names** to
   decide which name to keep. The Rust example above uses separate devices.
3. For your own database, return to **All databases → Import SQLite**.
   Review the SQL, choose **Check schema**, set merge rules and confirm
   **Import database**. Drive shares the approved schema and rows with
   members of the selected space. Use a private test space for sample data.

## 1. Pick the space, identity and schema

A database is addressed by **space ID, database name and schema version**.
Choose the space for its membership. Anyone who can read that space and
sharing period can read its database events. Use separate spaces for
different audiences. A database name, table or query filter provides no
additional access control.

Start with an enrolled [Sync client](api-coverage.md#client-api-in-13) and
a persistent host store. Run `Sync::run()` on the host's executor, or use
explicit flushes as in the example. Pair the second device and open the
same space by ID. Choose a stable, case-sensitive database name. Version
numbers start at one.

The following Rust snippets belong in the same module. They use
`fsync-client` and `fsync-sqlite` from this workspace. Imagine an
existing music app with a single `tracks` table and stable text keys.

```rust
use fsync_client::{PinState, Space};
use fsync_sqlite::{Database, Error, Merge, Query, Result, Schema, params};

const LIBRARY: &str = "library";

fn tracks_schema() -> Schema {
    Schema::new(
        "CREATE TABLE tracks (
            id TEXT PRIMARY KEY,
            title TEXT NOT NULL,
            plays INTEGER NOT NULL DEFAULT 0 CHECK (plays >= 0),
            tags TEXT NOT NULL DEFAULT '[]',
            notes TEXT NOT NULL DEFAULT ''
        ) STRICT;"
    )
    .column("tracks", "plays", Merge::Counter)
    .column("tracks", "tags", Merge::Set)
    .column("tracks", "notes", Merge::Text)
}
```

Ship the same trusted definition to each client. `schema.inspect()?`
compiles it locally and returns the base tables, writable columns, key
order and effective policies. Generated columns are recomputed by SQLite.
Views remain queryable. Keep seed rows out of the DDL.

Write strings in single quotes. Some SQLite builds accept `"done"` as a
string if no column has that name. The adapter treats it as a name.
`inspect` also compiles an insert, update and delete for each table, so it
reports a trigger in an imported schema that could not run. It does not
compile views.

The adapter runs the same check before it seeds, imports or migrates to a
new database, and before it lists one that is still empty. A refusal saves
nothing. `Database::open` skips it, because an existing database may have
such a trigger. Its rows remain available, and only the writes that need the
trigger fail. If an app starts with ordinary inserts instead of a seed, call
`inspect` first. Opening an empty database looks the same whether it is new
or still waiting for data from another device.

To review an existing schema, use `schema.tables()?` with
`schema.problem()?`, or `inspect(schema, {existing: true})` in the browser
SDK. Both return the tables and describe a broken trigger without failing.
Correcting the trigger requires a new schema version.

The [schema fingerprint](../../crates/fsync-sqlite/src/schema.rs) covers
the version, trimmed DDL and rules sorted by table and column. Even a change
to whitespace **inside** the SQL can change it. Use exact table and column
names. A different definition at the same version can cause
`Error::SchemaMismatch` or skipped transactions. Increment the version
when changing the schema or merge semantics.

### Choose row keys before importing

| Existing design | Behavior and advice |
| --- | --- |
| Stable text, BLOB or composite primary key | Preferred when devices agree on identity. All parts must be non-null. `RowId::new` takes the table name and typed values in primary-key order, even when that differs from column order. |
| `INTEGER PRIMARY KEY` | Independent offline inserts can pick the same next number. Supply a generated ID explicitly with SQL `fsync_id()` or Rust `new_id()?` for a positive random 63-bit integer. Collisions remain possible. |
| `INTEGER PRIMARY KEY AUTOINCREMENT` | The adapter preserves sequence high-water marks during normal replay and reserves random gaps before writes to reduce offline collisions. Use the actual generated value from `RETURNING` or `tx.last_insert_rowid()`. Never assume gapless numbering. |
| No declared key | The adapter uses a free `rowid`, `_rowid_` or `oid` alias. On a collision, both inserts survive and some rows receive negative display IDs. These IDs can change as collisions resolve. Add a declared key for stable external references. Shadowing all three aliases requires a declared key. |

Each insert creates a row identity. When `REPLACE` or `INSERT OR REPLACE`
replaces an existing row, SQLite deletes it and inserts a new one. Even
with the same key, the replacement has a new identity. Concurrent edits
to the old row no longer contribute to the visible value. The same applies
to an explicit delete and reinsert in one transaction, including when a
cascade and its triggers delete the row or put it back.

A `BEFORE UPDATE` trigger can make room at the new key, with or without
`REPLACE`. Keep the row being updated intact. A second trigger or a
foreign key cascade can also change that row indirectly.
[SQLite leaves the result undefined](https://www.sqlite.org/lang_createtrigger.html),
so the adapter cannot tell which identity that row should keep.

For a setting that other devices should keep editing, use `UPDATE` or a
SQLite UPSERT. The `DO UPDATE` branch preserves the existing identity.
That also holds when an update changes the declared primary key. An
offline edit to the original row follows the move, including changes to
counters, sets and collaborative text. Rows can exchange keys in a single
transaction using a temporary free value.

The version 2 change format tracks these moves. Upgrade every writer and
reader before using it. A current client can replay version 1 changes,
but it cannot recover the connection between rows that an older client
already encoded as a deletion and a fresh insert. This change format is
independent of the schema version you choose for your app.

Given a `settings` table with primary key `name`, bind the name and value.

```sql
INSERT INTO settings(name, value) VALUES (?1, ?2)
ON CONFLICT(name) DO UPDATE SET value = excluded.value;
```

### Choose the four merge policies

Policies apply to non-key columns. The adapter uses the values SQLite
actually stored after applying affinity. A register can contain `NULL`,
a signed 64-bit integer, a real, UTF-8 text or arbitrary BLOB bytes, subject
to the table's constraints. Negative zero becomes zero. In a column with
`INTEGER` or `NUMERIC` affinity, a real that equals a 64-bit integer becomes
that integer. Infinity is kept. Use BLOB for non-UTF-8 data. Bind typed
parameters instead of formatting values into SQL.

| Policy | Stored value | Concurrent behavior |
| --- | --- | --- |
| `Merge::Register` (default) | Any supported storage class | Retains independent assignments. SQL displays one deterministic value. Distinct alternatives appear in `conflicts()`. Good for a title, flag or mutually exclusive choice. |
| `Merge::Counter` | Non-null integer | Adds the difference from the observed value. Starting at 8, assignments to 10 and 11 merge to 13. Use a register for an absolute measurement or reset. |
| `Merge::Set` | Non-null text containing a JSON array of strings | Adds and removes individual members. A removal covers additions already seen by that writer. A concurrent new addition survives. SQL sees a sorted, unique array. |
| `Merge::Text` | Non-null plain text | A Loro document per cell. The adapter compares the before and after strings and encodes a single splice between their common prefix and suffix. Disjoint edits may merge naturally. Review broad rewrites that overlap. |

Use `INTEGER` for counters and `TEXT` for sets and collaborative text.
The adapter checks affinity and actual values. Normalize existing nulls,
invalid JSON and incompatible values before importing. Rich formatting
belongs in [collaborative documents](documents.md).

## 2. Import a snapshot and switch the write path

Back up the old database. Coordinate a cutover so no changes arrive through
the old connection after taking the snapshot. Use the original SQLite
connection to create a consistent standalone copy, particularly for WAL
databases. Choose a fresh output filename.

```sql
VACUUM INTO 'library-import.sqlite';
```

The importer accepts an unencrypted, standalone SQLite 3 image with a
rollback-journal header. It rejects files still marked for WAL, since a
live main file can miss committed changes in the separate log. If you need
to discover the DDL, use `Schema::from_sqlite(bytes)?` for review **before**
calling `inspect` or `open`. Select merge rules explicitly. An ordinary
SQLite file carries no Sync merge policy.

```rust
async fn import_once(space: &Space, image: &[u8]) -> Result<Database> {
    let schema = tracks_schema();
    schema.inspect()?;
    let mut db = Database::open(space, LIBRARY, schema).await?;
    db.import_sqlite(image).await?;
    space.flush().await?;
    db.refresh().await?;
    Ok(db)
}

async fn open_existing(space: &Space) -> Result<Database> {
    Database::open(space, LIBRARY, tracks_schema()).await
}
```

The import reads the selected schema's base tables and columns, checks
the resulting rows and queues one initial transaction. Incoming triggers
do not run during import. Compare counts and representative queries against
your original. Additional source tables outside the selected definition
are not copied. Protect the original and the plaintext import file.

For a new app, initialize with `db.initialize(seed_sql).await?` or start
with ordinary inserts. Use a fresh name or version for a different import.
An empty table after deletes can still have transaction history. If a
flush fails after the import succeeded locally, reopen the same database
and resume sync. Never seed again just because an upload timed out.

Ordinary devices join with `open_existing`. Concurrent identical initial
copies share row identities. Different initial rows at the same declared
key can surface as independent inserts. A late copy of a previously
deleted initial row cannot resurrect it by repeating the same baseline.

## 3. Route writes through the handle

```rust
async fn record_play(db: &mut Database, id: &str) -> Result<Query> {
    db.transaction(|tx| {
        tx.execute(
            "UPDATE tracks SET plays = plays + 1 WHERE id = ?1",
            params![id],
        )?;
        if tx.changes() != 1 {
            return Err(Error::Stale);
        }
        tx.execute("SELECT title, plays FROM tracks WHERE id = ?1", params![id])
    }).await
}
```

- `db.query(sql, params![id])?` runs one read-only statement locally.
  A `Query` contains ordered `columns`, typed `rows` and a `writable` flag.
- `db.execute(sql, params![id]).await?` handles one statement, including
  `RETURNING`. `db.batch(script).await?` runs a trusted script as one
  transaction and returns the last statement's result.
- `db.transaction` lets you branch on query results, combine parameterized
  statements and return any owned result. Its closure is synchronous. Let
  the adapter manage transaction control. Propagate errors with `?`. Defer
  external effects until the call succeeds, since validation or durable
  storage can still fail after the closure returns.

Local SQLite evaluates triggers and cascades. User triggers run with
recursive triggers disabled. An `AFTER UPDATE` trigger can set a timestamp
on its own row without recursively updating it. Do not depend on a delete
trigger firing for an implicit replacement. The adapter records the
resulting changes to base rows in one encrypted logical transaction.
Receiving devices merge those changes without rerunning the writer's SQL
or firing their own triggers. A read or a no-op queues nothing. In Drive,
try **Tables** and **SQL → Run SQL** in the
[workspace](../../drive/src/database/Workspace.svelte).

### Refresh deliberately

Each handle remembers exactly what its writer observed, including its own
queued changes. Keep that snapshot while the user edits. Refreshing behind
an open form can turn a concurrent assignment into an overwrite of data
the user never saw.

**A cancelled write may still be saved.** Dropping the future of a write,
for example after a timeout, stops waiting without undoing a commit the
host has begun. Queries keep showing the earlier snapshot. If the client
already lists the saved write, the next one through the same handle
continues from it, without adding changes from other devices or handles to
the snapshot. Otherwise the two merge like concurrent edits, and a later
refresh or restart shows both. Repeating an increment counts it twice, and
repeating an insert can leave two rows to choose from. Refresh and read the
row before you retry.

Success means the write is queued durably on this device. With background
sync, use `db.subscribe()` to react to `Event::SpaceUpdated` and
`Event::StatusChanged`.
With manual sync, call `space.flush().await?` to exchange changes.
In either case call `db.refresh().await?` to update this handle from the
local replica. Opening or refreshing may fetch missing data. If refresh
fails, the previous snapshot remains available.

In `db.status()`, `through` is a verified **space** position.
`transactions` counts distinct applied transactions including pending ones.
Show `pending` writes awaiting acknowledgement separately from `blocked`
private drafts. Even with zero pending writes, this device can still have
[edits withheld after a grant](#recover-private-drafts-on-the-writing-device).
Check `conflicts` and `rejected` alongside the number of visible `rows`.

### Prepare for disconnection

```rust
async fn keep_offline(db: &Database) -> Result<bool> {
    db.pin(true).await?;
    Ok(db.pin_status().is_some_and(|p| p.state == PinState::Ready))
}
```

Select **Keep database offline** in Drive, then find that version under
**Offline files**. Stay signed in to open, edit, query and export it
while disconnected. A fresh sign-in requires a connection.

A pin covers accessible retained events for this version, including large
events, plus the space's schema catalogue. Manage separate files or
immutable blobs referenced by row values yourself. `pin_status()` returns
`None` for an unselected version. A `StreamPin` reports event count and
logical bytes. Pinning changes neither membership nor schema publication.
`Ready` means current with the device's local replica.
Handle `Refreshing`, `StorageFull`, `TooLarge` and `Unavailable` before
relying on the copy. The sync loop retries, or call `Sync::refresh_pins`.

Use `Sync::stream_pins` to list selections and `Sync::pin_usage` to check
the [shared file and stream budget](offline.md). The default limit is
1 GiB of protected data and each selection also has that logical size
limit. A pin protects data from SDK cache eviction. Clearing browser
storage can still lose the replica and unsent edits. Removing the selection
with `db.pin(false).await?` leaves queued changes and server data alone.

## 4. Reconcile conflicts without losing rows

SQL exposes a consistent **projection**, the subset of merged rows that
SQLite can load while satisfying constraints. Also show `db.conflicts()`.
The [Conflicts screen](../../drive/src/database/Conflicts.svelte) illustrates
how to show alternatives. Recheck `Conflict::token()` after a refresh before
acting on a choice made against an earlier list. Keep the original typed
values for resolution. A truncated BLOB or rounded number on screen may
lose information.

| Conflict | Meaning | Decision |
| --- | --- | --- |
| `Cell` | A register has different concurrent values. SQL shows the last in stable revision order, independent of wall-clock time. | Pass one typed value or a new value to `db.resolve(&row, &column, value).await?`. This acknowledges all observed alternatives even when the chosen value is already on screen. |
| `Insert` | Independent inserts used the same declared primary key. Each alternative carries a revision and all writable values in schema order. SQL shows the last. | Choose one record, move the displayed one to a free key, or combine their contributions. |
| `Key` | Two devices moved one row to different keys. Each alternative includes every key column, in primary-key order. | Use `db.resolve_key(&row, revision).await?` or **Use this key**. |
| `Constraint` | SQLite cannot store the merged row. It would violate a constraint, a `CHECK`, index or generated column cannot evaluate it, it exceeds a size limit, or a counter exceeded SQLite's signed integer range. | Read `reason` and `values`, including decimal text for a counter too large to display. The row stays in the merged state, invisible to normal SQL. |

### Resolve competing moves

A composite key is a single choice. If one device moved a row to
`('South', 2)` and another to `('North', 3)`, choose one complete pair.
The counter and other fields still merge on the same row. Use the current
`RowId` and a revision from `Conflict::Key`. Choosing the displayed key
acknowledges the alternatives without another update. Moving a visible
row runs update triggers and cascades. Changing the address of a hidden
row rechecks constraints before making it visible.

### Decide what a duplicate key means

**One row is correct.** Use `db.choose(&row, revision).await?` or
**Keep this row**. The preference covers the alternatives you reviewed.
If a device edited a dismissed row without your knowledge, even just its
counter, the changed alternative reappears when you sync. Opposing
concurrent choices or a previously unseen insert can also reopen the
conflict. Refresh and review the new values before choosing again.

**Both rows are real.** For example, two observers recorded different
birds at `('Lake', 2)` in a table with `PRIMARY KEY(location, num)`. Move
the displayed observation to a free key using the `RowId` from
`Conflict::Insert`.

```rust
use fsync_sqlite::{RowId, Value};

async fn keep_both(db: &mut Database, row: &RowId) -> Result<()> {
    db.move_insert(row, &[Value::Text("Lake".into()), Value::Integer(3)]).await
}
```

Supply every part in **primary-key order**, even if the table declares
`num` before `location`. The new key must be non-null, unused and distinct
after SQLite conversion. Repair a hidden row first. This operation runs
a SQL `UPDATE`, including update triggers and foreign-key actions. Other
inserts keep the old key. In Drive, use **Conflicts → Keep both rows**,
edit the key and select **Move current row**. With more than two choices,
the action is **Move current row**. Repeat as needed.

**Both contributed to one record.** Use `db.combine(&row).await?` or
**Combine rows → Confirm combination**. This joins text histories, unions
sets and adds counters **including both starting values**. Two copies of
eight plays contribute sixteen. Choose one copy if those are the same
eight plays. Differing registers can still require a decision.

SQL `DELETE` removes the row that actually matched the predicate,
including when a foreign-key cascade deletes it. A different insert at
the same key may then become visible. Refresh the conflict list after the
transaction.

If the transaction deletes the displayed row **and fills the key again**,
the replacement takes precedence over the other observed inserts. That
includes `REPLACE`, delete followed by insert and moving a row into the
deleted row's address. As with **Keep this row**, unseen edits to another
insert reopen the conflict. If a swap or shift reuses an address **without
deleting its previous occupant**, the incoming row is displayed and the
other inserts remain available in Conflicts. The next SQL update targets
the displayed row in both cases.

The combined row retains **all** contributions until every constituent
insert has been removed. Suppose the desktop deletes the only row it
knows about, with three plays. Meanwhile the phone combines that row with
its own row of five plays. The result still has eight plays. Deleting the
row after seeing the combination removes the entire group.

Combination joins the identities, even if another device moved one
member at the same time using **Keep both rows**. The combined row
follows that move. For example, a count of two combined with five while
one member moves from key seven to nine yields one count of seven at
key nine. Differing registers still need review. Consult history to
reconstruct the original observations if they should stay separate.

### Repair hidden rows

For example, a store allows at most 12 items per order. Two offline
increments from 10 to 12 give a merged quantity of 14. Each original
edit was legal. The merged row fails `CHECK (qty <= 12)`. A normal
`UPDATE` cannot see it and an `INSERT` targeting its hidden declared key
is blocked. Use the `RowId` from the diagnostic after confirming the fix.

```rust
async fn cap_quantity(db: &mut Database, row: &RowId) -> Result<()> {
    db.repair(row, &[("qty", Value::Integer(12))]).await?;
    Ok(())
}
```

The same applies to a row that SQLite fails to evaluate. Suppose an index
uses `json_extract(body, '$.kind')` on a `Merge::Text` column. Two valid
JSON edits can merge into text that is not JSON. Likewise two devices can
each write 2.5 MB to different columns of one row, above the 4 MiB limit
together. Only that row is hidden, and `values` holds its exact content.
Prefer separate columns or a register for JSON that the schema evaluates.

Supply the non-key columns that need fixing together. Each retains its
configured merge rule. SQLite converts a value to the declared type of its
column, as in an `UPDATE`. The integer 10 becomes `10.0` in a `REAL` column.
The same applies to `db.resolve`. The repair must make the row visible. For a
`UNIQUE` collision, correcting the other row may be enough. For a foreign
key, restore the missing parent. The projection rechecks candidate rows
deterministically as the data changes.

In Drive, select **Conflicts → Repair row**, change the offending values
and choose **Save repair**. The
[editor](../../drive/src/database/ConflictEditor.svelte) offers non-key
columns. Enter an in-range integer for an overflowing
counter. A failed repair leaves the row available for another attempt.

`db.discard(&row).await?` explicitly removes the current row, even if
hidden. Independent inserts claiming that key survive. For keyless
tables use the exact display alias
from the current diagnostic. Repair and discard bypass application
triggers. Use SQL `DELETE` for ordinary edits requiring triggers or
foreign-key actions.

### Distinguish skipped transactions from conflicts

An authenticated transaction with a wrong schema, missing dependency,
invalid format or unusable text update can be skipped in its entirety.
Later independent changes can still apply. Inspect `db.rejected()` and
`change.reason.message()`. While retained, `db.rejected_data(change).await?`
or **Conflicts → Export change** recovers the original plaintext payload
(normally CBOR). Treat it as untrusted data and never execute it as SQL.
Transport, storage and verification failures surface as SDK errors.

Running out of memory while replaying a change is a local failure.
The reader keeps its last verified rows and position. The transaction
stays in the log and does not appear in `rejected()`. Free memory and call
`refresh()` again to retry the same change.

## 5. Recover a change that lost to a delete

Suppose the desktop deleted a track and the phone edited its notes while
offline. The server accepted the delete first. The phone's edit arrived
later and referred to the deleted row. It can be valid yet have no effect
on the merged database. To recover the notes, compare two read-only views
at the phone's transaction.

```rust
async fn compare_notes(db: &Database, seq: u64, id: &str) -> Result<(Query, Query)> {
    let sql = "SELECT notes FROM tracks WHERE id = ?1";
    let merged = db.at(seq).await?.query(sql, params![id])?;
    let phone = db.as_written(seq).await?.query(sql, params![id])?;
    Ok((merged, phone))
}
```

- **Find the edit.** After refresh, `db.history(None, 16).await?` returns
  verified events newest first. Request older pages with
  `db.history(Some(last.seq), 16).await?`. The cursor is exclusive, page
  sizes are 1–64, and gaps are normal in a shared space log. Each `Change`
  identifies the signer, sequence, sharing period and logical byte count.
  Check its optional operation counts and rejection reason. `history_len()`
  includes skipped events and repeated seeds and excludes queued writes.
- **Merged** uses `at(seq)` to replay accessible verified events through
  a space position. Here the query returns no row.
- **As written** uses `as_written(seq)` for one verified database event.
  It reconstructs the writer's declared verified prefix, the exact ordered
  local edits the writer saw and the selected edit. A seed returns its own
  rows. Here the query returns the phone's notes, excluding the unseen
  desktop delete. This is recovery context supplied by the writer. Use
  `at` to inspect merged history.
- **Recover deliberately.** `Change::authored` indicates that reconstruction
  may be possible. Missing context or a discarded prerequisite can produce
  `Error::UnavailableBasis`. Handle unavailable events and decoding errors.
  A `Historical` view supports `query`, `rows`, `through`, `conflicts`,
  `rejected` and `export_sqlite`. Neither view modifies the live data.
  Restoring a deleted track requires a deliberate new insert.

In Drive, open [History](../../drive/src/database/Timeline.svelte), pick a
change and switch between **Merged** and **As written**. Use **Run query**
or **Export this copy**. Both results can contain private data deleted from
the current database.

## 6. Share schemas and current rows separately

Applications shipping a fixed schema can omit discovery. For an interactive
tool, `db.publish_schema().await?` shares the name, DDL and merge rules in
the space's encrypted catalogue. `Database::catalogue(space).await?` lists
accessible descriptors without executing SQL. `Database::current_catalogue`
limits the list to the current sharing period. `db.listed().await?`
checks for this exact schema there. Drive publishes approved schemas on
creation, import and migration.

Treat discovered DDL as untrusted until reviewed. A trigger can change
the meaning of future writes. Compare with the application's own schema
or present the SQL and rules for approval as in
[Setup](../../drive/src/database/Setup.svelte). Concurrent offline proposals
can advertise different definitions under one name and version. Check
the fingerprint before opening either.

### When a member joins without history

The adapter stores encrypted logical changes in [versioned streams](streams.md).
A history-free grant starts a new sharing period. New members cannot read
earlier events or catalogue entries. People with the earlier keys can
still read retained history, including on a newly enrolled device.
`db.history_floor()` is the last space position before the latest such grant.
`db.history_generation()` identifies the grant's epoch. Both start at zero.
Two grants can have the same floor, so compare generations too.

1. **Refresh and check access.** A new reader may see an empty database.
   `may_await_publication()` is a hint to check with an existing editor
   before seeding. An editor with an earlier copy sees
   `needs_publication() == true`. Writes to that copy return
   `Error::NewMembers`. `newer_copies()` counts later populated periods
   waiting to be reconciled.
2. **Check pending and blocked writes.** The adapter guards changes and
   catalogue writes against a new grant. A queued write from the old period
   can be blocked with `history_changed`. Retrying cannot publish it.
   [Recover private drafts](#recover-private-drafts-on-the-writing-device)
   before discarding anything. Catalogue writes belong to a separate
   stream and can be recovered through **Sync details** or
   `Sync::export_pending_files`.
3. **Review what would become visible.** Check skipped events, hidden rows
   and displayed winners. Export an earlier copy if needed. After pending
   changes settle, `db.publish_current().await?` shares the visible SQL
   values with all current members. It leaves deleted rows, suppressed
   alternatives, earlier text operations and old `AUTOINCREMENT` sequence
   records in the older history. Review each earlier copy separately if
   several grants occurred. Publication joins any existing newer data,
   which can create conflicts.
4. **Opt into discovery separately.** In Rust, call `publish_schema`
   if the schema should be listed. In Drive,
   **Share current rows → Confirm sharing** shares rows and schema.
   **Publish schema** lists an unlisted current schema. Use
   **Schema → Export earlier copy** to save an accessible earlier state.

### Recover private drafts on the writing device

A phone editing offline may miss a grant without history. When the phone
reconnects, an earlier member may already have published the current
rows. The phone's withheld edits stay in its durable outbox across
restarts. They are excluded from live queries, verified history and
`publish_current`. Other devices and newly invited members cannot see
these drafts.

After refresh, the `blocked` field of `Status` (`db.status().blocked`)
counts withheld edits for this database version. `db.blocked()` lists
`BlockedEntry` records in queue order. Use `device` and `id` to identify
a draft across refreshes. Its `intent` addresses the local outbox. It
has no verified log sequence to pass to `at` or `as_written`.

```rust
use fsync_sqlite::BlockedEntry;

enum PrivateCopy {
    Sqlite(Vec<u8>),
    RawChange(Vec<u8>),
}

async fn recover_draft(db: &Database, draft: &BlockedEntry) -> Result<PrivateCopy> {
    match db.as_drafted(draft).await {
        Ok(view) => Ok(PrivateCopy::Sqlite(view.export_sqlite()?)),
        Err(Error::UnavailableBasis) => Ok(PrivateCopy::RawChange(
            db.blocked_data(draft).await?
        )),
        Err(error) => Err(error),
    }
}
```

`as_drafted` reconstructs a read-only `Historical` view in the original
sharing period. It uses the writer's verified starting point and the
specific earlier edits the draft depends on, including earlier withheld
drafts. Inspect it with `query` or export the visible rows. Its `through()`
is the verified starting position, zero for a standalone seed.

**Save dependent drafts before discarding any of them.** If a prerequisite
is gone, `as_drafted` can return `Error::UnavailableBasis`. While the
selected draft remains, `blocked_data` can still return that one original
CBOR change. Save it with a `.cbor` extension. If a draft is no longer
listed after refresh, both methods return `Error::Stale`. Both export
formats contain unencrypted private data.

In Drive, choose **Review drafts** or open **Conflicts → Private drafts**.
The [panel](../../drive/src/database/PrivateDrafts.svelte) lists up to 64
recent drafts, newest first. Select a saved edit and choose **Inspect
private draft → Run draft query**, **Export draft SQLite** or **Export
raw change**. Older drafts are in **Sync details**. Inspection and export
leave the outbox unchanged. Review the recovered data before deliberately
reapplying any part as a new edit visible to current members. To discard a
saved draft, use **Sync details** or `space.cancel_pending(draft.intent).await?`
on the originating space, then refresh.

### Privacy and expiry

The server handles encrypted events and can observe metadata such as
membership, timing and ciphertext sizes. Keep host keys, local storage,
queries, logs, drafts and exports private. A SQLite export is plaintext.
[Service account grants](machines.md#scope-and-lifetime) expire on the
server clock. Deletion, revocation and expiry cannot recall previously
received data. If rows should expire, implement that policy in the app.
A SQL deletion removes the visible row but older history can retain it.

A checkpoint can retain database events after raw space log pruning.
Do not rely on pruning for erasure or on indefinite access to old events.
History requires retained data and authorization. Do not apply generic
stream compaction to a SQLite stream. SQLite replay expects the original
transactions and rejects entries with a nonzero compaction boundary.

## 7. Migrate to a new schema version

Coordinate a pause in old-version writes, sync all devices and review
conflicts before copying. Prepare a higher version locally. This example
adds a table for favorite tracks and preselects songs with ten plays.

```rust
fn preview_favorites(db: &Database) -> Result<fsync_sqlite::Migration> {
    let mut target = tracks_schema().version(2);
    target.ddl.push_str(
        "CREATE TABLE favorites (
            track_id TEXT PRIMARY KEY REFERENCES tracks(id)
        ) STRICT;"
    );
    let plan = db.prepare_migration(target, "
        INSERT INTO tracks(id, title, plays, tags, notes)
            SELECT id, title, plays, tags, notes FROM previous.tracks;
        INSERT INTO favorites(track_id) SELECT id FROM tracks WHERE plays >= 10;
    ")?;
    let _preview = plan.query("SELECT count(*) FROM favorites", [])?;
    Ok(plan)
}
```

`previous` contains a read-only copy of the source's visible data.
Target triggers are disabled for the copy. Foreign keys are checked at
the end. Inspect the frozen result using `schema()`, `tables()`, `rows()`,
`bytes()` and `query()`. Bind a confirmation to `token()` if approval
passes through a UI. Drop the plan to cancel with no sync write.

`plan.commit().await?` persists that exact copy as one
initial transaction and returns the new handle. It can resume the same
migration. A different, already initialized target raises
`Error::AlreadyInitialized`. A new target whose triggers cannot run is
refused. Call `plan.check().await?` to find out before asking for approval.
A version that an earlier client already saved can still be resumed. Use
`db.migrate(target, script).await?` for a one-step copy. Publish the new
schema if appropriate. In Drive, use
[Schema → New schema version](../../drive/src/database/Migration.svelte),
then **Check new schema → Preview migration → Save version**.

Earlier versions remain independently writable by authorized apps. A late
edit there will not flow into the new version. Coordinate adoption across
all writers and check for stragglers. Keep the earlier version for history.
`db.export_sqlite()?` saves a standalone file with the schema and visible
data. It leaves out merge policies, alternative values and sync history.

## 8. Budget for the device

Check the following [limits](../../crates/fsync-sqlite/src/sql.rs)
before committing to an import or schema change.

| Resource | Limit |
| --- | --- |
| Standalone SQLite import | 32 MiB |
| Serialized logical event, including a seed, migration or publication | 64 MiB before encryption. Large entries use an encrypted chunked object. |
| Schema | 256 KiB DDL, 1–256 base tables, up to 4,096 rules |
| SQLite | 32,768 main database pages (128 MiB) for local SQL, 4 MiB length limit for a value or encoded row, 512 columns |
| Statement | 512 KiB SQL, up to 4,096 parameter positions |
| Query result | 10,000 rows and an 8 MiB result budget. Page with a stable order and `LIMIT`. Drive displays up to 250 rows and previews up to 256 bytes of a BLOB. |
| Collaborative text cell | 512 KiB visible text, 512 KiB update, 4,000,000-byte document snapshot, 4,096 editing sessions over its lifetime. Each opened `Database` that edits the cell adds one. A refresh or replay keeps it, unless a write was cancelled or its outcome is unknown. |

Use schema definitions for DDL. Application SQL runs with an authorizer
and execution budget. Transaction control, arbitrary `ATTACH`, extensions,
virtual tables, most pragmas and schema changes during edits are restricted.
Test the actual queries, views and triggers your app uses.

Bulk inserts on several devices can each fit the page limit and exceed it
together. The merged database still opens, if the device has the memory.
Its rows remain editable, but SQL cannot grow it until enough is deleted.

Size for the in-memory projection, merge state and temporary copies as
well as the database file. Eligible writes on larger simple tables track
touched keys. Other writes may scan all rows and rebuild the projection.
Schemas with triggers, or with foreign key actions that can lead back to
the same table such as a tree with `ON DELETE CASCADE`, always do so.
Opening from scratch and recovering historical views can replay substantial
history. Benchmark realistic devices and workloads, especially on
[WebAssembly](portability.md). Large media are usually better stored as
[separate objects](streams.md#immutable-blob-catalogue).

Run the [benchmark](../../crates/fsync-e2e/examples/sqlite_bench.rs),
[client/server tests](../../crates/fsync-e2e/tests/e2e/sqlite.rs) and
[Drive tests](../../drive/tests/sqlite.spec.ts) from the workspace root.

```sh
cargo run --quiet --locked --release -p fsync-e2e --example sqlite_bench
cargo test --locked -p fsync-sqlite
cargo test --locked -p fsync-e2e --test e2e -- sqlite::
./drive.sh test sqlite.spec.ts
```

The Drive test command builds the app and runs the WebAssembly suite
before Playwright. Use `./drive.sh test-wasm` for just the WebAssembly
suite.
