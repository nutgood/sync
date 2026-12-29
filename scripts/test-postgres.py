#!/usr/bin/env python3
"""Run the ignored PostgreSQL tests, each against its own new database.

Requires Docker, boto3 and the Rust test toolchain. The containers are
temporary and bound to loopback. No existing endpoint is accepted.

Every ignored test in the default workspace build needs an entry below.
The command stops before starting storage if one is missing. The
FoundationDB drill selects its own feature-specific tests.
"""

import argparse
import contextlib
from fnmatch import fnmatchcase
import json
import os
from pathlib import Path
import secrets
import subprocess
import tempfile
import time

from drill_support import ROOT, containers, docker, provision_s3, wait_for

# Names start with the test target. Database cases need only PostgreSQL.
DATABASE = (
    "drive::admin::directory::tests::live_postgres_*",
    "drive::oidc::shared::tests::live_postgres_*",
    "fsync_server::cluster::tests::live_postgres_*",
    "fsync_server::domain::objects::tests::postgres_*",
    "fsync_server::store::deadlines::tests::*",
    "fsync_server::store::postgres::*",
    "http_spaces::postgres_*",
    "isolation::busy_owner_manifest_lifecycle",
    "maintenance::postgres_*",
    "store_postgres::*",
)
# These start several API replicas on one database and object prefix.
CLUSTER = (
    "fsync_server::blob::s3::tests::live_postgres_and_s3",
    "fsync_server::cluster::tests::live_cluster_*",
    "http_idempotency::live_cluster_*",
    "realtime::live_cluster_*",
    "realtime::reconnect::subscribe_while_appending_across_replicas",
    "realtime::resume_maximum_message_across_replicas",
    "storage_admission::admission_is_local_across_replicas",
    "storage_e2e::compact_cluster_*",
    "storage_shared::replicas_*",
)
# An entry here takes priority, for example for a benchmark in a live suite.
ELSEWHERE = {
    "drive::admin::directory::tests::benchmark_*": "benchmark",
    "drive::browser_proof::checkpoint_host": "drive.sh proof-host",
    "drive_desktop::auth::interop::native_*": "macOS/test.sh and iOS/test.sh",
    "drive_desktop::auth::interop::storage::native_desktop_s3": "scripts/demo-space-storage.py",
    "e2e::references::scale::*": "scripts/benchmark-references.py",
    "e2e::storage::*_external": "scripts/test-storage.py",
    "e2e::storage::legacy_reader": "scripts/test-storage-compat.sh",
    "e2e::storage::native_batch": "benchmark",
    "failover::*": "scripts/test-postgres-failover.py",
    "fsync_bench::storage::tests::replay_million_node_reports": "benchmark",
    "fsync_client_native::store::tests::crash_child_writer": "started by another test",
    "fsync_server::domain::references::workload::*": "benchmark",
    "fsync_server::filesystem::tests::a_new_spelling_keeps_the_item_on_storage_that_ignores_case":
        "needs a directory that ignores case",
    "fsync_server::filesystem::tests::native_nfs_round_trip": "needs an NFS mount",
    "fsync_server::hub::tests::hub_idle_memory": "benchmark",
    "garbage_collection::retired_chunks_under_load": "benchmark",
    "http_references::promotion_*": "scripts/test-postgres-failover.py --references",
    "http_spaces::mounted_tree_isolation": "benchmark",
    "isolation::concurrent_manifest_reuse": "benchmark",
    "isolation::tenant_isolation": "benchmark",
    "maintenance::*_at_scale": "benchmark",
    "object_deletion::delete_retired_objects": "benchmark",
    "partition_locks::many_concurrent_partition_scans": "benchmark",
    "realtime::backpressure::*": "benchmark",
    "realtime::limits::*": "benchmark",
    "realtime::reconnect::list_spaces_across_replicas": "scripts/benchmark-reconnect.py",
    "realtime::reconnect::subscribe_across_replicas": "scripts/benchmark-reconnect.py",
    "scale::*": "benchmark",
}


def ignored():
    """Map each ignored test to its executable in the workspace test build."""
    built = subprocess.check_output(
        ["cargo", "test", "--locked", "--workspace", "--no-run",
         "--message-format=json-render-diagnostics"],
        cwd=ROOT, text=True,
    )
    tests = {}
    for item in map(json.loads, built.splitlines()):
        if not item.get("executable") or not item["profile"]["test"]:
            continue
        target = item["target"]["name"].replace("-", "_")
        listed = subprocess.check_output(
            [item["executable"], "--ignored", "--list", "--format=terse"], text=True
        )
        for line in listed.splitlines():
            if line.endswith(": test"):
                case = line.removesuffix(": test")
                tests[f"{target}::{case}"] = item["executable"], case
    return tests


def select(names):
    """Split the names into database and cluster cases, and reject any gap."""
    groups = {"database": [], "cluster": []}
    unused = {*ELSEWHERE, *DATABASE, *CLUSTER}
    missing = []
    for name in sorted(names):
        for patterns, group in ((ELSEWHERE, None), (DATABASE, "database"), (CLUSTER, "cluster")):
            found = {pattern for pattern in patterns if fnmatchcase(name, pattern)}
            unused -= found
            if found:
                if group:
                    groups[group].append(name)
                break
        else:
            missing.append(name)
    if missing or unused:
        raise SystemExit(
            f"Update the lists in {Path(__file__).name}.\n"
            f"Ignored tests with no entry: {missing}\nEntries with no test: {sorted(unused)}"
        )
    return groups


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
                [executable, "--ignored", "--exact", case], env=scoped, cwd=ROOT, text=True,
                stdout=subprocess.PIPE, stderr=subprocess.STDOUT, timeout=180,
            )
            output = result.stdout
            passed = result.returncode == 0 and "1 passed;" in output
        except subprocess.TimeoutExpired as error:
            passed, output = False, f"{error}\n{error.stdout or ''}"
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
