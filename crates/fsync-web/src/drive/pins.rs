//! Local, device-only selections for the Drive worker.
use fsync_client::{Error, NodeInfo, PinInfo, PinState, SpaceId};
use serde_json::{Value, json};

use super::Drive;

pub(super) fn state(s: PinState) -> &'static str {
    match s {
        PinState::Ready => "ready",
        PinState::Refreshing => "refreshing",
        PinState::StorageFull => "storageFull",
        PinState::TooLarge => "tooLarge",
        PinState::Unavailable => "unavailable",
    }
}

pub(super) fn summary(p: PinInfo) -> Value {
    json!({"space":p.space, "node":p.node, "files":p.files, "documents":p.documents, "bytes":p.bytes,
        "skipped":p.skipped, "state":state(p.state)})
}

impl Drive {
    pub(super) fn entry_in(&self, space: SpaceId, n: &NodeInfo) -> Value {
        let mut entry = self.entry(n);
        if let Ok(device) = self.device()
            && let Some(pin) = device.pin_status(space, n.id)
        {
            entry["pin"] = json!({"direct":pin.direct, "state":state(pin.state)});
        }
        entry
    }

    async fn saved_entry(&self, p: PinInfo) -> Result<Value, Error> {
        let node = self.node(p.space, p.node).await?;
        if node.path().await?.is_none() {
            return Err(Error::NotFound);
        }
        let info = self.directory(p.space).await?.entry(p.node).await?;
        if info.deleted || info.moved_out || self.device()?.pin_status(p.space, p.node).is_none() {
            return Err(Error::NotFound);
        }
        Ok(self.entry_in(p.space, &info))
    }

    pub(super) async fn offline(&self) -> Result<Value, Error> {
        let device = self.device()?;
        let mut items = Vec::new();
        // Resolve selected IDs individually. An offline directory scan would
        // require unrelated pages. A missing entry can still be unpinned by ID.
        for pin in device.pins()? {
            let mut item = summary(pin);
            item["entry"] = self.saved_entry(pin).await.unwrap_or(Value::Null);
            items.push(item);
        }
        let (used, limit) = device.pin_usage();
        let databases: Vec<_> = device.stream_pins()?.into_iter().filter_map(|p| {
            let name = p.name.strip_prefix("org.fsync.sqlite/")?;
            Some(json!({"space":p.space, "name":name, "version":p.version, "state":state(p.state),
                "bytes":p.bytes, "events":p.events}))
        }).collect();
        Ok(json!({"items":items,"databases":databases, "used":used, "limit":limit}))
    }
}
