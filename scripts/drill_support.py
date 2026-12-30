"""Local disposable storage for the signed failover and recovery tests."""

import json
import secrets
import subprocess
import time
import urllib.request
from pathlib import Path

OBJECTS = "rustfs/rustfs:1.1.0"
ROOT = Path(__file__).resolve().parents[1]


def e2e_binary(foundationdb):
    built = subprocess.check_output(
        [
            "cargo", "test", "--locked", "--test", "e2e",
            "--no-run", "--message-format=json-render-diagnostics",
            *(["-p", "fsync-e2e", "--features", "fsync-server/foundationdb"]
              if foundationdb else ["--workspace"]),
        ],
        cwd=ROOT,
        text=True,
    )
    return next(
        x["executable"]
        for x in map(json.loads, built.splitlines())
        if x.get("executable") and x["target"]["name"] == "e2e"
    )


def timeout_output(error):
    # TimeoutExpired can hold bytes even in text mode, cut off mid-character.
    output = error.stdout or ""
    return output.decode(errors="replace") if isinstance(output, bytes) else output


def run_exact(executable, case, *args, env, timeout=180):
    """Run one test by its full name. A renamed test matches nothing and exits successfully."""
    try:
        proc = subprocess.run(
            [executable, *args, "--exact", case, "--nocapture"],
            env=env, stdout=subprocess.PIPE, text=True, timeout=timeout,
        )
    except subprocess.TimeoutExpired as error:
        if output := timeout_output(error):
            print(output)
        print(f"{case} timed out after {timeout} seconds", flush=True)
        return False
    print(proc.stdout, flush=True)
    return proc.returncode == 0 and "1 passed;" in proc.stdout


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


def test_binary(*features, target="failover"):
    built = subprocess.check_output(
        [
            "cargo",
            "test",
            "--locked",
            "--release",
            "-p",
            "fsync-server",
            *features,
            "--test",
            target,
            "--no-run",
            "--message-format=json-render-diagnostics",
        ],
        cwd=ROOT,
        text=True,
    )
    return next(
        obj["executable"]
        for obj in map(json.loads, built.splitlines())
        if obj.get("executable") and obj["target"]["name"] == target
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


def await_client(tmp, clients, stage, seconds=45):
    def requested():
        if clients.poll() is not None:
            raise RuntimeError(f"clients exited before {stage}")
        return (tmp / stage).exists()

    wait_for(stage, requested, seconds)


def containers(tmp, cleanup):
    network = "sync-drill-" + secrets.token_hex(7)
    docker("network", "create", network)
    cleanup.callback(docker, "network", "rm", network)

    def container(alias, port, envfile, *args):
        name = f"{network}-{alias}"
        # A failed start can leave the named container behind, or never create it.
        cleanup.callback(docker, "rm", "--force", "--volumes", name, check=False)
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
        bound = docker("port", node, f"{port}/tcp")
        assert bound.startswith("127.0.0.1:")
        return node, int(bound.split(":")[1])

    return network, container
