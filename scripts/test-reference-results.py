#!/usr/bin/env python3
"""Check benchmark exports without starting servers."""
import csv
import json
from pathlib import Path
import runpy
import tempfile
import unittest
from contextlib import redirect_stdout
from io import StringIO
from unittest.mock import patch


bench = runpy.run_path(str(Path(__file__).with_name("benchmark-references.py")))


def sample(mode, phase):
    return dict(
        albums=10, mode=mode, phase=phase, rttMs=150 if phase in bench["REMOTE"] else 0,
        elapsedMs=12.2, requests=15, referenceRequests=13, sent=521, received=11_870,
        commits=0, deliveries=0, detail={},
    )


class ReferenceResults(unittest.TestCase):
    def test_counts_and_workload(self):
        row = sample("shared", "import")
        row["detail"] = dict(signedRows=21, localMs=2.0)
        self.assertEqual(bench["validate"](row, 150)["signedRows"], 21)
        for changes in [
            dict(requests=1), dict(commits=13, deliveries=1), dict(rttMs=150),
            dict(sent=-1), dict(received=True), dict(elapsedMs=float("nan")),
            dict(detail=dict(signedRows=20, localMs=1.0)), dict(detail=dict(signedRows=21)),
        ]:
            with self.subTest(changes=changes), self.assertRaises(ValueError):
                bench["validate"]({**row, **changes}, 150)

    def test_incomplete_reader_or_cleanup(self):
        cases = [
            ("snapshot", dict(objects=1, paths=9, pages=2)),
            ("reconnect", dict(lostAcknowledgements=0, pagesAfterRestart=2)),
            ("editRemoteRead", dict(objects=1, paths=1)),
            ("cleanup", dict(before=10, after=1, pages=2, processed=9)),
        ]
        for phase, detail in cases:
            with self.subTest(phase=phase), self.assertRaises(ValueError):
                bench["validate"]({**sample("shared", phase), "detail": detail}, 150)

    def test_duplicate_or_missing_runs_never_export(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            one = root / "one.jsonl"
            target = root / "references.csv"
            for count in (0, 1, 2):
                one.write_text((json.dumps(sample("private", "trash")) + "\n") * count)
                with self.assertRaises(ValueError):
                    bench["export"]([one], target, [10], 150)
                self.assertFalse(target.exists())

    def test_incomplete_index(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            index = root / "index.jsonl"
            index.write_text(json.dumps(dict(phase="links", n=2_100_000, elapsedMs=1, detail={})))
            with self.assertRaises(ValueError):
                bench["export_index"](index, root / "index.csv")

    def test_alternating_build_order(self):
        calls = []

        def record(binary, path, albums, delay):
            self.assertEqual((albums, delay), ([1, 10] if path.stem.endswith("-1") else [10, 1], 150))
            calls.append((binary, path.name))

        collect = bench["collect"]
        with patch.dict(collect.__globals__, {"measure": record}), redirect_stdout(StringIO()):
            paths, baseline = collect(Path("runs"), "new", "old", 2, [1, 10], 150)
        self.assertEqual(calls, [
            ("old", "baseline-1.jsonl"), ("new", "trial-1.jsonl"),
            ("new", "trial-2.jsonl"), ("old", "baseline-2.jsonl"),
        ])
        self.assertEqual([p.name for p in paths], ["trial-1.jsonl", "trial-2.jsonl"])
        self.assertEqual([p.name for p in baseline], ["baseline-1.jsonl", "baseline-2.jsonl"])

    def test_recorded_index(self):
        data = Path(__file__).resolve().parents[1] / "docs/impl/benchmarks/reference-index.csv"
        rows = []
        with data.open() as source:
            for row in csv.DictReader(source):
                base = {k: row.pop(k) for k in ("phase", "n", "elapsedMs")}
                base["n"] = int(base["n"])
                base["elapsedMs"] = json.loads(base["elapsedMs"])
                base["detail"] = {k: v if k == "table" else json.loads(v)
                                  for k, v in row.items() if v}
                rows.append(json.dumps(base))
        with tempfile.TemporaryDirectory() as tmp:
            source = Path(tmp) / "measured.jsonl"
            export = Path(tmp) / "export.csv"
            source.write_text("\n".join(rows))
            bench["export_index"](source, export)
            self.assertEqual(export.read_bytes(), data.read_bytes())
            export.unlink()
            for missing in ("progress", "countAlbum", "blocked", "cleanup", "reclaimed"):
                with self.subTest(missing=missing), self.assertRaises(ValueError):
                    source.write_text("\n".join(r for r in rows if json.loads(r)["phase"] != missing))
                    bench["export_index"](source, export)
                self.assertFalse(export.exists())
            for phase, key in (("countAlbum", "pages"), ("trash", "events"), ("backlog", "pages")):
                values = list(map(json.loads, rows))
                next(r for r in values if r["phase"] == phase)["detail"][key] += 1
                with self.subTest(changed=phase), self.assertRaises(ValueError):
                    source.write_text("\n".join(map(json.dumps, values)))
                    bench["export_index"](source, export)
                self.assertFalse(export.exists())

    def test_recorded_data(self):
        # Also check that the report can be regenerated from the public
        # numeric rows without any additional, unpublished measurements.
        data = Path(__file__).resolve().parents[1] / "docs/impl/benchmarks"
        for filename, trials in (("reference-baseline", 8), ("references", 8)):
            with (data / (filename + ".csv")).open() as source:
                series = [[] for _ in range(trials)]
                for row in csv.DictReader(source):
                    n = int(row.pop("trial"))
                    base = {k: v if k in ("mode", "phase") else json.loads(v)
                            for k, v in row.items() if k in bench["BASE"]}
                    base["detail"] = {k: json.loads(v) for k, v in row.items()
                                      if k in bench["DETAIL"] and v}
                    series[n - 1].append(json.dumps(base))
            with tempfile.TemporaryDirectory() as tmp:
                paths = []
                for i, lines in enumerate(series):
                    path = Path(tmp) / f"trial-{i}.jsonl"
                    path.write_text("\n".join(lines))
                    paths.append(path)
                export = Path(tmp) / "export.csv"
                bench["export"](paths, export, [1, 10, 100, 1000], 150)
                self.assertEqual(export.read_bytes(), (data / (filename + ".csv")).read_bytes())


if __name__ == "__main__":
    unittest.main()
