#!/usr/bin/env python3
"""Estimate storage and minimum restore rates from a Drive file histogram.

Uses only aggregate counts and checked-in benchmark measurements. All capacities
are bytes. See docs/scale.md for the sample assumptions and model limitations.
"""
import argparse
import csv
from fractions import Fraction
import json
from math import ceil
from pathlib import Path
from statistics import median

SAMPLES = Path(__file__).resolve().parents[1] / "docs/impl/benchmarks"
SIZES = {"100kB": 100_000, "1MB": 1_000_000, "10MB": 10_000_000,
         "100MB": 100_000_000, "1GB": 1_000_000_000}
RELATIONS = ("kv_heap", "kv_index", "counter_heap", "counter_index", "toast_heap", "toast_index")


def table(name):
    with (SAMPLES / (name + ".csv")).open(newline="", encoding="utf-8") as source:
        return list(csv.DictReader(source))


def cost(rows, counts, column):
    result = Fraction()
    for sample, count in counts.items():
        matches = [r for r in rows if r["sample"] == sample]
        if len(matches) != 3 or len({r["seed"] for r in matches}) != 3:
            raise ValueError(f"expected three independent samples for {sample}")
        if column == "total":
            prices = [Fraction(r["bytes_per_unit"]) for r in matches]
        else:
            prices = [Fraction(int(r[column + "_bytes"]), int(r["units"])) for r in matches]
        result += count * median(prices)
    return ceil(result)


def model(args):
    chunks = table("capacity-chunks")
    if len(chunks) != 9:
        raise ValueError("expected nine chunk observations per size")
    files = sum(args.files.values())
    payload = sum(SIZES[label] * count for label, count in args.files.items())
    accounts = args.accounts if args.accounts is not None else ceil(Fraction(payload, 100_000_000_000))
    history = args.retained_batches if args.retained_batches is not None else files
    if args.largest_space_batches > history:
        raise ValueError("one space cannot have more batches than the entire installation")
    counts = {"file": files, "log": history, "account": accounts}
    leaves = Fraction()
    for label, count in args.files.items():
        mb = SIZES[label] // 1_000_000
        observed = [int(r[f"data_chunks_at_{mb}_MB"]) for r in chunks] if mb else [1]
        number = Fraction(count * sum(observed), len(observed))
        leaves += number
        key = "leaf" + str(median(observed))
        counts[key] = counts.get(key, 0) + number
    objects = files + ceil(leaves)
    pg = table("capacity")
    fdb = table("capacity-foundationdb")
    if any(r["page_bytes"] != "8192" for r in pg):
        raise ValueError("expected PostgreSQL measurements with 8 KiB pages")
    relations = {k: cost(pg, counts, k) for k in RELATIONS}
    pg_bytes = cost(pg, counts, "total")
    fdb_bytes = cost(fdb, counts, "total")

    # One out-of-line value per synthetic signed batch, five per account.
    # OIDs belong to one table, not to each 2 kB fragment. Keys in the
    # same space have the same prefix, so range partitioning cannot split them.
    toasted = history + 5 * accounts
    max_relation_bytes = (2**32 - 1) * 8192
    max_values = 2**32
    minimum = max(ceil(Fraction(max(relations.values()), max_relation_bytes)),
                  ceil(Fraction(toasted, max_values)))
    warnings = []
    if minimum > 256:
        warnings.append("Even a uniform split would exceed Sync's 256 PostgreSQL partitions.")
    if args.largest_space_batches >= max_values:
        warnings.append("The largest space alone reaches the PostgreSQL TOAST identifier limit.")
    if minimum > args.pg_partitions:
        warnings.append("Projected records exceed a PostgreSQL limit even under a uniform split.")
    result = {
        "files_by_size": args.files, "user_bytes": payload, "retained_files": files,
        "accounts": accounts, "retained_batches": history, "data_chunks": ceil(leaves),
        "bucket_objects": objects, "metadata_copies": args.copies,
        "metadata_bytes": {"postgres": pg_bytes * args.copies, "foundationdb": fdb_bytes * args.copies},
        "postgres": {
            "partitions_per_table": args.pg_partitions, "relations_before_partitioning_bytes": relations,
            "out_of_line_values": toasted,
            "uniform_partition_lower_bound": minimum,
            "max_locks_per_transaction_floor": 4 * args.pg_partitions + 32 if args.pg_partitions > 1 else None,
        },
        "warnings": warnings,
    }
    if args.restore_hours:
        seconds = args.restore_hours * 3600
        result["minimum_restore_rates"] = {
            "hours": args.restore_hours,
            "payload_bytes_per_second": ceil(Fraction(payload, seconds)),
            "objects_per_second": ceil(Fraction(objects, seconds)),
            "postgres_bytes_per_second": ceil(Fraction(pg_bytes, seconds)),
            "foundationdb_bytes_per_second": ceil(Fraction(fdb_bytes, seconds)),
        }
    return result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--files", metavar="SIZE=COUNT", action="append", required=True,
                        help="Retained files per size. Repeat for a mix of " + ", ".join(SIZES))
    parser.add_argument("--accounts", type=int, help="Default is one per 100 GB, rounded up")
    parser.add_argument("--retained-batches", type=int, help="Default is one per file")
    parser.add_argument("--largest-space-batches", type=int, default=0,
                        help="Retained batches in a single space, if known")
    parser.add_argument("--copies", type=int, default=1, help="Metadata copies only")
    parser.add_argument("--pg-partitions", type=int, default=1, help="Power of two from 1 through 256")
    parser.add_argument("--restore-hours", type=int, help="Show lower bounds for one complete restore")
    args = parser.parse_args()
    files = {}
    for pair in args.files:
        label, _, count = pair.partition("=")
        if (label not in SIZES or len(count) > 24 or not count.isascii()
                or not count.isdigit() or int(count) < 1):
            parser.error("expected a file size and positive count, for example --files 100MB=4000")
        files[label] = files.get(label, 0) + int(count)
    args.files = files
    if any(n is not None and n <= 0 for n in (args.copies, args.accounts, args.restore_hours)):
        parser.error("copies, accounts and restore hours must be positive")
    if args.largest_space_batches < 0 or (args.retained_batches is not None and args.retained_batches < 0):
        parser.error("batch counts must be non-negative")
    if args.pg_partitions not in (1, 2, 4, 8, 16, 32, 64, 128, 256):
        parser.error("partitions must be a power of two from 1 through 256")
    try:
        print(json.dumps(model(args), indent=2))
    except ValueError as error:
        parser.error(str(error))


if __name__ == "__main__":
    main()
