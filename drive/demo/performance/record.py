#!/usr/bin/env python3
"""Validate benchmark results and emit the numeric tables for the offline report.

All inputs must be fresh outputs from the specified harnesses. Exports contain
only measurement columns. See docs/impl/benchmarks/README.md for the fixtures.
"""
import argparse
import csv
from itertools import product
import json
import math
from pathlib import Path
import re
import sys


def require(check, context):
    if not check:
        raise ValueError(f"unexpected measurement: {context}")


def output(records, expected):
    observed = {}
    for key, row in records:
        require(key not in observed, f"duplicate {key}")
        # These are local measurements, not arbitrary strings from a log.
        # Fail on non-finite numbers and unparseable CSV fields before
        # writing even the header, including for an interrupted export.
        for field, value in row.items():
            if field in {"mode", "build", "backend", "scenario", "profile", "work",
                         "unit", "sample", "seed", "database", "engine"}:
                require(isinstance(value, str) and value[:1].isalnum()
                        and value.isprintable() and not set(',"').intersection(value), (key, field))
            elif value is not None and not (field == "chunks_per_manifest" and value == ""):
                require(type(value) in (int, float) and math.isfinite(value) and value >= 0, (key, field))
        observed[key] = row
    diff = set(expected) ^ set(observed)
    require(not diff, f"missing or extra samples {diff}")
    fields = tuple(observed[expected[0]])
    writer = csv.DictWriter(sys.stdout, fields, lineterminator="\n")
    writer.writeheader()
    for key in expected:
        record = observed[key]
        require(tuple(record) == fields, key)
        writer.writerow(record)


def capacity(study, paths):
    foundation = study == "foundationdb"
    versions = set()
    for path in paths:
        report = json.loads(path.read_text())
        config = report["config"]
        require(config["backend"] == study and config["owners"] == 1000, path)
        for sample in report["samples"]:
            shape = sample["shape"]
            fanout = config["fanout"] if shape == "leaf" else ""
            units = sample["units"]
            require(units == {"leaf": 1_000_000, "file": 500_000, "log": 500_000, "account": 25_000}[shape], path)
            key = (shape + str(fanout), config["seed"])
            row = dict(sample=key[0], unit=shape, chunks_per_manifest=fanout, seed=key[1], units=units)
            tables = sample["tables"].values()
            count = sum(t["rows"] for t in tables)
            require(count == units * {"leaf": 9, "file": 13, "log": 1, "account": 23}[shape], key)
            if foundation:
                before = sample["storage_before"]
                after = sample["storage_after"]
                total = after["used"]
                require(config["cache_mib"] == 2048 and before["id"] == after["id"], key)
                require(total - before["used"] == sample["growth"] > 0, key)
                require(sample["encoded"] == sum(t["keys"] + t["values"] for t in tables), key)
                versions.add((sample["server"], sample["engine"]))
                row.update(database=sample["server"], engine=sample["engine"], rows=count,
                           encoded_bytes=sample["encoded"], empty_bytes=before["used"],
                           growth_bytes=sample["growth"], allocated_bytes=after["allocated"])
            else:
                versions.add((report["server"], report["block_size"]))
                row.update(database=report["server"], page_bytes=report["block_size"])
                for kind in ("logical", "heap", "index", "toast", "toast_index", "other"):
                    name = "toast_heap" if kind == "toast" else kind
                    row[name + "_bytes"] = sum(t[kind] for t in tables)
                for table in ("kv", "counter"):
                    sizes = sample["tables"].get("fsync_" + table, {})
                    for kind in ("heap", "index"):
                        row[table + "_" + kind + "_bytes"] = sizes.get(kind, 0)
                require(not sample["tables"].get("fsync_counter", {}).get("toast"), key)
                total = sum(t["total"] for t in tables)
                require(round(total / units, 3) == sample["bytes_per_unit"], key)
            require(len(versions) == 1, "different storage versions or settings")
            row.update(total_bytes=total, bytes_per_unit=round(total / units, 3))
            yield key, row


