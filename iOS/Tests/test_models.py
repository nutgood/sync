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


def select(text):
    with tempfile.TemporaryDirectory() as folder:
        runtimes = Path(folder) / "runtimes.json"
        runtimes.write_text(text)
        return subprocess.run(["bash", SCRIPT, runtimes], capture_output=True, text=True,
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

    def test_no_iphone_fails(self):
        for runtimes in [installed(), installed(duo=True), installed(phone=False), installed(old=True), "", "{}"]:
            result = select(runtimes)
            self.assertNotEqual(result.returncode, 0, runtimes)
            self.assertNotIn("iphone", result.stdout)


if __name__ == "__main__":
    unittest.main()
