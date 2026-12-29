#!/usr/bin/env python3
"""Build the browser SDK as an offline npm package and a static-site ZIP."""

import argparse
import hashlib
import json
import os
import subprocess
import tarfile
import tempfile
import zipfile
from pathlib import Path

from third_party import ROOT, render_notices, run, rust_library, rust_packages

DIST = ROOT / "crates/fsync-web/dist"
ENTRIES = (
    "index.js", "index.d.ts", "package.json", "README.md", "LICENSE.md",
    "worker-*.js", "transfer.worker-*.js", "unlock.worker-*.js", "sync_bg-*.wasm",
)


def built(dist):
    # build-sdk starts with an empty output directory. Expect the public entry
    # points, declarations and the four assets from this build. Stop on any
    # other file. The bundler could start to emit a chunk that index.js needs.
    files = {path.relative_to(dist).as_posix(): path for path in dist.rglob("*") if path.is_file()}
    known = {name for name in files if name.endswith(".d.ts") and "/" not in name}
    for pattern in ENTRIES:
        found = [path.name for path in dist.glob(pattern)]
        if len(found) != 1:
            raise ValueError(f"Expected one {pattern} in the SDK build, found {found}")
        known.update(found)
    if extra := sorted(files.keys() - known):
        raise ValueError(f"Unexpected files in the SDK build: {extra}")
    return {name: path.read_bytes() for name, path in files.items()}


def contents(simd, sqlite):
    files = built(DIST)
    manifest = json.loads(files["package.json"])
    if manifest["name"] != "@fsync/browser":
        raise ValueError("Unexpected npm package name")
    # The version stays the same between releases. Record the exact source.
    manifest["gitHead"] = run("git", "describe", "--always", "--abbrev=40", "--dirty", "--exclude=*")
    files["package.json"] = (json.dumps(manifest, indent=2) + "\n").encode()
    features = ["--no-default-features"]
    if simd:
        features += ["--features", "simd"]
    if sqlite:
        features += ["--features", "sqlite"]
    dependencies = dict(rust_packages("fsync-web", "wasm32-unknown-unknown", *features))
    files["THIRD-PARTY.txt"] = render_notices(dependencies, [
        "Sync browser SDK    Third-party notices",
        "",
        "The inventory covers the WebAssembly module and its build dependencies.",
        "Numbers refer to the shared texts below. See RUST-LIBRARY.html for the",
        "Rust standard library.",
    ])
    files["RUST-LIBRARY.html"] = rust_library()
    return files


def pack(directory, files):
    package = directory / "package"
    package.mkdir()
    for name, data in files.items():
        path = package / name
        path.write_bytes(data)
        path.chmod(0o644)
    # npm owns the archive format. Check it did not filter or rewrite a file.
    result = subprocess.check_output(
        ["npm", "pack", "--json", "--offline", "--ignore-scripts", "./package"],
        cwd=directory, text=True,
    )
    archive = directory / json.loads(result)[0]["filename"]
    expected = {"package/" + name: data for name, data in files.items()}
    with tarfile.open(archive) as tar:
        for item in tar:
            if not item.isfile() or item.mode != 0o644 or tar.extractfile(item).read() != expected.pop(item.name, None):
                raise ValueError(f"Unexpected entry in npm archive: {item.name}")
        if expected:
            raise ValueError(f"Missing npm package entries: {sorted(expected)}")
    static = directory / "static.zip"
    with zipfile.ZipFile(static, "w") as zip_file:
        for name, data in sorted(files.items()):
            entry = zipfile.ZipInfo(name)
            entry.create_system = 3  # Store Unix permissions on every build host.
            entry.external_attr = 0o100644 << 16
            zip_file.writestr(entry, data, compress_type=zipfile.ZIP_DEFLATED)
    return archive, static


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--files-only", action="store_true", help="omit SQLite")
    parser.add_argument("--scalar", action="store_true", help="omit Wasm SIMD")
    parser.add_argument("--out", type=Path, default=ROOT / "dist/sdk")
    args = parser.parse_args()
    simd, sqlite = not args.scalar, not args.files_only
    env = dict(os.environ, SYNC_WASM_SIMD=str(int(simd)), SYNC_WASM_SQLITE=str(int(sqlite)))
    subprocess.run(["./drive.sh", "build-sdk"], cwd=ROOT, env=env, check=True)
    files = contents(simd, sqlite)
    version = json.loads(files["package.json"])["version"]
    suffix = ("-scalar" if args.scalar else "") + ("-files" if args.files_only else "")
    name = f"fsync-browser{suffix}-{version}"
    args.out.mkdir(parents=True, exist_ok=True)
    with tempfile.TemporaryDirectory(dir=args.out) as temp:
        npm, static = pack(Path(temp), files)
        checksums = []
        for path, output in [(npm, name + ".tgz"), (static, f"sync-browser-sdk{suffix}.zip")]:
            checksums.append(f"{hashlib.sha256(path.read_bytes()).hexdigest()}  {output}\n")
            print(path.replace(args.out / output))
        manifest = Path(temp) / "checksums"
        manifest.write_text("".join(checksums), encoding="ascii")
        print(manifest.replace(args.out / (name + ".sha256")))


if __name__ == "__main__":
    main()
