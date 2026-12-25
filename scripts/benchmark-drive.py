#!/usr/bin/env python3
"""Compare two pairs of Drive and Sync images on a disposable NFS test volume.

Requires Linux, Docker, Node 24, drive/node_modules and Chromium. By default
check both pairs with 1 MB and a selection of 24 files on loopback. Pass
--full for the five links and three trials used in the release report.
"""

import argparse
from contextlib import ExitStack
import json
import os
from pathlib import Path
import re
import secrets
import shlex
import subprocess
import sys
import tempfile

from drill_support import ROOT, containers, docker, wait_for

DRIVE = ROOT / "drive"
RECORDER = DRIVE / "demo/performance/record.py"
# Release order is Sync, Drive. The earlier pair used different revisions.
IMAGES = {
    "before": (
        "ghcr.io/nutgood/sync@sha256:840f4c7b2d519488ff69257525f52fc4ff40b1a8c8148d4018f8159f6982e3b7",
        "ghcr.io/nutgood/drive@sha256:83e08435cab61c160aed5bdbf04f8870deb6a5d2fe248868a9ac43ef29811151",
    ),
    "after": (
        "ghcr.io/nutgood/sync@sha256:dd3c7ddef885705d8cbd84b66b19279d3b2f03f77525c91ba3031008d8f4041d",
        "ghcr.io/nutgood/drive@sha256:788b1e8518ca7e1a3970720bf1ea681943c2e736d6f2a34a8a79b4a0d0c4c294",
    ),
}


def database(tmp, cleanup):
    _, container = containers(tmp, cleanup)
    password = secrets.token_hex(24)
    (tmp / "postgres.env").write_text(f"POSTGRES_PASSWORD={password}\n")
    pg, port = container("pg", 5432, "postgres.env", "postgres:19")

    def ready():
        return docker("exec", pg, "pg_isready", "-h", "127.0.0.1", "-U", "postgres",
                      check=False, quiet=True).endswith("accepting connections")

    wait_for("starting disposable PostgreSQL", ready)
    return pg, f"postgresql://postgres:{password}@127.0.0.1:{port}"


def launchers(tmp, volume, images, name, cleanup):
    # The harness sets origins and listen ports after the relay is ready.
    # Keep image assets together and expose no API files to the UI.
    api, web = images
    restricted = ["--rm", "--pull=never", "--read-only", "--cap-drop=ALL",
                  "--security-opt=no-new-privileges", "--user", f"{os.getuid()}:{os.getgid()}"]
    mount = f"type=volume,src={volume},dst=/files,volume-nocopy"
    setup = ["run", *restricted, "--network=none", "--mount", mount, "--entrypoint", "sh", api, "-ec"]
    # Only register cleanup after this invocation has created a new directory.
    docker(*setup, 'test "$(stat -f -c %T /files)" = nfs && mkdir -m 700 "/files/$1"', "mkdir", name)
    cleanup.callback(docker, *setup, 'rm -rf -- "/files/$1"', "cleanup", name)

    def wrapper(role, flags, listen):
        instance = f"{name}-{role}"
        path = tmp / role
        command = ["docker", "run", *restricted, "--init", "--no-healthcheck",
                   "--network=host", "--name", instance]
        path.write_text(
            "#!/bin/sh\nset -eu\n"
            'if [ "$1" = --web ]; then shift 2; fi\n'
            f'test "${listen}" = --listen\n'
            f'case "${listen + 1}" in 127.0.0.1:*) ;; *) exit 2 ;; esac\n'
            f'exec {shlex.join(command)} '
            '--env "DRIVE_PUBLIC_URL=$DRIVE_PUBLIC_URL" --env "FSYNC_PUBLIC_URL=$FSYNC_PUBLIC_URL" '
            f'{shlex.join(flags)} --listen "${listen + 1}"\n'
        )
        path.chmod(0o700)
        # Normal shutdown uses --rm. Also clean up on a canceled browser test.
        cleanup.callback(docker, "rm", "-f", instance, quiet=True, check=False)
        return str(path)

    api_bin = wrapper("sync", [
        "--mount", mount + f",volume-subpath={name}",
        "--mount", f"type=bind,src={tmp / 'database'},dst=/run/bench-url,readonly",
        "--env", "FSYNC_DATABASE_URL_FILE=/run/bench-url", "--env", "FSYNC_REQUIRE_NFS=true",
        api, "--data", "/files",
    ], 3)
    web_bin = wrapper("drive", [web, "--web", "/app/public"], 1)
    return api_bin, web_bin


