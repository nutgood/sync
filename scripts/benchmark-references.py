#!/usr/bin/env python3
"""Measure one object in overlapping collections using disposable SQLite stores.

Each trial runs the real signed SDK and server test. Use --from-jsonl to
validate saved trial files and export them without rebuilding. A successful
run covers all three modes, including the private SQLite control.
"""

import argparse
import csv
import filecmp
import itertools
import json
import math
import os
from pathlib import Path
import subprocess
import sys
import tempfile

from drill_support import ROOT, e2e_binary

PHASES = {
    "private": ("import", "edit", "trash"),
    "index": ("import", "edit", "trash", "cleanup"),
    "shared": ("import", "checkpoint", "snapshot", "reconnect", "rotate",
               "rotateRead", "edit", "editRead", "editRemote", "editRemoteRead",
               "trash", "trashRead", "cleanup"),
}
REMOTE = {"reconnect", "editRemote", "editRemoteRead"}
TIME = {"elapsedMs", "localMs"}
BASE = ("albums", "mode", "phase", "rttMs", "elapsedMs", "requests", "referenceRequests",
        "sent", "received", "commits", "deliveries")
DETAIL = ("localMs", "signedRows", "objects", "paths", "pages", "lostAcknowledgements",
          "pagesAfterRestart", "before", "processed", "after")
TEST = "references::scale::overlapping_albums"


def validate(raw, delay):
    row = dict(raw)
    detail = row.pop("detail")
    if row.keys() != set(BASE) or not isinstance(detail, dict) or set(detail) - set(DETAIL):
        raise ValueError("Unexpected benchmark fields")
    row.update(detail)
    for key, value in row.items():
        if key in ("mode", "phase"):
            continue
        if key in TIME:
            if type(value) not in (float, int) or not math.isfinite(value) or value <= 0:
                raise ValueError(f"Invalid timing {key}")
        elif type(value) is not int or value < 0:
            raise ValueError(f"Invalid count {key}")
    n, mode, phase = row["albums"], row["mode"], row["phase"]
    if phase not in PHASES.get(mode, ()) or row["rttMs"] != (delay if phase in REMOTE else 0):
        raise ValueError("Unexpected workload or network")
    required = set()
    if phase in ("import", "rotate", "edit", "editRemote") or (phase == "trash" and mode != "private"):
        required.add("localMs")
    if phase == "import" and mode != "private":
        required.add("signedRows")
    if phase in ("snapshot", "rotateRead", "editRead", "editRemoteRead"):
        required.update(("objects", "pages", "paths"))
    if phase == "reconnect":
        required.update(("lostAcknowledgements", "pagesAfterRestart"))
    if phase == "trash" and mode != "private":
        required.add("before")
    if phase == "trashRead":
        required.add("pages")
    if phase == "cleanup":
        required.update(("before", "after", "pages", "processed"))
    if required != detail.keys():
        raise ValueError(f"Incomplete or mixed measurements for {mode} / {phase}")
    if (row["requests"] < row["referenceRequests"]
            or row["referenceRequests"] < row["deliveries"] + row["commits"]):
        raise ValueError("Inconsistent request counts")
    if phase == "import" and mode != "private" and row["signedRows"] != 2 * n + 1:
        raise ValueError("Expected one asset, one signed album and one link per collection")
    if phase == "snapshot" and (row["objects"] != 1 or row["paths"] != n or row["pages"] < 1):
        raise ValueError("Incomplete initial snapshot")
    if phase == "reconnect" and row["lostAcknowledgements"] != 1:
        raise ValueError("Missing interrupted acknowledgement")
    if phase == "cleanup" and (row["after"] or row["processed"] < n):
        raise ValueError("Incomplete reclamation")
    return row


def export(paths, target, albums, delay):
    by_key = {}
    for trial, path in enumerate(paths, 1):
        for line in path.read_text().splitlines():
            row = validate(json.loads(line), delay)
            key = row["mode"], row["albums"], row["phase"], trial
            if key in by_key:
                raise ValueError(f"Duplicate sample {key}")
            by_key[key] = dict(trial=trial, **row)
    keys = [(mode, n, step, t) for mode, steps in PHASES.items()
            for n, step, t in itertools.product(albums, steps, range(1, len(paths) + 1))]
    if not keys or set(keys) != by_key.keys():
        raise ValueError(f"Missing or unexpected samples {set(keys) ^ by_key.keys()}")
    with target.open("x", newline="") as f:
        w = csv.DictWriter(f, ("trial", *BASE, *DETAIL), lineterminator="\n")
        w.writeheader()
        w.writerows(by_key[key] for key in keys)


