//! Verify and open the opaque journal entries of an immutable tree view.
//! A history break selects a different index key. Ordinary rotations keep
//! the same slot and thus the same compaction and cursor semantics.
use std::rc::Rc;

use fsync_proto::codec::Decoder;
use fsync_proto::ids::{MemberId, SpaceId};
use fsync_proto::keyring::{History, KeyringBody, MemberBody, WrapType};
use fsync_proto::op::{OpEnvelope, PayloadBody};
use fsync_tree::journal::{Header, Record, Stream};
use fsync_tree::{ROOT, payload};

use super::{Entry, EventLog, StreamReader, history, period, slot};
use crate::blobs::{BlobRef, NAME};
use crate::inner::{KeyringView, SpaceCell};
use crate::keyring::keys::{Deriver, epoch_body};
use crate::tree::{ProvTree, VerifiedTree, terr};
use crate::{Error, Space};

#[derive(Clone)]
pub(super) struct Window {
    index: Stream,
    epoch: u32,
    floor: u64,
    end: u64,
}

pub(super) struct Indexed {
    pub(super) entry: Entry,
    object: Option<BlobRef>,
}

fn invalid() -> Error {
    Error::FaultyWriter("Invalid retained application event".into())
}

/// Missing history is expected only where the signed keyring withholds a
/// bridge. A bridge addressed to this member that fails to open is an error.
fn no_bridge(keys: &Deriver<'_>, view: &KeyringView, space: SpaceId, epoch: u32) -> bool {
    if keys.bridge_key_of(&space, epoch).is_some() {
        return false;
    }
    let Some((_, body)) = epoch_body(view, epoch) else {
        return false;
    };
    let Some(History::Bridge { wraps, .. }) = body.history.as_ref() else {
        return false;
    };
    let member = keys
        .id
        .as_ref()
        .map(|id| MemberId::from(id.account_id()))
        .or_else(|| keys.inner.link.borrow().as_ref().map(|link| link.link_id));
    let Some(member) = member else {
        return false;
    };
    !wraps.iter().any(|wrap| wrap.member == member)
        && !view.entries.iter().any(|entry| {
            matches!(&entry.body,
            KeyringBody::Member(MemberBody::Add(add))
            if add.record.member == member && add.wraps.iter().any(|wrap| {
                wrap.epoch == epoch && wrap.r#type == WrapType::Bridge
            }))
        })
}

impl Indexed {
    pub(super) fn new(seq: u64, h: Header, data: Vec<u8>, pending: bool) -> Result<Self, Error> {
        let object = if h.object && h.stream.name() != NAME {
            let r = BlobRef::from_bytes(&data).map_err(|_| invalid())?;
            if !r.validate_event() {
                return Err(invalid());
            }
            Some(r)
        } else {
            None
        };
        Ok(Self {
            entry: Entry {
                seq,
                pending,
                account: h.account,
                device: h.device,
                id: h.id,
                through: h.through,
                data,
            },
            object,
        })
    }

    pub(super) fn size(&self) -> usize {
        self.object
            .as_ref()
            .map_or(self.entry.data.len(), |r| r.size() as usize)
    }

    pub(super) async fn load(mut self, space: &Space) -> Result<Entry, Error> {
        if let Some(r) = self.object {
            self.entry.data = space.blobs().event(&r).await?;
        }
        Ok(self.entry)
    }
}

impl EventLog {
    pub(crate) fn on_verified(
        &self,
        cell: &SpaceCell,
        verified: &VerifiedTree,
    ) -> Result<StreamReader, Error> {
        self.snapshot(
            cell,
            Rc::new(ProvTree {
                state: verified.state.fork(),
                next_seq: cell.rec().seq.saturating_add(1),
            }),
        )
    }

    pub(crate) fn snapshot(
        &self,
        cell: &SpaceCell,
        tree: Rc<ProvTree>,
    ) -> Result<StreamReader, Error> {
        let verified = cell.rec().seq;
        let view = cell.view().ok_or(Error::KeyUnavailable)?;
        let (generation, floor) = history(cell)?;
        let mut windows = vec![];
        let mut epoch = generation;
        let mut end = verified;
        let d = Deriver::new(&self.space.inner);
        loop {
            let n = view.state.epoch_entry(epoch).ok_or(Error::KeyUnavailable)?;
            let lower = if epoch == 0 {
                0
            } else {
                view.state.log_anchor(n).0
            };
            let index =
                slot(&self.space.inner, cell.id, epoch, &self.key).ok_or(Error::KeyUnavailable)?;
            windows.push(Window {
                epoch,
                index,
                floor: lower,
                end,
            });
            if epoch == 0 {
                break;
            }
            // The only permitted gap is the predecessor of a verified
            // history break to which the device has no bridge.
            if d.epoch_keys(&cell.id, epoch - 1).is_none() {
                if !no_bridge(&d, &view, cell.id, epoch) {
                    return Err(Error::KeyUnavailable);
                }
                break;
            }
            end = lower.min(verified);
            epoch = period(&view, epoch - 1);
        }
        windows.reverse();
        Ok(StreamReader {
            space: self.space.clone(),
            tree,
            view,
            windows,
            blocked: vec![],
            key: self.key.clone(),
            verified,
            generation,
            floor,
            compacted: 0,
        })
    }
}

