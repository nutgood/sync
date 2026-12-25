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


if __name__ == "__main__":
    unittest.main()