def measure(executable, path, albums, delay):
    env = {k: v for k, v in os.environ.items() if not k.startswith(("DRIVE_", "FSYNC_", "AWS_"))}
    env.update(FSYNC_REF_ALBUMS=",".join(map(str, albums)), FSYNC_REF_RTT_MS=str(delay))
    result = subprocess.run(
        [executable, TEST, "--exact", "--ignored", "--nocapture"],
        text=True, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, env=env,
    )
    if result.returncode:
        print(result.stdout, file=sys.stderr)
        result.check_returncode()
    with path.open("x") as output:
        for line in result.stdout.splitlines():
            if line.startswith("REFERENCE "):
                print(line.removeprefix("REFERENCE "), file=output)


INDEX_TEST = "domain::references::workload::hot_collection_and_object"
INDEX_FIELDS = ("phase", "n", "elapsedMs", "table", "writerMs", "signedBytes", "bytes",
                "pages", "events", "signedMs", "medianUs", "p95Us")


def measure_index(path):
    env = {k: v for k, v in os.environ.items() if not k.startswith(("DRIVE_", "FSYNC_", "AWS_"))}
    env.update(FSYNC_REF_INDEX_ALBUMS="1000", FSYNC_REF_INDEX_OBJECTS="2000",
               FSYNC_REF_INDEX_HOT="50000", FSYNC_REF_INDEX_WORKERS="9")
    print("Building the 2.1 million link index", flush=True)
    with path.open("x") as out, subprocess.Popen(
        ["cargo", "test", "--locked", "-p", "fsync-server", "--lib", INDEX_TEST,
         "--", "--ignored", "--exact", "--nocapture"],
        cwd=ROOT, env=env, text=True, stderr=subprocess.STDOUT, stdout=subprocess.PIPE,
    ) as proc:
        for line in proc.stdout:
            print(line, end="", flush=True)
            if line.startswith("REFINDEX "):
                out.write(line.removeprefix("REFINDEX "))
        if proc.wait():
            raise subprocess.CalledProcessError(proc.returncode, proc.args)


