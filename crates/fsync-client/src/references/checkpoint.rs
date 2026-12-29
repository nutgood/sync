//! The owner constructs both maps from verified journal state. The service
//! only stores the branches and cannot nominate the set to be signed.
use super::*;
use fsync_proto::references::Scope as Proof;

impl Graph {
    fn coverage(&self) -> Result<(Checkpoint, Vec<Proof>), Error> {
        let mut scopes: BTreeMap<_, _> = self
            .epochs
            .iter()
            .map(|(id, e)| (*id, (e.clone(), Coverage::default())))
            .collect();
        for (id, (digest, album)) in &self.albums {
            if self.closed.contains(&album.audience.space) {
                continue;
            }
            if !scopes
                .get_mut(&album.audience.space)
                .ok_or_else(invalid)?
                .1
                .collection(*id, *digest)
            {
                return Err(invalid());
            }
        }
        for (id, s) in &self.objects {
            let object = &s.action.revision().ok_or_else(invalid)?.object;
            let revision = s.digest();
            for (path, epoch) in self.grants(object)? {
                let rows = &mut scopes.get_mut(&epoch.space).ok_or_else(invalid)?.1;
                let valid = match path.kind {
                    Recipient::Link => {
                        let (digest, l) = self.links.get(&path.id).ok_or_else(invalid)?;
                        rows.link(
                            path.id,
                            *digest,
                            l.policy_hash,
                            *self.attributes.get(&path.id).ok_or_else(invalid)?,
                        )
                    }
                    Recipient::Direct => {
                        rows.direct(path.id, self.direct.get(&path.id).ok_or_else(invalid)?.0)
                    }
                };
                if !valid || !rows.object(*id, revision) {
                    return Err(invalid());
                }
            }
        }
        Coverage::checkpoint(self.cut, scopes.into_values()).ok_or_else(invalid)
    }
}

impl Library {
    /// Sign the complete current view, including empty audiences, and submit
    /// bounded witness batches. A reader missing its proof stays provisional.
    /// Repeating this after a crash safely supersedes an incomplete checkpoint.
    pub async fn checkpoint(&mut self) -> Result<Receipt, Error> {
        self.refresh().await?;
        self.retire_maintenance().await?;
        let (checkpoint, proofs) = self.graph.coverage()?;
        let pending = self.prepare(Action::Checkpoint(checkpoint), None, vec![])?;
        let receipt = self.submit(pending.maintenance()).await?;
        // 2 paths of at most 32 hashes plus an epoch and CBOR overhead.
        for batch in proofs.chunks(24) {
            let msg = Attest {
                library: self.scope.library,
                cut: receipt.cut,
                record: receipt.record,
                scopes: batch.to_vec(),
            };
            let result: Receipt = self.request("attest", &msg).await?;
            if result != receipt {
                return Err(invalid());
            }
        }
        Ok(receipt)
    }
}
