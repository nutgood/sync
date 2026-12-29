#!/usr/bin/env python3
"""Run the release packagers and inspect their archives.

The Drive archive uses a stand-in executable, so this needs no release build.
Pass the output directory of package-sdk.py to check a real SDK package too.
"""

import argparse
import contextlib
import hashlib
import io
import json
from pathlib import Path
import re
import runpy
import tarfile
from tempfile import TemporaryDirectory
import unittest
from unittest import mock
import zipfile

SCRIPTS = Path(__file__).resolve().parent
SDK = None


def load(name):
    return runpy.run_path(str(SCRIPTS / name))


def checksums(text):
    return {name: digest for digest, name in (line.split("  ") for line in text.splitlines())}


def sha(data):
    return hashlib.sha256(data).hexdigest()


class DriveArchive(unittest.TestCase):
    def setUp(self):
        temp = TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.dir = Path(temp.name)
        self.packager = load("package-drive.py")
        # A development checkout can have edits. The real check has its own test.
        self.edits = ""
        self.packager["main"].__globals__["changes"] = lambda: self.edits
        self.head = self.packager["run"]("git", "rev-parse", "HEAD")
        self.export("x86_64", "/lib64/ld-linux-x86-64.so.2", self.head)

    def export(self, arch, interpreter, revision):
        machine = self.packager["MACHINES"][arch].to_bytes(2, "little")
        elf = b"\x7fELF\x02\x01".ljust(18, b"\0") + machine + interpreter.encode()
        for name in self.packager["BINARIES"]:
            (self.dir / name).write_bytes(elf + name.encode())
        (self.dir / "BUILD-INFO.txt").write_text(f"revision {revision}\nrustc rustc 1.2.3 (test)\n")
        (self.dir / "RUST-LIBRARY.html").write_text("library terms")
        # Never ship a neighboring file from the same directory.
        (self.dir / "admin-token").write_text("private")

    def run_packager(self, *args):
        with contextlib.redirect_stdout(io.StringIO()):
            self.packager["main"]([*args, "--out", str(self.dir / "out")])

    def rejects(self, message, *args):
        errors = io.StringIO()
        with contextlib.redirect_stderr(errors), self.assertRaises(SystemExit):
            self.run_packager(*args)
        self.assertIn(message, errors.getvalue())
        self.assertFalse((self.dir / "out").exists())

    def test_archives_are_complete_and_reproducible(self):
        drive = str(self.dir / "drive")
        shared = {"LICENSE.md", "Music.sqlite", "THIRD-PARTY.txt", "RUST-LIBRARY.html",
                  "README.txt", "SHA256SUMS"}
        for prefix, programs, options in (
            ("drive", {"drive"}, []),
            ("sync", {"drive", "fsync", "fsync-service"}, ["--include-clients"]),
        ):
            with self.subTest(prefix):
                self.run_packager("x86_64", drive, *options)
                root = f"{prefix}-linux-x86_64"
                path = self.dir / "out" / (root + ".tar.gz")
                first = path.read_bytes()
                with tarfile.open(path) as tar:
                    modes = {item.name.removeprefix(root + "/"): item.mode for item in tar}
                    files = {name: tar.extractfile(f"{root}/{name}").read() for name in modes}
                self.assertEqual(files.keys(), programs | shared)
                self.assertEqual({name for name, mode in modes.items() if mode == 0o755}, programs)
                self.assertEqual(
                    checksums(files.pop("SHA256SUMS").decode()),
                    {name: sha(data) for name, data in files.items()},
                )
                self.assertIn(f"{self.head} with rustc 1.2.3 (test)", files["README.txt"].decode())
                self.assertNotRegex(files["README.txt"].decode(), "@[A-Z]+@")
                self.assertEqual(files["RUST-LIBRARY.html"], b"library terms")
                notices = files["THIRD-PARTY.txt"].decode()
                for package in ("Rust  axum", "Rust  sqlite-wasm-rs", "npm   svelte"):
                    self.assertRegex(notices, rf"(?m)^{package} \d")
                self.run_packager("x86_64", drive, *options)
                self.assertEqual(path.read_bytes(), first)

    def test_rejects_executables_from_other_sources(self):
        drive = str(self.dir / "drive")
        self.rejects("expected a 64-bit Linux aarch64 binary", "aarch64", drive)
        self.edits = " M crates/drive/src/main.rs"
        self.rejects("local changes", "x86_64", drive)
        self.edits = ""
        for revision in ("0" * 40, self.head + "-dirty", "unknown"):
            self.export("x86_64", "/lib64/ld-linux-x86-64.so.2", revision)
            self.rejects(f"executables come from revision {revision}", "x86_64", drive)
        (self.dir / "BUILD-INFO.txt").unlink()
        self.rejects("BUILD-INFO.txt", "x86_64", drive)

    def test_local_changes_cover_the_build_inputs(self):
        packager = load("package-drive.py")
        with mock.patch.dict(packager["changes"].__globals__, run=lambda *args: args):
            paths = packager["changes"]()
        root = packager["ROOT"]
        for path in packager["SOURCES"]:
            self.assertTrue((root / path).exists(), path)
            self.assertIn(path, paths)
        self.assertIn(":(exclude)drive/tests/data/Music.sqlite", paths)


