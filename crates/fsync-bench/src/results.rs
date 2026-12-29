//! Result records (PT-11.7): each command appends JSON lines to
//! `<results>/<command>.jsonl`; `report` renders them. Every line names the run that
//! measured it, and `env.jsonl` holds that run's build and machine.

use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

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
    /// Tree format. Absent in older results.
    #[serde(default)]
    pub format: Option<u64>,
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
    /// Unmeasured operations that filled the cache first. Absent in older results.
    #[serde(default)]
    pub warmup: Option<u64>,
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
    /// Unmeasured opens that filled the cache first. Absent in older results.
    #[serde(default)]
    pub warmup: Option<u64>,
    /// Sorted checkpoint points measured on this same cache.
    #[serde(default)]
    pub ks: Vec<u64>,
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
    /// Unmeasured reads before the run. Absent in older results.
    #[serde(default)]
    pub warmup: Option<u64>,
    /// Sorted checkpoint points measured on this same cache.
    #[serde(default)]
    pub ks: Vec<u64>,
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

/// Requested size of a commit run. The measured size varies slightly between runs.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct CommitPlan {
    /// Seconds per server point.
    pub seconds: f64,
    /// Log length at the start of round 1.
    pub prefill: u64,
    /// Most batches the client verifies per point.
    pub verify_cap: u64,
}

/// W3 / W4 result (M4).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct CommitRec {
    /// `server in-process`, `server HTTP`, `client verify`.
    pub path: String,
    /// Round of its run: 0 on a fresh log, 1 after the prefill.
    pub round: u32,
    /// What the run asked for. Absent in older results.
    #[serde(default)]
    pub plan: Option<CommitPlan>,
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

/// The build and machine of one benchmark run, recorded when it starts (PT-11.8).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnvRec {
    /// Run identifier, repeated on every record of the run.
    pub run: String,
    /// Start time.
    pub date: String,
    /// Checkout the run started in, with `-dirty` for uncommitted changes.
    pub commit: String,
    /// BLAKE3 prefix of the executable. The checkout may have moved since the build.
    pub binary: String,
    /// `release` or `debug`.
    pub profile: String,
    /// Compiler of the checkout.
    pub rustc: String,
    /// CPU model.
    pub cpu: String,
    /// Hardware threads.
    pub cores: u64,
    /// RAM in bytes.
    pub ram: u64,
    /// File system holding the benchmark's `--dir`.
    pub disk: String,
    /// Kernel.
    pub kernel: String,
}

fn cmd(program: &str, args: &[&str]) -> String {
    Command::new(program)
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "unknown".into())
}

fn proc_field(file: &str, key: &str) -> String {
    fs::read_to_string(file)
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with(key))
                .and_then(|l| l.split(':').nth(1))
                .map(|v| v.trim().to_string())
        })
        .unwrap_or_else(|| "unknown".into())
}

/// The file system of `dir`, or of its nearest existing parent before `dir` is created.
fn disk(dir: &Path) -> String {
    let dir = std::path::absolute(dir).unwrap_or_else(|_| dir.to_path_buf());
    let Some(at) = dir.ancestors().find(|p| p.exists()).and_then(Path::to_str) else {
        return "unknown".into();
    };
    cmd("df", &["-h", "--output=source,size,fstype", "--", at])
        .lines()
        .last()
        .map(|l| l.split_whitespace().collect::<Vec<_>>().join(" "))
        .unwrap_or_else(|| "unknown".into())
}

