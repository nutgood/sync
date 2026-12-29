#!/usr/bin/env python3
"""Exercise the release version check in a small copy of the source tree."""

import json
from pathlib import Path
import shutil
import subprocess
import sys
from tempfile import TemporaryDirectory
import unittest

ROOT = Path(__file__).resolve().parents[1]


class ReleaseVersions(unittest.TestCase):
    def setUp(self):
        tmp = TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.checker = self.root / "scripts/check-versions.py"
        for path in ("scripts/check-versions.py", "drive.sh", "drive/INSTALL.md",
                     "rust-toolchain.toml", "Dockerfile.drive"):
            (self.root / path).parent.mkdir(parents=True, exist_ok=True)
            shutil.copy(ROOT / path, self.root / path)
        self.write("Cargo.toml", '[workspace.package]\nversion = "1.2.3-rc.1"\n' +
                   next(line for line in (ROOT / "Cargo.toml").read_text().splitlines()
                        if line.startswith("rust-version = ")))
        for path in ("drive/package.json", "drive/package-lock.json",
                     "crates/fsync-web/browser/package.json"):
            self.write(path, json.dumps({"version": "1.2.3-rc.1"}))
        self.write("charts/sync/Chart.yaml", 'appVersion: "1.2.3-rc.1"\n')
        self.write("iOS/Drive.xcodeproj/project.pbxproj", "MARKETING_VERSION = 1.2.3;")
        for name in ("Info", "Provider"):
            self.write(f"macOS/Resources/{name}.plist",
                       "<key>CFBundleShortVersionString</key><string>1.2.3</string>")

    def write(self, path, contents):
        file = self.root / path
        file.parent.mkdir(parents=True, exist_ok=True)
        file.write_text(contents)

    def check(self, tag="v1.2.3-rc.1"):
        return subprocess.run([sys.executable, self.checker, "--tag", tag],
                              text=True, capture_output=True)

    def test_apple_versions_are_numeric_on_a_prerelease(self):
        result = self.check()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertNotEqual(self.check("v1.2.3").returncode, 0)

    def test_stale_chart(self):
        self.write("charts/sync/Chart.yaml", 'appVersion: "1.2.2"\n')
        result = self.check()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("charts/sync/Chart.yaml", result.stderr)

    def test_stale_apple_version(self):
        self.write("iOS/Drive.xcodeproj/project.pbxproj", "MARKETING_VERSION = 1.2.2;")
        result = self.check()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("iOS/Drive.xcodeproj/project.pbxproj", result.stderr)


if __name__ == "__main__":
    unittest.main()