def lines(paths):
    for path in paths:
        for line in path.read_text().splitlines():
            yield json.loads(line)


BURST_MODES = {"alternate": 2, "random": 4, "steady": 4, "busy": 4}


def bursts(edition, paths):
    # Alternate builds between trials. Each independent invocation starts
    # with fresh users and reports trial=1, so number files in CLI order.
    require(len({p.resolve() for p in paths}) == len(paths), "expected distinct account trials")
    trials = {key: 0 for key in BURST_MODES}
    for path in paths:
        samples = list(lines([path]))
        require(len(samples) == 3, path)
        mode = samples[0]["account_mode"]
        trials[mode] += 1
        trial = trials[mode]
        for sample in samples:
            key = (mode, edition, trial, sample["parallel"])
            require(sample["trial"] == 1 and sample["backend"] == "foundationdb-cluster", key)
            require(sample["account_mode"] == mode and sample["replicas"] == BURST_MODES[mode], key)
            require(sample["accounts"] == 1 and sample["work"] == "download", key)
            require(sample["rate"] == 50 and sample["burst"] == 200 and sample["n"] == 128, key)
            require(sample["data_bytes_per_op"] == 262144 and sample["prepaid_grants"] >= 0, key)
            require(0 < sample["traffic_commits"] <= 128 - sample["prepaid_grants"], key)
            require(edition == "after" or sample["prepaid_grants"] == 0, key)
            require(0 < sample["median_ms"] <= sample["p95_ms"] <= sample["p99_ms"], key)
            require(sample["mean_budget_ms"] > 0 and sample["seconds"] > 0, key)
            require(abs(sample["ops_per_sec"] * sample["seconds"] - 128) < 0.001, key)
            row = dict(mode=mode, replicas=sample["replicas"], build=edition, trial=trial)
            row.update({k: sample[k] for k in ("parallel", "rate", "burst", "data_bytes_per_op", "n",
                                                "traffic_commits", "prepaid_grants")})
            row.update({k: round(sample[k], 6) for k in ("seconds", "ops_per_sec", "median_ms", "p95_ms",
                                                          "p99_ms", "mean_budget_ms")})
            yield key, row


def file_timings(sample, key):
    """Means for one complete file. Never add nested server and client timers."""
    n = sample["n"]
    upload, download = sample["work"] == "upload", sample["work"] == "download"
    result = {}
    for step in ("prepare", "reserve", "put", "edges", "commit"):
        result["upload_" + step + "_ms"] = round(sample["upload_stages"][step]["mean_ms"], 6) if upload else None

    def change(metric, field, step=None):
        def value(phase):
            entries = sample[metric][phase]
            require(len(entries) == 2, key)
            if step is None:
                return sum(api[field] for api in entries)
            matching = [r[field] for api in entries for r in api if r["step"] == step]
            require(len(matching) == 2, (key, step))
            return sum(matching)
        delta = value("after") - value("before")
        require(delta >= 0, (key, field))
        return delta

    # Each data chunk and its manifest share one server publication group.
    require(change("objects", "groups") == (n if upload else 0), key)
    for step in ("wait", "prepare", "put", "publish"):
        result["group_" + step + "_ms"] = (
            round(change("objects", step + "Us") / n / 1000, 6) if upload else None
        )
    for step in ("session_lookup", "session_budget", "chunk_authorize", "object_read"):
        if download:
            require(change("stages", "operations", step) == n, (key, step))
        result["download_" + step + "_ms"] = (
            round(change("stages", "elapsed_us", step) / n / 1000, 6) if download else None
        )
    return result