impl EnvRec {
    fn detect(run: String, dir: &Path) -> Self {
        let binary = std::env::current_exe()
            .and_then(fs::read)
            .map(|b| blake3::hash(&b).to_hex()[..16].to_string())
            .unwrap_or_else(|_| "unknown".into());
        let ram_kib: u64 = proc_field("/proc/meminfo", "MemTotal")
            .split_whitespace()
            .next()
            .and_then(|x| x.parse().ok())
            .unwrap_or(0);
        EnvRec {
            run,
            date: cmd("date", &["-u", "+%Y-%m-%d %H:%M UTC"]),
            commit: cmd(
                "git",
                &["describe", "--always", "--dirty", "--exclude", "*"],
            ),
            binary,
            profile: if cfg!(debug_assertions) {
                "debug".into()
            } else {
                "release".into()
            },
            rustc: cmd("rustc", &["--version"]),
            cpu: proc_field("/proc/cpuinfo", "model name"),
            cores: std::thread::available_parallelism().map_or(0, |n| n.get() as u64),
            ram: ram_kib * 1024,
            disk: disk(dir),
            kernel: cmd("uname", &["-sr"]),
        }
    }
}

/// A record with the run that measured it.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Measured<T> {
    /// Matches [`EnvRec::run`].
    pub run: String,
    /// The measurement.
    #[serde(flatten)]
    pub rec: T,
}

impl<T> std::ops::Deref for Measured<T> {
    type Target = T;
    fn deref(&self) -> &T {
        &self.rec
    }
}

/// Appends the records of one benchmark run.
pub struct Recorder {
    results: PathBuf,
    run: String,
}

impl Recorder {
    /// Records the environment of a run measuring in `dir`, before it measures anything.
    pub fn start(results: &Path, dir: &Path) -> Result<Recorder, BenchError> {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let run = format!("{nanos:x}-{:x}", std::process::id());
        append(results, "env", &EnvRec::detect(run.clone(), dir))?;
        Ok(Recorder {
            results: results.to_path_buf(),
            run,
        })
    }

    /// Appends one record to `<results>/<name>.jsonl`.
    pub fn append<T: Serialize>(&self, name: &str, rec: &T) -> Result<(), BenchError> {
        let run = self.run.clone();
        append(&self.results, name, &Measured { run, rec })
    }
}

/// Appends one JSON line to `<dir>/<name>.jsonl`.
fn append<T: Serialize>(dir: &Path, name: &str, rec: &T) -> Result<(), BenchError> {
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
/// error, as are records from before runs were recorded: nothing says which build and
/// machine they describe.
pub fn load<T: for<'de> Deserialize<'de>>(dir: &Path, name: &str) -> Result<Vec<T>, BenchError> {
    let p = dir.join(format!("{name}.jsonl"));
    if !p.exists() {
        return Ok(Vec::new());
    }
    let s = fs::read_to_string(&p)?;
    s.lines()
        .enumerate()
        .filter(|(_, l)| !l.trim().is_empty())
        .map(|(i, l)| {
            serde_json::from_str(l)
                .map_err(|e| BenchError::Usage(format!("{}:{}: {e}", p.display(), i + 1)))
        })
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
        let first = Recorder::start(d.path(), d.path()).unwrap();
        // The dataset directory does not exist yet when a build starts.
        let second = Recorder::start(d.path(), &d.path().join("new/data")).unwrap();
        first.append("cases", &r).unwrap();
        second.append("cases", &r).unwrap();
        let got: Vec<Measured<CaseRec>> = load(d.path(), "cases").unwrap();
        let env: Vec<EnvRec> = load(d.path(), "env").unwrap();
        assert_eq!(got.len(), 2);
        for (m, e) in got.iter().zip(&env) {
            assert_eq!((&m.run, &m.rec), (&e.run, &r));
        }
        assert_ne!(env[0].run, env[1].run);
        assert_eq!(env[0].disk, env[1].disk);
        assert_eq!(env[0].binary.len(), 16);
        assert!(load::<CaseRec>(d.path(), "missing").unwrap().is_empty());
        fs::write(d.path().join("bad.jsonl"), "{not json}\n").unwrap();
        assert!(load::<CaseRec>(d.path(), "bad").is_err());
        // A line without a run cannot be attributed to a build or machine.
        append(d.path(), "old", &r).unwrap();
        let old = load::<Measured<CaseRec>>(d.path(), "old").unwrap_err();
        assert!(old.to_string().contains("old.jsonl:1: missing field `run`"));
    }
}
