//! Result records (PT-11.7): each command appends JSON lines to
//! `<results>/<command>.jsonl`; `report` renders them.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::BenchError;
use crate::stats::Summary;

/// Prolly parameters as recorded.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParamsRec {
    /// MIN.
    pub min: u32,
    /// TARGET.
    pub target: u32,
    /// MAX.
    pub max: u32,
}

impl From<fsync_prolly::Params> for ParamsRec {
    fn from(p: fsync_prolly::Params) -> Self {
        ParamsRec {
            min: p.min,
            target: p.target,
            max: p.max,
        }
    }
}

impl From<ParamsRec> for fsync_prolly::Params {
    fn from(p: ParamsRec) -> Self {
        fsync_prolly::Params {
            min: p.min,
            target: p.target,
            max: p.max,
        }
    }
}

/// Which dataset a measurement ran on.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
pub struct DatasetKey {
    /// `drive` / `music`.
    pub shape: String,
    /// Nodes including ROOT.
    pub nodes: u64,
    /// Page target (PT-3.4).
    pub target: u32,
    /// Adversarial dataset (M6) or not.
    #[serde(default)]
    pub variant: String,
}

/// Page sizes of one level (and map, for leaves): M1.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct LevelRec {
    /// Level.
    pub level: u8,
    /// `node`, `listing`, `mixed` (level 0) or `branch`.
    pub map: String,
    /// Plaintext bytes per page.
    pub plaintext: Summary,
    /// Ciphertext bytes per page.
    pub ciphertext: Summary,
    /// Entries per page.
    pub entries: Summary,
}

/// `build` output (M1, and M5 shape columns).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct BuildRec {
    /// Dataset.
    pub key: DatasetKey,
    /// Parameters.
    pub params: ParamsRec,
    /// Generator seed.
    pub seed: u64,
    /// Leaf entries (node map + listing map).
    pub leaf_entries: u64,
    /// Node-map entries.
    pub node_entries: u64,
    /// Listing-map entries.
    pub listing_entries: u64,
    /// Height (root level + 1).
    pub height: u32,
    /// Pages per level (index = level).
    pub pages_per_level: Vec<u64>,
    /// Per level and map.
    pub levels: Vec<LevelRec>,
    /// All pages.
    pub all_plaintext: Summary,
    /// All pages.
    pub all_ciphertext: Summary,
    /// Pages with a non-empty edge list (server manifests, PT-4.3).
    pub manifests: u64,
    /// Sum of edge-list lengths.
    pub edges: u64,
    /// Shape generation time.
    pub gen_secs: f64,
    /// Total build time (generation, sort, build, write).
    pub build_secs: f64,
    /// Node depth distribution.
    pub depth: Summary,
    /// Largest folder (children).
    pub largest_folder: u64,
    /// Number of folders.
    pub folders: u64,
    /// Root page hash (hex).
    pub root_hash: String,
    /// PT-11.4 step 5 equality checks, if run.
    pub verify: Option<VerifyRec>,
}

/// PT-11.4 step 5: parallel build vs `Builder` vs replay through `TreeState`.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct VerifyRec {
    /// `Builder` (streaming, hash-only) root equals the parallel root.
    pub builder_equal: bool,
    /// Replay of every node's ops through `TreeState` gives the same state hash.
    pub replay_equal: bool,
    /// Ops replayed.
    pub replay_ops: u64,
    /// `Builder` time.
    pub builder_secs: f64,
    /// Replay time (apply + hash).
    pub replay_secs: f64,
}

/// One read workload point (M2, M5).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReadRec {
    /// Dataset.
    pub key: DatasetKey,
    /// `open path`, `list 100`, `list largest`, `list 100 + records`, `move`.
    pub op: String,
    /// `cold`, `pinned`, `warm`.
    pub cache: String,
    /// Operations measured.
    pub ops: u64,
    /// Pages read per operation.
    pub pages: Summary,
    /// Ciphertext bytes read per operation.
    pub bytes: Summary,
    /// Latency per operation (µs).
    pub latency_us: Summary,
    /// Store calls (`get_pages` requests, i.e. round trips) per operation.
    pub calls: Summary,
    /// Op-specific notes (depth, mismatches, outcomes).
    pub notes: String,
}

/// W1 (reducer throughput) result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct ReducerRec {
    /// Dataset.
    pub key: DatasetKey,
    /// Stream items (mix entries; a create counts once).
    pub items: u64,
    /// Reducer inputs applied.
    pub inputs: u64,
    /// Inputs per second.
    pub inputs_per_sec: f64,
    /// Items per second.
    pub items_per_sec: f64,
    /// Pages read per input.
    pub pages_per_input: f64,
    /// Bytes read per input.
    pub bytes_per_input: f64,
    /// No-effect outcomes by reason.
    pub no_effect: Vec<(String, u64)>,
    /// Apply time.
    pub secs: f64,
}

