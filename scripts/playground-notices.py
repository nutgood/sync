#!/usr/bin/env python3
"""Bundle the project license and dependency notices for the Sync playground."""

import sys

from third_party import ROOT, render_notices, rust_packages, web_packages


def notices(names):
    packages = dict(rust_packages("fsync-playground", "wasm32-unknown-unknown"))
    browser = {key: entry for key, entry in web_packages() if key[1] in names}
    missing = names - {key[1] for key in browser}
    if missing:
        raise ValueError(f"No browser notices for {sorted(missing)}")
    packages.update(browser)
    return (ROOT / "LICENSE.md").read_bytes().rstrip() + b"\n\n" + render_notices(packages, [
        "Sync playground    Third-party notices",
        "",
        "This list covers the Rust WebAssembly target, its build dependencies",
        "and the packages used in the browser bundle.",
    ])


if __name__ == "__main__":
    sys.stdout.buffer.write(notices(set(sys.argv[1:])))
