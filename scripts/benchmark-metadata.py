#!/usr/bin/env python3
"""Measure PostgreSQL or FoundationDB metadata on disposable storage.

Rows have the widths observed in Drive on S3 and PostgreSQL 19 for a two-device
account uploading 1, 10, 100 and 1,000 MB files. The values below are synthetic
opaque bytes. They are NOT valid protocol records. No bucket access is required.
PostgreSQL uses a scratch schema and psycopg 3. FoundationDB starts fresh
processes on loopback. See docs/scale.md.
"""
import argparse
import json
import os
from pathlib import Path
import secrets
import time

# Stable table numbers in store/mod.rs and key order in store/tables.rs.
# (tag, key expression, bytea width). Zero width identifies a bigint counter.
# One distinct owner and one space per principal. Each file is appended in
# a separate batch. No duplicate content, sharing or old versions in this model.
OBJECT = [
    (36, "chunk", 60),                # blob
    (37, "owner || chunk", 131),       # owner_chunk
    (38, "chunk || owner", 1),         # chunk_owner
    (42, "space || chunk", 1),         # space_chunk
    (43, "chunk || space", 1),         # chunk_space
]
SHAPES = {
    "leaf": OBJECT + [
        (39, "owner || chunk", 0),                    # chunk_ref
        (47, "owner || manifest || edge", 32),        # medge
        (48, "owner || manifest || chunk", 0),        # medge_set
        (64, "owner || chunk || manifest", 0),        # medge_rev
    ],
    # One extra physical object for the manifest. Here chunk is its id.
    "file": OBJECT + [
        (19, "space || device || seq", 90),          # devbatch
        (29, "space || node || seq || int2send(0::smallint)", 148),
        (30, "space || node || version", 10),
        (44, "owner || chunk", 119),                  # mstate
        (46, "owner || chunk", 0),                    # mroot
        (49, "space || chunk", 0),                    # space_manifest
        (50, "owner || chunk || space", 1),           # manifest_space
        (65, "space || seq", 40),                    # log_head
    ],
    # Model truncation independently. A real value also contains some
    # compressible structure, so use incompressible bytes conservatively.
    "log": [(17, "space || seq", 4943)],
    # Separate fixed cost for a space and two enrolled devices. Excludes
    # pending enrollments, sessions, temporary rates and the operator UI.
    "account": [
        (1, "owner", 1630), (2, "owner || owner || space || tail", 46),
        (4, "owner || int4send(1)", 8320), (4, "owner || int4send(2)", 11695),
        (5, "owner", 13024), (6, "owner || device", 27), (6, "owner || space", 27),
        (7, "space || tail || int2send(0::smallint) || owner", 1),
        (13, "space", 147), (14, "space", 124),
        (15, "space || int4send(1)", 5294), (15, "space || int4send(2)", 5391),
        (16, "space", 1818), (18, "space || device", 13),
        (20, "space || owner", 124), (21, "owner || space", 1),
        (23, "owner || space", 1), (26, "space || device", 66),
        (26, "space || space", 66), (55, "owner || space || substring(tail for 1)", 0),
        (58, "space || owner", 0), (60, "space || substring(tail for 1)", 80),
        (61, "space || substring(tail for 1)", 0),
    ],
}


def statement(shape):
    # The shared value padding saves CPU. PostgreSQL stores each row and
    # TOAST value individually. Do not use these inserts to estimate WAL,
    # database compression, storage-tier deduplication or requests/second.
    vals = {True: [], False: []}
    for tag, key, width in SHAPES[shape]:
        val = f"substring(payload for {width})" if width else "1::bigint"
        vals[bool(width)].append(f"({tag}::smallint, {key}, {val})")

    def insert(name, rows):
        return (f"INSERT INTO fsync_{name} SELECT tup.* FROM src "
                f"CROSS JOIN LATERAL (VALUES {','.join(rows)}) AS tup")

    # Fixed byte prefixes drive sharing and index locality. Different seeds
    # produce different keys for each run. Source row numbers start at 1.
    head = """
        WITH data AS (
          SELECT i, (i - 1) / %(fanout)s::bigint AS f,
                 int4send(mod(i - 1, %(fanout)s)::integer) AS edge
          FROM generate_series(%(lo)s::bigint, %(hi)s::bigint) AS s(i)
        ), ids AS (
          SELECT *, sha256(%(seed)s || int8send(mod(f, %(owners)s))) AS owner
          FROM data
        ), src AS MATERIALIZED (
          SELECT owner, substring(owner for 16) AS space, edge,
                 substring(owner from 17 for 16) AS device,
                 sha256(%(seed)s || int8send(-i)) AS chunk,
                 sha256(int8send(f)) AS manifest, sha256(int8send(i)) AS node,
                 sha256(int8send(-i)) AS version, int8send(i) AS seq,
                 substring(owner for 3) AS tail
          FROM ids
        ), padding AS (SELECT %(pad)s::bytea AS payload)
    """
    if vals[False]:
        head += ", counters AS (" + insert("counter", vals[False]) + ")"
    return head + insert("kv", vals[True]).replace("FROM src ", "FROM src, padding ")


