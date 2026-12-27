//! Two independent SDK documents. The page can keep editing the revision
//! which was on screen while a peer's change arrives over the live channel.
use crate::{Device, Playground, Result};
use fsync_client::{
    NodeId, SpaceId, Sync,
    document::{Document, Edit, Frontier, Style},
    live::cursor::{Channel, Selection, Update},
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

fn revision(text: &str) -> [u8; 16] {
    let mut bytes = [0; 16];
    bytes.copy_from_slice(&Sha256::digest(text.as_bytes())[..16]);
    bytes
}

async fn resolve(sync: &Sync, id: SpaceId, node: NodeId) -> Result<Document> {
    Ok(sync
        .space_by_id(id)
        .await?
        .node_by_id(node)
        .await?
        .ok_or("The document has not reached this device yet")?
        .document()
        .await?)
}

pub(super) async fn read(sync: &Sync, id: SpaceId, node: NodeId) -> Result<Value> {
    let doc = resolve(sync, id, node).await?;
    let content = doc.read().await?;
    let text = content.text();
    let expected = revision(&text);
    let live = Channel::document(&doc.node().space(), node);
    let peers=live.read()?.into_iter().map(|p|{
        let selection=p.selection.filter(|s|s.revision==expected);
        json!({"device":p.device,"anchor":selection.map(|s|s.anchor),"focus":selection.map(|s|s.focus)})
    }).collect::<Vec<_>>();
    Ok(
        json!({"node":node,"space":id,"text":text,"content":content,"tags":doc.tags().await?,"peers":peers}),
    )
}

impl Playground {
    pub(super) async fn document(&self, d: &Device, c: &Value, op: &str) -> Result<Value> {
        let text = c["text"].as_str().unwrap_or_default();
        if op == "doc-close" {
            self.watch.set(None);
            return Ok(json!({}));
        }
        if op == "doc-open" {
            let space = self.selected(d, c).await?;
            let doc = if c["node"].is_string() {
                crate::files::node(&space, c).await?.document().await?
            } else {
                let path = c["path"].as_str().unwrap_or("/Field notes");
                let create = space.node(path).await?.is_none();
                let doc = space.doc(path).await?;
                if create && c["empty"] != true {
                    doc.edit(&[
                        Edit::Splice {
                            at: 0,
                            delete: 0,
                            insert: "Sunrise 🌅".into(),
                        },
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
                    doc.tag("Itinerary").await?;
                }
                doc
            };
            self.watch
                .set(Some((doc.node().space().id(), doc.node().id())));
            return Ok(json!({"node":doc.node().id(),"space":doc.node().space().id()}));
        }
        let (space, node) = self.watch.get().ok_or("Choose a document first")?;
        let doc = resolve(&d.sync, space, node).await?;
        let base = || -> Result<Frontier> { Ok(serde_json::from_value(c["base"].clone())?) };
        let frontier = match op {
            "doc-edit" => doc.edit_text_at(&base()?, text).await?,
            "doc-change" => {
                let edits: Vec<Edit> = serde_json::from_value(c["edits"].clone())?;
                doc.edit_at(&base()?, &edits).await?
            }
            "doc-restore" => doc.restore(text).await?,
            "doc-tag" => {
                doc.tag(text).await?;
                return Ok(json!({"saved":text}));
            }
            "doc-read-tag" => return Ok(serde_json::to_value(doc.at_tag(text).await?)?),
            "doc-read-at" => return Ok(serde_json::to_value(doc.read_at(&base()?).await?)?),
            "doc-observe" => {
                // Wait for delivery, not just the sender's successful return.
                // As in the editor, only display a selection on matching text.
                let channel = Channel::document(&doc.node().space(), node);
                let expected = revision(&doc.read().await?.text());
                for _ in 0..250 {
                    for peer in channel.read()? {
                        if let Some(sel) = peer.selection
                            && sel.revision == expected
                        {
                            return Ok(
                                json!({"device":peer.device,"anchor":sel.anchor,"focus":sel.focus}),
                            );
                        }
                    }
                    crate::network::sleep(20).await;
                }
                return Err("The other cursor did not arrive. Check that both devices have the same text and a live connection.".into());
            }
            "doc-cursor" => {
                let live = Channel::document(&doc.node().space(), node);
                let update = if c["leave"] == true {
                    Update::Leave
                } else {
                    let length = text.chars().count() as u64;
                    let pos =
                        |field: &str| c[field].as_u64().unwrap_or_default().min(length) as u32;
                    Update::Show {
                        selection: Some(Selection {
                            revision: revision(text),
                            anchor: pos("anchor"),
                            focus: pos("focus"),
                        }),
                    }
                };
                live.update(update).await?;
                return Ok(json!({}));
            }
            "doc-copy" => {
                let dest = self.selected(d, c).await?;
                let folder = dest.node("/").await?.ok_or("Missing destination folder")?;
                let (expected, _) = doc.read_revision().await?;
                let copy = doc
                    .copy_to(expected, &folder, text, fsync_client::Confidentiality::E2ee)
                    .await?;
                return Ok(json!({"node":copy.node().id()}));
            }
            _ => return Err("Unknown document command".into()),
        };
        Ok(json!({"frontier":frontier}))
    }
}
