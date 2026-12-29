#!/usr/bin/env python3
"""Guard the comparison against missing trials, mixed link settings and incomplete copies."""
import contextlib
import csv
import io
import json
import os
from pathlib import Path
import runpy
import sys
import tempfile
import unittest
from unittest import mock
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
            study = {"trials": 2, "current drive": "ab"}
            seed = bench["study_seed"](root, False, study)
            self.assertEqual(bench["study_seed"](root, True, study), seed)
            with self.assertRaises(FileExistsError):
                bench["study_seed"](root, False, study)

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

    def test_resume_needs_a_recorded_study(self):
        with tempfile.TemporaryDirectory() as tmp:
            # Earlier versions saved only the seed, which says nothing about the builds.
            (Path(tmp) / "inputs.seed").write_text("ab\n")
            with self.assertRaisesRegex(ValueError, "study.json"):
                bench["study_seed"](Path(tmp), True, {})
            for saved in ("{}", '{"seed": "ab"', '{"seed": "ab", "trials": 1}'):
                (Path(tmp) / "study.json").write_text(saved)
                with self.subTest(saved=saved), self.assertRaises(ValueError):
                    bench["study_seed"](Path(tmp), True, {})

    def study(self, root, *arguments, fail_after=None, version="123.0"):
        """Run the command with fake builds. Each browser run becomes one verified row per case."""
        for name in ("current", "baseline"):
            if not (root / name).exists():
                (root / name / "dist-drive").mkdir(parents=True)
                (root / name / "dist-drive/index.html").write_text(name)
                for binary in ("drive", "drive-web"):
                    (root / name / binary).write_text(name)
        web = root / "drive"
        for path in ("dist-admin/index.html", "node_modules/.bin/playwright"):
            if not (web / path).exists():
                (web / path).parent.mkdir(parents=True)
                (web / path).write_text("")
        calls = []

        def browser(command, check, cwd, env):
            self.assertNotIn("NODE_OPTIONS", env)
            if len(calls) == fail_after:
                raise RuntimeError("interrupted")
            # Never put the inherited environment in a failure message.
            calls.append((Path(env["DRIVE_BIN"]).read_text(), env["DRIVE_BENCH_GENERATE"]))
            # A rebuild during the study must not reach later measurements.
            (root / "current/drive").write_text("rebuilt")
            row = fixture(env["DRIVE_BENCH_LAYOUT"], env["FSYNC_TEST_PROFILE"])
            del row["mb"], row["feedbackMs"]
            row.update(network="local", up=0, down=0, rtt=0, trial=int(env["DRIVE_BENCH_FIRST"]),
                       count=24, size=64_000, singleReads=1, groupedReads=0)
            if row["layout"] == "native" and row["confidentiality"] == "plaintext":
                row["publicBytes"] = 1_536_000
            with open(env["DRIVE_BENCH_REPORT"], "a") as f:
                f.write(json.dumps(row) + "\n")

        scope = bench["main"].__globals__
        command = ["bench", str(root / "out"), "--selection-only", "--bin-dir", str(root / "current"),
                   "--web", str(root / "current/dist-drive"), *map(str, arguments)]
        errors = io.StringIO()
        try:
            with (mock.patch.dict(scope, DRIVE=web, browser_version=lambda: version),
                  mock.patch.dict(os.environ, NODE_OPTIONS="--require=unrelated"),
                  mock.patch.object(sys, "argv", command),
                  mock.patch.object(scope["subprocess"], "run", browser),
                  contextlib.redirect_stdout(io.StringIO()), contextlib.redirect_stderr(errors)):
                bench["main"]()
        except (SystemExit, RuntimeError) as error:
            return calls, errors.getvalue() or str(error)
        finally:
            (root / "current/drive").write_text("current")
        return calls, None

    def test_resume_refuses_another_build_or_other_arguments(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            paired = ("--compare", root / "baseline", "--trials", 2)
            calls, error = self.study(root, *paired, fail_after=3)
            self.assertEqual((len(calls), error), (3, "interrupted"))
            # The browser runs used the copied build and could not create inputs.
            self.assertEqual(set(calls), {("current", "0"), ("baseline", "0")})
            measured = {p.name: p.read_bytes() for p in (root / "out").iterdir()}

            changes = {
                "current/drive": "current drive", "current/drive-web": "current drive-web",
                "current/dist-drive/index.html": "current web", "baseline/drive": "baseline drive",
                "drive/dist-admin/index.html": "admin assets",
            }
            for path, label in changes.items():
                original = (root / path).read_text()
                (root / path).write_text("another build")
                with self.subTest(path=path):
                    calls, error = self.study(root, *paired, "--resume")
                    self.assertEqual(calls, [])
                    self.assertRegex(error, f"Different: {label}$")
                (root / path).write_text(original)
            for arguments, label in [
                (("--compare", root / "baseline", "--trials", 4), "trials"),
                ((*paired, "--networks", "home"), "networks"),
                (("--trials", 2), "baseline drive"),
            ]:
                with self.subTest(label=label):
                    calls, error = self.study(root, *arguments, "--resume")
                    self.assertEqual(calls, [])
                    self.assertIn(label, error)
            changed = self.study(root, *paired, "--resume", version="124.0")
            self.assertEqual(changed[0], [])
            self.assertRegex(changed[1], "Different: browser version$")
            for change in ("tests/ports.ts", "playwright.config.ts", "src/recovery.ts"):
                source = bench["DRIVE"] / change
                self.assertIn(source, bench["HARNESS"])
                replacement = root / source.name
                replacement.write_text("different")
                files = tuple(replacement if p == source else p for p in bench["HARNESS"])
                with mock.patch.dict(bench["main"].__globals__, HARNESS=files):
                    calls, error = self.study(root, *paired, "--resume")
                    self.assertFalse(calls)
                    self.assertRegex(error, "Different: harness$")
            with mock.patch.dict(os.environ, DRIVE_BROWSER_PATH="/other/browser"):
                self.assertRegex(self.study(root, *paired, "--resume")[1], "Different: browser$")
            self.assertEqual({p.name: p.read_bytes() for p in (root / "out").iterdir()}, measured)

            calls, error = self.study(root, *paired, "--resume")
            self.assertEqual((len(calls), error), (13, None))
            self.assertTrue((root / "out/before.csv").is_file() and (root / "out/transfers.csv").is_file())
            self.assertIn("unfinished", self.study(root, *paired, "--resume")[1])

    def test_paired_studies_need_balanced_trials(self):
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            for trials in ([], ["--trials", 3]):
                calls, error = self.study(root, "--compare", root / "baseline", *trials)
                self.assertEqual(calls, [])
                self.assertIn("even number", error)
            self.assertFalse((root / "out").exists())
            # A study of one build has no order to balance.
            calls, error = self.study(root)
            self.assertEqual((len(calls), error), (4, None))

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
