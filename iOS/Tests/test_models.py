"""Check which simulators CI selects, without Xcode or a simulator."""

import json
import os
from pathlib import Path
import subprocess
import tempfile
import unittest

SCRIPT = Path(__file__).resolve().parents[1] / "Scripts" / "models.sh"
PHONE = "iOS-27-2"
DUO = "iOS-27-2-iPhone19-4"


def select(text, *model):
    with tempfile.TemporaryDirectory() as folder:
        runtimes = Path(folder) / "runtimes.json"
        runtimes.write_text(text)
        return subprocess.run(["bash", SCRIPT, runtimes, *model], capture_output=True, text=True,
                              env={"PATH": os.environ["PATH"]})


def installed(**runtimes):
    names = {"phone": PHONE, "duo": DUO, "old": "iOS-26-0"}
    return json.dumps({"runtimes": [
        {"identifier": "com.apple.CoreSimulator.SimRuntime." + names[name], "isAvailable": available}
        for name, available in runtimes.items()
    ]})


class Selection(unittest.TestCase):
    def test_every_available_model_runs(self):
        result = select(installed(old=True, phone=True, duo=True))
        self.assertEqual((result.returncode, result.stdout.split()), (0, ["duo", "iphone", "tablet"]))
        self.assertEqual(result.stderr, "")

    def test_a_missing_duo_is_a_warning(self):
        for runtimes in [installed(phone=True), installed(phone=True, duo=False)]:
            result = select(runtimes)
            self.assertEqual((result.returncode, result.stdout.split()), (0, ["iphone", "tablet"]))
            self.assertIn("::warning::Skipped duo", result.stderr)

    def test_newest_runtime_for_each_device(self):
        prefix = "com.apple.CoreSimulator.SimRuntime."
        available = [
            PHONE, DUO, "iOS-27-3-iPhone19-4", "iOS-27-9", "iOS-27-10", "iOS-27-10-1",
            "iOS-27-9-7", "iOS-26-20", "iOS-28-0", "iOS-27-11-iPhone20-4", "tvOS-27-90",
        ]
        rows = [{"identifier": prefix + name, "isAvailable": True} for name in available]
        rows.append({"identifier": prefix + "iOS-27-11", "isAvailable": False})
        data = json.dumps({"runtimes": rows})
        for model in ("iphone", "tablet", "duo", "duo-inner"):
            result = select(data, model)
            expected = "iOS-27-3-iPhone19-4" if model.startswith("duo") else "iOS-27-10-1"
            self.assertEqual((result.returncode, result.stdout.strip()), (0, prefix + expected))

    def test_never_substitute_an_incompatible_runtime(self):
        for data, model in [(installed(duo=True), "iphone"), (installed(phone=True), "duo"),
                            (installed(phone=True), "duo-inner"), (installed(phone=True), "wrong")]:
            result = select(data, model)
            self.assertNotEqual(result.returncode, 0)
            self.assertEqual(result.stdout, "")

    def test_no_iphone_fails(self):
        for runtimes in [installed(), installed(duo=True), installed(phone=False), installed(old=True), "", "{}"]:
            result = select(runtimes)
            self.assertNotEqual(result.returncode, 0, runtimes)
            self.assertNotIn("iphone", result.stdout)


if __name__ == "__main__":
    unittest.main()
