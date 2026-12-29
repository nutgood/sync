//! `fsync-bench` CLI (prolly-tree.md PT-11.7).
#![forbid(unsafe_code)]

mod storage;

use std::fs::File;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use fsync_bench::commit::{self, CommitOpts};
use fsync_bench::datagen::ShapeKind;
use fsync_bench::dataset::{self, BuildOpts, Dataset};
use fsync_bench::results::Recorder;
use fsync_bench::work::{self, OpsOpts, ReadOp, ReadOpts};
use fsync_bench::{BenchError, report};

#[derive(Parser)]
#[command(
    name = "fsync-bench",
    about = "Tree-at-scale benchmarks (spec 16, PT-11)"
)]
struct Cli {
    /// Directory of the JSON-lines results.
    #[arg(long, global = true, default_value = "target/bench-results")]
    results: PathBuf,
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Compare sealed v1 and compact tree sizes. Streams pages by default.
    Storage {
        #[arg(long)]
        shape: String,
        /// Node count including ROOT (scientific notation accepted).
        #[arg(long)]
        nodes: String,
        #[arg(long, default_value_t = 4096)]
        target: u32,
        /// Reopen every sealed page and compare its logical plaintext.
        #[arg(long)]
        verify: bool,
        /// Also measure new pages after K W1 items (e.g. 1,100,1e3).
        /// Temporarily stores the full compact tree and index under --results.
        /// After an interruption, check the printed checkpoint-* path for leftover data.
        #[arg(long, value_delimiter = ',', value_parser = num)]
        changes: Vec<u64>,
    },
    /// Build a dataset (PT-11.4; M1).
    Build {
        #[arg(long)]
        shape: String,
        /// Node count (`1e7` accepted).
        #[arg(long)]
        nodes: String,
        #[arg(long)]
        dir: PathBuf,
        #[arg(long, default_value_t = 4096)]
        target: u32,
        /// Also check parallel build == Builder == reducer replay (PT-11.4 step 5).
        #[arg(long)]
        verify: bool,
    },
    /// Read workloads R1-R3 in three cache states (M2).
    Reads {
        #[arg(long)]
        dir: PathBuf,
        #[arg(long, default_value = "10000")]
        ops: String,
        #[arg(long, default_value = "10000")]
        warmup: String,
        /// Comma-separated subset: open,list,largest,records,move.
        #[arg(long)]
        only: Option<String>,
        /// Cache states subset: cold,pinned,warm.
        #[arg(long)]
        caches: Option<String>,
    },
    /// W1 reducer throughput and W2 checkpoint cost (M3, M4).
    Ops {
        #[arg(long)]
        dir: PathBuf,
        /// Checkpoint points in stream items, e.g. `1e3,1e4,1e5,1e6`.
        #[arg(long, default_value = "1e3,1e4,1e5,1e6")]
        k: String,
        #[arg(long, default_value = "10000")]
        warmup: String,
    },
    /// M6 adversarial forced-cut run.
    Adversarial {
        #[arg(long)]
        dir: PathBuf,
        #[arg(long, default_value = "1e6")]
        children: String,
    },
    /// M7 whole-tree download with verification.
    Whole {
        #[arg(long)]
        dir: PathBuf,
    },
    /// W3 server commit path and W4 client verification (M4).
    Commit {
        /// Server data directory.
        #[arg(long)]
        dir: PathBuf,
        #[arg(long, default_value_t = 60.0)]
        seconds: f64,
        /// Log prefill of the second round (0 = none).
        #[arg(long, default_value = "1e6")]
        prefill: String,
        /// Run the prefill commits with the data directory moved here (e.g. a tmpfs; must
        /// not exist); it is moved back before the second round is measured.
        #[arg(long)]
        prefill_dir: Option<PathBuf>,
        /// Ops per batch; `max` = the largest batch under 1 MiB.
        #[arg(long, default_value = "1,16,256,max")]
        sizes: String,
        #[arg(long, default_value = "1,8")]
        writers: String,
        #[arg(long, default_value = "16,256")]
        http_sizes: String,
        #[arg(long, default_value_t = 4096)]
        verify_cap: usize,
    },
    /// Render the results as Markdown (PT-11.8).
    Report {
        /// New file. `docs/impl/benchmarks.md` is edited by hand, so copy tables into it.
        #[arg(long)]
        out: PathBuf,
        /// Extra Markdown appended verbatim (commands, conclusions).
        #[arg(long)]
        notes: Option<PathBuf>,
    },
}

