//! A small development measurement. Run with
//! cargo run --release -p fsync-e2e --example sqlite_bench

use std::cell::Cell;
use std::rc::Rc;
use std::time::Instant;

use fsync_e2e::{DeviceOpts, Matcher, TestEnv, calls, run_local};
use fsync_sqlite::{Database, Merge, Result, Schema, Value};

fn main() {
    run_local(async {
        measure(&[100, 1_000, 10_000])
            .await
            .expect("SQLite benchmark failed");
    });
}

#[test]
fn counts_the_upload_of_one_edit() {
    run_local(async {
        // The seed carries 100 rows. The edit carries one, whichever call sends it.
        let uploads = measure(&[100]).await.unwrap();
        assert_eq!(uploads.len(), 1);
        let (seed, edit) = uploads[0];
        assert!((1_000..seed).contains(&edit), "{seed} {edit}");
    });
}

fn schema() -> Schema {
    Schema::new(
        "CREATE TABLE tracks(
            id TEXT PRIMARY KEY, album TEXT NOT NULL, title TEXT NOT NULL,
            length_ms INTEGER NOT NULL, plays INTEGER NOT NULL
        ) STRICT, WITHOUT ROWID;
        CREATE INDEX by_album ON tracks(album, title);",
    )
    .column("tracks", "plays", Merge::Counter)
}

// Generate rows inside SQLite. Even the largest sample is one small SQL
// statement and a single logical baseline, not 10,000 network round trips.
fn seed(rows: usize) -> String {
    format!(
        "WITH RECURSIVE ids(i) AS (
           VALUES(1) UNION ALL SELECT i+1 FROM ids WHERE i < {rows}
         )
         INSERT INTO tracks
         SELECT printf('track-%05d', i), printf('album-%04d', (i-1)/10),
                printf('Song %05d', i), 128000 + (i*997) % 192000, 0
         FROM ids"
    )
}

/// Prints one line per size and returns the uploaded seed and edit bytes.
async fn measure(sizes: &[usize]) -> Result<Vec<(usize, usize)>> {
    let env = TestEnv::default_env().await;
    let host = env
        .account(
            &env.person("music@example.org"),
            "Player",
            DeviceOpts {
                run: false,
                ..DeviceOpts::http_only()
            },
        )
        .await;

    // Count only request bodies carrying the signed change and its optional
    // encrypted objects. A small change uses one commit call, a large one the
    // staged calls. Hooks never store a body or alter the request.
    let sent = Rc::new(Cell::new(0_usize));
    for call in [
        calls::COMMIT,
        calls::LOG_APPEND,
        calls::CHUNKS_PUT,
        calls::EDGES,
    ] {
        let counter = Rc::clone(&sent);
        host.net.on_request(Matcher::call(call), move |req| {
            counter.set(counter.get() + req.body.len());
            None
        });
    }

    println!("Sync   /   SQLite   /   Local timings and upload sizes");
    println!("One sample per size. Local timers exclude the server flush.\n");
    println!(
        "{:>8} {:>11} {:>11} {:>11} {:>13} {:>11} {:>13}",
        "Tracks", "Seed ms", "Edit ms", "Replay ms", "Seed B", "Edit B", "SQLite B"
    );
    let mut uploads = Vec::new();
    for &n in sizes {
        let space = host.sync.space(&format!("library-{n}")).await?;
        host.flush().await;
        let mut db = Database::open(&space, "music", schema()).await?;
        let sql = seed(n);

        sent.set(0);
        let start = Instant::now();
        db.initialize(&sql).await?;
        let seed_ms = start.elapsed().as_secs_f64() * 1_000.0;
        assert_eq!(db.status().rows, n);
        host.flush().await;
        let seed_bytes = sent.replace(0);
        assert_eq!(db.refresh().await?.pending, 0);

        let start = Instant::now();
        db.execute(
            "UPDATE tracks SET plays = plays + 1 WHERE id = ?",
            ["track-00042"],
        )
        .await?;
        let edit_ms = start.elapsed().as_secs_f64() * 1_000.0;
        assert_eq!(db.status().pending, 1);
        host.flush().await;
        let edit_bytes = sent.replace(0);
        assert!(seed_bytes > 0 && edit_bytes > 0);
        uploads.push((seed_bytes, edit_bytes));
        assert_eq!(db.refresh().await?.pending, 0);
        drop(db);

        // This is full local replay into a new SQLite handle. Space metadata
        // and ciphertext are already available on this device.
        host.net.set_offline(true);
        let layout = schema();
        let start = Instant::now();
        let replayed = Database::open(&space, "music", layout).await?;
        let replay_ms = start.elapsed().as_secs_f64() * 1_000.0;
        host.net.set_offline(false);
        let status = replayed.status();
        assert_eq!(
            (
                status.rows,
                status.transactions,
                status.conflicts,
                status.rejected
            ),
            (n, 2, 0, 0)
        );
        assert_eq!(
            replayed.query("SELECT sum(plays) FROM tracks", [])?.rows,
            [[Value::Integer(1)]]
        );
        let exported = replayed.export_sqlite()?.len();
        println!(
            "{n:>8} {seed_ms:>11.2} {edit_ms:>11.2} {replay_ms:>11.2} {seed_bytes:>13} {edit_bytes:>11} {exported:>13}"
        );
    }
    println!(
        "\nSeed B and Edit B count commit, log, chunk and edge request bodies. SQLite B is a plaintext export."
    );
    Ok(uploads)
}
