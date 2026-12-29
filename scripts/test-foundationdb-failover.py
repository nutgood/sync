#!/usr/bin/env python3
"""Test log loss, restart and paired restore on disposable FDB + S3.

Requires the FoundationDB 7.4 client and server tools, a local Docker
engine, Python with boto3, and Rust with the native client installed.
All processes, files and objects are created here. Every address is on
loopback. Local processes model zones, not independent physical machines.
"""

import argparse
import contextlib
import hashlib
import json
import os
import secrets
import signal
import subprocess
import tempfile
import time
from pathlib import Path

from fdb_support import Cluster, reserved_addresses, stop
from drill_support import (
    ROOT,
    await_client,
    containers,
    provision_s3,
    test_binary,
)


def clients(binary, env, case, cleanup):
    proc = subprocess.Popen([binary, "--ignored", "--exact", case, "--nocapture"], env=env)
    cleanup.callback(stop, proc)
    return proc


def failover(root, cluster, binary, env, cleanup):
    print("Running signed clients against seven processes", flush=True)
    test = clients(binary, env, "promotion_preserves_acknowledged_writes", cleanup)
    await_client(root, test, "writing", 90)
    start = time.monotonic()
    address, old_id = cluster.lose_log()
    (root / "lost-one").touch()
    await_client(root, test, "continued", 45)
    survived = round(1000 * (time.monotonic() - start))
    print(f"100 acknowledgements after log loss in {survived} ms", flush=True)
    cluster.start()
    cluster.wait_healthy()
    details = cluster.status()["cluster"]
    if not any(
        p["address"] == address and p["locality"]["processid"] != old_id
        for p in details["processes"].values()
    ):
        raise RuntimeError("failed server was not replaced")
    fully_replicated = details["data"]["state"]["min_replicas_remaining"]
    (root / "stopping").touch()
    await_client(root, test, "stop-armed", 15)
    cluster.crash()
    # Force loss of both admission sessions before allowing any new commit.
    time.sleep(9)
    (root / "promoted").touch()
    cluster.start()
    if test.wait(timeout=110):
        raise RuntimeError("signed client checks failed")
    result = json.loads((root / "result.json").read_text())
    result.update(
        hundred_acks_after_log_loss_ms=survived,
        replaced_storage=True, replicas_after_repair=fully_replicated,
    )
    if result["single_loss_ack_gap_ms"] is None:
        raise RuntimeError("missing single-process recovery interval")
    if any(result["offline_after_log_loss"]) or survived > 30_000:
        raise RuntimeError("a single storage loss exceeded the recovery budget")
    cluster.wait_healthy()
    return result


def copy_objects(env):
    import boto3
    from botocore.config import Config

    def option(name):
        return env["FSYNC_TEST_S3_" + name]

    client = boto3.client(
        "s3",
        endpoint_url=option("ENDPOINT"),
        aws_access_key_id=Path(option("ACCESS_KEY_ID_FILE")).read_text(),
        aws_secret_access_key=Path(option("SECRET_ACCESS_KEY_FILE")).read_text(),
        region_name=option("REGION"),
        config=Config(s3={"addressing_style": "path"}, proxies={}),
    )
    bucket = option("BUCKET")
    prefix = option("PREFIX") + "/"
    target = option("RESTORE_PREFIX") + "/"
    count = size = 0
    for page in client.get_paginator("list_objects_v2").paginate(Bucket=bucket, Prefix=prefix):
        for item in page.get("Contents", []):
            key = item["Key"]
            name = target + key.removeprefix(prefix)
            data = client.get_object(Bucket=bucket, Key=key)["Body"].read()
            client.put_object(Bucket=bucket, Key=name, Body=data)
            restored = client.get_object(Bucket=bucket, Key=name)["Body"].read()
            if hashlib.sha256(data).digest() != hashlib.sha256(restored).digest():
                raise RuntimeError("object copy changed in transit")
            count += 1
            size += len(data)
    if count < 2:
        raise RuntimeError("missing payloads or volume marker")
    return {"objects": count, "ciphertext_and_marker_bytes": size}


