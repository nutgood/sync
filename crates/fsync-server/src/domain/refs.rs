//! Version records written by the commit path (server.md S-9.2 step 12; spec 8.1, 8.5).
//!
//! Manifest references (S-9.4.4), their checks and `remove_record` / `versions: none`
//! pruning (S-9.6.3) are the storage component's (`domain::manifests`,
//! `domain::retention`); this module only inserts the records and supersedes parents.

use crate::clock::Ms;
use crate::store::tables::{self, VersionIdRow, VersionRow};
use crate::store::{StoreError, WriteTx};

/// A version-record operation's server view (S-9.2 step 12).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NewVersion {
    /// `version | tombstone | moved`.
    pub kind: &'static str,
    pub node_tag: [u8; 32],
    pub version_id: [u8; 32],
    pub parents: Vec<[u8; 32]>,
    pub manifest_id: Option<[u8; 32]>,
    pub author: [u8; 32],
}

/// Inserts `version[S, node_tag, seq, op]` with `superseded = false` and
/// `version_id[S, node_tag, version_id]`; marks every parent found in this node's records
/// superseded (missing parents are ignored; S-9.2 step 12). Schedules retention when
/// this leaves anything it could ever remove, so plain uploads cost it nothing.
pub fn insert_version(
    tx: &mut (impl WriteTx + ?Sized),
    space: &[u8; 16],
    seq: u64,
    op: u16,
    v: &NewVersion,
    now: Ms,
) -> Result<(), StoreError> {
    let mut prunable = v.kind == "tombstone";
    for p in &v.parents {
        let Some(at) =
            tables::version_id::T.get(tx, &tables::version_id::key(space, &v.node_tag, p))?
        else {
            continue;
        };
        let k = tables::version::key(space, &v.node_tag, at.seq, at.op);
        if let Some(mut row) = tables::version::T.get(tx, &k)?
            && !row.superseded
        {
            row.superseded = true;
            tables::version::T.put(tx, &k, &row)?;
            prunable = true;
        }
    }
    if prunable {
        crate::domain::retention::touch(tx, space, now)?;
    }
    tables::version::T.put(
        tx,
        &tables::version::key(space, &v.node_tag, seq, op),
        &VersionRow {
            derivatives: vec![],
            author: Some(v.author),
            kind: v.kind.to_string(),
            version_id: v.version_id,
            parents: v.parents.clone(),
            manifest_id: v.manifest_id,
            committed_ms: now,
            superseded: false,
        },
    )?;
    tables::version_id::T.put(
        tx,
        &tables::version_id::key(space, &v.node_tag, &v.version_id),
        &VersionIdRow { seq, op },
    )
}
