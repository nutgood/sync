//! The guest advances its own durable catalog one page at a time. Neither a
//! cursor nor a previously decrypted row is used as permission to fetch media.
use super::Albums;
use crate::{Playground, Result};
use fsync_client::references::{Import, Library, NewRow, Pending};
use fsync_server::workers::storage::purge_space;
use serde_json::{Value, json};

async fn import(lib: &mut Library, rows: &[NewRow]) -> Result<Import> {
    let group = lib
        .prepare_import(rows)
        .await?
        .ok_or("Import is unavailable")?;
    if group.operations().len() != rows.len() {
        return Err("Selection exceeds the current import limit".into());
    }
    let result = lib
        .publish_import(&group)
        .await?
        .ok_or("Import preconditions changed")?;
    result.delivery?;
    lib.discard_many(
        &group
            .operations()
            .iter()
            .map(Pending::id)
            .collect::<Vec<_>>(),
    )
    .await?;
    Ok(group)
}

impl Albums {
    pub(super) fn feed(&self) -> Value {
        let Some(sub) = &self.subscription else {
            return Value::Null;
        };
        let p = sub.progress();
        let mut v = json!({"cut":p.cut,"part":p.part,"idle":p.idle,"complete":p.complete,"verified":p.verified,
            "paths":p.paths,"items":p.items,"bytes":p.bytes,"pages":sub.stored_pages(),"needsSnapshot":sub.needs_snapshot()});
        if let Some(catalog) = sub.catalog() {
            v["catalog"] = json!({"collections":catalog.collections.len(),"links":catalog.links.len(),
                "direct":catalog.direct.len(),"verified":catalog.verified.len(),
                "objects":catalog.objects.values().map(|item|json!({"id":item.object.id,"revision":item.revision,
                    "title":item.content.as_ref().map(|v|String::from_utf8_lossy(&v.metadata))})).collect::<Vec<_>>()});
        }
        v
    }

    async fn reopen(&mut self) -> Result<()> {
        let expected = self.albums.iter().filter(|a| a.member).map(|a| a.space);
        self.subscription = Some(self.guest.subscribe(None, expected).await?);
        Ok(())
    }

    async fn next_page(&mut self, budget: u32) -> Result<bool> {
        if self.subscription.is_none() {
            self.reopen().await?;
        }
        let sub = self.subscription.as_mut().ok_or("Open the guest feed")?;
        let result = self.guest.follow(sub, budget).await?;
        Ok(result.complete)
    }

    // Bound interactive actions even when a page has no visible objects.
    async fn catch_up(&mut self) -> Result<()> {
        for _ in 0..32 {
            if self.next_page(65536).await? {
                return Ok(());
            }
        }
        Err("More pages remain. Fetch the next page to continue.".into())
    }

    // Work in groups of eight. The JS host drains the recorder between
    // commands, keeping even the 64-delta compaction experiment replayable.
    async fn captions(&mut self, index: usize) -> Result<()> {
        let album = self.album(index)?;
        if !album.member || !album.active {
            return Err("Choose an album with an active link and reader".into());
        }
        if !self
            .subscription
            .as_ref()
            .is_some_and(|s| s.progress().complete)
        {
            self.catch_up().await?;
        }
        for _ in 0..8 {
            let album = &mut self.albums[index];
            let caption = format!("Caption {}", self.publisher.position() + 1);
            self.publisher
                .annotate(&album.link, caption.as_bytes(), vec![])
                .await?;
            album.caption = caption;
            self.catch_up().await?;
        }
        Ok(())
    }

    async fn bulk(&mut self, index: usize, n: usize) -> Result<()> {
        let collection = self.album(index)?.endpoint.clone();
        let rows: Vec<_> = (self.imported + 1..=self.imported + n)
            .map(|i| NewRow::Object(format!("Field note {i}").into_bytes()))
            .collect();
        let objects = import(&mut self.publisher, &rows).await?;
        let mut links = Vec::with_capacity(objects.operations().len());
        for p in objects.operations() {
            let v = p
                .statement()
                .action
                .revision()
                .ok_or("Missing object revision")?;
            links.push(NewRow::Link {
                policy: self.policy,
                collection: collection.clone(),
                object: v.object.clone(),
                attributes: b"Shared field note".to_vec(),
                public: vec![],
            });
        }
        import(&mut self.publisher, &links).await?;
        self.imported += links.len();
        Ok(())
    }

