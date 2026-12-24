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


def wait_database(node):
    wait_for(
        "PostgreSQL starting",
        lambda: docker(
            "exec",
            node,
            "pg_isready",
            "-h",
            "127.0.0.1",
            "-U",
            "postgres",
            check=False,
            quiet=True,
        ).endswith("accepting connections"),
    )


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
    wait_database(primary)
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
        'test -s "$PGDATA/PG_VERSION" || gosu postgres pg_basebackup -D "$PGDATA" -R -X stream -c fast '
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
    return primary, standby, new, proxy, env, streaming, container


def stop_primary(primary, proxy):
    proxy.target = None
    docker("kill", "--signal=KILL", primary)
    if docker("inspect", "-f", "{{.State.Running}}", primary) != "false":
        raise RuntimeError("former primary still running, refusing to promote")


def promote(tmp, standby, new, proxy):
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


def await_client(tmp, clients, stage, seconds=45):
    def requested():
        if clients.poll() is not None:
            raise RuntimeError(f"clients exited before {stage}")
        return (tmp / stage).exists()

    wait_for(stage, requested, seconds)


def client_result(tmp, clients):
    if clients.wait(timeout=45) != 0:
        raise RuntimeError("file integrity checks failed")
    return json.loads((tmp / "result.json").read_text())


PENDING = (
    "select count(*) from pg_stat_activity where datname='drill' "
    "and wait_event_type='IPC' and wait_event='SyncRep'"
)


def restart_database(node):
    docker("start", node)
    wait_database(node)
    port = docker("port", node, "5432/tcp")
    assert port.startswith("127.0.0.1:")
    return int(port.split(":")[1])


def restart_before_promotion(tmp, primary, standby, clients, proxy):
    # Stop rather than pause. Buffered WAL can otherwise reach the standby
    # when it resumes, even after the first primary has stopped.
    docker("stop", "-t", "15", standby)
    (tmp / "paused").touch()
    wait_for("staged expiry commit", lambda: sql(primary, PENDING) == "1")
    stop_primary(primary, proxy)
    await_client(tmp, clients, "interrupted")
    proxy.target = restart_database(primary)
    (tmp / "restarted").touch()
    await_client(tmp, clients, "deleting")
    wait_for("deletion commit", lambda: sql(primary, PENDING) == "1", 20)
    (tmp / "waiting").touch()
    await_client(tmp, clients, "retained")
    stop_primary(primary, proxy)
    new = restart_database(standby)
    promote(tmp, standby, new, proxy)
    return client_result(tmp, clients)


def switch_database(tmp, primary, clients, proxy, container, partitions):
    # A separate logical copy gives the test two endpoints without ever
    # promoting an unfenced standby. Only a read stays open on the source.
    target, port = container(
        "copy",
        5432,
        "pg.env",
        POSTGRES,
        "-c",
        f"max_locks_per_transaction={max(128, 4 * partitions + 32)}",
    )
    wait_database(target)
    sql(target, "create database drill")
    docker(
        "exec",
        target,
        "bash",
        "-euc",
        "set -o pipefail; pg_dump -U postgres -h primary drill "
        "| psql -qX -U postgres -v ON_ERROR_STOP=1 -d drill",
    )
    pooled = "datname='drill' and application_name='fsync-v4'"
    active = f"select count(*) from pg_stat_activity where {pooled} and state='idle in transaction'"
    assert sql(primary, active) == "1"
    proxy.target = port
    # Recycle only idle connections in this test's own disposable database.
    # Its coordinator and the checked-out read are still on the old endpoint.
    sql(
        primary,
        f"select pg_terminate_backend(pid) from pg_stat_activity where {pooled} and state='idle'",
    )
    (tmp / "switched").touch()
    await_client(tmp, clients, "probed")
    coordinator = (
        "select count(*) from pg_stat_activity where datname='drill' "
        "and application_name='fsync-coordination'"
    )
    wait_for("fresh file server admission", lambda: sql(target, coordinator) == "1", 15)
    assert sql(primary, coordinator) == "0" and sql(primary, active) == "1"
    (tmp / "admitted").touch()
    return client_result(tmp, clients)


def stalled_standby(tmp, primary, standby, clients, streaming):
    docker("pause", standby)
    try:
        (tmp / "paused").touch()
        wait_for("replication wait", lambda: int(sql(primary, PENDING)) > 0)
        print("File written, waiting for the client-side database deadline", flush=True)
        await_client(tmp, clients, "timed-out", 165)
        count = int(sql(primary, PENDING))
        if count != 1:
            raise RuntimeError(f"expected one stalled commit, got {count}")
    finally:
        docker("unpause", standby)
    wait_for("active standby", lambda: sql(primary, streaming) == "sync")
    wait_for("all commits", lambda: int(sql(primary, PENDING)) == 0)
    (tmp / "resumed").touch()
    result = client_result(tmp, clients)
    result.update(pending_commits=count)
    return result


def run(args):
    binary = args.test_bin or test_binary()
    with (
        tempfile.TemporaryDirectory(prefix="sync-drill-") as directory,
        contextlib.ExitStack() as cleanup,
    ):
        tmp = Path(directory)
        files = args.files or args.files_restart or args.files_switch
        primary, standby, new, proxy, env, streaming, container = provision(
            tmp, cleanup, args.partitions, files
        )
        if args.files_restart:
            case = "files::restart_before_promotion_keeps_file"
        elif args.files_switch:
            case = "files::old_checkout_cannot_rejoin_after_switch"
        elif args.files:
            case = "files::pending_commit_keeps_file"
        else:
            case = "promotion_preserves_acknowledged_writes"
        print("Starting signed clients on the synchronous pair", flush=True)
        clients = subprocess.Popen(
            [
                binary,
                "--ignored",
                "--nocapture",
                "--exact",
                case,
            ],
            env=env,
        )
        try:
            await_client(tmp, clients, "writing", 60)
            assert sql(primary, streaming) == "sync"
            if args.files_restart:
                result = restart_before_promotion(tmp, primary, standby, clients, proxy)
            elif args.files_switch:
                result = switch_database(
                    tmp, primary, clients, proxy, container, args.partitions
                )
            elif args.files:
                result = stalled_standby(tmp, primary, standby, clients, streaming)
            else:
                started = time.monotonic()
                if args.stall:
                    proxy.stalled = True
                    time.sleep(0.2)
                stop_primary(primary, proxy)
                promote(tmp, standby, new, proxy)
                promoted = round((time.monotonic() - started) * 1000)
                print(
                    f"Standby promoted in {promoted} ms including fencing", flush=True
                )
                if clients.wait(timeout=125) != 0:
                    raise RuntimeError("signed client checks failed")
                result = json.loads((tmp / "result.json").read_text())
                assert result["verified"] == result["acknowledged"]
                result.update(promotion_ms=promoted, stall=args.stall)
            result.update(partitions=args.partitions, case=case)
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
        "--files-restart",
        action="store_true",
        help="recover an unreplicated staged expiry before promoting the standby",
    )
    mode.add_argument(
        "--files-switch",
        action="store_true",
        help="route a file server to a restored copy with an old read checked out",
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
