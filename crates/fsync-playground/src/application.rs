//! A small client application. The recording catalog uses typed metadata and
//! blobs. The listening counter is a custom stream with a snapshot-aware fold.
use crate::{Device, Playground, Result};
use fsync_client::{
    Error, MetaValue, PutOptions, PutSource, Space, SpaceId, Sync,
    blobs::BlobRef,
    metadata::{MetaSchema, MetaType},
    streams::{Entry, EntryId, StreamReader},
    views::{View, ViewDef, ViewField, ViewQuery, ViewRead, ViewValue},
};
use serde_json::{Value, json};

const STREAM: &str = "org.example.recordings.plays";

fn schema() -> MetaSchema {
    MetaSchema::new("org.example.recordings", 1)
        .required("place", MetaType::Text)
        .required("stars", MetaType::Int)
        .optional("notes", MetaType::Bytes)
        .optional("tags", MetaType::Text.list())
}
fn index(space: &Space) -> Result<View> {
    Ok(space.define_view(ViewDef::filtered(
        "byPlace",
        1,
        vec![
            ViewField::Meta("place".into()),
            ViewField::Meta("stars".into()),
        ],
        vec![(ViewField::Kind, "file".into())],
    ))?)
}
fn amount(entry: &Entry) -> std::result::Result<u64, Error> {
    Ok(u64::from_be_bytes(
        entry
            .data
            .as_slice()
            .try_into()
            .map_err(|_| Error::FaultyWriter("Invalid play count".into()))?,
    ))
}
fn reduce(total: &mut u64, entry: &Entry) -> std::result::Result<(), Error> {
    let n = amount(entry)?;
    *total = if entry.through == 0 {
        total
            .checked_add(n)
            .ok_or_else(|| Error::FaultyWriter("Count overflow".into()))?
    } else {
        n
    };
    Ok(())
}

/// Replace the stream's verified prefix with its total. The total and the
/// position it covers must come from the same reader. A second reader could
/// already see a later play, which would then be counted in the total and
/// again after it.
///
/// After a grant without history, members no longer see the same plays. A total
/// from an earlier member would reveal plays to later ones, and a total from a
/// later member would drop them for everyone else. The check covers a grant
/// before the reader was opened, and the guard one that arrives in between.
async fn compact(reader: &StreamReader) -> std::result::Result<(EntryId, u64), Error> {
    if reader.history_generation() > 0 {
        return Err(Error::InvalidArgument(
            "Some members cannot read the earlier plays, so no single total fits everyone.".into(),
        ));
    }
    let mut total = 0;
    reader
        .replay(|entry| {
            // A queued play has no position in the log yet, so the prefix
            // cannot cover it. A queued replacement only covers verified plays
            // and already hides them from this reader. Start from its total.
            if entry.pending && entry.through == 0 {
                return Ok(());
            }
            reduce(&mut total, entry)
        })
        .await?;
    let id = reader
        .guarded()
        .compact(reader.verified(), &total.to_be_bytes())
        .await?;
    Ok((id, total))
}

async fn item(
    space: &Space,
    name: &str,
    place: &str,
    stars: i64,
    tag: &str,
    note: &str,
) -> Result<Value> {
    let typed = space.define_metadata(schema())?;
    let attachment = space
        .blobs()
        .put(
            &format!("{name}.txt"),
            PutSource::Bytes(note.as_bytes().to_vec()),
            "text/plain",
        )
        .await?;
    let data = format!("Field notes for {name} · {place}");
    let file = typed
        .put(
            &format!("/{name}.cue"),
            PutSource::Bytes(data.into_bytes()),
            PutOptions {
                media_type: Some("text/plain".into()),
                meta: vec![
                    ("place".into(), MetaValue::Text(place.into())),
                    ("stars".into(), MetaValue::Int(stars)),
                    ("notes".into(), MetaValue::Bytes(attachment.to_bytes())),
                    (
                        "tags".into(),
                        MetaValue::List(vec![MetaValue::Text(tag.into())]),
                    ),
                ],
                ..Default::default()
            },
        )
        .await?;
    Ok(json!({"id":file.id()}))
}

async fn query(space: &Space, opts: &Value) -> Result<Value> {
    let index = index(space)?;
    let mut query = ViewQuery {
        read: match opts["mode"].as_str() {
            Some("prefer") => ViewRead::PreferPublished,
            Some("verify") => ViewRead::Verify,
            _ => ViewRead::Local,
        },
        limit: opts["limit"].as_u64().unwrap_or(128).clamp(1, 128) as usize,
        ..Default::default()
    };
    if let Some(after) = opts["after"].as_str().filter(|s| !s.is_empty()) {
        query.after = Some(hex::decode(after)?)
    }
    if let Some(place) = opts["place"].as_str().filter(|s| !s.is_empty()) {
        query.prefix = vec![place.into()];
        if let Some(stars) = opts["min"].as_i64() {
            query.start = Some(vec![place.into(), ViewValue::Int(stars)])
        }
    }
    let result = index.query(query).await?;
    let rows = result
        .rows
        .iter()
        .filter_map(|r| {
            let [ViewValue::Text(place), ViewValue::Int(stars)] = r.key.as_slice() else {
                return None;
            };
            Some(json!({"name":r.name,"id":r.id,"place":place,"stars":stars,"version":r.version}))
        })
        .collect::<Vec<_>>();
    Ok(
        json!({"rows":rows,"seq":result.seq,"total":result.total,"matching":result.matching,
        "next":result.next.map(hex::encode),"source":format!("{:?}",result.source),
        "published":result.published_seq,"pages":result.pages}),
    )
}

