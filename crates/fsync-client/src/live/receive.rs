//! Authenticate first. A LIVE frame is only an advisory hint and must never
//! advance a log, join a space, establish a new member or fault a replica.
use fsync_proto::live::{Live, LivePlain, open_live};

use super::{
    Access, LIVE_OP_MS, LiveUpdate, MAX_CT, MAX_PRESENCE_BYTES, MAX_PRESENCES, MAX_QUEUE,
    PRESENCE_MS, PRESENCE_PREFIX, Remote, State, access, active_device, member, ops, save_counter,
    sequence,
};
use crate::account::chain::{fetch_chain, load_chain};
use crate::api::Auth;
use crate::inner::Inner;
use crate::store::table;
use crate::{AccountId, DeviceId, Error, Event, NodeId};

fn presence(data: &[u8]) -> Option<(AccountId, NodeId, Option<Vec<u8>>)> {
    let fields = data.strip_prefix(PRESENCE_PREFIX)?;
    let account = AccountId::from_bytes(fields.get(..32)?)?;
    let node = NodeId::from_bytes(fields.get(32..48)?)?;
    let (flag, bytes) = fields.get(48..)?.split_first()?;
    let value = match *flag {
        0 if bytes.is_empty() => None,
        1 if bytes.len() <= MAX_PRESENCE_BYTES => Some(bytes.to_vec()),
        _ => return None,
    };
    Some((account, node, value))
}

impl State {
    /// Only an authenticated hint naming an actual current member may cause
    /// a chain refresh. An unknown device never allocates replay-guard state.
    async fn participant(
        &self,
        inner: &Inner,
        c: &Access,
        account: AccountId,
        device: DeviceId,
    ) -> bool {
        if member(inner, &c.view, account, false).is_none() {
            return false;
        }
        if load_chain(inner, &account).await.is_err() {
            return false;
        }
        if active_device(inner, &c.view, account, device, false) {
            return true;
        }
        let now = inner.now_ms();
        if self.next_lookup.get() > now
            || inner
                .chain(&account)
                .is_some_and(|a| a.device(&device).is_some() && !a.device_current(&device))
        {
            return false;
        }
        self.next_lookup.set(now.saturating_add(1000));
        fetch_chain(inner, &account, Auth::Session).await.is_ok()
            && active_device(inner, &c.view, account, device, false)
    }

    /// E-12 operations carry no account hint. Never fan out network requests
    /// to find an arbitrary device. A participant's presence or a verified
    /// durable batch supplies its chain, including newly paired devices.
    fn writer(&self, inner: &Inner, c: &Access, device: DeviceId) -> Option<AccountId> {
        inner.chains.borrow().iter().find_map(|(&a, chain)| {
            (chain.device_current(&device) && active_device(inner, &c.view, a, device, true))
                .then_some(a)
        })
    }

    pub(crate) async fn receive(&self, inner: &Inner, frame: Live) -> Result<(), Error> {
        let space = frame.space_id;
        let device = frame.device_id;
        let received = inner.now_ms();
        if !self.active(space)
            || frame.ct.len() > MAX_CT
            || frame.counter == 0
            || self.guard.borrow().last(&space.0, &device.0) >= frame.counter
        {
            return Ok(());
        }
        let Ok(c) = access(inner, space, false) else {
            return Ok(());
        };
        if c.device == device || c.keys.epoch != frame.epoch {
            return Ok(());
        }
        let Ok(plain) = open_live(&c.keys.sek.live_root(), &frame) else {
            return Ok(());
        };
        let rec = c.cell.rec();
        if crate::keyring::verified_head(inner, &space, &rec, frame.seq).await? != Some(frame.head)
        {
            return Ok(());
        }
        load_chain(inner, &c.account).await?;
        if !active_device(inner, &c.view, c.account, c.device, false) {
            return Ok(());
        }
        let mut update = None;
        let mut cursor = None;
        let account = match plain {
            LivePlain::Presence { data } => {
                let Some((a, node, value)) = presence(&data) else {
                    return Ok(());
                };
                if !self.participant(inner, &c, a, device).await {
                    return Ok(());
                }
                cursor = Some((node, value));
                a
            }
            LivePlain::Ops(ops) => {
                let Some(a) = self.writer(inner, &c, device) else {
                    return Ok(());
                };
                if !ops::valid(&c, &ops) {
                    return Ok(());
                }
                update = Some(ops);
                a
            }
        };
        let writer = update.is_some();
        let expires = received.saturating_add(if writer { LIVE_OP_MS } else { PRESENCE_MS });
        if expires <= inner.now_ms() {
            return Ok(());
        }

        // A sender is never the local device. This connection's single
        // receive path serializes the remote counters. Defend against replay
        // both across reconnects and across process restarts.
        if self.guard.borrow().last(&space.0, &device.0) == 0
            && frame.counter <= sequence(inner, table::LIVE_COUNTER, space, device).await?
        {
            return Ok(());
        }
        if !self.guard.borrow_mut().check(&frame.header()) {
            return Ok(());
        }
        save_counter(inner, &frame).await?;

        // Serialize the DEV_SEQ read and insertion with the verified commit
        // hook. Delayed updates for an already committed batch are discarded.
        let _guard = if let Some(ops) = &update {
            let lock = c.cell.state.lock().await;
            if sequence(inner, table::DEV_SEQ, space, device).await? >= ops.until_device_seq {
                return Ok(());
            }
            Some(lock)
        } else {
            None
        };
        let Ok(current) = access(inner, space, false) else {
            return Ok(());
        };
        if !self.active(space)
            || current.keys.epoch != frame.epoch
            || current.device != c.device
            || !active_device(inner, &current.view, account, device, writer)
            || expires <= inner.now_ms()
        {
            return Ok(());
        }
        self.prune(inner);
        let mut evicted = None;
        if let Some((node, value)) = cursor {
            let mut rows = self.presence.borrow_mut();
            let count = rows.len();
            rows.retain(|p| (p.space, p.device, p.value.0) != (space, device, node));
            if let Some(data) = value {
                if rows.len() == MAX_PRESENCES {
                    evicted = rows.pop_front().map(|p| p.space);
                }
                rows.push_back(Remote {
                    space,
                    account,
                    device,
                    epoch: frame.epoch,
                    expires,
                    value: (node, data),
                });
            } else if rows.len() == count {
                return Ok(());
            }
        } else if let Some(ops) = update {
            let mut rows = self.updates.borrow_mut();
            if rows.len() == MAX_QUEUE {
                evicted = rows.pop_front().map(|p| p.space);
            }
            let value = LiveUpdate {
                device,
                counter: frame.counter,
                ops,
            };
            rows.push_back(Remote {
                space,
                account,
                device,
                epoch: frame.epoch,
                expires,
                value,
            });
        }
        if let Some(other) = evicted
            && other != space
        {
            inner.emit(Event::LiveChanged { space: other });
        }
        inner.emit(Event::LiveChanged { space });
        Ok(())
    }
}
