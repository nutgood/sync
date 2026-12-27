//! The publisher and the reader have separate reference libraries. Resolve
//! the reader's actual access paths again after each change, even after unlink.
mod delivery;
use crate::{Playground, Result, files, identity::account, trace::digest};
use base64::{Engine, engine::general_purpose::STANDARD};
use fsync_client::{
    AccountStatus, Delivery, PutSource, Role, ShareOptions, SpaceId, Sync,
    references::{
        Approval, Endpoint, Library, LinkKey, Path, ReadState, Recipient, RefId, Sharing,
        Subscription,
    },
};
use fsync_proto::ids::Hash32;
use serde_json::{Value, json};

struct Album {
    name: &'static str,
    space: SpaceId,
    endpoint: Endpoint,
    link: LinkKey,
    active: bool,
    caption: String,
    member: bool,
}

pub struct Albums {
    publisher: Library,
    guest: Library,
    photo: Endpoint,
    revision: Hash32,
    albums: Vec<Album>,
    policy: RefId,
    direct: Option<Path>,
    direct_active: bool,
    trashed: bool,
    subscription: Option<Subscription>,
    imported: usize,
}

async fn audience(owner: &Sync, guest: &Sync, name: &str) -> Result<SpaceId> {
    let space = owner.create_space(name).await?;
    owner.flush().await?;
    let invitation = space
        .share(
            "/",
            ShareOptions {
                to_email: "sam@example.org".into(),
                role: Role::Reader,
                delivery: Delivery::Instance,
                with_history: true,
                expires_in_ms: None,
            },
        )
        .await?;
    let joined = guest.accept_invite(&invitation.link, None).await?;
    if joined != space.id() {
        return Err("Reader joined the wrong collection".into());
    }
    space
        .complete_invite_for(invitation.invite_id, account(guest)?)
        .await?;
    owner.flush().await?;
    guest.flush().await?;
    Ok(space.id())
}

impl Album {
    fn path(&self) -> Path {
        Path {
            kind: Recipient::Link,
            id: self.link.id,
        }
    }
}

impl Albums {
    fn album(&self, i: usize) -> Result<&Album> {
        self.albums.get(i).ok_or_else(|| "Select an album".into())
    }
    fn path(&self, i: usize) -> Result<Path> {
        if i == 2 {
            return self
                .direct
                .clone()
                .ok_or_else(|| "Create a direct grant first".into());
        }
        Ok(self.album(i)?.path())
    }
    async fn probe(&self, path: &Path) -> Value {
        match self
            .guest
            .read(&self.photo, self.revision, Some(path))
            .await
        {
            Ok(ReadState::Available(file)) => {
                json!({"state":"available","title":String::from_utf8_lossy(&file.metadata),
                "manifest":file.media.map(|m|m.manifest)})
            }
            Ok(ReadState::Preparing) => json!({"state":"preparing"}),
            Err(e) => json!({"state":"unavailable","reason":e.to_string()}),
        }
    }
    async fn report(&self) -> Result<Value> {
        let mut items = vec![];
        for album in &self.albums {
            let count = self
                .publisher
                .links_in(&album.endpoint, self.policy)
                .count()
                .await?;
            let caption = if album.active {
                let raw = self
                    .publisher
                    .link_attributes(&album.link)?
                    .ok_or("Could not read caption")?;
                Some(String::from_utf8(raw)?)
            } else {
                None
            };
            items.push(json!({"name":album.name,"id":album.endpoint.id,"space":album.space,"links":count,
                "member":album.member,"active":album.active,"link":album.link.id,"caption":caption,"reader":self.probe(&album.path()).await}));
        }
        let mut out = json!({"albums":items,"id":self.photo.id,"incarnation":self.photo.incarnation,
            "feed":self.feed(),"published":self.publisher.position(),"imported":self.imported,
            "library":self.publisher.scope().library,"revision":self.revision,"policy":self.policy,"trashed":self.trashed});
        if !self.trashed {
            let ReadState::Available(file) = self
                .publisher
                .read(&self.photo, self.revision, None)
                .await?
            else {
                return Err("Waiting for the owner key".into());
            };
            out["title"] = json!(String::from_utf8_lossy(&file.metadata));
            if let Some(media) = file.media {
                out["manifest"] = json!(media.manifest);
                out["bytes"] = json!(media.size);
            }
        }
        if let Some(path) = &self.direct {
            out["direct"] =
                json!({"id":path.id,"active":self.direct_active,"reader":self.probe(path).await});
        }
        Ok(out)
    }
}

