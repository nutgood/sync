//! Run with cargo run -p fsync-e2e --example sqlite
//! Add -- --export library.sqlite to keep the final plaintext SQLite image.

use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::time::Duration;

use fsync_client::{AccountStatus, DeviceId, KeyChoice};
use fsync_e2e::{DeviceOpts, TestDevice, TestEnv, calls, run_local};
use fsync_sqlite::{Conflict, Database, Merge, Schema, Value, params};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

const USAGE: &str = "sqlite [--export NEW_FILE.sqlite]";
const LIBRARY: &str = "listening-room";
const ALBUM: &str = "jetty-01";

// Ship this schema and its merge rules with the app on every device.
// Ordinary columns such as title retain concurrent choices as registers.
fn schema() -> Schema {
    Schema::new(
        "CREATE TABLE albums (
            id TEXT PRIMARY KEY, artist TEXT NOT NULL, title TEXT NOT NULL
        ) STRICT;
        CREATE TABLE tracks (
            album_id TEXT NOT NULL REFERENCES albums(id) ON DELETE CASCADE,
            track_no INTEGER NOT NULL CHECK (track_no > 0),
            title TEXT NOT NULL,
            plays INTEGER NOT NULL CHECK (plays >= 0),
            tags TEXT NOT NULL,
            notes TEXT NOT NULL,
            PRIMARY KEY (album_id, track_no)
        ) STRICT, WITHOUT ROWID;
        CREATE VIEW rotation AS
            SELECT a.artist, a.title AS album, t.title AS track, t.plays, t.tags, t.notes
            FROM albums a JOIN tracks t ON a.id = t.album_id;",
    )
    .column("tracks", "plays", Merge::Counter)
    .column("tracks", "tags", Merge::Set)
    .column("tracks", "notes", Merge::Text)
}

const SEED: &str = r#"
    INSERT INTO albums VALUES
        ('jetty-01', 'Nora Vale', 'Along the Jetty'),
        ('mesa-02', 'Mira North', 'Red Mesa');
    INSERT INTO tracks VALUES
        ('jetty-01', 1, 'Low Water', 8, '["folk","new"]', 'Waves on tape.'),
        ('jetty-01', 2, 'Lighthouse', 5, '["folk"]', ''),
        ('mesa-02', 1, 'First Light', 11, '["ambient"]', ''),
        ('mesa-02', 2, 'Dune Road', 3, '["ambient"]', '');
"#;
const CHART: &str = "SELECT * FROM rotation ORDER BY plays DESC, artist, album, track";

fn main() -> Result<()> {
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    let export = match args.as_slice() {
        [] => None,
        [flag, path] if flag == "--export" => Some(Path::new(path)),
        [flag] if flag == "--help" => {
            println!("{USAGE}\nExport writes a plaintext copy of the visible rows and schema.");
            return Ok(());
        }
        _ => return Err(USAGE.into()),
    };
    let mut result = Ok(());
    run_local(async { result = demo(export).await });
    result
}

// No background loop. Explicit flushes make the disconnected intervals clear.
fn manual() -> DeviceOpts {
    DeviceOpts {
        run: false,
        ..DeviceOpts::http_only()
    }
}

fn author(device: &TestDevice) -> DeviceId {
    let AccountStatus::Ready { device_id, .. } = device.sync.account_status() else {
        panic!("Device enrollment did not finish");
    };
    device_id
}

fn selected(db: &Database) -> Result<Vec<Value>> {
    let mut result = db.query(
        "SELECT title, plays, tags, notes FROM tracks WHERE album_id = ? AND track_no = ?",
        params![ALBUM, 1],
    )?;
    result
        .rows
        .pop()
        .ok_or_else(|| "Selected track missing".into())
}

fn show(label: &str, row: &[Value]) -> Result<()> {
    let [
        Value::Text(title),
        Value::Integer(plays),
        Value::Text(tags),
        Value::Text(_),
    ] = row
    else {
        return Err("Unexpected track columns".into());
    };
    println!("  {label:<9} {title:<24} {plays:>2} plays   {tags}");
    Ok(())
}