def restore(root, source, binary, env, cleanup):
    destination = Cluster(root / "restore", cleanup, 1)
    raw = Cluster(root / "import", cleanup, 1)
    # Exercise regression even with --restore-only. Both clusters are local
    # throwaways. The source has no connected API during this step.
    target = int(destination.cli("getversion")) + 2_000_000_000
    if int(source.cli("getversion")) < target:
        source.cli(f"advanceversion {target}", timeout=30)
        source.wait_healthy()
    backup = root / "backup"
    backup.mkdir()
    env = dict(env)
    env.update(
        FSYNC_TEST_S3_PREFIX="to-back-up",
        FSYNC_TEST_S3_RESTORE_PREFIX="restored",
        FSYNC_TEST_FDB_PREFIX=secrets.token_hex(8),
        FSYNC_TEST_FDB_RESTORE=str(destination.file),
        FSYNC_TEST_FDB_IMPORT=str(raw.file),
        TMPDIR=str(root),
    )
    print("Starting independent API processes for paired backup", flush=True)
    with reserved_addresses(1) as held:
        env["FSYNC_TEST_RESTART_ADDR"] = next(iter(held))
    peer = clients(binary, env, "foundation::source_replica", cleanup)
    await_client(root, peer, "peer-ready", 45)
    test = clients(binary, env, "foundation::restore_foundationdb_and_objects", cleanup)
    await_client(root, test, "pause-peer", 60)
    peer.send_signal(signal.SIGSTOP)
    started = time.monotonic()
    await_client(root, test, "survived", 40)
    takeover_ms = round(1000 * (time.monotonic() - started))
    (root / "resume").touch()
    peer.send_signal(signal.SIGCONT)
    await_client(root, peer, "peer-back", 60)
    await_client(root, peer, "quiesced", 90)
    # The peer is now the only admitted leader. Skip graceful shutdown.
    stop(peer)
    quiesced = int(source.cli("getversion"))
    (root / "crashed").touch()
    await_client(root, test, "rejected", 30)
    print("Lower-clock raw import refused", flush=True)
    print("Backing up a crashed leader and a paired object prefix", flush=True)
    started = time.monotonic()
    agent = source.agent()
    subprocess.run(
        ["fdbbackup", "start", "-C", source.file, "-d", backup.as_uri(), "-w"],
        timeout=150, check=True, cwd=root,
    )
    stop(agent)
    # Keep the application stopped until the object marker and every
    # ciphertext object have been copied and independently read back.
    result = copy_objects(env)
    result.update(independent_apis=2, takeover_ms=takeover_ms, leader_killed=True)
    result["backup_ms"] = round(1000 * (time.monotonic() - started))
    started = time.monotonic()
    agent = destination.agent()
    (snapshot,) = backup.glob("backup-*")
    subprocess.run(
        ["fdbrestore", "start", "--dest-cluster-file", destination.file,
         "-r", snapshot.as_uri(), "-w"],
        timeout=150, check=True, cwd=root,
    )
    stop(agent)
    # The native restore raises the cluster clock automatically. Check
    # the barrier before allowing even one API to attach to the new copy.
    if int(destination.cli("getversion")) < quiesced:
        raise RuntimeError("native restoration did not advance the destination version")
    result["native_version_checked"] = True
    result["restore_ms"] = round(1000 * (time.monotonic() - started))
    (root / "restored").touch()
    if test.wait(timeout=130):
        raise RuntimeError("restored clients failed")
    result.update(json.loads((root / "restore.json").read_text()))
    return result


