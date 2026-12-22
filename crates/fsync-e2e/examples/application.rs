//! Run with `cargo run -q -p fsync-e2e --example application`.
//! Two regular native clients, independent stores and a temporary loopback server.
use std::time::Duration;

use fsync_client::{
    Error, KeyChoice, MetaValue, PutOptions, PutSource,
    blobs::BlobRef,
    metadata::{MetaSchema, MetaType},
    streams::Entry,
    views::{ViewDef, ViewField, ViewQuery, ViewRead, ViewSubscription, ViewValue},
};
use fsync_e2e::{DeviceOpts, TestEnv, run_local};
use fsync_proto::op::PayloadBody;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

fn main() -> Result<()> {
    let mut result = Ok(());
    run_local(async { result = demo().await });
    result
}

fn manual() -> DeviceOpts {
    DeviceOpts {
        run: false,
        ..DeviceOpts::http_only()
    }
}

fn schema() -> MetaSchema {
    MetaSchema::new("org.example.recordings", 1)
        .required("place", MetaType::Text)
        .required("stars", MetaType::Int)
        .optional("notes", MetaType::Bytes)
        .optional("tags", MetaType::Text.list())
}

// A deterministic projection. A compacted snapshot initializes the count.
fn plays(count: &mut u64, event: &Entry) -> std::result::Result<(), Error> {
    let invalid = || Error::FaultyWriter("Invalid play count".into());
    let value = u64::from_be_bytes(event.data.as_slice().try_into().map_err(|_| invalid())?);
    *count = if event.through == 0 {
        count.checked_add(value).ok_or_else(invalid)?
    } else {
        value
    };
    Ok(())
}

async fn next_rating(subscription: &mut ViewSubscription) -> Result<i64> {
    let page = tokio::time::timeout(Duration::from_secs(5), subscription.next()).await??;
    let [row] = page.rows.as_slice() else {
        return Err("Expected one recording".into());
    };
    let [_, ViewValue::Int(stars)] = row.key.as_slice() else {
        return Err("Missing rating".into());
    };
    Ok(*stars)
}

