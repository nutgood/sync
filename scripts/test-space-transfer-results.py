#!/usr/bin/env python3
"""Guard the comparison against missing trials, mixed link settings and incomplete copies."""
import csv
import json
from pathlib import Path
import runpy
import tempfile
import unittest
import zlib


bench = runpy.run_path(str(Path(__file__).with_name("benchmark-space-storage.py")))


def fixture(layout="native", mode="plaintext"):
    row = dict(
        network="home", up=50, down=250, rtt=40, trial=1,
        backend="sqlite-files", deployment="split", profile="disk",
        layout=layout, confidentiality=mode, mb=10, objectBytes=10_500_000,
        sent=10_600_000, received=10_600_000, publicBytes=0, feedbackMs=7,
        uploadMs=2000, downloadMs=500, localMs=120,
    )
    if layout == "native":
        row.update(publishedMs=2200, publicBytes=10_000_000 if mode == "plaintext" else 10_600_000)
    return row


class StorageMeasurements(unittest.TestCase):
    def test_published_trials_round_trip_through_exporter(self):
        root = Path(__file__).resolve().parents[1] / "docs/impl/benchmarks"
        all_sizes = (1_536_000, 1_000_000, 10_000_000, 100_000_000, 1_000_000_000)
        for name, trials in [
            ("transfers", 3), ("baseline", 1), ("paired", 6), ("paired-before", 6),
            ("zip", 6), ("zip-before", 6),
        ]:
            with self.subTest(name=name), tempfile.TemporaryDirectory() as tmp:
                original = root / f"space-{name}.csv"
                data = Path(tmp) / "measured.jsonl"
                report = Path(tmp) / "report.csv"
                selection = name.startswith("zip")
                with original.open() as f, data.open("x") as out:
                    for row in csv.DictReader(f):
                        record = {k: v if k in ("layout", "confidentiality", "network") else int(v)
                                  for k, v in row.items() if v and k not in ("peerMBps", "saveMBps", "storageRatio")}
                        record.update(backend="sqlite-files", deployment="split", profile="disk")
                        size = record.pop("bytes")
                        if record["count"] == 1:
                            record.pop("count")
                            record["mb"] = size // 1_000_000
                        else:
                            record["size"] = size // record["count"]
                        print(json.dumps(record), file=out)
                links = ("local",) if name.startswith("paired") else bench["LINKS"]
                sizes = all_sizes[:1] if selection else all_sizes
                bench["export"]([data], report, links, sizes, trials, selection)
                self.assertEqual(report.read_bytes(), original.read_bytes())

    def test_use_decimal_units_and_include_both_copies(self):
        r = bench["sample"](fixture())
        self.assertEqual((r["bytes"], r["count"]), (10_000_000, 1))
        self.assertEqual((r["peerMBps"], r["saveMBps"]), (5.0, 20.0))
        self.assertEqual(r["storageRatio"], 2.05)
        self.assertEqual(bench["sample"](fixture(mode="e2ee"))["storageRatio"], 2.11)
        self.assertEqual(bench["sample"](fixture("managed"))["storageRatio"], 1.05)

    def test_file_group_is_one_verified_selection(self):
        group = fixture("managed")
        for key in ["mb", "feedbackMs"]:
            del group[key]
        r = bench["sample"](dict(group, count=24, size=64_000))
        self.assertEqual((r["bytes"], r["count"], r["feedbackMs"]), (1_536_000, 24, None))
        with self.assertRaises(ValueError):
            bench["sample"](dict(group, count=23, size=64_000))

    def test_comparison_pairs_and_balances_build_order(self):
        def order(t):
            return list(bench["order"](t, ("before", "after")))

        self.assertEqual(len(order(1)), 8)
        self.assertEqual(order(1), order(2)[::-1])
        for a, b in zip(order(1)[::2], order(1)[1::2]):
            self.assertEqual(a[:2], b[:2])
            self.assertEqual((a[2], b[2]), ("before", "after"))

    def test_selection_only_requires_http_observations_for_every_case(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "cases.jsonl"
            output = Path(tmp) / "selection.csv"
            rows = [fixture(layout, mode) for layout in bench["LAYOUTS"] for mode in bench["MODES"]]
            for row in rows:
                del row["mb"], row["feedbackMs"]
                row.update(count=24, size=64_000, singleReads=2, groupedReads=4)
                if row["layout"] == "native" and row["confidentiality"] == "plaintext":
                    row["publicBytes"] = 1_536_000

            def export(counts):
                path.write_text("\n".join(json.dumps(row | counts) for row in rows))
                bench["export"]([path], output, ["home"], [1_536_000], 1, selection_only=True)

            for bad in [dict(singleReads=-1), dict(groupedReads=None), dict(groupedReads=True),
                        dict(singleReads=0, groupedReads=0)]:
                with self.assertRaises(ValueError):
                    export(bad)
                self.assertFalse(output.exists())
            export(dict(singleReads=48, groupedReads=0))
            with output.open() as stream:
                observed = [(r["singleReads"], r["groupedReads"]) for r in csv.DictReader(stream)]
            self.assertEqual(observed, [("48", "0")] * 4)

    def test_resume_only_requests_missing_cells(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "rows"
            args = (path, "plaintext", "native", 1, ("home", "mobile"), (10, 1000))
            plan = bench["pending"]
            self.assertEqual(plan(*args), {(0, 10, 1000): ["home", "mobile"]})
            row = json.dumps(fixture()) + "\n"
            path.write_text(row)
            self.assertEqual(plan(*args), {(0, 1000): ["home"], (0, 10, 1000): ["mobile"]})
            for invalid in (row + row, row.rstrip(), json.dumps(fixture("managed")) + "\n"):
                path.write_text(invalid)
                with self.assertRaises(ValueError):
                    plan(*args)
            path.unlink()
            path.symlink_to(Path(tmp) / "unrelated")
            with self.assertRaises(ValueError):
                plan(*args)

    def test_resumed_trials_recreate_the_same_inputs(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            seed = bench["study_seed"](root, False)
            self.assertEqual(bench["study_seed"](root, True), seed)

            def contents(name, seed, trial):
                names = bench["write_inputs"](root / name, seed, trial, [1])
                files = {p.name: p.read_bytes() for p in (root / name).iterdir()}
                self.assertEqual(names, files.keys())
                return files

            first = contents("first", seed, 2)
            self.assertEqual(first, contents("resumed", seed, 2))
            # Names the browser tests look for. They would fill in a missing file.
            self.assertEqual(first.keys(), {"bench-1-2.bin", *(f"selection-2-{i}.bin" for i in range(24))})
            self.assertEqual({len(data) for data in first.values()}, {64_000, 1_000_000})
            self.assertEqual(len(set(first.values())), 25)
            self.assertGreater(len(zlib.compress(first["bench-1-2.bin"])), 1_000_000)
            self.assertFalse(set(first.values()) & set(contents("other", seed, 3).values()))
            self.assertFalse(set(first.values()) & set(contents("study", "other", 2).values()))

    def test_resume_needs_the_input_seed(self):
        with tempfile.TemporaryDirectory() as tmp, self.assertRaises(ValueError):
            bench["study_seed"](Path(tmp), True)

    def test_incomplete_or_incomparable(self):
        for changes in [
            dict(received=9_999_999), dict(objectBytes=100), dict(publishedMs=None),
            dict(publicBytes=10_000_001), dict(confidentiality="e2ee"), dict(count=24),
            dict(layout="managed"), dict(up=1000), dict(profile="memory"), dict(trial=True),
            dict(uploadMs=0), dict(localMs=2500), dict(feedbackMs=-1), dict(sent=float("inf")),
            dict(downloadMs=float("nan")), dict(deployment="combined"), dict(mb=2),
        ]:
            with self.subTest(changes=changes), self.assertRaises(ValueError):
                bench["sample"](fixture() | changes)

    def test_require_each_mode_layout_and_trial_exactly_once(self):
        with tempfile.TemporaryDirectory() as tmp:
            path = Path(tmp) / "raw.jsonl"
            csv_path = Path(tmp) / "transfers.csv"
            rows = [json.dumps(fixture(layout, mode)) for mode in bench["MODES"] for layout in bench["LAYOUTS"]]

            def export(lines, trials=1):
                path.write_text("\n".join(lines))
                bench["export"]([path], csv_path, ["home"], [10_000_000], trials)

            for lines, trials in [(rows[:-1], 1), (rows + rows, 1), (rows, 2)]:
                with self.assertRaises(ValueError):
                    export(lines, trials)
                self.assertFalse(csv_path.exists())
            export(rows)
            with csv_path.open() as result:
                self.assertEqual(len(list(csv.DictReader(result))), 4)
            with self.assertRaises(FileExistsError):
                export(rows)


if __name__ == "__main__":
    unittest.main()
