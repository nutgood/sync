#!/usr/bin/env python3
"""Write the dependency notices for each runtime image. Run in the image build."""

import argparse
import re
from pathlib import Path

from third_party import render_notices, run, rust_library, rust_packages, web_packages

SERVER = ("drive", "--features", "foundationdb")
# Each image lists its own binary. Only two of them serve the browser client.
IMAGES = {
    "sync": ("Sync API and administration", SERVER, False),
    "drive": ("Drive web app", ("drive-web",), True),
    "sync-host": ("Sync, Drive and administration", SERVER, True),
}


def inventory(image, target):
    title, (package, *features), wasm = IMAGES[image]
    packages = dict(rust_packages(package, target, *features))
    if wasm:
        packages.update(rust_packages("fsync-web", "wasm32-unknown-unknown"))
    packages.update(web_packages())
    lines = [
        title + "    Third-party notices",
        "",
        f"Rust dependencies for {target}, including build dependencies.",
        "The application packages in the browser lockfile.",
        *(["The Rust WebAssembly client and its build dependencies."] if wasm else []),
        "Numbers refer to the shared texts below. See RUST-LIBRARY.html for the",
        "Rust standard library. Debian packages keep their terms in",
        "/usr/share/doc.",
    ]
    if package == "drive":
        lines += [
            "The server includes the SQLite amalgamation. The terms for the",
            "FoundationDB client are in /usr/share/doc/foundationdb/LICENSE.",
        ]
    return render_notices(packages, lines)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("out", type=Path)
    args = parser.parse_args()
    target = re.search(r"^host: (.+)$", run("rustc", "-vV"), re.MULTILINE)[1]
    for image in IMAGES:
        directory = args.out / image
        directory.mkdir(parents=True)
        (directory / "THIRD-PARTY.txt").write_bytes(inventory(image, target))
        (directory / "RUST-LIBRARY.html").write_bytes(rust_library())


if __name__ == "__main__":
    main()
