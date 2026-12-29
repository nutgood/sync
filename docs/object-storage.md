# S3-compatible storage

Use this profile when the file store should outlive the API machine. Choose a metadata database first. The examples below use PostgreSQL on durable storage. For a new distributed installation, follow the [FoundationDB guide](foundationdb.md) with the same bucket requirements. The object store holds immutable objects and a random installation marker. Objects in the default E2EE profile are opaque to the server. Plaintext spaces contain readable bytes. Restrict access to the bucket and its backups in both profiles. Each API process has its own **private local scratch directory** for upload spools and temporary files. Keep OIDC and operator credentials outside that directory. Never start two processes on the same scratch directory.

For a small host, use [SQLite or PostgreSQL with files](postgresql.md). A shared file server has its own [NFS profile](nfs.md). To run multiple APIs, set up [cluster mode](replicas.md) with PostgreSQL or FoundationDB and this object store.

This guide sets the primary object store. To choose storage per space,
configure [named pools](space-storage.md#named-storage-pools). For
ordinary keys readable by other applications, use a separate
[native plaintext prefix](space-storage.md#server-readable-spaces).
Keep the internal object store private in every mode.

## Start a new installation

Provision a fresh database and a dedicated empty prefix in a bucket with strong read-after-write consistency, byte ranges and [conditional PUT](https://docs.aws.amazon.com/AmazonS3/latest/userguide/conditional-writes.html) support. The server checks the prefix on first attachment. Give it permission to list that prefix and read, write and delete objects under it. It does not need to create buckets, set public ACLs or administer the account. Block public bucket access. Serve user downloads through Sync.

The following example uses an existing TLS endpoint. Create the credential files outside the repository and restrict them to the service identity. Set the database URL as described in [PostgreSQL](postgresql.md). For Amazon S3 omit the custom endpoint. Choose your bucket's region and a prefix that no other installation uses.

```sh
export FSYNC_DATABASE_URL_FILE=/run/secrets/database-url
export FSYNC_S3_BUCKET=sync-ciphertext
export FSYNC_S3_REGION=us-east-1
export FSYNC_S3_PREFIX=production/files
export FSYNC_S3_ENDPOINT=https://objects.example.org
export FSYNC_S3_AUTH=files
export FSYNC_S3_ACCESS_KEY_ID_FILE=/run/secrets/access-key-id
export FSYNC_S3_SECRET_ACCESS_KEY_FILE=/run/secrets/secret-access-key
```

Supply these settings to the Sync or combined server and its operator commands. The [separate Drive web container](browser-apps.md) never needs database or bucket credentials.

| Setting | Behavior |
| --- | --- |
| `FSYNC_S3_AUTH=files` | Both key files are required. An optional `FSYNC_S3_SESSION_TOKEN_FILE` supplies the session token. Reload the process when rotating file credentials. |
| `FSYNC_S3_AUTH=web-identity` | Supply `FSYNC_S3_ROLE_ARN` and `FSYNC_S3_WEB_IDENTITY_TOKEN_FILE` or the equivalent `AWS_ROLE_ARN` and `AWS_WEB_IDENTITY_TOKEN_FILE` injected by the workload platform. |
| `FSYNC_S3_AUTH=instance` | Explicitly use the instance role. Use this only on machines where that identity is intended for Sync. |
| `FSYNC_S3_CA_FILE` | PEM root for a private object endpoint. TLS certificate and name verification remain enabled. |
| `FSYNC_S3_MAX_REQUESTS` | Maximum simultaneous object requests per process, default 64. Size it with the per-process memory budget, request sizes and storage latency. |
| `FSYNC_S3_BULK_DELETE` | Defaults to `true`. Sync runs up to eight [DeleteObjects](https://docs.aws.amazon.com/AmazonS3/latest/API/API_DeleteObjects.html) requests at once, each with up to 64 distinct keys. Set `false` for endpoints that support only individual DELETE requests. |
| `FSYNC_S3_ALLOW_HTTP=true` | Test-only option for an HTTP endpoint on loopback. |

For **one server with SQLite**, set `FSYNC_S3_SQLITE=true`, omit external database settings and use a fresh, durable local data directory. This choice is explicit so a missing database URL cannot create a replacement SQLite installation. Keep the entire directory, including `meta.sqlite3` and `s3-scratch`, across upgrades. Stop the server before copying it for backup, or take a consistent SQLite backup and retain the marker. Restore the directory and corresponding bucket objects together. Do not use an ephemeral container filesystem for this profile. Clustering requires a shared metadata database.

A partial S3 configuration fails startup. `FSYNC_REQUIRE_NFS`, existing file volumes and in-place `migrate-postgres` are incompatible with this profile. A new empty prefix cannot recover an existing file-backed deployment. Do not copy a directory of chunk files into a bucket. The database records the physical key for every shared object.

## Failure and recovery

- Startup pairs the database and prefix. After the first initialization, a missing or different marker prevents startup and fails readiness. Do not delete or regenerate the marker. Inspect the deployment settings and restore both stores together.
- The server verifies each upload before reserving a random physical key. It records a pending deletion before the PUT. Publishing the object consumes that entry in the same transaction that adds the owner and updates the reservation. Multiple writers of the same chunk converge on a single generation. An interrupted or losing upload can be collected after one day.
- Normal garbage collection retires an object after the last owner releases it. The storage worker allows **seven more days** before deleting that exact physical generation. A repeated delete cannot remove a later upload of the same logical chunk. Budget for this temporary storage and for any bucket version retention.
- Each batch holds one storage request slot. The endpoint must return a verbose response with one `Deleted` or `Error` entry per requested key, in any order. Only explicit successes are retired. A malformed response, missing key, duplicate, unexpected key or response over 2 MiB retries the entire batch. Set `FSYNC_S3_BULK_DELETE=false` if the endpoint only supports quiet responses. Unconfirmed keys stay fenced and retry after one minute, doubling to a maximum of six hours. A timed-out request can repeat. Success for one key never acknowledges a different key. Single deletes run up to 16 at a time within the process request limit. Inspect errors and storage health if the queue grows. Unreadable records require repair from a trusted backup.
- Enable PostgreSQL continuous archiving or [native FoundationDB backups](foundationdb.md#back-up-and-recover). On Kubernetes, the chart can [create a database from a CloudNativePG backup](../charts/sync/README.md#recover-a-database-backup). Protect the bucket independently with backups or version retention. Keep every object referenced by every database restore point for as long as that restore point can be selected. Seven days of delayed deletion cannot replace a backup policy. Disable lifecycle expiration of live objects. A bucket replica that also propagates accidental deletes needs an independent recovery copy.
- Restore into an isolated database and a dedicated recovery prefix with the original activation marker. Restore the referenced object versions before starting Sync. Check readiness and download a known encrypted test file with a separate client. Verify access revocations made after the restore point before opening traffic. Keep the original installation fenced when switching over.

## Checks

Use disposable credentials, fresh databases and separate prefixes. The live test reads only test settings. Set `FSYNC_TEST_DATABASE_URL_FILE` to the first database and use the `FSYNC_TEST_S3_` prefix for the settings above. Run

```sh
cargo test --locked -p fsync-server --lib blob::s3 -- --include-ignored
cargo test --locked -p fsync-server --lib domain::objects
```

For the browser test, build with `./drive.sh build`, set `DRIVE_TEST_OBJECT_DATABASE_FILE` to the second database and change `FSYNC_TEST_S3_PREFIX` to a fresh prefix. Run `npm test -- tests/object-store.spec.ts` in the Drive web directory. It uploads a multi-chunk file, replaces all local server state, checks the wrong-prefix failure and verifies the downloaded bytes in a fresh browser. The test leaves its disposable remote stores intact for inspection.
