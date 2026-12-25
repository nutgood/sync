#!/usr/bin/env python3
"""Exercise the real Drive desktop worker against a fresh, disposable RustFS."""

import argparse
import json
import os
from contextlib import ExitStack
from pathlib import Path
import subprocess
import tempfile

from drill_support import ROOT, containers, provision_s3

CASE = "auth::interop::storage::native_desktop_s3"


def binaries(env, command):
    output = subprocess.check_output(
        ["cargo", *command, "--locked", "--message-format=json-render-diagnostics"],
        cwd=ROOT, env=env, text=True,
    )
    return {
        obj["target"]["name"]: obj["executable"]
        for obj in map(json.loads, output.splitlines())
        if obj.get("executable")
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--desktop", type=Path, help="test the helper from an existing Drive.app")
    args = parser.parse_args()
    env = {k: v for k, v in os.environ.items() if not k.startswith(("FSYNC_", "DRIVE_", "AWS_"))}
    build = ["build", "-p", "drive", "--bin", "drive"]
    if args.desktop is None:
        build += ["-p", "drive-desktop", "--bin", "drive-desktop"]
    else:
        args.desktop = args.desktop.resolve(strict=True)
    apps = binaries(env, build)
    tests = binaries(env, ["test", "-p", "drive-desktop", "--lib", "--no-run"])
    case = tests["drive_desktop"]
    names = subprocess.check_output([case, "--list", "--ignored", "--format=terse"], env=env, text=True)
    if f"{CASE}: test" not in names.splitlines():
        raise SystemExit("The desktop storage test is missing")
    with tempfile.TemporaryDirectory(prefix="sync-demo-") as directory, ExitStack() as cleanup:
        tmp = Path(directory)
        _, container = containers(tmp, cleanup)
        env.update(provision_s3(tmp, container))
        env["DRIVE_BIN"] = apps["drive"]
        env["DRIVE_DESKTOP_BIN"] = str(args.desktop or apps["drive-desktop"])
        subprocess.run([case, "--ignored", "--exact", CASE, "--nocapture"], env=env, cwd=ROOT, check=True)


if __name__ == "__main__":
    main()