def footprint(db, name):
    result = db.execute("""
        SELECT pg_relation_size(oid), pg_indexes_size(oid),
               coalesce(pg_relation_size(nullif(reltoastrelid,0)),0),
               coalesce(pg_indexes_size(nullif(reltoastrelid,0)),0),
               pg_total_relation_size(oid)
        FROM pg_class WHERE oid=%s::regclass
    """, (name,)).fetchone()
    sizes = dict(zip(("heap", "index", "toast", "toast_index", "total"), result))
    sizes["other"] = sizes["total"] - sum(result[:4])
    return sizes


def measure(db, shape, units, args):
    db.execute("TRUNCATE fsync_kv, fsync_counter")
    sql = statement(shape)
    params = {
        "seed": args.seed.encode("utf-8"),
        "owners": units if shape == "account" else args.owners,
        "pad": secrets.token_bytes(max(width for _, _, width in SHAPES[shape])),
        "fanout": args.fanout if shape == "leaf" else 1,
    }
    start = time.monotonic()
    for base in range(0, units, args.batch):
        db.execute(sql, dict(params, lo=base + 1, hi=min(base + args.batch, units)))
    db.execute("VACUUM (ANALYZE) fsync_kv, fsync_counter")
    tables = {}
    for name, counter in [("fsync_kv", False), ("fsync_counter", True)]:
        width = "8" if counter else "octet_length(v)"
        n, raw = db.execute(
            f"SELECT count(*), sum(2+octet_length(k)+{width}) FROM {name}"
        ).fetchone()
        expected = units * sum((size == 0) == counter for _, _, size in SHAPES[shape])
        if n != expected:
            raise ValueError(f"{shape}: {n} rows in {name}, expected {expected}")
        if n:
            tables[name] = {"rows": n, "logical": raw, **footprint(db, name)}
    total = sum(t["total"] for t in tables.values())
    return dict(shape=shape, units=units, seconds=round(time.monotonic() - start, 3),
                bytes_per_unit=round(total / units, 3), tables=tables)


def foundation_binary():
    import subprocess
    from drill_support import ROOT

    built = subprocess.check_output([
        "cargo", "test", "--locked", "-p", "fsync-server", "--features", "foundationdb",
        "--lib", "--no-run", "--message-format=json-render-diagnostics",
    ], text=True, cwd=ROOT)
    return next(o["executable"] for o in map(json.loads, built.splitlines()) if o.get("executable"))


def storage_sample(cluster):
    import subprocess
    from drill_support import wait_for

    # Check durability at the storage server, separately from client commit.
    target = int(cluster.cli("getversion", timeout=30))
    sample = {}

    def inspect():
        try:
            current = cluster.status()["cluster"]
            roles = [r for p in current["processes"].values() for r in p["roles"]
                     if r["role"] == "storage"]
        except (KeyError, ValueError, RuntimeError, subprocess.SubprocessError):
            return False
        if len(roles) != 1 or roles[0].get("durable_version", -1) < target:
            time.sleep(0.4)
            return False
        storage = roles[0]
        sample.update(
            id=storage["id"],
            server=current["processes"][next(iter(current["processes"]))]["version"],
            engine=current["configuration"]["storage_engine"],
            used=storage["kvstore_used_bytes"],
            sampled=storage["stored_bytes"],
            allocated=sum(p.stat().st_blocks * 512 for p in (cluster.root / "0/data").glob("storage-*")
                          if p.is_file()),
        )
        return True

    # With millions of random inserts the storage process may still be
    # applying several minutes of transactions from the log. Never count
    # an undrained queue as a smaller storage footprint.
    wait_for("durable storage version", inspect, seconds=900)
    return sample


