#!/usr/bin/env python3
"""Run the space storage matrix with disposable storage. Requires Docker and boto3."""

import argparse
import contextlib
import csv
import itertools
import os
import secrets
import tempfile
from pathlib import Path

from drill_support import (
    containers, docker, e2e_binary, provision_s3, run_exact, server_lib_binary, wait_for,
)


def check(executable, env, metadata, medium, layout, mode, assignment):
    if assignment == "shared":
        case = "server_sharing::native_import_server_access"
        args = []
        if (metadata, medium) != ("sqlite", "disk"):
            case += "_external"
            args = ["--ignored"]
    elif (metadata, medium) == ("sqlite", "disk"):
        if layout == "native":
            case = f"native_{mode}_disk"
        else:
            prefix = "managed_disk_pool" if assignment == "named" else "managed_disk"
            case = f"{prefix}_{mode}"
        args = []
    else:
        case = layout + "_external"
        args = ["--ignored"]
    print(f"{layout} / {metadata} / {medium} / {mode} / {assignment}", flush=True)
    return run_exact(executable, f"storage::{case}", *args, env=env)


def mount_checks(executable, mounts, clean, foundationdb):
    """Check the native pools and the separate filesystem library on real mounts."""
    failures = []
    library = []
    if (nfs := mounts["nfs"]) is not None:
        library.append(("filesystem::tests::native_nfs_round_trip",
                        dict(clean, FSYNC_TEST_NATIVE_NFS=str(nfs.resolve()))))
    if (share := mounts["smb"]) is not None:
        library.append(("filesystem::tests::native_smb_round_trip",
                        dict(clean, FSYNC_TEST_NATIVE_SMB=str(share.resolve()))))
        # Probe in a fresh directory. Case-sensitive shares still run the matrix.
        with tempfile.TemporaryDirectory(dir=share) as probe:
            (Path(probe) / "Probe").touch()
            ignores_case = (Path(probe) / "pROBE").exists()
        if ignores_case:
            env = dict(clean, FSYNC_TEST_MOUNT="smb", FSYNC_CASEFOLD_DIR=str(share.resolve()))
            case = "storage::renames::spellings_on_a_real_volume_that_ignores_case"
            if not run_exact(executable, case, "--ignored", env=env):
                failures.append(case)
            library.append(("filesystem::tests::a_new_spelling_keeps_the_item_on_storage_that_ignores_case", env))
        else:
            print("SMB is case-sensitive. Skipping the case-only rename checks.", flush=True)
    if library:
        server = server_lib_binary(foundationdb)
        for case, env in library:
            if not run_exact(server, case, "--ignored", env=env):
                failures.append(case)
    return failures


def run():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--foundationdb", action="store_true",
                        help="also run with a temporary FoundationDB cluster (requires client and server tools)")
    for medium in ("nfs", "smb"):
        parser.add_argument("--" + medium, type=Path,
                            help="writable test mount supporting private mode 0700, each case uses a fresh temporary child")
    parser.add_argument("--report", type=Path, help="new CSV file for the results, including untested combinations")
    args = parser.parse_args()
    if args.report and args.report.exists():
        parser.error(f"{args.report} exists, choose a new --report")
    mounts = {m: getattr(args, m) for m in ("nfs", "smb")}
    for mount in mounts.values():
        if mount is not None and not mount.is_dir():
            parser.error(f"test mount does not exist: {mount}")
    executable = e2e_binary(args.foundationdb)
    clean = {
        k: v for k, v in os.environ.items()
        if not k.startswith(("FSYNC_", "DRIVE_", "AWS_"))
    }
    for case in ["native_approval", "native_disk_roundtrip"]:
        if not run_exact(executable, "storage::" + case, env=clean):
            raise SystemExit(f"Failed or missing test storage::{case}")
    failures = mount_checks(executable, mounts, clean, args.foundationdb)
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
        cluster = None
        if args.foundationdb:
            from fdb_support import Cluster
            cluster = Cluster(tmp / "fdb", cleanup, 1)
        if args.report:
            report = cleanup.enter_context(args.report.open("x", newline=""))
            writer = csv.writer(report, lineterminator="\n")
            writer.writerow(["metadata", "medium", "layout", "profile", "assignment", "result"])
        for metadata, medium in itertools.product(
            ("sqlite", "postgres", "foundationdb"), ("disk", "s3", "nfs", "smb")
        ):
            attached = medium not in mounts or mounts[medium] is not None
            available = attached and (metadata != "foundationdb" or cluster is not None)
            cases = [("managed", "named"), ("native", "named")]
            if medium not in mounts:
                cases.insert(0, ("managed", "default"))
            scenarios = list(itertools.product(cases, ("e2ee", "plaintext")))
            scenarios.append((("native", "shared"), "plaintext"))
            for (layout, assignment), mode in scenarios:
                case = (metadata, medium, layout, mode, assignment)
                name = "storage_" + "_".join(case)
                result = "untested"
                if available:
                    env = dict(clean, FSYNC_TEST_PROFILE=mode, FSYNC_TEST_POOL=assignment)
                    if metadata == "postgres":
                        docker("exec", db, "createdb", "-U", "postgres", name)
                        uri = tmp / name
                        uri.write_text(f"postgresql://postgres:{password}@127.0.0.1:{port}/{name}?sslmode=disable\n")
                        env["FSYNC_TEST_DATABASE_URL_FILE"] = str(uri)
                    elif metadata == "foundationdb":
                        env["FSYNC_TEST_FDB_CLUSTER_FILE"] = str(cluster.file)
                    elif medium == "s3":
                        env["FSYNC_TEST_S3_SQLITE"] = "true"
                    if medium == "s3":
                        env.update(s3, FSYNC_TEST_S3_PREFIX=name)
                    if medium in mounts:
                        env.update(FSYNC_TEST_MOUNT=medium,
                                   FSYNC_TEST_MOUNT_PATH=str(mounts[medium].resolve()))
                    if check(executable, env, *case):
                        result = "passed"
                    else:
                        result = "failed"
                        failures.append(name)
                if args.report:
                    writer.writerow([*case, result])
                    report.flush()
    if failures:
        raise SystemExit("Failed storage cases: " + ", ".join(failures))


if __name__ == "__main__":
    run()