fn num(s: &str) -> Result<u64, BenchError> {
    let s = s.trim().replace('_', "");
    if let Ok(n) = s.parse::<u64>() {
        return Ok(n);
    }
    let f: f64 = s
        .parse()
        .map_err(|_| BenchError::Usage(format!("not a number: {s}")))?;
    if !(0.0..=1.8e19).contains(&f) || f.fract() != 0.0 {
        return Err(BenchError::Usage(format!("not a count: {s}")));
    }
    Ok(f as u64)
}

fn list(s: &str) -> Result<Vec<u64>, BenchError> {
    s.split(',').filter(|x| !x.is_empty()).map(num).collect()
}

/// Never replaces a file: the published report has findings no results file contains.
fn write_new(out: &Path, md: &str) -> Result<(), BenchError> {
    let mut f = File::create_new(out).map_err(|e| match e.kind() {
        ErrorKind::AlreadyExists => {
            BenchError::Usage(format!("{} exists, choose a new --out", out.display()))
        }
        _ => e.into(),
    })?;
    f.write_all(md.as_bytes())?;
    Ok(())
}

fn run(cli: Cli) -> Result<(), BenchError> {
    let res = cli.results;
    match cli.cmd {
        Cmd::Storage {
            shape,
            nodes,
            target,
            verify,
            changes,
        } => {
            let kind = ShapeKind::parse(&shape)
                .ok_or_else(|| BenchError::Usage("shape is drive or music".into()))?;
            let report = storage::measure(kind, num(&nodes)?, target, verify, changes, &res)?;
            println!("{}", serde_json::to_string(&report)?);
        }
        Cmd::Build {
            shape,
            nodes,
            dir,
            target,
            verify,
        } => {
            let shape = ShapeKind::parse(&shape)
                .ok_or_else(|| BenchError::Usage("shape is drive or music".into()))?;
            let results = Recorder::start(&res, &dir)?;
            let rec = dataset::build(&BuildOpts {
                shape,
                nodes: num(&nodes)?,
                target,
                dir,
                verify,
            })?;
            eprintln!(
                "built {} {} nodes: height {}, {} pages, {:.1} s",
                rec.key.shape,
                rec.key.nodes,
                rec.height,
                rec.pages_per_level.iter().sum::<u64>(),
                rec.build_secs
            );
            if let Some(v) = &rec.verify
                && !(v.builder_equal && v.replay_equal)
            {
                results.append("build", &rec)?;
                return Err(BenchError::Check(format!("PT-11.4 step 5 failed: {v:?}")));
            }
            results.append("build", &rec)?;
        }
        Cmd::Reads {
            dir,
            ops,
            warmup,
            only,
            caches,
        } => {
            let ds = Dataset::open(&dir)?;
            let which: Vec<ReadOp> = match only {
                None => ReadOp::ALL.to_vec(),
                Some(s) => s
                    .split(',')
                    .map(|x| {
                        ReadOp::parse(x)
                            .ok_or_else(|| BenchError::Usage(format!("unknown read op {x}")))
                    })
                    .collect::<Result<_, _>>()?,
            };
            let cs: Vec<work::CacheState> = match caches {
                None => work::CacheState::ALL.to_vec(),
                Some(s) => s
                    .split(',')
                    .map(|x| {
                        work::CacheState::ALL
                            .into_iter()
                            .find(|c| c.as_str() == x)
                            .ok_or_else(|| BenchError::Usage(format!("unknown cache {x}")))
                    })
                    .collect::<Result<_, _>>()?,
            };
            let o = ReadOpts {
                ops: num(&ops)?,
                warmup: num(&warmup)?,
            };
            let results = Recorder::start(&res, &dir)?;
            for op in which {
                for &c in &cs {
                    let r = work::read_point(&ds, op, c, o)?;
                    eprintln!(
                        "{} {}: pages/op {:.2} (p99 {}), p50 {} µs",
                        r.op, r.cache, r.pages.mean, r.pages.p99, r.latency_us.p50
                    );
                    results.append("reads", &r)?;
                }
            }
        }
        Cmd::Ops { dir, k, warmup } => {
            let ds = Dataset::open(&dir)?;
            let results = Recorder::start(&res, &dir)?;
            let (w1, cps) = work::ops(
                &ds,
                &OpsOpts {
                    ks: list(&k)?,
                    warmup: num(&warmup)?,
                },
            )?;
            eprintln!(
                "W1: {:.0} inputs/s, {:.2} pages/input",
                w1.inputs_per_sec, w1.pages_per_input
            );
            results.append("reducer", &w1)?;
            for c in cps {
                eprintln!(
                    "W2 K={}: {} pages, {} B, seal {:.2} s, verify {} pages {:.2} s",
                    c.k,
                    c.pages_per_level.iter().sum::<u64>(),
                    c.bytes,
                    c.seal_secs,
                    c.verify_pages,
                    c.verify_secs
                );
                results.append("checkpoint", &c)?;
            }
        }
        Cmd::Adversarial { dir, children } => {
            let ds = Dataset::open(&dir)?;
            let results = Recorder::start(&res, &dir)?;
            for r in work::adversarial(&ds, num(&children)?)? {
                eprintln!("{}: {} pages, rewritten {:?}", r.case, r.pages, r.rewritten);
                results.append("cases", &r)?;
            }
        }
        Cmd::Whole { dir } => {
            let ds = Dataset::open(&dir)?;
            let results = Recorder::start(&res, &dir)?;
            let r = work::whole_tree(&ds)?;
            eprintln!("{}: {} pages in {:.1} s", r.case, r.pages, r.secs);
            results.append("cases", &r)?;
        }
        Cmd::Commit {
            dir,
            seconds,
            prefill,
            prefill_dir,
            sizes,
            writers,
            http_sizes,
            verify_cap,
        } => {
            let max = commit::max_ops_per_batch()?;
            let sizes = sizes
                .split(',')
                .map(|s| if s == "max" { Ok(max) } else { num(s) })
                .collect::<Result<Vec<_>, _>>()?;
            let results = Recorder::start(&res, &dir)?;
            commit::run(
                &CommitOpts {
                    dir,
                    seconds,
                    sizes,
                    writers: list(&writers)?,
                    prefill: num(&prefill)?,
                    prefill_dir,
                    http_sizes: list(&http_sizes)?,
                    verify_cap,
                },
                &mut |r| results.append("commit", r),
            )?;
        }
        Cmd::Report { out, notes } => {
            let extra = match notes {
                Some(p) => std::fs::read_to_string(p)?,
                None => String::new(),
            };
            let md = report::render(&res, &extra)?;
            write_new(&out, &md)?;
            eprintln!("wrote {}", out.display());
        }
    }
    Ok(())
}