def foundation(binary, shape, units, args):
    import contextlib
    import subprocess
    import tempfile
    from fdb_support import Cluster

    # Keep complete synthetic units together, below the inline map and
    # transaction budgets. Sizing should not reflect artificial spill records.
    payload = sum(max(8, size) for _, _, size in SHAPES[shape])
    batch = min(args.batch, 1_250_000 // payload, 8192 // len(SHAPES[shape]))
    plan = dict(
        seed=args.seed, units=units, rows=SHAPES[shape], batch=batch,
        owners=units if shape == "account" else args.owners,
        fanout=args.fanout if shape == "leaf" else 1,
    )
    with tempfile.TemporaryDirectory(prefix="sync-size-") as tmp, contextlib.ExitStack() as stack:
        # One empty cluster per sample. Never attach to supplied coordinates.
        root = Path(tmp)
        # This process also owns the commit log, storage queue and proxies.
        # A 4 GiB ceiling can be exhausted by the large retained-log sample.
        cluster = Cluster(root / "node", stack, 1, cache_mib=args.cache_mib, memory_mib=8192)
        before = storage_sample(cluster)
        env = {k: v for k, v in os.environ.items() if not k.startswith(("FSYNC_", "FDB_"))}
        env.update(FSYNC_TEST_FDB_SAMPLE=json.dumps(plan), FSYNC_TEST_FDB_CLUSTER_FILE=str(cluster.file))
        start = time.monotonic()
        result = subprocess.run(
            [binary, "--ignored", "--exact", "store::foundation::engine::footprint::measure_metadata",
             "--nocapture"], text=True, stdout=subprocess.PIPE, env=env, cwd=root,
        )
        if result.returncode:
            raise RuntimeError(f"FoundationDB sample failed: {result.stdout[-1600:]}")
        rows, = [json.loads(line.removeprefix("FOOTPRINT ")) for line in result.stdout.splitlines()
                 if line.startswith("FOOTPRINT ")]
        after = storage_sample(cluster)
        if before["id"] != after["id"] or before["engine"] != after["engine"]:
            raise RuntimeError("storage server changed during measurement")
        n = sum(t["rows"] for t in rows.values())
        if n != units * len(SHAPES[shape]):
            raise ValueError(f"{shape}: unexpected row count {n}")
        encoded = sum(t["keys"] + t["values"] for t in rows.values())
        used = after["used"] - before["used"]
        return dict(shape=shape, units=units, batch=batch, seconds=round(time.monotonic() - start, 3),
                    server=after["server"], engine=after["engine"], rows=n, tables=rows,
                    encoded=encoded, encoded_per_unit=round(encoded / units, 3),
                    storage_before=before, storage_after=after,
                    growth=used, growth_per_unit=round(used / units, 3))


def record(report, out, result):
    report["samples"].append(result)
    print(json.dumps(result), flush=True)
    out.seek(0)
    out.truncate()
    out.write(json.dumps(report, indent=2) + "\n")
    out.flush()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--backend", choices=["postgres", "foundationdb"], default="postgres")
    parser.add_argument("--output", type=Path, required=True, help="New JSON file")
    parser.add_argument("--chunks", type=int, default=100_000)
    parser.add_argument("--files", type=int, default=10_000)
    parser.add_argument("--accounts", type=int, default=1_000)
    parser.add_argument("--owners", type=int, default=1000)
    parser.add_argument("--fanout", type=int, default=776, help="Data chunks per manifest")
    parser.add_argument("--batch", type=int, default=4096)
    parser.add_argument("--cache-mib", type=int, default=1024,
                        help="Cache MiB for the isolated FoundationDB storage process")
    parser.add_argument("--seed", default="drive-sample-1")
    args = parser.parse_args()
    counts = dict(leaf=args.chunks, file=args.files, log=args.files, account=args.accounts)
    if any(n < 0 for n in counts.values()) or not any(counts.values()):
        parser.error("Nonnegative counts and at least one sample are required")
    if min(args.owners, args.fanout, args.batch) < 1 or args.fanout >= 2**31:
        parser.error("Owners, fanout and batch must be positive. Use fanout < 2^31")
    if not 64 <= args.cache_mib <= 2048:
        parser.error("Use a storage cache between 64 and 2048 MiB")
    report = {"config": {k: v for k, v in vars(args).items() if k != "output"}, "samples": []}
    if args.backend == "foundationdb":
        binary = foundation_binary()
        with args.output.open("x") as out:
            for shape, units in counts.items():
                if units:
                    record(report, out, foundation(binary, shape, units, args))
        return

    import psycopg

    dsn = Path(os.environ["FSYNC_TEST_DATABASE_URL_FILE"]).read_text().strip()
    schema = "syncsize_" + secrets.token_hex(8)
    with psycopg.connect(dsn, autocommit=True) as db, args.output.open("x") as out:
        report["server"], report["block_size"] = db.execute(
            "SELECT current_setting('server_version'), current_setting('block_size')::integer"
        ).fetchone()
        db.execute(f"CREATE SCHEMA {schema}")
        try:
            # Never resolve a relation through the connection's usual search path.
            db.execute(f"SET search_path = {schema}, pg_catalog")
            for name, value in [("kv", "v bytea"), ("counter", "n bigint")]:
                db.execute(f"CREATE TABLE fsync_{name} (t smallint NOT NULL, k bytea NOT NULL,"
                           f" {value} NOT NULL, PRIMARY KEY(t,k))")
            for shape, units in counts.items():
                if units:
                    record(report, out, measure(db, shape, units, args))
        finally:
            db.execute(f"DROP SCHEMA {schema} CASCADE")


if __name__ == "__main__":
    main()