def clusters(paths):
    for sample in lines(paths):
        key = tuple(sample[k] for k in ("backend", "clients", "trial", "work"))
        require(sample["replicas"] == 2 and sample["chunks_per_file"] == 1, key)
        require(sample["data_bytes_per_op"] == (262144 if key[-1] in ("upload", "download") else 0), key)
        require(sample["concurrent"] is None and sample["n"] > 0, key)
        require(sample["pool_per_replica"] == (12 if key[0] == "cluster" else None), key)
        require(sample["requested_partitions"] is None, key)
        require(abs(sample["ops_per_sec"] * sample["seconds"] - sample["n"]) < 0.001, key)
        require(sample["seconds"] >= 4 and 0 < sample["median_ms"] <= sample["p95_ms"] <= sample["p99_ms"], key)
        row = {k: sample[k] for k in ("backend", "replicas", "clients", "work", "trial", "data_bytes_per_op",
                                      "n", "seconds", "ops_per_sec", "median_ms", "p95_ms", "p99_ms")}
        row.update(ops_per_sec=round(sample["ops_per_sec"], 4), seconds=round(sample["seconds"], 6))
        row.update(file_timings(sample, key))
        yield key, row


def recovery(paths):
    require(len({p.resolve() for p in paths}) == len(paths), "expected distinct recovery trials")
    trials = {}
    for path in sorted(paths):
        source = json.loads(path.read_text())
        data = source.get("failover", source)
        restore = source.get("restore", {})
        if "failover" in source:
            scenario = "foundationdb"
            require(source["processes"] == 7 and source["replication"] == "triple" and
                    source["physical_hosts"] == 1, path)
            require(data["replaced_storage"] and data["replicas_after_repair"] >= 3 and
                    not any(data["offline_after_log_loss"]) and data["single_loss_ack_gap_ms"] > 0, path)
            require(restore["native_version_checked"] and restore["regression_rejected"] and
                    restore["restored_budget"] and restore["worker_leaders"] == 1, path)
            require(restore["independent_apis"] == 2 and restore["leader_killed"], path)
            require(restore["restored_files"] == restore["restored_users"] == restore["new_files"] == 4, path)
            require(restore["verified_payload_bytes"] == 12 * 1024 * 1024, path)
        else:
            require(data["case"] == "promotion_preserves_acknowledged_writes" and data["partitions"] == 1, path)
            scenario = "stalled" if data["stall"] else "postgres"
        trials[scenario] = trials.get(scenario, 0) + 1
        key = (scenario, trials[scenario])
        require(data["verified"] == data["acknowledged"] > 0 and data["acks_before_readmission"] == 0, key)
        require(data["worker_leaders"] == 1 and data["clients"] == 8 and data["api_replicas"] == 3, key)
        require(data["files_checked"] == 16 and 0 < data["restart_ack_gap_ms"] <= data["longest_ack_gap_ms"], key)
        row = dict(scenario=scenario, trial=trials[scenario])
        row.update({k: data[k] for k in ("clients", "api_replicas", "acknowledged", "verified", "files_checked",
                                         "acks_before_readmission", "worker_leaders", "longest_ack_gap_ms",
                                         "restart_ack_gap_ms", "both_readmitted_ms", "after_restart_signal_ms")})
        row["retries"] = sum(data["retries_by_status"].values())
        row.update({k: data.get(k) for k in ("single_loss_ack_gap_ms", "hundred_acks_after_log_loss_ms",
                                             "replicas_after_repair", "promotion_ms")})
        row.update({k: restore.get(k) for k in ("backup_ms", "restore_ms", "takeover_ms", "restored_files",
                                                "restored_users", "verified_payload_bytes")})
        yield key, row


LINKS = {"local": (0, 0, 0), "fiber": (1000, 1000, 10), "home": (50, 250, 40),
         "remote": (200, 200, 150), "mobile": (10, 40, 90)}


