#!/usr/bin/env python3
"""Check benchmark exports and the shared test runners without starting servers."""
import csv
from contextlib import ExitStack
import json
import os
from pathlib import Path
import runpy
import subprocess
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from io import StringIO
from unittest.mock import patch

import drill_support


bench = runpy.run_path(str(Path(__file__).with_name("benchmark-references.py")))


def sample(mode, phase):
    return dict(
        albums=10, mode=mode, phase=phase, rttMs=150 if phase in bench["REMOTE"] else 0,
        elapsedMs=12.2, requests=15, referenceRequests=13, sent=521, received=11_870,
        commits=0, deliveries=0, detail={},
    )


class ReferenceResults(unittest.TestCase):
    def test_store_runner_passes_only_the_selected_profile_to_the_fixture(self):
        run = runpy.run_path(str(Path(__file__).with_name("test-references.py")))["run"]
        fixture = {"e2e_binary": lambda _: "e2e", "cases": lambda *_: ["references::sample"]}
        for inherited, flags, expected in [
            ({}, [], "e2ee"),
            ({"FSYNC_TEST_PROFILE": "plaintext"}, [], "plaintext"),
            ({"FSYNC_TEST_PROFILE": "e2ee"}, ["--profile", "plaintext"], "plaintext"),
        ]:
            with self.subTest(flags=flags, inherited=inherited), tempfile.TemporaryDirectory() as tmp:
                report = Path(tmp) / "results.csv"
                args = ["test-references.py", "--sqlite-only", "--report", str(report), *flags]
                env = dict(inherited, FSYNC_TEST_DATABASE_URL_FILE="unused")
                with (patch.dict(os.environ, env, clear=True), patch.object(sys, "argv", args),
                      patch.dict(run.__globals__, fixture), patch("subprocess.run") as child,
                      redirect_stdout(StringIO())):
                    child.return_value.returncode = 0
                    child.return_value.stdout = "1 passed;"
                    run()
                    self.assertEqual(child.call_args.kwargs["env"], {"FSYNC_TEST_PROFILE": expected})
                with report.open() as f:
                    row, = csv.DictReader(f)
                    self.assertEqual(row["default_profile"], expected)

    def test_recorded_stores(self):
        # Every database ran the same disk suite and both media cases on S3.
        # A repeated case must not count as a successful additional test.
        data = Path(__file__).resolve().parents[1] / "docs/impl/benchmarks"
        with (data / "reference-conformance.csv").open() as source:
            cases = list(csv.DictReader(source))
        observed = set()
        for r in cases:
            key = r["metadata"], r["medium"], r["case"]
            self.assertNotIn(key, observed)
            self.assertEqual(r["passed"], "1", key)
            self.assertGreater(float(r["seconds"]), 0, key)
            observed.add(key)
        disk = {name for store, medium, name in observed if medium == "disk"}
        media = {"references::encrypted_file_across_paths", "references::readable_file_across_paths"}
        self.assertTrue(media <= disk)
        self.assertEqual(len(disk), 65)
        expected = {(db, medium, name)
                    for db in ("sqlite", "postgres", "foundationdb")
                    for medium, suite in (("disk", disk), ("s3", media))
                    for name in suite}
        self.assertEqual(observed, expected)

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

    def test_every_size_starts_equally_often_with_each_build(self):
        collect = bench["collect"]
        for albums in ([1], [1, 10], [1, 10, 100], [1, 10, 100, 1000]):
            trials, starts = [], {}

            def record(binary, path, sizes, delay):
                trials.append((binary, sizes))

            with (self.subTest(albums=albums), patch.dict(collect.__globals__, {"measure": record}),
                  redirect_stdout(StringIO())):
                collect(Path("runs"), "new", "old", 2 * len(albums), albums, 150)
                for (first, sizes), (second, same) in zip(trials[::2], trials[1::2]):
                    self.assertEqual(({first, second}, sizes), ({"new", "old"}, same))
                    key = first, sizes[0]
                    starts[key] = starts.get(key, 0) + 1
                self.assertEqual(starts, {(build, n): 1 for build in ("new", "old") for n in albums})

    def test_unbalanced_trial_count_is_refused(self):
        with tempfile.TemporaryDirectory() as tmp:
            builds = [Path(tmp) / name for name in ("old", "new")]
            for build in builds:
                build.touch(mode=0o700)
            out = Path(tmp) / "out"
            args = ["benchmark-references.py", str(out), "--trials", "4",
                    "--baseline-binary", str(builds[0]), "--binary", str(builds[1])]
            errors = StringIO()
            with (patch.object(sys, "argv", args), patch.object(sys, "stderr", errors),
                  self.assertRaises(SystemExit)):
                bench["main"]()
            self.assertIn("multiple of 8 paired trials", errors.getvalue())
            self.assertFalse(out.exists())

    def test_exact_runs_need_one_passing_test(self):
        for code, output, expected in [
            (0, "test result: ok. 1 passed; 0 failed;", True),
            (0, "test result: ok. 0 passed; 0 failed;", False),
            (1, "test result: FAILED. 1 passed; 1 failed;", False),
        ]:
            with (self.subTest(output=output), patch("subprocess.run") as child,
                  redirect_stdout(StringIO())):
                child.return_value = subprocess.CompletedProcess([], code, output)
                self.assertEqual(drill_support.run_exact("e2e", "storage::case", env={}), expected)

    def test_stalled_test_reports_the_case(self):
        with tempfile.TemporaryDirectory() as tmp, redirect_stdout(StringIO()) as log:
            binary = Path(tmp) / "test"
            binary.write_text("#!/bin/sh\necho 'opening store'\nexec sleep 10\n")
            binary.chmod(0o700)
            self.assertFalse(drill_support.run_exact(
                binary, "storage::stalled", env=dict(os.environ), timeout=0.2,
            ))
            self.assertIn("opening store", log.getvalue())
            self.assertIn("storage::stalled timed out", log.getvalue())

    def test_failed_container_start_is_cleaned_up(self):
        for failing in ("run", "port"):
            calls = []

            def docker(*args, check=True, quiet=False):
                calls.append((args, check))
                if args[0] == failing:
                    raise subprocess.CalledProcessError(125, "docker")
                return "node"

            with (self.subTest(failing=failing), patch.object(drill_support, "docker", docker),
                  self.assertRaises(subprocess.CalledProcessError), ExitStack() as cleanup):
                network, container = drill_support.containers(Path("tmp"), cleanup)
                container("db", 5432, "db.env", "image")
            # The container goes first, or Docker refuses to remove its network.
            self.assertEqual(calls[-2:], [
                (("rm", "--force", "--volumes", network + "-db"), False),
                (("network", "rm", network), True),
            ])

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

    def test_receipt_recovery_and_cleanup_work(self):
        data = Path(__file__).resolve().parents[1] / "docs/impl/benchmarks"

        def shared(name):
            with (data / name).open() as source:
                return {(r["trial"], r["albums"], r["phase"]): r
                        for r in csv.DictReader(source) if r["mode"] == "shared"}

        before = shared("reference-reader-before.csv")
        after = shared("reference-reader.csv")
        self.assertEqual(before.keys(), after.keys())
        for key, first in before.items():
            second = after[key]
            phase = key[2]
            if phase == "reconnect":
                self.assertEqual(first["pagesAfterRestart"], second["pagesAfterRestart"], key)
                self.assertEqual(int(first["requests"]), int(second["requests"]) + 1, key)
            if phase == "cleanup":
                for field in ("before", "processed", "after"):
                    self.assertEqual(first[field], second[field], key)
                self.assertLess(int(second["pages"]), int(first["pages"]), key)
                self.assertLessEqual(int(second["processed"]), 128 * int(second["pages"]), key)

    def test_recorded_data(self):
        # Also check that the report can be regenerated from the public
        # numeric rows without any additional, unpublished measurements.
        data = Path(__file__).resolve().parents[1] / "docs/impl/benchmarks"
        for filename in ("reference-baseline", "references", "reference-reader-before",
                         "reference-reader", "reference-small-before", "reference-small"):
            small = filename.startswith("reference-small")
            trials = 12 if small else 8
            albums = [1, 10, 100] if small else [1, 10, 100, 1000]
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
                bench["export"](paths, export, albums, 150)
                self.assertEqual(export.read_bytes(), (data / (filename + ".csv")).read_bytes())


if __name__ == "__main__":
    unittest.main()
