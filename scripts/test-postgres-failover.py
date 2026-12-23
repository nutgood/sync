#!/usr/bin/env python3
"""Exercise promotion or a stalled standby on an isolated synchronous pair.

Requires a local Docker engine, Python 3.10+ and the Rust test toolchain.
Install boto3 for the object storage promotion drill.
Uses only its own randomly named containers and network. Does not accept an
existing endpoint. Ports are bound to loopback and secrets are temporary.
"""

import argparse
import contextlib
import json
import os
import secrets
import select
import socket
import socketserver
import subprocess
import tempfile
import threading
import time
import urllib.request
from pathlib import Path

POSTGRES = "postgres:19"
OBJECTS = "rustfs/rustfs:1.1.0"
ROOT = Path(__file__).resolve().parents[1]


class Session(socketserver.BaseRequestHandler):
    def handle(self):
        port = self.server.target
        if port is None:
            return
        with (
            contextlib.suppress(OSError),
            socket.create_connection(("127.0.0.1", port), 3) as db,
        ):
            app = self.request
            for sock in (db, app):
                sock.setsockopt(socket.IPPROTO_TCP, socket.TCP_NODELAY, 1)
                sock.settimeout(10)
            while True:
                if port == self.server.original and self.server.stalled:
                    # A proxy keeps the old client socket open but stops
                    # passing traffic. The application must time itself out.
                    self.server.finished.wait(90)
                    return
                ready, _, _ = select.select([db, app], [], [], 0.05)
                for src in ready:
                    data = src.recv(131072)
                    if not data:
                        return
                    (db if src is app else app).sendall(data)


class Endpoint(socketserver.ThreadingTCPServer):
    daemon_threads = True
    request_queue_size = 256

    def __init__(self, primary):
        self.original = self.target = primary
        self.stalled = False
        self.finished = threading.Event()
        super().__init__(("127.0.0.1", 0), Session)


def docker(*args, check=True, quiet=False):
    return subprocess.run(
        ["docker", *map(str, args)],
        check=check,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.DEVNULL if quiet else None,
    ).stdout.strip()


def wait_for(label, check, seconds=60):
    until = time.monotonic() + seconds
    while time.monotonic() < until:
        if check():
            return
        time.sleep(0.1)
    raise TimeoutError(label)


def sql(node, query, check=True):
    return docker(
        "exec",
        node,
        "psql",
        "-XAt",
        "-v",
        "ON_ERROR_STOP=1",
        "-U",
        "postgres",
        "-c",
        query,
        check=check,
        quiet=not check,
    )


def test_binary():
    built = subprocess.check_output(
        [
            "cargo",
            "test",
            "--locked",
            "--release",
            "-p",
            "fsync-server",
            "--test",
            "failover",
            "--no-run",
            "--message-format=json-render-diagnostics",
        ],
        cwd=ROOT,
        text=True,
    )
    return next(
        obj["executable"]
        for obj in map(json.loads, built.splitlines())
        if obj.get("executable") and obj["target"]["name"] == "failover"
    )


def provision_s3(tmp, container):
    import boto3
    from botocore.config import Config

    access, secret = secrets.token_hex(22), secrets.token_hex(22)
    (tmp / "s3.env").write_text(
        f"RUSTFS_ACCESS_KEY={access}\nRUSTFS_SECRET_KEY={secret}\n"
        "RUSTFS_CONSOLE_ENABLE=false\nRUSTFS_VOLUMES=/data\nRUSTFS_OBS_LOGGER_LEVEL=error\n"
    )
    (tmp / "access").write_text(access)
    (tmp / "secret").write_text(secret)
    _, s3_port = container("objects", 9000, "s3.env", OBJECTS)
    endpoint = f"http://127.0.0.1:{s3_port}"

    def healthy():
        try:
            with urllib.request.urlopen(endpoint + "/health", timeout=2) as response:
                return response.status == 200
        except OSError:
            return False

    wait_for("object storage", healthy)
    s3 = boto3.client(
        "s3",
        aws_access_key_id=access,
        aws_secret_access_key=secret,
        endpoint_url=endpoint,
        region_name="us-east-1",
        config=Config(s3={"addressing_style": "path"}, proxies={}),
    )
    s3.create_bucket(Bucket="drill-test")

    return {
        "FSYNC_TEST_S3_ENDPOINT": endpoint,
        "FSYNC_TEST_S3_BUCKET": "drill-test",
        "FSYNC_TEST_S3_PREFIX": "testing",
        "FSYNC_TEST_S3_REGION": "us-east-1",
        "FSYNC_TEST_S3_ACCESS_KEY_ID_FILE": str(tmp / "access"),
        "FSYNC_TEST_S3_SECRET_ACCESS_KEY_FILE": str(tmp / "secret"),
        "FSYNC_TEST_S3_ALLOW_HTTP": "true",
    }


