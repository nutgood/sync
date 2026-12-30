//! One independently durable baseline per native path. No local replica
//! or per-host SQLite file is required to resume a scan on another host.
use super::*;
use fsync_client::{NodeId, VersionId};
use tree::{Checked, Digest, Failure, Revision};
use work::Lease;

pub(super) const RECEIPT: &[u8] = b"native/path/1/";
pub(super) type History = BTreeMap<String, Receipt>;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub(super) struct Receipt {
    pub path: String,
    pub node: NodeId,
    pub version: Option<VersionId>,
    pub external: Revision,
    pub digest: Digest,
    /// A complete second scan plus another point lookup are required
    /// before a missing external file can move a Sync item to Trash.
    pub missing: bool,
}

pub(super) fn key(space: &Space, path: &str) -> Vec<u8> {
    [RECEIPT, space, blake3::hash(path.as_bytes()).as_bytes()].concat()
}

/// Stored separately until the external write is acknowledged. Older
/// publishers decode every row under RECEIPT as a receipt.
#[derive(Serialize, Deserialize)]
pub(super) struct Writing {
    pub path: String,
    pub node: NodeId,
    pub version: VersionId,
    pub digest: Digest,
    /// Disk stages keep their identity across a rename. Older records and
    /// object stores can only be checked at the original path.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub staged: Option<Revision>,
}

impl Writing {
    pub(super) fn receipt(&self, external: Revision) -> Receipt {
        Receipt {
            path: self.path.clone(),
            node: self.node,
            version: Some(self.version),
            external,
            digest: self.digest,
            missing: false,
        }
    }
}

pub(super) const WRITING: &[u8] = b"native/writing/1/";
const OLD_SUFFIX: &[u8] = b"/writing";

fn writing_key(space: &Space, path: &str) -> Vec<u8> {
    [WRITING, space, blake3::hash(path.as_bytes()).as_bytes()].concat()
}

pub(super) fn old_intent(k: &[u8]) -> bool {
    let len = RECEIPT.len() + size_of::<Space>() + blake3::OUT_LEN;
    k.get(len..) == Some(OLD_SUFFIX)
}

impl Lease {
    pub async fn history(&self) -> Checked<(History, Vec<Writing>)> {
        let mut result = History::new();
        let mut interrupted = Vec::new();
        let space = self.space;
        for table in [RECEIPT, WRITING] {
            let mut after = None::<Vec<u8>>;
            loop {
                let rows = run_read(self.st.meta.clone(), move |tx| {
                    let prefix = [table, &space].concat();
                    let mut buf = Vec::new();
                    let mut range = KeyRange::prefix(&prefix, &mut buf);
                    if let Some(last) = &after {
                        range = range.with_start(std::ops::Bound::Excluded(last));
                    }
                    tx.scan(Table::Host, range, 256, Dir::Asc)
                })
                .await?;
                if rows.is_empty() {
                    break;
                }
                after = rows.last().map(|(k, _)| k.clone());
                let done = rows.len() < 256;
                for (k, v) in rows {
                    if table == WRITING {
                        let intent: Writing = decode_row(Table::Host, &v)?;
                        if k != writing_key(&space, &intent.path) {
                            return Err(Failure::Identity);
                        }
                        interrupted.push(intent);
                        continue;
                    }
                    if old_intent(&k) {
                        self.migrate_intent(k, v).await?;
                        continue;
                    }
                    let r: Receipt = decode_row(Table::Host, &v)?;
                    if k != key(&space, &r.path) || result.insert(r.path.clone(), r).is_some() {
                        return Err(Failure::Identity);
                    }
                }
                if done {
                    break;
                }
            }
        }
        Ok((result, interrupted))
    }

    async fn migrate_intent(&self, k: Vec<u8>, v: Vec<u8>) -> Checked<()> {
        // An earlier build used a longer key under RECEIPT.
        // Move it before reading WRITING. A second crash
        // must leave us exactly one intent to recover.
        let intent: Writing = decode_row(Table::Host, &v)?;
        if k != [key(&self.space, &intent.path).as_slice(), OLD_SUFFIX].concat() {
            return Err(Failure::Identity);
        }
        let to = writing_key(&self.space, &intent.path);
        self.commit(move |tx| {
            if tx.get(Table::Host, &to)?.is_some() {
                return Err(Failure::Identity);
            }
            tx.put(Table::Host, &to, &v)?;
            tx.delete(Table::Host, &k)?;
            Ok(())
        })
        .await
    }

    pub async fn begin_export(&self, intent: Writing) -> Checked<()> {
        let k = writing_key(&self.space, &intent.path);
        let row = encode_row(Table::Host, &intent)?;
        self.prepare(move |tx| {
            tx.put(Table::Host, &k, &row)?;
            Ok(())
        })
        .await
    }

    /// No copy of the intended bytes was found. Leave the previous
    /// receipt in place for ordinary outside edit and deletion handling.
    pub async fn abandon_export(&self, path: &str) -> Checked<()> {
        let k = writing_key(&self.space, path);
        self.commit(move |tx| {
            tx.delete(Table::Host, &k)?;
            Ok(())
        })
        .await
    }

    pub async fn record(&self, receipt: Receipt) -> Checked<()> {
        let key = key(&self.space, &receipt.path);
        self.commit(move |tx| {
            tx.put(Table::Host, &key, &encode_row(Table::Host, &receipt)?)?;
            Ok(())
        })
        .await
    }

    /// Record a bounded batch atomically after its Sync commit. A crash
    /// in between is recovered by comparing the already committed bytes.
    pub async fn record_group(&self, receipts: &[Receipt]) -> Checked<()> {
        self.save_group(receipts, false).await
    }

    /// Advance the receipt and retire the write intent atomically.
    pub async fn finish_exports(&self, receipts: &[Receipt]) -> Checked<()> {
        self.save_group(receipts, true).await
    }

    async fn save_group(&self, receipts: &[Receipt], exported: bool) -> Checked<()> {
        let entries = receipts
            .iter()
            .map(|r| {
                Ok((
                    key(&self.space, &r.path),
                    encode_row(Table::Host, r)?,
                    exported.then(|| writing_key(&self.space, &r.path)),
                ))
            })
            .collect::<Result<Vec<_>, StoreError>>()?;
        self.commit(move |tx| {
            for (key, value, intent) in &entries {
                tx.put(Table::Host, key, value)?;
                if let Some(writing) = intent {
                    tx.delete(Table::Host, writing)?;
                }
            }
            Ok(())
        })
        .await
    }

    /// Move a bounded batch to new paths. No receipt is lost in between.
    pub async fn rename_group(&self, moved: &[(String, Receipt)]) -> Checked<()> {
        let entries = moved
            .iter()
            .map(|(old, r)| {
                let row = encode_row(Table::Host, r)?;
                Ok((key(&self.space, old), key(&self.space, &r.path), row))
            })
            .collect::<Result<Vec<_>, StoreError>>()?;
        self.commit(move |tx| {
            for (old, new, value) in &entries {
                tx.delete(Table::Host, old)?;
                tx.put(Table::Host, new, value)?;
            }
            Ok(())
        })
        .await
    }

    pub async fn forget(&self, path: &str) -> Checked<()> {
        let key = key(&self.space, path);
        self.commit(move |tx| {
            tx.delete(Table::Host, &key)?;
            Ok(())
        })
        .await
    }
}