def trial(args, tmp, db, images, build, study, link, number):
    tag = f"{study}-{link}-{number}-{build}"
    print(tag, flush=True)
    pg, endpoint = db
    name = "bench_" + secrets.token_hex(10)
    docker("exec", "-u", "postgres", pg, "createdb", name)
    (tmp / "database").write_text(f"{endpoint}/{name}?sslmode=disable\n")
    report = tmp / "trial.jsonl"
    with ExitStack() as cleanup:
        api, web = launchers(tmp, args.volume, images, name, cleanup)
        # Start with no inherited deployment or benchmark configuration.
        env = {k: v for k, v in os.environ.items() if not k.startswith(("DRIVE_", "FSYNC_"))}
        if "DRIVE_BROWSER_PATH" in os.environ:
            env["DRIVE_BROWSER_PATH"] = os.environ["DRIVE_BROWSER_PATH"]
        env.update(
            DRIVE_BIN=api, DRIVE_BENCH_WEB_BIN=web, DRIVE_BENCH_NFS="1",
            DRIVE_BENCH_DATABASE_FILE=str(tmp / "database"), DRIVE_BENCH_DATA_ROOT=str(tmp),
            DRIVE_BENCH_FIRST=str(number), DRIVE_BENCH_NETWORKS=link,
            DRIVE_BENCH_MB="1,10,100,1000" if args.full else "1",
            DRIVE_BENCH_FILES=str(tmp / "inputs" / str(number)), DRIVE_BENCH_REPORT=str(report),
        )
        env[f"DRIVE_{study.upper()}_BENCH"] = "1"
        subprocess.run(
            ["node_modules/.bin/playwright", "test", "--workers=1", "--output", tmp / "test",
             f"tests/{study}-bench.spec.ts"], check=True, cwd=DRIVE, env=env,
        )
    records = [json.loads(line) for line in report.read_text().splitlines()]
    count = 4 if args.full and study == "transfer" else 1
    if len(records) != count or not all(
        (r["backend"], r["deployment"], r["profile"], r["network"], r["trial"])
        == ("postgres-nfs", "split", "disk", link, number) for r in records
    ):
        raise ValueError(f"Incomplete sample for {tag}")
    (args.out / (tag + ".jsonl")).write_bytes(report.read_bytes())
    report.unlink()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--volume", required=True, help="Existing disposable Docker NFS volume")
    parser.add_argument("--out", type=Path, required=True, help="New directory for measurements")
    parser.add_argument("--full", action="store_true", help="Run all 150 transfers, which takes hours")
    for version, pair in IMAGES.items():
        for service, ref in zip(("sync", "drive"), pair):
            parser.add_argument(f"--{version}-{service}", default=ref, help="Image pinned by digest")
    args = parser.parse_args()
    if not re.fullmatch(r"[a-zA-Z0-9][a-zA-Z0-9_.-]+", args.volume):
        parser.error("Use a Docker volume name")
    docker("volume", "inspect", "--format", "{{.Name}}", args.volume)
    images = {}
    for version in IMAGES:
        images[version] = [getattr(args, f"{version}_{service}") for service in ("sync", "drive")]
        for service, ref in zip(("sync", "drive"), images[version]):
            if not re.fullmatch(r"ghcr\.io/nutgood/" + service + r"@sha256:[0-9a-f]{64}", ref):
                parser.error(f"Pin the {service} image by its published digest")
    os.umask(0o077)
    args.out.mkdir()
    for ref in dict.fromkeys(images["before"] + images["after"]):
        if not docker("image", "ls", "--quiet", ref):
            docker("pull", ref)
    (args.out / "images.json").write_text(json.dumps(images, indent=2) + "\n")
    links = ("local", "fiber", "remote", "home", "mobile") if args.full else ("local",)
    with tempfile.TemporaryDirectory() as folder, ExitStack() as cleanup:
        tmp = Path(folder)
        db = database(tmp, cleanup)
        for i, link in enumerate(links):
            for number in range(1, 4 if args.full else 2):
                order = ("before", "after") if (number + i) % 2 else ("after", "before")
                for study in ("transfer", "selection"):
                    for build in order:
                        trial(args, tmp, db, images[build], build, study, link, number)
    export(args.out, args.full)
    print(f"Verified transfers in {args.out}")


def export(out, full):
    runs = {"before": [], "after": []}
    for study in ("transfer", "selection"):
        paths = {v: sorted(out.glob(f"{study}-*-{v}.jsonl")) for v in runs}
        for version, files in paths.items():
            if len(files) != (15 if full else 1):
                raise ValueError(f"Missing or extra {study} logs for {version}")
            runs[version].extend(files)
        if full:
            name = f"split-{study}s"
            command = [sys.executable, RECORDER, name, *paths["after"], "--before", *paths["before"]]
            (out / (name + ".csv")).write_bytes(subprocess.check_output(command))
    with tempfile.TemporaryDirectory() as folder:
        before, after = (Path(folder) / (version + ".jsonl") for version in runs)
        for version, file in (("before", before), ("after", after)):
            file.write_bytes(b"".join(log.read_bytes() for log in runs[version]))
        subprocess.run(
            ["node", DRIVE / "tests/benchmark/compare.mjs", before, after,
             "--html", out / "comparison.html", "--releases", out / "images.json"],
            check=True,
        )


if __name__ == "__main__":
    main()