def encrypted(paths, *, edition=None, selection=False):
    """A combined host by storage backend, or two split releases on the same storage."""
    for sample in lines(paths):
        label = sample["network"]
        backend = sample["backend"]
        trial = sample["trial"]
        split = edition is not None
        key = (edition, label, trial) if selection else (edition or backend, label, sample["mb"], trial)
        require(sample["deployment"] == ("split" if split else "combined"), key)
        require(sample["profile"] == "disk" and (not split or backend == "postgres-nfs"), key)
        require(not sample.get("output") and not sample.get("slowProfile"), key)
        require((sample["up"], sample["down"], sample["rtt"]) == LINKS[label], key)
        require(0 < sample["localMs"] <= sample["uploadMs"] and sample["downloadMs"] > 0, key)
        row = {"build": edition} if split else {}
        row.update(backend=backend, profile=label)
        if selection:
            require("mb" not in sample and (sample["count"], sample["size"]) == (24, 64_000), key)
            row.update(file_count=sample["count"], bytes_per_file=sample["size"])
            size = sample["count"] * sample["size"]
        else:
            require("count" not in sample and 0 <= sample["sentAtLocal"] <= sample["sent"], key)
            require(0 <= sample["feedbackMs"] <= sample["localMs"], key)
            row.update(size_mb=sample["mb"])
            size = sample["mb"] * 1_000_000
        require(min(sample["received"], sample["sent"]) >= size, key)
        row.update(trial=trial, upload_mbps=sample["up"], download_mbps=sample["down"], rtt_ms=sample["rtt"])
        if not selection:
            row.update(feedback_ms=sample["feedbackMs"])
        row.update(local_ms=sample["localMs"], upload_ms=sample["uploadMs"], download_ms=sample["downloadMs"])
        if not selection:
            row.update(sent_at_local_bytes=sample["sentAtLocal"])
        row.update(upload_wire_bytes=sample["sent"], download_wire_bytes=sample["received"])
        yield key, row


def libraries(edition, paths):
    for sample in lines(paths):
        label = sample["network"]
        key = (edition, label, sample["mb"], sample["trial"])
        require((sample["backend"], sample["history"], sample["profile"]) == ("filesystem", "managed", "disk"), key)
        require((sample["up"], sample["down"], sample["rtt"]) == LINKS[label], key)
        require(min(sample["downloadWire"], sample["uploadWire"]) >= sample["mb"] * 1_000_000, key)
        require(0 <= sample["feedbackMs"] <= sample["uploadMs"] and sample["downloadMs"] > 0, key)
        yield key, dict(build=edition, profile=label, size_mb=sample["mb"], trial=sample["trial"],
                        upload_mbps=sample["up"], download_mbps=sample["down"], rtt_ms=sample["rtt"],
                        feedback_ms=sample["feedbackMs"], upload_ms=sample["uploadMs"], download_ms=sample["downloadMs"],
                        upload_wire_bytes=sample["uploadWire"], download_wire_bytes=sample["downloadWire"])


RECONNECT_PROFILES = ("postgres", "delayed", "foundationdb")
RECONNECT_LOADS = (("list", 1000, 1), ("subscribe", 20, 1), ("subscribe", 1000, 1), ("subscribe", 1000, 8))


