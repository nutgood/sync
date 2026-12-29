#!/usr/bin/env python3
"""Compare both confidentiality modes on managed and native local storage.

Requires Linux, the release drive and drive-web binaries, built web assets,
and Playwright Chromium. Uses fresh profiles, loopback servers and temporary
SQLite databases. Defaults to 1 MB plus 24 small files on the local link.
--full adds 10, 100 and 1,000 MB and four shaped links. --all-sizes uses
the same workloads on loopback. --compare alternates two builds per case
on identical inputs. It needs an even number of trials to balance run order.
--resume continues only with the builds, harness, browser and arguments
recorded in study.json.
--selection-only measures the ZIP workflow and records HTTP reads.
--networks chooses specific links, e.g. --networks local remote mobile.
"""
import argparse
from copy import copy
import csv
from collections import defaultdict
import hashlib
from itertools import product
import json
import os
from pathlib import Path
import random
import secrets
import shutil
import subprocess
import tempfile

ROOT = Path(__file__).resolve().parents[1]
DRIVE = ROOT / "drive"
LINKS = {
    "local": (0, 0, 0), "fiber": (1000, 1000, 10), "remote": (200, 200, 150),
    "home": (50, 250, 40), "mobile": (10, 40, 90),
}
STUDY = "study.json"
# Everything that decides what a run does and when its timers stop.
HARNESS = (
    Path(__file__).resolve(), DRIVE / "package-lock.json", DRIVE / "tests/transfer-bench.spec.ts",
    DRIVE / "tests/selection-bench.spec.ts", DRIVE / "tests/actions.ts", DRIVE / "tests/fixtures.ts",
    DRIVE / "tests/drive-web.ts", DRIVE / "tests/benchmark", DRIVE / "tests/ports.ts",
    DRIVE / "playwright.config.ts", DRIVE / "src/recovery.ts",
)
LAYOUTS = ("managed", "native")
MODES = ("e2ee", "plaintext")
FIELDS = (
    "network", "up", "down", "rtt", "layout", "confidentiality", "trial",
    "count", "bytes", "feedbackMs", "localMs", "uploadMs", "downloadMs",
    "publishedMs", "sent", "received", "objectBytes", "publicBytes",
    "peerMBps", "saveMBps", "storageRatio",
)


def sample(r):
    """Validate one verified measurement. All rates use decimal units."""
    required = {"trial", "rtt", "up", "down", "uploadMs", "downloadMs", "localMs",
                "sent", "received", "objectBytes", "publicBytes"}
    if "mb" in r:
        if "count" in r or "size" in r:
            raise ValueError("Ambiguous workload")
        required.update(("mb", "feedbackMs"))
    else:
        required.update(("count", "size"))
    if r.get("layout") == "native":
        required.add("publishedMs")
    if any(type(r.get(k)) is not int or r[k] < 0 for k in required):
        raise ValueError("Missing or invalid measurement")
    if r["trial"] < 1 or r["localMs"] > r["uploadMs"] or r.get("feedbackMs", 0) > r["localMs"]:
        raise ValueError("Unexpected trial or visibility times")
    mode, layout, link = r["confidentiality"], r["layout"], r["network"]
    if (mode not in MODES or layout not in LAYOUTS or link not in LINKS or
            (r["up"], r["down"], r["rtt"]) != LINKS[link] or
            (r["backend"], r["deployment"], r["profile"]) != ("sqlite-files", "split", "disk")):
        raise ValueError("Unexpected profile or link")
    if "mb" in r:
        if r["mb"] not in (1, 10, 100, 1000):
            raise ValueError("Unexpected file size")
        count, size = 1, r["mb"] * 1_000_000
    else:
        count, size = r["count"], r["size"]
        if (count, size) != (24, 64_000):
            raise ValueError("Unexpected selection")
    total = size * count
    if (min(r["uploadMs"], r["downloadMs"], r["localMs"], total) <= 0 or
            min(r["sent"], r["received"], r["objectBytes"]) < total):
        raise ValueError("Missing timing or incomplete transfer")
    if layout == "native":
        if (r["publishedMs"] <= 0 or r["publicBytes"] < total or
                (mode == "e2ee" and r["publicBytes"] == total) or
                (mode == "plaintext" and r["publicBytes"] != total)):
            raise ValueError("Missing native publication")
    elif r["publicBytes"] or r.get("publishedMs") is not None:
        raise ValueError("Unexpected projection for managed storage")
    return {**{k: r.get(k) for k in FIELDS}, "count": count, "bytes": total,
            "peerMBps": round(total / (1000 * r["uploadMs"]), 3),
            "saveMBps": round(total / (1000 * r["downloadMs"]), 3),
            "storageRatio": round((r["objectBytes"] + r["publicBytes"]) / total, 6)}


