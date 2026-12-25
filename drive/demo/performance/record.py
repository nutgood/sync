#!/usr/bin/env python3
"""Validate benchmark results and emit the numeric tables for the offline report.

All inputs must be fresh outputs from the specified harnesses. Exports contain
only measurement columns. See docs/impl/benchmarks/README.md for the fixtures.
"""
import argparse
import csv
from itertools import product
import json
from pathlib import Path
import sys


def require(check, context):
    if not check:
        raise ValueError(f"unexpected measurement: {context}")


def output(records, expected):
    observed = {}
    for key, row in records:
        require(key not in observed, f"duplicate {key}")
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


def clusters(paths):
    for sample in lines(paths):
        key = tuple(sample[k] for k in ("backend", "clients", "trial", "work"))
        require(sample["replicas"] == 2 and sample["chunks_per_file"] == 1, key)
        require(sample["data_bytes_per_op"] == (262144 if key[-1] in ("upload", "download") else 0), key)
        require(sample["concurrent"] is None and sample["n"] > 0, key)
        require(sample["seconds"] >= 4 and 0 < sample["median_ms"] <= sample["p95_ms"] <= sample["p99_ms"], key)
        row = {k: sample[k] for k in ("backend", "replicas", "clients", "work", "trial", "data_bytes_per_op",
                                      "n", "seconds", "ops_per_sec", "median_ms", "p95_ms", "p99_ms")}
        row.update(ops_per_sec=round(sample["ops_per_sec"], 4), seconds=round(sample["seconds"], 6))
        yield key, row


def recovery(paths):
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
                    restore["worker_leaders"] == 1 and restore["restored_files"] > 0, path)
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


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("study", choices=("postgres", "foundationdb", "clusters", "libraries", "recovery"))
    parser.add_argument("inputs", type=Path, nargs="+")
    parser.add_argument("--before", type=Path, nargs="+", help="Earlier library results")
    args = parser.parse_args()
    trials = range(1, 4)
    if args.study == "libraries":
        if not args.before:
            parser.error("libraries requires --before")
        sets = list(libraries("before", args.before)) + list(libraries("after", args.inputs))
        output(sets, list(product(("before", "after"), LINKS, (1, 10, 100, 1000), trials)))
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