def build_checks(release):
    suites = {
        "fsync_server": [],
        "store_foundation": [],
        "storage_shared": ["replicas_race_duplicate_groups_and_preserve_one_mapping"],
        "realtime": [
            "resume_maximum_message_across_replicas",
            "reconnect::subscribe_while_appending_across_replicas",
            "live_cluster_realtime_across_replicas",
            "membership_refresh_queues_without_losing_subscribers",
        ],
    }
    cmd = ["cargo", "test", "--locked", "-p", "fsync-server", "--features", "foundationdb"]
    if release:
        cmd.append("--release")
    for suite in suites:
        cmd.extend(["--lib"] if suite == "fsync_server" else ["--test", suite])
    built = subprocess.check_output(
        [*cmd, "--no-run", "--message-format=json-render-diagnostics"], text=True, cwd=ROOT,
    )
    binaries = {
        obj["target"]["name"]: obj["executable"] for obj in map(json.loads, built.splitlines())
        if obj.get("executable")
    }
    checks = []
    for suite, names in suites.items():
        binary = binaries[suite]
        available = subprocess.check_output([binary, "--ignored", "--list"], text=True)
        cases = [line.removesuffix(": test") for line in available.splitlines() if line.endswith(": test")]
        if suite == "fsync_server":
            # Skip other databases and the explicitly sized benchmark.
            cases = [
                case for case in cases
                if case == "blob::s3::tests::live_foundationdb_and_s3" or (
                    case.startswith(("cluster::foundation::tests::", "store::foundation::engine::"))
                    and "::footprint::" not in case
                )
            ]
        if not cases or not set(names).issubset(cases):
            raise RuntimeError(f"missing conformance tests in {suite}")
        # The store suite creates a unique subspace in each test. Each API
        # case below needs its own independent metadata and object prefixes.
        checks.append((binary, names or cases))
    return checks


def conformance(checks, env, root):
    count = 0
    for binary, names in checks:
        for name in names:
            scoped = dict(
                env, FSYNC_TEST_FDB_PREFIX=secrets.token_hex(8),
                FSYNC_TEST_S3_PREFIX=f"check/{secrets.token_hex(12)}",
            )
            subprocess.run(
                [binary, "--ignored", "--exact", name],
                check=True, timeout=180, cwd=root, env=scoped,
            )
            count += 1
    return count


def run(args):
    binary = args.test_bin or test_binary("--features", "foundationdb")
    checks = build_checks(args.test_bin is None) if args.conformance else []
    with (
        tempfile.TemporaryDirectory(prefix="sync-fdb-") as directory,
        contextlib.ExitStack() as cleanup,
    ):
        root = Path(directory)
        _, container = containers(root, cleanup)
        storage = provision_s3(root, container)
        cluster = Cluster(root / "source", cleanup, 7)
        env = {
            k: v for k, v in os.environ.items()
            if not k.startswith(("FSYNC_", "FDB_TLS_", "FDB_CLUSTER_"))
        }
        env.update(
            FSYNC_TEST_FAILOVER_DIR=str(root),
            FSYNC_TEST_FDB_CLUSTER_FILE=str(cluster.file),
            FSYNC_TEST_FDB_PREFIX=secrets.token_hex(8),
            **storage,
        )
        result = {"processes": 7, "replication": "triple", "physical_hosts": 1}
        if not args.restore_only:
            result["failover"] = failover(root, cluster, binary, env, cleanup)
        if not args.failover_only:
            result["restore"] = restore(root, cluster, binary, env, cleanup)
        if checks:
            result["conformance_tests"] = conformance(checks, env, root)
        if args.output:
            with args.output.open("x") as out:
                print(json.dumps(result), file=out)
        print(json.dumps(result), flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--failover-only", action="store_true")
    modes.add_argument("--restore-only", action="store_true")
    parser.add_argument(
        "--conformance", action="store_true",
        help="also run store ordering, multipart, quota, concurrent upload and realtime tests",
    )
    parser.add_argument("--test-bin", type=Path, help="compiled failover integration test")
    parser.add_argument("--output", type=Path, help="new JSON result file")
    run(parser.parse_args())
