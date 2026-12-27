//! Sharing decisions, anonymous links and a reproducible contention experiment.
use crate::{CLIENT, NAMESPACE, ORIGIN, Playground, Result, Time, identity::account};
use fsync_client::{
    AccountStatus, Delivery, Host, Invitation, LinkRights, MemoryStore, PutSource, Role, ShareLink,
    ShareOptions, Space, Sync, SyncConfig,
};
use serde_json::{Value, json};
use tokio::sync::Mutex;

#[derive(Default)]
pub struct Sharing {
    invite: Mutex<Option<Invitation>>,
    link: Mutex<Option<ShareLink>>,
}

async fn put(space: &Space, path: &str, body: &str) -> Result<()> {
    space
        .put(
            path,
            PutSource::Bytes(body.as_bytes().to_vec()),
            Default::default(),
        )
        .await?;
    Ok(())
}

pub(crate) fn role(c: &Value) -> Role {
    match c["role"].as_str() {
        Some("reader") => Role::Reader,
        Some("admin") => Role::Admin,
        _ => Role::Writer,
    }
}

impl Playground {
    // The phone really changes the server head three times. Releasing each
    // parked HTTP request makes the normal SDK detect and handle contention.
    async fn contested(&self, space: &Space, opts: ShareOptions) -> Result<Invitation> {
        let phone = &self.devices[1].sync;
        let remote = phone.space_by_id(space.id()).await?;
        let gate = &self.devices[0].wire.link.gate;
        let (tx, mut requests) = tokio::sync::mpsc::unbounded_channel();
        *gate.borrow_mut() = Some(tx);
        let promotion = async {
            let invite = space.share("/team", opts).await;
            gate.borrow_mut().take();
            Ok::<_, Box<dyn std::error::Error>>(invite?)
        };
        let writes = async {
            for n in 1..=3 {
                let Some(release) = requests.recv().await else {
                    break;
                };
                put(&remote, &format!("/private-{n}.txt"), "Only in the parent").await?;
                phone.flush().await?;
                let _ = release.send(());
            }
            gate.borrow_mut().take();
            Ok(())
        };
        let result = futures::future::try_join(promotion, writes).await;
        gate.borrow_mut().take();
        Ok(result?.0)
    }

    async fn new_invite(&self, c: &Value) -> Result<Value> {
        let owner = &self.devices[0].sync;
        let phone = &self.devices[1].sync;
        let guest = &self.devices[2].sync;
        if !matches!(guest.account_status(), AccountStatus::Ready { .. }) {
            Self::signup(guest).await?;
        }
        let space = owner.create_space("Trip plans").await?;
        let mut tx = space.tx();
        for (path, body) in [
            ("/team/plan.txt", "Day one"),
            ("/private.txt", "Only in the parent"),
        ] {
            tx.put(
                path,
                PutSource::Bytes(body.as_bytes().to_vec()),
                Default::default(),
            )
            .await?;
        }
        tx.commit().await?;
        owner.flush().await?;
        phone.flush().await?;
        let opts = ShareOptions {
            to_email: "sam@example.org".into(),
            role: role(c),
            with_history: c["history"] == true,
            delivery: if c["direct"] == true {
                Delivery::SelfDelivered
            } else {
                Delivery::Instance
            },
            expires_in_ms: None,
        };
        let invite = if c["race"] == true {
            self.contested(&space, opts).await?
        } else {
            space.share("/team", opts).await?
        };
        let delivered = self
            .mailbox
            .take()
            .into_iter()
            .any(|m| m.to == "sam@example.org" && m.text.contains(&invite.invite_id.to_hex()));
        // The link (including its secret, when present) stays between the
        // two demo clients in the worker. No link is sent to a real inbox.
        let out = json!({"delivered":delivered,"direct":invite.link.contains('#'),"parent":space.id(),"space":invite.space_id,"id":invite.invite_id,
            "role":role(c).as_str(),"history":c["history"]==true,"recipient":account(guest)?});
        *self.sharing.invite.lock().await = Some(invite);
        Ok(out)
    }

