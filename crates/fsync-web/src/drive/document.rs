//! Structured rich document calls. Anonymous sessions only get the read path.
use fsync_client::{
    Error, NodeId, SpaceId,
    document::{Document, Edit, Frontier},
    live::cursor::{Channel, Participant, Update},
};
use serde_json::{Value, json};

use super::{Drive, Session};

impl Drive {
    pub(super) fn cursor_list(&self, peers: Vec<Participant>) -> Result<Value, Error> {
        let devices = self.device()?.devices();
        Ok(Value::Array(
            peers
                .into_iter()
                .map(|peer| {
                    // A different account sees a short editor identifier. Never
                    // transmit a private device label or account name as presence.
                    json!({
                        "device":peer.device,
                        "label":devices.cached_label(peer.device),
                        "selection":peer.selection,
                        "legacy":peer.legacy,
                    })
                })
                .collect(),
        ))
    }

    async fn open_doc(&self, space: SpaceId, node: NodeId) -> Result<Document, Error> {
        match &self.session {
            Session::Link(link) if link.space_id() == space => link.document(node).await,
            Session::Link(_) => Err(Error::NotFound),
            Session::Device(_) => self.node(space, node).await?.document().await,
        }
    }
    pub(super) async fn doc_state(
        &self,
        space: SpaceId,
        node: NodeId,
        tag: Option<&str>,
    ) -> Result<Value, Error> {
        let doc = self.open_doc(space, node).await?;
        let content = match tag {
            Some(name) => doc.at_tag(name).await?,
            None => doc.read().await?,
        };
        let mut image = serde_json::to_value(&content)
            .map_err(|_| Error::Protocol("Could not display this document".into()))?;
        image["tags"] = json!(doc.tags().await?);
        image["presence"] = if matches!(&self.session, Session::Device(_)) && tag.is_none() {
            Channel::document(&self.space(space).await?, node)
                .read()
                .and_then(|peers| self.cursor_list(peers))
                .unwrap_or_else(|_| json!([]))
        } else {
            json!([])
        };
        Ok(image)
    }
    pub(super) async fn edit_doc(
        &self,
        space: SpaceId,
        node: NodeId,
        frontier: std::collections::BTreeMap<String, i32>,
        edits: Vec<Edit>,
    ) -> Result<Value, Error> {
        let doc = self.node(space, node).await?.document().await?;
        // Internally tagged Serde enums buffer JSON object keys as strings.
        // Never round-trip a Loro peer through a JavaScript number.
        let frontier = frontier
            .into_iter()
            .map(|(key, count)| {
                let peer = key
                    .parse::<u64>()
                    .ok()
                    .filter(|p| p.to_string() == key)
                    .ok_or_else(|| Error::InvalidArgument("Invalid document cursor".into()))?;
                Ok((peer, count))
            })
            .collect::<Result<Frontier, Error>>()?;
        let edited = doc.edit_at(&frontier, &edits).await?;
        // The edit is in the durable outbox from here on. Reporting a failed
        // read as a failed edit would make the editor insert it again, so
        // return the frontier alone and let it fetch the content later.
        let mut state = self
            .doc_state(space, node, None)
            .await
            .unwrap_or_else(|_| json!({}));
        state["editedFrontier"] = json!(edited);
        Ok(state)
    }
    pub(super) async fn doc_presence(
        &self,
        space: SpaceId,
        node: NodeId,
        update: Update,
    ) -> Result<Value, Error> {
        let s = self.device()?.space_by_id(space).await?;
        self.cursor_list(Channel::document(&s, node).update(update).await?)
    }
}
