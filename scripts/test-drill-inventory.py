#!/usr/bin/env python3
"""Check the coverage gate without needing a database or the Rust toolchain."""
import contextlib
import io
import json
import runpy
import subprocess
import tempfile
import unittest
from pathlib import Path
from unittest.mock import patch

from drill_inventory import (
    CLUSTER,
    DATABASE,
    ELSEWHERE,
    FOUNDATION,
    FOUNDATION_ELSEWHERE,
    SHARED,
    select,
)
from drill_support import ROOT, run_exact


def cases(*patterns):
    return {pattern.replace("*", "example") for pattern in patterns}


class Inventory(unittest.TestCase):
    def setUp(self):
        self.default = cases(*DATABASE, *CLUSTER, *ELSEWHERE, *SHARED)
        self.feature = self.default | cases(*FOUNDATION, *FOUNDATION_ELSEWHERE)

    def test_foundation_includes_the_shared_cases_and_skips_the_benchmark(self):
        self.assertNotIn("foundationdb", select(self.default))
        names = select(self.feature, foundationdb=True)["foundationdb"]
        self.assertCountEqual(names, [*cases(*FOUNDATION), *SHARED])

    def test_an_unclaimed_test_or_a_missing_shared_case_fails_the_build(self):
        unknown = "new_target::requires_foundationdb"
        with self.assertRaisesRegex(SystemExit, unknown):
            select(self.feature | {unknown}, foundationdb=True)
        with self.assertRaisesRegex(SystemExit, SHARED[0]):
            select(self.feature - {SHARED[0]}, foundationdb=True)

    def test_manual_finder_benchmark_does_not_hide_other_ignored_cases(self):
        prefix = "drive_desktop::finder::catalog::patch_tests::"
        benchmark = prefix + "benchmark_finder_refresh"
        unknown = prefix + "another_manual_test"
        for foundation, cases in [(False, self.default), (True, self.feature)]:
            with self.subTest(foundationdb=foundation):
                groups = select(cases | {benchmark}, foundationdb=foundation)
                self.assertFalse(any(benchmark in group for group in groups.values()))
                with self.assertRaisesRegex(SystemExit, unknown):
                    select(cases | {unknown}, foundationdb=foundation)

    def test_list_checks_the_compiled_foundation_inventory_without_starting_services(self):
        script = str(ROOT / "scripts/test-foundationdb-failover.py")
        tests = {name: name.split("::", 1) for name in self.feature}
        output = io.StringIO()
        with (
            patch("sys.argv", [script, "--list"]),
            patch("drill_inventory.ignored", return_value=tests) as build,
            patch("subprocess.run", side_effect=AssertionError("started a process")),
            contextlib.redirect_stdout(output),
        ):
            runpy.run_path(script, run_name="__main__")
        build.assert_called_once_with(foundationdb=True, release=False)
        self.assertCountEqual(
            json.loads(output.getvalue())["foundationdb"], [*cases(*FOUNDATION), *SHARED],
        )

    def test_foundation_runs_the_named_cases_once_with_separate_storage(self):
        script = runpy.run_path(str(ROOT / "scripts/test-foundationdb-failover.py"))
        checks = {
            "server::check_a": ("server", "check_a"),
            "server::check_b": ("server", "check_b"),
            "other::check_a": ("other", "check_a"),
        }
        with patch("subprocess.run") as run:
            self.assertEqual(script["conformance"](checks, {}, ROOT), len(checks))
        for call, (exe, case) in zip(run.call_args_list, checks.values(), strict=True):
            self.assertEqual(call.args[0], [exe, "--ignored", "--exact", case])
            self.assertTrue(call.kwargs["check"])
            self.assertEqual(call.kwargs["cwd"], ROOT)
        for prefix in ["FSYNC_TEST_FDB_PREFIX", "FSYNC_TEST_S3_PREFIX"]:
            self.assertEqual(len({c.kwargs["env"][prefix] for c in run.call_args_list}), len(checks))

    def test_a_new_store_case_runs_in_the_foundation_drill(self):
        case = "store_foundation::new_ordering_check"
        selected = select(self.feature | {case}, foundationdb=True)
        self.assertIn(case, selected["foundationdb"])

    def test_postgres_runs_named_cases_in_the_workspace(self):
        check = runpy.run_path(str(ROOT / "scripts/test-postgres.py"))["check"]
        tests = {"single": ("database", "read"), "shared": ("cluster", "write")}
        groups = {"database": ["single"], "cluster": ["shared"]}
        passed = subprocess.CompletedProcess([], 0, stdout="1 passed;")
        with patch("subprocess.run", return_value=passed) as run:
            with contextlib.redirect_stdout(io.StringIO()):
                check(tests, groups, lambda name: name, {"FSYNC_TEST_S3_BUCKET": "bucket"})
        single, shared = run.call_args_list
        for call, (exe, name) in zip([single, shared], tests.values(), strict=True):
            self.assertEqual(call.args[0], [exe, "--ignored", "--exact", name, "--nocapture"])
            self.assertEqual(call.kwargs["cwd"], ROOT)
            self.assertIn("FSYNC_TEST_DATABASE_URL_FILE", call.kwargs["env"])
        self.assertNotIn("FSYNC_TEST_S3_PREFIX", single.kwargs["env"])
        self.assertIn("FSYNC_TEST_S3_PREFIX", shared.kwargs["env"])

    def test_storage_runs_both_mount_libraries_and_reports_missing_cases(self):
        script = str(ROOT / "scripts/test-storage.py")
        with (
            tempfile.TemporaryDirectory() as tmp,
            patch("drill_support.server_lib_binary", return_value="server") as build,
            patch("drill_support.run_exact", return_value=False) as run,
        ):
            check = runpy.run_path(script)["mount_checks"]
            mounts = {name: Path(tmp, name) for name in ("nfs", "smb")}
            for path in mounts.values():
                path.mkdir()
            with patch.object(Path, "exists", return_value=True):
                failed = check("e2e", mounts, {}, True)
            build.assert_called_once_with(True)
            env = {"FSYNC_TEST_MOUNT": "smb", "FSYNC_CASEFOLD_DIR": str(mounts["smb"].resolve())}
            expected = [
                ("e2e", "storage::renames::spellings_on_a_real_volume_that_ignores_case", env),
                ("server", "filesystem::tests::native_nfs_round_trip",
                 {"FSYNC_TEST_NATIVE_NFS": str(mounts["nfs"].resolve())}),
                ("server", "filesystem::tests::native_smb_round_trip",
                 {"FSYNC_TEST_NATIVE_SMB": str(mounts["smb"].resolve())}),
                ("server", "filesystem::tests::a_new_spelling_keeps_the_item_on_storage_that_ignores_case", env),
            ]
            self.assertCountEqual(failed, [case for _, case, _ in expected])
            for exe, case, env in expected:
                run.assert_any_call(exe, case, "--ignored", env=env)
            self.assertEqual(run.call_count, len(expected))
            self.assertEqual(list(mounts["smb"].iterdir()), [])

    def test_storage_also_checks_uploads_on_case_sensitive_smb(self):
        script = str(ROOT / "scripts/test-storage.py")
        with (
            tempfile.TemporaryDirectory() as tmp,
            patch("drill_support.server_lib_binary") as build,
            patch("drill_support.run_exact") as run,
            contextlib.redirect_stdout(io.StringIO()),
        ):
            check = runpy.run_path(script)["mount_checks"]
            self.assertEqual(check("e2e", {"nfs": None, "smb": None}, {}, False), [])
            build.assert_not_called()
            run.assert_not_called()
            with patch.object(Path, "exists", return_value=False):
                self.assertEqual(check("e2e", {"nfs": None, "smb": Path(tmp)}, {}, False), [])
            build.assert_called_once_with(False)
            run.assert_called_once_with(
                build.return_value, "filesystem::tests::native_smb_round_trip", "--ignored",
                env={"FSYNC_TEST_NATIVE_SMB": str(Path(tmp).resolve())},
            )

    def test_a_timeout_identifies_the_case(self):
        output = io.StringIO()
        error = subprocess.TimeoutExpired("test", 2, output=b"starting check\npartial \xc3")
        with patch("subprocess.run", side_effect=error) as run:
            with contextlib.redirect_stdout(output):
                self.assertFalse(run_exact("test", "store::slow", env={}, timeout=2))
            self.assertEqual(run.call_args.kwargs["timeout"], 2)
        self.assertIn("starting check\npartial \ufffd", output.getvalue())
        self.assertIn("store::slow timed out after 2 seconds", output.getvalue())


if __name__ == "__main__":
    unittest.main()