async fn demo() -> Result<()> {
    println!("Sync    /    Field recordings    /    Rust application API");
    println!(
        "Temporary loopback server    ·    two native clients    ·    end-to-end encrypted sync\n"
    );
    let env = TestEnv::default_env().await;
    let laptop = env
        .account(&env.person("recordings@example.org"), "Laptop", manual())
        .await;
    let library = laptop.sync.space("recordings").await?;
    let recordings = library.define_metadata(schema())?;
    let index = library.define_view(ViewDef::new(
        "byPlace",
        1,
        vec![
            ViewField::Meta("place".into()),
            ViewField::Meta("stars".into()),
        ],
    ))?;
    let mut watch = index.subscribe(ViewQuery {
        read: ViewRead::Local,
        ..ViewQuery::prefix(vec!["Breakwater".into()])
    })?;
    let empty = watch.next().await?;
    assert_eq!(empty.matching, 0);
    let note = b"Light wind. Waves over the seawall.";
    let reference = library
        .blobs()
        .put("session.txt", PutSource::Bytes(note.to_vec()), "text/plain")
        .await?;
    let item = recordings
        .put(
            "/Breakwater.cue",
            PutSource::Bytes(
                b"TITLE \"Breakwater\"\nTRACK 01 AUDIO\n  INDEX 01 00:00:00\n".to_vec(),
            ),
            PutOptions {
                meta: vec![
                    ("place".into(), MetaValue::Text("Breakwater".into())),
                    ("stars".into(), MetaValue::Int(4)),
                    ("notes".into(), MetaValue::Bytes(reference.to_bytes())),
                    (
                        "tags".into(),
                        MetaValue::List(vec![MetaValue::Text("coast".into())]),
                    ),
                ],
                media_type: Some("text/plain".into()),
                ..Default::default()
            },
        )
        .await?;
    let rating = next_rating(&mut watch).await?;
    let typed = item.typed_meta(&recordings)?;
    let Err(Error::InvalidArgument(message)) =
        typed.set("stars", MetaValue::Text("four".into())).await
    else {
        return Err("Expected the local schema to reject the wrong type".into());
    };
    assert_eq!(typed.get("stars").await?, Some(MetaValue::Int(4)));
    println!(
        "1   Typed metadata    {} v{}",
        recordings.definition().name(),
        recordings.definition().version()
    );
    println!("    Rejected locally  {message}");
    println!(
        "    Live view         byPlace / Breakwater    {} → 1 row    {rating} stars",
        empty.matching
    );

    let stream = "org.example.recordings.plays";
    let desktop = library.register_type(stream, 1, plays)?;
    desktop.append(&1u64.to_be_bytes()).await?;
    laptop.flush().await;
    let phone = env
        .second_device(&laptop, "Phone", manual(), KeyChoice::Primary)
        .await;
    let remote = phone.sync.space_by_id(library.id()).await?;
    phone.flush().await;
    let mobile = remote.register_type(stream, 1, plays)?;
    let copy = remote.node_by_id(item.id()).await?.ok_or(Error::NotFound)?;
    let fields = copy.typed_meta(&remote.define_metadata(schema())?)?;
    let Some(MetaValue::Bytes(bytes)) = fields.get("notes").await? else {
        return Err("No session notes".into());
    };
    let attachment = BlobRef::from_bytes(&bytes)?;
    let recovered = remote
        .blobs()
        .get(&attachment, None)
        .await?
        .read_to_end()
        .await?;
    assert_eq!(recovered, note);
    println!(
        "\n2   Phone             opened {} by its encrypted blob reference",
        attachment.name()
    );
    println!("    Verified bytes    {}", std::str::from_utf8(&recovered)?);

    let cursor = library.log().read(0, 1).await?.through;
    phone.net.set_offline(true);
    fields.set("stars", MetaValue::Int(5)).await?;
    mobile.append(&2u64.to_be_bytes()).await?;
    let pending = remote.pending().await?.len();
    assert_eq!(pending, 2);
    desktop.append(&1u64.to_be_bytes()).await?;
    laptop.flush().await;
    let mobile_total = mobile.state().await?;
    let laptop_total = desktop.state().await?;
    assert_eq!((mobile_total, laptop_total), (3, 2));
    println!(
        "\n3   Phone offline     5 stars    {mobile_total} plays    {pending} changes queued locally"
    );
    println!("    Laptop online     4 stars    {laptop_total} plays    independent play recorded");

    phone.net.set_offline(false);
    phone.flush().await;
    laptop.flush().await;
    let merged = desktop.state().await?;
    let rating = next_rating(&mut watch).await?;
    assert_eq!((merged, rating), (4, 5));
    assert_eq!(mobile.state().await?, merged);
    assert_eq!(typed.read().await?, fields.read().await?);
    assert!(remote.pending().await?.is_empty());
    let page = library.log().read(cursor, 16).await?;
    let mut opened = 0;
    for row in &page.entries {
        for i in 0..row.batch.ops.len() {
            if matches!(library.log().open(row, i)?.1, PayloadBody::Meta(_)) {
                opened += 1;
            }
        }
    }
    assert_eq!((page.entries.len(), opened), (3, 3));
    println!("\n4   After reconnect   {rating} stars    {merged} plays    both devices agree");
    println!(
        "    Signed log        cursor {cursor} → {}    {} batches    {opened} operations opened locally",
        page.next,
        page.entries.len()
    );
    let snapshot = library.checkpoint_now().await?;
    let replayed = desktop.state().await?;
    assert_eq!(replayed, merged);
    assert_eq!(item.versions().await?.len(), 1);
    println!(
        "\n5   Checkpoint        seq {}    reducer replayed {replayed} plays    one file version",
        snapshot.seq
    );
    Ok(())
}