impl StreamReader {
    /// Return the sharing period authorized for a log position in this
    /// snapshot. Inaccessible history and positions outside the snapshot
    /// yield `None`. Local pending positions belong to the current period.
    /// This describes coverage and does not attest to an entry's existence.
    pub fn generation_at(&self, seq: u64) -> Option<u32> {
        if seq > self.verified {
            return (seq < self.tree.next_seq).then_some(self.generation);
        }
        self.windows
            .iter()
            .find(|w| w.floor < seq && seq <= w.end)
            .map(|w| w.epoch)
    }

    /// The provisional layer has no signed envelope. It is indexed under
    /// the plain application name in memory only. A pending snapshot may
    /// cover the committed prefix of the current period, never another one.
    pub(super) async fn provisional_floor(&self) -> Result<u64, Error> {
        let mut through = 0;
        let mut after = self.verified;
        while after.saturating_add(1) < self.tree.next_seq {
            let page = self
                .tree
                .state
                .stream_page(&self.key, after, 8)
                .await
                .map_err(terr)?;
            if page.is_empty() {
                break;
            }
            for (seq, h, _) in page {
                after = seq;
                if h.guard.is_none_or(|e| e == self.generation) {
                    through = through.max(h.through);
                }
            }
        }
        Ok(through)
    }

    fn open(&self, window: &Window, (seq, outer, bytes): Record) -> Result<Indexed, Error> {
        if seq <= window.floor || seq > window.end || outer.through >= seq {
            return Err(invalid());
        }
        let mut d = Decoder::new(&bytes);
        let mut first = None;
        let mut data = Vec::new();
        for index in 0..outer.parts {
            let env: OpEnvelope = d.decode().map_err(|_| invalid())?;
            let state = &self.view.state;
            let n = state.epoch_entry(env.epoch).ok_or_else(invalid)?;
            if state.log_anchor(n).0 >= seq
                || env
                    .epoch
                    .checked_add(1)
                    .and_then(|e| state.epoch_entry(e))
                    .is_some_and(|next| state.log_anchor(next).0 < seq)
                || period(&self.view, env.epoch) != window.epoch
            {
                return Err(invalid());
            }
            let keys = Deriver::new(&self.space.inner)
                .epoch_keys(&self.space.id, env.epoch)
                .ok_or(Error::KeyUnavailable)?;
            let (_, PayloadBody::Meta(raw)) = keys
                .payloads()
                .decode(&self.space.id, &env)
                .map_err(|_| invalid())?
            else {
                return Err(invalid());
            };
            let m = payload::decode_meta(raw.as_bytes()).map_err(|_| invalid())?;
            let (h, i, part) = Header::from_op(&m).ok_or_else(invalid)?;
            let catalog = h.stream.name() == NAME;
            if env.node_tag.0 != keys.stk.node_tag(&ROOT.0)
                || i != index
                || h.stream != self.key
                || h.parts != outer.parts
                || h.through != outer.through
                || (h.object || catalog) != outer.object
                || h.guard.is_some_and(|e| e != window.epoch)
                || first.as_ref().is_some_and(|first| *first != h)
            {
                return Err(invalid());
            }
            if outer.object {
                let companion = d.decode().map_err(|_| invalid())?;
                let reference = BlobRef::signed(self.space.id, &keys, part, &companion, seq - 1)?;
                data = reference.to_bytes();
            } else {
                data.extend_from_slice(part);
            }
            first = Some(h);
        }
        d.finish().map_err(|_| invalid())?;
        Indexed::new(seq, first.ok_or_else(invalid)?, data, false)
    }

    pub(super) async fn indexed(&self, after: u64, limit: usize) -> Result<Vec<Indexed>, Error> {
        self.indexed_in(&self.tree.state, after, limit).await
    }

    /// Open a page on a fresh tree reader, which also retains the encrypted
    /// pages needed to repeat the lookup after a cold restart. Large event
    /// bodies are streamed directly into the pin, never buffered as one page.
    pub(crate) async fn offline_page<P: fsync_prolly::PageStore>(
        &self,
        state: &fsync_tree::TreeState<P>,
        after: u64,
    ) -> Result<Vec<super::OfflineEntry>, Error> {
        Ok(self
            .indexed_in(state, after, 8)
            .await?
            .into_iter()
            .map(|entry| super::OfflineEntry {
                seq: entry.entry.seq,
                bytes: entry.size() as u64,
                object: entry.object,
            })
            .collect())
    }

    async fn indexed_in<P: fsync_prolly::PageStore>(
        &self,
        state: &fsync_tree::TreeState<P>,
        after: u64,
        limit: usize,
    ) -> Result<Vec<Indexed>, Error> {
        let mut result = Vec::new();
        for window in &self.windows {
            let mut cursor = after.max(window.floor);
            if window.epoch == self.generation {
                cursor = cursor.max(self.compacted);
            }
            if cursor >= window.end {
                continue;
            }
            let page = state
                .stream_page(&window.index, cursor, limit - result.len())
                .await
                .map_err(terr)?;
            for row in page {
                result.push(self.open(window, row)?);
            }
            if result.len() == limit {
                return Ok(result);
            }
        }
        let mut cursor = after.max(self.verified);
        while cursor.saturating_add(1) < self.tree.next_seq && result.len() < limit {
            let page = state
                .stream_page(&self.key, cursor, limit - result.len())
                .await
                .map_err(terr)?;
            if page.is_empty() {
                break;
            }
            for (seq, h, data) in page {
                cursor = seq;
                if h.guard.is_none_or(|e| e == self.generation) {
                    result.push(Indexed::new(seq, h, data, true)?);
                }
            }
        }
        Ok(result)
    }
}
