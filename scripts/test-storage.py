#!/usr/bin/env python3
"""Run the managed space matrix with disposable storage. Requires Docker and boto3."""

import contextlib
import itertools
import json
import os
import secrets
import subprocess
import tempfile
from pathlib import Path

from drill_support import ROOT, containers, docker, provision_s3, wait_for


def binary():
    built = subprocess.check_output(
        [
            "cargo", "test", "--locked", "-p", "fsync-e2e", "--test", "e2e",
            "--no-run", "--message-format=json-render-diagnostics",
        ],
        cwd=ROOT,
        text=True,
    )
    return next(
        x["executable"]
        for x in map(json.loads, built.splitlines())
        if x.get("executable") and x["target"]["name"] == "e2e"
    )


def run():
    executable = binary()
    clean = {
        k: v
        for k, v in os.environ.items()
        if not k.startswith(("FSYNC_", "DRIVE_", "AWS_"))
    }
    subprocess.run([executable, "storage::managed_disk_"], env=clean, check=True)
    with contextlib.ExitStack() as cleanup:
        tmp = Path(cleanup.enter_context(tempfile.TemporaryDirectory()))
        _, container = containers(tmp, cleanup)
        password = secrets.token_hex(24)
        (tmp / "postgres.env").write_text(f"POSTGRES_PASSWORD={password}\n")
        db, port = container("db", 5432, "postgres.env", "postgres:19")
        wait_for(
            "PostgreSQL",
            lambda: "accepting connections" in docker(
                "exec", db, "pg_isready", "-h", "127.0.0.1", "-U", "postgres",
                check=False, quiet=True,
            ),
        )
        s3 = provision_s3(tmp, container)
        for metadata, backend in (("sqlite", "s3"), ("postgres", "disk"), ("postgres", "s3")):
            for mode, pool in itertools.product(("e2ee", "plaintext"), ("default", "named")):
                name = f"storage_{metadata}_{backend}_{mode}_{pool}"
                env = dict(clean, FSYNC_TEST_PROFILE=mode, FSYNC_TEST_POOL=pool)
                if metadata == "postgres":
                    docker("exec", db, "createdb", "-U", "postgres", name)
                    uri = tmp / name
                    uri.write_text(f"postgresql://postgres:{password}@127.0.0.1:{port}/{name}?sslmode=disable\n")
                    env["FSYNC_TEST_DATABASE_URL_FILE"] = str(uri)
                else:
                    env["FSYNC_TEST_S3_SQLITE"] = "true"
                if backend == "s3":
                    env.update(s3, FSYNC_TEST_S3_PREFIX=name)
                print(f"managed / {metadata} / {backend} / {mode} / {pool}", flush=True)
                subprocess.run(
                    [executable, "--ignored", "--exact", "storage::managed_external", "--nocapture"],
                    env=env, check=True,
                )


if __name__ == "__main__":
    run()