fn main() -> ExitCode {
    match run(Cli::parse()) {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PT-11.7: counts accept `1e9`-style input; non-integers and negatives are refused.
    #[test]
    fn parses_counts() {
        assert_eq!(num("1e9").unwrap(), 1_000_000_000);
        assert_eq!(num("10000").unwrap(), 10_000);
        assert_eq!(num("1_000").unwrap(), 1_000);
        assert!(num("1.5").is_err());
        assert!(num("-1").is_err());
        assert!(num("x").is_err());
        assert_eq!(list("1e3,1e4").unwrap(), vec![1_000, 10_000]);
    }

    /// PT-11.7: `report` names its output and never replaces an existing file.
    #[test]
    fn report_keeps_existing_files() {
        assert!(Cli::try_parse_from(["fsync-bench", "report"]).is_err());
        let d = tempfile::tempdir().unwrap();
        let out = d.path().join("report.md");
        let report = || {
            let args = ["fsync-bench", "report", "--results"].map(PathBuf::from);
            let rest = [d.path().join("results"), "--out".into(), out.clone()];
            run(Cli::try_parse_from(args.into_iter().chain(rest)).unwrap())
        };
        report().unwrap();
        std::fs::write(&out, "edited by hand").unwrap();
        assert!(report().unwrap_err().to_string().contains("choose a new"));
        assert_eq!(std::fs::read_to_string(&out).unwrap(), "edited by hand");
    }
}