def provision(tmp, cleanup, partitions, files):
    network = "sync-drill-" + secrets.token_hex(7)
    docker("network", "create", network)
    cleanup.callback(docker, "network", "rm", network)

    def container(alias, port, envfile, *args):
        name = f"{network}-{alias}"
        node = docker(
            "run",
            "--detach",
            "--name",
            name,
            "--network",
            network,
            "--network-alias",
            alias,
            "-p",
            f"127.0.0.1::{port}",
            "--env-file",
            tmp / envfile,
            *args,
        )
        cleanup.callback(docker, "rm", "--force", "--volumes", node)
        bound = docker("port", node, f"{port}/tcp")
        assert bound.startswith("127.0.0.1:")
        return node, int(bound.split(":")[1])

    password = secrets.token_hex(22)
    (tmp / "pg.env").write_text(
        f"POSTGRES_PASSWORD={password}\nPGPASSWORD={password}\n"
    )
    storage = {} if files else provision_s3(tmp, container)

    locks = max(128, 4 * partitions + 32)
    primary, old = container(
        "primary",
        5432,
        "pg.env",
        POSTGRES,
        "-c",
        f"max_locks_per_transaction={locks}",
    )
    wait_for(
        "initial primary",
        lambda: docker(
            "exec",
            primary,
            "pg_isready",
            "-h",
            "127.0.0.1",
            "-U",
            "postgres",
            check=False,
            quiet=True,
        ).endswith("accepting connections"),
    )
    subnet = docker(
        "network", "inspect", network, "--format", "{{(index .IPAM.Config 0).Subnet}}"
    )
    docker(
        "exec",
        "-e",
        f"subnet={subnet}",
        primary,
        "sh",
        "-euc",
        'echo "host replication postgres $subnet scram-sha-256" >> "$PGDATA/pg_hba.conf"',
    )
    sql(primary, "select pg_reload_conf()")
    sql(primary, "create database drill")
    standby, new = container(
        "standby",
        5432,
        "pg.env",
        "--entrypoint",
        "bash",
        POSTGRES,
        "-euc",
        'install -d -m700 -o postgres -g postgres "$PGDATA"\n'
        'gosu postgres pg_basebackup -D "$PGDATA" -R -X stream -c fast '
        '-d "host=primary user=postgres application_name=copy1"\n'
        f'exec gosu postgres postgres -D "$PGDATA" -c max_locks_per_transaction={locks}',
    )
    streaming = "select sync_state from pg_stat_replication where state='streaming' and application_name='copy1'"
    wait_for("streaming standby", lambda: sql(primary, streaming) == "async")
    sql(primary, "alter system set synchronous_standby_names='FIRST 1 (copy1)'")
    sql(primary, "select pg_reload_conf()")
    wait_for("synchronous standby", lambda: sql(primary, streaming) == "sync")
    assert sql(primary, "show synchronous_commit") == "on"
    assert sql(standby, "select pg_is_in_recovery()") == "t"

    proxy = cleanup.enter_context(Endpoint(old))
    threading.Thread(target=proxy.serve_forever, daemon=True).start()
    cleanup.callback(proxy.shutdown)
    cleanup.callback(proxy.finished.set)
    uri = tmp / "database.url"
    uri.write_text(
        f"postgresql://postgres:{password}@127.0.0.1:{proxy.server_address[1]}/drill?sslmode=disable\n"
    )
    env = {k: v for k, v in os.environ.items() if not k.startswith("FSYNC_")}
    env.update(
        FSYNC_TEST_FAILOVER_DIR=str(tmp),
        FSYNC_TEST_DATABASE_URL_FILE=str(uri),
        FSYNC_TEST_DATABASE_PARTITIONS=str(partitions),
        **storage,
    )
    return primary, standby, new, proxy, env, streaming


