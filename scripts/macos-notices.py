"""Generate the dependency notices inside the signed Drive.app resources."""

import argparse
from pathlib import Path

from third_party import render_notices, run, rust_packages


def notices(target):
    packages = dict(rust_packages("drive-desktop", target))
    return render_notices(packages, [
        "Drive for Mac    Third-party notices",
        "",
        f"Rust dependencies for {target}, including build dependencies.",
        "The Drive sync helper includes the SQLite amalgamation.",
        "See RUST-LIBRARY.html for the Rust standard library.",
        "Numbers refer to the shared texts below.",
    ])


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("resources", type=Path)
    parser.add_argument("--target", choices=("aarch64-apple-darwin", "x86_64-apple-darwin"), required=True)
    args = parser.parse_args()
    rust = Path(run("rustc", "--print", "sysroot"))
    (args.resources / "THIRD-PARTY.txt").write_bytes(notices(args.target))
    (args.resources / "RUST-LIBRARY.html").write_bytes(
        (rust / "share/doc/rust/COPYRIGHT-library.html").read_bytes()
    )


if __name__ == "__main__":
    main()