class SdkBuild(unittest.TestCase):
    def test_unknown_and_missing_files_stop_the_package(self):
        built = load("package-sdk.py")["built"]
        names = ["index.js", "index.d.ts", "wire.d.ts", "package.json", "README.md", "LICENSE.md",
                 "worker-a_1.js", "transfer.worker-b.js", "unlock.worker-c.js", "sync_bg-d.wasm"]
        with TemporaryDirectory() as directory:
            dist = Path(directory)
            for name in names:
                (dist / name).write_text(name)
            self.assertEqual(built(dist), {name: name.encode() for name in names})
            for name in ("shared-e.js", "chunks/index.js", "chunks/types.d.ts", "worker-f.js"):
                with self.subTest(name):
                    (dist / name).parent.mkdir(exist_ok=True)
                    (dist / name).touch()
                    with self.assertRaisesRegex(ValueError, re.escape(name)):
                        built(dist)
                    (dist / name).unlink()
            (dist / "index.d.ts").unlink()
            with self.assertRaisesRegex(ValueError, "index.d.ts"):
                built(dist)

    def test_real_archives(self):
        if SDK is None:
            self.skipTest("Pass --sdk after running package-sdk.py")
        (manifest,) = SDK.glob("*.sha256")
        sums = checksums(manifest.read_text())
        self.assertEqual(len(sums), 2)
        for name, digest in sums.items():
            self.assertEqual(sha((SDK / name).read_bytes()), digest)
        (npm,) = (name for name in sums if name.endswith(".tgz"))
        (static,) = (name for name in sums if name.endswith(".zip"))
        with tarfile.open(SDK / npm) as tar:
            files = {item.name.removeprefix("package/"): tar.extractfile(item).read() for item in tar}
        with zipfile.ZipFile(SDK / static) as archive:
            self.assertEqual({name: archive.read(name) for name in archive.namelist()}, files)
        package = json.loads(files["package.json"])
        self.assertRegex(package["gitHead"], r"^[0-9a-f]{40}(-dirty)?$")
        self.assertEqual(npm, f"fsync-browser-{package['version']}.tgz")
        notices = files["THIRD-PARTY.txt"].decode()
        self.assertRegex(notices, r"(?m)^Rust  loro-internal \d")
        self.assertIn("src/diff/LICENSE", notices)
        self.assertTrue(files["RUST-LIBRARY.html"])
        # Every module that another file loads by name is in the package.
        for name, data in files.items():
            if name.endswith(".js"):
                for asset in re.findall(rb"[\w.-]+-[\w-]{8}\.(?:js|wasm)\b", data):
                    self.assertIn(asset.decode(), files, f"loaded by {name}")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--sdk", type=lambda path: Path(path).resolve(), help="directory with one SDK package")
    args, rest = parser.parse_known_args()
    SDK = args.sdk
    unittest.main(argv=[__file__, *rest])