/// W2 / M3 checkpoint result at K items.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CheckpointRec {
    /// Dataset.
    pub key: DatasetKey,
    /// Stream items applied since the base.
    pub k: u64,
    /// Reducer inputs applied since the base.
    pub inputs: u64,
    /// Overlay keys (mutations).
    pub mutations: u64,
    /// New pages per level (index = level).
    pub pages_per_level: Vec<u64>,
    /// Ciphertext bytes of new pages.
    pub bytes: u64,
    /// Edges to register: sum of edge-list lengths of new manifests plus the
    /// `CheckpointRoot`'s one edge (PT-4.3).
    pub edges: u64,
    /// New manifests (pages with edges, plus the `CheckpointRoot`).
    pub manifests: u64,
    /// Hash-only computation of the new root (PT-8.5 step 2 cost).
    pub hash_secs: f64,
    /// `seal_checkpoint` time (compute + seal).
    pub seal_secs: f64,
    /// Pages fetched by `verify_incremental` (both trees).
    pub verify_pages: u64,
    /// Bytes fetched by verification.
    pub verify_bytes: u64,
    /// `verify_incremental` time (steps 2, 4, 5; step 2 memoized from the seal).
    pub verify_secs: f64,
}

/// W3 / W4 result (M4).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CommitRec {
    /// `server in-process`, `server HTTP`, `client verify`.
    pub path: String,
    /// Ops per batch.
    pub ops_per_batch: u64,
    /// Concurrent writer devices.
    pub writers: u64,
    /// Batches in the log before the point.
    pub prefill: u64,
    /// Batches committed (or verified).
    pub batches: u64,
    /// Seconds measured.
    pub secs: f64,
    /// Batches per second.
    pub batches_per_sec: f64,
    /// Ops per second.
    pub ops_per_sec: f64,
    /// Commit latency (µs).
    pub latency_us: Summary,
    /// Share of the per-batch time spent in composite signature verification.
    pub sig_share: f64,
    /// Bytes per batch.
    pub batch_bytes: u64,
}

/// M6 / M7 result.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CaseRec {
    /// Dataset.
    pub key: DatasetKey,
    /// Case name.
    pub case: String,
    /// Pages.
    pub pages: u64,
    /// Largest page plaintext.
    pub max_page: u64,
    /// Pages rewritten per insert (M6).
    pub rewritten: Option<u64>,
    /// Bytes.
    pub bytes: u64,
    /// Time.
    pub secs: f64,
    /// Page plaintext distribution in the case's range.
    pub plaintext: Summary,
    /// Notes.
    pub notes: String,
}

/// Appends one JSON line to `<dir>/<name>.jsonl`.
pub fn append<T: Serialize>(dir: &Path, name: &str, rec: &T) -> Result<(), BenchError> {
    fs::create_dir_all(dir)?;
    let mut f = OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(format!("{name}.jsonl")))?;
    let mut line = serde_json::to_vec(rec)?;
    line.push(b'\n');
    f.write_all(&line)?;
    Ok(())
}

/// Reads every record of `<dir>/<name>.jsonl` (missing file: none). Malformed lines are an
/// error.
pub fn load<T: for<'de> Deserialize<'de>>(dir: &Path, name: &str) -> Result<Vec<T>, BenchError> {
    let p = dir.join(format!("{name}.jsonl"));
    if !p.exists() {
        return Ok(Vec::new());
    }
    let s = fs::read_to_string(p)?;
    s.lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).map_err(BenchError::from))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PT-11.7: JSON lines round trip; malformed lines are refused.
    #[test]
    fn jsonl_round_trip() {
        let d = tempfile::tempdir().unwrap();
        let r = CaseRec {
            key: DatasetKey {
                shape: "drive".into(),
                nodes: 10,
                target: 4096,
                variant: String::new(),
            },
            case: "x".into(),
            pages: 1,
            max_page: 2,
            rewritten: Some(3),
            bytes: 4,
            secs: 0.5,
            plaintext: Summary::default(),
            notes: String::new(),
        };
        append(d.path(), "cases", &r).unwrap();
        append(d.path(), "cases", &r).unwrap();
        let got: Vec<CaseRec> = load(d.path(), "cases").unwrap();
        assert_eq!(got, vec![r.clone(), r]);
        assert!(load::<CaseRec>(d.path(), "missing").unwrap().is_empty());
        fs::write(d.path().join("bad.jsonl"), "{not json}\n").unwrap();
        assert!(load::<CaseRec>(d.path(), "bad").is_err());
    }
}
