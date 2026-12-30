//! Schemas with a trigger that SQLite can store but never run. New databases
//! refuse them. Databases that earlier clients already saved stay available.
use super::*;

const NAME: &str = "field notes";
const TABLE: &str = "CREATE TABLE a(id INTEGER PRIMARY KEY, v INTEGER, s TEXT);";

fn valid(version: u32) -> Schema {
    Schema::new(format!(
        "{TABLE} CREATE TRIGGER t AFTER UPDATE OF v ON a BEGIN UPDATE a SET s='done'; END;"
    ))
    .version(version)
}
/// The adapter reads the double-quoted string as a column name.
fn broken(version: u32) -> Schema {
    Schema::new(valid(version).ddl.replace("'done'", "\"done\"")).version(version)
}
fn refused<T>(result: fsync_sqlite::Result<T>) {
    match result {
        Err(Error::Schema(e)) => assert!(e.contains("Some UPDATE statements on a"), "{e}"),
        Err(e) => panic!("unexpected error {e}"),
        Ok(_) => panic!("started a database with a broken trigger"),
    }
}
async fn device(env: &TestEnv, email: &str, opts: DeviceOpts) -> TestDevice {
    env.account(&env.person(email), "Desk", opts).await
}
/// List a schema the way that clients did before they checked triggers.
async fn list(space: &Space, schema: &Schema) {
    let descriptor = serde_json::json!({"name": NAME, "schema": schema});
    space
        .stream("org.fsync.sqlite.catalog", 1)
        .unwrap()
        .append(descriptor.to_string().as_bytes())
        .await
        .unwrap();
}

#[test]
fn a_new_database_refuses_a_broken_trigger_without_saving_anything() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let d = device(&env, "new-trigger@example.org", DeviceOpts::http_only()).await;
        let space = d.sync.space("notes").await.unwrap();
        d.flush().await;
        let mut db = Database::open(&space, NAME, broken(1)).await.unwrap();
        let image = db.export_sqlite().unwrap();
        refused(db.initialize("INSERT INTO a VALUES(1,2,'x')").await);
        refused(db.import_sqlite(&image).await);
        refused(db.publish_schema().await);
        assert_eq!(db.status().transactions, 0);

        let mut source = Database::open(&space, "source", valid(1)).await.unwrap();
        source
            .initialize("INSERT INTO a VALUES(1,2,'x')")
            .await
            .unwrap();
        source.publish_schema().await.unwrap();
        d.flush().await;
        source.refresh().await.unwrap();
        let copy = "INSERT INTO a SELECT * FROM previous.a";
        let plan = source.prepare_migration(broken(2), copy).unwrap();
        assert_eq!(plan.rows(), 1);
        refused(plan.check().await);
        refused(plan.commit().await);
        refused(source.migrate(broken(2), copy).await);
        assert!(space.pending().await.unwrap().is_empty());
        assert_eq!(Database::catalogue(&space).await.unwrap().len(), 1);
        // The refusal does not reserve the name or the version.
        let next = source.migrate(valid(2), copy).await.unwrap();
        assert_eq!(next.status().rows, 1);
    });
}

#[test]
fn an_existing_database_with_a_broken_trigger_opens_and_migrates_on_every_device() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let d = device(&env, "old-trigger@example.org", DeviceOpts::http_only()).await;
        let space = d.sync.space("notes").await.unwrap();
        // An application can write without a seed. This also leaves the
        // state of an earlier client that stopped before it listed the schema.
        let mut old = Database::open(&space, NAME, broken(1)).await.unwrap();
        old.execute("INSERT INTO a VALUES(1,2,'x')", [])
            .await
            .unwrap();
        old.publish_schema().await.unwrap();
        d.flush().await;
        old.refresh().await.unwrap();

        // Rebuild the event that an earlier client saved for a migration.
        // Only the fingerprint differs from the same rows in a valid schema.
        let copy = "INSERT INTO a SELECT * FROM previous.a";
        old.migrate(valid(2), copy).await.unwrap();
        let stream = format!("org.fsync.sqlite/{NAME}");
        let reader = space.stream(&stream, 2).unwrap().reader().await.unwrap();
        let mut event = reader.read(0, 1).await.unwrap().remove(0).data;
        let hash = valid(2).fingerprint();
        let at = event.windows(32).position(|w| w == hash).unwrap();
        event[at..at + 32].copy_from_slice(&broken(3).fingerprint());
        space
            .stream(&stream, 3)
            .unwrap()
            .append(&event)
            .await
            .unwrap();
        // Resuming it opens the saved version instead of refusing it.
        let plan = old.prepare_migration(broken(3), copy).unwrap();
        plan.check().await.unwrap();
        let resumed = plan.commit().await.unwrap();
        assert_eq!(resumed.status().transactions, 1);
        resumed.publish_schema().await.unwrap();
        d.flush().await;

        let peer = env
            .second_device(&d, "Phone", DeviceOpts::http_only(), KeyChoice::Primary)
            .await;
        peer.flush().await;
        let remote = peer.sync.space_by_id(space.id()).await.unwrap();
        assert_eq!(Database::catalogue(&remote).await.unwrap().len(), 2);
        for version in [1, 3] {
            let mut db = Database::open(&remote, NAME, broken(version))
                .await
                .unwrap();
            assert_eq!(db.status().rows, 1);
            assert_eq!(db.status().rejected, 0);
            db.execute("UPDATE a SET s='edited'", []).await.unwrap();
            assert!(db.execute("UPDATE a SET v=3", []).await.is_err());
            assert_eq!(
                db.query("SELECT v,s FROM a", []).unwrap().rows,
                [[Value::Integer(2), text("edited")]]
            );
            let mut fixed = db.migrate(valid(version + 3), copy).await.unwrap();
            fixed.execute("UPDATE a SET v=3", []).await.unwrap();
            assert_eq!(
                fixed.query("SELECT v,s FROM a", []).unwrap().rows,
                [[Value::Integer(3), text("done")]]
            );
        }
    });
}

#[test]
fn an_empty_listed_database_with_a_broken_trigger_can_be_listed_for_new_members() {
    run_local(async {
        let env = TestEnv::default_env().await;
        let owner = device(&env, "listed-trigger@example.org", DeviceOpts::default()).await;
        let guest = device(&env, "listed-guest@example.org", DeviceOpts::default()).await;
        env.advance(Duration::from_secs(31 * 86400));
        let space = owner.sync.space("notes").await.unwrap();
        list(&space, &broken(1)).await;
        owner.flush().await;
        let shared = join_current(&owner, &guest, &space, Role::Reader).await;
        let db = Database::open(&space, NAME, broken(1)).await.unwrap();
        assert!(!db.listed().await.unwrap());
        db.publish_schema().await.unwrap();
        assert!(db.listed().await.unwrap());
        owner.flush().await;
        guest.flush().await;
        assert_eq!(Database::catalogue(&shared).await.unwrap().len(), 1);
        let copy = Database::open(&shared, NAME, broken(1)).await.unwrap();
        assert_eq!(copy.status().rows, 0);
    });
}