    pub(super) async fn share(&self, c: &Value, op: &str) -> Result<Value> {
        let owner = &self.devices[0].sync;
        let guest = &self.devices[2].sync;
        match op {
            "share-invite" => return self.new_invite(c).await,
            "share-link" => {
                let space = owner.create_space("Public links").await?;
                let text = c["text"].as_str().unwrap_or("A note for visitors.");
                put(&space, "/welcome.txt", text).await?;
                owner.flush().await?;
                let file = space.node("/welcome.txt").await?.ok_or("Missing file")?;
                let link = file.share_link(LinkRights::Read).await?;
                owner.flush().await?;
                let out = json!({"space":link.space_id,"parent":space.id()});
                *self.sharing.link.lock().await = Some(link);
                return Ok(out);
            }
            "share-link-read" | "share-link-revoke" => {
                let slot = self.sharing.link.lock().await;
                let link = slot.as_ref().ok_or("Create a demo link first")?;
                if op == "share-link-revoke" {
                    let space = owner.space_by_id(link.space_id).await?;
                    space.remove_link(link.member).await?;
                    owner.flush().await?;
                    return Ok(json!({"revoked":true}));
                }
                let config = SyncConfig::new(ORIGIN, NAMESPACE, CLIENT, "Visitor");
                let host = Host::new(
                    self.wire("Visitor"),
                    MemoryStore::new(),
                    Time(self.clock.clone()),
                );
                let opened = Sync::open_link(config, host, &link.url).await?;
                let bytes = opened.read_all("/").await?;
                return Ok(
                    json!({"text":String::from_utf8_lossy(&bytes),"bytes":bytes.len(),"space":opened.space_id()}),
                );
            }
            _ => {}
        }
        let invite = self
            .sharing
            .invite
            .lock()
            .await
            .clone()
            .ok_or("Send an invitation first")?;
        let id = invite.invite_id;
        let sid = invite.space_id;
        let shared = owner.space_by_id(sid).await?;
        match op {
            "share-inspect" => {
                let delivered = guest.invitations().await?.iter().any(|i| i.invite_id == id);
                let details = guest.inspect_invite(&invite.link).await?;
                return Ok(json!({"found":delivered,"role":details.role.as_str()}));
            }
            "share-accept" => {
                let target = guest.accept_invite(&invite.link, None).await?;
                if target != sid {
                    return Err("Invitation target changed".into());
                }
                let request = shared
                    .invites()
                    .await?
                    .into_iter()
                    .find(|i| i.invite_id == id)
                    .ok_or("No acceptance found")?;
                let who = shared.invite_recipient(id).await?;
                if who != account(guest)? {
                    return Err("Check the recipient".into());
                }
                // In this exercise both people are present. Compare the
                // account from the verified reply with Sam's actual account.
                // No account ID comes from an email address.
                let me = account(owner)?;
                let checked = fsync_client::safety_number(&me, &who);
                let present = fsync_client::safety_number(&account(guest)?, &me);
                return Ok(json!({
                    "recipient":who, "status":request.status, "history":request.with_history,
                    "checked":checked, "present":present
                }));
            }
            "share-complete" => {
                if c["keep_draft"] != true {
                    put(&shared, "/plan.txt", "Day two").await?;
                    owner.flush().await?;
                }
                shared.complete_invite_for(id, account(guest)?).await?;
                owner.flush().await?;
                guest.flush().await?;
                self.devices[1].sync.flush().await?;
            }
            "share-safety" => {
                let other = guest.space_by_id(sid).await?;
                let me = account(owner)?;
                let sam = account(guest)?;
                let laptop = shared
                    .members()
                    .await?
                    .into_iter()
                    .find(|m| m.member.0 == sam.0)
                    .and_then(|m| m.safety_number)
                    .ok_or("The laptop cannot find Sam in this folder")?;
                let guest = other
                    .members()
                    .await?
                    .into_iter()
                    .find(|m| m.member.0 == me.0)
                    .and_then(|m| m.safety_number)
                    .ok_or("Sam cannot find the owner in this folder")?;
                return Ok(json!({"laptop":laptop,"sam":guest}));
            }
            "share-cancel" => {
                shared.cancel_invite(id).await?;
                return Ok(json!({"cancelled":true}));
            }
            "share-budget" => {
                shared
                    .set_writer_limit(account(guest)?, c["bytes"].as_u64())
                    .await?;
                owner.flush().await?;
                guest.flush().await?;
                return Ok(serde_json::to_value(shared.usage().await?)?);
            }
            "share-role" => {
                shared.set_role(account(guest)?, role(c)).await?;
                owner.flush().await?;
                guest.flush().await?;
            }
            "share-remove" => {
                shared.remove_member(account(guest)?).await?;
                owner.flush().await?;
                return Ok(json!({"removed":true,"members":shared.members().await?.len()}));
            }
            "share-reply" => {
                let other = guest.space_by_id(sid).await?;
                put(
                    &other,
                    "/reply.txt",
                    c["text"].as_str().unwrap_or("See you there."),
                )
                .await?;
                guest.flush().await?;
                owner.flush().await?;
                let result = shared
                    .node("/reply.txt")
                    .await?
                    .ok_or("No reply yet")?
                    .read_all()
                    .await?;
                return Ok(json!({"received":String::from_utf8_lossy(&result)}));
            }
            "share-check" => guest.flush().await?,
            _ => return Err("Unknown sharing operation".into()),
        }
        let other = guest.space_by_id(sid).await?;
        let read = other
            .node("/plan.txt")
            .await?
            .ok_or("Sam did not receive the plan")?;
        let plan = shared.node("/plan.txt").await?.ok_or("Missing plan")?;
        let data = read.read_all().await?;
        let entries = shared.members().await?;
        let members=entries.iter().map(|m|json!({"role":m.role.as_str(),"inherited":m.inherited,"checkpointer":m.checkpointer})).collect::<Vec<_>>();
        Ok(
            json!({"text":String::from_utf8_lossy(&data),"versions":read.versions().await?.len(),
            "ownerVersions":plan.versions().await?.len(),"privateVisible":other.node("/private.txt").await?.is_some(),
            "members":members,"space":sid}),
        )
    }
}