async fn demo(export: Option<&Path>) -> Result<()> {
    println!("Sync   /   Listening room   /   SQLite\n");
    let env = TestEnv::default_env().await;
    let desk = env
        .account(&env.person("library@example.org"), "Desk", manual())
        .await;
    let space = desk.sync.space("music").await?;
    let mut desk_db = Database::open(&space, LIBRARY, schema()).await?;
    desk_db.initialize(SEED).await?;
    desk.flush().await;
    let original = desk_db.refresh().await?;
    let phone = env
        .second_device(&desk, "Phone", manual(), KeyChoice::Primary)
        .await;
    let remote = phone.sync.space_by_id(space.id()).await?;
    phone.flush().await;
    let mut phone_db = Database::open(&remote, LIBRARY, schema()).await?;
    assert!(author(&desk) != author(&phone));
    assert_eq!(original.rows, 6);
    let first_chart = desk_db.query(CHART, [])?;
    assert_eq!(first_chart, phone_db.query(CHART, [])?);
    println!("1  Two enrolled devices share a library on a temporary loopback server.");
    show("Both", &selected(&desk_db)?)?;

    // Both devices start from the same row. Each statement is an atomic,
    // durable local transaction even while every network request is blocked.
    desk.net.set_offline(true);
    phone.net.set_offline(true);
    desk_db
        .execute(
            r#"UPDATE tracks SET title = ?, plays = plays + 2, tags = '["folk","live"]',
                             notes = 'Dawn. ' || notes WHERE album_id = ? AND track_no = 1"#,
            ["Low Water (live)", ALBUM],
        )
        .await?;
    phone_db
        .execute(
            r#"UPDATE tracks SET title = ?, plays = plays + 3, tags = '["coast","folk","new"]',
                             notes = notes || ' Take 2.' WHERE album_id = ? AND track_no = 1"#,
            ["Low Water (edit)", ALBUM],
        )
        .await?;
    assert_eq!(
        (desk_db.status().pending, phone_db.status().pending),
        (1, 1)
    );
    println!("\n2  Both devices go offline and edit the same track.");
    show("Desk", &selected(&desk_db)?)?;
    let phone_edit = selected(&phone_db)?;
    show("Phone", &phone_edit)?;

    drop((phone_db, remote));
    let phone = phone.restart(&env).await;
    assert!(phone.net.is_offline());
    let remote = phone.sync.space_by_id(space.id()).await?;
    let mut phone_db = Database::open(&remote, LIBRARY, schema()).await?;
    assert_eq!(selected(&phone_db)?, phone_edit);
    assert_eq!(phone_db.status().pending, 1);
    println!("  Phone restarted offline and recovered its pending edit.");

    phone.net.set_offline(false);
    phone.flush().await;
    desk.net.set_offline(false);
    desk.flush().await;
    phone.flush().await;
    desk_db.refresh().await?;
    phone_db.refresh().await?;
    assert_eq!(desk_db.query(CHART, [])?, phone_db.query(CHART, [])?);
    assert_eq!(desk_db.conflicts(), phone_db.conflicts());
    let merged = selected(&desk_db)?;
    let [_, Value::Integer(13), Value::Text(tags), Value::Text(notes)] = merged.as_slice() else {
        return Err("Play counts did not add up".into());
    };
    assert_eq!(tags, r#"["coast","folk","live"]"#);
    assert_eq!(notes, "Dawn. Waves on tape. Take 2.");
    println!("\n3  Reconnected. Both devices agree on 13 plays and {tags}.");
    println!("  Notes     {notes}");

    // Use the observed row and alternatives. The displayed winner alone
    // cannot tell the app whether another device proposed a different title.
    let [
        Conflict::Cell {
            row,
            column,
            alternatives,
        },
    ] = desk_db.conflicts()
    else {
        return Err("Expected one unresolved title".into());
    };
    assert_eq!(column, "title");
    assert_eq!(alternatives.len(), 2);
    for (device, expected) in [(&desk, "Low Water (live)"), (&phone, "Low Water (edit)")] {
        assert!(
            alternatives
                .iter()
                .any(|(rev, value)| rev.device() == author(device)
                    && value == &Value::Text(expected.into()))
        );
    }
    println!("  Title     Two conflicting names. The app saves one title for both versions.");
    let final_title = Value::Text("Low Water (harbor take)".into());
    let key = row.clone();
    desk_db.resolve(&key, "title", final_title.clone()).await?;
    desk.flush().await;
    phone.flush().await;
    desk_db.refresh().await?;
    phone_db.refresh().await?;
    let chart = desk_db.query(CHART, [])?;
    assert_eq!(chart, phone_db.query(CHART, [])?);
    assert!(desk_db.conflicts().is_empty() && phone_db.conflicts().is_empty());
    assert_eq!(selected(&phone_db)?[0], final_title);
    show("Resolved", &selected(&phone_db)?)?;

    // Advance only the test clock. A newly enrolled device has no local
    // cache and must bootstrap after the original log prefix was pruned.
    let checkpoint = space.checkpoint_now().await?;
    env.advance(Duration::from_secs(91 * 86_400));
    env.server.run_maintenance_once().await;
    env.server.run_maintenance_once().await;
    desk.flush().await;
    let fresh = env
        .second_device(&desk, "Tablet", manual(), KeyChoice::Primary)
        .await;
    let library = fresh.sync.space_by_id(space.id()).await?;
    fresh.flush().await;
    let tablet_db = Database::open(&library, LIBRARY, schema()).await?;
    assert!(fresh.net.count(calls::CHECKPOINTS) > 0);
    assert_eq!(library.log().read(0, 1).await?.base, checkpoint.seq);
    let tablet_chart = tablet_db.query(CHART, [])?;
    assert_eq!(tablet_chart, chart);
    let before_edits = tablet_db.at(original.through).await?;
    assert_eq!(before_edits.query(CHART, [])?, first_chart);
    let status = tablet_db.status();
    assert_eq!(
        (
            status.transactions,
            status.pending,
            status.rejected,
            status.conflicts
        ),
        (4, 0, 0, 0)
    );
    println!("\n4  A new tablet rebuilt the same chart from a checkpoint.");
    println!("  {:<15} {:<20} {:<26} Plays", "Artist", "Album", "Track");
    for row in &tablet_chart.rows {
        let [
            Value::Text(artist),
            Value::Text(album),
            Value::Text(title),
            Value::Integer(plays),
            ..,
        ] = row.as_slice()
        else {
            return Err("Unexpected chart columns".into());
        };
        println!("  {artist:<15} {album:<20} {title:<26} {plays:>5}");
    }

    let bytes = tablet_db.export_sqlite()?;
    assert_eq!(Schema::from_sqlite(&bytes)?.inspect()?.len(), 2);
    println!(
        "\n5  Exported {} bytes of plaintext SQLite. All four changes verified.",
        bytes.len()
    );
    if let Some(path) = export {
        File::create_new(path)?.write_all(&bytes)?;
        println!("  Saved the new file. Open the rotation view in any SQLite client.");
    } else {
        println!("  Add --export library.sqlite to keep a copy.");
    }
    Ok(())
}
