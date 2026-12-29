#!/usr/bin/env python3
"""Isolate commit and snapshot costs on a disposable PostgreSQL primary.

Requires psycopg 3 and pgbench 17 or later. Every run creates and removes
its own scratch schema. Use a dedicated local database. The write tests
consume disk, issue notifications and do not measure application traffic.
"""
import argparse
from contextlib import contextmanager
import json
import os
from pathlib import Path
import re
import secrets
import statistics
import subprocess
import tempfile
import threading
import time

import psycopg
from psycopg.conninfo import conninfo_to_dict


@contextmanager
def explicit_settings():
    """Run the driver and its worker threads with only the DSN's libpq settings."""
    inherited = {k: v for k, v in os.environ.items() if k.startswith("PG")}
    try:
        for name in inherited:
            del os.environ[name]
        yield
    finally:
        os.environ.update(inherited)


def client_env(dsn):
    env = {k: v for k, v in os.environ.items() if not k.startswith("PG")}
    # libpq's environment names do not always match its connection keys.
    # Never silently benchmark a different configuration from the driver.
    names = {option.keyword.decode(): option.envvar.decode()
             for option in psycopg.pq.Conninfo.get_defaults() if option.envvar}
    for key, value in conninfo_to_dict(dsn).items():
        if key not in names:
            raise ValueError(f"pgbench cannot use connection setting {key} through the environment")
        env[names[key]] = str(value)
    return {**env, "LC_ALL": "C"}


def snapshots(dsn, schema):
    # Keep one read/write transaction open. All three reads see the same
    # committed rows. Only their snapshot acquisition modes differ.
    with psycopg.connect(dsn, autocommit=True) as writer:
        writer.execute("begin isolation level serializable")
        writer.execute(f"insert into {schema}.work(k) values (0)")
        start = threading.Barrier(4)
        result = {}

        def probe(name, mode):
            with psycopg.connect(dsn, autocommit=True) as c:
                c.execute("begin isolation level " + mode)
                start.wait(10)
                t0 = time.perf_counter()
                n = c.execute(f"select count(*) from {schema}.work where k=0").fetchone()[0]
                c.execute("commit")
                assert n == 0
                result[name] = round((time.perf_counter() - t0) * 1000, 3)

        modes = [
            ("deferrable", "serializable read only deferrable"),
            ("serializable", "serializable read only not deferrable"),
            ("repeatable", "repeatable read read only"),
        ]
        jobs = [threading.Thread(target=probe, args=pair) for pair in modes]
        for job in jobs:
            job.start()
        start.wait(10)
        time.sleep(2)
        writer.execute("rollback")
        for job in jobs:
            job.join(10)
        assert len(result) == 3
        return result


def trial(env, script, clients, seconds):
    with tempfile.TemporaryDirectory() as root:
        path = Path(root) / "work.sql"
        path.write_text(script)
        command = [
            "pgbench", "-n", "-M", "prepared", "-c", str(clients), "-j", str(min(clients, 8)),
            "-T", str(seconds), "--max-tries=4", "-l", "-f", str(path),
        ]
        result = subprocess.run(command, env=env, cwd=root, text=True, capture_output=True, timeout=seconds + 45)
        if result.returncode:
            raise RuntimeError(f"pgbench failed with exit {result.returncode}")
        tps = float(re.search(r"^tps = ([0-9.]+)", result.stdout, re.M)[1])
        times = []
        failures = 0
        for log in Path(root).glob("pgbench_log.*"):
            for line in log.read_text().splitlines():
                field = line.split()[2]
                if field.isdigit():
                    times.append(int(field))
                else:
                    failures += 1
        times.sort()
        if not times or failures:
            raise RuntimeError(f"invalid run with {len(times)} samples and {failures} failures")
        return dict(
            n=len(times), tps=round(tps, 1), median_ms=statistics.median(times) / 1000,
            p95_ms=times[int(len(times) * .95)] / 1000, p99_ms=times[int(len(times) * .99)] / 1000,
        )


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--clients", type=int, nargs="+", default=[1, 8, 32])
    parser.add_argument("--seconds", type=int, default=5)
    parser.add_argument("--trials", type=int, default=3)
    parser.add_argument("--output", type=Path, required=True, help="New JSON file")
    args = parser.parse_args()
    if args.output.exists():
        parser.error(f"{args.output} exists, choose a new --output")
    dsn = Path(os.environ["FSYNC_TEST_DATABASE_URL_FILE"]).read_text().strip()
    # libpq also reads PG* for options missing from the DSN. Keep the
    # environment stable until the last snapshot worker has disconnected.
    with explicit_settings():
        measure(args, dsn)


def measure(args, dsn):
    env = client_env(dsn)
    schema = "syncbench_" + secrets.token_hex(8)
    data = {"seconds": args.seconds, "samples": []}
    mode = "x"  # Create the report with the first sample, then extend it.
    with psycopg.connect(dsn, autocommit=True) as conn:
        conn.execute(f"create schema {schema}")
        try:
            data["server"], data["fsync"], data["commit"], data["standbys"] = conn.execute(
                "select current_setting('server_version'), current_setting('fsync'), "
                "current_setting('synchronous_commit'), (select count(*) from pg_stat_replication)"
            ).fetchone()
            data["driver"] = subprocess.check_output(["pgbench", "--version"], text=True).strip()
            conn.execute(f"create table {schema}.work(k bigserial primary key, b text default repeat('x',512))")
            conn.execute(f"create unlogged table {schema}.relay(i bigserial primary key, "
                         "x xid8 default pg_current_xact_id(), b text default repeat('v',128))")
            conn.execute(f"create index on {schema}.relay(x)")
            data["read_ms"] = snapshots(dsn, schema)
            print(data, flush=True)
            base = f"begin isolation level serializable;\ninsert into {schema}.work default values;\n"
            row = f"insert into {schema}.relay default values"
            cases = {
                "notify": base + row + f" returning pg_notify('{schema}', i::text);\ncommit;\n",
                "outbox": base + row + ";\ncommit;\n",
                "write": base + "commit;\n",
            }
            order = list(cases)
            for run in range(args.trials):
                for clients in args.clients:
                    # Rotate ordering to spread checkpoint and warm-up effects.
                    for name in order:
                        conn.execute(f"truncate {schema}.work, {schema}.relay")
                        sample = dict(case=name, clients=clients, trial=run+1,
                                      **trial(env, cases[name], clients, args.seconds))
                        print(sample, flush=True)
                        data["samples"].append(sample)
                        with args.output.open(mode) as f:
                            f.write(json.dumps(data, indent=2) + "\n")
                        mode = "w"
                order = order[1:] + order[:1]
        finally:
            conn.execute(f"drop schema {schema} cascade")


if __name__ == "__main__":
    main()
