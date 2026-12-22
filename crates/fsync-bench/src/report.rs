//! Renders `docs/impl/benchmarks.md` from the JSON-lines results (PT-11.7, PT-11.8).

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::Path;
use std::process::Command;

use crate::BenchError;
use crate::results::{
    BuildRec, CaseRec, CheckpointRec, CommitRec, DatasetKey, ReadRec, ReducerRec, load,
};
use crate::stats::{bytes, dur, int, sig3};

/// Everything `report` reads.
#[derive(Default)]
pub struct Results {
    /// `build.jsonl`.
    pub build: Vec<BuildRec>,
    /// `reads.jsonl`.
    pub reads: Vec<ReadRec>,
    /// `reducer.jsonl`.
    pub reducer: Vec<ReducerRec>,
    /// `checkpoint.jsonl`.
    pub checkpoint: Vec<CheckpointRec>,
    /// `commit.jsonl`.
    pub commit: Vec<CommitRec>,
    /// `cases.jsonl`.
    pub cases: Vec<CaseRec>,
}

impl Results {
    /// Loads every results file of `dir`.
    pub fn load(dir: &Path) -> Result<Results, BenchError> {
        Ok(Results {
            build: load(dir, "build")?,
            reads: load(dir, "reads")?,
            reducer: load(dir, "reducer")?,
            checkpoint: load(dir, "checkpoint")?,
            commit: load(dir, "commit")?,
            cases: load(dir, "cases")?,
        })
    }
}

/// Keeps the last record per key, ordered by key.
fn latest<T: Clone, K: Ord>(v: &[T], key: impl Fn(&T) -> K) -> Vec<T> {
    let mut m = BTreeMap::new();
    for r in v {
        m.insert(key(r), r.clone());
    }
    m.into_values().collect()
}

fn ds_order(k: &DatasetKey) -> (String, u64, u32, String) {
    (k.shape.clone(), k.nodes, k.target, k.variant.clone())
}

fn nodes(n: u64) -> String {
    match n {
        n if n >= 1_000_000_000 && n % 1_000_000_000 == 0 => format!("{}B", n / 1_000_000_000),
        n if n >= 1_000_000 && n % 1_000_000 == 0 => format!("{}M", n / 1_000_000),
        n => int(n),
    }
}

fn cmd(c: &str, args: &[&str]) -> String {
    Command::new(c)
        .args(args)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_else(|| "unknown".into())
}

fn proc_field(file: &str, key: &str) -> String {
    std::fs::read_to_string(file)
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with(key))
                .and_then(|l| l.split(':').nth(1))
                .map(|v| v.trim().to_string())
        })
        .unwrap_or_else(|| "unknown".into())
}

/// The machine header (PT-11.8).
pub fn header() -> String {
    let mut s = String::new();
    let mem_kb: f64 = proc_field("/proc/meminfo", "MemTotal")
        .split_whitespace()
        .next()
        .and_then(|x| x.parse().ok())
        .unwrap_or(0.0);
    let cores = std::thread::available_parallelism().map_or(0, |n| n.get());
    let _ = writeln!(s, "| Item | Value |\n| --- | --- |");
    let _ = writeln!(
        s,
        "| Date | {} |",
        cmd("date", &["-u", "+%Y-%m-%d %H:%M UTC"])
    );
    let _ = writeln!(
        s,
        "| Git commit | `{}` |",
        cmd("git", &["rev-parse", "--short", "HEAD"])
    );
    let _ = writeln!(s, "| rustc | {} |", cmd("rustc", &["--version"]));
    let _ = writeln!(s, "| CPU | {} |", proc_field("/proc/cpuinfo", "model name"));
    let _ = writeln!(s, "| Cores (hardware threads) | {cores} |");
    let _ = writeln!(s, "| RAM | {} |", bytes(mem_kb * 1024.0));
    let _ = writeln!(
        s,
        "| Disk | {} |",
        cmd(
            "sh",
            &["-c", "df -h --output=source,size,fstype . | tail -1"]
        )
    );
    let _ = writeln!(s, "| Kernel | {} |", cmd("uname", &["-sr"]));
    let _ = writeln!(
        s,
        "| Tree format | 1, `PARAMS_V1` = {{min 1024, target 4096, max 16384}} (variants: min = target/4, max = 4·target) |"
    );
    let _ = writeln!(
        s,
        "| Generator | seed `0xF0705EED`, STK `0x11×32`, DK `0x22×32`, SEK `0x33×32` (PT-11.2) |"
    );
    s
}

