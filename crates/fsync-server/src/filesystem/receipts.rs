//! Keep successful filesystem mutations replayable for one day in the
//! library's private index. The encrypted service never caches a cleartext
//! reply. Authorization is evaluated again before every lookup.
use fsync_proto::filesystem::{Action, Entry, Reply};
use rusqlite::{OptionalExtension, params};
use serde::{Deserialize, Serialize};

use super::catalog::Catalog;
use super::error::{Fault, Result};
use super::uploads::Principal;
use crate::clock::DAY;

#[derive(Clone, Debug, Serialize, Deserialize)]
pub(super) struct Ticket {
    device: Vec<u8>,
    key: String,
    digest: [u8; 32],
}
impl Ticket {
    pub(super) fn new(device: &Principal, key: String, digest: [u8; 32]) -> Self {
        Self {
            device: device.to_vec(),
            key,
            digest,
        }
    }
    /// Names this request in the queue of slow operations.
    pub(super) fn scope(&self) -> String {
        format!("request:{}:{}", hex::encode(&self.device), self.key)
    }
    pub(super) fn replay(&self, db: &Catalog) -> Result<Option<Reply>> {
        let row: Option<(Vec<u8>, String)> = db
            .db
            .prepare_cached(
                "SELECT digest,reply FROM receipts WHERE device=? AND key=? AND expires>?",
            )?
            .query_row(params![self.device, self.key, db.clock.now_ms()], |r| {
                Ok((r.get(0)?, r.get(1)?))
            })
            .optional()?;
        let Some((digest, body)) = row else {
            return Ok(None);
        };
        if digest != self.digest {
            return Err(Fault::Bad(
                "Idempotency-Key reused with a different request",
            ));
        }
        Ok(Some(serde_json::from_str(&body).map_err(|_| {
            Fault::State("unreadable operation receipt")
        })?))
    }
    fn complete(&self, db: &Catalog, reply: &Reply) -> Result<()> {
        let body =
            serde_json::to_string(reply).map_err(|_| Fault::State("invalid operation receipt"))?;
        db.db.prepare_cached("INSERT OR REPLACE INTO receipts(device,key,digest,reply,expires) VALUES(?,?,?,?,?)")?
            .execute(params![self.device,self.key,self.digest,body,db.clock.now_ms().saturating_add(DAY)])?;
        Ok(())
    }
    pub(super) fn entry(&self, db: &Catalog, entry: &Entry) -> Result<()> {
        self.complete(
            db,
            &Reply::Entry {
                entry: entry.clone(),
            },
        )
    }
}

// The catalog lock scopes a single synchronous action. Never leave its
// ticket installed for a later request, even if the worker unwinds.
struct Active<'a>(&'a Catalog);
impl Drop for Active<'_> {
    fn drop(&mut self) {
        self.0.ticket.take();
    }
}

impl Catalog {
    pub(super) fn keyed(
        &self,
        user: &Principal,
        request: Action,
        ticket: Option<Ticket>,
    ) -> Result<Reply> {
        self.keyed_ready(user, request, ticket, super::transfer::Ready::default())
    }
    pub(super) fn keyed_ready(
        &self,
        user: &Principal,
        request: Action,
        ticket: Option<Ticket>,
        ready: super::transfer::Ready,
    ) -> Result<Reply> {
        let Some(ticket) = ticket else {
            return self.apply(user, request, ready);
        };
        if let Some(prior) = ticket.replay(self)? {
            return Ok(prior);
        }
        let _active = Active(self);
        self.ticket.set(Some(ticket));
        let result = self.apply(user, request, ready)?;
        // No-op successes such as moving a file to itself bypass both
        // the rename journal and the simple mutation transactions.
        self.remember(&result)?;
        Ok(result)
    }

    pub(super) fn remember(&self, reply: &Reply) -> Result<()> {
        if let Some(ticket) = self.ticket.take() {
            ticket.complete(self, reply)?;
        }
        Ok(())
    }
}
