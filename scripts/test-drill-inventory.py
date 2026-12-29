#!/usr/bin/env python3
"""Check the coverage gate without needing a database or the Rust toolchain."""
import contextlib
import io
import subprocess
import unittest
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
from drill_support import run_exact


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

    def test_a_new_store_case_runs_in_the_foundation_drill(self):
        case = "store_foundation::new_ordering_check"
        selected = select(self.feature | {case}, foundationdb=True)
        self.assertIn(case, selected["foundationdb"])

    def test_a_timeout_identifies_the_case(self):
        output = io.StringIO()
        with patch("subprocess.run", side_effect=subprocess.TimeoutExpired("test", 2)) as run:
            with contextlib.redirect_stdout(output):
                self.assertFalse(run_exact("test", "store::slow", env={}, timeout=2))
            self.assertEqual(run.call_args.kwargs["timeout"], 2)
        self.assertIn("store::slow timed out after 2 seconds", output.getvalue())


if __name__ == "__main__":
    unittest.main()
