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
import shutil
import signal
import socket
import subprocess
import tempfile
import time
from pathlib import Path

from drill_support import (
    await_client,
    containers,
    provision_s3,
    test_binary,
    wait_for,
)


def stop(process):
    if process.poll() is None:
        process.kill()
    process.wait(timeout=15)


def local_addresses(count):
    with contextlib.ExitStack() as stack:
        items = []
        for _ in range(count):
            sock = stack.enter_context(socket.socket())
            sock.bind(("127.0.0.1", 0))
            items.append(f"127.0.0.1:{sock.getsockname()[1]}")
        return items


class Cluster:
    def __init__(self, directory, cleanup, count):
        self.root = directory
        self.root.mkdir()
        self.cleanup = cleanup
        self.hosts = local_addresses(count)
        self.file = self.root / "test.cluster"
        quorum = ",".join(self.hosts[:3])
        self.file.write_text(f"syncdrill:{secrets.token_hex(10)}@{quorum}\n")
        self.processes = {}
        self.start()
        redundancy = "triple" if count >= 7 else "single"
        self.cli(f"configure new {redundancy} ssd", timeout=45)
        self.wait_healthy()

    def cli(self, command, timeout=8):
        output = subprocess.check_output(
            ["fdbcli", "-C", self.file, "--timeout", str(timeout), "--exec", command],
            text=True,
            cwd=self.root,
            timeout=timeout + 5,
        )
        if "ERROR:" in output:
            raise RuntimeError(output)
        return output.strip()

    def status(self):
        return json.loads(self.cli("status json"))

    def wait_healthy(self):
        def ready():
            for proc in self.processes.values():
                if proc.poll() is not None:
                    raise RuntimeError("private fdbserver exited")
            try:
                state = self.status()
                cluster = state["cluster"]
                data = cluster["data"]["state"]
                minimum = 3 if len(self.hosts) >= 7 else 1
                return (
                    state["client"]["database_status"]["available"]
                    and data["healthy"]
                    and data["min_replicas_remaining"] >= minimum
                    and cluster["recovery_state"]["name"] == "fully_recovered"
                )
            except (KeyError, ValueError, subprocess.SubprocessError):
                return False

        wait_for("healthy local cluster", ready, seconds=180)

    def start(self):
        for index, address in enumerate(self.hosts):
            if address in self.processes and self.processes[address].poll() is None:
                continue
            root = self.root / str(index)
            data = root / "data"
            data.mkdir(parents=True, exist_ok=True)
            command = [
                "fdbserver", "-C", self.file, "-d", data, "-L", root, "-p", address,
                "--locality-zoneid", f"zone{index}",
                "--locality-machineid", f"machine{index}",
                "--logsize", "10MiB", "-m", "4GiB", "--cache-memory", "256MiB",
            ]
            process = subprocess.Popen(command, cwd=root)
            self.processes[address] = process
            self.cleanup.callback(stop, process)

    def lose_log(self):
        candidates = self.status()["cluster"]["processes"].values()
        # Prefer a non-coordinator, but placement can put all logs on
        # coordinators. Lose both log and storage files, including the ID.
        victim = min(
            (p for p in candidates
             if {"log", "storage"}.issubset(r["role"] for r in p["roles"])),
            key=lambda p: p["address"] in self.hosts[:3],
        )
        address = victim["address"]
        stop(self.processes[address])
        directory = self.root / str(self.hosts.index(address)) / "data"
        directory.rename(directory.with_name("lost"))
        return address, victim["locality"]["processid"]

    def crash(self):
        for process in self.processes.values():
            process.kill()
        for process in self.processes.values():
            process.wait(timeout=15)

    def agent(self):
        executable = shutil.which("backup_agent")
        if not executable:
            # Some packages install this mode of fdbbackup with a post-install link.
            executable = self.root / "backup_agent"
            executable.symlink_to(shutil.which("fdbbackup"))
        proc = subprocess.Popen([executable, "-C", self.file], cwd=self.root)
        self.cleanup.callback(stop, proc)
        return proc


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
        FSYNC_TEST_RESTART_ADDR=local_addresses(1)[0],
        TMPDIR=str(root),
    )
    print("Starting independent API processes for paired backup", flush=True)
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


def run(args):
    binary = args.test_bin or test_binary("--features", "foundationdb")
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
        if args.output:
            with args.output.open("x") as out:
                print(json.dumps(result), file=out)
        print(json.dumps(result), flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    modes = parser.add_mutually_exclusive_group()
    modes.add_argument("--failover-only", action="store_true")
    modes.add_argument("--restore-only", action="store_true")
    parser.add_argument("--test-bin", type=Path, help="compiled failover integration test")
    parser.add_argument("--output", type=Path, help="new JSON result file")
    run(parser.parse_args())
