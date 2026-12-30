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

/// Stored alongside the last receipt until the external write is
/// acknowledged. The fixed-length path key and this longer key share a
/// scan and are removed together on a change of placement.
#[derive(Serialize, Deserialize)]
pub(super) struct Writing {
    pub path: String,
    pub node: NodeId,
    pub version: VersionId,
    pub digest: Digest,
}

const WRITING: &[u8] = b"/writing";

fn writing_key(space: &Space, path: &str) -> Vec<u8> {
    let mut k = key(space, path);
    k.extend_from_slice(WRITING);
    k
}

pub(super) fn is_writing(k: &[u8]) -> bool {
    let len = RECEIPT.len() + size_of::<Space>() + blake3::OUT_LEN;
    k.get(len..) == Some(WRITING)
}

impl Lease {
    pub async fn history(&self) -> Checked<(History, Vec<Writing>)> {
        let mut result = History::new();
        let mut interrupted = Vec::new();
        let mut after = None::<Vec<u8>>;
        let space = self.space;
        loop {
            let rows = run_read(self.st.meta.clone(), move |tx| {
                let prefix = [RECEIPT, &space].concat();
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
                if is_writing(&k) {
                    let intent: Writing = decode_row(Table::Host, &v)?;
                    if k != writing_key(&space, &intent.path) {
                        return Err(Failure::Identity);
                    }
                    interrupted.push(intent);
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
        Ok((result, interrupted))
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
            .map(|r| Ok((key(&self.space, &r.path), encode_row(Table::Host, r)?)))
            .collect::<Result<Vec<_>, StoreError>>()?;
        self.commit(move |tx| {
            for (key, value) in &entries {
                tx.put(Table::Host, key, value)?;
                if exported {
                    let mut writing = key.clone();
                    writing.extend_from_slice(WRITING);
                    tx.delete(Table::Host, &writing)?;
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
