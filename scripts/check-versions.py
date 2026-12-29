#!/usr/bin/env python3
"""Check that the version numbers kept in several files agree.

With --tag, also require the release tag to match the version that the
programs and packages report.
"""

import argparse
import json
from pathlib import Path
import re
import tomllib

ROOT = Path(__file__).resolve().parents[1]


def one(pattern, path):
    found = set(re.findall(pattern, (ROOT / path).read_text(), re.MULTILINE))
    if len(found) != 1:
        raise SystemExit(f"Expected one version in {path}, found {sorted(found)}")
    return found.pop()


def agree(label, expected, versions):
    wrong = {path: version for path, version in versions.items() if version != expected}
    if wrong:
        raise SystemExit(f"{label} is {expected} in Cargo.toml, but {wrong}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--tag", help="version tag, such as v1.2.3")
    args = parser.parse_args()
    package = tomllib.loads((ROOT / "Cargo.toml").read_text())["workspace"]["package"]
    version, minimum = package["version"], package["rust-version"]

    agree("The version", version, {
        path: json.loads((ROOT / path).read_text())["version"]
        for path in ("crates/fsync-web/browser/package.json", "drive/package.json",
                     "drive/package-lock.json")
    } | {
        "charts/sync/Chart.yaml": one(r'^appVersion: "([^"]+)"$', "charts/sync/Chart.yaml"),
    })
    # Apple uses only the three numeric components, including for prereleases.
    agree("The numeric version", re.split(r"[-+]", version, maxsplit=1)[0], {
        "iOS/Drive.xcodeproj/project.pbxproj":
            one(r"MARKETING_VERSION = ([^;]+);", "iOS/Drive.xcodeproj/project.pbxproj"),
    } | {
        path: one(r"CFBundleShortVersionString</key><string>([^<]+)<", path)
        for path in ("macOS/Resources/Info.plist", "macOS/Resources/Provider.plist")
    })
    agree("The minimum Rust version", minimum, {
        "drive.sh": one(r"Rust ([\d.]+) or later required", "drive.sh"),
        "drive/INSTALL.md": one(r"^minimum ([\d.]+)\)", "drive/INSTALL.md"),
    })
    minor = minimum.split(".")[1]
    if one(r"\$3 >= (\d+)\)", "drive.sh") != minor:
        raise SystemExit(f"The version test in drive.sh does not match Rust {minimum}")

    # Tests and images use the same release. The tag may omit the patch number.
    toolchain = tomllib.loads((ROOT / "rust-toolchain.toml").read_text())["toolchain"]["channel"]
    image = one(r"^FROM rust:([\d.]+)-", "Dockerfile.drive")
    if not re.fullmatch(r"\d+\.\d+\.\d+", toolchain) or not f"{toolchain}.".startswith(f"{image}."):
        raise SystemExit(f"rust-toolchain.toml uses {toolchain}, Dockerfile.drive uses {image}")
    if args.tag is not None and args.tag != f"v{version}":
        raise SystemExit(f"Tag {args.tag} does not match version {version}. "
                         f"Update the version, then tag that commit v{version}.")
    print(f"Sync {version}, Rust {toolchain}, minimum {minimum}")


if __name__ == "__main__":
    main()
