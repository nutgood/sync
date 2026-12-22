//! The SDK hands applications snapshots of provisional ops. It never sends
//! them to the durable reducer or a document's persisted update list.
use fsync_proto::codec::Bytes;
use fsync_proto::ids::NodeTag;
use fsync_proto::live::LivePlain;
use fsync_proto::op::{PayloadBody, PayloadHeader, check_header, payload_bytes, unpad_payload};
use fsync_tree::payload;

use super::{Access, LiveOp, LiveOps, LiveUpdate, MAX_CT, access};
use crate::{Error, Space};

const MAX_OPS: usize = 256;

fn tag(c: &Access, header: &PayloadHeader, body: &PayloadBody) -> Option<NodeTag> {
    let policy = &c.view.state;
    if !header.takes_effect(policy.min_engine_at(policy.len(), &header.engine)) {
        return None;
    }
    let node = match body {
        PayloadBody::Tree(b) => Some(payload::decode_tree(b.as_bytes()).ok()?.node()),
        PayloadBody::Meta(b) => Some(payload::decode_meta(b.as_bytes()).ok()?.node),
        PayloadBody::Doc(_) | PayloadBody::Snapshot(_) => header.doc_id,
        _ => body.node_id(),
    };
    Some(node.map_or_else(NodeTag::default, |id| {
        crate::log::apply::node_tag(&c.keys, &id)
    }))
}

pub(super) fn valid(c: &Access, ops: &LiveOps) -> bool {
    if ops.until_device_seq == 0 || ops.ops.is_empty() || ops.ops.len() > MAX_OPS {
        return false;
    }
    let mut total = 0usize;
    for op in &ops.ops {
        total = total.saturating_add(op.payload.len());
        if total > MAX_CT {
            return false;
        }
        let Ok((h, body)) = unpad_payload(&op.payload, op.kind) else {
            return false;
        };
        if tag(c, &h, &body) != Some(op.node_tag) || payload_bytes(&h, &body) != op.payload.0 {
            return false;
        }
    }
    true
}

impl Space {
    /// Build a live operation from canonical payload data. The current space
    /// tag key stays inside the client. This does not schedule a durable edit.
    pub fn live_op(&self, header: &PayloadHeader, body: &PayloadBody) -> Result<LiveOp, Error> {
        let c = access(&self.inner, self.id, true)?;
        let kind = body.kind();
        check_header(header, body, kind)
            .map_err(|_| Error::InvalidArgument("Invalid live payload header.".into()))?;
        let node_tag = tag(&c, header, body)
            .ok_or_else(|| Error::InvalidArgument("Invalid live payload body.".into()))?;
        let payload = Bytes(payload_bytes(header, body));
        if payload.len() > MAX_CT {
            return Err(Error::InvalidArgument(
                "Live operation is too large.".into(),
            ));
        }
        Ok(LiveOp {
            kind,
            payload,
            node_tag,
        })
    }

    /// Next unsigned device sequence in this space, useful as a provisional
    /// commit boundary when the application serializes its edits. It is a
    /// hint, not a reservation. Concurrent writes may sign that position first.
    pub fn next_live_sequence(&self) -> Result<u64, Error> {
        let c = access(&self.inner, self.id, true)?;
        c.cell
            .rec
            .borrow()
            .device_seq
            .checked_add(1)
            .ok_or_else(|| Error::Protocol("device sequence exhausted".into()))
    }

    /// Best-effort encrypted, provisional updates for other live subscribers.
    /// Returns false when unavailable. Always submit the actual updates via
    /// the usual durable API, even if this returns true.
    pub async fn send_live_ops(&self, ops: LiveOps) -> Result<bool, Error> {
        self.enqueue_live(LivePlain::Ops(ops), None).await
    }

    /// Uncommitted remote updates, oldest first. Refresh on `Event::LiveChanged`.
    /// The list excludes revoked or expired devices, committed batches and
    /// anything more than five seconds old. Never store or trust these edits.
    pub fn live_ops(&self) -> Result<Vec<LiveUpdate>, Error> {
        access(&self.inner, self.id, false)?;
        let state = &self.inner.live;
        state.prune(&self.inner);
        Ok(state
            .updates
            .borrow()
            .iter()
            .filter(|p| p.space == self.id)
            .map(|p| p.value.clone())
            .collect())
    }
}