def stalled_standby(tmp, primary, standby, clients, streaming):
    def waiting():
        if clients.poll() is not None:
            raise RuntimeError("clients exited before timing out")
        return (tmp / "timed-out").exists()

    pending = (
        "select count(*) from pg_stat_activity where datname='drill' "
        "and wait_event_type='IPC' and wait_event='SyncRep'"
    )
    docker("pause", standby)
    try:
        (tmp / "paused").touch()
        wait_for("replication wait", lambda: int(sql(primary, pending)) > 0)
        print("File written, waiting for the client-side database deadline", flush=True)
        wait_for("uncertain upload", waiting, 165)
        count = int(sql(primary, pending))
        if count != 1:
            raise RuntimeError(f"expected one stalled commit, got {count}")
    finally:
        docker("unpause", standby)
    wait_for("active standby", lambda: sql(primary, streaming) == "sync")
    wait_for("all commits", lambda: int(sql(primary, pending)) == 0)
    (tmp / "resumed").touch()
    if clients.wait(timeout=45) != 0:
        raise RuntimeError("file integrity checks failed")
    result = json.loads((tmp / "result.json").read_text())
    result.update(pending_commits=count)
    return result


def run(args):
    binary = args.test_bin or test_binary()
    with (
        tempfile.TemporaryDirectory(prefix="sync-drill-") as directory,
        contextlib.ExitStack() as cleanup,
    ):
        tmp = Path(directory)
        primary, standby, new, proxy, env, streaming = provision(
            tmp, cleanup, args.partitions, args.files
        )
        print("Starting signed clients on the synchronous pair", flush=True)
        clients = subprocess.Popen(
            [
                binary,
                "--ignored",
                "--nocapture",
                "--exact",
                "files::pending_commit_keeps_file"
                if args.files
                else "promotion_preserves_acknowledged_writes",
            ],
            env=env,
        )
        try:

            def writing():
                if clients.poll() is not None:
                    raise RuntimeError("clients exited before the fault")
                return (tmp / "writing").exists()

            wait_for("client traffic", writing)
            assert sql(primary, streaming) == "sync"
            if args.files:
                result = stalled_standby(tmp, primary, standby, clients, streaming)
                result.update(partitions=args.partitions)
            else:
                started = time.monotonic()
                if args.stall:
                    proxy.stalled = True
                    time.sleep(0.2)
                proxy.target = None
                docker("kill", "--signal=KILL", primary)
                if docker("inspect", "-f", "{{.State.Running}}", primary) != "false":
                    raise RuntimeError(
                        "former primary still running, refusing to promote"
                    )
                docker(
                    "exec",
                    "-u",
                    "postgres",
                    standby,
                    "sh",
                    "-euc",
                    'pg_ctl promote -D "$PGDATA" -t 30 -w',
                )
                assert sql(standby, "select pg_is_in_recovery()") == "f"
                proxy.target = new
                (tmp / "promoted").touch()
                promoted = round((time.monotonic() - started) * 1000)
                print(
                    f"Standby promoted in {promoted} ms including fencing", flush=True
                )
                if clients.wait(timeout=125) != 0:
                    raise RuntimeError("signed client checks failed")
                result = json.loads((tmp / "result.json").read_text())
                assert result["verified"] == result["acknowledged"]
                result.update(
                    promotion_ms=promoted, stall=args.stall, partitions=args.partitions
                )
            if args.output:
                with args.output.open("x") as f:
                    print(json.dumps(result), file=f)
            print(json.dumps(result), flush=True)
        finally:
            if clients.poll() is None:
                clients.kill()
                clients.wait()


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    mode = parser.add_mutually_exclusive_group()
    mode.add_argument(
        "--files",
        action="store_true",
        help="hold a file-backed upload in synchronous commit past its I/O deadline",
    )
    mode.add_argument(
        "--stall",
        action="store_true",
        help="keep stale TCP sockets open during promotion",
    )
    parser.add_argument(
        "--partitions", type=int, default=1, choices=[2**n for n in range(9)]
    )
    parser.add_argument("--output", type=Path, help="new file for the JSON result")
    parser.add_argument(
        "--test-bin", type=Path, help="use a previously built failover test executable"
    )
    run(parser.parse_args())