pub(super) async fn read(sync: &Sync, id: SpaceId) -> Result<Value> {
    let space = sync.space_by_id(id).await?;
    let stream = space.register_type(STREAM, 1, reduce)?;
    let reader = stream.stream().reader().await?;
    let entries = reader.read(0, 64).await?;
    let rows=entries.iter().map(|e|Ok(json!({
        "id":hex::encode(e.id),"device":e.device,"seq":e.seq,"through":e.through,"pending":e.pending,"value":amount(e)?
    }))).collect::<Result<Vec<_>>>()?;
    Ok(
        json!({"space":id,"count":stream.state().await?,"verified":reader.verified(),"entries":rows,
        "index":query(&space,&Value::Null).await?}),
    )
}

impl Playground {
    pub(super) async fn application(&self, d: &Device, c: &Value, op: &str) -> Result<Value> {
        let text = c["text"].as_str().unwrap_or_default();
        if op == "app-log" {
            let space = self.selected(d, c).await?;
            let log = space.log();
            let page = log
                .read(c["cursor"].as_u64().unwrap_or_default(), 16)
                .await?;
            let mut rows = vec![];
            for row in &page.entries {
                let ops = (0..row.batch.ops.len())
                    .map(|i| match log.open(row, i) {
                        Ok((_, body)) => format!("{:?}", body.kind()),
                        Err(e) => format!("Unavailable ({e})"),
                    })
                    .collect::<Vec<_>>();
                rows.push(json!({"seq":row.seq,"head":row.head,"root":row.batch.root,"device":row.batch.device_id,
                    "seen":row.batch.seen_seq,"keyring":row.batch.keyring_len,"deviceSeq":row.batch.device_seq,
                    "bytes":row.bytes.len(),"ops":ops}));
            }
            return Ok(
                json!({"space":space.id(),"rows":rows,"base":page.base,"next":page.next,"through":page.through}),
            );
        }
        if op == "app-open" {
            let app = d.sync.create_space("Field recordings").await?;
            for (name, place, rating, tag, note) in [
                (
                    "Seagulls",
                    "Breakwater",
                    4,
                    "coast",
                    "Light wind. Waves over the seawall.",
                ),
                (
                    "Boats",
                    "Breakwater",
                    2,
                    "harbor",
                    "Ferry passing under the bridge.",
                ),
                ("Rain", "Forest", 5, "trees", "Steady rain on oak leaves."),
            ] {
                item(&app, name, place, rating, tag, note).await?;
            }
            app.register_type(STREAM, 1, reduce)?
                .append(&1u64.to_be_bytes())
                .await?;
            self.recordings.set(Some(app.id()));
            return Ok(json!({"space":app.id()}));
        }
        let id = self
            .recordings
            .get()
            .ok_or("Start the recordings application")?;
        let space = d.sync.space_by_id(id).await?;
        let stream = space.register_type(STREAM, 1, reduce)?;
        let stars = c["stars"].as_i64().unwrap_or(3).clamp(1, 5);
        match op {
            "app-play" => {
                let n = c["count"].as_u64().unwrap_or(1).clamp(1, 500);
                let entry = stream.append(&n.to_be_bytes()).await?;
                Ok(json!({"id":hex::encode(entry)}))
            }
            "app-compact" => {
                space.flush().await?;
                let reader = stream.stream().reader().await?;
                let (entry, total) = compact(&reader).await?;
                Ok(json!({"id":hex::encode(entry),"through":reader.verified(),"count":total}))
            }
            "app-add" => {
                item(
                    &space,
                    text,
                    c["place"].as_str().unwrap_or("Forest"),
                    stars,
                    c["tag"].as_str().unwrap_or("outdoors"),
                    c["note"].as_str().unwrap_or(""),
                )
                .await
            }
            "app-rate" | "app-invalid" | "app-note" => {
                let file = crate::files::node(&space, c).await?;
                let typed = file.typed_meta(&space.define_metadata(schema())?)?;
                if op == "app-note" {
                    let Some(MetaValue::Bytes(raw)) = typed.get("notes").await? else {
                        return Err("Missing attachment".into());
                    };
                    let note = BlobRef::from_bytes(&raw)?;
                    let data = space.blobs().get(&note, None).await?.read_to_end().await?;
                    return Ok(
                        json!({"name":note.name(),"text":String::from_utf8(data)?,"tags":format!("{:?}",typed.get("tags").await?)}),
                    );
                }
                if op == "app-invalid" {
                    return match typed.set("stars", MetaValue::Text("five".into())).await {
                        Err(Error::InvalidArgument(reason)) => Ok(json!({"rejected":reason})),
                        Err(e) => Err(e.into()),
                        Ok(()) => Err("An invalid rating was accepted".into()),
                    };
                }
                typed.set("stars", MetaValue::Int(stars)).await?;
                Ok(json!({"stars":stars}))
            }
            "app-index" => query(&space, c).await,
            "app-publish" => {
                space.flush().await?;
                let v = index(&space)?.publish().await?;
                space.flush().await?;
                Ok(
                    json!({"entries":v.entries,"pages":v.pages,"bytes":v.bytes,"manifest":v.manifest_id,"seq":v.seq}),
                )
            }
            _ => Err("Unknown application operation".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fsync_client::{AccountStatus, Delivery, Role, ShareOptions};

    async fn play(space: &Space, n: u64) {
        let log = space.stream(STREAM, 1).unwrap();
        log.append(&n.to_be_bytes()).await.unwrap();
    }

    async fn total(space: &Space) -> u64 {
        let stream = space.register_type(STREAM, 1, reduce).unwrap();
        stream.state().await.unwrap()
    }

    #[wasm_bindgen_test::wasm_bindgen_test]
    async fn saved_total_counts_each_play_once() {
        let lab = Playground::open(false).await.unwrap();
        for op in ["seed", "app-open"] {
            lab.execute(&json!({"op":op,"device":0})).await.unwrap();
        }
        let sync = &lab.devices[0].sync;
        let space = sync
            .space_by_id(lab.recordings.get().unwrap())
            .await
            .unwrap();
        space.flush().await.unwrap();
        let log = space.stream(STREAM, 1).unwrap();
        let reader = log.reader().await.unwrap();
        // One play is confirmed after the reader, another is still queued.
        play(&space, 10).await;
        space.flush().await.unwrap();
        play(&space, 100).await;
        assert_eq!(compact(&reader).await.unwrap().1, 1);
        assert_eq!(total(&space).await, 111);
        space.flush().await.unwrap();
        assert_eq!(total(&space).await, 111);
        // A reader with a queued play and a queued replacement.
        play(&space, 1000).await;
        let queued = log.reader().await.unwrap();
        assert_eq!(compact(&queued).await.unwrap().1, 111);
        assert_eq!(total(&space).await, 1111);
        let again = log.reader().await.unwrap();
        assert_eq!(compact(&again).await.unwrap().1, 111);
        assert_eq!(total(&space).await, 1111);
        space.flush().await.unwrap();
        assert_eq!(total(&space).await, 1111);
        // The command itself uses the same path.
        let saved = lab
            .execute(&json!({"op":"app-compact","device":0}))
            .await
            .unwrap();
        assert_eq!(saved["count"], 1111);
        space.flush().await.unwrap();
        assert_eq!(total(&space).await, 1111);
    }

    #[wasm_bindgen_test::wasm_bindgen_test]
    async fn a_total_never_crosses_a_grant_without_history() {
        let lab = Playground::open(false).await.unwrap();
        for op in ["seed", "app-open"] {
            lab.execute(&json!({"op":op,"device":0})).await.unwrap();
        }
        let owner = &lab.devices[0].sync;
        let guest = &lab.devices[2].sync;
        Playground::signup(guest).await.unwrap();
        let space = owner
            .space_by_id(lab.recordings.get().unwrap())
            .await
            .unwrap();
        owner.flush().await.unwrap();
        let invite = space
            .share(
                "/",
                ShareOptions {
                    to_email: "sam@example.org".into(),
                    role: Role::Writer,
                    with_history: false,
                    delivery: Delivery::SelfDelivered,
                    expires_in_ms: None,
                },
            )
            .await
            .unwrap();
        guest.accept_invite(&invite.link, None).await.unwrap();
        let AccountStatus::Ready { account_id, .. } = guest.account_status() else {
            panic!("The guest has no account");
        };
        space
            .complete_invite_for(invite.invite_id, account_id)
            .await
            .unwrap();
        owner.flush().await.unwrap();
        guest.flush().await.unwrap();
        play(&space, 10).await;
        owner.flush().await.unwrap();
        guest.flush().await.unwrap();
        let shared = guest.space_by_id(space.id()).await.unwrap();
        // Only the owner can read the play from before the grant.
        for (space, count) in [(&space, 11), (&shared, 10)] {
            assert_eq!(total(space).await, count);
            let reader = space.stream(STREAM, 1).unwrap().reader().await.unwrap();
            assert!(matches!(
                compact(&reader).await,
                Err(Error::InvalidArgument(_))
            ));
            assert_eq!(total(space).await, count);
        }
    }
}
