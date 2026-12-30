//! Run with cargo run --locked -p fsync-e2e --example albums
//! Append -- --csv views.csv to save the verified projections to a new file.
//! The server, four accounts, independent local databases and mailbox are disposable.

use fsync_client::{
    Delivery, Role, ShareOptions, SpaceId,
    references::{Access, Approval, Endpoint, Library, Policy, ReadState, Scope, Sharing},
};
use fsync_e2e::{DeviceOpts, TestDevice, TestEnv, run_local};
use fsync_server::{Config, testing::TestOptions};
use fsync_sqlite::{
    Value,
    references::{Binding, Connection, Operation, Plan, SCHEMA, Tables},
};
use std::{fs::File, io::Write, time::Duration};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn main() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    match args.as_slice() {
        [] => run().map(drop),
        [flag, path] if flag == "--csv" => {
            let csv = run()?;
            File::create_new(path)?.write_all(csv.as_bytes())?;
            Ok(())
        }
        _ => Err("Usage: albums [--csv <new-file>]".into()),
    }
}

fn run() -> Result<String> {
    let mut outcome = None;
    run_local(async { outcome = Some(demo().await) });
    outcome.expect("demo completed")
}

async fn account(env: &TestEnv, name: &str) -> TestDevice {
    let person = env.person(&format!("{name}@example.org"));
    env.account(&person, name, DeviceOpts::default()).await
}

// Album readers belong to an audience space. None joins the source library.
async fn audience(owner: &TestDevice, name: &str, readers: &[&TestDevice]) -> Result<SpaceId> {
    let space = owner.sync.space(name).await?;
    owner.flush().await;
    for reader in readers {
        let invitation = space
            .share(
                "/",
                ShareOptions {
                    to_email: reader.person.email.clone(),
                    role: Role::Reader,
                    delivery: Delivery::SelfDelivered,
                    with_history: true,
                    expires_in_ms: None,
                },
            )
            .await?;
        let joined = reader.sync.accept_invite(&invitation.link, None).await?;
        assert_eq!(joined, space.id());
        reader.flush().await;
    }
    Ok(space.id())
}

struct Reader {
    library: Library,
    db: Binding,
    views: Vec<String>,
}

impl Reader {
    fn open(
        device: &TestDevice,
        scope: Scope,
        policy: &Policy,
        albums: &[SpaceId],
    ) -> Result<Self> {
        let library = device.sync.reference_library(scope)?;
        let conn = Connection::open_in_memory()?;
        conn.execute_batch(SCHEMA)?;
        let db = Binding::reader(conn, &library, policy, Tables::default(), albums)?;
        Ok(Self {
            library,
            db,
            views: Vec::new(),
        })
    }

    async fn check(&mut self, name: &str, title: &str, captions: &[&str]) -> Result<()> {
        // Leave room for a batch of new links and their proofs. Keep
        // polling a replacement until the verified rows are available.
        for _ in 0..32 {
            if self.db.follow(&self.library, 1_048_576).await?.complete {
                let status = self.db.status()?;
                assert!(status.ready);
                assert_eq!(
                    status.pending, 0,
                    "a local removal must never be sent to the owner"
                );
                let rows = self.db.query("SELECT title FROM assets", [])?.rows;
                // The private column stays outside every reader's schema,
                // including after a checkpoint and replacement of the view.
                assert!(self.db.query("SELECT note FROM assets", []).is_err());
                let labels = self
                    .db
                    .query("SELECT caption FROM album_assets ORDER BY caption", [])?
                    .rows;
                if captions.is_empty() {
                    assert!(rows.is_empty() && labels.is_empty());
                    println!("  {name:<7} No access");
                } else {
                    assert_eq!(rows, [vec![Value::Text(title.into())]]);
                    let expected: Vec<_> = captions
                        .iter()
                        .map(|s| vec![Value::Text((*s).into())])
                        .collect();
                    assert_eq!(labels, expected);
                    println!("  {name:<7} {title:<15} {}", captions.join("  /  "));
                }
                self.views.push(visible_row(&self.db, name)?);
                return Ok(());
            }
        }
        Err("The album view did not converge".into())
    }
}

// Capture the actual projection. A reader can still see an album after
// the owner removes its last photo. These fixture strings have no CSV
// delimiters. Reject any unexpected value before writing the report.
fn visible_row(db: &Binding, reader: &str) -> Result<String> {
    let result = db.query(
        "SELECT (SELECT title FROM assets),
                EXISTS(SELECT 1 FROM albums WHERE name='Family'),
                (SELECT caption FROM albums a JOIN album_assets l
                   ON a.id=l.album_id WHERE name='Family'),
                EXISTS(SELECT 1 FROM albums WHERE name='Vacation'),
                (SELECT caption FROM albums a JOIN album_assets l
                   ON a.id=l.album_id WHERE name='Vacation')",
        [],
    )?;
    let mut row = reader.to_owned();
    for field in &result.rows[0] {
        row.push(',');
        match field {
            Value::Text(s) if !s.contains([',', '"', '\r', '\n']) => row.push_str(s),
            Value::Integer(0) => row.push('0'),
            Value::Integer(1) => row.push('1'),
            Value::Null => (),
            _ => return Err("Unexpected value in the album fixture".into()),
        }
    }
    Ok(row)
}

