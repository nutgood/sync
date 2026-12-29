#!/usr/bin/env python3
"""Run the opt-in shared reference cases against isolated metadata stores.

Each test process gets its own new database or FoundationDB key prefix.
Choose the default space profile with --profile or FSYNC_TEST_PROFILE.
Use --s3 to repeat the encrypted and readable media scenarios on RustFS.
Docker is needed for PostgreSQL and RustFS. Only --s3 needs boto3.
"""

import argparse
import contextlib
import csv
import os
import secrets
import subprocess
import tempfile
import time
from pathlib import Path

from drill_support import containers, docker, e2e_binary, provision_s3, wait_for


def cases(executable, env):
    def names(extra):
        raw = subprocess.check_output(
            [executable, "references::", "--list", *extra], text=True, env=env
        )
        return {line.split(": test")[0] for line in raw.splitlines()
                if line.startswith("references::") and line.endswith(": test")}
    return sorted(names([]) - names(["--ignored"]))


def run():
    parser = argparse.ArgumentParser(description=__doc__)
    profiles = ("e2ee", "plaintext")
    parser.add_argument("--profile", choices=profiles,
                        default=os.environ.get("FSYNC_TEST_PROFILE", "e2ee"),
                        help="default for new spaces (the two file cases set their own mode)")
    parser.add_argument("--foundationdb", action="store_true",
                        help="also start a disposable FoundationDB cluster")
    parser.add_argument("--s3", action="store_true", help="include RustFS file reads")
    parser.add_argument("--sqlite-only", action="store_true", help="omit server databases")
    parser.add_argument("--report", type=Path, help="New CSV file for test results and wall times")
    parser.add_argument("--filter", default="", help="substring of a Rust test name")
    args = parser.parse_args()
    if args.profile not in profiles:
        parser.error("FSYNC_TEST_PROFILE must be e2ee or plaintext")
    if args.sqlite_only and args.foundationdb:
        parser.error("--foundationdb is incompatible with --sqlite-only")
    if args.report and args.report.exists():
        parser.error(f"{args.report} exists, choose a new --report")
    executable = e2e_binary(args.foundationdb)
    clean = {k: v for k, v in os.environ.items()
             if not k.startswith(("FSYNC_", "DRIVE_", "AWS_"))}
    clean["FSYNC_TEST_PROFILE"] = args.profile
    selected = [case for case in cases(executable, clean) if args.filter in case]
    if not selected:
        parser.error("no matching shared reference tests")
    failures = []
    total = 0
    with contextlib.ExitStack() as cleanup:
        tmp = Path(cleanup.enter_context(tempfile.TemporaryDirectory()))
        backends = ["sqlite"]
        if not args.sqlite_only or args.s3:
            _, container = containers(tmp, cleanup)
        if not args.sqlite_only:
            password = secrets.token_hex(24)
            (tmp / "postgres.env").write_text(f"POSTGRES_PASSWORD={password}\n")
            db, port = container("db", 5432, "postgres.env", "postgres:19")
            wait_for("PostgreSQL", lambda: "accepting connections" in docker(
                "exec", db, "pg_isready", "-h", "127.0.0.1", "-U", "postgres",
                check=False, quiet=True,
            ))
            backends.append("postgres")
        if args.foundationdb:
            from fdb_support import Cluster
            cluster = Cluster(tmp / "fdb", cleanup, 1)
            backends.append("foundationdb")
        if args.s3:
            objects = provision_s3(tmp, container)
        if args.report:
            report = cleanup.enter_context(args.report.open("x", newline=""))
            writer = csv.writer(report, lineterminator="\n")
            writer.writerow(["metadata", "medium", "case", "passed", "seconds", "default_profile"])
        for backend in backends:
            for case in selected:
                media = ["disk"]
                if args.s3 and case.endswith("_file_across_paths"):
                    media.append("s3")
                for medium in media:
                    total += 1
                    name = f"refs_{total}"
                    env = clean.copy()
                    if backend != "sqlite" or medium == "s3":
                        env["FSYNC_TEST_REFERENCES_EXTERNAL"] = "disposable"
                    if backend == "postgres":
                        docker("exec", db, "createdb", "-U", "postgres", name)
                        uri = tmp / name
                        uri.write_text(f"postgresql://postgres:{password}@127.0.0.1:{port}/{name}?sslmode=disable\n")
                        env["FSYNC_TEST_DATABASE_URL_FILE"] = str(uri)
                    if backend == "foundationdb":
                        env["FSYNC_TEST_FDB_CLUSTER_FILE"] = str(cluster.file)
                    if medium == "s3":
                        env.update(objects, FSYNC_TEST_S3_PREFIX=name)
                        if backend == "sqlite":
                            env["FSYNC_TEST_S3_SQLITE"] = "true"
                    start = time.monotonic()
                    proc = subprocess.run([executable, case, "--exact", "--nocapture"], env=env,
                                          stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
                    elapsed = round(time.monotonic() - start, 3)
                    ok = proc.returncode == 0 and "1 passed;" in proc.stdout
                    label = f"{args.profile} / {backend} / {medium} / {case}"
                    print(f"{'PASS' if ok else 'FAIL'} {elapsed:.3f} s  {label}", flush=True)
                    if not ok:
                        print(proc.stdout, flush=True)
                        failures.append(label)
                    if args.report:
                        writer.writerow([backend, medium, case, int(ok), elapsed, args.profile])
                        report.flush()
    print(f"Passed {total - len(failures)} of {total} reference cases", flush=True)
    if failures:
        raise SystemExit("Failed cases\n" + "\n".join(failures))


if __name__ == "__main__":
    run()
