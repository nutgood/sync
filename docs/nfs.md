# PostgreSQL and NFS

Use this profile for an installation with an existing file server and a dedicated PostgreSQL database. Keep the PostgreSQL data directory on the database service's normal storage. Mount an export for Sync's data directory, including stored objects, temporary files, instance marker and process lock. The static Drive service never mounts it.

This export holds private service data. For files that other applications
can open by name, use a separate directory in a
[native, server-readable space](space-storage.md#attach-an-existing-directory-or-s3-prefix).
Only share the published tree with those applications.

## Provision the export

1. Create a dedicated, empty export or subdirectory owned by UID and GID 10001, mode 0700. Configure root squashing. Restrict the export and network to the application nodes. The file server can see opaque object names, sizes, access timing and operational metadata. Protect the storage network.
2. Use a hard NFS 4.1 or 4.2 mount over TCP. Enable stable writes, atomic rename and network locking. Avoid `soft`, `nolock`, local-only locks and asynchronous exports that acknowledge uncommitted data. See [NFS mount behavior](https://man7.org/linux/man-pages/man5/nfs.5.html) and [locking over NFS](https://man7.org/linux/man-pages/man2/flock.2.html).
3. Set `FSYNC_REQUIRE_NFS=true` on the Linux API process. It checks the actual filesystem before creating files, even on first use. It refuses a missing mount, a local fallback and SQLite on Linux NFS. Keep [SQLite WAL](https://sqlite.org/wal.html) on local storage.
4. Run **one API writer** for a file volume. The API takes an exclusive file lock. ReadWriteMany permits remounting on a new node and does not coordinate multiple API writers. Fence an unreachable node before replacing it. PostgreSQL then [releases its session](postgresql.md#recover-from-a-lost-api-node) within seconds on a direct connection. Do not force-delete the old pod and start another when the old node may still write.
5. Fence the old **database primary** separately before promotion. Require [synchronous commits](postgresql.md#handle-a-missing-synchronous-standby) through recovery and promote only a standby containing all acknowledged writes. A stale database may refer to files the API already removed. Reserve one direct PostgreSQL session in addition to the API connection pool.

The server checks the PostgreSQL volume identity at startup and on readiness probes. A missing or mismatched marker makes the API unready. Liveness stays independent of storage. Probe timeouts bound the HTTP response and a semaphore limits concurrent checks. A hard mount can still block application I/O until the file server recovers. Monitor the NAS and PostgreSQL in addition to HTTP probes.

## Compose

Provision the export and authorize this Docker host first. Replace the example address, path and volume name.

```sh
export SYNC_NFS_VOLUME=sync-objects
docker volume create --driver local --opt type=nfs \
  --opt o=addr=192.0.2.8,rw,hard,nfsvers=4.1,proto=tcp \
  --opt device=:/exports/sync "$SYNC_NFS_VOLUME"
docker compose -f compose.yaml -f deploy/compose/nfs.yaml up -d --build --wait
```

Add `-f deploy/compose/split.yaml` before the NFS file to serve [Drive on a separate hostname](browser-apps.md). Use the same project name and Compose files for all operations. The external volume uses `nocopy` to leave ownership and mode under the export administrator's control. The Compose project owns the metadata volume, never the NFS export. Do not remove the database when replacing a container.

## Kubernetes

Use an existing NFS-backed PVC and the [Sync chart](../charts/sync/README.md). Check the cluster's CSI provisioner and mount options. For CloudNativePG select separate storage for database instances.

```yaml
persistence:
  existingClaim: sync-objects
  requireNfs: true
database:
  mode: cnpg
```

The UID must be able to write beneath the mount without root access. The app creates `/data/sync` beneath the PVC. If using an existing Secret for operator access, the kubelet mounts only the selected key.

## Backup and recovery

A database-only restore can point to files that no longer exist. Preserve the marker and back up both stores at one consistent point. Take small installations offline with the [Compose backup helper](../deploy/compose/README.md#back-up-and-restore). Export `SYNC_NFS_VOLUME` in the invoking shell. Also export `SYNC_COMPOSE_SPLIT=true` for the split profile. For Kubernetes use the [Helm helper](../charts/sync/README.md#back-up-both-stores).

For larger datasets, stop all writers, confirm the old process cannot restart and record the database backup or recovery point and the NAS snapshot ID together. Resume only after both points are durable. Schedule independent copies in a separate failure domain. For a recovery drill mount a clone in a private environment with a separately restored database, the original deployment settings and a test account. Check readiness, recover the test account on a fresh client, download known data and compare its bytes. Never delete the marker to make a mismatch disappear. Keep client recovery keys outside these backups.

Monitor free space, inodes, NFS latency, server retries, PostgreSQL pool saturation, backup lag and restore duration. Size the file server by object count and concurrent operations as well as stored bytes. This profile assumes a single active API process. It provides no measured petabyte capacity guarantee.
