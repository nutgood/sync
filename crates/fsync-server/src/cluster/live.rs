//! LIVE (cursors, presence and provisional edits) must never be written
//! to a table. PostgreSQL notifications alone carry these best-effort
//! frames. The protocol ciphertext gets a second envelope for the relay
//! because LISTEN channels have no per-user access controls. The relay key
//! is unrelated to client keys and stays with the database role.

use std::io;
use std::sync::{Arc, RwLock};

use bytes::Bytes;
use fsync_crypto::{aead, secret::AeadKey};
use tokio_postgres::Client;
use zeroize::Zeroizing;

use super::{Coordination, disconnected};
use crate::hub::{ConnId, SpaceEvent};
use crate::store::Signal;
use crate::{AppState, StoreError, Table, WriteTx, ids};

const SCOPE: &[u8] = b"fsync/cluster/live/v1";
// 4 ASCII bytes precede each base64url fragment. Even the largest LIVE
// frame fits in 13 consecutive notifications from one transaction.
const PART: usize = 7400;
const MAX_PARTS: usize = 13;

#[derive(Default)]
pub(super) struct Channel(RwLock<Option<Arc<AeadKey>>>);

impl Channel {
    pub(super) async fn join(&self, client: &Client) -> io::Result<()> {
        let t = i16::from(Table::Transient.id());
        let candidate = Zeroizing::new(ids::random_bytes::<32>().map_err(disconnected)?);
        client
            .execute(
                "INSERT INTO fsync_transient(t,k,v) VALUES ($1,$2,$3) ON CONFLICT DO NOTHING",
                &[&t, &SCOPE, &&candidate[..]],
            )
            .await
            .map_err(disconnected)?;
        let row = client
            .query_one(
                "SELECT v FROM fsync_transient WHERE t=$1 AND k=$2",
                &[&t, &SCOPE],
            )
            .await
            .map_err(disconnected)?;
        let key =
            AeadKey::from_slice(row.try_get(0).map_err(disconnected)?).map_err(disconnected)?;
        *self.0.write().map_err(disconnected)? = Some(Arc::new(key));
        Ok(())
    }

    fn key(&self) -> Option<Arc<AeadKey>> {
        self.0.read().ok()?.clone()
    }
}

fn seal(key: &AeadKey, sender: i32, message: &[u8]) -> Result<Vec<String>, StoreError> {
    let nonce = aead::random_nonce()
        .map_err(|_| StoreError::Backend("live relay nonce unavailable".into()))?;
    let ciphertext = aead::seal(key, &nonce, &sender.to_be_bytes(), message);
    let text = ids::b64_encode(&[&nonce[..], &ciphertext].concat());
    let count = text.len().div_ceil(PART);
    if count > MAX_PARTS {
        return Err(StoreError::Backend("oversized live message".into()));
    }
    // The index also prevents PostgreSQL's duplicate suppression.
    Ok((0..count)
        .map(|i| {
            let part = &text[i * PART..text.len().min((i + 1) * PART)];
            format!("{i:02x}{count:02x}{part}")
        })
        .collect())
}

impl Coordination {
    pub(crate) fn send_live(
        &self,
        tx: &mut dyn WriteTx,
        space: [u8; 16],
        from: ConnId,
        frame: &[u8],
    ) -> Result<(), StoreError> {
        let Some(key) = self.live.key() else {
            return Ok(());
        };
        let msg = [
            &self.publisher().to_be_bytes()[..],
            &from.to_be_bytes(),
            &space,
            frame,
        ]
        .concat();
        tx.broadcast(Signal::Live(&|sender| seal(&key, sender, &msg)))
    }
}

/// Notifications are delivered in transaction order. Keep only one
/// bounded, incomplete frame and discard malformed or interrupted groups.
#[derive(Default)]
pub(super) struct Buffer {
    sender: i32,
    next: usize,
    count: usize,
    text: String,
}

impl Buffer {
    fn append(&mut self, sender: i32, part: &str) -> Option<Vec<u8>> {
        let mut header = [0; 2];
        hex::decode_to_slice(part.get(..4)?, &mut header).ok()?;
        let (i, count) = (usize::from(header[0]), usize::from(header[1]));
        let body = part.get(4..)?;
        if count > MAX_PARTS || i >= count || body.len() > PART || body.is_empty() {
            return None;
        }
        if i == 0 {
            self.text.clear();
            self.next = 0;
            self.count = count;
            self.sender = sender;
        }
        if self.sender != sender || i != self.next || count != self.count {
            return None;
        }
        self.text.push_str(body);
        self.next += 1;
        if self.next != self.count {
            return None;
        }
        let raw = ids::b64_decode(&self.text).ok();
        self.text.clear();
        raw
    }

    fn decode(&mut self, channel: &Channel, sender: i32, part: &str) -> Option<Vec<u8>> {
        let data = self.append(sender, part)?;
        let (nonce, ct) = data.split_at_checked(24)?;
        let key = channel.key()?;
        aead::open(&key, nonce.try_into().ok()?, &sender.to_be_bytes(), ct).ok()
    }

    pub(super) fn receive(&mut self, st: &AppState, sender: i32, part: &str) {
        let Some(msg) = self.decode(&st.coordination.live, sender, part) else {
            return;
        };
        let Some((source, rest)) = msg.split_first_chunk::<4>() else {
            return;
        };
        let Some((conn, rest)) = rest.split_first_chunk::<8>() else {
            return;
        };
        let Some((&space, _)) = rest.split_first_chunk::<16>() else {
            return;
        };
        // Connection ids are local and start at one. Never suppress
        // transmission to a different node's connection with the same id.
        let from = if i32::from_be_bytes(*source) == st.coordination.publisher() {
            u64::from_be_bytes(*conn)
        } else {
            0
        };
        let frame = Bytes::from(msg).slice(28..);
        st.hub
            .publish_space(space, SpaceEvent::Live { from, frame });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ephemeral_relay_is_bounded_and_bound_to_the_publishing_session() {
        let key = Arc::new(AeadKey::from_slice(&[3; 32]).unwrap());
        let channel = Channel(RwLock::new(Some(key.clone())));
        let mut buf = Buffer::default();
        for len in [28, 65_536 + 512] {
            let msg = vec![42; len];
            let parts = seal(&key, 3, &msg).unwrap();
            assert!(parts.len() <= MAX_PARTS);
            assert!(parts.iter().all(|s| s.len() < 8000));
            for p in &parts {
                assert!(buf.decode(&channel, 7, p).is_none());
            }
            assert_eq!(
                parts.iter().find_map(|p| buf.decode(&channel, 3, p)),
                Some(msg)
            );
        }
        for invalid in ["", "é", "é🙂", "0000", "00ffA", "ff01A", "0102A", "0001bad"] {
            assert!(buf.decode(&channel, 3, invalid).is_none());
        }
    }
}
