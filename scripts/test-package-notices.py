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

    def test_nested_notices_cover_bundled_code(self):
        with TemporaryDirectory() as directory:
            path = Path(directory)
            for name in ("src/diff/LICENSE", "third_party/NOTICE.txt", "src/license.rs",
                         "dist/icons/copyright.js", "node_modules/other/LICENSE"):
                (path / name).parent.mkdir(parents=True, exist_ok=True)
                (path / name).write_text(name)
            # Terms for bundled code do not stand in for the package's own.
            with self.assertRaisesRegex(ValueError, "Missing notices"):
                licenses("bundle 1.0.0", path)
            self.assertEqual({str(file) for file in licenses("loro-internal 1.21.2", path)},
                             {"MIT", "src/diff/LICENSE", "third_party/NOTICE.txt"})
            (path / "LICENSES").mkdir()
            (path / "LICENSES/BSD").write_text("package terms")
            self.assertEqual({str(file) for file in licenses("bundle 1.0.0", path)},
                             {"LICENSES/BSD", "src/diff/LICENSE", "third_party/NOTICE.txt"})

    def test_image_inventories(self):
        images = runpy.run_path(str(Path(__file__).with_name("image-notices.py")))
        expected = {
            "sync": ({"axum", "foundationdb", "svelte"}, {"sqlite-wasm-rs"}),
            "drive": ({"axum", "sqlite-wasm-rs", "svelte"}, {"foundationdb"}),
            "sync-host": ({"foundationdb", "sqlite-wasm-rs", "svelte"}, set()),
        }
        self.assertEqual(expected.keys(), images["IMAGES"].keys())
        for image, (present, absent) in expected.items():
            for target in ("x86_64-unknown-linux-gnu", "aarch64-unknown-linux-gnu"):
                with self.subTest(image=image, target=target):
                    text = images["inventory"](image, target).decode()
                    names = {line.split()[1] for line in text.splitlines()
                             if line.startswith(("Rust  ", "npm   "))}
                    self.assertLessEqual(present, names)
                    self.assertFalse(absent & names)


if __name__ == "__main__":
    unittest.main()
