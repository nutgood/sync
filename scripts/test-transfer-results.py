#!/usr/bin/env python3
"""Exercise the transfer CSV exporter with synthetic rows and interrupted trials."""
import csv
import io
from itertools import product
import json
from pathlib import Path
import runpy
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest

RECORD = Path(__file__).resolve().parents[1] / "drive/demo/performance/record.py"
LINKS = runpy.run_path(str(RECORD))["LINKS"]


def samples(group):
    sizes = (0,) if group else (1, 10, 100, 1000)
    for net, mb, trial in product(LINKS, sizes, range(1, 4)):
        up, down, rtt = LINKS[net]
        length = mb * 1_000_000 if mb else 24 * 64_000
        row = dict(network=net, trial=trial, backend="postgres-nfs", deployment="split",
                   profile="disk", up=up, down=down, rtt=rtt, sent=length, received=length,
                   localMs=50, uploadMs=125 + trial, downloadMs=80 + trial)
        if group:
            row.update(count=24, size=64_000)
        else:
            row.update(mb=mb, feedbackMs=3, sentAtLocal=20_000)
        yield row


class TransferResults(unittest.TestCase):
    def export(self, group, mutate=None):
        with TemporaryDirectory() as tmp:
            before = Path(tmp) / "before.jsonl"
            after = Path(tmp) / "after.jsonl"
            rows = list(samples(group))
            before.write_text("".join(json.dumps(r) + "\n" for r in rows))
            for row in rows:
                row["downloadMs"] -= 10
            if mutate:
                mutate(rows)
            after.write_text("".join(json.dumps(r) + "\n" for r in rows))
            study = "split-selections" if group else "split-transfers"
            return subprocess.run(
                [sys.executable, RECORD, study, after, "--before", before], text=True, capture_output=True
            )

    def test_two_editions(self):
        for group in (True, False):
            result = self.export(group)
            self.assertEqual(result.returncode, 0, result.stderr)
            rows = list(csv.DictReader(io.StringIO(result.stdout)))
            self.assertEqual(len(rows), 30 if group else 120)
            self.assertEqual({r["build"] for r in rows}, {"before", "after"})
            for row in rows:
                base = 80 if row["build"] == "before" else 70
                self.assertEqual(int(row["download_ms"]), base + int(row["trial"]))
                self.assertEqual("file_count" in row, group)
                self.assertEqual("feedback_ms" in row, not group)

    def test_reject_incomplete_or_mixed_runs_before_writing_a_header(self):
        for group, mutation in [
            (False, lambda rs: rs.pop()),
            (True, lambda rs: rs.append(rs[-1])),
            (True, lambda rs: rs[-1].update(count=23)),
            (False, lambda rs: rs[-1].update(deployment="combined")),
            (False, lambda rs: rs[-1].update(backend="postgres-s3")),
            (True, lambda rs: rs[-1].update(profile="temporary")),
            (False, lambda rs: rs[-1].update(received=1)),
            (True, lambda rs: rs[-1].update(localMs=500)),
        ]:
            with self.subTest(group=group, line=mutation.__code__.co_firstlineno):
                result = self.export(group, mutation)
                self.assertNotEqual(result.returncode, 0)
                self.assertEqual(result.stdout, "")


class WriteResults(unittest.TestCase):
    def export(self, study, after, before=None, repeat=None):
        with TemporaryDirectory() as tmp:
            args = [sys.executable, RECORD, study]
            for edition, data in (("after", after), ("before", before), ("repeat", repeat)):
                if data is None:
                    continue
                path = Path(tmp) / (edition + ".jsonl")
                path.write_text("".join(json.dumps(r) + "\n" for r in data))
                if edition != "after":
                    args.append("--" + edition)
                args.append(path)
            return subprocess.run(args, text=True, capture_output=True)

    def rejected(self, *args):
        result = self.export(*args)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(result.stdout, "")

    def test_browser_counts_and_sample_privacy(self):
        data = [dict(profile=profile, name=name, trial=i, elapsed=10, server="postgres (PostgreSQL) 19.0",
                     api=1, preflights=0, transactions=2, writers=2, statements=32, requests=["private path"])
                for profile, name, i in product(("local", "home", "remote"),
                                                 ("drive", "drive-8", "counter", "put-1", "put-8"), range(5))]
        result = self.export("small-writes", data, data)
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotIn("private path", result.stdout)
        self.assertEqual(len(list(csv.DictReader(io.StringIO(result.stdout)))), 150)
        self.rejected("small-writes", data[:-1], data)
        self.rejected("small-writes", data + data[:1], data)
        self.rejected("small-writes", data, [dict(data[0], api=2)] + data[1:])

    def test_load_uses_deltas_and_rejects_mixed_configurations(self):
        data = []
        for pool, work, trial in product((12, 64), ("inline", "commit-inline", "append", "commit-append"), (1, 2, 3)):
            before = dict(capacity=pool, checkouts=44, commits=24, failures=1, timeouts=0, retries=2)
            after = dict(before, checkouts=68, commits=48, retries=4)
            data.append(dict(backend="postgres", replicas=1, clients=96, pool_per_replica=pool, trial=trial,
                             data_bytes_per_op=512 if work.endswith("inline") else 0, chunks_per_file=0,
                             work=work, seconds=12, n=12, ops_per_sec=1, median_ms=1, p95_ms=2, p99_ms=3,
                             concurrent=None, requested_partitions=None, database=dict(before=[before], after=[after])))
        result = self.export("write-load", data)
        self.assertEqual(result.returncode, 0, result.stderr)
        rows = list(csv.DictReader(io.StringIO(result.stdout)))
        self.assertEqual(len(rows), 24)
        self.assertEqual({r["checkouts"] for r in rows}, {"24"})
        self.assertEqual({r["retries"] for r in rows}, {"2"})
        self.rejected("write-load", data[:-1])
        self.rejected("write-load", [dict(data[0], clients=8)] + data[1:])
        self.rejected("write-load", [dict(data[0], n=13)] + data[1:])
        extra = [dict(r, seconds=60, ops_per_sec=0.2) if r["work"].endswith("inline") else r
                 for r in reversed(data) if r["pool_per_replica"] == 64]
        result = self.export("write-load", data, repeat=extra)
        self.assertEqual(result.returncode, 0, result.stderr)
        rows = list(csv.DictReader(io.StringIO(result.stdout)))
        self.assertEqual(len(rows), 36)
        self.assertEqual({r["scenario"] for r in rows}, {"paired", "reversed", "minute"})
        self.rejected("write-load", data, None, extra[:-1])
        self.rejected("write-load", data, None, extra[::-1])
        self.rejected("write-load", data, None, data[-12:][::-1])


if __name__ == "__main__":
    unittest.main()