def reconnects(edition, paths):
    require(len(set(map(Path.resolve, paths))) == len(paths) == 6, "three subscription and three inventory logs")
    runs = product(("subscribe", "list"), RECONNECT_PROFILES)
    for path, (work, profile) in zip(paths, runs, strict=True):
        log = path.read_text().splitlines()
        expected = "foundationdb" if profile == "foundationdb" else "postgres"
        require([line for line in log if line.startswith("REPLICAS")] ==
                [f"REPLICAS database={expected}"], path)
        test = "subscribe" if work == "subscribe" else "list_spaces"
        require(log.count(f"test reconnect::{test}_across_replicas ... ok") == 1, path)
        require(sum(line.startswith("test result: ok. 1 passed; 0 failed;") for line in log) == 1, path)
        require(not any("FAILED" in line or "panicked at" in line for line in log), path)
        probes = [line for line in log if line.startswith("POSTGRES")]
        require(len(probes) == (1 if profile == "delayed" else 0), path)
        probe = None
        if probes:
            match = re.fullmatch(r"POSTGRES added_ms=1 probe_ms=([0-9]+\.[0-9]+)", probes[0])
            require(match is not None and float(match[1]) >= 1, path)
            probe = float(match[1])
        counts = {}
        for line in log:
            if not line.startswith(("RECONNECT", "INVENTORY")):
                continue
            if work == "list":
                match = re.fullmatch(r"INVENTORY trial=(\d+) spaces=1000 list_ms=(\d+\.\d+)", line)
                require(match is not None and float(match[2]) > 0, line)
                trial, elapsed = int(match[1]), float(match[2])
                yield (edition, profile, work, 1000, 1, trial, 0), dict(
                    build=edition, profile=profile, work=work, spaces=1000, clients=1,
                    trial=trial, client=0, elapsed_ms=elapsed, trial_db_conflicts=None, probe_ms=probe)
                continue
            fields = re.fullmatch(
                r"RECONNECT spaces=(\d+) clients=(\d+) trial=(\d+) client=(\d+) "
                r"db_conflicts=(\d+) ack_ms=(\d+\.\d+)", line)
            require(fields is not None, line)
            spaces, clients, trial, client, conflicts = map(int, fields.groups()[:5])
            ack = float(fields[6])
            key = (edition, profile, work, spaces, clients, trial)
            require(counts.setdefault(key, conflicts) == conflicts and ack > 0, key)
            yield (*key, client), dict(build=edition, profile=profile, work=work, spaces=spaces, clients=clients,
                                      trial=trial, client=client, elapsed_ms=ack,
                                      trial_db_conflicts=conflicts, probe_ms=probe)


WRITE_LINKS = ("local", "home", "remote")
WRITE_WORK = ("drive", "drive-8", "counter", "put-1", "put-8")


def small_writes(edition, paths):
    for sample in lines(paths):
        work, profile, trial = (sample[k] for k in ("name", "profile", "trial"))
        key = (edition, profile, work, trial)
        require(sample["server"].startswith("postgres (PostgreSQL) 19."), key)
        require(sample["api"] == len(sample["requests"]) > 0, key)
        require(0 < sample["writers"] <= sample["transactions"] <= sample["statements"], key)
        require(sample["elapsed"] > 0, key)
        row = dict(build=edition, profile=profile, work=work, trial=trial+1, elapsed_ms=sample["elapsed"])
        row.update({k: sample[k] for k in ("api", "preflights", "transactions", "writers", "statements")})
        yield key, row


