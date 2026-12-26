#!/usr/bin/env python3
"""Exercise two Drive servers, lost S3 acknowledgements and paired PostgreSQL recovery.

Requires a built Drive binary and combined web assets, Chromium, Docker and boto3.
The only databases and buckets touched are created inside this test.
"""
import argparse
from contextlib import ExitStack
import hashlib
import json
import os
from pathlib import Path
import re
import secrets
import signal
import subprocess
import tempfile
import time

import boto3
from botocore.config import Config
from drill_support import ROOT, await_client, containers, docker, provision_s3, wait_for

BUCKET = "drill-test"


def body(client, key):
    return client.get_object(Bucket=BUCKET, Key=key)["Body"].read()


def keys(client):
    return sorted(
        row["Key"] for page in client.get_paginator("list_objects_v2").paginate(Bucket=BUCKET)
        for row in page.get("Contents", [])
    )


def checkpoint(tmp, db, client):
    """All processes and outside writers are stopped for the entire copy."""
    start = time.monotonic()
    dump = tmp / "database.dump"
    with dump.open("xb") as stream:
        subprocess.run([
            "docker", "exec", db, "pg_dump", "-U", "postgres", "-Fc",
            "--no-unlogged-table-data", "source",
        ], stdout=stream, check=True)
    snapshot = {}
    for i, key in enumerate(keys(client)):
        path = tmp / f"object-{i}"
        data = body(client, key)
        path.write_bytes(data)
        snapshot[key] = path, hashlib.sha256(data).digest()
    assert keys(client) == sorted(snapshot)
    print(f"Saved {len(snapshot)} objects and PostgreSQL in {time.monotonic()-start:.2f}s", flush=True)
    start = time.monotonic()
    # Use a new database. Restore the object set into the original location
    # in the disposable container to exercise the real volume identity check.
    docker("exec", db, "createdb", "-U", "postgres", "restored")
    with dump.open("rb") as stream:
        subprocess.run([
            "docker", "exec", "-i", db, "pg_restore", "-U", "postgres",
            "--exit-on-error", "--single-transaction", "-d", "restored",
        ], stdin=stream, check=True)
    for key in snapshot:
        client.delete_object(Bucket=BUCKET, Key=key)
    assert not keys(client)
    for key, (path, digest) in snapshot.items():
        client.put_object(Bucket=BUCKET, Key=key, Body=path.read_bytes())
        if hashlib.sha256(body(client, key)).digest() != digest:
            raise RuntimeError("Object restore mismatch")
    assert keys(client) == sorted(snapshot)
    print(f"Restored and verified the pair in {time.monotonic()-start:.2f}s", flush=True)


def stop_group(proc):
    if proc.poll() is None:
        os.killpg(proc.pid, signal.SIGTERM)
        try:
            proc.wait(timeout=12)
        except subprocess.TimeoutExpired:
            os.killpg(proc.pid, signal.SIGKILL)
            proc.wait()


def exercise(tmp, db, client, connection, proc):
    def stage(name, seconds):
        await_client(tmp, proc, name + ".requested", seconds)

    def resume(name):
        (tmp / (name + ".done")).touch()

    def space(pattern):
        ids = [m[1] for key in keys(client)
               if (m := re.fullmatch(r"paired/spaces/([0-9a-f]{32})/files/" + pattern, key))]
        if len(ids) != 1:
            raise RuntimeError("Expected exactly one matching space")
        return ids[0]

    stage("external", 180)
    home = space("Handoff[.]txt")
    vault = space("[0-9a-f]{64}[.]fsync")
    assert home != vault
    (tmp / "spaces.json").write_text(json.dumps(dict(home=home, vault=vault)))
    root = f"paired/spaces/{home}/files/"
    assert body(client, root + "Handoff.txt") == b"Write acknowledged only by S3"
    client.put_object(Bucket=BUCKET, Key=root + "External.txt", Body=b"Recovered by the second publisher")
    resume("external")
    stage("restore", 245)
    assert sorted(k[len(root):] for k in keys(client) if k.startswith(root)) == [
        "External.txt", "Handoff.txt", "Original.bin",
    ]
    assert all("Confidential.bin" not in k for k in keys(client))
    checkpoint(tmp, db, client)
    connection("restored")
    resume("restore")
    stage("edit", 100)
    client.put_object(Bucket=BUCKET, Key=root + "Restored.txt", Body=b"Created after restoring the pair")
    resume("edit")
    if proc.wait(timeout=130) != 0:
        raise RuntimeError("Fresh browser did not verify the restored files")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--bin", type=Path, default=ROOT / "target/release/drive")
    parser.add_argument("--handoff", choices=("e2ee", "plaintext"),
                        help="Test browser continuity across replicas with this home profile "
                             "instead of the publication and restore drill")
    args = parser.parse_args()
    web = ROOT / "drive"
    if not (web / "dist/index.html").is_file():
        parser.error("Build the combined web app before starting the drill")
    binary = args.bin.resolve(strict=True)
    with tempfile.TemporaryDirectory(prefix="drive-recovery-") as directory, ExitStack() as cleanup:
        tmp = Path(directory)
        _, container = containers(tmp, cleanup)
        password = secrets.token_hex(24)
        (tmp / "db.env").write_text(f"POSTGRES_PASSWORD={password}\n")
        db, port = container("postgres", 5432, "db.env", "postgres:19")
        wait_for("PostgreSQL", lambda: "accepting connections" in docker(
            "exec", db, "pg_isready", "-h", "127.0.0.1", "-U", "postgres",
            check=False, quiet=True,
        ))
        docker("exec", db, "createdb", "-U", "postgres", "source")
        uri = tmp / "database-url"

        def connection(name):
            uri.write_text(f"postgresql://postgres:{password}@127.0.0.1:{port}/{name}?sslmode=disable\n")

        connection("source")
        fixture = provision_s3(tmp, container)
        client = boto3.client(
            "s3",
            endpoint_url=fixture["FSYNC_TEST_S3_ENDPOINT"],
            aws_access_key_id=(tmp / "access").read_text(),
            aws_secret_access_key=(tmp / "secret").read_text(),
            region_name="us-east-1",
            config=Config(s3={"addressing_style": "path"}, proxies={}),
        )
        env = {k: v for k, v in os.environ.items() if not k.startswith(("DRIVE_", "FSYNC_", "AWS_"))}
        if "DRIVE_BROWSER_PATH" in os.environ:
            env["DRIVE_BROWSER_PATH"] = os.environ["DRIVE_BROWSER_PATH"]
        env.update(
            fixture, DRIVE_BIN=str(binary), FSYNC_TEST_PROFILE=args.handoff or "plaintext",
            DRIVE_TEST_CLUSTER_DATABASE_FILE=str(uri),
        )
        if args.handoff:
            spec = "tests/replicas.spec.ts"
        else:
            spec = "tests/space-recovery.spec.ts"
            env["DRIVE_TEST_SPACE_RECOVERY"] = str(tmp)
        proc = subprocess.Popen([
            "node_modules/.bin/playwright", "test", "--workers=1",
            "--output", tmp / "results", spec,
        ], cwd=web, env=env, start_new_session=True)
        cleanup.callback(stop_group, proc)
        if args.handoff:
            if proc.wait(timeout=300):
                raise RuntimeError("Browser handoff failed")
        else:
            exercise(tmp, db, client, connection, proc)


if __name__ == "__main__":
    main()