impl Playground {
    async fn open_library(&self, c: &Value) -> Result<Albums> {
        let owner = &self.devices[0].sync;
        let sam = &self.devices[2].sync;
        if !matches!(sam.account_status(), AccountStatus::Ready { .. }) {
            Self::signup(sam).await?;
        }
        let data = files::bytes(c)?;
        if data.is_empty() {
            return Err("Choose an object to publish".into());
        }
        let family = audience(owner, sam, "Family").await?;
        let vacation = audience(owner, sam, "Vacation").await?;
        let source = owner.create_space("Private library").await?;
        source.flush().await?;
        let title = c["title"].as_str().unwrap_or("Morning light");
        let plan = json!({"asset":hex::encode(blake3::hash(&data).as_bytes()),"title":title,
            "audiences":[family,vacation],"reader":account(sam)?,"disclosure":"current and future members"});
        let mut publisher = owner
            .create_reference_library(
                &source,
                Approval {
                    migration: Hash32(*blake3::hash(&serde_json::to_vec(&plan)?).as_bytes()),
                    confidentiality: source.confidentiality()?,
                    retention_ms: 86_400_000,
                },
            )
            .await?;
        let guest = sam.reference_library(publisher.scope())?;
        let policy = publisher
            .declare(Sharing::CurrentAndFutureMembers, vec![])
            .await?;
        let photo = publisher
            .create_file(
                PutSource::Bytes(data),
                c["mime"].as_str().unwrap_or("application/octet-stream"),
                title.as_bytes(),
            )
            .await?;
        let revision = publisher.revision(&photo)?;
        let mut albums = Vec::new();
        for (space, name, caption) in [
            (family, "Family", "Before breakfast"),
            (vacation, "Vacation", "First hike"),
        ] {
            let endpoint = publisher.collection(space, name.as_bytes()).await?;
            let link = publisher
                .link(policy, &endpoint, &photo, caption.as_bytes(), vec![])
                .await?;
            albums.push(Album {
                name,
                space,
                endpoint,
                link,
                caption: caption.into(),
                member: true,
                active: true,
            });
        }
        Ok(Albums {
            publisher,
            guest,
            photo,
            revision,
            albums,
            policy,
            direct: None,
            direct_active: false,
            trashed: false,
            subscription: None,
            imported: 0,
        })
    }

    pub(super) async fn references(&self, c: &Value, op: &str) -> Result<Value> {
        let mut slot = self.albums.lock().await;
        if op == "ref-open" {
            *slot = Some(self.open_library(c).await?);
        }
        let store = slot.as_mut().ok_or("Create a reference library first")?;
        let i = c["index"].as_u64().unwrap_or_default() as usize;
        let text = c["text"].as_str().unwrap_or_default();
        if op == "ref-read" {
            let path = store.path(i)?;
            let ReadState::Available(file) = store
                .guest
                .read(&store.photo, store.revision, Some(&path))
                .await?
            else {
                return Err("File key pending".into());
            };
            let size = file.media.as_ref().ok_or("This object has no file")?.size;
            let start = c["start"].as_u64().unwrap_or_default();
            let end = c["end"].as_u64().unwrap_or(size);
            let data = store.guest.read_range(&file, start..end).await?;
            return Ok(
                json!({"bytes":data.len(),"digest":digest(&data),"start":start,"end":end,
                "base64":STANDARD.encode(&data),"hex":hex::encode(&data[..data.len().min(64)])}),
            );
        }
        if op.starts_with("ref-feed-") {
            let note = store.delivery(self, c, op, i).await?;
            let mut report = store.report().await?;
            report["note"] = Value::String(note);
            return Ok(report);
        }
        let publisher = &mut store.publisher;
        let object = &store.photo;
        match op {
            "ref-open" | "ref-probe" => {}
            "ref-checkpoint" => {
                publisher.checkpoint().await?;
            }
            "ref-title" => {
                publisher.update(object, text.as_bytes()).await?;
            }
            "ref-replace" => {
                publisher
                    .replace_file(
                        object,
                        PutSource::Bytes(files::bytes(c)?),
                        c["mime"].as_str().unwrap_or("application/octet-stream"),
                        text.as_bytes(),
                    )
                    .await?;
            }
            "ref-trash" => {
                publisher.trash(object).await?;
                store.trashed = true;
                for album in &mut store.albums {
                    album.active = false;
                }
                store.direct_active = false;
            }
            "ref-restore" => {
                store.photo = publisher.restore(object).await?;
                store.trashed = false;
            }
            "ref-grant" => {
                store.direct = Some(publisher.grant(object, store.albums[0].space).await?);
                store.direct_active = true;
            }
            "ref-revoke" => {
                publisher
                    .revoke(store.direct.as_ref().ok_or("Grant access first")?)
                    .await?;
                store.direct_active = false;
            }
            _ => {
                let album = store.albums.get_mut(i).ok_or("Choose a collection")?;
                match op {
                    "ref-link" => {
                        album.link = publisher
                            .link(
                                store.policy,
                                &album.endpoint,
                                object,
                                album.caption.as_bytes(),
                                vec![],
                            )
                            .await?;
                        album.active = true;
                    }
                    "ref-unlink" => {
                        publisher.unlink(&album.link).await?;
                        album.active = false;
                    }
                    "ref-caption" => {
                        publisher
                            .annotate(&album.link, text.as_bytes(), vec![])
                            .await?;
                        album.caption = text.into();
                    }
                    "ref-remove-member" => {
                        let owner = &self.devices[0].sync;
                        let sam = &self.devices[2].sync;
                        owner
                            .space_by_id(album.space)
                            .await?
                            .remove_member(account(sam)?)
                            .await?;
                        owner.flush().await?;
                        album.member = false;
                        store.subscription = None;
                        publisher.refresh().await?;
                        while publisher.provision(album.space, 32).await?.more {}
                        sam.flush().await?;
                    }
                    _ => return Err("Unknown reference action".into()),
                }
            }
        }
        if !store.trashed {
            store.revision = publisher.revision(&store.photo)?
        }
        store.report().await
    }
}