def export_index(path, target):
    # The final successful lookup is a distinct, unaffected object. A
    # zero-sized reverse scan is valid only after the cleanup loop.
    stages = [("endpoints", 103004), ("links", 2100000), ("reopen", 2100000),
              ("album", 2000), ("object", 1000), ("hotAlbum", 50000), ("hotObject", 50000),
              ("countAlbum", 50000),
              ("accessible", 1024), ("trash", 50000), ("blocked", 1024), ("backlog", 50000),
              ("cleanup", 50000), ("reclaimed", 0), ("otherIndex", 0), ("accessible", 1)]
    # The writer reports every 100,000th row at the next 128-row batch
    # boundary. The report uses each interval, so a missing sample changes
    # the shape of the graph even if the final row count is correct.
    expected = []
    for phase, n in stages:
        if phase in ("endpoints", "links"):
            for milestone in range(100000, n + 1, 100000):
                expected.append(("progress", min(n, (milestone + 127) // 128 * 128), phase))
        expected.append((phase, n, None))
    fields = {
        "progress": {"writerMs", "table"},
        "endpoints": {"writerMs", "signedBytes"},
        "links": {"writerMs", "signedBytes"},
        "reopen": {"bytes"},
        "accessible": {"medianUs", "p95Us"},
        "blocked": {"medianUs", "p95Us"},
        "trash": {"signedMs", "events", "bytes"},
    }
    rows, observed = [], []
    for line in path.read_text().splitlines():
        raw = json.loads(line)
        detail = raw.pop("detail")
        if (set(raw) != {"phase", "n", "elapsedMs"}
                or set(detail) != fields.get(raw["phase"], {"pages"})):
            raise ValueError("Unexpected index measurement")
        row = {**raw, **detail}
        for name, value in row.items():
            if name in ("phase", "table"):
                continue
            if name.endswith(("Ms", "Us")):
                if type(value) not in (float, int) or not math.isfinite(value) or value < 0:
                    raise ValueError("Invalid index timing")
            elif type(value) is not int or value < 0:
                raise ValueError("Invalid index count")
        phase, n = row["phase"], row["n"]
        observed.append((phase, n, row.get("table")))
        if "pages" in row:
            pages = (n + 2047) // 2048 if phase == "countAlbum" else n // 128 + 1
            if row["pages"] != pages:
                raise ValueError("Unexpected number of index pages")
        if phase == "trash" and row["events"] != 1:
            raise ValueError("Expected one signed tombstone")
        rows.append(row)
    if observed != expected:
        raise ValueError("Incomplete or different index workload")
    with target.open("x", newline="") as f:
        w = csv.DictWriter(f, INDEX_FIELDS, lineterminator="\n")
        w.writeheader()
        w.writerows(rows)


def baseline_first(trial, sizes):
    """Alternate the builds. With an even number of sizes, also swap them after
    each full rotation, or a size would always start with the same build."""
    turn = trial - 1
    return (turn + (0 if sizes % 2 else turn // sizes)) % 2 == 0


def collect(out, binary, baseline, trials, albums, delay):
    current, previous = [], []
    for trial in range(1, trials + 1):
        jobs = [("trial", binary, current)]
        if baseline:
            jobs.append(("baseline", baseline, previous))
            if baseline_first(trial, len(albums)):
                jobs.reverse()
        # The process warms up during its first size. Rotate the sizes and
        # give both builds of a pair the same order.
        offset = (trial - 1) % len(albums)
        sizes = albums[offset:] + albums[:offset]
        for name, executable, series in jobs:
            path = out / f"{name}-{trial}.jsonl"
            print(f"Trial {trial} of {trials} · {name}", flush=True)
            measure(executable, path, sizes, delay)
            series.append(path)
    return current, previous


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("out", type=Path)
    parser.add_argument("--albums", nargs="+", type=int, default=[1, 10, 100, 1000])
    parser.add_argument("--rtt-ms", type=int, default=150)
    source = parser.add_mutually_exclusive_group()
    source.add_argument("--trials", type=int, default=1)
    source.add_argument("--from-jsonl", nargs="+", type=Path)
    parser.add_argument("--binary", type=Path, help="Use an already built e2e test executable")
    parser.add_argument("--baseline-binary", type=Path,
                        help="Interleave a second build, balancing which one goes first for each size")
    index = parser.add_mutually_exclusive_group()
    index.add_argument("--index", action="store_true",
                       help="Also run the 2.1 million link index study (allow 20 GB of temporary disk)")
    index.add_argument("--index-from-jsonl", type=Path, help="Include a previously recorded index run")
    args = parser.parse_args()
    if len(args.albums) != len(set(args.albums)) or not all(1 <= n <= 10000 for n in args.albums):
        parser.error("Choose distinct album sizes between 1 and 10000")
    if args.trials < 1 or args.rtt_ms < 0:
        parser.error("Use a positive trial count and a nonnegative delay")
    if args.from_jsonl and (args.binary or args.baseline_binary):
        parser.error("Choose either saved trials or live measurements")
    if args.baseline_binary and args.trials % (2 * len(args.albums)):
        parser.error(f"Use a multiple of {2 * len(args.albums)} paired trials to balance "
                     f"{len(args.albums)} sizes and both builds")
    for binary in (args.binary, args.baseline_binary):
        if binary and (not binary.is_file() or not os.access(binary, os.X_OK)):
            parser.error(f"Not an executable file: {binary}")
    args.out.mkdir(parents=True)
    paths, baseline = args.from_jsonl, []
    if not paths:
        binary = args.binary.resolve() if args.binary else Path(e2e_binary(False))
        earlier_build = args.baseline_binary.resolve() if args.baseline_binary else None
        if earlier_build and filecmp.cmp(earlier_build, binary, shallow=False):
            parser.error("The two executables are identical. Use separate Cargo target directories.")
        paths, baseline = collect(
            args.out, binary, earlier_build, args.trials, args.albums, args.rtt_ms,
        )
    index = args.index_from_jsonl
    if args.index:
        index = args.out / "index.jsonl"
        measure_index(index)
    target = args.out / "references.csv"
    with tempfile.TemporaryDirectory(dir=args.out) as temp:
        data = Path(temp) / "data.csv"
        export(paths, data, args.albums, args.rtt_ms)
        if baseline:
            earlier = Path(temp) / "reference-baseline.csv"
            export(baseline, earlier, args.albums, args.rtt_ms)
        if index:
            index_data = Path(temp) / "index.csv"
            export_index(index, index_data)
            os.link(index_data, args.out / "index.csv")
        if baseline:
            os.link(earlier, args.out / earlier.name)
        os.link(data, target)
    print(target)


if __name__ == "__main__":
    main()
