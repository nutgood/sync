"""Account for ignored Rust tests before running live storage drills."""

from fnmatch import fnmatchcase
import json
from pathlib import Path
import subprocess

from drill_support import ROOT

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
    "drive_desktop::finder::catalog::patch_tests::benchmark_finder_refresh": "benchmark",
    "e2e::references::scale::overlapping_albums": "scripts/benchmark-references.py",
    "e2e::references::scale::adding_photos": "benchmark",
    "e2e::storage::*_external": "scripts/test-storage.py",
    "e2e::storage::legacy_reader": "scripts/test-storage-compat.sh",
    "e2e::storage::native_batch": "benchmark",
    "e2e::storage::renames::spellings_on_a_real_volume_that_ignores_case":
        "scripts/test-storage.py --smb on a share that ignores case",
    "failover::promotion_preserves_acknowledged_writes": "both failover drills",
    "failover::files::pending_commit_keeps_file": "scripts/test-postgres-failover.py",
    "failover::files::restart_before_promotion_keeps_file": "scripts/test-postgres-failover.py",
    "failover::files::old_checkout_cannot_rejoin_after_switch": "scripts/test-postgres-failover.py",
    "fsync_bench::storage::tests::replay_million_node_reports": "benchmark",
    "fsync_client_native::store::tests::crash_child_writer": "started by another test",
    "fsync_server::domain::references::workload::*": "benchmark",
    "fsync_server::filesystem::tests::a_new_spelling_keeps_the_item_on_storage_that_ignores_case":
        "scripts/test-storage.py --smb on a share that ignores case",
    "fsync_server::filesystem::tests::native_nfs_round_trip": "scripts/test-storage.py --nfs",
    "fsync_server::filesystem::tests::native_smb_round_trip": "scripts/test-storage.py --smb",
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


# A FoundationDB run also exercises selected multi-replica tests from
# CLUSTER. Require them by name so a rename cannot drop one from the drill.
SHARED = (
    "storage_shared::replicas_race_duplicate_groups_and_preserve_one_mapping",
    "realtime::resume_maximum_message_across_replicas",
    "realtime::reconnect::subscribe_while_appending_across_replicas",
    "realtime::live_cluster_realtime_across_replicas",
)
FOUNDATION = (
    "fsync_server::blob::s3::tests::live_foundationdb_and_s3",
    "fsync_server::cluster::foundation::tests::*",
    "fsync_server::store::foundation::engine::*",
    "maintenance::foundationdb_idle_expiry_queues_share_a_read",
    "store_foundation::*",
    "realtime::membership_refresh_queues_without_losing_subscribers",
)
FOUNDATION_ELSEWHERE = {
    "failover::foundation::source_replica": "scripts/test-foundationdb-failover.py",
    "failover::foundation::restore_foundationdb_and_objects": "scripts/test-foundationdb-failover.py",
    "fsync_server::store::foundation::engine::footprint::measure_metadata":
        "scripts/benchmark-metadata.py",
}


def ignored(*, foundationdb=False, release=False):
    """Map each ignored test to its executable in the workspace test build."""
    cmd = ["cargo", "test", "--locked", "--workspace", "--no-run",
           "--message-format=json-render-diagnostics"]
    if foundationdb:
        cmd.extend(["--features", "fsync-server/foundationdb,drive/foundationdb"])
    if release:
        cmd.append("--release")
    built = subprocess.check_output(cmd, cwd=ROOT, text=True)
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
                name = f"{target}::{case}"
                if name in tests:
                    raise SystemExit(f"Duplicate ignored test: {name}")
                tests[name] = item["executable"], case
    return tests


def select(names, *, foundationdb=False):
    """Require every ignored test to run in a drill or have a documented owner."""
    groups = {"database": [], "cluster": []}
    rules = [(ELSEWHERE, None), (DATABASE, "database"), (CLUSTER, "cluster")]
    if foundationdb:
        groups["foundationdb"] = []
        rules = [(FOUNDATION_ELSEWHERE, None), (FOUNDATION, "foundationdb"), *rules]
    unused = {pattern for patterns, _ in rules for pattern in patterns}
    missing = []
    for name in sorted(names):
        for patterns, group in rules:
            found = {pattern for pattern in patterns if fnmatchcase(name, pattern)}
            unused -= found
            if found:
                if group:
                    groups[group].append(name)
                break
        else:
            missing.append(name)
    if foundationdb:
        unused.update(set(SHARED).difference(groups["cluster"]))
        groups["foundationdb"].extend(SHARED)
    if missing or unused:
        raise SystemExit(
            f"Update the lists in {Path(__file__).name}.\n"
            f"Ignored tests with no entry: {missing}\nEntries with no test: {sorted(unused)}"
        )
    return groups
