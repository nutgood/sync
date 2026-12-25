#!/usr/bin/env python3
"""Exercise the operator model with the committed PostgreSQL and FoundationDB tables."""
import json
from pathlib import Path
import subprocess
import sys
import unittest

PLANNER = Path(__file__).with_name("plan-capacity.py")


def run(*args):
    return subprocess.run([sys.executable, PLANNER, *args], capture_output=True, text=True)


def plan(*args):
    result = run(*args)
    if result.returncode != 0:
        raise AssertionError(result.stderr)
    return json.loads(result.stdout)


class Capacity(unittest.TestCase):
    def test_report(self):
        # Same two endpoints as the offline browser calculator.
        for size, files, pg, fdb, parts in [
            ("1GB", 30_000_000, 55.0, 30.7, 1),
            ("100kB", 300_000_000_000, 3390.9, 2639.8, 70),
        ]:
            result = plan("--files", f"{size}={files}")
            self.assertEqual(result["user_bytes"], 30 * 10**15)
            self.assertEqual(result["accounts"], 300_000)
            self.assertEqual(result["retained_batches"], files)
            self.assertEqual(round(result["metadata_bytes"]["postgres"] / 1e12, 1), pg)
            self.assertEqual(round(result["metadata_bytes"]["foundationdb"] / 1e12, 1), fdb)
            self.assertEqual(result["postgres"]["uniform_partition_lower_bound"], parts)

    def test_mix_and_restore(self):
        flags = ("--files", "100kB=10", "--files", "1GB=2", "--files", "1GB=1",
                 "--accounts", "2", "--retained-batches", "0", "--restore-hours", "1")
        basic = plan(*flags)
        replicas = plan(*flags, "--copies", "3", "--pg-partitions", "16")
        self.assertEqual(basic["retained_files"], 13)
        self.assertEqual(basic["user_bytes"], 3_001_000_000)
        self.assertEqual(basic["bucket_objects"], 10 * 2 + 3 * (780 + 1))
        self.assertEqual(basic["postgres"]["out_of_line_values"], 10)
        self.assertIsNone(basic["postgres"]["max_locks_per_transaction_floor"])
        self.assertEqual(replicas["postgres"]["max_locks_per_transaction_floor"], 96)
        for key, amount in basic["metadata_bytes"].items():
            self.assertEqual(replicas["metadata_bytes"][key], amount * 3)
        self.assertEqual(replicas["minimum_restore_rates"], basic["minimum_restore_rates"])
        self.assertEqual(basic["minimum_restore_rates"]["payload_bytes_per_second"], 833_612)
        self.assertEqual(basic["minimum_restore_rates"]["objects_per_second"], 1)

    def test_skew(self):
        result = plan("--files", "1MB=4294967296", "--pg-partitions", "256",
                      "--largest-space-batches", "4294967296")
        self.assertTrue(any("largest space" in warning for warning in result["warnings"]))
        self.assertGreater(len(plan("--files", "100kB=300000000000")["warnings"]), 0)

    def test_invalid(self):
        for flags in [("--files", "1GiB=1"), ("--files", "1MB=0"), ("--files", "1MB"),
                      ("--accounts", "0"), ("--retained-batches", "-1"), ("--pg-partitions", "3"),
                      ("--restore-hours", "0"), ("--largest-space-batches", "2")]:
            result = run("--files", "1GB=1", *flags)
            self.assertEqual(result.returncode, 2)
            self.assertNotIn("Traceback", result.stderr)


if __name__ == "__main__":
    unittest.main()