    // Cancel a never-delivered association, after it is staged and before
    // the owner sends any opening to the audience.
    async fn cancel(&mut self, index: usize) -> Result<()> {
        let collection = self.album(index)?.endpoint.clone();
        let object = self.publisher.create(b"Private draft").await?;
        let p = self
            .publisher
            .prepare_link(self.policy, &collection, &object, b"Draft", vec![])
            .await?;
        self.publisher.stage(&p).await?;
        if self.publisher.withdraw_link(&p).await?.is_some() {
            return Err("Unexpected pre-existing link admission".into());
        }
        self.publisher.discard(p.id()).await?;
        self.publisher.trash(&object).await?;
        Ok(())
    }

    async fn recover(&mut self, lab: &Playground, archive: bool) -> Result<u64> {
        let owner = &lab.devices[0].sync;
        let phone = &lab.devices[1].sync;
        if archive {
            // The purge is restricted to a new, empty audience created
            // here. No user-selected space is accepted by this command.
            let scratch = owner.create_space("Disposable audience").await?;
            owner.flush().await?;
            self.publisher
                .collection(scratch.id(), b"Temporary album")
                .await?;
            scratch.delete().await?;
            owner.flush().await?;
            self.publisher.refresh().await?;
            lab.trace.record(
                "action",
                json!({"device":"Server","op":"purge-scratch-audience"}),
            );
            purge_space(lab.server.state(), scratch.id().0).await?;
        }
        phone.flush().await?;
        let source = self
            .publisher
            .enrollment()
            .ok_or("Missing source")?
            .source
            .space;
        let space = phone.space_by_id(source).await?;
        let recovered = phone
            .recover_reference_library(&space)
            .await?
            .ok_or("Enrollment not found")?;
        if recovered.scope() != self.publisher.scope()
            || recovered.position() != self.publisher.position()
        {
            return Err("Recovered history differs from the publisher".into());
        }
        Ok(recovered.position())
    }

    pub(super) async fn delivery(
        &mut self,
        lab: &Playground,
        c: &Value,
        op: &str,
        i: usize,
    ) -> Result<String> {
        Ok(match op {
            "ref-feed-open" => {
                self.reopen().await?;
                "Opened the guest’s saved subscription.".into()
            }
            "ref-feed-next" => {
                let budget = c["budget"].as_u64().unwrap_or(65536).clamp(1024, 1_048_576) as u32;
                if self.next_page(budget).await? {
                    "The reader reached the end of this update.".into()
                } else {
                    "A partial page was persisted. Follow again to continue.".into()
                }
            }
            "ref-feed-sync" => {
                self.catch_up().await?;
                "The guest applied the remaining pages.".into()
            }
            "ref-feed-captions" => {
                self.captions(i).await?;
                "Appended and followed eight caption changes.".into()
            }
            "ref-feed-ack" => {
                let sub = self.subscription.as_ref().ok_or("Follow a page first")?;
                sub.acknowledge(&self.guest).await?;
                format!(
                    "Acknowledged cut {}, part {}.",
                    sub.progress().cut,
                    sub.progress().part
                )
            }
            "ref-feed-import" => {
                let count = c["count"].as_u64().unwrap_or(3).clamp(2, 10) as usize;
                self.bulk(i, count).await?;
                format!(
                    "Added {count} notes to {}. Follow the guest feed to see them.",
                    self.album(i)?.name
                )
            }
            "ref-feed-cancel" => {
                self.cancel(i).await?;
                "Withdrew a staged link before releasing its key. The draft stayed private.".into()
            }
            "ref-feed-recover" | "ref-feed-archive" => {
                let position = self.recover(lab, op.ends_with("-archive")).await?;
                format!(
                    "Phone located the signed enrollment and rebuilt the same history through event {position}."
                )
            }
            _ => return Err("Unknown reader action".into()),
        })
    }
}