def export(paths, output, links, workloads, trials, selection_only=False):
    rows = {}
    counts = ("singleReads", "groupedReads") if selection_only else ()
    for path in paths:
        for line in path.read_text().splitlines():
            raw = json.loads(line)
            r = sample(raw)
            if counts:
                if (r["count"] != 24 or any(type(raw.get(k)) is not int or raw[k] < 0 for k in counts)
                        or not sum(raw[k] for k in counts)):
                    raise ValueError("Missing or invalid selection read counts")
                r.update((k, raw[k]) for k in counts)
            key = (r["network"], r["layout"], r["confidentiality"], r["trial"], r["bytes"])
            if key in rows:
                raise ValueError(f"Duplicate sample {key}")
            rows[key] = r
    keys = list(product(links, LAYOUTS, MODES, range(1, trials + 1), workloads))
    if set(keys) != set(rows):
        raise ValueError(f"Missing or unexpected samples: {set(keys) ^ set(rows)}")
    with output.open("x", newline="") as f:
        writer = csv.DictWriter(f, (*FIELDS, *counts), lineterminator="\n")
        writer.writeheader()
        writer.writerows(rows[key] for key in keys)


def write_inputs(folder, seed, trial, sizes):
    """Create the files the browser tests would otherwise fill with new random bytes.

    A resumed trial recreates the same incompressible contents from the seed.
    """
    folder.mkdir()
    files = [(f"selection-{trial}-{i}.bin", 64_000) for i in range(24)]
    files += [(f"bench-{mb}-{trial}.bin", mb * 1_000_000) for mb in sizes]
    for name, size in files:
        source = random.Random(f"{seed}/{name}")
        with (folder / name).open("xb") as out:
            for _ in range(size // 4000):
                out.write(source.randbytes(4000))
    return {name for name, _ in files}


def digest(*paths):
    """Hash files, and the names and contents of every file in directories."""
    total = hashlib.sha256()
    for root in paths:
        files = sorted(p for p in root.rglob("*") if p.is_file()) if root.is_dir() else [root]
        for path in files:
            with path.open("rb") as f:
                content = hashlib.file_digest(f, "sha256").hexdigest()
            total.update(f"{path.relative_to(root.parent)}\0{content}\n".encode())
    return total.hexdigest()


def snapshot(build, folder):
    """Measure a private copy, so a rebuild during the study cannot change it."""
    folder.mkdir()
    for name in ("drive", "drive-web"):
        shutil.copy2(build.bin_dir / name, folder / name)
    shutil.copytree(build.web, folder / "web")
    build.bin_dir, build.web = folder, folder / "web"


def browser_env():
    # Do not inherit a deployment, data directory, test profile or Node preload.
    env = {k: v for k, v in os.environ.items()
           if k != "NODE_OPTIONS" and not k.startswith(("DRIVE_", "FSYNC_", "AWS_"))}
    if os.environ.get("DRIVE_BROWSER_PATH"):
        env["DRIVE_BROWSER_PATH"] = os.environ["DRIVE_BROWSER_PATH"]
    return env


def browser_version():
    # Ask the same headless browser that Playwright will launch. A path alone
    # misses in-place updates, including updates to Playwright's bundled build.
    probe = """
        import {chromium} from "@playwright/test";
        const executablePath = process.env.DRIVE_BROWSER_PATH || process.env.CHROMIUM_PATH || undefined;
        const browser = await chromium.launch({executablePath});
        try { console.log(browser.version()); } finally { await browser.close(); }
    """
    return subprocess.check_output(["node", "--input-type=module", "-e", probe],
                                   text=True, cwd=DRIVE, env=browser_env()).strip()


def describe(args, builds, links, sizes):
    """What every measurement of a study must share."""
    browser = os.environ.get("DRIVE_BROWSER_PATH") or os.environ.get("CHROMIUM_PATH")
    study = {
        "networks": list(links), "sizes": list(sizes), "trials": args.trials,
        "selection_only": args.selection_only,
        "browser": os.path.realpath(browser) if browser else "bundled",
        "browser version": browser_version(),
        "harness": digest(*HARNESS), "admin assets": digest(DRIVE / "dist-admin"),
    }
    for name, build in builds.items():
        label = "baseline" if name == "before" else "current"
        for part in ("drive", "drive-web", "web"):
            study[f"{label} {part}"] = digest(build.bin_dir / part)
    return study


def study_seed(out, resume, study):
    """Record the study, or check that a resumed one is the same. Returns the input seed."""
    path = out / STUDY
    if not resume:
        seed = secrets.token_hex(16)
        with path.open("x") as f:
            f.write(json.dumps({"seed": seed, **study}, indent=2) + "\n")
        return seed
    # Older studies did not record their inputs or builds.
    if path.is_symlink() or not path.is_file():
        raise ValueError(f"Cannot tell which inputs and builds to continue with without {path}")
    saved = json.loads(path.read_text())
    seed = saved.pop("seed", None)
    changed = sorted(k for k in saved.keys() | study.keys() if saved.get(k) != study.get(k))
    if not seed or changed:
        raise ValueError("Resume needs what the study started with. Different: " + ", ".join(changed or ["seed"]))
    return seed


def pending(path, mode, layout, trial, links, sizes):
    """Resume only verified rows. Group links needing the same workloads."""
    remaining = set(product(links, (0, *sizes)))  # 0 denotes the small selection.
    if path.is_symlink():
        raise ValueError(f"Refusing linked report {path}")
    if path.exists():
        content = path.read_bytes()
        if content and not content.endswith(b"\n"):
            raise ValueError(f"Truncated report {path}")
        for line in content.splitlines():
            raw = json.loads(line)
            row = sample(raw)
            cell = row["network"], raw.get("mb", 0)
            if ((row["confidentiality"], row["layout"], row["trial"]) != (mode, layout, trial)
                    or cell not in remaining):
                raise ValueError(f"Unexpected or duplicate sample in {path}: {cell}")
            remaining.remove(cell)
    groups = defaultdict(list)
    for link in links:
        todo = tuple(n for n in (0, *sizes) if (link, n) in remaining)
        if todo:
            groups[todo].append(link)
    return groups


def run(args, tmp, mode, layout, trial, links, sizes):
    path = args.out / f"{args.prefix}{mode}-{layout}-{trial}.jsonl"
    for workloads, networks in pending(path, mode, layout, trial, links, sizes).items():
        measure(args, tmp, mode, layout, trial, networks, workloads, path)
    return path


def measure(args, tmp, mode, layout, trial, links, workloads, path):
    sizes = [n for n in workloads if n]
    env = browser_env()
    env.update(
        DRIVE_BIN=str(args.bin_dir / "drive"), DRIVE_BENCH_WEB_BIN=str(args.bin_dir / "drive-web"),
        DRIVE_BENCH_WEB=str(args.web), FSYNC_TEST_PROFILE=mode, DRIVE_BENCH_LAYOUT=layout,
        DRIVE_SELECTION_BENCH=str(int(0 in workloads)), DRIVE_TRANSFER_BENCH=str(int(bool(sizes))),
        DRIVE_BENCH_FIRST=str(trial),
        DRIVE_BENCH_NETWORKS=",".join(links), DRIVE_BENCH_MB=",".join(map(str, sizes)),
        DRIVE_BENCH_FILES=str(tmp / "inputs"), DRIVE_BENCH_REPORT=str(path),
        DRIVE_BENCH_PROFILE="disk",
        # Fail before measuring if an input is missing. The tests must not create another.
        DRIVE_BENCH_GENERATE="0",
    )
    subprocess.run(
        ["node_modules/.bin/playwright", "test", "--workers=1", "--output", tmp / "test",
         "tests/transfer-bench.spec.ts", "tests/selection-bench.spec.ts"],
        check=True, cwd=DRIVE, env=env,
    )


def order(trial, builds):
    """Keep builds adjacent within each case. Reverse order on even trials."""
    cases = list(product(LAYOUTS, MODES, builds))
    return cases if trial % 2 else reversed(cases)


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("out", type=Path, help="New directory to create for JSONL and CSV measurements")
    p.add_argument("--full", action="store_true")
    p.add_argument("--all-sizes", action="store_true")
    p.add_argument("--selection-only", action="store_true",
                   help="Only measure the selection of 24 small files, including request counts")
    p.add_argument("--networks", choices=LINKS, nargs="+",
                   help="Override the default network list for this run")
    p.add_argument("--compare", type=Path,
                   help="Baseline build directory containing drive, drive-web and dist-drive/ "
                        "(requires an even number of --trials)")
    p.add_argument("--resume", action="store_true",
                   help="Continue an interrupted run with the same builds, harness, browser and arguments")
    p.add_argument("--trials", type=int, default=1)
    p.add_argument("--bin-dir", type=Path, default=ROOT / "target/release")
    p.add_argument("--web", type=Path, default=DRIVE / "dist-drive")
    args = p.parse_args()
    if not 1 <= args.trials <= 100:
        p.error("Use 1 to 100 trials")
    if args.compare and args.trials % 2:
        p.error("Use an even number of trials with --compare, so each build goes first equally often")
    args.out = args.out.resolve()
    args.web = args.web.resolve(strict=True)
    args.bin_dir = args.bin_dir.resolve(strict=True)
    args.prefix = ""
    builds = {"transfers": args}
    if args.compare:
        baseline = copy(args)
        baseline.bin_dir = args.compare.resolve(strict=True)
        baseline.web = baseline.bin_dir / "dist-drive"
        baseline.prefix = "before-"
        builds = {"before": baseline, **builds}
    for build in builds.values():
        for path in (build.bin_dir / "drive", build.bin_dir / "drive-web", build.web / "index.html",
                     DRIVE / "dist-admin/index.html", DRIVE / "node_modules/.bin/playwright"):
            if not path.is_file():
                p.error(f"Build or install {path} first")
    links = args.networks or (list(LINKS) if args.full else ["local"])
    if len(set(links)) != len(links):
        p.error("Each network may only be selected once")
    sizes = [] if args.selection_only else [1, 10, 100, 1000] if args.full or args.all_sizes else [1]
    if args.resume:
        if not args.out.is_dir() or (args.out / "transfers.csv").exists():
            p.error("Resume requires an unfinished report directory")
        names = {f"{build.prefix}{mode}-{layout}-{trial}.jsonl" for build in builds.values()
                 for mode, layout, trial in product(MODES, LAYOUTS, range(1, args.trials + 1))}
        names.add(STUDY)
    paths = defaultdict(list)
    with tempfile.TemporaryDirectory(prefix="drive-builds-") as copies:
        for name, build in builds.items():
            snapshot(build, Path(copies) / name)
        study = describe(args, builds, links, sizes)
        if not args.resume:
            args.out.mkdir(parents=True)
        try:
            seed = study_seed(args.out, args.resume, study)
        except ValueError as error:
            p.error(str(error))
        if args.resume and any(path.name not in names for path in args.out.iterdir()):
            p.error("Unexpected entries in the report directory")
        for trial in range(1, args.trials + 1):
            with tempfile.TemporaryDirectory(prefix="drive-measure-") as tmp:
                write_inputs(Path(tmp) / "inputs", seed, trial, sizes)
                for layout, mode, name in order(trial, builds):
                    print(f"Trial {trial}  {layout}  {mode}  {name}", flush=True)
                    paths[name].append(run(builds[name], Path(tmp), mode, layout, trial, links, sizes))
    workloads = [24 * 64_000] + [n * 1_000_000 for n in sizes]
    # Validate every series before publishing either CSV.
    with tempfile.TemporaryDirectory(dir=args.out) as results:
        for name in builds:
            export(paths[name], Path(results) / f"{name}.csv", links, workloads, args.trials,
                   args.selection_only)
        for name in builds:
            output = args.out / f"{name}.csv"
            os.link(Path(results) / output.name, output)
            print(output)


if __name__ == "__main__":
    main()
