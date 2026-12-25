"""Generate dependency notices for Drive on Apple platforms and the Mac demo."""

import argparse
from pathlib import Path

from third_party import render_notices, run, rust_packages, web_packages


def notices(target, server=False):
    ios = target.startswith("aarch64-apple-ios")
    package = "drive" if server else ("drive-ios" if ios else "drive-desktop")
    title = "Drive demo server" if server else ("Drive for iOS" if ios else "Drive for Mac")
    packages = dict(rust_packages(package, target))
    return render_notices(packages, [
        title + "    Third-party notices",
        "",
        f"Rust dependencies for {target}, including build dependencies.",
        "The Drive demo server includes the SQLite amalgamation." if server else
        "The Drive sync helper includes the SQLite amalgamation.",
        "See RUST-LIBRARY.html for the Rust standard library.",
        "Numbers refer to the shared texts below.",
    ])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("resources", type=Path)
    kind = parser.add_mutually_exclusive_group(required=True)
    kind.add_argument("--target", choices=("aarch64-apple-darwin", "x86_64-apple-darwin",
                                            "aarch64-apple-ios", "aarch64-apple-ios-sim"))
    kind.add_argument("--web", action="store_true")
    parser.add_argument("--server", action="store_true")
    args = parser.parse_args()
    if args.web:
        packages = dict(rust_packages("fsync-web", "wasm32-unknown-unknown"))
        packages.update(web_packages())
        (args.resources / "WEB-NOTICES.txt").write_bytes(render_notices(packages, [
            "Drive demo    WebAssembly and browser dependencies",
            "Includes build dependencies and the SQLite amalgamation.",
            "Numbers refer to the shared texts below.",
        ]))
        return
    rust = Path(run("rustc", "--print", "sysroot"))
    (args.resources / "THIRD-PARTY.txt").write_bytes(notices(args.target, args.server))
    (args.resources / "RUST-LIBRARY.html").write_bytes(
        (rust / "share/doc/rust/COPYRIGHT-library.html").read_bytes()
    )


if __name__ == "__main__":
    main()
