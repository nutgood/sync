//! Run from the workspace with `cargo run -p fsync-e2e --example documents`.
//! Both clients use the real sync protocol against a temporary loopback server.

use fsync_client::{
    Error, KeyChoice,
    document::{Edit, Style},
};
use fsync_e2e::{DeviceOpts, TestEnv, run_local};

fn main() {
    run_local(async { demo().await.expect("document demo failed") });
}

fn insert(at: usize, text: &str) -> Edit {
    Edit::Splice {
        at,
        delete: 0,
        insert: text.into(),
    }
}

async fn demo() -> Result<(), Error> {
    let env = TestEnv::default_env().await;
    let laptop = env
        .account(
            &env.person("fieldnotes@example.org"),
            "Laptop",
            DeviceOpts::http_only(),
        )
        .await;
    let trip = laptop.sync.space("trip").await?;
    let notes = trip.doc("/Day one/Field notes").await?;
    let base = notes
        .edit(&[
            insert(0, "Sunrise 🌅"),
            Edit::Format {
                start: 0,
                end: 7,
                style: Style::Bold,
                enabled: true,
            },
            Edit::Field {
                key: "location".into(),
                value: Some("Mount Bonnell".into()),
            },
            Edit::InsertItem {
                at: 0,
                value: "Bring binoculars".into(),
            },
        ])
        .await?;
    notes.tag("Itinerary").await?;
    laptop.flush().await;
    let initial = notes.read().await?;
    println!("Saved Itinerary: {}", initial.text());

    let phone = env
        .second_device(
            &laptop,
            "Phone",
            DeviceOpts {
                run: false,
                ..DeviceOpts::http_only()
            },
            KeyChoice::Primary,
        )
        .await;
    let remote = phone.sync.space("trip").await?;
    phone.flush().await;
    let mobile = remote.doc("/Day one/Field notes").await?;
    assert_eq!(mobile.read().await?.frontier, base);
    phone.net.set_offline(true);
    let end = initial.text().chars().count();
    mobile.edit_at(&base, &[insert(end, " at 7")]).await?;
    notes.edit_at(&base, &[insert(0, "Watch ")]).await?;
    laptop.flush().await;
    assert_eq!(mobile.read().await?.text(), "Sunrise 🌅 at 7");
    assert_eq!(notes.read().await?.text(), "Watch Sunrise 🌅");
    println!("Phone offline: {}", mobile.read().await?.text());
    println!("Laptop online: {}", notes.read().await?.text());

    phone.net.set_offline(false);
    phone.flush().await;
    laptop.flush().await;
    let merged = notes.read().await?;
    assert_eq!(merged, mobile.read().await?);
    assert_eq!(merged.text(), "Watch Sunrise 🌅 at 7");
    println!(
        "Both devices: {} ({})",
        merged.text(),
        merged.fields["location"]
    );

    assert_eq!(mobile.at_tag("Itinerary").await?, initial);
    mobile.restore("Itinerary").await?;
    phone.flush().await;
    laptop.flush().await;
    let restored = notes.read().await?;
    assert_eq!(restored, mobile.read().await?);
    assert_eq!(restored.runs, initial.runs);
    assert_eq!(restored.fields, initial.fields);
    assert_eq!(restored.items, initial.items);
    assert_ne!(restored.frontier, base);
    println!("Restored as a new change: {}", restored.text());
    Ok(())
}