def write_load(paths, repeat=False):
    # The extra runs change one condition at a time. Files use a longer
    # window. Log writes run in the opposite order on a fresh database.
    seen = set()
    for sample in lines(paths):
        pool, work, trial = (sample[k] for k in ("pool_per_replica", "work", "trial"))
        scenario = "paired" if not repeat else "minute" if work.endswith("inline") else "reversed"
        key = (scenario, pool, work, trial)
        if scenario == "reversed" and work == "append":
            require((scenario, pool, "commit-append", trial) in seen, key)
        seen.add(key)
        require(sample["backend"] == "postgres" and sample["replicas"] == 1 and sample["clients"] == 96, key)
        require(sample["data_bytes_per_op"] == (512 if work.endswith("inline") else 0), key)
        require(sample["concurrent"] is None and sample["chunks_per_file"] == 0, key)
        require(sample["requested_partitions"] is None, key)
        require(sample["seconds"] >= 60 if scenario == "minute" else 12 <= sample["seconds"] < 60, key)
        require(abs(sample["ops_per_sec"] * sample["seconds"] - sample["n"]) < 0.001, key)
        require(0 < sample["median_ms"] <= sample["p95_ms"] <= sample["p99_ms"], key)
        row = {k: sample[k] for k in ("clients", "pool_per_replica", "work", "trial", "n", "seconds",
                                      "ops_per_sec", "median_ms", "p95_ms", "p99_ms")}
        row.update(scenario=scenario, ops_per_sec=round(row["ops_per_sec"], 4), seconds=round(row["seconds"], 6))
        (before,), (after,) = (sample["database"][part] for part in ("before", "after"))
        require(before["capacity"] == after["capacity"] == pool, key)
        for stat in ("checkouts", "commits", "retries", "failures", "timeouts"):
            row[stat] = after[stat] - before[stat]
        require(row["checkouts"] >= row["commits"] >= row["n"] > 0, key)
        yield key, row


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("study", choices=("postgres", "foundationdb", "clusters", "libraries", "encrypted",
                                           "split-transfers", "split-selections", "recovery", "bursts", "reconnects",
                                           "small-writes", "write-load"))
    parser.add_argument("inputs", type=Path, nargs="+")
    parser.add_argument("--before", type=Path, nargs="+", help="Earlier build results")
    parser.add_argument("--repeat", type=Path, nargs="+", help="Longer file runs and reversed log runs")
    args = parser.parse_args()
    if args.repeat and args.study != "write-load":
        parser.error(f"{args.study} does not use --repeat")
    trials = range(1, 4)
    if args.study in ("libraries", "split-transfers", "split-selections", "bursts", "reconnects", "small-writes"):
        if not args.before:
            parser.error(f"{args.study} requires --before")
        require(not set(map(Path.resolve, args.inputs)).intersection(map(Path.resolve, args.before)),
                "cannot reuse a file across editions")
    elif args.before:
        parser.error(f"{args.study} does not use --before")
    if args.study == "small-writes":
        sets = list(small_writes("before", args.before)) + list(small_writes("after", args.inputs))
        output(sets, list(product(("before", "after"), WRITE_LINKS, WRITE_WORK, range(5))))
    elif args.study == "write-load":
        sets = list(write_load(args.inputs))
        keys = list(product(("paired",), (12, 64), ("inline", "commit-inline", "append", "commit-append"), trials))
        if args.repeat:
            sets.extend(write_load(args.repeat, True))
            keys.extend(product(("minute",), (64,), ("inline", "commit-inline"), trials))
            keys.extend(product(("reversed",), (64,), ("append", "commit-append"), trials))
        output(sets, keys)
    elif args.study == "reconnects":
        sets = list(reconnects("before", args.before)) + list(reconnects("after", args.inputs))
        output(sets, [(edition, profile, work, spaces, clients, trial, client)
                      for edition, profile, (work, spaces, clients) in
                      product(("before", "after"), RECONNECT_PROFILES, RECONNECT_LOADS)
                      for trial in range(6) for client in range(clients)])
    elif args.study == "bursts":
        sets = list(bursts("before", args.before)) + list(bursts("after", args.inputs))
        output(sets, list(product(BURST_MODES, ("before", "after"), range(1, 6), (1, 4, 8))))
    elif args.study == "libraries":
        sets = list(libraries("before", args.before)) + list(libraries("after", args.inputs))
        output(sets, list(product(("before", "after"), LINKS, (1, 10, 100, 1000), trials)))
    elif args.study == "encrypted":
        backends = ("sqlite-files", "postgres-nfs", "postgres-s3", "foundationdb-s3")
        output(encrypted(args.inputs), list(product(backends, ("local", "fiber", "remote"),
                                                     (1, 10, 100, 1000), trials)))
    elif args.study in ("split-transfers", "split-selections"):
        selection = args.study == "split-selections"
        records = [r for build, paths in (("before", args.before), ("after", args.inputs))
                   for r in encrypted(paths, edition=build, selection=selection)]
        sizes = [] if selection else [(1, 10, 100, 1000)]
        output(records, list(product(("before", "after"), LINKS, *sizes, trials)))
    elif args.study == "recovery":
        output(recovery(args.inputs), list(product(("postgres", "stalled", "foundationdb"), trials)))
    elif args.study == "clusters":
        output(clusters(args.inputs), list(product(("cluster", "foundationdb-cluster"),
               (1, 8, 32, 96), trials, ("append", "read", "upload", "download"))))
    else:
        shapes = ("leaf1", "leaf2", "leaf6", "leaf78", "leaf776", "file", "log", "account")
        output(capacity(args.study, args.inputs), list(product(shapes, (f"drive-sample-{n}" for n in trials))))


if __name__ == "__main__":
    main()
