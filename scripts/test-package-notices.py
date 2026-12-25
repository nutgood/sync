#!/usr/bin/env python3
"""Check Drive's dependency notices against the installed browser lockfile."""

from pathlib import Path
import runpy
from tempfile import TemporaryDirectory
import unittest

from third_party import licenses, render_notices


class PackageNotices(unittest.TestCase):
    def test_locked_browser_dependencies(self):
        packager = runpy.run_path(str(Path(__file__).with_name("package-drive.py")))
        packages = dict(packager["web_packages"]())
        self.assertTrue(packages)
        render_notices(packages, [])

    def test_missing_notice_is_version_specific(self):
        with TemporaryDirectory() as directory:
            path = Path(directory)
            notice = licenses("saxes 6.0.0", path)["LICENSE"]
            self.assertIn("Copyright (c) Contributors", notice)
            self.assertIn("Copyright (c) Isaac Z. Schlueter and Contributors", notice)
            with self.assertRaisesRegex(ValueError, "Missing notices"):
                licenses("saxes 6.0.1", path)
            (path / "LICENSE").write_text("Packaged notice")
            self.assertEqual(list(licenses("saxes 6.0.0", path).values()), ["Packaged notice"])


if __name__ == "__main__":
    unittest.main()