fn summary5(s: &crate::stats::Summary) -> String {
    let s = s.clamped();
    format!(
        "{} · {} · {} · {} · {}",
        int(s.mean.round() as u64),
        int(s.p50),
        int(s.p90),
        int(s.p99),
        int(s.max)
    )
}

/// Renders the full report: header, the six PT-11.8 tables, then `extra` (findings,
/// commands) verbatim.
pub fn render(dir: &Path, extra: &str) -> Result<String, BenchError> {
    let r = Results::load(dir)?;
    Ok(render_results(&r, &header(), extra))
}

/// W1 inputs without effect: share of inputs and counts by reason.
fn no_effect_text(x: &ReducerRec) -> String {
    let n: u64 = x.no_effect.iter().map(|(_, c)| c).sum();
    if n == 0 {
        return "no effect 0".into();
    }
    let share = 100.0 * n as f64 / x.inputs.max(1) as f64;
    let parts: Vec<String> = x
        .no_effect
        .iter()
        .map(|(r, c)| format!("{r} {}", int(*c)))
        .collect();
    format!("no effect {}% ({})", sig3(share), parts.join(", "))
}

/// Renders from loaded results (testable without the machine header).
pub fn render_results(r: &Results, header: &str, extra: &str) -> String {
    let mut s = String::new();
    let _ = writeln!(
        s,
        "# Tree-at-scale benchmarks (spec 16, prolly-tree.md PT-11)\n"
    );
    let _ = writeln!(
        s,
        "Generated by `fsync-bench report` from the JSON-lines results; the findings and \
         commands sections at the end are written by hand from the same runs.\n"
    );
    s.push_str(header);
    s.push('\n');

    // ---------------------------------------------------------------- M1
    let builds = latest(&r.build, |b| ds_order(&b.key));
    let _ = writeln!(s, "## 1. Tree shape and page sizes (M1)\n");
    let _ = writeln!(
        s,
        "| Shape | Nodes | Leaf entries | Height | Pages (leaf / branch) | Plaintext B/page mean · p50 · p90 · p99 · max | Ciphertext B/page mean | Total ciphertext | Build time |\n| --- | --- | --- | --- | --- | --- | --- | --- | --- |"
    );
    for b in builds
        .iter()
        .filter(|b| b.key.target == 4096 && b.key.variant.is_empty())
    {
        let leaf = b.pages_per_level.first().copied().unwrap_or(0);
        let branch: u64 = b.pages_per_level.iter().skip(1).sum();
        let _ = writeln!(
            s,
            "| {} | {} | {} | {} | {} / {} | {} | {} | {} | {} |",
            b.key.shape,
            nodes(b.key.nodes),
            int(b.leaf_entries),
            b.height,
            int(leaf),
            int(branch),
            summary5(&b.all_plaintext),
            int(b.all_ciphertext.mean.round() as u64),
            bytes(b.all_ciphertext.sum as f64),
            dur(b.build_secs)
        );
    }
    let _ = writeln!(
        s,
        "\nPer level and map (level 0 split into node-map, listing-map and the one mixed page):\n"
    );
    let _ = writeln!(
        s,
        "| Shape | Nodes | Level | Map | Pages | Plaintext B mean · p50 · p90 · p99 · max | Entries/page mean |\n| --- | --- | --- | --- | --- | --- | --- |"
    );
    for b in builds
        .iter()
        .filter(|b| b.key.target == 4096 && b.key.variant.is_empty())
    {
        for l in &b.levels {
            let _ = writeln!(
                s,
                "| {} | {} | {} | {} | {} | {} | {} |",
                b.key.shape,
                nodes(b.key.nodes),
                l.level,
                l.map,
                int(l.plaintext.n),
                summary5(&l.plaintext),
                sig3(l.entries.mean)
            );
        }
    }
    let _ = writeln!(
        s,
        "\n### Dataset shapes\n\n| Shape | Nodes | Node-map / listing entries | Folders | Largest folder | Depth mean · max | Manifests (pages with edges) | Edges | PT-11.4 step 5 |\n| --- | --- | --- | --- | --- | --- | --- | --- | --- |"
    );
    for b in builds.iter().filter(|b| b.key.variant.is_empty()) {
        let v = match &b.verify {
            None => "not run".to_string(),
            Some(v) => format!(
                "Builder {}, replay of {} ops {}",
                if v.builder_equal {
                    "equal"
                } else {
                    "DIFFERENT"
                },
                int(v.replay_ops),
                if v.replay_equal { "equal" } else { "DIFFERENT" }
            ),
        };
        let _ = writeln!(
            s,
            "| {}{} | {} | {} / {} | {} | {} | {} · {} | {} | {} | {} |",
            b.key.shape,
            if b.key.target != 4096 {
                format!(" @{}", b.key.target)
            } else {
                String::new()
            },
            nodes(b.key.nodes),
            int(b.node_entries),
            int(b.listing_entries),
            int(b.folders),
            int(b.largest_folder),
            sig3(b.depth.mean),
            b.depth.max,
            int(b.manifests),
            int(b.edges),
            v
        );
    }

    // ---------------------------------------------------------------- M2
    let reads = latest(&r.reads, |x| {
        (
            ds_order(&x.key),
            [
                "open path",
                "list 100",
                "list largest",
                "list 100 + records",
                "list 100 (non-empty)",
                "list 100 + records (non-empty)",
                "move",
            ]
            .iter()
            .position(|o| *o == x.op)
            .unwrap_or(9),
            // Unknown operations stay distinct.
            x.op.clone(),
            ["cold", "pinned", "warm"]
                .iter()
                .position(|c| *c == x.cache)
                .unwrap_or(9),
        )
    });
    let _ = writeln!(s, "\n## 2. Page reads per operation (M2)\n");
    let _ = writeln!(
        s,
        "| Shape | Nodes | Operation | Cache | Pages/op mean · p50 · p99 · max | Round trips/op mean | KiB/op mean | Latency p50 · p99 | Notes |\n| --- | --- | --- | --- | --- | --- | --- | --- | --- |"
    );
    for x in reads.iter().filter(|x| x.key.target == 4096) {
        let mut x = x.clone();
        x.pages = x.pages.clamped();
        x.latency_us = x.latency_us.clamped();
        let _ = writeln!(
            s,
            "| {} | {} | {} | {} | {} · {} · {} · {} | {} | {} | {} · {} | {} |",
            x.key.shape,
            nodes(x.key.nodes),
            x.op,
            x.cache,
            sig3(x.pages.mean),
            int(x.pages.p50),
            int(x.pages.p99),
            int(x.pages.max),
            sig3(x.calls.mean),
            sig3(x.bytes.mean / 1024.0),
            dur(x.latency_us.p50 as f64 / 1e6),
            dur(x.latency_us.p99 as f64 / 1e6),
            x.notes
        );
    }

    // ---------------------------------------------------------------- M3
    let cps = latest(&r.checkpoint, |c| (ds_order(&c.key), c.k));
    let _ = writeln!(s, "\n## 3. Checkpoint cost (M3)\n");
    let _ = writeln!(
        s,
        "| Shape | Nodes | K ops | Overlay keys | Pages written (L0 / L1 / L≥2) | Bytes written | Bytes/op | Edges to register | Hash-only time | Seal time | Verify pages | Verify time |\n| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |"
    );
    for c in cps.iter().filter(|c| c.key.target == 4096) {
        let l0 = c.pages_per_level.first().copied().unwrap_or(0);
        let l1 = c.pages_per_level.get(1).copied().unwrap_or(0);
        let l2: u64 = c.pages_per_level.iter().skip(2).sum();
        let _ = writeln!(
            s,
            "| {} | {} | {} | {} | {} / {} / {} | {} | {} | {} | {} | {} | {} | {} |",
            c.key.shape,
            nodes(c.key.nodes),
            int(c.k),
            int(c.mutations),
            int(l0),
            int(l1),
            int(l2),
            bytes(c.bytes as f64),
            bytes(c.bytes as f64 / c.k.max(1) as f64),
            int(c.edges),
            dur(c.hash_secs),
            dur(c.seal_secs),
            int(c.verify_pages),
            dur(c.verify_secs)
        );
    }

    // ---------------------------------------------------------------- M4
    // A commit run measures every point once per round (fresh log, then after the
    // prefill); the n-th record of a (path, ops, writers) point in file order belongs to
    // round n. Later runs replace earlier ones round by round.
    let mut seen: BTreeMap<(String, u64, u64), usize> = BTreeMap::new();
    let mut keyed = Vec::new();
    for c in &r.commit {
        let n = seen
            .entry((c.path.clone(), c.ops_per_batch, c.writers))
            .or_insert(0);
        keyed.push((*n, c.clone()));
        *n += 1;
    }
    let commits: Vec<CommitRec> = latest(&keyed, |(round, c)| {
        (
            ["server in-process", "server HTTP", "client verify"]
                .iter()
                .position(|p| *p == c.path)
                .unwrap_or(9),
            *round,
            c.ops_per_batch,
            c.writers,
        )
    })
    .into_iter()
    .map(|(_, c)| c)
    .collect();
    let _ = writeln!(s, "\n## 4. Write rate (M4)\n");
    let _ = writeln!(
        s,
        "| Path | Ops/batch | Writers | Log prefill | Batches/s | Ops/s | Latency p50 · p99 | Sig verify (server: core share; client: time share) | Batch bytes |\n| --- | --- | --- | --- | --- | --- | --- | --- | --- |"
    );
    for c in &commits {
        let mut c = c.clone();
        c.latency_us = c.latency_us.clamped();
        let lat = if c.latency_us.n > 0 {
            format!(
                "{} · {}",
                dur(c.latency_us.p50 as f64 / 1e6),
                dur(c.latency_us.p99 as f64 / 1e6)
            )
        } else {
            "–".into()
        };
        let _ = writeln!(
            s,
            "| {} | {} | {} | {} | {} | {} | {} | {} | {} |",
            c.path,
            int(c.ops_per_batch),
            c.writers,
            int(c.prefill),
            sig3(c.batches_per_sec),
            sig3(c.ops_per_sec),
            lat,
            if c.sig_share > 0.0 {
                format!("{}%", sig3((c.sig_share * 100.0).min(100.0)))
            } else {
                "–".into()
            },
            bytes(c.batch_bytes as f64)
        );
    }
    let red = latest(&r.reducer, |x| ds_order(&x.key));
    for x in red.iter().filter(|x| x.key.target == 4096) {
        let _ = writeln!(
            s,
            "| reducer warm @ {} {} | 1 | 1 | – | – | {} ({} items/s) | – | – | {} pages, {} KiB read/input; {} |",
            x.key.shape,
            nodes(x.key.nodes),
            sig3(x.inputs_per_sec),
            sig3(x.items_per_sec),
            sig3(x.pages_per_input),
            sig3(x.bytes_per_input / 1024.0),
            no_effect_text(x)
        );
    }

    // ---------------------------------------------------------------- M5
    let _ = writeln!(s, "\n## 5. Page-size variants (M5)\n");
    let _ = writeln!(
        s,
        "| Shape | Target | Nodes | Height | Open path pages cold mean · p50 · warm mean | Open path KiB cold | Checkpoint bytes/op @ K=1e4 | Edges/op @ K=1e4 | Pages total | Total ciphertext |\n| --- | --- | --- | --- | --- | --- | --- | --- | --- | --- |"
    );
    for b in builds.iter().filter(|b| b.key.variant.is_empty()) {
        let k = &b.key;
        let has_variant = builds
            .iter()
            .any(|o| o.key.shape == k.shape && o.key.nodes == k.nodes && o.key.target != 4096);
        if !has_variant {
            continue;
        }
        let rd = |cache: &str| {
            reads
                .iter()
                .find(|x| x.key == *k && x.op == "open path" && x.cache == cache)
                .map(|x| (x.pages.mean, x.bytes.mean, x.pages.p50))
        };
        let cp = cps.iter().find(|c| c.key == *k && c.k == 10_000);
        let _ = writeln!(
            s,
            "| {} | {} | {} | {} | {} · {} · {} | {} | {} | {} | {} | {} |",
            k.shape,
            int(u64::from(k.target)),
            nodes(k.nodes),
            b.height,
            rd("cold").map_or("–".into(), |x| sig3(x.0)),
            rd("cold").map_or("–".into(), |x| int(x.2)),
            rd("warm").map_or("–".into(), |x| sig3(x.0)),
            rd("cold").map_or("–".into(), |x| sig3(x.1 / 1024.0)),
            cp.map_or("–".into(), |c| bytes(c.bytes as f64 / c.k as f64)),
            cp.map_or("–".into(), |c| sig3(c.edges as f64 / c.k as f64)),
            int(b.pages_per_level.iter().sum()),
            bytes(b.all_ciphertext.sum as f64)
        );
    }

    // ---------------------------------------------------------------- M6, M7
    let cases = latest(&r.cases, |c| (ds_order(&c.key), c.case.clone()));
    let _ = writeln!(s, "\n## 6. Adversarial run (M6) and whole tree (M7)\n");
    let _ = writeln!(
        s,
        "| Dataset | Case | Pages | Max page B | Pages rewritten per insert | Bytes | Time | Notes |\n| --- | --- | --- | --- | --- | --- | --- | --- |"
    );
    for c in &cases {
        let _ = writeln!(
            s,
            "| {} {} | {} | {} | {} | {} | {} | {} | {} |",
            c.key.shape,
            nodes(c.key.nodes),
            c.case,
            int(c.pages),
            if c.max_page > 0 {
                int(c.max_page)
            } else {
                "–".into()
            },
            c.rewritten.map_or("–".into(), int),
            bytes(c.bytes as f64),
            dur(c.secs),
            c.notes
        );
    }
    s.push('\n');
    s.push_str(extra);
    if !s.ends_with('\n') {
        s.push('\n');
    }
    s
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::stats::Summary;

    /// PT-11.8: every table is present, numbers use the required formats, later records
    /// of the same key replace earlier ones.
    #[test]
    fn renders_tables_pt_11_8() {
        let key = DatasetKey {
            shape: "drive".into(),
            nodes: 10_000_000,
            target: 4096,
            variant: String::new(),
        };
        let mut r = Results::default();
        let sum = Summary {
            n: 10,
            mean: 3974.3,
            p50: 3079,
            p90: 7827,
            p99: 14567,
            max: 16923,
            sum: 3_513_286_345,
        };
        let rr = ReadRec {
            key: key.clone(),
            op: "open path".into(),
            cache: "cold".into(),
            ops: 1,
            pages: sum,
            bytes: sum,
            latency_us: sum,
            calls: sum,
            notes: "n".into(),
        };
        r.reads.push(ReadRec {
            notes: "old".into(),
            ..rr.clone()
        });
        r.reads.push(rr);
        r.cases.push(CaseRec {
            key: key.clone(),
            case: "c".into(),
            pages: 1234,
            max_page: 16_400,
            rewritten: Some(3700),
            bytes: 1 << 20,
            secs: 2.5,
            plaintext: sum,
            notes: String::new(),
        });
        r.reducer.push(ReducerRec {
            key: key.clone(),
            items: 900,
            inputs: 1000,
            inputs_per_sec: 5000.0,
            items_per_sec: 4500.0,
            pages_per_input: 2.0,
            bytes_per_input: 8192.0,
            no_effect: vec![("AlreadyDeleted".into(), 12)],
            secs: 0.2,
        });
        let md = render_results(&r, "HEADER\n", "## Findings\n");
        for h in [
            "## 1. Tree shape and page sizes (M1)",
            "## 2. Page reads per operation (M2)",
            "## 3. Checkpoint cost (M3)",
            "## 4. Write rate (M4)",
            "## 5. Page-size variants (M5)",
            "## 6. Adversarial run (M6) and whole tree (M7)",
            "## Findings",
            "HEADER",
        ] {
            assert!(md.contains(h), "{h}");
        }
        assert!(
            md.contains("| drive | 10M | open path | cold | 3,974 · 3,079 · 14,567 · 16,923 |")
        );
        assert!(!md.contains("| old |"));
        assert!(md.contains("| 1,234 | 16,400 | 3,700 | 1.00 MiB | 2.50 s |"));
        // W1 shows how many inputs had no effect (finding: throughput of no-ops).
        assert!(
            md.contains("8.00 KiB read/input; no effect 1.20% (AlreadyDeleted 12) |"),
            "{md}"
        );
    }
}
