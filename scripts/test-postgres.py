#!/usr/bin/env python3
"""Run the ignored PostgreSQL tests, each against its own new database.

Requires Docker, boto3 and the Rust test toolchain. The containers are
temporary and bound to loopback. No existing endpoint is accepted.

The shared test inventory covers both the default and FoundationDB
builds. Missing entries stop the run before storage starts.
"""

import argparse
import contextlib
import json
import os
from pathlib import Path
import secrets
import subprocess
import tempfile
import time

from drill_inventory import ignored, select
from drill_support import ROOT, containers, docker, provision_s3, timeout_output, wait_for


def start_database(tmp, container):
    """Start PostgreSQL and return a function that creates a new database."""
    password = secrets.token_hex(24)
    (tmp / "postgres.env").write_text(f"POSTGRES_PASSWORD={password}\n")
    node, port = container(
        "db", 5432, "postgres.env", "postgres:19",
        "-c", "max_connections=300", "-c", "max_locks_per_transaction=256",
    )
    wait_for("PostgreSQL", lambda: "accepting connections" in docker(
        "exec", node, "pg_isready", "-h", "127.0.0.1", "-U", "postgres", check=False, quiet=True,
    ))

    def create(name):
        docker("exec", node, "createdb", "-U", "postgres", name)
        uri = tmp / name
        uri.write_text(f"postgresql://postgres:{password}@127.0.0.1:{port}/{name}?sslmode=disable\n")
        return uri

    return create


def check(tests, groups, create, storage):
    env = {k: v for k, v in os.environ.items() if not k.startswith(("FSYNC_", "DRIVE_", "AWS_"))}
    failed = []
    cases = [(name, {}) for name in groups["database"]]
    cases += [(name, storage) for name in groups["cluster"]]
    for number, (name, extra) in enumerate(cases):
        executable, case = tests[name]
        scoped = dict(env, **extra, FSYNC_TEST_DATABASE_URL_FILE=str(create(f"test_{number}")))
        if extra:
            scoped["FSYNC_TEST_S3_PREFIX"] = f"check/{secrets.token_hex(12)}"
        started = time.monotonic()
        try:
            result = subprocess.run(
                [executable, "--ignored", "--exact", case, "--nocapture"], env=scoped, cwd=ROOT, text=True,
                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=180,
            )
            output = result.stdout
            passed = result.returncode == 0 and "1 passed;" in output
        except subprocess.TimeoutExpired as error:
            passed, output = False, f"{error}\n{timeout_output(error)}"
        print(f"{'ok' if passed else 'FAILED'} {name} ({time.monotonic() - started:.1f}s)", flush=True)
        if not passed:
            print(output, flush=True)
            failed.append(name)
    if failed:
        raise SystemExit("Failed PostgreSQL tests: " + ", ".join(failed))
    print(f"{len(cases)} PostgreSQL tests passed")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--list", action="store_true", help="check and print the selection, then exit")
    args = parser.parse_args()
    tests = ignored()
    groups = select(tests)
    if args.list:
        print(json.dumps(groups, indent=2))
        return
    with (
        tempfile.TemporaryDirectory(prefix="sync-postgres-") as directory,
        contextlib.ExitStack() as cleanup,
    ):
        tmp = Path(directory)
        _, container = containers(tmp, cleanup)
        create = start_database(tmp, container)
        check(tests, groups, create, provision_s3(tmp, container))


if __name__ == "__main__":
    main()