async fn publish(db: &mut Binding, library: &mut Library, operations: usize) -> Result<()> {
    let batch = db.flush(library, 32).await?;
    assert_eq!(batch.accepted, operations);
    assert_eq!(
        (batch.pending, batch.conflicts, batch.deliveries),
        (0, 0, 0)
    );
    library.checkpoint().await?;
    Ok(())
}

async fn owner_copy(library: &Library, object: &Endpoint) -> Result<Vec<u8>> {
    let revision = library.revision(object)?;
    match library.read(object, revision, None).await? {
        ReadState::Available(row) => Ok(row.metadata),
        ReadState::Preparing => Err("Owner copy is still preparing".into()),
    }
}

async fn demo() -> Result<String> {
    let env = TestEnv::start(TestOptions {
        config: Some(Config {
            shared_refs: true,
            shared_ref_grants: true,
            ..Default::default()
        }),
        ..Default::default()
    })
    .await;
    let owner = account(&env, "owner").await;
    let alice = account(&env, "alice").await;
    let bob = account(&env, "bob").await;
    let charlie = account(&env, "charlie").await;
    // These test identities must be old enough for self-delivered invitations.
    env.advance(Duration::from_secs(31 * 86_400));
    let family = audience(&owner, "Family", &[&alice, &bob]).await?;
    let vacation = audience(&owner, "Vacation", &[&alice, &charlie]).await?;

    // The app owns these keys, rows and private columns. "revision" here is
    // an application version tag. No photo bytes go into either join row.
    let dir = tempfile::tempdir()?;
    let file = dir.path().join("library.sqlite");
    let conn = Connection::open(&file)?;
    conn.execute_batch(SCHEMA)?;
    conn.execute_batch(
        "
        ALTER TABLE assets ADD COLUMN note TEXT;
        INSERT INTO assets VALUES (x'42','Snow',x'01','Owner only');
        INSERT INTO albums VALUES (x'01','Family'), (x'02','Vacation');
        INSERT INTO album_assets VALUES
            (x'01',x'42',1,'At home'), (x'02',x'42',2,'Ski trip');
    ",
    )?;
    let plan = Plan::inspect(
        &conn,
        Tables::default(),
        Access::ReadCurrent,
        [(vec![1], family), (vec![2], vacation)].into(),
    )?;
    let rows = plan.counts();
    assert_eq!((rows.assets, rows.albums, rows.links), (1, 2, 2));
    println!("The owner approves one object and two disclosed album links.");
    println!("The server can see the overlap. Titles and captions are encrypted.");
    // In a real app the owner reviews this exact plan and the membership
    // rule before signing. The test fixture explicitly approves the two IDs.
    let source = owner.sync.space("Private library").await?;
    let mut library = owner
        .sync
        .create_reference_library(
            &source,
            Approval {
                migration: plan.digest(),
                confidentiality: source.confidentiality()?,
                retention_ms: 86_400_000,
            },
        )
        .await?;
    let policy = library
        .declare(Sharing::CurrentAndFutureMembers, vec![])
        .await?;
    let scope = library.scope();
    let mut db = Binding::publisher(conn, &library, policy, plan)?;
    publish(&mut db, &mut library, 5).await?;
    let photo = db.object(&[0x42])?;
    let declared = library.policy(policy).ok_or("Missing policy")?;
    let mut a = Reader::open(&alice, scope, declared, &[family, vacation])?;
    let mut b = Reader::open(&bob, scope, declared, &[family])?;
    let mut c = Reader::open(&charlie, scope, declared, &[vacation])?;

    println!("\n1  One photo in two albums");
    a.check("Alice", "Snow", &["At home", "Ski trip"]).await?;
    b.check("Bob", "Snow", &["At home"]).await?;
    c.check("Charlie", "Snow", &["Ski trip"]).await?;

    println!("\n2  A single offline edit survives a database restart");
    owner.net.set_offline(true);
    db.transaction(|tx| tx.execute("UPDATE assets SET title='First snow', revision=x'02'", []))?;
    drop(db);
    let mut db = Binding::resume(Connection::open(&file)?, &library)?;
    assert_eq!(db.status()?.pending, 1);
    owner.net.set_offline(false);
    publish(&mut db, &mut library, 1).await?;
    a.check("Alice", "First snow", &["At home", "Ski trip"])
        .await?;
    b.check("Bob", "First snow", &["At home"]).await?;
    c.check("Charlie", "First snow", &["Ski trip"]).await?;

    println!("\n3  Change the Family caption");
    db.transaction(|tx| {
        tx.execute(
            "UPDATE album_assets SET caption='Family dinner' WHERE album_id=x'01'",
            [],
        )
    })?;
    publish(&mut db, &mut library, 1).await?;
    a.check("Alice", "First snow", &["Family dinner", "Ski trip"])
        .await?;
    b.check("Bob", "First snow", &["Family dinner"]).await?;
    c.check("Charlie", "First snow", &["Ski trip"]).await?;

    println!("\n4  Remove the photo from Family");
    let album = db.collection(&[1])?;
    let family_links = db.links_in(&library, &[1])?.list().await?;
    assert_eq!(family_links.len(), 1);
    assert_eq!(family_links[0].object, photo);
    let stale = library
        .prepare_link(policy, &album, &photo, b"", vec![])
        .await?;
    db.transaction(|tx| tx.execute("DELETE FROM album_assets WHERE album_id=x'01'", []))?;
    publish(&mut db, &mut library, 1).await?;
    a.check("Alice", "First snow", &["Ski trip"]).await?;
    b.check("Bob", "", &[]).await?;
    c.check("Charlie", "First snow", &["Ski trip"]).await?;
    assert_eq!(b.db.query("SELECT name FROM albums", [])?.rows.len(), 1);
    assert_eq!(db.links_in(&library, &[1])?.count().await?, 0);
    assert_eq!(db.links_in(&library, &[2])?.count().await?, 1);

    println!("\n5  Publish the next revision to the remaining audience");
    db.transaction(|tx| tx.execute("UPDATE assets SET title='Thaw', revision=x'03'", []))?;
    publish(&mut db, &mut library, 1).await?;
    a.check("Alice", "Thaw", &["Ski trip"]).await?;
    b.check("Bob", "", &[]).await?;
    c.check("Charlie", "Thaw", &["Ski trip"]).await?;

    println!("\n6  Alice leaves Vacation and loses her last path");
    owner
        .sync
        .space_by_id(vacation)
        .await?
        .remove_member(alice.account())
        .await?;
    owner.flush().await;
    a.check("Alice", "", &[]).await?;
    b.check("Bob", "", &[]).await?;
    while library.provision(vacation, 32).await?.more {}
    library.checkpoint().await?;
    c.check("Charlie", "Thaw", &["Ski trip"]).await?;
    db.refresh(&mut library).await?;
    assert_eq!(
        db.query("SELECT note FROM assets", [])?.rows,
        [vec![Value::Text("Owner only".into())]]
    );

    println!("\n7  Trash the source while Charlie is offline");
    let latest = owner_copy(&library, &photo).await?;
    charlie.net.set_offline(true);
    db.transaction(|tx| tx.execute("DELETE FROM assets", []))?;
    let drafts = db.drafts(0, 10)?;
    assert_eq!(drafts.len(), 1);
    assert_eq!(drafts[0].kind, Operation::Trash);
    publish(&mut db, &mut library, 1).await?;
    a.check("Alice", "", &[]).await?;
    b.check("Bob", "", &[]).await?;
    charlie.net.set_offline(false);
    c.check("Charlie", "", &[]).await?;

    println!("\n8  Restore as an owner-only object");
    let restored = library.restore(&photo).await?;
    assert_ne!(restored, photo);
    assert_eq!(owner_copy(&library, &restored).await?, latest);
    let rejected = library
        .submit(stale)
        .await
        .expect_err("stale grant was accepted");
    assert_eq!(
        rejected.code(),
        Some(&fsync_proto::ErrorCode::PolicyChanged)
    );
    library.checkpoint().await?;
    db.refresh(&mut library).await?;
    assert_eq!(
        db.query("SELECT title FROM assets", [])?.rows,
        [vec![Value::Text("Thaw".into())]]
    );
    assert!(db.query("SELECT * FROM album_assets", [])?.rows.is_empty());
    a.check("Alice", "", &[]).await?;
    b.check("Bob", "", &[]).await?;
    c.check("Charlie", "", &[]).await?;
    println!("  The earlier grant was rejected. No old links returned.");
    let mut csv = String::from("step,reader,title,family,familyCaption,vacation,vacationCaption\n");
    assert_eq!([a.views.len(), b.views.len(), c.views.len()], [8; 3]);
    for step in 0..8 {
        for reader in [&a, &b, &c] {
            csv.push_str(&format!("{},{}\n", step + 1, reader.views[step]));
        }
    }
    Ok(csv)
}

#[test]
fn two_albums_three_readers() {
    let saved = std::fs::read_to_string(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../docs/impl/benchmarks/reference-example.csv"
    ))
    .unwrap();
    assert_eq!(run().unwrap(), saved.replace("\r\n", "\n"));
}
